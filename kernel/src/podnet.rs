//! Pod 网络：第二块 virtio-net 网卡（MAC 前缀 52:54:00:a4），经 QEMU 的 `-netdev dgram`
//! 接到 `akd --pod-net` 提供的二层交换机。所有内核节点在 10.244.0.0/16 里，节点地址由控制面分配
//! （WELCOME 的 `podip=`，10.244.<节点编号>.1），节点上每个服务型 Pod 再有自己的地址
//! （RUN 的 `podip=`，同一个 /24 里）。
//!
//! 一个网卡上有很多 Pod 地址：smoltcp 的 AnyIP 打开，加一条“本节点的 /24 经节点地址”的路由，
//! 发给这个 /24 里任何地址的包都收；监听按 (Pod IP, 端口) 绑定。ARP 请求只回本节点真有的地址
//! （AnyIP 会回所有地址，这里先过滤），每个地址定时发免费 ARP。
//!
//! - 出站：`http` 发往 10.244.x.y 的请求走这张网卡，直接连对端节点；
//! - 入站：服务型 Pod 在这里监听端口，收完一个 HTTP 请求交给 agent 跑程序，再把输出写回去；
//!   `appProtocol: tcp` 的端口收原始字节，读到对方关掉写方向（或停顿 300 毫秒）就交给 agent，输出原样写回后关闭。
//!
//! 和上联网卡一样单核轮询。
use crate::clock;
use crate::net::{now, Rx, TcpStack, Tx};
use crate::println;
use crate::virtio_net::{is_pod_mac, VirtioNet};
use ak_agent::{Incoming, Proto};
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{Device, DeviceCapabilities, Medium};
use smoltcp::socket::{tcp, udp};
use smoltcp::time::Instant;
use smoltcp::wire::{EthernetAddress, HardwareAddress, IpCidr, IpEndpoint, Ipv4Address};

const BUF: usize = 16 * 1024;
const MAX_REQ: usize = 64 * 1024;
/// 一个入站请求从连上到收完最多等多久
const REQ_TIMEOUT_MS: u64 = 5_000;
/// 隔一会儿发一次免费 ARP，让交换机（和重启过的交换机）记住这个节点
const ANNOUNCE_MS: u64 = 10_000;
/// 原始 TCP：收到一些字节后停顿这么久，就当请求收完了（对方没关写方向时）
const RAW_IDLE_MS: u64 = 300;
/// 按行的连接空闲这么久没有新的一行就关掉
const LINE_IDLE_MS: u64 = 300_000;

/// Pod 网卡：在交给 smoltcp 之前过滤 ARP 请求，只回本节点有的地址。
pub(crate) struct PodDev {
    nic: VirtioNet,
    mine: Vec<[u8; 4]>,
}

impl Device for PodDev {
    type RxToken<'a> = Rx;
    type TxToken<'a> = Tx<'a>;
    fn receive(&mut self, _t: Instant) -> Option<(Rx, Tx<'_>)> {
        loop {
            let frame = self.nic.recv(|f| f.to_vec())?;
            // ARP 请求（以太类型 0x0806，操作 1）：目标地址不是本节点的就丢掉
            let arp_req =
                frame.len() >= 42 && frame[12..14] == [0x08, 0x06] && frame[20..22] == [0, 1];
            if arp_req && !self.mine.iter().any(|a| frame[38..42] == a[..]) {
                continue;
            }
            return Some((Rx(frame), Tx(&mut self.nic)));
        }
    }
    fn transmit(&mut self, _t: Instant) -> Option<Tx<'_>> {
        self.nic.can_send().then(|| Tx(&mut self.nic))
    }
    fn capabilities(&self) -> DeviceCapabilities {
        let mut c = DeviceCapabilities::default();
        c.medium = Medium::Ethernet;
        c.max_transmission_unit = 1514;
        c
    }
}

