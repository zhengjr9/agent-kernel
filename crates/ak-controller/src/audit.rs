//! API 审计日志（`audit.k8s.io/v1`），相当于 kube-apiserver 的 `--audit-policy-file` 和日志后端
//! （`--audit-log-path`、`--audit-log-maxsize`、`--audit-log-maxbackup`）。
//!
//! - **策略**：`kind: Policy` 的 YAML / JSON。`rules` 按顺序匹配，第一条匹配的决定级别（`None`、`Metadata`、
//!   `Request`、`RequestResponse`）；都不匹配时是 `None`（不记）。规则的条件和 k8s 一样：`users`、`userGroups`、
//!   `verbs`、`namespaces`（集群级的对象是空串）、`resources`（`group`、`resources` 里可写 `pods/log` 这样的
//!   子资源和 `*/status`、`pods/*`，`resourceNames`）、`nonResourceURLs`（`/healthz*` 这样的前缀）。
//!   `omitStages`（策略级和规则级合起来）、`omitManagedFields`（策略级，规则级可以覆盖）。
//! - **阶段**：普通请求是 `RequestReceived`（认证之后，按策略算出级别时）和 `ResponseComplete`；长连接
//!   （watch、exec / attach / port-forward、`logs -f`）在开始回答时多一个 `ResponseStarted`，结束时
//!   `ResponseComplete`；处理请求时出了 panic 记 `Panic`。
//! - **事件**：`auditID`（每个请求一个 UUID，也写在 `Audit-Id` 响应头里——这里只在事件里）、`requestURI`、
//!   `verb`、`user`（认证出来的身份；`--as` 时原来的身份在 `user`，伪装的在 `impersonatedUser`，和 k8s 一样）、
//!   `sourceIPs`、`userAgent`、`objectRef`、`responseStatus`（`code`，失败时有 `status`、`reason`、`message`）、
//!   `Request` 以上带 `requestObject`、`RequestResponse` 带 `responseObject`（都只在是 JSON 时）、时间戳到微秒、
//!   注解 `authorization.k8s.io/decision`（allow / forbid）和 `authorization.k8s.io/reason`。
//!   认证失败的请求没有 user（和 k8s 一样只有 401 的状态）。
//! - **后端**：一行一个 JSON 事件，追加写入文件（`-` 是标准输出）；`maxsize`（MB）到了就把当前文件
//!   改名成 `名字-时间戳.扩展名` 再开新的，只留 `maxbackup` 个旧文件。
//! - 不做：webhook 后端、批量和截断（`--audit-log-batch-*`、`--audit-log-truncate-*`）、`audit-id` 响应头、
//!   每个副本只记自己处理的请求（高可用时跟随者转给主副本的请求在主副本上记）。
use crate::json::{self, Json, Obj};
use std::cell::RefCell;
use std::io::Write;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    None,
    Metadata,
    Request,
    RequestResponse,
}

impl Level {
    fn parse(s: &str) -> Result<Level, String> {
        Ok(match s {
            "None" => Level::None,
            "Metadata" => Level::Metadata,
            "Request" => Level::Request,
            "RequestResponse" => Level::RequestResponse,
            o => return Err(format!("unknown audit level {o:?}")),
        })
    }
    fn name(self) -> &'static str {
        match self {
            Level::None => "None",
            Level::Metadata => "Metadata",
            Level::Request => "Request",
            Level::RequestResponse => "RequestResponse",
        }
    }
}

#[derive(Debug, Clone, Default)]
struct GroupRes {
    group: String,
    resources: Vec<String>,
    names: Vec<String>,
}

#[derive(Debug, Clone)]
struct Rule {
    level: Level,
    users: Vec<String>,
    groups: Vec<String>,
    verbs: Vec<String>,
    namespaces: Vec<String>,
    resources: Vec<GroupRes>,
    urls: Vec<String>,
    omit: Vec<String>,
    omit_managed: Option<bool>,
}

#[derive(Debug, Clone, Default)]
pub struct Policy {
    rules: Vec<Rule>,
    omit: Vec<String>,
    omit_managed: bool,
}

fn strs(j: Option<&Json>) -> Vec<String> {
    j.and_then(Json::arr)
        .unwrap_or_default()
        .iter()
        .filter_map(|x| x.str().map(String::from))
        .collect()
}

const STAGES: &[&str] = &[
    "RequestReceived",
    "ResponseStarted",
    "ResponseComplete",
    "Panic",
];

