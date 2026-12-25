//! 集群网络服务：集群 DNS、发往 ClusterIP 的 HTTP（相当于 kube-proxy）、HTTPS 出站。
//!
//! **集群 DNS**（`akd --dns 0.0.0.0:5353`，相当于 CoreDNS）：UDP，A 记录。
//! - `<svc>.<ns>.svc.cluster.local` → Service 的 ClusterIP；无头服务（`clusterIP: None`）→ 后端里
//!   正在运行的 Pod 的 IP；
//! - `<pod>.<svc>.<ns>.svc.cluster.local` → 那个 Pod 的 IP（StatefulSet 的固定名字）；
//! - `kubernetes.default.svc.cluster.local` → 10.96.0.1（API 服务器）；
//! - 其他名字转发给上游 DNS（`--dns-upstream`，默认取 `/etc/resolv.conf` 的第一个 nameserver）。
//!
//! 节点在 WELCOME 里拿到 DNS 端口（`dns=`），和控制面同一个地址。Agent 的 `http` 工具按 k8s 的 search
//! 规则补全短名（`web` → `web.<ns>.svc.cluster.local`）。
//!
//! **ClusterIP**：Agent 的 `http` 工具发往 Service 段（10.96.0.0/16）的请求经链路交给控制面（`HTTP mode=service`），
//! 控制面按 ClusterIP 和端口找到 Service，像 `call` 一样用后端 Deployment 的模板起一个一次性 Pod：
//! 请求体在 `REQUEST`，方法和路径在 `REQUEST_METHOD`、`REQUEST_PATH`，Pod 的输出就是响应体（200），
//! Pod 失败是 502。集群外的客户端用 `…/services/<名>/proxy/<路径>`（`kubectl get --raw`）走同一条路。
//!
//! **HTTPS 出站**（`HTTP mode=egress`）：节点内核里没有 TLS，`https://` 的请求由控制面代发：rustls 做 TLS，
//! 证书按 Mozilla 根证书（webpki-roots）校验，`--egress-ca` 可以再加信任的 CA。
use crate::state::State;
use crate::Shared;
use std::net::{SocketAddr, UdpSocket};
use std::sync::Arc;
use std::time::Duration;

/// API 服务器的 ClusterIP（`kubernetes.default`）。
pub const API_CLUSTER_IP: [u8; 4] = [10, 96, 0, 1];
const TTL: u32 = 5;
const MAX_BODY: usize = 96 * 1024;

/// 按集群状态解析名字。Some(Ok(地址)) / Some(Err(NXDOMAIN)) / None（不是集群域名）。
pub fn cluster_lookup(s: &State, name: &str) -> Option<Result<Vec<[u8; 4]>, ()>> {
    let n = name.trim_end_matches('.').to_ascii_lowercase();
    let rest = n.strip_suffix(".svc.cluster.local")?;
    let parts: Vec<&str> = rest.split('.').collect();
    let ip = |s: &str| ak_proto::dns::parse_ipv4(s);
    Some(match parts.as_slice() {
        ["kubernetes", "default"] => Ok(vec![API_CLUSTER_IP]),
        [svc, ns] => match s.services.get(&(ns.to_string(), svc.to_string())) {
            None => Err(()),
            Some(sv) => match &sv.cluster_ip {
                Some(c) => Ok(ip(c).into_iter().collect()),
                None => {
                    // 无头服务：后端 Deployment 正在运行的 Pod
                    let backends = crate::k8s::service_backends(s, sv);
                    let ips: Vec<[u8; 4]> =
                        s.tasks
                            .values()
                            .filter(|t| {
                                t.meta.namespace == *ns
                                    && t.phase == crate::state::Phase::Running
                                    && t.meta.owner.as_ref().is_some_and(|(k, o)| {
                                        k == "Deployment" && backends.contains(o)
                                    })
                            })
                            .filter_map(|t| t.host_ip.as_deref().and_then(ip))
                            .collect();
                    if ips.is_empty() {
                        Err(())
                    } else {
                        Ok(ips)
                    }
                }
            },
        },
        [pod, svc, ns] if s.services.contains_key(&(ns.to_string(), svc.to_string())) => s
            .find_pod(ns, pod)
            .and_then(|id| s.tasks.get(&id))
            .and_then(|t| t.host_ip.as_deref().and_then(ip))
            .map(|a| vec![a])
            .ok_or(()),
        _ => Err(()),
    })
}

