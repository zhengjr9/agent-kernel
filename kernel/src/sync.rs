//! 多核下的锁：关中断的票据自旋锁（ticket lock）。
//!
//! 规则（整个内核都按这个来）：
//! - 中断处理函数里只能碰 [`SpinLock`] 保护的数据，不能碰睡眠锁（`sched::Mutex`）；
//! - 拿 [`SpinLock`] 时关本 CPU 的中断（同时也就不会被抢占），放锁时恢复原来的 IF，
//!   所以持锁期间不能睡眠、不能调 `sched::yield_now`；
//! - 锁的嵌套顺序：调度器锁 → 堆锁 → 帧分配器锁（mm.rs，堆扩展时要页）→ 控制台锁，反过来拿会死锁；
//! - 运行时间长、要等外部事件的共享状态（节点 agent、网络栈、磁盘）用调度器提供的睡眠锁
//!   （见 `sched.rs` 的大锁），等的时候让出 CPU。
use core::cell::UnsafeCell;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicU32, Ordering};

/// 读 RFLAGS 并关中断，返回之前 IF 是否打开。
#[inline]
pub fn irq_save() -> bool {
    let f: u64;
    unsafe { core::arch::asm!("pushfq; pop {}; cli", out(reg) f, options(nomem, preserves_flags)) };
    f & 0x200 != 0
}

/// 按 [`irq_save`] 的返回值恢复中断。
#[inline]
pub fn irq_restore(on: bool) {
    if on {
        unsafe { core::arch::asm!("sti", options(nomem, nostack)) };
    }
}

/// 当前 IF 是否打开。
#[inline]
pub fn irq_enabled() -> bool {
    let f: u64;
    unsafe { core::arch::asm!("pushfq; pop {}", out(reg) f, options(nomem, preserves_flags)) };
    f & 0x200 != 0
}

/// 票据锁：先来先得，多核争抢时不会饿死某个 CPU。
pub struct SpinLock<T> {
    next: AtomicU32,
    serving: AtomicU32,
    data: UnsafeCell<T>,
}

unsafe impl<T: Send> Sync for SpinLock<T> {}
unsafe impl<T: Send> Send for SpinLock<T> {}

impl<T> SpinLock<T> {
    pub const fn new(v: T) -> SpinLock<T> {
        SpinLock {
            next: AtomicU32::new(0),
            serving: AtomicU32::new(0),
            data: UnsafeCell::new(v),
        }
    }

    pub fn lock(&self) -> SpinGuard<'_, T> {
        let irq = irq_save();
        self.raw_lock();
        SpinGuard { l: self, irq }
    }

    /// 拿不到就返回 None（panic 处理里用，免得在本 CPU 已经持锁时死锁）。
    pub fn try_lock(&self) -> Option<SpinGuard<'_, T>> {
        let irq = irq_save();
        let s = self.serving.load(Ordering::Relaxed);
        if self
            .next
            .compare_exchange(s, s.wrapping_add(1), Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
        {
            Some(SpinGuard { l: self, irq })
        } else {
            irq_restore(irq);
            None
        }
    }

    /// 不管中断，只拿锁（调用方自己已经关了中断）。
    pub fn raw_lock(&self) {
        let t = self.next.fetch_add(1, Ordering::Relaxed);
        while self.serving.load(Ordering::Acquire) != t {
            core::hint::spin_loop();
        }
    }

    /// 和 [`SpinLock::raw_lock`] 配对。
    ///
    /// # Safety
    /// 调用方必须持有这把锁。
    pub unsafe fn raw_unlock(&self) {
        self.serving.fetch_add(1, Ordering::Release);
    }

    /// 不拿锁直接访问（调用方保证已经持锁，或者还在单核启动阶段）。
    ///
    /// # Safety
    /// 同上。
    #[allow(clippy::mut_from_ref)]
    pub unsafe fn get_unchecked(&self) -> &mut T {
        &mut *self.data.get()
    }
}

pub struct SpinGuard<'a, T> {
    l: &'a SpinLock<T>,
    irq: bool,
}

impl<T> Deref for SpinGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        unsafe { &*self.l.data.get() }
    }
}

impl<T> DerefMut for SpinGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        unsafe { &mut *self.l.data.get() }
    }
}

impl<T> Drop for SpinGuard<'_, T> {
    fn drop(&mut self) {
        unsafe { self.l.raw_unlock() };
        irq_restore(self.irq);
    }
}
