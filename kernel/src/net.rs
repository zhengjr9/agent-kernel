//! 网络栈：virtio-net + smoltcp（IPv4、DHCP、TCP）。
//!
//! - 开机时找 virtio-net 网卡，用 DHCP 拿地址（QEMU user 网络是 10.0.2.15/24，网关 10.0.2.2）；
//! - 内核命令行带 `cp=IP:端口` 时，节点和控制面之间的链路走 TCP（[`TcpLink`]），不再用 COM2；
//! - Agent 的 `http` 工具在这里发 HTTP/1.1 请求（[`http`]）；
//! - 域名用 UDP 查 DNS（[`resolve`]）：控制面开了集群 DNS 时（WELCOME 带 `dns=端口`）查控制面，
//!   否则查 DHCP 给的 DNS 服务器。
//!
//! 内核是单核轮询的，网络栈放在一个全局里，谁要用就先 `poll` 一下。
//!
//! 上联网卡只有 IPv4（QEMU user 网络）；IPv6 只在 Pod 网络（fd00:10:244::/56）上，见 `podnet.rs`。
use crate::clock;
use crate::println;
use crate::virtio_net::VirtioNet;
use alloc::collections::VecDeque;
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::socket::{dhcpv4, tcp, udp};
use smoltcp::time::Instant;
use smoltcp::wire::{
    EthernetAddress, HardwareAddress, IpAddress, IpCidr, IpEndpoint, Ipv4Address, Ipv6Address,
};

pub(crate) struct Dev(pub(crate) VirtioNet);

pub(crate) struct Rx(pub(crate) Vec<u8>);
pub(crate) struct Tx<'a>(pub(crate) &'a mut VirtioNet);

impl RxToken for Rx {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(&self.0)
    }
}

impl TxToken for Tx<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        self.0.send(len, f)
    }
}

impl Device for Dev {
    type RxToken<'a> = Rx;
    type TxToken<'a> = Tx<'a>;
    fn receive(&mut self, _t: Instant) -> Option<(Rx, Tx<'_>)> {
        loop {
            let frame = self.0.recv(|f| f.to_vec())?;
            // Pod 出站流量（nat.rs）的回包：改回 Pod 的地址交给它的命名空间，不给节点自己的协议栈
            if crate::nat::inbound(&frame) {
                continue;
            }
            return Some((Rx(frame), Tx(&mut self.0)));
        }
    }
    fn transmit(&mut self, _t: Instant) -> Option<Tx<'_>> {
        self.0.can_send().then(|| Tx(&mut self.0))
    }
    fn capabilities(&self) -> DeviceCapabilities {
        let mut c = DeviceCapabilities::default();
        c.medium = Medium::Ethernet;
        c.max_transmission_unit = 1514;
        c
    }
}

pub struct Net {
    dev: Dev,
    iface: Interface,
    sockets: SocketSet<'static>,
    dhcp: SocketHandle,
    pub ip: Option<Ipv4Address>,
    next_port: u16,
    /// DHCP 给的 DNS 服务器
    dhcp_dns: Option<Ipv4Address>,
    /// 集群 DNS（控制面地址 + WELCOME 里的端口）
    pub cluster_dns: Option<IpEndpoint>,
    dns_id: u16,
    /// 当前连着的控制面地址（集群 DNS 在同一台机器上）
    pub cp: Option<IpAddress>,
}

static mut NET: Option<Net> = None;

/// 全局网络栈（单核内核，不会并发访问）。
pub fn get() -> Option<&'static mut Net> {
    unsafe { (*core::ptr::addr_of_mut!(NET)).as_mut() }
}

pub(crate) fn now() -> Instant {
    Instant::from_millis(clock::millis() as i64)
}

