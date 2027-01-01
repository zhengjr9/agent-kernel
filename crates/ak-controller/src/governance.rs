//! Agent 的治理：Pod 的 `spec.agent`（预算、要人工批准的工具、检查点、记忆作用域、字符串上限）、
//! 人工批准流程、审计记录、Hook 签名，以及跑在控制面上的 Hook 点（`admission`、`schedule`）。
//!
//! ## 人工批准
//! 节点上的 Hook 判定“要批准”（栈顶是 `approval…` 字符串），或者 Pod 的 `spec.agent.approval`
//! 列了这个工具时，节点发 `APPROVE`，任务停在这个工具调用上等。控制面建一条 [`Approval`]
//! （持久化、随高可用复制），用户用 `POST /approvals/<id>/approve`（或 `deny`）、`akctl approval approve`、
//! `kubectl create --raw /approvals/<id>/approve -f -` 决定；超时（`approvalTimeoutSeconds`，默认 600 秒）
//! 算拒绝。决定发回节点，任务接着跑或者这次调用失败（程序能用 `try` 接住）。
//! 同一个任务同一个调用编号（检查点恢复后重放）的请求只建一条。
//!
//! ## 审计
//! Hook 的拒绝和要批准、批准的决定、预算用完、控制面 Hook 的拒绝、Hook 的注册和卸载都记一条
//! [`AuditRec`]（持久化、复制，最多保留 [`MAX_AUDIT`] 条），`GET /audit` / `akctl audit` 查看。
//!
//! ## Hook 签名
//! `akd --hook-keys 文件`：一行一个 `名字 hmac-sha256 十六进制密钥` 或 `名字 ed25519 十六进制公钥`。
//! 注册 Hook 时带 `sig=名字:十六进制签名`，签名覆盖 [`signed_message`]；`--require-signed-hooks`
//! 时没签名或签名不对的 Hook 不收（也就不会下发到节点）。
//!
//! **身份**：签名也可以覆盖注册者的身份（[`signed_message_v2`]，`ak-hook-v2`，多了认证出来的用户名），这样的
//! 签名只对那个用户的注册有效；密钥行后面写 `identity` 的密钥只收这种签名。
//! **轮换和吊销**：akd 每 2 秒看一眼 `--hook-keys` 文件，改了就重新读（读不了、格式不对时留着原来的密钥，
//! 记一条 `hook-keys` 事件）。新加的密钥马上能用；删掉的密钥不能再签新的 Hook（已经装上的照旧）；
//! 行后面写 `revoked` 的密钥是**吊销**：它签的新 Hook 不收，已经装上的、用它签的 Hook 马上卸载（节点上也卸），
//! 每个记一条 `hook.revoked` 审计。
use crate::json::{self, Json, Obj};
use crate::state::{unix_now, HookReg, ObjRef, State, Task};
use ak_vm::{Host, Tool, Value};

// ------------------------------------------------------------------ spec.agent

/// `spec.agent.memory`
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MemOpts {
    /// 默认作用域换成命名空间里共享的这个名字
    pub scope: Option<String>,
    /// 还能用 `@名字/键` 访问的共享作用域
    pub shared: Vec<String>,
    pub max_keys: Option<u64>,
    pub max_bytes: Option<u64>,
}

/// Pod 的 `spec.agent`
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AgentOpts {
    pub checkpoint: bool,
    pub max_string: Option<u64>,
    pub memory: MemOpts,
    /// 工具 → 最多调用次数（`*` 是全部工具加起来）
    pub budgets: Vec<(String, u64)>,
    /// 调用前要人工批准的工具（`*` 是全部）
    pub approval: Vec<String>,
    pub approval_timeout: Option<u64>,
}

impl AgentOpts {
    pub fn is_default(&self) -> bool {
        *self == AgentOpts::default()
    }
}

fn valid_scope_name(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 63
        && n.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
}

pub fn parse_agent(spec: &Json) -> Result<AgentOpts, String> {
    let Some(a) = spec.get("agent") else {
        return Ok(AgentOpts::default());
    };
    let Json::Obj(fields) = a else {
        return Err("spec.agent must be an object".into());
    };
    for (k, _) in fields {
        if ![
            "checkpoint",
            "maxString",
            "memory",
            "budgets",
            "approval",
            "approvalTimeoutSeconds",
        ]
        .contains(&k.as_str())
        {
            return Err(format!("spec.agent.{k}: unknown field"));
        }
    }
    let mut o = AgentOpts {
        checkpoint: a.get("checkpoint").and_then(Json::bool).unwrap_or(false),
        max_string: a.get("maxString").and_then(Json::u64),
        approval_timeout: a.get("approvalTimeoutSeconds").and_then(Json::u64),
        ..AgentOpts::default()
    };
    if let Some(n) = o.max_string {
        if n == 0 || n as usize > ak_vm::MAX_STR_CEILING {
            return Err(format!(
                "spec.agent.maxString: must be between 1 and {}",
                ak_vm::MAX_STR_CEILING
            ));
        }
    }
    if let Some(m) = a.get("memory") {
        o.memory.scope = m.get("scope").and_then(Json::str).map(String::from);
        o.memory.shared = m
            .get("shared")
            .and_then(Json::arr)
            .map(|v| v.iter().filter_map(|x| x.str().map(String::from)).collect())
            .unwrap_or_default();
        o.memory.max_keys = m.get("maxKeys").and_then(Json::u64);
        o.memory.max_bytes = m.get("maxBytes").and_then(Json::u64);
        for n in o.memory.scope.iter().chain(&o.memory.shared) {
            if !valid_scope_name(n) {
                return Err(format!("spec.agent.memory: invalid scope name {n:?}"));
            }
        }
        if o.memory
            .max_keys
            .is_some_and(|k| k > crate::memory::CEILING_KEYS)
            || o.memory
                .max_bytes
                .is_some_and(|b| b > crate::memory::CEILING_BYTES)
        {
            return Err(format!(
                "spec.agent.memory: at most {} keys and {} bytes",
                crate::memory::CEILING_KEYS,
                crate::memory::CEILING_BYTES
            ));
        }
    }
    if let Some(Json::Obj(b)) = a.get("budgets") {
        for (k, v) in b {
            if k != "*" && Tool::from_word(k).is_none() {
                return Err(format!("spec.agent.budgets: unknown tool {k:?}"));
            }
            let n = v
                .u64()
                .ok_or_else(|| format!("spec.agent.budgets.{k}: must be a number"))?;
            o.budgets.push((k.clone(), n));
        }
    }
    if let Some(v) = a.get("approval").and_then(Json::arr) {
        for x in v {
            let t = x.str().ok_or("spec.agent.approval: tool names")?;
            if t != "*" && Tool::from_word(t).is_none() {
                return Err(format!("spec.agent.approval: unknown tool {t:?}"));
            }
            o.approval.push(t.to_string());
        }
    }
    Ok(o)
}

