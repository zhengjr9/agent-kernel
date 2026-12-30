//! 服务端表格（meta.k8s.io/v1 Table）的列：按 Kubernetes 的打印器（kubernetes/pkg/printers/internalversion）
//! 给每种内置资源算出和 kube-apiserver 一样的列和单元格。单元格从对象的 JSON（API 回答的样子）算，
//! 不碰 akd 内部的结构。`kubectl get` 显示 priority 0 的列，`-o wide` 再加上 priority 1 的列。
//!
//! akd 自己的列（`akctl get` 显示的那些，比如 Pod 的 FUEL、节点的 VMX）在 `k8s_api::table_json` 里
//! 作为 priority 1 的列接在后面，`kubectl get -o wide` 能看到。
use crate::json::Json;
use crate::k8s_api::Kind;

/// 一列：名字、类型（string / integer / boolean）、priority
pub type Col = (&'static str, &'static str, u8);

const S: &str = "string";
const I: &str = "integer";

pub fn columns(kind: Kind) -> &'static [Col] {
    match kind {
        Kind::Pod => &[
            ("Name", S, 0),
            ("Ready", S, 0),
            ("Status", S, 0),
            ("Restarts", S, 0),
            ("Age", S, 0),
            ("IP", S, 1),
            ("Node", S, 1),
            ("Nominated Node", S, 1),
            ("Readiness Gates", S, 1),
        ],
        Kind::Node => &[
            ("Name", S, 0),
            ("Status", S, 0),
            ("Roles", S, 0),
            ("Age", S, 0),
            ("Version", S, 0),
            ("Internal-IP", S, 1),
            ("External-IP", S, 1),
            ("OS-Image", S, 1),
            ("Kernel-Version", S, 1),
            ("Container-Runtime", S, 1),
        ],
        Kind::Namespace => &[("Name", S, 0), ("Status", S, 0), ("Age", S, 0)],
        Kind::Job => &[
            ("Name", S, 0),
            ("Status", S, 0),
            ("Completions", S, 0),
            ("Duration", S, 0),
            ("Age", S, 0),
            ("Containers", S, 1),
            ("Images", S, 1),
            ("Selector", S, 1),
        ],
        Kind::Deployment => &[
            ("Name", S, 0),
            ("Ready", S, 0),
            ("Up-to-date", I, 0),
            ("Available", I, 0),
            ("Age", S, 0),
            ("Containers", S, 1),
            ("Images", S, 1),
            ("Selector", S, 1),
        ],
        Kind::DaemonSet => &[
            ("Name", S, 0),
            ("Desired", I, 0),
            ("Current", I, 0),
            ("Ready", I, 0),
            ("Up-to-date", I, 0),
            ("Available", I, 0),
            ("Node Selector", S, 0),
            ("Age", S, 0),
            ("Containers", S, 1),
            ("Images", S, 1),
            ("Selector", S, 1),
        ],
        Kind::StatefulSet => &[
            ("Name", S, 0),
            ("Ready", S, 0),
            ("Age", S, 0),
            ("Containers", S, 1),
            ("Images", S, 1),
        ],
        Kind::CronJob => &[
            ("Name", S, 0),
            ("Schedule", S, 0),
            ("Timezone", S, 0),
            ("Suspend", S, 0),
            ("Active", I, 0),
            ("Last Schedule", S, 0),
            ("Age", S, 0),
            ("Containers", S, 1),
            ("Images", S, 1),
            ("Selector", S, 1),
        ],
        Kind::ConfigMap => &[("Name", S, 0), ("Data", I, 0), ("Age", S, 0)],
        Kind::Secret => &[
            ("Name", S, 0),
            ("Type", S, 0),
            ("Data", I, 0),
            ("Age", S, 0),
        ],
        Kind::Service => &[
            ("Name", S, 0),
            ("Type", S, 0),
            ("Cluster-IP", S, 0),
            ("External-IP", S, 0),
            ("Port(s)", S, 0),
            ("Age", S, 0),
            ("Selector", S, 1),
        ],
        Kind::ServiceAccount => &[("Name", S, 0), ("Secrets", I, 0), ("Age", S, 0)],
        Kind::Event | Kind::EventV1 => &[
            ("Last Seen", S, 0),
            ("Type", S, 0),
            ("Reason", S, 0),
            ("Object", S, 0),
            ("Subobject", S, 1),
            ("Source", S, 1),
            ("Message", S, 0),
            ("First Seen", S, 1),
            ("Count", I, 1),
            ("Name", S, 1),
        ],
        Kind::PersistentVolumeClaim => &[
            ("Name", S, 0),
            ("Status", S, 0),
            ("Volume", S, 0),
            ("Capacity", S, 0),
            ("Access Modes", S, 0),
            ("StorageClass", S, 0),
            ("VolumeAttributesClass", S, 0),
            ("Age", S, 0),
            ("VolumeMode", S, 1),
        ],
        Kind::PersistentVolume => &[
            ("Name", S, 0),
            ("Capacity", S, 0),
            ("Access Modes", S, 0),
            ("Reclaim Policy", S, 0),
            ("Status", S, 0),
            ("Claim", S, 0),
            ("StorageClass", S, 0),
            ("VolumeAttributesClass", S, 0),
            ("Reason", S, 0),
            ("Age", S, 0),
            ("VolumeMode", S, 1),
        ],
        Kind::StorageClass => &[
            ("Name", S, 0),
            ("Provisioner", S, 0),
            ("ReclaimPolicy", S, 0),
            ("VolumeBindingMode", S, 0),
            ("AllowVolumeExpansion", S, 0),
            ("Age", S, 0),
        ],
        Kind::Role | Kind::ClusterRole | Kind::LimitRange => {
            &[("Name", S, 0), ("Created At", "date", 0)]
        }
        Kind::RoleBinding | Kind::ClusterRoleBinding => &[
            ("Name", S, 0),
            ("Role", S, 0),
            ("Age", S, 0),
            ("Users", S, 1),
            ("Groups", S, 1),
            ("ServiceAccounts", S, 1),
        ],
        Kind::ReplicaSet => &[
            ("Name", S, 0),
            ("Desired", I, 0),
            ("Current", I, 0),
            ("Ready", I, 0),
            ("Age", S, 0),
            ("Containers", S, 1),
            ("Images", S, 1),
            ("Selector", S, 1),
        ],
        Kind::Lease => &[("Name", S, 0), ("Holder", S, 0), ("Age", S, 0)],
        Kind::NetworkPolicy => &[("Name", S, 0), ("Pod-Selector", S, 0), ("Age", S, 0)],
        Kind::Endpoints => &[("Name", S, 0), ("Endpoints", S, 0), ("Age", S, 0)],
        Kind::ResourceQuota => &[
            ("Name", S, 0),
            ("Age", S, 0),
            ("Request", S, 0),
            ("Limit", S, 0),
        ],
        Kind::EndpointSlice => &[
            ("Name", S, 0),
            ("AddressType", S, 0),
            ("Ports", S, 0),
            ("Endpoints", S, 0),
            ("Age", S, 0),
        ],
        Kind::Ingress => &[
            ("Name", S, 0),
            ("Class", S, 0),
            ("Hosts", S, 0),
            ("Address", S, 0),
            ("Ports", S, 0),
            ("Age", S, 0),
        ],
        Kind::IngressClass => &[
            ("Name", S, 0),
            ("Controller", S, 0),
            ("Parameters", S, 0),
            ("Age", S, 0),
        ],
        Kind::ControllerRevision => &[
            ("Name", S, 0),
            ("Controller", S, 0),
            ("Revision", I, 0),
            ("Age", S, 0),
        ],
        Kind::PriorityClass => &[
            ("Name", S, 0),
            ("Value", I, 0),
            ("Global-Default", "boolean", 0),
            ("Age", S, 0),
            ("PreemptionPolicy", S, 0),
        ],
        Kind::PodDisruptionBudget => &[
            ("Name", S, 0),
            ("Min Available", S, 0),
            ("Max Unavailable", S, 0),
            ("Allowed Disruptions", I, 0),
            ("Age", S, 0),
        ],
        Kind::CertificateSigningRequest => &[
            ("Name", S, 0),
            ("Age", S, 0),
            ("SignerName", S, 0),
            ("Requestor", S, 0),
            ("RequestedDuration", S, 0),
            ("Condition", S, 0),
        ],
    }
}

