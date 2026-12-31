//! 每个节点自己的地址上的 NodePort（相当于每个节点上的 kube-proxy 开的节点端口）。
//!
//! akd 把所有 NodePort（和 LoadBalancer 分了节点端口的）Service 的节点端口列成一张表，变了就发给每个节点：
//! `NODEPORTS ports=<十六进制>`，一行一个 `端口 协议`（`http` / `tcp` / `line` / `udp`，按端点的端口名定，
//! 和 akd 自己的 `--node-ports` 一样）。节点在自己的地址上开这些端口：内核节点开在上联网卡的地址和
//! Pod 网络上节点的地址上，模拟节点开在 `--node-ip` 上（没有自己的地址的模拟节点不开，免得和 akd 自己的
//! `--node-ports 127.0.0.1` 抢同一个地址）。老的节点不认这条消息，什么也不做。
//!
//! 同一条消息带着端点表（`eps=`，见 [`endpoint_table`]）：节点自己查 NetworkPolicy、选端点、转发，akd 不在
//! 数据通路上，akd 停了或者换主副本时节点端口照样通（ak-agent 的 nodeport.rs）。节点自己到不了的端点（别的
//! Pod 网络上的）和 HTTP 端口没有服务型 Pod 时，节点把请求交给 akd（`NPFWD conn= port= udp= peer=<客户端地址>
//! method= path= body= [ep=<节点选好的 Pod>]`，按行的连接每一行一条，`lconn=` 是节点上的连接号），akd 在这里
//! （没带 `ep=` 时选端点、）查 NetworkPolicy、经端点所在节点的链路交给 Pod，结果用 `NPDONE conn= code= body=`
//! 回给收到请求的节点，节点写回给客户端。老的节点不认 `eps=`，所有请求都这样交给 akd：
//!
//! - `externalTrafficPolicy: Local`：只用**收到请求的那个节点**上的端点（kube-proxy 的语义），没有就拒绝
//!   （HTTP 回 503）；客户端地址保留下来（Pod 的 `REQUEST_PEER`），NetworkPolicy 的 `ipBlock` 按它判断；
//! - `Cluster`（默认）：所有节点上的端点，Pod 看不到客户端地址（相当于 SNAT），NetworkPolicy 按集群外的来源；
//!   HTTP 端口没有服务型 Pod 时和 `services/proxy` 一样按请求起 Pod；
//! - `sessionAffinity: ClientIP`：同一个客户端地址在超时之内选同一个端点（不管从哪个节点进来）；
//! - 按行的连接整条用同一个端点；UDP 每个数据报交给一个端点，回答作为一个数据报回给发送方。
use crate::state::State;
use crate::Shared;
use ak_proto::{Line, Msg};
use std::collections::BTreeMap;
use std::sync::mpsc;
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

/// 每个节点上次发的表：节点名 → (连接号, 表)
static SENT: Mutex<BTreeMap<String, (u64, String)>> = Mutex::new(BTreeMap::new());

/// 按行的连接用哪个端点：(节点, 节点上的连接号) → (Pod, 端点的节点, 端口, akd 的连接号, 最近用的时间)
type LineKey = (String, u64);
static LINES: Mutex<BTreeMap<LineKey, (u64, String, u16, u32, Instant)>> =
    Mutex::new(BTreeMap::new());

/// 节点端口的表（所有节点一样）：`端口 协议` 一行一个，按端口排好
pub fn table(s: &State) -> String {
    let mut rows: Vec<(u16, &'static str)> = Vec::new();
    for ((ns, name), v) in &s.services {
        if !v.node_port {
            continue;
        }
        for p in v.ports.iter().filter(|p| p.node_port != 0) {
            let proto = if p.protocol == "UDP" {
                "udp"
            } else {
                kind(s, ns, name)
            };
            rows.push((p.node_port as u16, proto));
        }
    }
    rows.sort();
    rows.dedup_by_key(|r| (r.0, r.1 == "udp"));
    rows.iter().map(|(p, k)| format!("{p} {k}\n")).collect()
}

/// TCP 的节点端口按什么收：端点里有原始 TCP / 按行的端口就按它，否则 HTTP
fn kind(s: &State, ns: &str, name: &str) -> &'static str {
    let Some(svc) = s.services.get(&(ns.to_string(), name.to_string())) else {
        return "http";
    };
    let mut k = "http";
    for (pod, _, _, port) in crate::netsvc::endpoints(s, ns, svc) {
        match s.tasks.get(&pod).map(|t| t.spec.port_proto(port)) {
            Some("line") => return "line",
            Some("tcp") => k = "tcp",
            _ => {}
        }
    }
    k
}

