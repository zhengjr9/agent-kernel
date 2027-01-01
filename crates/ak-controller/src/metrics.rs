//! 资源指标 API（`metrics.k8s.io/v1beta1`，相当于 metrics-server）和自定义指标 API
//! （`custom.metrics.k8s.io/v1beta2` 的 Pod 指标），`kubectl top` 和 HPA（`hpa.rs`）用它们。
//!
//! 数据从哪里来：
//! - **Pod 的 CPU**：节点在每个服务型 Pod 的请求跑完后报告这次用的燃料（`SERVED fuel=`），普通 Pod 跑完时
//!   报告整次运行的燃料（`RESULT fuel=`），都累计在 `Task::fuel_used` 里。这里每秒采一次样，按最近
//!   30 秒的增量算速率，按 `resources.rs` 的换算（每核每秒一百万条指令，和 `limits.cpu` 封顶燃料的
//!   比例一样）折成核数。所以服务型 Pod 的 CPU 随请求量实时变化；一直跑、还没结束的普通 Pod 的燃料
//!   要到它跑完才报上来，这之间它的 CPU 是 0。
//! - **Pod 的内存**：节点在心跳里按 Pod 报告内存用量（`HB podmem=任务:用量:上限:交换:回收`，AgentScript 是
//!   虚拟机的记账，Linux 程序是内核 Linux 层的驻留页、页表和页缓存，见 ak-agent 的 podmem.rs），PodMetrics 的
//!   memory 用最近一次报告的值（还没报过的是 0）。HPA 的内存指标照旧不算（条件里写明原因，不会按 0 缩容）。
//! - **节点**：CPU 是它上面 Pod 的 CPU 之和；内存是节点报告的总内存减去心跳里的空闲内存（真实值）。
//! - **自定义指标**：`requests_per_second`（服务型 Pod 处理的请求数的速率，来自 `SERVED`）和
//!   `fuel_per_second`（燃料的速率）。
//!
//! 只有 Running 的 Pod 有指标；刚起来、还不到两个样本的 Pod 没有（和 metrics-server 一样，HPA 把它当
//! 缺指标处理）。样本只在主副本内存里，换主副本后从头采。
use crate::api::Resp;
use crate::json::{self, Obj};
use crate::k8s_api::status_err;
use crate::state::{Phase, State};
use crate::Shared;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const GROUP: &str = "metrics.k8s.io";
pub const CUSTOM_GROUP: &str = "custom.metrics.k8s.io";
/// 速率的窗口
pub const WINDOW: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy)]
struct Sample {
    at: Instant,
    fuel: u64,
    served: u64,
}

/// 每个 Pod（任务编号）的样本，最旧的在前
static SAMPLES: Mutex<BTreeMap<u64, VecDeque<Sample>>> = Mutex::new(BTreeMap::new());

/// 节点在心跳里报告的每个 Pod 的内存用量（任务编号 → 字节；只在本进程里）
static POD_MEM: Mutex<BTreeMap<u64, u64>> = Mutex::new(BTreeMap::new());

/// 心跳的 `podmem=`（`任务:用量:上限:交换:回收,…`）：记下每个 Pod 最近的用量
pub fn record_pod_mem(field: &str) {
    let mut m = POD_MEM.lock().unwrap();
    for it in field.split(',') {
        let mut f = it.split(':');
        if let (Some(Ok(t)), Some(Ok(used))) = (f.next().map(str::parse), f.next().map(str::parse))
        {
            m.insert(t, used);
        }
    }
}

/// 一个 Pod 最近报告的内存用量（字节）
pub fn pod_mem(id: u64) -> u64 {
    POD_MEM.lock().unwrap().get(&id).copied().unwrap_or(0)
}

/// 一个 Pod 的用量
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Usage {
    /// 纳核
    pub cpu_nano: u64,
    pub fuel_per_sec: f64,
    pub requests_per_sec: f64,
    /// 样本覆盖的时间
    pub window: Duration,
}

/// 采一次样（HPA 控制器的线程每秒调一次）。只记 Running 的 Pod，没了的 Pod 的样本丢掉。
pub fn sample(s: &State) {
    sample_at(s, Instant::now());
}

fn sample_at(s: &State, now: Instant) {
    let mut m = SAMPLES.lock().unwrap();
    m.retain(|id, _| s.tasks.get(id).is_some_and(|t| t.phase == Phase::Running));
    POD_MEM
        .lock()
        .unwrap()
        .retain(|id, _| s.tasks.get(id).is_some_and(|t| t.phase == Phase::Running));
    for t in s.tasks.values().filter(|t| t.phase == Phase::Running) {
        let q = m.entry(t.id).or_default();
        q.push_back(Sample {
            at: now,
            fuel: t.fuel_used,
            served: t.served,
        });
        // 留够一个窗口再多一个样本
        while q.len() > 2 && q.get(1).is_some_and(|x| now.duration_since(x.at) >= WINDOW) {
            q.pop_front();
        }
    }
}

