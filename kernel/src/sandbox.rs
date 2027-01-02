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
/// `par`：要几个线上下文（回复给了哪几个）、线跑完了还回去
const K_PAR: u64 = 4;
const K_PAR_END: u64 = 5;
/// 检查点（Pod 的 `spec.agent.checkpoint`）：guest 里的虚拟机在每次工具调用成功以后把自己的状态序列化成
/// 和 L1 一样的检查点（`ak_vm` 的快照），一块一块经邮箱交给 L1（`K_CKPT`：总长、偏移、这一块），
/// L1 拼好后交给任务的 TaskHost 发给控制面（和 L1 的任务一样增量地发）。开始时 guest 一块一块要
/// 接着跑的检查点（`K_RESUME`：偏移 → 总长、这一块；总长 0 是从头跑），用不了时告诉 L1（`K_DISCARD`）
const K_CKPT: u64 = 6;
const K_RESUME: u64 = 7;
const K_DISCARD: u64 = 8;
/// 检查点在 guest 里最多多大（再大的不往 L1 送；L1 的 TaskHost 另外只存 384 KiB 以内的）
const CKPT_MAX: usize = 1 << 20;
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

#[repr(C, align(4096))]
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
    /// 下面这些是 guest 里的线程用的（L1 写、guest 读）：这个上下文的线程在哪个 vCPU 上跑、
    /// 是任务还是 `par` 的线（J_TASK / J_LANE）、线属于哪个任务上下文、回复计数（L1 每回复一次异步的
    /// hypercall 加一）、杀掉计数（L1 加一：guest 收掉这个线程）
    vcpu: u64,
    kind: u64,
    owner: u64,
    reply: u64,
    kill: u64,
}
pub const F_TIMER_TEST: u64 = 1;
/// 标志 bit 1：vCPU 0 先把本地 APIC 切到 xAPIC 模式（MMIO），定时器自检和 SMP 启动都经 MMIO
pub const F_XAPIC: u64 = 2;
/// 标志 bit 2：在跑程序之前量 guest 忙着的时候定时器中断晚到多少（结果放在输出的第一行）
pub const F_TPREC: u64 = 4;
/// 标志 bit 3：这个任务做检查点（每次工具调用成功以后 K_CKPT），开始时先问 L1 有没有要接着跑的检查点
pub const F_CKPT: u64 = 8;
const J_TASK: u64 = 0;
const J_LANE: u64 = 1;

#[repr(C, align(4096))]
struct Mail {
    kind: u64,
    len: u64,
    buf: [u8; MAIL_BYTES],
}

/// 一个 guest 最多几个任务上下文（任务区、邮箱、栈，各占自己的页）：vCPU 0 的任务、加入这个 guest 的任务
/// （在空着的 AP 上，或者在已经有任务的 vCPU 上当第二个 guest 线程）、`par` 的线
pub const MAX_CTX: usize = 8;

// 这些静态量在 L1 里不用，只是占住地址：guest 看到的是它自己那份副本。每个任务上下文一份任务区、邮箱和栈
static mut JOBS: [Job; MAX_CTX] = [const {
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
        vcpu: 0,
        kind: 0,
        owner: 0,
        reply: 0,
        kill: 0,
    }
}; MAX_CTX];
static mut MAILS: [Mail; MAX_CTX] = [const {
    Mail {
        kind: 0,
        len: 0,
        buf: [0; MAIL_BYTES],
    }
}; MAX_CTX];
#[repr(C, align(16))]
struct Stack([u8; STACK_BYTES]);
static mut STACKS: [Stack; MAX_CTX] = [const { Stack([0; STACK_BYTES]) }; MAX_CTX];
/// 每个 vCPU 的空闲循环的栈（AP 从这里启动；vCPU 0 的空闲循环第一次要用时才建）
const IDLE_STACK_BYTES: usize = 64 * 1024;
#[repr(C, align(16))]
struct IdleStack([u8; IDLE_STACK_BYTES]);
static mut IDLE_STACKS: [IdleStack; MAX_VCPUS] =
    [const { IdleStack([0; IDLE_STACK_BYTES]) }; MAX_VCPUS];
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
/// 每个 vCPU 收到的 IPI 和门铃中断（最低优先级投递的自检看是哪个 vCPU 收到的）
static GUEST_VCPU_IRQS: [AtomicU64; MAX_VCPUS] = [const { AtomicU64::new(0) }; MAX_VCPUS];

// ------------------------------------------------------------------ 编码
// 值的二进制编码在 ak-vm 里（整数、字符串、浮点、列表、映射），guest 和 L1 共用
use ak_vm::wire::{put_str, put_u32, put_val, Rd};

// ------------------------------------------------------------------ guest 里的线程
//
// 一个 vCPU 上可以有几个 guest 线程（每个任务上下文一个：vCPU 0 的任务、加入的任务、`par` 的线），由 guest 自己的
// 调度器按自己的本地 APIC 定时器（TSC-deadline 模式，时间片 SLICE_MS）抢占着轮流跑。所有中断入口都经过同一段
// 能换栈的代码：存下全部通用寄存器，交给 `guest_isr`，它返回接着跑哪个线程的栈（iretq 恢复那个线程）。
// 线程等 L1（异步的 hypercall）、`sleep`、等 `par` 的线时让出（`int VEC_YIELD`），L1 回复时送门铃中断叫醒它。
// 一个线程只在一个 vCPU 上跑（L1 分配上下文时定）。没有线程能跑时这个 vCPU 进自己的空闲循环（`sti; hlt`）。

/// 线程让出 CPU 的软中断
const VEC_YIELD: u8 = 0xED;
/// 时间片：同一个 vCPU 上有别的线程等着时，跑了这么久就换
pub const SLICE_MS: u64 = 4;
const G_FREE: u8 = 0;
const G_READY: u8 = 1;
const G_RUN: u8 = 2;
/// 等 L1 回复（异步的 hypercall）
const G_WAIT: u8 = 3;
const G_SLEEP: u8 = 4;
/// 等 `par` 的线跑完
const G_PAR: u8 = 5;
/// 退出了（换走以后变成 G_FREE）
const G_EXIT: u8 = 6;
/// “空闲循环”（不是哪个上下文）
const IDLE: usize = usize::MAX;

struct GThread {
    state: core::sync::atomic::AtomicU8,
    vcpu: AtomicUsize,
    rsp: AtomicU64,
    /// 等回复时：开始等的时候的回复计数
    want: AtomicU64,
    /// `sleep` 到哪个 TSC
    wake: AtomicU64,
    /// 线程开始时的杀掉计数
    kill: AtomicU64,
}
static GT: [GThread; MAX_CTX] = [const {
    GThread {
        state: core::sync::atomic::AtomicU8::new(G_FREE),
        vcpu: AtomicUsize::new(0),
        rsp: AtomicU64::new(0),
        want: AtomicU64::new(0),
        wake: AtomicU64::new(0),
        kill: AtomicU64::new(0),
    }
}; MAX_CTX];
/// 每个上下文最近一次开始的任务编号（JOBS[t].seq）
static GSEEN: [AtomicU64; MAX_CTX] = [const { AtomicU64::new(0) }; MAX_CTX];
/// 每个 vCPU：正在跑的上下文（IDLE 是空闲循环）、空闲循环存下的栈、刚退出还在它栈上的上下文、
/// 当前线程的时间片从哪个 TSC 开始、调度器设的定时器截止时间（0 是没设）、是不是 xAPIC 模式
static GCUR: [AtomicUsize; MAX_VCPUS] = [const { AtomicUsize::new(IDLE) }; MAX_VCPUS];
static GIDLE: [AtomicU64; MAX_VCPUS] = [const { AtomicU64::new(0) }; MAX_VCPUS];
static GZOMBIE: [AtomicUsize; MAX_VCPUS] = [const { AtomicUsize::new(IDLE) }; MAX_VCPUS];
static GSLICE: [AtomicU64; MAX_VCPUS] = [const { AtomicU64::new(0) }; MAX_VCPUS];
static GARMED: [AtomicU64; MAX_VCPUS] = [const { AtomicU64::new(0) }; MAX_VCPUS];
static GXAPIC: [AtomicBool; MAX_VCPUS] = [const { AtomicBool::new(false) }; MAX_VCPUS];
/// guest 里的统计（L1 的测试经 host_addr 读）：换线程的次数、其中时间片到了被抢占的次数、在 vCPU 0 以外跑的线数
static G_SWITCHES: AtomicU64 = AtomicU64::new(0);
static G_PREEMPTS: AtomicU64 = AtomicU64::new(0);
static G_REMOTE_LANES: AtomicU64 = AtomicU64::new(0);

unsafe fn jrd(p: *const u64) -> u64 {
    p.read_volatile()
}

/// 当前的 vCPU（按栈指针在哪个上下文的栈、哪个空闲栈里找，不用退出到 L1；找不到时读模拟的 APIC ID）
unsafe fn gt_vcpu_of(rsp: u64) -> usize {
    let s0 = core::ptr::addr_of!(STACKS) as u64;
    if rsp > s0 && rsp <= s0 + (STACK_BYTES * MAX_CTX) as u64 {
        let t = ((rsp - 1 - s0) / STACK_BYTES as u64) as usize;
        return GT[t].vcpu.load(Ordering::Relaxed).min(MAX_VCPUS - 1);
    }
    let i0 = core::ptr::addr_of!(IDLE_STACKS) as u64;
    if rsp > i0 && rsp <= i0 + (IDLE_STACK_BYTES * MAX_VCPUS) as u64 {
        return ((rsp - 1 - i0) / IDLE_STACK_BYTES as u64) as usize;
    }
    (guest_rdmsr(0x802) as usize).min(MAX_VCPUS - 1)
}

unsafe fn gt_me() -> usize {
    let rsp: u64;
    asm!("mov {}, rsp", out(reg) rsp, options(nomem, nostack, preserves_flags));
    gt_vcpu_of(rsp)
}

fn idle_top(k: usize) -> u64 {
    unsafe { core::ptr::addr_of!(IDLE_STACKS[k]) as u64 + IDLE_STACK_BYTES as u64 - 8 }
}

fn slice_tsc() -> u64 {
    SLICE_MS * crate::clock::tsc_per_ms().max(1)
}

/// 在栈顶 `top` 下面摆一个“被中断时”的现场：iretq 以后从 `entry(arg)` 开始，栈指针是 `top`
unsafe fn gt_frame(top: u64, entry: u64, arg: u64, rflags: u64) -> u64 {
    let f = (top - 8 - 20 * 8) & !0xF;
    let p = f as *mut u64;
    for i in 0..15 {
        p.add(i).write(0);
    }
    // 现场的顺序见 ak_guest_isr：r15 … r8、rbp、rdi、rsi、rdx、rcx、rbx、rax，然后是 iret 帧
    p.add(9).write(arg);
    p.add(15).write(entry);
    p.add(16).write(0x08);
    p.add(17).write(rflags);
    p.add(18).write(top);
    p.add(19).write(0x10);
    f
}

/// 挑 vCPU `me` 上下一个能跑的线程（从 `cur` 后面开始轮，最后才轮到 `cur` 自己）
fn gt_pick(me: usize, cur: usize) -> Option<usize> {
    let start = if cur == IDLE { 0 } else { cur + 1 };
    (0..MAX_CTX).map(|i| (start + i) % MAX_CTX).find(|&t| {
        GT[t].vcpu.load(Ordering::Relaxed) == me && GT[t].state.load(Ordering::SeqCst) == G_READY
    })
}

unsafe fn par_done(t: usize) -> bool {
    let pj = &*core::ptr::addr_of!(PARS[t]);
    pj.finished.load(Ordering::SeqCst) >= pj.count.load(Ordering::SeqCst)
}

/// 看 vCPU `me` 的上下文：L1 新派来的任务（任务编号变了）起成线程，被杀掉的收掉，等的东西到了的变成能跑
unsafe fn gt_scan(me: usize, cur: usize, now: u64) {
    for t in 0..MAX_CTX {
        let st = GT[t].state.load(Ordering::SeqCst);
        let jv = jrd(core::ptr::addr_of!(JOBS[t].vcpu));
        let seq = jrd(core::ptr::addr_of!(JOBS[t].seq));
        if st == G_FREE && jv == me as u64 && seq != GSEEN[t].load(Ordering::Relaxed) {
            GSEEN[t].store(seq, Ordering::Relaxed);
            GT[t].vcpu.store(me, Ordering::Relaxed);
            GT[t]
                .kill
                .store(jrd(core::ptr::addr_of!(JOBS[t].kill)), Ordering::Relaxed);
            let f = gt_frame(
                stack_top(t),
                guest_thread_main as *const () as u64,
                t as u64,
                0x202,
            );
            GT[t].rsp.store(f, Ordering::Relaxed);
            GT[t].state.store(G_READY, Ordering::SeqCst);
            continue;
        }
        if st == G_FREE || st == G_EXIT || GT[t].vcpu.load(Ordering::Relaxed) != me {
            continue;
        }
        if jrd(core::ptr::addr_of!(JOBS[t].kill)) != GT[t].kill.load(Ordering::Relaxed) {
            // L1 杀掉了它（任务被取消）：正在跑的等换走以后再收
            GT[t]
                .state
                .store(if t == cur { G_EXIT } else { G_FREE }, Ordering::SeqCst);
            continue;
        }
        let ready = match st {
            G_WAIT => jrd(core::ptr::addr_of!(JOBS[t].reply)) != GT[t].want.load(Ordering::SeqCst),
            G_SLEEP => now >= GT[t].wake.load(Ordering::SeqCst),
            G_PAR => par_done(t),
            _ => false,
        };
        if ready {
            GT[t].state.store(G_READY, Ordering::SeqCst);
        }
    }
}

