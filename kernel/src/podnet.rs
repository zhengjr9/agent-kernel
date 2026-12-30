//! Pod 网络：第二块 virtio-net 网卡（MAC 前缀 52:54:00:a4），经 QEMU 的 `-netdev dgram`
//! 接到 `akd --pod-net`（或 `ak-podnet`）提供的二层交换机。所有内核节点在 10.244.0.0/16 和
//! fd00:10:244::/56 里：节点地址由控制面分配（WELCOME 的 `podip=`，10.244.<节点编号>.1，IPv6 是
//! fd00:10:244:<编号>::1），节点上每个 Pod 再有自己的地址（RUN 的 `podip=` / `podip6=`）。
//!
//! **每个 Pod 一个网络命名空间**（[`Ns`]）：自己的 smoltcp 接口（自己的 MAC `0a:58:<IPv4>`、IPv4 和
//! IPv6 地址、ARP / 邻居表）和自己的 socket 表，所以
//! - Pod 发起的连接用它自己的地址作源地址（对方看到的是 Pod IP，不是节点地址）；
//! - 端口空间是 Pod 自己的：两个 Pod 都能监听 8080，临时端口也各分各的；
//! - 连接表分开：一个 Pod 的连接、监听在别的 Pod 的接口上根本看不见；
//! - 发往 127.0.0.0/8、`::1` 的流量不出命名空间（agent 只把它交给这个 Pod 自己的端口，见
//!   `ak_agent::Platform::pod_loopback`）。
//!
//! 命名空间之间、命名空间和网卡之间是一个软件网桥（[`PodNet::poll`]，相当于 Linux 的 veth + bridge）：
//! 网卡收到的帧按目的 MAC 交给对应的命名空间（广播 / 组播给所有命名空间），命名空间发出的帧
//! 目的是本节点别的命名空间时直接交过去，否则从网卡发出去。节点自己的地址也是一个命名空间
//! （用网卡的 MAC）：节点自己的 http 请求、老的控制面没给 Pod 地址时的服务型 Pod 都在这里。
//! 每个命名空间每 10 秒发一次免费 ARP，让交换机（和重启过的交换机）记住它在哪。
//!
//! 入站：服务型 Pod 在它的命名空间里监听端口（IPv4 和 IPv6 一起），收完一个请求交给 agent 跑程序，
//! 再把输出写回去；`Incoming::peer` 是对端的真实地址，NetworkPolicy 按它判断来源。
//! 出站：`http` / `tcp` / `udp` / `ping` 发往 Pod 网络的请求在 agent 选定的命名空间（`netns_use`）里发出。
use crate::clock;
use crate::net::{now, TcpStack};
use crate::println;
use crate::virtio_net::{is_pod_mac, VirtioNet};
use ak_agent::{Incoming, Proto};
use alloc::collections::VecDeque;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::socket::{icmp, tcp, udp};
use smoltcp::time::Instant;
use smoltcp::wire::{
    EthernetAddress, HardwareAddress, Icmpv4Packet, Icmpv4Repr, Icmpv6Packet, Icmpv6Repr,
    IpAddress, IpCidr, IpEndpoint, Ipv4Address, Ipv6Address,
};

const BUF: usize = 16 * 1024;
const MAX_REQ: usize = 64 * 1024;
/// 一个入站请求从连上到收完最多等多久
const REQ_TIMEOUT_MS: u64 = 5_000;
/// 隔一会儿发一次免费 ARP，让交换机（和重启过的交换机）记住每个命名空间
const ANNOUNCE_MS: u64 = 10_000;
/// 原始 TCP：收到一些字节后停顿这么久，就当请求收完了（对方没关写方向时）
const RAW_IDLE_MS: u64 = 300;
/// 按行的连接空闲这么久没有新的一行就关掉
const LINE_IDLE_MS: u64 = 300_000;
/// 一个命名空间的收发队列最多攒这么多帧
const QUEUE_MAX: usize = 256;
/// 一个节点最多这么多个命名空间（节点自己 + 每个 /24 里最多 253 个 Pod）
const MAX_NS: usize = 256;

/// 命名空间这一端的“veth”：网桥往 `rx` 里放帧，smoltcp 发的帧进 `tx`，由网桥转出去。
struct NsDev {
    rx: VecDeque<Vec<u8>>,
    tx: Vec<Vec<u8>>,
}

struct NsRx(Vec<u8>);
struct NsTx<'a>(&'a mut Vec<Vec<u8>>);

impl RxToken for NsRx {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(&self.0)
    }
}

impl TxToken for NsTx<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut b = vec![0u8; len];
        let r = f(&mut b);
        self.0.push(b);
        r
    }
}

impl Device for NsDev {
    type RxToken<'a> = NsRx;
    type TxToken<'a> = NsTx<'a>;
    fn receive(&mut self, _t: Instant) -> Option<(NsRx, NsTx<'_>)> {
        let f = self.rx.pop_front()?;
        Some((NsRx(f), NsTx(&mut self.tx)))
    }
    fn transmit(&mut self, _t: Instant) -> Option<NsTx<'_>> {
        (self.tx.len() < QUEUE_MAX).then(|| NsTx(&mut self.tx))
    }
    fn capabilities(&self) -> DeviceCapabilities {
        let mut c = DeviceCapabilities::default();
        c.medium = Medium::Ethernet;
        c.max_transmission_unit = 1514;
        c
    }
}

