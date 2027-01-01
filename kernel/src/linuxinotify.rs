//! inotify（状态机在 `ak_linux::inotify`）：inotify_init / init1、inotify_add_watch、inotify_rm_watch，
//! 描述符能 `read`（阻塞或 O_NONBLOCK）、`poll` / `select` / `epoll`、FIONREAD。
//!
//! 事件在改文件系统的系统调用成功以后发（[`before`] 记下路径和对象原来在不在，[`after`] 按结果发），
//! 覆盖容器自己的文件系统和卷（节点磁盘上的 hostPath / local、控制面那一侧的卷）上这个 Pod 自己做的改动：
//! 创建（open 的 O_CREAT、creat、mkdir、link、symlink）、删除（unlink、rmdir）、改名（rename 系列，
//! MOVED_FROM / MOVED_TO 带同一个 cookie）、写（write 系列、truncate）、读（read 系列）、属性（chmod、chown、
//! utimensat）、打开和关闭（最后一个描述符关掉时 CLOSE_WRITE / CLOSE_NOWRITE）。
//! 别的 Pod、节点自己、控制面对同一个卷的改动不报（没有跨 Pod 的通知）。
use super::{block, pod, LProc};
use ak_linux::errno::*;
use ak_linux::fs::{ExtFile, Files, Obj, O_ACCMODE, O_NONBLOCK, O_RDONLY, O_RDWR, POLLIN};
use ak_linux::inotify::{self as ino, Inotify};
use ak_linux::nr;
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::cell::RefCell;

const O_CLOEXEC: u32 = 0o2000000;
const O_CREAT: u64 = 0o100;
const AT_REMOVEDIR: u64 = 0x200;

pub struct InFd(pub RefCell<Inotify>);

impl ExtFile for InFd {
    fn mode(&self) -> u32 {
        0
    }
    fn as_any(&self) -> &dyn core::any::Any {
        self
    }
}

/// Pod 里所有的 inotify 实例（弱引用：描述符都关了实例就没了）
#[derive(Default)]
pub struct Registry {
    live: Vec<Weak<InFd>>,
}

impl Registry {
    /// 还有活着的 inotify 实例吗（只读：快路径在共享锁下看）
    pub fn active(&self) -> bool {
        self.live.iter().any(|w| w.strong_count() > 0)
    }
    fn each(&mut self, mut f: impl FnMut(&mut Inotify)) {
        self.live.retain(|w| w.strong_count() > 0);
        for w in &self.live {
            if let Some(x) = w.upgrade() {
                f(&mut x.0.borrow_mut());
            }
        }
    }
    fn interested(&mut self, path: &str) -> bool {
        self.live.retain(|w| w.strong_count() > 0);
        self.live
            .iter()
            .filter_map(|w| w.upgrade())
            .any(|x| x.0.borrow().interested(path))
    }
}

/// 描述符指着的 inotify 实例
pub fn of(files: &Files, fd: i32) -> Option<Arc<dyn ExtFile>> {
    let f = files.get(fd).ok()?;
    let b = f.borrow();
    match &b.obj {
        Obj::Ext(x) if x.as_any().is::<InFd>() => Some(x.clone()),
        _ => None,
    }
}

/// inotify_init1(flags)
pub fn init(lp: LProc, flags: u32) -> Result<i64, i32> {
    if flags & !(O_NONBLOCK | O_CLOEXEC) != 0 {
        return Err(EINVAL);
    }
    let x = Arc::new(InFd(RefCell::new(Inotify::new())));
    let p = pod(lp.sh);
    p.inotify.live.push(Arc::downgrade(&x));
    let fl = O_RDWR | (flags & O_NONBLOCK);
    p.fs.install_ext(&mut lp.g().files, x, fl, flags & O_CLOEXEC != 0)
        .map(|fd| fd as i64)
}

fn inst(lp: LProc, fd: i32) -> Result<Arc<dyn ExtFile>, i32> {
    of(&lp.g().files, fd).ok_or_else(|| {
        if lp.g().files.get(fd).is_ok() {
            EINVAL
        } else {
            EBADF
        }
    })
}

/// inotify_add_watch(fd, path, mask)：路径要存在（解析符号链接，IN_DONT_FOLLOW 时不解析最后一级）
pub fn add_watch(lp: LProc, fd: i32, path: &str, mask: u32) -> Result<i64, i32> {
    let x = inst(lp, fd)?;
    let p = pod(lp.sh);
    let r = p.fs.locate(
        &lp.g().files,
        ak_linux::fs::AT_FDCWD,
        path,
        mask & ino::IN_DONT_FOLLOW == 0,
    )?;
    let loc = r.loc.ok_or(ENOENT)?;
    if mask & ino::IN_ONLYDIR != 0 {
        let st = p.fs.stat_loc(
            &mut super::Br {
                host: super::HostRef(lp.sh),
                io: &mut p.io,
            },
            &loc,
        )?;
        if st.mode & 0o170000 != 0o040000 {
            return Err(ENOTDIR);
        }
    }
    let n = x.as_any().downcast_ref::<InFd>().unwrap();
    let wd = n.0.borrow_mut().add_watch(&r.abs, mask)?;
    Ok(wd as i64)
}

