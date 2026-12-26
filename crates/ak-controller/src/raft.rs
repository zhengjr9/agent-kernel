//! Raft 共识的核心（照 Ongaro & Ousterhout 的论文写）：只管任期、投票、日志、提交和快照，
//! 不碰网络、计时和磁盘。驱动它的是 `ha.rs`：定时调用 [`Raft::campaign`]、[`Raft::broadcast`]，
//! 把收到的消息交给 [`Raft::step`]，把它返回的消息发出去，按脏标记把状态写盘，再把
//! [`Raft::take_apply`] 给出的已提交条目应用到状态机上。这样核心是确定性的，单元测试用一个
//! 模拟网络就能跑选举、日志修复、论文图 8 的提交规则和快照安装。
//!
//! 日志条目的内容（`data`）对核心来说是不透明的字符串；空字符串是新主副本上任时追加的空条目。
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub term: u64,
    pub data: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Follower,
    Candidate,
    Leader,
}

/// 副本之间的消息（RequestVote、AppendEntries、InstallSnapshot 和它们的回答）。
#[derive(Debug, Clone, PartialEq)]
pub enum Msg {
    Vote {
        term: u64,
        from: u64,
        last_index: u64,
        last_term: u64,
    },
    VoteResp {
        term: u64,
        from: u64,
        granted: bool,
    },
    Append {
        term: u64,
        from: u64,
        prev_index: u64,
        prev_term: u64,
        entries: Vec<Entry>,
        commit: u64,
    },
    AppendResp {
        term: u64,
        from: u64,
        ok: bool,
        /// ok 时：跟随者和主副本一致到哪一条
        match_index: u64,
        /// 失败时：主副本下次从哪一条开始发
        hint: u64,
        /// 跟随者应用日志出错，要一份完整快照
        need_snap: bool,
    },
    Snap {
        term: u64,
        from: u64,
        index: u64,
        snap_term: u64,
        data: String,
    },
    SnapResp {
        term: u64,
        from: u64,
        index: u64,
    },
}

impl Msg {
    pub fn term(&self) -> u64 {
        match self {
            Msg::Vote { term, .. }
            | Msg::VoteResp { term, .. }
            | Msg::Append { term, .. }
            | Msg::AppendResp { term, .. }
            | Msg::Snap { term, .. }
            | Msg::SnapResp { term, .. } => *term,
        }
    }
    pub fn from(&self) -> u64 {
        match self {
            Msg::Vote { from, .. }
            | Msg::VoteResp { from, .. }
            | Msg::Append { from, .. }
            | Msg::AppendResp { from, .. }
            | Msg::Snap { from, .. }
            | Msg::SnapResp { from, .. } => *from,
        }
    }
}

/// 一次 AppendEntries 最多带多少条、多少字节
const MAX_BATCH: usize = 64;
const MAX_BATCH_BYTES: usize = 1 << 20;

#[derive(Debug, Clone)]
pub struct Raft {
    pub id: u64,
    /// 所有副本（包括自己）
    pub peers: Vec<u64>,
    pub role: Role,
    pub term: u64,
    pub voted_for: Option<u64>,
    pub leader: Option<u64>,
    /// 快照覆盖到的最后一条（之前的日志已经压缩掉）
    pub snap_index: u64,
    pub snap_term: u64,
    /// 快照的内容（状态机在 snap_index 时的样子）；还没有快照时是空的
    pub snap_data: String,
    /// snap_index 之后的日志：log[k] 的下标是 snap_index + 1 + k
    pub log: Vec<Entry>,
    pub commit: u64,
    pub applied: u64,
    next: BTreeMap<u64, u64>,
    matched: BTreeMap<u64, u64>,
    votes: BTreeSet<u64>,
    /// 收到当前主副本的消息或投出了票：驱动方据此重置选举计时
    pub heard: bool,
    /// 要写盘：任期/投票、整个日志重写（截断或压缩过）、快照
    pub meta_dirty: bool,
    pub log_rewrite: bool,
    pub snap_dirty: bool,
    /// 已经写到磁盘上的日志的最后一条
    pub persisted: u64,
    /// 跟随者刚装了一份快照：驱动方要用它替换状态机
    pub installed: Option<String>,
    /// 跟随者应用日志出错，要主副本发完整快照
    force_snap: bool,
    /// 主副本：有副本要完整快照，驱动方先压缩一次日志
    pub snap_wanted: bool,
}

