//! Linux 程序的 socket：AF_INET / AF_INET6 的 TCP（SOCK_STREAM）和 UDP（SOCK_DGRAM），在 Pod 自己的
//! 网络命名空间里（podnet.rs 的 smoltcp 协议栈，地址是 Pod IP）。
//!
//! - socket 是一个内核对象（[`Sock`]，`ak_linux::fs::Obj::Ext`），描述符表只拿着它的引用；最后一个引用没了
//!   （close、进程结束）时 `Drop` 关掉 smoltcp 的 socket（TCP 发 FIN）。
//! - `listen` 开 backlog 个监听着的 smoltcp socket（smoltcp 一个监听 socket 只接一条连接），`accept` 拿走
//!   连上的那个、再补一个新的监听；监听不分 IPv4 / IPv6，两个地址都收（和 Linux 的 `[::]` 加
//!   IPV6_V6ONLY=0 一样）。
//! - `connect` / `sendto` 到 Service 的 ClusterIP（10.96.0.0/16、fd00:10:96::/112）时问控制面要端点
//!   （kube-proxy 的活：按 NetworkPolicy 检查，选一个后端），然后直连那个 Pod；其余 Pod 网络上的地址直接连。
//! - 阻塞的 `accept` / `connect` / `recv` / `send` 放开大锁睡（linux.rs 的 `block`），网络中断叫醒；
//!   O_NONBLOCK 时返回 EAGAIN / EINPROGRESS，`poll` / `select` / `epoll` 报就绪状态。
//! - 没有 AF_UNIX；回环地址（127.0.0.1、::1）不通（smoltcp 没有 lo 接口）；连 Pod 网络以外的地址
//!   （节点的上联网络、集群外）不通。
use super::{block, LProc};
use ak_linux::errno::*;
use ak_linux::fs::{ExtFile, Files, Obj, O_NONBLOCK, O_RDWR, POLLERR, POLLHUP, POLLIN, POLLOUT};
use ak_linux::nr;
use alloc::rc::Rc;
use alloc::vec;
use alloc::vec::Vec;
use core::cell::RefCell;
use smoltcp::iface::SocketHandle;
use smoltcp::socket::{tcp, udp};
use smoltcp::wire::{IpAddress, IpEndpoint, IpListenEndpoint, Ipv4Address, Ipv6Address};

const AF_INET: u16 = 2;
const AF_INET6: u16 = 10;
const SOCK_STREAM: u32 = 1;
const SOCK_DGRAM: u32 = 2;
const SOCK_NONBLOCK: u32 = 0o4000;
const SOCK_CLOEXEC: u32 = 0o2000000;
const MSG_PEEK: u32 = 0x2;
const MSG_DONTWAIT: u32 = 0x40;
const MSG_NOSIGNAL: u32 = 0x4000;
const TCP_BUF: usize = 64 * 1024;
/// 一个监听最多同时有几条连上了、还没 accept 的连接
const MAX_BACKLOG: usize = 16;
/// connect 等多久（smoltcp 自己重传 SYN）
const CONNECT_MS: u64 = 20_000;

#[derive(Clone, Copy, PartialEq, Debug)]
enum St {
    New,
    Bound,
    Listen,
    Connecting,
    Connected,
    Closed,
}

struct S {
    family: u16,
    tcp: bool,
    /// 命名空间的键：Pod 的 IPv4 地址
    ns: Ipv4Address,
    st: St,
    h: Option<SocketHandle>,
    /// 监听着的 smoltcp socket（backlog）
    backlog: Vec<SocketHandle>,
    lport: u16,
    /// 这个 socket 占着 `lport`（accept 出来的连接共用监听的端口，不占）
    owns_port: bool,
    peer: Option<IpEndpoint>,
    /// SO_ERROR
    err: i32,
    shut_rd: bool,
    shut_wr: bool,
    opts: Vec<(u32, u32, u32)>,
}

pub struct Sock {
    s: RefCell<S>,
}

impl ExtFile for Sock {
    fn mode(&self) -> u32 {
        S_IFSOCK
    }
    fn as_any(&self) -> &dyn core::any::Any {
        self
    }
}

impl Drop for Sock {
    fn drop(&mut self) {
        let s = self.s.get_mut();
        if s.owns_port {
            release_port(s.ns, s.tcp, s.lport);
        }
        let Some(pn) = crate::podnet::get() else {
            return;
        };
        for h in s.backlog.drain(..) {
            pn.lx_close(s.ns, h, true, true);
        }
        if let Some(h) = s.h.take() {
            pn.lx_close(s.ns, h, s.tcp, false);
        }
    }
}

/// Linux socket 占着的端口：(命名空间, TCP?, 端口)
static PORTS: crate::sync::SpinLock<Vec<(Ipv4Address, bool, u16)>> =
    crate::sync::SpinLock::new(Vec::new());

fn take_port(ns: Ipv4Address, tcp: bool, port: u16) -> Result<(), i32> {
    let mut p = PORTS.lock();
    if p.iter().any(|x| x.0 == ns && x.1 == tcp && x.2 == port) {
        return Err(EADDRINUSE);
    }
    if crate::podnet::get().is_some_and(|pn| pn.lx_port_taken(ns, port, !tcp)) {
        return Err(EADDRINUSE);
    }
    p.push((ns, tcp, port));
    Ok(())
}

fn release_port(ns: Ipv4Address, tcp: bool, port: u16) {
    if port == 0 {
        return;
    }
    PORTS
        .lock()
        .retain(|x| !(x.0 == ns && x.1 == tcp && x.2 == port));
}

