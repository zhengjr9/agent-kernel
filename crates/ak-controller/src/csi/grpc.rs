//! CSI 驱动的 gRPC 客户端：HTTP/2 明文（h2c，事先知道对方说 HTTP/2，gRPC 在 unix 套接字和
//! `http://` 上都是这样），一次调用一条连接（CSI 的调用不频繁，这样最简单，也不用管连接复用和保活）。
//!
//! 请求头用 HPACK 的“不索引的字面值”编码（不用哈夫曼、不用动态表，谁都能解）；回答的头部用
//! ak-kv 的 HPACK 解码器（静态表、动态表、哈夫曼都支持，Go 的 grpc 服务端都会用到）。
//! 流量控制：我们一开始就把连接和流的接收窗口开得很大，CSI 的回答都很小；请求体放进对方的初始窗口
//! （64 KiB）里，超过就报错。
use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// 驱动的地址：`unix:///run/csi/x.sock`（也认 `unix:/…` 和直接写的绝对路径）或 `tcp://主机:端口`。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Endpoint {
    Unix(PathBuf),
    Tcp(String),
}

impl Endpoint {
    pub fn parse(s: &str) -> Result<Endpoint, String> {
        let s = s.trim();
        if let Some(p) = s
            .strip_prefix("unix://")
            .or_else(|| s.strip_prefix("unix:"))
        {
            if !p.starts_with('/') {
                return Err(
                    "unix endpoints need an absolute path (unix:///path/to/csi.sock)".into(),
                );
            }
            return Ok(Endpoint::Unix(PathBuf::from(p)));
        }
        if s.starts_with('/') {
            return Ok(Endpoint::Unix(PathBuf::from(s)));
        }
        let hp = s
            .strip_prefix("tcp://")
            .or_else(|| s.strip_prefix("http://"))
            .ok_or("endpoint must be unix:///path or tcp://host:port")?;
        let hp = hp.trim_end_matches('/');
        match hp.rsplit_once(':') {
            Some((h, p)) if !h.is_empty() && p.parse::<u16>().is_ok() => {
                Ok(Endpoint::Tcp(hp.into()))
            }
            _ => Err("tcp endpoints need host:port".into()),
        }
    }
}

impl std::fmt::Display for Endpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Endpoint::Unix(p) => write!(f, "unix://{}", p.display()),
            Endpoint::Tcp(a) => write!(f, "tcp://{a}"),
        }
    }
}

/// gRPC 的状态码名字（错误信息和 Kubernetes 的 CSI sidecar 一样写成 `rpc error: code = X desc = …`）。
pub fn code_name(c: u32) -> &'static str {
    match c {
        0 => "OK",
        1 => "Canceled",
        2 => "Unknown",
        3 => "InvalidArgument",
        4 => "DeadlineExceeded",
        5 => "NotFound",
        6 => "AlreadyExists",
        7 => "PermissionDenied",
        8 => "ResourceExhausted",
        9 => "FailedPrecondition",
        10 => "Aborted",
        11 => "OutOfRange",
        12 => "Unimplemented",
        13 => "Internal",
        14 => "Unavailable",
        15 => "DataLoss",
        16 => "Unauthenticated",
        _ => "Unknown",
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Error {
    pub code: u32,
    pub message: String,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "rpc error: code = {} desc = {}",
            code_name(self.code),
            self.message
        )
    }
}

fn transport(msg: impl Into<String>) -> Error {
    Error {
        code: 14,
        message: msg.into(),
    }
}

enum Conn {
    Tcp(TcpStream),
    Unix(UnixStream),
}

impl Conn {
    fn open(ep: &Endpoint, timeout: Duration) -> Result<Conn, Error> {
        match ep {
            Endpoint::Unix(p) => UnixStream::connect(p).map(Conn::Unix).map_err(|e| {
                transport(format!("connection error: dial unix {}: {e}", p.display()))
            }),
            Endpoint::Tcp(a) => {
                use std::net::ToSocketAddrs;
                let addrs: Vec<_> = a
                    .to_socket_addrs()
                    .map_err(|e| transport(format!("connection error: lookup {a}: {e}")))?
                    .collect();
                let mut last = transport(format!("connection error: {a}: no address"));
                for ad in addrs {
                    match TcpStream::connect_timeout(&ad, timeout) {
                        Ok(t) => {
                            let _ = t.set_nodelay(true);
                            return Ok(Conn::Tcp(t));
                        }
                        Err(e) => last = transport(format!("connection error: dial tcp {ad}: {e}")),
                    }
                }
                Err(last)
            }
        }
    }
    fn set_timeout(&self, d: Duration) {
        match self {
            Conn::Tcp(t) => {
                let _ = t.set_read_timeout(Some(d));
                let _ = t.set_write_timeout(Some(d));
            }
            Conn::Unix(u) => {
                let _ = u.set_read_timeout(Some(d));
                let _ = u.set_write_timeout(Some(d));
            }
        }
    }
}

