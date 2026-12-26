//! 多集群服务（KEP-1645 Multi-Cluster Services）的成员一侧：clusterset DNS、跨集群的 `call` / `http`、联邦网关。
//!
//! 对象（`multicluster.x-k8s.io/v1alpha1`，CRD 由联邦在成员加入时装上）：
//! - `ServiceExport`：用户在成员集群里建，名字和命名空间同要导出的 Service；
//! - `ServiceImport`：联邦在每个成员里建，`spec.ips` 是 clusterset 虚拟 IP，`status.clusters` 列出导出它的
//!   集群和它们的网关地址（`gateway`、`endpoints`、`ready` 是 akd 加的字段）。
//!
//! **名字**：`<svc>.<ns>.svc.clusterset.local` 由每个成员的集群 DNS（`netsvc.rs`）解析成 ServiceImport 的虚拟 IP。
//!
//! **数据路径**：Pod 网络是每个集群自己的，集群之间走联邦网关（`akd --fed-gateway ADDR`，双向 TLS）：
//!
//! ```text
//!  集群 B 的 Pod ──节点链路──▶ B 的 akd ──mTLS（B 的网关证书）──▶ A 的联邦网关 ──▶ A 的 akd ──节点链路──▶ A 的后端 Pod
//!   call "web.default.svc.clusterset.local"      POST /v1/call/default/web           按请求起 Pod / 服务型 Pod
//!   http http://web.default.svc.clusterset.local/x   GET /v1/http/default/web/x
//! ```
//!
//! 1. 调用方节点把 `call`（`CALL svc=<clusterset 名字>`）或发往虚拟 IP 的 `http`（`HTTP mode=service ip=<VIP>`）
//!    交给自己的控制面，和访问本集群的 Service 一样；
//! 2. 控制面按 ServiceImport 选端点集群：本集群也导出了而且有后端时走本地（和普通 Service 一样），否则轮流选
//!    一个 Ready 的远端集群，连不上就换下一个；
//! 3. 用自己的网关证书（Secret `fed-system/fed-gateway`）连对方网关，按 `<对方>.gateway.fed.ak.agent` 校验对方证书，
//!    请求头带上调用方 Pod 的命名空间、名字、标签、ServiceAccount；
//! 4. 对方网关只收联邦 CA 签的客户端证书（CN 是调用方集群），只放行导出了的 Service，按自己的 NetworkPolicy
//!    检查调用方（同名命名空间、请求头里的标签），然后在本地执行（`call` 起一次性 Pod，`http` 交给服务型 Pod
//!    或起 Pod），结果原路返回。
use crate::netsvc::HttpReq;
use crate::state::State;
use crate::Shared;
use std::io::Write;
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const EXPORTS: &str = "serviceexports.multicluster.x-k8s.io";
pub const IMPORTS: &str = "serviceimports.multicluster.x-k8s.io";
pub const DOMAIN: &str = "svc.clusterset.local";

/// 本集群的联邦身份（联邦写进来的 Secret `fed-system/fed-gateway`）。
#[derive(Clone)]
pub struct Identity {
    pub cluster: String,
    pub federation: String,
    pub cert: String,
    pub key: String,
    pub ca: String,
}

pub fn identity(s: &State) -> Option<Identity> {
    let sec = s.secrets.get(&(
        crate::fed::NS.to_string(),
        crate::fed::GATEWAY_SECRET.to_string(),
    ))?;
    let g = |k: &str| {
        sec.data
            .iter()
            .find(|(x, _)| x == k)
            .map(|(_, v)| v.clone())
            .unwrap_or_default()
    };
    let id = Identity {
        cluster: g("cluster"),
        federation: g("federation"),
        cert: g("tls.crt"),
        key: g("tls.key"),
        ca: g("ca.crt"),
    };
    (!id.cluster.is_empty() && !id.cert.is_empty()).then_some(id)
}

/// 一个 ServiceImport 里导出它的集群。
#[derive(Debug, Clone, PartialEq)]
pub struct Exporter {
    pub cluster: String,
    pub gateway: String,
    pub ready: bool,
}

fn import<'a>(s: &'a State, ns: &str, name: &str) -> Option<&'a crate::json::Json> {
    s.custom
        .get(IMPORTS)?
        .get(&(ns.to_string(), name.to_string()))
        .map(|o| &o.obj)
}

fn exporters(j: &crate::json::Json) -> Vec<Exporter> {
    use crate::json::Json;
    j.at(&["status", "clusters"])
        .and_then(Json::arr)
        .unwrap_or(&[])
        .iter()
        .map(|c| Exporter {
            cluster: c.get("cluster").and_then(Json::str).unwrap_or("").into(),
            gateway: c.get("gateway").and_then(Json::str).unwrap_or("").into(),
            ready: c.get("ready").and_then(Json::bool).unwrap_or(true),
        })
        .collect()
}

