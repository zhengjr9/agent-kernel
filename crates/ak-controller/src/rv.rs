//! 单调递增的 resourceVersion 和 watch 的变更日志。
//!
//! 对象的 JSON 是按状态现算的；每次算出某类资源的完整快照时（list、get、watch 都会），这里把它和上一次
//! 的快照比较：内容（哈希）变了的对象拿一个新的版本号，新出现的记 ADDED，变了的记 MODIFIED，不见了的
//! 记 DELETED，都写进变更日志。版本号是全局计数器（从启动时的 Unix 时间 × 2^20 开始，重启后也比以前的大）。
//!
//! 有人在 watch 某类资源时，除了 watch 自己每 250 毫秒取一次快照，每次 API 写入、每条节点上报、
//! 每轮控制器和调度器之后也各取一次（`observe_watched`），所以连着的几次修改各自是一条 MODIFIED，
//! 不会被合成一条。
//!
//! watch 带 `resourceVersion=N` 时从日志里回放 N 之后的变更，再接着发新的；N 早于日志保留的范围
//! （或者这类资源那时还没被看过）时回 410 Expired，和 k8s 一样，客户端会重新 list。
use crate::k8s_api::View;
use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;

/// 日志最多留多少条变更。
const LOG_KEEP: usize = 20_000;

#[derive(Debug, Clone)]
pub struct Change {
    pub rv: u64,
    pub ty: &'static str,
    pub key: String,
    pub view: View,
}

struct Seen {
    hash: String,
    rv: u64,
    view: View,
}

#[derive(Default)]
struct Tracker {
    counter: u64,
    kinds: HashMap<String, (u64, HashMap<(String, String), Seen>)>,
    log: VecDeque<Change>,
    /// 日志里最早一条之前的版本号（更早的变更已经丢了）
    compacted: u64,
}

static T: Mutex<Option<Tracker>> = Mutex::new(None);

/// 正在被 watch 的资源类别（key → 打开的 watch 个数）。
static ACTIVE: Mutex<Option<HashMap<String, usize>>> = Mutex::new(None);

pub struct Watching(String);

impl Drop for Watching {
    fn drop(&mut self) {
        let mut g = ACTIVE.lock().unwrap();
        if let Some(m) = g.as_mut() {
            if let Some(n) = m.get_mut(&self.0) {
                *n -= 1;
                if *n == 0 {
                    m.remove(&self.0);
                }
            }
        }
    }
}

/// 开始 watch `key`；返回的值丢掉时结束。
pub fn watching(key: &str) -> Watching {
    *ACTIVE
        .lock()
        .unwrap()
        .get_or_insert_with(HashMap::new)
        .entry(key.to_string())
        .or_insert(0) += 1;
    Watching(key.to_string())
}

/// 现在有人在 watch 的资源类别。
pub fn active_keys() -> Vec<String> {
    ACTIVE
        .lock()
        .unwrap()
        .as_ref()
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default()
}

fn with<R>(f: impl FnOnce(&mut Tracker) -> R) -> R {
    let mut g = T.lock().unwrap();
    let t = g.get_or_insert_with(|| {
        let start = crate::state::unix_now() << 20;
        Tracker {
            counter: start,
            compacted: start,
            ..Default::default()
        }
    });
    f(t)
}

/// 把 JSON 里第一个 `"resourceVersion":"…"` 换成 `rv`。
fn patch_rv(json: &str, rv: impl std::fmt::Display) -> String {
    const K: &str = r#""resourceVersion":""#;
    match json.find(K) {
        Some(i) => {
            let start = i + K.len();
            match json[start..].find('"') {
                Some(end) => format!("{}{rv}{}", &json[..start], &json[start + end..]),
                None => json.to_string(),
            }
        }
        None => json.to_string(),
    }
}

/// 一类资源（`key`）的完整快照：分配版本号、记变更，返回版本号换好了的对象。
/// 进来的 `View.rv` 是内容哈希。
pub fn observe(key: &str, views: Vec<View>) -> Vec<View> {
    if crate::dryrun::active() {
        return peek(key, views);
    }
    with(|t| {
        let first = !t.kinds.contains_key(key);
        let counter = &mut t.counter;
        let (_, seen) = t
            .kinds
            .entry(key.to_string())
            .or_insert_with(|| (*counter, HashMap::new()));
        let mut out = Vec::with_capacity(views.len());
        let mut present = std::collections::HashSet::with_capacity(views.len());
        let mut changes = Vec::new();
        for v in views {
            let k = (v.ns.clone(), v.name.clone());
            present.insert(k.clone());
            match seen.get(&k) {
                Some(s) if s.hash == v.rv => out.push(s.view.clone()),
                old => {
                    *counter += 1;
                    let rv = *counter;
                    let ty = if old.is_some() { "MODIFIED" } else { "ADDED" };
                    let nv = View {
                        json: patch_rv(&v.json, rv),
                        rv: rv.to_string(),
                        ..v.clone()
                    };
                    if !first {
                        changes.push(Change {
                            rv,
                            ty,
                            key: key.to_string(),
                            view: nv.clone(),
                        });
                    }
                    seen.insert(
                        k,
                        Seen {
                            hash: v.rv,
                            rv,
                            view: nv.clone(),
                        },
                    );
                    out.push(nv);
                }
            }
        }
        let gone: Vec<(String, String)> = seen
            .keys()
            .filter(|k| !present.contains(*k))
            .cloned()
            .collect();
        for k in gone {
            if let Some(s) = seen.remove(&k) {
                *counter += 1;
                let rv = *counter;
                changes.push(Change {
                    rv,
                    ty: "DELETED",
                    key: key.to_string(),
                    view: View {
                        json: patch_rv(&s.view.json, rv),
                        rv: rv.to_string(),
                        ..s.view
                    },
                });
            }
        }
        if first {
            // 第一次看到这类资源：之前的变更不知道
            if let Some(e) = t.kinds.get_mut(key) {
                e.0 = t.counter;
            }
        }
        t.log.extend(changes);
        while t.log.len() > LOG_KEEP {
            if let Some(c) = t.log.pop_front() {
                t.compacted = c.rv;
            }
        }
        out
    })
}