/// 原生接口 `POST /tasks` 的查询参数：`checkpoint=1`、`kvscope=名字`、`kvshared=a,b`、
/// `budget=ask=3,http=5`、`approve=http,api`、`approve_timeout=秒`、`maxstr=字节`
pub fn agent_from_query(
    q: &std::collections::HashMap<String, String>,
) -> Result<AgentOpts, String> {
    let mut a = Obj::new();
    if q.get("checkpoint").is_some_and(|v| v == "1" || v == "true") {
        a = a.b("checkpoint", true);
    }
    if let Some(n) = q.get("maxstr") {
        a = a.raw(
            "maxString",
            &n.parse::<u64>()
                .map_err(|_| "maxstr: a number")?
                .to_string(),
        );
    }
    let mut mem = Obj::new();
    if let Some(sc) = q.get("kvscope").filter(|x| !x.is_empty()) {
        mem = mem.s("scope", sc);
    }
    if let Some(sh) = q.get("kvshared").filter(|x| !x.is_empty()) {
        let v: Vec<String> = sh.split(',').map(String::from).collect();
        mem = mem.raw("shared", &json::str_arr(&v));
    }
    a = a.raw("memory", &mem.finish());
    if let Some(b) = q.get("budget").filter(|x| !x.is_empty()) {
        let mut o = Obj::new();
        for kv in b.split(',') {
            let (k, v) = kv.split_once('=').ok_or("budget: tool=max,...")?;
            o = o.raw(
                k,
                &v.parse::<u64>()
                    .map_err(|_| "budget: tool=max,...")?
                    .to_string(),
            );
        }
        a = a.raw("budgets", &o.finish());
    }
    if let Some(ap) = q.get("approve").filter(|x| !x.is_empty()) {
        let v: Vec<String> = ap.split(',').map(String::from).collect();
        a = a.raw("approval", &json::str_arr(&v));
    }
    if let Some(n) = q.get("approve_timeout") {
        a = a.raw(
            "approvalTimeoutSeconds",
            &n.parse::<u64>()
                .map_err(|_| "approve_timeout: a number")?
                .to_string(),
        );
    }
    let spec = Json::parse(&format!("{{\"agent\":{}}}", a.finish())).map_err(|e| e.to_string())?;
    parse_agent(&spec)
}

pub fn agent_json(o: &AgentOpts) -> String {
    let mut b = Obj::new();
    for (k, v) in &o.budgets {
        b = b.n(k, *v);
    }
    let mut mem = Obj::new()
        .opt_s("scope", o.memory.scope.as_deref())
        .raw("shared", &json::str_arr(&o.memory.shared));
    if let Some(k) = o.memory.max_keys {
        mem = mem.n("maxKeys", k);
    }
    if let Some(k) = o.memory.max_bytes {
        mem = mem.n("maxBytes", k);
    }
    let mut out = Obj::new()
        .b("checkpoint", o.checkpoint)
        .raw("memory", &mem.finish())
        .raw("budgets", &b.finish())
        .raw("approval", &json::str_arr(&o.approval));
    if let Some(n) = o.max_string {
        out = out.n("maxString", n);
    }
    if let Some(n) = o.approval_timeout {
        out = out.n("approvalTimeoutSeconds", n);
    }
    out.finish()
}

/// RUN 里的治理字段
pub fn run_fields(t: &Task, mut line: ak_proto::Line) -> ak_proto::Line {
    let a = &t.spec.agent;
    if let Some(n) = a.max_string {
        line = line.num("maxstr", n);
    }
    if !a.budgets.is_empty() {
        let b: Vec<String> = a.budgets.iter().map(|(k, v)| format!("{k}={v}")).collect();
        line = line.text("budget", &b.join(","));
    }
    if !a.approval.is_empty() {
        line = line.text("approve", &a.approval.join(","));
    }
    if let Some(n) = a.approval_timeout {
        line = line.num("approve_timeout", n);
    }
    line
}

// ------------------------------------------------------------------ 审计

pub const MAX_AUDIT: usize = 5000;

#[derive(Debug, Clone, PartialEq)]
pub struct AuditRec {
    pub id: u64,
    pub ts: u64,
    /// hook.deny / hook.approval / budget / approval.approved / approval.denied / approval.expired /
    /// admission.deny / hook.add / hook.remove / hook.revoked
    pub kind: String,
    /// 做决定的人或注册 Hook 的人
    pub user: String,
    pub hook: u64,
    pub pod: String,
    pub node: String,
    pub tool: String,
    pub detail: String,
}

#[allow(clippy::too_many_arguments)]
pub fn audit(
    s: &mut State,
    kind: &str,
    user: &str,
    hook: u64,
    pod: &str,
    node: &str,
    tool: &str,
    detail: &str,
) {
    s.next_audit += 1;
    let id = s.next_audit;
    s.audit.insert(
        id,
        AuditRec {
            id,
            ts: unix_now(),
            kind: kind.into(),
            user: user.into(),
            hook,
            pod: pod.into(),
            node: node.into(),
            tool: tool.into(),
            detail: detail.chars().take(2000).collect(),
        },
    );
    while s.audit.len() > MAX_AUDIT {
        s.audit.pop_first();
    }
}

pub fn audit_json(_: &u64, a: &AuditRec) -> String {
    Obj::new()
        .n("id", a.id)
        .n("ts", a.ts)
        .s("kind", &a.kind)
        .s("user", &a.user)
        .n("hook", a.hook)
        .s("pod", &a.pod)
        .s("node", &a.node)
        .s("tool", &a.tool)
        .s("detail", &a.detail)
        .finish()
}

pub fn restore_audit(s: &mut State, j: &Json) -> Result<(), String> {
    let g = |k: &str| j.get(k).and_then(Json::str).unwrap_or("").to_string();
    let n = |k: &str| j.get(k).and_then(Json::u64).unwrap_or(0);
    let id = n("id");
    s.audit.insert(
        id,
        AuditRec {
            id,
            ts: n("ts"),
            kind: g("kind"),
            user: g("user"),
            hook: n("hook"),
            pod: g("pod"),
            node: g("node"),
            tool: g("tool"),
            detail: g("detail"),
        },
    );
    s.next_audit = s.next_audit.max(id);
    Ok(())
}

fn pod_name(s: &State, task: u64) -> String {
    s.tasks
        .get(&task)
        .map(|t| format!("{}/{}", t.meta.namespace, t.meta.name))
        .unwrap_or_else(|| format!("task-{task}"))
}

/// 节点发来的 AUDIT（Hook 的拒绝和要批准、预算用完）
pub fn on_audit(s: &mut State, node: &str, m: &ak_proto::Msg) {
    let task = m.get_u64("task").unwrap_or(0);
    let pod = if task > 0 {
        pod_name(s, task)
    } else {
        String::new()
    };
    let kind = m.get("kind").unwrap_or("hook").to_string();
    let user = m.get_text("user").unwrap_or_default();
    let hook = m.get_u64("hook").unwrap_or(0);
    let tool = m.get_text("tool").unwrap_or_default();
    let detail = m.get_text("detail").unwrap_or_default();
    audit(s, &kind, &user, hook, &pod, node, &tool, &detail);
}

// ------------------------------------------------------------------ 人工批准

#[derive(Debug, Clone, PartialEq)]
pub struct Approval {
    pub id: u64,
    pub task: u64,
    pub pod: String,
    pub ns: String,
    /// 任务现在在哪个节点上等（重新调度后换成新节点）
    pub node: String,
    pub seq: u64,
    pub tool: String,
    /// 全部参数（JSON 数组）
    pub args: String,
    /// 谁要求批准：`hook:<id>` 或 `policy`
    pub by: String,
    pub reason: String,
    /// pending / approved / denied / expired
    pub status: String,
    pub decided_by: String,
    pub note: String,
    pub created: u64,
    pub deadline: u64,
    pub decided: u64,
    /// 批准的几级（按顺序；每一级要这么多个不同的人批准）。没有策略时是一级、谁都行、一个人
    pub levels: Vec<Level>,
    /// 每个人的决定
    pub votes: Vec<Vote>,
    /// 现在在第几级（从 0 开始；全部批准以后等于级数）
    pub level: usize,
}

