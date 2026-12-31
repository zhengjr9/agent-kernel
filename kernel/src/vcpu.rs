//! L2 guest 的虚拟 CPU（vCPU）：一个 guest 可以有几个 vCPU（`l2vcpus=N`），每个 vCPU 由 L1 的一个调度器线程
//! 运行（任务线程，或者 AP 上线时起的 bring-up 线程），VMCB / VMCS 和通用寄存器按 vCPU 分开（svm.rs / vmx.rs）。
//!
//! 这里是两个后端共用的部分：每个 vCPU 一个**模拟的本地 APIC**（x2APIC 的 MSR 接口，trap-and-emulate：
//! guest 的 RDMSR / WRMSR 全都退出到 L1，L1 在这里模拟 ID、版本、TPR、EOI、SVR、ISR / IRR 和 ICR；
//! guest 经 `IA32_APIC_BASE` 切到 xAPIC 模式以后是 MMIO 接口：基址那一页不在第二层页表里，访问时缺页退出，
//! sandbox.rs 解码那条 mov 指令，这里按偏移模拟同一组寄存器（加上 xAPIC 才有的 LDR / DFR 和分两半的 ICR）），
//! 以及 vCPU 的运行状态（在不在 guest 里、在哪个 CPU 上、退出了几次），用来把中断送进去（踢一下正在跑的 vCPU，
//! 让它退出、下次进入时注入）和做第二层页表的 TLB 击落（写时复制改了表项以后等别的 vCPU 退出一次）。
use crate::sched::Event;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering};

/// 一个 guest 最多几个 vCPU
pub const MAX_VCPUS: usize = 4;
/// 全部 vCPU（每个槽 MAX_VCPUS 个）
pub const NV: usize = crate::sandbox::MAX_SLOTS * MAX_VCPUS;

/// 没上线（等 INIT）
pub const ST_OFF: u8 = 0;
/// 收到 INIT，等 SIPI
pub const ST_WAIT_SIPI: u8 = 1;
/// 收到 SIPI，bring-up 线程在跑它
pub const ST_STARTING: u8 = 2;
/// 上线了（guest 里的 AP 进了自己的空闲循环）
pub const ST_ONLINE: u8 = 3;
/// 不能再用了（它上面的任务被取消或者出错了，guest 里的状态不可信）
pub const ST_DEAD: u8 = 4;

/// guest 的 x2APIC 基址 MSR 和 MSR 区间
pub const MSR_APIC_BASE: u32 = 0x1B;
const X2_ID: u32 = 0x802;
const X2_VERSION: u32 = 0x803;
pub const X2_TPR: u32 = 0x808;
const X2_PPR: u32 = 0x80A;
const X2_EOI: u32 = 0x80B;
const X2_LDR: u32 = 0x80D;
const X2_SVR: u32 = 0x80F;
const X2_ISR0: u32 = 0x810;
const X2_TMR0: u32 = 0x818;
const X2_IRR0: u32 = 0x820;
const X2_ESR: u32 = 0x828;
pub const X2_ICR: u32 = 0x830;
pub const X2_SELF_IPI: u32 = 0x83F;
/// LVT：CMCI、定时器、温度、性能计数器、LINT0、LINT1、错误
pub const X2_LVT_CMCI: u32 = 0x82F;
pub const X2_LVT_TIMER: u32 = 0x832;
pub const X2_LVT_THERMAL: u32 = 0x833;
pub const X2_LVT_PMC: u32 = 0x834;
pub const X2_LVT_LINT0: u32 = 0x835;
pub const X2_LVT_LINT1: u32 = 0x836;
pub const X2_LVT_ERROR: u32 = 0x837;
/// 定时器的初值、当前值、分频
pub const X2_TIMER_INIT: u32 = 0x838;
pub const X2_TIMER_CUR: u32 = 0x839;
pub const X2_TIMER_DIV: u32 = 0x83E;
pub const X2_ESR_REG: u32 = X2_ESR;
pub const X2_SVR_REG: u32 = X2_SVR;
/// TSC-deadline 模式的截止时间（guest 的 TSC 就是宿主的 TSC：SVM / VMX 都不做 TSC 偏移）
pub const MSR_TSC_DEADLINE: u32 = 0x6E0;
/// 模拟的 APIC 定时器的输入时钟（分频之前）：100 MHz，每毫秒 100000 个计数
pub const TIMER_HZ: u64 = 100_000_000;
const TICKS_PER_MS: u64 = TIMER_HZ / 1000;
/// LVT 的屏蔽位、定时器的模式（bit 17..18：0 单次、1 周期、2 TSC-deadline）
pub const LVT_MASKED: u32 = 1 << 16;
pub const TIMER_PERIODIC: u32 = 1 << 17;
pub const TIMER_DEADLINE: u32 = 2 << 17;
/// LVT 下标（`Vcpu::lvt`）
const L_TIMER: usize = 0;
const L_THERMAL: usize = 1;
const L_PMC: usize = 2;
const L_LINT0: usize = 3;
const L_LINT1: usize = 4;
const L_ERROR: usize = 5;
const L_CMCI: usize = 6;

