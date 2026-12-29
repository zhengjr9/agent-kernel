//! PodDisruptionBudget（`policy/v1`）和 Eviction API（`POST …/pods/{name}/eviction`，`kubectl drain` 用它）。
//!
//! - 预算：`spec.selector` 选中的 Pod，`minAvailable` 或 `maxUnavailable`（整数或百分比；百分比向上取整，
//!   和 Kubernetes 一样）。健康的 Pod = Running（和 Pod 的 Ready 条件一致）。
//!   `status.disruptionsAllowed = 健康数 - 期望健康数`（不小于 0），`expectedPods` 是选中的没结束的 Pod 数
//!   （k8s 按控制器的副本数算；这里按实际的 Pod 数）。
//! - 驱逐：选中这个 Pod 的预算还允许中断（或者 Pod 本身不健康）时删掉 Pod（事件 `Evicted`）；不允许时回
//!   429 `Cannot evict pod as it would violate the pod's disruption budget`（kubectl drain 会重试），
//!   选中它的预算多于一个时回 500（和 k8s 一样不支持）。请求体（Eviction，JSON 或 protobuf）只看路径里的名字。
//! - `unhealthyPodEvictionPolicy`：`IfHealthyBudget`（默认）或 `AlwaysAllow`，原样保存。akd 的 Pod 一跑起来
//!   就是就绪的，没有“在跑但没就绪”的 Pod，所以两种写法效果一样：没在跑的 Pod 总能驱逐。
//! - 抢占选受害者时尽量选不违反 PDB 的节点（`violations`），实在没有才违反，和 k8s 一样。
//! - 不做：优雅终止期、`status.disruptedPods` 的在途记录。
use crate::json::{Json, Obj};
use crate::netpol::Selector;
use crate::state::{Meta, Phase, State, Task};

#[derive(Debug, Clone)]
pub struct Pdb {
    pub meta: Meta,
    pub selector: Selector,
    /// (是不是 minAvailable, 写法)
    pub budget: (bool, String),
    pub created: u64,
    pub generation: u64,
    /// unhealthyPodEvictionPolicy；空表示没写
    pub unhealthy: String,
}

fn ios(v: &Json) -> Option<String> {
    match v {
        Json::Num(_) => Some(v.to_string()),
        Json::Str(s) => Some(s.clone()),
        // protobuf 的 IntOrString：{type, intVal, strVal}
        Json::Obj(_) => Some(
            v.get("strVal")
                .and_then(Json::str)
                .map(String::from)
                .unwrap_or_else(|| v.get("intVal").and_then(Json::u64).unwrap_or(0).to_string()),
        ),
        _ => None,
    }
}

pub fn parse(meta: Meta, j: &Json, now: u64, old: Option<&Pdb>) -> Result<Pdb, String> {
    let spec = j.get("spec").ok_or("spec is required")?;
    let selector = Selector::parse(spec.get("selector").unwrap_or(&Json::Obj(vec![])))
        .map_err(|e| format!("spec.selector: {e}"))?;
    let min = spec.get("minAvailable").and_then(ios);
    let max = spec.get("maxUnavailable").and_then(ios);
    let budget = match (min, max) {
        (Some(_), Some(_)) => {
            return Err(
                "spec: Invalid value: minAvailable and maxUnavailable cannot be both set".into(),
            )
        }
        (Some(m), None) => (true, m),
        (None, Some(m)) => (false, m),
        // 都没写：和 k8s 一样等于 minAvailable: 1
        (None, None) => (true, "1".into()),
    };
    crate::k8s::int_or_pct(&budget.1, 100, true).map_err(|e| {
        format!(
            "spec.{}: {e}",
            if budget.0 {
                "minAvailable"
            } else {
                "maxUnavailable"
            }
        )
    })?;
    if let Some(p) = budget.1.strip_suffix('%') {
        if p.parse::<u64>().is_ok_and(|p| p > 100) {
            return Err("spec: Invalid value: must not be greater than 100%".into());
        }
    }
    let unhealthy = spec
        .get("unhealthyPodEvictionPolicy")
        .and_then(Json::str)
        .unwrap_or("")
        .to_string();
    if !matches!(unhealthy.as_str(), "" | "IfHealthyBudget" | "AlwaysAllow") {
        return Err(format!("spec.unhealthyPodEvictionPolicy: Unsupported value: \"{unhealthy}\": supported values: \"AlwaysAllow\", \"IfHealthyBudget\""));
    }
    let changed = old.is_some_and(|o| o.selector != selector || o.budget != budget);
    Ok(Pdb {
        meta,
        selector,
        budget,
        created: old.map(|o| o.created).unwrap_or(now),
        generation: old.map(|o| o.generation + u64::from(changed)).unwrap_or(1),
        unhealthy,
    })
}

fn healthy(t: &Task) -> bool {
    // 和 Pod 的 Ready 条件一致：Running 就算就绪
    t.phase == Phase::Running
}

/// (选中的没结束的 Pod 数, 健康数, 期望健康数, 允许的中断数)
pub fn status(s: &State, p: &Pdb) -> (u64, u64, u64, u64) {
    let pods: Vec<&Task> = s
        .tasks
        .values()
        .filter(|t| {
            t.meta.namespace == p.meta.namespace
                && !t.phase.finished()
                && p.selector.matches(&t.meta.labels)
        })
        .collect();
    let expected = pods.len() as u64;
    let healthy_n = pods.iter().filter(|t| healthy(t)).count() as u64;
    let amount = crate::k8s::int_or_pct(&p.budget.1, expected, true).unwrap_or(0);
    let desired = if p.budget.0 {
        amount
    } else {
        expected.saturating_sub(amount)
    };
    (
        expected,
        healthy_n,
        desired,
        healthy_n.saturating_sub(desired),
    )
}

