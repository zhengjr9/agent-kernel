//! 模型 harness 持久状态的 API（数据在 `hstore.rs`，执行记录和用量的渲染在 `harness.rs`）。
//!
//! | 方法和路径 | 作用 |
//! |---|---|
//! | `GET /sessions[?namespace=N]` | 所有 chat 会话的概要 |
//! | `GET /sessions/<ns>/<pod>[?conversation=C]` | 一个 Pod 的会话；带 `conversation` 时是那段会话的全部消息 |
//! | `DELETE /sessions/<ns>/<pod>[?conversation=C]` | 删掉一个 Pod 的会话（或其中一段） |
//! | `DELETE /transcripts/<ns>/<pod>` | 删掉一个 Pod 的执行记录 |
//! | `GET /agentruns[?namespace=N]` | 进行中（和刚做完）的 ask / chat / agent 请求，Agent 循环到了第几步 |
//! | `GET /agentruns/<ns>/<pod>` | 一个 Pod 的请求，带循环的消息和这一轮的工具调用 |
//! | `GET /budgets/<ns>[/<pod>]` | 生效的预算、用了多少、还剩多少、什么时候重置 |
//! | `POST /judge/<ns>` | 评测的模型打分：`{"task","rubric","output"}` → `{"score","reason","raw","inputTokens","outputTokens"}` |
//! | `POST /replay/<ns>/<pod>[?trace=&loop=&config=&steps=]` | 决策回放（见 `replay.rs`）：请求体可以是 `{"system","config"}` |
//!
//! RBAC 的 API 组是 `ak.agent`，资源是 `sessions`、`agentruns`，预算按 `usage` 授权，模型打分是 `evaluations`、决策回放是 `replays`
//! 的 `create`，都按路径里的命名空间检查。
use crate::api::{Req, Resp};
use crate::hstore;
use crate::json::{self, Obj};
use crate::model::Role;
use crate::state::State;
use crate::Shared;
use std::fmt::Write as _;

/// RBAC 属性：(资源, 命名空间, 动词)
pub fn attr(req: &Req, segs: &[&str]) -> Option<(&'static str, Option<String>, &'static str)> {
    let resource = match segs.first() {
        Some(&"sessions") => "sessions",
        Some(&"agentruns") => "agentruns",
        Some(&"budgets") => "usage",
        Some(&"judge") => "evaluations",
        Some(&"replay") => "replays",
        _ => return None,
    };
    let ns = segs
        .get(1)
        .map(|x| x.to_string())
        .or_else(|| req.query.get("namespace").cloned());
    let verb = match (req.method.as_str(), segs.len()) {
        ("GET", 1) => "list",
        ("GET", _) => "get",
        ("DELETE", _) => "delete",
        ("POST", _) if resource == "evaluations" || resource == "replays" => "create",
        _ => "unknown",
    };
    Some((resource, ns, verb))
}

fn session_summary(k: &hstore::SessionKey, x: &hstore::Session) -> String {
    Obj::new()
        .s("namespace", &k.0)
        .s("pod", &k.1)
        .s("conversation", &k.2)
        .n("messages", x.messages.len())
        .n("turns", x.turns)
        .b("summarized", x.summary.is_some())
        .b("systemPrompt", x.system.is_some())
        .n("bytes", x.messages.iter().map(|m| m.size()).sum::<usize>())
        .n("created", x.created)
        .n("used", x.used)
        .finish()
}

fn sessions_text<'a>(
    items: impl Iterator<Item = (&'a hstore::SessionKey, &'a hstore::Session)>,
) -> String {
    let mut o = format!(
        "{:<16} {:<32} {:<24} {:>5} {:>6} {}\n",
        "NAMESPACE", "POD", "CONVERSATION", "MSGS", "TURNS", "LAST USED"
    );
    for (k, x) in items {
        let _ = writeln!(
            o,
            "{:<16} {:<32} {:<24} {:>5} {:>6} {}",
            k.0,
            k.1,
            k.2,
            x.messages.len(),
            x.turns,
            crate::k8s::rfc3339(x.used)
        );
    }
    o
}

fn run_status(r: &hstore::Run) -> &'static str {
    match &r.done {
        None => "running",
        Some((true, _)) => "done",
        Some((false, _)) => "failed",
    }
}

fn run_summary(r: &hstore::Run) -> String {
    let (step, calls, open) = r
        .agent
        .as_ref()
        .map(|l| {
            (
                l.step,
                l.calls.len(),
                l.calls.iter().filter(|c| c.result.is_none()).count(),
            )
        })
        .unwrap_or((0, 0, 0));
    Obj::new()
        .n("task", r.task)
        .s("namespace", &r.ns)
        .s("pod", &r.pod)
        .s("verb", &r.verb)
        .s("status", run_status(r))
        .s("trace", &r.trace)
        .s("node", &r.node)
        .n("step", step)
        .n("toolCalls", calls)
        .n("openToolCalls", open)
        .n("resumed", r.resumed)
        .n("started", r.started)
        .n("updated", r.updated)
        .finish()
}