pub struct Vcpu {
    irr: [AtomicU64; 4],
    isr: [AtomicU64; 4],
    pub state: AtomicU8,
    /// 有线程在运行它（同一时刻只能一个）
    pub runner: AtomicBool,
    /// 正在 guest 里（进入前置上、退出后清掉），送中断和 TLB 击落时看
    pub in_guest: AtomicBool,
    /// 最近一次进入 guest 时所在的 CPU
    pub cpu: AtomicUsize,
    /// 退出次数（TLB 击落等它变）
    pub exits: AtomicU64,
    /// 有中断送来了（HLT 里睡着的运行线程等它）
    pub ev: Event,
    tpr: AtomicU32,
    svr: AtomicU32,
    /// 收到的 SIPI 向量（0x100 | 向量；0 是没有）
    pub sipi: AtomicU32,
    /// 换过几次物理 CPU（同一个 vCPU 先后在不同的 CPU 上进 guest）
    pub migrations: AtomicU64,
    /// LVT（下标见 L_TIMER……），复位后都是屏蔽的
    lvt: [AtomicU32; 7],
    /// 定时器：初值、分频寄存器的原值、下一次到期的宿主 TSC（0 是没开）、周期模式的周期（TSC 周期数）、
    /// TSC-deadline 模式下 guest 写的截止时间（到期后读回 0）
    timer_init: AtomicU32,
    timer_div: AtomicU32,
    deadline: AtomicU64,
    period: AtomicU64,
    tsc_deadline: AtomicU64,
    /// 有一个 NMI 等着送进去（NMI 不进 IRR，只有一个“挂着”的位，和真的本地 APIC 一样）
    nmi: AtomicBool,
    /// ESR：攒着的错误（写 ESR 时搬进 `esr`，读的是 `esr`）
    esr_pending: AtomicU32,
    esr: AtomicU32,
    /// `IA32_APIC_BASE` 的基址和 EN（bit 11）、EXTD（bit 10，x2APIC 模式）位（BSP 位读的时候按 vCPU 0 算）
    apic_base: AtomicU64,
    /// xAPIC 模式的逻辑目标寄存器（bit 24..31）、目标格式寄存器（bit 28..31：全 1 平坦，0 簇）、ICR 的高半部分（目标）
    /// 和最近写的低半部分
    xldr: AtomicU32,
    dfr: AtomicU32,
    icr_hi: AtomicU32,
    icr_lo: AtomicU32,
}

/// `IA32_APIC_BASE` 的位：本地 APIC 开着、x2APIC 模式、BSP
pub const APIC_EN: u64 = 1 << 11;
pub const APIC_EXTD: u64 = 1 << 10;
const APIC_BSP: u64 = 1 << 8;
/// 复位后的基址和模式：开着、x2APIC（guest 内核一上来就用 x2APIC 的 MSR，相当于固件已经打开了 x2APIC；
/// INIT 不把模式复位成 xAPIC）
const APIC_BASE_RESET: u64 = 0xFEE0_0000 | APIC_EN | APIC_EXTD;

impl Vcpu {
    const fn new() -> Vcpu {
        Vcpu {
            irr: [const { AtomicU64::new(0) }; 4],
            isr: [const { AtomicU64::new(0) }; 4],
            state: AtomicU8::new(ST_OFF),
            runner: AtomicBool::new(false),
            in_guest: AtomicBool::new(false),
            cpu: AtomicUsize::new(usize::MAX),
            exits: AtomicU64::new(0),
            ev: Event::new(),
            tpr: AtomicU32::new(0),
            svr: AtomicU32::new(0xFF),
            sipi: AtomicU32::new(0),
            migrations: AtomicU64::new(0),
            lvt: [const { AtomicU32::new(LVT_MASKED) }; 7],
            timer_init: AtomicU32::new(0),
            timer_div: AtomicU32::new(0),
            deadline: AtomicU64::new(0),
            period: AtomicU64::new(0),
            tsc_deadline: AtomicU64::new(0),
            nmi: AtomicBool::new(false),
            esr_pending: AtomicU32::new(0),
            esr: AtomicU32::new(0),
            apic_base: AtomicU64::new(APIC_BASE_RESET),
            xldr: AtomicU32::new(0),
            dfr: AtomicU32::new(0xFFFF_FFFF),
            icr_hi: AtomicU32::new(0),
            icr_lo: AtomicU32::new(0),
        }
    }
}

pub static VCPUS: [Vcpu; NV] = [const { Vcpu::new() }; NV];

/// 槽 `slot` 的第 `k` 个 vCPU 的全局下标
pub fn idx(slot: usize, k: usize) -> usize {
    slot * MAX_VCPUS + k
}

/// guest 开机时：清掉模拟 APIC 的状态
pub fn reset(v: usize, state: u8) {
    let c = &VCPUS[v];
    for i in 0..4 {
        c.irr[i].store(0, Ordering::SeqCst);
        c.isr[i].store(0, Ordering::SeqCst);
    }
    c.tpr.store(0, Ordering::Relaxed);
    c.svr.store(0xFF, Ordering::Relaxed);
    c.sipi.store(0, Ordering::Relaxed);
    c.cpu.store(usize::MAX, Ordering::Relaxed);
    c.apic_base.store(APIC_BASE_RESET, Ordering::SeqCst);
    c.xldr.store(0, Ordering::Relaxed);
    c.dfr.store(0xFFFF_FFFF, Ordering::Relaxed);
    c.icr_hi.store(0, Ordering::Relaxed);
    c.icr_lo.store(0, Ordering::Relaxed);
    for l in &c.lvt {
        l.store(LVT_MASKED, Ordering::Relaxed);
    }
    c.timer_init.store(0, Ordering::Relaxed);
    c.timer_div.store(0, Ordering::Relaxed);
    c.deadline.store(0, Ordering::SeqCst);
    c.period.store(0, Ordering::Relaxed);
    c.tsc_deadline.store(0, Ordering::Relaxed);
    c.nmi.store(false, Ordering::SeqCst);
    c.esr_pending.store(0, Ordering::Relaxed);
    c.esr.store(0, Ordering::Relaxed);
    c.state.store(state, Ordering::SeqCst);
}

/// 送进 guest 的中断数、跨 vCPU 的 IPI 数、SIPI 数、HLT 里睡下的次数、TLB 击落次数（测试和日志用）
pub static INJECTED: AtomicU64 = AtomicU64::new(0);
pub static IPIS: AtomicU64 = AtomicU64::new(0);
pub static SIPIS: AtomicU64 = AtomicU64::new(0);
pub static HLT_SLEEPS: AtomicU64 = AtomicU64::new(0);
pub static SHOOTDOWNS: AtomicU64 = AtomicU64::new(0);
/// 模拟的定时器到期次数（屏蔽的也算）、因此送进去的中断数、送进 guest 的 NMI 数、经 LVT 送的错误中断数
pub static TIMER_FIRES: AtomicU64 = AtomicU64::new(0);
pub static TIMER_IRQS: AtomicU64 = AtomicU64::new(0);
pub static NMIS: AtomicU64 = AtomicU64::new(0);
pub static NMI_INJECTED: AtomicU64 = AtomicU64::new(0);
pub static ERROR_IRQS: AtomicU64 = AtomicU64::new(0);

