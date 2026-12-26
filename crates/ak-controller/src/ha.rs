//! 控制面高可用：多个 akd 副本用 Raft（`raft.rs`）复制状态。
//!
//! - 状态机就是控制面的状态（和 `state.json` 同一格式的快照）。日志里的每一条是“上一条之后状态的
//!   变化”：主副本把当前快照和日志末尾那一版的差异记成一条（哪些顶层字段变了，列表类的字段按对象的
//!   身份只带变了的对象和新的顺序，再带上结果的哈希）；日志的第一条是完整状态。所有副本按同样的顺序
//!   应用同样的条目，应用后核对哈希，所以每一条提交过的条目在所有副本上得到同样的状态。
//! - Raft 的部分都在 `raft.rs`：任期、投票（只投给日志不比自己旧的候选者）、AppendEntries 的日志
//!   匹配和冲突截断、只按本任期的条目推进提交（论文图 8）、新主副本上任先追加一条空条目、日志压缩和
//!   InstallSnapshot。这里负责网络（副本之间 `POST /ha/raft`，带 `X-AK-HA-Token`）、计时（心跳
//!   200 ms，选举超时 1.5–3 秒随机）和磁盘：每个副本的数据目录下 `raft/meta.json`（任期、投票）、
//!   `raft/log.jsonl`（日志，每条一行，追加后 fsync）、`raft/snapshot.json`（压缩到哪一条和那时的状态）。
//!   回答任何消息之前先把任期、投票和日志写盘。
//! - 主副本：API 的写请求处理完以后把状态变化追加成一条日志，等它提交（多数副本写盘确认）才回复；
//!   2 秒内提交不了就回 503（这次写入可能生效也可能不生效，和 etcd 超时一样）。调度器绑好的 Pod 等
//!   包含这次绑定的条目提交以后才把 RUN 发给节点（`State::held_runs`）。控制器和调度器的其他改动每次
//!   心跳追加一条。主副本的内存状态可以跑在已提交的状态前面；退位时丢掉没提交的部分，回到已提交的状态。
//! - 跟随者只应用已提交的条目，内存状态总是已提交的状态。
//! - 读：主副本在最近 1 秒内联系上多数副本（比最短的选举超时短）才直接回答读请求，否则先发一轮心跳
//!   确认自己还是主副本，确认不了回 503（租约读）。
//! - 主副本连续 3 秒联系不上多数副本时自己退位。只有主副本运行调度器和控制器、接受节点连接；跟随者
//!   把 API 请求转发给主副本，节点连到跟随者时被拒绝（`REJECT reason=not-leader`）。
use crate::json::{Json, Obj};
use crate::raft::{Entry, Msg, Raft};
use crate::state::State;
use crate::Shared;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

pub use crate::raft::Role;

const HEARTBEAT: Duration = Duration::from_millis(200);
const QUORUM_LOST: Duration = Duration::from_secs(3);
const SYNC_WAIT: Duration = Duration::from_secs(2);
/// 租约读：最近这么久联系上多数副本就直接回答读请求（比最短的选举超时 1.5 秒短）
const READ_LEASE: Duration = Duration::from_millis(1000);
/// 内存里的日志超过这么多条就压缩成快照
const COMPACT_AT: usize = 128;

#[derive(Debug, Clone)]
pub struct HaConfig {
    /// 本副本的编号
    pub id: u64,
    /// 所有副本（包括自己）：编号 → API 地址
    pub peers: Vec<(u64, String)>,
    /// 副本之间互相调用 /ha/* 用的共享令牌
    pub token: String,
    pub dir: Option<PathBuf>,
}

impl Role {
    pub fn name(self) -> &'static str {
        match self {
            Role::Follower => "follower",
            Role::Candidate => "candidate",
            Role::Leader => "leader",
        }
    }
}

#[derive(Debug)]
pub struct HaState {
    pub cfg: HaConfig,
    pub raft: Raft,
    /// 和 raft.role 一样（每次处理完消息同步一次）
    pub role: Role,
    heard: Instant,
    timeout: Duration,
    /// 主副本：每个副本最后一次回答的时间
    contact: BTreeMap<u64, Instant>,
    leader_since: Instant,
    /// 状态机在 raft.applied 时的样子（JSON 和文本）
    applied_json: Json,
    applied_text: String,
    /// 主副本：日志末尾那一条之后的状态
    tip_json: Json,
    tip_text: String,
    was_leader: bool,
    /// 主副本：最近一次给每个副本发快照的时间
    snap_sent: BTreeMap<u64, Instant>,
    /// 统计：发了多少次快照 / 日志条目，各多少字节
    pub sent_full: u64,
    pub sent_delta: u64,
    pub bytes_full: u64,
    pub bytes_delta: u64,
}

impl HaState {
    pub fn new(cfg: HaConfig) -> HaState {
        let peers = cfg.peers.iter().map(|(i, _)| *i).collect();
        let mut h = HaState {
            raft: Raft::new(cfg.id, peers),
            cfg,
            role: Role::Follower,
            heard: Instant::now(),
            timeout: Duration::ZERO,
            contact: BTreeMap::new(),
            leader_since: Instant::now(),
            applied_json: Json::Null,
            applied_text: String::new(),
            tip_json: Json::Null,
            tip_text: String::new(),
            was_leader: false,
            snap_sent: BTreeMap::new(),
            sent_full: 0,
            sent_delta: 0,
            bytes_full: 0,
            bytes_delta: 0,
        };
        h.reset_timeout();
        if let Err(e) = h.load() {
            eprintln!("[ha] could not read the raft log: {e}");
        }
        h
    }

