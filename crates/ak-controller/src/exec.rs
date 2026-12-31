//! `kubectl exec`：WebSocket 子协议 `v5.channel.k8s.io` / `v4.channel.k8s.io`。
//!
//! Pod 是一段 AgentScript，不是容器里的进程，所以 exec 的命令也是一段 AgentScript：
//! 控制面在目标 Pod 所在的节点上起一个短命的伴随 Pod（同一个 ServiceAccount、环境变量、
//! 能力和卷），它的输出边跑边送到 stdout 通道（1，见 `stdio.rs`），失败原因放到 stderr 通道（2），
//! 最后在状态通道（3）报告成功或 `NonZeroExitCode`，然后删掉伴随 Pod。
//! `-i` 时：命令里用了 `stdin@` / `key@`（或者带了 `-t`）就把客户端的 stdin（通道 0）一行一行地交给它（交互式）；
//! 没用时先读完 stdin（v5 的关闭流消息为止），作为环境变量 `STDIN` 给命令。`-t` 时按终端处理：
//! 控制面回显、按行编辑（退格）、回车交出一行、Ctrl-D 结束输入、Ctrl-C 停下命令，输出写成 `\r\n`。
//! 客户端断开时伴随 Pod 被删掉（节点上的程序收到 CANCEL 停下）。
//!
//! 和 Kubernetes 不一样的地方：命令不在原 Pod 的进程里跑（看不到它内存里的变量），
//! 终端是控制面模拟的行编辑（没有真正的 pty，程序拿不到单个按键，终端大小被忽略）。
use crate::api::Req;
use crate::json::Obj;
use crate::state::Phase;
use crate::Shared;
use std::io::{Read, Write};
use std::time::{Duration, Instant};

const GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
/// 命令最长跑多久
const EXEC_TIMEOUT: Duration = Duration::from_secs(300);
/// stdin 最多读多少
const MAX_STDIN: usize = 4 << 20;

/// `/api/v1/namespaces/{ns}/pods/{name}/exec` → (ns, name)
pub fn parse(path: &str) -> Option<(String, String)> {
    parse_sub(path, "exec")
}

/// `/api/v1/namespaces/{ns}/pods/{name}/attach` → (ns, name)
pub fn parse_attach(path: &str) -> Option<(String, String)> {
    parse_sub(path, "attach")
}

fn parse_sub(path: &str, sub: &str) -> Option<(String, String)> {
    let p = path.trim_end_matches('/');
    let rest = p.strip_prefix("/api/v1/namespaces/")?;
    let segs: Vec<&str> = rest.split('/').collect();
    match segs.as_slice() {
        [ns, "pods", name, s] if *s == sub => Some((ns.to_string(), name.to_string())),
        _ => None,
    }
}

/// 查询串里重复出现的参数（`command=a&command=b`）。
fn query_all(target: &str, key: &str) -> Vec<String> {
    let Some((_, q)) = target.split_once('?') else {
        return Vec::new();
    };
    q.split('&')
        .filter_map(|kv| {
            let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
            (k == key).then(|| url_decode(v))
        })
        .collect()
}

fn url_decode(s: &str) -> String {
    crate::api::url_decode(s)
}

pub fn accept_key(key: &str) -> String {
    let d = ring::digest::digest(
        &ring::digest::SHA1_FOR_LEGACY_USE_ONLY,
        format!("{key}{GUID}").as_bytes(),
    );
    crate::json::b64_encode(d.as_ref())
}

/// 服务端发出的帧不加掩码。
pub fn frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
    let mut f = vec![0x80 | opcode];
    let n = payload.len();
    if n < 126 {
        f.push(n as u8);
    } else if n <= 0xffff {
        f.push(126);
        f.extend_from_slice(&(n as u16).to_be_bytes());
    } else {
        f.push(127);
        f.extend_from_slice(&(n as u64).to_be_bytes());
    }
    f.extend_from_slice(payload);
    f
}

pub(crate) fn chan(c: u8, data: &[u8]) -> Vec<u8> {
    let mut p = Vec::with_capacity(data.len() + 1);
    p.push(c);
    p.extend_from_slice(data);
    frame(2, &p)
}

/// 读一个客户端帧（客户端的帧都带掩码）：(opcode, payload)。
pub(crate) fn read_frame<S: Read>(s: &mut S) -> std::io::Result<(u8, Vec<u8>)> {
    let mut h = [0u8; 2];
    s.read_exact(&mut h)?;
    let op = h[0] & 0x0f;
    let masked = h[1] & 0x80 != 0;
    let mut n = (h[1] & 0x7f) as u64;
    if n == 126 {
        let mut b = [0u8; 2];
        s.read_exact(&mut b)?;
        n = u16::from_be_bytes(b) as u64;
    } else if n == 127 {
        let mut b = [0u8; 8];
        s.read_exact(&mut b)?;
        n = u64::from_be_bytes(b);
    }
    if n > (MAX_STDIN as u64) * 2 {
        return Err(std::io::Error::other("websocket frame too large"));
    }
    let mut mask = [0u8; 4];
    if masked {
        s.read_exact(&mut mask)?;
    }
    let mut p = vec![0u8; n as usize];
    s.read_exact(&mut p)?;
    if masked {
        for (i, b) in p.iter_mut().enumerate() {
            *b ^= mask[i % 4];
        }
    }
    Ok((op, p))
}

