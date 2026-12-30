//! 老的 SPDY/3.1 升级方式：`kubectl exec` / `attach` / `cp` / `port-forward`（kubectl 1.30 以前的默认，
//! 新的 kubectl 设 `KUBECTL_REMOTE_COMMAND_WEBSOCKETS=false` / `KUBECTL_PORT_FORWARD_WEBSOCKETS=false`
//! 时也用它，client-go 的 SPDY executor 等别的客户端一直用它）。
//!
//! 请求是 `POST …/exec?command=…`，带 `Connection: Upgrade`、`Upgrade: SPDY/3.1`、
//! `X-Stream-Protocol-Version: v4.channel.k8s.io`（几个版本，按喜好排序）。服务端回 101，之后连接上
//! 直接是 SPDY/3.1 帧：
//! - exec / attach：客户端按 `streamType` 开几条流（`error`、`stdin`、`stdout`、`stderr`、`resize`，
//!   要哪几条看查询串里的 `stdin` / `stdout` / `stderr` / `tty`），服务端对每条回 SYN_REPLY，
//!   全到齐了才开始；stdout / stderr 的输出是那条流上的 DATA，退出状态（v4 起是一个 `metav1.Status`）
//!   写在 error 流上，最后每条流发 FIN。stdin 流的 FIN 是输入结束，resize 流里是一行一个
//!   `{"Width":…,"Height":…}`。
//! - port-forward（`X-Stream-Protocol-Version: portforward.k8s.io`）：帧和 WebSocket 里套的 SPDY 一样。
//!
//! 做法：不重写一遍 exec / attach / port-forward 的会话逻辑，而是把连接包成一个“看起来像 WebSocket”
//! 的流（[`ExecWs`]、[`RawWs`]），交给 `exec.rs` / `portforward.rs` 原来的处理函数：
//! 它们写出来的 WebSocket 帧（`[通道号] + 数据`）在这里换成对应流上的 SPDY DATA，客户端的 SPDY 帧
//! 换成它们认得的 WebSocket 帧（stdin 的 FIN 换成 v5 的关闭流消息）。握手的 101 回答也在这里换掉：
//! 原来的函数回 WebSocket 的 101，这里改成 SPDY 的 101；回的是错误（400、404）时原样送出。
use crate::api::Req;
use crate::portforward::{
    control, data_frame, parse_headers, take_frame, Frame, Zout, DICT, FLAG_FIN, GOAWAY, PING,
    RST_STREAM, SYN_REPLY, SYN_STREAM, WINDOW_UPDATE,
};
use crate::Shared;
use std::collections::VecDeque;
use std::io::{ErrorKind, Read, Write};

/// 客户端要的是 SPDY/3.1 升级吗？
pub fn is_spdy(req: &Req) -> bool {
    req.header("upgrade")
        .is_some_and(|u| u.trim().eq_ignore_ascii_case("SPDY/3.1"))
}

/// 客户端在 `X-Stream-Protocol-Version` 里给的协议（可能是几个头，也可能一个头里逗号分开）。
fn offered(req: &Req) -> Vec<String> {
    req.headers_all("x-stream-protocol-version")
        .iter()
        .flat_map(|v| v.split(','))
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
        .collect()
}

/// 选一个 exec / attach 的协议：v5、v4（v4 起 error 流里是 Status，退出码在里面）。
fn pick_channel_protocol(req: &Req) -> Option<&'static str> {
    let o = offered(req);
    ["v5.channel.k8s.io", "v4.channel.k8s.io"]
        .into_iter()
        .find(|p| o.iter().any(|x| x == p))
}

/// 换成原来的处理函数认得的 WebSocket 升级请求。
fn as_websocket(req: &Req, proto: &str) -> Req {
    let mut r = req.clone();
    r.headers.retain(|(k, _)| {
        !matches!(
            k.as_str(),
            "upgrade" | "connection" | "sec-websocket-key" | "sec-websocket-protocol"
        )
    });
    r.headers.push(("upgrade".into(), "websocket".into()));
    r.headers.push(("connection".into(), "Upgrade".into()));
    r.headers
        .push(("sec-websocket-key".into(), "c3BkeS1zaGltLWtleQ==".into()));
    r.headers
        .push(("sec-websocket-protocol".into(), proto.into()));
    r
}

fn bad_request<S: Write>(stream: &mut S, msg: &str) -> std::io::Result<()> {
    crate::api::write_resp(stream, &crate::k8s_api::status_err(400, "BadRequest", msg))
}

