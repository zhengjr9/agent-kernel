//! 客户端接口的公共部分：JSON 网关（`server.rs`）和 gRPC（`grpc.rs`）都调这里的函数，所以两条路的
//! 校验、读写、错误文字和错误码完全一样，只是回答的编码不同。
use crate::mvcc::{
    ApplyResp, DeleteReq, KeyValue, Op, OpResp, PutReq, RangeReq, RangeResp, ReqOp, TxnReq,
};
use crate::node::{member_id, Member, Shared};
use crate::raft::Change;
use std::time::{Duration, Instant};

pub type Res<T> = Result<T, String>;

/// 版本号：etcdctl 的 `endpoint status` 和 `/version` 里显示的
pub const VERSION: &str = "3.6.0-akv";
pub const STORAGE_VERSION: &str = "3.6.0";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Header {
    pub cluster_id: u64,
    pub member_id: u64,
    pub revision: i64,
    pub raft_term: u64,
}

pub fn header(sh: &Shared, rev: i64) -> Header {
    let term = sh.status.lock().unwrap().term;
    Header {
        cluster_id: sh.cluster_id,
        member_id: sh.id,
        revision: rev,
        raft_term: term,
    }
}

// ------------------------------------------------------------------ 错误码

/// gRPC 的状态码
pub mod code {
    pub const CANCELLED: u32 = 1;
    pub const INVALID_ARGUMENT: u32 = 3;
    pub const NOT_FOUND: u32 = 5;
    pub const RESOURCE_EXHAUSTED: u32 = 8;
    pub const FAILED_PRECONDITION: u32 = 9;
    pub const OUT_OF_RANGE: u32 = 11;
    pub const UNIMPLEMENTED: u32 = 12;
    pub const INTERNAL: u32 = 13;
    pub const UNAVAILABLE: u32 = 14;
}

/// etcd 的 rpctypes 里的错误文字和 gRPC 码（客户端按文字认错误，所以文字要一样）。
const ETCD_ERRORS: &[(&str, u32)] = &[
    ("etcdserver: key is not provided", code::INVALID_ARGUMENT),
    ("etcdserver: key not found", code::INVALID_ARGUMENT),
    ("etcdserver: value is provided", code::INVALID_ARGUMENT),
    ("etcdserver: lease is provided", code::INVALID_ARGUMENT),
    (
        "etcdserver: too many operations in txn request",
        code::INVALID_ARGUMENT,
    ),
    (
        "etcdserver: duplicate key given in txn request",
        code::INVALID_ARGUMENT,
    ),
    ("etcdserver: invalid sort option", code::INVALID_ARGUMENT),
    (
        "etcdserver: mvcc: required revision has been compacted",
        code::OUT_OF_RANGE,
    ),
    (
        "etcdserver: mvcc: required revision is a future revision",
        code::OUT_OF_RANGE,
    ),
    ("etcdserver: requested lease not found", code::NOT_FOUND),
    (
        "etcdserver: lease already exists",
        code::FAILED_PRECONDITION,
    ),
    ("etcdserver: too large lease TTL", code::OUT_OF_RANGE),
    (
        "etcdserver: member ID already exist",
        code::FAILED_PRECONDITION,
    ),
    (
        "etcdserver: Peer URLs already exists",
        code::FAILED_PRECONDITION,
    ),
    (
        "etcdserver: given member URLs are invalid",
        code::INVALID_ARGUMENT,
    ),
    ("etcdserver: member not found", code::NOT_FOUND),
    (
        "etcdserver: can only promote a learner member",
        code::FAILED_PRECONDITION,
    ),
    ("etcdserver: no leader", code::UNAVAILABLE),
    ("etcdserver: not leader", code::FAILED_PRECONDITION),
    ("etcdserver: leader changed", code::UNAVAILABLE),
    ("etcdserver: server stopped", code::UNAVAILABLE),
    ("etcdserver: request timed out", code::UNAVAILABLE),
    (
        "etcdserver: bad leader transferee",
        code::FAILED_PRECONDITION,
    ),
];

