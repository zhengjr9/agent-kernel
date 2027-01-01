//! 人工批准的通知渠道（策略在 approvals.rs，ConfigMap `ak-approval` 里配，每个命名空间自己的）：
//!
//! ```yaml
//! notifyURLs: http://pager:8080/ak            # 通用 webhook：POST {"type","approval","waitingFor"}
//! notifySecret: approval-hook/key             #   （配了时带 X-AK-Signature: sha256=…）
//! notifySlack: https://hooks.slack.com/services/T/B/X   # Slack 的 incoming webhook（Slack 的消息格式）
//! notifySlackSecret: slack-hook/url           #   或者把 webhook 地址放在同命名空间的 Secret 里
//! notifyEmail: alice@example.com, secops@example.com    # 邮件：经 SMTP 发给这些人
//! smtpServer: mail.internal:587               #   SMTP 服务器（主机:端口，默认端口 25；`smtpTLS: smtps` 时 465）
//! smtpTLS: starttls                           #   starttls（必须升级）/ smtps（一连上就是 TLS）/ none（明文）；
//!                                             #   不写时服务器提供 STARTTLS 就升级，没有时只在不要 AUTH 时明文发
//! smtpCA: smtp-ca/ca.crt                      #   校验服务器证书用的 CA（同命名空间的 ConfigMap/键，PEM；
//!                                             #   不写时用 Mozilla 的根证书）
//! smtpServerName: mail.internal               #   证书上要有的名字（默认是 smtpServer 的主机）
//! smtpFrom: akd@cluster.local                 #   发件人（默认 akd@localhost）
//! smtpAuthSecret: smtp-cred/login             #   AUTH PLAIN 的“用户:密码”（同命名空间的 Secret）
//! notifyRetries: "3"                          # 失败以后再试几次（默认 2，即一共 3 次，最多 10）
//! notifyBackoffMs: "500"                      # 第一次重试前等多久，之后每次翻倍（最多 30 秒）
//! notifyEvents: requested, approved           # 只发这几种（requested、vote、approved、denied、expired；默认全发）
//! ```
//!
//! 每个渠道的每个目标在自己的线程里发（不挡住控制面），失败了按退避重试：连不上、超时、HTTP 5xx / 429、
//! SMTP 4xx 是暂时的，重试；HTTP 4xx、SMTP 5xx、证书校验不过是永久的，不再试。每一次投递（成功、放弃）
//! 记进投递记录（`GET /approvals/notifications`），放弃的再记一行 akd 的日志。
//!
//! **SMTP 和 TLS**：`smtpTLS: smtps` 一连上就做 TLS 握手（RFC 8314 的隐式 TLS，465 端口）；`starttls` 在 EHLO
//! 以后发 `STARTTLS`、握手、再 EHLO（服务器没有 STARTTLS 就失败）；不写时服务器的 EHLO 里有 STARTTLS 就升级，
//! 没有时：要 AUTH 的邮件不发（永久失败，“不在明文上发密码”），不要 AUTH 的明文发；`none` 总是明文（AUTH 也明文，
//! 只该接本机或内网的中继）。证书按 `smtpCA`（或 Mozilla 的根证书）和 `smtpServerName`（默认 smtpServer 的主机，
//! 可以是 IP）校验，校验不过不发。STARTTLS 的回答之后服务器在明文里多塞的数据（注入攻击）直接断开。
//!
//! **投递记录**：每次投递完由投递线程放进一个待写的队列，控制面的调度循环（主副本上每 100 ms）把它们写进状态
//! （`notify_log`，最近 500 条），所以随状态持久化、开了高可用时随 Raft 复制，akd 重启、换主副本以后还在。
//! 还在队列里（不到 100 ms）的时候主副本挂了，那几条丢掉。
//!
//! 不做：邮件的 HTML 正文、Slack 的交互按钮（在 Slack 里点批准）、SMTP 的客户端证书和 AUTH PLAIN 以外的机制。
use crate::governance::Approval;
use crate::json::{self, Json, Obj};
use crate::state::State;
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// SMTP 用不用 TLS（`smtpTLS`）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SmtpTls {
    /// 不写：服务器提供 STARTTLS 就升级；没有时要 AUTH 的不发、不要 AUTH 的明文发
    #[default]
    Auto,
    /// 必须 STARTTLS
    StartTls,
    /// 隐式 TLS（SMTPS，连上就握手）
    Smtps,
    /// 明文（AUTH 也明文）
    None,
}

impl SmtpTls {
    pub fn parse(v: &str) -> Option<SmtpTls> {
        Some(match v.trim().to_ascii_lowercase().as_str() {
            "" | "auto" => SmtpTls::Auto,
            "starttls" => SmtpTls::StartTls,
            "smtps" | "tls" | "implicit" => SmtpTls::Smtps,
            "none" | "plain" | "off" => SmtpTls::None,
            _ => return None,
        })
    }
}

/// 邮件渠道的配置
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Email {
    pub to: Vec<String>,
    /// 主机:端口
    pub server: String,
    pub from: String,
    /// AUTH PLAIN 的（用户, 密码）
    pub auth: Option<(String, String)>,
    pub tls: SmtpTls,
    /// 校验服务器证书的 CA（PEM）；None 是 Mozilla 的根证书
    pub ca: Option<String>,
    /// 证书上要有的名字；None 是 `server` 的主机
    pub server_name: Option<String>,
}

/// 一次投递的结果
#[derive(Debug, Clone, PartialEq)]
pub struct Delivery {
    pub approval: u64,
    pub event: String,
    /// webhook / slack / email
    pub channel: String,
    pub target: String,
    pub attempts: u32,
    pub ok: bool,
    pub error: String,
    pub ts: u64,
    /// 在投递记录里的编号（写进状态时给）
    pub id: u64,
}

/// 投递线程做完的、还没写进状态的（调度循环里 [`drain`] 写进去）
static PENDING: Mutex<VecDeque<Delivery>> = Mutex::new(VecDeque::new());
/// 状态里留多少条
pub const LOG_MAX: usize = 500;

