//! ak-node-sim：和内核用的是同一份 `ak-agent`，只是链路换成 TCP、时钟换成宿主时钟。
use ak_agent::Proto;
use ak_agent::{Agent, Link, NodeInfo, Platform};
use std::io::{ErrorKind, Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

/// 到控制面的 TCP 链路。断了就自己重连（有多个地址时轮流试，不是主副本的会拒绝），agent 不用重建：
/// 服务型 Pod、kv 记忆、最近的结果都留着，重新注册时报告给新的控制面。
struct TcpLink {
    servers: Vec<String>,
    idx: usize,
    s: Option<TcpStream>,
    peer: Option<std::net::SocketAddr>,
    local: Option<String>,
    name: String,
    buf: [u8; 4096],
    pending: std::collections::VecDeque<u8>,
    retry_at: Instant,
    /// 连上的控制面地址，和平台共用（集群 DNS 在控制面那台机器上；高可用切换后跟着变）
    peer_cell: std::sync::Arc<std::sync::Mutex<std::net::SocketAddr>>,
}

impl TcpLink {
    fn ensure(&mut self) {
        if self.s.is_some() || Instant::now() < self.retry_at {
            return;
        }
        let server = self.servers[self.idx % self.servers.len()].clone();
        self.idx += 1;
        match TcpStream::connect(&server) {
            Ok(s) => {
                s.set_nonblocking(true).unwrap();
                eprintln!("[sim] {} connected to {server}", self.name);
                self.peer = s.peer_addr().ok();
                if let Some(p) = self.peer {
                    *self.peer_cell.lock().unwrap() = p;
                }
                self.local = s.local_addr().ok().map(|a| a.ip().to_string());
                self.s = Some(s);
            }
            Err(_) => {
                self.retry_at = Instant::now()
                    + Duration::from_millis(if self.servers.len() > 1 { 200 } else { 1000 });
            }
        }
    }
    fn lost(&mut self) {
        if self.s.take().is_some() {
            eprintln!(
                "[sim] {}: connection to the control plane lost, reconnecting",
                self.name
            );
        }
        self.pending.clear();
        self.retry_at =
            Instant::now() + Duration::from_millis(if self.servers.len() > 1 { 100 } else { 500 });
    }
}

impl Link for TcpLink {
    fn read_byte(&mut self) -> Option<u8> {
        self.ensure();
        if self.pending.is_empty() {
            if let Some(s) = self.s.as_mut() {
                match s.read(&mut self.buf) {
                    Ok(0) => self.lost(),
                    Ok(n) => self.pending.extend(&self.buf[..n]),
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                    Err(_) => self.lost(),
                }
            }
        }
        self.pending.pop_front()
    }
    fn write_str(&mut self, line: &str) {
        self.ensure();
        let Some(s) = self.s.as_mut() else { return };
        let _ = s.set_nonblocking(false);
        let ok = s.write_all(line.as_bytes()).is_ok();
        let _ = s.set_nonblocking(true);
        if !ok {
            self.lost();
        }
    }
}

struct Host(
    Instant,
    Option<String>,
    std::sync::Arc<std::sync::Mutex<std::net::SocketAddr>>,
    Option<std::net::SocketAddr>,
    PodNet,
    /// 节点本地磁盘：宿主上的一个目录（`--disk DIR`），磁盘上的路径 `/a/b` 是 `DIR/a/b`
    Option<std::path::PathBuf>,
);

impl Host {
    fn disk_path(&self, path: &str) -> Result<std::path::PathBuf, String> {
        let dir = self.5.as_ref().ok_or("this node has no disk")?;
        if !path.starts_with('/') || path.split('/').any(|c| c == "..") {
            return Err(format!("{path}: bad path"));
        }
        Ok(dir.join(path.trim_start_matches('/')))
    }
}

fn walk(dir: &std::path::Path, base: &std::path::Path, out: &mut Vec<(String, u64)>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            walk(&p, base, out);
        } else if let (Ok(rel), Ok(md)) = (p.strip_prefix(base), e.metadata()) {
            out.push((format!("/{}", rel.to_string_lossy()), md.len()));
        }
    }
}

