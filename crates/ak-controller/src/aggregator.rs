//! 聚合的 API 服务器（`apiregistration.k8s.io/v1` 的 APIService，kube-aggregator 的做法）。
//!
//! APIService 存在 `State::custom` 里（`extres.rs` 的内置资源，`kubectl get apiservices` 有 SERVICE 和
//! AVAILABLE 两列），名字必须是 `<version>.<group>`。写了 `spec.service` 的 APIService 把 `/apis/<group>/<version>`
//! 下的请求（包括 watch 和别的长连接）在认证和 RBAC 之后原样转给那个 Service：
//! - ExternalName 的 Service 连它指的主机和 `spec.service.port`（默认 443），走 HTTPS，服务端证书按
//!   `<服务>.<命名空间>.svc` 和 `spec.caBundle` 校验（`insecureSkipTLSVerify: true` 时不校验）；
//! - 后端是 Pod 的 Service 经 Pod 所在节点的链路以明文 HTTP 发（内核里没有 TLS，和准入 webhook 一样），
//!   这时只有一问一答，没有 watch。
//!
//! 转发时去掉 `Authorization` 和身份伪装的请求头，加上 kube-aggregator 用的前端代理请求头：
//! `X-Remote-User`、每个组一个 `X-Remote-Group`、`X-Remote-Extra-*`（akd 没有前端代理的客户端证书，
//! 扩展服务器要信任 akd 的连接本身）。不可用（下面的检查没过）的 APIService 回 503。
//!
//! 可用性：主副本上每 5 秒（APIService 刚建好时马上）对每个有 service 的 APIService 请求一次
//! `GET /apis/<group>/<version>`（5 秒超时）：2xx 时条件 `Available` 为 True（`Passed`），回来的
//! APIResourceList 记下来合进发现文档（`/apis`、`/apis/<group>/<version>`、聚合发现文档 apidiscovery.k8s.io/v2，
//! `kubectl api-resources` 能看到扩展服务器的资源）；不通时 False（`ServiceNotFound`、`MissingEndpoints`、
//! `FailedDiscoveryCheck`，消息里写着原因）。没有 service 的 APIService 是 `Local`，总是可用。
//! 限制：不列出内置组的 Local APIService（`kubectl get apiservices` 只有自己建的），不按 `groupPriorityMinimum`
//! / `versionPriority` 给发现文档排序（按名字），发现文档缓存只在主副本内存里。
use crate::api::Req;
use crate::json::{self, Json, Obj};
use crate::state::State;
use crate::Shared;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const GROUP: &str = "apiregistration.k8s.io";
pub const CRD: &str = "apiservices.apiregistration.k8s.io";

/// 一个有 service 的 APIService
#[derive(Debug, Clone)]
pub struct Backend {
    pub name: String,
    pub group: String,
    pub version: String,
    pub ns: String,
    pub svc: String,
    pub port: u16,
    pub ca: Option<Vec<u8>>,
    pub insecure: bool,
}

fn backend_of(name: &str, o: &Json) -> Option<Backend> {
    let spec = o.get("spec")?;
    let svc = spec.get("service").filter(|x| **x != Json::Null)?;
    let g = |j: &Json, k: &str| j.get(k).and_then(Json::str).unwrap_or("").to_string();
    Some(Backend {
        name: name.to_string(),
        group: g(spec, "group"),
        version: g(spec, "version"),
        ns: g(svc, "namespace"),
        svc: g(svc, "name"),
        port: svc.get("port").and_then(Json::u64).unwrap_or(443) as u16,
        ca: spec
            .get("caBundle")
            .and_then(Json::str)
            .and_then(json::b64_decode)
            .filter(|c| !c.is_empty()),
        insecure: spec.get("insecureSkipTLSVerify").and_then(Json::bool) == Some(true),
    })
}

