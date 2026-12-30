//! 上联网卡（net.rs，QEMU user 网络时是 10.0.2.15）上的节点端口（NodePort，见 ak-agent 的 nodeport.rs）。
//!
//! 和 Pod 网络上的服务型 Pod 一样按端口的协议收请求（podnet.rs 的入站部分）：HTTP/1.1 收完一个请求、
//! 原始 TCP 收到对方关写方向或停顿 300 毫秒、按行的连接每收到一行、UDP 每个数据报，交给 agent
//! （`Incoming::ip` 是上联网卡的地址），agent 交给控制面选端点，回答回来以后写回去。
//! 连接号带 [`CONN_BIT`]，和 Pod 网络上的连接号分开（`Platform::respond` 按它找到这里）。
use crate::clock;
use crate::net;
use ak_agent::{Incoming, Proto};
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use smoltcp::iface::SocketHandle;
use smoltcp::socket::{tcp, udp};
use smoltcp::wire::{IpEndpoint, IpListenEndpoint};

/// 这里的连接号都带这一位
pub const CONN_BIT: u32 = 0x4000_0000;
const BUF: usize = 16 * 1024;
const MAX_REQ: usize = 64 * 1024;
const REQ_TIMEOUT_MS: u64 = 5_000;
const RAW_IDLE_MS: u64 = 300;
const LINE_IDLE_MS: u64 = 300_000;

struct Listener {
    port: u16,
    proto: Proto,
    h: SocketHandle,
}

struct Conn {
    id: u32,
    port: u16,
    proto: Proto,
    peer: String,
    h: SocketHandle,
    buf: Vec<u8>,
    since: u64,
    last: u64,
    /// 交给 agent 了，还没回答
    handed: bool,
    /// 回答写完了，等 smoltcp 发完再关
    closing: bool,
}

#[derive(Default)]
struct Ports {
    listeners: Vec<Listener>,
    conns: Vec<Conn>,
    /// UDP 的数据报等回答：(连接号, socket, 发送方)
    udp_peers: Vec<(u32, SocketHandle, IpEndpoint)>,
    next: u32,
    zombies: Vec<SocketHandle>,
}

static mut PORTS: Option<Ports> = None;

fn ports() -> &'static mut Ports {
    // SAFETY: 和 net.rs 的全局网络栈一样，只在拿着 agent 的大锁时用
    unsafe { (*core::ptr::addr_of_mut!(PORTS)).get_or_insert_with(Ports::default) }
}

fn new_listener(n: &mut net::Net, port: u16, proto: Proto) -> Result<SocketHandle, String> {
    let ep = IpListenEndpoint { addr: None, port };
    if proto == Proto::Udp {
        let mut s = net::udp_socket();
        s.bind(ep)
            .map_err(|e| format!("listen udp :{port}: {e:?}"))?;
        return Ok(n.sockets().add(s));
    }
    let mut s = tcp::Socket::new(
        tcp::SocketBuffer::new(vec![0; BUF]),
        tcp::SocketBuffer::new(vec![0; BUF]),
    );
    s.listen(ep).map_err(|e| format!("listen :{port}: {e:?}"))?;
    Ok(n.sockets().add(s))
}

/// 在上联网卡上开一个节点端口：返回上联网卡的地址
pub fn listen(port: u16, proto: Proto) -> Result<String, String> {
    let n = net::get().ok_or("this node has no uplink")?;
    let ip = n.ip.ok_or("the uplink has no address yet")?;
    unlisten(port, proto == Proto::Udp);
    let h = new_listener(n, port, proto)?;
    ports().listeners.push(Listener { port, proto, h });
    Ok(format!("{ip}"))
}

pub fn unlisten(port: u16, udp: bool) {
    let Some(n) = net::get() else { return };
    let p = ports();
    let mut k = 0;
    while k < p.listeners.len() {
        let l = &p.listeners[k];
        if l.port == port && (l.proto == Proto::Udp) == udp {
            let l = p.listeners.remove(k);
            if l.proto == Proto::Udp {
                p.udp_peers.retain(|x| x.1 != l.h);
            } else {
                n.sockets().get_mut::<tcp::Socket>(l.h).abort();
            }
            n.sockets().remove(l.h);
            continue;
        }
        k += 1;
    }
}

fn ip_text(e: &IpEndpoint) -> String {
    e.addr.to_string()
}