/// SPDY 的 `kubectl exec`（含 `kubectl cp`，它是 exec 跑 `tar`）。
pub fn serve_exec<S: Read + Write>(
    stream: &mut S,
    req: &Req,
    st: &Shared,
    ns: &str,
    name: &str,
) -> std::io::Result<()> {
    let Some(proto) = pick_channel_protocol(req) else {
        return bad_request(
            stream,
            "unsupported X-Stream-Protocol-Version (want v5.channel.k8s.io or v4.channel.k8s.io)",
        );
    };
    let ws = as_websocket(req, proto);
    let mut shim = ExecWs::new(stream, req, proto);
    let r = crate::exec::serve(&mut shim, &ws, st, ns, name);
    shim.close();
    r
}

/// SPDY 的 `kubectl attach`。
pub fn serve_attach<S: Read + Write>(
    stream: &mut S,
    req: &Req,
    st: &Shared,
    ns: &str,
    name: &str,
) -> std::io::Result<()> {
    let Some(proto) = pick_channel_protocol(req) else {
        return bad_request(
            stream,
            "unsupported X-Stream-Protocol-Version (want v5.channel.k8s.io or v4.channel.k8s.io)",
        );
    };
    let ws = as_websocket(req, proto);
    let mut shim = ExecWs::new(stream, req, proto);
    let r = crate::exec::serve_attach(&mut shim, &ws, st, ns, name);
    shim.close();
    r
}

/// SPDY 的 `kubectl port-forward`。
pub fn serve_portforward<S: Read + Write>(
    stream: &mut S,
    req: &Req,
    st: &Shared,
    ns: &str,
    name: &str,
) -> std::io::Result<()> {
    if !offered(req).iter().any(|p| p == "portforward.k8s.io") {
        return bad_request(
            stream,
            "unsupported X-Stream-Protocol-Version (want portforward.k8s.io)",
        );
    }
    let ws = as_websocket(req, crate::portforward::PROTOCOL);
    let mut shim = RawWs {
        inner: stream,
        mode: Mode::Http,
        head: Vec::new(),
        wbuf: Vec::new(),
        rq: VecDeque::new(),
        proto: "portforward.k8s.io",
    };
    crate::portforward::serve(&mut shim, &ws, st, ns, name)
}

#[derive(PartialEq, Clone, Copy)]
enum Mode {
    /// 还在等原来的函数写出 HTTP 回答
    Http,
    /// 握手过了，WebSocket 帧和 SPDY 帧互相换
    Spdy,
    /// HTTP 错误已经原样送出，或会话结束了
    Done,
}

/// 服务端写出的一个 WebSocket 帧（不带掩码）：(opcode, payload, 用掉的字节数)。
fn server_frame(b: &[u8]) -> Option<(u8, Vec<u8>, usize)> {
    if b.len() < 2 {
        return None;
    }
    let op = b[0] & 0x0f;
    let mut n = (b[1] & 0x7f) as usize;
    let mut at = 2;
    if n == 126 {
        n = u16::from_be_bytes([*b.get(2)?, *b.get(3)?]) as usize;
        at = 4;
    } else if n == 127 {
        let mut x = [0u8; 8];
        x.copy_from_slice(b.get(2..10)?);
        n = u64::from_be_bytes(x) as usize;
        at = 10;
    }
    let p = b.get(at..at + n)?.to_vec();
    Some((op, p, at + n))
}

/// 客户端方向的 WebSocket 帧（不带掩码，`exec.rs` 的读帧函数两种都认）。
fn client_frame(op: u8, payload: &[u8]) -> Vec<u8> {
    crate::exec::frame(op, payload)
}

/// SPDY 的 101 回答。
fn switching(proto: &str) -> String {
    format!(
        "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: SPDY/3.1\r\nX-Stream-Protocol-Version: {proto}\r\n\r\n"
    )
}

/// 原来的函数写出的 HTTP 头：是 101 就换成 SPDY 的 101（返回 true），否则原样送出（返回 false）。
fn rewrite_head<S: Write>(inner: &mut S, head: &[u8], proto: &str) -> std::io::Result<bool> {
    if head.starts_with(b"HTTP/1.1 101") {
        inner.write_all(switching(proto).as_bytes())?;
        inner.flush()?;
        Ok(true)
    } else {
        inner.write_all(head)?;
        Ok(false)
    }
}

