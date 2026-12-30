//! MCP（Model Context Protocol）客户端。三种传输：
//!
//! - **Streamable HTTP**（`http://` / `https://`）：JSON-RPC 2.0 用 POST 发过去，响应是 `application/json`
//!   或者 `text/event-stream`（SSE 里的 JSON-RPC 消息，服务器在回答之前还可以在同一条流里发通知和请求）。
//!   服务器给了 `Mcp-Session-Id` 就在后面的请求里带上。`initialize` 的 POST 回 404 / 405 时按规范退回老的传输。
//! - **老的 HTTP+SSE**（`sse+http://` / `sse+https://`，或者上面的自动退回）：先 GET 一条 SSE 流，
//!   第一个 `endpoint` 事件给出 POST 的地址，之后的请求 POST 过去（回 202），回答、通知和服务器的请求都从
//!   GET 的流里来。
//! - **stdio**（`stdio:名字`）：akd 起一个子进程，一行一个 JSON-RPC 消息走它的 stdin / stdout。命令只能由
//!   集群管理员在 `ak-system/ak-model` 的 `mcpStdio` 里登记（`名字=命令 参数…`），命名空间和 Pod 只能按名字引用，
//!   不能自己给命令（子进程跑在 akd 这台机器上，权限是 akd 的）。环境变量只留 `PATH`、`HOME`。会话结束（最后一个
//!   克隆放掉）时子进程被杀掉。
//!
//! 服务器发来的通知：`notifications/tools/list_changed`（harness 在下一轮重新列工具）、`notifications/message`
//! （日志）、`notifications/progress`、`notifications/resources/*` 记下来，harness 写进执行记录。服务器发来的
//! 请求：`ping`、`roots/list`（空）、`sampling/createMessage`（Pod 允许时由 harness 用 Pod 自己的模型配置回答，
//! 记进 Pod 的账本、受预算限制；不允许时回错误）、`elicitation/create`（一律 decline：没有人在终端前）。
//! 服务器声明了 `resources` / `prompts` 能力时，harness 给模型多几个工具（列出和读取资源、列出和取提示词）。
use crate::json::{esc, Json};
use crate::model::{request, SseParser, ToolSpec};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

pub const PROTOCOL: &str = "2025-06-18";

/// `sampling/createMessage` 的回答方：参数 → 结果（`{"role","content","model","stopReason"}`）
pub type Sampler = dyn Fn(&Json) -> Result<Json, String> + Send + Sync;

/// 服务器声明的能力
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ServerCaps {
    pub tools: bool,
    pub resources: bool,
    pub prompts: bool,
    pub logging: bool,
}

/// 通知和服务器请求的处理（几个克隆共用）
#[derive(Default)]
struct Handler {
    notes: Mutex<Vec<String>>,
    tools_changed: AtomicBool,
    sampler: Mutex<Option<Arc<Sampler>>>,
}

impl Handler {
    fn note(&self, s: String) {
        let mut n = self.notes.lock().unwrap();
        if n.len() < 200 {
            n.push(s);
        }
    }
    /// 服务器的通知
    fn notification(&self, method: &str, params: Option<&Json>) {
        let p = params.cloned().unwrap_or(Json::Null);
        match method {
            "notifications/tools/list_changed" => {
                self.tools_changed.store(true, Ordering::SeqCst);
                self.note("tools/list_changed".into());
            }
            "notifications/message" => {
                let level = p.get("level").and_then(Json::str).unwrap_or("info");
                let data = match p.get("data") {
                    Some(Json::Str(s)) => s.clone(),
                    Some(d) => d.to_string(),
                    None => String::new(),
                };
                self.note(format!("log {level}: {}", crate::model::clip(&data, 300)));
            }
            "notifications/progress" => self.note(format!(
                "progress {}/{}",
                p.get("progress").map(|x| x.to_string()).unwrap_or_default(),
                p.get("total").map(|x| x.to_string()).unwrap_or("?".into())
            )),
            m if m.starts_with("notifications/resources/") => self.note(format!(
                "{} {}",
                &m["notifications/".len()..],
                p.get("uri").and_then(Json::str).unwrap_or("")
            )),
            _ => {}
        }
    }
    /// 服务器的请求：返回 JSON-RPC 的回答
    fn request(&self, id: &Json, method: &str, params: Option<&Json>) -> String {
        let ok = |r: &str| format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{r}}}"#);
        let err = |c: i64, m: &str| {
            format!(
                r#"{{"jsonrpc":"2.0","id":{id},"error":{{"code":{c},"message":{}}}}}"#,
                esc(m)
            )
        };
        match method {
            "ping" => ok("{}"),
            "roots/list" => ok(r#"{"roots":[]}"#),
            "elicitation/create" => {
                self.note("elicitation declined (no user at a terminal)".into());
                ok(r#"{"action":"decline"}"#)
            }
            "sampling/createMessage" => {
                let sampler = self.sampler.lock().unwrap().clone();
                match sampler {
                    None => err(-32601, "sampling is not enabled for this pod"),
                    Some(f) => match f(params.unwrap_or(&Json::Null)) {
                        Ok(r) => {
                            self.note("sampling/createMessage answered".into());
                            ok(&r.to_string())
                        }
                        Err(e) => {
                            self.note(format!("sampling/createMessage failed: {e}"));
                            err(-1, &e)
                        }
                    },
                }
            }
            _ => err(
                -32601,
                &format!("method {method} is not supported by this client"),
            ),
        }
    }
}