/// 一个 Pod 的用量；样本不够（不到两个、间隔不到 1 秒）时 None。
pub fn usage(id: u64) -> Option<Usage> {
    let m = SAMPLES.lock().unwrap();
    let q = m.get(&id)?;
    let (first, last) = (q.front()?, q.back()?);
    let dt = last.at.duration_since(first.at);
    if dt < Duration::from_millis(900) {
        return None;
    }
    let secs = dt.as_secs_f64();
    let fuel = last.fuel.saturating_sub(first.fuel) as f64 / secs;
    let reqs = last.served.saturating_sub(first.served) as f64 / secs;
    Some(Usage {
        // 每核每秒 FUEL_PER_CORE 条指令：1 条/秒 = 1e9 / FUEL_PER_CORE 纳核
        cpu_nano: (fuel * 1e9 / crate::resources::FUEL_PER_CORE as f64).round() as u64,
        fuel_per_sec: fuel,
        requests_per_sec: reqs,
        window: dt,
    })
}

/// 测试用：清掉所有样本
#[cfg(test)]
pub fn reset() {
    SAMPLES.lock().unwrap().clear();
}

/// CPU 的数量写法：整毫核时写 `Nm`，否则 `Nn`（和 metrics-server 一样用纳核）
pub fn cpu_qty(nano: u64) -> String {
    if nano % 1_000_000 == 0 {
        format!("{}m", nano / 1_000_000)
    } else {
        format!("{nano}n")
    }
}

/// 内存的数量写法：`NKi`
pub fn mem_qty(bytes: u64) -> String {
    format!("{}Ki", bytes / 1024)
}

fn container_name(t: &crate::state::Task) -> String {
    t.spec
        .image
        .as_ref()
        .map(|i| i.name.clone())
        .unwrap_or_else(|| "agent".into())
}

fn ts(at: u64) -> String {
    crate::k8s::rfc3339(at)
}

fn pod_metrics(t: &crate::state::Task, u: &Usage) -> String {
    let now = crate::state::unix_now();
    let labels = Obj::new().raw_items(t.meta.labels.iter().map(|(k, v)| (k.clone(), json::esc(v))));
    Obj::new()
        .s("kind", "PodMetrics")
        .s("apiVersion", "metrics.k8s.io/v1beta1")
        .raw(
            "metadata",
            &Obj::new()
                .s("name", &t.meta.name)
                .s("namespace", &t.meta.namespace)
                .s("creationTimestamp", &ts(now))
                .raw("labels", &labels.finish())
                .finish(),
        )
        .s("timestamp", &ts(now))
        .s("window", &format!("{}s", u.window.as_secs().max(1)))
        .raw(
            "containers",
            &format!(
                "[{}]",
                Obj::new()
                    .s("name", &container_name(t))
                    .raw(
                        "usage",
                        &Obj::new()
                            .s("cpu", &cpu_qty(u.cpu_nano))
                            .s("memory", &mem_qty(pod_mem(t.id)))
                            .finish()
                    )
                    .finish()
            ),
        )
        .finish()
}

/// 节点的用量：(纳核, 内存字节)
pub fn node_usage(s: &State, node: &str) -> Option<(u64, u64)> {
    let n = s.nodes.get(node)?;
    if !n.connected {
        return None;
    }
    let cpu = s
        .tasks
        .values()
        .filter(|t| t.phase == Phase::Running && t.node.as_deref() == Some(node))
        .filter_map(|t| usage(t.id))
        .map(|u| u.cpu_nano)
        .sum();
    let mem = n.mem_mb.saturating_sub(n.free_mb) * 1024 * 1024;
    Some((cpu, mem))
}

fn node_metrics(s: &State, node: &str) -> Option<String> {
    let (cpu, mem) = node_usage(s, node)?;
    let now = crate::state::unix_now();
    let labels = s
        .nodes
        .get(node)
        .map(crate::k8s::node_labels)
        .unwrap_or_default();
    let labels = Obj::new().raw_items(labels.iter().map(|(k, v)| (k.clone(), json::esc(v))));
    Some(
        Obj::new()
            .s("kind", "NodeMetrics")
            .s("apiVersion", "metrics.k8s.io/v1beta1")
            .raw(
                "metadata",
                &Obj::new()
                    .s("name", node)
                    .s("creationTimestamp", &ts(now))
                    .raw("labels", &labels.finish())
                    .finish(),
            )
            .s("timestamp", &ts(now))
            .s("window", &format!("{}s", WINDOW.as_secs()))
            .raw(
                "usage",
                &Obj::new()
                    .s("cpu", &cpu_qty(cpu))
                    .s("memory", &mem_qty(mem))
                    .finish(),
            )
            .finish(),
    )
}

