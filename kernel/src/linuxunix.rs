//! Linux 程序的 AF_UNIX socket：SOCK_STREAM、SOCK_DGRAM、SOCK_SEQPACKET，文件系统路径（容器自己的
//! 文件系统里的 socket 文件）和 Linux 的抽象名字空间，`socketpair`，SCM_RIGHTS 传描述符、SCM_CREDENTIALS，
//! SO_PEERCRED / SO_PASSCRED，`shutdown`，poll / epoll。状态机在 `ak_linux::unix`，这里接系统调用。
//!
//! - 名字表在 Pod 里一份（`Pod::unix`）：同一个 Pod 的线程和进程（fork 出来的、exec 过的）都能互连，
//!   别的 Pod 看不到（Linux 的抽象名字也是按网络命名空间分的）。一个 Pod 只有一个容器，所以没有
//!   “同一个 Pod 的几个容器之间”的情况。
//! - 传过去的描述符是打开的文件本身（`Arc<Lk<OpenFile>>`），收方装进自己的描述符表，和 Linux 一样共享
//!   偏移和状态。传在路上、还没收的描述符在对方的接收队列里拿着引用。
//! - 阻塞的 accept / connect（backlog 满了）/ send（对方队列满了）/ recv 放开大锁睡（linux.rs 的 `block`），
//!   对方的系统调用做完后叫醒。
//! - 连上的 socket 上不带地址、不带控制消息的 read / write / recvfrom / sendto 在 Pod 的共享锁下处理
//!   （[`fast_recv`]、[`fast_send`]，linuxfio.rs 调；socket 的状态有它自己的锁），同一个 Pod 的几个线程、进程
//!   同时收发；队列最前面带着描述符时走慢路径。
use super::{block, block_shared, pod, upgrade, LProc, Mode};
use ak_linux::errno::*;
use ak_linux::fs::{ExtFile, O_NONBLOCK, O_RDWR};
use ak_linux::nr;
use ak_linux::unix::{self as ux, Addr, Cred, EpRef, Kind};
use alloc::sync::Arc;
use alloc::vec::Vec;

pub type FileRef = ak_linux::fs::FileRef;
pub type Names = ux::Names<FileRef>;

const SOCK_NONBLOCK: u32 = 0o4000;
const SOCK_CLOEXEC: u32 = 0o2000000;
const MSG_PEEK: u32 = 0x2;
const MSG_CTRUNC: u32 = 0x8;
const MSG_TRUNC: u32 = 0x20;
const MSG_DONTWAIT: u32 = 0x40;
const MSG_WAITALL: u32 = 0x100;
const MSG_NOSIGNAL: u32 = 0x4000;
const MSG_CMSG_CLOEXEC: u32 = 0x4000_0000;

pub struct USock {
    pub ep: EpRef<FileRef>,
}

impl ExtFile for USock {
    fn mode(&self) -> u32 {
        S_IFSOCK
    }
    fn as_any(&self) -> &dyn core::any::Any {
        self
    }
}

impl Drop for USock {
    fn drop(&mut self) {
        ux::close(&self.ep);
    }
}

pub fn is_unix(x: &Arc<dyn ExtFile>) -> bool {
    x.as_any().is::<USock>()
}

fn ep(x: &Arc<dyn ExtFile>) -> &EpRef<FileRef> {
    &x.as_any().downcast_ref::<USock>().unwrap().ep
}

fn my_cred(lp: LProc) -> Cred {
    let p = pod(lp.sh);
    Cred {
        pid: lp.pid(),
        uid: p.fs.uid,
        gid: p.fs.gid,
    }
}

fn nonblock(lp: LProc, fd: i32) -> bool {
    lp.g()
        .files
        .get(fd)
        .is_ok_and(|f| f.borrow().flags & O_NONBLOCK != 0)
}

fn install(lp: LProc, e: EpRef<FileRef>, flags: u32) -> Result<i32, i32> {
    let x: Arc<dyn ExtFile> = Arc::new(USock { ep: e });
    let fl = O_RDWR
        | if flags & SOCK_NONBLOCK != 0 {
            O_NONBLOCK
        } else {
            0
        };
    pod(lp.sh)
        .fs
        .install_ext(&mut lp.g().files, x, fl, flags & SOCK_CLOEXEC != 0)
}