/// 所有有 service 的 APIService
pub fn backends(s: &State) -> Vec<Backend> {
    s.custom
        .get(CRD)
        .map(|m| {
            m.iter()
                .filter_map(|((_, n), o)| backend_of(n, &o.obj))
                .collect()
        })
        .unwrap_or_default()
}

/// 这个路径归哪个扩展服务器（`/apis/<group>/<version>[/…]`）
pub fn target(s: &State, path: &str) -> Option<Backend> {
    let rest = path.strip_prefix("/apis/")?;
    let mut it = rest.splitn(3, '/');
    let g = it.next()?;
    let v = it.next().filter(|v| !v.is_empty())?;
    let o = s
        .custom
        .get(CRD)?
        .get(&(String::new(), format!("{v}.{g}")))?;
    backend_of(&format!("{v}.{g}"), &o.obj)
}

fn available(s: &State, name: &str) -> bool {
    s.custom
        .get(CRD)
        .and_then(|m| m.get(&(String::new(), name.to_string())))
        .and_then(|o| o.obj.at(&["status", "conditions"]).cloned())
        .and_then(|c| {
            c.arr().and_then(|a| {
                a.iter()
                    .find(|x| x.get("type").and_then(Json::str) == Some("Available"))
                    .map(|x| x.get("status").and_then(Json::str) == Some("True"))
            })
        })
        .unwrap_or(false)
}

// ------------------------------------------------------------------ 校验

/// APIService 写入前（`extres::check` 调）
pub fn check(j: &mut Json) -> Result<(), Vec<String>> {
    let mut errs = Vec::new();
    let name = j
        .at(&["metadata", "name"])
        .and_then(Json::str)
        .unwrap_or("")
        .to_string();
    let spec = j.get("spec").cloned().unwrap_or(Json::Null);
    let g = |k: &str| spec.get(k).and_then(Json::str).unwrap_or("").to_string();
    let (group, version) = (g("group"), g("version"));
    if version.is_empty() {
        errs.push("spec.version: Required value".into());
    }
    if !version.is_empty() && name != format!("{version}.{group}") {
        errs.push(format!(
            "metadata.name: Invalid value: {name:?}: must be {:?}",
            format!("{version}.{group}")
        ));
    }
    let svc = spec.get("service").filter(|x| **x != Json::Null);
    if let Some(s) = svc {
        for f in ["namespace", "name"] {
            if s.get(f).and_then(Json::str).is_none_or(str::is_empty) {
                errs.push(format!("spec.service.{f}: Required value"));
            }
        }
        if let Some(p) = s.get("port").and_then(Json::u64) {
            if !(1..=65535).contains(&p) {
                errs.push(format!(
                    "spec.service.port: Invalid value: {p}: port is not valid: must be between 1 and 65535, inclusive"
                ));
            }
        }
        if group.is_empty() {
            errs.push("spec.group: Required value: only v1 may have an empty group and it better be legacy kube".into());
        }
        let prio = |k: &str, max: u64| match spec.get(k).and_then(Json::u64) {
            Some(v) if (1..=max).contains(&v) => None,
            Some(v) => Some(format!(
                "spec.{k}: Invalid value: {v}: must be positive and less than {}",
                max + 1
            )),
            None => Some(format!(
                "spec.{k}: Invalid value: 0: must be positive and less than {}",
                max + 1
            )),
        };
        errs.extend(prio("groupPriorityMinimum", 20000));
        errs.extend(prio("versionPriority", 1000));
        let insecure = spec.get("insecureSkipTLSVerify").and_then(Json::bool) == Some(true);
        if let Some(ca) = spec.get("caBundle").and_then(Json::str) {
            if json::b64_decode(ca).is_none() {
                errs.push("spec.caBundle: Invalid value: must be base64-encoded PEM".into());
            } else if insecure && !ca.is_empty() {
                errs.push("spec.insecureSkipTLSVerify: Invalid value: true: may not be true if caBundle is present".into());
            }
        }
        // 已经由 akd 自己提供的组版本不能交给别人
        if crate::k8s_api::Kind::ALL
            .iter()
            .any(|k| k.api() == format!("{group}/{version}"))
            || group.ends_with(".k8s.io")
                && crate::extres::builtin_gv(&format!("{group}/{version}"))
        {
            errs.push(format!(
                "spec.group: Invalid value: {group:?}: {group}/{version} is served by this server"
            ));
        }
    }
    errs.is_empty().then_some(()).ok_or(errs)
}

