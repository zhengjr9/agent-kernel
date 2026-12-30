//! Agent harness（模型这一侧）：`ask` / `chat` / `agent` 三种工具在控制面的实现。
//!
//! - `ask`：一问一答（老接口，没有配置时行为和以前一样：`AK_LLM_CMD` 或模拟答案）；
//! - `chat`：多轮对话，历史按 (Pod, 会话名) 存，超过上下文窗口时丢掉或总结最早的几轮；
//! - `agent`：模型驱动的循环。Pod 声明模型能调哪些工具（内置工具、Pod 程序里导出的词、MCP 服务器），
//!   akd 把它们作为 function/tool 定义发给模型；模型要调工具时 akd 发 `TOOLCALL` 给 Pod 所在的节点，
//!   节点按任务的权限检查、经 tool.call Hook 执行（NetworkPolicy、卷的挂载表照常生效），结果送回模型，
//!   直到模型给出答案、或者到了步数 / 预算上限。
//!
//! 每次调用都记账（token、按配置的价格算的费用）、检查命名空间、Pod 和模型的预算（累计、按天、按月）、
//! 按命名空间限速，每一步记进 Pod 的执行记录（`/transcripts/<ns>/<pod>`），指标在 `/metrics`。
//!
//! **持久化**（见 `hstore.rs`）：会话、执行记录、用量账本、限速窗口和进行中的请求都在 `State` 里，
//! 随 `state.json` 持久化、随高可用复制，akd 重启或切换主副本以后还在（预算不会重置）。
//! 只有指标（Prometheus 计数器）、等节点回答的通道和正在跑的线程在内存里。
//!
//! **接着做**：节点在 akd 重启或换了主副本以后重新注册，把还在等回答的请求再发一遍（带同一个
//! `seq=`）。akd 认出持久状态里的同一个请求：已经做完的直接回答案；没做完的 Agent 循环从最后一步接着做：
//! - 每次模型回答以后，循环的消息和这一轮要做的工具调用记下来；
//! - **有副作用**的工具调用（`kv!`、`notify`、`call`、非 GET 的 `http` / `k8s_api`、`file!`、`file-`、
//!   `tcp`、`udp`、Pod 导出的词、MCP 工具）发给节点之前，先把“已经发出”这件事落盘（高可用时等多数副本
//!   提交），拿到结果以后再记下结果；
//! - 恢复时：有结果的调用不再做；没发出去的照常做；**发出去了却没有结果**的，读的工具再做一次，
//!   有副作用的绝不再做，循环以“结果未知”的错误结束（`outcome unknown: …`，事件
//!   `agent.outcome-unknown`），程序可以用 `try` 接住自己决定（和 `checkpoint.rs` 的幂等键是同一个规则）；
//! - 模型调用本身没有副作用：恢复时最后一次没记下回答的模型调用再调一次（费用照算）。
use crate::hstore::{self, Loop, Step, ToolCall, Usage};
use crate::json::{esc, Json, Obj};
use crate::model::{self, Block, Failure, Message, Reply, Request, Role, ToolSpec};
use crate::modelcfg::Config;
use crate::state::State;
use crate::Shared;
use ak_proto::{Line, Msg};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

/// 回给程序的答案最长多少字节（AgentScript 的字符串上限是 4096）
pub const MAX_ANSWER: usize = 3500;
/// 送回模型的一个工具结果最长多少字节
const MAX_TOOL_RESULT: usize = 16 * 1024;
/// 一个工具参数最长多少字节（节点上是 AgentScript 字符串）
const MAX_ARG: usize = 4000;
const TOOL_TIMEOUT: Duration = Duration::from_secs(300);
const KEEPALIVE_EVERY: Duration = Duration::from_secs(30);
const DEFAULT_AGENT_SYSTEM: &str = "You are an agent running inside the AI-native agent kernel. \
Use the provided tools when they help with the task. When you are done, reply with the final answer only.";
/// 本副本不再是同一任期的主副本：请求不再往下做，也不回答（节点会连到新的主副本重发）
const LOST: &str = "the control plane is no longer the leader";
/// Pod 重新调度到了别的节点（节点掉线）：这个线程停下，不回答、不记结果；新节点从检查点接着跑、
/// 重发同一个请求时从持久状态接着做
const MOVED: &str = "the pod moved to another node";

// ------------------------------------------------------------------ 内存里的状态

/// 一个 Pod（发请求的任务）
#[derive(Debug, Clone)]
pub struct Pod {
    pub id: u64,
    pub ns: String,
    pub name: String,
    pub node: String,
    pub caps: Vec<String>,
    /// NetworkPolicy 出站白名单（MCP 连接按它检查）
    pub egress: Option<String>,
    /// 开始时的任期：只在还是这个任期的主副本时改状态（见 `hstore::writable`）
    pub epoch: u64,
}

const BUCKETS: [f64; 11] = [0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0, 120.0];

#[derive(Default, Clone)]
struct Hist {
    counts: [u64; 11],
    sum: f64,
    n: u64,
}

impl Hist {
    fn add(&mut self, secs: f64) {
        for (i, b) in BUCKETS.iter().enumerate() {
            if secs <= *b {
                self.counts[i] += 1;
            }
        }
        self.sum += secs;
        self.n += 1;
    }
}

/// Prometheus 计数器：进程内的（akd 重启后从零开始，和别的 Prometheus 计数器一样）。
/// 用量和预算按的是持久的账本（`hstore::Ledger`），不是这里。
#[derive(Default)]
struct Metrics {
    /// (命名空间, provider, model, outcome)
    calls: BTreeMap<(String, String, String, String), u64>,
    /// (命名空间, provider, 错误类别)
    errors: BTreeMap<(String, String, String), u64>,
    /// (provider, 错误类别)
    retries: BTreeMap<(String, String), u64>,
    /// (命名空间, provider, model, 方向)
    tokens: BTreeMap<(String, String, String, String), u64>,
    /// (命名空间, provider, model)
    cost: BTreeMap<(String, String, String), f64>,
    /// (provider, model)
    latency: BTreeMap<(String, String), Hist>,
    /// (命名空间, 工具, outcome)
    tools: BTreeMap<(String, String, String), u64>,
    /// (命名空间, 种类, outcome)
    runs: BTreeMap<(String, String, String), u64>,
    budget_refusals: BTreeMap<String, u64>,
    rate_limited: BTreeMap<String, u64>,
    /// 接着做的请求（akd 重启或切换主副本以后）、回了缓存答案的请求、结果未知的工具调用
    resumed: BTreeMap<(String, String), u64>,
    replayed: BTreeMap<(String, String), u64>,
    outcome_unknown: BTreeMap<String, u64>,
}

/// 一个正在进行的请求：节点重新注册后会把请求再发一遍，这时只换掉回答的连接
struct Inflight {
    tx: Arc<Mutex<mpsc::Sender<String>>>,
    /// 请求是从哪个节点来的（Pod 重新调度以后新节点会重发同一个请求）
    node: String,
}

/// (任务, 动词, 调用编号, 内容的哈希)
type ReqKey = (u64, String, Option<u64>, u64);

#[derive(Default)]
struct Harness {
    metrics: Metrics,
    /// (任务, 调用编号) → 等节点回 TOOLRESULT 的一方
    pending: BTreeMap<(u64, u64), mpsc::Sender<(bool, String)>>,
    inflight: BTreeMap<ReqKey, Inflight>,
    /// 正在跑 Agent 循环的任务（一个任务同时只跑一个）
    agents: std::collections::BTreeSet<u64>,
}