fn record(d: Delivery) {
    if !d.ok {
        eprintln!(
            "[approvals] notification {} of approval {} via {} to {} failed after {} attempt(s): {}",
            d.event, d.approval, d.channel, d.target, d.attempts, d.error
        );
    }
    let mut l = PENDING.lock().unwrap();
    l.push_back(d);
    // 调度循环很久没来（不是主副本了）：队列别无限长
    while l.len() > LOG_MAX {
        l.pop_front();
    }
}

/// 调度循环（主副本）里调：把做完的投递写进状态的投递记录（随状态持久化、复制），只留最近 [`LOG_MAX`] 条
pub fn drain(s: &mut State) {
    let done: Vec<Delivery> = PENDING.lock().unwrap().drain(..).collect();
    if !done.is_empty() {
        drain_into(s, done);
    }
}

fn drain_into(s: &mut State, done: Vec<Delivery>) {
    for mut d in done {
        let top = s.notify_log.keys().next_back().copied().unwrap_or(0);
        s.next_notify = s.next_notify.max(top) + 1;
        d.id = s.next_notify;
        s.notify_log.insert(d.id, d);
    }
    while s.notify_log.len() > LOG_MAX {
        s.notify_log.pop_first();
    }
}

/// 持久化和复制：一条投递记录
pub fn delivery_json(_: &u64, d: &Delivery) -> String {
    Obj::new()
        .n("id", d.id)
        .n("approval", d.approval)
        .s("event", &d.event)
        .s("channel", &d.channel)
        .s("target", &d.target)
        .n("attempts", d.attempts as u64)
        .b("ok", d.ok)
        .s("error", &d.error)
        .n("ts", d.ts)
        .finish()
}

pub fn restore_delivery(s: &mut State, j: &Json) -> Result<(), String> {
    let g = |k: &str| j.get(k).and_then(Json::str).unwrap_or("").to_string();
    let n = |k: &str| j.get(k).and_then(Json::u64).unwrap_or(0);
    let id = n("id");
    if id == 0 {
        return Err("notification record without id".into());
    }
    s.notify_log.insert(
        id,
        Delivery {
            approval: n("approval"),
            event: g("event"),
            channel: g("channel"),
            target: g("target"),
            attempts: n("attempts") as u32,
            ok: j.get("ok").and_then(Json::bool).unwrap_or(false),
            error: g("error"),
            ts: n("ts"),
            id,
        },
    );
    s.next_notify = s.next_notify.max(id);
    Ok(())
}

/// `GET /approvals/notifications[?approval=ID]`
pub fn log_json(s: &State, approval: Option<u64>) -> String {
    json::arr(
        s.notify_log
            .values()
            .filter(|d| approval.is_none_or(|a| a == d.approval))
            .map(|d| delivery_json(&d.id, d)),
    )
}

/// 一次尝试的失败：暂时的（再试）还是永久的（不再试）
pub enum Fail {
    Transient(String),
    Permanent(String),
}

/// 重试的设置
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Retry {
    pub retries: u32,
    pub backoff_ms: u64,
}

impl Default for Retry {
    fn default() -> Self {
        Retry {
            retries: 2,
            backoff_ms: 500,
        }
    }
}

/// 按退避重试 `once`，返回（成功了没有, 试了几次, 最后的错误）
pub fn with_retries(r: Retry, mut once: impl FnMut() -> Result<(), Fail>) -> (bool, u32, String) {
    let mut last = String::new();
    for attempt in 0..=r.retries {
        if attempt > 0 {
            let ms = r
                .backoff_ms
                .saturating_mul(1 << (attempt - 1).min(16))
                .min(30_000);
            std::thread::sleep(Duration::from_millis(ms));
        }
        match once() {
            Ok(()) => return (true, attempt + 1, String::new()),
            Err(Fail::Transient(e)) => last = e,
            Err(Fail::Permanent(e)) => return (false, attempt + 1, e),
        }
    }
    (false, r.retries + 1, last)
}

fn http_post(url: &str, headers: &[(&str, String)], body: &str) -> Result<(), Fail> {
    match crate::model::request(
        "POST",
        url,
        headers,
        body,
        std::time::Instant::now() + Duration::from_secs(10),
        None,
        None,
    ) {
        Ok(r) if (200..300).contains(&r.code) => Ok(()),
        Ok(r) if r.code == 429 || r.code >= 500 => Err(Fail::Transient(format!("HTTP {}", r.code))),
        Ok(r) => Err(Fail::Permanent(format!("HTTP {}", r.code))),
        Err(f) => Err(Fail::Transient(f.msg)),
    }
}

/// 给人看的一句话（Slack 的消息、邮件的标题）
fn headline(a: &Approval, kind: &str) -> String {
    let what = kind.strip_prefix("approval.").unwrap_or(kind);
    format!(
        "approval #{} {what}: {} for pod {}/{}",
        a.id, a.tool, a.ns, a.pod
    )
}

/// 正文（Slack 的 mrkdwn 和邮件的纯文本都用）
fn details(a: &Approval, waiting: &str) -> Vec<(String, String)> {
    let mut v = vec![
        ("Pod".to_string(), format!("{}/{}", a.ns, a.pod)),
        ("Tool".into(), a.tool.clone()),
        ("Arguments".into(), a.args.chars().take(500).collect()),
        ("Requested by".into(), a.by.clone()),
        ("Reason".into(), a.reason.clone()),
        ("Status".into(), a.status.clone()),
    ];
    if !waiting.is_empty() {
        v.push(("Waiting for".into(), waiting.to_string()));
    }
    if !a.decided_by.is_empty() {
        v.push(("Decided by".into(), a.decided_by.clone()));
    }
    for vote in &a.votes {
        v.push((
            "Vote".into(),
            format!(
                "{} {} at level {}{}",
                vote.user,
                if vote.approve { "approved" } else { "denied" },
                a.levels
                    .get(vote.level)
                    .map(|l| l.name.as_str())
                    .unwrap_or("?"),
                if vote.note.is_empty() {
                    String::new()
                } else {
                    format!(": {}", vote.note)
                }
            ),
        ));
    }
    if a.status == "pending" {
        v.push((
            "Decide".into(),
            format!(
                "akctl approval approve {} | akctl approval deny {} --note …",
                a.id, a.id
            ),
        ));
    }
    v
}

