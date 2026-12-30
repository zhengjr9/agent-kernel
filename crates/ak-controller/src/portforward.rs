//! `kubectl port-forward`：WebSocket 里套 SPDY/3.1（子协议 `SPDY/3.1+portforward.k8s.io`，kubectl 1.31 起默认用它）。
//!
//! kubectl 每接一个本地连接，就开一对 SPDY 流（`streamType: error` 和 `streamType: data`，同一个
//! `requestID`，`port` 是 Pod 的端口）。data 流里是本地连接的原始字节。AgentScript 的服务型 Pod 只接
//! HTTP/1.1 请求（经节点链路的 `INVOKE`，和 services/proxy 一样），所以这里把 data 流里的字节按
//! HTTP/1.1 请求拆开，逐个转给 Pod，再把响应写成 HTTP/1.1 写回去；不是 HTTP 的流量在 error 流里报错。
//! 原始 TCP 的端口（端口名 `tcp` / `tcp-…`）不拆：本地连接关掉写的一半（data 流的 FIN）时，收到的全部
//! 字节作为一个请求交给 Pod（`INVOKE method=TCP`），输出原样写回，再回 FIN。按行的端口（`line` /
//! `line-…`）每收齐一行就交给 Pod（`INVOKE method=LINE`），回答马上写回，连接一直开着。
//! 只实现了 port-forward 用到的 SPDY 帧：SYN_STREAM / SYN_REPLY / DATA / RST_STREAM / SETTINGS /
//! PING / GOAWAY / WINDOW_UPDATE。客户端的头部块用 `inflate.rs` 解（带 SPDY 字典），
//! 回给客户端的头部块用不压缩的 stored 块。所有本地连接共用一条 WebSocket，请求按到达顺序一个个处理。
use crate::api::Req;
use crate::exec::{accept_key, frame};
use crate::state::Phase;
use crate::Shared;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::time::Duration;

pub const PROTOCOL: &str = "SPDY/3.1+portforward.k8s.io";

/// SPDY/3 的头部压缩字典（规范第 2.6.10.1 节，1423 字节）。
pub const DICT: &[u8] = b"\0\0\0\x07options\0\0\0\x04head\0\0\0\x04post\0\0\0\x03put\0\0\0\x06delete\0\0\0\x05trac\
e\0\0\0\x06accept\0\0\0\x0eaccept-charset\0\0\0\x0faccept-encoding\0\0\0\x0faccept-langu\
age\0\0\0\x0daccept-ranges\0\0\0\x03age\0\0\0\x05allow\0\0\0\x0dauthorization\0\0\0\x0dc\
ache-control\0\0\0\x0aconnection\0\0\0\x0ccontent-base\0\0\0\x10content-encoding\0\0\0\
\x10content-language\0\0\0\x0econtent-length\0\0\0\x10content-location\0\0\0\x0bcontent-\
md5\0\0\0\x0dcontent-range\0\0\0\x0ccontent-type\0\0\0\x04date\0\0\0\x04etag\0\0\0\x06ex\
pect\0\0\0\x07expires\0\0\0\x04from\0\0\0\x04host\0\0\0\x08if-match\0\0\0\x11if-modified\
-since\0\0\0\x0dif-none-match\0\0\0\x08if-range\0\0\0\x13if-unmodified-since\0\0\0\x0dla\
st-modified\0\0\0\x08location\0\0\0\x0cmax-forwards\0\0\0\x06pragma\0\0\0\x12proxy-authe\
nticate\0\0\0\x13proxy-authorization\0\0\0\x05range\0\0\0\x07referer\0\0\0\x0bretry-afte\
r\0\0\0\x06server\0\0\0\x02te\0\0\0\x07trailer\0\0\0\x11transfer-encoding\0\0\0\x07upgra\
de\0\0\0\x0auser-agent\0\0\0\x04vary\0\0\0\x03via\0\0\0\x07warning\0\0\0\x10www-authenti\
cate\0\0\0\x06method\0\0\0\x03get\0\0\0\x06status\0\0\0\x06200\x20OK\0\0\0\x07version\0\0\0\
\x08HTTP/1.1\0\0\0\x03url\0\0\0\x06public\0\0\0\x0aset-cookie\0\0\0\x0akeep-alive\0\0\0\
\x06origin100101201202205206300302303304305306307402405406407408409410411412413414415416\
417502504505203\x20Non-Authoritative\x20Information204\x20No\x20Content301\x20Moved\x20Permanently400\x20Bad\x20\
Request401\x20Unauthorized403\x20Forbidden404\x20Not\x20Found500\x20Internal\x20Server\x20Error501\x20Not\x20Implem\
ented503\x20Service\x20UnavailableJan\x20Feb\x20Mar\x20Apr\x20May\x20Jun\x20Jul\x20Aug\x20Sept\x20Oct\x20Nov\x20Dec\x2000:00:00\x20Mo\
n,\x20Tue,\x20Wed,\x20Thu,\x20Fri,\x20Sat,\x20Sun,\x20GMTchunked,text/html,image/png,image/jpg,image/gif,appl\
ication/xml,application/xhtml+xml,text/plain,text/javascript,publicprivatemax-age=gzip,d\
eflate,sdchcharset=utf-8charset=iso-8859-1,utf-,*,enq=0.";

