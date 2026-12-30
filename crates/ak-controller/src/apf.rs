//! API Priority and Fairness（`flowcontrol.apiserver.k8s.io/v1` 的 FlowSchema 和 PriorityLevelConfiguration）。
//!
//! 和 kube-apiserver 一样，认证之后每个请求先分类：按 `matchingPrecedence`（小的先，相同时按名字）找第一个
//! 匹配的 FlowSchema（`rules[].subjects`：User / Group / ServiceAccount，`*` 通配；`resourceRules`：verbs、
//! apiGroups、resources、`clusterScope`、namespaces；`nonResourceRules`：verbs、nonResourceURLs，`/*` 结尾的前缀），
//! 它的 `priorityLevelConfiguration` 决定排队的地方，`distinguisherMethod`（ByUser / ByNamespace）决定流。
//!
//! - `Exempt` 的级别不限；
//! - `Limited` 的级别分到的并发（座位）是 `ceil(服务器的并发 × nominalConcurrencyShares / 所有 Limited 级别的
//!   份额之和)`，服务器的并发是 `--max-requests-inflight`（默认 400）加 `--max-mutating-requests-inflight`（默认 200）。
//!   座位满了时：`limitResponse.type: Reject` 马上回 429；`Queue` 时按流的哈希洗牌分片（shuffle sharding：
//!   从 `queues` 个队列里发 `handSize` 张牌，挑排队和执行的座位最少的那个），队列已有 `queueLengthLimit` 个请求时
//!   回 429，否则排队；有座位空出来时按公平排队从“虚拟开始时间”最小的非空队列里取下一个（每个队列按派出去的座位
//!   计时，空了以后重新加入时不留积蓄）。排队超过 15 秒回 429。
//! - 一个请求占的座位：list 按这类资源现在的对象数（变更日志里的）估，每 100 个一个座位，最多 10 个，
//!   不超过这个级别的并发；其他请求一个座位。watch 只在开始时占一个座位（发完开头就放开），exec / attach /
//!   port-forward / `logs -f` 这样的长连接不受限制（和 Kubernetes 一样）。
//!
//! 回答带 `X-Kubernetes-PF-FlowSchema-UID` 和 `X-Kubernetes-PF-PriorityLevel-UID`；429 带 `Retry-After: 1`。
//! 和 kube-apiserver 一样，主副本维护两组“必需的”配置对象：`exempt`（`system:masters` 组，不限）和 `catch-all`
//! （所有人，份额 5，Reject），被删掉或者改掉时恢复。FlowSchema 指向不存在的级别时条件 `Dangling` 为 True
//! （这样的 FlowSchema 不参与匹配）。`/debug/api_priority_and_fairness/dump_priority_levels` 列出每个级别的
//! 状态（和 kube-apiserver 的格式一样）。限制：级别之间不借座位（`lendablePercent` / `borrowingLimitPercent`
//! 只校验不生效），没有 `system` / `leader-election` 这些建议的配置，计数只在内存里（重启清零），高可用时每个
//! 副本各算各的。
use crate::api::{Req, Resp};
use crate::auth::{Attr, User};
use crate::json::{self, Json, Obj};
use crate::state::State;
use crate::Shared;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant};

pub const GROUP: &str = "flowcontrol.apiserver.k8s.io";
pub const FS: &str = "flowschemas.flowcontrol.apiserver.k8s.io";
pub const PL: &str = "prioritylevelconfigurations.flowcontrol.apiserver.k8s.io";

static READ_LIMIT: AtomicUsize = AtomicUsize::new(400);
static MUTATING_LIMIT: AtomicUsize = AtomicUsize::new(200);

/// `--max-requests-inflight` 和 `--max-mutating-requests-inflight`
pub fn set_limits(read: usize, mutating: usize) {
    READ_LIMIT.store(read, Ordering::Relaxed);
    MUTATING_LIMIT.store(mutating, Ordering::Relaxed);
}

fn server_cl() -> usize {
    (READ_LIMIT.load(Ordering::Relaxed) + MUTATING_LIMIT.load(Ordering::Relaxed)).max(1)
}

const QUEUE_WAIT: Duration = Duration::from_secs(15);

// ------------------------------------------------------------------ 配置

#[derive(Debug, Clone, Default)]
struct Subject {
    kind: String,
    name: String,
    ns: String,
}

