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
//! watch 带 `resourceVersion=N` 时从日志里回放 N 之后的变更，再接着发新的。
//!
//! 持久的部分（watch 缓存）：每个对象现在的版本号和内容哈希、最近删掉的对象（墓碑）、计数器和每类资源
//! 开始被记录的版本号，经 `sync` 写进状态的 `watch_cache` 字段，随 `state.json` 持久化、随高可用复制；
//! akd 重启（`persist::load`）和换主副本（`ha::take_over`）时 `restore` 读回来，计数器接着往上数
//! （再取它和现在的 Unix 时间 × 2^20 的大者，没提交的版本号也不会被重复用）。重启前的 N 在内存的
//! 日志里没有，`since` 按缓存算出 N 之后的变化：版本号比 N 新的对象各一条（N 之后才创建的是 ADDED，
//! 否则 MODIFIED，中间的几次修改合成一条），N 之后删掉、N 时已经在的对象各一条 DELETED。
//! 只有 N 早于这类资源开始被记录的版本号、或者 N 之后删掉的对象已经从墓碑里挤出去了（最多留 `TOMB_KEEP`
//! 个）时才回 410 Expired，和 k8s 压缩以后一样。节点和事件不持久化（它们本身也不持久化，重启后都会变）。
use crate::json::{Json, Obj};
use crate::k8s_api::View;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Mutex;

/// 日志最多留多少条变更。
const LOG_KEEP: usize = 20_000;
/// 最多留多少个删掉的对象（墓碑）
const TOMB_KEEP: usize = 2_000;
/// 这些资源的版本号不持久化（对象本身也不持久化）
const VOLATILE: &[&str] = &["v1/nodes", "v1/events", "events.k8s.io/v1/events"];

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
    /// 对象创建时的版本号
    created: u64,
    /// 从持久的缓存读回来、还没再算过快照时是空的
    view: View,
}

#[derive(Default)]
struct KindLog {
    /// 这类资源开始被记录时的版本号（更早的版本号回 410）
    floor: u64,
    /// 内存的日志从这个版本号以后是全的（更早的按缓存算）
    log_floor: u64,
    seen: HashMap<(String, String), Seen>,
}

struct Tomb {
    key: String,
    rv: u64,
    created: u64,
    view: View,
}

#[derive(Default)]
struct Tracker {
    counter: u64,
    kinds: HashMap<String, KindLog>,
    log: VecDeque<Change>,
    tombs: VecDeque<Tomb>,
    /// 挤出去的墓碑里最新的版本号：比它老的版本号按缓存也算不出删掉了什么
    tomb_floor: u64,
    /// 要写进状态的缓存记录（键 → 新值，None 是删掉）
    dirty: BTreeMap<String, Option<String>>,
    meta_dirty: bool,
}

static T: Mutex<Option<Tracker>> = Mutex::new(None);

fn obj_rec_key(key: &str, ns: &str, name: &str) -> String {
    format!("o|{key}|{ns}|{name}")
}

fn tomb_rec_key(rv: u64) -> String {
    format!("t|{rv:020}")
}

fn persistent(key: &str) -> bool {
    !VOLATILE.contains(&key)
}

fn obj_rec(s: &Seen) -> String {
    Obj::new()
        .s("h", &s.hash)
        .n("rv", s.rv)
        .n("c", s.created)
        .finish()
}

/// 删掉的对象只存一个简短的样子（kind、apiVersion、metadata 的名字、命名空间、uid、标签、版本号）
fn stub_json(view: &View, rv: u64) -> String {
    let j = Json::parse(&view.json).unwrap_or(Json::Null);
    let m = j.get("metadata");
    let mut meta = Obj::new()
        .s("name", &view.name)
        .s("resourceVersion", &rv.to_string());
    if !view.ns.is_empty() {
        meta = meta.s("namespace", &view.ns);
    }
    if let Some(u) = m.and_then(|m| m.get("uid")).and_then(Json::str) {
        meta = meta.s("uid", u);
    }
    if !view.labels.is_empty() {
        meta = meta.raw("labels", &crate::k8s::labels_json(&view.labels));
    }
    let mut o = Obj::new();
    for k in ["kind", "apiVersion"] {
        if let Some(v) = j.get(k).and_then(Json::str) {
            o = o.s(k, v);
        }
    }
    o.raw("metadata", &meta.finish()).finish()
}

