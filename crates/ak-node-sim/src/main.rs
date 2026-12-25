//! ak-node-sim：和内核用的是同一份 `ak-agent`，只是链路换成 TCP、时钟换成宿主时钟。
use ak_agent::{Agent, Link, NodeInfo, Platform};
use std::io::{ErrorKind, Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

struct TcpLink {
    s: TcpStream,
    buf: [u8; 4096],
    pending: std::collections::VecDeque<u8>,
    closed: bool,
}

impl Link for TcpLink {
    fn read_byte(&mut self) -> Option<u8> {
        if self.pending.is_empty() && !self.closed {
            match self.s.read(&mut self.buf) {
                Ok(0) => self.closed = true,
                Ok(n) => self.pending.extend(&self.buf[..n]),
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                Err(_) => self.closed = true,
            }
        }
        self.pending.pop_front()
    }
    fn write_str(&mut self, s: &str) {
        let _ = self.s.set_nonblocking(false);
        if self.s.write_all(s.as_bytes()).is_err() {
            self.closed = true;
        }
        let _ = self.s.set_nonblocking(true);
    }
}

struct Host(
    Instant,
    Option<String>,
    std::net::SocketAddr,
    Option<std::net::SocketAddr>,
);

impl Platform for Host {
    fn uptime_secs(&mut self) -> u64 {
        self.0.elapsed().as_secs()
    }
    fn free_mem_mb(&mut self) -> u64 {
        256
    }
    fn console(&mut self, s: &str) {
        eprint!("{s}");
    }
    fn idle(&mut self) {
        std::thread::sleep(Duration::from_millis(5));
    }
    fn ip(&mut self) -> Option<String> {
        self.1.clone()
    }
    fn http(
        &mut self,
        method: &str,
        url: &str,
        body: &str,
        ip: Option<[u8; 4]>,
    ) -> Result<(u16, String), String> {
        http(method, url, body, ip)
    }
    /// 和内核一样用 UDP 查集群 DNS（控制面在 WELCOME 里给端口）；没有集群 DNS 时用宿主的解析器。
    fn resolve(&mut self, name: &str) -> Result<[u8; 4], String> {
        let Some(dns) = self.3 else {
            use std::net::ToSocketAddrs;
            return (name, 0)
                .to_socket_addrs()
                .map_err(|e| format!("{name}: {e}"))?
                .find_map(|a| match a.ip() {
                    std::net::IpAddr::V4(v) => Some(v.octets()),
                    _ => None,
                })
                .ok_or_else(|| format!("{name}: no such host"));
        };
        let sock = std::net::UdpSocket::bind("0.0.0.0:0").map_err(|e| e.to_string())?;
        sock.set_read_timeout(Some(Duration::from_secs(2))).ok();
        let id = (self.0.elapsed().as_nanos() & 0xffff) as u16;
        let q = ak_proto::dns::query(id, name)?;
        for _ in 0..2 {
            sock.send_to(&q, dns).map_err(|e| e.to_string())?;
            let mut buf = [0u8; 1500];
            while let Ok((n, _)) = sock.recv_from(&mut buf) {
                match ak_proto::dns::parse_response(&buf[..n], id) {
                    Ok(a) => return Ok(a[0]),
                    Err("bad DNS response") => continue,
                    Err(e) => return Err(format!("{name}: {e}")),
                }
            }
        }
        Err(format!("DNS server {dns} did not answer"))
    }
    fn set_dns(&mut self, port: u16) {
        self.3 = Some(std::net::SocketAddr::new(self.2.ip(), port));
    }
}

/// 和内核里一样的极简 HTTP/1.1 客户端：`http://主机[:端口]/路径`，主机是域名时用 agent 解析出的 `ip`。
fn http(method: &str, url: &str, body: &str, ip: Option<[u8; 4]>) -> Result<(u16, String), String> {
    use std::io::{Read, Write};
    let rest = url
        .strip_prefix("http://")
        .ok_or("only http:// URLs are supported")?;
    let (hostport, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) => (
            h,
            p.parse::<u16>().map_err(|_| format!("bad port in {url}"))?,
        ),
        None => (hostport, 80),
    };
    let v4: std::net::Ipv4Addr = match ip {
        Some(a) => a.into(),
        None => host.parse().map_err(|_| format!("cannot resolve {host}"))?,
    };
    let sa = std::net::SocketAddr::new(v4.into(), port);
    let mut s = TcpStream::connect_timeout(&sa, Duration::from_secs(5))
        .map_err(|e| format!("connection to {sa} failed: {e}"))?;
    s.set_read_timeout(Some(Duration::from_secs(15))).ok();
    let ctype = if body.is_empty() {
        ""
    } else {
        "Content-Type: application/json\r\n"
    };
    write!(
        s,
        "{method} {path} HTTP/1.1\r\nHost: {hostport}\r\nUser-Agent: ak-node-sim\r\nConnection: close\r\nContent-Length: {}\r\n{ctype}\r\n{body}",
        body.len()
    )
    .map_err(|e| e.to_string())?;
    let mut resp = Vec::new();
    s.take(200 * 1024)
        .read_to_end(&mut resp)
        .map_err(|e| e.to_string())?;
    let split = resp
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or("malformed HTTP response")?;
    let head = String::from_utf8_lossy(&resp[..split]).into_owned();
    let code = head
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .ok_or("malformed HTTP status line")?;
    Ok((
        code,
        String::from_utf8_lossy(&resp[split + 4..]).into_owned(),
    ))
}

