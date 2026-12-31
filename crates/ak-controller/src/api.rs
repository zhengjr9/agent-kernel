//! HTTP API。
//!
//! | 方法 | 路径 | 说明 |
//! |------|------|------|
//! | GET  | /healthz | 存活检查 |
//! | GET  | /nodes | 节点列表 |
//! | GET  | /tasks | 任务列表 |
//! | POST | /tasks?fuel=&caps=&require=vmx&node= | 提交任务，请求体是 AgentScript 源码 |
//! | GET  | /tasks/{id}?wait=秒 | 查任务；带 wait 时长轮询直到结束 |
//! | GET  | /hooks | Hook 列表 |
//! | POST | /hooks?point=&owner=&caps= | 注册 AI Agent Hook，请求体是 AgentScript 源码 |
//! | DELETE | /hooks/{id} | 卸载 Hook |
//! | GET  | /events?since=序号&wait=秒 | 事件流（外部 AI Agent 订阅这里） |
//!
//! 所有 GET 支持 `format=text`，返回给人看的表格（akctl 用它）。
use crate::json::{self, Obj};
use crate::state::{State, TaskSpec};
use crate::Shared;
use ak_proto::split_list;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::thread;
use std::time::{Duration, Instant};

pub(crate) const MAX_BODY: usize = 256 * 1024;
const MAX_WAIT: u64 = 300;

#[derive(Default, Clone)]
pub struct Req {
    pub method: String,
    pub path: String,
    pub query: HashMap<String, String>,
    pub body: String,
    /// Authorization 请求头
    pub auth: Option<String>,
    /// 认证后的用户（handle 填写）
    pub user: Option<crate::auth::User>,
    /// Accept 请求头（kubectl 用它要服务端表格：`as=Table`）
    pub accept: String,
    /// Content-Type 请求头（PATCH 的种类：merge / strategic-merge / json-patch）
    pub ctype: String,
    /// 原始请求体（protobuf 这类二进制内容用它）
    pub raw: Vec<u8>,
    /// 请求行里的原始目标（路径 + 查询串），转发给主副本时用
    pub target: String,
    /// X-AK-HA-Token：副本之间互相调用 /ha/* 用
    pub ha_token: Option<String>,
    /// 其他请求头（名字小写）：Impersonate-*、Upgrade、Sec-WebSocket-* 等
    pub headers: Vec<(String, String)>,
}

impl Req {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
    pub fn headers_all(&self, name: &str) -> Vec<String> {
        self.headers
            .iter()
            .filter(|(k, _)| k == name)
            .map(|(_, v)| v.clone())
            .collect()
    }
}

#[derive(Debug)]
pub struct Resp {
    pub code: u16,
    pub ctype: &'static str,
    pub body: String,
}

impl Resp {
    pub fn json(code: u16, body: String) -> Resp {
        Resp {
            code,
            ctype: "application/json",
            body,
        }
    }
    pub fn text(body: String) -> Resp {
        Resp {
            code: 200,
            ctype: "text/plain; charset=utf-8",
            body,
        }
    }
    pub fn err(code: u16, msg: &str) -> Resp {
        Resp::json(code, Obj::new().s("error", msg).finish())
    }
}

thread_local! {
    /// 这个连接线程的套接字（exec / attach 会话要临时把读超时改短）
    pub static SOCK: std::cell::RefCell<Option<std::net::TcpStream>> =
        const { std::cell::RefCell::new(None) };
}

pub fn serve(listener: TcpListener, st: Shared) {
    for conn in listener.incoming() {
        let Ok(s) = conn else { continue };
        let st = st.clone();
        thread::spawn(move || {
            let _ = s.set_read_timeout(Some(Duration::from_secs(30)));
            SOCK.with(|c| *c.borrow_mut() = s.try_clone().ok());
            let mut s = s;
            let _ = handle(&mut s, st);
        });
    }
}

/// 读 PEM 证书链和私钥，建 TLS 服务端配置。
pub fn tls_config(
    cert: &std::path::Path,
    key: &std::path::Path,
    client_ca: Option<&std::path::Path>,
) -> Result<std::sync::Arc<rustls::ServerConfig>, String> {
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer};
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(cert)
        .map_err(|e| format!("read {}: {e}", cert.display()))?
        .collect::<Result<_, _>>()
        .map_err(|e| format!("parse {}: {e}", cert.display()))?;
    if certs.is_empty() {
        return Err(format!("no certificate in {}", cert.display()));
    }
    let key =
        PrivateKeyDer::from_pem_file(key).map_err(|e| format!("read {}: {e}", key.display()))?;
    // ring 后端没有后量子密钥交换（所以被标成 deprecated），但不需要 cmake / C++ 工具链
    #[allow(deprecated)]
    let provider = std::sync::Arc::new(rustls::crypto::ring::default_provider());
    let b = rustls::ServerConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?;
    let b = match client_ca {
        None => b.with_no_client_auth(),
        Some(ca) => {
            // 客户端证书可选：不带证书的连接照常用令牌（见 x509.rs）
            let mut roots = rustls::RootCertStore::empty();
            for c in CertificateDer::pem_file_iter(ca)
                .map_err(|e| format!("read {}: {e}", ca.display()))?
            {
                let c = c.map_err(|e| format!("parse {}: {e}", ca.display()))?;
                roots.add(c).map_err(|e| format!("{}: {e}", ca.display()))?;
            }
            if roots.is_empty() {
                return Err(format!("no certificate in {}", ca.display()));
            }
            let v = rustls::server::WebPkiClientVerifier::builder_with_provider(
                std::sync::Arc::new(roots),
                provider,
            )
            .allow_unauthenticated()
            .build()
            .map_err(|e| format!("client CA: {e}"))?;
            b.with_client_cert_verifier(v)
        }
    };
    let cfg = b
        .with_single_cert(certs, key)
        .map_err(|e| format!("certificate/key: {e}"))?;
    Ok(std::sync::Arc::new(cfg))
}

