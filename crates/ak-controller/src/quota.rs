//! 命名空间级别的资源管控：`v1/ResourceQuota` 和 `v1/LimitRange`。
//!
//! - **LimitRange**（`spec.limits[]`，`type: Container` 或 `Pod`）：Pod 创建时，没写的
//!   `limits` 用 `default` 补上、没写的 `requests` 用 `defaultRequest` 补上（没有 defaultRequest
//!   时等于补好的 limits，和 Kubernetes 一样），再检查 `min` / `max`，超出范围就拒绝。
//! - **ResourceQuota**（`spec.hard`）：创建对象时检查命名空间里已用的量加上新对象会不会超过上限，
//!   超过就拒绝（403 Forbidden，`exceeded quota`）。支持 `pods`、`requests.cpu` / `cpu`、
//!   `requests.memory` / `memory`、`limits.cpu`、`limits.memory`、`requests.storage`、
//!   `persistentvolumeclaims`、`services`、`configmaps`、`secrets`、`serviceaccounts`，以及
//!   `count/<资源>` 的写法，和扩展资源的 `requests.<名字>`（`requests.example.com/gpu`，按 Pod 的 limits 计）。配额里有 CPU / 内存项时，没写对应 requests / limits 的 Pod 会被拒绝。
//!   只算没结束的 Pod（Succeeded / Failed 的不算）。`status.used` 每次读时现算。
//!
//! - 作用范围（`spec.scopes` / `spec.scopeSelector`）：带范围的配额只管匹配的 Pod，只能写 Pod 相关的项
//!   （`pods`、cpu、内存；`BestEffort` 只能写 `pods`）。`BestEffort` / `NotBestEffort` 看 Pod 有没有写
//!   requests / limits，`PriorityClass` 按 `priorityClassName` 匹配（In / NotIn / Exists / DoesNotExist），
//!   `Terminating` / `NotTerminating` 看 `activeDeadlineSeconds`：akd 的 Pod 没有这个字段，所以所有 Pod
//!   都算 NotTerminating。
//!
//! 和 Kubernetes 一样，配额和限制只在创建时检查（已经存在的对象不会因为改了配额被删掉）；
//! 控制器（Job、Deployment……）建 Pod 时也一样检查，被拒绝时记一条事件并在下一轮重试。
use crate::json::{self, Json, Obj};
use crate::resources::{format_cpu, parse_cpu, Resources};
use crate::state::{Meta, Phase, State, TaskSpec};
use crate::storage::{format_quantity, parse_quantity};

#[derive(Debug, Clone)]
pub struct ResourceQuota {
    pub meta: Meta,
    /// 原样保存的 `spec.hard`（键, 写法）
    pub hard: Vec<(String, String)>,
    pub created: u64,
    /// `spec.scopes`
    pub scopes: Vec<String>,
    /// `spec.scopeSelector.matchExpressions`：(scopeName, operator, values)
    pub selector: Vec<(String, String, Vec<String>)>,
}

const SCOPES: [&str; 5] = [
    "Terminating",
    "NotTerminating",
    "BestEffort",
    "NotBestEffort",
    "PriorityClass",
];

fn best_effort(r: &Resources) -> bool {
    r.cpu_req == 0 && r.mem_req == 0 && r.cpu_lim == 0 && r.mem_lim == 0
}

/// 一个范围对这个 Pod 成不成立（akd 的 Pod 没有 activeDeadlineSeconds，都是 NotTerminating）。
fn scope_holds(scope: &str, spec: &TaskSpec) -> bool {
    match scope {
        "Terminating" => false,
        "NotTerminating" => true,
        "BestEffort" => best_effort(&spec.resources),
        "NotBestEffort" => !best_effort(&spec.resources),
        "PriorityClass" => spec.priority_class.is_some(),
        _ => false,
    }
}