// ------------------------------------------------------------------ 小工具

fn st(j: &Json, path: &[&str]) -> String {
    j.at(path).and_then(Json::str).unwrap_or("").to_string()
}

fn num(j: &Json, path: &[&str]) -> i64 {
    j.at(path).and_then(Json::i64).unwrap_or(0)
}

fn arr<'a>(j: &'a Json, path: &[&str]) -> &'a [Json] {
    j.at(path).and_then(Json::arr).unwrap_or(&[])
}

fn or_none(s: String) -> String {
    if s.is_empty() {
        "<none>".into()
    } else {
        s
    }
}

/// RFC 3339 → Unix 秒
fn ts(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 19 {
        return None;
    }
    let n = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    let (y, mo, d) = (n(0..4)?, n(5..7)?, n(8..10)?);
    let (h, mi, se) = (n(11..13)?, n(14..16)?, n(17..19)?);
    let y2 = if mo <= 2 { y - 1 } else { y };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let doy = (153 * ((mo + 9) % 12) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + h * 3600 + mi * 60 + se)
}

fn now() -> i64 {
    crate::state::unix_now() as i64
}

/// apimachinery 的 `duration.HumanDuration`
pub fn human(secs: i64) -> String {
    if secs < -1 {
        return "<invalid>".into();
    }
    if secs < 0 {
        return "0s".into();
    }
    if secs < 120 {
        return format!("{secs}s");
    }
    let minutes = secs / 60;
    if minutes < 10 {
        let s = secs % 60;
        return if s == 0 {
            format!("{minutes}m")
        } else {
            format!("{minutes}m{s}s")
        };
    }
    if minutes < 180 {
        return format!("{minutes}m");
    }
    let hours = secs / 3600;
    if hours < 8 {
        let m = minutes % 60;
        return if m == 0 {
            format!("{hours}h")
        } else {
            format!("{hours}h{m}m")
        };
    }
    if hours < 48 {
        return format!("{hours}h");
    }
    if hours < 24 * 8 {
        let h = hours % 24;
        return if h == 0 {
            format!("{}d", hours / 24)
        } else {
            format!("{}d{h}h", hours / 24)
        };
    }
    if hours < 24 * 365 * 2 {
        return format!("{}d", hours / 24);
    }
    if hours < 24 * 365 * 8 {
        let dy = (hours / 24) % 365;
        return if dy == 0 {
            format!("{}y", hours / 24 / 365)
        } else {
            format!("{}y{dy}d", hours / 24 / 365)
        };
    }
    format!("{}y", hours / 24 / 365)
}

/// 时间戳到现在多久（`translateTimestampSince`）；没有时间时 `<unknown>`
fn since(s: &str) -> String {
    match ts(s) {
        // akd 内置的对象（隐含的命名空间、内置的 PriorityClass）的创建时间是 0：当作不知道
        Some(t) if t > 0 => human(now() - t),
        _ => "<unknown>".into(),
    }
}

/// 等待的原因：akd 有时把说明也写在里面（`Unschedulable: 0/1 nodes …`），只取原因的那个词；
/// 没能调度的 Pod 和 Kubernetes 一样显示 Pending
fn waiting_reason(r: &str) -> String {
    let w = r.split(':').next().unwrap_or("").trim();
    // akd 给还没调度的容器写的 `Pending` 也不是 Kubernetes 的等待原因（那时还没有容器状态）
    if w.contains(char::is_whitespace) || w == "Unschedulable" || w == "Pending" {
        String::new()
    } else {
        w.to_string()
    }
}

fn age(j: &Json) -> String {
    since(&st(j, &["metadata", "creationTimestamp"]))
}

/// `metav1.FormatLabelSelector`
fn label_selector(sel: Option<&Json>) -> String {
    let Some(sel) = sel.filter(|s| !matches!(s, Json::Null)) else {
        return "<none>".into();
    };
    let mut parts: Vec<String> = Vec::new();
    if let Some(m) = sel.get("matchLabels").and_then(Json::obj) {
        let mut kv: Vec<String> = m
            .iter()
            .map(|(k, v)| format!("{k}={}", v.str().unwrap_or("")))
            .collect();
        kv.sort();
        parts.extend(kv);
    }
    for e in sel
        .get("matchExpressions")
        .and_then(Json::arr)
        .unwrap_or(&[])
    {
        let k = st(e, &["key"]);
        let vals: Vec<&str> = arr(e, &["values"]).iter().filter_map(Json::str).collect();
        let v = vals.join(",");
        parts.push(match st(e, &["operator"]).as_str() {
            "In" => format!("{k} in ({v})"),
            "NotIn" => format!("{k} notin ({v})"),
            "Exists" => k,
            "DoesNotExist" => format!("!{k}"),
            op => format!("{k} {op} ({v})"),
        });
    }
    if parts.is_empty() {
        // 空选择器选中所有对象
        return if sel.obj().is_some() {
            "<none>".into()
        } else {
            String::new()
        };
    }
    parts.join(",")
}

/// map 形式的选择器（Service 的 selector、DaemonSet 的 nodeSelector）
fn map_selector(m: Option<&Json>) -> String {
    let mut kv: Vec<String> = m
        .and_then(Json::obj)
        .unwrap_or(&[])
        .iter()
        .map(|(k, v)| format!("{k}={}", v.str().unwrap_or("")))
        .collect();
    kv.sort();
    or_none(kv.join(","))
}

/// Pod 模板里的容器名和镜像
fn containers(spec: Option<&Json>) -> (String, String) {
    let cs = spec
        .and_then(|s| s.get("containers"))
        .and_then(Json::arr)
        .unwrap_or(&[]);
    let names: Vec<String> = cs.iter().map(|c| st(c, &["name"])).collect();
    let images: Vec<String> = cs.iter().map(|c| st(c, &["image"])).collect();
    (names.join(","), images.join(","))
}

fn access_modes(a: &[Json]) -> String {
    let mut out: Vec<&str> = Vec::new();
    for (mode, short) in [
        ("ReadWriteOnce", "RWO"),
        ("ReadOnlyMany", "ROX"),
        ("ReadWriteMany", "RWX"),
        ("ReadWriteOncePod", "RWOP"),
    ] {
        if a.iter().any(|m| m.str() == Some(mode)) {
            out.push(short);
        }
    }
    out.join(",")
}

fn cell_s(s: impl Into<String>) -> Json {
    Json::Str(s.into())
}

fn cell_i(n: i64) -> Json {
    Json::Num(n as f64)
}

// ------------------------------------------------------------------ 每种资源