/// 找网卡、起 DHCP，最多等 `wait_ms` 拿地址。没有网卡返回 None。
pub fn init(wait_ms: u64) -> Option<&'static mut Net> {
    // Pod 网卡（MAC 52:54:00:a4:..）留给 podnet
    let nic = VirtioNet::probe_where(|m| !crate::virtio_net::is_pod_mac(m))?;
    let mac = nic.mac;
    let mut dev = Dev(nic);
    let mut cfg = Config::new(HardwareAddress::Ethernet(EthernetAddress(mac)));
    cfg.random_seed = clock::rdtsc();
    let iface = Interface::new(cfg, &mut dev, now());
    let mut sockets = SocketSet::new(vec![]);
    let dhcp = sockets.add(dhcpv4::Socket::new());
    let net = Net {
        dev,
        iface,
        sockets,
        dhcp,
        ip: None,
        next_port: 49152 + (clock::rdtsc() % 8192) as u16,
        dhcp_dns: None,
        cluster_dns: None,
        dns_id: clock::rdtsc() as u16,
        cp: None,
    };
    unsafe { *core::ptr::addr_of_mut!(NET) = Some(net) };
    let n = get()?;
    let deadline = clock::millis() + wait_ms;
    while n.ip.is_none() && clock::millis() < deadline {
        n.poll();
    }
    Some(n)
}

impl Net {
    /// 网卡收包有中断（MSI-X）。
    pub fn irq(&self) -> bool {
        self.dev.0.irq
    }

    pub fn mac(&self) -> [u8; 6] {
        self.dev.0.mac
    }

    /// 推进协议栈：收发帧、跑定时器、处理 DHCP。
    pub fn poll(&mut self) {
        self.iface.poll(now(), &mut self.dev, &mut self.sockets);
        if let Some(ev) = self.sockets.get_mut::<dhcpv4::Socket>(self.dhcp).poll() {
            match ev {
                dhcpv4::Event::Configured(c) => {
                    self.iface.update_ip_addrs(|a| {
                        a.clear();
                        let _ = a.push(IpCidr::Ipv4(c.address));
                    });
                    if let Some(r) = c.router {
                        let _ = self.iface.routes_mut().add_default_ipv4_route(r);
                    }
                    self.ip = Some(c.address.address());
                    self.dhcp_dns = c.dns_servers.first().copied();
                    crate::nat::set_uplink(
                        Some(c.address.address().octets()),
                        c.router.map(|r| r.octets()),
                    );
                    println!("[net]  dhcp: {} via {:?}", c.address, c.router);
                }
                dhcpv4::Event::Deconfigured => {
                    self.iface.update_ip_addrs(|a| a.clear());
                    self.iface.routes_mut().remove_default_ipv4_route();
                    crate::nat::set_uplink(None, None);
                    // 刚启动时 DHCP 也会先报一次 Deconfigured，那时本来就没有地址
                    if self.ip.take().is_some() {
                        println!("[net]  dhcp: lease lost");
                    }
                }
            }
        }
    }

    /// 原样发一帧（nat.rs 转发 Pod 的出站包）；网卡没空位时丢掉
    pub fn send_raw(&mut self, f: &[u8]) -> bool {
        if !self.dev.0.can_send() {
            return false;
        }
        self.dev.0.send(f.len(), |b| b.copy_from_slice(f));
        true
    }

    fn port(&mut self) -> u16 {
        self.next_port = if self.next_port >= 65000 {
            49152
        } else {
            self.next_port + 1
        };
        self.next_port
    }

    /// 开一个 TCP 连接（非阻塞，连上与否看 [`Net::tcp`] 的状态）。
    pub fn connect(
        &mut self,
        to: IpEndpoint,
        rx: usize,
        tx: usize,
    ) -> Result<SocketHandle, String> {
        let s = tcp::Socket::new(
            tcp::SocketBuffer::new(vec![0; rx]),
            tcp::SocketBuffer::new(vec![0; tx]),
        );
        let h = self.sockets.add(s);
        let port = self.port();
        let cx = self.iface.context();
        self.sockets
            .get_mut::<tcp::Socket>(h)
            .connect(cx, to, port)
            .map_err(|e| format!("connect {to}: {e:?}"))?;
        Ok(h)
    }