/// 模拟节点的 Pod 网络：控制面分配一个 127.x 的回环地址，服务型 Pod 在上面监听（同一台机器上的模拟节点之间互通）。
#[derive(Default)]
struct PodNet {
    ip: Option<std::net::Ipv4Addr>,
    /// (Pod IP, 端口, 协议, 监听)：每个服务型 Pod 在自己的 127.10.x.y 上监听
    listeners: Vec<(std::net::Ipv4Addr, u16, Proto, std::net::TcpListener)>,
    /// 连接号 → (连接, 原始 TCP)：交给 agent、等 respond 的一次性连接
    conns: std::collections::BTreeMap<u32, (TcpStream, bool)>,
    /// 按行的连接（一直开着）
    lines: Vec<LineConn>,
    /// UDP 的服务型 Pod：(Pod IP, 端口, socket)
    udp: Vec<(std::net::Ipv4Addr, u16, std::net::UdpSocket)>,
    /// 交给 agent、等回答的数据报：连接号 → (socket, 发送方)
    udp_peers: std::collections::BTreeMap<u32, (std::net::UdpSocket, std::net::SocketAddr)>,
    next: u32,
    /// 不阻塞的 http：每个请求一个线程，结果从通道取
    pending:
        std::collections::BTreeMap<u32, std::sync::mpsc::Receiver<Result<(u16, String), String>>>,
    /// agent 选的 Pod（`netns_use`）：发往 Pod 网络（127.10.0.0/16）的连接先绑这个 Pod 的地址，
    /// 对方看到的源地址就是 Pod IP。模拟节点没有真正的网络命名空间（端口空间、回环和宿主机共用），
    /// 只做到源地址这一点
    current: Option<std::net::Ipv4Addr>,
    /// 节点自己的地址（`--node-ip`）：NodePort 的节点端口开在这里（没有就不开）
    node_ip: Option<std::net::Ipv4Addr>,
}

/// 发往模拟 Pod 网络（127.10.0.0/16）时用的源地址：选了 Pod 而且目标在 Pod 网络上才绑。
fn pod_source(
    src: Option<std::net::Ipv4Addr>,
    dst: &std::net::SocketAddr,
) -> Option<std::net::Ipv4Addr> {
    let pod = |a: &std::net::Ipv4Addr| a.octets()[0] == 127 && a.octets()[1] == 10;
    match dst.ip() {
        std::net::IpAddr::V4(d) if pod(&d) => src.filter(pod),
        _ => None,
    }
}