fn pod_status(p: &Json) -> (String, String, String) {
    let spec_n = arr(p, &["spec", "containers"]).len();
    let mut reason = st(p, &["status", "phase"]);
    let r = waiting_reason(&st(p, &["status", "reason"]));
    if !r.is_empty() {
        reason = r;
    }
    // 有调度门的 Pod：SchedulingGated（Kubernetes 1.27 起）
    if arr(p, &["status", "conditions"])
        .iter()
        .any(|c| st(c, &["type"]) == "PodScheduled" && st(c, &["reason"]) == "SchedulingGated")
    {
        reason = "SchedulingGated".into();
    }
    let mut restarts = 0i64;
    let mut last_restart: Option<i64> = None;
    let mut ready = 0;
    let mut initializing = false;
    let inits = arr(p, &["status", "initContainerStatuses"]);
    let init_n = arr(p, &["spec", "initContainers"]).len().max(inits.len());
    for (i, c) in inits.iter().enumerate() {
        restarts += num(c, &["restartCount"]);
        if let Some(t) = ts(&st(c, &["lastState", "terminated", "finishedAt"])) {
            last_restart = Some(last_restart.map_or(t, |l: i64| l.max(t)));
        }
        let term = c.at(&["state", "terminated"]);
        if term.is_some_and(|t| num(t, &["exitCode"]) == 0) {
            continue;
        }
        if c.get("started").and_then(Json::bool) == Some(true) {
            // sidecar（restartPolicy: Always 的 init 容器）起来了就不挡
            continue;
        }
        initializing = true;
        reason = match term {
            Some(t) if !st(t, &["reason"]).is_empty() => format!("Init:{}", st(t, &["reason"])),
            Some(t) if num(t, &["signal"]) != 0 => format!("Init:Signal:{}", num(t, &["signal"])),
            Some(t) => format!("Init:ExitCode:{}", num(t, &["exitCode"])),
            None => {
                let w = waiting_reason(&st(c, &["state", "waiting", "reason"]));
                if !w.is_empty() && w != "PodInitializing" {
                    format!("Init:{w}")
                } else {
                    format!("Init:{i}/{init_n}")
                }
            }
        };
        break;
    }
    if !initializing {
        let mut has_running = false;
        let cs = arr(p, &["status", "containerStatuses"]);
        for c in cs.iter().rev() {
            restarts += num(c, &["restartCount"]);
            if let Some(t) = ts(&st(c, &["lastState", "terminated", "finishedAt"])) {
                last_restart = Some(last_restart.map_or(t, |l: i64| l.max(t)));
            }
            let w = waiting_reason(&st(c, &["state", "waiting", "reason"]));
            if !w.is_empty() {
                reason = w;
            } else if let Some(t) = c.at(&["state", "terminated"]) {
                let tr = st(t, &["reason"]);
                reason = if !tr.is_empty() {
                    tr
                } else if num(t, &["signal"]) != 0 {
                    format!("Signal:{}", num(t, &["signal"]))
                } else {
                    format!("ExitCode:{}", num(t, &["exitCode"]))
                };
            } else if c.at(&["state", "running"]).is_some()
                && c.get("ready").and_then(Json::bool) == Some(true)
            {
                has_running = true;
                ready += 1;
            }
        }
        if reason == "Completed" && has_running {
            let pod_ready = arr(p, &["status", "conditions"])
                .iter()
                .any(|c| st(c, &["type"]) == "Ready" && st(c, &["status"]) == "True");
            reason = if pod_ready { "Running" } else { "NotReady" }.into();
        }
    }
    if p.at(&["metadata", "deletionTimestamp"])
        .is_some_and(|d| !matches!(d, Json::Null))
    {
        reason = if st(p, &["status", "reason"]) == "NodeLost" {
            "Unknown".into()
        } else {
            "Terminating".into()
        };
    }
    let restarts = match last_restart {
        Some(t) => format!("{restarts} ({} ago)", human(now() - t)),
        None => restarts.to_string(),
    };
    (format!("{ready}/{spec_n}"), reason, restarts)
}

fn event_cells(e: &Json, v1: bool) -> Vec<Json> {
    // events.k8s.io/v1 的字段名换回 v1 Event 的
    let g = |core: &[&str], new: &[&str]| -> String {
        if v1 {
            st(e, new)
        } else {
            st(e, core)
        }
    };
    let first = {
        let f = g(&["firstTimestamp"], &["deprecatedFirstTimestamp"]);
        if f.is_empty() {
            since(&st(e, &["eventTime"]))
        } else {
            since(&f)
        }
    };
    let mut last = {
        let l = g(&["lastTimestamp"], &["deprecatedLastTimestamp"]);
        if l.is_empty() {
            first.clone()
        } else {
            since(&l)
        }
    };
    let mut count = if v1 {
        num(e, &["deprecatedCount"])
    } else {
        num(e, &["count"])
    };
    if e.get("series").is_some_and(|s| !matches!(s, Json::Null)) {
        last = since(&st(e, &["series", "lastObservedTime"]));
        count = num(e, &["series", "count"]);
    } else if count == 0 {
        count = 1;
    }
    let obj = if v1 { "regarding" } else { "involvedObject" };
    let k = st(e, &[obj, "kind"]).to_lowercase();
    let n = st(e, &[obj, "name"]);
    let target = if n.is_empty() { k } else { format!("{k}/{n}") };
    let (comp, host) = if v1 {
        (
            st(e, &["deprecatedSource", "component"]),
            st(e, &["deprecatedSource", "host"]),
        )
    } else {
        (st(e, &["source", "component"]), st(e, &["source", "host"]))
    };
    let (comp, host) = if comp.is_empty() {
        (
            st(e, &["reportingController"]),
            st(e, &["reportingInstance"]),
        )
    } else {
        (comp, host)
    };
    let source = if host.is_empty() {
        comp
    } else {
        format!("{comp}, {host}")
    };
    let msg = g(&["message"], &["note"]);
    vec![
        cell_s(last),
        cell_s(st(e, &["type"])),
        cell_s(st(e, &["reason"])),
        cell_s(target),
        cell_s(st(e, &[obj, "fieldPath"])),
        cell_s(source),
        cell_s(msg.trim()),
        cell_s(first),
        cell_i(count),
        cell_s(st(e, &["metadata", "name"])),
    ]
}

fn service_cells(s: &Json) -> Vec<Json> {
    let ty = {
        let t = st(s, &["spec", "type"]);
        if t.is_empty() {
            "ClusterIP".into()
        } else {
            t
        }
    };
    let mut cip = st(s, &["spec", "clusterIP"]);
    if cip.is_empty() {
        cip = "<none>".into();
    }
    let ext_ips: Vec<String> = arr(s, &["spec", "externalIPs"])
        .iter()
        .filter_map(|x| x.str().map(String::from))
        .collect();
    let external = match ty.as_str() {
        "ClusterIP" | "NodePort" => or_none(ext_ips.join(",")),
        "LoadBalancer" => {
            let mut lb: Vec<String> = arr(s, &["status", "loadBalancer", "ingress"])
                .iter()
                .map(|i| {
                    let ip = st(i, &["ip"]);
                    if ip.is_empty() {
                        st(i, &["hostname"])
                    } else {
                        ip
                    }
                })
                .filter(|x| !x.is_empty())
                .collect();
            lb.extend(ext_ips);
            if lb.is_empty() {
                "<pending>".into()
            } else {
                lb.join(",")
            }
        }
        "ExternalName" => st(s, &["spec", "externalName"]),
        _ => "<unknown>".into(),
    };
    let ports: Vec<String> = arr(s, &["spec", "ports"])
        .iter()
        .map(|p| {
            let proto = {
                let x = st(p, &["protocol"]);
                if x.is_empty() {
                    "TCP".into()
                } else {
                    x
                }
            };
            let np = num(p, &["nodePort"]);
            if np > 0 {
                format!("{}:{np}/{proto}", num(p, &["port"]))
            } else {
                format!("{}/{proto}", num(p, &["port"]))
            }
        })
        .collect();
    vec![
        cell_s(st(s, &["metadata", "name"])),
        cell_s(ty),
        cell_s(cip),
        cell_s(external),
        cell_s(or_none(ports.join(","))),
        cell_s(age(s)),
        cell_s(map_selector(s.at(&["spec", "selector"]))),
    ]
}

