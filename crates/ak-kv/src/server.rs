//! 客户端接口：HTTP/1.1，路径、请求和回答的 JSON 和 etcd v3 的 gRPC 网关一样
//! （`POST /v3/kv/put`、`/v3/kv/range`、`/v3/kv/deleterange`、`/v3/kv/txn`、`/v3/kv/compaction`、
//! `/v3/watch`、`/v3/lease/*`、`/v3/cluster/member/*`、`/v3/maintenance/status`、
//! `/v3/maintenance/transfer-leadership`）：键和值是 base64，64 位整数写成字符串，零值省略，
//! 错误是 `{"error","code","message"}`。所以给 etcd 网关写的客户端（curl、各种语言的 HTTP 客户端）
//! 不用改就能用。gRPC 本身没有做。
use crate::codec::{b64, unb64};
use crate::json::{esc, Json};
use crate::mvcc::{
    ApplyResp, Cmp, Compare, DeleteReq, EventType, KeyValue, Op, OpResp, PutReq, RangeReq,
    RangeResp, ReqOp, Target, TxnReq,
};
use crate::node::{member_id, Member, Shared, Watcher};
use crate::raft::Change;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{mpsc, Arc};
use std::time::Duration;

pub fn serve(l: TcpListener, sh: Arc<Shared>) {
    for s in l.incoming().flatten() {
        let sh = sh.clone();
        let _ = s.set_nodelay(true);
        std::thread::spawn(move || {
            let _ = conn(s, sh);
        });
    }
}

struct Req {
    method: String,
    path: String,
    body: Vec<u8>,
    keep_alive: bool,
}

fn read_req(r: &mut BufReader<TcpStream>) -> std::io::Result<Option<Req>> {
    let mut line = String::new();
    if r.read_line(&mut line)? == 0 {
        return Ok(None);
    }
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("").to_string();
    let http10 = parts.next().is_some_and(|v| v == "HTTP/1.0");
    let mut len = 0usize;
    let mut keep_alive = !http10;
    loop {
        let mut h = String::new();
        if r.read_line(&mut h)? == 0 {
            return Ok(None);
        }
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            let v = v.trim();
            if k.eq_ignore_ascii_case("content-length") {
                len = v.parse().unwrap_or(0);
            } else if k.eq_ignore_ascii_case("connection") {
                keep_alive = !v.eq_ignore_ascii_case("close");
            }
        }
    }
    if len > 64 << 20 {
        return Err(std::io::Error::other("request too large"));
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body)?;
    Ok(Some(Req {
        method,
        path,
        body,
        keep_alive,
    }))
}

fn conn(s: TcpStream, sh: Arc<Shared>) -> std::io::Result<()> {
    let mut w = s.try_clone()?;
    let mut r = BufReader::with_capacity(64 * 1024, s);
    while let Some(req) = read_req(&mut r)? {
        let path = req.path.split('?').next().unwrap_or("").to_string();
        // 流式的接口自己写回答
        if path == "/v3/watch" {
            return watch(&mut w, &sh, &req.body);
        }
        let (code, body) = route(&sh, &req.method, &path, &req.body);
        let reason = match code {
            200 => "OK",
            400 => "Bad Request",
            404 => "Not Found",
            503 => "Service Unavailable",
            504 => "Gateway Timeout",
            _ => "Error",
        };
        let head = format!(
            "HTTP/1.1 {code} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{}\r\n",
            body.len(),
            if req.keep_alive { "" } else { "Connection: close\r\n" }
        );
        let mut out = head.into_bytes();
        out.extend_from_slice(body.as_bytes());
        w.write_all(&out)?;
        if !req.keep_alive {
            return Ok(());
        }
    }
    Ok(())
}

// ------------------------------------------------------------------ JSON 小工具

fn field<'a>(j: &'a Json, snake: &str) -> Option<&'a Json> {
    if let Some(v) = j.get(snake) {
        return Some(v);
    }
    // 也接受 camelCase（grpc-gateway 两种都认）
    let mut camel = String::new();
    let mut up = false;
    for c in snake.chars() {
        if c == '_' {
            up = true;
        } else if up {
            camel.extend(c.to_uppercase());
            up = false;
        } else {
            camel.push(c);
        }
    }
    j.get(&camel)
}

