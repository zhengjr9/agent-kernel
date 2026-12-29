//! 进程的虚拟内存区域（VMA）：mmap / munmap / mprotect / brk 记下哪些地址范围是“有效的”，
//! 页表里的页在第一次访问时才分配（缺页时内核查这里，落在区域里就补一页清零的内存）。
//! 只做记账，页表由内核改。
use alloc::collections::BTreeMap;
use alloc::vec::Vec;

pub const PROT_READ: u32 = 1;
pub const PROT_WRITE: u32 = 2;
pub const PROT_EXEC: u32 = 4;
pub const PAGE: u64 = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Vma {
    pub start: u64,
    pub end: u64,
    pub prot: u32,
    /// MAP_SHARED：fork 以后父子共用（不做写时复制）
    pub shared: bool,
    /// 共享映射背后的对象（内核的页缓存里的编号，0 是没有）
    pub obj: u64,
    /// `start` 对应对象里的第几页
    pub pgoff: u64,
}

impl Vma {
    /// 从 `at` 开始的那一段（切开区域时用：页号跟着挪）
    fn from(self, at: u64) -> Vma {
        Vma {
            start: at,
            pgoff: self.pgoff + (at - self.start) / PAGE,
            ..self
        }
    }
    /// `addr` 在对象里是第几页
    pub fn page_of(&self, addr: u64) -> u64 {
        self.pgoff + (addr - self.start) / PAGE
    }
}

#[derive(Debug, Clone, Default)]
pub struct Vmas {
    map: BTreeMap<u64, Vma>,
}

impl Vmas {
    pub fn new() -> Vmas {
        Vmas::default()
    }

    pub fn find(&self, addr: u64) -> Option<Vma> {
        self.map
            .range(..=addr)
            .next_back()
            .map(|(_, v)| *v)
            .filter(|v| addr < v.end)
    }

    pub fn iter(&self) -> impl Iterator<Item = &Vma> {
        self.map.values()
    }

    /// 去掉 `[start, end)`，返回被去掉的那些范围（内核据此解除映射）。
    pub fn remove(&mut self, start: u64, end: u64) -> Vec<(u64, u64)> {
        let hit: Vec<Vma> = self
            .map
            .values()
            .filter(|v| v.start < end && start < v.end)
            .copied()
            .collect();
        let mut out = Vec::new();
        for v in hit {
            self.map.remove(&v.start);
            if v.start < start {
                self.map.insert(v.start, Vma { end: start, ..v });
            }
            if end < v.end {
                self.map.insert(end, v.from(end));
            }
            out.push((v.start.max(start), v.end.min(end)));
        }
        out
    }

    /// 加一段（和已有的重叠时先去掉重叠的部分，相当于 MAP_FIXED）。
    pub fn insert(&mut self, start: u64, end: u64, prot: u32) -> Vec<(u64, u64)> {
        self.insert_ext(start, end, prot, false, 0, 0)
    }

    /// 同 [`insert`](Self::insert)：`shared` 是 MAP_SHARED，`obj` / `pgoff` 是背后的共享对象和起始页号
    pub fn insert_ext(
        &mut self,
        start: u64,
        end: u64,
        prot: u32,
        shared: bool,
        obj: u64,
        pgoff: u64,
    ) -> Vec<(u64, u64)> {
        let gone = self.remove(start, end);
        self.map.insert(
            start,
            Vma {
                start,
                end,
                prot,
                shared,
                obj,
                pgoff,
            },
        );
        gone
    }

    /// 改 `[start, end)` 的权限；中间有没映射的洞时返回 false（ENOMEM），什么都不改。
    pub fn protect(&mut self, start: u64, end: u64, prot: u32) -> bool {
        let mut a = start;
        while a < end {
            match self.find(a) {
                Some(v) => a = v.end,
                None => return false,
            }
        }
        let parts: Vec<Vma> = self
            .map
            .values()
            .filter(|v| v.start < end && start < v.end)
            .copied()
            .collect();
        for v in parts {
            self.map.remove(&v.start);
            if v.start < start {
                self.map.insert(v.start, Vma { end: start, ..v });
            }
            if end < v.end {
                self.map.insert(end, v.from(end));
            }
            let (s, e) = (v.start.max(start), v.end.min(end));
            self.map.insert(
                s,
                Vma {
                    end: e,
                    prot,
                    ..v.from(s)
                },
            );
        }
        true
    }