/// HTTPS 监听：每个连接先做 TLS 握手，之后和明文 HTTP 走同一套处理。
pub fn serve_tls(listener: TcpListener, cfg: std::sync::Arc<rustls::ServerConfig>, st: Shared) {
    for conn in listener.incoming() {
        let Ok(tcp) = conn else { continue };
        let st = st.clone();
        let cfg = cfg.clone();
        thread::spawn(move || {
            let _ = tcp.set_read_timeout(Some(Duration::from_secs(30)));
            SOCK.with(|c| *c.borrow_mut() = tcp.try_clone().ok());
            let Ok(conn) = rustls::ServerConnection::new(cfg) else {
                return;
            };
            let mut tls = rustls::StreamOwned::new(conn, tcp);
            // 先握手，拿到（已校验的）客户端证书
            while tls.conn.is_handshaking() {
                if tls.conn.complete_io(&mut tls.sock).is_err() {
                    return;
                }
            }
            let who = tls
                .conn
                .peer_certificates()
                .and_then(|c| c.first())
                .and_then(|c| crate::x509::user(c.as_ref()));
            crate::x509::CLIENT.with(|c| *c.borrow_mut() = who);
            let _ = handle(&mut tls, st);
            tls.conn.send_close_notify();
            let _ = tls.flush();
        });
    }
}

pub(crate) fn url_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < b.len() => {
                match u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("zz"), 16)
                {
                    Ok(v) => {
                        out.push(v);
                        i += 2;
                    }
                    Err(_) => out.push(b'%'),
                }
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub(crate) fn read_req<S: Read>(stream: &mut S) -> std::io::Result<Option<Req>> {
    let mut r = BufReader::new(stream);
    let mut first = String::new();
    if r.read_line(&mut first)? == 0 {
        return Ok(None);
    }
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let target = parts.next().unwrap_or("/").to_string();
    let mut len = 0usize;
    let mut auth = None;
    let mut accept = String::new();
    let mut ctype = String::new();
    let mut ha_token = None;
    let mut headers = Vec::new();
    let mut chunked = false;
    loop {
        let mut h = String::new();
        if r.read_line(&mut h)? == 0 || h == "\r\n" || h == "\n" {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                len = v.trim().parse().unwrap_or(0);
            } else if k.eq_ignore_ascii_case("authorization") {
                auth = Some(v.trim().to_string());
            } else if k.eq_ignore_ascii_case("accept") {
                accept = v.trim().to_string();
            } else if k.eq_ignore_ascii_case("content-type") {
                ctype = v.trim().to_string();
            } else if k.eq_ignore_ascii_case("x-ak-ha-token") {
                ha_token = Some(v.trim().to_string());
            } else if k.eq_ignore_ascii_case("transfer-encoding") {
                // kubectl create --raw -f 文件这类流式上传用分块编码
                chunked = v.to_ascii_lowercase().contains("chunked");
            } else if headers.len() < 64 {
                headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
            }
        }
    }
    // 副本之间复制的状态快照可能很大（里面有卷的数据）
    let limit = if target.starts_with("/ha/") {
        512 * 1024 * 1024
    } else {
        MAX_BODY
    };
    if len > limit {
        return Ok(Some(Req {
            method: "TOOBIG".into(),
            path: target,
            query: HashMap::new(),
            body: String::new(),
            auth: None,
            user: None,
            ..Default::default()
        }));
    }
    let body = if chunked {
        let mut body = Vec::new();
        loop {
            let mut size = String::new();
            if r.read_line(&mut size)? == 0 {
                break;
            }
            let n = usize::from_str_radix(size.trim().split(';').next().unwrap_or("0"), 16)
                .unwrap_or(0);
            if n == 0 {
                // 结尾的空行（不支持尾部头）
                let mut end = String::new();
                r.read_line(&mut end)?;
                break;
            }
            if body.len() + n > limit {
                return Ok(Some(Req {
                    method: "TOOBIG".into(),
                    path: target,
                    ..Default::default()
                }));
            }
            let at = body.len();
            body.resize(at + n, 0);
            r.read_exact(&mut body[at..])?;
            let mut crlf = String::new();
            r.read_line(&mut crlf)?;
        }
        body
    } else {
        let mut body = vec![0u8; len];
        r.read_exact(&mut body)?;
        body
    };
    let (path, qs) = target.split_once('?').unwrap_or((&target, ""));
    let query = qs
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            (url_decode(k), url_decode(v))
        })
        .collect();
    Ok(Some(Req {
        method,
        path: path.to_string(),
        query,
        body: String::from_utf8_lossy(&body).into_owned(),
        auth,
        user: None,
        accept,
        ctype,
        raw: body,
        target,
        ha_token,
        headers,
    }))
}

/// 跟随者把请求原样转发给主副本，再把响应（包括 watch 的分块流）原样抄回去。
fn proxy<S: Read + Write>(stream: &mut S, req: &Req, leader: &str) -> std::io::Result<()> {
    let up = std::net::TcpStream::connect_timeout(
        &match leader.parse() {
            Ok(a) => a,
            Err(_) => {
                return write_resp(
                    stream,
                    &crate::k8s_api::status_err(502, "BadGateway", "bad leader address"),
                )
            }
        },
        Duration::from_secs(3),
    );
    let mut up = match up {
        Ok(u) => u,
        Err(e) => {
            return write_resp(
                stream,
                &crate::k8s_api::status_err(
                    503,
                    "ServiceUnavailable",
                    &format!("leader {leader} is not reachable: {e}"),
                ),
            )
        }
    };
    let mut head = format!(
        "{} {} HTTP/1.1\r\nHost: {leader}\r\nConnection: close\r\n",
        req.method, req.target
    );
    if let Some(a) = &req.auth {
        head.push_str(&format!("Authorization: {a}\r\n"));
    }
    if !req.accept.is_empty() {
        head.push_str(&format!("Accept: {}\r\n", req.accept));
    }
    if !req.ctype.is_empty() {
        head.push_str(&format!("Content-Type: {}\r\n", req.ctype));
    }
    // 身份伪装（kubectl --as / --as-group）也转给主副本，由它检查
    for (k, v) in &req.headers {
        if k.starts_with("impersonate-") {
            head.push_str(&format!("{k}: {v}\r\n"));
        }
    }
    head.push_str(&format!(
        "Content-Length: {}\r\nX-AK-Forwarded: 1\r\n\r\n",
        req.raw.len()
    ));
    up.write_all(head.as_bytes())?;
    up.write_all(&req.raw)?;
    let mut buf = [0u8; 16 * 1024];
    loop {
        let n = up.read(&mut buf)?;
        if n == 0 {
            break;
        }
        stream.write_all(&buf[..n])?;
        stream.flush()?;
    }
    Ok(())
}