/// 读 stdin：通道 0 的数据，直到 v5 的关闭流消息（通道 255，内容 0）或客户端关闭连接。
#[cfg(test)]
fn read_stdin<S: Read + Write>(s: &mut S) -> std::io::Result<String> {
    read_stdin_bytes(s).map(|b| String::from_utf8_lossy(&b).into_owned())
}

fn read_stdin_bytes<S: Read + Write>(s: &mut S) -> std::io::Result<Vec<u8>> {
    let mut buf = Vec::new();
    loop {
        let (op, p) = read_frame(s)?;
        match op {
            8 => break,
            9 => {
                s.write_all(&frame(10, &p))?;
            }
            1 | 2 => match p.split_first() {
                Some((0, data)) => {
                    buf.extend_from_slice(data);
                    if buf.len() > MAX_STDIN {
                        return Err(std::io::Error::other("stdin too large"));
                    }
                }
                Some((255, rest)) if rest.first() == Some(&0) => break,
                _ => {}
            },
            _ => {}
        }
    }
    Ok(buf)
}

fn status_ok() -> String {
    r#"{"metadata":{},"status":"Success"}"#.to_string()
}

/// 非零退出码（kubectl 用它当自己的退出码，并打印 "command terminated with exit code N"）。
fn status_exit(msg: &str, code: i64) -> String {
    Obj::new()
        .raw("metadata", "{}")
        .s("status", "Failure")
        .s("message", msg)
        .s("reason", "NonZeroExitCode")
        .raw(
            "details",
            &format!(r#"{{"causes":[{{"reason":"ExitCode","message":"{code}"}}]}}"#),
        )
        .finish()
}

/// 握手之前的检查：返回 Err 时直接回 HTTP 错误。
fn prepare(
    req: &Req,
    st: &Shared,
    ns: &str,
    name: &str,
) -> Result<(String, Vec<String>), crate::api::Resp> {
    use crate::k8s_api::status_err;
    let upgrade = req
        .header("upgrade")
        .is_some_and(|u| u.eq_ignore_ascii_case("websocket"));
    if !upgrade || req.header("sec-websocket-key").is_none() {
        return Err(status_err(
            400,
            "BadRequest",
            "Upgrade request required (exec only supports WebSocket: v5.channel.k8s.io / v4.channel.k8s.io)",
        ));
    }
    let offered: Vec<String> = req
        .headers_all("sec-websocket-protocol")
        .iter()
        .flat_map(|v| v.split(','))
        .map(|p| p.trim().to_string())
        .collect();
    let proto = ["v5.channel.k8s.io", "v4.channel.k8s.io"]
        .into_iter()
        .find(|p| offered.iter().any(|o| o == p))
        .ok_or_else(|| {
            status_err(
                400,
                "BadRequest",
                "unsupported websocket subprotocol (want v5.channel.k8s.io or v4.channel.k8s.io)",
            )
        })?;
    let command = query_all(&req.target, "command");
    if command.is_empty() {
        return Err(status_err(
            400,
            "BadRequest",
            "you must specify at least 1 command",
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
                "cannot exec into a container in a {} pod; current phase is {:?}",
                if matches!(t.phase, Phase::Succeeded | Phase::Failed) {
                    "completed"
                } else {
                    "pending"
                },
                t.phase
            ),
        ));
    }
    Ok((proto.to_string(), command))
}

/// 在目标 Pod 的节点上起伴随 Pod。
pub(crate) fn start(
    st: &Shared,
    ns: &str,
    name: &str,
    src: &str,
    stdin: Option<&str>,
    interactive: bool,
) -> Result<u64, String> {
    start_env(st, ns, name, src, stdin, interactive, &[])
}

/// 同 [`start`]，另外加上（或覆盖）一些环境变量（shell 里 export 的变量）。
pub(crate) fn start_env(
    st: &Shared,
    ns: &str,
    name: &str,
    src: &str,
    stdin: Option<&str>,
    interactive: bool,
    env: &[(String, String)],
) -> Result<u64, String> {
    let mut s = st.lock().unwrap();
    let id = s.find_pod(ns, name).ok_or("pod is gone")?;
    let t = s.tasks.get(&id).ok_or("pod is gone")?;
    let node = t.node.clone().ok_or("pod has no node")?;
    let mut spec = (*t.spec).clone();
    spec.src = src.to_string();
    spec.ports.clear();
    spec.raw_ports.clear();
    spec.udp_ports.clear();
    spec.node = Some(node);
    spec.stdin = interactive;
    // 后写的同名变量覆盖前面的（和 Pod 规格里 env 覆盖 envFrom 一样）
    for (k, v) in env {
        spec.env.push(crate::state::EnvVar::Value {
            name: k.clone(),
            value: v.clone(),
        });
    }
    if let Some(input) = stdin {
        spec.env.push(crate::state::EnvVar::Value {
            name: "STDIN".into(),
            value: input.into(),
        });
    }
    let mut n = 0;
    let exec_name = loop {
        n += 1;
        let c = format!("{name}-exec-{n}");
        if s.find_pod(ns, &c).is_none() {
            break c;
        }
    };
    let meta = crate::state::Meta {
        name: exec_name,
        namespace: ns.into(),
        labels: vec![("ak.agent/exec-of".into(), name.into())],
        owner: Some(("Pod".into(), name.into())),
        ..Default::default()
    };
    let eid = s
        .create_pod(meta, spec)
        .map_err(|e| e.trim_start_matches("FORBIDDEN:").to_string())?;
    // 输出实时送上来
    crate::stdio::want_stream(&mut s, eid);
    let who = s.tasks[&id].node.clone().unwrap_or_default();
    s.event(
        &who,
        &format!("task:{id}"),
        "pod.exec",
        &format!("{ns}/{name}: exec as pod task {eid}"),
    );
    Ok(eid)
}