/// 一个网络命名空间：一个 Pod（或节点自己）的协议栈状态。
struct Ns {
    /// 命名空间的键：它的 IPv4 地址
    ip4: Ipv4Address,
    ip6: Option<Ipv6Address>,
    mac: [u8; 6],
    iface: Interface,
    dev: NsDev,
    sockets: SocketSet<'static>,
    /// 用它的任务和服务型 Pod 的个数（`netns_up` / `netns_down`）；节点自己的命名空间不拆
    refs: u32,
    node: bool,
    /// 这个命名空间自己的临时端口
    next_port: u16,
    announced: u64,
}

impl Ns {
    fn new(ip4: Ipv4Address, ip6: Option<Ipv6Address>, mac: [u8; 6], node: bool) -> Ns {
        let mut dev = NsDev {
            rx: VecDeque::new(),
            tx: Vec::new(),
        };
        let mut cfg = Config::new(HardwareAddress::Ethernet(EthernetAddress(mac)));
        cfg.random_seed = clock::rdtsc() ^ u64::from(u32::from_be_bytes(ip4.octets()));
        let mut iface = Interface::new(cfg, &mut dev, now());
        // 整个 10.244.0.0/16 和 fd00:10:244::/56 都在这个二层网段上：直接 ARP / 邻居发现找对方，不要路由
        iface.update_ip_addrs(|v| {
            let _ = v.push(IpCidr::new(ip4.into(), 16));
            if let Some(a) = ip6 {
                let _ = v.push(IpCidr::new(a.into(), 56));
            }
            // 回环（相当于 lo）：127.0.0.0/8 是这个命名空间自己的地址，发往它的帧网桥原样交回给自己
            let _ = v.push(IpCidr::new(Ipv4Address::new(127, 0, 0, 1).into(), 8));
        });
        // ::1：smoltcp 收目的地址是 ::1 的包，但不为 ::1 回答邻居请求；经自己的 IPv6 地址“路由”过去，
        // 邻居请求问的就是自己的地址（网桥交回给自己）
        if let Some(a) = ip6 {
            iface.routes_mut().update(|r| {
                let _ = r.push(smoltcp::iface::Route {
                    cidr: IpCidr::new(Ipv6Address::LOCALHOST.into(), 128),
                    via_router: a.into(),
                    preferred_until: None,
                    expires_at: None,
                });
            });
        }
        Ns {
            ip4,
            ip6,
            mac,
            iface,
            dev,
            sockets: SocketSet::new(vec![]),
            refs: 0,
            node,
            next_port: 40000 + (clock::rdtsc() % 4096) as u16,
            announced: 0,
        }
    }
    fn port(&mut self) -> u16 {
        self.next_port = if self.next_port >= 48000 {
            40000
        } else {
            self.next_port + 1
        };
        self.next_port
    }
    /// 这一帧是不是发给这个命名空间自己的：目的 MAC 是自己的、问 127.0.0.0/8 或自己 IPv4 地址的 ARP 请求、
    /// 问自己 IPv6 地址的邻居请求
    fn to_self(&self, f: &[u8]) -> bool {
        if f[0..6] == self.mac {
            return true;
        }
        let et = u16::from_be_bytes([f[12], f[13]]);
        if et == 0x0806 && f.len() >= 42 && f[20..22] == [0, 1] {
            let t = &f[38..42];
            return t[0] == 127 || t == self.ip4.octets();
        }
        // IPv6、下一个头是 ICMPv6（58）、类型 135（邻居请求），目标地址在 ICMPv6 头后面 8 字节处
        if et == 0x86dd && f.len() >= 78 && f[20] == 58 && f[54] == 135 {
            return self.ip6.is_some_and(|a| f[62..78] == a.octets());
        }
        false
    }
    fn has(&self, a: &IpAddress) -> bool {
        match a {
            IpAddress::Ipv4(v) => *v == self.ip4,
            IpAddress::Ipv6(v) => Some(*v) == self.ip6,
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Tcp(Proto),
    Udp,
}

/// 一个监听：(命名空间, 端口, 协议, socket)。监听不指定地址，命名空间里的 IPv4 和 IPv6 地址都收。
struct Listener {
    ns: Ipv4Address,
    port: u16,
    kind: Kind,
    h: SocketHandle,
}

struct Conn {
    id: u32,
    /// 连接所在的命名空间（打到哪个 Pod）
    ns: Ipv4Address,
    port: u16,
    /// 按什么收请求
    proto: Proto,
    /// 对端地址
    peer: String,
    /// 按行的连接：第一行是别的 agent 发的 `AK-SOURCE …` 时记下的来源
    source: String,
    first: bool,
    h: SocketHandle,
    buf: Vec<u8>,
    since: u64,
    /// 最后一次收到字节的时间
    last: u64,
    /// 已经交给 agent，等 respond
    handed: bool,
    /// 响应已写入，等发完再关
    closing: bool,
}

pub struct PodNet {
    nic: VirtioNet,
    /// 节点自己在 Pod 网络上的 IPv4 地址（节点的命名空间的键）
    pub ip: Option<Ipv4Address>,
    ns: Vec<Ns>,
    /// agent 选的命名空间（`netns_use`）：接下来发起的连接从这里出去
    current: Option<Ipv4Address>,
    /// [`TcpStack`] 的方法作用在哪个命名空间上（net.rs 推进一个连接之前选好）
    sel: Option<Ipv4Address>,
    listeners: Vec<Listener>,
    /// 交给 agent、等回答的数据报：(连接号, 命名空间, socket, 发送方)
    udp_peers: Vec<(u32, Ipv4Address, SocketHandle, IpEndpoint)>,
    conns: Vec<Conn>,
    next_conn: u32,
    /// 已经关掉、等 smoltcp 发完 FIN 的连接
    zombies: Vec<(Ipv4Address, SocketHandle)>,
    /// 等网卡有空位再发的帧
    out: VecDeque<Vec<u8>>,
}

static mut POD: Option<PodNet> = None;

pub fn get() -> Option<&'static mut PodNet> {
    unsafe { (*core::ptr::addr_of_mut!(POD)).as_mut() }
}

/// 找 Pod 网卡；没有就返回 false（节点不在 Pod 网络里）。
pub fn init() -> bool {
    let Some(nic) = VirtioNet::probe_where(is_pod_mac) else {
        return false;
    };
    let mac = nic.mac;
    println!(
        "[pod]  pod network card {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
        mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
    );
    let p = PodNet {
        nic,
        ip: None,
        ns: Vec::new(),
        current: None,
        sel: None,
        listeners: Vec::new(),
        udp_peers: Vec::new(),
        conns: Vec::new(),
        next_conn: 1,
        zombies: Vec::new(),
        out: VecDeque::new(),
    };
    unsafe { *core::ptr::addr_of_mut!(POD) = Some(p) };
    true
}

fn parse_ip(s: &str) -> Option<Ipv4Address> {
    ak_proto::dns::parse_ipv4(s).map(|o| Ipv4Address::new(o[0], o[1], o[2], o[3]))
}

fn parse_ip6(s: &str) -> Option<Ipv6Address> {
    ak_proto::ipv6::parse_ipv6(s).map(Ipv6Address::from)
}

fn text(a: &IpAddress) -> String {
    match a {
        IpAddress::Ipv4(v) => {
            let o = v.octets();
            format!("{}.{}.{}.{}", o[0], o[1], o[2], o[3])
        }
        IpAddress::Ipv6(v) => ak_proto::ipv6::fmt_ipv6(&v.octets()),
    }
}

fn is_group(mac: &[u8]) -> bool {
    mac[0] & 1 == 1
}

impl PodNet {
    /// Pod 网卡收包有中断（MSI-X）。
    pub fn irq(&self) -> bool {
        self.nic.irq
    }

