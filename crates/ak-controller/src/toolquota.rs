//! 工具调用的配额：跨 Pod（整个命名空间）、按时间窗。
//!
//! `spec.agent.budgets` 是一个 Pod 一次运行里的上限，在节点上数；这里是控制面上数的配额，命名空间的
//! `ak-tools` ConfigMap（和 `ak-system/ak-tools`，两边的都要满足）：
//!
//! ```yaml
//! budgets: namespace/hourly/http=100, namespace/daily/*=5000, pod/rolling-12h/ask=20
//! ```
//!
//! 每条是 `范围/窗口/工具=上限`：范围 `namespace`（命名空间里所有 Pod 加起来）或 `pod`（同一个 Pod，跨运行、
//! 重新调度也接着算）；窗口 `total`、`hourly`（最近一小时）、`daily` / `monthly`（UTC 的自然日、月）、
//! `rolling-Nh` / `rolling-Nd`、`billing`（账单周期，按这个 ConfigMap 的 `billingCycleDay`）；工具是 AgentScript
//! 的工具词（`http`、`ask`、`kv!`…）或 `*`（全部）。
//!
//! 命名空间有配额时，RUN 带 `quota=工具,…`，节点在这些工具每次调用之前（本地的 `spec.agent.budgets` 之后）
//! 发 `QUOTA task= tool=`，控制面在状态锁里查、记账（计数进 `model_usage` 的账本，键是
//! `tools/<ns>/<工具>`、`tools/<ns>/<pod>/<工具>`，所以随状态持久化、随高可用复制，akd 重启也接着算），
//! 提交以后回答。用完了的调用失败（`tool quota exhausted: …`，能 `try` 接住），记一条 `toolquota` 审计和
//! 事件。`GET /toolquotas/<ns>` 列出每条配额用了多少、还剩多少、什么时候腾出来（`akctl toolquotas`）。
//!
//! **预支**：节点问的时候带 `want=1`，还剩得多时一次批给它几次（`ok N 时刻`：管着这个工具的每条配额里
//! 剩下的最少的那个的四分之一，最多 [`GRANT_MAX`] 次，剩得少时是 1 次），批的次数马上记进账本；节点接下来的
//! N - 1 次调用在本地扣，不再来回。任务跑完（或者服务型 Pod 的一次请求完了）时节点把没用完的还回来
//! （`QUOTA op=return n= at=`，记在批的那个时刻的窗口里，窗口已经过去的部分不再减）。节点在中途掉了时
//! 没用完的就算用掉了（只会少用、不会超）。剩下的少于四次时一次一问，和以前一样准。
use crate::hstore::{self, Ledger, Usage};
use crate::json::{self, Obj};
use crate::modelcfg::Period;
use crate::state::{unix_now, State};
use ak_proto::{Line, Msg};