fn handle<S: Read + Write>(stream: &mut S, st: Shared) -> std::io::Result<()> {
    let Some(req) = read_req(stream)? else {
        return Ok(());
    };
    if !crate::audit::enabled() {
        return handle_req(stream, st, req);
    }
    // 审计日志（audit.rs）：记下请求，处理完记 ResponseComplete（出了 panic 记 Panic）
    let peer = SOCK.with(|c| c.borrow().as_ref().and_then(|s| s.peer_addr().ok()));
    crate::audit::begin(&req, peer.map(|p| p.ip()));
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handle_req(stream, st, req)));
    match r {
        Ok(r) => {
            crate::audit::end(false);
            r
        }
        Err(p) => {
            crate::audit::end(true);
            std::panic::resume_unwind(p)
        }
    }
}

thread_local! {
    /// 这次请求的回答要编码成 CBOR（cbor.rs）
    static WANT_CBOR: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// 这次请求的回答要编码成 protobuf（pbx.rs）：0 不要，1 优先，2 只收 protobuf
    static WANT_PB: std::cell::Cell<u8> = const { std::cell::Cell::new(0) };
}

/// 这次请求的客户端要 protobuf（watch 用来决定事件流的格式）
pub fn wants_protobuf() -> bool {
    WANT_PB.with(|w| w.get() > 0)
}

