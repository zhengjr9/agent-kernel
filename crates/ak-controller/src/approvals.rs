//! 人工批准的策略、通知渠道和 kubectl 能用的 `Approval` 资源（批准本身在 `governance.rs`）。
//!
//! **策略**：Pod 所在命名空间的 `ak-approval` ConfigMap（没有时用 `ak-system/ak-approval`，再没有是
//! 一级、谁都能批、一个人就够）：
//!
//! ```yaml
//! levels: security, owners          # 按顺序的几级
//! security.approvers: alice, group:secops
//! security.required: "1"            # 这一级要几个不同的人批准
//! owners.approvers: carol, dave, erin
//! owners.required: "2"
//! notifyURLs: https://hooks.example/approvals, http://pager:8080/ak
//! notifySecret: approval-hook/key   # 同命名空间的 Secret：给通知签名（X-AK-Signature: sha256=…）
//! notifySlack: https://hooks.slack.com/services/…   # 还有 Slack、邮件这些渠道和重试的设置，见 approval_notify.rs
//! notifyEmail: secops@example.com
//! smtpServer: mail.internal:25
//! ```
//!
//! 每个人只能决定一次（同一个人不能在两级都签），拒绝马上生效，最后一级的人数够了才算批准。
//! 策略在请求建立的时候定下来（记在请求里），之后改 ConfigMap 不影响已经在等的请求。
//!
//! **通知**：事件流（`approval.requested`、`approval.vote`、`approval.approved` / `denied` / `expired`）、
//! 审计记录，和策略里配的渠道：`notifyURLs` 的 webhook（akd 把 `{"type":…,"approval":{…}}` POST 过去，
//! 配了 `notifySecret` 时带 `X-AK-Signature: sha256=<HMAC-SHA256(密钥, 请求体)>`）、Slack 的 incoming webhook、
//! 经 SMTP 的邮件；失败按策略重试（默认一共试 3 次），见 approval_notify.rs。
//!
//! **kubectl**：每条请求在 `agent.ak.dev/v1` 的 `Approval` 资源里有一份镜像（名字 `approval-<编号>`，
//! 在 Pod 的命名空间里），`kubectl get approvals`、`kubectl get approval approval-5 -o yaml`、`-w` 都能用。
//! 决定：`kubectl patch approval approval-5 --type merge -p '{"spec":{"decision":"approve","note":"ok"}}'`
//! （`decision` 是 `approve` / `deny`；RBAC 是 `agent.ak.dev` 组 `approvals` 的 `patch` / `update`），
//! 和 `akctl approval approve` 走同一个决定流程、同样按策略检查这个人能不能批。镜像只能由控制面建、删，
//! kubectl 的创建、删除和别的改动都被拒绝。
use crate::api::{Req, Resp};
use crate::governance::{Approval, Level};
use crate::json::{self, Json, Obj};
use crate::state::State;

pub const CONFIGMAP: &str = "ak-approval";

/// 一个命名空间的批准策略
#[derive(Debug, Clone, PartialEq)]
pub struct Policy {
    pub levels: Vec<Level>,
    pub notify: Vec<String>,
    /// 给通知签名的密钥（Secret 里读出来的值）
    pub secret: Option<String>,
    /// 配置错了（ConfigMap 里写错了）：照常用默认的一级，错误进事件
    pub error: Option<String>,
    /// Slack 的 incoming webhook 地址
    pub slack: Vec<String>,
    /// 邮件（SMTP）
    pub email: Option<crate::approval_notify::Email>,
    pub retry: crate::approval_notify::Retry,
    /// 只发这几种事件（`requested`、`vote`、`approved`、`denied`、`expired`）；空是全发
    pub events: Vec<String>,
}

impl Default for Policy {
    fn default() -> Self {
        Policy {
            levels: vec![Level::default_level()],
            notify: Vec::new(),
            secret: None,
            error: None,
            slack: Vec::new(),
            email: None,
            retry: crate::approval_notify::Retry::default(),
            events: Vec::new(),
        }
    }
}

fn list(v: &str) -> Vec<String> {
    v.split([',', ' ', '\n'])
        .map(str::trim)
        .filter(|x| !x.is_empty())
        .map(String::from)
        .collect()
}

