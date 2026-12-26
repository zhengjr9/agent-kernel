//! 控制面高可用：每个 akd 副本里嵌着一个 akv 成员（`ak-kv` crate：etcd 风格的 Raft + MVCC），
//! 控制面的状态存成 akv 里的键，日志里记的是对每个对象的写入和删除。
//!
//! - 键的布局（和 kube-apiserver 把对象存进 etcd 的做法一样，一个对象一个键）：
//!   `/ak/e/<字段>/<对象>` 是列表字段（Pod、ConfigMap、事件……按 `id`、`meta` 的命名空间/名字或 `name`
//!   认身份）里的一个对象，`/ak/f/<字段>` 是其他顶层字段的值（列表字段在这里只记对象的顺序），
//!   `/ak/fields` 是顶层字段的顺序。状态和 `state.json` 是同一格式。
//! - 主副本：API 的写请求处理完以后，拿当前状态和上次提交出去的状态比较，变了的对象写成 Put、
//!   没了的对象写成 Delete，一次请求的改动放进一个事务（一条 Raft 日志），等它提交（多数副本写盘
//!   确认）才回复；2 秒内提交不了就回 503（这次写入可能生效也可能不生效，和 etcd 超时一样）。
//!   调度器绑好的 Pod 等包含这次绑定的事务提交以后才把 RUN 发给节点（`State::held_runs`）。控制器
//!   和调度器的其他改动每 200 ms 提交一次。每个事务都带着一个比较：`/akha/leader` 的值还是这个主副本
//!   上任时写的“编号:任期”，所以退位的旧主副本迟到的事务不会覆盖新主副本的状态。
//! - 每个副本（包括主副本）watch 整个键空间，按修订号顺序把提交的改动应用到“已提交的状态”上；
//!   修订号接不上（装了主副本发来的快照）时从 MVCC 整个重建。跟随者的内存状态总是已提交的状态。
//!   主副本的内存状态可以跑在已提交的状态前面；退位时丢掉没提交的部分，回到已提交的状态。
//! - 当选：akv 选出主副本后，akd 先写一次 `/akha/leader`（提交以后，之前任期的日志也都提交并应用了），
//!   再从已提交的状态接手，开始调度和接受节点连接。
//! - 读：主副本用 ReadIndex（向多数副本确认自己还是主副本）后回答，确认不了回 503。
//! - Raft 本身（PreVote、CheckQuorum、流水线复制、批量写盘、快照）都在 akv 里：选举超时 1–2 秒，
//!   心跳 100 ms，每 100 条日志存一次快照并压缩，落后太多的副本收快照。日志和快照在数据目录的
//!   `kv/` 下（WAL 带 CRC，追加后 fsync）。副本之间的连接先发 `--ha-token` 认证。
use crate::json::{Json, Obj};
use crate::state::State;
use crate::Shared;
use ak_kv::mvcc::{
    ApplyResp, Cmp, Compare, DeleteReq, EventType, Op, OpResp, PutReq, RangeReq, ReqOp, Target,
    TxnReq,
};
use ak_kv::node::{Node, NodeConfig, Shared as Kv, WatchMsg, Watcher, WriteResult};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// 控制器和调度器的改动多久提交一次
const HEARTBEAT: Duration = Duration::from_millis(200);
const SYNC_WAIT: Duration = Duration::from_secs(2);
const READ_WAIT: Duration = Duration::from_secs(2);
const TICK: Duration = Duration::from_millis(100);
const ELECTION_TICKS: u32 = 10;
/// 应用了这么多条日志就存一次快照、压缩日志
const SNAPSHOT_COUNT: u64 = 100;
/// MVCC 只留最近这么多个修订号的历史
const RETENTION: i64 = 1000;

const FIELDS_KEY: &str = "/ak/fields";
const LEADER_KEY: &[u8] = b"/akha/leader";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Follower,
    Candidate,
    Leader,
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

#[derive(Debug, Clone)]
pub struct Peer {
    pub id: u64,
    /// API 地址（`--api`）
    pub api: String,
    /// 副本之间 Raft 消息的地址
    pub raft: String,
}

#[derive(Debug, Clone)]
pub struct HaConfig {
    /// 本副本的编号
    pub id: u64,
    /// 所有副本（包括自己）
    pub peers: Vec<Peer>,
    /// 副本之间互相认证用的共享令牌
    pub token: String,
    pub dir: Option<PathBuf>,
}

// ------------------------------------------------------------------ 已提交的状态

enum Def {
    Plain(Json),
    /// 列表字段：对象的顺序（对象在 `elems` 里）
    Keyed(Vec<String>),
}

/// akv 里 `/ak/` 下的键在内存里的样子，能拼回一份状态快照。
#[derive(Default)]
struct Mirror {
    rev: i64,
    fields: Vec<String>,
    defs: HashMap<String, Def>,
    elems: HashMap<String, HashMap<String, Json>>,
}

