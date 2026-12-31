//! 模型 harness 的持久状态：会话历史、执行记录、用量账本（含按天 / 按月的窗口）、限速窗口和
//! 进行中的 ask / chat / agent 请求（Agent 循环每一步的状态）。
//!
//! 这些都是 `State` 里的 `Tracked` 表，在 `persist::FIELDS` 里各有一项，所以和别的状态走同一条路：
//! `--data-dir` 时写进 `state.json` / `state.log`（`plog.rs`），高可用时一个对象一个键地写进 akv（Raft 复制），跟随者应用提交的
//! 改动，切换主副本以后新的主副本手里就有。
//!
//! | 表 | 键 | 内容 | 上限 |
//! |---|---|---|---|
//! | `model_sessions` | (命名空间, Pod, 会话名) | `chat` 的系统提示词、总结、消息 | `maxSessions`、`sessionMaxMessages`、`sessionRetentionSeconds` |
//! | `model_traces` | (命名空间, Pod, 块号) | 执行记录，每块 [`CHUNK`] 步 | `transcriptMaxSteps`、`transcriptMaxPods`、`transcriptRetentionSeconds` |
//! | `model_usage` | `ns/<ns>`、`pod/<ns>/<pod>`、`model/<ns>/<provider>/<model>` | 累计、当天、当月的用量 | Pod 删掉时删它的，命名空间删掉时删它的全部 |
//! | `model_rate` | 命名空间 | 最近 60 秒每次调用的时间（毫秒） | `rateLimitPerMinute` 条 |
//! | `model_runs` | (任务, 动词) | 进行中（或刚做完、答案可能还没送到）的请求；Agent 循环的消息、这一轮的工具调用和结果 | 每个任务每种动词一条；任务结束或删掉时删 |
//!
//! 上限是集群级的配置：`ak-system/ak-model` ConfigMap 里的这几个键（见 [`Limits`]），没写时用默认值。
//!
//! **改动的顺序和提交**：harness 的线程只在本副本还是同一任期的主副本时改这些表（[`writable`]），
//! 退位的旧主副本上还在跑的线程不会把跟随者的状态改乱。要“先落盘再动作”的地方调 [`durable`]：
//! 高可用时等这次改动被多数副本提交（`ha::replicate`），单副本 `--data-dir` 时马上往 `state.log` 追加一条（fsync）。
use crate::json::{self, Json, Obj};
use crate::model::{Block, Message, Role};
use crate::state::{unix_now, State};
use crate::Shared;
use std::collections::BTreeMap;

/// 执行记录一块多少步：一步改动只重写它所在的块（和被裁掉的最早一块），不重写整个 Pod 的记录
pub const CHUNK: u64 = 32;

// ------------------------------------------------------------------ 上限（集群级配置）

/// 持久状态的上限。来自 `ak-system/ak-model` ConfigMap，0 表示不按时间清理。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Limits {
    /// `transcriptMaxSteps`：每个 Pod 最多留多少步
    pub trace_steps: u64,
    /// `transcriptMaxPods`：最多留多少个 Pod 的记录（最久没动的让位）
    pub trace_pods: usize,
    /// `transcriptRetentionSeconds`：比这更早的步删掉
    pub trace_retention: u64,
    /// `sessionMaxMessages`：每个会话最多留多少条消息（最早的先丢）
    pub session_messages: usize,
    /// `sessionRetentionSeconds`：这么久没用的会话删掉
    pub session_retention: u64,
    /// `maxSessions`：全集群最多多少个会话（满了以后新会话被拒绝）
    pub max_sessions: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            trace_steps: 500,
            trace_pods: 512,
            trace_retention: 7 * 86400,
            session_messages: 1000,
            session_retention: 30 * 86400,
            max_sessions: 1024,
        }
    }
}

/// 读集群级的上限（每次调用时读，改 ConfigMap 马上生效；写错的值忽略，用默认值）
pub fn limits(s: &State) -> Limits {
    let mut l = Limits::default();
    let Some(cm) = s.configmaps.get(&(
        crate::modelcfg::SYSTEM_NS.to_string(),
        crate::modelcfg::CONFIGMAP.to_string(),
    )) else {
        return l;
    };
    for (k, v) in &cm.data {
        let Ok(n) = v.trim().parse::<u64>() else {
            continue;
        };
        match k.as_str() {
            "transcriptMaxSteps" => l.trace_steps = n.clamp(1, 100_000),
            "transcriptMaxPods" => l.trace_pods = n.clamp(1, 100_000) as usize,
            "transcriptRetentionSeconds" => l.trace_retention = n,
            "sessionMaxMessages" => l.session_messages = n.clamp(2, 100_000) as usize,
            "sessionRetentionSeconds" => l.session_retention = n,
            "maxSessions" => l.max_sessions = n.clamp(1, 1_000_000) as usize,
            _ => {}
        }
    }
    l
}

// ------------------------------------------------------------------ 主副本和落盘

/// 这次写入属于哪个任期（没开高可用时总是 0）
pub fn epoch(s: &State) -> u64 {
    s.ha.as_ref().map(|h| h.leader_term()).unwrap_or(0)
}

/// harness 的线程能不能改状态：本副本还是开始时那个任期的主副本
pub fn writable(s: &State, epoch: u64) -> bool {
    s.is_leader() && self::epoch(s) == epoch
}

/// 让到现在为止的改动落下来：高可用时等多数副本提交（最多 2 秒），单副本 `--data-dir` 时马上往
/// `state.log` 追加一条（fsync），什么都没开时直接返回。返回 false 表示没能落下来（不再是主副本、写盘失败）。
pub fn durable(st: &Shared) -> bool {
    let ha = st.lock().unwrap().ha.is_some();
    if ha {
        crate::ha::replicate(st, true)
    } else {
        crate::persist::flush(st)
    }
}

// ------------------------------------------------------------------ 用量账本

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Usage {
    pub calls: u64,
    pub errors: u64,
    pub input: u64,
    pub output: u64,
    pub cost: f64,
}

impl Usage {
    pub fn tokens(&self) -> u64 {
        self.input + self.output
    }
    fn add(&mut self, o: &Usage) {
        self.calls += o.calls;
        self.errors += o.errors;
        self.input += o.input;
        self.output += o.output;
        self.cost += o.cost;
    }
}

/// 一个账本：累计、当天（UTC）、当月（UTC）的用量。窗口过了就从零开始（读的时候也按现在的日期判断）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Ledger {
    pub total: Usage,
    /// 从 1970-01-01 起的第几天
    pub day: u64,
    pub daily: Usage,
    /// 年 × 12 + 月 - 1
    pub month: u64,
    pub monthly: Usage,
    pub updated: u64,
    /// 按小时的用量（第几个小时 → 用量），留最近 [`HOURS_KEPT`] 个小时：滚动窗口和账单周期按它算
    pub hours: BTreeMap<u64, Usage>,
}

/// 按小时的用量留多久（32 天：最长的账单周期 31 天，再多一天）
pub const HOURS_KEPT: u64 = 32 * 24;

