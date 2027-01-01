//! Agent 运行时的原生 API：记忆、人工批准、审计、检查点，以及带身份、命名空间和签名的 Hook 注册。
//!
//! | 方法和路径 | 作用 |
//! |---|---|
//! | `GET /memory` | 所有作用域的概要 |
//! | `GET /memory?scope=S` | 一个作用域的键值和对话名 |
//! | `GET /memory?scope=S&key=K` / `&conversation=C[&n=N]` | 一个键 / 一段对话 |
//! | `PUT /memory?scope=S&key=K`（请求体是值） / `DELETE /memory?scope=S[&key=K]` | 写、删 |
//! | `GET /approvals[?status=pending]`、`GET /approvals/ID` | 批准请求 |
//! | `POST /approvals/ID/approve`、`POST /approvals/ID/deny`（请求体可以写理由） | 决定 |
//! | `GET /approvals/notifications[?approval=ID]` | 批准通知的投递记录（webhook、Slack、邮件，见 approval_notify.rs） |
//! | `GET /audit[?since=N]` | 审计记录 |
//! | `GET /checkpoints`、`GET /checkpoints/ID` | 检查点概要（不带状态本身） |
//! | `GET /hooktrust`、`PUT /hooktrust`、`GET /hooktrust/crl` | Hook 签名的信任配置（复制的密钥表、CA、CRL，见 hookpki.rs） |
//!
//! `kubectl get --raw` / `kubectl create --raw` 也能用这些路径（RBAC 的 API 组是 `ak.agent`，
//! 资源 memory、approvals、audit、checkpoints；决定批准是 approvals 的 update）。
use crate::api::{Req, Resp};
use crate::json::{self, Json, Obj};
use crate::Shared;
use std::fmt::Write as _;

fn user_of(req: &Req) -> String {
    req.user
        .as_ref()
        .map(|u| u.name.clone())
        .unwrap_or_else(|| "anonymous".into())
}

/// RBAC 属性（`api::attr_for` 调用）：(资源, 命名空间, 动词)
pub fn attr(req: &Req, segs: &[&str]) -> Option<(&'static str, Option<String>, &'static str)> {
    // 模型 harness 的会话、请求、预算（见 harness_api.rs）
    if let Some(a) = crate::harness_api::attr(req, segs) {
        return Some(a);
    }
    if let Some(a) = crate::toolquota::attr(req, segs) {
        return Some(a);
    }
    if let Some(a) = crate::agentbus::attr(req, segs) {
        return Some(a);
    }
    if let Some(a) = crate::hookkv::attr(req, segs) {
        return Some(a);
    }
    let resource = match segs.first() {
        Some(&"memory") => "memory",
        Some(&"approvals") => "approvals",
        Some(&"audit") => "audit",
        Some(&"checkpoints") => "checkpoints",
        Some(&"hooktrust") => "hooktrust",
        _ => return None,
    };
    let ns = match resource {
        "memory" => req
            .query
            .get("scope")
            .and_then(|s| crate::memory::scope_ns(s))
            .map(String::from),
        _ => None,
    };
    let verb = match (req.method.as_str(), segs.len()) {
        // 信任配置是一个对象：读是 get、改是 update
        ("GET", _) if resource == "hooktrust" => "get",
        ("PUT", _) if resource == "hooktrust" => "update",
        ("GET", 1) if resource != "memory" || !req.query.contains_key("scope") => "list",
        ("GET", _) => "get",
        ("POST", 3) if resource == "approvals" => "update",
        ("POST", _) | ("PUT", _) => "create",
        ("DELETE", _) => "delete",
        _ => "unknown",
    };
    Some((resource, ns, verb))
}