fn vip(j: &crate::json::Json) -> Option<[u8; 4]> {
    j.at(&["spec", "ips"])
        .and_then(crate::json::Json::arr)
        .and_then(|a| a.first())
        .and_then(crate::json::Json::str)
        .and_then(ak_proto::dns::parse_ipv4)
}

/// `<svc>.<ns>.svc.clusterset.local` → (ns, svc)；`<svc>.<ns>.svc.clusterset` 也认。
pub fn parse_name(name: &str) -> Option<(String, String)> {
    let n = name.trim_end_matches('.').to_ascii_lowercase();
    let rest = n
        .strip_suffix(".svc.clusterset.local")
        .or_else(|| n.strip_suffix(".svc.clusterset"))?;
    let (svc, ns) = rest.split_once('.')?;
    (!ns.contains('.') && !svc.is_empty() && !ns.is_empty())
        .then(|| (ns.to_string(), svc.to_string()))
}

/// 集群 DNS：clusterset 名字 → 虚拟 IP。不是 clusterset 名字时 None。
pub fn clusterset_lookup(s: &State, name: &str) -> Option<Result<Vec<[u8; 4]>, ()>> {
    let n = name.trim_end_matches('.').to_ascii_lowercase();
    if !n.ends_with(".clusterset.local") {
        return None;
    }
    let Some((ns, svc)) = parse_name(&n) else {
        return Some(Err(()));
    };
    Some(
        import(s, &ns, &svc)
            .and_then(vip)
            .map(|ip| vec![ip])
            .ok_or(()),
    )
}

/// 发往虚拟 IP 的请求属于哪个 ServiceImport。
pub fn import_by_ip(s: &State, ip: &str) -> Option<(String, String)> {
    let want = ak_proto::dns::parse_ipv4(ip)?;
    s.custom
        .get(IMPORTS)?
        .iter()
        .find_map(|((ns, name), o)| (vip(&o.obj) == Some(want)).then(|| (ns.clone(), name.clone())))
}

/// 调用方要的是什么：`call`（一次性 Pod 的输出）还是 `http`（状态码和响应体）。
pub enum Mode {
    Call(String),
    Http(HttpReq),
}

static NEXT: AtomicUsize = AtomicUsize::new(0);

/// 选端点集群：本集群导出了而且有后端时用本地；否则 Ready 的远端集群轮流（不 Ready 的排在最后备用）。
pub fn pick(local: Option<&str>, local_ok: bool, exps: &[Exporter]) -> (bool, Vec<Exporter>) {
    if local_ok && exps.iter().any(|e| Some(e.cluster.as_str()) == local) {
        return (true, vec![]);
    }
    let mut remote: Vec<Exporter> = exps
        .iter()
        .filter(|e| Some(e.cluster.as_str()) != local && !e.gateway.is_empty())
        .cloned()
        .collect();
    remote.sort_by_key(|e| !e.ready);
    let ready = remote.iter().filter(|e| e.ready).count();
    if ready > 1 {
        let k = NEXT.fetch_add(1, Ordering::Relaxed) % ready;
        remote[..ready].rotate_left(k);
    }
    (false, remote)
}