struct Conn {
    id: u32,
    /// 连接打到的本地地址（哪个 Pod）
    ip: Ipv4Address,
    port: u16,
    /// 按什么收请求
    proto: Proto,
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
    dev: PodDev,
    iface: Interface,
    sockets: SocketSet<'static>,
    pub ip: Option<Ipv4Address>,
    next_port: u16,
    /// (Pod IP, 端口, 协议, 监听 socket)
    listeners: Vec<(Ipv4Address, u16, Proto, SocketHandle)>,
    /// UDP 的服务型 Pod：(Pod IP, 端口, socket)
    udp_listeners: Vec<(Ipv4Address, u16, SocketHandle)>,
    /// 交给 agent、等回答的数据报：(连接号, socket, 发送方)
    udp_peers: Vec<(u32, SocketHandle, IpEndpoint)>,
    conns: Vec<Conn>,
    next_conn: u32,
    announced: u64,
    /// 已经关掉、等 smoltcp 发完 FIN 的连接
    zombies: Vec<SocketHandle>,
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
    let mut dev = PodDev {
        nic,
        mine: Vec::new(),
    };
    let mut cfg = Config::new(HardwareAddress::Ethernet(EthernetAddress(mac)));
    cfg.random_seed = clock::rdtsc() ^ 0x9e37;
    let mut iface = Interface::new(cfg, &mut dev, now());
    iface.set_any_ip(true);
    println!(
        "[pod]  pod network card {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
        mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
    );
    let p = PodNet {
        dev,
        iface,
        sockets: SocketSet::new(vec![]),
        ip: None,
        next_port: 40000 + (clock::rdtsc() % 4096) as u16,
        listeners: Vec::new(),
        udp_listeners: Vec::new(),
        udp_peers: Vec::new(),
        conns: Vec::new(),
        next_conn: 1,
        announced: 0,
        zombies: Vec::new(),
    };
    unsafe { *core::ptr::addr_of_mut!(POD) = Some(p) };
    true
}

fn parse_ip(s: &str) -> Option<Ipv4Address> {
    let mut o = [0u8; 4];
    let mut it = s.split('.');
    for b in o.iter_mut() {
        *b = it.next()?.parse().ok()?;
    }
    it.next()
        .is_none()
        .then(|| Ipv4Address::new(o[0], o[1], o[2], o[3]))
}

impl PodNet {
    /// 10.244.0.0/16 走这张网卡（有地址的时候）
    /// Pod 网卡收包有中断（MSI-X）。
    pub fn irq(&self) -> bool {
        self.dev.nic.irq
    }

    pub fn covers(&self, a: Ipv4Address) -> bool {
        let o = a.octets();
        self.ip.is_some() && o[0] == 10 && o[1] == 244
    }

    pub fn set_ip(&mut self, ip: &str) {
        let Some(a) = parse_ip(ip) else {
            println!("[pod]  bad pod ip {ip}");
            return;
        };
        self.iface.update_ip_addrs(|v| {
            v.clear();
            let _ = v.push(IpCidr::new(a.into(), 16));
        });
        // 本节点的 /24（Pod 地址都在里面）经节点地址：AnyIP 靠这条路由收发给 Pod 地址的包
        let o = a.octets();
        self.iface.routes_mut().remove_default_ipv4_route();
        let _ = self.iface.routes_mut().update(|r| {
            r.clear();
            let _ = r.push(smoltcp::iface::Route {
                cidr: IpCidr::new(Ipv4Address::new(o[0], o[1], o[2], 0).into(), 24),
                via_router: a.into(),
                preferred_until: None,
                expires_at: None,
            });
        });
        self.ip = Some(a);
        self.dev.mine.retain(|x| *x != o);
        self.dev.mine.insert(0, o);
        self.announced = 0;
        println!(
            "[pod]  pod ip {a}/16, pods in {}.{}.{}.0/24",
            o[0], o[1], o[2]
        );
        self.poll();
    }