#[derive(Debug, Clone, Default)]
pub struct LimitItem {
    pub kind: String,
    pub default_cpu: Option<u64>,
    pub default_mem: Option<u64>,
    pub default_req_cpu: Option<u64>,
    pub default_req_mem: Option<u64>,
    pub max_cpu: Option<u64>,
    pub max_mem: Option<u64>,
    pub min_cpu: Option<u64>,
    pub min_mem: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct LimitRange {
    pub meta: Meta,
    pub spec: String,
    pub items: Vec<LimitItem>,
    pub created: u64,
}

fn is_cpu(k: &str) -> bool {
    k.ends_with("cpu") && !k.contains('/')
}

/// `requests.example.com/gpu`：扩展资源的配额项（k8s 只认 requests. 前缀）
fn is_ext_key(k: &str) -> bool {
    k.strip_prefix("requests.")
        .is_some_and(crate::resources::is_extended)
}

fn add_ext(u: &mut Usage, r: &Resources) {
    u.add("requests.ephemeral-storage", r.eph_req);
    u.add("limits.ephemeral-storage", r.eph_lim);
    for (k, v) in &r.extended {
        u.add(&format!("requests.{k}"), *v);
    }
}

/// 配额项的值：CPU 用毫核，其余用字节或个数
fn parse_amount(k: &str, v: &str) -> Result<u64, String> {
    if is_cpu(k) {
        parse_cpu(v)
    } else if (k.ends_with("memory") || k.ends_with("storage")) && !k.contains('/') {
        parse_quantity(v)
    } else {
        v.trim()
            .parse()
            .map_err(|_| format!("invalid quantity {v:?} for {k}"))
    }
}

fn format_amount(k: &str, v: u64) -> String {
    if is_cpu(k) {
        format_cpu(v)
    } else if (k.ends_with("memory") || k.ends_with("storage")) && !k.contains('/') {
        format_quantity(v)
    } else {
        v.to_string()
    }
}

const KNOWN: &[&str] = &[
    "pods",
    "cpu",
    "memory",
    "requests.cpu",
    "requests.memory",
    "limits.cpu",
    "limits.memory",
    "requests.ephemeral-storage",
    "limits.ephemeral-storage",
    "requests.storage",
    "persistentvolumeclaims",
    "services",
    "configmaps",
    "secrets",
    "serviceaccounts",
];

/// `count/configmaps` → `configmaps`
fn canonical(k: &str) -> String {
    let k = k.strip_prefix("count/").unwrap_or(k);
    match k {
        "cpu" => "requests.cpu".into(),
        "memory" => "requests.memory".into(),
        "ephemeral-storage" => "requests.ephemeral-storage".into(),
        _ => k.to_string(),
    }
}

fn str_of(v: &Json) -> Option<String> {
    match v {
        Json::Str(s) => Some(s.clone()),
        Json::Num(_) => Some(v.to_string()),
        _ => None,
    }
}

impl ResourceQuota {
    pub fn parse(meta: Meta, j: &Json, now: u64) -> Result<ResourceQuota, String> {
        let mut hard = Vec::new();
        for (k, v) in j.at(&["spec", "hard"]).and_then(Json::obj).unwrap_or(&[]) {
            let c = canonical(k);
            if !KNOWN.contains(&c.as_str()) && !is_ext_key(&c) {
                return Err(format!(
                    "spec.hard: {k} is not supported (supported: {}, requests.<extended resource>)",
                    KNOWN.join(", ")
                ));
            }
            let s = str_of(v).ok_or_else(|| format!("spec.hard.{k}: must be a quantity"))?;
            parse_amount(&c, &s).map_err(|e| format!("spec.hard.{k}: {e}"))?;
            hard.push((k.clone(), s));
        }
        let scopes: Vec<String> = j
            .at(&["spec", "scopes"])
            .and_then(Json::arr)
            .unwrap_or(&[])
            .iter()
            .filter_map(|x| x.str().map(String::from))
            .collect();
        let mut selector = Vec::new();
        for e in j
            .at(&["spec", "scopeSelector", "matchExpressions"])
            .and_then(Json::arr)
            .unwrap_or(&[])
        {
            let name = e
                .get("scopeName")
                .and_then(Json::str)
                .unwrap_or("")
                .to_string();
            let op = e
                .get("operator")
                .and_then(Json::str)
                .unwrap_or("")
                .to_string();
            let values: Vec<String> = e
                .get("values")
                .and_then(Json::arr)
                .unwrap_or(&[])
                .iter()
                .filter_map(|x| x.str().map(String::from))
                .collect();
            if !matches!(op.as_str(), "In" | "NotIn" | "Exists" | "DoesNotExist") {
                return Err(format!("spec.scopeSelector.matchExpressions.operator: Unsupported value: {op:?}: supported values: \"DoesNotExist\", \"Exists\", \"In\", \"NotIn\""));
            }
            if matches!(op.as_str(), "In" | "NotIn") != !values.is_empty() {
                return Err(format!("spec.scopeSelector.matchExpressions.values: Invalid value: must be {} for operator {op}", if values.is_empty() { "set" } else { "empty" }));
            }
            if name != "PriorityClass" && matches!(op.as_str(), "In" | "NotIn") {
                return Err(format!("spec.scopeSelector.matchExpressions.operator: Invalid value: {op:?}: must be 'Exists' or 'DoesNotExist' when scope is any of ResourceQuotaScopeTerminating, ResourceQuotaScopeNotTerminating, ResourceQuotaScopeBestEffort, ResourceQuotaScopeNotBestEffort"));
            }
            selector.push((name, op, values));
        }
        let all: Vec<&str> = scopes
            .iter()
            .map(String::as_str)
            .chain(selector.iter().map(|(n, _, _)| n.as_str()))
            .collect();
        for sc in &all {
            if !SCOPES.contains(sc) {
                return Err(format!(
                    "spec.scopes: Unsupported value: {sc:?}: supported values: {}",
                    SCOPES.map(|x| format!("{x:?}")).join(", ")
                ));
            }
        }
        for (a, b) in [
            ("Terminating", "NotTerminating"),
            ("BestEffort", "NotBestEffort"),
        ] {
            if all.contains(&a) && all.contains(&b) {
                return Err(format!(
                    "spec.scopes: Invalid value: conflicting scopes {a} and {b}"
                ));
            }
        }
        if !all.is_empty() {
            let pod_keys = [
                "pods",
                "requests.cpu",
                "requests.memory",
                "limits.cpu",
                "limits.memory",
            ];
            for (k, _) in &hard {
                let c = canonical(k);
                if !pod_keys.contains(&c.as_str()) || (all.contains(&"BestEffort") && c != "pods") {
                    return Err(format!(
                        "spec.hard[{k}]: Invalid value: {k:?}: unsupported scope applied to resource"
                    ));
                }
            }
        }
        Ok(ResourceQuota {
            meta,
            hard,
            created: now,
            scopes,
            selector,
        })
    }

