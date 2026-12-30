//! L2 guest 的虚拟 CPU（vCPU）：一个 guest 可以有几个 vCPU（`l2vcpus=N`），每个 vCPU 由 L1 的一个调度器线程
//! 运行（任务线程，或者 AP 上线时起的 bring-up 线程），VMCB / VMCS 和通用寄存器按 vCPU 分开（svm.rs / vmx.rs）。
//!
//! 这里是两个后端共用的部分：每个 vCPU 一个**模拟的本地 APIC**（x2APIC 的 MSR 接口，trap-and-emulate：
//! guest 的 RDMSR / WRMSR 全都退出到 L1，L1 在这里模拟 ID、版本、TPR、EOI、SVR、ISR / IRR 和 ICR），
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
const X2_TPR: u32 = 0x808;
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

pub struct Vcpu {
    irr: [AtomicU64; 4],
    isr: [AtomicU64; 4],
    pub state: AtomicU8,
    /// 有线程在运行它（同一时刻只能一个）
    pub runner: AtomicBool,
    /// 被一个任务占着（join 句柄拿走了它）
    pub reserved: AtomicBool,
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
}

impl Vcpu {
    const fn new() -> Vcpu {
        Vcpu {
            irr: [const { AtomicU64::new(0) }; 4],
            isr: [const { AtomicU64::new(0) }; 4],
            state: AtomicU8::new(ST_OFF),
            runner: AtomicBool::new(false),
            reserved: AtomicBool::new(false),
            in_guest: AtomicBool::new(false),
            cpu: AtomicUsize::new(usize::MAX),
            exits: AtomicU64::new(0),
            ev: Event::new(),
            tpr: AtomicU32::new(0),
            svr: AtomicU32::new(0xFF),
            sipi: AtomicU32::new(0),
            migrations: AtomicU64::new(0),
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
    c.reserved.store(false, Ordering::SeqCst);
    c.cpu.store(usize::MAX, Ordering::Relaxed);
    c.state.store(state, Ordering::SeqCst);
}

/// 送进 guest 的中断数、跨 vCPU 的 IPI 数、SIPI 数、HLT 里睡下的次数、TLB 击落次数（测试和日志用）
pub static INJECTED: AtomicU64 = AtomicU64::new(0);
pub static IPIS: AtomicU64 = AtomicU64::new(0);
pub static SIPIS: AtomicU64 = AtomicU64::new(0);
pub static HLT_SLEEPS: AtomicU64 = AtomicU64::new(0);
pub static SHOOTDOWNS: AtomicU64 = AtomicU64::new(0);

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

/// IRR 里有没有中断（不管优先级：HLT 时有就不睡）
pub fn has_irr(v: usize) -> bool {
    VCPUS[v].irr.iter().any(|w| w.load(Ordering::SeqCst) != 0)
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

/// 模拟 x2APIC 的 MSR：`v` 是这个 vCPU，`base` 是它所在的 guest 的第一个 vCPU，`n` 是这个 guest 的 vCPU 数。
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
    let c = &VCPUS[v];
    let id = (v - base) as u64;
    match (msr, write) {
        // 基址：0xFEE00000，开着（bit 11）、x2APIC 模式（bit 10），vCPU 0 是 BSP（bit 8）
        (MSR_APIC_BASE, false) => {
            Ok(0xFEE0_0000 | 1 << 11 | 1 << 10 | if id == 0 { 1 << 8 } else { 0 })
        }
        (MSR_APIC_BASE, true) => Ok(0),
        (X2_ID, false) => Ok(id),
        (X2_VERSION, false) => Ok(0x0005_0014),
        (X2_TPR, false) => Ok(c.tpr.load(Ordering::Relaxed) as u64),
        (X2_TPR, true) => {
            c.tpr.store(val as u32 & 0xFF, Ordering::Relaxed);
            Ok(0)
        }
        (X2_PPR, false) => Ok(highest(&c.isr).map(|x| x as u64 & 0xF0).unwrap_or(0)),
        (X2_EOI, true) => {
            eoi(v);
            Ok(0)
        }
        // 逻辑目标：簇 0，每个 vCPU 一位
        (X2_LDR, false) => Ok(1 << id),
        (X2_SVR, false) => Ok(c.svr.load(Ordering::Relaxed) as u64),
        (X2_SVR, true) => {
            c.svr.store(val as u32 & 0x1FFF, Ordering::Relaxed);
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
        (X2_ESR, _) => Ok(0),
        (X2_SELF_IPI, true) => {
            deliver(v, val as u8);
            Ok(0)
        }
        (X2_ICR, false) => Ok(0),
        (X2_ICR, true) => {
            *icr = write_icr(v, base, n, val);
            Ok(0)
        }
        // 其余的本地 APIC 寄存器（LVT、定时器……）：guest 用不到，读 0、写忽略
        (m, _) if (0x800..0x900).contains(&m) => Ok(0),
        _ => Err(()),
    }
}

fn write_icr(v: usize, base: usize, n: usize, val: u64) -> Icr {
    let vec = val as u8;
    let mode = (val >> 8) & 7;
    let logical = val & (1 << 11) != 0;
    let shorthand = (val >> 18) & 3;
    let dest = (val >> 32) as u32;
    let me = v - base;
    let targets = (0..n).filter(|&k| match shorthand {
        1 => k == me,
        2 => true,
        3 => k != me,
        _ if logical => dest & (1 << k) != 0,
        _ => dest == 0xFFFF_FFFF || dest as usize == k,
    });
    let mut out = Icr::Done;
    for k in targets {
        let t = base + k;
        match mode {
            // 固定投递
            0 => {
                IPIS.fetch_add(1, Ordering::Relaxed);
                deliver(t, vec);
            }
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
