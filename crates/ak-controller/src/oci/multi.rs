//! 多容器 Pod（控制面这一半）：`initContainers`、sidecar（`restartPolicy: Always` 的 init 容器）和
//! `containers[1..]`，在内核节点上一起跑（节点那一半见 `kernel/src/linuxpod.rs`）。
//!
//! - 解析：`containers[0]` 照旧是 [`super::PodImage`]（Pod 级的 env、挂载、资源、端口都按它算），其余的容器
//!   各自的镜像、command / args、workingDir、env、volumeMounts、`limits.memory`、端口和 securityContext
//!   记在 [`Ctr`] 里（`PodImage::more`）；原样的 JSON 也留着，Pod 的 spec 原样输出、重新解析得回来。
//! - 拉取：每个容器的镜像都拉好才绑定（`prepare`）；RUN 的 `ctrs=` 一行一个容器（`CTR kind= name= argv= env=
//!   local= uid= gid= mem= img=`），各自带镜像参数（根文件系统归档的摘要、控制面的卷的挂载点……）。
//! - 状态：节点按容器重启，每次变化发 `CTR what=state`，输出发 `CTR what=log`；这里按容器记下，
//!   给出 `initContainerStatuses`、`containerStatuses`（restartCount、lastState）和每个容器的日志
//!   （`kubectl logs -c`，`--previous` 是上一次运行的）。第一个容器的输出也送进实时输出（`logs -f`）。
//! - 卷：不是第一个容器的程序读写控制面的卷时，节点在路径前面加 `/.ak-ctr/<容器名>`，[`ctr_mounts`]
//!   按那个容器的挂载点找卷。
use crate::json::{self, Json, Obj};
use crate::state::{EnvVar, State, Task};
use crate::storage::Mount;
use std::collections::BTreeMap;
use std::sync::Mutex;

/// 一个容器最多记多少字节的日志（多了丢掉前面的）
const MAX_LOG: usize = 2 << 20;

/// `containers[0]` 以外的一个容器
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Ctr {
    /// `init`、`sidecar`、`main`
    pub kind: String,
    pub name: String,
    pub image: String,
    pub command: Option<Vec<String>>,
    pub args: Option<Vec<String>>,
    pub working_dir: Option<String>,
    pub pull_policy: String,
    pub env: Vec<EnvVar>,
    pub mounts: Vec<Mount>,
    /// `resources.limits.memory`（字节，0 是没写）
    pub mem_lim: u64,
    /// `ports[].containerPort`：(端口, 是不是 UDP)
    pub ports: Vec<(u16, bool)>,
    /// 容器的 securityContext（没写时是 Pod 级的）
    pub run_as: Option<(u32, u32)>,
    /// 这个容器的探针和 `lifecycle` 钩子（控制面跑，见 lifecycle.rs）
    pub life: crate::lifecycle::Spec,
    /// 原样的 JSON（Pod 的 spec 里原样输出）
    pub raw: String,
}

fn str_list(c: &Json, k: &str, what: &str) -> Result<Option<Vec<String>>, String> {
    match c.get(k) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Arr(a)) => {
            let v = a
                .iter()
                .map(|x| x.str().map(String::from))
                .collect::<Option<Vec<_>>>()
                .ok_or_else(|| format!("{what}.{k} must be a list of strings"))?;
            if v.iter().any(|x| x.contains('\n')) {
                return Err(format!("{what}.{k} must not contain newlines"));
            }
            Ok(Some(v))
        }
        Some(_) => Err(format!("{what}.{k} must be a list of strings")),
    }
}

fn run_as(c: Option<&Json>, spec: &Json) -> Result<Option<(u32, u32)>, String> {
    let sc = |k: &str| {
        c.and_then(|c| c.at(&["securityContext", k]))
            .or_else(|| spec.at(&["securityContext", k]))
            .and_then(Json::u64)
    };
    match (sc("runAsUser"), sc("runAsGroup")) {
        (None, None) => Ok(None),
        (u, g) => {
            let u = u.unwrap_or(0);
            if u > u32::MAX as u64 || g.unwrap_or(0) > u32::MAX as u64 {
                return Err("securityContext.runAsUser / runAsGroup out of range".into());
            }
            Ok(Some((u as u32, g.unwrap_or(u) as u32)))
        }
    }
}