fn handle_req<S: Read + Write>(stream: &mut S, st: Shared, mut req: Req) -> std::io::Result<()> {
    // 上一个请求剩下的警告不能带到这个请求的回答里
    crate::webhook::take_warnings();
    // CBOR（cbor.rs）：请求体先解成 JSON，回答按 Accept 编码
    // 只有资源的请求（`/api/v1/…`、`/apis/<组>/<版本>/…`）用 CBOR，发现文档和 OpenAPI 照旧是 JSON
    let segs = req.path.trim_matches('/').split('/').count();
    let resource_path =
        (req.path.starts_with("/api/") && segs > 2) || (req.path.starts_with("/apis/") && segs > 3);
    // Accept 按 kube-apiserver 的协商规整（pbx.rs：protobuf 的 Table 不能用，第一个能用的项说了算）
    crate::pbx::take_unstructured();
    crate::pbx::set_meta_target("");
    if resource_path {
        match crate::pbx::normalize_accept(&req.accept) {
            Some(a) => {
                req.accept = a;
                crate::pbx::set_meta_target(&req.accept);
            }
            None => {
                let body = r#"{"kind":"Status","apiVersion":"v1","metadata":{},"status":"Failure","message":"only the following media types are accepted: application/json, application/yaml, application/vnd.kubernetes.protobuf","reason":"NotAcceptable","code":406}"#;
                return write_resp(stream, &Resp::json(406, body.to_string()));
            }
        }
    }
    WANT_CBOR.with(|w| w.set(resource_path && crate::cbor::wanted(&req.accept)));
    // protobuf（pbx.rs）：client-go 和 kubectl 的 typed 客户端发 `application/vnd.kubernetes.protobuf, */*`
    WANT_PB.with(|w| {
        w.set(match (resource_path, crate::pbx::wanted(&req.accept)) {
            (true, true) if crate::pbx::only(&req.accept) => 2,
            (true, true) => 1,
            _ => 0,
        })
    });
    let ct = req.ctype.to_ascii_lowercase();
    if (ct.starts_with("application/cbor") || ct.starts_with("application/apply-patch+cbor"))
        && !req.raw.is_empty()
    {
        match crate::cbor::decode(&req.raw) {
            Ok(j) => {
                req.body = j.to_string();
                req.raw = req.body.as_bytes().to_vec();
                req.ctype = if ct.starts_with("application/apply-patch") {
                    "application/apply-patch+yaml".into()
                } else {
                    "application/json".into()
                };
            }
            Err(e) => {
                WANT_CBOR.with(|w| w.set(false));
                return write_resp(
                    stream,
                    &crate::k8s_api::status_err(
                        400,
                        "BadRequest",
                        &format!("invalid CBOR request body: {e}"),
                    ),
                );
            }
        }
    }
    // 高可用：副本自己的状态（成员管理 /ha/members 要认证，走下面的流程）
    if req.path.starts_with("/ha/") && !is_members(&req.path) {
        let (code, body) = crate::ha::handle(
            &st,
            &req.method,
            &req.path,
            req.ha_token.as_deref(),
            &req.body,
        );
        return write_resp(stream, &Resp::json(code, body));
    }
    // 跟随者不处理 API 请求，转发给主副本（主副本自己做认证和授权）
    if req.path != "/healthz" {
        let fwd = {
            let s = st.lock().unwrap();
            match &s.ha {
                Some(h) if h.role != crate::ha::Role::Leader => Some(h.leader_api()),
                _ => None,
            }
        };
        if let Some(leader) = fwd {
            return match leader {
                Some(addr) => proxy(stream, &req, &addr),
                None => write_resp(
                    stream,
                    &crate::k8s_api::status_err(
                        503,
                        "ServiceUnavailable",
                        "no leader elected yet, retry in a moment",
                    ),
                ),
            };
        }
    }
    // ServiceAccount 令牌的发现文档和公钥：别的系统离线验证令牌用，不需要认证
    if req.method == "GET" && req.path == "/.well-known/openid-configuration" {
        return write_resp(
            stream,
            &Resp::json(200, crate::serviceaccount::openid_configuration()),
        );
    }
    if req.method == "GET" && req.path == "/openid/v1/jwks" {
        let body = crate::serviceaccount::jwks(&mut st.lock().unwrap());
        return write_resp(stream, &Resp::json(200, body));
    }
    // 认证 + RBAC 授权（/healthz 除外）
    if req.path != "/healthz" {
        // OIDC 的 ID 令牌（oidc.rs）：可能要取签发者的公钥，在拿状态锁之前验
        let oidc_user = if crate::oidc::enabled() {
            crate::oidc::authenticate(req.auth.as_deref())
        } else {
            None
        };
        let s = st.lock().unwrap();
        // 先认静态令牌，再认 ServiceAccount 令牌和 OIDC 令牌，都没有时认客户端证书
        let user = s
            .auth
            .authenticate(req.auth.as_deref())
            .or_else(|| {
                req.auth
                    .as_deref()
                    .and_then(|h| h.strip_prefix("Bearer "))
                    .and_then(|t| crate::serviceaccount::verify(&s, t.trim()))
            })
            .or(oidc_user)
            .or_else(|| req.auth.is_none().then(crate::x509::current).flatten());
        let Some(user) = user else {
            drop(s);
            // 只记录有没有带、是什么方案，不记录令牌本身
            let scheme = req
                .auth
                .as_deref()
                .map(|a| a.split_whitespace().next().unwrap_or("").to_string());
            eprintln!(
                "[api] 401 {} {} (authorization: {})",
                req.method,
                req.path,
                scheme.as_deref().unwrap_or("none")
            );
            return write_resp(
                stream,
                &crate::k8s_api::status_err(401, "Unauthorized", "missing or invalid bearer token"),
            );
        };
        // 身份伪装：Impersonate-User / Impersonate-Group（kubectl --as / --as-group），要有 impersonate 权限
        let original = user.clone();
        let user = match crate::auth::impersonate(&s, &user, &req) {
            Ok(u) => u,
            Err(msg) => {
                drop(s);
                crate::audit::authenticated(&original, None, attr_for(&req).as_ref());
                crate::audit::decision(false, &msg);
                return write_resp(stream, &crate::k8s_api::status_err(403, "Forbidden", &msg));
            }
        };
        let attr = attr_for(&req);
        crate::audit::authenticated(
            &user,
            (original.name != user.name || original.groups != user.groups).then_some(&original),
            attr.as_ref(),
        );
        if let Some(a) = &attr {
            if !crate::auth::authorize(&s, &user, a) {
                let msg = crate::auth::deny_message(&user, a);
                drop(s);
                crate::audit::decision(false, "");
                return write_resp(stream, &crate::k8s_api::status_err(403, "Forbidden", &msg));
            }
            crate::audit::decision(true, "RBAC: allowed");
        }
        req.user = Some(user);
    }
    // 高可用的成员管理：只有管理员（RBAC 里 * 组的 * 资源）可以用，跟随者已经转给了主副本
    if is_members(&req.path) {
        let (code, body) = crate::ha::members_api(&st, &req.method, &req.path, &req.body);
        return write_resp(stream, &Resp::json(code, body));
    }
    // API Priority and Fairness（apf.rs）：分类、排队；exec / attach / port-forward / logs -f 这样的长连接不受限，
    // watch 只在开始时排队
    crate::apf::take_headers();
    let long_running = crate::exec::parse(&req.path).is_some()
        || crate::exec::parse_attach(&req.path).is_some()
        || crate::portforward::parse(&req.path).is_some()
        || (req
            .query
            .get("follow")
            .is_some_and(|v| v == "true" || v == "1")
            && log_path(&req.path).is_some());
    let mut _seat = None;
    if req.path != "/healthz" && !long_running {
        if let Some(user) = req.user.clone() {
            let attr = attr_for(&req);
            let verb = req.method.to_ascii_lowercase();
            let w = match &attr {
                Some(a) => crate::apf::What::Resource(a),
                None => crate::apf::What::NonResource(&verb, &req.path),
            };
            match crate::apf::admit(&req, &user, &w) {
                Ok(s) => _seat = Some(s),
                Err(r) => return write_resp(stream, &r),
            }
        }
    }
    if req.method == "GET" && req.path == "/debug/api_priority_and_fairness/dump_priority_levels" {
        return write_resp(
            stream,
            &Resp {
                code: 200,
                ctype: "text/plain",
                body: crate::apf::dump(),
            },
        );
    }
    let is_k8s = req.path.starts_with("/api/") || req.path.starts_with("/apis/");
    let watch = req
        .query
        .get("watch")
        .map(|w| w == "true" || w == "1")
        .unwrap_or(false);
    if let Some((ns, name)) = crate::exec::parse(&req.path) {
        if matches!(req.method.as_str(), "GET" | "POST") {
            crate::audit::started(200);
            // 老的 SPDY/3.1 升级（kubectl 1.30 以前、client-go 的 SPDY executor）
            if crate::spdy::is_spdy(&req) {
                return crate::spdy::serve_exec(stream, &req, &st, &ns, &name);
            }
            return crate::exec::serve(stream, &req, &st, &ns, &name);
        }
    }
    if let Some((ns, name)) = crate::exec::parse_attach(&req.path) {
        if matches!(req.method.as_str(), "GET" | "POST") {
            crate::audit::started(200);
            // 老的 SPDY/3.1 升级（kubectl 1.30 以前、client-go 的 SPDY executor）
            if crate::spdy::is_spdy(&req) {
                return crate::spdy::serve_attach(stream, &req, &st, &ns, &name);
            }
            return crate::exec::serve_attach(stream, &req, &st, &ns, &name);
        }
    }
    // kubectl logs -f：Pod 的输出来一段送一段
    if req.method == "GET"
        && req
            .query
            .get("follow")
            .is_some_and(|v| v == "true" || v == "1")
    {
        if let Some((ns, name)) = log_path(&req.path) {
            crate::audit::started(200);
            let ctr = req.query.get("container").cloned();
            return crate::exec::serve_logs_follow(stream, &st, &ns, &name, ctr.as_deref());
        }
    }
    if let Some((ns, name)) = crate::portforward::parse(&req.path) {
        if matches!(req.method.as_str(), "GET" | "POST") {
            crate::audit::started(200);
            // 老的 SPDY/3.1 升级（kubectl 1.30 以前、client-go 的 SPDY executor）
            if crate::spdy::is_spdy(&req) {
                return crate::spdy::serve_portforward(stream, &req, &st, &ns, &name);
            }
            return crate::portforward::serve(stream, &req, &st, &ns, &name);
        }
    }
    // 高可用：主副本确认自己还是主副本（最近联系上多数副本）才回答读请求
    if req.method == "GET" && !crate::ha::read_ok(&st) {
        return write_resp(
            stream,
            &crate::k8s_api::status_err(
                503,
                "ServiceUnavailable",
                "this replica cannot confirm it is still the leader (no majority); retry in a moment",
            ),
        );
    }
    // 聚合的 API 服务器（APIService，aggregator.rs）：认证和 RBAC 之后原样转过去
    if is_k8s {
        let b = crate::aggregator::target(&st.lock().unwrap(), &req.path);
        if let Some(b) = b {
            crate::audit::started(200);
            return crate::aggregator::proxy(stream, &req, &st, &b);
        }
    }
    if is_k8s && watch && req.method == "GET" {
        crate::audit::started(200);
        if let Some(s) = _seat.as_mut() {
            s.release();
        }
        return crate::k8s_api::watch(stream, &req, &st);
    }
    let mut resp = route(&req, &st);
    // FlowSchema / PriorityLevelConfiguration 改了：马上换配置
    if req.path.starts_with("/apis/flowcontrol.apiserver.k8s.io/")
        && resp.code < 300
        && req.method != "GET"
    {
        crate::apf::refresh(&st);
    }
    // dry run 什么都没改：不用通知 watch，也不用复制
    let dry = crate::dryrun::requested(&req).unwrap_or(false);
    if matches!(req.method.as_str(), "POST" | "PUT" | "PATCH" | "DELETE") && resp.code < 300 && !dry
    {
        crate::k8s_api::observe_watched(&st.lock().unwrap());
    }
    if !dry && !sync_write(&st, &req.method, resp.code) {
        resp = not_committed();
    }
    write_resp(stream, &resp)
}