/// 地址列表最多写 3 个，多的写 `+ N more...`（`formatEndpoints` 的写法）
fn first_three(list: Vec<String>, empty: &str) -> String {
    if list.is_empty() {
        return empty.into();
    }
    let n = list.len();
    let mut s = list.into_iter().take(3).collect::<Vec<_>>().join(",");
    if n > 3 {
        s.push_str(&format!(" + {} more...", n - 3));
    }
    s
}

fn quota_cells(q: &Json) -> (String, String) {
    let hard = q
        .at(&["status", "hard"])
        .or_else(|| q.at(&["spec", "hard"]))
        .and_then(Json::obj)
        .unwrap_or(&[]);
    let mut keys: Vec<&String> = hard.iter().map(|(k, _)| k).collect();
    keys.sort();
    let (mut req, mut lim) = (Vec::new(), Vec::new());
    for k in keys {
        let h = hard
            .iter()
            .find(|(kk, _)| kk == k)
            .and_then(|(_, v)| v.str().map(String::from).or_else(|| Some(v.to_string())))
            .unwrap_or_default();
        let u = q
            .at(&["status", "used", k])
            .map(|v| v.str().map(String::from).unwrap_or_else(|| v.to_string()))
            .unwrap_or_else(|| "0".into());
        let cell = format!("{k}: {u}/{h}");
        if k.starts_with("limits") {
            lim.push(cell);
        } else {
            req.push(cell);
        }
    }
    (req.join(", "), lim.join(", "))
}

