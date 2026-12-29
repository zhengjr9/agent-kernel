//! eventfd 的计数器和 timerfd 的到期计算（内核的 `linuxfd.rs` 在上面接系统调用、阻塞和 poll）。
//!
//! - eventfd：一个 64 位计数器。写加上去（会超过 `u64::MAX - 1` 时等），读拿走整个值并清零
//!   （EFD_SEMAPHORE 时每次只拿 1），值是 0 时读要等。
//! - timerfd：一个到期时刻和一个间隔（纳秒，用创建时选的时钟）。读返回从上次读以来到期了几次，
//!   一次都没到期时要等；间隔是 0 的只到期一次。
use crate::errno::*;

pub const EFD_SEMAPHORE: u32 = 1;
const EVENTFD_MAX: u64 = u64::MAX - 1;

#[derive(Debug, Default, Clone)]
pub struct EventFd {
    pub count: u64,
    pub semaphore: bool,
}

impl EventFd {
    /// 读：Ok(值)；计数是 0 时 EAGAIN（调用方决定等不等）
    pub fn read(&mut self) -> Result<u64, i32> {
        if self.count == 0 {
            return Err(EAGAIN);
        }
        if self.semaphore {
            self.count -= 1;
            Ok(1)
        } else {
            Ok(core::mem::take(&mut self.count))
        }
    }
    /// 写：`u64::MAX` 不许写（EINVAL）；加上去会溢出时 EAGAIN
    pub fn write(&mut self, v: u64) -> Result<(), i32> {
        if v == u64::MAX {
            return Err(EINVAL);
        }
        if EVENTFD_MAX - self.count < v {
            return Err(EAGAIN);
        }
        self.count += v;
        Ok(())
    }
    pub fn readable(&self) -> bool {
        self.count > 0
    }
    pub fn writable(&self) -> bool {
        self.count < EVENTFD_MAX
    }
}

pub const TFD_TIMER_ABSTIME: u32 = 1;

/// timerfd 的状态：时刻都是创建时选的时钟上的纳秒数
#[derive(Debug, Default, Clone)]
pub struct TimerFd {
    pub clock: u32,
    /// 下一次到期（0 = 停着）
    pub next: u64,
    pub interval: u64,
    /// 上次读以后已经数过、还没读走的到期次数
    pub ticks: u64,
}

pub const NS: u64 = 1_000_000_000;

/// struct itimerspec：it_interval（秒、纳秒），it_value（秒、纳秒）
pub fn parse_itimerspec(b: &[u8]) -> Result<(u64, u64), i32> {
    if b.len() < 32 {
        return Err(EFAULT);
    }
    let q = |i: usize| i64::from_le_bytes(b[i..i + 8].try_into().unwrap());
    let ns = |s: i64, n: i64| -> Result<u64, i32> {
        if s < 0 || !(0..1_000_000_000).contains(&n) {
            return Err(EINVAL);
        }
        Ok((s as u64).saturating_mul(NS).saturating_add(n as u64))
    };
    Ok((ns(q(0), q(8))?, ns(q(16), q(24))?))
}

pub fn itimerspec(interval: u64, value: u64) -> [u8; 32] {
    let mut b = [0u8; 32];
    b[0..8].copy_from_slice(&((interval / NS) as i64).to_le_bytes());
    b[8..16].copy_from_slice(&((interval % NS) as i64).to_le_bytes());
    b[16..24].copy_from_slice(&((value / NS) as i64).to_le_bytes());
    b[24..32].copy_from_slice(&((value % NS) as i64).to_le_bytes());
    b
}

impl TimerFd {
    /// 按现在的时刻数一下到期了几次（加进 `ticks`）
    pub fn advance(&mut self, now: u64) {
        if self.next == 0 || now < self.next {
            return;
        }
        if self.interval == 0 {
            self.ticks += 1;
            self.next = 0;
        } else {
            let k = (now - self.next) / self.interval + 1;
            self.ticks += k;
            self.next += k * self.interval;
        }
    }
    /// timerfd_settime：返回旧的 (间隔, 剩下多久)
    pub fn set(&mut self, now: u64, flags: u32, interval: u64, value: u64) -> (u64, u64) {
        let old = self.get(now);
        self.ticks = 0;
        self.interval = interval;
        self.next = if value == 0 {
            0
        } else if flags & TFD_TIMER_ABSTIME != 0 {
            // 绝对时刻已经过了：马上到期（至少算一次）
            value.max(1)
        } else {
            now + value
        };
        old
    }
    /// timerfd_gettime：(间隔, 离下次到期还有多久)
    pub fn get(&mut self, now: u64) -> (u64, u64) {
        self.advance(now);
        let left = if self.next == 0 {
            0
        } else {
            self.next.saturating_sub(now).max(1)
        };
        (self.interval, left)
    }
    /// 读：到期次数（清零）；一次都没到期 EAGAIN
    pub fn read(&mut self, now: u64) -> Result<u64, i32> {
        self.advance(now);
        if self.ticks == 0 {
            return Err(EAGAIN);
        }
        Ok(core::mem::take(&mut self.ticks))
    }
    pub fn readable(&mut self, now: u64) -> bool {
        self.advance(now);
        self.ticks > 0
    }
}