fn upstream_from_resolv_conf() -> Option<SocketAddr> {
    let text = std::fs::read_to_string("/etc/resolv.conf").ok()?;
    text.lines()
        .filter_map(|l| l.trim().strip_prefix("nameserver"))
        .filter_map(|a| a.trim().parse::<std::net::IpAddr>().ok())
        .find(|a| a.is_ipv4())
        .map(|a| SocketAddr::new(a, 53))
}

/// 回答一个查询（集群名字自己答，其他转发上游）。
pub fn answer(st: &Shared, q: &[u8], upstream: Option<SocketAddr>) -> Option<Vec<u8>> {
    let (_, name, ty) = ak_proto::dns::parse_query(q)?;
    let local = {
        let s = st.lock().unwrap();
        cluster_lookup(&s, &name)
    };
    match local {
        Some(Ok(ips)) if ty == ak_proto::dns::TYPE_A => {
            ak_proto::dns::response(q, ak_proto::dns::NOERROR, &ips, TTL)
        }
        // 集群名字的其他记录类型：名字存在，但没有这种记录
        Some(Ok(_)) => ak_proto::dns::response(q, ak_proto::dns::NOERROR, &[], TTL),
        Some(Err(())) => ak_proto::dns::response(q, ak_proto::dns::NXDOMAIN, &[], TTL),
        None => {
            let Some(up) = upstream else {
                return ak_proto::dns::response(q, ak_proto::dns::SERVFAIL, &[], 0);
            };
            forward(q, up).or_else(|| ak_proto::dns::response(q, ak_proto::dns::SERVFAIL, &[], 0))
        }
    }
}

fn forward(q: &[u8], up: SocketAddr) -> Option<Vec<u8>> {
    let s = UdpSocket::bind("0.0.0.0:0").ok()?;
    s.set_read_timeout(Some(Duration::from_secs(2))).ok();
    s.send_to(q, up).ok()?;
    let mut buf = [0u8; 1500];
    let (n, _) = s.recv_from(&mut buf).ok()?;
    // id 对得上才转回去
    (buf.get(..2) == q.get(..2)).then(|| buf[..n].to_vec())
}

/// 集群 DNS 服务线程。
pub fn serve_dns(st: Shared, sock: UdpSocket, upstream: Option<SocketAddr>) {
    let upstream = upstream.or_else(upstream_from_resolv_conf);
    let sock = Arc::new(sock);
    loop {
        let mut buf = [0u8; 1500];
        let Ok((n, from)) = sock.recv_from(&mut buf) else {
            continue;
        };
        let q = buf[..n].to_vec();
        let (st, sock) = (st.clone(), sock.clone());
        // 转发上游可能要等，每个查询一个线程，别堵住集群名字的查询
        std::thread::spawn(move || {
            if let Some(r) = answer(&st, &q, upstream) {
                let _ = sock.send_to(&r, from);
            }
        });
    }
}

// ------------------------------------------------------------------ ClusterIP → Service

pub struct HttpReq {
    pub method: String,
    pub url: String,
    pub body: String,
}

pub fn port_of(url: &str) -> u16 {
    port_and_path(url).0
}

fn port_and_path(url: &str) -> (u16, String) {
    let rest = url.split_once("://").map(|x| x.1).unwrap_or(url);
    let (hostport, path) = match rest.find('/') {
        Some(i) => (&rest[..i], rest[i..].to_string()),
        None => (rest, "/".to_string()),
    };
    let port = hostport
        .rsplit_once(':')
        .and_then(|(_, p)| p.parse().ok())
        .unwrap_or(80);
    (port, path)
}

/// 找 ClusterIP 对应的 Service：(命名空间, 名字)。
pub fn service_by_ip(s: &State, ip: &str, port: u16) -> Result<(String, String), String> {
    let sv = s
        .services
        .values()
        .find(|v| v.cluster_ip.as_deref() == Some(ip))
        .ok_or_else(|| format!("no service has cluster IP {ip} (connection refused)"))?;
    if !sv.ports.is_empty() && !sv.ports.iter().any(|p| p.port == u64::from(port)) {
        return Err(format!(
            "service {}/{} does not listen on port {port} (connection refused)",
            sv.meta.namespace, sv.meta.name
        ));
    }
    Ok((sv.meta.namespace.clone(), sv.meta.name.clone()))
}

