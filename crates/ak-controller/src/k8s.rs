//! Kubernetes 核心子集的 Rust 重写：资源模型、REST 路由和控制器循环。
//!
//! 资源（JSON 清单，字段名沿用 k8s）：
//! - `v1/Node`        —— 只读，来自内核节点注册
//! - `v1/Pod`         —— 一次 AgentScript 运行；`spec.program` 是程序
//! - `batch/v1/Job`   —— `completions` / `parallelism` / `backoffLimit`
//! - `apps/v1/Deployment` —— 保持 `replicas` 个活跃的 Agent 循环：Pod 结束后控制器立刻补一个新的
//!
//! Pod 规格：
//! ```json
//! {"program": "...", "caps": ["kv","ask"], "fuel": 100000,
//!  "nodeName": "kernel-1", "nodeSelector": {"vmx": "on"}}
//! ```
use crate::api::{Req, Resp};
use crate::json::{self, esc, Json, Obj};
use crate::state::{unix_now, Meta, Node, Phase, State, Task, TaskSpec};
use crate::Shared;
use std::fmt::Write as _;

/// Deployment 为每个对象保留的已结束 Pod 数（更早的被回收，计入统计）。
const KEEP_FINISHED: usize = 5;

#[derive(Debug, Clone)]
pub struct PodTemplate {
    pub labels: Vec<(String, String)>,
    pub spec: TaskSpec,
}

#[derive(Debug)]
pub struct Job {
    pub meta: Meta,
    pub template: PodTemplate,
    pub completions: u64,
    pub parallelism: u64,
    pub backoff_limit: u64,
    pub created: u64,
    pub seq: u64,
    pub succeeded: u64,
    pub failed: u64,
    pub active: u64,
    /// Complete / Failed
    pub condition: Option<&'static str>,
    pub completion_time: Option<u64>,
}

#[derive(Debug)]
pub struct Deployment {
    pub meta: Meta,
    pub template: PodTemplate,
    pub replicas: u64,
    pub created: u64,
    pub seq: u64,
    pub active: u64,
    pub running: u64,
    /// 已回收的 Pod 统计
    pub gc_succeeded: u64,
    pub gc_failed: u64,
}

// ------------------------------------------------------------------ 清单解析

fn status_err(code: u16, reason: &str, msg: &str) -> Resp {
    Resp::json(
        code,
        Obj::new()
            .s("apiVersion", "v1")
            .s("kind", "Status")
            .s("status", "Failure")
            .s("reason", reason)
            .s("message", msg)
            .n("code", code)
            .finish(),
    )
}

fn bad(msg: &str) -> Resp {
    status_err(400, "BadRequest", msg)
}

fn labels_of(j: Option<&Json>) -> Vec<(String, String)> {
    j.and_then(Json::obj)
        .map(|o| {
            o.iter()
                .filter_map(|(k, v)| Some((k.clone(), v.str()?.to_string())))
                .collect()
        })
        .unwrap_or_default()
}

fn labels_json(l: &[(String, String)]) -> String {
    let mut o = Obj::new();
    for (k, v) in l {
        o = o.s(k, v);
    }
    o.finish()
}

fn valid_name(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 63
        && n.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.')
        && !n.starts_with('-')
}

pub fn parse_pod_spec(spec: &Json) -> Result<TaskSpec, String> {
    let program = spec
        .get("program")
        .and_then(Json::str)
        .ok_or("spec.program is required")?;
    if program.trim().is_empty() {
        return Err("spec.program is empty".into());
    }
    let caps = spec
        .get("caps")
        .and_then(Json::arr)
        .map(|a| a.iter().filter_map(|c| c.str().map(String::from)).collect())
        .unwrap_or_default();
    let fuel = spec
        .get("fuel")
        .and_then(Json::u64)
        .unwrap_or(100_000)
        .clamp(1, 10_000_000);
    let sel = spec.get("nodeSelector");
    let require_vmx = spec.get("requireVmx").and_then(Json::bool).unwrap_or(false)
        || sel.and_then(|s| s.get("vmx")).and_then(Json::str) == Some("on");
    let node = spec
        .get("nodeName")
        .and_then(Json::str)
        .or_else(|| {
            sel.and_then(|s| s.get("kubernetes.io/hostname"))
                .and_then(Json::str)
        })
        .filter(|n| !n.is_empty())
        .map(String::from);
    Ok(TaskSpec {
        src: program.into(),
        fuel,
        caps,
        require_vmx,
        node,
    })
}