    fn reset_timeout(&mut self) {
        // 1.5–3 秒之间随机，避免大家同时发起选举
        let mut b = [0u8; 2];
        let _ = ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut b);
        let jitter = u16::from_le_bytes(b) as u64 % 1500;
        self.timeout = Duration::from_millis(1500 + jitter);
        self.heard = Instant::now();
    }

    pub fn leader(&self) -> Option<u64> {
        self.raft.leader
    }

    pub fn leader_api(&self) -> Option<String> {
        let l = self.raft.leader?;
        self.cfg
            .peers
            .iter()
            .find(|(id, _)| *id == l)
            .map(|(_, a)| a.clone())
    }

    fn majority_contact(&self, within: Duration) -> bool {
        let fresh = self
            .contact
            .values()
            .filter(|t| t.elapsed() <= within)
            .count();
        fresh + 1 >= self.raft.majority()
    }

    // ---------------------------------------------------------------- 磁盘

    fn raft_dir(&self) -> Option<PathBuf> {
        self.cfg.dir.as_ref().map(|d| d.join("raft"))
    }

    fn load(&mut self) -> Result<(), String> {
        let Some(dir) = self.raft_dir() else {
            return Ok(());
        };
        if let Ok(t) = std::fs::read_to_string(dir.join("meta.json")) {
            let j = Json::parse(&t)?;
            self.raft.term = j.get("term").and_then(Json::u64).unwrap_or(0);
            self.raft.voted_for = j.get("voted_for").and_then(Json::u64);
        }
        if let Ok(t) = std::fs::read_to_string(dir.join("snapshot.json")) {
            let j = Json::parse(&t)?;
            let index = j.get("index").and_then(Json::u64).unwrap_or(0);
            let data = j.get("data").and_then(Json::str).unwrap_or("").to_string();
            self.raft.snap_index = index;
            self.raft.snap_term = j.get("term").and_then(Json::u64).unwrap_or(0);
            self.raft.commit = index;
            self.raft.applied = index;
            self.applied_json = Json::parse(&data).unwrap_or(Json::Null);
            self.applied_text = data.clone();
            self.raft.snap_data = data;
        }
        if let Ok(t) = std::fs::read_to_string(dir.join("log.jsonl")) {
            for line in t.lines() {
                // 写到一半崩溃的最后一行：丢掉
                let Ok(j) = Json::parse(line) else { break };
                let (Some(i), Some(term)) = (
                    j.get("i").and_then(Json::u64),
                    j.get("t").and_then(Json::u64),
                ) else {
                    break;
                };
                if i <= self.raft.snap_index {
                    continue;
                }
                if i != self.raft.last_index() + 1 {
                    break;
                }
                self.raft.log.push(Entry {
                    term,
                    data: j.get("d").and_then(Json::str).unwrap_or("").to_string(),
                });
            }
        }
        self.raft.persisted = self.raft.last_index();
        if self.raft.last_index() > 0 || self.raft.term > 0 {
            eprintln!(
                "[ha] replica {} read its raft log: term {}, snapshot at {}, {} entries",
                self.cfg.id,
                self.raft.term,
                self.raft.snap_index,
                self.raft.log.len()
            );
        }
        Ok(())
    }

    /// 按 raft 的脏标记写盘。回答消息、发出消息之前调用。
    fn persist(&mut self) {
        let r = &mut self.raft;
        let Some(dir) = self.cfg.dir.as_ref().map(|d| d.join("raft")) else {
            r.meta_dirty = false;
            r.snap_dirty = false;
            r.log_rewrite = false;
            r.persisted = r.last_index();
            return;
        };
        let _ = std::fs::create_dir_all(&dir);
        let line =
            |i: u64, e: &Entry| Obj::new().n("i", i).n("t", e.term).s("d", &e.data).finish() + "\n";
        let res = (|| -> std::io::Result<()> {
            if r.meta_dirty {
                let mut o = Obj::new().n("term", r.term);
                if let Some(v) = r.voted_for {
                    o = o.n("voted_for", v);
                }
                write_atomic(&dir.join("meta.json"), &o.finish())?;
                r.meta_dirty = false;
            }
            if r.snap_dirty {
                let o = Obj::new()
                    .n("index", r.snap_index)
                    .n("term", r.snap_term)
                    .s("data", &r.snap_data)
                    .finish();
                write_atomic(&dir.join("snapshot.json"), &o)?;
                r.snap_dirty = false;
            }
            if r.log_rewrite {
                let mut text = String::new();
                for (k, e) in r.log.iter().enumerate() {
                    text.push_str(&line(r.snap_index + 1 + k as u64, e));
                }
                write_atomic(&dir.join("log.jsonl"), &text)?;
                r.log_rewrite = false;
                r.persisted = r.last_index();
            } else if r.persisted < r.last_index() {
                let mut text = String::new();
                for i in (r.persisted + 1).max(r.snap_index + 1)..=r.last_index() {
                    text.push_str(&line(i, r.entry(i).unwrap()));
                }
                let mut f = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(dir.join("log.jsonl"))?;
                f.write_all(text.as_bytes())?;
                f.sync_data()?;
                r.persisted = r.last_index();
            }
            Ok(())
        })();
        if let Err(e) = res {
            eprintln!("[ha] could not write the raft log: {e}");
        }
    }

    pub fn status_json(&self) -> String {
        let r = &self.raft;
        let mut o = Obj::new()
            .n("id", self.cfg.id)
            .s("role", self.role.name())
            .n("term", r.term)
            .n("commitIndex", r.commit)
            .n("lastApplied", r.applied)
            .n("lastIndex", r.last_index())
            .n("logLength", r.log.len() as u64)
            .n("snapshotIndex", r.snap_index)
            .n("replicas", self.cfg.peers.len() as u64)
            .raw(
                "replication",
                &Obj::new()
                    .n("fullSnapshots", self.sent_full)
                    .n("fullBytes", self.bytes_full)
                    .n("deltas", self.sent_delta)
                    .n("deltaBytes", self.bytes_delta)
                    .n("logEntries", r.log.len() as u64)
                    .finish(),
            );
        if self.role == Role::Leader {
            let m = Obj::new();
            let m = self
                .cfg
                .peers
                .iter()
                .fold(m, |m, (p, _)| m.n(&p.to_string(), r.match_of(*p)));
            o = o.raw("matchIndex", &m.finish());
        }
        if let Some(l) = r.leader {
            o = o.n("leader", l);
        }
        o.finish()
    }
}

