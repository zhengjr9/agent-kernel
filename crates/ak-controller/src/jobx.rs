//! Job 控制器（`batch/v1/Job`）。
//!
//! 在 `k8s.rs` 的 `Job`（completions / parallelism / backoffLimit）之外，这里是 Kubernetes Job 的其余部分：
//!
//! - `spec.suspend`：暂停时删掉正在跑的 Pod（不算失败），条件 `Suspended=True`；恢复时 `startTime` 重新计时；
//! - `spec.activeDeadlineSeconds`：从 `startTime` 起跑了这么久还没结束就删掉正在跑的 Pod，
//!   Job 以 `DeadlineExceeded` 失败；
//! - `spec.ttlSecondsAfterFinished`：结束（Complete / Failed）这么久以后把 Job 和它的 Pod 一起删掉；
//! - `spec.completionMode: Indexed`：每个下标 0..completions 一个成功的 Pod，Pod 带
//!   `batch.kubernetes.io/job-completion-index` 标签和 `JOB_COMPLETION_INDEX` 环境变量，
//!   `status.completedIndexes` 按 k8s 的区间写法（`0-2,4`）；
//! - `spec.backoffLimitPerIndex` / `maxFailedIndexes`：每个下标各自的重试次数，失败的下标记在
//!   `status.failedIndexes`，超过 `maxFailedIndexes` 时整个 Job 失败；
//! - `spec.podFailurePolicy`：按退出码（`onExitCodes`，`In` / `NotIn`）或 Pod 条件
//!   （`onPodConditions`，`DisruptionTarget`：被驱逐、抢占、NoExecute 污点删掉的 Pod）决定
//!   `FailJob` / `FailIndex` / `Ignore`（不算进 backoffLimit）/ `Count`；
//! - `spec.successPolicy`（只有 Indexed）：`succeededIndexes` / `succeededCount` 满足就算成功，
//!   删掉其余正在跑的 Pod；
//! - `status.conditions`：`Suspended`、`FailureTarget`、`SuccessCriteriaMet`、`Complete`、`Failed`，
//!   带 reason / message 和变化时间，所以 `kubectl wait --for=condition=complete` 能用。
//!
//! 限制：重试之间没有指数退避（失败的 Pod 马上换一个）；没有 `podReplacementPolicy`（Pod 删掉就没了，
//! 没有 Terminating 这一段）；没有 `managedBy`、`manualSelector`；Indexed 的 Pod 没有固定的 hostname。
use crate::json::{Json, Obj};
use crate::k8s::{cascade_delete, labels_json, rfc3339, Job};
use crate::state::{unix_now, EnvVar, Meta, ObjRef, Phase, State, Task};
use std::collections::{BTreeMap, BTreeSet};

/// 事件原因里要标成 Warning 的
pub const WARNING_REASONS: &[&str] = &[
    "DeadlineExceeded",
    "PodFailurePolicy",
    "MaxFailedIndexesExceeded",
    "FailedIndexes",
];

pub const INDEX_LABEL: &str = "batch.kubernetes.io/job-completion-index";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    FailJob,
    FailIndex,
    Ignore,
    Count,
}

impl Action {
    fn name(self) -> &'static str {
        match self {
            Action::FailJob => "FailJob",
            Action::FailIndex => "FailIndex",
            Action::Ignore => "Ignore",
            Action::Count => "Count",
        }
    }
}

/// `podFailurePolicy.rules[]`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    pub action: Action,
    /// `onExitCodes`：(containerName, In?, values)
    pub exit_codes: Option<(Option<String>, bool, Vec<i64>)>,
    /// `onPodConditions`：(type, status)
    pub conditions: Vec<(String, String)>,
}

/// `successPolicy.rules[]`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SuccessRule {
    pub indexes: Option<BTreeSet<u64>>,
    pub count: Option<u64>,
}

/// 一个结束了的 Pod 怎么算的
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Seen {
    Succeeded,
    Failed,
    Ignored,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct JobExt {
    // ---- spec
    pub suspend: bool,
    pub active_deadline: Option<u64>,
    pub ttl: Option<u64>,
    pub indexed: bool,
    pub per_index: Option<u64>,
    pub max_failed_indexes: Option<u64>,
    pub rules: Vec<Rule>,
    pub success: Vec<SuccessRule>,
    /// 原样保留的 podFailurePolicy / successPolicy（输出用）
    pub pfp_json: Option<String>,
    pub sp_json: Option<String>,
    // ---- status
    pub start: Option<u64>,
    pub done_idx: BTreeSet<u64>,
    pub failed_idx: BTreeSet<u64>,
    pub idx_failures: BTreeMap<u64, u64>,
    /// 处理过的已结束 Pod：id → 怎么算的（Pod 回收掉以后计数也不变）
    seen: BTreeMap<u64, Seen>,
    /// 上一轮还在跑的 Pod：id → 下标（不见了的 Pod 要按 DisruptionTarget 处理）
    known: BTreeMap<u64, Option<u64>>,
    /// 消失的 Pod 里算作失败的个数
    pub vanished_failed: u64,
    /// (type, status, reason, message, 时间)
    pub conds: Vec<(String, bool, String, String, u64)>,
    /// FailJob / 超时等已经定下的失败（reason, message），删完正在跑的 Pod 再置 Failed
    pub fail_target: Option<(String, String)>,
    pub ready: u64,
}

fn secs(spec: &Json, k: &str) -> Result<Option<u64>, String> {
    match spec.get(k) {
        None | Some(Json::Null) => Ok(None),
        Some(v) => v.u64().map(Some).ok_or(format!(
            "spec.{k}: Invalid value: must be a non-negative integer"
        )),
    }
}

/// k8s 的下标区间写法：`1,3-5,7`
pub fn parse_indexes(s: &str, completions: u64) -> Result<BTreeSet<u64>, String> {
    let mut out = BTreeSet::new();
    for part in s.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let (a, b) = match part.split_once('-') {
            Some((a, b)) => (a, b),
            None => (part, part),
        };
        let (a, b): (u64, u64) = match (a.trim().parse(), b.trim().parse()) {
            (Ok(a), Ok(b)) if a <= b => (a, b),
            _ => return Err(format!("invalid index range {part:?}")),
        };
        if b >= completions {
            return Err(format!("index {b} out of range [0, {completions})"));
        }
        out.extend(a..=b);
    }
    Ok(out)
}