/// 先绑源地址再连（std 没有 bind-before-connect，Linux 上直接调 libc 的 socket / bind / connect）。
#[cfg(target_os = "linux")]
fn connect_from(src: std::net::Ipv4Addr, sa: &std::net::SocketAddr) -> std::io::Result<TcpStream> {
    use std::os::fd::FromRawFd;
    #[repr(C)]
    struct SockAddrIn {
        family: u16,
        port: [u8; 2],
        addr: [u8; 4],
        zero: [u8; 8],
    }
    extern "C" {
        fn socket(domain: i32, ty: i32, proto: i32) -> i32;
        fn bind(fd: i32, addr: *const SockAddrIn, len: u32) -> i32;
        fn connect(fd: i32, addr: *const SockAddrIn, len: u32) -> i32;
        fn close(fd: i32) -> i32;
    }
    let std::net::SocketAddr::V4(dst) = sa else {
        return TcpStream::connect_timeout(sa, Duration::from_secs(5));
    };
    let mk = |ip: std::net::Ipv4Addr, port: u16| SockAddrIn {
        family: 2,
        port: port.to_be_bytes(),
        addr: ip.octets(),
        zero: [0; 8],
    };
    let len = std::mem::size_of::<SockAddrIn>() as u32;
    // AF_INET, SOCK_STREAM | SOCK_CLOEXEC
    let fd = unsafe { socket(2, 1 | 0o2000000, 0) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let local = mk(src, 0);
    let remote = mk(*dst.ip(), dst.port());
    // SAFETY: fd 是刚建的 socket，地址结构按 Linux 的 sockaddr_in 排列
    unsafe {
        if bind(fd, &local, len) != 0 || connect(fd, &remote, len) != 0 {
            let e = std::io::Error::last_os_error();
            close(fd);
            return Err(e);
        }
        Ok(TcpStream::from_raw_fd(fd))
    }
}

#[cfg(not(target_os = "linux"))]
fn connect_from(_src: std::net::Ipv4Addr, sa: &std::net::SocketAddr) -> std::io::Result<TcpStream> {
    TcpStream::connect_timeout(sa, Duration::from_secs(5))
}

/// 连一个地址；发往 Pod 网络时用 Pod 自己的地址作源地址。
fn dial(sa: &std::net::SocketAddr, src: Option<std::net::Ipv4Addr>) -> std::io::Result<TcpStream> {
    match pod_source(src, sa) {
        Some(ip) => connect_from(ip, sa),
        None => TcpStream::connect_timeout(sa, Duration::from_secs(5)),
    }
}

/// 按行协议的一条连接：不阻塞地读，收齐一行交给 agent，等它回答再交下一行。
struct LineConn {
    id: u32,
    ip: std::net::Ipv4Addr,
    port: u16,
    s: TcpStream,
    buf: Vec<u8>,
    /// 对方关了写方向
    eof: bool,
    /// 有一行交给 agent 了，还没回答
    busy: bool,
    /// 第一行是别的 agent 发的 `AK-SOURCE …` 时记下的来源
    source: String,
    first: bool,
    /// 对端地址
    peer: String,
}

type Request = (String, String, Vec<(String, String)>, String);

/// 读一个 HTTP/1.1 请求：(方法, 路径, 头, 请求体)。
fn read_request(s: &mut TcpStream) -> Option<Request> {
    s.set_nonblocking(false).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let head_end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i;
        }
        let n = s.read(&mut tmp).ok()?;
        if n == 0 || buf.len() > 64 * 1024 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    let mut lines = head.lines();
    let mut first = lines.next()?.split_whitespace();
    let (method, path) = (first.next()?.to_string(), first.next()?.to_string());
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
        .collect();
    let len: usize = headers
        .iter()
        .find(|(k, _)| k == "content-length")
        .and_then(|(_, v)| v.parse().ok())
        .unwrap_or(0usize)
        .min(96 * 1024);
    let mut body = buf[head_end + 4..].to_vec();
    while body.len() < len {
        let n = s.read(&mut tmp).ok()?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&tmp[..n]);
    }
    body.truncate(len);
    Some((
        method,
        path,
        headers,
        String::from_utf8_lossy(&body).into_owned(),
    ))
}

/// 原始 TCP 的请求：读到对方关掉写方向，或者收到一些字节后停顿 300 毫秒（最多等 5 秒、64 KiB）。
fn read_raw(s: &mut TcpStream) -> Option<String> {
    s.set_nonblocking(false).ok()?;
    let start = Instant::now();
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    loop {
        let wait = if buf.is_empty() {
            Duration::from_secs(5)
        } else {
            Duration::from_millis(300)
        };
        s.set_read_timeout(Some(wait)).ok()?;
        match s.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                break
            }
            Err(_) => return None,
        }
        if buf.len() > 64 * 1024 || start.elapsed() > Duration::from_secs(5) {
            break;
        }
    }
    Some(String::from_utf8_lossy(&buf).into_owned())
}

/// `udp://地址:端口`：发一个数据报，等 3 秒内回来的第一个（`udp` 工具）。
fn udp(url: &str, data: &str, src: Option<std::net::Ipv4Addr>) -> Result<(u16, String), String> {
    let hp = url.strip_prefix("udp://").ok_or("bad udp address")?;
    let sa: std::net::SocketAddr = hp.parse().map_err(|_| format!("bad address {hp}"))?;
    if data.len() > 1400 {
        return Err("a UDP datagram can carry at most 1400 bytes here".into());
    }
    let local: std::net::SocketAddr = match pod_source(src, &sa) {
        Some(ip) => std::net::SocketAddr::new(ip.into(), 0),
        None if sa.ip().is_loopback() => "127.0.0.1:0".parse().unwrap(),
        None => "0.0.0.0:0".parse().unwrap(),
    };
    let s = std::net::UdpSocket::bind(local).map_err(|e| e.to_string())?;
    s.set_read_timeout(Some(Duration::from_secs(3))).ok();
    s.send_to(data.as_bytes(), sa)
        .map_err(|e| format!("udp send to {sa}: {e}"))?;
    let mut buf = [0u8; 2048];
    loop {
        match s.recv_from(&mut buf) {
            Ok((n, from)) if from.ip() == sa.ip() => {
                return Ok((200, String::from_utf8_lossy(&buf[..n]).into_owned()))
            }
            Ok(_) => continue,
            Err(_) => return Err(format!("no UDP reply from {sa}")),
        }
    }
}

