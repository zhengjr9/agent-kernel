//! eventfd、timerfd、signalfd：事件循环（libuv、tokio、glib、systemd 的 sd-event……）常用的三种描述符。
//! 计数和到期的计算在 `ak_linux::evfd`；这里接系统调用、阻塞（放开大锁睡）、poll / epoll。
//!
//! - eventfd：`read` 拿走计数（EFD_SEMAPHORE 时拿 1），`write` 加上去；可读 = 计数非 0。
//! - timerfd：CLOCK_REALTIME / MONOTONIC / BOOTTIME，相对或绝对（TFD_TIMER_ABSTIME）的第一次到期和间隔；
//!   `read` 返回到期了几次，可读 = 至少到期了一次。
//! - signalfd：`read` 从读它的线程和它的进程的挂起信号里拿走掩码里的信号（`struct signalfd_siginfo`），
//!   和 Linux 一样，程序要先用 sigprocmask 屏蔽这些信号，它们才不会被正常投递掉。
use super::{block, pod, LProc};
use ak_linux::errno::*;
use ak_linux::evfd::{self, EventFd, TimerFd};
use ak_linux::fs::{ExtFile, Files, Obj, O_NONBLOCK, O_RDWR, POLLIN, POLLOUT};
use ak_linux::signal as sig;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::cell::{Cell, RefCell};

const O_CLOEXEC: u32 = 0o2000000;

pub struct EvFd(RefCell<EventFd>);
pub struct TmFd(RefCell<TimerFd>);
pub struct SigFd(Cell<u64>);

macro_rules! ext {
    ($t:ty) => {
        impl ExtFile for $t {
            fn mode(&self) -> u32 {
                0
            }
            fn as_any(&self) -> &dyn core::any::Any {
                self
            }
        }
    };
}
ext!(EvFd);
ext!(TmFd);
ext!(SigFd);

/// 描述符指着的 eventfd / timerfd / signalfd
pub fn of(files: &Files, fd: i32) -> Option<Arc<dyn ExtFile>> {
    let f = files.get(fd).ok()?;
    let b = f.borrow();
    match &b.obj {
        Obj::Ext(x)
            if x.as_any().is::<EvFd>() || x.as_any().is::<TmFd>() || x.as_any().is::<SigFd>() =>
        {
            Some(x.clone())
        }
        _ => None,
    }
}

fn install(lp: LProc, x: Arc<dyn ExtFile>, flags: u32) -> Result<i64, i32> {
    let fl = O_RDWR | (flags & O_NONBLOCK);
    pod(lp.sh)
        .fs
        .install_ext(&mut lp.g().files, x, fl, flags & O_CLOEXEC != 0)
        .map(|fd| fd as i64)
}

fn nonblock(lp: LProc, fd: i32) -> bool {
    lp.g()
        .files
        .get(fd)
        .is_ok_and(|f| f.borrow().flags & O_NONBLOCK != 0)
}

/// eventfd(initval) / eventfd2(initval, flags)
pub fn eventfd(lp: LProc, init: u32, flags: u32) -> Result<i64, i32> {
    if flags & !(evfd::EFD_SEMAPHORE | O_NONBLOCK | O_CLOEXEC) != 0 {
        return Err(EINVAL);
    }
    let e = EventFd {
        count: init as u64,
        semaphore: flags & evfd::EFD_SEMAPHORE != 0,
    };
    install(lp, Arc::new(EvFd(RefCell::new(e))), flags)
}

/// 时钟 `clock` 上现在的纳秒数
fn now_ns(lp: LProc, clock: u32) -> u64 {
    let (s, ns) = super::clock(clock as u64, lp).unwrap_or((0, 0));
    s.saturating_mul(evfd::NS).saturating_add(ns)
}

