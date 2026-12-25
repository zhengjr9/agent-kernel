//! L2 沙箱运行时：把一个 Agent 任务放进 L2 guest 里执行（Pod 的 `runtimeClassName: l2`）。
//!
//! 做法是“fork 内核”：每个任务开始时，把整个内核映像（代码、数据、堆）复制一份到一块专用的
//! 物理内存（`GUEST_BASE` 起 64 MiB），再用第二层页表（AMD 的 NPT / Intel 的 EPT）把 guest 物理地址
//! `[0, 64 MiB)` 映射到这块内存。guest 看到的地址和 L1 完全一样，于是直接复用内核自己的页表、
//! GDT、IDT 和 AgentScript 解释器，从 `guest_main` 进入 64 位长模式运行。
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

/// guest 物理内存放在宿主物理 128 MiB 起的 64 MiB（需要节点内存 ≥ 192 MiB）
pub const GUEST_BASE: u64 = 0x0800_0000;
pub const GUEST_SIZE: u64 = 64 << 20;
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

pub struct L2Runtime {
    backend: Backend,
    revision: u32,
    pub tasks: u64,
}

fn image() -> (u64, u64) {
    (
        core::ptr::addr_of!(__kernel_start) as u64,
        core::ptr::addr_of!(__kernel_end) as u64,
    )
}

/// guest 物理地址 → L1 里能访问的指针
fn gpa<T>(p: *const T) -> *mut T {
    (GUEST_BASE + p as u64) as *mut T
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
        let (_, end) = image();
        if ram_bytes < GUEST_BASE + GUEST_SIZE {
            return Err(format!(
                "need {} MiB RAM, have {}",
                (GUEST_BASE + GUEST_SIZE) >> 20,
                ram_bytes >> 20
            ));
        }
        if end > GUEST_SIZE || end > GUEST_BASE {
            return Err("kernel image too large for the L2 window".into());
        }
        unsafe { core::ptr::write_bytes(GUEST_BASE as *mut u8, 0, GUEST_SIZE as usize) };
        Ok(L2Runtime {
            backend,
            revision,
            tasks: 0,
        })
    }

    unsafe fn prepare(&mut self, src: &str, caps: &[&str], lim: &Limits) -> Result<Entry, String> {
        if src.len() > SRC_BYTES {
            return Err(format!("program larger than {SRC_BYTES} bytes"));
        }
        let (start, end) = image();
        // fork：整个内核映像复制进 guest 内存，地址不变
        core::ptr::copy_nonoverlapping(
            start as *const u8,
            (GUEST_BASE + start) as *mut u8,
            (end - start) as usize,
        );
        // guest 页表（复制来的内核页表）：预先置上 A/D 位，guest 不用在运行中回写页表项
        let cr3 = crate::io::read_cr3() & !0xFFF;
        premark(cr3, 4);
        let job = &mut *gpa(core::ptr::addr_of!(JOB));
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
        (*gpa(core::ptr::addr_of!(MAIL))).kind = 0;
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
            (*core::ptr::addr_of_mut!(GUEST_REGS)).0 = [0; 16];
            let mail = &mut *gpa(core::ptr::addr_of!(MAIL));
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