    /// 10.244.0.0/16 走这张网卡（有地址的时候）
    pub fn covers(&self, a: Ipv4Address) -> bool {
        let o = a.octets();
        self.ip.is_some() && o[0] == 10 && o[1] == 244
    }

    /// fd00:10:244::/56 走这张网卡
    pub fn covers6(&self, a: Ipv6Address) -> bool {
        self.ip.is_some() && ak_proto::ipv6::is_pod_ip6(&a.octets())
    }

    fn find(&self, key: Ipv4Address) -> Option<usize> {
        self.ns.iter().position(|n| n.ip4 == key)
    }

    /// 控制面分配的节点地址：建节点自己的命名空间（用网卡的 MAC）。
    pub fn set_ip(&mut self, ip: &str) {
        let Some(a) = parse_ip(ip) else {
            println!("[pod]  bad pod ip {ip}");
            return;
        };
        if self.ip == Some(a) {
            return;
        }
        if let Some(old) = self.ip.take() {
            if let Some(i) = self.find(old) {
                self.drop_ns(i);
            }
        }
        let a6 = ak_proto::ipv6::pod6_of_v4(a.octets()).map(Ipv6Address::from);
        let mut n = Ns::new(a, a6, self.nic.mac, true);
        n.refs = 1;
        self.ns.insert(0, n);
        self.ip = Some(a);
        let o = a.octets();
        println!(
            "[pod]  pod ip {a}/16, pods in {}.{}.{}.0/24 (IPv6 {} in fd00:10:244::/56), one network namespace per pod",
            o[0],
            o[1],
            o[2],
            a6.map(|x| ak_proto::ipv6::fmt_ipv6(&x.octets()))
                .unwrap_or_default()
        );
        self.poll();
    }

    /// 一个 Pod 的命名空间：有就加一次引用，没有就建（MAC 按 IPv4 地址算）。
    pub fn netns_up(&mut self, ip4: &str, ip6: &str) -> Result<(), String> {
        let a = parse_ip(ip4).ok_or_else(|| format!("bad pod ip {ip4}"))?;
        let node = self.ip.ok_or("pod network has no address yet")?;
        if let Some(i) = self.find(a) {
            self.ns[i].refs += 1;
            return Ok(());
        }
        if a.octets()[..3] != node.octets()[..3] {
            return Err(format!("pod ip {a} is not in this node's range"));
        }
        if self.ns.len() >= MAX_NS {
            return Err("too many network namespaces on this node".into());
        }
        // 没给 IPv6 时按 IPv4 推（10.244.k.h ↔ fd00:10:244:k::h）
        let a6 = parse_ip6(ip6)
            .or_else(|| ak_proto::ipv6::pod6_of_v4(a.octets()).map(Ipv6Address::from));
        let mut n = Ns::new(a, a6, ak_proto::ipv6::pod_mac(a.octets()), false);
        // 集群外的地址：默认路由指向节点在 Pod 网络上的地址，网桥把这些包交给 nat.rs 从上联网卡转出去
        let _ = n.iface.routes_mut().add_default_ipv4_route(node);
        n.refs = 1;
        self.ns.push(n);
        println!(
            "[pod]  netns {a}{} up ({} namespaces)",
            a6.map(|x| format!(" / {}", ak_proto::ipv6::fmt_ipv6(&x.octets())))
                .unwrap_or_default(),
            self.ns.len()
        );
        self.poll();
        Ok(())
    }

    /// nat.rs 转回来的包：交给 Pod 地址是 `ip` 的命名空间
    pub fn inject(&mut self, ip: [u8; 4], f: Vec<u8>) {
        let a = Ipv4Address::from(ip);
        if let Some(i) = self.find(a) {
            if self.ns[i].dev.rx.len() < QUEUE_MAX {
                self.ns[i].dev.rx.push_back(f);
            }
        }
    }