/// socket(AF_UNIX, type, protocol)
pub fn socket(lp: LProc, ty: u32, proto: u32) -> Result<i64, i32> {
    let kind = Kind::from_type(ty & 0xf).ok_or(EPROTONOSUPPORT)?;
    if proto != 0 {
        return Err(EPROTONOSUPPORT);
    }
    install(lp, ux::Ep::new(kind, my_cred(lp)), ty).map(|fd| fd as i64)
}

/// socketpair(AF_UNIX, type, protocol, sv)
pub fn socketpair(lp: LProc, ty: u32, proto: u32, sv: u64) -> Result<i64, i32> {
    let kind = Kind::from_type(ty & 0xf).ok_or(EPROTONOSUPPORT)?;
    if proto != 0 {
        return Err(EPROTONOSUPPORT);
    }
    let (a, b) = ux::pair(kind, my_cred(lp));
    let fa = install(lp, a, ty)?;
    let fb = match install(lp, b, ty) {
        Ok(f) => f,
        Err(e) => {
            let _ = lp.g().files.close(fa);
            return Err(e);
        }
    };
    let mut out = [0u8; 8];
    out[..4].copy_from_slice(&fa.to_le_bytes());
    out[4..].copy_from_slice(&fb.to_le_bytes());
    if let Err(e) = lp.wr(sv, &out) {
        let _ = lp.g().files.close(fa);
        let _ = lp.g().files.close(fb);
        return Err(e);
    }
    Ok(0)
}

fn path_str(p: &[u8]) -> alloc::string::String {
    alloc::string::String::from_utf8_lossy(p).into_owned()
}

/// 名字 → socket（connect / sendto 用）
fn lookup(lp: LProc, a: &Addr) -> Result<EpRef<FileRef>, i32> {
    let p = pod(lp.sh);
    match a {
        Addr::Unnamed => Err(EINVAL),
        Addr::Abstract(n) => p.names().lookup_abstract(n).ok_or(ECONNREFUSED),
        Addr::Path(path) => {
            let id = p.fs.sock_at(
                &mut super::Br {
                    host: super::HostRef(lp.sh),
                    io: &mut p.io,
                },
                &lp.g().files,
                &path_str(path),
            )?;
            p.names().lookup_path(id).ok_or(ECONNREFUSED)
        }
    }
}

fn bind(lp: LProc, e: &EpRef<FileRef>, a: Addr) -> Result<(), i32> {
    if e.borrow().addr != Addr::Unnamed {
        return Err(EINVAL);
    }
    let p = pod(lp.sh);
    let a = match a {
        Addr::Unnamed => Addr::Abstract(p.names().autobind(e)),
        Addr::Abstract(n) => {
            p.names().bind_abstract(&n, e)?;
            Addr::Abstract(n)
        }
        Addr::Path(path) => {
            let id = p.names().bind_path(e);
            p.fs.mksock(
                &mut super::Br {
                    host: super::HostRef(lp.sh),
                    io: &mut p.io,
                },
                &lp.g().files,
                &path_str(&path),
                id,
                0o777,
                crate::rtc::unix_now(),
            )?;
            Addr::Path(path)
        }
    };
    e.borrow_mut().addr = a;
    Ok(())
}

fn connect(lp: LProc, e: &EpRef<FileRef>, a: Addr, nb: bool) -> Result<(), i32> {
    let target = lookup(lp, &a)?;
    if e.borrow().kind == Kind::Dgram {
        return ux::connect_dgram(e, &target);
    }
    let cred = my_cred(lp);
    let r = block(lp, None, true, |_| match ux::connect(e, &target, cred) {
        Err(EAGAIN) if !nb => None,
        r => Some(r),
    });
    let r = r?;
    pod(lp.sh).kick();
    r
}

fn accept(
    lp: LProc,
    e: &EpRef<FileRef>,
    nb: bool,
    addr: u64,
    lenp: u64,
    flags: u32,
) -> Result<i64, i32> {
    let r = block(lp, None, true, |_| match ux::accept(e) {
        Ok(Some(c)) => Some(Ok(c)),
        Ok(None) if nb => Some(Err(EAGAIN)),
        Ok(None) => None,
        Err(x) => Some(Err(x)),
    });
    let c = match r {
        Err(EINTR) => {
            lp.t().restart = Some(nr::ACCEPT4);
            return Err(EINTR);
        }
        r => r??,
    };
    let peer = c.borrow().peer_addr.clone();
    let fd = install(lp, c, flags)?;
    put_addr(lp, addr, lenp, &ux::encode_addr(&peer))?;
    Ok(fd as i64)
}