impl Raft {
    pub fn new(id: u64, peers: Vec<u64>) -> Raft {
        Raft {
            id,
            peers,
            role: Role::Follower,
            term: 0,
            voted_for: None,
            leader: None,
            snap_index: 0,
            snap_term: 0,
            snap_data: String::new(),
            log: Vec::new(),
            commit: 0,
            applied: 0,
            next: BTreeMap::new(),
            matched: BTreeMap::new(),
            votes: BTreeSet::new(),
            heard: false,
            meta_dirty: false,
            log_rewrite: false,
            snap_dirty: false,
            persisted: 0,
            installed: None,
            force_snap: false,
            snap_wanted: false,
        }
    }

    pub fn majority(&self) -> usize {
        self.peers.len() / 2 + 1
    }

    fn others(&self) -> Vec<u64> {
        self.peers
            .iter()
            .copied()
            .filter(|p| *p != self.id)
            .collect()
    }

    pub fn last_index(&self) -> u64 {
        self.snap_index + self.log.len() as u64
    }

    pub fn last_term(&self) -> u64 {
        self.log.last().map(|e| e.term).unwrap_or(self.snap_term)
    }

    /// 第 i 条的任期；已经压缩掉或者还没有时是 None。
    pub fn term_at(&self, i: u64) -> Option<u64> {
        if i == self.snap_index {
            return Some(self.snap_term);
        }
        if i < self.snap_index || i > self.last_index() {
            return None;
        }
        Some(self.log[(i - self.snap_index - 1) as usize].term)
    }

    pub fn entry(&self, i: u64) -> Option<&Entry> {
        if i <= self.snap_index || i > self.last_index() {
            return None;
        }
        self.log.get((i - self.snap_index - 1) as usize)
    }

    fn become_follower(&mut self, term: u64, leader: Option<u64>) {
        if term > self.term {
            self.term = term;
            self.voted_for = None;
            self.meta_dirty = true;
        }
        self.role = Role::Follower;
        self.leader = leader;
        self.votes.clear();
    }

    /// 主副本联系不上多数副本太久，自己退位（任期不变）。
    pub fn step_down(&mut self) {
        let t = self.term;
        self.become_follower(t, None);
    }

    /// 选举超时：任期加一、投自己、向其他副本要票。只有一个副本时直接当选。
    pub fn campaign(&mut self) -> Vec<(u64, Msg)> {
        self.term += 1;
        self.role = Role::Candidate;
        self.voted_for = Some(self.id);
        self.leader = None;
        self.meta_dirty = true;
        self.votes = BTreeSet::from([self.id]);
        if self.votes.len() >= self.majority() {
            return self.become_leader();
        }
        let m = Msg::Vote {
            term: self.term,
            from: self.id,
            last_index: self.last_index(),
            last_term: self.last_term(),
        };
        self.others().into_iter().map(|p| (p, m.clone())).collect()
    }

    fn become_leader(&mut self) -> Vec<(u64, Msg)> {
        self.role = Role::Leader;
        self.leader = Some(self.id);
        self.votes.clear();
        let next = self.last_index() + 1;
        for p in self.others() {
            self.next.insert(p, next);
            self.matched.insert(p, 0);
        }
        // 上任先追加一条本任期的空条目：前任留下的条目要跟着本任期的条目一起才能提交（论文 5.4.2 / 8 节）
        self.log.push(Entry {
            term: self.term,
            data: String::new(),
        });
        self.advance_commit();
        self.broadcast()
    }

    /// 主副本追加一条新条目，返回它的下标。
    pub fn propose(&mut self, data: String) -> Option<u64> {
        if self.role != Role::Leader {
            return None;
        }
        self.log.push(Entry {
            term: self.term,
            data,
        });
        self.advance_commit();
        Some(self.last_index())
    }

    fn advance_commit(&mut self) {
        if self.role != Role::Leader {
            return;
        }
        let last = self.last_index();
        let mut n = last;
        while n > self.commit {
            // 只提交本任期的条目（之前的跟着提交）：论文图 8
            if self.term_at(n) == Some(self.term) {
                let count = 1 + self.matched.values().filter(|m| **m >= n).count();
                if count >= self.majority() {
                    self.commit = n;
                    break;
                }
            } else {
                break;
            }
            n -= 1;
        }
    }