/// 一个对象的一行单元格（和 `columns(kind)` 一一对应）
pub fn cells(kind: Kind, o: &Json) -> Vec<Json> {
    let name = st(o, &["metadata", "name"]);
    match kind {
        Kind::Pod => {
            let (ready, status, restarts) = pod_status(o);
            let gates = arr(o, &["spec", "readinessGates"]);
            let gates = if gates.is_empty() {
                "<none>".into()
            } else {
                let ok = gates
                    .iter()
                    .filter(|g| {
                        let t = st(g, &["conditionType"]);
                        arr(o, &["status", "conditions"])
                            .iter()
                            .any(|c| st(c, &["type"]) == t && st(c, &["status"]) == "True")
                    })
                    .count();
                format!("{ok}/{}", gates.len())
            };
            vec![
                cell_s(name),
                cell_s(ready),
                cell_s(status),
                cell_s(restarts),
                cell_s(age(o)),
                cell_s(or_none(st(o, &["status", "podIP"]))),
                cell_s(or_none(st(o, &["spec", "nodeName"]))),
                cell_s(or_none(st(o, &["status", "nominatedNodeName"]))),
                cell_s(gates),
            ]
        }
        Kind::Node => {
            let conds = arr(o, &["status", "conditions"]);
            let mut status = match conds.iter().find(|c| st(c, &["type"]) == "Ready") {
                Some(c) if st(c, &["status"]) == "True" => "Ready".to_string(),
                Some(_) => "NotReady".to_string(),
                None => "Unknown".to_string(),
            };
            if o.at(&["spec", "unschedulable"]).and_then(Json::bool) == Some(true) {
                status.push_str(",SchedulingDisabled");
            }
            let mut roles: Vec<String> = o
                .at(&["metadata", "labels"])
                .and_then(Json::obj)
                .unwrap_or(&[])
                .iter()
                .filter_map(|(k, v)| {
                    if let Some(r) = k.strip_prefix("node-role.kubernetes.io/") {
                        Some(r.to_string())
                    } else if k == "kubernetes.io/role" {
                        v.str().map(String::from)
                    } else {
                        None
                    }
                })
                .filter(|r| !r.is_empty())
                .collect();
            roles.sort();
            let addr = |t: &str| {
                or_none(
                    arr(o, &["status", "addresses"])
                        .iter()
                        .find(|a| st(a, &["type"]) == t)
                        .map(|a| st(a, &["address"]))
                        .unwrap_or_default(),
                )
            };
            let info = |k: &str| {
                let v = st(o, &["status", "nodeInfo", k]);
                if v.is_empty() {
                    "<unknown>".into()
                } else {
                    v
                }
            };
            vec![
                cell_s(name),
                cell_s(status),
                cell_s(or_none(roles.join(","))),
                cell_s(age(o)),
                cell_s(st(o, &["status", "nodeInfo", "kubeletVersion"])),
                cell_s(addr("InternalIP")),
                cell_s(addr("ExternalIP")),
                cell_s(info("osImage")),
                cell_s(info("kernelVersion")),
                cell_s(info("containerRuntimeVersion")),
            ]
        }
        Kind::Namespace => vec![
            cell_s(name),
            cell_s(st(o, &["status", "phase"])),
            cell_s(age(o)),
        ],
        Kind::Job => {
            let conds = arr(o, &["status", "conditions"]);
            let has = |t: &str| {
                conds
                    .iter()
                    .any(|c| st(c, &["type"]) == t && st(c, &["status"]) == "True")
            };
            let status = if has("Complete") {
                "Complete"
            } else if has("Failed") {
                "Failed"
            } else if o
                .at(&["metadata", "deletionTimestamp"])
                .is_some_and(|d| !matches!(d, Json::Null))
            {
                "Terminating"
            } else if has("SuccessCriteriaMet") {
                "SuccessCriteriaMet"
            } else if has("FailureTarget") {
                "FailureTarget"
            } else if o.at(&["spec", "suspend"]).and_then(Json::bool) == Some(true)
                || has("Suspended")
            {
                "Suspended"
            } else {
                "Running"
            };
            let succeeded = num(o, &["status", "succeeded"]);
            let completions = match o.at(&["spec", "completions"]).and_then(Json::i64) {
                Some(c) => format!("{succeeded}/{c}"),
                None => {
                    let par = num(o, &["spec", "parallelism"]);
                    if par > 1 {
                        format!("{succeeded}/1 of {par}")
                    } else {
                        format!("{succeeded}/1")
                    }
                }
            };
            let duration = match (
                ts(&st(o, &["status", "startTime"])),
                ts(&st(o, &["status", "completionTime"])),
            ) {
                (None, _) => String::new(),
                (Some(s), None) => human(now() - s),
                (Some(s), Some(c)) => human(c - s),
            };
            let (cn, im) = containers(o.at(&["spec", "template", "spec"]));
            vec![
                cell_s(name),
                cell_s(status),
                cell_s(completions),
                cell_s(duration),
                cell_s(age(o)),
                cell_s(cn),
                cell_s(im),
                cell_s(label_selector(o.at(&["spec", "selector"]))),
            ]
        }
        Kind::Deployment => {
            let (cn, im) = containers(o.at(&["spec", "template", "spec"]));
            vec![
                cell_s(name),
                cell_s(format!(
                    "{}/{}",
                    num(o, &["status", "readyReplicas"]),
                    o.at(&["spec", "replicas"]).and_then(Json::i64).unwrap_or(1)
                )),
                cell_i(num(o, &["status", "updatedReplicas"])),
                cell_i(num(o, &["status", "availableReplicas"])),
                cell_s(age(o)),
                cell_s(cn),
                cell_s(im),
                cell_s(label_selector(o.at(&["spec", "selector"]))),
            ]
        }
        Kind::DaemonSet => {
            let (cn, im) = containers(o.at(&["spec", "template", "spec"]));
            vec![
                cell_s(name),
                cell_i(num(o, &["status", "desiredNumberScheduled"])),
                cell_i(num(o, &["status", "currentNumberScheduled"])),
                cell_i(num(o, &["status", "numberReady"])),
                cell_i(num(o, &["status", "updatedNumberScheduled"])),
                cell_i(num(o, &["status", "numberAvailable"])),
                cell_s(map_selector(o.at(&[
                    "spec",
                    "template",
                    "spec",
                    "nodeSelector",
                ]))),
                cell_s(age(o)),
                cell_s(cn),
                cell_s(im),
                cell_s(label_selector(o.at(&["spec", "selector"]))),
            ]
        }
        Kind::StatefulSet => {
            let (cn, im) = containers(o.at(&["spec", "template", "spec"]));
            vec![
                cell_s(name),
                cell_s(format!(
                    "{}/{}",
                    num(o, &["status", "readyReplicas"]),
                    o.at(&["spec", "replicas"]).and_then(Json::i64).unwrap_or(1)
                )),
                cell_s(age(o)),
                cell_s(cn),
                cell_s(im),
            ]
        }
        Kind::CronJob => {
            let (cn, im) = containers(o.at(&["spec", "jobTemplate", "spec", "template", "spec"]));
            let last = st(o, &["status", "lastScheduleTime"]);
            vec![
                cell_s(name),
                cell_s(st(o, &["spec", "schedule"])),
                cell_s(or_none(st(o, &["spec", "timeZone"]))),
                cell_s(
                    if o.at(&["spec", "suspend"]).and_then(Json::bool) == Some(true) {
                        "True"
                    } else {
                        "False"
                    },
                ),
                cell_i(arr(o, &["status", "active"]).len() as i64),
                cell_s(if last.is_empty() {
                    "<none>".into()
                } else {
                    since(&last)
                }),
                cell_s(age(o)),
                cell_s(cn),
                cell_s(im),
                cell_s(label_selector(o.at(&[
                    "spec",
                    "jobTemplate",
                    "spec",
                    "selector",
                ]))),
            ]
        }
        Kind::ConfigMap => {
            let n = o.get("data").and_then(Json::obj).map_or(0, |d| d.len())
                + o.get("binaryData")
                    .and_then(Json::obj)
                    .map_or(0, |d| d.len());
            vec![cell_s(name), cell_i(n as i64), cell_s(age(o))]
        }
        Kind::Secret => {
            let n = o.get("data").and_then(Json::obj).map_or(0, |d| d.len());
            vec![
                cell_s(name),
                cell_s(st(o, &["type"])),
                cell_i(n as i64),
                cell_s(age(o)),
            ]
        }
        Kind::Service => service_cells(o),
        Kind::ServiceAccount => vec![
            cell_s(name),
            cell_i(arr(o, &["secrets"]).len() as i64),
            cell_s(age(o)),
        ],
        Kind::Event => event_cells(o, false),
        Kind::EventV1 => event_cells(o, true),
        Kind::PersistentVolumeClaim => {
            let mut phase = st(o, &["status", "phase"]);
            if o.at(&["metadata", "deletionTimestamp"])
                .is_some_and(|d| !matches!(d, Json::Null))
            {
                phase = "Terminating".into();
            }
            let vol = st(o, &["spec", "volumeName"]);
            let (cap, modes) = if vol.is_empty() {
                (String::new(), String::new())
            } else {
                (
                    st(o, &["status", "capacity", "storage"]),
                    access_modes(arr(o, &["status", "accessModes"])),
                )
            };
            let vac = st(o, &["spec", "volumeAttributesClassName"]);
            let mode = st(o, &["spec", "volumeMode"]);
            vec![
                cell_s(name),
                cell_s(phase),
                cell_s(vol),
                cell_s(cap),
                cell_s(modes),
                cell_s(st(o, &["spec", "storageClassName"])),
                cell_s(if vac.is_empty() {
                    "<unset>".into()
                } else {
                    vac
                }),
                cell_s(age(o)),
                cell_s(if mode.is_empty() {
                    "<unset>".into()
                } else {
                    mode
                }),
            ]
        }
        Kind::PersistentVolume => {
            let mut phase = st(o, &["status", "phase"]);
            if o.at(&["metadata", "deletionTimestamp"])
                .is_some_and(|d| !matches!(d, Json::Null))
            {
                phase = "Terminating".into();
            }
            let claim = match o.at(&["spec", "claimRef"]) {
                Some(c) if !matches!(c, Json::Null) => {
                    format!("{}/{}", st(c, &["namespace"]), st(c, &["name"]))
                }
                _ => String::new(),
            };
            let vac = st(o, &["spec", "volumeAttributesClassName"]);
            let mode = st(o, &["spec", "volumeMode"]);
            vec![
                cell_s(name),
                cell_s(st(o, &["spec", "capacity", "storage"])),
                cell_s(access_modes(arr(o, &["spec", "accessModes"]))),
                cell_s(st(o, &["spec", "persistentVolumeReclaimPolicy"])),
                cell_s(phase),
                cell_s(claim),
                cell_s(st(o, &["spec", "storageClassName"])),
                cell_s(if vac.is_empty() {
                    "<unset>".into()
                } else {
                    vac
                }),
                cell_s(st(o, &["status", "reason"])),
                cell_s(age(o)),
                cell_s(if mode.is_empty() {
                    "<unset>".into()
                } else {
                    mode
                }),
            ]
        }
        Kind::StorageClass => {
            let default = [
                "storageclass.kubernetes.io/is-default-class",
                "storageclass.beta.kubernetes.io/is-default-class",
            ]
            .iter()
            .any(|a| st(o, &["metadata", "annotations", a]) == "true");
            let or = |p: &[&str], d: &str| {
                let v = st(o, p);
                if v.is_empty() {
                    d.to_string()
                } else {
                    v
                }
            };
            vec![
                cell_s(if default {
                    format!("{name} (default)")
                } else {
                    name
                }),
                cell_s(st(o, &["provisioner"])),
                cell_s(or(&["reclaimPolicy"], "Delete")),
                cell_s(or(&["volumeBindingMode"], "Immediate")),
                cell_s(
                    if o.get("allowVolumeExpansion").and_then(Json::bool) == Some(true) {
                        "true"
                    } else {
                        "false"
                    },
                ),
                cell_s(age(o)),
            ]
        }
        Kind::Role | Kind::ClusterRole | Kind::LimitRange => vec![
            cell_s(name),
            cell_s(st(o, &["metadata", "creationTimestamp"])),
        ],
        Kind::RoleBinding | Kind::ClusterRoleBinding => {
            let mut users = Vec::new();
            let mut groups = Vec::new();
            let mut sas = Vec::new();
            for s in arr(o, &["subjects"]) {
                match st(s, &["kind"]).as_str() {
                    "User" => users.push(st(s, &["name"])),
                    "Group" => groups.push(st(s, &["name"])),
                    "ServiceAccount" => {
                        sas.push(format!("{}/{}", st(s, &["namespace"]), st(s, &["name"])))
                    }
                    _ => {}
                }
            }
            vec![
                cell_s(name),
                cell_s(format!(
                    "{}/{}",
                    st(o, &["roleRef", "kind"]),
                    st(o, &["roleRef", "name"])
                )),
                cell_s(age(o)),
                cell_s(users.join(", ")),
                cell_s(groups.join(", ")),
                cell_s(sas.join(", ")),
            ]
        }
        Kind::ReplicaSet => {
            let (cn, im) = containers(o.at(&["spec", "template", "spec"]));
            vec![
                cell_s(name),
                cell_i(o.at(&["spec", "replicas"]).and_then(Json::i64).unwrap_or(1)),
                cell_i(num(o, &["status", "replicas"])),
                cell_i(num(o, &["status", "readyReplicas"])),
                cell_s(age(o)),
                cell_s(cn),
                cell_s(im),
                cell_s(label_selector(o.at(&["spec", "selector"]))),
            ]
        }
        Kind::Lease => vec![
            cell_s(name),
            cell_s(st(o, &["spec", "holderIdentity"])),
            cell_s(age(o)),
        ],
        Kind::NetworkPolicy => vec![
            cell_s(name),
            cell_s(label_selector(o.at(&["spec", "podSelector"]))),
            cell_s(age(o)),
        ],
        Kind::Endpoints => {
            let mut list = Vec::new();
            for s in arr(o, &["subsets"]) {
                let ports = arr(s, &["ports"]);
                for a in arr(s, &["addresses"]) {
                    let ip = st(a, &["ip"]);
                    if ports.is_empty() {
                        list.push(ip.clone());
                    }
                    for p in ports {
                        list.push(format!("{ip}:{}", num(p, &["port"])));
                    }
                }
            }
            vec![
                cell_s(name),
                cell_s(first_three(list, "<none>")),
                cell_s(age(o)),
            ]
        }
        Kind::ResourceQuota => {
            let (r, l) = quota_cells(o);
            vec![cell_s(name), cell_s(age(o)), cell_s(r), cell_s(l)]
        }
        Kind::EndpointSlice => {
            let ports: Vec<String> = arr(o, &["ports"])
                .iter()
                .map(|p| num(p, &["port"]).to_string())
                .collect();
            let addrs: Vec<String> = arr(o, &["endpoints"])
                .iter()
                .flat_map(|e| {
                    arr(e, &["addresses"])
                        .iter()
                        .filter_map(|a| a.str().map(String::from))
                })
                .collect();
            vec![
                cell_s(name),
                cell_s(st(o, &["addressType"])),
                cell_s(if ports.is_empty() {
                    "<unset>".into()
                } else {
                    ports.join(",")
                }),
                cell_s(first_three(addrs, "<unset>")),
                cell_s(age(o)),
            ]
        }
        Kind::Ingress => {
            let mut hosts: Vec<String> = arr(o, &["spec", "rules"])
                .iter()
                .map(|r| st(r, &["host"]))
                .filter(|h| !h.is_empty())
                .collect();
            hosts.dedup();
            let addr: Vec<String> = arr(o, &["status", "loadBalancer", "ingress"])
                .iter()
                .map(|i| {
                    let ip = st(i, &["ip"]);
                    if ip.is_empty() {
                        st(i, &["hostname"])
                    } else {
                        ip
                    }
                })
                .filter(|x| !x.is_empty())
                .collect();
            let tls = !arr(o, &["spec", "tls"]).is_empty();
            vec![
                cell_s(name),
                cell_s(or_none(st(o, &["spec", "ingressClassName"]))),
                cell_s(if hosts.is_empty() {
                    "*".into()
                } else {
                    hosts.join(",")
                }),
                cell_s(addr.join(",")),
                cell_s(if tls { "80, 443" } else { "80" }),
                cell_s(age(o)),
            ]
        }
        Kind::IngressClass => {
            let params = match o.at(&["spec", "parameters"]) {
                Some(p) if !matches!(p, Json::Null) => {
                    let g = st(p, &["apiGroup"]);
                    let k = st(p, &["kind"]);
                    let kind = if g.is_empty() { k } else { format!("{k}.{g}") };
                    format!("{kind}/{}", st(p, &["name"]))
                }
                _ => "<none>".into(),
            };
            vec![
                cell_s(name),
                cell_s(st(o, &["spec", "controller"])),
                cell_s(params),
                cell_s(age(o)),
            ]
        }
        Kind::ControllerRevision => {
            let ctrl = arr(o, &["metadata", "ownerReferences"])
                .iter()
                .find(|r| r.get("controller").and_then(Json::bool) == Some(true))
                .map(|r| {
                    let av = st(r, &["apiVersion"]);
                    let g = av.split_once('/').map(|x| x.0).unwrap_or("");
                    let k = st(r, &["kind"]).to_lowercase();
                    let kind = if g.is_empty() { k } else { format!("{k}.{g}") };
                    format!("{kind}/{}", st(r, &["name"]))
                })
                .unwrap_or_else(|| "<none>".into());
            vec![
                cell_s(name),
                cell_s(ctrl),
                cell_i(num(o, &["revision"])),
                cell_s(age(o)),
            ]
        }
        Kind::PriorityClass => {
            let pp = st(o, &["preemptionPolicy"]);
            vec![
                cell_s(name),
                cell_i(num(o, &["value"])),
                Json::Bool(o.get("globalDefault").and_then(Json::bool) == Some(true)),
                cell_s(age(o)),
                cell_s(if pp.is_empty() {
                    "PreemptLowerPriority".into()
                } else {
                    pp
                }),
            ]
        }
        Kind::PodDisruptionBudget => {
            let v = |k: &str| match o.at(&["spec", k]) {
                Some(Json::Str(s)) => s.clone(),
                Some(Json::Num(n)) => (*n as i64).to_string(),
                _ => "N/A".into(),
            };
            vec![
                cell_s(name),
                cell_s(v("minAvailable")),
                cell_s(v("maxUnavailable")),
                cell_i(num(o, &["status", "disruptionsAllowed"])),
                cell_s(age(o)),
            ]
        }
        Kind::CertificateSigningRequest => {
            let mut conds: Vec<String> = arr(o, &["status", "conditions"])
                .iter()
                .map(|c| st(c, &["type"]))
                .collect();
            if !st(o, &["status", "certificate"]).is_empty() {
                conds.push("Issued".into());
            }
            let dur = match o.at(&["spec", "expirationSeconds"]).and_then(Json::i64) {
                Some(s) => human(s),
                None => "<none>".into(),
            };
            vec![
                cell_s(name),
                cell_s(age(o)),
                cell_s(st(o, &["spec", "signerName"])),
                cell_s(st(o, &["spec", "username"])),
                cell_s(dur),
                cell_s(if conds.is_empty() {
                    "Pending".into()
                } else {
                    conds.join(",")
                }),
            ]
        }
    }
}