/// 错误文字 → gRPC 码。
pub fn grpc_code(msg: &str) -> u32 {
    if let Some((_, c)) = ETCD_ERRORS.iter().find(|(m, _)| *m == msg) {
        return *c;
    }
    if msg.contains("compacted") || msg.contains("future revision") {
        code::OUT_OF_RANGE
    } else if msg.contains("not found") {
        code::NOT_FOUND
    } else if msg.contains("already exist") || msg.contains("can only promote") {
        code::FAILED_PRECONDITION
    } else if msg.contains("timed out")
        || msg.contains("no leader")
        || msg.contains("leader changed")
        || msg.contains("stopped")
        || msg.contains("unhealthy")
        || msg.contains("transfer")
    {
        code::UNAVAILABLE
    } else {
        code::INVALID_ARGUMENT
    }
}

/// gRPC 码 → HTTP 状态（和 grpc-gateway 的 HTTPStatusFromCode 一样）
pub fn http_status(code: u32) -> u16 {
    match code {
        0 => 200,
        1 => 499,
        3 | 9 | 11 => 400,
        4 => 504,
        5 => 404,
        6 | 10 => 409,
        7 => 403,
        8 => 429,
        12 => 501,
        14 => 503,
        16 => 401,
        _ => 500,
    }
}

// ------------------------------------------------------------------ KV

/// RangeRequest 里状态机本身不处理的部分：按别的字段排序、按修订号过滤（和 etcd 一样，先全部取出来，
/// 过滤、排序以后再截到 limit）。只对顶层的读有效，事务里的读不支持。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RangeOpts {
    /// 0 KEY，1 VERSION，2 CREATE，3 MOD，4 VALUE
    pub sort_target: u8,
    pub min_mod: i64,
    pub max_mod: i64,
    pub min_create: i64,
    pub max_create: i64,
}

pub fn check_range(r: &RangeReq, o: &RangeOpts) -> Res<()> {
    if r.key.is_empty() {
        return Err("etcdserver: key is not provided".into());
    }
    if r.sort_order > 2 || o.sort_target > 4 {
        return Err("etcdserver: invalid sort option".into());
    }
    Ok(())
}

/// 读：默认线性一致（ReadIndex），`serializable` 读本地。返回结果和当前修订号。
pub fn range(sh: &Shared, r: &RangeReq, o: &RangeOpts) -> Res<(RangeResp, i64)> {
    check_range(r, o)?;
    if !r.serializable {
        sh.read_barrier()?;
    }
    range_local(sh, r, o)
}

/// 读本地的状态机（线性一致读在屏障之后调这个）
pub fn range_local(sh: &Shared, r: &RangeReq, o: &RangeOpts) -> Res<(RangeResp, i64)> {
    let m = sh.mvcc.read().unwrap();
    let filtered = o.sort_target != 0
        || o.min_mod != 0
        || o.max_mod != 0
        || o.min_create != 0
        || o.max_create != 0;
    if !filtered {
        let out = m.range(r).map_err(|e| e.to_string())?;
        return Ok((out, m.rev));
    }
    let all = RangeReq {
        limit: 0,
        keys_only: false,
        sort_order: 0,
        ..r.clone()
    };
    let mut out = m.range(&all).map_err(|e| e.to_string())?;
    let rev = m.rev;
    drop(m);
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
    Ok((out, rev))
}

pub fn check_put(p: &PutReq) -> Res<()> {
    if p.key.is_empty() {
        return Err("etcdserver: key is not provided".into());
    }
    if p.ignore_value && !p.value.is_empty() {
        return Err("etcdserver: value is provided".into());
    }
    if p.ignore_lease && p.lease != 0 {
        return Err("etcdserver: lease is provided".into());
    }
    Ok(())
}