fn is_members(path: &str) -> bool {
    path == "/ha/members" || path.starts_with("/ha/members/")
}

/// `/api/v1/namespaces/{ns}/pods/{name}/log` → (ns, name)
fn log_path(path: &str) -> Option<(String, String)> {
    let rest = path
        .trim_end_matches('/')
        .strip_prefix("/api/v1/namespaces/")?;
    match rest.split('/').collect::<Vec<_>>().as_slice() {
        [ns, "pods", name, "log"] => Some((ns.to_string(), name.to_string())),
        _ => None,
    }
}

fn not_committed() -> Resp {
    crate::k8s_api::status_err(
        503,
        "ServiceUnavailable",
        "the write was not committed by a majority of replicas within 2s; it may or may not take effect",
    )
}

/// 高可用：写请求成功后，把变化追加成一条 Raft 日志，等它提交（多数副本写盘确认）再回复客户端。
/// 提交不了返回 false。
fn sync_write(st: &Shared, method: &str, code: u16) -> bool {
    if !matches!(method, "POST" | "PUT" | "PATCH" | "DELETE")
        || code >= 300
        || st.lock().unwrap().ha.is_none()
    {
        return true;
    }
    let ok = crate::ha::replicate(st, true);
    if !ok {
        eprintln!("[ha] write was not committed by a majority of replicas");
    }
    ok
}

/// 以某个身份执行一次 API 请求（RBAC 检查 + 路由），给 Agent 的 `api` 工具用。
/// 返回 (HTTP 状态码, 响应体)。
pub fn call_as(st: &Shared, user: crate::auth::User, mut req: Req) -> (u16, String) {
    if req.query.get("watch").map(|w| w == "true" || w == "1") == Some(true) {
        return (400, "watch is not available through the api tool".into());
    }
    {
        let s = st.lock().unwrap();
        if let Some(a) = attr_for(&req) {
            if !crate::auth::authorize(&s, &user, &a) {
                return (403, crate::auth::deny_message(&user, &a));
            }
        }
    }
    req.user = Some(user);
    let method = req.method.clone();
    let r = route(&req, st);
    let dry = crate::dryrun::requested(&req).unwrap_or(false);
    if !dry && !sync_write(st, &method, r.code) {
        let r = not_committed();
        return (r.code, r.body);
    }
    (r.code, r.body)
}

/// 把 `路径?a=b&c=d` 拆成路径和查询参数（给 api 工具用）。
pub fn split_target(target: &str) -> (String, HashMap<String, String>) {
    let (path, qs) = target.split_once('?').unwrap_or((target, ""));
    let query = qs
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            (url_decode(k), url_decode(v))
        })
        .collect();
    (path.to_string(), query)
}

