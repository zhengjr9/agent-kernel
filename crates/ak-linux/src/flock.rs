//! 文件锁（建议锁）：POSIX 记录锁（`fcntl` 的 F_GETLK / F_SETLK / F_SETLKW）、OFD 锁（F_OFD_GETLK /
//! F_OFD_SETLK / F_OFD_SETLKW）和 `flock(2)`，和 Linux 的语义一样：
//!
//! - POSIX 锁属于**进程**（[`Owner::Posix`]）：fork 出来的子进程不继承；进程关掉指向这个文件的**任何一个**
//!   描述符时，它在这个文件上的所有 POSIX 锁都放掉（调用方在 close / dup2 / execve 关描述符时调
//!   [`Table::release_on`]），进程结束时全部放掉；
//! - OFD 锁和 flock 锁属于**打开的文件**（[`Owner::Ofd`]）：dup、fork 以后几个描述符共用，最后一个描述符关掉
//!   （打开的文件没了）时放掉；
//! - POSIX 锁和 OFD 锁是同一类（[`Class::Record`]），不同的主人之间按字节范围互相冲突；flock 锁是另一类
//!   （[`Class::Flock`]），整个文件、和记录锁互不相干（Linux 也是这样）；
//! - 同一个主人再加锁时按范围合并、拆分（读锁换写锁、放掉中间一段……），不会和自己冲突；
//! - 要等的 POSIX 锁（F_SETLKW）先查死锁：等待图里从被挡住的主人能走回自己时返回 EDEADLK
//!   （[`Table::would_deadlock`]，只看 POSIX 主人，和 Linux 一样）。
//!
//! 表本身不睡、不叫醒人：`K` 是调用方定的“哪个文件”（内核里是 Pod 的内存文件系统的 inode、节点磁盘上的
//! (文件系统, inode)……），等锁的一方由调用方睡下、状态变了再来试。
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;

pub const F_RDLCK: i16 = 0;
pub const F_WRLCK: i16 = 1;
pub const F_UNLCK: i16 = 2;

pub const F_GETLK: u64 = 5;
pub const F_SETLK: u64 = 6;
pub const F_SETLKW: u64 = 7;
pub const F_OFD_GETLK: u64 = 36;
pub const F_OFD_SETLK: u64 = 37;
pub const F_OFD_SETLKW: u64 = 38;

pub const LOCK_SH: u32 = 1;
pub const LOCK_EX: u32 = 2;
pub const LOCK_NB: u32 = 4;
pub const LOCK_UN: u32 = 8;

/// 锁到文件末尾以后（l_len = 0）
pub const EOF: u64 = u64::MAX;

/// 锁的主人
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Owner {
    /// 进程：(pid 名字空间，即 Pod，的编号, pid)
    Posix(u64, u32),
    /// 打开的文件（open file description）的编号
    Ofd(u64),
}

/// 哪一类锁（不同类之间互不相干）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    /// fcntl 的记录锁：POSIX 锁和 OFD 锁
    Record,
    /// flock(2)：整个文件
    Flock,
}

/// 一把锁（或者一次加锁的请求）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Lock {
    pub start: u64,
    /// 最后一个字节（含）；[`EOF`] 是到文件末尾以后
    pub end: u64,
    /// 写锁（独占）；否则读锁（共享）
    pub write: bool,
    pub owner: Owner,
    pub class: Class,
}

impl Lock {
    fn overlaps(&self, o: &Lock) -> bool {
        self.start <= o.end && o.start <= self.end
    }
    fn conflicts(&self, o: &Lock) -> bool {
        self.class == o.class
            && self.owner != o.owner
            && (self.write || o.write)
            && (self.class == Class::Flock || self.overlaps(o))
    }
    /// F_GETLK 报的 (l_start, l_len)
    pub fn start_len(&self) -> (i64, i64) {
        let len = if self.end == EOF {
            0
        } else {
            (self.end - self.start + 1) as i64
        };
        (self.start as i64, len)
    }
}

/// `struct flock` 的 (l_start, l_len) 按 `base`（SEEK_SET 是 0、SEEK_CUR 是文件偏移、SEEK_END 是文件长度）
/// 算成 [start, end]：l_len 是 0 时锁到文件末尾以后，负数时是 [start + len, start - 1]。越界 EINVAL。
pub fn range(base: i64, start: i64, len: i64) -> Result<(u64, u64), i32> {
    use crate::errno::EINVAL;
    let s = base.checked_add(start).ok_or(EINVAL)?;
    if len == 0 {
        if s < 0 {
            return Err(EINVAL);
        }
        return Ok((s as u64, EOF));
    }
    let (a, b) = if len > 0 {
        (s, s.checked_add(len - 1).ok_or(crate::errno::EOVERFLOW)?)
    } else {
        (s.checked_add(len).ok_or(EINVAL)?, s - 1)
    };
    if a < 0 || b < a {
        return Err(EINVAL);
    }
    Ok((a as u64, b as u64))
}