/// 节点自己转发用的端点表（`NODEPORTS` 的 `eps=`，所有节点一样），一行一项：
///
/// - `svc 节点端口 udp(0/1) local(0/1) 亲和超时(秒，0 是不按客户端) 策略 命名空间 Service名 按请求起Pod(0/1)`：
///   策略是 `*`（集群外的客户端都放行）或者逗号分隔的 `net:网段[!例外…]`（只放行这些客户端地址，`-` 是都不放行），
///   见 `netpol::outside_rules`；最后一项是 HTTP 端口没有服务型 Pod 时要不要交给 akd 按请求起 Pod；
/// - `ep 节点端口 udp(0/1) Pod编号 节点 Pod地址 端口`：这个节点端口的一个端点（Running、Ready 的服务型 Pod）。
///
/// 节点按它自己选端点、查 NetworkPolicy，直接交给端点所在的节点（同一个 Pod 网络上直连 Pod 地址），
/// akd 不在数据通路上；表在节点上留着，akd 停了或者换主副本时节点端口照样通（ak-agent 的 nodeport.rs）。
pub fn endpoint_table(s: &State) -> String {
    let mut out = String::new();
    for ((ns, name), v) in &s.services {
        if !v.node_port {
            continue;
        }
        let local = v.aff.local || v.lb.as_ref().is_some_and(|l| l.local);
        let aff = v.aff.affinity.unwrap_or(0);
        let eps = crate::netsvc::endpoints(s, ns, v);
        for p in v.ports.iter().filter(|p| p.node_port != 0) {
            let udp = p.protocol == "UDP";
            let proto = if udp { "UDP" } else { "TCP" };
            let pol = match crate::netpol::outside_rules(s, ns, name, proto) {
                None => "*".to_string(),
                Some(v) if v.is_empty() => "-".to_string(),
                Some(v) => v.join(","),
            };
            let on_demand = !udp && kind(s, ns, name) == "http";
            out.push_str(&format!(
                "svc {} {} {} {aff} {pol} {ns} {name} {}\n",
                p.node_port, udp as u8, local as u8, on_demand as u8
            ));
            for (pod, node, ip, port) in &eps {
                out.push_str(&format!(
                    "ep {} {} {pod} {node} {ip} {port}\n",
                    p.node_port, udp as u8
                ));
            }
        }
    }
    out
}

/// 一直跑：表变了、节点重新连上了就发给它；有节点端口时每秒发一次 `NPKEEP`，节点按它知道 akd 还在
/// （akd 不在时节点只用不经过 akd 就能到的端点）
pub fn serve(st: Shared) {
    let mut last_keep = Instant::now();
    loop {
        thread::sleep(Duration::from_millis(200));
        let s = st.lock().unwrap();
        if !s.is_leader() {
            continue;
        }
        let t = table(&s);
        let eps = endpoint_table(&s);
        let all = format!("{t}\0{eps}");
        let keep = last_keep.elapsed() >= Duration::from_secs(1);
        if keep {
            last_keep = Instant::now();
        }
        let mut sent = SENT.lock().unwrap();
        for (name, n) in &s.nodes {
            if !n.connected {
                continue;
            }
            if sent
                .get(name)
                .is_some_and(|(c, old)| *c == n.conn && *old == all)
            {
                if keep && !t.is_empty() {
                    n.send(Line::new("NPKEEP").finish());
                }
                continue;
            }
            if n.send(
                Line::new("NODEPORTS")
                    .text("ports", &t)
                    .text("eps", &eps)
                    .finish(),
            ) {
                sent.insert(name.clone(), (n.conn, all.clone()));
            }
        }
    }
}

/// 节点端口 → (命名空间, Service 名, Service 端口, Local)
fn lookup(s: &State, port: u16, udp: bool) -> Option<(String, String, u16, bool)> {
    s.services.iter().find_map(|((ns, name), v)| {
        let p = v.ports.iter().find(|p| {
            v.node_port && p.node_port == u64::from(port) && (p.protocol == "UDP") == udp
        })?;
        let local = v.aff.local || v.lb.as_ref().is_some_and(|l| l.local);
        Some((ns.clone(), name.clone(), p.port as u16, local))
    })
}

