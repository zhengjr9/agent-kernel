//! 本地 APIC（xAPIC 用 MMIO，x2APIC 用 MSR）、IOAPIC、屏蔽老的 8259 PIC、APIC 定时器。
//!
//! 中断向量分配（`idt.rs` 按这张表分发）：
//!
//! | 向量        | 用途                                         |
//! |-------------|----------------------------------------------|
//! | 0x00–0x1F   | CPU 异常                                     |
//! | 0x20        | APIC 定时器（每个 CPU 自己的，驱动抢占和睡眠）|
//! | 0x21        | 调度 IPI（唤醒别的 CPU 上空闲的调度器）      |
//! | 0x30–0x3F   | ISA IRQ 0–15 经 IOAPIC（串口 COM1=4、COM2=3）|
//! | 0x40–0x47   | IOAPIC GSI 16–23（PCI INTx）                 |
//! | 0x50–0x6F   | MSI / MSI-X（virtio 设备）                   |
//! | 0xE0–0xEF   | 重映射后被屏蔽的 8259（只会来伪中断）        |
//! | 0xFF        | APIC 伪中断（不发 EOI）                      |
use crate::io::{inb, outb, rdmsr, wrmsr};
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};

pub const VEC_TIMER: u8 = 0x20;
pub const VEC_RESCHED: u8 = 0x21;
pub const VEC_ISA: u8 = 0x30;
pub const VEC_MSI: u8 = 0x50;
pub const VEC_MSI_END: u8 = 0x70;
pub const VEC_PIC: u8 = 0xE0;
pub const VEC_SPURIOUS: u8 = 0xFF;

const IA32_APIC_BASE: u32 = 0x1b;
const X2APIC_MSR: u32 = 0x800;

/// 0：没开 APIC（轮询模式），1：xAPIC，2：x2APIC
static MODE: AtomicU8 = AtomicU8::new(0);
static BASE: AtomicU64 = AtomicU64::new(0xfee0_0000);
/// APIC 定时器每毫秒走多少（分频 16 之后）
static TIMER_PER_MS: AtomicU64 = AtomicU64::new(0);
static IOAPIC: AtomicU64 = AtomicU64::new(0);
static IOAPIC_GSI_BASE: AtomicU64 = AtomicU64::new(0);
static IOAPIC_PINS: AtomicU64 = AtomicU64::new(0);
static NEXT_MSI: AtomicU8 = AtomicU8::new(VEC_MSI);
static ISA_OK: AtomicBool = AtomicBool::new(false);
static mut MADT: Option<crate::acpi::Madt> = None;

// 寄存器偏移（xAPIC 的 MMIO 偏移；x2APIC 的 MSR 是 0x800 + 偏移/16）
const ID: u32 = 0x20;
const TPR: u32 = 0x80;
const EOI: u32 = 0xb0;
const SVR: u32 = 0xf0;
const ESR: u32 = 0x280;
const ICR_LO: u32 = 0x300;
const ICR_HI: u32 = 0x310;
const LVT_TIMER: u32 = 0x320;
const LVT_LINT0: u32 = 0x350;
const LVT_LINT1: u32 = 0x360;
const LVT_ERROR: u32 = 0x370;
const TIMER_INIT: u32 = 0x380;
const TIMER_CUR: u32 = 0x390;
const TIMER_DIV: u32 = 0x3e0;

const MASKED: u32 = 1 << 16;
const PERIODIC: u32 = 1 << 17;

pub fn mode() -> &'static str {
    match MODE.load(Ordering::Relaxed) {
        1 => "xapic",
        2 => "x2apic",
        _ => "poll",
    }
}

pub fn enabled() -> bool {
    MODE.load(Ordering::Relaxed) != 0
}

fn read(reg: u32) -> u32 {
    unsafe {
        if MODE.load(Ordering::Relaxed) == 2 {
            rdmsr(X2APIC_MSR + reg / 16) as u32
        } else {
            core::ptr::read_volatile((BASE.load(Ordering::Relaxed) + reg as u64) as *const u32)
        }
    }
}

fn write(reg: u32, v: u32) {
    unsafe {
        if MODE.load(Ordering::Relaxed) == 2 {
            wrmsr(X2APIC_MSR + reg / 16, v as u64)
        } else {
            core::ptr::write_volatile((BASE.load(Ordering::Relaxed) + reg as u64) as *mut u32, v)
        }
    }
}