fn int(j: &Json, k: &str) -> i64 {
    match field(j, k) {
        Some(Json::Num(n)) => *n as i64,
        Some(Json::Str(s)) => s.parse().unwrap_or(0),
        _ => 0,
    }
}

fn boolean(j: &Json, k: &str) -> bool {
    matches!(field(j, k), Some(Json::Bool(true)))
}

fn bytes(j: &Json, k: &str) -> Result<Vec<u8>, String> {
    match field(j, k) {
        Some(Json::Str(s)) => unb64(s).map_err(|e| format!("{k}: {e}")),
        None | Some(Json::Null) => Ok(Vec::new()),
        _ => Err(format!("{k}: expected a base64 string")),
    }
}

fn enum_of(j: &Json, k: &str, names: &[&str]) -> usize {
    match field(j, k) {
        Some(Json::Str(s)) => names.iter().position(|n| n == s).unwrap_or(0),
        Some(Json::Num(n)) => *n as usize,
        _ => 0,
    }
}

struct Out(String);

impl Out {
    fn new() -> Out {
        Out(String::from("{"))
    }
    fn sep(&mut self) {
        if self.0.len() > 1 {
            self.0.push(',');
        }
    }
    fn raw(mut self, k: &str, v: &str) -> Out {
        self.sep();
        self.0.push('"');
        self.0.push_str(k);
        self.0.push_str("\":");
        self.0.push_str(v);
        self
    }
    /// 64 位整数写成字符串，零省略
    fn int(self, k: &str, v: i64) -> Out {
        if v == 0 {
            return self;
        }
        self.raw(k, &format!("\"{v}\""))
    }
    fn uint(self, k: &str, v: u64) -> Out {
        if v == 0 {
            return self;
        }
        self.raw(k, &format!("\"{v}\""))
    }
    fn bytes(self, k: &str, v: &[u8]) -> Out {
        if v.is_empty() {
            return self;
        }
        self.raw(k, &format!("\"{}\"", b64(v)))
    }
    fn tru(self, k: &str, v: bool) -> Out {
        if !v {
            return self;
        }
        self.raw(k, "true")
    }
    fn s(self, k: &str, v: &str) -> Out {
        self.raw(k, &esc(v))
    }
    fn done(mut self) -> String {
        self.0.push('}');
        self.0
    }
}

fn header(sh: &Shared, rev: i64) -> String {
    let term = sh.status.lock().unwrap().term;
    Out::new()
        .uint("cluster_id", sh.cluster_id)
        .uint("member_id", sh.id)
        .int("revision", rev)
        .uint("raft_term", term)
        .done()
}

fn kv_json(kv: &KeyValue) -> String {
    Out::new()
        .bytes("key", &kv.key)
        .int("create_revision", kv.create_revision)
        .int("mod_revision", kv.mod_revision)
        .int("version", kv.version)
        .bytes("value", &kv.value)
        .int("lease", kv.lease)
        .done()
}

fn arr(items: impl IntoIterator<Item = String>) -> String {
    let v: Vec<String> = items.into_iter().collect();
    format!("[{}]", v.join(","))
}

fn err(code: u16, grpc: u32, msg: &str) -> (u16, String) {
    (
        code,
        Out::new()
            .raw("code", &grpc.to_string())
            .s("message", msg)
            .done(),
    )
}

/// 状态机或共识的错误 → HTTP 状态和 gRPC 码（和 etcd 网关一样）。
fn kv_err(msg: &str) -> (u16, String) {
    if msg.contains("compacted") || msg.contains("future revision") {
        err(400, 11, msg)
    } else if msg.contains("lease not found") || msg.contains("member not found") {
        err(404, 5, msg)
    } else if msg.contains("already exist") {
        err(400, 9, msg)
    } else if msg.contains("timed out") {
        err(504, 4, msg)
    } else if msg.contains("no leader")
        || msg.contains("leader changed")
        || msg.contains("stopped")
        || msg.contains("not leader")
        || msg.contains("unhealthy")
        || msg.contains("transfer")
    {
        err(503, 14, msg)
    } else {
        err(400, 3, msg)
    }
}