/// 描述符指着的 socket
pub fn sock_of(files: &Files, fd: i32) -> Option<Rc<dyn ExtFile>> {
    let f = files.get(fd).ok()?;
    let b = f.borrow();
    match &b.obj {
        Obj::Ext(x) if x.as_any().is::<Sock>() => Some(x.clone()),
        _ => None,
    }
}

fn st(x: &Rc<dyn ExtFile>) -> &RefCell<S> {
    &x.as_any().downcast_ref::<Sock>().unwrap().s
}

fn nonblock(lp: LProc, fd: i32) -> bool {
    lp.g()
        .files
        .get(fd)
        .is_ok_and(|f| f.borrow().flags & O_NONBLOCK != 0)
}

fn net() -> Result<&'static mut crate::podnet::PodNet, i32> {
    crate::podnet::get().ok_or(ENETUNREACH)
}

fn new_sock(family: u16, tcp: bool, ns: Ipv4Address) -> S {
    S {
        family,
        tcp,
        ns,
        st: St::New,
        h: None,
        backlog: Vec::new(),
        lport: 0,
        owns_port: false,
        peer: None,
        err: 0,
        shut_rd: false,
        shut_wr: false,
        opts: Vec::new(),
    }
}

// ------------------------------------------------------------------ 地址

fn parse_addr(b: &[u8]) -> Result<IpEndpoint, i32> {
    if b.len() < 2 {
        return Err(EINVAL);
    }
    let fam = u16::from_le_bytes([b[0], b[1]]);
    match fam {
        AF_INET if b.len() >= 8 => {
            let port = u16::from_be_bytes([b[2], b[3]]);
            Ok(IpEndpoint::new(
                IpAddress::Ipv4(Ipv4Address::new(b[4], b[5], b[6], b[7])),
                port,
            ))
        }
        AF_INET6 if b.len() >= 24 => {
            let port = u16::from_be_bytes([b[2], b[3]]);
            let mut a = [0u8; 16];
            a.copy_from_slice(&b[8..24]);
            // IPv4 映射的 IPv6 地址（::ffff:a.b.c.d）当 IPv4
            if a[..10] == [0; 10] && a[10] == 0xff && a[11] == 0xff {
                return Ok(IpEndpoint::new(
                    IpAddress::Ipv4(Ipv4Address::new(a[12], a[13], a[14], a[15])),
                    port,
                ));
            }
            Ok(IpEndpoint::new(IpAddress::Ipv6(Ipv6Address::from(a)), port))
        }
        AF_INET | AF_INET6 => Err(EINVAL),
        _ => Err(EAFNOSUPPORT),
    }
}

fn enc_addr(family: u16, ep: IpEndpoint) -> Vec<u8> {
    match (family, ep.addr) {
        (AF_INET, IpAddress::Ipv4(a)) => {
            let mut b = vec![0u8; 16];
            b[..2].copy_from_slice(&AF_INET.to_le_bytes());
            b[2..4].copy_from_slice(&ep.port.to_be_bytes());
            b[4..8].copy_from_slice(&a.octets());
            b
        }
        (_, a) => {
            let mut b = vec![0u8; 28];
            b[..2].copy_from_slice(&AF_INET6.to_le_bytes());
            b[2..4].copy_from_slice(&ep.port.to_be_bytes());
            let o = match a {
                IpAddress::Ipv6(v) => v.octets(),
                IpAddress::Ipv4(v) => {
                    let mut o = [0u8; 16];
                    o[10] = 0xff;
                    o[11] = 0xff;
                    o[12..].copy_from_slice(&v.octets());
                    o
                }
            };
            b[8..24].copy_from_slice(&o);
            b
        }
    }
}

