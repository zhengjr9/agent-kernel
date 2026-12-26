//! L2 沙箱运行时：把一个 Agent 任务放进 L2 guest 里执行（Pod 的 `runtimeClassName: l2`）。
//!
//! 做法是“fork 内核”：运行时装上时（开机，节点还没收到任何任务和令牌），把整个内核映像（代码、数据、堆）
//! 复制一份到一块专用的物理内存（`GUEST_BASE` 起 64 MiB）作为**模板**。每个任务用第二层页表
//! （AMD 的 NPT / Intel 的 EPT，4 KiB 粒度）把 guest 物理地址 `[0, 64 MiB)` 只读地映射到模板上；
//! guest 第一次写某一页时退出到 L1，L1 从私有页池（模板后面的 32 MiB）拿一页、复制模板里的内容、
//! 改成可写再继续（写时复制）。任务结束后私有页全部收回，下一个任务又从干净的模板开始。
//! 这样每个任务只复制它真正写过的页（通常几百 KiB），而不是整份约 35 MiB 的内核映像，
//! 而且 guest 看到的是开机时的快照，看不到 L1 现在的内存（别的任务的数据、kv 记忆、令牌）。
//! guest 看到的地址和 L1 完全一样，于是直接复用内核自己的页表、GDT、IDT 和 AgentScript 解释器，
//! 从 `guest_main` 进入 64 位长模式运行。
//!
//! guest 碰不到 L1 的任何内存（第二层页表里没有），所有端口 I/O 和 MSR 访问都会退出。
//! 程序在 guest 里编译和执行；每次工具调用（kv、ask、call、notify……）guest 把请求写进自己的
//! 邮箱，执行 hypercall 退出到 L1，L1 交给 ak-agent 的 TaskHost 处理（tool.call Hook 照常生效），
//! 把结果写回 guest 的邮箱再继续运行。任务结束时 guest 发 DONE hypercall 交回结果。
use crate::{svm, vmx};
use ak_agent::Isolator;
use ak_vm::{Exec, Host, Limits, Tool, Value};
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::arch::asm;

/// guest 物理内存的模板放在宿主物理 128 MiB 起的 64 MiB，后面 32 MiB 是写时复制的私有页池
/// （需要节点内存 ≥ 224 MiB）
pub const GUEST_BASE: u64 = 0x0800_0000;
pub const GUEST_SIZE: u64 = 64 << 20;
pub const POOL_BASE: u64 = GUEST_BASE + GUEST_SIZE;
pub const POOL_SIZE: u64 = 32 << 20;
const GUEST_PAGES: usize = (GUEST_SIZE >> 12) as usize;
const POOL_PAGES: usize = (POOL_SIZE >> 12) as usize;
const PT_PAGES: usize = GUEST_PAGES / 512;
const MAX_EXITS: u64 = 50_000_000;

extern "C" {
    static __kernel_start: u8;
    static __kernel_end: u8;
}

const K_TOOL: u64 = 1;
const K_TICK: u64 = 2;
const K_DONE: u64 = 3;
const MAIL_BYTES: usize = 256 * 1024;
const SRC_BYTES: usize = 64 * 1024;

#[repr(C)]
struct Job {
    intel: u64,
    fuel: u64,
    max_stack: u64,
    max_rstack: u64,
    max_out: u64,
    max_str: u64,
    max_mem: u64,
    src_len: u64,
    caps_len: u64,
    src: [u8; SRC_BYTES],
    caps: [u8; 256],
}

#[repr(C)]
struct Mail {
    kind: u64,
    len: u64,
    buf: [u8; MAIL_BYTES],
}

// 这三个静态量在 L1 里不用，只是占住地址：guest 看到的是它自己那份副本。
static mut JOB: Job = Job {
    intel: 0,
    fuel: 0,
    max_stack: 0,
    max_rstack: 0,
    max_out: 0,
    max_str: 0,
    max_mem: 0,
    src_len: 0,
    caps_len: 0,
    src: [0; SRC_BYTES],
    caps: [0; 256],
};
static mut MAIL: Mail = Mail {
    kind: 0,
    len: 0,
    buf: [0; MAIL_BYTES],
};
#[repr(C, align(16))]
struct Stack([u8; 512 * 1024]);
static mut STACK: Stack = Stack([0; 512 * 1024]);

// ------------------------------------------------------------------ 编码