fn done(tx: &mpsc::Sender<String>, conn: u64, code: u16, body: &str) {
    let _ = tx.send(
        Line::new("NPDONE")
            .num("conn", conn)
            .num("code", u64::from(code))
            .text("body", body)
            .finish(),
    );
}

/// 节点转来的一个节点端口上的请求（`NPFWD`）：在后台线程里选端点、交给 Pod，回 `NPDONE`
pub fn on_forward(st: &Shared, node: &str, m: &Msg, tx: &mpsc::Sender<String>) {
    let Some(conn) = m.get_u64("conn") else {
        return;
    };
    let req = Fwd {
        node: node.to_string(),
        conn,
        port: m.get_u64("port").unwrap_or(0) as u16,
        udp: m.get("udp") == Some("1"),
        peer: m.get("peer").unwrap_or("").to_string(),
        method: m.get("method").unwrap_or("GET").to_string(),
        path: m.get_text("path").unwrap_or_else(|| "/".into()),
        body: m.get_text("body").unwrap_or_default(),
        lconn: m.get_u64("lconn").unwrap_or(0),
        ep: m.get_u64("ep"),
    };
    let (st, tx) = (st.clone(), tx.clone());
    thread::spawn(move || {
        let (code, body) = forward(&st, &req);
        done(&tx, req.conn, code, &body);
    });
}

struct Fwd {
    node: String,
    conn: u64,
    port: u16,
    udp: bool,
    peer: String,
    method: String,
    path: String,
    body: String,
    lconn: u64,
    /// 节点已经选好的端点（Pod 编号）：节点自己到不了的端点（别的 Pod 网络上的）经 akd 转过去
    ep: Option<u64>,
}

fn forward(st: &Shared, r: &Fwd) -> (u16, String) {
    let client: Option<std::net::IpAddr> = r.peer.parse().ok();
    let raw = matches!(r.method.as_str(), "TCP" | "LINE" | "UDP");
    let proto = if r.udp { "UDP" } else { "TCP" };
    let who = format!("nodePort {} on {} from {}", r.port, r.node, r.peer);
    // 按行的连接：后面的行用第一行选的端点
    let key = (r.node.clone(), r.lconn);
    let sticky = (r.method == "LINE" && r.lconn != 0)
        .then(|| {
            let mut m = LINES.lock().unwrap();
            let now = Instant::now();
            m.retain(|_, v| now.duration_since(v.4) < Duration::from_secs(300));
            m.get_mut(&key).map(|v| {
                v.4 = now;
                (v.0, v.1.clone(), v.2, v.3)
            })
        })
        .flatten();
    let (ns, name, svc_port, local, picked, aconn) = {
        let mut s = st.lock().unwrap();
        if !s.is_leader() {
            return (503, "this replica is not the leader\n".into());
        }
        let Some((ns, name, svc_port, local)) = lookup(&s, r.port, r.udp) else {
            return (404, format!("no service on nodePort {}\n", r.port));
        };
        // NetworkPolicy：Local 保留了客户端地址，ipBlock 按它判断；Cluster 当作集群外的来源
        let check = if local {
            let ip = match client {
                Some(std::net::IpAddr::V4(v)) => Some(u32::from_be_bytes(v.octets())),
                _ => None,
            };
            crate::netpol::check_from_outside_p(&s, &ns, &name, ip, proto)
        } else {
            crate::netpol::check_proxy_p(&s, &ns, &name, proto)
        };
        if let Err(e) = check {
            return (403, format!("{e}\n"));
        }
        // 节点选好的端点：还是这个 Service 的端点就用它
        let pinned = r.ep.and_then(|id| {
            let svc = s.services.get(&(ns.clone(), name.clone()))?;
            crate::netsvc::endpoints(&s, &ns, svc)
                .into_iter()
                .find(|e| e.0 == id)
                .map(|(pod, n, _, port)| (pod, n, port))
        });
        let (picked, aconn) = match sticky {
            Some((pod, n, port, c)) if s.tasks.contains_key(&pod) => (Some((pod, n, port)), c),
            _ => {
                let p = match pinned {
                    Some(p) => Some(p),
                    None => {
                        let recv = r.node.clone();
                        crate::svcaff::with_client(client, false, || {
                            crate::lb::pick(&mut s, &ns, &name, local, &|n| n == recv)
                        })
                        .map(|(pod, n, port, _)| (pod, n, port))
                    }
                };
                let c = if r.method == "LINE" {
                    crate::netsvc::new_conn()
                } else {
                    0
                };
                if let (Some((pod, n, port)), true) = (&p, r.method == "LINE" && r.lconn != 0) {
                    LINES
                        .lock()
                        .unwrap()
                        .insert(key, (*pod, n.clone(), *port, c, Instant::now()));
                }
                (p, c)
            }
        };
        (ns, name, svc_port, local, picked, aconn)
    };
    let Some((pod, node, ep_port)) = picked else {
        if local {
            return (
                503,
                format!(
                    "service {ns}/{name} has no endpoints on node {} (externalTrafficPolicy: Local)\n",
                    r.node
                ),
            );
        }
        if raw {
            return (503, format!("service {ns}/{name} has no endpoints\n"));
        }
        // HTTP、没有服务型 Pod：和 services/proxy 一样（按请求起 Pod）
        let resp = crate::svcaff::with_client(client, false, || {
            crate::k8s_api::call_service(
                st,
                &ns,
                &name,
                Some(svc_port),
                &r.method,
                &r.path,
                &r.body,
                &who,
            )
        });
        return (resp.code, resp.body);
    };
    let peer = if local { r.peer.as_str() } else { "" };
    match invoke(st, pod, &node, r, ep_port, peer, &who, aconn) {
        Ok((code, body)) => (if raw { 200 } else { code }, body),
        Err(e) => (502, format!("{e}\n")),
    }
}