fn tomb_rec(t: &Tomb) -> String {
    Obj::new()
        .s("k", &t.key)
        .s("ns", &t.view.ns)
        .s("n", &t.view.name)
        .n("rv", t.rv)
        .n("c", t.created)
        .raw("j", &stub_json(&t.view, t.rv))
        .finish()
}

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
    let t = g.get_or_insert_with(|| Tracker {
        counter: crate::state::unix_now() << 20,
        ..Default::default()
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
    let keep = persistent(key);
    with(|t| {
        let first = !t.kinds.contains_key(key);
        let start = t.counter;
        let counter = &mut t.counter;
        let dirty = &mut t.dirty;
        let kl = t.kinds.entry(key.to_string()).or_insert_with(|| KindLog {
            floor: start,
            log_floor: start,
            seen: HashMap::new(),
        });
        let mut out = Vec::with_capacity(views.len());
        let mut present = std::collections::HashSet::with_capacity(views.len());
        let mut changes = Vec::new();
        let mut tombs = Vec::new();
        for v in views {
            let k = (v.ns.clone(), v.name.clone());
            present.insert(k.clone());
            match kl.seen.get_mut(&k) {
                Some(s) if s.hash == v.rv => {
                    if s.view.json.is_empty() {
                        // 从持久的缓存读回来的：内容没变，版本号接着用
                        s.view = View {
                            json: patch_rv(&v.json, s.rv),
                            rv: s.rv.to_string(),
                            ..v
                        };
                    }
                    out.push(s.view.clone())
                }
                old => {
                    *counter += 1;
                    let rv = *counter;
                    let ty = if old.is_some() { "MODIFIED" } else { "ADDED" };
                    let created = old.map(|s| s.created).unwrap_or(rv);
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
                    let seen = Seen {
                        hash: v.rv,
                        rv,
                        created,
                        view: nv.clone(),
                    };
                    if keep {
                        dirty.insert(obj_rec_key(key, &k.0, &k.1), Some(obj_rec(&seen)));
                    }
                    kl.seen.insert(k, seen);
                    out.push(nv);
                }
            }
        }
        let gone: Vec<(String, String)> = kl
            .seen
            .keys()
            .filter(|k| !present.contains(*k))
            .cloned()
            .collect();
        for k in gone {
            if let Some(s) = kl.seen.remove(&k) {
                *counter += 1;
                let rv = *counter;
                let view = if s.view.json.is_empty() {
                    // 读回来以后还没看到过就没了：只有名字（kind 和 apiVersion 不知道）
                    let stub = View {
                        ns: k.0.clone(),
                        name: k.1.clone(),
                        labels: Vec::new(),
                        json: String::new(),
                        rv: String::new(),
                    };
                    View {
                        json: stub_json(&stub, rv),
                        rv: rv.to_string(),
                        ..stub
                    }
                } else {
                    View {
                        json: patch_rv(&s.view.json, rv),
                        rv: rv.to_string(),
                        ..s.view
                    }
                };
                if keep {
                    dirty.insert(obj_rec_key(key, &k.0, &k.1), None);
                }
                changes.push(Change {
                    rv,
                    ty: "DELETED",
                    key: key.to_string(),
                    view: view.clone(),
                });
                tombs.push(Tomb {
                    key: key.to_string(),
                    rv,
                    created: s.created,
                    view,
                });
            }
        }
        if first {
            // 第一次看到这类资源：之前的变更不知道
            kl.floor = *counter;
            kl.log_floor = *counter;
            t.meta_dirty = true;
        }
        if *counter != start {
            t.meta_dirty = true;
        }
        for tb in tombs {
            if keep {
                t.dirty.insert(tomb_rec_key(tb.rv), Some(tomb_rec(&tb)));
            }
            t.tombs.push_back(tb);
        }
        while t.tombs.len() > TOMB_KEEP {
            if let Some(tb) = t.tombs.pop_front() {
                t.tomb_floor = t.tomb_floor.max(tb.rv);
                t.dirty.insert(tomb_rec_key(tb.rv), None);
                t.meta_dirty = true;
            }
        }
        t.log.extend(changes);
        while t.log.len() > LOG_KEEP {
            if let Some(c) = t.log.pop_front() {
                if let Some(k) = t.kinds.get_mut(&c.key) {
                    k.log_floor = k.log_floor.max(c.rv);
                }
            }
        }
        out
    })
}

/// 变更日志里这类资源现在有几个对象（没看过时 None；API Priority and Fairness 估 list 的座位用）
pub fn count(key: &str) -> Option<usize> {
    with(|t| t.kinds.get(key).map(|k| k.seen.len()))
}

/// dry run 的副本上算出的快照：只读，不分配版本号、不记变更。没变的对象用记下的版本号，
/// 改了的对象保留现在的版本号（和 Kubernetes 的 dry run 更新一样），新对象的版本号为空。
pub(crate) fn peek(key: &str, views: Vec<View>) -> Vec<View> {
    with(|t| {
        let seen = t.kinds.get(key).map(|k| &k.seen);
        views
            .into_iter()
            .map(
                |v| match seen.and_then(|m| m.get(&(v.ns.clone(), v.name.clone()))) {
                    Some(s) if s.hash == v.rv && !s.view.json.is_empty() => s.view.clone(),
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

/// `key` 这类资源在版本 `after` 之后的变更；`after` 太老（这类资源那时还没被记录，或者那之后删掉的对象
/// 已经不知道了）时返回 Err(能用的最早版本)。内存的日志里有的按日志回放；更早的（重启或换主副本以前的、
/// 日志里已经挤掉的）按缓存算：每个变过的对象一条，删掉的对象一条 DELETED。
pub fn since(key: &str, after: u64) -> Result<Vec<Change>, u64> {
    with(|t| {
        let Some(kl) = t.kinds.get(key) else {
            return if after < t.counter {
                Err(t.counter)
            } else {
                Ok(Vec::new())
            };
        };
        if after < kl.floor {
            return Err(kl.floor.max(t.tomb_floor));
        }
        if after >= kl.log_floor {
            return Ok(t
                .log
                .iter()
                .filter(|c| c.rv > after && c.key == key)
                .cloned()
                .collect());
        }
        if after < t.tomb_floor {
            return Err(t.tomb_floor);
        }
        let mut out: Vec<Change> = kl
            .seen
            .values()
            .filter(|s| s.rv > after && !s.view.json.is_empty())
            .map(|s| Change {
                rv: s.rv,
                ty: if s.created > after {
                    "ADDED"
                } else {
                    "MODIFIED"
                },
                key: key.to_string(),
                view: s.view.clone(),
            })
            .collect();
        out.extend(
            t.tombs
                .iter()
                .filter(|tb| tb.key == key && tb.rv > after && tb.created <= after)
                .map(|tb| Change {
                    rv: tb.rv,
                    ty: "DELETED",
                    key: key.to_string(),
                    view: tb.view.clone(),
                }),
        );
        out.sort_by_key(|c| c.rv);
        Ok(out)
    })
}

/// 对象现在的版本号（watch 回放时判断它在 `after` 时是否已经存在）。
pub fn rv_of(key: &str, ns: &str, name: &str) -> Option<u64> {
    with(|t| {
        t.kinds
            .get(key)?
            .seen
            .get(&(ns.to_string(), name.to_string()))
            .map(|s| s.rv)
    })
}

fn meta_json(t: &Tracker) -> String {
    let mut kinds: Vec<(&String, &KindLog)> =
        t.kinds.iter().filter(|(k, _)| persistent(k)).collect();
    kinds.sort_by(|a, b| a.0.cmp(b.0));
    let mut ko = Obj::new();
    for (k, kl) in kinds {
        ko = ko.n(k, kl.floor);
    }
    Obj::new()
        .n("counter", t.counter)
        .n("tombFloor", t.tomb_floor)
        .raw("kinds", &ko.finish())
        .finish()
}

/// 主副本：把新记下的缓存记录写进状态（之后随 `state.json` 写盘、随高可用复制）。
pub fn sync(s: &mut crate::state::State) {
    if !s.is_leader() || crate::dryrun::active() {
        return;
    }
    let (dirty, meta) = with(|t| {
        let meta = std::mem::take(&mut t.meta_dirty).then(|| meta_json(t));
        (std::mem::take(&mut t.dirty), meta)
    });
    for (k, v) in dirty {
        match v {
            Some(v) => {
                if s.watch_cache.get(&k) != Some(&v) {
                    s.watch_cache.insert(k, v);
                }
            }
            None => {
                if s.watch_cache.contains_key(&k) {
                    s.watch_cache.remove(&k);
                }
            }
        }
    }
    if let Some(m) = meta {
        s.watch_cache.insert("m".into(), m);
    }
}

/// 启动和接手主副本时：从状态里的缓存记录恢复。缓存里有的资源类别整个换成记录里的（版本号、创建时的版本号、
/// 墓碑），内存的日志从现在开始；计数器接着往上数。
pub fn restore(s: &crate::state::State) {
    let parse = |k: &str| s.watch_cache.get(k).and_then(|v| Json::parse(v).ok());
    let meta = parse("m");
    let mut kinds: HashMap<String, KindLog> = HashMap::new();
    if let Some(m) = meta
        .as_ref()
        .and_then(|m| m.get("kinds"))
        .and_then(Json::obj)
    {
        for (k, f) in m {
            kinds.insert(
                k.clone(),
                KindLog {
                    floor: f.u64().unwrap_or(0),
                    ..Default::default()
                },
            );
        }
    }
    let mut tombs = Vec::new();
    for (k, v) in s.watch_cache.iter() {
        let Ok(j) = Json::parse(v) else { continue };
        if let Some(rest) = k.strip_prefix("o|") {
            let mut p = rest.rsplitn(3, '|');
            let (Some(name), Some(ns), Some(key)) = (p.next(), p.next(), p.next()) else {
                continue;
            };
            let rv = j.get("rv").and_then(Json::u64).unwrap_or(0);
            kinds.entry(key.to_string()).or_default().seen.insert(
                (ns.to_string(), name.to_string()),
                Seen {
                    hash: j.get("h").and_then(Json::str).unwrap_or("").to_string(),
                    rv,
                    created: j.get("c").and_then(Json::u64).unwrap_or(rv),
                    view: View {
                        ns: ns.to_string(),
                        name: name.to_string(),
                        labels: Vec::new(),
                        json: String::new(),
                        rv: rv.to_string(),
                    },
                },
            );
        } else if k.starts_with("t|") {
            let st = |f: &str| j.get(f).and_then(Json::str).unwrap_or("").to_string();
            let rv = j.get("rv").and_then(Json::u64).unwrap_or(0);
            let json = j.get("j").map(|x| x.to_string()).unwrap_or_default();
            let labels = j
                .at(&["j", "metadata", "labels"])
                .map(|l| crate::k8s::labels_of(Some(l)))
                .unwrap_or_default();
            tombs.push(Tomb {
                key: st("k"),
                rv,
                created: j.get("c").and_then(Json::u64).unwrap_or(0),
                view: View {
                    ns: st("ns"),
                    name: st("n"),
                    labels,
                    json,
                    rv: rv.to_string(),
                },
            });
        }
    }
    let counter_p = meta
        .as_ref()
        .and_then(|m| m.get("counter"))
        .and_then(Json::u64)
        .unwrap_or(0);
    let tomb_floor_p = meta
        .as_ref()
        .and_then(|m| m.get("tombFloor"))
        .and_then(Json::u64)
        .unwrap_or(0);
    tombs.sort_by_key(|t| t.rv);
    with(|t| {
        // 计数器只往上走：比上次记下的、内存里的、现在的时间 × 2^20 都大
        t.counter = t
            .counter
            .max(counter_p + 1)
            .max(crate::state::unix_now() << 20);
        let now = t.counter;
        t.tomb_floor = t.tomb_floor.max(tomb_floor_p);
        t.tombs.retain(|tb| !kinds.contains_key(&tb.key));
        t.log.retain(|c| !kinds.contains_key(&c.key));
        for (k, mut kl) in kinds {
            if kl.floor == 0 {
                kl.floor = now;
            }
            kl.log_floor = now;
            t.kinds.insert(k, kl);
        }
        let mut all: Vec<Tomb> = t.tombs.drain(..).chain(tombs).collect();
        all.sort_by_key(|tb| tb.rv);
        t.tombs = all.into();
        // 状态里已经有这些记录了：不用再写
        t.dirty.retain(|k, _| !s.watch_cache.contains_key(k));
        t.meta_dirty = true;
    });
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
    fn resource_versions_survive_a_restart() {
        let key = "test/rv-persist";
        let first = observe(key, vec![v("a", "1"), v("b", "1"), v("d", "1")]);
        let rv_d = first[2].rv.clone();
        let listed = current();
        let mut st = crate::state::State::default();
        sync(&mut st);
        assert!(st
            .watch_cache
            .keys()
            .any(|k| k.starts_with("o|test/rv-persist|")));
        // 重启：缓存从状态里读回来，这类资源的内存日志从头开始
        restore(&st);
        assert!(current() > listed);
        let after = observe(key, vec![v("a", "2"), v("c", "1"), v("d", "1")]);
        // 没变的对象版本号不变
        assert_eq!(after[2].rv, rv_d);
        let ch = since(key, listed).unwrap();
        let kinds: Vec<(&str, &str)> = ch.iter().map(|c| (c.ty, c.view.name.as_str())).collect();
        assert_eq!(kinds, [("MODIFIED", "a"), ("ADDED", "c"), ("DELETED", "b")]);
        // 重启以前、这类资源开始记录以前的版本号：410
        let floor: u64 = first[0].rv.parse::<u64>().unwrap() - 1;
        assert!(since(key, floor - 1).is_err());
        // 墓碑和对象记录都写进了状态
        sync(&mut st);
        assert!(st.watch_cache.keys().any(|k| k.starts_with("t|")));
        assert!(!st.watch_cache.contains_key("o|test/rv-persist|default|b"));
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
