//! Linux 程序的文件锁：`fcntl` 的 POSIX 记录锁（F_GETLK / F_SETLK / F_SETLKW）、OFD 锁（F_OFD_GETLK /
//! F_OFD_SETLK / F_OFD_SETLKW）和 `flock(2)`。锁表的语义（范围的拆分合并、冲突、死锁检测）在
//! `ak_linux::flock`；这里决定“是哪个文件”、谁是主人、等锁时怎么睡。
//!
//! - 整个节点一张锁表（[`LOCKS`]，自旋锁，只在查表、改表的那一下拿着）：节点磁盘上的文件（hostPath、local 卷）
//!   按（文件系统, inode）认，所以几个 Pod 共用同一个 hostPath 时互相挡得住，硬链接的两个名字是同一个文件；
//!   Pod 自己的文件（容器的内存文件系统、控制面那一侧的卷、管道、socket）按 Pod 认，别的 Pod 看不到；
//! - POSIX 锁的主人是（Pod, pid）：进程关掉指向这个文件的任何一个描述符（close、dup2 盖掉、execve 关掉
//!   CLOEXEC 的）时放掉它在这个文件上的锁，进程结束、Pod 结束时全部放掉；F_GETLK 报的 l_pid 是同一个 Pod 里
//!   的 pid，别的 Pod 的进程报 0（Linux 对看不到的 pid 名字空间也是 0），OFD 锁报 -1；
//! - OFD 锁和 flock 锁的主人是打开的文件（第一次加锁时给它一个编号），最后一个描述符关掉时放掉；
//! - 等锁（F_SETLKW、不带 LOCK_NB 的 flock）放开 Pod 锁睡在节点的事件上（[`super::block`]），放锁的一方叫醒；
//!   POSIX 锁要等之前先查死锁（EDEADLK），被信号打断返回 EINTR（带 SA_RESTART 时重新执行）。
use super::{block, pod, Br, HostRef, LProc, Sh};
use crate::sync::SpinLock;
use ak_linux::errno::*;
use ak_linux::flock::{self as fl, Class, Lock, Owner, Table};
use ak_linux::fs::{self as lfs, Obj, OpenFile};
use ak_linux::nr;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

/// 锁在哪个文件上
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Key {
    /// 节点磁盘上的文件：(文件系统, inode)
    Disk(usize, u64),
    /// Pod 自己的文件：(Pod, 种类和编号, 路径)
    Pod(u64, u64, String),
}

static LOCKS: SpinLock<Table<Key>> = SpinLock::new(Table::new());
static NEXT_OFD: AtomicU64 = AtomicU64::new(1);
/// 节点的事件（叫醒等锁的线程）：第一次加锁时记下
static RT: SpinLock<Option<&'static dyn ak_agent::Runtime>> = SpinLock::new(None);

fn ns(sh: Sh) -> u64 {
    sh as u64
}

/// 锁表变了：有人在等时叫醒所有等事件的线程（它们各自重新试）
fn wake(changed: bool) {
    if !changed {
        return;
    }
    let waiting = LOCKS.lock().waiting();
    if waiting > 0 {
        let rt = *RT.lock();
        if let Some(rt) = rt {
            rt.notify();
        }
    }
}

/// 打开的文件没了（最后一个描述符关掉）：放掉它的 OFD 锁和 flock 锁
fn ofd_dropped(id: u64) {
    let changed = LOCKS.lock().release(Owner::Ofd(id));
    wake(changed);
}

fn ofd_owner(f: &ak_linux::sync::Lk<OpenFile>) -> Owner {
    let mut f = f.borrow_mut();
    if f.lock_id == 0 {
        f.lock_id = NEXT_OFD.fetch_add(1, Ordering::Relaxed);
        f.on_drop = Some(ofd_dropped);
    }
    Owner::Ofd(f.lock_id)
}

/// 打开的文件指着哪个文件
fn key_of(sh: Sh, f: &OpenFile) -> Key {
    let p = pod(sh);
    let n = ns(sh);
    match &f.obj {
        Obj::Mem(ino) => Key::Pod(n, *ino as u64, String::new()),
        Obj::Vol(m, rel) => {
            let id = p.fs.mounts[*m].id;
            let br = Br {
                host: HostRef(sh),
                io: &mut p.io,
            };
            if let Some(full) = br.local_full(id, rel) {
                let cred = br.io.cred;
                if let (Some(fsid), Ok(st)) =
                    (crate::vfs::fs_id(&full), crate::vfs::stat(&full, cred))
                {
                    return Key::Disk(fsid, st.ino as u64);
                }
            }
            Key::Pod(n, (1 << 32) | id as u64, rel.clone())
        }
        Obj::Dev(d) => Key::Pod(n, (2 << 32) | *d as u64, String::new()),
        Obj::PipeR(x, _) | Obj::PipeW(x, _) => {
            Key::Pod(n, 3 << 32, format!("{:p}", alloc::sync::Arc::as_ptr(x)))
        }
        Obj::Ext(x) => Key::Pod(
            n,
            4 << 32,
            format!("{:p}", alloc::sync::Arc::as_ptr(x) as *const u8),
        ),
    }
}