#[derive(Debug, Clone, Default)]
struct Rule {
    subjects: Vec<Subject>,
    /// (verbs, apiGroups, resources, clusterScope, namespaces)
    resources: Vec<(Vec<String>, Vec<String>, Vec<String>, bool, Vec<String>)>,
    /// (verbs, nonResourceURLs)
    non_resources: Vec<(Vec<String>, Vec<String>)>,
}

#[derive(Debug, Clone)]
struct Schema {
    name: String,
    uid: String,
    precedence: u64,
    level: String,
    distinguisher: String,
    rules: Vec<Rule>,
}

#[derive(Debug, Clone)]
struct LevelCfg {
    name: String,
    uid: String,
    exempt: bool,
    shares: usize,
    reject: bool,
    queues: usize,
    hand: usize,
    qlimit: usize,
}

#[derive(Default)]
struct Config {
    schemas: Vec<Schema>,
    levels: HashMap<String, LevelCfg>,
}

static CONFIG: RwLock<Option<Arc<Config>>> = RwLock::new(None);

fn strs(j: Option<&Json>) -> Vec<String> {
    j.and_then(Json::arr)
        .unwrap_or_default()
        .iter()
        .filter_map(|x| x.str().map(String::from))
        .collect()
}

fn parse_schema(name: &str, uid: &str, o: &Json) -> Option<Schema> {
    let spec = o.get("spec")?;
    let rules = spec
        .get("rules")
        .and_then(Json::arr)
        .unwrap_or_default()
        .iter()
        .map(|r| Rule {
            subjects: r
                .get("subjects")
                .and_then(Json::arr)
                .unwrap_or_default()
                .iter()
                .map(|s| {
                    let kind = s.get("kind").and_then(Json::str).unwrap_or("").to_string();
                    let sub = match kind.as_str() {
                        "User" => s.get("user"),
                        "Group" => s.get("group"),
                        _ => s.get("serviceAccount"),
                    };
                    let g = |k: &str| {
                        sub.and_then(|x| x.get(k))
                            .and_then(Json::str)
                            .unwrap_or("")
                            .to_string()
                    };
                    Subject {
                        kind,
                        name: g("name"),
                        ns: g("namespace"),
                    }
                })
                .collect(),
            resources: r
                .get("resourceRules")
                .and_then(Json::arr)
                .unwrap_or_default()
                .iter()
                .map(|x| {
                    (
                        strs(x.get("verbs")),
                        strs(x.get("apiGroups")),
                        strs(x.get("resources")),
                        x.get("clusterScope").and_then(Json::bool).unwrap_or(false),
                        strs(x.get("namespaces")),
                    )
                })
                .collect(),
            non_resources: r
                .get("nonResourceRules")
                .and_then(Json::arr)
                .unwrap_or_default()
                .iter()
                .map(|x| (strs(x.get("verbs")), strs(x.get("nonResourceURLs"))))
                .collect(),
        })
        .collect();
    Some(Schema {
        name: name.to_string(),
        uid: uid.to_string(),
        precedence: spec
            .get("matchingPrecedence")
            .and_then(Json::u64)
            .unwrap_or(1000),
        level: spec
            .at(&["priorityLevelConfiguration", "name"])
            .and_then(Json::str)
            .unwrap_or("")
            .to_string(),
        distinguisher: spec
            .at(&["distinguisherMethod", "type"])
            .and_then(Json::str)
            .unwrap_or("")
            .to_string(),
        rules,
    })
}

fn parse_level(name: &str, uid: &str, o: &Json) -> Option<LevelCfg> {
    let spec = o.get("spec")?;
    let exempt = spec.get("type").and_then(Json::str) == Some("Exempt");
    let l = spec.get("limited");
    let lr = l.and_then(|l| l.get("limitResponse"));
    let q = lr.and_then(|r| r.get("queuing"));
    let n = |j: Option<&Json>, k: &str, d: u64| {
        j.and_then(|x| x.get(k)).and_then(Json::u64).unwrap_or(d) as usize
    };
    Some(LevelCfg {
        name: name.to_string(),
        uid: uid.to_string(),
        exempt,
        shares: n(l, "nominalConcurrencyShares", 30),
        reject: lr.and_then(|r| r.get("type")).and_then(Json::str) != Some("Queue"),
        queues: n(q, "queues", 64).max(1),
        hand: n(q, "handSize", 8).max(1),
        qlimit: n(q, "queueLengthLimit", 50).max(1),
    })
}

// ------------------------------------------------------------------ 必需的配置对象