fn spec_json(s: &TaskSpec) -> String {
    Obj::new()
        .s("program", &s.src)
        .raw("caps", &json::str_arr(&s.caps))
        .n("fuel", s.fuel)
        .opt_s("nodeName", s.node.as_deref())
        .raw(
            "nodeSelector",
            &if s.require_vmx {
                r#"{"vmx":"on"}"#.to_string()
            } else {
                "{}".into()
            },
        )
        .s("restartPolicy", "Never")
        .finish()
}

fn template_of(j: &Json) -> Result<PodTemplate, String> {
    let t = j
        .at(&["spec", "template"])
        .ok_or("spec.template is required")?;
    let spec = parse_pod_spec(t.get("spec").ok_or("spec.template.spec is required")?)?;
    Ok(PodTemplate {
        labels: labels_of(t.at(&["metadata", "labels"])),
        spec,
    })
}

fn template_json(t: &PodTemplate) -> String {
    Obj::new()
        .raw(
            "metadata",
            &Obj::new().raw("labels", &labels_json(&t.labels)).finish(),
        )
        .raw("spec", &spec_json(&t.spec))
        .finish()
}

/// 校验清单的 kind / 名字 / 命名空间，返回元数据。
fn meta_of(j: &Json, kind: &str, ns_from_path: &str) -> Result<Meta, String> {
    if let Some(k) = j.get("kind").and_then(Json::str) {
        if k != kind {
            return Err(format!("kind {k} does not match endpoint ({kind})"));
        }
    }
    let m = j.get("metadata").ok_or("metadata is required")?;
    let name = m
        .get("name")
        .and_then(Json::str)
        .ok_or("metadata.name is required")?;
    if !valid_name(name) {
        return Err(format!(
            "invalid name {name:?}: use lowercase letters, digits, '-' and '.'"
        ));
    }
    if let Some(ns) = m.get("namespace").and_then(Json::str) {
        if ns != ns_from_path {
            return Err(format!(
                "namespace {ns} does not match the request path ({ns_from_path})"
            ));
        }
    }
    Ok(Meta {
        name: name.into(),
        namespace: ns_from_path.into(),
        labels: labels_of(m.get("labels")),
        owner: None,
    })
}

fn meta_json(m: &Meta, uid: &str, created: u64) -> String {
    let mut o = Obj::new()
        .s("name", &m.name)
        .s("namespace", &m.namespace)
        .s("uid", uid)
        .raw("labels", &labels_json(&m.labels));
    if let Some((kind, name)) = &m.owner {
        o = o.raw(
            "ownerReferences",
            &format!(
                "[{}]",
                Obj::new()
                    .s("kind", kind)
                    .s("name", name)
                    .b("controller", true)
                    .finish()
            ),
        );
    }
    o.n("creationTimestamp", created).finish()
}

// ------------------------------------------------------------------ 资源 → JSON

pub fn pod_json(t: &Task) -> String {
    let status = Obj::new()
        .s("phase", t.phase.name())
        .opt_s("nodeName", t.node.as_deref())
        .n("attempts", t.attempts)
        .n("fuelUsed", t.fuel_used)
        .s("reason", &t.reason)
        .s("output", &t.output)
        .raw(
            "completionTime",
            &t.finished.map(|x| x.to_string()).unwrap_or("null".into()),
        )
        .finish();
    Obj::new()
        .s("apiVersion", "v1")
        .s("kind", "Pod")
        .raw(
            "metadata",
            &meta_json(&t.meta, &format!("pod-{}", t.id), t.created),
        )
        .raw("spec", &spec_json(&t.spec))
        .raw("status", &status)
        .finish()
}

