//! Raft 共识，照 etcd 的 raft 库（go.etcd.io/raft）的做法写：核心只是一个确定性的状态机，
//! 不碰网络、磁盘和时钟。驱动方（`node.rs`）每过一个 tick 调 [`Raft::tick`]，把收到的消息交给
//! [`Raft::step`]，然后取 [`Raft::ready`]：先把要写盘的硬状态、日志和快照写盘（一次 fsync），
//! 再把消息发出去，应用已提交的条目，最后 [`Raft::advance`]。
//!
//! 和论文里最朴素的写法相比，这里做了 etcd 做的这些事：
//! - **流水线复制**：每个副本有一个进度（Probe / Replicate / Snapshot 三种状态）。Replicate 时主副本
//!   不等回答就接着发下一批，最多 `max_inflight` 条消息在路上；被拒绝时退回 Probe，一次一条地找到
//!   一致的位置（按任期整段跳过，不是一条一条退）。
//! - **批量**：两次 ready 之间收到的所有提案合成一批，一次写盘、一条 AppendEntries；一条消息最多
//!   `max_size_per_msg` 字节。
//! - **主副本并行写盘**：主副本的 AppendEntries 在它自己写盘之前就发出去；它自己的那一份在写盘以后
//!   才算进多数。跟随者的回答一定在写盘以后发。
//! - **PreVote**：候选者先问一轮“如果我竞选你会投我吗”，不加任期；被隔离的副本回来时不会把任期
//!   抬高、打断正常的主副本。
//! - **CheckQuorum**：主副本一个选举周期里没联系上多数副本就退位；跟随者在租约内（刚听到主副本）
//!   不理会别人的投票请求。
//! - **ReadIndex**：线性一致读不写日志。主副本记下当前的提交位置，发一轮带编号的心跳，多数副本回了
//!   就说明它还是主副本，等状态机应用到那个位置就能读。跟随者把读请求转给主副本。
//! - **成员变更**：一次加或减一个成员（单步变更），配置变更也是日志条目，应用时生效；同一时间只能有
//!   一个没应用完的配置变更。还有只收日志、不投票的 learner，追上以后可以提升为投票成员。
//! - **换主**：主副本把日志补给目标，然后发 TimeoutNow，目标马上竞选（不受租约限制）。
//! - **快照**：日志压缩到某个已应用的位置；落后太多的副本收快照。
use std::collections::{BTreeMap, BTreeSet, VecDeque};

pub type Id = u64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Normal = 0,
    Conf = 1,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub term: u64,
    pub index: u64,
    pub kind: Kind,
    pub data: Vec<u8>,
}

impl Entry {
    pub fn size(&self) -> usize {
        self.data.len() + 24
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    AddVoter = 0,
    AddLearner = 1,
    Remove = 2,
}

/// 配置变更（`Kind::Conf` 条目的内容）：加投票成员（也用来提升 learner）、加 learner、删成员。
/// `ctx` 是驱动方自己的东西（这里是新成员的地址）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfChange {
    pub change: Change,
    pub id: Id,
    pub ctx: Vec<u8>,
}

