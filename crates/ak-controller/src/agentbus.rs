//! 多个 Agent 之间：消息总线（发布 / 订阅的主题、请求 / 回答、按技能的工作队列）、按能力发现、
//! 委派给子 Agent（带预算）。
//!
//! **总线**（AgentScript 的 `pub` `sub` `recv` `request` `reply`，要 `caps: [bus]`）：每个命名空间一条，
//! 消息存在控制面的记忆里（作用域 `bus/<命名空间>`，随状态持久化、随高可用复制，每个主题留最近 1000 条），
//! 所以 Pod 重新调度、akd 重启以后接着收。主题名是字母、数字和 `. _ - /`。
//! - `pub` ( 主题 消息 -- )：发一条；
//! - `sub` ( 主题 -- )：从现在开始收这个主题（每个订阅者各收一份，读到哪里按 Pod 记着）；
//! - `recv` ( 主题 毫秒 -- 消息 )：等下一条（`{"topic","id","from","data","reply"}`），超时报错；没 `sub` 过的主题
//!   从现在开始收。`skill/` 和 `queue/` 开头的主题是**工作队列**：几个 Pod 一起收，一条消息只给其中一个；
//! - `request` ( 主题 消息 毫秒 -- 回答 )：发一条带回信地址（`_inbox/…`）的消息，等回答；
//! - `reply` ( 收到的消息 回答 -- )：回给发请求的那个。
//! 投递是“至少一次”：消息交给节点、还没提交时控制面换了主副本，可能再投一次。
//!
//! **发现**：Pod 用注解 `agent.ak.dev/skills: "summarize, translate"`（和 `agent.ak.dev/description`）声明会什么；
//! `agents` ( 技能 -- 列表 ) 列出这个命名空间里在跑、会这个技能的 Pod（`""` 是全部声明了技能的）；
//! `handoff` ( 技能 消息 -- 回答 )：交给会这个技能的 Agent（发到工作队列 `skill/<技能>`，等它 `reply`，最多 120 秒）。
//! `GET /agents[?namespace=&skill=]`、`akctl agents [--skill S]`。
//!
//! **委派**：`delegate` ( 目标 选项 -- 答案 )（要 `caps: [delegate]`）建一个子 Pod（`<父>-d<编号>`，标签
//! `agent.ak.dev/parent`），程序是 `目标 agent emit`（选项里可以给 `program`，目标在环境变量 `AK_GOAL` 里），
//! 选项是映射：`caps`（只能是父 Pod 有的）、`budgetUSD` / `budgetTokens`（子 Pod 的累计预算，不能超过父 Pod
//! 还剩的；父 Pod 有 Pod 预算而选项没写时，子 Pod 拿父 Pod 还剩的全部）、`maxSteps`、`tools`、`keep`（跑完不删）。
//! 父 Pod 等子 Pod 跑完，拿它的输出；子 Pod 的用量记回父 Pod 的账本（父 Pod 的预算管着它委派出去的花费）。
//! 委派最多嵌套 3 层。父 Pod 删掉时子 Pod 一起删。节点重发同一个委派（同一个调用编号）时接着等原来的子 Pod。
use crate::json::{self, Json, Obj};
use crate::state::{Phase, State};
use crate::Shared;
use ak_proto::{Line, Msg};
use std::collections::BTreeMap;
use std::sync::{mpsc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// 声明技能的注解
pub const SKILLS: &str = "agent.ak.dev/skills";
pub const DESCRIPTION: &str = "agent.ak.dev/description";
pub const PARENT: &str = "agent.ak.dev/parent";
const MAX_MESSAGE: usize = 64 * 1024;
const MAX_DELEGATE_DEPTH: u32 = 3;

fn scope(ns: &str) -> String {
    format!("bus/{ns}")
}

fn quota() -> crate::memory::Quota {
    crate::memory::Quota {
        keys: crate::memory::CEILING_KEYS,
        bytes: crate::memory::CEILING_BYTES,
    }
}

fn valid_topic(t: &str) -> bool {
    !t.is_empty()
        && t.len() <= 128
        && t.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'/'))
}

/// 工作队列：一条消息只给一个收的人
fn is_queue(topic: &str) -> bool {
    topic.starts_with("skill/") || topic.starts_with("queue/")
}

fn off_key(topic: &str, pod: &str) -> String {
    if is_queue(topic) {
        format!("off/{topic}")
    } else {
        format!("off/{topic}\u{1}{pod}")
    }
}

/// 一条消息
#[derive(Debug, Clone, PartialEq)]
pub struct BusMsg {
    pub id: u64,
    pub from: String,
    pub reply: String,
    pub data: String,
    pub ts: u64,
}