fn put_u32(o: &mut Vec<u8>, v: u32) {
    o.extend_from_slice(&v.to_le_bytes());
}
fn put_str(o: &mut Vec<u8>, s: &str) {
    put_u32(o, s.len() as u32);
    o.extend_from_slice(s.as_bytes());
}
fn put_val(o: &mut Vec<u8>, v: &Value) {
    match v {
        Value::Int(n) => {
            o.push(0);
            o.extend_from_slice(&n.to_le_bytes());
        }
        Value::Str(s) => {
            o.push(1);
            put_str(o, s);
        }
    }
}

struct Rd<'a>(&'a [u8]);
impl Rd<'_> {
    fn take(&mut self, n: usize) -> Option<&[u8]> {
        if self.0.len() < n {
            return None;
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Some(a)
    }
    fn u8(&mut self) -> Option<u8> {
        self.take(1).map(|b| b[0])
    }
    fn u32(&mut self) -> Option<u32> {
        self.take(4)
            .map(|b| u32::from_le_bytes(b.try_into().unwrap()))
    }
    fn u64(&mut self) -> Option<u64> {
        self.take(8)
            .map(|b| u64::from_le_bytes(b.try_into().unwrap()))
    }
    fn str(&mut self) -> Option<String> {
        let n = self.u32()? as usize;
        self.take(n)
            .map(|b| String::from_utf8_lossy(b).into_owned())
    }
    fn val(&mut self) -> Option<Value> {
        match self.u8()? {
            0 => Some(Value::Int(self.u64()? as i64)),
            1 => Some(Value::Str(self.str()?)),
            _ => None,
        }
    }
}

// ------------------------------------------------------------------ guest 侧

fn hypercall() {
    unsafe {
        if (*core::ptr::addr_of!(JOB)).intel != 0 {
            asm!("vmcall", options(nostack));
        } else {
            asm!("vmmcall", options(nostack));
        }
    }
}

unsafe fn mail_send(kind: u64, payload: &[u8]) -> Vec<u8> {
    let m = &mut *core::ptr::addr_of_mut!(MAIL);
    let n = payload.len().min(MAIL_BYTES);
    m.buf[..n].copy_from_slice(&payload[..n]);
    m.len = n as u64;
    m.kind = kind;
    hypercall();
    let n = (m.len as usize).min(MAIL_BYTES);
    m.buf[..n].to_vec()
}

struct GuestHost;
impl Host for GuestHost {
    fn call(&mut self, tool: Tool, args: Vec<Value>) -> Result<Option<Value>, String> {
        let mut o = Vec::new();
        put_str(&mut o, tool.name());
        put_u32(&mut o, args.len() as u32);
        for a in &args {
            put_val(&mut o, a);
        }
        let reply = unsafe { mail_send(K_TOOL, &o) };
        let mut r = Rd(&reply);
        match r.u8() {
            Some(0) => Ok(None),
            Some(1) => r.val().map(Some).ok_or_else(|| "bad reply".to_string()),
            Some(2) => Err(r.str().unwrap_or_default()),
            _ => Err("bad reply from L1".into()),
        }
    }
    fn tick(&mut self) {
        unsafe {
            mail_send(K_TICK, &[]);
        }
    }
}

/// L2 guest 的入口（64 位长模式，栈是 guest 自己那份 `STACK`）。
extern "C" fn guest_main() -> ! {
    // guest 只看得到 [0, 64 MiB)：只用内核映像里的静态堆，不碰 L1 扩展出去的页
    crate::heap::HEAP.arena_only();
    let job = unsafe { &*core::ptr::addr_of!(JOB) };
    let src = core::str::from_utf8(&job.src[..job.src_len as usize]).unwrap_or("");
    let caps_s = core::str::from_utf8(&job.caps[..job.caps_len as usize]).unwrap_or("");
    let caps: Vec<&str> = caps_s.split(',').filter(|c| !c.is_empty()).collect();
    let lim = Limits {
        fuel: job.fuel,
        max_stack: job.max_stack as usize,
        max_rstack: job.max_rstack as usize,
        max_out: job.max_out as usize,
        max_str: job.max_str as usize,
        max_mem: job.max_mem as usize,
    };
    let e = ak_vm::eval(src, &caps, Vec::new(), &lim, &mut GuestHost);
    let mut o = Vec::new();
    match &e.result {
        Ok(()) => o.push(0),
        Err(m) => {
            o.push(1);
            put_str(&mut o, m);
        }
    }
    put_str(&mut o, &e.out);
    o.extend_from_slice(&e.fuel_used.to_le_bytes());
    put_u32(&mut o, e.stack.len() as u32);
    for v in &e.stack {
        put_val(&mut o, v);
    }
    unsafe {
        mail_send(K_DONE, &o);
    }
    loop {
        unsafe { asm!("hlt") };
    }
}