    /// 免费 ARP（广播，发送方和目标都是自己）：交换机和别的节点靠它学到每个地址在哪。
    fn announce(&mut self) {
        let all = self.dev.mine.clone();
        for ip in all {
            self.announce_one(ip);
        }
    }

    fn announce_one(&mut self, ip: [u8; 4]) {
        if !self.dev.nic.can_send() {
            return;
        }
        let mac = self.dev.nic.mac;
        self.dev.nic.send(42, |f| {
            f[0..6].copy_from_slice(&[0xff; 6]);
            f[6..12].copy_from_slice(&mac);
            f[12..14].copy_from_slice(&[0x08, 0x06]);
            f[14..22].copy_from_slice(&[0, 1, 8, 0, 6, 4, 0, 1]);
            f[22..28].copy_from_slice(&mac);
            f[28..32].copy_from_slice(&ip);
            f[32..38].copy_from_slice(&[0; 6]);
            f[38..42].copy_from_slice(&ip);
        });
    }

    pub fn poll(&mut self) {
        let t = clock::millis();
        if self.ip.is_some() && (self.announced == 0 || t >= self.announced + ANNOUNCE_MS) {
            self.announce();
            self.announced = t.max(1);
        }
        self.iface.poll(now(), &mut self.dev, &mut self.sockets);
        self.pump();
    }

    fn port(&mut self) -> u16 {
        self.next_port = if self.next_port >= 48000 {
            40000
        } else {
            self.next_port + 1
        };
        self.next_port
    }

    fn new_listener(&mut self, ip: Ipv4Address, port: u16) -> Result<SocketHandle, String> {
        let mut s = tcp::Socket::new(
            tcp::SocketBuffer::new(vec![0; BUF]),
            tcp::SocketBuffer::new(vec![0; BUF]),
        );
        s.listen(smoltcp::wire::IpListenEndpoint {
            addr: Some(ip.into()),
            port,
        })
        .map_err(|e| format!("listen {ip}:{port}: {e:?}"))?;
        Ok(self.sockets.add(s))
    }

    /// 本节点 /24 里的地址（空表示节点地址）。
    fn pod_addr(&self, ip: &str) -> Result<Ipv4Address, String> {
        let node = self.ip.ok_or("pod network has no address yet")?;
        if ip.is_empty() {
            return Ok(node);
        }
        let a = parse_ip(ip).ok_or_else(|| format!("bad pod ip {ip}"))?;
        if a.octets()[..3] != node.octets()[..3] {
            return Err(format!("pod ip {a} is not in this node's range"));
        }
        Ok(a)
    }

    pub fn listen(&mut self, ip: &str, port: u16, proto: Proto) -> Result<(), String> {
        let a = self.pod_addr(ip)?;
        if proto == Proto::Udp {
            if !self
                .udp_listeners
                .iter()
                .any(|(x, p, _)| *x == a && *p == port)
            {
                let mut s = crate::net::udp_socket();
                s.bind(smoltcp::wire::IpListenEndpoint {
                    addr: Some(a.into()),
                    port,
                })
                .map_err(|e| format!("listen udp {a}:{port}: {e:?}"))?;
                let h = self.sockets.add(s);
                self.udp_listeners.push((a, port, h));
            }
            let o = a.octets();
            if !self.dev.mine.contains(&o) {
                self.dev.mine.push(o);
                self.announce_one(o);
            }
            return Ok(());
        }
        if let Some(l) = self
            .listeners
            .iter_mut()
            .find(|(x, p, _, _)| *x == a && *p == port)
        {
            l.2 = proto;
            return Ok(());
        }
        let h = self.new_listener(a, port)?;
        self.listeners.push((a, port, proto, h));
        let o = a.octets();
        if !self.dev.mine.contains(&o) {
            self.dev.mine.push(o);
            self.announce_one(o);
        }
        Ok(())
    }