// ------------------------------------------------------------------ 会话：实时输出和输入

/// 读客户端帧时最多等多久（之后看一眼有没有新的输出）。经 `api::SOCK` 设在连接的套接字上。
const POLL: Duration = Duration::from_millis(40);

/// 从缓冲区里拆出一个完整的客户端帧：(opcode, payload, 用掉的字节数)。
fn parse_frame(b: &[u8]) -> Option<(u8, Vec<u8>, usize)> {
    if b.len() < 2 {
        return None;
    }
    let op = b[0] & 0x0f;
    let masked = b[1] & 0x80 != 0;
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
    let mut mask = [0u8; 4];
    if masked {
        mask.copy_from_slice(b.get(at..at + 4)?);
        at += 4;
    }
    let mut p = b.get(at..at + n)?.to_vec();
    if masked {
        for (i, x) in p.iter_mut().enumerate() {
            *x ^= mask[i % 4];
        }
    }
    Some((op, p, at + n))
}

/// 不阻塞地读客户端帧：套接字设了短的读超时，超时就返回空。Err 表示客户端断开了。
pub(crate) struct Frames {
    pub(crate) buf: Vec<u8>,
}

impl Frames {
    pub(crate) fn poll<S: Read>(&mut self, s: &mut S) -> std::io::Result<Vec<(u8, Vec<u8>)>> {
        let mut tmp = [0u8; 16 * 1024];
        match s.read(&mut tmp) {
            Ok(0) => return Err(std::io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => self.buf.extend_from_slice(&tmp[..n]),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(e) => return Err(e),
        }
        if self.buf.len() > MAX_STDIN * 2 {
            return Err(std::io::Error::other("websocket frame too large"));
        }
        let mut out = Vec::new();
        while let Some((op, p, used)) = parse_frame(&self.buf) {
            self.buf.drain(..used);
            out.push((op, p));
        }
        Ok(out)
    }
}

/// 套接字的读超时改短（会话里要一边等客户端一边送输出），会话结束时改回去。
pub(crate) struct ShortReads;

impl ShortReads {
    pub(crate) fn on() -> ShortReads {
        crate::api::SOCK.with(|c| {
            if let Some(t) = c.borrow().as_ref() {
                let _ = t.set_read_timeout(Some(POLL));
            }
        });
        ShortReads
    }
}

impl Drop for ShortReads {
    fn drop(&mut self) {
        crate::api::SOCK.with(|c| {
            if let Some(t) = c.borrow().as_ref() {
                let _ = t.set_read_timeout(Some(Duration::from_secs(30)));
            }
        });
    }
}

/// 一次 exec / attach 会话怎么处理。
struct Session {
    /// 把客户端的 stdin（通道 0）送给 Pod
    stdin: bool,
    /// 终端：回显、按行编辑、Ctrl-C / Ctrl-D，输出的 `\n` 写成 `\r\n`
    tty: bool,
    /// 客户端断开或按 Ctrl-C 时删掉 Pod（exec 的伴随 Pod）
    owned: bool,
    /// 最长跑多久（None 不限，attach 服务型 Pod 时）
    timeout: Option<Duration>,
}

/// 会话怎么结束的。
enum End {
    /// Pod 跑完了：(成功, 原因)
    Done(bool, String),
    /// 客户端断开了
    Gone,
}

/// 终端跟着程序走：程序设的模式（`tty!`），以及程序在 `key@` 等按键时临时按原始模式送
/// （已经敲进行里的字直接交给它）。
pub(crate) fn sync_pty(st: &Shared, id: u64, pty: &mut crate::pty::Pty) {
    let mut s = st.lock().unwrap();
    let t = crate::stdio::tty(&s, id);
    let key = crate::stdio::wants_key(&s, id);
    pty.raw = t.raw || key;
    pty.noecho = !t.echo || key;
    if key && !pty.pending().is_empty() {
        let p = pty.take_pending();
        crate::stdio::push(&mut s, id, p.as_bytes());
    }
}

/// 通道 4 的终端大小：`{"Width":120,"Height":40}`。
pub(crate) fn parse_resize(data: &[u8]) -> Option<(u16, u16)> {
    let j = crate::json::Json::parse(std::str::from_utf8(data).ok()?).ok()?;
    let w = j.get("Width").and_then(crate::json::Json::u64)?;
    let h = j.get("Height").and_then(crate::json::Json::u64)?;
    Some((w.min(1000) as u16, h.min(1000) as u16))
}

/// 边送 Pod 的输出（通道 1）边把客户端的输入交给 Pod，直到 Pod 跑完或者客户端断开。
fn session<S: Read + Write>(
    stream: &mut S,
    st: &Shared,
    id: u64,
    opt: &Session,
) -> std::io::Result<End> {
    let _short = ShortReads::on();
    let started = Instant::now();
    let mut frames = Frames { buf: Vec::new() };
    let mut sent = 0usize;
    let mut pty = crate::pty::Pty::new();
    let mut last_ping = Instant::now();
    let kill = |why: &str| {
        let mut s = st.lock().unwrap();
        s.event("control-plane", &format!("task:{id}"), "pod.exec", why);
        s.delete_pod(id);
    };
    loop {
        // 客户端发来的
        let got = match frames.poll(stream) {
            Ok(f) => f,
            Err(_) => {
                if opt.owned {
                    kill("client disconnected; exec pod removed");
                }
                return Ok(End::Gone);
            }
        };
        let mut echo = Vec::new();
        for (op, p) in got {
            match op {
                8 => {
                    if opt.owned {
                        kill("client closed the session; exec pod removed");
                    }
                    let _ = stream.write_all(&frame(8, &1000u16.to_be_bytes()));
                    return Ok(End::Gone);
                }
                9 => stream.write_all(&frame(10, &p))?,
                1 | 2 => match p.split_first() {
                    Some((0, data)) if opt.stdin => {
                        if !opt.tty {
                            crate::stdio::push(&mut st.lock().unwrap(), id, data);
                            continue;
                        }
                        // 终端：模式跟着程序的 tty! 走；普通模式在这里按行编辑，原始模式按键原样交过去
                        sync_pty(st, id, &mut pty);
                        for ev in pty.feed(data, &mut echo) {
                            match ev {
                                crate::pty::Ev::Line(l) => {
                                    let mut l = l.into_bytes();
                                    l.push(b'\n');
                                    crate::stdio::push(&mut st.lock().unwrap(), id, &l);
                                }
                                crate::pty::Ev::Raw(b) => {
                                    crate::stdio::push(&mut st.lock().unwrap(), id, &b)
                                }
                                crate::pty::Ev::Intr if opt.owned => {
                                    stream.write_all(&chan(1, &echo))?;
                                    kill("interrupted (Ctrl-C); exec pod removed");
                                    return Ok(End::Done(false, "interrupted".into()));
                                }
                                // 没有 shell 就没有作业控制：Ctrl-Z 不起作用
                                crate::pty::Ev::Intr | crate::pty::Ev::Susp => {}
                                crate::pty::Ev::Eof => {
                                    crate::stdio::close(&mut st.lock().unwrap(), id)
                                }
                            }
                        }
                    }
                    // v5：客户端关了 stdin
                    Some((255, rest)) if rest.first() == Some(&0) && opt.stdin => {
                        crate::stdio::close(&mut st.lock().unwrap(), id)
                    }
                    // 通道 4：终端大小，程序用 tty@ 读
                    Some((4, data)) => {
                        if let Some((w, h)) = parse_resize(data) {
                            pty.cols = w;
                            pty.rows = h;
                            crate::stdio::resize(&mut st.lock().unwrap(), id, w, h);
                        }
                    }
                    _ => {}
                },
                _ => {}
            }
        }
        if !echo.is_empty() {
            stream.write_all(&chan(1, &echo))?;
        }
        if opt.tty && opt.stdin {
            sync_pty(st, id, &mut pty);
        }
        // Pod 的新输出
        let r = crate::stdio::read_out(&st.lock().unwrap(), id, sent);
        let Some((text, done, ok, why)) = r else {
            return Ok(End::Done(false, "pod was deleted".into()));
        };
        if !text.is_empty() {
            sent += text.len();
            let bytes = if opt.tty {
                pty.raw = crate::stdio::tty(&st.lock().unwrap(), id).raw;
                pty.after_output(&text);
                pty.output(&text)
            } else {
                text.into_bytes()
            };
            for c in bytes.chunks(32 * 1024) {
                stream.write_all(&chan(1, c))?;
            }
        }
        stream.flush()?;
        if done {
            // 输出没以换行结尾时补一个，免得和 shell 提示符挤在一行
            let last = crate::stdio::read_out(&st.lock().unwrap(), id, 0)
                .map(|(all, ..)| all.ends_with('\n') || all.is_empty())
                .unwrap_or(true);
            if !last {
                stream.write_all(&chan(1, if opt.tty { b"\r\n" } else { b"\n" }))?;
            }
            return Ok(End::Done(ok, why));
        }
        if opt.timeout.is_some_and(|t| started.elapsed() > t) {
            if opt.owned {
                kill("exec timed out; exec pod removed");
            }
            return Ok(End::Done(false, "exec timed out".into()));
        }
        if last_ping.elapsed() > Duration::from_secs(15) {
            stream.write_all(&frame(9, b""))?;
            last_ping = Instant::now();
        }
    }
}

/// 会话结束：失败原因（通道 2，终端时放通道 1）、状态（通道 3）、关闭帧。
pub(crate) fn finish<S: Read + Write>(
    stream: &mut S,
    ok: bool,
    why: &str,
    tty: bool,
) -> std::io::Result<()> {
    finish_code(stream, if ok { 0 } else { 1 }, why, tty)
}

/// 会话结束：失败时先送原因（`why` 为空就不送），再送带退出码的状态，然后关闭。
pub(crate) fn finish_code<S: Read + Write>(
    stream: &mut S,
    code: i64,
    why: &str,
    tty: bool,
) -> std::io::Result<()> {
    let ok = code == 0;
    if !ok && !why.is_empty() {
        if tty {
            stream.write_all(&chan(1, format!("{why}\r\n").as_bytes()))?;
        } else {
            stream.write_all(&chan(2, format!("{why}\n").as_bytes()))?;
        }
    }
    let status = if ok {
        status_ok()
    } else {
        status_exit(why, code)
    };
    stream.write_all(&chan(3, status.as_bytes()))?;
    stream.write_all(&frame(8, &1000u16.to_be_bytes()))?;
    stream.flush()?;
    // 等客户端回关闭帧（最多读几个帧），然后断开
    for _ in 0..4 {
        match read_frame(stream) {
            Ok((8, _)) | Err(_) => break,
            _ => {}
        }
    }
    Ok(())
}

fn query_flag(req: &Req, k: &str) -> bool {
    req.query.get(k).is_some_and(|v| v == "true" || v == "1")
}

/// `kubectl exec`：起伴随 Pod，输出实时送到 stdout 通道。命令里用了 `stdin@` 时 stdin 一行一行地送给它
/// （交互式，`-it` 时按终端处理）；没用时照旧先读完 stdin，作为环境变量 `STDIN` 给命令。
pub fn serve<S: Read + Write>(
    stream: &mut S,
    req: &Req,
    st: &Shared,
    ns: &str,
    name: &str,
) -> std::io::Result<()> {
    let (proto, command) = match prepare(req, st, ns, name) {
        Ok(x) => x,
        Err(r) => return crate::api::write_resp(stream, &r),
    };
    let key = req.header("sec-websocket-key").unwrap_or("").to_string();
    write!(
        stream,
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\nSec-WebSocket-Protocol: {proto}\r\n\r\n",
        accept_key(&key)
    )?;
    stream.flush()?;
    let want_stdin = query_flag(req, "stdin");
    let tty = query_flag(req, "tty");
    // kubectl exec -it POD -- sh：控制面上的交互式 shell（见 shell.rs）
    if command.len() == 1
        && crate::shell::SHELLS.contains(&command[0].as_str())
        && (tty || want_stdin)
    {
        return crate::shell::run(stream, st, ns, name, tty, want_stdin);
    }
    // kubectl exec POD -- sh -c '命令' / sh 文件：控制面上的 shell 跑这个脚本
    if command.len() > 1 && crate::shell::SHELLS.contains(&command[0].as_str()) {
        return crate::shell::run_args(stream, st, ns, name, tty, want_stdin, &command[1..]);
    }
    if command.first().map(String::as_str) == Some("tar") {
        // kubectl cp：在 Pod 的卷上打包 / 解包
        let stdin = if want_stdin {
            Some(read_stdin_bytes(stream)?)
        } else {
            None
        };
        let (ok, out, why) = match tar_cmd(st, ns, name, &command, stdin.as_deref()) {
            Ok(out) => (true, out, String::new()),
            Err(e) => (false, Vec::new(), e),
        };
        for chunk in out.chunks(32 * 1024) {
            stream.write_all(&chan(1, chunk))?;
        }
        return finish(stream, ok, &why, false);
    }
    let src = command.join(" ");
    // 交互式：命令自己用 stdin@ 一行一行地读、用 key@ 逐键读；-t 时终端总是交互的
    let interactive = want_stdin && (tty || src.contains("stdin@") || src.contains("key@"));
    let input = if want_stdin && !interactive {
        Some(String::from_utf8_lossy(&read_stdin_bytes(stream)?).into_owned())
    } else {
        None
    };
    let id = match start(st, ns, name, &src, input.as_deref(), interactive) {
        Ok(id) => id,
        Err(e) => return finish(stream, false, &e, tty),
    };
    let end = session(
        stream,
        st,
        id,
        &Session {
            stdin: interactive,
            tty,
            owned: true,
            timeout: Some(EXEC_TIMEOUT),
        },
    );
    let end = match end {
        Ok(e) => e,
        Err(e) => {
            st.lock().unwrap().delete_pod(id);
            return Err(e);
        }
    };
    st.lock().unwrap().delete_pod(id);
    match end {
        End::Gone => Ok(()),
        // Ctrl-C：和 shell 里一样退出码 130
        End::Done(_, why) if why == "interrupted" => finish_code(stream, 130, "", tty),
        End::Done(ok, why) => finish(stream, ok, &why, tty),
    }
}

// ------------------------------------------------------------------ kubectl attach

/// `kubectl attach`：同样的 WebSocket 子协议。控制面让节点把 Pod 的输出实时送上来（`STREAM`），
/// 从 Pod 开始跑以来的输出先送一遍，之后来一段送一段，Pod 跑完时在状态通道报告退出情况；
/// 服务型 Pod 不会结束，连接一直保持到客户端断开。`-i` 时客户端的输入交给 Pod 的 `stdin@`
/// （Pod 规格要写 `stdin: true`，否则输入被丢掉），`-t` 时按终端处理。客户端断开不影响 Pod。
pub fn serve_attach<S: Read + Write>(
    stream: &mut S,
    req: &Req,
    st: &Shared,
    ns: &str,
    name: &str,
) -> std::io::Result<()> {
    use crate::k8s_api::status_err;
    let upgrade = req
        .header("upgrade")
        .is_some_and(|u| u.eq_ignore_ascii_case("websocket"));
    let offered: Vec<String> = req
        .headers_all("sec-websocket-protocol")
        .iter()
        .flat_map(|v| v.split(','))
        .map(|p| p.trim().to_string())
        .collect();
    let proto = ["v5.channel.k8s.io", "v4.channel.k8s.io"]
        .into_iter()
        .find(|p| offered.iter().any(|o| o == p));
    let Some(proto) = proto.filter(|_| upgrade && req.header("sec-websocket-key").is_some()) else {
        return crate::api::write_resp(
            stream,
            &status_err(
                400,
                "BadRequest",
                "Upgrade request required (attach only supports WebSocket: v5.channel.k8s.io / v4.channel.k8s.io)",
            ),
        );
    };
    let (id, pod_stdin) = {
        let mut s = st.lock().unwrap();
        let found = s.find_pod(ns, name);
        let t = found.and_then(|id| s.tasks.get(&id));
        let err = match t {
            None => Some(status_err(
                404,
                "NotFound",
                &format!("pods \"{name}\" not found"),
            )),
            Some(t) if t.phase.finished() => Some(status_err(
                400,
                "BadRequest",
                &format!(
                    "cannot attach a container in a completed pod; current phase is {:?}",
                    t.phase
                ),
            )),
            _ => None,
        };
        if let Some(e) = err {
            drop(s);
            return crate::api::write_resp(stream, &e);
        }
        let id = found.unwrap();
        let pod_stdin = s.tasks[&id].spec.stdin;
        crate::stdio::want_stream(&mut s, id);
        (id, pod_stdin)
    };
    let key = req.header("sec-websocket-key").unwrap_or("").to_string();
    write!(
        stream,
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\nSec-WebSocket-Protocol: {proto}\r\n\r\n",
        accept_key(&key)
    )?;
    stream.flush()?;
    let tty = query_flag(req, "tty");
    // 临时容器（kubectl debug）：内置 shell 的在这里开，AgentScript 的接到它的伴随任务
    if let Some(e) = req
        .query
        .get("container")
        .and_then(|c| crate::ephemeral::find(st, ns, name, c))
    {
        let want_stdin = query_flag(req, "stdin") && e.stdin;
        if e.task.is_none() {
            let r = crate::shell::run(stream, st, ns, name, tty && e.tty, want_stdin);
            crate::ephemeral::exited(st, ns, name, &e.name, 0);
            return r;
        }
        let opt = Session {
            stdin: want_stdin,
            tty: tty && e.tty,
            owned: false,
            timeout: None,
        };
        return match session(stream, st, e.task.unwrap(), &opt)? {
            End::Gone => Ok(()),
            End::Done(ok, why) => finish(stream, ok, &why, opt.tty),
        };
    }
    let opt = Session {
        stdin: query_flag(req, "stdin") && pod_stdin,
        tty,
        owned: false,
        timeout: None,
    };
    match session(stream, st, id, &opt)? {
        End::Gone => Ok(()),
        // Ctrl-C：和 shell 里一样退出码 130
        End::Done(_, why) if why == "interrupted" => finish_code(stream, 130, "", tty),
        End::Done(ok, why) => finish(stream, ok, &why, tty),
    }
}

// ------------------------------------------------------------------ kubectl logs -f

/// `GET …/pods/{name}/log?follow=true`：分块传输，Pod 的输出来一段送一段，跑完时结束。
pub fn serve_logs_follow<S: Read + Write>(
    stream: &mut S,
    st: &Shared,
    ns: &str,
    name: &str,
    container: Option<&str>,
) -> std::io::Result<()> {
    let id = {
        let mut s = st.lock().unwrap();
        let Some(id) = s.find_pod(ns, name) else {
            drop(s);
            return crate::api::write_resp(
                stream,
                &crate::k8s_api::status_err(404, "NotFound", &format!("pods \"{name}\" not found")),
            );
        };
        crate::stdio::want_stream(&mut s, id);
        id
    };
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nTransfer-Encoding: chunked\r\nCache-Control: no-cache\r\n\r\n"
    )?;
    stream.flush()?;
    let mut sent = 0usize;
    // 多容器 Pod 里第一个以外的容器：跟着那个容器的日志
    let other = {
        let s = st.lock().unwrap();
        container.filter(|c| {
            s.tasks.get(&id).is_some_and(|t| {
                crate::oci::multi::is_multi(t)
                    && t.spec.image.as_ref().is_some_and(|p| p.name != *c)
            })
        })
    };
    loop {
        let r = match other {
            Some(c) => crate::oci::multi::follow(&st.lock().unwrap(), id, c, &mut sent),
            None => crate::stdio::read_out(&st.lock().unwrap(), id, sent).map(|(t, d, ..)| (t, d)),
        };
        let Some((text, done)) = r else { break };
        if !text.is_empty() {
            if other.is_none() {
                sent += text.len();
            }
            write!(stream, "{:x}\r\n{text}\r\n", text.len())?;
            stream.flush()?;
        }
        if done {
            break;
        }
        std::thread::sleep(POLL);
    }
    write!(stream, "0\r\n\r\n")?;
    stream.flush()
}