/// 解析 ConfigMap 的内容（`ns` 是 ConfigMap 所在的命名空间，Secret 也在这里找）
pub fn parse(s: &State, ns: &str, data: &[(String, String)]) -> Result<Policy, String> {
    let get = |k: &str| data.iter().find(|(x, _)| x == k).map(|(_, v)| v.as_str());
    let mut p = Policy::default();
    if let Some(levels) = get("levels") {
        p.levels.clear();
        for name in list(levels) {
            let approvers = list(get(&format!("{name}.approvers")).unwrap_or(""));
            if approvers.is_empty() {
                return Err(format!("level {name} has no {name}.approvers"));
            }
            let required: u32 = match get(&format!("{name}.required")) {
                None => 1,
                Some(v) => v
                    .trim()
                    .parse()
                    .ok()
                    .filter(|n| *n >= 1)
                    .ok_or_else(|| format!("{name}.required must be a whole number >= 1"))?,
            };
            if !approvers
                .iter()
                .any(|a| a == "*" || a.starts_with("group:"))
                && (required as usize) > approvers.len()
            {
                return Err(format!(
                    "level {name} needs {required} approvers but lists only {}",
                    approvers.len()
                ));
            }
            p.levels.push(Level {
                name,
                approvers,
                required,
            });
        }
        if p.levels.is_empty() {
            return Err("levels is empty".into());
        }
    }
    if let Some(u) = get("notifyURLs") {
        for url in list(u) {
            crate::model::split_url(&url).map_err(|e| format!("notifyURLs: {e}"))?;
            p.notify.push(url);
        }
    }
    // 同命名空间的 Secret 里的一个值（`名字/键`，没写键时是 `key`）
    let secret_value = |what: &str, sec: &str| -> Result<String, String> {
        let (name, key) = sec.trim().split_once('/').unwrap_or((sec.trim(), "key"));
        let secret = s
            .secrets
            .get(&(ns.to_string(), name.to_string()))
            .ok_or_else(|| format!("{what}: secret {ns}/{name} not found"))?;
        secret
            .data
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.trim().to_string())
            .ok_or_else(|| format!("{what}: secret {ns}/{name} has no key {key:?}"))
    };
    if let Some(sec) = get("notifySecret") {
        p.secret = Some(secret_value("notifySecret", sec)?);
    }
    let mut slack = list(get("notifySlack").unwrap_or(""));
    if let Some(sec) = get("notifySlackSecret") {
        slack.push(secret_value("notifySlackSecret", sec)?);
    }
    for url in slack {
        crate::model::split_url(&url).map_err(|e| format!("notifySlack: {e}"))?;
        p.slack.push(url);
    }
    let to = list(get("notifyEmail").unwrap_or(""));
    if !to.is_empty() {
        let bad = |a: &String| !a.contains('@') || a.contains(['<', '>', '\r', '\n']);
        if let Some(a) = to.iter().find(|a| bad(a)) {
            return Err(format!("notifyEmail: {a:?} is not an email address"));
        }
        let server = get("smtpServer")
            .map(|v| {
                v.trim()
                    .trim_start_matches("smtp://")
                    .trim_start_matches("smtps://")
                    .to_string()
            })
            .filter(|v| !v.is_empty())
            .ok_or("notifyEmail needs smtpServer (host:port)")?;
        let from = get("smtpFrom")
            .map(|v| v.trim().to_string())
            .unwrap_or_else(|| "akd@localhost".into());
        if bad(&from) {
            return Err(format!("smtpFrom: {from:?} is not an email address"));
        }
        let auth = match get("smtpAuthSecret") {
            None => None,
            Some(sec) => {
                let v = secret_value("smtpAuthSecret", sec)?;
                let (u, pw) = v
                    .split_once(':')
                    .ok_or("smtpAuthSecret: the value must be user:password")?;
                Some((u.to_string(), pw.to_string()))
            }
        };
        let implicit = get("smtpServer").is_some_and(|v| v.trim().starts_with("smtps://"));
        let tls = match get("smtpTLS") {
            None if implicit => crate::approval_notify::SmtpTls::Smtps,
            None => crate::approval_notify::SmtpTls::Auto,
            Some(v) => crate::approval_notify::SmtpTls::parse(v)
                .ok_or_else(|| format!("smtpTLS: {v:?} is not starttls, smtps or none"))?,
        };
        // 校验 SMTP 服务器证书的 CA：同命名空间的 ConfigMap 里的 PEM（`名字/键`，没写键时是 `ca.crt`）
        let ca = match get("smtpCA") {
            None => None,
            Some(r) => {
                let (name, key) = r.trim().split_once('/').unwrap_or((r.trim(), "ca.crt"));
                let cm = s
                    .configmaps
                    .get(&(ns.to_string(), name.to_string()))
                    .ok_or_else(|| format!("smtpCA: configmap {ns}/{name} not found"))?;
                let pem = cm
                    .data
                    .iter()
                    .find(|(k, _)| k == key)
                    .map(|(_, v)| v.clone())
                    .ok_or_else(|| format!("smtpCA: configmap {ns}/{name} has no key {key:?}"))?;
                crate::approval_notify::smtp_tls_config(Some(&pem))?;
                Some(pem)
            }
        };
        let server_name = get("smtpServerName")
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());
        if let Some(n) = &server_name {
            rustls::pki_types::ServerName::try_from(n.clone())
                .map_err(|_| format!("smtpServerName: {n:?} is not a host name or IP address"))?;
        }
        p.email = Some(crate::approval_notify::Email {
            to,
            server,
            from,
            auth,
            tls,
            ca,
            server_name,
        });
    }
    if let Some(v) = get("notifyRetries") {
        p.retry.retries = v
            .trim()
            .parse()
            .ok()
            .filter(|n| *n <= 10)
            .ok_or("notifyRetries must be a whole number from 0 to 10")?;
    }
    if let Some(v) = get("notifyBackoffMs") {
        p.retry.backoff_ms = v
            .trim()
            .parse()
            .ok()
            .filter(|n| *n <= 30_000)
            .ok_or("notifyBackoffMs must be a whole number of milliseconds up to 30000")?;
    }
    if let Some(v) = get("notifyEvents") {
        for e in list(v) {
            let e = e.trim_start_matches("approval.").to_string();
            if !["requested", "vote", "approved", "denied", "expired"].contains(&e.as_str()) {
                return Err(format!(
                    "notifyEvents: unknown event {e:?} (requested, vote, approved, denied, expired)"
                ));
            }
            p.events.push(e);
        }
    }
    Ok(p)
}