fn parse_one(spec: &Json, c: &Json, kind: &str, what: &str) -> Result<Ctr, String> {
    let name = c
        .get("name")
        .and_then(Json::str)
        .filter(|n| !n.is_empty())
        .ok_or_else(|| format!("{what}.name: Required value"))?
        .to_string();
    let image = c
        .get("image")
        .and_then(Json::str)
        .filter(|i| !i.is_empty())
        .ok_or_else(|| format!("{what}.image: Required value"))?
        .to_string();
    let r = super::ImageRef::parse(&image).map_err(|e| format!("{what}.image: {e}"))?;
    let pull_policy = match c.get("imagePullPolicy").and_then(Json::str) {
        None | Some("") => r.default_policy().to_string(),
        Some(p @ ("Always" | "IfNotPresent" | "Never")) => p.to_string(),
        Some(p) => {
            return Err(format!(
                "{what}.imagePullPolicy: Unsupported value: {p:?}: supported values: \"Always\", \"IfNotPresent\", \"Never\""
            ))
        }
    };
    let working_dir = c
        .get("workingDir")
        .and_then(Json::str)
        .filter(|w| !w.is_empty())
        .map(String::from);
    if let Some(w) = &working_dir {
        if !w.starts_with('/') {
            return Err(format!("{what}.workingDir {w:?} must be an absolute path"));
        }
    }
    // env、volumeMounts、resources 用现成的解析：把这个容器当成 containers[0] 的一个小 Pod 规格
    let one = Json::Obj(vec![("containers".into(), Json::Arr(vec![c.clone()]))]);
    let env = crate::k8s::parse_env(&one).map_err(|e| format!("{what}: {e}"))?;
    let mut vols = one.clone();
    if let (Json::Obj(o), Some(v)) = (&mut vols, spec.get("volumes")) {
        o.push(("volumes".into(), v.clone()));
    }
    let (_, mounts) =
        crate::storage::parse_pod_volumes(&vols).map_err(|e| format!("{what}: {e}"))?;
    let res = crate::resources::parse(&one).map_err(|e| format!("{what}: {e}"))?;
    let mut ports = Vec::new();
    for p in c.get("ports").and_then(Json::arr).unwrap_or(&[]) {
        let n = p
            .get("containerPort")
            .and_then(Json::u64)
            .filter(|n| (1..=65535).contains(n))
            .ok_or_else(|| format!("{what}.ports[].containerPort must be 1-65535"))?;
        ports.push((
            n as u16,
            p.get("protocol").and_then(Json::str) == Some("UDP"),
        ));
    }
    // 探针和钩子：用 lifecycle.rs 的解析（把这个容器当成 containers[0]），报错时换成这个容器的路径。
    // 普通的 init 容器不能写（和 k8s 一样），sidecar 可以
    let life = crate::lifecycle::parse(&one).map_err(|e| e.replace("spec.containers[0]", what))?;
    if kind == "init" {
        for k in [
            "readinessProbe",
            "livenessProbe",
            "startupProbe",
            "lifecycle",
        ] {
            if c.get(k).is_some_and(|v| *v != Json::Null) {
                return Err(format!(
                    "{what}.{k}: Forbidden: may not be set for init containers without restartPolicy=Always"
                ));
            }
        }
    }
    match (kind, c.get("restartPolicy").and_then(Json::str)) {
        (_, None) | ("sidecar", Some("Always")) => {}
        (_, Some(p)) => {
            return Err(format!(
                "{what}.restartPolicy: Unsupported value: {p:?}: only \"Always\" is allowed, and only for init containers"
            ))
        }
    }
    Ok(Ctr {
        kind: kind.into(),
        name,
        image,
        command: str_list(c, "command", what)?,
        args: str_list(c, "args", what)?,
        working_dir,
        pull_policy,
        env,
        mounts,
        mem_lim: res.mem_lim,
        ports,
        run_as: run_as(Some(c), spec)?,
        life,
        raw: c.to_string(),
    })
}