pub const CONFIGMAP: &str = "ak-tools";

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Scope {
    Namespace,
    Pod,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Quota {
    pub scope: Scope,
    pub period: Period,
    pub tool: String,
    pub limit: u64,
}

/// `范围/窗口/工具=上限`，逗号、分号或换行分开
pub fn parse(v: &str) -> Result<Vec<Quota>, String> {
    let mut out = Vec::new();
    for item in v
        .split([',', ';', '\n'])
        .map(str::trim)
        .filter(|x| !x.is_empty())
    {
        let bad = || {
            format!("bad tool quota {item:?} (want scope/period/tool=limit, e.g. namespace/hourly/http=100)")
        };
        let (spec, lim) = item.rsplit_once('=').ok_or_else(bad)?;
        let parts: Vec<&str> = spec.trim().splitn(3, '/').map(str::trim).collect();
        let [sc, pe, tool] = parts.as_slice() else {
            return Err(bad());
        };
        let scope = match *sc {
            "namespace" | "ns" => Scope::Namespace,
            "pod" => Scope::Pod,
            _ => return Err(bad()),
        };
        let period = match *pe {
            "hourly" | "hour" => Period::Rolling(1),
            p => crate::modelcfg::parse_period(p).ok_or_else(bad)?,
        };
        if *tool != "*" && ak_vm::Tool::from_word(tool).is_none() {
            return Err(format!("tool quota {item:?}: unknown tool {tool:?}"));
        }
        let limit = lim.trim().parse::<u64>().map_err(|_| bad())?;
        out.push(Quota {
            scope,
            period,
            tool: tool.to_string(),
            limit,
        });
    }
    Ok(out)
}

/// 这个命名空间生效的配额（自己的加上 `ak-system` 的）和账单周期的起始日。配置写错了时返回错误
pub fn quotas(s: &State, ns: &str) -> Result<(Vec<Quota>, u32), String> {
    let mut all = Vec::new();
    let mut day = 1;
    for n in [ns, crate::modelcfg::SYSTEM_NS] {
        if let Some(cm) = s.configmaps.get(&(n.to_string(), CONFIGMAP.to_string())) {
            for (k, v) in &cm.data {
                match k.as_str() {
                    "budgets" => all.extend(parse(v).map_err(|e| format!("{n}/{CONFIGMAP}: {e}"))?),
                    "billingCycleDay" if n == ns => {
                        day = v.trim().parse::<u32>().unwrap_or(1).clamp(1, 28);
                    }
                    _ => {}
                }
            }
        }
        if ns == crate::modelcfg::SYSTEM_NS {
            break;
        }
    }
    Ok((all, day))
}

/// 一次最多预支几次
pub const GRANT_MAX: u64 = 16;

fn key(q: &Quota, ns: &str, pod: &str, tool: &str) -> String {
    match q.scope {
        Scope::Namespace => format!("tools/{ns}/{tool}"),
        Scope::Pod => format!("tools/{ns}/{pod}/{tool}"),
    }
}

/// RUN 的 `quota=`：节点要先问控制面的工具
pub fn run_fields(s: &State, t: &crate::state::Task, line: Line) -> Line {
    let Ok((q, _)) = quotas(s, &t.meta.namespace) else {
        // 配置坏了：每次调用都问，问的时候报错
        return line.text("quota", "*");
    };
    if q.is_empty() {
        return line;
    }
    let mut tools: Vec<&str> = q.iter().map(|x| x.tool.as_str()).collect();
    tools.sort_unstable();
    tools.dedup();
    line.text("quota", &tools.join(","))
}

/// 一次调用之前：查所有管着这个工具的配额，都还有就记一次。返回拒绝的理由
pub fn take(s: &mut State, ns: &str, pod: &str, tool: &str) -> Result<(), String> {
    take_n(s, ns, pod, tool, false).map(|_| ())
}

/// 同 [`take`]；`grant` 时按剩下的多少一次批几次（见模块文档的“预支”），返回批了几次
pub fn take_n(s: &mut State, ns: &str, pod: &str, tool: &str, grant: bool) -> Result<u64, String> {
    let (qs, day) = quotas(s, ns)?;
    let now = unix_now();
    let mine: Vec<&Quota> = qs
        .iter()
        .filter(|q| q.tool == tool || q.tool == "*")
        .collect();
    // 管着它的配额里剩下的最少的
    let mut least = u64::MAX;
    for q in &mine {
        let k = key(q, ns, pod, &q.tool);
        let l = s.model_usage.get(&k).cloned().unwrap_or_default();
        let (u, reset, word) = hstore::window_usage(&l, q.period, now, day);
        least = least.min(q.limit.saturating_sub(u.calls));
        if u.calls >= q.limit {
            let who = match q.scope {
                Scope::Namespace => format!("namespace {ns}"),
                Scope::Pod => format!("pod {ns}/{pod}"),
            };
            let what = if q.tool == "*" {
                "tool".to_string()
            } else {
                q.tool.clone()
            };
            let verb = if matches!(q.period, Period::Rolling(_)) {
                "starts to free up at"
            } else {
                "resets at"
            };
            let when = reset
                .map(|t| format!(" ({verb} {})", crate::k8s::rfc3339(t)))
                .unwrap_or_default();
            return Err(format!(
                "tool quota exhausted: {who} has made {} of its {} {word}{what} calls{when}",
                u.calls, q.limit
            ));
        }
    }
    let n = if grant && !mine.is_empty() {
        (least / 4).clamp(1, GRANT_MAX)
    } else {
        1
    };
    // 每条配额记一次（同一个账本只记一次：namespace/daily/http 和 namespace/hourly/http 是一个账本）
    for k in ledger_keys(&mine, ns, pod) {
        s.model_usage.entry(k).or_insert_with(Ledger::default).add(
            &Usage {
                calls: n,
                ..Usage::default()
            },
            now,
        );
    }
    Ok(n)
}

fn ledger_keys(mine: &[&Quota], ns: &str, pod: &str) -> Vec<String> {
    let mut keys: Vec<String> = mine.iter().map(|q| key(q, ns, pod, &q.tool)).collect();
    keys.sort();
    keys.dedup();
    keys
}

/// 预支了没用完的还回来：`at` 时刻批的 `n` 次（从那时的日、月和那个小时里减；窗口过去了的不减）
pub fn give_back(s: &mut State, ns: &str, pod: &str, tool: &str, n: u64, at: u64) {
    let Ok((qs, _)) = quotas(s, ns) else { return };
    let mine: Vec<&Quota> = qs
        .iter()
        .filter(|q| q.tool == tool || q.tool == "*")
        .collect();
    let n = n.min(GRANT_MAX);
    for k in ledger_keys(&mine, ns, pod) {
        let Some(l) = s.model_usage.get_mut(&k) else {
            continue;
        };
        l.total.calls = l.total.calls.saturating_sub(n);
        if l.day == at / 86400 {
            l.daily.calls = l.daily.calls.saturating_sub(n);
        }
        if l.month == hstore::month_of(at / 86400) {
            l.monthly.calls = l.monthly.calls.saturating_sub(n);
        }
        if let Some(h) = l.hours.get_mut(&(at / 3600)) {
            h.calls = h.calls.saturating_sub(n);
        }
    }
}

/// 节点发来的 `QUOTA task= tool=`
pub fn on_request(s: &mut State, node: &str, m: &Msg) {
    let Some(task) = m.get_u64("task") else {
        return;
    };
    let tool = m.get("tool").unwrap_or("?").to_string();
    // 预支了没用完的还回来（不回答）
    if m.get("op") == Some("return") {
        if let Some(t) = s.tasks.get(&task) {
            let (ns, pod) = (t.meta.namespace.clone(), t.meta.name.clone());
            let (n, at) = (m.get_u64("n").unwrap_or(0), m.get_u64("at").unwrap_or(0));
            give_back(s, &ns, &pod, &tool, n, at);
        }
        return;
    }
    let l = Line::new("ANSWER").num("task", task);
    let Some(t) = s
        .tasks
        .get(&task)
        .filter(|t| t.node.as_deref() == Some(node))
    else {
        if let Some(n) = s.nodes.get(node) {
            n.send(l.text("error", "task is not running on this node").finish());
        }
        return;
    };
    let (ns, pod) = (t.meta.namespace.clone(), t.meta.name.clone());
    // 节点能预支（want=1）时一次批几次：`ok N 时刻`；老节点一次一问（`ok`）
    let want = m.get("want") == Some("1");
    match take_n(s, &ns, &pod, &tool, want) {
        Ok(n) if want => s.send_after_commit(
            node,
            l.text("text", &format!("ok {n} {}", unix_now())).finish(),
        ),
        Ok(_) => s.send_after_commit(node, l.text("text", "ok").finish()),
        Err(e) => {
            let obj = s.tasks.get(&task).map(crate::state::ObjRef::pod);
            s.event_for(obj, node, "governance", "toolquota.exhausted", &e);
            crate::governance::audit(
                s,
                "toolquota",
                "",
                0,
                &format!("{ns}/{pod}"),
                node,
                &tool,
                &e,
            );
            if let Some(n) = s.nodes.get(node) {
                n.send(l.text("error", &e).finish());
            }
        }
    }
}

/// `GET /toolquotas/<ns>`
pub fn view(s: &State, ns: &str, pod: Option<&str>, text: bool) -> Result<String, String> {
    let (qs, day) = quotas(s, ns)?;
    let now = unix_now();
    let mut rows = Vec::new();
    let mut o = format!(
        "{:<10} {:<12} {:<8} {:>8} {:>8} {:>9}  {}\n",
        "SCOPE", "PERIOD", "TOOL", "LIMIT", "USED", "REMAINING", "RESETS"
    );
    for q in &qs {
        if q.scope == Scope::Pod && pod.is_none() {
            continue;
        }
        let k = key(q, ns, pod.unwrap_or(""), &q.tool);
        let l = s.model_usage.get(&k).cloned().unwrap_or_default();
        let (u, reset, _) = hstore::window_usage(&l, q.period, now, day);
        let scope = match q.scope {
            Scope::Namespace => "namespace",
            Scope::Pod => "pod",
        };
        let reset_s = reset.map(crate::k8s::rfc3339).unwrap_or_default();
        o.push_str(&format!(
            "{:<10} {:<12} {:<8} {:>8} {:>8} {:>9}  {}\n",
            scope,
            q.period.label(),
            q.tool,
            q.limit,
            u.calls,
            q.limit.saturating_sub(u.calls),
            if reset_s.is_empty() { "-" } else { &reset_s }
        ));
        let mut r = Obj::new()
            .s("scope", scope)
            .s("period", &q.period.label())
            .s("tool", &q.tool)
            .s("key", &k)
            .n("limit", q.limit)
            .n("used", u.calls)
            .n("remaining", q.limit.saturating_sub(u.calls))
            .b("exhausted", u.calls >= q.limit);
        if !reset_s.is_empty() {
            r = r.s("resetsAt", &reset_s);
        }
        rows.push(r.finish());
    }
    if text {
        return Ok(o);
    }
    Ok(Obj::new()
        .s("namespace", ns)
        .opt_s("pod", pod)
        .raw("quotas", &json::arr(rows))
        .finish())
}

/// RBAC：`GET /toolquotas/<ns>[/<pod>]` 按 `ak.agent` 组的 `usage`
pub fn attr(
    req: &crate::api::Req,
    segs: &[&str],
) -> Option<(&'static str, Option<String>, &'static str)> {
    if segs.first() != Some(&"toolquotas") {
        return None;
    }
    let verb = if req.method == "GET" {
        "get"
    } else {
        "unknown"
    };
    Some(("usage", segs.get(1).map(|x| x.to_string()), verb))
}

pub fn route(req: &crate::api::Req, st: &crate::Shared, text: bool) -> Option<crate::api::Resp> {
    let segs: Vec<&str> = req
        .path
        .trim_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    use crate::api::Resp;
    match (req.method.as_str(), segs.as_slice()) {
        ("GET", ["toolquotas", ns, rest @ ..]) if rest.len() <= 1 => {
            let s = st.lock().unwrap();
            Some(match view(&s, ns, rest.first().copied(), text) {
                Ok(b) if text => Resp::text(b),
                Ok(b) => Resp::json(200, b),
                Err(e) => Resp::err(400, &e),
            })
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotas_count_across_pods_and_windows() {
        let q = parse("namespace/hourly/http=2, pod/daily/*=3, ns/rolling-2h/kv!=9").unwrap();
        assert_eq!(q[0].period, Period::Rolling(1));
        assert_eq!(q[1].tool, "*");
        assert!(parse("namespace/hourly/nosuch=1").is_err());
        assert!(parse("team/hourly/http=1").is_err());
        let mut s = State::default();
        s.configmaps.insert(
            ("t".into(), CONFIGMAP.into()),
            crate::k8s::ConfigMap {
                meta: Default::default(),
                data: vec![(
                    "budgets".into(),
                    "namespace/hourly/http=2, pod/daily/*=3".into(),
                )],
                created: 0,
            },
        );
        // 两个 Pod 合用命名空间的两次 http
        take(&mut s, "t", "a", "http").unwrap();
        take(&mut s, "t", "b", "http").unwrap();
        let e = take(&mut s, "t", "a", "http").unwrap_err();
        assert!(
            e.contains(
                "namespace t has made 2 of its 2 rolling-1h http calls (starts to free up at "
            ),
            "{e}"
        );
        // 一个 Pod 一天三次工具调用（不管哪个工具）
        take(&mut s, "t", "a", "kv@").unwrap();
        take(&mut s, "t", "a", "kv@").unwrap();
        let e = take(&mut s, "t", "a", "kv@").unwrap_err();
        assert!(
            e.contains("pod t/a has made 3 of its 3 daily tool calls (resets at "),
            "{e}"
        );
        assert!(take(&mut s, "t", "b", "kv@").is_ok());
        let v = view(&s, "t", Some("a"), false).unwrap();
        assert!(v.contains(r#""exhausted":true"#), "{v}");
        // 没有配额的命名空间不受影响
        assert!(take(&mut s, "other", "a", "http").is_ok());
        let _ = crate::json::Json::parse(&v).unwrap();
    }

    #[test]
    fn grants_are_taken_up_front_and_given_back() {
        let mut s = State::default();
        s.configmaps.insert(
            ("t".into(), CONFIGMAP.into()),
            crate::k8s::ConfigMap {
                meta: Default::default(),
                data: vec![(
                    "budgets".into(),
                    "namespace/hourly/http=100, pod/daily/*=30".into(),
                )],
                created: 0,
            },
        );
        let used = |s: &State, k: &str| s.model_usage.get(k).map(|l| l.total.calls).unwrap_or(0);
        // 剩下的最少的是 pod 的 30 次：批 30 / 4 = 7 次，两个账本都记 7
        assert_eq!(take_n(&mut s, "t", "a", "http", true).unwrap(), 7);
        assert_eq!(used(&s, "tools/t/http"), 7);
        assert_eq!(used(&s, "tools/t/a/*"), 7);
        // 用了 2 次，还回来 5 次
        give_back(&mut s, "t", "a", "http", 5, unix_now());
        assert_eq!(used(&s, "tools/t/http"), 2);
        let h = &s.model_usage["tools/t/a/*"];
        assert_eq!(
            (
                h.daily.calls,
                h.hours.values().map(|u| u.calls).sum::<u64>()
            ),
            (2, 2)
        );
        // 剩得少时一次一次批
        for _ in 0..6 {
            take_n(&mut s, "t", "a", "kv@", true).unwrap();
        }
        let left = 30 - used(&s, "tools/t/a/*");
        assert!(left < 8, "{left}");
        let mut got = 0;
        while let Ok(n) = take_n(&mut s, "t", "a", "kv@", true) {
            assert!(n <= (left / 4).max(1));
            got += n;
        }
        assert_eq!(got, left, "never more than the quota");
        assert_eq!(used(&s, "tools/t/a/*"), 30);
    }
}