/// 写 sockaddr 和长度（`addr` 为 0 时不写）
fn put_addr(lp: LProc, addr: u64, lenp: u64, bytes: &[u8]) -> Result<(), i32> {
    if addr == 0 || lenp == 0 {
        return Ok(());
    }
    let cap = lp.u32_at(lenp)? as usize;
    lp.wr(addr, &bytes[..bytes.len().min(cap)])?;
    lp.wr(lenp, &(bytes.len() as u32).to_le_bytes())
}

/// 发：(数据, 要传的描述符, 显式的身份, 目标地址)
fn send(
    lp: LProc,
    fd: i32,
    e: &EpRef<FileRef>,
    data: &[u8],
    mut fds: Vec<FileRef>,
    cred: Option<Cred>,
    to: Option<Addr>,
    flags: u32,
) -> Result<usize, i32> {
    let nb = nonblock(lp, fd) || flags & MSG_DONTWAIT != 0;
    let me = my_cred(lp);
    // SCM_CREDENTIALS：root 可以写任意的，别人只能写自己的
    let cred = match cred {
        Some(c) if me.uid != 0 && (c.pid != me.pid || c.uid != me.uid || c.gid != me.gid) => {
            return Err(EPERM)
        }
        Some(c) => c,
        None => me,
    };
    let target = match to {
        Some(a) => {
            let t = lookup(lp, &a)?;
            if e.borrow().kind != Kind::Dgram {
                return Err(EISCONN);
            }
            Some(t)
        }
        None => None,
    };
    let mut done = 0usize;
    let r = block(lp, None, true, |_| loop {
        let chunk = &data[done..];
        match ux::send(e, chunk, &mut fds, cred, target.as_ref()) {
            Ok(k) => {
                done += k;
                if done >= data.len() || e.borrow().kind != Kind::Stream {
                    return Some(Ok(done));
                }
                if nb {
                    return Some(Ok(done));
                }
            }
            Err(EAGAIN) if !nb => return None,
            Err(EAGAIN) if done > 0 => return Some(Ok(done)),
            Err(x) => return Some(Err(x)),
        }
    });
    pod(lp.sh).kick();
    let r = match r {
        Ok(r) => r,
        Err(EINTR) if done > 0 => Ok(done),
        Err(x) => Err(x),
    };
    if r == Err(EPIPE) && flags & MSG_NOSIGNAL == 0 {
        use ak_linux::signal as sg;
        super::send_thread(
            lp.sh,
            lp.tid(),
            sg::SIGPIPE,
            sg::Info {
                signo: sg::SIGPIPE,
                code: sg::SI_USER,
                pid: lp.pid(),
                ..Default::default()
            },
        );
    }
    r
}

/// 收：MSG_PEEK、MSG_DONTWAIT、MSG_WAITALL（流）
fn recv(
    lp: LProc,
    fd: i32,
    e: &EpRef<FileRef>,
    len: usize,
    flags: u32,
) -> Result<ux::Recv<FileRef>, i32> {
    let nb = nonblock(lp, fd) || flags & MSG_DONTWAIT != 0;
    let peek = flags & MSG_PEEK != 0;
    let waitall = flags & MSG_WAITALL != 0 && !peek && e.borrow().kind == Kind::Stream;
    let len = len.min(1 << 20);
    let mut acc: Option<ux::Recv<FileRef>> = None;
    let r = block(lp, None, true, |_| loop {
        let want = len - acc.as_ref().map_or(0, |a| a.data.len());
        match ux::recv(e, want, peek) {
            Ok(mut got) => {
                let eof = got.data.is_empty();
                match &mut acc {
                    None => acc = Some(got),
                    Some(a) => {
                        a.data.append(&mut got.data);
                        a.full_len = a.data.len();
                        a.fds.append(&mut got.fds);
                    }
                }
                let n = acc.as_ref().unwrap().data.len();
                if !waitall || eof || n >= len || !acc.as_ref().unwrap().fds.is_empty() {
                    return Some(Ok(()));
                }
            }
            Err(EAGAIN) if acc.is_some() && nb => return Some(Ok(())),
            Err(EAGAIN) if nb => return Some(Err(EAGAIN)),
            Err(EAGAIN) => return None,
            Err(x) => return Some(Err(x)),
        }
    });
    pod(lp.sh).kick();
    match r {
        Ok(Ok(())) => Ok(acc.unwrap()),
        Ok(Err(x)) => Err(x),
        Err(EINTR) if acc.as_ref().is_some_and(|a| !a.data.is_empty()) => Ok(acc.unwrap()),
        Err(EINTR) => {
            lp.t().restart = Some(nr::RECVFROM);
            Err(EINTR)
        }
        Err(x) => Err(x),
    }
}