/// 按 vCPU `me` 现在的线程重新设调度器的定时器：有别的线程等着时设到时间片结束，有睡着的线程时设到最早醒的那个，
/// 都没有就撤掉。只碰自己设的（guest 的定时器自检自己设的定时器不管）
unsafe fn gt_rearm(me: usize) {
    let cur = GCUR[me].load(Ordering::Relaxed);
    let mut dl = 0u64;
    if cur != IDLE && GT[cur].state.load(Ordering::SeqCst) == G_RUN && gt_pick(me, cur).is_some() {
        dl = GSLICE[me].load(Ordering::Relaxed) + slice_tsc();
    }
    for t in 0..MAX_CTX {
        if GT[t].vcpu.load(Ordering::Relaxed) == me && GT[t].state.load(Ordering::SeqCst) == G_SLEEP
        {
            let w = GT[t].wake.load(Ordering::SeqCst).max(1);
            dl = if dl == 0 { w } else { dl.min(w) };
        }
    }
    let armed = GARMED[me].load(Ordering::Relaxed);
    if dl == armed {
        return;
    }
    if dl == 0 {
        guest_wrmsr(vcpu::MSR_TSC_DEADLINE, 0);
    } else {
        if armed == 0 {
            apic_wr(
                me,
                vcpu::X2_LVT_TIMER,
                VEC_TIMER as u64 | vcpu::TIMER_DEADLINE as u64,
            );
        }
        guest_wrmsr(vcpu::MSR_TSC_DEADLINE, dl);
    }
    GARMED[me].store(dl, Ordering::Relaxed);
}

/// guest 的调度：存下被打断的线程的栈，挑下一个（被抢占、让出、退出、被杀、空闲时有活来了），返回它的栈
unsafe fn gt_schedule(me: usize, kind: u64, rsp: u64) -> u64 {
    // 不用锁：一个 vCPU 的调度状态（GCUR、GIDLE、GZOMBIE、GSLICE、GARMED 和派给它的上下文）只有它自己在中断里
    // （关着中断）碰；别的 vCPU 不碰它的。一把全局锁的话，拿着锁的 vCPU 的 L1 线程被换下去时（一个 CPU、优先级不同），
    // 别的 vCPU 会在锁上一直转
    let now = crate::clock::rdtsc();
    let cur = GCUR[me].load(Ordering::Relaxed);
    if cur == IDLE {
        GIDLE[me].store(rsp, Ordering::Relaxed);
    } else {
        GT[cur].rsp.store(rsp, Ordering::Relaxed);
    }
    // 上一次退出的线程：现在已经不在它的栈上了，上下文可以再用
    let z = GZOMBIE[me].swap(IDLE, Ordering::SeqCst);
    if z != IDLE && z != cur {
        GT[z].state.store(G_FREE, Ordering::SeqCst);
    }
    if kind == 1 {
        let a = GARMED[me].load(Ordering::Relaxed);
        if a != 0 && now >= a {
            GARMED[me].store(0, Ordering::Relaxed);
        }
    }
    gt_scan(me, cur, now);
    let cs = if cur == IDLE {
        G_FREE
    } else {
        GT[cur].state.load(Ordering::SeqCst)
    };
    let mut next = cur;
    if cur == IDLE || cs != G_RUN {
        next = gt_pick(me, cur).unwrap_or(IDLE);
    } else if now.wrapping_sub(GSLICE[me].load(Ordering::Relaxed)) >= slice_tsc() {
        if let Some(n) = gt_pick(me, cur) {
            GT[cur].state.store(G_READY, Ordering::SeqCst);
            G_PREEMPTS.fetch_add(1, Ordering::Relaxed);
            next = n;
        }
    }
    if next != cur {
        if cur != IDLE && GT[cur].state.load(Ordering::SeqCst) == G_EXIT {
            GZOMBIE[me].store(cur, Ordering::SeqCst);
        }
        G_SWITCHES.fetch_add(1, Ordering::Relaxed);
        GCUR[me].store(next, Ordering::Relaxed);
        GSLICE[me].store(now, Ordering::Relaxed);
    }
    let new = if next == IDLE {
        let r = GIDLE[me].load(Ordering::Relaxed);
        if r != 0 {
            r
        } else {
            // vCPU 0 第一次没有线程能跑：在它的空闲栈上建空闲循环
            gt_frame(
                idle_top(me),
                guest_idle_main as *const () as u64,
                me as u64,
                0x2,
            )
        }
    } else {
        GT[next].state.store(G_RUN, Ordering::SeqCst);
        GT[next].rsp.load(Ordering::Relaxed)
    };
    gt_rearm(me);
    new
}

/// 当前线程（上下文 `t`）进入状态 `state` 并让出 CPU（等的东西到了以后再从这里接着跑）
unsafe fn gt_block(t: usize, state: u8) {
    let f = crate::sync::irq_save();
    GT[t].state.store(state, Ordering::SeqCst);
    asm!("int 0xED", options(nostack));
    crate::sync::irq_restore(f);
}

/// 线程结束：换走以后它的上下文空出来
unsafe fn gt_exit(t: usize) -> ! {
    crate::sync::irq_save();
    GT[t].state.store(G_EXIT, Ordering::SeqCst);
    asm!("int 0xED", options(nostack));
    loop {
        asm!("hlt");
    }
}

/// 新线程的入口：任务或者 `par` 的线
extern "C" fn guest_thread_main(t: u64) -> ! {
    let t = t as usize;
    unsafe {
        if jrd(core::ptr::addr_of!(JOBS[t].kind)) == J_LANE {
            lane_worker(t);
        } else {
            guest_run_job(t);
        }
        gt_exit(t)
    }
}

/// vCPU `k` 的空闲循环：看有没有线程能跑（让出时调度器会换过去），没有就 `sti; hlt` 等中断
extern "C" fn guest_idle_main(_k: u64) -> ! {
    loop {
        unsafe {
            asm!("int 0xED", options(nostack));
            asm!("sti", "hlt", "cli", options(nomem, nostack));
        }
    }
}

// ------------------------------------------------------------------ guest 侧

/// hypercall：RDI 是发起的上下文。L1 回 RAX = 0（回复已经在邮箱里）或 1（L1 的另一个线程在处理，等门铃）
fn hypercall(ctx: usize) -> u64 {
    let r: u64;
    unsafe {
        if (*core::ptr::addr_of!(JOBS[0])).intel != 0 {
            asm!("vmcall", inout("rax") 0u64 => r, in("rdi") ctx, options(nostack));
        } else {
            asm!("vmmcall", inout("rax") 0u64 => r, in("rdi") ctx, options(nostack));
        }
    }
    r
}

unsafe fn mail_send(id: usize, kind: u64, payload: &[u8]) -> Vec<u8> {
    let m = &mut *core::ptr::addr_of_mut!(MAILS[id]);
    let n = payload.len().min(MAIL_BYTES);
    m.buf[..n].copy_from_slice(&payload[..n]);
    m.len = n as u64;
    m.kind = kind;
    let want = jrd(core::ptr::addr_of!(JOBS[id].reply));
    let r = hypercall(id);
    if kind == K_DONE {
        return Vec::new();
    }
    if r == 1 {
        // 异步：L1 里这个任务自己的线程在处理，回复时加回复计数、送门铃。等着的时候这个 vCPU 跑别的线程
        while jrd(core::ptr::addr_of!(JOBS[id].reply)) == want {
            GT[id].want.store(want, Ordering::SeqCst);
            gt_block(id, G_WAIT);
        }
    }
    let n = (m.len as usize).min(MAIL_BYTES);
    m.buf[..n].to_vec()
}

/// guest 里的任务宿主：工具调用和心跳经这个上下文自己的邮箱回到 L1（L1 交给这个任务自己的 TaskHost）。
/// `lane` 是 `par` 的线（线里不再开 `par`）
struct GuestHost {
    ctx: usize,
    lane: bool,
}
impl Host for GuestHost {
    fn call(&mut self, tool: Tool, args: Vec<Value>) -> Result<Option<Value>, String> {
        // sleep 在 guest 里用自己的 APIC 定时器睡（TSC-deadline），不经 hypercall：这个 vCPU 这时跑别的线程，
        // 没有别的线程时 HLT，L1 那边运行这个 vCPU 的线程睡到定时器到期（照样发心跳、看取消）
        // 做检查点的任务的 sleep 照 L1 的样子经 L1（占一个调用编号、过 tool.call Hook 和预算），这样调用编号和在
        // L1 里跑时一样，检查点在两边都能接着跑
        if tool == Tool::Sleep && !ckpt_mode(self.ctx) {
            let ms = match args.first() {
                Some(Value::Int(n)) => (*n).clamp(0, 86_400_000) as u64,
                _ => return Err("sleep needs a number of milliseconds".into()),
            };
            unsafe { guest_sleep(self.ctx, ms) };
            return Ok(None);
        }
        let mut o = Vec::new();
        put_str(&mut o, tool.name());
        put_u32(&mut o, args.len() as u32);
        for a in &args {
            put_val(&mut o, a);
        }
        let reply = unsafe { mail_send(self.ctx, K_TOOL, &o) };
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
            mail_send(self.ctx, K_TICK, &[]);
        }
    }
    /// 检查点：只在任务的线程上（`par` 的线里不做，`par` 做完以后在任务上做）
    fn wants_checkpoint(&self) -> bool {
        !self.lane && ckpt_mode(self.ctx)
    }
    fn checkpoint(&mut self, state: String) {
        unsafe { guest_send_ckpt(self.ctx, state.as_bytes()) }
    }
    /// `par` 的线放到 guest 的别的 vCPU 上同时跑（见 [`guest_par`]）；guest 只有一个 vCPU 时按顺序跑
    fn par(
        &mut self,
        p: &ak_vm::Program,
        lanes: &[ak_vm::Lane],
        lim: &Limits,
    ) -> Option<Vec<ak_vm::LaneOut>> {
        // 做检查点的任务的 `par` 在 guest 里按顺序跑：线的工具调用都交给任务的宿主，同时跑时编号按到达的先后，
        // 恢复后重跑的 `par` 认不出做过的调用；按顺序时编号是确定的
        if self.lane || ckpt_mode(self.ctx) {
            return None;
        }
        unsafe { guest_par(self, p, lanes, lim) }
    }
}

// ------------------------------------------------------------------ guest 里的 `par`
//
// 任务的线程发 K_PAR 要几个线上下文（L1 挑别的空着的 vCPU，每个 vCPU 一个，写好任务区、送门铃，保证有 L1 线程
// 运行那个 vCPU）。那些 vCPU 上的线线程和发起的线程一起从同一个队列里取线来跑（`run_lane`），线里的工具调用经
// 线自己的邮箱回到 L1、交给这个任务的 TaskHost。线线程做完了给发起线程所在的 vCPU 发 IPI；都做完以后 K_PAR_END
// 把线上下文还给 L1。

struct ParJob {
    prog: *const ak_vm::Program,
    lanes: *const ak_vm::Lane,
    n: usize,
    lim: *const Limits,
    outs: *mut Option<ak_vm::LaneOut>,
    next: AtomicUsize,
    /// L1 给了几个线上下文（给之前是 usize::MAX）、做完了几个
    count: AtomicUsize,
    finished: AtomicUsize,
    parent_vcpu: AtomicUsize,
    active: AtomicBool,
}
static mut PARS: [ParJob; MAX_CTX] = [const {
    ParJob {
        prog: core::ptr::null(),
        lanes: core::ptr::null(),
        n: 0,
        lim: core::ptr::null(),
        outs: core::ptr::null_mut(),
        next: AtomicUsize::new(0),
        count: AtomicUsize::new(0),
        finished: AtomicUsize::new(0),
        parent_vcpu: AtomicUsize::new(0),
        active: AtomicBool::new(false),
    }
}; MAX_CTX];

unsafe fn guest_par(
    h: &mut GuestHost,
    p: &ak_vm::Program,
    lanes: &[ak_vm::Lane],
    lim: &Limits,
) -> Option<Vec<ak_vm::LaneOut>> {
    let n = (jrd(core::ptr::addr_of!(JOBS[0].vcpus)) as usize).clamp(1, MAX_VCPUS);
    let me = h.ctx;
    let pj = &mut *core::ptr::addr_of_mut!(PARS[me]);
    if lanes.len() < 2 || n < 2 || pj.active.load(Ordering::SeqCst) {
        return None;
    }
    let mut outs: Vec<Option<ak_vm::LaneOut>> = (0..lanes.len()).map(|_| None).collect();
    pj.prog = p;
    pj.lanes = lanes.as_ptr();
    pj.n = lanes.len();
    pj.lim = lim;
    pj.outs = outs.as_mut_ptr();
    pj.next.store(0, Ordering::SeqCst);
    pj.count.store(usize::MAX, Ordering::SeqCst);
    pj.finished.store(0, Ordering::SeqCst);
    pj.parent_vcpu
        .store(GT[me].vcpu.load(Ordering::Relaxed), Ordering::SeqCst);
    pj.active.store(true, Ordering::SeqCst);
    let want = (lanes.len() - 1).min(n - 1) as u32;
    let reply = mail_send(me, K_PAR, &want.to_le_bytes());
    let mut r = Rd(&reply);
    let c = r.u32().unwrap_or(0) as usize;
    let ids: Vec<u32> = (0..c).filter_map(|_| r.u32()).collect();
    pj.count.store(ids.len(), Ordering::SeqCst);
    // 发起的线程自己也取线来跑
    loop {
        let i = pj.next.fetch_add(1, Ordering::SeqCst);
        if i >= pj.n {
            break;
        }
        let o = ak_vm::run_lane(p, &lanes[i], lim, h);
        pj.outs.add(i).write(Some(o));
    }
    while !par_done(me) {
        gt_block(me, G_PAR);
    }
    if !ids.is_empty() {
        let mut o = Vec::new();
        put_u32(&mut o, ids.len() as u32);
        for id in &ids {
            put_u32(&mut o, *id);
        }
        mail_send(me, K_PAR_END, &o);
    }
    pj.active.store(false, Ordering::SeqCst);
    outs.into_iter().collect()
}

