//! Service 的 `sessionAffinity: ClientIP` 和 NodePort 的 `externalTrafficPolicy`。
//!
//! - `sessionAffinity: ClientIP`（`sessionAffinityConfig.clientIP.timeoutSeconds`，默认 10800 秒）：
//!   同一个客户端地址在超时之内总是选到同一个端点（每次用到都重新计时，和 kube-proxy 的 iptables
//!   `recent` 规则一样）；那个端点不在了（删掉、不 Ready）就重新选。客户端地址是：集群里的 Pod 发往
//!   ClusterIP 的请求按发起方 Pod 的地址；从节点端口、LoadBalancer 地址进来的按连接的对端地址
//!   （`services/proxy` 和 Ingress 不按客户端选）。
//! - NodePort 的 `externalTrafficPolicy: Local`：从节点端口进来的流量只交给“本地”节点上的端点
//!   （和 LoadBalancer 一样，本地是指链路从 akd 这台宿主机连上来的节点，见 `lb.rs`），没有就拒绝；
//!   集群里发往 ClusterIP 的流量不受它影响。
//!
//! 选端点时的“这是谁、从哪里进来的”放在线程局部变量里（`with_client`），这样
//! `netsvc::pick_endpoint` 的调用方不用改签名。
use crate::json::{Json, Obj};
use crate::state::State;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const DEFAULT_TIMEOUT: u64 = 10800;

/// Service 上的设置（`Service::aff`）
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Ext {
    /// `sessionAffinity: ClientIP` 的超时（秒）；None 是 `None`
    pub affinity: Option<u64>,
    /// `externalTrafficPolicy: Local`（NodePort 用；LoadBalancer 的在 `lb.rs`）
    pub local: bool,
    /// `spec.trafficDistribution`（见 `topohints.rs`）
    pub distribution: Option<String>,
}

pub fn parse(j: &Json) -> Result<Ext, String> {
    let spec = j.get("spec");
    let mut e = Ext::default();
    match spec.and_then(|s| s.get("sessionAffinity")).and_then(Json::str) {
        None | Some("None") => {}
        Some("ClientIP") => {
            let t = spec
                .and_then(|s| s.at(&["sessionAffinityConfig", "clientIP", "timeoutSeconds"]))
                .filter(|v| **v != Json::Null);
            e.affinity = Some(match t {
                None => DEFAULT_TIMEOUT,
                Some(v) => match v.u64() {
                    Some(t) if (1..=86400).contains(&t) => t,
                    _ => return Err(format!(
                        "spec.sessionAffinityConfig.clientIP.timeoutSeconds: Invalid value: {v}: must be greater than 0 and less than 86400"
                    )),
                },
            });
        }
        Some(o) => {
            return Err(format!(
                "spec.sessionAffinity: Unsupported value: {o:?}: supported values: \"ClientIP\", \"None\""
            ))
        }
    }
    e.local = match spec
        .and_then(|s| s.get("externalTrafficPolicy"))
        .and_then(Json::str)
    {
        None | Some("Cluster") => false,
        Some("Local") => true,
        Some(p) => {
            return Err(format!(
                "spec.externalTrafficPolicy: Unsupported value: {p:?}: supported values: \"Cluster\", \"Local\""
            ))
        }
    };
    e.distribution = crate::topohints::parse_distribution(
        spec.and_then(|s| s.get("trafficDistribution"))
            .and_then(Json::str),
    )?;
    Ok(e)
}

/// spec 里的 sessionAffinity / sessionAffinityConfig
pub fn spec_fields(o: Obj, e: &Ext) -> Obj {
    let o = o.opt_s("trafficDistribution", e.distribution.as_deref());
    match e.affinity {
        None => o.s("sessionAffinity", "None"),
        Some(t) => o.s("sessionAffinity", "ClientIP").raw(
            "sessionAffinityConfig",
            &Obj::new()
                .raw("clientIP", &Obj::new().n("timeoutSeconds", t).finish())
                .finish(),
        ),
    }
}

/// NodePort（不是 LoadBalancer）的 externalTrafficPolicy（LoadBalancer 的由 lb.rs 输出）
pub fn node_port_fields(o: Obj, e: &Ext, node_port: bool, lb: bool) -> Obj {
    if node_port && !lb {
        o.s(
            "externalTrafficPolicy",
            if e.local { "Local" } else { "Cluster" },
        )
    } else {
        o
    }
}

pub fn persist_json(e: &Ext) -> String {
    let mut o = Obj::new().b("local", e.local);
    if let Some(t) = e.affinity {
        o = o.n("affinity", t);
    }
    if let Some(d) = &e.distribution {
        o = o.s("distribution", d);
    }
    o.finish()
}

pub fn persist_from(x: Option<&Json>) -> Ext {
    Ext {
        affinity: x.and_then(|x| x.get("affinity")).and_then(Json::u64),
        local: x
            .and_then(|x| x.get("local"))
            .and_then(Json::bool)
            .unwrap_or(false),
        distribution: x
            .and_then(|x| x.get("distribution"))
            .and_then(Json::str)
            .map(String::from),
    }
}