impl Policy {
    pub fn parse(src: &str) -> Result<Policy, String> {
        let j = crate::yaml::parse(src)?;
        if j.get("kind").and_then(Json::str) != Some("Policy") {
            return Err("audit policy: kind must be Policy".into());
        }
        if let Some(av) = j.get("apiVersion").and_then(Json::str) {
            if !av.starts_with("audit.k8s.io/") {
                return Err(format!("audit policy: unsupported apiVersion {av:?}"));
            }
        }
        let omit = strs(j.get("omitStages"));
        for s in &omit {
            if !STAGES.contains(&s.as_str()) {
                return Err(format!("audit policy: unknown stage {s:?}"));
            }
        }
        let mut rules = Vec::new();
        for (i, r) in j
            .get("rules")
            .and_then(Json::arr)
            .unwrap_or_default()
            .iter()
            .enumerate()
        {
            let level = Level::parse(
                r.get("level")
                    .and_then(Json::str)
                    .ok_or(format!("audit policy: rules[{i}].level is required"))?,
            )
            .map_err(|e| format!("audit policy: rules[{i}]: {e}"))?;
            let resources: Vec<GroupRes> = r
                .get("resources")
                .and_then(Json::arr)
                .unwrap_or_default()
                .iter()
                .map(|g| GroupRes {
                    group: g.get("group").and_then(Json::str).unwrap_or("").into(),
                    resources: strs(g.get("resources")),
                    names: strs(g.get("resourceNames")),
                })
                .collect();
            let urls = strs(r.get("nonResourceURLs"));
            if !urls.is_empty() && (!resources.is_empty() || r.get("namespaces").is_some()) {
                return Err(format!("audit policy: rules[{i}]: rules cannot apply to both regular resources and non-resource URLs"));
            }
            let omit_r = strs(r.get("omitStages"));
            for s in &omit_r {
                if !STAGES.contains(&s.as_str()) {
                    return Err(format!("audit policy: rules[{i}]: unknown stage {s:?}"));
                }
            }
            rules.push(Rule {
                level,
                users: strs(r.get("users")),
                groups: strs(r.get("userGroups")),
                verbs: strs(r.get("verbs")),
                namespaces: strs(r.get("namespaces")),
                resources,
                urls,
                omit: omit_r,
                omit_managed: r.get("omitManagedFields").and_then(Json::bool),
            });
        }
        Ok(Policy {
            rules,
            omit,
            omit_managed: j
                .get("omitManagedFields")
                .and_then(Json::bool)
                .unwrap_or(false),
        })
    }

    /// (级别, 不记的阶段, 去掉 managedFields)
    fn eval(&self, r: &Info) -> (Level, Vec<String>, bool) {
        for rule in &self.rules {
            if rule.matches(r) {
                let mut omit = self.omit.clone();
                omit.extend(rule.omit.iter().cloned());
                return (
                    rule.level,
                    omit,
                    rule.omit_managed.unwrap_or(self.omit_managed),
                );
            }
        }
        (Level::None, vec![], false)
    }
}

fn wild(pat: &str, x: &str) -> bool {
    pat == "*" || pat == x
}

impl Rule {
    fn matches(&self, r: &Info) -> bool {
        if !self.users.is_empty() && !self.users.iter().any(|u| *u == r.user) {
            return false;
        }
        if !self.groups.is_empty() && !self.groups.iter().any(|g| r.groups.contains(g)) {
            return false;
        }
        if !self.verbs.is_empty() && !self.verbs.iter().any(|v| *v == r.verb) {
            return false;
        }
        match &r.object {
            None => {
                // 非资源的 URL
                if !self.resources.is_empty() || !self.namespaces.is_empty() {
                    return false;
                }
                if self.urls.is_empty() {
                    return true;
                }
                self.urls.iter().any(|u| match u.strip_suffix('*') {
                    Some(p) => r.path.starts_with(p),
                    None => *u == r.path,
                })
            }
            Some(o) => {
                if !self.urls.is_empty() {
                    return false;
                }
                if !self.namespaces.is_empty() && !self.namespaces.iter().any(|n| *n == o.ns) {
                    return false;
                }
                if self.resources.is_empty() {
                    return true;
                }
                let full = if o.sub.is_empty() {
                    o.resource.clone()
                } else {
                    format!("{}/{}", o.resource, o.sub)
                };
                self.resources.iter().any(|g| {
                    if g.group != "*" && g.group != o.group {
                        return false;
                    }
                    let res_ok = g.resources.is_empty()
                        || g.resources.iter().any(|p| {
                            if p == "*" || *p == full {
                                return true;
                            }
                            if let Some(sub) = p.strip_prefix("*/") {
                                return sub == o.sub;
                            }
                            if let Some(res) = p.strip_suffix("/*") {
                                return res == o.resource && !o.sub.is_empty();
                            }
                            false
                        });
                    let name_ok = g.names.is_empty() || g.names.iter().any(|n| wild(n, &o.name));
                    res_ok && name_ok
                })
            }
        }
    }
}

