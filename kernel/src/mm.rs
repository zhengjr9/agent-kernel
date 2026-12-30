//! 物理页帧分配器：按 PVH 内存表找出全部可用内存，用位图记录每个 4 KiB 页帧是否空闲。
//!
//! - 位图一位一页（1 = 已占用），放在内核堆上（64 GiB 内存也只要 2 MiB）；
//! - 开机时整张表先全部置为占用，再把内存表里类型 1（可用）的区间向内取整到页、置为空闲，
//!   然后把低 1 MiB（BIOS 数据区、PVH 启动信息、ACPI RSDP 所在的区域）、内核映像
//!   `[__kernel_start, __kernel_end)` 和启动信息所在的页重新标为占用；
//! - 分配从高地址往低地址找（`hint` 记住上次停下的位置），这样低处的大块连续内存
//!   （L2 沙箱的模板窗口 128–224 MiB）在开机初期总是空着，沙箱可以用 [`reserve`] 整段拿走；
//! - 单核、内核态不开中断，锁只是给以后的 SMP 留的（自旋锁，不可重入）。
use crate::pvh::Region;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

pub const PAGE: u64 = 4096;

extern "C" {
    static __kernel_start: u8;
    static __kernel_end: u8;
}

struct Frames {
    /// 一位一页，1 = 占用
    bits: Vec<u64>,
    /// 管理的页帧数（最高可用地址 / 4 KiB）
    frames: u64,
    /// 下一次从这里往下找
    hint: u64,
}

static LOCK: AtomicBool = AtomicBool::new(false);
static mut FRAMES: Frames = Frames {
    bits: Vec::new(),
    frames: 0,
    hint: 0,
};
/// 可用内存的总页数、当前空闲页数
static TOTAL: AtomicU64 = AtomicU64::new(0);
static FREE: AtomicU64 = AtomicU64::new(0);
/// 最高的可用物理地址（页表要把它以下的全部映射上）
static TOP: AtomicU64 = AtomicU64::new(0);

/// 关中断的自旋锁：堆在自己的锁里（关着中断）扩展时会来要页，持锁的线程不能在本 CPU 上被抢占。
struct Guard(bool);
fn lock() -> Guard {
    let irq = crate::sync::irq_save();
    while LOCK
        .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        core::hint::spin_loop();
    }
    Guard(irq)
}
impl Drop for Guard {
    fn drop(&mut self) {
        LOCK.store(false, Ordering::Release);
        crate::sync::irq_restore(self.0);
    }
}

fn frames() -> &'static mut Frames {
    unsafe { &mut *core::ptr::addr_of_mut!(FRAMES) }
}

impl Frames {
    fn used(&self, f: u64) -> bool {
        self.bits[(f / 64) as usize] & (1 << (f % 64)) != 0
    }
    fn set(&mut self, f: u64, used: bool) {
        let w = &mut self.bits[(f / 64) as usize];
        if used {
            *w |= 1 << (f % 64);
        } else {
            *w &= !(1 << (f % 64));
        }
    }
}

pub fn kernel_image() -> (u64, u64) {
    (
        core::ptr::addr_of!(__kernel_start) as u64,
        core::ptr::addr_of!(__kernel_end) as u64,
    )
}

/// 用内存表初始化。`extra` 是另外要保留的物理区间（启动信息等）。
pub fn init(regions: &[Region], extra: &[(u64, u64)]) {
    let _g = lock();
    let top = regions
        .iter()
        .filter(|r| r.kind == 1)
        .map(|r| r.addr + r.size)
        .max()
        .unwrap_or(0)
        // 512 GiB 以上不管（页表只映射第一个 PML4 项，见 paging.rs）
        .min(512 << 30);
    let n = top / PAGE;
    let fr = frames();
    fr.bits = vec![u64::MAX; n.div_ceil(64) as usize];
    fr.frames = n;
    fr.hint = n;
    let mut free = 0;
    for r in regions.iter().filter(|r| r.kind == 1) {
        let s = r.addr.div_ceil(PAGE);
        let e = ((r.addr + r.size) / PAGE).min(n);
        for f in s..e {
            if fr.used(f) {
                fr.set(f, false);
                free += 1;
            }
        }
    }
    let (ks, ke) = kernel_image();
    let mut reserve = vec![(0, 1 << 20), (ks, ke)];
    reserve.extend_from_slice(extra);
    for (s, e) in reserve {
        for f in (s / PAGE)..e.div_ceil(PAGE).min(n) {
            if !fr.used(f) {
                fr.set(f, true);
                free -= 1;
            }
        }
    }
    TOTAL.store(free, Ordering::Relaxed);
    FREE.store(free, Ordering::Relaxed);
    TOP.store(top, Ordering::Relaxed);
}

/// 分配一页（不清零），返回物理地址；内存用完时返回 None。
pub fn alloc() -> Option<u64> {
    alloc_in(u64::MAX)
}