/// `initContainers` 和 `containers[1..]`（`containers[0]` 是镜像容器时才调）
pub fn parse(spec: &Json, first: &str) -> Result<Vec<Ctr>, String> {
    let mut out: Vec<Ctr> = Vec::new();
    for (i, c) in spec
        .get("initContainers")
        .and_then(Json::arr)
        .unwrap_or(&[])
        .iter()
        .enumerate()
    {
        let kind = if c.get("restartPolicy").and_then(Json::str) == Some("Always") {
            "sidecar"
        } else {
            "init"
        };
        out.push(parse_one(
            spec,
            c,
            kind,
            &format!("spec.initContainers[{i}]"),
        )?);
    }
    for (i, c) in spec
        .get("containers")
        .and_then(Json::arr)
        .unwrap_or(&[])
        .iter()
        .enumerate()
        .skip(1)
    {
        out.push(parse_one(
            spec,
            c,
            "main",
            &format!("spec.containers[{i}]"),
        )?);
    }
    let mut seen = vec![first.to_string()];
    for c in &out {
        if seen.contains(&c.name) {
            return Err(format!(
                "spec.containers[].name: Duplicate value: {:?}",
                c.name
            ));
        }
        seen.push(c.name.clone());
    }
    Ok(out)
}

/// Pod 的 spec 里输出的 `containers[1..]`（`,{…}` 接在第一个后面）和 `initContainers`
pub fn spec_parts(more: &[Ctr]) -> (String, String) {
    let mains: String = more
        .iter()
        .filter(|c| c.kind == "main")
        .map(|c| format!(",{}", c.raw))
        .collect();
    let inits = json::arr(
        more.iter()
            .filter(|c| c.kind != "main")
            .map(|c| c.raw.clone()),
    );
    (mains, inits)
}

/// RUN 的 `ctrs=` 里一个容器的一行
#[allow(clippy::too_many_arguments)]
pub fn wire_line(
    c: &Ctr,
    argv: &[String],
    env: &[(String, String)],
    local: &[String],
    uid_gid: Option<(u32, u32)>,
    img: &str,
) -> String {
    let mut l = ak_proto::Line::new("CTR")
        .kv("kind", &c.kind)
        .kv("name", &c.name)
        .text("argv", &argv.join("\n"))
        .text("env", &crate::k8s::env_wire(env))
        .text("local", &local.join("\n"))
        .text("img", img);
    if let Some((u, g)) = uid_gid {
        l = l.num("uid", u as u64).num("gid", g as u64);
    }
    if c.mem_lim > 0 {
        l = l.num("mem", c.mem_lim);
    }
    l.finish()
}

// ------------------------------------------------------------------ 状态

/// 一个容器的状态（节点报上来的）
#[derive(Debug, Clone, Default)]
pub struct CState {
    pub kind: String,
    pub name: String,
    pub image: String,
    pub image_id: String,
    /// waiting / running / terminated
    pub state: String,
    pub reason: String,
    pub msg: String,
    pub code: Option<i32>,
    pub restarts: u32,
    pub started: Option<u64>,
    pub finished: Option<u64>,
    /// 上一次运行的结束：(退出码, 原因, 开始, 结束)
    pub last: Option<(i32, String, Option<u64>, Option<u64>)>,
    pub log: String,
    pub prev: Option<String>,
}

struct PodSt {
    run: u32,
    ctrs: Vec<CState>,
    digests: Vec<String>,
}

static PODS: Mutex<BTreeMap<u64, PodSt>> = Mutex::new(BTreeMap::new());

/// 绑定前（RUN 发出去之前）：这一次运行的容器，状态从等待开始
pub fn begin(id: u64, run: u32, ctrs: Vec<CState>, digests: Vec<String>) {
    PODS.lock()
        .unwrap()
        .insert(id, PodSt { run, ctrs, digests });
}

/// 节点要归档时：这个 Pod 的某个容器用的是不是这个归档
pub fn uses_digest(id: u64, digest: &str) -> bool {
    PODS.lock()
        .unwrap()
        .get(&id)
        .is_some_and(|p| p.digests.iter().any(|d| d == digest))
}

pub fn forget_gone(s: &State) {
    PODS.lock()
        .unwrap()
        .retain(|id, _| s.tasks.contains_key(id));
}