fn list(kind: &str, api_version: &str, items: Vec<String>) -> String {
    Obj::new()
        .s("kind", kind)
        .s("apiVersion", api_version)
        .raw("metadata", "{}")
        .raw("items", &json::arr(items))
        .finish()
}

fn not_found(what: &str, name: &str) -> Resp {
    status_err(404, "NotFound", &format!("{what} \"{name}\" not found"))
}

/// 这些组的 API：只读。路径不归这里时 None。
pub fn route(req: &crate::api::Req, st: &Shared) -> Option<Resp> {
    let segs: Vec<&str> = req
        .path
        .trim_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    let rest = match segs.as_slice() {
        ["apis", g, "v1beta1", rest @ ..] if *g == GROUP => rest,
        ["apis", g, "v1beta2", rest @ ..] if *g == CUSTOM_GROUP => {
            return Some(custom(req, st, rest))
        }
        _ => return None,
    };
    if rest.is_empty() {
        return None; // 资源列表走发现文档
    }
    if req.method != "GET" {
        return Some(status_err(
            405,
            "MethodNotAllowed",
            "the metrics API is read-only",
        ));
    }
    let sel = match req
        .query
        .get("labelSelector")
        .map(|l| crate::k8s_api::Selector::parse(l))
        .transpose()
    {
        Ok(s) => s.unwrap_or_default(),
        Err(e) => return Some(status_err(400, "BadRequest", &e)),
    };
    let s = st.lock().unwrap();
    Some(match rest {
        ["nodes"] => {
            let mut names: Vec<&String> = s.nodes.keys().collect();
            names.sort();
            let items = names
                .into_iter()
                .filter(|n| sel.matches(&crate::k8s::node_labels(&s.nodes[*n])))
                .filter_map(|n| node_metrics(&s, n))
                .collect();
            Resp::json(
                200,
                list("NodeMetricsList", "metrics.k8s.io/v1beta1", items),
            )
        }
        ["nodes", name] => match node_metrics(&s, name) {
            Some(b) => Resp::json(200, b),
            None => not_found("nodemetrics.metrics.k8s.io", name),
        },
        ["pods"] => Resp::json(200, pods(&s, None, &sel)),
        ["namespaces", ns, "pods"] => Resp::json(200, pods(&s, Some(ns), &sel)),
        ["namespaces", ns, "pods", name] => {
            let found = s
                .tasks
                .values()
                .filter(|t| t.meta.namespace == *ns && t.meta.name == *name)
                .filter(|t| t.phase == Phase::Running)
                .find_map(|t| usage(t.id).map(|u| pod_metrics(t, &u)));
            match found {
                Some(b) => Resp::json(200, b),
                None => not_found("podmetrics.metrics.k8s.io", name),
            }
        }
        _ => status_err(
            404,
            "NotFound",
            "the server could not find the requested resource",
        ),
    })
}

fn pods(s: &State, ns: Option<&str>, sel: &crate::k8s_api::Selector) -> String {
    let mut items: Vec<(&str, &str, String)> = s
        .tasks
        .values()
        .filter(|t| t.phase == Phase::Running)
        .filter(|t| ns.is_none_or(|n| t.meta.namespace == n))
        .filter(|t| sel.matches(&t.meta.labels))
        .filter_map(|t| {
            usage(t.id).map(|u| {
                (
                    t.meta.namespace.as_str(),
                    t.meta.name.as_str(),
                    pod_metrics(t, &u),
                )
            })
        })
        .collect();
    items.sort();
    list(
        "PodMetricsList",
        "metrics.k8s.io/v1beta1",
        items.into_iter().map(|x| x.2).collect(),
    )
}

/// 自定义指标的名字和它的值
pub fn custom_value(u: &Usage, metric: &str) -> Option<f64> {
    match metric {
        "requests_per_second" => Some(u.requests_per_sec),
        "fuel_per_second" => Some(u.fuel_per_sec),
        _ => None,
    }
}

pub const CUSTOM_METRICS: &[&str] = &["requests_per_second", "fuel_per_second"];

/// 数量写法：整数照写，否则写成毫（`1500m`），和 k8s 的 Quantity 一样
pub fn qty(v: f64) -> String {
    let milli = (v * 1000.0).round() as i64;
    if milli % 1000 == 0 {
        (milli / 1000).to_string()
    } else {
        format!("{milli}m")
    }
}

