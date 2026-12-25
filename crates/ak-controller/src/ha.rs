//! 控制面高可用：多个 akd 副本，多数派选主，主副本把状态复制给其他副本。
//!
//! - 选主照 Raft 的做法：每个副本有任期（term）；跟随者在随机的 1.5–3 秒里没收到主副本的心跳就
//!   发起选举（任期加一、投自己、向其他副本要票），拿到多数票就成为主副本。投票时只投给状态不比
//!   自己旧的候选者（比较已应用的状态序号），一个任期只投一次。任期和投票记录写到数据目录的
//!   `ha.json`，重启后不会在同一任期里投两次票。
//! - 复制：主副本每 200 ms 给其他副本发一次心跳；状态有变化时附上完整的状态快照（和 `state.json`
//!   同一格式），跟随者用它整体替换自己的状态。API 的写请求在主副本处理完以后，要等多数副本确认
//!   收到新状态（最多等 2 秒）再返回，所以确认过的写入在切换主副本后不会丢。
//! - 主副本连续 3 秒联系不上多数副本时自己退位，避免网络分区时两边都在写。
//! - 只有主副本运行调度器和控制器、接受节点连接。跟随者收到的 API 请求原样转发给主副本
//!   （包括 watch）；节点连到跟随者时被拒绝（`REJECT reason=not-leader`），节点换下一个地址。
//!
//! - 写前复制：调度器绑好的 Pod 先复制给多数副本，再把 RUN 发给节点（`State::held_runs`）。
//!   新主副本接手 Running 的 Pod，节点重新注册时报告还在跑的就接着用（见 `State::adopt_on_register`），
//!   所以切换主副本时 Pod 不会两处都跑。
//!
//! - 增量复制：主副本把每一版状态和上一版的差异记成一条日志（按序号排列，保留最近 64 条）：
//!   哪些顶层字段变了，列表类的字段（Pod、Job、ConfigMap……）按对象的身份（`id` 或命名空间/名字）
//!   只带变了的对象和新的顺序。跟随者确认过序号 `a` 时，主副本只发 `a` 之后的日志；跟随者按顺序
//!   应用到自己那份快照上，用哈希核对结果和主副本的一致，再整体替换状态。跟随者落后太多（日志
//!   已经滚掉）、核对不上或者刚重启时，主副本改发完整快照。
//!
//! 这不是完整的 Raft：日志里是状态的差异而不是操作本身，跟随者还是要整体重建状态（省的是网络，
//! 不是 CPU）；调度绑定以外的控制器改动在两次心跳之间还没复制时主副本挂了会丢，新主副本重新算出来。
use crate::json::{Json, Obj};
use crate::state::State;
use crate::Shared;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const HEARTBEAT: Duration = Duration::from_millis(200);
const QUORUM_LOST: Duration = Duration::from_secs(3);
const SYNC_WAIT: Duration = Duration::from_secs(2);
/// 主副本保留的差异日志条数
const LOG_KEEP: usize = 64;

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

#[derive(Debug)]
pub struct HaState {
    pub cfg: HaConfig,
    pub role: Role,
    pub term: u64,
    pub voted_for: Option<u64>,
    pub leader: Option<u64>,
    /// 已应用（跟随者）/ 已产生（主副本）的状态序号
    pub seq: u64,
    last_snap: String,
    heard: Instant,
    timeout: Duration,
    /// 主副本：每个副本确认过的序号
    acked: BTreeMap<u64, u64>,
    majority_at: Instant,
    /// 主副本：差异日志（序号, 差异的 JSON），和上一版快照解析后的样子
    log: VecDeque<(u64, String)>,
    last_json: Option<Json>,
    /// 要发完整快照的副本（核对失败、刚重启）
    need_full: BTreeSet<u64>,
    /// 统计：发了多少次完整快照 / 差异，各多少字节
    pub sent_full: u64,
    pub sent_delta: u64,
    pub bytes_full: u64,
    pub bytes_delta: u64,
}

