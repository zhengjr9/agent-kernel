//! protobuf 的线上格式（手写，不用生成的代码）和 etcd v3 的消息（`etcdserverpb`、`mvccpb`，字段号和
//! etcd 3.6 的 rpc.proto / kv.proto 一样）。proto3 的规矩：零值不写；重复的数值字段收的时候两种写法
//! （packed 和一个一个）都认；不认识的字段跳过。
use crate::api::{Header, RangeOpts};
use crate::mvcc::{
    Cmp, Compare, DeleteReq, Event, EventType, KeyValue, OpResp, PutReq, RangeReq, RangeResp,
    ReqOp, Target, TxnReq,
};
use crate::node::Member;

// ------------------------------------------------------------------ 编码

#[derive(Default)]
pub struct Enc {
    pub b: Vec<u8>,
}

impl Enc {
    pub fn new() -> Enc {
        Enc {
            b: Vec::with_capacity(64),
        }
    }
    fn varint(&mut self, mut v: u64) {
        while v >= 0x80 {
            self.b.push((v as u8) | 0x80);
            v >>= 7;
        }
        self.b.push(v as u8);
    }
    fn tag(&mut self, field: u32, wire: u8) {
        self.varint(((field as u64) << 3) | wire as u64);
    }
    pub fn u64(&mut self, f: u32, v: u64) -> &mut Self {
        if v != 0 {
            self.tag(f, 0);
            self.varint(v);
        }
        self
    }
    /// int64 / enum：负数按 64 位补码写（10 个字节），和 Go 的 protobuf 一样
    pub fn i64(&mut self, f: u32, v: i64) -> &mut Self {
        self.u64(f, v as u64)
    }
    pub fn bool(&mut self, f: u32, v: bool) -> &mut Self {
        self.u64(f, v as u64)
    }
    /// 长度前缀的字段，空的也写（重复字段里的元素、要表示“有”的子消息）
    pub fn raw(&mut self, f: u32, v: &[u8]) -> &mut Self {
        self.tag(f, 2);
        self.varint(v.len() as u64);
        self.b.extend_from_slice(v);
        self
    }
    pub fn bytes(&mut self, f: u32, v: &[u8]) -> &mut Self {
        if !v.is_empty() {
            self.raw(f, v);
        }
        self
    }
    pub fn str(&mut self, f: u32, v: &str) -> &mut Self {
        self.bytes(f, v.as_bytes())
    }
    /// 子消息：先编到一个临时的缓冲里，再写长度和内容
    pub fn msg(&mut self, f: u32, build: impl FnOnce(&mut Enc)) -> &mut Self {
        let mut e = Enc::new();
        build(&mut e);
        self.raw(f, &e.b)
    }
    pub fn done(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.b)
    }
}

// ------------------------------------------------------------------ 解码

pub enum Val<'a> {
    Varint(u64),
    Bytes(&'a [u8]),
    Fixed64(u64),
    Fixed32(u32),
}

impl Val<'_> {
    pub fn u64(&self) -> u64 {
        match self {
            Val::Varint(v) | Val::Fixed64(v) => *v,
            Val::Fixed32(v) => *v as u64,
            Val::Bytes(_) => 0,
        }
    }
    pub fn i64(&self) -> i64 {
        self.u64() as i64
    }
    pub fn bool(&self) -> bool {
        self.u64() != 0
    }
    pub fn bytes(&self) -> &[u8] {
        match self {
            Val::Bytes(b) => b,
            _ => &[],
        }
    }
    pub fn string(&self) -> String {
        String::from_utf8_lossy(self.bytes()).into_owned()
    }
    /// 重复的数值字段：packed（一个长度前缀里一串 varint）或者单个
    pub fn varints(&self) -> Result<Vec<u64>, String> {
        match self {
            Val::Bytes(b) => {
                let mut out = Vec::new();
                let mut i = 0;
                while i < b.len() {
                    let (v, n) = read_varint(&b[i..])?;
                    out.push(v);
                    i += n;
                }
                Ok(out)
            }
            v => Ok(vec![v.u64()]),
        }
    }
}

