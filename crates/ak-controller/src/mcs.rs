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
use std::collections::BTreeMap;
use std::io::Write;
use std::net::TcpListener;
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
    /// 本集群的 region / zone（按拓扑选端点集群用；联邦写进 Secret）
    pub region: String,
    pub zone: String,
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
    // 私钥：成员自己生成的（`fed/member.rs`，联邦只签 CSR）；老的联邦写在这个 Secret 里的也认
    let cert = g("tls.crt");
    let key = crate::fed::member::key_for(s, &cert).unwrap_or_default();
    let id = Identity {
        cluster: g("cluster"),
        federation: g("federation"),
        cert,
        key,
        ca: g("ca.crt"),
        region: g("region"),
        zone: g("zone"),
    };
    (!id.cluster.is_empty() && !id.cert.is_empty() && !id.key.is_empty()).then_some(id)
}

/// 一个 ServiceImport 里导出它的集群。
#[derive(Debug, Clone, PartialEq)]
pub struct Exporter {
    pub cluster: String,
    pub gateway: String,
    pub ready: bool,
    /// 后来加的：权重（ServiceExport 的注解 `fed.ak.agent/weight`）、拓扑、Headless 时这个集群的地址、端点 Pod 的名字
    pub weight: u64,
    pub region: String,
    pub zone: String,
    pub ip: Option<[u8; 4]>,
    pub hosts: Vec<String>,
}

impl Exporter {
    pub fn new(cluster: &str, gateway: &str, ready: bool) -> Exporter {
        Exporter {
            cluster: cluster.into(),
            gateway: gateway.into(),
            ready,
            weight: 1,
            region: String::new(),
            zone: String::new(),
            ip: None,
            hosts: vec![],
        }
    }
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
            weight: c.get("weight").and_then(Json::u64).unwrap_or(1),
            region: c.get("region").and_then(Json::str).unwrap_or("").into(),
            zone: c.get("zone").and_then(Json::str).unwrap_or("").into(),
            ip: c
                .get("ip")
                .and_then(Json::str)
                .and_then(ak_proto::dns::parse_ipv4),
            hosts: c
                .get("hosts")
                .and_then(Json::arr)
                .unwrap_or(&[])
                .iter()
                .filter_map(|h| h.str().map(str::to_string))
                .collect(),
        })
        .collect()
}

/// ServiceImport 的所有地址：ClusterSetIP 一个，Headless 每个导出集群一个
fn vips(j: &crate::json::Json) -> Vec<[u8; 4]> {
    j.at(&["spec", "ips"])
        .and_then(crate::json::Json::arr)
        .unwrap_or(&[])
        .iter()
        .filter_map(|v| v.str().and_then(ak_proto::dns::parse_ipv4))
        .collect()
}

fn headless(j: &crate::json::Json) -> bool {
    j.at(&["spec", "type"]).and_then(crate::json::Json::str) == Some("Headless")
}

/// 一个 clusterset 名字指的是什么：
/// - `<svc>.<ns>.svc.clusterset.local`：整个 clusterset 里的 Service；
/// - `<集群>.<svc>.<ns>.svc.clusterset.local`：只要这个集群导出的；
/// - `<Pod>.<集群>.<svc>.<ns>.svc.clusterset.local`：这个集群里的这个端点 Pod（KEP-1645 的无头服务名字）。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Target {
    pub ns: String,
    pub svc: String,
    pub cluster: Option<String>,
    pub host: Option<String>,
}

pub fn parse_target(name: &str) -> Option<Target> {
    let n = name.trim_end_matches('.').to_ascii_lowercase();
    let rest = n
        .strip_suffix(".svc.clusterset.local")
        .or_else(|| n.strip_suffix(".svc.clusterset"))?;
    let parts: Vec<&str> = rest.split('.').collect();
    if parts.iter().any(|p| p.is_empty()) {
        return None;
    }
    let t = |svc: &str, ns: &str, cluster: Option<&str>, host: Option<&str>| Target {
        ns: ns.into(),
        svc: svc.into(),
        cluster: cluster.map(Into::into),
        host: host.map(Into::into),
    };
    match parts.as_slice() {
        [svc, ns] => Some(t(svc, ns, None, None)),
        [c, svc, ns] => Some(t(svc, ns, Some(c), None)),
        [h, c, svc, ns] => Some(t(svc, ns, Some(c), Some(h))),
        _ => None,
    }
}