/// Slack incoming webhook 的消息：`text`（通知里显示的）和 `blocks`（标题加字段）
pub fn slack_payload(a: &Approval, kind: &str, waiting: &str) -> String {
    let esc = |s: &str| {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    };
    let lines: Vec<String> = details(a, waiting)
        .iter()
        .map(|(k, v)| format!("*{}:* {}", esc(k), esc(v)))
        .collect();
    let head = esc(&headline(a, kind));
    let blocks = format!(
        "[{},{}]",
        Obj::new()
            .s("type", "header")
            .raw(
                "text",
                &Obj::new()
                    .s("type", "plain_text")
                    .s(
                        "text",
                        &headline(a, kind).chars().take(150).collect::<String>()
                    )
                    .finish()
            )
            .finish(),
        Obj::new()
            .s("type", "section")
            .raw(
                "text",
                &Obj::new()
                    .s("type", "mrkdwn")
                    .s("text", &lines.join("\n"))
                    .finish()
            )
            .finish()
    );
    Obj::new().s("text", &head).raw("blocks", &blocks).finish()
}

// ------------------------------------------------------------------ SMTP

/// RFC 5322 的日期：`Thu, 31 Dec 2026 10:00:00 +0000`
pub fn mail_date(t: u64) -> String {
    let days = t / 86_400;
    let wd = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"][(days % 7) as usize];
    let r = crate::k8s::rfc3339(t); // 2026-12-31T10:00:00Z
    let mon = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let m: usize = r[5..7].parse().unwrap_or(1);
    format!(
        "{wd}, {} {} {} {} +0000",
        r[8..10].trim_start_matches('0'),
        mon[m.clamp(1, 12) - 1],
        &r[..4],
        &r[11..19]
    )
}

/// 标题里有非 ASCII 字符时按 RFC 2047 编码
fn header_text(s: &str) -> String {
    if s.is_ascii() {
        s.to_string()
    } else {
        format!("=?UTF-8?B?{}?=", json::b64_encode(s.as_bytes()))
    }
}

static MSG_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// 拼一封邮件（CRLF 行尾，正文按 SMTP 的规矩把行首的 `.` 写成 `..`）
pub fn mail_text(
    e: &Email,
    subject: &str,
    body: &str,
    headers: &[(&str, String)],
    now: u64,
) -> String {
    let mut m = format!(
        "From: {}\r\nTo: {}\r\nSubject: {}\r\nDate: {}\r\nMessage-ID: <ak-{now}-{}@{}>\r\nMIME-Version: 1.0\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: 8bit\r\n",
        e.from,
        e.to.join(", "),
        header_text(subject),
        mail_date(now),
        MSG_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        e.from.split('@').nth(1).unwrap_or("localhost")
    );
    for (k, v) in headers {
        m.push_str(&format!("{k}: {v}\r\n"));
    }
    m.push_str("\r\n");
    for line in body.lines() {
        if line.starts_with('.') {
            m.push('.');
        }
        m.push_str(line);
        m.push_str("\r\n");
    }
    m
}

/// SMTP 连接：明文的 TCP，或者升级（STARTTLS）/ 一开始就是（SMTPS）的 TLS
enum Wire {
    Plain(TcpStream),
    Tls(Box<rustls::StreamOwned<rustls::ClientConnection, TcpStream>>),
    /// 升级的中途（拿走了明文的连接）
    Gone,
}

struct Smtp {
    wire: Wire,
    /// 读进来还没用掉的字节
    buf: Vec<u8>,
}

