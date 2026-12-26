//! 内核堆：有序空闲链表分配器，释放时与相邻块合并。
//!
//! 开机时只有内核映像里的一块静态区域（`ARENA`，32 MiB），帧分配器初始化以后（[`Heap::enable_growth`]）
//! 静态区域放不下时向帧分配器要一段物理连续的页（至少 2 MiB），挂到第二条空闲链表上，所以堆能用满整台虚拟机的内存。
//! 两条链表分开是为了 L2 沙箱：guest 是开机时内核映像的副本，只能看到 `[0, 64 MiB)`，
//! guest 里设了 [`Heap::arena_only`] 之后只用静态区域，不会碰到扩展出去的那些页。
//! 扩展出来的页不还给帧分配器（够用一次说明负载需要，下次还会用到）。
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
    /// 静态区域的空闲链表
    head: UnsafeCell<Free>,
    /// 扩展区域（帧分配器给的页）的空闲链表
    ext: UnsafeCell<Free>,
    used: AtomicUsize,
    /// 扩展出去的总字节数
    grown: AtomicUsize,
    grow: AtomicBool,
    arena_only: AtomicBool,
}

unsafe impl Sync for Heap {}

#[global_allocator]
pub static HEAP: Heap = Heap {
    lock: AtomicBool::new(false),
    head: UnsafeCell::new(Free {
        size: 0,
        next: ptr::null_mut(),
    }),
    ext: UnsafeCell::new(Free {
        size: 0,
        next: ptr::null_mut(),
    }),
    used: AtomicUsize::new(0),
    grown: AtomicUsize::new(0),
    grow: AtomicBool::new(false),
    arena_only: AtomicBool::new(false),
};

/// 每次至少向帧分配器要这么多
const GROW_MIN: usize = 2 << 20;

fn arena_range() -> (usize, usize) {
    let b = ptr::addr_of!(ARENA) as usize;
    (b, b + HEAP_SIZE)
}

fn round(n: usize) -> usize {
    n.max(UNIT).div_ceil(UNIT) * UNIT
}

impl Heap {
    pub fn init(&self) {
        unsafe {
            let base = ptr::addr_of_mut!(ARENA) as usize;
            self.add_free(self.head.get(), base, HEAP_SIZE);
        }
    }

    /// 帧分配器就绪后调用：之后静态区域不够时从帧分配器扩展。
    pub fn enable_growth(&self) {
        self.grow.store(true, Ordering::Relaxed);
    }

    /// L2 guest 里调用：只用静态区域（guest 看不到扩展出去的页）。
    pub fn arena_only(&self) {
        self.arena_only.store(true, Ordering::Relaxed);
    }

    pub fn used(&self) -> usize {
        self.used.load(Ordering::Relaxed)
    }

    /// 堆的总容量（静态区域 + 扩展出去的）
    pub fn capacity(&self) -> usize {
        HEAP_SIZE + self.grown.load(Ordering::Relaxed)
    }

    pub fn grown(&self) -> usize {
        self.grown.load(Ordering::Relaxed)
    }

    /// 在一条链表上首次适配；找到就摘下来返回地址。
    unsafe fn take(&self, head: *mut Free, size: usize, align: usize) -> *mut u8 {
        let mut prev = head;
        while !(*prev).next.is_null() {
            let cur = (*prev).next;
            let start = cur as usize;
            let end = start + (*cur).size;
            let a = (start + align - 1) & !(align - 1);
            if a + size <= end {
                (*prev).next = (*cur).next;
                if a > start {
                    self.add_free(head, start, a - start);
                }
                if a + size < end {
                    self.add_free(head, a + size, end - a - size);
                }
                return a as *mut u8;
            }
            prev = cur;
        }
        ptr::null_mut()
    }

    /// 关中断再拿锁：中断处理函数（和被抢占的线程）不会在本 CPU 上和持锁者抢同一把锁。
    /// 扩展堆时在锁里向帧分配器要页，帧分配器的锁同样关中断。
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
    unsafe fn add_free(&self, head: *mut Free, addr: usize, size: usize) {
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
        let mut out = self.take(self.head.get(), size, align);
        if out.is_null() && !self.arena_only.load(Ordering::Relaxed) {
            out = self.take(self.ext.get(), size, align);
            if out.is_null() && self.grow.load(Ordering::Relaxed) {
                // 向帧分配器要一段物理连续的页（恒等映射，物理地址就是虚拟地址）
                let want = (size + align).max(GROW_MIN).div_ceil(4096);
                if let Some(pa) = crate::mm::alloc_contig(want as u64) {
                    self.grown.fetch_add(want * 4096, Ordering::Relaxed);
                    self.add_free(self.ext.get(), pa as usize, want * 4096);
                    out = self.take(self.ext.get(), size, align);
                }
            }
        }
        if !out.is_null() {
            self.used.fetch_add(size, Ordering::Relaxed);
        }
        self.unlock(irq);
        out
    }

    unsafe fn dealloc(&self, p: *mut u8, layout: Layout) {
        let size = round(layout.size());
        let irq = self.lock();
        let (a, b) = arena_range();
        let head = if (p as usize) >= a && (p as usize) < b {
            self.head.get()
        } else {
            self.ext.get()
        };
        self.add_free(head, p as usize, size);
        self.used.fetch_sub(size, Ordering::Relaxed);
        self.unlock(irq);
    }
}