/// 锁的顺序：先 `State`（`st.lock()`）后这里，拿着这里的锁时不去拿 `State` 的锁。
fn h() -> std::sync::MutexGuard<'static, Harness> {
    static H: OnceLock<Mutex<Harness>> = OnceLock::new();
    H.get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn trace_id() -> String {
    use ring::rand::SecureRandom;
    let mut b = [0u8; 8];
    let _ = ring::rand::SystemRandom::new().fill(&mut b);
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn clip_answer(s: &str) -> String {
    let s = s.trim_end();
    if s.len() <= MAX_ANSWER {
        return s.to_string();
    }
    model::clip(s, MAX_ANSWER - 4)
}

/// 记一步执行记录（不再是主副本时不记）
fn record(st: &Shared, pod: &Pod, step: Step) {
    let mut s = st.lock().unwrap();
    if !hstore::writable(&s, pod.epoch) {
        return;
    }
    let lim = hstore::limits(&s);
    hstore::record_step(&mut s, &pod.ns, &pod.name, step, &lim);
}

fn step(pod: &Pod, trace: &str, kind: &str, name: &str, detail: String) -> Step {
    Step {
        seq: 0,
        ts: crate::state::unix_now(),
        trace: trace.into(),
        task: pod.id,
        kind: kind.into(),
        name: name.into(),
        detail,
        input_tokens: 0,
        output_tokens: 0,
        cost: 0.0,
        latency_ms: 0,
        ok: true,
    }
}

/// 往 Pod 的实时输出里加一段（kubectl logs -f / attach 能看到）。
fn live(st: &Shared, id: u64, text: &str) {
    let mut s = st.lock().unwrap();
    let before = s.stdio.get(&id).map(|x| x.live.len()).unwrap_or(0);
    crate::stdio::on_out(&mut s, id, text);
    if let Some(x) = s.stdio.get_mut(&id) {
        x.model += x.live.len().saturating_sub(before);
    }
}

/// 这个请求还能不能往下做：不再是主副本（[`LOST`]）、Pod 重新调度了（[`MOVED`]）、Pod 没了
fn liveness(st: &Shared, pod: &Pod) -> Result<(), String> {
    use crate::state::Phase;
    let s = st.lock().unwrap();
    if !hstore::writable(&s, pod.epoch) {
        return Err(LOST.into());
    }
    match s.tasks.get(&pod.id) {
        Some(t) if t.phase == Phase::Running && t.node.as_deref() == Some(pod.node.as_str()) => {
            Ok(())
        }
        Some(t)
            if matches!(t.phase, Phase::Running | Phase::Pending)
                && t.node.as_deref() != Some(pod.node.as_str()) =>
        {
            Err(MOVED.into())
        }
        _ => Err("the pod is no longer running".into()),
    }
}

// ------------------------------------------------------------------ 预算、限速、记账

fn check_budget(st: &Shared, pod: &Pod, cfg: &Config) -> Result<(), String> {
    let s = st.lock().unwrap();
    if !hstore::writable(&s, pod.epoch) {
        return Err(LOST.into());
    }
    hstore::check_budget(&s, &pod.ns, &pod.name, cfg)
}

/// 每个命名空间每分钟最多 `per_min` 次：满了就等（最多到 `deadline`）。窗口随状态持久化。
fn rate_limit(st: &Shared, pod: &Pod, per_min: u32, deadline: Instant) -> Result<(), String> {
    if per_min == 0 {
        return Ok(());
    }
    let ns = pod.ns.as_str();
    let mut counted = false;
    loop {
        let wait = {
            let mut s = st.lock().unwrap();
            if !hstore::writable(&s, pod.epoch) {
                return Err(LOST.into());
            }
            match hstore::rate_take(&mut s, ns, per_min, hstore::now_ms()) {
                None => return Ok(()),
                Some(ms) => Duration::from_millis(ms),
            }
        };
        if !counted {
            counted = true;
            *h().metrics.rate_limited.entry(ns.to_string()).or_default() += 1;
        }
        if Instant::now() + wait > deadline {
            return Err(format!(
                "model rate limit: namespace {ns} is limited to {per_min} calls per minute"
            ));
        }
        thread::sleep(wait.min(Duration::from_millis(500)));
    }
}

/// 每个命名空间每分钟最多 `per_min` 个 token：按估算的输入占位，满了就等（最多到 `deadline`）。
/// 返回占位的时间（回来以后按实际用量改），不限时是 None
fn token_limit(
    st: &Shared,
    pod: &Pod,
    per_min: u64,
    want: u64,
    deadline: Instant,
) -> Result<Option<u64>, String> {
    if per_min == 0 {
        return Ok(None);
    }
    let ns = pod.ns.as_str();
    let mut counted = false;
    loop {
        let now = hstore::now_ms();
        let wait = {
            let mut s = st.lock().unwrap();
            if !hstore::writable(&s, pod.epoch) {
                return Err(LOST.into());
            }
            match hstore::token_take(&mut s, ns, per_min, want, now)? {
                None => return Ok(Some(now)),
                Some(ms) => Duration::from_millis(ms),
            }
        };
        if !counted {
            counted = true;
            *h().metrics.rate_limited.entry(ns.to_string()).or_default() += 1;
        }
        if Instant::now() + wait > deadline {
            return Err(format!(
                "model rate limit: namespace {ns} is limited to {per_min} tokens per minute"
            ));
        }
        thread::sleep(wait.min(Duration::from_millis(500)));
    }
}

fn cost_of(cfg: &Config, r: &Reply) -> f64 {
    (r.input_tokens as f64 * cfg.price_in + r.output_tokens as f64 * cfg.price_out) / 1e6
}

/// 记一次调用的用量（命名空间、Pod、模型三个账本），然后落盘：akd 马上重启也不会把这次调用忘掉
/// （预算用完了重启以后还是用完的）。不再是主副本时返回 `LOST`。
fn charge(st: &Shared, pod: &Pod, cfg: &Config, u: &Usage) -> Result<(), String> {
    {
        let mut s = st.lock().unwrap();
        if !hstore::writable(&s, pod.epoch) {
            return Err(LOST.into());
        }
        hstore::charge(
            &mut s,
            &pod.ns,
            &pod.name,
            cfg.ep.provider.name(),
            &cfg.ep.model,
            u,
        );
    }
    if !hstore::durable(st) && !hstore::writable(&st.lock().unwrap(), pod.epoch) {
        return Err(LOST.into());
    }
    Ok(())
}

/// 调一次模型：预算、限速、流式输出、重试、记账、指标、执行记录都在这里。
#[allow(clippy::too_many_arguments)]
fn model_call(
    st: &Shared,
    pod: &Pod,
    cfg: &Config,
    trace: &str,
    kind: &str,
    system: Option<&str>,
    messages: &[Message],
    tools: &[ToolSpec],
) -> Result<Reply, String> {
    let prov = cfg.ep.provider.name().to_string();
    let mdl = cfg.ep.model.clone();
    if let Err(e) = check_budget(st, pod, cfg) {
        if e == LOST {
            return Err(e);
        }
        *h().metrics
            .budget_refusals
            .entry(pod.ns.clone())
            .or_default() += 1;
        let mut s = step(pod, trace, "error", kind, e.clone());
        s.ok = false;
        record(st, pod, s);
        st.lock()
            .unwrap()
            .event(&pod.node, &format!("task:{}", pod.id), "model.budget", &e);
        return Err(e);
    }
    let deadline = Instant::now() + cfg.ep.timeout;
    if let Err(e) = rate_limit(st, pod, cfg.rate_per_min, deadline) {
        if e != LOST {
            let mut s = step(pod, trace, "error", kind, e.clone());
            s.ok = false;
            record(st, pod, s);
        }
        return Err(e);
    }
    // 按 token 限速：先按估算的输入占位
    let est_in = crate::tokens::count_request(&cfg.ep.model, system, messages, tools);
    let reserved = match token_limit(st, pod, cfg.tokens_per_min, est_in, deadline) {
        Ok(r) => r,
        Err(e) => {
            if e != LOST {
                let mut s = step(pod, trace, "error", kind, e.clone());
                s.ok = false;
                record(st, pod, s);
            }
            return Err(e);
        }
    };
    let mut ep = cfg.ep.clone();
    ep.node = pod.node.clone();
    ep.task = pod.id;
    let req = Request {
        system,
        messages,
        tools,
        trace,
    };
    let start = Instant::now();
    let mut streamed = false;
    let mut on_delta = |t: &str| {
        if ep.stream {
            streamed = true;
            live(st, pod.id, t);
        }
    };
    let mut on_retry = |f: &Failure| {
        *h().metrics
            .retries
            .entry((prov.clone(), f.kind.to_string()))
            .or_default() += 1;
        let mut s = step(
            pod,
            trace,
            "retry",
            kind,
            format!("{} ({}), retrying", f.msg, f.kind),
        );
        s.ok = false;
        record(st, pod, s);
    };
    let r = model::complete(&ep, &req, &mut on_delta, &mut on_retry);
    if streamed {
        live(st, pod.id, "\n");
        // 让 logs -f（每 40 ms 看一次）在程序拿到答案、跑完之前把流的结尾送出去
        thread::sleep(Duration::from_millis(120));
    }
    let secs = start.elapsed().as_secs_f64();
    h().metrics
        .latency
        .entry((prov.clone(), mdl.clone()))
        .or_default()
        .add(secs);
    if let (Some(at), Ok(reply)) = (reserved, &r) {
        let mut s = st.lock().unwrap();
        if hstore::writable(&s, pod.epoch) {
            hstore::token_settle(
                &mut s,
                &pod.ns,
                at,
                est_in,
                reply.input_tokens + reply.output_tokens,
            );
        }
    }
    match r {
        Ok(reply) => {
            let cost = cost_of(cfg, &reply);
            {
                let g = &mut h();
                let m = &mut g.metrics;
                *m.calls
                    .entry((pod.ns.clone(), prov.clone(), mdl.clone(), "ok".into()))
                    .or_default() += 1;
                *m.tokens
                    .entry((pod.ns.clone(), prov.clone(), mdl.clone(), "input".into()))
                    .or_default() += reply.input_tokens;
                *m.tokens
                    .entry((pod.ns.clone(), prov.clone(), mdl.clone(), "output".into()))
                    .or_default() += reply.output_tokens;
                *m.cost
                    .entry((pod.ns.clone(), prov.clone(), mdl.clone()))
                    .or_default() += cost;
            }
            let calls: Vec<&str> = reply.calls.iter().map(|c| c.1.as_str()).collect();
            let mut detail = format!(
                "{}/{} stop={} attempts={}",
                prov, mdl, reply.stop, reply.attempts
            );
            if !calls.is_empty() {
                let _ = write!(detail, " tool_calls=[{}]", calls.join(","));
            }
            if !reply.text.is_empty() {
                let _ = write!(detail, " text={:?}", model::clip(&reply.text, 300));
            }
            let mut s = step(pod, trace, kind, &mdl, detail);
            s.input_tokens = reply.input_tokens;
            s.output_tokens = reply.output_tokens;
            s.cost = cost;
            s.latency_ms = (secs * 1000.0) as u64;
            record(st, pod, s);
            charge(
                st,
                pod,
                cfg,
                &Usage {
                    calls: 1,
                    errors: 0,
                    input: reply.input_tokens,
                    output: reply.output_tokens,
                    cost,
                },
            )?;
            if cfg.log_steps {
                live(
                    st,
                    pod.id,
                    &format!(
                        "[{kind}] {prov}/{mdl}: {} in / {} out tokens, {} tool call(s), {} ms\n",
                        reply.input_tokens,
                        reply.output_tokens,
                        reply.calls.len(),
                        (secs * 1000.0) as u64
                    ),
                );
            }
            Ok(reply)
        }
        Err(f) => {
            {
                let mut g = h();
                *g.metrics
                    .calls
                    .entry((pod.ns.clone(), prov.clone(), mdl.clone(), "error".into()))
                    .or_default() += 1;
                *g.metrics
                    .errors
                    .entry((pod.ns.clone(), prov.clone(), f.kind.to_string()))
                    .or_default() += 1;
            }
            let e = format!("model call failed: {}", f.msg);
            let mut s = step(pod, trace, "error", kind, format!("{e} ({})", f.kind));
            s.ok = false;
            s.latency_ms = (secs * 1000.0) as u64;
            record(st, pod, s);
            charge(
                st,
                pod,
                cfg,
                &Usage {
                    errors: 1,
                    ..Usage::default()
                },
            )?;
            Err(e)
        }
    }
}

// ------------------------------------------------------------------ 网关入口

fn answer_line(id: u64, r: &Result<String, String>) -> String {
    let l = Line::new("ANSWER").num("task", id);
    match r {
        Ok(t) => l.text("text", t).finish(),
        Err(e) => l.text("error", e).finish(),
    }
}

fn send(slot: &Arc<Mutex<mpsc::Sender<String>>>, line: String) {
    let _ = slot.lock().unwrap().send(line);
}

/// 节点发来的 ASK / CHAT / AGENT / TOOLRESULT（网关拿着状态锁调用）。
pub fn on_request(s: &mut State, st: &Shared, node: &str, m: &Msg, tx: &mpsc::Sender<String>) {
    let Some(id) = m.get_u64("task") else { return };
    if m.verb == "TOOLRESULT" {
        let call = m.get_u64("call").unwrap_or(0);
        let ok = m.get("status") == Some("ok");
        let text = m.get_text("text").unwrap_or_default();
        if let Some(w) = h().pending.remove(&(id, call)) {
            let _ = w.send((ok, text));
        }
        return;
    }
    let payload = match m.verb {
        "ASK" => m.get_text("prompt").unwrap_or_default(),
        "AGENT" => m.get_text("goal").unwrap_or_default(),
        _ => format!(
            "{}\u{0}{}\u{0}{}",
            m.get("op").unwrap_or("send"),
            m.get_text("conv").unwrap_or_default(),
            m.get_text("text").unwrap_or_default()
        ),
    };
    if m.verb == "ASK" {
        // 和以前一样记一条 ask 事件（审计用）
        s.event(node, &format!("task:{id}"), "ask", &payload);
    }
    // 只认真正跑在这个节点上的任务：节点不能拿别的 Pod 的配置、预算和会话
    let Some(t) = s
        .tasks
        .get(&id)
        .filter(|t| t.node.as_deref() == Some(node) && t.phase == crate::state::Phase::Running)
    else {
        let _ = tx.send(answer_line(
            id,
            &Err("task is not running on this node".into()),
        ));
        return;
    };
    let pod = Pod {
        id,
        ns: t.meta.namespace.clone(),
        name: t.meta.name.clone(),
        node: node.to_string(),
        caps: t.spec.caps.clone(),
        egress: crate::netpol::egress_list(s, t).map(|l| l.join(",")),
        epoch: hstore::epoch(s),
    };
    let verb = m.verb.to_string();
    // 节点给的调用编号（新节点在 ask / chat / agent 上都带；同一个编号、同样的内容是同一个请求）
    let seq = m.get_u64("seq");
    let hash = crate::json::fnv(&payload);
    let key: ReqKey = (id, verb.clone(), seq, hash);
    {
        let g = h();
        // 节点重新注册后又发了一遍同一个请求（akd 没重启）：答案改走新连接
        if let Some(f) = g.inflight.get(&key) {
            if f.node == node {
                *f.tx.lock().unwrap() = tx.clone();
                return;
            }
            // Pod 重新调度到了这个节点、从检查点重发了同一个请求，旧节点上的那次还没停：等它停下
            // （它看到 Pod 换了节点就不再往下做、不记结果），再让这个节点重发，从持久状态接着做
            let (key2, tx2) = (key.clone(), tx.clone());
            drop(g);
            thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(30);
                while h().inflight.contains_key(&key2) && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(100));
                }
                let _ = tx2.send(Line::new("RESYNC").finish());
            });
            return;
        }
        if verb == "AGENT" && g.agents.contains(&id) {
            drop(g);
            let _ = tx.send(answer_line(
                id,
                &Err("a model-driven agent loop is already running for this task".into()),
            ));
            return;
        }
    }
    // 持久状态里的同一个请求：akd 重启或切换主副本以后节点重发的
    let rk = (id, verb.clone());
    let prev = s.model_runs.get(&rk).cloned();
    let resume = match &prev {
        Some(r) if r.same(seq, hash) => {
            if let Some((ok, text)) = &r.done {
                // 已经做完了，答案没送到（或者节点没收到）：直接回，不再调模型、不再做工具
                let ans = if *ok {
                    Ok(text.clone())
                } else {
                    Err(text.clone())
                };
                *h().metrics
                    .replayed
                    .entry((pod.ns.clone(), verb.to_lowercase()))
                    .or_default() += 1;
                let lim = hstore::limits(s);
                let st0 = step(
                    &pod,
                    &r.trace,
                    "answer",
                    &verb.to_lowercase(),
                    "answered again from the saved result (request resent after a control-plane restart)".into(),
                );
                hstore::record_step(s, &pod.ns, &pod.name, st0, &lim);
                let _ = tx.send(answer_line(id, &ans));
                return;
            }
            true
        }
        _ => false,
    };
    let now = crate::state::unix_now();
    let trace = match (&prev, resume) {
        (Some(r), true) => r.trace.clone(),
        _ => trace_id(),
    };
    if resume {
        if let Some(r) = s.model_runs.get_mut(&rk) {
            r.resumed += 1;
            r.node = node.to_string();
            r.updated = now;
        }
        *h().metrics
            .resumed
            .entry((pod.ns.clone(), verb.to_lowercase()))
            .or_default() += 1;
    } else {
        // 新请求：换掉这个任务同一种动词的旧记录（TOOLCALL 的编号接着往上数）
        let next_call = prev.as_ref().map(|r| r.next_call).unwrap_or(0);
        s.model_runs.insert(
            rk.clone(),
            hstore::Run {
                task: id,
                verb: verb.clone(),
                seq,
                hash,
                trace: trace.clone(),
                ns: pod.ns.clone(),
                pod: pod.name.clone(),
                node: node.to_string(),
                started: now,
                updated: now,
                next_call,
                ..hstore::Run::default()
            },
        );
    }
    let cfg = match crate::modelcfg::resolve(s, id) {
        Ok(c) => c,
        Err(e) => {
            let e = format!("model config: {e}");
            if let Some(r) = s.model_runs.get_mut(&rk) {
                r.done = Some((false, e.clone()));
            }
            let _ = tx.send(answer_line(id, &Err(e)));
            return;
        }
    };
    let slot = Arc::new(Mutex::new(tx.clone()));
    {
        let mut g = h();
        g.inflight.insert(
            key.clone(),
            Inflight {
                tx: slot.clone(),
                node: node.to_string(),
            },
        );
        if verb == "AGENT" {
            g.agents.insert(id);
        }
    }
    if verb != "ASK" || resume {
        // ASK 的事件上面已经记过（老的格式）
        let point = if resume {
            "model.resume".to_string()
        } else {
            verb.to_lowercase()
        };
        s.event(
            node,
            &format!("task:{id}"),
            &point,
            &format!(
                "trace={trace} {}",
                model::clip(&payload.replace('\u{0}', " "), 200)
            ),
        );
    }
    let op = m.get("op").unwrap_or("send").to_string();
    let conv = m.get_text("conv").unwrap_or_default();
    let text = m.get_text("text").unwrap_or_default();
    let st = st.clone();
    thread::spawn(move || {
        let done = Arc::new(AtomicBool::new(false));
        {
            // 等模型的时候每隔一会儿告诉节点“还在等”，节点的等待时间往后延
            let (done, slot) = (done.clone(), slot.clone());
            thread::spawn(move || {
                let mut last = Instant::now();
                while !done.load(Ordering::SeqCst) {
                    thread::sleep(Duration::from_millis(200));
                    if last.elapsed() >= KEEPALIVE_EVERY {
                        last = Instant::now();
                        send(&slot, Line::new("KEEPALIVE").num("task", id).finish());
                    }
                }
            });
        }
        if resume {
            record(
                &st,
                &pod,
                step(
                    &pod,
                    &trace,
                    "resume",
                    &verb.to_lowercase(),
                    "the node resent the request after a control-plane restart or failover; continuing from the saved state".into(),
                ),
            );
        }
        let start = Instant::now();
        let r = match verb.as_str() {
            "ASK" => run_ask(&st, &pod, &cfg, &trace, &payload),
            "AGENT" => run_agent(&st, &pod, &cfg, &trace, &payload, &slot, resume),
            _ => run_chat(&st, &pod, &cfg, &trace, &op, &conv, &text),
        };
        done.store(true, Ordering::SeqCst);
        let kind = verb.to_lowercase();
        let lost = matches!(&r, Err(e) if e == LOST || e == MOVED);
        {
            let mut g = h();
            if !lost {
                *g.metrics
                    .runs
                    .entry((
                        pod.ns.clone(),
                        kind.clone(),
                        if r.is_ok() { "ok" } else { "error" }.into(),
                    ))
                    .or_default() += 1;
            }
            g.inflight.remove(&key);
            if verb == "AGENT" {
                g.agents.remove(&pod.id);
            }
        }
        if lost {
            // 退位了：新的主副本手里有提交过的状态，节点会连过去重发。Pod 重新调度了：新节点从检查点
            // 接着跑、重发同一个请求时从持久状态接着做
            if matches!(&r, Err(e) if e == MOVED) {
                record(
                    &st,
                    &pod,
                    step(
                        &pod,
                        &trace,
                        "note",
                        &kind,
                        format!("{MOVED}; the loop waits for the pod to resend the request from its new node"),
                    ),
                );
            }
            return;
        }
        let mut s = step(
            &pod,
            &trace,
            "answer",
            &kind,
            match &r {
                Ok(t) => format!("{:?}", model::clip(t, 300)),
                Err(e) => e.clone(),
            },
        );
        s.ok = r.is_ok();
        s.latency_ms = start.elapsed().as_millis() as u64;
        record(&st, &pod, s);
        {
            // 答案先记下来再发：节点没收到、重发时直接回它
            let mut s = st.lock().unwrap();
            if hstore::writable(&s, pod.epoch) {
                if let Some(run) = s.model_runs.get_mut(&(pod.id, verb.clone())) {
                    if run.same(seq, hash) || run.seq.is_none() {
                        run.done = Some(match &r {
                            Ok(t) => (true, t.clone()),
                            Err(e) => (false, e.clone()),
                        });
                        run.updated = crate::state::unix_now();
                    }
                }
            }
        }
        hstore::durable(&st);
        send(&slot, answer_line(pod.id, &r));
    });
}