fn write_atomic(path: &std::path::Path, text: &str) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)
}

// ------------------------------------------------------------------ 状态替换

/// 用一份快照整体替换状态，保留本地才有的东西（认证配置、高可用状态、节点连接、事件）。
fn apply_snapshot(s: &mut State, snap: &str) -> Result<(), String> {
    let mut fresh = State::default();
    crate::persist::restore(&mut fresh, snap)?;
    fresh.auth = std::mem::take(&mut s.auth);
    fresh.ha = s.ha.take();
    fresh.nodes = std::mem::take(&mut s.nodes);
    fresh.events = std::mem::take(&mut s.events);
    fresh.dns_port = s.dns_port;
    fresh.copy_counters_from(s);
    *s = fresh;
    Ok(())
}

/// 启动时：日志压缩过的副本先从快照恢复状态（`state.json` 可能是主副本没提交的状态）。
pub fn boot(st: &Shared) {
    let mut s = st.lock().unwrap();
    let text = match s.ha.as_ref() {
        Some(h) if !h.applied_text.is_empty() => h.applied_text.clone(),
        _ => return,
    };
    if let Err(e) = apply_snapshot(&mut s, &text) {
        eprintln!("[ha] could not restore the raft snapshot: {e}");
    }
}

/// 把一条日志的内容（差异）应用到 `cur` 上，核对哈希。空条目不变。
fn apply_entry(cur: &Json, data: &str) -> Result<Option<Json>, String> {
    if data.is_empty() {
        return Ok(None);
    }
    let d = Json::parse(data).map_err(|e| format!("bad entry: {e}"))?;
    let new = apply_delta(cur, &d)?;
    let want = d.get("hash").and_then(Json::str).unwrap_or("");
    if format!("{:016x}", crate::json::fnv(&new.to_string())) != want {
        return Err("state after the entry does not match the leader's".into());
    }
    Ok(Some(new))
}

/// 每次 raft 状态变化以后：写盘，应用已提交的条目，处理当选和退位，必要时压缩日志。
fn after(s: &mut State) {
    let Some(h) = s.ha.as_mut() else { return };
    h.persist();
    if h.raft.heard {
        h.raft.heard = false;
        h.reset_timeout();
    }
    // 已提交的条目应用到状态机
    let mut changed = false;
    if let Some(data) = h.raft.installed.take() {
        h.applied_json = Json::parse(&data).unwrap_or(Json::Null);
        h.applied_text = data;
        changed = true;
        eprintln!(
            "[ha] replica {} installed a snapshot at {}",
            h.cfg.id, h.raft.snap_index
        );
    }
    for (i, e) in h.raft.take_apply() {
        match apply_entry(&h.applied_json, &e.data) {
            Ok(Some(j)) => {
                h.applied_json = j;
                changed = true;
            }
            Ok(None) => {}
            Err(err) => {
                eprintln!(
                    "[ha] replica {} cannot apply entry {i}: {err}; asking for a snapshot",
                    h.cfg.id
                );
                h.raft.applied = i - 1;
                h.raft.force_snapshot();
                break;
            }
        }
    }
    if changed {
        h.applied_text = h.applied_json.to_string();
    }
    let leader = h.raft.role == Role::Leader;
    h.role = h.raft.role;
    if leader && !h.was_leader {
        // 当选：日志末尾的状态（已应用的加上前任留下、还没提交的条目）就是新的内存状态
        let mut tip = h.applied_json.clone();
        for i in h.raft.applied + 1..=h.raft.last_index() {
            let data = h.raft.entry(i).map(|e| e.data.clone()).unwrap_or_default();
            match apply_entry(&tip, &data) {
                Ok(Some(j)) => tip = j,
                Ok(None) => {}
                Err(e) => eprintln!("[ha] entry {i} in the log does not apply: {e}"),
            }
        }
        h.tip_text = if tip == Json::Null {
            String::new()
        } else {
            tip.to_string()
        };
        h.tip_json = tip;
        h.leader_since = Instant::now();
        h.contact.clear();
        h.was_leader = true;
        eprintln!(
            "[ha] replica {} is the leader (term {}, log at {}, committed {})",
            h.cfg.id,
            h.raft.term,
            h.raft.last_index(),
            h.raft.commit
        );
        let text = h.tip_text.clone();
        if !text.is_empty() {
            if let Err(e) = apply_snapshot(s, &text) {
                eprintln!("[ha] could not load the log's state: {e}");
            }
        }
    } else if !leader && h.was_leader {
        // 退位：丢掉没提交的改动，回到已提交的状态
        h.was_leader = false;
        h.tip_json = Json::Null;
        h.tip_text.clear();
        eprintln!(
            "[ha] replica {} steps down (term {})",
            h.cfg.id, h.raft.term
        );
        let text = h.applied_text.clone();
        s.held_runs.clear();
        if !text.is_empty() {
            let _ = apply_snapshot(s, &text);
        }
    } else if !leader && changed {
        let text = h.applied_text.clone();
        if let Err(e) = apply_snapshot(s, &text) {
            eprintln!("[ha] could not apply the committed state: {e}");
        }
    }
    // 日志太长、或者有副本要完整快照：压缩到已应用的那一条
    let Some(h) = s.ha.as_mut() else { return };
    let r = &h.raft;
    if (r.log.len() > COMPACT_AT || r.snap_wanted)
        && r.applied > r.snap_index
        && !h.applied_text.is_empty()
    {
        let (at, text) = (h.raft.applied, h.applied_text.clone());
        h.raft.compact(at, text);
        h.persist();
    }
}