/// 快路径的收（共享锁下）：队列空时（没开非阻塞）在共享锁下睡；队列最前面带着描述符时返回 None
/// （什么都没拿，走慢路径）
pub fn fast_recv(
    lp: LProc,
    x: &Arc<dyn ExtFile>,
    len: usize,
    nb: bool,
    mode: &mut Mode,
    n: u64,
) -> Option<Result<Vec<u8>, i32>> {
    let e = ep(x);
    let len = len.min(1 << 20);
    let r = block_shared(lp, mode, None, true, |_| match ux::recv_plain(e, len) {
        Ok(None) => Some(None),
        Ok(Some(d)) => Some(Some(Ok(d))),
        Err(EAGAIN) if nb => Some(Some(Err(EAGAIN))),
        Err(EAGAIN) => None,
        Err(x) => Some(Some(Err(x))),
    });
    match r {
        Ok(None) => None,
        Ok(Some(r)) => {
            pod(lp.sh).kick();
            Some(r)
        }
        Err(EINTR) => {
            lp.t().restart = Some(n);
            Some(Err(EINTR))
        }
        Err(x) => Some(Err(x)),
    }
}

/// 快路径的发（共享锁下，不带描述符、不带地址）：对方队列满了（没开非阻塞）在共享锁下睡；
/// EPIPE 时换成独占锁发 SIGPIPE（`nosig` 是 MSG_NOSIGNAL）
pub fn fast_send(
    lp: LProc,
    x: &Arc<dyn ExtFile>,
    data: &[u8],
    nb: bool,
    nosig: bool,
    mode: &mut Mode,
) -> Result<usize, i32> {
    let e = ep(x);
    let cred = my_cred(lp);
    let stream = e.borrow().kind == Kind::Stream;
    let mut none: Vec<FileRef> = Vec::new();
    let mut done = 0usize;
    let r = block_shared(lp, mode, None, true, |_| loop {
        match ux::send(e, &data[done..], &mut none, cred, None) {
            Ok(k) => {
                done += k;
                if done >= data.len() || !stream || nb {
                    return Some(Ok(done));
                }
            }
            Err(EAGAIN) if !nb => return None,
            Err(EAGAIN) if done > 0 => return Some(Ok(done)),
            Err(x) => return Some(Err(x)),
        }
    });
    pod(lp.sh).kick();
    let r = match r {
        Ok(r) => r,
        Err(EINTR) if done > 0 => Ok(done),
        Err(x) => Err(x),
    };
    if r == Err(EPIPE) && !nosig {
        use ak_linux::signal as sg;
        upgrade(lp.sh, mode);
        super::send_thread(
            lp.sh,
            lp.tid(),
            sg::SIGPIPE,
            sg::Info {
                signo: sg::SIGPIPE,
                code: sg::SI_USER,
                pid: lp.pid(),
                ..Default::default()
            },
        );
    }
    r
}

/// read / readv 从 AF_UNIX socket（传过来的描述符丢掉，和 Linux 一样）
pub fn read(lp: LProc, fd: i32, x: &Arc<dyn ExtFile>, len: usize) -> Result<Vec<u8>, i32> {
    recv(lp, fd, ep(x), len, 0).map(|r| r.data)
}

/// write / writev 到 AF_UNIX socket
pub fn write(lp: LProc, fd: i32, x: &Arc<dyn ExtFile>, data: &[u8]) -> Result<usize, i32> {
    send(lp, fd, ep(x), data, Vec::new(), None, None, 0)
}

pub fn poll(x: &Arc<dyn ExtFile>) -> u16 {
    ux::poll(ep(x))
}

pub fn pending(x: &Arc<dyn ExtFile>) -> usize {
    ep(x).borrow().pending()
}