    pub fn unlisten(&mut self, ip: &str, port: u16) {
        let Ok(a) = self.pod_addr(ip) else { return };
        if let Some(i) = self
            .listeners
            .iter()
            .position(|(x, p, _, _)| *x == a && *p == port)
        {
            let (_, _, _, h) = self.listeners.remove(i);
            self.sockets.get_mut::<tcp::Socket>(h).abort();
            self.sockets.remove(h);
        }
        if let Some(i) = self
            .udp_listeners
            .iter()
            .position(|(x, p, _)| *x == a && *p == port)
        {
            let (_, _, h) = self.udp_listeners.remove(i);
            self.udp_peers.retain(|(_, x, _)| *x != h);
            self.sockets.remove(h);
        }
        // 这个地址上没有别的监听了：不再认它
        if Some(a) != self.ip
            && !self.listeners.iter().any(|(x, _, _, _)| *x == a)
            && !self.udp_listeners.iter().any(|(x, _, _)| *x == a)
        {
            let o = a.octets();
            self.dev.mine.retain(|x| *x != o);
        }
    }

    /// 监听中的 socket 有人连上了：它变成一条连接，再开一个新的监听。
    fn pump(&mut self) {
        let mut i = 0;
        while i < self.listeners.len() {
            let (ip, port, proto, h) = self.listeners[i];
            let s = self.sockets.get_mut::<tcp::Socket>(h);
            if s.is_active() {
                let id = self.next_conn;
                self.next_conn += 1;
                self.conns.push(Conn {
                    id,
                    ip,
                    port,
                    proto,
                    source: String::new(),
                    first: true,
                    h,
                    buf: Vec::new(),
                    since: clock::millis(),
                    last: clock::millis(),
                    handed: false,
                    closing: false,
                });
                match self.new_listener(ip, port) {
                    Ok(nh) => self.listeners[i].3 = nh,
                    Err(e) => {
                        println!("[pod]  {e}");
                        self.listeners.remove(i);
                        continue;
                    }
                }
            }
            i += 1;
        }
        // 收数据、清理关掉的连接
        let now = clock::millis();
        let mut dead = Vec::new();
        for c in self.conns.iter_mut() {
            let s = self.sockets.get_mut::<tcp::Socket>(c.h);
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
                dead.push(c.h);
            }
        }
        // 已经发完、关掉的连接留给 smoltcp 发 FIN，句柄等它彻底关掉再回收
        self.conns.retain(|c| !dead.contains(&c.h));
        for h in dead {
            let st = self.sockets.get_mut::<tcp::Socket>(h).state();
            if st == tcp::State::Closed {
                self.sockets.remove(h);
            } else {
                self.zombies.push(h);
            }
        }
        self.reap();
    }

    fn reap(&mut self) {
        let z = core::mem::take(&mut self.zombies);
        let mut keep = Vec::new();
        for h in z {
            let st = self.sockets.get_mut::<tcp::Socket>(h).state();
            if matches!(st, tcp::State::Closed | tcp::State::TimeWait) {
                self.sockets.remove(h);
            } else {
                keep.push(h);
            }
        }
        self.zombies = keep;
    }

    /// 取一个收完了的请求
    pub fn accept(&mut self) -> Option<Incoming> {
        self.poll();
        // UDP：每个数据报一个请求，回答发回给发送方
        for i in 0..self.udp_listeners.len() {
            let (ip, port, h) = self.udp_listeners[i];
            let s = self.sockets.get_mut::<udp::Socket>(h);
            let mut buf = [0u8; 2048];
            if let Ok((k, meta)) = s.recv_slice(&mut buf) {
                let id = self.next_conn;
                self.next_conn += 1;
                self.udp_peers.push((id, h, meta.endpoint));
                if self.udp_peers.len() > 64 {
                    self.udp_peers.remove(0);
                }
                let o = ip.octets();
                return Some(Incoming {
                    conn: id,
                    ip: format!("{}.{}.{}.{}", o[0], o[1], o[2], o[3]),
                    port,
                    method: "UDP".into(),
                    path: String::new(),
                    body: String::from_utf8_lossy(&buf[..k]).into_owned(),
                    source: String::new(),
                });
            }
        }
        let now = clock::millis();
        for c in self.conns.iter_mut().filter(|c| !c.handed && !c.closing) {
            if c.proto == Proto::Line {
                let s = self.sockets.get_mut::<tcp::Socket>(c.h);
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
                    let o = c.ip.octets();
                    return Some(Incoming {
                        conn: c.id,
                        ip: format!("{}.{}.{}.{}", o[0], o[1], o[2], o[3]),
                        port: c.port,
                        method: "LINE".into(),
                        path: String::new(),
                        body: text,
                        source: c.source.clone(),
                    });
                }
                continue;
            }
            if c.proto == Proto::Tcp {
                // 原始 TCP：对方关掉了写方向、停顿了一会儿、收满了，或者快超时了
                let s = self.sockets.get_mut::<tcp::Socket>(c.h);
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
                let o = c.ip.octets();
                c.buf.truncate(MAX_REQ);
                return Some(Incoming {
                    conn: c.id,
                    ip: format!("{}.{}.{}.{}", o[0], o[1], o[2], o[3]),
                    port: c.port,
                    method: "TCP".into(),
                    path: String::new(),
                    body: String::from_utf8_lossy(&c.buf).into_owned(),
                    source: String::new(),
                });
            }
            let Some(r) = parse_request(&c.buf) else {
                continue;
            };
            c.handed = true;
            let (method, path, source, body) = r;
            let o = c.ip.octets();
            return Some(Incoming {
                conn: c.id,
                ip: format!("{}.{}.{}.{}", o[0], o[1], o[2], o[3]),
                port: c.port,
                method,
                path,
                body,
                source,
            });
        }
        None
    }

    pub fn respond(&mut self, conn: u32, code: u16, body: &str) {
        if let Some(i) = self.udp_peers.iter().position(|(id, _, _)| *id == conn) {
            let (_, h, peer) = self.udp_peers.remove(i);
            let data = &body.as_bytes()[..body.len().min(1400)];
            let _ = self
                .sockets
                .get_mut::<udp::Socket>(h)
                .send_slice(data, peer);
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
        let h = c.h;
        while sent < resp.len() {
            let s2 = self.sockets.get_mut::<tcp::Socket>(h);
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
                self.iface.poll(now(), &mut self.dev, &mut self.sockets);
                if clock::millis() > deadline {
                    break;
                }
            }
        }
        self.poll();
    }
}

