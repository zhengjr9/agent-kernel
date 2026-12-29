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
    pub const PERMISSION_DENIED: u32 = 7;
    pub const UNAUTHENTICATED: u32 = 16;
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
    (
        "etcdserver: can only promote a learner member which is in sync with leader",
        code::FAILED_PRECONDITION,
    ),
    // 认证（etcd 的 rpctypes）
    ("etcdserver: user name is empty", code::INVALID_ARGUMENT),
    (
        "etcdserver: user name already exists",
        code::FAILED_PRECONDITION,
    ),
    ("etcdserver: user name not found", code::FAILED_PRECONDITION),
    (
        "etcdserver: role name already exists",
        code::FAILED_PRECONDITION,
    ),
    ("etcdserver: role name not found", code::FAILED_PRECONDITION),
    ("etcdserver: role name is empty", code::INVALID_ARGUMENT),
    (
        "etcdserver: authentication failed, invalid user ID or password",
        code::INVALID_ARGUMENT,
    ),
    ("etcdserver: permission denied", code::PERMISSION_DENIED),
    (
        "etcdserver: role is not granted to the user",
        code::FAILED_PRECONDITION,
    ),
    (
        "etcdserver: permission is not granted to the role",
        code::FAILED_PRECONDITION,
    ),
    (
        "etcdserver: authentication is not enabled",
        code::FAILED_PRECONDITION,
    ),
    ("etcdserver: invalid auth token", code::UNAUTHENTICATED),
    (
        "etcdserver: invalid auth management",
        code::INVALID_ARGUMENT,
    ),
    (
        "etcdserver: revision of auth store is old",
        code::INVALID_ARGUMENT,
    ),
    (
        "etcdserver: root user does not exist",
        code::FAILED_PRECONDITION,
    ),
    (
        "etcdserver: root user does not have root role",
        code::FAILED_PRECONDITION,
    ),
    ("etcdserver: password is empty", code::INVALID_ARGUMENT),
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

pub use crate::mvcc::RangeOpts;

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

