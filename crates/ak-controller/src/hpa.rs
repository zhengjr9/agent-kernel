//! HorizontalPodAutoscaler（`autoscaling/v2`）：按指标自动调目标的副本数。
//!
//! 对象存在 `State::custom` 里（`extres.rs` 的内置扩展资源），所以 API、表格、server-side apply、
//! dryRun、持久化和高可用复制都和自定义资源一样。这里是校验（默认值照 autoscaling/v2 的
//! `SetDefaults`）和控制器。
//!
//! 控制器（主副本上一个线程，每 `sync` 秒一轮，默认 15 秒，`akd --hpa-sync-period`）照
//! kube-controller-manager 的 `podautoscaler` 写：
//! - 目标：`scaleTargetRef` 指的对象的 `scale` 子资源（Deployment、StatefulSet、ReplicaSet，以及带 scale
//!   子资源的自定义资源），经内部 API 读写（和真的控制器一样过 RBAC 之外的全部准入、webhook 和复制）。
//!   Pod 按 Scale 的 `status.selector` 选。目标的副本数是 0 时不调（`ScalingDisabled`）。
//! - 指标：`Resource`（cpu 的 `Utilization` / `AverageValue`，用量来自 `metrics.rs`；memory 节点不报，
//!   算不出来）、`ContainerResource`（Pod 只有一个容器，和 Resource 一样）、`Pods`（`metrics.rs` 的自定义指标
//!   `requests_per_second`、`fuel_per_second`，`AverageValue`）。`Object` 和 `External` 没有指标来源，
//!   条件里写明。几个指标各算一个建议值，取最大的；有指标算不出来时，只在别的指标要扩容时照扩
//!   （和 k8s 一样不因为缺指标缩容）。
//! - 副本数算法（`replica_calculator.go`）：比值 = 当前值 / 目标值，在容差（0.1）以内不变；没就绪的
//!   （Pending）Pod 和缺指标的 Pod 在扩容时按 0 算，缩容时缺指标的按目标值算，算完方向反了就不变。
//!   Utilization 要每个 Pod 都写了 `requests.cpu`，否则报 `missing request for cpu`。
//! - 行为（`behavior`）：`stabilizationWindowSeconds`（扩容默认 0、缩容默认 300）内取建议值的
//!   最小 / 最大，`policies`（Pods / Percent，`periodSeconds` 内已经扩缩的副本算在里面）按 `selectPolicy`
//!   （Max / Min / Disabled）限制速度；没写 behavior 时扩容一次最多到 max(2 × 当前, 4)，缩容按 300 秒稳定窗口。
//!   结果夹在 `minReplicas`（默认 1）和 `maxReplicas` 之间。
//! - 状态：`currentReplicas`、`desiredReplicas`、`currentMetrics`、`lastScaleTime`、`observedGeneration`、
//!   条件 `AbleToScale`、`ScalingActive`、`ScalingLimited`；调整时记 `SuccessfulRescale` 事件，读不到指标时记
//!   `FailedGetResourceMetric` / `FailedGetPodsMetric` 这类事件。
//! - 建议值和扩缩的记录只在主副本内存里（和 k8s 一样），换主副本后稳定窗口从头算。
use crate::json::{self, Json, Obj};
use crate::state::{Phase, State};
use crate::Shared;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const CRD: &str = "horizontalpodautoscalers.autoscaling";
/// 这些原因的事件是 Warning
pub const WARNING_REASONS: &[&str] = &[
    "FailedGetScale",
    "FailedRescale",
    "SelectorRequired",
    "FailedGetResourceMetric",
    "FailedGetContainerResourceMetric",
    "FailedGetPodsMetric",
    "FailedGetObjectMetric",
    "FailedGetExternalMetric",
    "InvalidMetricSourceType",
];
const TOLERANCE: f64 = 0.1;
/// 没写 behavior 时缩容的稳定窗口
const DOWNSCALE_WINDOW: u64 = 300;

static SYNC: Mutex<Duration> = Mutex::new(Duration::from_secs(15));

/// `akd --hpa-sync-period`
pub fn set_sync_period(d: Duration) {
    *SYNC.lock().unwrap() = d;
}

fn sync_period() -> Duration {
    *SYNC.lock().unwrap()
}

// ------------------------------------------------------------------ 数量

/// Kubernetes 的数量（`500m`、`2`、`1.5k`、`64Mi`）→ 浮点数
pub fn parse_qty(q: &str) -> Result<f64, String> {
    let q = q.trim();
    let bad = || {
        format!("quantities must match the regular expression '^([+-]?[0-9.]+)([eEinumkKMGTP]*[-+]?[0-9]*)$': {q:?}")
    };
    let split = q
        .find(|c: char| !(c.is_ascii_digit() || c == '.' || c == '+' || c == '-'))
        .unwrap_or(q.len());
    let (num, suf) = q.split_at(split);
    let n: f64 = num.parse().map_err(|_| bad())?;
    let mul = match suf {
        "" => 1.0,
        "n" => 1e-9,
        "u" => 1e-6,
        "m" => 1e-3,
        "k" => 1e3,
        "M" => 1e6,
        "G" => 1e9,
        "T" => 1e12,
        "P" => 1e15,
        "Ki" => 1024.0,
        "Mi" => 1024.0 * 1024.0,
        "Gi" => 1024.0 * 1024.0 * 1024.0,
        "Ti" => 1024f64.powi(4),
        "Pi" => 1024f64.powi(5),
        _ => return Err(bad()),
    };
    Ok(n * mul)
}

// ------------------------------------------------------------------ 校验和默认值

fn default_rules(up: bool) -> Json {
    let j = if up {
        r#"{"stabilizationWindowSeconds":0,"selectPolicy":"Max","policies":[{"type":"Pods","value":4,"periodSeconds":15},{"type":"Percent","value":100,"periodSeconds":15}]}"#
    } else {
        r#"{"stabilizationWindowSeconds":300,"selectPolicy":"Max","policies":[{"type":"Percent","value":100,"periodSeconds":15}]}"#
    };
    Json::parse(j).expect("default rules")
}

fn fill_rules(r: &mut Json, up: bool) {
    let d = default_rules(up);
    if !matches!(r, Json::Obj(_)) {
        *r = d;
        return;
    }
    for k in ["stabilizationWindowSeconds", "selectPolicy", "policies"] {
        if r.get(k).is_none_or(|v| *v == Json::Null) {
            r.set(k, d.get(k).cloned().unwrap_or(Json::Null));
        }
    }
}