/// 主副本：当前状态和日志末尾的状态不一样时，把变化追加成一条日志，返回它的下标。
fn propose_state(s: &mut State) -> Option<u64> {
    let snap = crate::persist::snapshot(s);
    let h = s.ha.as_mut()?;
    if h.raft.role != Role::Leader || snap == h.tip_text {
        return None;
    }
    let new = Json::parse(&snap).ok()?;
    let idx = h.raft.last_index() + 1;
    let data = delta(&h.tip_json, &new, idx - 1, idx);
    let i = h.raft.propose(data)?;
    h.tip_json = new;
    h.tip_text = snap;
    Some(i)
}

// ------------------------------------------------------------------ 差异日志

/// 列表里对象的身份：`id`，或者 `meta` 的命名空间/名字，或者 `name`。
fn elem_key(e: &Json) -> Option<String> {
    if let Some(id) = e.get("id").and_then(Json::u64) {
        return Some(format!("#{id}"));
    }
    if let Some(m) = e.get("meta") {
        let ns = m.get("namespace").and_then(Json::str).unwrap_or("");
        let name = m.get("name").and_then(Json::str)?;
        return Some(format!("{ns}/{name}"));
    }
    e.get("name").and_then(Json::str).map(|n| format!("n:{n}"))
}

/// 列表能不能按身份做差异：每个元素都有身份，而且不重复
fn keyed(a: &[Json]) -> Option<Vec<String>> {
    let keys: Vec<String> = a.iter().map(elem_key).collect::<Option<_>>()?;
    let uniq: BTreeSet<&String> = keys.iter().collect();
    (uniq.len() == keys.len()).then_some(keys)
}

/// 两版快照之间的差异。
pub fn delta(old: &Json, new: &Json, base: u64, seq: u64) -> String {
    let (Some(o), Some(n)) = (old.obj(), new.obj()) else {
        return Obj::new()
            .n("base", base)
            .n("seq", seq)
            .s(
                "hash",
                &format!("{:016x}", crate::json::fnv(&new.to_string())),
            )
            .raw("replace", &new.to_string())
            .finish();
    };
    let mut set = Obj::new();
    let mut arrays = Obj::new();
    let keys: Vec<String> = n.iter().map(|(k, _)| k.clone()).collect();
    for (k, v) in n {
        let prev = o.iter().find(|(ok, _)| ok == k).map(|x| &x.1);
        if prev == Some(v) {
            continue;
        }
        match (prev.and_then(Json::arr), v.arr()) {
            (Some(pa), Some(na)) if keyed(pa).is_some() && keyed(na).is_some() => {
                let pk = keyed(pa).unwrap();
                let nk = keyed(na).unwrap();
                let mut up = Obj::new();
                for (key, e) in nk.iter().zip(na) {
                    let same = pk
                        .iter()
                        .position(|x| x == key)
                        .is_some_and(|i| &pa[i] == e);
                    if !same {
                        up = up.raw(key, &e.to_string());
                    }
                }
                arrays = arrays.raw(
                    k,
                    &Obj::new()
                        .raw("order", &crate::json::str_arr(&nk))
                        .raw("up", &up.finish())
                        .finish(),
                );
            }
            _ => set = set.raw(k, &v.to_string()),
        }
    }
    Obj::new()
        .n("base", base)
        .n("seq", seq)
        .s(
            "hash",
            &format!("{:016x}", crate::json::fnv(&new.to_string())),
        )
        .raw("keys", &crate::json::str_arr(&keys))
        .raw("set", &set.finish())
        .raw("arrays", &arrays.finish())
        .finish()
}

/// 跟随者：把一条差异应用到上一版快照上。
pub fn apply_delta(old: &Json, d: &Json) -> Result<Json, String> {
    if let Some(r) = d.get("replace") {
        return Ok(r.clone());
    }
    let o = old.obj().ok_or("snapshot is not an object")?;
    let set = d.get("set").and_then(Json::obj).unwrap_or(&[]);
    let arrays = d.get("arrays").and_then(Json::obj).unwrap_or(&[]);
    let mut out = Vec::new();
    for k in d
        .get("keys")
        .and_then(Json::arr)
        .ok_or("delta without keys")?
    {
        let k = k.str().ok_or("bad key")?;
        let prev = o.iter().find(|(ok, _)| ok == k).map(|x| &x.1);
        let v = if let Some((_, v)) = set.iter().find(|(sk, _)| sk == k) {
            v.clone()
        } else if let Some((_, a)) = arrays.iter().find(|(ak, _)| ak == k) {
            let pa = prev.and_then(Json::arr).ok_or("delta for a missing list")?;
            let pk = keyed(pa).ok_or("list is not keyed")?;
            let up = a.get("up").and_then(Json::obj).unwrap_or(&[]);
            let mut items = Vec::new();
            for key in a
                .get("order")
                .and_then(Json::arr)
                .ok_or("delta without order")?
            {
                let key = key.str().ok_or("bad element key")?;
                let e = match up.iter().find(|(uk, _)| uk == key) {
                    Some((_, e)) => e.clone(),
                    None => pk
                        .iter()
                        .position(|x| x == key)
                        .map(|i| pa[i].clone())
                        .ok_or_else(|| format!("delta refers to a missing element {key}"))?,
                };
                items.push(e);
            }
            Json::Arr(items)
        } else {
            prev.cloned()
                .ok_or_else(|| format!("delta refers to a missing field {k}"))?
        };
        out.push((k.to_string(), v));
    }
    Ok(Json::Obj(out))
}

// ------------------------------------------------------------------ 消息编码

fn entries_json(es: &[Entry]) -> String {
    crate::json::arr(
        es.iter()
            .map(|e| Obj::new().n("t", e.term).s("d", &e.data).finish()),
    )
}