impl Smtp {
    fn io(&mut self) -> Result<&mut dyn ReadWrite, Fail> {
        match &mut self.wire {
            Wire::Plain(t) => Ok(t),
            Wire::Tls(t) => Ok(t.as_mut()),
            Wire::Gone => Err(Fail::Transient("the SMTP connection is gone".into())),
        }
    }
    fn is_tls(&self) -> bool {
        matches!(self.wire, Wire::Tls(_))
    }
    fn write(&mut self, s: &str) -> Result<(), Fail> {
        let io = self.io()?;
        io.write_all(s.as_bytes())
            .and_then(|_| io.flush())
            .map_err(io_fail)
    }
    fn read_line(&mut self) -> Result<String, Fail> {
        loop {
            if let Some(i) = self.buf.iter().position(|&b| b == b'\n') {
                let line: Vec<u8> = self.buf.drain(..=i).collect();
                return Ok(String::from_utf8_lossy(&line).into_owned());
            }
            if self.buf.len() > 64 * 1024 {
                return Err(Fail::Permanent("SMTP reply line too long".into()));
            }
            let mut b = [0u8; 4096];
            let n = self.io()?.read(&mut b).map_err(io_fail)?;
            if n == 0 {
                return Err(Fail::Transient(
                    "the SMTP server closed the connection".into(),
                ));
            }
            self.buf.extend_from_slice(&b[..n]);
        }
    }
    /// 读一个（可能多行的）SMTP 回答：(代码, 各行的文本)
    fn reply(&mut self) -> Result<(u16, Vec<String>), Fail> {
        let mut lines = Vec::new();
        loop {
            let line = self.read_line()?;
            let l = line.trim_end();
            let code: u16 = l
                .get(..3)
                .and_then(|c| c.parse().ok())
                .ok_or_else(|| Fail::Transient(format!("bad SMTP reply {l:?}")))?;
            lines.push(l.get(4..).unwrap_or("").to_string());
            if l.as_bytes().get(3) != Some(&b'-') {
                return Ok((code, lines));
            }
        }
    }
    /// 发一条命令（None 是只读回答），回答代码不在 `want` 里时：4xx 暂时的（再试），别的永久的
    fn step(&mut self, cmd: Option<&str>, want: &[u16], what: &str) -> Result<Vec<String>, Fail> {
        if let Some(c) = cmd {
            self.write(c)?;
        }
        let (code, text) = self.reply()?;
        if want.contains(&code) {
            Ok(text)
        } else if (400..500).contains(&code) {
            Err(Fail::Transient(format!(
                "SMTP {what}: {code} {}",
                text.join(" ")
            )))
        } else {
            Err(Fail::Permanent(format!(
                "SMTP {what}: {code} {}",
                text.join(" ")
            )))
        }
    }
    /// TLS 握手（STARTTLS 之后或者 SMTPS 一连上）；证书校验不过是永久的失败
    fn start_tls(&mut self, cfg: Arc<rustls::ClientConfig>, name: &str) -> Result<(), Fail> {
        // STARTTLS 的回答之后服务器不该再说什么：明文里多出来的是注入的，不能当成 TLS 里的回答
        if !self.buf.is_empty() {
            return Err(Fail::Permanent(
                "SMTP server sent data after the STARTTLS reply (possible injection); not upgrading"
                    .into(),
            ));
        }
        let sn = rustls::pki_types::ServerName::try_from(name.to_string())
            .map_err(|_| Fail::Permanent(format!("invalid TLS server name {name:?}")))?;
        let conn = rustls::ClientConnection::new(cfg, sn)
            .map_err(|e| Fail::Permanent(format!("tls: {e}")))?;
        let Wire::Plain(tcp) = std::mem::replace(&mut self.wire, Wire::Gone) else {
            return Err(Fail::Permanent("TLS is already on".into()));
        };
        let mut t = rustls::StreamOwned::new(conn, tcp);
        // 先握完手：证书的问题在这里报，不混到之后的 SMTP 回答里
        while t.conn.is_handshaking() {
            t.conn
                .complete_io(&mut t.sock)
                .map_err(|e| match io_fail(e) {
                    Fail::Transient(m) => {
                        Fail::Transient(format!("TLS handshake with {name}: {m}"))
                    }
                    Fail::Permanent(m) => {
                        Fail::Permanent(format!("TLS handshake with {name}: {m}"))
                    }
                })?;
        }
        self.wire = Wire::Tls(Box::new(t));
        Ok(())
    }
}

trait ReadWrite: Read + Write {}
impl<T: Read + Write> ReadWrite for T {}

/// I/O 的错误：证书（和别的 TLS 协议错误）是永久的，连接断了、超时是暂时的
fn io_fail(e: std::io::Error) -> Fail {
    if let Some(t) = e.get_ref().and_then(|x| x.downcast_ref::<rustls::Error>()) {
        return match t {
            rustls::Error::InvalidCertificate(c) => {
                Fail::Permanent(format!("server certificate rejected: {c:?}"))
            }
            other => Fail::Permanent(format!("tls: {other}")),
        };
    }
    Fail::Transient(e.to_string())
}

/// SMTP 用的 TLS 配置：`smtpCA` 的 CA（PEM），没有时 Mozilla 的根证书
pub fn smtp_tls_config(ca: Option<&str>) -> Result<Arc<rustls::ClientConfig>, String> {
    match ca {
        Some(pem) => crate::webhook::tls_config(Some(pem.as_bytes()))
            .map_err(|e| e.replace("caBundle", "smtpCA")),
        None => Ok(crate::netsvc::tls_config()),
    }
}

/// `smtpServer` 的主机和端口（SMTPS 默认 465，别的 25）
fn host_port(e: &Email) -> (String, u16) {
    let def = if e.tls == SmtpTls::Smtps { 465 } else { 25 };
    let s = e.server.trim();
    // [IPv6]:端口
    if let Some(rest) = s.strip_prefix('[') {
        if let Some((h, p)) = rest.split_once(']') {
            let port = p
                .strip_prefix(':')
                .and_then(|p| p.parse().ok())
                .unwrap_or(def);
            return (h.to_string(), port);
        }
    }
    match s.rsplit_once(':') {
        Some((h, p)) if !h.contains(':') => (h.to_string(), p.parse().unwrap_or(def)),
        _ => (s.to_string(), def),
    }
}

/// EHLO 的回答里有没有这个扩展（第一行是问候，之后一行一个扩展）
fn has_ext(ehlo: &[String], ext: &str) -> bool {
    ehlo.iter().skip(1).any(|l| {
        l.split_whitespace()
            .next()
            .is_some_and(|w| w.eq_ignore_ascii_case(ext))
    })
}