// ------------------------------------------------------------------ ask / chat

/// 评测的模型打分（`POST /judge/<ns>`）：用命名空间的模型配置，记进命名空间的账本（Pod 账本是
/// `eval-judge`），预算、限速照常。返回（0–1 的分数，理由，模型的原话，输入 token，输出 token）
pub fn judge(
    st: &Shared,
    ns: &str,
    task: &str,
    rubric: &str,
    output: &str,
) -> Result<(f64, String, String, u64, u64), String> {
    let (cfg, epoch) = {
        let s = st.lock().unwrap();
        (crate::modelcfg::resolve_ns(&s, ns)?, hstore::epoch(&s))
    };
    let pod = Pod {
        id: 0,
        ns: ns.into(),
        name: "eval-judge".into(),
        node: String::new(),
        caps: vec!["ask".into()],
        egress: None,
        epoch,
    };
    let trace = trace_id();
    let msgs = [Message::user(&crate::eval::judge_prompt(
        task, rubric, output,
    ))];
    let mut cfg = cfg;
    // 打分不要流式（Pod 的实时输出里没有它的位置）
    cfg.ep.stream = false;
    let r = model_call(
        st,
        &pod,
        &cfg,
        &trace,
        "judge",
        Some(crate::eval::JUDGE_SYSTEM),
        &msgs,
        &[],
    )?;
    let (score, reason) = crate::eval::parse_judgement(&r.text).ok_or_else(|| {
        format!(
            "the judge model gave no score: {}",
            model::clip(&r.text, 200)
        )
    })?;
    Ok((score, reason, r.text, r.input_tokens, r.output_tokens))
}

/// 决策回放（`replay.rs`）的一次模型调用：用给定的配置，记进命名空间的账本（Pod 账本是 `name`），
/// 预算、限速照常；不带工具执行。
#[allow(clippy::too_many_arguments)]
pub fn replay_call(
    st: &Shared,
    ns: &str,
    name: &str,
    cfg: &Config,
    trace: &str,
    kind: &str,
    system: Option<&str>,
    messages: &[Message],
    tools: &[ToolSpec],
) -> Result<Reply, String> {
    let epoch = hstore::epoch(&st.lock().unwrap());
    let pod = Pod {
        id: 0,
        ns: ns.into(),
        name: name.into(),
        node: String::new(),
        caps: vec!["ask".into()],
        egress: None,
        epoch,
    };
    model_call(st, &pod, cfg, trace, kind, system, messages, tools)
}

fn run_ask(
    st: &Shared,
    pod: &Pod,
    cfg: &Config,
    trace: &str,
    prompt: &str,
) -> Result<String, String> {
    let msgs = [Message::user(prompt)];
    let r = model_call(
        st,
        pod,
        cfg,
        trace,
        "ask",
        cfg.system.as_deref(),
        &msgs,
        &[],
    )?;
    Ok(clip_answer(&r.text))
}

/// 按模型家族估算的 token 数（`tokens.rs`）
fn est(model: &str, system: Option<&str>, msgs: &[Message]) -> u64 {
    crate::tokens::count_request(model, system, msgs, &[])
}

/// 对话太长时从最早的一轮开始丢（一轮 = 用户消息 + 回答），最新的一条用户消息总是留着。返回丢掉的消息。
pub fn trim_chat(system: Option<&str>, msgs: &mut Vec<Message>, limit: u64) -> Vec<Message> {
    trim_chat_for("", system, msgs, limit)
}

/// 同上，按 `model` 的分词方式估算
pub fn trim_chat_for(
    model: &str,
    system: Option<&str>,
    msgs: &mut Vec<Message>,
    limit: u64,
) -> Vec<Message> {
    let mut dropped = Vec::new();
    while est(model, system, msgs) > limit && msgs.len() > 1 {
        let n = if msgs.len() > 2 && msgs[1].role == Role::Assistant {
            2
        } else {
            1
        };
        dropped.extend(msgs.drain(..n));
    }
    dropped
}

/// Agent 循环的消息太长时：任务（第一条）留着，从最早的一步（模型的工具调用 + 工具结果）开始丢。
pub fn trim_agent(system: Option<&str>, msgs: &mut Vec<Message>, limit: u64) -> usize {
    trim_agent_for("", system, msgs, limit)
}

/// 同上，按 `model` 的分词方式估算
pub fn trim_agent_for(
    model: &str,
    system: Option<&str>,
    msgs: &mut Vec<Message>,
    limit: u64,
) -> usize {
    let mut n = 0;
    while est(model, system, msgs) > limit && msgs.len() > 3 {
        msgs.drain(1..3);
        n += 1;
    }
    if n > 0 {
        if let Some(Block::Text(t)) = msgs[0].blocks.first_mut() {
            let note = "\n\n(Earlier steps were dropped to fit the context window.)";
            if !t.ends_with(note) {
                t.push_str(note);
            }
        }
    }
    n
}

fn system_with_summary(base: Option<&str>, summary: Option<&str>) -> Option<String> {
    match (base, summary) {
        (b, Some(s)) => Some(format!(
            "{}Summary of the earlier conversation:\n{s}",
            b.map(|b| format!("{b}\n\n")).unwrap_or_default()
        )),
        (Some(b), None) => Some(b.to_string()),
        (None, None) => None,
    }
}

/// 改一个会话（主副本上），新会话超过 `maxSessions` 时拒绝
fn with_session<R>(
    st: &Shared,
    pod: &Pod,
    conv: &str,
    create: bool,
    f: impl FnOnce(&mut hstore::Session) -> R,
) -> Result<R, String> {
    let mut s = st.lock().unwrap();
    if !hstore::writable(&s, pod.epoch) {
        return Err(LOST.into());
    }
    let key = (pod.ns.clone(), pod.name.clone(), conv.to_string());
    if !s.model_sessions.contains_key(&key) {
        if !create {
            return Ok(f(&mut hstore::Session::default()));
        }
        if s.model_sessions.len() >= hstore::limits(&s).max_sessions {
            return Err("too many conversations".into());
        }
    }
    let now = crate::state::unix_now();
    let x = s.model_sessions.entry(key).or_default();
    if x.created == 0 {
        x.created = now;
    }
    x.used = now;
    Ok(f(x))
}

#[allow(clippy::too_many_arguments)]
fn run_chat(
    st: &Shared,
    pod: &Pod,
    cfg: &Config,
    trace: &str,
    op: &str,
    conv: &str,
    text: &str,
) -> Result<String, String> {
    if conv.is_empty() || conv.len() > 128 {
        return Err("conversation name must be 1-128 bytes".into());
    }
    match op {
        "reset" => {
            let mut s = st.lock().unwrap();
            if !hstore::writable(&s, pod.epoch) {
                return Err(LOST.into());
            }
            hstore::delete_sessions(&mut s, &pod.ns, &pod.name, Some(conv));
            return Ok(String::new());
        }
        "system" => {
            with_session(st, pod, conv, true, |x| {
                x.system = Some(text.to_string()).filter(|t| !t.is_empty());
            })?;
            return Ok(String::new());
        }
        "send" => {}
        _ => return Err(format!("unknown chat op {op:?}")),
    }
    let (sys0, mut summary, mut msgs) = with_session(st, pod, conv, true, |x| {
        (x.system.clone(), x.summary.clone(), x.messages.clone())
    })?;
    let base = sys0.or_else(|| cfg.system.clone());
    msgs.push(Message::user(text));
    let sys = system_with_summary(base.as_deref(), summary.as_deref());
    let dropped = trim_chat_for(&cfg.ep.model, sys.as_deref(), &mut msgs, cfg.context_tokens);
    if !dropped.is_empty() {
        let mut s = step(
            pod,
            trace,
            "context",
            conv,
            format!(
                "dropped {} oldest message(s) to fit {} tokens{}",
                dropped.len(),
                cfg.context_tokens,
                if cfg.summarize {
                    ", summarizing them"
                } else {
                    ""
                }
            ),
        );
        s.ok = true;
        record(st, pod, s);
        if cfg.summarize {
            let mut src = String::new();
            if let Some(old) = &summary {
                let _ = writeln!(src, "Earlier summary: {old}\n");
            }
            src.push_str(&model::render_text(None, &dropped));
            let ask = [Message::user(&src)];
            let r = model_call(
                st,
                pod,
                cfg,
                trace,
                "summarize",
                Some("Summarize this conversation in at most 120 words. Keep facts, names, numbers and decisions."),
                &ask,
                &[],
            )?;
            // 总结最多占上下文窗口的三分之一
            let max = (cfg.context_tokens as usize * 4 / 3).clamp(200, 1500);
            summary = Some(model::clip(r.text.trim(), max));
        }
    }
    let sys = system_with_summary(base.as_deref(), summary.as_deref());
    let r = model_call(st, pod, cfg, trace, "chat", sys.as_deref(), &msgs, &[])?;
    msgs.push(Message::assistant(&r.text));
    let answer = clip_answer(&r.text);
    // 会话和这个请求的答案一起改（同一把锁里）：重启后节点重发时不会多出一轮
    let mut s = st.lock().unwrap();
    if !hstore::writable(&s, pod.epoch) {
        return Err(LOST.into());
    }
    let lim = hstore::limits(&s);
    hstore::cap_messages(&mut msgs, lim.session_messages);
    let x = s
        .model_sessions
        .entry((pod.ns.clone(), pod.name.clone(), conv.to_string()))
        .or_default();
    x.messages = msgs;
    x.summary = summary;
    x.turns += 1;
    x.used = crate::state::unix_now();
    if let Some(run) = s.model_runs.get_mut(&(pod.id, "CHAT".to_string())) {
        run.done = Some((true, answer.clone()));
    }
    Ok(answer)
}