// ------------------------------------------------------------------ 请求 → 操作

fn range_req(j: &Json) -> Result<RangeReq, String> {
    Ok(RangeReq {
        key: bytes(j, "key")?,
        range_end: bytes(j, "range_end")?,
        limit: int(j, "limit"),
        revision: int(j, "revision"),
        keys_only: boolean(j, "keys_only"),
        count_only: boolean(j, "count_only"),
        serializable: boolean(j, "serializable"),
        sort_order: enum_of(j, "sort_order", &["NONE", "ASCEND", "DESCEND"]) as u8,
    })
}

fn put_req(j: &Json) -> Result<PutReq, String> {
    Ok(PutReq {
        key: bytes(j, "key")?,
        value: bytes(j, "value")?,
        lease: int(j, "lease"),
        prev_kv: boolean(j, "prev_kv"),
        ignore_value: boolean(j, "ignore_value"),
        ignore_lease: boolean(j, "ignore_lease"),
    })
}

fn del_req(j: &Json) -> Result<DeleteReq, String> {
    Ok(DeleteReq {
        key: bytes(j, "key")?,
        range_end: bytes(j, "range_end")?,
        prev_kv: boolean(j, "prev_kv"),
    })
}

fn txn_req(j: &Json, depth: u32) -> Result<TxnReq, String> {
    if depth > 8 {
        return Err("etcdserver: too many operations in txn request".into());
    }
    let mut t = TxnReq::default();
    for c in field(j, "compare").and_then(|c| c.arr()).unwrap_or(&[]) {
        let target = match enum_of(c, "target", &["VERSION", "CREATE", "MOD", "VALUE", "LEASE"]) {
            1 => Target::Create,
            2 => Target::Mod,
            3 => Target::Value,
            4 => Target::Lease,
            _ => Target::Version,
        };
        let result = match enum_of(c, "result", &["EQUAL", "GREATER", "LESS", "NOT_EQUAL"]) {
            1 => Cmp::Greater,
            2 => Cmp::Less,
            3 => Cmp::NotEqual,
            _ => Cmp::Equal,
        };
        let num = match target {
            Target::Version => int(c, "version"),
            Target::Create => int(c, "create_revision"),
            Target::Mod => int(c, "mod_revision"),
            Target::Lease => int(c, "lease"),
            Target::Value => 0,
        };
        t.compare.push(Compare {
            target,
            result,
            key: bytes(c, "key")?,
            range_end: bytes(c, "range_end")?,
            num,
            value: bytes(c, "value")?,
        });
    }
    for (which, name) in [(0, "success"), (1, "failure")] {
        let mut ops = Vec::new();
        for o in field(j, name).and_then(|c| c.arr()).unwrap_or(&[]) {
            let op = if let Some(r) = field(o, "request_range") {
                ReqOp::Range(range_req(r)?)
            } else if let Some(p) = field(o, "request_put") {
                ReqOp::Put(put_req(p)?)
            } else if let Some(d) = field(o, "request_delete_range") {
                ReqOp::Delete(del_req(d)?)
            } else if let Some(t) = field(o, "request_txn") {
                ReqOp::Txn(Box::new(txn_req(t, depth + 1)?))
            } else {
                return Err("etcdserver: empty request in txn".into());
            };
            ops.push(op);
        }
        if which == 0 {
            t.success = ops;
        } else {
            t.failure = ops;
        }
    }
    Ok(t)
}

// ------------------------------------------------------------------ 回答

fn range_json(sh: &Shared, r: &RangeResp, rev: i64, with_header: bool) -> String {
    let mut o = Out::new();
    if with_header {
        o = o.raw("header", &header(sh, rev));
    }
    if !r.kvs.is_empty() {
        o = o.raw("kvs", &arr(r.kvs.iter().map(kv_json)));
    }
    o.tru("more", r.more).int("count", r.count).done()
}

