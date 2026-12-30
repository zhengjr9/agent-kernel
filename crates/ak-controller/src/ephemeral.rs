//! 临时容器（`pods/ephemeralcontainers` 子资源）和 `kubectl debug POD -it --image=…`。
//!
//! `kubectl debug` 先 PATCH 这个子资源（在 `spec.ephemeralContainers` 里加一项），等 Pod 的
//! `status.ephemeralContainerStatuses` 里它变成 running，再 attach 到这个容器。akd 里临时容器是在 Pod 的
//! 节点上、用 Pod 的卷和环境变量跑的伴随任务（和 `kubectl exec` 一样，见 `exec.rs`）：
//! - `command` 不写（用镜像默认的，比如 busybox 的 sh）或者是 `sh` / `bash` / `ash` 时，是控制面内置的
//!   shell（`shell.rs`），attach 时开始，attach 断开时容器结束（`terminated`，退出码是 shell 的）；
//! - 写了别的 `command` 时，`command` 和 `args` 连起来是一段 AgentScript，加上就开始跑，attach 看它的
//!   输出、给它 stdin（`stdin: true` 时）。
//!
//! `image` 只记下、不拉取（AgentScript 和内置 shell 不需要镜像）；`targetContainerName` 只检查是 Pod 里的
//! 容器。和 Kubernetes 一样，临时容器只能加、不能改也不能删，也不能出现在 Pod 创建时的规格里。
//! 记录在主副本的内存里（不持久化、不复制；akd 重启或换主副本后 Pod 上看不到以前加的临时容器）。
use crate::api::{Req, Resp};
use crate::json::{self, Json, Obj};
use crate::k8s_api::status_err;
use crate::state::Phase;
use crate::Shared;
use std::collections::BTreeMap;
use std::sync::Mutex;

#[derive(Debug, Clone)]
pub struct Eph {
    pub name: String,
    pub image: String,
    pub command: Vec<String>,
    pub args: Vec<String>,
    pub stdin: bool,
    pub tty: bool,
    pub target: Option<String>,
    /// AgentScript 的临时容器：伴随任务的编号
    pub task: Option<u64>,
    pub started: u64,
    /// 内置 shell 的临时容器结束了：退出码
    pub exited: Option<i64>,
    /// 原样的规格（GET 时返回）
    pub spec: Json,
}

impl Eph {
    fn shell(&self) -> bool {
        self.command.is_empty()
            || (self.command.len() == 1
                && crate::shell::SHELLS.contains(&self.command[0].as_str())
                && self.args.is_empty())
    }
}

/// Pod 的 uid → 它的临时容器
static STORE: Mutex<BTreeMap<String, Vec<Eph>>> = Mutex::new(BTreeMap::new());

fn strs(j: Option<&Json>) -> Vec<String> {
    j.and_then(Json::arr)
        .unwrap_or(&[])
        .iter()
        .filter_map(|x| x.str().map(String::from))
        .collect()
}

/// Pod 的 JSON 里多出来的 `spec.ephemeralContainers` 和 `status.ephemeralContainerStatuses`。
pub fn pod_fields(s: &crate::state::State, t: &crate::state::Task) -> Option<(String, String)> {
    let store = STORE.lock().unwrap();
    let list = store.get(&t.meta.uid).filter(|l| !l.is_empty())?;
    let specs = json::arr(list.iter().map(|e| e.spec.to_string()));
    let statuses = json::arr(list.iter().map(|e| {
        let started = crate::k8s::rfc3339(e.started);
        let state = match (e.task.and_then(|id| s.tasks.get(&id)), e.exited) {
            (_, Some(code)) => terminated(code, "Completed", &started),
            (Some(c), _) if c.phase.finished() => terminated(
                if c.phase == Phase::Succeeded { 0 } else { 1 },
                if c.phase == Phase::Succeeded {
                    "Completed"
                } else {
                    "Error"
                },
                &started,
            ),
            (Some(c), _) if c.phase == Phase::Pending => Obj::new()
                .raw(
                    "waiting",
                    &Obj::new().s("reason", "ContainerCreating").finish(),
                )
                .finish(),
            // 伴随任务被删了（跑完收走）
            (None, None) if !e.shell() => terminated(0, "Completed", &started),
            _ => Obj::new()
                .raw("running", &Obj::new().s("startedAt", &started).finish())
                .finish(),
        };
        Obj::new()
            .s("name", &e.name)
            .s("image", &e.image)
            .s("imageID", "")
            .b("ready", false)
            .n("restartCount", 0)
            .raw("state", &state)
            .finish()
    }));
    Some((specs, statuses))
}

