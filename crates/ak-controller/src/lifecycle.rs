//! Pod 的生命周期：探针（readiness / liveness / startup）、`lifecycle.preStop` / `postStart` 钩子
//! 和优雅终止（`terminationGracePeriodSeconds`、`deletionTimestamp`）。
//!
//! 探针由控制面跑（相当于 kubelet，探针请求经节点链路送到 Pod）：
//!
//! - `httpGet`：按 `path`、`port`（数字或 `containers[0].ports[].name`）发 GET，200–399 算成功，
//!   `timeoutSeconds` 内没回答算失败；
//! - `tcpSocket`：Pod 在跑、并且在这个端口上接请求（`ports`、镜像容器的端口）就算成功；
//! - `exec` / `grpc`：不执行，当作成功（AgentScript 的 Pod 没有单独执行命令的地方）。
//!
//! `initialDelaySeconds`、`periodSeconds`、`timeoutSeconds`、`successThreshold`、`failureThreshold`
//! 和 k8s 一样。startupProbe 成功之前另外两种不跑、Pod 不 Ready；readinessProbe 决定 Pod 的 `Ready`
//! 条件、`containerStatuses[].ready` 和它在不在 Service 的端点里（Deployment 的可用副本也按它算）；
//! liveness / startup 失败到 `failureThreshold` 次时重启容器（停掉这一次运行、重新调度，`restartCount` 加一，
//! 事件是 `Unhealthy` 和 `Killing`）。
//!
//! 优雅终止：Pod 写了 `terminationGracePeriodSeconds` 或 `preStop` 时，删除（API 的 DELETE、驱逐、
//! NoExecute 污点）先给 Pod 打上 `deletionTimestamp`（`kubectl get` 显示 Terminating），马上从 Service 的
//! 端点里拿掉，跑 `preStop`（`sleep.seconds`、`httpGet`；`exec` 不执行），然后：镜像容器的节点发 SIGTERM，
//! 程序退出或宽限期到了才删；AgentScript 的服务型 Pod 在 preStop 之后就停；跑完就结束的 AgentScript Pod
//! 接着跑到结束或宽限期到（AgentScript 没有 SIGTERM，宽限期就是留给它把这一次做完的时间）。
//! `gracePeriodSeconds`（`kubectl delete --grace-period`，`--force --grace-period=0` 立刻删）能改短。
//! 没写这两个字段（或者宽限期写的是默认的 30）的 Pod 和以前一样马上删（镜像容器照常由节点按默认 30 秒发 SIGTERM）。
//! 控制器自己删的 Pod（缩容、滚动更新、抢占）不走优雅终止。
use crate::json::{self, Json, Obj};
use crate::state::{unix_now, ObjRef, Phase, State, Task};
use std::collections::BTreeMap;
use std::sync::mpsc;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Handler {
    Http {
        path: String,
        port: u16,
        scheme: String,
    },
    Tcp {
        port: u16,
    },
    Exec(Vec<String>),
    Grpc {
        port: u16,
    },
    /// 只有钩子有：`sleep.seconds`
    Sleep(u64),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Probe {
    pub handler: Handler,
    pub initial: u64,
    pub period: u64,
    pub timeout: u64,
    pub success: u32,
    pub failure: u32,
}

/// Pod 规格里和生命周期有关的字段
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Spec {
    pub readiness: Option<Probe>,
    pub liveness: Option<Probe>,
    pub startup: Option<Probe>,
    pub pre_stop: Option<Handler>,
    pub post_start: Option<Handler>,
    /// 写在 spec 里的 `terminationGracePeriodSeconds`
    pub grace: Option<u64>,
}

/// Pod 运行时的生命周期状态（持久化的只有 `deleting`）
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PodLife {
    /// 每个容器的探针结果，按容器的下标（0 是 containers[0]，多容器 Pod 里 `PodImage::more[i]` 是 i+1）
    pub ctrs: BTreeMap<u16, CtrLife>,
    pub deleting: Option<Deleting>,
}

/// 一个容器的探针结果
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CtrLife {
    /// 结果属于容器的哪一次运行（单容器 Pod 是 Task::attempts；多容器 Pod 里高 32 位是
    /// Task::attempts、低 32 位是节点报的这个容器的 restartCount）
    pub gen: u64,
    /// readinessProbe 的结果（没有 readinessProbe 时看 `started`）
    pub ready: bool,
    /// startupProbe 过了（没有 startupProbe 时一跑起来就是）
    pub started: bool,
    /// 这一次运行已经因为 liveness / startup 失败叫节点停掉了（多容器 Pod），等它重启
    pub killed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Deleting {
    /// 开始删除的时间（unix 秒）和宽限期
    pub since: u64,
    pub grace: u64,
    /// preStop 做完了
    pub hook_done: bool,
    /// 已经给节点发过停止（镜像容器的 SIGTERM）
    pub stop_sent: bool,
}

/// 控制面进程里的探针状态（不持久化：换了主副本从头探）
#[derive(Default)]
pub struct Runtime {
    /// (Pod, 容器下标, 探针种类；9 是 postStart)
    probes: BTreeMap<(u64, u16, u8), ProbeRt>,
    /// preStop 的 httpGet：(Pod, 容器下标) → 等着的回答和最晚的时刻；None 是已经做完了
    hooks: BTreeMap<(u64, u16), Option<(mpsc::Receiver<(u16, String)>, Instant)>>,
}

struct ProbeRt {
    gen: u64,
    next: Instant,
    succ: u32,
    fail: u32,
    inflight: Option<(mpsc::Receiver<(u16, String)>, Instant)>,
}

/// k8s 的默认宽限期
pub const DEFAULT_GRACE: u64 = 30;

const KINDS: [(u8, &str); 3] = [(0, "Startup"), (1, "Liveness"), (2, "Readiness")];

// ------------------------------------------------------------------ 解析

fn container<'a>(spec: &'a Json) -> Option<&'a Json> {
    spec.get("containers")
        .and_then(Json::arr)
        .and_then(|c| c.first())
}

