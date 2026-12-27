//! 节点的污点（taints）、Pod 的容忍（tolerations）和节点亲和性（nodeAffinity），以及 `kubectl cordon`。
//!
//! - 节点上能改的部分（`NodeUser`）：用户加的标签、`spec.taints`、`spec.unschedulable`。节点断线重连后保留，
//!   也持久化。`unschedulable: true` 时节点带上 `node.kubernetes.io/unschedulable:NoSchedule` 污点（和 k8s 一样）。
//! - `NoSchedule`：不容忍的 Pod 不调度过去；`PreferNoSchedule`：尽量不去（打分扣分）；
//!   `NoExecute`：不容忍的 Pod 不调度过去，已经在上面跑的被驱逐（容忍里写了 `tolerationSeconds` 的，
//!   污点加上后过了这么久再驱逐）。
//! - `affinity.nodeAffinity`：`requiredDuringSchedulingIgnoredDuringExecution` 的 `nodeSelectorTerms`
//!   （多个 term 之间是或，term 里的表达式是且；`In` / `NotIn` / `Exists` / `DoesNotExist` / `Gt` / `Lt`，
//!   `matchFields` 只认 `metadata.name`），`preferredDuringSchedulingIgnoredDuringExecution` 按权重打分。
//! - DaemonSet 的 Pod 和 k8s 一样自动容忍 `node.kubernetes.io/unschedulable`。
use crate::json::{self, Json, Obj};

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Taint {
    pub key: String,
    pub value: String,
    pub effect: String,
    /// 加上的时间（unix 秒），NoExecute 的 tolerationSeconds 从这里算
    pub added: u64,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct NodeUser {
    pub labels: Vec<(String, String)>,
    pub annotations: Vec<(String, String)>,
    pub taints: Vec<Taint>,
    pub unschedulable: bool,
    /// 扩展资源的容量（`PATCH nodes/{name}/status` 写进 `status.capacity`）
    pub extended: Vec<(String, u64)>,
    /// 节点的 metadata.uid：第一次注册时分配，之后不变
    pub uid: String,
}

pub const UNSCHEDULABLE: &str = "node.kubernetes.io/unschedulable";

impl NodeUser {
    /// 节点生效的污点（cordon 的污点加在最后）。
    pub fn effective_taints(&self) -> Vec<Taint> {
        let mut v = self.taints.clone();
        if self.unschedulable && !v.iter().any(|t| t.key == UNSCHEDULABLE) {
            v.push(Taint {
                key: UNSCHEDULABLE.into(),
                value: String::new(),
                effect: "NoSchedule".into(),
                added: 0,
            });
        }
        v
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Toleration {
    pub key: String,
    /// `Equal`（默认）或 `Exists`
    pub op: String,
    pub value: String,
    /// 空表示所有效果
    pub effect: String,
    pub seconds: Option<u64>,
}

impl Toleration {
    pub fn tolerates(&self, t: &Taint) -> bool {
        (self.effect.is_empty() || self.effect == t.effect)
            && (self.key.is_empty() && self.op == "Exists"
                || self.key == t.key && (self.op == "Exists" || self.value == t.value))
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Expr {
    pub key: String,
    pub op: String,
    pub values: Vec<String>,
}

/// 一个 nodeSelectorTerm：matchExpressions（标签）和 matchFields（字段），全部满足才算匹配。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Term {
    pub labels: Vec<Expr>,
    pub fields: Vec<Expr>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Affinity {
    pub required: Vec<Term>,
    pub preferred: Vec<(i64, Term)>,
    /// podAffinity / podAntiAffinity（见 `topology.rs`）
    pub pod: crate::topology::PodAffinity,
}

fn strs(j: Option<&Json>) -> Vec<String> {
    j.and_then(Json::arr)
        .unwrap_or(&[])
        .iter()
        .filter_map(|x| match x {
            Json::Str(s) => Some(s.clone()),
            Json::Num(_) | Json::Bool(_) => Some(x.to_string()),
            _ => None,
        })
        .collect()
}

const EFFECTS: [&str; 3] = ["NoSchedule", "PreferNoSchedule", "NoExecute"];

pub fn parse_taints(j: Option<&Json>, old: &[Taint], now: u64) -> Result<Vec<Taint>, String> {
    let mut v: Vec<Taint> = Vec::new();
    for (i, t) in j.and_then(Json::arr).unwrap_or(&[]).iter().enumerate() {
        let g = |k: &str| t.get(k).and_then(Json::str).unwrap_or("").to_string();
        let (key, value, effect) = (g("key"), g("value"), g("effect"));
        if key.is_empty() {
            return Err(format!("spec.taints[{i}].key: Required value"));
        }
        if !EFFECTS.contains(&effect.as_str()) {
            return Err(format!(
                "spec.taints[{i}].effect: Unsupported value: {effect:?}: supported values: \"NoExecute\", \"NoSchedule\", \"PreferNoSchedule\""
            ));
        }
        if v.iter().any(|x| x.key == key && x.effect == effect) {
            return Err(format!(
                "spec.taints[{i}]: Duplicate value: taints must be unique by key and effect pair"
            ));
        }
        // 已经有的污点保留原来加上的时间
        let added = old
            .iter()
            .find(|o| o.key == key && o.effect == effect && o.value == value)
            .map(|o| o.added)
            .unwrap_or(now);
        v.push(Taint {
            key,
            value,
            effect,
            added,
        });
    }
    Ok(v)
}

pub fn taints_json(v: &[Taint]) -> String {
    json::arr(v.iter().map(|t| {
        let mut o = Obj::new().s("key", &t.key);
        if !t.value.is_empty() {
            o = o.s("value", &t.value);
        }
        o = o.s("effect", &t.effect);
        if t.added > 0 && t.effect == "NoExecute" {
            o = o.s("timeAdded", &crate::k8s::rfc3339(t.added));
        }
        o.finish()
    }))
}

/// 持久化用：带上加上的时间。
pub fn taints_json_full(v: &[Taint]) -> String {
    json::arr(v.iter().map(|t| {
        Obj::new()
            .s("key", &t.key)
            .s("value", &t.value)
            .s("effect", &t.effect)
            .n("added", t.added)
            .finish()
    }))
}

pub fn parse_tolerations(spec: &Json) -> Result<Vec<Toleration>, String> {
    let mut v = Vec::new();
    for (i, t) in spec
        .get("tolerations")
        .and_then(Json::arr)
        .unwrap_or(&[])
        .iter()
        .enumerate()
    {
        let g = |k: &str| t.get(k).and_then(Json::str).unwrap_or("").to_string();
        let op = match g("operator").as_str() {
            "" | "Equal" => "Equal".to_string(),
            "Exists" => "Exists".to_string(),
            o => {
                return Err(format!(
                    "spec.tolerations[{i}].operator: Unsupported value: {o:?}: supported values: \"Equal\", \"Exists\""
                ))
            }
        };
        let tol = Toleration {
            key: g("key"),
            value: g("value"),
            effect: g("effect"),
            seconds: t.get("tolerationSeconds").and_then(Json::u64),
            op,
        };
        if tol.op == "Exists" && !tol.value.is_empty() {
            return Err(format!(
                "spec.tolerations[{i}].operator: Invalid value: \"Exists\": value must be empty when `operator` is 'Exists'"
            ));
        }
        if tol.key.is_empty() && tol.op != "Exists" {
            return Err(format!(
                "spec.tolerations[{i}].operator: Invalid value: {:?}: operator must be Exists when `key` is empty, which means \"match all values and all keys\"",
                tol.op
            ));
        }
        if !tol.effect.is_empty() && !EFFECTS.contains(&tol.effect.as_str()) {
            return Err(format!(
                "spec.tolerations[{i}].effect: Unsupported value: {:?}: supported values: \"NoExecute\", \"NoSchedule\", \"PreferNoSchedule\"",
                tol.effect
            ));
        }
        v.push(tol);
    }
    Ok(v)
}

pub fn tolerations_json(v: &[Toleration]) -> String {
    json::arr(v.iter().map(|t| {
        let mut o = Obj::new();
        if !t.key.is_empty() {
            o = o.s("key", &t.key);
        }
        o = o.s("operator", &t.op);
        if !t.value.is_empty() {
            o = o.s("value", &t.value);
        }
        if !t.effect.is_empty() {
            o = o.s("effect", &t.effect);
        }
        if let Some(sec) = t.seconds {
            o = o.n("tolerationSeconds", sec);
        }
        o.finish()
    }))
}

fn parse_exprs(j: Option<&Json>, at: &str, fields: bool) -> Result<Vec<Expr>, String> {
    let mut v = Vec::new();
    for (i, e) in j.and_then(Json::arr).unwrap_or(&[]).iter().enumerate() {
        let key = e.get("key").and_then(Json::str).unwrap_or("").to_string();
        let op = e
            .get("operator")
            .and_then(Json::str)
            .unwrap_or("")
            .to_string();
        let values = strs(e.get("values"));
        let p = format!("{at}[{i}]");
        if key.is_empty() {
            return Err(format!("{p}.key: Required value"));
        }
        if fields && key != "metadata.name" {
            return Err(format!(
                "{p}.key: Invalid value: {key:?}: not a valid field selector key (only metadata.name)"
            ));
        }
        match op.as_str() {
            "In" | "NotIn" if values.is_empty() => {
                return Err(format!("{p}.values: Required value: must be specified when `operator` is 'In' or 'NotIn'"))
            }
            "Exists" | "DoesNotExist" if !values.is_empty() => {
                return Err(format!("{p}.values: Forbidden: may not be specified when `operator` is 'Exists' or 'DoesNotExist'"))
            }
            "Gt" | "Lt" if values.len() != 1 || values[0].parse::<i64>().is_err() => {
                return Err(format!("{p}.values: Required value: must be specified single value when `operator` is 'Lt' or 'Gt'"))
            }
            "In" | "NotIn" | "Exists" | "DoesNotExist" | "Gt" | "Lt" => {}
            o => {
                return Err(format!(
                    "{p}.operator: Invalid value: {o:?}: not a valid selector operator"
                ))
            }
        }
        v.push(Expr { key, op, values });
    }
    Ok(v)
}

fn parse_term(t: &Json, at: &str) -> Result<Term, String> {
    let term = Term {
        labels: parse_exprs(
            t.get("matchExpressions"),
            &format!("{at}.matchExpressions"),
            false,
        )?,
        fields: parse_exprs(t.get("matchFields"), &format!("{at}.matchFields"), true)?,
    };
    Ok(term)
}

pub fn parse_affinity(spec: &Json) -> Result<Affinity, String> {
    let base = "spec.affinity.nodeAffinity";
    let pod = crate::topology::parse_pod_affinity(spec)?;
    let Some(na) = spec.at(&["affinity", "nodeAffinity"]) else {
        return Ok(Affinity {
            pod,
            ..Default::default()
        });
    };
    let mut a = Affinity {
        pod,
        ..Default::default()
    };
    if let Some(r) = na.get("requiredDuringSchedulingIgnoredDuringExecution") {
        let terms = r
            .get("nodeSelectorTerms")
            .and_then(Json::arr)
            .unwrap_or(&[]);
        if terms.is_empty() {
            return Err(format!(
                "{base}.requiredDuringSchedulingIgnoredDuringExecution.nodeSelectorTerms: Required value: must have at least one node selector term"
            ));
        }
        for (i, t) in terms.iter().enumerate() {
            a.required.push(parse_term(
                t,
                &format!(
                    "{base}.requiredDuringSchedulingIgnoredDuringExecution.nodeSelectorTerms[{i}]"
                ),
            )?);
        }
    }
    for (i, p) in na
        .get("preferredDuringSchedulingIgnoredDuringExecution")
        .and_then(Json::arr)
        .unwrap_or(&[])
        .iter()
        .enumerate()
    {
        let at = format!("{base}.preferredDuringSchedulingIgnoredDuringExecution[{i}]");
        let w = p.get("weight").and_then(Json::u64).unwrap_or(0) as i64;
        if !(1..=100).contains(&w) {
            return Err(format!(
                "{at}.weight: Invalid value: {w}: must be in the range 1-100"
            ));
        }
        a.preferred.push((
            w,
            parse_term(
                p.get("preference").unwrap_or(&Json::Null),
                &format!("{at}.preference"),
            )?,
        ));
    }
    Ok(a)
}

fn exprs_json(v: &[Expr]) -> String {
    json::arr(v.iter().map(|e| {
        let mut o = Obj::new().s("key", &e.key).s("operator", &e.op);
        if !e.values.is_empty() {
            o = o.raw("values", &json::str_arr(&e.values));
        }
        o.finish()
    }))
}

fn term_json(t: &Term) -> String {
    let mut o = Obj::new();
    if !t.labels.is_empty() {
        o = o.raw("matchExpressions", &exprs_json(&t.labels));
    }
    if !t.fields.is_empty() {
        o = o.raw("matchFields", &exprs_json(&t.fields));
    }
    o.finish()
}

/// `spec.affinity`；没写时返回 None。
pub fn affinity_json(a: &Affinity) -> Option<String> {
    let (pa, anti) = crate::topology::pod_affinity_json(&a.pod);
    if a.required.is_empty() && a.preferred.is_empty() && pa.is_none() && anti.is_none() {
        return None;
    }
    let mut out = Obj::new();
    if let Some(p) = pa {
        out = out.raw("podAffinity", &p);
    }
    if let Some(p) = anti {
        out = out.raw("podAntiAffinity", &p);
    }
    if a.required.is_empty() && a.preferred.is_empty() {
        return Some(out.finish());
    }
    let mut na = Obj::new();
    if !a.required.is_empty() {
        na = na.raw(
            "requiredDuringSchedulingIgnoredDuringExecution",
            &Obj::new()
                .raw(
                    "nodeSelectorTerms",
                    &json::arr(a.required.iter().map(term_json)),
                )
                .finish(),
        );
    }
    if !a.preferred.is_empty() {
        na = na.raw(
            "preferredDuringSchedulingIgnoredDuringExecution",
            &json::arr(a.preferred.iter().map(|(w, t)| {
                Obj::new()
                    .n("weight", w)
                    .raw("preference", &term_json(t))
                    .finish()
            })),
        );
    }
    Some(out.raw("nodeAffinity", &na.finish()).finish())
}

fn expr_ok(e: &Expr, get: &dyn Fn(&str) -> Option<String>) -> bool {
    let v = get(&e.key);
    match e.op.as_str() {
        "In" => v.is_some_and(|x| e.values.contains(&x)),
        "NotIn" => !v.is_some_and(|x| e.values.contains(&x)),
        "Exists" => v.is_some(),
        "DoesNotExist" => v.is_none(),
        "Gt" | "Lt" => {
            let (Some(x), Some(want)) = (
                v.and_then(|x| x.parse::<i64>().ok()),
                e.values.first().and_then(|w| w.parse::<i64>().ok()),
            ) else {
                return false;
            };
            if e.op == "Gt" {
                x > want
            } else {
                x < want
            }
        }
        _ => false,
    }
}

pub fn term_matches(t: &Term, name: &str, labels: &[(String, String)]) -> bool {
    let lab = |k: &str| labels.iter().find(|(x, _)| x == k).map(|(_, v)| v.clone());
    let field = |k: &str| (k == "metadata.name").then(|| name.to_string());
    // 空的 term 什么都不匹配（和 k8s 一样）
    (!t.labels.is_empty() || !t.fields.is_empty())
        && t.labels.iter().all(|e| expr_ok(e, &lab))
        && t.fields.iter().all(|e| expr_ok(e, &field))
}

/// 必需的亲和性：没写，或者有一个 term 匹配。
pub fn required_ok(a: &Affinity, name: &str, labels: &[(String, String)]) -> bool {
    a.required.is_empty() || a.required.iter().any(|t| term_matches(t, name, labels))
}

/// 偏好的亲和性得分：匹配的 term 的权重之和。
pub fn preferred_score(a: &Affinity, name: &str, labels: &[(String, String)]) -> i64 {
    a.preferred
        .iter()
        .filter(|(_, t)| term_matches(t, name, labels))
        .map(|(w, _)| *w)
        .sum()
}

/// 不被容忍的污点里最“硬”的那个（NoExecute / NoSchedule）；全容忍了返回 None。
pub fn blocking_taint<'a>(taints: &'a [Taint], tols: &[Toleration]) -> Option<&'a Taint> {
    taints
        .iter()
        .filter(|t| t.effect != "PreferNoSchedule")
        .find(|t| !tols.iter().any(|x| x.tolerates(t)))
}

/// PreferNoSchedule 里没被容忍的个数（打分扣分）。
pub fn soft_taints(taints: &[Taint], tols: &[Toleration]) -> usize {
    taints
        .iter()
        .filter(|t| t.effect == "PreferNoSchedule" && !tols.iter().any(|x| x.tolerates(t)))
        .count()
}

/// NoExecute：已经在节点上的 Pod 要不要驱逐（到期时间：None 表示不驱逐）。
pub fn evict_at(taints: &[Taint], tols: &[Toleration]) -> Option<u64> {
    let mut at: Option<u64> = None;
    for t in taints.iter().filter(|t| t.effect == "NoExecute") {
        let deadline = match tols.iter().find(|x| x.tolerates(t)) {
            None => t.added,
            Some(x) => match x.seconds {
                None => continue,
                Some(sec) => t.added + sec,
            },
        };
        at = Some(at.map_or(deadline, |a| a.min(deadline)));
    }
    at
}

#[cfg(test)]
mod tests {
    use super::*;

    fn taint(k: &str, v: &str, e: &str) -> Taint {
        Taint {
            key: k.into(),
            value: v.into(),
            effect: e.into(),
            added: 100,
        }
    }

    #[test]
    fn tolerations_and_affinity() {
        let spec = Json::parse(r#"{"tolerations":[{"key":"gpu","operator":"Equal","value":"yes","effect":"NoSchedule"},{"key":"maint","operator":"Exists","effect":"NoExecute","tolerationSeconds":30}],
          "affinity":{"nodeAffinity":{"requiredDuringSchedulingIgnoredDuringExecution":{"nodeSelectorTerms":[{"matchExpressions":[{"key":"zone","operator":"In","values":["a","b"]}]},{"matchFields":[{"key":"metadata.name","operator":"In","values":["n9"]}]}]},
          "preferredDuringSchedulingIgnoredDuringExecution":[{"weight":50,"preference":{"matchExpressions":[{"key":"disk","operator":"Exists"}]}}]}}}"#).unwrap();
        let tols = parse_tolerations(&spec).unwrap();
        let ts = [
            taint("gpu", "yes", "NoSchedule"),
            taint("soft", "", "PreferNoSchedule"),
        ];
        assert!(blocking_taint(&ts, &tols).is_none());
        assert_eq!(soft_taints(&ts, &tols), 1);
        assert!(blocking_taint(&[taint("gpu", "no", "NoSchedule")], &tols).is_some());
        assert_eq!(
            evict_at(&[taint("maint", "", "NoExecute")], &tols),
            Some(130)
        );
        assert_eq!(
            evict_at(&[taint("other", "", "NoExecute")], &tols),
            Some(100)
        );
        assert_eq!(evict_at(&ts, &tols), None);
        let a = parse_affinity(&spec).unwrap();
        let l = |v: &[(&str, &str)]| {
            v.iter()
                .map(|(a, b)| (a.to_string(), b.to_string()))
                .collect::<Vec<_>>()
        };
        assert!(required_ok(&a, "n1", &l(&[("zone", "a")])));
        assert!(!required_ok(&a, "n1", &l(&[("zone", "c")])));
        assert!(required_ok(&a, "n9", &l(&[])));
        assert_eq!(preferred_score(&a, "n1", &l(&[("disk", "ssd")])), 50);
        let back = Json::parse(&affinity_json(&a).unwrap()).unwrap();
        let wrapped = Json::Obj(vec![("affinity".into(), back)]);
        assert_eq!(parse_affinity(&wrapped).unwrap(), a);
        assert!(parse_tolerations(
            &Json::parse(r#"{"tolerations":[{"operator":"Equal","value":"x"}]}"#).unwrap()
        )
        .is_err());
    }
}