/// Agent 访问 clusterset 名字：选端点集群，本地的照常处理，远端的经网关转过去，结果用 ANSWER 发回调用方任务。
pub fn route(
    s: &mut State,
    node: &str,
    task: u64,
    ns: &str,
    svc: &str,
    mode: Mode,
    tx: Sender<String>,
) -> Result<(), String> {
    let imp = import(s, ns, svc)
        .ok_or_else(|| format!("service {svc}.{ns}.{DOMAIN} is not imported into this cluster (no ServiceImport {ns}/{svc})"))?
        .clone();
    let me = identity(s);
    let local_ok = s
        .services
        .get(&(ns.to_string(), svc.to_string()))
        .is_some_and(|sv| !crate::k8s::service_backends(s, sv).is_empty());
    let (local, remote) = pick(
        me.as_ref().map(|m| m.cluster.as_str()),
        local_ok,
        &exporters(&imp),
    );
    if local {
        s.event(
            node,
            &format!("task:{task}"),
            "clusterset.route",
            &format!("{ns}/{svc} -> this cluster"),
        );
        crate::netpol::check_service(s, task, ns, svc)?;
        return match mode {
            Mode::Call(req) => crate::k8s::start_call(s, ns, svc, &req, node, task).map(|_| ()),
            Mode::Http(req) => {
                if let Some((pod, ep_node, _, _)) = crate::netsvc::pick_endpoint(s, ns, svc) {
                    let source = crate::netsvc::pod_ref(s, task);
                    let to = crate::state::Invoke::Task {
                        node: node.to_string(),
                        task,
                    };
                    crate::netsvc::invoke(s, pod, &ep_node, &req, &source, to)
                } else {
                    crate::netsvc::start_service_http(s, ns, svc, &req, node, task).map(|_| ())
                }
            }
        };
    }
    let me = me.ok_or(
        "this cluster has no federation gateway certificate yet (not joined to a federation?)",
    )?;
    if remote.is_empty() {
        return Err(format!(
            "no cluster in the clusterset serves {svc}.{ns}.{DOMAIN}"
        ));
    }
    let caller = s.tasks.get(&task).ok_or("caller task is gone")?;
    let mut headers = vec![
        (
            "X-AK-Source-Namespace".to_string(),
            caller.meta.namespace.clone(),
        ),
        ("X-AK-Source-Pod".to_string(), caller.meta.name.clone()),
        (
            "X-AK-Source-ServiceAccount".to_string(),
            caller
                .spec
                .service_account
                .clone()
                .unwrap_or_else(|| "default".into()),
        ),
        (
            "X-AK-Source-Labels".to_string(),
            caller
                .meta
                .labels
                .iter()
                .map(|(k, v)| format!("{}={}", crate::fed::enc(k), crate::fed::enc(v)))
                .collect::<Vec<_>>()
                .join(","),
        ),
        ("X-AK-Source-Node".to_string(), node.to_string()),
        ("X-AK-Source-Task".to_string(), task.to_string()),
    ];
    let (method, path, body, http) = match mode {
        Mode::Call(req) => (
            "POST".to_string(),
            format!("/v1/call/{ns}/{svc}"),
            req,
            false,
        ),
        Mode::Http(r) => {
            let rest = r.url.split_once("://").map(|x| x.1).unwrap_or(&r.url);
            let p = rest.find('/').map(|i| &rest[i..]).unwrap_or("/");
            headers.push(("X-AK-Request-Url".into(), r.url.clone()));
            (
                r.method.clone(),
                format!("/v1/http/{ns}/{svc}{p}"),
                r.body,
                true,
            )
        }
    };
    s.event(
        node,
        &format!("task:{task}"),
        "clusterset.route",
        &format!(
            "{ns}/{svc} -> cluster {} via its federation gateway {}",
            remote[0].cluster, remote[0].gateway
        ),
    );
    let cfg = crate::fed::ca::client_config(Some(&me.ca), Some((&me.cert, &me.key)))?;
    std::thread::spawn(move || {
        let mut last = String::new();
        let mut answer = None;
        for e in &remote {
            match crate::fed::client::request(
                &e.gateway,
                Some((cfg.clone(), crate::fed::ca::gateway_name(&e.cluster))),
                &method,
                &path,
                &headers,
                body.as_bytes(),
                125,
            ) {
                // 对方没有后端或者不再导出：换下一个集群
                Ok((503, _, b)) => last = format!("{}: {}", e.cluster, b.trim()),
                Ok((code, _, b)) => {
                    answer = Some((e.cluster.clone(), code, b));
                    break;
                }
                Err(err) => last = format!("{}: {err}", e.cluster),
            }
        }
        let l = ak_proto::Line::new("ANSWER").num("task", task);
        let line = match answer {
            Some((_, code, b)) if http => l.text("text", &format!("{code}\n{b}")),
            Some((_, code, b)) if code < 300 => l.text("text", &b),
            Some((c, code, b)) => l.text(
                "error",
                &format!(
                    "service call failed in cluster {c} (HTTP {code}): {}",
                    b.trim_end()
                ),
            ),
            None => l.text(
                "error",
                &format!("no cluster in the clusterset answered: {last}"),
            ),
        };
        let _ = tx.send(line.finish());
    });
    Ok(())
}

// ------------------------------------------------------------------ 网关（服务端）

/// 当前的 TLS 配置（证书在 Secret 里，联邦可能换，变了就重建）
static TLS: Mutex<Option<(u64, Arc<rustls::ServerConfig>)>> = Mutex::new(None);