// ------------------------------------------------------------------ 连接

struct NoVerify;

impl std::fmt::Debug for NoVerify {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("NoVerify")
    }
}

fn algs() -> rustls::crypto::WebPkiSupportedAlgorithms {
    #[allow(deprecated)]
    rustls::crypto::ring::default_provider().signature_verification_algorithms
}

impl rustls::client::danger::ServerCertVerifier for NoVerify {
    fn verify_server_cert(
        &self,
        _: &rustls::pki_types::CertificateDer<'_>,
        _: &[rustls::pki_types::CertificateDer<'_>],
        _: &rustls::pki_types::ServerName<'_>,
        _: &[u8],
        _: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        m: &[u8],
        c: &rustls::pki_types::CertificateDer<'_>,
        d: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(m, c, d, &algs())
    }
    fn verify_tls13_signature(
        &self,
        m: &[u8],
        c: &rustls::pki_types::CertificateDer<'_>,
        d: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(m, c, d, &algs())
    }
    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        algs().supported_schemes()
    }
}

type Tls = rustls::StreamOwned<rustls::ClientConnection, std::net::TcpStream>;

/// 和后端建一条 HTTPS 连接（ExternalName 的 Service）。Pod 的 Service 返回 Ok(None)。
fn connect(st: &Shared, b: &Backend, timeout: Duration) -> Result<Option<(Tls, String)>, String> {
    let ext = {
        let s = st.lock().unwrap();
        match s.services.get(&(b.ns.clone(), b.svc.clone())) {
            None => return Err(format!("service/{} in {:?} is not present", b.svc, b.ns)),
            Some(sv) => sv.external_name.clone(),
        }
    };
    let Some(host) = ext else {
        return Ok(None);
    };
    use std::net::ToSocketAddrs;
    let cfg = if b.insecure {
        #[allow(deprecated)]
        let provider = std::sync::Arc::new(rustls::crypto::ring::default_provider());
        std::sync::Arc::new(
            rustls::ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .map_err(|e| e.to_string())?
                .dangerous()
                .with_custom_certificate_verifier(std::sync::Arc::new(NoVerify))
                .with_no_client_auth(),
        )
    } else {
        crate::webhook::tls_config(b.ca.as_deref())?
    };
    let server_name = format!("{}.{}.svc", b.svc, b.ns);
    let sn = rustls::pki_types::ServerName::try_from(server_name.clone())
        .map_err(|_| format!("invalid server name {server_name}"))?;
    let url = format!("https://{server_name}:{}", b.port);
    let addr = (host.as_str(), b.port)
        .to_socket_addrs()
        .map_err(|e| format!("dial tcp: lookup {host}: {e}"))?
        .next()
        .ok_or_else(|| format!("dial tcp: lookup {host}: no such host"))?;
    let tcp = std::net::TcpStream::connect_timeout(&addr, timeout)
        .map_err(|e| format!("dial tcp {addr}: connect: {e}"))?;
    let _ = tcp.set_nodelay(true);
    tcp.set_read_timeout(Some(timeout)).ok();
    tcp.set_write_timeout(Some(timeout)).ok();
    let conn = rustls::ClientConnection::new(cfg, sn).map_err(|e| format!("tls: {e}"))?;
    let mut tls = rustls::StreamOwned::new(conn, tcp);
    // 先握手，证书不对时在这里报
    while tls.conn.is_handshaking() {
        tls.conn
            .complete_io(&mut tls.sock)
            .map_err(|e| format!("tls: {e}"))?;
    }
    Ok(Some((tls, url)))
}

