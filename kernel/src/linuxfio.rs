//! 文件描述符的快路径：只拿 Pod 的共享锁处理的 read / write / pread64 / pwrite64 / readv / writev / lseek /
//! fstat / close / dup / dup2 / dup3 / fcntl（描述符标志、状态标志、F_DUPFD）/ pipe / pipe2，和连上的 AF_UNIX
//! socket 上不带地址、不带控制消息的 read / write / recvfrom / sendto，所以同一个 Pod 的几个线程、几个进程（fork
//! 以后共用管道、socket 和打开的文件）在几个 CPU 上同时读写管道、socket 和文件。
//!
//! 共享锁下碰的东西各有各的锁（锁的顺序从前到后）：
//! - 描述符表：线程组（进程）自己的 [`super::Group::files_lk`]（同一个进程的线程共用描述符表；fork 出来的进程
//!   各有一张，打开的文件共享）；
//! - 打开的文件（偏移、标志）和管道：它们自己的锁（`ak_linux::sync::Lk`，fork / dup 以后几个描述符共用）；
//! - 容器的内存文件系统：[`super::Pod::fs_lk`]（睡眠锁：内存文件系统的读写在它下面做）；节点磁盘上的卷走 VFS
//!   自己的锁，不拿它；
//! - Pod 的输出（标准输出、标准错误）：[`super::Pod::out_lk`]。
//!
//! 独占锁下（慢路径：fork、exec、exit、信号……）没有快路径在跑，照旧直接用这些对象。快路径做不了的（要补页、
//! 控制面那一侧的卷、标准输入、socket 和别的内核对象、inotify 在看、有共享文件映射、要放 POSIX 文件锁、strace）
//! 返回 None：什么都还没改，调用方换成独占锁按慢路径重做。空管道的读、满管道的写在共享锁下睡
//! （[`super::block_shared`]，状态变了的一方叫醒），所以管道两头的线程不用为了等对方去抢独占锁。
use super::{block_shared, fast_rd, fast_wr, fs_err, pod, send_thread, upgrade, LProc, Mode, Sh};
use crate::paging::W;
use ak_linux::errno::*;
use ak_linux::fs::{self as lfs, FileRef, Loc, Obj, O_ACCMODE, O_APPEND, O_NONBLOCK, O_RDONLY};
use ak_linux::memfs::{Dev, Node};
use ak_linux::nr;
use ak_linux::signal::{self as sig, Info};
use ak_proto::akfs2::{O_APPEND as V_O_APPEND, O_CREATE};
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

/// 快路径处理的系统调用
pub const NRS: [u64; 17] = [
    nr::SENDTO,
    nr::RECVFROM,
    nr::READ,
    nr::WRITE,
    nr::PREAD64,
    nr::PWRITE64,
    nr::READV,
    nr::WRITEV,
    nr::LSEEK,
    nr::FSTAT,
    nr::CLOSE,
    nr::DUP,
    nr::DUP2,
    nr::DUP3,
    nr::FCNTL,
    nr::PIPE,
    nr::PIPE2,
];

/// 描述符指着什么（快路径能处理的几种）
enum Kind {
    Pipe,
    Mem(u32),
    /// 节点磁盘上的卷（hostPath / local）：VFS 里的完整路径、是不是只读挂的
    Vol(String, bool),
    Dev(Dev),
    /// AF_UNIX socket（linuxunix.rs）
    Unix(alloc::sync::Arc<dyn lfs::ExtFile>),
}

/// 节点磁盘上的卷里的完整路径（控制面那一侧的卷是 None：要等控制面，走慢路径）
fn local_path(sh: Sh, id: usize, rel: &str) -> Option<String> {
    let lm = pod(sh).io.local.get(id)?;
    let prefix = lm.prefix.trim_end_matches('/');
    Some(if rel.is_empty() {
        prefix.to_string()
    } else {
        format!("{prefix}/{rel}")
    })
}