pub fn format_indexes(set: &BTreeSet<u64>) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut it = set.iter().copied().peekable();
    while let Some(a) = it.next() {
        let mut b = a;
        while it.peek() == Some(&(b + 1)) {
            b = it.next().unwrap();
        }
        out.push(if a == b {
            a.to_string()
        } else {
            format!("{a}-{b}")
        });
    }
    out.join(",")
}

fn parse_rules(p: &Json, per_index: bool) -> Result<Vec<Rule>, String> {
    let rules = p
        .get("rules")
        .and_then(Json::arr)
        .ok_or("spec.podFailurePolicy.rules: Required value")?;
    if rules.len() > 20 {
        return Err("spec.podFailurePolicy.rules: Too many: must have at most 20 items".into());
    }
    let mut out = Vec::new();
    for (i, r) in rules.iter().enumerate() {
        let at = format!("spec.podFailurePolicy.rules[{i}]");
        let action = match r.get("action").and_then(Json::str) {
            Some("FailJob") => Action::FailJob,
            Some("FailIndex") => Action::FailIndex,
            Some("Ignore") => Action::Ignore,
            Some("Count") => Action::Count,
            Some(o) => {
                return Err(format!(
                    "{at}.action: Unsupported value: {o:?}: supported values: \"Count\", \"FailIndex\", \"FailJob\", \"Ignore\""
                ))
            }
            None => return Err(format!("{at}.action: Required value")),
        };
        if action == Action::FailIndex && !per_index {
            return Err(format!(
                "{at}.action: Invalid value: \"FailIndex\": requires the backoffLimitPerIndex to be set"
            ));
        }
        let ec = r.get("onExitCodes").filter(|v| **v != Json::Null);
        let pc = r.get("onPodConditions").filter(|v| **v != Json::Null);
        if ec.is_some() == pc.is_some() {
            return Err(format!(
                "{at}: Invalid value: specifying one of OnExitCodes and OnPodConditions is required"
            ));
        }
        let mut rule = Rule {
            action,
            exit_codes: None,
            conditions: Vec::new(),
        };
        if let Some(ec) = ec {
            let op = match ec.get("operator").and_then(Json::str) {
                Some("In") => true,
                Some("NotIn") => false,
                Some(o) => {
                    return Err(format!(
                        "{at}.onExitCodes.operator: Unsupported value: {o:?}: supported values: \"In\", \"NotIn\""
                    ))
                }
                None => return Err(format!("{at}.onExitCodes.operator: Required value")),
            };
            let mut vals = Vec::new();
            for v in ec.get("values").and_then(Json::arr).unwrap_or(&[]) {
                let n = v
                    .i64()
                    .ok_or(format!("{at}.onExitCodes.values: must be integers"))?;
                if op && n == 0 {
                    return Err(format!(
                        "{at}.onExitCodes.values: Invalid value: 0: must not be 0 for the In operator"
                    ));
                }
                if vals.contains(&n) {
                    return Err(format!("{at}.onExitCodes.values: Duplicate value: {n}"));
                }
                vals.push(n);
            }
            if vals.is_empty() {
                return Err(format!("{at}.onExitCodes.values: Required value"));
            }
            let c = ec
                .get("containerName")
                .and_then(Json::str)
                .map(str::to_string);
            rule.exit_codes = Some((c, op, vals));
        }
        if let Some(pc) = pc {
            for (j, c) in pc.arr().unwrap_or(&[]).iter().enumerate() {
                let ty = c
                    .get("type")
                    .and_then(Json::str)
                    .ok_or(format!("{at}.onPodConditions[{j}].type: Required value"))?;
                let st = c.get("status").and_then(Json::str).unwrap_or("True");
                if !matches!(st, "True" | "False" | "Unknown") {
                    return Err(format!(
                        "{at}.onPodConditions[{j}].status: Unsupported value: {st:?}: supported values: \"False\", \"True\", \"Unknown\""
                    ));
                }
                rule.conditions.push((ty.to_string(), st.to_string()));
            }
            if rule.conditions.is_empty() {
                return Err(format!("{at}.onPodConditions: Required value"));
            }
        }
        out.push(rule);
    }
    Ok(out)
}

