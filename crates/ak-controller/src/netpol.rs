//! `networking.k8s.io/v1` NetworkPolicy：按 Pod 标签、命名空间、IP 段和端口放行流量，没放行的拒绝。
//!
//! 语义和 k8s 一样：一个 Pod 只要被某条带 Ingress（Egress）类型的策略选中，它的入站（出站）流量就只剩
//! 这些策略的规则放行的部分；没被任何策略选中的 Pod 不受限制。规则之间是“或”。
//!
//! 在哪里执行：
//! - Agent 之间的 `call`、发往 ClusterIP 的 `http` 请求、`services/<名>/proxy`：控制面在转发之前检查
//!   （调用方的出站 + 后端 Pod 模板标签的入站）；
//! - 服务型 Pod 在 Pod 网络上被直连：控制面把允许的来源 Pod 列表随 RUN / POLICY 下发给它所在的节点，
//!   节点按请求头 `X-AK-Source`（由发起方节点上的 agent 写，不是 Pod 程序写的）判断；
//! - Agent 的 `http` 工具直接连 IP：控制面把出站白名单（IP 段和端口）随 RUN 下发，节点连之前检查；
//!   `https://` 出站由控制面检查。
//!
//! 每个 Pod 有自己的网络命名空间以后，Pod 自己发起的连接的源地址就是 Pod 的 IP：下发给节点的来源白名单
//! 每项带上那个 Pod 的地址（`命名空间/Pod 名@IPv4@IPv6`），节点按连接的对端地址判断，不再只信
//! `X-AK-Source` / `AK-SOURCE`；`ipBlock` 下发成 `net:网段`，按对端地址匹配（集群外的客户端也能被
//! `ipBlock` 放行，比如 `externalTrafficPolicy: Local` 的 LoadBalancer 保留下来的客户端地址）。
//! `ipBlock` 可以是 IPv6 的网段（双栈的 Pod 地址 `fd00:10:244:k::h` 由它的 IPv4 地址推出来）。
//!
//! 和 k8s 的区别：集群 DNS 查询总是放行（相当于默认放行 kube-dns）；集群外经 `services/proxy` 进来的
//! 请求只有规则不限来源、或者 `ipBlock` 包含 0.0.0.0/0 时才放行。
//!
//! 协议：`ports[].protocol` 是 TCP（默认）、UDP 或 SCTP，规则只放行写了的协议（不写 ports 的规则放行所有协议）。
//! HTTP、`call`、原始 TCP 按 TCP 检查；Agent 的 `udp` 工具、UDP 的节点端口 / LoadBalancer 端口、
//! 发往 UDP Service 的数据报按 UDP 检查；akd 的节点上没有 SCTP，写了 SCTP 的端口规则不放行别的流量。
//! 下发给节点的出站白名单每项带上协议（`网段:端口/udp`，见 `ak_proto::policy`）。
use crate::json::{self, Json, Obj};
use crate::state::{Meta, State, Task};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Selector {
    pub labels: Vec<(String, String)>,
    /// (键, In/NotIn/Exists/DoesNotExist, 值)
    pub exprs: Vec<(String, String, Vec<String>)>,
}