fn head(
    req_line: &str,
    host: &str,
    user: &crate::auth::User,
    extra: &[(String, String)],
) -> String {
    let mut h = format!(
        "{req_line}\r\nHost: {host}\r\nConnection: close\r\nX-Remote-User: {}\r\n",
        user.name
    );
    for g in &user.groups {
        h.push_str(&format!("X-Remote-Group: {g}\r\n"));
    }
    for (k, v) in extra {
        h.push_str(&format!("{k}: {v}\r\n"));
    }
    h
}

// ------------------------------------------------------------------ 转发

/// 转发一个请求（`api.rs` 在认证和 RBAC 之后调），回答原样写回客户端。
pub fn proxy<S: Read + Write>(
    stream: &mut S,
    req: &Req,
    st: &Shared,
    b: &Backend,
) -> std::io::Result<()> {
    let err = |code: u16, reason: &str, msg: &str| crate::k8s_api::status_err(code, reason, msg);
    if !available(&st.lock().unwrap(), &b.name) {
        return crate::api::write_resp(
            stream,
            &err(503, "ServiceUnavailable", "service unavailable"),
        );
    }
    let user = req.user.clone().unwrap_or_else(crate::auth::User::admin);
    let mut extra: Vec<(String, String)> = Vec::new();
    if !req.accept.is_empty() {
        extra.push(("Accept".into(), req.accept.clone()));
    }
    if !req.ctype.is_empty() {
        extra.push(("Content-Type".into(), req.ctype.clone()));
    }
    for (k, v) in &req.headers {
        if k.starts_with("impersonate-") || k == "authorization" || k.starts_with("x-remote-") {
            continue;
        }
        if matches!(k.as_str(), "user-agent" | "accept-encoding" | "audit-id") {
            extra.push((k.clone(), v.clone()));
        }
    }
    extra.push(("Content-Length".into(), req.raw.len().to_string()));
    let target = if req.target.is_empty() {
        req.path.clone()
    } else {
        req.target.clone()
    };
    match connect(st, b, Duration::from_secs(10)) {
        Err(e) => crate::api::write_resp(
            stream,
            &err(
                503,
                "ServiceUnavailable",
                &format!("error trying to reach service: {e}"),
            ),
        ),
        Ok(None) => {
            // 后端是 Pod：经节点链路一问一答
            let r = crate::k8s_api::call_service(
                st,
                &b.ns,
                &b.svc,
                Some(b.port),
                &req.method,
                &target,
                &String::from_utf8_lossy(&req.raw),
                "kube-aggregator",
            );
            crate::api::write_resp(stream, &r)
        }
        Ok(Some((mut tls, _url))) => {
            let host = format!("{}.{}.svc:{}", b.svc, b.ns, b.port);
            let h = head(
                &format!("{} {target} HTTP/1.1", req.method),
                &host,
                &user,
                &extra,
            );
            tls.write_all(h.as_bytes())?;
            tls.write_all(b"\r\n")?;
            tls.write_all(&req.raw)?;
            tls.flush()?;
            // watch 可以一直开着：去掉读超时
            tls.sock.set_read_timeout(None).ok();
            let mut buf = [0u8; 16 * 1024];
            // 回答的头部后面加上 akd 自己的请求头（API Priority and Fairness 的 X-Kubernetes-PF-*）
            let mut extra_hdrs: String = crate::apf::take_headers()
                .into_iter()
                .map(|(k, v)| format!("{k}: {v}\r\n"))
                .collect();
            let mut pending: Vec<u8> = Vec::new();
            loop {
                match tls.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) if !extra_hdrs.is_empty() => {
                        pending.extend_from_slice(&buf[..n]);
                        if let Some(i) = pending.windows(2).position(|w| w == b"\r\n") {
                            // 状态行之后插进去
                            stream.write_all(&pending[..i + 2])?;
                            stream.write_all(extra_hdrs.as_bytes())?;
                            stream.write_all(&pending[i + 2..])?;
                            stream.flush()?;
                            extra_hdrs.clear();
                            pending.clear();
                        }
                    }
                    Ok(n) => {
                        stream.write_all(&buf[..n])?;
                        stream.flush()?;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
                    Err(e) => return Err(e),
                }
            }
            if !pending.is_empty() {
                stream.write_all(&pending)?;
            }
            Ok(())
        }
    }
}