/// `<svc>.<ns>.svc.clusterset.local` → (ns, svc)；`<svc>.<ns>.svc.clusterset` 也认；
/// 指定集群、Pod 的名字也给出 Service（见 `Target`）。
pub fn parse_name(name: &str) -> Option<(String, String)> {
    parse_target(name).map(|t| (t.ns, t.svc))
}

/// 名字对应的地址：整个 Service 是所有地址；指定集群时是那个集群导出了才有（Headless 是那个集群的地址，
/// ClusterSetIP 是虚拟 IP）；指定 Pod 时那个集群里还得有这个端点。
fn target_ips(imp: &crate::json::Json, t: &Target) -> Option<Vec<[u8; 4]>> {
    let all = vips(imp);
    let Some(c) = &t.cluster else {
        return (!all.is_empty()).then_some(all);
    };
    let e = exporters(imp).into_iter().find(|e| e.cluster == *c)?;
    if let Some(h) = &t.host {
        if !e.hosts.iter().any(|x| x.eq_ignore_ascii_case(h)) {
            return None;
        }
    }
    if headless(imp) {
        e.ip.map(|ip| vec![ip])
    } else {
        all.first().map(|ip| vec![*ip])
    }
}

/// 集群 DNS：clusterset 名字 → 地址。不是 clusterset 名字时 None。
pub fn clusterset_lookup(s: &State, name: &str) -> Option<Result<Vec<[u8; 4]>, ()>> {
    let n = name.trim_end_matches('.').to_ascii_lowercase();
    if !n.ends_with(".clusterset.local") {
        return None;
    }
    let Some(t) = parse_target(&n) else {
        return Some(Err(()));
    };
    Some(
        import(s, &t.ns, &t.svc)
            .and_then(|imp| target_ips(imp, &t))
            .ok_or(()),
    )
}

/// clusterset 名字的 SRV：`_<端口名>._<协议>.<svc>.<ns>.svc.clusterset.local` 或者 `<svc>.<ns>.svc.clusterset.local`
/// （所有端口）。ClusterSetIP 的目标是 Service 的 clusterset 名字；Headless 的是每个集群的每个端点
/// `<Pod>.<集群>.<svc>.<ns>.svc.clusterset.local`。附加段带目标的 A 记录。None 是名字不存在（或不是 clusterset 名字）。
pub fn clusterset_srv(
    s: &State,
    name: &str,
) -> Option<(Vec<ak_proto::dns::Record>, Vec<(String, [u8; 4])>)> {
    use crate::json::Json;
    let n = name.trim_end_matches('.').to_ascii_lowercase();
    let rest = n.strip_suffix(".svc.clusterset.local")?;
    let parts: Vec<&str> = rest.split('.').collect();
    let (port_name, proto, svc, ns) = match parts.as_slice() {
        [p, pr, svc, ns] if p.starts_with('_') && pr.starts_with('_') => {
            (Some(&p[1..]), Some(&pr[1..]), *svc, *ns)
        }
        [svc, ns] => (None, None, *svc, *ns),
        _ => return None,
    };
    let imp = import(s, ns, svc)?;
    let ports: Vec<u16> = imp
        .at(&["spec", "ports"])
        .and_then(Json::arr)
        .unwrap_or(&[])
        .iter()
        .filter(|p| {
            let nm = p.get("name").and_then(Json::str).unwrap_or("");
            let pr = p.get("protocol").and_then(Json::str).unwrap_or("TCP");
            port_name.is_none_or(|w| nm == w) && proto.is_none_or(|w| pr.eq_ignore_ascii_case(w))
        })
        .filter_map(|p| p.get("port").and_then(Json::u64).map(|v| v as u16))
        .collect();
    if ports.is_empty() {
        return None;
    }
    let base = format!("{svc}.{ns}.{DOMAIN}");
    let mut answers = Vec::new();
    let mut extra = Vec::new();
    let srv = |port: u16, weight: u16, target: &str| ak_proto::dns::Record::Srv {
        priority: 0,
        weight,
        port,
        target: target.to_string(),
    };
    if headless(imp) {
        for e in exporters(imp) {
            let Some(ip) = e.ip else { continue };
            for h in &e.hosts {
                let target = format!("{h}.{}.{base}", e.cluster);
                for p in &ports {
                    answers.push(srv(*p, e.weight.clamp(1, 65535) as u16, &target));
                }
                extra.push((target, ip));
            }
        }
    } else if let Some(ip) = vips(imp).first() {
        for p in &ports {
            answers.push(srv(*p, 100, &base));
        }
        extra.push((base, *ip));
    }
    Some((answers, extra))
}

