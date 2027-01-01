//! Linux 程序的页回收、换出到交换区、内存上限按常驻内存算、节点内存不够时的 OOM killer、overcommit。
//!
//! - **老化（LRU）**：页表项里有 7 位“多久没被访问了”（`paging::AddressSpace::age`）：kswapd 每 500 ms
//!   扫一遍所有登记的 Pod 的地址空间，CPU 置过访问位（A）的页年龄归零、清掉 A 位，没访问过的年龄加一。
//!   回收时按“这一轮没访问过的在前、年龄大的在前”挑页，相当于按最近一次访问的时间排的 LRU
//!   （精度是一轮老化）。
//! - **能换出的页**：私有的匿名页（包括私有文件映射里写过、复制出来的页）：不是共享映射、不是借来的
//!   （fork 以后还共用的页、页缓存的页）、引用数是 1。换出时页表项换成交换项（`swap.rs` 的槽号），
//!   先 TLB 击落、再写盘、最后放掉物理页；下次碰到时缺页读回来（[`swap_in`]）。fork 以后父子的交换项
//!   指着同一个槽（槽有引用数），谁碰到谁读一份自己的。
//! - **私有文件映射的干净页**（页缓存里的页，借给了地址空间，见 linuxmm.rs）：不写交换区，直接拆掉映射，
//!   页缓存里没人用的页放掉，下次碰到时从文件重新读（[`reclaim_file`]）。
//! - **内存上限按常驻内存算**：`limits.memory` 比的是在内存里的页（加页表和页缓存），换出去的不算。
//!   Pod 要超出上限时先换出自己最冷的页（[`charge`]），换不出去（没有交换区、份额用完）才按 OOMKilled 结束。
//! - **每个 Pod 能用多少交换区**：和 Kubernetes 的 `LimitedSwap` 一样，只有 Burstable 的 Pod 能换出，
//!   份额是 `requests.memory / 节点内存 × 交换区大小`（没写 requests 时按 limits 算）；Guaranteed 和
//!   BestEffort 的 Pod 不换出。命令行 `swapbehavior=NoSwap` 时谁都不换出（交换区只给内核自己统计）。
//! - **节点的内存压力**：空闲页低于低水位时 kswapd 从所有能换出的 Pod 里换出最冷的页，直到高水位；
//!   缺页时帧分配器给不出页（只剩给内核留的余量，`mm::user_reserve`）时当场回收一批（直接回收），
//!   还不够就叫 OOM killer。
//! - **OOM killer**：在所有登记的 Pod 的进程里按 `常驻页 × 1000 / 总页数 + oom_score_adj` 挑分最高的
//!   （和 Linux 的 `oom_badness` 一样；-1000 的不杀）杀掉：1 号进程被挑中时整个容器以 OOMKilled（137）结束，
//!   别的进程收到 SIGKILL。`oom_score_adj` 开始时按 QoS 算（kubelet 的公式：Guaranteed -997、BestEffort 1000、
//!   Burstable `1000 - 1000 × requests.memory / 节点内存`，夹在 2..999），子进程继承，程序可以写
//!   `/proc/self/oom_score_adj` 调高（调低到 Pod 的初始值以下要 CAP_SYS_RESOURCE，这里不给）。
//!   被挑中的进程结束、内存放出来之前，别的要页的线程等着（最多 10 秒），不连着杀第二个。
//! - **overcommit**（命令行 `overcommit=0|1|2`、`overcommit_ratio=N`，`/proc/sys/vm/` 下能读到）：
//!   1 什么都答应；0（默认）和 Linux 的启发式一样，一次映射比“内存 + 交换区”还大时 ENOMEM；
//!   2 严格记账：所有 Pod 的承诺量（私有可写映射、共享匿名映射、brk、栈）加上这次的不能超过
//!   `交换区 + 内存 × ratio / 100`（`/proc/meminfo` 的 CommitLimit / Committed_AS）。
//!
//! Pod 的状态只在拿着它的 Pod 锁时碰：缺页的线程拿着自己 Pod 的锁回收自己的页；全节点的回收、OOM killer、
//! 承诺量统计和 kswapd 拿着登记表的锁（[`REG`]），别的 Pod 的锁只 try_lock，锁不上（正忙）的那一轮跳过
//! （OOM killer 看不全时等一会儿再挑）；都不拿大锁。登记表里只有用并发运行时的 Pod。
use super::{fatal, group_exit, pod, LProc, Mm, Pod, Sh};
use crate::paging::Candidate;
use crate::swap;
use ak_agent::ImageRun;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, AtomicU8, Ordering};