// ------------------------------------------------------------------ 可用性和发现文档

/// APIService 名 → 扩展服务器回的 APIResourceList（可用的才有）
static DISCOVERY: Mutex<Option<HashMap<String, String>>> = Mutex::new(None);

/// APIService 名 → 扩展服务器的 OpenAPI v3 文档（`/openapi/v3/apis/<group>/<version>`，有的才有）
static OPENAPI: Mutex<Option<HashMap<String, String>>> = Mutex::new(None);

/// 扩展服务器的 OpenAPI v3 文档（`crd::openapi` 合进索引，kubectl 的客户端校验和 explain 用）
pub fn openapi(gv: &str) -> Option<String> {
    let (g, v) = gv.split_once('/')?;
    OPENAPI
        .lock()
        .unwrap()
        .as_ref()?
        .get(&format!("{v}.{g}"))
        .cloned()
}

/// 发现文档：扩展服务器的组版本（`crd::groups` 调）
pub fn groups() -> Vec<(String, String)> {
    let d = DISCOVERY.lock().unwrap();
    let mut out: Vec<(String, String)> = d
        .as_ref()
        .map(|m| {
            m.keys()
                .filter_map(|n| {
                    n.split_once('.')
                        .map(|(v, g)| (g.to_string(), v.to_string()))
                })
                .collect()
        })
        .unwrap_or_default();
    out.sort();
    out
}

/// 扩展服务器的 APIResourceList（`crd::resource_list` 调）
pub fn resource_list(gv: &str) -> Option<String> {
    let (g, v) = gv.split_once('/')?;
    DISCOVERY
        .lock()
        .unwrap()
        .as_ref()?
        .get(&format!("{v}.{g}"))
        .cloned()
}

/// 一次 GET（可用性检查用），返回 (状态码, 正文)
fn get(st: &Shared, b: &Backend, path: &str) -> Result<(u16, String), String> {
    let timeout = Duration::from_secs(5);
    match connect(st, b, timeout)? {
        None => {
            let r = crate::k8s_api::call_service(
                st,
                &b.ns,
                &b.svc,
                Some(b.port),
                "GET",
                path,
                "",
                "kube-aggregator",
            );
            Ok((r.code, r.body))
        }
        Some((mut tls, _)) => {
            let host = format!("{}.{}.svc:{}", b.svc, b.ns, b.port);
            let user = crate::auth::User {
                name: "system:kube-aggregator".into(),
                groups: vec!["system:authenticated".into()],
            };
            let h = head(
                &format!("GET {path} HTTP/1.1"),
                &host,
                &user,
                &[("Accept".into(), "application/json".into())],
            );
            tls.write_all(h.as_bytes()).map_err(|e| e.to_string())?;
            tls.write_all(b"\r\n").map_err(|e| e.to_string())?;
            tls.flush().map_err(|e| e.to_string())?;
            let deadline = Instant::now() + timeout;
            let mut resp = Vec::new();
            let mut buf = [0u8; 16384];
            loop {
                if Instant::now() > deadline {
                    return Err("context deadline exceeded".into());
                }
                match tls.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        resp.extend_from_slice(&buf[..n]);
                        if resp.len() > 4 << 20 {
                            return Err("response is too large".into());
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
                    Err(e) => return Err(e.to_string()),
                }
            }
            let split = resp
                .windows(4)
                .position(|w| w == b"\r\n\r\n")
                .ok_or("malformed HTTP response")?;
            let head = String::from_utf8_lossy(&resp[..split]).to_string();
            let code: u16 = head
                .split_whitespace()
                .nth(1)
                .and_then(|c| c.parse().ok())
                .ok_or("malformed HTTP response")?;
            let mut body = resp[split + 4..].to_vec();
            if head
                .to_ascii_lowercase()
                .contains("transfer-encoding: chunked")
            {
                body = crate::webhook::dechunk(&body);
            }
            Ok((code, String::from_utf8_lossy(&body).to_string()))
        }
    }
}

