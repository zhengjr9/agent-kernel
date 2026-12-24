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
