//! Hook 的 kv 在控制面上的那一份（节点那一侧见 ak-agent 的 hookkv.rs）。
//!
//! 节点上的 Hook 每改一次 kv，节点发一行 `HKV op=set|del key= val=`（不等回答）；这里按节点存
//! （`hook_kv`，键是节点名，随状态持久化、随高可用复制）。`cluster/` 开头的键存在全集群共用的那份里
//! （键 `*`），并转给别的在线节点。节点注册时把它的那份（`load=1`）和全集群的那份发过去；节点手里有表的时候
//! （控制面重启过，节点没有）节点先发 `op=replace`，它交上来的为准。
//!
//! API：`GET /hookkv`（每个节点有几个键、多少字节）、`GET /hookkv?node=N`（一个节点的键值，`*` 是共享的）、
//! `DELETE /hookkv?node=N[&key=K]`（删掉，在线的节点上也删）。RBAC 是 `ak.agent` 组的 `hookkv` 资源。
//! `akctl hook kv [节点]`。
use crate::api::{Req, Resp};
use crate::json::{self, Json, Obj};
use crate::state::State;
use ak_proto::{Line, Msg};
use std::collections::BTreeMap;

/// 全集群共享的那份的键
pub const CLUSTER: &str = "*";
pub const CLUSTER_PREFIX: &str = "cluster/";
/// 和节点上的上限一样
pub const MAX_KEYS: usize = 1024;
pub const MAX_BYTES: u64 = 1 << 20;

/// 一个节点（或全集群）的 Hook kv
#[derive(Debug, Clone, Default, PartialEq)]
pub struct NodeKv {
    pub keys: BTreeMap<String, String>,
    pub bytes: u64,
    pub updated: u64,
}

impl NodeKv {
    fn put(&mut self, k: &str, v: &str) -> bool {
        let old = self.keys.get(k).map(|o| (k.len() + o.len()) as u64);
        if old.is_none() && self.keys.len() >= MAX_KEYS {
            return false;
        }
        let after = self.bytes - old.unwrap_or(0) + (k.len() + v.len()) as u64;
        if after > MAX_BYTES {
            return false;
        }
        self.keys.insert(k.to_string(), v.to_string());
        self.bytes = after;
        self.updated = crate::state::unix_now();
        true
    }
    fn del(&mut self, k: &str) -> bool {
        match self.keys.remove(k) {
            Some(v) => {
                self.bytes -= (k.len() + v.len()) as u64;
                self.updated = crate::state::unix_now();
                true
            }
            None => false,
        }
    }
}

/// 发给节点的一行：`flag` 是 `load=1`（注册时恢复，节点手里没有表才用）或 `force=1`（API 删的，一定照做）
fn line(op: &str, k: &str, v: Option<&str>, flag: Option<&str>) -> String {
    let mut l = Line::new("HKV").kv("op", op).text("key", k);
    if let Some(v) = v {
        l = l.text("val", v);
    }
    if let Some(f) = flag {
        l = l.kv(f, "1");
    }
    l.finish()
}

/// 转给别的在线节点
fn broadcast(s: &State, from: &str, l: &str) {
    for (name, n) in s.nodes.iter() {
        if name != from && n.connected {
            n.send(l.to_string());
        }
    }
}

/// 节点发来的 `HKV op=set|del|replace`
pub fn on_hkv(s: &mut State, node: &str, m: &Msg) {
    let op = m.get("op").unwrap_or("");
    if op == "replace" {
        // 节点手里的为准：它自己的那份清空，接下来的 set 一个个填上（共享的那份不动）
        s.hook_kv.remove(node);
        return;
    }
    let Some(k) = m.get_text("key") else { return };
    let shared = k.starts_with(CLUSTER_PREFIX);
    let owner = if shared { CLUSTER } else { node };
    match op {
        "set" => {
            let v = m.get_text("val").unwrap_or_default();
            let changed = s.hook_kv.get(owner).and_then(|x| x.keys.get(&k)) != Some(&v);
            if changed && s.hook_kv.entry(owner.to_string()).or_default().put(&k, &v) && shared {
                broadcast(s, node, &line("put", &k, Some(&v), None));
            }
        }
        "del" => {
            let had = s
                .hook_kv
                .get(owner)
                .is_some_and(|x| x.keys.contains_key(&k));
            if had {
                if let Some(x) = s.hook_kv.get_mut(owner) {
                    x.del(&k);
                    if x.keys.is_empty() {
                        s.hook_kv.remove(owner);
                    }
                }
                if shared {
                    broadcast(s, node, &line("del", &k, None, None));
                }
            }
        }
        _ => {}
    }
}

/// 节点注册（WELCOME 之后）：发它的那份（`load=1`，节点手里没有表时用）和全集群共享的那份
pub fn on_register(s: &State, name: &str, node: &crate::state::Node) {
    for owner in [name, CLUSTER] {
        if let Some(x) = s.hook_kv.get(owner) {
            for (k, v) in &x.keys {
                node.send(line("put", k, Some(v), Some("load")));
            }
        }
    }
}

// ------------------------------------------------------------------ 持久化

pub fn elem_json(owner: &String, x: &NodeKv) -> String {
    let mut o = Obj::new();
    for (k, v) in &x.keys {
        o = o.s(k, v);
    }
    Obj::new()
        .s("node", owner)
        .raw("keys", &o.finish())
        .n("updated", x.updated)
        .finish()
}