fn op_resp_json(sh: &Shared, r: &OpResp, rev: i64) -> String {
    let inner_header = Out::new().int("revision", rev).done();
    match r {
        OpResp::Range(x) => {
            let inner_header = Out::new().int("revision", x.rev).done();
            let body = range_json(sh, x, rev, false);
            // range 的内层回答也带 header
            let body = format!(
                "{{\"header\":{inner_header}{}",
                if body.len() > 2 {
                    format!(",{}", &body[1..])
                } else {
                    "}".into()
                }
            );
            Out::new().raw("response_range", &body).done()
        }
        OpResp::Put { prev } => {
            let mut o = Out::new().raw("header", &inner_header);
            if let Some(p) = prev {
                o = o.raw("prev_kv", &kv_json(p));
            }
            Out::new().raw("response_put", &o.done()).done()
        }
        OpResp::Delete { deleted, prev } => {
            let mut o = Out::new()
                .raw("header", &inner_header)
                .int("deleted", *deleted);
            if !prev.is_empty() {
                o = o.raw("prev_kvs", &arr(prev.iter().map(kv_json)));
            }
            Out::new().raw("response_delete_range", &o.done()).done()
        }
        OpResp::Txn {
            succeeded,
            responses,
        } => {
            // 和 etcd 一样，嵌套事务的 header 是空的
            let mut o = Out::new().raw("header", "{}").tru("succeeded", *succeeded);
            if !responses.is_empty() {
                o = o.raw(
                    "responses",
                    &arr(responses.iter().map(|x| op_resp_json(sh, x, rev))),
                );
            }
            Out::new().raw("response_txn", &o.done()).done()
        }
    }
}

fn parse_body(body: &[u8]) -> Result<Json, (u16, String)> {
    if body.is_empty() {
        return Ok(Json::Obj(Vec::new()));
    }
    let s = std::str::from_utf8(body).map_err(|_| err(400, 3, "request body is not UTF-8"))?;
    Json::parse(s).map_err(|e| err(400, 3, &format!("invalid JSON: {e}")))
}

fn route(sh: &Shared, method: &str, path: &str, body: &[u8]) -> (u16, String) {
    match (method, path) {
        ("GET", "/health") | ("GET", "/readyz") | ("GET", "/livez") => {
            let st = sh.status();
            if st.leader != 0 {
                (200, "{\"health\":\"true\",\"reason\":\"\"}".into())
            } else {
                (
                    503,
                    "{\"health\":\"false\",\"reason\":\"RAFT NO LEADER\"}".into(),
                )
            }
        }
        ("GET", "/version") => (
            200,
            "{\"etcdserver\":\"3.6.0-akv\",\"etcdcluster\":\"3.6.0\"}".into(),
        ),
        ("GET", "/metrics") => {
            let st = sh.status();
            (
                200,
                format!(
                    "akv_server_has_leader {}\nakv_server_is_leader {}\nakv_raft_term {}\nakv_raft_commit_index {}\nakv_raft_applied_index {}\nakv_mvcc_keys {}\n",
                    (st.leader != 0) as u8,
                    (st.leader == sh.id) as u8,
                    st.term,
                    st.commit,
                    st.applied,
                    st.db_keys
                ),
            )
        }
        ("POST", p) => {
            let j = match parse_body(body) {
                Ok(j) => j,
                Err(e) => return e,
            };
            post(sh, p, &j)
        }
        _ => err(404, 12, "Not Found"),
    }
}