// ------------------------------------------------------------------ kubectl cp（tar）

/// `tar cf - 路径…`（kubectl cp 从 Pod 往外拷）和 `tar xmf - -C 目录`（往 Pod 里拷）。
/// 控制面上的卷（ConfigMap / Secret / emptyDir / PVC）经控制面的文件操作按字节读写（二进制文件也行）；
/// 节点本地的卷（hostPath、local PV）在节点上：每个文件起一个伴随任务，用 `file64@` / `file64!`
/// 按 base64 读写（一个文件受 AgentScript 字符串上限限制，默认 64 KiB 的 base64，约 48 KiB）。
fn tar_cmd(
    st: &Shared,
    ns: &str,
    name: &str,
    cmd: &[String],
    stdin: Option<&[u8]>,
) -> Result<Vec<u8>, String> {
    let mut create = false;
    let mut extract = false;
    let mut dir: Option<String> = None;
    let mut paths = Vec::new();
    let mut it = cmd.iter().skip(1).peekable();
    let mut first = true;
    while let Some(a) = it.next() {
        if a == "-C" {
            dir = it.next().cloned();
        } else if a.starts_with("--") {
            // --no-same-permissions、--no-same-owner 之类：忽略
        } else if a.starts_with('-') && a.len() > 1
            || first && !a.starts_with('/') && a.chars().all(|c| "cxvmfzop".contains(c))
        {
            create |= a.contains('c');
            extract |= a.contains('x');
        } else if a != "-" {
            paths.push(a.clone());
        }
        first = false;
    }
    let task = st.lock().unwrap().find_pod(ns, name).ok_or("pod is gone")?;
    if create {
        let mut out = Vec::new();
        for p in &paths {
            let mut files = Vec::new();
            walk(st, ns, name, task, p, &mut files)?;
            for (path, data) in files {
                tar_entry(&mut out, path.trim_start_matches('/'), &data)?;
            }
        }
        out.extend_from_slice(&[0u8; 1024]);
        Ok(out)
    } else if extract {
        let dir = dir.unwrap_or_else(|| "/".into());
        let data =
            stdin.ok_or("tar: no input (use kubectl cp, which sends the archive on stdin)")?;
        for (path, body) in untar(data)? {
            let full = format!(
                "{}/{}",
                dir.trim_end_matches('/'),
                path.trim_start_matches("./")
            );
            let r =
                crate::storage::file_op_bytes(&mut st.lock().unwrap(), task, "write", &full, &body);
            match r {
                Err(e) if e.contains(crate::storage::ON_NODE) => {
                    node_write(st, ns, name, &full, &body)?;
                }
                r => {
                    r?;
                }
            }
        }
        Ok(Vec::new())
    } else {
        Err("tar: only `tar cf -` and `tar xf -` (what kubectl cp runs) are supported".into())
    }
}