/// 监听的 socket 有人连上了就变成连接、再开一个监听；收数据、清理关掉的连接
fn pump(n: &mut net::Net, p: &mut Ports) {
    let mut k = 0;
    while k < p.listeners.len() {
        let Listener { port, proto, h } = p.listeners[k];
        if proto == Proto::Udp {
            k += 1;
            continue;
        }
        let s = n.sockets().get_mut::<tcp::Socket>(h);
        if s.is_active() {
            let peer = s.remote_endpoint().map(|e| ip_text(&e)).unwrap_or_default();
            p.next = p.next.wrapping_add(1) & !CONN_BIT;
            let now = clock::millis();
            p.conns.push(Conn {
                id: CONN_BIT | p.next,
                port,
                proto,
                peer,
                h,
                buf: Vec::new(),
                since: now,
                last: now,
                handed: false,
                closing: false,
            });
            match new_listener(n, port, proto) {
                Ok(nh) => p.listeners[k].h = nh,
                Err(e) => {
                    crate::println!("[net]  nodePort {e}");
                    p.listeners.remove(k);
                    continue;
                }
            }
        }
        k += 1;
    }
    let now = clock::millis();
    let mut dead = Vec::new();
    for c in p.conns.iter_mut() {
        let s = n.sockets().get_mut::<tcp::Socket>(c.h);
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
        let up = !matches!(s.state(), tcp::State::Listen | tcp::State::SynReceived);
        let done = if c.closing {
            s.send_queue() == 0 || now > c.since + REQ_TIMEOUT_MS * 2
        } else if c.proto == Proto::Line {
            if up && !s.may_recv() && c.buf.is_empty() && !c.handed {
                c.closing = true;
                c.since = now;
                false
            } else {
                !s.is_open() || (!c.handed && now > c.last + LINE_IDLE_MS)
            }
        } else {
            // 交给 agent 以后等控制面回答（最多两分多钟），之前按请求的超时算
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
    p.conns.retain(|c| !dead.contains(&c.h));
    p.zombies.extend(dead);
    let z = core::mem::take(&mut p.zombies);
    for h in z {
        let st = n.sockets().get_mut::<tcp::Socket>(h).state();
        if matches!(st, tcp::State::Closed | tcp::State::TimeWait) {
            n.sockets().remove(h);
        } else {
            p.zombies.push(h);
        }
    }
}

/// 取一个收完了的请求
pub fn accept() -> Option<Incoming> {
    let n = net::get()?;
    let p = ports();
    if p.listeners.is_empty() && p.conns.is_empty() {
        return None;
    }
    n.poll();
    pump(n, p);
    let ip = n.ip.map(|a| format!("{a}")).unwrap_or_default();
    for k in 0..p.listeners.len() {
        let Listener { port, proto, h } = p.listeners[k];
        if proto != Proto::Udp {
            continue;
        }
        let mut buf = [0u8; 2048];
        let s = n.sockets().get_mut::<udp::Socket>(h);
        if let Ok((len, meta)) = s.recv_slice(&mut buf) {
            p.next = p.next.wrapping_add(1) & !CONN_BIT;
            let id = CONN_BIT | p.next;
            p.udp_peers.push((id, h, meta.endpoint));
            if p.udp_peers.len() > 64 {
                p.udp_peers.remove(0);
            }
            return Some(Incoming {
                conn: id,
                ip,
                port,
                method: "UDP".into(),
                path: String::new(),
                body: String::from_utf8_lossy(&buf[..len]).into_owned(),
                source: String::new(),
                peer: ip_text(&meta.endpoint),
            });
        }
    }
    let now = clock::millis();
    for c in p.conns.iter_mut().filter(|c| !c.handed && !c.closing) {
        let s = n.sockets().get_mut::<tcp::Socket>(c.h);
        let up = !matches!(s.state(), tcp::State::Listen | tcp::State::SynReceived);
        let base = Incoming {
            conn: c.id,
            ip: ip.clone(),
            port: c.port,
            method: String::new(),
            path: String::new(),
            body: String::new(),
            source: String::new(),
            peer: c.peer.clone(),
        };
        match c.proto {
            Proto::Line => {
                let eof = up && !s.may_recv();
                let line = match c.buf.iter().position(|b| *b == b'\n') {
                    Some(k) => c.buf.drain(..=k).collect::<Vec<u8>>(),
                    None if eof && !c.buf.is_empty() => core::mem::take(&mut c.buf),
                    None => continue,
                };
                c.handed = true;
                return Some(Incoming {
                    method: "LINE".into(),
                    body: String::from_utf8_lossy(&line)
                        .trim_end_matches('\n')
                        .trim_end_matches('\r')
                        .to_string(),
                    ..base
                });
            }
            Proto::Tcp => {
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
                    method: "TCP".into(),
                    body: String::from_utf8_lossy(&c.buf).into_owned(),
                    ..base
                });
            }
            _ => {
                let Some((method, path, source, body)) = crate::podnet::parse_request(&c.buf)
                else {
                    continue;
                };
                c.handed = true;
                return Some(Incoming {
                    method,
                    path,
                    source,
                    body,
                    ..base
                });
            }
        }
    }
    None
}

/// 回答一个请求（连接号带 [`CONN_BIT`]）
pub fn respond(conn: u32, code: u16, body: &str) {
    let Some(n) = net::get() else { return };
    let p = ports();
    if let Some(k) = p.udp_peers.iter().position(|x| x.0 == conn) {
        let (_, h, to) = p.udp_peers.remove(k);
        let data = &body.as_bytes()[..body.len().min(1400)];
        let _ = n.sockets().get_mut::<udp::Socket>(h).send_slice(data, to);
        n.poll();
        return;
    }
    let Some(c) = p.conns.iter_mut().find(|c| c.id == conn) else {
        return;
    };
    let reason = match code {
        200 => "OK",
        403 => "Forbidden",
        404 => "Not Found",
        503 => "Service Unavailable",
        _ => "Error",
    };
    let resp = if c.proto != Proto::Http {
        String::from(body)
    } else {
        format!(
            "HTTP/1.1 {code} {reason}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    };
    if c.proto == Proto::Line {
        c.handed = false;
        c.last = clock::millis();
    } else {
        c.closing = true;
        c.since = clock::millis();
    }
    let h = c.h;
    let deadline = clock::millis() + REQ_TIMEOUT_MS;
    let mut sent = 0;
    while sent < resp.len() {
        let s = n.sockets().get_mut::<tcp::Socket>(h);
        if !s.is_open() {
            break;
        }
        if s.can_send() {
            match s.send_slice(&resp.as_bytes()[sent..]) {
                Ok(k) => sent += k,
                Err(_) => break,
            }
        }
        if sent < resp.len() {
            n.poll();
            if clock::millis() > deadline {
                break;
            }
        }
    }
    n.poll();
}