/// 两个列名是不是同一列（akd 的文本表格写 `LAST-SEEN`、Kubernetes 写 `Last Seen`）
pub fn same_col(a: &str, b: &str) -> bool {
    let n = |s: &str| {
        s.chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .collect::<String>()
            .to_ascii_lowercase()
    };
    n(a) == n(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crd_served_builtins_have_kubernetes_columns() {
        let h = Json::parse(r#"{"metadata":{"name":"h"},"spec":{"scaleTargetRef":{"kind":"Deployment","name":"web"},"minReplicas":1,"maxReplicas":3,"metrics":[{"type":"Resource","resource":{"name":"cpu","target":{"type":"Utilization","averageUtilization":50}}}]},"status":{"currentReplicas":2,"currentMetrics":[{"type":"Resource","resource":{"name":"cpu","current":{"averageUtilization":75}}}]}}"#).unwrap();
        let c = ext_cells("HorizontalPodAutoscaler", &h);
        assert_eq!(c[1].str(), Some("Deployment/web"));
        assert_eq!(c[2].str(), Some("cpu: 75%/50%"));
        assert_eq!(c[3].str(), Some("1"));
        let b = Json::parse(r#"{"metadata":{"name":"b"},"spec":{"policyName":"p","paramRef":{"namespace":"ns","name":"cfg"}}}"#).unwrap();
        assert_eq!(
            ext_cells("ValidatingAdmissionPolicyBinding", &b)[2].str(),
            Some("ns/cfg")
        );
        for (g, k) in [
            ("autoscaling", "HorizontalPodAutoscaler"),
            ("storage.k8s.io", "CSIDriver"),
            ("flowcontrol.apiserver.k8s.io", "PriorityLevelConfiguration"),
            ("apiregistration.k8s.io", "APIService"),
        ] {
            assert_eq!(
                ext_columns(g, k).unwrap().len(),
                ext_cells(k, &h).len(),
                "{k}"
            );
        }
        assert!(ext_columns("gateway.networking.k8s.io", "Gateway").is_none());
    }

    #[test]
    fn human_durations_match_apimachinery() {
        for (s, want) in [
            (5, "5s"),
            (119, "119s"),
            (150, "2m30s"),
            (600, "10m"),
            (3 * 3600 + 5 * 60, "3h5m"),
            (10 * 3600, "10h"),
            (3 * 86400 + 3600, "3d1h"),
            (30 * 86400, "30d"),
            (800 * 86400, "2y70d"),
        ] {
            assert_eq!(human(s), want, "{s}");
        }
    }

    #[test]
    fn every_kind_has_one_cell_per_column() {
        let o =
            Json::parse(r#"{"metadata":{"name":"x","creationTimestamp":"2020-01-01T00:00:00Z"}}"#)
                .unwrap();
        for k in Kind::ALL {
            assert_eq!(cells(k, &o).len(), columns(k).len(), "{k:?}");
        }
        assert_eq!(cells(Kind::EventV1, &o).len(), columns(Kind::EventV1).len());
    }

    #[test]
    fn pod_and_service_cells() {
        let p = Json::parse(r#"{"metadata":{"name":"p"},"spec":{"containers":[{"name":"a"},{"name":"b"}],"nodeName":"n1"},"status":{"phase":"Running","podIP":"10.0.0.1","containerStatuses":[{"name":"a","ready":true,"restartCount":2,"state":{"running":{}}},{"name":"b","ready":false,"restartCount":1,"state":{"waiting":{"reason":"CrashLoopBackOff"}}}]}}"#).unwrap();
        let c = cells(Kind::Pod, &p);
        assert_eq!(c[1].str(), Some("1/2"));
        assert_eq!(c[2].str(), Some("CrashLoopBackOff"));
        assert_eq!(c[3].str(), Some("3"));
        assert_eq!(c[6].str(), Some("n1"));
        let s = Json::parse(r#"{"metadata":{"name":"web"},"spec":{"type":"NodePort","clusterIP":"10.96.0.10","ports":[{"port":80,"nodePort":30080,"protocol":"TCP"},{"port":53,"protocol":"UDP"}],"selector":{"b":"2","a":"1"}}}"#).unwrap();
        let c = cells(Kind::Service, &s);
        assert_eq!(c[3].str(), Some("<none>"));
        assert_eq!(c[4].str(), Some("80:30080/TCP,53/UDP"));
        assert_eq!(c[6].str(), Some("a=1,b=2"));
        let sel = Json::parse(r#"{"matchLabels":{"app":"x"},"matchExpressions":[{"key":"tier","operator":"In","values":["a","b"]},{"key":"gone","operator":"DoesNotExist"}]}"#).unwrap();
        assert_eq!(label_selector(Some(&sel)), "app=x,tier in (a,b),!gone");
        assert!(same_col("LAST-SEEN", "Last Seen"));
        assert!(same_col("PORT(S)", "Port(s)"));
    }
}

// ------------------------------------------------------------------ 经 CRD 机制提供的内置资源

/// extres.rs 里那些经 CRD 机制提供的内置资源（HPA、webhook 配置、CSI、ValidatingAdmissionPolicy、
/// APF……）的 Kubernetes 列；别的（真正的 CRD、Gateway API、快照）按 CRD 的打印列
pub fn ext_columns(group: &str, kind: &str) -> Option<&'static [Col]> {
    Some(match (group, kind) {
        (
            "admissionregistration.k8s.io",
            "MutatingWebhookConfiguration" | "ValidatingWebhookConfiguration",
        ) => &[("Name", S, 0), ("Webhooks", I, 0), ("Age", S, 0)],
        ("storage.k8s.io", "CSIDriver") => &[
            ("Name", S, 0),
            ("AttachRequired", "boolean", 0),
            ("PodInfoOnMount", "boolean", 0),
            ("StorageCapacity", "boolean", 0),
            ("TokenRequests", S, 0),
            ("RequiresRepublish", "boolean", 0),
            ("Modes", S, 0),
            ("Age", S, 0),
        ],
        ("storage.k8s.io", "CSINode") => &[("Name", S, 0), ("Drivers", I, 0), ("Age", S, 0)],
        ("storage.k8s.io", "VolumeAttachment") => &[
            ("Name", S, 0),
            ("Attacher", S, 0),
            ("PV", S, 0),
            ("Node", S, 0),
            ("Attached", "boolean", 0),
            ("Age", S, 0),
        ],
        ("autoscaling", "HorizontalPodAutoscaler") => &[
            ("Name", S, 0),
            ("Reference", S, 0),
            ("Targets", S, 0),
            ("MinPods", S, 0),
            ("MaxPods", I, 0),
            ("Replicas", I, 0),
            ("Age", S, 0),
        ],
        ("node.k8s.io", "RuntimeClass") => &[("Name", S, 0), ("Handler", S, 0), ("Age", S, 0)],
        ("admissionregistration.k8s.io", "ValidatingAdmissionPolicy") => &[
            ("Name", S, 0),
            ("Validations", I, 0),
            ("ParamKind", S, 0),
            ("Age", S, 0),
        ],
        ("admissionregistration.k8s.io", "ValidatingAdmissionPolicyBinding") => &[
            ("Name", S, 0),
            ("PolicyName", S, 0),
            ("ParamRef", S, 0),
            ("Age", S, 0),
        ],
        ("apiregistration.k8s.io", "APIService") => &[
            ("Name", S, 0),
            ("Service", S, 0),
            ("Available", S, 0),
            ("Age", S, 0),
        ],
        ("flowcontrol.apiserver.k8s.io", "FlowSchema") => &[
            ("Name", S, 0),
            ("PriorityLevel", S, 0),
            ("MatchingPrecedence", S, 0),
            ("DistinguisherMethod", S, 0),
            ("Age", S, 0),
            ("MissingPL", S, 0),
        ],
        ("flowcontrol.apiserver.k8s.io", "PriorityLevelConfiguration") => &[
            ("Name", S, 0),
            ("Type", S, 0),
            ("NominalConcurrencyShares", S, 0),
            ("Queues", S, 0),
            ("HandSize", S, 0),
            ("QueueLengthLimit", S, 0),
            ("Age", S, 0),
        ],
        _ => return None,
    })
}

fn bool_or(o: &Json, p: &[&str], d: bool) -> Json {
    Json::Bool(o.at(p).and_then(Json::bool).unwrap_or(d))
}

fn num_text(o: &Json, p: &[&str]) -> Option<String> {
    o.at(p).and_then(Json::i64).map(|n| n.to_string())
}

/// HPA 的 TARGETS（`cpu: 25%/50%`、`memory: <unknown>/100Mi`……，和 kubectl 一样最多显示 2 个，多的写 `+ N more...`）
fn hpa_targets(o: &Json) -> String {
    let metrics = arr(o, &["spec", "metrics"]);
    let current = arr(o, &["status", "currentMetrics"]);
    if metrics.is_empty() {
        return "<none>".into();
    }
    let mut out = Vec::new();
    for (i, m) in metrics.iter().enumerate() {
        let ty = st(m, &["type"]);
        let cur = current.get(i);
        let text = match ty.as_str() {
            "Resource" | "ContainerResource" => {
                let sub = if ty == "Resource" {
                    "resource"
                } else {
                    "containerResource"
                };
                let name = st(m, &[sub, "name"]);
                let target = m.at(&[sub, "target"]);
                let (want, have) = match target
                    .and_then(|t| t.get("averageUtilization"))
                    .and_then(Json::i64)
                {
                    Some(u) => (
                        format!("{u}%"),
                        cur.and_then(|c| c.at(&[sub, "current", "averageUtilization"]))
                            .and_then(Json::i64)
                            .map(|v| format!("{v}%")),
                    ),
                    None => (
                        target
                            .and_then(|t| t.get("averageValue").or_else(|| t.get("value")))
                            .map(|v| v.str().map(String::from).unwrap_or_else(|| v.to_string()))
                            .unwrap_or_default(),
                        cur.and_then(|c| c.at(&[sub, "current", "averageValue"]))
                            .map(|v| v.str().map(String::from).unwrap_or_else(|| v.to_string())),
                    ),
                };
                format!(
                    "{name}: {}/{want}",
                    have.unwrap_or_else(|| "<unknown>".into())
                )
            }
            "Pods" | "Object" | "External" => {
                let sub = match ty.as_str() {
                    "Pods" => "pods",
                    "Object" => "object",
                    _ => "external",
                };
                let t = m.at(&[sub, "target"]);
                let want = t
                    .and_then(|t| t.get("averageValue").or_else(|| t.get("value")))
                    .map(|v| v.str().map(String::from).unwrap_or_else(|| v.to_string()))
                    .unwrap_or_default();
                let have = cur
                    .and_then(|c| {
                        c.at(&[sub, "current", "averageValue"])
                            .or_else(|| c.at(&[sub, "current", "value"]))
                    })
                    .map(|v| v.str().map(String::from).unwrap_or_else(|| v.to_string()))
                    .unwrap_or_else(|| "<unknown>".into());
                format!("{have}/{want}")
            }
            _ => "<unknown type>".into(),
        };
        out.push(text);
    }
    if out.len() > 2 {
        let n = out.len() - 2;
        out.truncate(2);
        return format!("{} + {n} more...", out.join(", "));
    }
    out.join(", ")
}

pub fn ext_cells(kind: &str, o: &Json) -> Vec<Json> {
    let name = cell_s(st(o, &["metadata", "name"]));
    let age = cell_s(age(o));
    match kind {
        "MutatingWebhookConfiguration" | "ValidatingWebhookConfiguration" => {
            vec![name, cell_i(arr(o, &["webhooks"]).len() as i64), age]
        }
        "CSIDriver" => {
            let tokens: Vec<String> = arr(o, &["spec", "tokenRequests"])
                .iter()
                .map(|t| {
                    let a = st(t, &["audience"]);
                    if a.is_empty() {
                        "<api-server-audience>".into()
                    } else {
                        a
                    }
                })
                .collect();
            let modes: Vec<String> = arr(o, &["spec", "volumeLifecycleModes"])
                .iter()
                .filter_map(|m| m.str().map(String::from))
                .collect();
            vec![
                name,
                bool_or(o, &["spec", "attachRequired"], true),
                bool_or(o, &["spec", "podInfoOnMount"], false),
                bool_or(o, &["spec", "storageCapacity"], false),
                cell_s(if tokens.is_empty() {
                    "<unset>".into()
                } else {
                    tokens.join(",")
                }),
                bool_or(o, &["spec", "requiresRepublish"], false),
                cell_s(if modes.is_empty() {
                    "Persistent".into()
                } else {
                    modes.join(",")
                }),
                age,
            ]
        }
        "CSINode" => vec![name, cell_i(arr(o, &["spec", "drivers"]).len() as i64), age],
        "VolumeAttachment" => vec![
            name,
            cell_s(st(o, &["spec", "attacher"])),
            cell_s(st(o, &["spec", "source", "persistentVolumeName"])),
            cell_s(st(o, &["spec", "nodeName"])),
            bool_or(o, &["status", "attached"], false),
            age,
        ],
        "HorizontalPodAutoscaler" => vec![
            name,
            cell_s(format!(
                "{}/{}",
                st(o, &["spec", "scaleTargetRef", "kind"]),
                st(o, &["spec", "scaleTargetRef", "name"])
            )),
            cell_s(hpa_targets(o)),
            cell_s(num_text(o, &["spec", "minReplicas"]).unwrap_or_else(|| "<unset>".into())),
            cell_i(num(o, &["spec", "maxReplicas"])),
            cell_i(num(o, &["status", "currentReplicas"])),
            age,
        ],
        "RuntimeClass" => vec![name, cell_s(st(o, &["handler"])), age],
        "ValidatingAdmissionPolicy" => {
            let pk = match o.at(&["spec", "paramKind"]) {
                Some(p) if !matches!(p, Json::Null) => {
                    format!("{}/{}", st(p, &["apiVersion"]), st(p, &["kind"]))
                }
                _ => "<unset>".into(),
            };
            vec![
                name,
                cell_i(arr(o, &["spec", "validations"]).len() as i64),
                cell_s(pk),
                age,
            ]
        }
        "ValidatingAdmissionPolicyBinding" => {
            let pr = match o.at(&["spec", "paramRef"]) {
                Some(p) if !matches!(p, Json::Null) => {
                    let n = st(p, &["name"]);
                    let n = if n.is_empty() { "*".to_string() } else { n };
                    let ns = st(p, &["namespace"]);
                    if ns.is_empty() {
                        n
                    } else {
                        format!("{ns}/{n}")
                    }
                }
                _ => "<unset>".into(),
            };
            vec![
                name,
                cell_s(st(o, &["spec", "policyName"])),
                cell_s(pr),
                age,
            ]
        }
        "APIService" => {
            let svc = match o.at(&["spec", "service"]) {
                Some(s) if !matches!(s, Json::Null) => {
                    format!("{}/{}", st(s, &["namespace"]), st(s, &["name"]))
                }
                _ => "Local".into(),
            };
            let avail = arr(o, &["status", "conditions"])
                .iter()
                .find(|c| st(c, &["type"]) == "Available")
                .map(|c| {
                    let s = st(c, &["status"]);
                    let r = st(c, &["reason"]);
                    if s == "True" || r.is_empty() {
                        s
                    } else {
                        format!("{s} ({r})")
                    }
                })
                .unwrap_or_else(|| "Unknown".into());
            vec![name, cell_s(svc), cell_s(avail), age]
        }
        "FlowSchema" => {
            let dm = st(o, &["spec", "distinguisherMethod", "type"]);
            let missing = arr(o, &["status", "conditions"])
                .iter()
                .find(|c| st(c, &["type"]) == "Dangling")
                .map(|c| st(c, &["status"]))
                .unwrap_or_else(|| "?".into());
            vec![
                name,
                cell_s(st(o, &["spec", "priorityLevelConfiguration", "name"])),
                cell_s(num_text(o, &["spec", "matchingPrecedence"]).unwrap_or_default()),
                cell_s(if dm.is_empty() { "*".into() } else { dm }),
                age,
                cell_s(missing),
            ]
        }
        "PriorityLevelConfiguration" => {
            let ty = st(o, &["spec", "type"]);
            let none = || "<none>".to_string();
            let (shares, q, h, l) = if ty == "Limited" {
                let lim = |k: &[&str]| {
                    let mut p = vec!["spec", "limited"];
                    p.extend_from_slice(k);
                    num_text(o, &p).unwrap_or_else(none)
                };
                (
                    lim(&["nominalConcurrencyShares"]),
                    lim(&["limitResponse", "queuing", "queues"]),
                    lim(&["limitResponse", "queuing", "handSize"]),
                    lim(&["limitResponse", "queuing", "queueLengthLimit"]),
                )
            } else {
                (
                    num_text(o, &["spec", "exempt", "nominalConcurrencyShares"])
                        .unwrap_or_else(none),
                    none(),
                    none(),
                    none(),
                )
            };
            vec![
                name,
                cell_s(ty),
                cell_s(shares),
                cell_s(q),
                cell_s(h),
                cell_s(l),
                age,
            ]
        }
        _ => vec![name, age],
    }
}