fn remember_rt(sh: Sh) {
    let mut r = RT.lock();
    if r.is_none() {
        *r = Some(pod(sh).rt);
    }
}

/// 这个进程现在拿着 POSIX 锁吗（快路径关描述符之前看：拿着时走慢路径放锁）
pub fn holds(sh: Sh, pid: u32) -> bool {
    LOCKS.lock().holds(Owner::Posix(ns(sh), pid))
}

/// 进程（线程组 `pid`）关掉描述符 `fd` 之前：它在这个文件上的 POSIX 锁都放掉
pub fn closing(lp: LProc, fd: i32) {
    closing_pid(lp.sh, lp.pid(), lp, fd);
}

fn closing_pid(sh: Sh, pid: u32, lp: LProc, fd: i32) {
    let owner = Owner::Posix(ns(sh), pid);
    if !LOCKS.lock().holds(owner) {
        return;
    }
    let Ok(f) = lp.g().files.get(fd) else {
        return;
    };
    let k = key_of(sh, &f.borrow());
    let changed = LOCKS.lock().release_on(&k, owner);
    wake(changed);
}

/// execve 要关掉 CLOEXEC 的描述符：先放掉它们指着的文件上的 POSIX 锁
pub fn exec_closing(lp: LProc) {
    if !LOCKS.lock().holds(Owner::Posix(ns(lp.sh), lp.pid())) {
        return;
    }
    let fds: Vec<i32> = lp
        .g()
        .files
        .fds
        .iter()
        .enumerate()
        .filter(|(_, f)| f.as_ref().is_some_and(|f| f.cloexec))
        .map(|(i, _)| i as i32)
        .collect();
    for fd in fds {
        closing(lp, fd);
    }
}

/// 进程结束：放掉它所有的 POSIX 锁
pub fn process_gone(sh: Sh, pid: u32) {
    let changed = LOCKS.lock().release(Owner::Posix(ns(sh), pid));
    wake(changed);
}

/// Pod 结束：放掉它的进程的 POSIX 锁（OFD 锁随着打开的文件放掉）
pub fn pod_gone(sh: Sh) {
    let changed = LOCKS.lock().release_ns(ns(sh));
    wake(changed);
}

/// 一把锁现在有多少（`/proc/locks` 和测试用）
pub fn proc_locks(sh: Sh) -> String {
    let t = LOCKS.lock();
    let mut s = String::new();
    for (i, (k, l)) in t.all().iter().enumerate() {
        // 别的 Pod 的文件看不到
        let (dev, ino) = match k {
            Key::Disk(fs, ino) => ((*fs as u64 >> 4) & 0xff, *ino),
            Key::Pod(n, kind, _) if *n == ns(sh) => (0, *kind & 0xffff_ffff),
            Key::Pod(..) => continue,
        };
        let (class, pid) = match (l.class, l.owner) {
            (Class::Flock, _) => ("FLOCK ", -1i64),
            (_, Owner::Ofd(_)) => ("OFDLCK", -1),
            (_, Owner::Posix(n, p)) => ("POSIX ", if n == ns(sh) { p as i64 } else { 0 }),
        };
        let end = if l.end == fl::EOF {
            "EOF".into()
        } else {
            format!("{}", l.end)
        };
        s.push_str(&format!(
            "{}: {class} ADVISORY  {} {pid} 00:{dev:02x}:{ino} {} {end}\n",
            i + 1,
            if l.write { "WRITE" } else { "READ " },
            l.start
        ));
    }
    s
}

/// 描述符指着的文件的长度（SEEK_END 用）
fn size_of(lp: LProc, fd: i32) -> Result<u64, i32> {
    let p = pod(lp.sh);
    let mut br = Br {
        host: HostRef(lp.sh),
        io: &mut p.io,
    };
    Ok(p.fs.fstat(&mut br, &lp.g().files, fd)?.size)
}

/// 等锁：拿到了 Ok，死锁 EDEADLK，被信号打断 EINTR
fn wait_for(lp: LProc, k: &Key, req: Lock, restart: u64) -> Result<(), i32> {
    let r = block(lp, None, true, |_| {
        let mut t = LOCKS.lock();
        match t.set(k, req, false) {
            Ok(()) => {
                t.wait_end(req.owner);
                Some(Ok(()))
            }
            Err(_) if t.would_deadlock(k, &req) => {
                t.wait_end(req.owner);
                Some(Err(EDEADLK))
            }
            Err(_) => {
                t.wait_begin(k, req);
                None
            }
        }
    });
    match r {
        Ok(r) => r,
        Err(e) => {
            LOCKS.lock().wait_end(req.owner);
            if e == EINTR {
                lp.t().restart = Some(restart);
            }
            Err(e)
        }
    }
}

