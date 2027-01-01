//! 人工批准的通知渠道（策略在 approvals.rs，ConfigMap `ak-approval` 里配，每个命名空间自己的）：
//!
//! ```yaml
//! notifyURLs: http://pager:8080/ak            # 通用 webhook：POST {"type","approval","waitingFor"}
//! notifySecret: approval-hook/key             #   （配了时带 X-AK-Signature: sha256=…）
//! notifySlack: https://hooks.slack.com/services/T/B/X   # Slack 的 incoming webhook（Slack 的消息格式）
//! notifySlackSecret: slack-hook/url           #   或者把 webhook 地址放在同命名空间的 Secret 里
//! notifyEmail: alice@example.com, secops@example.com    # 邮件：经 SMTP 发给这些人
//! smtpServer: mail.internal:587               #   SMTP 服务器（主机:端口，默认端口 25）
//! smtpFrom: akd@cluster.local                 #   发件人（默认 akd@localhost）
//! smtpAuthSecret: smtp-cred/login             #   AUTH PLAIN 的“用户:密码”（同命名空间的 Secret）
//! notifyRetries: "3"                          # 失败以后再试几次（默认 2，即一共 3 次，最多 10）
//! notifyBackoffMs: "500"                      # 第一次重试前等多久，之后每次翻倍（最多 30 秒）
//! notifyEvents: requested, approved           # 只发这几种（requested、vote、approved、denied、expired；默认全发）
//! ```
//!
//! 每个渠道的每个目标在自己的线程里发（不挡住控制面），失败了按退避重试：连不上、超时、HTTP 5xx / 429、
//! SMTP 4xx 是暂时的，重试；HTTP 4xx、SMTP 5xx 是永久的，不再试。每一次投递（成功、放弃）记在本进程的
//! 投递记录里（最近 500 条，`GET /approvals/notifications`），放弃的再记一行 akd 的日志。
//!
//! 不做：SMTP 的 STARTTLS / SMTPS（只有明文 SMTP，AUTH PLAIN 的密码明文过网络，只该用在本机或内网的中继上）、
//! 邮件的 HTML 正文、Slack 的交互按钮（在 Slack 里点批准）；投递记录不持久化、不复制（主副本换了从空的开始）。
use crate::governance::Approval;
use crate::json::{self, Obj};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Mutex;
use std::time::Duration;

/// 邮件渠道的配置
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Email {
    pub to: Vec<String>,
    /// 主机:端口
    pub server: String,
    pub from: String,
    /// AUTH PLAIN 的（用户, 密码）
    pub auth: Option<(String, String)>,
}

/// 一次投递的结果
#[derive(Debug, Clone)]
pub struct Delivery {
    pub approval: u64,
    pub event: String,
    /// webhook / slack / email
    pub channel: &'static str,
    pub target: String,
    pub attempts: u32,
    pub ok: bool,
    pub error: String,
    pub ts: u64,
}

static LOG: Mutex<VecDeque<Delivery>> = Mutex::new(VecDeque::new());
const LOG_MAX: usize = 500;

fn record(d: Delivery) {
    if !d.ok {
        eprintln!(
            "[approvals] notification {} of approval {} via {} to {} failed after {} attempt(s): {}",
            d.event, d.approval, d.channel, d.target, d.attempts, d.error
        );
    }
    let mut l = LOG.lock().unwrap();
    l.push_back(d);
    while l.len() > LOG_MAX {
        l.pop_front();
    }
}