fn rules_json(rules: &[Rule]) -> String {
    let items = rules.iter().map(|r| {
        let mut o = Obj::new().s("action", r.action.name());
        if let Some((c, op, vals)) = &r.exit_codes {
            let mut e = Obj::new();
            if let Some(c) = c {
                e = e.s("containerName", c);
            }
            e = e.s("operator", if *op { "In" } else { "NotIn" }).raw(
                "values",
                &format!(
                    "[{}]",
                    vals.iter()
                        .map(|v| v.to_string())
                        .collect::<Vec<_>>()
                        .join(",")
                ),
            );
            o = o.raw("onExitCodes", &e.finish());
        }
        if !r.conditions.is_empty() {
            o = o.raw(
                "onPodConditions",
                &crate::json::arr(
                    r.conditions
                        .iter()
                        .map(|(t, st)| Obj::new().s("type", t).s("status", st).finish()),
                ),
            );
        }
        o.finish()
    });
    Obj::new().raw("rules", &crate::json::arr(items)).finish()
}

impl JobExt {
    /// 解析 Job 的 spec（`completions` 是 k8s.rs 已经取好的值，`has_completions` 是 spec 里有没有写）。
    pub fn parse(spec: &Json, has_completions: bool, completions: u64) -> Result<JobExt, String> {
        let mut x = JobExt {
            suspend: spec.get("suspend").and_then(Json::bool).unwrap_or(false),
            active_deadline: secs(spec, "activeDeadlineSeconds")?,
            ttl: secs(spec, "ttlSecondsAfterFinished")?,
            ..JobExt::default()
        };
        if x.active_deadline == Some(0) {
            return Err(
                "spec.activeDeadlineSeconds: Invalid value: 0: must be greater than or equal to 1"
                    .into(),
            );
        }
        x.indexed = match spec.get("completionMode").and_then(Json::str) {
            None | Some("NonIndexed") => false,
            Some("Indexed") => true,
            Some(o) => {
                return Err(format!(
                    "spec.completionMode: Unsupported value: {o:?}: supported values: \"NonIndexed\", \"Indexed\""
                ))
            }
        };
        if x.indexed && !has_completions {
            return Err("spec.completions: Required value: when completion mode is Indexed".into());
        }
        x.per_index = secs(spec, "backoffLimitPerIndex")?;
        x.max_failed_indexes = secs(spec, "maxFailedIndexes")?;
        if x.per_index.is_some() && !x.indexed {
            return Err(
                "spec.backoffLimitPerIndex: Invalid value: requires indexed completion mode".into(),
            );
        }
        if let Some(m) = x.max_failed_indexes {
            if x.per_index.is_none() {
                return Err(
                    "spec.maxFailedIndexes: Invalid value: cannot set maxFailedIndexes when backoffLimitPerIndex is not set"
                        .into(),
                );
            }
            if m > completions {
                return Err(format!(
                    "spec.maxFailedIndexes: Invalid value: {m}: must be less than or equal to completions"
                ));
            }
        }
        if let Some(p) = spec.get("podFailurePolicy").filter(|v| **v != Json::Null) {
            x.rules = parse_rules(p, x.per_index.is_some())?;
            x.pfp_json = Some(rules_json(&x.rules));
        }
        if let Some(p) = spec.get("successPolicy").filter(|v| **v != Json::Null) {
            if !x.indexed {
                return Err(
                    "spec.successPolicy: Invalid value: requires indexed completion mode".into(),
                );
            }
            let rules = p
                .get("rules")
                .and_then(Json::arr)
                .ok_or("spec.successPolicy.rules: Required value")?;
            if rules.is_empty() || rules.len() > 20 {
                return Err(
                    "spec.successPolicy.rules: Invalid value: must have between 1 and 20 rules"
                        .into(),
                );
            }
            let mut items = Vec::new();
            for (i, r) in rules.iter().enumerate() {
                let at = format!("spec.successPolicy.rules[{i}]");
                let indexes = match r.get("succeededIndexes").and_then(Json::str) {
                    Some(s) => Some(
                        parse_indexes(s, completions)
                            .map_err(|e| format!("{at}.succeededIndexes: Invalid value: {e}"))?,
                    ),
                    None => None,
                };
                let count = r.get("succeededCount").and_then(Json::u64);
                if indexes.is_none() && count.is_none() {
                    return Err(format!(
                        "{at}: Required value: at least one of succeededCount or succeededIndexes must be specified"
                    ));
                }
                if let (Some(ix), Some(c)) = (&indexes, count) {
                    if c > ix.len() as u64 {
                        return Err(format!(
                            "{at}.succeededCount: Invalid value: {c}: must be less than or equal to the number of indexes in succeededIndexes"
                        ));
                    }
                }
                if count.is_some_and(|c| c > completions) {
                    return Err(format!(
                        "{at}.succeededCount: Invalid value: must be less than or equal to completions"
                    ));
                }
                let mut o = Obj::new();
                if let Some(ix) = &indexes {
                    o = o.s("succeededIndexes", &format_indexes(ix));
                }
                if let Some(c) = count {
                    o = o.n("succeededCount", c);
                }
                items.push(o.finish());
                x.success.push(SuccessRule { indexes, count });
            }
            x.sp_json = Some(Obj::new().raw("rules", &crate::json::arr(items)).finish());
        }
        Ok(x)
    }

