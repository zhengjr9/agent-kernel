//! AF_UNIX socket 的状态机（和硬件无关的部分，内核的 `linuxunix.rs` 在上面接系统调用）。
//!
//! - 三种类型：SOCK_STREAM（字节流）、SOCK_DGRAM（数据报，不可靠的语义但本机上不丢）、SOCK_SEQPACKET
//!   （有连接、保留消息边界）。
//! - 一个 socket 是一个 [`Ep`]（`Arc<Lk<..>>`），连上的两端互相拿着对方的弱引用；最后一个描述符关掉时
//!   内核调 [`close`]：对端读到结束（流）或者写报 EPIPE，监听上还没 accept 的连接一起关掉。
//! - 每段数据（[`Seg`]）带着发送方的身份（SCM_CREDENTIALS 用）和传过来的描述符（SCM_RIGHTS，`F` 是内核里
//!   打开的文件的引用，测试里随便一个类型）。流读的时候不跨过带描述符的段，也不把不同身份的段拼在一起
//!   （接收方开了 SO_PASSCRED 时），和 Linux 一样。
//! - 地址（[`Addr`]）：没名字、文件系统路径、Linux 的抽象名字空间（第一个字节是 0）。名字到 socket 的表
//!   （[`Names`]）在 Pod 里一份：路径名字的键是内存文件系统里 socket 文件的编号，抽象名字的键是名字本身。
use crate::errno::*;
use crate::sync::Lk;
use alloc::collections::VecDeque;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;

pub const AF_UNIX: u16 = 1;
/// 一个 socket 的接收队列最多攒这么多字节（Linux 的默认 SO_RCVBUF 是 212992）
pub const RCVBUF: usize = 212_992;
/// 一个数据报最大多大（Linux 是 SO_SNDBUF 的大小）
pub const MAX_DGRAM: usize = 212_992;
/// 监听的 backlog 上限（Linux 的 somaxconn 默认 4096；这里够用就行）
pub const MAX_BACKLOG: usize = 128;
/// 一条消息最多带多少个描述符（Linux 的 SCM_MAX_FD）
pub const SCM_MAX_FD: usize = 253;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Stream,
    Dgram,
    Seqpacket,
}

impl Kind {
    pub fn from_type(ty: u32) -> Option<Kind> {
        match ty {
            1 => Some(Kind::Stream),
            2 => Some(Kind::Dgram),
            5 => Some(Kind::Seqpacket),
            _ => None,
        }
    }
    pub fn type_num(self) -> u32 {
        match self {
            Kind::Stream => 1,
            Kind::Dgram => 2,
            Kind::Seqpacket => 5,
        }
    }
    /// 保留消息边界
    fn message(self) -> bool {
        self != Kind::Stream
    }
}

/// 进程的身份（struct ucred：pid、uid、gid）
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Cred {
    pub pid: u32,
    pub uid: u32,
    pub gid: u32,
}

impl Cred {
    pub fn to_bytes(self) -> [u8; 12] {
        let mut b = [0u8; 12];
        b[..4].copy_from_slice(&self.pid.to_le_bytes());
        b[4..8].copy_from_slice(&self.uid.to_le_bytes());
        b[8..].copy_from_slice(&self.gid.to_le_bytes());
        b
    }
    pub fn from_bytes(b: &[u8]) -> Option<Cred> {
        let w = |i: usize| Some(u32::from_le_bytes(b.get(i..i + 4)?.try_into().ok()?));
        Some(Cred {
            pid: w(0)?,
            uid: w(4)?,
            gid: w(8)?,
        })
    }
}

/// socket 的地址
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub enum Addr {
    #[default]
    Unnamed,
    /// 文件系统路径（按调用方给的写法记，getsockname 原样还回去）
    Path(Vec<u8>),
    /// 抽象名字空间（不含开头的 0 字节）
    Abstract(Vec<u8>),
}

/// sockaddr_un 里 sun_path 的长度
pub const SUN_PATH: usize = 108;

/// 解析 sockaddr_un（`len` 是调用方给的 addrlen）。长度只有 2 字节（只有 sun_family）是“自动绑定”。
pub fn parse_addr(b: &[u8]) -> Result<Addr, i32> {
    if b.len() < 2 || u16::from_le_bytes([b[0], b[1]]) != AF_UNIX {
        return Err(EINVAL);
    }
    let p = &b[2..b.len().min(2 + SUN_PATH)];
    if p.is_empty() {
        return Ok(Addr::Unnamed);
    }
    if p[0] == 0 {
        // 抽象名字：长度由 addrlen 决定，中间可以有 0
        return Ok(Addr::Abstract(p[1..].to_vec()));
    }
    let end = p.iter().position(|c| *c == 0).unwrap_or(p.len());
    Ok(Addr::Path(p[..end].to_vec()))
}

