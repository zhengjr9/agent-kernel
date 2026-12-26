//! Raft 核心的测试：一个模拟网络（可以丢消息、分区、乱序、重复），每个副本的“磁盘”就是内存，
//! 状态机是应用过的条目内容的列表。
use super::*;
use crate::codec::{R, W};
use std::collections::BTreeMap;

struct Node {
    r: Raft,
    /// 状态机：应用过的普通条目的内容
    sm: Vec<Vec<u8>>,
    /// 应用过的条目（位置、任期），用来检查各副本的一致
    log: Vec<(u64, u64)>,
    /// “磁盘”上的快照
    snap: Snapshot,
}

struct Net {
    nodes: BTreeMap<Id, Node>,
    queue: VecDeque<Msg>,
    /// 断开的（from, to）
    cut: BTreeSet<(Id, Id)>,
    seed: u64,
    drop_pct: u64,
    dup_pct: u64,
    reorder: bool,
    /// 每个任期的主副本（检查同一任期最多一个）
    leaders: BTreeMap<u64, Id>,
    trace: Id,
}

thread_local! {
    static SEED: std::cell::Cell<u64> = const { std::cell::Cell::new(7) };
}

fn cfg(id: Id) -> Config {
    let mut c = Config::new(id);
    c.seed = SEED.with(|s| s.get());
    c.max_inflight = 8;
    c.max_size_per_msg = 4096;
    c
}

fn sm_snapshot(sm: &[Vec<u8>]) -> Vec<u8> {
    let mut w = W::new();
    w.u(sm.len() as u64);
    for d in sm {
        w.bytes(d);
    }
    w.b
}

fn sm_restore(b: &[u8]) -> Vec<Vec<u8>> {
    let mut r = R::new(b);
    let n = r.u().unwrap();
    (0..n).map(|_| r.vec().unwrap()).collect()
}

impl Net {
    fn new(n: u64) -> Net {
        let voters: BTreeSet<Id> = (1..=n).collect();
        let mut nodes = BTreeMap::new();
        for id in 1..=n {
            let snap = Snapshot {
                conf: ConfState {
                    voters: voters.clone(),
                    learners: BTreeSet::new(),
                },
                ..Default::default()
            };
            nodes.insert(
                id,
                Node {
                    r: Raft::new(cfg(id), &snap, Vec::new(), HardState::default()),
                    sm: Vec::new(),
                    log: Vec::new(),
                    snap: Snapshot::default(),
                },
            );
        }
        Net {
            nodes,
            queue: VecDeque::new(),
            cut: BTreeSet::new(),
            seed: 0x1234_5678,
            drop_pct: 0,
            dup_pct: 0,
            reorder: false,
            leaders: BTreeMap::new(),
            trace: 0,
        }
    }

    fn add_empty(&mut self, id: Id) {
        // 新成员从空的日志开始，等主副本发快照或日志；启动时的配置是集群现在的成员
        // （和 etcd 的 --initial-cluster-state existing 一样）
        let conf = self.nodes.values().next().unwrap().r.conf.clone();
        let snap = Snapshot {
            conf,
            ..Default::default()
        };
        self.nodes.insert(
            id,
            Node {
                r: Raft::new(cfg(id), &snap, Vec::new(), HardState::default()),
                sm: Vec::new(),
                log: Vec::new(),
                snap,
            },
        );
    }

    fn rand(&mut self) -> u64 {
        let mut x = self.seed;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.seed = x;
        x
    }

    /// 处理一个副本的 ready：“写盘”、应用、发消息。
    fn process(&mut self, id: Id) {
        let Some(n) = self.nodes.get_mut(&id) else {
            return;
        };
        if !n.r.has_ready() {
            return;
        }
        let rd = n.r.ready();
        if let Some(s) = &rd.snapshot {
            n.sm = sm_restore(&s.data);
            n.log.retain(|(i, _)| *i <= s.index);
            n.snap = s.clone();
        }
        for e in &rd.committed {
            match e.kind {
                Kind::Normal => {
                    if !e.data.is_empty() {
                        n.sm.push(e.data.clone());
                    }
                }
                Kind::Conf => {
                    let cc = ConfChange::decode(&e.data).unwrap();
                    n.r.apply_conf(&cc);
                }
            }
            n.log.push((e.index, e.term));
        }
        n.r.advance(&rd);
        if n.r.role == Role::Leader {
            let t = n.r.term;
            let prev = *self.leaders.entry(t).or_insert(id);
            assert_eq!(prev, id, "two leaders in term {t}");
        }
        for m in rd.msgs.into_iter().chain(rd.msgs_after_persist) {
            self.queue.push_back(m);
        }
    }

