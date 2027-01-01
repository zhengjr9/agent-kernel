//! 交换区：节点上的一块 virtio-blk 盘（第一个 4 KiB 页的开头是 `AKSWAP01`，相当于 `mkswap` 写的签名），
//! 按 4 KiB 一个“槽”管理。冷的匿名页（见 linuxswap.rs 的回收）写到一个槽里，页表项换成“交换项”
//! （不在内存里，`paging::swap_pte`），下次碰到时缺页读回来。
//!
//! - 槽的引用数：fork 以后父子的页表项指着同一个槽（写时复制的页先读回来再复制），引用数是 u16，
//!   放掉最后一个引用时槽才空出来；
//! - 槽 0 是签名，不用；
//! - 盘的读写用自己的睡眠锁（等设备时不占 CPU）；槽表用关中断的自旋锁（释放地址空间时也要放槽）；
//! - 交换区的内容只在这次开机里有意义：开机时整个当成空的（签名留着）。
//!
//! - 槽记在换出它的 Pod 头上（和 Linux 的 memcg 一样按槽算，fork 以后多出来的引用不多算）：
//!   Pod 的交换区份额（LimitedSwap）比的是 [`charged`]。
//!
//! - 写回中的槽（[`wb_begin`]）：换出的一方把页表项换成交换项、击落 TLB 以后，放开 Pod 锁再写盘；
//!   写完之前槽的内容还在原来的物理页里（登记在 [`WB`]），这时缺页读这个槽直接从那一页复制，不读盘。
//!   写回的一方自己拿着槽的一个引用，写完才放（槽不会在写的时候空出来、换给别的页）。写失败的槽一直
//!   留在内存里（读它照样从那一页复制），最后一个引用放掉时那一页才还回去。
//!
//! `/proc/vmstat` 的 `pswpin` / `pswpout` 是这里的计数。
use crate::sync::SpinLock;
use crate::virtio_blk::VirtioBlk;
use ak_proto::akfs::BlockDev;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

/// 交换区盘的签名（第 0 页的开头）
pub const MAGIC: &[u8; 8] = b"AKSWAP01";
const PAGE: usize = 4096;
const SECTORS_PER_PAGE: u64 = (PAGE / 512) as u64;

struct Slots {
    /// 每个槽的引用数（0 是空的）
    refs: Vec<u16>,
    /// 每个槽记在谁头上（[`new_owner`] 给的号，0 是没人）
    owner: Vec<u32>,
    /// 每个主人占着几个槽
    charged: alloc::collections::BTreeMap<u32, u64>,
    free: u64,
    /// 下一次从哪里开始找
    hint: usize,
}

static SLOTS: SpinLock<Slots> = SpinLock::new(Slots {
    refs: Vec::new(),
    owner: Vec::new(),
    charged: alloc::collections::BTreeMap::new(),
    free: 0,
    hint: 1,
});
static IO: crate::sched::Mutex = crate::sched::Mutex::new();
/// 写回中（或者写失败了）的槽 → (还存着内容的物理页, 写失败了)
static WB: SpinLock<alloc::collections::BTreeMap<u64, (u64, bool)>> =
    SpinLock::new(alloc::collections::BTreeMap::new());
/// 登记成写回中（放开别的 Pod 的锁再写盘）的页数、读写回中的槽时直接从内存复制的次数（统计）
pub static WB_PAGES: AtomicU64 = AtomicU64::new(0);
pub static WB_HITS: AtomicU64 = AtomicU64::new(0);
static mut DEV: Option<VirtioBlk> = None;
static TOTAL: AtomicU64 = AtomicU64::new(0);
/// 换出、换入的页数（`/proc/vmstat` 的 pswpout / pswpin）
pub static OUT: AtomicU64 = AtomicU64::new(0);
pub static IN: AtomicU64 = AtomicU64::new(0);

/// 这块盘是不是交换区（第 0 页开头是签名）
pub fn is_swap(b: &mut VirtioBlk) -> bool {
    let mut buf = vec![0u8; 512];
    b.read(0, &mut buf).is_ok() && &buf[..8] == MAGIC
}