pub fn to_json(s: &State, p: &Pdb) -> String {
    let (expected, cur, desired, allowed) = status(s, p);
    let mut spec = Obj::new().raw("selector", &p.selector.json());
    let v = if p.budget.1.ends_with('%') {
        crate::json::esc(&p.budget.1)
    } else {
        p.budget.1.clone()
    };
    spec = spec.raw(
        if p.budget.0 {
            "minAvailable"
        } else {
            "maxUnavailable"
        },
        &v,
    );
    if !p.unhealthy.is_empty() {
        spec = spec.s("unhealthyPodEvictionPolicy", &p.unhealthy);
    }
    let cond = format!(
        r#"[{{"type":"DisruptionAllowed","status":"{}","reason":"{}","observedGeneration":{},"lastTransitionTime":"{}","message":""}}]"#,
        if allowed > 0 { "True" } else { "False" },
        if allowed > 0 {
            "SufficientPods"
        } else {
            "InsufficientPods"
        },
        p.generation,
        crate::k8s::rfc3339(p.created)
    );
    let meta = crate::k8s::meta_json(&p.meta, p.created);
    Obj::new()
        .s("apiVersion", "policy/v1")
        .s("kind", "PodDisruptionBudget")
        .raw(
            "metadata",
            &format!("{{\"generation\":{},{}", p.generation, &meta[1..]),
        )
        .raw("spec", &spec.finish())
        .raw(
            "status",
            &Obj::new()
                .n("observedGeneration", p.generation)
                .n("expectedPods", expected)
                .n("currentHealthy", cur)
                .n("desiredHealthy", desired)
                .n("disruptionsAllowed", allowed)
                .raw("conditions", &cond)
                .finish(),
        )
        .finish()
}

pub enum Outcome {
    Evicted,
    Blocked(String),
    TooMany,
}

/// 驱逐一个 Pod：按 PDB 决定能不能删。
pub fn evict(s: &mut State, ns: &str, name: &str) -> Result<Outcome, String> {
    let id = s
        .find_pod(ns, name)
        .ok_or_else(|| format!("pods \"{name}\" not found"))?;
    let t = &s.tasks[&id];
    let budgets: Vec<&Pdb> = s
        .pdbs
        .values()
        .filter(|p| p.meta.namespace == ns && p.selector.matches(&t.meta.labels))
        .collect();
    if budgets.len() > 1 {
        return Ok(Outcome::TooMany);
    }
    if let Some(p) = budgets.first() {
        // 不健康的 Pod 不算在预算里，能直接驱逐
        if healthy(t) && status(s, p).3 == 0 {
            return Ok(Outcome::Blocked(p.meta.name.clone()));
        }
    }
    let obj = Some(crate::state::ObjRef::pod(t));
    s.event_for(
        obj,
        "control-plane",
        "eviction",
        "Evicted",
        &format!("Evicted pod {ns}/{name} (eviction API)"),
    );
    s.disrupted.insert(id);
    // 驱逐和 DELETE 一样按 Pod 的宽限期优雅终止
    crate::lifecycle::delete(s, id, None);
    Ok(Outcome::Evicted)
}

/// 删掉这些 Pod 会超出多少个 PDB 允许的中断（抢占挑节点用）。
pub fn violations(s: &State, victims: &[u64]) -> usize {
    let mut n = 0;
    for p in s.pdbs.values() {
        let hit = victims
            .iter()
            .filter_map(|v| s.tasks.get(v))
            .filter(|t| {
                t.meta.namespace == p.meta.namespace
                    && healthy(t)
                    && p.selector.matches(&t.meta.labels)
            })
            .count() as u64;
        n += hit.saturating_sub(status(s, p).3) as usize;
    }
    n
}

pub fn persist_json(s: &State) -> String {
    crate::json::arr(s.pdbs.values().map(elem_json))
}

/// 一个 PodDisruptionBudget 在状态快照里的样子
pub fn elem_json(p: &Pdb) -> String {
    {
        Obj::new()
            .raw("meta", &crate::persist::meta_obj_pub(&p.meta))
            .raw("selector", &p.selector.json())
            .b("min", p.budget.0)
            .s("value", &p.budget.1)
            .n("created", p.created)
            .n("generation", p.generation)
            .s("unhealthy", &p.unhealthy)
            .finish()
    }
}

pub fn restore(s: &mut State, j: &Json) -> Result<(), String> {
    for x in j.get("pdbs").and_then(Json::arr).unwrap_or(&[]) {
        restore_elem(s, x)?;
    }
    Ok(())
}

/// 从快照里的一个对象恢复一个 PodDisruptionBudget
pub fn restore_elem(s: &mut State, x: &Json) -> Result<(), String> {
    {
        let meta = crate::persist::meta_from_pub(x.get("meta"))?;
        let p = Pdb {
            selector: Selector::parse(x.get("selector").unwrap_or(&Json::Obj(vec![])))?,
            budget: (
                x.get("min").and_then(Json::bool).unwrap_or(true),
                x.get("value")
                    .and_then(Json::str)
                    .unwrap_or("1")
                    .to_string(),
            ),
            created: x.get("created").and_then(Json::u64).unwrap_or(0),
            generation: x.get("generation").and_then(Json::u64).unwrap_or(1),
            unhealthy: x
                .get("unhealthy")
                .and_then(Json::str)
                .unwrap_or("")
                .to_string(),
            meta,
        };
        s.pdbs
            .insert((p.meta.namespace.clone(), p.meta.name.clone()), p);
    }
    Ok(())
}