impl ConfChange {
    pub fn encode(&self) -> Vec<u8> {
        let mut w = crate::codec::W::new();
        w.u(self.change as u64).u(self.id).bytes(&self.ctx);
        w.b
    }
    pub fn decode(b: &[u8]) -> Result<ConfChange, String> {
        let mut r = crate::codec::R::new(b);
        let change = match r.u()? {
            0 => Change::AddVoter,
            1 => Change::AddLearner,
            2 => Change::Remove,
            x => return Err(format!("unknown conf change {x}")),
        };
        Ok(ConfChange {
            change,
            id: r.u()?,
            ctx: r.vec()?,
        })
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConfState {
    pub voters: BTreeSet<Id>,
    pub learners: BTreeSet<Id>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HardState {
    pub term: u64,
    /// 投给了谁（0 是没投）
    pub vote: Id,
    pub commit: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Snapshot {
    pub index: u64,
    pub term: u64,
    pub conf: ConfState,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MsgType {
    Vote = 0,
    VoteResp = 1,
    PreVote = 2,
    PreVoteResp = 3,
    App = 4,
    AppResp = 5,
    Heartbeat = 6,
    HeartbeatResp = 7,
    Snap = 8,
    /// 跟随者转给主副本的提案
    Prop = 9,
    /// 跟随者转给主副本的读请求
    ReadIndex = 10,
    ReadIndexResp = 11,
    TimeoutNow = 12,
}

impl MsgType {
    pub fn from_u64(v: u64) -> Option<MsgType> {
        use MsgType::*;
        Some(match v {
            0 => Vote,
            1 => VoteResp,
            2 => PreVote,
            3 => PreVoteResp,
            4 => App,
            5 => AppResp,
            6 => Heartbeat,
            7 => HeartbeatResp,
            8 => Snap,
            9 => Prop,
            10 => ReadIndex,
            11 => ReadIndexResp,
            12 => TimeoutNow,
            _ => return None,
        })
    }
}

/// 副本之间的消息。和 etcd 的 raftpb.Message 一样是一个扁平的结构，各种消息用其中的一部分字段。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Msg {
    pub kind: MsgType,
    pub from: Id,
    pub to: Id,
    pub term: u64,
    /// App：prev 条目的任期；Vote：候选者最后一条的任期；AppResp 被拒：跟随者那里的任期提示
    pub log_term: u64,
    /// App：prev 条目的位置；Vote：候选者最后一条的位置；AppResp：一致到哪一条（被拒时是提示）
    pub index: u64,
    pub entries: Vec<Entry>,
    pub commit: u64,
    pub reject: bool,
    /// AppResp 被拒：跟随者那里可能一致的最后一条（任期是 `log_term`），主副本据此整段跳过
    pub reject_hint: u64,
    /// 读请求的编号（ReadIndex 和带着它的心跳）；Vote 里非零表示是换主引起的竞选
    pub ctx: u64,
    pub snapshot: Option<Snapshot>,
}

impl Msg {
    pub fn new(kind: MsgType, to: Id) -> Msg {
        Msg {
            kind,
            from: 0,
            to,
            term: 0,
            log_term: 0,
            index: 0,
            entries: Vec::new(),
            commit: 0,
            reject: false,
            reject_hint: 0,
            ctx: 0,
            snapshot: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Follower,
    PreCandidate,
    Candidate,
    Leader,
}

impl Role {
    pub fn name(self) -> &'static str {
        match self {
            Role::Follower => "follower",
            Role::PreCandidate => "pre-candidate",
            Role::Candidate => "candidate",
            Role::Leader => "leader",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PState {
    /// 不知道它和自己一致到哪，一次发一条，等回答
    Probe,
    /// 正常复制：不等回答连续发
    Replicate,
    /// 在收快照
    Snapshot,
}

#[derive(Debug, Clone)]
pub struct Progress {
    pub matched: u64,
    pub next: u64,
    pub state: PState,
    /// Probe：已经发了一条在等回答
    pub paused: bool,
    /// Snapshot：发出去的快照的位置
    pub pending_snap: u64,
    /// Snapshot：发出去以后过了几个 tick（一个选举周期还没装好就当丢了，重新探测）
    snap_ticks: u32,
    /// Replicate：在路上的每条消息的最后一条的位置
    pub inflight: VecDeque<u64>,
    /// 这个选举周期里回过话（CheckQuorum）
    pub recent_active: bool,
    pub learner: bool,
}

impl Progress {
    fn new(next: u64, learner: bool) -> Progress {
        Progress {
            matched: 0,
            next,
            state: PState::Probe,
            paused: false,
            pending_snap: 0,
            snap_ticks: 0,
            inflight: VecDeque::new(),
            recent_active: true,
            learner,
        }
    }
    fn become_probe(&mut self) {
        if self.state == PState::Snapshot {
            let s = self.pending_snap;
            self.next = (self.matched + 1).max(s + 1);
        } else {
            self.next = self.matched + 1;
        }
        self.state = PState::Probe;
        self.paused = false;
        self.pending_snap = 0;
        self.inflight.clear();
    }
    fn become_replicate(&mut self) {
        self.state = PState::Replicate;
        self.next = self.matched + 1;
        self.paused = false;
        self.inflight.clear();
    }
    fn become_snapshot(&mut self, idx: u64) {
        self.state = PState::Snapshot;
        self.pending_snap = idx;
        self.snap_ticks = 0;
        self.paused = false;
        self.inflight.clear();
    }
    /// 收到确认：一致到 n。返回进度有没有前进。
    fn maybe_update(&mut self, n: u64) -> bool {
        let updated = self.matched < n;
        if updated {
            self.matched = n;
            self.paused = false;
        }
        self.next = self.next.max(n + 1);
        updated
    }
    fn is_paused(&self, max_inflight: usize) -> bool {
        match self.state {
            PState::Probe => self.paused,
            PState::Replicate => self.inflight.len() >= max_inflight,
            PState::Snapshot => true,
        }
    }
    fn free_to(&mut self, n: u64) {
        while self.inflight.front().is_some_and(|i| *i <= n) {
            self.inflight.pop_front();
        }
    }
}

/// 一个已经确认的读：状态机应用到 `index` 以后就可以回答编号 `ctx` 的读请求。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadState {
    pub index: u64,
    pub ctx: u64,
}

#[derive(Debug, Clone)]
struct PendingRead {
    index: u64,
    /// 读请求是谁发来的（自己，或者转来的跟随者）
    from: Id,
    acks: BTreeSet<Id>,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub id: Id,
    /// 多少个 tick 没听到主副本就竞选（实际在 [election, 2*election) 里随机）
    pub election_tick: u32,
    pub heartbeat_tick: u32,
    pub max_size_per_msg: usize,
    pub max_inflight: usize,
    pub pre_vote: bool,
    pub check_quorum: bool,
    /// 随机选举超时的种子（0：按时间取）
    pub seed: u64,
}

impl Config {
    pub fn new(id: Id) -> Config {
        Config {
            id,
            election_tick: 10,
            heartbeat_tick: 1,
            max_size_per_msg: 1 << 20,
            max_inflight: 256,
            pre_vote: true,
            check_quorum: true,
            seed: 0,
        }
    }
}

/// 一次 ready 里要驱动方做的事。顺序：写盘（snapshot、entries、hard_state，一次 fsync）→ 发
/// `msgs_after_persist` → 应用 `committed`（和 `snapshot`）→ [`Raft::advance`]。`msgs` 可以马上发。
#[derive(Debug, Default)]
pub struct Ready {
    pub hard_state: Option<HardState>,
    pub entries: Vec<Entry>,
    pub snapshot: Option<Snapshot>,
    pub committed: Vec<Entry>,
    pub msgs: Vec<Msg>,
    pub msgs_after_persist: Vec<Msg>,
    pub read_states: Vec<ReadState>,
}

impl Ready {
    pub fn is_empty(&self) -> bool {
        self.hard_state.is_none()
            && self.entries.is_empty()
            && self.snapshot.is_none()
            && self.committed.is_empty()
            && self.msgs.is_empty()
            && self.msgs_after_persist.is_empty()
            && self.read_states.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProposeError {
    /// 不知道主副本是谁
    NoLeader,
    /// 正在换主
    Transferring,
    /// 已经有一个没应用完的配置变更
    ConfPending,
}

impl std::fmt::Display for ProposeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            ProposeError::NoLeader => "no leader",
            ProposeError::Transferring => "leadership transfer in progress",
            ProposeError::ConfPending => "a membership change is still being applied",
        })
    }
}

pub struct Raft {
    pub cfg: Config,
    pub id: Id,
    pub term: u64,
    pub vote: Id,
    /// 0 是不知道
    pub leader: Id,
    pub role: Role,
    // 日志：snap_index 之后的条目都在内存里（entries[k].index == snap_index + 1 + k）
    pub snap_index: u64,
    pub snap_term: u64,
    entries: Vec<Entry>,
    pub committed: u64,
    pub applied: u64,
    /// 已经写到磁盘的最后一条
    pub stable: u64,
    pub conf: ConfState,
    pub prs: BTreeMap<Id, Progress>,
    votes: BTreeMap<Id, bool>,
    msgs: Vec<Msg>,
    msgs_after: Vec<Msg>,
    election_elapsed: u32,
    heartbeat_elapsed: u32,
    randomized_timeout: u32,
    pending_conf_index: u64,
    pub lead_transferee: Id,
    reads: BTreeMap<u64, PendingRead>,
    read_queue: VecDeque<u64>,
    /// 新主副本在本任期的条目提交前收到的读请求（那时还不知道真正的提交位置）
    reads_waiting: Vec<(u64, Id)>,
    pub(crate) read_states: Vec<ReadState>,
    /// 收到的快照：等驱动方写盘和应用
    pending_snapshot: Option<Snapshot>,
    /// 最近一次压缩的快照（发给落后的副本）
    snapshot_for_send: Option<Snapshot>,
    /// 有副本要快照但还没有：驱动方应该压缩一次
    pub snap_wanted: bool,
    prev_hs: HardState,
    rng: u64,
}

impl Raft {
    /// 新建或从磁盘恢复：`snap` 是最近的快照（没有就是默认值，带初始配置），`entries` 是快照之后的日志，
    /// `hs` 是硬状态。
    pub fn new(cfg: Config, snap: &Snapshot, entries: Vec<Entry>, hs: HardState) -> Raft {
        let id = cfg.id;
        let mut r = Raft {
            id,
            term: hs.term,
            vote: hs.vote,
            leader: 0,
            role: Role::Follower,
            snap_index: snap.index,
            snap_term: snap.term,
            entries,
            committed: hs.commit.max(snap.index),
            applied: snap.index,
            stable: 0,
            conf: snap.conf.clone(),
            prs: BTreeMap::new(),
            votes: BTreeMap::new(),
            msgs: Vec::new(),
            msgs_after: Vec::new(),
            election_elapsed: 0,
            heartbeat_elapsed: 0,
            randomized_timeout: cfg.election_tick,
            pending_conf_index: 0,
            lead_transferee: 0,
            reads: BTreeMap::new(),
            read_queue: VecDeque::new(),
            reads_waiting: Vec::new(),
            read_states: Vec::new(),
            pending_snapshot: None,
            snapshot_for_send: (snap.index > 0).then(|| snap.clone()),
            snap_wanted: false,
            prev_hs: hs,
            rng: id
                .wrapping_mul(0x9e37_79b9_7f4a_7c15)
                .wrapping_add(if cfg.seed != 0 {
                    cfg.seed
                } else {
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_nanos() as u64)
                        .unwrap_or(1)
                })
                | 1,
            cfg,
        };
        r.stable = r.last_index();
        // 配置变更在应用时生效（和 etcd 一样）：重启后驱动方重放已提交的条目，配置跟着恢复
        r.reset_prs();
        r.reset_timeout();
        r
    }

    // ------------------------------------------------------------------ 日志

    pub fn last_index(&self) -> u64 {
        self.snap_index + self.entries.len() as u64
    }
    pub fn last_term(&self) -> u64 {
        self.entries
            .last()
            .map(|e| e.term)
            .unwrap_or(self.snap_term)
    }
    pub fn term_at(&self, i: u64) -> Option<u64> {
        if i == self.snap_index {
            return Some(self.snap_term);
        }
        if i < self.snap_index || i > self.last_index() {
            return None;
        }
        Some(self.entries[(i - self.snap_index - 1) as usize].term)
    }
    fn matches(&self, i: u64, t: u64) -> bool {
        self.term_at(i) == Some(t)
    }
    /// [lo, hi] 里的条目，总大小不超过 max（至少一条）。
    fn slice(&self, lo: u64, hi: u64, max: usize) -> Vec<Entry> {
        let mut out = Vec::new();
        let mut size = 0;
        let mut i = lo;
        while i <= hi {
            let e = &self.entries[(i - self.snap_index - 1) as usize];
            size += e.size();
            if !out.is_empty() && size > max {
                break;
            }
            out.push(e.clone());
            i += 1;
        }
        out
    }
    pub fn entries_from(&self, lo: u64) -> &[Entry] {
        if lo <= self.snap_index {
            return &self.entries;
        }
        let k = (lo - self.snap_index - 1) as usize;
        self.entries.get(k..).unwrap_or(&[])
    }
    /// 不超过 `index`、任期不大于 `term` 的最后一条（etcd 的 findConflictByTerm）。
    fn find_conflict_by_term(&self, index: u64, term: u64) -> u64 {
        let mut i = index.min(self.last_index());
        while i > self.snap_index && self.term_at(i).is_some_and(|t| t > term) {
            i -= 1;
        }
        i
    }
    fn is_up_to_date(&self, lterm: u64, lindex: u64) -> bool {
        lterm > self.last_term() || (lterm == self.last_term() && lindex >= self.last_index())
    }
    /// 跟随者：把主副本发来的条目接到 prev 后面，有冲突的截掉。返回新的最后一条。
    fn append_after(&mut self, ents: Vec<Entry>) {
        let mut ents = ents;
        // 跳过已经有的
        let mut k = 0;
        while k < ents.len() {
            let e = &ents[k];
            match self.term_at(e.index) {
                Some(t) if t == e.term => k += 1,
                Some(_) => {
                    // 冲突：截掉 e.index 及以后（已提交的条目不可能冲突）
                    assert!(
                        e.index > self.committed,
                        "raft: conflict at committed index {}",
                        e.index
                    );
                    self.entries
                        .truncate((e.index - self.snap_index - 1) as usize);
                    self.stable = self.stable.min(e.index - 1);
                    break;
                }
                None => break,
            }
        }
        for e in ents.drain(k..) {
            if e.index <= self.snap_index {
                continue;
            }
            debug_assert_eq!(e.index, self.last_index() + 1);
            self.entries.push(e);
        }
    }
    fn commit_to(&mut self, c: u64) {
        if c > self.committed {
            self.committed = c.min(self.last_index());
        }
    }

    // ------------------------------------------------------------------ 配置

    /// 有还没应用完的配置变更
    pub fn pending_conf(&self) -> bool {
        self.pending_conf_index > self.applied
    }

    pub fn is_voter(&self, id: Id) -> bool {
        self.conf.voters.contains(&id)
    }
    pub fn quorum(&self) -> usize {
        self.conf.voters.len() / 2 + 1
    }
    fn reset_prs(&mut self) {
        let next = self.last_index() + 1;
        let mut prs = BTreeMap::new();
        for &v in &self.conf.voters {
            prs.insert(v, Progress::new(next, false));
        }
        for &l in &self.conf.learners {
            prs.insert(l, Progress::new(next, true));
        }
        if let Some(me) = prs.get_mut(&self.id) {
            me.matched = self.stable;
        }
        self.prs = prs;
    }
    fn conf_apply_to_set(&mut self, cc: &ConfChange) {
        match cc.change {
            Change::AddVoter => {
                self.conf.learners.remove(&cc.id);
                self.conf.voters.insert(cc.id);
            }
            Change::AddLearner => {
                if !self.conf.voters.contains(&cc.id) {
                    self.conf.learners.insert(cc.id);
                }
            }
            Change::Remove => {
                self.conf.voters.remove(&cc.id);
                self.conf.learners.remove(&cc.id);
            }
        }
    }

    /// 驱动方应用一条配置变更条目时调用。返回新的配置。
    pub fn apply_conf(&mut self, cc: &ConfChange) -> ConfState {
        let next = self.last_index() + 1;
        match cc.change {
            Change::AddVoter | Change::AddLearner => {
                self.conf_apply_to_set(cc);
                let learner = cc.change == Change::AddLearner && !self.conf.voters.contains(&cc.id);
                let pr = self
                    .prs
                    .entry(cc.id)
                    .or_insert_with(|| Progress::new(next, learner));
                pr.learner = !self.conf.voters.contains(&cc.id);
            }
            Change::Remove => {
                self.conf_apply_to_set(cc);
                self.prs.remove(&cc.id);
                if cc.id == self.id && self.role == Role::Leader {
                    // 被删掉的主副本退位（新配置里的副本会选出新的主副本）
                    self.become_follower(self.term, 0);
                }
                if self.role == Role::Leader && self.maybe_commit() {
                    self.bcast_append();
                }
                if self.lead_transferee == cc.id {
                    self.lead_transferee = 0;
                }
            }
        }
        self.conf.clone()
    }

    // ------------------------------------------------------------------ 角色

    fn rand(&mut self) -> u64 {
        // xorshift64
        let mut x = self.rng;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.rng = x;
        x
    }
    fn reset_timeout(&mut self) {
        let e = self.cfg.election_tick.max(1) as u64;
        self.randomized_timeout = (e + self.rand() % e) as u32;
    }
    fn reset(&mut self, term: u64) {
        if self.term != term {
            self.term = term;
            self.vote = 0;
        }
        self.leader = 0;
        self.election_elapsed = 0;
        self.heartbeat_elapsed = 0;
        self.reset_timeout();
        self.votes.clear();
        self.lead_transferee = 0;
        self.reads.clear();
        self.read_queue.clear();
        self.reads_waiting.clear();
        self.reset_prs();
    }
    fn become_follower(&mut self, term: u64, leader: Id) {
        self.reset(term);
        self.role = Role::Follower;
        self.leader = leader;
    }
    fn become_pre_candidate(&mut self) {
        // 不加任期、不投票
        self.role = Role::PreCandidate;
        self.votes.clear();
        self.leader = 0;
        self.election_elapsed = 0;
        self.reset_timeout();
    }
    fn become_candidate(&mut self) {
        let t = self.term + 1;
        self.reset(t);
        self.vote = self.id;
        self.role = Role::Candidate;
    }
    fn become_leader(&mut self) {
        let t = self.term;
        self.reset(t);
        self.role = Role::Leader;
        self.leader = self.id;
        // 还没应用的配置变更：上任前的日志里有就等它应用完
        self.pending_conf_index = self.last_index();
        for pr in self.prs.values_mut() {
            pr.become_probe();
        }
        let (stable, next) = (self.stable, self.last_index() + 1);
        if let Some(me) = self.prs.get_mut(&self.id) {
            me.become_replicate();
            me.matched = stable;
            me.next = next;
        }
        // 空条目：本任期第一条，提交以后以前任期的条目才算提交（论文 8 节）
        self.append_leader(vec![(Kind::Normal, Vec::new())]);
    }

    fn send(&mut self, mut m: Msg) {
        m.from = self.id;
        if m.term == 0 && !matches!(m.kind, MsgType::Prop | MsgType::ReadIndex) {
            m.term = self.term;
        }
        // 投票和回答要等写盘以后发；主副本的复制和心跳可以马上发
        let after = !matches!(
            m.kind,
            MsgType::App
                | MsgType::Heartbeat
                | MsgType::Snap
                | MsgType::TimeoutNow
                | MsgType::ReadIndexResp
                | MsgType::Prop
                | MsgType::ReadIndex
        );
        if after {
            self.msgs_after.push(m);
        } else {
            self.msgs.push(m);
        }
    }

    // ------------------------------------------------------------------ 计时

    pub fn tick(&mut self) {
        if self.role == Role::Leader {
            self.heartbeat_elapsed += 1;
            self.election_elapsed += 1;
            let limit = self.cfg.election_tick;
            for pr in self.prs.values_mut() {
                if pr.state == PState::Snapshot {
                    pr.snap_ticks += 1;
                    if pr.snap_ticks > limit {
                        pr.become_probe();
                    }
                }
            }
            if self.election_elapsed >= self.cfg.election_tick {
                self.election_elapsed = 0;
                if self.cfg.check_quorum && !self.check_quorum_active() {
                    let t = self.term;
                    self.become_follower(t, 0);
                    return;
                }
                // 换主一个选举周期还没完成就放弃
                self.lead_transferee = 0;
            }
            if self.heartbeat_elapsed >= self.cfg.heartbeat_tick {
                self.heartbeat_elapsed = 0;
                self.bcast_heartbeat(0);
            }
        } else {
            self.election_elapsed += 1;
            if self.promotable() && self.election_elapsed >= self.randomized_timeout {
                self.election_elapsed = 0;
                self.hup(false);
            }
        }
    }

    fn promotable(&self) -> bool {
        self.is_voter(self.id) && self.pending_snapshot.is_none()
    }

    fn check_quorum_active(&mut self) -> bool {
        let mut active = 0;
        let me = self.id;
        for (id, pr) in self.prs.iter_mut() {
            if *id == me {
                if !pr.learner {
                    active += 1;
                }
                continue;
            }
            if pr.recent_active && !pr.learner {
                active += 1;
            }
            pr.recent_active = false;
        }
        active >= self.quorum()
    }

    /// 开始竞选（先 PreVote）。`force` 是换主时的竞选：不做 PreVote，别人也不看租约。
    pub fn hup(&mut self, force: bool) {
        if self.role == Role::Leader || !self.promotable() {
            return;
        }
        // 有已提交没应用的配置变更时不竞选（etcd 也这样）
        if self
            .entries_from(self.applied + 1)
            .iter()
            .take_while(|e| e.index <= self.committed)
            .any(|e| e.kind == Kind::Conf)
        {
            return;
        }
        if self.cfg.pre_vote && !force {
            self.campaign(MsgType::PreVote, false);
        } else {
            self.campaign(MsgType::Vote, force);
        }
    }

    fn campaign(&mut self, kind: MsgType, force: bool) {
        let term = if kind == MsgType::PreVote {
            self.become_pre_candidate();
            self.term + 1
        } else {
            self.become_candidate();
            self.term
        };
        // 给自己投一票
        let me = self.id;
        if self.poll(me, kind, true) {
            // 只有自己一个投票成员
            if kind == MsgType::PreVote {
                self.campaign(MsgType::Vote, force);
            } else {
                self.become_leader();
            }
            return;
        }
        let voters: Vec<Id> = self
            .conf
            .voters
            .iter()
            .copied()
            .filter(|v| *v != me)
            .collect();
        for v in voters {
            let mut m = Msg::new(kind, v);
            m.term = term;
            m.index = self.last_index();
            m.log_term = self.last_term();
            m.ctx = force as u64;
            self.send(m);
        }
    }

    /// 记一票，返回是否已经过半。
    fn poll(&mut self, from: Id, _kind: MsgType, granted: bool) -> bool {
        self.votes.entry(from).or_insert(granted);
        let yes = self
            .votes
            .iter()
            .filter(|(id, g)| **g && self.conf.voters.contains(id))
            .count();
        yes >= self.quorum()
    }
    fn lost(&self) -> bool {
        let no = self
            .votes
            .iter()
            .filter(|(id, g)| !**g && self.conf.voters.contains(id))
            .count();
        no >= self.quorum()
    }

    // ------------------------------------------------------------------ 提案

    /// 主副本或跟随者：提一批条目。跟随者转给主副本（etcd 的 MsgProp）。
    pub fn propose(&mut self, batch: Vec<(Kind, Vec<u8>)>) -> Result<(), ProposeError> {
        if batch.is_empty() {
            return Ok(());
        }
        match self.role {
            Role::Leader => {
                if self.lead_transferee != 0 {
                    return Err(ProposeError::Transferring);
                }
                let mut batch = batch;
                for (kind, data) in batch.iter_mut() {
                    if *kind == Kind::Conf {
                        if self.pending_conf_index > self.applied {
                            return Err(ProposeError::ConfPending);
                        }
                        // 配置变更之间还要检查不会让投票成员变成 0 个
                        if let Ok(cc) = ConfChange::decode(data) {
                            if cc.change == Change::Remove
                                && self.conf.voters.len() == 1
                                && self.conf.voters.contains(&cc.id)
                            {
                                return Err(ProposeError::ConfPending);
                            }
                        }
                    }
                }
                self.append_leader(batch);
                self.bcast_append();
                Ok(())
            }
            _ if self.leader == 0 => Err(ProposeError::NoLeader),
            _ => {
                let mut m = Msg::new(MsgType::Prop, self.leader);
                m.entries = batch
                    .into_iter()
                    .map(|(kind, data)| Entry {
                        term: 0,
                        index: 0,
                        kind,
                        data,
                    })
                    .collect();
                self.send(m);
                Ok(())
            }
        }
    }

    fn append_leader(&mut self, batch: Vec<(Kind, Vec<u8>)>) {
        let term = self.term;
        for (kind, data) in batch {
            let index = self.last_index() + 1;
            if kind == Kind::Conf {
                self.pending_conf_index = index;
            }
            self.entries.push(Entry {
                term,
                index,
                kind,
                data,
            });
        }
        // 只有自己时，写盘以后就能提交（advance 里）
    }

    // ------------------------------------------------------------------ 复制

    fn bcast_append(&mut self) {
        let ids: Vec<Id> = self.prs.keys().copied().filter(|i| *i != self.id).collect();
        for id in ids {
            // 没有新条目也发：带上新的提交位置
            self.send_append(id, true);
        }
    }

    /// 给一个副本发日志（或快照）。`empty_ok`：没有新条目也发（用来带上新的提交位置）。
    fn send_append(&mut self, to: Id, empty_ok: bool) -> bool {
        let max_inflight = self.cfg.max_inflight;
        let last = self.last_index();
        let Some(pr) = self.prs.get(&to) else {
            return false;
        };
        if pr.is_paused(max_inflight) {
            return false;
        }
        let next = pr.next;
        let prev = next - 1;
        let Some(prev_term) = self.term_at(prev) else {
            // 需要的日志已经压缩掉了：发快照
            return self.send_snapshot(to);
        };
        if next > last && !empty_ok {
            return false;
        }
        let ents = if next <= last {
            self.slice(next, last, self.cfg.max_size_per_msg)
        } else {
            Vec::new()
        };
        let mut m = Msg::new(MsgType::App, to);
        m.index = prev;
        m.log_term = prev_term;
        m.commit = self.committed;
        let n = ents.len() as u64;
        m.entries = ents;
        let pr = self.prs.get_mut(&to).unwrap();
        match pr.state {
            PState::Replicate => {
                if n > 0 {
                    let last_sent = prev + n;
                    pr.next = last_sent + 1;
                    pr.inflight.push_back(last_sent);
                }
            }
            PState::Probe => pr.paused = true,
            PState::Snapshot => unreachable!(),
        }
        self.send(m);
        true
    }

    fn send_snapshot(&mut self, to: Id) -> bool {
        let Some(pr) = self.prs.get(&to) else {
            return false;
        };
        if !pr.recent_active {
            return false;
        }
        let Some(snap) = self.snapshot_for_send.clone() else {
            // 驱动方还没给快照的内容：下次 tick 再试
            self.snap_wanted = true;
            return false;
        };
        let idx = snap.index;
        let mut m = Msg::new(MsgType::Snap, to);
        m.snapshot = Some(snap);
        self.prs.get_mut(&to).unwrap().become_snapshot(idx);
        self.send(m);
        true
    }

    fn bcast_heartbeat(&mut self, ctx: u64) {
        let ctx = if ctx == 0 {
            self.read_queue.back().copied().unwrap_or(0)
        } else {
            ctx
        };
        let ids: Vec<(Id, u64)> = self
            .prs
            .iter()
            .filter(|(i, _)| **i != self.id)
            .map(|(i, p)| (*i, p.matched))
            .collect();
        for (id, matched) in ids {
            let mut m = Msg::new(MsgType::Heartbeat, id);
            // 只把对方已经有的那部分的提交位置告诉它
            m.commit = matched.min(self.committed);
            m.ctx = ctx;
            self.send(m);
        }
    }

    /// 按多数副本的进度推进提交位置（只按本任期的条目，论文图 8）。
    fn maybe_commit(&mut self) -> bool {
        let mut m: Vec<u64> = self
            .conf
            .voters
            .iter()
            .map(|v| self.prs.get(v).map(|p| p.matched).unwrap_or(0))
            .collect();
        if m.is_empty() {
            return false;
        }
        m.sort_unstable_by(|a, b| b.cmp(a));
        let idx = m[self.quorum() - 1];
        if idx > self.committed && self.term_at(idx) == Some(self.term) {
            self.committed = idx;
            // 本任期的第一条提交了：等着的读请求现在知道提交位置了
            if !self.reads_waiting.is_empty() {
                let w = std::mem::take(&mut self.reads_waiting);
                for (ctx, from) in w {
                    self.leader_read(ctx, from);
                }
            }
            return true;
        }
        false
    }

    // ------------------------------------------------------------------ 读

    /// 线性一致读：`ctx` 是驱动方的请求编号，确认以后出现在 ready 的 `read_states` 里。
    pub fn read_index(&mut self, ctx: u64) -> Result<(), ProposeError> {
        match self.role {
            Role::Leader => {
                let me = self.id;
                self.leader_read(ctx, me);
                Ok(())
            }
            _ if self.leader == 0 => Err(ProposeError::NoLeader),
            _ => {
                let mut m = Msg::new(MsgType::ReadIndex, self.leader);
                m.ctx = ctx;
                self.send(m);
                Ok(())
            }
        }
    }

    fn leader_read(&mut self, ctx: u64, from: Id) {
        // 本任期还没提交过条目时不知道真正的提交位置，等一等
        if self.term_at(self.committed) != Some(self.term) {
            self.reads_waiting.push((ctx, from));
            return;
        }
        let index = self.committed;
        if self.conf.voters.len() == 1 && self.is_voter(self.id) {
            self.answer_read(ReadState { index, ctx }, from);
            return;
        }
        let mut acks = BTreeSet::new();
        acks.insert(self.id);
        self.reads.insert(ctx, PendingRead { index, from, acks });
        self.read_queue.push_back(ctx);
        self.bcast_heartbeat(ctx);
    }

    fn answer_read(&mut self, rs: ReadState, from: Id) {
        if from == self.id {
            self.read_states.push(rs);
        } else {
            let mut m = Msg::new(MsgType::ReadIndexResp, from);
            m.index = rs.index;
            m.ctx = rs.ctx;
            self.send(m);
        }
    }

    fn read_ack(&mut self, ctx: u64, from: Id) {
        if ctx == 0 || !self.is_voter(from) {
            return;
        }
        let q = self.quorum();
        let Some(r) = self.reads.get_mut(&ctx) else {
            return;
        };
        r.acks.insert(from);
        if r.acks.len() < q {
            return;
        }
        // 这个读和排在它前面的读都确认了
        while let Some(c) = self.read_queue.pop_front() {
            if let Some(r) = self.reads.remove(&c) {
                self.answer_read(
                    ReadState {
                        index: r.index,
                        ctx: c,
                    },
                    r.from,
                );
            }
            if c == ctx {
                break;
            }
        }
    }

    // ------------------------------------------------------------------ 换主

    /// 让 `to` 当主副本（只有主副本能调）。
    pub fn transfer_leader(&mut self, to: Id) {
        if self.role != Role::Leader || to == self.id || !self.is_voter(to) {
            return;
        }
        if self.lead_transferee == to {
            return;
        }
        self.lead_transferee = to;
        self.election_elapsed = 0;
        let matched = self.prs.get(&to).map(|p| p.matched).unwrap_or(0);
        if matched == self.last_index() {
            self.send(Msg::new(MsgType::TimeoutNow, to));
        } else {
            self.send_append(to, true);
        }
    }

    // ------------------------------------------------------------------ 收消息

    pub fn step(&mut self, m: Msg) {
        // 本地消息（转来的提案、读）不带任期
        if m.term > self.term && !matches!(m.kind, MsgType::Prop | MsgType::ReadIndex) {
            if matches!(m.kind, MsgType::Vote | MsgType::PreVote) {
                let force = m.ctx != 0;
                let in_lease = self.cfg.check_quorum
                    && self.leader != 0
                    && self.election_elapsed < self.cfg.election_tick;
                if !force && in_lease {
                    // 刚听到主副本：不理会（防止被隔离又回来的副本打断）
                    return;
                }
            }
            match m.kind {
                MsgType::PreVote => {}                  // 不改任期
                MsgType::PreVoteResp if !m.reject => {} // 预投票通过不改任期
                _ => {
                    let leader =
                        if matches!(m.kind, MsgType::App | MsgType::Heartbeat | MsgType::Snap) {
                            m.from
                        } else {
                            0
                        };
                    self.become_follower(m.term, leader);
                }
            }
        } else if m.term < self.term && !matches!(m.kind, MsgType::Prop | MsgType::ReadIndex) {
            if (self.cfg.check_quorum || self.cfg.pre_vote)
                && matches!(m.kind, MsgType::App | MsgType::Heartbeat)
            {
                // 旧的主副本：回一个带着新任期的回答，让它退位
                let mut r = Msg::new(MsgType::AppResp, m.from);
                r.term = self.term;
                self.send(r);
            } else if m.kind == MsgType::PreVote {
                let mut r = Msg::new(MsgType::PreVoteResp, m.from);
                r.term = self.term;
                r.reject = true;
                self.send(r);
            }
            return;
        }

        match m.kind {
            MsgType::Vote | MsgType::PreVote => {
                if !self.is_voter(self.id) {
                    // learner 不投票
                    return;
                }
                let can_vote = self.vote == m.from
                    || (self.vote == 0 && self.leader == 0)
                    || (m.kind == MsgType::PreVote && m.term > self.term);
                let resp = if m.kind == MsgType::Vote {
                    MsgType::VoteResp
                } else {
                    MsgType::PreVoteResp
                };
                let mut r = Msg::new(resp, m.from);
                if can_vote && self.is_up_to_date(m.log_term, m.index) {
                    r.term = m.term;
                    if m.kind == MsgType::Vote {
                        self.election_elapsed = 0;
                        self.vote = m.from;
                    }
                } else {
                    r.term = self.term;
                    r.reject = true;
                }
                self.send(r);
            }
            _ => match self.role {
                Role::Leader => self.step_leader(m),
                Role::Candidate | Role::PreCandidate => self.step_candidate(m),
                Role::Follower => self.step_follower(m),
            },
        }
    }

    fn step_leader(&mut self, m: Msg) {
        match m.kind {
            MsgType::Prop => {
                let batch = m.entries.into_iter().map(|e| (e.kind, e.data)).collect();
                let _ = self.propose(batch);
                return;
            }
            MsgType::ReadIndex => {
                self.leader_read(m.ctx, m.from);
                return;
            }
            _ => {}
        }
        let max_inflight = self.cfg.max_inflight;
        let last = self.last_index();
        let Some(pr) = self.prs.get_mut(&m.from) else {
            return;
        };
        pr.recent_active = true;
        match m.kind {
            MsgType::AppResp => {
                if m.reject {
                    // 跟随者给了它那边可能一致的位置和任期；主副本在自己的日志里再按任期跳一次
                    let rejected = m.index;
                    let stale = match pr.state {
                        PState::Replicate => rejected <= pr.matched,
                        _ => pr.next.saturating_sub(1) != rejected,
                    };
                    if stale {
                        return;
                    }
                    let mut probe = m.reject_hint;
                    if m.log_term > 0 {
                        probe = self.find_conflict_by_term(probe, m.log_term);
                    }
                    let pr = self.prs.get_mut(&m.from).unwrap();
                    if pr.state == PState::Replicate {
                        pr.become_probe();
                    }
                    pr.next = rejected.min(probe + 1).max(pr.matched + 1);
                    pr.paused = false;
                    self.send_append(m.from, true);
                    return;
                }
                let old_paused = pr.is_paused(max_inflight);
                if pr.maybe_update(m.index) {
                    match pr.state {
                        PState::Probe => pr.become_replicate(),
                        PState::Snapshot if pr.matched >= pr.pending_snap => pr.become_probe(),
                        PState::Replicate => pr.free_to(m.index),
                        _ => {}
                    }
                    if self.maybe_commit() {
                        self.bcast_append();
                    } else if old_paused {
                        self.send_append(m.from, false);
                    }
                    // 流水线：还有没发的就接着发
                    while self.send_append(m.from, false) {}
                    if m.from == self.lead_transferee
                        && self.prs.get(&m.from).map(|p| p.matched) == Some(last)
                    {
                        self.send(Msg::new(MsgType::TimeoutNow, m.from));
                    }
                } else if pr.state == PState::Probe && pr.paused {
                    pr.paused = false;
                    self.send_append(m.from, false);
                }
            }
            MsgType::HeartbeatResp => {
                if pr.state == PState::Probe {
                    pr.paused = false;
                }
                // 心跳的回答也让在路上的窗口空出一格（消息可能丢了）
                if pr.state == PState::Replicate && pr.inflight.len() >= max_inflight {
                    pr.inflight.pop_front();
                }
                if pr.matched < last {
                    // 丢了的消息：空的 AppendEntries 会被拒绝，退回 Probe 重发
                    self.send_append(m.from, true);
                }
                self.read_ack(m.ctx, m.from);
            }
            _ => {}
        }
    }

    fn step_candidate(&mut self, m: Msg) {
        match m.kind {
            MsgType::Prop | MsgType::ReadIndex => {}
            MsgType::App | MsgType::Heartbeat | MsgType::Snap => {
                let t = m.term;
                self.become_follower(t, m.from);
                self.step_follower(m);
            }
            MsgType::VoteResp | MsgType::PreVoteResp => {
                let expect = if self.role == Role::PreCandidate {
                    MsgType::PreVoteResp
                } else {
                    MsgType::VoteResp
                };
                if m.kind != expect {
                    return;
                }
                if self.poll(m.from, m.kind, !m.reject) {
                    if self.role == Role::PreCandidate {
                        self.campaign(MsgType::Vote, false);
                    } else {
                        self.become_leader();
                        self.bcast_append();
                    }
                } else if self.lost() {
                    let t = self.term;
                    self.become_follower(t, 0);
                }
            }
            _ => {}
        }
    }

    fn step_follower(&mut self, m: Msg) {
        match m.kind {
            MsgType::Prop => {
                if self.leader != 0 {
                    let mut f = m;
                    f.to = self.leader;
                    self.send(f);
                }
            }
            MsgType::ReadIndex => {
                if self.leader != 0 {
                    let mut f = m;
                    f.to = self.leader;
                    // 保留原来的发送者：主副本要把回答发给它
                    self.msgs.push(f);
                }
            }
            MsgType::App => {
                self.election_elapsed = 0;
                self.leader = m.from;
                self.handle_append(m);
            }
            MsgType::Heartbeat => {
                self.election_elapsed = 0;
                self.leader = m.from;
                self.commit_to(m.commit);
                let mut r = Msg::new(MsgType::HeartbeatResp, m.from);
                r.ctx = m.ctx;
                self.send(r);
            }
            MsgType::Snap => {
                self.election_elapsed = 0;
                self.leader = m.from;
                self.handle_snapshot(m);
            }
            MsgType::ReadIndexResp => {
                self.read_states.push(ReadState {
                    index: m.index,
                    ctx: m.ctx,
                });
            }
            MsgType::TimeoutNow => {
                if self.promotable() {
                    self.hup(true);
                }
            }
            _ => {}
        }
    }

    fn handle_append(&mut self, m: Msg) {
        let mut r = Msg::new(MsgType::AppResp, m.from);
        if m.index < self.committed {
            r.index = self.committed;
            self.send(r);
            return;
        }
        if self.matches(m.index, m.log_term) {
            let n = m.entries.len() as u64;
            let last_new = m.index + n;
            self.append_after(m.entries);
            self.commit_to(m.commit.min(last_new));
            r.index = last_new;
            self.send(r);
        } else {
            // 不一致：给一个提示（不超过 prev、任期不大于主副本那条的最后一条），主副本整段跳过
            r.reject = true;
            r.index = m.index;
            let hint = self.find_conflict_by_term(m.index, m.log_term);
            r.reject_hint = hint;
            r.log_term = self.term_at(hint).unwrap_or(0);
            self.send(r);
        }
    }

    fn handle_snapshot(&mut self, m: Msg) {
        let Some(s) = m.snapshot else { return };
        let mut r = Msg::new(MsgType::AppResp, m.from);
        if s.index <= self.committed {
            r.index = self.committed;
            self.send(r);
            return;
        }
        // 快照之后的日志如果和快照一致就留着，否则全部换掉
        if self.matches(s.index, s.term) {
            self.commit_to(s.index);
            r.index = self.last_index();
            self.send(r);
            return;
        }
        self.snap_index = s.index;
        self.snap_term = s.term;
        self.entries.clear();
        self.committed = s.index;
        self.applied = s.index;
        self.stable = s.index;
        self.conf = s.conf.clone();
        let (term, leader) = (self.term, self.leader);
        self.reset_prs();
        self.term = term;
        self.leader = leader;
        r.index = s.index;
        // 当了主副本以后发给别人的也是这一份（比它旧的快照已经没用了）
        self.snapshot_for_send = Some(s.clone());
        self.pending_snapshot = Some(s);
        self.send(r);
    }

    // ------------------------------------------------------------------ ready / advance

    pub fn hard_state(&self) -> HardState {
        HardState {
            term: self.term,
            vote: self.vote,
            commit: self.committed,
        }
    }

    pub fn has_ready(&self) -> bool {
        !self.msgs.is_empty()
            || !self.msgs_after.is_empty()
            || self.hard_state() != self.prev_hs
            || self.stable < self.last_index()
            || self.pending_snapshot.is_some()
            || self.applied < self.committed.min(self.stable)
            || !self.read_states.is_empty()
    }

    pub fn ready(&mut self) -> Ready {
        let hs = self.hard_state();
        let entries = if self.stable < self.last_index() {
            self.entries_from(self.stable + 1).to_vec()
        } else {
            Vec::new()
        };
        let apply_to = self.committed.min(self.last_index().max(self.stable));
        let committed = if self.applied < apply_to {
            let lo = self.applied + 1;
            self.entries_from(lo)
                .iter()
                .take_while(|e| e.index <= apply_to)
                .cloned()
                .collect()
        } else {
            Vec::new()
        };
        Ready {
            hard_state: (hs != self.prev_hs).then_some(hs),
            entries,
            snapshot: self.pending_snapshot.take(),
            committed,
            msgs: std::mem::take(&mut self.msgs),
            msgs_after_persist: std::mem::take(&mut self.msgs_after),
            read_states: std::mem::take(&mut self.read_states),
        }
    }

    /// 驱动方做完一次 ready：日志写到了 `rd.entries` 的最后一条，`rd.committed` 都应用了。
    pub fn advance(&mut self, rd: &Ready) {
        if let Some(hs) = rd.hard_state {
            self.prev_hs = hs;
        }
        if let Some(e) = rd.entries.last() {
            // 写盘期间可能又被截断过：只有还在日志里的那一条才算
            if self.term_at(e.index) == Some(e.term) {
                self.stable = self.stable.max(e.index);
            }
        }
        if let Some(e) = rd.committed.last() {
            self.applied = self.applied.max(e.index);
        }
        if self.role == Role::Leader {
            let stable = self.stable;
            if let Some(me) = self.prs.get_mut(&self.id) {
                me.maybe_update(stable);
            }
            if self.maybe_commit() {
                self.bcast_append();
            }
        }
    }

    /// 日志压缩到 `index`（必须已应用），`data` 是状态机在那时的快照。
    pub fn compact(&mut self, index: u64, data: Vec<u8>) {
        if index <= self.snap_index || index > self.applied {
            return;
        }
        let term = self.term_at(index).unwrap();
        let k = (index - self.snap_index) as usize;
        self.entries.drain(..k);
        self.snap_index = index;
        self.snap_term = term;
        self.snapshot_for_send = Some(Snapshot {
            index,
            term,
            conf: self.conf.clone(),
            data,
        });
        self.snap_wanted = false;
    }
}

// 快照的内容由驱动方提供；放在结构体外面定义字段太绕，直接加到 Raft 上
impl Raft {
    pub fn set_snapshot_for_send(&mut self, s: Snapshot) {
        self.snapshot_for_send = Some(s);
        self.snap_wanted = false;
    }
}

#[cfg(test)]
#[path = "raft_tests.rs"]
mod tests;