/// 原生接口也映射到 RBAC（API 组 ak.agent）。
fn attr_for(req: &Req) -> Option<crate::auth::Attr> {
    // OpenAPI 文档和 k8s 一样对所有已认证用户开放（system:discovery）
    if req.path.starts_with("/openapi/") {
        return None;
    }
    let is_k8s = req.path.starts_with("/api/")
        || req.path.starts_with("/apis/")
        || req.path == "/api"
        || req.path == "/apis"
        || req.path == "/version";
    if is_k8s {
        return crate::k8s_api::attr_of(req);
    }
    let segs: Vec<&str> = req
        .path
        .trim_matches('/')
        .split('/')
        .filter(|x| !x.is_empty())
        .collect();
    if let Some((resource, ns, verb)) = crate::agent_api::attr(req, &segs) {
        return Some(crate::auth::Attr {
            verb: verb.into(),
            group: "ak.agent".into(),
            resource: resource.into(),
            ns,
            name: segs.get(1).map(|x| x.to_string()),
        });
    }
    let (group, resource) = match segs.first() {
        Some(&"tasks") => ("ak.agent", "tasks"),
        Some(&"hooks") => ("ak.agent", "hooks"),
        Some(&"events") => ("ak.agent", "events"),
        Some(&"nodes") => ("", "nodes"),
        Some(&"transcripts") => ("ak.agent", "transcripts"),
        Some(&"usage") => ("ak.agent", "usage"),
        Some(&"metrics") => ("ak.agent", "metrics"),
        _ => ("*", "*"),
    };
    let named = segs.len() > 1;
    let verb = match (req.method.as_str(), named) {
        ("GET", false) => "list",
        ("GET", true) => "get",
        ("POST", _) => "create",
        ("DELETE", _) => "delete",
        _ => "unknown",
    };
    // 执行记录按命名空间授权：/transcripts/<ns>/<pod>
    let (ns, name) = if segs.first() == Some(&"transcripts") && segs.len() == 3 {
        (Some(segs[1].to_string()), Some(segs[2].to_string()))
    } else {
        (None, segs.get(1).map(|x| x.to_string()))
    };
    // 带命名空间的 Hook：RBAC 按那个命名空间检查（命名空间里的 Role 就能授权）
    let ns = if resource == "hooks" {
        req.query.get("ns").filter(|n| !n.is_empty()).cloned()
    } else {
        ns
    };
    Some(crate::auth::Attr {
        verb: verb.into(),
        group: group.into(),
        resource: resource.into(),
        ns,
        name,
    })
}

pub fn write_resp<W: Write + ?Sized>(w: &mut W, resp: &Resp) -> std::io::Result<()> {
    crate::audit::response(resp.code, &resp.body);
    let reason = match resp.code {
        200 => "OK",
        201 => "Created",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        413 => "Payload Too Large",
        429 => "Too Many Requests",
        422 => "Unprocessable Entity",
        _ => "Error",
    };
    // 准入 webhook 和校验给客户端的警告（kubectl 打印成 `Warning: …`）
    let mut warnings = crate::webhook::warning_headers(&crate::webhook::take_warnings());
    // API Priority and Fairness 的请求头（apf.rs）
    for (k, v) in crate::apf::take_headers() {
        warnings.push_str(&format!("{k}: {v}\r\n"));
    }
    // protobuf（pbx.rs）：有 protobuf 编码的类型按 Accept 编码，没有的照旧发 JSON
    // （客户端只收 protobuf 时回 406，和 Kubernetes 对自定义资源的做法一样）
    // 只要元数据（`as=PartialObjectMetadata[List]`，pbx.rs）：成功的回答转成 PartialObjectMetadata
    let converted = match crate::pbx::meta_target() {
        Some((kind, ver))
            if resp.ctype == "application/json" && (200..300).contains(&resp.code) =>
        {
            match crate::pbx::as_partial(&resp.body, &kind, &ver) {
                Ok(Some(b)) => Some(Resp::json(resp.code, b)),
                Ok(None) => None,
                Err(m) => Some(crate::k8s_api::status_err(406, "NotAcceptable", &m)),
            }
        }
        _ => None,
    };
    let resp = converted.as_ref().unwrap_or(resp);
    let pb = WANT_PB.with(|c| c.replace(0));
    let unstructured = crate::pbx::take_unstructured();
    if pb > 0 && resp.ctype == "application/json" {
        let enc = crate::pbx::encode_text(&resp.body);
        // 自定义资源：kube-apiserver 协商到 protobuf 以后编不了 unstructured 的对象，回 406 的
        // protobuf Status（`*/*` 在后面也一样：协商只看第一个能用的项）
        if enc.is_none() && unstructured {
            WANT_CBOR.with(|c| c.set(false));
            let list = crate::json::Json::parse(&resp.body)
                .ok()
                .is_some_and(|j| j.get("items").is_some());
            let b = crate::pbx::not_marshalable_status(list);
            write!(
                w,
                "HTTP/1.1 406 Not Acceptable\r\nContent-Type: {}\r\nContent-Length: {}\r\n{warnings}Connection: close\r\n\r\n",
                crate::pbx::MEDIA,
                b.len()
            )?;
            w.write_all(&b)?;
            return w.flush();
        }
        if let Some(b) = enc {
            WANT_CBOR.with(|c| c.set(false));
            write!(
                w,
                "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\n{warnings}Connection: close\r\n\r\n",
                resp.code,
                reason,
                crate::pbx::MEDIA,
                b.len()
            )?;
            w.write_all(&b)?;
            return w.flush();
        }
        if pb == 2 {
            WANT_CBOR.with(|c| c.set(false));
            let body = r#"{"kind":"Status","apiVersion":"v1","metadata":{},"status":"Failure","message":"the server does not support protobuf for this resource; accept application/json","reason":"NotAcceptable","code":406}"#;
            write!(
                w,
                "HTTP/1.1 406 Not Acceptable\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{warnings}Connection: close\r\n\r\n{body}",
                body.len()
            )?;
            return w.flush();
        }
    }
    // CBOR（cbor.rs）：JSON 的回答按 Accept 编码
    if WANT_CBOR.with(|c| c.replace(false)) && resp.ctype == "application/json" {
        if let Ok(j) = crate::json::Json::parse(&resp.body) {
            let b = crate::cbor::encode(&j);
            write!(
                w,
                "HTTP/1.1 {} {}\r\nContent-Type: application/cbor\r\nContent-Length: {}\r\n{warnings}Connection: close\r\n\r\n",
                resp.code,
                reason,
                b.len()
            )?;
            w.write_all(&b)?;
            return w.flush();
        }
    }
    write!(
        w,
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\n{warnings}Connection: close\r\n\r\n{}",
        resp.code,
        reason,
        resp.ctype,
        resp.body.len(),
        resp.body
    )?;
    w.flush()
}