pub fn encode(m: &Msg) -> String {
    match m {
        Msg::Vote {
            term,
            from,
            last_index,
            last_term,
        } => Obj::new()
            .s("type", "vote")
            .n("term", *term)
            .n("from", *from)
            .n("last_index", *last_index)
            .n("last_term", *last_term)
            .finish(),
        Msg::VoteResp {
            term,
            from,
            granted,
        } => Obj::new()
            .s("type", "vote_resp")
            .n("term", *term)
            .n("from", *from)
            .b("granted", *granted)
            .finish(),
        Msg::Append {
            term,
            from,
            prev_index,
            prev_term,
            entries,
            commit,
        } => Obj::new()
            .s("type", "append")
            .n("term", *term)
            .n("from", *from)
            .n("prev_index", *prev_index)
            .n("prev_term", *prev_term)
            .raw("entries", &entries_json(entries))
            .n("commit", *commit)
            .finish(),
        Msg::AppendResp {
            term,
            from,
            ok,
            match_index,
            hint,
            need_snap,
        } => Obj::new()
            .s("type", "append_resp")
            .n("term", *term)
            .n("from", *from)
            .b("ok", *ok)
            .n("match_index", *match_index)
            .n("hint", *hint)
            .b("need_snap", *need_snap)
            .finish(),
        Msg::Snap {
            term,
            from,
            index,
            snap_term,
            data,
        } => Obj::new()
            .s("type", "snap")
            .n("term", *term)
            .n("from", *from)
            .n("index", *index)
            .n("snap_term", *snap_term)
            .s("data", data)
            .finish(),
        Msg::SnapResp { term, from, index } => Obj::new()
            .s("type", "snap_resp")
            .n("term", *term)
            .n("from", *from)
            .n("index", *index)
            .finish(),
    }
}

pub fn decode(j: &Json) -> Result<Msg, String> {
    let n = |k: &str| j.get(k).and_then(Json::u64).unwrap_or(0);
    let b = |k: &str| j.get(k).and_then(Json::bool).unwrap_or(false);
    let (term, from) = (n("term"), n("from"));
    Ok(match j.get("type").and_then(Json::str).unwrap_or("") {
        "vote" => Msg::Vote {
            term,
            from,
            last_index: n("last_index"),
            last_term: n("last_term"),
        },
        "vote_resp" => Msg::VoteResp {
            term,
            from,
            granted: b("granted"),
        },
        "append" => Msg::Append {
            term,
            from,
            prev_index: n("prev_index"),
            prev_term: n("prev_term"),
            entries: j
                .get("entries")
                .and_then(Json::arr)
                .unwrap_or(&[])
                .iter()
                .map(|e| Entry {
                    term: e.get("t").and_then(Json::u64).unwrap_or(0),
                    data: e.get("d").and_then(Json::str).unwrap_or("").to_string(),
                })
                .collect(),
            commit: n("commit"),
        },
        "append_resp" => Msg::AppendResp {
            term,
            from,
            ok: b("ok"),
            match_index: n("match_index"),
            hint: n("hint"),
            need_snap: b("need_snap"),
        },
        "snap" => Msg::Snap {
            term,
            from,
            index: n("index"),
            snap_term: n("snap_term"),
            data: j.get("data").and_then(Json::str).unwrap_or("").to_string(),
        },
        "snap_resp" => Msg::SnapResp {
            term,
            from,
            index: n("index"),
        },
        t => return Err(format!("unknown raft message {t:?}")),
    })
}

// ------------------------------------------------------------------ 副本之间的 HTTP

fn post(
    addr: &str,
    path: &str,
    token: &str,
    body: &str,
    timeout: Duration,
) -> Result<Json, String> {
    let sa: std::net::SocketAddr = addr
        .parse()
        .map_err(|_| format!("bad peer address {addr}"))?;
    let mut s = TcpStream::connect_timeout(&sa, timeout).map_err(|e| e.to_string())?;
    s.set_read_timeout(Some(timeout)).ok();
    s.set_write_timeout(Some(timeout)).ok();
    write!(
        s,
        "POST {path} HTTP/1.1\r\nHost: {addr}\r\nX-AK-HA-Token: {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .map_err(|e| e.to_string())?;
    s.write_all(body.as_bytes()).map_err(|e| e.to_string())?;
    let mut resp = Vec::new();
    s.read_to_end(&mut resp).map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&resp);
    let body = text
        .split_once("\r\n\r\n")
        .map(|x| x.1)
        .ok_or("malformed response")?;
    Json::parse(body)
}

fn token_ok(h: &HaState, got: Option<&str>) -> bool {
    let want = &h.cfg.token;
    got.is_some_and(|g| {
        g.len() == want.len()
            && g.bytes()
                .zip(want.bytes())
                .fold(0u8, |a, (x, y)| a | (x ^ y))
                == 0
    })
}