    pub fn tcp(&mut self, h: SocketHandle) -> &mut tcp::Socket<'static> {
        self.sockets.get_mut::<tcp::Socket>(h)
    }

    /// socket 表（上联网卡上的节点端口用，见 uplinkport.rs）
    pub(crate) fn sockets(&mut self) -> &mut SocketSet<'static> {
        &mut self.sockets
    }

    pub fn close(&mut self, h: SocketHandle) {
        self.tcp(h).abort();
        self.poll();
        self.sockets.remove(h);
    }
}

/// http 用的 TCP 栈：上联网卡（[`Net`]）或 Pod 网卡（[`crate::podnet::PodNet`]）。
pub(crate) trait TcpStack {
    fn connect(&mut self, to: IpEndpoint, rx: usize, tx: usize) -> Result<SocketHandle, String>;
    fn poll(&mut self);
    fn tcp(&mut self, h: SocketHandle) -> &mut tcp::Socket<'static>;
    fn close(&mut self, h: SocketHandle);
    /// 开一个绑在临时端口上的 UDP socket（`udp` 工具）。
    fn udp_open(&mut self) -> Result<SocketHandle, String>;
    fn udp(&mut self, h: SocketHandle) -> &mut udp::Socket<'static>;
    fn udp_close(&mut self, h: SocketHandle);
}

/// `udp` 工具用的 socket：几个包的缓冲就够了。
pub(crate) fn udp_socket() -> udp::Socket<'static> {
    udp::Socket::new(
        udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; 4], vec![0; 4096]),
        udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; 4], vec![0; 4096]),
    )
}

impl TcpStack for Net {
    fn connect(&mut self, to: IpEndpoint, rx: usize, tx: usize) -> Result<SocketHandle, String> {
        Net::connect(self, to, rx, tx)
    }
    fn poll(&mut self) {
        Net::poll(self)
    }
    fn tcp(&mut self, h: SocketHandle) -> &mut tcp::Socket<'static> {
        Net::tcp(self, h)
    }
    fn close(&mut self, h: SocketHandle) {
        Net::close(self, h)
    }
    fn udp_open(&mut self) -> Result<SocketHandle, String> {
        let mut s = udp_socket();
        s.bind(self.port())
            .map_err(|e| format!("udp bind: {e:?}"))?;
        Ok(self.sockets.add(s))
    }
    fn udp(&mut self, h: SocketHandle) -> &mut udp::Socket<'static> {
        self.sockets.get_mut::<udp::Socket>(h)
    }
    fn udp_close(&mut self, h: SocketHandle) {
        self.sockets.remove(h);
    }
}

const DNS_TIMEOUT_MS: u64 = 2_000;

impl Net {
    /// 查一个名字的 A 记录（UDP，超时重试一次）。
    pub fn resolve(&mut self, name: &str) -> Result<[u8; 4], String> {
        let server = self
            .cluster_dns
            .or_else(|| {
                self.dhcp_dns
                    .map(|d| IpEndpoint::new(IpAddress::Ipv4(d), 53))
            })
            .ok_or("no DNS server (no cluster DNS and none from DHCP)")?;
        if self.ip.is_none() {
            return Err("network is not configured (no DHCP lease)".into());
        }
        let mut sock = udp::Socket::new(
            udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; 4], vec![0; 2048]),
            udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; 4], vec![0; 2048]),
        );
        let port = self.port();
        sock.bind(port).map_err(|e| format!("dns bind: {e:?}"))?;
        let h = self.sockets.add(sock);
        let mut result = Err(format!("DNS server {server} did not answer"));
        'tries: for _ in 0..2 {
            self.dns_id = self.dns_id.wrapping_add(1);
            let id = self.dns_id;
            let q = match ak_proto::dns::query(id, name) {
                Ok(q) => ak_proto::dns::with_edns(q, 1232),
                Err(e) => {
                    result = Err(e.into());
                    break;
                }
            };
            if let Err(e) = self
                .sockets
                .get_mut::<udp::Socket>(h)
                .send_slice(&q, server)
            {
                result = Err(format!("dns send: {e:?}"));
                break;
            }
            let deadline = clock::millis() + DNS_TIMEOUT_MS;
            while clock::millis() < deadline {
                self.poll();
                let s = self.sockets.get_mut::<udp::Socket>(h);
                let mut buf = [0u8; 1500];
                if let Ok((n, _)) = s.recv_slice(&mut buf) {
                    match ak_proto::dns::parse_response(&buf[..n], id) {
                        Ok(a) => {
                            result = Ok(a[0]);
                            break 'tries;
                        }
                        // 别的查询的响应（id 不对）就接着等
                        Err("bad DNS response") => continue,
                        Err(e) => {
                            result = Err(format!("{name}: {e}"));
                            break 'tries;
                        }
                    }
                }
            }
        }
        self.sockets.remove(h);
        result
    }
}

