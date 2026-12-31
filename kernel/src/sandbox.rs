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
//!
//! **几个 vCPU**（`l2vcpus=N`，默认 1）：guest 开机时 vCPU 0 跑 `guest_main`，它像真正的内核那样用
//! x2APIC 的 ICR 给其余 vCPU 发 INIT + SIPI（L1 在 `vcpu.rs` 里模拟 guest 的本地 APIC：RDMSR / WRMSR 全部退出、
//! trap-and-emulate）。SIPI 的向量页里放的不是实模式代码，而是启动记录（入口、栈）：L1 让这个 vCPU 直接从 64 位
//! 长模式进入（半虚拟化的启动约定），为它起一个调度器线程（bring-up 线程）。AP 上线后给 vCPU 0 发一个固定投递的
//! IPI，进自己的空闲循环（`sti; hlt`，HLT 退出时 L1 把这个 vCPU 停下、线程结束）。之后同一个命名空间的另一个
//! L2 任务可以**加入**这个 guest（[`Isolator::split_for`]）：任务线程接着运行那个 AP，L1 把任务写进它的任务区、
//! 给它送一个中断（L1 的门铃），AP 在自己的 vCPU 上编译、执行，工具调用经自己的邮箱回到 L1。同一个 guest 里的
//! vCPU 共用一张第二层页表：写时复制改了表项以后，L1 踢一下别的正在 guest 里的 vCPU 并等它退出一次（TLB 击落）。
use crate::vcpu::{self, MAX_VCPUS, NV};
use crate::{svm, vmx};
use ak_agent::Isolator;
use ak_vm::{Exec, Host, Limits, Tool, Value};
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::arch::asm;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

/// guest 物理内存的模板放在宿主物理 128 MiB 起的 64 MiB，后面每个槽 32 MiB 是写时复制的私有页池
/// （一个槽要节点内存 ≥ 224 MiB，每多一个槽多 32 MiB）
pub const GUEST_BASE: u64 = 0x0800_0000;
pub const GUEST_SIZE: u64 = 64 << 20;
pub const POOL_BASE: u64 = GUEST_BASE + GUEST_SIZE;
pub const POOL_SIZE: u64 = 32 << 20;
const GUEST_PAGES: usize = (GUEST_SIZE >> 12) as usize;
const POOL_PAGES: usize = (POOL_SIZE >> 12) as usize;
const PT_PAGES: usize = GUEST_PAGES / 512;
const MAX_EXITS: u64 = 50_000_000;
/// 一个节点最多同时跑几个 L2 guest（槽）：每个槽有自己的第二层页表、私有页池，每个 vCPU 有自己的寄存器和
/// VMCB / VMCS，模板大家共用（只读）。AMD 上 guest 可以在任何 CPU 上跑；Intel 上每个 CPU 都 VMXON 成功时
/// 也一样（VMCS 换 CPU 前在原来的 CPU 上 VMCLEAR），否则只有一个槽、在启动处理器上
pub const MAX_SLOTS: usize = 4;

extern "C" {
    static __kernel_start: u8;
    static __kernel_end: u8;
}

const K_TOOL: u64 = 1;
const K_TICK: u64 = 2;
const K_DONE: u64 = 3;
const MAIL_BYTES: usize = 256 * 1024;
const SRC_BYTES: usize = 64 * 1024;
const STACK_BYTES: usize = 512 * 1024;
/// guest 里的中断向量：vCPU 之间的 IPI、L1 给 AP 的门铃（有新任务）
const VEC_IPI: u8 = 0xF0;
const VEC_JOB: u8 = 0xF1;
/// guest 自己的本地 APIC 定时器和 APIC 错误（LVT）的向量
const VEC_TIMER: u8 = 0xEF;
const VEC_ERROR: u8 = 0xEE;
/// SIPI 的向量页（guest 物理 0x9000）：每个 AP 一条启动记录（魔数、入口、栈）
const BOOT_PAGE: u64 = 0x9000;
const BOOT_MAGIC: u64 = 0x4b41_5f50_4153_5641; // "AVSAP_AK"
/// 向量页的布局：0x000 起是实模式蹦床的代码（guest 从 `ak_guest_tramp_start` 复制过来），
/// 0x800 + 32 × k 是 AP k 的启动记录（魔数、入口、栈），0xC00 + 64 × k 是蹦床要的控制寄存器
/// （CR0、CR3、CR4、EFER、GDTR、IDTR）；0xFF8 是蹦床的魔数（L1 看到它才让 AP 从实模式开始）
const REC_OFF: u64 = 0x800;
const TRAMP_REGS: u64 = 0xC00;
const TRAMP_MAGIC_OFF: u64 = 0xFF8;
const TRAMP_MAGIC: u64 = 0x4b41_4d41_5254_3631; // "16TRAMAK"
/// AP 在实模式蹦床里最多待多久（毫秒），超过了退回半虚拟化的启动记录（见 `run_vcpu` 的看门狗）
const TRAMP_TIMEOUT_MS: u64 = 2000;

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
    /// guest 有几个 vCPU（只看 vCPU 0 的任务区）
    vcpus: u64,
    /// AP 的任务编号：L1 写好新任务后加一（AP 的空闲循环看它变没变）
    seq: u64,
    /// 标志：bit 0 在跑程序之前先做 guest 里的定时器 / NMI 自检（结果放在输出的第一行）
    flags: u64,
}
const F_TIMER_TEST: u64 = 1;

#[repr(C)]
struct Mail {
    kind: u64,
    len: u64,
    buf: [u8; MAIL_BYTES],
}

// 这些静态量在 L1 里不用，只是占住地址：guest 看到的是它自己那份副本。每个 vCPU 一份任务区、邮箱和栈
static mut JOBS: [Job; MAX_VCPUS] = [const {
    Job {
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
        vcpus: 0,
        seq: 0,
        flags: 0,
    }
}; MAX_VCPUS];
static mut MAILS: [Mail; MAX_VCPUS] = [const {
    Mail {
        kind: 0,
        len: 0,
        buf: [0; MAIL_BYTES],
    }
}; MAX_VCPUS];
#[repr(C, align(16))]
struct Stack([u8; STACK_BYTES]);
static mut STACKS: [Stack; MAX_VCPUS] = [const { Stack([0; STACK_BYTES]) }; MAX_VCPUS];
/// guest 自己的 IDT（开机时从内核的 IDT 复制，再装上 IPI 和门铃的处理函数）
#[repr(C, align(4096))]
struct GuestIdt([u64; 512]);
static mut GUEST_IDT: GuestIdt = GuestIdt([0; 512]);
/// guest 里：AP 上线了没有、收到过几个中断
static ONLINE: [AtomicU64; MAX_VCPUS] = [const { AtomicU64::new(0) }; MAX_VCPUS];
static GUEST_IRQS: AtomicU64 = AtomicU64::new(0);
/// guest 里：每个 vCPU 收到过几个定时器中断、几个 NMI，一共几个 APIC 错误中断
static GUEST_TIMER_IRQS: [AtomicU64; MAX_VCPUS] = [const { AtomicU64::new(0) }; MAX_VCPUS];
static GUEST_NMIS: [AtomicU64; MAX_VCPUS] = [const { AtomicU64::new(0) }; MAX_VCPUS];
static GUEST_ERR_IRQS: AtomicU64 = AtomicU64::new(0);

// ------------------------------------------------------------------ 编码
// 值的二进制编码在 ak-vm 里（整数、字符串、浮点、列表、映射），guest 和 L1 共用
use ak_vm::wire::{put_str, put_u32, put_val, Rd};

// ------------------------------------------------------------------ guest 侧

fn hypercall() {
    unsafe {
        if (*core::ptr::addr_of!(JOBS[0])).intel != 0 {
            asm!("vmcall", options(nostack));
        } else {
            asm!("vmmcall", options(nostack));
        }
    }
}

unsafe fn mail_send(id: usize, kind: u64, payload: &[u8]) -> Vec<u8> {
    let m = &mut *core::ptr::addr_of_mut!(MAILS[id]);
    let n = payload.len().min(MAIL_BYTES);
    m.buf[..n].copy_from_slice(&payload[..n]);
    m.len = n as u64;
    m.kind = kind;
    hypercall();
    let n = (m.len as usize).min(MAIL_BYTES);
    m.buf[..n].to_vec()
}

/// guest 里的任务宿主：工具调用和心跳经这个 vCPU 自己的邮箱回到 L1
struct GuestHost(usize);
impl Host for GuestHost {
    fn call(&mut self, tool: Tool, args: Vec<Value>) -> Result<Option<Value>, String> {
        // sleep 在 guest 里用自己的 APIC 定时器睡（TSC-deadline），不经 hypercall：L1 那边运行这个 vCPU 的线程
        // 在 HLT 里睡到定时器到期（照样发心跳、看取消）
        if tool == Tool::Sleep {
            let ms = match args.first() {
                Some(Value::Int(n)) => (*n).clamp(0, 86_400_000) as u64,
                _ => return Err("sleep needs a number of milliseconds".into()),
            };
            unsafe { guest_sleep(self.0, ms) };
            return Ok(None);
        }
        let mut o = Vec::new();
        put_str(&mut o, tool.name());
        put_u32(&mut o, args.len() as u32);
        for a in &args {
            put_val(&mut o, a);
        }
        let reply = unsafe { mail_send(self.0, K_TOOL, &o) };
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
            mail_send(self.0, K_TICK, &[]);
        }
    }
}

/// 编译并执行 vCPU `id` 的任务区里的程序，结果经 DONE hypercall 交回
fn guest_run_job(id: usize) {
    let job = unsafe { &*core::ptr::addr_of!(JOBS[id]) };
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
        ..Limits::default()
    };
    let pre = if job.flags & F_TIMER_TEST != 0 {
        unsafe { guest_timer_selftest(id) }
    } else {
        String::new()
    };
    let mut e = ak_vm::eval(src, &caps, Vec::new(), &lim, &mut GuestHost(id));
    if !pre.is_empty() {
        e.out = pre + "\n" + &e.out;
    }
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
        mail_send(id, K_DONE, &o);
    }
}

unsafe fn guest_rdmsr(msr: u32) -> u64 {
    let (lo, hi): (u32, u32);
    asm!("rdmsr", in("ecx") msr, out("eax") lo, out("edx") hi, options(nomem, nostack));
    (hi as u64) << 32 | lo as u64
}
unsafe fn guest_wrmsr(msr: u32, v: u64) {
    asm!("wrmsr", in("ecx") msr, in("eax") v as u32, in("edx") (v >> 32) as u32, options(nomem, nostack));
}