fn cap(log: &mut String) {
    if log.len() > MAX_LOG {
        let mut cut = log.len() - MAX_LOG;
        while !log.is_char_boundary(cut) {
            cut += 1;
        }
        log.drain(..cut);
    }
}

/// `CTR task= run= name= what= text=`
pub fn on_ctr(s: &mut State, node: &str, m: &ak_proto::Msg) {
    let Some(id) = m.get_u64("task") else { return };
    let Some(t) = s.tasks.get(&id) else { return };
    if t.node.as_deref() != Some(node) {
        return;
    }
    let run = m.get_u64("run").unwrap_or(0) as u32;
    if run != 0 && run != t.attempts {
        return;
    }
    let name = m.get("name").unwrap_or("");
    let text = m.get_text("text").unwrap_or_default();
    let primary = t.spec.image.as_ref().is_some_and(|p| p.name == name);
    let mut out_live = None;
    {
        let mut g = PODS.lock().unwrap();
        let Some(p) = g.get_mut(&id).filter(|p| run == 0 || p.run == run) else {
            return;
        };
        let Some(c) = p.ctrs.iter_mut().find(|c| c.name == name) else {
            return;
        };
        let now = crate::state::unix_now();
        match m.get("what") {
            Some("log") => {
                c.log.push_str(&text);
                cap(&mut c.log);
                if primary {
                    out_live = Some(text);
                }
            }
            Some("state") => {
                let Some(sm) = ak_proto::Msg::parse(&text) else {
                    return;
                };
                let state = sm.get("state").unwrap_or("waiting");
                c.restarts = sm.get_u64("restarts").unwrap_or(0) as u32;
                c.reason = sm.get("reason").unwrap_or("").to_string();
                c.msg = sm.get_text("msg").unwrap_or_default();
                match state {
                    "running" => {
                        c.started = Some(now);
                        c.finished = None;
                        c.code = None;
                    }
                    "terminated" => {
                        c.finished = Some(now);
                        c.code = sm.get("code").and_then(|x| x.parse().ok());
                    }
                    _ => {
                        // 等着重启：刚结束的那次成了 lastState，日志成了 --previous 的
                        if c.state == "running" {
                            if let (Some(lc), Some(lr)) = (
                                sm.get("lcode").and_then(|x| x.parse().ok()),
                                sm.get("lreason"),
                            ) {
                                c.last = Some((lc, lr.to_string(), c.started, Some(now)));
                                c.prev = Some(std::mem::take(&mut c.log));
                            }
                        }
                    }
                }
                c.state = state.to_string();
            }
            _ => {}
        }
    }
    if let Some(text) = out_live {
        crate::stdio::on_out(s, id, &text);
    }
}

/// 是不是多容器的 Pod
/// 每个容器现在的状态：(名字, 状态 waiting / running / terminated, restartCount)
pub fn ctr_states(t: &Task) -> Option<Vec<(String, String, u32)>> {
    Some(
        snapshot(t)?
            .into_iter()
            .map(|c| (c.name, c.state, c.restarts))
            .collect(),
    )
}

pub fn is_multi(t: &Task) -> bool {
    t.spec.image.as_ref().is_some_and(|p| !p.more.is_empty())
}

fn snapshot(t: &Task) -> Option<Vec<CState>> {
    let pi = t.spec.image.as_ref().filter(|p| !p.more.is_empty())?;
    let g = PODS.lock().unwrap();
    if let Some(p) = g.get(&t.id) {
        return Some(p.ctrs.clone());
    }
    // 还没绑定：都在等
    let first = std::iter::once(CState {
        kind: "main".into(),
        name: pi.name.clone(),
        image: pi.image.clone(),
        ..CState::default()
    });
    let rest = pi.more.iter().map(|c| CState {
        kind: c.kind.clone(),
        name: c.name.clone(),
        image: c.image.clone(),
        ..CState::default()
    });
    let mut v: Vec<CState> = rest.clone().filter(|c| c.kind != "main").collect();
    v.extend(first);
    v.extend(rest.filter(|c| c.kind == "main"));
    Some(v)
}

fn rfc(t: Option<u64>) -> Option<String> {
    t.map(crate::k8s::rfc3339)
}