/// 发往虚拟 IP 的请求属于哪个 ServiceImport（Headless 的每个集群的地址也算）。
pub fn import_by_ip(s: &State, ip: &str) -> Option<(String, String)> {
    let want = ak_proto::dns::parse_ipv4(ip)?;
    s.custom.get(IMPORTS)?.iter().find_map(|((ns, name), o)| {
        vips(&o.obj)
            .contains(&want)
            .then(|| (ns.clone(), name.clone()))
    })
}

/// 调用方要的是什么：`call`（一次性 Pod 的输出）还是 `http`（状态码和响应体）。
pub enum Mode {
    Call(String),
    Http(HttpReq),
}

/// 选端点集群的方式：ServiceImport 的 `status.endpointSelection`（联邦取自 ServiceExport 的注解
/// `fed.ak.agent/endpoint-selection`）。本集群导出了而且有后端时总是先用本地，`weighted` 例外（本地也按权重分）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Selection {
    /// 默认：Ready 的远端集群轮流
    RoundRobin,
    /// 按导出方的 `fed.ak.agent/weight` 的比例分（本集群也算一份）
    Weighted,
    /// 同一个 zone 的优先，再是同一个 region 的，同一层里轮流
    Topology,
    /// 最近几次调用的往返时间（指数平均）最短的优先，没测过的先试
    Latency,
}

impl Selection {
    pub fn parse(v: &str) -> Selection {
        match v.to_ascii_lowercase().as_str() {
            "weighted" | "weight" => Selection::Weighted,
            "topology" | "locality" => Selection::Topology,
            "latency" | "lowest-latency" => Selection::Latency,
            _ => Selection::RoundRobin,
        }
    }
}

/// 每个 Service 自己的轮转计数（`<ns>/<svc>`）
static COUNTERS: Mutex<BTreeMap<String, u64>> = Mutex::new(BTreeMap::new());
/// 到每个远端集群的往返时间（毫秒，指数平均）
static LATENCY: Mutex<BTreeMap<String, f64>> = Mutex::new(BTreeMap::new());

fn next(key: &str) -> u64 {
    let mut g = COUNTERS.lock().unwrap();
    let c = g.entry(key.to_string()).or_default();
    *c += 1;
    *c - 1
}

/// 记一次到 `cluster` 的调用用了多久（失败的按 5 秒算）
pub fn record_latency(cluster: &str, ms: f64) {
    let mut g = LATENCY.lock().unwrap();
    let v = g.entry(cluster.to_string()).or_insert(ms);
    *v = 0.6 * *v + 0.4 * ms;
}

pub fn latency_of(cluster: &str) -> Option<f64> {
    LATENCY.lock().unwrap().get(cluster).copied()
}

/// 调用方自己：(集群, region, zone)
pub type Me<'a> = (&'a str, &'a str, &'a str);