pub fn node_json(n: &Node) -> String {
    let ready = n.ready();
    Obj::new()
        .s("apiVersion", "v1")
        .s("kind", "Node")
        .raw(
            "metadata",
            &Obj::new()
                .s("name", &n.name)
                .raw(
                    "labels",
                    &Obj::new()
                        .s("kubernetes.io/hostname", &n.name)
                        .s("vmx", &n.vmx)
                        .s("arch", "x86_64")
                        .finish(),
                )
                .finish(),
        )
        .raw(
            "status",
            &Obj::new()
                .raw(
                    "capacity",
                    &Obj::new()
                        .s("cpu", &n.cpus.to_string())
                        .s("memory", &format!("{}Mi", n.mem_mb))
                        .s("pods", "1")
                        .finish(),
                )
                .raw(
                    "allocatable",
                    &Obj::new().s("memory", &format!("{}Mi", n.free_mb)).finish(),
                )
                .raw(
                    "conditions",
                    &format!(
                        "[{}]",
                        Obj::new()
                            .s("type", "Ready")
                            .s("status", if ready { "True" } else { "False" })
                            .s("reason", n.status())
                            .finish()
                    ),
                )
                .raw(
                    "nodeInfo",
                    &Obj::new()
                        .s("kernelVersion", &format!("ak-kernel {}", n.version))
                        .s("vmx", &n.vmx)
                        .b("nested", n.nested)
                        .raw("agentCaps", &json::str_arr(&n.caps))
                        .n("hooks", n.hooks)
                        .finish(),
                )
                .finish(),
        )
        .finish()
}

pub fn job_json(j: &Job) -> String {
    Obj::new()
        .s("apiVersion", "batch/v1")
        .s("kind", "Job")
        .raw(
            "metadata",
            &meta_json(&j.meta, &format!("job-{}", j.meta.name), j.created),
        )
        .raw(
            "spec",
            &Obj::new()
                .n("completions", j.completions)
                .n("parallelism", j.parallelism)
                .n("backoffLimit", j.backoff_limit)
                .raw("template", &template_json(&j.template))
                .finish(),
        )
        .raw(
            "status",
            &Obj::new()
                .n("active", j.active)
                .n("succeeded", j.succeeded)
                .n("failed", j.failed)
                .opt_s("condition", j.condition)
                .raw(
                    "completionTime",
                    &j.completion_time
                        .map(|x| x.to_string())
                        .unwrap_or("null".into()),
                )
                .finish(),
        )
        .finish()
}

pub fn deployment_json(d: &Deployment, ok: u64, failed: u64) -> String {
    Obj::new()
        .s("apiVersion", "apps/v1")
        .s("kind", "Deployment")
        .raw(
            "metadata",
            &meta_json(&d.meta, &format!("deploy-{}", d.meta.name), d.created),
        )
        .raw(
            "spec",
            &Obj::new()
                .n("replicas", d.replicas)
                .raw("template", &template_json(&d.template))
                .finish(),
        )
        .raw(
            "status",
            &Obj::new()
                .n("replicas", d.active)
                .n("readyReplicas", d.running)
                .n("completedRuns", ok)
                .n("failedRuns", failed)
                .finish(),
        )
        .finish()
}

fn list(kind: &str, api: &str, items: Vec<String>) -> Resp {
    Resp::json(
        200,
        format!(
            r#"{{"apiVersion":{},"kind":{},"items":{}}}"#,
            esc(api),
            esc(kind),
            json::arr(items)
        ),
    )
}

// ------------------------------------------------------------------ 控制器

fn owned<'a>(
    s: &'a State,
    ns: &'a str,
    kind: &'a str,
    name: &'a str,
) -> impl Iterator<Item = &'a Task> + 'a {
    s.tasks.values().filter(move |t| {
        t.meta.namespace == ns
            && t.meta
                .owner
                .as_ref()
                .map(|(k, n)| k == kind && n == name)
                .unwrap_or(false)
    })
}

fn spawn_pod(s: &mut State, owner_kind: &str, ns: &str, owner: &str, seq: u64, t: &PodTemplate) {
    let mut labels = t.labels.clone();
    labels.push((format!("{}-name", owner_kind.to_lowercase()), owner.into()));
    let meta = Meta {
        name: format!("{owner}-{seq}"),
        namespace: ns.into(),
        labels,
        owner: Some((owner_kind.into(), owner.into())),
    };
    let _ = s.create_pod(meta, t.spec.clone());
}