/// 批准的一级：名字、谁能批准（用户名、`group:组名` 或 `*`）、要几个人
#[derive(Debug, Clone, PartialEq)]
pub struct Level {
    pub name: String,
    pub approvers: Vec<String>,
    pub required: u32,
}

/// 一个人的决定
#[derive(Debug, Clone, PartialEq)]
pub struct Vote {
    pub level: usize,
    pub user: String,
    pub approve: bool,
    pub note: String,
    pub time: u64,
}

impl Level {
    pub fn default_level() -> Level {
        Level {
            name: "default".into(),
            approvers: vec!["*".into()],
            required: 1,
        }
    }
    /// 这个人能不能在这一级做决定
    pub fn allows(&self, user: &str, groups: &[String]) -> bool {
        self.approvers.iter().any(|a| {
            a == "*"
                || a == user
                || a.strip_prefix("group:")
                    .is_some_and(|g| groups.iter().any(|x| x == g))
        })
    }
}

fn level_json(l: &Level) -> String {
    Obj::new()
        .s("name", &l.name)
        .raw("approvers", &json::str_arr(&l.approvers))
        .n("required", l.required)
        .finish()
}

fn vote_json(v: &Vote) -> String {
    Obj::new()
        .n("level", v.level)
        .s("user", &v.user)
        .b("approve", v.approve)
        .s("note", &v.note)
        .n("time", v.time)
        .finish()
}

pub fn approval_json(_: &u64, a: &Approval) -> String {
    Obj::new()
        .n("id", a.id)
        .n("task", a.task)
        .s("namespace", &a.ns)
        .s("pod", &a.pod)
        .s("node", &a.node)
        .n("seq", a.seq)
        .s("tool", &a.tool)
        .raw(
            "args",
            if Json::parse(&a.args).is_ok() {
                &a.args
            } else {
                "[]"
            },
        )
        .s("by", &a.by)
        .s("reason", &a.reason)
        .s("status", &a.status)
        .s("decidedBy", &a.decided_by)
        .s("note", &a.note)
        .n("created", a.created)
        .n("deadline", a.deadline)
        .n("decided", a.decided)
        .raw("levels", &json::arr(a.levels.iter().map(level_json)))
        .raw("votes", &json::arr(a.votes.iter().map(vote_json)))
        .n("level", a.level)
        .finish()
}

pub fn restore_approval(s: &mut State, j: &Json) -> Result<(), String> {
    let g = |k: &str| j.get(k).and_then(Json::str).unwrap_or("").to_string();
    let n = |k: &str| j.get(k).and_then(Json::u64).unwrap_or(0);
    let id = n("id");
    s.approvals.insert(
        id,
        Approval {
            id,
            task: n("task"),
            pod: g("pod"),
            ns: g("namespace"),
            node: g("node"),
            seq: n("seq"),
            tool: g("tool"),
            args: j.get("args").map(|a| a.to_string()).unwrap_or("[]".into()),
            by: g("by"),
            reason: g("reason"),
            status: g("status"),
            decided_by: g("decidedBy"),
            note: g("note"),
            created: n("created"),
            deadline: n("deadline"),
            decided: n("decided"),
            levels: {
                let l: Vec<Level> = j
                    .get("levels")
                    .and_then(Json::arr)
                    .unwrap_or(&[])
                    .iter()
                    .map(|x| Level {
                        name: x.get("name").and_then(Json::str).unwrap_or("").into(),
                        approvers: x
                            .get("approvers")
                            .and_then(Json::arr)
                            .unwrap_or(&[])
                            .iter()
                            .filter_map(|a| a.str().map(String::from))
                            .collect(),
                        required: x.get("required").and_then(Json::u64).unwrap_or(1) as u32,
                    })
                    .collect();
                // 老的状态文件：一级、谁都行
                if l.is_empty() {
                    vec![Level::default_level()]
                } else {
                    l
                }
            },
            votes: j
                .get("votes")
                .and_then(Json::arr)
                .unwrap_or(&[])
                .iter()
                .map(|x| Vote {
                    level: x.get("level").and_then(Json::u64).unwrap_or(0) as usize,
                    user: x.get("user").and_then(Json::str).unwrap_or("").into(),
                    approve: x.get("approve").and_then(Json::bool).unwrap_or(false),
                    note: x.get("note").and_then(Json::str).unwrap_or("").into(),
                    time: x.get("time").and_then(Json::u64).unwrap_or(0),
                })
                .collect(),
            level: n("level") as usize,
        },
    );
    s.next_approval = s.next_approval.max(id);
    Ok(())
}

fn answer_for(a: &Approval) -> ak_proto::Line {
    let l = ak_proto::Line::new("ANSWER").num("task", a.task);
    match a.status.as_str() {
        "approved" => l.text("text", "approved"),
        "expired" => l.text(
            "error",
            &format!(
                "approval #{} timed out after {}s",
                a.id,
                a.deadline.saturating_sub(a.created)
            ),
        ),
        _ => {
            let mut why = format!("denied by {}", a.decided_by);
            if !a.note.is_empty() {
                why.push_str(": ");
                why.push_str(&a.note);
            }
            l.text("error", &why)
        }
    }
}

/// 节点发来的 APPROVE：建一条批准请求（同一个调用已经有了就用那条），决定以后才回答
pub fn on_request(s: &mut State, node: &str, m: &ak_proto::Msg) {
    let Some(task) = m.get_u64("task") else {
        return;
    };
    let seq = m.get_u64("seq").unwrap_or(0);
    let Some(t) = s.tasks.get(&task) else { return };
    if t.node.as_deref() != Some(node) {
        return;
    }
    let (ns, pod) = (t.meta.namespace.clone(), t.meta.name.clone());
    let existing = s
        .approvals
        .values()
        .find(|a| a.task == task && a.seq == seq)
        .map(|a| a.id);
    if let Some(id) = existing {
        let a = s.approvals.get_mut(&id).expect("found above");
        a.node = node.to_string();
        if a.status != "pending" {
            let line = answer_for(a).finish();
            if let Some(n) = s.nodes.get(node) {
                n.send(line);
            }
        }
        return;
    }
    let timeout = m.get_u64("timeout").unwrap_or(600).clamp(1, 7 * 86_400);
    // 几级、谁来批：命名空间的 ak-approval ConfigMap（没有时用 ak-system 的，再没有是一级、谁都行）
    let policy = crate::approvals::policy(s, &ns);
    s.next_approval += 1;
    let id = s.next_approval;
    let now = unix_now();
    let a = Approval {
        id,
        task,
        pod: pod.clone(),
        ns: ns.clone(),
        node: node.to_string(),
        seq,
        tool: m.get("tool").unwrap_or("?").to_string(),
        args: m.get_text("args").unwrap_or_else(|| "[]".into()),
        by: m.get_text("by").unwrap_or_default(),
        reason: m.get_text("reason").unwrap_or_default(),
        status: "pending".into(),
        decided_by: String::new(),
        note: String::new(),
        created: now,
        deadline: now + timeout,
        decided: 0,
        levels: policy.levels.clone(),
        votes: Vec::new(),
        level: 0,
    };
    let msg = format!(
        "approval #{id} requested: {} wants to call {} ({}{}); approve with: akctl approval approve {id}",
        format_args!("{ns}/{pod}"),
        a.tool,
        a.by,
        if a.reason.is_empty() {
            String::new()
        } else {
            format!(": {}", a.reason)
        }
    );
    let detail = format!("approval #{id}: {}", a.reason);
    let (tool, by) = (a.tool.clone(), a.by.clone());
    crate::approvals::notify(s, &a, "approval.requested");
    crate::approvals::sync(s, &a);
    crate::lanes::remember(format!("approval:{id}"));
    s.approvals.insert(id, a);
    let obj = s.tasks.get(&task).map(ObjRef::pod);
    s.event_for(obj, node, "governance", "approval.requested", &msg);
    let hook = by
        .strip_prefix("hook:")
        .and_then(|h| h.parse().ok())
        .unwrap_or(0);
    audit(
        s,
        "approval.requested",
        &by,
        hook,
        &format!("{ns}/{pod}"),
        node,
        &tool,
        &detail,
    );
}