fn cpuid(leaf: u32) -> (u32, u32, u32, u32) {
    let r = core::arch::x86_64::__cpuid_count(leaf, 0);
    (r.eax, r.ebx, r.ecx, r.edx)
}

/// 把 8259 重映射到 0xE0–0xEF 再全部屏蔽（不重映射的话它的中断会落在异常向量上：
/// 固件留下的映射里 PIT 的 IRQ 0 是向量 8，也就是“双重错误”）。不开 APIC 的轮询模式也要做。
pub fn mask_pic() {
    unsafe {
        outb(0x20, 0x11);
        outb(0xa0, 0x11);
        outb(0x21, VEC_PIC);
        outb(0xa1, VEC_PIC + 8);
        outb(0x21, 4);
        outb(0xa1, 2);
        outb(0x21, 1);
        outb(0xa1, 1);
        outb(0x21, 0xff);
        outb(0xa1, 0xff);
        let _ = inb(0x21);
    }
}

/// 启动处理器：屏蔽 PIC，按 MADT 打开本地 APIC 和 IOAPIC。`want_x2` 为 false 时不用 x2APIC。
/// 没有 MADT 或 CPU 没有 APIC 时返回 false，内核留在轮询模式。
pub fn init_bsp(madt: Option<crate::acpi::Madt>, want_x2: bool) -> bool {
    let (_, _, ecx, edx) = cpuid(1);
    if edx & (1 << 9) == 0 {
        return false;
    }
    let Some(m) = madt else { return false };
    // 有 PCAT 兼容的双片 8259：重映射后全部屏蔽（启动时已经做过一次，这里再确认）
    if m.pcat {
        mask_pic();
    }
    let x2 = want_x2 && ecx & (1 << 21) != 0;
    if !x2 {
        let base = if m.lapic_addr != 0 {
            m.lapic_addr
        } else {
            0xfee0_0000
        };
        if !crate::paging::map_mmio(base, 4096) {
            return false;
        }
        BASE.store(base, Ordering::Relaxed);
    }
    MODE.store(if x2 { 2 } else { 1 }, Ordering::Relaxed);
    init_local();
    // IOAPIC：只用第一个（QEMU 和常见虚拟机只有一个，覆盖 GSI 0–23）
    if let Some(&(_, addr, gsi_base)) = m.ioapics.first() {
        if crate::paging::map_mmio(addr, 4096) {
            IOAPIC.store(addr, Ordering::Relaxed);
            IOAPIC_GSI_BASE.store(gsi_base as u64, Ordering::Relaxed);
            let pins = ((ioapic_read(1) >> 16) & 0xff) + 1;
            IOAPIC_PINS.store(pins as u64, Ordering::Relaxed);
            // 先全部屏蔽，用到哪个再打开哪个
            for i in 0..pins {
                ioapic_write(0x10 + 2 * i, MASKED);
                ioapic_write(0x11 + 2 * i, 0);
            }
            ISA_OK.store(true, Ordering::Relaxed);
        }
    }
    unsafe { *core::ptr::addr_of_mut!(MADT) = Some(m) };
    true
}

/// 每个 CPU 自己的本地 APIC（BSP 在 init_bsp 里、AP 上线时各调一次）。
pub fn init_local() {
    unsafe {
        // 先打开 xAPIC（EN），再切 x2APIC（EXTD）：从关着的状态直接写 EN|EXTD 是非法的转换
        let base = rdmsr(IA32_APIC_BASE) | 1 << 11;
        wrmsr(IA32_APIC_BASE, base);
        if MODE.load(Ordering::Relaxed) == 2 {
            wrmsr(IA32_APIC_BASE, base | 1 << 10);
        }
    }
    write(TPR, 0);
    write(LVT_LINT0, MASKED);
    write(LVT_LINT1, 0x400); // NMI
    write(LVT_ERROR, MASKED);
    write(LVT_TIMER, MASKED);
    write(SVR, 0x100 | VEC_SPURIOUS as u32);
    write(ESR, 0);
    write(ESR, 0);
    eoi();
}

pub fn eoi() {
    if enabled() {
        write(EOI, 0);
    }
}

/// 本 CPU 的 APIC ID。
pub fn id() -> u32 {
    match MODE.load(Ordering::Relaxed) {
        2 => read(ID),
        1 => read(ID) >> 24,
        _ => 0,
    }
}