/// 检查一个 APIService，返回 (是否可用, reason, message, APIResourceList)
fn probe(st: &Shared, b: &Backend) -> (bool, &'static str, String, Option<String>) {
    let path = format!("/apis/{}/{}", b.group, b.version);
    let url = format!("https://{}.{}.svc:{}{path}", b.svc, b.ns, b.port);
    match get(st, b, &path) {
        Err(e) if e.contains("is not present") => (false, "ServiceNotFound", e, None),
        Err(e) => (
            false,
            "FailedDiscoveryCheck",
            format!("failing or missing response from {url}: {e}"),
            None,
        ),
        Ok((code, body)) if (200..300).contains(&code) => {
            let ok = Json::parse(&body)
                .ok()
                .filter(|j| j.get("kind").and_then(Json::str) == Some("APIResourceList"));
            match ok {
                Some(_) => (true, "Passed", "all checks passed".into(), Some(body)),
                None => (
                    false,
                    "FailedDiscoveryCheck",
                    format!("failing or missing response from {url}: not an APIResourceList"),
                    None,
                ),
            }
        }
        Ok((503, _)) => (
            false,
            "MissingEndpoints",
            format!(
                "endpoints for service/{} in {:?} have no addresses",
                b.svc, b.ns
            ),
            None,
        ),
        Ok((code, _)) => (
            false,
            "FailedDiscoveryCheck",
            format!("failing or missing response from {url}, bad status from {url}: {code}"),
            None,
        ),
    }
}

fn set_condition(s: &mut State, name: &str, ok: bool, reason: &str, msg: &str) {
    let Some(o) = s
        .custom
        .get(CRD)
        .and_then(|m| m.get(&(String::new(), name.to_string())))
    else {
        return;
    };
    let status = if ok { "True" } else { "False" };
    let cur = o
        .obj
        .at(&["status", "conditions"])
        .and_then(Json::arr)
        .and_then(|a| {
            a.iter()
                .find(|x| x.get("type").and_then(Json::str) == Some("Available"))
                .cloned()
        });
    let same =
        |k: &str, v: &str| cur.as_ref().and_then(|c| c.get(k)).and_then(Json::str) == Some(v);
    if same("status", status) && same("reason", reason) && same("message", msg) {
        return;
    }
    let ts = if same("status", status) {
        cur.as_ref()
            .and_then(|c| c.get("lastTransitionTime"))
            .and_then(Json::str)
            .unwrap_or("")
            .to_string()
    } else {
        crate::k8s::rfc3339(crate::state::unix_now())
    };
    let c = Obj::new()
        .s("type", "Available")
        .s("status", status)
        .s("lastTransitionTime", &ts)
        .s("reason", reason)
        .s("message", msg)
        .finish();
    if let Some(o) = s
        .custom
        .get_mut(CRD)
        .and_then(|m| m.get_mut(&(String::new(), name.to_string())))
    {
        let mut stj = o.obj.get("status").cloned().unwrap_or(Json::Obj(vec![]));
        stj.set(
            "conditions",
            Json::parse(&format!("[{c}]")).unwrap_or(Json::Null),
        );
        o.obj.set("status", stj);
    }
}

