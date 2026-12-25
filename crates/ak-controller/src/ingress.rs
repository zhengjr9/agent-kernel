//! Ingress（networking.k8s.io/v1）和 akd 自带的 Ingress 控制器。
//!
//! akd 用 `--ingress ADDR` 开一个明文 HTTP 入口，用 `--ingress-https ADDR` 开 HTTPS 入口。
//! 请求按 `Host` 头和路径匹配 Ingress 规则（`ingressClassName` 不写或写 `akd` 的 Ingress），
//! 再像 `services/{name}/proxy` 一样转给后端 Service：后端有服务型 Pod 时经它所在节点的链路转过去，
//! 没有时用后端 Deployment 的模板起一个一次性 Pod 处理请求。NetworkPolicy 把这类请求当成集群外的来源。
//!
//! 匹配规则和 k8s 一样：
//! - `host` 精确匹配，或者 `*.example.com` 匹配恰好多一级的名字；规则不写 host 就匹配所有；
//! - `pathType: Exact` 整个路径相等；`Prefix` 按 `/` 分段做前缀匹配（`/foo` 匹配 `/foo`、`/foo/bar`，
//!   不匹配 `/foobar`）；`ImplementationSpecific` 当 `Prefix`；
//! - 最长的路径优先，长度一样时 `Exact` 优先；都不匹配时用 `spec.defaultBackend`。
//!
//! HTTPS 入口按 SNI 选证书：`spec.tls[].hosts` 里有这个名字的 Ingress，用它的 `secretName` 指向的
//! Secret（`tls.crt` / `tls.key`，同一命名空间）。没有匹配的就用第一个能用的证书。
use crate::api::{read_req, write_resp, Resp};
use crate::json::{Json, Obj};
use crate::state::Meta;
use crate::state::State;
use crate::Shared;
use std::collections::HashMap;
use std::io::Write;
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

/// IngressClass 的名字（内置，`ingressclass.kubernetes.io/is-default-class: "true"`）。
pub const CLASS: &str = "akd";

/// Ingress 入口的地址（写进 Ingress 的 `status.loadBalancer`）。
pub static ADDRESS: Mutex<Option<String>> = Mutex::new(None);