/// `/api/v1/namespaces/{ns}/pods/{name}/portforward` → (ns, name)
pub fn parse(path: &str) -> Option<(String, String)> {
    let rest = path
        .trim_end_matches('/')
        .strip_prefix("/api/v1/namespaces/")?;
    match rest.split('/').collect::<Vec<_>>().as_slice() {
        [ns, "pods", name, "portforward"] => Some((ns.to_string(), name.to_string())),
        _ => None,
    }
}

// ------------------------------------------------------------------ SPDY 帧

pub(crate) const SYN_STREAM: u16 = 1;
pub(crate) const SYN_REPLY: u16 = 2;
pub(crate) const RST_STREAM: u16 = 3;
pub(crate) const PING: u16 = 6;
pub(crate) const GOAWAY: u16 = 7;
pub(crate) const WINDOW_UPDATE: u16 = 9;
pub(crate) const FLAG_FIN: u8 = 1;

#[derive(Debug, PartialEq)]
pub enum Frame {
    Control {
        ty: u16,
        flags: u8,
        data: Vec<u8>,
    },
    Data {
        stream: u32,
        flags: u8,
        data: Vec<u8>,
    },
}

/// 从缓冲区里取出一个完整的帧。
pub fn take_frame(buf: &mut Vec<u8>) -> Option<Frame> {
    if buf.len() < 8 {
        return None;
    }
    let len = u32::from_be_bytes([0, buf[5], buf[6], buf[7]]) as usize;
    if buf.len() < 8 + len {
        return None;
    }
    let data = buf[8..8 + len].to_vec();
    let flags = buf[4];
    let f = if buf[0] & 0x80 != 0 {
        Frame::Control {
            ty: u16::from_be_bytes([buf[2], buf[3]]),
            flags,
            data,
        }
    } else {
        Frame::Data {
            stream: u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) & 0x7fff_ffff,
            flags,
            data,
        }
    };
    buf.drain(..8 + len);
    Some(f)
}

pub(crate) fn control(ty: u16, flags: u8, data: &[u8]) -> Vec<u8> {
    let mut f = vec![0x80, 3];
    f.extend_from_slice(&ty.to_be_bytes());
    f.push(flags);
    f.extend_from_slice(&(data.len() as u32).to_be_bytes()[1..]);
    f.extend_from_slice(data);
    f
}

pub(crate) fn data_frame(stream: u32, flags: u8, data: &[u8]) -> Vec<u8> {
    let mut f = (stream & 0x7fff_ffff).to_be_bytes().to_vec();
    f.push(flags);
    f.extend_from_slice(&(data.len() as u32).to_be_bytes()[1..]);
    f.extend_from_slice(data);
    f
}