/// 写一个键：返回旧值（要了 prev_kv 时）和这次写的修订号。
pub fn put(sh: &Shared, p: PutReq) -> Res<(Option<KeyValue>, i64)> {
    let (r, rev) = sh.write(put_op(p)?)?;
    Ok((put_result(r), rev))
}

pub fn put_op(p: PutReq) -> Res<Op> {
    check_put(&p)?;
    Ok(Op::Put(p))
}

pub fn put_result(r: ApplyResp) -> Option<KeyValue> {
    match r {
        ApplyResp::Op(OpResp::Put { prev }) => prev,
        _ => None,
    }
}

/// 删除：返回删掉的个数、旧值（要了 prev_kv 时）和修订号。
pub fn delete(sh: &Shared, d: DeleteReq) -> Res<(i64, Vec<KeyValue>, i64)> {
    let (r, rev) = sh.write(delete_op(d)?)?;
    let (n, prev) = delete_result(r);
    Ok((n, prev, rev))
}

pub fn delete_op(d: DeleteReq) -> Res<Op> {
    if d.key.is_empty() {
        return Err("etcdserver: key is not provided".into());
    }
    Ok(Op::Delete(d))
}

pub fn delete_result(r: ApplyResp) -> (i64, Vec<KeyValue>) {
    match r {
        ApplyResp::Op(OpResp::Delete { deleted, prev }) => (deleted, prev),
        _ => (0, Vec::new()),
    }
}

/// 事务里的每个操作（递归）都要过同样的检查
fn check_ops(ops: &[ReqOp]) -> Res<()> {
    for op in ops {
        match op {
            ReqOp::Range(r) => check_range(r, &RangeOpts::default())?,
            ReqOp::Put(p) => check_put(p)?,
            ReqOp::Delete(d) => {
                if d.key.is_empty() {
                    return Err("etcdserver: key is not provided".into());
                }
            }
            ReqOp::Txn(t) => check_txn(t)?,
        }
    }
    Ok(())
}

pub fn check_txn(t: &TxnReq) -> Res<()> {
    // etcd 的 --max-txn-ops 默认 128
    if t.compare.len().max(t.success.len()).max(t.failure.len()) > 128 {
        return Err("etcdserver: too many operations in txn request".into());
    }
    check_ops(&t.success)?;
    check_ops(&t.failure)
}

/// 事务：只读的事务走 ReadIndex 不进日志。返回是否走了 success、每个操作的回答和修订号。
pub fn txn(sh: &Shared, t: TxnReq) -> Res<(bool, Vec<OpResp>, i64)> {
    check_txn(&t)?;
    if txn_read_only(&t) {
        sh.read_barrier()?;
        read_txn_local(sh, &t)
    } else {
        let (r, rev) = sh.write(Op::Txn(t))?;
        let (ok, rs) = txn_result(r)?;
        Ok((ok, rs, rev))
    }
}

/// 只有读（包括嵌套事务里）的事务不进日志
pub fn txn_read_only(t: &TxnReq) -> bool {
    fn ro(ops: &[ReqOp]) -> bool {
        ops.iter().all(|o| match o {
            ReqOp::Range(_) => true,
            ReqOp::Txn(t) => ro(&t.success) && ro(&t.failure),
            _ => false,
        })
    }
    ro(&t.success) && ro(&t.failure)
}

/// 只读事务在屏障之后读本地的状态机
pub fn read_txn_local(sh: &Shared, t: &TxnReq) -> Res<(bool, Vec<OpResp>, i64)> {
    let m = sh.mvcc.read().unwrap();
    let r = crate::mvcc::read_txn(&m, t).map_err(|e| e.to_string())?;
    let (ok, rs) = txn_result(ApplyResp::Op(r))?;
    Ok((ok, rs, m.rev))
}

pub fn txn_result(r: ApplyResp) -> Res<(bool, Vec<OpResp>)> {
    match r {
        ApplyResp::Op(OpResp::Txn {
            succeeded,
            responses,
        }) => Ok((succeeded, responses)),
        _ => Err("etcdserver: unexpected txn result".into()),
    }
}