fn runs_text<'a>(items: impl Iterator<Item = &'a hstore::Run>) -> String {
    let mut o = format!(
        "{:<16} {:<32} {:<6} {:<8} {:>4} {:>5} {:>7} {}\n",
        "NAMESPACE", "POD", "VERB", "STATUS", "STEP", "OPEN", "RESUMED", "TRACE"
    );
    for r in items {
        let (step, open) = r
            .agent
            .as_ref()
            .map(|l| {
                (
                    l.step,
                    l.calls.iter().filter(|c| c.result.is_none()).count(),
                )
            })
            .unwrap_or((0, 0));
        let _ = writeln!(
            o,
            "{:<16} {:<32} {:<6} {:<8} {:>4} {:>5} {:>7} {}",
            r.ns,
            r.pod,
            r.verb.to_lowercase(),
            run_status(r),
            step,
            open,
            r.resumed,
            r.trace
        );
    }
    o
}

fn writable(s: &State) -> Result<(), Resp> {
    if s.is_leader() {
        Ok(())
    } else {
        Err(Resp::err(503, "not the leader"))
    }
}

/// 删掉以后落盘（高可用时等提交），和别的 API 写请求一样
fn committed(st: &Shared, body: String) -> Resp {
    if hstore::durable(st) {
        Resp::json(200, body)
    } else {
        Resp::err(503, "not committed by a majority")
    }
}