    /// 给一个副本的下一条消息：日志接得上就发 AppendEntries，已经压缩掉了就发快照。
    fn append_for(&mut self, p: u64) -> Msg {
        let next = *self.next.get(&p).unwrap_or(&(self.last_index() + 1));
        if next <= self.snap_index && !self.snap_data.is_empty() {
            return Msg::Snap {
                term: self.term,
                from: self.id,
                index: self.snap_index,
                snap_term: self.snap_term,
                data: self.snap_data.clone(),
            };
        }
        let next = next.max(self.snap_index + 1);
        let prev_index = next - 1;
        let prev_term = self.term_at(prev_index).unwrap_or(0);
        let mut entries = Vec::new();
        let mut bytes = 0;
        let mut i = next;
        while i <= self.last_index() && entries.len() < MAX_BATCH {
            let e = self.entry(i).unwrap().clone();
            bytes += e.data.len();
            entries.push(e);
            if bytes > MAX_BATCH_BYTES {
                break;
            }
            i += 1;
        }
        Msg::Append {
            term: self.term,
            from: self.id,
            prev_index,
            prev_term,
            entries,
            commit: self.commit,
        }
    }

    /// 主副本：给每个副本发一轮（没有新条目时就是心跳）。
    pub fn broadcast(&mut self) -> Vec<(u64, Msg)> {
        if self.role != Role::Leader {
            return Vec::new();
        }
        self.others()
            .into_iter()
            .map(|p| (p, self.append_for(p)))
            .collect()
    }

    /// 处理一条消息，返回要发出去的消息（发给谁, 消息）。
    pub fn step(&mut self, m: Msg) -> Vec<(u64, Msg)> {
        let from = m.from();
        if m.term() > self.term {
            let leader = matches!(m, Msg::Append { .. } | Msg::Snap { .. }).then_some(from);
            self.become_follower(m.term(), leader);
        }
        match m {
            Msg::Vote {
                term,
                from,
                last_index,
                last_term,
            } => {
                let up_to_date = last_term > self.last_term()
                    || (last_term == self.last_term() && last_index >= self.last_index());
                let granted =
                    term == self.term && self.voted_for.is_none_or(|v| v == from) && up_to_date;
                if granted {
                    self.voted_for = Some(from);
                    self.meta_dirty = true;
                    self.heard = true;
                }
                vec![(
                    from,
                    Msg::VoteResp {
                        term: self.term,
                        from: self.id,
                        granted,
                    },
                )]
            }
            Msg::VoteResp {
                term,
                from,
                granted,
            } => {
                if self.role == Role::Candidate && term == self.term && granted {
                    self.votes.insert(from);
                    if self.votes.len() >= self.majority() {
                        return self.become_leader();
                    }
                }
                Vec::new()
            }
            Msg::Append {
                term,
                from,
                prev_index,
                prev_term,
                entries,
                commit,
            } => {
                let r = self.on_append(term, from, prev_index, prev_term, entries, commit);
                vec![(from, r)]
            }
            Msg::AppendResp {
                term,
                from,
                ok,
                match_index,
                hint,
                need_snap,
            } => {
                if self.role != Role::Leader || term < self.term {
                    return Vec::new();
                }
                if need_snap {
                    self.snap_wanted = true;
                    self.next.insert(from, 0);
                    return Vec::new();
                }
                if ok {
                    let m = self.matched.entry(from).or_insert(0);
                    *m = (*m).max(match_index);
                    let n = self.next.entry(from).or_insert(1);
                    *n = (*n).max(match_index + 1);
                    self.advance_commit();
                    if match_index < self.last_index() {
                        return vec![(from, self.append_for(from))];
                    }
                    Vec::new()
                } else {
                    let floor = self.matched.get(&from).copied().unwrap_or(0) + 1;
                    self.next.insert(from, hint.max(floor).max(1));
                    vec![(from, self.append_for(from))]
                }
            }
            Msg::Snap {
                term,
                from,
                index,
                snap_term,
                data,
            } => {
                if term < self.term {
                    return vec![(
                        from,
                        Msg::SnapResp {
                            term: self.term,
                            from: self.id,
                            index: 0,
                        },
                    )];
                }
                self.become_follower(term, Some(from));
                self.heard = true;
                if index > self.commit || self.force_snap {
                    // 日志里已经有快照最后那一条：保留它后面的条目，否则整个日志作废
                    if self.term_at(index) == Some(snap_term) && index >= self.snap_index {
                        let drop = (index - self.snap_index) as usize;
                        self.log.drain(..drop.min(self.log.len()));
                    } else {
                        self.log.clear();
                    }
                    self.snap_index = index;
                    self.snap_term = snap_term;
                    self.snap_data = data.clone();
                    self.commit = index.max(if self.force_snap { 0 } else { self.commit });
                    self.applied = index;
                    self.installed = Some(data);
                    self.force_snap = false;
                    self.log_rewrite = true;
                    self.snap_dirty = true;
                }
                vec![(
                    from,
                    Msg::SnapResp {
                        term: self.term,
                        from: self.id,
                        index,
                    },
                )]
            }
            Msg::SnapResp { term, from, index } => {
                if self.role != Role::Leader || term < self.term || index == 0 {
                    return Vec::new();
                }
                let m = self.matched.entry(from).or_insert(0);
                *m = (*m).max(index);
                let n = self.next.entry(from).or_insert(1);
                *n = (*n).max(index + 1);
                self.advance_commit();
                if index < self.last_index() {
                    return vec![(from, self.append_for(from))];
                }
                Vec::new()
            }
        }
    }