/// 一个节点（或者一个 Pod）的锁表
pub struct Table<K: Ord + Clone> {
    locks: BTreeMap<K, Vec<Lock>>,
    /// 正在等 POSIX 锁的主人：等的是哪个文件上的哪个请求（查死锁用）
    waiting: BTreeMap<Owner, (K, Lock)>,
}

impl<K: Ord + Clone> Default for Table<K> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K: Ord + Clone> Table<K> {
    pub const fn new() -> Self {
        Table {
            locks: BTreeMap::new(),
            waiting: BTreeMap::new(),
        }
    }

    /// 和 `req` 冲突的第一把锁（F_GETLK 报它；没有时 None）
    pub fn conflict(&self, k: &K, req: &Lock) -> Option<Lock> {
        self.locks
            .get(k)?
            .iter()
            .find(|l| l.conflicts(req))
            .copied()
    }

    /// 加锁或者放锁（`write` 对放锁没有意义，`unlock` 时放掉 [start, end] 这一段）。
    /// 冲突时什么都不改，返回挡住它的锁。
    pub fn set(&mut self, k: &K, req: Lock, unlock: bool) -> Result<(), Lock> {
        if !unlock {
            if let Some(c) = self.conflict(k, &req) {
                return Err(c);
            }
        }
        let v = self.locks.entry(k.clone()).or_default();
        // 先把自己同一类、范围重叠的锁剪掉（flock 是整个文件：换掉旧的那把）
        let mut keep: Vec<Lock> = Vec::with_capacity(v.len() + 2);
        for l in v.drain(..) {
            if l.owner != req.owner || l.class != req.class {
                keep.push(l);
                continue;
            }
            if req.class == Class::Flock || !l.overlaps(&req) {
                if req.class == Class::Record {
                    keep.push(l);
                }
                continue;
            }
            if l.start < req.start {
                keep.push(Lock {
                    end: req.start - 1,
                    ..l
                });
            }
            if l.end > req.end {
                keep.push(Lock {
                    start: req.end + 1,
                    ..l
                });
            }
        }
        if !unlock {
            let mut n = req;
            // 和自己同种、相邻或者重叠的记录锁合成一把
            if n.class == Class::Record {
                keep.retain(|l| {
                    let same = l.owner == n.owner && l.class == n.class && l.write == n.write;
                    let touch =
                        l.start <= n.end.saturating_add(1) && n.start <= l.end.saturating_add(1);
                    if same && touch {
                        n.start = n.start.min(l.start);
                        n.end = n.end.max(l.end);
                        false
                    } else {
                        true
                    }
                });
            }
            keep.push(n);
        }
        keep.sort_by_key(|l| (l.start, l.end));
        if keep.is_empty() {
            self.locks.remove(k);
        } else {
            *self.locks.get_mut(k).unwrap() = keep;
        }
        Ok(())
    }

    /// 放掉 `owner` 在文件 `k` 上的所有锁（POSIX：进程关掉了指向这个文件的一个描述符）。放掉了东西返回 true
    pub fn release_on(&mut self, k: &K, owner: Owner) -> bool {
        let Some(v) = self.locks.get_mut(k) else {
            return false;
        };
        let n = v.len();
        v.retain(|l| l.owner != owner);
        let changed = v.len() != n;
        if v.is_empty() {
            self.locks.remove(k);
        }
        changed
    }

    /// 放掉 `owner` 在所有文件上的锁（进程结束、打开的文件没了）。放掉了东西返回 true
    pub fn release(&mut self, owner: Owner) -> bool {
        let mut changed = false;
        self.locks.retain(|_, v| {
            let n = v.len();
            v.retain(|l| l.owner != owner);
            changed |= v.len() != n;
            !v.is_empty()
        });
        self.waiting.remove(&owner);
        changed
    }

    /// 放掉一个 pid 名字空间（Pod）里所有进程的 POSIX 锁（Pod 结束）
    pub fn release_ns(&mut self, ns: u64) -> bool {
        let mut changed = false;
        self.locks.retain(|_, v| {
            let n = v.len();
            v.retain(|l| !matches!(l.owner, Owner::Posix(s, _) if s == ns));
            changed |= v.len() != n;
            !v.is_empty()
        });
        self.waiting
            .retain(|o, _| !matches!(o, Owner::Posix(s, _) if *s == ns));
        changed
    }

