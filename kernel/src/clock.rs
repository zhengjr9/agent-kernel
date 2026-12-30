//! 毫秒时钟：用 PIT 通道 2 校准 TSC（TCP 的重传计时器需要比 CMOS 秒更细的时间）。
use crate::io::{inb, outb};
use core::sync::atomic::{AtomicU64, Ordering};

static TSC_PER_MS: AtomicU64 = AtomicU64::new(0);
static T0: AtomicU64 = AtomicU64::new(0);
/// 纳秒 = (TSC - T0) × MULT >> 32（vDSO 在用户态用同一个公式，见 vdso.rs）
static MULT: AtomicU64 = AtomicU64::new(0);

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
    let tpm = tsc.max(1_000);
    TSC_PER_MS.store(tpm, Ordering::Relaxed);
    MULT.store(
        ((1_000_000u128 << 32) / tpm as u128) as u64,
        Ordering::Relaxed,
    );
    T0.store(rdtsc(), Ordering::Relaxed);
}

/// 开机以来的纳秒数（和 vDSO 的 clock_gettime 算法一样，两边读到的时间对得上）
pub fn nanos() -> u64 {
    let d = rdtsc().wrapping_sub(T0.load(Ordering::Relaxed));
    ((d as u128 * MULT.load(Ordering::Relaxed) as u128) >> 32) as u64
}

/// vDSO 的数据页要的参数：(T0, MULT, 开机时刻的 Unix 纳秒)
pub fn vvar_params() -> (u64, u64, u64) {
    (
        T0.load(Ordering::Relaxed),
        MULT.load(Ordering::Relaxed),
        BOOT_UNIX.load(Ordering::Relaxed) * 1_000_000_000,
    )
}

/// 墙上时间的纳秒数（Unix 纪元起）
pub fn unix_nanos() -> u64 {
    BOOT_UNIX.load(Ordering::Relaxed) * 1_000_000_000 + nanos()
}

/// 开机以来的毫秒数。
pub fn millis() -> u64 {
    let per = TSC_PER_MS.load(Ordering::Relaxed).max(1);
    rdtsc().wrapping_sub(T0.load(Ordering::Relaxed)) / per
}

pub fn tsc_per_ms() -> u64 {
    TSC_PER_MS.load(Ordering::Relaxed)
}

/// 忙等 `us` 微秒（启动 AP 时 INIT / SIPI 之间的间隔用）。
pub fn delay_us(us: u64) {
    let per = TSC_PER_MS.load(Ordering::Relaxed).max(1);
    let start = rdtsc();
    let n = per * us / 1000;
    while rdtsc().wrapping_sub(start) < n {
        core::hint::spin_loop();
    }
}

static BOOT_UNIX: AtomicU64 = AtomicU64::new(0);

/// 开机时读一次 CMOS 实时时钟的日期和时间，之后墙上时间 = 开机时刻 + TSC 走过的时间。
pub fn init_wall() {
    BOOT_UNIX.store(
        crate::rtc::read_unix().saturating_sub(millis() / 1000),
        Ordering::Relaxed,
    );
}

/// 墙上时间（Unix 秒，按 CMOS 时钟当作 UTC）。
pub fn unix_secs() -> u64 {
    BOOT_UNIX.load(Ordering::Relaxed) + millis() / 1000
}