/// `tcp://地址:端口`：连上、发出 data、关掉写方向，读到对方关闭（`tcp` 工具）。
fn tcp(url: &str, data: &str, src: Option<std::net::Ipv4Addr>) -> Result<(u16, String), String> {
    use std::io::{Read, Write};
    let hp = url.strip_prefix("tcp://").ok_or("bad tcp address")?;
    let sa: std::net::SocketAddr = hp.parse().map_err(|_| format!("bad address {hp}"))?;
    let mut s = dial(&sa, src).map_err(|e| format!("connection to {sa} failed: {e}"))?;
    s.set_read_timeout(Some(Duration::from_secs(15))).ok();
    s.write_all(data.as_bytes()).map_err(|e| e.to_string())?;
    let _ = s.shutdown(std::net::Shutdown::Write);
    let mut resp = Vec::new();
    s.take(200 * 1024)
        .read_to_end(&mut resp)
        .map_err(|e| format!("reading from {sa}: {e}"))?;
    Ok((200, String::from_utf8_lossy(&resp).into_owned()))
}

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
    fn millis(&mut self) -> u64 {
        self.0.elapsed().as_millis() as u64
    }
    fn wall_secs(&mut self) -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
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
        source: &str,
    ) -> Result<(u16, String), String> {
        let src = self.4.current;
        if url.starts_with("tcp://") {
            return tcp(url, body, src);
        }
        if url.starts_with("udp://") {
            return udp(url, body, src);
        }
        if url.starts_with("icmp://") {
            return Err("ping is not supported on simulated nodes".into());
        }
        http(method, url, body, ip, source, src)
    }
    fn http_async(&self) -> bool {
        true
    }
    fn http_begin(
        &mut self,
        method: &str,
        url: &str,
        body: &str,
        ip: Option<[u8; 4]>,
        source: &str,
    ) -> Result<u32, String> {
        let (tx, rx) = std::sync::mpsc::channel();
        let (m, u, b, s) = (
            method.to_string(),
            url.to_string(),
            body.to_string(),
            source.to_string(),
        );
        if u.starts_with("icmp://") {
            return Err("ping is not supported on simulated nodes".into());
        }
        let src = self.4.current;
        std::thread::spawn(move || {
            let r = if u.starts_with("tcp://") {
                tcp(&u, &b, src)
            } else if u.starts_with("udp://") {
                udp(&u, &b, src)
            } else {
                http(&m, &u, &b, ip, &s, src)
            };
            let _ = tx.send(r);
        });
        self.4.next += 1;
        let id = self.4.next;
        self.4.pending.insert(id, rx);
        Ok(id)
    }
    fn http_abort(&mut self, id: u32) {
        self.4.pending.remove(&id);
    }
    fn http_poll(&mut self, id: u32) -> Option<Result<(u16, String), String>> {
        let rx = self.4.pending.get(&id)?;
        match rx.recv_timeout(Duration::from_millis(2)) {
            Ok(r) => {
                self.4.pending.remove(&id);
                Some(r)
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => None,
            Err(_) => {
                self.4.pending.remove(&id);
                Some(Err("http request thread died".into()))
            }
        }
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
        let q = ak_proto::dns::with_edns(ak_proto::dns::query(id, name)?, 1232);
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
        let cp = *self.2.lock().unwrap();
        self.3 = Some(std::net::SocketAddr::new(cp.ip(), port));
    }
    fn disk_read(&mut self, path: &str) -> Result<Option<Vec<u8>>, String> {
        let p = self.disk_path(path)?;
        match std::fs::read(&p) {
            Ok(b) => Ok(Some(b)),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("{path}: {e}")),
        }
    }
    fn disk_write(&mut self, path: &str, data: &[u8]) -> Result<(), String> {
        let p = self.disk_path(path)?;
        if let Some(d) = p.parent() {
            std::fs::create_dir_all(d).map_err(|e| format!("{path}: {e}"))?;
        }
        std::fs::write(&p, data).map_err(|e| format!("{path}: {e}"))
    }
    fn disk_delete(&mut self, path: &str) -> Result<bool, String> {
        let p = self.disk_path(path)?;
        match std::fs::remove_file(&p) {
            Ok(()) => {
                // 和 akfs 一样没有真正的目录：删掉变空的上级目录
                let base = self.5.clone().unwrap_or_default();
                let mut d = p.parent().map(|x| x.to_path_buf());
                while let Some(dir) = d {
                    if dir == base || std::fs::remove_dir(&dir).is_err() {
                        break;
                    }
                    d = dir.parent().map(|x| x.to_path_buf());
                }
                Ok(true)
            }
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
            Err(e) => Err(format!("{path}: {e}")),
        }
    }
    fn disk_list(&mut self, prefix: &str) -> Result<Vec<(String, u64)>, String> {
        let dir = self.5.clone().ok_or("this node has no disk")?;
        let mut out = Vec::new();
        walk(&dir, &dir, &mut out);
        out.retain(|(n, _)| n.starts_with(prefix));
        out.sort();
        Ok(out)
    }
    fn set_pod_ip(&mut self, ip: &str) {
        self.4.ip = ip.parse().ok();
    }
    fn netns_use(&mut self, ip4: Option<&str>) {
        self.4.current = ip4.and_then(|a| a.parse().ok());
    }
    fn listen(&mut self, ip: &str, port: u16, proto: Proto) -> Result<(), String> {
        let ip: std::net::Ipv4Addr = if ip.is_empty() {
            self.4.ip.ok_or("no pod IP assigned yet")?
        } else {
            ip.parse().map_err(|_| format!("bad pod IP {ip}"))?
        };
        if proto == Proto::Udp {
            self.4.udp.retain(|(a, p, _)| !(*a == ip && *p == port));
            let s = std::net::UdpSocket::bind((ip, port))
                .map_err(|e| format!("listen udp {ip}:{port}: {e}"))?;
            s.set_nonblocking(true).map_err(|e| e.to_string())?;
            self.4.udp.push((ip, port, s));
            return Ok(());
        }
        self.4
            .listeners
            .retain(|(a, p, _, _)| !(*a == ip && *p == port));
        let l = std::net::TcpListener::bind((ip, port))
            .map_err(|e| format!("listen {ip}:{port}: {e}"))?;
        l.set_nonblocking(true).map_err(|e| e.to_string())?;
        self.4.listeners.push((ip, port, proto, l));
        Ok(())
    }
    fn unlisten(&mut self, ip: &str, port: u16) {
        let want: Option<std::net::Ipv4Addr> = if ip.is_empty() {
            self.4.ip
        } else {
            ip.parse().ok()
        };
        self.4
            .listeners
            .retain(|(a, p, _, _)| !(*p == port && Some(*a) == want));
        self.4
            .udp
            .retain(|(a, p, _)| !(*p == port && Some(*a) == want));
    }
    fn node_port_open(&mut self, port: u16, proto: Proto) -> Result<Vec<String>, String> {
        // 没有自己的地址的模拟节点不开：和 akd 自己的 `--node-ports 127.0.0.1` 抢同一个地址
        let ip = self
            .4
            .node_ip
            .ok_or("no node address of its own (start the simulated node with --node-ip)")?;
        self.listen(&ip.to_string(), port, proto)?;
        Ok(vec![ip.to_string()])
    }
    fn node_port_close(&mut self, port: u16, _udp: bool) {
        if let Some(ip) = self.4.node_ip {
            self.unlisten(&ip.to_string(), port);
        }
    }
    fn accept(&mut self) -> Option<ak_agent::Incoming> {
        let pn = &mut self.4;
        // UDP：每个数据报一个请求
        for (ip, port, s) in &pn.udp {
            let mut buf = [0u8; 2048];
            if let Ok((n, from)) = s.recv_from(&mut buf) {
                let Ok(reply) = s.try_clone() else { continue };
                pn.next += 1;
                let conn = pn.next;
                pn.udp_peers.insert(conn, (reply, from));
                while pn.udp_peers.len() > 64 {
                    let k = *pn.udp_peers.keys().next().unwrap();
                    pn.udp_peers.remove(&k);
                }
                return Some(ak_agent::Incoming {
                    conn,
                    ip: ip.to_string(),
                    port: *port,
                    method: "UDP".into(),
                    path: String::new(),
                    body: String::from_utf8_lossy(&buf[..n]).into_owned(),
                    source: String::new(),
                    peer: from.ip().to_string(),
                });
            }
        }
        // 按行的连接：收齐一行就交出去
        let mut i = 0;
        while i < pn.lines.len() {
            let c = &mut pn.lines[i];
            if !c.eof {
                let mut tmp = [0u8; 4096];
                loop {
                    match c.s.read(&mut tmp) {
                        Ok(0) => {
                            c.eof = true;
                            break;
                        }
                        Ok(n) => c.buf.extend_from_slice(&tmp[..n]),
                        Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                        Err(_) => {
                            c.eof = true;
                            break;
                        }
                    }
                    if c.buf.len() > 64 * 1024 {
                        break;
                    }
                }
            }
            if !c.busy {
                let line = match c.buf.iter().position(|b| *b == b'\n') {
                    Some(k) => Some(c.buf.drain(..=k).collect::<Vec<u8>>()),
                    None if c.eof && !c.buf.is_empty() => Some(std::mem::take(&mut c.buf)),
                    None => None,
                };
                if let Some(l) = line {
                    let text = String::from_utf8_lossy(&l)
                        .trim_end_matches('\n')
                        .trim_end_matches('\r')
                        .to_string();
                    let first = std::mem::replace(&mut c.first, false);
                    if first {
                        if let Some(src) = text.strip_prefix(ak_agent::RAW_SOURCE) {
                            c.source = src.trim().to_string();
                            continue;
                        }
                    }
                    c.busy = true;
                    return Some(ak_agent::Incoming {
                        conn: c.id,
                        ip: c.ip.to_string(),
                        port: c.port,
                        method: "LINE".into(),
                        path: String::new(),
                        body: text,
                        source: c.source.clone(),
                        peer: c.peer.clone(),
                    });
                }
                if c.eof {
                    let _ = c.s.shutdown(std::net::Shutdown::Both);
                    pn.lines.remove(i);
                    continue;
                }
            }
            i += 1;
        }
        for (ip, port, proto, l) in &pn.listeners {
            if let Ok((s, from)) = l.accept() {
                let peer = from.ip().to_string();
                if *proto == Proto::Line {
                    if s.set_nonblocking(true).is_err() {
                        continue;
                    }
                    pn.next += 1;
                    pn.lines.push(LineConn {
                        id: pn.next,
                        ip: *ip,
                        port: *port,
                        s,
                        buf: Vec::new(),
                        eof: false,
                        busy: false,
                        source: String::new(),
                        first: true,
                        peer,
                    });
                    continue;
                }
                let mut s = s;
                if *proto == Proto::Tcp {
                    let Some(body) = read_raw(&mut s) else {
                        continue;
                    };
                    pn.next += 1;
                    let conn = pn.next;
                    pn.conns.insert(conn, (s, true));
                    return Some(ak_agent::Incoming {
                        conn,
                        ip: ip.to_string(),
                        port: *port,
                        method: "TCP".into(),
                        path: String::new(),
                        body,
                        source: String::new(),
                        peer,
                    });
                }
                let Some((method, path, headers, body)) = read_request(&mut s) else {
                    continue;
                };
                pn.next += 1;
                let conn = pn.next;
                pn.conns.insert(conn, (s, false));
                let source = headers
                    .iter()
                    .find(|(k, _)| k == "x-ak-source")
                    .map(|(_, v)| v.clone())
                    .unwrap_or_default();
                return Some(ak_agent::Incoming {
                    conn,
                    ip: ip.to_string(),
                    port: *port,
                    method,
                    path,
                    body,
                    source,
                    peer,
                });
            }
        }
        None
    }
    fn respond(&mut self, conn: u32, code: u16, body: &str) {
        if let Some((s, to)) = self.4.udp_peers.remove(&conn) {
            let _ = s.send_to(&body.as_bytes()[..body.len().min(1400)], to);
            return;
        }
        if let Some(c) = self.4.lines.iter_mut().find(|c| c.id == conn) {
            let _ = c.s.set_nonblocking(false);
            let _ = c.s.write_all(body.as_bytes());
            let _ = c.s.set_nonblocking(true);
            c.busy = false;
            return;
        }
        if let Some((mut s, raw)) = self.4.conns.remove(&conn) {
            if raw {
                let _ = s.write_all(body.as_bytes());
                let _ = s.shutdown(std::net::Shutdown::Both);
                return;
            }
            let _ = write!(
                s,
                "HTTP/1.1 {code} {}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                if code < 400 { "OK" } else { "Error" },
                body.len()
            );
        }
    }
}

