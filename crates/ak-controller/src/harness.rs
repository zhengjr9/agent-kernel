//! Agent harness（模型这一侧）：`ask` / `chat` / `agent` 三种工具在控制面的实现。
//!
//! - `ask`：一问一答（老接口，没有配置时行为和以前一样：`AK_LLM_CMD` 或模拟答案）；
//! - `chat`：多轮对话，历史按 (Pod, 会话名) 存在 akd 内存里，超过上下文窗口时丢掉或总结最早的几轮；
//! - `agent`：模型驱动的循环。Pod 声明模型能调哪些工具（内置工具、Pod 程序里导出的词、MCP 服务器），
//!   akd 把它们作为 function/tool 定义发给模型；模型要调工具时 akd 发 `TOOLCALL` 给 Pod 所在的节点，
//!   节点按任务的权限检查、经 tool.call Hook 执行（NetworkPolicy、卷的挂载表照常生效），结果送回模型，
//!   直到模型给出答案、或者到了步数 / 预算上限。
//!
//! 每次调用都记账（token、按配置的价格算的费用）、检查命名空间和 Pod 的预算、按命名空间限速，
//! 每一步记进 Pod 的执行记录（`/transcripts/<ns>/<pod>`），指标在 `/metrics`（Prometheus 文本格式）。
//! 这些都在 akd 进程内存里：akd 重启或切换主副本后会话历史、记录和用量从零开始（预算也是）。
use crate::json::{esc, Json, Obj};
use crate::model::{self, Block, Failure, Message, Reply, Request, Role, ToolSpec};
use crate::modelcfg::Config;
use crate::state::State;
use crate::Shared;
use ak_proto::{Line, Msg};
use std::collections::{BTreeMap, VecDeque};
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
const MAX_STEPS_PER_POD: usize = 500;
const MAX_PODS: usize = 512;
const MAX_CONVS: usize = 1024;
const DEFAULT_AGENT_SYSTEM: &str = "You are an agent running inside the AI-native agent kernel. \
Use the provided tools when they help with the task. When you are done, reply with the final answer only.";

// ------------------------------------------------------------------ 全局状态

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
}

#[derive(Debug, Clone, Default)]
pub struct Usage {
    pub calls: u64,
    pub errors: u64,
    pub input: u64,
    pub output: u64,
    pub cost: f64,
}

/// 一步执行记录
#[derive(Debug, Clone)]
pub struct Step {
    pub seq: u64,
    pub ts: u64,
    pub trace: String,
    pub task: u64,
    /// ask chat agent summarize tool retry error answer
    pub kind: String,
    pub name: String,
    pub detail: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cost: f64,
    pub latency_ms: u64,
    pub ok: bool,
}

#[derive(Default)]
struct Transcript {
    steps: VecDeque<Step>,
    next: u64,
    last: u64,
}

#[derive(Default)]
struct Conv {
    system: Option<String>,
    summary: Option<String>,
    messages: Vec<Message>,
    used: u64,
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
}

/// 一个正在进行的请求：节点重新注册后会把请求再发一遍，这时只换掉回答的连接
struct Inflight {
    tx: Arc<Mutex<mpsc::Sender<String>>>,
}

#[derive(Default)]
struct Harness {
    convs: BTreeMap<(u64, String), Conv>,
    ns_usage: BTreeMap<String, Usage>,
    pod_usage: BTreeMap<(String, String), Usage>,
    rate: BTreeMap<String, VecDeque<Instant>>,
    transcripts: BTreeMap<(String, String), Transcript>,
    metrics: Metrics,
    /// (任务, 调用编号) → 等节点回 TOOLRESULT 的一方
    pending: BTreeMap<(u64, u64), mpsc::Sender<(bool, String)>>,
    next_call: u64,
    /// (任务, 动词, 内容的哈希)
    inflight: BTreeMap<(u64, String, u64), Inflight>,
    /// 正在跑 Agent 循环的任务（一个任务同时只跑一个）
    agents: std::collections::BTreeSet<u64>,
    tick: u64,
}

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

