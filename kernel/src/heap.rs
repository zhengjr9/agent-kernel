//! 内核堆：静态区域上的有序空闲链表分配器，释放时与相邻块合并。
use core::alloc::{GlobalAlloc, Layout};
use core::cell::UnsafeCell;
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

pub const HEAP_SIZE: usize = 32 * 1024 * 1024;
const UNIT: usize = 16;

#[repr(C, align(4096))]
struct Arena([u8; HEAP_SIZE]);
static mut ARENA: Arena = Arena([0; HEAP_SIZE]);

#[repr(C)]
struct Free {
    size: usize,
    next: *mut Free,
}

pub struct Heap {
    lock: AtomicBool,
    head: UnsafeCell<Free>,
    used: AtomicUsize,
}

unsafe impl Sync for Heap {}

#[global_allocator]
pub static HEAP: Heap = Heap {
    lock: AtomicBool::new(false),
    head: UnsafeCell::new(Free {
        size: 0,
        next: ptr::null_mut(),
    }),
    used: AtomicUsize::new(0),
};

fn round(n: usize) -> usize {
    n.max(UNIT).div_ceil(UNIT) * UNIT
}

impl Heap {
    pub fn init(&self) {
        unsafe {
            let base = ptr::addr_of_mut!(ARENA) as usize;
            self.add_free(base, HEAP_SIZE);
        }
    }

    pub fn used(&self) -> usize {
        self.used.load(Ordering::Relaxed)
    }

    /// 关中断再拿锁：中断处理函数（和被抢占的线程）不会在本 CPU 上和持锁者抢同一把锁。
    fn lock(&self) -> bool {
        let irq = crate::sync::irq_save();
        while self
            .lock
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            core::hint::spin_loop();
        }
        irq
    }
    fn unlock(&self, irq: bool) {
        self.lock.store(false, Ordering::Release);
        crate::sync::irq_restore(irq);
    }

    /// 按地址顺序插入空闲块，并与前后相邻块合并。
    unsafe fn add_free(&self, addr: usize, size: usize) {
        let head = self.head.get();
        let mut prev = head;
        while !(*prev).next.is_null() && ((*prev).next as usize) < addr {
            prev = (*prev).next;
        }
        let next = (*prev).next;
        let node = addr as *mut Free;
        (*node).size = size;
        (*node).next = next;
        if !next.is_null() && addr + size == next as usize {
            (*node).size += (*next).size;
            (*node).next = (*next).next;
        }
        if prev != head && prev as usize + (*prev).size == addr {
            (*prev).size += (*node).size;
            (*prev).next = (*node).next;
        } else {
            (*prev).next = node;
        }
    }
}

unsafe impl GlobalAlloc for Heap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let size = round(layout.size());
        let align = layout.align().max(UNIT);
        let irq = self.lock();
        let mut prev = self.head.get();
        let mut out = ptr::null_mut();
        while !(*prev).next.is_null() {
            let cur = (*prev).next;
            let start = cur as usize;
            let end = start + (*cur).size;
            let a = (start + align - 1) & !(align - 1);
            if a + size <= end {
                (*prev).next = (*cur).next;
                if a > start {
                    self.add_free(start, a - start);
                }
                if a + size < end {
                    self.add_free(a + size, end - a - size);
                }
                self.used.fetch_add(size, Ordering::Relaxed);
                out = a as *mut u8;
                break;
            }
            prev = cur;
        }
        self.unlock(irq);
        out
    }

    unsafe fn dealloc(&self, p: *mut u8, layout: Layout) {
        let size = round(layout.size());
        let irq = self.lock();
        self.add_free(p as usize, size);
        self.used.fetch_sub(size, Ordering::Relaxed);
        self.unlock(irq);
    }
}