fn kind(sh: Sh, f: &FileRef) -> Option<Kind> {
    let p = pod(sh);
    let o = f.borrow();
    Some(match &o.obj {
        Obj::PipeR(..) | Obj::PipeW(..) => Kind::Pipe,
        // 有共享的文件映射时读写之前要写回映射的页（linuxmm.rs）：走慢路径
        Obj::Mem(ino) if p.pcache.pages() == 0 => Kind::Mem(*ino),
        Obj::Vol(m, rel) if p.pcache.pages() == 0 => {
            let mnt = &p.fs.mounts[*m];
            Kind::Vol(local_path(sh, mnt.id, rel)?, mnt.ro)
        }
        Obj::Dev(d) if *d != Dev::Stdin => Kind::Dev(*d),
        Obj::Ext(x) if super::unixsock::is_unix(x) => Kind::Unix(x.clone()),
        _ => return None,
    })
}

/// 描述符表里的打开的文件（拿着描述符表的锁看一眼）
fn get(lp: LProc, fd: i32) -> Result<FileRef, i32> {
    let g = lp.g();
    let _l = g.files_lk.borrow();
    g.files.get(fd)
}

/// 用户的缓冲区都映射着、可写吗（管道里读走的数据放不进去就丢了，所以先看；写时复制、没补的页走慢路径）
fn writable(lp: LProc, iov: &[(u64, usize)]) -> bool {
    let m = lp.m();
    m.lk.read();
    let mut ok = true;
    'all: for &(va, len) in iov {
        if len == 0 {
            continue;
        }
        let Some(end) = va.checked_add(len as u64) else {
            ok = false;
            break;
        };
        let mut a = va & !0xfff;
        while a < end {
            match m.asp.translate(a) {
                Some((_, f)) if f & W != 0 => {}
                _ => {
                    ok = false;
                    break 'all;
                }
            }
            a += 4096;
        }
    }
    m.lk.read_unlock();
    ok
}

/// 读到的数据按 iovec 放进用户的缓冲区
fn scatter(lp: LProc, iov: &[(u64, usize)], data: &[u8]) -> Result<(), i32> {
    let mut off = 0;
    for &(base, len) in iov {
        if off >= data.len() {
            break;
        }
        let k = len.min(data.len() - off);
        fast_wr(lp, base, &data[off..off + k]).map_err(|_| EFAULT)?;
        off += k;
    }
    Ok(())
}

fn iovecs(lp: LProc, va: u64, n: u64) -> Option<Result<Vec<(u64, usize)>, i32>> {
    if n > 1024 {
        return Some(Err(EINVAL));
    }
    let raw = fast_rd(lp, va, n as usize * 16)?;
    Some(Ok((0..n as usize)
        .map(|i| {
            (
                u64::from_le_bytes(raw[i * 16..i * 16 + 8].try_into().unwrap()),
                u64::from_le_bytes(raw[i * 16 + 8..i * 16 + 16].try_into().unwrap()) as usize,
            )
        })
        .collect()))
}

/// 快路径里给 `ak_linux::fs` 的宿主：只有节点磁盘上的卷（走 VFS）、输出、随机数和时间；
/// 控制面那一侧的卷和标准输入这里不会碰到（[`kind`] 把它们留给慢路径）
struct FastHost(Sh);

impl lfs::Host for FastHost {
    fn vstat(&mut self, m: usize, rel: &str) -> Result<lfs::VStat, i32> {
        use ak_proto::akfs2::{S_IFLNK, S_IFMT, S_IFSOCK};
        let full = local_path(self.0, m, rel).ok_or(EIO)?;
        let st = crate::vfs::stat(&full, pod(self.0).io.cred).map_err(|e| fs_err(&e))?;
        Ok(lfs::VStat {
            dir: st.is_dir(),
            size: st.size,
            mode: st.mode & 0o7777,
            uid: st.uid,
            gid: st.gid,
            mtime: st.mtime,
            ino: st.ino as u64 + 0x1_0000_0000,
            link: st.mode & S_IFMT == S_IFLNK,
            nlink: st.nlink,
            sock: st.mode & S_IFMT == S_IFSOCK,
            atime: st.atime,
            ctime: st.ctime,
        })
    }
    fn vread(&mut self, m: usize, rel: &str, off: u64, len: usize) -> Result<Vec<u8>, i32> {
        let full = local_path(self.0, m, rel).ok_or(EIO)?;
        crate::vfs::read_at(&full, off, len, pod(self.0).io.cred).map_err(|e| fs_err(&e))
    }
    fn vwrite(
        &mut self,
        _m: usize,
        _rel: &str,
        _off: u64,
        _data: &[u8],
        _flags: u32,
        _mode: u32,
    ) -> Result<usize, i32> {
        Err(EIO)
    }
    fn vlist(&mut self, _m: usize, _rel: &str) -> Result<Vec<(String, bool)>, i32> {
        Err(EIO)
    }
    fn vmkdir(&mut self, _m: usize, _rel: &str, _mode: u32) -> Result<(), i32> {
        Err(EIO)
    }
    fn vremove(&mut self, _m: usize, _rel: &str) -> Result<(), i32> {
        Err(EIO)
    }
    fn vchmod(&mut self, _m: usize, _rel: &str, _mode: u32) -> Result<(), i32> {
        Err(EIO)
    }
    fn out(&mut self, _fd: u8, data: &[u8]) -> Result<usize, i32> {
        out(self.0, data);
        Ok(data.len())
    }
    fn stdin(&mut self, _max: usize) -> Result<Vec<u8>, i32> {
        Err(EIO)
    }
    fn random(&mut self, buf: &mut [u8]) {
        crate::rng::fill(buf);
    }
    fn now(&self) -> u64 {
        crate::rtc::unix_now()
    }
}