    fn process_all(&mut self) {
        let ids: Vec<Id> = self.nodes.keys().copied().collect();
        for id in ids {
            self.process(id);
        }
    }

    /// 送消息直到网络安静（或者到上限）。
    fn deliver(&mut self) {
        let mut rounds = 0;
        loop {
            self.process_all();
            if self.queue.is_empty() {
                if self.nodes.values().any(|n| n.r.has_ready()) {
                    continue;
                }
                break;
            }
            rounds += 1;
            if rounds > 100_000 {
                let tail: Vec<String> = self
                    .queue
                    .iter()
                    .take(12)
                    .map(|m| {
                        format!(
                            "{:?} {}->{} t{} i{} lt{} rej{} n{} c{}",
                            m.kind,
                            m.from,
                            m.to,
                            m.term,
                            m.index,
                            m.log_term,
                            m.reject,
                            m.entries.len(),
                            m.commit
                        )
                    })
                    .collect();
                panic!(
                    "seed {}: network did not quiesce: {tail:#?}",
                    SEED.with(|s| s.get())
                );
            }
            if self.reorder && self.queue.len() > 1 && self.rand() % 3 == 0 {
                let k = (self.rand() % self.queue.len() as u64) as usize;
                let m = self.queue.remove(k).unwrap();
                self.queue.push_front(m);
            }
            let m = self.queue.pop_front().unwrap();
            if self.cut.contains(&(m.from, m.to)) {
                continue;
            }
            if self.drop_pct > 0 && self.rand() % 100 < self.drop_pct {
                continue;
            }
            if self.dup_pct > 0 && self.rand() % 100 < self.dup_pct {
                self.queue.push_back(m.clone());
            }
            let to = m.to;
            if self.trace != 0 && (m.to == self.trace || m.from == self.trace) {
                eprintln!(
                    "{:?} {}->{} t{} i{} lt{} rej{} n{} c{} snap{:?}",
                    m.kind,
                    m.from,
                    m.to,
                    m.term,
                    m.index,
                    m.log_term,
                    m.reject,
                    m.entries.len(),
                    m.commit,
                    m.snapshot.as_ref().map(|s| s.index)
                );
            }
            if let Some(n) = self.nodes.get_mut(&to) {
                n.r.step(m);
            }
            self.process(to);
        }
    }

    fn tick(&mut self, n: usize) {
        for _ in 0..n {
            let ids: Vec<Id> = self.nodes.keys().copied().collect();
            for id in ids {
                self.nodes.get_mut(&id).unwrap().r.tick();
            }
            self.deliver();
        }
    }

    fn leader(&self) -> Option<Id> {
        let ls: Vec<Id> = self
            .nodes
            .iter()
            .filter(|(_, n)| n.r.role == Role::Leader)
            .map(|(i, _)| *i)
            .collect();
        // 可能有一个过期的主副本还没发现（被隔离）：取任期最大的
        ls.into_iter().max_by_key(|i| self.nodes[i].r.term)
    }

    fn elect(&mut self, id: Id) {
        self.nodes.get_mut(&id).unwrap().r.hup(false);
        self.deliver();
        assert_eq!(
            self.nodes[&id].r.role,
            Role::Leader,
            "node {id} did not win"
        );
    }

    fn propose(&mut self, id: Id, d: &str) -> Result<(), ProposeError> {
        let r = self
            .nodes
            .get_mut(&id)
            .unwrap()
            .r
            .propose(vec![(Kind::Normal, d.as_bytes().to_vec())]);
        self.deliver();
        r
    }

    fn conf(&mut self, id: Id, change: Change, who: Id) -> Result<(), ProposeError> {
        let cc = ConfChange {
            change,
            id: who,
            ctx: Vec::new(),
        };
        let r = self
            .nodes
            .get_mut(&id)
            .unwrap()
            .r
            .propose(vec![(Kind::Conf, cc.encode())]);
        self.deliver();
        r
    }

    fn sm(&self, id: Id) -> Vec<String> {
        self.nodes[&id]
            .sm
            .iter()
            .map(|d| String::from_utf8_lossy(d).into_owned())
            .collect()
    }