// ------------------------------------------------------------------ 工具

/// 内置工具的一行：(给模型的名字, AgentScript 的工具词, 需要的权限, 参数, 说明)
pub type Builtin = (
    &'static str,
    &'static str,
    Option<&'static str>,
    &'static [&'static str],
    &'static str,
);

/// 模型可以调用的内置工具
pub const BUILTIN: &[Builtin] = &[
    ("kv_get", "kv@", Some("kv"), &["key"], "Read a value from the node's key-value memory. Returns an empty string when the key is not set."),
    ("kv_set", "kv!", Some("kv"), &["key", "value"], "Store a value in the node's key-value memory."),
    ("notify", "notify", Some("notify"), &["text"], "Post an event to the cluster event stream."),
    ("http_request", "http", Some("http"), &["method", "url", "body"], "Send an HTTP request from the pod (subject to its NetworkPolicy). Returns the response body for 2xx responses."),
    ("call_service", "call", Some("call"), &["service", "request"], "Call another agent service in the cluster by its Service name and return its response."),
    ("k8s_api", "api", Some("api"), &["method", "path", "body"], "Call the cluster's Kubernetes-style API as the pod's ServiceAccount, e.g. GET /api/v1/namespaces/default/pods."),
    ("file_read", "file@", None, &["path"], "Read a file from a volume mounted into the pod."),
    ("file_write", "file!", None, &["path", "content"], "Write a file to a volume mounted into the pod."),
    ("file_delete", "file-", None, &["path"], "Delete a file from a volume mounted into the pod."),
    ("file_list", "files", None, &["dir"], "List a directory on a mounted volume (one name per line, directories end with /)."),
    ("tcp_send", "tcp", Some("tcp"), &["addr", "data"], "Open a TCP connection to host:port, send data and return what comes back."),
    ("udp_send", "udp", Some("udp"), &["addr", "data"], "Send a UDP datagram to host:port and return the first reply."),
    ("env_get", "env@", None, &["name"], "Read one of the pod's environment variables."),
    ("clock", "clock", None, &[], "Seconds since the node booted."),
    ("node_name", "node", None, &[], "The name of the node the pod runs on."),
    // 下面这些要在 `tools` 里点名（组 `model` / `terminal`），`all` 不含它们
    ("ask_model", "model:ask", Some("ask"), &["prompt"], "Ask the model a separate one-off question (fresh context, no tools) and return its answer."),
    ("chat_send", "model:chat", Some("ask"), &["conversation", "message"], "Send a message in one of the pod's named chat conversations (the control plane keeps the history) and return the reply."),
    ("sub_agent", "model:agent", Some("ask"), &["goal", "max_steps:int"], "Delegate a sub-task to a nested agent that can use the same tools; returns its final answer. max_steps (optional) caps its model calls."),
    ("terminal_read", "stdin@", None, &[], "Read one line typed by the user at the pod's attached terminal (kubectl attach -it / exec -it). Waits until the user presses Enter; an empty string means the input ended."),
    ("terminal_size", "tty@", None, &[], "The size of the pod's terminal as columns x rows, e.g. 120x40."),
    ("terminal_write", "model:write", None, &["text"], "Show text to the user on the pod's live output (kubectl logs -f / attach)."),
    // 多个 Agent（组 `agents`，见 agentbus.rs）：节点上跑对应的 AgentScript 词
    ("find_agents", "agents", Some("bus"), &["skill"], "List the running agents in this namespace that advertise a skill (empty skill: all agents that advertise any). Returns a JSON list with pod, skills and description."),
    ("publish_message", "pub", Some("bus"), &["topic", "text"], "Publish a message on a topic of the namespace's agent message bus."),
    ("handoff", "handoff", Some("bus"), &["skill", "text"], "Hand a task to an agent that advertises the skill and wait (up to 120 s) for its reply."),
    ("delegate", "delegate", Some("delegate"), &["goal", "options:object"], "Start a child agent for a sub-goal and wait for its answer. options (optional): caps, budgetUSD, budgetTokens, maxSteps, tools."),
];

/// 不在 `all` 里、要单独点名的内置工具
const OPT_IN: &[&str] = &[
    "ask_model",
    "chat_send",
    "sub_agent",
    "terminal_read",
    "terminal_size",
    "terminal_write",
    "find_agents",
    "publish_message",
    "handoff",
    "delegate",
];

/// 模型驱动的 Agent 最多嵌套几层（`sub_agent`）
pub const MAX_AGENT_DEPTH: u32 = 2;

thread_local! {
    /// 这个线程上正在跑的 Agent 循环嵌套到第几层（0 是节点发来的那个）：嵌套的循环不写持久状态
    static DEPTH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

fn depth() -> u32 {
    DEPTH.with(|d| d.get())
}

/// 配置里的一项（组名或工具名）展开成内置工具名
fn expand(sel: &str) -> Vec<&'static str> {
    let by = |f: &dyn Fn(&str) -> bool| BUILTIN.iter().map(|b| b.0).filter(|n| f(n)).collect();
    match sel {
        "all" | "*" => BUILTIN
            .iter()
            .map(|b| b.0)
            .filter(|n| !OPT_IN.contains(n))
            .collect(),
        "model" => vec!["ask_model", "chat_send", "sub_agent"],
        "terminal" => vec!["terminal_read", "terminal_size", "terminal_write"],
        "agents" => vec!["find_agents", "publish_message", "handoff", "delegate"],
        "kv" => by(&|n| n.starts_with("kv_")),
        "file" | "files" => by(&|n| n.starts_with("file_")),
        "http" => vec!["http_request"],
        "call" => vec!["call_service"],
        "api" => vec!["k8s_api"],
        "tcp" => vec!["tcp_send"],
        "udp" => vec!["udp_send"],
        "env" => vec!["env_get"],
        "node" => vec!["node_name"],
        n => by(&|x| x == n),
    }
}

/// 参数的类型（Pod 导出的词写成 `名字:类型`）→ JSON Schema
fn type_schema(t: &str) -> &'static str {
    match t {
        "int" | "integer" => r#"{"type":"integer"}"#,
        "number" | "float" => r#"{"type":"number"}"#,
        "bool" | "boolean" => r#"{"type":"boolean"}"#,
        "list" | "array" => r#"{"type":"array"}"#,
        "map" | "object" => r#"{"type":"object"}"#,
        "any" => "{}",
        _ => r#"{"type":"string"}"#,
    }
}

/// `名字:类型` 拆开（没写类型是字符串）
fn param_of(p: &str) -> (&str, &str) {
    p.split_once(':')
        .map(|(n, t)| (n.trim(), t.trim()))
        .unwrap_or((p, "string"))
}

fn schema(params: &[String], optional: &[&str]) -> Json {
    let props: Vec<String> = params
        .iter()
        .map(|p| {
            let (n, t) = param_of(p);
            format!("{}:{}", esc(n), type_schema(t))
        })
        .collect();
    let req: Vec<String> = params
        .iter()
        .map(|p| param_of(p).0)
        .filter(|p| !optional.contains(p))
        .map(esc)
        .collect();
    Json::parse(&format!(
        r#"{{"type":"object","properties":{{{}}},"required":[{}]}}"#,
        props.join(","),
        req.join(",")
    ))
    .expect("schema")
}

#[derive(Debug, Clone, PartialEq)]
pub enum Route {
    /// 节点上执行：工具词（`kv@`、`word:名字`、`mcp:服务器/工具`）和参数的顺序
    Node { word: String, params: Vec<String> },
    /// MCP 服务器上的工具（先让节点授权）
    Mcp { server: usize, tool: String },
}

/// 按配置和 Pod 的权限生成给模型的工具定义。返回 (定义, 路由, 说明)。
pub fn builtin_specs(
    cfg: &Config,
    caps: &[String],
) -> (Vec<ToolSpec>, BTreeMap<String, Route>, Vec<String>) {
    let mut specs = Vec::new();
    let mut routes = BTreeMap::new();
    let mut notes = Vec::new();
    let mut names: Vec<&str> = Vec::new();
    for sel in &cfg.tools {
        let e = expand(sel);
        if e.is_empty() {
            notes.push(format!("unknown tool {sel:?} ignored"));
        }
        for n in e {
            if !names.contains(&n) {
                names.push(n);
            }
        }
    }
    for n in names {
        let b = BUILTIN.iter().find(|b| b.0 == n).unwrap();
        if let Some(cap) = b.2 {
            if !caps.iter().any(|c| c == cap) {
                notes.push(format!(
                    "tool {n} needs cap {cap:?}, which the pod does not have"
                ));
                continue;
            }
        }
        let params: Vec<String> = b.3.iter().map(|p| p.to_string()).collect();
        specs.push(ToolSpec {
            name: n.into(),
            description: b.4.into(),
            schema: schema(&params, &["body", "max_steps"]),
        });
        routes.insert(
            n.to_string(),
            Route::Node {
                word: b.1.into(),
                params,
            },
        );
    }
    for w in &cfg.words {
        let name = crate::mcp::sanitize(&format!("word_{}", w.name));
        if routes.contains_key(&name) {
            continue;
        }
        specs.push(ToolSpec {
            name: name.clone(),
            description: if w.description.is_empty() {
                format!("AgentScript word {} defined by the pod", w.name)
            } else {
                w.description.clone()
            },
            schema: schema(&w.params, &[]),
        });
        routes.insert(
            name,
            Route::Node {
                word: format!("word:{}", w.name),
                params: w.params.clone(),
            },
        );
    }
    (specs, routes, notes)
}

/// 带类型的参数在位置参数里的开头：后面是 JSON，节点按它解析成 AgentScript 的值（整数、布尔、列表、映射……）
pub const TYPED: char = '\u{1}';

/// 按声明的类型检查、转换一个参数：返回发给节点的 JSON 文本
fn typed_arg(name: &str, t: &str, v: Option<&Json>) -> Result<String, String> {
    let bad = |want: &str| format!("argument {name} must be {want}");
    let v = v.cloned().unwrap_or(Json::Null);
    let out = match (t, &v) {
        (_, Json::Null) => Json::Null,
        ("int" | "integer", Json::Num(n)) if n.fract() == 0.0 => v.clone(),
        ("int" | "integer", Json::Str(s)) => {
            Json::Num(s.trim().parse::<i64>().map_err(|_| bad("an integer"))? as f64)
        }
        ("int" | "integer", _) => return Err(bad("an integer")),
        ("number" | "float", Json::Num(_)) => v.clone(),
        ("number" | "float", Json::Str(s)) => {
            Json::Num(s.trim().parse::<f64>().map_err(|_| bad("a number"))?)
        }
        ("number" | "float", _) => return Err(bad("a number")),
        ("bool" | "boolean", Json::Bool(_)) => v.clone(),
        ("bool" | "boolean", Json::Str(s)) => match s.trim() {
            "true" => Json::Bool(true),
            "false" => Json::Bool(false),
            _ => return Err(bad("true or false")),
        },
        ("bool" | "boolean", _) => return Err(bad("true or false")),
        ("list" | "array", Json::Arr(_)) => v.clone(),
        ("list" | "array", _) => return Err(bad("a list")),
        ("map" | "object", Json::Obj(_)) => v.clone(),
        ("map" | "object", _) => return Err(bad("an object")),
        _ => v.clone(),
    };
    // 整数写成不带小数点的样子（节点上是 AgentScript 的整数）
    let text = match &out {
        Json::Num(n) if matches!(t, "int" | "integer") => format!("{}", *n as i64),
        Json::Num(n) if matches!(t, "number" | "float") && n.fract() == 0.0 => format!("{n:.1}"),
        o => o.to_string(),
    };
    Ok(text)
}

/// JSON 参数按参数表排成位置参数（字符串；声明了类型的是 [`TYPED`] 开头的 JSON）
fn positional(params: &[String], args: &Json) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for p in params {
        let (name, t) = param_of(p);
        if p.contains(':') && t != "string" {
            let v = format!("{TYPED}{}", typed_arg(name, t, args.get(name))?);
            if v.len() > MAX_ARG {
                return Err(format!("argument {name} is longer than {MAX_ARG} bytes"));
            }
            out.push(v);
            continue;
        }
        let p = &name.to_string();
        let v = match args.get(p) {
            None | Some(Json::Null) => String::new(),
            Some(Json::Str(s)) => s.clone(),
            Some(other) => other.to_string(),
        };
        if v.len() > MAX_ARG {
            return Err(format!("argument {p} is longer than {MAX_ARG} bytes"));
        }
        out.push(v);
    }
    Ok(out)
}