/// 现在这次选端点的调用方地址，只在调用方是集群里的 Pod 时（不是节点端口进来的）。
pub fn client_pod() -> Option<IpAddr> {
    ENTRY
        .with(|e| *e.borrow())
        .filter(|e| !e.node_port)
        .and_then(|e| e.client)
}

/// 这次选端点的来历
#[derive(Debug, Clone, Copy)]
struct Entry {
    client: Option<IpAddr>,
    /// 从节点端口进来的（externalTrafficPolicy 只管这种）
    node_port: bool,
}

thread_local! {
    static ENTRY: RefCell<Option<Entry>> = const { RefCell::new(None) };
}

/// 在 `f` 里选端点时按 `client` 做会话亲和；`node_port` 表示流量从节点端口进来。
pub fn with_client<T>(client: Option<IpAddr>, node_port: bool, f: impl FnOnce() -> T) -> T {
    let prev = ENTRY.with(|e| e.replace(Some(Entry { client, node_port })));
    let out = f();
    ENTRY.with(|e| *e.borrow_mut() = prev);
    out
}

/// (命名空间, Service, 客户端) → (Pod, 过期时间)
static STICKY: Mutex<BTreeMap<(String, String, IpAddr), (u64, Instant)>> =
    Mutex::new(BTreeMap::new());

/// 给 `netsvc::pick_endpoint` 用：按 externalTrafficPolicy 筛端点；有会话亲和时返回该用的下标。
/// 返回 None 表示照常轮流选（`eps` 可能被筛过）。
pub fn choose<E: Clone>(
    s: &State,
    ns: &str,
    name: &str,
    eps: &mut Vec<E>,
    pod_of: impl Fn(&E) -> u64,
    node_of: impl Fn(&E) -> String,
) -> Option<usize> {
    let svc = s.services.get(&(ns.to_string(), name.to_string()))?;
    let entry = ENTRY.with(|e| *e.borrow())?;
    if entry.node_port && svc.aff.local {
        eps.retain(|e| crate::lb::node_is_local(&node_of(e)));
    }
    let (timeout, client) = (svc.aff.affinity?, entry.client?);
    let key = (ns.to_string(), name.to_string(), client);
    let now = Instant::now();
    let mut m = STICKY.lock().unwrap();
    // 顺手清掉过期的
    m.retain(|_, (_, exp)| *exp > now);
    if let Some((pod, exp)) = m.get_mut(&key) {
        if let Some(i) = eps.iter().position(|e| pod_of(e) == *pod) {
            *exp = now + Duration::from_secs(timeout);
            return Some(i);
        }
    }
    None
}

/// NodePort 的 `externalTrafficPolicy: Local` 而本地节点上没有端点：拒绝（不按请求起 Pod，也不转给别的节点）
pub fn local_unavailable(s: &State, ns: &str, name: &str) -> bool {
    let Some(svc) = s.services.get(&(ns.to_string(), name.to_string())) else {
        return false;
    };
    svc.aff.local
        && !crate::netsvc::endpoints(s, ns, svc)
            .iter()
            .any(|e| crate::lb::node_is_local(&e.1))
}

/// 选好了端点以后记下（有会话亲和时）
pub fn remember(s: &State, ns: &str, name: &str, pod: u64) {
    let Some(svc) = s.services.get(&(ns.to_string(), name.to_string())) else {
        return;
    };
    let Some(timeout) = svc.aff.affinity else {
        return;
    };
    let Some(client) = ENTRY.with(|e| *e.borrow()).and_then(|e| e.client) else {
        return;
    };
    STICKY.lock().unwrap().insert(
        (ns.to_string(), name.to_string(), client),
        (pod, Instant::now() + Duration::from_secs(timeout)),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses() {
        let p = |s: &str| parse(&Json::parse(s).unwrap());
        assert_eq!(p(r#"{"spec":{}}"#).unwrap(), Ext::default());
        assert_eq!(
            p(r#"{"spec":{"sessionAffinity":"ClientIP"}}"#)
                .unwrap()
                .affinity,
            Some(DEFAULT_TIMEOUT)
        );
        assert_eq!(
            p(r#"{"spec":{"sessionAffinity":"ClientIP","sessionAffinityConfig":{"clientIP":{"timeoutSeconds":5}}}}"#)
                .unwrap()
                .affinity,
            Some(5)
        );
        assert!(p(r#"{"spec":{"sessionAffinity":"Sticky"}}"#).is_err());
        assert!(p(r#"{"spec":{"sessionAffinity":"ClientIP","sessionAffinityConfig":{"clientIP":{"timeoutSeconds":0}}}}"#).is_err());
        assert!(
            p(r#"{"spec":{"externalTrafficPolicy":"Local"}}"#)
                .unwrap()
                .local
        );
        let e = p(r#"{"spec":{"sessionAffinity":"ClientIP","externalTrafficPolicy":"Local"}}"#)
            .unwrap();
        assert_eq!(
            persist_from(Json::parse(&persist_json(&e)).ok().as_ref()),
            e
        );
    }
}