/// 给一次发往 Service 的 HTTP 请求起一个处理它的 Pod；返回那个 Pod 的任务 id。
pub fn start_service_http(
    s: &mut State,
    ns: &str,
    svc: &str,
    req: &HttpReq,
    caller_node: &str,
    caller_task: u64,
) -> Result<u64, String> {
    let (_, path) = port_and_path(&req.url);
    let extra = vec![
        ("REQUEST_METHOD".to_string(), req.method.clone()),
        ("REQUEST_PATH".to_string(), path),
        ("REQUEST_URL".to_string(), req.url.clone()),
    ];
    let id = crate::k8s::start_call_with(s, ns, svc, &req.body, caller_node, caller_task, &extra)?;
    s.calls.get_mut(&id).unwrap().http = true;
    Ok(id)
}

// ------------------------------------------------------------------ HTTPS 出站

static EGRESS_CA: std::sync::Mutex<Vec<rustls::pki_types::CertificateDer<'static>>> =
    std::sync::Mutex::new(Vec::new());

/// `--egress-ca`：再信任这些 CA（PEM）。
pub fn add_egress_ca(path: &std::path::Path) -> Result<usize, String> {
    use rustls::pki_types::pem::PemObject;
    let certs: Vec<_> = rustls::pki_types::CertificateDer::pem_file_iter(path)
        .map_err(|e| format!("read {}: {e}", path.display()))?
        .collect::<Result<_, _>>()
        .map_err(|e| format!("parse {}: {e}", path.display()))?;
    let n = certs.len();
    EGRESS_CA.lock().unwrap().extend(certs);
    Ok(n)
}

fn tls_config() -> Arc<rustls::ClientConfig> {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    for c in EGRESS_CA.lock().unwrap().iter() {
        let _ = roots.add(c.clone());
    }
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    Arc::new(
        rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("tls versions")
            .with_root_certificates(roots)
            .with_no_client_auth(),
    )
}

/// 代发一个 `https://` 请求，返回 (状态码, 响应体)。
pub fn https(method: &str, url: &str, body: &str) -> Result<(u16, String), String> {
    use std::io::{Read, Write};
    let rest = url
        .strip_prefix("https://")
        .ok_or("only https:// URLs go through the egress")?;
    let (hostport, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) => (
            h,
            p.parse::<u16>().map_err(|_| format!("bad port in {url}"))?,
        ),
        None => (hostport, 443),
    };
    let server = rustls::pki_types::ServerName::try_from(host.to_string())
        .map_err(|_| format!("invalid host name {host}"))?;
    let mut conn =
        rustls::ClientConnection::new(tls_config(), server).map_err(|e| format!("tls: {e}"))?;
    use std::net::ToSocketAddrs;
    // 名字可能同时有 IPv6 和 IPv4 地址（localhost → ::1、127.0.0.1）：依次试，哪个连得上用哪个
    let addrs: Vec<SocketAddr> = (host, port)
        .to_socket_addrs()
        .map_err(|e| format!("{host}: {e}"))?
        .collect();
    if addrs.is_empty() {
        return Err(format!("{host}: no such host"));
    }
    let mut last = String::new();
    let mut tcp = None;
    for a in &addrs {
        match std::net::TcpStream::connect_timeout(a, Duration::from_secs(5)) {
            Ok(t) => {
                tcp = Some(t);
                break;
            }
            Err(e) => last = format!("connection to {a} failed: {e}"),
        }
    }
    let mut tcp = tcp.ok_or(last)?;
    tcp.set_read_timeout(Some(Duration::from_secs(15))).ok();
    let mut tls = rustls::Stream::new(&mut conn, &mut tcp);
    let ctype = if body.is_empty() {
        ""
    } else {
        "Content-Type: application/json\r\n"
    };
    write!(
        tls,
        "{method} {path} HTTP/1.1\r\nHost: {hostport}\r\nUser-Agent: ak-egress\r\nConnection: close\r\nContent-Length: {}\r\n{ctype}\r\n{body}",
        body.len()
    )
    .map_err(|e| format!("tls: {e}"))?;
    let mut resp = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match tls.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                resp.extend_from_slice(&buf[..n]);
                if resp.len() > MAX_BODY + 8192 {
                    return Err(format!("response is larger than {MAX_BODY} bytes"));
                }
            }
            // 有的服务器不发 close_notify 就断开
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(format!("tls: {e}")),
        }
    }
    let split = resp
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or("malformed HTTP response")?;
    let head = String::from_utf8_lossy(&resp[..split]).into_owned();
    let code = head
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .ok_or("malformed HTTP status line")?;
    let raw = &resp[split + 4..];
    let chunked = head.lines().any(|l| {
        let l = l.to_ascii_lowercase();
        l.starts_with("transfer-encoding:") && l.contains("chunked")
    });
    let body = if chunked { dechunk(raw) } else { raw.to_vec() };
    Ok((code, String::from_utf8_lossy(&body).into_owned()))
}