/// [`node_tool`] 的结果：Pod 重新调度了 / 不再是主副本时变成错误（往上传，循环停下、不记结果）
fn settled(r: (bool, String)) -> Result<(bool, String), String> {
    match r.1.strip_prefix('\u{0}') {
        Some(e) => Err(e.to_string()),
        None => Ok(r),
    }
}

/// 让节点执行一个工具（发 `TOOLCALL call=编号`，等 TOOLRESULT）。
fn node_tool(
    st: &Shared,
    pod: &Pod,
    slot: &Arc<Mutex<mpsc::Sender<String>>>,
    call: u64,
    word: &str,
    args: &[String],
) -> (bool, String) {
    let (wtx, wrx) = mpsc::channel();
    h().pending.insert((pod.id, call), wtx);
    let mut l = Line::new("TOOLCALL")
        .num("task", pod.id)
        .num("call", call)
        .text("name", word)
        .num("n", args.len() as u64);
    for (i, a) in args.iter().enumerate() {
        match a.strip_prefix(TYPED) {
            // 带类型的参数：节点按 JSON 解析
            Some(j) => l = l.text(&format!("a{i}"), j).kv(&format!("j{i}"), "1"),
            None => l = l.text(&format!("a{i}"), a),
        }
    }
    let line = l.finish();
    send(slot, line);
    let start = Instant::now();
    let r = loop {
        match wrx.recv_timeout(Duration::from_secs(1)) {
            Ok(r) => break r,
            Err(mpsc::RecvTimeoutError::Disconnected) => break (false, "tool call lost".into()),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                match liveness(st, pod) {
                    Ok(()) => {}
                    // 节点掉线、Pod 重新调度：这次调用的结果不知道，不记（恢复时按“发出去了没有结果”处理）
                    Err(e) if e == MOVED || e == LOST => break (false, format!("\u{0}{e}")),
                    Err(e) => break (false, e),
                }
                // 节点在执行中途断开又连上时这个 TOOLCALL 可能丢了：不重发（工具可能已经执行过），超时报错
                if start.elapsed() > TOOL_TIMEOUT {
                    break (false, "tool call timed out".into());
                }
            }
        }
    };
    h().pending.remove(&(pod.id, call));
    r
}

// ------------------------------------------------------------------ Agent 循环

/// 把循环的状态放进这个请求的持久记录（不等落盘）
fn save_loop(st: &Shared, pod: &Pod, lp: &Loop) -> Result<(), String> {
    let mut s = st.lock().unwrap();
    if !hstore::writable(&s, pod.epoch) {
        return Err(LOST.into());
    }
    // 嵌套的循环（sub_agent）不记：持久的是最外层的那个
    if depth() > 0 {
        return Ok(());
    }
    if let Some(r) = s.model_runs.get_mut(&(pod.id, "AGENT".to_string())) {
        r.agent = Some(lp.clone());
        r.updated = crate::state::unix_now();
    }
    Ok(())
}

/// 第 `i` 个工具调用要发出去了：分一个 TOOLCALL 编号、记下“已经发出”。有副作用的先落盘
/// （高可用时等多数副本提交），落不下来就不做。
fn begin_call(st: &Shared, pod: &Pod, lp: &mut Loop, i: usize) -> Result<u64, String> {
    let call = {
        let mut s = st.lock().unwrap();
        if !hstore::writable(&s, pod.epoch) {
            return Err(LOST.into());
        }
        let n = hstore::alloc_call(&mut s, pod.id, "AGENT");
        lp.calls[i].call = n;
        if depth() == 0 {
            if let Some(r) = s.model_runs.get_mut(&(pod.id, "AGENT".to_string())) {
                r.agent = Some(lp.clone());
                r.updated = crate::state::unix_now();
            }
        }
        n
    };
    if depth() > 0 {
        return Ok(call);
    }
    if lp.calls[i].effect && !hstore::durable(st) {
        if !hstore::writable(&st.lock().unwrap(), pod.epoch) {
            return Err(LOST.into());
        }
        return Err(format!(
            "tool call {} ({}) was not run: the control plane could not commit it to a majority of replicas",
            lp.calls[i].id, lp.calls[i].name
        ));
    }
    Ok(call)
}

/// 模型这一轮要的调用：路由和参数，以及有没有副作用
fn plan_call(routes: &BTreeMap<String, Route>, id: String, name: &str, args: &Json) -> ToolCall {
    let effect = match routes.get(name) {
        Some(Route::Node { word, params }) => positional(params, args)
            .map(|a| hstore::tool_effect(word, &a))
            .unwrap_or(false),
        // MCP 的资源和提示词是读的；服务器的工具不知道做了什么，按有副作用算
        Some(Route::Mcp { tool, .. }) => !tool.starts_with('\u{0}'),
        None => false,
    };
    ToolCall {
        id,
        name: name.to_string(),
        args: args.clone(),
        call: 0,
        effect,
        result: None,
    }
}

/// 一个 MCP 服务器的工具（和它声明了 resources / prompts 时多出来的几个）加进工具定义和路由。返回加了哪些
fn add_mcp_tools(
    specs: &mut Vec<ToolSpec>,
    routes: &mut BTreeMap<String, Route>,
    name: &str,
    idx: usize,
    tools: &[crate::mcp::McpTool],
    caps: &crate::mcp::ServerCaps,
) -> Vec<String> {
    let mut got = Vec::new();
    let mut all: Vec<(ToolSpec, String)> = tools
        .iter()
        .map(|t| (crate::mcp::spec_of(name, t), t.name.clone()))
        .collect();
    all.extend(
        crate::mcp::extra_specs(name, caps)
            .into_iter()
            .map(|(s, op)| (s, op.to_string())),
    );
    for (spec, tool) in all {
        if routes.contains_key(&spec.name) {
            continue;
        }
        got.push(spec.name.clone());
        routes.insert(spec.name.clone(), Route::Mcp { server: idx, tool });
        specs.push(spec);
    }
    got
}

/// 服务器说工具列表变了：重新列出，换掉这个服务器的工具；顺便把服务器发来的通知记进执行记录
fn mcp_refresh(
    st: &Shared,
    pod: &Pod,
    trace: &str,
    sessions: &mut [crate::mcp::Session],
    specs: &mut Vec<ToolSpec>,
    routes: &mut BTreeMap<String, Route>,
) {
    for idx in 0..sessions.len() {
        let name = sessions[idx].name.clone();
        for n in sessions[idx].take_notes() {
            record(st, pod, step(pod, trace, "mcp", &name, n));
        }
        if !sessions[idx].tools_changed() {
            continue;
        }
        match sessions[idx].list_tools() {
            Ok(tools) => {
                let old: Vec<String> = routes
                    .iter()
                    .filter(|(_, r)| matches!(r, Route::Mcp { server, .. } if *server == idx))
                    .map(|(k, _)| k.clone())
                    .collect();
                for k in &old {
                    routes.remove(k);
                }
                specs.retain(|s| !old.contains(&s.name));
                let caps = sessions[idx].caps.clone();
                let got = add_mcp_tools(specs, routes, &name, idx, &tools, &caps);
                record(
                    st,
                    pod,
                    step(
                        pod,
                        trace,
                        "mcp",
                        &name,
                        format!(
                            "tool list changed: {} tool(s): {}",
                            got.len(),
                            got.join(",")
                        ),
                    ),
                );
            }
            Err(e) => {
                let mut s = step(pod, trace, "error", &format!("mcp:{name}"), e);
                s.ok = false;
                record(st, pod, s);
            }
        }
    }
}

/// MCP 服务器的 `sampling/createMessage`：用这个 Pod 的模型配置回答，记 Pod 的账、受它的预算限制
fn sampler(
    st: &Shared,
    pod: &Pod,
    cfg: &Config,
    trace: &str,
    server: &str,
) -> Arc<crate::mcp::Sampler> {
    let (st, pod, cfg, trace, server) = (
        st.clone(),
        pod.clone(),
        cfg.clone(),
        trace.to_string(),
        server.to_string(),
    );
    Arc::new(move |p: &Json| {
        let mut msgs = Vec::new();
        for m in p.get("messages").and_then(Json::arr).unwrap_or(&[]) {
            let role = if m.get("role").and_then(Json::str) == Some("assistant") {
                Role::Assistant
            } else {
                Role::User
            };
            let text = m
                .at(&["content", "text"])
                .and_then(Json::str)
                .unwrap_or("[non-text content]");
            msgs.push(Message {
                role,
                blocks: vec![Block::Text(text.into())],
            });
        }
        if msgs.is_empty() {
            return Err("sampling request without messages".into());
        }
        let mut cfg = cfg.clone();
        cfg.ep.stream = false;
        if let Some(n) = p.get("maxTokens").and_then(Json::u64) {
            cfg.ep.max_tokens = cfg.ep.max_tokens.min(n.max(1));
        }
        let system = p.get("systemPrompt").and_then(Json::str);
        let kind = format!("mcp.sampling:{server}");
        let r = model_call(&st, &pod, &cfg, &trace, &kind, system, &msgs, &[])?;
        Json::parse(&format!(
            r#"{{"role":"assistant","content":{{"type":"text","text":{}}},"model":{},"stopReason":"endTurn"}}"#,
            esc(&r.text),
            esc(&cfg.ep.model)
        ))
        .map_err(|e| e.to_string())
    })
}