/// 和内核里一样的极简 HTTP/1.1 客户端：`http://主机[:端口]/路径`，主机是域名时用 agent 解析出的 `ip`。
fn http(
    method: &str,
    url: &str,
    body: &str,
    ip: Option<[u8; 4]>,
    source: &str,
    src: Option<std::net::Ipv4Addr>,
) -> Result<(u16, String), String> {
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
    let mut s = dial(&sa, src).map_err(|e| format!("connection to {sa} failed: {e}"))?;
    s.set_read_timeout(Some(Duration::from_secs(15))).ok();
    let ctype = if body.is_empty() {
        ""
    } else {
        "Content-Type: application/json\r\n"
    };
    write!(
        s,
        "{method} {path} HTTP/1.1\r\nHost: {hostport}\r\nUser-Agent: ak-node-sim\r\nX-AK-Source: {source}\r\nConnection: close\r\nContent-Length: {}\r\n{ctype}\r\n{body}",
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
    let mut disk: Option<std::path::PathBuf> = None;
    // 节点自己的地址（NodePort 的节点端口开在这里，HELLO 的 ip= 也报它），比如 127.20.0.11
    let mut node_ip: Option<std::net::Ipv4Addr> = None;
    // 任务槽：同时跑几个普通 Pod（默认 1，和老的模拟节点一样；`--slots N` 或 AK_SLOTS=N）
    let mut slots: u32 = std::env::var("AK_SLOTS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1);
    // 这台机器的标识（Pod 网络的名字）：/etc/machine-id 的前 12 位，没有时用主机名
    let mut host_id: String = std::fs::read_to_string("/etc/machine-id")
        .ok()
        .map(|s| {
            s.trim()
                .chars()
                .take(12)
                .collect::<String>()
                .to_ascii_lowercase()
        })
        .filter(|s| ak_proto::valid_net_name(s))
        .or_else(|| {
            std::fs::read_to_string("/etc/hostname").ok().map(|h| {
                h.trim()
                    .to_ascii_lowercase()
                    .chars()
                    .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
                    .take(32)
                    .collect()
            })
        })
        .filter(|s: &String| ak_proto::valid_net_name(s))
        .unwrap_or_else(|| "local".into());
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--name" => name = args.next().expect("--name NAME"),
            "--server" => server = args.next().expect("--server ADDR"),
            "--vmx" => vmx = args.next().expect("--vmx on|off|unsupported"),
            "--virt" => virt = Some(args.next().expect("--virt vmx|svm|none")),
            "--token" => token = Some(args.next().expect("--token TOKEN")),
            "--disk" => disk = Some(args.next().expect("--disk DIR").into()),
            "--node-ip" => {
                let v = args.next().expect("--node-ip IPv4");
                node_ip = Some(v.parse().expect("--node-ip: an IPv4 address"));
            }
            "--slots" => slots = args.next().and_then(|v| v.parse().ok()).expect("--slots N"),
            "--host-id" => {
                let h = args.next().expect("--host-id ID");
                assert!(
                    ak_proto::valid_net_name(&h),
                    "--host-id: lowercase letters, digits and '-', at most 32"
                );
                host_id = h;
            }
            _ => {
                eprintln!(
                    "ak-node-sim [--name sim-0] [--server 127.0.0.1:7000] [--vmx on|unsupported] [--virt vmx|svm|none] [--disk DIR] [--host-id ID] [--slots N] [--node-ip IPv4]"
                );
                std::process::exit(2);
            }
        }
    }
    // 多个控制面地址（高可用）：连不上或被拒绝（不是主副本）就换下一个
    let servers: Vec<String> = server.split(',').map(|s| s.trim().to_string()).collect();
    let mut link = TcpLink {
        servers,
        idx: 0,
        s: None,
        peer: None,
        local: None,
        name: name.clone(),
        buf: [0; 4096],
        pending: Default::default(),
        retry_at: Instant::now(),
        peer_cell: std::sync::Arc::new(std::sync::Mutex::new(std::net::SocketAddr::from((
            [127, 0, 0, 1],
            0,
        )))),
    };
    while link.s.is_none() {
        link.ensure();
        std::thread::sleep(Duration::from_millis(100));
    }
    let peer = link.peer_cell.clone();
    if let Some(d) = &disk {
        std::fs::create_dir_all(d).expect("create --disk directory");
    }
    let disk_mb = if disk.is_some() { 1024 } else { 0 };
    let plat = Host(
        Instant::now(),
        node_ip
            .map(|a| a.to_string())
            .or_else(|| link.local.clone()),
        peer,
        None,
        PodNet {
            node_ip,
            ..PodNet::default()
        },
        disk,
    );
    let info = NodeInfo {
        name: name.clone(),
        cpus: slots.max(1),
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
        // 模拟节点的 Pod 地址在本机的回环网段（127.10.0.0/16）上，只有同一台机器上的模拟节点能直连：
        // 按机器报一个 Pod 网络的名字（`--host-id`，默认取 /etc/machine-id），不同机器上的经控制面转发
        podnet: Some(&*Box::leak(format!("host/{host_id}").into_boxed_str())),
        disk_mb,
        devices: Vec::new(),
        features: Vec::new(),
    };
    let mut agent = Agent::new(info);
    agent.slots = slots.clamp(1, 64);
    // 并发模式：每个任务一个宿主线程，和内核节点用同一套代码（任务槽、信箱、大锁）
    let rt: &'static SimRt = Box::leak(Box::new(SimRt::new()));
    ak_agent::serve(agent, link, plat, rt)
}

