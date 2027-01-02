//! 几个线程（内核里几个 CPU 上同一个 Pod 的线程）同时碰的对象用的锁：打开的文件、管道。
//!
//! [`Lk`] 是读优先的读写自旋锁，接口和 `RefCell` 一样（`borrow` 共享、`borrow_mut` 独占），所以以前单线程的
//! 代码不用改写法：同一个线程里嵌套的 `borrow` 照样可以（读优先：有读者时新的读者不等排队的写者，不会自己
//! 等自己）。拿着锁时不能睡（不能等别的线程）；等得久了调 [`set_relax`] 设的函数（内核里是让出 CPU），
//! 免得拿着锁的线程被抢占时一直空转。
use core::cell::UnsafeCell;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

const WRITER: u32 = 1 << 31;

/// 等锁等了这么多圈以后调一次 relax
const SPINS: u32 = 128;

static RELAX: AtomicUsize = AtomicUsize::new(0);

/// 等锁等久了调的函数（内核设成让出 CPU；不设时只是 `spin_loop`）
pub fn set_relax(f: fn()) {
    RELAX.store(f as usize, Ordering::Relaxed);
}

fn relax(spins: &mut u32) {
    *spins += 1;
    if *spins % SPINS == 0 {
        let f = RELAX.load(Ordering::Relaxed);
        if f != 0 {
            let f: fn() = unsafe { core::mem::transmute::<usize, fn()>(f) };
            f();
            return;
        }
    }
    core::hint::spin_loop();
}

pub struct Lk<T: ?Sized> {
    state: AtomicU32,
    v: UnsafeCell<T>,
}

unsafe impl<T: ?Sized + Send> Send for Lk<T> {}
unsafe impl<T: ?Sized + Send + Sync> Sync for Lk<T> {}

impl<T> Lk<T> {
    pub const fn new(v: T) -> Lk<T> {
        Lk {
            state: AtomicU32::new(0),
            v: UnsafeCell::new(v),
        }
    }
}

impl<T: ?Sized> Lk<T> {
    /// 共享地拿（几个读者可以同时拿着）
    pub fn borrow(&self) -> Ref<'_, T> {
        // 快路径：直接加一个读者（一次原子操作；几个 CPU 上的读者同时拿时比较交换会互相失败重试）。
        // 有写者拿着就退掉再走下面的循环；写者放锁用 fetch_and，不会抹掉这里临时加的计数
        if self.state.fetch_add(1, Ordering::Acquire) & WRITER == 0 {
            return Ref { l: self };
        }
        self.state.fetch_sub(1, Ordering::Release);
        let mut spins = 0;
        loop {
            let s = self.state.load(Ordering::Relaxed);
            if s & WRITER == 0
                && self
                    .state
                    .compare_exchange_weak(s, s + 1, Ordering::Acquire, Ordering::Relaxed)
                    .is_ok()
            {
                return Ref { l: self };
            }
            relax(&mut spins);
        }
    }

    /// 独占地拿
    pub fn borrow_mut(&self) -> RefMut<'_, T> {
        let mut spins = 0;
        loop {
            if self
                .state
                .compare_exchange_weak(0, WRITER, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
            {
                return RefMut { l: self };
            }
            relax(&mut spins);
        }
    }

    /// 试着独占地拿（拿不到马上返回 None）
    pub fn try_borrow_mut(&self) -> Option<RefMut<'_, T>> {
        self.state
            .compare_exchange(0, WRITER, Ordering::Acquire, Ordering::Relaxed)
            .ok()
            .map(|_| RefMut { l: self })
    }

    /// 不拿锁直接访问（调用方保证没有别人在用：比如只有这一份引用）
    pub fn get_mut(&mut self) -> &mut T {
        self.v.get_mut()
    }
}

pub struct Ref<'a, T: ?Sized> {
    l: &'a Lk<T>,
}
impl<T: ?Sized> Deref for Ref<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        unsafe { &*self.l.v.get() }
    }
}
impl<T: ?Sized> Drop for Ref<'_, T> {
    fn drop(&mut self) {
        self.l.state.fetch_sub(1, Ordering::Release);
    }
}

pub struct RefMut<'a, T: ?Sized> {
    l: &'a Lk<T>,
}
impl<T: ?Sized> Deref for RefMut<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        unsafe { &*self.l.v.get() }
    }
}
impl<T: ?Sized> DerefMut for RefMut<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        unsafe { &mut *self.l.v.get() }
    }
}
impl<T: ?Sized> Drop for RefMut<'_, T> {
    fn drop(&mut self) {
        // 只清写者位：读者的快路径可能正临时加着计数（它看到写者位以后会自己减回去）
        self.l.state.fetch_and(!WRITER, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::sync::Arc;
    use std::thread;

    #[test]
    fn nested_readers_and_exclusive_writers() {
        let l = Lk::new(5);
        {
            let a = l.borrow();
            let b = l.borrow();
            assert_eq!(*a + *b, 10);
            assert!(l.try_borrow_mut().is_none());
        }
        *l.borrow_mut() += 1;
        assert_eq!(*l.borrow(), 6);
    }

    #[test]
    fn threads_do_not_lose_updates() {
        let l = Arc::new(Lk::new(0u64));
        let hs: alloc::vec::Vec<_> = (0..4)
            .map(|_| {
                let l = l.clone();
                thread::spawn(move || {
                    for _ in 0..20000 {
                        *l.borrow_mut() += 1;
                        let _ = *l.borrow();
                    }
                })
            })
            .collect();
        for h in hs {
            h.join().unwrap();
        }
        assert_eq!(*l.borrow(), 80000);
    }
}
