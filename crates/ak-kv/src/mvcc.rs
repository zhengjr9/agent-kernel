//! 多版本键值存储（状态机），语义和 etcd v3 的 mvcc 一样：
//! - 每个改动的事务（一次 put / delete / txn）把全局修订号 `rev` 加一，事务里的每个改动有自己的子修订号；
//! - 每个键记着 create_revision、mod_revision、version（从创建起改了几次，删掉后重新从 1 开始）、
//!   lease；历史版本留着，可以按旧的修订号读，也可以从旧的修订号开始 watch；
//! - 压缩（compaction）丢掉某个修订号之前的历史，之后再按更早的修订号读或 watch 报 compacted；
//! - 租约：键挂在租约上，租约撤销（或过期，由主副本提交撤销）时一起删掉。
//!
//! 状态机只由日志驱动：所有副本按同样的顺序应用同样的操作，得到同样的状态（包括修订号）。
use crate::codec::{Res, R, W};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyValue {
    pub key: Vec<u8>,
    pub create_revision: i64,
    pub mod_revision: i64,
    pub version: i64,
    pub value: Vec<u8>,
    pub lease: i64,
}

#[derive(Debug, Clone)]
struct Ver {
    /// 主修订号和子修订号
    rev: i64,
    sub: u32,
    create: i64,
    version: i64,
    lease: i64,
    value: Vec<u8>,
    /// 删除标记
    tomb: bool,
}

#[derive(Debug, Clone, Default)]
struct Hist {
    vers: Vec<Ver>,
}