// guest 的中断入口：存下会被调用改掉的寄存器，调 Rust 的处理函数，iretq。guest 一直在 ring 0 跑、不换栈
// （内核按无 red zone 编译），中断进来时 CPU 已经把栈对齐到 16 字节，压了 5 个 + 9 个寄存器后 call 时也是对齐的
core::arch::global_asm!(
    ".pushsection .text.ak_guest_irq,\"ax\",@progbits",
    ".global ak_guest_irq_entry",
    "ak_guest_irq_entry:",
    "push rax",
    "xor eax, eax",
    "jmp 2f",
    ".global ak_guest_timer_entry",
    "ak_guest_timer_entry:",
    "push rax",
    "mov eax, 1",
    "jmp 2f",
    ".global ak_guest_error_entry",
    "ak_guest_error_entry:",
    "push rax",
    "mov eax, 2",
    "jmp 2f",
    ".global ak_guest_nmi_entry",
    "ak_guest_nmi_entry:",
    "push rax",
    "mov eax, 3",
    "2:",
    "push rcx",
    "push rdx",
    "push rsi",
    "push rdi",
    "push r8",
    "push r9",
    "push r10",
    "push r11",
    "mov edi, eax",
    "call {h}",
    "pop r11",
    "pop r10",
    "pop r9",
    "pop r8",
    "pop rdi",
    "pop rsi",
    "pop rdx",
    "pop rcx",
    "pop rax",
    "iretq",
    ".popsection",
    h = sym guest_irq,
);
extern "C" {
    fn ak_guest_irq_entry();
    fn ak_guest_timer_entry();
    fn ak_guest_error_entry();
    fn ak_guest_nmi_entry();
}

/// 当前 vCPU 的编号（guest 里，读模拟的 x2APIC ID）
unsafe fn guest_cpu() -> usize {
    (guest_rdmsr(0x802) as usize).min(MAX_VCPUS - 1)
}

/// guest 里的中断处理函数（`kind`：0 IPI 和门铃、1 定时器、2 APIC 错误、3 NMI）：记个数；
/// 中断要 EOI（写 x2APIC 的 EOI 寄存器，L1 模拟），NMI 不进 ISR、不 EOI
extern "C" fn guest_irq(kind: u64) {
    unsafe {
        match kind {
            1 => {
                GUEST_TIMER_IRQS[guest_cpu()].fetch_add(1, Ordering::Relaxed);
            }
            2 => {
                GUEST_ERR_IRQS.fetch_add(1, Ordering::Relaxed);
            }
            3 => {
                GUEST_NMIS[guest_cpu()].fetch_add(1, Ordering::Relaxed);
                return;
            }
            _ => {
                GUEST_IRQS.fetch_add(1, Ordering::Relaxed);
            }
        }
        guest_wrmsr(0x80B, 0);
    }
}

/// 建 guest 自己的 IDT（vCPU 0 开机时一次）：内核 IDT 的副本，加上 VEC_IPI / VEC_JOB 两个中断门
unsafe fn guest_build_idt() {
    let idt = &mut *core::ptr::addr_of_mut!(GUEST_IDT);
    let (base, limit) = sidt();
    let n = ((limit as usize + 1) / 8).min(512);
    core::ptr::copy_nonoverlapping(base as *const u64, idt.0.as_mut_ptr(), n);
    let gates = [
        (VEC_IPI, ak_guest_irq_entry as *const () as u64),
        (VEC_JOB, ak_guest_irq_entry as *const () as u64),
        (VEC_TIMER, ak_guest_timer_entry as *const () as u64),
        (VEC_ERROR, ak_guest_error_entry as *const () as u64),
        // NMI 的门不用 IST（guest 的 TSS 不是 L1 的那份，在当前栈上处理）
        (2, ak_guest_nmi_entry as *const () as u64),
    ];
    for (vec, h) in gates {
        let i = vec as usize * 2;
        // 64 位中断门：偏移的低 16 位、选择子 0x08、P=1 DPL=0 type=0xE、偏移的中 16 位；高 8 字节是偏移的高 32 位
        idt.0[i] = (h & 0xFFFF) | (0x08 << 16) | (0x8E << 40) | ((h >> 16) & 0xFFFF) << 48;
        idt.0[i + 1] = h >> 32;
    }
}

/// 装 guest 自己的 IDT（每个 vCPU）
unsafe fn guest_load_idt() {
    let idt = &*core::ptr::addr_of!(GUEST_IDT);
    let desc: [u16; 5] = [
        (512 * 8 - 1) as u16,
        idt.0.as_ptr() as u64 as u16,
        (idt.0.as_ptr() as u64 >> 16) as u16,
        (idt.0.as_ptr() as u64 >> 32) as u16,
        (idt.0.as_ptr() as u64 >> 48) as u16,
    ];
    asm!("lidt [{}]", in(reg) desc.as_ptr(), options(nostack));
}

/// 开中断睡到下一个中断（`sti; hlt` 之间不会漏掉中断），醒来再关上
unsafe fn guest_idle() {
    asm!("sti", "hlt", "cli", options(nomem, nostack));
}

/// 开着中断空转 `tsc` 个 TSC 周期（不 HLT：等的东西不一定会叫醒 HLT，比如屏蔽了的定时器）
unsafe fn guest_spin_irq(tsc: u64) {
    let s = crate::clock::rdtsc();
    asm!("sti", options(nomem, nostack));
    while crate::clock::rdtsc().wrapping_sub(s) < tsc {
        core::hint::spin_loop();
    }
    asm!("cli", options(nomem, nostack));
}

/// guest 里的 `sleep`：用自己的本地 APIC 定时器（TSC-deadline 模式）到点叫醒，中间 `sti; hlt`
unsafe fn guest_sleep(_id: usize, ms: u64) {
    if ms == 0 {
        return;
    }
    let tpm = crate::clock::tsc_per_ms().max(1);
    let end = crate::clock::rdtsc().saturating_add(ms.saturating_mul(tpm));
    guest_wrmsr(
        vcpu::X2_LVT_TIMER,
        VEC_TIMER as u64 | vcpu::TIMER_DEADLINE as u64,
    );
    while crate::clock::rdtsc() < end {
        guest_wrmsr(vcpu::MSR_TSC_DEADLINE, end);
        guest_idle();
    }
    guest_wrmsr(vcpu::MSR_TSC_DEADLINE, 0);
    guest_wrmsr(vcpu::X2_LVT_TIMER, vcpu::LVT_MASKED as u64);
}

/// guest 里的定时器 / NMI 自检（L1 的 `[l2timer]` 测试让 vCPU 0 在跑程序之前做）：单次、周期（÷2 分频）、
/// TSC-deadline、屏蔽的定时器，经 ICR 给自己发 NMI，L1 拉 LINT1（设成 NMI 投递）送来的 NMI（拿 TSC-deadline
/// 定时器当超时），送非法向量时的 ESR 和 LVT 错误中断。返回一行结果
unsafe fn guest_timer_selftest(id: usize) -> String {
    use vcpu::{LVT_MASKED, TIMER_DEADLINE, TIMER_PERIODIC};
    let tpm = crate::clock::tsc_per_ms().max(1);
    let rd = crate::clock::rdtsc;
    let ticks = || GUEST_TIMER_IRQS[id].load(Ordering::SeqCst);
    let nmis = || GUEST_NMIS[id].load(Ordering::SeqCst);
    let ok = |b: bool| if b { "ok" } else { "fail" };
    // 1. 单次：2 ms（÷1 分频，100 MHz 的输入时钟），刚开始时当前值在 (0, 初值] 里，到期后是 0，只来一次
    guest_wrmsr(vcpu::X2_TIMER_DIV, 0xB);
    guest_wrmsr(vcpu::X2_LVT_TIMER, VEC_TIMER as u64);
    let t0 = ticks();
    let s = rd();
    guest_wrmsr(vcpu::X2_TIMER_INIT, 200_000);
    let cur = guest_rdmsr(vcpu::X2_TIMER_CUR);
    while ticks() == t0 && rd() - s < 5000 * tpm {
        guest_idle();
    }
    let el = (rd() - s) / tpm;
    let after = guest_rdmsr(vcpu::X2_TIMER_CUR);
    guest_spin_irq(10 * tpm);
    let oneshot = ticks() - t0 == 1 && cur > 0 && cur <= 200_000 && after == 0 && el >= 2;
    // 2. 周期：5 ms（÷2 分频，250000 个计数），60 ms 里来好几次；初值写 0 停下以后不再来。
    guest_wrmsr(vcpu::X2_TIMER_DIV, 0x0);
    guest_wrmsr(vcpu::X2_LVT_TIMER, VEC_TIMER as u64 | TIMER_PERIODIC as u64);
    let t0 = ticks();
    let s = rd();
    guest_wrmsr(vcpu::X2_TIMER_INIT, 250_000);
    while rd() - s < 60 * tpm {
        guest_idle();
    }
    // 机器忙时（TCG 下 L1 的线程可能半天才轮到一次）落后的周期只送一个：等到来了 4 次（最多 5 秒），
    // 次数不能比经过的时间里的周期数多
    while ticks() - t0 < 4 && rd() - s < 5000 * tpm {
        guest_idle();
    }
    let periodic = ticks() - t0;
    let el = (rd() - s) / tpm;
    guest_wrmsr(vcpu::X2_TIMER_INIT, 0);
    let t1 = ticks();
    guest_spin_irq(15 * tpm);
    let periodic_ok = periodic >= 4 && periodic <= el / 5 + 1 && ticks() == t1;
    // 3. TSC-deadline：3 ms 以后；读回写的值，到期后读回 0
    guest_wrmsr(vcpu::X2_LVT_TIMER, VEC_TIMER as u64 | TIMER_DEADLINE as u64);
    let t0 = ticks();
    let dl = rd() + 3 * tpm;
    guest_wrmsr(vcpu::MSR_TSC_DEADLINE, dl);
    let readback = guest_rdmsr(vcpu::MSR_TSC_DEADLINE);
    while ticks() == t0 && rd() < dl + 5000 * tpm {
        guest_idle();
    }
    let at = rd();
    let deadline =
        ticks() - t0 == 1 && readback == dl && guest_rdmsr(vcpu::MSR_TSC_DEADLINE) == 0 && at >= dl;
    // 4. 屏蔽的单次定时器：到期了（当前值变成 0）但不来中断
    guest_wrmsr(vcpu::X2_TIMER_DIV, 0xB);
    guest_wrmsr(vcpu::X2_LVT_TIMER, VEC_TIMER as u64 | LVT_MASKED as u64);
    let t0 = ticks();
    guest_wrmsr(vcpu::X2_TIMER_INIT, 100_000);
    guest_spin_irq(12 * tpm);
    let masked = ticks() == t0 && guest_rdmsr(vcpu::X2_TIMER_CUR) == 0;
    guest_wrmsr(vcpu::X2_TIMER_INIT, 0);
    // 5. 经 ICR 给自己发 NMI（投递方式 4、简写“自己”）：下一次进入时就注入，NMI 不管 IF
    let n0 = nmis();
    guest_wrmsr(vcpu::X2_ICR, 1 << 18 | 4 << 8);
    let self_nmi = nmis() - n0;
    // 6. LINT1 设成 NMI 投递：L1 拉一下 LINT1，NMI 叫醒 HLT；最多等 5 秒（TSC-deadline 定时器当超时）
    guest_wrmsr(vcpu::X2_LVT_LINT1, 4 << 8);
    let n1 = nmis();
    guest_wrmsr(vcpu::X2_LVT_TIMER, VEC_TIMER as u64 | TIMER_DEADLINE as u64);
    let s = rd();
    while nmis() == n1 && rd() - s < 5000 * tpm {
        guest_wrmsr(vcpu::MSR_TSC_DEADLINE, s + 5000 * tpm);
        guest_idle();
    }
    guest_wrmsr(vcpu::MSR_TSC_DEADLINE, 0);
    let lint1 = nmis() - n1;
    guest_wrmsr(vcpu::X2_LVT_LINT1, LVT_MASKED as u64);
    // 7. 送非法向量（固定投递、向量 3）：ESR 记“发送了非法向量”（bit 5），LVT 错误项送它的向量
    guest_wrmsr(vcpu::X2_LVT_ERROR, VEC_ERROR as u64);
    let e0 = GUEST_ERR_IRQS.load(Ordering::SeqCst);
    guest_wrmsr(vcpu::X2_ESR_REG, 0);
    guest_wrmsr(vcpu::X2_ICR, 1 << 18 | 3);
    guest_spin_irq(2 * tpm);
    guest_wrmsr(vcpu::X2_ESR_REG, 0);
    let esr = guest_rdmsr(vcpu::X2_ESR_REG);
    let lvterr = GUEST_ERR_IRQS.load(Ordering::SeqCst) - e0;
    guest_wrmsr(vcpu::X2_LVT_ERROR, LVT_MASKED as u64);
    guest_wrmsr(vcpu::X2_LVT_TIMER, LVT_MASKED as u64);
    format!(
        "l2timer: oneshot={} periodic={}({periodic}) deadline={} masked={} nmi={self_nmi} lint1={lint1} esr={esr:#x} lvterr={lvterr}",
        ok(oneshot),
        ok(periodic_ok),
        ok(deadline),
        ok(masked),
    )
}