/// 模拟节点的并发运行时：任务线程是宿主线程，大锁和事件计数用 Mutex + Condvar。
/// 宿主操作系统负责调度（RUN 的 `prio=` 在这里不起作用）。
struct SimRt {
    locked: std::sync::Mutex<bool>,
    lock_cv: std::sync::Condvar,
    seq: std::sync::Mutex<u64>,
    seq_cv: std::sync::Condvar,
    t0: Instant,
}

impl SimRt {
    fn new() -> SimRt {
        SimRt {
            locked: std::sync::Mutex::new(false),
            lock_cv: std::sync::Condvar::new(),
            seq: std::sync::Mutex::new(0),
            seq_cv: std::sync::Condvar::new(),
            t0: Instant::now(),
        }
    }
}

impl ak_agent::Runtime for SimRt {
    fn spawn(&self, name: &str, _prio: u8, _boot_cpu: bool, job: Box<dyn FnOnce() + Send>) -> bool {
        std::thread::Builder::new()
            .name(name.into())
            .stack_size(8 << 20)
            .spawn(job)
            .is_ok()
    }
    fn lock(&self) {
        let mut g = self.locked.lock().unwrap();
        while *g {
            g = self.lock_cv.wait(g).unwrap();
        }
        *g = true;
    }
    fn unlock(&self) {
        *self.locked.lock().unwrap() = false;
        self.lock_cv.notify_one();
    }
    fn seq(&self) -> u64 {
        *self.seq.lock().unwrap()
    }
    fn wait(&self, seen: u64, max_ms: u64) {
        let g = self.seq.lock().unwrap();
        let _ = self
            .seq_cv
            .wait_timeout_while(g, Duration::from_millis(max_ms.max(1)), |v| *v == seen);
    }
    fn notify(&self) {
        *self.seq.lock().unwrap() += 1;
        self.seq_cv.notify_all();
    }
    fn now_ms(&self) -> u64 {
        self.t0.elapsed().as_millis() as u64
    }
}