fn mandatory() -> Vec<(&'static str, &'static str, String)> {
    let meta = |n: &str| {
        Obj::new()
            .s("name", n)
            .raw(
                "annotations",
                r#"{"apf.kubernetes.io/autoupdate-spec":"true"}"#,
            )
            .finish()
    };
    let pl = |n: &str, spec: &str| {
        Obj::new()
            .s("apiVersion", &format!("{GROUP}/v1"))
            .s("kind", "PriorityLevelConfiguration")
            .raw("metadata", &meta(n))
            .raw("spec", spec)
            .finish()
    };
    let fs = |n: &str, spec: &str| {
        Obj::new()
            .s("apiVersion", &format!("{GROUP}/v1"))
            .s("kind", "FlowSchema")
            .raw("metadata", &meta(n))
            .raw("spec", spec)
            .finish()
    };
    let all = r#""resourceRules":[{"verbs":["*"],"apiGroups":["*"],"resources":["*"],"clusterScope":true,"namespaces":["*"]}],"nonResourceRules":[{"verbs":["*"],"nonResourceURLs":["*"]}]"#;
    vec![
        (
            PL,
            "exempt",
            pl(
                "exempt",
                r#"{"type":"Exempt","exempt":{"nominalConcurrencyShares":0,"lendablePercent":0}}"#,
            ),
        ),
        (
            PL,
            "catch-all",
            pl(
                "catch-all",
                r#"{"type":"Limited","limited":{"nominalConcurrencyShares":5,"lendablePercent":0,"limitResponse":{"type":"Reject"}}}"#,
            ),
        ),
        (
            FS,
            "exempt",
            fs(
                "exempt",
                &format!(
                    r#"{{"matchingPrecedence":1,"priorityLevelConfiguration":{{"name":"exempt"}},"rules":[{{"subjects":[{{"kind":"Group","group":{{"name":"system:masters"}}}}],{}}}]}}"#,
                    all
                ),
            ),
        ),
        (
            FS,
            "catch-all",
            fs(
                "catch-all",
                &format!(
                    r#"{{"matchingPrecedence":10000,"priorityLevelConfiguration":{{"name":"catch-all"}},"distinguisherMethod":{{"type":"ByUser"}},"rules":[{{"subjects":[{{"kind":"Group","group":{{"name":"system:unauthenticated"}}}},{{"kind":"Group","group":{{"name":"system:authenticated"}}}}],{}}}]}}"#,
                    all
                ),
            ),
        ),
    ]
}

/// 主副本上：必需的对象不在或者 spec 被改了（`autoupdate-spec` 为 true 时）就恢复
fn ensure_mandatory(s: &mut State) -> bool {
    let mut changed = false;
    for (crd, name, body) in mandatory() {
        let want = Json::parse(&body).unwrap_or(Json::Null);
        let key = (String::new(), name.to_string());
        let cur = s.custom.get(crd).and_then(|m| m.get(&key));
        let ok = cur.is_some_and(|o| {
            o.obj
                .at(&[
                    "metadata",
                    "annotations",
                    "apf.kubernetes.io/autoupdate-spec",
                ])
                .and_then(Json::str)
                == Some("false")
                || o.obj.get("spec") == want.get("spec")
        });
        if ok {
            continue;
        }
        changed = true;
        match s.custom.get_mut(crd).and_then(|m| m.get_mut(&key)) {
            Some(o) => {
                if let Some(sp) = want.get("spec") {
                    o.obj.set("spec", sp.clone());
                }
            }
            None => {
                let o = crate::crd::CustomObj {
                    obj: want,
                    created: crate::state::unix_now(),
                    uid: crate::uid::new(),
                    generation: 1,
                    managed: vec![],
                };
                s.custom.entry(crd.to_string()).or_default().insert(key, o);
            }
        }
    }
    changed
}