/// vCPU `k` 的栈顶
fn stack_top(k: usize) -> u64 {
    unsafe { core::ptr::addr_of!(STACKS[k]) as u64 + STACK_BYTES as u64 - 8 }
}

// 实模式的 AP 蹦床（真正的 SMP 启动方式）：SIPI 以后 AP 从向量页的第一个字节、16 位实模式开始，
// 装一个临时的 GDT 进 32 位保护模式，按 vCPU 0 写好的控制寄存器开 PAE、装内核页表、开 EFER.LME
// （WRMSR 退出到 L1 模拟）、开分页进入兼容模式，装内核的 GDT，远跳到 64 位代码段，装 IDT、栈，跳到启动记录里的入口。
// 代码按装在 guest 物理 0x9000 的位置汇编（向量页固定），用到的地址都是 0x9000 + 偏移
core::arch::global_asm!(
    ".pushsection .rodata.ak_guest_tramp,\"a\",@progbits",
    ".global ak_guest_tramp_start",
    ".global ak_guest_tramp_end",
    "ak_guest_tramp_start:",
    ".code16",
    "cli",
    "mov ax, cs",
    "mov ds, ax",
    // lgdt [偏移]（16 位寻址：0F 01 /2，ModRM 0x16 = disp16）
    ".byte 0x0F, 0x01, 0x16",
    ".word 3f - ak_guest_tramp_start",
    "mov eax, cr0",
    "or eax, 1",
    "mov cr0, eax",
    // o32 jmp far 0x08:(0x9000 + 1f)
    ".byte 0x66, 0xEA",
    ".long 0x9000 + (1f - ak_guest_tramp_start)",
    ".word 0x08",
    ".code32",
    "1:",
    "mov ax, 0x10",
    "mov ds, ax",
    "mov es, ax",
    "mov ss, ax",
    // 自己的编号（模拟的 x2APIC ID）→ 控制寄存器那一条：esi = 0x9000 + 0xC00 + 64 × id
    "mov ecx, 0x802",
    "rdmsr",
    "mov edi, eax",
    "shl eax, 6",
    "lea esi, [eax + 0x9C00]",
    // CR4（PCIDE 只能在 64 位模式下开，先去掉），CR3（低 12 位的 PCID 也先去掉）
    "mov eax, [esi + 16]",
    "and eax, 0xFFFDFFFF",
    "mov cr4, eax",
    "mov eax, [esi + 8]",
    "and eax, 0xFFFFF000",
    "mov cr3, eax",
    "mov ecx, 0xC0000080",
    "mov eax, [esi + 24]",
    "mov edx, [esi + 28]",
    "wrmsr",
    "mov eax, [esi]",
    "mov cr0, eax",
    "lgdt [esi + 32]",
    // jmp far 0x08:(0x9000 + 2f)：内核 GDT 的 0x08 是 64 位代码段
    ".byte 0xEA",
    ".long 0x9000 + (2f - ak_guest_tramp_start)",
    ".word 0x08",
    ".code64",
    "2:",
    // 从兼容模式进来，寄存器的高 32 位没有定义：先清掉
    "mov esi, esi",
    "mov edi, edi",
    "mov ax, 0x10",
    "mov ds, ax",
    "mov es, ax",
    "mov ss, ax",
    "mov rax, [rsi + 16]",
    "mov cr4, rax",
    "mov rax, [rsi + 8]",
    "mov cr3, rax",
    "lgdt [rsi + 32]",
    "lidt [rsi + 48]",
    // 启动记录：0x9000 + 0x800 + 32 × id 的入口和栈
    "shl edi, 5",
    "lea rdi, [rdi + 0x9800]",
    "mov rsp, [rdi + 16]",
    "jmp qword ptr [rdi + 8]",
    // 临时 GDT：空、32 位平坦代码段、32 位平坦数据段；GDTR（界限、32 位基址）
    ".balign 8",
    "4:",
    ".quad 0",
    ".quad 0x00CF9A000000FFFF",
    ".quad 0x00CF92000000FFFF",
    "3:",
    ".word 23",
    ".long 0x9000 + (4b - ak_guest_tramp_start)",
    "ak_guest_tramp_end:",
    ".popsection",
);
extern "C" {
    static ak_guest_tramp_start: u8;
    static ak_guest_tramp_end: u8;
}

/// 把 guest 页表里 `va` 所在的页（或者包含它的大页）改成内核态可执行：沿途每一级去掉 NX 和 U。页表不在 guest 窗口里时不改
unsafe fn guest_make_exec(va: u64) -> bool {
    const ADDR: u64 = 0x000F_FFFF_FFFF_F000;
    let mut t = crate::io::read_cr3() & ADDR;
    for level in (1..=4u32).rev() {
        if t >= GUEST_SIZE {
            return false;
        }
        let e = (t as *mut u64).add(((va >> (12 + 9 * (level - 1))) & 511) as usize);
        let x = e.read_volatile();
        if x & 1 == 0 {
            return false;
        }
        // 也去掉 U：开着 SMEP 时内核态不能在用户页上取指（guest 里没有用户态）
        e.write_volatile(x & !crate::paging::NX & !4);
        if level == 1 || x & 0x80 != 0 {
            break;
        }
        t = x & ADDR;
    }
    asm!("invlpg [{}]", in(reg) va, options(nostack));
    true
}

/// vCPU 0 准备向量页：蹦床的代码、每个 AP 的控制寄存器（和 vCPU 0 现在的一样）、蹦床的魔数
unsafe fn guest_write_trampoline(n: usize) {
    // 开分页以后蹦床还要在向量页上执行两条指令：guest 自己那份内核页表里这一页去掉 NX（写时复制，L1 的页表不变）
    if !guest_make_exec(BOOT_PAGE) {
        return;
    }
    let start = core::ptr::addr_of!(ak_guest_tramp_start);
    let len = core::ptr::addr_of!(ak_guest_tramp_end) as usize - start as usize;
    if len > REC_OFF as usize {
        return;
    }
    core::ptr::copy_nonoverlapping(start, BOOT_PAGE as *mut u8, len);
    let (gdt, idt) = (sgdt(), sidt());
    for k in 1..n {
        let r = (BOOT_PAGE + TRAMP_REGS + 64 * k as u64) as *mut u8;
        let q = r as *mut u64;
        q.write_volatile(crate::io::read_cr0());
        q.add(1).write_volatile(crate::io::read_cr3());
        q.add(2).write_volatile(crate::io::read_cr4());
        // EFER：guest 读它时 L1 给的是 vCPU 0 进入时的值
        q.add(3).write_volatile(guest_rdmsr(0xC000_0080));
        for (off, (base, limit)) in [(32usize, gdt), (48, idt)] {
            (r.add(off) as *mut u16).write_unaligned(limit);
            (r.add(off + 2) as *mut u64).write_unaligned(base);
        }
    }
    ((BOOT_PAGE + TRAMP_MAGIC_OFF) as *mut u64).write_volatile(TRAMP_MAGIC);
}

/// guest 的 SMP 启动：每个 AP 写一条启动记录，经 x2APIC 的 ICR 发 INIT 和 SIPI，再等它上线（它发 IPI 叫醒我们）
unsafe fn guest_smp_boot(n: usize) {
    guest_write_trampoline(n);
    for k in 1..n {
        let rec = (BOOT_PAGE + REC_OFF + 32 * k as u64) as *mut u64;
        rec.write_volatile(BOOT_MAGIC);
        rec.add(1).write_volatile(guest_ap_main as *const () as u64);
        rec.add(2).write_volatile(stack_top(k));
        // INIT（assert，物理目标 k），然后 SIPI（向量 = 启动记录所在的页）
        guest_wrmsr(vcpu::X2_ICR, (k as u64) << 32 | 5 << 8 | 1 << 14);
        guest_wrmsr(vcpu::X2_ICR, (k as u64) << 32 | 6 << 8 | (BOOT_PAGE >> 12));
    }
    for k in 1..n {
        while ONLINE[k].load(Ordering::SeqCst) == 0 {
            guest_idle();
        }
    }
}

/// L2 guest 的入口（64 位长模式，栈是 guest 自己那份 `STACKS[0]`）。
extern "C" fn guest_main() -> ! {
    // guest 只看得到 [0, 64 MiB)：只用内核映像里的静态堆，不碰 L1 扩展出去的页
    crate::heap::HEAP.arena_only();
    let n = unsafe { (*core::ptr::addr_of!(JOBS[0])).vcpus as usize }.clamp(1, MAX_VCPUS);
    unsafe {
        // 自己的 IDT（IPI、门铃、定时器、APIC 错误、NMI 的门），软件打开本地 APIC（SVR bit 8，LVT 才能不屏蔽）
        guest_build_idt();
        guest_load_idt();
        guest_wrmsr(vcpu::X2_SVR_REG, 0x100 | 0xFF);
        if n > 1 {
            guest_smp_boot(n);
        }
    }
    guest_run_job(0);
    loop {
        unsafe { asm!("hlt") };
    }
}