    /// PUT / PATCH 时能改的字段：suspend、activeDeadlineSeconds、ttlSecondsAfterFinished、maxFailedIndexes。
    /// 别的（completionMode、podFailurePolicy……）和 k8s 一样不能改。
    pub fn update(&mut self, spec: &Json, completions: u64) -> Result<(), String> {
        let mut new = JobExt::parse(spec, true, completions)?;
        if spec.get("completionMode").is_none() {
            new.indexed = self.indexed;
        }
        if new.indexed != self.indexed {
            return Err("spec.completionMode: Invalid value: field is immutable".into());
        }
        if spec.get("podFailurePolicy").is_some() && new.rules != self.rules {
            return Err("spec.podFailurePolicy: Invalid value: field is immutable".into());
        }
        if spec.get("successPolicy").is_some() && new.success != self.success {
            return Err("spec.successPolicy: Invalid value: field is immutable".into());
        }
        if spec.get("backoffLimitPerIndex").is_some() && new.per_index != self.per_index {
            return Err("spec.backoffLimitPerIndex: Invalid value: field is immutable".into());
        }
        if spec.get("suspend").is_some() {
            self.suspend = new.suspend;
        }
        if spec.get("activeDeadlineSeconds").is_some() {
            self.active_deadline = new.active_deadline;
        }
        if spec.get("ttlSecondsAfterFinished").is_some() {
            self.ttl = new.ttl;
        }
        if spec.get("maxFailedIndexes").is_some() {
            self.max_failed_indexes = new.max_failed_indexes;
        }
        Ok(())
    }

    fn set_cond(&mut self, ty: &str, status: bool, reason: &str, msg: &str) {
        let now = unix_now();
        match self.conds.iter_mut().find(|c| c.0 == ty) {
            Some(c) => {
                if c.1 != status {
                    c.4 = now;
                }
                c.1 = status;
                c.2 = reason.into();
                c.3 = msg.into();
            }
            None => self
                .conds
                .push((ty.into(), status, reason.into(), msg.into(), now)),
        }
    }

    pub fn cond(&self, ty: &str) -> bool {
        self.conds.iter().any(|c| c.0 == ty && c.1)
    }

    /// spec 里这几个字段的 JSON（接在 k8s.rs 的 completions / parallelism / backoffLimit 后面）
    pub fn spec_fields(&self, o: Obj) -> Obj {
        let mut o = o
            .s(
                "completionMode",
                if self.indexed {
                    "Indexed"
                } else {
                    "NonIndexed"
                },
            )
            .b("suspend", self.suspend)
            .s("podReplacementPolicy", "TerminatingOrFailed");
        if let Some(d) = self.active_deadline {
            o = o.n("activeDeadlineSeconds", d);
        }
        if let Some(t) = self.ttl {
            o = o.n("ttlSecondsAfterFinished", t);
        }
        if let Some(b) = self.per_index {
            o = o.n("backoffLimitPerIndex", b);
        }
        if let Some(m) = self.max_failed_indexes {
            o = o.n("maxFailedIndexes", m);
        }
        if let Some(p) = &self.pfp_json {
            o = o.raw("podFailurePolicy", p);
        }
        if let Some(p) = &self.sp_json {
            o = o.raw("successPolicy", p);
        }
        o
    }

    pub fn status_fields(&self, o: Obj) -> Obj {
        let mut o = o
            .n("ready", self.ready)
            .n("terminating", 0u64)
            .raw("uncountedTerminatedPods", "{}");
        if let Some(t) = self.start {
            o = o.s("startTime", &rfc3339(t));
        }
        if self.indexed {
            o = o.s("completedIndexes", &format_indexes(&self.done_idx));
            if self.per_index.is_some() {
                o = o.s("failedIndexes", &format_indexes(&self.failed_idx));
            }
        }
        let conds = self.conds.iter().map(|(t, st, r, m, at)| {
            let ts = rfc3339(*at);
            let mut c = Obj::new()
                .s("type", t)
                .s("status", if *st { "True" } else { "False" })
                .s("lastProbeTime", &ts)
                .s("lastTransitionTime", &ts);
            if !r.is_empty() {
                c = c.s("reason", r);
            }
            if !m.is_empty() {
                c = c.s("message", m);
            }
            c.finish()
        });
        if !self.conds.is_empty() {
            o = o.raw("conditions", &crate::json::arr(conds));
        }
        o
    }

    pub fn persist_json(&self, spec: &Json) -> String {
        let set = |s: &BTreeSet<u64>| {
            format!(
                "[{}]",
                s.iter().map(u64::to_string).collect::<Vec<_>>().join(",")
            )
        };
        let seen = self.seen.iter().map(|(id, v)| {
            format!(
                "[{id},{}]",
                match v {
                    Seen::Succeeded => 0,
                    Seen::Failed => 1,
                    Seen::Ignored => 2,
                }
            )
        });
        let known = self.known.iter().map(|(id, ix)| {
            format!(
                "[{id},{}]",
                ix.map(|i| i.to_string()).unwrap_or("null".into())
            )
        });
        let conds = self.conds.iter().map(|(t, st, r, m, at)| {
            Obj::new()
                .s("t", t)
                .b("s", *st)
                .s("r", r)
                .s("m", m)
                .n("at", at)
                .finish()
        });
        let fails = self.idx_failures.iter().map(|(i, n)| format!("[{i},{n}]"));
        let mut o = Obj::new()
            .raw("spec", &spec.to_string())
            .raw(
                "start",
                &self.start.map(|t| t.to_string()).unwrap_or("null".into()),
            )
            .raw("done", &set(&self.done_idx))
            .raw("failed", &set(&self.failed_idx))
            .raw("fails", &crate::json::arr(fails))
            .raw("seen", &crate::json::arr(seen))
            .raw("known", &crate::json::arr(known))
            .n("vanished", self.vanished_failed)
            .raw("conds", &crate::json::arr(conds));
        if let Some((r, m)) = &self.fail_target {
            o = o.raw("target", &Obj::new().s("r", r).s("m", m).finish());
        }
        o.finish()
    }