fn highest(bits: &[AtomicU64; 4]) -> Option<u8> {
    for i in (0..4).rev() {
        let w = bits[i].load(Ordering::SeqCst);
        if w != 0 {
            return Some((i * 64 + 63 - w.leading_zeros() as usize) as u8);
        }
    }
    None
}

/// 能送进去的最高优先级的中断（比正在处理的和 TPR 的优先级类都高）
pub fn pending(v: usize) -> Option<u8> {
    let c = &VCPUS[v];
    let vec = highest(&c.irr)?;
    let isr = highest(&c.isr).map(|x| x as u32).unwrap_or(0);
    let ppr = (c.tpr.load(Ordering::Relaxed) & 0xF0).max(isr & 0xF0);
    if (vec as u32 & 0xF0) > ppr {
        Some(vec)
    } else {
        None
    }
}

/// IRR 里有没有中断（不管优先级：HLT 时有就不睡），或者有 NMI 挂着（NMI 不管 IF 都叫醒 HLT）
pub fn has_irr(v: usize) -> bool {
    VCPUS[v].irr.iter().any(|w| w.load(Ordering::SeqCst) != 0)
        || VCPUS[v].nmi.load(Ordering::SeqCst)
}

/// 只记进 IRR（运行这个 vCPU 的线程自己调：不用叫醒谁、踢谁）
fn set_irr(v: usize, vec: u8) {
    VCPUS[v].irr[vec as usize / 64].fetch_or(1u64 << (vec % 64), Ordering::SeqCst);
}

/// 给 vCPU `v` 送一个 NMI（ICR 的 NMI 投递、LINT1 设成 NMI 时 L1 拉一下 LINT1）
pub fn nmi(v: usize) {
    let c = &VCPUS[v];
    NMIS.fetch_add(1, Ordering::Relaxed);
    c.nmi.store(true, Ordering::SeqCst);
    c.ev.notify();
    kick(v);
}

/// 有没有 NMI 等着送（注入的一方看）
pub fn nmi_pending(v: usize) -> bool {
    VCPUS[v].nmi.load(Ordering::SeqCst)
}

/// NMI 送进去了（svm.rs / vmx.rs 注入时调）
pub fn take_nmi(v: usize) -> bool {
    let t = VCPUS[v].nmi.swap(false, Ordering::SeqCst);
    if t {
        NMI_INJECTED.fetch_add(1, Ordering::Relaxed);
    }
    t
}

/// L1 拉一下 vCPU `v` 的 LINT0 / LINT1 引脚（`pin` 0 / 1）：按那一项 LVT 的设置送固定投递的中断或者 NMI，
/// 屏蔽着或者是别的投递方式（SMI、INIT、ExtINT）时什么也不做。返回送了没有
pub fn lint(v: usize, pin: usize) -> bool {
    let l = VCPUS[v].lvt[if pin == 0 { L_LINT0 } else { L_LINT1 }].load(Ordering::SeqCst);
    if l & LVT_MASKED != 0 {
        return false;
    }
    match (l >> 8) & 7 {
        0 if l as u8 >= 16 => {
            deliver(v, l as u8);
            true
        }
        4 => {
            nmi(v);
            true
        }
        _ => false,
    }
}

/// vCPU `v` 的 LINT1 设成了不屏蔽的 NMI 投递（测试等 guest 设好再拉引脚）
pub fn lint1_is_nmi(v: usize) -> bool {
    let l = VCPUS[v].lvt[L_LINT1].load(Ordering::SeqCst);
    l & LVT_MASKED == 0 && (l >> 8) & 7 == 4
}

/// 本地 APIC 的一个错误（ESR 的位）：记下来，LVT 的错误项不屏蔽时送它的向量
fn apic_error(v: usize, bit: u32) {
    let c = &VCPUS[v];
    c.esr_pending.fetch_or(bit, Ordering::SeqCst);
    let l = c.lvt[L_ERROR].load(Ordering::SeqCst);
    if l & LVT_MASKED == 0 && l as u8 >= 16 {
        ERROR_IRQS.fetch_add(1, Ordering::Relaxed);
        deliver(v, l as u8);
    }
}

// ------------------------------------------------------------------ 定时器

/// 分频寄存器（bit 0、1、3）→ 分频数
fn divisor(cfg: u32) -> u64 {
    let x = (cfg & 3) | ((cfg >> 1) & 4);
    if x == 7 {
        1
    } else {
        2 << x
    }
}

/// `ticks` 个定时器计数（分频以后）是多少个 TSC 周期
fn ticks_to_tsc(ticks: u64, div: u64) -> u64 {
    let tpm = crate::clock::tsc_per_ms().max(1) as u128;
    ((ticks as u128 * div as u128 * tpm) / TICKS_PER_MS as u128).max(1) as u64
}

fn tsc_to_ticks(tsc: u64, div: u64) -> u64 {
    let tpm = crate::clock::tsc_per_ms().max(1) as u128;
    ((tsc as u128 * TICKS_PER_MS as u128) / (tpm * div as u128)) as u64
}

fn timer_mode(v: usize) -> u32 {
    VCPUS[v].lvt[L_TIMER].load(Ordering::Relaxed) & (3 << 17)
}

/// 定时器开着、到期时会送中断（不屏蔽）：guest 在 HLT 里等它时 L1 睡到那个时候
pub fn timer_armed(v: usize) -> bool {
    let c = &VCPUS[v];
    c.deadline.load(Ordering::SeqCst) != 0
        && c.lvt[L_TIMER].load(Ordering::Relaxed) & LVT_MASKED == 0
}