/// sendmsg / recvmsg：msghdr 是 name、namelen、iov、iovlen、control、controllen、flags
fn msg(
    lp: LProc,
    fd: i32,
    e: &EpRef<FileRef>,
    send_it: bool,
    mh: u64,
    flags: u32,
) -> Result<i64, i32> {
    let m = lp.rd(mh, 56)?;
    let q = |i: usize| u64::from_le_bytes(m[i..i + 8].try_into().unwrap());
    let (name, namelen, iov, iovlen, ctl, ctllen) =
        (q(0), q(8) as u32, q(16), q(24), q(32), q(40) as usize);
    if iovlen > 1024 || ctllen > 64 * 1024 {
        return Err(EINVAL);
    }
    let iv = lp.rd(iov, iovlen as usize * 16)?;
    let parts: Vec<(u64, usize)> = (0..iovlen as usize)
        .map(|i| {
            (
                u64::from_le_bytes(iv[i * 16..i * 16 + 8].try_into().unwrap()),
                u64::from_le_bytes(iv[i * 16 + 8..i * 16 + 16].try_into().unwrap()) as usize,
            )
        })
        .collect();
    if send_it {
        let mut all = Vec::new();
        for (p, l) in &parts {
            if *l > 0 {
                all.extend(lp.rd(*p, (*l).min(1 << 20))?);
            }
        }
        let (fdnums, cred) = if ctl != 0 && ctllen > 0 {
            ux::parse_cmsgs(&lp.rd(ctl, ctllen)?)?
        } else {
            (Vec::new(), None)
        };
        let mut files = Vec::with_capacity(fdnums.len());
        for n in fdnums {
            files.push(lp.g().files.get(n)?);
        }
        let to = if name != 0 && namelen > 0 {
            Some(ux::parse_addr(&lp.rd(name, (namelen as usize).min(110))?)?)
        } else {
            None
        };
        return send(lp, fd, e, &all, files, cred, to, flags).map(|k| k as i64);
    }
    let want: usize = parts.iter().map(|p| p.1).sum();
    let r = recv(lp, fd, e, want, flags)?;
    let mut off = 0;
    for (p, l) in &parts {
        if off >= r.data.len() {
            break;
        }
        let k = (*l).min(r.data.len() - off);
        lp.wr(*p, &r.data[off..off + k])?;
        off += k;
    }
    let enc = ux::encode_addr(&r.from);
    if name != 0 {
        lp.wr(name, &enc[..enc.len().min(namelen as usize)])?;
        lp.wr(mh + 8, &(enc.len() as u32).to_le_bytes())?;
    } else {
        lp.wr(mh + 8, &0u32.to_le_bytes())?;
    }
    // 控制消息：开了 SO_PASSCRED 时先放身份，再放描述符（放不下的描述符关掉，置 MSG_CTRUNC）
    let mut out = Vec::new();
    let mut mflags = 0u32;
    if e.borrow().passcred {
        let c = r.cred.unwrap_or(Cred {
            pid: 0,
            uid: 65534,
            gid: 65534,
        });
        let m = ux::cmsg(ux::SOL_SOCKET, ux::SCM_CREDENTIALS, &c.to_bytes());
        if out.len() + m.len() <= ctllen {
            out.extend(m);
        } else {
            mflags |= MSG_CTRUNC;
        }
    }
    if !r.fds.is_empty() {
        let fit = ux::rights_fit(ctllen.saturating_sub(out.len())).min(r.fds.len());
        if fit < r.fds.len() {
            mflags |= MSG_CTRUNC;
        }
        let mut nums = Vec::new();
        let cloexec = flags & MSG_CMSG_CLOEXEC != 0;
        for f in r.fds.into_iter().take(fit) {
            match lp.g().files.install(f, cloexec, 0) {
                Ok(n) => nums.extend_from_slice(&n.to_le_bytes()),
                Err(_) => {
                    mflags |= MSG_CTRUNC;
                    break;
                }
            }
        }
        if !nums.is_empty() {
            let m = ux::cmsg(ux::SOL_SOCKET, ux::SCM_RIGHTS, &nums);
            // 最后一条可以不补齐到 8 字节
            let len = (16 + nums.len()).min(ctllen - out.len());
            out.extend_from_slice(&m[..len.min(m.len())]);
        }
    }
    if ctl != 0 && !out.is_empty() {
        lp.wr(ctl, &out)?;
    }
    lp.wr(mh + 40, &(out.len() as u64).to_le_bytes())?;
    let truncated = r.full_len > r.data.len();
    if truncated {
        mflags |= MSG_TRUNC;
    }
    lp.wr(mh + 48, &mflags.to_le_bytes())?;
    // MSG_TRUNC 时数据报返回真实长度
    Ok(if flags & MSG_TRUNC != 0 {
        r.full_len
    } else {
        r.data.len()
    } as i64)
}