    /// `persist_json` 的反面；spec 部分照 API 的写法重新解析。
    pub fn restore(x: &Json, completions: u64) -> JobExt {
        let mut e = x
            .get("spec")
            .and_then(|s| JobExt::parse(s, true, completions).ok())
            .unwrap_or_default();
        let nums = |k: &str| -> BTreeSet<u64> {
            x.get(k)
                .and_then(Json::arr)
                .unwrap_or(&[])
                .iter()
                .filter_map(Json::u64)
                .collect()
        };
        let pairs = |k: &str| -> Vec<(u64, Option<u64>)> {
            x.get(k)
                .and_then(Json::arr)
                .unwrap_or(&[])
                .iter()
                .filter_map(|p| {
                    let a = p.arr()?;
                    Some((a.first()?.u64()?, a.get(1).and_then(Json::u64)))
                })
                .collect()
        };
        e.start = x.get("start").and_then(Json::u64);
        e.done_idx = nums("done");
        e.failed_idx = nums("failed");
        e.idx_failures = pairs("fails")
            .into_iter()
            .map(|(i, n)| (i, n.unwrap_or(0)))
            .collect();
        e.seen = pairs("seen")
            .into_iter()
            .map(|(id, v)| {
                (
                    id,
                    match v {
                        Some(0) => Seen::Succeeded,
                        Some(2) => Seen::Ignored,
                        _ => Seen::Failed,
                    },
                )
            })
            .collect();
        e.known = pairs("known").into_iter().collect();
        e.vanished_failed = x.get("vanished").and_then(Json::u64).unwrap_or(0);
        for c in x.get("conds").and_then(Json::arr).unwrap_or(&[]) {
            let s = |k: &str| c.get(k).and_then(Json::str).unwrap_or("").to_string();
            e.conds.push((
                s("t"),
                c.get("s").and_then(Json::bool).unwrap_or(false),
                s("r"),
                s("m"),
                c.get("at").and_then(Json::u64).unwrap_or(0),
            ));
        }
        e.fail_target = x.get("target").map(|t| {
            (
                t.get("r").and_then(Json::str).unwrap_or("").to_string(),
                t.get("m").and_then(Json::str).unwrap_or("").to_string(),
            )
        });
        e
    }

    /// 持久化用的 spec（API 的写法）
    pub fn spec_json(&self) -> Json {
        let o = self.spec_fields(Obj::new()).finish();
        Json::parse(&o).unwrap_or(Json::Null)
    }
}

/// Pod 的退出码（和 `kubectl get pod -o yaml` 里 containerStatuses 的一样）
fn exit_code(t: &Task) -> i64 {
    match t.exit_code {
        Some(c) => c as i64,
        None if t.phase == Phase::Succeeded => 0,
        None if t.reason == "OOMKilled" => 137,
        None => 1,
    }
}

fn pod_index(t: &Task) -> Option<u64> {
    t.meta
        .labels
        .iter()
        .find(|(k, _)| k == INDEX_LABEL)
        .and_then(|(_, v)| v.parse().ok())
}

/// 按 podFailurePolicy 决定一个失败的 Pod 怎么算：(动作, 规则下标)。没有规则匹配是 Count。
fn classify(rules: &[Rule], code: Option<i64>, disrupted: bool) -> (Action, Option<usize>) {
    for (i, r) in rules.iter().enumerate() {
        let hit = if let Some((_, op, vals)) = &r.exit_codes {
            // 被删掉的 Pod 没有退出码，退出码规则不匹配
            code.is_some_and(|c| vals.contains(&c) == *op)
        } else {
            r.conditions
                .iter()
                .any(|(ty, st)| ty == "DisruptionTarget" && (st == "True") == disrupted)
        };
        if hit {
            return (r.action, Some(i));
        }
    }
    (Action::Count, None)
}

fn spawn(s: &mut State, job: &Job, ns: &str, seq: u64, index: Option<u64>) -> Option<u64> {
    let mut labels = job.template.labels.clone();
    labels.push(("job-name".into(), job.meta.name.clone()));
    labels.push(("batch.kubernetes.io/job-name".into(), job.meta.name.clone()));
    let mut spec = job.template.spec.clone();
    let name = match index {
        Some(i) => {
            labels.push((INDEX_LABEL.into(), i.to_string()));
            spec.env.push(EnvVar::Value {
                name: "JOB_COMPLETION_INDEX".into(),
                value: i.to_string(),
            });
            format!("{}-{i}-{seq}", job.meta.name)
        }
        None => format!("{}-{seq}", job.meta.name),
    };
    let meta = Meta {
        name,
        namespace: ns.into(),
        labels,
        owner: Some(("Job".into(), job.meta.name.clone())),
        ..Default::default()
    };
    let pod = meta.name.clone();
    let id = s.create_pod(meta, spec).ok()?;
    // 模板的注解（比如 Agent 的 `model.ak.dev/*` 配置）跟着 Pod 走
    crate::k8s::set_template_annotations(s, ns, &pod, &job.template);
    Some(id)
}

fn event(s: &mut State, ns: &str, name: &str, point: &str, msg: &str) {
    let obj = Some(ObjRef::of(s, "Job", ns, name));
    s.event_for(obj, "control-plane", "job-controller", point, msg);
}