impl Net {
    /// 查一个名字的 AAAA 记录（集群 DNS，经上联网卡的 IPv4 去问；超时重试一次）。
    pub fn resolve6(&mut self, name: &str) -> Result<[u8; 16], String> {
        let server = self
            .cluster_dns
            .or_else(|| {
                self.dhcp_dns
                    .map(|d| IpEndpoint::new(IpAddress::Ipv4(d), 53))
            })
            .ok_or("no DNS server (no cluster DNS and none from DHCP)")?;
        if self.ip.is_none() {
            return Err("network is not configured (no DHCP lease)".into());
        }
        let mut sock = udp::Socket::new(
            udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; 4], vec![0; 2048]),
            udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; 4], vec![0; 2048]),
        );
        let port = self.port();
        sock.bind(port).map_err(|e| format!("dns bind: {e:?}"))?;
        let h = self.sockets.add(sock);
        let mut result = Err(format!("DNS server {server} did not answer"));
        'tries: for _ in 0..2 {
            self.dns_id = self.dns_id.wrapping_add(1);
            let id = self.dns_id;
            let q = match ak_proto::dns::query_type(id, name, ak_proto::dns::TYPE_AAAA) {
                Ok(q) => ak_proto::dns::with_edns(q, 1232),
                Err(e) => {
                    result = Err(e.into());
                    break;
                }
            };
            if let Err(e) = self
                .sockets
                .get_mut::<udp::Socket>(h)
                .send_slice(&q, server)
            {
                result = Err(format!("dns send: {e:?}"));
                break;
            }
            let deadline = clock::millis() + DNS_TIMEOUT_MS;
            while clock::millis() < deadline {
                self.poll();
                let s = self.sockets.get_mut::<udp::Socket>(h);
                let mut buf = [0u8; 1500];
                if let Ok((n, _)) = s.recv_slice(&mut buf) {
                    match ak_proto::dns::parse_response6(&buf[..n], id) {
                        Ok(a) => {
                            result = Ok(a[0]);
                            break 'tries;
                        }
                        Err("bad DNS response") => continue,
                        Err(e) => {
                            result = Err(format!("{name}: {e}"));
                            break 'tries;
                        }
                    }
                }
            }
        }
        self.sockets.remove(h);
        result
    }
}

/// `IP:端口[,IP:端口…]`（高可用时有多个控制面副本）。
pub fn parse_endpoints(s: &str) -> Option<Vec<IpEndpoint>> {
    let v: Option<Vec<IpEndpoint>> = s.split(',').map(parse_endpoint).collect();
    v.filter(|v| !v.is_empty())
}

pub fn parse_endpoint(s: &str) -> Option<IpEndpoint> {
    let (host, port) = s.rsplit_once(':')?;
    let ip: Ipv4Address = host.parse().ok()?;
    Some(IpEndpoint::new(IpAddress::Ipv4(ip), port.parse().ok()?))
}

// ------------------------------------------------------------------ 控制面链路

/// 走 TCP 的控制面链路：断了就重连，重连后控制面发 RESYNC，节点重新 HELLO。
/// 有多个控制面地址时，连不上、被断开（比如连到的副本不是主副本）就换下一个。
pub struct TcpLink {
    eps: Vec<IpEndpoint>,
    idx: usize,
    to: IpEndpoint,
    since: u64,
    sock: Option<SocketHandle>,
    out: VecDeque<u8>,
    inb: VecDeque<u8>,
    retry_at: u64,
    connected_once: bool,
}