    fn isolate(&mut self, id: Id) {
        let ids: Vec<Id> = self.nodes.keys().copied().collect();
        for o in ids {
            if o != id {
                self.cut.insert((id, o));
                self.cut.insert((o, id));
            }
        }
    }

    /// 压缩一个副本的日志到它已应用的位置。
    fn compact(&mut self, id: Id) {
        let n = self.nodes.get_mut(&id).unwrap();
        let applied = n.r.applied;
        if applied <= n.r.snap_index {
            return;
        }
        let data = sm_snapshot(&n.sm);
        n.snap = Snapshot {
            index: applied,
            term: n.r.term_at(applied).unwrap(),
            conf: n.r.conf.clone(),
            data: data.clone(),
        };
        n.r.compact(applied, data);
    }

    /// 重启一个副本：只留下“写过盘”的东西（硬状态、快照、已写盘的日志），没写盘的丢掉。
    fn restart(&mut self, id: Id) {
        let n = &self.nodes[&id];
        let hs = n.r.hard_state();
        let snap = n.snap.clone();
        let stable = n.r.stable;
        let ents: Vec<Entry> =
            n.r.entries_from(snap.index + 1)
                .iter()
                .filter(|e| e.index <= stable)
                .cloned()
                .collect();
        let hs = HardState {
            commit: hs.commit.min(stable.max(snap.index)),
            ..hs
        };
        let snap_for_new = if snap.index == 0 {
            Snapshot {
                conf: ConfState {
                    voters: (1..=5).collect(),
                    learners: BTreeSet::new(),
                },
                ..Default::default()
            }
        } else {
            snap.clone()
        };
        let log: Vec<(u64, u64)> = n
            .log
            .iter()
            .copied()
            .filter(|(i, _)| *i <= snap.index)
            .collect();
        let r = Raft::new(cfg(id), &snap_for_new, ents, hs);
        let sm = if snap.index == 0 {
            Vec::new()
        } else {
            sm_restore(&snap.data)
        };
        self.nodes.insert(id, Node { r, sm, log, snap });
        self.queue.retain(|m| m.to != id);
    }

    fn heal(&mut self) {
        self.cut.clear();
    }

    /// 应用过的条目在任何两个副本上，同一个位置一定是同一条（状态机安全性）。
    fn check_safety(&self) {
        let mut at: BTreeMap<u64, u64> = BTreeMap::new();
        for n in self.nodes.values() {
            for (i, t) in &n.log {
                let prev = *at.entry(*i).or_insert(*t);
                assert_eq!(prev, *t, "different entries applied at index {i}");
            }
        }
    }
}

#[test]
fn elects_one_leader_and_replicates() {
    let mut net = Net::new(3);
    net.tick(30);
    let l = net.leader().expect("a leader");
    assert_eq!(
        net.nodes
            .values()
            .filter(|n| n.r.role == Role::Leader)
            .count(),
        1
    );
    for i in 0..5 {
        net.propose(l, &format!("v{i}")).unwrap();
    }
    for id in 1..=3 {
        assert_eq!(net.sm(id), vec!["v0", "v1", "v2", "v3", "v4"], "node {id}");
    }
    // 跟随者的提案转给主副本
    let f = (1..=3).find(|i| *i != l).unwrap();
    net.propose(f, "from-follower").unwrap();
    for id in 1..=3 {
        assert_eq!(net.sm(id).last().unwrap(), "from-follower");
    }
    net.check_safety();
}

#[test]
fn single_voter_commits_alone() {
    let mut net = Net::new(1);
    net.elect(1);
    net.propose(1, "a").unwrap();
    assert_eq!(net.sm(1), vec!["a"]);
    // 读请求马上确认
    net.nodes.get_mut(&1).unwrap().r.read_index(9).unwrap();
    let rd = net.nodes.get_mut(&1).unwrap().r.ready();
    assert_eq!(rd.read_states, vec![ReadState { index: 2, ctx: 9 }]);
}

#[test]
fn prevote_keeps_an_isolated_node_from_raising_the_term() {
    let mut net = Net::new(3);
    net.elect(1);
    net.propose(1, "a").unwrap();
    let term = net.nodes[&1].r.term;
    net.isolate(3);
    net.tick(100);
    // 被隔离的副本只做预投票，任期不涨
    assert_eq!(net.nodes[&3].r.term, term);
    assert_ne!(net.nodes[&3].r.role, Role::Leader);
    net.heal();
    net.tick(5);
    // 回来以后不打断原来的主副本
    assert_eq!(net.leader(), Some(1));
    assert_eq!(net.nodes[&1].r.term, term);
    net.propose(1, "b").unwrap();
    assert_eq!(net.sm(3), vec!["a", "b"]);
}