    /// `owner` 现在拿着锁吗（关描述符时先看一眼，没有就不用算文件是哪个）
    pub fn holds(&self, owner: Owner) -> bool {
        self.locks
            .values()
            .any(|v| v.iter().any(|l| l.owner == owner))
    }

    /// 一共多少把锁（统计、测试用）
    pub fn len(&self) -> usize {
        self.locks.values().map(|v| v.len()).sum()
    }
    pub fn is_empty(&self) -> bool {
        self.locks.is_empty()
    }

    /// 文件 `k` 上的锁（`/proc/locks`、测试用）
    pub fn locks_on(&self, k: &K) -> Vec<Lock> {
        self.locks.get(k).cloned().unwrap_or_default()
    }

    /// 所有的锁（`/proc/locks` 用）
    pub fn all(&self) -> Vec<(K, Lock)> {
        let mut v = Vec::new();
        for (k, ls) in &self.locks {
            for l in ls {
                v.push((k.clone(), *l));
            }
        }
        v
    }

    /// 登记：`owner` 要睡下等 `k` 上的 `req`（POSIX 的 F_SETLKW，查死锁用）
    pub fn wait_begin(&mut self, k: &K, req: Lock) {
        self.waiting.insert(req.owner, (k.clone(), req));
    }
    pub fn wait_end(&mut self, owner: Owner) {
        self.waiting.remove(&owner);
    }
    /// 有几个主人在等（等在 F_SETLKW / flock 上的线程）
    pub fn waiting(&self) -> usize {
        self.waiting.len()
    }