fn dechunk(mut s: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(i) = s.windows(2).position(|w| w == b"\r\n") {
        let size = std::str::from_utf8(&s[..i]).unwrap_or("").trim();
        let Ok(n) = usize::from_str_radix(size.split(';').next().unwrap_or(""), 16) else {
            break;
        };
        let rest = &s[i + 2..];
        if n == 0 || rest.len() < n {
            break;
        }
        out.extend_from_slice(&rest[..n]);
        s = rest.get(n + 2..).unwrap_or(&[]);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cluster_names_resolve_from_state() {
        let st = crate::new_state();
        let r = crate::k8s_api::route(
            &crate::api::Req {
                method: "POST".into(),
                path: "/api/v1/namespaces/default/services".into(),
                body: r#"{"metadata":{"name":"web"},"spec":{"selector":{"app":"web"},"ports":[{"port":80}]}}"#.into(),
                ..Default::default()
            },
            &st,
        );
        assert_eq!(r.code, 201, "{}", r.body);
        let q = ak_proto::dns::query(7, "web.default.svc.cluster.local").unwrap();
        let r = answer(&st, &q, None).unwrap();
        assert_eq!(
            ak_proto::dns::parse_response(&r, 7).unwrap(),
            vec![[10, 96, 0, 10]]
        );
        let q = ak_proto::dns::query(8, "nope.default.svc.cluster.local").unwrap();
        let r = answer(&st, &q, None).unwrap();
        assert_eq!(ak_proto::dns::parse_response(&r, 8), Err("no such host"));
        let q = ak_proto::dns::query(9, "kubernetes.default.svc.cluster.local").unwrap();
        let r = answer(&st, &q, None).unwrap();
        assert_eq!(
            ak_proto::dns::parse_response(&r, 9).unwrap(),
            vec![API_CLUSTER_IP]
        );
        // 外部名字：没有上游时 SERVFAIL，有上游时转发
        let q = ak_proto::dns::query(10, "example.com").unwrap();
        let r = answer(&st, &q, None).unwrap();
        assert_eq!(
            ak_proto::dns::parse_response(&r, 10),
            Err("DNS server failure")
        );
        let fake = UdpSocket::bind("127.0.0.1:0").unwrap();
        let up = fake.local_addr().unwrap();
        std::thread::spawn(move || {
            let mut b = [0u8; 512];
            let (n, from) = fake.recv_from(&mut b).unwrap();
            let r = ak_proto::dns::response(&b[..n], 0, &[[93, 184, 216, 34]], 60).unwrap();
            fake.send_to(&r, from).unwrap();
        });
        let r = answer(&st, &q, Some(up)).unwrap();
        assert_eq!(
            ak_proto::dns::parse_response(&r, 10).unwrap(),
            vec![[93, 184, 216, 34]]
        );
        // ClusterIP + 端口 → Service
        let s = st.lock().unwrap();
        assert_eq!(
            service_by_ip(&s, "10.96.0.10", 80).unwrap(),
            ("default".to_string(), "web".to_string())
        );
        assert!(service_by_ip(&s, "10.96.0.10", 8080).is_err());
        assert_eq!(
            port_and_path("http://web/a?b=1"),
            (80, "/a?b=1".to_string())
        );
    }
}