/// MADT 列出的处理器（APIC ID）。
pub fn cpu_ids() -> alloc::vec::Vec<u32> {
    unsafe { (*core::ptr::addr_of!(MADT)).as_ref() }
        .map(|m| m.cpus.clone())
        .unwrap_or_default()
}

// ------------------------------------------------------------------ 定时器

/// 用已经按 PIT 校准过的 TSC 量 APIC 定时器的频率（分频 16）。
pub fn calibrate_timer() -> u64 {
    write(TIMER_DIV, 0x3);
    write(LVT_TIMER, MASKED);
    write(TIMER_INIT, u32::MAX);
    let tsc = crate::clock::tsc_per_ms().max(1);
    let start = crate::clock::rdtsc();
    while crate::clock::rdtsc().wrapping_sub(start) < tsc * 10 {
        core::hint::spin_loop();
    }
    let left = read(TIMER_CUR);
    write(TIMER_INIT, 0);
    let per_ms = ((u32::MAX - left) as u64 / 10).max(1);
    TIMER_PER_MS.store(per_ms, Ordering::Relaxed);
    per_ms
}

pub fn timer_per_ms() -> u64 {
    TIMER_PER_MS.load(Ordering::Relaxed)
}

/// 周期模式：每 `us` 微秒一次 [`VEC_TIMER`]。
pub fn timer_periodic(us: u64) {
    let n = (timer_per_ms() * us / 1000).clamp(1, u32::MAX as u64) as u32;
    PERIOD_US.store(us, Ordering::Relaxed);
    kick_reset();
    write(TIMER_DIV, 0x3);
    write(LVT_TIMER, VEC_TIMER as u32 | PERIODIC);
    write(TIMER_INIT, n);
}

/// 单次模式：`us` 微秒后来一次 [`VEC_TIMER`]。
pub fn timer_oneshot(us: u64) {
    let n = (timer_per_ms() * us / 1000).clamp(1, u32::MAX as u64) as u32;
    kick_reset();
    write(TIMER_DIV, 0x3);
    write(LVT_TIMER, VEC_TIMER as u32);
    write(TIMER_INIT, n);
}

// ------------------------------------------------------------------ 临时的单次中断（AMD 上按时把 L2 guest 踢出来）
//
// SVM 没有 VMX 那样的抢占定时器：guest 一直在跑时，L1 只在自己的时钟中断（10 ms）时退出、看 guest 的定时器。
// 进 guest 之前 guest 的定时器比这个 CPU 下一次时钟中断先到期时，[`kick_at`] 把周期模式的 APIC 定时器临时改成
// 那时的单次中断（同一个向量）：它让 guest 退出，L1 在进入前把 guest 的定时器中断注入。这次中断不当时钟中断算
// （[`kick_fired`]），定时器再改成到原来那次时钟中断时的单次，那次来了再回到周期模式，所以 L1 的时钟中断照旧按时来。

/// 每个 CPU：0 没有改，1 等踢 guest 的那次中断，2 等原来那次时钟中断（之后回到周期模式）
static KICK_PHASE: [AtomicU8; crate::sched::MAX_CPUS] =
    [const { AtomicU8::new(0) }; crate::sched::MAX_CPUS];
/// 原来那次时钟中断的 TSC、踢 guest 的那次的 TSC
static KICK_TICK_AT: [AtomicU64; crate::sched::MAX_CPUS] =
    [const { AtomicU64::new(0) }; crate::sched::MAX_CPUS];
static KICK_AT: [AtomicU64; crate::sched::MAX_CPUS] =
    [const { AtomicU64::new(0) }; crate::sched::MAX_CPUS];
/// 周期模式的周期（微秒），回到周期模式时用
static PERIOD_US: AtomicU64 = AtomicU64::new(0);
/// 离原来那次时钟中断不到这么多 TSC 周期时不再改（直接等它）：100 µs
fn kick_margin() -> u64 {
    crate::clock::tsc_per_ms().max(1) / 10
}

fn kick_reset() {
    let c = crate::sched::this_cpu();
    if c < crate::sched::MAX_CPUS {
        KICK_PHASE[c].store(0, Ordering::Relaxed);
    }
}

/// TSC 周期数 → APIC 定时器的计数（16 分频）
fn tsc_to_count(t: u64) -> u32 {
    let tpm = crate::clock::tsc_per_ms().max(1);
    ((t as u128 * timer_per_ms() as u128 / tpm as u128) as u64).clamp(1, u32::MAX as u64) as u32
}