/// `/ha/*` 请求：Raft 消息（`POST /ha/raft`，回答是要回给发送方的消息列表）和状态（`GET /ha/status`）。
pub fn handle(
    st: &Shared,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: &str,
) -> (u16, String) {
    let mut s = st.lock().unwrap();
    let Some(h) = s.ha.as_mut() else {
        return (
            404,
            r#"{"message":"high availability is not enabled"}"#.into(),
        );
    };
    if path == "/ha/status" && method == "GET" {
        return (200, h.status_json());
    }
    if !token_ok(h, token) {
        return (401, r#"{"message":"bad replica token"}"#.into());
    }
    if path != "/ha/raft" || method != "POST" {
        return (404, r#"{"message":"not found"}"#.into());
    }
    let Ok(m) = Json::parse(body)
        .map_err(|e| e.to_string())
        .and_then(|j| decode(&j))
    else {
        return (400, r#"{"message":"bad raft message"}"#.into());
    };
    let out = h.raft.step(m);
    // 先写盘再回答
    after(&mut s);
    (200, crate::json::arr(out.iter().map(|(_, m)| encode(m))))
}

// ------------------------------------------------------------------ 发消息

/// 要发出去的消息：快照每个副本 3 秒内只发一份（对方没回答前不重复发整份状态），记统计。
fn admit(h: &mut HaState, msgs: Vec<(u64, Msg)>) -> Vec<(u64, Msg)> {
    let mut out = Vec::new();
    for (to, m) in msgs {
        if matches!(m, Msg::Snap { .. }) {
            if h.snap_sent
                .get(&to)
                .is_some_and(|t| t.elapsed() < Duration::from_secs(3))
            {
                continue;
            }
            h.snap_sent.insert(to, Instant::now());
        }
        count_sent(h, &m);
        out.push((to, m));
    }
    out
}

fn count_sent(h: &mut HaState, m: &Msg) {
    match m {
        Msg::Snap { data, .. } => {
            h.sent_full += 1;
            h.bytes_full += data.len() as u64;
        }
        Msg::Append { entries, .. } if !entries.is_empty() => {
            h.sent_delta += entries.len() as u64;
            h.bytes_delta += entries.iter().map(|e| e.data.len() as u64).sum::<u64>();
        }
        _ => {}
    }
}

/// 把消息发出去，处理回答（回答可能带出新的消息，接着发），直到 `done` 成立、没有消息在路上或者到期。
fn drive(
    st: &Shared,
    msgs: Vec<(u64, Msg)>,
    deadline: Instant,
    done: impl Fn(&HaState) -> bool,
) -> bool {
    let (peers, token, msgs) = {
        let mut s = st.lock().unwrap();
        let Some(h) = s.ha.as_mut() else { return false };
        let msgs = admit(h, msgs);
        (h.cfg.peers.clone(), h.cfg.token.clone(), msgs)
    };
    let (tx, rx) = mpsc::channel::<(u64, Result<Json, String>)>();
    let send = |to: u64, m: &Msg| {
        let Some(addr) = peers.iter().find(|(p, _)| *p == to).map(|(_, a)| a.clone()) else {
            return false;
        };
        let (tx, token, body) = (tx.clone(), token.clone(), encode(m));
        let wait = if matches!(m, Msg::Snap { .. }) {
            Duration::from_secs(10)
        } else {
            Duration::from_secs(2)
        };
        thread::spawn(move || {
            let _ = tx.send((to, post(&addr, "/ha/raft", &token, &body, wait)));
        });
        true
    };
    let mut inflight = 0usize;
    for (to, m) in &msgs {
        if send(*to, m) {
            inflight += 1;
        }
    }
    while inflight > 0 {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        let Ok((from, r)) = rx.recv_timeout(left) else {
            break;
        };
        inflight -= 1;
        let Ok(j) = r else { continue };
        let mut s = st.lock().unwrap();
        let Some(h) = s.ha.as_mut() else { return false };
        h.contact.insert(from, Instant::now());
        let mut out = Vec::new();
        for m in j.arr().unwrap_or(&[]).iter().filter_map(|x| decode(x).ok()) {
            if let Msg::SnapResp { .. } = m {
                h.snap_sent.remove(&from);
            }
            out.extend(h.raft.step(m));
        }
        after(&mut s);
        let Some(h) = s.ha.as_mut() else { return false };
        let out = admit(h, out);
        let ok = done(h);
        drop(s);
        if ok {
            return true;
        }
        for (to, m) in &out {
            if send(*to, m) {
                inflight += 1;
            }
        }
    }
    let s = st.lock().unwrap();
    s.ha.as_ref().is_some_and(&done)
}

/// 主副本：把当前状态的变化追加成一条日志并发给其他副本（没有变化时就是心跳）。
/// `wait` 时等到这一条提交（最多 2 秒），返回是否提交。
pub fn replicate(st: &Shared, wait: bool) -> bool {
    let (msgs, target, term) = {
        let mut s = st.lock().unwrap();
        if s.ha.as_ref().is_none_or(|h| h.raft.role != Role::Leader) {
            return false;
        }
        propose_state(&mut s);
        after(&mut s);
        let Some(h) = s.ha.as_mut() else { return false };
        if h.raft.role != Role::Leader {
            return false;
        }
        (h.raft.broadcast(), h.raft.last_index(), h.raft.term)
    };
    let committed = move |h: &HaState| {
        h.raft.role == Role::Leader && h.raft.term == term && h.raft.commit >= target
    };
    let deadline = Instant::now() + if wait { SYNC_WAIT } else { HEARTBEAT * 2 };
    let ok = drive(st, msgs, deadline, |h| wait && committed(h)) || {
        let s = st.lock().unwrap();
        s.ha.as_ref().is_some_and(committed)
    };
    let mut s = st.lock().unwrap();
    let Some(h) = s.ha.as_mut() else { return false };
    // 联系不上多数副本太久：退位，免得分区的两边各有一个主副本
    if h.raft.role == Role::Leader
        && !h.majority_contact(QUORUM_LOST)
        && h.leader_since.elapsed() > QUORUM_LOST
    {
        eprintln!("[ha] replica {} lost contact with a majority", h.cfg.id);
        h.raft.step_down();
        after(&mut s);
        return false;
    }
    ok
}

/// 读请求能不能在这个副本上直接回答：不是高可用、或者是主副本而且最近联系上了多数副本
/// （联系不上时先发一轮心跳确认）。
pub fn read_ok(st: &Shared) -> bool {
    {
        let s = st.lock().unwrap();
        match s.ha.as_ref() {
            None => return true,
            Some(h) if h.raft.role != Role::Leader => return false,
            Some(h) if h.majority_contact(READ_LEASE) => return true,
            _ => {}
        }
    }
    replicate(st, false);
    let s = st.lock().unwrap();
    s.ha.as_ref()
        .is_some_and(|h| h.raft.role == Role::Leader && h.majority_contact(READ_LEASE))
}

// ------------------------------------------------------------------ 选举

fn election(st: &Shared) {
    let (msgs, term) = {
        let mut s = st.lock().unwrap();
        let Some(h) = s.ha.as_mut() else { return };
        let msgs = h.raft.campaign();
        h.reset_timeout();
        let term = h.raft.term;
        after(&mut s);
        (msgs, term)
    };
    drive(st, msgs, Instant::now() + Duration::from_secs(1), |h| {
        h.raft.role != Role::Candidate || h.raft.term != term
    });
    // 当选后马上发一轮（带上任时的空条目），让其他副本知道新主副本
    if st.lock().unwrap().is_leader() {
        replicate(st, false);
    }
}

/// 后台线程：跟随者等心跳、超时发起选举；主副本定期复制。
pub fn run(st: Shared) {
    loop {
        let (role, expired) = {
            let s = st.lock().unwrap();
            let Some(h) = s.ha.as_ref() else { return };
            (h.raft.role, h.heard.elapsed() > h.timeout)
        };
        match role {
            Role::Leader => {
                // 写前复制：调度器绑好的 Pod 等包含绑定的条目提交以后，才把 RUN 发给节点
                let runs = std::mem::take(&mut st.lock().unwrap().held_runs);
                if runs.is_empty() {
                    replicate(&st, false);
                    thread::sleep(HEARTBEAT);
                    continue;
                }
                let ok = replicate(&st, true);
                let mut s = st.lock().unwrap();
                let leader = s.is_leader();
                if ok {
                    for (node, line) in runs {
                        if let Some(n) = s.nodes.get(&node) {
                            n.send(line);
                        }
                    }
                } else if leader {
                    // 没提交：下一轮再试（不发 RUN，节点不会先跑起来）
                    let later = std::mem::take(&mut s.held_runs);
                    s.held_runs = runs;
                    s.held_runs.extend(later);
                }
                // 不再是主副本：丢掉，新的主副本按提交过的状态接手
            }
            _ if expired => {
                st.lock().unwrap().held_runs.clear();
                election(&st)
            }
            _ => thread::sleep(Duration::from_millis(50)),
        }
    }
}

/// 解析 `--peers 1=127.0.0.1:8080,2=127.0.0.1:8081,3=…`。
pub fn parse_peers(s: &str) -> Result<Vec<(u64, String)>, String> {
    let mut v = Vec::new();
    for p in s.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let (id, addr) = p
            .split_once('=')
            .ok_or_else(|| format!("peer {p:?} should look like 1=127.0.0.1:8080"))?;
        let id: u64 = id.parse().map_err(|_| format!("bad peer id in {p:?}"))?;
        addr.parse::<std::net::SocketAddr>()
            .map_err(|_| format!("peer address must be IP:port in {p:?}"))?;
        if v.iter().any(|(i, _)| *i == id) {
            return Err(format!("duplicate peer id {id}"));
        }
        v.push((id, addr.to_string()));
    }
    if v.is_empty() {
        return Err("--peers is empty".into());
    }
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn replica(id: u64, n: u64) -> Shared {
        let st = crate::new_state();
        st.lock().unwrap().ha = Some(HaState::new(HaConfig {
            id,
            peers: (1..=n).map(|i| (i, format!("127.0.0.1:{i}"))).collect(),
            token: "t".into(),
            dir: None,
        }));
        st
    }

    fn call(st: &Shared, m: &Msg) -> Vec<Msg> {
        let (c, b) = handle(st, "POST", "/ha/raft", Some("t"), &encode(m));
        assert_eq!(c, 200, "{b}");
        Json::parse(&b)
            .unwrap()
            .arr()
            .unwrap()
            .iter()
            .map(|x| decode(x).unwrap())
            .collect()
    }

    #[test]
    fn deltas_round_trip() {
        let st = crate::new_state();
        let mut s = st.lock().unwrap();
        crate::storage::bootstrap(&mut s);
        let a = crate::persist::snapshot(&s);
        for i in 0..5 {
            s.submit(crate::state::TaskSpec {
                src: format!("{i} ."),
                ..Default::default()
            });
        }
        let b = crate::persist::snapshot(&s);
        let id = *s.tasks.keys().next().unwrap();
        s.tasks.get_mut(&id).unwrap().output = "changed".into();
        let last = *s.tasks.keys().last().unwrap();
        s.delete_pod(last);
        let c = crate::persist::snapshot(&s);
        let (ja, jb, jc) = (
            Json::parse(&a).unwrap(),
            Json::parse(&b).unwrap(),
            Json::parse(&c).unwrap(),
        );
        assert_eq!(ja.to_string(), a, "snapshots round-trip through Json");
        let d1 = Json::parse(&delta(&ja, &jb, 1, 2)).unwrap();
        let d2 = Json::parse(&delta(&jb, &jc, 2, 3)).unwrap();
        let got = apply_delta(&apply_delta(&ja, &d1).unwrap(), &d2).unwrap();
        assert_eq!(got.to_string(), c);
        // 第二条差异只带变了的那个 Pod，不带其他 Pod
        let text = d2.to_string();
        assert!(text.contains("changed"));
        assert!(text.len() < c.len() / 2, "{} vs {}", text.len(), c.len());
        // 差异接不上（缺元素）时报错，而不是悄悄算错
        assert!(apply_delta(&ja, &d2).is_err());
    }

    #[test]
    fn messages_round_trip() {
        let ms = [
            Msg::Vote {
                term: 3,
                from: 1,
                last_index: 7,
                last_term: 2,
            },
            Msg::VoteResp {
                term: 3,
                from: 2,
                granted: true,
            },
            Msg::Append {
                term: 3,
                from: 1,
                prev_index: 4,
                prev_term: 2,
                entries: vec![Entry {
                    term: 3,
                    data: "{\"a\":\"x\\ny\"}".into(),
                }],
                commit: 4,
            },
            Msg::AppendResp {
                term: 3,
                from: 2,
                ok: false,
                match_index: 0,
                hint: 3,
                need_snap: true,
            },
            Msg::Snap {
                term: 3,
                from: 1,
                index: 9,
                snap_term: 2,
                data: "{}".into(),
            },
            Msg::SnapResp {
                term: 3,
                from: 2,
                index: 9,
            },
        ];
        for m in ms {
            assert_eq!(decode(&Json::parse(&encode(&m)).unwrap()).unwrap(), m);
        }
    }

    /// 两个副本在内存里直接传消息：主副本的状态变化追加成日志、提交后跟随者应用，状态一样；
    /// 跟随者装快照；令牌不对的请求被拒绝。
    #[test]
    fn leader_state_reaches_the_follower_through_the_log() {
        let (a, b) = (replica(1, 2), replica(2, 2));
        assert_eq!(handle(&a, "POST", "/ha/raft", Some("x"), "{}").0, 401);
        // 1 参选，把消息交给 2，回答交回 1
        let pump = |from: &Shared, to: &Shared, msgs: Vec<(u64, Msg)>| {
            let mut q = msgs;
            let mut turn = 0;
            while !q.is_empty() && turn < 20 {
                let (src, dst) = if turn % 2 == 0 {
                    (from, to)
                } else {
                    (to, from)
                };
                let _ = src;
                let mut next = Vec::new();
                for (_, m) in q {
                    for r in call(dst, &m) {
                        next.push((0, r));
                    }
                }
                q = next;
                turn += 1;
            }
        };
        let msgs = {
            let mut s = a.lock().unwrap();
            let m = s.ha.as_mut().unwrap().raft.campaign();
            after(&mut s);
            m
        };
        pump(&a, &b, msgs);
        assert!(a.lock().unwrap().is_leader());
        {
            let mut s = a.lock().unwrap();
            crate::storage::bootstrap(&mut s);
            s.submit(crate::state::TaskSpec {
                src: "1 .".into(),
                fuel: 1000,
                ..Default::default()
            });
            propose_state(&mut s);
            after(&mut s);
        }
        for _ in 0..3 {
            let msgs = {
                let mut s = a.lock().unwrap();
                let m = s.ha.as_mut().unwrap().raft.broadcast();
                after(&mut s);
                m
            };
            pump(&a, &b, msgs);
        }
        let (sa, sb) = (a.lock().unwrap(), b.lock().unwrap());
        let (ha, hb) = (sa.ha.as_ref().unwrap(), sb.ha.as_ref().unwrap());
        assert_eq!(ha.raft.commit, ha.raft.last_index());
        assert_eq!(hb.raft.applied, ha.raft.commit);
        assert_eq!(
            sb.tasks.len(),
            1,
            "the follower applied the committed entry"
        );
        assert!(sb.storage_classes.contains_key("standard"));
        assert_eq!(hb.leader(), Some(1));
        assert_eq!(hb.leader_api().as_deref(), Some("127.0.0.1:1"));
        assert_eq!(crate::persist::snapshot(&sa), crate::persist::snapshot(&sb));
    }

    /// 日志和快照写到数据目录，重启后读回来；跟随者重启后用快照恢复状态。
    #[test]
    fn log_and_snapshot_survive_a_restart() {
        let dir = std::env::temp_dir().join(format!("ak-raft-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cfg = HaConfig {
            id: 1,
            peers: vec![(1, "127.0.0.1:1".into())],
            token: "t".into(),
            dir: Some(dir.clone()),
        };
        let st = crate::new_state();
        st.lock().unwrap().ha = Some(HaState::new(cfg.clone()));
        election(&st);
        assert!(st.lock().unwrap().is_leader());
        for i in 0..(COMPACT_AT + 5) {
            let mut s = st.lock().unwrap();
            s.submit(crate::state::TaskSpec {
                src: format!("{i} ."),
                ..Default::default()
            });
            drop(s);
            assert!(replicate(&st, true));
        }
        let (want, term, last) = {
            let s = st.lock().unwrap();
            let h = s.ha.as_ref().unwrap();
            assert!(h.raft.snap_index > 0, "the log was compacted");
            (
                crate::persist::snapshot(&s),
                h.raft.term,
                h.raft.last_index(),
            )
        };
        // “重启”：新的进程从磁盘读回任期、快照和日志
        let st2 = crate::new_state();
        st2.lock().unwrap().ha = Some(HaState::new(cfg));
        boot(&st2);
        {
            let s = st2.lock().unwrap();
            let h = s.ha.as_ref().unwrap();
            assert_eq!(h.raft.term, term);
            assert_eq!(h.raft.last_index(), last);
        }
        election(&st2);
        assert!(replicate(&st2, true));
        assert_eq!(
            crate::persist::snapshot(&st2.lock().unwrap()).len(),
            want.len()
        );
        assert_eq!(st2.lock().unwrap().tasks.len(), COMPACT_AT + 5);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn single_replica_elects_itself() {
        let st = replica(1, 1);
        election(&st);
        assert!(st.lock().unwrap().is_leader());
        assert!(replicate(&st, true));
        assert!(read_ok(&st));
    }

    #[test]
    fn a_follower_does_not_serve_reads_and_a_lone_leader_cannot_commit() {
        let st = replica(1, 3);
        assert!(!read_ok(&st));
        // 自己当选不了（另外两个副本不在）；硬当上主副本也提交不了
        {
            let mut s = st.lock().unwrap();
            let h = s.ha.as_mut().unwrap();
            h.raft.campaign();
            h.raft.step(Msg::VoteResp {
                term: 1,
                from: 2,
                granted: true,
            });
            after(&mut s);
        }
        assert!(st.lock().unwrap().is_leader());
        st.lock().unwrap().submit(crate::state::TaskSpec {
            src: "1 .".into(),
            ..Default::default()
        });
        assert!(
            !replicate(&st, true),
            "no majority, so the write is not committed"
        );
    }
}