/// 登记表的锁：拿着它才能看登记表、碰别的 Pod（别的 Pod 的锁只能 try_lock，见 [`others`]）；
/// Pod 登记、注销（结束）也拿它，所以拿着它时看到的 Pod 都还活着。锁的顺序：自己的 Pod 锁 → 它 → 大锁。
static REG: crate::sched::Mutex = crate::sched::Mutex::new();
/// 登记的 Pod（`Sh` 的地址）；只在拿着 [`REG`] 时改和读
static mut PODS: Vec<usize> = Vec::new();
/// 正在因为 OOM 结束的进程：(Pod, pid, 开始的时刻)；只在拿着 [`REG`] 时改和读
static mut DYING: Option<(usize, u32, u64)> = None;
/// OOM killer 杀了几次（`/proc/vmstat` 的 oom_kill）
pub static OOM_KILLS: AtomicU64 = AtomicU64::new(0);
/// 回收换出的页、丢掉的文件页（`/proc/vmstat` 的 pgsteal_anon / pgsteal_file）
pub static STEAL_ANON: AtomicU64 = AtomicU64::new(0);
pub static STEAL_FILE: AtomicU64 = AtomicU64::new(0);
/// 跨 Pod 的回收、OOM 时别的 Pod 正忙（锁被占着）跳过了几次（统计）
pub static BUSY_SKIPS: AtomicU64 = AtomicU64::new(0);
/// 每个 Pod（交换区的主人号）被丢掉的干净文件页，累计（和换出的页一起是这个 Pod 被回收的多少）
static FILE_DROPS: crate::sync::SpinLock<BTreeMap<u32, u64>> =
    crate::sync::SpinLock::new(BTreeMap::new());

/// 这个 Pod 开始以来被回收的页数（换出的 + 丢掉的文件页）：节点按 Pod 报给 `memory.pressure` Hook
pub fn reclaimed(sh: Sh) -> u64 {
    let o = pod(sh).swap_owner;
    swap::outs(o) + FILE_DROPS.lock().get(&o).copied().unwrap_or(0)
}

/// 钉住 `[s, e)`（换上新的，旧的不再钉）：正在用的用户内存（系统调用正在读写的缓冲区、正在补的那一页），
/// 回收不碰它。记在 Pod 上（拿着 Pod 锁改；回收这个 Pod 的页的人也拿着它的锁）
pub fn pin(sh: Sh, m: *mut Mm, s: u64, e: u64) {
    pod(sh).pin = Some((m as usize, s, e));
}

pub fn unpin(sh: Sh) {
    pod(sh).pin = None;
}

/// 几个 Pod 钉住的用户内存（回收一批的时候一起看）
type Pins = Vec<(usize, u64, u64)>;

fn pinned(pins: &Pins, m: *mut Mm, va: u64) -> bool {
    pins.iter()
        .any(|&(a, s, e)| a == m as usize && va >= s && va < e)
}

/// 拿着登记表的锁、锁上（或者本来就拿着）的 Pod：跨 Pod 的回收、OOM、承诺量统计用。
/// `me` 是调用方自己拿着锁的 Pod（kswapd 没有）。别的 Pod 的锁只 try_lock：它的线程可能拿着自己的锁
/// 在等登记表或者大锁，等它会死锁；锁不上的跳过（`skipped`）。多容器 Pod 的几个容器共用一把锁。
struct Others {
    pods: Vec<Sh>,
    /// 这次锁上的（放的时候放开）
    taken: Vec<*const crate::rwsem::RwSem>,
    skipped: bool,
}

fn lock_of(sh: Sh) -> *const crate::rwsem::RwSem {
    unsafe { &*(*sh).lk }
}

fn others(me: Option<Sh>) -> Others {
    REG.lock();
    let mine = me.map(lock_of);
    let mut o = Others {
        pods: Vec::new(),
        taken: Vec::new(),
        skipped: false,
    };
    let all: Vec<Sh> = unsafe {
        (*core::ptr::addr_of!(PODS))
            .iter()
            .map(|&a| a as Sh)
            .collect()
    };
    for sh in all {
        let l = lock_of(sh);
        if Some(l) == mine || o.taken.contains(&l) || unsafe { (*l).try_lock() } {
            if Some(l) != mine && !o.taken.contains(&l) {
                o.taken.push(l);
            }
            o.pods.push(sh);
        } else {
            o.skipped = true;
            BUSY_SKIPS.fetch_add(1, Ordering::Relaxed);
        }
    }
    o
}

impl Drop for Others {
    fn drop(&mut self) {
        for &l in self.taken.iter().rev() {
            unsafe { (*l).unlock() };
        }
        REG.unlock();
    }
}

/// 等 OOM 的内存最多多久（毫秒），过了就把自己杀掉
const OOM_WAIT_MS: u64 = 10_000;
/// 一次回收多少页
const BATCH: u64 = 64;

/// Pod 开始跑（拿着它的 Pod 锁、不拿大锁）
pub fn register(sh: Sh) {
    REG.lock();
    unsafe { (*core::ptr::addr_of_mut!(PODS)).push(sh as usize) };
    REG.unlock();
}