impl TcpLink {
    pub fn new(eps: Vec<IpEndpoint>) -> TcpLink {
        TcpLink {
            to: eps[0],
            eps,
            idx: 0,
            since: 0,
            sock: None,
            out: VecDeque::new(),
            inb: VecDeque::new(),
            retry_at: 0,
            connected_once: false,
        }
    }

    fn pump(&mut self) {
        let Some(n) = get() else { return };
        n.poll();
        if n.ip.is_none() {
            return;
        }
        let h = match self.sock {
            Some(h) => h,
            None => {
                if clock::millis() < self.retry_at {
                    return;
                }
                self.to = self.eps[self.idx % self.eps.len()];
                n.cp = Some(self.to.addr);
                match n.connect(self.to, 64 * 1024, 64 * 1024) {
                    Ok(h) => {
                        self.sock = Some(h);
                        self.since = clock::millis();
                        h
                    }
                    Err(e) => {
                        println!("[net]  {e}");
                        self.retry_at = clock::millis() + 1000;
                        return;
                    }
                }
            }
        };
        let s = n.tcp(h);
        // 3 秒还没连上也算失败
        let stuck = !s.may_send() && !self.connected_once && clock::millis() > self.since + 3000;
        // 对方关了连接（比如连到的副本不是主副本，回 REJECT 后关掉）：收完剩下的数据就换下一个地址
        let peer_closed = self.connected_once && !s.may_recv() && !s.can_recv();
        if !s.is_open() || stuck || peer_closed {
            // 连接断了（或没连上）：换下一个地址，稍后重连
            n.close(h);
            self.sock = None;
            self.idx += 1;
            let multi = self.eps.len() > 1;
            self.retry_at = clock::millis() + if multi { 200 } else { 1000 };
            if self.connected_once {
                println!("[net]  control plane connection lost, reconnecting");
                self.connected_once = false;
            }
            return;
        }
        if s.may_send() && !self.connected_once {
            self.connected_once = true;
            println!("[net]  connected to control plane {}", self.to);
        }
        while s.can_send() && !self.out.is_empty() {
            let (a, b) = self.out.as_slices();
            let chunk = if a.is_empty() { b } else { a };
            match s.send_slice(chunk) {
                Ok(0) | Err(_) => break,
                Ok(k) => {
                    self.out.drain(..k);
                }
            }
        }
        while s.can_recv() {
            let mut buf = [0u8; 2048];
            match s.recv_slice(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(k) => self.inb.extend(&buf[..k]),
            }
        }
        n.poll();
    }
}

impl ak_agent::Link for TcpLink {
    fn read_byte(&mut self) -> Option<u8> {
        if self.inb.is_empty() {
            self.pump();
        }
        self.inb.pop_front()
    }
    fn write_str(&mut self, s: &str) {
        // 连接没好时先攒着；攒太多（控制面长时间不在）就丢掉最旧的
        self.out.extend(s.as_bytes());
        while self.out.len() > 1024 * 1024 {
            self.out.pop_front();
        }
        self.pump();
    }
}

// ------------------------------------------------------------------ HTTP 客户端

const HTTP_MAX: usize = 96 * 1024;
const HTTP_TIMEOUT_MS: u64 = 15_000;

/// 一个进行中的 HTTP/1.1 请求（不阻塞：[`HttpConn::step`] 推进一次）。
pub struct HttpConn {
    pod: bool,
    /// Pod 网络上的连接在哪个网络命名空间里（发起它的 Pod；节点自己的是节点地址）
    ns: Option<Ipv4Address>,
    /// `icmp://`：ping，发一个回显请求等回答，结果是往返的毫秒数
    icmp: bool,
    started: u64,
    /// `udp://`：发一个数据报，等一个回答
    udp: bool,
    /// `tcp://`：原始字节，发完关掉写方向，读到对方关闭，不解析 HTTP
    raw: bool,
    /// 写方向已经关了
    shut: bool,
    /// 连接建立过（握手完成）
    up: bool,
    h: SocketHandle,
    ep: IpEndpoint,
    req: Vec<u8>,
    sent: usize,
    resp: Vec<u8>,
    deadline: u64,
}