// ------------------------------------------------------------------ L1 侧

/// guest 往它的串口写的字节，按行转到 L1 控制台
pub fn guest_console(b: u8) {
    static mut LINE: [u8; 256] = [0; 256];
    static mut N: usize = 0;
    unsafe {
        let line = &mut *core::ptr::addr_of_mut!(LINE);
        if b == b'\n' || N == line.len() {
            crate::println!(
                "[l2 console] {}",
                core::str::from_utf8(&line[..N]).unwrap_or("?")
            );
            N = 0;
        } else if b != b'\r' {
            line[N] = b;
            N += 1;
        }
    }
}

/// guest 的通用寄存器。VMRUN / VMLAUNCH 只保存 RSP、RIP（AMD 还有 RAX），
/// 其余寄存器在每次退出后由 L1 存下来、再进入前放回去。
/// 下标：0 rax 1 rbx 2 rcx 3 rdx 4 rsi 5 rdi 6 rbp 7 (内部用) 8..15 r8..r15
#[repr(C)]
pub struct Regs(pub [u64; 16]);
pub static mut GUEST_REGS: Regs = Regs([0; 16]);

/// 第二层页表退出的统一表示
pub enum Exit {
    Hypercall,
    Hlt,
    Io(u64),
    Msr,
    Fault(u64),
    Shutdown,
    Other(u64),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    Svm,
    Vmx,
}

/// 刚开始进入 guest 时需要的东西：入口、栈、宿主当前的页表和描述符表
pub struct Entry {
    pub rip: u64,
    pub rsp: u64,
    pub cr0: u64,
    pub cr3: u64,
    pub cr4: u64,
    pub efer: u64,
    pub gdt: (u64, u16),
    pub idt: (u64, u16),
}

pub unsafe fn sgdt() -> (u64, u16) {
    let mut b = [0u8; 10];
    asm!("sgdt [{}]", in(reg) b.as_mut_ptr(), options(nostack));
    (
        u64::from_le_bytes(b[2..10].try_into().unwrap()),
        u16::from_le_bytes([b[0], b[1]]),
    )
}
pub unsafe fn sidt() -> (u64, u16) {
    let mut b = [0u8; 10];
    asm!("sidt [{}]", in(reg) b.as_mut_ptr(), options(nostack));
    (
        u64::from_le_bytes(b[2..10].try_into().unwrap()),
        u16::from_le_bytes([b[0], b[1]]),
    )
}

// ------------------------------------------------------------------ 第二层页表（写时复制）

#[repr(C, align(4096))]
struct Page([u8; 4096]);

/// PML4、PDPT、PD 各一页，加上 32 页 PT（64 MiB / 4 KiB）
static mut SLPT: [Page; 3 + PT_PAGES] = [const { Page([0; 4096]) }; 3 + PT_PAGES];
/// 每个 guest 页的私有页下标 + 1（0 表示还映射在模板上）
static mut PRIV: [u16; GUEST_PAGES] = [0; GUEST_PAGES];
/// 私有页池已经用了多少页
static mut USED: usize = 0;

/// 表项格式：AMD 的 NPT 是普通页表项（P/RW/US），Intel 的 EPT 是 R/W/X 加内存类型。
#[derive(Clone, Copy)]
struct Fmt {
    ept: bool,
    wb: bool,
}

impl Fmt {
    fn table(self, pa: u64) -> u64 {
        pa | 0x7
    }
    fn leaf(self, hpa: u64, writable: bool) -> u64 {
        if self.ept {
            // R=1 W=2 X=4，内存类型在 bit 3..5（6 = 回写）
            hpa | 0x1 | 0x4 | if writable { 0x2 } else { 0 } | if self.wb { 6 << 3 } else { 0 }
        } else {
            // P=1 RW=2 US=4（guest 的访问在第二层都当作用户态）
            hpa | 0x1 | 0x4 | if writable { 0x2 } else { 0 }
        }
    }
}

static mut FMT: Fmt = Fmt {
    ept: false,
    wb: false,
};