/// Pod 结束（拿着它的 Pod 锁、不拿大锁）：之后谁也看不到它
pub fn unregister(sh: Sh) {
    REG.lock();
    unsafe {
        (*core::ptr::addr_of_mut!(PODS)).retain(|&a| a != sh as usize);
        if matches!(*core::ptr::addr_of!(DYING), Some((a, _, _)) if a == sh as usize) {
            *core::ptr::addr_of_mut!(DYING) = None;
        }
    }
    REG.unlock();
    let o = pod(sh).swap_owner;
    FILE_DROPS.lock().remove(&o);
    swap::forget(o);
}

/// 命令行的设置：`swapbehavior=`（0 LimitedSwap，1 NoSwap）、`overcommit=`、`overcommit_ratio=`
pub static NO_SWAP: AtomicU8 = AtomicU8::new(0);
pub static OVERCOMMIT: AtomicU8 = AtomicU8::new(0);
pub static OVERCOMMIT_RATIO: AtomicU64 = AtomicU64::new(50);

/// 等 OOM 的内存最多多久（毫秒），过了就把自己杀掉

/// 内核命令行：`swapbehavior=NoSwap|LimitedSwap`、`overcommit=0|1|2`、`overcommit_ratio=N`
pub fn configure(swapbehavior: Option<&str>, overcommit: Option<&str>, ratio: Option<&str>) {
    if swapbehavior.is_some_and(|b| b.eq_ignore_ascii_case("noswap")) {
        NO_SWAP.store(1, Ordering::Relaxed);
    }
    if let Some(m) = overcommit
        .and_then(|v| v.parse::<u8>().ok())
        .filter(|m| *m <= 2)
    {
        OVERCOMMIT.store(m, Ordering::Relaxed);
    }
    if let Some(r) = ratio
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|r| *r <= 1000)
    {
        OVERCOMMIT_RATIO.store(r, Ordering::Relaxed);
    }
}

fn node_bytes() -> u64 {
    crate::mm::total_bytes().max(1)
}

fn requests(img: &ImageRun, limit: u64) -> u64 {
    if img.mem_req > 0 {
        img.mem_req
    } else {
        limit
    }
}

/// 按 QoS 的 `oom_score_adj`（kubelet 的 `GetContainerOOMScoreAdjust`）
pub fn oom_base(img: &ImageRun) -> i32 {
    match img.qos.as_str() {
        "Guaranteed" => -997,
        "BestEffort" => 1000,
        "Burstable" => {
            let req = img.mem_req;
            let adj = 1000 - (1000 * req as u128 / node_bytes() as u128) as i64;
            adj.clamp(2, 999) as i32
        }
        // 老的控制面不发 QoS：按 Burstable 的下限，不偏向谁
        _ => 0,
    }
}

/// 这个 Pod 能用多少页交换区（LimitedSwap：只有 Burstable 的能用，按 requests.memory 占节点内存的比例分）
pub fn swap_limit(img: &ImageRun) -> u64 {
    if !swap::enabled() || NO_SWAP.load(Ordering::Relaxed) != 0 || img.qos != "Burstable" {
        return 0;
    }
    let req = requests(img, 0);
    (req as u128 * swap::total_pages() as u128 / node_bytes() as u128) as u64
}

/// Pod 占着的交换区槽（fork 以后父子共用的槽只算一次）
fn swapped(p: &Pod) -> u64 {
    swap::charged(p.swap_owner)
}

/// Pod 占着的交换区页数（`/proc/meminfo` 的 SwapTotal - SwapFree 用）
pub fn pod_swapped(sh: Sh) -> u64 {
    swapped(pod(sh))
}

/// Pod 还能换出多少页
fn room(p: &Pod) -> u64 {
    p.swap_limit
        .saturating_sub(swapped(p))
        .min(swap::free_pages())
}

/// 老化一个 Pod 的所有地址空间
fn age_pod(p: &mut Pod) {
    for m in &p.mms {
        unsafe { (**m).asp.age() };
    }
}

/// 一批要换出的页：(地址空间, 用户地址)
type Victim = (*mut Mm, u64);
/// 共用的页（fork 以后）→ 指着它的所有页表项
type Sharers = BTreeMap<u64, Vec<Victim>>;

/// 地址空间 → Pod 的交换区主人号；Pod 钉住的内存
fn owners_of(p: &Pod, out: &mut BTreeMap<usize, u32>, pins: &mut Pins) {
    for &m in &p.mms {
        out.insert(m as usize, p.swap_owner);
    }
    pins.extend(p.pin);
}

/// 候选页排序：这一轮没访问过的在前，年龄大的在前
fn order(c: &mut [(Candidate, *mut Mm)]) {
    c.sort_unstable_by_key(|(x, _)| (x.2, core::cmp::Reverse(x.0)));
}

/// 收集一个 Pod 能换出的页，共用的页记下所有指着它的页表项
fn collect(p: &Pod, out: &mut Vec<(Candidate, *mut Mm)>, sharers: &mut Sharers) {
    let mut c = Vec::new();
    for &m in &p.mms {
        c.clear();
        unsafe { (*m).asp.candidates(&mut c) };
        for x in &c {
            if x.4 {
                sharers.entry(x.3).or_default().push((m, x.1));
            }
        }
        out.extend(c.iter().map(|x| (*x, m)));
    }
}