#[test]
fn check_quorum_makes_an_isolated_leader_step_down() {
    let mut net = Net::new(3);
    net.elect(1);
    net.isolate(1);
    net.tick(25);
    assert_ne!(net.nodes[&1].r.role, Role::Leader, "old leader still leads");
    let l = net.leader().expect("new leader");
    assert_ne!(l, 1);
    net.heal();
    net.tick(5);
    net.propose(l, "x").unwrap();
    assert_eq!(net.sm(1), vec!["x"]);
}

#[test]
fn divergent_uncommitted_entries_are_overwritten() {
    let mut net = Net::new(3);
    net.elect(1);
    net.propose(1, "a").unwrap();
    // 1 被隔离后自己追加的条目提交不了
    net.isolate(1);
    for i in 0..5 {
        let _ = net.propose(1, &format!("lost{i}"));
    }
    net.tick(30);
    let l = net.leader().unwrap();
    assert_ne!(l, 1);
    net.propose(l, "b").unwrap();
    net.propose(l, "c").unwrap();
    net.heal();
    net.tick(10);
    for id in 1..=3 {
        assert_eq!(net.sm(id), vec!["a", "b", "c"], "node {id}");
    }
    net.check_safety();
}

#[test]
fn pipelining_keeps_several_appends_in_flight() {
    let mut net = Net::new(3);
    net.elect(1);
    net.propose(1, "warm").unwrap();
    // 不送回答：主副本照样一批批地发（Replicate 状态），最多 max_inflight 条在路上
    let l = net.nodes.get_mut(&1).unwrap();
    for i in 0..20 {
        l.r.propose(vec![(Kind::Normal, format!("p{i}").into_bytes())])
            .unwrap();
    }
    let rd = l.r.ready();
    let apps = rd
        .msgs
        .iter()
        .filter(|m| m.kind == MsgType::App && m.to == 2)
        .count();
    assert_eq!(apps, 8, "max_inflight appends to node 2");
    l.r.advance(&rd);
    for m in rd.msgs.into_iter().chain(rd.msgs_after_persist) {
        net.queue.push_back(m);
    }
    net.deliver();
    for id in 1..=3 {
        assert_eq!(net.sm(id).len(), 21, "node {id}");
    }
}

#[test]
fn batches_proposals_into_one_append() {
    let mut net = Net::new(3);
    net.elect(1);
    net.propose(1, "warm").unwrap();
    let l = net.nodes.get_mut(&1).unwrap();
    let batch = (0..50)
        .map(|i| (Kind::Normal, format!("b{i}").into_bytes()))
        .collect();
    l.r.propose(batch).unwrap();
    let rd = l.r.ready();
    let apps: Vec<&Msg> = rd
        .msgs
        .iter()
        .filter(|m| m.kind == MsgType::App && m.to == 2)
        .collect();
    assert_eq!(apps.len(), 1);
    assert_eq!(apps[0].entries.len(), 50);
    // 主副本自己的那份要写盘
    assert_eq!(rd.entries.len(), 50);
}

#[test]
fn read_index_needs_a_quorum_of_heartbeats() {
    let mut net = Net::new(3);
    net.elect(1);
    net.propose(1, "a").unwrap();
    net.nodes.get_mut(&1).unwrap().r.read_index(42).unwrap();
    // 心跳发出去还没回来：还没确认
    let rs: Vec<ReadState> = net.nodes.get_mut(&1).unwrap().r.read_states.clone();
    assert!(rs.is_empty());
    // 拦截读状态：在 process 前取出来
    let mut got = Vec::new();
    for _ in 0..10 {
        let n = net.nodes.get_mut(&1).unwrap();
        got.extend(n.r.read_states.drain(..));
        net.process_all();
        if let Some(m) = net.queue.pop_front() {
            let to = m.to;
            net.nodes.get_mut(&to).unwrap().r.step(m);
        }
    }
    let n = net.nodes.get_mut(&1).unwrap();
    got.extend(n.r.read_states.drain(..));
    assert_eq!(got, vec![ReadState { index: 2, ctx: 42 }]);

    // 被隔离的旧主副本确认不了读
    net.isolate(1);
    net.nodes.get_mut(&1).unwrap().r.read_index(43).unwrap();
    net.deliver();
    assert!(net.nodes[&1].r.read_states.is_empty());
    net.heal();
}

