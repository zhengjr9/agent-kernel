//! Pod 之间的亲和 / 反亲和（`affinity.podAffinity`、`affinity.podAntiAffinity`）和
//! `topologySpreadConstraints`。两者都按“拓扑域”算：节点上 `topologyKey` 标签值相同的节点是一个域
//! （`kubernetes.io/hostname` 就是每个节点一个域）。
//!
//! - 必需的亲和：域里要已经有 `labelSelector` 选中的 Pod（Running 的、绑了节点的）；整个集群都没有、
//!   而这个 Pod 自己就被这条规则选中时放行（一组 Pod 的第一个，和 k8s 一样）。
//! - 必需的反亲和：域里不能有选中的 Pod；已经在跑的 Pod 的必需反亲和也反过来挡住新 Pod（对称）。
//! - 偏好的亲和 / 反亲和：满足一条加 / 减它的 `weight`。
//! - 拓扑分布：`DoNotSchedule` 时，放到这个域后 `本域的匹配数 + 1 - 各域里最小的匹配数` 不能超过
//!   `maxSkew`；节点没有 `topologyKey` 标签时不能放；域的个数少于 `minDomains` 时最小值按 0 算。
//!   参与计算的域只来自满足 Pod 的 nodeSelector / nodeAffinity 的节点（`nodeAffinityPolicy: Honor`，
//!   不看污点，和 k8s 默认一样）。`ScheduleAnyway` 时只按本域的匹配数扣分。
//! - 命名空间：`namespaces` 和 `namespaceSelector` 都没写时只看这个 Pod 自己的命名空间。
//! - `matchLabelKeys`（分布和亲和都有）：按这个 Pod 自己这些标签的值再收窄选择器（比如按
//!   `pod-template-hash` 只算同一版本的 Pod）；`mismatchLabelKeys`（亲和）：值相同的 Pod 不算。
//!   分布的 `nodeAffinityPolicy: Ignore` 时域来自所有节点，`nodeTaintsPolicy: Honor` 时不算不容忍其污点的节点。
//! - 抢占（`scheduler::preempt`）：节点上更低优先级的 Pod 挡住了必需的反亲和 / 亲和或拓扑分布时，
//!   和 kube-scheduler 一样先假设它们都不在（[`check_without`]），能放下再按优先级从高到低把不碍事的放回去，
//!   剩下的才是受害者；只删这个节点上的 Pod（域里别的节点上的不动）。
use crate::json::{self, Json, Obj};
use crate::netpol::Selector;
use crate::state::{Node, Phase, State, Task};