/// 递归列出路径下的文件：(完整路径, 内容)
fn walk(
    st: &Shared,
    ns: &str,
    name: &str,
    task: u64,
    path: &str,
    out: &mut Vec<(String, Vec<u8>)>,
) -> Result<(), String> {
    let listed = crate::storage::file_op_bytes(&mut st.lock().unwrap(), task, "list", path, b"");
    match listed {
        Ok(list) => {
            for n in String::from_utf8_lossy(&list)
                .lines()
                .filter(|l| !l.is_empty())
            {
                let child = format!("{}/{}", path.trim_end_matches('/'), n.trim_end_matches('/'));
                walk(st, ns, name, task, &child, out)?;
            }
            Ok(())
        }
        Err(e) if e.contains("not a directory") => {
            let data =
                crate::storage::file_op_bytes(&mut st.lock().unwrap(), task, "read", path, b"")?;
            out.push((path.to_string(), data));
            Ok(())
        }
        // 节点本地的卷：在节点上读（先当文件读，不是文件再列目录）
        Err(e) if e.contains(crate::storage::ON_NODE) => node_walk(st, ns, name, path, out, 0),
        Err(e) => Err(format!("tar: {e}")),
    }
}

/// 节点本地卷上的一个路径：AgentScript 的字符串字面量（路径里不能有引号和反斜杠）。
fn script_path(p: &str) -> Result<String, String> {
    if p.contains('"') || p.contains('\\') || p.contains('\n') {
        return Err(format!("tar: unsupported character in path {p:?}"));
    }
    Ok(format!("\"{p}\""))
}