    /// 去掉一次引用；没人用了就拆掉（它的监听、连接一起没了）。
    pub fn netns_down(&mut self, ip4: &str) {
        let Some(a) = parse_ip(ip4) else { return };
        let Some(i) = self.find(a) else { return };
        if self.ns[i].node {
            return;
        }
        self.ns[i].refs = self.ns[i].refs.saturating_sub(1);
        if self.ns[i].refs == 0 {
            self.drop_ns(i);
            println!("[pod]  netns {a} down ({} namespaces)", self.ns.len());
        }
    }

    fn drop_ns(&mut self, i: usize) {
        let key = self.ns[i].ip4;
        self.listeners.retain(|l| l.ns != key);
        self.conns.retain(|c| c.ns != key);
        self.udp_peers.retain(|p| p.1 != key);
        self.zombies.retain(|z| z.0 != key);
        if self.current == Some(key) {
            self.current = None;
        }
        if self.sel == Some(key) {
            self.sel = None;
        }
        self.ns.remove(i);
    }

    /// agent 选命名空间：接下来发起的连接从这个 Pod 出去（None 或者不认识的地址：节点自己）。
    pub fn netns_use(&mut self, ip4: Option<&str>) {
        self.current = ip4.and_then(parse_ip).filter(|a| self.find(*a).is_some());
    }

    /// 发起连接用的命名空间。
    pub fn current_ns(&self) -> Option<Ipv4Address> {
        self.current.or(self.ip)
    }

    /// 选定 [`TcpStack`] 方法作用的命名空间；不存在了就返回 false。
    pub fn select(&mut self, key: Ipv4Address) -> bool {
        let ok = self.find(key).is_some();
        self.sel = ok.then_some(key);
        ok
    }

    fn sel_ns(&mut self) -> &mut Ns {
        let i = self
            .sel
            .and_then(|k| self.find(k))
            .or_else(|| self.ip.and_then(|k| self.find(k)))
            .unwrap_or(0);
        &mut self.ns[i]
    }

    /// 免费 ARP（广播，发送方和目标都是自己）：交换机和别的节点靠它学到每个地址在哪。
    fn announce(&mut self, i: usize) {
        let (mac, ip) = (self.ns[i].mac, self.ns[i].ip4.octets());
        let mut f = vec![0u8; 42];
        f[0..6].copy_from_slice(&[0xff; 6]);
        f[6..12].copy_from_slice(&mac);
        f[12..14].copy_from_slice(&[0x08, 0x06]);
        f[14..22].copy_from_slice(&[0, 1, 8, 0, 6, 4, 0, 1]);
        f[22..28].copy_from_slice(&mac);
        f[28..32].copy_from_slice(&ip);
        f[32..38].copy_from_slice(&[0; 6]);
        f[38..42].copy_from_slice(&ip);
        self.to_nic(f);
    }

    fn to_nic(&mut self, f: Vec<u8>) {
        if self.out.len() < QUEUE_MAX * 4 {
            self.out.push_back(f);
        }
    }

    fn flush_nic(&mut self) {
        while self.nic.can_send() {
            let Some(f) = self.out.pop_front() else { break };
            self.nic.send(f.len(), |b| b.copy_from_slice(&f));
        }
    }

    /// 把一帧交给本节点的命名空间（`except` 是发出它的那个）；返回交出去了没有。
    fn deliver_local(&mut self, f: &[u8], except: Option<usize>) -> bool {
        if f.len() < 14 {
            return false;
        }
        let group = is_group(&f[0..6]);
        let mut any = false;
        for (i, n) in self.ns.iter_mut().enumerate() {
            if Some(i) == except {
                continue;
            }
            if (group || n.mac[..] == f[0..6]) && n.dev.rx.len() < QUEUE_MAX {
                n.dev.rx.push_back(f.to_vec());
                any = true;
                if !group {
                    break;
                }
            }
        }
        any
    }

    /// 网桥推进一轮：网卡收到的帧分给命名空间，每个命名空间跑一遍协议栈，发出的帧转给别的命名空间或网卡。
    pub fn poll(&mut self) {
        let t = clock::millis();
        for i in 0..self.ns.len() {
            if self.ns[i].announced == 0 || t >= self.ns[i].announced + ANNOUNCE_MS {
                self.announce(i);
                self.ns[i].announced = t.max(1);
            }
        }
        for _ in 0..8 {
            let mut got = 0;
            while got < 64 {
                let Some(f) = self.nic.recv(|f| f.to_vec()) else {
                    break;
                };
                got += 1;
                self.deliver_local(&f, None);
            }
            let ts = now();
            for n in self.ns.iter_mut() {
                n.iface.poll(ts, &mut n.dev, &mut n.sockets);
            }
            let mut internal = false;
            for i in 0..self.ns.len() {
                let frames = core::mem::take(&mut self.ns[i].dev.tx);
                for f in frames {
                    if f.len() < 14 {
                        continue;
                    }
                    // 发给自己的（回环、自己的 Pod IP，以及为它们问邻居的 ARP / 邻居请求）：交回给自己，不出命名空间
                    if self.ns[i].to_self(&f) {
                        if self.ns[i].dev.rx.len() < QUEUE_MAX {
                            self.ns[i].dev.rx.push_back(f);
                        }
                        internal = true;
                        continue;
                    }
                    // Pod 发往集群外的包（经默认路由交给网关）：做源地址转换，从上联网卡出去
                    if !self.ns[i].node && crate::nat::outbound(&f) {
                        continue;
                    }
                    let group = is_group(&f[0..6]);
                    let local = self.deliver_local(&f, Some(i));
                    internal |= local;
                    if group || !local {
                        self.to_nic(f);
                    }
                }
            }
            self.flush_nic();
            if !internal && got < 64 {
                break;
            }
        }
        self.pump();
    }