// ------------------------------------------------------------------ port-forward：WebSocket 里的 SPDY 字节原样进出

/// port-forward 的 WebSocket 隧道里本来就是 SPDY 帧：读到的原始字节包成二进制消息，写出的二进制消息拆开。
pub struct RawWs<'a, S> {
    inner: &'a mut S,
    mode: Mode,
    head: Vec<u8>,
    wbuf: Vec<u8>,
    rq: VecDeque<u8>,
    proto: &'static str,
}

impl<S: Read + Write> Read for RawWs<'_, S> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.mode == Mode::Done && self.rq.is_empty() {
            return Ok(0);
        }
        while self.rq.is_empty() {
            let mut tmp = [0u8; 16 * 1024];
            match self.inner.read(&mut tmp) {
                Ok(0) => return Ok(0),
                Ok(n) => self.rq.extend(client_frame(2, &tmp[..n])),
                // port-forward 的连接可以空闲很久：读超时不算断开
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
                Err(e) => return Err(e),
            }
        }
        let n = buf.len().min(self.rq.len());
        for (i, b) in self.rq.drain(..n).enumerate() {
            buf[i] = b;
        }
        Ok(n)
    }
}

impl<S: Read + Write> Write for RawWs<'_, S> {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        match self.mode {
            Mode::Done => {}
            Mode::Http => {
                self.head.extend_from_slice(b);
                if let Some(end) = self.head.windows(4).position(|w| w == b"\r\n\r\n") {
                    let rest = self.head.split_off(end + 4);
                    let head = std::mem::take(&mut self.head);
                    if rewrite_head(self.inner, &head, self.proto)? {
                        self.mode = Mode::Spdy;
                        self.wbuf = rest;
                        self.drain()?;
                    } else {
                        self.inner.write_all(&rest)?;
                        self.mode = Mode::Done;
                    }
                }
            }
            Mode::Spdy => {
                self.wbuf.extend_from_slice(b);
                self.drain()?;
            }
        }
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

impl<S: Read + Write> RawWs<'_, S> {
    fn drain(&mut self) -> std::io::Result<()> {
        while let Some((op, p, used)) = server_frame(&self.wbuf) {
            self.wbuf.drain(..used);
            match op {
                0..=2 => self.inner.write_all(&p)?,
                8 => self.mode = Mode::Done,
                _ => {}
            }
        }
        Ok(())
    }
}

// ------------------------------------------------------------------ exec / attach：通道换成流

/// 各条流的 SPDY 流号（客户端开的，奇数）。
#[derive(Default, Debug)]
struct Streams {
    error: Option<u32>,
    stdin: Option<u32>,
    stdout: Option<u32>,
    stderr: Option<u32>,
    resize: Option<u32>,
}

pub struct ExecWs<'a, S> {
    inner: &'a mut S,
    mode: Mode,
    proto: &'static str,
    head: Vec<u8>,
    wbuf: Vec<u8>,
    /// 交给原来函数读的（客户端方向的 WebSocket 帧）
    rq: VecDeque<u8>,
    /// 还没拆完的 SPDY 字节
    sbuf: Vec<u8>,
    zin: Vec<u8>,
    zin_used: usize,
    zout: Zout,
    streams: Streams,
    /// 查询串要的流
    want: (bool, bool, bool, bool),
    /// 已经发过 FIN 的
    closed: bool,
    resize_buf: Vec<u8>,
}

