//! Pod 网络：第二块 virtio-net 网卡（MAC 前缀 52:54:00:a4），经 QEMU 的 `-netdev dgram`
//! 接到 `akd --pod-net` 提供的二层交换机。所有内核节点在 10.244.0.0/16 里，地址由控制面分配
//! （WELCOME 的 `podip=`）。
//!
//! - 出站：`http` 发往 10.244.x.y 的请求走这张网卡，直接连对端节点；
//! - 入站：服务型 Pod 在这里监听端口，收完一个 HTTP 请求交给 agent 跑程序，再把输出写回去。
//!
//! 和上联网卡一样单核轮询。
use crate::clock;
use crate::net::{now, Dev, TcpStack};
use crate::println;
use crate::virtio_net::{is_pod_mac, VirtioNet};
use ak_agent::Incoming;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet};
use smoltcp::socket::tcp;
use smoltcp::wire::{EthernetAddress, HardwareAddress, IpCidr, IpEndpoint, Ipv4Address};

const BUF: usize = 16 * 1024;
const MAX_REQ: usize = 64 * 1024;
/// 一个入站请求从连上到收完最多等多久
const REQ_TIMEOUT_MS: u64 = 5_000;
/// 隔一会儿发一次免费 ARP，让交换机（和重启过的交换机）记住这个节点
const ANNOUNCE_MS: u64 = 10_000;

struct Conn {
    id: u32,
    port: u16,
    h: SocketHandle,
    buf: Vec<u8>,
    since: u64,
    /// 已经交给 agent，等 respond
    handed: bool,
    /// 响应已写入，等发完再关
    closing: bool,
}

pub struct PodNet {
    dev: Dev,
    iface: Interface,
    sockets: SocketSet<'static>,
    pub ip: Option<Ipv4Address>,
    next_port: u16,
    listeners: Vec<(u16, SocketHandle)>,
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
    let mut dev = Dev(nic);
    let mut cfg = Config::new(HardwareAddress::Ethernet(EthernetAddress(mac)));
    cfg.random_seed = clock::rdtsc() ^ 0x9e37;
    let iface = Interface::new(cfg, &mut dev, now());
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
        self.ip = Some(a);
        self.announced = 0;
        println!("[pod]  pod ip {a}/16");
        self.poll();
    }

    /// 免费 ARP（广播，发送方和目标都是自己）：交换机靠它学到这个节点的端口。
    fn announce(&mut self) {
        let (Some(ip), true) = (self.ip, self.dev.0.can_send()) else {
            return;
        };
        let mac = self.dev.0.mac;
        let ip = ip.octets();
        self.dev.0.send(42, |f| {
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

    fn new_listener(&mut self, port: u16) -> Result<SocketHandle, String> {
        let mut s = tcp::Socket::new(
            tcp::SocketBuffer::new(vec![0; BUF]),
            tcp::SocketBuffer::new(vec![0; BUF]),
        );
        s.listen(port)
            .map_err(|e| format!("listen {port}: {e:?}"))?;
        Ok(self.sockets.add(s))
    }

    pub fn listen(&mut self, port: u16) -> Result<(), String> {
        if self.ip.is_none() {
            return Err("pod network has no address yet".into());
        }
        if self.listeners.iter().any(|(p, _)| *p == port) {
            return Ok(());
        }
        let h = self.new_listener(port)?;
        self.listeners.push((port, h));
        Ok(())
    }

    pub fn unlisten(&mut self, port: u16) {
        if let Some(i) = self.listeners.iter().position(|(p, _)| *p == port) {
            let (_, h) = self.listeners.remove(i);
            self.sockets.get_mut::<tcp::Socket>(h).abort();
            self.sockets.remove(h);
        }
    }

    /// 监听中的 socket 有人连上了：它变成一条连接，再开一个新的监听。
    fn pump(&mut self) {
        let mut i = 0;
        while i < self.listeners.len() {
            let (port, h) = self.listeners[i];
            let s = self.sockets.get_mut::<tcp::Socket>(h);
            if s.is_active() {
                let id = self.next_conn;
                self.next_conn += 1;
                self.conns.push(Conn {
                    id,
                    port,
                    h,
                    buf: Vec::new(),
                    since: clock::millis(),
                    handed: false,
                    closing: false,
                });
                match self.new_listener(port) {
                    Ok(nh) => self.listeners[i].1 = nh,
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
                    Ok(k) => c.buf.extend_from_slice(&b[..k]),
                }
            }
            let done = if c.closing {
                s.send_queue() == 0 || now > c.since + REQ_TIMEOUT_MS * 2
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
        for c in self.conns.iter_mut().filter(|c| !c.handed && !c.closing) {
            let Some(r) = parse_request(&c.buf) else {
                continue;
            };
            c.handed = true;
            let (method, path, source, body) = r;
            return Some(Incoming {
                conn: c.id,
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
        let Some(c) = self.conns.iter_mut().find(|c| c.id == conn) else {
            return;
        };
        let reason = match code {
            200 => "OK",
            403 => "Forbidden",
            404 => "Not Found",
            _ => "Error",
        };
        let resp = format!(
            "HTTP/1.1 {code} {reason}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let mut sent = 0;
        let deadline = clock::millis() + REQ_TIMEOUT_MS;
        c.closing = true;
        c.since = clock::millis();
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