fn server_config(st: &Shared) -> Option<(Arc<rustls::ServerConfig>, String)> {
    let id = identity(&st.lock().unwrap())?;
    let h = crate::json::fnv(&format!("{}{}{}", id.cert, id.key, id.ca));
    let mut g = TLS.lock().unwrap();
    if let Some((x, c)) = g.as_ref() {
        if *x == h {
            return Some((c.clone(), id.cluster));
        }
    }
    match crate::fed::ca::server_config(&id.cert, &id.key, &id.ca) {
        Ok(c) => {
            eprintln!(
                "[mcs] federation gateway serving as cluster {:?} of federation {:?}",
                id.cluster, id.federation
            );
            *g = Some((h, c.clone()));
            Some((c, id.cluster))
        }
        Err(e) => {
            eprintln!("[mcs] gateway certificate: {e}");
            None
        }
    }
}

/// `akd --fed-gateway ADDR`：别的成员集群经这里访问本集群导出的 Service。证书到位之前拒绝所有连接。
pub fn serve(l: TcpListener, st: Shared) {
    for conn in l.incoming() {
        let Ok(tcp) = conn else { continue };
        let st = st.clone();
        std::thread::spawn(move || {
            let _ = tcp.set_read_timeout(Some(Duration::from_secs(30)));
            let peer_addr = tcp.peer_addr().map(|a| a.to_string()).unwrap_or_default();
            let Some((cfg, me)) = server_config(&st) else {
                return;
            };
            let Ok(conn) = rustls::ServerConnection::new(cfg) else {
                return;
            };
            let mut tls = rustls::StreamOwned::new(conn, tcp);
            while tls.conn.is_handshaking() {
                if let Err(e) = tls.conn.complete_io(&mut tls.sock) {
                    eprintln!("[mcs] gateway refused a connection from {peer_addr}: {e}");
                    return;
                }
            }
            let peer = tls
                .conn
                .peer_certificates()
                .and_then(|c| c.first())
                .and_then(|c| crate::fed::ca::peer_cn(c.as_ref()))
                .unwrap_or_default();
            let resp = match crate::api::read_req(&mut tls) {
                Ok(Some(req)) => handle(&st, &me, &peer, &req),
                _ => return,
            };
            let _ = crate::api::write_resp(&mut tls, &resp);
            tls.conn.send_close_notify();
            let _ = tls.flush();
        });
    }
}

fn text(code: u16, body: String) -> crate::api::Resp {
    crate::api::Resp {
        code,
        ctype: "text/plain",
        body,
    }
}