/// 在 `limit` 以下分配一页并清零：建内核页表时还在启动页表上，只有前 1 GiB 可以访问。
pub fn alloc_low_zeroed(limit: u64) -> Option<u64> {
    let pa = alloc_in(limit / PAGE)?;
    unsafe { core::ptr::write_bytes(pa as *mut u8, 0, PAGE as usize) };
    Some(pa)
}

fn alloc_in(limit: u64) -> Option<u64> {
    let _g = lock();
    let fr = frames();
    if limit < fr.frames {
        let saved = fr.hint;
        fr.hint = limit;
        let r = alloc_locked(fr, limit);
        fr.hint = saved;
        return r;
    }
    alloc_locked(fr, fr.frames)
}

fn alloc_locked(fr: &mut Frames, end: u64) -> Option<u64> {
    if fr.frames == 0 {
        return None;
    }
    // 从 hint 往下找，找不到再从顶上绕一圈
    for pass in 0..2 {
        let (lo, hi) = if pass == 0 {
            (0, fr.hint.min(end))
        } else {
            (fr.hint.min(end), end)
        };
        let mut f = hi;
        while f > lo {
            let i = f - 1;
            let w = i / 64;
            // 整个字都占满了就一次跳过这个字剩下的页
            if fr.bits[w as usize] == u64::MAX {
                f = (w * 64).max(lo);
                continue;
            }
            if !fr.used(i) {
                fr.set(i, true);
                fr.hint = i;
                FREE.fetch_sub(1, Ordering::Relaxed);
                return Some(i * PAGE);
            }
            f = i;
        }
    }
    None
}

/// 给用户程序的页留出的余量：空闲页少于这么多时用户页分配失败（回收、OOM 由调用方处理），
/// 内核自己（页表、堆扩展、设备缓冲区）还有页可用
pub fn user_reserve() -> u64 {
    (TOTAL.load(Ordering::Relaxed) / 64).max(2048)
}

/// 给用户程序分配一页（不清零）：空闲页不到 [`user_reserve`] 时返回 None
pub fn alloc_user() -> Option<u64> {
    if FREE.load(Ordering::Relaxed) <= user_reserve() {
        return None;
    }
    alloc()
}

/// 给用户程序分配一页并清零（见 [`alloc_user`]）
pub fn alloc_user_zeroed() -> Option<u64> {
    let pa = alloc_user()?;
    unsafe { core::ptr::write_bytes(pa as *mut u8, 0, PAGE as usize) };
    Some(pa)
}

/// 空闲的页数
pub fn free_pages() -> u64 {
    FREE.load(Ordering::Relaxed)
}

/// 可用内存的总页数
pub fn total_pages() -> u64 {
    TOTAL.load(Ordering::Relaxed)
}

/// 分配一页并清零。
pub fn alloc_zeroed() -> Option<u64> {
    let pa = alloc()?;
    unsafe { core::ptr::write_bytes(pa as *mut u8, 0, PAGE as usize) };
    Some(pa)
}

/// 分配 `n` 页物理上连续的内存（从高往低找），返回起始地址。给堆扩展用。
pub fn alloc_contig(n: u64) -> Option<u64> {
    if n == 0 {
        return None;
    }
    let _g = lock();
    let fr = frames();
    let mut run = 0;
    let mut f = fr.frames;
    while f > 0 {
        f -= 1;
        if fr.used(f) {
            run = 0;
            continue;
        }
        run += 1;
        if run == n {
            for g in f..f + n {
                fr.set(g, true);
            }
            FREE.fetch_sub(n, Ordering::Relaxed);
            return Some(f * PAGE);
        }
    }
    None
}

// ------------------------------------------------------------------ 共享页的引用计数（写时复制的 fork、MAP_SHARED）
//
// 大多数页只有一个主人，不记；被两个以上的页表项（或者页缓存）同时引用的页才在这张表里记引用数。
// [`share`] 加一个引用（第一次共享时从 1 记成 2），[`free`] 先减引用，减到只剩一个才真正释放。
// 表自己有锁（关中断的自旋锁），和帧位图的锁分开：表扩展时堆可能要来帧分配器要页。

static RLOCK: AtomicBool = AtomicBool::new(false);
static mut REFS: alloc::collections::BTreeMap<u64, u32> = alloc::collections::BTreeMap::new();
/// 正在被共享的页数（自检、`/proc/meminfo` 用）
static SHARED: AtomicU64 = AtomicU64::new(0);

struct RGuard(bool);
fn rlock() -> RGuard {
    let irq = crate::sync::irq_save();
    while RLOCK
        .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        core::hint::spin_loop();
    }
    RGuard(irq)
}
impl Drop for RGuard {
    fn drop(&mut self) {
        RLOCK.store(false, Ordering::Release);
        crate::sync::irq_restore(self.0);
    }
}

fn refs_map() -> &'static mut alloc::collections::BTreeMap<u64, u32> {
    unsafe { &mut *core::ptr::addr_of_mut!(REFS) }
}