impl Selector {
    pub fn parse(j: &Json) -> Result<Selector, String> {
        let labels = crate::k8s::labels_of(j.get("matchLabels"));
        let mut exprs = Vec::new();
        for e in j.get("matchExpressions").and_then(Json::arr).unwrap_or(&[]) {
            let key = e
                .get("key")
                .and_then(Json::str)
                .ok_or("matchExpressions[].key is required")?;
            let op = e.get("operator").and_then(Json::str).unwrap_or("In");
            if !matches!(op, "In" | "NotIn" | "Exists" | "DoesNotExist") {
                return Err(format!("unknown selector operator {op}"));
            }
            let values = e
                .get("values")
                .and_then(Json::arr)
                .unwrap_or(&[])
                .iter()
                .filter_map(|v| v.str().map(String::from))
                .collect();
            exprs.push((key.to_string(), op.to_string(), values));
        }
        Ok(Selector { labels, exprs })
    }
    pub fn matches(&self, l: &[(String, String)]) -> bool {
        let get = |k: &str| l.iter().find(|(x, _)| x == k).map(|(_, v)| v.as_str());
        self.labels.iter().all(|(k, v)| get(k) == Some(v.as_str()))
            && self.exprs.iter().all(|(k, op, vals)| match op.as_str() {
                "In" => get(k).is_some_and(|v| vals.iter().any(|x| x == v)),
                "NotIn" => get(k).is_none_or(|v| !vals.iter().any(|x| x == v)),
                "Exists" => get(k).is_some(),
                _ => get(k).is_none(),
            })
    }
    pub fn json(&self) -> String {
        let mut o = Obj::new().raw("matchLabels", &crate::k8s::labels_json(&self.labels));
        if !self.exprs.is_empty() {
            o = o.raw(
                "matchExpressions",
                &json::arr(self.exprs.iter().map(|(k, op, v)| {
                    Obj::new()
                        .s("key", k)
                        .s("operator", op)
                        .raw("values", &json::str_arr(v))
                        .finish()
                })),
            );
        }
        o.finish()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Peer {
    Pods {
        pods: Option<Selector>,
        namespaces: Option<Selector>,
    },
    IpBlock {
        cidr: (u32, u8),
        except: Vec<(u32, u8)>,
    },
    /// IPv6 的 `ipBlock`
    IpBlock6 {
        cidr: ([u8; 16], u8),
        except: Vec<([u8; 16], u8)>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct PortSpec {
    pub port: Option<u16>,
    pub end: Option<u16>,
    /// `protocol`：TCP（默认）、UDP、SCTP
    pub proto: &'static str,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Rule {
    /// None：不限对端
    pub peers: Option<Vec<Peer>>,
    /// 空：不限端口
    pub ports: Vec<PortSpec>,
}

#[derive(Debug, Clone)]
pub struct NetworkPolicy {
    pub meta: Meta,
    pub created: u64,
    pub pods: Selector,
    pub ingress_type: bool,
    pub egress_type: bool,
    pub ingress: Vec<Rule>,
    pub egress: Vec<Rule>,
    /// 原样保存的 spec（GET 时返回）
    pub spec: String,
}

pub fn parse_cidr(s: &str) -> Result<(u32, u8), String> {
    let (ip, len) = s
        .split_once('/')
        .ok_or_else(|| format!("invalid CIDR {s:?}"))?;
    let a =
        ak_proto::dns::parse_ipv4(ip).ok_or_else(|| format!("invalid CIDR {s:?} (only IPv4)"))?;
    let len: u8 = len
        .parse()
        .ok()
        .filter(|l| *l <= 32)
        .ok_or_else(|| format!("invalid CIDR {s:?}"))?;
    Ok((u32::from_be_bytes(a), len))
}

pub fn in_cidr(ip: u32, (net, len): (u32, u8)) -> bool {
    let mask = if len == 0 { 0 } else { u32::MAX << (32 - len) };
    ip & mask == net & mask
}

fn parse_rules(j: Option<&Json>, peer_key: &str) -> Result<Vec<Rule>, String> {
    let mut out = Vec::new();
    for r in j.and_then(Json::arr).unwrap_or(&[]) {
        let peers = match r.get(peer_key).and_then(Json::arr) {
            None => None,
            Some(list) if list.is_empty() => None,
            Some(list) => {
                let mut v = Vec::new();
                for p in list {
                    if let Some(b) = p.get("ipBlock") {
                        let text = b
                            .get("cidr")
                            .and_then(Json::str)
                            .ok_or("ipBlock.cidr is required")?;
                        if text.contains(':') {
                            // IPv6 的网段
                            let c6 = |t: &str| {
                                ak_proto::ipv6::parse_cidr6(t)
                                    .ok_or_else(|| format!("invalid CIDR {t:?}"))
                            };
                            let cidr = c6(text)?;
                            let mut except = Vec::new();
                            for e in b.get("except").and_then(Json::arr).unwrap_or(&[]) {
                                except.push(c6(e.str().unwrap_or(""))?);
                            }
                            v.push(Peer::IpBlock6 { cidr, except });
                            continue;
                        }
                        let cidr = parse_cidr(text)?;
                        let mut except = Vec::new();
                        for e in b.get("except").and_then(Json::arr).unwrap_or(&[]) {
                            except.push(parse_cidr(e.str().unwrap_or(""))?);
                        }
                        v.push(Peer::IpBlock { cidr, except });
                    } else {
                        let pods = p.get("podSelector").map(Selector::parse).transpose()?;
                        let namespaces = p
                            .get("namespaceSelector")
                            .map(Selector::parse)
                            .transpose()?;
                        if pods.is_none() && namespaces.is_none() {
                            return Err(format!(
                                "{peer_key}[] needs podSelector, namespaceSelector or ipBlock"
                            ));
                        }
                        v.push(Peer::Pods { pods, namespaces });
                    }
                }
                Some(v)
            }
        };
        let mut ports = Vec::new();
        for p in r.get("ports").and_then(Json::arr).unwrap_or(&[]) {
            let proto = match p.get("protocol").and_then(Json::str) {
                None | Some("TCP") => "TCP",
                Some("UDP") => "UDP",
                Some("SCTP") => "SCTP",
                Some(o) => {
                    return Err(format!(
                        "ports[].protocol: Unsupported value: {o:?}: supported values: \"SCTP\", \"TCP\", \"UDP\""
                    ))
                }
            };
            let port = match p.get("port") {
                Some(Json::Num(_)) => p.get("port").and_then(Json::u64).map(|x| x as u16),
                Some(Json::Str(s)) => Some(
                    s.parse::<u16>()
                        .map_err(|_| format!("named port {s:?} is not supported"))?,
                ),
                _ => None,
            };
            let end = p.get("endPort").and_then(Json::u64).map(|x| x as u16);
            if let Some(e) = end {
                match port {
                    None => {
                        return Err(
                            "ports[].endPort: Required value: may not be specified when `port` is not specified"
                                .into(),
                        )
                    }
                    Some(a) if e < a => {
                        return Err(format!(
                            "ports[].endPort: Invalid value: {e}: must be greater than or equal to `port`"
                        ))
                    }
                    _ => {}
                }
            }
            ports.push(PortSpec { port, end, proto });
        }
        out.push(Rule { peers, ports });
    }
    Ok(out)
}

impl NetworkPolicy {
    pub fn parse(meta: Meta, j: &Json, now: u64) -> Result<NetworkPolicy, String> {
        let spec = j.get("spec").ok_or("spec is required")?;
        let pods = Selector::parse(
            spec.get("podSelector")
                .ok_or("spec.podSelector is required")?,
        )?;
        let ingress = parse_rules(spec.get("ingress"), "from")?;
        let egress = parse_rules(spec.get("egress"), "to")?;
        let types: Vec<String> = spec
            .get("policyTypes")
            .and_then(Json::arr)
            .map(|a| a.iter().filter_map(|t| t.str().map(String::from)).collect())
            .unwrap_or_default();
        for t in &types {
            if t != "Ingress" && t != "Egress" {
                return Err(format!("unknown policyType {t}"));
            }
        }
        // 不写 policyTypes：总是有 Ingress，有 egress 规则时也有 Egress（和 k8s 一样）
        let (ingress_type, egress_type) = if types.is_empty() {
            (true, spec.get("egress").is_some())
        } else {
            (
                types.iter().any(|t| t == "Ingress"),
                types.iter().any(|t| t == "Egress"),
            )
        };
        Ok(NetworkPolicy {
            meta,
            created: now,
            pods,
            ingress_type,
            egress_type,
            ingress,
            egress,
            spec: spec.to_string(),
        })
    }
    pub fn to_json(&self) -> String {
        let mut spec = Json::parse(&self.spec).unwrap_or(Json::Obj(vec![]));
        spec.set(
            "podSelector",
            Json::parse(&self.pods.json()).unwrap_or(Json::Null),
        );
        let mut types = Vec::new();
        if self.ingress_type {
            types.push("Ingress".to_string());
        }
        if self.egress_type {
            types.push("Egress".to_string());
        }
        spec.set(
            "policyTypes",
            Json::Arr(types.into_iter().map(Json::Str).collect()),
        );
        Obj::new()
            .s("apiVersion", "networking.k8s.io/v1")
            .s("kind", "NetworkPolicy")
            .raw("metadata", &crate::k8s::meta_json(&self.meta, self.created))
            .raw("spec", &spec.to_string())
            .finish()
    }
}

/// 流量的一端。
#[derive(Debug, Clone)]
pub struct End {
    pub ns: String,
    pub labels: Vec<(String, String)>,
    pub ip: Option<u32>,
    /// 是不是集群里的 Pod（集群外的客户端为 false）
    pub pod: bool,
}

impl End {
    pub fn of_task(t: &Task) -> End {
        End {
            ns: t.meta.namespace.clone(),
            labels: t.meta.labels.clone(),
            ip: t
                .pod_ip
                .as_deref()
                .or(t.host_ip.as_deref())
                .and_then(ak_proto::dns::parse_ipv4)
                .map(u32::from_be_bytes),
            pod: true,
        }
    }
    pub fn outside() -> End {
        End {
            ns: String::new(),
            labels: vec![],
            ip: None,
            pod: false,
        }
    }
}

/// 命名空间的标签（`namespaceSelector` 用）：State 里登记的标签，没登记时只有 `kubernetes.io/metadata.name`。
/// 策略检查的调用链里拿不到 State，所以控制面在命名空间变化时把标签同步到这里（`sync_ns_labels`）。
static NS_LABELS: std::sync::Mutex<BTreeMap<String, Vec<(String, String)>>> =
    std::sync::Mutex::new(BTreeMap::new());

pub fn sync_ns_labels(s: &State) {
    // dry run 的副本不碰进程里的这份
    if crate::dryrun::active() {
        return;
    }
    let m: BTreeMap<String, Vec<(String, String)>> = s
        .namespaces
        .keys()
        .map(|n| (n.clone(), crate::k8s_api::ns_labels(s, n)))
        .collect();
    *NS_LABELS.lock().unwrap() = m;
}

fn ns_labels(ns: &str) -> Vec<(String, String)> {
    NS_LABELS
        .lock()
        .unwrap()
        .get(ns)
        .cloned()
        .unwrap_or_else(|| vec![("kubernetes.io/metadata.name".into(), ns.into())])
}

/// 一端的 IPv6 地址：内核 Pod 网络上的 Pod 由它的 IPv4 地址推出来。
fn ip6_of(e: &End) -> Option<[u8; 16]> {
    e.ip.and_then(|v| ak_proto::ipv6::pod6_of_v4(v.to_be_bytes()))
}

fn peer_matches(p: &Peer, policy_ns: &str, other: &End) -> bool {
    match p {
        Peer::IpBlock6 { cidr, except } => match ip6_of(other) {
            Some(ip) => {
                ak_proto::ipv6::in_cidr6(&ip, *cidr)
                    && !except.iter().any(|e| ak_proto::ipv6::in_cidr6(&ip, *e))
            }
            // 集群外的客户端：只有 ::/0 放行
            None => other.ip.is_none() && !other.pod && cidr.1 == 0 && except.is_empty(),
        },
        Peer::IpBlock { cidr, except } => match other.ip {
            Some(ip) => in_cidr(ip, *cidr) && !except.iter().any(|e| in_cidr(ip, *e)),
            // 集群外的客户端：只有 0.0.0.0/0 放行
            None => !other.pod && cidr.1 == 0 && except.is_empty(),
        },
        Peer::Pods { pods, namespaces } => {
            if !other.pod {
                return false;
            }
            let ns_ok = match namespaces {
                Some(sel) => sel.matches(&ns_labels(&other.ns)),
                None => other.ns == policy_ns,
            };
            ns_ok && pods.as_ref().is_none_or(|sel| sel.matches(&other.labels))
        }
    }
}

fn port_matches(ports: &[PortSpec], port: u16, proto: &str) -> bool {
    ports.is_empty()
        || ports.iter().any(|p| {
            p.proto == proto
                && match (p.port, p.end) {
                    (None, _) => true,
                    (Some(a), Some(b)) => (a..=b).contains(&port),
                    (Some(a), None) => a == port,
                }
        })
}

/// `pod` 这一端在这个方向上受不受策略约束；受约束时返回选中它的策略。
fn selecting<'a>(s: &'a State, pod: &End, ingress: bool) -> Vec<&'a NetworkPolicy> {
    if !pod.pod {
        return vec![];
    }
    s.netpols
        .values()
        .filter(|p| {
            p.meta.namespace == pod.ns
                && (if ingress {
                    p.ingress_type
                } else {
                    p.egress_type
                })
                && p.pods.matches(&pod.labels)
        })
        .collect()
}

/// `dst` 的入站是否放行来自 `src` 的、到 TCP `port` 的流量。
pub fn ingress_allowed(s: &State, src: &End, dst: &End, port: u16) -> bool {
    ingress_allowed_p(s, src, dst, port, "TCP")
}

/// 同上，协议是 `proto`（TCP / UDP / SCTP）。
pub fn ingress_allowed_p(s: &State, src: &End, dst: &End, port: u16, proto: &str) -> bool {
    let pols = selecting(s, dst, true);
    pols.is_empty()
        || pols.iter().any(|p| {
            p.ingress.iter().any(|r| {
                port_matches(&r.ports, port, proto)
                    && r.peers
                        .as_ref()
                        .is_none_or(|ps| ps.iter().any(|x| peer_matches(x, &p.meta.namespace, src)))
            })
        })
}

/// `src` 的出站是否放行到 `dst` 的 TCP `port`。
pub fn egress_allowed(s: &State, src: &End, dst: &End, port: u16) -> bool {
    egress_allowed_p(s, src, dst, port, "TCP")
}

/// 同上，协议是 `proto`。
pub fn egress_allowed_p(s: &State, src: &End, dst: &End, port: u16, proto: &str) -> bool {
    let pols = selecting(s, src, false);
    pols.is_empty()
        || pols.iter().any(|p| {
            p.egress.iter().any(|r| {
                port_matches(&r.ports, port, proto)
                    && r.peers
                        .as_ref()
                        .is_none_or(|ps| ps.iter().any(|x| peer_matches(x, &p.meta.namespace, dst)))
            })
        })
}

pub fn check(s: &State, src: &End, dst: &End, port: u16) -> Result<(), String> {
    check_p(s, src, dst, port, "TCP")
}

/// 带协议的检查（UDP 的出错信息写上 `/UDP`）。
pub fn check_p(s: &State, src: &End, dst: &End, port: u16, proto: &str) -> Result<(), String> {
    let what = if proto == "TCP" {
        port.to_string()
    } else {
        format!("{port}/{proto}")
    };
    if !egress_allowed_p(s, src, dst, port, proto) {
        return Err(format!("egress to port {what} denied by NetworkPolicy"));
    }
    if !ingress_allowed_p(s, src, dst, port, proto) {
        return Err(format!("ingress on port {what} denied by NetworkPolicy"));
    }
    Ok(())
}

/// Service 的后端在策略看来是什么：后端 Deployment 模板的标签。
fn backend_end(s: &State, ns: &str, svc: &str) -> Option<End> {
    let sv = s.services.get(&(ns.to_string(), svc.to_string()))?;
    let b = crate::k8s::service_backends(s, sv).into_iter().next()?;
    let d = s.deployments.get(&(ns.to_string(), b))?;
    Some(End {
        ns: ns.into(),
        labels: d.template.labels.clone(),
        ip: None,
        pod: true,
    })
}

/// 策略里的端口是 Pod 的端口（Service 的 targetPort），不是 Service 的端口。
fn service_port(s: &State, ns: &str, svc: &str) -> u16 {
    service_port_p(s, ns, svc, "TCP")
}

/// 这个协议的第一个 Service 端口的 targetPort（没有这个协议的端口时用第一个端口）。
fn service_port_p(s: &State, ns: &str, svc: &str, proto: &str) -> u16 {
    let v = s.services.get(&(ns.to_string(), svc.to_string()));
    v.and_then(|v| v.ports.iter().find(|p| p.protocol == proto))
        .or_else(|| v.and_then(|v| v.ports.first()))
        .map(|p| p.target as u16)
        .unwrap_or(80)
}

/// 任务 `caller` 调用 Service（`call` 或 ClusterIP 上的 `http`）。
pub fn check_service(s: &State, caller: u64, ns: &str, svc: &str) -> Result<(), String> {
    check_service_p(s, caller, ns, svc, "TCP")
}

/// 同上，协议是 `proto`（发往 UDP Service 的数据报是 UDP）。
pub fn check_service_p(
    s: &State,
    caller: u64,
    ns: &str,
    svc: &str,
    proto: &str,
) -> Result<(), String> {
    let Some(src) = s.tasks.get(&caller).map(End::of_task) else {
        return Ok(());
    };
    let Some(dst) = backend_end(s, ns, svc) else {
        return Ok(());
    };
    check_p(s, &src, &dst, service_port_p(s, ns, svc, proto), proto)
        .map_err(|e| format!("service {ns}/{svc}: {e}"))
}

/// 经 ClusterIP 连到 kube-proxy 选好的端点 Pod：按那个 Pod 自己的标签判断（Service 直接选中的单独 Pod，
/// 比如自己监听端口的镜像 Pod，没有 Deployment 模板可看）。
pub fn check_endpoint(s: &State, caller: u64, pod: u64, port: u16) -> Result<(), String> {
    check_endpoint_p(s, caller, pod, port, "TCP")
}

pub fn check_endpoint_p(
    s: &State,
    caller: u64,
    pod: u64,
    port: u16,
    proto: &str,
) -> Result<(), String> {
    let (Some(src), Some(dst)) = (
        s.tasks.get(&caller).map(End::of_task),
        s.tasks.get(&pod).map(End::of_task),
    ) else {
        return Ok(());
    };
    check_p(s, &src, &dst, port, proto)
}

/// 别的成员集群经联邦网关调用这个 Service（多集群服务，见 `mcs.rs`）：调用方是对方集群里同名命名空间
/// （命名空间相同性，KEP-1645）中带这些标签的 Pod，身份由对方网关的证书担保。只检查这边的入站策略。
pub fn check_service_from(s: &State, src: &End, ns: &str, svc: &str) -> Result<(), String> {
    let Some(dst) = backend_end(s, ns, svc) else {
        return Ok(());
    };
    let port = service_port(s, ns, svc);
    if !ingress_allowed(s, src, &dst, port) {
        return Err(format!(
            "service {ns}/{svc}: ingress on port {port} denied by NetworkPolicy"
        ));
    }
    Ok(())
}

/// 集群外的客户端经 `services/proxy` 访问。
pub fn check_proxy(s: &State, ns: &str, svc: &str) -> Result<(), String> {
    check_proxy_p(s, ns, svc, "TCP")
}

/// 同上，协议是 `proto`（UDP 的节点端口、LoadBalancer 端口）。
pub fn check_proxy_p(s: &State, ns: &str, svc: &str, proto: &str) -> Result<(), String> {
    let Some(dst) = backend_end(s, ns, svc) else {
        return Ok(());
    };
    check_p(
        s,
        &End::outside(),
        &dst,
        service_port_p(s, ns, svc, proto),
        proto,
    )
    .map_err(|e| format!("service {ns}/{svc}: {e}"))
}

/// 服务型 Pod 允许的来源（`命名空间/Pod 名`）；不受入站策略约束时是 None。
pub fn allow_list(s: &State, server: &Task) -> Option<Vec<String>> {
    let dst = End::of_task(server);
    if selecting(s, &dst, true).is_empty() {
        return None;
    }
    let port = server.spec.ports.first().copied().unwrap_or(80);
    // 服务型 Pod 的第一个端口的协议
    let proto = if server.spec.port_proto(port) == "udp" {
        "UDP"
    } else {
        "TCP"
    };
    let mut v: Vec<String> = s
        .tasks
        .values()
        .filter(|t| !t.phase.finished() && t.id != server.id)
        .filter(|t| {
            let src = End::of_task(t);
            // 按名字列出的只是 podSelector / namespaceSelector 选中的 Pod；`ipBlock` 按连接的源地址判断
            // （下面的 `net:` 项），和 Kubernetes 一样：双栈的 Pod 从 IPv4 地址连过来时只有 IPv4 的 ipBlock 算数
            let by_name = End {
                ip: None,
                ..src.clone()
            };
            ingress_allowed_p(s, &by_name, &dst, port, proto)
                && egress_allowed_p(s, &src, &dst, port, proto)
        })
        .map(|t| {
            // 带上 Pod 的地址：节点按连接的对端地址认出它（Pod 有自己的网络命名空间，源地址就是它的）
            let mut e = format!("{}/{}", t.meta.namespace, t.meta.name);
            if let Some(ip) = &t.pod_ip {
                e.push('@');
                e.push_str(ip);
                if let Some(v6) = crate::dualstack::pod_ip6(t) {
                    e.push('@');
                    e.push_str(&v6);
                }
            }
            e
        })
        .collect();
    // ipBlock：按对端地址放行的网段（集群外的客户端）
    for p in selecting(s, &dst, true) {
        for r in p
            .ingress
            .iter()
            .filter(|r| port_matches(&r.ports, port, proto))
        {
            for peer in r.peers.iter().flatten() {
                match peer {
                    Peer::IpBlock { cidr, except } => {
                        let ip = |x: u32| {
                            let b = x.to_be_bytes();
                            format!("{}.{}.{}.{}", b[0], b[1], b[2], b[3])
                        };
                        let mut e = format!("net:{}/{}", ip(cidr.0), cidr.1);
                        for x in except {
                            e.push_str(&format!("!{}/{}", ip(x.0), x.1));
                        }
                        v.push(e);
                    }
                    Peer::IpBlock6 { cidr, except } => {
                        let mut e =
                            format!("net:[{}/{}", ak_proto::ipv6::fmt_ipv6(&cidr.0), cidr.1);
                        for x in except {
                            e.push_str(&format!("!{}/{}", ak_proto::ipv6::fmt_ipv6(&x.0), x.1));
                        }
                        e.push(']');
                        v.push(e);
                    }
                    Peer::Pods { .. } => {}
                }
            }
        }
    }
    v.sort();
    v.dedup();
    Some(v)
}

/// 集群外的客户端从地址 `ip` 访问 Service（`externalTrafficPolicy: Local` 的 LoadBalancer 保留了客户端地址）：
/// `ipBlock` 按这个地址判断。
pub fn check_from_outside(s: &State, ns: &str, svc: &str, ip: Option<u32>) -> Result<(), String> {
    check_from_outside_p(s, ns, svc, ip, "TCP")
}

/// 同上，协议是 `proto`。
pub fn check_from_outside_p(
    s: &State,
    ns: &str,
    svc: &str,
    ip: Option<u32>,
    proto: &str,
) -> Result<(), String> {
    let Some(dst) = backend_end(s, ns, svc).or_else(|| {
        // 后端只有服务型 Pod（没有 Deployment）：按选中的第一个 Pod 的标签
        let sv = s.services.get(&(ns.to_string(), svc.to_string()))?;
        s.tasks
            .values()
            .find(|t| t.meta.namespace == ns && crate::netsvc::selected(sv, t))
            .map(End::of_task)
    }) else {
        return Ok(());
    };
    let src = End {
        ns: String::new(),
        labels: vec![],
        ip,
        pod: false,
    };
    let port = service_port_p(s, ns, svc, proto);
    if !ingress_allowed_p(s, &src, &dst, port, proto) {
        return Err(format!(
            "service {ns}/{svc}: ingress on port {port} denied by NetworkPolicy"
        ));
    }
    Ok(())
}

/// 节点自己处理节点端口时用（nodeports.rs）：集群外的客户端访问 Service 时 NetworkPolicy 的结论，
/// 和 [`check_from_outside_p`] 一样的后端、端口和协议。`None` 是不管客户端地址都放行；`Some(网段)` 是只有
/// 客户端地址落在这些 `ipBlock` 里才放行（写法和 [`allow_list`] 的 `net:` 项一样，空的就是都不放行）。
pub fn outside_rules(s: &State, ns: &str, svc: &str, proto: &str) -> Option<Vec<String>> {
    if check_from_outside_p(s, ns, svc, None, proto).is_ok() {
        return None;
    }
    let dst = backend_end(s, ns, svc).or_else(|| {
        let sv = s.services.get(&(ns.to_string(), svc.to_string()))?;
        s.tasks
            .values()
            .find(|t| t.meta.namespace == ns && crate::netsvc::selected(sv, t))
            .map(End::of_task)
    })?;
    let port = service_port_p(s, ns, svc, proto);
    let mut v = Vec::new();
    for p in selecting(s, &dst, true) {
        for r in p
            .ingress
            .iter()
            .filter(|r| port_matches(&r.ports, port, proto))
        {
            for peer in r.peers.iter().flatten() {
                if let Peer::IpBlock { cidr, except } = peer {
                    let ip = |x: u32| {
                        let b = x.to_be_bytes();
                        format!("{}.{}.{}.{}", b[0], b[1], b[2], b[3])
                    };
                    let mut e = format!("net:{}/{}", ip(cidr.0), cidr.1);
                    for x in except {
                        e.push_str(&format!("!{}/{}", ip(x.0), x.1));
                    }
                    v.push(e);
                }
            }
        }
    }
    v.sort();
    v.dedup();
    Some(v)
}

/// 任务直连 IP 时的出站白名单，写成 `网段[!例外…]:端口`（端口 `*` 表示不限，`a-b` 是范围）；不受出站策略约束时是 None。
pub fn egress_list(s: &State, t: &Task) -> Option<Vec<String>> {
    let src = End::of_task(t);
    let pols = selecting(s, &src, false);
    if pols.is_empty() {
        return None;
    }
    let ip = |v: u32| {
        let b = v.to_be_bytes();
        format!("{}.{}.{}.{}", b[0], b[1], b[2], b[3])
    };
    let mut out = Vec::new();
    for p in pols {
        for r in &p.egress {
            let ports: Vec<String> = if r.ports.is_empty() {
                vec!["*".into()]
            } else {
                // 端口规则带上协议（`/tcp`、`/udp`、`/sctp`）；不写 ports 的规则不限协议
                r.ports
                    .iter()
                    .map(|x| {
                        let p = match (x.port, x.end) {
                            (None, _) => "*".to_string(),
                            (Some(a), Some(b)) => format!("{a}-{b}"),
                            (Some(a), None) => a.to_string(),
                        };
                        format!("{p}/{}", x.proto.to_ascii_lowercase())
                    })
                    .collect()
            };
            let nets: Vec<String> = match &r.peers {
                None => vec!["0.0.0.0/0".into(), "[::/0]".into()],
                Some(peers) => peers
                    .iter()
                    .flat_map(|peer| match peer {
                        Peer::IpBlock { cidr, except } => {
                            let mut e = format!("{}/{}", ip(cidr.0), cidr.1);
                            for x in except {
                                e.push_str(&format!("!{}/{}", ip(x.0), x.1));
                            }
                            vec![e]
                        }
                        // IPv6：网段写在方括号里（ak_proto::policy::entry_allows6）
                        Peer::IpBlock6 { cidr, except } => {
                            let mut e =
                                format!("[{}/{}", ak_proto::ipv6::fmt_ipv6(&cidr.0), cidr.1);
                            for x in except {
                                e.push_str(&format!("!{}/{}", ak_proto::ipv6::fmt_ipv6(&x.0), x.1));
                            }
                            e.push(']');
                            vec![e]
                        }
                        // Pod 对端：它们现在的地址（IPv4 和 IPv6）
                        Peer::Pods { .. } => {
                            s.tasks
                                .values()
                                .filter(|o| {
                                    !o.phase.finished()
                                        && peer_matches(peer, &p.meta.namespace, &End::of_task(o))
                                })
                                .flat_map(|o| {
                                    let e = End::of_task(o);
                                    e.ip.map(|a| format!("{}/32", ip(a)))
                                        .into_iter()
                                        .chain(ip6_of(&e).map(|a| {
                                            format!("[{}/128]", ak_proto::ipv6::fmt_ipv6(&a))
                                        }))
                                        .collect::<Vec<_>>()
                                })
                                .collect()
                        }
                    })
                    .collect(),
            };
            for n in &nets {
                for pt in &ports {
                    out.push(format!("{n}:{pt}"));
                }
            }
        }
    }
    out.sort();
    out.dedup();
    Some(out)
}

/// 节点上检查出站白名单（实现在 `ak_proto::policy`，节点和控制面共用）。
pub fn egress_entry_allows(entry: &str, ip: u32, port: u16) -> bool {
    ak_proto::policy::entry_allows(entry, ip, port)
}

/// 策略或 Pod 变了：给正在服务的 Pod 所在节点重发允许的来源（只在变了的时候发）。
pub fn refresh(s: &mut State) {
    let serving: Vec<u64> = s
        .tasks
        .values()
        .filter(|t| !t.spec.ports.is_empty() && t.phase == crate::state::Phase::Running)
        .map(|t| t.id)
        .collect();
    for id in serving {
        let t = &s.tasks[&id];
        let allow = allow_list(s, t);
        let now = allow
            .as_ref()
            .map(|a| a.join(","))
            .unwrap_or_else(|| "-".into());
        if t.policy_sent.as_deref() == Some(now.as_str()) {
            continue;
        }
        let mut line = ak_proto::Line::new("POLICY").num("task", id);
        if let Some(a) = &allow {
            line = line.text("allow", &a.join(","));
        }
        let sent = t
            .node
            .as_ref()
            .and_then(|n| s.nodes.get(n))
            .is_some_and(|n| n.send(line.finish()));
        if sent {
            s.tasks.get_mut(&id).unwrap().policy_sent = Some(now);
        }
    }
}

pub fn table_row(p: &NetworkPolicy) -> (String, String) {
    let sel = if p.pods.labels.is_empty() && p.pods.exprs.is_empty() {
        "<none>".to_string()
    } else {
        p.pods
            .labels
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join(",")
    };
    let mut types = Vec::new();
    if p.ingress_type {
        types.push("Ingress");
    }
    if p.egress_type {
        types.push("Egress");
    }
    (sel, types.join(","))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(ns: &str, name: &str) -> Meta {
        Meta {
            name: name.into(),
            namespace: ns.into(),
            labels: vec![],
            owner: None,
            ..Default::default()
        }
    }
    fn end(ns: &str, l: &[(&str, &str)], ip: Option<&str>) -> End {
        End {
            ns: ns.into(),
            labels: l
                .iter()
                .map(|(a, b)| (a.to_string(), b.to_string()))
                .collect(),
            ip: ip
                .and_then(ak_proto::dns::parse_ipv4)
                .map(u32::from_be_bytes),
            pod: true,
        }
    }

    #[test]
    fn ingress_and_egress_rules() {
        let mut s = State::default();
        let np = Json::parse(
            r#"{"spec":{"podSelector":{"matchLabels":{"app":"db"}},
                "ingress":[{"from":[{"podSelector":{"matchLabels":{"role":"api"}}}],"ports":[{"port":5432}]}]}}"#,
        )
        .unwrap();
        s.netpols.insert(
            ("default".into(), "db".into()),
            NetworkPolicy::parse(meta("default", "db"), &np, 0).unwrap(),
        );
        let db = end("default", &[("app", "db")], None);
        let api = end("default", &[("role", "api")], None);
        let other = end("default", &[("role", "web")], None);
        let far = end("other", &[("role", "api")], None);
        assert!(check(&s, &api, &db, 5432).is_ok());
        assert!(check(&s, &api, &db, 80).is_err());
        assert!(check(&s, &other, &db, 5432).is_err());
        // 不写 namespaceSelector 时只认策略所在的命名空间
        assert!(check(&s, &far, &db, 5432).is_err());
        // 没被选中的 Pod 不受限制
        assert!(check(&s, &other, &api, 80).is_ok());
        assert!(check(&s, &End::outside(), &db, 5432).is_err());

        // 出站：只许连 10.0.2.0/24 的 8080 和标签 app=db 的 Pod
        let np = Json::parse(
            r#"{"spec":{"podSelector":{"matchLabels":{"role":"api"}},"policyTypes":["Egress"],
                "egress":[{"to":[{"ipBlock":{"cidr":"10.0.2.0/24","except":["10.0.2.9/32"]}}],"ports":[{"port":8080}]},
                          {"to":[{"podSelector":{"matchLabels":{"app":"db"}}}]}]}}"#,
        )
        .unwrap();
        s.netpols.insert(
            ("default".into(), "api-out".into()),
            NetworkPolicy::parse(meta("default", "api-out"), &np, 0).unwrap(),
        );
        assert!(egress_allowed(
            &s,
            &api,
            &end("x", &[], Some("10.0.2.2")),
            8080
        ));
        assert!(!egress_allowed(
            &s,
            &api,
            &end("x", &[], Some("10.0.2.9")),
            8080
        ));
        assert!(!egress_allowed(
            &s,
            &api,
            &end("x", &[], Some("10.0.2.2")),
            80
        ));
        assert!(egress_allowed(&s, &api, &db, 5432));
        assert!(egress_allowed(
            &s,
            &other,
            &end("x", &[], Some("1.1.1.1")),
            80
        ));
        let ip = |x: &str| u32::from_be_bytes(ak_proto::dns::parse_ipv4(x).unwrap());
        assert!(egress_entry_allows(
            "10.0.2.0/24!10.0.2.9/32:8080",
            ip("10.0.2.2"),
            8080
        ));
        assert!(!egress_entry_allows(
            "10.0.2.0/24!10.0.2.9/32:8080",
            ip("10.0.2.9"),
            8080
        ));
        assert!(egress_entry_allows("0.0.0.0/0:*", ip("8.8.8.8"), 1));
        assert!(egress_entry_allows(
            "10.0.0.0/8:8000-8100",
            ip("10.1.2.3"),
            8080
        ));
    }

    /// 每个 Pod 有自己的源地址以后：按名字列出的只有 podSelector 选中的 Pod，ipBlock（IPv4 和 IPv6）
    /// 下发成 `net:` 项、由节点按连接的源地址判断；双栈的 Pod 按 IPv6 的 ipBlock 选中时也不会因此在
    /// IPv4 上放行。
    #[test]
    fn allow_list_by_address_and_ipblock6() {
        let mut s = State::default();
        let pod =
            |s: &mut State, name: &str, labels: &[(&str, &str)], ip: &str, port: Option<u16>| {
                let mut m = meta("default", name);
                m.labels = labels
                    .iter()
                    .map(|(a, b)| (a.to_string(), b.to_string()))
                    .collect();
                let spec = crate::state::TaskSpec {
                    ports: port.into_iter().collect(),
                    ..Default::default()
                };
                let id = s.create_pod(m, spec).unwrap();
                let t = s.tasks.get_mut(&id).unwrap();
                t.pod_ip = Some(ip.into());
                t.phase = crate::state::Phase::Running;
                id
            };
        let srv = pod(&mut s, "db", &[("app", "db")], "10.244.2.9", Some(8080));
        pod(&mut s, "api", &[("role", "api")], "10.244.1.5", None);
        pod(&mut s, "other", &[], "10.244.1.6", None);
        let np = Json::parse(
            r#"{"spec":{"podSelector":{"matchLabels":{"app":"db"}},
                "ingress":[{"from":[{"podSelector":{"matchLabels":{"role":"api"}}},
                                    {"ipBlock":{"cidr":"fd00:10:244:1::/64","except":["fd00:10:244:1::7/128"]}},
                                    {"ipBlock":{"cidr":"192.0.2.0/24"}}]}]}}"#,
        )
        .unwrap();
        s.netpols.insert(
            ("default".into(), "db".into()),
            NetworkPolicy::parse(meta("default", "db"), &np, 0).unwrap(),
        );
        let list = allow_list(&s, &s.tasks[&srv].clone()).unwrap();
        // api 按名字（带它的 IPv4 和 IPv6 地址），other 只被 IPv6 的 ipBlock 选中：不按名字列出
        assert!(
            list.contains(&"default/api@10.244.1.5@fd00:10:244:1::5".to_string()),
            "{list:?}"
        );
        assert!(
            !list.iter().any(|e| e.starts_with("default/other")),
            "{list:?}"
        );
        assert!(
            list.contains(&"net:[fd00:10:244:1::/64!fd00:10:244:1::7/128]".to_string()),
            "{list:?}"
        );
        assert!(list.contains(&"net:192.0.2.0/24".to_string()), "{list:?}");
        // 出站：IPv6 的 ipBlock 写成方括号的项，Pod 对端带上它的 IPv6 地址
        let np = Json::parse(
            r#"{"spec":{"podSelector":{"matchLabels":{"role":"api"}},"policyTypes":["Egress"],
                "egress":[{"to":[{"ipBlock":{"cidr":"2001:db8::/32"}},{"podSelector":{"matchLabels":{"app":"db"}}}],"ports":[{"port":8080}]}]}}"#,
        )
        .unwrap();
        s.netpols.insert(
            ("default".into(), "api-out".into()),
            NetworkPolicy::parse(meta("default", "api-out"), &np, 0).unwrap(),
        );
        let api = s
            .tasks
            .values()
            .find(|t| t.meta.name == "api")
            .unwrap()
            .clone();
        let eg = egress_list(&s, &api).unwrap().join(",");
        let v6 = |x: &str| ak_proto::ipv6::parse_ipv6(x).unwrap();
        assert!(
            ak_proto::policy::allows6(&eg, &v6("2001:db8::1"), 8080),
            "{eg}"
        );
        assert!(
            ak_proto::policy::allows6(&eg, &v6("fd00:10:244:2::9"), 8080),
            "{eg}"
        );
        assert!(
            !ak_proto::policy::allows6(&eg, &v6("fd00:10:244:2::8"), 8080),
            "{eg}"
        );
        assert!(ak_proto::policy::allows(&eg, [10, 244, 2, 9], 8080), "{eg}");
        assert!(!ak_proto::policy::allows(&eg, [10, 244, 2, 9], 80), "{eg}");
        // 错误的 IPv6 网段
        let bad = Json::parse(r#"{"spec":{"podSelector":{},"ingress":[{"from":[{"ipBlock":{"cidr":"fd00::/129"}}]}]}}"#)
            .unwrap();
        assert!(NetworkPolicy::parse(meta("default", "bad"), &bad, 0).is_err());
    }
}