/// 重新读配置（后台每秒一次，这两种资源写了以后马上一次）
pub fn refresh(st: &Shared) {
    let mut s = st.lock().unwrap();
    if s.is_leader() && ensure_mandatory(&mut s) {
        crate::k8s_api::observe_watched(&s);
    }
    let mut cfg = Config::default();
    let objs = |s: &State, crd: &str| -> Vec<(String, String, Json)> {
        s.custom
            .get(crd)
            .map(|m| {
                m.iter()
                    .map(|((_, n), o)| (n.clone(), o.uid.clone(), o.obj.clone()))
                    .collect()
            })
            .unwrap_or_default()
    };
    for (n, uid, o) in objs(&s, PL) {
        if let Some(l) = parse_level(&n, &uid, &o) {
            cfg.levels.insert(n, l);
        }
    }
    let mut dangling = Vec::new();
    for (n, uid, o) in objs(&s, FS) {
        if let Some(sc) = parse_schema(&n, &uid, &o) {
            let d = !cfg.levels.contains_key(&sc.level);
            dangling.push((n.clone(), d, sc.level.clone()));
            if !d {
                cfg.schemas.push(sc);
            }
        }
    }
    cfg.schemas
        .sort_by(|a, b| (a.precedence, &a.name).cmp(&(b.precedence, &b.name)));
    // FlowSchema 的 Dangling 条件
    if s.is_leader() {
        let mut touched = false;
        for (n, d, lv) in dangling {
            let key = (String::new(), n);
            let Some(o) = s.custom.get(FS).and_then(|m| m.get(&key)) else {
                continue;
            };
            let status = if d { "True" } else { "False" };
            let cur = o
                .obj
                .at(&["status", "conditions"])
                .and_then(Json::arr)
                .and_then(|a| a.first().cloned());
            if cur
                .as_ref()
                .and_then(|c| c.get("status"))
                .and_then(Json::str)
                == Some(status)
            {
                continue;
            }
            let (reason, msg) = if d {
                (
                    "NotFound",
                    format!("This FlowSchema references the PriorityLevelConfiguration object named {lv:?} but there is no such object"),
                )
            } else {
                (
                    "Found",
                    format!("This FlowSchema references the PriorityLevelConfiguration object named {lv:?} and it exists"),
                )
            };
            let c = Obj::new()
                .s("type", "Dangling")
                .s("status", status)
                .s(
                    "lastTransitionTime",
                    &crate::k8s::rfc3339(crate::state::unix_now()),
                )
                .s("reason", reason)
                .s("message", &msg)
                .finish();
            if let Some(o) = s.custom.get_mut(FS).and_then(|m| m.get_mut(&key)) {
                o.obj.set(
                    "status",
                    Json::parse(&format!(r#"{{"conditions":[{c}]}}"#)).unwrap_or(Json::Null),
                );
                touched = true;
            }
        }
        if touched {
            crate::k8s_api::observe_watched(&s);
        }
    }
    drop(s);
    // 每个 Limited 级别的并发
    let total: usize = cfg
        .levels
        .values()
        .filter(|l| !l.exempt)
        .map(|l| l.shares)
        .sum::<usize>()
        .max(1);
    let cl = server_cl();
    let mut states = STATES.lock().unwrap();
    for l in cfg.levels.values() {
        let limit = if l.exempt {
            usize::MAX
        } else {
            (cl * l.shares).div_ceil(total).max(1)
        };
        let ls = states
            .entry(l.name.clone())
            .or_insert_with(|| Arc::new(LevelState::default()));
        let mut i = ls.m.lock().unwrap();
        i.limit = limit;
        if i.queues.len() != l.queues {
            // 队列数变了：排着的请求重新放进第一个队列
            let waiting: Vec<Ticket> = i.queues.drain(..).flatten().collect();
            i.queues = (0..l.queues).map(|_| VecDeque::new()).collect();
            i.vstart = vec![0.0; l.queues];
            i.qexec = vec![0; l.queues];
            i.queues[0].extend(waiting);
        }
        dispatch(&mut i);
        ls.cv.notify_all();
    }
    drop(states);
    *CONFIG.write().unwrap() = Some(Arc::new(cfg));
}

/// 后台：每秒读一次配置
pub fn run(st: Shared) {
    loop {
        refresh(&st);
        std::thread::sleep(Duration::from_secs(1));
    }
}

// ------------------------------------------------------------------ 分类

fn has(list: &[String], x: &str) -> bool {
    list.iter().any(|v| v == "*" || v == x)
}

fn subject_ok(s: &Subject, u: &User) -> bool {
    match s.kind.as_str() {
        "User" => s.name == "*" || s.name == u.name,
        "Group" => s.name == "*" || u.groups.iter().any(|g| *g == s.name),
        "ServiceAccount" => {
            let Some(rest) = u.name.strip_prefix("system:serviceaccount:") else {
                return false;
            };
            let Some((ns, n)) = rest.split_once(':') else {
                return false;
            };
            (s.ns == "*" || s.ns == ns) && (s.name == "*" || s.name == n)
        }
        _ => false,
    }
}

/// 请求的属性：资源请求（Attr）或者非资源请求（动词、路径）
pub enum What<'a> {
    Resource(&'a Attr),
    NonResource(&'a str, &'a str),
}

fn rule_ok(r: &Rule, u: &User, w: &What) -> bool {
    if !r.subjects.iter().any(|s| subject_ok(s, u)) {
        return false;
    }
    match w {
        What::Resource(a) => r
            .resources
            .iter()
            .any(|(verbs, groups, res, cluster, nss)| {
                let res_name = a.resource.as_str();
                let top = res_name.split('/').next().unwrap_or("");
                has(verbs, &a.verb)
                    && has(groups, &a.group)
                    && (has(res, res_name) || has(res, top))
                    && match &a.ns {
                        None => *cluster,
                        Some(n) => has(nss, n),
                    }
            }),
        What::NonResource(verb, path) => r.non_resources.iter().any(|(verbs, urls)| {
            has(verbs, verb)
                && urls.iter().any(|p| {
                    p == "*"
                        || p == path
                        || p.strip_suffix('*').is_some_and(|pre| path.starts_with(pre))
                })
        }),
    }
}

// ------------------------------------------------------------------ 排队

struct Ticket {
    id: u64,
    seats: usize,
}

#[derive(Default)]
struct LevelState {
    m: Mutex<Inner>,
    cv: Condvar,
}

#[derive(Default)]
struct Inner {
    limit: usize,
    executing: usize,
    executing_reqs: usize,
    queues: Vec<VecDeque<Ticket>>,
    /// 每个队列的虚拟开始时间（派出去的座位数）
    vstart: Vec<f64>,
    /// 每个队列正在执行的座位
    qexec: Vec<usize>,
    /// 已经派出去、还没被领走的票（id → 队列）
    dispatched_ids: HashMap<u64, usize>,
    next_id: u64,
    dispatched: u64,
    rejected: u64,
    timed_out: u64,
}

static STATES: std::sync::LazyLock<Mutex<HashMap<String, Arc<LevelState>>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

/// 有座位就按公平排队派出去
fn dispatch(i: &mut Inner) {
    loop {
        let best = (0..i.queues.len())
            .filter(|q| !i.queues[*q].is_empty())
            .min_by(|a, b| i.vstart[*a].total_cmp(&i.vstart[*b]));
        let Some(q) = best else {
            return;
        };
        let seats = i.queues[q].front().map(|t| t.seats).unwrap_or(1);
        if i.executing + seats > i.limit {
            return;
        }
        let t = i.queues[q].pop_front().expect("non-empty");
        i.executing += seats;
        i.executing_reqs += 1;
        i.qexec[q] += seats;
        i.vstart[q] += seats as f64;
        i.dispatched += 1;
        i.dispatched_ids.insert(t.id, q);
    }
}

/// 洗牌分片：按流的哈希从 `n` 个队列里发 `hand` 张
fn deal(hash: u64, n: usize, hand: usize) -> Vec<usize> {
    let mut deck: Vec<usize> = (0..n).collect();
    let mut h = hash;
    let hand = hand.min(n);
    for i in 0..hand {
        let left = (n - i) as u64;
        let j = i + (h % left) as usize;
        h /= left;
        deck.swap(i, j);
    }
    deck.truncate(hand);
    deck
}

/// 放开座位
pub struct Seat {
    level: Option<(Arc<LevelState>, usize, usize)>,
}

impl Seat {
    /// watch：开头发完以后放开
    pub fn release(&mut self) {
        if let Some((ls, q, seats)) = self.level.take() {
            let mut i = ls.m.lock().unwrap();
            i.executing = i.executing.saturating_sub(seats);
            i.executing_reqs = i.executing_reqs.saturating_sub(1);
            if let Some(x) = i.qexec.get_mut(q) {
                *x = x.saturating_sub(seats);
            }
            dispatch(&mut i);
            ls.cv.notify_all();
        }
    }
}

impl Drop for Seat {
    fn drop(&mut self) {
        self.release();
    }
}

thread_local! {
    static HEADERS: std::cell::RefCell<Vec<(String, String)>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// 这次请求的回答要带的请求头（`api::write_resp` 取走）
pub fn take_headers() -> Vec<(String, String)> {
    HEADERS.with(|h| std::mem::take(&mut *h.borrow_mut()))
}

fn too_many() -> Resp {
    HEADERS.with(|h| h.borrow_mut().push(("Retry-After".into(), "1".into())));
    Resp::json(
        429,
        Obj::new()
            .s("kind", "Status")
            .s("apiVersion", "v1")
            .raw("metadata", "{}")
            .s("status", "Failure")
            .s("message", "Too many requests, please try again later.")
            .s("reason", "TooManyRequests")
            .raw("details", r#"{"retryAfterSeconds":1}"#)
            .n("code", 429)
            .finish(),
    )
}

/// list 请求占几个座位：按变更日志里这类资源的对象数，每 100 个一个，最多 10 个
fn seats_of(req: &Req, w: &What) -> usize {
    let What::Resource(a) = w else {
        return 1;
    };
    if a.verb != "list" {
        return 1;
    }
    let segs: Vec<&str> = req.path.trim_matches('/').split('/').collect();
    let key = match segs.as_slice() {
        ["api", v, ..] => format!("{v}/{}", a.resource),
        ["apis", g, v, ..] => {
            let k = format!("{g}/{v}/{}", a.resource);
            if crate::rv::count(&k).is_some() {
                k
            } else {
                format!("cr:{}.{g}/{v}", a.resource)
            }
        }
        _ => return 1,
    };
    let n = crate::rv::count(&key).unwrap_or(0);
    n.div_ceil(100).clamp(1, 10)
}

/// 认证之后、处理之前：分类，按级别排队。拿到座位返回 Ok（丢掉时放开），被拒绝返回 429 的回答。
pub fn admit(req: &Req, user: &User, w: &What) -> Result<Seat, Resp> {
    let cfg = CONFIG.read().unwrap().clone();
    let Some(cfg) = cfg else {
        return Ok(Seat { level: None });
    };
    let Some(sc) = cfg
        .schemas
        .iter()
        .find(|s| s.rules.iter().any(|r| rule_ok(r, user, w)))
    else {
        return Ok(Seat { level: None });
    };
    let Some(lv) = cfg.levels.get(&sc.level) else {
        return Ok(Seat { level: None });
    };
    HEADERS.with(|h| {
        let mut h = h.borrow_mut();
        h.push(("X-Kubernetes-PF-FlowSchema-UID".into(), sc.uid.clone()));
        h.push(("X-Kubernetes-PF-PriorityLevel-UID".into(), lv.uid.clone()));
    });
    if lv.exempt {
        return Ok(Seat { level: None });
    }
    let Some(ls) = STATES.lock().unwrap().get(&lv.name).cloned() else {
        return Ok(Seat { level: None });
    };
    let flow = match (sc.distinguisher.as_str(), w) {
        ("ByUser", _) => user.name.clone(),
        ("ByNamespace", What::Resource(a)) => a.ns.clone().unwrap_or_default(),
        _ => String::new(),
    };
    let hash = json::fnv(&format!("{}\u{0}{flow}", sc.name));
    let mut i = ls.m.lock().unwrap();
    let seats = seats_of(req, w).min(i.limit.max(1));
    if i.queues.is_empty() {
        i.queues = (0..lv.queues).map(|_| VecDeque::new()).collect();
        i.vstart = vec![0.0; lv.queues];
        i.qexec = vec![0; lv.queues];
    }
    // 有座位、也没人排队：直接执行（算在流的第一张牌的队列上）
    let hand = deal(hash, i.queues.len(), lv.hand);
    let nobody_waiting = i.queues.iter().all(VecDeque::is_empty);
    if nobody_waiting && i.executing + seats <= i.limit {
        let q = hand[0];
        i.executing += seats;
        i.executing_reqs += 1;
        i.qexec[q] += seats;
        i.vstart[q] += seats as f64;
        i.dispatched += 1;
        return Ok(Seat {
            level: Some((ls.clone(), q, seats)),
        });
    }
    if lv.reject {
        i.rejected += 1;
        return Err(too_many());
    }
    // 手里排队和执行的座位最少的队列
    let q = *hand
        .iter()
        .min_by_key(|q| i.queues[**q].iter().map(|t| t.seats).sum::<usize>() + i.qexec[**q])
        .expect("hand");
    if i.queues[q].len() >= lv.qlimit {
        i.rejected += 1;
        return Err(too_many());
    }
    // 空队列重新加入：不留积蓄
    if i.queues[q].is_empty() {
        let min_active = (0..i.queues.len())
            .filter(|x| !i.queues[*x].is_empty() || i.qexec[*x] > 0)
            .map(|x| i.vstart[x])
            .fold(f64::INFINITY, f64::min);
        if min_active.is_finite() && i.vstart[q] < min_active {
            i.vstart[q] = min_active;
        }
    }
    i.next_id += 1;
    let id = i.next_id;
    i.queues[q].push_back(Ticket { id, seats });
    dispatch(&mut i);
    let deadline = Instant::now() + QUEUE_WAIT;
    loop {
        if let Some(q) = i.dispatched_ids.remove(&id) {
            return Ok(Seat {
                level: Some((ls.clone(), q, seats)),
            });
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            for qu in i.queues.iter_mut() {
                qu.retain(|t| t.id != id);
            }
            i.timed_out += 1;
            return Err(too_many());
        }
        i = ls.cv.wait_timeout(i, left).unwrap().0;
    }
}

/// `/debug/api_priority_and_fairness/dump_priority_levels`
pub fn dump() -> String {
    let cfg = CONFIG.read().unwrap().clone().unwrap_or_default();
    let states = STATES.lock().unwrap();
    let mut names: Vec<&String> = cfg.levels.keys().collect();
    names.sort();
    let mut out = String::from(
        "PriorityLevelName, ActiveQueues, IsIdle, IsQuiescing, WaitingRequests, ExecutingRequests, DispatchedRequests, RejectedRequests, TimedoutRequests, CancelledRequests\n",
    );
    for n in names {
        let lv = &cfg.levels[n];
        if lv.exempt {
            out.push_str(&format!("{n:<20}, 0, true, false, 0, 0, 0, 0, 0, 0\n"));
            continue;
        }
        let Some(ls) = states.get(n) else { continue };
        let i = ls.m.lock().unwrap();
        let active = i.queues.iter().filter(|q| !q.is_empty()).count();
        let waiting: usize = i.queues.iter().map(VecDeque::len).sum();
        out.push_str(&format!(
            "{n:<20}, {active}, {}, false, {waiting}, {}, {}, {}, {}, 0\n",
            waiting == 0 && i.executing_reqs == 0,
            i.executing_reqs,
            i.dispatched,
            i.rejected,
            i.timed_out
        ));
    }
    out
}

// ------------------------------------------------------------------ 对象本身的校验

/// FlowSchema / PriorityLevelConfiguration 写入前（`extres::check` 调）：默认值和必填字段
pub fn check(crd: &str, j: &mut Json) -> Result<(), Vec<String>> {
    let mut errs = Vec::new();
    let spec = j.get("spec").cloned().unwrap_or(Json::Null);
    if crd == FS {
        if spec
            .at(&["priorityLevelConfiguration", "name"])
            .and_then(Json::str)
            .is_none_or(str::is_empty)
        {
            errs.push("spec.priorityLevelConfiguration.name: Required value: must reference a priority level".into());
        }
        if let Some(p) = spec.get("matchingPrecedence").and_then(Json::u64) {
            if !(1..=10000).contains(&p) {
                errs.push(format!("spec.matchingPrecedence: Invalid value: {p}: must be between 1 and 10000, inclusive"));
            }
        }
        if let Some(d) = spec
            .at(&["distinguisherMethod", "type"])
            .and_then(Json::str)
        {
            if !matches!(d, "ByUser" | "ByNamespace") {
                errs.push(format!("spec.distinguisherMethod.type: Unsupported value: {d:?}: supported values: \"ByNamespace\", \"ByUser\""));
            }
        }
        for (i, r) in spec
            .get("rules")
            .and_then(Json::arr)
            .unwrap_or_default()
            .iter()
            .enumerate()
        {
            let subs = r.get("subjects").and_then(Json::arr).unwrap_or_default();
            if subs.is_empty() {
                errs.push(format!("spec.rules[{i}].subjects: Required value: subjects must contain at least one value"));
            }
            for (k, s) in subs.iter().enumerate() {
                let kind = s.get("kind").and_then(Json::str).unwrap_or("");
                if !matches!(kind, "User" | "Group" | "ServiceAccount") {
                    errs.push(format!("spec.rules[{i}].subjects[{k}].kind: Unsupported value: {kind:?}: supported values: \"Group\", \"ServiceAccount\", \"User\""));
                }
            }
            if r.get("resourceRules").is_none() && r.get("nonResourceRules").is_none() {
                errs.push(format!("spec.rules[{i}]: Required value: at least one of resourceRules and nonResourceRules has to be non-empty"));
            }
        }
        if j.at(&["spec", "matchingPrecedence"]).is_none() {
            if let Some(s) = j.get_mut("spec") {
                s.set("matchingPrecedence", Json::Num(1000.0));
            }
        }
    } else {
        let ty = spec.get("type").and_then(Json::str).unwrap_or("");
        match ty {
            "Exempt" => {}
            "Limited" => {
                let l = spec.get("limited").cloned().unwrap_or(Json::Null);
                let lr = l.get("limitResponse").cloned().unwrap_or(Json::Null);
                match lr.get("type").and_then(Json::str).unwrap_or("Reject") {
                    "Reject" => {}
                    "Queue" => {
                        let q = lr.get("queuing").cloned().unwrap_or(Json::Null);
                        let n = |k: &str, d: u64| q.get(k).and_then(Json::u64).unwrap_or(d);
                        let (queues, hand) = (n("queues", 64), n("handSize", 8));
                        if queues == 0 || queues > 512 {
                            errs.push(format!("spec.limited.limitResponse.queuing.queues: Invalid value: {queues}: must be between 1 and 512, inclusive"));
                        }
                        if hand == 0 || hand > queues {
                            errs.push(format!("spec.limited.limitResponse.queuing.handSize: Invalid value: {hand}: should not be greater than queues ({queues})"));
                        }
                    }
                    o => errs.push(format!("spec.limited.limitResponse.type: Unsupported value: {o:?}: supported values: \"Queue\", \"Reject\"")),
                }
                for (k, max) in [
                    ("lendablePercent", 100),
                    ("borrowingLimitPercent", u64::MAX),
                ] {
                    if let Some(v) = l.get(k).and_then(Json::f64) {
                        if v < 0.0 || v > max as f64 {
                            errs.push(format!("spec.limited.{k}: Invalid value: {v}: must be between 0 and 100, inclusive"));
                        }
                    }
                }
            }
            o => errs.push(format!(
                "spec.type: Unsupported value: {o:?}: supported values: \"Exempt\", \"Limited\""
            )),
        }
    }
    errs.is_empty().then_some(()).ok_or(errs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dealing_and_fair_dispatch() {
        let h = deal(12345, 8, 3);
        assert_eq!(h.len(), 3);
        let mut d = h.clone();
        d.sort();
        d.dedup();
        assert_eq!(d.len(), 3);
        // 同一个流总是同一手牌
        assert_eq!(deal(12345, 8, 3), h);
        // 两个队列都有人排：先派虚拟开始时间小的
        let mut i = Inner {
            limit: 1,
            queues: vec![VecDeque::new(), VecDeque::new()],
            vstart: vec![5.0, 1.0],
            qexec: vec![0, 0],
            ..Default::default()
        };
        i.queues[0].push_back(Ticket { id: 1, seats: 1 });
        i.queues[1].push_back(Ticket { id: 2, seats: 1 });
        dispatch(&mut i);
        assert!(i.dispatched_ids.contains_key(&2) && !i.dispatched_ids.contains_key(&1));
        // 座位满了：不再派
        dispatch(&mut i);
        assert_eq!(i.dispatched_ids.len(), 1);
    }

    #[test]
    fn subjects_and_rules() {
        let u = User {
            name: "system:serviceaccount:ns1:bot".into(),
            groups: vec!["system:serviceaccounts".into()],
        };
        let r = Rule {
            subjects: vec![Subject {
                kind: "ServiceAccount".into(),
                name: "*".into(),
                ns: "ns1".into(),
            }],
            resources: vec![(
                vec!["list".into()],
                vec!["".into()],
                vec!["pods".into()],
                false,
                vec!["*".into()],
            )],
            non_resources: vec![(vec!["get".into()], vec!["/healthz/*".into()])],
        };
        let a = Attr {
            verb: "list".into(),
            group: String::new(),
            resource: "pods".into(),
            ns: Some("x".into()),
            name: None,
        };
        assert!(rule_ok(&r, &u, &What::Resource(&a)));
        let cluster = Attr { ns: None, ..a };
        assert!(!rule_ok(&r, &u, &What::Resource(&cluster)));
        assert!(rule_ok(&r, &u, &What::NonResource("get", "/healthz/etcd")));
        assert!(!rule_ok(&r, &u, &What::NonResource("get", "/metrics")));
        let mut j = Json::parse(r#"{"spec":{"type":"Limited","limited":{"limitResponse":{"type":"Queue","queuing":{"queues":2,"handSize":4}}}}}"#).unwrap();
        assert!(check(PL, &mut j).unwrap_err()[0].contains("handSize"));
    }
}