impl Hist {
    /// 修订号 `at` 时的版本（不存在或已删除时是 None）
    fn at(&self, at: i64) -> Option<&Ver> {
        let i = self.vers.partition_point(|v| v.rev <= at);
        if i == 0 {
            return None;
        }
        let v = &self.vers[i - 1];
        (!v.tomb).then_some(v)
    }
    fn latest(&self) -> Option<&Ver> {
        self.vers.last().filter(|v| !v.tomb)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Version,
    Create,
    Mod,
    Value,
    Lease,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cmp {
    Equal,
    Greater,
    Less,
    NotEqual,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Compare {
    pub target: Target,
    pub result: Cmp,
    pub key: Vec<u8>,
    pub range_end: Vec<u8>,
    /// Version / Create / Mod / Lease 时比较的数
    pub num: i64,
    /// Value 时比较的值
    pub value: Vec<u8>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RangeReq {
    pub key: Vec<u8>,
    pub range_end: Vec<u8>,
    pub limit: i64,
    pub revision: i64,
    pub keys_only: bool,
    pub count_only: bool,
    pub serializable: bool,
    /// 0 不排序（按键升序），1 升序，2 降序（按键）
    pub sort_order: u8,
    /// 按别的字段排序、按修订号过滤（顶层的读和事务里的读都有效）
    pub opts: RangeOpts,
}

/// RangeRequest 里按别的字段排序、按修订号过滤的部分（和 etcd 一样，先全部取出来，过滤、排序以后再截到
/// limit）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RangeOpts {
    /// 0 KEY，1 VERSION，2 CREATE，3 MOD，4 VALUE
    pub sort_target: u8,
    pub min_mod: i64,
    pub max_mod: i64,
    pub min_create: i64,
    pub max_create: i64,
}

impl RangeOpts {
    pub fn is_default(&self) -> bool {
        *self == RangeOpts::default()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PutReq {
    pub key: Vec<u8>,
    pub value: Vec<u8>,
    pub lease: i64,
    pub prev_kv: bool,
    pub ignore_value: bool,
    pub ignore_lease: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeleteReq {
    pub key: Vec<u8>,
    pub range_end: Vec<u8>,
    pub prev_kv: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReqOp {
    Range(RangeReq),
    Put(PutReq),
    Delete(DeleteReq),
    Txn(Box<TxnReq>),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TxnReq {
    pub compare: Vec<Compare>,
    pub success: Vec<ReqOp>,
    pub failure: Vec<ReqOp>,
}

/// 日志里的一条操作。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Op {
    Put(PutReq),
    Delete(DeleteReq),
    Txn(TxnReq),
    Compact(i64),
    LeaseGrant {
        id: i64,
        ttl: i64,
    },
    LeaseRevoke(i64),
    /// 空操作（ReadIndex 不需要；留给以后的检查点）
    Noop,
    /// 改成员的副本地址（etcd 的 MemberUpdate）：成员表在 node.rs 里，状态机只当空操作
    MemberUpdate {
        id: u64,
        peer: String,
    },
    /// 认证和 RBAC 的改动（见 auth.rs）
    Auth(crate::auth::AuthOp),
    /// 租约的检查点：(编号, 剩余秒数)，剩余是 0 时清掉检查点（续期以后）
    LeaseCheckpoint(Vec<(i64, i64)>),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RangeResp {
    pub kvs: Vec<KeyValue>,
    pub more: bool,
    pub count: i64,
    /// 读的是哪个修订号（事务里的读：写之前是当前的，写之后是这次事务的）
    pub rev: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpResp {
    Range(RangeResp),
    Put {
        prev: Option<KeyValue>,
    },
    Delete {
        deleted: i64,
        prev: Vec<KeyValue>,
    },
    Txn {
        succeeded: bool,
        responses: Vec<OpResp>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplyResp {
    Op(OpResp),
    Compacted,
    Lease { id: i64, ttl: i64 },
    LeaseRevoked,
    None,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KvError {
    Compacted,
    FutureRev,
    LeaseNotFound,
    LeaseExists,
    KeyNotFound,
    Invalid(String),
}

impl std::fmt::Display for KvError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // 文字和 etcd 的一样（客户端按文字判断）
        match self {
            KvError::Compacted => {
                f.write_str("etcdserver: mvcc: required revision has been compacted")
            }
            KvError::FutureRev => {
                f.write_str("etcdserver: mvcc: required revision is a future revision")
            }
            KvError::LeaseNotFound => f.write_str("etcdserver: requested lease not found"),
            KvError::LeaseExists => f.write_str("etcdserver: lease already exists"),
            KvError::KeyNotFound => f.write_str("etcdserver: key not found"),
            KvError::Invalid(s) => f.write_str(s),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventType {
    Put,
    Delete,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    pub kind: EventType,
    pub kv: KeyValue,
    pub prev: Option<KeyValue>,
}

#[derive(Debug, Clone)]
pub struct Lease {
    pub id: i64,
    pub ttl: i64,
    pub keys: BTreeSet<Vec<u8>>,
    /// 租约的检查点（etcd 的 remainingTTL）：主副本定期提交的剩余秒数，换主副本以后从它接着倒数；
    /// 0 是没有检查点（从 ttl 起算）
    pub remaining: i64,
}

#[derive(Debug, Default)]
pub struct Mvcc {
    pub rev: i64,
    pub compact_rev: i64,
    keys: BTreeMap<Vec<u8>, Hist>,
    pub leases: BTreeMap<i64, Lease>,
    /// 自动压缩：只留最近这么多个修订号的历史（0 不压缩）
    pub retention: i64,
    /// 当前事务里的改动（写完一个事务以后交给 watch）
    events: Vec<Event>,
    sub: u32,
    /// 有人 watch 时才记事件的内容（没人看时省掉复制）
    pub track_events: bool,
    /// 当前事务改过的键（撤回用）
    touched: Vec<Vec<u8>>,
    /// 每次压缩之前算的压缩点上的哈希：(修订号, 哈希, 那时的压缩点)，留最近 10 个（etcd 的
    /// hashStorage 也这样：HashKV 正好问到一个压缩点时回这里记的，不重新算）
    hashes: std::collections::VecDeque<(i64, u32, i64)>,
    /// 认证的用户、角色和权限（随状态机复制、存进快照）
    pub auth: crate::auth::AuthStore,
}

/// `range_end` 的含义和 etcd 一样：空是单个键，`\0` 是从 key 起的所有键，否则是 [key, range_end)。
pub fn in_range(k: &[u8], key: &[u8], end: &[u8]) -> bool {
    if end.is_empty() {
        k == key
    } else if end == [0] {
        k >= key
    } else {
        k >= key && k < end
    }
}

fn bounds<'a>(key: &'a [u8], end: &'a [u8]) -> (Bound<&'a [u8]>, Bound<&'a [u8]>) {
    if end.is_empty() {
        (Bound::Included(key), Bound::Included(key))
    } else if end == [0] {
        (Bound::Included(key), Bound::Unbounded)
    } else {
        (Bound::Included(key), Bound::Excluded(end))
    }
}

impl Mvcc {
    pub fn new() -> Mvcc {
        Mvcc {
            rev: 1,
            retention: 100_000,
            track_events: true,
            auth: crate::auth::AuthStore::new(),
            ..Default::default()
        }
    }

    /// 状态机占的字节数的估计（etcd 的 boltdb 里每个修订号一条：17 字节的修订号键加 protobuf 的
    /// KeyValue，再加上页和索引的开销，这里按每条 64 字节算）。`endpoint status` 的 DB SIZE 用它。
    pub fn approx_bytes(&self) -> u64 {
        let mut n: u64 = 0;
        for (k, h) in &self.keys {
            for v in &h.vers {
                n += 17 + 64 + k.len() as u64 + v.value.len() as u64;
            }
        }
        // 按 4 KiB 的页向上取整，再加上 boltdb 固定的几页（两个 meta、freelist、根和各个桶）
        let n = n + self.leases.len() as u64 * 48;
        (n.div_ceil(4096) + 6) * 4096
    }

    pub fn key_count(&self) -> usize {
        self.keys.values().filter(|h| h.latest().is_some()).count()
    }

    fn kv(key: &[u8], v: &Ver, keys_only: bool) -> KeyValue {
        KeyValue {
            key: key.to_vec(),
            create_revision: v.create,
            mod_revision: v.rev,
            version: v.version,
            value: if keys_only {
                Vec::new()
            } else {
                v.value.clone()
            },
            lease: v.lease,
        }
    }

    // ------------------------------------------------------------------ 读

    pub fn range(&self, r: &RangeReq) -> Result<RangeResp, KvError> {
        self.range_at(r, self.rev)
    }

    fn range_at(&self, r: &RangeReq, cur: i64) -> Result<RangeResp, KvError> {
        if r.opts.is_default() {
            return self.range_plain(r, cur);
        }
        let o = r.opts;
        let all = RangeReq {
            limit: 0,
            keys_only: false,
            sort_order: 0,
            opts: RangeOpts::default(),
            ..r.clone()
        };
        let mut out = self.range_plain(&all, cur)?;
        out.kvs.retain(|kv| {
            !(o.max_mod != 0 && kv.mod_revision > o.max_mod
                || o.min_mod != 0 && kv.mod_revision < o.min_mod
                || o.max_create != 0 && kv.create_revision > o.max_create
                || o.min_create != 0 && kv.create_revision < o.min_create)
        });
        // 目标不是 KEY 而顺序是 NONE 时按升序（和 etcd 一样）；按键升序就是取出来的顺序
        let order = match (o.sort_target, r.sort_order) {
            (t, 0) if t != 0 => 1,
            (0, 1) => 0,
            (_, s) => s,
        };
        if order != 0 {
            let key = |kv: &KeyValue| -> (i64, Vec<u8>) {
                match o.sort_target {
                    1 => (kv.version, Vec::new()),
                    2 => (kv.create_revision, Vec::new()),
                    3 => (kv.mod_revision, Vec::new()),
                    4 => (0, kv.value.clone()),
                    _ => (0, kv.key.clone()),
                }
            };
            out.kvs.sort_by_key(key);
            if order == 2 {
                out.kvs.reverse();
            }
        }
        // 和 etcd 一样：count 是过滤之前的个数；count_only 时 kvs 本来就是空的
        out.more = false;
        if r.limit > 0 && out.kvs.len() > r.limit as usize {
            out.kvs.truncate(r.limit as usize);
            out.more = true;
        }
        if r.keys_only {
            for kv in &mut out.kvs {
                kv.value.clear();
            }
        }
        Ok(out)
    }

    fn range_plain(&self, r: &RangeReq, cur: i64) -> Result<RangeResp, KvError> {
        let at = if r.revision <= 0 { cur } else { r.revision };
        if at > cur {
            return Err(KvError::FutureRev);
        }
        if r.revision > 0 && at < self.compact_rev {
            return Err(KvError::Compacted);
        }
        if r.key.is_empty() && r.range_end.is_empty() {
            return Err(KvError::Invalid("etcdserver: key is not provided".into()));
        }
        let mut out = RangeResp {
            rev: cur,
            ..Default::default()
        };
        let limit = if r.limit > 0 {
            r.limit as usize
        } else {
            usize::MAX
        };
        let (lo, hi) = bounds(&r.key, &r.range_end);
        let iter = self.keys.range::<[u8], _>((lo, hi));
        let push = |k: &Vec<u8>, h: &Hist, out: &mut RangeResp| {
            if let Some(v) = h.at(at) {
                out.count += 1;
                if !r.count_only && out.kvs.len() < limit {
                    out.kvs.push(Self::kv(k, v, r.keys_only));
                }
            }
        };
        if r.sort_order == 2 {
            for (k, h) in iter.rev() {
                push(k, h, &mut out);
            }
        } else {
            for (k, h) in iter {
                push(k, h, &mut out);
            }
        }
        out.more = (out.count as usize) > out.kvs.len() && !r.count_only;
        Ok(out)
    }

    fn compare_ok(&self, c: &Compare) -> bool {
        let one = |v: Option<&Ver>| -> bool {
            let ord = match c.target {
                Target::Value => match v {
                    None => return false,
                    Some(v) => v.value.as_slice().cmp(c.value.as_slice()),
                },
                _ => {
                    let n = match (c.target, v) {
                        (_, None) => 0,
                        (Target::Version, Some(v)) => v.version,
                        (Target::Create, Some(v)) => v.create,
                        (Target::Mod, Some(v)) => v.rev,
                        (Target::Lease, Some(v)) => v.lease,
                        _ => 0,
                    };
                    n.cmp(&c.num)
                }
            };
            match c.result {
                Cmp::Equal => ord.is_eq(),
                Cmp::Greater => ord.is_gt(),
                Cmp::Less => ord.is_lt(),
                Cmp::NotEqual => ord.is_ne(),
            }
        };
        if c.range_end.is_empty() {
            return one(self.keys.get(&c.key).and_then(|h| h.latest()));
        }
        let (lo, hi) = bounds(&c.key, &c.range_end);
        self.keys
            .range::<[u8], _>((lo, hi))
            .filter_map(|(_, h)| h.latest())
            .all(|v| one(Some(v)))
    }

    /// 事务里的读看到的是事务里前面的写（和 etcd 一样）：在当前修订号 + 1 上读
    fn txn_range(&self, r: &RangeReq, writing: bool) -> Result<RangeResp, KvError> {
        let cur = if writing { self.rev + 1 } else { self.rev };
        let mut r = r.clone();
        if r.revision <= 0 {
            r.revision = 0;
        }
        self.range_at(&r, cur)
    }

    // ------------------------------------------------------------------ 写

    fn write_rev(&self) -> i64 {
        self.rev + 1
    }

    fn do_put(&mut self, p: &PutReq) -> Result<OpResp, KvError> {
        let rev = self.write_rev();
        let sub = self.sub;
        let track = self.track_events;
        // 上一个版本：只取要用的（没人 watch、也不要 prev_kv 时不复制值）
        let (prev_meta, prev) = match self.keys.get(&p.key).and_then(|h| h.latest()) {
            None => (None, None),
            Some(v) => (
                Some((v.create, v.version, v.lease)),
                (track || p.prev_kv || p.ignore_value).then(|| Self::kv(&p.key, v, false)),
            ),
        };
        if (p.ignore_value || p.ignore_lease) && prev_meta.is_none() {
            return Err(KvError::KeyNotFound);
        }
        let value = if p.ignore_value {
            prev.as_ref().unwrap().value.clone()
        } else {
            p.value.clone()
        };
        let lease = if p.ignore_lease {
            prev_meta.unwrap().2
        } else {
            p.lease
        };
        if lease != 0 && !self.leases.contains_key(&lease) {
            return Err(KvError::LeaseNotFound);
        }
        let (create, version) = match prev_meta {
            Some((c, v, _)) => (c, v + 1),
            None => (rev, 1),
        };
        // 租约换了：从旧租约里摘掉
        if let Some((_, _, pl)) = prev_meta {
            if pl != 0 && pl != lease {
                if let Some(l) = self.leases.get_mut(&pl) {
                    l.keys.remove(&p.key);
                }
            }
        }
        if lease != 0 {
            self.leases
                .get_mut(&lease)
                .unwrap()
                .keys
                .insert(p.key.clone());
        }
        let ver = Ver {
            rev,
            sub,
            create,
            version,
            lease,
            value,
            tomb: false,
        };
        let kv = track.then(|| Self::kv(&p.key, &ver, false));
        match self.keys.get_mut(&p.key) {
            Some(h) => h.vers.push(ver),
            None => {
                self.keys.insert(p.key.clone(), Hist { vers: vec![ver] });
            }
        }
        self.touched.push(p.key.clone());
        self.sub += 1;
        if let Some(kv) = kv {
            self.events.push(Event {
                kind: EventType::Put,
                kv,
                prev: prev.clone(),
            });
        }
        Ok(OpResp::Put {
            prev: if p.prev_kv { prev } else { None },
        })
    }

    fn do_delete(&mut self, d: &DeleteReq) -> Result<OpResp, KvError> {
        let rev = self.write_rev();
        let (lo, hi) = bounds(&d.key, &d.range_end);
        let victims: Vec<(Vec<u8>, KeyValue)> = self
            .keys
            .range::<[u8], _>((lo, hi))
            .filter_map(|(k, h)| h.latest().map(|v| (k.clone(), Self::kv(k, v, false))))
            .collect();
        let mut prev = Vec::new();
        for (k, kv) in &victims {
            let sub = self.sub;
            self.sub += 1;
            if kv.lease != 0 {
                if let Some(l) = self.leases.get_mut(&kv.lease) {
                    l.keys.remove(k);
                }
            }
            self.keys.get_mut(k).unwrap().vers.push(Ver {
                rev,
                sub,
                create: 0,
                version: 0,
                lease: 0,
                value: Vec::new(),
                tomb: true,
            });
            self.touched.push(k.clone());
            self.events.push(Event {
                kind: EventType::Delete,
                kv: KeyValue {
                    key: k.clone(),
                    create_revision: 0,
                    mod_revision: rev,
                    version: 0,
                    value: Vec::new(),
                    lease: 0,
                },
                prev: Some(kv.clone()),
            });
            if d.prev_kv {
                prev.push(kv.clone());
            }
        }
        Ok(OpResp::Delete {
            deleted: victims.len() as i64,
            prev,
        })
    }

    fn do_txn(&mut self, t: &TxnReq) -> Result<OpResp, KvError> {
        let ok = t.compare.iter().all(|c| self.compare_ok(c));
        let ops = if ok { &t.success } else { &t.failure };
        // 先检查会失败的（租约不存在等），失败时整个事务不生效（和 etcd 一样）
        let mut responses = Vec::new();
        for op in ops {
            let r = match op {
                ReqOp::Range(r) => OpResp::Range(self.txn_range(r, self.sub > 0)?),
                ReqOp::Put(p) => self.do_put(p)?,
                ReqOp::Delete(d) => self.do_delete(d)?,
                ReqOp::Txn(t) => self.do_txn(t)?,
            };
            responses.push(r);
        }
        Ok(OpResp::Txn {
            succeeded: ok,
            responses,
        })
    }

    /// 检查一个写操作会不会失败（不改状态）：失败的写不增加修订号。
    fn precheck(&self, op: &Op) -> Result<(), KvError> {
        fn put_ok(m: &Mvcc, p: &PutReq) -> Result<(), KvError> {
            if p.lease != 0 && !p.ignore_lease && !m.leases.contains_key(&p.lease) {
                return Err(KvError::LeaseNotFound);
            }
            if (p.ignore_value || p.ignore_lease)
                && m.keys.get(&p.key).and_then(|h| h.latest()).is_none()
            {
                return Err(KvError::KeyNotFound);
            }
            Ok(())
        }
        fn ops_ok(m: &Mvcc, ops: &[ReqOp]) -> Result<(), KvError> {
            for o in ops {
                match o {
                    ReqOp::Put(p) => {
                        if p.lease != 0 && !p.ignore_lease && !m.leases.contains_key(&p.lease) {
                            return Err(KvError::LeaseNotFound);
                        }
                        if (p.ignore_value || p.ignore_lease)
                            && m.keys.get(&p.key).and_then(|h| h.latest()).is_none()
                        {
                            return Err(KvError::KeyNotFound);
                        }
                    }
                    ReqOp::Range(r) => {
                        if r.revision > 0 && r.revision < m.compact_rev {
                            return Err(KvError::Compacted);
                        }
                        if r.revision > m.rev + 1 {
                            return Err(KvError::FutureRev);
                        }
                    }
                    ReqOp::Txn(t) => {
                        ops_ok(m, &t.success)?;
                        ops_ok(m, &t.failure)?;
                    }
                    ReqOp::Delete(_) => {}
                }
            }
            Ok(())
        }
        match op {
            Op::Put(p) => put_ok(self, p),
            Op::Txn(t) => {
                let ok = t.compare.iter().all(|c| self.compare_ok(c));
                ops_ok(self, if ok { &t.success } else { &t.failure })
            }
            _ => Ok(()),
        }
    }

    /// 应用一条操作。返回结果和这次写产生的事件（交给 watch）。
    pub fn apply(&mut self, op: &Op) -> (Result<ApplyResp, KvError>, Vec<Event>) {
        self.sub = 0;
        self.events.clear();
        self.touched.clear();
        if let Err(e) = self.precheck(op) {
            return (Err(e), Vec::new());
        }
        let r = match op {
            Op::Put(p) => self.do_put(p).map(ApplyResp::Op),
            Op::Delete(d) => self.do_delete(d).map(ApplyResp::Op),
            Op::Txn(t) => self.do_txn(t).map(ApplyResp::Op),
            Op::Compact(c) => self.compact(*c).map(|_| ApplyResp::Compacted),
            Op::LeaseGrant { id, ttl } => {
                if self.leases.contains_key(id) {
                    Err(KvError::LeaseExists)
                } else {
                    self.leases.insert(
                        *id,
                        Lease {
                            id: *id,
                            ttl: *ttl,
                            keys: BTreeSet::new(),
                            remaining: 0,
                        },
                    );
                    Ok(ApplyResp::Lease { id: *id, ttl: *ttl })
                }
            }
            Op::LeaseRevoke(id) => match self.leases.remove(id) {
                None => Err(KvError::LeaseNotFound),
                Some(l) => {
                    for k in l.keys {
                        let d = DeleteReq {
                            key: k,
                            range_end: Vec::new(),
                            prev_kv: false,
                        };
                        let _ = self.do_delete(&d);
                    }
                    Ok(ApplyResp::LeaseRevoked)
                }
            },
            Op::Noop | Op::MemberUpdate { .. } => Ok(ApplyResp::None),
            Op::Auth(a) => self
                .auth
                .apply(a)
                .map(|_| ApplyResp::None)
                .map_err(KvError::Invalid),
            Op::LeaseCheckpoint(cps) => {
                for (id, rem) in cps {
                    if let Some(l) = self.leases.get_mut(id) {
                        l.remaining = (*rem).clamp(0, l.ttl);
                    }
                }
                Ok(ApplyResp::None)
            }
        };
        if r.is_err() {
            // precheck 漏掉的失败：撤回这个事务写的东西
            self.rollback();
            return (r, Vec::new());
        }
        let events = std::mem::take(&mut self.events);
        if self.sub > 0 {
            self.rev += 1;
            if self.retention > 0 && self.rev - self.compact_rev > self.retention * 2 {
                let to = self.rev - self.retention;
                let _ = self.compact(to);
            }
        }
        self.sub = 0;
        (r, events)
    }

    fn rollback(&mut self) {
        let rev = self.rev + 1;
        self.events.clear();
        for k in std::mem::take(&mut self.touched) {
            if let Some(h) = self.keys.get_mut(&k) {
                h.vers.retain(|v| v.rev != rev);
                if h.vers.is_empty() {
                    self.keys.remove(&k);
                }
            }
        }
        self.sub = 0;
    }

    /// 压缩到 `to`：丢掉 `to` 之前的历史（`to` 时还在的版本留着）。
    pub fn compact(&mut self, to: i64) -> Result<(), KvError> {
        if to <= self.compact_rev {
            return Err(KvError::Compacted);
        }
        if to > self.rev {
            return Err(KvError::FutureRev);
        }
        if let Ok((h, _)) = self.hash_kv(to) {
            self.hashes.push_back((to, h, self.compact_rev));
            if self.hashes.len() > 10 {
                self.hashes.pop_front();
            }
        }
        self.keys.retain(|_, h| {
            let i = h.vers.partition_point(|v| v.rev <= to);
            // i-1 是 to 时的版本：它之前的都丢掉；它自己是删除标记也丢掉
            if i > 0 {
                let keep_from = if h.vers[i - 1].tomb { i } else { i - 1 };
                h.vers.drain(..keep_from);
            }
            !h.vers.is_empty()
        });
        self.compact_rev = to;
        Ok(())
    }

    /// 从 etcd 的 `key` 桶的内容重建历史（快照恢复用）：(主修订号, 子修订号, 删除标记, 值)，按修订号排好。
    pub fn load_history(
        &mut self,
        hist: Vec<(i64, i64, bool, KeyValue)>,
        compact: i64,
        leases: &[(i64, i64)],
    ) {
        self.keys.clear();
        let mut rev = compact.max(1);
        for (main, sub, tomb, kv) in hist {
            rev = rev.max(main);
            let h = self.keys.entry(kv.key.clone()).or_default();
            h.vers.push(Ver {
                rev: main,
                sub: sub as u32,
                create: kv.create_revision,
                version: kv.version,
                lease: kv.lease,
                value: kv.value,
                tomb,
            });
        }
        // 压缩点上的删除标记 etcd 会留着，akv 不留
        self.keys.retain(|_, h| {
            if let Some(i) = h.vers.iter().position(|v| v.rev > compact) {
                if i > 0 && h.vers[i - 1].tomb {
                    h.vers.drain(..i);
                }
            } else if h.vers.last().is_some_and(|v| v.tomb && v.rev <= compact) {
                h.vers.clear();
            }
            !h.vers.is_empty()
        });
        self.rev = rev;
        self.compact_rev = compact;
        self.leases.clear();
        for &(id, ttl) in leases {
            self.leases.insert(
                id,
                Lease {
                    id,
                    ttl,
                    keys: BTreeSet::new(),
                    remaining: 0,
                },
            );
        }
        let attached: Vec<(i64, Vec<u8>)> = self
            .keys
            .iter()
            .filter_map(|(k, h)| {
                h.latest()
                    .filter(|v| v.lease != 0)
                    .map(|v| (v.lease, k.clone()))
            })
            .collect();
        for (l, k) in attached {
            if let Some(x) = self.leases.get_mut(&l) {
                x.keys.insert(k);
            }
        }
    }

    // ------------------------------------------------------------------ etcd 的 HashKV

    /// etcd 的 boltdb 里 `key` 桶的内容：(修订号键, protobuf 的 KeyValue)，按修订号排好。
    /// 修订号键是 8 字节大端的主修订号、`_`、8 字节大端的子修订号，删除标记后面再加一个 `t`；
    /// 删除标记的值只有键。只取主修订号不大于 `at` 的。
    pub fn bolt_entries(&self, at: i64) -> Vec<(Vec<u8>, Vec<u8>, bool)> {
        let mut out = Vec::new();
        for (k, h) in &self.keys {
            for v in &h.vers {
                if v.rev > at {
                    break;
                }
                out.push((
                    rev_key(v.rev, v.sub as i64, v.tomb),
                    bolt_value(k, v),
                    v.tomb,
                ));
            }
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    /// 和 etcd 的 HashKV 一样的哈希（mvcc/hash.go）：CRC-32C，先写桶名 `key`，再按修订号的顺序写
    /// `key` 桶里主修订号不大于 `rev` 的每条的键和值；压缩点及以前的只算 `rev` 时还会留下的那些版本
    /// （kvindex.Keep：每个键在 `rev` 时的版本，删除标记不算；一个都没有时不过滤），压缩点上的删除
    /// 标记不算。所以 akv 和 etcd 做了同样的写入、同样的压缩以后，`endpoint hashkv` 的数一样。
    /// 返回 (哈希, 用的修订号)。
    pub fn hash_kv(&self, rev: i64) -> Result<(u32, i64), KvError> {
        self.hash_kv_full(rev).map(|(h, at, _)| (h, at))
    }

    /// 同 [`Mvcc::hash_kv`]，再返回算哈希时用的压缩点（压缩点上记下的哈希用的是那时的压缩点）。
    pub fn hash_kv_full(&self, rev: i64) -> Result<(u32, i64, i64), KvError> {
        if let Some(&(r, h, c)) = self.hashes.iter().find(|(r, _, _)| *r == rev && rev > 0) {
            return Ok((h, r, c));
        }
        if rev > 0 && rev < self.compact_rev {
            return Err(KvError::Compacted);
        }
        if rev > 0 && rev > self.rev {
            return Err(KvError::FutureRev);
        }
        let at = if rev <= 0 { self.rev } else { rev };
        let mut keep: BTreeSet<(i64, u32)> = BTreeSet::new();
        for h in self.keys.values() {
            let i = h.vers.partition_point(|v| v.rev <= at);
            if i > 0 && !h.vers[i - 1].tomb {
                keep.insert((h.vers[i - 1].rev, h.vers[i - 1].sub));
            }
        }
        let mut crc = crate::codec::crc32c_update(!0, b"key");
        let mut entries: Vec<(i64, u32, bool, &[u8], &Ver)> = Vec::new();
        for (k, h) in &self.keys {
            for v in &h.vers {
                if v.rev > at {
                    break;
                }
                if v.rev <= self.compact_rev && !keep.is_empty() && !keep.contains(&(v.rev, v.sub))
                {
                    continue;
                }
                if v.rev == self.compact_rev && v.tomb {
                    continue;
                }
                entries.push((v.rev, v.sub, v.tomb, k, v));
            }
        }
        entries.sort_by_key(|e| (e.0, e.1));
        for (r, sub, tomb, k, v) in entries {
            crc = crate::codec::crc32c_update(crc, &rev_key(r, sub as i64, tomb));
            crc = crate::codec::crc32c_update(crc, &bolt_value(k, v));
        }
        Ok((!crc, at, self.compact_rev))
    }

    // ------------------------------------------------------------------ watch 的历史

    /// 从修订号 `from` 起（含）在 [key, end) 里的事件，按修订号排好。
    pub fn history(
        &self,
        key: &[u8],
        end: &[u8],
        from: i64,
        prev_kv: bool,
    ) -> Result<Vec<(i64, u32, Event)>, KvError> {
        if from > 0 && from < self.compact_rev {
            return Err(KvError::Compacted);
        }
        let mut out = Vec::new();
        let (lo, hi) = bounds(key, end);
        for (k, h) in self.keys.range::<[u8], _>((lo, hi)) {
            for (i, v) in h.vers.iter().enumerate() {
                if v.rev < from {
                    continue;
                }
                let prev = if prev_kv && i > 0 && !h.vers[i - 1].tomb {
                    Some(Self::kv(k, &h.vers[i - 1], false))
                } else {
                    None
                };
                let ev = if v.tomb {
                    Event {
                        kind: EventType::Delete,
                        kv: KeyValue {
                            key: k.clone(),
                            create_revision: 0,
                            mod_revision: v.rev,
                            version: 0,
                            value: Vec::new(),
                            lease: 0,
                        },
                        prev,
                    }
                } else {
                    Event {
                        kind: EventType::Put,
                        kv: Self::kv(k, v, false),
                        prev,
                    }
                };
                out.push((v.rev, v.sub, ev));
            }
        }
        out.sort_by_key(|(r, s, _)| (*r, *s));
        Ok(out)
    }

    // ------------------------------------------------------------------ 快照

    pub fn snapshot(&self) -> Vec<u8> {
        let mut w = W::new();
        w.i(self.rev).i(self.compact_rev).i(self.retention);
        w.u(self.keys.len() as u64);
        for (k, h) in &self.keys {
            w.bytes(k).u(h.vers.len() as u64);
            for v in &h.vers {
                w.i(v.rev)
                    .u(v.sub as u64)
                    .i(v.create)
                    .i(v.version)
                    .i(v.lease)
                    .bool(v.tomb)
                    .bytes(&v.value);
            }
        }
        w.u(self.leases.len() as u64);
        for l in self.leases.values() {
            w.i(l.id).i(l.ttl);
        }
        // 后来加的：认证的数据、租约的检查点（老的快照里没有）
        self.auth.encode(&mut w);
        let cps: Vec<&Lease> = self.leases.values().filter(|l| l.remaining > 0).collect();
        w.u(cps.len() as u64);
        for l in cps {
            w.i(l.id).i(l.remaining);
        }
        w.b
    }

    pub fn restore(b: &[u8]) -> Res<Mvcc> {
        let mut r = R::new(b);
        let mut m = Mvcc::new();
        if b.is_empty() {
            return Ok(m);
        }
        m.rev = r.i()?;
        m.compact_rev = r.i()?;
        m.retention = r.i()?;
        let n = r.u()?;
        for _ in 0..n {
            let k = r.vec()?;
            let nv = r.u()?;
            let mut h = Hist::default();
            for _ in 0..nv {
                h.vers.push(Ver {
                    rev: r.i()?,
                    sub: r.u()? as u32,
                    create: r.i()?,
                    version: r.i()?,
                    lease: r.i()?,
                    tomb: r.bool()?,
                    value: r.vec()?,
                });
            }
            m.keys.insert(k, h);
        }
        let nl = r.u()?;
        for _ in 0..nl {
            let id = r.i()?;
            let ttl = r.i()?;
            m.leases.insert(
                id,
                Lease {
                    id,
                    ttl,
                    keys: BTreeSet::new(),
                    remaining: 0,
                },
            );
        }
        if !r.done() {
            m.auth = crate::auth::AuthStore::decode(&mut r)?;
        }
        if !r.done() {
            for _ in 0..r.u()? {
                let (id, rem) = (r.i()?, r.i()?);
                if let Some(l) = m.leases.get_mut(&id) {
                    l.remaining = rem;
                }
            }
        }
        // 租约上的键从键的当前版本算出来
        let attached: Vec<(i64, Vec<u8>)> = m
            .keys
            .iter()
            .filter_map(|(k, h)| {
                h.latest()
                    .filter(|v| v.lease != 0)
                    .map(|v| (v.lease, k.clone()))
            })
            .collect();
        for (l, k) in attached {
            if let Some(x) = m.leases.get_mut(&l) {
                x.keys.insert(k);
            }
        }
        Ok(m)
    }
}

/// etcd 的修订号键（boltdb 的 `key` 桶里的键）
pub fn rev_key(main: i64, sub: i64, tomb: bool) -> Vec<u8> {
    let mut b = Vec::with_capacity(18);
    b.extend_from_slice(&main.to_be_bytes());
    b.push(b'_');
    b.extend_from_slice(&sub.to_be_bytes());
    if tomb {
        b.push(b't');
    }
    b
}

/// boltdb 里的值：mvccpb.KeyValue 的 protobuf；删除标记只有键
fn bolt_value(k: &[u8], v: &Ver) -> Vec<u8> {
    let mut e = crate::pb::Enc::new();
    if v.tomb {
        e.bytes(1, k);
    } else {
        e.bytes(1, k)
            .i64(2, v.create)
            .i64(3, v.rev)
            .i64(4, v.version)
            .bytes(5, &v.value)
            .i64(6, v.lease);
    }
    e.done()
}

// ------------------------------------------------------------------ 编码（日志条目）

fn enc_range_opts(w: &mut W, r: &RangeReq) {
    enc_range(w, r);
    let o = &r.opts;
    w.u(o.sort_target as u64)
        .i(o.min_mod)
        .i(o.max_mod)
        .i(o.min_create)
        .i(o.max_create);
}
fn dec_range_opts(r: &mut R) -> Res<RangeReq> {
    let mut x = dec_range(r)?;
    x.opts = RangeOpts {
        sort_target: r.u()? as u8,
        min_mod: r.i()?,
        max_mod: r.i()?,
        min_create: r.i()?,
        max_create: r.i()?,
    };
    Ok(x)
}
fn enc_range(w: &mut W, r: &RangeReq) {
    w.bytes(&r.key)
        .bytes(&r.range_end)
        .i(r.limit)
        .i(r.revision)
        .bool(r.keys_only)
        .bool(r.count_only)
        .bool(r.serializable)
        .u(r.sort_order as u64);
}
fn dec_range(r: &mut R) -> Res<RangeReq> {
    Ok(RangeReq {
        key: r.vec()?,
        range_end: r.vec()?,
        limit: r.i()?,
        revision: r.i()?,
        keys_only: r.bool()?,
        count_only: r.bool()?,
        serializable: r.bool()?,
        sort_order: r.u()? as u8,
        opts: RangeOpts::default(),
    })
}
fn enc_put(w: &mut W, p: &PutReq) {
    w.bytes(&p.key)
        .bytes(&p.value)
        .i(p.lease)
        .bool(p.prev_kv)
        .bool(p.ignore_value)
        .bool(p.ignore_lease);
}
fn dec_put(r: &mut R) -> Res<PutReq> {
    Ok(PutReq {
        key: r.vec()?,
        value: r.vec()?,
        lease: r.i()?,
        prev_kv: r.bool()?,
        ignore_value: r.bool()?,
        ignore_lease: r.bool()?,
    })
}
fn enc_del(w: &mut W, d: &DeleteReq) {
    w.bytes(&d.key).bytes(&d.range_end).bool(d.prev_kv);
}
fn dec_del(r: &mut R) -> Res<DeleteReq> {
    Ok(DeleteReq {
        key: r.vec()?,
        range_end: r.vec()?,
        prev_kv: r.bool()?,
    })
}
fn enc_txn(w: &mut W, t: &TxnReq) {
    w.u(t.compare.len() as u64);
    for c in &t.compare {
        w.u(c.target as u64)
            .u(c.result as u64)
            .bytes(&c.key)
            .bytes(&c.range_end)
            .i(c.num)
            .bytes(&c.value);
    }
    for ops in [&t.success, &t.failure] {
        w.u(ops.len() as u64);
        for o in ops {
            match o {
                // 带排序 / 过滤的读用新的标签 4（老的日志条目照旧是 0）
                ReqOp::Range(r) if !r.opts.is_default() => {
                    w.u(4);
                    enc_range_opts(w, r)
                }
                ReqOp::Range(r) => {
                    w.u(0);
                    enc_range(w, r)
                }
                ReqOp::Put(p) => {
                    w.u(1);
                    enc_put(w, p)
                }
                ReqOp::Delete(d) => {
                    w.u(2);
                    enc_del(w, d)
                }
                ReqOp::Txn(t) => {
                    w.u(3);
                    enc_txn(w, t)
                }
            }
        }
    }
}
fn dec_txn(r: &mut R, depth: u32) -> Res<TxnReq> {
    if depth > 8 {
        return Err("txn nested too deep".into());
    }
    let mut t = TxnReq::default();
    let n = r.u()?;
    for _ in 0..n {
        let target = match r.u()? {
            0 => Target::Version,
            1 => Target::Create,
            2 => Target::Mod,
            3 => Target::Value,
            4 => Target::Lease,
            x => return Err(format!("bad compare target {x}")),
        };
        let result = match r.u()? {
            0 => Cmp::Equal,
            1 => Cmp::Greater,
            2 => Cmp::Less,
            3 => Cmp::NotEqual,
            x => return Err(format!("bad compare result {x}")),
        };
        t.compare.push(Compare {
            target,
            result,
            key: r.vec()?,
            range_end: r.vec()?,
            num: r.i()?,
            value: r.vec()?,
        });
    }
    for which in 0..2 {
        let n = r.u()?;
        let mut ops = Vec::new();
        for _ in 0..n {
            ops.push(match r.u()? {
                0 => ReqOp::Range(dec_range(r)?),
                1 => ReqOp::Put(dec_put(r)?),
                2 => ReqOp::Delete(dec_del(r)?),
                3 => ReqOp::Txn(Box::new(dec_txn(r, depth + 1)?)),
                4 => ReqOp::Range(dec_range_opts(r)?),
                x => return Err(format!("bad txn op {x}")),
            });
        }
        if which == 0 {
            t.success = ops;
        } else {
            t.failure = ops;
        }
    }
    Ok(t)
}

impl Op {
    pub fn encode(&self, w: &mut W) {
        match self {
            Op::Put(p) => {
                w.u(1);
                enc_put(w, p)
            }
            Op::Delete(d) => {
                w.u(2);
                enc_del(w, d)
            }
            Op::Txn(t) => {
                w.u(3);
                enc_txn(w, t)
            }
            Op::Compact(c) => {
                w.u(4).i(*c);
            }
            Op::LeaseGrant { id, ttl } => {
                w.u(5).i(*id).i(*ttl);
            }
            Op::LeaseRevoke(id) => {
                w.u(6).i(*id);
            }
            Op::Noop => {
                w.u(0);
            }
            Op::MemberUpdate { id, peer } => {
                w.u(7).u(*id).bytes(peer.as_bytes());
            }
            Op::Auth(a) => {
                w.u(8);
                a.encode(w);
            }
            Op::LeaseCheckpoint(cps) => {
                w.u(9).u(cps.len() as u64);
                for (id, rem) in cps {
                    w.i(*id).i(*rem);
                }
            }
        }
    }
    pub fn decode(r: &mut R) -> Res<Op> {
        Ok(match r.u()? {
            0 => Op::Noop,
            1 => Op::Put(dec_put(r)?),
            2 => Op::Delete(dec_del(r)?),
            3 => Op::Txn(dec_txn(r, 0)?),
            4 => Op::Compact(r.i()?),
            5 => Op::LeaseGrant {
                id: r.i()?,
                ttl: r.i()?,
            },
            6 => Op::LeaseRevoke(r.i()?),
            7 => Op::MemberUpdate {
                id: r.u()?,
                peer: String::from_utf8_lossy(r.bytes()?).into_owned(),
            },
            8 => Op::Auth(crate::auth::AuthOp::decode(r)?),
            9 => {
                let n = r.u()?;
                let mut v = Vec::new();
                for _ in 0..n.min(1 << 20) {
                    v.push((r.i()?, r.i()?));
                }
                Op::LeaseCheckpoint(v)
            }
            x => return Err(format!("unknown op {x}")),
        })
    }
    /// 是不是只读（只读的事务走 ReadIndex，不写日志）
    pub fn read_only(&self) -> bool {
        fn ro(ops: &[ReqOp]) -> bool {
            ops.iter().all(|o| match o {
                ReqOp::Range(_) => true,
                ReqOp::Txn(t) => ro(&t.success) && ro(&t.failure),
                _ => false,
            })
        }
        matches!(self, Op::Txn(t) if ro(&t.success) && ro(&t.failure))
    }
}

/// 只读事务直接在状态机上算（不改状态）。
pub fn read_txn(m: &Mvcc, t: &TxnReq) -> Result<OpResp, KvError> {
    let ok = t.compare.iter().all(|c| m.compare_ok(c));
    let ops = if ok { &t.success } else { &t.failure };
    let mut responses = Vec::new();
    for op in ops {
        responses.push(match op {
            ReqOp::Range(r) => OpResp::Range(m.range(r)?),
            ReqOp::Txn(t) => read_txn(m, t)?,
            _ => return Err(KvError::Invalid("write in read-only txn".into())),
        });
    }
    Ok(OpResp::Txn {
        succeeded: ok,
        responses,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put(m: &mut Mvcc, k: &str, v: &str) -> i64 {
        m.apply(&Op::Put(PutReq {
            key: k.into(),
            value: v.into(),
            ..Default::default()
        }))
        .0
        .unwrap();
        m.rev
    }
    fn get(m: &Mvcc, k: &str, rev: i64) -> Option<KeyValue> {
        m.range(&RangeReq {
            key: k.into(),
            revision: rev,
            ..Default::default()
        })
        .unwrap()
        .kvs
        .pop()
    }

    #[test]
    fn revisions_versions_history_and_compaction() {
        let mut m = Mvcc::new();
        assert_eq!(m.rev, 1);
        let r1 = put(&mut m, "a", "1");
        assert_eq!(r1, 2);
        let r2 = put(&mut m, "a", "2");
        let kv = get(&m, "a", 0).unwrap();
        assert_eq!(
            (
                kv.create_revision,
                kv.mod_revision,
                kv.version,
                kv.value.as_slice()
            ),
            (2, 3, 2, &b"2"[..])
        );
        assert_eq!(get(&m, "a", r1).unwrap().value, b"1");
        // 删除：版本号归零，重新创建时 create_revision 变
        let (r, ev) = m.apply(&Op::Delete(DeleteReq {
            key: "a".into(),
            ..Default::default()
        }));
        assert!(matches!(
            r,
            Ok(ApplyResp::Op(OpResp::Delete { deleted: 1, .. }))
        ));
        assert_eq!(ev[0].kind, EventType::Delete);
        assert!(get(&m, "a", 0).is_none());
        assert_eq!(get(&m, "a", r2).unwrap().value, b"2");
        put(&mut m, "a", "3");
        let kv = get(&m, "a", 0).unwrap();
        assert_eq!((kv.create_revision, kv.version), (5, 1));
        // 压缩以后旧的读报 compacted
        m.compact(4).unwrap();
        assert_eq!(
            m.range(&RangeReq {
                key: "a".into(),
                revision: 3,
                ..Default::default()
            }),
            Err(KvError::Compacted)
        );
        assert!(get(&m, "a", 5).is_some());
        // 删除一个不存在的键不增加修订号
        let rev = m.rev;
        let _ = m.apply(&Op::Delete(DeleteReq {
            key: "zz".into(),
            ..Default::default()
        }));
        assert_eq!(m.rev, rev);
        // 快照往返
        let m2 = Mvcc::restore(&m.snapshot()).unwrap();
        assert_eq!(m2.rev, m.rev);
        assert_eq!(get(&m2, "a", 0), get(&m, "a", 0));
    }

    #[test]
    fn ranges_prefixes_limits() {
        let mut m = Mvcc::new();
        for k in ["/a/1", "/a/2", "/a/3", "/b/1"] {
            put(&mut m, k, k);
        }
        let r = m
            .range(&RangeReq {
                key: "/a/".into(),
                range_end: "/a0".into(),
                limit: 2,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(r.count, 3);
        assert_eq!(r.kvs.len(), 2);
        assert!(r.more);
        let all = m
            .range(&RangeReq {
                key: vec![0],
                range_end: vec![0],
                count_only: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!((all.count, all.kvs.len()), (4, 0));
        let desc = m
            .range(&RangeReq {
                key: "/".into(),
                range_end: "0".into(),
                sort_order: 2,
                limit: 1,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(desc.kvs[0].key, b"/b/1");
    }

    #[test]
    fn txn_compare_and_swap_and_leases() {
        let mut m = Mvcc::new();
        let cas = |m: &mut Mvcc, ver: i64, v: &str| {
            m.apply(&Op::Txn(TxnReq {
                compare: vec![Compare {
                    target: Target::Version,
                    result: Cmp::Equal,
                    key: "k".into(),
                    range_end: Vec::new(),
                    num: ver,
                    value: Vec::new(),
                }],
                success: vec![ReqOp::Put(PutReq {
                    key: "k".into(),
                    value: v.into(),
                    ..Default::default()
                })],
                failure: vec![ReqOp::Range(RangeReq {
                    key: "k".into(),
                    ..Default::default()
                })],
            }))
            .0
            .unwrap()
        };
        assert!(matches!(
            cas(&mut m, 0, "first"),
            ApplyResp::Op(OpResp::Txn {
                succeeded: true,
                ..
            })
        ));
        assert!(matches!(
            cas(&mut m, 0, "again"),
            ApplyResp::Op(OpResp::Txn {
                succeeded: false,
                ..
            })
        ));
        assert_eq!(get(&m, "k", 0).unwrap().value, b"first");
        // 租约：挂上的键在撤销时删掉；不存在的租约被拒绝且不增加修订号
        m.apply(&Op::LeaseGrant { id: 7, ttl: 10 }).0.unwrap();
        m.apply(&Op::Put(PutReq {
            key: "l".into(),
            value: "x".into(),
            lease: 7,
            ..Default::default()
        }))
        .0
        .unwrap();
        let rev = m.rev;
        assert_eq!(
            m.apply(&Op::Put(PutReq {
                key: "l2".into(),
                lease: 99,
                ..Default::default()
            }))
            .0,
            Err(KvError::LeaseNotFound)
        );
        assert_eq!(m.rev, rev);
        let (_, ev) = m.apply(&Op::LeaseRevoke(7));
        assert_eq!(ev.len(), 1);
        assert!(get(&m, "l", 0).is_none());
        // 编码往返
        let op = Op::Txn(TxnReq {
            compare: vec![Compare {
                target: Target::Value,
                result: Cmp::NotEqual,
                key: "a".into(),
                range_end: "b".into(),
                num: 0,
                value: "v".into(),
            }],
            success: vec![ReqOp::Delete(DeleteReq::default())],
            failure: vec![ReqOp::Txn(Box::new(TxnReq::default()))],
        });
        let mut w = W::new();
        op.encode(&mut w);
        assert_eq!(Op::decode(&mut R::new(&w.b)).unwrap(), op);
    }

    #[test]
    fn etcd_hash_kv() {
        // 和 etcd 3.6.4 在同样的写入下 `endpoint hashkv` 回的数一样（akv-etcdctl.py 里对照过）：
        // put a=1、put b=2、delete a，修订号 4 时
        let mut m = Mvcc::new();
        put(&mut m, "a", "1");
        put(&mut m, "b", "2");
        let _ = m.apply(&Op::Delete(DeleteReq {
            key: b"a".to_vec(),
            ..Default::default()
        }));
        let (h4, at) = m.hash_kv(0).unwrap();
        assert_eq!(at, 4);
        // 修订号键和值的编码
        let e = m.bolt_entries(4);
        assert_eq!(e.len(), 3);
        assert_eq!(e[2].0, rev_key(4, 0, true));
        assert_eq!(e[2].1, b"\x0a\x01a".to_vec());
        assert_eq!(&e[0].0[..9], &[0, 0, 0, 0, 0, 0, 0, 2, b'_']);
        // 压缩到 3：压缩点上算的哈希被记下来；之后的修订号上的哈希不再算 a@2（它在修订号 4 时已经
        // 被删了，etcd 的 kvindex.Keep 不留它），所以变了
        let (h3, _) = m.hash_kv(3).unwrap();
        let _ = m.apply(&Op::Compact(3));
        assert_eq!(m.hash_kv(3).unwrap().0, h3);
        assert_ne!(m.hash_kv(0).unwrap().0, h4);
        assert_eq!(m.hash_kv(2).unwrap_err(), KvError::Compacted);
        assert_eq!(m.hash_kv(9).unwrap_err(), KvError::FutureRev);
    }

    #[test]
    fn history_for_watch() {
        let mut m = Mvcc::new();
        put(&mut m, "w/a", "1");
        put(&mut m, "w/b", "1");
        put(&mut m, "w/a", "2");
        let _ = m.apply(&Op::Delete(DeleteReq {
            key: "w/b".into(),
            ..Default::default()
        }));
        let h = m.history(b"w/", b"w0", 3, true).unwrap();
        let revs: Vec<(i64, EventType)> = h.iter().map(|(r, _, e)| (*r, e.kind.clone())).collect();
        assert_eq!(
            revs,
            vec![
                (3, EventType::Put),
                (4, EventType::Put),
                (5, EventType::Delete)
            ]
        );
        assert_eq!(h[1].2.prev.as_ref().unwrap().value, b"1");
    }
}