fn stack(pod: bool, ns: Option<Ipv4Address>) -> Option<&'static mut dyn TcpStack> {
    if pod {
        let p = crate::podnet::get()?;
        // 先选好命名空间：连接的 socket 在那个命名空间自己的表里
        if !p.select(ns?) {
            return None;
        }
        Some(p as &mut dyn TcpStack)
    } else {
        get().map(|n| n as &mut dyn TcpStack)
    }
}

/// 发一个 HTTP/1.1 请求，返回 (状态码, 响应体)。`http://主机[:端口]/路径`：主机是域名时
/// `ip` 是 agent 解析出的地址（Host 头仍然写域名）。
pub fn http(
    method: &str,
    url: &str,
    body: &str,
    ip: Option<[u8; 4]>,
    source: &str,
) -> Result<(u16, String), String> {
    let mut c = http_begin(method, url, body, ip, source)?;
    loop {
        if let Some(r) = c.step() {
            return r;
        }
    }
}

/// 发起请求（建 TCP 连接），之后反复 [`HttpConn::step`]。
pub fn http_begin(
    method: &str,
    url: &str,
    body: &str,
    ip: Option<[u8; 4]>,
    source: &str,
) -> Result<HttpConn, String> {
    let raw = url.starts_with("tcp://");
    let udp = url.starts_with("udp://");
    let icmp = url.starts_with("icmp://");
    let rest = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("tcp://"))
        .or_else(|| url.strip_prefix("udp://"))
        .or_else(|| url.strip_prefix("icmp://"))
        .ok_or("only http:// URLs are supported")?;
    let (hostport, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    // IPv6 地址写在方括号里：`[fd00:10:244:3::7]:8080`
    let (host, port) = match ak_proto::ipv6::split_host_port(hostport) {
        Some((h, Some(p))) => (
            h,
            p.parse::<u16>().map_err(|_| format!("bad port in {url}"))?,
        ),
        Some((h, None)) => (h, 80),
        None => return Err(format!("bad host in {url}")),
    };
    let addr: IpAddress = match ip {
        Some(a) => IpAddress::Ipv4(Ipv4Address::new(a[0], a[1], a[2], a[3])),
        None => match ak_proto::ipv6::IpAddr::parse(host) {
            Some(ak_proto::ipv6::IpAddr::V4(a)) => {
                IpAddress::Ipv4(Ipv4Address::new(a[0], a[1], a[2], a[3]))
            }
            Some(ak_proto::ipv6::IpAddr::V6(a)) => IpAddress::Ipv6(Ipv6Address::from(a)),
            None => return Err(format!("cannot resolve {host}")),
        },
    };
    let ep = IpEndpoint::new(addr, port);
    // 10.244.0.0/16 和 fd00:10:244::/56 是 Pod 网络，走第二块网卡直连对端节点
    let pod = crate::podnet::get().is_some_and(|p| match addr {
        IpAddress::Ipv4(a) => p.covers(a),
        IpAddress::Ipv6(a) => p.covers6(a),
    });
    if !pod {
        if addr.version() == smoltcp::wire::IpVersion::Ipv6 {
            return Err(format!(
                "no route to {host}: this node has IPv6 only on the pod network"
            ));
        }
        if icmp {
            return Err(format!("ping {host}: ping only works on the pod network"));
        }
        let n = get().ok_or("this node has no network")?;
        if n.ip.is_none() {
            return Err("network is not configured (no DHCP lease)".into());
        }
    }
    // 从哪个网络命名空间发出：agent 选的 Pod（netns_use），没选就是节点自己
    let ns = if pod {
        crate::podnet::get().and_then(|p| p.current_ns())
    } else {
        None
    };
    if icmp {
        let p = crate::podnet::get().ok_or("this node has no pod network")?;
        if !p.select(ns.ok_or("pod network has no address yet")?) {
            return Err("network namespace went away".into());
        }
        let ident = (clock::rdtsc() as u16) | 1;
        let own = p.sel_owns(&addr);
        let h = p.ping_open(ident)?;
        return Ok(HttpConn {
            pod,
            ns,
            icmp: true,
            started: clock::millis(),
            udp: false,
            raw: false,
            // 发给自己：不出命名空间，马上回答
            shut: own,
            up: false,
            h,
            ep,
            req: Vec::new(),
            sent: 0,
            resp: Vec::from([ident as u8, (ident >> 8) as u8]),
            deadline: clock::millis() + UDP_TIMEOUT_MS,
        });
    }
    let req = if raw || udp {
        String::from(body)
    } else {
        format!(
        "{method} {path} HTTP/1.1\r\nHost: {hostport}\r\nUser-Agent: ak-kernel\r\nX-AK-Source: {source}\r\nConnection: close\r\nContent-Length: {}\r\n{}\r\n{body}",
        body.len(),
        if body.is_empty() {
            ""
        } else {
            "Content-Type: application/json\r\n"
        }
    )
    };
    let n = stack(pod, ns).ok_or("this node has no network")?;
    if udp && req.len() > 1400 {
        return Err("a UDP datagram can carry at most 1400 bytes here".into());
    }
    let h = if udp {
        n.udp_open()?
    } else {
        n.connect(ep, 16 * 1024, 16 * 1024)?
    };
    Ok(HttpConn {
        pod,
        ns,
        icmp: false,
        started: clock::millis(),
        udp,
        raw,
        shut: false,
        up: false,
        h,
        ep,
        req: req.into_bytes(),
        sent: 0,
        resp: Vec::new(),
        deadline: clock::millis() + if udp { UDP_TIMEOUT_MS } else { HTTP_TIMEOUT_MS },
    })
}