impl Ledger {
    pub fn add(&mut self, u: &Usage, now: u64) {
        let d = now / 86400;
        if self.day != d {
            self.day = d;
            self.daily = Usage::default();
        }
        let m = month_of(d);
        if self.month != m {
            self.month = m;
            self.monthly = Usage::default();
        }
        self.total.add(u);
        self.daily.add(u);
        self.monthly.add(u);
        self.updated = now;
        let h = now / 3600;
        self.hours.entry(h).or_default().add(u);
        let keep = h.saturating_sub(HOURS_KEPT);
        while self.hours.first_key_value().is_some_and(|(k, _)| *k < keep) {
            self.hours.pop_first();
        }
    }
    /// 第 `from_hour` 个小时（含）以来的用量
    pub fn since_hour(&self, from_hour: u64) -> Usage {
        let mut u = Usage::default();
        for (_, x) in self.hours.range(from_hour..) {
            u.add(x);
        }
        u
    }
    /// 这个时刻的当天用量（窗口过了是零）
    pub fn daily_at(&self, now: u64) -> Usage {
        if self.day == now / 86400 {
            self.daily.clone()
        } else {
            Usage::default()
        }
    }
    pub fn monthly_at(&self, now: u64) -> Usage {
        if self.month == month_of(now / 86400) {
            self.monthly.clone()
        } else {
            Usage::default()
        }
    }
}

pub fn ns_key(ns: &str) -> String {
    format!("ns/{ns}")
}
pub fn pod_key(ns: &str, pod: &str) -> String {
    format!("pod/{ns}/{pod}")
}
pub fn model_key(ns: &str, provider: &str, model: &str) -> String {
    format!("model/{ns}/{provider}/{model}")
}

fn civil_days(days: u64) -> (u64, u64, u64) {
    let (y, m, d, ..) = crate::workloads::civil(days * 86400);
    (y, m, d)
}