/// 编码成 sockaddr_un（getsockname / getpeername / recvfrom / accept 写回去的）
pub fn encode_addr(a: &Addr) -> Vec<u8> {
    let mut b = Vec::with_capacity(2 + SUN_PATH);
    b.extend_from_slice(&AF_UNIX.to_le_bytes());
    match a {
        Addr::Unnamed => {}
        Addr::Path(p) => {
            b.extend_from_slice(p);
            b.push(0);
        }
        Addr::Abstract(n) => {
            b.push(0);
            b.extend_from_slice(n);
        }
    }
    b
}

/// 一段待读的数据
pub struct Seg<F> {
    data: Vec<u8>,
    /// 流里这一段已经读掉多少
    off: usize,
    fds: Vec<F>,
    cred: Cred,
    from: Addr,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum State {
    /// 新建的（流 / seqpacket 还没 listen 也没连上；数据报没连默认目标）
    Open,
    Listen,
    Connected,
    /// 连过、对端没了
    Disconnected,
}

pub type EpRef<F> = Arc<Lk<Ep<F>>>;

/// 一个 AF_UNIX socket
pub struct Ep<F> {
    pub kind: Kind,
    pub state: State,
    pub addr: Addr,
    pub peer_addr: Addr,
    /// 连上的对端（流 / seqpacket），或者数据报的默认目标
    peer: Option<Weak<Lk<Ep<F>>>>,
    rx: VecDeque<Seg<F>>,
    rx_len: usize,
    /// 监听上已经连上、还没 accept 的连接（服务端的那一头）
    backlog: VecDeque<EpRef<F>>,
    max_backlog: usize,
    pub shut_rd: bool,
    pub shut_wr: bool,
    /// 对端关了写方向或者整个关掉了：读完队列里的就是结束
    peer_shut: bool,
    /// 对端关了读方向：再写报 EPIPE
    peer_shut_rd: bool,
    /// 这个 socket 的身份（connect / listen / socketpair 时的进程）
    pub cred: Cred,
    /// SO_PEERCRED
    pub peer_cred: Option<Cred>,
    /// SO_PASSCRED：收消息时带上发送方的身份
    pub passcred: bool,
    closed: bool,
}

impl<F> Ep<F> {
    pub fn new(kind: Kind, cred: Cred) -> EpRef<F> {
        Arc::new(Lk::new(Ep {
            kind,
            state: State::Open,
            addr: Addr::Unnamed,
            peer_addr: Addr::Unnamed,
            peer: None,
            rx: VecDeque::new(),
            rx_len: 0,
            backlog: VecDeque::new(),
            max_backlog: 0,
            shut_rd: false,
            shut_wr: false,
            peer_shut: false,
            peer_shut_rd: false,
            cred,
            peer_cred: None,
            passcred: false,
            closed: false,
        }))
    }
    fn peer(&self) -> Option<EpRef<F>> {
        self.peer.as_ref().and_then(Weak::upgrade)
    }
    /// 接收队列里能读的字节数（FIONREAD；数据报是第一个消息的长度）
    pub fn pending(&self) -> usize {
        if self.kind.message() {
            self.rx.front().map(|s| s.data.len()).unwrap_or(0)
        } else {
            self.rx_len
        }
    }
    pub fn backlog_len(&self) -> usize {
        self.backlog.len()
    }
    pub fn is_listening(&self) -> bool {
        self.state == State::Listen
    }
}

/// socketpair：两个连好的 socket
pub fn pair<F>(kind: Kind, cred: Cred) -> (EpRef<F>, EpRef<F>) {
    let a = Ep::new(kind, cred);
    let b = Ep::new(kind, cred);
    link(&a, &b);
    a.borrow_mut().peer_cred = Some(cred);
    b.borrow_mut().peer_cred = Some(cred);
    (a, b)
}

fn link<F>(a: &EpRef<F>, b: &EpRef<F>) {
    {
        let mut x = a.borrow_mut();
        x.peer = Some(Arc::downgrade(b));
        x.state = State::Connected;
    }
    let mut y = b.borrow_mut();
    y.peer = Some(Arc::downgrade(a));
    y.state = State::Connected;
}

pub fn listen<F>(ep: &EpRef<F>, backlog: i32) -> Result<(), i32> {
    let mut x = ep.borrow_mut();
    if x.kind == Kind::Dgram {
        return Err(EOPNOTSUPP);
    }
    match x.state {
        State::Open | State::Listen => {}
        _ => return Err(EINVAL),
    }
    if x.addr == Addr::Unnamed {
        // Linux：没绑地址的 listen 是 EINVAL
        return Err(EINVAL);
    }
    x.state = State::Listen;
    x.max_backlog = (backlog.max(1) as usize).min(MAX_BACKLOG);
    Ok(())
}

/// 连到监听 `l` 上（流 / seqpacket）：建服务端那一头放进 backlog。backlog 满了 EAGAIN（调用方决定等不等）。
pub fn connect<F>(c: &EpRef<F>, l: &EpRef<F>, cred: Cred) -> Result<(), i32> {
    {
        let x = c.borrow();
        if x.kind == Kind::Dgram {
            return Err(EINVAL);
        }
        match x.state {
            State::Connected => return Err(EISCONN),
            State::Listen => return Err(EINVAL),
            _ => {}
        }
    }
    let (kind, laddr, lcred) = {
        let y = l.borrow();
        if y.closed || y.state != State::Listen {
            return Err(ECONNREFUSED);
        }
        if y.kind != c.borrow().kind {
            return Err(EPROTOTYPE);
        }
        if y.backlog.len() >= y.max_backlog {
            return Err(EAGAIN);
        }
        (y.kind, y.addr.clone(), y.cred)
    };
    let s = Ep::new(kind, lcred);
    link(c, &s);
    {
        let mut x = c.borrow_mut();
        x.cred = cred;
        x.peer_cred = Some(lcred);
        x.peer_addr = laddr.clone();
    }
    {
        let mut y = s.borrow_mut();
        y.addr = laddr;
        y.peer_cred = Some(cred);
        y.peer_addr = c.borrow().addr.clone();
    }
    l.borrow_mut().backlog.push_back(s);
    Ok(())
}

/// 数据报的 connect：只记下默认目标
pub fn connect_dgram<F>(c: &EpRef<F>, to: &EpRef<F>) -> Result<(), i32> {
    let t = to.borrow();
    if t.kind != Kind::Dgram {
        return Err(EPROTOTYPE);
    }
    if t.closed {
        return Err(ECONNREFUSED);
    }
    let mut x = c.borrow_mut();
    x.peer = Some(Arc::downgrade(to));
    x.peer_addr = t.addr.clone();
    x.peer_cred = Some(t.cred);
    x.state = State::Connected;
    Ok(())
}

pub fn accept<F>(l: &EpRef<F>) -> Result<Option<EpRef<F>>, i32> {
    let mut y = l.borrow_mut();
    if y.state != State::Listen {
        return Err(EINVAL);
    }
    Ok(y.backlog.pop_front())
}

/// 发一段数据。流：放得下多少放多少（一个字节都放不下时 EAGAIN）；数据报 / seqpacket：整条或者 EAGAIN。
/// `to` 只用于没连上的数据报。返回发出去的字节数；`fds` 只在发出去时拿走（出错时还在调用方手里）。
pub fn send<F>(
    ep: &EpRef<F>,
    data: &[u8],
    fds: &mut Vec<F>,
    cred: Cred,
    to: Option<&EpRef<F>>,
) -> Result<usize, i32> {
    let (kind, from) = {
        let x = ep.borrow();
        if x.shut_wr {
            return Err(EPIPE);
        }
        (x.kind, x.addr.clone())
    };
    if fds.len() > SCM_MAX_FD {
        return Err(EINVAL);
    }
    let target = match (kind, to) {
        (Kind::Dgram, Some(t)) => t.clone(),
        (_, Some(_)) => return Err(EISCONN),
        (_, None) => {
            let x = ep.borrow();
            match x.peer() {
                Some(p) => p,
                None if kind == Kind::Dgram => {
                    return Err(if x.state == State::Connected {
                        ECONNREFUSED
                    } else {
                        EDESTADDRREQ
                    })
                }
                None if x.state == State::Open => return Err(ENOTCONN),
                None => return Err(EPIPE),
            }
        }
    };
    if kind != Kind::Dgram && (ep.borrow().peer_shut_rd || target.borrow().closed) {
        return Err(EPIPE);
    }
    let mut t = target.borrow_mut();
    if t.closed || (kind == Kind::Dgram && t.kind != Kind::Dgram) {
        return Err(ECONNREFUSED);
    }
    if t.shut_rd {
        return Err(if kind == Kind::Dgram { EPERM } else { EPIPE });
    }
    if kind.message() {
        if data.len() > MAX_DGRAM {
            return Err(EMSGSIZE);
        }
        // 至少能放下一条消息（空的队列总能放一条）
        if !t.rx.is_empty() && t.rx_len + data.len() > RCVBUF {
            return Err(EAGAIN);
        }
        t.rx_len += data.len();
        t.rx.push_back(Seg {
            data: data.to_vec(),
            off: 0,
            fds: core::mem::take(fds),
            cred,
            from,
        });
        return Ok(data.len());
    }
    let room = RCVBUF.saturating_sub(t.rx_len);
    if room == 0 {
        return Err(EAGAIN);
    }
    if data.is_empty() && fds.is_empty() {
        return Ok(0);
    }
    let k = data.len().min(room);
    t.rx_len += k;
    t.rx.push_back(Seg {
        data: data[..k].to_vec(),
        off: 0,
        fds: core::mem::take(fds),
        cred,
        from,
    });
    Ok(k)
}

/// 收到的东西
pub struct Recv<F> {
    pub data: Vec<u8>,
    /// 数据报的真实长度（MSG_TRUNC 时返回它）
    pub full_len: usize,
    pub fds: Vec<F>,
    /// 发送方的身份（一直给；要不要变成 SCM_CREDENTIALS 由调用方按 passcred 决定）
    pub cred: Option<Cred>,
    pub from: Addr,
}

/// 收数据。队列空时：流读到对端关闭是 Ok(空)，否则 EAGAIN（调用方决定等不等）。
pub fn recv<F>(ep: &EpRef<F>, max: usize, peek: bool) -> Result<Recv<F>, i32> {
    let mut x = ep.borrow_mut();
    recv_in(&mut x, max, peek)
}

/// 不带描述符的收（快路径的 read / recvfrom）：队列最前面的一段带着描述符时 Ok(None)，什么都不拿
/// （调用方换慢路径：放掉没人要的描述符可能要碰别的 socket）
pub fn recv_plain<F>(ep: &EpRef<F>, max: usize) -> Result<Option<Vec<u8>>, i32> {
    let mut x = ep.borrow_mut();
    if x.rx.front().is_some_and(|s| !s.fds.is_empty()) {
        return Ok(None);
    }
    recv_in(&mut x, max, false).map(|r| Some(r.data))
}

fn recv_in<F>(x: &mut Ep<F>, max: usize, peek: bool) -> Result<Recv<F>, i32> {
    if x.kind != Kind::Dgram && x.state == State::Open {
        return Err(if x.kind == Kind::Stream {
            EINVAL
        } else {
            ENOTCONN
        });
    }
    if x.state == State::Listen {
        return Err(ENOTCONN);
    }
    if x.rx.is_empty() {
        let eof =
            x.shut_rd || (x.kind != Kind::Dgram && (x.peer_shut || x.state == State::Disconnected));
        if eof {
            return Ok(Recv {
                data: Vec::new(),
                full_len: 0,
                fds: Vec::new(),
                cred: None,
                from: Addr::Unnamed,
            });
        }
        return Err(EAGAIN);
    }
    if x.kind.message() {
        let full = x.rx.front().map(|s| s.data.len()).unwrap_or(0);
        if peek {
            let s = x.rx.front().unwrap();
            return Ok(Recv {
                data: s.data[..full.min(max)].to_vec(),
                full_len: full,
                fds: Vec::new(),
                cred: Some(s.cred),
                from: s.from.clone(),
            });
        }
        let mut s = x.rx.pop_front().unwrap();
        x.rx_len -= full;
        s.data.truncate(max);
        return Ok(Recv {
            data: s.data,
            full_len: full,
            fds: s.fds,
            cred: Some(s.cred),
            from: s.from,
        });
    }
    // 流：从前往后拼，不跨过带描述符的段，开了 passcred 时不拼不同身份的段
    let passcred = x.passcred;
    let x = &mut *x;
    let mut out = Vec::new();
    let mut fds = Vec::new();
    let mut cred = None;
    let mut i = 0;
    while out.len() < max && i < x.rx.len() {
        let s = &mut x.rx[i];
        if !out.is_empty() && (!s.fds.is_empty() || (passcred && cred != Some(s.cred))) {
            break;
        }
        if cred.is_none() {
            cred = Some(s.cred);
        }
        let avail = s.data.len() - s.off;
        let k = avail.min(max - out.len());
        out.extend_from_slice(&s.data[s.off..s.off + k]);
        let had_fds = !s.fds.is_empty();
        if peek {
            i += 1;
        } else {
            fds.append(&mut s.fds);
            s.off += k;
            if s.off >= s.data.len() {
                x.rx.pop_front();
            } else {
                i += 1;
            }
            x.rx_len -= k;
        }
        if had_fds || k < avail {
            break;
        }
    }
    if !peek {
        // 只剩空段（只带描述符的段读完了）的情况
        while x
            .rx
            .front()
            .is_some_and(|s| s.off >= s.data.len() && s.fds.is_empty())
        {
            x.rx.pop_front();
        }
    }
    let n = out.len();
    Ok(Recv {
        data: out,
        full_len: n,
        fds,
        cred,
        from: x.peer_addr.clone(),
    })
}

/// shutdown：0 读、1 写、2 都关
pub fn shutdown<F>(ep: &EpRef<F>, how: u32) -> Result<(), i32> {
    if how > 2 {
        return Err(EINVAL);
    }
    let peer = {
        let mut x = ep.borrow_mut();
        if x.state != State::Connected {
            return Err(ENOTCONN);
        }
        if how != 1 {
            x.shut_rd = true;
        }
        if how != 0 {
            x.shut_wr = true;
        }
        x.peer()
    };
    if let Some(p) = peer {
        let mut y = p.borrow_mut();
        if how != 0 {
            y.peer_shut = true;
        }
        if how != 1 {
            y.peer_shut_rd = true;
        }
    }
    Ok(())
}

/// 最后一个描述符关掉了：对端看到结束，监听上没 accept 的连接一起关掉，收到的描述符放掉
pub fn close<F>(ep: &EpRef<F>) {
    let (peer, kind, pending) = {
        let mut x = ep.borrow_mut();
        x.closed = true;
        x.rx.clear();
        x.rx_len = 0;
        let pending: Vec<EpRef<F>> = x.backlog.drain(..).collect();
        (x.peer.take().and_then(|w| w.upgrade()), x.kind, pending)
    };
    for s in pending {
        close(&s);
    }
    if let Some(p) = peer {
        if kind == Kind::Dgram {
            return;
        }
        let mut y = p.borrow_mut();
        y.peer_shut = true;
        y.peer_shut_rd = true;
        y.state = State::Disconnected;
    }
}

/// poll 的就绪位（POLLIN 1、POLLOUT 4、POLLHUP 0x10；POLLRDHUP 0x2000）
pub fn poll<F>(ep: &EpRef<F>) -> u16 {
    let x = ep.borrow();
    match x.state {
        State::Listen => {
            if x.backlog.is_empty() {
                0
            } else {
                1
            }
        }
        State::Open if x.kind != Kind::Dgram => 4,
        _ => {
            let mut r = 0u16;
            let stream_eof =
                x.kind != Kind::Dgram && (x.peer_shut || x.state == State::Disconnected);
            if !x.rx.is_empty() || x.shut_rd || stream_eof {
                r |= 1;
            }
            if stream_eof || x.shut_rd {
                r |= 0x2000;
            }
            if x.kind != Kind::Dgram
                && (x.state == State::Disconnected || (x.shut_wr && x.peer_shut))
            {
                r |= 0x10;
            }
            let writable = match x.peer() {
                Some(p) => {
                    let p = p.borrow();
                    !p.closed && p.rx_len < RCVBUF
                }
                // 没连上的数据报 socket 总能 sendto；连着的对端没了：写会立刻报错，也算“可写”
                None => true,
            };
            if writable && !x.shut_wr {
                r |= 4;
            }
            r
        }
    }
}

/// 名字到 socket 的表（一个 Pod 一份，相当于网络命名空间里的 AF_UNIX 名字）
pub struct Names<F> {
    /// 抽象名字
    abs: Vec<(Vec<u8>, Weak<Lk<Ep<F>>>)>,
    /// 路径名字：键是 socket 文件的编号（内存文件系统里 socket 节点记着它）
    paths: Vec<(u32, Weak<Lk<Ep<F>>>)>,
    next_id: u32,
    /// 自动绑定的抽象名字的计数器
    auto: u32,
}

impl<F> Default for Names<F> {
    fn default() -> Self {
        Names {
            abs: Vec::new(),
            paths: Vec::new(),
            next_id: 1,
            auto: 0,
        }
    }
}

impl<F> Names<F> {
    fn gc(&mut self) {
        self.abs
            .retain(|(_, w)| w.upgrade().is_some_and(|e| !e.borrow().closed));
        self.paths
            .retain(|(_, w)| w.upgrade().is_some_and(|e| !e.borrow().closed));
    }
    /// 绑一个抽象名字；被占了 EADDRINUSE
    pub fn bind_abstract(&mut self, name: &[u8], ep: &EpRef<F>) -> Result<(), i32> {
        self.gc();
        if self.abs.iter().any(|(n, _)| n == name) {
            return Err(EADDRINUSE);
        }
        self.abs.push((name.to_vec(), Arc::downgrade(ep)));
        Ok(())
    }
    /// 自动绑定（bind 只给了 sun_family，或者 SO_PASSCRED 的没名字的 socket）：5 个十六进制数字的抽象名字
    pub fn autobind(&mut self, ep: &EpRef<F>) -> Vec<u8> {
        self.gc();
        loop {
            self.auto = (self.auto + 1) & 0xfffff;
            let n = alloc::format!("{:05x}", self.auto).into_bytes();
            if self.bind_abstract(&n, ep).is_ok() {
                return n;
            }
        }
    }
    pub fn lookup_abstract(&mut self, name: &[u8]) -> Option<EpRef<F>> {
        self.gc();
        self.abs
            .iter()
            .find(|(n, _)| n == name)
            .and_then(|(_, w)| w.upgrade())
    }
    /// 路径名字：分一个编号（socket 文件记着它）
    pub fn bind_path(&mut self, ep: &EpRef<F>) -> u32 {
        self.gc();
        let id = self.next_id;
        self.next_id += 1;
        self.paths.push((id, Arc::downgrade(ep)));
        id
    }
    pub fn lookup_path(&mut self, id: u32) -> Option<EpRef<F>> {
        self.gc();
        self.paths
            .iter()
            .find(|(i, _)| *i == id)
            .and_then(|(_, w)| w.upgrade())
    }
}

/// 控制消息（cmsg）：SOL_SOCKET 上的 SCM_RIGHTS（描述符号）和 SCM_CREDENTIALS（ucred）
pub const SOL_SOCKET: u32 = 1;
pub const SCM_RIGHTS: u32 = 1;
pub const SCM_CREDENTIALS: u32 = 2;

fn cmsg_align(n: usize) -> usize {
    (n + 7) & !7
}

/// 解析 msg_control：(SCM_RIGHTS 的描述符号, SCM_CREDENTIALS)。别的控制消息 EINVAL。
pub fn parse_cmsgs(b: &[u8]) -> Result<(Vec<i32>, Option<Cred>), i32> {
    let mut fds = Vec::new();
    let mut cred = None;
    let mut i = 0;
    while i + 16 <= b.len() {
        let len = u64::from_le_bytes(b[i..i + 8].try_into().unwrap()) as usize;
        let level = u32::from_le_bytes(b[i + 8..i + 12].try_into().unwrap());
        let ty = u32::from_le_bytes(b[i + 12..i + 16].try_into().unwrap());
        if len < 16 || i + len > b.len() {
            return Err(EINVAL);
        }
        let data = &b[i + 16..i + len];
        match (level, ty) {
            (SOL_SOCKET, SCM_RIGHTS) => {
                for c in data.chunks_exact(4) {
                    fds.push(i32::from_le_bytes(c.try_into().unwrap()));
                }
            }
            (SOL_SOCKET, SCM_CREDENTIALS) => {
                cred = Some(Cred::from_bytes(data).ok_or(EINVAL)?);
            }
            _ => return Err(EINVAL),
        }
        i += cmsg_align(len);
    }
    Ok((fds, cred))
}

/// 一条控制消息的编码
pub fn cmsg(level: u32, ty: u32, data: &[u8]) -> Vec<u8> {
    let len = 16 + data.len();
    let mut b = Vec::with_capacity(cmsg_align(len));
    b.extend_from_slice(&(len as u64).to_le_bytes());
    b.extend_from_slice(&level.to_le_bytes());
    b.extend_from_slice(&ty.to_le_bytes());
    b.extend_from_slice(data);
    b.resize(cmsg_align(len), 0);
    b
}

/// SCM_RIGHTS 放得下几个描述符（控制缓冲区还剩 `room` 字节）
pub fn rights_fit(room: usize) -> usize {
    if room < 16 {
        0
    } else {
        (room - 16) / 4
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    const C1: Cred = Cred {
        pid: 1,
        uid: 1000,
        gid: 1000,
    };
    const C2: Cred = Cred {
        pid: 7,
        uid: 0,
        gid: 0,
    };

    #[test]
    fn addresses() {
        let mut b = AF_UNIX.to_le_bytes().to_vec();
        b.extend_from_slice(b"/tmp/s\0garbage");
        assert_eq!(parse_addr(&b), Ok(Addr::Path(b"/tmp/s".to_vec())));
        assert_eq!(
            encode_addr(&Addr::Path(b"/tmp/s".to_vec()))[2..],
            *b"/tmp/s\0"
        );
        let mut a = AF_UNIX.to_le_bytes().to_vec();
        a.extend_from_slice(b"\0ab\0c");
        assert_eq!(parse_addr(&a), Ok(Addr::Abstract(b"ab\0c".to_vec())));
        assert_eq!(encode_addr(&Addr::Abstract(b"ab\0c".to_vec())), a);
        assert_eq!(parse_addr(&AF_UNIX.to_le_bytes()), Ok(Addr::Unnamed));
        assert_eq!(encode_addr(&Addr::Unnamed).len(), 2);
        assert_eq!(parse_addr(&[2, 0, 1, 2]), Err(EINVAL));
    }

    #[test]
    fn stream_pair_and_eof() {
        let (a, b) = pair::<u32>(Kind::Stream, C1);
        assert_eq!(send(&a, b"hello ", &mut vec![], C1, None), Ok(6));
        assert_eq!(send(&a, b"world", &mut vec![], C1, None), Ok(5));
        assert_eq!(poll(&b) & 1, 1);
        assert_eq!(b.borrow().pending(), 11);
        // 读一部分，再读剩下的（流把两段拼起来）
        assert_eq!(recv(&b, 3, false).unwrap().data, b"hel");
        assert_eq!(recv(&b, 3, true).unwrap().data, b"lo ");
        assert_eq!(recv(&b, 100, false).unwrap().data, b"lo world");
        assert_eq!(recv(&b, 100, false).err(), Some(EAGAIN));
        // 写方向关了：对端读到结束，再写 EPIPE
        shutdown(&a, 1).unwrap();
        assert!(recv(&b, 100, false).unwrap().data.is_empty());
        assert_eq!(send(&a, b"x", &mut vec![], C1, None), Err(EPIPE));
        // 关掉一头：另一头写 EPIPE、poll 报 HUP
        assert_eq!(send(&b, b"back", &mut vec![], C1, None), Ok(4));
        close(&a);
        drop(a);
        assert_eq!(send(&b, b"x", &mut vec![], C1, None), Err(EPIPE));
        assert!(poll(&b) & 0x10 != 0);
        assert_eq!(b.borrow().peer_cred, Some(C1));
    }

    #[test]
    fn listen_connect_accept() {
        let mut names = Names::<u32>::default();
        let l = Ep::new(Kind::Stream, C2);
        assert_eq!(listen(&l, 2), Err(EINVAL));
        l.borrow_mut().addr = Addr::Abstract(b"srv".to_vec());
        names.bind_abstract(b"srv", &l).unwrap();
        assert_eq!(names.bind_abstract(b"srv", &l), Err(EADDRINUSE));
        listen(&l, 2).unwrap();
        let found = names.lookup_abstract(b"srv").unwrap();
        let c1 = Ep::new(Kind::Stream, C1);
        let c2 = Ep::new(Kind::Stream, C1);
        let c3 = Ep::new(Kind::Stream, C1);
        assert_eq!(poll(&l), 0);
        connect(&c1, &found, C1).unwrap();
        connect(&c2, &found, C1).unwrap();
        // backlog 满了
        assert_eq!(connect(&c3, &found, C1), Err(EAGAIN));
        assert_eq!(connect(&c1, &found, C1), Err(EISCONN));
        assert_eq!(poll(&l), 1);
        let s1 = accept(&l).unwrap().unwrap();
        assert_eq!(s1.borrow().peer_cred, Some(C1));
        assert_eq!(c1.borrow().peer_cred, Some(C2));
        assert_eq!(c1.borrow().peer_addr, Addr::Abstract(b"srv".to_vec()));
        // 连接上能先发（服务端还没 accept 也行）
        assert_eq!(send(&c2, b"early", &mut vec![], C1, None), Ok(5));
        let s2 = accept(&l).unwrap().unwrap();
        assert_eq!(recv(&s2, 10, false).unwrap().data, b"early");
        assert!(accept(&l).unwrap().is_none());
        // 类型不对
        let d = Ep::<u32>::new(Kind::Seqpacket, C1);
        assert_eq!(connect(&d, &found, C1), Err(EPROTOTYPE));
        // 监听关掉：没 accept 的连接也关掉，客户端读到结束
        connect(&c3, &found, C1).unwrap();
        close(&l);
        drop(l);
        drop(found);
        assert!(recv(&c3, 10, false).unwrap().data.is_empty());
        assert!(names.lookup_abstract(b"srv").is_none());
        drop(s1);
    }

    #[test]
    fn fds_split_stream_reads() {
        let (a, b) = pair::<u32>(Kind::Stream, C1);
        send(&a, b"one", &mut vec![], C1, None).unwrap();
        send(&a, b"two", &mut vec![10, 11], C1, None).unwrap();
        send(&a, b"three", &mut vec![], C1, None).unwrap();
        // 第一次读不跨进带描述符的段
        let r = recv(&b, 100, false).unwrap();
        assert_eq!((r.data.as_slice(), r.fds.len()), (&b"one"[..], 0));
        // 第二次读到那一段和它的描述符，到它为止
        let r = recv(&b, 100, false).unwrap();
        assert_eq!((r.data.as_slice(), r.fds), (&b"two"[..], vec![10, 11]));
        let r = recv(&b, 100, false).unwrap();
        assert_eq!(r.data, b"three");
        // SO_PASSCRED：不同身份的段不拼
        b.borrow_mut().passcred = true;
        send(&a, b"x", &mut vec![], C1, None).unwrap();
        send(&a, b"y", &mut vec![], C2, None).unwrap();
        let r = recv(&b, 100, false).unwrap();
        assert_eq!((r.data.as_slice(), r.cred), (&b"x"[..], Some(C1)));
        let r = recv(&b, 100, false).unwrap();
        assert_eq!((r.data.as_slice(), r.cred), (&b"y"[..], Some(C2)));
    }

    #[test]
    fn datagrams_and_seqpacket() {
        let (a, b) = pair::<u32>(Kind::Seqpacket, C1);
        send(&a, b"first message", &mut vec![], C1, None).unwrap();
        send(&a, b"2nd", &mut vec![5], C1, None).unwrap();
        let r = recv(&b, 5, false).unwrap();
        // 截断：剩下的丢掉，full_len 是真实长度
        assert_eq!((r.data.as_slice(), r.full_len), (&b"first"[..], 13));
        let r = recv(&b, 100, false).unwrap();
        assert_eq!((r.data.as_slice(), r.fds), (&b"2nd"[..], vec![5]));
        close(&a);
        drop(a);
        assert!(recv(&b, 100, false).unwrap().data.is_empty());
        // 数据报：bind 的两个 socket 互发，带发送方的地址
        let x = Ep::<u32>::new(Kind::Dgram, C1);
        let y = Ep::<u32>::new(Kind::Dgram, C2);
        x.borrow_mut().addr = Addr::Path(b"/tmp/x".to_vec());
        assert_eq!(send(&x, b"ping", &mut vec![], C1, None), Err(EDESTADDRREQ));
        send(&x, b"ping", &mut vec![], C1, Some(&y)).unwrap();
        let r = recv(&y, 100, false).unwrap();
        assert_eq!(
            (r.data.as_slice(), r.from),
            (&b"ping"[..], Addr::Path(b"/tmp/x".to_vec()))
        );
        // 数据报队列空时不是结束，是 EAGAIN
        assert_eq!(recv(&y, 100, false).err(), Some(EAGAIN));
        connect_dgram(&y, &x).unwrap();
        send(&y, b"pong", &mut vec![], C2, None).unwrap();
        assert_eq!(recv(&x, 100, false).unwrap().data, b"pong");
        // 对端关掉以后发：ECONNREFUSED
        close(&x);
        drop(x);
        assert_eq!(send(&y, b"z", &mut vec![], C2, None), Err(ECONNREFUSED));
        // 一条消息超过上限
        let (p, _q) = pair::<u32>(Kind::Dgram, C1);
        assert_eq!(
            send(&p, &vec![0u8; MAX_DGRAM + 1], &mut vec![], C1, None),
            Err(EMSGSIZE)
        );
    }

    #[test]
    fn stream_backpressure() {
        let (a, b) = pair::<u32>(Kind::Stream, C1);
        let big = vec![7u8; RCVBUF + 100];
        assert_eq!(send(&a, &big, &mut vec![], C1, None), Ok(RCVBUF));
        assert_eq!(poll(&a) & 4, 0);
        // 放不下时描述符还在调用方手里
        let mut f = vec![9];
        assert_eq!(send(&a, b"x", &mut f, C1, None), Err(EAGAIN));
        assert_eq!(f, vec![9]);
        assert_eq!(recv(&b, 1000, false).unwrap().data.len(), 1000);
        assert_eq!(poll(&a) & 4, 4);
        assert_eq!(send(&a, &big, &mut vec![], C1, None), Ok(1000));
    }

    #[test]
    fn cmsgs_roundtrip() {
        let mut c = cmsg(SOL_SOCKET, SCM_RIGHTS, &[3, 0, 0, 0, 4, 0, 0, 0]);
        assert_eq!(c.len(), 24);
        c.extend(cmsg(SOL_SOCKET, SCM_CREDENTIALS, &C1.to_bytes()));
        assert_eq!(c.len(), 24 + 32);
        let (fds, cred) = parse_cmsgs(&c).unwrap();
        assert_eq!((fds, cred), (vec![3, 4], Some(C1)));
        assert_eq!(parse_cmsgs(&cmsg(0, 1, &[1, 2, 3, 4])), Err(EINVAL));
        assert_eq!(rights_fit(24), 2);
        assert_eq!(rights_fit(8), 0);
    }

    #[test]
    fn autobind_and_paths() {
        let mut names = Names::<u32>::default();
        let a = Ep::new(Kind::Dgram, C1);
        let n = names.autobind(&a);
        assert_eq!(n.len(), 5);
        assert!(names.lookup_abstract(&n).is_some());
        let p = Ep::new(Kind::Stream, C1);
        let id = names.bind_path(&p);
        assert!(names.lookup_path(id).is_some());
        close(&p);
        assert!(names.lookup_path(id).is_none());
    }
}