/// AF_UNIX socket 上的 socket 系统调用（socket / socketpair 之外）
pub fn sys(lp: LProc, n: u64, x: [u64; 6], s: &Arc<dyn ExtFile>) -> Result<i64, i32> {
    let [a, b, d, e, f, g] = x;
    let fd = a as i32;
    let nb = nonblock(lp, fd);
    let me = ep(s);
    match n {
        nr::BIND => {
            let addr = ux::parse_addr(&lp.rd(b, (d as usize).min(110))?)?;
            bind(lp, me, addr).map(|_| 0)
        }
        nr::LISTEN => ux::listen(me, b as i32).map(|_| 0),
        nr::ACCEPT | nr::ACCEPT4 => {
            let flags = if n == nr::ACCEPT4 { e as u32 } else { 0 };
            accept(lp, me, nb, b, d, flags)
        }
        nr::CONNECT => {
            let addr = ux::parse_addr(&lp.rd(b, (d as usize).min(110))?)?;
            connect(lp, me, addr, nb).map(|_| 0)
        }
        nr::SENDTO => {
            let data = lp.rd(b, (d as usize).min(1 << 20))?;
            let to = if f != 0 && g > 0 {
                Some(ux::parse_addr(&lp.rd(f, (g as usize).min(110))?)?)
            } else {
                None
            };
            send(lp, fd, me, &data, Vec::new(), None, to, e as u32).map(|k| k as i64)
        }
        nr::RECVFROM => {
            let flags = e as u32;
            let r = recv(lp, fd, me, d as usize, flags)?;
            lp.wr(b, &r.data)?;
            put_addr(lp, f, g, &ux::encode_addr(&r.from))?;
            Ok(if flags & MSG_TRUNC != 0 {
                r.full_len
            } else {
                r.data.len()
            } as i64)
        }
        nr::SENDMSG | nr::RECVMSG => msg(lp, fd, me, n == nr::SENDMSG, b, d as u32),
        nr::SHUTDOWN => {
            let r = ux::shutdown(me, b as u32);
            pod(lp.sh).kick();
            r.map(|_| 0)
        }
        nr::GETSOCKNAME => {
            let enc = ux::encode_addr(&me.borrow().addr);
            put_addr(lp, b, d, &enc).map(|_| 0)
        }
        nr::GETPEERNAME => {
            let x = me.borrow();
            if x.state != ux::State::Connected {
                return Err(ENOTCONN);
            }
            let enc = ux::encode_addr(&x.peer_addr);
            drop(x);
            put_addr(lp, b, d, &enc).map(|_| 0)
        }
        nr::SETSOCKOPT => {
            // SOL_SOCKET / SO_PASSCRED 管用，别的记下不管
            if b == 1 && d == 16 {
                let v = if e != 0 && f >= 4 { lp.u32_at(e)? } else { 0 };
                me.borrow_mut().passcred = v != 0;
            }
            Ok(0)
        }
        nr::GETSOCKOPT => {
            let (val, lenp) = (e, f);
            let x = me.borrow();
            let bytes: Vec<u8> = match (b, d) {
                // SO_PEERCRED：struct ucred
                (1, 17) => x
                    .peer_cred
                    .unwrap_or(Cred {
                        pid: 0,
                        uid: 65534,
                        gid: 65534,
                    })
                    .to_bytes()
                    .to_vec(),
                (1, 3) => x.kind.type_num().to_le_bytes().to_vec(),
                (1, 4) => 0u32.to_le_bytes().to_vec(),
                (1, 16) => (x.passcred as u32).to_le_bytes().to_vec(),
                (1, 30) => (x.is_listening() as u32).to_le_bytes().to_vec(),
                (1, 38) => 0u32.to_le_bytes().to_vec(),
                (1, 39) => (ux::AF_UNIX as u32).to_le_bytes().to_vec(),
                (1, 7) | (1, 8) => (ux::RCVBUF as u32).to_le_bytes().to_vec(),
                (1, _) => 0u32.to_le_bytes().to_vec(),
                _ => return Err(ENOPROTOOPT),
            };
            drop(x);
            if lenp != 0 {
                let cap = lp.u32_at(lenp)? as usize;
                if val != 0 {
                    lp.wr(val, &bytes[..bytes.len().min(cap)])?;
                }
                lp.wr(lenp, &(bytes.len().min(cap) as u32).to_le_bytes())?;
            }
            Ok(0)
        }
        _ => Err(ENOSYS),
    }
}