/// AP 的入口（SIPI 的启动记录里的地址）：上线、告诉 vCPU 0，然后等任务
extern "C" fn guest_ap_main() -> ! {
    unsafe {
        let id = guest_cpu();
        guest_load_idt();
        guest_wrmsr(vcpu::X2_SVR_REG, 0x100 | 0xFF);
        ONLINE[id].store(1, Ordering::SeqCst);
        // 固定投递的 IPI 给 vCPU 0
        guest_wrmsr(vcpu::X2_ICR, VEC_IPI as u64);
        let mut seen = 0u64;
        loop {
            let seq = core::ptr::addr_of!(JOBS[id].seq).read_volatile();
            if seq != seen {
                seen = seq;
                guest_run_job(id);
                continue;
            }
            guest_idle();
        }
    }
}

// ------------------------------------------------------------------ L1 侧

/// guest 往它的串口写的字节，按行转到 L1 控制台
pub fn guest_console(b: u8) {
    static LINE: crate::sync::SpinLock<([u8; 256], usize)> =
        crate::sync::SpinLock::new(([0; 256], 0));
    let mut l = LINE.lock();
    let (line, n) = &mut *l;
    if b == b'\n' || *n == line.len() {
        crate::println!(
            "[l2 console] {}",
            core::str::from_utf8(&line[..*n]).unwrap_or("?")
        );
        *n = 0;
    } else if b != b'\r' {
        line[*n] = b;
        *n += 1;
    }
}

/// guest 的通用寄存器。VMRUN / VMLAUNCH 只保存 RSP、RIP（AMD 还有 RAX），
/// 其余寄存器在每次退出后由 L1 存下来、再进入前放回去。
/// 下标：0 rax 1 rbx 2 rcx 3 rdx 4 rsi 5 rdi 6 rbp 7 (内部用) 8..15 r8..r15
#[repr(C)]
pub struct Regs(pub [u64; 16]);
static mut GUEST_REGS: [Regs; NV] = [const { Regs([0; 16]) }; NV];

/// vCPU `v` 的 guest 寄存器（svm.rs / vmx.rs 进出 guest 时用）
pub fn regs_ptr(v: usize) -> *mut Regs {
    unsafe { core::ptr::addr_of_mut!(GUEST_REGS[v]) }
}
/// L2 guest 跑着时来的 NMI 引起的退出数（VMX 的 NMI exiting、SVM 拦截 NMI）：NMI 由 L1 处理
pub static L2_NMI_EXITS: AtomicU64 = AtomicU64::new(0);
/// L2 guest 跑着时来的外部中断（时钟等）引起的退出数：中断由 L1 处理，调度器可以借机抢占这个线程
pub static L2_INTR_EXITS: AtomicU64 = AtomicU64::new(0);
/// 同时在跑的 L2 guest 数和见过的最大值
pub static L2_RUNNING: AtomicUsize = AtomicUsize::new(0);
pub static L2_MAX_RUNNING: AtomicUsize = AtomicUsize::new(0);
/// 一个 guest 里同时有几个 vCPU 在跑任务（见过的最大值）、加入别的 guest 的任务数
pub static L2_MAX_TASK_VCPUS: AtomicUsize = AtomicUsize::new(0);
pub static L2_JOINS: AtomicU64 = AtomicU64::new(0);
/// AMD 上 AP 从实模式蹦床启动（`l2tramp=0` 关掉，退回半虚拟化的启动记录）；这样启动的 AP 数
static REALMODE_AP: AtomicBool = AtomicBool::new(true);
pub static L2_REALMODE_APS: AtomicU64 = AtomicU64::new(0);

/// 命令行 `l2tramp=0`：AP 不走实模式蹦床，SIPI 以后直接从 64 位长模式的启动记录进入。
/// 打开时在 L1 的物理页 `BOOT_PAGE`（低 1 MiB 里，帧分配器不发）放一页 HLT 当“金丝雀”：AP 在实模式里取指
/// 本来走第二层页表、看到的是 guest 自己那页蹦床；哪个模拟器在 guest 不分页时不走第二层页表，AP 就执行到这页 HLT，
/// L1 看到“实模式里 HLT”就退回半虚拟化的启动记录。这一页原来不全是 0（有别的用处）时不用实模式蹦床
pub fn set_realmode_ap(on: bool) {
    let mut ok = on;
    if on {
        unsafe {
            let p = BOOT_PAGE as *mut u8;
            let used = (0..4096).any(|i| {
                let b = p.add(i).read_volatile();
                b != 0 && b != 0xF4
            });
            if used {
                ok = false;
                crate::println!("[l2]   real-mode AP trampoline off: physical page {BOOT_PAGE:#x} is in use (no room for the HLT canary); APs use the paravirtual boot record");
            } else {
                core::ptr::write_bytes(p, 0xF4, 4096);
            }
        }
    }
    REALMODE_AP.store(ok, Ordering::SeqCst);
}

/// 命令行 `l2tramp=spin`（测试用）：金丝雀那页换成 `jmp $`（EB FE）。在 guest 不分页时不走第二层页表的模拟器上，
/// 从实模式开始的 AP 就在那里打转、不会自己退出，测的是蹦床的看门狗（`TRAMP_TIMEOUT_MS` 后退回半虚拟化的启动记录）；
/// 走第二层页表的机器（真实的 KVM）上 AP 看不到这一页，照常跑 guest 自己的蹦床
pub fn realmode_canary_spin() {
    if REALMODE_AP.load(Ordering::SeqCst) {
        unsafe {
            let p = BOOT_PAGE as *mut u16;
            for i in 0..2048 {
                p.add(i).write_volatile(u16::from_le_bytes([0xEB, 0xFE]));
            }
        }
        crate::println!("[l2]   real-mode AP trampoline canary: jmp $ (l2tramp=spin)");
    }
}