impl HaState {
    pub fn new(cfg: HaConfig) -> HaState {
        let mut h = HaState {
            cfg,
            role: Role::Follower,
            term: 0,
            voted_for: None,
            leader: None,
            seq: 0,
            last_snap: String::new(),
            heard: Instant::now(),
            timeout: Duration::ZERO,
            acked: BTreeMap::new(),
            majority_at: Instant::now(),
            log: VecDeque::new(),
            last_json: None,
            need_full: BTreeSet::new(),
            sent_full: 0,
            sent_delta: 0,
            bytes_full: 0,
            bytes_delta: 0,
        };
        h.reset_timeout();
        h.load_meta();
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

    pub fn leader_api(&self) -> Option<String> {
        let l = self.leader?;
        self.cfg
            .peers
            .iter()
            .find(|(id, _)| *id == l)
            .map(|(_, a)| a.clone())
    }

    fn meta_file(&self) -> Option<PathBuf> {
        self.cfg.dir.as_ref().map(|d| d.join("ha.json"))
    }

    fn load_meta(&mut self) {
        let Some(f) = self.meta_file() else { return };
        let Ok(t) = std::fs::read_to_string(f) else {
            return;
        };
        let Ok(j) = Json::parse(&t) else { return };
        self.term = j.get("term").and_then(Json::u64).unwrap_or(0);
        self.voted_for = j.get("voted_for").and_then(Json::u64);
        self.seq = j.get("seq").and_then(Json::u64).unwrap_or(0);
    }

    fn save_meta(&self) {
        let Some(f) = self.meta_file() else { return };
        let mut o = Obj::new().n("term", self.term).n("seq", self.seq);
        if let Some(v) = self.voted_for {
            o = o.n("voted_for", v);
        }
        let tmp = f.with_extension("json.tmp");
        if std::fs::write(&tmp, o.finish()).is_ok() {
            let _ = std::fs::rename(tmp, f);
        }
    }

    fn step_down(&mut self, term: u64) {
        if term > self.term {
            self.term = term;
            self.voted_for = None;
        }
        if self.role == Role::Leader {
            eprintln!(
                "[ha] replica {} steps down (term {})",
                self.cfg.id, self.term
            );
        }
        self.role = Role::Follower;
        self.leader = None;
        self.reset_timeout();
        self.save_meta();
    }

    pub fn status_json(&self) -> String {
        let mut o = Obj::new()
            .n("id", self.cfg.id)
            .s("role", self.role.name())
            .n("term", self.term)
            .n("seq", self.seq)
            .n("replicas", self.cfg.peers.len() as u64)
            .raw(
                "replication",
                &Obj::new()
                    .n("fullSnapshots", self.sent_full)
                    .n("fullBytes", self.bytes_full)
                    .n("deltas", self.sent_delta)
                    .n("deltaBytes", self.bytes_delta)
                    .n("logEntries", self.log.len() as u64)
                    .finish(),
            );
        if let Some(l) = self.leader {
            o = o.n("leader", l);
        }
        o.finish()
    }
}

// ------------------------------------------------------------------ 状态替换

/// 用主副本发来的快照整体替换状态，保留本地才有的东西（认证配置、高可用状态、节点连接、事件）。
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

/// 主副本：状态变了，记一条差异日志。快照不能无损地往返 JSON 解析时（不会发生，保险起见）只发完整快照。
fn record_delta(h: &mut HaState, snap: &str) {
    let new = Json::parse(snap).ok().filter(|j| j.to_string() == snap);
    match (&h.last_json, &new) {
        (Some(old), Some(n)) => {
            let d = delta(old, n, h.seq - 1, h.seq);
            h.log.push_back((h.seq, d));
            while h.log.len() > LOG_KEEP {
                h.log.pop_front();
            }
        }
        _ => h.log.clear(),
    }
    h.last_json = new;
}

/// 主副本：给确认到 `acked` 的副本发哪些日志（不连续或已经滚掉时返回 None）
fn deltas_since(h: &HaState, acked: u64) -> Option<String> {
    let first = h.log.front()?.0;
    if acked + 1 < first || acked >= h.seq {
        return None;
    }
    let items: Vec<String> = h
        .log
        .iter()
        .filter(|(s, _)| *s > acked)
        .map(|(_, d)| d.clone())
        .collect();
    (items.len() as u64 == h.seq - acked).then(|| crate::json::arr(items))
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

/// `/ha/*` 请求：投票、心跳/复制、状态。返回 (状态码, JSON)。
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
    let Ok(j) = Json::parse(body) else {
        return (400, r#"{"message":"bad JSON"}"#.into());
    };
    let n = |k: &str| j.get(k).and_then(Json::u64).unwrap_or(0);
    match path {
        "/ha/vote" => {
            let (term, cand, cseq) = (n("term"), n("candidate"), n("seq"));
            if term > h.term {
                h.step_down(term);
            }
            let granted = term == h.term && h.voted_for.is_none_or(|v| v == cand) && cseq >= h.seq;
            if granted {
                h.voted_for = Some(cand);
                h.reset_timeout();
                h.save_meta();
            }
            (
                200,
                Obj::new().n("term", h.term).b("granted", granted).finish(),
            )
        }
        "/ha/append" => {
            let (term, leader, seq) = (n("term"), n("leader"), n("seq"));
            if term < h.term {
                return (
                    200,
                    Obj::new()
                        .b("ok", false)
                        .n("term", h.term)
                        .n("seq", h.seq)
                        .finish(),
                );
            }
            if term > h.term || h.role != Role::Follower {
                h.step_down(term);
            }
            if h.leader != Some(leader) {
                eprintln!(
                    "[ha] replica {} follows leader {leader} (term {term})",
                    h.cfg.id
                );
            }
            h.leader = Some(leader);
            h.reset_timeout();
            let my_seq = h.seq;
            if let Some(ds) = j.get("deltas").and_then(Json::arr) {
                if seq != my_seq {
                    let result = (|| -> Result<String, String> {
                        let mut cur = Json::parse(&h.last_snap).map_err(|_| "no base snapshot")?;
                        let mut at = my_seq;
                        let mut hash = String::new();
                        for d in ds {
                            // 两次复制交错时可能收到已经应用过的条目：跳过
                            if d.get("seq").and_then(Json::u64).is_some_and(|x| x <= at) {
                                continue;
                            }
                            if d.get("base").and_then(Json::u64) != Some(at) {
                                return Err(format!("delta does not start at {at}"));
                            }
                            cur = apply_delta(&cur, d)?;
                            at = d.get("seq").and_then(Json::u64).unwrap_or(0);
                            hash = d.get("hash").and_then(Json::str).unwrap_or("").to_string();
                        }
                        if at != seq {
                            return Err(format!("deltas end at {at}, not {seq}"));
                        }
                        if hash.is_empty() {
                            return Err("no deltas to apply".into());
                        }
                        let text = cur.to_string();
                        if format!("{:016x}", crate::json::fnv(&text)) != hash {
                            return Err("state after the deltas does not match the leader".into());
                        }
                        Ok(text)
                    })();
                    match result.and_then(|text| apply_snapshot(&mut s, &text).map(|_| text)) {
                        Ok(text) => {
                            if let Some(h) = s.ha.as_mut() {
                                h.seq = seq;
                                h.last_snap = text;
                                h.save_meta();
                            }
                        }
                        Err(e) => {
                            eprintln!("[ha] could not apply deltas up to {seq}: {e}; asking for a full snapshot");
                            let h = s.ha.as_ref().unwrap();
                            return (
                                200,
                                Obj::new()
                                    .b("ok", true)
                                    .n("term", h.term)
                                    .n("seq", h.seq)
                                    .b("need_full", true)
                                    .finish(),
                            );
                        }
                    }
                }
            }
            if let Some(snap) = j.get("snapshot").and_then(Json::str) {
                if seq != my_seq {
                    let snap = snap.to_string();
                    if let Err(e) = apply_snapshot(&mut s, &snap) {
                        eprintln!("[ha] could not apply snapshot {seq}: {e}");
                    } else if let Some(h) = s.ha.as_mut() {
                        h.seq = seq;
                        h.last_snap = snap;
                        h.save_meta();
                    }
                }
            }
            let h = s.ha.as_ref().unwrap();
            (
                200,
                Obj::new()
                    .b("ok", true)
                    .n("term", h.term)
                    .n("seq", h.seq)
                    .finish(),
            )
        }
        _ => (404, r#"{"message":"not found"}"#.into()),
    }
}

// ------------------------------------------------------------------ 主副本：复制

/// 把当前状态推给其他副本。`wait` 时等到多数副本确认收到这一版（最多 2 秒），返回是否确认。
pub fn replicate(st: &Shared, wait: bool) -> bool {
    let (term, id, seq, mut payload, peers, token) = {
        let mut s = st.lock().unwrap();
        let snap = crate::persist::snapshot(&s);
        let Some(h) = s.ha.as_mut() else { return true };
        if h.role != Role::Leader {
            return false;
        }
        if snap != h.last_snap {
            h.seq += 1;
            record_delta(h, &snap);
            h.last_snap = snap;
            h.save_meta();
        }
        // 每个副本发什么：已经是最新的什么都不带，日志接得上就发差异，否则发完整快照
        let mut payload: BTreeMap<u64, Option<(bool, String)>> = BTreeMap::new();
        for (pid, _) in h.cfg.peers.iter().filter(|(p, _)| *p != h.cfg.id) {
            let a = h.acked.get(pid).copied();
            let p = if a == Some(h.seq) {
                None
            } else if let Some(d) = a
                .filter(|_| !h.need_full.contains(pid))
                .and_then(|a| deltas_since(h, a))
            {
                Some((false, d))
            } else {
                Some((true, h.last_snap.clone()))
            };
            payload.insert(*pid, p);
        }
        for (pid, p) in &payload {
            match p {
                Some((true, body)) => {
                    h.sent_full += 1;
                    h.bytes_full += body.len() as u64;
                    h.need_full.remove(pid);
                }
                Some((false, body)) => {
                    h.sent_delta += 1;
                    h.bytes_delta += body.len() as u64;
                }
                None => {}
            }
        }
        (
            h.term,
            h.cfg.id,
            h.seq,
            payload,
            h.cfg.peers.clone(),
            h.cfg.token.clone(),
        )
    };
    let (tx, rx) = mpsc::channel();
    let mut sent = 0;
    for (pid, addr) in peers.iter().filter(|(p, _)| *p != id) {
        let mut body = Obj::new().n("term", term).n("leader", id).n("seq", seq);
        match payload.remove(pid).flatten() {
            Some((true, snap)) => body = body.s("snapshot", &snap),
            Some((false, deltas)) => body = body.raw("deltas", &deltas),
            None => {}
        }
        let body = body.finish();
        let (tx, addr, token, pid) = (tx.clone(), addr.clone(), token.clone(), *pid);
        sent += 1;
        thread::spawn(move || {
            let _ = tx.send((
                pid,
                post(&addr, "/ha/append", &token, &body, Duration::from_secs(2)),
            ));
        });
    }
    drop(tx);
    let deadline = Instant::now() + if wait { SYNC_WAIT } else { HEARTBEAT * 2 };
    let mut got = 0;
    let mut confirmed = 1usize;
    let majority = peers.len() / 2 + 1;
    while got < sent {
        let left = deadline.saturating_duration_since(Instant::now());
        let Ok((pid, r)) = rx.recv_timeout(left) else {
            break;
        };
        got += 1;
        let Ok(j) = r else { continue };
        let rterm = j.get("term").and_then(Json::u64).unwrap_or(0);
        let mut s = st.lock().unwrap();
        let Some(h) = s.ha.as_mut() else { return false };
        if rterm > h.term {
            h.step_down(rterm);
            return false;
        }
        if j.get("ok").and_then(Json::bool) == Some(true) {
            let rseq = j.get("seq").and_then(Json::u64).unwrap_or(0);
            h.acked.insert(pid, rseq);
            if j.get("need_full").and_then(Json::bool) == Some(true) {
                h.need_full.insert(pid);
            }
            if rseq == seq {
                confirmed += 1;
            }
        }
        if confirmed >= majority {
            h.majority_at = Instant::now();
            if wait {
                return true;
            }
        }
    }
    let mut s = st.lock().unwrap();
    let Some(h) = s.ha.as_mut() else { return false };
    if confirmed >= majority {
        h.majority_at = Instant::now();
        return true;
    }
    // 联系不上多数副本太久：退位，免得分区的两边各有一个主副本
    if h.role == Role::Leader && h.majority_at.elapsed() > QUORUM_LOST {
        eprintln!("[ha] replica {} lost contact with a majority", h.cfg.id);
        h.step_down(h.term);
    }
    false
}

// ------------------------------------------------------------------ 选举

fn election(st: &Shared) {
    let (term, id, seq, peers, token) = {
        let mut s = st.lock().unwrap();
        let Some(h) = s.ha.as_mut() else { return };
        h.term += 1;
        h.role = Role::Candidate;
        h.voted_for = Some(h.cfg.id);
        h.leader = None;
        h.reset_timeout();
        h.save_meta();
        (
            h.term,
            h.cfg.id,
            h.seq,
            h.cfg.peers.clone(),
            h.cfg.token.clone(),
        )
    };
    let body = Obj::new()
        .n("term", term)
        .n("candidate", id)
        .n("seq", seq)
        .finish();
    let (tx, rx) = mpsc::channel();
    let mut asked = 0;
    for (_, addr) in peers.iter().filter(|(p, _)| *p != id) {
        let (tx, addr, token, body) = (tx.clone(), addr.clone(), token.clone(), body.clone());
        asked += 1;
        thread::spawn(move || {
            let _ = tx.send(post(
                &addr,
                "/ha/vote",
                &token,
                &body,
                Duration::from_millis(800),
            ));
        });
    }
    drop(tx);
    let majority = peers.len() / 2 + 1;
    let mut votes = 1;
    let deadline = Instant::now() + Duration::from_secs(1);
    for _ in 0..asked {
        if votes >= majority {
            break;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        let Ok(r) = rx.recv_timeout(left) else { break };
        let Ok(j) = r else { continue };
        let rterm = j.get("term").and_then(Json::u64).unwrap_or(0);
        if rterm > term {
            let mut s = st.lock().unwrap();
            if let Some(h) = s.ha.as_mut() {
                h.step_down(rterm);
            }
            return;
        }
        if j.get("granted").and_then(Json::bool) == Some(true) {
            votes += 1;
        }
    }
    let mut s = st.lock().unwrap();
    let Some(h) = s.ha.as_mut() else { return };
    if h.role == Role::Candidate && h.term == term && votes >= majority {
        h.role = Role::Leader;
        h.leader = Some(h.cfg.id);
        h.acked.clear();
        h.majority_at = Instant::now();
        // 新主副本：下一份快照的序号接着自己已应用的往后数
        h.last_snap.clear();
        eprintln!(
            "[ha] replica {} is the leader (term {term}, {votes}/{} votes)",
            h.cfg.id,
            peers.len()
        );
    }
}

/// 后台线程：跟随者等心跳、超时发起选举；主副本定期复制。
pub fn run(st: Shared) {
    loop {
        let (role, expired) = {
            let s = st.lock().unwrap();
            let Some(h) = s.ha.as_ref() else { return };
            (h.role, h.heard.elapsed() > h.timeout)
        };
        match role {
            Role::Leader => {
                // 写前复制：调度器绑好的 Pod 先让多数副本知道，再把 RUN 发给节点
                let runs = std::mem::take(&mut st.lock().unwrap().held_runs);
                if runs.is_empty() {
                    replicate(&st, false);
                    thread::sleep(HEARTBEAT);
                    continue;
                }
                let ok = replicate(&st, true);
                let mut s = st.lock().unwrap();
                let leader = s.ha.as_ref().is_some_and(|h| h.role == Role::Leader);
                if ok {
                    for (node, line) in runs {
                        if let Some(n) = s.nodes.get(&node) {
                            n.send(line);
                        }
                    }
                } else if leader {
                    // 没等到多数确认：下一轮再试（不发 RUN，节点不会先跑起来）
                    let later = std::mem::take(&mut s.held_runs);
                    s.held_runs = runs;
                    s.held_runs.extend(later);
                }
                // 不再是主副本：丢掉，新的主副本按复制过去的状态接手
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

    fn replica(id: u64) -> Shared {
        let st = crate::new_state();
        st.lock().unwrap().ha = Some(HaState::new(HaConfig {
            id,
            peers: vec![
                (1, "127.0.0.1:1".into()),
                (2, "127.0.0.1:2".into()),
                (3, "127.0.0.1:3".into()),
            ],
            token: "t".into(),
            dir: None,
        }));
        st
    }

    fn call(st: &Shared, path: &str, body: &str) -> Json {
        let (c, b) = handle(st, "POST", path, Some("t"), body);
        assert_eq!(c, 200, "{b}");
        Json::parse(&b).unwrap()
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
    fn votes_and_snapshots() {
        let a = replica(1);
        // 令牌不对
        assert_eq!(handle(&a, "POST", "/ha/vote", Some("x"), "{}").0, 401);
        // 一个任期只投一次
        let r = call(&a, "/ha/vote", r#"{"term":1,"candidate":2,"seq":0}"#);
        assert_eq!(r.get("granted"), Some(&Json::Bool(true)));
        let r = call(&a, "/ha/vote", r#"{"term":1,"candidate":3,"seq":0}"#);
        assert_eq!(r.get("granted"), Some(&Json::Bool(false)));
        // 主副本发来快照：整体替换状态
        let src = crate::new_state();
        crate::storage::bootstrap(&mut src.lock().unwrap());
        let snap = crate::persist::snapshot(&src.lock().unwrap());
        let body = Obj::new()
            .n("term", 1)
            .n("leader", 2)
            .n("seq", 5)
            .s("snapshot", &snap)
            .finish();
        let r = call(&a, "/ha/append", &body);
        assert_eq!(r.get("seq").and_then(Json::u64), Some(5));
        {
            let s = a.lock().unwrap();
            assert!(s.storage_classes.contains_key("standard"));
            assert_eq!(s.ha.as_ref().unwrap().leader, Some(2));
            assert_eq!(
                s.ha.as_ref().unwrap().leader_api().as_deref(),
                Some("127.0.0.1:2")
            );
        }
        // 状态比自己旧的候选者拿不到票，任期更旧的心跳被拒绝
        let r = call(&a, "/ha/vote", r#"{"term":2,"candidate":3,"seq":4}"#);
        assert_eq!(r.get("granted"), Some(&Json::Bool(false)));
        let r = call(&a, "/ha/append", r#"{"term":1,"leader":2,"seq":5}"#);
        assert_eq!(r.get("ok"), Some(&Json::Bool(false)));
        let r = call(&a, "/ha/vote", r#"{"term":3,"candidate":3,"seq":5}"#);
        assert_eq!(r.get("granted"), Some(&Json::Bool(true)));
    }

    #[test]
    fn single_replica_elects_itself() {
        let st = crate::new_state();
        st.lock().unwrap().ha = Some(HaState::new(HaConfig {
            id: 1,
            peers: vec![(1, "127.0.0.1:1".into())],
            token: "t".into(),
            dir: None,
        }));
        election(&st);
        assert!(st.lock().unwrap().is_leader());
        assert!(replicate(&st, true));
    }
}