fn page_pa(i: usize) -> u64 {
    unsafe { (*core::ptr::addr_of!(SLPT))[i].0.as_ptr() as u64 }
}

unsafe fn pte(gpage: usize) -> *mut u64 {
    ((*core::ptr::addr_of_mut!(SLPT))[3 + gpage / 512]
        .0
        .as_mut_ptr() as *mut u64)
        .add(gpage % 512)
}

/// 每个任务开始时：整个窗口只读地映射到模板，私有页全部收回。
unsafe fn reset_slpt(fmt: Fmt) {
    FMT = fmt;
    let t = &mut *core::ptr::addr_of_mut!(SLPT);
    for p in t.iter_mut().take(3) {
        p.0.fill(0);
    }
    (t[0].0.as_mut_ptr() as *mut u64).write(fmt.table(page_pa(1)));
    (t[1].0.as_mut_ptr() as *mut u64).write(fmt.table(page_pa(2)));
    for i in 0..PT_PAGES {
        (t[2].0.as_mut_ptr() as *mut u64)
            .add(i)
            .write(fmt.table(page_pa(3 + i)));
    }
    for g in 0..GUEST_PAGES {
        pte(g).write(fmt.leaf(GUEST_BASE + ((g as u64) << 12), false));
    }
    (*core::ptr::addr_of_mut!(PRIV)).fill(0);
    USED = 0;
}

/// 第二层页表的根（PML4 的物理地址），给 svm / vmx 建 nCR3 / EPTP 用。
pub fn slpt_root() -> u64 {
    page_pa(0)
}

/// 把一页 guest 内存变成私有的可写页（复制模板内容），返回它的宿主物理地址。
unsafe fn make_private(gpage: usize) -> Result<u64, String> {
    let privs = &mut *core::ptr::addr_of_mut!(PRIV);
    if privs[gpage] != 0 {
        return Ok(POOL_BASE + ((privs[gpage] as u64 - 1) << 12));
    }
    if USED >= POOL_PAGES {
        return Err(format!(
            "the L2 guest wrote more than {} MiB of memory",
            POOL_SIZE >> 20
        ));
    }
    let hpa = POOL_BASE + ((USED as u64) << 12);
    core::ptr::copy_nonoverlapping(
        (GUEST_BASE + ((gpage as u64) << 12)) as *const u8,
        hpa as *mut u8,
        4096,
    );
    USED += 1;
    privs[gpage] = USED as u16;
    pte(gpage).write(FMT.leaf(hpa, true));
    Ok(hpa)
}

/// guest 物理地址 → L1 里能访问的地址（私有页或模板）
fn host_addr(gpa: u64) -> u64 {
    let g = (gpa >> 12) as usize;
    let p = unsafe { (*core::ptr::addr_of!(PRIV))[g] };
    let base = if p == 0 {
        GUEST_BASE + ((g as u64) << 12)
    } else {
        POOL_BASE + ((p as u64 - 1) << 12)
    };
    base + (gpa & 0xFFF)
}

/// L1 要写 guest 里的一个对象：先把它占的页都变成私有页（按顺序分配，所以在宿主内存里是连续的）。
unsafe fn private_obj<T>(p: *const T) -> Result<*mut T, String> {
    let start = p as u64;
    let end = start + core::mem::size_of::<T>() as u64;
    let first = (start >> 12) as usize;
    let last = ((end - 1) >> 12) as usize;
    let mut prev: Option<u64> = None;
    for g in first..=last {
        let h = make_private(g)?;
        if let Some(ph) = prev {
            if h != ph + 4096 {
                return Err("guest mailbox pages are not contiguous".into());
            }
        }
        prev = Some(h);
    }
    Ok(host_addr(start) as *mut T)
}

pub struct L2Runtime {
    backend: Backend,
    revision: u32,
    pub tasks: u64,
    /// 上一个任务写过的私有页数
    pub last_private_pages: usize,
    wb: bool,
}

fn image() -> (u64, u64) {
    (
        core::ptr::addr_of!(__kernel_start) as u64,
        core::ptr::addr_of!(__kernel_end) as u64,
    )
}

/// 递归地给 guest 副本里的页表项置 Accessed / Dirty 位。
unsafe fn premark(table: u64, level: u32) {
    if table >= GUEST_SIZE {
        return;
    }
    let t = (GUEST_BASE + table) as *mut u64;
    for i in 0..512 {
        let e = t.add(i).read();
        if e & 1 == 0 {
            continue;
        }
        let leaf = level == 1 || e & 0x80 != 0;
        t.add(i).write(e | 0x20 | if leaf { 0x40 } else { 0 });
        if !leaf {
            premark(e & 0x000F_FFFF_FFFF_F000, level - 1);
        }
    }
}