    fn new_listener(&mut self, i: usize, port: u16, kind: Kind) -> Result<SocketHandle, String> {
        let n = &mut self.ns[i];
        let ep = smoltcp::wire::IpListenEndpoint { addr: None, port };
        match kind {
            Kind::Udp => {
                let mut s = crate::net::udp_socket();
                s.bind(ep)
                    .map_err(|e| format!("listen udp {}:{port}: {e:?}", n.ip4))?;
                Ok(n.sockets.add(s))
            }
            Kind::Tcp(_) => {
                let mut s = tcp::Socket::new(
                    tcp::SocketBuffer::new(vec![0; BUF]),
                    tcp::SocketBuffer::new(vec![0; BUF]),
                );
                s.listen(ep)
                    .map_err(|e| format!("listen {}:{port}: {e:?}", n.ip4))?;
                Ok(n.sockets.add(s))
            }
        }
    }

    /// 地址对应的命名空间（空表示节点自己）；Pod 地址的命名空间不存在时建一个（老的 agent 不调 netns_up），
    /// 引用计数是 0：下一次 netns_down 或者节点自己清理时拆掉。
    fn ns_for(&mut self, ip: &str) -> Result<usize, String> {
        let node = self.ip.ok_or("pod network has no address yet")?;
        if ip.is_empty() {
            return self.find(node).ok_or_else(|| "no node namespace".into());
        }
        let a = parse_ip(ip).ok_or_else(|| format!("bad pod ip {ip}"))?;
        if let Some(i) = self.find(a) {
            return Ok(i);
        }
        self.netns_up(ip, "")?;
        let i = self.find(a).ok_or("cannot create the network namespace")?;
        self.ns[i].refs = 0;
        Ok(i)
    }

    pub fn listen(&mut self, ip: &str, port: u16, proto: Proto) -> Result<(), String> {
        let i = self.ns_for(ip)?;
        let key = self.ns[i].ip4;
        let kind = if proto == Proto::Udp {
            Kind::Udp
        } else {
            Kind::Tcp(proto)
        };
        let udp = kind == Kind::Udp;
        if let Some(l) = self
            .listeners
            .iter_mut()
            .find(|l| l.ns == key && l.port == port && (l.kind == Kind::Udp) == udp)
        {
            l.kind = kind;
            return Ok(());
        }
        let h = self.new_listener(i, port, kind)?;
        self.listeners.push(Listener {
            ns: key,
            port,
            kind,
            h,
        });
        Ok(())
    }

    /// Pod 网络上节点自己的地址（节点端口开在这里，见 main.rs 的 node_port_open）
    pub fn node_ip(&self) -> Option<String> {
        self.ip.map(|a| text(&a.into()))
    }

    /// 只关掉一种协议（同一个节点端口 TCP 和 UDP 可以各开一个）
    pub fn unlisten_proto(&mut self, ip: &str, port: u16, udp: bool) {
        let Some(key) = (if ip.is_empty() { self.ip } else { parse_ip(ip) }) else {
            return;
        };
        let Some(i) = self.find(key) else { return };
        let mut k = 0;
        while k < self.listeners.len() {
            let l = &self.listeners[k];
            if l.ns == key && l.port == port && (l.kind == Kind::Udp) == udp {
                let l = self.listeners.remove(k);
                match l.kind {
                    Kind::Tcp(_) => self.ns[i].sockets.get_mut::<tcp::Socket>(l.h).abort(),
                    Kind::Udp => self.udp_peers.retain(|p| p.2 != l.h || p.1 != key),
                }
                self.ns[i].sockets.remove(l.h);
                continue;
            }
            k += 1;
        }
    }

    pub fn unlisten(&mut self, ip: &str, port: u16) {
        let Some(key) = (if ip.is_empty() { self.ip } else { parse_ip(ip) }) else {
            return;
        };
        let Some(i) = self.find(key) else { return };
        let mut k = 0;
        while k < self.listeners.len() {
            let l = &self.listeners[k];
            if l.ns == key && l.port == port {
                let l = self.listeners.remove(k);
                match l.kind {
                    Kind::Tcp(_) => self.ns[i].sockets.get_mut::<tcp::Socket>(l.h).abort(),
                    Kind::Udp => self.udp_peers.retain(|p| p.2 != l.h || p.1 != key),
                }
                self.ns[i].sockets.remove(l.h);
                continue;
            }
            k += 1;
        }
    }