/// 离定时器到期还有多少个 TSC 周期（没开是 None，已经到了是 0）
pub fn timer_left_tsc(v: usize) -> Option<u64> {
    let d = VCPUS[v].deadline.load(Ordering::SeqCst);
    if d == 0 {
        return None;
    }
    Some(d.saturating_sub(crate::clock::rdtsc()))
}

/// 离定时器到期还有几毫秒（向上取整；HLT 里等的线程用）
pub fn timer_left_ms(v: usize) -> Option<u64> {
    let t = timer_left_tsc(v)?;
    let tpm = crate::clock::tsc_per_ms().max(1);
    Some(t.div_ceil(tpm))
}

/// 看一眼定时器（运行这个 vCPU 的线程在每次进入 guest 前、在 HLT 里等的时候调）：到期了就记进 IRR
/// （不屏蔽时），周期模式排下一次，单次和 TSC-deadline 模式停下。返回这次到期了没有
pub fn poll_timer(v: usize) -> bool {
    let c = &VCPUS[v];
    let d = c.deadline.load(Ordering::SeqCst);
    if d == 0 {
        return false;
    }
    let now = crate::clock::rdtsc();
    if now < d {
        return false;
    }
    TIMER_FIRES.fetch_add(1, Ordering::Relaxed);
    let l = c.lvt[L_TIMER].load(Ordering::SeqCst);
    if l & LVT_MASKED == 0 && l as u8 >= 16 {
        TIMER_IRQS.fetch_add(1, Ordering::Relaxed);
        set_irr(v, l as u8);
    }
    let p = c.period.load(Ordering::Relaxed);
    if l & (3 << 17) == TIMER_PERIODIC && p != 0 {
        // 落后了好几个周期（L1 没来得及看）：只送一个，从现在起接着数
        let next = if d + p > now { d + p } else { now + p };
        c.deadline.store(next, Ordering::SeqCst);
    } else {
        c.deadline.store(0, Ordering::SeqCst);
        c.tsc_deadline.store(0, Ordering::Relaxed);
    }
    true
}

/// guest 写初值：单次 / 周期模式从现在开始数，写 0 停下；TSC-deadline 模式下忽略
fn write_timer_init(v: usize, val: u32) {
    let c = &VCPUS[v];
    let mode = timer_mode(v);
    if mode == TIMER_DEADLINE || mode == 3 << 17 {
        return;
    }
    c.timer_init.store(val, Ordering::Relaxed);
    if val == 0 {
        c.deadline.store(0, Ordering::SeqCst);
        c.period.store(0, Ordering::Relaxed);
        return;
    }
    let t = ticks_to_tsc(val as u64, divisor(c.timer_div.load(Ordering::Relaxed)));
    c.period.store(
        if mode == TIMER_PERIODIC { t } else { 0 },
        Ordering::Relaxed,
    );
    c.deadline
        .store(crate::clock::rdtsc().saturating_add(t), Ordering::SeqCst);
}

/// guest 写分频寄存器：定时器在数的时候（单次 / 周期模式）剩下的计数从现在起按新的分频数（和真的 APIC 一样，
/// 当前值不跳），周期模式以后每个周期按新的分频算
fn write_timer_div(v: usize, div: u32) {
    let c = &VCPUS[v];
    let mode = timer_mode(v);
    let counting =
        c.deadline.load(Ordering::SeqCst) != 0 && mode != TIMER_DEADLINE && mode != 3 << 17;
    let left = if counting { timer_current(v) } else { 0 };
    c.timer_div.store(div, Ordering::Relaxed);
    if counting {
        let d = divisor(div);
        if mode == TIMER_PERIODIC {
            c.period.store(
                ticks_to_tsc(c.timer_init.load(Ordering::Relaxed) as u64, d),
                Ordering::Relaxed,
            );
        }
        c.deadline.store(
            crate::clock::rdtsc().saturating_add(ticks_to_tsc(left.max(1), d)),
            Ordering::SeqCst,
        );
    }
}

/// 当前值：单次 / 周期模式下离到期还剩的计数，没开或者 TSC-deadline 模式下是 0
fn timer_current(v: usize) -> u64 {
    let c = &VCPUS[v];
    if timer_mode(v) == TIMER_DEADLINE {
        return 0;
    }
    match timer_left_tsc(v) {
        Some(t) => tsc_to_ticks(t, divisor(c.timer_div.load(Ordering::Relaxed)))
            .min(c.timer_init.load(Ordering::Relaxed) as u64),
        None => 0,
    }
}

/// 写 LVT 的一项：只留能写的位；APIC 被软件关掉（SVR bit 8 是 0）时屏蔽位总是 1。
/// 定时器换了模式就停下（和真的 APIC 一样：在 TSC-deadline 和别的模式之间切换会解除定时器）
fn write_lvt(v: usize, i: usize, val: u32) {
    let c = &VCPUS[v];
    let mask = match i {
        L_TIMER => 0x0007_00FF,
        L_ERROR => 0x0001_00FF,
        L_LINT0 | L_LINT1 => 0x0001_A7FF,
        _ => 0x0001_07FF,
    };
    let mut x = val & mask;
    if c.svr.load(Ordering::Relaxed) & 0x100 == 0 {
        x |= LVT_MASKED;
    }
    let old = c.lvt[i].swap(x, Ordering::SeqCst);
    if i == L_TIMER && old & (3 << 17) != x & (3 << 17) {
        c.deadline.store(0, Ordering::SeqCst);
        c.period.store(0, Ordering::Relaxed);
        c.tsc_deadline.store(0, Ordering::Relaxed);
        c.timer_init.store(0, Ordering::Relaxed);
    }
}

/// guest 的 TSC-deadline MSR（不是 x2APIC 区间里的，sandbox.rs 也交给这里）
pub fn tsc_deadline_msr(v: usize, write: bool, val: u64) -> u64 {
    let c = &VCPUS[v];
    if timer_mode(v) != TIMER_DEADLINE {
        return 0;
    }
    if !write {
        return c.tsc_deadline.load(Ordering::Relaxed);
    }
    c.tsc_deadline.store(val, Ordering::Relaxed);
    c.period.store(0, Ordering::Relaxed);
    c.deadline.store(val, Ordering::SeqCst);
    0
}