#[derive(Debug, Clone, PartialEq, Default)]
pub struct PodTerm {
    pub selector: Selector,
    pub namespaces: Vec<String>,
    pub ns_selector: Option<Selector>,
    pub key: String,
    pub match_keys: Vec<String>,
    pub mismatch_keys: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct PodAffinity {
    pub aff_req: Vec<PodTerm>,
    pub aff_pref: Vec<(i64, PodTerm)>,
    pub anti_req: Vec<PodTerm>,
    pub anti_pref: Vec<(i64, PodTerm)>,
}

impl PodAffinity {
    pub fn is_empty(&self) -> bool {
        self.aff_req.is_empty()
            && self.aff_pref.is_empty()
            && self.anti_req.is_empty()
            && self.anti_pref.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Spread {
    pub max_skew: u64,
    pub key: String,
    pub hard: bool,
    pub selector: Option<Selector>,
    pub min_domains: Option<u64>,
    pub match_keys: Vec<String>,
    /// nodeAffinityPolicy: Ignore
    pub ignore_affinity: bool,
    /// nodeTaintsPolicy: Honor
    pub honor_taints: bool,
}

fn str_list(j: Option<&Json>) -> Vec<String> {
    j.and_then(Json::arr)
        .unwrap_or(&[])
        .iter()
        .filter_map(|x| x.str().map(String::from))
        .collect()
}

fn sel(j: Option<&Json>, at: &str) -> Result<Option<Selector>, String> {
    match j {
        None | Some(Json::Null) => Ok(None),
        Some(j) => Selector::parse(j)
            .map(Some)
            .map_err(|e| format!("{at}: {e}")),
    }
}

fn parse_term(j: &Json, at: &str) -> Result<PodTerm, String> {
    let key = j
        .get("topologyKey")
        .and_then(Json::str)
        .unwrap_or("")
        .to_string();
    if key.is_empty() {
        return Err(format!(
            "{at}.topologyKey: Required value: can not be empty"
        ));
    }
    Ok(PodTerm {
        selector: sel(j.get("labelSelector"), &format!("{at}.labelSelector"))?
            // 没写 labelSelector：什么 Pod 都不选（k8s 的 nil selector）
            .unwrap_or(Selector {
                labels: vec![],
                exprs: vec![("\u{0}".into(), "Exists".into(), vec![])],
            }),
        namespaces: j
            .get("namespaces")
            .and_then(Json::arr)
            .unwrap_or(&[])
            .iter()
            .filter_map(|x| x.str().map(String::from))
            .collect(),
        ns_selector: sel(
            j.get("namespaceSelector"),
            &format!("{at}.namespaceSelector"),
        )?,
        key,
        match_keys: str_list(j.get("matchLabelKeys")),
        mismatch_keys: str_list(j.get("mismatchLabelKeys")),
    })
}

fn terms(j: Option<&Json>, at: &str) -> Result<(Vec<PodTerm>, Vec<(i64, PodTerm)>), String> {
    let Some(j) = j else {
        return Ok((vec![], vec![]));
    };
    let mut req = Vec::new();
    for (i, t) in j
        .get("requiredDuringSchedulingIgnoredDuringExecution")
        .and_then(Json::arr)
        .unwrap_or(&[])
        .iter()
        .enumerate()
    {
        req.push(parse_term(
            t,
            &format!("{at}.requiredDuringSchedulingIgnoredDuringExecution[{i}]"),
        )?);
    }
    let mut pref = Vec::new();
    for (i, p) in j
        .get("preferredDuringSchedulingIgnoredDuringExecution")
        .and_then(Json::arr)
        .unwrap_or(&[])
        .iter()
        .enumerate()
    {
        let a = format!("{at}.preferredDuringSchedulingIgnoredDuringExecution[{i}]");
        let w = p.get("weight").and_then(Json::u64).unwrap_or(0) as i64;
        if !(1..=100).contains(&w) {
            return Err(format!(
                "{a}.weight: Invalid value: {w}: must be in the range 1-100"
            ));
        }
        let t = p
            .get("podAffinityTerm")
            .ok_or(format!("{a}.podAffinityTerm: Required value"))?;
        pref.push((w, parse_term(t, &format!("{a}.podAffinityTerm"))?));
    }
    Ok((req, pref))
}

pub fn parse_pod_affinity(spec: &Json) -> Result<PodAffinity, String> {
    let (aff_req, aff_pref) = terms(
        spec.at(&["affinity", "podAffinity"]),
        "spec.affinity.podAffinity",
    )?;
    let (anti_req, anti_pref) = terms(
        spec.at(&["affinity", "podAntiAffinity"]),
        "spec.affinity.podAntiAffinity",
    )?;
    Ok(PodAffinity {
        aff_req,
        aff_pref,
        anti_req,
        anti_pref,
    })
}

fn term_json(t: &PodTerm) -> String {
    let mut o = Obj::new();
    if !(t.selector.labels.is_empty()
        && t.selector.exprs.len() == 1
        && t.selector.exprs[0].0 == "\u{0}")
    {
        o = o.raw("labelSelector", &t.selector.json());
    }
    if !t.namespaces.is_empty() {
        o = o.raw("namespaces", &json::str_arr(&t.namespaces));
    }
    if let Some(n) = &t.ns_selector {
        o = o.raw("namespaceSelector", &n.json());
    }
    if !t.match_keys.is_empty() {
        o = o.raw("matchLabelKeys", &json::str_arr(&t.match_keys));
    }
    if !t.mismatch_keys.is_empty() {
        o = o.raw("mismatchLabelKeys", &json::str_arr(&t.mismatch_keys));
    }
    o.s("topologyKey", &t.key).finish()
}

fn terms_json(req: &[PodTerm], pref: &[(i64, PodTerm)]) -> Option<String> {
    if req.is_empty() && pref.is_empty() {
        return None;
    }
    let mut o = Obj::new();
    if !req.is_empty() {
        o = o.raw(
            "requiredDuringSchedulingIgnoredDuringExecution",
            &json::arr(req.iter().map(term_json)),
        );
    }
    if !pref.is_empty() {
        o = o.raw(
            "preferredDuringSchedulingIgnoredDuringExecution",
            &json::arr(pref.iter().map(|(w, t)| {
                Obj::new()
                    .n("weight", w)
                    .raw("podAffinityTerm", &term_json(t))
                    .finish()
            })),
        );
    }
    Some(o.finish())
}

/// (podAffinity, podAntiAffinity) 的 JSON。
pub fn pod_affinity_json(a: &PodAffinity) -> (Option<String>, Option<String>) {
    (
        terms_json(&a.aff_req, &a.aff_pref),
        terms_json(&a.anti_req, &a.anti_pref),
    )
}

pub fn parse_spread(spec: &Json) -> Result<Vec<Spread>, String> {
    let mut out = Vec::new();
    for (i, c) in spec
        .get("topologySpreadConstraints")
        .and_then(Json::arr)
        .unwrap_or(&[])
        .iter()
        .enumerate()
    {
        let at = format!("spec.topologySpreadConstraints[{i}]");
        let max_skew = c.get("maxSkew").and_then(Json::u64).unwrap_or(0);
        if max_skew == 0 {
            return Err(format!(
                "{at}.maxSkew: Invalid value: 0: must be greater than zero"
            ));
        }
        let key = c.get("topologyKey").and_then(Json::str).unwrap_or("");
        if key.is_empty() {
            return Err(format!(
                "{at}.topologyKey: Required value: can not be empty"
            ));
        }
        let hard = match c.get("whenUnsatisfiable").and_then(Json::str) {
            Some("DoNotSchedule") => true,
            Some("ScheduleAnyway") => false,
            other => {
                return Err(format!(
                    "{at}.whenUnsatisfiable: Unsupported value: \"{}\": supported values: \"DoNotSchedule\", \"ScheduleAnyway\"",
                    other.unwrap_or("")
                ))
            }
        };
        let min_domains = c.get("minDomains").and_then(Json::u64);
        if min_domains.is_some() && !hard {
            return Err(format!(
                "{at}.minDomains: Invalid value: can only use minDomains if whenUnsatisfiable=DoNotSchedule"
            ));
        }
        if min_domains == Some(0) {
            return Err(format!(
                "{at}.minDomains: Invalid value: 0: must be greater than zero"
            ));
        }
        let policy = |k: &str, default: &str| -> Result<String, String> {
            let v = c.get(k).and_then(Json::str).unwrap_or(default);
            if !matches!(v, "Honor" | "Ignore") {
                return Err(format!(
                    "{at}.{k}: Unsupported value: \"{v}\": supported values: \"Honor\", \"Ignore\""
                ));
            }
            Ok(v.to_string())
        };
        let selector = sel(c.get("labelSelector"), &format!("{at}.labelSelector"))?;
        let match_keys = str_list(c.get("matchLabelKeys"));
        if !match_keys.is_empty() && selector.is_none() {
            return Err(format!(
                "{at}.matchLabelKeys: Forbidden: must not be specified when labelSelector is not set"
            ));
        }
        out.push(Spread {
            max_skew,
            key: key.to_string(),
            hard,
            selector,
            min_domains,
            match_keys,
            ignore_affinity: policy("nodeAffinityPolicy", "Honor")? == "Ignore",
            honor_taints: policy("nodeTaintsPolicy", "Ignore")? == "Honor",
        });
    }
    Ok(out)
}

pub fn spread_json(v: &[Spread]) -> String {
    json::arr(v.iter().map(|c| {
        let mut o = Obj::new()
            .n("maxSkew", c.max_skew)
            .s("topologyKey", &c.key)
            .s(
                "whenUnsatisfiable",
                if c.hard {
                    "DoNotSchedule"
                } else {
                    "ScheduleAnyway"
                },
            );
        if let Some(s) = &c.selector {
            o = o.raw("labelSelector", &s.json());
        }
        if let Some(m) = c.min_domains {
            o = o.n("minDomains", m);
        }
        if !c.match_keys.is_empty() {
            o = o.raw("matchLabelKeys", &json::str_arr(&c.match_keys));
        }
        o.s(
            "nodeAffinityPolicy",
            if c.ignore_affinity { "Ignore" } else { "Honor" },
        )
        .s(
            "nodeTaintsPolicy",
            if c.honor_taints { "Honor" } else { "Ignore" },
        )
        .finish()
    }))
}

// ------------------------------------------------------------------ 调度时的判断

fn value(s: &State, node: &str, key: &str) -> Option<String> {
    let n = s.nodes.get(node)?;
    crate::k8s::node_labels(n)
        .into_iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v)
}

fn label<'a>(t: &'a Task, k: &str) -> Option<&'a str> {
    t.meta
        .labels
        .iter()
        .find(|(x, _)| x == k)
        .map(|(_, v)| v.as_str())
}