    pub fn scoped(&self) -> bool {
        !self.scopes.is_empty() || !self.selector.is_empty()
    }

    /// 这个配额管不管这个 Pod。
    pub fn matches(&self, spec: &TaskSpec) -> bool {
        self.scopes.iter().all(|sc| scope_holds(sc, spec))
            && self.selector.iter().all(|(name, op, values)| {
                let holds = scope_holds(name, spec);
                match op.as_str() {
                    "Exists" => holds,
                    "DoesNotExist" => !holds,
                    "In" => spec
                        .priority_class
                        .as_ref()
                        .is_some_and(|c| values.contains(c)),
                    "NotIn" => !spec
                        .priority_class
                        .as_ref()
                        .is_some_and(|c| values.contains(c)),
                    _ => false,
                }
            })
    }

    pub fn spec_json(&self) -> String {
        let mut hard = Obj::new();
        for (k, v) in &self.hard {
            hard = hard.s(k, v);
        }
        let mut o = Obj::new().raw("hard", &hard.finish());
        if !self.scopes.is_empty() {
            o = o.raw("scopes", &json::str_arr(&self.scopes));
        }
        if !self.selector.is_empty() {
            let ex = json::arr(self.selector.iter().map(|(n, op, v)| {
                let mut e = Obj::new().s("scopeName", n).s("operator", op);
                if !v.is_empty() {
                    e = e.raw("values", &json::str_arr(v));
                }
                e.finish()
            }));
            o = o.raw(
                "scopeSelector",
                &Obj::new().raw("matchExpressions", &ex).finish(),
            );
        }
        o.finish()
    }