/// `udp` 工具等回答最多等多久
const UDP_TIMEOUT_MS: u64 = 3_000;

impl HttpConn {
    /// 不要结果了（任务被取消）：关掉连接。
    pub fn abort(&mut self) {
        if self.icmp {
            if let Some(p) = crate::podnet::get() {
                if self.ns.is_some_and(|k| p.select(k)) {
                    p.ping_close(self.h);
                }
            }
            return;
        }
        if let Some(n) = stack(self.pod, self.ns) {
            if self.udp {
                n.udp_close(self.h);
            } else {
                n.close(self.h);
            }
        }
    }

    /// ping：在命名空间里发一个 ICMP / ICMPv6 回显请求，等对方的回显回答。
    fn step_icmp(&mut self) -> Option<Result<(u16, String), String>> {
        let Some(p) = crate::podnet::get() else {
            return Some(Err("network went away".into()));
        };
        if !self.ns.is_some_and(|k| p.select(k)) {
            return Some(Err("network namespace went away".into()));
        }
        // 发给自己的地址：命名空间自己回答
        if self.shut {
            p.ping_close(self.h);
            return Some(Ok((200, String::from("0"))));
        }
        p.poll();
        let _ = p.select(self.ns.unwrap());
        let ident = u16::from(self.resp[0]) | (u16::from(self.resp[1]) << 8);
        let mut sent = self.sent > 0;
        let got = p.ping_step(self.h, self.ep.addr, ident, &mut sent);
        if sent {
            self.sent = 1;
        }
        if got {
            p.ping_close(self.h);
            let ms = clock::millis().saturating_sub(self.started);
            return Some(Ok((200, format!("{ms}"))));
        }
        if clock::millis() > self.deadline {
            p.ping_close(self.h);
            return Some(Err(format!("ping {}: no reply in 3s", self.ep.addr)));
        }
        None
    }

    /// UDP：发出数据报，等第一个从对方回来的数据报。
    fn step_udp(&mut self, n: &mut dyn TcpStack) -> Option<Result<(u16, String), String>> {
        n.poll();
        let s = n.udp(self.h);
        if self.sent == 0 && s.can_send() {
            match s.send_slice(&self.req, self.ep) {
                Ok(()) => self.sent = self.req.len().max(1),
                Err(e) => {
                    n.udp_close(self.h);
                    return Some(Err(format!("udp send: {e:?}")));
                }
            }
        }
        let s = n.udp(self.h);
        let mut buf = [0u8; 2048];
        while let Ok((k, meta)) = s.recv_slice(&mut buf) {
            if meta.endpoint.addr != self.ep.addr {
                continue;
            }
            let r = String::from_utf8_lossy(&buf[..k]).into_owned();
            n.udp_close(self.h);
            return Some(Ok((200, r)));
        }
        if clock::millis() > self.deadline {
            n.udp_close(self.h);
            return Some(Err(format!("no UDP reply from {}", self.ep)));
        }
        None
    }