fn one_status(t: &Task, c: &CState) -> String {
    // Pod 已经结束（比如节点没再报）还写着在跑的，按结束算
    let state = if t.phase.finished() && c.state == "running" {
        "terminated"
    } else {
        c.state.as_str()
    };
    let st = match state {
        "running" => Obj::new()
            .raw(
                "running",
                &Obj::new()
                    .opt_s("startedAt", rfc(c.started).as_deref())
                    .finish(),
            )
            .finish(),
        "terminated" => {
            let code = c.code.or(t.exit_code).unwrap_or(0);
            let reason = if c.reason.is_empty() {
                if code == 0 {
                    "Completed"
                } else {
                    "Error"
                }
            } else {
                c.reason.as_str()
            };
            Obj::new()
                .raw(
                    "terminated",
                    &Obj::new()
                        .n("exitCode", code as i64)
                        .s("reason", reason)
                        .opt_s("message", Some(c.msg.as_str()).filter(|m| !m.is_empty()))
                        .opt_s("startedAt", rfc(c.started).as_deref())
                        .opt_s("finishedAt", rfc(c.finished.or(t.finished)).as_deref())
                        .finish(),
                )
                .finish()
        }
        _ => {
            let reason = if c.reason.is_empty() {
                if t.phase == crate::state::Phase::Pending && !t.reason.is_empty() {
                    // 镜像还在拉之类：Pod 的等待原因
                    t.reason.split(": ").next().unwrap_or("ContainerCreating")
                } else {
                    "ContainerCreating"
                }
            } else {
                c.reason.as_str()
            };
            Obj::new()
                .raw(
                    "waiting",
                    &Obj::new()
                        .s("reason", reason)
                        .opt_s("message", Some(c.msg.as_str()).filter(|m| !m.is_empty()))
                        .finish(),
                )
                .finish()
        }
    };
    let running = state == "running";
    let ctr_ok = crate::lifecycle::ctr_flags(t, &c.name);
    let last = c
        .last
        .as_ref()
        .map(|(code, reason, a, b)| {
            Obj::new()
                .raw(
                    "terminated",
                    &Obj::new()
                        .n("exitCode", *code as i64)
                        .s("reason", reason)
                        .opt_s("startedAt", rfc(*a).as_deref())
                        .opt_s("finishedAt", rfc(*b).as_deref())
                        .finish(),
                )
                .finish()
        })
        .unwrap_or_else(|| "{}".into());
    let mut o = Obj::new()
        .s("name", &c.name)
        .s("image", &c.image)
        .s("imageID", &c.image_id)
        .s(
            "containerID",
            &if c.image_id.is_empty() {
                String::new()
            } else {
                format!("oci://task-{}/{}", t.id, c.name)
            },
        )
        // ready / started 还要看这个容器的 readinessProbe / startupProbe（lifecycle.rs）
        .b("ready", running && ctr_ok.0)
        .b("started", running && ctr_ok.1)
        .n("restartCount", c.restarts as u64)
        .raw("state", &st)
        .raw("lastState", &last);
    if c.kind == "sidecar" {
        o = o.s("restartPolicy", "Always");
    }
    o.finish()
}

/// (initContainerStatuses, containerStatuses)；不是多容器的 Pod 时 None
pub fn status_json(t: &Task) -> Option<(String, String)> {
    let cs = snapshot(t)?;
    let inits = json::arr(
        cs.iter()
            .filter(|c| c.kind != "main")
            .map(|c| one_status(t, c)),
    );
    let mains = json::arr(
        cs.iter()
            .filter(|c| c.kind == "main")
            .map(|c| one_status(t, c)),
    );
    Some((inits, mains))
}

/// Pod 的条件：(Initialized, Ready)——init 容器都跑完（sidecar 起来了）、主容器都在跑
pub fn conditions(t: &Task) -> Option<(bool, bool)> {
    let cs = snapshot(t)?;
    let initialized = cs
        .iter()
        .filter(|c| c.kind != "main")
        .all(|c| match c.kind.as_str() {
            "sidecar" => c.state == "running",
            _ => c.state == "terminated" && c.code == Some(0),
        });
    let ready = t.phase == crate::state::Phase::Running
        && initialized
        && cs
            .iter()
            .filter(|c| c.kind != "init")
            .all(|c| c.state == "running");
    Some((initialized, ready))
}

