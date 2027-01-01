//! Agent 的记忆：`kv!` / `kv@` / `kv-` / `kvs` 和对话历史 `hist+` / `hist@` 的后端。
//!
//! 记忆在控制面里，按**作用域**分开存：
//! - 默认每个 Pod 一个（`pod/<命名空间>/<名字>`），别的 Pod 读不到；Pod 重新调度到别的节点、
//!   节点重启都还在（随状态持久化，开了高可用时随 Raft 复制），Pod 删掉时一起删掉；
//! - Pod 可以在 `spec.agent.memory.scope` 里写一个名字，默认作用域就换成命名空间里共享的
//!   `ns/<命名空间>/<名字>`；`spec.agent.memory.shared` 列出的名字用 `@名字/键` 访问。
//!
//! 每个作用域有配额（键数、字节数），对话历史每段最多保留 [`MAX_HISTORY`] 条（旧的丢掉）。
//! Pod 自己的作用域按 Pod 的 `spec.agent.memory.maxKeys` / `maxBytes`（调低或调高到上限）；
//! **共享作用域有自己的配额对象**：命名空间的 `ak-memory` ConfigMap 里 `<作用域名>.maxKeys`、
//! `<作用域名>.maxBytes`（字节数或 `4Mi` 这样的写法；`*.maxKeys` / `*.maxBytes` 给没单独写的共享作用域），
//! 写了的共享作用域不管哪个 Pod 写都按它算（以前按写入的那个 Pod 的设置算，几个 Pod 设得不一样时
//! 谁写谁说了算）；没写的照旧按写入的 Pod 算。也都封顶在 [`CEILING_KEYS`] / [`CEILING_BYTES`]。
//! 模型 harness 可以直接用这里的 [`append`] / [`history`]。
use crate::json::{self, Json, Obj};
use crate::state::{unix_now, State, Task};
use std::collections::BTreeMap;

pub const DEFAULT_MAX_KEYS: u64 = 1024;
pub const DEFAULT_MAX_BYTES: u64 = 1 << 20;
pub const CEILING_KEYS: u64 = 16_384;
pub const CEILING_BYTES: u64 = 16 << 20;
/// 每段对话最多保留的消息数
pub const MAX_HISTORY: usize = 1000;

/// 一条对话消息
#[derive(Debug, Clone, PartialEq)]
pub struct Message {
    pub role: String,
    pub text: String,
    pub ts: u64,
}

/// 一个作用域里的记忆
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Store {
    pub keys: BTreeMap<String, String>,
    /// 对话名 → 消息（按时间顺序）
    pub history: BTreeMap<String, Vec<Message>>,
    pub bytes: u64,
    pub updated: u64,
}

impl Store {
    fn recount(&mut self) {
        self.bytes = self
            .keys
            .iter()
            .map(|(k, v)| (k.len() + v.len()) as u64)
            .sum::<u64>()
            + self
                .history
                .iter()
                .map(|(c, v)| {
                    c.len() as u64
                        + v.iter()
                            .map(|m| (m.role.len() + m.text.len() + 8) as u64)
                            .sum::<u64>()
                })
                .sum::<u64>();
    }
}

/// 配额（来自写入这个作用域的 Pod 的 `spec.agent.memory`）
#[derive(Debug, Clone, Copy)]
pub struct Quota {
    pub keys: u64,
    pub bytes: u64,
}

impl Default for Quota {
    fn default() -> Self {
        Quota {
            keys: DEFAULT_MAX_KEYS,
            bytes: DEFAULT_MAX_BYTES,
        }
    }
}

/// 共享作用域的配额对象：命名空间里这个名字的 ConfigMap
pub const CONFIGMAP: &str = "ak-memory";