/// 中断送进去了：IRR → ISR
pub fn accept(v: usize, vec: u8) {
    let c = &VCPUS[v];
    let (i, b) = (vec as usize / 64, 1u64 << (vec % 64));
    c.irr[i].fetch_and(!b, Ordering::SeqCst);
    c.isr[i].fetch_or(b, Ordering::SeqCst);
    INJECTED.fetch_add(1, Ordering::Relaxed);
}

fn eoi(v: usize) {
    let c = &VCPUS[v];
    if let Some(x) = highest(&c.isr) {
        c.isr[x as usize / 64].fetch_and(!(1u64 << (x % 64)), Ordering::SeqCst);
    }
}

/// 给 vCPU `v` 送一个中断：记进 IRR，叫醒在 HLT 里睡着的运行线程；它正在 guest 里的话踢它一下
/// （给那个物理 CPU 发调度 IPI：外部中断退出，下次进入时注入）
pub fn deliver(v: usize, vec: u8) {
    let c = &VCPUS[v];
    c.irr[vec as usize / 64].fetch_or(1u64 << (vec % 64), Ordering::SeqCst);
    c.ev.notify();
    kick(v);
}

/// 让正在 guest 里跑的 vCPU 退出一次（它在别的 CPU 上时）
pub fn kick(v: usize) {
    let c = &VCPUS[v];
    if c.in_guest.load(Ordering::SeqCst) {
        let cpu = c.cpu.load(Ordering::SeqCst);
        if cpu < crate::sched::ncpus() && cpu != crate::sched::this_cpu() {
            crate::apic::send_ipi(crate::sched::cpu(cpu).apic_id, crate::apic::VEC_RESCHED);
        }
    }
}

/// 进入 guest 前（关着中断）：记下在哪个 CPU 上、置上 in_guest。返回这次换没换 CPU
pub fn enter(v: usize) -> bool {
    let c = &VCPUS[v];
    let me = crate::sched::this_cpu();
    let old = c.cpu.swap(me, Ordering::SeqCst);
    c.in_guest.store(true, Ordering::SeqCst);
    let moved = old != me && old != usize::MAX;
    if moved {
        c.migrations.fetch_add(1, Ordering::Relaxed);
    }
    moved
}

/// 退出 guest 后（还关着中断）
pub fn exit(v: usize) {
    let c = &VCPUS[v];
    c.exits.fetch_add(1, Ordering::SeqCst);
    c.in_guest.store(false, Ordering::SeqCst);
}

/// TLB 击落：同一个 guest 的其余 vCPU（`others`）如果正在 guest 里，踢它们一下并等它们退出一次
/// （退出后下次进入前会刷掉第二层页表的 TLB）。调用方关着中断。
pub fn shootdown(others: impl Iterator<Item = usize>) -> bool {
    let mut ok = true;
    for v in others {
        let c = &VCPUS[v];
        if !c.in_guest.load(Ordering::SeqCst) {
            continue;
        }
        let seen = c.exits.load(Ordering::SeqCst);
        kick(v);
        SHOOTDOWNS.fetch_add(1, Ordering::Relaxed);
        let t0 = crate::clock::millis();
        while c.in_guest.load(Ordering::SeqCst) && c.exits.load(Ordering::SeqCst) == seen {
            if crate::clock::millis() > t0 + 1000 {
                ok = false;
                break;
            }
            core::hint::spin_loop();
        }
    }
    ok
}

/// ICR 写操作的结果（要 L1 再做的事）
pub enum Icr {
    /// 送完了（固定投递的 IPI）或者忽略
    Done,
    /// INIT 之后的 SIPI：启动这个 vCPU（下标、向量）
    Start(usize, u8),
}

/// 本地 APIC 现在的模式：x2APIC（MSR）、xAPIC（MMIO），还是关着
pub fn x2_mode(v: usize) -> bool {
    let b = VCPUS[v].apic_base.load(Ordering::SeqCst);
    b & APIC_EN != 0 && b & APIC_EXTD != 0
}

fn xapic_mode(v: usize) -> bool {
    let b = VCPUS[v].apic_base.load(Ordering::SeqCst);
    b & APIC_EN != 0 && b & APIC_EXTD == 0
}

/// guest 物理地址 `gpa` 落在 vCPU `v` 的 xAPIC 的 MMIO 页里（xAPIC 模式时）
pub fn xapic_page(v: usize, gpa: u64) -> bool {
    xapic_mode(v) && gpa & !0xFFF == VCPUS[v].apic_base.load(Ordering::SeqCst) & !0xFFF
}

/// MMIO 模拟的访问数（测试用）
pub static MMIO_ACCESSES: AtomicU64 = AtomicU64::new(0);

/// guest 写 `IA32_APIC_BASE`：按 SDM 的模式转换（xAPIC ↔ x2APIC 只能 xAPIC → x2APIC；从 x2APIC 回 xAPIC 要先关掉；
/// 关着时不能直接开 x2APIC）。关掉本地 APIC 时它的状态复位（ID 不变）。不合法的转换返回 Err（任务失败，
/// 真的 CPU 上是 #GP）
fn write_apic_base(v: usize, val: u64) -> Result<(), ()> {
    let c = &VCPUS[v];
    let old = c.apic_base.load(Ordering::SeqCst);
    let (oe, ox) = (old & APIC_EN != 0, old & APIC_EXTD != 0);
    let (ne, nx) = (val & APIC_EN != 0, val & APIC_EXTD != 0);
    let ok = match ((oe, ox), (ne, nx)) {
        (_, (false, true)) => false,
        ((true, true), (true, false)) => false,
        ((false, false), (true, true)) => false,
        _ => true,
    };
    if !ok || val & 0xFFFF_FFF0_0000_02FF & !APIC_BSP != 0 {
        return Err(());
    }
    c.apic_base.store(
        val & (0x000F_FFFF_FFFF_F000 | APIC_EN | APIC_EXTD),
        Ordering::SeqCst,
    );
    if oe && !ne {
        // 关掉：寄存器回到复位后的样子（LVT 屏蔽、SVR 0xFF、定时器停、IRR / ISR 清空）
        for i in 0..4 {
            c.irr[i].store(0, Ordering::SeqCst);
            c.isr[i].store(0, Ordering::SeqCst);
        }
        c.tpr.store(0, Ordering::Relaxed);
        c.svr.store(0xFF, Ordering::Relaxed);
        for l in &c.lvt {
            l.store(LVT_MASKED, Ordering::Relaxed);
        }
        c.timer_init.store(0, Ordering::Relaxed);
        c.deadline.store(0, Ordering::SeqCst);
        c.period.store(0, Ordering::Relaxed);
        c.tsc_deadline.store(0, Ordering::Relaxed);
        c.esr_pending.store(0, Ordering::Relaxed);
        c.esr.store(0, Ordering::Relaxed);
        c.xldr.store(0, Ordering::Relaxed);
        c.dfr.store(0xFFFF_FFFF, Ordering::Relaxed);
        c.icr_hi.store(0, Ordering::Relaxed);
        c.icr_lo.store(0, Ordering::Relaxed);
    }
    Ok(())
}

