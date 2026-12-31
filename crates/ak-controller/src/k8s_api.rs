//! Kubernetes 风格 REST API：路径解析、标签选择器、CRUD、merge PATCH、scale/rollback、watch。
//!
//! 路径与 k8s 一致：
//! - 核心组 `/api/v1/...`：nodes、namespaces、pods（含 `/log`）、configmaps、secrets
//! - `/apis/batch/v1/...`：jobs
//! - `/apis/apps/v1/...`：deployments（含 `/scale`、`/rollback`）、daemonsets、statefulsets（含 `/scale`）
//! - `/apis/batch/v1/...`：jobs、cronjobs
//!
//! 命名空间资源支持 `/namespaces/{ns}/{资源}[/{名字}[/{子资源}]]`，也支持跨命名空间的 `/{资源}` 列表。
//! 列表和 watch 支持 `labelSelector`（`=`、`==`、`!=`、`in`、`notin`、`键`、`!键`）。
//! `?watch=true` 返回分块传输的 JSON 行：`{"type":"ADDED|MODIFIED|DELETED","object":{...}}`。
//!
//! resourceVersion 是对象内容的哈希：内容不变版本不变；PUT 带上旧版本号时做乐观并发检查（冲突返回 409）。
//! 与 k8s 的区别：版本号不是单调递增的，watch 不能从任意历史版本回放（版本号对不上时会先发一遍 ADDED）。
use crate::api::{Req, Resp};
use crate::json::{self, merge_patch, Json, Obj};
use crate::k8s::*;
use crate::state::{unix_now, State, Task};
use crate::{yaml, Shared};

use std::fmt::Write as _;
use std::io::Write;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Pod,
    Node,
    Namespace,
    Job,
    Deployment,
    DaemonSet,
    StatefulSet,
    CronJob,
    ConfigMap,
    Secret,
    Service,
    ServiceAccount,
    Event,
    PersistentVolumeClaim,
    PersistentVolume,
    StorageClass,
    Role,
    ClusterRole,
    RoleBinding,
    ClusterRoleBinding,
    ReplicaSet,
    Lease,
    NetworkPolicy,
    Endpoints,
    ResourceQuota,
    LimitRange,
    EndpointSlice,
    /// events.k8s.io/v1 Event：和 v1 Event 是同一批事件，换成新格式（regarding、note、series）
    EventV1,
    Ingress,
    /// 内置的 IngressClass（只读，只有 akd 一个）
    IngressClass,
    /// StatefulSet / DaemonSet 的模板历史（只读，控制器维护）
    ControllerRevision,
    /// scheduling.k8s.io/v1 PriorityClass（见 `priority.rs`）
    PriorityClass,
    /// policy/v1 PodDisruptionBudget（见 `pdb.rs`）
    PodDisruptionBudget,
    /// certificates.k8s.io/v1 CertificateSigningRequest（见 `certs.rs`）
    CertificateSigningRequest,
}

impl Kind {
    pub const ALL: [Kind; 34] = [
        Kind::CertificateSigningRequest,
        Kind::PodDisruptionBudget,
        Kind::PriorityClass,
        Kind::ControllerRevision,
        Kind::Ingress,
        Kind::IngressClass,
        Kind::EventV1,
        Kind::EndpointSlice,
        Kind::ResourceQuota,
        Kind::LimitRange,
        Kind::Pod,
        Kind::Node,
        Kind::Namespace,
        Kind::ConfigMap,
        Kind::Secret,
        Kind::Service,
        Kind::ServiceAccount,
        Kind::Event,
        Kind::PersistentVolumeClaim,
        Kind::PersistentVolume,
        Kind::StorageClass,
        Kind::Job,
        Kind::CronJob,
        Kind::Deployment,
        Kind::DaemonSet,
        Kind::StatefulSet,
        Kind::ReplicaSet,
        Kind::Lease,
        Kind::NetworkPolicy,
        Kind::Endpoints,
        Kind::Role,
        Kind::ClusterRole,
        Kind::RoleBinding,
        Kind::ClusterRoleBinding,
    ];
    /// 按 apiVersion 和 kind 找内置资源（watch 用）
    pub(crate) fn of_api(api: &str, kind: &str) -> Option<Kind> {
        if api == "events.k8s.io/v1" && kind == "Event" {
            return Some(Kind::EventV1);
        }
        Kind::ALL
            .into_iter()
            .find(|k| k.api() == api && k.name() == kind)
    }
    pub(crate) fn short_names(self) -> &'static [&'static str] {
        match self {
            Kind::Pod => &["po"],
            Kind::Node => &["no"],
            Kind::Namespace => &["ns"],
            Kind::ConfigMap => &["cm"],
            Kind::Service => &["svc"],
            Kind::ServiceAccount => &["sa"],
            Kind::Event => &["ev"],
            Kind::PersistentVolumeClaim => &["pvc"],
            Kind::PersistentVolume => &["pv"],
            Kind::StorageClass => &["sc"],
            Kind::PriorityClass => &["pc"],
            Kind::PodDisruptionBudget => &["pdb"],
            Kind::CertificateSigningRequest => &["csr"],
            Kind::CronJob => &["cj"],
            Kind::Deployment => &["deploy"],
            Kind::DaemonSet => &["ds"],
            Kind::StatefulSet => &["sts"],
            Kind::ReplicaSet => &["rs"],
            Kind::NetworkPolicy => &["netpol"],
            Kind::Ingress => &["ing"],
            Kind::Endpoints => &["ep"],
            Kind::ResourceQuota => &["quota"],
            Kind::LimitRange => &["limits"],
            _ => &[],
        }
    }
    fn from_path(group: &str, res: &str) -> Option<Kind> {
        Some(match (group, res) {
            ("", "pods") => Kind::Pod,
            ("", "nodes") => Kind::Node,
            ("", "namespaces") => Kind::Namespace,
            ("", "configmaps") => Kind::ConfigMap,
            ("", "secrets") => Kind::Secret,
            ("", "services") => Kind::Service,
            ("", "serviceaccounts") => Kind::ServiceAccount,
            ("", "events") => Kind::Event,
            ("", "persistentvolumeclaims") => Kind::PersistentVolumeClaim,
            ("", "persistentvolumes") => Kind::PersistentVolume,
            ("storage.k8s.io", "storageclasses") => Kind::StorageClass,
            ("scheduling.k8s.io", "priorityclasses") => Kind::PriorityClass,
            ("policy", "poddisruptionbudgets") => Kind::PodDisruptionBudget,
            ("certificates.k8s.io", "certificatesigningrequests") => {
                Kind::CertificateSigningRequest
            }
            ("rbac.authorization.k8s.io", "roles") => Kind::Role,
            ("rbac.authorization.k8s.io", "clusterroles") => Kind::ClusterRole,
            ("rbac.authorization.k8s.io", "rolebindings") => Kind::RoleBinding,
            ("rbac.authorization.k8s.io", "clusterrolebindings") => Kind::ClusterRoleBinding,
            ("batch", "jobs") => Kind::Job,
            ("apps", "deployments") => Kind::Deployment,
            ("apps", "daemonsets") => Kind::DaemonSet,
            ("apps", "statefulsets") => Kind::StatefulSet,
            ("batch", "cronjobs") => Kind::CronJob,
            ("apps", "replicasets") => Kind::ReplicaSet,
            ("apps", "controllerrevisions") => Kind::ControllerRevision,
            ("coordination.k8s.io", "leases") => Kind::Lease,
            ("networking.k8s.io", "networkpolicies") => Kind::NetworkPolicy,
            ("networking.k8s.io", "ingresses") => Kind::Ingress,
            ("networking.k8s.io", "ingressclasses") => Kind::IngressClass,
            ("", "endpoints") => Kind::Endpoints,
            ("", "resourcequotas") => Kind::ResourceQuota,
            ("", "limitranges") => Kind::LimitRange,
            ("discovery.k8s.io", "endpointslices") => Kind::EndpointSlice,
            ("events.k8s.io", "events") => Kind::EventV1,
            _ => return None,
        })
    }
    pub fn name(self) -> &'static str {
        match self {
            Kind::Pod => "Pod",
            Kind::Node => "Node",
            Kind::Namespace => "Namespace",
            Kind::Job => "Job",
            Kind::Deployment => "Deployment",
            Kind::DaemonSet => "DaemonSet",
            Kind::StatefulSet => "StatefulSet",
            Kind::CronJob => "CronJob",
            Kind::ConfigMap => "ConfigMap",
            Kind::Secret => "Secret",
            Kind::Service => "Service",
            Kind::ServiceAccount => "ServiceAccount",
            Kind::Event | Kind::EventV1 => "Event",
            Kind::PersistentVolumeClaim => "PersistentVolumeClaim",
            Kind::PersistentVolume => "PersistentVolume",
            Kind::StorageClass => "StorageClass",
            Kind::PriorityClass => "PriorityClass",
            Kind::PodDisruptionBudget => "PodDisruptionBudget",
            Kind::CertificateSigningRequest => "CertificateSigningRequest",
            Kind::Role => "Role",
            Kind::ClusterRole => "ClusterRole",
            Kind::RoleBinding => "RoleBinding",
            Kind::ClusterRoleBinding => "ClusterRoleBinding",
            Kind::ReplicaSet => "ReplicaSet",
            Kind::Lease => "Lease",
            Kind::NetworkPolicy => "NetworkPolicy",
            Kind::Ingress => "Ingress",
            Kind::ControllerRevision => "ControllerRevision",
            Kind::IngressClass => "IngressClass",
            Kind::ResourceQuota => "ResourceQuota",
            Kind::LimitRange => "LimitRange",
            Kind::EndpointSlice => "EndpointSlice",
            Kind::Endpoints => "Endpoints",
        }
    }
    pub(crate) fn plural(self) -> &'static str {
        match self {
            Kind::Pod => "pods",
            Kind::Node => "nodes",
            Kind::Namespace => "namespaces",
            Kind::Job => "jobs",
            Kind::Deployment => "deployments",
            Kind::DaemonSet => "daemonsets",
            Kind::StatefulSet => "statefulsets",
            Kind::CronJob => "cronjobs",
            Kind::ConfigMap => "configmaps",
            Kind::Secret => "secrets",
            Kind::Service => "services",
            Kind::ServiceAccount => "serviceaccounts",
            Kind::Event | Kind::EventV1 => "events",
            Kind::PersistentVolumeClaim => "persistentvolumeclaims",
            Kind::PersistentVolume => "persistentvolumes",
            Kind::StorageClass => "storageclasses",
            Kind::PriorityClass => "priorityclasses",
            Kind::PodDisruptionBudget => "poddisruptionbudgets",
            Kind::CertificateSigningRequest => "certificatesigningrequests",
            Kind::Role => "roles",
            Kind::ClusterRole => "clusterroles",
            Kind::RoleBinding => "rolebindings",
            Kind::ClusterRoleBinding => "clusterrolebindings",
            Kind::ReplicaSet => "replicasets",
            Kind::Lease => "leases",
            Kind::NetworkPolicy => "networkpolicies",
            Kind::Ingress => "ingresses",
            Kind::ControllerRevision => "controllerrevisions",
            Kind::IngressClass => "ingressclasses",
            Kind::Endpoints => "endpoints",
            Kind::ResourceQuota => "resourcequotas",
            Kind::LimitRange => "limitranges",
            Kind::EndpointSlice => "endpointslices",
        }
    }
    pub fn group(self) -> &'static str {
        match self {
            Kind::Job | Kind::CronJob => "batch",
            Kind::Deployment
            | Kind::DaemonSet
            | Kind::StatefulSet
            | Kind::ReplicaSet
            | Kind::ControllerRevision => "apps",
            Kind::Lease => "coordination.k8s.io",
            Kind::NetworkPolicy | Kind::Ingress | Kind::IngressClass => "networking.k8s.io",
            Kind::EndpointSlice => "discovery.k8s.io",
            Kind::EventV1 => "events.k8s.io",
            Kind::Role | Kind::ClusterRole | Kind::RoleBinding | Kind::ClusterRoleBinding => {
                "rbac.authorization.k8s.io"
            }
            Kind::StorageClass => "storage.k8s.io",
            Kind::PriorityClass => "scheduling.k8s.io",
            Kind::PodDisruptionBudget => "policy",
            Kind::CertificateSigningRequest => "certificates.k8s.io",
            _ => "",
        }
    }
    pub(crate) fn writable(self) -> bool {
        !matches!(
            self,
            Kind::Event
                | Kind::EventV1
                | Kind::Endpoints
                | Kind::EndpointSlice
                | Kind::IngressClass
                | Kind::ControllerRevision
        )
    }
    pub(crate) fn api(self) -> &'static str {
        match self {
            Kind::Job | Kind::CronJob => "batch/v1",
            Kind::Deployment
            | Kind::DaemonSet
            | Kind::StatefulSet
            | Kind::ReplicaSet
            | Kind::ControllerRevision => "apps/v1",
            Kind::Lease => "coordination.k8s.io/v1",
            Kind::NetworkPolicy | Kind::Ingress | Kind::IngressClass => "networking.k8s.io/v1",
            Kind::EndpointSlice => "discovery.k8s.io/v1",
            Kind::EventV1 => "events.k8s.io/v1",
            Kind::Role | Kind::ClusterRole | Kind::RoleBinding | Kind::ClusterRoleBinding => {
                "rbac.authorization.k8s.io/v1"
            }
            Kind::StorageClass => "storage.k8s.io/v1",
            Kind::PriorityClass => "scheduling.k8s.io/v1",
            Kind::PodDisruptionBudget => "policy/v1",
            Kind::CertificateSigningRequest => "certificates.k8s.io/v1",
            _ => "v1",
        }
    }
    pub(crate) fn namespaced(self) -> bool {
        !matches!(
            self,
            Kind::Node
                | Kind::Namespace
                | Kind::ClusterRole
                | Kind::ClusterRoleBinding
                | Kind::PersistentVolume
                | Kind::StorageClass
                | Kind::IngressClass
                | Kind::PriorityClass
                | Kind::CertificateSigningRequest
        )
    }
}

#[derive(Debug, PartialEq)]
pub struct Target {
    pub kind: Kind,
    pub ns: Option<String>,
    pub name: Option<String>,
    pub sub: Option<String>,
}

/// `/api/v1/namespaces/{ns}/services/{name}[:端口]/proxy[/路径]` → (ns, name, 端口, /路径)
pub fn parse_proxy(path: &str) -> Option<(String, String, Option<u16>, String)> {
    let rest = path.strip_prefix("/api/v1/namespaces/")?;
    let (ns, rest) = rest.split_once('/')?;
    let rest = rest.strip_prefix("services/")?;
    let (name, rest) = rest.split_once('/')?;
    let tail = rest.strip_prefix("proxy")?;
    if !(tail.is_empty() || tail.starts_with('/')) {
        return None;
    }
    let (name, port) = match name.split_once(':') {
        Some((n, p)) => (n, Some(p.parse().ok()?)),
        None => (name, None),
    };
    let tail = if tail.is_empty() { "/" } else { tail };
    Some((ns.to_string(), name.to_string(), port, tail.to_string()))
}

/// Service 的 proxy 子资源：集群外的客户端（`kubectl get --raw …/services/web/proxy/hi`）访问 Service，
/// 和 Agent 用 http 工具访问 ClusterIP 走同一条路：起一个后端 Pod 处理请求，等它的输出。
fn service_proxy(req: &Req, st: &Shared) -> Option<Resp> {
    let (ns, name, port, path) = parse_proxy(&req.path)?;
    let mut q: Vec<String> = req.query.iter().map(|(k, v)| format!("{k}={v}")).collect();
    q.sort();
    let full = if q.is_empty() {
        path
    } else {
        format!("{path}?{}", q.join("&"))
    };
    let who = req
        .user
        .as_ref()
        .map(|u| u.name.clone())
        .unwrap_or_else(|| "anonymous".into());
    Some(call_service(
        st,
        &ns,
        &name,
        port,
        &req.method,
        &full,
        &req.body,
        &format!("proxy:{who}"),
    ))
}

/// 从集群外访问 Service（`services/{name}/proxy` 和 Ingress 入口）：`full` 是路径加查询串。
#[allow(clippy::too_many_arguments)]
pub fn call_service(
    st: &Shared,
    ns: &str,
    name: &str,
    port: Option<u16>,
    method: &str,
    full: &str,
    body: &str,
    who: &str,
) -> Resp {
    let (ns, name) = (ns.to_string(), name.to_string());
    let (tx, rx) = std::sync::mpsc::channel();
    let started = {
        let mut s = st.lock().unwrap();
        let ok_port = s.services.get(&(ns.clone(), name.clone())).map(|sv| {
            port.is_none_or(|p| {
                sv.ports.is_empty() || sv.ports.iter().any(|x| x.port == u64::from(p))
            })
        });
        if let Some(e) = s
            .services
            .get(&(ns.clone(), name.clone()))
            .and_then(|sv| sv.external_name.clone())
        {
            return status_err(
                503,
                "ServiceUnavailable",
                &format!("service {ns}/{name} is an ExternalName service ({e}); it has no endpoints to proxy to"),
            );
        }
        match ok_port {
            None => return status_err(404, "NotFound", &format!("services \"{name}\" not found")),
            Some(false) => {
                return status_err(
                    503,
                    "ServiceUnavailable",
                    &format!("service {ns}/{name} has no port {}", port.unwrap_or(0)),
                )
            }
            Some(true) => {}
        }
        let hr = crate::netsvc::HttpReq {
            method: method.to_string(),
            url: format!("http://{name}.{ns}.svc.cluster.local{full}"),
            body: body.to_string(),
        };
        if let Err(e) = crate::netpol::check_proxy(&s, &ns, &name) {
            return status_err(403, "Forbidden", &e);
        }
        // 后端是服务型 Pod：经它所在节点的链路转过去（控制面不在 Pod 网络上）
        if let Some((pod, ep_node, _, ep_port)) = crate::netsvc::pick_endpoint(&mut s, &ns, &name) {
            let hr = crate::netsvc::HttpReq {
                url: crate::netsvc::with_port(&hr.url, ep_port),
                ..hr.clone()
            };
            let (tx2, rx2) = std::sync::mpsc::channel();
            let r = crate::netsvc::invoke(
                &mut s,
                pod,
                &ep_node,
                &hr,
                "",
                crate::state::Invoke::Waiter(tx2),
            );
            drop(s);
            if let Err(e) = r {
                return status_err(503, "ServiceUnavailable", &e);
            }
            return match rx2.recv_timeout(std::time::Duration::from_secs(120)) {
                Ok((code, body)) if code < 300 => Resp::text(body),
                Ok((code, body)) => Resp {
                    code,
                    ctype: "text/plain",
                    body,
                },
                Err(_) => status_err(504, "Timeout", "service backend did not answer in 120s"),
            };
        }
        crate::netsvc::start_service_http(&mut s, &ns, &name, &hr, who, 0).map(|id| {
            if let Some(c) = s.calls.get_mut(&id) {
                c.waiter = Some(tx);
            }
        })
    };
    if let Err(e) = started {
        return status_err(503, "ServiceUnavailable", &e);
    }
    match rx.recv_timeout(std::time::Duration::from_secs(120)) {
        Ok((true, out)) => Resp::text(out),
        Ok((false, out)) => status_err(
            502,
            "BadGateway",
            &format!("service backend failed: {}", out.trim_end()),
        ),
        Err(_) => status_err(504, "Timeout", "service backend did not answer in 120s"),
    }
}

pub fn parse_path(path: &str) -> Option<Target> {
    let segs: Vec<&str> = path
        .trim_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    let (group, rest) = match segs.as_slice() {
        ["api", "v1", rest @ ..] => ("", rest),
        ["apis", g, "v1", rest @ ..] => (*g, rest),
        _ => return None,
    };
    let t = |kind: Kind, ns: Option<&str>, name: Option<&&str>, sub: Option<&&str>| Target {
        kind,
        ns: ns.map(String::from),
        name: name.map(|s| s.to_string()),
        sub: sub.map(|s| s.to_string()),
    };
    match rest {
        ["namespaces", ns, res, more @ ..] if group != "" || *res != "finalize" => {
            let kind = Kind::from_path(group, res)?;
            if !kind.namespaced() || more.len() > 2 {
                return None;
            }
            Some(t(kind, Some(ns), more.first(), more.get(1)))
        }
        [res, more @ ..] if more.len() <= 2 => {
            let kind = Kind::from_path(group, res)?;
            // 命名空间资源在集群范围只能 list
            if kind.namespaced() && !more.is_empty() {
                return None;
            }
            Some(t(kind, None, more.first(), more.get(1)))
        }
        _ => None,
    }
}

// ------------------------------------------------------------------ 标签选择器

#[derive(Debug, Clone, PartialEq)]
enum Term {
    Eq(String, String),
    Ne(String, String),
    Exists(String),
    NotExists(String),
    In(String, Vec<String>),
    NotIn(String, Vec<String>),
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Selector(Vec<Term>);

impl Selector {
    pub fn parse(s: &str) -> Result<Selector, String> {
        let mut terms = Vec::new();
        // 按逗号切分，但跳过括号里的逗号
        let mut parts = Vec::new();
        let (mut depth, mut start) = (0, 0);
        for (i, c) in s.char_indices() {
            match c {
                '(' => depth += 1,
                ')' => depth -= 1,
                ',' if depth == 0 => {
                    parts.push(&s[start..i]);
                    start = i + 1;
                }
                _ => {}
            }
        }
        parts.push(&s[start..]);
        for p in parts.into_iter().map(str::trim).filter(|p| !p.is_empty()) {
            let set = |rest: &str| -> Result<Vec<String>, String> {
                let r = rest.trim();
                let inner = r
                    .strip_prefix('(')
                    .and_then(|r| r.strip_suffix(')'))
                    .ok_or(format!("bad set in {p:?}"))?;
                Ok(inner
                    .split(',')
                    .map(|v| v.trim().to_string())
                    .filter(|v| !v.is_empty())
                    .collect())
            };
            let term = if let Some((k, v)) = p.split_once("!=") {
                Term::Ne(k.trim().into(), v.trim().into())
            } else if let Some((k, v)) = p.split_once("==") {
                Term::Eq(k.trim().into(), v.trim().into())
            } else if let Some((k, v)) = p.split_once('=') {
                Term::Eq(k.trim().into(), v.trim().into())
            } else if let Some((k, rest)) = p.split_once(" notin ") {
                Term::NotIn(k.trim().into(), set(rest)?)
            } else if let Some((k, rest)) = p.split_once(" in ") {
                Term::In(k.trim().into(), set(rest)?)
            } else if let Some(k) = p.strip_prefix('!') {
                Term::NotExists(k.trim().into())
            } else if p.contains(' ') || p.contains('(') {
                return Err(format!("bad selector term {p:?}"));
            } else {
                Term::Exists(p.into())
            };
            terms.push(term);
        }
        Ok(Selector(terms))
    }