/// `term` 是 `owner` 写的；`pod` 在不在它看的命名空间里、标签是否被选中
/// （再按 matchLabelKeys / mismatchLabelKeys 和 owner 的标签比较）。
fn term_selects(s: &State, term: &PodTerm, owner: &Task, pod: &Task) -> bool {
    let owner_ns = owner.meta.namespace.as_str();
    let keys_ok = term
        .match_keys
        .iter()
        .all(|k| label(owner, k).is_none_or(|v| label(pod, k) == Some(v)))
        && term
            .mismatch_keys
            .iter()
            .all(|k| label(owner, k).is_none_or(|v| label(pod, k) != Some(v)));
    if !keys_ok {
        return false;
    }
    let ns = &pod.meta.namespace;
    let ns_ok = if term.namespaces.is_empty() && term.ns_selector.is_none() {
        ns == owner_ns
    } else {
        term.namespaces.iter().any(|x| x == ns)
            || term
                .ns_selector
                .as_ref()
                .is_some_and(|sel| sel.matches(&crate::k8s_api::ns_labels(s, ns)))
    };
    ns_ok && term.selector.matches(&pod.meta.labels)
}

thread_local! {
    /// 抢占时假设已经删掉的 Pod（[`check_without`]）
    static IGNORE: std::cell::RefCell<Vec<u64>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn placed(s: &State) -> impl Iterator<Item = &Task> {
    let ignore = IGNORE.with(|i| i.borrow().clone());
    s.tasks
        .values()
        .filter(move |o| o.phase == Phase::Running && o.node.is_some() && !ignore.contains(&o.id))
}

/// 假设 `gone` 里的 Pod 都不在了，`t` 能不能放到 `n` 上（抢占用）。
pub fn check_without(s: &State, t: &Task, n: &Node, gone: &[u64]) -> Result<(), &'static str> {
    let prev = IGNORE.with(|i| std::mem::replace(&mut *i.borrow_mut(), gone.to_vec()));
    let r = check(s, t, n);
    IGNORE.with(|i| *i.borrow_mut() = prev);
    r
}