/// 在 TSC 到 `deadline` 时让这个 CPU 来一次中断（调用方关着中断，马上进 guest）。只在定时器是周期模式、
/// `deadline` 比下一次时钟中断早的时候改；改了返回 true
pub fn kick_at(deadline: u64) -> bool {
    let c = crate::sched::this_cpu();
    if c >= crate::sched::MAX_CPUS || timer_per_ms() == 0 || PERIOD_US.load(Ordering::Relaxed) == 0
    {
        return false;
    }
    let now = crate::clock::rdtsc();
    if deadline <= now {
        return false;
    }
    let phase = KICK_PHASE[c].load(Ordering::Relaxed);
    let tick_at = if phase == 0 {
        let lvt = read(LVT_TIMER);
        if lvt & (MASKED | PERIODIC) != PERIODIC || lvt & 0xFF != VEC_TIMER as u32 {
            return false;
        }
        let cur = read(TIMER_CUR) as u64;
        if cur == 0 {
            return false;
        }
        let tpm = crate::clock::tsc_per_ms().max(1);
        now + (cur as u128 * tpm as u128 / timer_per_ms().max(1) as u128) as u64
    } else {
        KICK_TICK_AT[c].load(Ordering::Relaxed)
    };
    if deadline + kick_margin() >= tick_at {
        return false;
    }
    if phase == 1 && KICK_AT[c].load(Ordering::Relaxed) <= deadline {
        return true;
    }
    write(LVT_TIMER, VEC_TIMER as u32);
    write(TIMER_INIT, tsc_to_count(deadline - now));
    KICK_TICK_AT[c].store(tick_at, Ordering::Relaxed);
    KICK_AT[c].store(deadline, Ordering::Relaxed);
    KICK_PHASE[c].store(1, Ordering::Relaxed);
    true
}

/// 这个 CPU 来了 [`VEC_TIMER`]：是 [`kick_at`] 设的那次（不当时钟中断算）时返回 true，并把定时器设到原来那次
/// 时钟中断；是原来那次时钟中断时回到周期模式、返回 false
pub fn kick_fired() -> bool {
    let c = crate::sched::this_cpu();
    if c >= crate::sched::MAX_CPUS {
        return false;
    }
    match KICK_PHASE[c].load(Ordering::Relaxed) {
        1 => {
            let now = crate::clock::rdtsc();
            let at = KICK_TICK_AT[c].load(Ordering::Relaxed);
            if at > now + kick_margin() {
                write(LVT_TIMER, VEC_TIMER as u32);
                write(TIMER_INIT, tsc_to_count(at - now));
                KICK_PHASE[c].store(2, Ordering::Relaxed);
                true
            } else {
                timer_periodic(PERIOD_US.load(Ordering::Relaxed));
                false
            }
        }
        2 => {
            timer_periodic(PERIOD_US.load(Ordering::Relaxed));
            false
        }
        _ => false,
    }
}

// ------------------------------------------------------------------ IPI

fn icr(dest: u32, lo: u32) {
    if MODE.load(Ordering::Relaxed) == 2 {
        unsafe { wrmsr(X2APIC_MSR + ICR_LO / 16, (dest as u64) << 32 | lo as u64) };
    } else {
        write(ICR_HI, dest << 24);
        write(ICR_LO, lo);
        let mut spins = 0u32;
        while read(ICR_LO) & (1 << 12) != 0 && spins < 1_000_000 {
            spins += 1;
            core::hint::spin_loop();
        }
    }
}

/// 给 APIC ID 为 `dest` 的 CPU 发一个固定向量的中断。
pub fn send_ipi(dest: u32, vector: u8) {
    if enabled() {
        icr(dest, vector as u32 | 1 << 14);
    }
}

fn icr_idle() {
    if MODE.load(Ordering::Relaxed) != 2 {
        let mut spins = 0u32;
        while read(ICR_LO) & (1 << 12) != 0 && spins < 1_000_000 {
            spins += 1;
            core::hint::spin_loop();
        }
    }
}

/// 给 APIC ID 为 `dest` 的 CPU（可以是自己）发 NMI。NMI 处理函数里也能调：xAPIC 的目标在 ICR 的高半部分，
/// 被打断的代码可能刚写完高半部分、还没写低半部分，所以先存下来、发完再写回去。
pub fn send_nmi(dest: u32) {
    if !enabled() {
        return;
    }
    if MODE.load(Ordering::Relaxed) == 2 {
        unsafe {
            wrmsr(
                X2APIC_MSR + ICR_LO / 16,
                (dest as u64) << 32 | 0x400 | 1 << 14,
            )
        };
    } else {
        icr_idle();
        let hi = read(ICR_HI);
        write(ICR_HI, dest << 24);
        write(ICR_LO, 0x400 | 1 << 14);
        icr_idle();
        write(ICR_HI, hi);
    }
}