/// 回答按编号分给等着的调用（老的 SSE 传输和 stdio 用：回答都从一条流里来）
#[derive(Default)]
struct Mux {
    pending: Mutex<BTreeMap<u64, mpsc::Sender<Json>>>,
    /// 流断了：等着的调用别再等
    closed: AtomicBool,
    why: Mutex<String>,
}

impl Mux {
    fn close(&self, why: &str) {
        *self.why.lock().unwrap() = why.to_string();
        self.closed.store(true, Ordering::SeqCst);
        // 等着的一方收到 Disconnected
        self.pending.lock().unwrap().clear();
    }
}

/// 一条流上来的一条消息：回答交给等着的调用；通知和请求交给 handler（请求开个线程回答，免得挡住读）
fn dispatch(j: Json, mux: &Arc<Mux>, h: &Arc<Handler>, reply: Arc<dyn Fn(String) + Send + Sync>) {
    let method = j.get("method").and_then(Json::str).map(String::from);
    match (method, j.get("id")) {
        (Some(m), Some(id)) => {
            let (h, id, params) = (h.clone(), id.clone(), j.get("params").cloned());
            std::thread::spawn(move || reply(h.request(&id, &m, params.as_ref())));
        }
        (Some(m), None) => h.notification(&m, j.get("params")),
        (None, Some(id)) => {
            if let Some(n) = id.u64() {
                if let Some(tx) = mux.pending.lock().unwrap().remove(&n) {
                    let _ = tx.send(j);
                }
            }
        }
        _ => {}
    }
}

/// stdio 传输：子进程
struct Stdio {
    child: Mutex<std::process::Child>,
    stdin: Mutex<std::process::ChildStdin>,
}

impl Drop for Stdio {
    fn drop(&mut self) {
        let mut c = self.child.lock().unwrap();
        let _ = c.kill();
        let _ = c.wait();
    }
}

/// 老的 HTTP+SSE 传输：POST 的地址（从 GET 流的 endpoint 事件来）
struct Sse {
    endpoint: Mutex<Option<String>>,
    stop: AtomicBool,
}