    fn limits(&self) -> Vec<(String, u64)> {
        self.hard
            .iter()
            .filter_map(|(k, v)| {
                let c = canonical(k);
                parse_amount(&c, v).ok().map(|n| (c, n))
            })
            .collect()
    }

    pub fn to_json(&self, s: &State) -> String {
        let used = usage_for(s, self);
        let mut hard = Obj::new();
        let mut u = Obj::new();
        for (k, v) in &self.hard {
            hard = hard.s(k, v);
            let c = canonical(k);
            u = u.s(k, &format_amount(&c, used.get(&c)));
        }
        let (hard, u) = (hard.finish(), u.finish());
        Obj::new()
            .s("apiVersion", "v1")
            .s("kind", "ResourceQuota")
            .raw("metadata", &crate::k8s::meta_json(&self.meta, self.created))
            .raw("spec", &self.spec_json())
            .raw(
                "status",
                &Obj::new().raw("hard", &hard).raw("used", &u).finish(),
            )
            .finish()
    }

    /// `kubectl get quota` 的 REQUEST / LIMIT 列：`pods: 1/2, requests.cpu: 500m/1`
    pub fn columns(&self, s: &State) -> (String, String) {
        let used = usage_for(s, self);
        let (mut req, mut lim) = (Vec::new(), Vec::new());
        for (k, v) in &self.hard {
            let c = canonical(k);
            let item = format!("{k}: {}/{v}", format_amount(&c, used.get(&c)));
            if c.starts_with("limits.") {
                lim.push(item);
            } else {
                req.push(item);
            }
        }
        (req.join(", "), lim.join(", "))
    }
}

/// 一个命名空间已用的量
#[derive(Debug, Default)]
pub struct Usage(Vec<(String, u64)>);

impl Usage {
    pub fn get(&self, k: &str) -> u64 {
        self.0
            .iter()
            .find(|(x, _)| x == k)
            .map(|x| x.1)
            .unwrap_or(0)
    }
    fn add(&mut self, k: &str, v: u64) {
        match self.0.iter_mut().find(|(x, _)| x == k) {
            Some(e) => e.1 += v,
            None => self.0.push((k.to_string(), v)),
        }
    }
}

pub fn usage(s: &State, ns: &str) -> Usage {
    let mut u = Usage::default();
    for t in s.tasks.values().filter(|t| t.meta.namespace == ns) {
        if matches!(t.phase, Phase::Succeeded | Phase::Failed) {
            continue;
        }
        u.add("pods", 1);
        let r = &t.spec.resources;
        // Pod 的开销（spec.overhead）算进请求和写了的限制（见 runtimeclass.rs）
        let (rc, rm) = crate::runtimeclass::requests(&t.spec);
        let (lc, lm) = crate::runtimeclass::limits(&t.spec);
        u.add("requests.cpu", rc);
        u.add("requests.memory", rm);
        u.add("limits.cpu", lc);
        u.add("limits.memory", lm);
        add_ext(&mut u, r);
    }
    let count = |n: usize| n as u64;
    u.add(
        "configmaps",
        count(s.configmaps.keys().filter(|k| k.0 == ns).count()),
    );
    u.add(
        "secrets",
        count(s.secrets.keys().filter(|k| k.0 == ns).count()),
    );
    u.add(
        "services",
        count(s.services.keys().filter(|k| k.0 == ns).count()),
    );
    u.add(
        "serviceaccounts",
        count(s.serviceaccounts.keys().filter(|k| k.0 == ns).count()),
    );
    let pvcs: Vec<_> = s.pvcs.iter().filter(|(k, _)| k.0 == ns).collect();
    u.add("persistentvolumeclaims", pvcs.len() as u64);
    u.add(
        "requests.storage",
        pvcs.iter().map(|(_, c)| c.request).sum(),
    );
    u
}

/// 一个配额已用的量：带范围的只算匹配的 Pod。
pub fn usage_for(s: &State, q: &ResourceQuota) -> Usage {
    if !q.scoped() {
        return usage(s, &q.meta.namespace);
    }
    let mut u = Usage::default();
    for t in s.tasks.values().filter(|t| {
        t.meta.namespace == q.meta.namespace
            && !matches!(t.phase, Phase::Succeeded | Phase::Failed)
            && q.matches(&t.spec)
    }) {
        u.add("pods", 1);
        let r = &t.spec.resources;
        // Pod 的开销（spec.overhead）算进请求和写了的限制（见 runtimeclass.rs）
        let (rc, rm) = crate::runtimeclass::requests(&t.spec);
        let (lc, lm) = crate::runtimeclass::limits(&t.spec);
        u.add("requests.cpu", rc);
        u.add("requests.memory", rm);
        u.add("limits.cpu", lc);
        u.add("limits.memory", lm);
        add_ext(&mut u, r);
    }
    u
}

fn exceeded(q: &ResourceQuota, k: &str, want: u64, used: u64, limit: u64) -> String {
    format!(
        "exceeded quota: {}, requested: {k}={}, used: {k}={}, limited: {k}={}",
        q.meta.name,
        format_amount(k, want),
        format_amount(k, used),
        format_amount(k, limit)
    )
}

/// 新对象要占的量能不能放进命名空间的所有配额（`add` 是 (项, 增量)）。`pod` 是新 Pod 的规格：
/// 带范围的配额只管匹配的 Pod，别的对象不归它们管。
pub fn check(
    s: &State,
    ns: &str,
    add: &[(&str, u64)],
    pod: Option<&TaskSpec>,
) -> Result<(), String> {
    let quotas: Vec<&ResourceQuota> = s
        .quotas
        .values()
        .filter(|q| q.meta.namespace == ns)
        .filter(|q| !q.scoped() || pod.is_some_and(|p| q.matches(p)))
        .collect();
    if quotas.is_empty() {
        return Ok(());
    }
    for q in quotas {
        let used = usage_for(s, q);
        for (k, limit) in q.limits() {
            let Some(&(_, want)) = add.iter().find(|(a, _)| *a == k) else {
                continue;
            };
            if used.get(&k) + want > limit {
                return Err(exceeded(q, &k, want, used.get(&k), limit));
            }
        }
    }
    Ok(())
}

/// 命名空间的配额里有没有这一项（Pod 没写对应的 requests / limits 时要拒绝）
fn quota_has(s: &State, ns: &str, k: &str, pod: &TaskSpec) -> Option<String> {
    s.quotas
        .values()
        .filter(|q| q.meta.namespace == ns && (!q.scoped() || q.matches(pod)))
        .find(|q| q.limits().iter().any(|(x, _)| x == k))
        .map(|q| q.meta.name.clone())
}

// ------------------------------------------------------------------ LimitRange

fn cpu_of(j: Option<&Json>) -> Result<Option<u64>, String> {
    j.and_then(|v| str_of(v)).map(|v| parse_cpu(&v)).transpose()
}
fn mem_of(j: Option<&Json>) -> Result<Option<u64>, String> {
    j.and_then(|v| str_of(v))
        .map(|v| parse_quantity(&v))
        .transpose()
}

impl LimitRange {
    pub fn parse(meta: Meta, j: &Json, now: u64) -> Result<LimitRange, String> {
        let mut items = Vec::new();
        for (i, l) in j
            .at(&["spec", "limits"])
            .and_then(Json::arr)
            .ok_or("spec.limits is required")?
            .iter()
            .enumerate()
        {
            let kind = l.get("type").and_then(Json::str).unwrap_or("Container");
            if kind != "Container" && kind != "Pod" {
                return Err(format!(
                    "spec.limits[{i}].type: {kind} is not supported (Container or Pod)"
                ));
            }
            let at = |f: &str, r: &str| l.get(f).and_then(|o| o.get(r));
            let e = |x: String| format!("spec.limits[{i}]: {x}");
            items.push(LimitItem {
                kind: kind.into(),
                default_cpu: cpu_of(at("default", "cpu")).map_err(e)?,
                default_mem: mem_of(at("default", "memory")).map_err(e)?,
                default_req_cpu: cpu_of(at("defaultRequest", "cpu")).map_err(e)?,
                default_req_mem: mem_of(at("defaultRequest", "memory")).map_err(e)?,
                max_cpu: cpu_of(at("max", "cpu")).map_err(e)?,
                max_mem: mem_of(at("max", "memory")).map_err(e)?,
                min_cpu: cpu_of(at("min", "cpu")).map_err(e)?,
                min_mem: mem_of(at("min", "memory")).map_err(e)?,
            });
        }
        Ok(LimitRange {
            meta,
            spec: j.get("spec").map(|s| s.to_string()).unwrap_or("{}".into()),
            items,
            created: now,
        })
    }