/// `custom.metrics.k8s.io/v1beta2`：`/namespaces/{ns}/pods/{名字或 *}/{指标}`，返回 MetricValueList。
fn custom(req: &crate::api::Req, st: &Shared, rest: &[&str]) -> Resp {
    if req.method != "GET" {
        return status_err(405, "MethodNotAllowed", "the metrics API is read-only");
    }
    let ["namespaces", ns, "pods", name, metric] = rest else {
        return status_err(
            404,
            "NotFound",
            "the server could not find the requested resource (only pod metrics are served: /namespaces/{ns}/pods/{name|*}/{metric})",
        );
    };
    // 路径里的 `*` 可能编码成 %2A
    let name: &str = if name.eq_ignore_ascii_case("%2A") {
        "*"
    } else {
        name
    };
    if !CUSTOM_METRICS.contains(metric) {
        return status_err(
            404,
            "NotFound",
            &format!(
                "the server could not find the metric {metric} for pods (served: {})",
                CUSTOM_METRICS.join(", ")
            ),
        );
    }
    let sel = match req
        .query
        .get("labelSelector")
        .map(|l| crate::k8s_api::Selector::parse(l))
        .transpose()
    {
        Ok(s) => s.unwrap_or_default(),
        Err(e) => return status_err(400, "BadRequest", &e),
    };
    let s = st.lock().unwrap();
    let now = ts(crate::state::unix_now());
    let mut items: Vec<(String, String)> = s
        .tasks
        .values()
        .filter(|t| t.phase == Phase::Running && t.meta.namespace == *ns)
        .filter(|t| name == "*" || t.meta.name == name)
        .filter(|t| sel.matches(&t.meta.labels))
        .filter_map(|t| {
            let u = usage(t.id)?;
            let v = custom_value(&u, metric)?;
            Some((
                t.meta.name.clone(),
                Obj::new()
                    .raw(
                        "describedObject",
                        &Obj::new()
                            .s("kind", "Pod")
                            .s("namespace", ns)
                            .s("name", &t.meta.name)
                            .s("apiVersion", "/v1")
                            .finish(),
                    )
                    .raw(
                        "metric",
                        &Obj::new()
                            .s("name", metric)
                            .raw("selector", "null")
                            .finish(),
                    )
                    .s("timestamp", &now)
                    .n("windowSeconds", u.window.as_secs().max(1))
                    .s("value", &qty(v))
                    .finish(),
            ))
        })
        .collect();
    items.sort();
    if name != "*" && items.is_empty() {
        return not_found("pods", name);
    }
    Resp::json(
        200,
        list(
            "MetricValueList",
            "custom.metrics.k8s.io/v1beta2",
            items.into_iter().map(|x| x.1).collect(),
        ),
    )
}

/// 发现文档：`/apis/metrics.k8s.io/v1beta1` 和 `/apis/custom.metrics.k8s.io/v1beta2` 的资源列表
pub fn resource_list(gv: &str) -> Option<String> {
    let entry = |name: &str, kind: &str, namespaced: bool| {
        Obj::new()
            .s("name", name)
            .s("singularName", "")
            .b("namespaced", namespaced)
            .s("kind", kind)
            .raw("verbs", r#"["get","list"]"#)
            .finish()
    };
    let items = match gv {
        "metrics.k8s.io/v1beta1" => vec![
            entry("nodes", "NodeMetrics", false),
            entry("pods", "PodMetrics", true),
        ],
        "custom.metrics.k8s.io/v1beta2" => CUSTOM_METRICS
            .iter()
            .map(|m| entry(&format!("pods/{m}"), "MetricValueList", true))
            .collect(),
        _ => return None,
    };
    Some(
        Obj::new()
            .s("kind", "APIResourceList")
            .s("apiVersion", "v1")
            .s("groupVersion", gv)
            .raw("resources", &json::arr(items))
            .finish(),
    )
}

/// `/apis` 里加上的组
pub fn groups() -> Vec<(String, Vec<String>)> {
    vec![
        (GROUP.into(), vec!["v1beta1".into()]),
        (CUSTOM_GROUP.into(), vec!["v1beta2".into()]),
    ]
}

/// 每个 Pod 的用量（HPA 用），按任务编号
pub fn all_usage(s: &State) -> HashMap<u64, Usage> {
    s.tasks
        .values()
        .filter(|t| t.phase == Phase::Running)
        .filter_map(|t| usage(t.id).map(|u| (t.id, u)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quantities() {
        assert_eq!(cpu_qty(5_000_000), "5m");
        assert_eq!(cpu_qty(1_500), "1500n");
        assert_eq!(mem_qty(4 * 1024 * 1024), "4096Ki");
        assert_eq!(qty(2.0), "2");
        assert_eq!(qty(1.5), "1500m");
    }
}