impl Drop for Sse {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

enum Transport {
    Http,
    Sse(Arc<Sse>, Arc<Mux>),
    Stdio(Arc<Stdio>, Arc<Mux>),
}

#[derive(Clone)]
pub struct Session {
    pub name: String,
    pub url: String,
    pub session: Option<String>,
    /// NetworkPolicy 的出站白名单（Pod 的；None 不限）
    pub egress: Option<String>,
    /// JSON-RPC 编号：克隆出来的会话（并行调用）共用一个计数器
    next_id: Arc<AtomicU64>,
    pub trace: String,
    /// 服务器的能力（initialize 以后）
    pub caps: ServerCaps,
    transport: Arc<Mutex<Transport>>,
    handler: Arc<Handler>,
    /// stdio 的命令（还没起进程时）
    command: Option<Vec<String>>,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("name", &self.name)
            .field("url", &self.url)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct McpTool {
    pub name: String,
    pub description: String,
    pub schema: Json,
}

const TIMEOUT: Duration = Duration::from_secs(30);
/// 老的 SSE 传输的 GET 流最长开多久
const SSE_LIFETIME: Duration = Duration::from_secs(1800);

/// 资源、提示词这些不是服务器工具的调用在路由里的名字（不会和真的工具名撞：工具名里没有 NUL）
pub const LIST_RESOURCES: &str = "\u{0}resources/list";
pub const READ_RESOURCE: &str = "\u{0}resources/read";
pub const LIST_PROMPTS: &str = "\u{0}prompts/list";
pub const GET_PROMPT: &str = "\u{0}prompts/get";

/// 命令行按空白分开，双引号里的空白不算
pub fn split_command(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let (mut q, mut any) = (false, false);
    for c in s.chars() {
        match c {
            '"' => {
                q = !q;
                any = true;
            }
            c if c.is_whitespace() && !q => {
                if any || !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
                any = false;
            }
            c => cur.push(c),
        }
    }
    if any || !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// 地址的根（`scheme://host:port`），老的 SSE 传输的相对地址按它补全
fn origin(url: &str) -> String {
    match url.find("://") {
        Some(i) => {
            let rest = &url[i + 3..];
            let end = rest.find('/').unwrap_or(rest.len());
            url[..i + 3 + end].to_string()
        }
        None => url.to_string(),
    }
}

impl Session {
    /// `http(s)://`（Streamable HTTP）或 `sse+http(s)://`（老的 HTTP+SSE）
    pub fn new(name: &str, url: &str, egress: Option<String>, trace: &str) -> Session {
        Session {
            name: name.into(),
            url: url.into(),
            session: None,
            egress,
            next_id: Default::default(),
            trace: trace.into(),
            caps: ServerCaps::default(),
            transport: Arc::new(Mutex::new(Transport::Http)),
            handler: Default::default(),
            command: None,
        }
    }

    /// stdio 传输：`initialize` 时起子进程
    pub fn stdio(name: &str, command: &str, trace: &str) -> Session {
        let mut s = Session::new(name, &format!("stdio:{name}"), None, trace);
        s.command = Some(split_command(command));
        s
    }

    /// Pod 允许时，服务器的 `sampling/createMessage` 由它回答
    pub fn set_sampler(&self, f: Arc<Sampler>) {
        *self.handler.sampler.lock().unwrap() = Some(f);
    }

    /// 取走服务器发来的通知（给人看的一行一条）
    pub fn take_notes(&self) -> Vec<String> {
        std::mem::take(&mut *self.handler.notes.lock().unwrap())
    }

    /// 服务器说工具列表变了（取一次就清掉）
    pub fn tools_changed(&self) -> bool {
        self.handler.tools_changed.swap(false, Ordering::SeqCst)
    }

    fn start_stdio(&mut self) -> Result<(), String> {
        let argv = self.command.clone().unwrap_or_default();
        let Some((prog, args)) = argv.split_first() else {
            return Err(format!("MCP server {}: empty command", self.name));
        };
        let mut cmd = std::process::Command::new(prog);
        cmd.args(args)
            .env_clear()
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        for k in ["PATH", "HOME"] {
            if let Ok(v) = std::env::var(k) {
                cmd.env(k, v);
            }
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("MCP server {}: cannot start {prog}: {e}", self.name))?;
        let stdin = child.stdin.take().ok_or("no stdin")?;
        let stdout = child.stdout.take().ok_or("no stdout")?;
        let stderr = child.stderr.take();
        let io = Arc::new(Stdio {
            child: Mutex::new(child),
            stdin: Mutex::new(stdin),
        });
        let mux: Arc<Mux> = Default::default();
        let (h, m2) = (self.handler.clone(), mux.clone());
        // 写回给子进程（服务器请求的回答）：拿弱引用，会话放掉以后不再写
        let weak = Arc::downgrade(&io);
        let reply: Arc<dyn Fn(String) + Send + Sync> = Arc::new(move |line: String| {
            if let Some(io) = weak.upgrade() {
                let mut w = io.stdin.lock().unwrap();
                let _ = w.write_all(line.as_bytes());
                let _ = w.write_all(b"\n");
                let _ = w.flush();
            }
        });
        let name = self.name.clone();
        std::thread::spawn(move || {
            let rd = BufReader::new(stdout);
            for line in rd.lines() {
                let Ok(line) = line else { break };
                let t = line.trim();
                if t.is_empty() {
                    continue;
                }
                match Json::parse(t) {
                    Ok(j) => dispatch(j, &m2, &h, reply.clone()),
                    Err(_) => h.note(format!(
                        "non-JSON line on stdout: {}",
                        crate::model::clip(t, 120)
                    )),
                }
            }
            m2.close(&format!("MCP server {name}: the process exited"));
        });
        // stderr 是服务器的日志：最后几行记下来
        if let Some(e) = stderr {
            let h = self.handler.clone();
            std::thread::spawn(move || {
                for line in BufReader::new(e).lines().map_while(Result::ok).take(50) {
                    h.note(format!("stderr: {}", crate::model::clip(&line, 200)));
                }
            });
        }
        *self.transport.lock().unwrap() = Transport::Stdio(io, mux);
        Ok(())
    }

    /// 老的 HTTP+SSE：GET 流开起来，等 endpoint 事件
    fn start_sse(&mut self, url: &str) -> Result<(), String> {
        let sse = Arc::new(Sse {
            endpoint: Mutex::new(None),
            stop: AtomicBool::new(false),
        });
        let mux: Arc<Mux> = Default::default();
        let (h, m2, s2) = (self.handler.clone(), mux.clone(), Arc::downgrade(&sse));
        let (url2, egress, name, trace) = (
            url.to_string(),
            self.egress.clone(),
            self.name.clone(),
            self.trace.clone(),
        );
        let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();
        // 服务器请求的回答 POST 到 endpoint
        let s3 = Arc::downgrade(&sse);
        let (eg2, tr2) = (self.egress.clone(), self.trace.clone());
        let reply: Arc<dyn Fn(String) + Send + Sync> = Arc::new(move |line: String| {
            let Some(s) = s3.upgrade() else { return };
            let Some(ep) = s.endpoint.lock().unwrap().clone() else {
                return;
            };
            let _ = request(
                "POST",
                &ep,
                &[
                    ("Content-Type", "application/json".into()),
                    ("X-AK-Trace-Id", tr2.clone()),
                ],
                &line,
                Instant::now() + TIMEOUT,
                eg2.as_deref(),
                None,
            );
        });
        std::thread::spawn(move || {
            let mut parser = SseParser::default();
            let mut ready = Some(ready_tx);
            let base = origin(&url2);
            let mut on_line = |l: &str| -> bool {
                let Some(s) = s2.upgrade() else { return false };
                if s.stop.load(Ordering::SeqCst) {
                    return false;
                }
                if let Some((ev, data)) = parser.line(l) {
                    if ev == "endpoint" {
                        let d = data.trim();
                        let ep = if d.starts_with("http://") || d.starts_with("https://") {
                            d.to_string()
                        } else if d.starts_with('/') {
                            format!("{base}{d}")
                        } else {
                            format!("{base}/{d}")
                        };
                        // 只认同一个服务器（防止流把请求引到别处）
                        if origin(&ep) != base {
                            if let Some(r) = ready.take() {
                                let _ = r.send(Err(format!(
                                    "MCP server {name}: endpoint {ep} is on another origin"
                                )));
                            }
                            return false;
                        }
                        *s.endpoint.lock().unwrap() = Some(ep);
                        if let Some(r) = ready.take() {
                            let _ = r.send(Ok(()));
                        }
                    } else if let Ok(j) = Json::parse(&data) {
                        dispatch(j, &m2, &h, reply.clone());
                    }
                }
                true
            };
            let r = request(
                "GET",
                &url2,
                &[
                    ("Accept", "text/event-stream".into()),
                    ("X-AK-Trace-Id", trace),
                ],
                "",
                Instant::now() + SSE_LIFETIME,
                egress.as_deref(),
                Some(&mut on_line),
            );
            let why = match &r {
                Ok(resp) if !(200..300).contains(&resp.code) => {
                    format!("MCP server {name}: HTTP {} on the SSE stream", resp.code)
                }
                Ok(_) => format!("MCP server {name}: the SSE stream ended"),
                Err(f) => format!("MCP server {name}: {}", f.msg),
            };
            if let Some(r) = ready.take() {
                let _ = r.send(Err(why.clone()));
            }
            m2.close(&why);
        });
        match ready_rx.recv_timeout(TIMEOUT) {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return Err(e),
            Err(_) => return Err(format!("MCP server {}: no endpoint event", self.name)),
        }
        *self.transport.lock().unwrap() = Transport::Sse(sse, mux);
        Ok(())
    }

    /// 经流式传输（stdio / 老的 SSE）发一条消息；`want` 是要等的回答编号
    fn send_stream(&mut self, body: &str, want: Option<u64>) -> Result<Option<Json>, String> {
        let (mux, rx) = {
            let t = self.transport.lock().unwrap();
            let mux = match &*t {
                Transport::Stdio(_, m) | Transport::Sse(_, m) => m.clone(),
                Transport::Http => unreachable!(),
            };
            if mux.closed.load(Ordering::SeqCst) {
                return Err(mux.why.lock().unwrap().clone());
            }
            let rx = want.map(|id| {
                let (tx, rx) = mpsc::channel();
                mux.pending.lock().unwrap().insert(id, tx);
                rx
            });
            match &*t {
                Transport::Stdio(io, _) => {
                    let mut w = io.stdin.lock().unwrap();
                    w.write_all(body.as_bytes())
                        .and_then(|_| w.write_all(b"\n"))
                        .and_then(|_| w.flush())
                        .map_err(|e| format!("MCP server {}: write: {e}", self.name))?;
                }
                Transport::Sse(sse, _) => {
                    let ep = sse.endpoint.lock().unwrap().clone().unwrap_or_default();
                    let resp = request(
                        "POST",
                        &ep,
                        &[
                            ("Content-Type", "application/json".into()),
                            ("X-AK-Trace-Id", self.trace.clone()),
                        ],
                        body,
                        Instant::now() + TIMEOUT,
                        self.egress.as_deref(),
                        None,
                    )
                    .map_err(|f| format!("MCP server {}: {}", self.name, f.msg))?;
                    if !(200..300).contains(&resp.code) {
                        return Err(format!(
                            "MCP server {}: HTTP {}: {}",
                            self.name,
                            resp.code,
                            crate::model::clip(resp.body.trim(), 200)
                        ));
                    }
                }
                Transport::Http => unreachable!(),
            }
            (mux, rx)
        };
        let Some(rx) = rx else { return Ok(None) };
        match rx.recv_timeout(TIMEOUT) {
            Ok(j) => Ok(Some(j)),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if let Some(id) = want {
                    mux.pending.lock().unwrap().remove(&id);
                }
                Err(format!("MCP server {}: no response", self.name))
            }
            Err(_) => Err(mux.why.lock().unwrap().clone()),
        }
    }

    fn post(&mut self, body: &str, want: Option<u64>) -> Result<Option<Json>, String> {
        let streaming = !matches!(&*self.transport.lock().unwrap(), Transport::Http);
        let found = if streaming {
            self.send_stream(body, want)?
        } else {
            self.post_http(body, want)?
        };
        if want.is_none() {
            return Ok(None);
        }
        let j = found.ok_or_else(|| format!("MCP server {}: no response", self.name))?;
        if let Some(e) = j.get("error") {
            return Err(format!(
                "MCP server {}: {}",
                self.name,
                e.get("message").and_then(Json::str).unwrap_or("error")
            ));
        }
        Ok(j.get("result").cloned())
    }

    /// Streamable HTTP：一次 POST；回答可能在 SSE 里，前面还可能有服务器的通知和请求
    fn post_http(&mut self, body: &str, want: Option<u64>) -> Result<Option<Json>, String> {
        let mut headers: Vec<(&str, String)> = vec![
            ("Content-Type", "application/json".into()),
            ("Accept", "application/json, text/event-stream".into()),
            ("MCP-Protocol-Version", PROTOCOL.into()),
            ("X-AK-Trace-Id", self.trace.clone()),
        ];
        if let Some(s) = &self.session {
            headers.push(("Mcp-Session-Id", s.clone()));
        }
        let mut parser = SseParser::default();
        let mut found: Option<Json> = None;
        let (url, egress, sid, name, trace) = (
            self.url.clone(),
            self.egress.clone(),
            self.session.clone(),
            self.name.clone(),
            self.trace.clone(),
        );
        let handler = self.handler.clone();
        let resp = {
            let mut on_line = |l: &str| -> bool {
                if let Some((_, data)) = parser.line(l) {
                    if let Ok(j) = Json::parse(&data) {
                        let method = j.get("method").and_then(Json::str).map(String::from);
                        match (method, j.get("id")) {
                            (Some(m), Some(id)) => {
                                // 服务器的请求：回答另 POST 一次（服务器在等它才往下做）
                                let line = handler.request(id, &m, j.get("params"));
                                let mut h2: Vec<(&str, String)> = vec![
                                    ("Content-Type", "application/json".into()),
                                    ("Accept", "application/json, text/event-stream".into()),
                                    ("MCP-Protocol-Version", PROTOCOL.into()),
                                    ("X-AK-Trace-Id", trace.clone()),
                                ];
                                if let Some(s) = &sid {
                                    h2.push(("Mcp-Session-Id", s.clone()));
                                }
                                let _ = request(
                                    "POST",
                                    &url,
                                    &h2,
                                    &line,
                                    Instant::now() + TIMEOUT,
                                    egress.as_deref(),
                                    None,
                                );
                            }
                            (Some(m), None) => handler.notification(&m, j.get("params")),
                            _ => {
                                if want.is_some() && j.get("id").and_then(Json::u64) == want {
                                    found = Some(j);
                                    return false;
                                }
                            }
                        }
                    }
                }
                true
            };
            request(
                "POST",
                &self.url,
                &headers,
                body,
                Instant::now() + TIMEOUT,
                self.egress.as_deref(),
                Some(&mut on_line),
            )
            .map_err(|f| format!("MCP server {name}: {}", f.msg))?
        };
        if let Some(sid) = resp.header("mcp-session-id") {
            self.session = Some(sid.to_string());
        }
        if !(200..300).contains(&resp.code) {
            return Err(format!(
                "MCP server {}: HTTP {}: {}",
                self.name,
                resp.code,
                crate::model::clip(resp.body.trim(), 200)
            ));
        }
        if want.is_none() {
            return Ok(None);
        }
        if found.is_none() && !resp.body.trim().is_empty() {
            let j = Json::parse(&resp.body)
                .map_err(|e| format!("MCP server {}: bad response: {e}", self.name))?;
            // 也可能是一批（数组）
            found = match j {
                Json::Arr(a) => a
                    .into_iter()
                    .find(|m| m.get("id").and_then(Json::u64) == want),
                j => Some(j),
            };
        }
        Ok(found)
    }

    fn call(&mut self, method: &str, params: &str) -> Result<Json, String> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
        let body =
            format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"{method}","params":{params}}}"#);
        Ok(self.post(&body, Some(id))?.unwrap_or(Json::Null))
    }

    /// initialize + notifications/initialized（stdio 先起进程；老的 SSE 先开流；Streamable HTTP 回 404 / 405
    /// 时退回老的 SSE）
    pub fn initialize(&mut self) -> Result<(), String> {
        if self.command.is_some() {
            if matches!(&*self.transport.lock().unwrap(), Transport::Http) {
                self.start_stdio()?;
            }
        } else if let Some(rest) = self.url.strip_prefix("sse+") {
            let rest = rest.to_string();
            self.start_sse(&rest)?;
        }
        let sampling = self.handler.sampler.lock().unwrap().is_some();
        let params = format!(
            r#"{{"protocolVersion":"{PROTOCOL}","capabilities":{{{}}},"clientInfo":{{"name":"akd","version":{}}}}}"#,
            if sampling { r#""sampling":{}"# } else { "" },
            esc(ak_proto::VERSION)
        );
        let r = match self.call("initialize", &params) {
            Ok(r) => r,
            Err(e)
                if self.command.is_none()
                    && !self.url.starts_with("sse+")
                    && (e.contains("HTTP 404") || e.contains("HTTP 405")) =>
            {
                // 规范里的向后兼容：Streamable HTTP 不认，就当它是老的 HTTP+SSE 服务器
                let url = self.url.clone();
                self.start_sse(&url)?;
                self.call("initialize", &params)?
            }
            Err(e) => return Err(e),
        };
        let c = r.get("capabilities");
        let has = |k: &str| c.and_then(|c| c.get(k)).is_some();
        self.caps = ServerCaps {
            tools: has("tools") || c.is_none(),
            resources: has("resources"),
            prompts: has("prompts"),
            logging: has("logging"),
        };
        self.post(
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            None,
        )?;
        Ok(())
    }

    /// 翻页列出（tools/list、resources/list、prompts/list），最多 10 页
    fn list_all(&mut self, method: &str, key: &str) -> Result<Vec<Json>, String> {
        let mut out = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..10 {
            let params = match &cursor {
                Some(c) => format!(r#"{{"cursor":{}}}"#, esc(c)),
                None => "{}".into(),
            };
            let r = self.call(method, &params)?;
            out.extend(
                r.get(key)
                    .and_then(Json::arr)
                    .unwrap_or(&[])
                    .iter()
                    .cloned(),
            );
            cursor = r.get("nextCursor").and_then(Json::str).map(String::from);
            if cursor.is_none() {
                break;
            }
        }
        Ok(out)
    }

    /// tools/list（跟着 nextCursor 翻页，最多 10 页）
    pub fn list_tools(&mut self) -> Result<Vec<McpTool>, String> {
        let mut out = Vec::new();
        for t in self.list_all("tools/list", "tools")? {
            let Some(name) = t.get("name").and_then(Json::str) else {
                continue;
            };
            out.push(McpTool {
                name: name.into(),
                description: t
                    .get("description")
                    .and_then(Json::str)
                    .unwrap_or("")
                    .into(),
                schema: t.get("inputSchema").cloned().unwrap_or_else(|| {
                    Json::parse(r#"{"type":"object","properties":{}}"#).unwrap()
                }),
            });
        }
        Ok(out)
    }

    /// 结果里的 content 变成文本
    fn content_text(r: &Json) -> String {
        let mut text = String::new();
        for c in r.get("content").and_then(Json::arr).unwrap_or(&[]) {
            if !text.is_empty() {
                text.push('\n');
            }
            match c.get("type").and_then(Json::str) {
                Some("text") => text.push_str(c.get("text").and_then(Json::str).unwrap_or("")),
                Some("resource") => {
                    let res = c.get("resource");
                    match res.and_then(|r| r.get("text")).and_then(Json::str) {
                        Some(t) => text.push_str(t),
                        None => text.push_str(&format!(
                            "[resource {}]",
                            res.and_then(|r| r.get("uri"))
                                .and_then(Json::str)
                                .unwrap_or("")
                        )),
                    }
                }
                Some(other) => text.push_str(&format!("[{other} content]")),
                None => {}
            }
        }
        text
    }

    /// tools/call：返回 (文本, 是不是错误)
    pub fn call_tool(&mut self, tool: &str, args: &Json) -> Result<(String, bool), String> {
        let params = format!(r#"{{"name":{},"arguments":{args}}}"#, esc(tool));
        let r = self.call("tools/call", &params)?;
        let mut text = Self::content_text(&r);
        if text.is_empty() {
            if let Some(sc) = r.get("structuredContent") {
                text = sc.to_string();
            }
        }
        let err = r.get("isError").and_then(Json::bool).unwrap_or(false);
        Ok((text, err))
    }

    /// 资源和提示词：列出、读取、取一个提示词（给模型的结果是文本）
    pub fn resource_or_prompt(&mut self, op: &str, args: &Json) -> Result<String, String> {
        match op {
            LIST_RESOURCES => {
                let mut items: Vec<String> = Vec::new();
                for r in self.list_all("resources/list", "resources")? {
                    items.push(format!(
                        "{}\t{}\t{}",
                        r.get("uri").and_then(Json::str).unwrap_or(""),
                        r.get("name").and_then(Json::str).unwrap_or(""),
                        r.get("description").and_then(Json::str).unwrap_or("")
                    ));
                }
                if let Ok(t) = self.list_all("resources/templates/list", "resourceTemplates") {
                    for r in t {
                        items.push(format!(
                            "{}\t{} (template)\t{}",
                            r.get("uriTemplate").and_then(Json::str).unwrap_or(""),
                            r.get("name").and_then(Json::str).unwrap_or(""),
                            r.get("description").and_then(Json::str).unwrap_or("")
                        ));
                    }
                }
                Ok(items.join("\n"))
            }
            READ_RESOURCE => {
                let uri = args.get("uri").and_then(Json::str).unwrap_or("");
                let r = self.call("resources/read", &format!(r#"{{"uri":{}}}"#, esc(uri)))?;
                let mut text = String::new();
                for c in r.get("contents").and_then(Json::arr).unwrap_or(&[]) {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    match c.get("text").and_then(Json::str) {
                        Some(t) => text.push_str(t),
                        None => text.push_str(&format!(
                            "[binary {} {}]",
                            c.get("mimeType").and_then(Json::str).unwrap_or(""),
                            c.get("uri").and_then(Json::str).unwrap_or("")
                        )),
                    }
                }
                Ok(text)
            }
            LIST_PROMPTS => {
                let mut items = Vec::new();
                for p in self.list_all("prompts/list", "prompts")? {
                    let args: Vec<String> = p
                        .get("arguments")
                        .and_then(Json::arr)
                        .unwrap_or(&[])
                        .iter()
                        .filter_map(|a| a.get("name").and_then(Json::str).map(String::from))
                        .collect();
                    items.push(format!(
                        "{}({})\t{}",
                        p.get("name").and_then(Json::str).unwrap_or(""),
                        args.join(","),
                        p.get("description").and_then(Json::str).unwrap_or("")
                    ));
                }
                Ok(items.join("\n"))
            }
            GET_PROMPT => {
                let name = args.get("name").and_then(Json::str).unwrap_or("");
                let a = match args.get("arguments") {
                    Some(Json::Obj(_)) => args.get("arguments").unwrap().to_string(),
                    _ => "{}".into(),
                };
                let r = self.call(
                    "prompts/get",
                    &format!(r#"{{"name":{},"arguments":{a}}}"#, esc(name)),
                )?;
                let mut text = String::new();
                for m in r.get("messages").and_then(Json::arr).unwrap_or(&[]) {
                    let role = m.get("role").and_then(Json::str).unwrap_or("user");
                    let c = m.get("content");
                    let t = match c.and_then(|c| c.get("text")).and_then(Json::str) {
                        Some(t) => t.to_string(),
                        None => c.map(|c| c.to_string()).unwrap_or_default(),
                    };
                    text.push_str(&format!("{role}: {t}\n"));
                }
                Ok(text)
            }
            other => Err(format!("unknown MCP operation {other:?}")),
        }
    }
}

/// 服务器声明了 resources / prompts 时多给模型的工具：（工具定义，路由里的名字）
pub fn extra_specs(server: &str, caps: &ServerCaps) -> Vec<(ToolSpec, &'static str)> {
    let mk = |suffix: &str, desc: String, schema: &str, op: &'static str| {
        (
            ToolSpec {
                name: sanitize(&format!("mcp_{server}_{suffix}")),
                description: desc,
                schema: Json::parse(schema).unwrap(),
            },
            op,
        )
    };
    let mut v = Vec::new();
    if caps.resources {
        v.push(mk(
            "list_resources",
            format!("List the resources (URI, name, description) offered by MCP server {server}"),
            r#"{"type":"object","properties":{}}"#,
            LIST_RESOURCES,
        ));
        v.push(mk(
            "read_resource",
            format!("Read one resource from MCP server {server} by its URI"),
            r#"{"type":"object","properties":{"uri":{"type":"string","description":"the resource URI"}},"required":["uri"]}"#,
            READ_RESOURCE,
        ));
    }
    if caps.prompts {
        v.push(mk(
            "list_prompts",
            format!("List the prompt templates offered by MCP server {server}"),
            r#"{"type":"object","properties":{}}"#,
            LIST_PROMPTS,
        ));
        v.push(mk(
            "get_prompt",
            format!("Get a prompt template from MCP server {server}, filled in with arguments"),
            r#"{"type":"object","properties":{"name":{"type":"string"},"arguments":{"type":"object","description":"the prompt's arguments (string values)"}},"required":["name"]}"#,
            GET_PROMPT,
        ));
    }
    v
}

/// 工具名只能是 `[a-zA-Z0-9_-]`，最长 64（两家 API 都这么要求）。
pub fn sanitize(name: &str) -> String {
    let mut s: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    s.truncate(64);
    s
}

/// MCP 服务器的一个工具给模型时的样子：名字是 `mcp_<服务器>_<工具>`。
pub fn spec_of(server: &str, t: &McpTool) -> ToolSpec {
    ToolSpec {
        name: sanitize(&format!("mcp_{server}_{}", t.name)),
        description: if t.description.is_empty() {
            format!("Tool {} on MCP server {server}", t.name)
        } else {
            t.description.clone()
        },
        schema: t.schema.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    /// 一个按顺序回答的假 MCP 服务器（第一个回答带会话编号，tools/list 用 SSE 回）
    fn fake() -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen2 = seen.clone();
        std::thread::spawn(move || {
            let answers = [
                ("application/json", r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"fake","version":"1"}}}"#.to_string(), true),
                ("", String::new(), false),
                ("text/event-stream", "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"tools\":[{\"name\":\"add\",\"description\":\"adds\",\"inputSchema\":{\"type\":\"object\",\"properties\":{\"a\":{\"type\":\"number\"}}}}]}}\n\n".to_string(), false),
                ("application/json", r#"{"jsonrpc":"2.0","id":3,"result":{"content":[{"type":"text","text":"5"}],"isError":false}}"#.to_string(), false),
            ];
            for (ct, body, sid) in answers {
                let (mut s, _) = l.accept().unwrap();
                // 请求头和请求体是分两次写的：读到 Content-Length 那么多为止
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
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
                let resp = if ct.is_empty() {
                    "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\n\r\n".to_string()
                } else {
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\n{}Content-Length: {}\r\n\r\n{body}",
                        if sid { "Mcp-Session-Id: sess-7\r\n" } else { "" },
                        body.len()
                    )
                };
                s.write_all(resp.as_bytes()).unwrap();
            }
        });
        (format!("http://{addr}/mcp"), seen)
    }

    #[test]
    fn initialize_list_and_call() {
        let (url, seen) = fake();
        let mut s = Session::new("calc", &url, None, "tr");
        s.initialize().unwrap();
        let tools = s.list_tools().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(spec_of("calc", &tools[0]).name, "mcp_calc_add");
        let (text, err) = s
            .call_tool("add", &Json::parse(r#"{"a":2}"#).unwrap())
            .unwrap();
        assert_eq!((text.as_str(), err), ("5", false));
        let seen = seen.lock().unwrap();
        assert!(seen[0].contains(r#""method":"initialize""#));
        assert!(!seen[0].contains("Mcp-Session-Id"));
        assert!(seen[1].contains("Mcp-Session-Id: sess-7\r\n"));
        assert!(seen[3].contains(r#""name":"add","arguments":{"a":2}"#));
    }

    #[test]
    fn egress_policy_applies() {
        let mut s = Session::new(
            "x",
            "http://127.0.0.1:9/mcp",
            Some("10.0.0.0/8:*".into()),
            "",
        );
        let e = s.initialize().unwrap_err();
        assert!(e.contains("denied by NetworkPolicy"), "{e}");
    }

    fn fake_script() -> String {
        format!("{}/../../scripts/fake-mcp.py", env!("CARGO_MANIFEST_DIR"))
    }

    /// 两种流式传输上一样的一套：工具、资源、提示词、服务器的通知和 sampling 请求
    fn exercise(mut s: Session) {
        s.set_sampler(Arc::new(|p: &Json| {
            let text = p
                .at(&["messages"])
                .and_then(Json::arr)
                .and_then(|a| a.first())
                .and_then(|m| m.at(&["content", "text"]))
                .and_then(Json::str)
                .unwrap_or("")
                .to_string();
            Ok(Json::parse(&format!(
                r#"{{"role":"assistant","content":{{"type":"text","text":{}}},"model":"m","stopReason":"endTurn"}}"#,
                esc(&format!("sampled<{text}>"))
            ))
            .unwrap())
        }));
        s.initialize().unwrap();
        assert!(
            s.caps.resources && s.caps.prompts && s.caps.tools,
            "{:?}",
            s.caps
        );
        let tools = s.list_tools().unwrap();
        assert_eq!(tools.len(), 4);
        let (t, err) = s
            .call_tool("add", &Json::parse(r#"{"a":2,"b":3}"#).unwrap())
            .unwrap();
        assert_eq!((t.as_str(), err), ("5", false));
        // 并行：两个克隆同时调用，回答按编号分开
        let mut a = s.clone();
        let mut b = s.clone();
        let ja = std::thread::spawn(move || {
            a.call_tool("echo", &Json::parse(r#"{"text":"A"}"#).unwrap())
        });
        let jb = std::thread::spawn(move || {
            b.call_tool("echo", &Json::parse(r#"{"text":"B"}"#).unwrap())
        });
        assert_eq!(ja.join().unwrap().unwrap().0, "echo: A");
        assert_eq!(jb.join().unwrap().unwrap().0, "echo: B");
        // 服务器反过来要 sampling
        let (t, err) = s
            .call_tool("ask_model", &Json::parse(r#"{"prompt":"hi"}"#).unwrap())
            .unwrap();
        assert_eq!((t.as_str(), err), ("model said: sampled<hi>", false));
        // 通知：工具列表变了、日志
        s.call_tool("grow", &Json::parse("{}").unwrap()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !s.handler.tools_changed.load(Ordering::SeqCst) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(s.tools_changed());
        assert!(!s.tools_changed());
        assert_eq!(s.list_tools().unwrap().len(), 5);
        let notes = s.take_notes().join("\n");
        assert!(notes.contains("log info: grew a tool"), "{notes}");
        // 资源和提示词
        let r = s.resource_or_prompt(LIST_RESOURCES, &Json::Null).unwrap();
        assert!(r.contains("mem://notes/1\tnote1"), "{r}");
        let r = s
            .resource_or_prompt(
                READ_RESOURCE,
                &Json::parse(r#"{"uri":"mem://notes/1"}"#).unwrap(),
            )
            .unwrap();
        assert_eq!(r, "the secret is 42");
        let r = s.resource_or_prompt(LIST_PROMPTS, &Json::Null).unwrap();
        assert!(r.starts_with("review(lang)"), "{r}");
        let r = s
            .resource_or_prompt(
                GET_PROMPT,
                &Json::parse(r#"{"name":"review","arguments":{"lang":"Rust"}}"#).unwrap(),
            )
            .unwrap();
        assert_eq!(r, "user: Review this Rust code\n");
        assert_eq!(extra_specs("fs", &s.caps).len(), 4);
    }

    #[test]
    fn stdio_transport() {
        let s = Session::stdio("fs", &format!("python3 {}  --stdio", fake_script()), "t");
        exercise(s);
        // 进程起不来
        let mut bad = Session::stdio("x", "/nonexistent/mcp-server", "t");
        assert!(bad.initialize().unwrap_err().contains("cannot start"));
    }

    #[test]
    fn legacy_sse_transport_and_fallback() {
        let port = {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let mut child = std::process::Command::new("python3")
            .args([&fake_script(), "--sse", &port.to_string()])
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while std::net::TcpStream::connect(("127.0.0.1", port)).is_err()
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(50));
        }
        exercise(Session::new(
            "fs",
            &format!("sse+http://127.0.0.1:{port}/sse"),
            None,
            "t",
        ));
        // 写成 Streamable HTTP 的地址：POST 回 405，自动退回老的传输
        let mut s = Session::new("fs", &format!("http://127.0.0.1:{port}/sse"), None, "t");
        s.initialize().unwrap();
        assert_eq!(s.list_tools().unwrap().len(), 4);
        // 没开 sampling：服务器的请求得到错误
        let (t, err) = s
            .call_tool("ask_model", &Json::parse(r#"{"prompt":"x"}"#).unwrap())
            .unwrap();
        assert!(err && t.contains("sampling is not enabled"), "{t}");
        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn commands_split() {
        assert_eq!(
            split_command(r#"python3 "/a b/s.py" --x  y"#),
            vec!["python3", "/a b/s.py", "--x", "y"]
        );
        assert_eq!(origin("https://h:8/a/b?c"), "https://h:8");
    }

    #[test]
    fn names() {
        assert_eq!(sanitize("a.b c"), "a_b_c");
        assert_eq!(sanitize(&"x".repeat(80)).len(), 64);
    }
}
