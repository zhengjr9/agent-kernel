//! 毫秒时钟：用 PIT 通道 2 校准 TSC（TCP 的重传计时器需要比 CMOS 秒更细的时间）。
use crate::io::{inb, outb};
use core::sync::atomic::{AtomicU64, Ordering};

static TSC_PER_MS: AtomicU64 = AtomicU64::new(0);
static T0: AtomicU64 = AtomicU64::new(0);

#[inline]
pub fn rdtsc() -> u64 {
    let (lo, hi): (u32, u32);
    unsafe { core::arch::asm!("rdtsc", out("eax") lo, out("edx") hi, options(nomem, nostack)) };
    (hi as u64) << 32 | lo as u64
}

/// 用 PIT（1.193182 MHz）数 10 ms，量出这段时间里 TSC 走了多少。
pub fn init() {
    const PIT_HZ: u64 = 1_193_182;
    const MS: u64 = 10;
    let count = (PIT_HZ * MS / 1000) as u16;
    let tsc = unsafe {
        let gate = inb(0x61);
        outb(0x61, gate & !0x03); // 门控拉低、关喇叭
        outb(0x43, 0b1011_0000); // 通道 2，先低后高，模式 0，二进制
        outb(0x42, count as u8);
        outb(0x42, (count >> 8) as u8);
        let start = rdtsc();
        outb(0x61, (gate & !0x02) | 0x01); // 门控拉高开始计数
        let mut spins = 0u64;
        while inb(0x61) & 0x20 == 0 {
            spins += 1;
            if spins > 200_000_000 {
                break;
            }
        }
        let end = rdtsc();
        outb(0x61, gate);
        end.wrapping_sub(start) / MS
    };
    // 量不出来（没有 PIT）就按 1 GHz 估
    TSC_PER_MS.store(tsc.max(1_000), Ordering::Relaxed);
    T0.store(rdtsc(), Ordering::Relaxed);
}

/// 开机以来的毫秒数。
pub fn millis() -> u64 {
    let per = TSC_PER_MS.load(Ordering::Relaxed).max(1);
    rdtsc().wrapping_sub(T0.load(Ordering::Relaxed)) / per
}

pub fn tsc_per_ms() -> u64 {
    TSC_PER_MS.load(Ordering::Relaxed)
}