    /// 监听中的 socket 有人连上了：它变成一条连接，再开一个新的监听。
    fn pump(&mut self) {
        let mut k = 0;
        while k < self.listeners.len() {
            let Listener { ns, port, kind, h } = self.listeners[k];
            let Kind::Tcp(proto) = kind else {
                k += 1;
                continue;
            };
            let Some(i) = self.find(ns) else {
                self.listeners.remove(k);
                continue;
            };
            let s = self.ns[i].sockets.get_mut::<tcp::Socket>(h);
            if s.is_active() {
                let peer = s
                    .remote_endpoint()
                    .map(|e| text(&e.addr))
                    .unwrap_or_default();
                let id = self.next_conn;
                self.next_conn += 1;
                self.conns.push(Conn {
                    id,
                    ns,
                    port,
                    proto,
                    peer,
                    source: String::new(),
                    first: true,
                    h,
                    buf: Vec::new(),
                    since: clock::millis(),
                    last: clock::millis(),
                    handed: false,
                    closing: false,
                });
                match self.new_listener(i, port, kind) {
                    Ok(nh) => self.listeners[k].h = nh,
                    Err(e) => {
                        println!("[pod]  {e}");
                        self.listeners.remove(k);
                        continue;
                    }
                }
            }
            k += 1;
        }
        // 收数据、清理关掉的连接
        let now = clock::millis();
        let mut dead = Vec::new();
        for c in self.conns.iter_mut() {
            let Some(i) = self.ns.iter().position(|n| n.ip4 == c.ns) else {
                continue;
            };
            let s = self.ns[i].sockets.get_mut::<tcp::Socket>(c.h);
            while !c.closing && s.can_recv() && c.buf.len() < MAX_REQ + 4096 {
                let mut b = [0u8; 2048];
                match s.recv_slice(&mut b) {
                    Ok(0) | Err(_) => break,
                    Ok(k) => {
                        c.buf.extend_from_slice(&b[..k]);
                        c.last = now;
                    }
                }
            }
            let done = if c.closing {
                s.send_queue() == 0 || now > c.since + REQ_TIMEOUT_MS * 2
            } else if c.proto == Proto::Line {
                // 按行的连接：对方关了、收完了最后一行，或者空闲太久
                let up = !matches!(s.state(), tcp::State::Listen | tcp::State::SynReceived);
                if up && !s.may_recv() && c.buf.is_empty() && !c.handed {
                    c.closing = true;
                    c.since = now;
                    false
                } else {
                    !s.is_open() || (!c.handed && now > c.last + LINE_IDLE_MS)
                }
            } else {
                !s.is_open() || (!c.handed && now > c.since + REQ_TIMEOUT_MS)
            };
            if done {
                if c.closing && s.send_queue() == 0 {
                    s.close();
                } else {
                    s.abort();
                }
                dead.push((c.ns, c.h));
            }
        }
        // 已经发完、关掉的连接留给 smoltcp 发 FIN，句柄等它彻底关掉再回收
        self.conns.retain(|c| !dead.contains(&(c.ns, c.h)));
        self.zombies.extend(dead);
        self.reap();
    }

    fn reap(&mut self) {
        let z = core::mem::take(&mut self.zombies);
        let mut keep = Vec::new();
        for (key, h) in z {
            let Some(i) = self.find(key) else { continue };
            let st = self.ns[i].sockets.get_mut::<tcp::Socket>(h).state();
            if matches!(st, tcp::State::Closed | tcp::State::TimeWait) {
                self.ns[i].sockets.remove(h);
            } else {
                keep.push((key, h));
            }
        }
        self.zombies = keep;
    }

    /// 取一个收完了的请求
    pub fn accept(&mut self) -> Option<Incoming> {
        self.poll();
        // UDP：每个数据报一个请求，回答发回给发送方
        for k in 0..self.listeners.len() {
            let Listener { ns, port, kind, h } = self.listeners[k];
            if kind != Kind::Udp {
                continue;
            }
            let Some(i) = self.find(ns) else { continue };
            let s = self.ns[i].sockets.get_mut::<udp::Socket>(h);
            let mut buf = [0u8; 2048];
            if let Ok((n, meta)) = s.recv_slice(&mut buf) {
                let id = self.next_conn;
                self.next_conn += 1;
                self.udp_peers.push((id, ns, h, meta.endpoint));
                if self.udp_peers.len() > 64 {
                    self.udp_peers.remove(0);
                }
                return Some(Incoming {
                    conn: id,
                    ip: text(&ns.into()),
                    port,
                    method: "UDP".into(),
                    path: String::new(),
                    body: String::from_utf8_lossy(&buf[..n]).into_owned(),
                    source: String::new(),
                    peer: text(&meta.endpoint.addr),
                });
            }
        }
        let now = clock::millis();
        for c in self.conns.iter_mut().filter(|c| !c.handed && !c.closing) {
            let Some(i) = self.ns.iter().position(|n| n.ip4 == c.ns) else {
                continue;
            };
            let ip = text(&c.ns.into());
            if c.proto == Proto::Line {
                let s = self.ns[i].sockets.get_mut::<tcp::Socket>(c.h);
                let up = !matches!(s.state(), tcp::State::Listen | tcp::State::SynReceived);
                let eof = up && !s.may_recv();
                loop {
                    let line = match c.buf.iter().position(|b| *b == b'\n') {
                        Some(k) => c.buf.drain(..=k).collect::<Vec<u8>>(),
                        None if eof && !c.buf.is_empty() => core::mem::take(&mut c.buf),
                        None => break,
                    };
                    let text = String::from_utf8_lossy(&line)
                        .trim_end_matches('\n')
                        .trim_end_matches('\r')
                        .to_string();
                    if core::mem::replace(&mut c.first, false) {
                        if let Some(src) = text.strip_prefix(ak_agent::RAW_SOURCE) {
                            c.source = src.trim().to_string();
                            continue;
                        }
                    }
                    c.handed = true;
                    return Some(Incoming {
                        conn: c.id,
                        ip,
                        port: c.port,
                        method: "LINE".into(),
                        path: String::new(),
                        body: text,
                        source: c.source.clone(),
                        peer: c.peer.clone(),
                    });
                }
                continue;
            }
            if c.proto == Proto::Tcp {
                // 原始 TCP：对方关掉了写方向、停顿了一会儿、收满了，或者快超时了
                let s = self.ns[i].sockets.get_mut::<tcp::Socket>(c.h);
                // 握手还没完成时 may_recv 也是 false：先等连接建立
                let up = !matches!(s.state(), tcp::State::Listen | tcp::State::SynReceived);
                let ready = (up && !s.may_recv())
                    || (!c.buf.is_empty() && now > c.last + RAW_IDLE_MS)
                    || c.buf.len() >= MAX_REQ
                    || now + 500 > c.since + REQ_TIMEOUT_MS;
                if !ready {
                    continue;
                }
                c.handed = true;
                c.buf.truncate(MAX_REQ);
                return Some(Incoming {
                    conn: c.id,
                    ip,
                    port: c.port,
                    method: "TCP".into(),
                    path: String::new(),
                    body: String::from_utf8_lossy(&c.buf).into_owned(),
                    source: String::new(),
                    peer: c.peer.clone(),
                });
            }
            let Some(r) = parse_request(&c.buf) else {
                continue;
            };
            c.handed = true;
            let (method, path, source, body) = r;
            return Some(Incoming {
                conn: c.id,
                ip,
                port: c.port,
                method,
                path,
                body,
                source,
                peer: c.peer.clone(),
            });
        }
        None
    }