/// 用户的决定（没有组信息的老接口）
pub fn decide(
    s: &mut State,
    id: u64,
    approve: bool,
    user: &str,
    note: &str,
) -> Result<String, String> {
    decide_as(s, id, approve, user, &[], note)
}

/// 一个人的决定：要是这一级能批的人、没在这条请求上决定过。拒绝马上生效；批准凑够这一级的人数
/// 就到下一级，最后一级也够了才算批准
pub fn decide_as(
    s: &mut State,
    id: u64,
    approve: bool,
    user: &str,
    groups: &[String],
    note: &str,
) -> Result<String, String> {
    let a = s
        .approvals
        .get(&id)
        .ok_or_else(|| format!("approval {id} not found"))?;
    if a.status != "pending" {
        return Err(format!("approval {id} is already {}", a.status));
    }
    let lv = a.level.min(a.levels.len().saturating_sub(1));
    let level = a
        .levels
        .get(lv)
        .cloned()
        .unwrap_or_else(Level::default_level);
    if !level.allows(user, groups) {
        return Err(format!(
            "forbidden: {user} may not decide level {} of approval {id} (approvers: {})",
            level.name,
            level.approvers.join(", ")
        ));
    }
    if a.votes.iter().any(|v| v.user == user) {
        return Err(format!(
            "forbidden: {user} has already decided on approval {id} (each person decides once)"
        ));
    }
    let now = unix_now();
    let a = s.approvals.get_mut(&id).expect("checked above");
    a.votes.push(Vote {
        level: lv,
        user: user.to_string(),
        approve,
        note: note.to_string(),
        time: now,
    });
    let yes = a
        .votes
        .iter()
        .filter(|v| v.level == lv && v.approve)
        .count() as u32;
    let mut done = false;
    if !approve {
        a.status = "denied".into();
        done = true;
    } else if yes >= level.required {
        a.level = lv + 1;
        if a.level >= a.levels.len() {
            a.status = "approved".into();
            done = true;
        }
    }
    if done {
        a.decided_by = a
            .votes
            .iter()
            .filter(|v| v.approve == approve)
            .map(|v| v.user.clone())
            .collect::<Vec<_>>()
            .join(",");
        a.note = note.to_string();
        a.decided = now;
    }
    let a = a.clone();
    if done {
        finish(s, &a);
    } else {
        // 还要别人：事件、通知
        let next = a
            .levels
            .get(a.level)
            .cloned()
            .unwrap_or_else(Level::default_level);
        let msg = if a.level > lv {
            format!(
                "approval #{id}: level {} approved by {user}; now waiting for level {} ({} of {})",
                level.name,
                next.name,
                next.required,
                next.approvers.join(", ")
            )
        } else {
            format!(
                "approval #{id}: {user} approved level {} ({yes} of {} needed)",
                level.name, level.required
            )
        };
        let obj = s.tasks.get(&a.task).map(ObjRef::pod);
        s.event_for(obj, &a.node, "governance", "approval.vote", &msg);
        audit(
            s,
            "approval.vote",
            user,
            0,
            &format!("{}/{}", a.ns, a.pod),
            &a.node,
            &a.tool,
            &msg,
        );
        crate::approvals::notify(s, &a, "approval.vote");
        crate::approvals::sync(s, &a);
    }
    Ok(approval_json(&id, &a))
}

fn finish(s: &mut State, a: &Approval) {
    crate::approvals::notify(s, a, &format!("approval.{}", a.status));
    crate::approvals::sync(s, a);
    // 等批准的是任务里的一条线时，回答带上它的 `lane=`（lanes.rs）
    let line = crate::lanes::peek(&format!("approval:{}", a.id), answer_for(a).finish());
    let running = s
        .tasks
        .get(&a.task)
        .is_some_and(|t| t.node.as_deref() == Some(&a.node));
    if running {
        s.send_after_commit(&a.node.clone(), line);
    }
    let obj = s.tasks.get(&a.task).map(ObjRef::pod);
    let msg = format!(
        "approval #{} for {}: {}{}",
        a.id,
        a.tool,
        a.status,
        if a.decided_by.is_empty() {
            String::new()
        } else {
            format!(" by {}", a.decided_by)
        }
    );
    s.event_for(
        obj,
        &a.node,
        "governance",
        &format!("approval.{}", a.status),
        &msg,
    );
    audit(
        s,
        &format!("approval.{}", a.status),
        &a.decided_by,
        0,
        &format!("{}/{}", a.ns, a.pod),
        &a.node,
        &a.tool,
        &format!(
            "approval #{}{}",
            a.id,
            if a.note.is_empty() {
                String::new()
            } else {
                format!(": {}", a.note)
            }
        ),
    );
}

/// 调度循环里调用：过了期限还没决定的算超时
pub fn expire(s: &mut State) {
    let now = unix_now();
    // 批准通知做完的投递写进投递记录（持久化、复制）
    crate::approval_notify::drain(s);
    // 证书签的 Hook：证书到期了就卸载（每秒看一次）
    static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if LAST.swap(now, std::sync::atomic::Ordering::Relaxed) != now
        && s.hooks
            .values()
            .any(|h| h.signer.as_deref().is_some_and(|x| x.starts_with("cert:")))
    {
        enforce_trust(s, now);
    }
    let late: Vec<u64> = s
        .approvals
        .values()
        .filter(|a| a.status == "pending" && a.deadline <= now)
        .map(|a| a.id)
        .collect();
    for id in late {
        if let Some(a) = s.approvals.get_mut(&id) {
            a.status = "expired".into();
            a.decided = now;
            let a = a.clone();
            finish(s, &a);
        }
    }
    // 决定过的保留一天（审计记录另有一份），最多 2000 条
    let old: Vec<u64> = s
        .approvals
        .values()
        .filter(|a| a.status != "pending" && a.decided + 86_400 < now)
        .map(|a| a.id)
        .collect();
    for id in old {
        if let Some(a) = s.approvals.remove(&id) {
            crate::approvals::unsync(s, &a);
        }
    }
    crate::approvals::ensure_crd(s);
    while s.approvals.len() > 2000 {
        let Some(id) = s
            .approvals
            .values()
            .find(|a| a.status != "pending")
            .map(|a| a.id)
        else {
            break;
        };
        if let Some(a) = s.approvals.remove(&id) {
            crate::approvals::unsync(s, &a);
        }
    }
}