/// timerfd_create(clockid, flags)
pub fn timerfd_create(lp: LProc, clock: u32, flags: u32) -> Result<i64, i32> {
    // REALTIME、MONOTONIC、BOOTTIME（ALARM 的两个当作 REALTIME / BOOTTIME）
    let clock = match clock {
        0 | 8 => 0,
        1 => 1,
        7 | 9 => 7,
        _ => return Err(EINVAL),
    };
    if flags & !(O_NONBLOCK | O_CLOEXEC) != 0 {
        return Err(EINVAL);
    }
    let t = TimerFd {
        clock,
        ..TimerFd::default()
    };
    install(lp, Arc::new(TmFd(RefCell::new(t))), flags)
}

fn timer_of(lp: LProc, fd: i32) -> Result<Arc<dyn ExtFile>, i32> {
    let x = of(&lp.g().files, fd).ok_or_else(|| {
        if lp.g().files.get(fd).is_ok() {
            EINVAL
        } else {
            EBADF
        }
    })?;
    if !x.as_any().is::<TmFd>() {
        return Err(EINVAL);
    }
    Ok(x)
}

/// timerfd_settime(fd, flags, new, old)
pub fn timerfd_settime(lp: LProc, fd: i32, flags: u32, new: u64, old: u64) -> Result<i64, i32> {
    let x = timer_of(lp, fd)?;
    let (interval, value) = evfd::parse_itimerspec(&lp.rd(new, 32)?)?;
    let t = &x.as_any().downcast_ref::<TmFd>().unwrap().0;
    let clock = t.borrow().clock;
    let now = now_ns(lp, clock);
    let (oi, ov) = t
        .borrow_mut()
        .set(now, flags & evfd::TFD_TIMER_ABSTIME, interval, value);
    if old != 0 {
        lp.wr(old, &evfd::itimerspec(oi, ov))?;
    }
    pod(lp.sh).kick();
    Ok(0)
}

/// timerfd_gettime(fd, cur)
pub fn timerfd_gettime(lp: LProc, fd: i32, cur: u64) -> Result<i64, i32> {
    let x = timer_of(lp, fd)?;
    let t = &x.as_any().downcast_ref::<TmFd>().unwrap().0;
    let clock = t.borrow().clock;
    let (i, v) = t.borrow_mut().get(now_ns(lp, clock));
    lp.wr(cur, &evfd::itimerspec(i, v))?;
    Ok(0)
}

/// signalfd(fd, mask, sizemask) / signalfd4(fd, mask, sizemask, flags)：fd 是 -1 时建新的，否则改掩码
pub fn signalfd(lp: LProc, fd: i32, mask: u64, size: u64, flags: u32) -> Result<i64, i32> {
    if size != 8 || flags & !(O_NONBLOCK | O_CLOEXEC) != 0 {
        return Err(EINVAL);
    }
    let m = lp.u64_at(mask)? & !sig::UNBLOCKABLE;
    if fd != -1 {
        let x = of(&lp.g().files, fd).ok_or(EINVAL)?;
        let s = x.as_any().downcast_ref::<SigFd>().ok_or(EINVAL)?;
        s.0.set(m);
        return Ok(fd as i64);
    }
    install(lp, Arc::new(SigFd(Cell::new(m))), flags)
}

/// 拿走一个掩码里的挂起信号（先看这个线程的，再看进程的）
fn take_signal(lp: LProc, mask: u64) -> Option<(u32, sig::Info)> {
    let t = lp.t();
    let g = lp.g();
    let s = sig::first((t.pending | g.pending) & mask)?;
    let info = if t.pending & sig::bit(s) != 0 {
        t.pending &= !sig::bit(s);
        t.info[s as usize]
    } else {
        g.pending &= !sig::bit(s);
        g.info[s as usize]
    };
    Some((s, info))
}

