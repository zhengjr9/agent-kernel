//! CMOS 实时时钟：开机时读一次日期和时间，算墙上时间（之后按 TSC 走，见 `clock.rs`）。
use crate::io::{inb, outb};

fn cmos(reg: u8) -> u8 {
    unsafe {
        outb(0x70, reg);
        inb(0x71)
    }
}

/// CMOS 的日期和时间换成 Unix 秒（世纪按 20xx；QEMU 的 RTC 默认是 UTC）。
pub fn unix_now() -> u64 {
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
    let (d, mo, y) = (
        bcd(cmos(0x07)) as u64,
        bcd(cmos(0x08)) as u64,
        bcd(cmos(0x09)) as u64,
    );
    let secs = time_of_day() as u64;
    // 公历日期 → 1970-01-01 以来的天数
    let y = 2000 + y;
    let (yy, mm) = if mo <= 2 {
        (y - 1, mo + 9)
    } else {
        (y, mo - 3)
    };
    let era = yy / 400;
    let yoe = yy - era * 400;
    let doy = (153 * mm + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    days * 86_400 + secs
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