/// 给除自己以外的所有 CPU 发 NMI（目标简写 11，不用 ICR 的高半部分）：崩溃时让其余 CPU 停下。
pub fn send_nmi_others() {
    if !enabled() {
        return;
    }
    if MODE.load(Ordering::Relaxed) == 2 {
        unsafe { wrmsr(X2APIC_MSR + ICR_LO / 16, 3 << 18 | 0x400 | 1 << 14) };
    } else {
        icr_idle();
        write(ICR_LO, 3 << 18 | 0x400 | 1 << 14);
        icr_idle();
    }
}

/// 停掉这个 CPU 的 APIC 定时器（edgetest 的机器检查测试要用户程序一直待在用户态；
/// 之后用 [`timer_periodic`] 重新打开）。
pub fn timer_stop() {
    kick_reset();
    write(LVT_TIMER, MASKED);
    write(TIMER_INIT, 0);
}

/// INIT（AP 启动第一步），电平有效。
pub fn send_init(dest: u32) {
    icr(dest, 0x500 | 1 << 14 | 1 << 15);
    crate::clock::delay_us(200);
    // 老的处理器要再发一次 INIT 撤销（level de-assert）；新的忽略，x2APIC 模式下不支持
    if MODE.load(Ordering::Relaxed) != 2 {
        icr(dest, 0x500 | 1 << 15);
    }
}

/// STARTUP IPI：AP 从物理地址 `page << 12` 开始以实模式执行。
pub fn send_sipi(dest: u32, page: u8) {
    icr(dest, 0x600 | page as u32);
}

// ------------------------------------------------------------------ IOAPIC

fn ioapic_read(reg: u32) -> u32 {
    let b = IOAPIC.load(Ordering::Relaxed);
    unsafe {
        core::ptr::write_volatile(b as *mut u32, reg);
        core::ptr::read_volatile((b + 0x10) as *const u32)
    }
}

fn ioapic_write(reg: u32, v: u32) {
    let b = IOAPIC.load(Ordering::Relaxed);
    unsafe {
        core::ptr::write_volatile(b as *mut u32, reg);
        core::ptr::write_volatile((b + 0x10) as *mut u32, v);
    }
}

/// 把 GSI 接到 `dest` CPU 的 `vector` 上。`low`：低电平有效，`level`：电平触发。
pub fn route_gsi(gsi: u32, vector: u8, dest: u32, low: bool, level: bool) -> bool {
    if !ISA_OK.load(Ordering::Relaxed) {
        return false;
    }
    let base = IOAPIC_GSI_BASE.load(Ordering::Relaxed) as u32;
    let pins = IOAPIC_PINS.load(Ordering::Relaxed) as u32;
    if gsi < base || gsi >= base + pins {
        return false;
    }
    let pin = gsi - base;
    let lo = vector as u32 | (low as u32) << 13 | (level as u32) << 15;
    ioapic_write(0x11 + 2 * pin, dest << 24);
    ioapic_write(0x10 + 2 * pin, lo);
    true
}

/// ISA IRQ（按 MADT 的重定向）接到 BSP 的 `VEC_ISA + irq` 上。
pub fn route_isa(irq: u8, dest: u32) -> bool {
    let (gsi, low, level) = unsafe { (*core::ptr::addr_of!(MADT)).as_ref() }
        .map(|m| m.isa_irq(irq))
        .unwrap_or((irq as u32, false, false));
    route_gsi(gsi, VEC_ISA + irq, dest, low, level)
}

/// 分一个 MSI 向量；用完了返回 None。
pub fn alloc_msi_vector() -> Option<u8> {
    let v = NEXT_MSI.fetch_add(1, Ordering::Relaxed);
    (v < VEC_MSI_END).then_some(v)
}

/// MSI 消息：(地址, 数据)，固定投递、边沿触发，发给 APIC ID 为 `dest` 的 CPU。
pub fn msi_message(dest: u32, vector: u8) -> (u64, u32) {
    (0xfee0_0000 | ((dest as u64 & 0xff) << 12), vector as u32)
}
