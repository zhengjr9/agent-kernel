//! Linux 程序的内存：写时复制的缺页、MAP_SHARED 的文件映射（页缓存）。
//!
//! - **写时复制**：fork 时父子的私有页都改成只读、打上 `COW`（`paging::AddressSpace::clone_cow`），
//!   谁先写谁缺页，在这里复制一份（只剩一个引用时直接改回可写）。内核替程序写用户内存（`read` 的缓冲区、
//!   信号帧、`clear_tid`）也先走这里。
//! - **MAP_SHARED 的映射**：每个 Pod 一份页缓存（文件 + 页号 → 物理页）。共享映射的区域记着背后的对象
//!   （文件，或者匿名映射自己的一个匿名对象）和起始页号，缺页时映射缓存里的那一页（打上 `SHR`，fork 以后
//!   父子仍然共用），映射同一个文件同一段的进程映射的是同一页，一个进程写的另一个马上看到；
//!   fork 以后谁先碰到的匿名共享页另一边也看得到。缓存里的页在 `msync`、`munmap`、进程结束、
//!   有人用 `read` / `write` 读写这个文件之前写回文件（只写到文件末尾、内容变了的页才写），
//!   `write` / `truncate` 之后从文件重新读进缓存的页，所以文件的读写和映射看到的内容一致。
//!   没人映射的缓存页写回后释放。缓存的页算在 Pod 的内存上限里（映射它的地址空间不再算）。
use super::{pod, Br, LProc, Sh};
use crate::paging::{MapErr, BORROW, COW};
use ak_linux::fs::FileKey;
use alloc::collections::BTreeMap;
use alloc::vec::Vec;

/// Pod 的页缓存：(文件, 页号) → 物理页（缓存自己拿着一个引用）
#[derive(Default)]
pub struct Cache {
    pages: BTreeMap<(FileKey, u64), u64>,
    /// 共享映射的对象编号（VMA 的 `obj`）→ 文件；MAP_SHARED 的匿名映射是 `FileKey::Anon(编号)`
    objs: BTreeMap<u64, FileKey>,
    next: u64,
}

impl Cache {
    /// 缓存的页数（算进 Pod 的内存）
    pub fn pages(&self) -> u64 {
        self.pages.len() as u64
    }
    /// 给一次共享映射分配对象编号（同一个文件的几次映射编号不同，但页按文件共用）
    pub fn new_obj(&mut self, key: Option<FileKey>) -> u64 {
        self.next += 1;
        let id = self.next;
        self.objs.insert(id, key.unwrap_or(FileKey::Anon(id)));
        id
    }
    /// 共享映射的对象是不是匿名的（MAP_SHARED | MAP_ANONYMOUS），overcommit 记账用
    pub fn is_anon(&self, obj: u64) -> bool {
        matches!(self.objs.get(&obj), Some(FileKey::Anon(_)))
    }
    fn has(&self, k: &FileKey) -> bool {
        self.pages
            .range((k.clone(), 0)..=(k.clone(), u64::MAX))
            .next()
            .is_some()
    }
    fn of(&self, k: &FileKey) -> Vec<(u64, u64)> {
        self.pages
            .range((k.clone(), 0)..=(k.clone(), u64::MAX))
            .map(|((_, i), pa)| (*i, *pa))
            .collect()
    }
}

/// 写时复制的页第一次写（缺页或者内核替程序写）：VMA 允许写时复制一份。
/// Ok(true) 处理好了，Ok(false) 不是写时复制的页，Err 超出内存上限或者没内存。
pub fn break_cow(lp: LProc, page: u64) -> Result<bool, ()> {
    let m = lp.m();
    let Some(f) = m.asp.entry_flags(page) else {
        return Ok(false);
    };
    if f & COW == 0 {
        return Ok(false);
    }
    let Some(v) = m.vmas.find(page) else {
        return Ok(false);
    };
    if v.prot & ak_linux::vm::PROT_WRITE == 0 {
        return Ok(false);
    }
    // 只剩一个引用时不用新页；要复制时多算一页（借来的页变成自己的也多算一页）
    let grows =
        crate::mm::refs(m.asp.translate(page).map(|x| x.0).unwrap_or(0)) > 1 || f & BORROW != 0;
    if grows {
        // 超出上限时先换出自己的冷页（linuxswap.rs）
        super::swp::charge(lp.sh, 1)?;
    }
    for _ in 0..2 {
        let m = lp.m();
        match m.asp.break_cow(page, true) {
            Ok(true) => {
                // 别的 CPU 上跑着同一个地址空间的线程可能缓存着旧页的只读映射
                if m.refs > 1 {
                    crate::process::shootdown(m.asp.cr3());
                }
                return Ok(true);
            }
            Ok(false) => return Ok(false),
            Err(MapErr::NoMemory) => {
                // 节点内存不够：要一页（直接回收、OOM），还回去再复制一次
                let pa = super::swp::node_page(lp)?;
                crate::mm::free(pa);
            }
            Err(_) => return Err(()),
        }
    }
    Err(())
}