/// 压缩到 `rev`：返回当前修订号。
pub fn compact(sh: &Shared, rev: i64) -> Res<i64> {
    let (_, cur) = sh.write(Op::Compact(rev))?;
    Ok(cur)
}

// ------------------------------------------------------------------ 租约

/// 发一个租约：返回编号、TTL 和修订号。`id` 是 0 时由这里选一个。
pub fn lease_grant(sh: &Shared, ttl: i64, id: i64) -> Res<(i64, i64, i64)> {
    let ttl = ttl.max(1);
    if ttl > 9_000_000_000 {
        return Err("etcdserver: too large lease TTL".into());
    }
    let mut id = id;
    if id == 0 {
        id = (member_id(&format!("{}-{:?}", sh.id, std::time::SystemTime::now()))
            & 0x3fff_ffff_ffff_ffff) as i64;
    }
    let (_, rev) = sh.write(Op::LeaseGrant { id, ttl })?;
    Ok((id, ttl, rev))
}

pub fn lease_revoke(sh: &Shared, id: i64) -> Res<i64> {
    let (_, rev) = sh.write(Op::LeaseRevoke(id))?;
    Ok(rev)
}

/// 续期：确认还在集群里（ReadIndex）以后把到期时间往后推，不是主副本时也转给主副本。
/// 返回 TTL 和修订号；租约不存在时报 lease not found。
pub fn lease_keepalive(sh: &Shared, id: i64) -> Res<(i64, i64)> {
    sh.read_barrier()?;
    let (ttl, rev) = {
        let m = sh.mvcc.read().unwrap();
        let l = m
            .leases
            .get(&id)
            .ok_or("etcdserver: requested lease not found")?;
        (l.ttl, m.rev)
    };
    sh.lease_expiry
        .lock()
        .unwrap()
        .insert(id, Instant::now() + Duration::from_secs(ttl.max(1) as u64));
    // 主副本才真正撤销过期的租约：不是主副本时把这次续期也转给主副本
    crate::server::keepalive_on_leader(sh, id);
    Ok((ttl, rev))
}

pub struct LeaseInfo {
    /// 剩下的秒数
    pub ttl: i64,
    pub granted: i64,
    pub keys: Vec<Vec<u8>>,
}

/// 租约还剩多久；不存在时是 None。第二个值是当前修订号。
pub fn lease_ttl(sh: &Shared, id: i64, keys: bool) -> (Option<LeaseInfo>, i64) {
    let m = sh.mvcc.read().unwrap();
    let Some(l) = m.leases.get(&id) else {
        return (None, m.rev);
    };
    let left = sh
        .lease_expiry
        .lock()
        .unwrap()
        .get(&id)
        .map(|t| t.saturating_duration_since(Instant::now()).as_secs() as i64)
        .unwrap_or(l.ttl);
    let info = LeaseInfo {
        ttl: left,
        granted: l.ttl,
        keys: if keys {
            l.keys.iter().cloned().collect()
        } else {
            Vec::new()
        },
    };
    (Some(info), m.rev)
}

pub fn lease_list(sh: &Shared) -> (Vec<i64>, i64) {
    let m = sh.mvcc.read().unwrap();
    (m.leases.keys().copied().collect(), m.rev)
}

// ------------------------------------------------------------------ 成员

pub fn strip_scheme(u: &str) -> String {
    u.trim_start_matches("http://")
        .trim_start_matches("https://")
        .trim_end_matches('/')
        .to_string()
}

pub fn members(sh: &Shared) -> Vec<Member> {
    sh.status().members.into_values().collect()
}

pub fn member_list(sh: &Shared, linearizable: bool) -> Res<Vec<Member>> {
    if linearizable {
        sh.read_barrier()?;
    }
    Ok(members(sh))
}