// ------------------------------------------------------------------ Hook 签名

#[derive(Debug, Clone)]
pub enum KeyKind {
    Hmac(Vec<u8>),
    Ed25519(Vec<u8>),
}

#[derive(Debug, Clone)]
pub struct HookKey {
    pub name: String,
    pub kind: KeyKind,
    /// 吊销了：不收它的签名，用它签的 Hook 卸载
    pub revoked: bool,
    /// 只收覆盖注册者身份的签名（`ak-hook-v2`）
    pub identity: bool,
}

/// `--hook-keys` 文件：`名字 hmac-sha256 十六进制密钥` / `名字 ed25519 十六进制公钥`，`#` 开头是注释
pub fn parse_keys(text: &str) -> Result<Vec<HookKey>, String> {
    let mut out = Vec::new();
    for (i, l) in text.lines().enumerate() {
        let l = l.trim();
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        let f: Vec<&str> = l.split_whitespace().collect();
        let [name, kind, hex, ref flags @ ..] = f[..] else {
            return Err(format!(
                "line {}: want 'name kind hex [revoked] [identity]'",
                i + 1
            ));
        };
        if let Some(bad) = flags
            .iter()
            .find(|x| !matches!(**x, "revoked" | "identity"))
        {
            return Err(format!("line {}: unknown flag {bad:?}", i + 1));
        }
        let bytes = ak_proto::hex_decode(hex).ok_or_else(|| format!("line {}: bad hex", i + 1))?;
        let kind = match kind {
            "hmac-sha256" | "hmac" => KeyKind::Hmac(bytes),
            "ed25519" if bytes.len() == 32 => KeyKind::Ed25519(bytes),
            "ed25519" => return Err(format!("line {}: an ed25519 public key is 32 bytes", i + 1)),
            o => return Err(format!("line {}: unknown key kind {o:?}", i + 1)),
        };
        out.push(HookKey {
            name: name.to_string(),
            kind,
            revoked: flags.contains(&"revoked"),
            identity: flags.contains(&"identity"),
        });
    }
    Ok(out)
}

/// 签名覆盖的内容
pub fn signed_message(point: &str, ns: &str, owner: &str, caps: &[String], src: &str) -> String {
    format!(
        "ak-hook-v1\n{point}\n{ns}\n{owner}\n{}\n{src}",
        caps.join(",")
    )
}

/// 覆盖注册者身份的签名内容：`user` 是认证出来的用户名（akctl 的 `--sign-identity`）
pub fn signed_message_v2(
    point: &str,
    ns: &str,
    owner: &str,
    user: &str,
    caps: &[String],
    src: &str,
) -> String {
    format!(
        "ak-hook-v2\n{user}\n{point}\n{ns}\n{owner}\n{}\n{src}",
        caps.join(",")
    )
}

/// 校验注册请求的签名：先按覆盖身份的 v2，再按 v1（密钥要求身份时不收 v1）。
/// 返回记在 Hook 上的签名者（`密钥名`，覆盖身份的是 `密钥名 as 用户`）
pub fn verify_hook(
    keys: &[HookKey],
    sig: &str,
    v1: &str,
    v2: &str,
    user: &str,
) -> Result<String, String> {
    if let Ok(k) = verify(keys, sig, v2) {
        return Ok(format!("{k} as {user}"));
    }
    let k = verify(keys, sig, v1)?;
    if keys.iter().any(|x| x.name == k && x.identity) {
        return Err(format!(
            "signing key {k:?} only accepts signatures that cover the registering user (ak-hook-v2); this one does not, or it was made for another user"
        ));
    }
    Ok(k)
}

/// Hook 上记的签名者里的密钥名
pub fn signer_key(signer: &str) -> &str {
    signer.split(' ').next().unwrap_or(signer)
}

/// 换上新的密钥（`--hook-keys` 文件，本副本的）：吊销的密钥签的 Hook 卸载（每个记一条审计）。返回卸载了几个
pub fn set_keys(s: &mut State, keys: Vec<HookKey>) -> usize {
    s.hook_keys = keys;
    enforce_trust(s, unix_now())
}

/// 现在用的密钥：`--hook-keys` 文件的加上复制的信任配置里的（同名的按复制的那份）
pub fn keys_of(s: &State) -> Vec<HookKey> {
    crate::hookpki::effective_keys(&s.hook_keys, &s.hook_trust)
}

/// 按现在的信任配置检查装上的 Hook：吊销的密钥签的、证书被 CRL 吊销的、证书（或它的 CA）过期了的卸载，
/// 每个记一条审计（`hook.revoked` / `hook.expired`）。返回卸载了几个
pub fn enforce_trust(s: &mut State, now: u64) -> usize {
    let keys = keys_of(s);
    let revoked: Vec<&str> = keys
        .iter()
        .filter(|k| k.revoked)
        .map(|k| k.name.as_str())
        .collect();
    let gone: Vec<(u64, &'static str, String)> = s
        .hooks
        .values()
        .filter_map(|h| {
            let signer = h.signer.as_deref()?;
            if let Some((kind, why)) = crate::hookpki::check_signer(&s.hook_trust, signer, now) {
                return Some((h.id, kind, why));
            }
            let k = signer_key(signer);
            revoked.contains(&k).then(|| {
                (
                    h.id,
                    "hook.revoked",
                    format!("it was signed with revoked key {k:?}"),
                )
            })
        })
        .collect();
    for (id, kind, why) in &gone {
        let point = s.hooks.get(id).map(|h| h.point.clone()).unwrap_or_default();
        s.remove_hook_by(*id, "akd");
        audit(
            s,
            kind,
            "akd",
            *id,
            "",
            "",
            &point,
            &format!("hook {id}: {why}; uninstalled"),
        );
    }
    gone.len()
}

/// 盯着 `--hook-keys` 文件：改了就重新读（轮换、吊销）
pub fn watch_keys(st: crate::Shared, path: std::path::PathBuf) {
    std::thread::spawn(move || {
        let stamp = |p: &std::path::Path| {
            std::fs::metadata(p)
                .ok()
                .map(|m| (m.modified().ok(), m.len()))
        };
        let mut last = stamp(&path);
        loop {
            std::thread::sleep(std::time::Duration::from_secs(2));
            let now = stamp(&path);
            if now == last {
                continue;
            }
            last = now;
            let parsed = std::fs::read_to_string(&path)
                .map_err(|e| e.to_string())
                .and_then(|t| parse_keys(&t));
            let mut s = st.lock().unwrap();
            match parsed {
                Ok(keys) => {
                    let n = keys.len();
                    let r = keys.iter().filter(|k| k.revoked).count();
                    let gone = set_keys(&mut s, keys);
                    let msg = format!(
                        "reloaded {}: {n} key(s), {r} revoked; {gone} hook(s) uninstalled",
                        path.display()
                    );
                    eprintln!("[akd] {msg}");
                    s.event("control-plane", "akd", "hook-keys", &msg);
                }
                Err(e) => {
                    let msg = format!("{}: {e}; keeping the previous keys", path.display());
                    eprintln!("[akd] {msg}");
                    s.event("control-plane", "akd", "hook-keys", &msg);
                }
            }
        }
    });
}

pub fn hmac_sign(key: &[u8], msg: &str) -> String {
    let k = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, key);
    ak_proto::hex_encode(ring::hmac::sign(&k, msg.as_bytes()).as_ref())
}