/// 域里（和 `node` 的 `key` 值相同的节点上）有没有被 `term` 选中的 Pod。
fn domain_has(s: &State, t: &Task, term: &PodTerm, node: &str) -> bool {
    let Some(v) = value(s, node, &term.key) else {
        return false;
    };
    placed(s).any(|o| {
        o.id != t.id
            && term_selects(s, term, t, o)
            && value(s, o.node.as_deref().unwrap(), &term.key).as_deref() == Some(v.as_str())
    })
}

pub const AFFINITY: &str = "didn't match pod affinity rules";
pub const ANTI: &str = "didn't match pod anti-affinity rules";
pub const EXISTING_ANTI: &str = "didn't satisfy existing pods anti-affinity rules";
pub const SPREAD: &str = "didn't match pod topology spread constraints";
pub const SPREAD_LABEL: &str =
    "didn't match pod topology spread constraints (missing required label)";

fn spread_selects(c: &Spread, t: &Task, o: &Task) -> bool {
    o.meta.namespace == t.meta.namespace
        && c.selector
            .as_ref()
            .is_some_and(|sel| sel.matches(&o.meta.labels))
        && c.match_keys
            .iter()
            .all(|k| label(t, k).is_none_or(|v| label(o, k) == Some(v)))
}

/// 每个域（`key` 的值）里被 `c` 选中的 Pod 数；域来自满足 Pod 节点约束的就绪节点。
fn domains(s: &State, t: &Task, c: &Spread) -> Vec<(String, u64)> {
    let mut d: Vec<(String, u64)> = Vec::new();
    for n in s.nodes.values().filter(|n| n.ready()) {
        if !c.ignore_affinity && !crate::scheduler::fits_labels_pub(n, &t.spec) {
            continue;
        }
        if c.honor_taints && crate::scheduler::untolerated(n, &t.spec).is_some() {
            continue;
        }
        if let Some(v) = value(s, &n.name, &c.key) {
            if !d.iter().any(|(x, _)| *x == v) {
                d.push((v, 0));
            }
        }
    }
    for o in placed(s) {
        if o.id == t.id || !spread_selects(c, t, o) {
            continue;
        }
        if let Some(v) = value(s, o.node.as_deref().unwrap(), &c.key) {
            if let Some(e) = d.iter_mut().find(|(x, _)| *x == v) {
                e.1 += 1;
            }
        }
    }
    d
}