/// 头部块（解压后）：u32 个数，然后每对 (u32 长度, 名字, u32 长度, 值)。
pub(crate) fn parse_headers(b: &[u8]) -> Option<(Vec<(String, String)>, usize)> {
    let u = |i: usize| -> Option<usize> {
        Some(u32::from_be_bytes(b.get(i..i + 4)?.try_into().ok()?) as usize)
    };
    let n = u(0)?;
    let mut i = 4;
    let mut out = Vec::new();
    for _ in 0..n.min(1000) {
        let kl = u(i)?;
        let k = String::from_utf8_lossy(b.get(i + 4..i + 4 + kl)?).to_ascii_lowercase();
        i += 4 + kl;
        let vl = u(i)?;
        let v = String::from_utf8_lossy(b.get(i + 4..i + 4 + vl)?).into_owned();
        i += 4 + vl;
        out.push((k, v));
    }
    Some((out, i))
}

/// 服务端这一侧的 zlib 流：第一个块前面写 zlib 头，之后每个头部块是一个不压缩的 stored 块加一个空 stored 块（sync flush）。
pub(crate) struct Zout {
    pub(crate) started: bool,
}

impl Zout {
    pub(crate) fn block(&mut self, headers: &[(&str, &str)]) -> Vec<u8> {
        let mut raw = (headers.len() as u32).to_be_bytes().to_vec();
        for (k, v) in headers {
            raw.extend_from_slice(&(k.len() as u32).to_be_bytes());
            raw.extend_from_slice(k.as_bytes());
            raw.extend_from_slice(&(v.len() as u32).to_be_bytes());
            raw.extend_from_slice(v.as_bytes());
        }
        let mut z = Vec::new();
        if !self.started {
            z.extend_from_slice(&[0x78, 0x01]);
            self.started = true;
        }
        z.push(0);
        let n = raw.len() as u16;
        z.extend_from_slice(&n.to_le_bytes());
        z.extend_from_slice(&(!n).to_le_bytes());
        z.extend_from_slice(&raw);
        // 再跟一个空的 stored 块（sync flush 的标记）：Go 的 flate 读到空 stored 块才把前面的数据交出去，
        // 少了它，读完数据块后会接着要下一块的头，在帧的边界读到 EOF
        z.extend_from_slice(&[0, 0, 0, 0xff, 0xff]);
        z
    }
}

// ------------------------------------------------------------------ 会话

#[derive(Debug, Clone, PartialEq)]
enum Kind {
    Data,
    Error,
}

struct Stream {
    kind: Kind,
    request: String,
    port: u16,
    buf: Vec<u8>,
    failed: bool,
    /// 原始 TCP 的端口：攒到 FIN 再整段转给 Pod
    raw: bool,
    /// 按行的端口：每收齐一行转一次
    line: bool,
    /// 这条本地连接的连接号（Pod 里的 `REQUEST_CONN`）
    conn: u32,
}

/// 从缓冲区里拆出一个完整的 HTTP/1.1 请求：Ok(Some((方法, 路径, 请求体))) / Ok(None) 还不完整 / Err 不是 HTTP。
fn take_http(buf: &mut Vec<u8>) -> Result<Option<(String, String, String)>, String> {
    let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
        // 请求行先到：看看像不像 HTTP
        let head = String::from_utf8_lossy(&buf[..buf.len().min(16)]).into_owned();
        let looks = head.is_empty()
            || head
                .split(' ')
                .next()
                .is_some_and(|m| m.bytes().all(|c| c.is_ascii_uppercase()));
        if !looks || buf.len() > 64 * 1024 {
            return Err("not an HTTP/1.1 request".into());
        }
        return Ok(None);
    };
    let head = String::from_utf8_lossy(&buf[..end]).into_owned();
    let mut lines = head.split("\r\n");
    let first = lines.next().unwrap_or("");
    let mut parts = first.split(' ');
    let (Some(method), Some(path), Some(ver)) = (parts.next(), parts.next(), parts.next()) else {
        return Err(format!("bad request line {first:?}"));
    };
    if !ver.starts_with("HTTP/1.") || !method.bytes().all(|c| c.is_ascii_uppercase()) {
        return Err(format!("bad request line {first:?}"));
    }
    let mut len = 0usize;
    for l in lines {
        if let Some((k, v)) = l.split_once(':') {
            let k = k.trim().to_ascii_lowercase();
            if k == "content-length" {
                len = v.trim().parse().map_err(|_| "bad Content-Length")?;
            } else if k == "transfer-encoding" && !v.trim().eq_ignore_ascii_case("identity") {
                return Err("chunked request bodies are not supported".into());
            }
        }
    }
    if len > crate::api::MAX_BODY {
        return Err("request body too large".into());
    }
    if buf.len() < end + 4 + len {
        return Ok(None);
    }
    let body = String::from_utf8_lossy(&buf[end + 4..end + 4 + len]).into_owned();
    let (m, p) = (method.to_string(), path.to_string());
    buf.drain(..end + 4 + len);
    Ok(Some((m, p, body)))
}