    /// 推进一次；完成（成功或失败）时返回结果并关掉连接。
    pub fn step(&mut self) -> Option<Result<(u16, String), String>> {
        if self.icmp {
            return self.step_icmp();
        }
        let Some(n) = stack(self.pod, self.ns) else {
            return Some(Err("network went away".into()));
        };
        if self.udp {
            return self.step_udp(n);
        }
        n.poll();
        let s = n.tcp(self.h);
        let mut err = None;
        let mut done = false;
        if s.may_send() || s.may_recv() {
            self.up = true;
        }
        if self.sent < self.req.len() && s.can_send() {
            match s.send_slice(&self.req[self.sent..]) {
                Ok(k) => self.sent += k,
                Err(e) => err = Some(format!("send: {e:?}")),
            }
        }
        // 原始 TCP：发完了就关掉写方向（对方读到结尾），接着读到对方关闭
        if self.raw && self.up && !self.shut && self.sent == self.req.len() {
            s.close();
            self.shut = true;
        }
        while err.is_none() && s.can_recv() {
            let mut buf = [0u8; 2048];
            match s.recv_slice(&mut buf) {
                Ok(k) => self.resp.extend_from_slice(&buf[..k]),
                Err(_) => break,
            }
            if self.resp.len() > HTTP_MAX + 4096 {
                err = Some(format!("response is larger than {HTTP_MAX} bytes"));
            }
        }
        if err.is_none() {
            // 对端发完并关闭了
            if self.raw {
                if self.up && !s.may_recv() {
                    done = true;
                } else if !self.up && !s.is_open() {
                    err = Some(format!("connection to {} failed", self.ep));
                } else if clock::millis() > self.deadline {
                    err = Some(format!("timed out talking to {}", self.ep));
                }
            } else if !s.may_recv() && self.sent == self.req.len() {
                done = true;
            } else if !s.is_open() {
                if self.resp.is_empty() {
                    err = Some(format!("connection to {} failed", self.ep));
                } else {
                    done = true;
                }
            } else if clock::millis() > self.deadline {
                err = Some(format!("timed out talking to {}", self.ep));
            }
        }
        if !done && err.is_none() {
            return None;
        }
        n.close(self.h);
        if let Some(e) = err {
            return Some(Err(e));
        }
        if self.raw {
            return Some(Ok((200, String::from_utf8_lossy(&self.resp).into_owned())));
        }
        Some(parse_response(&self.resp))
    }
}

fn parse_response(resp: &[u8]) -> Result<(u16, String), String> {
    let split = resp
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or("malformed HTTP response")?;
    let head = String::from_utf8_lossy(&resp[..split]).into_owned();
    let raw = &resp[split + 4..];
    let code: u16 = head
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .ok_or("malformed HTTP status line")?;
    let chunked = head.lines().any(|l| {
        let l = l.to_ascii_lowercase();
        l.starts_with("transfer-encoding:") && l.contains("chunked")
    });
    let body = if chunked { dechunk(raw) } else { raw.to_vec() };
    Ok((code, String::from_utf8_lossy(&body).into_owned()))
}

fn dechunk(mut s: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(i) = s.windows(2).position(|w| w == b"\r\n") {
        let size = core::str::from_utf8(&s[..i]).unwrap_or("").trim();
        let size = size.split(';').next().unwrap_or("");
        let Ok(n) = usize::from_str_radix(size, 16) else {
            break;
        };
        let rest = &s[i + 2..];
        if n == 0 || rest.len() < n {
            break;
        }
        out.extend_from_slice(&rest[..n]);
        s = rest[n..].strip_prefix(b"\r\n").unwrap_or(&rest[n..]);
    }
    out
}