fn read_varint(b: &[u8]) -> Result<(u64, usize), String> {
    let mut v = 0u64;
    for (i, &c) in b.iter().enumerate().take(10) {
        v |= ((c & 0x7f) as u64) << (7 * i);
        if c & 0x80 == 0 {
            return Ok((v, i + 1));
        }
    }
    Err("protobuf: bad varint".into())
}

/// 一个字段一个字段地读：`(字段号, 值)`
pub struct Dec<'a> {
    b: &'a [u8],
    at: usize,
}

impl<'a> Dec<'a> {
    pub fn new(b: &'a [u8]) -> Dec<'a> {
        Dec { b, at: 0 }
    }
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Result<Option<(u32, Val<'a>)>, String> {
        if self.at >= self.b.len() {
            return Ok(None);
        }
        let (key, n) = read_varint(&self.b[self.at..])?;
        self.at += n;
        let field = (key >> 3) as u32;
        let rest = &self.b[self.at..];
        let v = match key & 7 {
            0 => {
                let (v, n) = read_varint(rest)?;
                self.at += n;
                Val::Varint(v)
            }
            1 => {
                let x = rest.get(..8).ok_or("protobuf: truncated fixed64")?;
                self.at += 8;
                Val::Fixed64(u64::from_le_bytes(x.try_into().unwrap()))
            }
            2 => {
                let (len, n) = read_varint(rest)?;
                let len = len as usize;
                let x = rest
                    .get(n..n.checked_add(len).ok_or("protobuf: bad length")?)
                    .ok_or("protobuf: truncated field")?;
                self.at += n + len;
                Val::Bytes(x)
            }
            5 => {
                let x = rest.get(..4).ok_or("protobuf: truncated fixed32")?;
                self.at += 4;
                Val::Fixed32(u32::from_le_bytes(x.try_into().unwrap()))
            }
            _ => return Err("protobuf: unsupported wire type".into()),
        };
        if field == 0 {
            return Err("protobuf: field number 0".into());
        }
        Ok(Some((field, v)))
    }
}

/// 读一个消息里的所有字段，交给 `f`
pub fn each(b: &[u8], mut f: impl FnMut(u32, Val) -> Result<(), String>) -> Result<(), String> {
    let mut d = Dec::new(b);
    while let Some((n, v)) = d.next()? {
        f(n, v)?;
    }
    Ok(())
}

// ------------------------------------------------------------------ etcd 的请求

pub fn range_req(b: &[u8]) -> Result<(RangeReq, RangeOpts), String> {
    let mut r = RangeReq::default();
    let mut o = RangeOpts::default();
    each(b, |n, v| {
        match n {
            1 => r.key = v.bytes().to_vec(),
            2 => r.range_end = v.bytes().to_vec(),
            3 => r.limit = v.i64(),
            4 => r.revision = v.i64(),
            5 => r.sort_order = v.u64().min(255) as u8,
            6 => o.sort_target = v.u64().min(255) as u8,
            7 => r.serializable = v.bool(),
            8 => r.keys_only = v.bool(),
            9 => r.count_only = v.bool(),
            10 => o.min_mod = v.i64(),
            11 => o.max_mod = v.i64(),
            12 => o.min_create = v.i64(),
            13 => o.max_create = v.i64(),
            _ => {}
        }
        Ok(())
    })?;
    r.opts = o;
    Ok((r, o))
}

pub fn put_req(b: &[u8]) -> Result<PutReq, String> {
    let mut p = PutReq::default();
    each(b, |n, v| {
        match n {
            1 => p.key = v.bytes().to_vec(),
            2 => p.value = v.bytes().to_vec(),
            3 => p.lease = v.i64(),
            4 => p.prev_kv = v.bool(),
            5 => p.ignore_value = v.bool(),
            6 => p.ignore_lease = v.bool(),
            _ => {}
        }
        Ok(())
    })?;
    Ok(p)
}

pub fn delete_req(b: &[u8]) -> Result<DeleteReq, String> {
    let mut d = DeleteReq::default();
    each(b, |n, v| {
        match n {
            1 => d.key = v.bytes().to_vec(),
            2 => d.range_end = v.bytes().to_vec(),
            3 => d.prev_kv = v.bool(),
            _ => {}
        }
        Ok(())
    })?;
    Ok(d)
}

fn compare(b: &[u8]) -> Result<Compare, String> {
    let (mut result, mut target) = (0u64, 0u64);
    let mut key = Vec::new();
    let mut end = Vec::new();
    let mut value = Vec::new();
    let mut nums = [0i64; 4]; // version, create, mod, lease
    each(b, |n, v| {
        match n {
            1 => result = v.u64(),
            2 => target = v.u64(),
            3 => key = v.bytes().to_vec(),
            4 => nums[0] = v.i64(),
            5 => nums[1] = v.i64(),
            6 => nums[2] = v.i64(),
            7 => value = v.bytes().to_vec(),
            8 => nums[3] = v.i64(),
            64 => end = v.bytes().to_vec(),
            _ => {}
        }
        Ok(())
    })?;
    let (target, num) = match target {
        0 => (Target::Version, nums[0]),
        1 => (Target::Create, nums[1]),
        2 => (Target::Mod, nums[2]),
        3 => (Target::Value, 0),
        4 => (Target::Lease, nums[3]),
        _ => return Err("etcdserver: invalid compare target".into()),
    };
    let result = match result {
        0 => Cmp::Equal,
        1 => Cmp::Greater,
        2 => Cmp::Less,
        3 => Cmp::NotEqual,
        _ => return Err("etcdserver: invalid compare result".into()),
    };
    Ok(Compare {
        target,
        result,
        key,
        range_end: end,
        num,
        value,
    })
}

fn request_op(b: &[u8], depth: u32) -> Result<ReqOp, String> {
    let mut op = None;
    each(b, |n, v| {
        match n {
            1 => op = Some(ReqOp::Range(range_req(v.bytes())?.0)),
            2 => op = Some(ReqOp::Put(put_req(v.bytes())?)),
            3 => op = Some(ReqOp::Delete(delete_req(v.bytes())?)),
            4 => op = Some(ReqOp::Txn(Box::new(txn_req_at(v.bytes(), depth + 1)?))),
            _ => {}
        }
        Ok(())
    })?;
    op.ok_or_else(|| "etcdserver: empty request in txn".into())
}

fn txn_req_at(b: &[u8], depth: u32) -> Result<TxnReq, String> {
    if depth > 8 {
        return Err("etcdserver: too many operations in txn request".into());
    }
    let mut t = TxnReq::default();
    each(b, |n, v| {
        match n {
            1 => t.compare.push(compare(v.bytes())?),
            2 => t.success.push(request_op(v.bytes(), depth)?),
            3 => t.failure.push(request_op(v.bytes(), depth)?),
            _ => {}
        }
        Ok(())
    })?;
    Ok(t)
}

pub fn txn_req(b: &[u8]) -> Result<TxnReq, String> {
    txn_req_at(b, 0)
}

/// 只有数值字段的小请求：返回 `[字段1, 字段2, …]`（没有的是 0）
pub fn ints<const N: usize>(b: &[u8]) -> Result<[i64; N], String> {
    let mut out = [0i64; N];
    each(b, |n, v| {
        if n >= 1 && (n as usize) <= N {
            out[n as usize - 1] = v.i64();
        }
        Ok(())
    })?;
    Ok(out)
}

/// MemberAddRequest：peerURLs 和 isLearner
pub fn member_add_req(b: &[u8]) -> Result<(Vec<String>, bool), String> {
    let mut peers = Vec::new();
    let mut learner = false;
    each(b, |n, v| {
        match n {
            1 => peers.push(v.string()),
            2 => learner = v.bool(),
            _ => {}
        }
        Ok(())
    })?;
    Ok((peers, learner))
}

/// MemberUpdateRequest：ID = 1，peerURLs = 2
pub fn member_update_req(b: &[u8]) -> Result<(u64, Vec<String>), String> {
    let mut id = 0;
    let mut peers = Vec::new();
    each(b, |n, v| {
        match n {
            1 => id = v.u64(),
            2 => peers.push(v.string()),
            _ => {}
        }
        Ok(())
    })?;
    Ok((id, peers))
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct WatchCreate {
    pub key: Vec<u8>,
    pub range_end: Vec<u8>,
    pub start_revision: i64,
    pub progress_notify: bool,
    pub no_put: bool,
    pub no_delete: bool,
    pub prev_kv: bool,
    pub watch_id: i64,
    /// 大的回答分成几片送（etcd 的 fragment）
    pub fragment: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum WatchReq {
    Create(WatchCreate),
    Cancel(i64),
    Progress,
    Other,
}

pub fn watch_req(b: &[u8]) -> Result<WatchReq, String> {
    let mut out = WatchReq::Other;
    each(b, |n, v| {
        match n {
            1 => {
                let mut c = WatchCreate::default();
                each(v.bytes(), |n, v| {
                    match n {
                        1 => c.key = v.bytes().to_vec(),
                        2 => c.range_end = v.bytes().to_vec(),
                        3 => c.start_revision = v.i64(),
                        4 => c.progress_notify = v.bool(),
                        5 => {
                            for f in v.varints()? {
                                match f {
                                    0 => c.no_put = true,
                                    1 => c.no_delete = true,
                                    _ => {}
                                }
                            }
                        }
                        6 => c.prev_kv = v.bool(),
                        7 => c.watch_id = v.i64(),
                        8 => c.fragment = v.bool(),
                        _ => {}
                    }
                    Ok(())
                })?;
                out = WatchReq::Create(c);
            }
            2 => out = WatchReq::Cancel(ints::<1>(v.bytes())?[0]),
            3 => out = WatchReq::Progress,
            _ => {}
        }
        Ok(())
    })?;
    Ok(out)
}

// ------------------------------------------------------------------ etcd 的回答

pub fn header(e: &mut Enc, f: u32, h: &Header) {
    e.msg(f, |e| {
        e.u64(1, h.cluster_id)
            .u64(2, h.member_id)
            .i64(3, h.revision)
            .u64(4, h.raft_term);
    });
}

/// 只带修订号的 header（事务里每个操作的回答）
fn rev_header(e: &mut Enc, f: u32, rev: i64) {
    e.msg(f, |e| {
        e.i64(3, rev);
    });
}

pub fn kv(e: &mut Enc, f: u32, kv: &KeyValue) {
    e.msg(f, |e| {
        e.bytes(1, &kv.key)
            .i64(2, kv.create_revision)
            .i64(3, kv.mod_revision)
            .i64(4, kv.version)
            .bytes(5, &kv.value)
            .i64(6, kv.lease);
    });
}

fn range_body(e: &mut Enc, r: &RangeResp) {
    for x in &r.kvs {
        kv(e, 2, x);
    }
    e.bool(3, r.more).i64(4, r.count);
}

pub fn range_resp(h: &Header, r: &RangeResp) -> Vec<u8> {
    let mut e = Enc::new();
    header(&mut e, 1, h);
    range_body(&mut e, r);
    e.done()
}

pub fn put_resp(h: &Header, prev: Option<&KeyValue>) -> Vec<u8> {
    let mut e = Enc::new();
    header(&mut e, 1, h);
    if let Some(p) = prev {
        kv(&mut e, 2, p);
    }
    e.done()
}

pub fn delete_resp(h: &Header, deleted: i64, prev: &[KeyValue]) -> Vec<u8> {
    let mut e = Enc::new();
    header(&mut e, 1, h);
    e.i64(2, deleted);
    for p in prev {
        kv(&mut e, 3, p);
    }
    e.done()
}

/// 事务里一个操作的回答（ResponseOp）。和 etcd 一样：读的 header 是读到的修订号，写的是事务的修订号，
/// 嵌套事务的 header 是空的。
fn response_op(e: &mut Enc, f: u32, r: &OpResp, rev: i64) {
    e.msg(f, |e| match r {
        OpResp::Range(x) => {
            e.msg(1, |e| {
                rev_header(e, 1, x.rev);
                range_body(e, x);
            });
        }
        OpResp::Put { prev } => {
            e.msg(2, |e| {
                rev_header(e, 1, rev);
                if let Some(p) = prev {
                    kv(e, 2, p);
                }
            });
        }
        OpResp::Delete { deleted, prev } => {
            e.msg(3, |e| {
                rev_header(e, 1, rev);
                e.i64(2, *deleted);
                for p in prev {
                    kv(e, 3, p);
                }
            });
        }
        OpResp::Txn {
            succeeded,
            responses,
        } => {
            e.msg(4, |e| {
                e.raw(1, &[]);
                e.bool(2, *succeeded);
                for x in responses {
                    response_op(e, 3, x, rev);
                }
            });
        }
    });
}

pub fn txn_resp(h: &Header, succeeded: bool, responses: &[OpResp]) -> Vec<u8> {
    let mut e = Enc::new();
    header(&mut e, 1, h);
    e.bool(2, succeeded);
    for r in responses {
        response_op(&mut e, 3, r, h.revision);
    }
    e.done()
}

/// 只有 header 的回答（Compaction、LeaseRevoke、Defragment、MoveLeader、Alarm …）
pub fn header_only(h: &Header) -> Vec<u8> {
    let mut e = Enc::new();
    header(&mut e, 1, h);
    e.done()
}

pub fn member(e: &mut Enc, f: u32, m: &Member) {
    e.msg(f, |e| {
        e.u64(1, m.id).str(2, &m.name);
        e.raw(
            3,
            format!("{}://{}", crate::tls::peer_scheme(), m.peer).as_bytes(),
        );
        if !m.client.is_empty() {
            e.raw(
                4,
                format!("{}://{}", crate::tls::client_scheme(), m.client).as_bytes(),
            );
        }
        e.bool(5, m.learner);
    });
}

/// MemberList / MemberRemove / MemberPromote 的回答；MemberAdd 再带上新成员（字段 2，列表是字段 3）
pub fn members_resp(h: &Header, added: Option<&Member>, ms: &[Member]) -> Vec<u8> {
    let mut e = Enc::new();
    header(&mut e, 1, h);
    let list = match added {
        Some(m) => {
            member(&mut e, 2, m);
            3
        }
        None => 2,
    };
    for m in ms {
        member(&mut e, list, m);
    }
    e.done()
}

pub fn event(e: &mut Enc, f: u32, ev: &Event) {
    e.msg(f, |e| {
        e.u64(1, (ev.kind == EventType::Delete) as u64);
        kv(e, 2, &ev.kv);
        if let Some(p) = &ev.prev {
            kv(e, 3, p);
        }
    });
}

#[derive(Default)]
pub struct WatchResp<'a> {
    pub watch_id: i64,
    pub created: bool,
    pub canceled: bool,
    pub compact_revision: i64,
    pub cancel_reason: &'a str,
    pub fragment: bool,
    pub events: &'a [Event],
}

pub fn watch_resp(h: &Header, w: &WatchResp) -> Vec<u8> {
    let mut e = Enc::new();
    header(&mut e, 1, h);
    e.i64(2, w.watch_id)
        .bool(3, w.created)
        .bool(4, w.canceled)
        .i64(5, w.compact_revision)
        .str(6, w.cancel_reason)
        .bool(7, w.fragment);
    for ev in w.events {
        event(&mut e, 11, ev);
    }
    e.done()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn varints_and_negative_numbers() {
        let mut e = Enc::new();
        e.u64(1, 150)
            .i64(2, -1)
            .bool(3, true)
            .u64(4, 0)
            .bytes(5, b"");
        // 150 是 0x96 0x01（protobuf 文档里的例子）；-1 是 10 个字节
        assert_eq!(&e.b[..3], &[0x08, 0x96, 0x01]);
        assert_eq!(e.b.len(), 3 + 1 + 10 + 2);
        let mut d = Dec::new(&e.b);
        let (n, v) = d.next().unwrap().unwrap();
        assert_eq!((n, v.u64()), (1, 150));
        let (n, v) = d.next().unwrap().unwrap();
        assert_eq!((n, v.i64()), (2, -1));
        let (n, v) = d.next().unwrap().unwrap();
        assert_eq!((n, v.bool()), (3, true));
        assert!(d.next().unwrap().is_none());
        assert!(Dec::new(&[0x08]).next().is_err());
        assert!(Dec::new(&[0x0a, 0x05, 1]).next().is_err());
    }

    #[test]
    fn range_request_from_go() {
        // clientv3 的 Get("foo", WithPrefix(), WithLimit(10), WithRev(7), WithKeysOnly(),
        // WithSort(SortByModRevision, SortDescend), WithSerializable())，按 Go 的 proto.Marshal 的字段顺序写的
        let b = [
            0x0a, 0x03, b'f', b'o', b'o', 0x12, 0x03, b'f', b'o', b'p', 0x18, 0x0a, 0x20, 0x07,
            0x28, 0x02, 0x30, 0x03, 0x38, 0x01, 0x40, 0x01,
        ];
        let (r, o) = range_req(&b).unwrap();
        assert_eq!(r.key, b"foo");
        assert_eq!(r.range_end, b"fop");
        assert_eq!((r.limit, r.revision, r.sort_order), (10, 7, 2));
        assert!(r.serializable && r.keys_only && !r.count_only);
        assert_eq!(o.sort_target, 3);
    }

    #[test]
    fn txn_roundtrip_through_request_ops() {
        // compare: mod_revision(a) > 1；success: put a=b、range a；failure: 嵌套事务
        let mut e = Enc::new();
        e.msg(1, |e| {
            e.u64(1, 1).u64(2, 2).bytes(3, b"a").i64(6, 1);
        });
        e.msg(2, |e| {
            e.msg(2, |e| {
                e.bytes(1, b"a").bytes(2, b"b");
            });
        });
        e.msg(2, |e| {
            e.msg(1, |e| {
                e.bytes(1, b"a");
            });
        });
        e.msg(3, |e| {
            e.msg(4, |e| {
                e.msg(2, |e| {
                    e.msg(3, |e| {
                        e.bytes(1, b"x").bool(3, true);
                    });
                });
            });
        });
        let t = txn_req(&e.b).unwrap();
        assert_eq!(t.compare.len(), 1);
        assert_eq!(t.compare[0].target, Target::Mod);
        assert_eq!(t.compare[0].result, Cmp::Greater);
        assert_eq!(t.compare[0].num, 1);
        assert!(matches!(&t.success[0], ReqOp::Put(p) if p.value == b"b"));
        assert!(matches!(&t.success[1], ReqOp::Range(r) if r.key == b"a"));
        let ReqOp::Txn(inner) = &t.failure[0] else {
            panic!()
        };
        assert!(matches!(&inner.success[0], ReqOp::Delete(d) if d.prev_kv));
        // 空的 RequestOp 是错误
        let mut e = Enc::new();
        e.raw(2, &[]);
        assert!(txn_req(&e.b).is_err());
    }

    #[test]
    fn watch_filters_packed_and_unpacked() {
        let mut e = Enc::new();
        e.msg(1, |e| {
            e.bytes(1, b"k").raw(5, &[0, 1]).bool(6, true).i64(3, 5);
        });
        let WatchReq::Create(c) = watch_req(&e.b).unwrap() else {
            panic!()
        };
        assert!(c.no_put && c.no_delete && c.prev_kv);
        assert_eq!(c.start_revision, 5);
        let mut e = Enc::new();
        e.msg(1, |e| {
            e.bytes(1, b"k");
            e.tag(5, 0);
            e.varint(1);
        });
        let WatchReq::Create(c) = watch_req(&e.b).unwrap() else {
            panic!()
        };
        assert!(!c.no_put && c.no_delete);
        let mut e = Enc::new();
        e.msg(2, |e| {
            e.i64(1, 3);
        });
        assert_eq!(watch_req(&e.b).unwrap(), WatchReq::Cancel(3));
        let mut e = Enc::new();
        e.raw(3, &[]);
        assert_eq!(watch_req(&e.b).unwrap(), WatchReq::Progress);
    }

    #[test]
    fn responses_decode_back() {
        let h = Header {
            cluster_id: 1,
            member_id: 2,
            revision: 9,
            raft_term: 3,
        };
        let r = RangeResp {
            kvs: vec![KeyValue {
                key: b"k".to_vec(),
                create_revision: 2,
                mod_revision: 9,
                version: 4,
                value: b"v".to_vec(),
                lease: 0,
            }],
            more: true,
            count: 5,
            rev: 9,
        };
        let b = range_resp(&h, &r);
        let mut fields = Vec::new();
        each(&b, |n, v| {
            fields.push((n, v.bytes().len(), v.u64()));
            Ok(())
        })
        .unwrap();
        assert_eq!(fields.iter().map(|f| f.0).collect::<Vec<_>>(), [1, 2, 3, 4]);
        assert_eq!(fields[3].2, 5);
        let mut hdr = [0i64; 4];
        each(&b, |n, v| {
            if n == 1 {
                hdr = ints::<4>(v.bytes())?;
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(hdr, [1, 2, 9, 3]);
    }
}