/// `GET /approvals/notifications[?approval=ID]`
pub fn log_json(approval: Option<u64>) -> String {
    let l = LOG.lock().unwrap();
    json::arr(
        l.iter()
            .filter(|d| approval.is_none_or(|a| a == d.approval))
            .map(|d| {
                Obj::new()
                    .n("approval", d.approval)
                    .s("event", &d.event)
                    .s("channel", d.channel)
                    .s("target", &d.target)
                    .n("attempts", d.attempts as u64)
                    .b("ok", d.ok)
                    .s("error", &d.error)
                    .n("ts", d.ts)
                    .finish()
            }),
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

/// 读一个（可能多行的）SMTP 回答：(代码, 文本)
fn smtp_reply(r: &mut impl BufRead) -> Result<(u16, String), String> {
    let mut text = String::new();
    loop {
        let mut line = String::new();
        if r.read_line(&mut line).map_err(|e| e.to_string())? == 0 {
            return Err("the SMTP server closed the connection".into());
        }
        let l = line.trim_end();
        let code: u16 = l
            .get(..3)
            .and_then(|c| c.parse().ok())
            .ok_or_else(|| format!("bad SMTP reply {l:?}"))?;
        text.push_str(l.get(4..).unwrap_or(""));
        if l.as_bytes().get(3) != Some(&b'-') {
            return Ok((code, text));
        }
        text.push(' ');
    }
}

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

/// 经 SMTP 发一封邮件（一次尝试）
pub fn smtp_send(e: &Email, message: &str) -> Result<(), Fail> {
    let addr = if e.server.contains(':') {
        e.server.clone()
    } else {
        format!("{}:25", e.server)
    };
    let sock = addr
        .to_socket_addrs()
        .map_err(|x| Fail::Transient(format!("{addr}: {x}")))?
        .next()
        .ok_or_else(|| Fail::Transient(format!("{addr}: no address")))?;
    let s = TcpStream::connect_timeout(&sock, Duration::from_secs(10))
        .map_err(|x| Fail::Transient(format!("connect {addr}: {x}")))?;
    let _ = s.set_read_timeout(Some(Duration::from_secs(30)));
    let _ = s.set_write_timeout(Some(Duration::from_secs(30)));
    let mut w = s.try_clone().map_err(|x| Fail::Transient(x.to_string()))?;
    let mut r = BufReader::new(s);
    // 每一步要的回答代码；4xx 暂时的（再试），5xx 永久的
    let mut step = |cmd: Option<String>, want: &[u16], what: &str| -> Result<(), Fail> {
        if let Some(c) = cmd {
            w.write_all(c.as_bytes())
                .map_err(|x| Fail::Transient(x.to_string()))?;
        }
        let (code, text) = smtp_reply(&mut r).map_err(Fail::Transient)?;
        if want.contains(&code) {
            Ok(())
        } else if (400..500).contains(&code) {
            Err(Fail::Transient(format!("SMTP {what}: {code} {text}")))
        } else {
            Err(Fail::Permanent(format!("SMTP {what}: {code} {text}")))
        }
    };
    step(None, &[220], "greeting")?;
    let helo = e.from.split('@').nth(1).unwrap_or("localhost").to_string();
    step(Some(format!("EHLO {helo}\r\n")), &[250], "EHLO")?;
    if let Some((u, p)) = &e.auth {
        let tok = json::b64_encode(format!("\0{u}\0{p}").as_bytes());
        step(Some(format!("AUTH PLAIN {tok}\r\n")), &[235], "AUTH")?;
    }
    step(
        Some(format!("MAIL FROM:<{}>\r\n", e.from)),
        &[250],
        "MAIL FROM",
    )?;
    for to in &e.to {
        step(Some(format!("RCPT TO:<{to}>\r\n")), &[250, 251], "RCPT TO")?;
    }
    step(Some("DATA\r\n".into()), &[354], "DATA")?;
    step(Some(format!("{message}.\r\n")), &[250], "message")?;
    let _ = step(Some("QUIT\r\n".into()), &[221], "QUIT");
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
                channel,
                target,
                attempts,
                ok,
                error,
                ts: crate::state::unix_now(),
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

    /// 假的 SMTP 服务器：第一条连接回 421（暂时不行），之后正常收；记下每条连接收到的命令和邮件
    fn fake_smtp(first: &'static str) -> (String, std::sync::mpsc::Receiver<String>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap().to_string();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for (i, c) in l.incoming().enumerate() {
                let Ok(c) = c else { break };
                let mut w = c.try_clone().unwrap();
                let mut r = BufReader::new(c);
                if i == 0 {
                    let _ = w.write_all(first.as_bytes());
                    continue;
                }
                let _ = w.write_all(b"220 fake ESMTP\r\n");
                let mut log = String::new();
                let mut data = false;
                loop {
                    let mut line = String::new();
                    if r.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    log.push_str(&line);
                    if data {
                        if line == ".\r\n" {
                            data = false;
                            let _ = w.write_all(b"250 queued\r\n");
                        }
                        continue;
                    }
                    let up = line.to_uppercase();
                    let reply: &[u8] = if up.starts_with("EHLO") {
                        b"250-fake\r\n250 AUTH PLAIN\r\n"
                    } else if up.starts_with("AUTH") {
                        b"235 ok\r\n"
                    } else if up.starts_with("DATA") {
                        data = true;
                        b"354 go\r\n"
                    } else if up.starts_with("QUIT") {
                        let _ = w.write_all(b"221 bye\r\n");
                        break;
                    } else {
                        b"250 ok\r\n"
                    };
                    let _ = w.write_all(reply);
                }
                let _ = tx.send(log);
            }
        });
        (addr, rx)
    }

    #[test]
    fn smtp_with_auth_retries_a_transient_error() {
        let (addr, rx) = fake_smtp("421 try again later\r\n");
        let e = Email {
            to: vec!["alice@example.com".into(), "bob@example.com".into()],
            server: addr,
            from: "akd@cluster.local".into(),
            auth: Some(("akd".into(), "s3cret".into())),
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
        let (addr, _rx) = fake_smtp("554 no thanks\r\n");
        let e = Email {
            to: vec!["a@x".into()],
            server: addr,
            from: "akd@x".into(),
            auth: None,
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