/// struct signalfd_siginfo（128 字节）
#[allow(clippy::too_many_arguments)]
pub fn signalfd_siginfo(
    signo: u32,
    code: i32,
    pid: u32,
    uid: u32,
    status: i32,
    addr: u64,
) -> [u8; 128] {
    let mut b = [0u8; 128];
    b[0..4].copy_from_slice(&signo.to_le_bytes());
    // ssi_errno 是 0
    b[8..12].copy_from_slice(&code.to_le_bytes());
    b[12..16].copy_from_slice(&pid.to_le_bytes());
    b[16..20].copy_from_slice(&uid.to_le_bytes());
    // ssi_status 在偏移 40
    b[40..44].copy_from_slice(&status.to_le_bytes());
    // ssi_addr 在偏移 72
    b[72..80].copy_from_slice(&addr.to_le_bytes());
    b
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eventfd_counter() {
        let mut e = EventFd::default();
        assert_eq!(e.read(), Err(EAGAIN));
        e.write(3).unwrap();
        e.write(4).unwrap();
        assert!(e.readable());
        assert_eq!(e.read(), Ok(7));
        assert_eq!(e.read(), Err(EAGAIN));
        assert_eq!(e.write(u64::MAX), Err(EINVAL));
        e.write(EVENTFD_MAX).unwrap();
        assert!(!e.writable());
        assert_eq!(e.write(1), Err(EAGAIN));
        let mut s = EventFd {
            count: 2,
            semaphore: true,
        };
        assert_eq!(s.read(), Ok(1));
        assert_eq!(s.read(), Ok(1));
        assert_eq!(s.read(), Err(EAGAIN));
    }

    #[test]
    fn timer_expirations() {
        let mut t = TimerFd::default();
        assert_eq!(t.read(100), Err(EAGAIN));
        // 50 ns 后第一次，之后每 10 ns
        assert_eq!(t.set(100, 0, 10, 50), (0, 0));
        assert_eq!(t.get(120), (10, 30));
        assert_eq!(t.read(149), Err(EAGAIN));
        assert_eq!(t.read(150), Ok(1));
        assert_eq!(t.read(185), Ok(3));
        assert!(!t.readable(189));
        assert!(t.readable(190));
        // 一次性的
        t.set(200, 0, 0, 5);
        assert_eq!(t.read(1000), Ok(1));
        assert_eq!(t.read(2000), Err(EAGAIN));
        assert_eq!(t.get(2000), (0, 0));
        // 绝对时刻
        t.set(3000, TFD_TIMER_ABSTIME, 0, 3500);
        assert_eq!(t.get(3000), (0, 500));
        assert_eq!(t.read(3500), Ok(1));
        // 停掉
        t.set(4000, 0, 7, 10);
        t.set(4001, 0, 0, 0);
        assert_eq!(t.read(9000), Err(EAGAIN));
    }

    #[test]
    fn itimerspec_roundtrip() {
        let b = itimerspec(1_500_000_000, 2_000_000_001);
        assert_eq!(parse_itimerspec(&b), Ok((1_500_000_000, 2_000_000_001)));
        let mut bad = b;
        bad[8..16].copy_from_slice(&2_000_000_000i64.to_le_bytes());
        assert_eq!(parse_itimerspec(&bad), Err(EINVAL));
        let s = signalfd_siginfo(10, -6, 3, 1000, 0, 0);
        assert_eq!(u32::from_le_bytes(s[0..4].try_into().unwrap()), 10);
        assert_eq!(u32::from_le_bytes(s[12..16].try_into().unwrap()), 3);
    }
}