fn target_errs(t: Option<&Json>, path: &str, utilization_ok: bool, errs: &mut Vec<String>) {
    let Some(t) = t else {
        errs.push(format!(
            "{path}: Required value: must specify a metric target"
        ));
        return;
    };
    let ty = t.get("type").and_then(Json::str).unwrap_or("");
    let has = |k: &str| t.get(k).is_some_and(|v| *v != Json::Null);
    match ty {
        "Utilization" if !utilization_ok => errs.push(format!(
            "{path}.type: Invalid value: \"Utilization\": must be either Value or AverageValue"
        )),
        "Utilization" => match t.get("averageUtilization").and_then(Json::i64) {
            Some(u) if u > 0 => {}
            Some(_) => errs.push(format!(
                "{path}.averageUtilization: Invalid value: must be greater than 0"
            )),
            None => errs.push(format!(
                "{path}.averageUtilization: Required value: must set averageUtilization when metric target type is Utilization"
            )),
        },
        "AverageValue" if !has("averageValue") => errs.push(format!(
            "{path}.averageValue: Required value: must set averageValue when metric target type is AverageValue"
        )),
        "Value" if !has("value") => errs.push(format!(
            "{path}.value: Required value: must set value when metric target type is Value"
        )),
        "AverageValue" | "Value" => {}
        "" => errs.push(format!("{path}.type: Required value: must specify a metric target type")),
        o => errs.push(format!(
            "{path}.type: Unsupported value: {o:?}: supported values: \"AverageValue\", \"Utilization\", \"Value\""
        )),
    }
    for k in ["averageValue", "value"] {
        if let Some(q) = t.get(k).and_then(Json::str) {
            match parse_qty(q) {
                Ok(v) if v > 0.0 => {}
                Ok(_) => errs.push(format!(
                    "{path}.{k}: Invalid value: {q:?}: must be positive"
                )),
                Err(e) => errs.push(format!("{path}.{k}: Invalid value: {q:?}: {e}")),
            }
        }
    }
}