impl L2Runtime {
    /// 内存够、L2 自检通过才装上。
    pub fn new(backend: Backend, revision: u32, ram_bytes: u64) -> Result<L2Runtime, String> {
        let (start, end) = image();
        if ram_bytes < POOL_BASE + POOL_SIZE {
            return Err(format!(
                "need {} MiB RAM, have {}",
                (POOL_BASE + POOL_SIZE) >> 20,
                ram_bytes >> 20
            ));
        }
        if end > GUEST_SIZE || end > GUEST_BASE {
            return Err("kernel image too large for the L2 window".into());
        }
        // 模板和私有页池是固定的物理区间：从帧分配器整段拿走（开机早期分配都从高地址来，这里一定空着）
        if !crate::mm::reserve(GUEST_BASE, GUEST_SIZE + POOL_SIZE) {
            return Err(format!(
                "physical memory {}..{} MiB is already in use",
                GUEST_BASE >> 20,
                (POOL_BASE + POOL_SIZE) >> 20
            ));
        }
        unsafe {
            // 模板：开机时的内核映像（地址不变），之后不再改
            core::ptr::write_bytes(GUEST_BASE as *mut u8, 0, GUEST_SIZE as usize);
            // 逐页复制，跳过没映射的页（栈下面的保护页，内容本来就是 0）
            let mut pa = start;
            while pa < end {
                if crate::paging::kernel_translate(pa).is_some() {
                    core::ptr::copy_nonoverlapping(
                        pa as *const u8,
                        (GUEST_BASE + pa) as *mut u8,
                        4096,
                    );
                }
                pa += 4096;
            }
            // guest 页表（模板里那份内核页表）预先置上 A/D 位，guest 不用在运行中回写页表项
            let cr3 = crate::io::read_cr3() & !0xFFF;
            premark(cr3, 4);
        }
        let wb = backend == Backend::Vmx && crate::vmx::ept_wb();
        Ok(L2Runtime {
            backend,
            revision,
            tasks: 0,
            last_private_pages: 0,
            wb,
        })
    }

    unsafe fn prepare(&mut self, src: &str, caps: &[&str], lim: &Limits) -> Result<Entry, String> {
        if src.len() > SRC_BYTES {
            return Err(format!("program larger than {SRC_BYTES} bytes"));
        }
        // 从干净的模板开始：任务区和邮箱先变成私有页，其余页 guest 写到时再复制
        reset_slpt(Fmt {
            ept: self.backend == Backend::Vmx,
            wb: self.wb,
        });
        let job = &mut *private_obj(core::ptr::addr_of!(JOB))?;
        job.intel = (self.backend == Backend::Vmx) as u64;
        job.fuel = lim.fuel;
        job.max_stack = lim.max_stack as u64;
        job.max_rstack = lim.max_rstack as u64;
        job.max_out = lim.max_out as u64;
        job.max_str = lim.max_str as u64;
        job.max_mem = lim.max_mem as u64;
        job.src[..src.len()].copy_from_slice(src.as_bytes());
        job.src_len = src.len() as u64;
        let caps = caps.join(",");
        let n = caps.len().min(256);
        job.caps[..n].copy_from_slice(&caps.as_bytes()[..n]);
        job.caps_len = n as u64;
        (*private_obj(core::ptr::addr_of!(MAIL))?).kind = 0;
        let stack_top = core::ptr::addr_of!(STACK) as u64 + 512 * 1024 - 8;
        Ok(Entry {
            rip: guest_main as *const () as u64,
            rsp: stack_top,
            cr0: crate::io::read_cr0(),
            cr3: crate::io::read_cr3(),
            cr4: crate::io::read_cr4(),
            efer: crate::io::rdmsr(0xC000_0080),
            gdt: sgdt(),
            idt: sidt(),
        })
    }
}