/// 一轮调和（reconcile）：让 Job / Deployment 的实际状态向期望状态收敛。
pub fn reconcile(s: &mut State) {
    let job_keys: Vec<_> = s.jobs.keys().cloned().collect();
    for key in job_keys {
        let (ns, name) = &key;
        let (mut active, mut ok, mut failed) = (0, 0, 0);
        for t in owned(s, ns, "Job", name) {
            match t.phase {
                Phase::Pending | Phase::Running => active += 1,
                Phase::Succeeded => ok += 1,
                Phase::Failed => failed += 1,
            }
        }
        let j = s.jobs.get_mut(&key).unwrap();
        j.active = active;
        j.succeeded = ok;
        j.failed = failed;
        if j.condition.is_some() {
            continue;
        }
        if ok >= j.completions {
            j.condition = Some("Complete");
            j.completion_time = Some(unix_now());
        } else if failed > j.backoff_limit {
            j.condition = Some("Failed");
            j.completion_time = Some(unix_now());
        }
        if let Some(c) = j.condition {
            let msg = format!(
                "job {ns}/{name} {c} ({ok}/{} succeeded, {failed} failed)",
                j.completions
            );
            s.event("control-plane", "job-controller", "job.finish", &msg);
            continue;
        }
        let want = j.parallelism.min(j.completions - ok).saturating_sub(active);
        let tmpl = j.template.clone();
        for _ in 0..want {
            let j = s.jobs.get_mut(&key).unwrap();
            j.seq += 1;
            let seq = j.seq;
            spawn_pod(s, "Job", ns, name, seq, &tmpl);
        }
    }

    let dep_keys: Vec<_> = s.deployments.keys().cloned().collect();
    for key in dep_keys {
        let (ns, name) = &key;
        let mut active: Vec<(u64, Phase)> = Vec::new();
        let mut finished: Vec<(u64, Phase)> = Vec::new();
        for t in owned(s, ns, "Deployment", name) {
            if t.phase.finished() {
                finished.push((t.id, t.phase));
            } else {
                active.push((t.id, t.phase));
            }
        }
        let replicas = s.deployments[&key].replicas as usize;
        // 缩容：先删还没开始跑的 Pod
        if active.len() > replicas {
            let mut excess = active.len() - replicas;
            let pending: Vec<u64> = active
                .iter()
                .rev()
                .filter(|(_, p)| *p == Phase::Pending)
                .map(|(id, _)| *id)
                .collect();
            for id in pending {
                if excess == 0 {
                    break;
                }
                s.delete_pod(id);
                active.retain(|(a, _)| *a != id);
                excess -= 1;
            }
        }
        // 回收旧的已结束 Pod
        if finished.len() > KEEP_FINISHED {
            let drop_n = finished.len() - KEEP_FINISHED;
            for (id, phase) in finished.iter().take(drop_n) {
                s.tasks.remove(id);
                let d = s.deployments.get_mut(&key).unwrap();
                if *phase == Phase::Succeeded {
                    d.gc_succeeded += 1;
                } else {
                    d.gc_failed += 1;
                }
            }
        }
        let d = s.deployments.get_mut(&key).unwrap();
        d.active = active.len() as u64;
        d.running = active.iter().filter(|(_, p)| *p == Phase::Running).count() as u64;
        let tmpl = d.template.clone();
        d.active = active.len().max(replicas) as u64;
        for _ in active.len()..replicas {
            let d = s.deployments.get_mut(&key).unwrap();
            d.seq += 1;
            let seq = d.seq;
            spawn_pod(s, "Deployment", ns, name, seq, &tmpl);
        }
    }
}

fn deployment_counts(s: &State, d: &Deployment) -> (u64, u64) {
    let mut ok = d.gc_succeeded;
    let mut failed = d.gc_failed;
    for t in owned(s, &d.meta.namespace, "Deployment", &d.meta.name) {
        match t.phase {
            Phase::Succeeded => ok += 1,
            Phase::Failed => failed += 1,
            _ => {}
        }
    }
    (ok, failed)
}

fn cascade_delete(s: &mut State, ns: &str, kind: &str, name: &str) {
    let ids: Vec<u64> = owned(s, ns, kind, name).map(|t| t.id).collect();
    for id in ids {
        s.delete_pod(id);
    }
}

// ------------------------------------------------------------------ REST 路由

fn age(ts: u64) -> String {
    let d = unix_now().saturating_sub(ts);
    if d < 120 {
        format!("{d}s")
    } else if d < 7200 {
        format!("{}m", d / 60)
    } else {
        format!("{}h", d / 3600)
    }
}

fn pods_table(pods: &[&Task]) -> String {
    let mut o = format!(
        "{:<10} {:<24} {:<10} {:<12} {:>8} {:>9} {:>5}\n",
        "NAMESPACE", "NAME", "PHASE", "NODE", "ATTEMPTS", "FUEL", "AGE"
    );
    for t in pods {
        let _ = writeln!(
            o,
            "{:<10} {:<24} {:<10} {:<12} {:>8} {:>9} {:>5}",
            t.meta.namespace,
            t.meta.name,
            t.phase.name(),
            t.node.as_deref().unwrap_or("<none>"),
            t.attempts,
            t.fuel_used,
            age(t.created)
        );
    }
    o
}