/// 给一页多加一个引用（fork 时父子两个页表项指向同一页、页缓存和映射共用一页）。
pub fn share(pa: u64) {
    let _g = rlock();
    let e = refs_map().entry(pa & !(PAGE - 1)).or_insert(1);
    if *e == 1 {
        SHARED.fetch_add(1, Ordering::Relaxed);
    }
    *e += 1;
}

/// 这一页现在有几个引用（没共享的页是 1）。
pub fn refs(pa: u64) -> u32 {
    let _g = rlock();
    refs_map().get(&(pa & !(PAGE - 1))).copied().unwrap_or(1)
}

/// 正在被共享的页数。
pub fn shared_pages() -> u64 {
    SHARED.load(Ordering::Relaxed)
}

/// 共享的页去掉一个引用：还有别的引用时返回 true（页不能释放）。
fn unshare(pa: u64) -> bool {
    let _g = rlock();
    let m = refs_map();
    match m.get_mut(&pa) {
        Some(n) => {
            *n -= 1;
            if *n <= 1 {
                m.remove(&pa);
                SHARED.fetch_sub(1, Ordering::Relaxed);
            }
            true
        }
        None => false,
    }
}

/// 机器检查报了坏的页（[`poison`]）：不再分配出去。固定大小的表（机器检查里、拿着帧分配器的锁时
/// 都不能用堆：堆扩展时要来这里要页）
const MAX_POISONED: usize = 256;
static mut POISONED: [u64; MAX_POISONED] = [0; MAX_POISONED];
static NPOISONED: AtomicU64 = AtomicU64::new(0);

fn poison_list() -> &'static [u64] {
    let n = (NPOISONED.load(Ordering::Relaxed) as usize).min(MAX_POISONED);
    unsafe { &(&*core::ptr::addr_of!(POISONED))[..n] }
}

/// 机器检查（用户态的可恢复错误，SRAR / SRAO，银行里有地址）报了一页内存坏了：空着的话马上拿走，
/// 用着的话等最后一个引用放掉（用它的进程被杀）时不放回空闲的页里。返回是不是第一次报这一页。
pub fn poison(pa: u64) -> bool {
    let pa = pa & !(PAGE - 1);
    let _g = lock();
    if poison_list().contains(&pa) {
        return false;
    }
    let n = NPOISONED.load(Ordering::Relaxed) as usize;
    if n >= MAX_POISONED {
        return false;
    }
    unsafe { (*core::ptr::addr_of_mut!(POISONED))[n] = pa };
    NPOISONED.store(n as u64 + 1, Ordering::Relaxed);
    let fr = frames();
    let f = pa / PAGE;
    if f < fr.frames && !fr.used(f) {
        fr.set(f, true);
        FREE.fetch_sub(1, Ordering::Relaxed);
    }
    true
}

/// 这一页是不是被机器检查标成坏的
pub fn poisoned(pa: u64) -> bool {
    let _g = lock();
    poison_list().contains(&(pa & !(PAGE - 1)))
}

/// 标成坏的页数
pub fn poisoned_pages() -> u64 {
    NPOISONED.load(Ordering::Relaxed)
}

/// 释放一页。释放没分配过的页、或者不在管理范围里的地址时什么也不做（返回 false）。
/// 被共享的页（[`share`]）只去掉一个引用，最后一个引用放掉时才真正释放。坏的页（[`poison`]）不放回去。
pub fn free(pa: u64) -> bool {
    if pa % PAGE == 0 && unshare(pa) {
        return true;
    }
    let _g = lock();
    let fr = frames();
    let f = pa / PAGE;
    if pa % PAGE != 0 || f >= fr.frames || !fr.used(f) {
        return false;
    }
    if NPOISONED.load(Ordering::Relaxed) > 0 && poison_list().contains(&pa) {
        return true;
    }
    fr.set(f, false);
    FREE.fetch_add(1, Ordering::Relaxed);
    if f > fr.hint {
        fr.hint = f + 1;
    }
    true
}

/// 把一整段物理内存拿走（必须全部空闲），L2 沙箱的模板和私有页池用。
pub fn reserve(base: u64, size: u64) -> bool {
    let _g = lock();
    let fr = frames();
    let (s, e) = (base / PAGE, (base + size).div_ceil(PAGE));
    if e > fr.frames || (s..e).any(|f| fr.used(f)) {
        return false;
    }
    for f in s..e {
        fr.set(f, true);
    }
    FREE.fetch_sub(e - s, Ordering::Relaxed);
    true
}

/// 这一页现在是否空闲（自检用）。
pub fn is_free(pa: u64) -> bool {
    let _g = lock();
    let fr = frames();
    let f = pa / PAGE;
    f < fr.frames && !fr.used(f)
}

pub fn total_bytes() -> u64 {
    TOTAL.load(Ordering::Relaxed) * PAGE
}
pub fn free_bytes() -> u64 {
    FREE.load(Ordering::Relaxed) * PAGE
}
pub fn top() -> u64 {
    TOP.load(Ordering::Relaxed)
}