fn reason(code: u16) -> &'static str {
    match code {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "",
    }
}

/// 把一段原始字节转给 Pod 的原始 TCP 端口，返回它的输出（出错时是错误说明）。
fn forward_raw(
    st: &Shared,
    ns: &str,
    name: &str,
    port: u16,
    method: &str,
    data: &[u8],
    conn: u32,
) -> Vec<u8> {
    let (tx, rx) = std::sync::mpsc::channel();
    let started = {
        let mut s = st.lock().unwrap();
        let pod = s
            .find_pod(ns, name)
            .and_then(|id| s.tasks.get(&id))
            .map(|t| (t.id, t.phase, t.node.clone()));
        match pod {
            Some((id, Phase::Running, Some(node))) => {
                let hr = crate::netsvc::HttpReq {
                    method: method.into(),
                    url: format!("tcp://{name}:{port}"),
                    body: String::from_utf8_lossy(data).into_owned(),
                };
                crate::netsvc::invoke_conn(
                    &mut s,
                    id,
                    &node,
                    &hr,
                    "port-forward",
                    crate::state::Invoke::Waiter(tx),
                    conn,
                )
            }
            Some(_) => Err(format!("pod {name} is not running")),
            None => Err(format!("pod {name} not found")),
        }
    };
    match started {
        Err(e) => format!("{e}\n").into_bytes(),
        Ok(()) => rx
            .recv_timeout(Duration::from_secs(120))
            .map(|(_, body)| body.into_bytes())
            .unwrap_or_else(|_| b"pod did not answer in 120s\n".to_vec()),
    }
}

/// 把一个请求转给 Pod，返回写回本地连接的 HTTP/1.1 响应。
fn forward(
    st: &Shared,
    ns: &str,
    name: &str,
    port: u16,
    method: &str,
    path: &str,
    body: &str,
) -> Vec<u8> {
    let (tx, rx) = std::sync::mpsc::channel();
    let started = {
        let mut s = st.lock().unwrap();
        let pod = s
            .find_pod(ns, name)
            .and_then(|id| s.tasks.get(&id))
            .map(|t| {
                (
                    t.id,
                    t.phase,
                    t.node.clone(),
                    t.pod_ip.clone().or(t.host_ip.clone()).unwrap_or_default(),
                )
            });
        match pod {
            Some((id, Phase::Running, Some(node), ip)) => {
                let hr = crate::netsvc::HttpReq {
                    method: method.to_string(),
                    url: format!("http://{ip}:{port}{path}"),
                    body: body.to_string(),
                };
                crate::netsvc::invoke(
                    &mut s,
                    id,
                    &node,
                    &hr,
                    "port-forward",
                    crate::state::Invoke::Waiter(tx),
                )
            }
            Some(_) => Err(format!("pod {name} is not running")),
            None => Err(format!("pod {name} not found")),
        }
    };
    let (code, text) = match started {
        Err(e) => (502, format!("{e}\n")),
        Ok(()) => rx
            .recv_timeout(Duration::from_secs(120))
            .unwrap_or((504, "pod did not answer in 120s\n".into())),
    };
    format!(
        "HTTP/1.1 {code} {}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\n\r\n{text}",
        reason(code),
        text.len()
    )
    .into_bytes()
}