/// 这个命名空间的策略：自己的 ConfigMap，没有时 `ak-system` 的，再没有是默认
pub fn policy(s: &State, ns: &str) -> Policy {
    for n in [ns, crate::modelcfg::SYSTEM_NS] {
        if let Some(cm) = s.configmaps.get(&(n.to_string(), CONFIGMAP.to_string())) {
            return match parse(s, n, &cm.data) {
                Ok(p) => p,
                Err(e) => Policy {
                    error: Some(format!("{n}/{CONFIGMAP}: {e}")),
                    ..Policy::default()
                },
            };
        }
    }
    Policy::default()
}

/// 还在等谁（给人看的）
pub fn waiting_for(a: &Approval) -> String {
    if a.status != "pending" {
        return String::new();
    }
    match a.levels.get(a.level) {
        Some(l) => {
            let yes = a
                .votes
                .iter()
                .filter(|v| v.level == a.level && v.approve)
                .count();
            format!(
                "{} more of {}",
                (l.required as usize).saturating_sub(yes),
                l.approvers.join(",")
            )
        }
        None => String::new(),
    }
}

fn level_label(a: &Approval) -> String {
    let n = a.levels.len().max(1);
    match a.levels.get(a.level) {
        Some(l) if a.status == "pending" => format!("{} ({}/{n})", l.name, a.level + 1),
        _ => format!("{n}/{n}"),
    }
}

// ------------------------------------------------------------------ 通知