    fn on_append(
        &mut self,
        term: u64,
        leader: u64,
        mut prev_index: u64,
        mut prev_term: u64,
        mut entries: Vec<Entry>,
        commit: u64,
    ) -> Msg {
        let resp = |s: &Raft, ok: bool, match_index: u64, hint: u64| Msg::AppendResp {
            term: s.term,
            from: s.id,
            ok,
            match_index,
            hint,
            need_snap: false,
        };
        if term < self.term {
            return resp(self, false, 0, 0);
        }
        self.become_follower(term, Some(leader));
        self.heard = true;
        if self.force_snap {
            return Msg::AppendResp {
                term: self.term,
                from: self.id,
                ok: false,
                match_index: 0,
                hint: 0,
                need_snap: true,
            };
        }
        // 快照之前的条目都已提交、和主副本一致：跳过
        if prev_index < self.snap_index {
            let skip = (self.snap_index - prev_index) as usize;
            if skip >= entries.len() {
                let m = prev_index + entries.len() as u64;
                return resp(self, true, m.max(0), 0);
            }
            prev_term = entries[skip - 1].term;
            entries.drain(..skip);
            prev_index = self.snap_index;
            if prev_term != self.snap_term {
                // 不可能发生（快照里的条目已提交）；保险起见当成冲突
                return resp(self, false, 0, self.snap_index + 1);
            }
        }
        match self.term_at(prev_index) {
            None => return resp(self, false, 0, self.last_index() + 1),
            Some(t) if t != prev_term => {
                // 跳过冲突任期的所有条目，少来回几次
                let mut i = prev_index;
                while i > self.snap_index + 1 && self.term_at(i - 1) == Some(t) {
                    i -= 1;
                }
                return resp(self, false, 0, i);
            }
            Some(_) => {}
        }
        let n = entries.len() as u64;
        for (k, e) in entries.into_iter().enumerate() {
            let idx = prev_index + 1 + k as u64;
            match self.term_at(idx) {
                Some(t) if t == e.term => {}
                Some(_) => {
                    // 冲突：截掉这一条和后面的所有条目（它们一定没提交）
                    self.log.truncate((idx - self.snap_index - 1) as usize);
                    self.log_rewrite = true;
                    self.persisted = self.persisted.min(idx - 1);
                    self.log.push(e);
                }
                None => self.log.push(e),
            }
        }
        let last_new = prev_index + n;
        if commit > self.commit {
            self.commit = commit.min(last_new).max(self.commit);
        }
        resp(self, true, last_new, 0)
    }

    /// 已提交还没应用的条目（下标, 条目），取走就算应用了。
    pub fn take_apply(&mut self) -> Vec<(u64, Entry)> {
        let mut out = Vec::new();
        while self.applied < self.commit {
            let i = self.applied + 1;
            match self.entry(i) {
                Some(e) => out.push((i, e.clone())),
                None => break,
            }
            self.applied = i;
        }
        out
    }