fn terminated(code: i64, reason: &str, started: &str) -> String {
    Obj::new()
        .raw(
            "terminated",
            &Obj::new()
                .n("exitCode", code)
                .s("reason", reason)
                .s("startedAt", started)
                .finish(),
        )
        .finish()
}

/// Pod 删掉以后清掉它的临时容器
pub fn forget(uid: &str) {
    STORE.lock().unwrap().remove(uid);
}

/// `GET` / `PATCH` / `PUT /api/v1/namespaces/{ns}/pods/{name}/ephemeralcontainers`
pub fn serve(req: &Req, st: &Shared, ns: &str, name: &str) -> Resp {
    let (id, old) = {
        let s = st.lock().unwrap();
        let Some(id) = s.find_pod(ns, name) else {
            return status_err(404, "NotFound", &format!("pods \"{name}\" not found"));
        };
        (
            id,
            Json::parse(&crate::k8s::pod_json_in(&s, &s.tasks[&id])).unwrap_or(Json::Null),
        )
    };
    if req.method == "GET" {
        return Resp::json(200, old.to_string());
    }
    if req.method != "PATCH" && req.method != "PUT" {
        return status_err(
            405,
            "MethodNotAllowed",
            "method not allowed on ephemeralcontainers",
        );
    }
    let Ok(body) = Json::parse(&req.body) else {
        return status_err(400, "BadRequest", "request body is not JSON");
    };
    let new = if req.method == "PATCH" {
        let mut base = old.clone();
        let r = if req.ctype.contains("json-patch") {
            crate::k8s_api::json_patch(&mut base, &body)
        } else if req.ctype.contains("strategic-merge-patch") {
            crate::smp::apply(&mut base, &body)
        } else {
            json::merge_patch(&mut base, &body);
            Ok(())
        };
        if let Err(e) = r {
            return status_err(422, "Invalid", &e);
        }
        base
    } else {
        body
    };
    let list: Vec<Json> = new
        .at(&["spec", "ephemeralContainers"])
        .and_then(Json::arr)
        .map(|a| a.to_vec())
        .unwrap_or_default();
    let invalid = |m: String| {
        status_err(
            422,
            "Invalid",
            &format!("Pod \"{name}\" is invalid: spec.ephemeralContainers: {m}"),
        )
    };
    let s = st.lock().unwrap();
    let Some(t) = s.tasks.get(&id) else {
        return status_err(404, "NotFound", &format!("pods \"{name}\" not found"));
    };
    if t.phase.finished() {
        return invalid("Forbidden: cannot add ephemeral containers to a completed pod".into());
    }
    let uid = t.meta.uid.clone();
    let containers: Vec<String> = Json::parse(&crate::k8s::pod_json(t))
        .ok()
        .and_then(|p| {
            p.at(&["spec", "containers"])
                .and_then(Json::arr)
                .map(|a| a.to_vec())
        })
        .unwrap_or_default()
        .iter()
        .filter_map(|c| c.get("name").and_then(Json::str).map(String::from))
        .collect();
    let have: Vec<Eph> = STORE.lock().unwrap().get(&uid).cloned().unwrap_or_default();
    // 已有的不能改、不能删
    for e in &have {
        match list
            .iter()
            .find(|c| c.get("name").and_then(Json::str) == Some(&e.name))
        {
            None => {
                return invalid(format!(
                    "Forbidden: existing ephemeral containers \"{}\" may not be removed",
                    e.name
                ))
            }
            Some(c) if *c != e.spec => {
                return invalid(format!(
                    "Forbidden: existing ephemeral containers \"{}\" may not be changed",
                    e.name
                ))
            }
            _ => {}
        }
    }
    let mut added = Vec::new();
    for (i, c) in list.iter().enumerate() {
        let Some(cname) = c.get("name").and_then(Json::str).filter(|n| !n.is_empty()) else {
            return invalid(format!("[{i}].name: Required value"));
        };
        if have.iter().any(|e| e.name == cname) {
            continue;
        }
        if containers.iter().any(|n| n == cname) || added.iter().any(|e: &Eph| e.name == cname) {
            return invalid(format!("[{i}].name: Duplicate value: {cname:?}"));
        }
        let Some(image) = c.get("image").and_then(Json::str).filter(|n| !n.is_empty()) else {
            return invalid(format!("[{i}].image: Required value"));
        };
        let target = c
            .get("targetContainerName")
            .and_then(Json::str)
            .filter(|n| !n.is_empty())
            .map(String::from);
        if let Some(tc) = &target {
            if !containers.contains(tc) {
                return invalid(format!("[{i}].targetContainerName: Not found: {tc:?}"));
            }
        }
        for k in [
            "ports",
            "livenessProbe",
            "readinessProbe",
            "startupProbe",
            "lifecycle",
        ] {
            if c.get(k)
                .is_some_and(|v| *v != Json::Null && *v != Json::Arr(vec![]))
            {
                return invalid(format!(
                    "[{i}].{k}: Forbidden: cannot be set for an Ephemeral Container"
                ));
            }
        }
        let flag = |k: &str| c.get(k).and_then(Json::bool).unwrap_or(false);
        added.push(Eph {
            name: cname.to_string(),
            image: image.to_string(),
            command: strs(c.get("command")),
            args: strs(c.get("args")),
            stdin: flag("stdin"),
            tty: flag("tty"),
            target,
            task: None,
            started: crate::state::unix_now(),
            exited: None,
            spec: c.clone(),
        });
    }
    drop(s);
    // AgentScript 的临时容器马上开始跑
    for e in added.iter_mut().filter(|e| !e.shell()) {
        let src = e
            .command
            .iter()
            .chain(e.args.iter())
            .cloned()
            .collect::<Vec<_>>()
            .join(" ");
        match crate::exec::start(st, ns, name, &src, None, e.stdin) {
            Ok(tid) => e.task = Some(tid),
            Err(err) => return invalid(format!("[{}]: {err}", e.name)),
        }
    }
    let mut s = st.lock().unwrap();
    if !added.is_empty() {
        let names: Vec<String> = added.iter().map(|e| e.name.clone()).collect();
        STORE.lock().unwrap().entry(uid).or_default().extend(added);
        // 让 watch 看到 Pod 变了
        if s.tasks.get_mut(&id).is_some() {
            let node = s.tasks[&id].node.clone().unwrap_or_default();
            s.event(
                &node,
                &format!("task:{id}"),
                "pod.debug",
                &format!(
                    "{ns}/{name}: ephemeral container(s) {} added",
                    names.join(", ")
                ),
            );
        }
    }
    match s.tasks.get(&id) {
        Some(t) => Resp::json(200, crate::k8s::pod_json_in(&s, t)),
        None => status_err(404, "NotFound", &format!("pods \"{name}\" not found")),
    }
}