/// 校验 `名字:十六进制签名`，返回签名用的密钥名
pub fn verify(keys: &[HookKey], sig: &str, msg: &str) -> Result<String, String> {
    let (name, hex) = sig
        .split_once(':')
        .ok_or("signature must be written key-name:hex")?;
    let key = keys
        .iter()
        .find(|k| k.name == name)
        .ok_or_else(|| format!("unknown signing key {name:?}"))?;
    if key.revoked {
        return Err(format!("signing key {name:?} is revoked"));
    }
    let raw = ak_proto::hex_decode(hex).ok_or("signature is not hex")?;
    let ok = match &key.kind {
        KeyKind::Hmac(secret) => {
            let k = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, secret);
            ring::hmac::verify(&k, msg.as_bytes(), &raw).is_ok()
        }
        KeyKind::Ed25519(public) => {
            ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, public)
                .verify(msg.as_bytes(), &raw)
                .is_ok()
        }
    };
    if ok {
        Ok(name.to_string())
    } else {
        Err(format!("bad signature for key {name:?}"))
    }
}

// ------------------------------------------------------------------ 控制面上的 Hook 点

/// 跑在控制面上的 Hook 点
pub const CP_POINTS: &[&str] = &["admission", "schedule"];

pub fn is_cp_point(p: &str) -> bool {
    CP_POINTS.contains(&p)
}

/// 控制面 Hook 能用的工具：notify（输出成事件）、node（`control-plane`）、clock
struct CpHost {
    ev: Value,
    notes: Vec<String>,
}

impl Host for CpHost {
    fn call(&mut self, t: Tool, args: Vec<Value>) -> Result<Option<Value>, String> {
        match t {
            Tool::Node => Ok(Some(Value::str("control-plane"))),
            Tool::Clock => Ok(Some(Value::Int(unix_now() as i64))),
            Tool::Notify => {
                self.notes.push(args[0].to_string());
                Ok(None)
            }
            _ => Err("not available in control-plane hooks".into()),
        }
    }
    fn context(&self) -> Option<Value> {
        Some(self.ev.clone())
    }
}

const CP_LIMITS: ak_vm::Limits = ak_vm::Limits {
    fuel: 20_000,
    max_stack: 256,
    max_rstack: 64,
    max_out: 4096,
    max_str: ak_vm::DEFAULT_MAX_STR,
    max_mem: 1 << 20,
    max_items: 4096,
};

/// 控制面 Hook 的程序在注册（或恢复）时编译
pub fn compile_cp(h: &HookReg) -> Result<ak_vm::Program, String> {
    let caps: Vec<&str> = h.caps.iter().map(String::as_str).collect();
    if let Some(bad) = caps.iter().find(|c| **c != "notify") {
        return Err(format!("cap '{bad}' not allowed in control-plane hooks"));
    }
    ak_vm::compile(&h.src, &caps)
}

/// 跑一个点上的 Hook；第一个拒绝的返回 (Hook id, 输出)。
fn run_cp(
    s: &State,
    point: &str,
    ns: &str,
    init: Vec<Value>,
    ev: Value,
) -> (Option<(u64, String)>, Vec<(u64, String)>) {
    let mut out = Vec::new();
    for h in s.hooks.values().filter(|h| h.point == point) {
        if h.ns.as_deref().is_some_and(|x| x != ns) {
            continue;
        }
        let Some(p) = &h.prog else { continue };
        let mut host = CpHost {
            ev: ev.clone(),
            notes: Vec::new(),
        };
        let e = ak_vm::run(p, init.clone(), &CP_LIMITS, &mut host);
        let mut text = e.out.clone();
        for n in host.notes {
            text.push_str(&n);
        }
        if let Err(err) = &e.result {
            text.push_str(&format!("hook error: {err}"));
        }
        if !text.is_empty() {
            out.push((h.id, text.clone()));
        }
        if e.verdict() != ak_vm::Verdict::Allow {
            return (Some((h.id, text)), out);
        }
    }
    (None, out)
}

fn has_hooks(s: &State, point: &str) -> bool {
    s.hooks.values().any(|h| h.point == point)
}

/// Pod 准入：`admission` Hook，初始栈 ( 命名空间 名字 程序 )，event 里有 caps、labels、owner。
pub fn admit(
    s: &mut State,
    meta: &crate::state::Meta,
    spec: &crate::state::TaskSpec,
) -> Result<(), String> {
    if !has_hooks(s, "admission") {
        return Ok(());
    }
    let ev = Value::map_of(&[
        ("point", Value::str("admission")),
        // dryRun=All 的请求（和 AdmissionReview 的 request.dryRun 一样）：1 表示不会真的建
        ("dryRun", Value::Int(crate::dryrun::active() as i64)),
        ("namespace", Value::str(&meta.namespace)),
        ("name", Value::str(&meta.name)),
        ("program", Value::str(&spec.src)),
        (
            "caps",
            Value::list(spec.caps.iter().map(|c| Value::str(c)).collect()),
        ),
        (
            "labels",
            Value::map(
                meta.labels
                    .iter()
                    .map(|(k, v)| (k.clone(), Value::str(v)))
                    .collect(),
            ),
        ),
        (
            "owner",
            Value::str(
                &meta
                    .owner
                    .as_ref()
                    .map(|(k, n)| format!("{k}/{n}"))
                    .unwrap_or_default(),
            ),
        ),
    ]);
    let init = vec![
        Value::str(&meta.namespace),
        Value::str(&meta.name),
        Value::str(&spec.src),
    ];
    let (denied, out) = run_cp(s, "admission", &meta.namespace, init, ev);
    for (id, text) in out {
        s.event("control-plane", &format!("hook:{id}"), "admission", &text);
    }
    if let Some((id, text)) = denied {
        let user = s.hooks.get(&id).map(|h| h.user.clone()).unwrap_or_default();
        audit(
            s,
            "admission.deny",
            &user,
            id,
            &format!("{}/{}", meta.namespace, meta.name),
            "",
            "",
            &text,
        );
        let why = text.trim();
        return Err(if why.is_empty() {
            format!("denied by admission hook #{id}")
        } else {
            format!("denied by admission hook #{id}: {why}")
        });
    }
    Ok(())
}

/// 调度：`schedule` Hook 对每个候选节点判定，初始栈 ( Pod 名 节点名 )。拒绝时返回 Hook id。
pub fn schedule_check(s: &State, t: &Task, node: &str) -> Option<u64> {
    schedule_eval(s, t, node).veto
}

/// 一个节点上 `schedule` Hook 的结果：否决的 Hook、打分、各个 Hook 的输出（`notify` 和 `emit`）
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SchedVerdict {
    pub veto: Option<u64>,
    pub score: i64,
    pub notes: Vec<(u64, String)>,
}

/// 打分的上下限（每个 Hook）
pub const MAX_HOOK_SCORE: i64 = 1000;

/// 候选节点的 Hook 分数归一化到 0..=[`MAX_HOOK_SCORE`]：最低的 0、最高的 MAX_HOOK_SCORE，中间按比例；
/// 都一样时都是 0（不影响别的打分）
pub fn normalize_scores(raw: &[i64]) -> Vec<i64> {
    let (Some(lo), Some(hi)) = (raw.iter().min(), raw.iter().max()) else {
        return Vec::new();
    };
    if lo == hi {
        return vec![0; raw.len()];
    }
    raw.iter()
        .map(|x| (x - lo) * MAX_HOOK_SCORE / (hi - lo))
        .collect()
}