impl BusMsg {
    pub fn json(&self, topic: &str) -> String {
        let mut o = Obj::new()
            .s("topic", topic)
            .n("id", self.id)
            .s("from", &self.from)
            .s("data", &self.data)
            .n("ts", self.ts);
        if !self.reply.is_empty() {
            o = o.s("reply", &self.reply);
        }
        o.finish()
    }
}

/// 主题里的消息（按编号）
pub fn messages(s: &State, ns: &str, topic: &str) -> Vec<BusMsg> {
    crate::memory::history(s, &scope(ns), topic, 0)
        .into_iter()
        .filter_map(|m| {
            let j = Json::parse(&m.role).ok()?;
            Some(BusMsg {
                id: j.get("id").and_then(Json::u64)?,
                from: j.get("from").and_then(Json::str).unwrap_or("").into(),
                reply: j.get("reply").and_then(Json::str).unwrap_or("").into(),
                data: m.text,
                ts: m.ts,
            })
        })
        .collect()
}

/// 发一条：返回编号；在等这个主题的人有就交给他
pub fn publish(
    s: &mut State,
    ns: &str,
    topic: &str,
    from: &str,
    data: &str,
    reply: &str,
) -> Result<u64, String> {
    if !valid_topic(topic) {
        return Err(format!("bad topic name {topic:?}"));
    }
    if data.len() > MAX_MESSAGE {
        return Err(format!("message longer than {MAX_MESSAGE} bytes"));
    }
    let sc = scope(ns);
    let seq_key = format!("seq/{topic}");
    let id = crate::memory::get(s, &sc, &seq_key)
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0)
        + 1;
    crate::memory::put(s, &sc, &seq_key, &id.to_string(), quota())?;
    let mut meta = Obj::new().n("id", id).s("from", from);
    if !reply.is_empty() {
        meta = meta.s("reply", reply);
    }
    crate::memory::append(s, &sc, topic, &meta.finish(), data, quota())?;
    wake(s, ns, topic);
    Ok(id)
}

/// 一个订阅者读到哪里了（没有记录是 None）
fn offset(s: &State, ns: &str, topic: &str, pod: &str) -> Option<u64> {
    crate::memory::get(s, &scope(ns), &off_key(topic, pod)).and_then(|v| v.parse().ok())
}

fn last_id(s: &State, ns: &str, topic: &str) -> u64 {
    crate::memory::get(s, &scope(ns), &format!("seq/{topic}"))
        .and_then(|v| v.parse().ok())
        .unwrap_or(0)
}

/// 从现在开始收（已经订阅过的不动）
pub fn subscribe(s: &mut State, ns: &str, topic: &str, pod: &str) -> Result<(), String> {
    if !valid_topic(topic) {
        return Err(format!("bad topic name {topic:?}"));
    }
    if offset(s, ns, topic, pod).is_none() {
        let last = last_id(s, ns, topic);
        crate::memory::put(
            s,
            &scope(ns),
            &off_key(topic, pod),
            &last.to_string(),
            quota(),
        )?;
    }
    Ok(())
}

/// 取下一条（读到的位置往前走）
fn take_next(s: &mut State, ns: &str, topic: &str, pod: &str) -> Option<BusMsg> {
    let off = offset(s, ns, topic, pod)?;
    let m = messages(s, ns, topic).into_iter().find(|m| m.id > off)?;
    let _ = crate::memory::put(
        s,
        &scope(ns),
        &off_key(topic, pod),
        &m.id.to_string(),
        quota(),
    );
    Some(m)
}

// ------------------------------------------------------------------ 等消息的人

struct Waiter {
    ns: String,
    topic: String,
    pod: String,
    task: u64,
    node: String,
    tx: mpsc::Sender<String>,
    deadline: Instant,
    /// 请求 / 回答：收到以后把回信的主题清掉，回答里只要正文
    inbox: bool,
    ms: u64,
    /// 等的是任务里的一条线（`par`、并行的工具调用）：回答带上它的 `lane=`（lanes.rs）
    lane: Option<(u64, u64)>,
}

fn waiters() -> std::sync::MutexGuard<'static, Vec<Waiter>> {
    static W: OnceLock<Mutex<Vec<Waiter>>> = OnceLock::new();
    let w = W.get_or_init(|| {
        // 超时的等待者：每 100 毫秒看一次
        std::thread::spawn(|| loop {
            std::thread::sleep(Duration::from_millis(100));
            let now = Instant::now();
            let mut g = waiters();
            let mut i = 0;
            while i < g.len() {
                if g[i].deadline <= now {
                    let w = g.remove(i);
                    let what = if w.inbox { "reply" } else { "message" };
                    let _ = w.tx.send(
                        Line::new("ANSWER")
                            .num("task", w.task)
                            .text(
                                "error",
                                &format!(
                                    "timeout: no {what} on {} within {} ms",
                                    if w.inbox { "the request" } else { &w.topic },
                                    w.ms
                                ),
                            )
                            .finish(),
                    );
                } else {
                    i += 1;
                }
            }
        });
        Mutex::new(Vec::new())
    });
    w.lock().unwrap_or_else(|e| e.into_inner())
}