fn run_agent(
    st: &Shared,
    pod: &Pod,
    cfg: &Config,
    trace: &str,
    goal: &str,
    slot: &Arc<Mutex<mpsc::Sender<String>>>,
    resume: bool,
) -> Result<String, String> {
    let (mut specs, mut routes, notes) = builtin_specs(cfg, &pod.caps);
    for n in notes {
        record(st, pod, step(pod, trace, "note", "tools", n));
    }
    // MCP 服务器：先列出工具（akd 连过去，按 Pod 的 NetworkPolicy 出站规则检查）
    let mut sessions: Vec<crate::mcp::Session> = Vec::new();
    for (name, url) in &cfg.mcp {
        if !pod.caps.iter().any(|c| c == "http") {
            let mut s = step(
                pod,
                trace,
                "error",
                &format!("mcp:{name}"),
                "MCP servers need cap \"http\"; skipped".into(),
            );
            s.ok = false;
            record(st, pod, s);
            continue;
        }
        let start = Instant::now();
        let mut sess = match url.strip_prefix("stdio:") {
            Some(cmd_name) => match cfg.mcp_stdio.iter().find(|(n, _)| n == cmd_name) {
                Some((_, cmd)) => crate::mcp::Session::stdio(name, cmd, trace),
                None => {
                    let mut s = step(
                        pod,
                        trace,
                        "error",
                        &format!("mcp:{name}"),
                        format!(
                            "no stdio MCP server {cmd_name:?} is registered (mcpStdio in {}/{})",
                            crate::modelcfg::SYSTEM_NS,
                            crate::modelcfg::CONFIGMAP
                        ),
                    );
                    s.ok = false;
                    record(st, pod, s);
                    continue;
                }
            },
            None => crate::mcp::Session::new(name, url, pod.egress.clone(), trace),
        };
        if cfg.mcp_sampling {
            sess.set_sampler(sampler(st, pod, cfg, trace, name));
        }
        match sess.initialize().and_then(|_| sess.list_tools()) {
            Ok(tools) => {
                let idx = sessions.len();
                let got = add_mcp_tools(&mut specs, &mut routes, name, idx, &tools, &sess.caps);
                sessions.push(sess);
                let mut s = step(
                    pod,
                    trace,
                    "mcp",
                    name,
                    format!("{url}: {} tool(s): {}", got.len(), got.join(",")),
                );
                s.latency_ms = start.elapsed().as_millis() as u64;
                record(st, pod, s);
            }
            Err(e) => {
                let mut s = step(pod, trace, "error", &format!("mcp:{name}"), e);
                s.ok = false;
                record(st, pod, s);
            }
        }
    }
    let system = cfg
        .system
        .clone()
        .unwrap_or_else(|| DEFAULT_AGENT_SYSTEM.to_string());
    // 接着做时从持久的状态开始，否则从任务开始
    let saved = if resume {
        st.lock()
            .unwrap()
            .model_runs
            .get(&(pod.id, "AGENT".to_string()))
            .and_then(|r| r.agent.clone())
    } else {
        None
    };
    let mut lp = match saved {
        Some(lp) => {
            let open = lp.calls.iter().filter(|c| c.result.is_none()).count();
            record(
                st,
                pod,
                step(
                    pod,
                    trace,
                    "resume",
                    "agent",
                    format!(
                        "continuing after {} model step(s); {} of {} tool call(s) of the last step still to do",
                        lp.step,
                        open,
                        lp.calls.len()
                    ),
                ),
            );
            lp
        }
        None => Loop {
            messages: vec![Message::user(goal)],
            ..Loop::default()
        },
    };
    save_loop(st, pod, &lp)?;
    // 决策记录里最后一次写下的工具定义（变了才再写）
    let mut recorded_tools: Option<String> = None;
    loop {
        // Pod 被删掉或者重排了：不再调模型
        liveness(st, pod)?;
        if !lp.calls.is_empty() {
            exec_calls(st, pod, cfg, trace, slot, &routes, &sessions, &mut lp)?;
            mcp_refresh(st, pod, trace, &mut sessions, &mut specs, &mut routes);
            let results = lp
                .calls
                .iter()
                .map(|c| {
                    let (ok, text) = c.result.clone().unwrap_or((false, "no result".into()));
                    Block::ToolResult {
                        id: c.id.clone(),
                        content: text,
                        error: !ok,
                    }
                })
                .collect();
            lp.messages.push(Message {
                role: Role::User,
                blocks: results,
            });
            lp.calls.clear();
            save_loop(st, pod, &lp)?;
        }
        if lp.step >= cfg.max_steps {
            return Err(format!(
                "agent stopped after {} step(s) without a final answer (maxSteps)",
                cfg.max_steps
            ));
        }
        // 工具定义也占上下文
        let tool_tokens = crate::tokens::count_request(&cfg.ep.model, None, &[], &specs);
        let dropped = trim_agent_for(
            &cfg.ep.model,
            Some(&system),
            &mut lp.messages,
            cfg.context_tokens.saturating_sub(tool_tokens).max(256),
        );
        if dropped > 0 {
            record(
                st,
                pod,
                step(
                    pod,
                    trace,
                    "context",
                    "agent",
                    format!(
                        "dropped {dropped} oldest step(s) to fit {} tokens",
                        cfg.context_tokens
                    ),
                ),
            );
        }
        let n = lp.step + 1;
        let kind = format!("agent step {n}");
        let reply = model_call(
            st,
            pod,
            cfg,
            trace,
            &kind,
            Some(&system),
            &lp.messages,
            &specs,
        )?;
        lp.tokens += reply.input_tokens + reply.output_tokens;
        lp.cost += cost_of(cfg, &reply);
        let mut blocks = Vec::new();
        if !reply.text.is_empty() {
            blocks.push(Block::Text(reply.text.clone()));
        }
        let mut calls = Vec::new();
        for (i, (id, name, args)) in reply.calls.iter().enumerate() {
            let id = if id.is_empty() {
                format!("call_{n}_{i}")
            } else {
                id.clone()
            };
            blocks.push(Block::ToolUse {
                id: id.clone(),
                name: name.clone(),
                input: args.clone(),
            });
            calls.push(plan_call(&routes, id, name, args));
        }
        let out = Message {
            role: Role::Assistant,
            blocks,
        };
        // 决策记录（决策回放用，见 replay.rs）：这一步模型看到的新消息和它的回答；
        // 第一步和工具列表变了的时候带上工具定义和系统提示词
        {
            let from = lp
                .messages
                .iter()
                .rposition(|m| m.role == Role::Assistant)
                .map_or(0, |i| i + 1);
            let tj = crate::json::arr(specs.iter().map(crate::replay::spec_json));
            let new_tools = recorded_tools.as_deref() != Some(tj.as_str());
            let detail = crate::replay::decision_detail(
                n,
                depth(),
                &format!("{}/{}", cfg.ep.provider.name(), cfg.ep.model),
                &lp.messages[from..],
                &out,
                new_tools.then_some(&specs[..]),
                new_tools.then_some(system.as_str()),
            );
            if new_tools {
                recorded_tools = Some(tj);
            }
            record(st, pod, step(pod, trace, "decision", "agent", detail));
        }
        lp.messages.push(out);
        lp.step = n;
        lp.calls = calls;
        save_loop(st, pod, &lp)?;
        if lp.calls.is_empty() {
            return Ok(clip_answer(&reply.text));
        }
        // 工具用掉的预算也算：下一轮之前再检查
    }
}

/// 一个工具调用有了结果：记进循环、指标、执行记录和事件流
fn finish_call(
    st: &Shared,
    pod: &Pod,
    trace: &str,
    lp: &mut Loop,
    i: usize,
    ok: bool,
    text: String,
    ms: u64,
) {
    let text = model::clip(&text, MAX_TOOL_RESULT);
    let name = lp.calls[i].name.clone();
    *h().metrics
        .tools
        .entry((
            pod.ns.clone(),
            name.clone(),
            if ok { "ok" } else { "error" }.into(),
        ))
        .or_default() += 1;
    let mut s = step(
        pod,
        trace,
        "tool",
        &name,
        format!(
            "args={} -> {}{:?}",
            model::clip(&lp.calls[i].args.to_string(), 200),
            if ok { "" } else { "error " },
            model::clip(&text, 300)
        ),
    );
    s.ok = ok;
    s.latency_ms = ms;
    record(st, pod, s);
    {
        let mut s = st.lock().unwrap();
        if hstore::writable(&s, pod.epoch) {
            s.event(
                &pod.node,
                &format!("task:{}", pod.id),
                "agent.tool",
                &format!("trace={trace} {name} {}", if ok { "ok" } else { "error" }),
            );
        }
    }
    lp.calls[i].result = Some((ok, text));
}

/// 模型调的 `ask_model` / `chat_send` / `sub_agent` / `terminal_write`：控制面自己做，但先让节点按 Pod 的权限
/// 和 model.before Hook 授权，回答再过一遍节点上的 model.after Hook（被扣下的回答不给模型）。
/// 嵌套的 Agent 最多 [`MAX_AGENT_DEPTH`] 层，模型调用都走同一个 Pod 的预算和限速。
#[allow(clippy::too_many_arguments)]
fn model_tool(
    st: &Shared,
    pod: &Pod,
    cfg: &Config,
    trace: &str,
    slot: &Arc<Mutex<mpsc::Sender<String>>>,
    routes: &BTreeMap<String, Route>,
    call: u64,
    word: &str,
    args: &[String],
) -> Result<(bool, String), String> {
    let arg = |i: usize| {
        args.get(i)
            .map(|a| a.trim_start_matches(TYPED).to_string())
            .unwrap_or_default()
    };
    if word == "model:write" {
        let mut t = arg(0);
        if !t.ends_with('\n') {
            t.push('\n');
        }
        live(st, pod.id, &t);
        return Ok((true, "shown".into()));
    }
    let prompt = match word {
        "model:chat" => arg(1),
        _ => arg(0),
    };
    let (ok, why) = settled(node_tool(
        st,
        pod,
        slot,
        call,
        "model:before",
        &[prompt.clone()],
    ))?;
    if !ok {
        return Ok((false, why));
    }
    let answer = match word {
        "model:ask" => {
            let msgs = [Message::user(&prompt)];
            model_call(
                st,
                pod,
                cfg,
                trace,
                "ask_model",
                cfg.system.as_deref(),
                &msgs,
                &[],
            )
            .map(|r| clip_answer(&r.text))
        }
        "model:chat" => run_chat(st, pod, cfg, trace, "send", &arg(0), &prompt),
        "model:agent" => {
            let d = depth();
            if d >= MAX_AGENT_DEPTH {
                return Ok((
                    false,
                    format!("sub_agent: agents can be nested at most {MAX_AGENT_DEPTH} deep"),
                ));
            }
            let mut sub = cfg.clone();
            if let Ok(n) = arg(1).trim().parse::<u32>() {
                sub.max_steps = sub.max_steps.min(n.max(1));
            }
            record(
                st,
                pod,
                step(
                    pod,
                    trace,
                    "agent",
                    "sub_agent",
                    format!(
                        "nested agent (depth {}) for: {}",
                        d + 1,
                        model::clip(&prompt, 200)
                    ),
                ),
            );
            DEPTH.with(|x| x.set(d + 1));
            let r = run_agent(st, pod, &sub, trace, &prompt, slot, false);
            DEPTH.with(|x| x.set(d));
            r
        }
        other => Err(format!("unknown model tool {other}")),
    };
    let _ = routes;
    match answer {
        Err(e) if e == LOST || e == MOVED => Err(e),
        Err(e) => Ok((false, e)),
        Ok(a) => {
            // 回答过一遍节点上的 model.after Hook
            let call2 = {
                let mut s = st.lock().unwrap();
                if !hstore::writable(&s, pod.epoch) {
                    return Err(LOST.into());
                }
                hstore::alloc_call(&mut s, pod.id, "AGENT")
            };
            let (ok, why) = settled(node_tool(
                st,
                pod,
                slot,
                call2,
                "model:after",
                &[prompt, a.clone()],
            ))?;
            Ok(if ok { (true, a) } else { (false, why) })
        }
    }
}

/// 发给节点的一个调用：(第几个, TOOLCALL 编号, 工具词, 参数, 开始时间, 碰的资源)
type NodeCall = (
    usize,
    u64,
    String,
    Vec<String>,
    Instant,
    crate::toolwaves::Res,
);