impl Mirror {
    fn is_empty(&self) -> bool {
        self.fields.is_empty() && self.defs.is_empty()
    }

    fn apply_kv(&mut self, key: &[u8], value: Option<&[u8]>) {
        let Ok(k) = std::str::from_utf8(key) else {
            return;
        };
        let parse = |v: &[u8]| Json::parse(&String::from_utf8_lossy(v)).unwrap_or(Json::Null);
        if k == FIELDS_KEY {
            self.fields = value
                .map(parse)
                .and_then(|j| {
                    j.arr()
                        .map(|a| a.iter().filter_map(|x| x.str().map(String::from)).collect())
                })
                .unwrap_or_default();
        } else if let Some(f) = k.strip_prefix("/ak/f/") {
            match value {
                Some(v) => {
                    let j = parse(v);
                    let order = j
                        .obj()
                        .filter(|o| o.len() == 1)
                        .and_then(|_| j.get("$keyed"))
                        .and_then(Json::arr)
                        .map(|a| a.iter().filter_map(|x| x.str().map(String::from)).collect());
                    let d = match order {
                        Some(o) => Def::Keyed(o),
                        None => Def::Plain(j),
                    };
                    self.defs.insert(f.to_string(), d);
                }
                None => {
                    self.defs.remove(f);
                }
            }
        } else if let Some((f, e)) = k.strip_prefix("/ak/e/").and_then(|r| r.split_once('/')) {
            match value {
                Some(v) => {
                    self.elems
                        .entry(f.to_string())
                        .or_default()
                        .insert(e.to_string(), parse(v));
                }
                None => {
                    if let Some(m) = self.elems.get_mut(f) {
                        m.remove(e);
                    }
                }
            }
        }
    }

    fn to_json(&self) -> Result<Json, String> {
        let mut out = Vec::new();
        for f in &self.fields {
            let v = match self.defs.get(f) {
                Some(Def::Plain(j)) => j.clone(),
                Some(Def::Keyed(order)) => {
                    let m = self.elems.get(f);
                    let mut items = Vec::with_capacity(order.len());
                    for k in order {
                        items.push(
                            m.and_then(|m| m.get(k))
                                .cloned()
                                .ok_or_else(|| format!("object {f}/{k} is missing"))?,
                        );
                    }
                    Json::Arr(items)
                }
                None => return Err(format!("field {f} is missing")),
            };
            out.push((f.clone(), v));
        }
        Ok(Json::Obj(out))
    }

    /// 从 MVCC 当前的内容整个重建。
    fn load(kv: &ak_kv::mvcc::Mvcc) -> Mirror {
        let mut m = Mirror {
            rev: kv.rev,
            ..Default::default()
        };
        let r = kv.range(&RangeReq {
            key: b"/ak/".to_vec(),
            range_end: b"/ak0".to_vec(),
            ..Default::default()
        });
        if let Ok(r) = r {
            for x in r.kvs {
                m.apply_kv(&x.key, Some(&x.value));
            }
        }
        m
    }
}

// ------------------------------------------------------------------ 状态 → 操作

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

/// 列表能不能一个对象一个键地存：每个元素都有身份，而且不重复
fn keyed(a: &[Json]) -> Option<Vec<String>> {
    let keys: Vec<String> = a.iter().map(elem_key).collect::<Option<_>>()?;
    let uniq: BTreeSet<&String> = keys.iter().collect();
    (uniq.len() == keys.len()).then_some(keys)
}

fn put(k: String, v: String) -> ReqOp {
    ReqOp::Put(PutReq {
        key: k.into_bytes(),
        value: v.into_bytes(),
        ..Default::default()
    })
}

fn del(k: String) -> ReqOp {
    ReqOp::Delete(DeleteReq {
        key: k.into_bytes(),
        ..Default::default()
    })
}

/// 删掉一个列表字段的所有对象（前缀 `/ak/e/<字段>/`）
fn del_elems(f: &str) -> ReqOp {
    ReqOp::Delete(DeleteReq {
        key: format!("/ak/e/{f}/").into_bytes(),
        range_end: format!("/ak/e/{f}0").into_bytes(),
        ..Default::default()
    })
}

fn keyed_marker(order: &[String]) -> String {
    Obj::new()
        .raw("$keyed", &crate::json::str_arr(order))
        .finish()
}