/// 发通知（事件已经由 governance 记了）：策略里的 webhook，另开线程发，不挡住控制面
pub fn notify(s: &mut State, a: &Approval, kind: &str) {
    let p = policy(s, &a.ns);
    if let Some(e) = &p.error {
        let obj = s.tasks.get(&a.task).map(crate::state::ObjRef::pod);
        s.event_for(obj, &a.node, "governance", "approval.policy-error", e);
    }
    let short = kind.strip_prefix("approval.").unwrap_or(kind);
    if !p.events.is_empty() && !p.events.iter().any(|e| e == short) {
        return;
    }
    if p.notify.is_empty() && p.slack.is_empty() && p.email.is_none() {
        return;
    }
    crate::approval_notify::send(
        crate::approval_notify::Send {
            webhooks: p.notify,
            secret: p.secret,
            slack: p.slack,
            email: p.email,
            retry: p.retry,
        },
        a,
        kind,
        &waiting_for(a),
    );
}

// ------------------------------------------------------------------ kubectl 的 Approval 资源

fn mirror_name(id: u64) -> String {
    format!("approval-{id}")
}

/// 镜像对象的内容
pub fn mirror(a: &Approval) -> Json {
    let levels: Vec<String> = a
        .levels
        .iter()
        .enumerate()
        .map(|(i, l)| {
            let votes: Vec<String> = a
                .votes
                .iter()
                .filter(|v| v.level == i)
                .map(|v| {
                    Obj::new()
                        .s("user", &v.user)
                        .s("decision", if v.approve { "approve" } else { "deny" })
                        .s("note", &v.note)
                        .s("time", &crate::k8s::rfc3339(v.time))
                        .finish()
                })
                .collect();
            Obj::new()
                .s("name", &l.name)
                .raw("approvers", &json::str_arr(&l.approvers))
                .n("required", l.required)
                .raw("votes", &json::arr(votes))
                .finish()
        })
        .collect();
    let mut status = Obj::new()
        .s("phase", &a.status)
        .s("level", &level_label(a))
        .s("waitingFor", &waiting_for(a))
        .raw("levels", &json::arr(levels))
        .s("deadline", &crate::k8s::rfc3339(a.deadline));
    if !a.decided_by.is_empty() {
        status = status.s("decidedBy", &a.decided_by);
    }
    if a.decided > 0 {
        status = status.s("decided", &crate::k8s::rfc3339(a.decided));
    }
    let args = Json::parse(&a.args).unwrap_or(Json::Arr(vec![]));
    let obj = Obj::new()
        .s("apiVersion", "agent.ak.dev/v1")
        .s("kind", "Approval")
        .raw(
            "metadata",
            &Obj::new()
                .s("name", &mirror_name(a.id))
                .s("namespace", &a.ns)
                .raw(
                    "labels",
                    &Obj::new()
                        .s("agent.ak.dev/pod", &a.pod)
                        .s("agent.ak.dev/status", &a.status)
                        .finish(),
                )
                .finish(),
        )
        .raw(
            "spec",
            &Obj::new()
                .n("id", a.id)
                .s("pod", &a.pod)
                .n("task", a.task)
                .s("tool", &a.tool)
                .raw("args", &args.to_string())
                .s("requestedBy", &a.by)
                .s("reason", &a.reason)
                .finish(),
        )
        .raw("status", &status.finish())
        .finish();
    Json::parse(&obj).unwrap_or(Json::Null)
}

/// 把一条请求的镜像写进 `State::custom`（list / get / watch / 表格走自定义资源的那一套）
pub fn sync(s: &mut State, a: &Approval) {
    let key = (a.ns.clone(), mirror_name(a.id));
    let obj = mirror(a);
    let objs = s
        .custom
        .entry(crate::extres::APPROVALS.to_string())
        .or_default();
    match objs.get_mut(&key) {
        Some(o) => {
            if o.obj != obj {
                o.obj = obj;
            }
        }
        None => {
            objs.insert(
                key,
                crate::crd::CustomObj {
                    obj,
                    created: a.created,
                    uid: crate::uid::derived(&["approval", &a.id.to_string()]),
                    generation: 1,
                    managed: Vec::new(),
                },
            );
        }
    }
}

/// 请求删掉了（决定过一天以后）：镜像也删
pub fn unsync(s: &mut State, a: &Approval) {
    if let Some(m) = s.custom.get_mut(crate::extres::APPROVALS) {
        m.remove(&(a.ns.clone(), mirror_name(a.id)));
    }
}