/// inotify_rm_watch(fd, wd)
pub fn rm_watch(lp: LProc, fd: i32, wd: i32) -> Result<i64, i32> {
    let x = inst(lp, fd)?;
    let n = x.as_any().downcast_ref::<InFd>().unwrap();
    n.0.borrow_mut().rm_watch(wd)?;
    pod(lp.sh).kick();
    Ok(0)
}

/// read：没有事件时睡到有（O_NONBLOCK 时 EAGAIN）
pub fn read(lp: LProc, fd: i32, x: &Arc<dyn ExtFile>, len: usize) -> Result<Vec<u8>, i32> {
    let n = x.as_any().downcast_ref::<InFd>().unwrap();
    let nb = lp
        .g()
        .files
        .get(fd)
        .is_ok_and(|f| f.borrow().flags & O_NONBLOCK != 0);
    block(lp, None, true, |_| match n.0.borrow_mut().read(len) {
        Ok(v) => Some(Ok(v)),
        Err(EAGAIN) if !nb => None,
        Err(e) => Some(Err(e)),
    })?
}

pub fn poll(x: &Arc<dyn ExtFile>) -> u16 {
    let n = x.as_any().downcast_ref::<InFd>().unwrap();
    if n.0.borrow().queue.is_empty() {
        0
    } else {
        POLLIN
    }
}

/// FIONREAD
pub fn pending_bytes(x: &Arc<dyn ExtFile>) -> usize {
    x.as_any()
        .downcast_ref::<InFd>()
        .map(|n| n.0.borrow().pending_bytes())
        .unwrap_or(0)
}

/// 一次系统调用要发的事件（系统调用之前算好，成功以后发）
pub enum Pend {
    /// 新建了 `path`（`open` 同时也发 IN_OPEN）
    Create(String, bool, bool),
    Open(String),
    Delete(String, bool),
    Move(String, String, bool),
    Attrib(String),
    Modify(String),
    Access(String),
    Close(String, bool),
}

fn abs_at(lp: LProc, dirfd: i32, path: &str) -> Option<(String, bool, bool)> {
    let p = pod(lp.sh);
    let r = p.fs.locate(&lp.g().files, dirfd, path, false).ok()?;
    let (exists, isdir) = match &r.loc {
        Some(ak_linux::fs::Loc::Mem(i)) => (true, p.fs.mem.is_dir(*i)),
        // 卷上的位置解析时不查在不在：问一下卷
        Some(l) => match p.fs.stat_loc(
            &mut super::Br {
                host: super::HostRef(lp.sh),
                io: &mut p.io,
            },
            l,
        ) {
            Ok(s) => (true, s.mode & 0o170000 == 0o040000),
            Err(_) => (false, false),
        },
        None => (false, false),
    };
    Some((r.abs, exists, isdir))
}

/// 描述符打开的普通文件或目录的路径和是不是可写打开的、是不是最后一个引用
fn fd_path(lp: LProc, fd: i32) -> Option<(String, bool, bool)> {
    let f = lp.g().files.get(fd).ok()?;
    let last = Arc::strong_count(&f) <= 2;
    let b = f.borrow();
    match b.obj {
        Obj::Mem(_) | Obj::Vol(..) => Some((b.path.clone(), b.flags & O_ACCMODE != O_RDONLY, last)),
        _ => None,
    }
}