    pub fn respond(&mut self, conn: u32, code: u16, body: &str) {
        if let Some(k) = self.udp_peers.iter().position(|p| p.0 == conn) {
            let (_, key, h, peer) = self.udp_peers.remove(k);
            let data = &body.as_bytes()[..body.len().min(1400)];
            if let Some(i) = self.find(key) {
                let _ = self.ns[i]
                    .sockets
                    .get_mut::<udp::Socket>(h)
                    .send_slice(data, peer);
            }
            self.poll();
            return;
        }
        let Some(c) = self.conns.iter_mut().find(|c| c.id == conn) else {
            return;
        };
        let reason = match code {
            200 => "OK",
            403 => "Forbidden",
            404 => "Not Found",
            _ => "Error",
        };
        let line = c.proto == Proto::Line;
        let resp = if c.proto != Proto::Http {
            String::from(body)
        } else {
            format!(
                "HTTP/1.1 {code} {reason}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
        };
        let mut sent = 0;
        let deadline = clock::millis() + REQ_TIMEOUT_MS;
        if line {
            // 按行的连接写完不关，等下一行
            c.handed = false;
            c.last = clock::millis();
        } else {
            c.closing = true;
            c.since = clock::millis();
        }
        let (h, key) = (c.h, c.ns);
        while sent < resp.len() {
            let Some(i) = self.find(key) else { break };
            let s2 = self.ns[i].sockets.get_mut::<tcp::Socket>(h);
            if !s2.is_open() {
                break;
            }
            if s2.can_send() {
                match s2.send_slice(&resp.as_bytes()[sent..]) {
                    Ok(k) => sent += k,
                    Err(_) => break,
                }
            }
            if sent < resp.len() {
                self.poll();
                if clock::millis() > deadline {
                    break;
                }
            }
        }
        self.poll();
    }

    // ------------------------------------------------------------------ ping

    /// 在选定的命名空间（[`PodNet::select`]）里开一个 ICMP socket。
    pub fn ping_open(&mut self, ident: u16) -> Result<SocketHandle, String> {
        let n = self.sel_ns();
        let mut s = icmp::Socket::new(
            icmp::PacketBuffer::new(vec![icmp::PacketMetadata::EMPTY; 4], vec![0; 1024]),
            icmp::PacketBuffer::new(vec![icmp::PacketMetadata::EMPTY; 4], vec![0; 1024]),
        );
        s.bind(icmp::Endpoint::Ident(ident))
            .map_err(|e| format!("icmp bind: {e:?}"))?;
        Ok(n.sockets.add(s))
    }

    /// 推进一次 ping：还没发出去就发一个回显请求；收到对方的回显回答时返回 true。
    pub fn ping_step(
        &mut self,
        h: SocketHandle,
        to: IpAddress,
        ident: u16,
        sent: &mut bool,
    ) -> bool {
        let caps = DeviceCapabilities::default();
        let n = self.sel_ns();
        let src6 = n.ip6;
        let s = n.sockets.get_mut::<icmp::Socket>(h);
        let data = b"ak-ping";
        if !*sent && s.can_send() {
            match to {
                IpAddress::Ipv4(_) => {
                    let r = Icmpv4Repr::EchoRequest {
                        ident,
                        seq_no: 1,
                        data,
                    };
                    if let Ok(buf) = s.send(r.buffer_len(), to) {
                        r.emit(&mut Icmpv4Packet::new_unchecked(buf), &caps.checksum);
                        *sent = true;
                    }
                }
                IpAddress::Ipv6(dst) => {
                    let Some(src) = src6 else { return false };
                    let r = Icmpv6Repr::EchoRequest {
                        ident,
                        seq_no: 1,
                        data,
                    };
                    if let Ok(buf) = s.send(r.buffer_len(), to) {
                        r.emit(
                            &src,
                            &dst,
                            &mut Icmpv6Packet::new_unchecked(buf),
                            &caps.checksum,
                        );
                        *sent = true;
                    }
                }
            }
        }
        while let Ok((payload, from)) = s.recv() {
            if from != to {
                continue;
            }
            let ok = match to {
                IpAddress::Ipv4(_) => Icmpv4Packet::new_checked(payload)
                    .ok()
                    .and_then(|p| Icmpv4Repr::parse(&p, &caps.checksum).ok())
                    .is_some_and(
                        |r| matches!(r, Icmpv4Repr::EchoReply { ident: i, .. } if i == ident),
                    ),
                IpAddress::Ipv6(dst) => match src6 {
                    Some(src) => Icmpv6Packet::new_checked(payload)
                        .ok()
                        .and_then(|p| Icmpv6Repr::parse(&dst, &src, &p, &caps.checksum).ok())
                        .is_some_and(
                            |r| matches!(r, Icmpv6Repr::EchoReply { ident: i, .. } if i == ident),
                        ),
                    None => false,
                },
            };
            if ok {
                return true;
            }
        }
        false
    }

    pub fn ping_close(&mut self, h: SocketHandle) {
        self.sel_ns().sockets.remove(h);
    }

    /// 选定的命名空间有没有这个地址（发给自己的包不出命名空间）。
    pub fn sel_owns(&mut self, a: &IpAddress) -> bool {
        self.sel_ns().has(a)
    }
}

// ------------------------------------------------------------------ Linux 程序的 socket（linuxnet.rs）

/// 一个 Pod 的命名空间里给 Linux socket 用的部分：socket 表、接口（连接要它的上下文）、地址
pub struct Lx<'a> {
    pub sockets: &'a mut SocketSet<'static>,
    pub iface: &'a mut Interface,
    pub ip4: Ipv4Address,
    pub ip6: Option<Ipv6Address>,
}

impl PodNet {
    /// 按 Pod 的 IPv4 地址找它的命名空间
    pub fn lx(&mut self, key: Ipv4Address) -> Option<Lx<'_>> {
        let i = self.find(key)?;
        let n = &mut self.ns[i];
        Some(Lx {
            sockets: &mut n.sockets,
            iface: &mut n.iface,
            ip4: n.ip4,
            ip6: n.ip6,
        })
    }