/// fcntl 的 F_GETLK / F_SETLK / F_SETLKW / F_OFD_GETLK / F_OFD_SETLK / F_OFD_SETLKW（`arg` 是 `struct flock`）
pub fn fcntl(lp: LProc, fd: i32, cmd: u64, arg: u64) -> Result<i64, i32> {
    let sh = lp.sh;
    remember_rt(sh);
    let file = lp.g().files.get(fd)?;
    let raw = lp.rd(arg, 32)?;
    let ty = i16::from_le_bytes([raw[0], raw[1]]);
    let whence = i16::from_le_bytes([raw[2], raw[3]]);
    let start = i64::from_le_bytes(raw[8..16].try_into().unwrap());
    let len = i64::from_le_bytes(raw[16..24].try_into().unwrap());
    let upid = i32::from_le_bytes(raw[24..28].try_into().unwrap());
    let ofd = matches!(cmd, fl::F_OFD_GETLK | fl::F_OFD_SETLK | fl::F_OFD_SETLKW);
    if ofd && upid != 0 {
        return Err(EINVAL);
    }
    if !matches!(ty, fl::F_RDLCK | fl::F_WRLCK | fl::F_UNLCK) {
        return Err(EINVAL);
    }
    let base = match whence {
        0 => 0,
        1 => file.borrow().off as i64,
        2 => size_of(lp, fd)? as i64,
        _ => return Err(EINVAL),
    };
    let (s, e) = fl::range(base, start, len)?;
    let owner = if ofd {
        ofd_owner(&file)
    } else {
        Owner::Posix(ns(sh), lp.pid())
    };
    let req = Lock {
        start: s,
        end: e,
        write: ty == fl::F_WRLCK,
        owner,
        class: Class::Record,
    };
    let k = key_of(sh, &file.borrow());
    if matches!(cmd, fl::F_GETLK | fl::F_OFD_GETLK) {
        if ty == fl::F_UNLCK {
            return Err(EINVAL);
        }
        let c = LOCKS.lock().conflict(&k, &req);
        let mut out = raw.clone();
        match c {
            None => out[0..2].copy_from_slice(&fl::F_UNLCK.to_le_bytes()),
            Some(c) => {
                let t = if c.write { fl::F_WRLCK } else { fl::F_RDLCK };
                out[0..2].copy_from_slice(&t.to_le_bytes());
                out[2..4].copy_from_slice(&0i16.to_le_bytes());
                let (cs, cl) = c.start_len();
                out[8..16].copy_from_slice(&cs.to_le_bytes());
                out[16..24].copy_from_slice(&cl.to_le_bytes());
                let pid: i32 = match c.owner {
                    Owner::Ofd(_) => -1,
                    Owner::Posix(n, p) if n == ns(sh) => p as i32,
                    Owner::Posix(..) => 0,
                };
                out[24..28].copy_from_slice(&pid.to_le_bytes());
            }
        }
        lp.wr(arg, &out)?;
        return Ok(0);
    }
    // 读锁要读打开、写锁要写打开（和 Linux 一样，不然 EBADF）
    let acc = file.borrow().flags & lfs::O_ACCMODE;
    if (ty == fl::F_RDLCK && acc == lfs::O_WRONLY) || (ty == fl::F_WRLCK && acc == lfs::O_RDONLY) {
        return Err(EBADF);
    }
    if ty == fl::F_UNLCK {
        let _ = LOCKS.lock().set(&k, req, true);
        wake(true);
        return Ok(0);
    }
    let r = LOCKS.lock().set(&k, req, false);
    if r.is_ok() {
        // 读锁换写锁、换范围：别人可能在等被放掉的那一段
        wake(true);
        return Ok(0);
    }
    if matches!(cmd, fl::F_SETLK | fl::F_OFD_SETLK) {
        return Err(EAGAIN);
    }
    wait_for(lp, &k, req, nr::FCNTL).map(|_| 0)
}

/// flock(2)
pub fn flock(lp: LProc, fd: i32, op: u32) -> Result<i64, i32> {
    let sh = lp.sh;
    remember_rt(sh);
    let file = lp.g().files.get(fd)?;
    let nb = op & fl::LOCK_NB != 0;
    let (write, unlock) = match op & !fl::LOCK_NB {
        fl::LOCK_SH => (false, false),
        fl::LOCK_EX => (true, false),
        fl::LOCK_UN => (false, true),
        _ => return Err(EINVAL),
    };
    let req = Lock {
        start: 0,
        end: fl::EOF,
        write,
        owner: ofd_owner(&file),
        class: Class::Flock,
    };
    let k = key_of(sh, &file.borrow());
    if unlock {
        let _ = LOCKS.lock().set(&k, req, true);
        wake(true);
        return Ok(0);
    }
    if LOCKS.lock().set(&k, req, false).is_ok() {
        wake(true);
        return Ok(0);
    }
    if nb {
        return Err(EAGAIN);
    }
    wait_for(lp, &k, req, nr::FLOCK).map(|_| 0)
}