/// 有 `schedule` Hook 吗（调度器没有 Hook 时不必每个节点跑一遍）
pub fn has_schedule_hooks(s: &State) -> bool {
    has_hooks(s, "schedule")
}

/// `schedule` Hook 对一个节点：栈顶留 `"score N"`（N 在 ±[`MAX_HOOK_SCORE`] 之内）表示放行并给这个节点
/// 加 N 分（负数是减分），几个 Hook 的分加起来，和节点亲和性的偏好分一起比；别的放行 / 否决的写法不变。
pub fn schedule_eval(s: &State, t: &Task, node: &str) -> SchedVerdict {
    let mut v = SchedVerdict::default();
    if !has_hooks(s, "schedule") {
        return v;
    }
    let (init, ev) = schedule_input(s, t, node);
    for h in s.hooks.values().filter(|h| h.point == "schedule") {
        if h.ns.as_deref().is_some_and(|x| x != t.meta.namespace) {
            continue;
        }
        let Some(p) = &h.prog else { continue };
        let mut host = CpHost {
            ev: ev.clone(),
            notes: Vec::new(),
        };
        let e = ak_vm::run(p, init.clone(), &CP_LIMITS, &mut host);
        let mut text = e.out.clone();
        for n in host.notes {
            text.push_str(&n);
        }
        if let Err(err) = &e.result {
            text.push_str(&format!("hook error: {err}"));
        }
        if !text.is_empty() {
            v.notes.push((h.id, text));
        }
        if e.verdict() != ak_vm::Verdict::Allow {
            v.veto = Some(h.id);
            return v;
        }
        if let Some(Value::Str(top)) = e.stack.last() {
            if let Some(n) = top.strip_prefix("score") {
                if let Ok(n) = n.trim_start_matches([':', ' ']).trim().parse::<i64>() {
                    v.score += n.clamp(-MAX_HOOK_SCORE, MAX_HOOK_SCORE);
                }
            }
        }
    }
    v
}

fn schedule_input(s: &State, t: &Task, node: &str) -> (Vec<Value>, Value) {
    let labels = s
        .nodes
        .get(node)
        .map(|n| {
            crate::k8s::node_labels(n)
                .into_iter()
                .map(|(k, v)| (k, Value::Str(v)))
                .collect()
        })
        .unwrap_or_default();
    let ev = Value::map_of(&[
        ("point", Value::str("schedule")),
        ("namespace", Value::str(&t.meta.namespace)),
        ("pod", Value::str(&t.meta.name)),
        ("node", Value::str(node)),
        ("nodeLabels", Value::map(labels)),
        ("program", Value::str(&t.spec.src)),
        (
            "caps",
            Value::list(t.spec.caps.iter().map(|c| Value::str(c)).collect()),
        ),
        ("priority", Value::Int(t.spec.priority)),
    ]);
    let init = vec![Value::str(&t.meta.name), Value::str(node)];
    (init, ev)
}