/// `kubectl logs -c 容器 [--previous]`：不是多容器的 Pod 时 None
pub fn logs(t: &Task, container: Option<&str>, previous: bool) -> Option<Result<String, String>> {
    let cs = snapshot(t)?;
    let name = container
        .filter(|c| !c.is_empty())
        .unwrap_or_else(|| t.spec.image.as_ref().map_or("", |p| p.name.as_str()));
    let Some(c) = cs.iter().find(|c| c.name == name) else {
        let names: Vec<&str> = cs.iter().map(|c| c.name.as_str()).collect();
        return Some(Err(format!(
            "container {name} is not valid for pod {}: choose one of: [{}]",
            t.meta.name,
            names.join(" ")
        )));
    };
    if previous {
        return Some(c.prev.clone().ok_or_else(|| {
            format!(
                "previous terminated container \"{name}\" in pod \"{}\" not found",
                t.meta.name
            )
        }));
    }
    Some(Ok(c.log.clone()))
}

/// `kubectl logs -f -c 容器`：从 `sent` 往后的新输出和是不是结束了（容器结束、Pod 结束或者没了）；
/// 容器重启了（日志从头开始）就从头送
pub fn follow(s: &State, id: u64, ctr: &str, sent: &mut usize) -> Option<(String, bool)> {
    let t = s.tasks.get(&id)?;
    let g = PODS.lock().unwrap();
    let c = g.get(&id)?.ctrs.iter().find(|c| c.name == ctr)?;
    if c.log.len() < *sent {
        *sent = 0;
    }
    let mut from = *sent;
    while !c.log.is_char_boundary(from) {
        from += 1;
    }
    let text = c.log[from..].to_string();
    *sent = c.log.len();
    Some((text, t.phase.finished() || c.state == "terminated"))
}