/// 第二层页表退出的统一表示
pub enum Exit {
    Hypercall,
    /// 外部中断（L1 开中断时处理）或 VMX 的抢占定时器到期，接着跑 guest
    Interrupt,
    Hlt,
    Io(u64),
    /// RDMSR / WRMSR（true 是写）：x2APIC 的寄存器由 vcpu.rs 模拟，别的让任务失败
    Msr(bool),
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
#[derive(Clone, Copy)]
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

const NO_ENTRY: Entry = Entry {
    rip: 0,
    rsp: 0,
    cr0: 0,
    cr3: 0,
    cr4: 0,
    efer: 0,
    gdt: (0, 0),
    idt: (0, 0),
};
/// 每个槽 vCPU 0 的入口（AP 用同样的控制寄存器和描述符表，入口和栈来自启动记录）
static mut ENTRIES: [Entry; MAX_SLOTS] = [NO_ENTRY; MAX_SLOTS];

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

/// 每个槽：PML4、PDPT、PD 各一页，加上 32 页 PT（64 MiB / 4 KiB）
static mut SLPT: [[Page; 3 + PT_PAGES]; MAX_SLOTS] =
    [const { [const { Page([0; 4096]) }; 3 + PT_PAGES] }; MAX_SLOTS];
/// 每个槽每个 guest 页的私有页下标 + 1（0 表示还映射在模板上）
static mut PRIV: [[u16; GUEST_PAGES]; MAX_SLOTS] = [[0; GUEST_PAGES]; MAX_SLOTS];
/// 每个槽的私有页池已经用了多少页
static mut USED: [usize; MAX_SLOTS] = [0; MAX_SLOTS];
/// 槽有没有被占着（从拿到槽、guest 开机，到最后一个任务结束、guest 拆掉）
static BUSY: [AtomicBool; MAX_SLOTS] = [const { AtomicBool::new(false) }; MAX_SLOTS];

/// 一个槽里的 guest
struct GuestCtl {
    /// 写时复制（PRIV、USED、第二层页表）和下面这些计数的锁
    lock: crate::sync::SpinLock<()>,
    /// 用着这个 guest 的任务数（vCPU 0 的任务和加入的任务）；变成 0 时拆掉
    active: AtomicUsize,
    /// guest 开机了（vCPU 0 在跑或者跑过）
    booted: AtomicBool,
    /// 在拆：bring-up 线程停下、不再接受加入
    stopping: AtomicBool,
    /// 出错了（guest 的状态不可信）：同一个 guest 上的其余任务也失败
    poisoned: AtomicBool,
    /// 能加入的任务的组（命名空间的哈希），guest 有几个 vCPU
    group: AtomicU64,
    vcpus: AtomicUsize,
    /// 还在跑的 bring-up 线程数、正在跑任务的 vCPU 数
    threads: AtomicUsize,
    tasks_running: AtomicUsize,
    /// 第二层页表的版本：每次改了表项加一（Intel 上 vCPU 进入前比一比，变了就 INVEPT）
    gen: AtomicU64,
}

impl GuestCtl {
    const fn new() -> GuestCtl {
        GuestCtl {
            lock: crate::sync::SpinLock::new(()),
            active: AtomicUsize::new(0),
            booted: AtomicBool::new(false),
            stopping: AtomicBool::new(false),
            poisoned: AtomicBool::new(false),
            group: AtomicU64::new(0),
            vcpus: AtomicUsize::new(1),
            threads: AtomicUsize::new(0),
            tasks_running: AtomicUsize::new(0),
            gen: AtomicU64::new(0),
        }
    }
}

static GUESTS: [GuestCtl; MAX_SLOTS] = [const { GuestCtl::new() }; MAX_SLOTS];

/// 槽 `slot` 的第二层页表版本（vmx.rs 用）
pub fn slpt_gen(slot: usize) -> u64 {
    GUESTS[slot].gen.load(Ordering::SeqCst)
}

/// 槽的私有页池的宿主物理地址
fn pool_base(slot: usize) -> u64 {
    POOL_BASE + slot as u64 * POOL_SIZE
}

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

fn page_pa(slot: usize, i: usize) -> u64 {
    unsafe { (*core::ptr::addr_of!(SLPT))[slot][i].0.as_ptr() as u64 }
}

unsafe fn pte(slot: usize, gpage: usize) -> *mut u64 {
    ((*core::ptr::addr_of_mut!(SLPT))[slot][3 + gpage / 512]
        .0
        .as_mut_ptr() as *mut u64)
        .add(gpage % 512)
}

/// 每个 guest 开机时：整个窗口只读地映射到模板，这个槽的私有页全部收回。
unsafe fn reset_slpt(slot: usize, fmt: Fmt) {
    FMT = fmt;
    let t = &mut (*core::ptr::addr_of_mut!(SLPT))[slot];
    for p in t.iter_mut().take(3) {
        p.0.fill(0);
    }
    (t[0].0.as_mut_ptr() as *mut u64).write(fmt.table(page_pa(slot, 1)));
    (t[1].0.as_mut_ptr() as *mut u64).write(fmt.table(page_pa(slot, 2)));
    for i in 0..PT_PAGES {
        (t[2].0.as_mut_ptr() as *mut u64)
            .add(i)
            .write(fmt.table(page_pa(slot, 3 + i)));
    }
    for g in 0..GUEST_PAGES {
        pte(slot, g).write(fmt.leaf(GUEST_BASE + ((g as u64) << 12), false));
    }
    (*core::ptr::addr_of_mut!(PRIV))[slot].fill(0);
    USED[slot] = 0;
    GUESTS[slot].gen.fetch_add(1, Ordering::SeqCst);
}

/// 槽的第二层页表的根（PML4 的物理地址），给 svm / vmx 建 nCR3 / EPTP 用。
pub fn slpt_root(slot: usize) -> u64 {
    page_pa(slot, 0)
}

/// 把一页 guest 内存变成私有的可写页（复制模板内容），返回它的宿主物理地址。调用方拿着这个槽的锁。
unsafe fn make_private(slot: usize, gpage: usize) -> Result<u64, String> {
    let privs = &mut (*core::ptr::addr_of_mut!(PRIV))[slot];
    if privs[gpage] != 0 {
        return Ok(pool_base(slot) + ((privs[gpage] as u64 - 1) << 12));
    }
    if USED[slot] >= POOL_PAGES {
        return Err(format!(
            "the L2 guest wrote more than {} MiB of memory",
            POOL_SIZE >> 20
        ));
    }
    let hpa = pool_base(slot) + ((USED[slot] as u64) << 12);
    core::ptr::copy_nonoverlapping(
        (GUEST_BASE + ((gpage as u64) << 12)) as *const u8,
        hpa as *mut u8,
        4096,
    );
    USED[slot] += 1;
    privs[gpage] = USED[slot] as u16;
    pte(slot, gpage).write(FMT.leaf(hpa, true));
    GUESTS[slot].gen.fetch_add(1, Ordering::SeqCst);
    Ok(hpa)
}

/// guest 物理地址 → L1 里能访问的地址（私有页或模板）
fn host_addr(slot: usize, gpa: u64) -> u64 {
    let g = (gpa >> 12) as usize;
    let p = unsafe { (*core::ptr::addr_of!(PRIV))[slot][g] };
    let base = if p == 0 {
        GUEST_BASE + ((g as u64) << 12)
    } else {
        pool_base(slot) + ((p as u64 - 1) << 12)
    };
    base + (gpa & 0xFFF)
}

/// L1 要写 guest 里的一段地址（几个 vCPU 的任务区、邮箱是数组）：先把它占的页都变成私有页
/// （拿着槽的锁按顺序分配，所以在宿主内存里是连续的）。
unsafe fn private_range(slot: usize, start: u64, len: u64) -> Result<(), String> {
    let _l = GUESTS[slot].lock.lock();
    let end = start + len;
    let first = (start >> 12) as usize;
    let last = ((end - 1) >> 12) as usize;
    let mut prev: Option<u64> = None;
    for g in first..=last {
        let h = make_private(slot, g)?;
        if let Some(ph) = prev {
            if h != ph + 4096 {
                return Err("guest mailbox pages are not contiguous".into());
            }
        }
        prev = Some(h);
    }
    Ok(())
}

/// guest 写了一页只读的模板页：复制成私有页再继续。同一个 guest 的别的 vCPU 可能还缓存着旧的只读映射
/// （读到的是模板）：踢它们一下、等它们退出一次，下次进入前刷掉 TLB。
fn cow_fault(slot: usize, k: usize, gpa: u64) -> Result<(), String> {
    let g = &GUESTS[slot];
    let n = g.vcpus.load(Ordering::Relaxed);
    let _l = g.lock.lock();
    let page = (gpa >> 12) as usize;
    unsafe {
        if (*core::ptr::addr_of!(PRIV))[slot][page] != 0 {
            // 别的 vCPU 已经复制过了，这个 vCPU 的 TLB 里还是旧的只读映射：下次进入前就刷掉了
            if n > 1 {
                return Ok(());
            }
            return Err(format!("guest faulted on its own page at {gpa:#x}"));
        }
        make_private(slot, page)?;
    }
    if n > 1 && !vcpu::shootdown((0..n).filter(|&j| j != k).map(|j| vcpu::idx(slot, j))) {
        return Err("a vCPU of the L2 guest did not answer the TLB shootdown".into());
    }
    Ok(())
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

/// 组名（命名空间）的哈希：只有同一组的任务能加入同一个 guest（0 表示不让加入）
fn group_hash(g: &str) -> u64 {
    if g.is_empty() {
        return 0;
    }
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in g.bytes() {
        h = (h ^ b as u64).wrapping_mul(0x100_0000_01b3);
    }
    h | 1
}

/// 后端的配置（bring-up 线程也要用）
#[derive(Clone, Copy)]
struct Cfg {
    backend: Backend,
    revision: u32,
}

impl Cfg {
    unsafe fn setup(self, v: usize, slot: usize, e: &Entry) -> Result<(), String> {
        match self.backend {
            Backend::Svm => svm::sandbox_setup(v, slot, e),
            Backend::Vmx => vmx::sandbox_setup(self.revision, v, slot, e),
        }
        .map_err(|c| format!("setting up the L2 guest failed ({c})"))
    }
    fn run(self, v: usize) -> Exit {
        match self.backend {
            Backend::Svm => svm::sandbox_run(v),
            Backend::Vmx => vmx::sandbox_run(v),
        }
    }
    /// 跳过刚退出的那条指令（`len` 是 CPU 不报长度时的长度）
    fn skip(self, v: usize, len: u64) {
        match self.backend {
            Backend::Svm => svm::sandbox_skip(v, len),
            Backend::Vmx => vmx::sandbox_skip(v),
        }
    }
    fn rax(self, v: usize) -> u64 {
        match self.backend {
            Backend::Svm => svm::sandbox_rax(v),
            Backend::Vmx => unsafe { (*regs_ptr(v)).0[0] },
        }
    }
    fn set_rax(self, v: usize, x: u64) {
        match self.backend {
            Backend::Svm => svm::sandbox_set_rax(v, x),
            Backend::Vmx => unsafe { (*regs_ptr(v)).0[0] = x },
        }
    }
}

/// 谁在运行这个 vCPU：一个任务（工具调用交给它的宿主），或者 AP 的 bring-up 线程（还没有任务）
enum Role<'a> {
    Task(&'a mut dyn Host),
    Bringup,
}

/// 运行线程停在哪里
enum Stop {
    /// 任务做完了（DONE hypercall）
    Done(Exec),
    /// AP 进了空闲循环（bring-up 线程把它停下）
    Parked,
    /// 从实模式开始的 AP 还在实模式里就 HLT 了：它执行的是 L1 物理内存里那页 HLT（见 `REALMODE_CANARY`），
    /// 说明这台（模拟的）机器在 guest 不分页时不走第二层页表，改用半虚拟化的启动记录
    RealModeBroken,
    /// 从实模式开始的 AP 在蹦床里（还没到 64 位的入口）出了错：也退回半虚拟化的启动记录（不让整个 guest 作废）
    RealModeFailed(String),
}

/// 用了哪个槽
#[derive(Clone, Copy, PartialEq, Eq)]
enum Use {
    /// 运行时本身：跑任务时拿一个空槽（都占着就等）
    Root,
    /// [`split`](Isolator::split) 出来的：这个槽（guest 的 vCPU 0）
    Slot(usize),
    /// 加入一个在跑的 guest：槽、vCPU
    Join(usize, usize),
}

pub struct L2Runtime {
    backend: Backend,
    revision: u32,
    pub tasks: u64,
    /// 上一个任务结束时 guest 一共写过的私有页数
    pub last_private_pages: usize,
    wb: bool,
    what: Use,
    /// 拿着槽（Slot）或者 vCPU（Join）还没还
    held: bool,
    /// 一共几个槽、每个 guest 几个 vCPU
    pub slots: usize,
    pub vcpus: usize,
    /// 这个任务的组（[`split_for`](Isolator::split_for) 设的）
    group: u64,
    /// 这个任务的 Pod 要几个 vCPU（[`want_vcpus`](Isolator::want_vcpus)，按 `limits.cpu` / `requests.cpu`；
    /// 0 是没说，用节点的 `l2vcpus`）
    want: usize,
    /// 按 Pod 定 vCPU 数时的上限（`l2maxvcpus=N`，默认 4），另外不超过节点的 CPU 数
    pub max_vcpus: usize,
    /// 写进 vCPU 0 任务区的标志（测试用：F_TIMER_TEST）
    flags: u64,
    /// 上一个开机的 guest 有几个 vCPU
    pub last_vcpus: usize,
}

impl Drop for L2Runtime {
    fn drop(&mut self) {
        if !self.held {
            return;
        }
        match self.what {
            Use::Slot(s) => BUSY[s].store(false, Ordering::Release),
            Use::Join(s, k) => {
                vcpu::VCPUS[vcpu::idx(s, k)]
                    .reserved
                    .store(false, Ordering::SeqCst);
                leave_guest(s);
            }
            Use::Root => {}
        }
    }
}

/// 一个任务不再用槽 `s` 的 guest：最后一个走的拆掉它（停下 bring-up 线程，槽空出来）
fn leave_guest(s: usize) {
    let g = &GUESTS[s];
    let last = {
        let _l = g.lock.lock();
        let n = g.active.load(Ordering::SeqCst).saturating_sub(1);
        g.active.store(n, Ordering::SeqCst);
        if n == 0 {
            g.stopping.store(true, Ordering::SeqCst);
        }
        n == 0
    };
    if !last {
        return;
    }
    let n = g.vcpus.load(Ordering::Relaxed);
    let t0 = crate::clock::millis();
    loop {
        let busy = g.threads.load(Ordering::SeqCst) > 0
            || (0..n).any(|k| vcpu::VCPUS[vcpu::idx(s, k)].runner.load(Ordering::SeqCst));
        if !busy || crate::clock::millis() > t0 + 10_000 {
            break;
        }
        for k in 0..n {
            let v = vcpu::idx(s, k);
            vcpu::VCPUS[v].ev.notify();
            vcpu::kick(v);
        }
        crate::sched::sleep_ms(1);
    }
    g.booted.store(false, Ordering::SeqCst);
    g.stopping.store(false, Ordering::SeqCst);
    BUSY[s].store(false, Ordering::Release);
}

impl L2Runtime {
    /// 内存够、L2 自检通过才装上。
    /// `want` 是想要几个槽（按 CPU 数），按内存再减；`vcpus` 是每个 guest 几个 vCPU（`l2vcpus=N`）。
    pub fn new(
        backend: Backend,
        revision: u32,
        ram_bytes: u64,
        want: usize,
        vcpus: usize,
    ) -> Result<L2Runtime, String> {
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
        // 槽数：每个槽 32 MiB 的私有页池，内存放得下几个就几个（至少一个）
        let fit = ((ram_bytes - POOL_BASE) / POOL_SIZE) as usize;
        let slots = want.clamp(1, MAX_SLOTS).min(fit.max(1));
        // 模板和私有页池是固定的物理区间：从帧分配器整段拿走（开机早期分配都从高地址来，这里一定空着）
        if !crate::mm::reserve(GUEST_BASE, GUEST_SIZE + slots as u64 * POOL_SIZE) {
            return Err(format!(
                "physical memory {}..{} MiB is already in use",
                GUEST_BASE >> 20,
                (POOL_BASE + slots as u64 * POOL_SIZE) >> 20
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
            what: Use::Root,
            held: false,
            slots,
            vcpus: vcpus.clamp(1, MAX_VCPUS),
            group: 0,
            want: 0,
            max_vcpus: MAX_VCPUS,
            flags: 0,
            last_vcpus: 0,
        })
    }

    /// 按 Pod 定 vCPU 数时的上限（命令行 `l2maxvcpus=N`）
    pub fn set_max_vcpus(&mut self, n: usize) {
        self.max_vcpus = n.clamp(1, MAX_VCPUS);
    }

    /// 下一个任务的 guest 在跑程序之前先做定时器 / NMI 自检（`[l2timer]` 测试）
    pub fn set_timer_selftest(&mut self, on: bool) {
        self.flags = if on { F_TIMER_TEST } else { 0 };
    }

    /// 新开的 guest 有几个 vCPU：Pod 说了（`want`）就按它，不超过 `max_vcpus`、4 和节点的 CPU 数；
    /// 没说就是节点的 `l2vcpus`
    pub fn guest_vcpus(&self) -> usize {
        if self.want > 0 {
            self.want
                .min(self.max_vcpus)
                .min(crate::sched::ncpus().max(1))
                .clamp(1, MAX_VCPUS)
        } else {
            self.vcpus
        }
    }

    /// 槽 `slot` 的 vCPU `k` 的 LINT1 设成了 NMI 投递时拉一下它（测试用：L1 往 guest 里送 NMI）
    pub fn pulse_lint1(slot: usize, k: usize) -> bool {
        let v = vcpu::idx(slot, k);
        vcpu::lint1_is_nmi(v) && vcpu::lint(v, 1)
    }

    fn cfg(&self) -> Cfg {
        Cfg {
            backend: self.backend,
            revision: self.revision,
        }
    }

    /// 能用的槽数（开机信息用）
    pub fn usable(&self) -> usize {
        self.usable_slots()
    }

    /// 能用的槽数：Intel 上不是每个 CPU 都开了 VMX 时只用槽 0（在启动处理器上）
    fn usable_slots(&self) -> usize {
        if self.backend == Backend::Vmx && !vmx::multi() {
            1
        } else {
            self.slots
        }
    }

    fn handle(&self, what: Use) -> L2Runtime {
        L2Runtime {
            backend: self.backend,
            revision: self.revision,
            tasks: 0,
            last_private_pages: 0,
            wb: self.wb,
            what,
            held: true,
            slots: self.slots,
            vcpus: self.vcpus,
            group: self.group,
            want: self.want,
            max_vcpus: self.max_vcpus,
            flags: self.flags,
            last_vcpus: 0,
        }
    }

    /// 加入一个同组、在跑、还有空 AP 的 guest（vCPU 1..）：返回那个 vCPU 的句柄
    pub fn join(&mut self, group: &str) -> Option<L2Runtime> {
        self.join_hash(group_hash(group))
    }

    fn join_hash(&mut self, h: u64) -> Option<L2Runtime> {
        // guest 的 vCPU 数可能按 Pod 定：节点默认 1 个时也可能有多 vCPU 的 guest 可加入
        if h == 0 || (self.vcpus < 2 && self.max_vcpus < 2) {
            return None;
        }
        for s in 0..self.usable_slots() {
            let g = &GUESTS[s];
            let _l = g.lock.lock();
            if g.active.load(Ordering::SeqCst) == 0
                || !g.booted.load(Ordering::SeqCst)
                || g.stopping.load(Ordering::SeqCst)
                || g.poisoned.load(Ordering::SeqCst)
                || g.group.load(Ordering::SeqCst) != h
            {
                continue;
            }
            let n = g.vcpus.load(Ordering::Relaxed);
            for k in 1..n {
                let c = &vcpu::VCPUS[vcpu::idx(s, k)];
                let st = c.state.load(Ordering::SeqCst);
                if st == vcpu::ST_DEAD {
                    continue;
                }
                if c.reserved
                    .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
                {
                    g.active.fetch_add(1, Ordering::SeqCst);
                    let mut r = self.handle(Use::Join(s, k));
                    r.group = h;
                    return Some(r);
                }
            }
        }
        None
    }

    /// 这个句柄用的槽（测试用）
    pub fn slot_of(&self) -> Option<usize> {
        match self.what {
            Use::Slot(s) | Use::Join(s, _) => Some(s),
            Use::Root => None,
        }
    }

    /// 槽 `s` 的 guest 里上线了几个 AP
    pub fn aps_online(s: usize) -> usize {
        let n = GUESTS[s].vcpus.load(Ordering::Relaxed);
        (1..n)
            .filter(|&k| {
                vcpu::VCPUS[vcpu::idx(s, k)].state.load(Ordering::SeqCst) == vcpu::ST_ONLINE
            })
            .count()
    }

    /// 槽里的 guest 开机：从干净的模板开始，任务区和邮箱先变成私有页，其余页 guest 写到时再复制
    unsafe fn boot(
        &mut self,
        slot: usize,
        src: &str,
        caps: &[&str],
        lim: &Limits,
    ) -> Result<Entry, String> {
        if src.len() > SRC_BYTES {
            return Err(format!("program larger than {SRC_BYTES} bytes"));
        }
        let g = &GUESTS[slot];
        // AP 要自己的调度器线程：调度器还没起来时（启动早期的自检）只有 vCPU 0
        let n = if crate::sched::started() {
            self.guest_vcpus()
        } else {
            1
        };
        g.vcpus.store(n, Ordering::SeqCst);
        self.last_vcpus = n;
        if self.want > 0 {
            crate::println!(
                "[l2] guest slot {slot}: {n} vCPU(s) (the pod asked for {}; at most {} per guest, {} cpu(s) on the node)",
                self.want,
                self.max_vcpus,
                crate::sched::ncpus()
            );
        }
        g.poisoned.store(false, Ordering::SeqCst);
        g.stopping.store(false, Ordering::SeqCst);
        g.group.store(self.group, Ordering::SeqCst);
        g.tasks_running.store(0, Ordering::SeqCst);
        for k in 0..MAX_VCPUS {
            vcpu::reset(
                vcpu::idx(slot, k),
                if k == 0 {
                    vcpu::ST_ONLINE
                } else {
                    vcpu::ST_OFF
                },
            );
        }
        reset_slpt(
            slot,
            Fmt {
                ept: self.backend == Backend::Vmx,
                wb: self.wb,
            },
        );
        private_range(
            slot,
            core::ptr::addr_of!(JOBS) as u64,
            (n * core::mem::size_of::<Job>()) as u64,
        )?;
        private_range(
            slot,
            core::ptr::addr_of!(MAILS) as u64,
            (n * core::mem::size_of::<Mail>()) as u64,
        )?;
        for k in 0..n {
            (*(host_addr(slot, core::ptr::addr_of!(JOBS[k]) as u64) as *mut Job)).seq = 0;
            (*(host_addr(slot, core::ptr::addr_of!(MAILS[k]) as u64) as *mut Mail)).kind = 0;
        }
        let job = &mut *(host_addr(slot, core::ptr::addr_of!(JOBS[0]) as u64) as *mut Job);
        write_job(job, self.backend, src, caps, lim);
        job.vcpus = n as u64;
        job.flags = self.flags;
        let e = Entry {
            rip: guest_main as *const () as u64,
            rsp: stack_top(0),
            cr0: crate::io::read_cr0(),
            cr3: crate::io::read_cr3(),
            cr4: crate::io::read_cr4(),
            efer: crate::io::rdmsr(0xC000_0080),
            gdt: sgdt(),
            idt: sidt(),
        };
        ENTRIES[slot] = e;
        g.booted.store(true, Ordering::SeqCst);
        Ok(e)
    }

    /// 拿一个空槽（Root 用），或者加入同组的一个在跑的 guest：都没有就等，被取消就不等了
    fn acquire_slot(&mut self, host: &dyn Host) -> Result<Use, String> {
        loop {
            for s in 0..self.usable_slots() {
                if BUSY[s]
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
                    .is_ok()
                {
                    return Ok(Use::Slot(s));
                }
            }
            if self.group != 0 && (self.vcpus > 1 || self.max_vcpus > 1) {
                if let Some(mut j) = self.join_hash(self.group) {
                    // 交给这里：句柄扔掉时不再还
                    j.held = false;
                    if let Use::Join(s, k) = j.what {
                        return Ok(Use::Join(s, k));
                    }
                }
            }
            if let Some(why) = host.cancelled() {
                return Err(why);
            }
            crate::sched::sleep_ms(5);
        }
    }

    /// 在槽 `slot` 上开一个 guest，任务在 vCPU 0 上跑（这个线程运行 vCPU 0）
    fn run_boot(
        &mut self,
        slot: usize,
        src: &str,
        caps: &[&str],
        lim: &Limits,
        host: &mut dyn Host,
    ) -> Result<Exec, String> {
        let g = &GUESTS[slot];
        g.active.store(1, Ordering::SeqCst);
        let cfg = self.cfg();
        let v0 = vcpu::idx(slot, 0);
        let r = unsafe {
            match self.boot(slot, src, caps, lim) {
                Ok(e) => match cfg.setup(v0, slot, &e) {
                    Ok(()) => {
                        (*regs_ptr(v0)).0 = [0; 16];
                        vcpu::VCPUS[v0].runner.store(true, Ordering::SeqCst);
                        let r = run_vcpu(cfg, slot, 0, Role::Task(host));
                        vcpu::VCPUS[v0].runner.store(false, Ordering::SeqCst);
                        r
                    }
                    Err(e) => Err(e),
                },
                Err(e) => Err(e),
            }
        };
        self.last_private_pages = unsafe { USED[slot] };
        // vCPU 0 的任务做完了：别的任务还在用这个 guest 时它留着，最后一个走的拆掉
        vcpu::VCPUS[v0].state.store(vcpu::ST_DEAD, Ordering::SeqCst);
        leave_guest(slot);
        r.map(|s| match s {
            Stop::Done(e) => e,
            _ => unreachable!(),
        })
    }

    /// 加入槽 `slot` 的 guest，任务在 AP `k` 上跑（这个线程运行那个 vCPU）
    fn run_join(
        &mut self,
        slot: usize,
        k: usize,
        src: &str,
        caps: &[&str],
        lim: &Limits,
        host: &mut dyn Host,
    ) -> Result<Exec, String> {
        let g = &GUESTS[slot];
        let v = vcpu::idx(slot, k);
        let c = &vcpu::VCPUS[v];
        if src.len() > SRC_BYTES {
            return Err(format!("program larger than {SRC_BYTES} bytes"));
        }
        // 等 AP 上线、bring-up 线程把它停下
        let t0 = crate::clock::millis();
        loop {
            if g.poisoned.load(Ordering::SeqCst) || c.state.load(Ordering::SeqCst) == vcpu::ST_DEAD
            {
                return Err("the shared L2 guest failed".into());
            }
            if c.state.load(Ordering::SeqCst) == vcpu::ST_ONLINE
                && c.runner
                    .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
            {
                break;
            }
            if let Some(why) = host.cancelled() {
                return Err(why);
            }
            if crate::clock::millis() > t0 + 10_000 {
                return Err("the L2 guest's vCPU did not come online".into());
            }
            crate::sched::sleep_ms(2);
        }
        L2_JOINS.fetch_add(1, Ordering::Relaxed);
        crate::println!(
            "[l2] guest slot {slot}: a second task runs on vCPU {k} ({} vCPUs, same namespace)",
            g.vcpus.load(Ordering::Relaxed)
        );
        let r = unsafe {
            // 任务写进 AP 的任务区（开机时已经是私有页），给它送门铃中断
            let job = &mut *(host_addr(slot, core::ptr::addr_of!(JOBS[k]) as u64) as *mut Job);
            let mail = &mut *(host_addr(slot, core::ptr::addr_of!(MAILS[k]) as u64) as *mut Mail);
            write_job(job, self.backend, src, caps, lim);
            job.flags = 0;
            mail.kind = 0;
            job.seq = job.seq.wrapping_add(1);
            vcpu::deliver(v, VEC_JOB);
            run_vcpu(self.cfg(), slot, k, Role::Task(host))
        };
        c.runner.store(false, Ordering::SeqCst);
        if r.is_err() {
            // 做了一半的任务留在 AP 里：这个 vCPU 不再用
            c.state.store(vcpu::ST_DEAD, Ordering::SeqCst);
        }
        c.reserved.store(false, Ordering::SeqCst);
        self.held = false;
        leave_guest(slot);
        r.map(|s| match s {
            Stop::Done(e) => e,
            _ => unreachable!(),
        })
    }
}

unsafe fn write_job(job: &mut Job, backend: Backend, src: &str, caps: &[&str], lim: &Limits) {
    job.intel = (backend == Backend::Vmx) as u64;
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
}

/// SIPI：按启动记录起一个 bring-up 线程运行 AP `v`（直到它进空闲循环）
fn start_ap(cfg: Cfg, slot: usize, k: usize, vec: u8) -> Result<(), String> {
    let g = &GUESTS[slot];
    let rec = host_addr(slot, ((vec as u64) << 12) + REC_OFF + 32 * k as u64) as *const u64;
    let (magic, rip, rsp) = unsafe { (rec.read(), rec.add(1).read(), rec.add(2).read()) };
    let (start, end) = image();
    if magic != BOOT_MAGIC || !(start..end).contains(&rip) || rsp >= GUEST_SIZE {
        return Err(format!("bad AP boot record for vCPU {k}"));
    }
    let mut e = unsafe { ENTRIES[slot] };
    e.rip = rip;
    e.rsp = rsp;
    // AMD：向量页里有蹦床（guest 写了它的魔数）时 AP 真的从 16 位实模式开始；Intel 上实模式要 unrestricted guest，
    // 还是走半虚拟化的启动记录
    let tramp =
        unsafe { (host_addr(slot, ((vec as u64) << 12) + TRAMP_MAGIC_OFF) as *const u64).read() };
    let real =
        cfg.backend == Backend::Svm && REALMODE_AP.load(Ordering::SeqCst) && tramp == TRAMP_MAGIC;
    g.threads.fetch_add(1, Ordering::SeqCst);
    let pin = if any_cpu_backend(cfg.backend) {
        None
    } else {
        Some(0)
    };
    let ok = crate::sched::spawn("l2-vcpu", crate::sched::current_prio(), pin, move || {
        let v = vcpu::idx(slot, k);
        let c = &vcpu::VCPUS[v];
        c.runner.store(true, Ordering::SeqCst);
        let r = unsafe {
            (*regs_ptr(v)).0 = [0; 16];
            let setup = if real {
                svm::sandbox_setup_real(v, slot, vec, &e)
                    .map_err(|c| format!("setting up the L2 guest failed ({c})"))
            } else {
                cfg.setup(v, slot, &e)
            };
            let r = setup.and_then(|()| run_vcpu(cfg, slot, k, Role::Bringup));
            let why = match &r {
                Ok(Stop::RealModeBroken) => Some(String::from(
                    "it ran outside nested paging (this machine does not apply NPT to unpaged guests)",
                )),
                Ok(Stop::RealModeFailed(m)) => Some(format!("the trampoline failed ({m})")),
                _ => None,
            };
            match why {
                Some(why) => {
                    if REALMODE_AP.swap(false, Ordering::SeqCst) {
                        crate::println!("[l2]   an AP started in real mode: {why}; APs use the paravirtual boot record");
                    }
                    (*regs_ptr(v)).0 = [0; 16];
                    cfg.setup(v, slot, &e)
                        .and_then(|()| run_vcpu(cfg, slot, k, Role::Bringup))
                }
                None => {
                    if real && matches!(r, Ok(Stop::Parked)) {
                        L2_REALMODE_APS.fetch_add(1, Ordering::Relaxed);
                    }
                    r
                }
            }
        };
        match r {
            Ok(_) => {}
            Err(m) => {
                crate::println!("[l2] guest slot {slot}: vCPU {k} failed to start: {m}");
                c.state.store(vcpu::ST_DEAD, Ordering::SeqCst);
                GUESTS[slot].poisoned.store(true, Ordering::SeqCst);
                vcpu::VCPUS[vcpu::idx(slot, 0)].ev.notify();
            }
        }
        c.runner.store(false, Ordering::SeqCst);
        GUESTS[slot].threads.fetch_sub(1, Ordering::SeqCst);
    }) != 0;
    if !ok {
        g.threads.fetch_sub(1, Ordering::SeqCst);
        return Err("cannot start a vCPU thread".into());
    }
    Ok(())
}

fn any_cpu_backend(b: Backend) -> bool {
    match b {
        Backend::Svm => svm::SVM_APS.load(Ordering::Relaxed) + 1 >= crate::sched::ncpus(),
        Backend::Vmx => vmx::multi(),
    }
}

/// bring-up 线程运行的 AP 还在实模式蹦床里（AMD：还没开分页，或者还在低 1 MiB 里取指）
fn in_trampoline(cfg: Cfg, v: usize, task: bool) -> bool {
    !task
        && cfg.backend == Backend::Svm
        && vcpu::VCPUS[v].state.load(Ordering::SeqCst) == vcpu::ST_STARTING
        && svm::sandbox_low(v)
}

/// 运行槽 `slot` 的 vCPU `k`，处理它的退出，直到它的任务做完（DONE）或者它停进空闲循环（bring-up）。
fn run_vcpu(cfg: Cfg, slot: usize, k: usize, mut role: Role) -> Result<Stop, String> {
    let g = &GUESTS[slot];
    let v = vcpu::idx(slot, k);
    let c = &vcpu::VCPUS[v];
    let n = g.vcpus.load(Ordering::Relaxed);
    let task = matches!(role, Role::Task(_));
    if task {
        let now = g.tasks_running.fetch_add(1, Ordering::SeqCst) + 1;
        L2_MAX_TASK_VCPUS.fetch_max(now, Ordering::SeqCst);
    }
    struct Running<'a>(&'a GuestCtl, bool, Cfg, usize);
    impl Drop for Running<'_> {
        fn drop(&mut self) {
            if self.1 {
                self.0.tasks_running.fetch_sub(1, Ordering::SeqCst);
            }
            // 没有线程运行这个 vCPU 了：Intel 上在这个 CPU 上 VMCLEAR 它，下一个运行它的线程在哪个 CPU 上都行
            if self.2.backend == Backend::Vmx {
                vmx::sandbox_release(self.3);
            }
        }
    }
    let _running = Running(g, task, cfg, v);
    // 实模式蹦床的看门狗：从实模式开始的 AP 过了这么久还在蹦床里（低 1 MiB、没开分页），就当蹦床失败
    // （比如在实模式里出了异常、跳进全 0 的中断向量表里打转，不会自己退出），退回半虚拟化的启动记录
    let t0 = crate::clock::millis();
    let mail =
        unsafe { &mut *(host_addr(slot, core::ptr::addr_of!(MAILS[k]) as u64) as *mut Mail) };
    let fail = |m: String| -> Result<Stop, String> {
        // guest 自己出了问题（不是被取消）：同一个 guest 上的别的任务也不能再信它
        g.poisoned.store(true, Ordering::SeqCst);
        for j in 0..n {
            vcpu::VCPUS[vcpu::idx(slot, j)].ev.notify();
        }
        Err(m)
    };
    for _ in 0..MAX_EXITS {
        if g.poisoned.load(Ordering::SeqCst) {
            return Err("the shared L2 guest failed on another vCPU".into());
        }
        if !task && g.stopping.load(Ordering::SeqCst) {
            return Ok(Stop::Parked);
        }
        // VM 退出后 VMX 把 RFLAGS 设成 0x2（关中断）：恢复成进去之前的样子，
        // 这个线程照样能被时钟中断抢占（guest 自己一直关着中断，外部中断留到退出以后才处理）
        let irq = crate::sync::irq_enabled();
        let exit = cfg.run(v);
        crate::sync::irq_restore(irq);
        match exit {
            Exit::Hypercall => {}
            // 外部中断：上面开中断时已经处理了（可能在这里被抢占、换了 CPU），接着跑
            Exit::Interrupt => {
                L2_INTR_EXITS.fetch_add(1, Ordering::Relaxed);
                if crate::clock::millis() > t0 + TRAMP_TIMEOUT_MS && in_trampoline(cfg, v, task) {
                    return Ok(Stop::RealModeFailed(format!(
                        "still in the trampoline after {TRAMP_TIMEOUT_MS} ms"
                    )));
                }
                continue;
            }
            Exit::Io(port) => {
                return fail(format!(
                    "guest did port I/O on {port:#x} (it crashed or misbehaved)"
                ))
            }
            Exit::Msr(write) => {
                let regs = unsafe { &mut (*regs_ptr(v)).0 };
                let ecx = regs[2] as u32;
                let val = (regs[3] << 32) | (cfg.rax(v) & 0xFFFF_FFFF);
                // EFER：读的是 vCPU 0 进入时的值（AP 的蹦床要它），写只在 AMD 上（蹦床开 LME），Intel 上照旧让任务失败
                if ecx == 0xC000_0080 && (!write || cfg.backend == Backend::Svm) {
                    if write {
                        svm::sandbox_set_efer(v, val);
                    } else {
                        let efer = unsafe { ENTRIES[slot].efer };
                        cfg.set_rax(v, efer & 0xFFFF_FFFF);
                        regs[3] = efer >> 32;
                    }
                    cfg.skip(v, 2);
                    continue;
                }
                let mut icr = vcpu::Icr::Done;
                match vcpu::msr(v, vcpu::idx(slot, 0), n, write, ecx, val, &mut icr) {
                    Ok(r) => {
                        if !write {
                            cfg.set_rax(v, r & 0xFFFF_FFFF);
                            unsafe { (*regs_ptr(v)).0[3] = r >> 32 };
                        }
                        cfg.skip(v, 2);
                        if let vcpu::Icr::Start(t, vec) = icr {
                            if let Err(m) = start_ap(cfg, slot, t - vcpu::idx(slot, 0), vec) {
                                return fail(m);
                            }
                        }
                        continue;
                    }
                    Err(()) => return fail(format!("guest accessed MSR {ecx:#x}")),
                }
            }
            // 窗口里的页都映射着：缺页只可能是写只读的模板页，复制一份私有页再继续
            Exit::Fault(a) if a < GUEST_SIZE => {
                if let Err(m) = cow_fault(slot, k, a) {
                    return fail(m);
                }
                continue;
            }
            Exit::Fault(a) if in_trampoline(cfg, v, task) => {
                return Ok(Stop::RealModeFailed(format!("nested page fault at {a:#x}")))
            }
            Exit::Fault(a) => {
                return fail(format!(
                    "guest touched memory outside its sandbox at {a:#x}"
                ))
            }
            Exit::Hlt => {
                if !task && cfg.backend == Backend::Svm && svm::sandbox_real_mode(v) {
                    return Ok(Stop::RealModeBroken);
                }
                if in_trampoline(cfg, v, task) {
                    return Ok(Stop::RealModeFailed("HLT".into()));
                }
                cfg.skip(v, 1);
                vcpu::poll_timer(v);
                if vcpu::has_irr(v) {
                    continue;
                }
                if !task {
                    // AP 进了空闲循环：上线了，停下（任务来了由任务线程接着运行它）
                    c.state.store(vcpu::ST_ONLINE, Ordering::SeqCst);
                    return Ok(Stop::Parked);
                }
                // guest 的定时器开着（guest 在 sleep 或者拿定时器当超时）：睡到它到期，没有 30 秒的限制
                if n == 1 && !vcpu::timer_armed(v) {
                    return fail("guest halted without a result".into());
                }
                // 等中断（别的 vCPU 的 IPI、自己的定时器、NMI）：睡着，不占 CPU；顺便发心跳、看取消
                vcpu::HLT_SLEEPS.fetch_add(1, Ordering::Relaxed);
                let t0 = crate::clock::millis();
                loop {
                    let seen = c.ev.seq();
                    vcpu::poll_timer(v);
                    if vcpu::has_irr(v) || g.poisoned.load(Ordering::SeqCst) {
                        break;
                    }
                    if let Role::Task(h) = &mut role {
                        h.tick();
                        if let Some(why) = h.cancelled() {
                            return Err(why);
                        }
                    }
                    let timer = vcpu::timer_armed(v);
                    if !timer && crate::clock::millis() > t0 + 30_000 {
                        return fail("the L2 guest's vCPU waited 30 s for an interrupt".into());
                    }
                    // 最多睡 20 ms（心跳、取消），定时器先到期时睡到那时
                    let ms = if timer {
                        vcpu::timer_left_ms(v).unwrap_or(20).clamp(1, 20)
                    } else {
                        20
                    };
                    c.ev.wait(seen, ms);
                }
                continue;
            }
            Exit::Shutdown if in_trampoline(cfg, v, task) => {
                return Ok(Stop::RealModeFailed("triple fault".into()))
            }
            Exit::Other(x) if in_trampoline(cfg, v, task) => {
                return Ok(Stop::RealModeFailed(format!("exit {x:#x}")))
            }
            Exit::Shutdown => return fail("guest triple-faulted".into()),
            Exit::Other(x) => return fail(format!("unexpected exit {x:#x}")),
        }
        // hypercall：看邮箱
        cfg.skip(v, 3);
        let Role::Task(host) = &mut role else {
            return fail("guest made a hypercall from a vCPU without a task".into());
        };
        let nb = (mail.len as usize).min(MAIL_BYTES);
        let req = mail.buf[..nb].to_vec();
        let mut r = Rd(&req);
        match mail.kind {
            K_TICK => {
                host.tick();
                mail.len = 0;
                if let Some(why) = host.cancelled() {
                    return Err(why);
                }
            }
            K_TOOL => {
                let (Some(name), Some(argc)) = (r.str(), r.u32()) else {
                    return fail("bad tool request from guest".into());
                };
                let Some(tool) = Tool::from_word(&name) else {
                    return fail("unknown tool from guest".into());
                };
                let mut args = Vec::new();
                for _ in 0..argc.min(16) {
                    match r.val() {
                        Some(a) => args.push(a),
                        None => return fail("bad tool argument from guest".into()),
                    }
                }
                let mut o = Vec::new();
                match host.call(tool, args) {
                    Ok(None) => o.push(0),
                    Ok(Some(x)) => {
                        o.push(1);
                        put_val(&mut o, &x);
                    }
                    Err(e) => {
                        o.push(2);
                        put_str(&mut o, &e);
                    }
                }
                let nb = o.len().min(MAIL_BYTES);
                mail.buf[..nb].copy_from_slice(&o[..nb]);
                mail.len = nb as u64;
            }
            K_DONE => {
                let result = match r.u8() {
                    Some(0) => Ok(()),
                    Some(1) => Err(r.str().unwrap_or_default()),
                    _ => return fail("bad result from guest".into()),
                };
                let out = r.str().unwrap_or_default();
                let fuel_used = r.u64().unwrap_or(0);
                let mut stack = Vec::new();
                for _ in 0..r.u32().unwrap_or(0) {
                    match r.val() {
                        Some(x) => stack.push(x),
                        None => break,
                    }
                }
                return Ok(Stop::Done(Exec {
                    result,
                    out,
                    fuel_used,
                    stack,
                }));
            }
            x => return fail(format!("unknown hypercall {x}")),
        }
    }
    fail("guest exceeded the exit budget".into())
}

impl Isolator for L2Runtime {
    fn kind(&self) -> &'static str {
        "l2"
    }