/// 在 Pod 的节点上跑一小段 AgentScript（伴随任务，和 exec 一样），等它跑完，返回输出。
fn node_run(
    st: &Shared,
    ns: &str,
    name: &str,
    src: &str,
    stdin: Option<&str>,
) -> Result<String, String> {
    let id = start(st, ns, name, src, stdin, false)?;
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let r = crate::stdio::read_out(&st.lock().unwrap(), id, 0);
        match r {
            None => return Err("tar: helper task was deleted".into()),
            Some((text, true, ok, why)) => {
                st.lock().unwrap().delete_pod(id);
                return if ok {
                    Ok(text.trim_end_matches('\n').to_string())
                } else {
                    // 出错信息在输出里（原因字段常常只是 task error）
                    Err(format!("tar: {why}: {}", text.trim()))
                };
            }
            Some(_) if Instant::now() > deadline => {
                st.lock().unwrap().delete_pod(id);
                return Err("tar: timed out on the node".into());
            }
            Some(_) => std::thread::sleep(Duration::from_millis(20)),
        }
    }
}

fn node_walk(
    st: &Shared,
    ns: &str,
    name: &str,
    path: &str,
    out: &mut Vec<(String, Vec<u8>)>,
    depth: usize,
) -> Result<(), String> {
    if depth > 16 {
        return Err(format!("tar: {path}: directory tree too deep"));
    }
    let q = script_path(path)?;
    match node_run(st, ns, name, &format!("{q} file64@ emit"), None) {
        Ok(b64) => {
            let data = ak_proto::b64::decode(&b64).ok_or("tar: bad data from the node")?;
            out.push((path.to_string(), data));
            Ok(())
        }
        Err(e) if e.contains("no such file") || e.contains("directory") => {
            let list = node_run(st, ns, name, &format!("{q} files emit"), None)?;
            for n in list.lines().filter(|l| !l.is_empty()) {
                let child = format!("{}/{}", path.trim_end_matches('/'), n.trim_end_matches('/'));
                node_walk(st, ns, name, &child, out, depth + 1)?;
            }
            Ok(())
        }
        Err(e) => Err(e),
    }
}