/// attach 到一个临时容器：内置 shell 的在这里开 shell，AgentScript 的接到它的伴随任务。
/// 不是临时容器时 None（照常 attach Pod）。
pub fn find(st: &Shared, ns: &str, name: &str, container: &str) -> Option<Eph> {
    let s = st.lock().unwrap();
    let id = s.find_pod(ns, name)?;
    let uid = s.tasks.get(&id)?.meta.uid.clone();
    STORE
        .lock()
        .unwrap()
        .get(&uid)?
        .iter()
        .find(|e| e.name == container)
        .cloned()
}

/// 内置 shell 的临时容器结束（attach 断开）：记下退出码，Pod 的状态里是 terminated。
pub fn exited(st: &Shared, ns: &str, name: &str, container: &str, code: i64) {
    let mut s = st.lock().unwrap();
    let Some(id) = s.find_pod(ns, name) else {
        return;
    };
    let uid = s.tasks[&id].meta.uid.clone();
    if let Some(e) = STORE
        .lock()
        .unwrap()
        .get_mut(&uid)
        .and_then(|l| l.iter_mut().find(|e| e.name == container))
    {
        e.exited = Some(code);
    }
    let _ = s.tasks.get_mut(&id);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_or_script() {
        let mk = |c: &[&str], a: &[&str]| Eph {
            name: "d".into(),
            image: "busybox".into(),
            command: c.iter().map(|x| x.to_string()).collect(),
            args: a.iter().map(|x| x.to_string()).collect(),
            stdin: true,
            tty: true,
            target: None,
            task: None,
            started: 0,
            exited: None,
            spec: Json::Null,
        };
        assert!(mk(&[], &[]).shell());
        assert!(mk(&["sh"], &[]).shell());
        assert!(!mk(&["sh"], &["-c", "x"]).shell());
        assert!(!mk(&["\"hi\" emit"], &[]).shell());
    }
}