    /// 还有空槽时给一个只用那个槽的运行时（几个 L2 任务同时跑）；扔掉它时槽空出来
    fn split(&mut self) -> Option<alloc::boxed::Box<dyn Isolator>> {
        if self.what != Use::Root {
            return None;
        }
        let n = self.usable_slots();
        let s = (1..n).chain(0..1.min(n)).find(|&s| {
            BUSY[s]
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
        })?;
        Some(alloc::boxed::Box::new(self.handle(Use::Slot(s))))
    }

    /// 先要空槽；没有空槽时加入同一组（命名空间）在跑、还有空 vCPU 的 guest
    fn split_for(&mut self, group: &str) -> Option<alloc::boxed::Box<dyn Isolator>> {
        if self.what != Use::Root {
            return None;
        }
        self.group = group_hash(group);
        if let Some(h) = self.split() {
            return Some(h);
        }
        self.join(group)
            .map(|h| alloc::boxed::Box::new(h) as alloc::boxed::Box<dyn Isolator>)
    }

    /// 每个槽、每个 vCPU 都经句柄发出去：没有句柄可给时任务等着，不独占运行时本身
    fn shared(&self) -> bool {
        self.what == Use::Root
    }

    /// Pod 要几个 vCPU（0 是没说）：下一个在这个句柄上开机的 guest 按它定（加入别的 guest 时不管）
    fn want_vcpus(&mut self, n: usize) {
        self.want = n;
    }