/// 删掉 Job 正在跑的 Pod（控制器自己删的，不算消失）
fn kill_active(s: &mut State, key: &(String, String)) {
    let ids: Vec<u64> = crate::k8s::owned(s, &key.0, "Job", &key.1)
        .filter(|t| !t.phase.finished())
        .map(|t| t.id)
        .collect();
    if let Some(j) = s.jobs.get_mut(key) {
        for id in &ids {
            j.ext.known.remove(id);
        }
    }
    for id in ids {
        s.delete_pod(id);
    }
}

/// 一轮 Job 调和。
pub fn reconcile(s: &mut State) {
    let keys: Vec<_> = s.jobs.keys().cloned().collect();
    let now = unix_now();
    for key in keys {
        reconcile_one(s, &key, now);
    }
    s.disrupted.clear();
}

fn reconcile_one(s: &mut State, key: &(String, String), now: u64) {
    let (ns, name) = (key.0.as_str(), key.1.as_str());
    // 这一轮的 Pod
    struct P {
        id: u64,
        phase: Phase,
        index: Option<u64>,
        code: i64,
        ready: bool,
        pod: String,
    }
    let pods: Vec<P> = crate::k8s::owned(s, ns, "Job", name)
        .map(|t| P {
            id: t.id,
            phase: t.phase,
            index: pod_index(t),
            code: exit_code(t),
            ready: t.phase == Phase::Running,
            pod: format!("{}/{}", t.meta.namespace, t.meta.name),
        })
        .collect();
    let live: BTreeSet<u64> = pods.iter().map(|p| p.id).collect();
    let disrupted: BTreeSet<u64> = s.disrupted.clone();
    let mut events: Vec<(&'static str, String)> = Vec::new();
    let j = s.jobs.get_mut(key).unwrap();
    let completions = j.completions;
    let finished = j.condition.is_some();

    // 1. 消失的 Pod（被驱逐、抢占、污点删掉，或者被人删掉）
    let gone: Vec<(u64, Option<u64>)> = j
        .ext
        .known
        .iter()
        .filter(|(id, _)| !live.contains(id))
        .map(|(id, ix)| (*id, *ix))
        .collect();
    for (id, ix) in gone {
        j.ext.known.remove(&id);
        if finished || j.ext.rules.is_empty() {
            // 没有 podFailurePolicy 时被删掉的 Pod 不算失败（再起一个）
            continue;
        }
        let (act, rule) = classify(&j.ext.rules, None, disrupted.contains(&id));
        match act {
            Action::Ignore => {}
            Action::Count | Action::FailIndex | Action::FailJob => {
                j.ext.vanished_failed += 1;
                if let Some(i) = ix {
                    *j.ext.idx_failures.entry(i).or_default() += 1;
                    if act == Action::FailIndex {
                        j.ext.failed_idx.insert(i);
                    }
                }
                if act == Action::FailJob && j.ext.fail_target.is_none() {
                    j.ext.fail_target = Some((
                        "PodFailurePolicy".into(),
                        format!(
                            "Pod {ns} was disrupted matching FailJob rule at index {}",
                            rule.unwrap_or(0)
                        ),
                    ));
                }
            }
        }
    }

    // 2. 新结束的 Pod
    for p in &pods {
        if !p.phase.finished() {
            continue;
        }
        if j.ext.seen.contains_key(&p.id) {
            continue;
        }
        j.ext.known.remove(&p.id);
        if p.phase == Phase::Succeeded {
            j.ext.seen.insert(p.id, Seen::Succeeded);
            if let Some(i) = p.index {
                if !j.ext.failed_idx.contains(&i) {
                    j.ext.done_idx.insert(i);
                }
            }
            continue;
        }
        let (act, rule) = classify(&j.ext.rules, Some(p.code), false);
        if act == Action::Ignore {
            j.ext.seen.insert(p.id, Seen::Ignored);
            continue;
        }
        j.ext.seen.insert(p.id, Seen::Failed);
        if let Some(i) = p.index {
            *j.ext.idx_failures.entry(i).or_default() += 1;
            if act == Action::FailIndex {
                j.ext.failed_idx.insert(i);
            }
            if let Some(lim) = j.ext.per_index {
                if j.ext.idx_failures[&i] > lim {
                    j.ext.failed_idx.insert(i);
                }
            }
        }
        if act == Action::FailJob && j.ext.fail_target.is_none() && !finished {
            j.ext.fail_target = Some((
                "PodFailurePolicy".into(),
                format!(
                    "Container agent for pod {} failed with exit code {} matching FailJob rule at index {}",
                    p.pod,
                    p.code,
                    rule.unwrap_or(0)
                ),
            ));
        }
    }

    // 3. 计数
    let active = pods.iter().filter(|p| !p.phase.finished()).count() as u64;
    j.active = active;
    j.ext.ready = pods.iter().filter(|p| p.ready).count() as u64;
    j.succeeded = if j.ext.indexed {
        j.ext.done_idx.len() as u64
    } else {
        j.ext
            .seen
            .values()
            .filter(|v| **v == Seen::Succeeded)
            .count() as u64
    };
    j.failed =
        j.ext.seen.values().filter(|v| **v == Seen::Failed).count() as u64 + j.ext.vanished_failed;

    // 4. 结束了的 Job：只看 TTL
    if finished {
        if let (Some(ttl), Some(done)) = (j.ext.ttl, j.completion_time) {
            if done + ttl <= now {
                s.jobs.remove(key);
                cascade_delete(s, ns, "Job", name);
                event(
                    s,
                    ns,
                    name,
                    "TTLExpired",
                    &format!("job {ns}/{name} deleted {ttl}s after it finished"),
                );
            }
        }
        return;
    }

    // 5. 暂停 / 恢复
    if j.ext.suspend {
        if !j.ext.cond("Suspended") {
            j.ext
                .set_cond("Suspended", true, "JobSuspended", "Job suspended");
            j.ext.start = None;
            events.push(("Suspended", "Job suspended".into()));
        }
        let has_active = active > 0;
        flush(s, ns, name, events);
        if has_active {
            kill_active(s, key);
            if let Some(j) = s.jobs.get_mut(key) {
                j.active = 0;
                j.ext.ready = 0;
            }
        }
        return;
    }
    if j.ext.conds.iter().any(|c| c.0 == "Suspended" && c.1) {
        j.ext
            .set_cond("Suspended", false, "JobResumed", "Job resumed");
        events.push(("Resumed", "Job resumed".into()));
    }
    if j.ext.start.is_none() {
        j.ext.start = Some(now);
    }

    // 6. 有没有结束
    let mut outcome: Option<(bool, String, String)> = None;
    if let Some((r, m)) = j.ext.fail_target.clone() {
        outcome = Some((false, r, m));
    } else if j
        .ext
        .active_deadline
        .zip(j.ext.start)
        .is_some_and(|(d, st)| st + d <= now)
    {
        outcome = Some((
            false,
            "DeadlineExceeded".into(),
            "Job was active longer than specified deadline".into(),
        ));
    } else if j.ext.indexed {
        let met = j.ext.success.iter().any(|r| match (&r.indexes, r.count) {
            (Some(ix), c) => {
                let n = ix.intersection(&j.ext.done_idx).count() as u64;
                n >= c.unwrap_or(ix.len() as u64)
            }
            (None, Some(c)) => j.ext.done_idx.len() as u64 >= c,
            (None, None) => false,
        });
        let over = j
            .ext
            .max_failed_indexes
            .is_some_and(|m| j.ext.failed_idx.len() as u64 > m);
        let all =
            (0..completions).all(|i| j.ext.done_idx.contains(&i) || j.ext.failed_idx.contains(&i));
        if met {
            outcome = Some((
                true,
                "SuccessPolicy".into(),
                "Matched rules at index 0".into(),
            ));
            if let Some(i) = j
                .ext
                .success
                .iter()
                .position(|r| match (&r.indexes, r.count) {
                    (Some(ix), c) => {
                        ix.intersection(&j.ext.done_idx).count() as u64
                            >= c.unwrap_or(ix.len() as u64)
                    }
                    (None, Some(c)) => j.ext.done_idx.len() as u64 >= c,
                    _ => false,
                })
            {
                outcome = Some((
                    true,
                    "SuccessPolicy".into(),
                    format!("Matched rules at index {i}"),
                ));
            }
        } else if over {
            outcome = Some((
                false,
                "MaxFailedIndexesExceeded".into(),
                "Job has exceeded the specified maximal number of failed indexes".into(),
            ));
        } else if j.ext.per_index.is_none() && j.failed > j.backoff_limit {
            outcome = Some((
                false,
                "BackoffLimitExceeded".into(),
                "Job has reached the specified backoff limit".into(),
            ));
        } else if all {
            outcome = Some(if j.ext.failed_idx.is_empty() {
                (
                    true,
                    "CompletionsReached".into(),
                    "Reached expected number of succeeded pods".into(),
                )
            } else {
                (
                    false,
                    "FailedIndexes".into(),
                    "Job has failed indexes".into(),
                )
            });
        }
    } else if j.succeeded >= completions {
        outcome = Some((
            true,
            "CompletionsReached".into(),
            "Reached expected number of succeeded pods".into(),
        ));
    } else if j.failed > j.backoff_limit {
        outcome = Some((
            false,
            "BackoffLimitExceeded".into(),
            "Job has reached the specified backoff limit".into(),
        ));
    }

    if let Some((ok, reason, msg)) = outcome {
        if ok {
            j.ext.set_cond("SuccessCriteriaMet", true, &reason, &msg);
            j.ext.set_cond("Complete", true, &reason, &msg);
            j.condition = Some("Complete");
        } else {
            j.ext.set_cond("FailureTarget", true, &reason, &msg);
            j.ext.set_cond("Failed", true, &reason, &msg);
            j.condition = Some("Failed");
        }
        j.completion_time = Some(now);
        let summary = format!(
            "job {ns}/{name} {} ({}/{completions} succeeded, {} failed)",
            if ok { "Complete" } else { "Failed" },
            j.succeeded,
            j.failed
        );
        let point: &'static str = match reason.as_str() {
            "CompletionsReached" | "BackoffLimitExceeded" => "job.finish",
            "SuccessPolicy" => "Completed",
            "DeadlineExceeded" => "DeadlineExceeded",
            "PodFailurePolicy" => "PodFailurePolicy",
            "MaxFailedIndexesExceeded" => "MaxFailedIndexesExceeded",
            _ => "FailedIndexes",
        };
        events.push((point, format!("{summary}: {msg}")));
        flush(s, ns, name, events);
        kill_active(s, key);
        if let Some(j) = s.jobs.get_mut(key) {
            j.active = 0;
            j.ext.ready = 0;
        }
        return;
    }

    // 7. 起新的 Pod
    let job = j.clone();
    flush(s, ns, name, events);
    let mut want: Vec<Option<u64>> = Vec::new();
    if job.ext.indexed {
        let running: BTreeSet<u64> = pods
            .iter()
            .filter(|p| !p.phase.finished())
            .filter_map(|p| p.index)
            .collect();
        let room = job.parallelism.saturating_sub(active);
        want.extend(
            (0..completions)
                .filter(|i| {
                    !job.ext.done_idx.contains(i)
                        && !job.ext.failed_idx.contains(i)
                        && !running.contains(i)
                })
                .take(room as usize)
                .map(Some),
        );
    } else {
        let n = job
            .parallelism
            .min(completions.saturating_sub(job.succeeded))
            .saturating_sub(active);
        want.extend((0..n).map(|_| None));
    }
    for ix in want {
        let seq = {
            let j = s.jobs.get_mut(key).unwrap();
            j.seq += 1;
            j.seq
        };
        if let Some(id) = spawn(s, &job, ns, seq, ix) {
            s.jobs.get_mut(key).unwrap().ext.known.insert(id, ix);
        }
    }
    // 还在跑的 Pod 都记下（控制面重启后接手的、上一版控制器起的）
    let j = s.jobs.get_mut(key).unwrap();
    for p in pods.iter().filter(|p| !p.phase.finished()) {
        j.ext.known.entry(p.id).or_insert(p.index);
    }
}