/// 检查一遍所有 APIService
pub fn step(st: &Shared) {
    let (backs, local): (Vec<Backend>, Vec<String>) = {
        let s = st.lock().unwrap();
        let local = s
            .custom
            .get(CRD)
            .map(|m| {
                m.iter()
                    .filter(|(_, o)| backend_of("", &o.obj).is_none())
                    .map(|((_, n), _)| n.clone())
                    .collect()
            })
            .unwrap_or_default();
        (backends(&s), local)
    };
    let mut found = HashMap::new();
    let mut docs = HashMap::new();
    let mut results = Vec::new();
    for b in &backs {
        let (ok, reason, msg, list) = probe(st, b);
        if let Some(l) = list {
            found.insert(b.name.clone(), l);
            // OpenAPI v3 文档：没有也不影响可用性
            let p = format!("/openapi/v3/apis/{}/{}", b.group, b.version);
            if let Ok((200, d)) = get(st, b, &p) {
                if Json::parse(&d).is_ok_and(|j| j.get("openapi").is_some()) {
                    docs.insert(b.name.clone(), d);
                }
            }
        }
        results.push((b.name.clone(), ok, reason, msg));
    }
    *DISCOVERY.lock().unwrap() = Some(found);
    *OPENAPI.lock().unwrap() = Some(docs);
    let mut s = st.lock().unwrap();
    for (n, ok, reason, msg) in results {
        set_condition(&mut s, &n, ok, reason, &msg);
    }
    for n in local {
        set_condition(
            &mut s,
            &n,
            true,
            "Local",
            "Local APIServices are always available",
        );
    }
}

/// 后台：主副本上每 5 秒检查一次，APIService 变了时马上检查
pub fn run(st: Shared) {
    let mut last = Instant::now() - Duration::from_secs(60);
    let mut seen = String::new();
    loop {
        let (leader, sig) = {
            let s = st.lock().unwrap();
            let sig = s
                .custom
                .get(CRD)
                .map(|m| {
                    m.iter()
                        .map(|((_, n), o)| {
                            format!(
                                "{n}={}",
                                o.obj.get("spec").map(Json::to_string).unwrap_or_default()
                            )
                        })
                        .collect::<Vec<_>>()
                        .join(";")
                })
                .unwrap_or_default();
            (s.is_leader(), sig)
        };
        if leader && (sig != seen || last.elapsed() >= Duration::from_secs(5)) {
            seen = sig;
            last = Instant::now();
            step(&st);
            crate::k8s_api::observe_watched(&st.lock().unwrap());
        }
        std::thread::sleep(Duration::from_millis(300));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apiservice_checks() {
        let p = |s: &str| check(&mut Json::parse(s).unwrap());
        assert!(p(r#"{"metadata":{"name":"v1alpha1.wardle.example.com"},"spec":{"group":"wardle.example.com","version":"v1alpha1","groupPriorityMinimum":1000,"versionPriority":15,"service":{"namespace":"w","name":"api"}}}"#).is_ok());
        let e = p(r#"{"metadata":{"name":"v1.wrong"},"spec":{"group":"wardle.example.com","version":"v1alpha1","service":{"namespace":"w"}}}"#).unwrap_err();
        assert!(
            e.iter().any(|x| x.contains("metadata.name: Invalid value")),
            "{e:?}"
        );
        assert!(
            e.iter()
                .any(|x| x.contains("spec.service.name: Required value")),
            "{e:?}"
        );
        assert!(
            e.iter().any(|x| x.contains("spec.groupPriorityMinimum")),
            "{e:?}"
        );
        let e = p(r#"{"metadata":{"name":"v1.apps"},"spec":{"group":"apps","version":"v1","groupPriorityMinimum":1,"versionPriority":1,"service":{"namespace":"w","name":"x"}}}"#).unwrap_err();
        assert!(
            e.iter().any(|x| x.contains("served by this server")),
            "{e:?}"
        );
        // 没有 service：Local
        assert!(p(r#"{"metadata":{"name":"v1.local.example.com"},"spec":{"group":"local.example.com","version":"v1"}}"#).is_ok());
    }
}