/// 第几天 → 年 × 12 + 月 - 1
pub fn month_of(day: u64) -> u64 {
    let (y, m, _) = civil_days(day);
    y * 12 + m - 1
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// 下一个窗口从什么时候开始（Unix 秒）
pub fn next_day(now: u64) -> u64 {
    (now / 86400 + 1) * 86400
}
pub fn next_month(now: u64) -> u64 {
    let (y, m, _) = civil_days(now / 86400);
    let (y, m) = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
    days_from_civil(y as i64, m as i64, 1).max(0) as u64 * 86400
}

/// 账单周期：每月第 `day` 天（UTC 零点）开始。返回现在这个周期的（开始，下一个开始），Unix 秒
pub fn billing_cycle(now: u64, day: u32) -> (u64, u64) {
    let day = day.clamp(1, 28) as i64;
    let (y, m, d) = civil_days(now / 86400);
    let (y, m) = (y as i64, m as i64);
    let (sy, sm) = if d as i64 >= day {
        (y, m)
    } else if m == 1 {
        (y - 1, 12)
    } else {
        (y, m - 1)
    };
    let (ny, nm) = if sm == 12 { (sy + 1, 1) } else { (sy, sm + 1) };
    let start = days_from_civil(sy, sm, day).max(0) as u64 * 86400;
    let next = days_from_civil(ny, nm, day).max(0) as u64 * 86400;
    (start, next)
}

/// 一条预算在这个时刻的窗口：（用量，什么时候重置或开始腾出来，给人看的窗口名）
pub fn window_usage(
    l: &Ledger,
    period: crate::modelcfg::Period,
    now: u64,
    billing_day: u32,
) -> (Usage, Option<u64>, String) {
    use crate::modelcfg::Period;
    match period {
        Period::Total => (l.total.clone(), None, String::new()),
        Period::Daily => (l.daily_at(now), Some(next_day(now)), "daily ".into()),
        Period::Monthly => (l.monthly_at(now), Some(next_month(now)), "monthly ".into()),
        Period::Rolling(hours) => {
            // 最近 hours 个小时（含现在这个小时）：最早的那个小时过了窗口就腾出来
            let from = (now / 3600 + 1).saturating_sub(hours);
            let u = l.since_hour(from);
            let frees = l
                .hours
                .range(from..)
                .next()
                .map(|(h, _)| (h + hours) * 3600);
            (u, frees, format!("{} ", period.label()))
        }
        Period::Billing => {
            let (start, next) = billing_cycle(now, billing_day);
            (
                l.since_hour(start / 3600),
                Some(next),
                "billing-cycle ".into(),
            )
        }
    }
}

pub fn day_name(day: u64) -> String {
    let (y, m, d) = civil_days(day);
    format!("{y:04}-{m:02}-{d:02}")
}
pub fn month_name(month: u64) -> String {
    format!("{:04}-{:02}", month / 12, month % 12 + 1)
}

/// 记一次模型调用的用量：命名空间、Pod、模型三个账本
pub fn charge(s: &mut State, ns: &str, pod: &str, provider: &str, model: &str, u: &Usage) {
    let now = unix_now();
    for k in [ns_key(ns), pod_key(ns, pod), model_key(ns, provider, model)] {
        s.model_usage.entry(k).or_default().add(u, now);
    }
}

// ------------------------------------------------------------------ 预算

/// 检查一个 Pod 这次调用（用 `provider/model`）还在不在预算里：旧的累计预算（`budgetUSD` 这些）
/// 和 `budgets` 列出的按天 / 按月 / 累计的预算都查，第一条超了的就是拒绝的理由。
pub fn check_budget(
    s: &State,
    ns: &str,
    pod: &str,
    cfg: &crate::modelcfg::Config,
) -> Result<(), String> {
    use crate::modelcfg::{Budget, BudgetScope, Period, Unit};
    let now = unix_now();
    let mut all: Vec<Budget> = Vec::new();
    let legacy = [
        (BudgetScope::Namespace, Unit::Usd, cfg.ns_budget_usd),
        (
            BudgetScope::Namespace,
            Unit::Tokens,
            cfg.ns_budget_tokens.map(|x| x as f64),
        ),
        (BudgetScope::Pod, Unit::Usd, cfg.pod_budget_usd),
        (
            BudgetScope::Pod,
            Unit::Tokens,
            cfg.pod_budget_tokens.map(|x| x as f64),
        ),
    ];
    for (scope, unit, v) in legacy {
        if let Some(limit) = v {
            all.push(Budget {
                scope,
                period: Period::Total,
                unit,
                limit,
            });
        }
    }
    all.extend(cfg.budgets.iter().cloned());
    let provider = cfg.ep.provider.name();
    let model = cfg.ep.model.as_str();
    for b in &all {
        let (key, who) = match b.scope {
            BudgetScope::Namespace => (ns_key(ns), format!("namespace {ns}")),
            BudgetScope::Pod => (pod_key(ns, pod), format!("pod {ns}/{pod}")),
            BudgetScope::Model => (
                model_key(ns, provider, model),
                format!("model {provider}/{model} in namespace {ns}"),
            ),
        };
        let l = s.model_usage.get(&key).cloned().unwrap_or_default();
        let (u, reset, word) = window_usage(&l, b.period, now, cfg.billing_day);
        let word = word.as_str();
        let verb = if matches!(b.period, Period::Rolling(_)) {
            "starts to free up at"
        } else {
            "resets at"
        };
        let resets = reset
            .map(|t| format!(" ({verb} {})", crate::k8s::rfc3339(t)))
            .unwrap_or_default();
        let msg = match b.unit {
            Unit::Usd if u.cost >= b.limit => Some(format!(
                "model budget exhausted: {who} has spent ${:.4} of its ${:.4} {word}budget{resets}",
                u.cost, b.limit
            )),
            Unit::Tokens if u.tokens() as f64 >= b.limit => Some(format!(
                "model budget exhausted: {who} has used {} of its {} {word}tokens{resets}",
                u.tokens(),
                b.limit as u64
            )),
            Unit::Calls if u.calls as f64 >= b.limit => Some(format!(
                "model budget exhausted: {who} has made {} of its {} {word}calls{resets}",
                u.calls, b.limit as u64
            )),
            _ => None,
        };
        if let Some(m) = msg {
            return Err(m);
        }
    }
    Ok(())
}

/// 预算的视图（`GET /budgets/<ns>/<pod>`）：每条预算、现在用了多少、还剩多少、什么时候重置
pub fn budgets_json(
    s: &State,
    ns: &str,
    pod: Option<&str>,
    cfg: &crate::modelcfg::Config,
) -> String {
    use crate::modelcfg::{BudgetScope, Period, Unit};
    let now = unix_now();
    let mut items = Vec::new();
    let mut list: Vec<crate::modelcfg::Budget> = Vec::new();
    let legacy = [
        (BudgetScope::Namespace, Unit::Usd, cfg.ns_budget_usd),
        (
            BudgetScope::Namespace,
            Unit::Tokens,
            cfg.ns_budget_tokens.map(|x| x as f64),
        ),
        (BudgetScope::Pod, Unit::Usd, cfg.pod_budget_usd),
        (
            BudgetScope::Pod,
            Unit::Tokens,
            cfg.pod_budget_tokens.map(|x| x as f64),
        ),
    ];
    for (scope, unit, v) in legacy {
        if let Some(limit) = v {
            list.push(crate::modelcfg::Budget {
                scope,
                period: Period::Total,
                unit,
                limit,
            });
        }
    }
    list.extend(cfg.budgets.iter().cloned());
    let provider = cfg.ep.provider.name();
    let model = cfg.ep.model.as_str();
    for b in list {
        let key = match (b.scope, pod) {
            (BudgetScope::Namespace, _) => ns_key(ns),
            (BudgetScope::Pod, Some(p)) => pod_key(ns, p),
            (BudgetScope::Pod, None) => continue,
            (BudgetScope::Model, _) => model_key(ns, provider, model),
        };
        let l = s.model_usage.get(&key).cloned().unwrap_or_default();
        let (u, reset, _) = window_usage(&l, b.period, now, cfg.billing_day);
        let used = match b.unit {
            Unit::Usd => u.cost,
            Unit::Tokens => u.tokens() as f64,
            Unit::Calls => u.calls as f64,
        };
        let mut o = Obj::new()
            .s("scope", b.scope.name())
            .s("period", &b.period.label())
            .s("unit", b.unit.name())
            .s("key", &key)
            .raw("limit", &Json::Num(b.limit).to_string())
            .raw("used", &Json::Num(used).to_string())
            .raw(
                "remaining",
                &Json::Num((b.limit - used).max(0.0)).to_string(),
            )
            .b("exhausted", used >= b.limit);
        if let Some(t) = reset {
            o = o.s("resetsAt", &crate::k8s::rfc3339(t));
        }
        items.push(o.finish());
    }
    Obj::new()
        .s("namespace", ns)
        .opt_s("pod", pod)
        .s("provider", provider)
        .s("model", model)
        .raw("budgets", &json::arr(items))
        .finish()
}

// ------------------------------------------------------------------ 限速窗口

/// 一个命名空间最近 60 秒里每次调用的时间（Unix 毫秒）
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Window {
    pub ms: Vec<u64>,
    /// 按 token 限速：（时间，token 数）。发请求前按估算的输入记下，回来以后改成实际的输入加输出
    pub tok: Vec<(u64, u64)>,
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 试着占一个位置：有空位就记下并返回 None，满了返回还要等多少毫秒。
pub fn rate_take(s: &mut State, ns: &str, per_min: u32, now: u64) -> Option<u64> {
    let window = 60_000;
    let fresh = |w: &Window| w.ms.iter().filter(|t| now < **t + window).count();
    let n = s.model_rate.get(ns).map(fresh).unwrap_or(0);
    if n < per_min as usize {
        let w = s.model_rate.entry(ns.to_string()).or_default();
        w.ms.retain(|t| now < *t + window);
        w.ms.push(now);
        return None;
    }
    let first = s
        .model_rate
        .get(ns)
        .and_then(|w| w.ms.iter().filter(|t| now < **t + window).min().copied())
        .unwrap_or(now);
    Some((first + window).saturating_sub(now).max(1))
}

/// 按 token 限速（每个命名空间每分钟最多 `per_min` 个 token）：有空就记下这次估算的 `want` 个 token，
/// 返回 Ok(None)；满了返回还要等多少毫秒；这一次就比上限还大时报错（等也没用）。
pub fn token_take(
    s: &mut State,
    ns: &str,
    per_min: u64,
    want: u64,
    now: u64,
) -> Result<Option<u64>, String> {
    let window = 60_000;
    if want > per_min {
        return Err(format!(
            "model rate limit: this request needs about {want} tokens but namespace {ns} is limited to {per_min} tokens per minute"
        ));
    }
    let w = s.model_rate.entry(ns.to_string()).or_default();
    w.tok.retain(|(t, _)| now < *t + window);
    let used: u64 = w.tok.iter().map(|(_, n)| *n).sum();
    if used + want <= per_min {
        w.tok.push((now, want));
        return Ok(None);
    }
    // 最早的几条过期到腾得出来为止
    let mut free = per_min.saturating_sub(used);
    let mut at = now;
    for (t, n) in &w.tok {
        free += n;
        at = t + window;
        if free >= want {
            break;
        }
    }
    Ok(Some(at.saturating_sub(now).max(1)))
}

/// 请求回来以后：把记下的估算改成实际用的 token
pub fn token_settle(s: &mut State, ns: &str, at: u64, est: u64, actual: u64) {
    if let Some(w) = s.model_rate.get_mut(ns) {
        if let Some(e) = w.tok.iter_mut().find(|(t, n)| *t == at && *n == est) {
            e.1 = actual;
        }
    }
}

// ------------------------------------------------------------------ 执行记录

/// 一步执行记录
#[derive(Debug, Clone, PartialEq)]
pub struct Step {
    pub seq: u64,
    pub ts: u64,
    pub trace: String,
    pub task: u64,
    /// ask chat agent summarize tool retry error answer context note mcp resume
    pub kind: String,
    pub name: String,
    pub detail: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cost: f64,
    pub latency_ms: u64,
    pub ok: bool,
}

/// 执行记录的一块（最多 [`CHUNK`] 步，块号是 `(seq - 1) / CHUNK`）
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Chunk {
    pub steps: Vec<Step>,
}

type TraceKey = (String, String, u64);

fn pod_range(ns: &str, pod: &str) -> std::ops::RangeInclusive<TraceKey> {
    (ns.to_string(), pod.to_string(), 0)..=(ns.to_string(), pod.to_string(), u64::MAX)
}

/// 一个 Pod 的全部步（按顺序）
pub fn steps<'a>(s: &'a State, ns: &str, pod: &str) -> impl Iterator<Item = &'a Step> + 'a {
    s.model_traces
        .range(pod_range(ns, pod))
        .flat_map(|(_, c)| c.steps.iter())
}

/// 有执行记录的 Pod：(命名空间, Pod) → (步数, 最后一步)
pub fn trace_pods(s: &State) -> Vec<((String, String), usize, Option<&Step>)> {
    let mut out: Vec<((String, String), usize, Option<&Step>)> = Vec::new();
    for ((ns, pod, _), c) in s.model_traces.iter() {
        match out.last_mut() {
            Some((k, n, last)) if k.0 == *ns && k.1 == *pod => {
                *n += c.steps.len();
                if let Some(x) = c.steps.last() {
                    *last = Some(x);
                }
            }
            _ => out.push(((ns.clone(), pod.clone()), c.steps.len(), c.steps.last())),
        }
    }
    out
}

/// 记一步：编号接着这个 Pod 的上一步，超过上限时裁掉最早的。返回编号。
pub fn record_step(s: &mut State, ns: &str, pod: &str, mut step: Step, lim: &Limits) -> u64 {
    let last = s
        .model_traces
        .range(pod_range(ns, pod))
        .next_back()
        .and_then(|(_, c)| c.steps.last())
        .map(|x| x.seq);
    if last.is_none() {
        let pods = trace_pods(s);
        if pods.len() >= lim.trace_pods {
            // 最久没动过的 Pod 的记录让位
            if let Some(((n, p), ..)) = pods
                .iter()
                .min_by_key(|(_, _, l)| l.map(|x| x.ts).unwrap_or(0))
                .cloned()
            {
                delete_trace(s, &n, &p);
            }
        }
    }
    let seq = last.unwrap_or(0) + 1;
    step.seq = seq;
    let chunk = (seq - 1) / CHUNK;
    s.model_traces
        .entry((ns.to_string(), pod.to_string(), chunk))
        .or_default()
        .steps
        .push(step);
    if seq > lim.trace_steps {
        trim_before(s, ns, pod, seq - lim.trace_steps);
    }
    seq
}

/// 删掉编号不超过 `cutoff` 的步
fn trim_before(s: &mut State, ns: &str, pod: &str, cutoff: u64) {
    let first = cutoff / CHUNK;
    let gone: Vec<TraceKey> = s
        .model_traces
        .range(pod_range(ns, pod))
        .take_while(|((_, _, c), _)| *c < first)
        .map(|(k, _)| k.clone())
        .collect();
    for k in gone {
        s.model_traces.remove(&k);
    }
    let k = (ns.to_string(), pod.to_string(), first);
    if s.model_traces
        .get(&k)
        .is_some_and(|c| c.steps.first().is_some_and(|x| x.seq <= cutoff))
    {
        let c = s.model_traces.get_mut(&k).expect("checked above");
        c.steps.retain(|x| x.seq > cutoff);
        if c.steps.is_empty() {
            s.model_traces.remove(&k);
        }
    }
}

/// 删掉一个 Pod 的执行记录，返回删了几步
pub fn delete_trace(s: &mut State, ns: &str, pod: &str) -> usize {
    let keys: Vec<(TraceKey, usize)> = s
        .model_traces
        .range(pod_range(ns, pod))
        .map(|(k, c)| (k.clone(), c.steps.len()))
        .collect();
    let mut n = 0;
    for (k, c) in keys {
        s.model_traces.remove(&k);
        n += c;
    }
    n
}

// ------------------------------------------------------------------ 会话

/// 一段 `chat` 会话
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Session {
    pub system: Option<String>,
    pub summary: Option<String>,
    pub messages: Vec<Message>,
    pub created: u64,
    pub used: u64,
    /// 一共发过几轮（被裁掉的也算）
    pub turns: u64,
}

pub type SessionKey = (String, String, String);

/// 一个 Pod 的会话（`conv` 为 None 时全部）删掉，返回删了几个
pub fn delete_sessions(s: &mut State, ns: &str, pod: &str, conv: Option<&str>) -> usize {
    let keys: Vec<SessionKey> = s
        .model_sessions
        .range((ns.to_string(), pod.to_string(), String::new())..)
        .take_while(|((n, p, _), _)| n == ns && p == pod)
        .filter(|((_, _, c), _)| conv.is_none_or(|x| x == c))
        .map(|(k, _)| k.clone())
        .collect();
    for k in &keys {
        s.model_sessions.remove(k);
    }
    keys.len()
}

/// 会话太长时丢掉最早的消息（成对地丢：用户消息 + 回答），最新一条总是留着
pub fn cap_messages(msgs: &mut Vec<Message>, max: usize) {
    while msgs.len() > max && msgs.len() > 1 {
        let n = if msgs.len() > 2 && msgs[1].role == Role::Assistant {
            2
        } else {
            1
        };
        msgs.drain(..n);
    }
}

// ------------------------------------------------------------------ 进行中的请求（Agent 循环的状态）

/// 模型这一轮要的一个工具调用
#[derive(Debug, Clone, PartialEq)]
pub struct ToolCall {
    /// 模型给的调用编号（tool_use id）
    pub id: String,
    pub name: String,
    pub args: Json,
    /// 发给节点的 `TOOLCALL call=`（0 是还没发）
    pub call: u64,
    /// 有副作用（发之前先落盘；恢复时发出去了却没有结果的不再做）
    pub effect: bool,
    /// (成功, 结果或错误)
    pub result: Option<(bool, String)>,
}

/// Agent 循环到哪一步了
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Loop {
    /// 做完了几次模型调用
    pub step: u32,
    /// 发给模型的消息（任务、模型的回答和工具调用、工具结果）
    pub messages: Vec<Message>,
    /// 最后一次模型回答要的工具调用（还没全部有结果时恢复就从这里接着做）
    pub calls: Vec<ToolCall>,
    /// 这个循环一共用了多少 token、多少钱
    pub tokens: u64,
    pub cost: f64,
}

/// 一个任务的一个请求（ASK / CHAT / AGENT）
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Run {
    pub task: u64,
    pub verb: String,
    /// 节点发来的调用编号（`seq=`，老节点没有）
    pub seq: Option<u64>,
    /// 请求内容的哈希（同一个编号、同样的内容才是同一个请求）
    pub hash: u64,
    pub trace: String,
    pub ns: String,
    pub pod: String,
    pub node: String,
    pub started: u64,
    pub updated: u64,
    /// 接着做了几次（akd 重启、切换主副本后节点重发请求）
    pub resumed: u32,
    /// 下一个 TOOLCALL 的编号（同一个任务里一直往上数，换了请求也不重来）
    pub next_call: u64,
    /// 做完了：(成功, 答案或错误)。答案送到以前节点可能重发请求，这时直接回它
    pub done: Option<(bool, String)>,
    pub agent: Option<Loop>,
}

impl Run {
    /// 节点发来的请求是不是这一个：有编号时编号和内容都一样；没有编号（老节点）时只认还没做完的
    pub fn same(&self, seq: Option<u64>, hash: u64) -> bool {
        self.hash == hash
            && match (self.seq, seq) {
                (Some(a), Some(b)) => a == b,
                (None, None) => self.done.is_none(),
                _ => false,
            }
    }
}

/// 有副作用的工具：和节点上 `side_effect` 的规则一样（GET / HEAD 的 http、api 没有），
/// Pod 导出的词和 MCP 工具不知道做了什么，都算有副作用。
pub fn tool_effect(word: &str, args: &[String]) -> bool {
    if word.starts_with("word:") || word.starts_with("mcp:") {
        return true;
    }
    match ak_vm::Tool::from_word(word) {
        Some(ak_vm::Tool::Http | ak_vm::Tool::Api) => {
            let m = args.first().map(|a| a.to_uppercase()).unwrap_or_default();
            !matches!(m.as_str(), "GET" | "HEAD")
        }
        Some(t) => t.side_effect(),
        None => true,
    }
}

/// 一个任务的请求都删掉
pub fn forget_runs(s: &mut State, task: u64) {
    let keys: Vec<(u64, String)> = s
        .model_runs
        .range((task, String::new())..)
        .take_while(|((t, _), _)| *t == task)
        .map(|(k, _)| k.clone())
        .collect();
    for k in keys {
        s.model_runs.remove(&k);
    }
}

/// 一个任务下一个 TOOLCALL 的编号：它所有请求里最大的接着往上数（不会和以前发出去的撞号）
pub fn alloc_call(s: &mut State, task: u64, verb: &str) -> u64 {
    let top = s
        .model_runs
        .range((task, String::new())..)
        .take_while(|((t, _), _)| *t == task)
        .map(|(_, r)| r.next_call)
        .max()
        .unwrap_or(0);
    let n = top + 1;
    if let Some(r) = s.model_runs.get_mut(&(task, verb.to_string())) {
        r.next_call = n;
    }
    n
}

// ------------------------------------------------------------------ 清理

/// Pod 删掉：它的会话、执行记录、Pod 账本和进行中的请求一起删（命名空间和模型的账本留着）
pub fn on_pod_deleted(s: &mut State, id: u64, ns: &str, pod: &str) {
    // 它委派出去的子 Agent 一起删
    crate::agentbus::on_pod_deleted(s, ns, pod);
    delete_sessions(s, ns, pod, None);
    delete_trace(s, ns, pod);
    s.model_usage.remove(&pod_key(ns, pod));
    forget_runs(s, id);
}

/// 命名空间删掉：它的所有 harness 状态（账本、限速窗口也是）
pub fn on_namespace_deleted(s: &mut State, ns: &str) {
    s.model_sessions.retain(|(n, _, _), _| n != ns);
    s.model_traces.retain(|(n, _, _), _| n != ns);
    s.model_runs.retain(|_, r| r.ns != ns);
    let pre = [ns_key(ns), format!("pod/{ns}/"), format!("model/{ns}/")];
    s.model_usage
        .retain(|k, _| k != &pre[0] && !k.starts_with(&pre[1]) && !k.starts_with(&pre[2]));
    s.model_rate.remove(ns);
}

/// 定期清理（主副本上，每 15 秒）：结束或不存在的任务的请求、过期的会话和执行记录、空的限速窗口。
/// 只删要删的对象，没有要删的时候不碰任何表（不产生要复制的改动）。
pub fn gc(s: &mut State, now: u64) {
    use crate::state::Phase;
    let lim = limits(s);
    let live: std::collections::BTreeSet<u64> = s
        .tasks
        .values()
        .filter(|t| !matches!(t.phase, Phase::Succeeded | Phase::Failed))
        .map(|t| t.id)
        .collect();
    if s.model_runs.keys().any(|(t, _)| !live.contains(t)) {
        s.model_runs.retain(|(t, _), _| live.contains(t));
    }
    let pods: std::collections::BTreeSet<(String, String)> = s
        .tasks
        .values()
        .map(|t| (t.meta.namespace.clone(), t.meta.name.clone()))
        .collect();
    let stale = |(n, p, _): &SessionKey, x: &Session| {
        !pods.contains(&(n.clone(), p.clone()))
            || (lim.session_retention > 0 && now > x.used + lim.session_retention)
    };
    if s.model_sessions.iter().any(|(k, x)| stale(k, x)) {
        s.model_sessions.retain(|k, x| !stale(k, x));
    }
    if lim.trace_retention > 0 && now > lim.trace_retention {
        let cutoff = now - lim.trace_retention;
        let old: Vec<TraceKey> = s
            .model_traces
            .iter()
            .filter(|(_, c)| c.steps.first().is_some_and(|x| x.ts < cutoff))
            .map(|(k, _)| k.clone())
            .collect();
        for k in old {
            let all_old = s.model_traces[&k].steps.iter().all(|x| x.ts < cutoff);
            if all_old {
                s.model_traces.remove(&k);
            } else if let Some(c) = s.model_traces.get_mut(&k) {
                c.steps.retain(|x| x.ts >= cutoff);
            }
        }
    }
    let nowms = now * 1000;
    let empty: Vec<String> = s
        .model_rate
        .iter()
        .filter(|(_, w)| w.ms.iter().all(|t| nowms >= *t + 60_000))
        .map(|(k, _)| k.clone())
        .collect();
    for k in empty {
        s.model_rate.remove(&k);
    }
}

/// 后台的清理线程（akd 启动时开）
pub fn start_gc(st: Shared) {
    std::thread::Builder::new()
        .name("harness-gc".into())
        .spawn(move || loop {
            std::thread::sleep(std::time::Duration::from_secs(15));
            let mut s = st.lock().unwrap();
            if s.is_leader() {
                gc(&mut s, unix_now());
            }
        })
        .ok();
}

// ------------------------------------------------------------------ 持久化（`persist::FIELDS`）
//
// 对象的键和 `ha::ops` 按内容认身份时一样：会话、执行记录、账本、限速窗口、请求都写一个 `name`
// （顶层不能有 `id`），快照里的键是 `n:<name>`。

pub fn message_json(m: &Message) -> String {
    let blocks = json::arr(m.blocks.iter().map(|b| {
        match b {
            Block::Text(t) => Obj::new().s("t", "text").s("text", t).finish(),
            Block::ToolUse { id, name, input } => Obj::new()
                .s("t", "use")
                .s("id", id)
                .s("name", name)
                .raw("input", &input.to_string())
                .finish(),
            Block::ToolResult { id, content, error } => Obj::new()
                .s("t", "result")
                .s("id", id)
                .s("content", content)
                .b("error", *error)
                .finish(),
        }
    }));
    Obj::new()
        .s(
            "role",
            match m.role {
                Role::User => "user",
                Role::Assistant => "assistant",
            },
        )
        .raw("blocks", &blocks)
        .finish()
}

pub fn message_from(j: &Json) -> Message {
    let g = |b: &Json, k: &str| b.get(k).and_then(Json::str).unwrap_or("").to_string();
    let blocks = j
        .get("blocks")
        .and_then(Json::arr)
        .unwrap_or(&[])
        .iter()
        .map(|b| match b.get("t").and_then(Json::str) {
            Some("use") => Block::ToolUse {
                id: g(b, "id"),
                name: g(b, "name"),
                input: b.get("input").cloned().unwrap_or(Json::Obj(vec![])),
            },
            Some("result") => Block::ToolResult {
                id: g(b, "id"),
                content: g(b, "content"),
                error: b.get("error").and_then(Json::bool).unwrap_or(false),
            },
            _ => Block::Text(g(b, "text")),
        })
        .collect();
    Message {
        role: if j.get("role").and_then(Json::str) == Some("assistant") {
            Role::Assistant
        } else {
            Role::User
        },
        blocks,
    }
}

fn messages_json(v: &[Message]) -> String {
    json::arr(v.iter().map(message_json))
}

fn messages_from(j: Option<&Json>) -> Vec<Message> {
    j.and_then(Json::arr)
        .unwrap_or(&[])
        .iter()
        .map(message_from)
        .collect()
}

fn num(v: f64) -> String {
    Json::Num(v).to_string()
}

fn u(j: &Json, k: &str) -> u64 {
    j.get(k).and_then(Json::u64).unwrap_or(0)
}

fn st(j: &Json, k: &str) -> String {
    j.get(k).and_then(Json::str).unwrap_or("").to_string()
}

fn opt_str(j: &Json, k: &str) -> Option<String> {
    j.get(k).and_then(Json::str).map(String::from)
}

fn f(j: &Json, k: &str) -> f64 {
    match j.get(k) {
        Some(Json::Num(n)) => *n,
        _ => 0.0,
    }
}

fn result_json(o: Obj, r: &Option<(bool, String)>) -> Obj {
    match r {
        Some((ok, t)) => o.b("ok", *ok).s("result", t),
        None => o,
    }
}

fn result_from(j: &Json) -> Option<(bool, String)> {
    j.get("ok")
        .and_then(Json::bool)
        .map(|ok| (ok, st(j, "result")))
}

// 键
pub fn key_sess(k: &SessionKey) -> String {
    format!("n:{}/{}/{}", k.0, k.1, k.2)
}
pub fn parse_sess(k: &str) -> Option<SessionKey> {
    let mut p = k.strip_prefix("n:")?.splitn(3, '/');
    Some((p.next()?.into(), p.next()?.into(), p.next()?.into()))
}
pub fn key_trace(k: &TraceKey) -> String {
    format!("n:{}/{}/{}", k.0, k.1, k.2)
}
pub fn parse_trace(k: &str) -> Option<TraceKey> {
    let mut p = k.strip_prefix("n:")?.splitn(3, '/');
    Some((p.next()?.into(), p.next()?.into(), p.next()?.parse().ok()?))
}
pub fn key_run(k: &(u64, String)) -> String {
    format!("n:{}/{}", k.0, k.1)
}
pub fn parse_run(k: &str) -> Option<(u64, String)> {
    let (t, v) = k.strip_prefix("n:")?.split_once('/')?;
    Some((t.parse().ok()?, v.into()))
}
pub fn key_str(k: &String) -> String {
    format!("n:{k}")
}
pub fn parse_str(k: &str) -> Option<String> {
    k.strip_prefix("n:").map(String::from)
}

pub fn session_json(k: &SessionKey, x: &Session) -> String {
    Obj::new()
        .s("name", &format!("{}/{}/{}", k.0, k.1, k.2))
        .s("namespace", &k.0)
        .s("pod", &k.1)
        .s("conversation", &k.2)
        .opt_s("system", x.system.as_deref())
        .opt_s("summary", x.summary.as_deref())
        .raw("messages", &messages_json(&x.messages))
        .n("created", x.created)
        .n("used", x.used)
        .n("turns", x.turns)
        .finish()
}

pub fn restore_session(s: &mut State, j: &Json) -> Result<(), String> {
    let k = (st(j, "namespace"), st(j, "pod"), st(j, "conversation"));
    if k.1.is_empty() || k.2.is_empty() {
        return Err("model_sessions: missing pod or conversation".into());
    }
    s.model_sessions.insert(
        k,
        Session {
            system: opt_str(j, "system"),
            summary: opt_str(j, "summary"),
            messages: messages_from(j.get("messages")),
            created: u(j, "created"),
            used: u(j, "used"),
            turns: u(j, "turns"),
        },
    );
    Ok(())
}

pub fn step_json(x: &Step) -> String {
    Obj::new()
        .n("seq", x.seq)
        .n("ts", x.ts)
        .s("trace", &x.trace)
        .n("task", x.task)
        .s("kind", &x.kind)
        .s("name", &x.name)
        .s("detail", &x.detail)
        .n("inputTokens", x.input_tokens)
        .n("outputTokens", x.output_tokens)
        .raw("costUSD", &num(x.cost))
        .n("latencyMs", x.latency_ms)
        .b("ok", x.ok)
        .finish()
}

pub fn step_from(j: &Json) -> Step {
    Step {
        seq: u(j, "seq"),
        ts: u(j, "ts"),
        trace: st(j, "trace"),
        task: u(j, "task"),
        kind: st(j, "kind"),
        name: st(j, "name"),
        detail: st(j, "detail"),
        input_tokens: u(j, "inputTokens"),
        output_tokens: u(j, "outputTokens"),
        cost: f(j, "costUSD"),
        latency_ms: u(j, "latencyMs"),
        ok: j.get("ok").and_then(Json::bool).unwrap_or(true),
    }
}

pub fn chunk_json(k: &TraceKey, c: &Chunk) -> String {
    Obj::new()
        .s("name", &format!("{}/{}/{}", k.0, k.1, k.2))
        .s("namespace", &k.0)
        .s("pod", &k.1)
        .n("chunk", k.2)
        .raw("steps", &json::arr(c.steps.iter().map(step_json)))
        .finish()
}

pub fn restore_chunk(s: &mut State, j: &Json) -> Result<(), String> {
    let k = (st(j, "namespace"), st(j, "pod"), u(j, "chunk"));
    let steps = j
        .get("steps")
        .and_then(Json::arr)
        .unwrap_or(&[])
        .iter()
        .map(step_from)
        .collect();
    s.model_traces.insert(k, Chunk { steps });
    Ok(())
}

fn usage_json(x: &Usage) -> String {
    Obj::new()
        .n("calls", x.calls)
        .n("errors", x.errors)
        .n("inputTokens", x.input)
        .n("outputTokens", x.output)
        .raw("costUSD", &num(x.cost))
        .finish()
}

fn usage_from(j: Option<&Json>) -> Usage {
    let Some(j) = j else {
        return Usage::default();
    };
    Usage {
        calls: u(j, "calls"),
        errors: u(j, "errors"),
        input: u(j, "inputTokens"),
        output: u(j, "outputTokens"),
        cost: f(j, "costUSD"),
    }
}

pub fn ledger_json(k: &String, l: &Ledger) -> String {
    Obj::new()
        .s("name", k)
        .raw("total", &usage_json(&l.total))
        .n("day", l.day)
        .raw("daily", &usage_json(&l.daily))
        .n("month", l.month)
        .raw("monthly", &usage_json(&l.monthly))
        .n("updated", l.updated)
        .raw(
            "hours",
            &json::arr(
                l.hours
                    .iter()
                    .map(|(h, x)| Obj::new().n("h", *h).raw("u", &usage_json(x)).finish()),
            ),
        )
        .finish()
}

pub fn restore_ledger(s: &mut State, j: &Json) -> Result<(), String> {
    let k = st(j, "name");
    if k.is_empty() {
        return Err("model_usage: missing name".into());
    }
    s.model_usage.insert(
        k,
        Ledger {
            total: usage_from(j.get("total")),
            day: u(j, "day"),
            daily: usage_from(j.get("daily")),
            month: u(j, "month"),
            monthly: usage_from(j.get("monthly")),
            updated: u(j, "updated"),
            hours: j
                .get("hours")
                .and_then(Json::arr)
                .unwrap_or(&[])
                .iter()
                .map(|x| (u(x, "h"), usage_from(x.get("u"))))
                .collect(),
        },
    );
    Ok(())
}

pub fn window_json(k: &String, w: &Window) -> String {
    Obj::new()
        .s("name", k)
        .raw("ms", &json::arr(w.ms.iter().map(|t| t.to_string())))
        .raw(
            "tok",
            &json::arr(w.tok.iter().map(|(t, n)| format!("[{t},{n}]"))),
        )
        .finish()
}

pub fn restore_window(s: &mut State, j: &Json) -> Result<(), String> {
    let k = st(j, "name");
    let ms = j
        .get("ms")
        .and_then(Json::arr)
        .unwrap_or(&[])
        .iter()
        .filter_map(Json::u64)
        .collect();
    let tok = j
        .get("tok")
        .and_then(Json::arr)
        .unwrap_or(&[])
        .iter()
        .filter_map(|p| {
            let a = p.arr()?;
            Some((a.first()?.u64()?, a.get(1)?.u64()?))
        })
        .collect();
    s.model_rate.insert(k, Window { ms, tok });
    Ok(())
}

fn call_json(c: &ToolCall) -> String {
    result_json(
        Obj::new()
            .s("id", &c.id)
            .s("name", &c.name)
            .raw("args", &c.args.to_string())
            .n("call", c.call)
            .b("effect", c.effect),
        &c.result,
    )
    .finish()
}

fn call_from(j: &Json) -> ToolCall {
    ToolCall {
        id: st(j, "id"),
        name: st(j, "name"),
        args: j.get("args").cloned().unwrap_or(Json::Obj(vec![])),
        call: u(j, "call"),
        effect: j.get("effect").and_then(Json::bool).unwrap_or(true),
        result: result_from(j),
    }
}

pub fn run_json(k: &(u64, String), r: &Run) -> String {
    let mut o = Obj::new()
        .s("name", &format!("{}/{}", k.0, k.1))
        .n("task", k.0)
        .s("verb", &k.1)
        .raw(
            "seq",
            &r.seq
                .map(|x| x.to_string())
                .unwrap_or_else(|| "null".into()),
        )
        // 64 位的哈希写成字符串（JSON 的数是 f64）
        .s("hash", &format!("{:016x}", r.hash))
        .s("trace", &r.trace)
        .s("namespace", &r.ns)
        .s("pod", &r.pod)
        .s("node", &r.node)
        .n("started", r.started)
        .n("updated", r.updated)
        .n("resumed", r.resumed)
        .n("nextCall", r.next_call);
    if let Some((ok, t)) = &r.done {
        o = o.raw("done", &Obj::new().b("ok", *ok).s("result", t).finish());
    }
    if let Some(l) = &r.agent {
        o = o.raw(
            "agent",
            &Obj::new()
                .n("step", l.step)
                .raw("messages", &messages_json(&l.messages))
                .raw("calls", &json::arr(l.calls.iter().map(call_json)))
                .n("tokens", l.tokens)
                .raw("costUSD", &num(l.cost))
                .finish(),
        );
    }
    o.finish()
}

pub fn restore_run(s: &mut State, j: &Json) -> Result<(), String> {
    let task = j.get("task").and_then(Json::u64).ok_or("model_runs.task")?;
    let verb = st(j, "verb");
    let agent = j.get("agent").map(|a| Loop {
        step: u(a, "step") as u32,
        messages: messages_from(a.get("messages")),
        calls: a
            .get("calls")
            .and_then(Json::arr)
            .unwrap_or(&[])
            .iter()
            .map(call_from)
            .collect(),
        tokens: u(a, "tokens"),
        cost: f(a, "costUSD"),
    });
    s.model_runs.insert(
        (task, verb.clone()),
        Run {
            task,
            verb,
            seq: j.get("seq").and_then(Json::u64),
            hash: u64::from_str_radix(&st(j, "hash"), 16).unwrap_or(0),
            trace: st(j, "trace"),
            ns: st(j, "namespace"),
            pod: st(j, "pod"),
            node: st(j, "node"),
            started: u(j, "started"),
            updated: u(j, "updated"),
            resumed: u(j, "resumed") as u32,
            next_call: u(j, "nextCall"),
            done: j.get("done").and_then(result_from),
            agent,
        },
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modelcfg::{Budget, BudgetScope, Config, Period, Unit};

    fn step(ts: u64) -> Step {
        Step {
            seq: 0,
            ts,
            trace: "t".into(),
            task: 1,
            kind: "tool".into(),
            name: "kv_get".into(),
            detail: "x".into(),
            input_tokens: 1,
            output_tokens: 2,
            cost: 0.125,
            latency_ms: 3,
            ok: true,
        }
    }

    #[test]
    fn traces_are_chunked_and_trimmed() {
        let mut s = State::default();
        let lim = Limits {
            trace_steps: 40,
            trace_pods: 2,
            ..Limits::default()
        };
        for i in 0..100 {
            record_step(&mut s, "ns", "a", step(1000 + i), &lim);
        }
        let v: Vec<u64> = steps(&s, "ns", "a").map(|x| x.seq).collect();
        assert_eq!(v.len(), 40);
        assert_eq!((v[0], *v.last().unwrap()), (61, 100));
        // 块号来自编号：61..=64 在块 1 里，65..=96 在块 2，97..=100 在块 3
        let chunks: Vec<u64> = s.model_traces.keys().map(|k| k.2).collect();
        assert_eq!(chunks, vec![1, 2, 3]);
        // Pod 的个数有上限：最久没动的让位
        record_step(&mut s, "ns", "b", step(5000), &lim);
        record_step(&mut s, "ns", "c", step(6000), &lim);
        let pods: Vec<String> = trace_pods(&s).into_iter().map(|(k, ..)| k.1).collect();
        assert_eq!(pods, vec!["b", "c"]);
        // 按时间清理
        let mut s2 = State::default();
        for i in 0..50 {
            record_step(&mut s2, "ns", "a", step(i * 10), &Limits::default());
        }
        s2.configmaps.insert(
            ("ak-system".into(), "ak-model".into()),
            crate::k8s::ConfigMap {
                meta: crate::state::Meta::default(),
                data: vec![("transcriptRetentionSeconds".into(), "100".into())],
                created: 0,
            },
        );
        gc(&mut s2, 500);
        let left: Vec<u64> = steps(&s2, "ns", "a").map(|x| x.ts).collect();
        assert_eq!(left.first().copied(), Some(400));
        assert_eq!(left.len(), 10);
        // 持久化来回
        let snap = crate::persist::snapshot(&s);
        let mut s3 = State::default();
        crate::persist::restore(&mut s3, &snap).unwrap();
        assert_eq!(*s3.model_traces, *s.model_traces);
    }

    #[test]
    fn ledgers_roll_over_by_day_and_month() {
        let mut l = Ledger::default();
        let jan31 = days_from_civil(2026, 1, 31) as u64 * 86400 + 3600;
        let u1 = Usage {
            calls: 1,
            input: 10,
            output: 5,
            cost: 0.5,
            ..Usage::default()
        };
        l.add(&u1, jan31);
        l.add(&u1, jan31 + 10);
        assert_eq!(l.daily_at(jan31).tokens(), 30);
        assert_eq!(month_name(l.month), "2026-01");
        assert_eq!(day_name(l.day), "2026-01-31");
        // 第二天：当天的从零开始，当月的接着算；下个月：当月的也从零开始
        let feb1 = jan31 + 86400;
        assert_eq!(l.daily_at(feb1).tokens(), 0);
        assert_eq!(l.monthly_at(feb1).tokens(), 0);
        assert_eq!(
            next_month(jan31),
            days_from_civil(2026, 2, 1) as u64 * 86400
        );
        assert_eq!(next_day(jan31), days_from_civil(2026, 2, 1) as u64 * 86400);
        l.add(&u1, feb1);
        assert_eq!(l.daily.tokens(), 15);
        assert_eq!(l.monthly.tokens(), 15);
        assert_eq!(l.total.tokens(), 45);
        assert_eq!(
            next_month(days_from_civil(2026, 12, 5) as u64 * 86400),
            days_from_civil(2027, 1, 1) as u64 * 86400
        );
    }

    #[test]
    fn budgets_cover_scopes_and_periods() {
        let mut s = State::default();
        let mut cfg = Config::default();
        cfg.ep.model = "m1".into();
        assert!(check_budget(&s, "ns", "p", &cfg).is_ok());
        charge(
            &mut s,
            "ns",
            "p",
            "mock",
            "m1",
            &Usage {
                calls: 1,
                input: 100,
                output: 50,
                cost: 0.02,
                ..Usage::default()
            },
        );
        cfg.budgets = vec![Budget {
            scope: BudgetScope::Model,
            period: Period::Daily,
            unit: Unit::Calls,
            limit: 1.0,
        }];
        let e = check_budget(&s, "ns", "p", &cfg).unwrap_err();
        assert!(
            e.contains("model mock/m1 in namespace ns has made 1 of its 1 daily calls (resets at "),
            "{e}"
        );
        // 别的模型不受影响
        cfg.ep.model = "m2".into();
        assert!(check_budget(&s, "ns", "p", &cfg).is_ok());
        cfg.budgets = vec![Budget {
            scope: BudgetScope::Pod,
            period: Period::Monthly,
            unit: Unit::Tokens,
            limit: 100.0,
        }];
        assert!(check_budget(&s, "ns", "p", &cfg)
            .unwrap_err()
            .contains("pod ns/p has used 150 of its 100 monthly tokens"));
        // 老的写法（累计）的消息不变
        cfg.budgets.clear();
        cfg.ns_budget_usd = Some(0.01);
        assert!(check_budget(&s, "ns", "p", &cfg).unwrap_err().contains(
            "model budget exhausted: namespace ns has spent $0.0200 of its $0.0100 budget"
        ));
        let b = budgets_json(&s, "ns", Some("p"), &cfg);
        assert!(b.contains(r#""exhausted":true"#), "{b}");
        // 账本随状态持久化
        let snap = crate::persist::snapshot(&s);
        let mut s2 = State::default();
        crate::persist::restore(&mut s2, &snap).unwrap();
        assert_eq!(*s2.model_usage, *s.model_usage);
        assert!(check_budget(&s2, "ns", "p", &cfg).is_err());
    }

    #[test]
    fn rolling_windows_and_billing_cycles() {
        let mut l = Ledger::default();
        let u1 = Usage {
            calls: 1,
            input: 10,
            cost: 1.0,
            ..Usage::default()
        };
        // 2026-12-10 12:00 UTC 和 2026-12-14 12:00 UTC 各一次
        let t1 = days_from_civil(2026, 12, 10) as u64 * 86400 + 12 * 3600;
        let t2 = t1 + 4 * 86400;
        l.add(&u1, t1);
        l.add(&u1, t2);
        // 最近 24 小时只有第二次；最近 7 天两次都有
        let (u, frees, _) = window_usage(&l, Period::Rolling(24), t2 + 3600, 1);
        assert_eq!(u.calls, 1);
        assert_eq!(frees, Some(t2 + 24 * 3600));
        assert_eq!(window_usage(&l, Period::Rolling(168), t2, 1).0.calls, 2);
        // 账单周期从 12 号开始：12-14 的那次在周期里，12-10 的那次在上一个周期
        let (u, next, word) = window_usage(&l, Period::Billing, t2, 12);
        assert_eq!(u.calls, 1);
        assert_eq!(next, Some(days_from_civil(2027, 1, 12) as u64 * 86400));
        assert_eq!(word, "billing-cycle ");
        assert_eq!(window_usage(&l, Period::Billing, t2, 1).0.calls, 2);
        // 跨年：1 月 5 号、周期从 20 号开始 → 周期是 12-20 到 1-20
        let jan5 = days_from_civil(2027, 1, 5) as u64 * 86400;
        assert_eq!(
            billing_cycle(jan5, 20),
            (
                days_from_civil(2026, 12, 20) as u64 * 86400,
                days_from_civil(2027, 1, 20) as u64 * 86400
            )
        );
        // 太老的小时丢掉
        l.add(&u1, t2 + 40 * 86400);
        assert!(l.hours.len() <= 2 && l.hours.keys().all(|h| *h * 3600 > t2));
        // 账本带着小时持久化
        let mut s = State::default();
        s.model_usage.insert("ns/x".into(), l.clone());
        let j = Json::parse(&ledger_json(&"ns/x".to_string(), &l)).unwrap();
        let mut s2 = State::default();
        restore_ledger(&mut s2, &j).unwrap();
        assert_eq!(s2.model_usage["ns/x"], l);
        // 拒绝的消息
        let mut cfg = Config::default();
        cfg.budgets = vec![Budget {
            scope: BudgetScope::Namespace,
            period: Period::Rolling(24),
            unit: Unit::Calls,
            limit: 1.0,
        }];
        charge(&mut s, "ns", "p", "mock", "m", &u1);
        let e = check_budget(&s, "ns", "p", &cfg).unwrap_err();
        assert!(
            e.contains("1 of its 1 rolling-1d calls (starts to free up at "),
            "{e}"
        );
    }

    #[test]
    fn token_rate_window() {
        let mut s = State::default();
        assert_eq!(token_take(&mut s, "ns", 1000, 600, 1_000).unwrap(), None);
        // 满了：要等第一条过期
        assert_eq!(
            token_take(&mut s, "ns", 1000, 600, 2_000).unwrap(),
            Some(59_000)
        );
        // 回来以后按实际用量改：只用了 300，就又放得下了
        token_settle(&mut s, "ns", 1_000, 600, 300);
        assert_eq!(token_take(&mut s, "ns", 1000, 600, 2_000).unwrap(), None);
        assert!(token_take(&mut s, "ns", 1000, 5000, 2_000).is_err());
        // 一分钟以后都过期了
        assert_eq!(token_take(&mut s, "ns", 1000, 900, 70_000).unwrap(), None);
        let w = s.model_rate["ns"].clone();
        let j = Json::parse(&window_json(&"ns".to_string(), &w)).unwrap();
        let mut s2 = State::default();
        restore_window(&mut s2, &j).unwrap();
        assert_eq!(s2.model_rate["ns"], w);
    }

    #[test]
    fn rate_window_and_runs_roundtrip() {
        let mut s = State::default();
        assert_eq!(rate_take(&mut s, "ns", 2, 1_000), None);
        assert_eq!(rate_take(&mut s, "ns", 2, 2_000), None);
        assert_eq!(rate_take(&mut s, "ns", 2, 3_000), Some(58_000));
        assert_eq!(rate_take(&mut s, "ns", 2, 61_000), None);
        let mut lp = Loop {
            step: 2,
            messages: vec![Message::user("goal")],
            ..Loop::default()
        };
        lp.messages.push(Message {
            role: Role::Assistant,
            blocks: vec![
                Block::Text("thinking".into()),
                Block::ToolUse {
                    id: "c1".into(),
                    name: "kv_set".into(),
                    input: Json::parse(r#"{"key":"a","value":1.5}"#).unwrap(),
                },
            ],
        });
        lp.calls.push(ToolCall {
            id: "c1".into(),
            name: "kv_set".into(),
            args: Json::parse(r#"{"key":"a"}"#).unwrap(),
            call: 7,
            effect: true,
            result: Some((false, "boom".into())),
        });
        s.model_runs.insert(
            (5, "AGENT".into()),
            Run {
                task: 5,
                verb: "AGENT".into(),
                seq: Some(3),
                hash: u64::MAX - 1,
                trace: "abc".into(),
                ns: "ns".into(),
                pod: "p".into(),
                node: "n1".into(),
                next_call: 7,
                agent: Some(lp),
                ..Run::default()
            },
        );
        s.model_sessions.insert(
            ("ns".into(), "p".into(), "a/b".into()),
            Session {
                system: Some("sys".into()),
                messages: vec![Message::user("hi"), Message::assistant("yo")],
                turns: 1,
                ..Session::default()
            },
        );
        let snap = crate::persist::snapshot(&s);
        let mut s2 = State::default();
        crate::persist::restore(&mut s2, &snap).unwrap();
        assert_eq!(*s2.model_runs, *s.model_runs);
        assert_eq!(*s2.model_sessions, *s.model_sessions);
        assert_eq!(*s2.model_rate, *s.model_rate);
        assert!(s2.model_runs[&(5, "AGENT".into())].same(Some(3), u64::MAX - 1));
        assert!(!s2.model_runs[&(5, "AGENT".into())].same(Some(4), u64::MAX - 1));
        assert_eq!(alloc_call(&mut s2, 5, "AGENT"), 8);
        assert_eq!(delete_sessions(&mut s2, "ns", "p", Some("a/b")), 1);
    }

    #[test]
    fn side_effect_rule() {
        assert!(!tool_effect("kv@", &["k".into()]));
        assert!(tool_effect("kv!", &["k".into(), "v".into()]));
        assert!(!tool_effect("http", &["get".into(), "u".into()]));
        assert!(tool_effect("http", &["POST".into(), "u".into()]));
        assert!(!tool_effect("api", &["GET".into()]));
        assert!(tool_effect("word:dbl", &[]));
        assert!(tool_effect("mcp:calc/add", &[]));
        assert!(!tool_effect("file@", &["/x".into()]));
        assert!(tool_effect("file!", &["/x".into(), "y".into()]));
        assert!(!tool_effect("clock", &[]));
    }
}