#[test]
fn follower_read_index_goes_through_the_leader() {
    let mut net = Net::new(3);
    net.elect(1);
    net.propose(1, "a").unwrap();
    net.nodes.get_mut(&2).unwrap().r.read_index(7).unwrap();
    // 跟随者的读状态会被 ready 取走，换成手动送消息
    let mut got = Vec::new();
    for _ in 0..50 {
        for id in [1u64, 2, 3] {
            let n = net.nodes.get_mut(&id).unwrap();
            if id == 2 {
                got.extend(n.r.read_states.drain(..));
            }
            let rd = n.r.ready();
            n.r.advance(&rd);
            net.queue.extend(rd.msgs);
            net.queue.extend(rd.msgs_after_persist);
        }
        while let Some(m) = net.queue.pop_front() {
            let to = m.to;
            net.nodes.get_mut(&to).unwrap().r.step(m);
        }
    }
    assert_eq!(got, vec![ReadState { index: 2, ctx: 7 }]);
}

#[test]
fn learner_catches_up_then_is_promoted_and_the_leader_is_removed() {
    let mut net = Net::new(3);
    net.elect(1);
    for i in 0..10 {
        net.propose(1, &format!("v{i}")).unwrap();
    }
    net.add_empty(4);
    net.conf(1, Change::AddLearner, 4).unwrap();
    net.tick(3);
    assert_eq!(net.sm(4).len(), 10, "learner got the log");
    assert!(net.nodes[&1].r.conf.learners.contains(&4));
    // learner 不算多数：断开两个投票成员后提交不了
    net.isolate(2);
    net.isolate(3);
    net.cut.remove(&(1, 4));
    net.cut.remove(&(4, 1));
    let _ = net.propose(1, "no-quorum");
    assert_eq!(net.sm(4).len(), 10);
    net.heal();
    net.tick(3);
    assert_eq!(net.sm(4).len(), 11);
    // 提升为投票成员
    net.conf(1, Change::AddVoter, 4).unwrap();
    net.tick(2);
    assert!(net.nodes[&1].r.conf.voters.contains(&4));
    assert_eq!(net.nodes[&1].r.quorum(), 3);
    // 一个没应用完的配置变更时不能再提一个
    // （这里上一个已经应用了，可以再提）
    net.conf(1, Change::Remove, 1).unwrap();
    net.tick(30);
    let l = net.leader().unwrap();
    assert_ne!(l, 1, "removed leader stepped down");
    assert!(!net.nodes[&l].r.conf.voters.contains(&1));
    net.propose(l, "after").unwrap();
    for id in 2..=4 {
        assert_eq!(net.sm(id).last().unwrap(), "after");
    }
    net.check_safety();
}

#[test]
fn only_one_conf_change_at_a_time() {
    let mut net = Net::new(3);
    net.elect(1);
    let cc = |id| ConfChange {
        change: Change::AddLearner,
        id,
        ctx: Vec::new(),
    };
    let l = &mut net.nodes.get_mut(&1).unwrap().r;
    l.propose(vec![(Kind::Conf, cc(4).encode())]).unwrap();
    assert_eq!(
        l.propose(vec![(Kind::Conf, cc(5).encode())]),
        Err(ProposeError::ConfPending)
    );
}

#[test]
fn leader_transfer() {
    let mut net = Net::new(3);
    net.elect(1);
    net.propose(1, "a").unwrap();
    let term = net.nodes[&1].r.term;
    net.nodes.get_mut(&1).unwrap().r.transfer_leader(3);
    net.deliver();
    assert_eq!(net.leader(), Some(3));
    assert_eq!(net.nodes[&3].r.term, term + 1);
    net.propose(3, "b").unwrap();
    for id in 1..=3 {
        assert_eq!(net.sm(id), vec!["a", "b"]);
    }
}

#[test]
fn a_new_member_gets_a_snapshot_after_compaction() {
    let mut net = Net::new(3);
    net.elect(1);
    for i in 0..30 {
        net.propose(1, &format!("v{i}")).unwrap();
    }
    for id in 1..=3 {
        let n = net.nodes.get_mut(&id).unwrap();
        let applied = n.r.applied;
        let data = sm_snapshot(&n.sm);
        n.r.compact(applied, data);
    }
    net.add_empty(4);
    net.conf(1, Change::AddLearner, 4).unwrap();
    net.tick(5);
    assert_eq!(net.sm(4).len(), 30, "snapshot plus the tail");
    net.propose(1, "tail").unwrap();
    assert_eq!(net.sm(4).last().unwrap(), "tail");
}