/// 经 SMTP 发一封邮件（一次尝试）
pub fn smtp_send(e: &Email, message: &str) -> Result<(), Fail> {
    let (host, port) = host_port(e);
    let addr = format!("{host}:{port}");
    let sock = (host.as_str(), port)
        .to_socket_addrs()
        .map_err(|x| Fail::Transient(format!("{addr}: {x}")))?
        .next()
        .ok_or_else(|| Fail::Transient(format!("{addr}: no address")))?;
    let tcp = TcpStream::connect_timeout(&sock, Duration::from_secs(10))
        .map_err(|x| Fail::Transient(format!("connect {addr}: {x}")))?;
    let _ = tcp.set_read_timeout(Some(Duration::from_secs(30)));
    let _ = tcp.set_write_timeout(Some(Duration::from_secs(30)));
    let name = e.server_name.clone().unwrap_or_else(|| host.clone());
    let tls_cfg = || smtp_tls_config(e.ca.as_deref()).map_err(Fail::Permanent);
    let mut c = Smtp {
        wire: Wire::Plain(tcp),
        buf: Vec::new(),
    };
    if e.tls == SmtpTls::Smtps {
        c.start_tls(tls_cfg()?, &name)?;
    }
    c.step(None, &[220], "greeting")?;
    let helo = e.from.split('@').nth(1).unwrap_or("localhost").to_string();
    let mut ehlo = c.step(Some(&format!("EHLO {helo}\r\n")), &[250], "EHLO")?;
    if !c.is_tls() && e.tls != SmtpTls::None {
        if has_ext(&ehlo, "STARTTLS") {
            c.step(Some("STARTTLS\r\n"), &[220], "STARTTLS")?;
            c.start_tls(tls_cfg()?, &name)?;
            // 升级以后从头来：TLS 里重新 EHLO（明文里看到的扩展不算数）
            ehlo = c.step(Some(&format!("EHLO {helo}\r\n")), &[250], "EHLO")?;
        } else if e.tls == SmtpTls::StartTls {
            return Err(Fail::Permanent(format!(
                "SMTP server {addr} does not offer STARTTLS (smtpTLS: starttls)"
            )));
        } else if e.auth.is_some() {
            return Err(Fail::Permanent(format!(
                "SMTP server {addr} does not offer STARTTLS: not sending AUTH in clear text \
                 (set smtpTLS: smtps for implicit TLS, or smtpTLS: none to allow it)"
            )));
        }
    }
    let _ = ehlo;
    if let Some((u, p)) = &e.auth {
        let tok = json::b64_encode(format!("\0{u}\0{p}").as_bytes());
        c.step(Some(&format!("AUTH PLAIN {tok}\r\n")), &[235], "AUTH")?;
    }
    c.step(
        Some(&format!("MAIL FROM:<{}>\r\n", e.from)),
        &[250],
        "MAIL FROM",
    )?;
    for to in &e.to {
        c.step(Some(&format!("RCPT TO:<{to}>\r\n")), &[250, 251], "RCPT TO")?;
    }
    c.step(Some("DATA\r\n"), &[354], "DATA")?;
    c.step(Some(&format!("{message}.\r\n")), &[250], "message")?;
    let _ = c.step(Some("QUIT\r\n"), &[221], "QUIT");
    Ok(())
}

// ------------------------------------------------------------------ 发

/// 一次通知要发的东西
pub struct Send {
    pub webhooks: Vec<String>,
    pub secret: Option<String>,
    pub slack: Vec<String>,
    pub email: Option<Email>,
    pub retry: Retry,
}