fn flush(s: &mut State, ns: &str, name: &str, events: Vec<(&'static str, String)>) {
    for (point, msg) in events {
        event(s, ns, name, point, &msg);
    }
}

/// `kubectl get jobs` 的 STATUS 列（kubectl 1.30 起的写法）
pub fn status_word(j: &Job) -> &'static str {
    if j.ext.cond("Complete") {
        "Complete"
    } else if j.ext.cond("Failed") {
        "Failed"
    } else if j.ext.cond("FailureTarget") {
        "FailureTarget"
    } else if j.ext.cond("SuccessCriteriaMet") {
        "SuccessCriteriaMet"
    } else if j.ext.suspend {
        "Suspended"
    } else {
        "Running"
    }
}

/// DURATION 列
pub fn duration(j: &Job) -> String {
    let Some(st) = j.ext.start else {
        return "".into();
    };
    let end = j.completion_time.unwrap_or_else(unix_now);
    let d = end.saturating_sub(st);
    if d < 120 {
        format!("{d}s")
    } else if d < 7200 {
        format!("{}m", d / 60)
    } else {
        format!("{}h", d / 3600)
    }
}

/// Job 的选择器（k8s 用 controller-uid；这里按 job-name 选，和 Pod 上的标签一致）
pub fn selector_json(j: &Job) -> String {
    Obj::new()
        .raw(
            "matchLabels",
            &labels_json(&[("batch.kubernetes.io/job-name".into(), j.meta.name.clone())]),
        )
        .finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index_ranges() {
        let s = parse_indexes("0,2-4,7", 10).unwrap();
        assert_eq!(format_indexes(&s), "0,2-4,7");
        assert!(parse_indexes("3-1", 10).is_err());
        assert!(parse_indexes("10", 10).is_err());
        assert_eq!(format_indexes(&BTreeSet::new()), "");
    }

    #[test]
    fn validation() {
        let p = |s: &str| JobExt::parse(&Json::parse(s).unwrap(), true, 3);
        assert!(
            p(r#"{"completionMode":"Indexed","backoffLimitPerIndex":1,"maxFailedIndexes":2}"#)
                .is_ok()
        );
        assert!(p(r#"{"backoffLimitPerIndex":1}"#).is_err());
        assert!(p(r#"{"completionMode":"Indexed","maxFailedIndexes":1}"#).is_err());
        assert!(p(r#"{"podFailurePolicy":{"rules":[{"action":"FailIndex","onExitCodes":{"operator":"In","values":[1]}}]}}"#).is_err());
        assert!(p(r#"{"podFailurePolicy":{"rules":[{"action":"FailJob","onExitCodes":{"operator":"In","values":[0]}}]}}"#).is_err());
        assert!(p(r#"{"podFailurePolicy":{"rules":[{"action":"Ignore"}]}}"#).is_err());
        assert!(p(r#"{"successPolicy":{"rules":[{"succeededCount":1}]}}"#).is_err());
        assert!(JobExt::parse(
            &Json::parse(r#"{"completionMode":"Indexed"}"#).unwrap(),
            false,
            1
        )
        .is_err());
        let x = p(r#"{"completionMode":"Indexed","successPolicy":{"rules":[{"succeededIndexes":"0-1","succeededCount":1}]}}"#).unwrap();
        assert_eq!(x.success.len(), 1);
    }

    #[test]
    fn classify_rules() {
        let x = JobExt::parse(
            &Json::parse(
                r#"{"podFailurePolicy":{"rules":[
              {"action":"Ignore","onPodConditions":[{"type":"DisruptionTarget"}]},
              {"action":"FailJob","onExitCodes":{"operator":"In","values":[42]}},
              {"action":"Count","onExitCodes":{"operator":"NotIn","values":[1]}}]}}"#,
            )
            .unwrap(),
            true,
            1,
        )
        .unwrap();
        assert_eq!(classify(&x.rules, None, true).0, Action::Ignore);
        assert_eq!(
            classify(&x.rules, Some(42), false),
            (Action::FailJob, Some(1))
        );
        assert_eq!(classify(&x.rules, Some(1), false), (Action::Count, None));
        assert_eq!(classify(&x.rules, Some(2), false), (Action::Count, Some(2)));
        // 持久化来回
        let back = JobExt::restore(&Json::parse(&x.persist_json(&x.spec_json())).unwrap(), 1);
        assert_eq!(back.rules, x.rules);
    }
}