/// 换出一批页：返回放出来的物理页数。fork 以后共用的页只有找齐了所有引用（都在 `sharers` 里，
/// 没有页缓存之类别的引用）时才换出：所有页表项指着同一个槽，槽的引用数和页表项一样多。
/// 最多换出 `limit` 页（共用的页一页占好几个候选，候选可以比 `limit` 多给）。
fn evict(
    victims: &[Victim],
    sharers: &Sharers,
    owners: &BTreeMap<usize, u32>,
    pins: &Pins,
    limit: u64,
    later: Option<&mut Later>,
) -> u64 {
    // 1. 页表项换成交换项：(槽, 物理页, [(地址空间, 地址, 原来的表项)], 交换区里已经是这份内容)
    let mut done: Vec<(u64, u64, Vec<(*mut Mm, u64, u64)>, bool)> = Vec::new();
    let mut seen = BTreeSet::new();
    for &(m, va) in victims {
        if done.len() as u64 >= limit {
            break;
        }
        if pinned(pins, m, va) {
            continue;
        }
        // PROT_NONE 的页没有 U 位（translate 不认），从表项里取地址
        let Some(pa) = (unsafe { (*m).asp.present_pa(va) }) else {
            continue;
        };
        if !seen.insert(pa) {
            continue;
        }
        let r = crate::mm::refs(pa);
        let group: Vec<Victim> = if r == 1 {
            alloc::vec![(m, va)]
        } else {
            match sharers.get(&pa) {
                Some(g)
                    if g.len() as u32 == r && !g.iter().any(|&(m2, v2)| pinned(pins, m2, v2)) =>
                {
                    g.clone()
                }
                _ => continue,
            }
        };
        // 交换缓存里没写过的页：指回原来的槽，不写盘
        if group.len() == 1 {
            if let Some(slot) = unsafe { (*m).asp.take_cached(va) } {
                match unsafe { (*m).asp.set_swap(va, slot) } {
                    Some(old) => done.push((slot, pa, alloc::vec![(m, va, old)], true)),
                    None => swap::put(slot),
                }
                continue;
            }
        }
        let Some(slot) = swap::alloc(owners.get(&(m as usize)).copied().unwrap_or(0)) else {
            break;
        };
        let mut ptes = Vec::new();
        for (i, &(m2, v2)) in group.iter().enumerate() {
            if i > 0 && !swap::dup(slot) {
                break;
            }
            match unsafe { (*m2).asp.set_swap(v2, slot) } {
                Some(old) => ptes.push((m2, v2, old)),
                None => {
                    if i > 0 {
                        swap::put(slot);
                    }
                }
            }
        }
        if ptes.len() != group.len() {
            // 没换齐（不该发生）：改回去
            for (m2, v2, old) in ptes {
                unsafe { (*m2).asp.unswap(v2, old) };
                swap::put(slot);
            }
            continue;
        }
        done.push((slot, pa, ptes, false));
    }
    if done.is_empty() {
        return 0;
    }
    // 2. TLB 击落：地址空间的线程可能正在别的 CPU 的用户态上跑
    let mut cr3s: Vec<u64> = done
        .iter()
        .flat_map(|d| d.2.iter().map(|x| unsafe { (*x.0).asp.cr3() }))
        .collect();
    cr3s.sort_unstable();
    cr3s.dedup();
    for c in cr3s {
        crate::process::shootdown(c);
    }
    // 3. 写盘（击落之后页不会再被改），4. 放掉物理页（每个页表项一个引用）。`later` 时写盘留给调用方
    //    放开别的 Pod 的锁以后做（[`finish`]）：先登记成写回中（读这个槽从内存复制）
    let n = done.len() as u64;
    if let Some(later) = later {
        let mut rest = Vec::new();
        for d in done {
            if !d.3 && swap::wb_begin(d.0, d.1) {
                later.push((d.0, d.1, d.2.len()));
            } else {
                rest.push(d);
            }
        }
        done = rest;
    }
    let pages: Vec<(u64, u64)> = done.iter().filter(|d| !d.3).map(|d| (d.0, d.1)).collect();
    if swap::write_many(&pages).is_err() {
        // 写不进去：页表项改回去，内容还在物理页里（指回交换缓存的槽的那些不用写，照样换出）
        let (clean, dirty): (Vec<_>, Vec<_>) = done.into_iter().partition(|d| d.3);
        for (slot, _, ptes, _) in dirty {
            for (m, va, old) in ptes {
                unsafe { (*m).asp.unswap(va, old) };
                swap::put(slot);
            }
        }
        done = clean;
    }
    for (_, pa, ptes, _) in &done {
        for _ in ptes {
            crate::mm::free(*pa);
        }
    }
    // 写盘失败改回去的那些不算（留给调用方写的照样算：调用方返回之前写完、放掉）
    let n = n - (pages.len() as u64 - done.iter().filter(|d| !d.3).count() as u64);
    STEAL_ANON.fetch_add(n, Ordering::Relaxed);
    n
}