fn node_write(st: &Shared, ns: &str, name: &str, path: &str, data: &[u8]) -> Result<(), String> {
    let q = script_path(path)?;
    let b64 = ak_proto::b64::encode(data);
    node_run(
        st,
        ns,
        name,
        &format!("{q} \"STDIN\" env@ file64!"),
        Some(&b64),
    )
    .map(|_| ())
}

fn octal(field: &mut [u8], v: u64) {
    let s = format!("{:0width$o}\0", v, width = field.len() - 1);
    field.copy_from_slice(s.as_bytes());
}

/// 一个 ustar 文件项
fn tar_entry(out: &mut Vec<u8>, name: &str, data: &[u8]) -> Result<(), String> {
    let mut h = [0u8; 512];
    let (prefix, base) = if name.len() <= 100 {
        ("", name)
    } else {
        let cut = name[..name.len().min(155)]
            .rfind('/')
            .ok_or("tar: path too long")?;
        (&name[..cut], &name[cut + 1..])
    };
    if base.len() > 100 || prefix.len() > 155 {
        return Err(format!("tar: path too long: {name}"));
    }
    h[..base.len()].copy_from_slice(base.as_bytes());
    octal(&mut h[100..108], 0o644);
    octal(&mut h[108..116], 0);
    octal(&mut h[116..124], 0);
    octal(&mut h[124..136], data.len() as u64);
    octal(&mut h[136..148], crate::state::unix_now());
    h[156] = b'0';
    h[257..263].copy_from_slice(b"ustar\0");
    h[263..265].copy_from_slice(b"00");
    h[345..345 + prefix.len()].copy_from_slice(prefix.as_bytes());
    h[148..156].fill(b' ');
    let sum: u64 = h.iter().map(|&b| b as u64).sum();
    let c = format!("{sum:06o}\0 ");
    h[148..156].copy_from_slice(c.as_bytes());
    out.extend_from_slice(&h);
    out.extend_from_slice(data);
    let pad = (512 - data.len() % 512) % 512;
    out.extend(std::iter::repeat_n(0u8, pad));
    Ok(())
}