/// 读本地的状态机（线性一致读在屏障之后调这个）。排序和过滤由状态机做（事务里的读也一样）。
pub fn range_local(sh: &Shared, r: &RangeReq, o: &RangeOpts) -> Res<(RangeResp, i64)> {
    let m = sh.mvcc.read().unwrap();
    let out = if o.is_default() || r.opts == *o {
        m.range(r)
    } else {
        m.range(&RangeReq {
            opts: *o,
            ..r.clone()
        })
    }
    .map_err(|e| e.to_string())?;
    Ok((out, m.rev))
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
            ReqOp::Range(r) => check_range(r, &r.opts)?,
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
    let (ttl, rev, checkpointed) = {
        let m = sh.mvcc.read().unwrap();
        let l = m
            .leases
            .get(&id)
            .ok_or("etcdserver: requested lease not found")?;
        (l.ttl, m.rev, l.remaining > 0)
    };
    // 续期了：主副本清掉这个租约的检查点（和 etcd 一样），换主副本以后从整个 TTL 起算
    if checkpointed && sh.status().leader == sh.id {
        let _ = sh.propose_async(Op::LeaseCheckpoint(vec![(id, 0)]));
    }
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

/// 租约还剩多久；不存在时是 None。第二个值是当前修订号。到期时间只有主副本的准（它撤销过期的租约，
/// 续期也都转给它），所以跟随者把请求转给主副本（etcd 也这样）；转不过去时答本地的。
pub fn lease_ttl(sh: &Shared, id: i64, keys: bool) -> (Option<LeaseInfo>, i64) {
    let st = sh.status();
    if st.leader != 0 && st.leader != sh.id {
        let body = format!("{{\"ID\":\"{id}\",\"keys\":{keys}}}");
        if let Ok(r) =
            crate::server::forward_to_leader(sh, &AuthCtx::default(), "/v3/lease/timetolive", &body)
        {
            if let Ok(j) = crate::json::Json::parse(&r) {
                let num = |k: &str| -> i64 {
                    j.get(k)
                        .and_then(|v| match v {
                            crate::json::Json::Str(s) => s.parse().ok(),
                            crate::json::Json::Num(n) => Some(*n as i64),
                            _ => None,
                        })
                        .unwrap_or(0)
                };
                let rev = sh.mvcc.read().unwrap().rev;
                if num("TTL") < 0 || j.get("TTL").is_none() {
                    return (None, rev);
                }
                let ks = j
                    .get("keys")
                    .and_then(|k| k.arr())
                    .unwrap_or(&[])
                    .iter()
                    .filter_map(|k| k.str().and_then(|s| crate::codec::unb64(s).ok()))
                    .collect();
                return (
                    Some(LeaseInfo {
                        ttl: num("TTL"),
                        granted: num("grantedTTL"),
                        keys: ks,
                    }),
                    rev,
                );
            }
        }
    }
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

/// 提升 learner。只有主副本知道 learner 复制到了哪里（etcd 也是这样：跟随者把请求转给主副本），
/// 所以跟随者把请求转给主副本的客户端地址，由主副本检查它追上了没有（`learner_ready`）。
pub fn member_promote(sh: &Shared, ctx: &AuthCtx, id: u64) -> Res<(Vec<Member>, i64)> {
    let st = sh.status();
    let m = st.members.get(&id).ok_or("etcdserver: member not found")?;
    if !m.learner {
        return Err("etcdserver: can only promote a learner member".into());
    }
    if st.leader == 0 {
        return Err("etcdserver: no leader".into());
    }
    if st.leader != sh.id {
        crate::server::forward_to_leader(
            sh,
            ctx,
            "/v3/cluster/member/promote",
            &format!("{{\"ID\":\"{id}\"}}"),
        )?;
        // 等这个副本也应用了这次变更
        let end = Instant::now() + Duration::from_secs(3);
        while Instant::now() < end && sh.status().members.get(&id).is_some_and(|m| m.learner) {
            std::thread::sleep(Duration::from_millis(10));
        }
    } else {
        sh.member_change(Change::AddVoter, id, None)?;
    }
    let rev = sh.mvcc.read().unwrap().rev;
    Ok((members(sh), rev))
}

/// 改成员的副本地址（etcd 的 MemberUpdate）。
pub fn member_update(sh: &Shared, id: u64, peers: &[String]) -> Res<(Vec<Member>, i64)> {
    let st = sh.status();
    if !st.members.contains_key(&id) {
        return Err("etcdserver: member not found".into());
    }
    let peer = peers
        .first()
        .map(|p| strip_scheme(p))
        .filter(|p| !p.is_empty())
        .ok_or("etcdserver: given member URLs are invalid")?;
    if st.members.values().any(|m| m.id != id && m.peer == peer) {
        return Err("etcdserver: Peer URLs already exists".into());
    }
    let (_, rev) = sh.write(Op::MemberUpdate { id, peer })?;
    Ok((members(sh), rev))
}

// ------------------------------------------------------------------ 维护

pub struct StatusInfo {
    pub rev: i64,
    /// 状态机的字节数（内存里的状态机按 etcd 的 boltdb 布局估算，见 `Mvcc::approx_bytes`）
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
        (m.rev, m.approx_bytes())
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

// ------------------------------------------------------------------ 认证

use crate::auth::{self as au, AuthOp, Perm};

/// 一个请求带来的身份：令牌（gRPC 的 `token` 元数据 / JSON 网关的 `Authorization` 头）和客户端证书的 CN
#[derive(Debug, Clone, Default)]
pub struct AuthCtx {
    pub token: String,
    pub cn: Option<String>,
}

/// 一个请求要的权限
#[derive(Debug, Clone)]
pub enum Need {
    Read(Vec<u8>, Vec<u8>),
    Write(Vec<u8>, Vec<u8>),
    /// 管理操作：要 root 角色
    Admin,
    /// 要认出是谁（不管权限）
    User,
    /// 撤销租约：要能写它上面的每个键
    LeaseRevoke(i64),
    /// 看租约上的键：要能读它们
    LeaseKeys(i64),
}

pub fn auth_enabled(sh: &Shared) -> bool {
    sh.mvcc.read().unwrap().auth.enabled
}

/// 认出请求的用户（没开认证时是 None）
pub fn auth_user(sh: &Shared, ctx: &AuthCtx) -> Res<Option<String>> {
    let m = sh.mvcc.read().unwrap();
    if !m.auth.enabled {
        return Ok(None);
    }
    if !ctx.token.is_empty() {
        let mut t = sh.ext.tokens.lock().unwrap();
        let now = Instant::now();
        let Some((user, rev, exp)) = t.get_mut(&ctx.token) else {
            return Err(au::err::INVALID_TOKEN.into());
        };
        if *exp <= now {
            let tok = ctx.token.clone();
            t.remove(&tok);
            return Err(au::err::INVALID_TOKEN.into());
        }
        // 用一次续一次（etcd 的 simple token 也这样）
        *exp = now + crate::node::TOKEN_TTL;
        if *rev < m.auth.revision {
            return Err(au::err::OLD_REVISION.into());
        }
        return Ok(Some(user.clone()));
    }
    if let Some(cn) = &ctx.cn {
        return Ok(Some(cn.clone()));
    }
    Err(au::err::USER_EMPTY.into())
}

/// 检查一个请求要的权限（没开认证时什么都不查）
pub fn authorize(sh: &Shared, ctx: &AuthCtx, needs: &[Need]) -> Res<()> {
    if needs.is_empty() || !auth_enabled(sh) {
        return Ok(());
    }
    let user = auth_user(sh, ctx)?.unwrap_or_default();
    let m = sh.mvcc.read().unwrap();
    let a = &m.auth;
    for n in needs {
        let ok = match n {
            Need::Read(k, e) => a.permitted(&user, au::READ, k, e),
            Need::Write(k, e) => a.permitted(&user, au::WRITE, k, e),
            Need::Admin => a.is_admin(&user),
            Need::User => true,
            Need::LeaseRevoke(id) | Need::LeaseKeys(id) => {
                let typ = if matches!(n, Need::LeaseRevoke(_)) {
                    au::WRITE
                } else {
                    au::READ
                };
                m.leases
                    .get(id)
                    .map(|l| l.keys.iter().all(|k| a.permitted(&user, typ, k, &[])))
                    .unwrap_or(true)
            }
        };
        if !ok {
            return Err(au::err::PERMISSION_DENIED.into());
        }
    }
    Ok(())
}

/// 读写请求要的权限（和 etcd 的 authApplierV3 一样：prev_kv 要读权限，事务的比较要读权限）
pub fn needs_range(r: &RangeReq) -> Vec<Need> {
    vec![Need::Read(r.key.clone(), r.range_end.clone())]
}

pub fn needs_put(p: &PutReq) -> Vec<Need> {
    let mut v = vec![Need::Write(p.key.clone(), Vec::new())];
    if p.prev_kv {
        v.push(Need::Read(p.key.clone(), Vec::new()));
    }
    v
}

pub fn needs_delete(d: &DeleteReq) -> Vec<Need> {
    let mut v = vec![Need::Write(d.key.clone(), d.range_end.clone())];
    if d.prev_kv {
        v.push(Need::Read(d.key.clone(), d.range_end.clone()));
    }
    v
}

pub fn needs_txn(t: &TxnReq) -> Vec<Need> {
    let mut v: Vec<Need> = t
        .compare
        .iter()
        .map(|c| Need::Read(c.key.clone(), c.range_end.clone()))
        .collect();
    for op in t.success.iter().chain(&t.failure) {
        match op {
            ReqOp::Range(r) => v.extend(needs_range(r)),
            ReqOp::Put(p) => v.extend(needs_put(p)),
            ReqOp::Delete(d) => v.extend(needs_delete(d)),
            ReqOp::Txn(t) => v.extend(needs_txn(t)),
        }
    }
    v
}

fn auth_write(sh: &Shared, op: AuthOp) -> Res<i64> {
    let (_, rev) = sh.write(Op::Auth(op))?;
    Ok(rev)
}

/// 认证：核对密码（在这个副本上），再经日志发一个令牌。返回令牌和修订号。
pub fn authenticate(sh: &Shared, name: &str, password: &str) -> Res<(String, i64)> {
    {
        let m = sh.mvcc.read().unwrap();
        if !m.auth.enabled {
            return Err(au::err::NOT_ENABLED.into());
        }
        m.auth.check_password(name, password)?;
    }
    let token = au::new_token(sh.status().commit + 1);
    let rev = auth_write(
        sh,
        AuthOp::Authenticate {
            name: name.to_string(),
            token: token.clone(),
        },
    )?;
    Ok((token, rev))
}

/// 认证管理：除了 Authenticate 和 AuthStatus 都要 root（看自己的用户、自己有的角色除外）
pub fn auth_admin(sh: &Shared, ctx: &AuthCtx) -> Res<()> {
    authorize(sh, ctx, &[Need::Admin])
}

pub fn auth_enable(sh: &Shared) -> Res<i64> {
    auth_write(sh, AuthOp::Enable)
}

pub fn auth_disable(sh: &Shared) -> Res<i64> {
    auth_write(sh, AuthOp::Disable)
}

pub fn auth_status(sh: &Shared) -> (bool, u64, i64) {
    let m = sh.mvcc.read().unwrap();
    (m.auth.enabled, m.auth.revision, m.rev)
}

pub fn user_add(sh: &Shared, name: &str, password: &str, no_password: bool) -> Res<i64> {
    let hash = if no_password {
        Vec::new()
    } else {
        au::hash_password(password)
    };
    auth_write(
        sh,
        AuthOp::UserAdd {
            name: name.to_string(),
            hash,
            no_password,
        },
    )
}

pub fn user_delete(sh: &Shared, name: &str) -> Res<i64> {
    auth_write(sh, AuthOp::UserDelete(name.to_string()))
}

pub fn user_change_password(sh: &Shared, name: &str, password: &str) -> Res<i64> {
    auth_write(
        sh,
        AuthOp::UserChangePassword {
            name: name.to_string(),
            hash: au::hash_password(password),
        },
    )
}

pub fn user_grant_role(sh: &Shared, user: &str, role: &str) -> Res<i64> {
    auth_write(
        sh,
        AuthOp::UserGrantRole {
            user: user.to_string(),
            role: role.to_string(),
        },
    )
}

pub fn user_revoke_role(sh: &Shared, user: &str, role: &str) -> Res<i64> {
    auth_write(
        sh,
        AuthOp::UserRevokeRole {
            user: user.to_string(),
            role: role.to_string(),
        },
    )
}

pub fn role_add(sh: &Shared, name: &str) -> Res<i64> {
    auth_write(sh, AuthOp::RoleAdd(name.to_string()))
}

pub fn role_delete(sh: &Shared, name: &str) -> Res<i64> {
    auth_write(sh, AuthOp::RoleDelete(name.to_string()))
}

pub fn role_grant(sh: &Shared, role: &str, perm: Perm) -> Res<i64> {
    auth_write(
        sh,
        AuthOp::RoleGrantPermission {
            role: role.to_string(),
            perm,
        },
    )
}

pub fn role_revoke(sh: &Shared, role: &str, key: &[u8], range_end: &[u8]) -> Res<i64> {
    auth_write(
        sh,
        AuthOp::RoleRevokePermission {
            role: role.to_string(),
            key: key.to_vec(),
            range_end: range_end.to_vec(),
        },
    )
}

/// 用户的角色（线性一致读）；可以看自己的（etcd 3.5 起也这样）
pub fn user_get(sh: &Shared, ctx: &AuthCtx, name: &str) -> Res<(Vec<String>, i64)> {
    if auth_user(sh, ctx).ok().flatten().as_deref() != Some(name) {
        auth_admin(sh, ctx)?;
    }
    sh.read_barrier()?;
    let m = sh.mvcc.read().unwrap();
    let u = m.auth.users.get(name).ok_or(au::err::USER_NOT_FOUND)?;
    Ok((u.roles.iter().cloned().collect(), m.rev))
}

/// 角色的权限；root 角色回一个 [ ,  ) 的读写（和 etcd 一样）；可以看自己有的角色
pub fn role_get(sh: &Shared, ctx: &AuthCtx, name: &str) -> Res<(Vec<Perm>, i64)> {
    let me = auth_user(sh, ctx).ok().flatten();
    let mine = me.as_ref().is_some_and(|u| {
        sh.mvcc
            .read()
            .unwrap()
            .auth
            .users
            .get(u)
            .is_some_and(|x| x.roles.contains(name))
    });
    if !mine {
        auth_admin(sh, ctx)?;
    }
    sh.read_barrier()?;
    let m = sh.mvcc.read().unwrap();
    let ps = m.auth.roles.get(name).ok_or(au::err::ROLE_NOT_FOUND)?;
    let ps = if name == au::ROOT {
        vec![Perm {
            typ: au::READWRITE,
            key: Vec::new(),
            range_end: vec![0],
        }]
    } else {
        ps.clone()
    };
    Ok((ps, m.rev))
}

pub fn user_list(sh: &Shared) -> Res<(Vec<String>, i64)> {
    sh.read_barrier()?;
    let m = sh.mvcc.read().unwrap();
    Ok((m.auth.users.keys().cloned().collect(), m.rev))
}

pub fn role_list(sh: &Shared) -> Res<(Vec<String>, i64)> {
    sh.read_barrier()?;
    let m = sh.mvcc.read().unwrap();
    Ok((m.auth.roles.keys().cloned().collect(), m.rev))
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