    /// 命名空间自己的临时端口
    pub fn lx_port(&mut self, key: Ipv4Address) -> Option<u16> {
        let i = self.find(key)?;
        Some(self.ns[i].port())
    }

    /// 关掉一个 Linux socket：TCP 发 FIN（smoltcp 发完、对方确认后回收句柄），UDP 马上拿掉
    pub fn lx_close(&mut self, key: Ipv4Address, h: SocketHandle, tcp_sock: bool, abort: bool) {
        let Some(i) = self.find(key) else { return };
        if tcp_sock {
            let t = self.ns[i].sockets.get_mut::<tcp::Socket>(h);
            if abort {
                t.abort();
            } else {
                t.close();
            }
            self.zombies.push((key, h));
            self.poll();
        } else {
            self.ns[i].sockets.remove(h);
        }
    }

    /// 命名空间里这个端口有没有被服务型 Pod 的监听占着
    pub fn lx_port_taken(&self, key: Ipv4Address, port: u16, udp: bool) -> bool {
        self.listeners
            .iter()
            .any(|l| l.ns == key && l.port == port && (l.kind == Kind::Udp) == udp)
    }
}

impl TcpStack for PodNet {
    fn connect(&mut self, to: IpEndpoint, rx: usize, tx: usize) -> Result<SocketHandle, String> {
        let n = self.sel_ns();
        let s = tcp::Socket::new(
            tcp::SocketBuffer::new(vec![0; rx]),
            tcp::SocketBuffer::new(vec![0; tx]),
        );
        let h = n.sockets.add(s);
        let port = n.port();
        let cx = n.iface.context();
        n.sockets
            .get_mut::<tcp::Socket>(h)
            .connect(cx, to, port)
            .map_err(|e| format!("connect {to}: {e:?}"))?;
        Ok(h)
    }
    fn poll(&mut self) {
        PodNet::poll(self)
    }
    fn tcp(&mut self, h: SocketHandle) -> &mut tcp::Socket<'static> {
        self.sel_ns().sockets.get_mut::<tcp::Socket>(h)
    }
    fn close(&mut self, h: SocketHandle) {
        self.sel_ns().sockets.get_mut::<tcp::Socket>(h).abort();
        let key = self.sel;
        PodNet::poll(self);
        self.sel = key;
        self.sel_ns().sockets.remove(h);
    }
    fn udp_open(&mut self) -> Result<SocketHandle, String> {
        let n = self.sel_ns();
        let mut s = crate::net::udp_socket();
        let port = n.port();
        s.bind(port).map_err(|e| format!("udp bind: {e:?}"))?;
        Ok(n.sockets.add(s))
    }
    fn udp(&mut self, h: SocketHandle) -> &mut udp::Socket<'static> {
        self.sel_ns().sockets.get_mut::<udp::Socket>(h)
    }
    fn udp_close(&mut self, h: SocketHandle) {
        self.sel_ns().sockets.remove(h);
    }
}

/// 收完整的 HTTP/1.1 请求（头 + Content-Length 那么长的体）才返回。
/// 返回 (方法, 路径, X-AK-Source, 请求体)。
pub(crate) fn parse_request(buf: &[u8]) -> Option<(String, String, String, String)> {
    let end = buf.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = core::str::from_utf8(&buf[..end]).ok()?;
    let mut lines = head.split("\r\n");
    let mut first = lines.next()?.split_whitespace();
    let method = first.next()?.to_string();
    let path = first.next()?.to_string();
    let mut len = 0usize;
    let mut source = String::new();
    for l in lines {
        if let Some((k, v)) = l.split_once(':') {
            let k = k.trim();
            if k.eq_ignore_ascii_case("content-length") {
                len = v.trim().parse().ok()?;
            } else if k.eq_ignore_ascii_case("x-ak-source") {
                source = v.trim().to_string();
            }
        }
    }
    let len = len.min(MAX_REQ);
    let body = &buf[end + 4..];
    if body.len() < len {
        return None;
    }
    Some((
        method,
        path,
        source,
        String::from_utf8_lossy(&body[..len]).into_owned(),
    ))
}
