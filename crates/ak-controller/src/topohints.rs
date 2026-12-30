//! 拓扑感知路由：EndpointSlice 的 `zone`、`hints` 和按调用方所在区域（节点）选端点。
//!
//! 打开的方式（和 Kubernetes 一样）：Service 的注解 `service.kubernetes.io/topology-mode: Auto`
//! （老的 `service.kubernetes.io/topology-aware-hints: auto`），或者 `spec.trafficDistribution`：
//! `PreferClose` / `PreferSameZone`（按区域）、`PreferSameNode`（按节点，`hints.forNodes`）。
//! 端点的区域是它所在节点的 `topology.kubernetes.io/zone` 标签。
//!
//! 按区域的提示：每个端点提示给它自己的区域（`hints.forZones: [{name: <区域>}]`）。保护条件
//! （Kubernetes 的 EndpointSlice 控制器也有）：有就绪节点的每个区域都至少有一个端点、每个端点的节点都有
//! 区域标签，否则不写提示（调用方照旧在所有端点里选）。`Auto` 不像 Kubernetes 那样按各区域的 CPU 比例
//! 把端点分给别的区域，只按端点自己的区域。
//!
//! 选端点（控制面替调用方做 kube-proxy 的事，见 `netsvc::pick_endpoint`）：调用方是集群里的 Pod 时，
//! 按它的节点所在的区域（或节点）只在提示给它的端点里选；一个都没有时在所有端点里选（和 kube-proxy 一样）。
//! 集群外经节点端口、LoadBalancer、`services/proxy` 进来的请求不看提示（akd 那一侧没有区域）。
use crate::json::{self, Obj};
use crate::state::State;

pub const ZONE_LABEL: &str = "topology.kubernetes.io/zone";
pub const MODE_ANNOTATION: &str = "service.kubernetes.io/topology-mode";
pub const OLD_ANNOTATION: &str = "service.kubernetes.io/topology-aware-hints";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Zone,
    Node,
}

/// `spec.trafficDistribution` 的取值。
pub fn parse_distribution(v: Option<&str>) -> Result<Option<String>, String> {
    match v {
        None | Some("") => Ok(None),
        Some(x @ ("PreferClose" | "PreferSameZone" | "PreferSameNode")) => Ok(Some(x.to_string())),
        Some(o) => Err(format!(
            "spec.trafficDistribution: Unsupported value: {o:?}: supported values: \"PreferClose\", \"PreferSameNode\", \"PreferSameZone\""
        )),
    }
}

pub fn zone_of(s: &State, node: &str) -> Option<String> {
    let n = s.nodes.get(node)?;
    crate::k8s::node_labels(n)
        .into_iter()
        .find(|(k, _)| k == ZONE_LABEL)
        .map(|(_, v)| v)
}

/// 这个 Service 想要哪种提示（不看保护条件）。
fn wanted(s: &State, svc: &crate::k8s::Service) -> Option<Mode> {
    match svc.aff.distribution.as_deref() {
        Some("PreferSameNode") => return Some(Mode::Node),
        Some(_) => return Some(Mode::Zone),
        None => {}
    }
    let key = (
        "Service".to_string(),
        svc.meta.namespace.clone(),
        svc.meta.name.clone(),
    );
    let ann = s.annotations.get(&key)?;
    let get = |k: &str| ann.iter().find(|(x, _)| x == k).map(|(_, v)| v.as_str());
    match (get(MODE_ANNOTATION), get(OLD_ANNOTATION)) {
        (Some("Auto"), _) | (_, Some("auto" | "Auto")) => Some(Mode::Zone),
        _ => None,
    }
}

/// 端点 (Pod, 节点, 地址, 端口) 的列表上，这个 Service 实际写不写提示。
pub fn active(
    s: &State,
    svc: &crate::k8s::Service,
    eps: &[(u64, String, String, u16)],
) -> Option<Mode> {
    let mode = wanted(s, svc)?;
    if mode == Mode::Node || eps.is_empty() {
        return Some(mode).filter(|_| !eps.is_empty());
    }
    // 保护条件：每个端点有区域，有就绪节点的区域都有端点
    let mut have = Vec::new();
    for e in eps {
        have.push(zone_of(s, &e.1)?);
    }
    let all_zones = s
        .nodes
        .values()
        .filter(|n| n.ready())
        .filter_map(|n| zone_of(s, &n.name));
    for z in all_zones {
        if !have.contains(&z) {
            return None;
        }
    }
    Some(mode)
}

/// EndpointSlice 里一个端点多出来的字段：`zone`、`hints`。
pub fn endpoint_fields(s: &State, mode: Option<Mode>, node: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let zone = zone_of(s, node);
    if let Some(z) = &zone {
        out.push(("zone".to_string(), json::esc(z)));
    }
    match mode {
        Some(Mode::Zone) => {
            if let Some(z) = zone {
                out.push((
                    "hints".to_string(),
                    Obj::new()
                        .raw("forZones", &json::arr([Obj::new().s("name", &z).finish()]))
                        .finish(),
                ));
            }
        }
        Some(Mode::Node) => out.push((
            "hints".to_string(),
            Obj::new()
                .raw(
                    "forNodes",
                    &json::arr([Obj::new().s("name", node).finish()]),
                )
                .finish(),
        )),
        None => {}
    }
    out
}

/// 按调用方的节点只留提示给它的端点（一个都没有时不动）。
pub fn filter(
    s: &State,
    svc: &crate::k8s::Service,
    caller_node: Option<&str>,
    eps: &mut Vec<(u64, String, String, u16)>,
) {
    let Some(caller) = caller_node else { return };
    let Some(mode) = active(s, svc, eps) else {
        return;
    };
    let keep: Vec<(u64, String, String, u16)> = match mode {
        Mode::Node => eps.iter().filter(|e| e.1 == caller).cloned().collect(),
        Mode::Zone => {
            let Some(z) = zone_of(s, caller) else { return };
            eps.iter()
                .filter(|e| zone_of(s, &e.1).as_deref() == Some(z.as_str()))
                .cloned()
                .collect()
        }
    };
    if !keep.is_empty() {
        *eps = keep;
    }
}

/// 调用方（集群里的 Pod，按 `svcaff::with_client` 给的地址）所在的节点。
pub fn caller_node(s: &State) -> Option<String> {
    let ip = crate::svcaff::client_pod()?.to_string();
    s.tasks
        .values()
        .find(|t| t.pod_ip.as_deref() == Some(ip.as_str()) && !t.phase.finished())
        .and_then(|t| t.node.clone())
}