impl Isolator for L2Runtime {
    fn kind(&self) -> &'static str {
        "l2"
    }

    fn run(
        &mut self,
        src: &str,
        caps: &[&str],
        lim: &Limits,
        host: &mut dyn Host,
    ) -> Result<Exec, String> {
        self.tasks += 1;
        unsafe {
            let entry = self.prepare(src, caps, lim)?;
            match self.backend {
                Backend::Svm => svm::sandbox_setup(&entry, GUEST_BASE, GUEST_SIZE),
                Backend::Vmx => vmx::sandbox_setup(self.revision, &entry, GUEST_BASE, GUEST_SIZE),
            }
            .map_err(|e| format!("setting up the L2 guest failed ({e})"))?;
            if self.backend == Backend::Vmx {
                // 上一个任务的私有页映射可能还缓存着
                vmx::invept();
            }
            (*core::ptr::addr_of_mut!(GUEST_REGS)).0 = [0; 16];
            let mail = &mut *(host_addr(core::ptr::addr_of!(MAIL) as u64) as *mut Mail);
            let mut first = true;
            for _ in 0..MAX_EXITS {
                let exit = match self.backend {
                    Backend::Svm => svm::sandbox_run(),
                    Backend::Vmx => vmx::sandbox_run(first),
                };
                first = false;
                match exit {
                    Exit::Hypercall => {}
                    Exit::Io(port) => {
                        return Err(format!(
                            "guest did port I/O on {port:#x} (it crashed or misbehaved)"
                        ))
                    }
                    Exit::Msr => return Err("guest accessed an MSR".into()),
                    // 窗口里的页都映射着：缺页只可能是写只读的模板页，复制一份私有页再继续
                    Exit::Fault(a) if a < GUEST_SIZE => {
                        let g = (a >> 12) as usize;
                        if (*core::ptr::addr_of!(PRIV))[g] != 0 {
                            return Err(format!("guest faulted on its own page at {a:#x}"));
                        }
                        make_private(g)?;
                        self.last_private_pages = USED;
                        if self.backend == Backend::Vmx {
                            vmx::invept();
                        }
                        continue;
                    }
                    Exit::Fault(a) => {
                        return Err(format!(
                            "guest touched memory outside its sandbox at {a:#x}"
                        ))
                    }
                    Exit::Hlt => return Err("guest halted without a result".into()),
                    Exit::Shutdown => return Err("guest triple-faulted".into()),
                    Exit::Other(c) => return Err(format!("unexpected exit {c:#x}")),
                }
                match self.backend {
                    Backend::Svm => svm::sandbox_skip_hypercall(),
                    Backend::Vmx => vmx::sandbox_skip_hypercall(),
                }
                let n = (mail.len as usize).min(MAIL_BYTES);
                let req = mail.buf[..n].to_vec();
                let mut r = Rd(&req);
                match mail.kind {
                    K_TICK => {
                        host.tick();
                        mail.len = 0;
                        if let Some(why) = host.cancelled() {
                            self.last_private_pages = USED;
                            return Err(why);
                        }
                    }
                    K_TOOL => {
                        let (Some(name), Some(argc)) = (r.str(), r.u32()) else {
                            return Err("bad tool request from guest".into());
                        };
                        let tool = Tool::from_word(&name).ok_or("unknown tool from guest")?;
                        let mut args = Vec::new();
                        for _ in 0..argc.min(16) {
                            args.push(r.val().ok_or("bad tool argument from guest")?);
                        }
                        let mut o = Vec::new();
                        match host.call(tool, args) {
                            Ok(None) => o.push(0),
                            Ok(Some(v)) => {
                                o.push(1);
                                put_val(&mut o, &v);
                            }
                            Err(e) => {
                                o.push(2);
                                put_str(&mut o, &e);
                            }
                        }
                        let n = o.len().min(MAIL_BYTES);
                        mail.buf[..n].copy_from_slice(&o[..n]);
                        mail.len = n as u64;
                    }
                    K_DONE => {
                        self.last_private_pages = USED;
                        let result = match r.u8() {
                            Some(0) => Ok(()),
                            Some(1) => Err(r.str().unwrap_or_default()),
                            _ => return Err("bad result from guest".into()),
                        };
                        let out = r.str().unwrap_or_default();
                        let fuel_used = r.u64().unwrap_or(0);
                        let mut stack = Vec::new();
                        for _ in 0..r.u32().unwrap_or(0) {
                            match r.val() {
                                Some(v) => stack.push(v),
                                None => break,
                            }
                        }
                        return Ok(Exec {
                            result,
                            out,
                            fuel_used,
                            stack,
                        });
                    }
                    k => return Err(format!("unknown hypercall {k}")),
                }
            }
            Err("guest exceeded the exit budget".into())
        }
    }
}