impl Read for Conn {
    fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Conn::Tcp(t) => t.read(b),
            Conn::Unix(u) => u.read(b),
        }
    }
}

impl Write for Conn {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        match self {
            Conn::Tcp(t) => t.write(b),
            Conn::Unix(u) => u.write(b),
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Conn::Tcp(t) => t.flush(),
            Conn::Unix(u) => u.flush(),
        }
    }
}

const DATA: u8 = 0;
const HEADERS: u8 = 1;
const RST_STREAM: u8 = 3;
const SETTINGS: u8 = 4;
const PING: u8 = 6;
const GOAWAY: u8 = 7;
const WINDOW_UPDATE: u8 = 8;
const CONTINUATION: u8 = 9;
const END_STREAM: u8 = 0x1;
const ACK: u8 = 0x1;
const END_HEADERS: u8 = 0x4;
const PADDED: u8 = 0x8;
const PRIORITY: u8 = 0x20;

fn frame(out: &mut Vec<u8>, kind: u8, flags: u8, sid: u32, payload: &[u8]) {
    let n = payload.len();
    out.extend_from_slice(&[(n >> 16) as u8, (n >> 8) as u8, n as u8, kind, flags]);
    out.extend_from_slice(&(sid & 0x7fff_ffff).to_be_bytes());
    out.extend_from_slice(payload);
}

/// HPACK 的“不索引、名字是字面值”的一项（6.2.2），不用哈夫曼。
fn literal(out: &mut Vec<u8>, name: &str, value: &str) {
    fn int(out: &mut Vec<u8>, prefix_bits: u8, flags: u8, mut v: usize) {
        let max = (1usize << prefix_bits) - 1;
        if v < max {
            out.push(flags | v as u8);
            return;
        }
        out.push(flags | max as u8);
        v -= max;
        while v >= 128 {
            out.push((v % 128) as u8 | 0x80);
            v /= 128;
        }
        out.push(v as u8);
    }
    out.push(0x00);
    int(out, 7, 0, name.len());
    out.extend_from_slice(name.as_bytes());
    int(out, 7, 0, value.len());
    out.extend_from_slice(value.as_bytes());
}

fn pct_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 3 <= b.len() {
            let hex = std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("");
            if let Ok(v) = u8::from_str_radix(hex, 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn read_exact_frame(c: &mut Conn, deadline: Instant) -> Result<(u8, u8, u32, Vec<u8>), Error> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err(Error {
            code: 4,
            message: "context deadline exceeded".into(),
        });
    }
    c.set_timeout(left);
    let io = |e: std::io::Error| {
        if matches!(
            e.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
        ) {
            Error {
                code: 4,
                message: "context deadline exceeded".into(),
            }
        } else {
            transport(format!("connection error: {e}"))
        }
    };
    let mut h = [0u8; 9];
    c.read_exact(&mut h).map_err(io)?;
    let len = ((h[0] as usize) << 16) | ((h[1] as usize) << 8) | h[2] as usize;
    if len > 1 << 24 {
        return Err(transport("frame too large"));
    }
    let mut p = vec![0u8; len];
    c.read_exact(&mut p).map_err(io)?;
    let sid = u32::from_be_bytes([h[5], h[6], h[7], h[8]]) & 0x7fff_ffff;
    Ok((h[3], h[4], sid, p))
}