/// 先看 containers[0]，再看 spec 本身（AgentScript 的 Pod 常把字段直接写在 spec 下）
fn field<'a>(spec: &'a Json, k: &str) -> Option<(&'a Json, String)> {
    if let Some(v) = container(spec)
        .and_then(|c| c.get(k))
        .filter(|v| **v != Json::Null)
    {
        return Some((v, format!("spec.containers[0].{k}")));
    }
    spec.get(k)
        .filter(|v| **v != Json::Null)
        .map(|v| (v, format!("spec.{k}")))
}

fn port_of(spec: &Json, v: Option<&Json>, at: &str) -> Result<u16, String> {
    match v {
        Some(Json::Num(n)) if *n >= 1.0 && *n <= 65535.0 && n.fract() == 0.0 => Ok(*n as u16),
        Some(Json::Str(s)) => {
            if let Ok(p) = s.parse::<u16>() {
                if p > 0 {
                    return Ok(p);
                }
            }
            // 端口名：按 containers[0].ports[].name（或 spec.ports）找
            let ports = container(spec)
                .and_then(|c| c.get("ports"))
                .or(spec.get("ports"))
                .and_then(Json::arr)
                .unwrap_or(&[]);
            ports
                .iter()
                .find(|p| p.get("name").and_then(Json::str) == Some(s.as_str()))
                .and_then(|p| p.get("containerPort").and_then(Json::u64))
                .map(|p| p as u16)
                .ok_or(format!(
                    "{at}.port: Invalid value: {s:?}: must be a port number or the name of a container port"
                ))
        }
        None => Err(format!("{at}.port: Required value")),
        Some(o) => Err(format!("{at}.port: Invalid value: {o}")),
    }
}

fn handler(spec: &Json, h: &Json, at: &str, hook: bool) -> Result<Handler, String> {
    let mut found = Vec::new();
    for k in ["httpGet", "tcpSocket", "exec", "grpc", "sleep"] {
        if h.get(k).is_some_and(|v| *v != Json::Null) {
            found.push(k);
        }
    }
    if found.len() != 1 {
        return Err(format!(
            "{at}: Invalid value: must specify exactly one handler type (httpGet, tcpSocket, exec{})",
            if hook { ", sleep" } else { ", grpc" }
        ));
    }
    let v = h.get(found[0]).unwrap();
    Ok(match found[0] {
        "httpGet" => {
            let scheme = v.get("scheme").and_then(Json::str).unwrap_or("HTTP");
            if !matches!(scheme, "HTTP" | "HTTPS") {
                return Err(format!(
                    "{at}.httpGet.scheme: Unsupported value: {scheme:?}: supported values: \"HTTP\", \"HTTPS\""
                ));
            }
            let path = v.get("path").and_then(Json::str).unwrap_or("/");
            Handler::Http {
                path: if path.starts_with('/') {
                    path.into()
                } else {
                    format!("/{path}")
                },
                port: port_of(spec, v.get("port"), &format!("{at}.httpGet"))?,
                scheme: scheme.into(),
            }
        }
        "tcpSocket" => Handler::Tcp {
            port: port_of(spec, v.get("port"), &format!("{at}.tcpSocket"))?,
        },
        "exec" => Handler::Exec(
            v.get("command")
                .and_then(Json::arr)
                .unwrap_or(&[])
                .iter()
                .filter_map(|c| c.str().map(String::from))
                .collect(),
        ),
        "grpc" if !hook => Handler::Grpc {
            port: v
                .get("port")
                .and_then(Json::u64)
                .filter(|p| (1..=65535).contains(p))
                .ok_or(format!("{at}.grpc.port: Required value"))? as u16,
        },
        "sleep" if hook => Handler::Sleep(
            v.get("seconds")
                .and_then(Json::u64)
                .ok_or(format!("{at}.sleep.seconds: Required value"))?,
        ),
        k => return Err(format!("{at}.{k}: Forbidden: not supported here")),
    })
}