/// 发一次通知：每个渠道的每个目标一个线程，失败按 `retry` 重试，结果进投递记录
pub fn send(cfg: Send, a: &Approval, kind: &str, waiting: &str) {
    let body = Obj::new()
        .s("type", kind)
        .raw("approval", &crate::governance::approval_json(&a.id, a))
        .s("waitingFor", waiting)
        .finish();
    let done = |channel: &'static str, target: String, id: u64, kind: String| {
        move |(ok, attempts, error): (bool, u32, String)| {
            record(Delivery {
                approval: id,
                event: kind,
                channel: channel.to_string(),
                target,
                attempts,
                ok,
                error,
                ts: crate::state::unix_now(),
                id: 0,
            })
        }
    };
    let sig = cfg.secret.as_ref().map(|k| {
        format!(
            "sha256={}",
            crate::governance::hmac_sign(k.as_bytes(), &body)
        )
    });
    for url in cfg.webhooks {
        let mut headers: Vec<(&str, String)> = vec![
            ("Content-Type", "application/json".into()),
            ("X-AK-Event", kind.to_string()),
        ];
        if let Some(s) = &sig {
            headers.push(("X-AK-Signature", s.clone()));
        }
        let (body, fin) = (
            body.clone(),
            done("webhook", url.clone(), a.id, kind.into()),
        );
        std::thread::spawn(move || {
            fin(with_retries(cfg.retry, || http_post(&url, &headers, &body)));
        });
    }
    if !cfg.slack.is_empty() {
        let payload = slack_payload(a, kind, waiting);
        for url in cfg.slack {
            // Slack 的 webhook 地址本身就是密钥：记录里只写主机
            let shown = crate::model::split_url(&url)
                .map(|(_, h, _, _)| format!("slack:{h}"))
                .unwrap_or_else(|_| "slack".into());
            let (payload, fin) = (payload.clone(), done("slack", shown, a.id, kind.into()));
            std::thread::spawn(move || {
                let h = [("Content-Type", "application/json".to_string())];
                fin(with_retries(cfg.retry, || http_post(&url, &h, &payload)));
            });
        }
    }
    if let Some(e) = cfg.email {
        let mut text = format!("{}\n\n", headline(a, kind));
        for (k, v) in details(a, waiting) {
            text.push_str(&format!("{k}: {v}\n"));
        }
        let msg = mail_text(
            &e,
            &format!("[ak] {}", headline(a, kind)),
            &text,
            &[
                ("X-AK-Event", kind.to_string()),
                ("X-AK-Approval", a.id.to_string()),
            ],
            crate::state::unix_now(),
        );
        let fin = done(
            "email",
            format!("{} via {}", e.to.join(","), e.server),
            a.id,
            kind.into(),
        );
        std::thread::spawn(move || {
            fin(with_retries(cfg.retry, || smtp_send(&e, &msg)));
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn approval() -> Approval {
        Approval {
            id: 7,
            task: 1,
            pod: "deploy".into(),
            ns: "ops".into(),
            node: "n".into(),
            seq: 3,
            tool: "http".into(),
            args: r#"["POST","https://prod/"]"#.into(),
            by: "policy".into(),
            reason: "spec.agent.approval".into(),
            status: "pending".into(),
            decided_by: String::new(),
            note: String::new(),
            created: 0,
            deadline: 600,
            decided: 0,
            levels: vec![crate::governance::Level::default_level()],
            votes: Vec::new(),
            level: 0,
        }
    }

    /// 测试用的 PKI：一个 CA（PEM）和它签的服务器证书（DER，SAN 是 127.0.0.1 和 localhost）、私钥（PKCS#8）
    pub(crate) fn test_pki(cn: &str) -> (String, Vec<u8>, Vec<u8>) {
        use crate::certs::{der, seq, utc_time};
        use ring::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_ASN1_SIGNING as ALG};
        let rng = ring::rand::SystemRandom::new();
        let gen = || {
            let p = EcdsaKeyPair::generate_pkcs8(&ALG, &rng).unwrap();
            let k = EcdsaKeyPair::from_pkcs8(&ALG, p.as_ref(), &rng).unwrap();
            (p.as_ref().to_vec(), k)
        };
        let spki = |k: &EcdsaKeyPair| {
            let mut bits = vec![0u8];
            bits.extend_from_slice(k.public_key().as_ref());
            seq(&[
                seq(&[
                    der(0x06, &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01]),
                    der(0x06, &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07]),
                ]),
                der(0x03, &bits),
            ])
        };
        let name = |cn: &str| {
            seq(&[der(
                0x31,
                &seq(&[der(0x06, &[0x55, 0x04, 0x03]), der(0x0c, cn.as_bytes())]),
            )])
        };
        let alg = seq(&[der(0x06, &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02])]);
        let ext = |id: &[u8], critical: bool, value: Vec<u8>| {
            let mut parts = vec![der(0x06, id)];
            if critical {
                parts.push(der(0x01, &[0xff]));
            }
            parts.push(der(0x04, &value));
            seq(&parts)
        };
        let now = crate::state::unix_now();
        let cert = |serial: u8,
                    issuer: &str,
                    subject: &str,
                    key: &EcdsaKeyPair,
                    signer: &EcdsaKeyPair,
                    exts: Vec<Vec<u8>>| {
            let tbs = seq(&[
                der(0xa0, &der(0x02, &[2])),
                der(0x02, &[serial]),
                alg.clone(),
                name(issuer),
                seq(&[utc_time(now - 3600), utc_time(now + 86_400)]),
                name(subject),
                spki(key),
                der(0xa3, &seq(&exts)),
            ]);
            let sig = signer.sign(&rng, &tbs).unwrap();
            let mut bits = vec![0u8];
            bits.extend_from_slice(sig.as_ref());
            seq(&[tbs, alg.clone(), der(0x03, &bits)])
        };
        let (_, ca_key) = gen();
        let ca = cert(
            1,
            cn,
            cn,
            &ca_key,
            &ca_key,
            vec![
                // basicConstraints CA:TRUE、keyUsage keyCertSign + cRLSign
                ext(&[0x55, 0x1d, 0x13], true, seq(&[der(0x01, &[0xff])])),
                ext(&[0x55, 0x1d, 0x0f], true, der(0x03, &[0x01, 0x06])),
            ],
        );
        let (srv_pkcs8, srv_key) = gen();
        let srv = cert(
            2,
            cn,
            "smtp",
            &srv_key,
            &ca_key,
            vec![
                // SAN：IP 127.0.0.1、DNS localhost
                ext(
                    &[0x55, 0x1d, 0x11],
                    false,
                    seq(&[der(0x87, &[127, 0, 0, 1]), der(0x82, b"localhost")]),
                ),
                // extKeyUsage serverAuth、keyUsage digitalSignature
                ext(
                    &[0x55, 0x1d, 0x25],
                    false,
                    seq(&[der(0x06, &[0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x01])]),
                ),
                ext(&[0x55, 0x1d, 0x0f], true, der(0x03, &[0x07, 0x80])),
            ],
        );
        (crate::certs::pem_encode(&ca, "CERTIFICATE"), srv, srv_pkcs8)
    }

    /// 假的服务器怎么说话
    #[derive(Clone, Default)]
    struct Fake {
        /// 服务器的证书和私钥：有的时候在 EHLO 里提供 STARTTLS（`smtps` 时一连上就握手）
        tls: Option<(Vec<u8>, Vec<u8>)>,
        smtps: bool,
        /// STARTTLS 的回答后面紧跟着塞一行明文（注入攻击）
        inject: bool,
    }

    /// 假的 SMTP 服务器：第一条连接回 `first`（暂时不行 / 永久的错误），之后正常收；记下每条连接收到的命令和邮件
    /// （升级到 TLS 以后的记在 `[tls]` 一行后面）
    fn fake_smtp(first: &'static str, f: Fake) -> (String, std::sync::mpsc::Receiver<String>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap().to_string();
        let (tx, rx) = std::sync::mpsc::channel();
        let cfg = f.tls.clone().map(|(cert, key)| {
            #[allow(deprecated)]
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            Arc::new(
                rustls::ServerConfig::builder_with_provider(provider)
                    .with_safe_default_protocol_versions()
                    .unwrap()
                    .with_no_client_auth()
                    .with_single_cert(
                        vec![rustls::pki_types::CertificateDer::from(cert)],
                        rustls::pki_types::PrivateKeyDer::Pkcs8(key.into()),
                    )
                    .unwrap(),
            )
        });
        std::thread::spawn(move || {
            for (i, c) in l.incoming().enumerate() {
                let Ok(mut c) = c else { break };
                if i == 0 && !first.is_empty() {
                    let _ = c.write_all(first.as_bytes());
                    continue;
                }
                let mut log = String::new();
                let _ = serve_fake(c, &f, cfg.clone(), &mut log);
                let _ = tx.send(log);
            }
        });
        (addr, rx)
    }

    fn serve_fake(
        c: TcpStream,
        f: &Fake,
        cfg: Option<Arc<rustls::ServerConfig>>,
        log: &mut String,
    ) -> std::io::Result<()> {
        let tls = |c: TcpStream| {
            let conn = rustls::ServerConnection::new(cfg.clone().unwrap()).unwrap();
            Wire::Srv(Box::new(rustls::StreamOwned::new(conn, c)))
        };
        enum Wire {
            Plain(TcpStream),
            Srv(Box<rustls::StreamOwned<rustls::ServerConnection, TcpStream>>),
        }
        impl Wire {
            fn io(&mut self) -> &mut dyn ReadWrite {
                match self {
                    Wire::Plain(t) => t,
                    Wire::Srv(t) => t.as_mut(),
                }
            }
        }
        let mut w = if f.smtps {
            log.push_str("[tls]\n");
            tls(c)
        } else {
            Wire::Plain(c)
        };
        let line = |w: &mut Wire| -> std::io::Result<String> {
            let mut l = Vec::new();
            let mut b = [0u8; 1];
            loop {
                if w.io().read(&mut b)? == 0 {
                    return Ok(String::new());
                }
                l.push(b[0]);
                if b[0] == b'\n' {
                    return Ok(String::from_utf8_lossy(&l).into_owned());
                }
            }
        };
        w.io().write_all(b"220 fake ESMTP\r\n")?;
        let mut data = false;
        loop {
            let l = line(&mut w)?;
            if l.is_empty() {
                return Ok(());
            }
            log.push_str(&l);
            if data {
                if l == ".\r\n" {
                    data = false;
                    w.io().write_all(b"250 queued\r\n")?;
                }
                continue;
            }
            let up = l.to_uppercase();
            let is_tls = matches!(w, Wire::Srv(_));
            if up.starts_with("EHLO") {
                let starttls = if cfg.is_some() && !is_tls {
                    "250-STARTTLS\r\n"
                } else {
                    ""
                };
                w.io()
                    .write_all(format!("250-fake\r\n{starttls}250 AUTH PLAIN\r\n").as_bytes())?;
            } else if up.starts_with("STARTTLS") {
                let extra = if f.inject {
                    "220 go ahead\r\n250 injected\r\n"
                } else {
                    "220 go ahead\r\n"
                };
                w.io().write_all(extra.as_bytes())?;
                let Wire::Plain(c) = w else { return Ok(()) };
                log.push_str("[tls]\n");
                w = tls(c);
            } else if up.starts_with("AUTH") {
                w.io().write_all(b"235 ok\r\n")?;
            } else if up.starts_with("DATA") {
                data = true;
                w.io().write_all(b"354 go\r\n")?;
            } else if up.starts_with("QUIT") {
                w.io().write_all(b"221 bye\r\n")?;
                return Ok(());
            } else {
                w.io().write_all(b"250 ok\r\n")?;
            }
        }
    }

    fn email(addr: String, tls: SmtpTls, ca: Option<String>) -> Email {
        Email {
            to: vec!["alice@example.com".into()],
            server: addr,
            from: "akd@cluster.local".into(),
            auth: Some(("akd".into(), "s3cret".into())),
            tls,
            ca,
            server_name: None,
        }
    }

    const MSG: &str = "Subject: x\r\n\r\nhi\r\n";

    #[test]
    fn starttls_upgrades_before_auth_and_checks_the_certificate() {
        let (ca, cert, key) = test_pki("smtp test CA");
        let f = Fake {
            tls: Some((cert, key)),
            ..Fake::default()
        };
        // 不写 smtpTLS：服务器提供 STARTTLS 就升级，AUTH 和邮件都在 TLS 里
        let (addr, rx) = fake_smtp("", f.clone());
        smtp_send(&email(addr, SmtpTls::Auto, Some(ca.clone())), MSG)
            .map_err(|e| match e {
                Fail::Transient(m) | Fail::Permanent(m) => m,
            })
            .unwrap();
        let log = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let (plain, inside) = log.split_once("[tls]\n").expect("upgraded");
        assert!(
            plain.contains("STARTTLS") && !plain.contains("AUTH"),
            "{log}"
        );
        assert!(
            inside.starts_with("EHLO ")
                && inside.contains("AUTH PLAIN")
                && inside.contains("hi\r\n"),
            "EHLO again inside TLS, then AUTH and the message: {log}"
        );
        // 别的 CA：证书校验不过，永久的失败，AUTH 没发出去
        let (other, _, _) = test_pki("rogue CA");
        let (addr, rx) = fake_smtp("", f.clone());
        match smtp_send(&email(addr, SmtpTls::StartTls, Some(other)), MSG) {
            Err(Fail::Permanent(m)) => assert!(m.contains("certificate"), "{m}"),
            Err(Fail::Transient(m)) => panic!("should be permanent: {m}"),
            Ok(()) => panic!("a certificate from another CA must be rejected"),
        }
        let log = rx.recv_timeout(Duration::from_secs(5)).unwrap_or_default();
        assert!(!log.contains("AUTH"), "{log}");
        // 证书上没有的名字
        let (addr, _rx) = fake_smtp("", f.clone());
        let mut e = email(addr, SmtpTls::StartTls, Some(ca.clone()));
        e.server_name = Some("mail.example.com".into());
        assert!(matches!(smtp_send(&e, MSG), Err(Fail::Permanent(m)) if m.contains("certificate")));
        // STARTTLS 的回答后面塞了明文：不升级、断开
        let (addr, _rx) = fake_smtp(
            "",
            Fake {
                inject: true,
                ..f.clone()
            },
        );
        assert!(matches!(
            smtp_send(&email(addr, SmtpTls::Auto, Some(ca)), MSG),
            Err(Fail::Permanent(m)) if m.contains("injection")
        ));
    }

    #[test]
    fn smtps_is_tls_from_the_first_byte() {
        let (ca, cert, key) = test_pki("smtps test CA");
        let (addr, rx) = fake_smtp(
            "",
            Fake {
                tls: Some((cert, key)),
                smtps: true,
                ..Fake::default()
            },
        );
        let mut e = email(addr, SmtpTls::Smtps, Some(ca));
        e.server_name = Some("localhost".into());
        assert!(smtp_send(&e, MSG).is_ok());
        let log = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(
            log.starts_with("[tls]\nEHLO") && log.contains("AUTH PLAIN"),
            "{log}"
        );
        assert!(!log.contains("STARTTLS"), "no STARTTLS inside SMTPS: {log}");
        assert_eq!(
            host_port(&Email {
                server: "mail".into(),
                tls: SmtpTls::Smtps,
                ..Default::default()
            }),
            ("mail".into(), 465)
        );
        assert_eq!(
            host_port(&Email {
                server: "[::1]:2525".into(),
                ..Default::default()
            }),
            ("::1".into(), 2525)
        );
    }

    #[test]
    fn auth_is_not_sent_in_clear_text() {
        // 服务器没有 STARTTLS：要 AUTH 的不发（永久的失败），不要 AUTH 的照常明文发，smtpTLS: none 才明文发 AUTH
        let (addr, rx) = fake_smtp("", Fake::default());
        match smtp_send(&email(addr.clone(), SmtpTls::Auto, None), MSG) {
            Err(Fail::Permanent(m)) => assert!(m.contains("not sending AUTH in clear text"), "{m}"),
            _ => panic!("AUTH must not go out in clear text"),
        }
        let log = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(!log.contains("AUTH"), "{log}");
        let mut e = email(addr.clone(), SmtpTls::Auto, None);
        e.auth = None;
        assert!(smtp_send(&e, MSG).is_ok());
        assert!(matches!(
            smtp_send(&email(addr.clone(), SmtpTls::StartTls, None), MSG),
            Err(Fail::Permanent(m)) if m.contains("does not offer STARTTLS")
        ));
        assert!(smtp_send(&email(addr, SmtpTls::None, None), MSG).is_ok());
    }

    #[test]
    fn the_delivery_log_is_in_the_state() {
        let mut s = State::default();
        let mut done = Vec::new();
        for i in 0..(LOG_MAX as u64 + 3) {
            done.push(Delivery {
                approval: 9_000 + i,
                event: "approval.requested".into(),
                channel: "email".into(),
                target: "a@x via m:25".into(),
                attempts: 2,
                ok: i % 2 == 0,
                error: String::new(),
                ts: 1,
                id: 0,
            });
        }
        drain_into(&mut s, done);
        assert_eq!(s.notify_log.len(), LOG_MAX);
        let last = s.notify_log.values().next_back().unwrap().clone();
        assert_eq!(last.approval, 9_000 + LOG_MAX as u64 + 2);
        // 持久化的样子读得回来
        let j = Json::parse(&delivery_json(&last.id, &last)).unwrap();
        let mut t = State::default();
        restore_delivery(&mut t, &j).unwrap();
        assert_eq!(t.notify_log.get(&last.id), Some(&last));
        assert_eq!(t.next_notify, last.id);
        let shown = Json::parse(&log_json(&t, Some(last.approval))).unwrap();
        assert_eq!(shown.arr().map(|a| a.len()), Some(1));
    }

    #[test]
    fn smtp_with_auth_retries_a_transient_error() {
        let (addr, rx) = fake_smtp("421 try again later\r\n", Fake::default());
        let e = Email {
            to: vec!["alice@example.com".into(), "bob@example.com".into()],
            server: addr,
            from: "akd@cluster.local".into(),
            auth: Some(("akd".into(), "s3cret".into())),
            // 假的服务器没有 STARTTLS：明确说明文（以前的行为）
            tls: SmtpTls::None,
            ..Default::default()
        };
        let msg = mail_text(
            &e,
            "[ak] approval #7 requested",
            "line 1\n.starts with a dot\n",
            &[],
            1_798_700_000,
        );
        let (ok, attempts, err) = with_retries(
            Retry {
                retries: 3,
                backoff_ms: 10,
            },
            || smtp_send(&e, &msg),
        );
        assert!(ok, "{err}");
        assert_eq!(attempts, 2, "the 421 was retried");
        let log = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let tok = json::b64_encode(b"\0akd\0s3cret");
        assert!(log.contains(&format!("AUTH PLAIN {tok}")), "{log}");
        assert!(
            log.contains("RCPT TO:<alice@example.com>")
                && log.contains("RCPT TO:<bob@example.com>")
        );
        assert!(log.contains("Subject: [ak] approval #7 requested\r\n"));
        assert!(
            log.contains("\r\n..starts with a dot\r\n"),
            "dot-stuffed: {log}"
        );
        assert!(log.contains("Date: Thu, 31 Dec 2026 "), "{log}");
    }

    #[test]
    fn smtp_permanent_error_is_not_retried() {
        let (addr, _rx) = fake_smtp("554 no thanks\r\n", Fake::default());
        let e = Email {
            to: vec!["a@x".into()],
            server: addr,
            from: "akd@x".into(),
            auth: None,
            ..Default::default()
        };
        let (ok, attempts, err) = with_retries(
            Retry {
                retries: 5,
                backoff_ms: 10,
            },
            || smtp_send(&e, "Subject: x\r\n\r\nhi\r\n"),
        );
        assert!(
            !ok && attempts == 1 && err.contains("554"),
            "{attempts} {err}"
        );
    }

    #[test]
    fn slack_message_format() {
        let p = slack_payload(&approval(), "approval.requested", "1 more of *");
        let j = json::Json::parse(&p).unwrap();
        assert_eq!(
            j.get("text").and_then(json::Json::str),
            Some("approval #7 requested: http for pod ops/deploy")
        );
        let blocks = j.get("blocks").and_then(json::Json::arr).unwrap();
        assert_eq!(
            blocks[0].get("type").and_then(json::Json::str),
            Some("header")
        );
        let sec = blocks[1]
            .at(&["text", "text"])
            .and_then(json::Json::str)
            .unwrap();
        assert!(sec.contains("*Tool:* http") && sec.contains("*Waiting for:* 1 more of *"));
        assert!(sec.contains("akctl approval approve 7"));
    }

    #[test]
    fn retries_and_backoff() {
        let mut n = 0;
        let t = std::time::Instant::now();
        let (ok, attempts, err) = with_retries(
            Retry {
                retries: 2,
                backoff_ms: 20,
            },
            || {
                n += 1;
                Err(Fail::Transient(format!("try {n}")))
            },
        );
        assert!(!ok && attempts == 3 && err == "try 3");
        assert!(
            t.elapsed() >= Duration::from_millis(60),
            "20 + 40 ms of backoff"
        );
        assert_eq!(mail_date(0), "Thu, 1 Jan 1970 00:00:00 +0000");
    }
}
