//! 模型提供方的客户端：Anthropic Messages API、OpenAI 兼容的 Chat Completions API、
//! `AK_LLM_CMD` 命令和确定性的模拟模型。
//!
//! 只用 std + rustls：HTTP/1.1 请求自己拼，`https://` 走 rustls（根证书是 Mozilla 的，外加 `--egress-ca`），
//! 流式响应（SSE）一边读一边解析，文本增量交给回调（送进 Pod 的实时输出）。
//! 429 / 5xx / 超时 / 连接失败按指数退避重试，`Retry-After` 优先。
//! API 密钥只放在请求头里，错误信息和日志里都不出现。
use crate::json::{esc, Json};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

// ------------------------------------------------------------------ 配置

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Provider {
    Anthropic,
    OpenAi,
    /// `AK_LLM_CMD`：对话渲染成文本交给 shell 命令，命令的输出就是回答（不支持工具调用）
    Cmd,
    /// 确定性的模拟模型（没有配置时的默认）
    Mock,
}

impl Provider {
    pub fn parse(s: &str) -> Option<Provider> {
        Some(match s.trim().to_ascii_lowercase().as_str() {
            "anthropic" | "claude" => Provider::Anthropic,
            "openai" | "openai-compatible" | "openai_compatible" => Provider::OpenAi,
            "cmd" | "command" => Provider::Cmd,
            "mock" => Provider::Mock,
            _ => return None,
        })
    }
    pub fn name(self) -> &'static str {
        match self {
            Provider::Anthropic => "anthropic",
            Provider::OpenAi => "openai",
            Provider::Cmd => "cmd",
            Provider::Mock => "mock",
        }
    }
    pub fn default_base(self) -> &'static str {
        match self {
            Provider::Anthropic => "https://api.anthropic.com",
            Provider::OpenAi => "https://api.openai.com/v1",
            _ => "",
        }
    }
}

/// 一次模型调用要用的参数（从 ConfigMap / Secret / Pod 注解解析出来，见 `modelcfg.rs`）。
#[derive(Clone)]
pub struct Endpoint {
    pub provider: Provider,
    pub model: String,
    pub base_url: String,
    /// 只进请求头；`Debug` 不打印
    pub api_key: Option<String>,
    pub max_tokens: u64,
    pub temperature: Option<f64>,
    /// 每次请求（一次尝试）的超时
    pub timeout: Duration,
    /// 失败后最多再试几次
    pub retries: u32,
    pub stream: bool,
    /// `AK_LLM_CMD` 的命令（provider=cmd）
    pub cmd: Option<String>,
    /// 命令的环境变量 `AK_NODE` / `AK_TASK`（provider=cmd）
    pub node: String,
    pub task: u64,
}

impl std::fmt::Debug for Endpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Endpoint")
            .field("provider", &self.provider)
            .field("model", &self.model)
            .field("base_url", &self.base_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .field("max_tokens", &self.max_tokens)
            .field("temperature", &self.temperature)
            .field("timeout", &self.timeout)
            .field("retries", &self.retries)
            .field("stream", &self.stream)
            .finish()
    }
}

impl Default for Endpoint {
    fn default() -> Self {
        Endpoint {
            provider: Provider::Mock,
            model: "mock".into(),
            base_url: String::new(),
            api_key: None,
            max_tokens: 1024,
            temperature: None,
            timeout: Duration::from_secs(90),
            retries: 3,
            stream: false,
            cmd: None,
            node: String::new(),
            task: 0,
        }
    }
}

// ------------------------------------------------------------------ 对话

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    User,
    Assistant,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Block {
    Text(String),
    ToolUse {
        id: String,
        name: String,
        input: Json,
    },
    ToolResult {
        id: String,
        content: String,
        error: bool,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Message {
    pub role: Role,
    pub blocks: Vec<Block>,
}

impl Message {
    pub fn user(text: &str) -> Message {
        Message {
            role: Role::User,
            blocks: vec![Block::Text(text.into())],
        }
    }
    pub fn assistant(text: &str) -> Message {
        Message {
            role: Role::Assistant,
            blocks: vec![Block::Text(text.into())],
        }
    }
    /// 消息里的全部文本（拼在一起）。
    pub fn text(&self) -> String {
        let mut s = String::new();
        for b in &self.blocks {
            if let Block::Text(t) = b {
                s.push_str(t);
            }
        }
        s
    }
    pub fn has_tool_results(&self) -> bool {
        self.blocks
            .iter()
            .any(|b| matches!(b, Block::ToolResult { .. }))
    }
    /// 粗略的长度（字节）：估算 token 用
    pub fn size(&self) -> usize {
        self.blocks
            .iter()
            .map(|b| match b {
                Block::Text(t) => t.len(),
                Block::ToolUse { name, input, .. } => name.len() + input.to_string().len(),
                Block::ToolResult { content, .. } => content.len() + 16,
            })
            .sum::<usize>()
            + 8
    }
}

/// 给模型的一个工具：名字、说明、参数的 JSON Schema。
#[derive(Debug, Clone, PartialEq)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub schema: Json,
}

pub struct Request<'a> {
    pub system: Option<&'a str>,
    pub messages: &'a [Message],
    pub tools: &'a [ToolSpec],
    /// 追踪编号：放进 `X-AK-Trace-Id` 请求头
    pub trace: &'a str,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Reply {
    pub text: String,
    /// (调用编号, 工具名, 参数)
    pub calls: Vec<(String, String, Json)>,
    pub stop: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// 一共试了几次（重试过就大于 1）
    pub attempts: u32,
}

/// 粗略估算 token 数（约 4 字节一个）：模拟模型用它（它的“用量”和以前一样）；
/// 真的估算按模型家族，见 `tokens.rs`。
pub fn estimate_tokens(bytes: usize) -> u64 {
    (bytes as u64).div_ceil(4)
}

// ------------------------------------------------------------------ 错误

#[derive(Debug, Clone, PartialEq)]
pub struct Failure {
    /// 指标里的错误类别：timeout network http_429 http_5xx http_4xx protocol budget rate_limit
    pub kind: &'static str,
    pub msg: String,
    pub retryable: bool,
    pub retry_after: Option<Duration>,
}

impl Failure {
    pub fn new(kind: &'static str, msg: impl Into<String>) -> Failure {
        let retryable = matches!(kind, "timeout" | "network" | "http_429" | "http_5xx");
        Failure {
            kind,
            msg: msg.into(),
            retryable,
            retry_after: None,
        }
    }
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.msg)
    }
}

// ------------------------------------------------------------------ HTTP 客户端

trait Conn: Read + Write {
    fn set_timeout(&mut self, d: Duration);
}

impl Conn for TcpStream {
    fn set_timeout(&mut self, d: Duration) {
        let _ = self.set_read_timeout(Some(d.max(Duration::from_millis(10))));
        let _ = self.set_write_timeout(Some(d.max(Duration::from_millis(10))));
    }
}

impl Conn for rustls::StreamOwned<rustls::ClientConnection, TcpStream> {
    fn set_timeout(&mut self, d: Duration) {
        self.sock.set_timeout(d);
    }
}

pub struct HttpResp {
    pub code: u16,
    pub headers: Vec<(String, String)>,
    /// 流式读取（交给了 `sse` 回调）时为空
    pub body: String,
}