fn handle(st: &Shared, me: &str, peer: &str, req: &crate::api::Req) -> crate::api::Resp {
    if req.path == "/healthz" {
        return text(200, format!("ok: federation gateway of cluster {me}\n"));
    }
    let segs: Vec<&str> = req.path.trim_start_matches('/').splitn(5, '/').collect();
    let (http, ns, svc, rest) = match segs.as_slice() {
        ["v1", "call", ns, svc] => (false, *ns, *svc, String::new()),
        ["v1", "http", ns, svc] => (true, *ns, *svc, "/".to_string()),
        ["v1", "http", ns, svc, rest] => (true, *ns, *svc, format!("/{rest}")),
        _ => return text(404, "unknown gateway path\n".into()),
    };
    let src_ns = req
        .header("x-ak-source-namespace")
        .unwrap_or("")
        .to_string();
    let src_pod = req.header("x-ak-source-pod").unwrap_or("").to_string();
    let labels: Vec<(String, String)> = req
        .header("x-ak-source-labels")
        .unwrap_or("")
        .split(',')
        .filter_map(|kv| kv.split_once('='))
        .map(|(k, v)| (crate::api::url_decode(k), crate::api::url_decode(v)))
        .collect();
    let who = if src_ns.is_empty() {
        format!("cluster {peer}")
    } else {
        format!("{peer}/{src_ns}/{src_pod}")
    };
    let (tx, rx) = std::sync::mpsc::channel::<(bool, String)>();
    let (tx2, rx2) = std::sync::mpsc::channel::<(u16, String)>();
    {
        let mut s = st.lock().unwrap();
        let exported = s
            .custom
            .get(EXPORTS)
            .is_some_and(|m| m.contains_key(&(ns.to_string(), svc.to_string())));
        if !exported {
            s.event(
                "control-plane",
                "mcs-gateway",
                "clusterset.deny",
                &format!("{who} asked for {ns}/{svc}, which is not exported"),
            );
            return text(
                403,
                format!("service {ns}/{svc} is not exported from cluster {me}\n"),
            );
        }
        let Some(sv) = s.services.get(&(ns.to_string(), svc.to_string())) else {
            return text(
                503,
                format!("service {ns}/{svc} does not exist in cluster {me}\n"),
            );
        };
        if crate::k8s::service_backends(&s, sv).is_empty() {
            return text(
                503,
                format!("service {ns}/{svc} has no backends in cluster {me}\n"),
            );
        }
        // 调用方的身份：对方网关证书担保的集群 + 请求头里的命名空间和标签；没有时当成集群外的客户端
        let src = if src_ns.is_empty() {
            crate::netpol::End::outside()
        } else {
            crate::netpol::End {
                ns: src_ns.clone(),
                labels,
                ip: None,
                pod: true,
            }
        };
        if let Err(e) = crate::netpol::check_service_from(&s, &src, ns, svc) {
            s.event(
                "control-plane",
                "mcs-gateway",
                "clusterset.deny",
                &format!("{who} -> {ns}/{svc}: {e}"),
            );
            return text(403, format!("{e}\n"));
        }
        s.event(
            "control-plane",
            "mcs-gateway",
            "clusterset.serve",
            &format!(
                "{who} -> {ns}/{svc}{}",
                if http { rest.as_str() } else { "" }
            ),
        );
        let caller_node = format!("{peer}:{}", req.header("x-ak-source-node").unwrap_or("?"));
        let caller_task: u64 = req
            .header("x-ak-source-task")
            .and_then(|t| t.parse().ok())
            .unwrap_or(0);
        if http {
            let mut q: Vec<String> = req.query.iter().map(|(k, v)| format!("{k}={v}")).collect();
            q.sort();
            let full = if q.is_empty() {
                rest.clone()
            } else {
                format!("{rest}?{}", q.join("&"))
            };
            let hr = HttpReq {
                method: req.method.clone(),
                url: format!("http://{svc}.{ns}.svc.cluster.local{full}"),
                body: req.body.clone(),
            };
            if let Some((pod, ep_node, _, _)) = crate::netsvc::pick_endpoint(&mut s, ns, svc) {
                let source = if src_ns.is_empty() {
                    String::new()
                } else {
                    format!("{src_ns}/{src_pod}")
                };
                if let Err(e) = crate::netsvc::invoke(
                    &mut s,
                    pod,
                    &ep_node,
                    &hr,
                    &source,
                    crate::state::Invoke::Waiter(tx2),
                ) {
                    return text(503, format!("{e}\n"));
                }
                drop(s);
                return match rx2.recv_timeout(Duration::from_secs(120)) {
                    Ok((code, body)) => text(code, body),
                    Err(_) => text(504, "service backend did not answer in 120s\n".into()),
                };
            }
            match crate::netsvc::start_service_http(&mut s, ns, svc, &hr, &caller_node, caller_task)
            {
                Ok(id) => {
                    if let Some(c) = s.calls.get_mut(&id) {
                        c.waiter = Some(tx);
                    }
                }
                Err(e) => return text(503, format!("{e}\n")),
            }
        } else {
            match crate::k8s::start_call(&mut s, ns, svc, &req.body, &caller_node, caller_task) {
                Ok(id) => {
                    if let Some(c) = s.calls.get_mut(&id) {
                        c.waiter = Some(tx);
                    }
                }
                Err(e) => return text(503, format!("{e}\n")),
            }
        }
    }
    match rx.recv_timeout(Duration::from_secs(120)) {
        Ok((true, out)) => text(200, out),
        Ok((false, out)) => text(502, format!("service backend failed: {}", out.trim_end())),
        Err(_) => text(504, "service backend did not answer in 120s\n".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clusterset_names_and_endpoint_choice() {
        assert_eq!(
            parse_name("web.default.svc.clusterset.local."),
            Some(("default".into(), "web".into()))
        );
        assert_eq!(
            parse_name("Web.Prod.svc.clusterset"),
            Some(("prod".into(), "web".into()))
        );
        assert_eq!(parse_name("web.default.svc.cluster.local"), None);
        assert_eq!(parse_name("a.b.c.svc.clusterset.local"), None);
        let e = |c: &str, ready: bool| Exporter {
            cluster: c.into(),
            gateway: format!("{c}:1"),
            ready,
        };
        let exps = vec![e("m1", true), e("m2", false), e("m3", true)];
        // 本集群导出了、有后端：走本地
        assert_eq!(pick(Some("m1"), true, &exps), (true, vec![]));
        // 本集群导出了但没有后端：走远端，Ready 的在前，没 Ready 的备用
        let (local, r) = pick(Some("m1"), false, &exps);
        assert!(!local);
        assert_eq!(r.len(), 2);
        assert_eq!(r[0].cluster, "m3");
        // 两个 Ready 的远端轮流
        let (_, a) = pick(Some("m2"), false, &exps);
        let (_, b) = pick(Some("m2"), false, &exps);
        assert_ne!(a[0].cluster, b[0].cluster);
        assert!(pick(None, true, &[]).1.is_empty());
    }
}