// ------------------------------------------------------------------ 请求的上下文

#[derive(Debug, Clone, Default)]
struct ObjRef {
    resource: String,
    sub: String,
    group: String,
    version: String,
    ns: String,
    name: String,
}

#[derive(Debug, Clone, Default)]
struct Info {
    id: String,
    uri: String,
    path: String,
    method: String,
    verb: String,
    user: String,
    groups: Vec<String>,
    authenticated: bool,
    impersonated: Option<(String, Vec<String>)>,
    source: String,
    agent: String,
    object: Option<ObjRef>,
    received: (u64, u32),
    request_body: String,
    decision: Option<(bool, String)>,
    /// 准入时加的注解（ValidatingAdmissionPolicy 的 auditAnnotations 和 Audit 动作，见 `vap.rs`）
    extra: Vec<(String, String)>,
    /// 算出来的级别（认证之后）
    level: Option<(Level, Vec<String>, bool)>,
    started: bool,
    code: u16,
    response_body: String,
}

struct Backend {
    path: String,
    max_bytes: u64,
    max_backup: usize,
    file: Option<std::fs::File>,
    size: u64,
}

static POLICY: Mutex<Option<(Policy, Backend)>> = Mutex::new(None);

thread_local! {
    static CUR: RefCell<Option<Info>> = const { RefCell::new(None) };
}

/// `akd --audit-policy-file` / `--audit-log-path`
pub fn configure(policy: Policy, path: &str, max_mb: u64, max_backup: usize) -> Result<(), String> {
    let mut b = Backend {
        path: path.into(),
        max_bytes: max_mb * 1024 * 1024,
        max_backup,
        file: None,
        size: 0,
    };
    b.open()?;
    *POLICY.lock().unwrap() = Some((policy, b));
    Ok(())
}

pub fn enabled() -> bool {
    POLICY.lock().unwrap().is_some()
}

impl Backend {
    fn open(&mut self) -> Result<(), String> {
        if self.path == "-" {
            return Ok(());
        }
        let f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .map_err(|e| format!("open audit log {}: {e}", self.path))?;
        self.size = f.metadata().map(|m| m.len()).unwrap_or(0);
        self.file = Some(f);
        Ok(())
    }

    fn write(&mut self, line: &str) {
        if self.path == "-" {
            println!("{line}");
            return;
        }
        if self.max_bytes > 0 && self.size + line.len() as u64 + 1 > self.max_bytes && self.size > 0
        {
            self.rotate();
        }
        if let Some(f) = self.file.as_mut() {
            if writeln!(f, "{line}").is_ok() {
                self.size += line.len() as u64 + 1;
            }
        }
    }