/// 选端点集群：返回 (走本地, 按顺序试的远端集群)。不 Ready 的远端排在最后备用。
pub fn pick(
    me: Option<Me>,
    local_ok: bool,
    exps: &[Exporter],
    sel: Selection,
    key: &str,
) -> (bool, Vec<Exporter>) {
    let local = me.map(|m| m.0);
    let local_exp = exps.iter().find(|e| Some(e.cluster.as_str()) == local);
    let local_ok = local_ok && local_exp.is_some();
    if local_ok && sel != Selection::Weighted {
        return (true, vec![]);
    }
    let remote: Vec<Exporter> = exps
        .iter()
        .filter(|e| Some(e.cluster.as_str()) != local && !e.gateway.is_empty())
        .cloned()
        .collect();
    let (mut ready, backup): (Vec<Exporter>, Vec<Exporter>) =
        remote.into_iter().partition(|e| e.ready);
    let rotate = |v: &mut [Exporter], key: &str| {
        if v.len() > 1 {
            let k = (next(key) % v.len() as u64) as usize;
            v.rotate_left(k);
        }
    };
    match sel {
        Selection::RoundRobin => rotate(&mut ready, key),
        Selection::Weighted => {
            // 候选：Ready 的远端 + 有后端的本地；权重都是 0 时当成都是 1
            let mut cands: Vec<(Option<&Exporter>, u64)> =
                ready.iter().map(|e| (Some(e), e.weight)).collect();
            if local_ok {
                cands.push((None, local_exp.map(|e| e.weight).unwrap_or(1)));
            }
            if cands.iter().all(|c| c.1 == 0) {
                cands.iter_mut().for_each(|c| c.1 = 1);
            }
            let total: u64 = cands.iter().map(|c| c.1).sum();
            if total == 0 {
                return (false, backup);
            }
            let mut k = next(key) % total;
            let mut chosen = None;
            for (e, w) in &cands {
                if k < *w {
                    chosen = Some(*e);
                    break;
                }
                k -= w;
            }
            match chosen.flatten() {
                None => return (true, vec![]),
                Some(c) => {
                    let first = c.cluster.clone();
                    ready.sort_by(|a, b| {
                        (b.cluster == first)
                            .cmp(&(a.cluster == first))
                            .then(b.weight.cmp(&a.weight))
                            .then(a.cluster.cmp(&b.cluster))
                    });
                }
            }
        }
        Selection::Topology => {
            let (_, region, zone) = me.unwrap_or(("", "", ""));
            let tier = |e: &Exporter| {
                if !zone.is_empty() && e.zone == zone && e.region == region {
                    0
                } else if !region.is_empty() && e.region == region {
                    1
                } else {
                    2
                }
            };
            ready.sort_by_key(|e| (tier(e), e.cluster.clone()));
            let best = ready.first().map(tier).unwrap_or(2);
            let n = ready.iter().take_while(|e| tier(e) == best).count();
            rotate(&mut ready[..n], key);
        }
        Selection::Latency => {
            // 没测过的先试（轮流），再按往返时间从短到长
            ready.sort_by(|a, b| {
                let (x, y) = (latency_of(&a.cluster), latency_of(&b.cluster));
                match (x, y) {
                    (None, None) => a.cluster.cmp(&b.cluster),
                    (None, Some(_)) => std::cmp::Ordering::Less,
                    (Some(_), None) => std::cmp::Ordering::Greater,
                    (Some(x), Some(y)) => x.total_cmp(&y),
                }
            });
            let n = ready
                .iter()
                .take_while(|e| latency_of(&e.cluster).is_none())
                .count();
            rotate(&mut ready[..n], key);
        }
    }
    ready.extend(backup);
    (false, ready)
}

/// 请求的 URL 里的主机名
fn url_host(url: &str) -> &str {
    let rest = url.split_once("://").map(|x| x.1).unwrap_or(url);
    let hp = rest.split('/').next().unwrap_or("");
    let hp = hp.rsplit_once('@').map(|x| x.1).unwrap_or(hp);
    hp.split(':').next().unwrap_or("")
}

/// 节点上的 `call "<clusterset 名字>"`：名字里可以指定集群和 Pod（见 `Target`）。
pub fn route_name(
    s: &mut State,
    node: &str,
    task: u64,
    name: &str,
    mode: Mode,
    tx: Sender<String>,
) -> Result<(), String> {
    let t = parse_target(name).ok_or_else(|| format!("{name} is not a clusterset name"))?;
    route_target(s, node, task, t, mode, tx)
}

