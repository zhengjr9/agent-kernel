//! 用户程序的时间片计时器（只在没有周期时钟中断的 `irq=poll` 模式下用）：本地 APIC 的一次性计时器。
//!
//! 平常 APIC 定时器每个 CPU 每秒 100 次（apic.rs、sched.rs），用户程序被同一个时钟中断打断、
//! 回到它的内核线程（见 process.rs），这里什么都不做（[`available`] 是 false，[`arm`] 不起作用）。
//! `irq=poll` 时内核不开 APIC，为了让死循环的用户程序也停得下来：进用户态前把 LAPIC 计时器
//! 设成一个时间片（默认 10 ms），到点产生向量 [`crate::idt::VEC_UTIMER`]（0xF0）的中断，
//! 用户程序被打断、回到进程运行时（`Trap::Preempt`），运行时据此记 CPU 时间、执行 CPU 时间上限、
//! 让节点 agent 发心跳和处理控制面消息。回到内核后马上停掉计时器（初值写 0）。
//! 这时只有启动处理器（不开 APIC 就不启动别的 CPU），x2APIC 模式下没有 MMIO 窗口，不支持。
use crate::io::{outb, rdmsr};
use core::sync::atomic::{AtomicU64, Ordering};

const IA32_APIC_BASE: u32 = 0x1B;
const REG_EOI: u64 = 0xB0;
const REG_SVR: u64 = 0xF0;
const REG_LVT_TIMER: u64 = 0x320;
const REG_INIT: u64 = 0x380;
const REG_CUR: u64 = 0x390;
const REG_DIV: u64 = 0x3E0;
const MASKED: u32 = 1 << 16;

static BASE: AtomicU64 = AtomicU64::new(0);
static TICKS_PER_MS: AtomicU64 = AtomicU64::new(0);

fn reg(off: u64) -> *mut u32 {
    (BASE.load(Ordering::Relaxed) + off) as *mut u32
}
fn rd(off: u64) -> u32 {
    unsafe { reg(off).read_volatile() }
}
fn wr(off: u64, v: u32) {
    unsafe { reg(off).write_volatile(v) }
}

/// 有没有可用的 LAPIC 计时器（没有时用户程序只在系统调用处被打断）。
pub fn available() -> bool {
    TICKS_PER_MS.load(Ordering::Relaxed) > 0
}

pub fn ticks_per_ms() -> u64 {
    TICKS_PER_MS.load(Ordering::Relaxed)
}

pub fn init() {
    let has_apic = core::arch::x86_64::__cpuid(1).edx & (1 << 9) != 0;
    if !has_apic {
        return;
    }
    unsafe {
        // 屏蔽 8259（主片、从片）
        outb(0x21, 0xff);
        outb(0xa1, 0xff);
        let b = rdmsr(IA32_APIC_BASE);
        // x2APIC 模式下没有 MMIO 窗口：这里不处理（PVH 启动时固件不会打开 x2APIC）
        if b & (1 << 10) != 0 || b & (1 << 11) == 0 {
            return;
        }
        BASE.store(b & 0xF_FFFF_F000, Ordering::Relaxed);
    }
    if !crate::paging::map_mmio(BASE.load(Ordering::Relaxed), 4096) {
        BASE.store(0, Ordering::Relaxed);
        return;
    }
    // 软件使能 + 伪中断向量 0xFF
    wr(
        REG_SVR,
        rd(REG_SVR) | 0x100 | crate::idt::VEC_SPURIOUS as u32,
    );
    wr(REG_DIV, 0b0011); // 16 分频
    wr(REG_LVT_TIMER, MASKED | crate::idt::VEC_UTIMER as u32);
    // 用 TSC 校准：数 10 ms 里计数器走了多少
    let per_ms = crate::clock::tsc_per_ms().max(1);
    wr(REG_INIT, u32::MAX);
    let t0 = crate::clock::rdtsc();
    while crate::clock::rdtsc().wrapping_sub(t0) < per_ms * 10 {
        core::hint::spin_loop();
    }
    let gone = u32::MAX - rd(REG_CUR);
    wr(REG_INIT, 0);
    TICKS_PER_MS.store((gone / 10) as u64, Ordering::Relaxed);
}

/// 设一个 `ms` 毫秒的时间片（一次性）。
pub fn arm(ms: u64) {
    let t = ticks_per_ms();
    if t == 0 {
        return;
    }
    wr(REG_LVT_TIMER, crate::idt::VEC_UTIMER as u32);
    wr(REG_INIT, (t * ms).clamp(1, u32::MAX as u64) as u32);
}

pub fn disarm() {
    if available() {
        wr(REG_INIT, 0);
        wr(REG_LVT_TIMER, MASKED | crate::idt::VEC_UTIMER as u32);
    }
}

pub fn eoi() {
    if BASE.load(Ordering::Relaxed) != 0 {
        wr(REG_EOI, 0);
    }
}