/// 模拟本地 APIC 的 MSR：`v` 是这个 vCPU，`base` 是它所在的 guest 的第一个 vCPU，`n` 是这个 guest 的 vCPU 数。
/// x2APIC 的寄存器只在 x2APIC 模式下能访问（xAPIC 模式下和关着时访问返回 Err，真的 CPU 上是 #GP）；
/// 不是 APIC 的 MSR 返回 Err（guest 访问别的 MSR 照旧让任务失败）。读返回 Ok(值)，写返回 Ok(0)。
pub fn msr(
    v: usize,
    base: usize,
    n: usize,
    write: bool,
    msr: u32,
    val: u64,
    icr: &mut Icr,
) -> Result<u64, ()> {
    let id = (v - base) as u64;
    match (msr, write) {
        // 基址：0xFEE00000，复位后开着（bit 11）、x2APIC 模式（bit 10），vCPU 0 是 BSP（bit 8）
        (MSR_APIC_BASE, false) => {
            Ok(VCPUS[v].apic_base.load(Ordering::SeqCst) | if id == 0 { APIC_BSP } else { 0 })
        }
        (MSR_APIC_BASE, true) => write_apic_base(v, val).map(|()| 0),
        (m, _) if (0x800..0x900).contains(&m) && !x2_mode(v) => Err(()),
        (MSR_TSC_DEADLINE, _) if VCPUS[v].apic_base.load(Ordering::SeqCst) & APIC_EN == 0 => {
            Err(())
        }
        _ => regs(v, base, n, write, msr, val, icr, false),
    }
}

/// xAPIC 的 MMIO：vCPU `v` 访问它的 APIC 页里偏移 `off` 的 32 位寄存器（读返回值）。寄存器和 x2APIC 的一样
/// （MSR 编号 = 0x800 + 偏移 / 16），不一样的是 ID（bit 24..31）、可写的 LDR、DFR 和分两半的 ICR（写低半部分时发送）；
/// SELF IPI 寄存器只有 x2APIC 有（这里读 0、写忽略）
pub fn mmio(
    v: usize,
    base: usize,
    n: usize,
    write: bool,
    off: u64,
    val: u32,
    icr: &mut Icr,
) -> u32 {
    let c = &VCPUS[v];
    MMIO_ACCESSES.fetch_add(1, Ordering::Relaxed);
    let reg = (off & 0xFF0) as u32;
    let id = (v - base) as u32;
    match (reg, write) {
        (0x020, false) => id << 24,
        (0x0D0, false) => c.xldr.load(Ordering::SeqCst),
        (0x0D0, true) => {
            c.xldr.store(val & 0xFF00_0000, Ordering::SeqCst);
            0
        }
        (0x0E0, false) => c.dfr.load(Ordering::SeqCst),
        (0x0E0, true) => {
            c.dfr.store(val | 0x0FFF_FFFF, Ordering::SeqCst);
            0
        }
        // ICR：读的时候投递状态（bit 12）总是 0（送出去是同步的）
        (0x300, false) => c.icr_lo.load(Ordering::SeqCst) & !(1 << 12),
        (0x300, true) => {
            c.icr_lo.store(val, Ordering::SeqCst);
            let full = (c.icr_hi.load(Ordering::SeqCst) as u64) << 32 | val as u64;
            let _ = regs(v, base, n, true, X2_ICR, full, icr, true);
            0
        }
        (0x310, false) => c.icr_hi.load(Ordering::SeqCst),
        (0x310, true) => {
            c.icr_hi.store(val & 0xFF00_0000, Ordering::SeqCst);
            0
        }
        (0x020, true) | (0x3F0, _) => 0,
        (r, w) => regs(v, base, n, w, 0x800 + (r >> 4), val as u64, icr, true).unwrap_or(0) as u32,
    }
}