pub fn restore_elem(s: &mut State, j: &Json) -> Result<(), String> {
    let owner = j.get("node").and_then(Json::str).ok_or("hook_kv.node")?;
    let mut x = NodeKv {
        updated: j.get("updated").and_then(Json::u64).unwrap_or(0),
        ..Default::default()
    };
    if let Some(Json::Obj(m)) = j.get("keys") {
        for (k, v) in m {
            let v = v.str().unwrap_or("");
            x.bytes += (k.len() + v.len()) as u64;
            x.keys.insert(k.clone(), v.to_string());
        }
    }
    s.hook_kv.insert(owner.to_string(), x);
    Ok(())
}

// ------------------------------------------------------------------ API

/// RBAC 属性：(资源, 命名空间, 动词)
pub fn attr(req: &Req, segs: &[&str]) -> Option<(&'static str, Option<String>, &'static str)> {
    if segs.first() != Some(&"hookkv") {
        return None;
    }
    let verb = match req.method.as_str() {
        "GET" if req.query.contains_key("node") => "get",
        "GET" => "list",
        "DELETE" => "delete",
        _ => "unknown",
    };
    Some(("hookkv", None, verb))
}

pub fn route(req: &Req, st: &crate::Shared, text: bool) -> Option<Resp> {
    if req.path.trim_matches('/') != "hookkv" {
        return None;
    }
    let q = |k: &str| req.query.get(k).map(String::as_str);
    Some(match (req.method.as_str(), q("node")) {
        ("GET", None) => {
            let s = st.lock().unwrap();
            if text {
                let mut o = format!("{:<24} {:>6} {:>9}\n", "NODE", "KEYS", "BYTES");
                for (n, x) in s.hook_kv.iter() {
                    o.push_str(&format!("{n:<24} {:>6} {:>9}\n", x.keys.len(), x.bytes));
                }
                Resp::text(o)
            } else {
                Resp::json(
                    200,
                    json::arr(s.hook_kv.iter().map(|(n, x)| {
                        Obj::new()
                            .s("node", n)
                            .n("keys", x.keys.len())
                            .n("bytes", x.bytes)
                            .n("updated", x.updated)
                            .finish()
                    })),
                )
            }
        }
        ("GET", Some(n)) => {
            let s = st.lock().unwrap();
            let x = s.hook_kv.get(n).cloned().unwrap_or_default();
            if text {
                let mut o = String::new();
                for (k, v) in &x.keys {
                    o.push_str(&format!("{k}\t{v}\n"));
                }
                Resp::text(o)
            } else {
                Resp::json(200, elem_json(&n.to_string(), &x))
            }
        }
        ("DELETE", Some(n)) => {
            let mut s = st.lock().unwrap();
            let keys: Vec<String> = match q("key") {
                Some(k) => vec![k.to_string()],
                None => s
                    .hook_kv
                    .get(n)
                    .map(|x| x.keys.keys().cloned().collect())
                    .unwrap_or_default(),
            };
            let mut gone = 0;
            for k in &keys {
                if let Some(x) = s.hook_kv.get_mut(n) {
                    if x.del(k) {
                        gone += 1;
                    }
                }
                // 在线的节点上也删（共享的键：所有节点）
                let l = line("del", k, None, Some("force"));
                if n == CLUSTER {
                    broadcast(&s, "", &l);
                } else if let Some(node) = s.nodes.get(n).filter(|x| x.connected) {
                    node.send(l);
                }
            }
            if s.hook_kv.get(n).is_some_and(|x| x.keys.is_empty()) {
                s.hook_kv.remove(n);
            }
            Resp::json(200, Obj::new().n("deleted", gone).finish())
        }
        _ => Resp::json(405, "{\"error\":\"GET or DELETE\"}".to_string()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hkv(s: &mut State, node: &str, op: &str, k: &str, v: &str) {
        let l = Line::new("HKV")
            .kv("op", op)
            .text("key", k)
            .text("val", v)
            .finish();
        on_hkv(s, node, &Msg::parse(&l).unwrap());
    }

    #[test]
    fn per_node_and_shared_keys_are_stored_and_persisted() {
        let mut s = State::default();
        hkv(&mut s, "n1", "set", "count", "3");
        hkv(&mut s, "n1", "set", "cluster/leader", "n1");
        hkv(&mut s, "n2", "set", "count", "9");
        assert_eq!(s.hook_kv["n1"].keys["count"], "3");
        assert_eq!(s.hook_kv["n2"].keys["count"], "9");
        assert_eq!(s.hook_kv[CLUSTER].keys["cluster/leader"], "n1");
        assert!(!s.hook_kv["n1"].keys.contains_key("cluster/leader"));
        hkv(&mut s, "n2", "del", "count", "");
        assert!(!s.hook_kv.contains_key("n2"), "an empty map goes away");
        // 节点交上来自己的整张表：先清空
        hkv(&mut s, "n1", "replace", "", "");
        hkv(&mut s, "n1", "set", "count", "4");
        assert_eq!(s.hook_kv["n1"].keys.len(), 1);
        assert_eq!(
            s.hook_kv[CLUSTER].keys.len(),
            1,
            "the shared map is untouched"
        );
        // 上限
        let big = "x".repeat(MAX_BYTES as usize);
        hkv(&mut s, "n1", "set", "big", &big);
        assert!(!s.hook_kv["n1"].keys.contains_key("big"));
        // 持久化来回
        let snap = crate::persist::snapshot(&s);
        let mut t = State::default();
        crate::persist::restore(&mut t, &snap).unwrap();
        assert_eq!(
            t.hook_kv.iter().collect::<Vec<_>>(),
            s.hook_kv.iter().collect::<Vec<_>>()
        );
        assert_eq!(t.hook_kv["n1"].bytes, 6);
    }
}