#[derive(Debug, Clone, PartialEq)]
pub enum PortRef {
    Number(u16),
    Name(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Backend {
    pub service: String,
    pub port: PortRef,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PathType {
    Exact,
    Prefix,
}

#[derive(Debug, Clone)]
pub struct PathRule {
    pub path: String,
    pub kind: PathType,
    pub backend: Backend,
}

#[derive(Debug, Clone)]
pub struct Rule {
    pub host: Option<String>,
    pub paths: Vec<PathRule>,
}

#[derive(Debug, Clone)]
pub struct Tls {
    pub hosts: Vec<String>,
    pub secret: String,
}

#[derive(Debug, Clone)]
pub struct Ingress {
    pub meta: Meta,
    pub created: u64,
    pub class: Option<String>,
    pub default_backend: Option<Backend>,
    pub rules: Vec<Rule>,
    pub tls: Vec<Tls>,
    /// 原样保存的 spec（输出和持久化用）
    pub spec: String,
}

fn backend(j: &Json, what: &str) -> Result<Backend, String> {
    if j.get("resource").is_some() {
        return Err(format!(
            "{what}: resource backends are not supported (use service)"
        ));
    }
    let svc = j
        .get("service")
        .ok_or(format!("{what}.service is required"))?;
    let service = svc
        .get("name")
        .and_then(Json::str)
        .ok_or(format!("{what}.service.name is required"))?
        .to_string();
    let p = svc
        .get("port")
        .ok_or(format!("{what}.service.port is required"))?;
    // protobuf 里没写的 number 是 0（端口按名字时）
    let number = p.get("number").and_then(Json::u64).filter(|n| *n != 0);
    let port = if let Some(n) = number {
        if n > 65535 {
            return Err(format!("{what}.service.port.number {n} is out of range"));
        }
        PortRef::Number(n as u16)
    } else if let Some(n) = p.get("name").and_then(Json::str) {
        PortRef::Name(n.into())
    } else {
        return Err(format!("{what}.service.port needs number or name"));
    };
    Ok(Backend { service, port })
}

fn valid_host(h: &str) -> bool {
    let h = h.strip_prefix("*.").unwrap_or(h);
    !h.is_empty()
        && !h.contains('*')
        && h.split('.').all(|l| {
            !l.is_empty()
                && l.len() <= 63
                && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        })
}

/// protobuf 请求里按名字的端口带着 `number: 0`，去掉免得 `kubectl get -o yaml` 里出现。
fn drop_zero_ports(j: &mut Json) {
    match j {
        Json::Obj(m) => {
            for (k, v) in m.iter_mut() {
                if k == "port" {
                    if let Json::Obj(p) = v {
                        if p.iter().any(|(k, _)| k == "name") {
                            p.retain(|(k, v)| !(k == "number" && v.u64() == Some(0)));
                        }
                    }
                }
                drop_zero_ports(v);
            }
        }
        Json::Arr(a) => a.iter_mut().for_each(drop_zero_ports),
        _ => {}
    }
}

impl Ingress {
    pub fn parse(meta: Meta, j: &Json, now: u64) -> Result<Ingress, String> {
        let mut spec = j.get("spec").ok_or("spec is required")?.clone();
        drop_zero_ports(&mut spec);
        let spec = &spec;
        let class = spec
            .get("ingressClassName")
            .and_then(Json::str)
            .map(String::from);
        let default_backend = match spec.get("defaultBackend") {
            Some(b) if *b != Json::Null => Some(backend(b, "spec.defaultBackend")?),
            _ => None,
        };
        let mut rules = Vec::new();
        for (i, r) in spec
            .get("rules")
            .and_then(Json::arr)
            .unwrap_or_default()
            .iter()
            .enumerate()
        {
            let host = r
                .get("host")
                .and_then(Json::str)
                .map(|h| h.to_ascii_lowercase());
            if let Some(h) = &host {
                if !valid_host(h) {
                    return Err(format!(
                        "spec.rules[{i}].host {h:?} is not a valid host name"
                    ));
                }
            }
            let mut paths = Vec::new();
            for (k, p) in r
                .at(&["http", "paths"])
                .and_then(Json::arr)
                .unwrap_or_default()
                .iter()
                .enumerate()
            {
                let what = format!("spec.rules[{i}].http.paths[{k}]");
                let path = p.get("path").and_then(Json::str).unwrap_or("/").to_string();
                if !path.starts_with('/') {
                    return Err(format!("{what}.path must start with /"));
                }
                let kind = match p.get("pathType").and_then(Json::str) {
                    Some("Exact") => PathType::Exact,
                    Some("Prefix") | Some("ImplementationSpecific") => PathType::Prefix,
                    Some(o) => return Err(format!("{what}.pathType {o:?} is not supported")),
                    None => return Err(format!("{what}.pathType is required")),
                };
                let b = backend(
                    p.get("backend")
                        .ok_or(format!("{what}.backend is required"))?,
                    &format!("{what}.backend"),
                )?;
                paths.push(PathRule {
                    path,
                    kind,
                    backend: b,
                });
            }
            rules.push(Rule { host, paths });
        }
        if default_backend.is_none() && rules.iter().all(|r| r.paths.is_empty()) {
            return Err("spec needs defaultBackend or at least one rule with paths".into());
        }
        let mut tls = Vec::new();
        for t in spec.get("tls").and_then(Json::arr).unwrap_or_default() {
            tls.push(Tls {
                hosts: t
                    .get("hosts")
                    .and_then(Json::arr)
                    .unwrap_or_default()
                    .iter()
                    .filter_map(|h| h.str().map(str::to_ascii_lowercase))
                    .collect(),
                secret: t
                    .get("secretName")
                    .and_then(Json::str)
                    .unwrap_or("")
                    .to_string(),
            });
        }
        Ok(Ingress {
            meta,
            created: now,
            class,
            default_backend,
            rules,
            tls,
            spec: spec.to_string(),
        })
    }

    /// 这个 Ingress 归 akd 管（不写 class，或者写的是 akd）。
    pub fn ours(&self) -> bool {
        self.class.as_deref().is_none_or(|c| c == CLASS)
    }

    pub fn to_json(&self) -> String {
        let lb = match (self.ours(), ADDRESS.lock().unwrap().clone()) {
            (true, Some(addr)) => {
                let (host, port) = addr.rsplit_once(':').unwrap_or((&addr, ""));
                let host = if host == "0.0.0.0" || host == "[::]" {
                    "127.0.0.1"
                } else {
                    host
                };
                let ip_or_host = if host.parse::<std::net::IpAddr>().is_ok() {
                    "ip"
                } else {
                    "hostname"
                };
                let ports = port
                    .parse::<u16>()
                    .map(|p| format!(r#","ports":[{{"port":{p},"protocol":"TCP"}}]"#))
                    .unwrap_or_default();
                format!(r#"{{"ingress":[{{"{ip_or_host}":"{host}"{ports}}}]}}"#)
            }
            _ => "{}".into(),
        };
        Obj::new()
            .s("apiVersion", "networking.k8s.io/v1")
            .s("kind", "Ingress")
            .raw(
                "metadata",
                &crate::k8s::meta_json(
                    &self.meta,
                    &format!("ing-{}-{}", self.meta.namespace, self.meta.name),
                    self.created,
                ),
            )
            .raw("spec", &self.spec)
            .raw("status", &format!(r#"{{"loadBalancer":{lb}}}"#))
            .finish()
    }

    /// `kubectl get ingress` 的 HOSTS 列。
    pub fn hosts(&self) -> String {
        let h: Vec<&str> = self
            .rules
            .iter()
            .map(|r| r.host.as_deref().unwrap_or("*"))
            .collect();
        if h.is_empty() {
            "*".into()
        } else {
            h.join(",")
        }
    }
}

/// 内置的 IngressClass。
pub fn class_json() -> String {
    Obj::new()
        .s("apiVersion", "networking.k8s.io/v1")
        .s("kind", "IngressClass")
        .raw(
            "metadata",
            &format!(
                r#"{{"name":"{CLASS}","uid":"ingressclass-{CLASS}","resourceVersion":"1","creationTimestamp":"1970-01-01T00:00:00Z","annotations":{{"ingressclass.kubernetes.io/is-default-class":"true"}}}}"#
            ),
        )
        .raw("spec", r#"{"controller":"ak.agent/akd"}"#)
        .finish()
}

fn host_matches(rule: &str, host: &str) -> bool {
    match rule.strip_prefix("*.") {
        // 通配符只匹配一级：*.foo.com 匹配 a.foo.com，不匹配 foo.com 和 a.b.foo.com
        Some(base) => host
            .strip_suffix(base)
            .and_then(|l| l.strip_suffix('.'))
            .is_some_and(|l| !l.is_empty() && !l.contains('.')),
        None => rule == host,
    }
}

fn path_matches(p: &PathRule, path: &str) -> bool {
    match p.kind {
        PathType::Exact => p.path == path,
        PathType::Prefix => {
            let want = p.path.trim_end_matches('/');
            if want.is_empty() {
                return true;
            }
            path == want || path.strip_prefix(want).is_some_and(|r| r.starts_with('/'))
        }
    }
}

/// 一个请求该去哪：(命名空间, Service, 端口)。
pub fn route(s: &State, host: &str, path: &str) -> Option<(String, Backend)> {
    let host = host
        .rsplit_once(':')
        .filter(|(_, p)| p.chars().all(|c| c.is_ascii_digit()))
        .map_or(host, |(h, _)| h)
        .to_ascii_lowercase();
    let mut ings: Vec<&Ingress> = s.ingresses.values().filter(|i| i.ours()).collect();
    // 多个 Ingress 冲突时老的优先（和 ingress-nginx 一样）
    ings.sort_by_key(|i| (i.created, i.meta.namespace.clone(), i.meta.name.clone()));
    // 精确的 host 优先于通配符，通配符优先于不写 host 的规则
    for tier in 0..3 {
        let mut best: Option<(&Ingress, &PathRule)> = None;
        for i in &ings {
            for r in &i.rules {
                let hit = match (&r.host, tier) {
                    (Some(h), 0) => !h.starts_with("*.") && *h == host,
                    (Some(h), 1) => h.starts_with("*.") && host_matches(h, &host),
                    (None, 2) => true,
                    _ => false,
                };
                if !hit {
                    continue;
                }
                for p in r.paths.iter().filter(|p| path_matches(p, path)) {
                    let better = best.is_none_or(|(_, b)| {
                        let (bl, pl) = (
                            b.path.trim_end_matches('/').len(),
                            p.path.trim_end_matches('/').len(),
                        );
                        pl > bl
                            || (pl == bl && p.kind == PathType::Exact && b.kind != PathType::Exact)
                    });
                    if better {
                        best = Some((i, p));
                    }
                }
            }
        }
        if let Some((i, p)) = best {
            return Some((i.meta.namespace.clone(), p.backend.clone()));
        }
    }
    ings.iter()
        .find_map(|i| Some((i.meta.namespace.clone(), i.default_backend.clone()?)))
}

/// Service 的端口：数字直接用，名字按 Service 的 `spec.ports[].name` 换成端口号。
pub fn service_port(s: &State, ns: &str, b: &Backend) -> Result<u16, String> {
    let svc = s
        .services
        .get(&(ns.to_string(), b.service.clone()))
        .ok_or(format!("service {ns}/{} not found", b.service))?;
    match &b.port {
        PortRef::Number(n) => {
            if svc.ports.is_empty() || svc.ports.iter().any(|p| p.port == u64::from(*n)) {
                Ok(*n)
            } else {
                Err(format!("service {ns}/{} has no port {n}", b.service))
            }
        }
        PortRef::Name(name) => svc
            .ports
            .iter()
            .find(|p| p.name == *name)
            .map(|p| p.port as u16)
            .ok_or(format!(
                "service {ns}/{} has no port named {name}",
                b.service
            )),
    }
}

/// SNI → (证书链 PEM, 私钥 PEM)。
pub fn cert_for(s: &State, sni: Option<&str>) -> Option<(String, String)> {
    let sni = sni.map(str::to_ascii_lowercase);
    let mut ings: Vec<&Ingress> = s.ingresses.values().filter(|i| i.ours()).collect();
    ings.sort_by_key(|i| i.created);
    let pem = |ns: &str, secret: &str| {
        let sec = s.secrets.get(&(ns.to_string(), secret.to_string()))?;
        let get = |k: &str| {
            sec.data
                .iter()
                .find(|(n, _)| n == k)
                .map(|(_, v)| v.clone())
        };
        Some((get("tls.crt")?, get("tls.key")?))
    };
    if let Some(h) = &sni {
        for i in &ings {
            for t in &i.tls {
                if t.hosts.iter().any(|th| th == h || host_matches(th, h)) {
                    if let Some(p) = pem(&i.meta.namespace, &t.secret) {
                        return Some(p);
                    }
                }
            }
        }
    }
    ings.iter()
        .flat_map(|i| i.tls.iter().map(move |t| (i, t)))
        .find_map(|(i, t)| pem(&i.meta.namespace, &t.secret))
}

// ------------------------------------------------------------------ 入口

/// 处理一个 Ingress 请求：按 Host 和路径找后端 Service，转过去。
fn handle<S: std::io::Read + Write>(stream: &mut S, st: &Shared) -> std::io::Result<()> {
    let Some(req) = read_req(stream)? else {
        return Ok(());
    };
    let resp = answer(st, &req);
    write_resp(stream, &resp)
}

pub fn answer(st: &Shared, req: &crate::api::Req) -> Resp {
    let text = |code: u16, body: &str| Resp {
        code,
        ctype: "text/plain; charset=utf-8",
        body: body.to_string(),
    };
    if req.method == "TOOBIG" {
        return text(413, "request body too large\n");
    }
    let host = req.header("host").unwrap_or("").to_string();
    let routed = {
        let s = st.lock().unwrap();
        if !s.is_leader() {
            // 节点只连主副本，跟随者转不了请求
            return text(
                503,
                "this replica is not the leader; send ingress traffic to the leader\n",
            );
        }
        route(&s, &host, &req.path).map(|(ns, b)| {
            let port = service_port(&s, &ns, &b);
            (ns, b, port)
        })
    };
    let Some((ns, b, port)) = routed else {
        // 和 ingress-nginx 的默认后端一样
        return text(404, "default backend - 404\n");
    };
    let port = match port {
        Ok(p) => p,
        Err(e) => return text(503, &format!("{e}\n")),
    };
    crate::k8s_api::call_service(
        st,
        &ns,
        &b.service,
        Some(port),
        &req.method,
        &req.target,
        &req.body,
        &format!("ingress:{host}"),
    )
}

/// 明文 HTTP 入口（`--ingress`）。
pub fn serve(listener: TcpListener, st: Shared) {
    for conn in listener.incoming() {
        let Ok(mut s) = conn else { continue };
        let st = st.clone();
        thread::spawn(move || {
            let _ = s.set_read_timeout(Some(Duration::from_secs(30)));
            let _ = handle(&mut s, &st);
        });
    }
}

/// 按 SNI 从 Ingress 的 tls 段找证书（Secret 换了内容就重新加载）。
struct SniCerts {
    st: Shared,
    cache: Mutex<HashMap<u64, Arc<rustls::sign::CertifiedKey>>>,
}

impl std::fmt::Debug for SniCerts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SniCerts")
    }
}

impl rustls::server::ResolvesServerCert for SniCerts {
    fn resolve(
        &self,
        hello: rustls::server::ClientHello<'_>,
    ) -> Option<Arc<rustls::sign::CertifiedKey>> {
        use rustls::pki_types::pem::PemObject;
        use rustls::pki_types::{CertificateDer, PrivateKeyDer};
        let (crt, key) = cert_for(&self.st.lock().unwrap(), hello.server_name())?;
        let id = crate::json::fnv(&format!("{crt}\n{key}"));
        if let Some(c) = self.cache.lock().unwrap().get(&id) {
            return Some(c.clone());
        }
        let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(crt.as_bytes())
            .collect::<Result<_, _>>()
            .ok()?;
        let key = PrivateKeyDer::from_pem_slice(key.as_bytes()).ok()?;
        let signer = rustls::crypto::ring::sign::any_supported_type(&key).ok()?;
        let ck = Arc::new(rustls::sign::CertifiedKey::new(certs, signer));
        let mut cache = self.cache.lock().unwrap();
        if cache.len() > 64 {
            cache.clear();
        }
        cache.insert(id, ck.clone());
        Some(ck)
    }
}

/// HTTPS 入口（`--ingress-https`）：证书来自 Ingress 的 `spec.tls`。
pub fn serve_tls(listener: TcpListener, st: Shared) -> Result<(), String> {
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let cfg = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(SniCerts {
            st: st.clone(),
            cache: Mutex::new(HashMap::new()),
        }));
    let cfg = Arc::new(cfg);
    thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(tcp) = conn else { continue };
            let st = st.clone();
            let cfg = cfg.clone();
            thread::spawn(move || {
                let _ = tcp.set_read_timeout(Some(Duration::from_secs(30)));
                let Ok(conn) = rustls::ServerConnection::new(cfg) else {
                    return;
                };
                let mut tls = rustls::StreamOwned::new(conn, tcp);
                let _ = handle(&mut tls, &st);
                tls.conn.send_close_notify();
                let _ = tls.flush();
            });
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ing(name: &str, created: u64, spec: &str) -> Ingress {
        let meta = Meta {
            name: name.into(),
            namespace: "default".into(),
            labels: vec![],
            owner: None,
        };
        Ingress::parse(
            meta,
            &Json::parse(&format!(r#"{{"spec":{spec}}}"#)).unwrap(),
            created,
        )
        .unwrap()
    }

    #[test]
    fn routes_by_host_and_path() {
        let mut s = State::default();
        let be = |svc: &str| format!(r#"{{"service":{{"name":"{svc}","port":{{"number":80}}}}}}"#);
        let a = ing(
            "a",
            1,
            &format!(
                r#"{{"defaultBackend":{},"rules":[{{"host":"shop.example.com","http":{{"paths":[{{"path":"/","pathType":"Prefix","backend":{}}},{{"path":"/api","pathType":"Prefix","backend":{}}},{{"path":"/api/v1","pathType":"Exact","backend":{}}}]}}}},{{"host":"*.example.com","http":{{"paths":[{{"path":"/","pathType":"Prefix","backend":{}}}]}}}}]}}"#,
                be("fallback"),
                be("web"),
                be("api"),
                be("v1"),
                be("wild")
            ),
        );
        s.ingresses.insert(("default".into(), "a".into()), a);
        let r = |h: &str, p: &str| route(&s, h, p).map(|(_, b)| b.service);
        assert_eq!(r("shop.example.com", "/").as_deref(), Some("web"));
        assert_eq!(r("SHOP.example.com:8080", "/api/x").as_deref(), Some("api"));
        assert_eq!(r("shop.example.com", "/apix").as_deref(), Some("web"));
        assert_eq!(r("shop.example.com", "/api/v1").as_deref(), Some("v1"));
        assert_eq!(r("shop.example.com", "/api/v1/x").as_deref(), Some("api"));
        assert_eq!(r("blog.example.com", "/x").as_deref(), Some("wild"));
        assert_eq!(r("a.b.example.com", "/x").as_deref(), Some("fallback"));
        assert_eq!(r("other.org", "/").as_deref(), Some("fallback"));
        // 别的 IngressClass 的 Ingress 不归 akd 管
        let mut b = ing(
            "b",
            0,
            &format!(
                r#"{{"ingressClassName":"nginx","defaultBackend":{}}}"#,
                be("x")
            ),
        );
        b.created = 0;
        s.ingresses.insert(("default".into(), "b".into()), b);
        assert_eq!(
            route(&s, "other.org", "/")
                .map(|(_, b)| b.service)
                .as_deref(),
            Some("fallback")
        );
    }

    #[test]
    fn rejects_bad_specs() {
        let meta = Meta {
            name: "x".into(),
            namespace: "default".into(),
            labels: vec![],
            owner: None,
        };
        for spec in [
            r#"{}"#,
            r#"{"rules":[{"host":"bad host","http":{"paths":[{"path":"/","pathType":"Prefix","backend":{"service":{"name":"a","port":{"number":80}}}}]}}]}"#,
            r#"{"rules":[{"http":{"paths":[{"path":"/","backend":{"service":{"name":"a","port":{"number":80}}}}]}}]}"#,
            r#"{"defaultBackend":{"service":{"name":"a"}}}"#,
        ] {
            let j = Json::parse(&format!(r#"{{"spec":{spec}}}"#)).unwrap();
            assert!(Ingress::parse(meta.clone(), &j, 0).is_err(), "{spec}");
        }
    }
}