    /// 改名成 `名字-时间戳.扩展名`，只留 max_backup 个
    fn rotate(&mut self) {
        self.file = None;
        let p = std::path::Path::new(&self.path);
        let stem = p
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let ext = p
            .extension()
            .map(|s| format!(".{}", s.to_string_lossy()))
            .unwrap_or_default();
        let dir = p.parent().unwrap_or(std::path::Path::new("."));
        let (secs, micros) = now();
        let ts = crate::k8s::rfc3339(secs)
            .replace(':', "-")
            .trim_end_matches('Z')
            .to_string();
        let backup = dir.join(format!("{stem}-{ts}.{micros:06}{ext}"));
        let _ = std::fs::rename(&self.path, &backup);
        if self.max_backup > 0 {
            let prefix = format!("{stem}-");
            let mut old: Vec<std::path::PathBuf> = std::fs::read_dir(dir)
                .map(|r| {
                    r.filter_map(|e| e.ok())
                        .map(|e| e.path())
                        .filter(|x| {
                            x.file_name().is_some_and(|n| {
                                let n = n.to_string_lossy();
                                n.starts_with(&prefix) && n.ends_with(&ext)
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            old.sort();
            while old.len() > self.max_backup {
                let _ = std::fs::remove_file(old.remove(0));
            }
        }
        let _ = self.open();
    }
}

fn now() -> (u64, u32) {
    let d = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    (d.as_secs(), d.subsec_micros())
}

fn micro_ts(t: (u64, u32)) -> String {
    let s = crate::k8s::rfc3339(t.0);
    format!("{}.{:06}Z", s.trim_end_matches('Z'), t.1)
}

/// 请求读进来以后：记下请求本身（还不知道是谁）
pub fn begin(req: &crate::api::Req, source: Option<std::net::IpAddr>) {
    if !enabled() {
        return;
    }
    let uri = if req.target.is_empty() {
        req.path.clone()
    } else {
        req.target.clone()
    };
    let info = Info {
        id: crate::uid::new(),
        uri,
        path: req.path.clone(),
        method: req.method.clone(),
        verb: req.method.to_ascii_lowercase(),
        source: source.map(|s| s.to_string()).unwrap_or_default(),
        agent: req.header("user-agent").unwrap_or("").to_string(),
        received: now(),
        // kubectl 的 typed 命令发 protobuf：转成 JSON 再记
        request_body: if req.ctype.contains("protobuf") {
            match crate::pb::to_json(&req.raw) {
                Some(Ok(j)) => j,
                _ => String::new(),
            }
        } else {
            req.body.clone()
        },
        code: 200,
        ..Default::default()
    };
    CUR.with(|c| *c.borrow_mut() = Some(info));
}

fn split_resource(r: &str) -> (String, String) {
    match r.split_once('/') {
        Some((a, b)) => (a.into(), b.into()),
        None => (r.into(), String::new()),
    }
}

/// apiVersion 里的版本：从路径取（`/api/v1/…` 是 v1，`/apis/g/v/…` 是 v）
fn version_of(path: &str) -> String {
    let segs: Vec<&str> = path.trim_matches('/').split('/').collect();
    match segs.as_slice() {
        ["api", v, ..] => v.to_string(),
        ["apis", _, v, ..] => v.to_string(),
        _ => String::new(),
    }
}

/// 认证之后：记下身份和请求的对象，按策略算出级别，记 RequestReceived
pub fn authenticated(
    user: &crate::auth::User,
    original: Option<&crate::auth::User>,
    attr: Option<&crate::auth::Attr>,
) {
    if !enabled() {
        return;
    }
    CUR.with(|c| {
        let mut b = c.borrow_mut();
        let Some(i) = b.as_mut() else { return };
        match original {
            Some(o) => {
                i.user = o.name.clone();
                i.groups = o.groups.clone();
                i.impersonated = Some((user.name.clone(), user.groups.clone()));
            }
            None => {
                i.user = user.name.clone();
                i.groups = user.groups.clone();
            }
        }
        i.authenticated = true;
        if let Some(a) = attr {
            i.verb = a.verb.clone();
            let is_resource = i.path.starts_with("/api/") || i.path.starts_with("/apis/");
            if is_resource && !a.resource.is_empty() {
                let (resource, sub) = split_resource(&a.resource);
                i.object = Some(ObjRef {
                    resource,
                    sub,
                    group: a.group.clone(),
                    version: version_of(&i.path),
                    ns: a.ns.clone().unwrap_or_default(),
                    // create 的路径里没有名字：用请求体里的（和 k8s 一样）
                    name: a.name.clone().unwrap_or_else(|| {
                        Json::parse(&i.request_body)
                            .ok()
                            .and_then(|b| {
                                b.at(&["metadata", "name"])
                                    .and_then(Json::str)
                                    .map(String::from)
                            })
                            .unwrap_or_default()
                    }),
                });
            }
        } else {
            i.verb = i.method.to_ascii_lowercase();
        }
    });
    let level = eval_current();
    CUR.with(|c| {
        if let Some(i) = c.borrow_mut().as_mut() {
            i.level = Some(level.clone());
        }
    });
    emit("RequestReceived");
}

fn eval_current() -> (Level, Vec<String>, bool) {
    let info = CUR.with(|c| c.borrow().clone());
    let Some(i) = info else {
        return (Level::None, vec![], false);
    };
    let g = POLICY.lock().unwrap();
    match g.as_ref() {
        Some((p, _)) => p.eval(&i),
        None => (Level::None, vec![], false),
    }
}

/// 给这次请求的审计事件加一条注解（同一个键只留第一次的）
pub fn annotate(key: &str, value: &str) {
    CUR.with(|c| {
        if let Some(i) = c.borrow_mut().as_mut() {
            if !i.extra.iter().any(|(k, _)| k == key) {
                i.extra.push((key.to_string(), value.to_string()));
            }
        }
    });
}

/// RBAC 的结果
pub fn decision(allowed: bool, reason: &str) {
    CUR.with(|c| {
        if let Some(i) = c.borrow_mut().as_mut() {
            i.decision = Some((allowed, reason.to_string()));
        }
    });
}

/// 写回答的时候（`api::write_resp`）记下状态码和回答体
pub fn response(code: u16, body: &str) {
    CUR.with(|c| {
        if let Some(i) = c.borrow_mut().as_mut() {
            i.code = code;
            i.response_body = body.to_string();
        }
    });
}

/// 长连接开始回答（watch、exec……）：记 ResponseStarted
pub fn started(code: u16) {
    let go = CUR.with(|c| {
        let mut b = c.borrow_mut();
        match b.as_mut() {
            Some(i) if !i.started => {
                i.started = true;
                i.code = code;
                true
            }
            _ => false,
        }
    });
    if go {
        emit("ResponseStarted");
    }
}

/// 请求处理完：记 ResponseComplete（或 Panic），清掉上下文
pub fn end(panicked: bool) {
    if !enabled() {
        return;
    }
    let need_level = CUR.with(|c| c.borrow().as_ref().is_some_and(|i| i.level.is_none()));
    if need_level {
        // 没走到认证（401 或者不要认证的路径）：按没有身份算
        let l = eval_current();
        CUR.with(|c| {
            if let Some(i) = c.borrow_mut().as_mut() {
                i.level = Some(l);
            }
        });
    }
    emit(if panicked {
        "Panic"
    } else {
        "ResponseComplete"
    });
    CUR.with(|c| *c.borrow_mut() = None);
}

fn strip_managed(j: &mut Json) {
    if let Some(m) = j.get_mut("metadata") {
        m.remove("managedFields");
    }
    if let Some(Json::Arr(items)) = j.get_mut("items") {
        for it in items {
            strip_managed(it);
        }
    }
}

fn emit(stage: &str) {
    let info = CUR.with(|c| c.borrow().clone());
    let Some(i) = info else { return };
    let Some((level, omit, omit_managed)) = i.level.clone() else {
        return;
    };
    if level == Level::None || omit.iter().any(|s| s == stage) {
        return;
    }
    let mut o = Obj::new()
        .s("kind", "Event")
        .s("apiVersion", "audit.k8s.io/v1")
        .s("level", level.name())
        .s("auditID", &i.id)
        .s("stage", stage)
        .s("requestURI", &i.uri)
        .s("verb", &i.verb);
    let user = if i.authenticated {
        Obj::new()
            .s("username", &i.user)
            .raw("groups", &json::str_arr(&i.groups))
            .finish()
    } else {
        "{}".into()
    };
    o = o.raw("user", &user);
    if let Some((n, g)) = &i.impersonated {
        o = o.raw(
            "impersonatedUser",
            &Obj::new()
                .s("username", n)
                .raw("groups", &json::str_arr(g))
                .finish(),
        );
    }
    let ips: Vec<String> = if i.source.is_empty() {
        vec![]
    } else {
        vec![i.source.clone()]
    };
    o = o.raw("sourceIPs", &json::str_arr(&ips));
    if !i.agent.is_empty() {
        o = o.s("userAgent", &i.agent);
    }
    if let Some(r) = &i.object {
        let mut ro = Obj::new().s("resource", &r.resource);
        if !r.ns.is_empty() {
            ro = ro.s("namespace", &r.ns);
        }
        if !r.name.is_empty() {
            ro = ro.s("name", &r.name);
        }
        if !r.group.is_empty() {
            ro = ro.s("apiGroup", &r.group);
        }
        if !r.version.is_empty() {
            ro = ro.s("apiVersion", &r.version);
        }
        if !r.sub.is_empty() {
            ro = ro.s("subresource", &r.sub);
        }
        o = o.raw("objectRef", &ro.finish());
    }
    if stage != "RequestReceived" {
        let mut rs = Obj::new().raw("metadata", "{}");
        if i.code >= 400 {
            rs = rs.s("status", "Failure");
            if let Ok(b) = Json::parse(&i.response_body) {
                if let Some(r) = b.get("reason").and_then(Json::str) {
                    rs = rs.s("reason", r);
                }
                if let Some(m) = b.get("message").and_then(Json::str) {
                    rs = rs.s("message", m);
                }
            }
        }
        o = o.raw("responseStatus", &rs.n("code", i.code).finish());
    }
    if level >= Level::Request && !i.request_body.is_empty() {
        if let Ok(mut b) = Json::parse(&i.request_body) {
            if omit_managed {
                strip_managed(&mut b);
            }
            o = o.raw("requestObject", &b.to_string());
        }
    }
    if level == Level::RequestResponse
        && matches!(stage, "ResponseComplete" | "Panic")
        && !i.response_body.is_empty()
    {
        if let Ok(mut b) = Json::parse(&i.response_body) {
            if omit_managed {
                strip_managed(&mut b);
            }
            o = o.raw("responseObject", &b.to_string());
        }
    }
    let stage_ts = if stage == "RequestReceived" {
        i.received
    } else {
        now()
    };
    o = o
        .s("requestReceivedTimestamp", &micro_ts(i.received))
        .s("stageTimestamp", &micro_ts(stage_ts));
    if i.decision.is_some() || !i.extra.is_empty() {
        let mut a = Obj::new();
        if let Some((allowed, reason)) = &i.decision {
            a = a.s(
                "authorization.k8s.io/decision",
                if *allowed { "allow" } else { "forbid" },
            );
            if !reason.is_empty() {
                a = a.s("authorization.k8s.io/reason", reason);
            }
        }
        for (k, v) in &i.extra {
            a = a.s(k, v);
        }
        o = o.raw("annotations", &a.finish());
    }
    let line = o.finish();
    if let Some((_, b)) = POLICY.lock().unwrap().as_mut() {
        b.write(&line);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(user: &str, verb: &str, res: &str, ns: &str) -> Info {
        let (resource, sub) = split_resource(res);
        Info {
            user: user.into(),
            groups: vec!["system:authenticated".into()],
            verb: verb.into(),
            object: Some(ObjRef {
                resource,
                sub,
                ns: ns.into(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn log_rotates_and_keeps_backups() {
        let dir = std::env::temp_dir().join(format!("ak-audit-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("audit.log");
        let mut b = Backend {
            path: path.to_string_lossy().into_owned(),
            max_bytes: 100,
            max_backup: 2,
            file: None,
            size: 0,
        };
        b.open().unwrap();
        for i in 0..10 {
            b.write(&format!("{{\"n\":{i},\"pad\":\"{}\"}}", "x".repeat(40)));
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        let names: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        // 当前文件 + 最多 2 个旧文件
        assert_eq!(names.len(), 3, "{names:?}");
        assert!(names
            .iter()
            .all(|n| n.starts_with("audit") && n.ends_with(".log")));
        let cur = std::fs::read_to_string(&path).unwrap();
        assert!(cur.contains("\"n\":9"), "{cur}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn policy_rules_match_in_order() {
        let p = Policy::parse(
            r#"
apiVersion: audit.k8s.io/v1
kind: Policy
omitStages: [RequestReceived]
rules:
- level: None
  users: [system:kube-proxy]
- level: RequestResponse
  resources:
  - group: ""
    resources: [configmaps]
- level: Metadata
  resources:
  - group: ""
    resources: ["*/status", "pods/log"]
- level: Request
  verbs: [create, update, patch]
  namespaces: [prod]
- level: None
  nonResourceURLs: ["/healthz*", /version]
- level: Metadata
"#,
        )
        .unwrap();
        let l = |i: &Info| p.eval(i).0;
        assert_eq!(
            l(&info("system:kube-proxy", "get", "pods", "a")),
            Level::None
        );
        assert_eq!(
            l(&info("bob", "get", "configmaps", "a")),
            Level::RequestResponse
        );
        assert_eq!(l(&info("bob", "get", "pods/log", "a")), Level::Metadata);
        assert_eq!(
            l(&info("bob", "patch", "deployments/status", "a")),
            Level::Metadata
        );
        assert_eq!(l(&info("bob", "create", "secrets", "prod")), Level::Request);
        assert_eq!(l(&info("bob", "create", "secrets", "dev")), Level::Metadata);
        let mut h = info("bob", "get", "", "");
        h.object = None;
        h.path = "/healthz/ready".into();
        assert_eq!(l(&h), Level::None);
        h.path = "/openapi/v3".into();
        assert_eq!(l(&h), Level::Metadata);
        assert_eq!(p.eval(&h).1, vec!["RequestReceived".to_string()]);
        assert!(Policy::parse("kind: Policy\nrules:\n- level: Loud\n").is_err());
        assert!(Policy::parse("kind: Nope\n").is_err());
    }
}