    /// 应用到 `index` 的状态机快照：压缩掉它之前（含）的日志。
    pub fn compact(&mut self, index: u64, data: String) {
        if index <= self.snap_index || index > self.applied {
            return;
        }
        let t = self.term_at(index).unwrap_or(self.snap_term);
        let drop = (index - self.snap_index) as usize;
        self.log.drain(..drop);
        self.snap_index = index;
        self.snap_term = t;
        self.snap_data = data;
        self.log_rewrite = true;
        self.snap_dirty = true;
        self.snap_wanted = false;
        // 要快照的副本：下次发快照
        for (p, n) in self.next.iter_mut() {
            if *n == 0 {
                *n = index;
            }
            let _ = p;
        }
    }

    /// 跟随者应用日志出错：下次回主副本时要一份完整快照。
    pub fn force_snapshot(&mut self) {
        self.force_snap = true;
    }

    /// 主副本：各副本一致到哪一条（状态页用）。
    pub fn match_of(&self, p: u64) -> u64 {
        if p == self.id {
            self.last_index()
        } else {
            self.matched.get(&p).copied().unwrap_or(0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeMap, BTreeSet, VecDeque};

    /// 模拟网络：消息排队，按顺序投递；down 的副本收不到也发不出。
    struct Net {
        nodes: BTreeMap<u64, Raft>,
        queue: VecDeque<(u64, Msg)>,
        down: BTreeSet<u64>,
        /// 状态机：每个副本应用过的条目
        applied: BTreeMap<u64, Vec<(u64, String)>>,
    }

    impl Net {
        fn new(n: u64) -> Net {
            let peers: Vec<u64> = (1..=n).collect();
            Net {
                nodes: peers
                    .iter()
                    .map(|i| (*i, Raft::new(*i, peers.clone())))
                    .collect(),
                queue: VecDeque::new(),
                down: BTreeSet::new(),
                applied: BTreeMap::new(),
            }
        }
        fn send(&mut self, msgs: Vec<(u64, Msg)>) {
            self.queue.extend(msgs);
        }
        fn run(&mut self) {
            let mut steps = 0;
            while let Some((to, m)) = self.queue.pop_front() {
                steps += 1;
                assert!(steps < 100_000, "message storm");
                if self.down.contains(&to) || self.down.contains(&m.from()) {
                    continue;
                }
                let out = self.nodes.get_mut(&to).unwrap().step(m);
                self.queue.extend(out);
                self.apply(to);
            }
        }
        fn apply(&mut self, id: u64) {
            let r = self.nodes.get_mut(&id).unwrap();
            if let Some(data) = r.installed.take() {
                // 快照内容是“应用到这一条为止的条目”，模拟时用逗号连起来的下标
                let v: Vec<(u64, String)> = data
                    .split(',')
                    .filter(|x| !x.is_empty())
                    .map(|x| {
                        let (i, d) = x.split_once(':').unwrap();
                        (i.parse().unwrap(), d.to_string())
                    })
                    .collect();
                self.applied.insert(id, v);
            }
            let r = self.nodes.get_mut(&id).unwrap();
            for (i, e) in r.take_apply() {
                self.applied.entry(id).or_default().push((i, e.data));
            }
        }
        fn campaign(&mut self, id: u64) {
            let m = self.nodes.get_mut(&id).unwrap().campaign();
            self.apply(id);
            self.send(m);
            self.run();
        }
        /// 当选后马上“掉线”：上任时的空条目留在自己日志里，没发出去
        fn elect_quietly(&mut self, id: u64) {
            let m = self.nodes.get_mut(&id).unwrap().campaign();
            self.send(m);
            while let Some((to, m)) = self.queue.pop_front() {
                if self.down.contains(&to) || self.down.contains(&m.from()) {
                    continue;
                }
                let out = self.nodes.get_mut(&to).unwrap().step(m);
                if self.node(id).role == Role::Leader {
                    self.queue.clear();
                    break;
                }
                self.queue.extend(out);
            }
            assert_eq!(self.node(id).role, Role::Leader);
        }
        fn propose(&mut self, id: u64, d: &str) -> Option<u64> {
            let i = self.nodes.get_mut(&id).unwrap().propose(d.into());
            self.apply(id);
            i
        }
        fn heartbeat(&mut self, id: u64) {
            let m = self.nodes.get_mut(&id).unwrap().broadcast();
            self.send(m);
            self.run();
        }
        fn node(&self, id: u64) -> &Raft {
            &self.nodes[&id]
        }
        fn leaders(&self) -> Vec<u64> {
            self.nodes
                .values()
                .filter(|r| r.role == Role::Leader)
                .map(|r| r.id)
                .collect()
        }
        fn data(&self, id: u64) -> Vec<String> {
            self.applied
                .get(&id)
                .map(|v| {
                    v.iter()
                        .filter(|(_, d)| !d.is_empty())
                        .map(|(_, d)| d.clone())
                        .collect()
                })
                .unwrap_or_default()
        }
    }

    #[test]
    fn elects_one_leader_and_replicates() {
        let mut n = Net::new(3);
        n.campaign(1);
        assert_eq!(n.leaders(), [1]);
        assert_eq!(n.node(2).leader, Some(1));
        assert_eq!(
            n.propose(1, "a"),
            Some(2),
            "index 1 is the leader's empty entry"
        );
        n.heartbeat(1);
        n.propose(1, "b");
        n.heartbeat(1);
        n.heartbeat(1);
        for id in 1..=3 {
            assert_eq!(n.data(id), ["a", "b"], "replica {id}");
            assert_eq!(n.node(id).commit, 3);
        }
        // 一个任期只投一次票
        let mut r = Raft::new(9, vec![8, 9, 10]);
        let v = |c| Msg::Vote {
            term: 1,
            from: c,
            last_index: 0,
            last_term: 0,
        };
        assert!(matches!(
            r.step(v(8))[0].1,
            Msg::VoteResp { granted: true, .. }
        ));
        assert!(matches!(
            r.step(v(10))[0].1,
            Msg::VoteResp { granted: false, .. }
        ));
    }

    #[test]
    fn split_vote_then_a_later_term_wins() {
        let mut n = Net::new(4);
        // 1 和 2 同时参选：各投自己，3 投给 1、4 投给 2，谁都没有多数
        let m1 = n.nodes.get_mut(&1).unwrap().campaign();
        let m2 = n.nodes.get_mut(&2).unwrap().campaign();
        let pick = |m: Vec<(u64, Msg)>, to: u64| m.into_iter().filter(|(t, _)| *t == to).collect();
        n.send(pick(m1.clone(), 3));
        n.send(pick(m2.clone(), 4));
        n.send(pick(m1, 2));
        n.send(pick(m2, 1));
        n.run();
        assert!(n.leaders().is_empty(), "split vote: {:?}", n.leaders());
        // 下一个任期 3 参选（日志一样新），拿到多数
        n.campaign(3);
        assert_eq!(n.leaders(), [3]);
        assert_eq!(n.node(1).term, 2);
    }

    #[test]
    fn stale_log_cannot_win_and_divergent_logs_are_repaired() {
        let mut n = Net::new(3);
        n.campaign(1);
        n.propose(1, "a");
        n.heartbeat(1);
        // 3 掉线期间 1 又写了两条
        n.down.insert(3);
        n.propose(1, "b");
        n.propose(1, "c");
        n.heartbeat(1);
        // 1 也掉线了，而且它在最后一刻自己写了一条没发出去的
        n.propose(1, "lost");
        n.down = BTreeSet::from([1]);
        // 3 的日志旧：2 不投给它
        n.campaign(3);
        assert!(n.leaders().is_empty() || n.leaders() == [1]);
        n.campaign(2);
        assert!(n.leaders().contains(&2));
        n.propose(2, "d");
        n.heartbeat(2);
        // 1 回来：它那条没提交的被截掉，换成新主副本的
        n.down.clear();
        n.heartbeat(2);
        n.heartbeat(2);
        for id in 1..=3 {
            assert_eq!(n.data(id), ["a", "b", "c", "d"], "replica {id}");
            let r = n.node(id);
            assert!(r.log.iter().all(|e| e.data != "lost"));
        }
        assert!(n.node(1).log_rewrite, "the conflicting entry was truncated");
    }

    #[test]
    fn figure_8_old_term_entries_commit_only_with_a_current_term_entry() {
        let mut n = Net::new(5);
        // (a) 1 当选任期 1… 先把任期推到 2：1 当选两次
        n.campaign(1);
        n.down = BTreeSet::from([3, 4, 5]);
        n.campaign(1); // 任期 2，拿不到多数（只有 2 在线）
        n.down.clear();
        n.campaign(1); // 任期 3，当选
        assert_eq!(n.leaders(), [1]);
        let t1 = n.node(1).term;
        // 1 写了一条，只复制给 2
        n.down = BTreeSet::from([3, 4, 5]);
        let idx = n.propose(1, "x").unwrap();
        n.heartbeat(1);
        assert_eq!(n.node(2).term_at(idx), Some(t1));
        // (b) 1 挂了，5 用 3、4 的票当选，在同一个下标写了自己的条目（没复制出去）
        n.down = BTreeSet::from([1, 2]);
        n.elect_quietly(5);
        n.down = BTreeSet::from([1, 2, 3, 4]);
        n.propose(5, "y");
        // (c) 5 挂了，1 回来，用 2、3 的票当选，把旧任期那条复制给 3：它在多数副本上了，但不能算提交
        n.down = BTreeSet::from([4, 5]);
        // 1 重启时任期落后（3 在任期 4 已经投给了 5）：第一次参选拿不到多数，下一个任期当选
        let _ = n.nodes.get_mut(&1).unwrap().campaign();
        n.elect_quietly(1);
        let t3 = n.node(1).term;
        assert!(t3 > n.node(5).term);
        // 上任时追加的空条目还没复制：模拟它只把旧条目复制给 3（截断成只带到 idx）
        let r = n.nodes.get_mut(&1).unwrap();
        let prev_term = r.term_at(idx - 1).unwrap();
        let old = r.entry(idx).unwrap().clone();
        let commit = r.commit;
        n.send(vec![(
            3,
            Msg::Append {
                term: t3,
                from: 1,
                prev_index: idx - 1,
                prev_term,
                entries: vec![old],
                commit,
            },
        )]);
        n.run();
        assert_eq!(n.node(3).term_at(idx), Some(t1));
        assert!(
            n.node(1).commit < idx,
            "an entry from an old term must not be committed by counting replicas"
        );
        // (e) 1 把本任期的条目复制到多数：这时之前的条目跟着提交
        n.heartbeat(1);
        n.heartbeat(1);
        assert!(n.node(1).commit > idx);
        assert!(n.data(1).contains(&"x".to_string()));
        // 5 回来以后它那条 y 被覆盖
        n.down.clear();
        n.heartbeat(1);
        n.heartbeat(1);
        assert!(!n.data(5).contains(&"y".to_string()));
        assert_eq!(n.data(5), n.data(1));
    }

    #[test]
    fn lagging_follower_gets_a_snapshot() {
        let mut n = Net::new(3);
        n.campaign(1);
        n.down.insert(3);
        for i in 0..10 {
            n.propose(1, &format!("e{i}"));
            n.heartbeat(1);
        }
        // 主副本压缩日志（快照内容在模拟里就是应用过的条目）
        let snap: String = n.applied[&1]
            .iter()
            .map(|(i, d)| format!("{i}:{d},"))
            .collect();
        let at = n.node(1).applied;
        n.nodes.get_mut(&1).unwrap().compact(at, snap);
        assert!(n.node(1).log.is_empty());
        n.propose(1, "after");
        n.heartbeat(1);
        // 3 回来：日志已经压缩掉了，先装快照再接着复制
        n.down.clear();
        n.heartbeat(1);
        n.heartbeat(1);
        let r3 = n.node(3);
        assert_eq!(r3.snap_index, at);
        assert_eq!(r3.commit, n.node(1).commit);
        assert_eq!(n.data(3), n.data(1));
        assert!(n.data(3).contains(&"after".to_string()));
        // 跟随者应用出错时要一份完整快照
        n.nodes.get_mut(&2).unwrap().force_snapshot();
        n.heartbeat(1);
        assert!(n.node(1).snap_wanted);
        let at = n.node(1).applied;
        let snap: String = n.applied[&1]
            .iter()
            .map(|(i, d)| format!("{i}:{d},"))
            .collect();
        n.nodes.get_mut(&1).unwrap().compact(at, snap);
        n.heartbeat(1);
        n.heartbeat(1);
        assert_eq!(n.node(2).snap_index, at);
        assert_eq!(n.data(2), n.data(1));
    }

    #[test]
    fn single_replica_commits_alone() {
        let mut r = Raft::new(1, vec![1]);
        assert!(r.campaign().is_empty());
        assert_eq!(r.role, Role::Leader);
        assert_eq!(r.propose("a".into()), Some(2));
        assert_eq!(r.commit, 2);
        assert_eq!(r.take_apply().len(), 2);
    }
}