#[test]
fn restart_from_persisted_state() {
    let mut net = Net::new(3);
    net.elect(1);
    for i in 0..5 {
        net.propose(1, &format!("v{i}")).unwrap();
    }
    // 2 “重启”：用它的硬状态和日志重建
    let n = &net.nodes[&2];
    let hs = n.r.hard_state();
    let ents = n.r.entries_from(1).to_vec();
    let snap = Snapshot {
        conf: n.r.conf.clone(),
        ..Default::default()
    };
    let r = Raft::new(cfg(2), &snap, ents, hs);
    net.nodes.insert(
        2,
        Node {
            r,
            sm: Vec::new(),
            log: Vec::new(),
            snap: Snapshot::default(),
        },
    );
    net.tick(3);
    // 重放已提交的条目
    assert_eq!(net.sm(2), vec!["v0", "v1", "v2", "v3", "v4"]);
}

/// 随机的丢包、重复、乱序、分区和重启下检查安全性：同一任期最多一个主副本，各副本应用的条目一致；
/// 最后网络恢复，所有副本收敛到同样的状态。
#[test]
fn randomized_faults_keep_logs_consistent() {
    let seeds: Vec<u64> = match std::env::var("RAFT_SEEDS") {
        Ok(v) => {
            let (a, b) = v.split_once('-').unwrap();
            (a.parse().unwrap()..=b.parse().unwrap()).collect()
        }
        Err(_) => (1..=12).collect(),
    };
    for seed in seeds {
        SEED.with(|s| s.set(seed));
        let mut net = Net::new(5);
        net.trace = std::env::var("RAFT_TRACE")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        net.seed = seed.wrapping_mul(0x2545_f491_4f6c_dd1d) | 1;
        net.drop_pct = 10;
        net.dup_pct = 5;
        net.reorder = true;
        let mut proposed = 0;
        for step in 0..1500 {
            match net.rand() % 20 {
                0 => {
                    // 随机分区
                    net.heal();
                    let a = net.rand() % 5 + 1;
                    net.isolate(a);
                }
                1 => net.heal(),
                2..=9 => {
                    if let Some(l) = net.leader() {
                        let _ =
                            net.nodes.get_mut(&l).unwrap().r.propose(vec![(
                                Kind::Normal,
                                format!("s{seed}-{step}").into_bytes(),
                            )]);
                        proposed += 1;
                    }
                }
                10 => {
                    if let Some(l) = net.leader() {
                        let to = net.rand() % 5 + 1;
                        net.nodes.get_mut(&l).unwrap().r.transfer_leader(to);
                    }
                }
                11 => {
                    let id = net.rand() % 5 + 1;
                    net.compact(id);
                }
                12 if step % 3 == 0 => {
                    let id = net.rand() % 5 + 1;
                    net.restart(id);
                }
                _ => {}
            }
            net.tick(1);
            net.check_safety();
        }
        // 恢复：不丢包，等收敛
        net.trace = std::env::var("RAFT_TRACE")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        net.heal();
        net.drop_pct = 0;
        net.dup_pct = 0;
        net.reorder = false;
        net.tick(60);
        let l = net.leader().expect("leader after healing");
        net.propose(l, "final").unwrap();
        net.tick(5);
        let want = net.sm(l);
        assert!(
            want.len() > 10,
            "seed {seed}: only {} of {proposed} committed",
            want.len()
        );
        for id in 1..=5 {
            if net.sm(id) != want {
                let n = &net.nodes[&id].r;
                let lp = &net.nodes[&l].r.prs[&id];
                panic!(
                    "seed {seed} node {id}: has {} want {}; node term {} role {:?} last {} commit {} applied {} stable {} snap {}; leader {l} term {} last {} snap {} sees match {} next {} state {:?} paused {} inflight {:?} active {}",
                    net.sm(id).len(), want.len(), n.term, n.role, n.last_index(), n.committed, n.applied, n.stable, n.snap_index,
                    net.nodes[&l].r.term, net.nodes[&l].r.last_index(), net.nodes[&l].r.snap_index, lp.matched, lp.next, lp.state, lp.paused, lp.inflight, lp.recent_active
                );
            }
        }
        net.check_safety();
    }
}