/// dry run 的副本上算出的快照：只读，不分配版本号、不记变更。没变的对象用记下的版本号，
/// 改了的对象保留现在的版本号（和 Kubernetes 的 dry run 更新一样），新对象的版本号为空。
/// 变更日志里这类资源现在有几个对象（没看过时 None；API Priority and Fairness 估 list 的座位用）
pub fn count(key: &str) -> Option<usize> {
    with(|t| t.kinds.get(key).map(|(_, s)| s.len()))
}

pub(crate) fn peek(key: &str, views: Vec<View>) -> Vec<View> {
    with(|t| {
        let seen = t.kinds.get(key).map(|(_, s)| s);
        views
            .into_iter()
            .map(
                |v| match seen.and_then(|m| m.get(&(v.ns.clone(), v.name.clone()))) {
                    Some(s) if s.hash == v.rv => s.view.clone(),
                    Some(s) => View {
                        json: patch_rv(&v.json, s.rv),
                        rv: s.rv.to_string(),
                        ..v
                    },
                    None => View {
                        json: patch_rv(&v.json, ""),
                        rv: String::new(),
                        ..v
                    },
                },
            )
            .collect()
    })
}

/// 现在的全局版本号（list 的 resourceVersion）。
pub fn current() -> u64 {
    with(|t| t.counter)
}

/// `key` 这类资源在版本 `after` 之后的变更；`after` 太老（日志里已经没有了）时返回 Err(能用的最早版本)。
pub fn since(key: &str, after: u64) -> Result<Vec<Change>, u64> {
    with(|t| {
        let floor = t
            .kinds
            .get(key)
            .map(|(f, _)| *f)
            .unwrap_or(t.counter)
            .max(t.compacted);
        if after < floor {
            return Err(floor);
        }
        Ok(t.log
            .iter()
            .filter(|c| c.rv > after && c.key == key)
            .cloned()
            .collect())
    })
}

/// 对象现在的版本号（watch 回放时判断它在 `after` 时是否已经存在）。
pub fn rv_of(key: &str, ns: &str, name: &str) -> Option<u64> {
    with(|t| {
        t.kinds
            .get(key)?
            .1
            .get(&(ns.to_string(), name.to_string()))
            .map(|s| s.rv)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(name: &str, body: &str) -> View {
        let json =
            format!(r#"{{"metadata":{{"name":"{name}","resourceVersion":"0"}},"b":"{body}"}}"#);
        View {
            ns: "default".into(),
            name: name.into(),
            labels: vec![],
            rv: crate::json::fnv(&json).to_string(),
            json,
        }
    }

    #[test]
    fn dry_run_snapshots_change_nothing() {
        let key = "test/rv-dry";
        let a = observe(key, vec![v("a", "1")]);
        let rv_a = a[0].rv.clone();
        let before = current();
        let out = crate::dryrun::run(&Default::default(), &crate::new_state(), |_, _| {
            let out = observe(key, vec![v("a", "2"), v("b", "1")]);
            crate::api::Resp::json(200, format!("{}|{}", out[0].rv, out[1].rv))
        });
        // 改了的 a 保留现在的版本号，新的 b 没有版本号
        assert_eq!(out.body, format!("{rv_a}|"));
        assert!(since(key, before).unwrap().is_empty());
        // 之后的真快照照常：a 没变，b 也不存在
        let again = observe(key, vec![v("a", "1")]);
        assert_eq!(again[0].rv, rv_a);
        assert!(since(key, before).unwrap().is_empty());
    }

    #[test]
    fn versions_are_monotonic_and_changes_replay() {
        let key = "test/rv-things";
        let a = observe(key, vec![v("a", "1"), v("b", "1")]);
        let rv0: u64 = a[0].rv.parse().unwrap();
        assert!(a[0].json.contains(&format!(r#""resourceVersion":"{rv0}""#)));
        let list = current();
        // 内容不变：版本号不变
        let again = observe(key, vec![v("a", "1"), v("b", "1")]);
        assert_eq!(again[0].rv, a[0].rv);
        // 改 a、删 b、加 c
        let after = observe(key, vec![v("a", "2"), v("c", "1")]);
        assert!(after[0].rv.parse::<u64>().unwrap() > list);
        let ch = since(key, list).unwrap();
        let kinds: Vec<(&str, &str)> = ch.iter().map(|c| (c.ty, c.view.name.as_str())).collect();
        assert_eq!(kinds, [("MODIFIED", "a"), ("ADDED", "c"), ("DELETED", "b")]);
        assert!(ch.windows(2).all(|w| w[0].rv < w[1].rv));
        // 早于这类资源被看到的版本：410
        assert!(since(key, rv0 - 1000).is_err());
        assert_eq!(
            patch_rv(r#"{"x":1,"resourceVersion":"abc","y":2}"#, 7),
            r#"{"x":1,"resourceVersion":"7","y":2}"#
        );
    }
}