/// (Pod 写的端口, 其中不是 HTTP 的端口和它们的协议)
type Ports = (Vec<u16>, Vec<(u16, &'static str)>);

fn prepare(req: &Req, st: &Shared, ns: &str, name: &str) -> Result<Ports, crate::api::Resp> {
    use crate::k8s_api::status_err;
    let ws = req
        .header("upgrade")
        .is_some_and(|u| u.eq_ignore_ascii_case("websocket"));
    let offered = req
        .headers_all("sec-websocket-protocol")
        .iter()
        .flat_map(|v| {
            v.split(',')
                .map(|p| p.trim().to_string())
                .collect::<Vec<_>>()
        })
        .any(|p| p == PROTOCOL);
    if !ws || !offered || req.header("sec-websocket-key").is_none() {
        return Err(status_err(
            400,
            "BadRequest",
            &format!("port-forward only supports WebSocket with the {PROTOCOL} subprotocol (kubectl 1.31 or newer)"),
        ));
    }
    let s = st.lock().unwrap();
    let t = s
        .find_pod(ns, name)
        .and_then(|id| s.tasks.get(&id))
        .ok_or_else(|| status_err(404, "NotFound", &format!("pods \"{name}\" not found")))?;
    if t.phase != Phase::Running {
        return Err(status_err(
            400,
            "BadRequest",
            &format!(
                "unable to forward ports to pod {name}: current phase is {:?}",
                t.phase
            ),
        ));
    }
    // 自己监听端口的镜像容器：它的 TCP containerPort（请求按 HTTP/1.1 拆开，转到容器监听的端口上）
    let mut ports = t.spec.ports.clone();
    if let Some(im) = &t.spec.image {
        ports.extend(im.ports.iter().filter(|p| !p.1).map(|p| p.0));
    }
    Ok((
        ports,
        t.spec
            .raw_ports
            .iter()
            .map(|(p, _)| (*p, t.spec.port_proto(*p)))
            .collect(),
    ))
}

pub fn serve<S: Read + Write>(
    stream: &mut S,
    req: &Req,
    st: &Shared,
    ns: &str,
    name: &str,
) -> std::io::Result<()> {
    let (ports, raw_ports) = match prepare(req, st, ns, name) {
        Ok(p) => p,
        Err(r) => return crate::api::write_resp(stream, &r),
    };
    let key = req.header("sec-websocket-key").unwrap_or("").to_string();
    write!(
        stream,
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\nSec-WebSocket-Protocol: {PROTOCOL}\r\n\r\n",
        accept_key(&key)
    )?;
    stream.flush()?;
    {
        let mut s = st.lock().unwrap();
        s.event(
            "control-plane",
            "api",
            "pod.portforward",
            &format!("{ns}/{name} ports {ports:?}"),
        );
    }
    let mut inbuf: Vec<u8> = Vec::new();
    let mut zin: Vec<u8> = Vec::new();
    let mut zin_used = 0usize;
    let mut zout = Zout { started: false };
    let mut streams: HashMap<u32, Stream> = HashMap::new();
    let send = |stream: &mut S, bytes: Vec<u8>| -> std::io::Result<()> {
        stream.write_all(&frame(2, &bytes))?;
        stream.flush()
    };
    loop {
        let (op, payload) = match crate::exec::read_frame(stream) {
            Ok(x) => x,
            Err(_) => return Ok(()),
        };
        match op {
            8 => {
                let _ = stream.write_all(&frame(8, &1000u16.to_be_bytes()));
                return Ok(());
            }
            9 => {
                send_pong(stream, &payload)?;
                continue;
            }
            0 | 1 | 2 => inbuf.extend_from_slice(&payload),
            _ => continue,
        }
        while let Some(f) = take_frame(&mut inbuf) {
            match f {
                Frame::Control {
                    ty: SYN_STREAM,
                    data,
                    ..
                } if data.len() >= 10 => {
                    let id = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) & 0x7fff_ffff;
                    zin.extend_from_slice(&data[10..]);
                    let all = match crate::inflate::zlib_partial(&zin, DICT) {
                        Ok(b) => b,
                        Err(e) => {
                            eprintln!("[portforward] header block: {e}");
                            return Ok(());
                        }
                    };
                    let Some((hdrs, used)) = all.get(zin_used..).and_then(parse_headers) else {
                        return Ok(());
                    };
                    zin_used += used;
                    let h = |k: &str| {
                        hdrs.iter()
                            .find(|(x, _)| x == k)
                            .map(|(_, v)| v.clone())
                            .unwrap_or_default()
                    };
                    let kind = if h("streamtype") == "error" {
                        Kind::Error
                    } else {
                        Kind::Data
                    };
                    let port: u16 = h("port").parse().unwrap_or(0);
                    let request = h("requestid");
                    let mut reply = id.to_be_bytes().to_vec();
                    reply.extend_from_slice(&zout.block(&[]));
                    send(stream, control(SYN_REPLY, 0, &reply))?;
                    let failed = kind == Kind::Data && !ports.contains(&port);
                    streams.insert(
                        id,
                        Stream {
                            kind: kind.clone(),
                            request: request.clone(),
                            port,
                            buf: Vec::new(),
                            failed,
                            raw: raw_ports.contains(&(port, "tcp")),
                            line: raw_ports.contains(&(port, "line")),
                            conn: crate::netsvc::new_conn(),
                        },
                    );
                    if failed {
                        let msg = format!(
                            "error forwarding port {port} to pod {name}: the pod does not serve port {port} (spec.ports: {ports:?})"
                        );
                        fail(stream, &streams, &request, id, &msg, &send)?;
                    }
                }
                Frame::Control { ty: PING, data, .. } => send(stream, control(PING, 0, &data))?,
                Frame::Control { ty: GOAWAY, .. } => return Ok(()),
                Frame::Control {
                    ty: RST_STREAM,
                    data,
                    ..
                } if data.len() >= 4 => {
                    let id = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) & 0x7fff_ffff;
                    streams.remove(&id);
                }
                Frame::Control { .. } => {}
                Frame::Data {
                    stream: id,
                    flags,
                    data,
                } => {
                    let Some(s) = streams.get_mut(&id) else {
                        continue;
                    };
                    if !data.is_empty() {
                        // 收了多少就还多少窗口（SPDY/3.1 的流量控制）
                        let mut w = id.to_be_bytes().to_vec();
                        w.extend_from_slice(&(data.len() as u32).to_be_bytes());
                        send(stream, control(WINDOW_UPDATE, 0, &w))?;
                        let mut w = 0u32.to_be_bytes().to_vec();
                        w.extend_from_slice(&(data.len() as u32).to_be_bytes());
                        send(stream, control(WINDOW_UPDATE, 0, &w))?;
                    }
                    if s.kind == Kind::Error || s.failed {
                        if flags & FLAG_FIN != 0 && s.kind == Kind::Data {
                            streams.remove(&id);
                        }
                        continue;
                    }
                    s.buf.extend_from_slice(&data);
                    let (port, request) = (s.port, s.request.clone());
                    if s.line {
                        // 收齐的每一行马上转给 Pod；FIN 时最后不带换行的那段也算一行
                        let fin = flags & FLAG_FIN != 0;
                        loop {
                            let Some(s) = streams.get_mut(&id) else { break };
                            let one = match s.buf.iter().position(|b| *b == b'\n') {
                                Some(k) => s.buf.drain(..=k).collect::<Vec<u8>>(),
                                None if fin && !s.buf.is_empty() => std::mem::take(&mut s.buf),
                                None => break,
                            };
                            let text = one
                                .strip_suffix(b"\n")
                                .map(|l| l.strip_suffix(b"\r").unwrap_or(l))
                                .unwrap_or(&one)
                                .to_vec();
                            let conn = s.conn;
                            let out = forward_raw(st, ns, name, port, "LINE", &text, conn);
                            for chunk in out.chunks(16 * 1024) {
                                send(stream, data_frame(id, 0, chunk))?;
                            }
                        }
                    } else if s.raw {
                        if s.buf.len() > 64 * 1024 {
                            s.failed = true;
                            let msg = format!(
                                "error forwarding port {port} to pod {name}: more than 64 KiB before the local connection closed its write side"
                            );
                            fail(stream, &streams, &request, id, &msg, &send)?;
                            continue;
                        }
                        if flags & FLAG_FIN == 0 {
                            continue;
                        }
                        let data = std::mem::take(&mut s.buf);
                        let out = forward_raw(st, ns, name, port, "TCP", &data, 0);
                        for chunk in out.chunks(16 * 1024) {
                            send(stream, data_frame(id, 0, chunk))?;
                        }
                    }
                    loop {
                        if streams.get(&id).is_some_and(|s| s.raw || s.line) {
                            break;
                        }
                        let Some(s) = streams.get_mut(&id) else { break };
                        match take_http(&mut s.buf) {
                            Ok(Some((m, p, b))) => {
                                let resp = forward(st, ns, name, port, &m, &p, &b);
                                for chunk in resp.chunks(16 * 1024) {
                                    send(stream, data_frame(id, 0, chunk))?;
                                }
                            }
                            Ok(None) => break,
                            Err(e) => {
                                s.failed = true;
                                let msg = format!(
                                    "error forwarding port {port} to pod {name}: {e}; AgentScript serving pods only take HTTP/1.1 requests"
                                );
                                fail(stream, &streams, &request, id, &msg, &send)?;
                                break;
                            }
                        }
                    }
                    if flags & FLAG_FIN != 0 {
                        // 本地连接关了写的一半：回 FIN，error 流也收尾
                        send(stream, data_frame(id, FLAG_FIN, &[]))?;
                        if let Some(e) = error_stream(&streams, &request) {
                            send(stream, data_frame(e, FLAG_FIN, &[]))?;
                        }
                        streams.retain(|_, s| s.request != request);
                    }
                }
            }
        }
    }
}