    /// 在 `[lo, hi)` 里从高往低找一段 `len` 字节的空地址。
    pub fn find_free(&self, len: u64, lo: u64, hi: u64) -> Option<u64> {
        let mut top = hi;
        for v in self.map.values().rev() {
            if v.start >= top {
                continue;
            }
            if v.end <= top && top - v.end.max(lo) >= len && v.end.max(lo) + len <= top {
                return Some(top - len);
            }
            top = top.min(v.start);
            if top < lo + len {
                return None;
            }
        }
        (top >= lo + len).then(|| top - len)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn map_unmap_protect() {
        let mut v = Vmas::new();
        v.insert(0x1000, 0x5000, PROT_READ | PROT_WRITE);
        assert!(v.find(0x4fff).is_some());
        assert!(v.find(0x5000).is_none());
        assert_eq!(v.remove(0x2000, 0x3000), alloc::vec![(0x2000, 0x3000)]);
        assert!(v.find(0x2800).is_none());
        assert_eq!(v.find(0x3000).unwrap().start, 0x3000);
        assert!(!v.protect(0x1000, 0x4000, PROT_READ));
        assert!(v.protect(0x3000, 0x4000, PROT_READ));
        assert_eq!(v.find(0x3000).unwrap().prot, PROT_READ);
        assert_eq!(v.find(0x4000).unwrap().prot, PROT_READ | PROT_WRITE);
        let a = v.find_free(0x2000, 0x1000, 0x9000).unwrap();
        assert_eq!(a, 0x7000);
        v.insert(a, a + 0x2000, PROT_READ);
        assert_eq!(v.find_free(0x3000, 0x1000, 0x9000), None);
        assert_eq!(v.find_free(0x1000, 0x1000, 0x9000), Some(0x6000));
    }
}

#[cfg(test)]
mod stack_tests {
    use super::*;

    /// glibc 的 pthread 栈：PROT_NONE 映射一大块，再把除了最低一页的部分 mprotect 成可读写
    #[test]
    fn find_free_then_protect() {
        let stack_top = 0x7fff_ffff_0000u64;
        let top = stack_top - (24 << 20);
        let mut v = Vmas::new();
        v.insert(stack_top - (8 << 20), stack_top, PROT_READ | PROT_WRITE);
        let p = v.find_free(2101248, 0x1000_0000_0000, top).unwrap();
        assert_eq!(p + 2101248, top);
        v.insert(p, p + 2101248, 0);
        assert!(v.protect(p + 4096, p + 4096 + 2097152, PROT_READ | PROT_WRITE));
        assert_eq!(v.find(p).map(|x| x.prot), Some(0));
        assert_eq!(
            v.find(top - 0x32a8).map(|x| x.prot),
            Some(PROT_READ | PROT_WRITE)
        );
        // 下一块放在它下面，不重叠
        let q = v.find_free(8192, 0x1000_0000_0000, top).unwrap();
        assert_eq!(q + 8192, p);
    }

    #[test]
    fn shared_survives_protect_and_split() {
        let mut v = Vmas::new();
        v.insert_ext(0x10000, 0x20000, PROT_READ | PROT_WRITE, true, 9, 100);
        assert!(v.protect(0x12000, 0x13000, PROT_READ));
        assert!(v.find(0x12000).unwrap().shared);
        assert!(v.find(0x1f000).unwrap().shared);
        assert_eq!(v.find(0x12800).unwrap().page_of(0x12800), 102);
        v.remove(0x14000, 0x15000);
        assert!(v.find(0x15000).unwrap().shared);
        assert_eq!(v.find(0x15000).unwrap().pgoff, 105);
        assert_eq!(v.find(0x1f000).unwrap().page_of(0x1f000), 115);
        assert_eq!(v.find(0x1f000).unwrap().obj, 9);
        v.insert(0x14000, 0x15000, PROT_READ);
        assert!(!v.find(0x14000).unwrap().shared);
    }
}