fn cstr(b: &[u8]) -> String {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    String::from_utf8_lossy(&b[..end]).into_owned()
}

/// 读 tar：普通文件的 (路径, 内容)
fn untar(mut b: &[u8]) -> Result<Vec<(String, Vec<u8>)>, String> {
    let mut out = Vec::new();
    let mut long_name: Option<String> = None;
    while b.len() >= 512 {
        let h = &b[..512];
        if h.iter().all(|&c| c == 0) {
            break;
        }
        let size = u64::from_str_radix(cstr(&h[124..136]).trim(), 8).map_err(|_| "tar: bad size")?
            as usize;
        let kind = h[156];
        let mut name = cstr(&h[..100]);
        let prefix = cstr(&h[345..500]);
        if &h[257..262] == b"ustar" && !prefix.is_empty() {
            name = format!("{prefix}/{name}");
        }
        let body_end = 512 + size;
        let padded = 512 + size.div_ceil(512) * 512;
        let body = b.get(512..body_end).ok_or("tar: truncated archive")?;
        match kind {
            b'L' => long_name = Some(cstr(body)),
            b'0' | 0 => {
                let n = long_name.take().unwrap_or(name);
                out.push((n, body.to_vec()));
            }
            _ => {
                long_name = None;
            }
        }
        b = b.get(padded..).unwrap_or(&[]);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handshake_and_frames() {
        // RFC 6455 的例子
        assert_eq!(
            accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
        assert_eq!(frame(2, b"hi"), vec![0x82, 2, b'h', b'i']);
        let big = frame(2, &vec![0u8; 300]);
        assert_eq!(&big[..4], &[0x82, 126, 1, 44]);
        assert_eq!(
            parse("/api/v1/namespaces/a/pods/p/exec"),
            Some(("a".into(), "p".into()))
        );
        assert_eq!(parse("/api/v1/namespaces/a/pods/p/log"), None);
        assert_eq!(
            query_all("/x?command=1%20emit&stdout=true&command=b+c", "command"),
            vec!["1 emit", "b c"]
        );
    }

    #[test]
    fn tar_round_trip() {
        let mut t = Vec::new();
        tar_entry(&mut t, "data/a.txt", b"hello").unwrap();
        let long = format!("{}/b.txt", "d".repeat(120));
        tar_entry(&mut t, &long, b"world").unwrap();
        t.extend_from_slice(&[0u8; 1024]);
        let files = untar(&t).unwrap();
        assert_eq!(files[0], ("data/a.txt".into(), b"hello".to_vec()));
        assert_eq!(files[1].0, long);
        assert_eq!(t.len() % 512, 0);
    }

    #[test]
    fn reads_masked_stdin() {
        let mask = [1u8, 2, 3, 4];
        let mut wire = Vec::new();
        for payload in [vec![0u8, b'h', b'i'], vec![255u8, 0]] {
            wire.push(0x82);
            wire.push(0x80 | payload.len() as u8);
            wire.extend_from_slice(&mask);
            wire.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
        }
        struct Rw(std::io::Cursor<Vec<u8>>, Vec<u8>);
        impl Read for Rw {
            fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
                self.0.read(b)
            }
        }
        impl Write for Rw {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.1.extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut rw = Rw(std::io::Cursor::new(wire), Vec::new());
        assert_eq!(read_stdin(&mut rw).unwrap(), "hi");
    }
}