/// 用这块盘做交换区，返回槽数（不算签名那一页）
pub fn init(b: VirtioBlk) -> u64 {
    let slots = b.sectors / SECTORS_PER_PAGE;
    if slots < 2 {
        return 0;
    }
    unsafe { *core::ptr::addr_of_mut!(DEV) = Some(b) };
    let mut s = SLOTS.lock();
    s.refs = vec![0; slots as usize];
    s.owner = vec![0; slots as usize];
    // 槽 0 是签名
    s.refs[0] = u16::MAX;
    s.free = slots - 1;
    TOTAL.store(slots - 1, Ordering::Relaxed);
    slots - 1
}

pub fn enabled() -> bool {
    TOTAL.load(Ordering::Relaxed) > 0
}

/// 交换区一共多少页
pub fn total_pages() -> u64 {
    TOTAL.load(Ordering::Relaxed)
}

/// 还空着的页
pub fn free_pages() -> u64 {
    if !enabled() {
        return 0;
    }
    SLOTS.lock().free
}

static NEXT_OWNER: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(1);

/// 新的主人号（每个 Pod 一个）
pub fn new_owner() -> u32 {
    NEXT_OWNER.fetch_add(1, Ordering::Relaxed)
}

/// 每个主人（Pod）开始以来换出去的页数（累计，不随换入减少）：节点按 Pod 报告回收的多少
/// （`memory.pressure` Hook，见 ak-agent 的 podmem.rs）
static OUTS: SpinLock<alloc::collections::BTreeMap<u32, u64>> =
    SpinLock::new(alloc::collections::BTreeMap::new());

/// `owner` 开始以来换出去的页数
pub fn outs(owner: u32) -> u64 {
    OUTS.lock().get(&owner).copied().unwrap_or(0)
}

/// 主人（Pod）结束：不再记它换出的页数
pub fn forget(owner: u32) {
    OUTS.lock().remove(&owner);
}

/// 记在 `owner` 头上的槽数
pub fn charged(owner: u32) -> u64 {
    if !enabled() {
        return 0;
    }
    SLOTS.lock().charged.get(&owner).copied().unwrap_or(0)
}

/// 拿一个空槽，记在 `owner` 头上
pub fn alloc(owner: u32) -> Option<u64> {
    if !enabled() {
        return None;
    }
    let mut s = SLOTS.lock();
    if s.free == 0 {
        return None;
    }
    let n = s.refs.len();
    let start = s.hint.clamp(1, n - 1);
    for k in 0..n - 1 {
        let i = 1 + (start - 1 + k) % (n - 1);
        if s.refs[i] == 0 {
            s.refs[i] = 1;
            s.owner[i] = owner;
            *s.charged.entry(owner).or_insert(0) += 1;
            s.free -= 1;
            s.hint = i + 1;
            drop(s);
            *OUTS.lock().entry(owner).or_insert(0) += 1;
            return Some(i as u64);
        }
    }
    None
}

/// 槽多一个引用（fork：子进程的页表项也指着它）。引用数满了返回 false（调用方先把页读回来）。
pub fn dup(slot: u64) -> bool {
    let mut s = SLOTS.lock();
    match s.refs.get_mut(slot as usize) {
        Some(r) if *r > 0 && *r < u16::MAX - 1 => {
            *r += 1;
            true
        }
        _ => false,
    }
}

/// 槽的引用数
pub fn refs(slot: u64) -> u16 {
    SLOTS.lock().refs.get(slot as usize).copied().unwrap_or(0)
}

/// 放掉槽的一个引用，最后一个放掉时槽空出来（写失败、内容还在内存里的那一页也还回去）
pub fn put(slot: u64) {
    let mut s = SLOTS.lock();
    let i = slot as usize;
    if i == 0 || i >= s.refs.len() || s.refs[i] == 0 {
        return;
    }
    s.refs[i] -= 1;
    if s.refs[i] == 0 {
        // 写回的一方拿着一个引用直到写完，所以这时还在表里的只能是写失败的（放开锁再还那一页）
        let kept = WB.lock().remove(&slot);
        let o = core::mem::take(&mut s.owner[i]);
        if let Some(c) = s.charged.get_mut(&o) {
            *c -= 1;
            if *c == 0 {
                s.charged.remove(&o);
            }
        }
        s.free += 1;
        if i < s.hint {
            s.hint = i;
        }
        drop(s);
        if let Some((pa, _)) = kept {
            crate::mm::free(pa);
        }
    }
}