    pub fn to_json(&self) -> String {
        Obj::new()
            .s("apiVersion", "v1")
            .s("kind", "LimitRange")
            .raw("metadata", &crate::k8s::meta_json(&self.meta, self.created))
            .raw("spec", &self.spec)
            .finish()
    }
}

/// Pod 创建时：先按 LimitRange 补默认值、查范围，再查配额。
pub fn admit_pod(s: &State, ns: &str, spec: &mut TaskSpec) -> Result<(), String> {
    for lr in s.limitranges.values().filter(|l| l.meta.namespace == ns) {
        for it in &lr.items {
            let r = &mut spec.resources;
            if it.kind == "Container" {
                if r.cpu_lim == 0 {
                    if let Some(d) = it.default_cpu {
                        r.cpu_lim = d;
                    }
                }
                if r.mem_lim == 0 {
                    if let Some(d) = it.default_mem {
                        r.mem_lim = d;
                    }
                }
                if r.cpu_req == 0 {
                    r.cpu_req = it.default_req_cpu.unwrap_or(r.cpu_lim);
                }
                if r.mem_req == 0 {
                    r.mem_req = it.default_req_mem.unwrap_or(r.mem_lim);
                }
            }
            let name = &lr.meta.name;
            let check = |what: &str, v: u64, lo: Option<u64>, hi: Option<u64>, cpu: bool| {
                let f = |x: u64| {
                    if cpu {
                        format_cpu(x)
                    } else {
                        format_quantity(x)
                    }
                };
                if let Some(hi) = hi {
                    if v == 0 || v > hi {
                        return Err(format!(
                            "pods is forbidden: maximum {what} usage per {} is {}, but limit is {} (LimitRange {name})",
                            it.kind,
                            f(hi),
                            if v == 0 { "unset".into() } else { f(v) }
                        ));
                    }
                }
                if let Some(lo) = lo {
                    if v < lo {
                        return Err(format!(
                            "pods is forbidden: minimum {what} usage per {} is {}, but request is {} (LimitRange {name})",
                            it.kind,
                            f(lo),
                            f(v)
                        ));
                    }
                }
                Ok(())
            };
            let r = &spec.resources;
            check("cpu", r.cpu_lim, None, it.max_cpu, true)?;
            check("memory", r.mem_lim, None, it.max_mem, false)?;
            check("cpu", r.cpu_req, it.min_cpu, None, true)?;
            check("memory", r.mem_req, it.min_mem, None, false)?;
        }
    }
    let r: &Resources = &spec.resources;
    for (k, v, field) in [
        ("requests.cpu", r.cpu_req, "requests.cpu"),
        ("requests.memory", r.mem_req, "requests.memory"),
        ("limits.cpu", r.cpu_lim, "limits.cpu"),
        ("limits.memory", r.mem_lim, "limits.memory"),
    ] {
        if v == 0 {
            if let Some(q) = quota_has(s, ns, k, spec) {
                return Err(format!("failed quota: {q}: must specify {field}"));
            }
        }
    }
    let ext: Vec<(String, u64)> = r
        .extended
        .iter()
        .map(|(k, v)| (format!("requests.{k}"), *v))
        .collect();
    let (rc, rm) = crate::runtimeclass::requests(spec);
    let (lc, lm) = crate::runtimeclass::limits(spec);
    let mut add: Vec<(&str, u64)> = vec![
        ("pods", 1),
        ("requests.cpu", rc),
        ("requests.memory", rm),
        ("limits.cpu", lc),
        ("limits.memory", lm),
        ("requests.ephemeral-storage", r.eph_req),
        ("limits.ephemeral-storage", r.eph_lim),
    ];
    add.extend(ext.iter().map(|(k, v)| (k.as_str(), *v)));
    check(s, ns, &add, Some(spec))
}

pub fn quotas_json(s: &State) -> String {
    json::arr(s.quotas.values().map(quota_json))
}

/// 一个 ResourceQuota 在状态快照里的样子
pub fn quota_json(q: &ResourceQuota) -> String {
    {
        Obj::new()
            .raw("meta", &crate::persist::meta_obj_pub(&q.meta))
            .raw("spec", &q.spec_json())
            .raw("hard", &{
                let mut o = Obj::new();
                for (k, v) in &q.hard {
                    o = o.s(k, v);
                }
                o.finish()
            })
            .n("created", q.created)
            .finish()
    }
}

pub fn limitranges_json(s: &State) -> String {
    json::arr(s.limitranges.values().map(limitrange_json))
}

/// 一个 LimitRange 在状态快照里的样子
pub fn limitrange_json(l: &LimitRange) -> String {
    {
        Obj::new()
            .raw("meta", &crate::persist::meta_obj_pub(&l.meta))
            .raw("spec", &l.spec)
            .n("created", l.created)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(n: &str) -> Meta {
        Meta {
            name: n.into(),
            namespace: "team".into(),
            ..Meta::default()
        }
    }

    #[test]
    fn quota_and_limits() {
        let st = crate::new_state();
        let mut s = st.lock().unwrap();
        let q = ResourceQuota::parse(
            meta("q"),
            &Json::parse(
                r#"{"spec":{"hard":{"pods":"2","requests.cpu":"1","count/configmaps":1}}}"#,
            )
            .unwrap(),
            0,
        )
        .unwrap();
        s.quotas.insert(("team".into(), "q".into()), q);
        // 配额里有 requests.cpu：没写的 Pod 被拒绝
        let mut spec = TaskSpec::default();
        assert!(admit_pod(&s, "team", &mut spec)
            .unwrap_err()
            .contains("must specify requests.cpu"));
        // LimitRange 补上默认值后就能过
        let lr = LimitRange::parse(
            meta("l"),
            &Json::parse(r#"{"spec":{"limits":[{"type":"Container","default":{"cpu":"500m","memory":"64Mi"},"defaultRequest":{"cpu":"400m"},"max":{"cpu":"800m"}}]}}"#).unwrap(),
            0,
        )
        .unwrap();
        s.limitranges.insert(("team".into(), "l".into()), lr);
        let mut spec = TaskSpec::default();
        admit_pod(&s, "team", &mut spec).unwrap();
        assert_eq!(spec.resources.cpu_lim, 500);
        assert_eq!(spec.resources.cpu_req, 400);
        assert_eq!(
            spec.resources.mem_req,
            64 << 20,
            "defaultRequest falls back to the limit"
        );
        // 超过 max 拒绝
        let mut big = TaskSpec::default();
        big.resources.cpu_lim = 900;
        assert!(admit_pod(&s, "team", &mut big)
            .unwrap_err()
            .contains("maximum cpu"));
        // 建两个 Pod 用掉 800m，第三个超过 requests.cpu=1
        for i in 0..2 {
            let mut sp = TaskSpec::default();
            admit_pod(&s, "team", &mut sp).unwrap();
            let mut m = meta(&format!("p{i}"));
            m.namespace = "team".into();
            s.create_pod(m, sp).unwrap();
        }
        let mut sp = TaskSpec::default();
        let e = admit_pod(&s, "team", &mut sp).unwrap_err();
        assert!(e.contains("exceeded quota: q"), "{e}");
        // 对象个数配额
        assert!(check(&s, "team", &[("configmaps", 1)], None).is_ok());
        assert!(ResourceQuota::parse(
            meta("x"),
            &Json::parse(r#"{"spec":{"hard":{"gpus":"1"}}}"#).unwrap(),
            0
        )
        .is_err());
    }
}