pub fn route(req: &Req, st: &Shared, text: bool) -> Option<Resp> {
    let segs: Vec<&str> = req
        .path
        .trim_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    if let Some(r) = crate::harness_api::route(req, st, text) {
        return Some(r);
    }
    if let Some(r) = crate::toolquota::route(req, st, text) {
        return Some(r);
    }
    if let Some(r) = crate::agentbus::route(req, st, text) {
        return Some(r);
    }
    if let Some(r) = crate::hookkv::route(req, st, text) {
        return Some(r);
    }
    let q = |k: &str| req.query.get(k).map(String::as_str);
    Some(match (req.method.as_str(), segs.as_slice()) {
        ("GET", ["memory"]) => {
            let s = st.lock().unwrap();
            match q("scope") {
                None => {
                    if text {
                        let mut o = format!(
                            "{:<40} {:>6} {:>6} {:>9} {:>8} {:>9}\n",
                            "SCOPE", "KEYS", "CONVS", "BYTES", "MAXKEYS", "MAXBYTES"
                        );
                        for (k, m) in s.memory.iter() {
                            // 共享作用域自己的配额（ak-memory ConfigMap）；没有的按写入的 Pod 算，写 -
                            let (mk, mb) = match crate::memory::scope_quota(&s, k) {
                                Ok(Some(q)) => (q.keys.to_string(), q.bytes.to_string()),
                                _ => ("-".into(), "-".into()),
                            };
                            let _ = writeln!(
                                o,
                                "{:<40} {:>6} {:>6} {:>9} {:>8} {:>9}",
                                k,
                                m.keys.len(),
                                m.history.len(),
                                m.bytes,
                                mk,
                                mb
                            );
                        }
                        Resp::text(o)
                    } else {
                        Resp::json(
                            200,
                            json::arr(
                                s.memory
                                    .iter()
                                    .map(|(k, m)| crate::memory::summary_json(&s, k, m)),
                            ),
                        )
                    }
                }
                Some(scope) => {
                    if let Some(conv) = q("conversation") {
                        let n = q("n").and_then(|n| n.parse().ok()).unwrap_or(0);
                        let h = crate::memory::history(&s, scope, conv, n);
                        if text {
                            let mut o = String::new();
                            for m in &h {
                                let _ = writeln!(o, "{}: {}", m.role, m.text);
                            }
                            return Some(Resp::text(o));
                        }
                        return Some(Resp::json(200, crate::memory::messages_json(&h)));
                    }
                    if let Some(key) = q("key") {
                        return Some(match crate::memory::get(&s, scope, key) {
                            Some(v) if text => Resp::text(format!("{v}\n")),
                            Some(v) => {
                                Resp::json(200, Obj::new().s("key", key).s("value", &v).finish())
                            }
                            None => Resp::err(404, "no such key"),
                        });
                    }
                    let Some(m) = s.memory.get(scope) else {
                        return Some(Resp::err(404, "no such memory scope"));
                    };
                    if text {
                        let mut o = String::new();
                        for (k, v) in &m.keys {
                            let one: String = v.replace('\n', "⏎").chars().take(80).collect();
                            let _ = writeln!(o, "{k} = {one}");
                        }
                        for (c, h) in &m.history {
                            let _ = writeln!(o, "[conversation {c}: {} messages]", h.len());
                        }
                        Resp::text(o)
                    } else {
                        Resp::json(200, crate::memory::elem_json(&scope.to_string(), m))
                    }
                }
            }
        }
        ("PUT" | "POST", ["memory"]) => {
            let (Some(scope), Some(key)) = (q("scope"), q("key")) else {
                return Some(Resp::err(400, "scope and key are required"));
            };
            if crate::memory::scope_ns(scope).is_none() {
                return Some(Resp::err(400, "scope is pod/<ns>/<name> or ns/<ns>/<name>"));
            }
            let mut s = st.lock().unwrap();
            let q = crate::memory::effective_quota(&s, scope, Default::default());
            match crate::memory::put(&mut s, scope, key, &req.body, q) {
                Ok(()) => Resp::json(200, Obj::new().s("scope", scope).s("key", key).finish()),
                Err(e) => Resp::err(403, &e),
            }
        }
        ("DELETE", ["memory"]) => {
            let Some(scope) = q("scope") else {
                return Some(Resp::err(400, "scope is required"));
            };
            let mut s = st.lock().unwrap();
            let gone = match (q("key"), q("conversation")) {
                (Some(k), _) => crate::memory::delete(&mut s, scope, k),
                (None, Some(c)) => crate::memory::clear_history(&mut s, scope, c),
                (None, None) => s.memory.remove(scope).is_some(),
            };
            if gone {
                Resp::json(200, Obj::new().s("removed", scope).finish())
            } else {
                Resp::err(404, "not found")
            }
        }
        ("GET", ["approvals"]) => {
            let s = st.lock().unwrap();
            let want = q("status");
            let list: Vec<_> = s
                .approvals
                .iter()
                .filter(|(_, a)| want.is_none_or(|w| a.status == w))
                .collect();
            if text {
                let mut o = format!(
                    "{:<4} {:<9} {:<24} {:<8} {:<10} {:<14} {:<22} {}\n",
                    "ID",
                    "STATUS",
                    "POD",
                    "TOOL",
                    "BY",
                    "DECIDED-BY",
                    "WAITING-FOR",
                    "REASON / ARGS"
                );
                for (_, a) in list {
                    let args: String = a.args.chars().take(60).collect();
                    let w = crate::approvals::waiting_for(a);
                    let _ = writeln!(
                        o,
                        "{:<4} {:<9} {:<24} {:<8} {:<10} {:<14} {:<22} {}",
                        a.id,
                        a.status,
                        format!("{}/{}", a.ns, a.pod),
                        a.tool,
                        a.by,
                        if a.decided_by.is_empty() {
                            "-"
                        } else {
                            &a.decided_by
                        },
                        if w.is_empty() { "-" } else { &w },
                        if a.reason.is_empty() {
                            args
                        } else {
                            format!("{} {args}", a.reason)
                        }
                    );
                }
                Resp::text(o)
            } else {
                Resp::json(
                    200,
                    json::arr(
                        list.into_iter()
                            .map(|(k, a)| crate::governance::approval_json(k, a)),
                    ),
                )
            }
        }
        // 批准通知的投递记录（随状态持久化、复制，最近 500 条）：渠道、目标、试了几次、成功了没有
        ("GET", ["approvals", "notifications"]) => Resp::json(
            200,
            crate::approval_notify::log_json(
                &st.lock().unwrap(),
                q("approval").and_then(|x| x.parse().ok()),
            ),
        ),
        ("GET", ["approvals", id]) => {
            let s = st.lock().unwrap();
            match id
                .parse::<u64>()
                .ok()
                .and_then(|i| s.approvals.get(&i).map(|a| (i, a)))
            {
                Some((i, a)) => Resp::json(200, crate::governance::approval_json(&i, a)),
                None => Resp::err(404, "no such approval"),
            }
        }
        ("POST", ["approvals", id, verb @ ("approve" | "deny")]) => {
            let Ok(id) = id.parse::<u64>() else {
                return Some(Resp::err(400, "bad id"));
            };
            // 请求体可以是理由，也可以是 {"note": "..."}（kubectl create --raw -f 文件）
            let note = Json::parse(&req.body)
                .ok()
                .and_then(|j| j.get("note").and_then(Json::str).map(String::from))
                .unwrap_or_else(|| req.body.trim().to_string());
            let user = user_of(req);
            let groups = req
                .user
                .as_ref()
                .map(|u| u.groups.clone())
                .unwrap_or_default();
            let r = crate::governance::decide_as(
                &mut st.lock().unwrap(),
                id,
                *verb == "approve",
                &user,
                &groups,
                &note,
            );
            match r {
                Ok(j) => Resp::json(200, j),
                Err(e) if e.contains("not found") => Resp::err(404, &e),
                Err(e) if e.starts_with("forbidden") => Resp::err(403, &e),
                Err(e) => Resp::err(409, &e),
            }
        }
        ("GET", ["audit"]) => {
            let since = q("since").and_then(|x| x.parse().ok()).unwrap_or(0);
            let s = st.lock().unwrap();
            if text {
                let mut o = format!(
                    "{:<5} {:<10} {:<19} {:<12} {:<5} {:<22} {:<8} {}\n",
                    "ID", "TIME", "KIND", "USER", "HOOK", "POD", "TOOL", "DETAIL"
                );
                for a in s.audit.range(since + 1..).map(|(_, a)| a) {
                    let d: String = a.detail.replace('\n', " ").chars().take(70).collect();
                    let _ = writeln!(
                        o,
                        "{:<5} {:<10} {:<19} {:<12} {:<5} {:<22} {:<8} {}",
                        a.id,
                        a.ts,
                        a.kind,
                        if a.user.is_empty() { "-" } else { &a.user },
                        if a.hook == 0 {
                            "-".to_string()
                        } else {
                            a.hook.to_string()
                        },
                        if a.pod.is_empty() { "-" } else { &a.pod },
                        if a.tool.is_empty() { "-" } else { &a.tool },
                        d
                    );
                }
                Resp::text(o)
            } else {
                Resp::json(200, crate::governance::audit_list(&s, since))
            }
        }
        ("GET", ["checkpoints"]) => {
            let s = st.lock().unwrap();
            let ids: Vec<u64> = s.checkpoints.keys().copied().collect();
            Resp::json(
                200,
                json::arr(
                    ids.into_iter()
                        .filter_map(|i| crate::checkpoint::summary_json(&s, i)),
                ),
            )
        }
        ("GET", ["hooktrust"]) => {
            let s = st.lock().unwrap();
            Resp::json(200, crate::hookpki::summary_json(&s.hook_trust))
        }
        // 控制面分发的 CRL（信任列表里的 CA 签的，PEM）
        ("GET", ["hooktrust", "crl"]) => {
            let s = st.lock().unwrap();
            Resp::text(s.hook_trust.crl_pem.clone())
        }
        ("PUT", ["hooktrust"]) => {
            let Ok(body) = Json::parse(&req.body) else {
                return Some(Resp::err(
                    400,
                    "want a JSON object {\"keys\", \"ca\", \"crl\"}",
                ));
            };
            let mut s = st.lock().unwrap();
            let now = crate::state::unix_now();
            match crate::hookpki::update(&s.hook_trust, &body, &user_of(req), now) {
                Err(e) => Resp::err(400, &format!("hook trust rejected: {e}")),
                Ok(t) => {
                    let msg = format!(
                        "generation {}: {} key(s), {} CA(s), {} CRL(s) with {} revoked serial(s)",
                        t.generation,
                        t.keys.len(),
                        t.cas.len(),
                        t.crls.len(),
                        t.crls.iter().map(|l| l.revoked.len()).sum::<usize>()
                    );
                    s.hook_trust = t;
                    let gone = crate::governance::enforce_trust(&mut s, now);
                    crate::governance::audit(
                        &mut s,
                        "hooktrust.update",
                        &user_of(req),
                        0,
                        "",
                        "",
                        "",
                        &format!("{msg}; {gone} hook(s) uninstalled"),
                    );
                    s.event(
                        "control-plane",
                        "akd",
                        "hook-keys",
                        &format!("hook trust {msg}"),
                    );
                    Resp::json(
                        200,
                        Obj::new()
                            .n("generation", s.hook_trust.generation)
                            .n("uninstalled", gone as u64)
                            .finish(),
                    )
                }
            }
        }
        ("GET", ["checkpoints", id]) => {
            let s = st.lock().unwrap();
            match id
                .parse()
                .ok()
                .and_then(|i| crate::checkpoint::summary_json(&s, i))
            {
                Some(j) => Resp::json(200, j),
                None => Resp::err(404, "no checkpoint for this pod"),
            }
        }
        _ => return None,
    })
}