/// 内核替程序写用户内存，不走缺页（线程结束时清 `clear_tid`）：写时复制的页先复制
pub fn write_user(lp: LProc, va: u64, data: &[u8]) -> Result<(), ()> {
    // 换出去的页先读回来
    lp.touch(va, data.len(), true).map_err(|_| ())?;
    let mut a = va & !4095;
    while a < va + data.len() as u64 {
        let _ = break_cow(lp, a);
        a += 4096;
    }
    super::asp_write(&lp.m().asp, va, data)
}

/// 有背后对象的映射（VMA 的 `obj` 不是 0）里的缺页：映射页缓存里对象的那一页（没有就从文件读进来，
/// 匿名的是零页）。共享映射（MAP_SHARED）几个进程映射同一个文件同一段时用的是同一页；
/// 私有的文件映射（MAP_PRIVATE，按需从文件读）也借页缓存里的页、只读、打上写时复制，第一次写时复制一份
/// （`write`）。超出内存上限返回 Err。
pub fn fault(lp: LProc, v: &ak_linux::vm::Vma, page: u64, write: bool) -> Result<bool, ()> {
    let sh = lp.sh;
    let p = pod(sh);
    let Some(key) = p.pcache.objs.get(&v.obj).cloned() else {
        return Ok(false);
    };
    let idx = v.page_of(page);
    let pa = match p.pcache.pages.get(&(key.clone(), idx)) {
        Some(pa) => *pa,
        None => {
            // 整页都在文件末尾以后：SIGBUS（和 Linux 一样；系统调用里碰到是 EFAULT）
            if !matches!(key, FileKey::Anon(_)) {
                let size =
                    p.fs.key_size(
                        &mut Br {
                            host: super::HostRef(sh),
                            io: &mut p.io,
                        },
                        &key,
                    )
                    .unwrap_or(0);
                if idx * 4096 >= size {
                    lp.t().bus = true;
                    return Ok(false);
                }
            }
            let pa = super::swp::get_page(lp)?;
            let p = pod(sh);
            let data =
                p.fs.key_read(
                    &mut Br {
                        host: super::HostRef(sh),
                        io: &mut p.io,
                    },
                    &key,
                    idx * 4096,
                    4096,
                )
                .unwrap_or_default();
            unsafe {
                core::ptr::copy_nonoverlapping(data.as_ptr(), pa as *mut u8, data.len());
            }
            p.pcache.pages.insert((key, idx), pa);
            pa
        }
    };
    let flags = super::prot_flags(v.prot);
    if !v.shared {
        // 私有的文件映射：借缓存里的页，只读、写时复制
        match lp.m().asp.map_private(page, pa, flags, v.prot != 0) {
            Ok(()) | Err(MapErr::Exists) => {}
            Err(_) => return Err(()),
        }
        return if write { break_cow(lp, page) } else { Ok(true) };
    }
    match lp.m().asp.map_shared(page, pa, flags, v.prot != 0) {
        Ok(()) => Ok(true),
        Err(MapErr::Exists) => Ok(true),
        Err(_) => Err(()),
    }
}

/// 页缓存里文件（不是匿名对象）的页的物理地址：回收时这些页可以直接丢（linuxswap.rs）
pub fn file_pages(sh: Sh) -> alloc::collections::BTreeSet<u64> {
    pod(sh)
        .pcache
        .pages
        .iter()
        .filter(|((k, _), _)| !matches!(k, FileKey::Anon(_)))
        .map(|(_, pa)| *pa)
        .collect()
}