/// extres 的校验：填 autoscaling/v2 的默认值，检查必填字段。
pub fn check(j: &mut Json) -> Result<(), Vec<String>> {
    let mut errs = Vec::new();
    if j.get("spec").is_none() {
        return Err(vec!["spec: Required value".into()]);
    }
    let spec = j.get_mut("spec").unwrap();
    if spec.get("minReplicas").is_none_or(|v| *v == Json::Null) {
        spec.set("minReplicas", Json::Num(1.0));
    }
    let empty = spec
        .get("metrics")
        .and_then(Json::arr)
        .is_none_or(|a| a.is_empty());
    if empty {
        spec.set(
            "metrics",
            Json::parse(r#"[{"type":"Resource","resource":{"name":"cpu","target":{"type":"Utilization","averageUtilization":80}}}]"#)
                .expect("default metric"),
        );
    }
    if let Some(b) = spec.get_mut("behavior").filter(|b| **b != Json::Null) {
        for (k, up) in [("scaleUp", true), ("scaleDown", false)] {
            let mut r = b.get(k).cloned().unwrap_or(Json::Null);
            fill_rules(&mut r, up);
            b.set(k, r);
        }
    }
    let spec = j.get("spec").unwrap();
    let min = spec.get("minReplicas").and_then(Json::i64).unwrap_or(1);
    match spec.get("maxReplicas").and_then(Json::i64) {
        None => errs.push("spec.maxReplicas: Required value".into()),
        Some(m) if m < 1 => {
            errs.push("spec.maxReplicas: Invalid value: must be greater than or equal to 1".into())
        }
        Some(m) if m < min => errs.push(format!(
            "spec.maxReplicas: Invalid value: {m}: must be greater than or equal to `minReplicas`"
        )),
        _ => {}
    }
    if min < 1 {
        errs.push(format!(
            "spec.minReplicas: Invalid value: {min}: must be greater than or equal to 1"
        ));
    }
    for k in ["kind", "name"] {
        if spec
            .at(&["scaleTargetRef", k])
            .and_then(Json::str)
            .is_none_or(str::is_empty)
        {
            errs.push(format!("spec.scaleTargetRef.{k}: Required value"));
        }
    }
    for (i, m) in spec
        .get("metrics")
        .and_then(Json::arr)
        .unwrap_or_default()
        .iter()
        .enumerate()
    {
        let p = format!("spec.metrics[{i}]");
        let ty = m.get("type").and_then(Json::str).unwrap_or("");
        let (field, util) = match ty {
            "Resource" => ("resource", true),
            "ContainerResource" => ("containerResource", true),
            "Pods" => ("pods", false),
            "Object" => ("object", false),
            "External" => ("external", false),
            "" => {
                errs.push(format!("{p}.type: Required value"));
                continue;
            }
            o => {
                errs.push(format!("{p}.type: Unsupported value: {o:?}: supported values: \"ContainerResource\", \"External\", \"Object\", \"Pods\", \"Resource\""));
                continue;
            }
        };
        let Some(src) = m.get(field).filter(|v| **v != Json::Null) else {
            errs.push(format!(
                "{p}.{field}: Required value: must populate information for the given metric source"
            ));
            continue;
        };
        if util {
            if src
                .get("name")
                .and_then(Json::str)
                .is_none_or(str::is_empty)
            {
                errs.push(format!("{p}.{field}.name: Required value"));
            }
            if ty == "ContainerResource"
                && src
                    .get("container")
                    .and_then(Json::str)
                    .is_none_or(str::is_empty)
            {
                errs.push(format!("{p}.{field}.container: Required value"));
            }
        } else if src
            .at(&["metric", "name"])
            .and_then(Json::str)
            .is_none_or(str::is_empty)
        {
            errs.push(format!("{p}.{field}.metric.name: Required value"));
        }
        if ty == "Object"
            && src
                .at(&["describedObject", "name"])
                .and_then(Json::str)
                .is_none_or(str::is_empty)
        {
            errs.push(format!("{p}.object.describedObject.name: Required value"));
        }
        target_errs(
            src.get("target"),
            &format!("{p}.{field}.target"),
            util,
            &mut errs,
        );
        if ty == "Pods"
            && src.at(&["target", "type"]).and_then(Json::str) != Some("AverageValue")
            && src.get("target").is_some()
        {
            errs.push(format!(
                "{p}.pods.target.type: Unsupported value: must be AverageValue for Pods metrics"
            ));
        }
    }
    if let Some(b) = spec.get("behavior").filter(|b| **b != Json::Null) {
        for k in ["scaleUp", "scaleDown"] {
            let r = b.get(k).unwrap_or(&Json::Null);
            let p = format!("spec.behavior.{k}");
            if let Some(w) = r.get("stabilizationWindowSeconds").and_then(Json::i64) {
                if !(0..=3600).contains(&w) {
                    errs.push(format!("{p}.stabilizationWindowSeconds: Invalid value: {w}: must be less than or equal to 3600"));
                }
            }
            match r.get("selectPolicy").and_then(Json::str) {
                Some("Max" | "Min" | "Disabled") | None => {}
                Some(o) => errs.push(format!("{p}.selectPolicy: Unsupported value: {o:?}: supported values: \"Disabled\", \"Max\", \"Min\"")),
            }
            let pols = r.get("policies").and_then(Json::arr).unwrap_or_default();
            if pols.is_empty() && r.get("selectPolicy").and_then(Json::str) != Some("Disabled") {
                errs.push(format!(
                    "{p}.policies: Required value: must specify at least one Policy"
                ));
            }
            for (i, pol) in pols.iter().enumerate() {
                let pp = format!("{p}.policies[{i}]");
                if !matches!(
                    pol.get("type").and_then(Json::str),
                    Some("Pods" | "Percent")
                ) {
                    errs.push(format!(
                        "{pp}.type: Unsupported value: supported values: \"Percent\", \"Pods\""
                    ));
                }
                if pol.get("value").and_then(Json::i64).is_none_or(|v| v <= 0) {
                    errs.push(format!(
                        "{pp}.value: Invalid value: must be greater than zero"
                    ));
                }
                match pol.get("periodSeconds").and_then(Json::i64) {
                    Some(1..=1800) => {}
                    _ => errs.push(format!("{pp}.periodSeconds: Invalid value: must be greater than zero and less than or equal to 1800")),
                }
            }
        }
    }
    errs.is_empty().then_some(()).ok_or(errs)
}

// ------------------------------------------------------------------ 副本数算法

/// 一个 Pod 在算法里的样子
#[derive(Debug, Clone)]
pub struct PodSample {
    pub name: String,
    /// Running
    pub ready: bool,
    /// 指标值（cpu 是毫核；自定义指标是它本身的值）；None 是缺指标
    pub value: Option<f64>,
    /// requests.cpu（毫核），Utilization 用
    pub request: f64,
}

/// 资源利用率：返回 (建议副本数, 当前利用率百分比, 平均值)；
/// `target` 是 Utilization 时的百分比，`avg_target` 是 AverageValue 时每个 Pod 的目标值。
pub fn replicas_for(
    current: i64,
    pods: &[PodSample],
    target_util: Option<f64>,
    avg_target: Option<f64>,
) -> Result<(i64, Option<i64>, f64), String> {
    let ready: Vec<&PodSample> = pods.iter().filter(|p| p.ready).collect();
    let with: Vec<&PodSample> = ready
        .iter()
        .copied()
        .filter(|p| p.value.is_some())
        .collect();
    let missing: Vec<&PodSample> = ready
        .iter()
        .copied()
        .filter(|p| p.value.is_none())
        .collect();
    let unready: Vec<&PodSample> = pods.iter().filter(|p| !p.ready).collect();
    if with.is_empty() {
        return Err("did not receive metrics for targeted pods (pods might be unready)".into());
    }
    if target_util.is_some() {
        if let Some(p) = pods.iter().find(|p| p.request <= 0.0) {
            return Err(format!(
                "missing request for cpu in container {} of Pod {}",
                "agent", p.name
            ));
        }
    }
    // 比值
    let ratio = |vals: &[(f64, f64)]| -> (f64, f64) {
        let sum: f64 = vals.iter().map(|x| x.0).sum();
        match target_util {
            Some(t) => {
                let req: f64 = vals.iter().map(|x| x.1).sum();
                let util = sum * 100.0 / req;
                (util / t, util)
            }
            None => {
                let avg = sum / vals.len() as f64;
                (avg / avg_target.unwrap_or(1.0), avg)
            }
        }
    };
    let base: Vec<(f64, f64)> = with.iter().map(|p| (p.value.unwrap(), p.request)).collect();
    let (r0, util0) = ratio(&base);
    let avg0 = base.iter().map(|x| x.0).sum::<f64>() / base.len() as f64;
    let util_i = target_util.map(|_| util0.round() as i64);
    let up_unready = !unready.is_empty() && r0 > 1.0;
    if !up_unready && missing.is_empty() {
        if (1.0 - r0).abs() <= TOLERANCE {
            return Ok((current, util_i, avg0));
        }
        return Ok(((r0 * with.len() as f64).ceil() as i64, util_i, avg0));
    }
    let mut vals = base.clone();
    for p in &missing {
        if r0 < 1.0 {
            // 缩容时缺指标的按目标值（至少 100%）算
            let v = match target_util {
                Some(t) => p.request * t.max(100.0) / 100.0,
                None => avg_target.unwrap_or(0.0),
            };
            vals.push((v, p.request));
        } else if r0 > 1.0 {
            vals.push((0.0, p.request));
        }
    }
    if up_unready {
        for p in &unready {
            vals.push((0.0, p.request.max(1.0)));
        }
    }
    let (r1, _) = ratio(&vals);
    if (1.0 - r1).abs() <= TOLERANCE || (r0 < 1.0 && r1 > 1.0) || (r0 > 1.0 && r1 < 1.0) {
        return Ok((current, util_i, avg0));
    }
    let n = (r1 * vals.len() as f64).ceil() as i64;
    if (r1 < 1.0 && n > current) || (r1 > 1.0 && n < current) {
        return Ok((current, util_i, avg0));
    }
    Ok((n, util_i, avg0))
}

// ------------------------------------------------------------------ 行为

#[derive(Debug, Clone)]
struct Policy {
    pods: bool,
    value: i64,
    period: u64,
}

#[derive(Debug, Clone)]
struct Rules {
    window: u64,
    /// Max / Min / Disabled
    select: String,
    policies: Vec<Policy>,
}

fn rules(j: Option<&Json>, up: bool) -> Rules {
    let mut r = j.cloned().unwrap_or(Json::Null);
    fill_rules(&mut r, up);
    Rules {
        window: r
            .get("stabilizationWindowSeconds")
            .and_then(Json::u64)
            .unwrap_or(0),
        select: r
            .get("selectPolicy")
            .and_then(Json::str)
            .unwrap_or("Max")
            .to_string(),
        policies: r
            .get("policies")
            .and_then(Json::arr)
            .unwrap_or_default()
            .iter()
            .map(|p| Policy {
                pods: p.get("type").and_then(Json::str) == Some("Pods"),
                value: p.get("value").and_then(Json::i64).unwrap_or(0),
                period: p.get("periodSeconds").and_then(Json::u64).unwrap_or(15),
            })
            .collect(),
    }
}

/// 控制器在内存里记的历史
#[derive(Default, Debug, Clone)]
pub struct History {
    /// (时间, 建议值)
    recs: Vec<(Instant, i64)>,
    /// (时间, 变化量：正是扩容，负是缩容)
    events: Vec<(Instant, i64)>,
}

fn changed_in(events: &[(Instant, i64)], period: u64, now: Instant, up: bool) -> i64 {
    events
        .iter()
        .filter(|(t, _)| now.duration_since(*t) < Duration::from_secs(period))
        .map(|(_, d)| *d)
        .filter(|d| if up { *d > 0 } else { *d < 0 })
        .map(i64::abs)
        .sum()
}

/// 稳定窗口和速度限制之后的副本数，以及 ScalingLimited 的 (原因, 消息)。
fn normalize(
    h: &mut History,
    behavior: Option<&Json>,
    current: i64,
    desired: i64,
    min: i64,
    max: i64,
    now: Instant,
) -> (i64, Option<(&'static str, String)>) {
    let has_behavior = behavior.is_some_and(|b| *b != Json::Null);
    let (up, down) = if has_behavior {
        (
            rules(behavior.and_then(|b| b.get("scaleUp")), true),
            rules(behavior.and_then(|b| b.get("scaleDown")), false),
        )
    } else {
        let mut d = rules(None, false);
        d.window = DOWNSCALE_WINDOW;
        (rules(None, true), d)
    };
    // 稳定窗口
    let keep = up.window.max(down.window);
    h.recs
        .retain(|(t, _)| now.duration_since(*t) <= Duration::from_secs(keep.max(1)));
    let mut up_rec = desired;
    let mut down_rec = desired;
    for (t, r) in &h.recs {
        if now.duration_since(*t) <= Duration::from_secs(up.window) && up.window > 0 {
            up_rec = up_rec.min(*r);
        }
        if now.duration_since(*t) <= Duration::from_secs(down.window) && down.window > 0 {
            down_rec = down_rec.max(*r);
        }
    }
    h.recs.push((now, desired));
    let mut rec = current;
    if rec < up_rec {
        rec = up_rec;
    }
    if rec > down_rec {
        rec = down_rec;
    }
    let mut limited = None;
    let out = if !has_behavior {
        // 没有 behavior：老算法，扩容最多到 max(2 × 当前, 4)
        let up_limit = (current * 2).max(4);
        let mut hi = max;
        let mut lo = min;
        if hi > up_limit {
            hi = up_limit;
        }
        if lo < 1 {
            lo = 1;
        }
        if rec > hi {
            limited = Some((
                if hi == max {
                    "TooManyReplicas"
                } else {
                    "ScaleUpLimit"
                },
                if hi == max {
                    "the desired replica count is more than the maximum replica count".to_string()
                } else {
                    "the desired replica count is increasing faster than the maximum scale rate"
                        .to_string()
                },
            ));
            hi
        } else if rec < lo {
            limited = Some((
                "TooFewReplicas",
                "the desired replica count is less than the minimum replica count".to_string(),
            ));
            lo
        } else {
            rec
        }
    } else if rec > current {
        let lim = if up.select == "Disabled" {
            current
        } else {
            let mut r: Option<i64> = None;
            for p in &up.policies {
                let start = current - changed_in(&h.events, p.period, now, true)
                    + changed_in(&h.events, p.period, now, false);
                let prop = if p.pods {
                    start + p.value
                } else {
                    (start as f64 * (1.0 + p.value as f64 / 100.0)).ceil() as i64
                };
                r = Some(match r {
                    None => prop,
                    Some(x) if up.select == "Min" => x.min(prop),
                    Some(x) => x.max(prop),
                });
            }
            r.unwrap_or(current).max(current)
        };
        let (hi, why) = if max > lim {
            (
                lim,
                (
                    "ScaleUpLimit",
                    "the desired replica count is increasing faster than the maximum scale rate",
                ),
            )
        } else {
            (
                max,
                (
                    "TooManyReplicas",
                    "the desired replica count is more than the maximum replica count",
                ),
            )
        };
        if rec > hi {
            limited = Some((why.0, why.1.to_string()));
            hi
        } else {
            rec
        }
    } else if rec < current {
        let lim = if down.select == "Disabled" {
            current
        } else {
            let mut r: Option<i64> = None;
            for p in &down.policies {
                let start = current - changed_in(&h.events, p.period, now, true)
                    + changed_in(&h.events, p.period, now, false);
                let prop = if p.pods {
                    start - p.value
                } else {
                    (start as f64 * (1.0 - p.value as f64 / 100.0)) as i64
                };
                r = Some(match r {
                    None => prop,
                    // Max 选允许变化最大的（最小的副本数），Min 反过来
                    Some(x) if down.select == "Min" => x.max(prop),
                    Some(x) => x.min(prop),
                });
            }
            r.unwrap_or(current).min(current)
        };
        let (lo, why) = if min < lim {
            (
                lim,
                (
                    "ScaleDownLimit",
                    "the desired replica count is decreasing faster than the maximum scale rate",
                ),
            )
        } else {
            (
                min,
                (
                    "TooFewReplicas",
                    "the desired replica count is less than the minimum replica count",
                ),
            )
        };
        if rec < lo {
            limited = Some((why.0, why.1.to_string()));
            lo
        } else {
            rec
        }
    } else {
        rec
    };
    // 不管怎么算都夹在 min / max 之间
    let out = out.clamp(min.max(1), max.max(1));
    (out, limited)
}

// ------------------------------------------------------------------ 控制器

static HISTORY: Mutex<Option<HashMap<(String, String), History>>> = Mutex::new(None);

fn hpa_user() -> crate::auth::User {
    crate::auth::User {
        name: "system:serviceaccount:kube-system:horizontal-pod-autoscaler".into(),
        groups: vec!["system:masters".into(), "system:authenticated".into()],
    }
}

fn api(st: &Shared, method: &str, path: &str, body: &str) -> (u16, String) {
    let mut query = HashMap::new();
    if method != "GET" {
        query.insert(
            "fieldManager".to_string(),
            "horizontal-pod-autoscaler".to_string(),
        );
    }
    let req = crate::api::Req {
        method: method.into(),
        path: path.into(),
        query,
        body: body.into(),
        raw: body.as_bytes().to_vec(),
        ctype: if method == "PATCH" {
            "application/merge-patch+json".into()
        } else {
            "application/json".into()
        },
        target: path.into(),
        ..Default::default()
    };
    crate::api::call_as(st, hpa_user(), req)
}

/// scaleTargetRef → scale 子资源的路径
fn scale_path(s: &State, ns: &str, r: &Json) -> Result<String, String> {
    let kind = r.get("kind").and_then(Json::str).unwrap_or("");
    let name = r.get("name").and_then(Json::str).unwrap_or("");
    let av = r.get("apiVersion").and_then(Json::str).unwrap_or("");
    let builtin = match kind {
        "Deployment" | "StatefulSet" | "ReplicaSet" => {
            Some(format!("{}s", kind.to_ascii_lowercase()))
        }
        _ => None,
    };
    if let Some(plural) = builtin {
        if !(av.is_empty() || av.starts_with("apps/") || av == "extensions/v1beta1") {
            return Err(format!(
                "the server could not find the requested resource ({av} {kind})"
            ));
        }
        return Ok(format!(
            "/apis/apps/v1/namespaces/{ns}/{plural}/{name}/scale"
        ));
    }
    let group = av.split_once('/').map(|x| x.0).unwrap_or("");
    let crd = s
        .crds
        .values()
        .find(|c| c.kind == kind && (group.is_empty() || c.group == group))
        .ok_or_else(|| format!("no matches for kind {kind:?} in group {group:?}"))?;
    let ver = av
        .split_once('/')
        .map(|x| x.1.to_string())
        .unwrap_or_else(|| crd.versions[0].name.clone());
    let v = crd
        .version(&ver)
        .ok_or_else(|| format!("version {ver} of {kind} is not served"))?;
    if v.scale.is_none() {
        return Err(format!("{kind} has no scale subresource"));
    }
    Ok(if crd.namespaced {
        format!(
            "/apis/{}/{ver}/namespaces/{ns}/{}/{name}/scale",
            crd.group, crd.plural
        )
    } else {
        format!("/apis/{}/{ver}/{}/{name}/scale", crd.group, crd.plural)
    })
}

/// Status 回答里的 message（不是 Status 时原样）
fn msg_of(body: &str) -> String {
    Json::parse(body)
        .ok()
        .and_then(|j| j.get("message").and_then(Json::str).map(String::from))
        .unwrap_or_else(|| body.to_string())
}

fn cond(ty: &str, status: bool, reason: &str, msg: &str, now: &str) -> String {
    Obj::new()
        .s("type", ty)
        .s("status", if status { "True" } else { "False" })
        .s("lastTransitionTime", now)
        .s("reason", reason)
        .s("message", msg)
        .finish()
}

/// 一个指标算出来的东西
struct MetricResult {
    replicas: Option<i64>,
    /// status.currentMetrics 的一项
    current: Option<String>,
    /// 算不出来时 (事件原因, 消息)
    error: Option<(&'static str, String)>,
}

fn eval_metric(
    m: &Json,
    current: i64,
    samples: &[(crate::state::Task, Option<crate::metrics::Usage>)],
) -> MetricResult {
    let ty = m.get("type").and_then(Json::str).unwrap_or("");
    let fail = |r: &'static str, msg: String| MetricResult {
        replicas: None,
        current: None,
        error: Some((r, msg)),
    };
    match ty {
        "Resource" | "ContainerResource" => {
            let src = m
                .get(if ty == "Resource" {
                    "resource"
                } else {
                    "containerResource"
                })
                .unwrap_or(&Json::Null);
            let name = src.get("name").and_then(Json::str).unwrap_or("");
            let reason = if ty == "Resource" {
                "FailedGetResourceMetric"
            } else {
                "FailedGetContainerResourceMetric"
            };
            if name != "cpu" {
                return fail(
                    reason,
                    format!("failed to get {name} utilization: unable to get metrics for resource {name}: nodes do not report per-pod {name} usage"),
                );
            }
            let t = src.get("target").unwrap_or(&Json::Null);
            let util = (t.get("type").and_then(Json::str) == Some("Utilization"))
                .then(|| t.get("averageUtilization").and_then(Json::f64))
                .flatten();
            let avg = t
                .get("averageValue")
                .and_then(Json::str)
                .and_then(|q| parse_qty(q).ok())
                .map(|v| v * 1000.0);
            let pods: Vec<PodSample> = samples
                .iter()
                .map(|(t, u)| PodSample {
                    name: t.meta.name.clone(),
                    ready: t.phase == Phase::Running,
                    value: u.map(|u| u.cpu_nano as f64 / 1e6),
                    request: t.spec.resources.cpu_req as f64,
                })
                .collect();
            match replicas_for(current, &pods, util, if util.is_some() { None } else { avg }) {
                Ok((n, u, a)) => {
                    let mut cur = Obj::new().s("averageValue", &crate::resources::format_cpu(a.round() as u64));
                    if let Some(u) = u {
                        cur = cur.n("averageUtilization", u.max(0) as u64);
                    }
                    let body = Obj::new()
                        .s("name", name)
                        .raw("current", &cur.finish());
                    let body = if ty == "ContainerResource" {
                        body.s("container", src.get("container").and_then(Json::str).unwrap_or(""))
                    } else {
                        body
                    };
                    MetricResult {
                        replicas: Some(n),
                        current: Some(
                            Obj::new()
                                .s("type", ty)
                                .raw(
                                    if ty == "Resource" { "resource" } else { "containerResource" },
                                    &body.finish(),
                                )
                                .finish(),
                        ),
                        error: None,
                    }
                }
                Err(e) => fail(
                    reason,
                    format!("failed to get cpu utilization: {e}"),
                ),
            }
        }
        "Pods" => {
            let src = m.get("pods").unwrap_or(&Json::Null);
            let name = src.at(&["metric", "name"]).and_then(Json::str).unwrap_or("");
            if !crate::metrics::CUSTOM_METRICS.contains(&name) {
                return fail(
                    "FailedGetPodsMetric",
                    format!("unable to get metric {name}: no custom metric {name} for pods (served: {})", crate::metrics::CUSTOM_METRICS.join(", ")),
                );
            }
            let target = src
                .at(&["target", "averageValue"])
                .and_then(Json::str)
                .and_then(|q| parse_qty(q).ok())
                .unwrap_or(1.0);
            let pods: Vec<PodSample> = samples
                .iter()
                .map(|(t, u)| PodSample {
                    name: t.meta.name.clone(),
                    ready: t.phase == Phase::Running,
                    value: u.and_then(|u| crate::metrics::custom_value(&u, name)),
                    request: 1.0,
                })
                .collect();
            match replicas_for(current, &pods, None, Some(target)) {
                Ok((n, _, a)) => MetricResult {
                    replicas: Some(n),
                    current: Some(
                        Obj::new()
                            .s("type", "Pods")
                            .raw(
                                "pods",
                                &Obj::new()
                                    .raw("metric", &Obj::new().s("name", name).finish())
                                    .raw(
                                        "current",
                                        &Obj::new().s("averageValue", &crate::metrics::qty(a)).finish(),
                                    )
                                    .finish(),
                            )
                            .finish(),
                    ),
                    error: None,
                },
                Err(e) => fail("FailedGetPodsMetric", format!("unable to get metric {name}: {e}")),
            }
        }
        "Object" => fail(
            "FailedGetObjectMetric",
            "unable to get metric: Object metrics have no source in akd (served: Resource cpu, Pods requests_per_second / fuel_per_second)".into(),
        ),
        "External" => fail(
            "FailedGetExternalMetric",
            "unable to get external metric: no external.metrics.k8s.io source in akd".into(),
        ),
        o => fail("InvalidMetricSourceType", format!("unknown metric source type {o:?}")),
    }
}

/// 一个 HPA 的一轮
fn sync_one(st: &Shared, ns: &str, name: &str, obj: &Json, generation: u64, uid: &str) {
    let spec = obj.get("spec").cloned().unwrap_or(Json::Null);
    let now_s = crate::k8s::rfc3339(crate::state::unix_now());
    let min = spec.get("minReplicas").and_then(Json::i64).unwrap_or(1);
    let max = spec.get("maxReplicas").and_then(Json::i64).unwrap_or(1);
    let target = spec.get("scaleTargetRef").cloned().unwrap_or(Json::Null);
    let old_status = obj.get("status").cloned().unwrap_or(Json::Obj(vec![]));
    let obj_ref = crate::state::ObjRef {
        kind: "HorizontalPodAutoscaler".into(),
        ns: ns.into(),
        name: name.into(),
        uid: uid.into(),
    };
    let event = |reason: &str, msg: &str| {
        st.lock().unwrap().event_for(
            Some(obj_ref.clone()),
            "control-plane",
            "horizontal-pod-autoscaler",
            reason,
            msg,
        );
    };
    let write_status = |status: String| {
        let path =
            format!("/apis/autoscaling/v2/namespaces/{ns}/horizontalpodautoscalers/{name}/status");
        // 条件的时间只在状态变的时候换（和 k8s 一样），这里把旧的 lastTransitionTime 拿过来
        let mut new = Json::parse(&status).unwrap_or(Json::Null);
        if let (Some(Json::Arr(nc)), Some(oc)) = (
            new.get("conditions").cloned(),
            old_status.get("conditions").and_then(Json::arr),
        ) {
            let merged: Vec<Json> = nc
                .into_iter()
                .map(|mut c| {
                    if let Some(o) = oc.iter().find(|o| {
                        o.get("type") == c.get("type") && o.get("status") == c.get("status")
                    }) {
                        if let Some(t) = o.get("lastTransitionTime") {
                            c.set("lastTransitionTime", t.clone());
                        }
                    }
                    c
                })
                .collect();
            new.set("conditions", Json::Arr(merged));
        }
        if Some(&new) == Some(&old_status) {
            return;
        }
        let body = Obj::new().raw("status", &new.to_string()).finish();
        let (code, b) = api(st, "PATCH", &path, &body);
        if code >= 300 {
            eprintln!("[hpa] {ns}/{name}: status update failed: {code} {b}");
        }
    };
    let path = match scale_path(&st.lock().unwrap(), ns, &target) {
        Ok(p) => p,
        Err(e) => {
            event("FailedGetScale", &e);
            write_status(status_json(
                &old_status,
                generation,
                None,
                None,
                &[cond(
                    "AbleToScale",
                    false,
                    "FailedGetScale",
                    &format!(
                        "the HPA controller was unable to get the target's current scale: {e}"
                    ),
                    &now_s,
                )],
                None,
                "[]",
            ));
            return;
        }
    };
    let (code, body) = api(st, "GET", &path, "");
    let scale = if code == 200 {
        Json::parse(&body).ok()
    } else {
        None
    };
    let Some(scale) = scale else {
        let msg = format!(
            "the HPA controller was unable to get the target's current scale: {}",
            msg_of(&body)
        );
        event("FailedGetScale", &msg);
        write_status(status_json(
            &old_status,
            generation,
            None,
            None,
            &[cond("AbleToScale", false, "FailedGetScale", &msg, &now_s)],
            None,
            "[]",
        ));
        return;
    };
    let current = scale
        .at(&["spec", "replicas"])
        .and_then(Json::i64)
        .unwrap_or(0);
    let status_replicas = scale
        .at(&["status", "replicas"])
        .and_then(Json::i64)
        .unwrap_or(current);
    let selector = scale
        .at(&["status", "selector"])
        .and_then(Json::str)
        .unwrap_or("")
        .to_string();
    if current == 0 && min > 0 {
        write_status(status_json(
            &old_status,
            generation,
            Some(status_replicas),
            Some(0),
            &[
                cond(
                    "AbleToScale",
                    true,
                    "SucceededGetScale",
                    "the HPA controller was able to get the target's current scale",
                    &now_s,
                ),
                cond(
                    "ScalingActive",
                    false,
                    "ScalingDisabled",
                    "scaling is disabled since the replica count of the target is zero",
                    &now_s,
                ),
            ],
            None,
            "[]",
        ));
        return;
    }
    let sel = match crate::k8s_api::Selector::parse(&selector) {
        Ok(s) if !selector.is_empty() => s,
        _ => {
            let msg = "the HPA target's scale is missing a selector".to_string();
            event("SelectorRequired", &msg);
            write_status(status_json(
                &old_status,
                generation,
                Some(status_replicas),
                Some(current),
                &[
                    cond(
                        "AbleToScale",
                        true,
                        "SucceededGetScale",
                        "the HPA controller was able to get the target's current scale",
                        &now_s,
                    ),
                    cond("ScalingActive", false, "InvalidSelector", &msg, &now_s),
                ],
                None,
                "[]",
            ));
            return;
        }
    };
    let samples: Vec<(crate::state::Task, Option<crate::metrics::Usage>)> = {
        let s = st.lock().unwrap();
        s.tasks
            .values()
            .filter(|t| {
                t.meta.namespace == ns && !t.phase.finished() && sel.matches(&t.meta.labels)
            })
            .map(|t| (t.clone(), crate::metrics::usage(t.id)))
            .collect()
    };
    let metrics = spec
        .get("metrics")
        .and_then(Json::arr)
        .unwrap_or_default()
        .to_vec();
    let mut proposals = Vec::new();
    let mut currents = Vec::new();
    let mut errors = Vec::new();
    for m in &metrics {
        let r = eval_metric(m, current, &samples);
        if let Some(n) = r.replicas {
            proposals.push(n);
        }
        if let Some(c) = r.current {
            currents.push(c);
        }
        if let Some(e) = r.error {
            errors.push(e);
        }
    }
    for (r, m) in &errors {
        event(r, m);
    }
    let mut conds = vec![];
    // 有指标算不出来：只在别的指标要扩容时扩（不因缺指标缩容）
    let proposal = proposals.iter().copied().max();
    let desired = match proposal {
        None => {
            let (r, m) = errors
                .first()
                .cloned()
                .unwrap_or(("FailedGetResourceMetric", "no metrics".into()));
            write_status(status_json(
                &old_status,
                generation,
                Some(status_replicas),
                Some(current),
                &[
                    cond(
                        "AbleToScale",
                        true,
                        "SucceededGetScale",
                        "the HPA controller was able to get the target's current scale",
                        &now_s,
                    ),
                    cond(
                        "ScalingActive",
                        false,
                        r,
                        &format!("the HPA was unable to compute the replica count: {m}"),
                        &now_s,
                    ),
                ],
                None,
                &json::arr(currents),
            ));
            return;
        }
        Some(p) if !errors.is_empty() && p <= current => current,
        Some(p) => p,
    };
    let now = Instant::now();
    let key = (ns.to_string(), name.to_string());
    let (out, limited) = {
        let mut g = HISTORY.lock().unwrap();
        let h = g
            .get_or_insert_with(HashMap::new)
            .entry(key.clone())
            .or_default();
        normalize(h, spec.get("behavior"), current, desired, min, max, now)
    };
    let mut last_scale = old_status
        .get("lastScaleTime")
        .and_then(Json::str)
        .map(String::from);
    let mut able = cond(
        "AbleToScale",
        true,
        "ReadyForNewScale",
        "recommended size matches current size",
        &now_s,
    );
    if out != current {
        let reason = metric_reason(&metrics, out > current);
        let (c, b) = api(
            st,
            "PATCH",
            &path,
            &format!(r#"{{"spec":{{"replicas":{out}}}}}"#),
        );
        if c >= 300 {
            let msg = format!(
                "failed to rescale {}: {}",
                target.get("name").and_then(Json::str).unwrap_or(""),
                msg_of(&b)
            );
            event("FailedRescale", &msg);
            able = cond(
                "AbleToScale",
                false,
                "FailedUpdateScale",
                &format!("the HPA controller was unable to update the target scale: {msg}"),
                &now_s,
            );
        } else {
            event(
                "SuccessfulRescale",
                &format!("New size: {out}; reason: {reason}"),
            );
            let mut g = HISTORY.lock().unwrap();
            if let Some(h) = g.get_or_insert_with(HashMap::new).get_mut(&key) {
                h.events.push((now, out - current));
                h.events
                    .retain(|(t, _)| now.duration_since(*t) < Duration::from_secs(1800));
            }
            last_scale = Some(now_s.clone());
            able = cond(
                "AbleToScale",
                true,
                "SucceededRescale",
                &format!("the HPA controller was able to update the target scale to {out}"),
                &now_s,
            );
        }
    }
    conds.push(able);
    conds.push(match errors.first() {
        Some((r, m)) => cond(
            "ScalingActive",
            false,
            r,
            &format!("the HPA was unable to compute the replica count: {m}"),
            &now_s,
        ),
        None => cond(
            "ScalingActive",
            true,
            "ValidMetricFound",
            &format!(
                "the HPA was able to successfully calculate a replica count from {}",
                metric_reason(&metrics, true)
            ),
            &now_s,
        ),
    });
    conds.push(match &limited {
        Some((r, m)) => cond("ScalingLimited", true, r, m, &now_s),
        None => cond(
            "ScalingLimited",
            false,
            "DesiredWithinRange",
            "the desired count is within the acceptable range",
            &now_s,
        ),
    });
    write_status(status_json(
        &old_status,
        generation,
        Some(status_replicas),
        Some(out),
        &conds,
        last_scale,
        &json::arr(currents),
    ));
}

fn metric_reason(metrics: &[Json], up: bool) -> String {
    let m = metrics.first().cloned().unwrap_or(Json::Null);
    let dir = if up { "above" } else { "below" };
    match m.get("type").and_then(Json::str) {
        Some("Resource") => {
            let n = m
                .at(&["resource", "name"])
                .and_then(Json::str)
                .unwrap_or("cpu");
            if m.at(&["resource", "target", "type"]).and_then(Json::str) == Some("Utilization") {
                format!("{n} resource utilization (percentage of request) {dir} target")
            } else {
                format!("{n} resource {dir} target")
            }
        }
        Some("ContainerResource") => {
            let n = m
                .at(&["containerResource", "name"])
                .and_then(Json::str)
                .unwrap_or("cpu");
            format!("{n} container resource utilization (percentage of request) {dir} target")
        }
        Some("Pods") => format!(
            "pods metric {} {dir} target",
            m.at(&["pods", "metric", "name"])
                .and_then(Json::str)
                .unwrap_or("")
        ),
        _ => format!("all metrics {dir} target"),
    }
}

fn status_json(
    old: &Json,
    generation: u64,
    current: Option<i64>,
    desired: Option<i64>,
    conds: &[String],
    last_scale: Option<String>,
    currents: &str,
) -> String {
    let mut o = Obj::new().n("observedGeneration", generation);
    let last = last_scale.or_else(|| {
        old.get("lastScaleTime")
            .and_then(Json::str)
            .map(String::from)
    });
    if let Some(l) = last {
        o = o.s("lastScaleTime", &l);
    }
    o = o
        .n(
            "currentReplicas",
            current
                .or_else(|| old.get("currentReplicas").and_then(Json::i64))
                .unwrap_or(0)
                .max(0) as u64,
        )
        .n(
            "desiredReplicas",
            desired
                .or_else(|| old.get("desiredReplicas").and_then(Json::i64))
                .unwrap_or(0)
                .max(0) as u64,
        );
    if currents != "[]" {
        o = o.raw("currentMetrics", currents);
    }
    o.raw("conditions", &json::arr(conds.to_vec())).finish()
}

/// 一轮：所有 HPA
pub fn step(st: &Shared) {
    let hpas: Vec<((String, String), Json, u64, String)> = {
        let s = st.lock().unwrap();
        s.custom
            .get(CRD)
            .map(|m| {
                m.iter()
                    .map(|(k, o)| (k.clone(), o.obj.clone(), o.generation, o.uid.clone()))
                    .collect()
            })
            .unwrap_or_default()
    };
    {
        // 删掉了的 HPA 的历史
        let mut g = HISTORY.lock().unwrap();
        if let Some(h) = g.as_mut() {
            h.retain(|k, _| hpas.iter().any(|x| &x.0 == k));
        }
    }
    for ((ns, name), obj, generation, uid) in hpas {
        sync_one(st, &ns, &name, &obj, generation, &uid);
    }
}

/// 控制器线程：每秒给指标采样，每个同步周期调一轮 HPA。
pub fn run(st: Shared) {
    let mut last = Instant::now();
    loop {
        let leader = {
            let s = st.lock().unwrap();
            let l = s.is_leader();
            if l {
                crate::metrics::sample(&s);
            }
            l
        };
        if leader && last.elapsed() >= sync_period() {
            last = Instant::now();
            step(&st);
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pod(name: &str, v: Option<f64>, req: f64) -> PodSample {
        PodSample {
            name: name.into(),
            ready: true,
            value: v,
            request: req,
        }
    }

    #[test]
    fn quantities() {
        assert_eq!(parse_qty("500m").unwrap(), 0.5);
        assert_eq!(parse_qty("2").unwrap(), 2.0);
        assert_eq!(parse_qty("1k").unwrap(), 1000.0);
        assert_eq!(parse_qty("1Mi").unwrap(), 1048576.0);
        assert!(parse_qty("x").is_err());
    }

    #[test]
    fn defaults_and_validation() {
        let mut j = Json::parse(r#"{"spec":{"scaleTargetRef":{"kind":"Deployment","name":"web"},"maxReplicas":5,"behavior":{"scaleDown":{"stabilizationWindowSeconds":10}}}}"#).unwrap();
        check(&mut j).unwrap();
        assert_eq!(j.at(&["spec", "minReplicas"]), Some(&Json::Num(1.0)));
        assert_eq!(
            j.at(&["spec", "metrics"]).unwrap().to_string(),
            r#"[{"type":"Resource","resource":{"name":"cpu","target":{"type":"Utilization","averageUtilization":80}}}]"#
        );
        // behavior：写了的部分保留，其余补默认值
        assert_eq!(
            j.at(&[
                "spec",
                "behavior",
                "scaleDown",
                "stabilizationWindowSeconds"
            ]),
            Some(&Json::Num(10.0))
        );
        assert_eq!(
            j.at(&["spec", "behavior", "scaleUp", "selectPolicy"])
                .and_then(Json::str),
            Some("Max")
        );
        let mut bad = Json::parse(r#"{"spec":{"scaleTargetRef":{"kind":"Deployment"},"minReplicas":3,"maxReplicas":2,"metrics":[{"type":"Pods","pods":{"metric":{"name":"x"},"target":{"type":"Utilization","averageUtilization":5}}}]}}"#).unwrap();
        let e = check(&mut bad).unwrap_err().join("\n");
        assert!(e.contains("spec.maxReplicas"), "{e}");
        assert!(e.contains("scaleTargetRef.name"), "{e}");
        assert!(e.contains("must be either Value or AverageValue"), "{e}");
    }

    #[test]
    fn replica_calculation() {
        // 两个 Pod，各用 100m，请求 100m，目标 50%：扩到 4
        let p = [pod("a", Some(100.0), 100.0), pod("b", Some(100.0), 100.0)];
        assert_eq!(
            replicas_for(2, &p, Some(50.0), None).unwrap(),
            (4, Some(100), 100.0)
        );
        // 容差以内不变
        let p = [pod("a", Some(52.0), 100.0), pod("b", Some(50.0), 100.0)];
        assert_eq!(replicas_for(2, &p, Some(50.0), None).unwrap().0, 2);
        // 缩容：缺指标的 Pod 按 100% 算
        let p = [pod("a", Some(10.0), 100.0), pod("b", None, 100.0)];
        assert_eq!(replicas_for(2, &p, Some(50.0), None).unwrap().0, 2);
        let p = [
            pod("a", Some(5.0), 100.0),
            pod("b", Some(5.0), 100.0),
            pod("c", Some(5.0), 100.0),
        ];
        assert_eq!(replicas_for(3, &p, Some(50.0), None).unwrap().0, 1);
        // 没有请求
        let p = [pod("a", Some(5.0), 0.0)];
        assert!(replicas_for(1, &p, Some(50.0), None)
            .unwrap_err()
            .contains("missing request"));
        // 没有指标
        let p = [pod("a", None, 100.0)];
        assert!(replicas_for(1, &p, Some(50.0), None).is_err());
        // AverageValue：每个 Pod 3 个请求/秒，目标 1：扩到 6
        let p = [pod("a", Some(3.0), 1.0), pod("b", Some(3.0), 1.0)];
        assert_eq!(replicas_for(2, &p, None, Some(1.0)).unwrap().0, 6);
        // 扩容时没就绪的 Pod 按 0 算
        let mut p = vec![pod("a", Some(200.0), 100.0)];
        p.push(PodSample {
            ready: false,
            ..pod("b", None, 100.0)
        });
        assert_eq!(replicas_for(2, &p, Some(50.0), None).unwrap().0, 4);
    }

    #[test]
    fn behavior_limits() {
        let now = Instant::now();
        // 没有 behavior：扩容最多到 max(2×当前, 4)
        let mut h = History::default();
        let (n, lim) = normalize(&mut h, None, 1, 10, 1, 20, now);
        assert_eq!(n, 4);
        assert_eq!(lim.unwrap().0, "ScaleUpLimit");
        // 没有 behavior：缩容有 300 秒的稳定窗口（窗口里有过更大的建议）
        let mut h = History::default();
        h.recs.push((now - Duration::from_secs(60), 8));
        assert_eq!(normalize(&mut h, None, 8, 2, 1, 20, now).0, 8);
        // behavior：缩容每 15 秒最多 1 个 Pod
        let b = Json::parse(r#"{"scaleDown":{"stabilizationWindowSeconds":0,"policies":[{"type":"Pods","value":1,"periodSeconds":15}]}}"#).unwrap();
        let mut bb = b.clone();
        let mut j = Json::Obj(vec![(
            "spec".into(),
            Json::Obj(vec![("behavior".into(), bb.clone())]),
        )]);
        let _ = &mut j;
        fill_rules(bb.get_mut("scaleDown").unwrap(), false);
        let mut h = History::default();
        let (n, lim) = normalize(&mut h, Some(&b), 5, 1, 1, 10, now);
        assert_eq!(n, 4);
        assert_eq!(lim.unwrap().0, "ScaleDownLimit");
        // 刚缩过 1 个：这个周期里不能再缩
        h.events.push((now, -1));
        assert_eq!(normalize(&mut h, Some(&b), 4, 1, 1, 10, now).0, 4);
        // 夹在 maxReplicas 以内
        let mut h = History::default();
        let up = Json::parse(
            r#"{"scaleUp":{"policies":[{"type":"Percent","value":900,"periodSeconds":15}]}}"#,
        )
        .unwrap();
        let (n, lim) = normalize(&mut h, Some(&up), 2, 50, 1, 6, now);
        assert_eq!(n, 6);
        assert_eq!(lim.unwrap().0, "TooManyReplicas");
    }
}