/// 共享作用域（`ns/<命名空间>/<名字>`）自己的配额（`ak-memory` ConfigMap 里写了的话）；
/// 写错了的值不算（照旧按写入的 Pod），`Err` 里是错误（进事件）
pub fn scope_quota(s: &State, scope: &str) -> Result<Option<Quota>, String> {
    let Some(rest) = scope.strip_prefix("ns/") else {
        return Ok(None);
    };
    let Some((ns, name)) = rest.split_once('/') else {
        return Ok(None);
    };
    let Some(cm) = s.configmaps.get(&(ns.to_string(), CONFIGMAP.to_string())) else {
        return Ok(None);
    };
    let get = |k: &str| {
        cm.data
            .iter()
            .find(|(x, _)| x == &format!("{name}.{k}"))
            .or_else(|| cm.data.iter().find(|(x, _)| x == &format!("*.{k}")))
            .map(|(_, v)| v.trim().to_string())
    };
    let num = |k: &str, ceil: u64| -> Result<Option<u64>, String> {
        match get(k) {
            None => Ok(None),
            Some(v) => crate::storage::parse_quantity(&v)
                .map(|n| Some(n.min(ceil)))
                .map_err(|e| format!("{ns}/{CONFIGMAP}: {name}.{k}: {e}")),
        }
    };
    let (keys, bytes) = (
        num("maxKeys", CEILING_KEYS)?,
        num("maxBytes", CEILING_BYTES)?,
    );
    if keys.is_none() && bytes.is_none() {
        return Ok(None);
    }
    Ok(Some(Quota {
        keys: keys.unwrap_or(DEFAULT_MAX_KEYS),
        bytes: bytes.unwrap_or(DEFAULT_MAX_BYTES),
    }))
}

/// 写一个作用域时用的配额：共享作用域有自己的配额对象时用它，否则 `writer`（写入的 Pod 的）
pub fn effective_quota(s: &State, scope: &str, writer: Quota) -> Quota {
    scope_quota(s, scope).ok().flatten().unwrap_or(writer)
}

pub fn pod_scope(ns: &str, name: &str) -> String {
    format!("pod/{ns}/{name}")
}

pub fn shared_scope(ns: &str, name: &str) -> String {
    format!("ns/{ns}/{name}")
}

/// 作用域所属的命名空间（RBAC 按它检查）
pub fn scope_ns(scope: &str) -> Option<&str> {
    let mut p = scope.splitn(3, '/');
    match (p.next(), p.next()) {
        (Some("pod" | "ns"), Some(ns)) => Some(ns),
        _ => None,
    }
}

/// 发请求的 Pod：命名空间、名字和它的记忆设置
#[derive(Debug, Clone)]
pub struct Who {
    pub ns: String,
    pub name: String,
    pub opts: crate::governance::MemOpts,
}

impl Who {
    pub fn of(t: &Task) -> Who {
        Who {
            ns: t.meta.namespace.clone(),
            name: t.meta.name.clone(),
            opts: t.spec.agent.memory.clone(),
        }
    }
}

pub fn quota_of(t: &Who) -> Quota {
    let m = &t.opts;
    Quota {
        keys: m.max_keys.unwrap_or(DEFAULT_MAX_KEYS).min(CEILING_KEYS),
        bytes: m.max_bytes.unwrap_or(DEFAULT_MAX_BYTES).min(CEILING_BYTES),
    }
}

/// 任务看到的键 → (作用域, 作用域里的键)
pub fn resolve(t: &Who, key: &str) -> Result<(String, String), String> {
    let ns = &t.ns;
    let m = &t.opts;
    if let Some(rest) = key.strip_prefix('@') {
        let (name, k) = rest
            .split_once('/')
            .ok_or_else(|| format!("{key:?}: a shared key is written @scope/key"))?;
        let allowed = m.shared.iter().any(|s| s == name) || m.scope.as_deref() == Some(name);
        if !allowed {
            return Err(format!(
                "memory scope {name:?} is not shared with this pod (list it in spec.agent.memory.shared)"
            ));
        }
        return Ok((shared_scope(ns, name), k.to_string()));
    }
    Ok(match &m.scope {
        Some(name) => (shared_scope(ns, name), key.to_string()),
        None => (pod_scope(ns, &t.name), key.to_string()),
    })
}

pub fn get(s: &State, scope: &str, key: &str) -> Option<String> {
    s.memory.get(scope).and_then(|m| m.keys.get(key).cloned())
}

