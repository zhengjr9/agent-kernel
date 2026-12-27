//! PriorityClass（`scheduling.k8s.io/v1`）和抢占。
//!
//! - Pod 建的时候按 `spec.priorityClassName` 填上 `spec.priority` 和 `spec.preemptionPolicy`（没写时用
//!   `globalDefault: true` 的那个，都没有就是 0）；名字不存在时拒绝，和 Kubernetes 的准入插件一样。
//!   内置 `system-cluster-critical`（2000000000）和 `system-node-critical`（2000001000），不能删改。
//! - 调度器按优先级从高到低、同优先级按创建顺序处理等待中的 Pod。
//! - 抢占：高优先级的 Pod 放不下、而某个节点上挡着它的只是更低优先级的 Pod 时（每个内核实例只有一个
//!   任务槽；服务型 Pod 的端口相当于 hostPort），删掉这些 Pod（事件 `Preempted`），记下
//!   `status.nominatedNodeName`，等节点空出来再绑定。`preemptionPolicy: Never` 的 Pod 只排队、不抢占。
//!   不做：PodDisruptionBudget、按 `terminationGracePeriodSeconds` 等待、跨多个节点凑资源。
use crate::json::{self, Json, Obj};
use crate::state::{Meta, State};

pub const MAX_USER: i64 = 1_000_000_000;

#[derive(Debug, Clone)]
pub struct PriorityClass {
    pub meta: Meta,
    pub value: i64,
    pub global_default: bool,
    /// `PreemptLowerPriority`（默认）或 `Never`
    pub preemption: String,
    pub description: String,
    pub created: u64,
    pub system: bool,
}

pub fn builtins() -> Vec<PriorityClass> {
    [
        (
            "system-cluster-critical",
            2_000_000_000,
            "Used for system critical pods that must run in the cluster, but can be moved to another node if necessary.",
        ),
        (
            "system-node-critical",
            2_000_001_000,
            "Used for system critical pods that must not be moved from their current node.",
        ),
    ]
    .into_iter()
    .map(|(n, v, d)| PriorityClass {
        meta: Meta {
            name: n.into(),
            // 内置的不存储：固定的 uid
            uid: crate::uid::derived(&["PriorityClass", n]),
            ..Meta::default()
        },
        value: v,
        global_default: false,
        preemption: "PreemptLowerPriority".into(),
        description: d.into(),
        created: 0,
        system: true,
    })
    .collect()
}

/// 用户建的加上内置的，按名字排序。
pub fn all(s: &State) -> Vec<PriorityClass> {
    let mut v: Vec<PriorityClass> = s.priority_classes.values().cloned().collect();
    for b in builtins() {
        if !s.priority_classes.contains_key(&b.meta.name) {
            v.push(b);
        }
    }
    v.sort_by(|a, b| a.meta.name.cmp(&b.meta.name));
    v
}

pub fn get(s: &State, name: &str) -> Option<PriorityClass> {
    all(s).into_iter().find(|c| c.meta.name == name)
}