impl HttpResp {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// 一个 URL 拆成 (https?, 主机, 端口, 路径)。
pub fn split_url(url: &str) -> Result<(bool, String, u16, String), String> {
    let (tls, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("http://") {
        (false, r)
    } else {
        return Err(format!(
            "unsupported URL {url:?} (want http:// or https://)"
        ));
    };
    let (hostport, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) if !h.contains(']') || h.ends_with(']') => (
            h.trim_matches(|c| c == '[' || c == ']').to_string(),
            p.parse::<u16>()
                .map_err(|_| format!("bad port in {url:?}"))?,
        ),
        _ => (hostport.to_string(), if tls { 443 } else { 80 }),
    };
    if host.is_empty() {
        return Err(format!("no host in {url:?}"));
    }
    Ok((tls, host, port, path.to_string()))
}

const MAX_RESPONSE: usize = 8 * 1024 * 1024;

/// 发一个 HTTP/1.1 请求。`sse` 给了而且响应是 `text/event-stream`（状态码 2xx）时，
/// 响应体按行交给回调（回调返回 false 就不再读），否则整个读进 `body`。
/// `egress` 是 NetworkPolicy 的出站白名单（None 不限，MCP 服务器用；模型提供方不受 Pod 的策略限制）。
pub fn request(
    method: &str,
    url: &str,
    headers: &[(&str, String)],
    body: &str,
    deadline: Instant,
    egress: Option<&str>,
    sse: Option<&mut dyn FnMut(&str) -> bool>,
) -> Result<HttpResp, Failure> {
    let (tls, host, port, path) = split_url(url).map_err(|e| Failure::new("config", e))?;
    let addrs: Vec<SocketAddr> = (host.as_str(), port)
        .to_socket_addrs()
        .map_err(|e| Failure::new("network", format!("{host}: {e}")))?
        .collect();
    let addrs: Vec<SocketAddr> = match egress {
        None => addrs,
        Some(list) => addrs
            .into_iter()
            .filter(|a| match a.ip() {
                std::net::IpAddr::V4(v) => ak_proto::policy::allows(list, v.octets(), port),
                _ => false,
            })
            .collect(),
    };
    if addrs.is_empty() {
        let why = if egress.is_some() {
            format!("egress to {host}:{port} denied by NetworkPolicy")
        } else {
            format!("{host}: no such host")
        };
        return Err(Failure::new("config", why));
    }
    let mut tcp = None;
    let mut last = String::new();
    for a in &addrs {
        let left = remaining(deadline)?;
        match TcpStream::connect_timeout(a, left.min(Duration::from_secs(10))) {
            Ok(t) => {
                tcp = Some(t);
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {
                last = format!("connection to {host}:{port} timed out")
            }
            Err(e) => last = format!("connection to {host}:{port} failed: {e}"),
        }
    }
    let tcp = tcp.ok_or_else(|| Failure::new("network", last))?;
    let _ = tcp.set_nodelay(true);
    let hostport = if (tls && port == 443) || (!tls && port == 80) {
        host.clone()
    } else {
        format!("{host}:{port}")
    };
    let mut head = format!(
        "{method} {path} HTTP/1.1\r\nHost: {hostport}\r\nUser-Agent: akd/{}\r\nConnection: close\r\nContent-Length: {}\r\n",
        ak_proto::VERSION,
        body.len()
    );
    for (k, v) in headers {
        // 头里不能有换行（防止拼出别的头）
        if v.contains(['\r', '\n']) || k.contains(['\r', '\n', ':']) {
            return Err(Failure::new("config", format!("bad header {k}")));
        }
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    if tls {
        let server = rustls::pki_types::ServerName::try_from(host.clone())
            .map_err(|_| Failure::new("config", format!("invalid host name {host}")))?;
        let conn = rustls::ClientConnection::new(crate::netsvc::tls_config(), server)
            .map_err(|e| Failure::new("network", format!("tls: {e}")))?;
        let mut s = rustls::StreamOwned::new(conn, tcp);
        exchange(&mut s, &head, body, deadline, sse)
    } else {
        let mut s = tcp;
        exchange(&mut s, &head, body, deadline, sse)
    }
}

fn remaining(deadline: Instant) -> Result<Duration, Failure> {
    let now = Instant::now();
    if now >= deadline {
        return Err(Failure::new("timeout", "request timed out"));
    }
    Ok(deadline - now)
}

fn io_fail(e: std::io::Error) -> Failure {
    match e.kind() {
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock => {
            Failure::new("timeout", "request timed out")
        }
        _ => Failure::new("network", format!("connection error: {e}")),
    }
}

/// 读响应用的缓冲：先读头，再按 Content-Length / chunked / 读到关闭 取响应体。
struct Rd<'a> {
    c: &'a mut dyn Conn,
    buf: Vec<u8>,
    eof: bool,
    deadline: Instant,
}

impl Rd<'_> {
    /// 再读一些进缓冲；读到连接关闭返回 false。
    fn fill(&mut self) -> Result<bool, Failure> {
        if self.eof {
            return Ok(false);
        }
        let mut tmp = [0u8; 8192];
        loop {
            let left = remaining(self.deadline)?;
            self.c.set_timeout(left.min(Duration::from_secs(5)));
            match self.c.read(&mut tmp) {
                Ok(0) => {
                    self.eof = true;
                    return Ok(false);
                }
                Ok(n) => {
                    self.buf.extend_from_slice(&tmp[..n]);
                    if self.buf.len() > MAX_RESPONSE {
                        return Err(Failure::new("protocol", "response too large"));
                    }
                    return Ok(true);
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                    ) =>
                {
                    continue
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                // 有的服务器不发 close_notify 就断开
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                    self.eof = true;
                    return Ok(false);
                }
                Err(e) => return Err(io_fail(e)),
            }
        }
    }
    fn take(&mut self, n: usize) -> Vec<u8> {
        let rest = self.buf.split_off(n.min(self.buf.len()));
        std::mem::replace(&mut self.buf, rest)
    }
    /// 读到 `\r\n` 为止（不含）。
    fn line(&mut self) -> Result<Option<Vec<u8>>, Failure> {
        loop {
            if let Some(i) = self.buf.windows(2).position(|w| w == b"\r\n") {
                let l = self.take(i + 2);
                return Ok(Some(l[..i].to_vec()));
            }
            if !self.fill()? {
                return Ok(None);
            }
        }
    }
}

enum Framing {
    Length(usize),
    Chunked,
    Close,
}

fn exchange(
    c: &mut dyn Conn,
    head: &str,
    body: &str,
    deadline: Instant,
    mut sse: Option<&mut dyn FnMut(&str) -> bool>,
) -> Result<HttpResp, Failure> {
    c.set_timeout(remaining(deadline)?);
    c.write_all(head.as_bytes()).map_err(io_fail)?;
    c.write_all(body.as_bytes()).map_err(io_fail)?;
    c.flush().map_err(io_fail)?;
    let mut rd = Rd {
        c,
        buf: Vec::new(),
        eof: false,
        deadline,
    };
    // 状态行和响应头（跳过 100 Continue）
    let (code, headers) = loop {
        let status = rd
            .line()?
            .ok_or_else(|| Failure::new("network", "connection closed before the response"))?;
        let status = String::from_utf8_lossy(&status).into_owned();
        let code: u16 = status
            .split_whitespace()
            .nth(1)
            .and_then(|c| c.parse().ok())
            .ok_or_else(|| Failure::new("protocol", "malformed HTTP status line"))?;
        let mut headers = Vec::new();
        loop {
            let l = rd
                .line()?
                .ok_or_else(|| Failure::new("network", "connection closed in the headers"))?;
            if l.is_empty() {
                break;
            }
            let l = String::from_utf8_lossy(&l).into_owned();
            if let Some((k, v)) = l.split_once(':') {
                headers.push((k.trim().to_string(), v.trim().to_string()));
            }
        }
        if code != 100 {
            break (code, headers);
        }
    };
    let hdr = |n: &str| {
        headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(n))
            .map(|(_, v)| v.to_ascii_lowercase())
    };
    let framing = if hdr("transfer-encoding").is_some_and(|v| v.contains("chunked")) {
        Framing::Chunked
    } else if let Some(n) = hdr("content-length").and_then(|v| v.parse().ok()) {
        Framing::Length(n)
    } else if code == 204 || code == 304 {
        Framing::Length(0)
    } else {
        Framing::Close
    };
    let streaming = (200..300).contains(&code)
        && hdr("content-type").is_some_and(|v| v.contains("text/event-stream"));
    let mut out: Vec<u8> = Vec::new();
    let mut pending: Vec<u8> = Vec::new();
    let mut stopped = false;
    // 每拿到一段响应体：流式时切成行交给回调，否则攒起来
    let mut deliver = |data: &[u8], sse: &mut Option<&mut dyn FnMut(&str) -> bool>| -> bool {
        match sse.as_mut() {
            Some(cb) if streaming => {
                pending.extend_from_slice(data);
                while let Some(i) = pending.iter().position(|&b| b == b'\n') {
                    let line: Vec<u8> = pending.drain(..=i).collect();
                    let l = String::from_utf8_lossy(&line[..i]);
                    if !cb(l.trim_end_matches('\r')) {
                        return false;
                    }
                }
                true
            }
            _ => {
                out.extend_from_slice(data);
                true
            }
        }
    };
    match framing {
        Framing::Length(n) => {
            let mut got = 0;
            while got < n && !stopped {
                if rd.buf.is_empty() && !rd.fill()? {
                    return Err(Failure::new("network", "connection closed mid-response"));
                }
                let k = rd.buf.len().min(n - got);
                let d = rd.take(k);
                got += k;
                stopped = !deliver(&d, &mut sse);
            }
        }
        Framing::Close => loop {
            if !rd.buf.is_empty() {
                let d = rd.take(rd.buf.len());
                if !deliver(&d, &mut sse) {
                    break;
                }
            }
            if !rd.fill()? {
                break;
            }
        },
        Framing::Chunked => 'outer: loop {
            let size = rd
                .line()?
                .ok_or_else(|| Failure::new("network", "connection closed mid-response"))?;
            let size = String::from_utf8_lossy(&size).into_owned();
            let n = usize::from_str_radix(size.split(';').next().unwrap_or("").trim(), 16)
                .map_err(|_| Failure::new("protocol", "bad chunk size"))?;
            if n == 0 {
                break;
            }
            let mut got = 0;
            while got < n {
                if rd.buf.is_empty() && !rd.fill()? {
                    return Err(Failure::new("network", "connection closed mid-chunk"));
                }
                let k = rd.buf.len().min(n - got);
                let d = rd.take(k);
                got += k;
                if !deliver(&d, &mut sse) {
                    break 'outer;
                }
            }
            // 块尾的 \r\n
            rd.line()?;
        },
    }
    // 最后一行没有换行
    if streaming && !pending.is_empty() {
        if let Some(cb) = sse.as_mut() {
            let l = String::from_utf8_lossy(&pending).into_owned();
            cb(l.trim_end_matches('\r'));
        }
    }
    Ok(HttpResp {
        code,
        headers,
        body: String::from_utf8_lossy(&out).into_owned(),
    })
}