fn error_stream(streams: &HashMap<u32, Stream>, request: &str) -> Option<u32> {
    streams
        .iter()
        .find(|(_, s)| s.kind == Kind::Error && s.request == request)
        .map(|(id, _)| *id)
}

/// 在 error 流里报错并关掉这对流。
fn fail<S: Read + Write>(
    stream: &mut S,
    streams: &HashMap<u32, Stream>,
    request: &str,
    data_id: u32,
    msg: &str,
    send: &dyn Fn(&mut S, Vec<u8>) -> std::io::Result<()>,
) -> std::io::Result<()> {
    if let Some(e) = error_stream(streams, request) {
        send(stream, data_frame(e, FLAG_FIN, msg.as_bytes()))?;
    }
    send(stream, data_frame(data_id, FLAG_FIN, &[]))
}

fn send_pong<S: Write>(stream: &mut S, payload: &[u8]) -> std::io::Result<()> {
    stream.write_all(&frame(10, payload))?;
    stream.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip() {
        let mut b = control(SYN_REPLY, 0, &[0, 0, 0, 1]);
        b.extend(data_frame(3, FLAG_FIN, b"hi"));
        b.extend_from_slice(&[0x80]);
        assert_eq!(
            take_frame(&mut b),
            Some(Frame::Control {
                ty: SYN_REPLY,
                flags: 0,
                data: vec![0, 0, 0, 1]
            })
        );
        assert_eq!(
            take_frame(&mut b),
            Some(Frame::Data {
                stream: 3,
                flags: FLAG_FIN,
                data: b"hi".to_vec()
            })
        );
        assert_eq!(take_frame(&mut b), None);
        assert_eq!(b, vec![0x80]);
    }

    #[test]
    fn server_header_blocks_inflate() {
        let mut z = Zout { started: false };
        let mut all = z.block(&[("a", "1")]);
        all.extend(z.block(&[]));
        let out = crate::inflate::zlib_partial(&all, DICT).unwrap();
        let (h, used) = parse_headers(&out).unwrap();
        assert_eq!(h, vec![("a".to_string(), "1".to_string())]);
        assert_eq!(parse_headers(&out[used..]).unwrap().0, vec![]);
    }

    #[test]
    fn http_requests_are_split() {
        let mut b =
            b"GET /a HTTP/1.1\r\nHost: x\r\n\r\nPOST /b HTTP/1.1\r\nContent-Length: 3\r\n\r\nab"
                .to_vec();
        assert_eq!(
            take_http(&mut b).unwrap(),
            Some(("GET".into(), "/a".into(), String::new()))
        );
        assert_eq!(take_http(&mut b).unwrap(), None);
        b.push(b'c');
        assert_eq!(
            take_http(&mut b).unwrap(),
            Some(("POST".into(), "/b".into(), "abc".into()))
        );
        let mut ssh = b"SSH-2.0-OpenSSH\r\n".to_vec();
        assert!(take_http(&mut ssh).is_err());
    }
}