pub fn parse(
    meta: Meta,
    j: &Json,
    now: u64,
    s: &State,
    old: Option<&PriorityClass>,
) -> Result<PriorityClass, String> {
    if meta.name.starts_with("system-") {
        return Err(format!(
            "metadata.name: Invalid value: {:?}: priority class names with 'system-' prefix are reserved",
            meta.name
        ));
    }
    let value = match j.get("value") {
        Some(Json::Num(n)) if n.fract() == 0.0 => *n as i64,
        Some(_) => return Err("value: Invalid value: must be an integer".into()),
        None => return Err("value: Required value".into()),
    };
    if value > MAX_USER {
        return Err(format!(
            "value: Invalid value: {value}: maximum allowed value of a user defined priority is {MAX_USER}"
        ));
    }
    if let Some(o) = old {
        if o.value != value {
            return Err("value: Forbidden: may not be changed in an update.".into());
        }
    }
    let preemption = j
        .get("preemptionPolicy")
        .and_then(Json::str)
        .unwrap_or("PreemptLowerPriority")
        .to_string();
    if !matches!(preemption.as_str(), "PreemptLowerPriority" | "Never") {
        return Err(format!(
            "preemptionPolicy: Unsupported value: {preemption:?}: supported values: \"Never\", \"PreemptLowerPriority\""
        ));
    }
    if old.is_some_and(|o| o.preemption != preemption) {
        return Err("preemptionPolicy: Forbidden: may not be changed in an update.".into());
    }
    let global_default = j.get("globalDefault").and_then(Json::bool).unwrap_or(false);
    if global_default {
        if let Some(other) = s
            .priority_classes
            .values()
            .find(|c| c.global_default && c.meta.name != meta.name)
        {
            return Err(format!(
                "globalDefault: Forbidden: PriorityClass {} is already marked as default. Only one default can exist",
                other.meta.name
            ));
        }
    }
    Ok(PriorityClass {
        meta,
        value,
        global_default,
        preemption,
        description: j
            .get("description")
            .and_then(Json::str)
            .unwrap_or("")
            .to_string(),
        created: old.map(|o| o.created).unwrap_or(now),
        system: false,
    })
}

pub fn to_json(c: &PriorityClass) -> String {
    Obj::new()
        .s("apiVersion", "scheduling.k8s.io/v1")
        .s("kind", "PriorityClass")
        .raw("metadata", &crate::k8s::meta_json(&c.meta, c.created))
        .n("value", c.value)
        .b("globalDefault", c.global_default)
        .s("preemptionPolicy", &c.preemption)
        .s("description", &c.description)
        .finish()
}

/// 准入：按 priorityClassName 填 priority 和 preemptionPolicy。
pub fn admit(s: &State, spec: &mut crate::state::TaskSpec) -> Result<(), String> {
    let class = match &spec.priority_class {
        Some(n) => Some(get(s, n).ok_or(format!("no PriorityClass with name {n} was found"))?),
        None => s
            .priority_classes
            .values()
            .find(|c| c.global_default)
            .cloned(),
    };
    match class {
        Some(c) => {
            spec.priority_class = Some(c.meta.name.clone());
            spec.priority = c.value;
            spec.preempt_never = c.preemption == "Never";
        }
        None => {
            spec.priority = 0;
        }
    }
    Ok(())
}

pub fn persist_json(s: &State) -> String {
    json::arr(s.priority_classes.values().map(elem_json))
}

/// 一个 PriorityClass 在状态快照里的样子
pub fn elem_json(c: &PriorityClass) -> String {
    {
        Obj::new()
            .raw("meta", &crate::persist::meta_obj_pub(&c.meta))
            .n("value", c.value)
            .b("globalDefault", c.global_default)
            .s("preemptionPolicy", &c.preemption)
            .s("description", &c.description)
            .n("created", c.created)
            .finish()
    }
}

pub fn restore(s: &mut State, j: &Json) -> Result<(), String> {
    for x in j.get("priorityclasses").and_then(Json::arr).unwrap_or(&[]) {
        restore_elem(s, x)?;
    }
    Ok(())
}

/// 从快照里的一个对象恢复一个 PriorityClass
pub fn restore_elem(s: &mut State, x: &Json) -> Result<(), String> {
    {
        let meta = crate::persist::meta_from_pub(x.get("meta"))?;
        let c = PriorityClass {
            value: x
                .get("value")
                .and_then(|v| match v {
                    Json::Num(n) => Some(*n as i64),
                    _ => None,
                })
                .unwrap_or(0),
            global_default: x.get("globalDefault").and_then(Json::bool).unwrap_or(false),
            preemption: x
                .get("preemptionPolicy")
                .and_then(Json::str)
                .unwrap_or("PreemptLowerPriority")
                .into(),
            description: x
                .get("description")
                .and_then(Json::str)
                .unwrap_or("")
                .into(),
            created: x.get("created").and_then(Json::u64).unwrap_or(0),
            system: false,
            meta,
        };
        s.priority_classes.insert(c.meta.name.clone(), c);
    }
    Ok(())
}