fn record(pod: &Pod, mut step: Step) {
    let mut g = h();
    g.tick += 1;
    let tick = g.tick;
    if !g
        .transcripts
        .contains_key(&(pod.ns.clone(), pod.name.clone()))
        && g.transcripts.len() >= MAX_PODS
    {
        // 最久没动过的 Pod 的记录让位
        if let Some(k) = g
            .transcripts
            .iter()
            .min_by_key(|(_, t)| t.last)
            .map(|(k, _)| k.clone())
        {
            g.transcripts.remove(&k);
        }
    }
    let t = g
        .transcripts
        .entry((pod.ns.clone(), pod.name.clone()))
        .or_default();
    t.next += 1;
    step.seq = t.next;
    t.last = tick;
    t.steps.push_back(step);
    while t.steps.len() > MAX_STEPS_PER_POD {
        t.steps.pop_front();
    }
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

fn alive(st: &Shared, pod: &Pod) -> bool {
    st.lock().unwrap().tasks.get(&pod.id).is_some_and(|t| {
        t.phase == crate::state::Phase::Running && t.node.as_deref() == Some(pod.node.as_str())
    })
}

// ------------------------------------------------------------------ 预算、限速、记账

fn check_budget(pod: &Pod, cfg: &Config) -> Result<(), String> {
    let g = h();
    let ns = g.ns_usage.get(&pod.ns).cloned().unwrap_or_default();
    let p = g
        .pod_usage
        .get(&(pod.ns.clone(), pod.name.clone()))
        .cloned()
        .unwrap_or_default();
    let tok = |u: &Usage| u.input + u.output;
    if let Some(b) = cfg.ns_budget_usd {
        if ns.cost >= b {
            return Err(format!(
                "model budget exhausted: namespace {} has spent ${:.4} of its ${b:.4} budget",
                pod.ns, ns.cost
            ));
        }
    }
    if let Some(b) = cfg.ns_budget_tokens {
        if tok(&ns) >= b {
            return Err(format!(
                "model budget exhausted: namespace {} has used {} of its {b} tokens",
                pod.ns,
                tok(&ns)
            ));
        }
    }
    if let Some(b) = cfg.pod_budget_usd {
        if p.cost >= b {
            return Err(format!(
                "model budget exhausted: pod {}/{} has spent ${:.4} of its ${b:.4} budget",
                pod.ns, pod.name, p.cost
            ));
        }
    }
    if let Some(b) = cfg.pod_budget_tokens {
        if tok(&p) >= b {
            return Err(format!(
                "model budget exhausted: pod {}/{} has used {} of its {b} tokens",
                pod.ns,
                pod.name,
                tok(&p)
            ));
        }
    }
    Ok(())
}

/// 每个命名空间每分钟最多 `per_min` 次：满了就等（最多到 `deadline`）。
fn rate_limit(ns: &str, per_min: u32, deadline: Instant) -> Result<(), String> {
    if per_min == 0 {
        return Ok(());
    }
    let window = Duration::from_secs(60);
    let mut counted = false;
    loop {
        let wait = {
            let mut g = h();
            let q = g.rate.entry(ns.to_string()).or_default();
            let now = Instant::now();
            while q.front().is_some_and(|t| now.duration_since(*t) >= window) {
                q.pop_front();
            }
            if q.len() < per_min as usize {
                q.push_back(now);
                return Ok(());
            }
            if !counted {
                counted = true;
                *g.metrics.rate_limited.entry(ns.to_string()).or_default() += 1;
            }
            let q = g.rate.get(ns).unwrap();
            (*q.front().unwrap() + window).saturating_duration_since(now)
        };
        if Instant::now() + wait > deadline {
            return Err(format!(
                "model rate limit: namespace {ns} is limited to {per_min} calls per minute"
            ));
        }
        thread::sleep(wait.min(Duration::from_millis(500)));
    }
}

fn cost_of(cfg: &Config, r: &Reply) -> f64 {
    (r.input_tokens as f64 * cfg.price_in + r.output_tokens as f64 * cfg.price_out) / 1e6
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
    if let Err(e) = check_budget(pod, cfg) {
        *h().metrics
            .budget_refusals
            .entry(pod.ns.clone())
            .or_default() += 1;
        let mut s = step(pod, trace, "error", kind, e.clone());
        s.ok = false;
        record(pod, s);
        st.lock()
            .unwrap()
            .event(&pod.node, &format!("task:{}", pod.id), "model.budget", &e);
        return Err(e);
    }
    let deadline = Instant::now() + cfg.ep.timeout;
    if let Err(e) = rate_limit(&pod.ns, cfg.rate_per_min, deadline) {
        let mut s = step(pod, trace, "error", kind, e.clone());
        s.ok = false;
        record(pod, s);
        return Err(e);
    }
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
        record(pod, s);
    };
    let r = model::complete(&ep, &req, &mut on_delta, &mut on_retry);
    if streamed {
        live(st, pod.id, "\n");
        // 让 logs -f（每 40 ms 看一次）在程序拿到答案、跑完之前把流的结尾送出去
        thread::sleep(Duration::from_millis(120));
    }
    let secs = start.elapsed().as_secs_f64();
    let mut g = h();
    g.metrics
        .latency
        .entry((prov.clone(), mdl.clone()))
        .or_default()
        .add(secs);
    match r {
        Ok(reply) => {
            let cost = cost_of(cfg, &reply);
            let u = g.ns_usage.entry(pod.ns.clone()).or_default();
            u.calls += 1;
            u.input += reply.input_tokens;
            u.output += reply.output_tokens;
            u.cost += cost;
            let u = g
                .pod_usage
                .entry((pod.ns.clone(), pod.name.clone()))
                .or_default();
            u.calls += 1;
            u.input += reply.input_tokens;
            u.output += reply.output_tokens;
            u.cost += cost;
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
            drop(g);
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
            record(pod, s);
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
            *g.metrics
                .calls
                .entry((pod.ns.clone(), prov.clone(), mdl.clone(), "error".into()))
                .or_default() += 1;
            *g.metrics
                .errors
                .entry((pod.ns.clone(), prov.clone(), f.kind.to_string()))
                .or_default() += 1;
            g.ns_usage.entry(pod.ns.clone()).or_default().errors += 1;
            g.pod_usage
                .entry((pod.ns.clone(), pod.name.clone()))
                .or_default()
                .errors += 1;
            drop(g);
            let e = format!("model call failed: {}", f.msg);
            let mut s = step(pod, trace, "error", kind, format!("{e} ({})", f.kind));
            s.ok = false;
            s.latency_ms = (secs * 1000.0) as u64;
            record(pod, s);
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
    };
    let key = (id, m.verb.to_string(), crate::json::fnv(&payload));
    {
        let mut g = h();
        // 节点重新注册后又发了一遍同一个请求：答案改走新连接
        if let Some(f) = g.inflight.get(&key) {
            *f.tx.lock().unwrap() = tx.clone();
            return;
        }
        if m.verb == "AGENT" && g.agents.contains(&id) {
            drop(g);
            let _ = tx.send(answer_line(
                id,
                &Err("a model-driven agent loop is already running for this task".into()),
            ));
            return;
        }
        // 不在了的 Pod 的会话顺手清掉
        if g.convs.len() > MAX_CONVS / 2 {
            g.convs.retain(|(task, _), _| s.tasks.contains_key(task));
        }
    }
    let cfg = match crate::modelcfg::resolve(s, id) {
        Ok(c) => c,
        Err(e) => {
            let _ = tx.send(answer_line(id, &Err(format!("model config: {e}"))));
            return;
        }
    };
    let slot = Arc::new(Mutex::new(tx.clone()));
    {
        let mut g = h();
        g.inflight
            .insert(key.clone(), Inflight { tx: slot.clone() });
        if m.verb == "AGENT" {
            g.agents.insert(id);
        }
    }
    let trace = trace_id();
    let verb = m.verb.to_string();
    if verb != "ASK" {
        s.event(
            node,
            &format!("task:{id}"),
            &verb.to_lowercase(),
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
        let start = Instant::now();
        let r = match verb.as_str() {
            "ASK" => run_ask(&st, &pod, &cfg, &trace, &payload),
            "AGENT" => run_agent(&st, &pod, &cfg, &trace, &payload, &slot),
            _ => run_chat(&st, &pod, &cfg, &trace, &op, &conv, &text),
        };
        done.store(true, Ordering::SeqCst);
        let kind = verb.to_lowercase();
        {
            let mut g = h();
            *g.metrics
                .runs
                .entry((
                    pod.ns.clone(),
                    kind.clone(),
                    if r.is_ok() { "ok" } else { "error" }.into(),
                ))
                .or_default() += 1;
            g.inflight.remove(&key);
            if verb == "AGENT" {
                g.agents.remove(&pod.id);
            }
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
        record(&pod, s);
        send(&slot, answer_line(pod.id, &r));
    });
}

// ------------------------------------------------------------------ ask / chat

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

fn est(system: Option<&str>, msgs: &[Message]) -> u64 {
    model::estimate_tokens(
        system.map(str::len).unwrap_or(0) + msgs.iter().map(Message::size).sum::<usize>(),
    )
}

/// 对话太长时从最早的一轮开始丢（一轮 = 用户消息 + 回答），最新的一条用户消息总是留着。返回丢掉的消息。
pub fn trim_chat(system: Option<&str>, msgs: &mut Vec<Message>, limit: u64) -> Vec<Message> {
    let mut dropped = Vec::new();
    while est(system, msgs) > limit && msgs.len() > 1 {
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
    let mut n = 0;
    while est(system, msgs) > limit && msgs.len() > 3 {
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
    let key = (pod.id, conv.to_string());
    match op {
        "reset" => {
            h().convs.remove(&key);
            return Ok(String::new());
        }
        "system" => {
            let mut g = h();
            if !g.convs.contains_key(&key) && g.convs.len() >= MAX_CONVS {
                return Err("too many conversations".into());
            }
            g.convs.entry(key).or_default().system =
                Some(text.to_string()).filter(|t| !t.is_empty());
            return Ok(String::new());
        }
        "send" => {}
        _ => return Err(format!("unknown chat op {op:?}")),
    }
    let (sys0, mut summary, mut msgs) = {
        let mut g = h();
        if !g.convs.contains_key(&key) && g.convs.len() >= MAX_CONVS {
            return Err("too many conversations".into());
        }
        g.tick += 1;
        let tick = g.tick;
        let c = g.convs.entry(key.clone()).or_default();
        c.used = tick;
        (c.system.clone(), c.summary.clone(), c.messages.clone())
    };
    let base = sys0.or_else(|| cfg.system.clone());
    msgs.push(Message::user(text));
    let sys = system_with_summary(base.as_deref(), summary.as_deref());
    let dropped = trim_chat(sys.as_deref(), &mut msgs, cfg.context_tokens);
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
        record(pod, s);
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
    {
        let mut g = h();
        let c = g.convs.entry(key).or_default();
        c.messages = msgs;
        c.summary = summary;
    }
    Ok(clip_answer(&r.text))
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
];

/// 配置里的一项（组名或工具名）展开成内置工具名
fn expand(sel: &str) -> Vec<&'static str> {
    let by = |f: &dyn Fn(&str) -> bool| BUILTIN.iter().map(|b| b.0).filter(|n| f(n)).collect();
    match sel {
        "all" | "*" => BUILTIN.iter().map(|b| b.0).collect(),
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

fn schema(params: &[String], optional: &[&str]) -> Json {
    let props: Vec<String> = params
        .iter()
        .map(|p| format!(r#"{}:{{"type":"string"}}"#, esc(p)))
        .collect();
    let req: Vec<String> = params
        .iter()
        .filter(|p| !optional.contains(&p.as_str()))
        .map(|p| esc(p))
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
            schema: schema(&params, &["body"]),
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

/// JSON 参数按参数表排成位置参数（字符串）
fn positional(params: &[String], args: &Json) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for p in params {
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

/// 让节点执行一个工具（发 TOOLCALL，等 TOOLRESULT）。
fn node_tool(
    st: &Shared,
    pod: &Pod,
    slot: &Arc<Mutex<mpsc::Sender<String>>>,
    word: &str,
    args: &[String],
) -> (bool, String) {
    let (wtx, wrx) = mpsc::channel();
    let call = {
        let mut g = h();
        g.next_call += 1;
        let c = g.next_call;
        g.pending.insert((pod.id, c), wtx);
        c
    };
    let mut l = Line::new("TOOLCALL")
        .num("task", pod.id)
        .num("call", call)
        .text("name", word)
        .num("n", args.len() as u64);
    for (i, a) in args.iter().enumerate() {
        l = l.text(&format!("a{i}"), a);
    }
    let line = l.finish();
    send(slot, line);
    let start = Instant::now();
    let r = loop {
        match wrx.recv_timeout(Duration::from_secs(1)) {
            Ok(r) => break r,
            Err(mpsc::RecvTimeoutError::Disconnected) => break (false, "tool call lost".into()),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if !alive(st, pod) {
                    break (false, "the pod is no longer running".into());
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

fn run_agent(
    st: &Shared,
    pod: &Pod,
    cfg: &Config,
    trace: &str,
    goal: &str,
    slot: &Arc<Mutex<mpsc::Sender<String>>>,
) -> Result<String, String> {
    let (mut specs, mut routes, notes) = builtin_specs(cfg, &pod.caps);
    for n in notes {
        record(pod, step(pod, trace, "note", "tools", n));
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
            record(pod, s);
            continue;
        }
        let start = Instant::now();
        let mut sess = crate::mcp::Session::new(name, url, pod.egress.clone(), trace);
        match sess.initialize().and_then(|_| sess.list_tools()) {
            Ok(tools) => {
                let idx = sessions.len();
                let mut got = Vec::new();
                for t in &tools {
                    let spec = crate::mcp::spec_of(name, t);
                    if routes.contains_key(&spec.name) {
                        continue;
                    }
                    got.push(spec.name.clone());
                    routes.insert(
                        spec.name.clone(),
                        Route::Mcp {
                            server: idx,
                            tool: t.name.clone(),
                        },
                    );
                    specs.push(spec);
                }
                sessions.push(sess);
                let mut s = step(
                    pod,
                    trace,
                    "mcp",
                    name,
                    format!("{url}: {} tool(s): {}", got.len(), got.join(",")),
                );
                s.latency_ms = start.elapsed().as_millis() as u64;
                record(pod, s);
            }
            Err(e) => {
                let mut s = step(pod, trace, "error", &format!("mcp:{name}"), e);
                s.ok = false;
                record(pod, s);
            }
        }
    }
    let system = cfg
        .system
        .clone()
        .unwrap_or_else(|| DEFAULT_AGENT_SYSTEM.to_string());
    let mut msgs = vec![Message::user(goal)];
    for n in 1..=cfg.max_steps {
        // Pod 被删掉或者重排了：不再调模型
        if !alive(st, pod) {
            return Err("the pod is no longer running".into());
        }
        let dropped = trim_agent(Some(&system), &mut msgs, cfg.context_tokens);
        if dropped > 0 {
            record(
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
        let kind = format!("agent step {n}");
        let reply = model_call(st, pod, cfg, trace, &kind, Some(&system), &msgs, &specs)?;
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
            calls.push((id, name.clone(), args.clone()));
        }
        msgs.push(Message {
            role: Role::Assistant,
            blocks,
        });
        if calls.is_empty() {
            return Ok(clip_answer(&reply.text));
        }
        let results = exec_calls(st, pod, cfg, trace, slot, &routes, &sessions, &calls);
        msgs.push(Message {
            role: Role::User,
            blocks: results,
        });
        // 工具用掉的预算也算：下一轮之前再检查
    }
    Err(format!(
        "agent stopped after {} step(s) without a final answer (maxSteps)",
        cfg.max_steps
    ))
}

/// 执行模型这一轮要的全部工具调用。节点上的工具按顺序一个个执行（节点 agent 是单线程的），
/// MCP 工具在节点授权以后各开一个线程并行执行；结果按调用的顺序返回。
#[allow(clippy::too_many_arguments)]
fn exec_calls(
    st: &Shared,
    pod: &Pod,
    _cfg: &Config,
    trace: &str,
    slot: &Arc<Mutex<mpsc::Sender<String>>>,
    routes: &BTreeMap<String, Route>,
    sessions: &[crate::mcp::Session],
    calls: &[(String, String, Json)],
) -> Vec<Block> {
    enum Pending {
        Done(bool, String, u64),
        Thread(thread::JoinHandle<(bool, String)>, Instant),
    }
    let mut pend = Vec::new();
    for (_, name, args) in calls {
        let start = Instant::now();
        let p = match routes.get(name) {
            None => Pending::Done(false, format!("unknown tool {name:?}"), 0),
            Some(Route::Node { word, params }) => match positional(params, args) {
                Err(e) => Pending::Done(false, e, 0),
                Ok(a) => {
                    let (ok, out) = node_tool(st, pod, slot, word, &a);
                    Pending::Done(ok, out, start.elapsed().as_millis() as u64)
                }
            },
            Some(Route::Mcp { server, tool }) => {
                let sess = &sessions[*server];
                let (ok, why) = node_tool(st, pod, slot, &format!("mcp:{}/{tool}", sess.name), &[]);
                if !ok {
                    Pending::Done(false, why, start.elapsed().as_millis() as u64)
                } else {
                    let mut sess = sess.clone();
                    let (tool, args) = (tool.clone(), args.clone());
                    Pending::Thread(
                        thread::spawn(move || match sess.call_tool(&tool, &args) {
                            Ok((t, err)) => (!err, t),
                            Err(e) => (false, e),
                        }),
                        start,
                    )
                }
            }
        };
        pend.push(p);
    }
    let mut out = Vec::new();
    for ((id, name, args), p) in calls.iter().zip(pend) {
        let (ok, text, ms) = match p {
            Pending::Done(ok, t, ms) => (ok, t, ms),
            Pending::Thread(j, start) => {
                let (ok, t) = j.join().unwrap_or((false, "MCP call panicked".into()));
                (ok, t, start.elapsed().as_millis() as u64)
            }
        };
        let text = model::clip(&text, MAX_TOOL_RESULT);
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
            name,
            format!(
                "args={} -> {}{:?}",
                model::clip(&args.to_string(), 200),
                if ok { "" } else { "error " },
                model::clip(&text, 300)
            ),
        );
        s.ok = ok;
        s.latency_ms = ms;
        record(pod, s);
        st.lock().unwrap().event(
            &pod.node,
            &format!("task:{}", pod.id),
            "agent.tool",
            &format!("trace={trace} {name} {}", if ok { "ok" } else { "error" }),
        );
        out.push(Block::ToolResult {
            id: id.clone(),
            content: text,
            error: !ok,
        });
    }
    out
}

// ------------------------------------------------------------------ API：执行记录、用量、指标

fn step_json(s: &Step) -> String {
    Obj::new()
        .n("seq", s.seq)
        .n("ts", s.ts)
        .s("trace", &s.trace)
        .n("task", s.task)
        .s("kind", &s.kind)
        .s("name", &s.name)
        .s("detail", &s.detail)
        .n("inputTokens", s.input_tokens)
        .n("outputTokens", s.output_tokens)
        .raw("costUSD", &Json::Num(s.cost).to_string())
        .n("latencyMs", s.latency_ms)
        .b("ok", s.ok)
        .finish()
}

/// `kubectl logs` 风格的一行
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

pub fn transcript(ns: &str, pod: &str, text: bool, since: u64) -> Option<String> {
    let g = h();
    let t = g.transcripts.get(&(ns.to_string(), pod.to_string()))?;
    let steps = t.steps.iter().filter(|s| s.seq > since);
    Some(if text {
        steps.map(step_line).collect()
    } else {
        Obj::new()
            .s("namespace", ns)
            .s("pod", pod)
            .raw("steps", &crate::json::arr(steps.map(step_json)))
            .finish()
    })
}

pub fn transcripts_list(ns: Option<&str>, text: bool) -> String {
    let g = h();
    let items = g
        .transcripts
        .iter()
        .filter(|((n, _), _)| ns.is_none_or(|x| x == n));
    if text {
        let mut o = format!(
            "{:<16} {:<32} {:>6} {}\n",
            "NAMESPACE", "POD", "STEPS", "LAST TRACE"
        );
        for ((n, p), t) in items {
            let _ = writeln!(
                o,
                "{:<16} {:<32} {:>6} {}",
                n,
                p,
                t.steps.len(),
                t.steps.back().map(|s| s.trace.as_str()).unwrap_or("-")
            );
        }
        o
    } else {
        crate::json::arr(items.map(|((n, p), t)| {
            Obj::new()
                .s("namespace", n)
                .s("pod", p)
                .n("steps", t.steps.len())
                .s(
                    "lastTrace",
                    t.steps.back().map(|s| s.trace.as_str()).unwrap_or(""),
                )
                .finish()
        }))
    }
}

pub fn usage(text: bool) -> String {
    let g = h();
    let uj = |u: &Usage| {
        Obj::new()
            .n("calls", u.calls)
            .n("errors", u.errors)
            .n("inputTokens", u.input)
            .n("outputTokens", u.output)
            .raw("costUSD", &Json::Num(u.cost).to_string())
    };
    if text {
        let mut o = format!(
            "{:<16} {:<32} {:>6} {:>6} {:>10} {:>10} {:>12}\n",
            "NAMESPACE", "POD", "CALLS", "ERRORS", "IN", "OUT", "COST(USD)"
        );
        let row = |o: &mut String, n: &str, p: &str, u: &Usage| {
            let _ = writeln!(
                o,
                "{:<16} {:<32} {:>6} {:>6} {:>10} {:>10} {:>12.6}",
                n, p, u.calls, u.errors, u.input, u.output, u.cost
            );
        };
        for (n, u) in &g.ns_usage {
            row(&mut o, n, "*", u);
        }
        for ((n, p), u) in &g.pod_usage {
            row(&mut o, n, p, u);
        }
        return o;
    }
    Obj::new()
        .raw(
            "namespaces",
            &crate::json::arr(
                g.ns_usage
                    .iter()
                    .map(|(n, u)| uj(u).s("namespace", n).finish()),
            ),
        )
        .raw(
            "pods",
            &crate::json::arr(
                g.pod_usage
                    .iter()
                    .map(|((n, p), u)| uj(u).s("namespace", n).s("pod", p).finish()),
            ),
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
        "ak_agent_conversations",
        "gauge",
        "Chat conversations kept in memory.",
    );
    let _ = writeln!(o, "ak_agent_conversations {}", g.convs.len());
    drop(g);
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
        assert!(est(Some("sys"), &msgs) <= 600);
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
        }
    }

    #[test]
    fn budgets_refuse_when_exhausted() {
        let p = pod("budget-test-ns");
        let cfg = Config {
            pod_budget_tokens: Some(100),
            ..Config::default()
        };
        assert!(check_budget(&p, &cfg).is_ok());
        h().pod_usage
            .entry((p.ns.clone(), p.name.clone()))
            .or_default()
            .input = 150;
        let e = check_budget(&p, &cfg).unwrap_err();
        assert!(
            e.contains("budget exhausted: pod budget-test-ns/p has used 150 of its 100 tokens"),
            "{e}"
        );
        let cfg = Config {
            ns_budget_usd: Some(0.01),
            ..Config::default()
        };
        h().ns_usage.entry(p.ns.clone()).or_default().cost = 0.02;
        assert!(check_budget(&p, &cfg)
            .unwrap_err()
            .contains("namespace budget-test-ns has spent $0.0200"));
    }

    #[test]
    fn rate_limit_waits_then_refuses() {
        let ns = "rate-test-ns";
        let far = Instant::now() + Duration::from_secs(5);
        assert!(rate_limit(ns, 2, far).is_ok());
        assert!(rate_limit(ns, 2, far).is_ok());
        // 第三次要等将近一分钟，超过了截止时间
        let e = rate_limit(ns, 2, Instant::now() + Duration::from_millis(100)).unwrap_err();
        assert!(e.contains("limited to 2 calls per minute"));
        assert!(h().metrics.rate_limited.get(ns).copied() >= Some(1));
    }

    #[test]
    fn transcript_and_metrics_render() {
        let p = pod("metrics-test-ns");
        let mut s = step(&p, "abc", "tool", "kv_get", "args={} -> \"1\"".into());
        s.latency_ms = 3;
        record(&p, s);
        let t = transcript(&p.ns, &p.name, true, 0).unwrap();
        assert!(t.contains("abc tool"), "{t}");
        let j = transcript(&p.ns, &p.name, false, 0).unwrap();
        assert!(Json::parse(&j).is_ok());
        *h().metrics
            .calls
            .entry((p.ns.clone(), "mock".into(), "m\"x".into(), "ok".into()))
            .or_default() += 1;
        let m = metrics(&State::default());
        assert!(m.contains("# TYPE ak_model_requests_total counter"));
        assert!(m.contains(r#"ak_model_requests_total{namespace="metrics-test-ns",provider="mock",model="m\"x",outcome="ok"} 1"#));
    }
}