/// 两版状态之间的操作：变了的对象 Put，没了的对象 Delete。
pub fn ops(old: &Json, new: &Json) -> Vec<ReqOp> {
    let o: &[(String, Json)] = old.obj().unwrap_or(&[]);
    let Some(n) = new.obj() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let ok: Vec<&String> = o.iter().map(|(k, _)| k).collect();
    let nk: Vec<&String> = n.iter().map(|(k, _)| k).collect();
    if ok != nk || old.obj().is_none() {
        out.push(put(
            FIELDS_KEY.into(),
            crate::json::str_arr(nk.iter().copied()),
        ));
    }
    for (f, v) in n {
        let prev = o.iter().find(|(k, _)| k == f).map(|x| &x.1);
        if prev == Some(v) {
            continue;
        }
        let prev_keyed = prev
            .and_then(Json::arr)
            .and_then(|pa| keyed(pa).map(|pk| (pk, pa)));
        match v.arr().and_then(|na| keyed(na).map(|k| (k, na))) {
            Some((keys, na)) => match &prev_keyed {
                Some((pk, pa)) => {
                    let at: HashMap<&String, usize> =
                        pk.iter().enumerate().map(|(i, k)| (k, i)).collect();
                    for (k, e) in keys.iter().zip(na) {
                        if at.get(k).map(|&i| &pa[i]) != Some(e) {
                            out.push(put(format!("/ak/e/{f}/{k}"), e.to_string()));
                        }
                    }
                    let now: BTreeSet<&String> = keys.iter().collect();
                    for k in pk.iter().filter(|k| !now.contains(k)) {
                        out.push(del(format!("/ak/e/{f}/{k}")));
                    }
                    if *pk != keys {
                        out.push(put(format!("/ak/f/{f}"), keyed_marker(&keys)));
                    }
                }
                None => {
                    for (k, e) in keys.iter().zip(na) {
                        out.push(put(format!("/ak/e/{f}/{k}"), e.to_string()));
                    }
                    out.push(put(format!("/ak/f/{f}"), keyed_marker(&keys)));
                }
            },
            None => {
                out.push(put(format!("/ak/f/{f}"), v.to_string()));
                if prev_keyed.is_some() {
                    out.push(del_elems(f));
                }
            }
        }
    }
    for (f, _) in o.iter().filter(|(k, _)| !nk.contains(&k)) {
        out.push(del(format!("/ak/f/{f}")));
        out.push(del_elems(f));
    }
    out
}

fn op_bytes(o: &ReqOp) -> u64 {
    match o {
        ReqOp::Put(p) => (p.key.len() + p.value.len()) as u64,
        ReqOp::Delete(d) => (d.key.len() + d.range_end.len()) as u64,
        _ => 0,
    }
}

// ------------------------------------------------------------------ 提交出去的事务

#[derive(Default)]
struct Track {
    /// 最后一个提交出去的事务的序号
    next: u64,
    /// 有结果的事务到哪个序号了（结果按序号顺序来）
    done: u64,
    /// 没提交成功的事务的序号（最近的）
    failed: VecDeque<u64>,
    /// 有事务失败了：下次和已提交的状态比较，把可能丢掉的改动重新写一遍
    resync: bool,
}

#[derive(Default)]
struct Props {
    track: Mutex<Track>,
    cv: Condvar,
    queue: Mutex<VecDeque<(u64, Receiver<(u64, WriteResult)>)>>,
    qcv: Condvar,
}

/// 后台线程：按顺序等每个事务的结果。
fn collect(p: Arc<Props>) {
    loop {
        let (seq, rx) = {
            let mut q = p.queue.lock().unwrap();
            loop {
                if let Some(x) = q.pop_front() {
                    break x;
                }
                q = p.qcv.wait(q).unwrap();
            }
        };
        let r = rx.recv_timeout(ak_kv::node::REQUEST_TIMEOUT + Duration::from_secs(2));
        let ok = matches!(
            r,
            Ok((
                _,
                Ok((
                    ApplyResp::Op(OpResp::Txn {
                        succeeded: true,
                        ..
                    }),
                    _
                ))
            ))
        );
        let mut t = p.track.lock().unwrap();
        t.done = t.done.max(seq);
        if !ok {
            t.failed.push_back(seq);
            if t.failed.len() > 1000 {
                t.failed.pop_front();
            }
            t.resync = true;
        }
        p.cv.notify_all();
    }
}

// ------------------------------------------------------------------ 副本的状态

pub struct HaState {
    pub cfg: HaConfig,
    pub kv: Arc<Kv>,
    /// 只有接手了状态的主副本是 Leader
    pub role: Role,
    leader_term: u64,
    /// 这个主副本上任时写进 `/akha/leader` 的值
    fence: Vec<u8>,
    pub leader_since: Instant,
    /// 已提交的状态
    applied: Mirror,
    applied_text: String,
    applied_stale: bool,
    /// 主副本最后提交出去的状态
    tip_json: Json,
    tip_text: String,
    props: Arc<Props>,
    watch: Option<Receiver<WatchMsg>>,
    installed_seen: u64,
    proposals: u64,
    operations: u64,
    op_bytes: u64,
}