/// 把缓存里这个文件的页写回文件（内容和文件不一样的页才写）
pub fn writeback(sh: Sh, key: &FileKey) {
    let p = pod(sh);
    for (idx, pa) in p.pcache.of(key) {
        let page = unsafe { core::slice::from_raw_parts(pa as *const u8, 4096) };
        let mut br = Br {
            host: super::HostRef(sh),
            io: &mut p.io,
        };
        let cur =
            p.fs.key_read(&mut br, key, idx * 4096, 4096)
                .unwrap_or_default();
        if cur.is_empty() || page[..cur.len()] == cur[..] {
            continue;
        }
        let _ = p.fs.key_write(&mut br, key, idx * 4096, &page[..cur.len()]);
    }
}

/// 文件被 `write` / `truncate` 改过：缓存里的页按文件重新读（文件末尾以后清零）
pub fn refresh(sh: Sh, key: &FileKey) {
    let p = pod(sh);
    for (idx, pa) in p.pcache.of(key) {
        let data =
            p.fs.key_read(
                &mut Br {
                    host: super::HostRef(sh),
                    io: &mut p.io,
                },
                key,
                idx * 4096,
                4096,
            )
            .unwrap_or_default();
        unsafe {
            core::ptr::write_bytes(pa as *mut u8, 0, 4096);
            core::ptr::copy_nonoverlapping(data.as_ptr(), pa as *mut u8, data.len());
        }
    }
}

/// `read` / `write` / `truncate` 一个描述符之前：这个文件有缓存的页就先写回。返回文件的键（之后要 [`after_write`]）。
pub fn before_io(lp: LProc, fd: i32) -> Option<FileKey> {
    let p = pod(lp.sh);
    if p.pcache.pages.is_empty() {
        return None;
    }
    let k = p.fs.file_key(&lp.g().files, fd)?;
    if !p.pcache.has(&k) {
        return None;
    }
    writeback(lp.sh, &k);
    Some(k)
}

/// 写了文件以后：缓存的页按文件重新读
pub fn after_write(sh: Sh, k: Option<FileKey>) {
    if let Some(k) = k {
        refresh(sh, &k);
    }
}

/// 写回所有缓存的页，没人映射的（只剩缓存自己的引用）释放掉：`msync`、`munmap`、地址空间释放之后
pub fn sync_all(sh: Sh, gc: bool) {
    let p = pod(sh);
    if p.pcache.pages.is_empty() {
        return;
    }
    let mut keys: Vec<FileKey> = p
        .pcache
        .pages
        .keys()
        .map(|(k, _)| k.clone())
        .filter(|k| !matches!(k, FileKey::Anon(_)))
        .collect();
    keys.dedup();
    for k in &keys {
        writeback(sh, k);
    }
    if gc {
        let p = pod(sh);
        // 还有区域指着的对象（没映射上的页以后还会缺页进来）
        let mut live = alloc::collections::BTreeSet::new();
        for m in &p.mms {
            for v in unsafe { (**m).vmas.iter() } {
                if v.obj != 0 {
                    live.insert(v.obj);
                }
            }
        }
        p.pcache.objs.retain(|id, _| live.contains(id));
        let anon_live: alloc::collections::BTreeSet<u64> = p
            .pcache
            .objs
            .values()
            .filter_map(|k| match k {
                FileKey::Anon(id) => Some(*id),
                _ => None,
            })
            .collect();
        p.pcache.pages.retain(|(k, _), pa| {
            // 文件的页已经写回，没人映射就可以扔（以后再从文件读）；匿名的页只要还有区域指着就得留着
            let keep = crate::mm::refs(*pa) > 1
                || matches!(k, FileKey::Anon(id) if anon_live.contains(id));
            if !keep {
                crate::mm::free(*pa);
            }
            keep
        });
    }
}

/// Pod 结束：写回并释放整个页缓存
pub fn drop_all(sh: Sh) {
    sync_all(sh, false);
    let p = pod(sh);
    for (_, pa) in core::mem::take(&mut p.pcache.pages) {
        crate::mm::free(pa);
    }
}
