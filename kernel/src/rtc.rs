//! 用 CMOS 实时时钟做一个粗粒度的单调秒计数（不依赖中断，适合轮询内核）。
use crate::io::{inb, outb};

fn cmos(reg: u8) -> u8 {
    unsafe {
        outb(0x70, reg);
        inb(0x71)
    }
}

/// 当天已过秒数。
fn time_of_day() -> u32 {
    while cmos(0x0a) & 0x80 != 0 {
        core::hint::spin_loop();
    }
    let (mut s, mut m, mut h) = (cmos(0x00), cmos(0x02), cmos(0x04));
    let b = cmos(0x0b);
    if b & 0x04 == 0 {
        let bcd = |x: u8| (x & 0x0f) + (x >> 4) * 10;
        s = bcd(s);
        m = bcd(m);
        h = bcd(h & 0x7f) | (h & 0x80);
    }
    if b & 0x02 == 0 && h & 0x80 != 0 {
        h = ((h & 0x7f) + 12) % 24;
    }
    h as u32 * 3600 + m as u32 * 60 + s as u32
}

pub struct Uptime {
    last: u32,
    total: u64,
    polls: u32,
}

impl Uptime {
    pub fn new() -> Uptime {
        Uptime {
            last: time_of_day(),
            total: 0,
            polls: 0,
        }
    }
    pub fn secs(&mut self) -> u64 {
        // 读 CMOS 比较慢，轮询时每 64 次真正读一次
        self.polls = self.polls.wrapping_add(1);
        if self.polls % 64 == 0 {
            let now = time_of_day();
            self.total += ((now + 86_400 - self.last) % 86_400) as u64;
            self.last = now;
        }
        self.total
    }
}

/// 开机时 CMOS 里的日期时间换成 unix 秒，之后用毫秒时钟往上加（文件的 mtime、崩溃记录的时间戳用）。
static BOOT_UNIX: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

fn read_unix() -> u64 {
    while cmos(0x0a) & 0x80 != 0 {
        core::hint::spin_loop();
    }
    let b = cmos(0x0b);
    let bcd = |x: u8| {
        if b & 0x04 == 0 {
            (x & 0x0f) + (x >> 4) * 10
        } else {
            x
        }
    };
    let day = bcd(cmos(0x07)) as u64;
    let mon = bcd(cmos(0x08)) as u64;
    let yy = bcd(cmos(0x09)) as u64;
    let cent = match bcd(cmos(0x32)) as u64 {
        c @ 19..=21 => c,
        _ => 20,
    };
    let year = cent * 100 + yy;
    // 公历日期 → 从 1970-01-01 起的天数
    let (y, m) = if mon <= 2 {
        (year - 1, mon + 9)
    } else {
        (year, mon - 3)
    };
    let era = y / 400;
    let yoe = y - era * 400;
    let doy = (153 * m + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    days * 86_400 + time_of_day() as u64
}

pub fn unix_now() -> u64 {
    let mut b = BOOT_UNIX.load(core::sync::atomic::Ordering::Relaxed);
    if b == 0 {
        b = read_unix().saturating_sub(crate::clock::millis() / 1000);
        BOOT_UNIX.store(b, core::sync::atomic::Ordering::Relaxed);
    }
    b + crate::clock::millis() / 1000
}
