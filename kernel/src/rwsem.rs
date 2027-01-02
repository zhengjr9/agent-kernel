//! 读写睡眠锁（Linux 的 rw_semaphore）：Linux 程序的 Pod 锁（linux.rs 的 `Pod::lk`）用它。
//!
//! - **独占**（[`RwSem::lock`] / [`RwSem::unlock`] / [`RwSem::try_lock`]，和 `sched::Mutex` 一样的名字）：
//!   碰 Pod 共享状态的系统调用、缺页的慢路径、tick、回收别的 Pod 的页（try_lock）；
//! - **共享**（[`RwSem::read`] / [`RwSem::read_unlock`]）：只碰线程自己、自己的地址空间（另外拿地址空间的锁）、
//!   futex 表（另外拿 futex 表的自旋锁）的快路径，同一个 Pod 的几个线程同时拿。
//!
//! 写者优先：有写者在等时新的读者也等（不让写者饿死）。拿着共享锁的线程不能再等独占锁（要先放开）。
//! 拿不到时先转几圈，再睡在锁上（`sched::wait_until`），放锁的一方叫醒所有等的线程、各自再试。
use core::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};

const WRITER: u32 = 1 << 31;

pub struct RwSem {
    /// 最高位：有写者拿着；其余：拿着共享锁的读者数
    state: AtomicU32,
    /// 正在等独占锁的写者数（读者看到它不为 0 就让）
    wwait: AtomicU32,
    /// 睡在锁上的线程数（放锁时有人在睡才叫醒）
    sleepers: AtomicUsize,
    /// 独占锁、共享锁各等过几次（统计）
    pub contended: AtomicU64,
    pub read_contended: AtomicU64,
}

impl Default for RwSem {
    fn default() -> Self {
        Self::new()
    }
}

impl RwSem {
    pub const fn new() -> RwSem {
        RwSem {
            state: AtomicU32::new(0),
            wwait: AtomicU32::new(0),
            sleepers: AtomicUsize::new(0),
            contended: AtomicU64::new(0),
            read_contended: AtomicU64::new(0),
        }
    }

    fn key(&self) -> usize {
        self as *const RwSem as usize
    }

    fn spin_or_sleep(&self, spins: &mut u32, ready: impl Fn() -> bool) {
        if *spins < crate::sched::SPIN_BEFORE_SLEEP && crate::sched::ncpus() > 1 {
            *spins += 1;
            core::hint::spin_loop();
            return;
        }
        self.sleepers.fetch_add(1, Ordering::SeqCst);
        crate::sched::wait_until(self.key(), ready, 0);
        self.sleepers.fetch_sub(1, Ordering::SeqCst);
    }

    fn wake(&self) {
        if self.sleepers.load(Ordering::SeqCst) > 0 && crate::sched::started() {
            crate::sched::wake(self.key());
        }
    }

    /// 独占锁：没有读者、没有写者时才拿到
    pub fn try_lock(&self) -> bool {
        self.state
            .compare_exchange(0, WRITER, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
    }

    pub fn lock(&self) {
        if self.try_lock() {
            return;
        }
        self.contended.fetch_add(1, Ordering::Relaxed);
        self.wwait.fetch_add(1, Ordering::SeqCst);
        let mut spins = 0;
        while !self.try_lock() {
            self.spin_or_sleep(&mut spins, || self.state.load(Ordering::SeqCst) == 0);
        }
        self.wwait.fetch_sub(1, Ordering::SeqCst);
    }

    pub fn unlock(&self) {
        self.state.fetch_and(!WRITER, Ordering::Release);
        self.wake();
    }

    /// 共享锁：没有写者拿着、也没有写者在等时才拿到
    pub fn try_read(&self) -> bool {
        let s = self.state.load(Ordering::Relaxed);
        if s & WRITER != 0 || self.wwait.load(Ordering::SeqCst) != 0 {
            return false;
        }
        self.state
            .compare_exchange(s, s + 1, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
    }

    pub fn read(&self) {
        // 快路径：直接加一个读者（一次原子操作，不像比较交换那样和别的读者同时改时要重试）；
        // 有写者拿着或者在等就退回去走下面的慢路径。几个读者在几个 CPU 上同时拿时这一行缓存来回传得最少
        // （嵌套虚拟化的 Intel 机器上这很贵）。写者放锁用的是 fetch_and，不会抹掉这里临时加的计数
        let s = self.state.fetch_add(1, Ordering::Acquire);
        if s & WRITER == 0 && self.wwait.load(Ordering::Relaxed) == 0 {
            return;
        }
        self.read_unlock();
        let mut spins = 0;
        let mut counted = false;
        loop {
            // 比较交换失败只是别的读者同时改了计数：马上再试
            for _ in 0..16 {
                if self.try_read() {
                    return;
                }
                let s = self.state.load(Ordering::Relaxed);
                if s & WRITER != 0 || self.wwait.load(Ordering::SeqCst) != 0 {
                    break;
                }
            }
            if !counted {
                counted = true;
                self.read_contended.fetch_add(1, Ordering::Relaxed);
            }
            self.spin_or_sleep(&mut spins, || {
                self.state.load(Ordering::SeqCst) & WRITER == 0
                    && self.wwait.load(Ordering::SeqCst) == 0
            });
        }
    }

    pub fn read_unlock(&self) {
        let prev = self.state.fetch_sub(1, Ordering::Release);
        // 最后一个读者走了：等着的写者可以拿了
        if prev & !WRITER == 1 {
            self.wake();
        }
    }
}