/// 加成员：返回新成员、加完以后的成员列表和修订号。
pub fn member_add(sh: &Shared, peers: &[String], learner: bool) -> Res<(Member, Vec<Member>, i64)> {
    let peer = peers
        .first()
        .map(|p| strip_scheme(p))
        .filter(|p| !p.is_empty())
        .ok_or("etcdserver: peerURLs is empty")?;
    let id = member_id(&peer);
    if sh.status().members.contains_key(&id) {
        return Err("etcdserver: member ID already exist".into());
    }
    let mem = Member {
        id,
        name: String::new(),
        peer,
        client: String::new(),
        learner,
    };
    let change = if learner {
        Change::AddLearner
    } else {
        Change::AddVoter
    };
    sh.member_change(change, id, Some(&mem))?;
    let rev = sh.mvcc.read().unwrap().rev;
    Ok((mem, members(sh), rev))
}

pub fn member_remove(sh: &Shared, id: u64) -> Res<(Vec<Member>, i64)> {
    if !sh.status().members.contains_key(&id) {
        return Err("etcdserver: member not found".into());
    }
    sh.member_change(Change::Remove, id, None)?;
    let rev = sh.mvcc.read().unwrap().rev;
    Ok((members(sh), rev))
}

pub fn member_promote(sh: &Shared, id: u64) -> Res<(Vec<Member>, i64)> {
    let st = sh.status();
    let m = st.members.get(&id).ok_or("etcdserver: member not found")?;
    if !m.learner {
        return Err("etcdserver: can only promote a learner member".into());
    }
    sh.member_change(Change::AddVoter, id, None)?;
    let rev = sh.mvcc.read().unwrap().rev;
    Ok((members(sh), rev))
}

// ------------------------------------------------------------------ 维护

pub struct StatusInfo {
    pub rev: i64,
    /// 状态机里的键数（状态机在内存里，没有 boltdb 那样的文件大小）
    pub db_size: i64,
    pub leader: u64,
    pub raft_index: u64,
    pub raft_term: u64,
    pub applied: u64,
    pub learner: bool,
}

pub fn status(sh: &Shared) -> StatusInfo {
    let st = sh.status();
    let (rev, db) = {
        let m = sh.mvcc.read().unwrap();
        (m.rev, m.key_count())
    };
    StatusInfo {
        rev,
        db_size: db as i64,
        leader: st.leader,
        raft_index: st.commit,
        raft_term: st.term,
        applied: st.applied,
        learner: st.members.get(&sh.id).is_some_and(|m| m.learner),
    }
}

pub fn move_leader(sh: &Shared, to: u64) -> Res<i64> {
    sh.transfer(to)?;
    Ok(sh.mvcc.read().unwrap().rev)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_codes_follow_etcd() {
        assert_eq!(
            grpc_code("etcdserver: mvcc: required revision has been compacted"),
            code::OUT_OF_RANGE
        );
        assert_eq!(
            grpc_code("etcdserver: requested lease not found"),
            code::NOT_FOUND
        );
        assert_eq!(
            grpc_code("etcdserver: not leader"),
            code::FAILED_PRECONDITION
        );
        assert_eq!(
            grpc_code("etcdserver: request timed out"),
            code::UNAVAILABLE
        );
        assert_eq!(
            grpc_code("etcdserver: key is not provided"),
            code::INVALID_ARGUMENT
        );
        assert_eq!(
            grpc_code("etcdserver: leadership transfer in progress"),
            code::UNAVAILABLE
        );
        assert_eq!(http_status(code::OUT_OF_RANGE), 400);
        assert_eq!(http_status(code::NOT_FOUND), 404);
        assert_eq!(http_status(code::UNAVAILABLE), 503);
    }

    #[test]
    fn put_checks() {
        let p = PutReq {
            key: b"k".to_vec(),
            value: b"v".to_vec(),
            ignore_value: true,
            ..Default::default()
        };
        assert_eq!(check_put(&p).unwrap_err(), "etcdserver: value is provided");
        assert_eq!(
            check_put(&PutReq::default()).unwrap_err(),
            "etcdserver: key is not provided"
        );
    }
}