/// 快路径入口：处理了返回 Some(结果)；None 时什么都还没改（调用方走慢路径）
pub fn fast(lp: LProc, n: u64, x: [u64; 6], mode: &mut Mode) -> Option<Result<i64, i32>> {
    let p = pod(lp.sh);
    // inotify 要在文件操作前后记事件（linuxinotify.rs）：走慢路径
    if p.strace || p.inotify.active() {
        return None;
    }
    let [a, b, d, e, _, _] = x;
    let fd = a as i32;
    match n {
        nr::READ | nr::PREAD64 => {
            let at = (n == nr::PREAD64).then_some(e);
            read(lp, fd, &[(b, d as usize)], at, mode, n)
        }
        nr::READV => {
            let iov = match iovecs(lp, b, d)? {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            read(lp, fd, &iov, None, mode, n)
        }
        nr::WRITE | nr::PWRITE64 => {
            let at = (n == nr::PWRITE64).then_some(e);
            let data = fast_rd(lp, b, (d as usize).min(1 << 20))?;
            write(lp, fd, &data, at, mode, n)
        }
        nr::WRITEV => {
            let iov = match iovecs(lp, b, d)? {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            // 拼成一次写（管道上不会被别的写插进来），和慢路径一样每段最多 1 MiB、一共 4 MiB 左右
            let mut all = Vec::new();
            for (base, len) in &iov {
                if *len > 0 {
                    all.extend(fast_rd(lp, *base, (*len).min(1 << 20))?);
                }
                if all.len() > 4 << 20 {
                    break;
                }
            }
            write(lp, fd, &all, None, mode, n)
        }
        nr::SENDTO | nr::RECVFROM => {
            // 不带地址、只带 MSG_DONTWAIT / MSG_NOSIGNAL 的：和 write / read 一样（只有 AF_UNIX socket 走快路径）
            const MSG_DONTWAIT: u64 = 0x40;
            const MSG_NOSIGNAL: u64 = 0x4000;
            if x[4] != 0 || e & !(MSG_DONTWAIT | MSG_NOSIGNAL) != 0 {
                return None;
            }
            let f = match get(lp, fd) {
                Ok(f) => f,
                Err(err) => return Some(Err(err)),
            };
            let Some(Kind::Unix(s)) = kind(lp.sh, &f) else {
                return None;
            };
            let nb = f.borrow().flags & O_NONBLOCK != 0 || e & MSG_DONTWAIT != 0;
            if n == nr::SENDTO {
                let data = fast_rd(lp, b, (d as usize).min(1 << 20))?;
                Some(
                    super::unixsock::fast_send(lp, &s, &data, nb, e & MSG_NOSIGNAL != 0, mode)
                        .map(|k| k as i64),
                )
            } else {
                let iov = [(b, d as usize)];
                if !writable(lp, &iov) {
                    return None;
                }
                let data = match super::unixsock::fast_recv(lp, &s, d as usize, nb, mode, n)? {
                    Ok(v) => v,
                    Err(err) => return Some(Err(err)),
                };
                Some(scatter(lp, &iov, &data).map(|_| data.len() as i64))
            }
        }
        nr::LSEEK => lseek(lp, fd, b as i64, d as u32),
        nr::FSTAT => fstat(lp, fd, b),
        nr::CLOSE => close(lp, fd),
        nr::DUP => {
            let g = lp.g();
            let _l = g.files_lk.borrow_mut();
            Some(
                g.files
                    .get(fd)
                    .and_then(|f| g.files.install(f, false, 0))
                    .map(|v| v as i64),
            )
        }
        nr::DUP2 | nr::DUP3 => dup2(lp, n, fd, b as i32, d as u32),
        nr::FCNTL => fcntl(lp, fd, b, d),
        nr::PIPE | nr::PIPE2 => {
            let flags = if n == nr::PIPE2 { b as u32 } else { 0 };
            let g = lp.g();
            let r = {
                let _l = g.files_lk.borrow_mut();
                g.files.install_pipe(flags)
            };
            let (r, w) = match r {
                Ok(x) => x,
                Err(e) => return Some(Err(e)),
            };
            let mut buf = [0u8; 8];
            buf[..4].copy_from_slice(&r.to_le_bytes());
            buf[4..].copy_from_slice(&w.to_le_bytes());
            if fast_wr(lp, a, &buf).is_err() {
                // 放不进去：两头关掉，慢路径重做（它会补页或者报 EFAULT）
                let (x, y) = {
                    let _l = g.files_lk.borrow_mut();
                    let x = g.files.fds.get_mut(r as usize).and_then(|s| s.take());
                    let y = g.files.fds.get_mut(w as usize).and_then(|s| s.take());
                    (x, y)
                };
                drop((x, y));
                return None;
            }
            Some(Ok(0))
        }
        _ => None,
    }
}

fn read(
    lp: LProc,
    fd: i32,
    iov: &[(u64, usize)],
    at: Option<u64>,
    mode: &mut Mode,
    n: u64,
) -> Option<Result<i64, i32>> {
    let f = match get(lp, fd) {
        Ok(f) => f,
        Err(e) => return Some(Err(e)),
    };
    let k = kind(lp.sh, &f)?;
    if f.borrow().flags & O_ACCMODE == lfs::O_WRONLY {
        return Some(Err(EBADF));
    }
    if !writable(lp, iov) {
        return None;
    }
    let len = iov.iter().map(|x| x.1).sum::<usize>().min(16 << 20);
    let data: Vec<u8> = match k {
        Kind::Unix(s) => {
            if at.is_some() {
                return None;
            }
            let nb = f.borrow().flags & O_NONBLOCK != 0;
            match super::unixsock::fast_recv(lp, &s, len, nb, mode, n)? {
                Ok(d) => d,
                Err(e) => return Some(Err(e)),
            }
        }
        Kind::Pipe => {
            let (nb, pipe) = {
                let o = f.borrow();
                match &o.obj {
                    Obj::PipeR(p, _) => (o.flags & O_NONBLOCK != 0, p.clone()),
                    _ => return Some(Err(EBADF)),
                }
            };
            let r = block_shared(lp, mode, None, true, |_| {
                match pipe.borrow_mut().read_some(len) {
                    Err(EAGAIN) if !nb => None,
                    r => Some(r),
                }
            });
            match r {
                Ok(Ok(d)) => {
                    // 读走了：等着往满管道里写的可以接着写
                    if !d.is_empty() {
                        pod(lp.sh).kick();
                    }
                    d
                }
                Ok(Err(e)) => return Some(Err(e)),
                Err(EINTR) => {
                    lp.t().restart = Some(n);
                    return Some(Err(EINTR));
                }
                Err(e) => return Some(Err(e)),
            }
        }
        Kind::Mem(ino) => {
            let mut o = f.borrow_mut();
            let off = at.unwrap_or(o.off);
            let p = pod(lp.sh);
            p.fs_lk.lock();
            let r = match p.fs.mem.get(ino).map(|i| &i.node) {
                Some(Node::File(d)) => {
                    let s = (off as usize).min(d.len());
                    Ok(d[s..(s + len).min(d.len())].to_vec())
                }
                Some(Node::Dir(_)) => Err(EISDIR),
                Some(_) => Err(EINVAL),
                None => Err(EBADF),
            };
            p.fs_lk.unlock();
            let d = match r {
                Ok(d) => d,
                Err(e) => return Some(Err(e)),
            };
            if at.is_none() {
                o.off = off + d.len() as u64;
            }
            d
        }
        Kind::Vol(path, _) => {
            let mut o = f.borrow_mut();
            let off = at.unwrap_or(o.off);
            let cred = pod(lp.sh).io.cred;
            match crate::vfs::read_at(&path, off, len, cred) {
                Ok(d) => {
                    if at.is_none() {
                        o.off = off + d.len() as u64;
                    }
                    d
                }
                Err(e) => return Some(Err(fs_err(&e))),
            }
        }
        Kind::Dev(d) => match d {
            Dev::Null | Dev::Stdout | Dev::Stderr | Dev::Stdin => Vec::new(),
            Dev::Zero | Dev::Full => alloc::vec![0; len.min(1 << 20)],
            Dev::Random => {
                let mut b = alloc::vec![0; len.min(1 << 20)];
                crate::rng::fill(&mut b);
                b
            }
        },
    };
    Some(scatter(lp, iov, &data).map(|_| data.len() as i64))
}

/// 写进 Pod 的输出（标准输出、标准错误；超过上限时记下，tick 的时候结束 Pod）
fn out(sh: Sh, data: &[u8]) {
    let p = pod(sh);
    let _l = p.out_lk.lock();
    if p.io.out.len() + data.len() > p.io.max_out {
        p.io.overflow = true;
    }
    p.io.out.push_str(&String::from_utf8_lossy(data));
}

fn write(
    lp: LProc,
    fd: i32,
    data: &[u8],
    at: Option<u64>,
    mode: &mut Mode,
    n: u64,
) -> Option<Result<i64, i32>> {
    let f = match get(lp, fd) {
        Ok(f) => f,
        Err(e) => return Some(Err(e)),
    };
    let k = kind(lp.sh, &f)?;
    let acc = f.borrow().flags & O_ACCMODE;
    if acc == O_RDONLY && !matches!(k, Kind::Dev(Dev::Stdout | Dev::Stderr)) {
        return Some(Err(EBADF));
    }
    let append = f.borrow().flags & O_APPEND != 0;
    let r: Result<usize, i32> = match k {
        Kind::Pipe => return pipe_write(lp, &f, data, mode, n),
        Kind::Unix(s) => {
            if at.is_some() {
                return None;
            }
            let nb = f.borrow().flags & O_NONBLOCK != 0;
            super::unixsock::fast_send(lp, &s, data, nb, false, mode)
        }
        Kind::Mem(ino) => {
            let mut o = f.borrow_mut();
            let p = pod(lp.sh);
            let now = crate::rtc::unix_now();
            p.fs_lk.lock();
            let off = match at {
                Some(x) => x,
                None if append => p.fs.mem.get(ino).map(|i| i.size()).unwrap_or(0),
                None => o.off,
            };
            let r = p.fs.mem.write_at(ino, off, data, now);
            p.fs_lk.unlock();
            if let (Ok(k), None) = (&r, at) {
                o.off = off + *k as u64;
            }
            r
        }
        Kind::Vol(path, ro) => {
            if ro {
                return Some(Err(EROFS));
            }
            let mut o = f.borrow_mut();
            let cred = pod(lp.sh).io.cred;
            let (off, flags) = match at {
                Some(x) => (x, O_CREATE),
                None if append => (0, O_CREATE | V_O_APPEND),
                None => (o.off, O_CREATE),
            };
            match crate::vfs::write_at(&path, off, data, flags, 0o644, cred) {
                Ok(k) => {
                    if at.is_none() {
                        o.off = if append {
                            crate::vfs::stat(&path, cred).map(|s| s.size).unwrap_or(0)
                        } else {
                            off + k as u64
                        };
                    }
                    Ok(k)
                }
                Err(e) => Err(fs_err(&e)),
            }
        }
        Kind::Dev(d) => match d {
            Dev::Null | Dev::Zero | Dev::Random => Ok(data.len()),
            Dev::Full => Err(ENOSPC),
            Dev::Stdout | Dev::Stdin | Dev::Stderr => {
                out(lp.sh, data);
                Ok(data.len())
            }
        },
    };
    Some(r.map(|k| k as i64))
}

/// 管道的写：满了（没开 O_NONBLOCK）睡到写得进去；读端都关了是 EPIPE 并且给这个线程发 SIGPIPE
fn pipe_write(
    lp: LProc,
    f: &FileRef,
    data: &[u8],
    mode: &mut Mode,
    n: u64,
) -> Option<Result<i64, i32>> {
    let (nb, pipe) = {
        let o = f.borrow();
        match &o.obj {
            Obj::PipeW(p, _) => (o.flags & O_NONBLOCK != 0, p.clone()),
            _ => return Some(Err(EBADF)),
        }
    };
    let mut done = 0;
    loop {
        let r = block_shared(lp, mode, None, true, |_| {
            match pipe.borrow_mut().write_some(&data[done..]) {
                Err(EAGAIN) if !nb => None,
                r => Some(r),
            }
        });
        match r {
            Ok(Ok(k)) => {
                done += k;
                pod(lp.sh).kick();
                if done >= data.len() || k == 0 || nb {
                    return Some(Ok(done as i64));
                }
            }
            Ok(Err(EPIPE)) => {
                // 发信号要独占锁
                upgrade(lp.sh, mode);
                send_thread(
                    lp.sh,
                    lp.tid(),
                    sig::SIGPIPE,
                    Info {
                        signo: sig::SIGPIPE,
                        code: sig::SI_USER,
                        pid: lp.pid(),
                        ..Info::default()
                    },
                );
                return Some(if done > 0 {
                    Ok(done as i64)
                } else {
                    Err(EPIPE)
                });
            }
            Ok(Err(e)) => return Some(if done > 0 { Ok(done as i64) } else { Err(e) }),
            Err(EINTR) if done > 0 => return Some(Ok(done as i64)),
            Err(EINTR) => {
                lp.t().restart = Some(n);
                return Some(Err(EINTR));
            }
            Err(e) => return Some(Err(e)),
        }
    }
}

fn lseek(lp: LProc, fd: i32, off: i64, whence: u32) -> Option<Result<i64, i32>> {
    let f = match get(lp, fd) {
        Ok(f) => f,
        Err(e) => return Some(Err(e)),
    };
    let size = match kind(lp.sh, &f)? {
        Kind::Pipe | Kind::Unix(_) => return Some(Err(ESPIPE)),
        Kind::Mem(ino) => {
            let p = pod(lp.sh);
            p.fs_lk.lock();
            let s = p.fs.mem.get(ino).map(|i| i.size()).unwrap_or(0);
            p.fs_lk.unlock();
            s
        }
        Kind::Vol(path, _) => match crate::vfs::stat(&path, pod(lp.sh).io.cred) {
            Ok(s) => s.size,
            Err(e) => return Some(Err(fs_err(&e))),
        },
        Kind::Dev(_) => 0,
    };
    let mut o = f.borrow_mut();
    let new = match whence {
        0 => off,
        1 => o.off as i64 + off,
        2 => size as i64 + off,
        _ => return Some(Err(EINVAL)),
    };
    if new < 0 {
        return Some(Err(EINVAL));
    }
    o.seek(new as u64, whence == 0 && off == 0);
    Some(Ok(new))
}

fn fstat(lp: LProc, fd: i32, buf: u64) -> Option<Result<i64, i32>> {
    let f = match get(lp, fd) {
        Ok(f) => f,
        Err(e) => return Some(Err(e)),
    };
    let sh = lp.sh;
    let st = match kind(sh, &f)? {
        Kind::Mem(ino) => {
            let p = pod(sh);
            p.fs_lk.lock();
            let r = p.fs.stat_mem(ino);
            p.fs_lk.unlock();
            r
        }
        Kind::Vol(..) => {
            // 节点磁盘上的卷：和慢路径同一份 stat（VStat → Stat），只找 VFS
            let (m, rel) = match &f.borrow().obj {
                Obj::Vol(m, r) => (*m, r.clone()),
                _ => return None,
            };
            let mut h = FastHost(sh);
            pod(sh).fs.stat_loc(&mut h, &Loc::Vol(m, rel))
        }
        Kind::Pipe | Kind::Dev(_) | Kind::Unix(_) => {
            let files = lfs::Files {
                fds: alloc::vec![Some(lfs::Fd {
                    file: f.clone(),
                    cloexec: false
                })],
                cwd: String::new(),
                umask: 0,
            };
            let mut h = FastHost(sh);
            pod(sh).fs.fstat(&mut h, &files, 0)
        }
    };
    Some(match st {
        Ok(st) => {
            if fast_wr(lp, buf, &st.to_stat()).is_err() {
                return None;
            }
            Ok(0)
        }
        Err(e) => Err(e),
    })
}

/// 这个进程拿着 POSIX 文件锁时关描述符要放锁（linuxlock.rs，要看文件是哪个）：走慢路径
fn posix_locks(lp: LProc) -> bool {
    super::locks::holds(lp.sh, lp.pid())
}

/// 描述符指着的是快路径能放掉的东西吗（socket 之类的内核对象最后一个引用没了时要碰协议栈：走慢路径）
fn droppable(f: &FileRef) -> bool {
    !matches!(f.borrow().obj, Obj::Ext(_))
}

fn close(lp: LProc, fd: i32) -> Option<Result<i64, i32>> {
    let g = lp.g();
    if posix_locks(lp) {
        return None;
    }
    let taken = {
        let _l = g.files_lk.borrow_mut();
        let Some(slot) = usize::try_from(fd)
            .ok()
            .and_then(|i| g.files.fds.get_mut(i))
        else {
            return Some(Err(EBADF));
        };
        match slot {
            None => return Some(Err(EBADF)),
            Some(x) if !droppable(&x.file) => return None,
            Some(_) => slot.take(),
        }
    };
    // 打开的文件在锁外放掉（管道的一头没了：另一头的读到结束、写得到 EPIPE，叫醒它们）
    drop(taken);
    pod(lp.sh).kick();
    Some(Ok(0))
}

fn dup2(lp: LProc, n: u64, old: i32, new: i32, flags: u32) -> Option<Result<i64, i32>> {
    if n == nr::DUP3 && old == new {
        return Some(Err(EINVAL));
    }
    if n == nr::DUP3 && flags & !lfs::O_CLOEXEC != 0 {
        return None;
    }
    let g = lp.g();
    if old == new {
        return Some(get(lp, old).map(|_| new as i64));
    }
    if posix_locks(lp) {
        return None;
    }
    let prev = {
        let _l = g.files_lk.borrow_mut();
        let f = match g.files.get(old) {
            Ok(f) => f,
            Err(e) => return Some(Err(e)),
        };
        if new < 0 || new as usize >= lfs::MAX_FDS {
            return Some(Err(EBADF));
        }
        let i = new as usize;
        if let Some(Some(x)) = g.files.fds.get(i) {
            if !droppable(&x.file) {
                return None;
            }
        }
        if i >= g.files.fds.len() {
            g.files.fds.resize(i + 1, None);
        }
        g.files.fds[i].replace(lfs::Fd {
            file: f,
            cloexec: flags & lfs::O_CLOEXEC != 0,
        })
    };
    if prev.is_some() {
        drop(prev);
        pod(lp.sh).kick();
    }
    Some(Ok(new as i64))
}

fn fcntl(lp: LProc, fd: i32, cmd: u64, arg: u64) -> Option<Result<i64, i32>> {
    let g = lp.g();
    let _l = g.files_lk.borrow_mut();
    let f = match g.files.get(fd) {
        Ok(f) => f,
        Err(e) => return Some(Err(e)),
    };
    Some(Ok(match cmd {
        // F_DUPFD / F_DUPFD_CLOEXEC
        0 | 1030 => match g.files.install(f, cmd == 1030, arg as usize) {
            Ok(v) => v as i64,
            Err(e) => return Some(Err(e)),
        },
        // F_GETFD / F_SETFD
        1 => g.files.fds[fd as usize]
            .as_ref()
            .map(|x| x.cloexec as i64)
            .unwrap_or(0),
        2 => {
            if let Some(Some(x)) = g.files.fds.get_mut(fd as usize) {
                x.cloexec = arg & 1 != 0;
            }
            0
        }
        // F_GETFL / F_SETFL（只有 O_APPEND、O_NONBLOCK 能改）
        3 => f.borrow().flags as i64,
        4 => {
            let mut o = f.borrow_mut();
            let keep = o.flags & !(lfs::O_APPEND | lfs::O_NONBLOCK);
            o.flags = keep | (arg as u32 & (lfs::O_APPEND | lfs::O_NONBLOCK));
            0
        }
        // F_GETPIPE_SZ
        1032 => 65536,
        // 文件锁和别的：慢路径
        _ => return None,
    }))
}