fn parse_body(req: &Req) -> Result<Json, Resp> {
    Json::parse(&req.body).map_err(|e| bad(&e))
}

pub fn route(req: &Req, st: &Shared) -> Resp {
    let text = req
        .query
        .get("format")
        .map(|f| f == "text")
        .unwrap_or(false);
    let segs: Vec<&str> = req
        .path
        .trim_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    let m = req.method.as_str();
    let mut s = st.lock().unwrap();
    match (m, segs.as_slice()) {
        ("GET", ["api"]) => Resp::json(200, r#"{"kind":"APIVersions","versions":["v1"]}"#.into()),
        ("GET", ["apis"]) => Resp::json(200, r#"{"kind":"APIGroupList","groups":[{"name":"apps","versions":["v1"]},{"name":"batch","versions":["v1"]}]}"#.into()),

        // ---- Node
        ("GET", ["api", "v1", "nodes"]) => list("NodeList", "v1", s.nodes.values().map(node_json).collect()),
        ("GET", ["api", "v1", "nodes", name]) => match s.nodes.get(*name) {
            Some(n) => Resp::json(200, node_json(n)),
            None => status_err(404, "NotFound", &format!("nodes \"{name}\" not found")),
        },

        // ---- Pod
        ("GET", ["api", "v1", "pods"]) => {
            let pods: Vec<&Task> = s.tasks.values().collect();
            if text {
                Resp::text(pods_table(&pods))
            } else {
                list("PodList", "v1", pods.iter().map(|t| pod_json(t)).collect())
            }
        }
        ("GET", ["api", "v1", "namespaces", ns, "pods"]) => {
            let pods: Vec<&Task> = s.tasks.values().filter(|t| t.meta.namespace == *ns).collect();
            if text {
                Resp::text(pods_table(&pods))
            } else {
                list("PodList", "v1", pods.iter().map(|t| pod_json(t)).collect())
            }
        }
        ("POST", ["api", "v1", "namespaces", ns, "pods"]) => {
            let j = match parse_body(req) {
                Ok(j) => j,
                Err(r) => return r,
            };
            let meta = match meta_of(&j, "Pod", ns) {
                Ok(m) => m,
                Err(e) => return bad(&e),
            };
            let spec = match j.get("spec").ok_or("spec is required".to_string()).and_then(parse_pod_spec) {
                Ok(sp) => sp,
                Err(e) => return bad(&e),
            };
            match s.create_pod(meta, spec) {
                Ok(id) => Resp::json(201, pod_json(&s.tasks[&id])),
                Err(e) => status_err(409, "AlreadyExists", &e),
            }
        }
        ("GET", ["api", "v1", "namespaces", ns, "pods", name]) => match s.find_pod(ns, name) {
            Some(id) => Resp::json(200, pod_json(&s.tasks[&id])),
            None => status_err(404, "NotFound", &format!("pods \"{name}\" not found")),
        },
        ("GET", ["api", "v1", "namespaces", ns, "pods", name, "log"]) => match s.find_pod(ns, name) {
            Some(id) => Resp::text(s.tasks[&id].output.clone()),
            None => status_err(404, "NotFound", &format!("pods \"{name}\" not found")),
        },
        ("DELETE", ["api", "v1", "namespaces", ns, "pods", name]) => match s.find_pod(ns, name) {
            Some(id) => {
                let body = pod_json(&s.tasks[&id]);
                s.delete_pod(id);
                Resp::json(200, body)
            }
            None => status_err(404, "NotFound", &format!("pods \"{name}\" not found")),
        },

        // ---- Job
        ("GET", ["apis", "batch", "v1", "namespaces", ns, "jobs"]) => {
            let jobs: Vec<&Job> = s.jobs.values().filter(|j| j.meta.namespace == *ns).collect();
            if text {
                let mut o = format!("{:<24} {:<12} {:>6} {:>6} {:<10} {:>5}\n", "NAME", "COMPLETIONS", "ACTIVE", "FAILED", "STATUS", "AGE");
                for j in jobs {
                    let _ = writeln!(
                        o,
                        "{:<24} {:<12} {:>6} {:>6} {:<10} {:>5}",
                        j.meta.name,
                        format!("{}/{}", j.succeeded, j.completions),
                        j.active,
                        j.failed,
                        j.condition.unwrap_or("Running"),
                        age(j.created)
                    );
                }
                Resp::text(o)
            } else {
                list("JobList", "batch/v1", jobs.into_iter().map(job_json).collect())
            }
        }
        ("POST", ["apis", "batch", "v1", "namespaces", ns, "jobs"]) => {
            let j = match parse_body(req) {
                Ok(j) => j,
                Err(r) => return r,
            };
            let meta = match meta_of(&j, "Job", ns) {
                Ok(m) => m,
                Err(e) => return bad(&e),
            };
            let template = match template_of(&j) {
                Ok(t) => t,
                Err(e) => return bad(&e),
            };
            let key = (ns.to_string(), meta.name.clone());
            if s.jobs.contains_key(&key) {
                return status_err(409, "AlreadyExists", &format!("jobs \"{}\" already exists", meta.name));
            }
            let spec = j.get("spec").unwrap();
            let completions = spec.get("completions").and_then(Json::u64).unwrap_or(1).clamp(1, 10_000);
            let job = Job {
                meta,
                template,
                completions,
                parallelism: spec.get("parallelism").and_then(Json::u64).unwrap_or(1).clamp(1, 1000),
                backoff_limit: spec.get("backoffLimit").and_then(Json::u64).unwrap_or(6),
                created: unix_now(),
                seq: 0,
                succeeded: 0,
                failed: 0,
                active: 0,
                condition: None,
                completion_time: None,
            };
            let body = job_json(&job);
            s.jobs.insert(key, job);
            Resp::json(201, body)
        }
        ("GET", ["apis", "batch", "v1", "namespaces", ns, "jobs", name]) => {
            match s.jobs.get(&(ns.to_string(), name.to_string())) {
                Some(j) => Resp::json(200, job_json(j)),
                None => status_err(404, "NotFound", &format!("jobs \"{name}\" not found")),
            }
        }
        ("DELETE", ["apis", "batch", "v1", "namespaces", ns, "jobs", name]) => {
            match s.jobs.remove(&(ns.to_string(), name.to_string())) {
                Some(j) => {
                    cascade_delete(&mut s, ns, "Job", name);
                    Resp::json(200, job_json(&j))
                }
                None => status_err(404, "NotFound", &format!("jobs \"{name}\" not found")),
            }
        }

        // ---- Deployment
        ("GET", ["apis", "apps", "v1", "namespaces", ns, "deployments"]) => {
            let deps: Vec<&Deployment> = s.deployments.values().filter(|d| d.meta.namespace == *ns).collect();
            if text {
                let mut o = format!("{:<24} {:<8} {:>9} {:>11} {:>5}\n", "NAME", "READY", "RUNS-OK", "RUNS-FAILED", "AGE");
                for d in deps {
                    let (ok, failed) = deployment_counts(&s, d);
                    let _ = writeln!(
                        o,
                        "{:<24} {:<8} {:>9} {:>11} {:>5}",
                        d.meta.name,
                        format!("{}/{}", d.active, d.replicas),
                        ok,
                        failed,
                        age(d.created)
                    );
                }
                Resp::text(o)
            } else {
                list(
                    "DeploymentList",
                    "apps/v1",
                    deps.iter()
                        .map(|d| {
                            let (ok, f) = deployment_counts(&s, d);
                            deployment_json(d, ok, f)
                        })
                        .collect(),
                )
            }
        }
        ("POST", ["apis", "apps", "v1", "namespaces", ns, "deployments"]) => {
            let j = match parse_body(req) {
                Ok(j) => j,
                Err(r) => return r,
            };
            let meta = match meta_of(&j, "Deployment", ns) {
                Ok(m) => m,
                Err(e) => return bad(&e),
            };
            let template = match template_of(&j) {
                Ok(t) => t,
                Err(e) => return bad(&e),
            };
            let key = (ns.to_string(), meta.name.clone());
            if s.deployments.contains_key(&key) {
                return status_err(409, "AlreadyExists", &format!("deployments \"{}\" already exists", meta.name));
            }
            let replicas = j.at(&["spec", "replicas"]).and_then(Json::u64).unwrap_or(1).min(1000);
            let d = Deployment {
                meta,
                template,
                replicas,
                created: unix_now(),
                seq: 0,
                active: 0,
                running: 0,
                gc_succeeded: 0,
                gc_failed: 0,
            };
            let body = deployment_json(&d, 0, 0);
            s.deployments.insert(key, d);
            Resp::json(201, body)
        }
        ("GET", ["apis", "apps", "v1", "namespaces", ns, "deployments", name]) => {
            match s.deployments.get(&(ns.to_string(), name.to_string())) {
                Some(d) => {
                    let (ok, f) = deployment_counts(&s, d);
                    Resp::json(200, deployment_json(d, ok, f))
                }
                None => status_err(404, "NotFound", &format!("deployments \"{name}\" not found")),
            }
        }
        ("PUT" | "PATCH", ["apis", "apps", "v1", "namespaces", ns, "deployments", name, "scale"]) => {
            let j = match parse_body(req) {
                Ok(j) => j,
                Err(r) => return r,
            };
            let Some(r) = j.at(&["spec", "replicas"]).and_then(Json::u64) else {
                return bad("spec.replicas is required");
            };
            match s.deployments.get_mut(&(ns.to_string(), name.to_string())) {
                Some(d) => {
                    d.replicas = r.min(1000);
                    let msg = format!("deployment {ns}/{name} scaled to {r}");
                    s.event("control-plane", "api", "deployment.scale", &msg);
                    Resp::json(200, Obj::new().s("kind", "Scale").raw("spec", &Obj::new().n("replicas", r).finish()).finish())
                }
                None => status_err(404, "NotFound", &format!("deployments \"{name}\" not found")),
            }
        }
        ("DELETE", ["apis", "apps", "v1", "namespaces", ns, "deployments", name]) => {
            match s.deployments.remove(&(ns.to_string(), name.to_string())) {
                Some(d) => {
                    cascade_delete(&mut s, ns, "Deployment", name);
                    Resp::json(200, deployment_json(&d, 0, 0))
                }
                None => status_err(404, "NotFound", &format!("deployments \"{name}\" not found")),
            }
        }
        _ => status_err(404, "NotFound", "the server could not find the requested resource"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scheduler;
    use crate::state::NODE_TIMEOUT;
    use std::collections::HashMap;
    use std::sync::mpsc;
    use std::time::Instant;

    fn req(method: &str, path: &str, body: &str) -> Req {
        Req {
            method: method.into(),
            path: path.into(),
            query: HashMap::new(),
            body: body.into(),
        }
    }

    fn add_node(st: &Shared, name: &str) -> mpsc::Receiver<String> {
        let (tx, rx) = mpsc::channel();
        st.lock().unwrap().nodes.insert(
            name.into(),
            Node {
                name: name.into(),
                cpus: 1,
                mem_mb: 256,
                vmx: "off".into(),
                nested: false,
                caps: vec!["kv".into()],
                version: "0.1".into(),
                free_mb: 100,
                done: 0,
                hooks: 0,
                conn: 1,
                connected: true,
                last_seen: Instant::now(),
                running: None,
                tx: Some(tx),
                assigned: 0,
            },
        );
        let _ = NODE_TIMEOUT;
        rx
    }

    /// 模拟节点：把发给它的 RUN 都当成成功完成。
    fn drain(st: &Shared, node: &str, rx: &mpsc::Receiver<String>) {
        while let Ok(line) = rx.try_recv() {
            let m = ak_proto::Msg::parse(&line).unwrap();
            if m.verb == "RUN" {
                let id = m.get_u64("task").unwrap();
                st.lock()
                    .unwrap()
                    .finish_task(node, id, true, "ok".into(), 1);
            }
        }
    }

    fn step(st: &Shared, nodes: &[(&str, &mpsc::Receiver<String>)]) {
        for _ in 0..4 {
            {
                let mut s = st.lock().unwrap();
                reconcile(&mut s);
                scheduler::tick(&mut s);
            }
            for (n, rx) in nodes {
                drain(st, n, rx);
            }
        }
    }

    #[test]
    fn pod_crud() {
        let st = crate::new_state();
        let pod = r#"{"apiVersion":"v1","kind":"Pod","metadata":{"name":"hello","labels":{"app":"demo"}},"spec":{"program":"1 .","caps":["kv"]}}"#;
        let r = route(&req("POST", "/api/v1/namespaces/default/pods", pod), &st);
        assert_eq!(r.code, 201, "{}", r.body);
        assert_eq!(
            route(&req("POST", "/api/v1/namespaces/default/pods", pod), &st).code,
            409
        );
        let r = route(
            &req("GET", "/api/v1/namespaces/default/pods/hello", ""),
            &st,
        );
        let j = Json::parse(&r.body).unwrap();
        assert_eq!(
            j.at(&["status", "phase"]).and_then(Json::str),
            Some("Pending")
        );
        assert_eq!(
            j.at(&["metadata", "labels", "app"]).and_then(Json::str),
            Some("demo")
        );
        assert_eq!(
            route(
                &req(
                    "POST",
                    "/api/v1/namespaces/default/pods",
                    r#"{"metadata":{"name":"Bad_Name"},"spec":{"program":"1"}}"#
                ),
                &st
            )
            .code,
            400
        );
        assert_eq!(
            route(
                &req(
                    "POST",
                    "/api/v1/namespaces/default/pods",
                    r#"{"metadata":{"name":"x"},"spec":{}}"#
                ),
                &st
            )
            .code,
            400
        );
        assert_eq!(
            route(
                &req("DELETE", "/api/v1/namespaces/default/pods/hello", ""),
                &st
            )
            .code,
            200
        );
        assert_eq!(
            route(
                &req("GET", "/api/v1/namespaces/default/pods/hello", ""),
                &st
            )
            .code,
            404
        );
    }

    #[test]
    fn job_runs_to_completion() {
        let st = crate::new_state();
        let (ra, rb) = (add_node(&st, "a"), add_node(&st, "b"));
        let job = r#"{"kind":"Job","metadata":{"name":"batch"},"spec":{"completions":5,"parallelism":2,"template":{"spec":{"program":"1 ."}}}}"#;
        assert_eq!(
            route(
                &req("POST", "/apis/batch/v1/namespaces/default/jobs", job),
                &st
            )
            .code,
            201
        );
        for _ in 0..10 {
            step(&st, &[("a", &ra), ("b", &rb)]);
        }
        let s = st.lock().unwrap();
        let j = &s.jobs[&("default".into(), "batch".into())];
        assert_eq!(j.condition, Some("Complete"));
        assert_eq!(j.succeeded, 5);
        assert_eq!(owned(&s, "default", "Job", "batch").count(), 5);
    }

    #[test]
    fn deployment_keeps_replicas_and_scales() {
        let st = crate::new_state();
        let _ra = add_node(&st, "a");
        let dep = r#"{"kind":"Deployment","metadata":{"name":"agents"},"spec":{"replicas":3,"template":{"metadata":{"labels":{"app":"agent"}},"spec":{"program":"1 ."}}}}"#;
        assert_eq!(
            route(
                &req("POST", "/apis/apps/v1/namespaces/default/deployments", dep),
                &st
            )
            .code,
            201
        );
        {
            let mut s = st.lock().unwrap();
            reconcile(&mut s);
            assert_eq!(owned(&s, "default", "Deployment", "agents").count(), 3);
        }
        let r = route(
            &req(
                "PATCH",
                "/apis/apps/v1/namespaces/default/deployments/agents/scale",
                r#"{"spec":{"replicas":1}}"#,
            ),
            &st,
        );
        assert_eq!(r.code, 200);
        {
            let mut s = st.lock().unwrap();
            reconcile(&mut s);
            assert_eq!(
                owned(&s, "default", "Deployment", "agents")
                    .filter(|t| !t.phase.finished())
                    .count(),
                1
            );
        }
        // Pod 跑完后控制器补新的，旧 Pod 被回收但计入统计
        let ra = add_node(&st, "a");
        for _ in 0..10 {
            step(&st, &[("a", &ra)]);
        }
        let s = st.lock().unwrap();
        let d = &s.deployments[&("default".into(), "agents".into())];
        let (ok, _) = deployment_counts(&s, d);
        assert!(ok >= 10, "completed runs {ok}");
        assert!(owned(&s, "default", "Deployment", "agents").count() <= KEEP_FINISHED + 1);
        drop(s);
        assert_eq!(
            route(
                &req(
                    "DELETE",
                    "/apis/apps/v1/namespaces/default/deployments/agents",
                    ""
                ),
                &st
            )
            .code,
            200
        );
        assert_eq!(
            owned(&st.lock().unwrap(), "default", "Deployment", "agents").count(),
            0
        );
    }
}