impl<'a, S: Read + Write> ExecWs<'a, S> {
    fn new(inner: &'a mut S, req: &Req, proto: &'static str) -> ExecWs<'a, S> {
        let q = |k: &str| req.query.get(k).is_some_and(|v| v == "true" || v == "1");
        let tty = q("tty");
        ExecWs {
            inner,
            mode: Mode::Http,
            proto,
            head: Vec::new(),
            wbuf: Vec::new(),
            rq: VecDeque::new(),
            sbuf: Vec::new(),
            zin: Vec::new(),
            zin_used: 0,
            zout: Zout { started: false },
            streams: Streams::default(),
            // stdin、stdout、stderr（终端时没有）、resize（只有终端）
            want: (q("stdin"), q("stdout"), q("stderr") && !tty, tty),
            closed: false,
            resize_buf: Vec::new(),
        }
    }

    fn all_streams(&self) -> bool {
        let s = &self.streams;
        s.error.is_some()
            && (!self.want.0 || s.stdin.is_some())
            && (!self.want.1 || s.stdout.is_some())
            && (!self.want.2 || s.stderr.is_some())
            && (!self.want.3 || s.resize.is_some())
    }

    /// 握手以后先等客户端把要的流都开好（最多 30 秒，和 Kubernetes 的 streamCreationTimeout 一样）。
    fn await_streams(&mut self) -> std::io::Result<()> {
        let t0 = std::time::Instant::now();
        while !self.all_streams() {
            if t0.elapsed() > std::time::Duration::from_secs(30) {
                return Err(std::io::Error::other(
                    "timed out waiting for the client to create streams",
                ));
            }
            let mut tmp = [0u8; 16 * 1024];
            match self.inner.read(&mut tmp) {
                Ok(0) => return Err(ErrorKind::UnexpectedEof.into()),
                Ok(n) => {
                    self.sbuf.extend_from_slice(&tmp[..n]);
                    if !self.pump()? {
                        return Err(ErrorKind::UnexpectedEof.into());
                    }
                }
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// 拆 sbuf 里完整的 SPDY 帧：控制帧就地处理，数据帧换成 WebSocket 帧放进 rq。false：客户端走了。
    fn pump(&mut self) -> std::io::Result<bool> {
        while let Some(f) = take_frame(&mut self.sbuf) {
            match f {
                Frame::Control {
                    ty: SYN_STREAM,
                    data,
                    ..
                } if data.len() >= 10 => {
                    let id = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) & 0x7fff_ffff;
                    self.zin.extend_from_slice(&data[10..]);
                    let all = crate::inflate::zlib_partial(&self.zin, DICT)
                        .map_err(std::io::Error::other)?;
                    let (hdrs, used) = all
                        .get(self.zin_used..)
                        .and_then(parse_headers)
                        .ok_or_else(|| std::io::Error::other("bad SPDY header block"))?;
                    self.zin_used += used;
                    let ty = hdrs
                        .iter()
                        .find(|(k, _)| k == "streamtype")
                        .map(|(_, v)| v.as_str())
                        .unwrap_or("");
                    match ty {
                        "error" => self.streams.error = Some(id),
                        "stdin" => self.streams.stdin = Some(id),
                        "stdout" => self.streams.stdout = Some(id),
                        "stderr" => self.streams.stderr = Some(id),
                        "resize" => self.streams.resize = Some(id),
                        _ => {}
                    }
                    let mut reply = id.to_be_bytes().to_vec();
                    reply.extend_from_slice(&self.zout.block(&[]));
                    self.inner.write_all(&control(SYN_REPLY, 0, &reply))?;
                    self.inner.flush()?;
                }
                Frame::Control { ty: PING, data, .. } => {
                    self.inner.write_all(&control(PING, 0, &data))?;
                    self.inner.flush()?;
                }
                Frame::Control { ty: GOAWAY, .. } => return Ok(false),
                Frame::Control {
                    ty: RST_STREAM,
                    data,
                    ..
                } if data.len() >= 4 => {
                    let id = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) & 0x7fff_ffff;
                    // 客户端把 error 或 stdout 流重置了：当成断开
                    if Some(id) == self.streams.error || Some(id) == self.streams.stdout {
                        return Ok(false);
                    }
                }
                Frame::Control { .. } => {}
                Frame::Data {
                    stream: id,
                    flags,
                    data,
                } => {
                    if !data.is_empty() {
                        // 收了多少就还多少窗口（流和整个会话各一次）
                        for sid in [id, 0] {
                            let mut w = sid.to_be_bytes().to_vec();
                            w.extend_from_slice(&(data.len() as u32).to_be_bytes());
                            self.inner.write_all(&control(WINDOW_UPDATE, 0, &w))?;
                        }
                    }
                    if Some(id) == self.streams.stdin {
                        if !data.is_empty() {
                            let mut p = vec![0u8];
                            p.extend_from_slice(&data);
                            self.rq.extend(client_frame(2, &p));
                        }
                        if flags & FLAG_FIN != 0 {
                            // 输入结束：v5 的关闭流消息
                            self.rq.extend(client_frame(2, &[255, 0]));
                        }
                    } else if Some(id) == self.streams.resize {
                        // 一行一个 JSON
                        self.resize_buf.extend_from_slice(&data);
                        while let Some(nl) = self.resize_buf.iter().position(|b| *b == b'\n') {
                            let line: Vec<u8> = self.resize_buf.drain(..=nl).collect();
                            let mut p = vec![4u8];
                            p.extend_from_slice(line.trim_ascii());
                            self.rq.extend(client_frame(2, &p));
                        }
                    }
                }
            }
        }
        Ok(true)
    }

    /// 服务端写出的 WebSocket 帧换成流上的 DATA。
    fn drain(&mut self) -> std::io::Result<()> {
        while let Some((op, p, used)) = server_frame(&self.wbuf) {
            self.wbuf.drain(..used);
            match op {
                1 | 2 => {
                    let Some((c, data)) = p.split_first() else {
                        continue;
                    };
                    let target = match c {
                        1 => self.streams.stdout,
                        2 => self.streams.stderr.or(self.streams.stdout),
                        3 => self.streams.error,
                        _ => None,
                    };
                    if let Some(id) = target {
                        for chunk in data.chunks(32 * 1024) {
                            self.inner.write_all(&data_frame(id, 0, chunk))?;
                        }
                    }
                }
                8 => {
                    self.fin()?;
                    self.mode = Mode::Done;
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// 服务端这一侧的流都发 FIN（stdout、stderr、error：客户端读到 EOF 才算结束）。
    fn fin(&mut self) -> std::io::Result<()> {
        if self.closed {
            return Ok(());
        }
        self.closed = true;
        let s = &self.streams;
        for id in [s.stdout, s.stderr, s.error, s.resize, s.stdin]
            .into_iter()
            .flatten()
        {
            self.inner.write_all(&data_frame(id, FLAG_FIN, &[]))?;
        }
        self.inner.flush()
    }

    /// 会话函数返回以后：还没收尾的（客户端先走了）也发 FIN。
    fn close(&mut self) {
        if self.mode == Mode::Spdy {
            let _ = self.fin();
        }
    }
}

impl<S: Read + Write> Read for ExecWs<'_, S> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.rq.is_empty() {
            if self.mode == Mode::Done {
                // 会话收尾时原来的函数在等客户端回关闭帧：直接给它一个
                if self.closed {
                    self.rq.extend(client_frame(8, &1000u16.to_be_bytes()));
                } else {
                    return Ok(0);
                }
            } else {
                // 只来了控制帧（PING、WINDOW_UPDATE……）时接着读；套接字的读超时照样报给原来的函数
                while self.rq.is_empty() {
                    let mut tmp = [0u8; 16 * 1024];
                    let n = self.inner.read(&mut tmp)?;
                    if n == 0 {
                        return Ok(0);
                    }
                    self.sbuf.extend_from_slice(&tmp[..n]);
                    if !self.pump()? {
                        return Ok(0);
                    }
                }
            }
        }
        let n = buf.len().min(self.rq.len());
        for (i, b) in self.rq.drain(..n).enumerate() {
            buf[i] = b;
        }
        Ok(n)
    }
}

impl<S: Read + Write> Write for ExecWs<'_, S> {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        match self.mode {
            Mode::Done => {}
            Mode::Http => {
                self.head.extend_from_slice(b);
                if let Some(end) = self.head.windows(4).position(|w| w == b"\r\n\r\n") {
                    let rest = self.head.split_off(end + 4);
                    let head = std::mem::take(&mut self.head);
                    if rewrite_head(self.inner, &head, self.proto)? {
                        self.mode = Mode::Spdy;
                        self.await_streams()?;
                        self.wbuf = rest;
                        self.drain()?;
                    } else {
                        self.inner.write_all(&rest)?;
                        self.mode = Mode::Done;
                    }
                }
            }
            Mode::Spdy => {
                self.wbuf.extend_from_slice(b);
                self.drain()?;
            }
        }
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 客户端那一侧：压缩的头部块（这里用不压缩的 stored 块，带字典的 zlib 头）。
    struct Client {
        z: Zout,
    }

    impl Client {
        fn syn(&mut self, id: u32, ty: &str) -> Vec<u8> {
            let mut d = id.to_be_bytes().to_vec();
            d.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
            let mut blk = self.z.block(&[("streamtype", ty)]);
            if blk.starts_with(&[0x78, 0x01]) {
                // 声明字典（FDICT）：zlib 头 0x78 0xbb + 字典的 Adler-32
                blk.splice(0..2, [0x78, 0xbb, 0xe3, 0xc6, 0xa7, 0xc2]);
            }
            d.extend_from_slice(&blk);
            control(SYN_STREAM, 0, &d)
        }
    }

    struct Pipe {
        input: std::io::Cursor<Vec<u8>>,
        out: Vec<u8>,
    }
    impl Read for Pipe {
        fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
            self.input.read(b)
        }
    }
    impl Write for Pipe {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.out.extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn req(q: &[(&str, &str)]) -> Req {
        Req {
            method: "POST".into(),
            path: "/api/v1/namespaces/default/pods/p/exec".into(),
            query: q
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            body: String::new(),
            auth: None,
            user: None,
            accept: String::new(),
            ctype: String::new(),
            raw: vec![],
            target: String::new(),
            ha_token: None,
            headers: vec![
                ("upgrade".into(), "SPDY/3.1".into()),
                (
                    "x-stream-protocol-version".into(),
                    "v4.channel.k8s.io".into(),
                ),
                (
                    "x-stream-protocol-version".into(),
                    "v3.channel.k8s.io".into(),
                ),
            ],
        }
    }

    #[test]
    fn exec_channels_become_streams() {
        let r = req(&[("stdin", "true"), ("stdout", "true"), ("stderr", "true")]);
        assert!(is_spdy(&r));
        assert_eq!(pick_channel_protocol(&r), Some("v4.channel.k8s.io"));
        let mut c = Client {
            z: Zout { started: false },
        };
        let mut input = Vec::new();
        for (id, ty) in [(1, "error"), (3, "stdin"), (5, "stdout"), (7, "stderr")] {
            input.extend(c.syn(id, ty));
        }
        input.extend(data_frame(3, 0, b"hello\n"));
        input.extend(data_frame(3, FLAG_FIN, b""));
        let mut pipe = Pipe {
            input: std::io::Cursor::new(input),
            out: Vec::new(),
        };
        let mut shim = ExecWs::new(&mut pipe, &r, "v4.channel.k8s.io");
        shim.write_all(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\r\n")
            .unwrap();
        assert!(shim.all_streams());
        // stdin 读出来是通道 0 的帧，FIN 是关闭流消息
        let (op, p) = crate::exec::read_frame(&mut shim).unwrap();
        assert_eq!((op, p.as_slice()), (2, b"\0hello\n".as_slice()));
        let (_, p) = crate::exec::read_frame(&mut shim).unwrap();
        assert_eq!(p, vec![255, 0]);
        // 输出：stdout、stderr、状态
        shim.write_all(&crate::exec::chan(1, b"out")).unwrap();
        shim.write_all(&crate::exec::chan(2, b"err")).unwrap();
        shim.write_all(&crate::exec::chan(3, br#"{"status":"Success"}"#))
            .unwrap();
        shim.write_all(&crate::exec::frame(8, &[3, 232])).unwrap();
        // 收尾时读到一个关闭帧
        assert_eq!(crate::exec::read_frame(&mut shim).unwrap().0, 8);
        let out = std::mem::take(&mut pipe.out);
        let text = String::from_utf8_lossy(&out);
        assert!(text.starts_with("HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: SPDY/3.1\r\nX-Stream-Protocol-Version: v4.channel.k8s.io\r\n\r\n"));
        let mut rest = out[out.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4..].to_vec();
        let mut replies = 0;
        let mut data = Vec::new();
        let mut fins = 0;
        while let Some(f) = take_frame(&mut rest) {
            match f {
                Frame::Control { ty: SYN_REPLY, .. } => replies += 1,
                Frame::Data {
                    stream,
                    flags,
                    data: d,
                } => {
                    if flags & FLAG_FIN != 0 {
                        fins += 1;
                    } else {
                        data.push((stream, d));
                    }
                }
                _ => {}
            }
        }
        assert_eq!(replies, 4);
        assert_eq!(
            data,
            vec![
                (5, b"out".to_vec()),
                (7, b"err".to_vec()),
                (1, br#"{"status":"Success"}"#.to_vec())
            ]
        );
        assert_eq!(fins, 4);
    }

    #[test]
    fn errors_before_the_handshake_pass_through() {
        let r = req(&[("stdout", "true")]);
        let mut pipe = Pipe {
            input: std::io::Cursor::new(vec![]),
            out: Vec::new(),
        };
        let mut shim = ExecWs::new(&mut pipe, &r, "v4.channel.k8s.io");
        shim.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 2\r\n\r\n{}")
            .unwrap();
        assert_eq!(
            pipe.out,
            b"HTTP/1.1 404 Not Found\r\nContent-Length: 2\r\n\r\n{}".to_vec()
        );
    }
}