/// 状态里有、镜像里没有的补上（从老的状态文件恢复以后），镜像里有、请求已经没了的删掉
pub fn ensure_crd(s: &mut State) {
    let want: Vec<Approval> = s.approvals.values().cloned().collect();
    let have = s
        .custom
        .get(crate::extres::APPROVALS)
        .map(|m| m.len())
        .unwrap_or(0);
    if have == want.len() {
        return;
    }
    for a in &want {
        sync(s, a);
    }
    let keep: std::collections::BTreeSet<(String, String)> = want
        .iter()
        .map(|a| (a.ns.clone(), mirror_name(a.id)))
        .collect();
    if let Some(m) = s.custom.get_mut(crate::extres::APPROVALS) {
        let gone: Vec<(String, String)> =
            m.keys().filter(|k| !keep.contains(*k)).cloned().collect();
        for k in gone {
            m.remove(&k);
        }
    }
}

fn forbid(msg: &str) -> Resp {
    crate::k8s_api::status_err(405, "MethodNotAllowed", msg)
}

/// kubectl 对 `approvals.agent.ak.dev` 的写：只认改 `spec.decision`（和 `spec.note`）的 PATCH / PUT，
/// 按批准的策略做决定；别的写一律拒绝。`crd.rs` 在拿着状态锁的时候调用
pub fn cr_write(req: &Req, s: &mut State, ns: &str, name: Option<&str>, sub: Option<&str>) -> Resp {
    let Some(name) = name else {
        return forbid(
            "approvals are created by the control plane when a tool call waits for a person",
        );
    };
    if !matches!(req.method.as_str(), "PATCH" | "PUT") || sub.is_some() {
        return forbid("approvals are kept by the control plane: only spec.decision can be set (kubectl patch)");
    }
    let id = name
        .strip_prefix("approval-")
        .and_then(|x| x.parse::<u64>().ok());
    let Some(a) = id
        .and_then(|i| s.approvals.get(&i))
        .filter(|a| a.ns == ns)
        .cloned()
    else {
        return crate::k8s_api::status_err(
            404,
            "NotFound",
            &format!("approvals.agent.ak.dev \"{name}\" not found"),
        );
    };
    let Ok(body) = Json::parse(&req.body) else {
        return crate::k8s_api::status_err(400, "BadRequest", "the body must be JSON");
    };
    // merge / strategic merge patch 和 PUT 都是对象：取 spec.decision；JSON patch 是数组：找 /spec/decision
    let (decision, note) = match &body {
        Json::Arr(ops) => {
            let find = |p: &str| {
                ops.iter()
                    .find(|o| o.get("path").and_then(Json::str) == Some(p))
                    .and_then(|o| o.get("value"))
                    .and_then(Json::str)
                    .map(String::from)
            };
            (find("/spec/decision"), find("/spec/note"))
        }
        j => (
            j.at(&["spec", "decision"])
                .and_then(Json::str)
                .map(String::from),
            j.at(&["spec", "note"])
                .and_then(Json::str)
                .map(String::from),
        ),
    };
    let approve = match decision.as_deref().map(str::trim) {
        Some("approve" | "approved" | "Approve") => true,
        Some("deny" | "denied" | "Deny") => false,
        Some(other) => {
            return crate::k8s_api::status_err(
                422,
                "Invalid",
                &format!("spec.decision must be approve or deny, got {other:?}"),
            )
        }
        None => {
            return forbid("approvals are kept by the control plane: only spec.decision can be set")
        }
    };
    let (user, groups) = req
        .user
        .as_ref()
        .map(|u| (u.name.clone(), u.groups.clone()))
        .unwrap_or_else(|| ("anonymous".into(), Vec::new()));
    match crate::governance::decide_as(
        s,
        a.id,
        approve,
        &user,
        &groups,
        note.as_deref().unwrap_or(""),
    ) {
        Ok(_) => {
            let a = s.approvals.get(&a.id).cloned().unwrap_or(a);
            let mut j = mirror(&a);
            if let Some(o) = s
                .custom
                .get(crate::extres::APPROVALS)
                .and_then(|m| m.get(&(a.ns.clone(), mirror_name(a.id))))
            {
                if let Some(m) = j.get_mut("metadata") {
                    m.set("uid", Json::Str(o.uid.clone()));
                    m.set(
                        "creationTimestamp",
                        Json::Str(crate::k8s::rfc3339(o.created)),
                    );
                }
            }
            Resp::json(200, j.to_string())
        }
        Err(e) if e.starts_with("forbidden") => crate::k8s_api::status_err(403, "Forbidden", &e),
        Err(e) => crate::k8s_api::status_err(409, "Conflict", &e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kv(p: &[(&str, &str)]) -> Vec<(String, String)> {
        p.iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect()
    }

    #[test]
    fn policies_parse() {
        let s = State::default();
        let p = parse(
            &s,
            "t",
            &kv(&[
                ("levels", "security, owners"),
                ("security.approvers", "alice, group:secops"),
                ("owners.approvers", "carol dave erin"),
                ("owners.required", "2"),
                ("notifyURLs", "http://127.0.0.1:9/x"),
            ]),
        )
        .unwrap();
        assert_eq!(p.levels.len(), 2);
        assert_eq!(p.levels[0].required, 1);
        assert_eq!(p.levels[1].approvers, vec!["carol", "dave", "erin"]);
        assert!(p.levels[0].allows("bob", &["secops".into()]));
        assert!(!p.levels[0].allows("bob", &["dev".into()]));
        for bad in [
            kv(&[("levels", "x")]),
            kv(&[("levels", "x"), ("x.approvers", "a"), ("x.required", "2")]),
            kv(&[("levels", "x"), ("x.approvers", "a"), ("x.required", "0")]),
            kv(&[("notifyURLs", "not a url")]),
            kv(&[("notifySecret", "nope/k")]),
        ] {
            assert!(parse(&s, "t", &bad).is_err(), "{bad:?}");
        }
        assert_eq!(policy(&s, "none"), Policy::default());
    }

    #[test]
    fn levels_and_votes() {
        let mut s = State::default();
        let a = Approval {
            id: 7,
            task: 1,
            pod: "p".into(),
            ns: "t".into(),
            node: "n".into(),
            seq: 1,
            tool: "http".into(),
            args: "[]".into(),
            by: "policy".into(),
            reason: String::new(),
            status: "pending".into(),
            decided_by: String::new(),
            note: String::new(),
            created: 1,
            deadline: 4_000_000_000,
            decided: 0,
            levels: vec![
                Level {
                    name: "security".into(),
                    approvers: vec!["group:secops".into()],
                    required: 1,
                },
                Level {
                    name: "owners".into(),
                    approvers: vec!["carol".into(), "dave".into(), "erin".into()],
                    required: 2,
                },
            ],
            votes: vec![],
            level: 0,
        };
        s.approvals.insert(7, a.clone());
        sync(&mut s, &a);
        use crate::governance::decide_as;
        let e = decide_as(&mut s, 7, true, "carol", &[], "").unwrap_err();
        assert!(e.contains("carol may not decide level security"), "{e}");
        decide_as(&mut s, 7, true, "bob", &["secops".into()], "fine").unwrap();
        assert_eq!(s.approvals[&7].level, 1);
        assert_eq!(waiting_for(&s.approvals[&7]), "2 more of carol,dave,erin");
        // 同一个人只能决定一次（哪怕他也在下一级的名单里）
        let e = decide_as(&mut s, 7, true, "bob", &["secops".into()], "").unwrap_err();
        assert!(e.contains("bob may not decide level owners"), "{e}");
        decide_as(&mut s, 7, true, "carol", &[], "").unwrap();
        assert_eq!(s.approvals[&7].status, "pending");
        let e = decide_as(&mut s, 7, true, "carol", &[], "").unwrap_err();
        assert!(e.contains("already decided"), "{e}");
        decide_as(&mut s, 7, true, "dave", &[], "ok").unwrap();
        let a = &s.approvals[&7];
        assert_eq!(a.status, "approved");
        assert_eq!(a.decided_by, "bob,carol,dave");
        // 镜像跟着变
        let m = &s.custom[crate::extres::APPROVALS][&("t".to_string(), "approval-7".to_string())];
        assert_eq!(
            m.obj.at(&["status", "phase"]).and_then(Json::str),
            Some("approved")
        );
        // 持久化来回一遍不变
        let j = Json::parse(&crate::governance::approval_json(&7, a)).unwrap();
        let mut s2 = State::default();
        crate::governance::restore_approval(&mut s2, &j).unwrap();
        assert_eq!(&s2.approvals[&7], a);
    }
}