/// 控制面的卷：节点把不是第一个容器的路径写成 `/.ak-ctr/<容器名>/路径`，换成那个容器的挂载点和路径
pub fn ctr_mounts(t: &Task, path: &str) -> Option<(Vec<Mount>, String)> {
    let rest = path.strip_prefix("/.ak-ctr/")?;
    let (name, p) = rest.split_once('/').unwrap_or((rest, ""));
    let c = t
        .spec
        .image
        .as_ref()?
        .more
        .iter()
        .find(|c| c.name == name)?;
    Some((c.mounts.clone(), format!("/{p}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probes_and_hooks_per_container() {
        use crate::lifecycle::Handler;
        let spec = Json::parse(
            r#"{"initContainers":[{"name":"proxy","image":"r/b:1","restartPolicy":"Always","ports":[{"name":"p","containerPort":9000}],
                                   "readinessProbe":{"tcpSocket":{"port":"p"}}}],
                "containers":[{"name":"app","image":"r/a:1"},
                              {"name":"api","image":"r/c:1","ports":[{"name":"web","containerPort":8080}],
                               "livenessProbe":{"httpGet":{"path":"/live","port":"web"},"failureThreshold":2},
                               "lifecycle":{"preStop":{"sleep":{"seconds":4}}}}]}"#,
        )
        .unwrap();
        let v = parse(&spec, "app").unwrap();
        // 端口名按这个容器自己的端口找
        assert_eq!(
            v[0].life.readiness.as_ref().unwrap().handler,
            Handler::Tcp { port: 9000 }
        );
        let l = v[1].life.liveness.as_ref().unwrap();
        assert_eq!(
            (l.handler.clone(), l.failure),
            (
                Handler::Http {
                    path: "/live".into(),
                    port: 8080,
                    scheme: "HTTP".into()
                },
                2
            )
        );
        assert_eq!(v[1].life.pre_stop, Some(Handler::Sleep(4)));
        // 错误带这个容器的路径；普通的 init 容器不能写探针和钩子
        let bad = Json::parse(
            r#"{"containers":[{"name":"app","image":"r/a:1"},{"name":"b","image":"r/a:1","readinessProbe":{"httpGet":{"port":"nope"}}}]}"#,
        )
        .unwrap();
        let e = parse(&bad, "app").unwrap_err();
        assert!(
            e.starts_with("spec.containers[1].readinessProbe.httpGet.port"),
            "{e}"
        );
        let init = Json::parse(
            r#"{"initContainers":[{"name":"i","image":"r/a:1","livenessProbe":{"tcpSocket":{"port":1}}}],"containers":[{"name":"app","image":"r/a:1"}]}"#,
        )
        .unwrap();
        let e = parse(&init, "app").unwrap_err();
        assert!(
            e.contains("spec.initContainers[0].livenessProbe: Forbidden"),
            "{e}"
        );
    }

    #[test]
    fn parse_containers() {
        let spec = Json::parse(
            r#"{"volumes":[{"name":"w","emptyDir":{}}],
                "initContainers":[{"name":"setup","image":"r/a:1","command":["sh","-c","echo hi"],"volumeMounts":[{"name":"w","mountPath":"/work"}]},
                                  {"name":"proxy","image":"r/b:1","restartPolicy":"Always","ports":[{"containerPort":9000}]}],
                "containers":[{"name":"app","image":"r/a:1"},
                              {"name":"helper","image":"r/c:1","env":[{"name":"X","value":"1"}],"resources":{"limits":{"memory":"32Mi"}},"securityContext":{"runAsUser":7}}]}"#,
        )
        .unwrap();
        let v = parse(&spec, "app").unwrap();
        assert_eq!(v.len(), 3);
        assert_eq!((v[0].kind.as_str(), v[0].name.as_str()), ("init", "setup"));
        assert_eq!(v[0].mounts[0].path, "/work");
        assert_eq!(v[0].command.as_ref().unwrap()[2], "echo hi");
        assert_eq!(
            (v[1].kind.as_str(), v[1].ports.clone()),
            ("sidecar", vec![(9000, false)])
        );
        assert_eq!(v[2].kind, "main");
        assert_eq!(v[2].mem_lim, 32 << 20);
        assert_eq!(v[2].run_as, Some((7, 7)));
        assert!(
            matches!(&v[2].env[0], EnvVar::Value { name, value } if name == "X" && value == "1")
        );
        // 名字重复、不认识的 restartPolicy、没写镜像
        let dup = Json::parse(
            r#"{"containers":[{"name":"app","image":"a"},{"name":"app","image":"b"}]}"#,
        )
        .unwrap();
        assert!(parse(&dup, "app").unwrap_err().contains("Duplicate"));
        let bad =
            Json::parse(r#"{"initContainers":[{"name":"i","image":"a","restartPolicy":"Never"}]}"#)
                .unwrap();
        assert!(parse(&bad, "app").unwrap_err().contains("restartPolicy"));
        let noimg =
            Json::parse(r#"{"containers":[{"name":"app","image":"a"},{"name":"x"}]}"#).unwrap();
        assert!(parse(&noimg, "app").unwrap_err().contains("image"));
        // spec 原样输出
        let (mains, inits) = spec_parts(&v);
        assert!(mains.starts_with(",{") && mains.contains("helper"));
        let inits = Json::parse(&inits).unwrap();
        assert_eq!(inits.arr().unwrap().len(), 2);
    }

    #[test]
    fn wire_round_trip() {
        let c = Ctr {
            kind: "sidecar".into(),
            name: "proxy".into(),
            mem_lim: 1 << 20,
            ..Ctr::default()
        };
        let l = wire_line(
            &c,
            &["/bin/p".into(), "a b".into()],
            &[("K".into(), "v\nw".into())],
            &["/d\t/disk\trw\t0".into()],
            Some((5, 6)),
            "rootfs sha256:x\nname proxy\n",
        );
        let m = ak_proto::Msg::parse(&l).unwrap();
        assert_eq!(m.verb, "CTR");
        assert_eq!(m.get("kind"), Some("sidecar"));
        assert_eq!(m.get_text("argv").unwrap(), "/bin/p\na b");
        assert_eq!(m.get_text("env").unwrap(), "K=v\\nw\n");
        assert_eq!(m.get_u64("uid"), Some(5));
        assert_eq!(m.get_u64("mem"), Some(1 << 20));
    }
}