/// 一批彼此独立的节点调用：一起发出去、一起等（每个调用一个等待的线程），结果按模型给的顺序记。
/// 做完清空 `wave`
fn run_wave(
    st: &Shared,
    pod: &Pod,
    trace: &str,
    slot: &Arc<Mutex<mpsc::Sender<String>>>,
    lp: &mut Loop,
    wave: &mut Vec<NodeCall>,
) -> Result<(), String> {
    if wave.is_empty() {
        return Ok(());
    }
    let calls = std::mem::take(wave);
    let results: Vec<(bool, String, u64)> = thread::scope(|sc| {
        let hs: Vec<_> = calls
            .iter()
            .map(|(_, call, word, a, start, _)| {
                sc.spawn(move || {
                    let r = node_tool(st, pod, slot, *call, word, a);
                    (r.0, r.1, start.elapsed().as_millis() as u64)
                })
            })
            .collect();
        hs.into_iter()
            .map(|h| h.join().unwrap_or((false, "tool call panicked".into(), 0)))
            .collect()
    });
    let mut lost: Option<String> = None;
    for ((i, ..), (ok, out, ms)) in calls.iter().zip(results) {
        match settled((ok, out)) {
            Ok((ok, out)) => finish_call(st, pod, trace, lp, *i, ok, out, ms),
            // Pod 重新调度了 / 不再是主副本：不记这一次（恢复时按“发出去了没有结果”处理）
            Err(e) => {
                lost.get_or_insert(e);
            }
        }
    }
    save_loop(st, pod, lp)?;
    // 有副作用的调用一有结果就落下来：这之后 akd 重启，它不会被当成“结果未知”
    let effect = calls.iter().any(|(i, ..)| lp.calls[*i].effect);
    if effect && !hstore::durable(st) && !hstore::writable(&st.lock().unwrap(), pod.epoch) {
        return Err(LOST.into());
    }
    match lost {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// 执行模型这一轮要的工具调用（恢复时跳过已经有结果的）。节点上的工具（不是 `model:` 的）按模型给的
/// 顺序分批（toolwaves.rs：互相影响的调用——同一个键、同一个 URL 的写——不在同一批），每个分好编号、
/// 记下“已经发出”（有副作用的先落盘），一批一起发给节点，节点并发执行（并发模式的节点每个调用一条线，
/// 见 ak-agent 的 lanes.rs；老的节点照旧按顺序做）；
/// MCP 工具在节点授权以后各开一个线程并行执行；`model:` 的（ask_model / chat_send / sub_agent）
/// 按顺序当场做。结果按模型给的顺序记进执行记录和下一次的模型请求。副作用之间没有先后。
#[allow(clippy::too_many_arguments)]
fn exec_calls(
    st: &Shared,
    pod: &Pod,
    cfg: &Config,
    trace: &str,
    slot: &Arc<Mutex<mpsc::Sender<String>>>,
    routes: &BTreeMap<String, Route>,
    sessions: &[crate::mcp::Session],
    lp: &mut Loop,
) -> Result<(), String> {
    // 恢复时：发出去了却没有结果的调用（akd 在等它的结果时重启或换了主副本）
    for i in 0..lp.calls.len() {
        let c = &lp.calls[i];
        if c.result.is_some() || c.call == 0 {
            continue;
        }
        if c.effect {
            let e = format!(
                "outcome unknown: tool call {} ({}) was sent to the node before the control plane restarted or failed over, and its result never arrived; it is not repeated",
                c.id, c.name
            );
            *h().metrics
                .outcome_unknown
                .entry(pod.ns.clone())
                .or_default() += 1;
            let mut s = step(pod, trace, "error", &c.name, e.clone());
            s.ok = false;
            record(st, pod, s);
            let mut s = st.lock().unwrap();
            if hstore::writable(&s, pod.epoch) {
                let obj = s.tasks.get(&pod.id).map(crate::state::ObjRef::pod);
                s.event_for(
                    obj,
                    &pod.node,
                    "harness",
                    "agent.outcome-unknown",
                    &format!("trace={trace} {} ({}) not repeated", c.id, c.name),
                );
            }
            return Err(e);
        }
        // 读的工具：再做一次（新的编号，旧编号迟到的结果不认）
        lp.calls[i].call = 0;
    }
    let mut threads: Vec<(usize, thread::JoinHandle<(bool, String)>, Instant)> = Vec::new();
    // 这一批发给节点的调用（见 run_wave）
    let mut node_calls: Vec<NodeCall> = Vec::new();
    for i in 0..lp.calls.len() {
        if lp.calls[i].result.is_some() {
            continue;
        }
        let start = Instant::now();
        let (name, args) = (lp.calls[i].name.clone(), lp.calls[i].args.clone());
        match routes.get(&name) {
            None => finish_call(
                st,
                pod,
                trace,
                lp,
                i,
                false,
                format!("unknown tool {name:?}"),
                0,
            ),
            Some(Route::Node { word, params }) => match positional(params, &args) {
                Err(e) => finish_call(st, pod, trace, lp, i, false, e, 0),
                Ok(a) => {
                    if !word.starts_with("model:") {
                        // 节点上的工具：和这一批里的调用互相影响（同一个键、同一个 URL……）时先做完这一批
                        let res = crate::toolwaves::resource(word, &a);
                        if node_calls
                            .iter()
                            .any(|(.., r)| crate::toolwaves::conflict(r, &res))
                        {
                            run_wave(st, pod, trace, slot, lp, &mut node_calls)?;
                        }
                        let call = begin_call(st, pod, lp, i)?;
                        node_calls.push((i, call, word.clone(), a, start, res));
                        continue;
                    }
                    // 模型的工具（ask_model、sub_agent……）当场按顺序做：前面的那一批先做完
                    run_wave(st, pod, trace, slot, lp, &mut node_calls)?;
                    let call = begin_call(st, pod, lp, i)?;
                    let (ok, out) = model_tool(st, pod, cfg, trace, slot, routes, call, word, &a)?;
                    let ms = start.elapsed().as_millis() as u64;
                    finish_call(st, pod, trace, lp, i, ok, out, ms);
                    save_loop(st, pod, lp)?;
                    // 有副作用的调用一有结果就落下来：这之后 akd 重启，它不会被当成“结果未知”
                    if lp.calls[i].effect
                        && !hstore::durable(st)
                        && !hstore::writable(&st.lock().unwrap(), pod.epoch)
                    {
                        return Err(LOST.into());
                    }
                }
            },
            Some(Route::Mcp { server, tool }) => {
                let sess = &sessions[*server];
                let call = begin_call(st, pod, lp, i)?;
                let (ok, why) = settled(node_tool(
                    st,
                    pod,
                    slot,
                    call,
                    &format!("mcp:{}/{}", sess.name, tool.trim_start_matches('\u{0}')),
                    &[],
                ))?;
                if !ok {
                    let ms = start.elapsed().as_millis() as u64;
                    finish_call(st, pod, trace, lp, i, false, why, ms);
                    save_loop(st, pod, lp)?;
                } else {
                    let mut sess = sess.clone();
                    let tool = tool.clone();
                    threads.push((
                        i,
                        thread::spawn(move || {
                            if tool.starts_with('\u{0}') {
                                return match sess.resource_or_prompt(&tool, &args) {
                                    Ok(t) => (true, t),
                                    Err(e) => (false, e),
                                };
                            }
                            match sess.call_tool(&tool, &args) {
                                Ok((t, err)) => (!err, t),
                                Err(e) => (false, e),
                            }
                        }),
                        start,
                    ));
                }
            }
        }
    }
    if let Err(e) = run_wave(st, pod, trace, slot, lp, &mut node_calls) {
        for (_, j, _) in threads {
            let _ = j.join();
        }
        return Err(e);
    }
    for (i, j, start) in threads {
        let (ok, t) = j.join().unwrap_or((false, "MCP call panicked".into()));
        let ms = start.elapsed().as_millis() as u64;
        finish_call(st, pod, trace, lp, i, ok, t, ms);
    }
    save_loop(st, pod, lp)?;
    // 这一轮的结果落下来再调下一次模型：重启以后不会把做完的调用当成“结果未知”
    if !hstore::durable(st) && !hstore::writable(&st.lock().unwrap(), pod.epoch) {
        return Err(LOST.into());
    }
    Ok(())
}

// ------------------------------------------------------------------ API：执行记录、用量、指标

fn step_line(s: &Step) -> String {
    let mut l = format!(
        "#{:<4} {} {} {:<14} {:<16}",
        s.seq,
        crate::k8s::rfc3339(s.ts),
        s.trace,
        s.kind,
        s.name
    );
    if s.input_tokens + s.output_tokens > 0 {
        let _ = write!(l, " tokens={}/{}", s.input_tokens, s.output_tokens);
    }
    if s.cost > 0.0 {
        let _ = write!(l, " cost=${:.6}", s.cost);
    }
    if s.latency_ms > 0 {
        let _ = write!(l, " {}ms", s.latency_ms);
    }
    if !s.ok {
        l.push_str(" FAILED");
    }
    let _ = write!(l, " {}", s.detail.replace('\n', "\\n"));
    l.push('\n');
    l
}

pub fn transcript(s: &State, ns: &str, pod: &str, text: bool, since: u64) -> Option<String> {
    let mut steps = hstore::steps(s, ns, pod).peekable();
    steps.peek()?;
    let steps = steps.filter(|x| x.seq > since);
    Some(if text {
        steps.map(step_line).collect()
    } else {
        Obj::new()
            .s("namespace", ns)
            .s("pod", pod)
            .raw("steps", &crate::json::arr(steps.map(hstore::step_json)))
            .finish()
    })
}

pub fn transcripts_list(s: &State, ns: Option<&str>, text: bool) -> String {
    let pods = hstore::trace_pods(s);
    let items = pods.iter().filter(|((n, _), ..)| ns.is_none_or(|x| x == n));
    if text {
        let mut o = format!(
            "{:<16} {:<32} {:>6} {}\n",
            "NAMESPACE", "POD", "STEPS", "LAST TRACE"
        );
        for ((n, p), c, last) in items {
            let _ = writeln!(
                o,
                "{:<16} {:<32} {:>6} {}",
                n,
                p,
                c,
                last.map(|s| s.trace.as_str()).unwrap_or("-")
            );
        }
        o
    } else {
        crate::json::arr(items.map(|((n, p), c, last)| {
            Obj::new()
                .s("namespace", n)
                .s("pod", p)
                .n("steps", c)
                .s("lastTrace", last.map(|s| s.trace.as_str()).unwrap_or(""))
                .n("lastSeq", last.map(|s| s.seq).unwrap_or(0))
                .n("lastTs", last.map(|s| s.ts).unwrap_or(0))
                .finish()
        }))
    }
}

/// `GET /usage`：每个命名空间、Pod、模型的累计用量，加上当天和当月（UTC）的
pub fn usage(s: &State, text: bool) -> String {
    let now = crate::state::unix_now();
    let today = now / 86400;
    let month = hstore::month_of(today);
    let uj = |u: &Usage| {
        Obj::new()
            .n("calls", u.calls)
            .n("errors", u.errors)
            .n("inputTokens", u.input)
            .n("outputTokens", u.output)
            .raw("costUSD", &Json::Num(u.cost).to_string())
    };
    let mut nss = Vec::new();
    let mut pods = Vec::new();
    let mut models = Vec::new();
    for (k, l) in s.model_usage.iter() {
        if let Some(n) = k.strip_prefix("ns/") {
            nss.push((n.to_string(), l));
        } else if let Some((n, p)) = k.strip_prefix("pod/").and_then(|r| r.split_once('/')) {
            pods.push((n.to_string(), p.to_string(), l));
        } else if let Some(r) = k.strip_prefix("model/") {
            let mut it = r.splitn(3, '/');
            let (n, pr, m) = (
                it.next().unwrap_or(""),
                it.next().unwrap_or(""),
                it.next().unwrap_or(""),
            );
            models.push((n.to_string(), pr.to_string(), m.to_string(), l));
        }
    }
    if text {
        let mut o = format!(
            "{:<16} {:<32} {:>6} {:>6} {:>10} {:>10} {:>12} {:>10} {:>12} {:>12}\n",
            "NAMESPACE",
            "POD",
            "CALLS",
            "ERRORS",
            "IN",
            "OUT",
            "COST(USD)",
            "TODAY(TOK)",
            "TODAY(USD)",
            "MONTH(USD)"
        );
        let row = |o: &mut String, n: &str, p: &str, l: &hstore::Ledger| {
            let u = &l.total;
            let d = l.daily_at(now);
            let m = l.monthly_at(now);
            let _ = writeln!(
                o,
                "{:<16} {:<32} {:>6} {:>6} {:>10} {:>10} {:>12.6} {:>10} {:>12.6} {:>12.6}",
                n,
                p,
                u.calls,
                u.errors,
                u.input,
                u.output,
                u.cost,
                d.tokens(),
                d.cost,
                m.cost
            );
        };
        for (n, l) in &nss {
            row(&mut o, n, "*", l);
        }
        for (n, p, l) in &pods {
            row(&mut o, n, p, l);
        }
        for (n, pr, m, l) in &models {
            row(&mut o, n, &format!("model:{pr}/{m}"), l);
        }
        return o;
    }
    let with_windows = |o: Obj, l: &hstore::Ledger| {
        o.raw(
            "daily",
            &uj(&l.daily_at(now))
                .s("day", &hstore::day_name(today))
                .finish(),
        )
        .raw(
            "monthly",
            &uj(&l.monthly_at(now))
                .s("month", &hstore::month_name(month))
                .finish(),
        )
    };
    Obj::new()
        .raw(
            "namespaces",
            &crate::json::arr(
                nss.iter()
                    .map(|(n, l)| with_windows(uj(&l.total).s("namespace", n), l).finish()),
            ),
        )
        .raw(
            "pods",
            &crate::json::arr(pods.iter().map(|(n, p, l)| {
                with_windows(uj(&l.total).s("namespace", n).s("pod", p), l).finish()
            })),
        )
        .raw(
            "models",
            &crate::json::arr(models.iter().map(|(n, pr, m, l)| {
                with_windows(
                    uj(&l.total)
                        .s("namespace", n)
                        .s("provider", pr)
                        .s("model", m),
                    l,
                )
                .finish()
            })),
        )
        .finish()
}

fn lbl(v: &str) -> String {
    v.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

/// Prometheus 文本格式（0.0.4）的指标
pub fn metrics(s: &State) -> String {
    let g = h();
    let m = &g.metrics;
    let mut o = String::new();
    let head = |o: &mut String, name: &str, kind: &str, help: &str| {
        let _ = writeln!(o, "# HELP {name} {help}\n# TYPE {name} {kind}");
    };
    head(
        &mut o,
        "ak_model_requests_total",
        "counter",
        "Model calls by namespace, provider, model and outcome.",
    );
    for ((ns, p, mdl, out), v) in &m.calls {
        let _ = writeln!(
            o,
            "ak_model_requests_total{{namespace=\"{}\",provider=\"{}\",model=\"{}\",outcome=\"{}\"}} {v}",
            lbl(ns), lbl(p), lbl(mdl), out
        );
    }
    head(
        &mut o,
        "ak_model_errors_total",
        "counter",
        "Failed model calls by error kind (after retries).",
    );
    for ((ns, p, k), v) in &m.errors {
        let _ = writeln!(
            o,
            "ak_model_errors_total{{namespace=\"{}\",provider=\"{}\",kind=\"{}\"}} {v}",
            lbl(ns),
            lbl(p),
            k
        );
    }
    head(
        &mut o,
        "ak_model_retries_total",
        "counter",
        "Retried model requests by error kind.",
    );
    for ((p, k), v) in &m.retries {
        let _ = writeln!(
            o,
            "ak_model_retries_total{{provider=\"{}\",kind=\"{}\"}} {v}",
            lbl(p),
            k
        );
    }
    head(
        &mut o,
        "ak_model_tokens_total",
        "counter",
        "Tokens reported by the provider (or estimated by the mock).",
    );
    for ((ns, p, mdl, dir), v) in &m.tokens {
        let _ = writeln!(
            o,
            "ak_model_tokens_total{{namespace=\"{}\",provider=\"{}\",model=\"{}\",direction=\"{dir}\"}} {v}",
            lbl(ns), lbl(p), lbl(mdl)
        );
    }
    head(
        &mut o,
        "ak_model_cost_usd_total",
        "counter",
        "Cost at the configured prices, in US dollars.",
    );
    for ((ns, p, mdl), v) in &m.cost {
        let _ = writeln!(
            o,
            "ak_model_cost_usd_total{{namespace=\"{}\",provider=\"{}\",model=\"{}\"}} {}",
            lbl(ns),
            lbl(p),
            lbl(mdl),
            Json::Num(*v)
        );
    }
    head(
        &mut o,
        "ak_model_request_duration_seconds",
        "histogram",
        "Model call latency including retries.",
    );
    for ((p, mdl), hist) in &m.latency {
        let l = format!("provider=\"{}\",model=\"{}\"", lbl(p), lbl(mdl));
        for (i, b) in BUCKETS.iter().enumerate() {
            let _ = writeln!(
                o,
                "ak_model_request_duration_seconds_bucket{{{l},le=\"{b}\"}} {}",
                hist.counts[i]
            );
        }
        let _ = writeln!(
            o,
            "ak_model_request_duration_seconds_bucket{{{l},le=\"+Inf\"}} {}",
            hist.n
        );
        let _ = writeln!(
            o,
            "ak_model_request_duration_seconds_sum{{{l}}} {}",
            Json::Num(hist.sum)
        );
        let _ = writeln!(
            o,
            "ak_model_request_duration_seconds_count{{{l}}} {}",
            hist.n
        );
    }
    head(
        &mut o,
        "ak_agent_tool_calls_total",
        "counter",
        "Tool calls made by the model through the agent loop.",
    );
    for ((ns, t, out), v) in &m.tools {
        let _ = writeln!(
            o,
            "ak_agent_tool_calls_total{{namespace=\"{}\",tool=\"{}\",outcome=\"{out}\"}} {v}",
            lbl(ns),
            lbl(t)
        );
    }
    head(
        &mut o,
        "ak_agent_runs_total",
        "counter",
        "ask / chat / agent requests by outcome.",
    );
    for ((ns, k, out), v) in &m.runs {
        let _ = writeln!(
            o,
            "ak_agent_runs_total{{namespace=\"{}\",kind=\"{k}\",outcome=\"{out}\"}} {v}",
            lbl(ns)
        );
    }
    head(
        &mut o,
        "ak_model_budget_refusals_total",
        "counter",
        "Model calls refused because a budget was exhausted.",
    );
    for (ns, v) in &m.budget_refusals {
        let _ = writeln!(
            o,
            "ak_model_budget_refusals_total{{namespace=\"{}\"}} {v}",
            lbl(ns)
        );
    }
    head(
        &mut o,
        "ak_model_rate_limited_total",
        "counter",
        "Model calls that had to wait for the namespace rate limit.",
    );
    for (ns, v) in &m.rate_limited {
        let _ = writeln!(
            o,
            "ak_model_rate_limited_total{{namespace=\"{}\"}} {v}",
            lbl(ns)
        );
    }
    head(
        &mut o,
        "ak_agent_resumed_total",
        "counter",
        "Requests continued from the saved state after a control-plane restart or failover.",
    );
    for ((ns, k), v) in &m.resumed {
        let _ = writeln!(
            o,
            "ak_agent_resumed_total{{namespace=\"{}\",kind=\"{k}\"}} {v}",
            lbl(ns)
        );
    }
    head(
        &mut o,
        "ak_agent_replayed_total",
        "counter",
        "Resent requests answered from the saved result.",
    );
    for ((ns, k), v) in &m.replayed {
        let _ = writeln!(
            o,
            "ak_agent_replayed_total{{namespace=\"{}\",kind=\"{k}\"}} {v}",
            lbl(ns)
        );
    }
    head(
        &mut o,
        "ak_agent_outcome_unknown_total",
        "counter",
        "Side-effecting tool calls whose result was lost in a restart; the loop ended instead of repeating them.",
    );
    for (ns, v) in &m.outcome_unknown {
        let _ = writeln!(
            o,
            "ak_agent_outcome_unknown_total{{namespace=\"{}\"}} {v}",
            lbl(ns)
        );
    }
    drop(g);
    head(
        &mut o,
        "ak_agent_conversations",
        "gauge",
        "Chat conversations kept (persisted with the control-plane state).",
    );
    let _ = writeln!(o, "ak_agent_conversations {}", s.model_sessions.len());
    head(
        &mut o,
        "ak_agent_inflight",
        "gauge",
        "ask / chat / agent requests saved as not yet answered.",
    );
    let _ = writeln!(
        o,
        "ak_agent_inflight {}",
        s.model_runs.values().filter(|r| r.done.is_none()).count()
    );
    // 集群本身的几个量
    head(
        &mut o,
        "ak_nodes",
        "gauge",
        "Registered nodes by connection state.",
    );
    let up = s.nodes.values().filter(|n| n.connected).count();
    let _ = writeln!(o, "ak_nodes{{state=\"connected\"}} {up}");
    let _ = writeln!(
        o,
        "ak_nodes{{state=\"disconnected\"}} {}",
        s.nodes.len() - up
    );
    head(&mut o, "ak_pods", "gauge", "Pods by phase.");
    let mut phases: BTreeMap<String, u64> = BTreeMap::new();
    for t in s.tasks.values() {
        *phases.entry(format!("{:?}", t.phase)).or_default() += 1;
    }
    for (p, v) in phases {
        let _ = writeln!(o, "ak_pods{{phase=\"{p}\"}} {v}");
    }
    o
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modelcfg::WordTool;

    #[test]
    fn tool_specs_follow_config_and_caps() {
        let cfg = Config {
            tools: vec![
                "kv".into(),
                "http".into(),
                "file_read".into(),
                "bogus".into(),
            ],
            words: vec![WordTool {
                name: "double".into(),
                params: vec!["n".into()],
                description: "doubles n".into(),
            }],
            ..Config::default()
        };
        let (specs, routes, notes) = builtin_specs(&cfg, &["kv".to_string()]);
        let names: Vec<&str> = specs.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["kv_get", "kv_set", "file_read", "word_double"]);
        assert!(notes.iter().any(|n| n.contains("http_request needs cap")));
        assert!(notes.iter().any(|n| n.contains("bogus")));
        assert_eq!(
            routes["kv_set"],
            Route::Node {
                word: "kv!".into(),
                params: vec!["key".into(), "value".into()]
            }
        );
        assert_eq!(
            routes["word_double"],
            Route::Node {
                word: "word:double".into(),
                params: vec!["n".into()]
            }
        );
        let s = &specs[1].schema;
        assert_eq!(
            s.get("required").and_then(Json::arr).map(|a| a.len()),
            Some(2)
        );
        let a = positional(
            &["key".into(), "value".into()],
            &Json::parse(r#"{"key":"a","value":5}"#).unwrap(),
        )
        .unwrap();
        assert_eq!(a, vec!["a", "5"]);
    }

    #[test]
    fn chat_context_is_trimmed_oldest_first() {
        let mut msgs = Vec::new();
        for i in 0..10 {
            msgs.push(Message::user(&format!("question {i} {}", "x".repeat(400))));
            msgs.push(Message::assistant(&format!(
                "answer {i} {}",
                "y".repeat(400)
            )));
        }
        msgs.push(Message::user("latest"));
        let dropped = trim_chat(Some("sys"), &mut msgs, 600);
        assert!(!dropped.is_empty());
        assert_eq!(dropped[0].text().split(' ').nth(1), Some("0"));
        assert_eq!(msgs.last().unwrap().text(), "latest");
        assert_eq!(msgs[0].role, Role::User);
        assert!(est("", Some("sys"), &msgs) <= 600);
        // 只剩最新一条时不再丢
        let mut one = vec![Message::user(&"z".repeat(10_000))];
        assert!(trim_chat(None, &mut one, 256).is_empty());
    }

    #[test]
    fn agent_context_keeps_the_goal() {
        let mut msgs = vec![Message::user("goal")];
        for i in 0..6 {
            msgs.push(Message {
                role: Role::Assistant,
                blocks: vec![Block::ToolUse {
                    id: format!("c{i}"),
                    name: "kv_get".into(),
                    input: Json::Obj(vec![]),
                }],
            });
            msgs.push(Message {
                role: Role::User,
                blocks: vec![Block::ToolResult {
                    id: format!("c{i}"),
                    content: "r".repeat(800),
                    error: false,
                }],
            });
        }
        let n = trim_agent(None, &mut msgs, 600);
        assert!(n > 0);
        assert!(msgs[0].text().starts_with("goal"));
        assert!(msgs[0].text().contains("dropped"));
        assert_eq!(msgs[1].role, Role::Assistant);
        assert_eq!(msgs.len() % 2, 1);
    }

    fn pod(ns: &str) -> Pod {
        Pod {
            id: 999_000 + ns.len() as u64,
            ns: ns.into(),
            name: "p".into(),
            node: "n".into(),
            caps: vec![],
            egress: None,
            epoch: 0,
        }
    }

    #[test]
    fn budgets_refuse_when_exhausted() {
        let st = crate::new_state();
        let p = pod("budget-test-ns");
        let cfg = Config {
            pod_budget_tokens: Some(100),
            ..Config::default()
        };
        assert!(check_budget(&st, &p, &cfg).is_ok());
        charge(
            &st,
            &p,
            &cfg,
            &Usage {
                calls: 1,
                input: 150,
                ..Usage::default()
            },
        )
        .unwrap();
        let e = check_budget(&st, &p, &cfg).unwrap_err();
        assert!(
            e.contains("budget exhausted: pod budget-test-ns/p has used 150 of its 100 tokens"),
            "{e}"
        );
        let cfg = Config {
            ns_budget_usd: Some(0.01),
            ..Config::default()
        };
        charge(
            &st,
            &p,
            &cfg,
            &Usage {
                cost: 0.02,
                ..Usage::default()
            },
        )
        .unwrap();
        assert!(check_budget(&st, &p, &cfg)
            .unwrap_err()
            .contains("namespace budget-test-ns has spent $0.0200"));
        // 账本在状态里：持久化来回以后预算还是用完的
        let snap = crate::persist::snapshot(&st.lock().unwrap());
        let st2 = crate::new_state();
        crate::persist::restore(&mut st2.lock().unwrap(), &snap).unwrap();
        assert!(check_budget(&st2, &p, &cfg).is_err());
    }

    #[test]
    fn rate_limit_waits_then_refuses() {
        let st = crate::new_state();
        let p = pod("rate-test-ns");
        let far = Instant::now() + Duration::from_secs(5);
        assert!(rate_limit(&st, &p, 2, far).is_ok());
        assert!(rate_limit(&st, &p, 2, far).is_ok());
        // 第三次要等将近一分钟，超过了截止时间
        let e = rate_limit(&st, &p, 2, Instant::now() + Duration::from_millis(100)).unwrap_err();
        assert!(e.contains("limited to 2 calls per minute"));
        assert!(h().metrics.rate_limited.get(&p.ns).copied() >= Some(1));
        // 窗口在状态里
        assert_eq!(st.lock().unwrap().model_rate[&p.ns].ms.len(), 2);
    }

    #[test]
    fn transcript_and_metrics_render() {
        let st = crate::new_state();
        let p = pod("metrics-test-ns");
        let mut s = step(&p, "abc", "tool", "kv_get", "args={} -> \"1\"".into());
        s.latency_ms = 3;
        record(&st, &p, s);
        let g = st.lock().unwrap();
        let t = transcript(&g, &p.ns, &p.name, true, 0).unwrap();
        assert!(t.contains("abc tool"), "{t}");
        let j = transcript(&g, &p.ns, &p.name, false, 0).unwrap();
        assert!(Json::parse(&j).is_ok());
        assert!(transcript(&g, &p.ns, "nope", false, 0).is_none());
        drop(g);
        *h().metrics
            .calls
            .entry((p.ns.clone(), "mock".into(), "m\"x".into(), "ok".into()))
            .or_default() += 1;
        let m = metrics(&State::default());
        assert!(m.contains("# TYPE ak_model_requests_total counter"));
        assert!(m.contains(r#"ak_model_requests_total{namespace="metrics-test-ns",provider="mock",model="m\"x",outcome="ok"} 1"#));
    }

    #[test]
    fn outcome_unknown_for_side_effects_in_flight() {
        let st = crate::new_state();
        let p = pod("resume-test-ns");
        let (tx, _rx) = mpsc::channel();
        let slot = Arc::new(Mutex::new(tx));
        let routes = BTreeMap::new();
        let mut lp = Loop::default();
        // 有副作用、发出去了、没有结果：不再做，循环以“结果未知”结束
        lp.calls.push(ToolCall {
            id: "c1".into(),
            name: "kv_set".into(),
            args: Json::Obj(vec![]),
            call: 3,
            effect: true,
            result: None,
        });
        let e = exec_calls(
            &st,
            &p,
            &Config::default(),
            "t",
            &slot,
            &routes,
            &[],
            &mut lp,
        )
        .unwrap_err();
        assert!(
            e.starts_with("outcome unknown: tool call c1 (kv_set)"),
            "{e}"
        );
        // 读的工具：再做一次（这里路由表是空的，所以结果是 unknown tool，但不会是结果未知）
        lp.calls[0].effect = false;
        exec_calls(
            &st,
            &p,
            &Config::default(),
            "t",
            &slot,
            &routes,
            &[],
            &mut lp,
        )
        .unwrap();
        assert_eq!(lp.calls[0].call, 0);
        assert!(lp.calls[0]
            .result
            .as_ref()
            .is_some_and(|r| r.1.contains("unknown tool")));
    }
}