    /// `req` 要等下去会死锁吗：挡住它的主人（直接或者经过别的在等的 POSIX 主人）里有没有它自己
    pub fn would_deadlock(&self, k: &K, req: &Lock) -> bool {
        if !matches!(req.owner, Owner::Posix(..)) {
            return false;
        }
        let mut seen: BTreeSet<Owner> = BTreeSet::new();
        let mut todo: Vec<(K, Lock)> = alloc::vec![(k.clone(), *req)];
        while let Some((k, r)) = todo.pop() {
            let Some(v) = self.locks.get(&k) else {
                continue;
            };
            for l in v.iter().filter(|l| l.conflicts(&r)) {
                if l.owner == req.owner {
                    return true;
                }
                if !matches!(l.owner, Owner::Posix(..)) || !seen.insert(l.owner) {
                    continue;
                }
                if let Some(w) = self.waiting.get(&l.owner) {
                    todo.push(w.clone());
                }
            }
            if seen.len() > 1024 {
                break;
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(pid: u32) -> Owner {
        Owner::Posix(1, pid)
    }
    fn rec(o: Owner, s: u64, e: u64, w: bool) -> Lock {
        Lock {
            start: s,
            end: e,
            write: w,
            owner: o,
            class: Class::Record,
        }
    }
    fn fl(o: Owner, w: bool) -> Lock {
        Lock {
            start: 0,
            end: EOF,
            write: w,
            owner: o,
            class: Class::Flock,
        }
    }

    #[test]
    fn ranges() {
        assert_eq!(range(0, 10, 0), Ok((10, EOF)));
        assert_eq!(range(0, 10, 5), Ok((10, 14)));
        assert_eq!(range(100, 0, -10), Ok((90, 99)));
        assert_eq!(range(0, 5, -10), Err(crate::errno::EINVAL));
        assert_eq!(range(0, -1, 1), Err(crate::errno::EINVAL));
        assert_eq!(range(50, -20, 4), Ok((30, 33)));
    }

    #[test]
    fn shared_and_exclusive() {
        let mut t: Table<u32> = Table::new();
        assert!(t.set(&1, rec(p(1), 0, 99, false), false).is_ok());
        // 读锁和读锁不冲突
        assert!(t.set(&1, rec(p(2), 50, 149, false), false).is_ok());
        // 写锁和别人的读锁冲突，报挡住它的那一把
        let c = t.set(&1, rec(p(3), 90, 95, true), false).unwrap_err();
        assert_eq!(c.owner, p(1));
        assert_eq!(t.conflict(&1, &rec(p(3), 150, 200, true)), None);
        // 别的文件不相干
        assert!(t.set(&2, rec(p(3), 0, EOF, true), false).is_ok());
        // 自己的读锁换成写锁：p2 的读锁挡着
        assert!(t.set(&1, rec(p(1), 0, 99, true), false).is_err());
        t.release(p(2));
        assert!(t.set(&1, rec(p(1), 0, 99, true), false).is_ok());
        assert_eq!(t.locks_on(&1), alloc::vec![rec(p(1), 0, 99, true)]);
    }

    #[test]
    fn split_and_merge() {
        let mut t: Table<u32> = Table::new();
        t.set(&1, rec(p(1), 0, 99, true), false).unwrap();
        // 放掉中间一段：拆成两把
        t.set(&1, rec(p(1), 40, 59, true), true).unwrap();
        assert_eq!(
            t.locks_on(&1),
            alloc::vec![rec(p(1), 0, 39, true), rec(p(1), 60, 99, true)]
        );
        // 中间换成读锁：三把
        t.set(&1, rec(p(1), 40, 59, false), false).unwrap();
        assert_eq!(t.len(), 3);
        // 整段再换回写锁：合成一把
        t.set(&1, rec(p(1), 30, 69, true), false).unwrap();
        assert_eq!(t.locks_on(&1), alloc::vec![rec(p(1), 0, 99, true)]);
        // 相邻的合并
        t.set(&1, rec(p(1), 100, EOF, true), false).unwrap();
        assert_eq!(t.locks_on(&1), alloc::vec![rec(p(1), 0, EOF, true)]);
        // 放掉到末尾
        t.set(&1, rec(p(1), 10, EOF, false), true).unwrap();
        assert_eq!(t.locks_on(&1), alloc::vec![rec(p(1), 0, 9, true)]);
        assert!(t.release_on(&1, p(1)));
        assert!(t.is_empty());
        assert!(!t.release_on(&1, p(1)));
    }

    #[test]
    fn ofd_and_posix_conflict_flock_separate() {
        let mut t: Table<u32> = Table::new();
        let ofd = Owner::Ofd(7);
        t.set(&1, rec(ofd, 0, EOF, true), false).unwrap();
        // 同一个进程的 POSIX 锁和 OFD 锁是不同的主人：冲突
        assert!(t.set(&1, rec(p(1), 0, 0, false), false).is_err());
        // flock 和记录锁互不相干
        assert!(t.set(&1, fl(Owner::Ofd(8), true), false).is_ok());
        assert!(t.set(&1, fl(Owner::Ofd(9), false), false).is_err());
        // flock 换锁：同一个主人从写锁换成读锁，别人的读锁就能加
        t.set(&1, fl(Owner::Ofd(8), false), false).unwrap();
        assert!(t.set(&1, fl(Owner::Ofd(9), false), false).is_ok());
        assert_eq!(
            t.locks_on(&1)
                .iter()
                .filter(|l| l.class == Class::Flock)
                .count(),
            2
        );
        // flock 放锁
        t.set(&1, fl(Owner::Ofd(8), false), true).unwrap();
        t.set(&1, fl(Owner::Ofd(9), false), true).unwrap();
        assert!(t.set(&1, fl(Owner::Ofd(10), true), false).is_ok());
        // 打开的文件没了：它的锁都放掉
        assert!(t.release(ofd));
        assert!(t.set(&1, rec(p(1), 0, 0, true), false).is_ok());
    }

    #[test]
    fn deadlock() {
        let mut t: Table<u32> = Table::new();
        t.set(&1, rec(p(1), 0, 0, true), false).unwrap();
        t.set(&2, rec(p(2), 0, 0, true), false).unwrap();
        // p1 等 p2 的文件 2
        let r1 = rec(p(1), 0, 0, true);
        assert!(!t.would_deadlock(&2, &r1));
        t.wait_begin(&2, r1);
        // p2 再等 p1 的文件 1：死锁
        let r2 = rec(p(2), 0, 0, true);
        assert!(t.would_deadlock(&1, &r2));
        // 三个进程的环
        t.set(&3, rec(p(3), 0, 0, true), false).unwrap();
        let r2b = rec(p(2), 0, 0, true);
        assert!(!t.would_deadlock(&3, &r2b));
        t.wait_begin(&3, r2b);
        assert!(t.would_deadlock(&1, &rec(p(3), 0, 0, true)));
        t.wait_end(p(2));
        assert!(!t.would_deadlock(&1, &rec(p(3), 0, 0, true)));
        // OFD 的主人不查死锁
        assert!(!t.would_deadlock(&1, &rec(Owner::Ofd(1), 0, 0, true)));
        assert!(t.release_ns(1));
        assert!(t.is_empty());
    }
}