/// 换出时留到放开别的 Pod 的锁以后再写盘的页：(槽, 物理页, 指着它的页表项数)
type Later = Vec<(u64, u64, usize)>;

/// 写 [`evict`] 留下的页（调用方不拿别的 Pod 的锁，也不拿大锁）：写好的放掉物理页；写失败的内容
/// 留在内存里（swap.rs 的写回表，读这个槽照样从那一页复制），不算丢页。最后放掉写回时拿的槽的引用。
fn finish(later: Later) {
    if later.is_empty() {
        return;
    }
    let pages: Vec<(u64, u64)> = later.iter().map(|&(s, p, _)| (s, p)).collect();
    let ok = swap::write_many(&pages).is_ok();
    for (slot, pa, refs) in later {
        // 写失败时那一页的一个引用归写回表
        let keep = usize::from(!swap::wb_end(slot, ok));
        for _ in keep..refs {
            crate::mm::free(pa);
        }
        swap::put(slot);
    }
}

/// 从一个 Pod 里换出最多 `want` 页（最冷的先），也丢掉私有文件映射的干净页。返回放出来的页数。
pub fn reclaim_pod(sh: Sh, want: u64) -> u64 {
    let p = pod(sh);
    let mut freed = reclaim_file(sh, want);
    if freed >= want {
        return freed;
    }
    let n = (want - freed).min(room(p));
    if n == 0 {
        return freed;
    }
    let mut c = Vec::new();
    let mut sh_map = Sharers::new();
    collect(p, &mut c, &mut sh_map);
    order(&mut c);
    // 共用的页（fork 以后）占好几个候选、只放出一页，还有钉住的、凑不齐的页会跳过：候选多给一些，
    // 换够 `n` 页为止
    let victims: Vec<Victim> = c
        .iter()
        .take(n as usize * 4)
        .map(|(x, m)| (*m, x.1))
        .collect();
    let mut owners = BTreeMap::new();
    let mut pins = Pins::new();
    owners_of(p, &mut owners, &mut pins);
    freed += evict(&victims, &sh_map, &owners, &pins, n, None);
    freed
}

/// 私有文件映射里没写过的页（借的是页缓存里的页）：拆掉映射，没人用的缓存页放掉，下次碰到时从文件重新读。
/// 只挑这一轮没访问过的页。返回放出来的页数。
pub fn reclaim_file(sh: Sh, want: u64) -> u64 {
    let p = pod(sh);
    let files = super::mmx::file_pages(sh);
    if files.is_empty() {
        return 0;
    }
    let mut dropped = 0u64;
    let pins: Pins = p.pin.into_iter().collect();
    for &m in &p.mms {
        let mm = unsafe { &mut *m };
        let mut hit = Vec::new();
        for v in mm.vmas.iter().filter(|v| !v.shared && v.obj != 0) {
            let mut a = v.start;
            while a < v.end && (hit.len() as u64) < want {
                if let Some(e) = mm.asp.entry_flags(a).filter(|_| !pinned(&pins, m, a)) {
                    if e & crate::paging::BORROW != 0 && e & crate::paging::ACCESSED == 0 {
                        if let Some((pa, _)) = mm.asp.translate(a) {
                            if files.contains(&pa) {
                                hit.push(a);
                            }
                        }
                    }
                }
                a += 4096;
            }
        }
        if hit.is_empty() {
            continue;
        }
        let mut freed = Vec::new();
        for a in hit {
            if let Some(pa) = mm.asp.unmap_keep(a) {
                freed.push(pa);
            }
        }
        crate::process::shootdown(mm.asp.cr3());
        for pa in freed {
            // 只是去掉这个地址空间的引用，页还在页缓存里
            crate::mm::free(pa);
        }
    }
    // 没人映射的缓存页放掉
    let before = p.pcache.pages();
    super::mmx::sync_all(sh, true);
    let after = pod(sh).pcache.pages();
    dropped += before.saturating_sub(after);
    STEAL_FILE.fetch_add(dropped, Ordering::Relaxed);
    if dropped > 0 {
        *FILE_DROPS.lock().entry(p.swap_owner).or_insert(0) += dropped;
    }
    dropped
}