/// 经端点所在节点的链路交给 Pod（`INVOKE`），等它的回答
#[allow(clippy::too_many_arguments)]
fn invoke(
    st: &Shared,
    pod: u64,
    node: &str,
    r: &Fwd,
    port: u16,
    peer: &str,
    who: &str,
    conn: u32,
) -> Result<(u16, String), String> {
    let (tx, rx) = mpsc::channel();
    {
        let mut s = st.lock().unwrap();
        s.event(
            node,
            &format!("task:{pod}"),
            "service.nodeport",
            &format!("{who} {} ({} bytes)", r.method, r.body.len()),
        );
        let n = s.nodes.get(node).ok_or("endpoint node is gone")?;
        let next = s.next_invoke + 1;
        let mut line = Line::new("INVOKE")
            .num("task", pod)
            .num("call", next)
            .kv("method", &r.method)
            .text("path", &r.path)
            .text("body", &r.body)
            .text("source", "")
            .num("port", u64::from(port));
        if !peer.is_empty() {
            line = line.kv("peer", peer);
        }
        if conn != 0 {
            line = line.num("conn", u64::from(conn));
        }
        if !n.send(line.finish()) {
            return Err("endpoint node is not connected".into());
        }
        s.next_invoke = next;
        s.invokes.insert(next, crate::state::Invoke::Waiter(tx));
    }
    rx.recv_timeout(Duration::from_secs(120))
        .map_err(|_| "service backend did not answer in 120s".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_lists_node_ports_with_protocols() {
        let mut s = State::default();
        let mut svc = crate::k8s::Service {
            meta: crate::state::Meta {
                name: "web".into(),
                namespace: "default".into(),
                ..Default::default()
            },
            selector: vec![("app".into(), "web".into())],
            cluster_ip: Some("10.96.0.10".into()),
            external_name: None,
            ports: vec![
                crate::k8s::ServicePort {
                    name: "http".into(),
                    port: 80,
                    target: 8080,
                    protocol: "TCP".into(),
                    node_port: 30080,
                },
                crate::k8s::ServicePort {
                    name: "dns".into(),
                    port: 53,
                    target: 53,
                    protocol: "UDP".into(),
                    node_port: 30053,
                },
            ],
            node_port: true,
            created: 0,
            seq: 0,
            calls_ok: 0,
            calls_failed: 0,
            net: Default::default(),
            lb: None,
            aff: Default::default(),
        };
        s.services
            .insert(("default".into(), "web".into()), svc.clone());
        assert_eq!(table(&s), "30053 udp\n30080 http\n");
        assert_eq!(
            lookup(&s, 30080, false),
            Some(("default".into(), "web".into(), 80, false))
        );
        assert_eq!(lookup(&s, 30080, true), None);
        // ClusterIP 的 Service 不开
        svc.node_port = false;
        s.services.insert(("default".into(), "web".into()), svc);
        assert_eq!(table(&s), "");
    }
}