fn probe(spec: &Json, p: &Json, at: &str, kind: &str) -> Result<Probe, String> {
    let n = |k: &str, d: u64, min: u64| -> Result<u64, String> {
        match p.get(k) {
            None | Some(Json::Null) => Ok(d),
            Some(v) => match v.u64() {
                Some(x) if x >= min => Ok(x),
                _ => Err(format!(
                    "{at}.{k}: Invalid value: {v}: must be greater than or equal to {min}"
                )),
            },
        }
    };
    let pr = Probe {
        handler: handler(spec, p, at, false)?,
        initial: n("initialDelaySeconds", 0, 0)?,
        period: n("periodSeconds", 10, 1)?,
        timeout: n("timeoutSeconds", 1, 1)?,
        success: n("successThreshold", 1, 1)? as u32,
        failure: n("failureThreshold", 3, 1)? as u32,
    };
    if kind != "readiness" && pr.success != 1 {
        return Err(format!(
            "{at}.successThreshold: Invalid value: {}: must be 1",
            pr.success
        ));
    }
    Ok(pr)
}

pub fn parse(spec: &Json) -> Result<Spec, String> {
    let mut out = Spec::default();
    for (k, kind) in [
        ("readinessProbe", "readiness"),
        ("livenessProbe", "liveness"),
        ("startupProbe", "startup"),
    ] {
        if let Some((p, at)) = field(spec, k) {
            let pr = probe(spec, p, &at, kind)?;
            match kind {
                "readiness" => out.readiness = Some(pr),
                "liveness" => out.liveness = Some(pr),
                _ => out.startup = Some(pr),
            }
        }
    }
    if let Some((l, at)) = field(spec, "lifecycle") {
        if let Some(h) = l.get("preStop").filter(|v| **v != Json::Null) {
            out.pre_stop = Some(handler(spec, h, &format!("{at}.preStop"), true)?);
        }
        if let Some(h) = l.get("postStart").filter(|v| **v != Json::Null) {
            out.post_start = Some(handler(spec, h, &format!("{at}.postStart"), true)?);
        }
    }
    // 默认值 30 当作没写（Pod 的输出里总有 terminationGracePeriodSeconds: 30，读回来不能变成“写了”）
    out.grace = match spec.get("terminationGracePeriodSeconds") {
        None | Some(Json::Null) => None,
        Some(v) => Some(v.u64().ok_or(
            "spec.terminationGracePeriodSeconds: Invalid value: must be a non-negative integer",
        )?),
    }
    .filter(|&g| g != DEFAULT_GRACE);
    Ok(out)
}

fn handler_json(h: &Handler) -> String {
    match h {
        Handler::Http { path, port, scheme } => Obj::new()
            .raw(
                "httpGet",
                &Obj::new()
                    .s("path", path)
                    .n("port", port)
                    .s("scheme", scheme)
                    .finish(),
            )
            .finish(),
        Handler::Tcp { port } => Obj::new()
            .raw("tcpSocket", &Obj::new().n("port", port).finish())
            .finish(),
        Handler::Exec(c) => Obj::new()
            .raw(
                "exec",
                &Obj::new().raw("command", &json::str_arr(c)).finish(),
            )
            .finish(),
        Handler::Grpc { port } => Obj::new()
            .raw(
                "grpc",
                &Obj::new().n("port", port).s("service", "").finish(),
            )
            .finish(),
        Handler::Sleep(n) => Obj::new()
            .raw("sleep", &Obj::new().n("seconds", n).finish())
            .finish(),
    }
}

fn probe_json(p: &Probe) -> String {
    // handler 的键接上阈值
    let h = handler_json(&p.handler);
    let body = h.strip_suffix('}').unwrap_or(&h);
    format!(
        r#"{body},"initialDelaySeconds":{},"periodSeconds":{},"timeoutSeconds":{},"successThreshold":{},"failureThreshold":{}}}"#,
        p.initial, p.period, p.timeout, p.success, p.failure
    )
}