/// Agent 访问 clusterset 名字：选端点集群，本地的照常处理，远端的经网关转过去，结果用 ANSWER 发回调用方任务。
/// `http` 的 URL 里写了指定集群 / Pod 的名字、或者 Headless 的某个集群的地址时，只去那个集群。
pub fn route(
    s: &mut State,
    node: &str,
    task: u64,
    ns: &str,
    svc: &str,
    mode: Mode,
    tx: Sender<String>,
) -> Result<(), String> {
    let mut t = Target {
        ns: ns.into(),
        svc: svc.into(),
        ..Default::default()
    };
    if let Mode::Http(r) = &mode {
        let host = url_host(&r.url);
        if let Some(x) = parse_target(host).filter(|x| x.ns == t.ns && x.svc == t.svc) {
            t = x;
        } else if let (Some(ip), Some(imp)) = (ak_proto::dns::parse_ipv4(host), import(s, ns, svc))
        {
            if headless(imp) {
                t.cluster = exporters(imp)
                    .into_iter()
                    .find(|e| e.ip == Some(ip))
                    .map(|e| e.cluster);
            }
        }
    }
    route_target(s, node, task, t, mode, tx)
}

/// 调用方的出站 NetworkPolicy 管跨集群调用：目的端是同名命名空间里带后端标签（导出的 Service 的选择器）的 Pod，
/// 地址是 clusterset 的地址（`ipBlock` 按它判断），端口是后端的端口（targetPort），和本集群的 Service 一样。
fn check_egress(
    s: &State,
    task: u64,
    imp: &crate::json::Json,
    t: &Target,
    ip: Option<[u8; 4]>,
) -> Result<(), String> {
    use crate::json::Json;
    let Some(src) = s.tasks.get(&task).map(crate::netpol::End::of_task) else {
        return Ok(());
    };
    let labels: Vec<(String, String)> = imp
        .at(&["status", "backend", "selector"])
        .and_then(Json::obj)
        .unwrap_or(&[])
        .iter()
        .filter_map(|(k, v)| Some((k.clone(), v.str()?.to_string())))
        .collect();
    let port = imp
        .at(&["status", "backend", "port"])
        .and_then(Json::u64)
        .or_else(|| {
            imp.at(&["spec", "ports"])
                .and_then(Json::arr)
                .and_then(|a| a.first())
                .and_then(|p| p.get("port"))
                .and_then(Json::u64)
        })
        .unwrap_or(80) as u16;
    let dst = crate::netpol::End {
        ns: t.ns.clone(),
        labels,
        ip: ip
            .or_else(|| vips(imp).first().copied())
            .map(u32::from_be_bytes),
        pod: true,
    };
    if crate::netpol::egress_allowed(s, &src, &dst, port) {
        Ok(())
    } else {
        Err(format!(
            "service {}.{}.{DOMAIN}: egress to port {port} denied by NetworkPolicy",
            t.svc, t.ns
        ))
    }
}

/// Service 在本集群有后端：工作负载（按请求起 Pod 或服务型 Pod），或者直接选中的、正在服务的 Pod
fn has_backends(s: &State, sv: &crate::k8s::Service) -> bool {
    !crate::k8s::service_backends(s, sv).is_empty()
        || !crate::netsvc::endpoints(s, &sv.meta.namespace, sv).is_empty()
}

/// 本集群里名字是 `host` 的端点 Pod：(Pod, 节点, 端口)
fn named_endpoint(s: &State, ns: &str, svc: &str, host: &str) -> Option<(u64, String, u16)> {
    let sv = s.services.get(&(ns.to_string(), svc.to_string()))?;
    crate::netsvc::endpoints(s, ns, sv)
        .into_iter()
        .find(|e| {
            s.tasks
                .get(&e.0)
                .is_some_and(|t| t.meta.name.eq_ignore_ascii_case(host))
        })
        .map(|e| (e.0, e.1, e.3))
}