    pub fn matches(&self, labels: &[(String, String)]) -> bool {
        let get = |k: &str| {
            labels
                .iter()
                .find(|(kk, _)| kk == k)
                .map(|(_, v)| v.as_str())
        };
        self.0.iter().all(|t| match t {
            Term::Eq(k, v) => get(k) == Some(v.as_str()),
            Term::Ne(k, v) => get(k) != Some(v.as_str()),
            Term::Exists(k) => get(k).is_some(),
            Term::NotExists(k) => get(k).is_none(),
            Term::In(k, vs) => get(k).map(|x| vs.iter().any(|v| v == x)).unwrap_or(false),
            Term::NotIn(k, vs) => get(k).map(|x| !vs.iter().any(|v| v == x)).unwrap_or(true),
        })
    }
}

// ------------------------------------------------------------------ 对象视图

#[derive(Debug, Clone)]
pub struct View {
    pub ns: String,
    pub name: String,
    pub labels: Vec<(String, String)>,
    pub json: String,
    pub rv: String,
}

fn view(ns: &str, name: &str, labels: Vec<(String, String)>, raw: String) -> View {
    let (json, rv) = finish_rv(raw);
    View {
        ns: ns.into(),
        name: name.into(),
        labels,
        json,
        rv,
    }
}

/// 不能删的命名空间
pub const PROTECTED_NS: &[&str] = &["default", "kube-system", "kube-public", "kube-node-lease"];

pub fn namespaces(s: &State) -> Vec<String> {
    let mut v: Vec<String> = vec!["default".into()];
    let all = s
        .namespaces
        .keys()
        .cloned()
        .chain(s.tasks.values().map(|t| t.meta.namespace.clone()))
        .chain(s.services.keys().map(|k| k.0.clone()))
        .chain(s.serviceaccounts.keys().map(|k| k.0.clone()))
        .chain(s.pvcs.keys().map(|k| k.0.clone()))
        .chain(s.replicasets.keys().map(|k| k.0.clone()))
        .chain(s.netpols.keys().map(|k| k.0.clone()))
        .chain(s.ingresses.keys().map(|k| k.0.clone()))
        .chain(
            s.custom
                .values()
                .flat_map(|m| m.keys().map(|k| k.0.clone()))
                .filter(|n| !n.is_empty()),
        )
        .chain(s.leases.keys().map(|k| k.0.clone()))
        .chain(
            s.roles
                .keys()
                .map(|k| k.0.clone())
                .filter(|n| !n.is_empty()),
        )
        .chain(
            s.bindings
                .keys()
                .map(|k| k.0.clone())
                .filter(|n| !n.is_empty()),
        )
        .chain(s.jobs.keys().map(|k| k.0.clone()))
        .chain(s.deployments.keys().map(|k| k.0.clone()))
        .chain(s.daemonsets.keys().map(|k| k.0.clone()))
        .chain(s.statefulsets.keys().map(|k| k.0.clone()))
        .chain(s.cronjobs.keys().map(|k| k.0.clone()))
        .chain(s.configmaps.keys().map(|k| k.0.clone()))
        .chain(s.secrets.keys().map(|k| k.0.clone()));
    for ns in all {
        if !v.contains(&ns) {
            v.push(ns);
        }
    }
    v.sort();
    v
}

/// 命名空间的标签：用户打的加上 `kubernetes.io/metadata.name`
pub fn ns_labels(s: &State, ns: &str) -> Vec<(String, String)> {
    let mut l = s
        .namespaces
        .get(ns)
        .map(|n| n.labels.clone())
        .unwrap_or_default();
    l.retain(|(k, _)| k != "kubernetes.io/metadata.name");
    l.push(("kubernetes.io/metadata.name".into(), ns.into()));
    l
}

/// 给正在被 watch 的资源各取一次快照，把刚才的修改记进变更日志（见 `rv.rs`）。
pub fn observe_watched(s: &State) {
    for key in crate::rv::active_keys() {
        match Kind::ALL.iter().find(|k| kind_key(**k) == key) {
            Some(k) => {
                views(s, *k, None);
            }
            None => crate::crd::observe_key(s, &key),
        }
    }
}

/// 变更日志里这类资源的名字。
pub fn kind_key(kind: Kind) -> String {
    format!("{}/{}", kind.api(), kind.plural())
}

/// 某类资源的全部对象（可按命名空间过滤），带上 metadata.annotations 和单调递增的 resourceVersion
/// （每次都按完整快照记录变更，见 `rv.rs`）。
pub fn views(s: &State, kind: Kind, ns: Option<&str>) -> Vec<View> {
    let all = crate::rv::observe(
        &kind_key(kind),
        annotated(s, kind, views_raw(s, kind, None)),
    );
    match ns {
        Some(n) => all.into_iter().filter(|v| v.ns == n).collect(),
        None => all,
    }
}

fn annotated(s: &State, kind: Kind, mut v: Vec<View>) -> Vec<View> {
    if s.annotations.is_empty() && s.managed.is_empty() {
        return v;
    }
    for x in v.iter_mut() {
        let key = (kind.name().to_string(), x.ns.clone(), x.name.clone());
        let ann = s.annotations.get(&key);
        let mf = s.managed.get(&key);
        if ann.is_none() && mf.is_none() {
            continue;
        }
        let Ok(mut j) = Json::parse(&x.json) else {
            continue;
        };
        if let Json::Obj(top) = &mut j {
            if let Some((_, Json::Obj(m))) = top.iter_mut().find(|(k, _)| k == "metadata") {
                if let Some(ann) = ann {
                    let a = Json::Obj(
                        ann.iter()
                            .map(|(k, v)| (k.clone(), Json::Str(v.clone())))
                            .collect(),
                    );
                    m.retain(|(k, _)| k != "annotations");
                    m.push(("annotations".into(), a));
                }
                if let Some(mf) = mf {
                    m.retain(|(k, _)| k != "managedFields");
                    m.push(("managedFields".into(), crate::ssa::managed_json(mf)));
                }
                for (k, val) in m.iter_mut() {
                    if k == "resourceVersion" {
                        *val = Json::Str("0".into());
                    }
                }
            }
        }
        *x = view(&x.ns, &x.name, x.labels.clone(), j.to_string());
    }
    v
}

/// 普通写操作之后更新 managedFields（见 `ssa.rs`）。
fn record_fields(s: &mut State, req: &Req, kind: Kind, ns: &str, old: Option<&Json>, new: &Json) {
    let Some(name) = new.at(&["metadata", "name"]).and_then(Json::str) else {
        return;
    };
    let nsk = if kind.namespaced() { ns } else { "" };
    let key = (kind.name().to_string(), nsk.to_string(), name.to_string());
    let manager = crate::ssa::manager_of(req);
    let e = s.managed.entry(key.clone()).or_default();
    crate::ssa::record_update(
        e,
        old,
        new,
        &manager,
        crate::ssa::Keys::Builtin,
        kind.api(),
        unix_now(),
    );
    if e.is_empty() {
        s.managed.remove(&key);
    }
}

/// `kubectl apply --server-side`：按字段管理者合并，冲突回 409，对象不存在时创建。
fn server_side_apply(s: &mut State, req: &Req, kind: Kind, ns: &str, name: &str) -> Resp {
    if !kind.writable() {
        return status_err(
            405,
            "MethodNotAllowed",
            &format!("{} are read-only", kind.plural()),
        );
    }
    let Some(manager) = req.query.get("fieldManager").filter(|m| !m.is_empty()) else {
        return bad(
            "PATCH with application/apply-patch+yaml requires the fieldManager query parameter",
        );
    };
    let mut body = match parse_body(&req.body) {
        Ok(j) => j,
        Err(e) => return bad(&e),
    };
    match body.at(&["metadata", "name"]).and_then(Json::str) {
        Some(n) if n != name => {
            return bad(&format!(
                "the name of the object ({n}) does not match the name on the URL ({name})"
            ))
        }
        Some(_) => {}
        None => {
            if let Json::Obj(top) = &mut body {
                match top.iter_mut().find(|(k, _)| k == "metadata") {
                    Some((_, Json::Obj(m))) => m.push(("name".into(), Json::Str(name.into()))),
                    _ => top.push((
                        "metadata".into(),
                        Json::Obj(vec![("name".into(), Json::Str(name.into()))]),
                    )),
                }
            }
        }
    }
    let nsk = if kind.namespaced() { ns } else { "" };
    let key = (kind.name().to_string(), nsk.to_string(), name.to_string());
    let nsq = kind.namespaced().then_some(ns);
    let cur = find_view(s, kind, nsq, name).and_then(|v| Json::parse(&v.json).ok());
    let force = req.query.get("force").map(String::as_str) == Some("true");
    let mut entries = s.managed.get(&key).cloned().unwrap_or_default();
    let merged = match crate::ssa::apply(
        &mut entries,
        cur.as_ref(),
        &body,
        manager,
        force,
        crate::ssa::Keys::Builtin,
        kind.api(),
        unix_now(),
    ) {
        Ok(m) => m,
        Err(c) => return Resp::json(409, crate::ssa::conflict_status(&c)),
    };
    let mut merged = merged;
    if let Err(r) = crate::webhook::at_store(
        crate::webhook::Attrs::builtin(
            kind,
            ns,
            name,
            if cur.is_some() { "UPDATE" } else { "CREATE" },
        ),
        Some(&mut merged),
        cur.as_ref(),
    ) {
        return r;
    }
    let (res, code) = match &cur {
        None => (create(s, kind, ns, &merged), 201),
        Some(old) => {
            let mut m = merged.clone();
            sync_env(old, &mut m);
            (update(s, kind, ns, name, &m), 200)
        }
    };
    if let Err(f) = res {
        return fail_resp(f);
    }
    set_annotations(s, kind, nsk, &merged);
    s.managed.insert(key, entries);
    Resp::json(
        code,
        find_view(s, kind, nsq, name)
            .map(|v| v.json)
            .unwrap_or_default(),
    )
}

/// 记下（或清掉）对象的 metadata.annotations。
fn set_annotations(s: &mut State, kind: Kind, ns: &str, j: &Json) {
    let Some(name) = j.at(&["metadata", "name"]).and_then(Json::str) else {
        return;
    };
    let key = (kind.name().to_string(), ns.to_string(), name.to_string());
    let ann = labels_of(j.at(&["metadata", "annotations"]));
    if ann.is_empty() {
        s.annotations.remove(&key);
    } else {
        s.annotations.insert(key, ann);
    }
}

fn views_raw(s: &State, kind: Kind, ns: Option<&str>) -> Vec<View> {
    let in_ns = |x: &str| ns.map_or(true, |n| n == x);
    match kind {
        Kind::PersistentVolumeClaim => s
            .pvcs
            .values()
            .filter(|c| in_ns(&c.meta.namespace))
            .map(|c| {
                view(
                    &c.meta.namespace,
                    &c.meta.name,
                    c.meta.labels.clone(),
                    crate::storage::pvc_json(c, s),
                )
            })
            .collect(),
        Kind::PersistentVolume => s
            .pvs
            .values()
            .map(|p| view("", &p.name, p.labels.clone(), crate::storage::pv_json(p)))
            .collect(),
        Kind::StorageClass => s
            .storage_classes
            .values()
            .map(|c| view("", &c.name, c.labels.clone(), crate::storage::class_json(c)))
            .collect(),
        Kind::PodDisruptionBudget => s
            .pdbs
            .values()
            .filter(|p| in_ns(&p.meta.namespace))
            .map(|p| {
                view(
                    &p.meta.namespace,
                    &p.meta.name,
                    p.meta.labels.clone(),
                    crate::pdb::to_json(s, p),
                )
            })
            .collect(),
        Kind::CertificateSigningRequest => s
            .csrs
            .values()
            .map(|c| {
                view(
                    "",
                    &c.meta.name,
                    c.meta.labels.clone(),
                    crate::certs::to_json(c),
                )
            })
            .collect(),
        Kind::PriorityClass => crate::priority::all(s)
            .iter()
            .map(|c| {
                view(
                    "",
                    &c.meta.name,
                    c.meta.labels.clone(),
                    crate::priority::to_json(c),
                )
            })
            .collect(),
        Kind::ReplicaSet => crate::replicaset::all(s, ns)
            .into_iter()
            .map(|r| view(&r.ns, &r.name, r.labels, r.json))
            .collect(),
        Kind::ResourceQuota => s
            .quotas
            .values()
            .filter(|q| in_ns(&q.meta.namespace))
            .map(|q| {
                view(
                    &q.meta.namespace,
                    &q.meta.name,
                    q.meta.labels.clone(),
                    q.to_json(s),
                )
            })
            .collect(),
        Kind::LimitRange => s
            .limitranges
            .values()
            .filter(|l| in_ns(&l.meta.namespace))
            .map(|l| {
                view(
                    &l.meta.namespace,
                    &l.meta.name,
                    l.meta.labels.clone(),
                    l.to_json(),
                )
            })
            .collect(),
        Kind::Ingress => s
            .ingresses
            .values()
            .filter(|i| in_ns(&i.meta.namespace))
            .map(|i| {
                view(
                    &i.meta.namespace,
                    &i.meta.name,
                    i.meta.labels.clone(),
                    i.to_json(),
                )
            })
            .collect(),
        Kind::ControllerRevision => s
            .revisions
            .iter()
            .filter(|((ns, _, _), _)| in_ns(ns))
            .flat_map(|(k, revs)| {
                revs.iter().map(move |r| {
                    let mut labels = r.template.labels.clone();
                    labels.push((
                        "controller-revision-hash".into(),
                        crate::revision::name(&k.2, &r.hash),
                    ));
                    view(
                        &k.0,
                        &crate::revision::name(&k.2, &r.hash),
                        labels,
                        crate::revision::to_json(
                            k,
                            r,
                            &crate::uid::of(s, &k.1, &k.0, &k.2).unwrap_or_default(),
                        ),
                    )
                })
            })
            .collect(),
        Kind::IngressClass => vec![view(
            "",
            crate::ingress::CLASS,
            vec![],
            crate::ingress::class_json(),
        )],
        Kind::NetworkPolicy => s
            .netpols
            .values()
            .filter(|p| in_ns(&p.meta.namespace))
            .map(|p| {
                view(
                    &p.meta.namespace,
                    &p.meta.name,
                    p.meta.labels.clone(),
                    p.to_json(),
                )
            })
            .collect(),
        // 每个地址族一个：`<svc>-ak`（IPv4）、`<svc>-ak6`（IPv6，双栈和只要 IPv6 的 Service）
        Kind::EndpointSlice => s
            .services
            .values()
            .filter(|v| in_ns(&v.meta.namespace))
            .flat_map(|v| {
                crate::dualstack::slices(v)
                    .into_iter()
                    .map(move |(name, f)| {
                        view(
                            &v.meta.namespace,
                            &name,
                            vec![("kubernetes.io/service-name".into(), v.meta.name.clone())],
                            crate::dualstack::slice_json(s, v, f),
                        )
                    })
            })
            .collect(),
        Kind::Endpoints => s
            .services
            .values()
            .filter(|v| in_ns(&v.meta.namespace))
            .map(|v| {
                view(
                    &v.meta.namespace,
                    &v.meta.name,
                    v.meta.labels.clone(),
                    crate::netsvc::endpoints_json(s, v),
                )
            })
            .collect(),
        Kind::Lease => crate::lease::all(s, ns)
            .into_iter()
            .map(|(n, m, l, j)| view(&n, &m, l, j))
            .collect(),
        Kind::Pod => s
            .tasks
            .values()
            .filter(|t| in_ns(&t.meta.namespace))
            .map(|t| {
                view(
                    &t.meta.namespace,
                    &t.meta.name,
                    t.meta.labels.clone(),
                    // 带上临时容器（ephemeral.rs）
                    pod_json_in(s, t),
                )
            })
            .collect(),
        Kind::Node => s
            .nodes
            .values()
            .map(|n| view("", &n.name, node_labels(n), node_json(n)))
            .collect(),
        Kind::Namespace => namespaces(s)
            .into_iter()
            .map(|n| {
                let labels = ns_labels(s, &n);
                let created = s.namespaces.get(&n).map(|x| x.created).unwrap_or(0);
                let raw = Obj::new()
                    .s("apiVersion", "v1")
                    .s("kind", "Namespace")
                    .raw(
                        "metadata",
                        &Obj::new()
                            .s("name", &n)
                            .s("uid", &crate::uid::namespace(s, &n))
                            .s("resourceVersion", "0")
                            .s("creationTimestamp", &crate::k8s::rfc3339(created))
                            .raw("labels", &crate::k8s::labels_json(&labels))
                            .finish(),
                    )
                    .raw("spec", r#"{"finalizers":["kubernetes"]}"#)
                    .raw("status", r#"{"phase":"Active"}"#)
                    .finish();
                view("", &n, labels, raw)
            })
            .collect(),
        Kind::Job => s
            .jobs
            .values()
            .filter(|j| in_ns(&j.meta.namespace))
            .map(|j| {
                view(
                    &j.meta.namespace,
                    &j.meta.name,
                    j.meta.labels.clone(),
                    job_json(j),
                )
            })
            .collect(),
        Kind::Deployment => s
            .deployments
            .values()
            .filter(|d| in_ns(&d.meta.namespace))
            .map(|d| {
                let (ok, f) = deployment_counts(s, d);
                view(
                    &d.meta.namespace,
                    &d.meta.name,
                    d.meta.labels.clone(),
                    deployment_json(d, ok, f),
                )
            })
            .collect(),
        Kind::ConfigMap => s
            .configmaps
            .values()
            .filter(|c| in_ns(&c.meta.namespace))
            .map(|c| {
                view(
                    &c.meta.namespace,
                    &c.meta.name,
                    c.meta.labels.clone(),
                    configmap_json(c),
                )
            })
            .collect(),
        Kind::Event => s
            .events
            .iter()
            .filter_map(|e| {
                let j = event_json(e)?;
                let ns = j.1;
                in_ns(&ns).then(|| view(&ns, &j.0, vec![], j.2))
            })
            .collect(),
        Kind::EventV1 => s
            .events
            .iter()
            .filter_map(|e| {
                let (name, ns, j) = event_json(e)?;
                in_ns(&ns).then(|| view(&ns, &name, vec![], event_v1_json(&j)))
            })
            .collect(),
        Kind::ServiceAccount => {
            let mut v: Vec<View> = s
                .serviceaccounts
                .values()
                .filter(|a| in_ns(&a.meta.namespace))
                .map(|a| {
                    view(
                        &a.meta.namespace,
                        &a.meta.name,
                        a.meta.labels.clone(),
                        crate::serviceaccount::sa_json(a),
                    )
                })
                .collect();
            // 每个命名空间都有隐含的 default
            for n in namespaces(s).into_iter().filter(|n| in_ns(n)) {
                if !s
                    .serviceaccounts
                    .contains_key(&(n.clone(), crate::serviceaccount::DEFAULT.into()))
                {
                    let a = crate::serviceaccount::lookup(s, &n, crate::serviceaccount::DEFAULT)
                        .unwrap();
                    v.push(view(
                        &n,
                        &a.meta.name,
                        vec![],
                        crate::serviceaccount::sa_json(&a),
                    ));
                }
            }
            v
        }
        Kind::DaemonSet => s
            .daemonsets
            .values()
            .filter(|d| in_ns(&d.meta.namespace))
            .map(|d| {
                view(
                    &d.meta.namespace,
                    &d.meta.name,
                    d.meta.labels.clone(),
                    d.to_json(s),
                )
            })
            .collect(),
        Kind::StatefulSet => s
            .statefulsets
            .values()
            .filter(|d| in_ns(&d.meta.namespace))
            .map(|d| {
                view(
                    &d.meta.namespace,
                    &d.meta.name,
                    d.meta.labels.clone(),
                    d.to_json(s),
                )
            })
            .collect(),
        Kind::CronJob => s
            .cronjobs
            .values()
            .filter(|d| in_ns(&d.meta.namespace))
            .map(|d| {
                view(
                    &d.meta.namespace,
                    &d.meta.name,
                    d.meta.labels.clone(),
                    d.to_json(s),
                )
            })
            .collect(),
        Kind::Service => s
            .services
            .values()
            .filter(|c| in_ns(&c.meta.namespace))
            .map(|c| {
                view(
                    &c.meta.namespace,
                    &c.meta.name,
                    c.meta.labels.clone(),
                    service_json(s, c),
                )
            })
            .collect(),
        Kind::Role | Kind::ClusterRole => s
            .roles
            .values()
            .filter(|r| {
                r.meta.namespace.is_empty() == (kind == Kind::ClusterRole)
                    && in_ns(&r.meta.namespace)
            })
            .map(|r| {
                view(
                    &r.meta.namespace,
                    &r.meta.name,
                    r.meta.labels.clone(),
                    crate::auth::role_json(r),
                )
            })
            .collect(),
        Kind::RoleBinding | Kind::ClusterRoleBinding => s
            .bindings
            .values()
            .filter(|b| {
                b.meta.namespace.is_empty() == (kind == Kind::ClusterRoleBinding)
                    && in_ns(&b.meta.namespace)
            })
            .map(|b| {
                view(
                    &b.meta.namespace,
                    &b.meta.name,
                    b.meta.labels.clone(),
                    crate::auth::binding_json(b),
                )
            })
            .collect(),
        Kind::Secret => s
            .secrets
            .values()
            .filter(|c| in_ns(&c.meta.namespace))
            .map(|c| {
                view(
                    &c.meta.namespace,
                    &c.meta.name,
                    c.meta.labels.clone(),
                    secret_json(c),
                )
            })
            .collect(),
    }
}

fn find_view(s: &State, kind: Kind, ns: Option<&str>, name: &str) -> Option<View> {
    views(s, kind, ns).into_iter().find(|v| v.name == name)
}

/// 事件流里的一条转成 v1 Event：(名字, 命名空间, JSON)。和对象无关的事件不出现在这里（原生 /events 仍有）。
fn event_json(e: &crate::state::Event) -> Option<(String, String, String)> {
    let o = match &e.obj {
        Some(o) => o.clone(),
        None if e.node != "control-plane" && !e.node.is_empty() => {
            crate::state::ObjRef::node(&e.node)
        }
        None => return None,
    };
    // 集群级对象（节点）的事件和 k8s 一样放在 default 命名空间
    let ns = if o.ns.is_empty() {
        "default".to_string()
    } else {
        o.ns.clone()
    };
    let name = format!("{}.{:016x}", o.name, e.id);
    let (reason, warning) = match e.point.as_str() {
        "task.bind" => ("Scheduled", false),
        "pod.create" => ("Created", false),
        "pod.delete" => ("Killing", false),
        "task.requeue" => ("Requeued", true),
        "pod.unschedulable" => ("FailedScheduling", true),
        "pod.config_error" => ("Failed", true),
        "image.failed" => ("Failed", true),
        "image.backoff" => ("BackOff", true),
        "task.exit" if e.text.starts_with("agent failed") => ("Failed", true),
        "task.exit" => ("Completed", false),
        "api" => ("APICall", false),
        "ask" => ("Ask", false),
        "notify" => ("Notify", false),
        "service.call" => ("ServiceCall", false),
        "job.finish" if e.text.contains(" Failed ") => ("BackoffLimitExceeded", true),
        "job.finish" => ("Completed", false),
        "cronjob.run" => ("SuccessfulCreate", false),
        "cronjob.skip" => ("JobAlreadyActive", true),
        "node.up" => ("NodeReady", false),
        "node.down" => ("NodeNotReady", true),
        "node.rejected" => ("Rejected", true),
        // 外部 CSI 驱动（csi/）的失败事件
        p if crate::csi::WARNING_REASONS.contains(&p) => (p, true),
        p if crate::hpa::WARNING_REASONS.contains(&p) => (p, true),
        p if crate::jobx::WARNING_REASONS.contains(&p) => (p, true),
        "Unhealthy" | "FailedPreStopHook" | "FailedPostStartHook" => (e.point.as_str(), true),
        p => (p, false),
    };
    let ts = crate::k8s::rfc3339(e.ts);
    let first = crate::k8s::rfc3339(e.first_ts);
    let mut io = Obj::new().s("kind", &o.kind);
    // kubectl events --for 按 involvedObject.apiVersion 选
    if let Some(av) = kind_api_version(&o.kind) {
        io = io.s("apiVersion", &av);
    }
    let mut io = io.s("name", &o.name).s("uid", &o.uid);
    if !o.ns.is_empty() {
        io = io.s("namespace", &o.ns);
    }
    let j = Obj::new()
        .s("apiVersion", "v1")
        .s("kind", "Event")
        .raw(
            "metadata",
            &Obj::new()
                .s("name", &name)
                .s("namespace", &ns)
                .s("uid", &crate::uid::event(e.id))
                .s("resourceVersion", &e.seq.to_string())
                .s("creationTimestamp", &first)
                .finish(),
        )
        .raw("involvedObject", &io.finish())
        .s("reason", reason)
        .s("message", &e.text)
        .s("type", if warning { "Warning" } else { "Normal" })
        .raw(
            "source",
            &Obj::new()
                .s("component", &e.source)
                .s("host", &e.node)
                .finish(),
        )
        .s("firstTimestamp", &first)
        .s("lastTimestamp", &ts)
        .n("count", e.count)
        .s("reportingComponent", &e.source)
        .s("reportingInstance", &e.node)
        .finish();
    Some((name, ns, j))
}

/// v1 Event 换成 events.k8s.io/v1 的字段：involvedObject → regarding，message → note，
/// source → reportingController / reportingInstance，count > 1 时有 series。
fn event_v1_json(core: &str) -> String {
    let j = Json::parse(core).unwrap_or(Json::Null);
    let g = |k: &str| j.get(k).and_then(Json::str).unwrap_or("").to_string();
    let count = j.get("count").and_then(Json::u64).unwrap_or(1);
    let last = g("lastTimestamp");
    let micro = |t: &str| t.replace('Z', ".000000Z");
    let mut o = Obj::new()
        .s("apiVersion", "events.k8s.io/v1")
        .s("kind", "Event")
        .raw(
            "metadata",
            &j.get("metadata")
                .map(Json::to_string)
                .unwrap_or("{}".into()),
        )
        .s("eventTime", &micro(&g("firstTimestamp")))
        .s("reportingController", &g("reportingComponent"))
        .s("reportingInstance", &g("reportingInstance"))
        .s("action", &g("reason"))
        .s("reason", &g("reason"))
        .raw(
            "regarding",
            &j.get("involvedObject")
                .map(Json::to_string)
                .unwrap_or("{}".into()),
        )
        .s("note", &g("message"))
        .s("type", &g("type"));
    if count > 1 {
        o = o.raw(
            "series",
            &Obj::new()
                .n("count", count)
                .s("lastObservedTime", &micro(&last))
                .finish(),
        );
    }
    o.finish()
}

// ------------------------------------------------------------------ 响应

pub fn status_err(code: u16, reason: &str, msg: &str) -> Resp {
    Resp::json(
        code,
        Obj::new()
            .s("apiVersion", "v1")
            .s("kind", "Status")
            .s("status", "Failure")
            .s("reason", reason)
            .s("message", msg)
            .n("code", code)
            .finish(),
    )
}

fn bad(msg: &str) -> Resp {
    status_err(400, "BadRequest", msg)
}

fn not_found(kind: Kind, name: &str) -> Resp {
    status_err(
        404,
        "NotFound",
        &format!("{} \"{name}\" not found", kind.plural()),
    )
}

fn invalid(msg: &str) -> Resp {
    status_err(422, "Invalid", msg)
}

/// 请求体：JSON 或 YAML。
// ------------------------------------------------------------------ protobuf（只为 kubectl auth can-i）

/// 读一个 protobuf 消息的字段：(字段号, 值)；只保留长度前缀的字段（字符串和子消息），其余跳过。
fn pb_fields(mut b: &[u8]) -> Result<Vec<(u64, &[u8])>, String> {
    fn varint(b: &mut &[u8]) -> Result<u64, String> {
        let mut v = 0u64;
        for i in 0..10 {
            let (&c, rest) = b.split_first().ok_or("truncated protobuf")?;
            *b = rest;
            v |= ((c & 0x7f) as u64) << (7 * i);
            if c & 0x80 == 0 {
                return Ok(v);
            }
        }
        Err("bad varint".into())
    }
    let mut out = Vec::new();
    while !b.is_empty() {
        let key = varint(&mut b)?;
        match key & 7 {
            0 => {
                varint(&mut b)?;
            }
            1 => b = b.get(8..).ok_or("truncated protobuf")?,
            5 => b = b.get(4..).ok_or("truncated protobuf")?,
            2 => {
                let n = varint(&mut b)? as usize;
                let v = b.get(..n).ok_or("truncated protobuf")?;
                out.push((key >> 3, v));
                b = &b[n..];
            }
            w => return Err(format!("unsupported protobuf wire type {w}")),
        }
    }
    Ok(out)
}

/// k8s 的 protobuf 信封（`k8s\0` + runtime.Unknown）里取出 SelfSubjectAccessReview，转成 JSON 形状。
fn ssar_from_protobuf(body: &[u8]) -> Result<Json, String> {
    let rest = body
        .strip_prefix(b"k8s\0")
        .ok_or("protobuf body without the k8s envelope")?;
    let raw = pb_fields(rest)?
        .into_iter()
        .find(|(n, _)| *n == 2)
        .map(|(_, v)| v)
        .ok_or("empty protobuf envelope")?;
    let spec = pb_fields(raw)?
        .into_iter()
        .find(|(n, _)| *n == 2)
        .map(|(_, v)| v)
        .unwrap_or(&[]);
    let attrs = pb_fields(spec)?
        .into_iter()
        .find(|(n, _)| *n == 1)
        .map(|(_, v)| v)
        .unwrap_or(&[]);
    let names = [
        "",
        "namespace",
        "verb",
        "group",
        "version",
        "resource",
        "subresource",
        "name",
    ];
    let mut ra = Vec::new();
    for (n, v) in pb_fields(attrs)? {
        if let Some(k) = names.get(n as usize).filter(|k| !k.is_empty()) {
            ra.push((
                k.to_string(),
                Json::Str(String::from_utf8_lossy(v).into_owned()),
            ));
        }
    }
    Ok(Json::Obj(vec![(
        "spec".into(),
        Json::Obj(vec![("resourceAttributes".into(), Json::Obj(ra))]),
    )]))
}

pub fn parse_body(body: &str) -> Result<Json, String> {
    let t = body.trim_start();
    if t.starts_with('{') || t.starts_with('[') {
        Json::parse(body)
    } else {
        yaml::parse(body)
    }
}

pub(crate) fn age(ts: u64) -> String {
    let d = unix_now().saturating_sub(ts);
    if d < 120 {
        format!("{d}s")
    } else if d < 7200 {
        format!("{}m", d / 60)
    } else {
        format!("{}h", d / 3600)
    }
}

/// 表格里一格内的空格（表格按空白分列，这个字符在分列后换回空格）。
const CELL_SPACE: char = '\u{1f}';

fn table(s: &State, kind: Kind, items: &[View]) -> String {
    let keys: Vec<(&str, &str)> = items
        .iter()
        .map(|v| (v.ns.as_str(), v.name.as_str()))
        .collect();
    let mut o = String::new();
    match kind {
        Kind::ReplicaSet => {
            let _ = writeln!(
                o,
                "{:<10} {:<34} {:>7} {:>7} {:>5} {:>5}",
                "NAMESPACE", "NAME", "DESIRED", "CURRENT", "READY", "AGE"
            );
            for r in crate::replicaset::all(s, None)
                .iter()
                .filter(|r| keys.contains(&(r.ns.as_str(), r.name.as_str())))
            {
                let _ = writeln!(
                    o,
                    "{:<10} {:<34} {:>7} {:>7} {:>5} {:>5}",
                    r.ns,
                    r.name,
                    r.desired,
                    r.current,
                    r.ready,
                    age(r.created)
                );
            }
        }
        Kind::ResourceQuota => {
            let _ = writeln!(
                o,
                "{:<10} {:<20} {:>5}   {:<40} LIMIT",
                "NAMESPACE", "NAME", "AGE", "REQUEST"
            );
            for v in items {
                if let Some(q) = s.quotas.get(&(v.ns.clone(), v.name.clone())) {
                    let (req, lim) = q.columns(s);
                    let _ = writeln!(
                        o,
                        "{:<10} {:<20} {:>5}   {:<40} {}",
                        v.ns,
                        v.name,
                        age(q.created),
                        if req.is_empty() {
                            "-".into()
                        } else {
                            req.replace(' ', "")
                        },
                        if lim.is_empty() {
                            "-".into()
                        } else {
                            lim.replace(' ', "")
                        }
                    );
                }
            }
        }
        Kind::LimitRange => {
            let _ = writeln!(o, "{:<10} {:<20} CREATED-AT", "NAMESPACE", "NAME");
            for v in items {
                if let Some(l) = s.limitranges.get(&(v.ns.clone(), v.name.clone())) {
                    let _ = writeln!(
                        o,
                        "{:<10} {:<20} {}",
                        v.ns,
                        v.name,
                        crate::k8s::rfc3339(l.created)
                    );
                }
            }
        }
        Kind::Ingress => {
            let _ = writeln!(
                o,
                "{:<10} {:<24} {:<8} {:<32} {:<16} {:<8} {:>5}",
                "NAMESPACE", "NAME", "CLASS", "HOSTS", "ADDRESS", "PORTS", "AGE"
            );
            let addr = crate::ingress::ADDRESS.lock().unwrap().clone();
            for i in s
                .ingresses
                .values()
                .filter(|i| keys.contains(&(i.meta.namespace.as_str(), i.meta.name.as_str())))
            {
                let address = match (&addr, i.ours()) {
                    (Some(a), true) => a
                        .rsplit_once(':')
                        .map(|(h, _)| if h == "0.0.0.0" { "127.0.0.1" } else { h })
                        .unwrap_or(a)
                        .to_string(),
                    _ => "<none>".into(),
                };
                let ports = if i.tls.is_empty() { "80" } else { "80,443" };
                let _ = writeln!(
                    o,
                    "{:<10} {:<24} {:<8} {:<32} {:<16} {:<8} {:>5}",
                    i.meta.namespace,
                    i.meta.name,
                    i.class.as_deref().unwrap_or("<none>"),
                    i.hosts(),
                    address,
                    ports,
                    age(i.created)
                );
            }
        }
        Kind::ControllerRevision => {
            let _ = writeln!(
                o,
                "{:<10} {:<36} {:<32} {:>8} {:>5}",
                "NAMESPACE", "NAME", "CONTROLLER", "REVISION", "AGE"
            );
            for ((ns, kind, owner), revs) in &s.revisions {
                for r in revs {
                    let name = crate::revision::name(owner, &r.hash);
                    if !keys.contains(&(ns.as_str(), name.as_str())) {
                        continue;
                    }
                    let _ = writeln!(
                        o,
                        "{:<10} {:<36} {:<32} {:>8} {:>5}",
                        ns,
                        name,
                        format!("{}.apps/{owner}", kind.to_lowercase()),
                        r.num,
                        age(r.created)
                    );
                }
            }
        }
        Kind::IngressClass => {
            let _ = writeln!(
                o,
                "{:<12} {:<20} {:<12} {:>5}",
                "NAME", "CONTROLLER", "PARAMETERS", "AGE"
            );
            let _ = writeln!(
                o,
                "{:<12} {:<20} {:<12} {:>5}",
                crate::ingress::CLASS,
                "ak.agent/akd",
                "<none>",
                "-"
            );
        }
        Kind::NetworkPolicy => {
            let _ = writeln!(
                o,
                "{:<10} {:<24} {:<28} {:<16} {:>5}",
                "NAMESPACE", "NAME", "POD-SELECTOR", "TYPES", "AGE"
            );
            for p in s
                .netpols
                .values()
                .filter(|p| keys.contains(&(p.meta.namespace.as_str(), p.meta.name.as_str())))
            {
                let (sel, types) = crate::netpol::table_row(p);
                let _ = writeln!(
                    o,
                    "{:<10} {:<24} {:<28} {:<16} {:>5}",
                    p.meta.namespace,
                    p.meta.name,
                    sel,
                    types,
                    age(p.created)
                );
            }
        }
        Kind::EndpointSlice => {
            let _ = writeln!(
                o,
                "{:<10} {:<24} {:<12} {:<8} {:<40} {:>5}",
                "NAMESPACE", "NAME", "ADDRESSTYPE", "PORTS", "ENDPOINTS", "AGE"
            );
            for v in items {
                let Some((svc, fam)) = crate::dualstack::slice_owner(&v.name)
                    .and_then(|(n, f)| Some((s.services.get(&(v.ns.clone(), n.to_string()))?, f)))
                else {
                    continue;
                };
                let eps = crate::netsvc::endpoints(s, &v.ns, svc);
                let ips = crate::dualstack::slice_ips(s, svc, fam);
                let port = eps
                    .first()
                    .map(|e| e.3.to_string())
                    .unwrap_or("<unset>".into());
                let _ = writeln!(
                    o,
                    "{:<10} {:<24} {:<12} {:<8} {:<40} {:>5}",
                    v.ns,
                    v.name,
                    fam.name(),
                    port,
                    if ips.is_empty() {
                        "<unset>".into()
                    } else {
                        ips.join(",")
                    },
                    age(svc.created)
                );
            }
        }
        Kind::Endpoints => {
            let _ = writeln!(
                o,
                "{:<10} {:<20} {:<40} {:>5}",
                "NAMESPACE", "NAME", "ENDPOINTS", "AGE"
            );
            for v in s
                .services
                .values()
                .filter(|v| keys.contains(&(v.meta.namespace.as_str(), v.meta.name.as_str())))
            {
                let eps: Vec<String> = crate::netsvc::endpoints(s, &v.meta.namespace, v)
                    .into_iter()
                    .map(|(_, _, ip, port)| format!("{ip}:{port}"))
                    .collect();
                let e = if eps.is_empty() {
                    "<none>".to_string()
                } else {
                    eps.join(",")
                };
                let _ = writeln!(
                    o,
                    "{:<10} {:<20} {:<40} {:>5}",
                    v.meta.namespace,
                    v.meta.name,
                    e,
                    age(v.created)
                );
            }
        }
        Kind::Lease => {
            let _ = writeln!(
                o,
                "{:<16} {:<24} {:<24} {:>5}",
                "NAMESPACE", "NAME", "HOLDER", "AGE"
            );
            for v in items {
                let j = Json::parse(&v.json).unwrap_or(Json::Null);
                let holder = j
                    .at(&["spec", "holderIdentity"])
                    .and_then(Json::str)
                    .unwrap_or("<none>")
                    .to_string();
                let created = if v.ns == crate::lease::NODE_LEASE_NS {
                    s.nodes.get(&v.name).map(|n| n.joined).unwrap_or(0)
                } else {
                    s.leases
                        .get(&(v.ns.clone(), v.name.clone()))
                        .map(|l| l.created)
                        .unwrap_or(0)
                };
                let _ = writeln!(
                    o,
                    "{:<16} {:<24} {:<24} {:>5}",
                    v.ns,
                    v.name,
                    holder,
                    age(created)
                );
            }
        }
        Kind::PodDisruptionBudget => {
            let _ = writeln!(
                o,
                "{:<10} {:<20} {:<14} {:<16} {:<20} {:>5}",
                "NAMESPACE",
                "NAME",
                format!("MIN{CELL_SPACE}AVAILABLE"),
                format!("MAX{CELL_SPACE}UNAVAILABLE"),
                format!("ALLOWED{CELL_SPACE}DISRUPTIONS"),
                "AGE"
            );
            for p in s
                .pdbs
                .values()
                .filter(|p| keys.contains(&(p.meta.namespace.as_str(), p.meta.name.as_str())))
            {
                let (min, max) = if p.budget.0 {
                    (p.budget.1.clone(), "N/A".to_string())
                } else {
                    ("N/A".to_string(), p.budget.1.clone())
                };
                let _ = writeln!(
                    o,
                    "{:<10} {:<20} {:<14} {:<16} {:<20} {:>5}",
                    p.meta.namespace,
                    p.meta.name,
                    min,
                    max,
                    crate::pdb::status(s, p).3,
                    age(p.created)
                );
            }
        }
        Kind::CertificateSigningRequest => {
            let _ = writeln!(
                o,
                "{:<20} {:>5} {:<40} {:<28} {:<18} {}",
                "NAME", "AGE", "SIGNERNAME", "REQUESTOR", "REQUESTEDDURATION", "CONDITION"
            );
            for c in s
                .csrs
                .values()
                .filter(|c| items.iter().any(|v| v.name == c.meta.name))
            {
                let _ = writeln!(
                    o,
                    "{:<20} {:>5} {:<40} {:<28} {:<18} {}",
                    c.meta.name,
                    age(c.created),
                    c.signer,
                    c.username,
                    crate::certs::duration_text(c),
                    crate::certs::condition_text(c)
                );
            }
        }
        Kind::PriorityClass => {
            let _ = writeln!(
                o,
                "{:<26} {:>12} {:<15} {:>5} {}",
                "NAME", "VALUE", "GLOBAL-DEFAULT", "AGE", "PREEMPTIONPOLICY"
            );
            for c in crate::priority::all(s)
                .iter()
                .filter(|c| items.iter().any(|v| v.name == c.meta.name))
            {
                let _ = writeln!(
                    o,
                    "{:<26} {:>12} {:<15} {:>5} {}",
                    c.meta.name,
                    c.value,
                    c.global_default,
                    if c.created == 0 {
                        "-".to_string()
                    } else {
                        age(c.created)
                    },
                    c.preemption
                );
            }
        }
        Kind::PersistentVolumeClaim | Kind::PersistentVolume | Kind::StorageClass => {
            let names: Vec<(String, String)> = items
                .iter()
                .map(|v| (v.ns.clone(), v.name.clone()))
                .collect();
            for l in crate::storage::table(s, kind.name(), &names) {
                let _ = writeln!(o, "{l}");
            }
        }
        Kind::Pod => {
            let _ = writeln!(
                o,
                "{:<10} {:<26} {:<10} {:<12} {:>8} {:>9} {:>5}",
                "NAMESPACE", "NAME", "PHASE", "NODE", "ATTEMPTS", "FUEL", "AGE"
            );
            let pods: Vec<&Task> = s
                .tasks
                .values()
                .filter(|t| keys.contains(&(t.meta.namespace.as_str(), t.meta.name.as_str())))
                .collect();
            for t in pods {
                let _ = writeln!(
                    o,
                    "{:<10} {:<26} {:<10} {:<12} {:>8} {:>9} {:>5}",
                    t.meta.namespace,
                    t.meta.name,
                    if crate::lifecycle::terminating(t) {
                        "Terminating"
                    } else if t.phase == crate::state::Phase::Pending && !t.spec.gates.is_empty() {
                        "SchedulingGated"
                    } else {
                        t.phase.name()
                    },
                    t.node.as_deref().unwrap_or("<none>"),
                    t.attempts,
                    t.fuel_used,
                    age(t.created)
                );
            }
        }
        Kind::Job => {
            let _ = writeln!(
                o,
                "{:<24} {:<12} {:>6} {:>6} {:<10} {:>5}",
                "NAME", "COMPLETIONS", "ACTIVE", "FAILED", "STATUS", "AGE"
            );
            for j in s
                .jobs
                .values()
                .filter(|j| keys.contains(&(j.meta.namespace.as_str(), j.meta.name.as_str())))
            {
                let _ = writeln!(
                    o,
                    "{:<24} {:<12} {:>6} {:>6} {:<10} {:>5}",
                    j.meta.name,
                    format!("{}/{}", j.succeeded, j.completions),
                    j.active,
                    j.failed,
                    crate::jobx::status_word(j),
                    age(j.created)
                );
            }
        }
        Kind::Deployment => {
            let _ = writeln!(
                o,
                "{:<24} {:<8} {:>10} {:>8} {:>8} {:>11} {:>5}",
                "NAME", "READY", "UP-TO-DATE", "REVISION", "RUNS-OK", "RUNS-FAILED", "AGE"
            );
            for d in s
                .deployments
                .values()
                .filter(|d| keys.contains(&(d.meta.namespace.as_str(), d.meta.name.as_str())))
            {
                let (ok, f) = deployment_counts(s, d);
                let _ = writeln!(
                    o,
                    "{:<24} {:<8} {:>10} {:>8} {:>8} {:>11} {:>5}",
                    d.meta.name,
                    format!("{}/{}", d.running, d.replicas),
                    d.updated,
                    d.revision,
                    ok,
                    f,
                    age(d.created)
                );
            }
        }
        Kind::ConfigMap | Kind::Secret => {
            let _ = writeln!(
                o,
                "{:<10} {:<24} {:>5} {:>5}",
                "NAMESPACE", "NAME", "DATA", "AGE"
            );
            let rows: Vec<(String, String, usize, u64)> = if kind == Kind::ConfigMap {
                s.configmaps
                    .values()
                    .map(|c| {
                        (
                            c.meta.namespace.clone(),
                            c.meta.name.clone(),
                            c.data.len(),
                            c.created,
                        )
                    })
                    .collect()
            } else {
                s.secrets
                    .values()
                    .map(|c| {
                        (
                            c.meta.namespace.clone(),
                            c.meta.name.clone(),
                            c.data.len(),
                            c.created,
                        )
                    })
                    .collect()
            };
            for (ns, name, n, created) in rows
                .into_iter()
                .filter(|r| keys.contains(&(r.0.as_str(), r.1.as_str())))
            {
                let _ = writeln!(o, "{:<10} {:<24} {:>5} {:>5}", ns, name, n, age(created));
            }
        }
        Kind::Node => {
            let _ = writeln!(
                o,
                "{:<14} {:<12} {:>6} {:<12} {:<5} {:<5} {:<6} {:>5} {:<8}",
                "NAME", "STATUS", "MEM", "VMX", "VIRT", "L2", "NESTED", "HOOKS", "RUNNING"
            );
            for n in s
                .nodes
                .values()
                .filter(|n| keys.contains(&("", n.name.as_str())))
            {
                let _ = writeln!(
                    o,
                    "{:<14} {:<12} {:>5}M {:<12} {:<5} {:<5} {:<6} {:>5} {:<8}",
                    n.name,
                    if n.user.unschedulable {
                        format!("{},SchedulingDisabled", n.status())
                    } else {
                        n.status().to_string()
                    },
                    n.mem_mb,
                    n.vmx,
                    n.virt,
                    n.l2,
                    n.nested,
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
        }
        Kind::Event | Kind::EventV1 => {
            let _ = writeln!(
                o,
                "{:<20} {:<8} {:<20} {:<32} MESSAGE",
                "LAST-SEEN", "TYPE", "REASON", "OBJECT"
            );
            let (obj, msg) = if kind == Kind::Event {
                ("involvedObject", "message")
            } else {
                ("regarding", "note")
            };
            for v in items {
                let j = Json::parse(&v.json).unwrap_or(Json::Null);
                let g = |p: &[&str]| j.at(p).and_then(Json::str).unwrap_or("").to_string();
                let ev = s
                    .events
                    .iter()
                    .find(|e| v.name.ends_with(&format!(".{:016x}", e.id)));
                // 和 kubectl 一样：重复过的事件显示 "2m (x3 over 10m)"
                let seen = match ev {
                    Some(e) if e.count > 1 => {
                        format!("{} (x{} over {})", age(e.ts), e.count, age(e.first_ts))
                            .replace(' ', &CELL_SPACE.to_string())
                    }
                    Some(e) => age(e.ts),
                    None => age(0),
                };
                let _ = writeln!(
                    o,
                    "{:<20} {:<8} {:<20} {:<32} {}",
                    seen,
                    g(&["type"]),
                    g(&["reason"]),
                    format!("{}/{}", g(&[obj, "kind"]).to_lowercase(), g(&[obj, "name"])),
                    g(&[msg]).replace('\n', " ")
                );
            }
        }
        Kind::ServiceAccount => {
            let _ = writeln!(o, "{:<24} {:>7} {:>5}", "NAME", "SECRETS", "AGE");
            for v in items {
                let created = crate::serviceaccount::lookup(s, &v.ns, &v.name)
                    .map(|a| a.created)
                    .unwrap_or(0);
                let _ = writeln!(
                    o,
                    "{:<24} {:>7} {:>5}",
                    v.name,
                    0,
                    if created == 0 {
                        "-".into()
                    } else {
                        age(created)
                    }
                );
            }
        }
        Kind::DaemonSet => {
            let _ = writeln!(
                o,
                "{:<24} {:>7} {:>7} {:>5} {:>10} {:>8} {:>11} {:>5}",
                "NAME",
                "DESIRED",
                "CURRENT",
                "READY",
                "UP-TO-DATE",
                "RUNS-OK",
                "RUNS-FAILED",
                "AGE"
            );
            for d in s
                .daemonsets
                .values()
                .filter(|x| keys.contains(&(x.meta.namespace.as_str(), x.meta.name.as_str())))
            {
                let j = Json::parse(&d.to_json(s)).unwrap_or(Json::Null);
                let st = |k: &str| j.at(&["status", k]).and_then(Json::u64).unwrap_or(0);
                let _ = writeln!(
                    o,
                    "{:<24} {:>7} {:>7} {:>5} {:>10} {:>8} {:>11} {:>5}",
                    d.meta.name,
                    d.desired,
                    d.current,
                    d.ready,
                    d.updated,
                    st("completedRuns"),
                    st("failedRuns"),
                    age(d.created)
                );
            }
        }
        Kind::StatefulSet => {
            let _ = writeln!(
                o,
                "{:<24} {:<8} {:>8} {:>11} {:<30} {:>5}",
                "NAME", "READY", "RUNS-OK", "RUNS-FAILED", "PODS", "AGE"
            );
            for d in s
                .statefulsets
                .values()
                .filter(|x| keys.contains(&(x.meta.namespace.as_str(), x.meta.name.as_str())))
            {
                let j = Json::parse(&d.to_json(s)).unwrap_or(Json::Null);
                let st = |k: &str| j.at(&["status", k]).and_then(Json::u64).unwrap_or(0);
                let pods: Vec<String> = d
                    .sticky
                    .iter()
                    .map(|(i, n)| format!("{}-{i}@{n}", d.meta.name))
                    .collect();
                let _ = writeln!(
                    o,
                    "{:<24} {:<8} {:>8} {:>11} {:<30} {:>5}",
                    d.meta.name,
                    format!("{}/{}", d.ready, d.replicas),
                    st("completedRuns"),
                    st("failedRuns"),
                    if pods.is_empty() {
                        "-".into()
                    } else {
                        pods.join(",")
                    },
                    age(d.created)
                );
            }
        }
        Kind::CronJob => {
            let _ = writeln!(
                o,
                "{:<24} {:<16} {:<8} {:>6} {:>13} {:>5}",
                "NAME", "SCHEDULE", "SUSPEND", "ACTIVE", "LAST-SCHEDULE", "AGE"
            );
            for c in s
                .cronjobs
                .values()
                .filter(|x| keys.contains(&(x.meta.namespace.as_str(), x.meta.name.as_str())))
            {
                let j = Json::parse(&c.to_json(s)).unwrap_or(Json::Null);
                let active = j
                    .at(&["status", "active"])
                    .and_then(Json::arr)
                    .map(|a| a.len())
                    .unwrap_or(0);
                let _ = writeln!(
                    o,
                    "{:<24} {:<16} {:<8} {:>6} {:>13} {:>5}",
                    c.meta.name,
                    c.schedule_src,
                    c.suspend,
                    active,
                    c.last_schedule.map(age).unwrap_or_else(|| "-".into()),
                    age(c.created)
                );
            }
        }
        Kind::Service => {
            let _ = writeln!(
                o,
                "{:<10} {:<20} {:<12} {:<14} {:<12} {:<14} {:<24} {:<24} {:>5}",
                "NAMESPACE",
                "NAME",
                "TYPE",
                "CLUSTER-IP",
                "PORT(S)",
                "EXTERNAL-IP",
                "SELECTOR",
                "BACKENDS",
                "AGE"
            );
            // ExternalName 的 BACKENDS 列显示目标名字（kubectl 的 EXTERNAL-IP 列）
            for sv in s
                .services
                .values()
                .filter(|x| keys.contains(&(x.meta.namespace.as_str(), x.meta.name.as_str())))
            {
                let sel: Vec<String> = sv
                    .selector
                    .iter()
                    .map(|(k, v)| format!("{k}={v}"))
                    .collect();
                let b = service_backends(s, sv);
                let _ = writeln!(
                    o,
                    "{:<10} {:<20} {:<12} {:<14} {:<12} {:<14} {:<24} {:<24} {:>5}",
                    sv.meta.namespace,
                    sv.meta.name,
                    if sv.external_name.is_some() {
                        "ExternalName"
                    } else if sv.lb.is_some() {
                        "LoadBalancer"
                    } else if sv.node_port {
                        "NodePort"
                    } else {
                        "ClusterIP"
                    },
                    if sv.external_name.is_some() {
                        "<none>"
                    } else {
                        sv.cluster_ip.as_deref().unwrap_or("None")
                    },
                    crate::k8s::service_ports_text(&sv.ports),
                    crate::lb::external_ip_text(sv),
                    if sel.is_empty() {
                        "<none>".to_string()
                    } else {
                        sel.join(",")
                    },
                    if let Some(e) = &sv.external_name {
                        e.clone()
                    } else if b.is_empty() {
                        "<none>".into()
                    } else {
                        b.join(",")
                    },
                    age(sv.created)
                );
            }
        }
        Kind::Role | Kind::ClusterRole | Kind::RoleBinding | Kind::ClusterRoleBinding => {
            let _ = writeln!(o, "{:<10} NAME", "NAMESPACE");
            for v in items {
                let _ = writeln!(
                    o,
                    "{:<10} {}",
                    if v.ns.is_empty() { "-" } else { &v.ns },
                    v.name
                );
            }
        }
        Kind::Namespace => {
            let _ = writeln!(o, "{:<24} {:<8} AGE", "NAME", "STATUS");
            for v in items {
                let created = s.namespaces.get(&v.name).map(|x| x.created).unwrap_or(0);
                let a = if created == 0 {
                    "<unknown>".to_string()
                } else {
                    age(created)
                };
                let _ = writeln!(o, "{:<24} {:<8} {a}", v.name, "Active");
            }
        }
    }
    o
}

// ------------------------------------------------------------------ 创建与更新

type Fail = (u16, &'static str, String);

fn fail(code: u16, reason: &'static str, msg: impl Into<String>) -> Fail {
    (code, reason, msg.into())
}

fn exists(s: &State, kind: Kind, ns: &str, name: &str) -> bool {
    let k = (ns.to_string(), name.to_string());
    match kind {
        Kind::PersistentVolumeClaim => s.pvcs.contains_key(&k),
        Kind::PersistentVolume => s.pvs.contains_key(name),
        Kind::StorageClass => s.storage_classes.contains_key(name),
        Kind::PriorityClass => crate::priority::get(s, name).is_some(),
        Kind::CertificateSigningRequest => s.csrs.contains_key(name),
        Kind::PodDisruptionBudget => s.pdbs.contains_key(&k),
        Kind::Pod => s.find_pod(ns, name).is_some(),
        Kind::Job => s.jobs.contains_key(&k),
        Kind::Deployment => s.deployments.contains_key(&k),
        Kind::ReplicaSet => s.replicasets.contains_key(&k),
        Kind::NetworkPolicy => s.netpols.contains_key(&k),
        Kind::Ingress => s.ingresses.contains_key(&k),
        Kind::IngressClass => name == crate::ingress::CLASS,
        Kind::ControllerRevision => s.revisions.iter().any(|(k, revs)| {
            k.0 == ns
                && revs
                    .iter()
                    .any(|r| crate::revision::name(&k.2, &r.hash) == name)
        }),
        Kind::ResourceQuota => s.quotas.contains_key(&k),
        Kind::LimitRange => s.limitranges.contains_key(&k),
        Kind::Endpoints => s.services.contains_key(&k),
        Kind::EndpointSlice => crate::dualstack::slice_owner(name).is_some_and(|(n, f)| {
            s.services
                .get(&(ns.to_string(), n.to_string()))
                .is_some_and(|v| crate::dualstack::slices(v).iter().any(|x| x.1 == f))
        }),
        Kind::Lease => {
            s.leases.contains_key(&k)
                || (ns == crate::lease::NODE_LEASE_NS && s.nodes.contains_key(name))
        }
        Kind::ConfigMap => s.configmaps.contains_key(&k),
        Kind::Secret => s.secrets.contains_key(&k),
        Kind::Service => s.services.contains_key(&k),
        Kind::DaemonSet => s.daemonsets.contains_key(&k),
        Kind::ServiceAccount => s.serviceaccounts.contains_key(&k),
        Kind::Event | Kind::EventV1 => false,
        Kind::StatefulSet => s.statefulsets.contains_key(&k),
        Kind::CronJob => s.cronjobs.contains_key(&k),
        Kind::Role | Kind::ClusterRole => s.roles.contains_key(&k),
        Kind::RoleBinding | Kind::ClusterRoleBinding => s.bindings.contains_key(&k),
        Kind::Namespace => namespaces(s).iter().any(|n| n == name),
        _ => false,
    }
}

/// 命名空间名：DNS 标签（小写字母、数字、`-`，63 个字符以内）
fn valid_ns_name(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 63
        && n.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !n.starts_with('-')
        && !n.ends_with('-')
}

/// 删除命名空间：先删掉里面所有的对象（Pod、工作负载、配置、Service、卷声明、RBAC……），再删命名空间本身。
pub fn delete_namespace(s: &mut State, ns: &str) -> Result<usize, Fail> {
    if PROTECTED_NS.contains(&ns) {
        return Err(fail(
            403,
            "Forbidden",
            format!("namespaces \"{ns}\" is forbidden: this namespace may not be deleted"),
        ));
    }
    if !namespaces(s).iter().any(|n| n == ns) {
        return Err(fail(
            404,
            "NotFound",
            format!("namespaces \"{ns}\" not found"),
        ));
    }
    // 先删控制器，免得它们在删的过程中又补出 Pod
    let order = [
        Kind::CronJob,
        Kind::Job,
        Kind::Deployment,
        Kind::ReplicaSet,
        Kind::DaemonSet,
        Kind::StatefulSet,
        Kind::Pod,
        Kind::Ingress,
        Kind::Service,
        Kind::NetworkPolicy,
        Kind::ConfigMap,
        Kind::Secret,
        Kind::PersistentVolumeClaim,
        Kind::Lease,
        Kind::RoleBinding,
        Kind::Role,
        Kind::ServiceAccount,
        Kind::ResourceQuota,
        Kind::LimitRange,
    ];
    let mut n = 0;
    for kind in order {
        let names: Vec<String> = views_raw(s, kind, Some(ns))
            .into_iter()
            .filter(|v| v.ns == ns)
            .map(|v| v.name)
            .collect();
        for name in names {
            if delete(s, kind, ns, &name) {
                n += 1;
            }
        }
    }
    n += crate::crd::delete_namespace(s, ns);
    // 模型 harness 的会话、执行记录、账本（Pod 的已经跟着 Pod 删了，这里是命名空间和模型的）
    crate::hstore::on_namespace_deleted(s, ns);
    s.namespaces.remove(ns);
    crate::netpol::sync_ns_labels(s);
    s.event(
        "control-plane",
        "namespace-controller",
        "namespace.delete",
        &format!("{ns}: deleted with {n} object(s)"),
    );
    Ok(n)
}

/// 建对象；成功时新对象（和它顺带建的对象）马上分到 uid，回答里就有。
fn create(s: &mut State, kind: Kind, ns: &str, j: &Json) -> Result<(), Fail> {
    let r = create_inner(s, kind, ns, j);
    if r.is_ok() {
        crate::uid::ensure(s);
    }
    r
}

fn create_inner(s: &mut State, kind: Kind, ns: &str, j: &Json) -> Result<(), Fail> {
    let meta = meta_of(j, kind.name(), ns).map_err(|e| fail(400, "BadRequest", e))?;
    if exists(s, kind, ns, &meta.name) {
        return Err(fail(
            409,
            "AlreadyExists",
            format!("{} \"{}\" already exists", kind.plural(), meta.name),
        ));
    }
    let key = (ns.to_string(), meta.name.clone());
    let now = unix_now();
    let e400 = |e: String| fail(400, "BadRequest", e);
    // ResourceQuota 的对象个数（和 PVC 的存储总量）
    let counted = match kind {
        Kind::ConfigMap
        | Kind::Secret
        | Kind::Service
        | Kind::ServiceAccount
        | Kind::PersistentVolumeClaim => kind.plural(),
        _ => "",
    };
    if !counted.is_empty() {
        let storage = if kind == Kind::PersistentVolumeClaim {
            j.at(&["spec", "resources", "requests", "storage"])
                .and_then(Json::str)
                .and_then(|q| crate::storage::parse_quantity(q).ok())
                .unwrap_or(0)
        } else {
            0
        };
        crate::quota::check(s, ns, &[(counted, 1), ("requests.storage", storage)], None).map_err(
            |e| {
                fail(
                    403,
                    "Forbidden",
                    format!("{} \"{}\" is forbidden: {e}", kind.plural(), meta.name),
                )
            },
        )?;
    }
    match kind {
        Kind::ResourceQuota => {
            let q = crate::quota::ResourceQuota::parse(meta, j, now).map_err(e400)?;
            s.quotas.insert(key, q);
        }
        Kind::LimitRange => {
            let l = crate::quota::LimitRange::parse(meta, j, now).map_err(e400)?;
            s.limitranges.insert(key, l);
        }
        Kind::PersistentVolumeClaim => {
            s.next_pvc_uid += 1;
            let uid = s.next_pvc_uid;
            let c = crate::storage::parse_pvc(meta, j, now, uid).map_err(e400)?;
            crate::storage::size_ok(s, c.request, c.class.as_deref()).map_err(e400)?;
            s.pvcs.insert(key, c);
            crate::storage::reconcile(s);
        }
        Kind::PersistentVolume => {
            let p = crate::storage::parse_pv(&meta.name, j, now).map_err(e400)?;
            s.pvs.insert(meta.name.clone(), p);
            crate::storage::reconcile(s);
        }
        Kind::StorageClass => {
            let c = crate::storage::parse_class(&meta.name, j, now).map_err(e400)?;
            s.storage_classes.insert(meta.name.clone(), c);
        }
        Kind::PriorityClass => {
            let c = crate::priority::parse(meta, j, now, s, None)
                .map_err(|e| fail(422, "Invalid", e))?;
            s.priority_classes.insert(c.meta.name.clone(), c);
        }
        Kind::PodDisruptionBudget => {
            let p = crate::pdb::parse(meta, j, now, None).map_err(|e| fail(422, "Invalid", e))?;
            s.pdbs.insert(key, p);
        }
        Kind::CertificateSigningRequest => {
            let c = crate::certs::parse(meta, j, now).map_err(|e| fail(422, "Invalid", e))?;
            s.csrs.insert(c.meta.name.clone(), c);
        }
        Kind::Pod => {
            let spec = parse_pod_spec(
                j.get("spec")
                    .ok_or("spec is required")
                    .map_err(|e| e400(e.into()))?,
            )
            .map_err(e400)?;
            let name = meta.name.clone();
            s.create_pod(meta, spec)
                .map_err(|e| match e.strip_prefix("FORBIDDEN:") {
                    Some(m) => fail(
                        403,
                        "Forbidden",
                        format!("pods \"{name}\" is forbidden: {m}"),
                    ),
                    None => fail(409, "AlreadyExists", e),
                })?;
        }
        Kind::Job => {
            let template = template_of(j).map_err(e400)?;
            let spec = j.get("spec").unwrap();
            let completions = spec
                .get("completions")
                .and_then(Json::u64)
                .unwrap_or(1)
                .clamp(1, 10_000);
            let ext =
                crate::jobx::JobExt::parse(spec, spec.get("completions").is_some(), completions)
                    .map_err(|e| fail(422, "Invalid", e))?;
            let job = Job {
                meta,
                template,
                completions,
                parallelism: spec
                    .get("parallelism")
                    .and_then(Json::u64)
                    .unwrap_or(1)
                    .clamp(1, 1000),
                backoff_limit: spec.get("backoffLimit").and_then(Json::u64).unwrap_or(
                    if ext.per_index.is_some() {
                        2_147_483_647
                    } else {
                        6
                    },
                ),
                created: now,
                seq: 0,
                succeeded: 0,
                failed: 0,
                active: 0,
                condition: None,
                completion_time: None,
                ext,
            };
            s.jobs.insert(key, job);
        }
        Kind::Lease => {
            let l = crate::lease::Lease::parse(meta, j, now).map_err(e400)?;
            s.leases.insert(key, l);
        }
        Kind::Ingress => {
            let i = crate::ingress::Ingress::parse(meta, j, now).map_err(e400)?;
            s.ingresses.insert(key, i);
        }
        Kind::NetworkPolicy => {
            let p = crate::netpol::NetworkPolicy::parse(meta, j, now).map_err(e400)?;
            s.netpols.insert(key, p);
        }
        Kind::Deployment | Kind::ReplicaSet => {
            let template = template_of(j).map_err(e400)?;
            let replicas = j
                .at(&["spec", "replicas"])
                .and_then(Json::u64)
                .unwrap_or(1)
                .min(1000);
            crate::k8s::sets_mut(s, kind.name()).insert(
                key,
                Deployment {
                    meta,
                    template,
                    replicas,
                    created: now,
                    seq: 0,
                    revision: 1,
                    previous: None,
                    active: 0,
                    running: 0,
                    updated: 0,
                    gc_succeeded: 0,
                    gc_failed: 0,
                    strategy: crate::k8s::Strategy::parse(j.get("spec")).map_err(e400)?,
                    available: 0,
                    observed: 0,
                    paused: false,
                    pending: None,
                    progress: (0, 0, 0, 0),
                    deadline_exceeded: false,
                },
            );
        }
        Kind::ConfigMap => {
            let data = data_of(j, false).map_err(e400)?;
            s.configmaps.insert(
                key,
                ConfigMap {
                    meta,
                    data,
                    created: now,
                },
            );
        }
        Kind::Secret => {
            let data = data_of(j, true).map_err(e400)?;
            let t = j
                .get("type")
                .and_then(Json::str)
                .unwrap_or("Opaque")
                .to_string();
            s.secrets.insert(
                key,
                Secret {
                    meta,
                    kind: t,
                    data,
                    created: now,
                },
            );
        }
        Kind::DaemonSet => {
            let d = crate::workloads::DaemonSet::parse(meta, j, now).map_err(e400)?;
            s.daemonsets.insert(key, d);
        }
        Kind::ServiceAccount => {
            s.next_sa_uid += 1;
            let seq = s.next_sa_uid;
            s.serviceaccounts.insert(
                key,
                crate::serviceaccount::ServiceAccount {
                    meta,
                    created: now,
                    seq,
                    automount: j.get("automountServiceAccountToken").and_then(Json::bool),
                },
            );
        }
        Kind::StatefulSet => {
            let d = crate::workloads::StatefulSet::parse(meta, j, now).map_err(e400)?;
            s.statefulsets.insert(key, d);
        }
        Kind::CronJob => {
            let d = crate::workloads::CronJob::parse(meta, j, now).map_err(e400)?;
            s.cronjobs.insert(key, d);
        }
        Kind::Service => {
            let selector = labels_of(j.at(&["spec", "selector"]));
            let external_name = crate::k8s::service_type(j).map_err(|e| fail(422, "Invalid", e))?;
            if selector.is_empty() && external_name.is_none() {
                return Err(fail(400, "BadRequest", "spec.selector is required"));
            }
            let mut ports = crate::k8s::parse_service_ports(j).map_err(e400)?;
            let node_port = crate::k8s::is_node_port(j);
            if node_port && j.at(&["spec", "clusterIP"]).and_then(Json::str) == Some("None") {
                return Err(fail(
                    422,
                    "Invalid",
                    "spec.clusterIP: Invalid value: \"None\": may not be set to 'None' for NodePort services",
                ));
            }
            crate::k8s::assign_node_ports(s, &key, node_port, &mut ports, None)
                .map_err(|e| fail(422, "Invalid", e))?;
            let want = j.at(&["spec", "clusterIP"]).and_then(Json::str);
            let lb = crate::lb::parse_spec(j, None).map_err(|e| fail(422, "Invalid", e))?;
            let (cluster_ip, net) = if external_name.is_some() {
                if want.is_some_and(|w| !w.is_empty()) {
                    return Err(fail(
                        422,
                        "Invalid",
                        "spec.clusterIP: Invalid value: may not be set for ExternalName services",
                    ));
                }
                (None, Default::default())
            } else {
                // 双栈：clusterIP / clusterIPs / ipFamilies / ipFamilyPolicy（dualstack.rs）
                crate::dualstack::assign_new(s, j).map_err(|e| fail(422, "Invalid", e))?
            };
            if lb.is_some() && cluster_ip.is_none() {
                return Err(fail(
                    422,
                    "Invalid",
                    "spec.clusterIP: Invalid value: \"None\": may not be set to 'None' for LoadBalancer services",
                ));
            }
            let aff = crate::svcaff::parse(j).map_err(|e| fail(422, "Invalid", e))?;
            s.services.insert(
                key,
                Service {
                    meta,
                    selector,
                    cluster_ip,
                    external_name,
                    ports,
                    node_port,
                    created: now,
                    seq: 0,
                    calls_ok: 0,
                    calls_failed: 0,
                    net,
                    lb,
                    aff,
                },
            );
        }
        Kind::Role | Kind::ClusterRole => {
            let rules = crate::auth::parse_rules(j).map_err(e400)?;
            s.roles.insert(
                key,
                crate::auth::Role {
                    meta,
                    rules,
                    created: now,
                },
            );
        }
        Kind::RoleBinding | Kind::ClusterRoleBinding => {
            let (role_kind, role_name, subjects) =
                crate::auth::parse_binding(j, kind == Kind::RoleBinding, ns).map_err(e400)?;
            s.bindings.insert(
                key,
                crate::auth::Binding {
                    meta,
                    role_kind,
                    role_name,
                    subjects,
                    created: now,
                },
            );
        }
        Kind::Namespace => {
            if !valid_ns_name(&meta.name) {
                return Err(fail(
                    422,
                    "Invalid",
                    format!("namespaces \"{}\" is invalid: a lowercase RFC 1123 label must consist of lower case alphanumeric characters or '-'", meta.name),
                ));
            }
            s.namespaces.insert(
                meta.name.clone(),
                crate::state::NamespaceObj {
                    labels: meta.labels.clone(),
                    created: now,
                    uid: crate::uid::new(),
                },
            );
            crate::netpol::sync_ns_labels(s);
        }
        Kind::Node
        | Kind::Event
        | Kind::EventV1
        | Kind::Endpoints
        | Kind::EndpointSlice
        | Kind::IngressClass
        | Kind::ControllerRevision => {
            return Err(fail(
                405,
                "MethodNotAllowed",
                format!("{} are not created through the API", kind.plural()),
            ))
        }
    }
    s.event(
        "control-plane",
        "api",
        &format!("{}.create", kind.name().to_lowercase()),
        &format!(
            "{}/{}",
            ns,
            j.at(&["metadata", "name"])
                .and_then(Json::str)
                .unwrap_or("")
        ),
    );
    Ok(())
}

/// 用完整的新对象更新现有对象（PUT 和 PATCH 都走这里）。
/// 改对象：uid 不变（有的类型是整个换成新解析出来的对象，这里把旧 uid 搬过去）。
fn update(s: &mut State, kind: Kind, ns: &str, name: &str, j: &Json) -> Result<(), Fail> {
    let nsk = if kind.namespaced() { ns } else { "" };
    let uid = crate::uid::keep(s, kind.name(), nsk, name);
    let r = update_inner(s, kind, ns, name, j);
    crate::uid::restore(s, kind.name(), nsk, name, uid);
    crate::uid::ensure(s);
    r
}

fn update_inner(s: &mut State, kind: Kind, ns: &str, name: &str, j: &Json) -> Result<(), Fail> {
    if let Some(n) = j.at(&["metadata", "name"]).and_then(Json::str) {
        if n != name {
            return Err(fail(400, "BadRequest", "metadata.name cannot be changed"));
        }
    }
    let labels = labels_of(j.at(&["metadata", "labels"]));
    let key = (ns.to_string(), name.to_string());
    let e400 = |e: String| fail(400, "BadRequest", e);
    match kind {
        Kind::PersistentVolumeClaim => {
            // 外部 CSI 驱动的存储类没有控制面的大小上限
            let class = s.pvcs.get(&key).and_then(|c| c.class.clone());
            let unlimited = crate::storage::size_ok(s, u64::MAX, class.as_deref()).is_ok();
            let c = s
                .pvcs
                .get_mut(&key)
                .ok_or_else(|| fail(404, "NotFound", "persistentvolumeclaim not found"))?;
            c.meta.labels = labels;
            // 扩容：requests.storage 只能变大，绑定的 PV 跟着变大
            if let Some(q) = j
                .at(&["spec", "resources", "requests", "storage"])
                .and_then(Json::str)
            {
                let want = crate::storage::parse_quantity(q).map_err(e400)?;
                if want < c.request {
                    return Err(fail(422, "Invalid", "spec.resources.requests.storage: field can not be less than previous value"));
                }
                if !unlimited && want > crate::storage::MAX_VOLUME_BYTES {
                    return Err(fail(
                        422,
                        "Invalid",
                        "requested size is larger than this control plane allows",
                    ));
                }
                c.request = want;
                if let Some(pv) = c.volume.clone().and_then(|v| s.pvs.get_mut(&v)) {
                    // 外部 CSI 驱动的卷：驱动扩好了（ControllerExpandVolume）才变大，见 csi/
                    if pv.csi.is_none() {
                        pv.capacity = pv.capacity.max(want);
                    }
                }
            }
        }
        Kind::PersistentVolume => {
            let p = s
                .pvs
                .get_mut(name)
                .ok_or_else(|| fail(404, "NotFound", "persistentvolume not found"))?;
            p.labels = labels;
        }
        Kind::StorageClass => {
            let c = s
                .storage_classes
                .get_mut(name)
                .ok_or_else(|| fail(404, "NotFound", "storageclass not found"))?;
            c.labels = labels;
        }
        Kind::PodDisruptionBudget => {
            let old = s
                .pdbs
                .get(&key)
                .cloned()
                .ok_or_else(|| fail(404, "NotFound", "poddisruptionbudget not found"))?;
            let mut meta = old.meta.clone();
            meta.labels = labels;
            let p = crate::pdb::parse(meta, j, unix_now(), Some(&old))
                .map_err(|e| fail(422, "Invalid", e))?;
            s.pdbs.insert(key, p);
        }
        Kind::CertificateSigningRequest => {
            let c = s
                .csrs
                .get_mut(name)
                .ok_or_else(|| fail(404, "NotFound", "certificatesigningrequest not found"))?;
            // spec 不能改；status 只能经 approval 子资源改
            if let Some(req) = j.at(&["spec", "request"]).and_then(Json::str) {
                if req != c.request {
                    return Err(fail(422, "Invalid", "spec: Forbidden: field is immutable"));
                }
            }
            c.meta.labels = labels;
        }
        Kind::PriorityClass => {
            let old = s.priority_classes.get(name).cloned().ok_or_else(|| {
                if crate::priority::get(s, name).is_some() {
                    fail(
                        403,
                        "Forbidden",
                        "system priority classes cannot be changed",
                    )
                } else {
                    fail(404, "NotFound", "priorityclass not found")
                }
            })?;
            let mut meta = old.meta.clone();
            meta.labels = labels;
            let c = crate::priority::parse(meta, j, unix_now(), s, Some(&old))
                .map_err(|e| fail(422, "Invalid", e))?;
            s.priority_classes.insert(name.to_string(), c);
        }
        Kind::Pod => {
            let id = s
                .find_pod(ns, name)
                .ok_or_else(|| fail(404, "NotFound", "pod not found"))?;
            if let Some(spec) = j.get("spec") {
                let mut new = parse_pod_spec(spec).map_err(e400)?;
                let t = &s.tasks[&id];
                // GET 出来的 spec.nodeName 是调度结果；原样写回不算改规格
                if t.spec.node.is_none() && new.node.is_some() && new.node == t.node {
                    new.node = None;
                }
                // 调度门只能去掉（还没调度时），不能加
                let gates = new.gates.clone();
                if gates != t.spec.gates {
                    if gates.iter().any(|g| !t.spec.gates.contains(g)) {
                        return Err(fail(
                            422,
                            "Invalid",
                            "spec.schedulingGates: Forbidden: only deletion is allowed, but found new scheduling gate",
                        ));
                    }
                    if t.node.is_some() {
                        return Err(fail(
                            422,
                            "Invalid",
                            "spec.schedulingGates: Forbidden: scheduling gates can only be removed before the pod is scheduled",
                        ));
                    }
                    new.gates = t.spec.gates.clone();
                }
                if new != *t.spec {
                    return Err(fail(
                        422,
                        "Invalid",
                        "pod spec is immutable; only metadata.labels can change",
                    ));
                }
            }
            let t = s.tasks.get_mut(&id).unwrap();
            t.meta.labels = labels;
            if let Some(g) = j.get("spec").map(|sp| parse_gates(sp).unwrap_or_default()) {
                if g != t.spec.gates {
                    t.spec.gates = g;
                }
            }
        }
        Kind::Job => {
            let job = s
                .jobs
                .get_mut(&key)
                .ok_or_else(|| fail(404, "NotFound", "job not found"))?;
            if j.at(&["spec", "template"]).is_some() {
                let t = template_of(j).map_err(e400)?;
                if t != job.template {
                    return Err(fail(422, "Invalid", "spec.template is immutable for jobs"));
                }
            }
            if let Some(c) = j.at(&["spec", "completions"]).and_then(Json::u64) {
                if c != job.completions {
                    return Err(fail(422, "Invalid", "spec.completions is immutable"));
                }
            }
            if let Some(p) = j.at(&["spec", "parallelism"]).and_then(Json::u64) {
                job.parallelism = p.clamp(1, 1000);
            }
            if let Some(b) = j.at(&["spec", "backoffLimit"]).and_then(Json::u64) {
                job.backoff_limit = b;
            }
            if let Some(spec) = j.get("spec") {
                let c = job.completions;
                job.ext
                    .update(spec, c)
                    .map_err(|e| fail(422, "Invalid", e))?;
            }
            job.meta.labels = labels;
        }
        Kind::ResourceQuota => {
            let old = s
                .quotas
                .get(&key)
                .ok_or_else(|| fail(404, "NotFound", "resourcequota not found"))?;
            let mut meta = old.meta.clone();
            meta.labels = labels;
            let created = old.created;
            let q = crate::quota::ResourceQuota::parse(meta, j, created).map_err(e400)?;
            s.quotas.insert(key, q);
        }
        Kind::LimitRange => {
            let old = s
                .limitranges
                .get(&key)
                .ok_or_else(|| fail(404, "NotFound", "limitrange not found"))?;
            let mut meta = old.meta.clone();
            meta.labels = labels;
            let created = old.created;
            let l = crate::quota::LimitRange::parse(meta, j, created).map_err(e400)?;
            s.limitranges.insert(key, l);
        }
        Kind::Ingress => {
            let old = s
                .ingresses
                .get(&key)
                .ok_or_else(|| fail(404, "NotFound", "ingress not found"))?;
            let mut meta = old.meta.clone();
            meta.labels = labels;
            let created = old.created;
            let i = crate::ingress::Ingress::parse(meta, j, created).map_err(e400)?;
            s.ingresses.insert(key, i);
        }
        Kind::NetworkPolicy => {
            let old = s
                .netpols
                .get(&key)
                .ok_or_else(|| fail(404, "NotFound", "networkpolicy not found"))?;
            let mut meta = old.meta.clone();
            meta.labels = labels;
            let created = old.created;
            let p = crate::netpol::NetworkPolicy::parse(meta, j, created).map_err(e400)?;
            s.netpols.insert(key, p);
        }
        Kind::Lease => {
            if ns == crate::lease::NODE_LEASE_NS {
                return Err(fail(
                    405,
                    "MethodNotAllowed",
                    "node leases are managed by the nodes",
                ));
            }
            let l = s
                .leases
                .get_mut(&key)
                .ok_or_else(|| fail(404, "NotFound", "lease not found"))?;
            l.update(j);
            l.meta.labels = labels;
        }
        Kind::ReplicaSet => {
            let r = s.replicasets.get_mut(&key).ok_or_else(|| {
                fail(
                    404,
                    "NotFound",
                    "replicaset not found (replicasets of a deployment are managed by it)",
                )
            })?;
            if let Some(n) = j.at(&["spec", "replicas"]).and_then(Json::u64) {
                r.replicas = n.min(1000);
            }
            if j.at(&["spec", "template"]).is_some() {
                r.template = template_of(j).map_err(e400)?;
            }
            r.meta.labels = labels;
        }
        Kind::Deployment => {
            let d = s
                .deployments
                .get_mut(&key)
                .ok_or_else(|| fail(404, "NotFound", "deployment not found"))?;
            if let Some(r) = j.at(&["spec", "replicas"]).and_then(Json::u64) {
                d.replicas = r.min(1000);
            }
            if j.at(&["spec", "strategy"]).is_some() {
                d.strategy = crate::k8s::Strategy::parse(j.get("spec")).map_err(e400)?;
            }
            // PUT 和 PATCH 合并后的对象都是完整的：没有 paused（kubectl rollout resume 把它设成 null）就是 false
            if j.get("spec").is_some() {
                d.paused = j
                    .at(&["spec", "paused"])
                    .and_then(Json::bool)
                    .unwrap_or(false);
            }
            let mut rolled = None;
            let mut want = None;
            if j.at(&["spec", "template"]).is_some() {
                want = Some(template_of(j).map_err(e400)?);
            }
            if d.paused {
                // 暂停中：记下新模板，先不滚动
                if let Some(t) = want {
                    d.pending = (t != d.template).then_some(t);
                }
            } else {
                let t = want.or_else(|| d.pending.take());
                d.pending = None;
                if let Some(t) = t {
                    if t != d.template {
                        d.previous = Some(std::mem::replace(&mut d.template, t));
                        d.revision += 1;
                        rolled = Some(d.revision);
                    }
                }
            }
            d.meta.labels = labels;
            if let Some(rev) = rolled {
                s.event(
                    "control-plane",
                    "deployment-controller",
                    "deployment.rollout",
                    &format!("{ns}/{name} -> revision {rev}"),
                );
            }
        }
        Kind::ConfigMap => {
            let data = data_of(j, false).map_err(e400)?;
            let c = s
                .configmaps
                .get_mut(&key)
                .ok_or_else(|| fail(404, "NotFound", "configmap not found"))?;
            c.data = data;
            c.meta.labels = labels;
        }
        Kind::Secret => {
            let data = data_of(j, true).map_err(e400)?;
            let c = s
                .secrets
                .get_mut(&key)
                .ok_or_else(|| fail(404, "NotFound", "secret not found"))?;
            c.data = data;
            if let Some(t) = j.get("type").and_then(Json::str) {
                c.kind = t.into();
            }
            c.meta.labels = labels;
        }
        Kind::ServiceAccount => {
            let a = s
                .serviceaccounts
                .get_mut(&key)
                .ok_or_else(|| fail(404, "NotFound", "serviceaccount not found"))?;
            a.meta.labels = labels;
            a.automount = j.get("automountServiceAccountToken").and_then(Json::bool);
        }
        Kind::DaemonSet => {
            let d = s
                .daemonsets
                .get_mut(&key)
                .ok_or_else(|| fail(404, "NotFound", "daemonset not found"))?;
            d.update(j).map_err(e400)?;
            d.meta.labels = labels;
        }
        Kind::StatefulSet => {
            let d = s
                .statefulsets
                .get_mut(&key)
                .ok_or_else(|| fail(404, "NotFound", "statefulset not found"))?;
            d.update(j).map_err(e400)?;
            d.meta.labels = labels;
        }
        Kind::CronJob => {
            let d = s
                .cronjobs
                .get_mut(&key)
                .ok_or_else(|| fail(404, "NotFound", "cronjob not found"))?;
            d.update(j).map_err(e400)?;
            d.meta.labels = labels;
        }
        Kind::Service => {
            let selector = labels_of(j.at(&["spec", "selector"]));
            let external_name = crate::k8s::service_type(j).map_err(|e| fail(422, "Invalid", e))?;
            let sv = s
                .services
                .get_mut(&key)
                .ok_or_else(|| fail(404, "NotFound", "service not found"))?;
            if selector.is_empty() && external_name.is_none() {
                return Err(fail(400, "BadRequest", "spec.selector is required"));
            }
            if external_name.is_some() != sv.external_name.is_some() {
                return Err(fail(
                    422,
                    "Invalid",
                    "spec.type: Invalid value: changing between ClusterIP and ExternalName is not supported; delete and recreate the service",
                ));
            }
            sv.external_name = external_name;
            if let Some(want) = j.at(&["spec", "clusterIP"]).and_then(Json::str) {
                if !want.is_empty()
                    && sv.external_name.is_none()
                    && Some(want) != sv.cluster_ip.as_deref().or(Some("None"))
                {
                    return Err(fail(
                        422,
                        "Invalid",
                        "spec.clusterIP: Invalid value: field is immutable",
                    ));
                }
            }
            let node_port = crate::k8s::is_node_port(j);
            if node_port && sv.cluster_ip.is_none() {
                return Err(fail(
                    422,
                    "Invalid",
                    "spec.type: Invalid value: \"NodePort\": a headless service cannot be a NodePort service",
                ));
            }
            let mut ports = if j.at(&["spec", "ports"]).is_some() {
                crate::k8s::parse_service_ports(j).map_err(e400)?
            } else {
                sv.ports.clone()
            };
            let old = sv.ports.clone();
            let old_lb = sv.lb.clone();
            let headless = sv.cluster_ip.is_none();
            let _ = sv;
            crate::k8s::assign_node_ports(s, &key, node_port, &mut ports, Some(&old))
                .map_err(|e| fail(422, "Invalid", e))?;
            // 双栈的升级 / 降级、LoadBalancer 的设置（分到的地址留着）
            let net = crate::dualstack::update(s, &key, j).map_err(|e| fail(422, "Invalid", e))?;
            let lb =
                crate::lb::parse_spec(j, old_lb.as_ref()).map_err(|e| fail(422, "Invalid", e))?;
            let aff = crate::svcaff::parse(j).map_err(|e| fail(422, "Invalid", e))?;
            if lb.is_some() && headless {
                return Err(fail(
                    422,
                    "Invalid",
                    "spec.type: Invalid value: \"LoadBalancer\": a headless service cannot be a LoadBalancer service",
                ));
            }
            let sv = s.services.get_mut(&key).unwrap();
            sv.ports = ports;
            sv.node_port = node_port;
            sv.selector = selector;
            sv.meta.labels = labels;
            sv.net = net;
            sv.lb = lb;
            sv.aff = aff;
        }
        Kind::Role | Kind::ClusterRole => {
            let rules = crate::auth::parse_rules(j).map_err(e400)?;
            let r = s
                .roles
                .get_mut(&key)
                .ok_or_else(|| fail(404, "NotFound", "role not found"))?;
            r.rules = rules;
            r.meta.labels = labels;
        }
        Kind::RoleBinding | Kind::ClusterRoleBinding => {
            let (role_kind, role_name, subjects) =
                crate::auth::parse_binding(j, kind == Kind::RoleBinding, ns).map_err(e400)?;
            let b = s
                .bindings
                .get_mut(&key)
                .ok_or_else(|| fail(404, "NotFound", "binding not found"))?;
            if role_kind != b.role_kind || role_name != b.role_name {
                return Err(fail(422, "Invalid", "roleRef is immutable"));
            }
            b.subjects = subjects;
            b.meta.labels = labels;
        }
        Kind::Namespace => {
            if !namespaces(s).iter().any(|n| n == name) {
                return Err(fail(
                    404,
                    "NotFound",
                    format!("namespaces \"{name}\" not found"),
                ));
            }
            let mut labels = labels;
            labels.retain(|(k, _)| k != "kubernetes.io/metadata.name");
            let now = unix_now();
            // 隐含的命名空间第一次打标签：留着它原来（推出来）的 uid
            let uid = crate::uid::namespace(s, name);
            s.namespaces
                .entry(name.to_string())
                .or_insert(crate::state::NamespaceObj {
                    labels: vec![],
                    created: now,
                    uid,
                })
                .labels = labels;
            crate::netpol::sync_ns_labels(s);
        }
        Kind::Node => {
            let n = s
                .nodes
                .get(name)
                .ok_or_else(|| fail(404, "NotFound", format!("nodes \"{name}\" not found")))?;
            let system = crate::k8s::system_node_labels(n);
            // 用户的标签 = 写进来的标签里和节点上报的不一样的那些
            let user_labels: Vec<(String, String)> = labels
                .iter()
                .filter(|(k, v)| !system.iter().any(|(sk, sv)| sk == k && sv == v))
                .cloned()
                .collect();
            if user_labels
                .iter()
                .any(|(k, _)| k == "kubernetes.io/hostname")
            {
                return Err(fail(
                    422,
                    "Invalid",
                    "metadata.labels: kubernetes.io/hostname cannot be changed",
                ));
            }
            let spec = j.get("spec");
            let old = n.user.clone();
            let taints = match spec {
                Some(sp) => {
                    crate::placement::parse_taints(sp.get("taints"), &old.taints, unix_now())
                        .map_err(|e| fail(422, "Invalid", e))?
                        .into_iter()
                        // cordon 的污点由 unschedulable 管，不单独记
                        .filter(|t| t.key != crate::placement::UNSCHEDULABLE)
                        .collect()
                }
                None => old.taints.clone(),
            };
            let unschedulable = spec
                .map(|sp| {
                    sp.get("unschedulable")
                        .and_then(Json::bool)
                        .unwrap_or(false)
                })
                .unwrap_or(old.unschedulable);
            let user = crate::placement::NodeUser {
                labels: user_labels,
                annotations: Vec::new(),
                taints,
                unschedulable,
                extended: old.extended.clone(),
                uid: old.uid.clone(),
            };
            if user.unschedulable != old.unschedulable {
                let what = if user.unschedulable {
                    "NodeNotSchedulable"
                } else {
                    "NodeSchedulable"
                };
                s.event_for(
                    Some(crate::state::ObjRef::node(name)),
                    name,
                    "api",
                    what,
                    &format!("Node {name} status is now: {what}"),
                );
            }
            s.nodes.get_mut(name).unwrap().user = user.clone();
            s.node_users.insert(name.to_string(), user);
        }
        Kind::Event
        | Kind::EventV1
        | Kind::Endpoints
        | Kind::EndpointSlice
        | Kind::IngressClass
        | Kind::ControllerRevision => {
            return Err(fail(
                405,
                "MethodNotAllowed",
                format!("{} are read-only", kind.plural()),
            ));
        }
    }
    Ok(())
}

fn delete(s: &mut State, kind: Kind, ns: &str, name: &str) -> bool {
    let key = (ns.to_string(), name.to_string());
    let ok = match kind {
        Kind::PersistentVolumeClaim => crate::storage::delete_pvc(s, ns, name),
        Kind::PersistentVolume => s.pvs.remove(name).is_some(),
        Kind::StorageClass => s.storage_classes.remove(name).is_some(),
        Kind::PriorityClass => s.priority_classes.remove(name).is_some(),
        Kind::CertificateSigningRequest => s.csrs.remove(name).is_some(),
        Kind::PodDisruptionBudget => s.pdbs.remove(&key).is_some(),
        Kind::Pod => s
            .find_pod(ns, name)
            .map(|id| s.delete_pod(id))
            .unwrap_or(false),
        Kind::Job => {
            let ok = s.jobs.remove(&key).is_some();
            if ok {
                cascade_delete(s, ns, "Job", name);
            }
            ok
        }
        Kind::Deployment => {
            let ok = s.deployments.remove(&key).is_some();
            if ok {
                cascade_delete(s, ns, "Deployment", name);
            }
            ok
        }
        Kind::ReplicaSet => {
            let ok = s.replicasets.remove(&key).is_some();
            if ok {
                cascade_delete(s, ns, "ReplicaSet", name);
            }
            ok
        }
        Kind::Lease => s.leases.remove(&key).is_some(),
        Kind::NetworkPolicy => s.netpols.remove(&key).is_some(),
        Kind::Ingress => s.ingresses.remove(&key).is_some(),
        Kind::ResourceQuota => s.quotas.remove(&key).is_some(),
        Kind::LimitRange => s.limitranges.remove(&key).is_some(),
        Kind::ConfigMap => s.configmaps.remove(&key).is_some(),
        Kind::Secret => s.secrets.remove(&key).is_some(),
        Kind::Service => s.services.remove(&key).is_some(),
        Kind::ServiceAccount => s.serviceaccounts.remove(&key).is_some(),
        Kind::DaemonSet => {
            let ok = s.daemonsets.remove(&key).is_some();
            if ok {
                cascade_delete(s, ns, "DaemonSet", name);
                crate::revision::remove_owner(s, ns, "DaemonSet", name);
            }
            ok
        }
        Kind::StatefulSet => {
            let gone = s.statefulsets.remove(&key);
            if let Some(st) = &gone {
                cascade_delete(s, ns, "StatefulSet", name);
                // 有固定身份的副本的记忆跟着 StatefulSet 走
                crate::memory::on_statefulset_deleted(s, ns, name);
                crate::revision::remove_owner(s, ns, "StatefulSet", name);
                // persistentVolumeClaimRetentionPolicy.whenDeleted: Delete
                if st.delete_claims_on_delete {
                    let claims: Vec<String> = s
                        .pvcs
                        .keys()
                        .filter(|(n, c)| n == ns && st.claim_ordinal(c).is_some())
                        .map(|(_, c)| c.clone())
                        .collect();
                    for c in claims {
                        crate::storage::delete_pvc(s, ns, &c);
                    }
                }
            }
            gone.is_some()
        }
        Kind::CronJob => {
            let ok = s.cronjobs.remove(&key).is_some();
            if ok {
                crate::workloads::delete_cronjob_jobs(s, ns, name);
            }
            ok
        }
        Kind::Role | Kind::ClusterRole => s.roles.remove(&key).is_some(),
        Kind::RoleBinding | Kind::ClusterRoleBinding => s.bindings.remove(&key).is_some(),
        Kind::Namespace => delete_namespace(s, name).is_ok(),
        Kind::Node
        | Kind::Event
        | Kind::EventV1
        | Kind::Endpoints
        | Kind::EndpointSlice
        | Kind::IngressClass
        | Kind::ControllerRevision => false,
    };
    if ok {
        s.annotations
            .remove(&(kind.name().to_string(), ns.to_string(), name.to_string()));
        s.managed
            .remove(&(kind.name().to_string(), ns.to_string(), name.to_string()));
    }
    if ok && kind != Kind::Pod {
        s.event(
            "control-plane",
            "api",
            &format!("{}.delete", kind.name().to_lowercase()),
            &format!("{ns}/{name}"),
        );
    }
    ok
}

/// 前提条件不满足（PUT 带的 uid、DELETE 的 preconditions）：409，和 Kubernetes 的写法一样
fn precondition_failed(kind: Kind, name: &str, what: &str, want: &str, have: &str) -> Resp {
    status_err(
        409,
        "Conflict",
        &format!(
            "Operation cannot be fulfilled on {} \"{name}\": Precondition failed: {what} in precondition: {want}, {what} in object meta: {have}",
            kind.plural()
        ),
    )
}

/// DELETE 的 DeleteOptions.preconditions（uid、resourceVersion）：和现在的对象不一样时回 409。
/// `kubectl delete` 的 `--wait` 和控制器删对象时用它确认删的是自己看到的那一个。
pub(crate) fn preconditions_check(req: &Req, cur_json: &str) -> Option<(String, String, String)> {
    let opts = crate::dryrun::body_json(req)?;
    let pre = opts.get("preconditions")?;
    let cur = Json::parse(cur_json).ok()?;
    for (field, what) in [("uid", "UID"), ("resourceVersion", "ResourceVersion")] {
        let Some(want) = pre.get(field).and_then(Json::str).filter(|w| !w.is_empty()) else {
            continue;
        };
        let have = cur
            .at(&["metadata", field])
            .and_then(Json::str)
            .unwrap_or("");
        if want != have {
            return Some((what.to_string(), want.to_string(), have.to_string()));
        }
    }
    None
}

fn delete_preconditions(req: &Req, kind: Kind, name: &str, cur_json: &str) -> Option<Resp> {
    let (what, want, have) = preconditions_check(req, cur_json)?;
    Some(precondition_failed(kind, name, &what, &want, &have))
}

fn fail_resp(f: Fail) -> Resp {
    status_err(f.0, f.1, &f.2)
}

// ------------------------------------------------------------------ 路由

// ------------------------------------------------------------------ kubectl 兼容：发现文档、版本、表格

const RW_VERBS: &str = r#"["create","delete","get","list","patch","update","watch"]"#;
const RO_VERBS: &str = r#"["get","list","watch"]"#;

fn resource_entry(name: &str, kind: &str, namespaced: bool, verbs: &str, short: &[&str]) -> String {
    let singular = if name.contains('/') {
        String::new()
    } else {
        kind.to_lowercase()
    };
    Obj::new()
        .s("name", name)
        .s("singularName", &singular)
        .b("namespaced", namespaced)
        .s("kind", kind)
        .raw("verbs", verbs)
        .raw(
            "shortNames",
            &json::str_arr(&short.iter().map(|x| x.to_string()).collect::<Vec<_>>()),
        )
        .finish()
}

/// 内置类型和内置扩展资源的 kind → apiVersion（事件的 involvedObject 用）
fn kind_api_version(kind: &str) -> Option<String> {
    if let Some(k) = Kind::ALL.iter().find(|k| k.name() == kind) {
        return Some(k.api().to_string());
    }
    crate::extres::all()
        .iter()
        .find(|c| c.kind == kind)
        .map(|c| format!("{}/{}", c.group, c.versions[0].name))
}

/// scale 子资源的对象（autoscaling/v1 的 Scale）
fn scale_json(name: &str, ns: &str, replicas: u64, active: u64, selector: &str) -> String {
    let mut status = Obj::new().n("replicas", active);
    // HPA 按它选 Pod（k8s 的 Scale 也有，是模板标签的选择器）
    if !selector.is_empty() {
        status = status.s("selector", selector);
    }
    Obj::new()
        .s("apiVersion", "autoscaling/v1")
        .s("kind", "Scale")
        .raw(
            "metadata",
            &Obj::new().s("name", name).s("namespace", ns).finish(),
        )
        .raw("spec", &Obj::new().n("replicas", replicas).finish())
        .raw("status", &status.finish())
        .finish()
}

/// 工作负载模板标签的选择器字符串（Scale 的 status.selector）
fn template_selector(s: &State, kind: Kind, key: &(String, String)) -> String {
    let labels = if kind != Kind::StatefulSet {
        crate::k8s::sets(s, kind.name())
            .get(key)
            .map(|d| d.template.labels.clone())
    } else {
        s.statefulsets.get(key).map(|d| d.template.labels.clone())
    };
    labels
        .unwrap_or_default()
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join(",")
}

/// `/api/v1`、`/apis/{group}/{version}` 的 APIResourceList。
pub(crate) fn resource_list(group_version: &str) -> Option<String> {
    let mut items = Vec::new();
    for k in Kind::ALL {
        if k.api() != group_version {
            continue;
        }
        let verbs = if k.writable() { RW_VERBS } else { RO_VERBS };
        items.push(resource_entry(
            k.plural(),
            k.name(),
            k.namespaced(),
            verbs,
            k.short_names(),
        ));
        let subs: &[(&str, &str, &str)] = match k {
            Kind::Pod => &[
                ("log", "Pod", r#"["get"]"#),
                ("exec", "PodExecOptions", r#"["create","get"]"#),
                ("attach", "PodAttachOptions", r#"["create","get"]"#),
                (
                    "portforward",
                    "PodPortForwardOptions",
                    r#"["create","get"]"#,
                ),
            ],
            Kind::Deployment | Kind::StatefulSet | Kind::ReplicaSet => {
                &[("scale", "Scale", r#"["get","patch","update"]"#)]
            }
            Kind::ServiceAccount => &[("token", "TokenRequest", r#"["create"]"#)],
            Kind::CertificateSigningRequest => &[(
                "approval",
                "CertificateSigningRequest",
                r#"["get","patch","update"]"#,
            )],
            _ => &[],
        };
        for (sub, kind, verbs) in subs {
            items.push(resource_entry(
                &format!("{}/{sub}", k.plural()),
                kind,
                k.namespaced(),
                verbs,
                &[],
            ));
        }
        if k == Kind::Pod {
            // kubectl drain 按这一项判断服务器支不支持 Eviction（要带 group / version）
            items.push(
                r#"{"name":"pods/eviction","singularName":"","namespaced":true,"group":"policy","version":"v1","kind":"Eviction","verbs":["create"]}"#
                    .to_string(),
            );
        }
    }
    if group_version == "authentication.k8s.io/v1" {
        for (r, k) in [
            ("tokenreviews", "TokenReview"),
            ("selfsubjectreviews", "SelfSubjectReview"),
        ] {
            items.push(resource_entry(r, k, false, r#"["create"]"#, &[]));
        }
    }
    if group_version == "authorization.k8s.io/v1" {
        items.push(resource_entry(
            "selfsubjectaccessreviews",
            "SelfSubjectAccessReview",
            false,
            r#"["create"]"#,
            &[],
        ));
    }
    if items.is_empty() {
        return None;
    }
    Some(
        Obj::new()
            .s("kind", "APIResourceList")
            .s("apiVersion", "v1")
            .s("groupVersion", group_version)
            .raw("resources", &json::arr(items))
            .finish(),
    )
}

/// 聚合发现文档（apidiscovery.k8s.io/v2 的 APIGroupDiscoveryList）：kubectl 1.30 起先要这个，
/// 一次请求拿到所有组、版本和资源（`/api` 是核心组，`/apis` 是其余的组和 CRD）。
const AGGREGATED: &str = "application/json;g=apidiscovery.k8s.io;v=v2;as=APIGroupDiscoveryList";

fn wants_aggregated(req: &Req) -> bool {
    req.accept.contains("g=apidiscovery.k8s.io;v=v2;")
        || req
            .accept
            .ends_with("g=apidiscovery.k8s.io;v=v2;as=APIGroupDiscoveryList")
}

fn aggregated(s: &State, core: bool) -> String {
    let mut groups: Vec<(String, Vec<String>)> = Vec::new();
    if core {
        groups.push((String::new(), vec!["v1".into()]));
    } else if let Ok(gl) = Json::parse(&group_list(s)) {
        for g in gl.get("groups").and_then(Json::arr).unwrap_or(&[]) {
            let name = g.get("name").and_then(Json::str).unwrap_or("").to_string();
            let vs = g
                .get("versions")
                .and_then(Json::arr)
                .unwrap_or(&[])
                .iter()
                .filter_map(|v| v.get("version").and_then(Json::str).map(String::from))
                .collect();
            groups.push((name, vs));
        }
    }
    let items = groups.iter().map(|(g, vs)| {
        let versions = vs.iter().map(|v| {
            let gv = if g.is_empty() {
                v.clone()
            } else {
                format!("{g}/{v}")
            };
            let list = crate::crd::resource_list(s, &gv).or_else(|| resource_list(&gv));
            let res: Vec<Json> = list
                .and_then(|l| Json::parse(&l).ok())
                .and_then(|l| l.get("resources").and_then(Json::arr).map(|a| a.to_vec()))
                .unwrap_or_default();
            let kind_of = |r: &Json| {
                Obj::new()
                    .s("group", r.get("group").and_then(Json::str).unwrap_or(g))
                    .s("version", r.get("version").and_then(Json::str).unwrap_or(v))
                    .s("kind", r.get("kind").and_then(Json::str).unwrap_or(""))
                    .finish()
            };
            let raw = |r: &Json, k: &str| r.get(k).map(|x| x.to_string()).unwrap_or("[]".into());
            let top = res.iter().filter(|r| {
                !r.get("name")
                    .and_then(Json::str)
                    .unwrap_or("")
                    .contains('/')
            });
            let resources = json::arr(top.map(|r| {
                let name = r.get("name").and_then(Json::str).unwrap_or("");
                let subs = json::arr(
                    res.iter()
                        .filter_map(|x| {
                            let n = x.get("name").and_then(Json::str)?;
                            let sub = n.strip_prefix(name)?.strip_prefix('/')?;
                            Some(
                                Obj::new()
                                    .s("subresource", sub)
                                    .raw("responseKind", &kind_of(x))
                                    .raw("verbs", &raw(x, "verbs"))
                                    .finish(),
                            )
                        })
                        .collect::<Vec<_>>(),
                );
                let mut o = Obj::new()
                    .s("resource", name)
                    .raw("responseKind", &kind_of(r))
                    .s(
                        "scope",
                        if r.get("namespaced").and_then(Json::bool).unwrap_or(false) {
                            "Namespaced"
                        } else {
                            "Cluster"
                        },
                    )
                    .s(
                        "singularResource",
                        r.get("singularName").and_then(Json::str).unwrap_or(""),
                    )
                    .raw("verbs", &raw(r, "verbs"));
                if r.get("shortNames")
                    .and_then(Json::arr)
                    .is_some_and(|a| !a.is_empty())
                {
                    o = o.raw("shortNames", &raw(r, "shortNames"));
                }
                if r.get("categories").is_some() {
                    o = o.raw("categories", &raw(r, "categories"));
                }
                if subs != "[]" {
                    o = o.raw("subresources", &subs);
                }
                o.finish()
            }));
            Obj::new()
                .s("version", v)
                .raw("resources", &resources)
                .s("freshness", "Current")
                .finish()
        });
        Obj::new()
            .raw("metadata", &Obj::new().s("name", g).finish())
            .raw("versions", &json::arr(versions))
            .finish()
    });
    Obj::new()
        .s("kind", "APIGroupDiscoveryList")
        .s("apiVersion", "apidiscovery.k8s.io/v2")
        .raw("metadata", "{}")
        .raw("items", &json::arr(items))
        .finish()
}

fn group_list(s: &State) -> String {
    let groups = [
        "apps",
        "batch",
        "rbac.authorization.k8s.io",
        "storage.k8s.io",
        "coordination.k8s.io",
        "networking.k8s.io",
        "discovery.k8s.io",
        "events.k8s.io",
        "scheduling.k8s.io",
        "policy",
        "certificates.k8s.io",
        "authentication.k8s.io",
        "authorization.k8s.io",
    ]
    .map(|g| {
        let gv = Obj::new()
            .s("groupVersion", &format!("{g}/v1"))
            .s("version", "v1")
            .finish();
        Obj::new()
            .s("name", g)
            .raw("versions", &format!("[{gv}]"))
            .raw("preferredVersion", &gv)
            .finish()
    });
    // apiextensions.k8s.io 和 CRD 的组
    let custom = crate::crd::groups(s).into_iter().map(|(g, vs)| {
        let gvs: Vec<String> = vs
            .iter()
            .map(|v| {
                Obj::new()
                    .s("groupVersion", &format!("{g}/{v}"))
                    .s("version", v)
                    .finish()
            })
            .collect();
        Obj::new()
            .s("name", &g)
            .raw("preferredVersion", &gvs[0])
            .raw("versions", &json::arr(gvs))
            .finish()
    });
    Obj::new()
        .s("kind", "APIGroupList")
        .s("apiVersion", "v1")
        .raw("groups", &json::arr(groups.into_iter().chain(custom)))
        .finish()
}

fn version_info() -> String {
    Obj::new()
        .s("major", "1")
        .s("minor", "30")
        .s(
            "gitVersion",
            &format!("v1.30.0-agent-kernel.{}", env!("CARGO_PKG_VERSION")),
        )
        .s("platform", "linux/amd64")
        .s("goVersion", "rust")
        .finish()
}

/// `fieldSelector`：只支持 metadata.name 和 metadata.namespace 的 = / == / !=（kubectl delete --wait 用它）
pub struct FieldSel(Vec<(String, String, bool)>, Option<Kind>);

impl FieldSel {
    pub fn parse(s: &str) -> Result<FieldSel, String> {
        let mut v = Vec::new();
        for term in s.split(',').map(str::trim).filter(|t| !t.is_empty()) {
            let (k, val, eq) = if let Some((k, v)) = term.split_once("!=") {
                (k, v, false)
            } else if let Some((k, v)) = term.split_once("==") {
                (k, v, true)
            } else if let Some((k, v)) = term.split_once('=') {
                (k, v, true)
            } else {
                return Err(format!("invalid field selector {term:?}"));
            };
            let k = k.trim();
            if k.is_empty() || !k.split('.').all(|p| !p.is_empty()) {
                return Err(format!("field label not supported: {k}"));
            }
            v.push((k.to_string(), val.trim().to_string(), eq));
        }
        Ok(FieldSel(v, None))
    }
    /// 内置资源：只认这种资源能用的字段（`fieldsel.rs`），值按 Kubernetes 的写法取（默认值等）
    pub fn with_kind(mut self, kind: Kind) -> Result<FieldSel, String> {
        for (k, _, _) in &self.0 {
            crate::fieldsel::check(kind, k)?;
        }
        self.1 = Some(kind);
        Ok(self)
    }
    /// `metadata.name`、`metadata.namespace` 直接比较；其他字段按点分路径在对象 JSON 里找
    /// （比如 `spec.nodeName`、`status.phase`、`involvedObject.uid`），找不到当作空字符串。
    pub fn matches(&self, v: &View) -> bool {
        let mut parsed: Option<Json> = None;
        self.0.iter().all(|(k, want, eq)| {
            let have = match k.as_str() {
                "metadata.name" => v.name.clone(),
                "metadata.namespace" => v.ns.clone(),
                _ => {
                    let j =
                        parsed.get_or_insert_with(|| Json::parse(&v.json).unwrap_or(Json::Null));
                    if let Some(kind) = self.1 {
                        return (crate::fieldsel::value(kind, j, k) == *want) == *eq;
                    }
                    let path: Vec<&str> = k.split('.').collect();
                    match j.at(&path) {
                        Some(Json::Str(s)) => s.clone(),
                        Some(Json::Bool(b)) => b.to_string(),
                        Some(Json::Num(n)) => n.to_string(),
                        _ => String::new(),
                    }
                }
            };
            (have == *want) == *eq
        })
    }
}

fn wants_table(req: &Req) -> bool {
    req.accept.contains("as=Table")
}

/// meta.k8s.io/v1 Table（kubectl get 默认要这个）：列和 kube-apiserver 一样（`printers.rs`），
/// `akctl get` 的文本表格里 Kubernetes 没有的列（akd 自己的信息）作为 priority 1 的列接在后面，
/// `kubectl get -o wide` 能看到。
fn table_json(s: &State, kind: Kind, items: &[View], rv: &str) -> String {
    let k8s_cols = crate::printers::columns(kind);
    // akd 的文本表格：表头 + 按（命名空间, 名字）找行
    let text = table(s, kind, items);
    let mut lines = text.lines().filter(|l| !l.trim().is_empty());
    let header: Vec<String> = lines
        .next()
        .map(|h| {
            h.split_whitespace()
                .map(|c| c.replace(CELL_SPACE, " "))
                .collect()
        })
        .unwrap_or_default();
    let cols = header.len().max(1);
    let name_col = header.iter().position(|h| h == "NAME");
    let ns_col = header.iter().position(|h| h == "NAMESPACE");
    let extra: Vec<usize> = match name_col {
        Some(nc) => (0..header.len())
            .filter(|&i| i != nc && Some(i) != ns_col)
            .filter(|&i| {
                !k8s_cols
                    .iter()
                    .any(|c| crate::printers::same_col(c.0, &header[i]))
            })
            .collect(),
        None => Vec::new(),
    };
    let mut text_rows: std::collections::HashMap<(String, String), Vec<String>> =
        std::collections::HashMap::new();
    if let Some(nc) = name_col {
        for l in lines {
            let mut cells: Vec<String> = l
                .split_whitespace()
                .map(|c| c.replace(CELL_SPACE, " "))
                .collect();
            if cells.len() > cols {
                let rest = cells.split_off(cols - 1).join(" ");
                cells.push(rest);
            }
            while cells.len() < cols {
                cells.push(String::new());
            }
            let name = cells[nc].clone();
            let ns = ns_col.map(|i| cells[i].clone()).unwrap_or_default();
            text_rows.insert((ns, name), cells);
        }
    }
    let mut defs: Vec<String> = k8s_cols
        .iter()
        .map(|(name, ty, prio)| {
            Obj::new()
                .s("name", name)
                .s("type", ty)
                .s("format", if *name == "Name" { "name" } else { "" })
                .s("description", "")
                .n("priority", *prio)
                .finish()
        })
        .collect();
    for &i in &extra {
        let mut name = header[i].to_lowercase();
        if let Some(c) = name.get_mut(0..1) {
            c.make_ascii_uppercase();
        }
        defs.push(
            Obj::new()
                .s("name", &name)
                .s("type", "string")
                .s("format", "")
                .s("description", "akd")
                .n("priority", 1)
                .finish(),
        );
    }
    let rows = json::arr(items.iter().map(|v| {
        let j = Json::parse(&v.json).unwrap_or(Json::Null);
        let mut cells = crate::printers::cells(kind, &j);
        if !extra.is_empty() {
            let row = text_rows
                .get(&(v.ns.clone(), v.name.clone()))
                .or_else(|| text_rows.get(&(String::new(), v.name.clone())));
            for &i in &extra {
                cells.push(Json::Str(
                    row.and_then(|r| r.get(i).cloned()).unwrap_or_default(),
                ));
            }
        }
        let obj = j
            .get("metadata")
            .map(|m| {
                Obj::new()
                    .s("kind", "PartialObjectMetadata")
                    .s("apiVersion", "meta.k8s.io/v1")
                    .raw("metadata", &m.to_string())
                    .finish()
            })
            .unwrap_or_else(|| "null".into());
        Obj::new()
            .raw("cells", &Json::Arr(cells).to_string())
            .raw("object", &obj)
            .finish()
    }));
    Obj::new()
        .s("kind", "Table")
        .s("apiVersion", "meta.k8s.io/v1")
        .raw("metadata", &Obj::new().s("resourceVersion", rv).finish())
        .raw("columnDefinitions", &json::arr(defs))
        .raw("rows", &rows)
        .finish()
}

/// Pod 规格的 `env` / `envFrom` 在两个地方都显示：Pod 级别（AgentScript 的写法）和 agent 容器里
/// （k8s 的写法，`kubectl set env` 改这里）。PATCH / PUT 之后看哪边变了，就把那边的值抄到另一边，
/// 这样两种写法的增删改都生效。
fn sync_env(old: &Json, new: &mut Json) {
    const PATHS: [&[&str]; 3] = [
        &["spec"],
        &["spec", "template", "spec"],
        &["spec", "jobTemplate", "spec", "template", "spec"],
    ];
    fn at_mut<'a>(j: &'a mut Json, path: &[&str]) -> Option<&'a mut Json> {
        let mut cur = j;
        for p in path {
            cur = cur.get_mut(p)?;
        }
        Some(cur)
    }
    fn ctr(spec: &Json) -> Option<&Json> {
        spec.get("containers")
            .and_then(Json::arr)
            .and_then(|c| c.first())
    }
    for path in PATHS {
        let Some(old_spec) = old.at(path) else {
            continue;
        };
        let Some(spec) = at_mut(new, path) else {
            continue;
        };
        for field in ["env", "envFrom"] {
            let old_pod = old_spec.get(field);
            let old_ctr = ctr(old_spec).and_then(|c| c.get(field));
            let new_pod = spec.get(field).cloned();
            let new_ctr = ctr(spec).and_then(|c| c.get(field)).cloned();
            let ctr_changed = new_ctr.as_ref() != old_ctr;
            if ctr_changed && (new_pod.is_none() || new_pod.as_ref() == old_pod) {
                match new_ctr {
                    Some(v) => spec.set(field, v),
                    None => {
                        spec.remove(field);
                    }
                }
            } else if let Some(v) = new_pod {
                if let Some(Json::Arr(cs)) = spec.get_mut("containers") {
                    if let Some(c) = cs.first_mut() {
                        c.set(field, v);
                    }
                }
            }
        }
    }
}

/// RFC 6902 JSON Patch：add / remove / replace / test。
pub(crate) fn json_patch(doc: &mut Json, ops: &Json) -> Result<(), String> {
    let ops = ops.arr().ok_or("json patch must be an array")?;
    for op in ops {
        let kind = op.get("op").and_then(Json::str).ok_or("op is required")?;
        let path = op
            .get("path")
            .and_then(Json::str)
            .ok_or("path is required")?;
        let toks: Vec<String> = path
            .split('/')
            .skip(1)
            .map(|t| t.replace("~1", "/").replace("~0", "~"))
            .collect();
        let Some((last, parents)) = toks.split_last() else {
            return Err("cannot patch the document root".into());
        };
        let mut cur = &mut *doc;
        for t in parents {
            cur = match cur {
                Json::Obj(m) => m
                    .iter_mut()
                    .find(|(k, _)| k == t)
                    .map(|(_, v)| v)
                    .ok_or(format!("path {path} not found"))?,
                Json::Arr(a) => {
                    let i: usize = t.parse().map_err(|_| format!("bad index in {path}"))?;
                    a.get_mut(i).ok_or(format!("path {path} not found"))?
                }
                _ => return Err(format!("path {path} not found")),
            };
        }
        let value = || {
            op.get("value")
                .cloned()
                .ok_or("value is required".to_string())
        };
        match (kind, cur) {
            ("add" | "replace", Json::Obj(m)) => {
                let v = value()?;
                match m.iter_mut().find(|(k, _)| k == last) {
                    Some((_, slot)) => *slot = v,
                    None if kind == "add" => m.push((last.clone(), v)),
                    None => return Err(format!("path {path} not found")),
                }
            }
            ("add", Json::Arr(a)) => {
                let v = value()?;
                if last == "-" {
                    a.push(v);
                } else {
                    let i: usize = last.parse().map_err(|_| format!("bad index in {path}"))?;
                    if i > a.len() {
                        return Err(format!("index out of range in {path}"));
                    }
                    a.insert(i, v);
                }
            }
            ("replace", Json::Arr(a)) => {
                let i: usize = last.parse().map_err(|_| format!("bad index in {path}"))?;
                *a.get_mut(i).ok_or(format!("path {path} not found"))? = value()?;
            }
            ("remove", Json::Obj(m)) => {
                let n = m.len();
                m.retain(|(k, _)| k != last);
                if m.len() == n {
                    return Err(format!("path {path} not found"));
                }
            }
            ("remove", Json::Arr(a)) => {
                let i: usize = last.parse().map_err(|_| format!("bad index in {path}"))?;
                if i >= a.len() {
                    return Err(format!("path {path} not found"));
                }
                a.remove(i);
            }
            ("test", c) => {
                let have = match c {
                    Json::Obj(m) => m.iter().find(|(k, _)| k == last).map(|(_, v)| v.clone()),
                    Json::Arr(a) => last.parse::<usize>().ok().and_then(|i| a.get(i).cloned()),
                    _ => None,
                };
                if have != Some(value()?) {
                    return Err(format!("test failed at {path}"));
                }
            }
            (k, _) => return Err(format!("unsupported json patch op {k:?}")),
        }
    }
    Ok(())
}

pub fn route(req: &Req, st: &Shared) -> Resp {
    // 准入 webhook：有配置时写请求分三遍处理（见 webhook.rs）
    if let Some(r) = crate::webhook::intercept(req, st) {
        return r;
    }
    // dryRun=All：在状态的副本上走同一条路（见 dryrun.rs）
    match crate::dryrun::requested(req) {
        Err(r) => return r,
        Ok(true) if !crate::dryrun::active() => return crate::dryrun::run(req, st, route),
        Ok(_) => {}
    }
    // 指标 API（metrics.rs）
    if let Some(r) = crate::metrics::route(req, st) {
        return r;
    }
    let segs: Vec<&str> = req
        .path
        .trim_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    match (req.method.as_str(), segs.as_slice()) {
        ("GET", ["api"] | ["apis"]) if wants_aggregated(req) => {
            let body = aggregated(&st.lock().unwrap(), segs == ["api"]);
            return Resp {
                code: 200,
                ctype: AGGREGATED,
                body,
            };
        }
        ("GET", ["api"]) => {
            return Resp::json(
                200,
                r#"{"kind":"APIVersions","versions":["v1"],"serverAddressByClientCIDRs":[{"clientCIDR":"0.0.0.0/0","serverAddress":""}]}"#.into(),
            )
        }
        ("GET", ["apis"]) => return Resp::json(200, group_list(&st.lock().unwrap())),
        ("GET", ["version"]) => return Resp::json(200, version_info()),
        ("GET", ["api", "v1"]) => return Resp::json(200, resource_list("v1").unwrap()),
        ("GET", ["apis", g, v]) => {
            let gv = format!("{g}/{v}");
            if let Some(l) = crate::crd::resource_list(&st.lock().unwrap(), &gv) {
                return Resp::json(200, l);
            }
            return match resource_list(&gv) {
                Some(l) => Resp::json(200, l),
                None => status_err(404, "NotFound", "the server could not find the requested resource"),
            }
        }
        _ => {}
    }
    if req.method == "POST"
        && req.path.trim_end_matches('/')
            == "/apis/authorization.k8s.io/v1/selfsubjectaccessreviews"
    {
        return self_review(req, st);
    }
    if req.method == "POST"
        && req.path.trim_end_matches('/') == "/apis/authentication.k8s.io/v1/selfsubjectreviews"
    {
        return whoami(req);
    }
    if req.method == "POST"
        && req.path.trim_end_matches('/') == "/apis/authentication.k8s.io/v1/tokenreviews"
    {
        return token_review(req, st);
    }
    // 临时容器（kubectl debug），见 ephemeral.rs
    if let Some(t) = parse_path(&req.path).filter(|t| {
        t.kind == Kind::Pod && t.sub.as_deref() == Some("ephemeralcontainers") && t.name.is_some()
    }) {
        return crate::ephemeral::serve(
            req,
            st,
            t.ns.as_deref().unwrap_or("default"),
            t.name.as_deref().unwrap_or_default(),
        );
    }
    // Eviction（kubectl drain）：请求体是 Eviction（JSON 或 protobuf），只看路径里的 Pod
    if req.method == "POST" {
        if let Some(t) = parse_path(&req.path).filter(|t| {
            t.kind == Kind::Pod && t.sub.as_deref() == Some("eviction") && t.name.is_some()
        }) {
            let (ns, name) = (
                t.ns.clone().unwrap_or_default(),
                t.name.clone().unwrap_or_default(),
            );
            let mut s = st.lock().unwrap();
            return match crate::pdb::evict(&mut s, &ns, &name) {
                Err(e) => status_err(404, "NotFound", &e),
                Ok(crate::pdb::Outcome::Evicted) => Resp::json(
                    201,
                    r#"{"kind":"Status","apiVersion":"v1","metadata":{},"status":"Success","code":201}"#.into(),
                ),
                Ok(crate::pdb::Outcome::Blocked(pdb)) => Resp::json(
                    429,
                    format!(
                        r#"{{"kind":"Status","apiVersion":"v1","metadata":{{}},"status":"Failure","message":"Cannot evict pod as it would violate the pod's disruption budget.","reason":"TooManyRequests","details":{{"causes":[{{"reason":"DisruptionBudget","message":"The disruption budget {pdb} needs more healthy pods to allow this eviction."}}]}},"code":429}}"#
                    ),
                ),
                Ok(crate::pdb::Outcome::TooMany) => status_err(
                    500,
                    "InternalError",
                    "This pod has more than one PodDisruptionBudget, which the eviction subresource does not support.",
                ),
            };
        }
    }
    if req.ctype.contains("protobuf") && !req.raw.is_empty() && req.method == "DELETE" {
        // DELETE 的请求体是 DeleteOptions（kubectl drain 用 protobuf 发）：转成 JSON（akd 看其中的
        // preconditions 和 dryRun；没有优雅终止期），解不出来就当没有请求体
        let mut r = req.clone();
        r.body = match crate::pb::to_json(&req.raw) {
            Some(Ok(j)) => j,
            _ => String::new(),
        };
        r.raw = r.body.clone().into_bytes();
        r.ctype = "application/json".into();
        return route(&r, st);
    }
    if req.ctype.contains("protobuf") && !req.raw.is_empty() {
        // kubectl 的 typed 命令：认识的类型转成 JSON 再走同一条路
        return match crate::pb::to_json(&req.raw) {
            Some(Ok(body)) => {
                let mut r = req.clone();
                r.raw = body.clone().into_bytes();
                r.body = body;
                r.ctype = "application/json".into();
                route(&r, st)
            }
            Some(Err(e)) => status_err(400, "BadRequest", &e),
            // 自定义资源的 protobuf 请求体：kube-apiserver 解不成 unstructured 的对象，回 400
            // （`transformDecodeError` 的写法）
            None if custom_kind(req, st).is_some() => {
                let kind = crate::pb::kind_of(&req.raw).unwrap_or_default();
                let (version, crd_kind) = custom_kind(req, st).unwrap_or_default();
                status_err(
                    400,
                    "BadRequest",
                    &format!(
                        "{kind} in version \"{version}\" cannot be handled as a {crd_kind}: {}",
                        crate::pbx::not_marshalable(false)
                    ),
                )
            }
            // 这里不认识的资源（ResourceQuota 这类）：交给下面的路由回 404
            None if parse_path(&req.path).is_none() => status_err(
                404,
                "NotFound",
                "the server could not find the requested resource",
            ),
            None => status_err(
                415,
                "UnsupportedMediaType",
                "protobuf request bodies are only supported for the built-in Kubernetes kinds; send JSON (kubectl apply does)",
            ),
        };
    }
    if let Some(r) = service_proxy(req, st) {
        return r;
    }
    let Some(t) = parse_path(&req.path) else {
        if let Some(r) = crate::crd::handle(req, st) {
            return r;
        }
        return status_err(
            404,
            "NotFound",
            "the server could not find the requested resource",
        );
    };
    let text = req
        .query
        .get("format")
        .map(|f| f == "text")
        .unwrap_or(false);
    let sel = match Selector::parse(
        req.query
            .get("labelSelector")
            .map(String::as_str)
            .unwrap_or(""),
    ) {
        Ok(s) => s,
        Err(e) => return bad(&e),
    };
    let fsel = match FieldSel::parse(
        req.query
            .get("fieldSelector")
            .map(String::as_str)
            .unwrap_or(""),
    )
    .and_then(|f| f.with_kind(t.kind))
    {
        Ok(f) => f,
        Err(e) => return bad(&e),
    };
    // fieldValidation（strict.rs）：Strict（kubectl apply/create 默认）时顶层出现 schema 里没有的字段、
    // 嵌套的对象里出现 Kubernetes 也没有的字段就拒绝；Warn（没写时的默认）回警告；Ignore 不查
    if matches!(req.method.as_str(), "POST" | "PUT" | "PATCH") && t.sub.is_none() {
        let mode = match crate::strict::mode(&req.query) {
            Ok(m) => m,
            Err(e) => return bad(&e),
        };
        if mode != crate::strict::Mode::Ignore {
            if let Ok(Json::Obj(top)) = parse_body(&req.body) {
                let known = crate::openapi::known_top_level(t.kind);
                let mut unknown: Vec<String> = top
                    .iter()
                    .filter(|(k, _)| !known.contains(k) && !k.starts_with('$'))
                    .map(|(k, _)| k.clone())
                    .collect();
                unknown.extend(crate::strict::unknown_fields(t.kind, &Json::Obj(top)));
                if !unknown.is_empty() {
                    let fields: Vec<String> = unknown
                        .iter()
                        .map(|f| format!("unknown field \"{f}\""))
                        .collect();
                    if mode == crate::strict::Mode::Strict {
                        let v = t.kind.api().rsplit('/').next().unwrap_or("v1").to_string();
                        return status_err(
                            400,
                            "BadRequest",
                            &format!(
                                "{} in version \"{v}\" cannot be handled as a {}: strict decoding error: {}",
                                t.kind.name(),
                                t.kind.name(),
                                fields.join(", ")
                            ),
                        );
                    }
                    for f in &fields {
                        crate::webhook::warn(f);
                    }
                }
            }
        }
    }
    let ns = t.ns.clone().unwrap_or_default();
    let mut s = st.lock().unwrap();
    match (req.method.as_str(), t.name.as_deref(), t.sub.as_deref()) {
        ("GET", None, None) => {
            let items: Vec<View> = views(&s, t.kind, t.ns.as_deref())
                .into_iter()
                .filter(|v| sel.matches(&v.labels) && fsel.matches(v))
                .collect();
            if text {
                return Resp::text(table(&s, t.kind, &items).replace(CELL_SPACE, " "));
            }
            let rv = crate::rv::current().to_string();
            if wants_table(req) {
                return Resp::json(200, table_json(&s, t.kind, &items, &rv));
            }
            Resp::json(
                200,
                format!(
                    r#"{{"apiVersion":{},"kind":{},"metadata":{{"resourceVersion":{}}},"items":{}}}"#,
                    json::esc(t.kind.api()),
                    json::esc(&format!("{}List", t.kind.name())),
                    json::esc(&rv),
                    json::arr(items.into_iter().map(|v| v.json))
                ),
            )
        }
        ("POST", None, None) => {
            if t.ns.is_none() && t.kind.namespaced() {
                return bad("create requires a namespace in the path");
            }
            let mut j = match parse_body(&req.body) {
                Ok(j) => j,
                Err(e) => return bad(&e),
            };
            // metadata.generateName：没写名字时用前缀加 5 个随机字符（和 Kubernetes 一样）
            if j.at(&["metadata", "name"]).and_then(Json::str).is_none() {
                if let Some(g) = j
                    .at(&["metadata", "generateName"])
                    .and_then(Json::str)
                    .filter(|g| !g.is_empty())
                    .map(String::from)
                {
                    let mut name = format!("{g}{}", crate::uid::name_suffix());
                    for _ in 0..8 {
                        if !exists(&s, t.kind, &ns, &name) {
                            break;
                        }
                        name = format!("{g}{}", crate::uid::name_suffix());
                    }
                    if let Some(m) = j.get_mut("metadata") {
                        m.set("name", Json::Str(name));
                    }
                }
            }
            let wname = j
                .at(&["metadata", "name"])
                .and_then(Json::str)
                .unwrap_or("")
                .to_string();
            if let Err(r) = crate::webhook::at_store(
                crate::webhook::Attrs::builtin(t.kind, &ns, &wname, "CREATE"),
                Some(&mut j),
                None,
            ) {
                return r;
            }
            match create(&mut s, t.kind, &ns, &j) {
                Ok(()) => {
                    // CSR 的申请人由服务端按发请求的用户填
                    if t.kind == Kind::CertificateSigningRequest {
                        let name = j.at(&["metadata", "name"]).and_then(Json::str).unwrap_or("");
                        let u = req.user.clone().unwrap_or_else(crate::auth::User::admin);
                        if let Some(c) = s.csrs.get_mut(name) {
                            c.username = u.name;
                            c.groups = u.groups;
                        }
                    }
                    set_annotations(
                        &mut s,
                        t.kind,
                        if t.kind.namespaced() { &ns } else { "" },
                        &j,
                    );
                    record_fields(&mut s, req, t.kind, &ns, None, &j);
                    let name = j
                        .at(&["metadata", "name"])
                        .and_then(Json::str)
                        .unwrap_or("");
                    match find_view(&s, t.kind, Some(&ns), name) {
                        Some(v) => Resp::json(201, v.json),
                        None => Resp::json(201, "{}".into()),
                    }
                }
                Err(f) => fail_resp(f),
            }
        }
        ("GET", Some(name), None) => {
            let nsq = if t.kind.namespaced() {
                Some(ns.as_str())
            } else {
                None
            };
            match find_view(&s, t.kind, nsq, name) {
                Some(v) if wants_table(req) => {
                    let rv = v.rv.clone();
                    Resp::json(200, table_json(&s, t.kind, &[v], &rv))
                }
                Some(v) => Resp::json(200, v.json),
                None => not_found(t.kind, name),
            }
        }
        ("GET", Some(name), Some("log")) if t.kind == Kind::Pod => match s.find_pod(&ns, name) {
            Some(id) => {
                let t = &s.tasks[&id];
                let previous = req
                    .query
                    .get("previous")
                    .is_some_and(|v| v == "true" || v == "1");
                // 多容器 Pod：按容器（`-c`）分开的日志
                if let Some(r) = crate::oci::multi::logs(
                    t,
                    req.query.get("container").map(String::as_str),
                    previous,
                ) {
                    return match r {
                        Ok(l) => Resp::text(l),
                        Err(e) => bad(&e),
                    };
                }
                // `--previous`：重启以前那一次运行的输出
                if previous && t.spec.image.is_some() {
                    return match crate::oci::previous_log(id) {
                        Some(l) => Resp::text(l),
                        None => bad(&format!(
                            "previous terminated container \"{}\" in pod \"{}\" not found",
                            t.spec.image.as_ref().map_or("", |p| p.name.as_str()),
                            t.meta.name
                        )),
                    };
                }
                // 镜像容器还在跑：到现在为止的输出（节点实时送上来的）
                match crate::stdio::live(&s, id) {
                    Some(l) if t.phase == crate::state::Phase::Running && t.spec.image.is_some() => {
                        Resp::text(l.to_string())
                    }
                    _ => Resp::text((*t.output).clone()),
                }
            }
            None => not_found(t.kind, name),
        },
        ("PATCH", Some(name), None) if req.ctype.contains("apply-patch") => {
            server_side_apply(&mut s, req, t.kind, &ns, name)
        }
        ("PUT" | "PATCH", Some(name), None) => {
            let Some(cur) = find_view(&s, t.kind, Some(&ns), name).filter(|_| t.kind.writable())
            else {
                return if t.kind.writable() {
                    not_found(t.kind, name)
                } else {
                    status_err(
                        405,
                        "MethodNotAllowed",
                        &format!("{} are read-only", t.kind.plural()),
                    )
                };
            };
            let body = match parse_body(&req.body) {
                Ok(j) => j,
                Err(e) => return bad(&e),
            };
            // 乐观并发：带了 resourceVersion 就必须和当前一致
            if let Some(rv) = body
                .at(&["metadata", "resourceVersion"])
                .and_then(Json::str)
            {
                if rv != cur.rv {
                    return status_err(
                        409,
                        "Conflict",
                        &format!("the object has been modified; please apply your changes to the latest version (have {rv}, current {})", cur.rv),
                    );
                }
            }
            let old = Json::parse(&cur.json).unwrap_or(Json::Null);
            let cur_uid = old
                .at(&["metadata", "uid"])
                .and_then(Json::str)
                .unwrap_or("")
                .to_string();
            // PUT 带了 uid 就是前提条件：对象删掉重建过（uid 不一样）时回 409，和 Kubernetes 一样
            if req.method == "PUT" {
                if let Some(u) = body
                    .at(&["metadata", "uid"])
                    .and_then(Json::str)
                    .filter(|u| !u.is_empty() && *u != cur_uid)
                {
                    return precondition_failed(t.kind, name, "UID", u, &cur_uid);
                }
            }
            let mut new = if req.method == "PATCH" {
                let mut base = old.clone();
                if req.ctype.contains("json-patch") {
                    if let Err(e) = json_patch(&mut base, &body) {
                        return invalid(&e);
                    }
                } else if req.ctype.contains("strategic-merge-patch") {
                    if let Err(e) = crate::smp::apply(&mut base, &body) {
                        return invalid(&e);
                    }
                } else {
                    merge_patch(&mut base, &body);
                }
                base
            } else {
                body
            };
            // uid 不能改
            if let Some(u) = new
                .at(&["metadata", "uid"])
                .and_then(Json::str)
                .filter(|u| !u.is_empty() && *u != cur_uid)
            {
                return invalid(&format!(
                    "{} \"{name}\" is invalid: metadata.uid: Invalid value: {u:?}: field is immutable",
                    t.kind.name()
                ));
            }
            sync_env(&old, &mut new);
            if let Err(r) = crate::webhook::at_store(
                crate::webhook::Attrs::builtin(t.kind, &ns, name, "UPDATE"),
                Some(&mut new),
                Some(&old),
            ) {
                return r;
            }
            match update(&mut s, t.kind, &ns, name, &new) {
                Ok(()) => {
                    set_annotations(&mut s, t.kind, &ns, &new);
                    record_fields(&mut s, req, t.kind, &ns, Some(&old), &new);
                    Resp::json(
                        200,
                        find_view(&s, t.kind, Some(&ns), name)
                            .map(|v| v.json)
                            .unwrap_or_default(),
                    )
                }
                Err(f) => fail_resp(f),
            }
        }
        // 节点的 status 子资源：只认 status.capacity 里的扩展资源（kubectl patch node --subresource=status）
        ("GET", Some(name), Some("approval")) if t.kind == Kind::CertificateSigningRequest => {
            match find_view(&s, t.kind, None, name) {
                Some(v) => Resp::json(200, v.json),
                None => not_found(t.kind, name),
            }
        }
        ("PUT" | "PATCH", Some(name), Some("approval"))
            if t.kind == Kind::CertificateSigningRequest =>
        {
            let Some(cur) = find_view(&s, t.kind, None, name) else {
                return not_found(t.kind, name);
            };
            let body = match parse_body(&req.body) {
                Ok(j) => j,
                Err(e) => return bad(&e),
            };
            let new = if req.method == "PATCH" {
                let mut base = Json::parse(&cur.json).unwrap_or(Json::Null);
                if req.ctype.contains("json-patch") {
                    if let Err(e) = json_patch(&mut base, &body) {
                        return invalid(&e);
                    }
                } else {
                    merge_patch(&mut base, &body);
                }
                base
            } else {
                body
            };
            let signer = s.csr_signer.clone();
            let c = s.csrs.get_mut(name).unwrap();
            if let Err(e) = crate::certs::approve(c, &new, signer.as_deref(), unix_now()) {
                return invalid(&e);
            }
            let what = crate::certs::condition_text(c);
            s.event(
                "control-plane",
                "csr",
                "csr.approval",
                &format!("{name}: {what}"),
            );
            Resp::json(
                200,
                find_view(&s, t.kind, None, name)
                    .map(|v| v.json)
                    .unwrap_or_default(),
            )
        }
        ("GET", Some(name), Some("status")) if t.kind == Kind::Node => {
            match find_view(&s, Kind::Node, None, name) {
                Some(v) => Resp::json(200, v.json),
                None => not_found(Kind::Node, name),
            }
        }
        ("PUT" | "PATCH", Some(name), Some("status")) if t.kind == Kind::Node => {
            let Some(cur) = find_view(&s, Kind::Node, None, name) else {
                return not_found(Kind::Node, name);
            };
            let body = match parse_body(&req.body) {
                Ok(j) => j,
                Err(e) => return bad(&e),
            };
            let old = Json::parse(&cur.json).unwrap_or(Json::Null);
            let new = if req.method == "PATCH" {
                let mut base = old.clone();
                if req.ctype.contains("json-patch") {
                    if let Err(e) = json_patch(&mut base, &body) {
                        return invalid(&e);
                    }
                } else if req.ctype.contains("strategic-merge-patch") {
                    if let Err(e) = crate::smp::apply(&mut base, &body) {
                        return invalid(&e);
                    }
                } else {
                    merge_patch(&mut base, &body);
                }
                base
            } else {
                body
            };
            let mut ext = Vec::new();
            if let Some(Json::Obj(items)) = new.at(&["status", "capacity"]) {
                for (k, v) in items {
                    if !crate::resources::is_extended(k) {
                        continue;
                    }
                    let q = match v {
                        Json::Str(x) => x.clone(),
                        Json::Num(_) => v.to_string(),
                        _ => return invalid(&format!("status.capacity.{k}: must be a quantity")),
                    };
                    match q.trim().parse::<u64>() {
                        Ok(n) => ext.push((k.clone(), n)),
                        Err(_) => {
                            return invalid(&format!(
                                "status.capacity.{k}: Invalid value: {q:?}: must be a whole number"
                            ))
                        }
                    }
                }
            }
            let mut u = s.nodes[name].user.clone();
            u.extended = ext;
            s.nodes.get_mut(name).unwrap().user = u.clone();
            s.node_users.insert(name.to_string(), u);
            Resp::json(
                200,
                find_view(&s, Kind::Node, None, name)
                    .map(|v| v.json)
                    .unwrap_or_default(),
            )
        }
        ("POST", Some(name), Some("token")) if t.kind == Kind::ServiceAccount => {
            let body = parse_body(&req.body).ok();
            let secs = body
                .as_ref()
                .and_then(|j| j.at(&["spec", "expirationSeconds"]).and_then(Json::u64))
                .unwrap_or(crate::serviceaccount::DEFAULT_TOKEN_SECS);
            let audiences: Vec<String> = body
                .as_ref()
                .and_then(|j| j.at(&["spec", "audiences"]).and_then(Json::arr))
                .unwrap_or(&[])
                .iter()
                .filter_map(|a| a.str().map(String::from))
                .collect();
            // boundObjectRef：令牌绑在一个 Pod 上，Pod 删掉令牌就失效
            let pod = match body
                .as_ref()
                .and_then(|j| j.at(&["spec", "boundObjectRef"]))
            {
                Some(r) if r.get("kind").and_then(Json::str) == Some("Pod") => {
                    let pn = r.get("name").and_then(Json::str).unwrap_or("");
                    let want = r.get("uid").and_then(Json::str).filter(|u| !u.is_empty());
                    match s.find_pod(&ns, pn) {
                        // 写了 uid 就必须是现在这个 Pod（和 Kubernetes 一样，防止绑到删掉重建的同名 Pod 上）
                        Some(id) if want.is_some_and(|u| u != s.tasks[&id].meta.uid) => {
                            return status_err(
                                409,
                                "Conflict",
                                &format!(
                                    "the UID in the bound object reference ({}) does not match the UID in record. The object might have been deleted and then recreated",
                                    want.unwrap_or_default()
                                ),
                            )
                        }
                        Some(id) => Some((pn.to_string(), s.tasks[&id].meta.uid.clone())),
                        None => {
                            return status_err(404, "NotFound", &format!("pods \"{pn}\" not found"))
                        }
                    }
                }
                Some(_) => return bad("boundObjectRef: only Pod is supported"),
                None => None,
            };
            match crate::serviceaccount::issue_jwt(&mut s, &ns, name, secs, &audiences, pod) {
                Ok((tok, exp)) => {
                    // dry run 不发出能用的令牌（检查都做了，回答里 status.token 为空）
                    let tok = if crate::dryrun::active() { String::new() } else { tok };
                    Resp::json(
                        201,
                        crate::serviceaccount::token_request_json(&ns, name, &tok, exp, &audiences),
                    )
                }
                Err(e) => status_err(404, "NotFound", &e),
            }
        }
        ("GET" | "PUT" | "PATCH", Some(name), Some("scale"))
            if matches!(
                t.kind,
                Kind::Deployment | Kind::StatefulSet | Kind::ReplicaSet
            ) =>
        {
            let key = (ns.clone(), name.to_string());
            if req.method != "GET" {
                let body = match parse_body(&req.body) {
                    Ok(j) => j,
                    Err(e) => return bad(&e),
                };
                let Some(mut r) = body.at(&["spec", "replicas"]).and_then(Json::u64) else {
                    return bad("spec.replicas is required");
                };
                // 准入 webhook 的 `deployments/scale` 这类规则：对象是 autoscaling/v1 的 Scale
                let cur_replicas = if t.kind != Kind::StatefulSet {
                    crate::k8s::sets(&s, t.kind.name())
                        .get(&key)
                        .map(|d| (d.replicas, d.active))
                } else {
                    s.statefulsets.get(&key).map(|d| (d.replicas, d.current))
                };
                if let Some((old_r, active)) = cur_replicas {
                    let sel = template_selector(&s, t.kind, &key);
                    let scale_obj = |n: u64| {
                        Json::parse(&scale_json(name, &ns, n, active, &sel)).unwrap_or(Json::Null)
                    };
                    let old = scale_obj(old_r);
                    let mut new = scale_obj(r);
                    if let Err(e) = crate::webhook::at_store(
                        crate::webhook::Attrs::scale(t.kind, &ns, name),
                        Some(&mut new),
                        Some(&old),
                    ) {
                        return e;
                    }
                    match new.at(&["spec", "replicas"]).and_then(Json::u64) {
                        Some(n) => r = n,
                        None => return bad("spec.replicas is required"),
                    }
                }
                let found = if t.kind != Kind::StatefulSet {
                    crate::k8s::sets_mut(&mut s, t.kind.name())
                        .get_mut(&key)
                        .map(|d| d.replicas = r.min(1000))
                } else {
                    s.statefulsets
                        .get_mut(&key)
                        .map(|d| d.replicas = r.min(1000))
                };
                if found.is_none() {
                    return not_found(t.kind, name);
                }
                let manager = crate::ssa::manager_of(req);
                let e = s
                    .managed
                    .entry((t.kind.name().to_string(), ns.clone(), name.to_string()))
                    .or_default();
                crate::ssa::take(
                    e,
                    &["f:spec", "f:replicas"],
                    &manager,
                    "scale",
                    t.kind.api(),
                    unix_now(),
                );
                s.event(
                    "control-plane",
                    "api",
                    &format!("{}.scale", t.kind.name().to_lowercase()),
                    &format!("{ns}/{name} scaled to {r}"),
                );
            }
            let cur = if t.kind != Kind::StatefulSet {
                crate::k8s::sets(&s, t.kind.name())
                    .get(&key)
                    .map(|d| (d.replicas, d.active))
            } else {
                s.statefulsets.get(&key).map(|d| (d.replicas, d.current))
            };
            match cur {
                Some((replicas, active)) => Resp::json(
                    200,
                    scale_json(
                        name,
                        &ns,
                        replicas,
                        active,
                        &template_selector(&s, t.kind, &key),
                    ),
                ),
                None => not_found(t.kind, name),
            }
        }
        ("POST", Some(name), Some("rollback")) if t.kind == Kind::Deployment => {
            let key = (ns.clone(), name.to_string());
            let Some(d) = s.deployments.get_mut(&key) else {
                return not_found(t.kind, name);
            };
            let Some(prev) = d.previous.take() else {
                return invalid("no previous revision to roll back to");
            };
            d.previous = Some(std::mem::replace(&mut d.template, prev));
            d.revision += 1;
            let rev = d.revision;
            s.event(
                "control-plane",
                "deployment-controller",
                "deployment.rollback",
                &format!("{ns}/{name} -> revision {rev}"),
            );
            Resp::json(
                200,
                find_view(&s, t.kind, Some(&ns), name)
                    .map(|v| v.json)
                    .unwrap_or_default(),
            )
        }
        ("DELETE", Some(_), None) if t.kind == Kind::Node => status_err(
            405,
            "MethodNotAllowed",
            "deleting nodes is not supported: a node registers itself while its agent runs; stop the agent (and use kubectl cordon / drain to move work away first)",
        ),
        ("DELETE", Some(name), None)
            if t.kind == Kind::PriorityClass
                && !s.priority_classes.contains_key(name)
                && crate::priority::get(&s, name).is_some() =>
        {
            status_err(
                403,
                "Forbidden",
                &format!("priorityclasses.scheduling.k8s.io \"{name}\" is forbidden: the system priority class cannot be deleted"),
            )
        }
        ("DELETE", Some(name), None) if t.kind == Kind::Namespace => {
            let cur = find_view(&s, t.kind, Some(&ns), name);
            if let Some(r) = cur
                .as_ref()
                .and_then(|c| delete_preconditions(req, t.kind, name, &c.json))
            {
                return r;
            }
            if let Some(c) = &cur {
                if let Err(r) = crate::webhook::at_store(
                    crate::webhook::Attrs::builtin(t.kind, "", name, "DELETE"),
                    None,
                    Json::parse(&c.json).ok().as_ref(),
                ) {
                    return r;
                }
            }
            match delete_namespace(&mut s, name) {
                Ok(_) => Resp::json(
                    200,
                    cur.map(|v| {
                        v.json
                            .replace(r#""phase":"Active""#, r#""phase":"Terminating""#)
                    })
                    .unwrap_or_default(),
                ),
                Err((code, reason, msg)) => status_err(code, reason, &msg),
            }
        }
        ("DELETE", Some(name), None) => {
            let cur = find_view(&s, t.kind, Some(&ns), name);
            if let Some(r) = cur
                .as_ref()
                .filter(|_| t.kind.writable())
                .and_then(|c| delete_preconditions(req, t.kind, name, &c.json))
            {
                return r;
            }
            if let Some(c) = cur.as_ref().filter(|_| t.kind.writable()) {
                if let Err(r) = crate::webhook::at_store(
                    crate::webhook::Attrs::builtin(t.kind, &ns, name, "DELETE"),
                    None,
                    Json::parse(&c.json).ok().as_ref(),
                ) {
                    return r;
                }
            }
            let deleted = if t.kind == Kind::Pod {
                // gracePeriodSeconds：查询参数或请求体里的 DeleteOptions（kubectl delete --grace-period）
                let grace = req
                    .query
                    .get("gracePeriodSeconds")
                    .and_then(|g| g.parse::<i64>().ok())
                    .or_else(|| {
                        Json::parse(&req.body)
                            .ok()?
                            .get("gracePeriodSeconds")?
                            .i64()
                    })
                    .map(|g| g.max(0) as u64);
                s.find_pod(&ns, name)
                    .is_some_and(|id| crate::lifecycle::delete(&mut s, id, grace))
            } else {
                t.kind.writable() && delete(&mut s, t.kind, &ns, name)
            };
            if deleted {
                Resp::json(200, cur.map(|v| v.json).unwrap_or_default())
            } else if !t.kind.writable() {
                status_err(
                    405,
                    "MethodNotAllowed",
                    &format!("{} cannot be deleted through the API", t.kind.plural()),
                )
            } else {
                not_found(t.kind, name)
            }
        }
        _ => status_err(
            405,
            "MethodNotAllowed",
            "method not allowed on this resource",
        ),
    }
}

fn user_info(u: &crate::auth::User) -> String {
    Obj::new()
        .s("username", &u.name)
        .raw("groups", &json::str_arr(&u.groups))
        .finish()
}

/// `POST /apis/authentication.k8s.io/v1/selfsubjectreviews`：我是谁（kubectl auth whoami，含 --as 伪装后的身份）。
fn whoami(req: &Req) -> Resp {
    let user = req.user.clone().unwrap_or_else(crate::auth::User::admin);
    Resp::json(
        201,
        Obj::new()
            .s("apiVersion", "authentication.k8s.io/v1")
            .s("kind", "SelfSubjectReview")
            .raw("metadata", r#"{"creationTimestamp":null}"#)
            .raw(
                "status",
                &Obj::new().raw("userInfo", &user_info(&user)).finish(),
            )
            .finish(),
    )
}

/// `POST /apis/authentication.k8s.io/v1/tokenreviews`：验证一个令牌（webhook 认证、别的服务用）。
/// `spec.audiences` 为空时按 API 服务器的受众验证。
fn token_review(req: &Req, st: &Shared) -> Resp {
    let j = match parse_body(&req.body) {
        Ok(j) => j,
        Err(e) => return bad(&e),
    };
    let token = j
        .at(&["spec", "token"])
        .and_then(Json::str)
        .unwrap_or("")
        .trim();
    let want: Vec<String> = j
        .at(&["spec", "audiences"])
        .and_then(Json::arr)
        .unwrap_or(&[])
        .iter()
        .filter_map(|a| a.str().map(String::from))
        .collect();
    let s = st.lock().unwrap();
    let auds: Vec<&str> = if want.is_empty() {
        vec![crate::serviceaccount::API_AUDIENCE]
    } else {
        want.iter().map(String::as_str).collect()
    };
    let result = crate::serviceaccount::verify_jwt(&s, token, &auds)
        .map(|(u, aud)| {
            (
                u,
                aud.into_iter()
                    .filter(|a| auds.contains(&a.as_str()))
                    .collect::<Vec<_>>(),
            )
        })
        .or_else(|| {
            // 静态令牌和旧的 aksa_ 令牌只对 API 服务器有效
            want.is_empty()
                .then(|| {
                    s.auth
                        .authenticate(Some(&format!("Bearer {token}")))
                        .or_else(|| crate::serviceaccount::verify(&s, token))
                })
                .flatten()
                .map(|u| (u, vec![crate::serviceaccount::API_AUDIENCE.to_string()]))
        });
    let status = match result {
        Some((u, aud)) => Obj::new()
            .b("authenticated", true)
            .raw("user", &user_info(&u))
            .raw("audiences", &json::str_arr(&aud))
            .finish(),
        None => Obj::new()
            .b("authenticated", false)
            .s("error", "invalid bearer token")
            .finish(),
    };
    Resp::json(
        201,
        Obj::new()
            .s("apiVersion", "authentication.k8s.io/v1")
            .s("kind", "TokenReview")
            .raw("metadata", r#"{"creationTimestamp":null}"#)
            .raw("status", &status)
            .finish(),
    )
}

/// `POST /apis/authorization.k8s.io/v1/selfsubjectaccessreviews`：我能不能做某件事（akctl auth can-i）。
fn self_review(req: &Req, st: &Shared) -> Resp {
    let parsed = if req.ctype.contains("protobuf") {
        ssar_from_protobuf(&req.raw)
    } else {
        parse_body(&req.body)
    };
    let j = match parsed {
        Ok(j) => j,
        Err(e) => return bad(&e),
    };
    let ra = j.at(&["spec", "resourceAttributes"]);
    let g = |k: &str| {
        ra.and_then(|r| r.get(k))
            .and_then(Json::str)
            .map(String::from)
    };
    let mut resource = g("resource").unwrap_or_default();
    if let Some(sub) = g("subresource").filter(|x| !x.is_empty()) {
        resource = format!("{resource}/{sub}");
    }
    let a = crate::auth::Attr {
        verb: g("verb").unwrap_or_default(),
        group: g("group").unwrap_or_default(),
        resource,
        ns: g("namespace").filter(|n| !n.is_empty()),
        name: g("name"),
    };
    let user = req.user.clone().unwrap_or_else(crate::auth::User::admin);
    let allowed = crate::auth::authorize(&st.lock().unwrap(), &user, &a);
    Resp::json(
        201,
        Obj::new()
            .s("apiVersion", "authorization.k8s.io/v1")
            .s("kind", "SelfSubjectAccessReview")
            .raw(
                "status",
                &Obj::new()
                    .b("allowed", allowed)
                    .s("user", &user.name)
                    .finish(),
            )
            .finish(),
    )
}

/// 把 k8s 风格请求翻译成 RBAC 的 (verb, apiGroup, resource, namespace, name)；None 表示任何已认证用户都可以。
pub fn attr_of(req: &Req) -> Option<crate::auth::Attr> {
    let p = req.path.trim_end_matches('/');
    let discovery = p == "/api"
        || p == "/apis"
        || p == "/version"
        || p == "/api/v1"
        || (p.starts_with("/apis/") && p.matches('/').count() == 3);
    if discovery
        || p == "/apis/authorization.k8s.io/v1/selfsubjectaccessreviews"
        || p == "/apis/authentication.k8s.io/v1/selfsubjectreviews"
    {
        return None;
    }
    if p == "/apis/authentication.k8s.io/v1/tokenreviews" {
        return Some(crate::auth::Attr {
            verb: "create".into(),
            group: "authentication.k8s.io".into(),
            resource: "tokenreviews".into(),
            ns: None,
            name: None,
        });
    }
    if let Some((ns, name, _, _)) = parse_proxy(&req.path) {
        let verb = match req.method.as_str() {
            "GET" | "HEAD" => "get",
            "POST" => "create",
            "PUT" => "update",
            "PATCH" => "patch",
            "DELETE" => "delete",
            _ => "unknown",
        };
        return Some(crate::auth::Attr {
            verb: verb.into(),
            group: String::new(),
            resource: "services/proxy".into(),
            ns: Some(ns),
            name: Some(name),
        });
    }
    let Some(t) = parse_path(&req.path) else {
        // 自定义资源（CRD）：按路径里的组和资源授权
        if let Some(c) = crate::crd::parse_path(&req.path) {
            let watch = req
                .query
                .get("watch")
                .is_some_and(|w| w == "true" || w == "1");
            let verb = match (req.method.as_str(), c.name.is_some()) {
                ("GET", false) if watch => "watch",
                ("GET", false) => "list",
                ("GET", true) => "get",
                ("POST", _) => "create",
                ("PUT", _) => "update",
                ("PATCH", _) => "patch",
                ("DELETE", _) => "delete",
                _ => "unknown",
            };
            return Some(crate::auth::Attr {
                verb: verb.into(),
                group: c.group,
                resource: match c.sub {
                    Some(sub) => format!("{}/{sub}", c.plural),
                    None => c.plural,
                },
                ns: c.ns,
                name: c.name,
            });
        }
        // 未知路径：交给路由返回 404，但仍然要求是集群管理员才能探测
        return Some(crate::auth::Attr {
            verb: "get".into(),
            group: "*".into(),
            resource: "*".into(),
            ns: None,
            name: None,
        });
    };
    let watch = req
        .query
        .get("watch")
        .map(|w| w == "true" || w == "1")
        .unwrap_or(false);
    let verb = match (req.method.as_str(), t.name.is_some()) {
        ("GET", false) if watch => "watch",
        ("GET", false) => "list",
        ("GET", true) => "get",
        ("POST", _) => "create",
        ("PUT", _) => "update",
        ("PATCH", _) => "patch",
        ("DELETE", _) => "delete",
        _ => "unknown",
    };
    // exec / portforward 不管是 GET（WebSocket）还是 POST 都按 create 授权，和 Kubernetes 一样
    let verb = if matches!(t.sub.as_deref(), Some("exec" | "attach" | "portforward")) {
        "create"
    } else {
        verb
    };
    let resource = match &t.sub {
        Some(sub) => format!("{}/{sub}", t.kind.plural()),
        None => t.kind.plural().to_string(),
    };
    Some(crate::auth::Attr {
        verb: verb.into(),
        group: t.kind.group().into(),
        resource,
        ns: t.ns.clone(),
        name: t.name.clone(),
    })
}

// ------------------------------------------------------------------ watch

/// `?watch=true`：分块传输，每行一个事件。通过定期对比对象快照产生 ADDED / MODIFIED / DELETED。
pub fn watch<W: Write>(stream: &mut W, req: &Req, st: &Shared) -> std::io::Result<()> {
    let t = match parse_path(&req.path) {
        Some(t) if t.name.is_none() => t,
        Some(_) => {
            let r = status_err(400, "BadRequest", "watch is only supported on collections");
            return crate::api::write_resp(stream, &r);
        }
        None => return crate::crd::watch(stream, req, st),
    };
    let kind = t.kind;
    let table = wants_table(req);
    watch_loop(
        stream,
        req,
        kind.name(),
        kind.api(),
        &kind_key(kind),
        t.ns.clone(),
        || {
            let s = st.lock().unwrap();
            views(&s, kind, t.ns.as_deref())
        },
        |v: &View| {
            if table {
                let s = st.lock().unwrap();
                table_json(&s, kind, std::slice::from_ref(v), &v.rv)
            } else {
                v.json.clone()
            }
        },
    )
}

/// watch 的主循环。`snapshot` 取这类资源现在的对象（同时把变化记进变更日志，见 `rv.rs`），
/// 事件从变更日志里读：带了 `resourceVersion` 就从那个版本之后开始回放，太老的回 410 Expired；
/// 不带（或者是 0）先把现有对象当 ADDED 发一遍。`render` 把对象变成事件里的 object
/// （kubectl get -w 要的是单行 Table）。标签和字段选择器按 k8s 的语义：对象变得不匹配时发 DELETED，
/// 变得匹配时发 ADDED。
#[allow(clippy::too_many_arguments)]
pub(crate) fn watch_loop<W: Write>(
    stream: &mut W,
    req: &Req,
    kind_name: &str,
    api: &str,
    key: &str,
    ns: Option<String>,
    snapshot: impl Fn() -> Vec<View>,
    render: impl Fn(&View) -> String,
) -> std::io::Result<()> {
    let _watching = crate::rv::watching(key);
    let sel = match Selector::parse(
        req.query
            .get("labelSelector")
            .map(String::as_str)
            .unwrap_or(""),
    ) {
        Ok(s) => s,
        Err(e) => return crate::api::write_resp(stream, &bad(&e)),
    };
    let fsel = match FieldSel::parse(
        req.query
            .get("fieldSelector")
            .map(String::as_str)
            .unwrap_or(""),
    )
    .and_then(|f| match Kind::of_api(api, kind_name) {
        Some(k) => f.with_kind(k),
        None => Ok(f),
    }) {
        Ok(f) => f,
        Err(e) => return crate::api::write_resp(stream, &bad(&e)),
    };
    let mut timeout: u64 = req
        .query
        .get("timeoutSeconds")
        .and_then(|v| v.parse().ok())
        .unwrap_or(300)
        .min(1800);
    // 请求的 `timeout`（Go 的时长写法，kubectl --request-timeout 发的）也管住 watch，和 k8s 一样
    // （0 是不限）
    if let Some(t) = req
        .query
        .get("timeout")
        .and_then(|v| go_duration_secs(v))
        .filter(|t| *t > 0)
    {
        timeout = timeout.min(t);
    }
    let from_rv = req
        .query
        .get("resourceVersion")
        .cloned()
        .unwrap_or_default();
    let bookmarks = req
        .query
        .get("allowWatchBookmarks")
        .map(|v| v == "true")
        .unwrap_or(false);
    let initial = req
        .query
        .get("sendInitialEvents")
        .is_some_and(|v| v == "true");
    let matches = |v: &View| sel.matches(&v.labels) && fsel.matches(v);
    let in_ns = |v: &View| ns.as_deref().is_none_or(|n| v.ns == n);
    let ident = |v: &View| (v.ns.clone(), v.name.clone());
    // protobuf 的事件流（pbx.rs）：客户端要 protobuf、这类资源有 protobuf 编码、不是表格时
    let pb = crate::api::wants_protobuf()
        && (crate::pbx::known(api, kind_name) || crate::pbx::meta_target().is_some())
        && !req.accept.contains("as=Table");
    WATCH_PB.with(|w| w.set(pb));
    let ctype = if pb {
        "application/vnd.kubernetes.protobuf;stream=watch"
    } else {
        "application/json"
    };
    write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n")?;
    stream.flush()?;
    let bookmark = |stream: &mut W, rv: u64, end: bool| -> std::io::Result<()> {
        let mut meta = Obj::new().s("resourceVersion", &rv.to_string());
        if end {
            meta = meta.raw("annotations", r#"{"k8s.io/initial-events-end":"true"}"#);
        }
        send_event(
            stream,
            "BOOKMARK",
            &Obj::new()
                .s("kind", kind_name)
                .s("apiVersion", api)
                .raw("metadata", &meta.finish())
                .finish(),
        )
    };
    let expired = |stream: &mut W, rv: &str, oldest: u64| -> std::io::Result<()> {
        send_event(
            stream,
            "ERROR",
            &Obj::new()
                .s("kind", "Status")
                .s("apiVersion", "v1")
                .raw("metadata", "{}")
                .s("status", "Failure")
                .s(
                    "message",
                    &format!("too old resource version: {rv} ({oldest})"),
                )
                .s("reason", "Expired")
                .n("code", 410)
                .finish(),
        )?;
        stream.write_all(b"0\r\n\r\n")?;
        stream.flush()
    };
    // 客户端已经知道的（匹配选择器的）对象
    let mut seen: std::collections::HashSet<(String, String)> = std::collections::HashSet::new();
    let current = snapshot();
    let mut cursor: u64;
    let resume = (!initial && !from_rv.is_empty() && from_rv != "0")
        .then(|| from_rv.parse::<u64>().ok())
        .flatten();
    match resume {
        None if !initial && !from_rv.is_empty() && from_rv != "0" => {
            // 不是数字的版本号（比如别的服务器给的）：当作太老
            return expired(stream, &from_rv, crate::rv::current());
        }
        None => {
            cursor = crate::rv::current();
            for v in current.iter().filter(|v| matches(v)) {
                send_event(stream, "ADDED", &render(v))?;
                seen.insert(ident(v));
            }
            if initial {
                bookmark(stream, cursor, true)?;
            }
        }
        Some(n) => {
            cursor = n;
            // 在 n 之后没变过的、现在匹配的对象，客户端那次 list 已经拿到了
            for v in current.iter().filter(|v| matches(v)) {
                if v.rv.parse::<u64>().is_ok_and(|r| r <= n) {
                    seen.insert(ident(v));
                }
            }
            // 在 n 之后变过的：第一条变更不是 ADDED，说明 n 的时候它已经在了；按那条变更里的对象估计当时是否匹配
            if let Ok(ch) = crate::rv::since(key, n) {
                let mut first: std::collections::HashSet<(String, String)> = Default::default();
                for c in &ch {
                    if first.insert(ident(&c.view)) && c.ty != "ADDED" && matches(&c.view) {
                        seen.insert(ident(&c.view));
                    }
                }
            }
        }
    }
    let deadline = Instant::now() + Duration::from_secs(timeout);
    let mut idle = Instant::now();
    let mut first_round = true;
    while Instant::now() < deadline {
        if !first_round {
            std::thread::sleep(Duration::from_millis(250));
            snapshot();
        }
        first_round = false;
        let changes = match crate::rv::since(key, cursor) {
            Ok(c) => c,
            Err(oldest) => return expired(stream, &cursor.to_string(), oldest),
        };
        let mut sent = false;
        for c in changes {
            cursor = cursor.max(c.rv);
            if !in_ns(&c.view) {
                continue;
            }
            let k = ident(&c.view);
            let was = seen.contains(&k);
            let ty = match (c.ty, matches(&c.view), was) {
                ("DELETED", _, true) => Some("DELETED"),
                ("DELETED", _, false) => None,
                (_, true, true) => Some("MODIFIED"),
                (_, true, false) => Some("ADDED"),
                (_, false, true) => Some("DELETED"),
                (_, false, false) => None,
            };
            let Some(ty) = ty else { continue };
            if ty == "DELETED" {
                seen.remove(&k);
            } else {
                seen.insert(k);
            }
            send_event(stream, ty, &render(&c.view))?;
            sent = true;
        }
        // 长时间没事件时发一个 BOOKMARK（客户端要了 allowWatchBookmarks 才发）
        if !sent && bookmarks && idle.elapsed() > Duration::from_secs(15) {
            bookmark(stream, crate::rv::current().max(cursor), false)?;
            idle = Instant::now();
        }
        if sent {
            idle = Instant::now();
        }
    }
    stream.write_all(b"0\r\n\r\n")?;
    stream.flush()
}

/// Go 的时长（`2s`、`1m30s`、`500ms`、`1h`）→ 秒（向上取整）
pub fn go_duration_secs(v: &str) -> Option<u64> {
    let mut total = 0f64;
    let mut rest = v.trim();
    if rest.is_empty() {
        return None;
    }
    while !rest.is_empty() {
        let n_end = rest
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .unwrap_or(rest.len());
        let n: f64 = rest[..n_end].parse().ok()?;
        rest = &rest[n_end..];
        let u_end = rest
            .find(|c: char| c.is_ascii_digit() || c == '.')
            .unwrap_or(rest.len());
        let mul = match &rest[..u_end] {
            "ns" => 1e-9,
            "us" | "µs" => 1e-6,
            "ms" => 1e-3,
            "s" => 1.0,
            "m" => 60.0,
            "h" => 3600.0,
            _ => return None,
        };
        total += n * mul;
        rest = &rest[u_end..];
    }
    Some(total.ceil() as u64)
}

thread_local! {
    /// 这个线程上的 watch 发 protobuf 帧（`watch_loop` 开始时定下）
    static WATCH_PB: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// 请求的路径是一个自定义资源：(版本, CRD 的 kind)
fn custom_kind(req: &Req, st: &Shared) -> Option<(String, String)> {
    let t = crate::crd::parse_path(&req.path)?;
    let s = st.lock().unwrap();
    let crd = crate::crd::by_group_plural(&s, &t.group, &t.plural)?;
    crd.version(&t.version)?;
    Some((t.version.clone(), crd.kind.clone()))
}

fn send_event<W: Write>(stream: &mut W, kind: &str, obj: &str) -> std::io::Result<()> {
    // metadata 客户端的 watch（`as=PartialObjectMetadata`，pbx.rs）：事件里只有元数据（书签照样）
    let partial = crate::pbx::partial_event(obj);
    let obj = partial.as_deref().unwrap_or(obj);
    if WATCH_PB.with(|w| w.get()) {
        if let Some(f) = crate::pbx::watch_frame(kind, obj) {
            write!(stream, "{:x}\r\n", f.len())?;
            stream.write_all(&f)?;
            stream.write_all(b"\r\n")?;
            return stream.flush();
        }
    }
    let line = format!("{{\"type\":\"{kind}\",\"object\":{obj}}}\n");
    write!(stream, "{:x}\r\n{}\r\n", line.len(), line)?;
    stream.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scheduler;
    use crate::state::Node;
    use std::collections::HashMap;
    use std::sync::mpsc;
    use std::time::Instant;

    fn req(method: &str, path: &str, body: &str) -> Req {
        Req {
            method: method.into(),
            path: path.into(),
            query: HashMap::new(),
            body: body.into(),
            auth: None,
            user: None,
            ..Default::default()
        }
    }

    fn reqq(method: &str, path: &str, q: &[(&str, &str)]) -> Req {
        Req {
            method: method.into(),
            path: path.into(),
            query: q
                .iter()
                .map(|(a, b)| (a.to_string(), b.to_string()))
                .collect(),
            body: String::new(),
            auth: None,
            user: None,
            ..Default::default()
        }
    }

    fn add_node(st: &Shared, name: &str) -> mpsc::Receiver<String> {
        let (tx, rx) = mpsc::channel();
        st.lock().unwrap().nodes.insert(
            name.into(),
            Node {
                name: name.into(),
                cpus: 1,
                mem_mb: 256,
                vmx: "off".into(),
                virt: "none".into(),
                l2: "skip".into(),
                ip: None,
                podnet: None,
                pod_ip: None,
                user: Default::default(),
                disk_mb: 0,
                devices: Vec::new(),
                features: Vec::new(),
                mem_pressure: false,
                nested: false,
                caps: vec!["kv".into()],
                version: "0.1".into(),
                free_mb: 100,
                done: 0,
                hooks: 0,
                conn: 1,
                connected: true,
                last_seen: Instant::now(),
                running: Vec::new(),
                slots: 1,
                tx: Some(tx),
                assigned: 0,
                joined: crate::state::unix_now(),
            },
        );
        rx
    }

    /// 模拟节点：把发给它的 RUN 当成成功完成，返回收到的 RUN 行。
    fn drain(st: &Shared, node: &str, rx: &mpsc::Receiver<String>) -> Vec<String> {
        let mut runs = Vec::new();
        while let Ok(line) = rx.try_recv() {
            let m = ak_proto::Msg::parse(&line).unwrap();
            if m.verb == "RUN" {
                let id = m.get_u64("task").unwrap();
                st.lock()
                    .unwrap()
                    .finish_task(node, id, true, "ok".into(), 1);
                runs.push(line.clone());
            }
        }
        runs
    }

    fn step(st: &Shared, nodes: &[(&str, &mpsc::Receiver<String>)]) -> Vec<String> {
        let mut runs = Vec::new();
        for _ in 0..4 {
            {
                let mut s = st.lock().unwrap();
                reconcile(&mut s);
                scheduler::tick(&mut s);
            }
            for (n, rx) in nodes {
                runs.extend(drain(st, n, rx));
            }
        }
        runs
    }

    #[test]
    fn paths() {
        assert_eq!(
            parse_path("/api/v1/namespaces/a/pods/x/log").unwrap(),
            Target {
                kind: Kind::Pod,
                ns: Some("a".into()),
                name: Some("x".into()),
                sub: Some("log".into())
            }
        );
        assert_eq!(
            parse_path("/apis/apps/v1/deployments").unwrap().kind,
            Kind::Deployment
        );
        assert_eq!(
            parse_path("/api/v1/nodes/n1").unwrap().name.as_deref(),
            Some("n1")
        );
        assert!(parse_path("/api/v1/pods/x").is_none());
        assert!(parse_path("/apis/apps/v1/namespaces/a/jobs").is_none());
        assert_eq!(
            parse_path("/api/v1/namespaces").unwrap().kind,
            Kind::Namespace
        );
    }

    #[test]
    fn selectors() {
        let l: Vec<(String, String)> =
            vec![("app".into(), "web".into()), ("tier".into(), "ai".into())];
        for (s, want) in [
            ("app=web", true),
            ("app==web,tier=ai", true),
            ("app!=web", false),
            ("tier", true),
            ("!tier", false),
            ("!debug", true),
            ("app in (web, api)", true),
            ("app notin (web)", false),
            ("env notin (prod)", true),
            ("", true),
        ] {
            assert_eq!(Selector::parse(s).unwrap().matches(&l), want, "{s}");
        }
        assert!(Selector::parse("app in web").is_err());
    }

    #[test]
    fn crud_yaml_patch_conflict() {
        let st = crate::new_state();
        let pod = "apiVersion: v1\nkind: Pod\nmetadata:\n  name: hello\n  labels: {app: demo}\nspec:\n  program: |\n    1 .\n";
        let r = route(&req("POST", "/api/v1/namespaces/default/pods", pod), &st);
        assert_eq!(r.code, 201, "{}", r.body);
        assert_eq!(
            route(&req("POST", "/api/v1/namespaces/default/pods", pod), &st).code,
            409
        );
        let got = Json::parse(
            &route(
                &req("GET", "/api/v1/namespaces/default/pods/hello", ""),
                &st,
            )
            .body,
        )
        .unwrap();
        let rv = got
            .at(&["metadata", "resourceVersion"])
            .and_then(Json::str)
            .unwrap()
            .to_string();
        // 改标签：PATCH
        let r = route(
            &req(
                "PATCH",
                "/api/v1/namespaces/default/pods/hello",
                r#"{"metadata":{"labels":{"app":"demo2","x":"1"}}}"#,
            ),
            &st,
        );
        assert_eq!(r.code, 200, "{}", r.body);
        // 拿旧版本号 PUT → 冲突
        let stale = format!(
            r#"{{"metadata":{{"name":"hello","resourceVersion":"{rv}"}},"spec":{{"program":"1 .\n"}}}}"#
        );
        assert_eq!(
            route(
                &req("PUT", "/api/v1/namespaces/default/pods/hello", &stale),
                &st
            )
            .code,
            409
        );
        // 改 Pod 规格 → 不可变
        assert_eq!(
            route(
                &req(
                    "PATCH",
                    "/api/v1/namespaces/default/pods/hello",
                    r#"{"spec":{"program":"2 ."}}"#
                ),
                &st
            )
            .code,
            422
        );
        // 选择器
        let l = route(
            &reqq(
                "GET",
                "/api/v1/namespaces/default/pods",
                &[("labelSelector", "app=demo2")],
            ),
            &st,
        );
        assert!(l.body.contains("\"hello\""));
        let l = route(
            &reqq("GET", "/api/v1/pods", &[("labelSelector", "app=demo")]),
            &st,
        );
        assert!(!l.body.contains("\"hello\""));
        assert_eq!(
            route(
                &req("DELETE", "/api/v1/namespaces/default/pods/hello", ""),
                &st
            )
            .code,
            200
        );
        assert_eq!(
            route(
                &req("GET", "/api/v1/namespaces/default/pods/hello", ""),
                &st
            )
            .code,
            404
        );
    }

    #[test]
    fn configmap_secret_env_injection() {
        let st = crate::new_state();
        let ra = add_node(&st, "a");
        let cm = r#"{"kind":"ConfigMap","metadata":{"name":"settings"},"data":{"GREETING":"hi","MODE":"fast"}}"#;
        let sec = r#"{"kind":"Secret","metadata":{"name":"creds"},"data":{"token":"czNjcjN0"},"stringData":{"user":"bob"}}"#;
        assert_eq!(
            route(
                &req("POST", "/api/v1/namespaces/default/configmaps", cm),
                &st
            )
            .code,
            201
        );
        assert_eq!(
            route(&req("POST", "/api/v1/namespaces/default/secrets", sec), &st).code,
            201
        );
        let got = route(
            &req("GET", "/api/v1/namespaces/default/secrets/creds", ""),
            &st,
        )
        .body;
        assert!(got.contains("\"user\":\"Ym9i\""), "{got}");
        let pod = r#"{"kind":"Pod","metadata":{"name":"p"},"spec":{"program":"1 .","envFrom":[{"configMapRef":{"name":"settings"},"prefix":"CFG_"}],"env":[{"name":"TOKEN","valueFrom":{"secretKeyRef":{"name":"creds","key":"token"}}},{"name":"CFG_MODE","value":"override"}]}}"#;
        assert_eq!(
            route(&req("POST", "/api/v1/namespaces/default/pods", pod), &st).code,
            201
        );
        let runs = step(&st, &[("a", &ra)]);
        let m = ak_proto::Msg::parse(&runs[0]).unwrap();
        let env = m.get_text("env").unwrap();
        assert!(env.contains("CFG_GREETING=hi\n"), "{env}");
        assert!(env.contains("CFG_MODE=override\n"), "{env}");
        assert!(env.contains("TOKEN=s3cr3t\n"), "{env}");
        // 引用不存在的 Secret：Pod 停在 Pending 并给出原因
        let bad = r#"{"kind":"Pod","metadata":{"name":"q"},"spec":{"program":"1 .","env":[{"name":"X","valueFrom":{"secretKeyRef":{"name":"nope","key":"k"}}}]}}"#;
        route(&req("POST", "/api/v1/namespaces/default/pods", bad), &st);
        step(&st, &[("a", &ra)]);
        let q = route(&req("GET", "/api/v1/namespaces/default/pods/q", ""), &st).body;
        assert!(
            q.contains("\"phase\":\"Pending\"") && q.contains("secret \\\"nope\\\" has no key"),
            "{q}"
        );
    }

    #[test]
    fn deployment_rolling_update_and_rollback() {
        let st = crate::new_state();
        let ra = add_node(&st, "a");
        let dep = r#"{"kind":"Deployment","metadata":{"name":"agents"},"spec":{"replicas":2,"template":{"metadata":{"labels":{"app":"agent"}},"spec":{"program":"1 ."}}}}"#;
        assert_eq!(
            route(
                &req("POST", "/apis/apps/v1/namespaces/default/deployments", dep),
                &st
            )
            .code,
            201
        );
        for _ in 0..3 {
            step(&st, &[("a", &ra)]);
        }
        let r = route(
            &req(
                "PATCH",
                "/apis/apps/v1/namespaces/default/deployments/agents",
                r#"{"spec":{"template":{"spec":{"program":"2 ."}}}}"#,
            ),
            &st,
        );
        assert_eq!(r.code, 200, "{}", r.body);
        let runs = step(&st, &[("a", &ra)]);
        assert!(!runs.is_empty());
        // 新跑的 Pod 都是新程序
        for l in &runs {
            assert_eq!(
                ak_proto::Msg::parse(l).unwrap().get_text("prog").as_deref(),
                Some("2 .")
            );
        }
        let d = Json::parse(
            &route(
                &req(
                    "GET",
                    "/apis/apps/v1/namespaces/default/deployments/agents",
                    "",
                ),
                &st,
            )
            .body,
        )
        .unwrap();
        assert_eq!(d.at(&["status", "revision"]).and_then(Json::u64), Some(2));
        assert_eq!(
            d.at(&["status", "rolloutComplete"]),
            Some(&Json::Bool(true))
        );
        // 回滚
        assert_eq!(
            route(
                &req(
                    "POST",
                    "/apis/apps/v1/namespaces/default/deployments/agents/rollback",
                    ""
                ),
                &st
            )
            .code,
            200
        );
        let runs = step(&st, &[("a", &ra)]);
        assert_eq!(
            ak_proto::Msg::parse(&runs[0])
                .unwrap()
                .get_text("prog")
                .as_deref(),
            Some("1 .")
        );
        // scale + 级联删除
        assert_eq!(
            route(
                &req(
                    "PATCH",
                    "/apis/apps/v1/namespaces/default/deployments/agents/scale",
                    r#"{"spec":{"replicas":0}}"#
                ),
                &st
            )
            .code,
            200
        );
        assert_eq!(
            route(
                &req(
                    "DELETE",
                    "/apis/apps/v1/namespaces/default/deployments/agents",
                    ""
                ),
                &st
            )
            .code,
            200
        );
        assert_eq!(
            owned(&st.lock().unwrap(), "default", "Deployment", "agents").count(),
            0
        );
    }

    #[test]
    fn service_call_routes_to_backend_and_answers_caller() {
        let st = crate::new_state();
        let (ra, rb) = (add_node(&st, "a"), add_node(&st, "b"));
        let dep = r#"{"kind":"Deployment","metadata":{"name":"echo"},"spec":{"replicas":0,"template":{"metadata":{"labels":{"app":"echo"}},"spec":{"program":"\"REQUEST\" env@ emit"}}}}"#;
        assert_eq!(
            route(
                &req("POST", "/apis/apps/v1/namespaces/default/deployments", dep),
                &st
            )
            .code,
            201
        );
        let svc =
            r#"{"kind":"Service","metadata":{"name":"echo"},"spec":{"selector":{"app":"echo"}}}"#;
        assert_eq!(
            route(
                &req("POST", "/api/v1/namespaces/default/services", svc),
                &st
            )
            .code,
            201
        );
        let body = route(
            &req("GET", "/api/v1/namespaces/default/services/echo", ""),
            &st,
        )
        .body;
        assert!(body.contains(r#""backends":["echo"]"#), "{body}");
        // 调用方：节点 a 上的任务 77 发起 call
        {
            let mut s = st.lock().unwrap();
            s.nodes.get_mut("a").unwrap().running = vec![77];
            crate::k8s::start_call(&mut s, "default", "echo", "ping", "a", 77).unwrap();
            assert!(crate::k8s::start_call(&mut s, "default", "nope", "x", "a", 77).is_err());
            reconcile(&mut s);
            scheduler::tick(&mut s);
        }
        // 被调用的 Pod 只能落到空闲的 b 上；它的 REQUEST 环境变量是 ping
        let mut run = None;
        while let Ok(l) = rb.try_recv() {
            if l.starts_with("RUN") {
                run = Some(l);
            }
        }
        let m = ak_proto::Msg::parse(run.as_ref().expect("callee scheduled on b")).unwrap();
        assert!(m.get_text("env").unwrap().contains("REQUEST=ping"));
        st.lock()
            .unwrap()
            .finish_task("b", m.get_u64("task").unwrap(), true, "pong".into(), 3);
        let answer = ra
            .try_iter()
            .find(|l| l.starts_with("ANSWER"))
            .expect("caller answered");
        let a = ak_proto::Msg::parse(&answer).unwrap();
        assert_eq!(a.get_u64("task"), Some(77));
        assert_eq!(a.get_text("text").as_deref(), Some("pong"));
    }

    #[test]
    fn job_runs_to_completion_and_is_immutable() {
        let st = crate::new_state();
        let (ra, rb) = (add_node(&st, "a"), add_node(&st, "b"));
        let job = r#"{"kind":"Job","metadata":{"name":"batch"},"spec":{"completions":5,"parallelism":2,"template":{"spec":{"program":"1 ."}}}}"#;
        assert_eq!(
            route(
                &req("POST", "/apis/batch/v1/namespaces/default/jobs", job),
                &st
            )
            .code,
            201
        );
        for _ in 0..10 {
            step(&st, &[("a", &ra), ("b", &rb)]);
        }
        let s = st.lock().unwrap();
        let j = &s.jobs[&("default".into(), "batch".into())];
        assert_eq!(j.condition, Some("Complete"));
        assert_eq!(j.succeeded, 5);
        drop(s);
        let r = route(
            &req(
                "PATCH",
                "/apis/batch/v1/namespaces/default/jobs/batch",
                r#"{"spec":{"template":{"spec":{"program":"9 ."}}}}"#,
            ),
            &st,
        );
        assert_eq!(r.code, 422);
    }

    #[test]
    fn daemonset_keeps_one_pod_per_matching_node() {
        let st = crate::new_state();
        let (ra, rb) = (add_node(&st, "a"), add_node(&st, "b"));
        let ds = r#"{"kind":"DaemonSet","metadata":{"name":"probe"},"spec":{"template":{"metadata":{"labels":{"app":"probe"}},"spec":{"program":"node emit"}}}}"#;
        let r = route(
            &req("POST", "/apis/apps/v1/namespaces/default/daemonsets", ds),
            &st,
        );
        assert_eq!(r.code, 201, "{}", r.body);
        let runs = step(&st, &[("a", &ra), ("b", &rb)]);
        // 两个节点都跑过，且每个 Pod 都钉在自己的节点上
        assert!(runs.len() >= 2);
        let mut s = st.lock().unwrap();
        reconcile(&mut s);
        let pods: Vec<_> = owned(&s, "default", "DaemonSet", "probe").collect();
        for n in ["a", "b"] {
            assert!(
                pods.iter().any(|t| t.node.as_deref() == Some(n)),
                "no pod ran on {n}"
            );
            assert_eq!(
                pods.iter()
                    .filter(|t| !t.phase.finished() && t.spec.node.as_deref() == Some(n))
                    .count(),
                1
            );
        }
        assert_eq!(s.daemonsets[&("default".into(), "probe".into())].desired, 2);
        drop(s);
        // 节点掉线后不再给它建 Pod
        st.lock().unwrap().nodes.get_mut("b").unwrap().connected = false;
        step(&st, &[("a", &ra)]);
        let s = st.lock().unwrap();
        assert_eq!(s.daemonsets[&("default".into(), "probe".into())].desired, 1);
        assert!(owned(&s, "default", "DaemonSet", "probe")
            .all(|t| t.phase.finished() || t.spec.node.as_deref() == Some("a")));
    }

    #[test]
    fn statefulset_has_stable_names_order_and_sticky_nodes() {
        let st = crate::new_state();
        let (ra, rb) = (add_node(&st, "a"), add_node(&st, "b"));
        let sts = r#"{"kind":"StatefulSet","metadata":{"name":"mem"},"spec":{"replicas":3,"template":{"spec":{"program":"\"POD_NAME\" env@ emit"}}}}"#;
        let r = route(
            &req("POST", "/apis/apps/v1/namespaces/default/statefulsets", sts),
            &st,
        );
        assert_eq!(r.code, 201, "{}", r.body);
        {
            // 第一轮只建 mem-0：前一个没跑起来，后面的不建
            let mut s = st.lock().unwrap();
            reconcile(&mut s);
            assert!(s.find_pod("default", "mem-0").is_some());
            assert!(s.find_pod("default", "mem-1").is_none());
        }
        let runs = step(&st, &[("a", &ra), ("b", &rb)]);
        // env 在线上是十六进制编码的："POD_NAME=mem-2"
        let want = ak_proto::hex_encode(b"POD_NAME=mem-2");
        assert!(runs.iter().any(|l| l.contains(&want)), "{runs:?}");
        let mut s = st.lock().unwrap();
        reconcile(&mut s);
        let d = &s.statefulsets[&("default".into(), "mem".into())];
        assert_eq!(d.sticky.len(), 3);
        // 再建出来的同名 Pod 钉在第一次跑的节点上
        for i in 0..3u64 {
            let id = s.find_pod("default", &format!("mem-{i}")).unwrap();
            assert_eq!(s.tasks[&id].spec.node.as_ref(), d.sticky.get(&i));
        }
        drop(s);
        // 缩容到 1：mem-1、mem-2 被删，不再重建
        let r = route(
            &req(
                "PATCH",
                "/apis/apps/v1/namespaces/default/statefulsets/mem/scale",
                r#"{"spec":{"replicas":1}}"#,
            ),
            &st,
        );
        assert_eq!(r.code, 200, "{}", r.body);
        step(&st, &[("a", &ra), ("b", &rb)]);
        let s = st.lock().unwrap();
        assert!(s.find_pod("default", "mem-0").is_some());
        assert!(s.find_pod("default", "mem-1").is_none());
        assert!(s.find_pod("default", "mem-2").is_none());
    }

    #[test]
    fn cronjob_creates_jobs_and_trims_history() {
        let st = crate::new_state();
        let ra = add_node(&st, "a");
        let cj = r#"{"kind":"CronJob","metadata":{"name":"tick"},"spec":{"schedule":"@every 1s","successfulJobsHistoryLimit":2,"jobTemplate":{"spec":{"template":{"spec":{"program":"1 ."}}}}}}"#;
        let r = route(
            &req("POST", "/apis/batch/v1/namespaces/default/cronjobs", cj),
            &st,
        );
        assert_eq!(r.code, 201, "{}", r.body);
        let bad = r#"{"kind":"CronJob","metadata":{"name":"bad"},"spec":{"schedule":"99 * * * *","jobTemplate":{"spec":{"template":{"spec":{"program":"1 ."}}}}}}"#;
        assert_eq!(
            route(
                &req("POST", "/apis/batch/v1/namespaces/default/cronjobs", bad),
                &st
            )
            .code,
            400
        );
        let key = ("default".to_string(), "tick".to_string());
        for _ in 0..4 {
            // 假装上次运行是很久以前，让它马上到期
            st.lock()
                .unwrap()
                .cronjobs
                .get_mut(&key)
                .unwrap()
                .last_schedule = Some(1);
            step(&st, &[("a", &ra)]);
        }
        let s = st.lock().unwrap();
        let jobs: Vec<_> = s
            .jobs
            .values()
            .filter(|j| j.meta.owner.as_ref().map(|o| o.1.as_str()) == Some("tick"))
            .collect();
        assert!(jobs.len() <= 3, "history not trimmed: {}", jobs.len());
        assert!(jobs.iter().any(|j| j.condition == Some("Complete")));
        assert_eq!(s.cronjobs[&key].seq, 4);
        drop(s);
        // 删除 CronJob 连同它的 Job 一起删
        assert_eq!(
            route(
                &req(
                    "DELETE",
                    "/apis/batch/v1/namespaces/default/cronjobs/tick",
                    ""
                ),
                &st
            )
            .code,
            200
        );
        assert!(st.lock().unwrap().jobs.is_empty());
    }

    #[test]
    fn kubectl_discovery_table_patches_and_annotations() {
        let st = crate::new_state();
        let r = route(&req("GET", "/api/v1", ""), &st);
        assert!(r.body.contains(r#""name":"pods""#) && r.body.contains(r#""name":"pods/log""#));
        let r = route(&req("GET", "/apis/apps/v1", ""), &st);
        assert!(
            r.body.contains(r#""name":"statefulsets/scale""#),
            "{}",
            r.body
        );
        assert!(route(&req("GET", "/apis", ""), &st)
            .body
            .contains("preferredVersion"));
        assert_eq!(route(&req("GET", "/apis/nope/v1", ""), &st).code, 404);
        // kubectl apply 带着 last-applied 注解来创建
        let pod = r#"{"apiVersion":"v1","kind":"Pod","metadata":{"name":"k","annotations":{"kubectl.kubernetes.io/last-applied-configuration":"{}"}},"spec":{"program":"1 ."}}"#;
        let r = route(&req("POST", "/api/v1/namespaces/default/pods", pod), &st);
        assert_eq!(r.code, 201);
        assert!(r.body.contains("last-applied-configuration"), "{}", r.body);
        assert!(r.body.contains(r#""creationTimestamp":"20"#), "{}", r.body);
        assert!(r.body.contains(r#""containers":[{"name":"agent""#));
        // 表格输出
        let mut q = req("GET", "/api/v1/namespaces/default/pods", "");
        q.accept = "application/json;as=Table;v=v1;g=meta.k8s.io,application/json".into();
        let r = route(&q, &st);
        let t = Json::parse(&r.body).unwrap();
        assert_eq!(t.get("kind").and_then(Json::str), Some("Table"));
        let row = &t.get("rows").and_then(Json::arr).unwrap()[0];
        assert!(row.get("cells").unwrap().to_string().contains(r#""k""#));
        assert_eq!(
            row.at(&["object", "metadata", "name"]).and_then(Json::str),
            Some("k")
        );
        // fieldSelector
        let r = route(
            &reqq(
                "GET",
                "/api/v1/namespaces/default/pods",
                &[("fieldSelector", "metadata.name=zzz")],
            ),
            &st,
        );
        assert!(r.body.contains(r#""items":[]"#), "{}", r.body);
        let r = route(
            &reqq(
                "GET",
                "/api/v1/pods",
                &[("fieldSelector", "spec.nodeName=nope")],
            ),
            &st,
        );
        // 任意字段路径都能当字段选择器用
        assert_eq!(r.code, 200, "{}", r.body);
        assert!(r.body.contains(r#""items":[]"#), "{}", r.body);
        let r = route(
            &reqq("GET", "/api/v1/pods", &[("fieldSelector", "spec..x=1")]),
            &st,
        );
        assert_eq!(r.code, 400);
        // strategic merge patch（去掉指令键）和 JSON patch
        let mut p = req(
            "PATCH",
            "/api/v1/namespaces/default/pods/k",
            r#"{"metadata":{"labels":{"tier":"x"},"$setElementOrder/foo":[]}}"#,
        );
        p.ctype = "application/strategic-merge-patch+json".into();
        let r = route(&p, &st);
        assert_eq!(r.code, 200, "{}", r.body);
        assert!(r.body.contains(r#""tier":"x""#));
        let mut p = req(
            "PATCH",
            "/api/v1/namespaces/default/pods/k",
            r#"[{"op":"test","path":"/metadata/labels/tier","value":"x"},{"op":"replace","path":"/metadata/labels/tier","value":"y"},{"op":"add","path":"/metadata/annotations/note","value":"hi"}]"#,
        );
        p.ctype = "application/json-patch+json".into();
        let r = route(&p, &st);
        assert_eq!(r.code, 200, "{}", r.body);
        assert!(
            r.body.contains(r#""tier":"y""#) && r.body.contains(r#""note":"hi""#),
            "{}",
            r.body
        );
        let mut p = req("PATCH", "/api/v1/namespaces/default/pods/k", r#"{}"#);
        p.ctype = "application/apply-patch+yaml".into();
        // server-side apply 要 fieldManager
        assert_eq!(route(&p, &st).code, 400);
        assert_eq!(
            route(&req("DELETE", "/api/v1/namespaces/default/pods/k", ""), &st).code,
            200
        );
        assert!(st.lock().unwrap().annotations.is_empty());
    }

    #[test]
    fn ssar_protobuf_envelope() {
        // 手工编码：Unknown{raw: SSAR{spec: {resourceAttributes: {verb: "create", resource: "pods", namespace: "default"}}}}
        fn ld(field: u8, v: &[u8]) -> Vec<u8> {
            let mut o = vec![(field << 3) | 2, v.len() as u8];
            o.extend_from_slice(v);
            o
        }
        let mut attrs = ld(1, b"default");
        attrs.extend(ld(2, b"create"));
        attrs.extend(ld(5, b"pods"));
        let ssar = ld(2, &ld(1, &attrs));
        let mut body = b"k8s\0".to_vec();
        body.extend(ld(1, &ld(2, b"SelfSubjectAccessReview")));
        body.extend(ld(2, &ssar));
        let j = ssar_from_protobuf(&body).unwrap();
        assert_eq!(
            j.at(&["spec", "resourceAttributes", "verb"])
                .and_then(Json::str),
            Some("create")
        );
        assert_eq!(
            j.at(&["spec", "resourceAttributes", "resource"])
                .and_then(Json::str),
            Some("pods")
        );
        let st = crate::new_state();
        let mut r = req(
            "POST",
            "/apis/authorization.k8s.io/v1/selfsubjectaccessreviews",
            "",
        );
        r.ctype = "application/vnd.kubernetes.protobuf".into();
        r.raw = body;
        let resp = route(&r, &st);
        assert_eq!(resp.code, 201, "{}", resp.body);
        assert!(resp.body.contains(r#""allowed":true"#));
    }
}