fn answer_text(task: u64, text: &str) -> String {
    Line::new("ANSWER")
        .num("task", task)
        .text("text", text)
        .finish()
}

/// 有新消息：交给在等这个主题的人（工作队列只给第一个）
fn wake(s: &mut State, ns: &str, topic: &str) {
    let mut g = waiters();
    let mut i = 0;
    while i < g.len() {
        if g[i].ns != ns || g[i].topic != topic {
            i += 1;
            continue;
        }
        // 等的人还在这个节点上跑吗（被取消、重新调度了就不给他，免得消息丢了）
        let alive = s
            .tasks
            .get(&g[i].task)
            .is_some_and(|t| t.phase == Phase::Running && t.node.as_deref() == Some(&g[i].node));
        if !alive {
            g.remove(i);
            continue;
        }
        let pod = g[i].pod.clone();
        match take_next(s, ns, topic, &pod) {
            Some(m) => {
                let w = g.remove(i);
                let text = if w.inbox {
                    crate::memory::clear_history(s, &scope(ns), topic);
                    m.data.clone()
                } else {
                    m.json(topic)
                };
                let line = answer_text(w.task, &text);
                let line = match w.lane {
                    Some((t, k)) => crate::lanes::tag(line, t, k),
                    None => line,
                };
                s.send_after_commit(&w.node, line);
                if is_queue(topic) {
                    break;
                }
            }
            None => i += 1,
        }
    }
}

// ------------------------------------------------------------------ 发现