impl TcpStack for PodNet {
    fn connect(&mut self, to: IpEndpoint, rx: usize, tx: usize) -> Result<SocketHandle, String> {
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
    fn poll(&mut self) {
        PodNet::poll(self)
    }
    fn tcp(&mut self, h: SocketHandle) -> &mut tcp::Socket<'static> {
        self.sockets.get_mut::<tcp::Socket>(h)
    }
    fn close(&mut self, h: SocketHandle) {
        self.sockets.get_mut::<tcp::Socket>(h).abort();
        PodNet::poll(self);
        self.sockets.remove(h);
    }
    fn udp_open(&mut self) -> Result<SocketHandle, String> {
        let mut s = crate::net::udp_socket();
        let port = self.port();
        s.bind(port).map_err(|e| format!("udp bind: {e:?}"))?;
        Ok(self.sockets.add(s))
    }
    fn udp(&mut self, h: SocketHandle) -> &mut udp::Socket<'static> {
        self.sockets.get_mut::<udp::Socket>(h)
    }
    fn udp_close(&mut self, h: SocketHandle) {
        self.sockets.remove(h);
    }
}

/// 收完整的 HTTP/1.1 请求（头 + Content-Length 那么长的体）才返回。
/// 返回 (方法, 路径, X-AK-Source, 请求体)。
fn parse_request(buf: &[u8]) -> Option<(String, String, String, String)> {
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