/// 全节点回收：从所有能换出的 Pod 里换出最冷的 `want` 页（每个 Pod 不超过它的交换区份额），
/// 再丢私有文件映射的干净页。返回放出来的页数。`me` 是调用方拿着锁的 Pod（缺页的线程；kswapd 是 None），
/// 别的 Pod 锁不上（正忙）的这一轮跳过。
pub fn reclaim_node(me: Option<Sh>, want: u64) -> u64 {
    let o = others(me);
    let mut later = Later::new();
    let mut freed = 0;
    let mut c: Vec<(Candidate, *mut Mm)> = Vec::new();
    let mut sh_map = Sharers::new();
    // 每个能换出的 Pod 还剩多少份额（几个地址空间共用 Pod 的份额）
    let mut quota: Vec<(Sh, u64)> = Vec::new();
    let mut owners = BTreeMap::new();
    let mut pins = Pins::new();
    for &sh in &o.pods {
        let p = pod(sh);
        let r = room(p);
        if r > 0 {
            owners_of(p, &mut owners, &mut pins);
            collect(p, &mut c, &mut sh_map);
            quota.push((sh, r));
        }
    }
    if !c.is_empty() {
        order(&mut c);
        let mut victims: Vec<Victim> = Vec::new();
        for (x, m) in &c {
            // 候选多给一些（见 reclaim_pod）
            if victims.len() as u64 >= want * 4 {
                break;
            }
            let Some(q) = quota.iter_mut().find(|(sh, _)| pod(*sh).mms.contains(m)) else {
                continue;
            };
            if q.1 == 0 {
                continue;
            }
            q.1 -= 1;
            victims.push((*m, x.1));
        }
        freed += evict(&victims, &sh_map, &owners, &pins, want, Some(&mut later));
    }
    if freed < want {
        for &sh in &o.pods {
            freed += reclaim_file(sh, want - freed);
            if freed >= want {
                break;
            }
        }
    }
    // 写盘的时候别的 Pod 不等：先放开登记表和别的 Pod 的锁（调用方自己的 Pod 锁还拿着）
    drop(o);
    finish(later);
    freed
}

/// Pod 要多用 `n` 页：超出 `limits.memory`（常驻内存）时先回收自己的页。回收不出来返回 Err（OOMKilled）。
pub fn charge(sh: Sh, n: u64) -> Result<(), ()> {
    let p = pod(sh);
    let lim = p.limit_pages();
    if lim == 0 || p.mem_pages() + n <= lim {
        return Ok(());
    }
    let need = p.mem_pages() + n - lim;
    reclaim_pod(sh, need.max(BATCH));
    let p = pod(sh);
    if p.mem_pages() + n <= lim {
        Ok(())
    } else {
        Err(())
    }
}

/// 缺页要一页清零的内存：先按 Pod 的上限（[`charge`]），再向帧分配器要；节点内存不够时直接回收，
/// 还不够就叫 OOM killer（结果记在线程上：`oom_wait` 等别人的内存、`oom_node` 自己被挑中）。
pub fn get_page(lp: LProc) -> Result<u64, ()> {
    charge(lp.sh, 1)?;
    node_page(lp)
}

/// 向帧分配器要一页（不查 Pod 的上限）：不够时直接回收、OOM（见 [`get_page`]）
pub fn node_page(lp: LProc) -> Result<u64, ()> {
    for _ in 0..4 {
        if let Some(pa) = crate::mm::alloc_user_zeroed() {
            return Ok(pa);
        }
        if reclaim_node(Some(lp.sh), BATCH) == 0 {
            break;
        }
    }
    if let Some(pa) = crate::mm::alloc_user_zeroed() {
        return Ok(pa);
    }
    match oom_kill(Some(lp)) {
        Oom::Waiting | Oom::Killed(false) => lp.t().oom_wait = true,
        Oom::Killed(true) | Oom::Nothing => lp.t().oom_node = true,
    }
    Err(())
}

pub enum Oom {
    /// 已经有一个进程因为 OOM 在结束，等它
    Waiting,
    /// 杀了一个进程（true：就是调用的这个进程）
    Killed(bool),
    /// 没有能杀的
    Nothing,
}

/// 进程的分数（Linux 的 oom_badness：常驻页按总页数折成千分比，加上 oom_score_adj）
fn badness(rss: u64, adj: i32) -> i64 {
    let total = crate::mm::total_pages().max(1);
    (rss as i128 * 1000 / total as i128) as i64 + adj as i64
}

/// 程序写过的 `/proc/<pid>/oom_score_adj`：读回来（[-1000, 1000]，不低于 Pod 的初始值）
pub fn sync_adj(sh: Sh, pid: u32) {
    let p = pod(sh);
    let path = alloc::format!("proc/{pid}/oom_score_adj");
    let Some(ino) = p.fs.mem.lookup_path(&path) else {
        return;
    };
    let Some(ak_linux::memfs::Inode {
        node: ak_linux::memfs::Node::File(v),
        ..
    }) = p.fs.mem.get(ino)
    else {
        return;
    };
    let Some(n) = core::str::from_utf8(v)
        .ok()
        .and_then(|s| s.trim().parse::<i32>().ok())
    else {
        return;
    };
    let base = p.oom_base;
    if let Some(g) = p.groups.get_mut(&pid) {
        if (-1000..=1000).contains(&n) && n >= base.min(g.oom_adj) {
            g.oom_adj = n;
        }
    }
}

/// 进程的常驻页（地址空间的页 + 页表，借来的不算）
fn rss_of(p: &Pod, pid: u32) -> u64 {
    let Some(g) = p.groups.get(&pid) else {
        return 0;
    };
    let Some(t) = g.threads.first().and_then(|t| p.tasks.get(t)) else {
        return 0;
    };
    unsafe { (*t.mm).asp.charged() }
}