fn main() {
    let mut name = String::from("sim-0");
    let mut server = String::from("127.0.0.1:7000");
    let mut vmx = String::from("unsupported");
    let mut virt: Option<String> = None;
    let mut token: Option<String> = std::env::var("AK_NODE_TOKEN").ok();
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--name" => name = args.next().expect("--name NAME"),
            "--server" => server = args.next().expect("--server ADDR"),
            "--vmx" => vmx = args.next().expect("--vmx on|off|unsupported"),
            "--virt" => virt = Some(args.next().expect("--virt vmx|svm|none")),
            "--token" => token = Some(args.next().expect("--token TOKEN")),
            _ => {
                eprintln!(
                    "ak-node-sim [--name sim-0] [--server 127.0.0.1:7000] [--vmx on|unsupported] [--virt vmx|svm|none]"
                );
                std::process::exit(2);
            }
        }
    }
    // 多个控制面地址（高可用）：连不上或被拒绝（不是主副本）就换下一个
    let servers: Vec<String> = server.split(',').map(|s| s.trim().to_string()).collect();
    let mut idx = 0usize;
    loop {
        let server = servers[idx % servers.len()].clone();
        idx += 1;
        match TcpStream::connect(&server) {
            Ok(s) => {
                s.set_nonblocking(true).unwrap();
                eprintln!("[sim] {name} connected to {server}");
                let mut link = TcpLink {
                    s,
                    buf: [0; 4096],
                    pending: Default::default(),
                    closed: false,
                };
                let ip = link.s.local_addr().ok().map(|a| a.ip().to_string());
                let peer = link.s.peer_addr().expect("connected socket");
                let mut plat = Host(Instant::now(), ip, peer, None);
                let info = NodeInfo {
                    name: name.clone(),
                    cpus: 1,
                    mem_mb: 256,
                    vmx: vmx.clone(),
                    nested: false,
                    virt: virt.clone().unwrap_or_else(|| {
                        if vmx == "on" {
                            "vmx".into()
                        } else {
                            "none".into()
                        }
                    }),
                    l2: "skip".into(),
                    arch: "x86_64",
                    token: token.clone(),
                    ip: plat.1.clone(),
                };
                let mut agent = Agent::new(info);
                while !link.closed {
                    agent.poll(&mut link, &mut plat);
                }
                eprintln!("[sim] connection to {server} lost, reconnecting");
                if servers.len() == 1 {
                    std::thread::sleep(Duration::from_millis(500));
                } else {
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
            Err(_) => std::thread::sleep(Duration::from_millis(if servers.len() > 1 {
                200
            } else {
                1000
            })),
        }
    }
}
