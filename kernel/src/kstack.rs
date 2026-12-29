//! 带保护页的内核栈：内核线程的栈、AP 的中转栈和 IST 栈都从这里分。
//!
//! 以前线程栈是堆上的一块内存，栈溢出直接踩坏相邻的堆块（没有保护页：堆在恒等映射里，
//! 64 MiB 以上是 2 MiB 大页，没法单独拆掉一页）。现在每块栈占专门的虚拟地址区里的一个 512 KiB 槽：
//! 槽的上半部分（最多 256 KiB）映射从帧分配器拿的页，下面至少 256 KiB 不映射，栈溢出一定落在
//! 这段保护区里，变成缺页；缺页的帧压不上去，CPU 转成双重错误（IST1 上有栈，见 entry.rs），
//! 崩溃处理按 CR2 报“内核栈溢出”并写崩溃记录，
//! 而不是悄悄踩坏内存或者三重错误重启。
//!
//! 区间放在 PML4 第 0 项的 [`BASE`]（448 GiB）以上，在内核的 CR3 下按这个地址访问；进程的页表里
//! 没有第 0 项的内核映射，但有共用同一张 PDPT 的高半区别名（paging.rs），所以 AP 的中转栈和 IST 栈
//! 交给 CPU 的是别名地址（用户态陷入时 CPU 在进程的 CR3 下往上压帧），线程栈在进用户态的那一小段
//! 汇编里也按别名访问。恒等映射只到物理内存顶，内存超过 448 GiB 的机器上不用这个区间，
//! 退回到堆上的栈（没有保护页）。
//!
//! 映射建好后不再拆：线程退出时槽和它的页一起放回空闲表，下一个线程原样复用，
//! 所以不需要跨 CPU 的 TLB 击落；代价是这些页不还给帧分配器（和堆的扩展一样）。
use crate::sync::SpinLock;
use alloc::boxed::Box;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

/// 栈区的起点（448 GiB）和大小（64 GiB，13 万多个槽）
pub const BASE: u64 = 448 << 30;
pub const SIZE: u64 = 64 << 30;
/// 每个槽 512 KiB：上面最多 256 KiB 是栈，下面至少 256 KiB 是保护区
pub const SLOT: u64 = 512 << 10;
pub const MAX_STACK: usize = 256 << 10;
const PAGE: u64 = 4096;

struct Pool {
    /// 下一个没用过的槽
    next: u64,
    /// 退回来的槽：(槽号, 映射了多少页)
    free: Vec<(u64, u64)>,
}

static POOL: SpinLock<Pool> = SpinLock::new(Pool {
    next: 0,
    free: Vec::new(),
});
/// 用过的槽数（保护区判断用，只增不减）
static USED: AtomicU64 = AtomicU64::new(0);

/// 一块内核栈。`Drop` 时放回池子（带保护页的）或还给堆（退回的）。
pub enum Stack {
    Guarded { slot: u64, pages: u64 },
    Heap(Box<[u8]>),
}

impl Stack {
    /// 栈顶（16 字节对齐，栈往下长）
    pub fn top(&self) -> u64 {
        match self {
            Stack::Guarded { slot, .. } => BASE + (slot + 1) * SLOT,
            Stack::Heap(b) => (b.as_ptr() as u64 + b.len() as u64) & !15,
        }
    }
}

impl Drop for Stack {
    fn drop(&mut self) {
        if let Stack::Guarded { slot, pages } = *self {
            POOL.lock().free.push((slot, pages));
        }
    }
}

fn usable() -> bool {
    crate::mm::top() <= BASE
}

/// 分一块 `bytes` 大的栈（向上取整到页，最多 [`MAX_STACK`]）。
pub fn alloc(bytes: usize) -> Stack {
    let pages = (bytes.min(MAX_STACK) as u64).div_ceil(PAGE).max(1);
    if usable() {
        let mut p = POOL.lock();
        if let Some(i) = p.free.iter().position(|&(_, n)| n == pages) {
            let (slot, pages) = p.free.swap_remove(i);
            return Stack::Guarded { slot, pages };
        }
        if (p.next + 1) * SLOT <= SIZE {
            let slot = p.next;
            let top = BASE + (slot + 1) * SLOT;
            let mut ok = true;
            for i in 0..pages {
                let Some(pa) = crate::mm::alloc_zeroed() else {
                    ok = false;
                    break;
                };
                if !crate::paging::map_kernel_page(top - (i + 1) * PAGE, pa) {
                    crate::mm::free(pa);
                    ok = false;
                    break;
                }
            }
            // 映射了一半也算用掉这个槽（已经映射的页不拆），退到堆上
            p.next += 1;
            USED.store(p.next, Ordering::Release);
            if ok {
                return Stack::Guarded { slot, pages };
            }
        }
    }
    Stack::Heap(alloc::vec![0u8; bytes].into_boxed_slice())
}

/// 永不释放的栈（AP 的中转栈和 IST 栈），返回栈顶。
pub fn alloc_forever(bytes: usize) -> u64 {
    let s = alloc(bytes);
    let top = s.top();
    core::mem::forget(s);
    top
}

/// 一个地址是不是某块内核栈下面的保护区（缺页诊断用）。
pub fn in_guard(va: u64) -> bool {
    let used = USED.load(Ordering::Acquire);
    if !(BASE..BASE + used * SLOT).contains(&va) {
        return false;
    }
    // 槽内偏移在栈的部分以下就是保护区（每个槽至少一半是保护区；具体映射了多少页
    // 查页表，崩溃路径上不拿锁）
    crate::paging::kernel_translate(va).is_none()
}

/// 已经用掉的槽数（自检用）
pub fn slots_used() -> u64 {
    USED.load(Ordering::Acquire)
}