/// `par` 的线线程（上下文 `l`，属于任务上下文 JOBS[l].owner）：从发起任务的队列里取线来跑
unsafe fn lane_worker(l: usize) {
    let o = (jrd(core::ptr::addr_of!(JOBS[l].owner)) as usize).min(MAX_CTX - 1);
    let pj = &*core::ptr::addr_of!(PARS[o]);
    if !pj.active.load(Ordering::SeqCst) {
        return;
    }
    let mut h = GuestHost { ctx: l, lane: true };
    loop {
        let i = pj.next.fetch_add(1, Ordering::SeqCst);
        if i >= pj.n {
            break;
        }
        let out = ak_vm::run_lane(&*pj.prog, &*pj.lanes.add(i), &*pj.lim, &mut h);
        pj.outs.add(i).write(Some(out));
        G_REMOTE_LANES.fetch_add(1, Ordering::Relaxed);
    }
    pj.finished.fetch_add(1, Ordering::SeqCst);
    // 叫醒发起的线程（它所在的 vCPU 收到 IPI 时看它等的线做完了没有）
    apic_ipi(
        GT[l].vcpu.load(Ordering::Relaxed),
        pj.parent_vcpu.load(Ordering::SeqCst),
        VEC_IPI,
    );
}

/// guest 里：这个上下文的任务做检查点（任务区的 F_CKPT）
fn ckpt_mode(ctx: usize) -> bool {
    unsafe { jrd(core::ptr::addr_of!(JOBS[ctx].flags)) & F_CKPT != 0 }
}

/// guest 里：把检查点一块一块交给 L1（每块前面是总长和偏移）
unsafe fn guest_send_ckpt(id: usize, st: &[u8]) {
    if st.len() > CKPT_MAX {
        // 只告诉 L1 有多大（L1 记一行日志），不送内容
        let mut o = Vec::new();
        put_u32(&mut o, st.len() as u32);
        put_u32(&mut o, u32::MAX);
        mail_send(id, K_CKPT, &o);
        return;
    }
    let chunk = MAIL_BYTES - 16;
    let mut off = 0;
    loop {
        let n = (st.len() - off).min(chunk);
        let mut o = Vec::with_capacity(n + 8);
        put_u32(&mut o, st.len() as u32);
        put_u32(&mut o, off as u32);
        o.extend_from_slice(&st[off..off + n]);
        mail_send(id, K_CKPT, &o);
        off += n;
        if off >= st.len() {
            return;
        }
    }
}

/// guest 里：向 L1 要接着跑的检查点（没有时 None）
unsafe fn guest_fetch_resume(id: usize) -> Option<String> {
    let mut buf: Vec<u8> = Vec::new();
    loop {
        let reply = mail_send(id, K_RESUME, &(buf.len() as u32).to_le_bytes());
        let mut r = Rd(&reply);
        let total = r.u32()? as usize;
        if total == 0 {
            return None;
        }
        let part = reply.get(4..)?;
        if part.is_empty() || total > CKPT_MAX {
            return None;
        }
        buf.extend_from_slice(part);
        if buf.len() >= total {
            buf.truncate(total);
            return String::from_utf8(buf).ok();
        }
    }
}

/// 编译并执行上下文 `id` 的任务区里的程序，结果经 DONE hypercall 交回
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
    let mut pre = String::new();
    if job.flags & F_TPREC != 0 {
        pre = unsafe { guest_timer_precision() };
    }
    if job.flags & F_TIMER_TEST != 0 {
        let t = unsafe { guest_timer_selftest(id) };
        pre = if pre.is_empty() { t } else { pre + "\n" + &t };
    }
    if id == 0 {
        if let Some(x) = unsafe { (*core::ptr::addr_of_mut!(XAPIC_LINE)).take() } {
            pre = if pre.is_empty() { x } else { x + "\n" + &pre };
        }
    }
    let mut h = GuestHost {
        ctx: id,
        lane: false,
    };
    // 做检查点的任务先问 L1 有没有要接着跑的检查点（节点掉线以后重新调度到这里的 Pod）：有就编译以后从那里
    // 接着跑（和 L1 的任务用同一份虚拟机代码、同一个格式），用不了时告诉 L1、从头跑
    let resume = if job.flags & F_CKPT != 0 {
        unsafe { guest_fetch_resume(id) }
    } else {
        None
    };
    let mut e = match resume {
        None => ak_vm::eval(src, &caps, Vec::new(), &lim, &mut h),
        Some(st) => match ak_vm::compile(src, &caps) {
            Err(c) => Exec {
                result: Err(format!("compile: {c}")),
                out: String::new(),
                fuel_used: 0,
                stack: Vec::new(),
            },
            Ok(p) => match ak_vm::resume(&p, &st, &lim, &mut h) {
                Ok(e) => e,
                Err(why) => {
                    let mut o = Vec::new();
                    put_str(&mut o, &why);
                    unsafe { mail_send(id, K_DISCARD, &o) };
                    ak_vm::run(&p, Vec::new(), &lim, &mut h)
                }
            },
        },
    };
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

/// guest 的本地 APIC 的 MMIO 窗口（xAPIC 模式；恒等映射里不缓存的 2 MiB 页）
const GUEST_APIC_MMIO: u64 = 0xFEE0_0000;

/// guest 写本地 APIC 的一个寄存器（按 x2APIC 的 MSR 编号）：vCPU `me` 在 xAPIC 模式时走 MMIO
/// （偏移 = (MSR − 0x800) × 16；ICR 先写高半部分的目标再写低半部分），否则 WRMSR
unsafe fn apic_wr(me: usize, msr: u32, v: u64) {
    if !GXAPIC[me].load(Ordering::Relaxed) || !(0x800..0x900).contains(&msr) {
        return guest_wrmsr(msr, v);
    }
    let off = ((msr - 0x800) as u64) << 4;
    if msr == vcpu::X2_ICR {
        ((GUEST_APIC_MMIO + 0x310) as *mut u32).write_volatile(((v >> 32) as u32) << 24);
        ((GUEST_APIC_MMIO + 0x300) as *mut u32).write_volatile(v as u32);
        return;
    }
    ((GUEST_APIC_MMIO + off) as *mut u32).write_volatile(v as u32);
}

unsafe fn apic_rd(me: usize, msr: u32) -> u64 {
    if !GXAPIC[me].load(Ordering::Relaxed) || !(0x800..0x900).contains(&msr) {
        return guest_rdmsr(msr);
    }
    let off = ((msr - 0x800) as u64) << 4;
    let x = ((GUEST_APIC_MMIO + off) as *const u32).read_volatile() as u64;
    // xAPIC 的 ID 在 bit 24..31
    if msr == 0x802 {
        x >> 24
    } else {
        x
    }
}

/// 从 vCPU `me` 给 vCPU `dest` 发一个固定投递的 IPI
unsafe fn apic_ipi(me: usize, dest: usize, vec: u8) {
    apic_wr(me, vcpu::X2_ICR, (dest as u64) << 32 | vec as u64);
}

// guest 的中断入口（全部向量共用）：存下全部通用寄存器，调 `guest_isr(种类, 栈)`，它返回接着跑的线程的栈
// （可能是别的线程），从那个栈上恢复寄存器、iretq。guest 一直在 ring 0 跑、不换特权级（内核按无 red zone 编译），
// 64 位模式下中断进来时 CPU 先把栈对齐到 16 字节，压 5 个 + 15 个寄存器后 call 时也是对齐的。
// 种类：0 IPI 和门铃、1 定时器、2 APIC 错误、3 NMI、4 让出（`int VEC_YIELD`）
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
    "jmp 2f",
    ".global ak_guest_yield_entry",
    "ak_guest_yield_entry:",
    "push rax",
    "mov eax, 4",
    "2:",
    "push rbx",
    "push rcx",
    "push rdx",
    "push rsi",
    "push rdi",
    "push rbp",
    "push r8",
    "push r9",
    "push r10",
    "push r11",
    "push r12",
    "push r13",
    "push r14",
    "push r15",
    "mov edi, eax",
    "mov rsi, rsp",
    "call {h}",
    "mov rsp, rax",
    "pop r15",
    "pop r14",
    "pop r13",
    "pop r12",
    "pop r11",
    "pop r10",
    "pop r9",
    "pop r8",
    "pop rbp",
    "pop rdi",
    "pop rsi",
    "pop rdx",
    "pop rcx",
    "pop rbx",
    "pop rax",
    "iretq",
    ".popsection",
    h = sym guest_isr,
);
extern "C" {
    fn ak_guest_irq_entry();
    fn ak_guest_timer_entry();
    fn ak_guest_error_entry();
    fn ak_guest_nmi_entry();
    fn ak_guest_yield_entry();
}

/// 当前 vCPU 的编号（guest 里，读模拟的 x2APIC ID）
unsafe fn guest_cpu() -> usize {
    (guest_rdmsr(0x802) as usize).min(MAX_VCPUS - 1)
}

/// guest 里的中断处理函数：记个数、EOI（NMI 不进 ISR、不 EOI，也不换线程），然后交给调度器
extern "C" fn guest_isr(kind: u64, rsp: u64) -> u64 {
    unsafe {
        let me = gt_vcpu_of(rsp);
        match kind {
            1 => {
                GUEST_TIMER_IRQS[me].fetch_add(1, Ordering::Relaxed);
            }
            2 => {
                GUEST_ERR_IRQS.fetch_add(1, Ordering::Relaxed);
            }
            3 => {
                GUEST_NMIS[me].fetch_add(1, Ordering::Relaxed);
                return rsp;
            }
            4 => {}
            _ => {
                GUEST_IRQS.fetch_add(1, Ordering::Relaxed);
                GUEST_VCPU_IRQS[me].fetch_add(1, Ordering::Relaxed);
            }
        }
        if kind < 3 {
            apic_wr(me, 0x80B, 0);
        }
        gt_schedule(me, kind, rsp)
    }
}

/// 建 guest 自己的 IDT（vCPU 0 开机时一次）：内核 IDT 的副本，加上 IPI、门铃、定时器、APIC 错误、NMI、让出的门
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
        (VEC_YIELD, ak_guest_yield_entry as *const () as u64),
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

/// 开中断睡到下一个中断（`sti; hlt` 之间不会漏掉中断），醒来恢复原来的 IF（只在 vCPU 上只有这一个线程时用：
/// 开机等 AP、定时器自检）
unsafe fn guest_idle() {
    let f = crate::sync::irq_save();
    asm!("sti", "hlt", "cli", options(nomem, nostack));
    crate::sync::irq_restore(f);
}

/// 开着中断空转 `tsc` 个 TSC 周期（不 HLT：等的东西不一定会叫醒 HLT，比如屏蔽了的定时器），完了恢复原来的 IF
unsafe fn guest_spin_irq(tsc: u64) {
    let f = crate::sync::irq_save();
    let s = crate::clock::rdtsc();
    asm!("sti", options(nomem, nostack));
    while crate::clock::rdtsc().wrapping_sub(s) < tsc {
        core::hint::spin_loop();
    }
    asm!("cli", options(nomem, nostack));
    crate::sync::irq_restore(f);
}

/// guest 里的 `sleep`：线程睡到那个 TSC（调度器用自己的本地 APIC 定时器到点叫醒），这个 vCPU 先跑别的线程
unsafe fn guest_sleep(t: usize, ms: u64) {
    if ms == 0 {
        return;
    }
    let tpm = crate::clock::tsc_per_ms().max(1);
    let end = crate::clock::rdtsc().saturating_add(ms.saturating_mul(tpm));
    while crate::clock::rdtsc() < end {
        GT[t].wake.store(end, Ordering::SeqCst);
        gt_block(t, G_SLEEP);
    }
}

/// guest 忙着（开着中断空转、不退出）的时候 guest 定时器的精度：设 10 次单次的 TSC-deadline 定时器
/// （2–4 ms 以后），量中断比截止时间晚到多少微秒。AMD 上 L1 在 guest 的定时器比自己的时钟中断先到期时
/// 让自己的 APIC 定时器在那时把 guest 踢出来；Intel 上是 VMX 抢占定时器。返回一行结果
unsafe fn guest_timer_precision() -> String {
    let me = gt_me();
    let tpm = crate::clock::tsc_per_ms().max(1);
    let rd = crate::clock::rdtsc;
    let ticks = || GUEST_TIMER_IRQS[me].load(Ordering::SeqCst);
    apic_wr(
        me,
        vcpu::X2_LVT_TIMER,
        VEC_TIMER as u64 | vcpu::TIMER_DEADLINE as u64,
    );
    let mut late = Vec::new();
    for i in 0..10u64 {
        let t0 = ticks();
        let dl = rd() + (2 * tpm) + (i * tpm) / 5;
        guest_wrmsr(vcpu::MSR_TSC_DEADLINE, dl);
        let f = crate::sync::irq_save();
        asm!("sti", options(nomem, nostack));
        while ticks() == t0 && rd() < dl + 200 * tpm {
            core::hint::spin_loop();
        }
        let at = rd();
        asm!("cli", options(nomem, nostack));
        crate::sync::irq_restore(f);
        late.push(at.saturating_sub(dl) * 1000 / tpm);
    }
    guest_wrmsr(vcpu::MSR_TSC_DEADLINE, 0);
    apic_wr(me, vcpu::X2_LVT_TIMER, vcpu::LVT_MASKED as u64);
    let max = late.iter().copied().max().unwrap_or(0);
    let under = late.iter().filter(|&&u| u < 3000).count();
    format!(
        "l2tprec: late_us={} max={max} under_3ms={under}/10",
        late.iter()
            .map(|u| format!("{u}"))
            .collect::<Vec<_>>()
            .join(",")
    )
}