fn wait_secs(q: &HashMap<String, String>) -> u64 {
    q.get("wait")
        .and_then(|w| w.parse().ok())
        .unwrap_or(0)
        .min(MAX_WAIT)
}

fn caps_of(q: &HashMap<String, String>) -> Vec<String> {
    q.get("caps")
        .map(|c| split_list(c).map(String::from).collect())
        .unwrap_or_default()
}

pub fn route(req: &Req, st: &Shared) -> Resp {
    let text = req
        .query
        .get("format")
        .map(|f| f == "text")
        .unwrap_or(false);
    let segs: Vec<&str> = req
        .path
        .trim_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    if req.method == "GET" && req.path.trim_end_matches('/') == "/openapi/v2" {
        if crate::openapi2::wants_protobuf_only(&req.accept) {
            return crate::k8s_api::status_err(
                406,
                "NotAcceptable",
                "only application/json is supported for /openapi/v2",
            );
        }
        return Resp::json(200, crate::openapi2::document(&st.lock().unwrap()));
    }
    if req.method == "GET" && segs.first() == Some(&"openapi") {
        let custom = crate::crd::openapi(&st.lock().unwrap(), &req.path);
        return match custom.or_else(|| crate::openapi::serve(&req.path)) {
            Some(doc) => Resp::json(200, doc),
            None => crate::k8s_api::status_err(
                404,
                "NotFound",
                "the server could not find the requested resource (/openapi/v2 and /openapi/v3 are served)",
            ),
        };
    }
    if (matches!(segs.first(), Some(&"api") | Some(&"apis")) || segs == ["version"])
        && req.method != "TOOBIG"
    {
        return crate::k8s_api::route(req, st);
    }
    if req.method != "TOOBIG" {
        if let Some(r) = crate::agent_api::route(req, st, text) {
            return r;
        }
    }
    match (req.method.as_str(), segs.as_slice()) {
        ("TOOBIG", _) => Resp::err(413, "body too large"),
        ("GET", ["healthz"]) => Resp::text("ok\n".into()),
        // 模型 / Agent 的指标（Prometheus 文本格式）、用量和每个 Pod 的执行记录（见 harness.rs）
        ("GET", ["metrics"]) => Resp {
            code: 200,
            ctype: "text/plain; version=0.0.4; charset=utf-8",
            body: crate::harness::metrics(&st.lock().unwrap()) + &crate::plog::metrics(),
        },
        ("GET", ["usage"]) => {
            if text {
                Resp::text(crate::harness::usage(&st.lock().unwrap(), true))
            } else {
                Resp::json(200, crate::harness::usage(&st.lock().unwrap(), false))
            }
        }
        ("GET", ["transcripts"]) => {
            let ns = req.query.get("namespace").map(String::as_str);
            let body = crate::harness::transcripts_list(&st.lock().unwrap(), ns, text);
            if text {
                Resp::text(body)
            } else {
                Resp::json(200, body)
            }
        }
        ("GET", ["transcripts", ns, pod]) => {
            let since = req
                .query
                .get("since")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            let t = crate::harness::transcript(&st.lock().unwrap(), ns, pod, text, since);
            match t {
                Some(b) if text => Resp::text(b),
                Some(b) => Resp::json(200, b),
                None => Resp::err(404, &format!("no transcript for pod {ns}/{pod}")),
            }
        }
        ("GET", ["nodes"]) => {
            let s = st.lock().unwrap();
            if text {
                Resp::text(nodes_table(&s))
            } else {
                Resp::json(200, json::arr(s.nodes.values().map(|n| n.to_json())))
            }
        }
        // 关机 / 重启一个内核节点（节点经 ACPI 让虚拟机断电；QEMU 带 -no-reboot 时重启也会退出）
        ("POST", ["nodes", name, "power"]) => {
            let action = req.query.get("action").map(String::as_str).unwrap_or("off");
            if !["off", "reboot"].contains(&action) {
                return Resp::err(400, "action must be off or reboot");
            }
            let s = st.lock().unwrap();
            match s.nodes.get(*name) {
                Some(n) if n.connected => {
                    n.send(ak_proto::Line::new("POWER").kv("action", action).finish());
                    Resp::json(202, format!("{{\"node\":{:?},\"power\":{action:?}}}", name))
                }
                Some(_) => Resp::err(409, "node is not connected"),
                None => Resp::err(404, "no such node"),
            }
        }
        // 节点内核最近一次报告的崩溃（寄存器、缺页原因、调用栈）
        ("GET", ["nodes", name, "crash"]) => {
            let s = st.lock().unwrap();
            match s.crash_reports.get(*name) {
                Some(t) => Resp::text(format!("{t}\n")),
                None => Resp::err(404, "no crash reported by this node"),
            }
        }
        ("GET", ["tasks"]) => {
            let s = st.lock().unwrap();
            if text {
                Resp::text(tasks_table(&s))
            } else {
                Resp::json(200, json::arr(s.tasks.values().map(|t| t.to_json(false))))
            }
        }
        ("POST", ["tasks"]) => {
            if req.body.trim().is_empty() {
                return Resp::err(400, "empty program");
            }
            let fuel = req
                .query
                .get("fuel")
                .and_then(|f| f.parse().ok())
                .unwrap_or(100_000)
                .clamp(1, 10_000_000);
            let spec = TaskSpec {
                src: req.body.clone(),
                fuel,
                caps: caps_of(&req.query),
                require_vmx: req
                    .query
                    .get("require")
                    .map(|r| r.split(',').any(|x| x == "vmx"))
                    .unwrap_or(false),
                node: req.query.get("node").filter(|n| !n.is_empty()).cloned(),
                selector: Vec::new(),
                runtime: req.query.get("runtime").filter(|r| *r == "l2").cloned(),
                service_account: None,
                automount: None,
                env: Vec::new(),
                volumes: Vec::new(),
                mounts: Vec::new(),
                resources: Default::default(),
                ports: Vec::new(),
                agent: match crate::governance::agent_from_query(&req.query) {
                    Ok(a) => a,
                    Err(e) => return Resp::err(400, &e),
                },
                ..Default::default()
            };
            let r = st.lock().unwrap().try_submit(spec);
            match r {
                Ok(id) => Resp::json(201, Obj::new().n("id", id).finish()),
                Err(e) => Resp::err(403, &e),
            }
        }
        ("GET", ["tasks", id]) => {
            let Ok(id) = id.parse::<u64>() else {
                return Resp::err(400, "bad id");
            };
            let deadline = Instant::now() + Duration::from_secs(wait_secs(&req.query));
            loop {
                {
                    let s = st.lock().unwrap();
                    let Some(t) = s.tasks.get(&id) else {
                        return Resp::err(404, "no such task");
                    };
                    if t.phase.finished() || Instant::now() >= deadline {
                        return if text {
                            let mut o = format!(
                                "task {}  {}  node={}  fuel_used={}  attempts={}\n",
                                t.id,
                                t.phase.name(),
                                t.node.as_deref().unwrap_or("-"),
                                t.fuel_used,
                                t.attempts
                            );
                            if !t.reason.is_empty() {
                                let _ = writeln!(o, "reason: {}", t.reason);
                            }
                            let _ = writeln!(o, "--- output ---\n{}", t.output);
                            Resp::text(o)
                        } else {
                            Resp::json(200, t.to_json(true))
                        };
                    }
                }
                thread::sleep(Duration::from_millis(100));
            }
        }
        ("GET", ["hooks"]) => {
            let s = st.lock().unwrap();
            if text {
                Resp::text(hooks_table(&s))
            } else {
                Resp::json(200, json::arr(s.hooks.values().map(|h| h.to_json())))
            }
        }
        ("POST", ["hooks"]) => crate::agent_api::add_hook(req, st),
        ("DELETE", ["hooks", id]) => {
            let Ok(id) = id.parse::<u64>() else {
                return Resp::err(400, "bad id");
            };
            let user = req
                .user
                .as_ref()
                .map(|u| u.name.clone())
                .unwrap_or_default();
            if st.lock().unwrap().remove_hook_by(id, &user) {
                Resp::json(200, Obj::new().n("removed", id).finish())
            } else {
                Resp::err(404, "no such hook")
            }
        }
        ("GET", ["events"]) => {
            let since: u64 = req
                .query
                .get("since")
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            let deadline = Instant::now() + Duration::from_secs(wait_secs(&req.query));
            loop {
                {
                    let s = st.lock().unwrap();
                    let evs: Vec<_> = s.events.iter().filter(|e| e.seq > since).cloned().collect();
                    if !evs.is_empty() || Instant::now() >= deadline {
                        return if text {
                            let mut o = String::new();
                            for e in &evs {
                                let _ = writeln!(
                                    o,
                                    "#{:<5} {:<12} {:<12} {:<14} {}",
                                    e.seq, e.node, e.source, e.point, e.text
                                );
                            }
                            Resp::text(o)
                        } else {
                            Resp::json(200, json::arr(evs.iter().map(|e| e.to_json())))
                        };
                    }
                }
                thread::sleep(Duration::from_millis(100));
            }
        }
        _ => Resp::err(404, "not found"),
    }
}