/// 过滤：放到 `n` 上违反哪条规则（返回 kube-scheduler 的说法）。
pub fn check(s: &State, t: &Task, n: &Node) -> Result<(), &'static str> {
    let a = &t.spec.affinity.pod;
    for term in &a.aff_req {
        if !domain_has(s, t, term, &n.name) {
            // 一组的第一个 Pod：集群里还没有选中的 Pod，而它自己就被选中
            let none_anywhere = !placed(s).any(|o| o.id != t.id && term_selects(s, term, t, o));
            if !(none_anywhere
                && term_selects(s, term, t, t)
                && value(s, &n.name, &term.key).is_some())
            {
                return Err(AFFINITY);
            }
        }
    }
    for term in &a.anti_req {
        if domain_has(s, t, term, &n.name) {
            return Err(ANTI);
        }
    }
    // 已经在跑的 Pod 的必需反亲和
    for o in placed(s) {
        if o.id == t.id {
            continue;
        }
        for term in &o.spec.affinity.pod.anti_req {
            if term_selects(s, term, o, t) {
                let mine = value(s, &n.name, &term.key);
                if mine.is_some() && mine == value(s, o.node.as_deref().unwrap(), &term.key) {
                    return Err(EXISTING_ANTI);
                }
            }
        }
    }
    for c in t.spec.spread.iter().filter(|c| c.hard) {
        let Some(v) = value(s, &n.name, &c.key) else {
            return Err(SPREAD_LABEL);
        };
        let d = domains(s, t, c);
        let mut min = d.iter().map(|(_, c)| *c).min().unwrap_or(0);
        if c.min_domains.is_some_and(|m| (d.len() as u64) < m) {
            min = 0;
        }
        let here = d
            .iter()
            .find(|(x, _)| *x == v)
            .map(|(_, c)| *c)
            .unwrap_or(0);
        if here + 1 > min + c.max_skew {
            return Err(SPREAD);
        }
    }
    Ok(())
}

/// 打分：偏好的亲和加分、偏好的反亲和减分、ScheduleAnyway 的分布按本域匹配数减分。
pub fn score(s: &State, t: &Task, n: &Node) -> i64 {
    let a = &t.spec.affinity.pod;
    let mut sc = 0;
    for (w, term) in &a.aff_pref {
        if domain_has(s, t, term, &n.name) {
            sc += w;
        }
    }
    for (w, term) in &a.anti_pref {
        if domain_has(s, t, term, &n.name) {
            sc -= w;
        }
    }
    for c in t.spec.spread.iter().filter(|c| !c.hard) {
        if let Some(v) = value(s, &n.name, &c.key) {
            let here = domains(s, t, c)
                .into_iter()
                .find(|(x, _)| *x == v)
                .map(|(_, c)| c)
                .unwrap_or(0);
            sc -= 10 * here as i64;
        }
    }
    sc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_print() {
        let j = Json::parse(
            r#"{"affinity":{"podAntiAffinity":{"requiredDuringSchedulingIgnoredDuringExecution":[{"labelSelector":{"matchLabels":{"app":"db"}},"topologyKey":"kubernetes.io/hostname"}],"preferredDuringSchedulingIgnoredDuringExecution":[{"weight":50,"podAffinityTerm":{"labelSelector":{"matchLabels":{"app":"web"}},"topologyKey":"zone"}}]}},
               "topologySpreadConstraints":[{"maxSkew":1,"topologyKey":"zone","whenUnsatisfiable":"DoNotSchedule","labelSelector":{"matchLabels":{"app":"web"}},"minDomains":2}]}"#,
        )
        .unwrap();
        let a = parse_pod_affinity(&j).unwrap();
        assert_eq!(a.anti_req.len(), 1);
        assert_eq!(a.anti_pref[0].0, 50);
        let (aff, anti) = pod_affinity_json(&a);
        assert!(
            aff.is_none()
                && anti
                    .unwrap()
                    .contains(r#""topologyKey":"kubernetes.io/hostname""#)
        );
        let sp = parse_spread(&j).unwrap();
        assert_eq!(sp[0].min_domains, Some(2));
        assert!(spread_json(&sp).contains("DoNotSchedule"));
        let bad = Json::parse(r#"{"topologySpreadConstraints":[{"maxSkew":0,"topologyKey":"z","whenUnsatisfiable":"DoNotSchedule"}]}"#).unwrap();
        assert!(parse_spread(&bad).unwrap_err().contains("maxSkew"));
        let bad = Json::parse(r#"{"affinity":{"podAffinity":{"requiredDuringSchedulingIgnoredDuringExecution":[{"labelSelector":{}}]}}}"#).unwrap();
        assert!(parse_pod_affinity(&bad)
            .unwrap_err()
            .contains("topologyKey"));
    }
}