/// guest 里的定时器 / NMI 自检（L1 的 `[l2timer]` 测试让 vCPU 0 在跑程序之前做）：单次、周期（÷2 分频）、
/// TSC-deadline、屏蔽的定时器，经 ICR 给自己发 NMI，L1 拉 LINT1（设成 NMI 投递）送来的 NMI（拿 TSC-deadline
/// 定时器当超时），送非法向量时的 ESR 和 LVT 错误中断。返回一行结果
unsafe fn guest_timer_selftest(_id: usize) -> String {
    let me = gt_me();
    let w = |m: u32, v: u64| apic_wr(me, m, v);
    let r = |m: u32| apic_rd(me, m);
    use vcpu::{LVT_MASKED, TIMER_DEADLINE, TIMER_PERIODIC};
    let tpm = crate::clock::tsc_per_ms().max(1);
    let rd = crate::clock::rdtsc;
    let ticks = || GUEST_TIMER_IRQS[me].load(Ordering::SeqCst);
    let nmis = || GUEST_NMIS[me].load(Ordering::SeqCst);
    let ok = |b: bool| if b { "ok" } else { "fail" };
    // 1. 单次：2 ms（÷1 分频，100 MHz 的输入时钟），刚开始时当前值在 (0, 初值] 里，到期后是 0，只来一次。
    // 写初值和读当前值之间 L1 的线程被换下去超过 2 ms 时（节点忙）当前值已经是 0：这一次不算，再试（最多 3 次）
    let mut oneshot = false;
    for _ in 0..3 {
        w(vcpu::X2_TIMER_DIV, 0xB);
        w(vcpu::X2_LVT_TIMER, VEC_TIMER as u64);
        let t0 = ticks();
        let s = rd();
        w(vcpu::X2_TIMER_INIT, 200_000);
        let cur = r(vcpu::X2_TIMER_CUR);
        while ticks() == t0 && rd() - s < 5000 * tpm {
            guest_idle();
        }
        let el = (rd() - s) / tpm;
        let after = r(vcpu::X2_TIMER_CUR);
        guest_spin_irq(10 * tpm);
        if cur == 0 {
            continue;
        }
        oneshot = ticks() - t0 == 1 && cur <= 200_000 && after == 0 && el >= 2;
        break;
    }
    // 2. 周期：5 ms（÷2 分频，250000 个计数），60 ms 里来好几次；初值写 0 停下以后不再来。
    w(vcpu::X2_TIMER_DIV, 0x0);
    w(vcpu::X2_LVT_TIMER, VEC_TIMER as u64 | TIMER_PERIODIC as u64);
    let t0 = ticks();
    let s = rd();
    w(vcpu::X2_TIMER_INIT, 250_000);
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
    w(vcpu::X2_TIMER_INIT, 0);
    let t1 = ticks();
    guest_spin_irq(15 * tpm);
    let periodic_ok = periodic >= 4 && periodic <= el / 5 + 1 && ticks() == t1;
    // 3. TSC-deadline：3 ms 以后；读回写的值，到期后读回 0
    w(vcpu::X2_LVT_TIMER, VEC_TIMER as u64 | TIMER_DEADLINE as u64);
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
    w(vcpu::X2_TIMER_DIV, 0xB);
    w(vcpu::X2_LVT_TIMER, VEC_TIMER as u64 | LVT_MASKED as u64);
    let t0 = ticks();
    w(vcpu::X2_TIMER_INIT, 100_000);
    guest_spin_irq(12 * tpm);
    let masked = ticks() == t0 && r(vcpu::X2_TIMER_CUR) == 0;
    w(vcpu::X2_TIMER_INIT, 0);
    // 5. 经 ICR 给自己发 NMI（投递方式 4、简写“自己”）：下一次进入时就注入，NMI 不管 IF
    let n0 = nmis();
    w(vcpu::X2_ICR, 1 << 18 | 4 << 8);
    let self_nmi = nmis() - n0;
    // 6. LINT1 设成 NMI 投递：L1 拉一下 LINT1，NMI 叫醒 HLT；最多等 5 秒（TSC-deadline 定时器当超时）
    w(vcpu::X2_LVT_LINT1, 4 << 8);
    let n1 = nmis();
    w(vcpu::X2_LVT_TIMER, VEC_TIMER as u64 | TIMER_DEADLINE as u64);
    let s = rd();
    while nmis() == n1 && rd() - s < 5000 * tpm {
        guest_wrmsr(vcpu::MSR_TSC_DEADLINE, s + 5000 * tpm);
        guest_idle();
    }
    guest_wrmsr(vcpu::MSR_TSC_DEADLINE, 0);
    let lint1 = nmis() - n1;
    w(vcpu::X2_LVT_LINT1, LVT_MASKED as u64);
    // 7. 送非法向量（固定投递、向量 3）：ESR 记“发送了非法向量”（bit 5），LVT 错误项送它的向量
    w(vcpu::X2_LVT_ERROR, VEC_ERROR as u64);
    let e0 = GUEST_ERR_IRQS.load(Ordering::SeqCst);
    w(vcpu::X2_ESR_REG, 0);
    w(vcpu::X2_ICR, 1 << 18 | 3);
    guest_spin_irq(2 * tpm);
    w(vcpu::X2_ESR_REG, 0);
    let esr = r(vcpu::X2_ESR_REG);
    let lvterr = GUEST_ERR_IRQS.load(Ordering::SeqCst) - e0;
    w(vcpu::X2_LVT_ERROR, LVT_MASKED as u64);
    // 8. 数到一半改分频：单次 2000000 个计数（÷1，20 ms），1 ms 以后改成 ÷4，剩下的约 1900000 个计数按 ÷4 数
    // （约 76 ms），一共七十多毫秒才到期（不改的话 20 ms）；改的时候当前值不跳。L1 的线程被别的线程拖住、改之前
    // 就数了一半以上时这一次不算，再试（最多 3 次）
    let mut divchg = false;
    let mut el = 0;
    for _ in 0..3 {
        w(vcpu::X2_TIMER_DIV, 0xB);
        w(vcpu::X2_LVT_TIMER, VEC_TIMER as u64);
        let t0 = ticks();
        let s = rd();
        w(vcpu::X2_TIMER_INIT, 2_000_000);
        while rd() - s < tpm {
            core::hint::spin_loop();
        }
        let before = r(vcpu::X2_TIMER_CUR);
        w(vcpu::X2_TIMER_DIV, 0x1);
        let after = r(vcpu::X2_TIMER_CUR);
        while ticks() == t0 && rd() - s < 300 * tpm {
            guest_idle();
        }
        el = (rd() - s) / tpm;
        w(vcpu::X2_TIMER_INIT, 0);
        w(vcpu::X2_TIMER_DIV, 0xB);
        guest_spin_irq(tpm);
        if before < 1_000_000 {
            continue;
        }
        divchg = ticks() - t0 == 1 && el >= 40 && after <= before && before - after < 200_000;
        break;
    }
    w(vcpu::X2_LVT_TIMER, LVT_MASKED as u64);
    // 9. 最低优先级投递（2 个以上 vCPU 时）：这个 vCPU 把 TPR 提到 0x20，给所有 vCPU（含自己）发一个最低优先级的 IPI，
    // 处理器优先级最低的是空闲的 AP，只有它收到；TPR 放回 0 以后自己也没有挂着的
    let n = (jrd(core::ptr::addr_of!(JOBS[0].vcpus)) as usize).clamp(1, MAX_VCPUS);
    let lowprio = if n > 1 {
        let others = || {
            (0..n)
                .filter(|&k| k != me)
                .map(|k| GUEST_VCPU_IRQS[k].load(Ordering::SeqCst))
                .sum::<u64>()
        };
        let (m0, o0) = (GUEST_VCPU_IRQS[me].load(Ordering::SeqCst), others());
        w(vcpu::X2_TPR, 0x20);
        w(vcpu::X2_ICR, 2 << 18 | 1 << 8 | VEC_IPI as u64);
        let s = rd();
        while others() == o0 && rd() - s < 2000 * tpm {
            core::hint::spin_loop();
        }
        w(vcpu::X2_TPR, 0);
        guest_spin_irq(2 * tpm);
        let ok = others() == o0 + 1 && GUEST_VCPU_IRQS[me].load(Ordering::SeqCst) == m0;
        if ok {
            "ok"
        } else {
            "fail"
        }
    } else {
        "skip"
    };
    format!(
        "l2timer: oneshot={} periodic={}({periodic}) deadline={} masked={} nmi={self_nmi} lint1={lint1} esr={esr:#x} lvterr={lvterr} divchg={}({el}ms) lowprio={lowprio}",
        ok(oneshot),
        ok(periodic_ok),
        ok(deadline),
        ok(masked),
        ok(divchg),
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

/// guest 的 SMP 启动：每个 AP 写一条启动记录，经本地 APIC 的 ICR 发 INIT 和 SIPI，再等它上线（它发 IPI 叫醒我们）。
/// AP 的栈是它自己的空闲栈（任务的线程在上下文的栈上跑）
unsafe fn guest_smp_boot(n: usize) {
    guest_write_trampoline(n);
    for k in 1..n {
        let rec = (BOOT_PAGE + REC_OFF + 32 * k as u64) as *mut u64;
        rec.write_volatile(BOOT_MAGIC);
        rec.add(1).write_volatile(guest_ap_main as *const () as u64);
        rec.add(2).write_volatile(idle_top(k));
        // INIT（assert，物理目标 k），然后 SIPI（向量 = 启动记录所在的页）
        apic_wr(0, vcpu::X2_ICR, (k as u64) << 32 | 5 << 8 | 1 << 14);
        apic_wr(
            0,
            vcpu::X2_ICR,
            (k as u64) << 32 | 6 << 8 | (BOOT_PAGE >> 12),
        );
    }
    for k in 1..n {
        while ONLINE[k].load(Ordering::SeqCst) == 0 {
            guest_idle();
        }
    }
}

/// vCPU 0 把自己的本地 APIC 从 x2APIC 切到 xAPIC 模式（`IA32_APIC_BASE`：x2APIC 不能直接回 xAPIC，
/// 先关掉再只开 EN），以后这个 vCPU 的 APIC 寄存器都经 MMIO（L1 在第二层页表缺页时解码指令、模拟）。
/// 返回一行结果：读回的基址、版本和 ID
unsafe fn guest_to_xapic(me: usize) -> String {
    let base = guest_rdmsr(vcpu::MSR_APIC_BASE);
    guest_wrmsr(vcpu::MSR_APIC_BASE, base & !(3 << 10));
    guest_wrmsr(vcpu::MSR_APIC_BASE, (base & !(3 << 10)) | 1 << 11);
    let now = guest_rdmsr(vcpu::MSR_APIC_BASE);
    GXAPIC[me].store(true, Ordering::SeqCst);
    let ver = ((GUEST_APIC_MMIO + 0x30) as *const u32).read_volatile();
    let id = ((GUEST_APIC_MMIO + 0x20) as *const u32).read_volatile();
    // 逻辑目标：平坦模式（DFR 全 1），LDR 的 bit 24..31 是这个 vCPU 的位
    ((GUEST_APIC_MMIO + 0xE0) as *mut u32).write_volatile(0xFFFF_FFFF);
    ((GUEST_APIC_MMIO + 0xD0) as *mut u32).write_volatile(1 << 24);
    let ldr = ((GUEST_APIC_MMIO + 0xD0) as *const u32).read_volatile();
    format!(
        "l2xapic: base={now:#x} x2apic={} version={ver:#x} id={id:#x} ldr={ldr:#x}",
        now & (1 << 10) != 0
    )
}

/// L2 guest 的入口（64 位长模式，栈是 guest 自己那份 `STACKS[0]`）：上下文 0 的线程。
extern "C" fn guest_main() -> ! {
    // guest 只看得到 [0, 64 MiB)：只用内核映像里的静态堆，不碰 L1 扩展出去的页
    crate::heap::HEAP.arena_only();
    let n = unsafe { (*core::ptr::addr_of!(JOBS[0])).vcpus as usize }.clamp(1, MAX_VCPUS);
    let flags = unsafe { jrd(core::ptr::addr_of!(JOBS[0].flags)) };
    let mut x = String::new();
    unsafe {
        GT[0].vcpu.store(0, Ordering::Relaxed);
        GT[0]
            .kill
            .store(jrd(core::ptr::addr_of!(JOBS[0].kill)), Ordering::Relaxed);
        GT[0].state.store(G_RUN, Ordering::SeqCst);
        GSEEN[0].store(jrd(core::ptr::addr_of!(JOBS[0].seq)), Ordering::Relaxed);
        GCUR[0].store(0, Ordering::Relaxed);
        GSLICE[0].store(crate::clock::rdtsc(), Ordering::Relaxed);
        // 自己的 IDT（IPI、门铃、定时器、APIC 错误、NMI、让出的门），软件打开本地 APIC（SVR bit 8，LVT 才能不屏蔽）
        guest_build_idt();
        guest_load_idt();
        if flags & F_XAPIC != 0 {
            x = guest_to_xapic(0);
        }
        apic_wr(0, vcpu::X2_SVR_REG, 0x100 | 0xFF);
        if n > 1 {
            guest_smp_boot(n);
        }
        if !x.is_empty() {
            XAPIC_LINE = Some(x);
        }
        // 任务的线程开着中断跑：guest 自己的定时器能抢占它（同一个 vCPU 上有别的线程时）
        asm!("sti", options(nomem, nostack));
    }
    guest_run_job(0);
    unsafe { gt_exit(0) }
}

/// xAPIC 自检那一行（vCPU 0 开机时切了模式才有），接到上下文 0 的输出前面
static mut XAPIC_LINE: Option<String> = None;

/// AP 的入口（SIPI 的启动记录里的地址，栈是它的空闲栈）：上线、告诉 vCPU 0，然后进空闲循环等线程
extern "C" fn guest_ap_main() -> ! {
    unsafe {
        let id = guest_cpu();
        guest_load_idt();
        guest_wrmsr(vcpu::X2_SVR_REG, 0x100 | 0xFF);
        ONLINE[id].store(1, Ordering::SeqCst);
        // 固定投递的 IPI 给 vCPU 0
        guest_wrmsr(vcpu::X2_ICR, VEC_IPI as u64);
        guest_idle_main(id as u64)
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
/// 此刻在 guest 里（VMLAUNCH/VMRESUME、VMRUN 到退出之间）的 CPU，一位一个（前 64 个 CPU）。
/// 自检 `[l2nmi]` 往这些 CPU 发 NMI：guest 不绑 CPU，多 vCPU 的 guest 里空闲的 vCPU 停在 L1 里，
/// 只记“最近一次进 guest 的 CPU”会记成那个停着的
pub static L2_IN_GUEST: AtomicU64 = AtomicU64::new(0);

/// 进 guest 前、退出后调：记下这个 CPU 在不在 guest 里
#[inline]
pub(crate) fn in_guest(on: bool) {
    let c = crate::sched::this_cpu();
    if c < 64 {
        if on {
            L2_IN_GUEST.fetch_or(1 << c, Ordering::SeqCst);
        } else {
            L2_IN_GUEST.fetch_and(!(1 << c), Ordering::SeqCst);
        }
    }
}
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

/// L1 要写 guest 里的一段地址（任务区、邮箱）：先把它占的页都变成私有页（拿着槽的锁按顺序分配，
/// 所以在宿主内存里是连续的；任务区、邮箱各自按页对齐，不和别的上下文共用页）。
unsafe fn private_range(slot: usize, start: u64, len: u64) -> Result<(), String> {
    let _l = GUESTS[slot].lock.lock();
    private_range_locked(slot, start, len)
}

unsafe fn private_range_locked(slot: usize, start: u64, len: u64) -> Result<(), String> {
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

/// guest 跑着的时候把上下文 `t` 的任务区和邮箱变成私有页（L1 要往里写），再做一次 TLB 击落：
/// 正在 guest 里的 vCPU 可能还缓存着模板的只读映射（读到的是模板里的 0）
fn privatize_ctx(slot: usize, t: usize) -> Result<(), String> {
    let g = &GUESTS[slot];
    let n = g.vcpus.load(Ordering::Relaxed);
    let _l = g.lock.lock();
    unsafe {
        private_range_locked(
            slot,
            core::ptr::addr_of!(JOBS[t]) as u64,
            core::mem::size_of::<Job>() as u64,
        )?;
        private_range_locked(
            slot,
            core::ptr::addr_of!(MAILS[t]) as u64,
            core::mem::size_of::<Mail>() as u64,
        )?;
    }
    if !vcpu::shootdown((0..n).map(|j| vcpu::idx(slot, j))) {
        return Err("a vCPU of the L2 guest did not answer the TLB shootdown".into());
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
            // 已经复制过了（别的 vCPU 的写时复制，或者 L1 给新的上下文复制的），这个 vCPU 的 TLB 里还是旧的只读映射：
            // 加第二层页表的版本，下次进入前一定刷掉（AMD 每次 VMRUN 都刷，Intel 比版本 INVEPT）
            g.gen.fetch_add(1, Ordering::SeqCst);
            return Ok(());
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
    /// guest 的 RIP、CR3、是不是 64 位代码段（模拟 MMIO 时取指令用）
    fn insn_state(self, v: usize) -> (u64, u64, bool) {
        match self.backend {
            Backend::Svm => svm::sandbox_insn_state(v),
            Backend::Vmx => vmx::sandbox_insn_state(v),
        }
    }
    /// 模拟完一条 `len` 字节的指令
    fn advance(self, v: usize, len: u64) {
        match self.backend {
            Backend::Svm => svm::sandbox_advance(v, len),
            Backend::Vmx => vmx::sandbox_advance(v, len),
        }
    }
    /// x86 编号 `r`（0 rax 1 rcx 2 rdx 3 rbx 4 rsp 5 rbp 6 rsi 7 rdi 8..15）的通用寄存器；RSP 不在这里（None）
    fn gpr(self, v: usize, r: u8) -> Option<u64> {
        if r == 0 {
            return Some(self.rax(v));
        }
        let i = GPR_SLOT[r as usize & 15]?;
        Some(unsafe { (*regs_ptr(v)).0[i] })
    }
    fn set_gpr(self, v: usize, r: u8, x: u64) -> bool {
        if r == 0 {
            self.set_rax(v, x);
            return true;
        }
        match GPR_SLOT[r as usize & 15] {
            Some(i) => {
                unsafe { (*regs_ptr(v)).0[i] = x };
                true
            }
            None => false,
        }
    }
}

/// x86 的寄存器编号 → `Regs` 里的下标（RSP 在 VMCB / VMCS 里，MMIO 的 mov 用它当操作数时不模拟）
const GPR_SLOT: [Option<usize>; 16] = [
    Some(0),
    Some(2),
    Some(3),
    Some(1),
    None,
    Some(6),
    Some(4),
    Some(5),
    Some(8),
    Some(9),
    Some(10),
    Some(11),
    Some(12),
    Some(13),
    Some(14),
    Some(15),
];

/// guest 线性地址 → guest 物理地址：按 guest 自己的四级页表走（页表都得在 guest 窗口里），走不通返回 None
fn guest_translate(slot: usize, cr3: u64, va: u64) -> Option<u64> {
    const ADDR: u64 = 0x000F_FFFF_FFFF_F000;
    let mut t = cr3 & ADDR;
    for level in (1..=4u32).rev() {
        if t >= GUEST_SIZE {
            return None;
        }
        let shift = 12 + 9 * (level - 1);
        let ea = t + ((va >> shift) & 511) * 8;
        let e = unsafe { (host_addr(slot, ea) as *const u64).read_volatile() };
        if e & 1 == 0 {
            return None;
        }
        if level == 1 || (level <= 3 && e & 0x80 != 0) {
            let mask = (1u64 << shift) - 1;
            return Some((e & ADDR & !mask) | (va & mask));
        }
        t = e & ADDR;
    }
    None
}

/// vCPU `k` 访问了 xAPIC 的 MMIO 页（guest 物理地址 `gpa`）：从 guest 的 RIP 取指令（最多 15 字节，经 guest 自己的
/// 页表），解码那条 mov，模拟寄存器的读写，跳过它。ICR 的写可能要启动 AP（`icr`）
fn mmio_apic(cfg: Cfg, slot: usize, k: usize, gpa: u64, icr: &mut vcpu::Icr) -> Result<(), String> {
    let v = vcpu::idx(slot, k);
    let (rip, cr3, long) = cfg.insn_state(v);
    let mut b = [0u8; 15];
    let mut got = 0;
    for (i, x) in b.iter_mut().enumerate() {
        let Some(pa) = guest_translate(slot, cr3, rip.wrapping_add(i as u64)) else {
            break;
        };
        if pa >= GUEST_SIZE {
            break;
        }
        *x = unsafe { (host_addr(slot, pa) as *const u8).read_volatile() };
        got = i + 1;
    }
    let Some(m) = vcpu::decode_mov(&b[..got], long) else {
        return Err(format!(
            "unsupported instruction at {rip:#x} accessing the local APIC page ({gpa:#x}): {:02x?}",
            &b[..got.min(8)]
        ));
    };
    let off = gpa & 0xFFF;
    if off & 3 != 0 {
        return Err(format!("misaligned local APIC access at {gpa:#x}"));
    }
    let g = &GUESTS[slot];
    let n = g.vcpus.load(Ordering::Relaxed);
    let base = vcpu::idx(slot, 0);
    if m.write {
        let val = match (m.imm, m.reg) {
            (Some(x), _) => x,
            (None, Some(r)) => match cfg.gpr(v, r) {
                Some(x) => x as u32,
                None => return Err("local APIC write from RSP".into()),
            },
            _ => unreachable!(),
        };
        vcpu::mmio(v, base, n, true, off, val, icr);
    } else {
        let x = vcpu::mmio(v, base, n, false, off, 0, icr);
        // 32 位的目标寄存器：64 位模式下高 32 位清零
        if !cfg.set_gpr(v, m.reg.unwrap_or(0), x as u64) {
            return Err("local APIC read into RSP".into());
        }
    }
    cfg.advance(v, m.len);
    Ok(())
}

/// 谁在运行这个 vCPU：一个任务的线程（快速路径：这个 vCPU 上只有它自己的上下文，工具调用直接交给它的宿主），
/// AP 的 bring-up 线程，或者 vCPU 线程（这个 vCPU 上有几个上下文时：它的 hypercall 全部转给各个上下文的主人）
enum Role<'a> {
    Task { me: usize, host: &'a mut dyn Host },
    Bringup,
    Vcpu,
}

/// 运行线程停在哪里
enum Stop {
    /// 任务做完了（DONE hypercall）
    Done(Exec),
    /// AP 进了空闲循环（bring-up 线程 / vCPU 线程把它停下：这个 vCPU 上没有上下文了）
    Parked,
    /// 任务的线程不再运行这个 vCPU（上面多了别的上下文，或者它的 `par` 的线有请求等它处理）：交给 vCPU 线程
    Handoff,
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
    /// 加入一个在跑的 guest：槽、任务上下文（它在哪个 vCPU 上见 `CTXS`）
    Join(usize, usize),
}

// ------------------------------------------------------------------ L1 这边的任务上下文
//
// 每个 guest 的每个上下文在 L1 有一条记录：是谁的（任务自己，或者某个任务的 `par` 线）、在哪个 vCPU 上、
// 有没有转来的请求等它的主人处理。主人是 L1 里跑那个任务的线程（它拿着任务的 TaskHost）：不管哪个 L1 线程在
// 运行那个 vCPU，guest 里这个上下文的 hypercall 都交给主人（转发、叫醒），主人处理完写回邮箱、加回复计数、
// 给那个 vCPU 送门铃。所以同一个 vCPU 上两个 Pod 的任务各自的工具调用回到各自的宿主，一个在等工具调用的时候
// 另一个照样在 guest 里跑。

const C_FREE: u8 = 0;
const C_TASK: u8 = 1;
const C_LANE: u8 = 2;
/// 被杀掉的（任务取消、出错）：这个 guest 拆掉以前不再用
const C_DEAD: u8 = 3;

struct CtxCtl {
    state: core::sync::atomic::AtomicU8,
    /// 主人（任务的上下文；任务自己就是自己）
    owner: AtomicUsize,
    vcpu: AtomicUsize,
    /// 有一个转来的请求等主人处理
    posted: AtomicBool,
    /// 主人等的事件（转来请求、vCPU 没人运行了）
    ev: crate::sched::Event,
    /// 任务的 L1 线程的优先级（vCPU 线程按这个 vCPU 上的任务里最不急的那个跑）
    prio: core::sync::atomic::AtomicU8,
}

impl CtxCtl {
    const fn new() -> CtxCtl {
        CtxCtl {
            state: core::sync::atomic::AtomicU8::new(C_FREE),
            owner: AtomicUsize::new(0),
            vcpu: AtomicUsize::new(0),
            posted: AtomicBool::new(false),
            ev: crate::sched::Event::new(),
            prio: core::sync::atomic::AtomicU8::new(2),
        }
    }
}

static CTXS: [[CtxCtl; MAX_CTX]; MAX_SLOTS] =
    [const { [const { CtxCtl::new() }; MAX_CTX] }; MAX_SLOTS];
/// 每个 vCPU 有没有 vCPU 线程（不属于哪个任务、专门运行这个 vCPU 的 L1 线程）
static VTHREAD: [AtomicBool; NV] = [const { AtomicBool::new(false) }; NV];
/// 统计（测试和日志用）：转给主人的请求数、其中主人处理的时候 vCPU 还在 guest 里跑别的线程的、
/// 任务的线程把 vCPU 交给 vCPU 线程的次数、在已经有任务的 vCPU 上当第二个线程加入的任务数、`par` 给出去的线上下文数
pub static L2_POSTED: AtomicU64 = AtomicU64::new(0);
pub static L2_OVERLAPPED: AtomicU64 = AtomicU64::new(0);
pub static L2_HANDOFFS: AtomicU64 = AtomicU64::new(0);
pub static L2_THREAD_JOINS: AtomicU64 = AtomicU64::new(0);
pub static L2_LANES: AtomicU64 = AtomicU64::new(0);
/// `par` 的线（在线上下文里，不是发起任务的线程）发来、交给任务的宿主处理的工具调用数
pub static L2_LANE_CALLS: AtomicU64 = AtomicU64::new(0);
/// 检查点：guest 交回的检查点数、从检查点接着跑的任务数、接着跑不了（从头跑）的任务数
pub static L2_CKPTS: AtomicU64 = AtomicU64::new(0);
pub static L2_RESUMES: AtomicU64 = AtomicU64::new(0);
pub static L2_DISCARDS: AtomicU64 = AtomicU64::new(0);
/// L1 里每个任务上下文拼检查点、送检查点用的缓冲（只有这个上下文的主人线程碰）
static CKBUF: [[crate::sync::SpinLock<Vec<u8>>; MAX_CTX]; MAX_SLOTS] =
    [const { [const { crate::sync::SpinLock::new(Vec::new()) }; MAX_CTX] }; MAX_SLOTS];

/// vCPU `k` 上有几个活着的上下文（任务和线）
fn live_ctx(slot: usize, k: usize) -> usize {
    CTXS[slot]
        .iter()
        .filter(|c| {
            let s = c.state.load(Ordering::SeqCst);
            (s == C_TASK || s == C_LANE) && c.vcpu.load(Ordering::SeqCst) == k
        })
        .count()
}

/// 主人是 `me` 的上下文（它自己和它的线）
fn owned(slot: usize, me: usize) -> impl Iterator<Item = usize> {
    (0..MAX_CTX).filter(move |&t| {
        t == me
            || (CTXS[slot][t].state.load(Ordering::SeqCst) == C_LANE
                && CTXS[slot][t].owner.load(Ordering::SeqCst) == me)
    })
}

/// `me` 的线还有几个
fn lanes_of(slot: usize, me: usize) -> usize {
    owned(slot, me).filter(|&t| t != me).count()
}

fn posted_any(slot: usize, me: usize) -> bool {
    owned(slot, me).any(|t| CTXS[slot][t].posted.load(Ordering::SeqCst))
}

/// guest 那边这个上下文的线程已经退出了（栈和邮箱可以再用）
fn guest_ctx_free(slot: usize, t: usize) -> bool {
    let a = host_addr(slot, core::ptr::addr_of!(GT[t].state) as u64);
    unsafe { (a as *const u8).read_volatile() == G_FREE }
}

unsafe fn job_of(slot: usize, t: usize) -> *mut Job {
    host_addr(slot, core::ptr::addr_of!(JOBS[t]) as u64) as *mut Job
}

unsafe fn mail_of(slot: usize, t: usize) -> *mut Mail {
    host_addr(slot, core::ptr::addr_of!(MAILS[t]) as u64) as *mut Mail
}

/// 叫醒 vCPU `k` 上的上下文的主人（vCPU 没人运行了：能的话它接着运行）
fn notify_owners(slot: usize, k: usize) {
    for c in CTXS[slot].iter() {
        if c.state.load(Ordering::SeqCst) == C_TASK && c.vcpu.load(Ordering::SeqCst) == k {
            c.ev.notify();
        }
    }
}

/// 上下文 `t` 的 hypercall 转给它的主人
fn post(slot: usize, t: usize) {
    let c = &CTXS[slot][t];
    c.posted.store(true, Ordering::SeqCst);
    L2_POSTED.fetch_add(1, Ordering::Relaxed);
    CTXS[slot][c.owner.load(Ordering::SeqCst).min(MAX_CTX - 1)]
        .ev
        .notify();
}

/// 异步的回复：写进上下文 `t` 的邮箱、加回复计数、给它的 vCPU 送门铃
fn reply_async(slot: usize, t: usize, o: &[u8]) {
    unsafe {
        write_reply(&mut *mail_of(slot, t), o);
        let j = job_of(slot, t);
        core::sync::atomic::fence(Ordering::SeqCst);
        let r = core::ptr::addr_of_mut!((*j).reply);
        r.write_volatile(r.read_volatile().wrapping_add(1));
    }
    let k = CTXS[slot][t].vcpu.load(Ordering::SeqCst);
    vcpu::deliver(vcpu::idx(slot, k), VEC_JOB);
}

fn write_reply(mail: &mut Mail, o: &[u8]) {
    let nb = o.len().min(MAIL_BYTES);
    mail.buf[..nb].copy_from_slice(&o[..nb]);
    mail.len = nb as u64;
}

/// 杀掉上下文 `t` 的 guest 线程（任务被取消或者出错）：加杀掉计数、送门铃，guest 收到门铃时收掉它
fn kill_ctx(slot: usize, t: usize) {
    if GUESTS[slot].poisoned.load(Ordering::SeqCst) {
        return;
    }
    unsafe {
        let j = job_of(slot, t);
        let r = core::ptr::addr_of_mut!((*j).kill);
        r.write_volatile(r.read_volatile().wrapping_add(1));
    }
    let k = CTXS[slot][t].vcpu.load(Ordering::SeqCst);
    vcpu::deliver(vcpu::idx(slot, k), VEC_JOB);
}

/// 任务结束：它的上下文（和还没还的线）还给槽。正常结束的线程自己会在 guest 里退出；被取消、出错的杀掉，
/// 这次开机里不再用
fn finish_ctx(slot: usize, me: usize, ok: bool) {
    let lanes: Vec<usize> = owned(slot, me).filter(|&t| t != me).collect();
    for l in lanes {
        kill_ctx(slot, l);
        CTXS[slot][l].state.store(C_DEAD, Ordering::SeqCst);
    }
    let c = &CTXS[slot][me];
    if ok {
        c.state.store(C_FREE, Ordering::SeqCst);
    } else {
        kill_ctx(slot, me);
        c.state.store(C_DEAD, Ordering::SeqCst);
    }
    c.posted.store(false, Ordering::SeqCst);
}

/// 上下文 `t` 交给 guest：任务区、邮箱变成私有页，写好任务、它在哪个 vCPU 上，任务编号加一，给那个 vCPU 送门铃
/// （guest 在门铃中断里把它起成线程）
unsafe fn start_ctx(
    slot: usize,
    t: usize,
    k: usize,
    kind: u64,
    owner: usize,
    fill: impl FnOnce(&mut Job),
) -> Result<(), String> {
    privatize_ctx(slot, t)?;
    let job = &mut *job_of(slot, t);
    let mail = &mut *mail_of(slot, t);
    fill(job);
    mail.kind = 0;
    job.vcpu = k as u64;
    job.kind = kind;
    job.owner = owner as u64;
    core::sync::atomic::fence(Ordering::SeqCst);
    let s = core::ptr::addr_of_mut!(job.seq);
    s.write_volatile(s.read_volatile().wrapping_add(1));
    vcpu::deliver(vcpu::idx(slot, k), VEC_JOB);
    Ok(())
}

/// 处理上下文 `t` 的一个请求（`me` 是主人，用它的宿主）
enum Served {
    Reply(Vec<u8>),
    Done(Exec),
    Fail(String),
}

fn serve(cfg: Cfg, slot: usize, t: usize, me: usize, host: &mut dyn Host) -> Served {
    let mail = unsafe { &mut *mail_of(slot, t) };
    let nb = (mail.len as usize).min(MAIL_BYTES);
    let req = mail.buf[..nb].to_vec();
    let mut r = Rd(&req);
    match mail.kind {
        K_TICK => {
            host.tick();
            Served::Reply(Vec::new())
        }
        K_TOOL => {
            let (Some(name), Some(argc)) = (r.str(), r.u32()) else {
                return Served::Fail("bad tool request from guest".into());
            };
            let Some(tool) = Tool::from_word(&name) else {
                return Served::Fail("unknown tool from guest".into());
            };
            let mut args = Vec::new();
            for _ in 0..argc.min(16) {
                match r.val() {
                    Some(a) => args.push(a),
                    None => return Served::Fail("bad tool argument from guest".into()),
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
            Served::Reply(o)
        }
        K_DONE if t == me => {
            let result = match r.u8() {
                Some(0) => Ok(()),
                Some(1) => Err(r.str().unwrap_or_default()),
                _ => return Served::Fail("bad result from guest".into()),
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
            Served::Done(Exec {
                result,
                out,
                fuel_used,
                stack,
            })
        }
        K_PAR if t == me => {
            let want = r.u32().unwrap_or(0) as usize;
            match par_start(cfg, slot, me, want) {
                Ok(ids) => {
                    let mut o = Vec::new();
                    put_u32(&mut o, ids.len() as u32);
                    for id in ids {
                        put_u32(&mut o, id as u32);
                    }
                    Served::Reply(o)
                }
                Err(m) => Served::Fail(m),
            }
        }
        // 检查点的一块：拼齐了交给任务的宿主（它按 L1 的规矩增量地发给控制面）
        K_CKPT if t == me => {
            let (Some(total), Some(off)) = (r.u32(), r.u32()) else {
                return Served::Fail("bad checkpoint from guest".into());
            };
            let mut b = CKBUF[slot][t].lock();
            if off == u32::MAX {
                b.clear();
                crate::println!(
                    "[l2] guest slot {slot}: checkpoint of {total} bytes is too large; not saved"
                );
                return Served::Reply(Vec::new());
            }
            if off == 0 {
                b.clear();
            }
            let part = req.get(8..).unwrap_or(&[]);
            if off as usize != b.len() || b.len() + part.len() > total as usize {
                // 漏了一块：这个检查点不要（下一个照常）
                b.clear();
                return Served::Reply(Vec::new());
            }
            b.extend_from_slice(part);
            if b.len() == total as usize {
                let st = core::mem::take(&mut *b);
                drop(b);
                L2_CKPTS.fetch_add(1, Ordering::Relaxed);
                match String::from_utf8(st) {
                    Ok(st) => host.checkpoint(st),
                    Err(_) => return Served::Fail("checkpoint from guest is not UTF-8".into()),
                }
            }
            Served::Reply(Vec::new())
        }
        // 接着跑的检查点：偏移 0 时从宿主拿（只给一次），之后按偏移一块一块给
        K_RESUME if t == me => {
            let off = r.u32().unwrap_or(0) as usize;
            let mut b = CKBUF[slot][t].lock();
            if off == 0 {
                *b = host
                    .take_resume()
                    .map(String::into_bytes)
                    .unwrap_or_default();
                if !b.is_empty() {
                    L2_RESUMES.fetch_add(1, Ordering::Relaxed);
                    crate::println!(
                        "[l2] guest slot {slot}: the task resumes from a checkpoint of {} bytes",
                        b.len()
                    );
                }
            }
            let mut o = Vec::new();
            put_u32(&mut o, b.len() as u32);
            let end = (off + MAIL_BYTES - 16).min(b.len());
            if off < end {
                o.extend_from_slice(&b[off..end]);
            }
            if end >= b.len() {
                b.clear();
            }
            Served::Reply(o)
        }
        K_DISCARD if t == me => {
            let why = r.str().unwrap_or_default();
            L2_DISCARDS.fetch_add(1, Ordering::Relaxed);
            host.resume_failed(&why);
            Served::Reply(Vec::new())
        }
        K_PAR_END if t == me => {
            let n = r.u32().unwrap_or(0);
            for _ in 0..n.min(MAX_CTX as u32) {
                let Some(l) = r.u32().map(|x| x as usize) else {
                    break;
                };
                let c = &CTXS[slot][l.min(MAX_CTX - 1)];
                if c.state.load(Ordering::SeqCst) == C_LANE && c.owner.load(Ordering::SeqCst) == me
                {
                    c.posted.store(false, Ordering::SeqCst);
                    c.state.store(C_FREE, Ordering::SeqCst);
                }
            }
            Served::Reply(Vec::new())
        }
        x => Served::Fail(format!("unknown hypercall {x} from context {t}")),
    }
}

/// `par`：给任务 `me` 最多 `want` 个线上下文，放在别的空着的（上线了、没有上下文的）vCPU 上，每个 vCPU 一个；
/// 起 vCPU 线程运行它们
fn par_start(cfg: Cfg, slot: usize, me: usize, want: usize) -> Result<Vec<usize>, String> {
    let g = &GUESTS[slot];
    let n = g.vcpus.load(Ordering::Relaxed);
    let mine = CTXS[slot][me].vcpu.load(Ordering::SeqCst);
    let mut got: Vec<(usize, usize)> = Vec::new();
    {
        let _l = g.lock.lock();
        for k in 0..n {
            if got.len() >= want {
                break;
            }
            // 正在上线的 AP 也行（guest 里的 AP 已经报了上线，L1 要等它第一次 HLT 才记成上线）：上下文派过去，
            // 它进空闲循环时就接
            let up = vcpu_up(vcpu::idx(slot, k));
            if k == mine || !up || live_ctx(slot, k) > 0 {
                continue;
            }
            let Some(l) = (1..MAX_CTX).find(|&l| {
                CTXS[slot][l].state.load(Ordering::SeqCst) == C_FREE && guest_ctx_free(slot, l)
            }) else {
                break;
            };
            let c = &CTXS[slot][l];
            c.owner.store(me, Ordering::SeqCst);
            c.vcpu.store(k, Ordering::SeqCst);
            c.posted.store(false, Ordering::SeqCst);
            c.state.store(C_LANE, Ordering::SeqCst);
            got.push((l, k));
        }
    }
    for &(l, k) in &got {
        unsafe {
            let intel = (cfg.backend == Backend::Vmx) as u64;
            start_ctx(slot, l, k, J_LANE, me, |j| {
                j.intel = intel;
                j.flags = 0;
            })?;
        }
        ensure_vthread(cfg, slot, k);
        L2_LANES.fetch_add(1, Ordering::Relaxed);
    }
    Ok(got.into_iter().map(|(l, _)| l).collect())
}

/// vCPU `k` 没有 vCPU 线程的话起一个（它等现在运行这个 vCPU 的线程放手，然后接着运行，直到这个 vCPU 上没有上下文）
fn ensure_vthread(cfg: Cfg, slot: usize, k: usize) {
    let v = vcpu::idx(slot, k);
    if VTHREAD[v]
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }
    let g = &GUESTS[slot];
    g.threads.fetch_add(1, Ordering::SeqCst);
    let pin = if any_cpu_backend(cfg.backend) {
        None
    } else {
        Some(0)
    };
    // 优先级取这个 vCPU 上的任务里最不急的（数字最大的）：vCPU 线程一直在算，比哪个任务的 L1 线程急的话，
    // 只有一个 CPU 时那个任务的线程处理不了自己的工具调用（它的 guest 线程就一直等着）
    let prio = CTXS[slot]
        .iter()
        .filter(|c| {
            let st = c.state.load(Ordering::SeqCst);
            (st == C_TASK || st == C_LANE) && c.vcpu.load(Ordering::SeqCst) == k
        })
        .map(|c| {
            let o = c.owner.load(Ordering::SeqCst).min(MAX_CTX - 1);
            CTXS[slot][o].prio.load(Ordering::SeqCst)
        })
        .max()
        .unwrap_or_else(crate::sched::current_prio);
    let ok = crate::sched::spawn("l2-vcpu", prio, pin, move || {
        vthread_main(cfg, slot, k);
        GUESTS[slot].threads.fetch_sub(1, Ordering::SeqCst);
    }) != 0;
    if !ok {
        VTHREAD[v].store(false, Ordering::SeqCst);
        g.threads.fetch_sub(1, Ordering::SeqCst);
        crate::println!("[l2] guest slot {slot}: cannot start a thread for vCPU {k}");
        g.poisoned.store(true, Ordering::SeqCst);
    }
}

fn vthread_main(cfg: Cfg, slot: usize, k: usize) {
    let g = &GUESTS[slot];
    let v = vcpu::idx(slot, k);
    let c = &vcpu::VCPUS[v];
    loop {
        loop {
            if g.stopping.load(Ordering::SeqCst) || g.poisoned.load(Ordering::SeqCst) {
                break;
            }
            // 没有上下文了：停下；停着的 AP 收到了能送的中断（别的 vCPU 发的 IPI）时运行一下，让它处理完再停回去
            if live_ctx(slot, k) == 0 && !wants_run(v) {
                break;
            }
            if c.runner
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                let r = run_vcpu(cfg, slot, k, Role::Vcpu);
                c.runner.store(false, Ordering::SeqCst);
                notify_owners(slot, k);
                if let Err(m) = r {
                    crate::println!("[l2] guest slot {slot}: vCPU {k}: {m}");
                    break;
                }
                continue;
            }
            crate::sched::sleep_ms(1);
        }
        VTHREAD[v].store(false, Ordering::SeqCst);
        // 刚要走又来了上下文：接着当这个 vCPU 的线程
        if live_ctx(slot, k) > 0
            && !g.stopping.load(Ordering::SeqCst)
            && !g.poisoned.load(Ordering::SeqCst)
            && VTHREAD[v]
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
        {
            continue;
        }
        break;
    }
}

/// vCPU `v` 有能送进去的中断或者挂着的 NMI
fn wants_run(v: usize) -> bool {
    vcpu::pending(v).is_some() || vcpu::nmi_pending(v)
}

/// 刚发了 IPI：同一个 guest 里停在空闲循环、没人运行的 AP（没有上下文，bring-up 线程已经走了）有能送的中断时，
/// 起一个 vCPU 线程运行它（不然要等下一个任务派过去才处理）
fn wake_parked(cfg: Cfg, slot: usize) {
    let n = GUESTS[slot].vcpus.load(Ordering::Relaxed);
    for k in 1..n {
        let v = vcpu::idx(slot, k);
        let c = &vcpu::VCPUS[v];
        if c.state.load(Ordering::SeqCst) == vcpu::ST_ONLINE
            && !c.runner.load(Ordering::SeqCst)
            && !VTHREAD[v].load(Ordering::SeqCst)
            && wants_run(v)
        {
            ensure_vthread(cfg, slot, k);
        }
    }
}

/// 任务的 L1 线程：处理转给它的请求（自己的和它的线的），这个 vCPU 上只有它自己的上下文、又没有 vCPU 线程时
/// 自己运行这个 vCPU（快速路径），直到任务做完
fn task_loop(cfg: Cfg, slot: usize, me: usize, host: &mut dyn Host) -> Result<Exec, String> {
    let g = &GUESTS[slot];
    let cc = &CTXS[slot][me];
    let k = cc.vcpu.load(Ordering::SeqCst);
    let v = vcpu::idx(slot, k);
    let now = g.tasks_running.fetch_add(1, Ordering::SeqCst) + 1;
    L2_MAX_TASK_VCPUS.fetch_max(now, Ordering::SeqCst);
    struct Running<'a>(&'a GuestCtl);
    impl Drop for Running<'_> {
        fn drop(&mut self) {
            self.0.tasks_running.fetch_sub(1, Ordering::SeqCst);
        }
    }
    let _running = Running(g);
    'outer: loop {
        if g.poisoned.load(Ordering::SeqCst) {
            return Err("the shared L2 guest failed".into());
        }
        let seen = cc.ev.seq();
        for t in owned(slot, me).collect::<Vec<_>>() {
            if !CTXS[slot][t].posted.swap(false, Ordering::SeqCst) {
                continue;
            }
            let tk = CTXS[slot][t].vcpu.load(Ordering::SeqCst);
            if t != me {
                L2_LANE_CALLS.fetch_add(1, Ordering::Relaxed);
            }
            let e0 = vcpu::VCPUS[vcpu::idx(slot, tk)]
                .exits
                .load(Ordering::SeqCst);
            match serve(cfg, slot, t, me, host) {
                Served::Reply(o) => {
                    // 处理的时候 vCPU 照样在跑别的线程（退出数在涨）
                    let e1 = vcpu::VCPUS[vcpu::idx(slot, tk)]
                        .exits
                        .load(Ordering::SeqCst);
                    if e1 > e0 + 2 {
                        L2_OVERLAPPED.fetch_add(1, Ordering::Relaxed);
                    }
                    reply_async(slot, t, &o);
                }
                Served::Done(e) => return Ok(e),
                Served::Fail(m) => {
                    if !g.poisoned.swap(true, Ordering::SeqCst) {
                        crate::println!("[l2] guest slot {slot}: context {t} failed, the guest is torn down: {m}");
                    }
                    return Err(m);
                }
            }
            continue 'outer;
        }
        if live_ctx(slot, k) == 1
            && lanes_of(slot, me) == 0
            && !VTHREAD[v].load(Ordering::SeqCst)
            && vcpu::VCPUS[v]
                .runner
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
        {
            let r = run_vcpu(
                cfg,
                slot,
                k,
                Role::Task {
                    me,
                    host: &mut *host,
                },
            );
            vcpu::VCPUS[v].runner.store(false, Ordering::SeqCst);
            notify_owners(slot, k);
            match r {
                Ok(Stop::Done(e)) => return Ok(e),
                Ok(_) => continue,
                Err(m) => return Err(m),
            }
        }
        host.tick();
        if let Some(why) = host.cancelled() {
            return Err(why);
        }
        cc.ev.wait(seen, 20);
    }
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
    /// 一个 vCPU 上最多几个任务（`l2threads=N`，默认 2）：没有空着的 vCPU 时，同组的任务在已经有任务的 vCPU 上
    /// 当第二个 guest 线程（guest 按自己的 APIC 定时器抢占着轮流跑）；1 是不这样做
    pub threads: usize,
    /// 这个任务的检查点标志（F_CKPT：宿主要检查点时，`run` 开始时按 `wants_checkpoint` 定）
    ck: u64,
}

impl Drop for L2Runtime {
    fn drop(&mut self) {
        if !self.held {
            return;
        }
        match self.what {
            Use::Slot(s) => BUSY[s].store(false, Ordering::Release),
            Use::Join(s, t) => {
                // 分到了上下文、还没跑：还回去
                CTXS[s][t].state.store(C_FREE, Ordering::SeqCst);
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
            threads: 2,
            ck: 0,
        })
    }

    /// 一个 vCPU 上最多几个任务（命令行 `l2threads=N`）
    pub fn set_threads(&mut self, n: usize) {
        self.threads = n.clamp(1, MAX_CTX);
    }

    /// 按 Pod 定 vCPU 数时的上限（命令行 `l2maxvcpus=N`）
    pub fn set_max_vcpus(&mut self, n: usize) {
        self.max_vcpus = n.clamp(1, MAX_VCPUS);
    }

    /// 下一个任务的 guest 开机时的自检标志（测试用）：bit 0 定时器 / NMI，bit 1 vCPU 0 切到 xAPIC 模式，
    /// bit 2 忙着时的定时器精度
    pub fn set_guest_flags(&mut self, f: u64) {
        self.flags = f & (F_TIMER_TEST | F_XAPIC | F_TPREC);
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
            threads: self.threads,
            ck: self.ck,
        }
    }

    /// 加入一个同组、在跑的 guest：先找空着的 AP（没有上下文的 vCPU），没有时找任务最少、不到 `threads` 个的 vCPU
    /// （当那个 vCPU 上的第二个 guest 线程）；还要一个空的任务上下文。返回那个上下文的句柄
    pub fn join(&mut self, group: &str) -> Option<L2Runtime> {
        self.join_hash(group_hash(group))
    }

    fn can_join(&self) -> bool {
        // guest 的 vCPU 数可能按 Pod 定：节点默认 1 个时也可能有多 vCPU 的 guest 可加入；
        // 一个 vCPU 能跑几个任务时 1 个 vCPU 的 guest 也能加入
        self.vcpus > 1 || self.max_vcpus > 1 || self.threads > 1
    }

    fn join_hash(&mut self, h: u64) -> Option<L2Runtime> {
        if h == 0 || !self.can_join() {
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
            // (任务数, 不是 AP, vCPU)：最少的；一样多时先 AP
            let mut best: Option<(usize, bool, usize)> = None;
            for k in 0..n {
                let st = vcpu::VCPUS[vcpu::idx(s, k)].state.load(Ordering::SeqCst);
                if st == vcpu::ST_DEAD {
                    continue;
                }
                let load = live_ctx(s, k);
                if load > 0 && load >= self.threads {
                    continue;
                }
                let key = (load, k == 0, k);
                if best.is_none_or(|b| key < b) {
                    best = Some(key);
                }
            }
            let Some((_, _, k)) = best else {
                continue;
            };
            let Some(t) = (1..MAX_CTX).find(|&t| {
                CTXS[s][t].state.load(Ordering::SeqCst) == C_FREE && guest_ctx_free(s, t)
            }) else {
                continue;
            };
            let c = &CTXS[s][t];
            c.owner.store(t, Ordering::SeqCst);
            c.vcpu.store(k, Ordering::SeqCst);
            c.posted.store(false, Ordering::SeqCst);
            c.state.store(C_TASK, Ordering::SeqCst);
            g.active.fetch_add(1, Ordering::SeqCst);
            let mut r = self.handle(Use::Join(s, t));
            r.group = h;
            return Some(r);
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

    /// AMD 的后端（SVM）
    pub fn is_svm(&self) -> bool {
        self.backend == Backend::Svm
    }

    /// 要一个空槽的句柄（测试用，和 [`Isolator::split_for`] 拿到空槽时一样，但返回具体类型）
    pub fn split_slot(&mut self, group: &str) -> Option<L2Runtime> {
        if self.what != Use::Root {
            return None;
        }
        let n = self.usable_slots();
        let s = (1..n).chain(0..1.min(n)).find(|&s| {
            BUSY[s]
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
        })?;
        self.group = group_hash(group);
        Some(self.handle(Use::Slot(s)))
    }

    /// 槽 `s` 的 guest 里的统计（guest 开着时读 guest 的内存，测试用）：换线程的次数、其中时间片到了被抢占的次数、
    /// 在 vCPU 0 以外跑的 `par` 线数
    pub fn guest_counters(s: usize) -> (u64, u64, u64) {
        let rd =
            |p: *const AtomicU64| unsafe { (host_addr(s, p as u64) as *const u64).read_volatile() };
        (
            rd(core::ptr::addr_of!(G_SWITCHES)),
            rd(core::ptr::addr_of!(G_PREEMPTS)),
            rd(core::ptr::addr_of!(G_REMOTE_LANES)),
        )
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
        // 上下文 0（vCPU 0 的任务）的任务区和邮箱先变成私有页；别的上下文分出去时再复制（见 privatize_ctx）
        private_range(
            slot,
            core::ptr::addr_of!(JOBS[0]) as u64,
            core::mem::size_of::<Job>() as u64,
        )?;
        private_range(
            slot,
            core::ptr::addr_of!(MAILS[0]) as u64,
            core::mem::size_of::<Mail>() as u64,
        )?;
        for c in CTXS[slot].iter() {
            c.state.store(C_FREE, Ordering::SeqCst);
            c.posted.store(false, Ordering::SeqCst);
        }
        for k in 0..MAX_VCPUS {
            VTHREAD[vcpu::idx(slot, k)].store(false, Ordering::SeqCst);
        }
        let c0 = &CTXS[slot][0];
        c0.prio
            .store(crate::sched::current_prio(), Ordering::SeqCst);
        c0.owner.store(0, Ordering::SeqCst);
        c0.vcpu.store(0, Ordering::SeqCst);
        c0.state.store(C_TASK, Ordering::SeqCst);
        (*(host_addr(slot, core::ptr::addr_of!(MAILS[0]) as u64) as *mut Mail)).kind = 0;
        let job = &mut *(host_addr(slot, core::ptr::addr_of!(JOBS[0]) as u64) as *mut Job);
        write_job(job, self.backend, src, caps, lim);
        job.vcpus = n as u64;
        job.flags = self.flags | self.ck;
        job.seq = 0;
        job.vcpu = 0;
        job.kind = J_TASK;
        job.owner = 0;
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
            if self.group != 0 && self.can_join() {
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

    /// 在槽 `slot` 上开一个 guest，任务在 vCPU 0 上跑（上下文 0；开始时这个线程自己运行 vCPU 0）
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
                        task_loop(cfg, slot, 0, host)
                    }
                    Err(e) => Err(e),
                },
                Err(e) => Err(e),
            }
        };
        self.last_private_pages = unsafe { USED[slot] };
        // vCPU 0 的任务做完了：别的任务还在用这个 guest（加入的、在 vCPU 0 上当第二个线程的）时它留着，最后一个走的拆掉
        finish_ctx(slot, 0, r.is_ok());
        leave_guest(slot);
        r
    }

    /// 加入槽 `slot` 的 guest，任务在上下文 `t` 上跑（它的 vCPU 是 join 时挑的：空着的 AP，或者已经有任务的 vCPU）
    fn run_join(
        &mut self,
        slot: usize,
        t: usize,
        src: &str,
        caps: &[&str],
        lim: &Limits,
        host: &mut dyn Host,
    ) -> Result<Exec, String> {
        let g = &GUESTS[slot];
        let k = CTXS[slot][t].vcpu.load(Ordering::SeqCst);
        let v = vcpu::idx(slot, k);
        let c = &vcpu::VCPUS[v];
        let cfg = self.cfg();
        CTXS[slot][t]
            .prio
            .store(crate::sched::current_prio(), Ordering::SeqCst);
        let r = (|| {
            if src.len() > SRC_BYTES {
                return Err(format!("program larger than {SRC_BYTES} bytes"));
            }
            // AP 还没收到 SIPI 的话等它（有 bring-up 线程运行它以后，任务派过去它在空闲循环里就会接）
            let t0 = crate::clock::millis();
            loop {
                let st = c.state.load(Ordering::SeqCst);
                if g.poisoned.load(Ordering::SeqCst) || st == vcpu::ST_DEAD {
                    return Err("the shared L2 guest failed".into());
                }
                if vcpu_up(v) {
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
            let others = live_ctx(slot, k) - 1;
            if others == 0 {
                crate::println!(
                    "[l2] guest slot {slot}: a second task runs on vCPU {k} ({} vCPUs, same namespace)",
                    g.vcpus.load(Ordering::Relaxed)
                );
            } else {
                L2_THREAD_JOINS.fetch_add(1, Ordering::Relaxed);
                crate::println!(
                    "[l2] guest slot {slot}: a task joins vCPU {k} as guest thread {t} next to {others} other task(s) (same namespace; the guest's APIC timer preempts them)"
                );
            }
            let (backend, ck) = (self.backend, self.ck);
            unsafe {
                start_ctx(slot, t, k, J_TASK, t, |job| {
                    write_job(job, backend, src, caps, lim);
                    job.flags = ck;
                })?;
            }
            // 这个 vCPU 上已经有别的任务：它的 L1 线程交给 vCPU 线程，工具调用各回各的主人
            if others > 0 {
                ensure_vthread(cfg, slot, k);
            }
            task_loop(cfg, slot, t, host)
        })();
        finish_ctx(slot, t, r.is_ok());
        self.held = false;
        leave_guest(slot);
        r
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

/// SIPI：按启动记录起一个 bring-up 线程运行 AP `v`（直到它进空闲循环、上面没有上下文）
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
    // bring-up 线程拿着这个 vCPU（起线程之前就占上：一个 CPU 时它还没跑，加入的任务的线程不能先去运行一个
    // 还没设好 VMCB / VMCS 的 vCPU）
    vcpu::VCPUS[vcpu::idx(slot, k)]
        .runner
        .store(true, Ordering::SeqCst);
    let ok = crate::sched::spawn("l2-vcpu", crate::sched::current_prio(), pin, move || {
        let v = vcpu::idx(slot, k);
        let c = &vcpu::VCPUS[v];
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
                    if real && r.is_ok() && c.state.load(Ordering::SeqCst) == vcpu::ST_ONLINE {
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
        notify_owners(slot, k);
        GUESTS[slot].threads.fetch_sub(1, Ordering::SeqCst);
    }) != 0;
    if !ok {
        vcpu::VCPUS[vcpu::idx(slot, k)]
            .runner
            .store(false, Ordering::SeqCst);
        g.threads.fetch_sub(1, Ordering::SeqCst);
        return Err("cannot start a vCPU thread".into());
    }
    Ok(())
}

/// vCPU 已经能运行了：上线了，或者正在上线、bring-up 线程已经拿着它（SIPI 记下 STARTING 和起 bring-up 线程之间
/// 还没设好 VMCB / VMCS，别的线程不能去运行它）
fn vcpu_up(v: usize) -> bool {
    let c = &vcpu::VCPUS[v];
    match c.state.load(Ordering::SeqCst) {
        vcpu::ST_ONLINE => true,
        vcpu::ST_STARTING => c.runner.load(Ordering::SeqCst),
        _ => false,
    }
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

/// 运行槽 `slot` 的 vCPU `k`，处理它的退出，直到：任务的线程（快速路径）的任务做完（DONE）或者要把 vCPU 交出去
/// （Handoff）；bring-up 线程 / vCPU 线程运行的 vCPU 上没有上下文了、停在空闲循环里（Parked）
fn run_vcpu(cfg: Cfg, slot: usize, k: usize, mut role: Role) -> Result<Stop, String> {
    let g = &GUESTS[slot];
    let v = vcpu::idx(slot, k);
    let c = &vcpu::VCPUS[v];
    let n = g.vcpus.load(Ordering::Relaxed);
    let task = matches!(role, Role::Task { .. });
    let bringup = matches!(role, Role::Bringup);
    struct Running(Cfg, usize);
    impl Drop for Running {
        fn drop(&mut self) {
            // 没有线程运行这个 vCPU 了：Intel 上在这个 CPU 上 VMCLEAR 它，下一个运行它的线程在哪个 CPU 上都行
            if self.0.backend == Backend::Vmx {
                vmx::sandbox_release(self.1);
            }
        }
    }
    let _running = Running(cfg, v);
    // 实模式蹦床的看门狗：从实模式开始的 AP 过了这么久还在蹦床里（低 1 MiB、没开分页），就当蹦床失败
    // （比如在实模式里出了异常、跳进全 0 的中断向量表里打转，不会自己退出），退回半虚拟化的启动记录
    let t0 = crate::clock::millis();
    let fail = |m: String| -> Result<Stop, String> {
        // guest 自己出了问题（不是被取消）：同一个 guest 上的别的任务也不能再信它
        if !g.poisoned.swap(true, Ordering::SeqCst) {
            crate::println!("[l2] guest slot {slot}: vCPU {k} failed, the guest is torn down: {m}");
        }
        for j in 0..n {
            vcpu::VCPUS[vcpu::idx(slot, j)].ev.notify();
        }
        for cc in CTXS[slot].iter() {
            cc.ev.notify();
        }
        Err(m)
    };
    // 同一页上连着的写时复制缺页（已经是私有页了还在缺：第二层页表没刷掉的话会一直这样）
    let mut last_fault = (u64::MAX, 0u32);
    for _ in 0..MAX_EXITS {
        if g.poisoned.load(Ordering::SeqCst) {
            return Err("the shared L2 guest failed on another vCPU".into());
        }
        if !task && g.stopping.load(Ordering::SeqCst) {
            return Ok(Stop::Parked);
        }
        // 任务的线程只在 vCPU 上只有它自己的上下文、没有等它处理的请求时运行这个 vCPU：否则交给 vCPU 线程
        if let Role::Task { me, .. } = role {
            if live_ctx(slot, k) > 1 || posted_any(slot, me) || lanes_of(slot, me) > 0 {
                ensure_vthread(cfg, slot, k);
                L2_HANDOFFS.fetch_add(1, Ordering::Relaxed);
                return Ok(Stop::Handoff);
            }
        }
        // VM 退出后 VMX 把 RFLAGS 设成 0x2（关中断）：恢复成进去之前的样子，
        // 这个线程照样能被时钟中断抢占（guest 自己的中断退出以后才处理）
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
                        if write && ecx == vcpu::X2_ICR {
                            wake_parked(cfg, slot);
                        }
                        continue;
                    }
                    Err(()) => return fail(format!("guest accessed MSR {ecx:#x}")),
                }
            }
            // 窗口里的页都映射着：缺页只可能是写只读的模板页，复制一份私有页再继续
            Exit::Fault(a) if a < GUEST_SIZE => {
                let page = a >> 12;
                last_fault = if last_fault.0 == page {
                    (page, last_fault.1 + 1)
                } else {
                    (page, 0)
                };
                if last_fault.1 > 1000 {
                    return fail(format!("guest faulted on its own page at {a:#x}"));
                }
                if let Err(m) = cow_fault(slot, k, a) {
                    return fail(m);
                }
                continue;
            }
            Exit::Fault(a) if in_trampoline(cfg, v, task) => {
                return Ok(Stop::RealModeFailed(format!("nested page fault at {a:#x}")))
            }
            // 本地 APIC 的 MMIO（xAPIC 模式）：解码那条 mov 指令、模拟寄存器访问、跳过它
            Exit::Fault(a) if vcpu::xapic_page(v, a) => {
                let mut icr = vcpu::Icr::Done;
                if let Err(m) = mmio_apic(cfg, slot, k, a, &mut icr) {
                    return fail(m);
                }
                if let vcpu::Icr::Start(t, vec) = icr {
                    if let Err(m) = start_ap(cfg, slot, t - vcpu::idx(slot, 0), vec) {
                        return fail(m);
                    }
                }
                wake_parked(cfg, slot);
                continue;
            }
            Exit::Fault(a) => {
                return fail(format!(
                    "guest touched memory outside its sandbox at {a:#x}"
                ))
            }
            Exit::Hlt => {
                if bringup && cfg.backend == Backend::Svm && svm::sandbox_real_mode(v) {
                    return Ok(Stop::RealModeBroken);
                }
                if in_trampoline(cfg, v, task) {
                    return Ok(Stop::RealModeFailed("HLT".into()));
                }
                cfg.skip(v, 1);
                // AP 第一次停进空闲循环：上线了
                if bringup {
                    let _ = c.state.compare_exchange(
                        vcpu::ST_STARTING,
                        vcpu::ST_ONLINE,
                        Ordering::SeqCst,
                        Ordering::SeqCst,
                    );
                }
                vcpu::poll_timer(v);
                if vcpu::has_irr(v) {
                    continue;
                }
                let (me, mut host) = match &mut role {
                    Role::Task { me, host } => (Some(*me), Some(&mut **host)),
                    _ => (None, None),
                };
                if me.is_none() && live_ctx(slot, k) == 0 {
                    // 这个 vCPU 上没有上下文了：停下（任务来了由那个任务的线程或者 vCPU 线程接着运行它）
                    return Ok(Stop::Parked);
                }
                // 只有一个 vCPU、只有自己这个线程、定时器又没开：guest 在等不会来的东西
                if me.is_some() && n == 1 && !vcpu::timer_armed(v) && live_ctx(slot, k) == 1 {
                    return fail("guest halted without a result".into());
                }
                // 等中断（别的 vCPU 的 IPI、自己的定时器、NMI、L1 的门铃）：睡着，不占 CPU；顺便发心跳、看取消
                vcpu::HLT_SLEEPS.fetch_add(1, Ordering::Relaxed);
                let t0 = crate::clock::millis();
                loop {
                    let seen = c.ev.seq();
                    vcpu::poll_timer(v);
                    if vcpu::has_irr(v)
                        || g.poisoned.load(Ordering::SeqCst)
                        || g.stopping.load(Ordering::SeqCst)
                    {
                        break;
                    }
                    if let (Some(me), Some(h)) = (me, host.as_mut()) {
                        h.tick();
                        if let Some(why) = h.cancelled() {
                            return Err(why);
                        }
                        // 要交出去了（来了别的上下文、转来了请求）
                        if live_ctx(slot, k) > 1 || posted_any(slot, me) || lanes_of(slot, me) > 0 {
                            break;
                        }
                    } else if live_ctx(slot, k) == 0 {
                        return Ok(Stop::Parked);
                    }
                    let timer = vcpu::timer_armed(v);
                    if me.is_some() && !timer && crate::clock::millis() > t0 + 30_000 {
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
        // hypercall：RDI 是发起的上下文
        cfg.skip(v, 3);
        let t = unsafe { (*regs_ptr(v)).0[5] } as usize;
        if t >= MAX_CTX {
            return fail(format!("hypercall from a bad context {t}"));
        }
        let cc = &CTXS[slot][t];
        let st = cc.state.load(Ordering::SeqCst);
        if st != C_TASK && st != C_LANE {
            // 被杀掉、guest 还没收掉的线程：让它等（门铃让 guest 收掉它）
            cfg.set_rax(v, 1);
            vcpu::deliver(v, VEC_JOB);
            continue;
        }
        if cc.vcpu.load(Ordering::SeqCst) != k {
            return fail(format!("hypercall from context {t} on the wrong vCPU"));
        }
        let mail = unsafe { &mut *mail_of(slot, t) };
        let kind = mail.kind;
        let mine = matches!(&role, Role::Task { me, .. } if *me == t);
        if kind == K_TICK {
            // 心跳：快速路径上交给自己的宿主；别的上下文的主人自己在发心跳
            if let Role::Task { host, .. } = &mut role {
                if mine {
                    host.tick();
                    if let Some(why) = host.cancelled() {
                        return Err(why);
                    }
                }
            }
            mail.len = 0;
            cfg.set_rax(v, 0);
            continue;
        }
        if mine && live_ctx(slot, k) == 1 && !posted_any(slot, t) {
            // 快速路径：这个 vCPU 上只有这个任务，直接交给它的宿主，回复写回邮箱
            let Role::Task { host, .. } = &mut role else {
                unreachable!()
            };
            match serve(cfg, slot, t, t, &mut **host) {
                Served::Reply(o) => {
                    write_reply(mail, &o);
                    cfg.set_rax(v, 0);
                    continue;
                }
                Served::Done(e) => return Ok(Stop::Done(e)),
                Served::Fail(m) => return fail(m),
            }
        }
        // 转给主人：guest 里这个线程等门铃，vCPU 接着跑别的线程
        post(slot, t);
        cfg.set_rax(v, 1);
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

    /// guest 里的任务做检查点、从检查点接着跑（K_CKPT / K_RESUME / K_DISCARD）
    fn checkpoints(&self) -> bool {
        true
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
        // 检查点：guest 里的虚拟机自己序列化（见 K_CKPT）
        self.ck = if host.wants_checkpoint() { F_CKPT } else { 0 };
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