fn nodes_table(s: &State) -> String {
    let mut o = format!(
        "{:<14} {:<12} {:>6} {:>8} {:<12} {:<6} {:>5} {:>5} {:<8}\n",
        "NAME", "STATUS", "MEM", "FREE", "VMX", "NESTED", "DONE", "HOOKS", "RUNNING"
    );
    for n in s.nodes.values() {
        let _ = writeln!(
            o,
            "{:<14} {:<12} {:>5}M {:>7}M {:<12} {:<6} {:>5} {:>5} {:<8}",
            n.name,
            n.status(),
            n.mem_mb,
            n.free_mb,
            n.vmx,
            n.nested,
            n.done,
            n.hooks,
            if n.running.is_empty() {
                "-".to_string()
            } else {
                n.running
                    .iter()
                    .map(|t| t.to_string())
                    .collect::<Vec<_>>()
                    .join(",")
            }
        );
    }
    o
}

fn tasks_table(s: &State) -> String {
    let mut o = format!(
        "{:<5} {:<10} {:<14} {:>9} {:<10} {}\n",
        "ID", "PHASE", "NODE", "FUEL", "CAPS", "OUTPUT"
    );
    for t in s.tasks.values() {
        let mut out: String = t.output.replace('\n', "⏎");
        if out.chars().count() > 40 {
            out = out.chars().take(40).collect::<String>() + "…";
        }
        let _ = writeln!(
            o,
            "{:<5} {:<10} {:<14} {:>9} {:<10} {}",
            t.id,
            t.phase.name(),
            t.node.as_deref().unwrap_or("-"),
            t.fuel_used,
            if t.spec.caps.is_empty() {
                "-".into()
            } else {
                t.spec.caps.join(",")
            },
            out
        );
    }
    o
}

fn hooks_table(s: &State) -> String {
    let mut o = format!(
        "{:<4} {:<15} {:<12} {:<12} {:<10} {:<8} {:<10} {}\n",
        "ID", "POINT", "OWNER", "USER", "NAMESPACE", "SIGNED", "CAPS", "INSTALLED"
    );
    for h in s.hooks.values() {
        let inst: Vec<String> = h
            .installed
            .iter()
            .map(|(n, st)| format!("{n}:{st}"))
            .collect();
        let _ = writeln!(
            o,
            "{:<4} {:<15} {:<12} {:<12} {:<10} {:<8} {:<10} {}",
            h.id,
            h.point,
            h.owner,
            h.user,
            h.ns.as_deref().unwrap_or("*"),
            h.signer.as_deref().unwrap_or("-"),
            if h.caps.is_empty() {
                "-".into()
            } else {
                h.caps.join(",")
            },
            inst.join(" ")
        );
    }
    o
}