fn unspecified(family: u16) -> IpAddress {
    if family == AF_INET6 {
        IpAddress::Ipv6(Ipv6Address::UNSPECIFIED)
    } else {
        IpAddress::Ipv4(Ipv4Address::UNSPECIFIED)
    }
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

fn loopback(a: &IpAddress) -> bool {
    match a {
        IpAddress::Ipv4(v) => v.octets()[0] == 127,
        IpAddress::Ipv6(v) => *v == Ipv6Address::LOCALHOST,
    }
}

fn is_service(a: &IpAddress) -> bool {
    match a {
        IpAddress::Ipv4(v) => ak_proto::dns::is_service_ip(v.octets()),
        IpAddress::Ipv6(v) => ak_proto::ipv6::is_service_ip6(&v.octets()),
    }
}

fn ip_text(a: &IpAddress) -> alloc::string::String {
    match a {
        IpAddress::Ipv4(v) => {
            let o = v.octets();
            alloc::format!("{}.{}.{}.{}", o[0], o[1], o[2], o[3])
        }
        IpAddress::Ipv6(v) => ak_proto::ipv6::fmt_ipv6(&v.octets()),
    }
}

/// ClusterIP → 控制面选的端点
fn resolve_service(lp: LProc, ep: IpEndpoint, udp: bool) -> Result<IpEndpoint, i32> {
    if !is_service(&ep.addr) {
        return Ok(ep);
    }
    let p = super::pod(lp.sh);
    p.io.host_busy += 1;
    let r = super::host(lp.sh).service_endpoint(&ip_text(&ep.addr), ep.port, udp);
    super::pod(lp.sh).io.host_busy -= 1;
    let to = match r {
        Ok(t) => t,
        Err(e) => {
            crate::println!(
                "[linux] pid {}: connect {}:{}: {e}",
                lp.pid(),
                ip_text(&ep.addr),
                ep.port
            );
            return Err(if e.contains("NetworkPolicy") {
                ECONNREFUSED
            } else {
                ENETUNREACH
            });
        }
    };
    let (a, port) = to.rsplit_once(':').ok_or(ENETUNREACH)?;
    let port: u16 = port.parse().map_err(|_| ENETUNREACH)?;
    let a = a.trim_start_matches('[').trim_end_matches(']');
    if let Some(v4) = ak_proto::dns::parse_ipv4(a) {
        return Ok(IpEndpoint::new(
            IpAddress::Ipv4(Ipv4Address::from(v4)),
            port,
        ));
    }
    let v6 = ak_proto::ipv6::parse_ipv6(a).ok_or(ENETUNREACH)?;
    Ok(IpEndpoint::new(
        IpAddress::Ipv6(Ipv6Address::from(v6)),
        port,
    ))
}

// ------------------------------------------------------------------ 系统调用

pub fn sys(lp: LProc, n: u64, x: [u64; 6]) -> Result<i64, i32> {
    let [a, b, d, e, f, g] = x;
    let fd = a as i32;
    if n == nr::SOCKET {
        return socket(lp, a as u16, b as u32);
    }
    if n == nr::SOCKETPAIR {
        return Err(EAFNOSUPPORT);
    }
    let Some(s) = sock_of(&lp.g().files, fd) else {
        return Err(if lp.g().files.get(fd).is_ok() {
            ENOTSOCK
        } else {
            EBADF
        });
    };
    let nb = nonblock(lp, fd);
    match n {
        nr::BIND => {
            let ep = parse_addr(&lp.rd(b, (d as usize).min(128))?)?;
            bind(&s, ep)?;
            Ok(0)
        }
        nr::LISTEN => listen(&s, b as i32).map(|_| 0),
        nr::ACCEPT | nr::ACCEPT4 => {
            let flags = if n == nr::ACCEPT4 { e as u32 } else { 0 };
            accept(lp, &s, nb, b, d, flags)
        }
        nr::CONNECT => {
            let ep = parse_addr(&lp.rd(b, (d as usize).min(128))?)?;
            connect(lp, &s, ep, nb).map(|_| 0)
        }
        nr::SENDTO => {
            let data = lp.rd(b, (d as usize).min(1 << 20))?;
            let to = if f != 0 {
                Some(parse_addr(&lp.rd(f, (g as usize).min(128))?)?)
            } else {
                None
            };
            send_on(lp, fd, &s, &data, e as u32, to).map(|k| k as i64)
        }
        nr::RECVFROM => {
            let (data, from) = recv_from(lp, fd, &s, d as usize, e as u32)?;
            lp.wr(b, &data)?;
            if let Some(ep) = from.filter(|_| !st(&s).borrow().tcp) {
                put_addr(lp, f, g, &enc_addr(st(&s).borrow().family, ep))?;
            } else if f != 0 && g != 0 {
                lp.wr(g, &0u32.to_le_bytes())?;
            }
            Ok(data.len() as i64)
        }
        nr::SENDMSG | nr::RECVMSG => msg(lp, fd, &s, n == nr::SENDMSG, b, d as u32),
        nr::SHUTDOWN => {
            let mut x = st(&s).borrow_mut();
            if x.st != St::Connected && x.st != St::Connecting {
                return Err(ENOTCONN);
            }
            if b == 0 || b == 2 {
                x.shut_rd = true;
            }
            if (b == 1 || b == 2) && !x.shut_wr && x.tcp {
                x.shut_wr = true;
                if let (Some(h), Ok(pn)) = (x.h, net()) {
                    if let Some(l) = pn.lx(x.ns) {
                        l.sockets.get_mut::<tcp::Socket>(h).close();
                    }
                    pn.poll();
                }
            }
            Ok(0)
        }
        nr::GETSOCKNAME => {
            let x = st(&s).borrow();
            let pn = net()?;
            let addr = match pn.lx(x.ns) {
                Some(l) if x.st == St::Connected || x.st == St::Connecting => {
                    match (&x.peer, l.ip6) {
                        (Some(p), Some(v6)) if matches!(p.addr, IpAddress::Ipv6(_)) => {
                            IpAddress::Ipv6(v6)
                        }
                        _ => IpAddress::Ipv4(l.ip4),
                    }
                }
                _ => unspecified(x.family),
            };
            let enc = enc_addr(x.family, IpEndpoint::new(addr, x.lport));
            drop(x);
            put_addr(lp, b, d, &enc)?;
            Ok(0)
        }
        nr::GETPEERNAME => {
            let x = st(&s).borrow();
            let p = x.peer.filter(|_| x.st == St::Connected).ok_or(ENOTCONN)?;
            let enc = enc_addr(x.family, p);
            drop(x);
            put_addr(lp, b, d, &enc)?;
            Ok(0)
        }
        nr::SETSOCKOPT => {
            let v = if e != 0 && f >= 4 { lp.u32_at(e)? } else { 0 };
            let mut x = st(&s).borrow_mut();
            x.opts.retain(|o| !(o.0 == b as u32 && o.1 == d as u32));
            x.opts.push((b as u32, d as u32, v));
            // TCP_NODELAY：smoltcp 的 Nagle
            if b == 6 && d == 1 && x.tcp {
                if let Some(h) = x.h {
                    if let Some(l) = net()?.lx(x.ns) {
                        l.sockets
                            .get_mut::<tcp::Socket>(h)
                            .set_nagle_enabled(v == 0);
                    }
                }
            }
            Ok(0)
        }
        nr::GETSOCKOPT => {
            // getsockopt(fd, level, optname, optval*, optlen*)
            let (val_p, len_p) = (e, f);
            let x = st(&s).borrow();
            let v: u32 = match (b, d) {
                // SOL_SOCKET：SO_TYPE、SO_ERROR、SO_DOMAIN、SO_ACCEPTCONN、SO_SNDBUF / SO_RCVBUF
                (1, 3) => {
                    if x.tcp {
                        SOCK_STREAM
                    } else {
                        SOCK_DGRAM
                    }
                }
                (1, 4) => {
                    let e = x.err as u32;
                    drop(x);
                    st(&s).borrow_mut().err = 0;
                    return put_opt(lp, e, val_p, len_p);
                }
                (1, 39) => x.family as u32,
                (1, 30) => (x.st == St::Listen) as u32,
                (1, 7) | (1, 8) => TCP_BUF as u32,
                (lvl, opt) => x
                    .opts
                    .iter()
                    .find(|o| o.0 == lvl as u32 && o.1 == opt as u32)
                    .map(|o| o.2)
                    .unwrap_or(0),
            };
            drop(x);
            put_opt(lp, v, val_p, len_p)
        }
        _ => Err(ENOSYS),
    }
}

fn put_opt(lp: LProc, v: u32, val: u64, lenp: u64) -> Result<i64, i32> {
    if val != 0 {
        lp.wr(val, &v.to_le_bytes())?;
    }
    if lenp != 0 {
        lp.wr(lenp, &4u32.to_le_bytes())?;
    }
    Ok(0)
}

/// sendmsg / recvmsg：struct msghdr 是 name、namelen、iov、iovlen、control、controllen、flags
fn msg(
    lp: LProc,
    fd: i32,
    s: &Rc<dyn ExtFile>,
    send: bool,
    mh: u64,
    flags: u32,
) -> Result<i64, i32> {
    let m = lp.rd(mh, 56)?;
    let q = |i: usize| u64::from_le_bytes(m[i..i + 8].try_into().unwrap());
    let (name, namelen, iov, iovlen) = (q(0), q(8) as u32, q(16), q(24));
    if iovlen > 1024 {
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
    if send {
        let mut all = Vec::new();
        for (p, l) in &parts {
            all.extend(lp.rd(*p, (*l).min(1 << 20))?);
        }
        let to = if name != 0 && namelen > 0 {
            Some(parse_addr(&lp.rd(name, (namelen as usize).min(128))?)?)
        } else {
            None
        };
        return send_on(lp, fd, s, &all, flags, to).map(|k| k as i64);
    }
    let want: usize = parts.iter().map(|p| p.1).sum();
    let (data, from) = recv_from(lp, fd, s, want, flags)?;
    let mut off = 0;
    for (p, l) in parts {
        if off >= data.len() {
            break;
        }
        let k = l.min(data.len() - off);
        lp.wr(p, &data[off..off + k])?;
        off += k;
    }
    match from.filter(|_| !st(s).borrow().tcp) {
        Some(ep) => {
            let enc = enc_addr(st(s).borrow().family, ep);
            if name != 0 {
                lp.wr(name, &enc[..enc.len().min(namelen as usize)])?;
            }
            lp.wr(mh + 8, &(enc.len() as u32).to_le_bytes())?;
        }
        None => lp.wr(mh + 8, &0u32.to_le_bytes())?,
    }
    // 没有控制消息，msg_flags = 0
    lp.wr(mh + 40, &0u64.to_le_bytes())?;
    lp.wr(mh + 48, &0u32.to_le_bytes())?;
    Ok(data.len() as i64)
}

fn socket(lp: LProc, family: u16, ty: u32) -> Result<i64, i32> {
    if family != AF_INET && family != AF_INET6 {
        return Err(EAFNOSUPPORT);
    }
    let kind = ty & 0xf;
    if kind != SOCK_STREAM && kind != SOCK_DGRAM {
        return Err(EPROTONOSUPPORT);
    }
    // Pod 的网络命名空间：节点不在 Pod 网络上（或者 Pod 没分到地址）时没有 socket
    let ip = super::host(lp.sh)
        .pod_ip()
        .and_then(|s| ak_proto::dns::parse_ipv4(&s))
        .map(Ipv4Address::from);
    let Some(ns) = ip.filter(|k| crate::podnet::get().is_some_and(|pn| pn.lx(*k).is_some())) else {
        crate::println!(
            "[linux] pid {}: socket: this pod has no network namespace (the node is not on the pod network)",
            lp.pid()
        );
        return Err(EAFNOSUPPORT);
    };
    let x: Rc<dyn ExtFile> = Rc::new(Sock {
        s: RefCell::new(new_sock(family, kind == SOCK_STREAM, ns)),
    });
    let flags = O_RDWR
        | if ty & SOCK_NONBLOCK != 0 {
            O_NONBLOCK
        } else {
            0
        };
    let p = super::pod(lp.sh);
    p.fs.install_ext(&mut lp.g().files, x, flags, ty & SOCK_CLOEXEC != 0)
        .map(|fd| fd as i64)
}

fn bind(s: &Rc<dyn ExtFile>, ep: IpEndpoint) -> Result<(), i32> {
    let mut x = st(s).borrow_mut();
    if x.st != St::New {
        return Err(EINVAL);
    }
    let pn = net()?;
    let l = pn.lx(x.ns).ok_or(ENETUNREACH)?;
    // 只能绑任意地址或者 Pod 自己的地址
    let ok = ep.addr.is_unspecified()
        || ep.addr == IpAddress::Ipv4(l.ip4)
        || l.ip6.is_some_and(|v| ep.addr == IpAddress::Ipv6(v));
    if !ok {
        return Err(EADDRNOTAVAIL);
    }
    let port = if ep.port == 0 {
        pn.lx_port(x.ns).ok_or(ENETUNREACH)?
    } else {
        ep.port
    };
    take_port(x.ns, x.tcp, port)?;
    x.lport = port;
    x.owns_port = true;
    x.st = St::Bound;
    if !x.tcp {
        let mut u = crate::net::udp_socket();
        if u.bind(IpListenEndpoint { addr: None, port }).is_err() {
            return Err(EADDRINUSE);
        }
        let l = pn.lx(x.ns).ok_or(ENETUNREACH)?;
        x.h = Some(l.sockets.add(u));
    }
    Ok(())
}

fn new_listener(ns: Ipv4Address, port: u16) -> Result<SocketHandle, i32> {
    let pn = net()?;
    let l = pn.lx(ns).ok_or(ENETUNREACH)?;
    let mut t = tcp::Socket::new(
        tcp::SocketBuffer::new(vec![0; TCP_BUF]),
        tcp::SocketBuffer::new(vec![0; TCP_BUF]),
    );
    t.listen(IpListenEndpoint { addr: None, port })
        .map_err(|_| EADDRINUSE)?;
    Ok(l.sockets.add(t))
}

fn listen(s: &Rc<dyn ExtFile>, backlog: i32) -> Result<(), i32> {
    let mut x = st(s).borrow_mut();
    if !x.tcp {
        return Err(EOPNOTSUPP);
    }
    match x.st {
        St::Listen => return Ok(()),
        St::New => {
            let pn = net()?;
            let port = pn.lx_port(x.ns).ok_or(ENETUNREACH)?;
            take_port(x.ns, true, port)?;
            x.lport = port;
            x.owns_port = true;
        }
        St::Bound => {}
        _ => return Err(EINVAL),
    }
    let n = (backlog.max(1) as usize).min(MAX_BACKLOG);
    for _ in 0..n {
        let h = new_listener(x.ns, x.lport)?;
        x.backlog.push(h);
    }
    x.st = St::Listen;
    if let Ok(pn) = net() {
        pn.poll();
    }
    Ok(())
}

fn tcp_state(ns: Ipv4Address, h: SocketHandle) -> Option<tcp::State> {
    let pn = crate::podnet::get()?;
    Some(pn.lx(ns)?.sockets.get_mut::<tcp::Socket>(h).state())
}

/// 监听 socket 上连上了的那个（backlog 里的下标）
fn ready_conn(x: &S) -> Option<usize> {
    x.backlog.iter().position(|h| {
        !matches!(
            tcp_state(x.ns, *h),
            Some(tcp::State::Listen | tcp::State::SynReceived | tcp::State::Closed) | None
        )
    })
}

fn accept(
    lp: LProc,
    s: &Rc<dyn ExtFile>,
    nb: bool,
    addr: u64,
    lenp: u64,
    flags: u32,
) -> Result<i64, i32> {
    if st(s).borrow().st != St::Listen {
        return Err(EINVAL);
    }
    let r = block(lp, None, true, |_| {
        if let Ok(pn) = net() {
            pn.poll();
        }
        match ready_conn(&st(s).borrow()) {
            Some(i) => Some(Ok(i)),
            None if nb => Some(Err(EAGAIN)),
            None => None,
        }
    });
    let i = match r {
        Err(EINTR) => {
            lp.t().restart = Some(nr::ACCEPT4);
            return Err(EINTR);
        }
        r => r??,
    };
    let (ns, family, h) = {
        let mut x = st(s).borrow_mut();
        let h = x.backlog.remove(i);
        // 补一个新的监听
        if let Ok(nh) = new_listener(x.ns, x.lport) {
            x.backlog.push(nh);
        }
        (x.ns, x.family, h)
    };
    let pn = net()?;
    let (peer, lport) = match pn.lx(ns) {
        Some(l) => {
            let t = l.sockets.get_mut::<tcp::Socket>(h);
            (
                t.remote_endpoint(),
                t.local_endpoint().map(|e| e.port).unwrap_or(0),
            )
        }
        None => (None, 0),
    };
    let mut c = new_sock(family, true, ns);
    c.st = St::Connected;
    c.h = Some(h);
    c.lport = lport;
    c.peer = peer;
    let c: Rc<dyn ExtFile> = Rc::new(Sock { s: RefCell::new(c) });
    let fl = O_RDWR
        | if flags & SOCK_NONBLOCK != 0 {
            O_NONBLOCK
        } else {
            0
        };
    let p = super::pod(lp.sh);
    let nfd =
        p.fs.install_ext(&mut lp.g().files, c, fl, flags & SOCK_CLOEXEC != 0)?;
    if let Some(pe) = peer {
        put_addr(lp, addr, lenp, &enc_addr(family, pe))?;
    }
    Ok(nfd as i64)
}

fn connect(lp: LProc, s: &Rc<dyn ExtFile>, ep: IpEndpoint, nb: bool) -> Result<(), i32> {
    let tcp_sock = st(s).borrow().tcp;
    if loopback(&ep.addr) {
        return Err(ECONNREFUSED);
    }
    let ep = resolve_service(lp, ep, !tcp_sock)?;
    if !tcp_sock {
        // UDP：只记下对端（没绑端口的先绑一个临时端口）
        if st(s).borrow().st == St::New {
            let fam = st(s).borrow().family;
            bind(s, IpEndpoint::new(unspecified(fam), 0))?;
        }
        let mut x = st(s).borrow_mut();
        x.peer = Some(ep);
        x.st = St::Connected;
        return Ok(());
    }
    {
        let mut x = st(s).borrow_mut();
        match x.st {
            St::Connected => return Err(EISCONN),
            St::Connecting => return Err(if nb { EALREADY } else { EINPROGRESS }),
            St::Listen | St::Closed => return Err(EINVAL),
            St::New | St::Bound => {}
        }
        let pn = net()?;
        let port = if x.lport != 0 {
            x.lport
        } else {
            let p = pn.lx_port(x.ns).ok_or(ENETUNREACH)?;
            take_port(x.ns, true, p)?;
            x.lport = p;
            x.owns_port = true;
            p
        };
        let l = pn.lx(x.ns).ok_or(ENETUNREACH)?;
        let mut t = tcp::Socket::new(
            tcp::SocketBuffer::new(vec![0; TCP_BUF]),
            tcp::SocketBuffer::new(vec![0; TCP_BUF]),
        );
        let cx = l.iface.context();
        if t.connect(cx, ep, port).is_err() {
            return Err(ENETUNREACH);
        }
        x.h = Some(l.sockets.add(t));
        x.peer = Some(ep);
        x.st = St::Connecting;
        pn.poll();
    }
    if nb {
        return Err(EINPROGRESS);
    }
    let deadline = crate::clock::millis() + CONNECT_MS;
    let r = block(lp, Some(deadline), true, |_| {
        if let Ok(pn) = net() {
            pn.poll();
        }
        check_connect(s)
    });
    match r {
        Ok(r) => r,
        Err(ETIMEDOUT) => {
            st(s).borrow_mut().st = St::Closed;
            Err(ETIMEDOUT)
        }
        Err(e) => Err(e),
    }
}

/// 正在连的 TCP socket 连上了没有：Some(Ok) 连上，Some(Err) 失败（被拒），None 还在连
fn check_connect(s: &Rc<dyn ExtFile>) -> Option<Result<(), i32>> {
    let mut x = st(s).borrow_mut();
    if x.st != St::Connecting {
        return Some(if x.st == St::Connected {
            Ok(())
        } else {
            Err(ECONNREFUSED)
        });
    }
    let h = x.h?;
    match tcp_state(x.ns, h) {
        Some(tcp::State::SynSent) => None,
        Some(tcp::State::Closed) | None => {
            x.st = St::Closed;
            x.err = ECONNREFUSED;
            Some(Err(ECONNREFUSED))
        }
        Some(_) => {
            x.st = St::Connected;
            Some(Ok(()))
        }
    }
}

fn send_on(
    lp: LProc,
    fd: i32,
    s: &Rc<dyn ExtFile>,
    data: &[u8],
    flags: u32,
    to: Option<IpEndpoint>,
) -> Result<usize, i32> {
    let nb = nonblock(lp, fd) || flags & MSG_DONTWAIT != 0;
    let r = send_impl(lp, s, data, nb, to);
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

/// write / writev 到 socket
pub fn send(lp: LProc, fd: i32, s: &Rc<dyn ExtFile>, data: &[u8]) -> Result<usize, i32> {
    send_on(lp, fd, s, data, 0, None)
}

fn send_impl(
    lp: LProc,
    s: &Rc<dyn ExtFile>,
    data: &[u8],
    nb: bool,
    to: Option<IpEndpoint>,
) -> Result<usize, i32> {
    let tcp_sock = st(s).borrow().tcp;
    if !tcp_sock {
        let to = match to {
            Some(t) => resolve_service(lp, t, true)?,
            None => st(s).borrow().peer.ok_or(EDESTADDRREQ)?,
        };
        if loopback(&to.addr) {
            return Err(ECONNREFUSED);
        }
        if st(s).borrow().st == St::New {
            let fam = st(s).borrow().family;
            bind(s, IpEndpoint::new(unspecified(fam), 0))?;
        }
        if data.len() > 4000 {
            return Err(EMSGSIZE);
        }
        let r = block(lp, None, true, |_| {
            let x = st(s).borrow();
            let pn = net().ok()?;
            let l = pn.lx(x.ns)?;
            let u = l.sockets.get_mut::<udp::Socket>(x.h?);
            if !u.can_send() {
                if nb {
                    return Some(Err(EAGAIN));
                }
                pn.poll();
                return None;
            }
            let r = u.send_slice(data, to).map_err(|_| ENETUNREACH);
            pn.poll();
            Some(r.map(|_| data.len()))
        });
        return r?;
    }
    if st(s).borrow().st == St::Connecting {
        if nb {
            return Err(EAGAIN);
        }
        block(lp, None, true, |_| {
            if let Ok(pn) = net() {
                pn.poll();
            }
            check_connect(s)
        })??;
    }
    {
        let x = st(s).borrow();
        if x.st != St::Connected {
            return Err(if x.st == St::Closed { EPIPE } else { ENOTCONN });
        }
        if x.shut_wr {
            return Err(EPIPE);
        }
    }
    let mut done = 0;
    let r = block(lp, None, true, |_| {
        let x = st(s).borrow();
        let pn = net().ok()?;
        pn.poll();
        let l = pn.lx(x.ns)?;
        let t = l.sockets.get_mut::<tcp::Socket>(x.h?);
        if !t.may_send() {
            return Some(Err(EPIPE));
        }
        if t.can_send() {
            match t.send_slice(&data[done..]) {
                Ok(k) => done += k,
                Err(_) => return Some(Err(EPIPE)),
            }
            pn.poll();
        }
        if done >= data.len() || (nb && done > 0) {
            return Some(Ok(done));
        }
        if nb {
            return Some(Err(EAGAIN));
        }
        None
    });
    match r {
        Ok(Ok(k)) => Ok(k),
        Ok(Err(e)) => {
            if done > 0 {
                Ok(done)
            } else {
                Err(e)
            }
        }
        Err(EINTR) if done > 0 => Ok(done),
        Err(e) => Err(e),
    }
}

/// read / readv 从 socket
pub fn recv(lp: LProc, fd: i32, s: &Rc<dyn ExtFile>, len: usize) -> Result<Vec<u8>, i32> {
    recv_from(lp, fd, s, len, 0).map(|x| x.0)
}

fn recv_from(
    lp: LProc,
    fd: i32,
    s: &Rc<dyn ExtFile>,
    len: usize,
    flags: u32,
) -> Result<(Vec<u8>, Option<IpEndpoint>), i32> {
    let nb = nonblock(lp, fd) || flags & MSG_DONTWAIT != 0;
    let peek = flags & MSG_PEEK != 0;
    let len = len.min(1 << 20);
    let tcp_sock = st(s).borrow().tcp;
    if !tcp_sock && st(s).borrow().st == St::New {
        let fam = st(s).borrow().family;
        bind(s, IpEndpoint::new(unspecified(fam), 0))?;
    }
    if tcp_sock {
        let state = st(s).borrow().st;
        if state == St::Connecting && nb {
            return Err(EAGAIN);
        }
        if state != St::Connecting && state != St::Connected {
            return Err(ENOTCONN);
        }
    }
    let r = block(lp, None, true, |_| {
        if tcp_sock && st(s).borrow().st == St::Connecting {
            match check_connect(s)? {
                Ok(()) => {}
                Err(e) => return Some(Err(e)),
            }
        }
        let x = st(s).borrow();
        let pn = net().ok()?;
        pn.poll();
        let l = pn.lx(x.ns)?;
        if x.shut_rd {
            return Some(Ok((Vec::new(), None)));
        }
        if tcp_sock {
            let t = l.sockets.get_mut::<tcp::Socket>(x.h?);
            if t.can_recv() {
                let mut b = vec![0u8; len];
                let k = if peek {
                    t.peek_slice(&mut b).unwrap_or(0)
                } else {
                    t.recv_slice(&mut b).unwrap_or(0)
                };
                b.truncate(k);
                if k > 0 {
                    pn.poll();
                }
                return Some(Ok((b, x.peer)));
            }
            if !t.may_recv() {
                // 对方关了写方向（或者连接没了）：读到结束
                return Some(Ok((Vec::new(), x.peer)));
            }
        } else {
            let u = l.sockets.get_mut::<udp::Socket>(x.h?);
            if u.can_recv() {
                let r = if peek {
                    u.peek().map(|(d, m)| (d.to_vec(), m.endpoint))
                } else {
                    u.recv().map(|(d, m)| (d.to_vec(), m.endpoint))
                };
                if let Ok((mut d, from)) = r {
                    d.truncate(len);
                    return Some(Ok((d, Some(from))));
                }
            }
        }
        if nb {
            return Some(Err(EAGAIN));
        }
        None
    });
    match r {
        Err(EINTR) => {
            lp.t().restart = Some(nr::RECVFROM);
            Err(EINTR)
        }
        r => r?,
    }
}

/// poll / select / epoll 用的就绪状态
pub fn poll(_lp: LProc, s: &Rc<dyn ExtFile>) -> u16 {
    if let Ok(pn) = net() {
        pn.poll();
    }
    let _ = check_connect(s);
    let x = st(s).borrow();
    let Ok(pn) = net() else {
        return POLLERR;
    };
    let Some(l) = pn.lx(x.ns) else {
        return POLLERR | POLLHUP;
    };
    match x.st {
        St::Listen => {
            drop(l);
            if ready_conn(&x).is_some() {
                POLLIN
            } else {
                0
            }
        }
        St::Connected if x.tcp => {
            let Some(h) = x.h else { return POLLHUP };
            let t = l.sockets.get_mut::<tcp::Socket>(h);
            let mut r = 0;
            if t.can_recv() || !t.may_recv() || x.shut_rd {
                r |= POLLIN;
            }
            if !t.may_recv() && !t.may_send() {
                r |= POLLHUP;
            }
            if t.can_send() && !x.shut_wr {
                r |= POLLOUT;
            }
            r
        }
        St::Connected | St::Bound if !x.tcp => {
            let Some(h) = x.h else { return POLLOUT };
            let u = l.sockets.get_mut::<udp::Socket>(h);
            (if u.can_recv() { POLLIN } else { 0 }) | if u.can_send() { POLLOUT } else { 0 }
        }
        St::Connecting => 0,
        St::Closed => POLLERR | POLLHUP | POLLOUT,
        _ => POLLOUT,
    }
}

/// FIONREAD：能读的字节数
pub fn pending(s: &Rc<dyn ExtFile>) -> usize {
    let x = st(s).borrow();
    let (Ok(pn), Some(h)) = (net(), x.h) else {
        return 0;
    };
    let Some(l) = pn.lx(x.ns) else { return 0 };
    if x.tcp {
        l.sockets.get_mut::<tcp::Socket>(h).recv_queue()
    } else {
        let u = l.sockets.get_mut::<udp::Socket>(h);
        u.peek().map(|(d, _)| d.len()).unwrap_or(0)
    }
}

// ------------------------------------------------------------------ 控制面转来的请求

/// 一个原始 TCP 请求或 HTTP 请求最多等多久（连上、写完、读到对方关）
const FWD_MS: u64 = 30_000;
/// 回答最多收这么多字节
const FWD_MAX: usize = 1 << 20;

/// 控制面转给容器自己监听的端口的一个请求（`kubectl port-forward`、`services/proxy`、Ingress、不在
/// Pod 网络上的调用方）：从节点自己的命名空间连到 Pod IP 上的端口（和 kubelet 连容器的端口一样），
/// 把请求写过去，读到对方关连接为止，回答交回控制面。不阻塞：运行时每个 tick 推一步。
pub struct Fwd {
    pub call: u64,
    node: Ipv4Address,
    h: SocketHandle,
    out: Vec<u8>,
    sent: usize,
    got: Vec<u8>,
    raw: bool,
    fin: bool,
    deadline: u64,
}

/// 开始转一个请求；马上就能回答的（节点不在 Pod 网络上、方法不支持）返回 Err((状态码, 说明))
pub fn fwd_start(
    pod: Ipv4Address,
    inv: &ak_vm::Invoke,
) -> Result<Fwd, (u16, alloc::string::String)> {
    let raw = inv.method == "TCP";
    if !raw && (inv.method == "LINE" || inv.method == "UDP") {
        return Err((
            501,
            alloc::format!(
                "{} requests are not supported for a container listening itself\n",
                inv.method
            ),
        ));
    }
    let pn = net().map_err(|_| (502, "the node is not on the pod network\n".into()))?;
    let node = pn
        .ip
        .ok_or((502, "the node has no pod network address\n".into()))?;
    let lport = pn
        .lx_port(node)
        .ok_or((502, "no ephemeral port in the node's namespace\n".into()))?;
    let l = pn
        .lx(node)
        .ok_or((502, "the node's namespace is gone\n".into()))?;
    let mut t = tcp::Socket::new(
        tcp::SocketBuffer::new(vec![0; TCP_BUF]),
        tcp::SocketBuffer::new(vec![0; TCP_BUF]),
    );
    let to = IpEndpoint::new(IpAddress::Ipv4(pod), inv.port);
    if t.connect(l.iface.context(), to, lport).is_err() {
        return Err((502, "cannot connect to the container's port\n".into()));
    }
    let h = l.sockets.add(t);
    let out = if raw {
        inv.body.as_bytes().to_vec()
    } else {
        let mut r = alloc::format!(
            "{} {} HTTP/1.0\r\nHost: {}:{}\r\nConnection: close\r\n",
            inv.method,
            inv.path,
            ip_text(&IpAddress::Ipv4(pod)),
            inv.port
        );
        if !inv.body.is_empty() || !matches!(inv.method.as_str(), "GET" | "HEAD" | "DELETE") {
            r.push_str(&alloc::format!("Content-Length: {}\r\n", inv.body.len()));
        }
        r.push_str("\r\n");
        r.push_str(&inv.body);
        r.into_bytes()
    };
    pn.poll();
    Ok(Fwd {
        call: inv.call,
        node,
        h,
        out,
        sent: 0,
        got: Vec::new(),
        raw,
        fin: false,
        deadline: crate::clock::millis() + FWD_MS,
    })
}

/// 推一步；结束了返回 (状态码, 回答)，句柄已经还回去
pub fn fwd_step(f: &mut Fwd) -> Option<(u16, alloc::string::String)> {
    let pn = net().ok()?;
    pn.poll();
    let timed_out = crate::clock::millis() >= f.deadline;
    let done = {
        let l = pn.lx(f.node)?;
        let t = l.sockets.get_mut::<tcp::Socket>(f.h);
        if t.state() == tcp::State::Closed && f.sent == 0 && f.got.is_empty() {
            Some(false)
        } else {
            if t.may_send() && f.sent < f.out.len() {
                f.sent += t.send_slice(&f.out[f.sent..]).unwrap_or(0);
            }
            // 原始 TCP：写完就关掉写的一半（对方读到 EOF 再回答）
            if f.raw && f.sent == f.out.len() && !f.fin && t.may_send() {
                t.close();
                f.fin = true;
            }
            while t.can_recv() && f.got.len() < FWD_MAX {
                let mut b = vec![0u8; 4096];
                match t.recv_slice(&mut b) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => f.got.extend_from_slice(&b[..n]),
                }
            }
            (!t.may_recv() && f.sent > 0 || timed_out || f.got.len() >= FWD_MAX).then_some(true)
        }
    };
    let connected = done?;
    pn.lx_close(f.node, f.h, true, !connected || timed_out);
    pn.poll();
    if !connected {
        return Some((502, "connection to the container's port refused\n".into()));
    }
    if f.raw {
        return Some((
            200,
            alloc::string::String::from_utf8_lossy(&f.got).into_owned(),
        ));
    }
    // HTTP 响应：状态行的码和头之后的正文
    let text = alloc::string::String::from_utf8_lossy(&f.got).into_owned();
    let code = text
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse::<u16>().ok());
    match (code, text.split_once("\r\n\r\n")) {
        (Some(c), Some((_, body))) => Some((c, body.into())),
        _ if timed_out && text.is_empty() => {
            Some((504, "the container did not answer in time\n".into()))
        }
        _ => Some((
            502,
            alloc::format!("not an HTTP response from the container: {text}"),
        )),
    }
}

/// 容器结束了还没答完的请求：还回句柄
pub fn fwd_abort(f: Fwd) {
    if let Ok(pn) = net() {
        pn.lx_close(f.node, f.h, true, true);
    }
}