/// 两种接口共用的寄存器模拟（按 x2APIC 的 MSR 编号）；`xapic` 是经 MMIO 来的（ICR 的目标按 xAPIC 的格式）
#[allow(clippy::too_many_arguments)]
fn regs(
    v: usize,
    base: usize,
    n: usize,
    write: bool,
    msr: u32,
    val: u64,
    icr: &mut Icr,
    xapic: bool,
) -> Result<u64, ()> {
    let c = &VCPUS[v];
    let id = (v - base) as u64;
    match (msr, write) {
        (X2_ID, false) => Ok(id),
        (X2_VERSION, false) => Ok(0x0005_0014),
        (X2_TPR, false) => Ok(c.tpr.load(Ordering::Relaxed) as u64),
        (X2_TPR, true) => {
            c.tpr.store(val as u32 & 0xFF, Ordering::Relaxed);
            Ok(0)
        }
        (X2_PPR, false) => Ok(ppr(v) as u64),
        (X2_EOI, true) => {
            eoi(v);
            Ok(0)
        }
        // 逻辑目标：簇 0，每个 vCPU 一位
        (X2_LDR, false) => Ok(1 << id),
        (X2_SVR, false) => Ok(c.svr.load(Ordering::Relaxed) as u64),
        (X2_SVR, true) => {
            c.svr.store(val as u32 & 0x1FFF, Ordering::Relaxed);
            // 软件关掉 APIC：LVT 全部屏蔽
            if val & 0x100 == 0 {
                for l in &c.lvt {
                    l.fetch_or(LVT_MASKED, Ordering::SeqCst);
                }
            }
            Ok(0)
        }
        (m, false) if (X2_ISR0..X2_ISR0 + 8).contains(&m) => {
            let i = (m - X2_ISR0) as usize;
            Ok(c.isr[i / 2].load(Ordering::SeqCst) >> (32 * (i % 2)) & 0xFFFF_FFFF)
        }
        (m, false) if (X2_IRR0..X2_IRR0 + 8).contains(&m) => {
            let i = (m - X2_IRR0) as usize;
            Ok(c.irr[i / 2].load(Ordering::SeqCst) >> (32 * (i % 2)) & 0xFFFF_FFFF)
        }
        (m, false) if (X2_TMR0..X2_TMR0 + 8).contains(&m) => Ok(0),
        // 写 ESR：把攒着的错误搬进来（先写后读，和真的 APIC 一样）
        (X2_ESR, true) => {
            c.esr
                .store(c.esr_pending.swap(0, Ordering::SeqCst), Ordering::SeqCst);
            Ok(0)
        }
        (X2_ESR, false) => Ok(c.esr.load(Ordering::SeqCst) as u64),
        (X2_SELF_IPI, true) => {
            if (val as u8) < 16 {
                // 送了非法的向量（0..15）：发送和接收两边的错误都记在自己身上
                apic_error(v, 1 << 5 | 1 << 6);
            } else {
                deliver(v, val as u8);
            }
            Ok(0)
        }
        (X2_LVT_TIMER, true) => {
            write_lvt(v, L_TIMER, val as u32);
            Ok(0)
        }
        (X2_LVT_THERMAL, true) => {
            write_lvt(v, L_THERMAL, val as u32);
            Ok(0)
        }
        (X2_LVT_PMC, true) => {
            write_lvt(v, L_PMC, val as u32);
            Ok(0)
        }
        (X2_LVT_LINT0, true) => {
            write_lvt(v, L_LINT0, val as u32);
            Ok(0)
        }
        (X2_LVT_LINT1, true) => {
            write_lvt(v, L_LINT1, val as u32);
            Ok(0)
        }
        (X2_LVT_ERROR, true) => {
            write_lvt(v, L_ERROR, val as u32);
            Ok(0)
        }
        (X2_LVT_CMCI, true) => {
            write_lvt(v, L_CMCI, val as u32);
            Ok(0)
        }
        (X2_LVT_TIMER, false) => Ok(c.lvt[L_TIMER].load(Ordering::SeqCst) as u64),
        (X2_LVT_THERMAL, false) => Ok(c.lvt[L_THERMAL].load(Ordering::SeqCst) as u64),
        (X2_LVT_PMC, false) => Ok(c.lvt[L_PMC].load(Ordering::SeqCst) as u64),
        (X2_LVT_LINT0, false) => Ok(c.lvt[L_LINT0].load(Ordering::SeqCst) as u64),
        (X2_LVT_LINT1, false) => Ok(c.lvt[L_LINT1].load(Ordering::SeqCst) as u64),
        (X2_LVT_ERROR, false) => Ok(c.lvt[L_ERROR].load(Ordering::SeqCst) as u64),
        (X2_LVT_CMCI, false) => Ok(c.lvt[L_CMCI].load(Ordering::SeqCst) as u64),
        (X2_TIMER_INIT, true) => {
            write_timer_init(v, val as u32);
            Ok(0)
        }
        (X2_TIMER_INIT, false) => Ok(c.timer_init.load(Ordering::Relaxed) as u64),
        (X2_TIMER_CUR, false) => Ok(timer_current(v)),
        (X2_TIMER_DIV, true) => {
            write_timer_div(v, val as u32 & 0xB);
            Ok(0)
        }
        (X2_TIMER_DIV, false) => Ok(c.timer_div.load(Ordering::Relaxed) as u64),
        (MSR_TSC_DEADLINE, w) => Ok(tsc_deadline_msr(v, w, val)),
        (X2_ICR, false) => Ok(0),
        (X2_ICR, true) => {
            *icr = write_icr(v, base, n, val, xapic);
            Ok(0)
        }
        // 其余的本地 APIC 寄存器（温度传感器之类的只读寄存器、保留的）：读 0、写忽略
        (m, _) if (0x800..0x900).contains(&m) => Ok(0),
        _ => Err(()),
    }
}

/// xAPIC 的逻辑目标：目标 vCPU 的 DFR 是平坦模式时 8 位的目标和它的 LDR（bit 24..31）有共同的位就算，
/// 簇模式时高 4 位是簇号、低 4 位和 LDR 里的位比（它在 x2APIC 模式时按 x2APIC 的 LDR：簇 0 里每个 vCPU 一位）
fn xapic_logical(t: usize, k: usize, dest: u8) -> bool {
    let c = &VCPUS[t];
    let ldr = if x2_mode(t) {
        1u32 << (24 + k.min(7))
    } else {
        c.xldr.load(Ordering::SeqCst)
    };
    let id = (ldr >> 24) as u8;
    if c.dfr.load(Ordering::SeqCst) >> 28 == 0xF {
        dest & id != 0
    } else {
        dest >> 4 == id >> 4 && dest & id & 0xF != 0
    }
}

/// 处理器优先级（PPR，SDM 11.8.3.1）：TPR 的优先级类不低于正在处理的最高中断的类时是 TPR，否则是那个类
fn ppr(v: usize) -> u32 {
    let c = &VCPUS[v];
    let tpr = c.tpr.load(Ordering::Relaxed) & 0xFF;
    let isrv = highest(&c.isr).map(|x| x as u32).unwrap_or(0);
    if tpr & 0xF0 >= isrv & 0xF0 {
        tpr
    } else {
        isrv & 0xF0
    }
}