fn dev() -> &'static mut VirtioBlk {
    unsafe {
        (*core::ptr::addr_of_mut!(DEV))
            .as_mut()
            .expect("swap device")
    }
}

/// 把物理页 `pa` 的内容写进槽
pub fn write(slot: u64, pa: u64) -> Result<(), ()> {
    let page = unsafe { core::slice::from_raw_parts(pa as *const u8, PAGE) };
    IO.lock();
    let r = dev().write(slot * SECTORS_PER_PAGE, page);
    IO.unlock();
    if r.is_err() {
        crate::println!("[swap] write of slot {slot} failed: {}", r.unwrap_err());
        return Err(());
    }
    OUT.fetch_add(1, Ordering::Relaxed);
    Ok(())
}

/// 一次写好几页：`slots` 是连着的槽时合成一个请求（最多 16 页），否则一页一页地写
pub fn write_many(pages: &[(u64, u64)]) -> Result<(), ()> {
    let mut i = 0;
    while i < pages.len() {
        let mut j = i + 1;
        while j < pages.len() && j - i < 16 && pages[j].0 == pages[j - 1].0 + 1 {
            j += 1;
        }
        if j - i == 1 {
            write(pages[i].0, pages[i].1)?;
        } else {
            let mut buf = Vec::with_capacity((j - i) * PAGE);
            for &(_, pa) in &pages[i..j] {
                buf.extend_from_slice(unsafe {
                    core::slice::from_raw_parts(pa as *const u8, PAGE)
                });
            }
            IO.lock();
            let r = dev().write(pages[i].0 * SECTORS_PER_PAGE, &buf);
            IO.unlock();
            if let Err(e) = r {
                crate::println!("[swap] write of slots {}.. failed: {e}", pages[i].0);
                return Err(());
            }
            OUT.fetch_add((j - i) as u64, Ordering::Relaxed);
        }
        i = j;
    }
    Ok(())
}

/// 开始写回：槽的内容在物理页 `pa` 里，写盘之前（调用方放开 Pod 锁写的时候）读这个槽从 `pa` 复制。
/// 写回的一方多拿槽的一个引用（[`wb_end`] 之后由它放）；引用数满了返回 false（调用方当场写）。
pub fn wb_begin(slot: u64, pa: u64) -> bool {
    if !dup(slot) {
        return false;
    }
    WB.lock().insert(slot, (pa, false));
    WB_PAGES.fetch_add(1, Ordering::Relaxed);
    true
}

/// 写回结束：写好了的槽从表里拿掉（返回 true，调用方放掉物理页）；写失败的留着（内容只在内存里，
/// 返回 false，那一页的一个引用归表，槽空出来时还回去）。之后调用方放掉写回时拿的槽的引用。
pub fn wb_end(slot: u64, ok: bool) -> bool {
    let mut w = WB.lock();
    if ok {
        w.remove(&slot);
        true
    } else {
        if let Some(e) = w.get_mut(&slot) {
            e.1 = true;
        }
        false
    }
}

/// 把槽的内容读进物理页 `pa`（写回中的槽直接从内存复制）
pub fn read(slot: u64, pa: u64) -> Result<(), ()> {
    let page = unsafe { core::slice::from_raw_parts_mut(pa as *mut u8, PAGE) };
    {
        let w = WB.lock();
        if let Some(&(src, _)) = w.get(&slot) {
            page.copy_from_slice(unsafe { core::slice::from_raw_parts(src as *const u8, PAGE) });
            drop(w);
            IN.fetch_add(1, Ordering::Relaxed);
            WB_HITS.fetch_add(1, Ordering::Relaxed);
            return Ok(());
        }
    }
    IO.lock();
    let r = dev().read(slot * SECTORS_PER_PAGE, page);
    IO.unlock();
    if let Err(e) = r {
        crate::println!("[swap] read of slot {slot} failed: {e}");
        return Err(());
    }
    IN.fetch_add(1, Ordering::Relaxed);
    Ok(())
}