    /// AMD 上 guest 能在任何 CPU 上跑（每个 CPU 都开了 SVM）；Intel 上每个 CPU 都 VMXON 成功时也一样，
    /// 否则绑在启动处理器上
    fn any_cpu(&self) -> bool {
        any_cpu_backend(self.backend)
    }

    fn run(
        &mut self,
        src: &str,
        caps: &[&str],
        lim: &Limits,
        host: &mut dyn Host,
    ) -> Result<Exec, String> {
        self.tasks += 1;
        // 同时在跑的 guest 任务数（测试看几个槽是不是真的同时用上了）
        let now = L2_RUNNING.fetch_add(1, Ordering::AcqRel) + 1;
        L2_MAX_RUNNING.fetch_max(now, Ordering::AcqRel);
        struct Running;
        impl Drop for Running {
            fn drop(&mut self) {
                L2_RUNNING.fetch_sub(1, Ordering::AcqRel);
            }
        }
        let _running = Running;
        match self.what {
            Use::Root => match self.acquire_slot(host)? {
                Use::Slot(s) => {
                    let r = self.run_boot(s, src, caps, lim, host);
                    // 运行时本身：下一个任务的 Pod 自己再说要几个 vCPU
                    self.want = 0;
                    r
                }
                Use::Join(s, k) => {
                    let mut j = self.handle(Use::Join(s, k));
                    let r = j.run_join(s, k, src, caps, lim, host);
                    self.last_private_pages = j.last_private_pages;
                    self.want = 0;
                    r
                }
                Use::Root => unreachable!(),
            },
            Use::Slot(s) => {
                if !self.held {
                    while BUSY[s]
                        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
                        .is_err()
                    {
                        if let Some(why) = host.cancelled() {
                            return Err(why);
                        }
                        crate::sched::sleep_ms(5);
                    }
                }
                // 槽交给 guest：最后一个用它的任务走的时候放掉
                self.held = false;
                self.run_boot(s, src, caps, lim, host)
            }
            Use::Join(s, k) => {
                if !self.held {
                    return Err("this vCPU handle was already used".into());
                }
                self.run_join(s, k, src, caps, lim, host)
            }
        }
    }
}