/// `/proc/<pid>/oom_score`（0..2000）
pub fn oom_score(sh: Sh, pid: u32) -> i64 {
    let p = pod(sh);
    let adj = p.groups.get(&pid).map(|g| g.oom_adj).unwrap_or(0);
    if adj == -1000 {
        return 0;
    }
    (badness(rss_of(p, pid), adj) + 1000).clamp(0, 2000) * 1000 / 2000
}

/// 节点内存不够：挑一个进程杀掉。`me` 是要内存的线程（判断杀的是不是它自己）。
pub fn oom_kill(me: Option<LProc>) -> Oom {
    let now = crate::clock::millis();
    let o = others(me.map(|lp| lp.sh));
    let all = &o.pods;
    unsafe {
        if let Some((a, pid, since)) = *core::ptr::addr_of!(DYING) {
            // 锁不上的 Pod 正忙：当它还在结束
            let busy = !all.iter().any(|&sh| sh as usize == a) && o.skipped;
            let alive = busy
                || all.iter().any(|&sh| {
                    sh as usize == a && {
                        let p = pod(sh);
                        p.groups.contains_key(&pid) && !(pid == 1 && p.live == 0)
                    }
                });
            if alive && now - since < OOM_WAIT_MS {
                return Oom::Waiting;
            }
            *core::ptr::addr_of_mut!(DYING) = None;
        }
    }
    // 有 Pod 正忙（锁不上）就看不全：等一会儿再挑（调用方放开自己的锁等 20 ms 再试）
    if o.skipped {
        return Oom::Waiting;
    }
    let mut best: Option<(i64, Sh, u32, u64, i32)> = None;
    for &sh in all {
        let pids: Vec<u32> = pod(sh).groups.keys().copied().collect();
        for pid in pids {
            sync_adj(sh, pid);
        }
        let p = pod(sh);
        if p.fatal.is_some() {
            continue;
        }
        for (pid, g) in &p.groups {
            if g.exiting.is_some() || g.oom_adj <= -1000 {
                continue;
            }
            let rss = rss_of(p, *pid);
            let score = badness(rss, g.oom_adj);
            if best.is_none_or(|b| score > b.0) {
                best = Some((score, sh, *pid, rss, g.oom_adj));
            }
        }
    }
    let Some((score, sh, pid, rss, adj)) = best else {
        return Oom::Nothing;
    };
    OOM_KILLS.fetch_add(1, Ordering::Relaxed);
    let p = pod(sh);
    let name = p
        .groups
        .get(&pid)
        .map(|g| g.exe.rsplit('/').next().unwrap_or("").to_string())
        .unwrap_or_default();
    crate::println!(
        "[oom] node out of memory ({} KiB free, swap {} of {} KiB free): killed pid {pid} ({name}) of {} (oom_score_adj {adj}, score {score}, {} KiB resident)",
        crate::mm::free_bytes() >> 10,
        swap::free_pages() * 4,
        swap::total_pages() * 4,
        p.image,
        rss * 4
    );
    let why: String = alloc::format!(
        "OOMKilled: the node ran out of memory and the OOM killer chose pid {pid} ({name}, oom_score_adj {adj}, {} KiB resident)",
        rss * 4
    );
    if pid == 1 {
        fatal(sh, why, 137);
    } else {
        group_exit(sh, pid, 9, Some(why));
    }
    unsafe { *core::ptr::addr_of_mut!(DYING) = Some((sh as usize, pid, now)) };
    let mine = me.is_some_and(|lp| lp.sh == sh && (lp.pid() == pid || pid == 1));
    Oom::Killed(mine)
}

/// 缺页时读回换出去的页。Ok(true) 读回来了，Ok(false) 不是交换项，Err 内存不够（见 [`get_page`]）。
pub fn swap_in(lp: LProc, va: u64, v: &ak_linux::vm::Vma) -> Result<bool, ()> {
    let m = lp.m();
    let Some(slot) = m.asp.swap_entry(va) else {
        return Ok(false);
    };
    let pa = get_page(lp)?;
    // 拿页的时候可能回收过（同一个地址空间里别的页换出去了），这一页的交换项还在
    let m = lp.m();
    if m.asp.swap_entry(va) != Some(slot) {
        crate::mm::free(pa);
        return Ok(true);
    }
    // 用户态的缺页（不是系统调用中间）：读盘的时候放开 Pod 锁，别的线程照常跑。槽多拿一个引用，
    // 读的时候它不会被放掉、换给别的页；读完重新拿锁，表项不再是这个槽（别的线程读回来了、拆了映射）
    // 就放掉这一页，回去再执行一次那条指令（再缺页就再看）
    let unlock = lp.t().user_fault && swap::dup(slot);
    let r = if unlock {
        let sh = lp.sh;
        super::punlock(sh);
        let r = swap::read(slot, pa);
        super::plock(sh);
        swap::put(slot);
        r
    } else {
        swap::read(slot, pa)
    };
    if r.is_err() {
        crate::mm::free(pa);
        return Err(());
    }
    let m = lp.m();
    if unlock && m.asp.swap_entry(va) != Some(slot) {
        crate::mm::free(pa);
        return Ok(true);
    }
    // 槽还有别的引用（fork 以后父子共用）：页进交换缓存，没写过的话下次换出时指回这个槽
    if swap::refs(slot) > 1 {
        if !m
            .asp
            .swap_in_cached(va, pa, super::prot_flags(v.prot), v.prot != 0, slot)
        {
            crate::mm::free(pa);
            return Ok(false);
        }
        return Ok(true);
    }
    if !m
        .asp
        .swap_in(va, pa, super::prot_flags(v.prot), v.prot != 0)
    {
        crate::mm::free(pa);
        return Ok(false);
    }
    swap::put(slot);
    Ok(true)
}