/// 一个 Pod 声明的技能
pub fn skills_of(s: &State, ns: &str, pod: &str) -> Vec<String> {
    s.annotations
        .get(&("Pod".to_string(), ns.to_string(), pod.to_string()))
        .and_then(|a| a.iter().find(|(k, _)| k == SKILLS))
        .map(|(_, v)| {
            v.split([',', ' '])
                .map(str::trim)
                .filter(|x| !x.is_empty())
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
}

fn annotation(s: &State, ns: &str, pod: &str, key: &str) -> String {
    s.annotations
        .get(&("Pod".to_string(), ns.to_string(), pod.to_string()))
        .and_then(|a| a.iter().find(|(k, _)| k == key))
        .map(|(_, v)| v.clone())
        .unwrap_or_default()
}

/// 在跑、声明了这个技能的 Agent（`skill` 为空时是所有声明了技能的）
pub fn find(s: &State, ns: Option<&str>, skill: &str) -> Vec<String> {
    let mut out = Vec::new();
    for t in s.tasks.values() {
        if ns.is_some_and(|n| n != t.meta.namespace) {
            continue;
        }
        if !matches!(t.phase, Phase::Running | Phase::Pending) {
            continue;
        }
        let sk = skills_of(s, &t.meta.namespace, &t.meta.name);
        if sk.is_empty() || !(skill.is_empty() || sk.iter().any(|x| x == skill)) {
            continue;
        }
        out.push(
            Obj::new()
                .s("pod", &t.meta.name)
                .s("namespace", &t.meta.namespace)
                .raw("skills", &json::str_arr(&sk))
                .s(
                    "description",
                    &annotation(s, &t.meta.namespace, &t.meta.name, DESCRIPTION),
                )
                .s("phase", &format!("{:?}", t.phase))
                .s("node", t.node.as_deref().unwrap_or(""))
                .finish(),
        );
    }
    out
}

// ------------------------------------------------------------------ 节点的请求

/// 节点发来的 `BUS` 和 `DELEGATE`（网关拿着状态锁调用）
pub fn on_request(s: &mut State, st: &Shared, node: &str, m: &Msg, tx: &mpsc::Sender<String>) {
    let Some(task) = m.get_u64("task") else {
        return;
    };
    let err = |e: &str| {
        let _ = tx.send(
            Line::new("ANSWER")
                .num("task", task)
                .text("error", e)
                .finish(),
        );
    };
    let Some(t) = s
        .tasks
        .get(&task)
        .filter(|t| t.node.as_deref() == Some(node) && t.phase == Phase::Running)
    else {
        return err("task is not running on this node");
    };
    let (ns, pod) = (t.meta.namespace.clone(), t.meta.name.clone());
    let caps = t.spec.caps.clone();
    if m.verb == "DELEGATE" {
        if !caps.iter().any(|c| c == "delegate") {
            return err("capability denied: delegate needs cap 'delegate'");
        }
        return delegate(s, st, node, task, m, tx);
    }
    if !caps.iter().any(|c| c == "bus") {
        return err("capability denied: the bus needs cap 'bus'");
    }
    let op = m.get("op").unwrap_or("");
    let topic = m.get_text("topic").unwrap_or_default();
    let text = m.get_text("text").unwrap_or_default();
    let ms = m.get_u64("ms").unwrap_or(30_000).clamp(1, 3_600_000);
    let r: Result<Option<String>, String> = match op {
        "pub" => publish(s, &ns, &topic, &pod, &text, "").map(|_| Some(String::new())),
        "sub" => subscribe(s, &ns, &topic, &pod).map(|_| Some(String::new())),
        "recv" => {
            if !valid_topic(&topic) {
                Err(format!("bad topic name {topic:?}"))
            } else {
                let _ = subscribe(s, &ns, &topic, &pod);
                match take_next(s, &ns, &topic, &pod) {
                    Some(msg) => Ok(Some(msg.json(&topic))),
                    None => {
                        waiters().push(Waiter {
                            ns: ns.clone(),
                            topic: topic.clone(),
                            pod: pod.clone(),
                            task,
                            node: node.to_string(),
                            tx: tx.clone(),
                            deadline: Instant::now() + Duration::from_millis(ms),
                            inbox: false,
                            ms,
                            lane: crate::lanes::current(),
                        });
                        Ok(None)
                    }
                }
            }
        }
        "request" | "handoff" => {
            let topic = if op == "handoff" {
                // 交给会这个技能的 Agent：先看有没有
                if find(s, Some(&ns), &topic).is_empty() {
                    return err(&format!(
                        "no running agent in namespace {ns} offers skill {topic:?} (annotation {SKILLS})"
                    ));
                }
                format!("skill/{topic}")
            } else {
                topic
            };
            let seq = m.get_u64("seq").unwrap_or(0);
            let inbox = format!("_inbox/{pod}/{task}-{seq}");
            // 节点重发同一个请求（控制面重启）：回信地址一样，不再发一遍
            let resent = waiters().iter().any(|w| w.task == task && w.topic == inbox)
                || offset(s, &ns, &inbox, &pod).is_some();
            if !resent {
                if let Err(e) = publish(s, &ns, &topic, &pod, &text, &inbox) {
                    return err(&e);
                }
            }
            let _ = crate::memory::put(s, &scope(&ns), &off_key(&inbox, &pod), "0", quota());
            match take_next(s, &ns, &inbox, &pod) {
                Some(msg) => {
                    crate::memory::clear_history(s, &scope(&ns), &inbox);
                    Ok(Some(msg.data))
                }
                None => {
                    let ms = if op == "handoff" { 120_000 } else { ms };
                    waiters().retain(|w| !(w.task == task && w.topic == inbox));
                    waiters().push(Waiter {
                        ns: ns.clone(),
                        topic: inbox,
                        pod: pod.clone(),
                        task,
                        node: node.to_string(),
                        tx: tx.clone(),
                        deadline: Instant::now() + Duration::from_millis(ms),
                        inbox: true,
                        ms,
                        lane: crate::lanes::current(),
                    });
                    Ok(None)
                }
            }
        }
        "reply" => {
            // text 是收到的消息（映射的 JSON），回答在 data
            let to = Json::parse(&topic)
                .ok()
                .and_then(|j| j.get("reply").and_then(Json::str).map(String::from))
                .unwrap_or(topic.clone());
            if !to.starts_with("_inbox/") {
                Err("reply: the message has no reply address (it was not sent with request or handoff)".into())
            } else {
                publish(s, &ns, &to, &pod, &text, "").map(|_| Some(String::new()))
            }
        }
        "agents" => Ok(Some(json::arr(find(s, Some(&ns), &topic)))),
        other => Err(format!("unknown bus operation {other:?}")),
    };
    match r {
        Ok(Some(t)) => s.send_after_commit(node, answer_text(task, &t)),
        Ok(None) => {}
        Err(e) => err(&e),
    }
}

// ------------------------------------------------------------------ 委派

/// 子 Pod 的名字：`<父>-d<调用编号>`（同一个调用重发时是同一个）
fn child_name(parent: &str, seq: u64) -> String {
    let suffix = format!("-d{seq}");
    let mut base: String = parent.chars().take(63 - suffix.len()).collect();
    while base.ends_with('-') {
        base.pop();
    }
    format!("{base}{suffix}")
}

/// 父 Pod 的 Pod 预算还剩多少：（美元，token），没有 Pod 预算是 None
fn remaining(
    s: &State,
    ns: &str,
    pod: &str,
    cfg: &crate::modelcfg::Config,
) -> (Option<f64>, Option<u64>) {
    let l = s
        .model_usage
        .get(&crate::hstore::pod_key(ns, pod))
        .cloned()
        .unwrap_or_default();
    (
        cfg.pod_budget_usd.map(|b| (b - l.total.cost).max(0.0)),
        cfg.pod_budget_tokens
            .map(|b| b.saturating_sub(l.total.tokens())),
    )
}

#[allow(clippy::too_many_arguments)]
fn delegate(s: &mut State, st: &Shared, node: &str, task: u64, m: &Msg, tx: &mpsc::Sender<String>) {
    let err = |e: &str| {
        let _ = tx.send(
            Line::new("ANSWER")
                .num("task", task)
                .text("error", &format!("delegate: {e}"))
                .finish(),
        );
    };
    let parent = s.tasks[&task].clone();
    let (ns, pname) = (parent.meta.namespace.clone(), parent.meta.name.clone());
    let seq = m.get_u64("seq").unwrap_or(0);
    let name = child_name(&pname, seq);
    if s.find_pod(&ns, &name).is_none() {
        let goal = m.get_text("goal").unwrap_or_default();
        let opts = Json::parse(&m.get_text("opts").unwrap_or_else(|| "{}".into()))
            .unwrap_or(Json::Obj(vec![]));
        let depth: u32 = parent
            .meta
            .labels
            .iter()
            .find(|(k, _)| k == "agent.ak.dev/depth")
            .and_then(|(_, v)| v.parse().ok())
            .unwrap_or(0);
        if depth + 1 > MAX_DELEGATE_DEPTH {
            return err(&format!(
                "delegation can be nested at most {MAX_DELEGATE_DEPTH} deep"
            ));
        }
        // 能力：只能是父 Pod 有的
        let mut caps: Vec<String> = match opts.get("caps").and_then(Json::arr) {
            Some(a) => a.iter().filter_map(|c| c.str().map(String::from)).collect(),
            None => parent.spec.caps.clone(),
        };
        if let Some(c) = caps.iter().find(|c| !parent.spec.caps.contains(c)) {
            return err(&format!(
                "the parent pod does not have cap {c:?}, so its delegate cannot get it"
            ));
        }
        if !caps.iter().any(|c| c == "ask") {
            caps.push("ask".into());
            if !parent.spec.caps.iter().any(|c| c == "ask") {
                return err("a delegate runs an agent loop, which needs cap \"ask\"");
            }
        }
        // 预算：不超过父 Pod 还剩的
        let cfg = match crate::modelcfg::resolve(s, task) {
            Ok(c) => c,
            Err(e) => return err(&format!("model config: {e}")),
        };
        let (rem_usd, rem_tok) = remaining(s, &ns, &pname, &cfg);
        let want_usd = opts.get("budgetUSD").and_then(|v| match v {
            Json::Num(n) => Some(*n),
            _ => None,
        });
        let want_tok = opts.get("budgetTokens").and_then(Json::u64);
        if rem_usd.is_some_and(|r| r <= 0.0) || rem_tok == Some(0) {
            return err("the parent pod's budget is used up");
        }
        let usd = match (want_usd, rem_usd) {
            (Some(w), Some(r)) => Some(w.min(r)),
            (w, r) => w.or(r),
        };
        let tok = match (want_tok, rem_tok) {
            (Some(w), Some(r)) => Some(w.min(r)),
            (w, r) => w.or(r),
        };
        let mut budgets = Vec::new();
        if let Some(u) = usd {
            budgets.push(format!("pod/total/usd={u}"));
        }
        if let Some(t) = tok {
            budgets.push(format!("pod/total/tokens={t}"));
        }
        let mut spec = (*parent.spec).clone();
        spec.caps = caps;
        spec.src = match opts.get("program").and_then(Json::str) {
            Some(p) => p.to_string(),
            None => {
                let mut lit = String::from("\"");
                for c in goal.chars() {
                    match c {
                        '"' => lit.push_str("\\\""),
                        '\\' => lit.push_str("\\\\"),
                        '\n' => lit.push_str("\\n"),
                        c => lit.push(c),
                    }
                }
                lit.push('"');
                format!("{lit} agent emit")
            }
        };
        spec.env.push(crate::state::EnvVar::Value {
            name: "AK_GOAL".into(),
            value: goal.clone(),
        });
        spec.env.push(crate::state::EnvVar::Value {
            name: "AK_PARENT".into(),
            value: pname.clone(),
        });
        let mut labels = vec![
            (PARENT.to_string(), pname.clone()),
            ("agent.ak.dev/depth".to_string(), (depth + 1).to_string()),
        ];
        if opts.get("keep").and_then(Json::bool) == Some(true) {
            labels.push(("agent.ak.dev/keep".into(), "true".into()));
        }
        let meta = crate::state::Meta {
            name: name.clone(),
            namespace: ns.clone(),
            labels,
            owner: None,
            uid: String::new(),
            owner_uid: String::new(),
        };
        if let Err(e) = s.create_pod(meta, spec) {
            return err(&e.trim_start_matches("FORBIDDEN:").to_string());
        }
        // 模型的配置跟父 Pod 一样（注解），再加上委派的预算、步数和工具
        let key = ("Pod".to_string(), ns.clone(), pname.clone());
        let mut ann: Vec<(String, String)> = s
            .annotations
            .get(&key)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|(k, _)| k.starts_with(crate::modelcfg::ANN))
            .collect();
        if !budgets.is_empty() {
            ann.retain(|(k, _)| k != "model.ak.dev/budgets");
            ann.push(("model.ak.dev/budgets".into(), budgets.join(",")));
        }
        if let Some(n) = opts.get("maxSteps").and_then(Json::u64) {
            ann.retain(|(k, _)| k != "model.ak.dev/max-steps");
            ann.push(("model.ak.dev/max-steps".into(), n.to_string()));
        }
        if let Some(t) = opts.get("tools").and_then(Json::str) {
            ann.retain(|(k, _)| k != "model.ak.dev/tools");
            ann.push(("model.ak.dev/tools".into(), t.to_string()));
        }
        if !ann.is_empty() {
            s.annotations
                .insert(("Pod".to_string(), ns.clone(), name.clone()), ann);
        }
        let obj = s.tasks.get(&task).map(crate::state::ObjRef::pod);
        s.event_for(
            obj,
            node,
            "agent",
            "agent.delegate",
            &format!(
                "{ns}/{pname} delegated to {name}{}: {}",
                usd.map(|u| format!(" (budget ${u:.4})"))
                    .unwrap_or_default(),
                crate::model::clip(&goal, 160)
            ),
        );
    }
    // 等子 Pod 跑完（另开线程，不拿着状态锁）；等的时候给父 Pod 现在的节点发 KEEPALIVE。
    // 同一个委派只有一个线程在等（节点重发时不再开一个），回答发给父 Pod 现在所在的节点
    if !delegating().insert((task, seq)) {
        return;
    }
    let (st, ns, pname, name) = (st.clone(), ns, pname, name);
    let _ = tx;
    // 委派的是任务里的一条线（并行的工具调用）：回答和 KEEPALIVE 带上它的 `lane=`（lanes.rs）
    let lane = crate::lanes::current();
    std::thread::spawn(move || {
        let mut last = Instant::now();
        let answer = |s: &mut State, line: String| {
            let node = s
                .tasks
                .get(&task)
                .and_then(|t| t.node.clone())
                .unwrap_or_default();
            let line = match lane {
                Some((t, k)) => crate::lanes::tag(line, t, k),
                None => line,
            };
            s.send_after_commit(&node, line);
        };
        loop {
            std::thread::sleep(Duration::from_millis(200));
            let mut s = st.lock().unwrap();
            // 父 Pod 不在跑了：不等了
            let parent_ok = s
                .tasks
                .get(&task)
                .is_some_and(|t| matches!(t.phase, Phase::Running | Phase::Pending));
            if !parent_ok {
                break;
            }
            let Some(cid) = s.find_pod(&ns, &name) else {
                let l = Line::new("ANSWER")
                    .num("task", task)
                    .text("error", &format!("delegate: pod {ns}/{name} was deleted"));
                answer(&mut s, l.finish());
                break;
            };
            let c = &s.tasks[&cid];
            if matches!(c.phase, Phase::Succeeded | Phase::Failed) {
                let ok = c.phase == Phase::Succeeded;
                let out = c.output.trim_end().to_string();
                let keep = c.meta.labels.iter().any(|(k, _)| k == "agent.ak.dev/keep");
                // 子 Pod 的用量记回父 Pod 的账本（父 Pod 的预算管着它委派出去的）
                let used = s
                    .model_usage
                    .get(&crate::hstore::pod_key(&ns, &name))
                    .map(|l| l.total.clone())
                    .unwrap_or_default();
                if used.calls > 0 {
                    let now = crate::state::unix_now();
                    s.model_usage
                        .entry(crate::hstore::pod_key(&ns, &pname))
                        .or_default()
                        .add(&used, now);
                }
                if !keep {
                    s.delete_pod(cid);
                }
                let l = Line::new("ANSWER").num("task", task);
                let line = if ok {
                    l.text(
                        "text",
                        &crate::model::clip(&out, crate::harness::MAX_ANSWER),
                    )
                } else {
                    l.text(
                        "error",
                        &format!("delegate {name} failed: {}", crate::model::clip(&out, 500)),
                    )
                };
                answer(&mut s, line.finish());
                break;
            }
            if last.elapsed() >= Duration::from_secs(20) {
                last = Instant::now();
                let node = s
                    .tasks
                    .get(&task)
                    .and_then(|t| t.node.clone())
                    .unwrap_or_default();
                if let Some(n) = s.nodes.get(&node) {
                    let l = Line::new("KEEPALIVE").num("task", task).finish();
                    n.send(match lane {
                        Some((t, k)) => crate::lanes::tag(l, t, k),
                        None => l,
                    });
                }
            }
        }
        delegating().remove(&(task, seq));
    });
}

fn delegating() -> std::sync::MutexGuard<'static, std::collections::BTreeSet<(u64, u64)>> {
    static D: OnceLock<Mutex<std::collections::BTreeSet<(u64, u64)>>> = OnceLock::new();
    D.get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// 检查点恢复后重放到一个“开始了没报结果”的委派 / 请求：子 Pod 还在、回信地址还在就能接着等
pub fn resumable(s: &State, task: u64, seq: u64, tool: &str) -> bool {
    let Some(t) = s.tasks.get(&task) else {
        return false;
    };
    let (ns, pod) = (&t.meta.namespace, &t.meta.name);
    match tool {
        "delegate" => s.find_pod(ns, &child_name(pod, seq)).is_some(),
        "request" | "handoff" => {
            offset(s, ns, &format!("_inbox/{pod}/{task}-{seq}"), pod).is_some()
        }
        _ => false,
    }
}

/// 父 Pod 删掉时：它委派出去的子 Pod 一起删（`hstore::on_pod_deleted` 调用）
pub fn on_pod_deleted(s: &mut State, ns: &str, pod: &str) {
    let kids: Vec<u64> = s
        .tasks
        .values()
        .filter(|t| {
            t.meta.namespace == ns && t.meta.labels.iter().any(|(k, v)| k == PARENT && v == pod)
        })
        .map(|t| t.id)
        .collect();
    for id in kids {
        s.delete_pod(id);
    }
}

// ------------------------------------------------------------------ API

/// RBAC：`/agents` 是 `ak.agent` 组的 `agents`，`/bus/<ns>[/<主题>]` 是 `bus`
pub fn attr(
    req: &crate::api::Req,
    segs: &[&str],
) -> Option<(&'static str, Option<String>, &'static str)> {
    let resource = match segs.first() {
        Some(&"agents") => "agents",
        Some(&"bus") => "bus",
        _ => return None,
    };
    let ns = if resource == "agents" {
        req.query.get("namespace").cloned()
    } else {
        segs.get(1).map(|x| x.to_string())
    };
    let verb = match (req.method.as_str(), segs.len()) {
        ("GET", 1) => "list",
        ("GET", _) => "get",
        ("POST", _) => "create",
        _ => "unknown",
    };
    Some((resource, ns, verb))
}

pub fn route(req: &crate::api::Req, st: &Shared, text: bool) -> Option<crate::api::Resp> {
    use crate::api::Resp;
    let segs: Vec<&str> = req
        .path
        .trim_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    let q = |k: &str| req.query.get(k).map(String::as_str);
    Some(match (req.method.as_str(), segs.as_slice()) {
        ("GET", ["agents"]) => {
            let s = st.lock().unwrap();
            let items = find(&s, q("namespace"), q("skill").unwrap_or(""));
            if text {
                let mut o = format!(
                    "{:<16} {:<28} {:<10} {:<12} {:<28} {}\n",
                    "NAMESPACE", "POD", "PHASE", "NODE", "SKILLS", "DESCRIPTION"
                );
                for i in &items {
                    let j = Json::parse(i).unwrap_or(Json::Null);
                    let g = |k: &str| j.get(k).and_then(Json::str).unwrap_or("").to_string();
                    let sk: Vec<String> = j
                        .get("skills")
                        .and_then(Json::arr)
                        .unwrap_or(&[])
                        .iter()
                        .filter_map(|x| x.str().map(String::from))
                        .collect();
                    o.push_str(&format!(
                        "{:<16} {:<28} {:<10} {:<12} {:<28} {}\n",
                        g("namespace"),
                        g("pod"),
                        g("phase"),
                        g("node"),
                        sk.join(","),
                        g("description")
                    ));
                }
                Resp::text(o)
            } else {
                Resp::json(200, json::arr(items))
            }
        }
        ("GET", ["bus", ns]) => {
            let s = st.lock().unwrap();
            let topics: Vec<String> = s
                .memory
                .get(&scope(ns))
                .map(|m| {
                    // 主题：有消息的，加上只有人订阅、还没有消息的
                    let mut names: std::collections::BTreeSet<&str> =
                        m.history.keys().map(String::as_str).collect();
                    for k in m.keys.keys() {
                        if let Some(rest) = k.strip_prefix("off/") {
                            names.insert(rest.split('\u{1}').next().unwrap_or(rest));
                        }
                    }
                    names
                        .into_iter()
                        .filter(|t| !t.starts_with("_inbox/"))
                        .map(|t| {
                            // 订阅者：读到哪里按 Pod 记着的（工作队列是共用的一个位置，没有名单）
                            let pre = format!("off/{t}\u{1}");
                            let subs: Vec<String> = m
                                .keys
                                .range(pre.clone()..)
                                .take_while(|(k, _)| k.starts_with(&pre))
                                .map(|(k, _)| json::esc(&k[pre.len()..]))
                                .collect();
                            Obj::new()
                                .s("topic", t)
                                .n("messages", m.history.get(t).map_or(0, Vec::len))
                                .n("last", last_id(&s, ns, t))
                                .b("queue", is_queue(t))
                                .raw("subscribers", &json::arr(subs))
                                .finish()
                        })
                        .collect()
                })
                .unwrap_or_default();
            Resp::json(200, json::arr(topics))
        }
        ("GET", ["bus", ns, topic @ ..]) => {
            let topic = topic.join("/");
            let s = st.lock().unwrap();
            let msgs = messages(&s, ns, &topic);
            Resp::json(200, json::arr(msgs.iter().map(|m| m.json(&topic))))
        }
        ("POST", ["bus", ns, topic @ ..]) => {
            // 集群外的 Agent 也能往总线上发（发件人是认证过的用户）
            let topic = topic.join("/");
            let from = req
                .user
                .as_ref()
                .map(|u| format!("user:{}", u.name))
                .unwrap_or_else(|| "user:anonymous".into());
            let mut s = st.lock().unwrap();
            match publish(&mut s, ns, &topic, &from, &req.body, "") {
                Ok(id) => Resp::json(201, Obj::new().s("topic", &topic).n("id", id).finish()),
                Err(e) => Resp::err(400, &e),
            }
        }
        _ => return None,
    })
}

/// 测试用：现在有几个等着的
#[doc(hidden)]
pub fn waiting() -> usize {
    waiters().len()
}

#[doc(hidden)]
pub fn topics(s: &State, ns: &str) -> BTreeMap<String, usize> {
    s.memory
        .get(&scope(ns))
        .map(|m| {
            m.history
                .iter()
                .map(|(k, v)| (k.clone(), v.len()))
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fan_out_queues_and_offsets() {
        let mut s = State::default();
        subscribe(&mut s, "t", "news", "a").unwrap();
        subscribe(&mut s, "t", "news", "b").unwrap();
        publish(&mut s, "t", "news", "p", "one", "").unwrap();
        publish(&mut s, "t", "news", "p", "two", "").unwrap();
        // 每个订阅者各收一份，按顺序
        assert_eq!(take_next(&mut s, "t", "news", "a").unwrap().data, "one");
        assert_eq!(take_next(&mut s, "t", "news", "a").unwrap().data, "two");
        assert!(take_next(&mut s, "t", "news", "a").is_none());
        assert_eq!(take_next(&mut s, "t", "news", "b").unwrap().data, "one");
        // 晚来的订阅者从现在开始
        subscribe(&mut s, "t", "news", "c").unwrap();
        assert!(take_next(&mut s, "t", "news", "c").is_none());
        // 工作队列：一条只给一个
        subscribe(&mut s, "t", "skill/sum", "w1").unwrap();
        subscribe(&mut s, "t", "skill/sum", "w2").unwrap();
        publish(&mut s, "t", "skill/sum", "p", "job", "_inbox/p/1-1").unwrap();
        let m = take_next(&mut s, "t", "skill/sum", "w1").unwrap();
        assert_eq!(m.reply, "_inbox/p/1-1");
        assert!(take_next(&mut s, "t", "skill/sum", "w2").is_none());
        assert!(publish(&mut s, "t", "bad topic", "p", "x", "").is_err());
        assert!(publish(&mut s, "t", "x", "p", &"y".repeat(70_000), "").is_err());
        // 命名空间分开
        assert!(take_next(&mut s, "other", "news", "a").is_none());
        assert_eq!(child_name(&"p".repeat(70), 12).len(), 63);
    }
}