impl HaState {
    /// 打开（或新建）本副本的 akv 成员，开始它的事件循环。
    pub fn new(cfg: HaConfig) -> Result<HaState, String> {
        let me = cfg
            .peers
            .iter()
            .find(|p| p.id == cfg.id)
            .ok_or("this replica is not in --peers")?
            .clone();
        let dir = match &cfg.dir {
            Some(d) => d.join("kv"),
            None => {
                let d =
                    std::env::temp_dir().join(format!("akd-ha-{}-{}", cfg.id, std::process::id()));
                eprintln!(
                    "[ha] no --data-dir: the replicated log is kept in {} for this run only",
                    d.display()
                );
                d
            }
        };
        let mut ids = String::new();
        for p in &cfg.peers {
            ids.push_str(&format!("{}={},", p.id, p.raft));
        }
        let kc = NodeConfig {
            id: cfg.id,
            name: format!("akd-{}", cfg.id),
            data_dir: dir,
            listen_peer: me.raft.clone(),
            client_addr: me.api.clone(),
            initial: cfg
                .peers
                .iter()
                .map(|p| (p.id, (p.raft.clone(), p.api.clone())))
                .collect::<BTreeMap<_, _>>(),
            join: false,
            tick: TICK,
            election_ticks: ELECTION_TICKS,
            snapshot_count: SNAPSHOT_COUNT,
            cluster_id: ak_kv::node::member_id(&ids),
            no_sync: false,
            peer_token: cfg.token.clone(),
        };
        let (node, kv) =
            Node::open(kc).map_err(|e| format!("could not open the replicated log: {e}"))?;
        // 整个键空间都 watch：修订号连续，接不上就是装了快照
        let (tx, rx) = mpsc::channel();
        let applied = {
            let mut m = kv.mvcc.write().unwrap();
            m.retention = RETENTION;
            let mirror = Mirror::load(&m);
            let mut hub = kv.watch.lock().unwrap();
            kv.watchers
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            hub.next_id += 1;
            let id = hub.next_id - 1;
            hub.list.push(Watcher {
                id,
                key: vec![0],
                end: vec![0],
                prev_kv: false,
                no_put: false,
                no_delete: false,
                from: m.rev + 1,
                tx,
            });
            mirror
        };
        thread::Builder::new()
            .name("akv".into())
            .spawn(move || node.run())
            .map_err(|e| e.to_string())?;
        if applied.rev > 1 {
            eprintln!(
                "[ha] replica {} read its log: revision {}",
                cfg.id, applied.rev
            );
        }
        let mut h = HaState {
            cfg,
            kv,
            role: Role::Follower,
            leader_term: 0,
            fence: Vec::new(),
            leader_since: Instant::now(),
            applied,
            applied_text: String::new(),
            applied_stale: true,
            tip_json: Json::Null,
            tip_text: String::new(),
            props: Arc::new(Props::default()),
            watch: Some(rx),
            installed_seen: 0,
            proposals: 0,
            operations: 0,
            op_bytes: 0,
        };
        h.refresh_text();
        Ok(h)
    }

    fn refresh_text(&mut self) {
        if !self.applied_stale {
            return;
        }
        self.applied_stale = false;
        self.applied_text = if self.applied.is_empty() {
            String::new()
        } else {
            match self.applied.to_json() {
                Ok(j) => j.to_string(),
                Err(e) => {
                    eprintln!("[ha] the committed state does not add up ({e}); reloading it");
                    self.applied = Mirror::load(&self.kv.mvcc.read().unwrap());
                    self.applied
                        .to_json()
                        .map(|j| j.to_string())
                        .unwrap_or_default()
                }
            }
        };
    }

    /// 主副本的编号（akv 的主副本）
    pub fn leader(&self) -> Option<u64> {
        let l = self.kv.status.lock().unwrap().leader;
        (l != 0).then_some(l)
    }

    /// 跟随者：主副本的 API 地址（转发写请求用）。自己是 akv 的主副本但还没接手状态时是 None。
    pub fn leader_api(&self) -> Option<String> {
        self.leader()
            .filter(|l| *l != self.cfg.id)
            .and_then(|l| self.cfg.peers.iter().find(|p| p.id == l))
            .map(|p| p.api.clone())
    }