/// SSE：一行一行喂进来，攒成一个个事件 (event, data)。
#[derive(Default)]
pub struct SseParser {
    event: String,
    data: String,
}

impl SseParser {
    /// 喂一行；凑齐一个事件（遇到空行）时返回它。
    pub fn line(&mut self, l: &str) -> Option<(String, String)> {
        if l.is_empty() {
            if self.data.is_empty() && self.event.is_empty() {
                return None;
            }
            let ev = std::mem::take(&mut self.event);
            let mut data = std::mem::take(&mut self.data);
            if data.ends_with('\n') {
                data.pop();
            }
            return Some((ev, data));
        }
        if l.starts_with(':') {
            return None;
        }
        let (field, value) = match l.split_once(':') {
            Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
            None => (l, ""),
        };
        match field {
            "event" => self.event = value.to_string(),
            "data" => {
                self.data.push_str(value);
                self.data.push('\n');
            }
            _ => {}
        }
        None
    }
    /// 流结束了还有没凑完的事件
    pub fn finish(&mut self) -> Option<(String, String)> {
        self.line("")
    }
}

// ------------------------------------------------------------------ 请求体

fn num(v: f64) -> String {
    Json::Num(v).to_string()
}

/// Anthropic Messages API 的请求体。
pub fn anthropic_body(ep: &Endpoint, req: &Request) -> String {
    let mut msgs = Vec::new();
    for m in req.messages {
        let role = match m.role {
            Role::User => "user",
            Role::Assistant => "assistant",
        };
        let blocks: Vec<String> = m
            .blocks
            .iter()
            .filter(|b| !matches!(b, Block::Text(t) if t.is_empty()))
            .map(|b| match b {
                Block::Text(t) => format!(r#"{{"type":"text","text":{}}}"#, esc(t)),
                Block::ToolUse { id, name, input } => format!(
                    r#"{{"type":"tool_use","id":{},"name":{},"input":{input}}}"#,
                    esc(id),
                    esc(name)
                ),
                Block::ToolResult { id, content, error } => format!(
                    r#"{{"type":"tool_result","tool_use_id":{},"content":{},"is_error":{error}}}"#,
                    esc(id),
                    esc(if content.is_empty() {
                        "(empty)"
                    } else {
                        content
                    })
                ),
            })
            .collect();
        let blocks = if blocks.is_empty() {
            vec![r#"{"type":"text","text":"(empty)"}"#.to_string()]
        } else {
            blocks
        };
        msgs.push(format!(
            r#"{{"role":"{role}","content":[{}]}}"#,
            blocks.join(",")
        ));
    }
    let mut o = format!(
        r#"{{"model":{},"max_tokens":{},"messages":[{}]"#,
        esc(&ep.model),
        ep.max_tokens,
        msgs.join(",")
    );
    if let Some(s) = req.system.filter(|s| !s.is_empty()) {
        o.push_str(&format!(r#","system":{}"#, esc(s)));
    }
    if let Some(t) = ep.temperature {
        o.push_str(&format!(r#","temperature":{}"#, num(t)));
    }
    if !req.tools.is_empty() {
        let tools: Vec<String> = req
            .tools
            .iter()
            .map(|t| {
                format!(
                    r#"{{"name":{},"description":{},"input_schema":{}}}"#,
                    esc(&t.name),
                    esc(&t.description),
                    t.schema
                )
            })
            .collect();
        o.push_str(&format!(r#","tools":[{}]"#, tools.join(",")));
    }
    if ep.stream {
        o.push_str(r#","stream":true"#);
    }
    o.push('}');
    o
}

/// OpenAI 兼容的 Chat Completions 请求体。
pub fn openai_body(ep: &Endpoint, req: &Request) -> String {
    let mut msgs = Vec::new();
    if let Some(s) = req.system.filter(|s| !s.is_empty()) {
        msgs.push(format!(r#"{{"role":"system","content":{}}}"#, esc(s)));
    }
    for m in req.messages {
        match m.role {
            Role::Assistant => {
                let text = m.text();
                let calls: Vec<String> = m
                    .blocks
                    .iter()
                    .filter_map(|b| match b {
                        Block::ToolUse { id, name, input } => Some(format!(
                            r#"{{"id":{},"type":"function","function":{{"name":{},"arguments":{}}}}}"#,
                            esc(id),
                            esc(name),
                            esc(&input.to_string())
                        )),
                        _ => None,
                    })
                    .collect();
                let content = if text.is_empty() && !calls.is_empty() {
                    "null".to_string()
                } else {
                    esc(&text)
                };
                if calls.is_empty() {
                    msgs.push(format!(r#"{{"role":"assistant","content":{content}}}"#));
                } else {
                    msgs.push(format!(
                        r#"{{"role":"assistant","content":{content},"tool_calls":[{}]}}"#,
                        calls.join(",")
                    ));
                }
            }
            Role::User => {
                // 工具结果是单独的 tool 消息；文本是 user 消息
                for b in &m.blocks {
                    if let Block::ToolResult { id, content, error } = b {
                        let c = if *error {
                            format!("error: {content}")
                        } else {
                            content.clone()
                        };
                        msgs.push(format!(
                            r#"{{"role":"tool","tool_call_id":{},"content":{}}}"#,
                            esc(id),
                            esc(&c)
                        ));
                    }
                }
                let text = m.text();
                if !text.is_empty() || !m.has_tool_results() {
                    msgs.push(format!(r#"{{"role":"user","content":{}}}"#, esc(&text)));
                }
            }
        }
    }
    let mut o = format!(
        r#"{{"model":{},"max_tokens":{},"messages":[{}]"#,
        esc(&ep.model),
        ep.max_tokens,
        msgs.join(",")
    );
    if let Some(t) = ep.temperature {
        o.push_str(&format!(r#","temperature":{}"#, num(t)));
    }
    if !req.tools.is_empty() {
        let tools: Vec<String> = req
            .tools
            .iter()
            .map(|t| {
                format!(
                    r#"{{"type":"function","function":{{"name":{},"description":{},"parameters":{}}}}}"#,
                    esc(&t.name),
                    esc(&t.description),
                    t.schema
                )
            })
            .collect();
        o.push_str(&format!(r#","tools":[{}]"#, tools.join(",")));
    }
    if ep.stream {
        o.push_str(r#","stream":true,"stream_options":{"include_usage":true}"#);
    }
    o.push('}');
    o
}

// ------------------------------------------------------------------ 响应

fn u(j: Option<&Json>) -> u64 {
    j.and_then(Json::u64).unwrap_or(0)
}

fn parse_args(s: &str) -> Json {
    if s.trim().is_empty() {
        return Json::Obj(Vec::new());
    }
    Json::parse(s).unwrap_or_else(|_| Json::Obj(vec![("_raw".into(), Json::Str(s.into()))]))
}

pub fn parse_anthropic(body: &str) -> Result<Reply, Failure> {
    let j =
        Json::parse(body).map_err(|e| Failure::new("protocol", format!("bad response: {e}")))?;
    let mut r = Reply {
        stop: j
            .get("stop_reason")
            .and_then(Json::str)
            .unwrap_or("")
            .to_string(),
        input_tokens: u(j.at(&["usage", "input_tokens"])),
        output_tokens: u(j.at(&["usage", "output_tokens"])),
        ..Reply::default()
    };
    for b in j.get("content").and_then(Json::arr).unwrap_or(&[]) {
        match b.get("type").and_then(Json::str) {
            Some("text") => r
                .text
                .push_str(b.get("text").and_then(Json::str).unwrap_or("")),
            Some("tool_use") => r.calls.push((
                b.get("id").and_then(Json::str).unwrap_or("").to_string(),
                b.get("name").and_then(Json::str).unwrap_or("").to_string(),
                b.get("input")
                    .cloned()
                    .unwrap_or_else(|| Json::Obj(Vec::new())),
            )),
            _ => {}
        }
    }
    Ok(r)
}

pub fn parse_openai(body: &str) -> Result<Reply, Failure> {
    let j =
        Json::parse(body).map_err(|e| Failure::new("protocol", format!("bad response: {e}")))?;
    let c = j
        .get("choices")
        .and_then(Json::arr)
        .and_then(|a| a.first())
        .ok_or_else(|| Failure::new("protocol", "response has no choices"))?;
    let mut r = Reply {
        stop: c
            .get("finish_reason")
            .and_then(Json::str)
            .unwrap_or("")
            .to_string(),
        input_tokens: u(j.at(&["usage", "prompt_tokens"])),
        output_tokens: u(j.at(&["usage", "completion_tokens"])),
        text: c
            .at(&["message", "content"])
            .and_then(Json::str)
            .unwrap_or("")
            .to_string(),
        ..Reply::default()
    };
    for tc in c
        .at(&["message", "tool_calls"])
        .and_then(Json::arr)
        .unwrap_or(&[])
    {
        r.calls.push((
            tc.get("id").and_then(Json::str).unwrap_or("").to_string(),
            tc.at(&["function", "name"])
                .and_then(Json::str)
                .unwrap_or("")
                .to_string(),
            parse_args(
                tc.at(&["function", "arguments"])
                    .and_then(Json::str)
                    .unwrap_or(""),
            ),
        ));
    }
    Ok(r)
}

/// 流式响应的累加器：每个 SSE 事件喂一次，文本增量交给 `on_delta`。
#[derive(Default)]
pub struct StreamAcc {
    pub reply: Reply,
    /// 正在拼的工具调用：(下标, 编号, 名字, 参数 JSON 片段)
    tools: Vec<(u64, String, String, String)>,
    pub error: Option<String>,
    pub done: bool,
}

impl StreamAcc {
    pub fn anthropic(&mut self, data: &str, on_delta: &mut dyn FnMut(&str)) {
        let Ok(j) = Json::parse(data) else { return };
        match j.get("type").and_then(Json::str) {
            Some("message_start") => {
                self.reply.input_tokens = u(j.at(&["message", "usage", "input_tokens"]));
                self.reply.output_tokens = u(j.at(&["message", "usage", "output_tokens"]));
            }
            Some("content_block_start") => {
                let idx = u(j.get("index"));
                let b = j.get("content_block");
                if b.and_then(|b| b.get("type")).and_then(Json::str) == Some("tool_use") {
                    let b = b.unwrap();
                    self.tools.push((
                        idx,
                        b.get("id").and_then(Json::str).unwrap_or("").into(),
                        b.get("name").and_then(Json::str).unwrap_or("").into(),
                        String::new(),
                    ));
                } else if let Some(t) = b.and_then(|b| b.get("text")).and_then(Json::str) {
                    if !t.is_empty() {
                        self.reply.text.push_str(t);
                        on_delta(t);
                    }
                }
            }
            Some("content_block_delta") => {
                let idx = u(j.get("index"));
                let d = j.get("delta");
                match d.and_then(|d| d.get("type")).and_then(Json::str) {
                    Some("text_delta") => {
                        let t = d.and_then(|d| d.get("text")).and_then(Json::str);
                        if let Some(t) = t {
                            self.reply.text.push_str(t);
                            on_delta(t);
                        }
                    }
                    Some("input_json_delta") => {
                        let p = d
                            .and_then(|d| d.get("partial_json"))
                            .and_then(Json::str)
                            .unwrap_or("");
                        if let Some(t) = self.tools.iter_mut().find(|t| t.0 == idx) {
                            t.3.push_str(p);
                        }
                    }
                    _ => {}
                }
            }
            Some("message_delta") => {
                if let Some(s) = j.at(&["delta", "stop_reason"]).and_then(Json::str) {
                    self.reply.stop = s.into();
                }
                let o = u(j.at(&["usage", "output_tokens"]));
                if o > 0 {
                    self.reply.output_tokens = o;
                }
                let i = u(j.at(&["usage", "input_tokens"]));
                if i > 0 {
                    self.reply.input_tokens = i;
                }
            }
            Some("message_stop") => self.done = true,
            Some("error") => {
                self.error = Some(
                    j.at(&["error", "message"])
                        .and_then(Json::str)
                        .unwrap_or("stream error")
                        .to_string(),
                )
            }
            _ => {}
        }
    }

    pub fn openai(&mut self, data: &str, on_delta: &mut dyn FnMut(&str)) {
        if data.trim() == "[DONE]" {
            self.done = true;
            return;
        }
        let Ok(j) = Json::parse(data) else { return };
        if let Some(e) = j.at(&["error", "message"]).and_then(Json::str) {
            self.error = Some(e.to_string());
            return;
        }
        if j.get("usage").is_some_and(|u| u.obj().is_some()) {
            self.reply.input_tokens = u(j.at(&["usage", "prompt_tokens"]));
            self.reply.output_tokens = u(j.at(&["usage", "completion_tokens"]));
        }
        let Some(c) = j.get("choices").and_then(Json::arr).and_then(|a| a.first()) else {
            return;
        };
        if let Some(t) = c.at(&["delta", "content"]).and_then(Json::str) {
            if !t.is_empty() {
                self.reply.text.push_str(t);
                on_delta(t);
            }
        }
        for tc in c
            .at(&["delta", "tool_calls"])
            .and_then(Json::arr)
            .unwrap_or(&[])
        {
            let idx = u(tc.get("index"));
            let pos = match self.tools.iter().position(|t| t.0 == idx) {
                Some(p) => p,
                None => {
                    self.tools
                        .push((idx, String::new(), String::new(), String::new()));
                    self.tools.len() - 1
                }
            };
            let t = &mut self.tools[pos];
            if let Some(id) = tc.get("id").and_then(Json::str) {
                t.1.push_str(id);
            }
            if let Some(n) = tc.at(&["function", "name"]).and_then(Json::str) {
                t.2.push_str(n);
            }
            if let Some(a) = tc.at(&["function", "arguments"]).and_then(Json::str) {
                t.3.push_str(a);
            }
        }
        if let Some(f) = c.get("finish_reason").and_then(Json::str) {
            self.reply.stop = f.into();
        }
    }

    pub fn finish(mut self) -> Reply {
        self.tools.sort_by_key(|t| t.0);
        for (_, id, name, args) in self.tools {
            self.reply.calls.push((id, name, parse_args(&args)));
        }
        self.reply
    }
}

// ------------------------------------------------------------------ 调用

/// 调一次模型（含重试）。`on_delta` 收流式的文本增量；`on_retry` 在每次重试前调用（记指标用）。
pub fn complete(
    ep: &Endpoint,
    req: &Request,
    on_delta: &mut dyn FnMut(&str),
    on_retry: &mut dyn FnMut(&Failure),
) -> Result<Reply, Failure> {
    let mut attempt = 0;
    loop {
        attempt += 1;
        let r = match ep.provider {
            Provider::Mock => Ok(mock(req)),
            Provider::Cmd => cmd(ep, req),
            Provider::Anthropic | Provider::OpenAi => http_once(ep, req, on_delta),
        };
        match r {
            Ok(mut reply) => {
                reply.attempts = attempt;
                return Ok(reply);
            }
            Err(f) if f.retryable && attempt <= ep.retries => {
                on_retry(&f);
                std::thread::sleep(backoff(attempt, f.retry_after));
            }
            Err(mut f) => {
                if attempt > 1 {
                    f.msg = format!("{} (after {attempt} attempts)", f.msg);
                }
                return Err(f);
            }
        }
    }
}

/// 第 n 次失败后等多久：0.5 s、1 s、2 s…（最多 8 s，加一点抖动）；服务器给了 Retry-After 就用它（最多 30 s）。
pub fn backoff(attempt: u32, retry_after: Option<Duration>) -> Duration {
    if let Some(r) = retry_after {
        return r.min(Duration::from_secs(30));
    }
    let base = 500u64.saturating_mul(1 << (attempt.saturating_sub(1)).min(4));
    let jitter = (std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0)
        % 100) as u64;
    Duration::from_millis(base.min(8000) + jitter)
}

fn http_once(
    ep: &Endpoint,
    req: &Request,
    on_delta: &mut dyn FnMut(&str),
) -> Result<Reply, Failure> {
    let base = if ep.base_url.is_empty() {
        ep.provider.default_base()
    } else {
        ep.base_url.as_str()
    };
    let base = base.trim_end_matches('/');
    let key = ep.api_key.clone().unwrap_or_default();
    let mut headers: Vec<(&str, String)> = vec![
        ("Content-Type", "application/json".into()),
        ("X-AK-Trace-Id", req.trace.to_string()),
    ];
    let (url, body) = match ep.provider {
        Provider::Anthropic => {
            if !key.is_empty() {
                headers.push(("x-api-key", key));
            }
            headers.push(("anthropic-version", "2023-06-01".into()));
            (format!("{base}/v1/messages"), anthropic_body(ep, req))
        }
        _ => {
            if !key.is_empty() {
                headers.push(("Authorization", format!("Bearer {key}")));
            }
            (format!("{base}/chat/completions"), openai_body(ep, req))
        }
    };
    if ep.stream {
        headers.push(("Accept", "text/event-stream".into()));
    }
    let deadline = Instant::now() + ep.timeout;
    let mut acc = StreamAcc::default();
    let mut parser = SseParser::default();
    let anthropic = ep.provider == Provider::Anthropic;
    let resp = {
        let mut on_line = |l: &str| -> bool {
            if let Some((_, data)) = parser.line(l) {
                if anthropic {
                    acc.anthropic(&data, on_delta);
                } else {
                    acc.openai(&data, on_delta);
                }
            }
            acc.error.is_none() && !acc.done
        };
        request(
            "POST",
            &url,
            &headers,
            &body,
            deadline,
            None,
            Some(&mut on_line),
        )?
    };
    if let Some((_, data)) = parser.finish() {
        if anthropic {
            acc.anthropic(&data, on_delta);
        } else {
            acc.openai(&data, on_delta);
        }
    }
    if !(200..300).contains(&resp.code) {
        return Err(http_failure(&resp));
    }
    let event_stream = resp
        .header("content-type")
        .is_some_and(|v| v.to_ascii_lowercase().contains("text/event-stream"));
    if event_stream {
        if let Some(e) = acc.error.take() {
            // 流里的 overloaded_error 之类：当成可重试的服务端错误
            let mut f = Failure::new("http_5xx", format!("stream error: {}", clip(&e, 300)));
            f.retryable = e.to_ascii_lowercase().contains("overloaded")
                || e.to_ascii_lowercase().contains("rate");
            return Err(f);
        }
        return Ok(acc.finish());
    }
    let r = if anthropic {
        parse_anthropic(&resp.body)?
    } else {
        parse_openai(&resp.body)?
    };
    // 没有流式输出时也把文本交给回调（Pod 的实时输出里能看到回答）
    if ep.stream && !r.text.is_empty() {
        on_delta(&r.text);
    }
    Ok(r)
}

fn http_failure(resp: &HttpResp) -> Failure {
    let msg = Json::parse(&resp.body)
        .ok()
        .and_then(|j| {
            j.at(&["error", "message"])
                .and_then(Json::str)
                .map(String::from)
        })
        .unwrap_or_else(|| resp.body.trim().to_string());
    let kind = match resp.code {
        429 => "http_429",
        408 => "timeout",
        500..=599 => "http_5xx",
        _ => "http_4xx",
    };
    let mut f = Failure::new(
        kind,
        format!("model API returned HTTP {}: {}", resp.code, clip(&msg, 300)),
    );
    f.retry_after = resp
        .header("retry-after")
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|s| *s >= 0.0)
        .map(Duration::from_secs_f64);
    f
}

pub fn clip(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut cut = max;
    while !s.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}…", &s[..cut])
}

/// 对话渲染成纯文本（给 `AK_LLM_CMD` 这样只收一段文字的后端）。
pub fn render_text(system: Option<&str>, messages: &[Message]) -> String {
    let mut s = String::new();
    if let Some(sys) = system.filter(|s| !s.is_empty()) {
        s.push_str(&format!("System: {sys}\n\n"));
    }
    for m in messages {
        let who = match m.role {
            Role::User => "User",
            Role::Assistant => "Assistant",
        };
        for b in &m.blocks {
            match b {
                Block::Text(t) => s.push_str(&format!("{who}: {t}\n")),
                Block::ToolUse { name, input, .. } => {
                    s.push_str(&format!("{who} called {name}({input})\n"))
                }
                Block::ToolResult { content, .. } => {
                    s.push_str(&format!("Tool result: {content}\n"))
                }
            }
        }
    }
    s.push_str("Assistant:");
    s
}

fn cmd(ep: &Endpoint, req: &Request) -> Result<Reply, Failure> {
    let cmd = ep.cmd.clone().unwrap_or_default();
    // 只有一条用户消息、没有系统提示词时按原来的 ask 行为：问题原样交给命令
    let mut prompt = match req.messages {
        [m] if m.role == Role::User
            && req.system.is_none_or(str::is_empty)
            && req.tools.is_empty() =>
        {
            m.text()
        }
        _ => render_text(req.system, req.messages),
    };
    // Agent 循环：工具定义写进提示词，完整的请求（Anthropic Messages API 的格式）放进一个临时文件，
    // 路径在 AK_LLM_REQUEST；工具定义的 JSON 在 AK_LLM_TOOLS。命令可以回 `TOOL 名字 {参数}` 这样的行、
    // {"tool_calls":[…]}，或者 Anthropic / OpenAI 格式的响应
    let mut env: Vec<(String, String)> = Vec::new();
    let mut file: Option<std::path::PathBuf> = None;
    if !req.tools.is_empty() {
        let tools: Vec<String> = req
            .tools
            .iter()
            .map(|t| {
                format!(
                    r#"{{"name":{},"description":{},"input_schema":{}}}"#,
                    esc(&t.name),
                    esc(&t.description),
                    t.schema
                )
            })
            .collect();
        let tools_json = format!("[{}]", tools.join(","));
        let mut head = String::from("Tools you can call (reply with one line per call: TOOL <name> <JSON arguments>; reply with plain text when you have the final answer):\n");
        for t in req.tools {
            head.push_str(&format!("- {}: {} {}\n", t.name, t.description, t.schema));
        }
        prompt = format!("{head}\n{prompt}");
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "ak-llm-{}-{}-{}.json",
            std::process::id(),
            ep.task,
            N.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        ));
        let mut body = anthropic_body(ep, req);
        if !body.contains("\"tools\"") {
            body = format!("{},\"tools\":{tools_json}}}", body.trim_end_matches('}'));
        }
        if std::fs::write(&path, body).is_ok() {
            env.push(("AK_LLM_REQUEST".into(), path.display().to_string()));
            file = Some(path);
        }
        if tools_json.len() < 64 * 1024 {
            env.push(("AK_LLM_TOOLS".into(), tools_json));
        }
    }
    let max = if req.tools.is_empty() {
        3500
    } else {
        64 * 1024
    };
    let out = crate::llm::run_cmd_env(&cmd, &ep.node, ep.task, &prompt, ep.timeout, &env, max);
    if let Some(f) = file {
        let _ = std::fs::remove_file(f);
    }
    if let Some(e) = out.strip_prefix("[llm error] ") {
        let kind = if e == "timeout" { "timeout" } else { "network" };
        return Err(Failure::new(kind, format!("AK_LLM_CMD: {e}")));
    }
    let fam = crate::tokens::family(&ep.model);
    let input_tokens = crate::tokens::count_request(&ep.model, req.system, req.messages, req.tools);
    let mut r = if req.tools.is_empty() {
        Reply {
            text: out.clone(),
            stop: "end_turn".into(),
            ..Reply::default()
        }
    } else {
        cmd_reply(&out, req.messages.len())
    };
    if r.input_tokens == 0 {
        r.input_tokens = input_tokens;
    }
    if r.output_tokens == 0 {
        r.output_tokens = crate::tokens::count(fam, &out);
    }
    Ok(r)
}

/// `AK_LLM_CMD` 在 Agent 循环里的回答：Anthropic / OpenAI 格式的响应、`{"tool_calls":[…],"text":…}`，
/// 或者文本（`TOOL 名字 {参数}` 的行是工具调用，其余是文字）
pub fn cmd_reply(out: &str, turn: usize) -> Reply {
    let t = out.trim();
    if t.starts_with('{') {
        if let Ok(j) = Json::parse(t) {
            if j.get("content").and_then(Json::arr).is_some() {
                if let Ok(r) = parse_anthropic(t) {
                    return r;
                }
            }
            if j.get("choices").is_some() {
                if let Ok(r) = parse_openai(t) {
                    return r;
                }
            }
            if let Some(calls) = j.get("tool_calls").and_then(Json::arr) {
                let calls: Vec<(String, String, Json)> = calls
                    .iter()
                    .enumerate()
                    .filter_map(|(i, c)| {
                        let f = c.get("function").unwrap_or(c);
                        let name = f.get("name").and_then(Json::str)?.to_string();
                        let args = match f.get("arguments").or_else(|| f.get("input")) {
                            Some(Json::Str(s)) => parse_args(s),
                            Some(a) => a.clone(),
                            None => Json::parse("{}").unwrap(),
                        };
                        let id = c
                            .get("id")
                            .and_then(Json::str)
                            .map(String::from)
                            .unwrap_or_else(|| format!("cmd_call_{turn}_{i}"));
                        Some((id, name, args))
                    })
                    .collect();
                return Reply {
                    text: j.get("text").and_then(Json::str).unwrap_or("").into(),
                    stop: if calls.is_empty() {
                        "end_turn"
                    } else {
                        "tool_use"
                    }
                    .into(),
                    calls,
                    ..Reply::default()
                };
            }
        }
    }
    let mut text = Vec::new();
    let mut calls = Vec::new();
    for l in out.lines() {
        match l.trim().strip_prefix("TOOL ") {
            Some(rest) => {
                let (name, args) = rest.split_once(' ').unwrap_or((rest, "{}"));
                calls.push((
                    format!("cmd_call_{turn}_{}", calls.len()),
                    name.trim().to_string(),
                    parse_args(args),
                ));
            }
            None => text.push(l),
        }
    }
    Reply {
        text: text.join("\n").trim().to_string(),
        stop: if calls.is_empty() {
            "end_turn"
        } else {
            "tool_use"
        }
        .into(),
        calls,
        ..Reply::default()
    }
}

/// 模拟模型：确定性的回答，方便测试和评测。
///
/// - 没有工具：回 `[mock-llm] <最后一条用户消息>`；有历史时加上 `(turn N; first: <第一条用户消息>)`
/// - 有工具、任务里有 `TOOL 名字 {参数}` 这样的行、还没调过工具：按这些行发起工具调用（多行就是并行调用）
/// - 工具结果回来了：回 `[mock-llm] done: 名字=结果; …`
pub fn mock(req: &Request) -> Reply {
    let size: usize = req.messages.iter().map(Message::size).sum::<usize>()
        + req.system.map(str::len).unwrap_or(0);
    let last = req.messages.last();
    let mut r = Reply {
        input_tokens: estimate_tokens(size),
        stop: "end_turn".into(),
        ..Reply::default()
    };
    // 评测的模型打分（见 eval.rs）
    if req.system.is_some_and(|s| s == crate::eval::JUDGE_SYSTEM) {
        r.text = crate::eval::mock_judgement(&last.map(Message::text).unwrap_or_default());
        r.output_tokens = estimate_tokens(r.text.len());
        return r;
    }
    if let Some(m) = last.filter(|m| m.has_tool_results()) {
        let mut names = std::collections::BTreeMap::new();
        for msg in req.messages {
            for b in &msg.blocks {
                if let Block::ToolUse { id, name, .. } = b {
                    names.insert(id.clone(), name.clone());
                }
            }
        }
        let parts: Vec<String> = m
            .blocks
            .iter()
            .filter_map(|b| match b {
                Block::ToolResult { id, content, error } => Some(format!(
                    "{}={}{}",
                    names.get(id).map(String::as_str).unwrap_or("?"),
                    if *error { "error: " } else { "" },
                    content.trim()
                )),
                _ => None,
            })
            .collect();
        r.text = format!("[mock-llm] done: {}", parts.join("; "));
    } else {
        let text = last.map(Message::text).unwrap_or_default();
        let calls: Vec<(String, String, Json)> = if req.tools.is_empty() {
            Vec::new()
        } else {
            text.lines()
                .filter_map(|l| {
                    let rest = l.trim().strip_prefix("TOOL ")?;
                    let (name, args) = rest.split_once(' ').unwrap_or((rest, "{}"));
                    Some((name.trim().to_string(), parse_args(args)))
                })
                .enumerate()
                .map(|(i, (n, a))| (format!("mock_call_{}_{i}", req.messages.len()), n, a))
                .collect()
        };
        if calls.is_empty() {
            let users: Vec<&Message> = req
                .messages
                .iter()
                .filter(|m| m.role == Role::User && !m.has_tool_results())
                .collect();
            let turns = users.len();
            r.text = if turns > 1 {
                format!(
                    "[mock-llm] {text} (turn {turns}; first: {})",
                    clip(&users[0].text(), 60)
                )
            } else {
                format!("[mock-llm] {text}")
            };
        } else {
            r.calls = calls;
            r.stop = "tool_use".into();
        }
    }
    r.output_tokens = estimate_tokens(r.text.len() + 16 * r.calls.len());
    r
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    fn ep(provider: Provider, base: &str) -> Endpoint {
        Endpoint {
            provider,
            model: "m1".into(),
            base_url: base.into(),
            api_key: Some("sk-secret-123".into()),
            max_tokens: 256,
            temperature: Some(0.5),
            timeout: Duration::from_secs(5),
            retries: 2,
            stream: false,
            cmd: None,
            node: String::new(),
            task: 0,
        }
    }

    /// 本地假服务器：按顺序回给每个连接一段原始 HTTP 响应，记下收到的请求。
    fn fake(responses: Vec<String>) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen2 = seen.clone();
        std::thread::spawn(move || {
            for resp in responses {
                let Ok((mut s, _)) = l.accept() else { return };
                let seen2 = seen2.clone();
                // 每个连接一个线程：慢的那个不挡住后面的
                std::thread::spawn(move || {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    // 读到请求头 + Content-Length 那么长的请求体
                    loop {
                        let n = s.read(&mut tmp).unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        let txt = String::from_utf8_lossy(&buf).to_string();
                        if let Some(i) = txt.find("\r\n\r\n") {
                            let len = txt[..i]
                                .lines()
                                .find_map(|l| {
                                    l.to_ascii_lowercase()
                                        .strip_prefix("content-length:")
                                        .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                                })
                                .unwrap_or(0);
                            if buf.len() >= i + 4 + len {
                                break;
                            }
                        }
                    }
                    seen2
                        .lock()
                        .unwrap()
                        .push(String::from_utf8_lossy(&buf).to_string());
                    if resp == "SLEEP" {
                        std::thread::sleep(Duration::from_secs(3));
                        return;
                    }
                    let _ = s.write_all(resp.as_bytes());
                });
            }
        });
        (format!("http://{addr}"), seen)
    }

    fn ok_json(body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
    }

    fn req<'a>(msgs: &'a [Message], tools: &'a [ToolSpec]) -> Request<'a> {
        Request {
            system: Some("be brief"),
            messages: msgs,
            tools,
            trace: "t1",
        }
    }

    fn kv_tool() -> ToolSpec {
        ToolSpec {
            name: "kv_get".into(),
            description: "read".into(),
            schema: Json::parse(
                r#"{"type":"object","properties":{"key":{"type":"string"}},"required":["key"]}"#,
            )
            .unwrap(),
        }
    }

    #[test]
    fn cmd_tool_calls() {
        let r = cmd_reply("thinking\nTOOL kv_get {\"key\":\"a\"}\nTOOL clock", 3);
        assert_eq!(r.stop, "tool_use");
        assert_eq!(r.calls.len(), 2);
        assert_eq!(r.calls[0].0, "cmd_call_3_0");
        assert_eq!(r.calls[0].2.to_string(), r#"{"key":"a"}"#);
        assert_eq!(r.text, "thinking");
        let r = cmd_reply(
            r#"{"tool_calls":[{"function":{"name":"x","arguments":"{\"n\":1}"}}],"text":"hm"}"#,
            1,
        );
        assert_eq!((r.calls[0].1.as_str(), r.text.as_str()), ("x", "hm"));
        assert_eq!(r.calls[0].2.to_string(), r#"{"n":1}"#);
        let r = cmd_reply(
            r#"{"content":[{"type":"tool_use","id":"t1","name":"y","input":{}}],"stop_reason":"tool_use","usage":{"input_tokens":5,"output_tokens":2}}"#,
            1,
        );
        assert_eq!((r.calls[0].0.as_str(), r.input_tokens), ("t1", 5));
        let r = cmd_reply("just the answer", 1);
        assert!(r.calls.is_empty() && r.text == "just the answer");
        // 命令看得到工具定义和完整的请求
        let mut e = ep(Provider::Cmd, "");
        e.cmd = Some(r#"test -f "$AK_LLM_REQUEST" && grep -q '"tools"' "$AK_LLM_REQUEST" && echo "$AK_LLM_TOOLS" | grep -q kv_get && echo 'TOOL kv_get {"key":"z"}'"#.into());
        let tools = vec![ToolSpec {
            name: "kv_get".into(),
            description: "read".into(),
            schema: Json::parse(r#"{"type":"object"}"#).unwrap(),
        }];
        let msgs = vec![Message::user("go")];
        let r = cmd(
            &e,
            &Request {
                system: None,
                messages: &msgs,
                tools: &tools,
                trace: "t",
            },
        )
        .unwrap();
        assert_eq!(r.calls.len(), 1, "{r:?}");
        assert!(r.input_tokens > 0);
    }

    #[test]
    fn anthropic_body_and_reply() {
        let msgs = vec![
            Message::user("hi"),
            Message {
                role: Role::Assistant,
                blocks: vec![
                    Block::Text("let me look".into()),
                    Block::ToolUse {
                        id: "tu1".into(),
                        name: "kv_get".into(),
                        input: Json::parse(r#"{"key":"a"}"#).unwrap(),
                    },
                ],
            },
            Message {
                role: Role::User,
                blocks: vec![Block::ToolResult {
                    id: "tu1".into(),
                    content: "42".into(),
                    error: false,
                }],
            },
        ];
        let tools = vec![kv_tool()];
        let b = anthropic_body(&ep(Provider::Anthropic, ""), &req(&msgs, &tools));
        let j = Json::parse(&b).unwrap();
        assert_eq!(j.get("system").and_then(Json::str), Some("be brief"));
        assert_eq!(j.get("max_tokens").and_then(Json::u64), Some(256));
        assert_eq!(
            j.at(&["tools"]).and_then(Json::arr).unwrap()[0]
                .get("input_schema")
                .and_then(|s| s.get("type"))
                .and_then(Json::str),
            Some("object")
        );
        let m = j.get("messages").and_then(Json::arr).unwrap();
        assert_eq!(m.len(), 3);
        assert!(b.contains(r#""type":"tool_result","tool_use_id":"tu1","content":"42""#));
        let r = parse_anthropic(r#"{"content":[{"type":"text","text":"ok"},{"type":"tool_use","id":"x","name":"kv_get","input":{"key":"b"}}],"stop_reason":"tool_use","usage":{"input_tokens":11,"output_tokens":7}}"#).unwrap();
        assert_eq!(r.text, "ok");
        assert_eq!(r.calls[0].1, "kv_get");
        assert_eq!(r.calls[0].2.get("key").and_then(Json::str), Some("b"));
        assert_eq!((r.input_tokens, r.output_tokens), (11, 7));
    }

    #[test]
    fn openai_body_and_reply() {
        let msgs = vec![
            Message::user("hi"),
            Message {
                role: Role::Assistant,
                blocks: vec![Block::ToolUse {
                    id: "c1".into(),
                    name: "kv_get".into(),
                    input: Json::parse(r#"{"key":"a"}"#).unwrap(),
                }],
            },
            Message {
                role: Role::User,
                blocks: vec![Block::ToolResult {
                    id: "c1".into(),
                    content: "nope".into(),
                    error: true,
                }],
            },
        ];
        let tools = vec![kv_tool()];
        let b = openai_body(&ep(Provider::OpenAi, ""), &req(&msgs, &tools));
        let j = Json::parse(&b).unwrap();
        let m = j.get("messages").and_then(Json::arr).unwrap();
        // system + user + assistant(tool_calls) + tool
        assert_eq!(m.len(), 4);
        assert_eq!(m[0].get("role").and_then(Json::str), Some("system"));
        assert_eq!(m[2].get("content"), Some(&Json::Null));
        assert_eq!(
            m[2].at(&["tool_calls"]).and_then(Json::arr).unwrap()[0]
                .at(&["function", "arguments"])
                .and_then(Json::str),
            Some(r#"{"key":"a"}"#)
        );
        assert_eq!(m[3].get("role").and_then(Json::str), Some("tool"));
        assert_eq!(m[3].get("content").and_then(Json::str), Some("error: nope"));
        let r = parse_openai(r#"{"choices":[{"message":{"role":"assistant","content":null,"tool_calls":[{"id":"c2","type":"function","function":{"name":"kv_get","arguments":"{\"key\":\"z\"}"}}]},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":5,"completion_tokens":3}}"#).unwrap();
        assert_eq!(r.calls[0].2.get("key").and_then(Json::str), Some("z"));
        assert_eq!(r.stop, "tool_calls");
        assert_eq!(r.input_tokens, 5);
    }

    #[test]
    fn sse_parser_and_stream_accumulators() {
        let mut p = SseParser::default();
        assert_eq!(p.line("event: ping"), None);
        assert_eq!(p.line("data: {\"a\":"), None);
        assert_eq!(p.line("data: 1}"), None);
        assert_eq!(
            p.line(""),
            Some(("ping".to_string(), "{\"a\":\n1}".to_string()))
        );
        assert_eq!(p.line(": comment"), None);
        let mut acc = StreamAcc::default();
        let mut got = String::new();
        for d in [
            r#"{"type":"message_start","message":{"usage":{"input_tokens":9,"output_tokens":1}}}"#,
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hel"}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"lo"}}"#,
            r#"{"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"t9","name":"kv_get","input":{}}}"#,
            r#"{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"key\":"}}"#,
            r#"{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"\"q\"}"}}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":12}}"#,
            r#"{"type":"message_stop"}"#,
        ] {
            acc.anthropic(d, &mut |t| got.push_str(t));
        }
        assert!(acc.done);
        let r = acc.finish();
        assert_eq!(got, "Hello");
        assert_eq!(r.text, "Hello");
        assert_eq!(
            r.calls,
            vec![(
                "t9".into(),
                "kv_get".into(),
                Json::parse(r#"{"key":"q"}"#).unwrap()
            )]
        );
        assert_eq!(
            (r.input_tokens, r.output_tokens, r.stop.as_str()),
            (9, 12, "tool_use")
        );

        let mut acc = StreamAcc::default();
        let mut got = String::new();
        for d in [
            r#"{"choices":[{"index":0,"delta":{"role":"assistant","content":"Hi"},"finish_reason":null}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"c1","type":"function","function":{"name":"kv_set","arguments":"{\"key\":\"a\","}}]},"finish_reason":null}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"value\":\"1\"}"}}]},"finish_reason":null}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":1,"id":"c2","function":{"name":"kv_get","arguments":"{\"key\":\"b\"}"}}]},"finish_reason":"tool_calls"}]}"#,
            r#"{"choices":[],"usage":{"prompt_tokens":20,"completion_tokens":4}}"#,
            "[DONE]",
        ] {
            acc.openai(d, &mut |t| got.push_str(t));
        }
        let r = acc.finish();
        assert_eq!(got, "Hi");
        assert_eq!(r.calls.len(), 2);
        assert_eq!(r.calls[0].2.get("value").and_then(Json::str), Some("1"));
        assert_eq!(r.calls[1].1, "kv_get");
        assert_eq!((r.input_tokens, r.output_tokens), (20, 4));
    }

    #[test]
    fn retries_429_then_succeeds_and_never_leaks_the_key() {
        let b = r#"{"error":{"message":"slow down"}}"#;
        let busy = format!(
            "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 0\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{b}",
            b.len()
        );
        let good = ok_json(
            r#"{"choices":[{"message":{"content":"fine"},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":1}}"#,
        );
        let (base, seen) = fake(vec![busy, good]);
        let e = ep(Provider::OpenAi, &base);
        let msgs = vec![Message::user("q")];
        let mut retries = Vec::new();
        let r = complete(&e, &req(&msgs, &[]), &mut |_| {}, &mut |f| {
            retries.push(f.kind)
        })
        .unwrap();
        assert_eq!(r.text, "fine");
        assert_eq!(r.attempts, 2);
        assert_eq!(retries, vec!["http_429"]);
        let seen = seen.lock().unwrap();
        assert!(seen[0].starts_with("POST /chat/completions HTTP/1.1\r\n"));
        assert!(seen[0].contains("Authorization: Bearer sk-secret-123\r\n"));
        assert!(!format!("{e:?}").contains("sk-secret"));
    }

    #[test]
    fn non_retryable_errors_stop_at_once() {
        let b = r#"{"error":{"message":"invalid x-api-key"}}"#;
        let bad = format!(
            "HTTP/1.1 401 Unauthorized\r\nContent-Length: {}\r\n\r\n{b}",
            b.len()
        );
        let (base, seen) = fake(vec![bad.clone(), bad]);
        let e = ep(Provider::Anthropic, &base);
        let msgs = vec![Message::user("q")];
        let f = complete(&e, &req(&msgs, &[]), &mut |_| {}, &mut |_| {}).unwrap_err();
        assert_eq!(f.kind, "http_4xx");
        assert!(f.msg.contains("HTTP 401: invalid x-api-key"), "{}", f.msg);
        assert_eq!(seen.lock().unwrap().len(), 1);
        let s = &seen.lock().unwrap()[0];
        assert!(s.starts_with("POST /v1/messages HTTP/1.1\r\n"));
        assert!(s.contains("x-api-key: sk-secret-123\r\n"));
        assert!(s.contains("anthropic-version: 2023-06-01\r\n"));
    }

    #[test]
    fn timeout_is_retried() {
        let good = ok_json(
            r#"{"content":[{"type":"text","text":"late"}],"stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":1}}"#,
        );
        let (base, _) = fake(vec!["SLEEP".into(), good]);
        let mut e = ep(Provider::Anthropic, &base);
        e.timeout = Duration::from_millis(700);
        let msgs = vec![Message::user("q")];
        let n = AtomicUsize::new(0);
        let r = complete(&e, &req(&msgs, &[]), &mut |_| {}, &mut |f| {
            assert_eq!(f.kind, "timeout");
            n.fetch_add(1, Ordering::SeqCst);
        })
        .unwrap();
        assert_eq!(r.text, "late");
        assert_eq!(n.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn streams_chunked_sse() {
        let events = [
            r#"{"choices":[{"delta":{"content":"one "}}]}"#,
            r#"{"choices":[{"delta":{"content":"two"},"finish_reason":"stop"}]}"#,
            r#"{"choices":[],"usage":{"prompt_tokens":2,"completion_tokens":2}}"#,
            "[DONE]",
        ];
        let mut body = String::new();
        for e in events {
            let ev = format!("data: {e}\n\n");
            body.push_str(&format!("{:x}\r\n{ev}\r\n", ev.len()));
        }
        body.push_str("0\r\n\r\n");
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{body}"
        );
        let (base, seen) = fake(vec![resp]);
        let mut e = ep(Provider::OpenAi, &base);
        e.stream = true;
        let msgs = vec![Message::user("q")];
        let mut deltas = Vec::new();
        let r = complete(
            &e,
            &req(&msgs, &[]),
            &mut |t| deltas.push(t.to_string()),
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(deltas, vec!["one ", "two"]);
        assert_eq!(r.text, "one two");
        assert_eq!(r.output_tokens, 2);
        assert!(seen.lock().unwrap()[0].contains(r#""stream":true"#));
    }

    #[test]
    fn mock_drives_tools() {
        let tools = vec![kv_tool()];
        let msgs = vec![Message::user(
            "do it\nTOOL kv_get {\"key\":\"a\"}\nTOOL kv_get {\"key\":\"b\"}",
        )];
        let r = mock(&req(&msgs, &tools));
        assert_eq!(r.calls.len(), 2);
        let mut msgs = msgs;
        msgs.push(Message {
            role: Role::Assistant,
            blocks: r
                .calls
                .iter()
                .map(|(id, n, a)| Block::ToolUse {
                    id: id.clone(),
                    name: n.clone(),
                    input: a.clone(),
                })
                .collect(),
        });
        msgs.push(Message {
            role: Role::User,
            blocks: r
                .calls
                .iter()
                .map(|(id, ..)| Block::ToolResult {
                    id: id.clone(),
                    content: format!("v-{id}"),
                    error: false,
                })
                .collect(),
        });
        let r2 = mock(&req(&msgs, &tools));
        assert!(r2.calls.is_empty());
        assert!(r2
            .text
            .starts_with("[mock-llm] done: kv_get=v-mock_call_1_0; kv_get=v-"));
        // 没有工具时原样回问题（ask 的老行为）
        let one = vec![Message::user("plan?")];
        assert_eq!(
            mock(&Request {
                system: None,
                messages: &one,
                tools: &[],
                trace: ""
            })
            .text,
            "[mock-llm] plan?"
        );
    }

    #[test]
    fn urls() {
        assert_eq!(
            split_url("https://api.x.com/v1").unwrap(),
            (true, "api.x.com".into(), 443, "/v1".into())
        );
        assert_eq!(
            split_url("http://127.0.0.1:9/").unwrap(),
            (false, "127.0.0.1".into(), 9, "/".into())
        );
        assert!(split_url("ftp://x").is_err());
    }
}