pub fn read(lp: LProc, fd: i32, x: &Arc<dyn ExtFile>, len: usize) -> Result<Vec<u8>, i32> {
    let nb = nonblock(lp, fd);
    let any = x.as_any();
    if let Some(e) = any.downcast_ref::<EvFd>() {
        if len < 8 {
            return Err(EINVAL);
        }
        let r = block(lp, None, true, |_| match e.0.borrow_mut().read() {
            Ok(v) => Some(Ok(v)),
            Err(EAGAIN) if !nb => None,
            Err(x) => Some(Err(x)),
        })??;
        pod(lp.sh).kick();
        return Ok(r.to_le_bytes().to_vec());
    }
    if let Some(t) = any.downcast_ref::<TmFd>() {
        if len < 8 {
            return Err(EINVAL);
        }
        let clock = t.0.borrow().clock;
        loop {
            let now = now_ns(lp, clock);
            let next = {
                let mut tm = t.0.borrow_mut();
                match tm.read(now) {
                    Ok(v) => return Ok(v.to_le_bytes().to_vec()),
                    Err(_) if nb => return Err(EAGAIN),
                    Err(_) => tm.next,
                }
            };
            // 睡到下一次到期（停着的计时器一直睡，直到别的线程 settime 叫醒）
            let deadline = (next != 0)
                .then(|| crate::clock::millis() + next.saturating_sub(now).div_ceil(1_000_000));
            let r = block(lp, deadline, true, |_| {
                let now = now_ns(lp, clock);
                let mut tm = t.0.borrow_mut();
                (tm.readable(now) || tm.next != next).then_some(())
            });
            match r {
                Ok(()) | Err(ETIMEDOUT) => continue,
                Err(e) => return Err(e),
            }
        }
    }
    if let Some(s) = any.downcast_ref::<SigFd>() {
        if len < 128 {
            return Err(EINVAL);
        }
        let first = block(lp, None, true, |_| match take_signal(lp, s.0.get()) {
            Some(x) => Some(Ok(x)),
            None if nb => Some(Err(EAGAIN)),
            None => None,
        })??;
        let mut out = Vec::new();
        let mut next = Some(first);
        while let Some((signo, info)) = next {
            out.extend_from_slice(&evfd::signalfd_siginfo(
                signo,
                info.code,
                info.pid,
                info.uid,
                info.status,
                info.addr,
            ));
            if out.len() + 128 > len {
                break;
            }
            next = take_signal(lp, s.0.get());
        }
        return Ok(out);
    }
    Err(EINVAL)
}

pub fn write(lp: LProc, fd: i32, x: &Arc<dyn ExtFile>, data: &[u8]) -> Result<usize, i32> {
    let Some(e) = x.as_any().downcast_ref::<EvFd>() else {
        return Err(EINVAL);
    };
    if data.len() < 8 {
        return Err(EINVAL);
    }
    let v = u64::from_le_bytes(data[..8].try_into().unwrap());
    let nb = nonblock(lp, fd);
    block(lp, None, true, |_| match e.0.borrow_mut().write(v) {
        Ok(()) => Some(Ok(())),
        Err(EAGAIN) if !nb => None,
        Err(x) => Some(Err(x)),
    })??;
    pod(lp.sh).kick();
    Ok(8)
}

/// poll / select / epoll 用的就绪状态
pub fn poll(lp: LProc, x: &Arc<dyn ExtFile>) -> u16 {
    let any = x.as_any();
    if let Some(e) = any.downcast_ref::<EvFd>() {
        let e = e.0.borrow();
        return (if e.readable() { POLLIN } else { 0 }) | if e.writable() { POLLOUT } else { 0 };
    }
    if let Some(t) = any.downcast_ref::<TmFd>() {
        let clock = t.0.borrow().clock;
        let now = now_ns(lp, clock);
        return if t.0.borrow_mut().readable(now) {
            POLLIN
        } else {
            0
        };
    }
    if let Some(s) = any.downcast_ref::<SigFd>() {
        let pend = lp.t().pending | lp.g().pending;
        return if pend & s.0.get() != 0 { POLLIN } else { 0 };
    }
    0
}