fn write_icr(v: usize, base: usize, n: usize, val: u64, xapic: bool) -> Icr {
    let vec = val as u8;
    let mode = (val >> 8) & 7;
    let logical = val & (1 << 11) != 0;
    let shorthand = (val >> 18) & 3;
    let dest = (val >> 32) as u32;
    // xAPIC：目标在 ICR 高半部分的 bit 24..31（8 位）
    let dest8 = (dest >> 24) as u8;
    let me = v - base;
    let targets = (0..n).filter(|&k| match shorthand {
        1 => k == me,
        2 => true,
        3 => k != me,
        _ if logical && xapic => xapic_logical(base + k, k, dest8),
        // 逻辑目标：x2APIC 的簇模式，高 16 位是簇号（guest 最多 4 个 vCPU，都在簇 0），低 16 位是簇里的位图
        _ if logical => dest >> 16 == 0 && dest & (1 << k) != 0,
        _ if xapic => dest8 == 0xFF || dest8 as usize == k,
        _ => dest == 0xFFFF_FFFF || dest as usize == k,
    });
    let mut out = Icr::Done;
    // 固定和最低优先级投递的向量不能是 0..15：发送的一方记 ESR 的“发送了非法向量”，不送
    if (mode == 0 || mode == 1) && vec < 16 {
        apic_error(v, 1 << 5);
        return out;
    }
    let targets: alloc::vec::Vec<usize> = targets.collect();
    // 最低优先级投递：目标里处理器优先级（PPR）最低的那个（一样低时编号小的）
    let lowest = targets.iter().copied().min_by_key(|&k| (ppr(base + k), k));
    for k in targets {
        let t = base + k;
        match mode {
            // 固定投递
            0 => {
                IPIS.fetch_add(1, Ordering::Relaxed);
                deliver(t, vec);
            }
            1 if Some(k) == lowest => {
                IPIS.fetch_add(1, Ordering::Relaxed);
                deliver(t, vec);
            }
            // NMI（向量不看）
            4 => nmi(t),
            // INIT（assert）：还没上线的 vCPU 进入等 SIPI 的状态
            5 if val & (1 << 14) != 0 => {
                let _ = VCPUS[t].state.compare_exchange(
                    ST_OFF,
                    ST_WAIT_SIPI,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                );
            }
            // SIPI：等着的 vCPU 从向量页启动（第二个 SIPI 照 Intel 的约定忽略）
            6 if VCPUS[t]
                .state
                .compare_exchange(
                    ST_WAIT_SIPI,
                    ST_STARTING,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                )
                .is_ok() =>
            {
                SIPIS.fetch_add(1, Ordering::Relaxed);
                VCPUS[t].sipi.store(0x100 | vec as u32, Ordering::SeqCst);
                out = Icr::Start(t, vec);
            }
            _ => {}
        }
    }
    out
}

// ------------------------------------------------------------------ xAPIC 的 MMIO：解码访问 APIC 页的指令

/// 一条访问内存的 mov（APIC 寄存器是 32 位的）：写还是读、寄存器操作数（x86 的编号 0..15）、
/// 立即数（`mov [mem], imm32`）、指令长度
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mov {
    pub write: bool,
    pub reg: Option<u8>,
    pub imm: Option<u32>,
    pub len: u64,
}

/// 解码编译器访问 MMIO 用的几种 mov：`8B /r`（读到 r32）、`89 /r`（写 r32）、`C7 /0 imm32`、`A1` / `A3`（moffs，EAX）。
/// 认段前缀和地址宽度前缀（0x67）、REX（W 不行：APIC 寄存器没有 64 位的访问），不认 0x66（16 位）和 LOCK。
/// `long` 是 64 位代码段。不认得的返回 None（任务失败）
pub fn decode_mov(b: &[u8], long: bool) -> Option<Mov> {
    let mut i = 0usize;
    let mut addr32 = !long;
    loop {
        match *b.get(i)? {
            0x26 | 0x2E | 0x36 | 0x3E | 0x64 | 0x65 => i += 1,
            0x67 => {
                addr32 = true;
                i += 1;
            }
            _ => break,
        }
    }
    let mut rex = 0u8;
    if long && (0x40..=0x4F).contains(b.get(i)?) {
        rex = b[i];
        i += 1;
    }
    if rex & 8 != 0 {
        return None;
    }
    let op = *b.get(i)?;
    i += 1;
    match op {
        0xA1 | 0xA3 => {
            let moffs = if long && !addr32 { 8 } else { 4 };
            b.get(i + moffs - 1)?;
            return Some(Mov {
                write: op == 0xA3,
                reg: Some(0),
                imm: None,
                len: (i + moffs) as u64,
            });
        }
        0x89 | 0x8B | 0xC7 => {}
        _ => return None,
    }
    let modrm = *b.get(i)?;
    i += 1;
    let md = modrm >> 6;
    let reg = ((modrm >> 3) & 7) | if rex & 4 != 0 { 8 } else { 0 };
    let rm = modrm & 7;
    if md == 3 || (op == 0xC7 && (modrm >> 3) & 7 != 0) {
        return None;
    }
    if rm == 4 {
        let sib = *b.get(i)?;
        i += 1;
        if sib & 7 == 5 && md == 0 {
            i += 4;
        }
    } else if rm == 5 && md == 0 {
        // RIP 相对（64 位）或者 disp32（32 位）
        i += 4;
    }
    i += match md {
        1 => 1,
        2 => 4,
        _ => 0,
    };
    let imm = if op == 0xC7 {
        let x = b.get(i..i + 4)?;
        i += 4;
        Some(u32::from_le_bytes([x[0], x[1], x[2], x[3]]))
    } else {
        None
    };
    b.get(i - 1)?;
    Some(Mov {
        write: op != 0x8B,
        reg: if op == 0xC7 { None } else { Some(reg) },
        imm,
        len: i as u64,
    })
}