fn post(sh: &Shared, path: &str, j: &Json) -> (u16, String) {
    let res: Result<String, String> = (|| match path {
        "/v3/kv/range" => {
            let r = range_req(j)?;
            if !r.serializable {
                sh.read_barrier()?;
            }
            let m = sh.mvcc.read().unwrap();
            let out = m.range(&r).map_err(|e| e.to_string())?;
            Ok(range_json(sh, &out, m.rev, true))
        }
        "/v3/kv/put" => {
            let p = put_req(j)?;
            if p.key.is_empty() {
                return Err("etcdserver: key is not provided".into());
            }
            let (r, rev) = sh.write(Op::Put(p))?;
            let mut o = Out::new().raw("header", &header(sh, rev));
            if let ApplyResp::Op(OpResp::Put { prev: Some(p) }) = &r {
                o = o.raw("prev_kv", &kv_json(p));
            }
            Ok(o.done())
        }
        "/v3/kv/deleterange" => {
            let d = del_req(j)?;
            if d.key.is_empty() {
                return Err("etcdserver: key is not provided".into());
            }
            let (r, rev) = sh.write(Op::Delete(d))?;
            let mut o = Out::new().raw("header", &header(sh, rev));
            if let ApplyResp::Op(OpResp::Delete { deleted, prev }) = &r {
                o = o.int("deleted", *deleted);
                if !prev.is_empty() {
                    o = o.raw("prev_kvs", &arr(prev.iter().map(kv_json)));
                }
            }
            Ok(o.done())
        }
        "/v3/kv/txn" => {
            let t = txn_req(j, 0)?;
            let op = Op::Txn(t);
            let (resp, rev) = if op.read_only() {
                sh.read_barrier()?;
                let m = sh.mvcc.read().unwrap();
                let Op::Txn(t) = &op else { unreachable!() };
                (
                    crate::mvcc::read_txn(&m, t).map_err(|e| e.to_string())?,
                    m.rev,
                )
            } else {
                match sh.write(op)? {
                    (ApplyResp::Op(r), rev) => (r, rev),
                    _ => unreachable!(),
                }
            };
            let OpResp::Txn {
                succeeded,
                responses,
            } = resp
            else {
                unreachable!()
            };
            let mut o = Out::new()
                .raw("header", &header(sh, rev))
                .tru("succeeded", succeeded);
            if !responses.is_empty() {
                o = o.raw(
                    "responses",
                    &arr(responses.iter().map(|x| op_resp_json(sh, x, rev))),
                );
            }
            Ok(o.done())
        }
        "/v3/kv/compaction" => {
            let rev = int(j, "revision");
            let (_, cur) = sh.write(Op::Compact(rev))?;
            Ok(Out::new().raw("header", &header(sh, cur)).done())
        }
        "/v3/lease/grant" | "/v3/kv/lease/grant" => {
            let ttl = int(j, "TTL").max(1);
            let mut id = int(j, "ID");
            if id == 0 {
                id = (crate::node::member_id(&format!(
                    "{}-{:?}",
                    sh.id,
                    std::time::SystemTime::now()
                )) & 0x3fff_ffff_ffff_ffff) as i64;
            }
            let (_, rev) = sh.write(Op::LeaseGrant { id, ttl })?;
            Ok(Out::new()
                .raw("header", &header(sh, rev))
                .int("ID", id)
                .int("TTL", ttl)
                .done())
        }
        "/v3/lease/revoke" | "/v3/kv/lease/revoke" => {
            let id = int(j, "ID");
            let (_, rev) = sh.write(Op::LeaseRevoke(id))?;
            Ok(Out::new().raw("header", &header(sh, rev)).done())
        }
        "/v3/lease/keepalive" => {
            // 续期：提交一个空的写（确认还是这个集群的主副本）以后把到期时间往后推
            let id = int(j, "ID");
            sh.read_barrier()?;
            let (ttl, rev) = {
                let m = sh.mvcc.read().unwrap();
                let l = m
                    .leases
                    .get(&id)
                    .ok_or("etcdserver: requested lease not found")?;
                (l.ttl, m.rev)
            };
            sh.lease_expiry.lock().unwrap().insert(
                id,
                std::time::Instant::now() + Duration::from_secs(ttl.max(1) as u64),
            );
            // 主副本才真正撤销过期的租约；续期请求转给主副本的那一份由 keepalive_remote 做
            keepalive_on_leader(sh, id, ttl);
            let inner = Out::new()
                .raw("header", &header(sh, rev))
                .int("ID", id)
                .int("TTL", ttl)
                .done();
            Ok(Out::new().raw("result", &inner).done())
        }
        "/v3/lease/timetolive" | "/v3/kv/lease/timetolive" => {
            let id = int(j, "ID");
            let m = sh.mvcc.read().unwrap();
            match m.leases.get(&id) {
                None => Ok(Out::new()
                    .raw("header", &header(sh, m.rev))
                    .int("ID", id)
                    .int("TTL", -1)
                    .done()),
                Some(l) => {
                    let left = sh
                        .lease_expiry
                        .lock()
                        .unwrap()
                        .get(&id)
                        .map(|t| {
                            t.saturating_duration_since(std::time::Instant::now())
                                .as_secs() as i64
                        })
                        .unwrap_or(l.ttl);
                    let mut o = Out::new()
                        .raw("header", &header(sh, m.rev))
                        .int("ID", id)
                        .int("TTL", left)
                        .int("grantedTTL", l.ttl);
                    if boolean(j, "keys") && !l.keys.is_empty() {
                        o = o.raw(
                            "keys",
                            &arr(l.keys.iter().map(|k| format!("\"{}\"", b64(k)))),
                        );
                    }
                    Ok(o.done())
                }
            }
        }
        "/v3/lease/leases" | "/v3/kv/lease/leases" => {
            let m = sh.mvcc.read().unwrap();
            let ls = arr(m.leases.keys().map(|id| Out::new().int("ID", *id).done()));
            Ok(Out::new()
                .raw("header", &header(sh, m.rev))
                .raw("leases", &ls)
                .done())
        }
        "/v3/cluster/member/list" => {
            if !boolean(j, "linearizable") {
                // 默认读本地
            } else {
                sh.read_barrier()?;
            }
            // 和 etcd 一样，成员列表的 header 不带修订号
            Ok(Out::new()
                .raw("header", &header(sh, 0))
                .raw("members", &members_json(sh))
                .done())
        }
        "/v3/cluster/member/add" => {
            let peers: Vec<String> = field(j, "peer_u_r_ls")
                .or_else(|| j.get("peerURLs"))
                .and_then(|p| p.arr())
                .unwrap_or(&[])
                .iter()
                .filter_map(|p| p.str().map(strip_scheme))
                .collect();
            let peer = peers
                .first()
                .ok_or("etcdserver: peerURLs is empty")?
                .clone();
            let id = member_id(&peer);
            if sh.status().members.contains_key(&id) {
                return Err("etcdserver: member ID already exist".into());
            }
            let learner = j.get("isLearner").and_then(|b| b.bool()).unwrap_or(false);
            let mem = Member {
                id,
                name: String::new(),
                peer: peer.clone(),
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
            let me = member_one(&mem);
            Ok(Out::new()
                .raw("header", &header(sh, rev))
                .raw("member", &me)
                .raw("members", &members_json(sh))
                .done())
        }
        "/v3/cluster/member/remove" => {
            let id = int(j, "ID") as u64;
            if !sh.status().members.contains_key(&id) {
                return Err("etcdserver: member not found".into());
            }
            sh.member_change(Change::Remove, id, None)?;
            let rev = sh.mvcc.read().unwrap().rev;
            Ok(Out::new()
                .raw("header", &header(sh, rev))
                .raw("members", &members_json(sh))
                .done())
        }
        "/v3/cluster/member/promote" => {
            let id = int(j, "ID") as u64;
            let st = sh.status();
            let m = st.members.get(&id).ok_or("etcdserver: member not found")?;
            if !m.learner {
                return Err("etcdserver: can only promote a learner member".into());
            }
            sh.member_change(Change::AddVoter, id, None)?;
            let rev = sh.mvcc.read().unwrap().rev;
            Ok(Out::new()
                .raw("header", &header(sh, rev))
                .raw("members", &members_json(sh))
                .done())
        }
        "/v3/maintenance/status" => {
            let st = sh.status();
            let (rev, db) = {
                let m = sh.mvcc.read().unwrap();
                (m.rev, m.key_count())
            };
            Ok(Out::new()
                .raw("header", &header(sh, rev))
                .s("version", "3.6.0-akv")
                .int("dbSize", db as i64)
                .uint("leader", st.leader)
                .uint("raftIndex", st.commit)
                .uint("raftTerm", st.term)
                .uint("raftAppliedIndex", st.applied)
                .tru(
                    "isLearner",
                    st.members.get(&sh.id).is_some_and(|m| m.learner),
                )
                .done())
        }
        "/v3/maintenance/transfer-leadership" => {
            let to = int(j, "targetID") as u64;
            sh.transfer(to)?;
            let rev = sh.mvcc.read().unwrap().rev;
            Ok(Out::new().raw("header", &header(sh, rev)).done())
        }
        _ => Err("NotFound".into()),
    })();
    match res {
        Ok(b) => (200, b),
        Err(e) if e == "NotFound" => err(404, 12, "Not Found"),
        Err(e) => kv_err(&e),
    }
}

/// 续期只在主副本上算数（它撤销过期的租约）：不是主副本时把请求转给主副本的客户端地址。
fn keepalive_on_leader(sh: &Shared, id: i64, _ttl: i64) {
    let st = sh.status();
    if st.leader == sh.id || st.leader == 0 {
        return;
    }
    let Some(addr) = st
        .members
        .get(&st.leader)
        .map(|m| m.client.clone())
        .filter(|a| !a.is_empty())
    else {
        return;
    };
    let body = format!("{{\"ID\":\"{id}\"}}");
    std::thread::spawn(move || {
        if let Ok(mut s) = TcpStream::connect(&addr) {
            let _ = s.set_read_timeout(Some(Duration::from_secs(3)));
            let _ = write!(
                s,
                "POST /v3/lease/keepalive HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\nX-Akv-Forwarded: 1\r\n\r\n{body}",
                body.len()
            );
            let mut sink = Vec::new();
            let _ = s.read_to_end(&mut sink);
        }
    });
}

fn strip_scheme(u: &str) -> String {
    u.trim_start_matches("http://")
        .trim_start_matches("https://")
        .trim_end_matches('/')
        .to_string()
}

fn member_one(m: &Member) -> String {
    let mut o = Out::new().uint("ID", m.id);
    if !m.name.is_empty() {
        o = o.s("name", &m.name);
    }
    o = o.raw(
        "peerURLs",
        &format!("[{}]", esc(&format!("http://{}", m.peer))),
    );
    if !m.client.is_empty() {
        o = o.raw(
            "clientURLs",
            &format!("[{}]", esc(&format!("http://{}", m.client))),
        );
    }
    o.tru("isLearner", m.learner).done()
}

fn members_json(sh: &Shared) -> String {
    arr(sh.status().members.values().map(member_one))
}

// ------------------------------------------------------------------ watch

fn event_json(e: &crate::mvcc::Event) -> String {
    let mut o = Out::new();
    if e.kind == EventType::Delete {
        o = o.s("type", "DELETE");
    }
    o = o.raw("kv", &kv_json(&e.kv));
    if let Some(p) = &e.prev {
        o = o.raw("prev_kv", &kv_json(p));
    }
    o.done()
}

fn chunk(w: &mut TcpStream, s: &str) -> std::io::Result<()> {
    let line = format!("{s}\n");
    write!(w, "{:x}\r\n{line}\r\n", line.len())?;
    w.flush()
}

/// `POST /v3/watch`：分块传输，一行一个 `{"result":{…}}`（和 etcd 网关一样）。先送 created，
/// 再送从 start_revision 起的历史，然后实时送新的事件，直到客户端断开。
fn watch(w: &mut TcpStream, sh: &Arc<Shared>, body: &[u8]) -> std::io::Result<()> {
    let j = match parse_body(body) {
        Ok(j) => j,
        Err((c, b)) => {
            let _ = write!(
                w,
                "HTTP/1.1 {c} Bad Request\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{b}",
                b.len()
            );
            return Ok(());
        }
    };
    let cr = field(&j, "create_request")
        .cloned()
        .unwrap_or(Json::Obj(Vec::new()));
    let key = bytes(&cr, "key").unwrap_or_default();
    let end = bytes(&cr, "range_end").unwrap_or_default();
    let start = int(&cr, "start_revision");
    let prev_kv = boolean(&cr, "prev_kv");
    let filters: Vec<String> = field(&cr, "filters")
        .and_then(|f| f.arr())
        .unwrap_or(&[])
        .iter()
        .filter_map(|f| match f {
            Json::Str(s) => Some(s.clone()),
            Json::Num(n) => Some(if *n as i64 == 0 {
                "NOPUT".into()
            } else {
                "NODELETE".into()
            }),
            _ => None,
        })
        .collect();
    write!(
        w,
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n"
    )?;
    let (tx, rx) = mpsc::channel();
    // 注册和取历史要在同一个修订号上：拿着状态机的读锁做
    let (wid, history, cur) = {
        let m = sh.mvcc.read().unwrap();
        let cur = m.rev;
        let hist = if start > 0 && start <= cur {
            match m.history(&key, &end, start, prev_kv) {
                Ok(h) => Some(h),
                Err(_) => {
                    // 和 etcd 一样：先 created，再一条带压缩位置的 canceled
                    let compact = m.compact_rev;
                    drop(m);
                    let created = Out::new()
                        .raw("header", &header(sh, cur))
                        .tru("created", true)
                        .done();
                    chunk(w, &Out::new().raw("result", &created).done())?;
                    let canceled = Out::new()
                        .raw("header", &header(sh, 0))
                        .tru("canceled", true)
                        .int("compact_revision", compact)
                        .done();
                    chunk(w, &Out::new().raw("result", &canceled).done())?;
                    return w.write_all(b"0\r\n\r\n");
                }
            }
        } else {
            None
        };
        let mut hub = sh.watch.lock().unwrap();
        sh.watchers
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        hub.next_id += 1;
        let id = hub.next_id - 1;
        hub.list.push(Watcher {
            id,
            key: key.clone(),
            end: end.clone(),
            prev_kv,
            no_put: filters.iter().any(|f| f == "NOPUT"),
            no_delete: filters.iter().any(|f| f == "NODELETE"),
            from: cur + 1,
            tx,
        });
        (id, hist, cur)
    };
    let created = Out::new()
        .raw("header", &header(sh, cur))
        .int("watch_id", 0)
        .tru("created", true)
        .done();
    chunk(w, &Out::new().raw("result", &created).done())?;
    if let Some(h) = history {
        // 和 etcd 一样，历史合成一批送（header 是当前的修订号），每批最多 1000 个事件，
        // 同一个修订号的事件不拆开
        let evs: Vec<(i64, String)> = h
            .iter()
            .filter(|(_, _, e)| match e.kind {
                EventType::Put => !filters.iter().any(|f| f == "NOPUT"),
                EventType::Delete => !filters.iter().any(|f| f == "NODELETE"),
            })
            .map(|(r, _, e)| (*r, event_json(e)))
            .collect();
        let mut i = 0;
        while i < evs.len() {
            let mut j = (i + 1000).min(evs.len());
            while j < evs.len() && evs[j].0 == evs[j - 1].0 {
                j += 1;
            }
            let batch = arr(evs[i..j].iter().map(|(_, e)| e.clone()));
            let inner = Out::new()
                .raw("header", &header(sh, cur))
                .int("watch_id", 0)
                .raw("events", &batch)
                .done();
            chunk(w, &Out::new().raw("result", &inner).done())?;
            i = j;
        }
    }
    let _ = w.set_write_timeout(Some(Duration::from_secs(10)));
    loop {
        match rx.recv_timeout(Duration::from_secs(10)) {
            Ok(msg) => {
                let inner = Out::new()
                    .raw("header", &header(sh, msg.rev))
                    .int("watch_id", 0)
                    .raw("events", &arr(msg.events.iter().map(event_json)))
                    .done();
                if chunk(w, &Out::new().raw("result", &inner).done()).is_err() {
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                // 进度通知（也用来发现客户端断开）
                let rev = sh.mvcc.read().unwrap().rev;
                let inner = Out::new()
                    .raw("header", &header(sh, rev))
                    .int("watch_id", 0)
                    .done();
                if chunk(w, &Out::new().raw("result", &inner).done()).is_err() {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    sh.watch.lock().unwrap().list.retain(|x| x.id != wid);
    sh.watchers
        .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    Ok(())
}