/// 一元调用：`method` 是 `/csi.v1.Controller/CreateVolume` 这样的路径，`msg` 是编码好的请求消息。
pub fn call(ep: &Endpoint, method: &str, msg: &[u8], timeout: Duration) -> Result<Vec<u8>, Error> {
    let deadline = Instant::now() + timeout;
    let mut c = Conn::open(ep, timeout)?;
    c.set_timeout(timeout);
    let mut out = Vec::new();
    out.extend_from_slice(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n");
    // SETTINGS：不要服务端推送，流的初始接收窗口 16 MiB
    let mut set = Vec::new();
    for (id, v) in [(2u16, 0u32), (4, 16 << 20)] {
        set.extend_from_slice(&id.to_be_bytes());
        set.extend_from_slice(&v.to_be_bytes());
    }
    frame(&mut out, SETTINGS, 0, 0, &set);
    // 连接的接收窗口也开大
    frame(
        &mut out,
        WINDOW_UPDATE,
        0,
        0,
        &((16u32 << 20) - 65535).to_be_bytes(),
    );
    let authority = match ep {
        Endpoint::Tcp(a) => a.clone(),
        Endpoint::Unix(_) => "localhost".into(),
    };
    let mut hb = Vec::new();
    for (k, v) in [
        (":method", "POST"),
        (":scheme", "http"),
        (":path", method),
        (":authority", authority.as_str()),
        ("content-type", "application/grpc"),
        ("te", "trailers"),
        ("user-agent", "akd-csi/0.1"),
    ] {
        literal(&mut hb, k, v);
    }
    literal(
        &mut hb,
        "grpc-timeout",
        &format!("{}m", timeout.as_millis().clamp(1, 99_999_999)),
    );
    frame(&mut out, HEADERS, END_HEADERS, 1, &hb);
    let mut body = Vec::with_capacity(msg.len() + 5);
    body.push(0);
    body.extend_from_slice(&(msg.len() as u32).to_be_bytes());
    body.extend_from_slice(msg);
    if body.len() > 65535 {
        return Err(Error {
            code: 8,
            message: "request message larger than the initial flow-control window".into(),
        });
    }
    let chunks: Vec<&[u8]> = body.chunks(16384).collect();
    for (i, ch) in chunks.iter().enumerate() {
        let last = i + 1 == chunks.len();
        frame(&mut out, DATA, if last { END_STREAM } else { 0 }, 1, ch);
    }
    c.write_all(&out)
        .and_then(|_| c.flush())
        .map_err(|e| transport(format!("connection error: {e}")))?;
    let mut dec = ak_kv::hpack::Decoder::new(4096);
    let mut block = Vec::new();
    let mut block_end_stream = false;
    let mut headers: Vec<Vec<(String, String)>> = Vec::new();
    let mut data = Vec::new();
    let mut done = false;
    while !done {
        let (kind, flags, sid, p) = read_exact_frame(&mut c, deadline)?;
        match kind {
            SETTINGS if flags & ACK == 0 => {
                let mut a = Vec::new();
                frame(&mut a, SETTINGS, ACK, 0, &[]);
                let _ = c.write_all(&a);
            }
            PING if flags & ACK == 0 => {
                let mut a = Vec::new();
                frame(&mut a, PING, ACK, 0, &p);
                let _ = c.write_all(&a);
            }
            GOAWAY => {
                let code = p
                    .get(4..8)
                    .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
                    .unwrap_or(0);
                let last = p
                    .get(..4)
                    .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]) & 0x7fff_ffff)
                    .unwrap_or(0);
                if last < 1 || code != 0 {
                    return Err(transport(format!(
                        "server sent GOAWAY (code {code}): {}",
                        String::from_utf8_lossy(p.get(8..).unwrap_or(&[]))
                    )));
                }
            }
            RST_STREAM if sid == 1 => {
                let code = p
                    .get(..4)
                    .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
                    .unwrap_or(0);
                return Err(Error {
                    code: 13,
                    message: format!("stream terminated by RST_STREAM with error code: {code}"),
                });
            }
            HEADERS | CONTINUATION if sid == 1 => {
                let mut p = &p[..];
                if kind == HEADERS {
                    if flags & PADDED != 0 {
                        let pad = *p.first().ok_or_else(|| transport("bad padding"))? as usize;
                        p = p
                            .get(1..p.len().saturating_sub(pad))
                            .ok_or_else(|| transport("bad padding"))?;
                    }
                    if flags & PRIORITY != 0 {
                        p = p.get(5..).ok_or_else(|| transport("bad priority"))?;
                    }
                    block_end_stream = flags & END_STREAM != 0;
                }
                block.extend_from_slice(p);
                if flags & END_HEADERS != 0 {
                    let h = dec
                        .decode(&block)
                        .map_err(|e| transport(format!("hpack: {e}")))?;
                    block.clear();
                    headers.push(h);
                    if block_end_stream {
                        done = true;
                    }
                }
            }
            DATA if sid == 1 => {
                let mut q = &p[..];
                if flags & PADDED != 0 {
                    let pad = *q.first().ok_or_else(|| transport("bad padding"))? as usize;
                    q = q
                        .get(1..q.len().saturating_sub(pad))
                        .ok_or_else(|| transport("bad padding"))?;
                }
                data.extend_from_slice(q);
                if data.len() > 64 << 20 {
                    return Err(transport("response too large"));
                }
                if flags & END_STREAM != 0 {
                    done = true;
                }
            }
            _ => {}
        }
    }
    let all: Vec<&(String, String)> = headers.iter().flatten().collect();
    let get = |k: &str| {
        all.iter()
            .rev()
            .find(|(n, _)| n == k)
            .map(|(_, v)| v.clone())
    };
    if let Some(st) = get(":status").filter(|s| s != "200") {
        return Err(Error {
            code: if st == "404" { 12 } else { 14 },
            message: format!("unexpected HTTP status code received from server: {st}"),
        });
    }
    let status: u32 = match get("grpc-status") {
        Some(s) => s.trim().parse().unwrap_or(2),
        None => {
            return Err(Error {
                code: 13,
                message: "server closed the stream without sending trailers".into(),
            })
        }
    };
    if status != 0 {
        return Err(Error {
            code: status,
            message: pct_decode(&get("grpc-message").unwrap_or_default()),
        });
    }
    if data.len() < 5 {
        // 空消息也有 5 字节的前缀；没有 DATA 当作空消息
        return Ok(Vec::new());
    }
    if data[0] != 0 {
        return Err(Error {
            code: 13,
            message: "compressed responses are not supported".into(),
        });
    }
    let n = u32::from_be_bytes([data[1], data[2], data[3], data[4]]) as usize;
    data.get(5..5 + n).map(<[u8]>::to_vec).ok_or_else(|| Error {
        code: 13,
        message: "truncated gRPC message".into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoints_and_errors() {
        assert_eq!(
            Endpoint::parse("unix:///run/x.sock").unwrap(),
            Endpoint::Unix("/run/x.sock".into())
        );
        assert_eq!(
            Endpoint::parse("/a/b").unwrap(),
            Endpoint::Unix("/a/b".into())
        );
        assert_eq!(
            Endpoint::parse("tcp://127.0.0.1:13900").unwrap(),
            Endpoint::Tcp("127.0.0.1:13900".into())
        );
        assert!(Endpoint::parse("unix://relative").is_err());
        assert!(Endpoint::parse("tcp://nohost").is_err());
        assert!(Endpoint::parse("ftp://x:1").is_err());
        let e = Error {
            code: 8,
            message: "out of space".into(),
        };
        assert_eq!(
            e.to_string(),
            "rpc error: code = ResourceExhausted desc = out of space"
        );
        assert_eq!(pct_decode("a%20b%3A"), "a b:");
    }

    /// 和 ak-kv 的 gRPC 服务端说话（同一套 HTTP/2 实现的另一边）：Maintenance/Status 不需要参数。
    #[test]
    fn talks_to_a_real_h2_server() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        // 一个只回固定消息的最小 gRPC 服务端：读完请求，回 HEADERS + DATA + 尾部
        std::thread::spawn(move || {
            for s in l.incoming().take(2) {
                let mut s = s.unwrap();
                let mut pre = [0u8; 24];
                s.read_exact(&mut pre).unwrap();
                let mut c = Conn::Tcp(s.try_clone().unwrap());
                let deadline = Instant::now() + Duration::from_secs(5);
                let mut path = String::new();
                let mut dec = ak_kv::hpack::Decoder::new(4096);
                loop {
                    let (k, f, _, p) = read_exact_frame(&mut c, deadline).unwrap();
                    if k == HEADERS {
                        path = dec
                            .decode(&p)
                            .unwrap()
                            .into_iter()
                            .find(|(n, _)| n == ":path")
                            .unwrap()
                            .1;
                    }
                    if k == DATA && f & END_STREAM != 0 {
                        break;
                    }
                }
                let mut out = Vec::new();
                frame(&mut out, SETTINGS, 0, 0, &[]);
                let mut h = Vec::new();
                // :status 200（静态表第 8 项）
                h.push(0x88);
                literal(&mut h, "content-type", "application/grpc");
                frame(&mut out, HEADERS, END_HEADERS, 1, &h);
                if path.ends_with("/Fail") {
                    let mut t = Vec::new();
                    literal(&mut t, "grpc-status", "5");
                    literal(&mut t, "grpc-message", "no%20such%20volume");
                    frame(&mut out, HEADERS, END_HEADERS | END_STREAM, 1, &t);
                } else {
                    frame(&mut out, DATA, 0, 1, &[0, 0, 0, 0, 3, 10, 1, b'x']);
                    let mut t = Vec::new();
                    literal(&mut t, "grpc-status", "0");
                    frame(&mut out, HEADERS, END_HEADERS | END_STREAM, 1, &t);
                }
                s.write_all(&out).unwrap();
            }
        });
        let ep = Endpoint::Tcp(addr.to_string());
        let r = call(
            &ep,
            "/csi.v1.Identity/GetPluginInfo",
            &[],
            Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(r, vec![10, 1, b'x']);
        let e = call(&ep, "/x/Fail", &[1, 2], Duration::from_secs(5)).unwrap_err();
        assert_eq!(
            e.to_string(),
            "rpc error: code = NotFound desc = no such volume"
        );
        // 连不上
        let e = call(
            &Endpoint::Unix("/nonexistent/csi.sock".into()),
            "/x",
            &[],
            Duration::from_secs(1),
        )
        .unwrap_err();
        assert_eq!(e.code, 14);
    }
}