/// 拆映射时（munmap、brk 缩小、MAP_FIXED 盖过去）放掉这一段的交换项
pub fn drop_range(m: &mut Mm, s: u64, e: u64) {
    if m.asp.swapped == 0 {
        return;
    }
    let mut a = s & !4095;
    while a < e && m.asp.swapped > 0 {
        if let Some(slot) = m.asp.take_swap(a) {
            swap::put(slot);
        }
        a += 4096;
    }
}

// ------------------------------------------------------------------ overcommit

/// 一个地址空间的承诺量（页）：私有可写的映射（匿名、私有文件映射、brk、栈）和共享的匿名映射
fn committed_mm(p: &Pod, m: &Mm) -> u64 {
    m.vmas
        .iter()
        .filter(|v| {
            (v.prot & ak_linux::vm::PROT_WRITE != 0 && !v.shared)
                || (v.shared && p.pcache.is_anon(v.obj))
        })
        .map(|v| (v.end - v.start) / 4096)
        .sum()
}

/// 所有登记的 Pod 的承诺量（页，`/proc/meminfo` 的 Committed_AS）。`me` 是调用方拿着锁的 Pod；
/// 正忙（锁不上）的 Pod 用它上次算出来的值（和 Linux 按 CPU 攒着的计数一样不是精确的）
pub fn committed(me: Sh) -> u64 {
    let o = others(Some(me));
    let mut n = 0;
    for &sh in &o.pods {
        let p = pod(sh);
        let mut k = 0;
        for m in &p.mms {
            k += committed_mm(p, unsafe { &**m });
        }
        p.committed.store(k, Ordering::Relaxed);
        n += k;
    }
    if o.skipped {
        let all: Vec<usize> = unsafe { (*core::ptr::addr_of!(PODS)).clone() };
        for a in all {
            if !o.pods.contains(&(a as Sh)) {
                // 只读一个原子量（Pod 在登记表里就还活着，拿着登记表的锁）
                n += unsafe {
                    (*core::ptr::addr_of!((*(a as Sh)).committed)).load(Ordering::Relaxed)
                };
            }
        }
    }
    n
}

/// 严格记账时的上限（页）：交换区 + 内存 × ratio / 100
pub fn commit_limit() -> u64 {
    swap::total_pages() + crate::mm::total_pages() * OVERCOMMIT_RATIO.load(Ordering::Relaxed) / 100
}

/// 要新承诺 `pages` 页（mmap 私有可写、brk 长大）：按 overcommit 的模式答应还是 ENOMEM
pub fn may_commit(sh: Sh, pages: u64) -> bool {
    match OVERCOMMIT.load(Ordering::Relaxed) {
        1 => true,
        2 => committed(sh) + pages <= commit_limit(),
        // 启发式：一次比“内存 + 交换区”还大的不给
        _ => pages <= crate::mm::total_pages() + swap::total_pages(),
    }
}

// ------------------------------------------------------------------ kswapd

/// 低水位、高水位（空闲页）：低于低水位时 kswapd 换出，到高水位停
fn watermarks() -> (u64, u64) {
    let total = crate::mm::total_pages();
    let r = crate::mm::user_reserve();
    (r + total / 32, r + total / 16)
}

/// kswapd：每 500 ms 老化一遍登记的 Pod；空闲页低于低水位时换出最冷的页，直到高水位。
/// 不拿大锁：拿着登记表的锁，一个一个 try_lock 各个 Pod（正忙的这一轮跳过）。
pub fn start_kswapd() {
    crate::sched::spawn("kswapd", 1, None, || loop {
        crate::sched::sleep_ms(500);
        let active = {
            let o = others(None);
            let active = swap::enabled() || o.pods.iter().any(|&sh| pod(sh).pcache.pages() > 0);
            if active {
                for &sh in &o.pods {
                    age_pod(pod(sh));
                }
            }
            active
        };
        if active {
            let (low, high) = watermarks();
            if crate::mm::free_pages() < low {
                let mut rounds = 0;
                while crate::mm::free_pages() < high && rounds < 64 {
                    if reclaim_node(None, BATCH) == 0 {
                        break;
                    }
                    rounds += 1;
                }
            }
        }
    });
}