/// `POST /hooks?point=&owner=&caps=&ns=&sig=`：返回 (状态码, 响应体)
pub fn add_hook(req: &Req, st: &Shared) -> Resp {
    let Some(point) = req.query.get("point") else {
        return Resp::err(400, "missing point");
    };
    let node_point = ak_agent_points().contains(&point.as_str());
    if !node_point && !crate::governance::is_cp_point(point) {
        return Resp::err(400, "unknown hook point");
    }
    if req.body.trim().is_empty() {
        return Resp::err(400, "empty program");
    }
    let owner = req
        .query
        .get("owner")
        .map(String::as_str)
        .unwrap_or("anonymous");
    let ns = req
        .query
        .get("ns")
        .filter(|n| !n.is_empty() && *n != "-")
        .cloned();
    let caps: Vec<String> = req
        .query
        .get("caps")
        .map(|c| ak_proto::split_list(c).map(String::from).collect())
        .unwrap_or_default();
    let mut s = st.lock().unwrap();
    // 签名：校验通过才登记（才会下发到节点）
    let msg = crate::governance::signed_message(
        point,
        ns.as_deref().unwrap_or(""),
        owner,
        &caps,
        &req.body,
    );
    let msg2 = crate::governance::signed_message_v2(
        point,
        ns.as_deref().unwrap_or(""),
        owner,
        &user_of(req),
        &caps,
        &req.body,
    );
    let signer = match req.query.get("sig").filter(|x| !x.is_empty()) {
        // 证书签的：chain= 是逗号分开的 base64 DER（签名证书在前，中间 CA 在后），按信任列表里的 CA 和 CRL 校验
        Some(sig) if sig.starts_with("x509:") => {
            let chain: Option<Vec<Vec<u8>>> = req
                .query
                .get("chain")
                .map(|c| {
                    c.split(',')
                        .filter(|x| !x.is_empty())
                        .map(json::b64_decode)
                        .collect()
                })
                .unwrap_or(Some(Vec::new()));
            let Some(chain) = chain else {
                return Resp::err(403, "hook signature rejected: chain= is not base64");
            };
            match crate::hookpki::verify_hook_cert(
                &s.hook_trust,
                &chain,
                &sig["x509:".len()..],
                &msg,
                &msg2,
                &user_of(req),
                crate::state::unix_now(),
            ) {
                Ok(k) => Some(k),
                Err(e) => return Resp::err(403, &format!("hook signature rejected: {e}")),
            }
        }
        Some(sig) => match crate::governance::verify_hook(
            &crate::governance::keys_of(&s),
            sig,
            &msg,
            &msg2,
            &user_of(req),
        ) {
            Ok(k) => Some(k),
            Err(e) => return Resp::err(403, &format!("hook signature rejected: {e}")),
        },
        None if s.require_signed_hooks => {
            return Resp::err(
                403,
                "this control plane only accepts signed hooks (--require-signed-hooks); pass sig=<key>:<hex>",
            )
        }
        None => None,
    };
    let r = s.add_hook_full(crate::state::NewHook {
        point: point.clone(),
        owner: owner.into(),
        user: user_of(req),
        ns,
        caps,
        src: req.body.clone(),
        signer,
    });
    match r {
        Ok(id) => Resp::json(201, Obj::new().n("id", id).finish()),
        Err(e) => Resp::err(400, &format!("hook rejected: {e}")),
    }
}

/// 节点上的 Hook 点（和 ak-agent 一致）
fn ak_agent_points() -> &'static [&'static str] {
    &[
        "boot",
        "task.start",
        "tool.call",
        "task.exit",
        "heartbeat",
        "tool.result",
        "model.before",
        "model.after",
        "memory.pressure",
    ]
}