pub fn route(req: &Req, st: &Shared, text: bool) -> Option<Resp> {
    let segs: Vec<&str> = req
        .path
        .trim_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    let q = |k: &str| req.query.get(k).map(String::as_str);
    Some(match (req.method.as_str(), segs.as_slice()) {
        ("POST", ["replay", ns, pod]) => {
            let body = crate::json::Json::parse(&req.body).ok();
            let pick = |k: &str| {
                q(k).map(String::from).or_else(|| {
                    body.as_ref()
                        .and_then(|j| j.get(k))
                        .and_then(crate::json::Json::str)
                        .map(String::from)
                })
            };
            let opts = crate::replay::Options {
                trace: pick("trace").filter(|x| !x.is_empty()),
                index: q("loop").and_then(|x| x.parse().ok()),
                config: pick("config").filter(|x| !x.is_empty()),
                system: pick("system").filter(|x| !x.is_empty()),
                steps: q("steps").and_then(|x| x.parse().ok()),
            };
            match crate::replay::replay(st, ns, pod, &opts) {
                Ok(r) if text => Resp::text(r.text()),
                Ok(r) => Resp::json(200, r.json()),
                Err(e) => Resp::err(404, &e),
            }
        }
        ("POST", ["judge", ns]) => {
            let Ok(j) = crate::json::Json::parse(&req.body) else {
                return Some(Resp::err(400, "judge: the body must be a JSON object"));
            };
            let get = |k: &str| {
                j.get(k)
                    .and_then(crate::json::Json::str)
                    .unwrap_or("")
                    .to_string()
            };
            let rubric = get("rubric");
            if rubric.trim().is_empty() {
                return Some(Resp::err(400, "judge: rubric is required"));
            }
            match crate::harness::judge(st, ns, &get("task"), &rubric, &get("output")) {
                Ok((score, reason, raw, i, o)) => Resp::json(
                    200,
                    Obj::new()
                        .raw("score", &crate::json::Json::Num(score).to_string())
                        .s("reason", &reason)
                        .s("raw", &raw)
                        .n("inputTokens", i)
                        .n("outputTokens", o)
                        .finish(),
                ),
                Err(e) => Resp::err(502, &e),
            }
        }
        ("GET", ["sessions"]) => {
            let s = st.lock().unwrap();
            let items = s
                .model_sessions
                .iter()
                .filter(|(k, _)| q("namespace").is_none_or(|n| n == k.0));
            if text {
                Resp::text(sessions_text(items))
            } else {
                Resp::json(200, json::arr(items.map(|(k, x)| session_summary(k, x))))
            }
        }
        ("GET", ["sessions", ns, pod]) => {
            let s = st.lock().unwrap();
            if let Some(conv) = q("conversation") {
                let k = (ns.to_string(), pod.to_string(), conv.to_string());
                let Some(x) = s.model_sessions.get(&k) else {
                    return Some(Resp::err(
                        404,
                        &format!("no conversation {conv:?} for pod {ns}/{pod}"),
                    ));
                };
                if text {
                    let mut o = String::new();
                    if let Some(sys) = &x.system {
                        let _ = writeln!(o, "system: {sys}");
                    }
                    if let Some(sum) = &x.summary {
                        let _ = writeln!(o, "summary: {sum}");
                    }
                    for m in &x.messages {
                        let role = match m.role {
                            Role::User => "user",
                            Role::Assistant => "assistant",
                        };
                        let _ = writeln!(o, "{role}: {}", m.text());
                    }
                    return Some(Resp::text(o));
                }
                return Some(Resp::json(200, hstore::session_json(&k, x)));
            }
            let items: Vec<_> = s
                .model_sessions
                .range((ns.to_string(), pod.to_string(), String::new())..)
                .take_while(|(k, _)| k.0 == *ns && k.1 == *pod)
                .collect();
            if text {
                Resp::text(sessions_text(items.into_iter()))
            } else {
                Resp::json(
                    200,
                    json::arr(items.into_iter().map(|(k, x)| session_summary(k, x))),
                )
            }
        }
        ("DELETE", ["sessions", ns, pod]) => {
            let n = {
                let mut s = st.lock().unwrap();
                if let Err(r) = writable(&s) {
                    return Some(r);
                }
                hstore::delete_sessions(&mut s, ns, pod, q("conversation"))
            };
            if n == 0 {
                return Some(Resp::err(
                    404,
                    &format!("no conversations for pod {ns}/{pod}"),
                ));
            }
            committed(st, Obj::new().n("deleted", n).finish())
        }
        ("DELETE", ["transcripts", ns, pod]) => {
            let n = {
                let mut s = st.lock().unwrap();
                if let Err(r) = writable(&s) {
                    return Some(r);
                }
                hstore::delete_trace(&mut s, ns, pod)
            };
            if n == 0 {
                return Some(Resp::err(404, &format!("no transcript for pod {ns}/{pod}")));
            }
            committed(st, Obj::new().n("deleted", n).finish())
        }
        ("GET", ["agentruns"]) => {
            let s = st.lock().unwrap();
            let items = s
                .model_runs
                .values()
                .filter(|r| q("namespace").is_none_or(|n| n == r.ns));
            if text {
                Resp::text(runs_text(items))
            } else {
                Resp::json(200, json::arr(items.map(run_summary)))
            }
        }
        ("GET", ["agentruns", ns, pod]) => {
            let s = st.lock().unwrap();
            let items: Vec<_> = s
                .model_runs
                .iter()
                .filter(|(_, r)| r.ns == *ns && r.pod == *pod)
                .collect();
            if items.is_empty() {
                return Some(Resp::err(
                    404,
                    &format!("no requests saved for pod {ns}/{pod}"),
                ));
            }
            if text {
                Resp::text(runs_text(items.into_iter().map(|(_, r)| r)))
            } else {
                Resp::json(
                    200,
                    json::arr(items.into_iter().map(|(k, r)| hstore::run_json(k, r))),
                )
            }
        }
        ("GET", ["budgets", ns, rest @ ..]) if rest.len() <= 1 => {
            let s = st.lock().unwrap();
            let pod = rest.first().copied();
            let cfg = match pod {
                Some(p) => match s.find_pod(ns, p) {
                    Some(id) => crate::modelcfg::resolve(&s, id),
                    None => return Some(Resp::err(404, &format!("pod {ns}/{p} not found"))),
                },
                None => crate::modelcfg::resolve_ns(&s, ns),
            };
            let cfg = match cfg {
                Ok(c) => c,
                Err(e) => return Some(Resp::err(422, &format!("model config: {e}"))),
            };
            let body = hstore::budgets_json(&s, ns, pod, &cfg);
            if !text {
                return Some(Resp::json(200, body));
            }
            let j = json::Json::parse(&body).unwrap_or(json::Json::Null);
            let mut o = format!(
                "{:<10} {:<8} {:<7} {:>14} {:>14} {:>14} {}\n",
                "SCOPE", "PERIOD", "UNIT", "LIMIT", "USED", "REMAINING", "RESETS"
            );
            for b in j.get("budgets").and_then(json::Json::arr).unwrap_or(&[]) {
                let g = |k: &str| b.get(k).map(|v| v.to_string()).unwrap_or_default();
                let gs = |k: &str| {
                    b.get(k)
                        .and_then(json::Json::str)
                        .unwrap_or("-")
                        .to_string()
                };
                let _ = writeln!(
                    o,
                    "{:<10} {:<8} {:<7} {:>14} {:>14} {:>14} {}{}",
                    gs("scope"),
                    gs("period"),
                    gs("unit"),
                    g("limit"),
                    g("used"),
                    g("remaining"),
                    gs("resetsAt"),
                    if b.get("exhausted").and_then(json::Json::bool) == Some(true) {
                        "  EXHAUSTED"
                    } else {
                        ""
                    }
                );
            }
            Resp::text(o)
        }
        _ => return None,
    })
}