/// 审计列表的 JSON（`since` 之后的）
pub fn audit_list(s: &State, since: u64) -> String {
    json::arr(s.audit.range(since + 1..).map(|(k, a)| audit_json(k, a)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{Meta, TaskSpec};

    #[test]
    fn spec_agent_round_trip_and_validation() {
        let j = Json::parse(
            r#"{"agent":{"checkpoint":true,"maxString":200000,"memory":{"scope":"team","shared":["x"],"maxKeys":10},
                "budgets":{"ask":3,"*":50},"approval":["http"],"approvalTimeoutSeconds":30}}"#,
        )
        .unwrap();
        let o = parse_agent(&j).unwrap();
        assert!(o.checkpoint);
        assert_eq!(
            o.budgets,
            vec![("ask".to_string(), 3), ("*".to_string(), 50)]
        );
        let back = Json::parse(&format!("{{\"agent\":{}}}", agent_json(&o))).unwrap();
        assert_eq!(parse_agent(&back).unwrap(), o);
        for bad in [
            r#"{"agent":{"budgets":{"nope":1}}}"#,
            r#"{"agent":{"approval":["rm"]}}"#,
            r#"{"agent":{"maxString":0}}"#,
            r#"{"agent":{"memory":{"scope":"a/b"}}}"#,
            r#"{"agent":{"colour":1}}"#,
        ] {
            assert!(parse_agent(&Json::parse(bad).unwrap()).is_err(), "{bad}");
        }
    }

    #[test]
    fn signatures() {
        let keys = parse_keys("# test keys\nci hmac-sha256 00112233\n").unwrap();
        let msg = signed_message("tool.call", "", "ci", &[], "1");
        let sig = format!("ci:{}", hmac_sign(&[0, 0x11, 0x22, 0x33], &msg));
        assert_eq!(verify(&keys, &sig, &msg).unwrap(), "ci");
        assert!(verify(&keys, &sig, &(msg.clone() + " ")).is_err());
        assert!(verify(&keys, "other:00", &msg).is_err());
        // Ed25519
        let rng = ring::rand::SystemRandom::new();
        let pkcs8 = ring::signature::Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        let kp = ring::signature::Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
        use ring::signature::KeyPair;
        let line = format!(
            "ops ed25519 {}",
            ak_proto::hex_encode(kp.public_key().as_ref())
        );
        let keys = parse_keys(&line).unwrap();
        let sig = format!(
            "ops:{}",
            ak_proto::hex_encode(kp.sign(msg.as_bytes()).as_ref())
        );
        assert_eq!(verify(&keys, &sig, &msg).unwrap(), "ops");
        assert!(parse_keys("x ed25519 00").is_err());
    }

    #[test]
    fn admission_hook_and_approvals() {
        let mut s = State::default();
        let id = s
            .add_hook_full(crate::state::NewHook {
                point: "admission".into(),
                owner: "guard".into(),
                user: "alice".into(),
                ns: Some("prod".into()),
                caps: vec![],
                src: r#"event "caps" get "http" contains? if "no http in prod" emit 0 else 1 then"#
                    .into(),
                signer: None,
            })
            .unwrap();
        let spec = |caps: &[&str]| TaskSpec {
            src: "1".into(),
            fuel: 10,
            caps: caps.iter().map(|c| c.to_string()).collect(),
            ..Default::default()
        };
        let meta = |ns: &str, n: &str| Meta {
            name: n.into(),
            namespace: ns.into(),
            ..Meta::default()
        };
        let e = s
            .create_pod(meta("prod", "a"), spec(&["http"]))
            .unwrap_err();
        assert!(
            e.contains(&format!("denied by admission hook #{id}: no http in prod")),
            "{e}"
        );
        assert!(s.create_pod(meta("prod", "b"), spec(&["kv"])).is_ok());
        // 别的命名空间不归这个 Hook 管
        assert!(s.create_pod(meta("dev", "c"), spec(&["http"])).is_ok());
        assert_eq!(
            s.audit
                .values()
                .filter(|a| a.kind == "admission.deny")
                .count(),
            1
        );
        // 批准：节点发 APPROVE，用户决定
        let task = s.find_pod("prod", "b").unwrap();
        s.tasks.get_mut(&task).unwrap().node = Some("n1".into());
        let line = ak_proto::Line::new("APPROVE")
            .num("task", task)
            .num("seq", 2)
            .kv("tool", "http")
            .text("args", "[\"POST\",\"http://x\",\"{}\"]")
            .text("by", "policy")
            .num("timeout", 60)
            .finish();
        let m = ak_proto::Msg::parse(&line).unwrap();
        on_request(&mut s, "n1", &m);
        on_request(&mut s, "n1", &m);
        assert_eq!(s.approvals.len(), 1, "same call, one request");
        let aid = *s.approvals.keys().next().unwrap();
        decide(&mut s, aid, false, "bob", "not today").unwrap();
        assert!(decide(&mut s, aid, true, "bob", "").is_err());
        assert_eq!(s.approvals[&aid].status, "denied");
        assert!(s
            .audit
            .values()
            .any(|a| a.kind == "approval.denied" && a.user == "bob"));
        // 超时
        let line2 = line.replace("seq=2", "seq=3");
        let m2 = ak_proto::Msg::parse(&line2).unwrap();
        on_request(&mut s, "n1", &m2);
        let late = *s.approvals.keys().last().unwrap();
        s.approvals.get_mut(&late).unwrap().deadline = 1;
        expire(&mut s);
        assert_eq!(s.approvals[&late].status, "expired");
    }
    #[test]
    fn identity_signatures_and_revocation() {
        let keys = parse_keys("a hmac 0011\nb hmac 0022 identity\nc hmac 0033 revoked\n").unwrap();
        assert!(keys[1].identity && keys[2].revoked && !keys[0].revoked);
        assert!(parse_keys("a hmac 0011 sometimes").is_err());
        let caps: Vec<String> = vec![];
        let v1 = signed_message("heartbeat", "", "o", &caps, "1");
        let v2 = signed_message_v2("heartbeat", "", "o", "alice", &caps, "1");
        let sig = |k: &str, secret: &[u8], m: &str| format!("{k}:{}", hmac_sign(secret, m));
        assert_eq!(
            verify_hook(&keys, &sig("a", &[0, 0x11], &v1), &v1, &v2, "alice"),
            Ok("a".into())
        );
        assert_eq!(
            verify_hook(&keys, &sig("a", &[0, 0x11], &v2), &v1, &v2, "alice"),
            Ok("a as alice".into())
        );
        // 给 alice 签的，bob 拿去注册：v2 对不上，也不是 v1 的签名
        let bob = signed_message_v2("heartbeat", "", "o", "bob", &caps, "1");
        assert!(verify_hook(&keys, &sig("a", &[0, 0x11], &v2), &v1, &bob, "bob").is_err());
        assert!(
            verify_hook(&keys, &sig("b", &[0, 0x22], &v1), &v1, &v2, "alice")
                .unwrap_err()
                .contains("only accepts signatures that cover")
        );
        assert!(
            verify_hook(&keys, &sig("c", &[0, 0x33], &v1), &v1, &v2, "alice")
                .unwrap_err()
                .contains("revoked")
        );
        // 吊销一个密钥：用它签的 Hook 卸载
        let mut s = State::default();
        let mk = |s: &mut State, signer: &str| {
            s.add_hook_full(crate::state::NewHook {
                point: "admission".into(),
                src: "1".into(),
                signer: Some(signer.into()),
                ..Default::default()
            })
            .unwrap()
        };
        let h1 = mk(&mut s, "a");
        let h2 = mk(&mut s, "a as alice");
        let h3 = mk(&mut s, "b as alice");
        assert_eq!(
            set_keys(
                &mut s,
                parse_keys("a hmac 0011 revoked\nb hmac 0022").unwrap()
            ),
            2
        );
        assert!(
            !s.hooks.contains_key(&h1) && !s.hooks.contains_key(&h2) && s.hooks.contains_key(&h3)
        );
        assert_eq!(
            s.audit
                .values()
                .filter(|a| a.kind == "hook.revoked")
                .count(),
            2
        );
    }

    #[test]
    fn schedule_scores_are_normalized() {
        assert_eq!(normalize_scores(&[]), Vec::<i64>::new());
        assert_eq!(normalize_scores(&[7, 7]), [0, 0]);
        assert_eq!(normalize_scores(&[-5, 45, 2995]), [0, 16, 1000]);
        // 几个 Hook 加起来很大也封顶，先后不变
        assert_eq!(normalize_scores(&[3000, 0, 1500]), [1000, 0, 500]);
    }
    #[test]
    fn schedule_hook_scores_nodes() {
        let mut s = State::default();
        let add = |s: &mut State, src: &str| {
            s.add_hook_full(crate::state::NewHook {
                point: "schedule".into(),
                owner: "placement".into(),
                src: src.into(),
                ..Default::default()
            })
            .unwrap()
        };
        // 节点名以 fast- 开头的加 50 分，另一个 Hook 给所有节点减 5 分，超过上限的按上限算
        add(
            &mut s,
            r#"swap drop "fast-" starts? if "score 50" else "score 0" then"#,
        );
        add(&mut s, r#"drop drop "score: -5""#);
        add(&mut s, r#"drop drop "score 99999""#);
        let t = s
            .create_pod(
                Meta {
                    name: "p".into(),
                    namespace: "default".into(),
                    ..Meta::default()
                },
                TaskSpec {
                    src: "1".into(),
                    fuel: 10,
                    ..Default::default()
                },
            )
            .unwrap();
        let t = &s.tasks[&t];
        let fast = schedule_eval(&s, t, "fast-1");
        assert_eq!((fast.veto, fast.score), (None, 50 - 5 + MAX_HOOK_SCORE));
        let slow = schedule_eval(&s, t, "slow-1");
        assert_eq!((slow.veto, slow.score), (None, -5 + MAX_HOOK_SCORE));
        // 否决的 Hook 的输出带回来（调度器把它记进事件流）
        let tid = t.id;
        let v = add(&mut s, r#"drop drop "no capacity here" emit 0"#);
        let r = schedule_eval(&s, &s.tasks[&tid], "slow-1");
        assert_eq!(r.veto, Some(v));
        assert!(r
            .notes
            .iter()
            .any(|(id, t)| *id == v && t.contains("no capacity here")));
    }

    #[test]
    fn schedule_hook_vetoes_nodes() {
        let mut s = State::default();
        let id = s
            .add_hook_full(crate::state::NewHook {
                point: "schedule".into(),
                owner: "placement".into(),
                user: "alice".into(),
                caps: vec![],
                src: r#"swap drop "gpu-" starts? not"#.into(),
                ..Default::default()
            })
            .unwrap();
        let t = s
            .create_pod(
                Meta {
                    name: "p".into(),
                    namespace: "default".into(),
                    ..Meta::default()
                },
                TaskSpec {
                    src: "1".into(),
                    fuel: 10,
                    ..Default::default()
                },
            )
            .unwrap();
        let t = &s.tasks[&t];
        assert_eq!(schedule_check(&s, t, "gpu-1"), Some(id));
        assert_eq!(schedule_check(&s, t, "cpu-1"), None);
        // 编译不过的控制面 Hook 不收；控制面 Hook 不能用 kv
        let bad = s.add_hook_full(crate::state::NewHook {
            point: "admission".into(),
            caps: vec!["kv".into()],
            src: "1".into(),
            ..Default::default()
        });
        assert!(bad.is_err());
    }
}