    pub fn status_json(&self) -> String {
        let s = self.kv.status();
        let role = match (self.role, s.role) {
            (Role::Leader, _) => "leader",
            (_, "leader") | (_, "candidate") => "candidate",
            // PreVote 阶段还没开始真正的选举（任期没变），对外还是跟随者
            _ => "follower",
        };
        let mut o = Obj::new()
            .n("id", self.cfg.id)
            .s("role", role)
            .s("store", "akv")
            .n("term", s.term)
            .n("commitIndex", s.commit)
            .n("lastApplied", s.applied)
            .n("lastIndex", s.last_index)
            .n("snapshotIndex", s.snap_index)
            .n("revision", self.applied.rev)
            .n("keys", s.db_keys as u64)
            .n("replicas", self.cfg.peers.len() as u64)
            .raw(
                "replication",
                &Obj::new()
                    .n("transactions", self.proposals)
                    .n("operations", self.operations)
                    .n("operationBytes", self.op_bytes)
                    .n("snapshotsSent", s.snapshots_sent)
                    .n("snapshotsInstalled", s.snapshots_installed)
                    .finish(),
            );
        if s.leader != 0 {
            o = o.n("leader", s.leader);
        }
        o.finish()
    }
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

/// 启动时：日志里有状态就从它恢复（`state.json` 可能是主副本没提交的状态）。
pub fn boot(st: &Shared) {
    let mut s = st.lock().unwrap();
    let text = match s.ha.as_ref() {
        Some(h) if !h.applied_text.is_empty() => h.applied_text.clone(),
        _ => return,
    };
    if let Err(e) = apply_snapshot(&mut s, &text) {
        eprintln!("[ha] could not restore the replicated state: {e}");
    }
}

/// 把 watch 来的已提交改动应用到已提交的状态上；跟随者的内存状态跟着换。
/// 返回已提交状态的修订号。
fn sync(st: &Shared, rx: &Receiver<WatchMsg>, wait: Duration) -> i64 {
    let mut msgs = Vec::new();
    if let Ok(m) = rx.recv_timeout(wait) {
        msgs.push(m);
        while let Ok(m) = rx.try_recv() {
            msgs.push(m);
        }
    }
    let mut s = st.lock().unwrap();
    let Some(h) = s.ha.as_mut() else { return 0 };
    let (installed, snap_at) = {
        let k = h.kv.status.lock().unwrap();
        (k.snapshots_installed, k.snap_index)
    };
    let mut rebuild = installed != h.installed_seen;
    if rebuild {
        h.installed_seen = installed;
        eprintln!(
            "[ha] replica {} installed a snapshot at {snap_at}",
            h.cfg.id
        );
    }
    let mut changed = false;
    if !rebuild {
        for m in &msgs {
            if m.rev <= h.applied.rev {
                continue;
            }
            if m.rev != h.applied.rev + 1 {
                rebuild = true;
                break;
            }
            for e in &m.events {
                let v = (e.kind == EventType::Put).then_some(&e.kv.value[..]);
                h.applied.apply_kv(&e.kv.key, v);
            }
            h.applied.rev = m.rev;
            changed = true;
        }
    }
    if rebuild {
        h.applied = Mirror::load(&h.kv.mvcc.read().unwrap());
        changed = true;
    }
    if !changed {
        return h.applied.rev;
    }
    h.applied_stale = true;
    let rev = h.applied.rev;
    if h.role == Role::Leader {
        return rev;
    }
    h.refresh_text();
    let text = h.applied_text.clone();
    if !text.is_empty() {
        if let Err(e) = apply_snapshot(&mut s, &text) {
            eprintln!("[ha] could not apply the committed state: {e}");
        }
    }
    rev
}

/// akv 选出了本副本当主副本：写一次 `/akha/leader`（提交后之前的日志也都应用了），接手已提交的状态。
fn take_over(st: &Shared, rx: &Receiver<WatchMsg>, term: u64) {
    let (kv, id) = {
        let s = st.lock().unwrap();
        let Some(h) = s.ha.as_ref() else { return };
        (h.kv.clone(), h.cfg.id)
    };
    let fence = format!("{id}:{term}").into_bytes();
    let rev = match kv.write(Op::Put(PutReq {
        key: LEADER_KEY.to_vec(),
        value: fence.clone(),
        ..Default::default()
    })) {
        Ok((_, rev)) => rev,
        Err(e) => {
            eprintln!("[ha] replica {id} could not take over as leader: {e}");
            return;
        }
    };
    let end = Instant::now() + SYNC_WAIT;
    while sync(st, rx, Duration::from_millis(20)) < rev && Instant::now() < end {}
    let mut s = st.lock().unwrap();
    let Some(h) = s.ha.as_mut() else { return };
    let ks = h.kv.status();
    if ks.role != "leader" || ks.term != term || h.applied.rev < rev {
        return;
    }
    h.refresh_text();
    let text = h.applied_text.clone();
    h.fence = fence;
    h.role = Role::Leader;
    h.leader_term = term;
    h.leader_since = Instant::now();
    h.tip_json = Json::parse(&text).unwrap_or(Json::Null);
    h.tip_text = text.clone();
    h.props.track.lock().unwrap().resync = false;
    eprintln!(
        "[ha] replica {id} is the leader (term {term}, log at {}, revision {rev})",
        ks.last_index
    );
    if !text.is_empty() {
        if let Err(e) = apply_snapshot(&mut s, &text) {
            eprintln!("[ha] could not load the committed state: {e}");
        }
    }
}

/// 不再是主副本：丢掉没提交的改动，回到已提交的状态。
fn step_down(s: &mut State) {
    let Some(h) = s.ha.as_mut() else { return };
    if h.role != Role::Leader {
        return;
    }
    h.role = Role::Follower;
    h.tip_json = Json::Null;
    h.tip_text.clear();
    h.refresh_text();
    let text = h.applied_text.clone();
    eprintln!(
        "[ha] replica {} steps down (term {})",
        h.cfg.id,
        h.kv.status.lock().unwrap().term
    );
    s.held_runs.clear();
    if !text.is_empty() {
        let _ = apply_snapshot(s, &text);
    }
}

/// 主副本：把当前状态和上次提交出去的状态之间的改动写成一个事务提交出去。
/// `wait` 时等到这个事务（以及之前的）提交（最多 2 秒），返回是否提交。
pub fn replicate(st: &Shared, wait: bool) -> bool {
    let (props, from, target) = {
        let mut s = st.lock().unwrap();
        if s.ha.as_ref().is_none_or(|h| h.role != Role::Leader) {
            return false;
        }
        let snap = crate::persist::snapshot(&s);
        let Some(h) = s.ha.as_mut() else { return false };
        let props = h.props.clone();
        let mut t = props.track.lock().unwrap();
        let from = t.done;
        if std::mem::take(&mut t.resync) {
            // 有事务没提交：和已提交的状态比较，可能丢掉的改动重新写
            h.refresh_text();
            h.tip_json = Json::parse(&h.applied_text).unwrap_or(Json::Null);
            h.tip_text = h.applied_text.clone();
        }
        if snap != h.tip_text {
            let Ok(new) = Json::parse(&snap) else {
                return false;
            };
            let ops = ops(&h.tip_json, &new);
            if !ops.is_empty() {
                let n = ops.len() as u64;
                let bytes: u64 = ops.iter().map(op_bytes).sum();
                let txn = Op::Txn(TxnReq {
                    compare: vec![Compare {
                        target: Target::Value,
                        result: Cmp::Equal,
                        key: LEADER_KEY.to_vec(),
                        range_end: Vec::new(),
                        num: 0,
                        value: h.fence.clone(),
                    }],
                    success: ops,
                    failure: Vec::new(),
                });
                // 在状态锁里交给 akv：事务按这里的顺序进日志
                match h.kv.propose_async(txn) {
                    Ok(rx) => {
                        t.next += 1;
                        let seq = t.next;
                        props.queue.lock().unwrap().push_back((seq, rx));
                        props.qcv.notify_one();
                        h.proposals += 1;
                        h.operations += n;
                        h.op_bytes += bytes;
                    }
                    Err(e) => {
                        eprintln!("[ha] could not propose: {e}");
                        return false;
                    }
                }
            }
            h.tip_json = new;
            h.tip_text = snap;
        }
        let target = t.next;
        drop(t);
        (props, from, target)
    };
    if !wait {
        return true;
    }
    let end = Instant::now() + SYNC_WAIT;
    let mut t = props.track.lock().unwrap();
    while t.done < target {
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        t = props.cv.wait_timeout(t, left).unwrap().0;
    }
    let ok = t.done >= target && !t.failed.iter().any(|&f| f > from && f <= target);
    drop(t);
    ok && st.lock().unwrap().is_leader()
}

/// 读请求能不能在这个副本上直接回答：不是高可用，或者是主副本而且 ReadIndex 确认了自己还是主副本。
pub fn read_ok(st: &Shared) -> bool {
    let kv = {
        let s = st.lock().unwrap();
        match s.ha.as_ref() {
            None => return true,
            Some(h) if h.role != Role::Leader => return false,
            Some(h) => h.kv.clone(),
        }
    };
    kv.read_barrier_within(READ_WAIT).is_ok() && st.lock().unwrap().is_leader()
}

/// `/ha/status`：这个副本的 Raft 和复制状态。
pub fn handle(
    st: &Shared,
    method: &str,
    path: &str,
    _token: Option<&str>,
    _body: &str,
) -> (u16, String) {
    let s = st.lock().unwrap();
    let Some(h) = s.ha.as_ref() else {
        return (
            404,
            r#"{"message":"high availability is not enabled"}"#.into(),
        );
    };
    if path == "/ha/status" && method == "GET" {
        return (200, h.status_json());
    }
    (404, r#"{"message":"not found"}"#.into())
}

/// 后台线程：应用已提交的改动，跟着 akv 的选举接手或退位；主副本定期提交控制器的改动。
pub fn run(st: Shared) {
    let (rx, props) = {
        let mut s = st.lock().unwrap();
        let Some(h) = s.ha.as_mut() else { return };
        let Some(rx) = h.watch.take() else { return };
        (rx, h.props.clone())
    };
    thread::Builder::new()
        .name("ha-collect".into())
        .spawn(move || collect(props))
        .ok();
    let mut last_beat = Instant::now();
    loop {
        sync(&st, &rx, Duration::from_millis(20));
        let (ks, role, term) = {
            let s = st.lock().unwrap();
            let Some(h) = s.ha.as_ref() else { return };
            (h.kv.status(), h.role, h.leader_term)
        };
        if role == Role::Leader && (ks.role != "leader" || ks.term != term) {
            step_down(&mut st.lock().unwrap());
            continue;
        }
        if role != Role::Leader {
            if ks.role == "leader" {
                take_over(&st, &rx, ks.term);
            }
            continue;
        }
        // 写前复制：调度器绑好的 Pod 等包含绑定的事务提交以后，才把 RUN 发给节点
        let runs = std::mem::take(&mut st.lock().unwrap().held_runs);
        if runs.is_empty() {
            if last_beat.elapsed() >= HEARTBEAT {
                replicate(&st, false);
                last_beat = Instant::now();
            }
            continue;
        }
        let ok = replicate(&st, true);
        last_beat = Instant::now();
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
}

/// 解析 `--peers 1=10.0.0.1:8080,2=10.0.0.2:8080,3=…`（各副本的 API 地址）。副本之间 Raft 的地址
/// 默认是同一个 IP、端口加 10000（大于 55535 时减 10000），也可以写成 `1=10.0.0.1:8080@10.0.0.1:2380`。
pub fn parse_peers(s: &str) -> Result<Vec<Peer>, String> {
    let mut v: Vec<Peer> = Vec::new();
    for p in s.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let (id, addr) = p
            .split_once('=')
            .ok_or_else(|| format!("peer {p:?} should look like 1=127.0.0.1:8080"))?;
        let id: u64 = id.parse().map_err(|_| format!("bad peer id in {p:?}"))?;
        if id == 0 {
            return Err(format!("peer ids start at 1 in {p:?}"));
        }
        let (api, raft) = match addr.split_once('@') {
            Some((a, r)) => (a, Some(r)),
            None => (addr, None),
        };
        let sa = api
            .parse::<std::net::SocketAddr>()
            .map_err(|_| format!("peer address must be IP:port in {p:?}"))?;
        let raft = match raft {
            Some(r) => r
                .parse::<std::net::SocketAddr>()
                .map_err(|_| format!("raft address must be IP:port in {p:?}"))?,
            None => {
                let mut r = sa;
                let port = sa.port();
                r.set_port(if port <= 55535 {
                    port + 10000
                } else {
                    port - 10000
                });
                r
            }
        };
        if v.iter().any(|x| x.id == id) {
            return Err(format!("duplicate peer id {id}"));
        }
        v.push(Peer {
            id,
            api: sa.to_string(),
            raft: raft.to_string(),
        });
    }
    if v.is_empty() {
        return Err("--peers is empty".into());
    }
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 在一个模拟的键值表上执行操作（Put、单键和前缀 Delete）。
    fn run_ops(kv: &mut BTreeMap<Vec<u8>, Vec<u8>>, ops: &[ReqOp]) {
        for o in ops {
            match o {
                ReqOp::Put(p) => {
                    kv.insert(p.key.clone(), p.value.clone());
                }
                ReqOp::Delete(d) if d.range_end.is_empty() => {
                    kv.remove(&d.key);
                }
                ReqOp::Delete(d) => kv.retain(|k, _| !(*k >= d.key && *k < d.range_end)),
                _ => panic!("unexpected op"),
            }
        }
    }

    fn mirror_of(kv: &BTreeMap<Vec<u8>, Vec<u8>>) -> Json {
        let mut m = Mirror::default();
        for (k, v) in kv {
            m.apply_kv(k, Some(v));
        }
        m.to_json().unwrap()
    }

    #[test]
    fn state_changes_become_per_object_operations() {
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
        let mut kv = BTreeMap::new();
        run_ops(&mut kv, &ops(&Json::Null, &ja));
        assert_eq!(mirror_of(&kv).to_string(), a);
        run_ops(&mut kv, &ops(&ja, &jb));
        assert_eq!(mirror_of(&kv).to_string(), b);
        let o3 = ops(&jb, &jc);
        run_ops(&mut kv, &o3);
        assert_eq!(mirror_of(&kv).to_string(), c);
        // 第三步只写了变了的那个 Pod、删了被删的 Pod（加上顺序），不碰其他 Pod
        let puts: Vec<String> = o3
            .iter()
            .filter_map(|o| match o {
                ReqOp::Put(p) => Some(String::from_utf8_lossy(&p.key).into_owned()),
                _ => None,
            })
            .collect();
        assert!(
            puts.iter().any(|k| k.ends_with(&format!("/#{id}"))),
            "{puts:?}"
        );
        assert!(
            o3.iter().any(|o| matches!(o, ReqOp::Delete(d)
                if String::from_utf8_lossy(&d.key).ends_with(&format!("/#{last}")))),
            "{o3:?}"
        );
        let bytes: u64 = o3.iter().map(op_bytes).sum();
        assert!((bytes as usize) < c.len() / 2, "{bytes} vs {}", c.len());
        // 没变就没有操作
        assert!(ops(&jc, &jc).is_empty());
    }

    #[test]
    fn fields_can_switch_between_lists_and_values() {
        let a = Json::parse(r#"{"x":[{"name":"a"},{"name":"b"}],"y":1}"#).unwrap();
        let b = Json::parse(r#"{"y":2,"x":[{"name":"a"},{"name":"a"}]}"#).unwrap();
        let c = Json::parse(r#"{"x":[{"name":"c"}],"z":[]}"#).unwrap();
        let mut kv = BTreeMap::new();
        for (old, new) in [(&Json::Null, &a), (&a, &b), (&b, &c), (&c, &a)] {
            run_ops(&mut kv, &ops(old, new));
            assert_eq!(mirror_of(&kv), *new);
        }
        // 换成普通值时旧的对象键都删掉了
        run_ops(&mut kv, &ops(&a, &b));
        assert!(!kv.keys().any(|k| k.starts_with(b"/ak/e/")), "{kv:?}");
    }

    #[test]
    fn peers_parse_with_default_and_explicit_raft_addresses() {
        let p =
            parse_peers("1=127.0.0.1:8080, 2=127.0.0.1:60000,3=10.0.0.3:80@10.0.0.3:2380").unwrap();
        assert_eq!(p[0].raft, "127.0.0.1:18080");
        assert_eq!(p[1].raft, "127.0.0.1:50000");
        assert_eq!(p[2].api, "10.0.0.3:80");
        assert_eq!(p[2].raft, "10.0.0.3:2380");
        assert!(parse_peers("1=x").is_err());
        assert!(parse_peers("1=127.0.0.1:1,1=127.0.0.1:2").is_err());
        assert!(parse_peers("").is_err());
    }

    fn free_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    fn peer(id: u64) -> Peer {
        Peer {
            id,
            api: format!("127.0.0.1:{}", free_port()),
            raft: format!("127.0.0.1:{}", free_port()),
        }
    }

    fn start(id: u64, peers: &[Peer], dir: &std::path::Path, token: &str) -> Shared {
        let st = crate::new_state();
        let h = HaState::new(HaConfig {
            id,
            peers: peers.to_vec(),
            token: token.into(),
            dir: Some(dir.join(format!("r{id}"))),
        })
        .unwrap();
        st.lock().unwrap().ha = Some(h);
        boot(&st);
        let s2 = st.clone();
        thread::spawn(move || run(s2));
        st
    }

    fn wait(what: &str, secs: u64, f: impl Fn() -> bool) {
        let end = Instant::now() + Duration::from_secs(secs);
        while !f() {
            assert!(Instant::now() < end, "timed out waiting for {what}");
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// 3 个副本选出主副本，主副本的改动作为事务提交后跟随者的状态一样，跟随者不回答读请求；
    /// 令牌不对的副本连不进集群。
    #[test]
    fn three_replicas_replicate_through_akv() {
        let dir = std::env::temp_dir().join(format!("ak-ha-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let peers: Vec<Peer> = (1..=3).map(peer).collect();
        let sts: Vec<Shared> = (1..=3).map(|i| start(i, &peers, &dir, "t")).collect();
        let leader = || sts.iter().position(|s| s.lock().unwrap().is_leader());
        wait("a leader", 15, || leader().is_some());
        let l = leader().unwrap();
        {
            let mut s = sts[l].lock().unwrap();
            crate::storage::bootstrap(&mut s);
            for i in 0..3 {
                s.submit(crate::state::TaskSpec {
                    src: format!("{i} ."),
                    fuel: 1000,
                    ..Default::default()
                });
            }
        }
        assert!(replicate(&sts[l], true));
        assert!(read_ok(&sts[l]));
        let want = crate::persist::snapshot(&sts[l].lock().unwrap());
        for (i, s) in sts.iter().enumerate() {
            if i == l {
                continue;
            }
            assert!(!read_ok(s), "a follower does not answer reads");
            wait("the follower applies the transaction", 10, || {
                crate::persist::snapshot(&s.lock().unwrap()) == want
            });
            let api = s.lock().unwrap().ha.as_ref().unwrap().leader_api();
            assert_eq!(api.as_deref(), Some(peers[l].api.as_str()));
        }
        let status = sts[l].lock().unwrap().ha.as_ref().unwrap().status_json();
        assert!(status.contains(r#""role":"leader""#), "{status}");
        assert!(status.contains(r#""store":"akv""#), "{status}");
        // 令牌不对的副本连不进来：拿不到日志，也当不上主副本
        let mut odd = peers.clone();
        odd.push(peer(9));
        let intruder = start(9, &odd, &dir, "wrong");
        thread::sleep(Duration::from_secs(3));
        assert!(!intruder.lock().unwrap().is_leader());
        assert_eq!(intruder.lock().unwrap().tasks.len(), 0);
    }
}