fn route_target(
    s: &mut State,
    node: &str,
    task: u64,
    t: Target,
    mode: Mode,
    tx: Sender<String>,
) -> Result<(), String> {
    let (ns, svc) = (t.ns.as_str(), t.svc.as_str());
    let imp = import(s, ns, svc)
        .ok_or_else(|| format!("service {svc}.{ns}.{DOMAIN} is not imported into this cluster (no ServiceImport {ns}/{svc})"))?
        .clone();
    let me = identity(s);
    let local_ok = s
        .services
        .get(&(ns.to_string(), svc.to_string()))
        .is_some_and(|sv| has_backends(s, sv));
    let exps = exporters(&imp);
    let sel = Selection::parse(
        imp.at(&["status", "endpointSelection"])
            .and_then(crate::json::Json::str)
            .unwrap_or(""),
    );
    let mine = me
        .as_ref()
        .map(|m| (m.cluster.as_str(), m.region.as_str(), m.zone.as_str()));
    let (local, remote) = match &t.cluster {
        // 指定了集群：只去那个集群，不换别的
        Some(c) => {
            let Some(e) = exps.iter().find(|e| e.cluster == *c) else {
                return Err(format!("cluster {c} does not export {svc}.{ns}.{DOMAIN}"));
            };
            if t.host
                .as_ref()
                .is_some_and(|h| !e.hosts.iter().any(|x| x.eq_ignore_ascii_case(h)))
            {
                return Err(format!(
                    "{}.{c}.{svc}.{ns}.{DOMAIN}: no such endpoint in cluster {c}",
                    t.host.as_deref().unwrap_or("")
                ));
            }
            if mine.map(|m| m.0) == Some(c.as_str()) {
                if !local_ok {
                    return Err(format!(
                        "service {ns}/{svc} has no backends in this cluster ({c})"
                    ));
                }
                (true, vec![])
            } else {
                (false, vec![e.clone()])
            }
        }
        None => pick(mine, local_ok, &exps, sel, &format!("{ns}/{svc}")),
    };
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
                let ep = match &t.host {
                    Some(h) => Some(
                        named_endpoint(s, ns, svc, h)
                            .map(|e| (e.0, e.1))
                            .ok_or_else(|| {
                                format!(
                                    "no running endpoint pod {h} for {ns}/{svc} in this cluster"
                                )
                            })?,
                    ),
                    None => crate::netsvc::pick_endpoint(s, ns, svc).map(|e| (e.0, e.1)),
                };
                if let Some((pod, ep_node)) = ep {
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
    if !remote.is_empty() {
        if let Err(e) = check_egress(s, task, &imp, &t, remote[0].ip) {
            s.event(node, &format!("task:{task}"), "clusterset.deny", &e);
            return Err(e);
        }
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
    if let Some(h) = &t.host {
        headers.push(("X-AK-Target-Host".to_string(), h.clone()));
    }
    let (ns, svc) = (t.ns.clone(), t.svc.clone());
    let (method, path, body, http) = match mode {
        Mode::Call(req) => (
            "POST".to_string(),
            format!("/v1/call/{ns}/{svc}"),
            req,
            false,
        ),
        // Agent 的 tcp / udp 工具发往 clusterset 地址（一问一答：发完数据、收回答）：经网关的 /v1/tcp、/v1/udp
        Mode::Http(r) if r.method == "TCP" || r.method == "UDP" => {
            headers.push(("X-AK-Request-Url".into(), r.url.clone()));
            (
                "POST".to_string(),
                format!("/v1/{}/{ns}/{svc}", r.method.to_ascii_lowercase()),
                r.body,
                true,
            )
        }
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
            let t0 = std::time::Instant::now();
            let r = crate::fed::client::request(
                &e.gateway,
                Some((cfg.clone(), crate::fed::ca::gateway_name(&e.cluster))),
                &method,
                &path,
                &headers,
                body.as_bytes(),
                125,
            );
            record_latency(
                &e.cluster,
                match &r {
                    Ok((c, _, _)) if *c < 500 => t0.elapsed().as_secs_f64() * 1000.0,
                    _ => 5000.0,
                },
            );
            match r {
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
            let peer_cert = tls
                .conn
                .peer_certificates()
                .and_then(|c| c.first())
                .map(|c| c.as_ref().to_vec())
                .unwrap_or_default();
            let peer = crate::fed::ca::peer_cn(&peer_cert).unwrap_or_default();
            // 联邦吊销了的证书（集群退出、手工吊销、换下来的私钥）：握手成功也不服务
            let serial = crate::fed::ca::cert_serial(&peer_cert).unwrap_or_default();
            if crate::fed::member::revoked(&st.lock().unwrap()).contains(&serial) {
                eprintln!(
                    "[mcs] gateway refused a connection from {peer_addr}: certificate {serial} of cluster {peer:?} is revoked"
                );
                // 先把请求读完再回 403：不读就关连接，接收缓冲里没读的请求会让内核回 RST，
                // 对方可能连这个 403 都收不到，只看到连接被重置
                let _ = crate::api::read_req(&mut tls);
                let _ = crate::api::write_resp(
                    &mut tls,
                    &text(
                        403,
                        format!("certificate {serial} is revoked by the federation\n"),
                    ),
                );
                tls.conn.send_close_notify();
                let _ = tls.flush();
                return;
            }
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
    // 原始的 TCP / UDP（一问一答）：和 http 一样交给服务型 Pod，方法是 TCP / UDP
    let mut raw: Option<&str> = None;
    let (http, ns, svc, rest) = match segs.as_slice() {
        ["v1", "call", ns, svc] => (false, *ns, *svc, String::new()),
        ["v1", "http", ns, svc] => (true, *ns, *svc, "/".to_string()),
        ["v1", "http", ns, svc, rest] => (true, *ns, *svc, format!("/{rest}")),
        ["v1", p @ ("tcp" | "udp"), ns, svc] => {
            raw = Some(if *p == "tcp" { "TCP" } else { "UDP" });
            (true, *ns, *svc, String::new())
        }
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
        if !has_backends(&s, sv) {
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
            let hr = match raw {
                Some(m) => HttpReq {
                    method: m.to_string(),
                    url: format!(
                        "{}://{svc}.{ns}.svc.cluster.local:80",
                        m.to_ascii_lowercase()
                    ),
                    body: req.body.clone(),
                },
                None => HttpReq {
                    method: req.method.clone(),
                    url: format!("http://{svc}.{ns}.svc.cluster.local{full}"),
                    body: req.body.clone(),
                },
            };
            // 指定了 Pod（`<Pod>.<集群>.<svc>.<ns>.svc.clusterset.local`）：只给那个端点
            let target_host = req.header("x-ak-target-host").map(str::to_string);
            let ep = match &target_host {
                Some(h) => match named_endpoint(&s, ns, svc, h) {
                    Some(e) => Some(e),
                    None => {
                        return text(
                            503,
                            format!("no running endpoint pod {h} for {ns}/{svc} in cluster {me}\n"),
                        )
                    }
                },
                None => crate::netsvc::pick_endpoint(&mut s, ns, svc).map(|e| (e.0, e.1, e.3)),
            };
            if let Some((pod, ep_node, ep_port)) = ep {
                // TCP / UDP 发到端点 Pod 自己的端口（targetPort）
                let hr = if raw.is_some() {
                    HttpReq {
                        url: crate::netsvc::with_port(&hr.url, ep_port),
                        ..hr.clone()
                    }
                } else {
                    hr.clone()
                };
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
        assert_eq!(parse_name("a.b.c.d.e.svc.clusterset.local"), None);
        let e = |c: &str, ready: bool| Exporter::new(c, &format!("{c}:1"), ready);
        let exps = vec![e("m1", true), e("m2", false), e("m3", true)];
        let rr = Selection::RoundRobin;
        let me = |c| Some((c, "", ""));
        // 本集群导出了、有后端：走本地
        assert_eq!(pick(me("m1"), true, &exps, rr, "t1"), (true, vec![]));
        // 本集群导出了但没有后端：走远端，Ready 的在前，没 Ready 的备用
        let (local, r) = pick(me("m1"), false, &exps, rr, "t1");
        assert!(!local);
        assert_eq!(r.len(), 2);
        assert_eq!(r[0].cluster, "m3");
        // 两个 Ready 的远端轮流
        let (_, a) = pick(me("m2"), false, &exps, rr, "t1");
        let (_, b) = pick(me("m2"), false, &exps, rr, "t1");
        assert_ne!(a[0].cluster, b[0].cluster);
        assert!(pick(None, true, &[], rr, "t1").1.is_empty());
    }

    #[test]
    fn directed_names() {
        let t = parse_target("web-0.m1.web.default.svc.clusterset.local").unwrap();
        assert_eq!(
            (
                t.ns.as_str(),
                t.svc.as_str(),
                t.cluster.as_deref(),
                t.host.as_deref()
            ),
            ("default", "web", Some("m1"), Some("web-0"))
        );
        let t = parse_target("m2.web.default.svc.clusterset.local.").unwrap();
        assert_eq!((t.cluster.as_deref(), t.host), (Some("m2"), None));
        assert_eq!(
            parse_name("m2.web.default.svc.clusterset.local"),
            Some(("default".into(), "web".into()))
        );
        assert!(parse_target("a.b.c.d.e.svc.clusterset.local").is_none());
        assert!(parse_target("..web.default.svc.clusterset.local").is_none());
        assert_eq!(
            url_host("http://web-0.m1.web.default.svc.clusterset.local:8080/x"),
            "web-0.m1.web.default.svc.clusterset.local"
        );
        assert_eq!(url_host("http://10.96.255.250/"), "10.96.255.250");
    }

    #[test]
    fn weighted_topology_and_latency_selection() {
        let mk = |c: &str, w: u64, region: &str, zone: &str| {
            let mut e = Exporter::new(c, &format!("{c}:1"), true);
            e.weight = w;
            e.region = region.into();
            e.zone = zone.into();
            e
        };
        let exps = vec![
            mk("a", 3, "ap", "ap-a"),
            mk("b", 1, "ap", "ap-b"),
            mk("c", 1, "eu", "eu-a"),
        ];
        // 按权重 3:1（调用方 c 自己没后端）
        let mut n = BTreeMap::new();
        for _ in 0..8 {
            let (_, r) = pick(
                Some(("c", "eu", "eu-a")),
                false,
                &exps,
                Selection::Weighted,
                "w1",
            );
            *n.entry(r[0].cluster.clone()).or_insert(0) += 1;
            assert_eq!(r.len(), 2);
        }
        assert_eq!(n.get("a"), Some(&6));
        assert_eq!(n.get("b"), Some(&2));
        // 本集群也按权重分：c 有后端、权重 1，5 次里 1 次本地
        let locals = (0..5)
            .filter(|_| {
                pick(
                    Some(("c", "eu", "eu-a")),
                    true,
                    &exps,
                    Selection::Weighted,
                    "w2",
                )
                .0
            })
            .count();
        assert_eq!(locals, 1);
        // 拓扑：b 的调用方（ap-b，没有后端）→ 同 region 的 a；c 的调用方 → 没有同 region 的，a / b 轮流
        let (_, r) = pick(
            Some(("b", "ap", "ap-b")),
            false,
            &exps,
            Selection::Topology,
            "t",
        );
        assert_eq!(r[0].cluster, "a");
        let (_, r) = pick(
            Some(("x", "ap", "ap-a")),
            false,
            &exps,
            Selection::Topology,
            "t",
        );
        assert_eq!(r[0].cluster, "a", "same zone first");
        // 延迟：没测过的先试，测过以后最快的在前
        let lat = vec![mk("lat-a", 1, "", ""), mk("lat-b", 1, "", "")];
        let (_, r1) = pick(None, false, &lat, Selection::Latency, "l");
        record_latency(
            &r1[0].cluster,
            if r1[0].cluster == "lat-a" {
                10.0
            } else {
                900.0
            },
        );
        let (_, r2) = pick(None, false, &lat, Selection::Latency, "l");
        assert_ne!(
            r1[0].cluster, r2[0].cluster,
            "the unmeasured one is tried next"
        );
        record_latency(
            &r2[0].cluster,
            if r2[0].cluster == "lat-a" {
                10.0
            } else {
                900.0
            },
        );
        for _ in 0..3 {
            assert_eq!(
                pick(None, false, &lat, Selection::Latency, "l").1[0].cluster,
                "lat-a"
            );
        }
        assert_eq!(Selection::parse("Weighted"), Selection::Weighted);
        assert_eq!(Selection::parse(""), Selection::RoundRobin);
    }
}