pub fn list(s: &State, scope: &str, prefix: &str) -> Vec<String> {
    s.memory
        .get(scope)
        .map(|m| {
            m.keys
                .keys()
                .filter(|k| k.starts_with(prefix))
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

pub fn put(s: &mut State, scope: &str, key: &str, val: &str, q: Quota) -> Result<(), String> {
    if key.is_empty() {
        return Err("empty key".into());
    }
    let cur = s.memory.get(scope);
    let (n, bytes, old) = cur
        .map(|m| {
            (
                m.keys.len() as u64,
                m.bytes,
                m.keys.get(key).map(|v| (key.len() + v.len()) as u64),
            )
        })
        .unwrap_or((0, 0, None));
    if old.is_none() && n >= q.keys {
        return Err(format!("memory quota exceeded: {} keys allowed", q.keys));
    }
    let after = bytes - old.unwrap_or(0) + (key.len() + val.len()) as u64;
    if after > q.bytes {
        return Err(format!("memory quota exceeded: {} bytes allowed", q.bytes));
    }
    let m = s.memory.entry(scope.to_string()).or_default();
    m.keys.insert(key.to_string(), val.to_string());
    m.bytes = after;
    m.updated = unix_now();
    Ok(())
}

pub fn delete(s: &mut State, scope: &str, key: &str) -> bool {
    let Some(m) = s.memory.get(scope) else {
        return false;
    };
    if !m.keys.contains_key(key) {
        return false;
    }
    let m = s.memory.get_mut(scope).expect("checked above");
    m.keys.remove(key);
    m.recount();
    m.updated = unix_now();
    if m.keys.is_empty() && m.history.is_empty() {
        s.memory.remove(scope);
    }
    true
}

/// 往一段对话末尾加一条消息（超过 [`MAX_HISTORY`] 条时丢掉最旧的）。
pub fn append(
    s: &mut State,
    scope: &str,
    conv: &str,
    role: &str,
    text: &str,
    q: Quota,
) -> Result<(), String> {
    if conv.is_empty() {
        return Err("empty conversation name".into());
    }
    let bytes = s.memory.get(scope).map(|m| m.bytes).unwrap_or(0);
    let add = (role.len() + text.len() + 8) as u64;
    if bytes + add > q.bytes {
        return Err(format!("memory quota exceeded: {} bytes allowed", q.bytes));
    }
    let m = s.memory.entry(scope.to_string()).or_default();
    let h = m.history.entry(conv.to_string()).or_default();
    h.push(Message {
        role: role.to_string(),
        text: text.to_string(),
        ts: unix_now(),
    });
    if h.len() > MAX_HISTORY {
        let extra = h.len() - MAX_HISTORY;
        h.drain(..extra);
    }
    m.recount();
    m.updated = unix_now();
    Ok(())
}

/// 最近 n 条消息（n 为 0 时全部），按时间顺序。
pub fn history(s: &State, scope: &str, conv: &str, n: usize) -> Vec<Message> {
    let Some(h) = s.memory.get(scope).and_then(|m| m.history.get(conv)) else {
        return Vec::new();
    };
    let start = if n == 0 { 0 } else { h.len().saturating_sub(n) };
    h[start..].to_vec()
}

/// 清掉一段对话
pub fn clear_history(s: &mut State, scope: &str, conv: &str) -> bool {
    let has = s
        .memory
        .get(scope)
        .is_some_and(|m| m.history.contains_key(conv));
    if has {
        let m = s.memory.get_mut(scope).expect("checked above");
        m.history.remove(conv);
        m.recount();
    }
    has
}

/// Pod 删掉时：它自己的作用域一起删（共享的作用域留着）。StatefulSet 的副本有固定的身份
/// （`counter-0` 重建以后还是 `counter-0`），它们的记忆留到 StatefulSet 删掉时再删。
pub fn on_pod_deleted(s: &mut State, meta: &crate::state::Meta) {
    if meta.owner.as_ref().is_some_and(|(k, _)| k == "StatefulSet") {
        return;
    }
    s.memory.remove(&pod_scope(&meta.namespace, &meta.name));
}

pub fn on_statefulset_deleted(s: &mut State, ns: &str, name: &str) {
    let prefix = format!("{}-", pod_scope(ns, name));
    let gone: Vec<String> = s
        .memory
        .keys()
        .filter(|k| {
            k.strip_prefix(&prefix)
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        })
        .cloned()
        .collect();
    for k in gone {
        s.memory.remove(&k);
    }
}

pub fn messages_json(v: &[Message]) -> String {
    json::arr(v.iter().map(|m| {
        Obj::new()
            .s("role", &m.role)
            .s("text", &m.text)
            .n("ts", m.ts)
            .finish()
    }))
}

/// 节点的 KV 请求：`op` 是 set / get / del / list / hist-add / hist-get。返回 ANSWER 的 text。
pub fn handle(
    s: &mut State,
    t: &Who,
    op: &str,
    key: &str,
    val: &str,
    extra: &str,
) -> Result<String, String> {
    let (scope, key) = resolve(t, key)?;
    let q = effective_quota(s, &scope, quota_of(t));
    match op {
        "set" => put(s, &scope, &key, val, q).map(|_| String::new()),
        "get" => Ok(get(s, &scope, &key).unwrap_or_default()),
        "del" => {
            delete(s, &scope, &key);
            Ok(String::new())
        }
        "list" => Ok(json::arr(
            list(s, &scope, &key).iter().map(|k| json::esc(k)),
        )),
        "hist-add" => append(s, &scope, &key, extra, val, q).map(|_| String::new()),
        "hist-get" => {
            let n = val.trim().parse().unwrap_or(0);
            Ok(messages_json(&history(s, &scope, &key, n)))
        }
        _ => Err(format!("unknown kv op {op:?}")),
    }
}

// ------------------------------------------------------------------ 持久化

pub fn elem_json(scope: &String, m: &Store) -> String {
    let hist = Obj::new()
        .raw_items(m.history.iter().map(|(c, v)| (c.clone(), messages_json(v))))
        .finish();
    let mut keys = Obj::new();
    for (k, v) in &m.keys {
        keys = keys.s(k, v);
    }
    Obj::new()
        .s("scope", scope)
        .raw("keys", &keys.finish())
        .raw("history", &hist)
        .n("updated", m.updated)
        .finish()
}

pub fn restore_elem(s: &mut State, j: &Json) -> Result<(), String> {
    let scope = j.get("scope").and_then(Json::str).ok_or("memory.scope")?;
    let mut m = Store {
        updated: j.get("updated").and_then(Json::u64).unwrap_or(0),
        ..Store::default()
    };
    if let Some(Json::Obj(keys)) = j.get("keys") {
        for (k, v) in keys {
            m.keys.insert(k.clone(), v.str().unwrap_or("").to_string());
        }
    }
    if let Some(Json::Obj(h)) = j.get("history") {
        for (c, v) in h {
            let msgs = v
                .arr()
                .unwrap_or(&[])
                .iter()
                .map(|x| Message {
                    role: x.get("role").and_then(Json::str).unwrap_or("").into(),
                    text: x.get("text").and_then(Json::str).unwrap_or("").into(),
                    ts: x.get("ts").and_then(Json::u64).unwrap_or(0),
                })
                .collect();
            m.history.insert(c.clone(), msgs);
        }
    }
    m.recount();
    s.memory.insert(scope.to_string(), m);
    Ok(())
}

/// API 的视图：一个作用域的概要（共享作用域有自己的配额时带上 `maxKeys`、`maxBytes`）
pub fn summary_json(s: &State, scope: &str, m: &Store) -> String {
    let o = Obj::new()
        .s("scope", scope)
        .n("keys", m.keys.len())
        .n("conversations", m.history.len())
        .n("bytes", m.bytes)
        .n("updated", m.updated);
    match scope_quota(s, scope) {
        Ok(Some(q)) => o.n("maxKeys", q.keys).n("maxBytes", q.bytes).finish(),
        Ok(None) => o.finish(),
        Err(e) => o.s("quotaError", &e).finish(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{Meta, TaskSpec};

    fn pod(s: &mut State, ns: &str, name: &str, agent: crate::governance::AgentOpts) -> u64 {
        let meta = Meta {
            name: name.into(),
            namespace: ns.into(),
            ..Meta::default()
        };
        s.create_pod(
            meta,
            TaskSpec {
                src: "1".into(),
                fuel: 10,
                agent,
                ..Default::default()
            },
        )
        .unwrap()
    }

    #[test]
    fn scopes_quotas_and_history() {
        let mut s = State::default();
        let a = pod(&mut s, "default", "a", Default::default());
        let b = pod(&mut s, "default", "b", Default::default());
        let mut team = crate::governance::AgentOpts::default();
        team.memory.scope = Some("team".into());
        team.memory.max_keys = Some(2);
        let c = pod(&mut s, "default", "c", team.clone());
        let d = pod(&mut s, "default", "d", team);
        let t = |s: &State, id| Who::of(&s.tasks[&id]);
        let ta = t(&s, a);
        handle(&mut s, &ta, "set", "k", "from-a", "").unwrap();
        // 别的 Pod 读不到
        let tb = t(&s, b);
        assert_eq!(handle(&mut s, &tb, "get", "k", "", "").unwrap(), "");
        assert_eq!(handle(&mut s, &ta, "get", "k", "", "").unwrap(), "from-a");
        // 共享作用域：同一个命名空间里写了同一个 scope 的 Pod 都能读
        let (tc, td) = (t(&s, c), t(&s, d));
        handle(&mut s, &tc, "set", "shared", "1", "").unwrap();
        assert_eq!(handle(&mut s, &td, "get", "shared", "", "").unwrap(), "1");
        handle(&mut s, &td, "set", "two", "2", "").unwrap();
        // 配额：2 个键
        assert!(handle(&mut s, &td, "set", "three", "3", "")
            .unwrap_err()
            .contains("quota"));
        assert_eq!(
            handle(&mut s, &tc, "list", "", "", "").unwrap(),
            "[\"shared\",\"two\"]"
        );
        // 没共享给它的作用域不能用 @ 访问
        assert!(handle(&mut s, &ta, "get", "@team/shared", "", "")
            .unwrap_err()
            .contains("not shared"));
        // 对话历史
        handle(&mut s, &ta, "hist-add", "chat", "hello", "user").unwrap();
        handle(&mut s, &ta, "hist-add", "chat", "hi!", "assistant").unwrap();
        let h = handle(&mut s, &ta, "hist-get", "chat", "1", "").unwrap();
        assert!(
            h.contains("\"role\":\"assistant\"") && !h.contains("hello"),
            "{h}"
        );
        assert_eq!(history(&s, &pod_scope("default", "a"), "chat", 0).len(), 2);
        // 持久化来回
        let snap = crate::persist::snapshot(&s);
        let mut s2 = State::default();
        crate::persist::restore(&mut s2, &snap).unwrap();
        assert_eq!(s2.memory.len(), s.memory.len());
        assert_eq!(
            get(&s2, &pod_scope("default", "a"), "k").as_deref(),
            Some("from-a")
        );
        assert_eq!(history(&s2, &pod_scope("default", "a"), "chat", 0).len(), 2);
        // Pod 删掉时它自己的作用域一起删
        s.delete_pod(a);
        assert!(get(&s, &pod_scope("default", "a"), "k").is_none());
        assert!(get(&s, &shared_scope("default", "team"), "shared").is_some());
    }

    #[test]
    fn shared_scopes_have_their_own_quota_object() {
        let mut s = State::default();
        // 两个写同一个共享作用域的 Pod，自己的设置不一样：没有配额对象时谁写谁说了算
        let mut small = crate::governance::AgentOpts::default();
        small.memory.shared = vec!["kb".into()];
        small.memory.max_keys = Some(1);
        let mut big = small.clone();
        big.memory.max_keys = Some(100);
        let p1 = pod(&mut s, "ops", "p1", small);
        let p2 = pod(&mut s, "ops", "p2", big);
        let (t1, t2) = (Who::of(&s.tasks[&p1]), Who::of(&s.tasks[&p2]));
        handle(&mut s, &t2, "set", "@kb/a", "1", "").unwrap();
        handle(&mut s, &t2, "set", "@kb/b", "2", "").unwrap();
        assert!(handle(&mut s, &t1, "set", "@kb/c", "3", "")
            .unwrap_err()
            .contains("1 keys allowed"));
        // 命名空间的 ak-memory：kb 的配额是 3 个键、64 字节，不管哪个 Pod 写
        s.configmaps.insert(
            ("ops".into(), CONFIGMAP.into()),
            crate::k8s::ConfigMap {
                meta: crate::state::Meta {
                    name: CONFIGMAP.into(),
                    namespace: "ops".into(),
                    ..Default::default()
                },
                data: vec![
                    ("kb.maxKeys".into(), "3".into()),
                    ("*.maxBytes".into(), "64".into()),
                ],
                created: 0,
            },
        );
        let kb = shared_scope("ops", "kb");
        assert_eq!(
            scope_quota(&s, &kb).unwrap().map(|q| (q.keys, q.bytes)),
            Some((3, 64))
        );
        handle(&mut s, &t1, "set", "@kb/c", "3", "").unwrap();
        assert!(handle(&mut s, &t2, "set", "@kb/d", "4", "")
            .unwrap_err()
            .contains("3 keys allowed"));
        assert!(handle(&mut s, &t2, "set", "@kb/a", &"x".repeat(64), "")
            .unwrap_err()
            .contains("64 bytes allowed"));
        // Pod 自己的作用域不受它影响
        handle(&mut s, &t2, "set", "mine", &"x".repeat(200), "").unwrap();
        assert!(summary_json(&s, &kb, &s.memory[&kb]).contains("\"maxKeys\":3"));
        // 写错了：不算（照旧按写入的 Pod），概要里有错误
        s.configmaps
            .get_mut(&("ops".into(), CONFIGMAP.into()))
            .unwrap()
            .data = vec![("kb.maxKeys".into(), "lots".into())];
        assert!(scope_quota(&s, &kb).is_err());
        assert!(summary_json(&s, &kb, &s.memory[&kb]).contains("quotaError"));
        handle(&mut s, &t2, "set", "@kb/d", "4", "").unwrap();
    }
}