/// 系统调用之前：Pod 里有 inotify 实例、这次调用会改文件系统时，记下要发的事件
pub fn before(lp: LProc, n: u64, x: [u64; 6]) -> Option<Pend> {
    let p = pod(lp.sh);
    if p.inotify.live.is_empty() {
        return None;
    }
    let [a, b, d, e, _f, _] = x;
    let cwd = ak_linux::fs::AT_FDCWD;
    let path_at = |dirfd: i32, va: u64| -> Option<(String, bool, bool)> {
        let s = lp.cstr(va).ok()?;
        abs_at(lp, dirfd, &s)
    };
    let pend = match n {
        nr::OPEN | nr::OPENAT | nr::CREAT => {
            let (dirfd, va, flags) = match n {
                nr::OPEN => (cwd, a, b),
                nr::CREAT => (cwd, a, O_CREAT),
                _ => (a as i32, b, d),
            };
            let (path, exists, isdir) = path_at(dirfd, va)?;
            if flags & O_CREAT != 0 && !exists {
                Pend::Create(path, false, true)
            } else {
                let _ = isdir;
                Pend::Open(path)
            }
        }
        nr::MKDIR => Pend::Create(path_at(cwd, a)?.0, true, false),
        nr::MKDIRAT => Pend::Create(path_at(a as i32, b)?.0, true, false),
        nr::LINK => Pend::Create(path_at(cwd, b)?.0, false, false),
        nr::LINKAT => Pend::Create(path_at(d as i32, e)?.0, false, false),
        nr::SYMLINK => Pend::Create(path_at(cwd, b)?.0, false, false),
        nr::SYMLINKAT => Pend::Create(path_at(b as i32, d)?.0, false, false),
        nr::UNLINK => {
            let (p, _, dir) = path_at(cwd, a)?;
            Pend::Delete(p, dir)
        }
        nr::RMDIR => Pend::Delete(path_at(cwd, a)?.0, true),
        nr::UNLINKAT => {
            let (p, _, dir) = path_at(a as i32, b)?;
            Pend::Delete(p, dir || d & AT_REMOVEDIR != 0)
        }
        nr::RENAME => {
            let (f, _, dir) = path_at(cwd, a)?;
            Pend::Move(f, path_at(cwd, b)?.0, dir)
        }
        nr::RENAMEAT | nr::RENAMEAT2 => {
            let (f, _, dir) = path_at(a as i32, b)?;
            Pend::Move(f, path_at(d as i32, e)?.0, dir)
        }
        nr::CHMOD | nr::CHOWN | nr::LCHOWN => Pend::Attrib(path_at(cwd, a)?.0),
        nr::FCHMODAT | nr::FCHOWNAT => Pend::Attrib(path_at(a as i32, b)?.0),
        nr::UTIMENSAT if b != 0 => Pend::Attrib(path_at(a as i32, b)?.0),
        nr::UTIMENSAT | nr::FCHMOD | nr::FCHOWN => Pend::Attrib(fd_path(lp, a as i32)?.0),
        nr::TRUNCATE => Pend::Modify(path_at(cwd, a)?.0),
        nr::FTRUNCATE | nr::WRITE | nr::PWRITE64 | nr::WRITEV => {
            Pend::Modify(fd_path(lp, a as i32)?.0)
        }
        nr::READ | nr::PREAD64 | nr::READV => Pend::Access(fd_path(lp, a as i32)?.0),
        nr::CLOSE => {
            let (p, w, last) = fd_path(lp, a as i32)?;
            if !last {
                return None;
            }
            Pend::Close(p, w)
        }
        _ => return None,
    };
    let path = match &pend {
        Pend::Create(p, ..)
        | Pend::Open(p)
        | Pend::Delete(p, _)
        | Pend::Attrib(p)
        | Pend::Modify(p)
        | Pend::Access(p)
        | Pend::Close(p, _) => p.clone(),
        Pend::Move(f, t, _) => {
            if pod(lp.sh).inotify.interested(t) {
                return Some(pend);
            }
            f.clone()
        }
    };
    pod(lp.sh).inotify.interested(&path).then_some(pend)
}

static COOKIE: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(1);

/// 系统调用成功以后发事件
pub fn after(lp: LProc, pend: Pend, r: &Result<i64, i32>) {
    let ok = match r {
        Ok(v) => *v >= 0,
        Err(_) => false,
    };
    if !ok {
        return;
    }
    let isdir = |d: bool| if d { ino::IN_ISDIR } else { 0 };
    let reg = &mut pod(lp.sh).inotify;
    match pend {
        Pend::Create(p, dir, opened) => reg.each(|n| {
            n.notify(&p, ino::IN_CREATE | isdir(dir), 0);
            if opened {
                n.notify(&p, ino::IN_OPEN, 0);
            }
        }),
        Pend::Open(p) => reg.each(|n| n.notify(&p, ino::IN_OPEN, 0)),
        Pend::Delete(p, dir) => reg.each(|n| {
            n.notify(&p, ino::IN_DELETE | isdir(dir), 0);
            n.gone(&p);
        }),
        Pend::Move(f, t, dir) => {
            let c = COOKIE.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            reg.each(|n| {
                n.notify(&f, ino::IN_MOVED_FROM | isdir(dir), c);
                n.notify(&t, ino::IN_MOVED_TO | isdir(dir), c);
                n.moved(&f, &t);
            })
        }
        Pend::Attrib(p) => reg.each(|n| n.notify(&p, ino::IN_ATTRIB, 0)),
        Pend::Modify(p) => reg.each(|n| n.notify(&p, ino::IN_MODIFY, 0)),
        Pend::Access(p) => reg.each(|n| n.notify(&p, ino::IN_ACCESS, 0)),
        Pend::Close(p, w) => reg.each(|n| {
            n.notify(
                &p,
                if w {
                    ino::IN_CLOSE_WRITE
                } else {
                    ino::IN_CLOSE_NOWRITE
                },
                0,
            )
        }),
    }
    pod(lp.sh).kick();
}