/// containers[0] 里的 `readinessProbe`、`livenessProbe`、`startupProbe`、`lifecycle`（带结尾的逗号）
pub fn container_fields(s: &Spec) -> String {
    let mut out = String::new();
    for (k, p) in [
        ("readinessProbe", &s.readiness),
        ("livenessProbe", &s.liveness),
        ("startupProbe", &s.startup),
    ] {
        if let Some(p) = p {
            out.push_str(&format!("{}:{},", json::esc(k), probe_json(p)));
        }
    }
    if s.pre_stop.is_some() || s.post_start.is_some() {
        let mut o = Obj::new();
        if let Some(h) = &s.pre_stop {
            o = o.raw("preStop", &handler_json(h));
        }
        if let Some(h) = &s.post_start {
            o = o.raw("postStart", &handler_json(h));
        }
        out.push_str(&format!(r#""lifecycle":{},"#, o.finish()));
    }
    out
}

// ------------------------------------------------------------------ 状态

/// 跑探针和钩子的一个容器
struct Target {
    /// 0 是 containers[0]；多容器 Pod 里 `PodImage::more[i]` 是 i+1
    idx: u16,
    name: String,
    /// `main`、`sidecar`、`init`
    kind: String,
    life: Spec,
    /// 这个容器现在的这一次运行（见 [`CtrLife::gen`]）
    gen: u64,
    running: bool,
}

fn has_probes(l: &Spec) -> bool {
    l.readiness.is_some() || l.liveness.is_some() || l.startup.is_some()
}

/// Pod 里要跑探针和钩子的容器。单容器 Pod 只有一个（AgentScript 的 Pod 也是）；多容器 Pod 每个容器
/// 各自的探针和钩子（`PodImage::more[i].life`），在不在跑看节点报的容器状态（oci/multi.rs）。
fn targets(t: &Task) -> Vec<Target> {
    let running = t.phase == Phase::Running;
    let Some(pi) = t.spec.image.as_ref().filter(|p| !p.more.is_empty()) else {
        return vec![Target {
            idx: 0,
            name: "agent".into(),
            kind: "main".into(),
            life: t.spec.life.clone(),
            gen: t.attempts as u64,
            running,
        }];
    };
    let states = crate::oci::multi::ctr_states(t).unwrap_or_default();
    let one = |idx: u16, name: &str, kind: &str, life: &Spec| {
        let st = states.iter().find(|c| c.0 == name);
        Target {
            idx,
            name: name.to_string(),
            kind: kind.to_string(),
            life: life.clone(),
            gen: ((t.attempts as u64) << 32) | st.map_or(0, |c| c.2 as u64),
            running: running && st.is_some_and(|c| c.1 == "running"),
        }
    };
    let mut out = vec![one(0, &pi.name, "main", &t.spec.life)];
    for (i, c) in pi.more.iter().enumerate() {
        out.push(one(i as u16 + 1, &c.name, &c.kind, &c.life));
    }
    out
}

/// 一个容器算不算 Ready：在跑，readinessProbe / startupProbe 过了（这一次运行的结果）
fn ctr_ready(t: &Task, tg: &Target) -> bool {
    if !tg.running {
        return false;
    }
    let l = &tg.life;
    if l.readiness.is_none() && l.startup.is_none() {
        return true;
    }
    t.life
        .ctrs
        .get(&tg.idx)
        .is_some_and(|c| c.gen == tg.gen && c.started && (l.readiness.is_none() || c.ready))
}

fn ctr_started(t: &Task, tg: &Target) -> bool {
    tg.running
        && (tg.life.startup.is_none()
            || t.life
                .ctrs
                .get(&tg.idx)
                .is_some_and(|c| c.gen == tg.gen && c.started))
}

/// Pod 现在算不算 Ready（Ready 条件、containerStatuses[].ready、Service 端点、Deployment 的可用副本）。
/// 多容器 Pod：init 容器都跑完了，主容器和 sidecar 都在跑、都 Ready。
pub fn ready(t: &Task) -> bool {
    if t.phase != Phase::Running || t.life.deleting.is_some() {
        return false;
    }
    if !crate::oci::multi::is_multi(t) {
        return targets(t).first().is_some_and(|tg| ctr_ready(t, tg));
    }
    let initialized = crate::oci::multi::conditions(t).is_none_or(|c| c.0);
    initialized
        && targets(t)
            .iter()
            .filter(|tg| tg.kind != "init")
            .all(|tg| ctr_ready(t, tg))
}

pub fn started(t: &Task) -> bool {
    t.phase == Phase::Running && targets(t).first().is_some_and(|tg| ctr_started(t, tg))
}

/// 多容器 Pod 里一个容器的 `ready` 和 `started`（containerStatuses）
pub fn ctr_flags(t: &Task, name: &str) -> (bool, bool) {
    match targets(t).iter().find(|tg| tg.name == name) {
        Some(tg) => (
            tg.kind != "init" && t.life.deleting.is_none() && ctr_ready(t, tg),
            ctr_started(t, tg),
        ),
        None => (false, false),
    }
}

pub fn terminating(t: &Task) -> bool {
    t.life.deleting.is_some()
}

/// metadata 里的 deletionTimestamp / deletionGracePeriodSeconds
pub fn deletion_fields(t: &Task) -> Option<(String, u64)> {
    t.life
        .deleting
        .as_ref()
        .map(|d| (crate::k8s::rfc3339(d.since + d.grace), d.grace))
}

pub fn persist_json(t: &Task) -> String {
    match &t.life.deleting {
        Some(d) => Obj::new()
            .n("since", d.since)
            .n("grace", d.grace)
            .b("hook_done", d.hook_done)
            .finish(),
        None => "null".into(),
    }
}

pub fn restore(x: Option<&Json>) -> PodLife {
    PodLife {
        deleting: x.filter(|v| **v != Json::Null).map(|d| Deleting {
            since: d.get("since").and_then(Json::u64).unwrap_or(0),
            grace: d.get("grace").and_then(Json::u64).unwrap_or(0),
            hook_done: d.get("hook_done").and_then(Json::bool).unwrap_or(false),
            stop_sent: false,
        }),
        ..PodLife::default()
    }
}

// ------------------------------------------------------------------ 删除

/// 删一个 Pod：要优雅终止的打上 deletionTimestamp，其余马上删。`grace` 是请求里的 gracePeriodSeconds。
pub fn delete(s: &mut State, id: u64, grace: Option<u64>) -> bool {
    let Some(t) = s.tasks.get(&id) else {
        return false;
    };
    // 写了宽限期，或者哪个容器写了 preStop
    let wants = t.spec.life.grace.is_some()
        || t.spec.life.pre_stop.is_some()
        || t.spec
            .image
            .as_ref()
            .is_some_and(|p| p.more.iter().any(|c| c.life.pre_stop.is_some()));
    let spec_grace = t
        .spec
        .life
        .grace
        .or(t.spec.image.as_ref().map(|i| i.grace()))
        .unwrap_or(30);
    if let Some(d) = &t.life.deleting {
        // 已经在终止：只能改短
        let now = unix_now();
        let left = (d.since + d.grace).saturating_sub(now);
        match grace {
            Some(0) => return s.delete_pod(id),
            Some(g) if g < left => {
                let t = s.tasks.get_mut(&id).unwrap();
                let d = t.life.deleting.as_mut().unwrap();
                d.grace = now - d.since + g;
            }
            _ => {}
        }
        return true;
    }
    let g = grace.unwrap_or(spec_grace);
    if !wants || g == 0 || t.phase != Phase::Running {
        return s.delete_pod(id);
    }
    let t = s.tasks.get_mut(&id).unwrap();
    t.life.deleting = Some(Deleting {
        since: unix_now(),
        grace: g,
        hook_done: false,
        stop_sent: false,
    });
    let obj = Some(ObjRef::pod(t));
    s.event_for(
        obj,
        "control-plane",
        "kubelet",
        "pod.delete",
        &format!("Stopping container agent (grace period {g}s)"),
    );
    true
}

fn send_stop(s: &State, t: &Task, grace: u64) {
    if let Some(n) = t.node.as_ref().and_then(|n| s.nodes.get(n)) {
        let verb = if t.spec.ports.is_empty() {
            "CANCEL"
        } else {
            "UNSERVE"
        };
        n.send(
            ak_proto::Line::new(verb)
                .num("task", t.id)
                .num("grace", grace)
                .finish(),
        );
    }
}

fn http(s: &mut State, t: &Task, path: &str, port: u16) -> Option<mpsc::Receiver<(u16, String)>> {
    let node = t.node.clone()?;
    let (tx, rx) = mpsc::channel();
    let req = crate::netsvc::HttpReq {
        method: "GET".into(),
        url: format!("http://pod:{port}{path}"),
        body: String::new(),
    };
    crate::netsvc::invoke(s, t.id, &node, &req, "", crate::state::Invoke::Waiter(tx)).ok()?;
    Some(rx)
}

fn tick_deleting(s: &mut State) {
    let now = unix_now();
    let ids: Vec<u64> = s
        .tasks
        .values()
        .filter(|t| t.life.deleting.is_some())
        .map(|t| t.id)
        .collect();
    for id in ids {
        let t = s.tasks[&id].clone();
        let d = t.life.deleting.clone().unwrap();
        if t.phase != Phase::Running || now >= d.since + d.grace {
            s.life_rt.hooks.retain(|k, _| k.0 != id);
            if t.phase == Phase::Running {
                s.event_for(
                    Some(ObjRef::pod(&t)),
                    "control-plane",
                    "kubelet",
                    "pod.delete",
                    &format!(
                        "Killing container agent: grace period of {}s expired",
                        d.grace
                    ),
                );
            }
            s.delete_pod(id);
            continue;
        }
        if !d.hook_done {
            // 每个在跑的容器（不算 init 容器）的 preStop 一起跑，都做完了才往下
            let mut all = true;
            for tg in targets(&t) {
                if !tg.running || tg.kind == "init" {
                    continue;
                }
                let key = (id, tg.idx);
                let done = match &tg.life.pre_stop {
                    None | Some(Handler::Exec(_)) | Some(Handler::Grpc { .. }) => true,
                    Some(Handler::Tcp { .. }) => true,
                    Some(Handler::Sleep(n)) => now >= d.since + n,
                    Some(Handler::Http { path, port, .. }) => match s.life_rt.hooks.get(&key) {
                        None => match http(s, &t, path, *port) {
                            Some(rx) => {
                                let until = Instant::now() + Duration::from_secs(d.grace);
                                s.life_rt.hooks.insert(key, Some((rx, until)));
                                false
                            }
                            None => true,
                        },
                        Some(None) => true,
                        Some(Some((rx, until))) => match rx.try_recv() {
                            Ok((code, body)) => {
                                if !(200..400).contains(&code) {
                                    s.event_for(
                                        Some(ObjRef::pod(&t)),
                                        "control-plane",
                                        "kubelet",
                                        "FailedPreStopHook",
                                        &format!(
                                            "PreStopHook failed: HTTP {code} {}",
                                            body.chars().take(100).collect::<String>()
                                        ),
                                    );
                                }
                                // 做完了：留着记号，别的容器的钩子还没做完时不再发一次
                                s.life_rt.hooks.insert(key, None);
                                true
                            }
                            Err(mpsc::TryRecvError::Empty) => Instant::now() >= *until,
                            Err(_) => true,
                        },
                    },
                };
                all &= done;
            }
            if !all {
                continue;
            }
            s.life_rt.hooks.retain(|k, _| k.0 != id);
            if let Some(d) = s.tasks.get_mut(&id).and_then(|t| t.life.deleting.as_mut()) {
                d.hook_done = true;
            }
        }
        // preStop 做完了：镜像容器让节点发 SIGTERM（宽限期剩下的部分），等它退出
        if t.spec.image.is_some() {
            if !d.stop_sent {
                send_stop(s, &t, (d.since + d.grace).saturating_sub(now).max(1));
                if let Some(d) = s.tasks.get_mut(&id).and_then(|t| t.life.deleting.as_mut()) {
                    d.stop_sent = true;
                }
            }
        } else if !t.spec.ports.is_empty() {
            // AgentScript 的服务型 Pod：preStop 之后就停（端点在开始删除时已经拿掉了）
            s.delete_pod(id);
        }
        // 跑完就结束的 AgentScript Pod：接着跑，结束或宽限期到了再删
    }
}

// ------------------------------------------------------------------ 探针

fn serves(t: &Task, port: u16) -> bool {
    t.spec.ports.contains(&port)
        || t.spec.udp_ports.contains(&port)
        || t.spec.image.as_ref().is_some_and(|i| i.serves(port))
}

fn restart(s: &mut State, id: u64, why: &str) {
    let Some(t) = s.tasks.get(&id).cloned() else {
        return;
    };
    s.event_for(
        Some(ObjRef::pod(&t)),
        "control-plane",
        "kubelet",
        "Killing",
        &format!("Container agent {why}, will be restarted"),
    );
    send_stop(s, &t, 1);
    if let Some(n) = t.node.as_ref().and_then(|n| s.nodes.get_mut(n)) {
        n.running.retain(|&r| r != id);
    }
    s.requeue(id, &format!("container agent {why}"));
}

/// 多容器 Pod 的一个容器 liveness / startup 失败：叫节点停掉这个容器（SIGTERM，1 秒后 SIGKILL），
/// 节点按重启策略重启它（和 kubelet 一样只重启这个容器，Pod 不重新调度）
fn kill_ctr(s: &mut State, t: &Task, tg: &Target, why: &str) {
    s.event_for(
        Some(ObjRef::pod(t)),
        "control-plane",
        "kubelet",
        "Killing",
        &format!("Container {} {why}, will be restarted", tg.name),
    );
    if let Some(n) = t.node.as_ref().and_then(|n| s.nodes.get(n)) {
        n.send(
            ak_proto::Line::new("KILLCTR")
                .num("task", t.id)
                .kv("name", &tg.name)
                .num("grace", 1)
                .text("why", &format!("container {} {why}", tg.name))
                .finish(),
        );
    }
    if let Some(c) = s
        .tasks
        .get_mut(&t.id)
        .and_then(|t| t.life.ctrs.get_mut(&tg.idx))
    {
        c.killed = true;
        c.ready = false;
    }
    s.life_rt
        .probes
        .retain(|k, _| !(k.0 == t.id && k.1 == tg.idx && k.2 != 9));
}

fn ctr_life(s: &mut State, id: u64, idx: u16) -> &mut CtrLife {
    s.tasks
        .get_mut(&id)
        .unwrap()
        .life
        .ctrs
        .entry(idx)
        .or_default()
}

fn tick_probes(s: &mut State) {
    let now = Instant::now();
    let ids: Vec<u64> = s
        .tasks
        .values()
        .filter(|t| {
            t.phase == Phase::Running
                && t.life.deleting.is_none()
                && (has_probes(&t.spec.life)
                    || t.spec
                        .image
                        .as_ref()
                        .is_some_and(|p| p.more.iter().any(|c| has_probes(&c.life))))
        })
        .map(|t| t.id)
        .collect();
    // 不在跑了的 Pod 的探针状态扔掉（postStart 的记号另外管）
    let live: std::collections::BTreeSet<u64> = ids.iter().copied().collect();
    s.life_rt
        .probes
        .retain(|k, _| k.2 == 9 || live.contains(&k.0));
    for id in ids {
        let t = s.tasks[&id].clone();
        let multi = crate::oci::multi::is_multi(&t);
        'ctr: for tg in targets(&t) {
            if !tg.running || !has_probes(&tg.life) {
                continue;
            }
            // 容器的新一次运行：探针从头来
            let fresh_life = CtrLife {
                gen: tg.gen,
                ready: false,
                started: tg.life.startup.is_none(),
                killed: false,
            };
            let l = &mut s.tasks.get_mut(&id).unwrap().life;
            match l.ctrs.get(&tg.idx) {
                Some(c) if c.gen == tg.gen => {
                    if c.killed {
                        continue;
                    }
                }
                _ => {
                    l.ctrs.insert(tg.idx, fresh_life);
                }
            }
            for (k, name) in KINDS {
                let p = match k {
                    0 => &tg.life.startup,
                    1 => &tg.life.liveness,
                    _ => &tg.life.readiness,
                };
                let Some(p) = p.clone() else { continue };
                let started = s.tasks[&id].life.ctrs[&tg.idx].started;
                // startup 成功之前只跑 startup；之后不再跑 startup
                if (k == 0) == started {
                    continue;
                }
                let key = (id, tg.idx, k);
                let fresh = || ProbeRt {
                    gen: tg.gen,
                    next: now + Duration::from_secs(p.initial),
                    succ: 0,
                    fail: 0,
                    inflight: None,
                };
                let rt = s.life_rt.probes.entry(key).or_insert_with(fresh);
                if rt.gen != tg.gen {
                    *rt = fresh();
                }
                // 这一轮有没有结果：Some(Ok) / Some(Err(原因))；launch：该发下一次了
                let mut result: Option<Result<(), String>> = None;
                let mut launch = false;
                if let Some((rx, until)) = &rt.inflight {
                    match rx.try_recv() {
                        Ok((code, _)) if (200..400).contains(&code) => result = Some(Ok(())),
                        Ok((code, _)) => {
                            result =
                                Some(Err(format!("HTTP probe failed with statuscode: {code}")))
                        }
                        Err(mpsc::TryRecvError::Empty) if now >= *until => {
                            result = Some(Err(format!(
                                "Get \"http://{}\": context deadline exceeded (Client.Timeout exceeded while awaiting headers)",
                                t.pod_ip.as_deref().unwrap_or("pod")
                            )))
                        }
                        Err(mpsc::TryRecvError::Empty) => continue,
                        Err(_) => result = Some(Err("probe connection closed".into())),
                    }
                    rt.inflight = None;
                } else if now >= rt.next {
                    rt.next = now + Duration::from_secs(p.period);
                    launch = true;
                }
                if launch {
                    match &p.handler {
                        Handler::Http { path, port, .. } => match http(s, &t, path, *port) {
                            Some(rx) => {
                                let rt = s.life_rt.probes.get_mut(&key).unwrap();
                                rt.inflight = Some((rx, now + Duration::from_secs(p.timeout)));
                                continue;
                            }
                            None => {
                                result = Some(Err(format!(
                                    "Get \"http://pod:{port}{path}\": dial tcp: connect: connection refused"
                                )))
                            }
                        },
                        Handler::Tcp { port } => {
                            result = Some(if serves(&t, *port) {
                                Ok(())
                            } else {
                                Err(format!("dial tcp :{port}: connect: connection refused"))
                            })
                        }
                        _ => result = Some(Ok(())),
                    }
                }
                let Some(result) = result else { continue };
                let rt = s.life_rt.probes.get_mut(&key).unwrap();
                match &result {
                    Ok(()) => {
                        rt.succ += 1;
                        rt.fail = 0;
                    }
                    Err(_) => {
                        rt.fail += 1;
                        rt.succ = 0;
                    }
                }
                let (succ, fail) = (rt.succ, rt.fail);
                if let Err(e) = &result {
                    s.event_for(
                        Some(ObjRef::pod(&t)),
                        "control-plane",
                        "kubelet",
                        "Unhealthy",
                        &if multi {
                            format!("{name} probe failed (container {}): {e}", tg.name)
                        } else {
                            format!("{name} probe failed: {e}")
                        },
                    );
                }
                match k {
                    0 if succ >= 1 => ctr_life(s, id, tg.idx).started = true,
                    0 | 1 if fail >= p.failure => {
                        let why = if k == 0 {
                            "failed startup probe"
                        } else {
                            "failed liveness probe"
                        };
                        if multi {
                            kill_ctr(s, &t, &tg, why);
                            continue 'ctr;
                        }
                        restart(s, id, why);
                        break 'ctr;
                    }
                    2 if succ >= p.success => ctr_life(s, id, tg.idx).ready = true,
                    2 if fail >= p.failure => ctr_life(s, id, tg.idx).ready = false,
                    _ => {}
                }
            }
        }
    }
}

/// postStart：容器的每一次运行一跑起来就调一次（不等它做完，失败记事件）
fn tick_post_start(s: &mut State) {
    // 记号：(Pod, 容器下标, 9) 的 gen 是已经调过的那一次运行
    let ids: Vec<u64> = s
        .tasks
        .values()
        .filter(|t| t.phase == Phase::Running && t.life.deleting.is_none())
        .filter(|t| {
            matches!(t.spec.life.post_start, Some(Handler::Http { .. }))
                || t.spec.image.as_ref().is_some_and(|p| {
                    p.more
                        .iter()
                        .any(|c| matches!(c.life.post_start, Some(Handler::Http { .. })))
                })
        })
        .map(|t| t.id)
        .collect();
    let live: std::collections::BTreeSet<u64> = ids.iter().copied().collect();
    s.life_rt
        .probes
        .retain(|k, _| k.2 != 9 || live.contains(&k.0));
    for id in ids {
        let t = s.tasks[&id].clone();
        for tg in targets(&t) {
            let Some(Handler::Http { path, port, .. }) = &tg.life.post_start else {
                continue;
            };
            let key = (id, tg.idx, 9);
            // 上一次调的回答：不是 2xx / 3xx 记 FailedPostStartHook
            if let Some(rt) = s.life_rt.probes.get_mut(&key) {
                if let Some((rx, _)) = &rt.inflight {
                    match rx.try_recv() {
                        Ok((code, body)) => {
                            rt.inflight = None;
                            if !(200..400).contains(&code) {
                                s.event_for(
                                    Some(ObjRef::pod(&t)),
                                    "control-plane",
                                    "kubelet",
                                    "FailedPostStartHook",
                                    &format!(
                                        "PostStartHook failed: HTTP {code} {}",
                                        body.chars().take(100).collect::<String>()
                                    ),
                                );
                            }
                        }
                        Err(mpsc::TryRecvError::Empty) => {}
                        Err(_) => rt.inflight = None,
                    }
                }
            }
            if !tg.running || s.life_rt.probes.get(&key).is_some_and(|r| r.gen == tg.gen) {
                continue;
            }
            let rx = http(s, &t, path, *port);
            let now = Instant::now();
            s.life_rt.probes.insert(
                key,
                ProbeRt {
                    gen: tg.gen,
                    next: now,
                    succ: 0,
                    fail: 0,
                    inflight: rx.map(|r| (r, now + Duration::from_secs(30))),
                },
            );
        }
    }
}

/// 每轮调和调一次
pub fn tick(s: &mut State) {
    tick_deleting(s);
    tick_post_start(s);
    tick_probes(s);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_probes_and_hooks() {
        let spec = Json::parse(
            r#"{"program":"x","terminationGracePeriodSeconds":7,"containers":[{"ports":[{"name":"web","containerPort":8080}],
              "readinessProbe":{"httpGet":{"path":"healthz","port":"web"},"periodSeconds":2,"failureThreshold":1},
              "livenessProbe":{"tcpSocket":{"port":8080}},
              "lifecycle":{"preStop":{"sleep":{"seconds":3}}}}]}"#,
        )
        .unwrap();
        let l = parse(&spec).unwrap();
        assert_eq!(
            l.readiness.as_ref().unwrap().handler,
            Handler::Http {
                path: "/healthz".into(),
                port: 8080,
                scheme: "HTTP".into()
            }
        );
        assert_eq!(l.readiness.as_ref().unwrap().period, 2);
        assert_eq!(l.liveness.as_ref().unwrap().failure, 3);
        assert_eq!(l.pre_stop, Some(Handler::Sleep(3)));
        assert_eq!(l.grace, Some(7));
        let f = container_fields(&l);
        assert!(f.contains(r#""readinessProbe":{"httpGet":{"path":"/healthz","port":8080,"scheme":"HTTP"},"initialDelaySeconds":0,"periodSeconds":2"#), "{f}");
        assert!(f.ends_with(','));
        // 两种处理方式、没有处理方式、liveness 的 successThreshold 不是 1、未知的端口名
        for bad in [
            r#"{"readinessProbe":{"httpGet":{"port":1},"tcpSocket":{"port":1}}}"#,
            r#"{"livenessProbe":{}}"#,
            r#"{"livenessProbe":{"tcpSocket":{"port":1},"successThreshold":2}}"#,
            r#"{"readinessProbe":{"httpGet":{"port":"nope"}}}"#,
            r#"{"readinessProbe":{"tcpSocket":{"port":1},"periodSeconds":0}}"#,
        ] {
            assert!(parse(&Json::parse(bad).unwrap()).is_err(), "{bad}");
        }
    }
}
