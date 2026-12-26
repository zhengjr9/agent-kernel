//! etcd v3 的 gRPC 接口（`etcdserverpb.KV`、`Watch`、`Lease`、`Cluster`、`Maintenance`，加上
//! `Auth.AuthStatus` / `Authenticate` 和 `grpc.health.v1.Health/Check`），跑在 `h2.rs` 的 HTTP/2 上，
//! 消息用 `pb.rs` 手写的 protobuf。请求处理和 JSON 网关共用 `api.rs`，所以两边的行为一样。
//!
//! - 一元调用：收完请求（END_STREAM）以后处理。本地读（serializable）直接在读线程上答；put、delete、
//!   事务和线性一致读由读线程直接交给事件循环（不等），这条连接的两个完成线程等提交 / ReadIndex 的结果再
//!   回答（[`Fast`]，省掉一次线程切换）；别的（租约、成员、维护）交给这条连接的工作线程池。
//! - 双向流 Watch、LeaseKeepAlive 和服务端流 Snapshot 各自一个线程。
//! - 出错时只发尾部（Trailers-Only）：`grpc-status` 和 `grpc-message`，码和文字和 etcd 一样。
use crate::api::{self, code, Header, RangeOpts};
use crate::h2::{self, Event, Headers, Out, Sink};
use crate::mvcc::{EventType, Op, RangeReq, TxnReq};
use crate::node::{Input, Reply, Shared, WatchMsg, Watcher, WriteResult, REQUEST_TIMEOUT};
use crate::pb::{self, Enc, WatchReq, WatchResp};
use std::cell::Cell;
use std::collections::HashMap;
use std::io::BufReader;
use std::net::TcpStream;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// 一条消息最多多大（和 JSON 网关的请求体上限一样）
const MAX_MSG: usize = 64 << 20;

pub fn serve_conn(s: TcpStream, sh: Arc<Shared>) -> std::io::Result<()> {
    let w = s.try_clone()?;
    let r = BufReader::with_capacity(64 * 1024, s);
    let pool = Rc::new(Pool::new());
    let fast: Rc<Fast> = Rc::new(Fast::new(sh.clone()));
    h2::serve(r, w, move |sid, headers, out| {
        open_stream(&sh, &pool, &fast, sid, headers, out)
    })
}

// ------------------------------------------------------------------ gRPC 的消息和状态

/// gRPC 的长度前缀消息：1 字节压缩标志 + 4 字节长度（大端）+ 内容
pub fn frame_msg(m: &[u8]) -> Vec<u8> {
    let mut b = Vec::with_capacity(5 + m.len());
    b.push(0);
    b.extend_from_slice(&(m.len() as u32).to_be_bytes());
    b.extend_from_slice(m);
    b
}

/// 从一个流的 DATA 里拆出一条条消息
#[derive(Default)]
struct Msgs {
    buf: Vec<u8>,
    at: usize,
}

impl Msgs {
    fn push(&mut self, d: &[u8]) {
        if self.at > 0 && self.at == self.buf.len() {
            self.buf.clear();
            self.at = 0;
        }
        self.buf.extend_from_slice(d);
    }
    fn next(&mut self) -> Option<Result<Vec<u8>, (u32, String)>> {
        let b = &self.buf[self.at..];
        if b.len() < 5 {
            return None;
        }
        let len = u32::from_be_bytes([b[1], b[2], b[3], b[4]]) as usize;
        if b[0] != 0 {
            return Some(Err((
                code::UNIMPLEMENTED,
                "grpc: compressed messages are not supported".into(),
            )));
        }
        if len > MAX_MSG {
            return Some(Err((
                code::RESOURCE_EXHAUSTED,
                format!("grpc: received message larger than max ({len} vs. {MAX_MSG})"),
            )));
        }
        if b.len() < 5 + len {
            return None;
        }
        let m = b[5..5 + len].to_vec();
        self.at += 5 + len;
        if self.at > (1 << 20) {
            self.buf.drain(..self.at);
            self.at = 0;
        }
        Some(Ok(m))
    }
}

/// grpc-message 的百分号编码（可见 ASCII 原样，其余和 `%` 编码）
fn pct(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for b in s.bytes() {
        if (0x20..0x7f).contains(&b) && b != b'%' {
            o.push(b as char);
        } else {
            o.push_str(&format!("%{b:02X}"));
        }
    }
    o
}

fn resp_headers() -> Headers {
    vec![
        (":status", "200".into()),
        ("content-type", "application/grpc".into()),
    ]
}

fn ok_trailers() -> Headers {
    vec![("grpc-status", "0".into())]
}

fn err_trailers(c: u32, msg: &str) -> Headers {
    vec![("grpc-status", c.to_string()), ("grpc-message", pct(msg))]
}

fn send_ok(out: &Out, sid: u32, msg: &[u8]) {
    out.response(sid, resp_headers(), frame_msg(msg), ok_trailers());
}

/// Trailers-Only：一个 HEADERS 帧里带状态，没有消息
fn send_err(out: &Out, sid: u32, c: u32, msg: &str) {
    let mut h = resp_headers();
    h.extend(err_trailers(c, msg));
    out.headers(sid, h, true);
}

type Fail = (u32, String);

fn fail(e: String) -> Fail {
    (api::grpc_code(&e), e)
}

fn bad(e: String) -> Fail {
    (
        code::INTERNAL,
        format!("grpc: error unmarshalling request: {e}"),
    )
}

// ------------------------------------------------------------------ 工作线程池

type Job = Box<dyn FnOnce() + Send>;

/// 一条连接的工作线程：不够时加，闲 60 秒的退出；连接断了（发送端没了）全部退出。
struct Pool {
    tx: Sender<Job>,
    rx: Arc<Mutex<Receiver<Job>>>,
    idle: Arc<AtomicUsize>,
    queued: Arc<AtomicUsize>,
}

impl Pool {
    fn new() -> Pool {
        let (tx, rx) = mpsc::channel();
        Pool {
            tx,
            rx: Arc::new(Mutex::new(rx)),
            idle: Arc::new(AtomicUsize::new(0)),
            queued: Arc::new(AtomicUsize::new(0)),
        }
    }
    fn submit(&self, job: Job) {
        let q = self.queued.fetch_add(1, Ordering::SeqCst) + 1;
        if q > self.idle.load(Ordering::SeqCst) {
            let (rx, idle, queued) = (self.rx.clone(), self.idle.clone(), self.queued.clone());
            let _ = std::thread::Builder::new()
                .name("grpc-worker".into())
                .spawn(move || loop {
                    idle.fetch_add(1, Ordering::SeqCst);
                    let got = rx.lock().unwrap().recv_timeout(Duration::from_secs(60));
                    idle.fetch_sub(1, Ordering::SeqCst);
                    match got {
                        Ok(job) => {
                            queued.fetch_sub(1, Ordering::SeqCst);
                            job();
                        }
                        Err(RecvTimeoutError::Timeout) => {
                            if queued.load(Ordering::SeqCst) == 0 {
                                return;
                            }
                        }
                        Err(RecvTimeoutError::Disconnected) => return,
                    }
                });
        }
        let _ = self.tx.send(job);
    }
}

// ------------------------------------------------------------------ 路由

fn open_stream(
    sh: &Arc<Shared>,
    pool: &Rc<Pool>,
    fast: &Rc<Fast>,
    sid: u32,
    headers: Vec<(String, String)>,
    out: &Out,
) -> Sink {
    let path = headers
        .iter()
        .find(|(n, _)| n == ":path")
        .map(|(_, v)| v.clone())
        .unwrap_or_default();
    let out = out.clone();
    match path.as_str() {
        "/etcdserverpb.Watch/Watch" => stream_thread(sh, sid, out, "watch", watch_stream),
        "/etcdserverpb.Lease/LeaseKeepAlive" => {
            stream_thread(sh, sid, out, "keepalive", keepalive_stream)
        }
        "/etcdserverpb.Maintenance/Snapshot" => {
            stream_thread(sh, sid, out, "snapshot", snapshot_stream)
        }
        _ => {
            // 一元调用：收完一条消息，等 END_STREAM 再处理
            let sh = sh.clone();
            let pool = pool.clone();
            let fast = fast.clone();
            let mut msgs = Msgs::default();
            let mut req: Option<Result<Vec<u8>, Fail>> = None;
            let mut done = false;
            Box::new(move |e| match e {
                Event::Data(d) => {
                    if req.is_none() {
                        msgs.push(d);
                        req = msgs.next();
                    }
                }
                Event::End if !done => {
                    done = true;
                    let m = match req.take() {
                        Some(Ok(m)) => m,
                        Some(Err((c, e))) => return send_err(&out, sid, c, &e),
                        None => {
                            return send_err(
                                &out,
                                sid,
                                code::INTERNAL,
                                "grpc: no request message received",
                            )
                        }
                    };
                    match fast.try_start(&out, sid, &path, &m) {
                        Start::Done(r) => return reply(&out, sid, r),
                        Start::Pending => return,
                        Start::Pool => {}
                    }
                    let (sh, out, path) = (sh.clone(), out.clone(), path.clone());
                    pool.submit(Box::new(move || {
                        reply(&out, sid, unary(&sh, &path, &m));
                    }));
                }
                _ => {}
            })
        }
    }
}

fn reply(out: &Out, sid: u32, r: Result<Vec<u8>, Fail>) {
    match r {
        Ok(m) => send_ok(out, sid, &m),
        Err((c, e)) => send_err(out, sid, c, &e),
    }
}

// ------------------------------------------------------------------ 不经线程池的读写

enum WKind {
    Put,
    Delete,
    Txn,
}

enum RKind {
    Range(RangeReq, RangeOpts),
    Txn(TxnReq),
}

/// 快路的结果：马上有回答、等着完成线程回答、或者不归快路管（交给线程池）
enum Start {
    Done(Result<Vec<u8>, Fail>),
    Pending,
    Pool,
}

struct Pending<K> {
    out: Out,
    sid: u32,
    kind: K,
    at: Instant,
}

type PendMap<K> = Arc<Mutex<HashMap<u64, Pending<K>>>>;

/// 一条连接上的写和线性一致读：读线程把提案 / 读屏障直接交给事件循环（带自己的标签和共用的回答通道），
/// 两个完成线程（写一个、读一个，第一次用时才起）收到结果后编码、回答。
struct Fast {
    sh: Arc<Shared>,
    tag: Cell<u64>,
    w: PendMap<WKind>,
    r: PendMap<RKind>,
    wtx: std::cell::OnceCell<Reply<WriteResult>>,
    rtx: std::cell::OnceCell<Reply<Result<(), String>>>,
}

impl Fast {
    fn new(sh: Arc<Shared>) -> Fast {
        Fast {
            sh,
            tag: Cell::new(0),
            w: Arc::default(),
            r: Arc::default(),
            wtx: Default::default(),
            rtx: Default::default(),
        }
    }

    fn next_tag(&self) -> u64 {
        self.tag.set(self.tag.get() + 1);
        self.tag.get()
    }

    fn try_start(&self, out: &Out, sid: u32, path: &str, m: &[u8]) -> Start {
        let sh = &self.sh;
        match path {
            "/etcdserverpb.KV/Range" => {
                let (r, o) = match pb::range_req(m) {
                    Ok(x) => x,
                    Err(e) => return Start::Done(Err(bad(e))),
                };
                if let Err(e) = api::check_range(&r, &o) {
                    return Start::Done(Err(fail(e)));
                }
                if r.serializable {
                    return Start::Done(
                        api::range_local(sh, &r, &o)
                            .map(|(x, rev)| pb::range_resp(&hdr(sh, rev), &x))
                            .map_err(fail),
                    );
                }
                self.read(out, sid, RKind::Range(r, o))
            }
            "/etcdserverpb.KV/Put" => {
                let op = pb::put_req(m)
                    .map_err(bad)
                    .and_then(|p| api::put_op(p).map_err(fail));
                match op {
                    Ok(op) => self.write(out, sid, WKind::Put, op),
                    Err(e) => Start::Done(Err(e)),
                }
            }
            "/etcdserverpb.KV/DeleteRange" => {
                let op = pb::delete_req(m)
                    .map_err(bad)
                    .and_then(|d| api::delete_op(d).map_err(fail));
                match op {
                    Ok(op) => self.write(out, sid, WKind::Delete, op),
                    Err(e) => Start::Done(Err(e)),
                }
            }
            "/etcdserverpb.KV/Txn" => {
                let t = match pb::txn_req(m) {
                    Ok(t) => t,
                    Err(e) if e.starts_with("etcdserver:") => return Start::Done(Err(fail(e))),
                    Err(e) => return Start::Done(Err(bad(e))),
                };
                if let Err(e) = api::check_txn(&t) {
                    return Start::Done(Err(fail(e)));
                }
                if api::txn_read_only(&t) {
                    self.read(out, sid, RKind::Txn(t))
                } else {
                    self.write(out, sid, WKind::Txn, Op::Txn(t))
                }
            }
            _ => Start::Pool,
        }
    }

    fn write(&self, out: &Out, sid: u32, kind: WKind, op: Op) -> Start {
        let tx = self.wtx.get_or_init(|| {
            let (tx, rx) = mpsc::channel::<(u64, WriteResult)>();
            let (sh, pend) = (self.sh.clone(), self.w.clone());
            spawn_completer("grpc-writes", rx, pend, move |p: Pending<WKind>, res| {
                let r = res.map_err(fail).and_then(|(a, rev)| {
                    let h = hdr(&sh, rev);
                    Ok(match p.kind {
                        WKind::Put => pb::put_resp(&h, api::put_result(a).as_ref()),
                        WKind::Delete => {
                            let (n, prev) = api::delete_result(a);
                            pb::delete_resp(&h, n, &prev)
                        }
                        WKind::Txn => {
                            let (ok, rs) = api::txn_result(a).map_err(fail)?;
                            pb::txn_resp(&h, ok, &rs)
                        }
                    })
                });
                reply(&p.out, p.sid, r);
            });
            tx
        });
        let tag = self.next_tag();
        self.w.lock().unwrap().insert(
            tag,
            Pending {
                out: out.clone(),
                sid,
                kind,
                at: Instant::now(),
            },
        );
        let sent = self.sh.input.send(Input::Propose {
            op,
            tx: tx.clone(),
            tag,
        });
        if sent.is_err() {
            self.w.lock().unwrap().remove(&tag);
            return Start::Done(Err(fail("etcdserver: server stopped".into())));
        }
        Start::Pending
    }

    fn read(&self, out: &Out, sid: u32, kind: RKind) -> Start {
        let tx = self.rtx.get_or_init(|| {
            let (tx, rx) = mpsc::channel::<(u64, Result<(), String>)>();
            let (sh, pend) = (self.sh.clone(), self.r.clone());
            spawn_completer("grpc-reads", rx, pend, move |p: Pending<RKind>, res| {
                let r = res.and_then(|()| match &p.kind {
                    RKind::Range(r, o) => api::range_local(&sh, r, o)
                        .map(|(x, rev)| pb::range_resp(&hdr(&sh, rev), &x)),
                    RKind::Txn(t) => api::read_txn_local(&sh, t)
                        .map(|(ok, rs, rev)| pb::txn_resp(&hdr(&sh, rev), ok, &rs)),
                });
                reply(&p.out, p.sid, r.map_err(fail));
            });
            tx
        });
        let tag = self.next_tag();
        self.r.lock().unwrap().insert(
            tag,
            Pending {
                out: out.clone(),
                sid,
                kind,
                at: Instant::now(),
            },
        );
        if self
            .sh
            .input
            .send(Input::Read {
                tx: tx.clone(),
                tag,
            })
            .is_err()
        {
            self.r.lock().unwrap().remove(&tag);
            return Start::Done(Err(fail("etcdserver: server stopped".into())));
        }
        Start::Pending
    }
}

/// 完成线程：收 `(标签, 结果)`，找到等着的请求交给 `done`；等太久的（事件循环没回答，比如没有主副本时的
/// 读）按超时回答。所有发送端都没了（连接断了、事件循环也答完了）时退出。
fn spawn_completer<K: Send + 'static, T: Send + 'static>(
    name: &str,
    rx: Receiver<(u64, Result<T, String>)>,
    pend: PendMap<K>,
    done: impl Fn(Pending<K>, Result<T, String>) + Send + 'static,
) {
    let _ = std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            let limit = REQUEST_TIMEOUT + Duration::from_secs(1);
            let mut next_check = Instant::now() + Duration::from_secs(1);
            loop {
                let wait = next_check.saturating_duration_since(Instant::now());
                match rx.recv_timeout(wait) {
                    Ok((tag, res)) => {
                        let p = pend.lock().unwrap().remove(&tag);
                        if let Some(p) = p {
                            done(p, res);
                        }
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => return,
                }
                if Instant::now() >= next_check {
                    let now = Instant::now();
                    let old: Vec<Pending<K>> = {
                        let mut m = pend.lock().unwrap();
                        let tags: Vec<u64> = m
                            .iter()
                            .filter(|(_, p)| now.duration_since(p.at) > limit)
                            .map(|(t, _)| *t)
                            .collect();
                        tags.iter().filter_map(|t| m.remove(t)).collect()
                    };
                    for p in old {
                        done(p, Err("etcdserver: request timed out".into()));
                    }
                    next_check = now + Duration::from_secs(1);
                }
            }
        });
}

/// 流式调用里送给处理线程的东西
enum In {
    Req(Vec<u8>),
    Bad(Fail),
    /// 对方发完了
    End,
    /// 对方中止了、或者连接断了
    Reset,
    /// 某个 watch 的事件（按状态机里 watch 的编号）
    Events(i64, WatchMsg),
}

type StreamFn = fn(Arc<Shared>, u32, Out, Receiver<In>, Sender<In>);

fn stream_thread(sh: &Arc<Shared>, sid: u32, out: Out, name: &str, f: StreamFn) -> Sink {
    let (tx, rx) = mpsc::channel();
    let (sh2, out2, tx2) = (sh.clone(), out.clone(), tx.clone());
    if std::thread::Builder::new()
        .name(format!("grpc-{name}"))
        .spawn(move || f(sh2, sid, out2, rx, tx2))
        .is_err()
    {
        send_err(&out, sid, code::UNAVAILABLE, "akv: cannot start a thread");
    }
    let mut msgs = Msgs::default();
    Box::new(move |e| match e {
        Event::Data(d) => {
            msgs.push(d);
            while let Some(m) = msgs.next() {
                let _ = tx.send(match m {
                    Ok(m) => In::Req(m),
                    Err(e) => In::Bad(e),
                });
            }
        }
        Event::End => {
            let _ = tx.send(In::End);
        }
        Event::Reset => {
            let _ = tx.send(In::Reset);
        }
    })
}

// ------------------------------------------------------------------ 一元调用

fn hdr(sh: &Shared, rev: i64) -> Header {
    api::header(sh, rev)
}

fn cur_rev(sh: &Shared) -> i64 {
    sh.mvcc.read().unwrap().rev
}

fn unary(sh: &Shared, path: &str, b: &[u8]) -> Result<Vec<u8>, Fail> {
    let (svc, method) = path
        .trim_start_matches('/')
        .split_once('/')
        .unwrap_or(("", ""));
    match (svc, method) {
        ("etcdserverpb.KV", "Range") => {
            let (r, o) = pb::range_req(b).map_err(bad)?;
            let (out, rev) = api::range(sh, &r, &o).map_err(fail)?;
            Ok(pb::range_resp(&hdr(sh, rev), &out))
        }
        ("etcdserverpb.KV", "Put") => {
            let p = pb::put_req(b).map_err(bad)?;
            let (prev, rev) = api::put(sh, p).map_err(fail)?;
            Ok(pb::put_resp(&hdr(sh, rev), prev.as_ref()))
        }
        ("etcdserverpb.KV", "DeleteRange") => {
            let d = pb::delete_req(b).map_err(bad)?;
            let (n, prev, rev) = api::delete(sh, d).map_err(fail)?;
            Ok(pb::delete_resp(&hdr(sh, rev), n, &prev))
        }
        ("etcdserverpb.KV", "Txn") => {
            let t = pb::txn_req(b).map_err(|e| {
                if e.starts_with("etcdserver:") {
                    fail(e)
                } else {
                    bad(e)
                }
            })?;
            let (ok, rs, rev) = api::txn(sh, t).map_err(fail)?;
            Ok(pb::txn_resp(&hdr(sh, rev), ok, &rs))
        }
        ("etcdserverpb.KV", "Compact") => {
            let [rev, _physical] = pb::ints::<2>(b).map_err(bad)?;
            let cur = api::compact(sh, rev).map_err(fail)?;
            Ok(pb::header_only(&hdr(sh, cur)))
        }
        ("etcdserverpb.Lease", "LeaseGrant") => {
            let [ttl, id] = pb::ints::<2>(b).map_err(bad)?;
            let (id, ttl, rev) = api::lease_grant(sh, ttl, id).map_err(fail)?;
            let mut e = Enc::new();
            pb::header(&mut e, 1, &hdr(sh, rev));
            e.i64(2, id).i64(3, ttl);
            Ok(e.done())
        }
        ("etcdserverpb.Lease", "LeaseRevoke") => {
            let [id] = pb::ints::<1>(b).map_err(bad)?;
            let rev = api::lease_revoke(sh, id).map_err(fail)?;
            Ok(pb::header_only(&hdr(sh, rev)))
        }
        ("etcdserverpb.Lease", "LeaseTimeToLive") => {
            let [id, keys] = pb::ints::<2>(b).map_err(bad)?;
            let (info, rev) = api::lease_ttl(sh, id, keys != 0);
            let mut e = Enc::new();
            pb::header(&mut e, 1, &hdr(sh, rev));
            e.i64(2, id);
            match info {
                None => {
                    e.i64(3, -1);
                }
                Some(l) => {
                    e.i64(3, l.ttl).i64(4, l.granted);
                    for k in &l.keys {
                        e.raw(5, k);
                    }
                }
            }
            Ok(e.done())
        }
        ("etcdserverpb.Lease", "LeaseLeases") => {
            let (ids, rev) = api::lease_list(sh);
            let mut e = Enc::new();
            pb::header(&mut e, 1, &hdr(sh, rev));
            for id in ids {
                e.msg(2, |e| {
                    e.i64(1, id);
                });
            }
            Ok(e.done())
        }
        // 和 etcd 一样，Cluster 的回答的 header 不带修订号
        ("etcdserverpb.Cluster", "MemberList") => {
            let [lin] = pb::ints::<1>(b).map_err(bad)?;
            let ms = api::member_list(sh, lin != 0).map_err(fail)?;
            Ok(pb::members_resp(&hdr(sh, 0), None, &ms))
        }
        ("etcdserverpb.Cluster", "MemberAdd") => {
            let (peers, learner) = pb::member_add_req(b).map_err(bad)?;
            let (m, ms, _) = api::member_add(sh, &peers, learner).map_err(fail)?;
            Ok(pb::members_resp(&hdr(sh, 0), Some(&m), &ms))
        }
        ("etcdserverpb.Cluster", "MemberRemove") => {
            let [id] = pb::ints::<1>(b).map_err(bad)?;
            let (ms, _) = api::member_remove(sh, id as u64).map_err(fail)?;
            Ok(pb::members_resp(&hdr(sh, 0), None, &ms))
        }
        ("etcdserverpb.Cluster", "MemberPromote") => {
            let [id] = pb::ints::<1>(b).map_err(bad)?;
            let (ms, _) = api::member_promote(sh, id as u64).map_err(fail)?;
            Ok(pb::members_resp(&hdr(sh, 0), None, &ms))
        }
        ("etcdserverpb.Maintenance", "Status") => {
            let st = api::status(sh);
            let mut e = Enc::new();
            pb::header(&mut e, 1, &hdr(sh, st.rev));
            e.str(2, api::VERSION)
                .i64(3, st.db_size)
                .u64(4, st.leader)
                .u64(5, st.raft_index)
                .u64(6, st.raft_term)
                .u64(7, st.applied);
            if st.leader == 0 {
                e.str(8, "etcdserver: no leader");
            }
            e.i64(9, st.db_size)
                .bool(10, st.learner)
                .str(11, api::STORAGE_VERSION)
                .i64(12, 2 << 30);
            e.raw(13, &[]);
            Ok(e.done())
        }
        ("etcdserverpb.Maintenance", "MoveLeader") => {
            let [to] = pb::ints::<1>(b).map_err(bad)?;
            let rev = api::move_leader(sh, to as u64).map_err(fail)?;
            Ok(pb::header_only(&hdr(sh, rev)))
        }
        // 没有告警（没有存储配额，也不做数据校验）：GET 回空的列表，ACTIVATE / DEACTIVATE 什么都不做
        ("etcdserverpb.Maintenance", "Alarm") | ("etcdserverpb.Maintenance", "Defragment") => {
            Ok(pb::header_only(&hdr(sh, cur_rev(sh))))
        }
        ("etcdserverpb.Maintenance", "HashKV") => {
            let [rev] = pb::ints::<1>(b).map_err(bad)?;
            let (h, at, compact, cur) = hash_kv(sh, rev).map_err(fail)?;
            let mut e = Enc::new();
            pb::header(&mut e, 1, &hdr(sh, cur));
            e.u64(2, h as u64).i64(3, compact).i64(4, at);
            Ok(e.done())
        }
        ("etcdserverpb.Maintenance", "Hash") => {
            let (h, _, _, cur) = hash_kv(sh, 0).map_err(fail)?;
            let mut e = Enc::new();
            pb::header(&mut e, 1, &hdr(sh, cur));
            e.u64(2, h as u64);
            Ok(e.done())
        }
        ("etcdserverpb.Auth", "AuthStatus") => {
            // 没有认证：enabled 是 false，authRevision 和新的 etcd 一样是 1
            let mut e = Enc::new();
            pb::header(&mut e, 1, &hdr(sh, cur_rev(sh)));
            e.u64(3, 1);
            Ok(e.done())
        }
        ("etcdserverpb.Auth", "Authenticate") => Err((
            code::FAILED_PRECONDITION,
            "etcdserver: authentication is not enabled".into(),
        )),
        // grpc.health.v1：SERVING（有主副本时）
        ("grpc.health.v1.Health", "Check") => {
            let mut e = Enc::new();
            e.u64(1, if sh.status().leader != 0 { 1 } else { 2 });
            Ok(e.done())
        }
        ("etcdserverpb.Cluster", m)
        | ("etcdserverpb.Maintenance", m)
        | ("etcdserverpb.Auth", m)
            if !m.is_empty() =>
        {
            Err((
                code::UNIMPLEMENTED,
                format!("akv: {svc}/{m} is not supported"),
            ))
        }
        ("etcdserverpb.KV" | "etcdserverpb.Lease" | "etcdserverpb.Watch", m) => Err((
            code::UNIMPLEMENTED,
            format!("unknown method {m} for service {svc}"),
        )),
        _ => Err((code::UNIMPLEMENTED, format!("unknown service {svc}"))),
    }
}

/// 某个修订号时所有键值的 CRC-32（akv 自己的算法，和 etcd 的不一样，但各副本之间可以比）。
/// 返回 (哈希, 修订号, 压缩到的修订号, 当前修订号)。
fn hash_kv(sh: &Shared, rev: i64) -> Result<(u32, i64, i64, i64), String> {
    let m = sh.mvcc.read().unwrap();
    let at = if rev <= 0 { m.rev } else { rev };
    let r = m
        .range(&RangeReq {
            key: vec![0],
            range_end: vec![0],
            revision: at,
            ..Default::default()
        })
        .map_err(|e| e.to_string())?;
    let mut c = Crc32::new();
    for kv in &r.kvs {
        for n in [
            kv.key.len() as i64,
            kv.create_revision,
            kv.mod_revision,
            kv.version,
            kv.lease,
            kv.value.len() as i64,
        ] {
            c.update(&n.to_le_bytes());
        }
        c.update(&kv.key);
        c.update(&kv.value);
    }
    Ok((c.finish(), at, m.compact_rev, m.rev))
}

// ------------------------------------------------------------------ Watch

struct WatchState {
    /// 状态机里的 watch 编号（这个流里的编号是 map 的键）
    hub: i64,
    progress: bool,
    /// 上一次进度通知以后没送过事件
    quiet: bool,
}

/// 进度通知的间隔（etcd 默认 10 分钟；AKV_WATCH_PROGRESS_NOTIFY_INTERVAL_MS 可以改，测试用）
fn progress_interval() -> Duration {
    std::env::var("AKV_WATCH_PROGRESS_NOTIFY_INTERVAL_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .map(Duration::from_millis)
        .unwrap_or(Duration::from_secs(600))
}

fn send_msg(out: &Out, sid: u32, m: &[u8]) -> bool {
    out.data(sid, frame_msg(m), false)
}

fn unregister(sh: &Shared, hub: i64) {
    let mut h = sh.watch.lock().unwrap();
    let before = h.list.len();
    h.list.retain(|w| w.id != hub);
    if h.list.len() < before {
        sh.watchers.fetch_sub(1, Ordering::SeqCst);
    }
}

fn watch_stream(sh: Arc<Shared>, sid: u32, out: Out, rx: Receiver<In>, tx: Sender<In>) {
    out.headers(sid, resp_headers(), false);
    let mut ws: HashMap<i64, WatchState> = HashMap::new();
    let mut by_hub: HashMap<i64, i64> = HashMap::new();
    let mut next_id = 0i64;
    let every = progress_interval();
    let mut tick = Instant::now() + every;
    let end = loop {
        let wait = tick.saturating_duration_since(Instant::now());
        let m = match rx.recv_timeout(wait) {
            Ok(m) => m,
            Err(RecvTimeoutError::Timeout) => {
                // 进度通知：给要了的、这段时间没事件的 watch 送一个空的回答（带当前修订号）
                let rev = cur_rev(&sh);
                for (id, w) in ws.iter_mut() {
                    if w.progress && w.quiet {
                        let r = WatchResp {
                            watch_id: *id,
                            ..Default::default()
                        };
                        send_msg(&out, sid, &pb::watch_resp(&hdr(&sh, rev), &r));
                    }
                    w.quiet = true;
                }
                tick = Instant::now() + every;
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => break false,
        };
        match m {
            In::End => break true,
            In::Reset => break false,
            In::Bad((c, e)) => {
                out.headers(sid, err_trailers(c, &e), true);
                break false;
            }
            In::Events(hub, msg) => {
                let Some(id) = by_hub.get(&hub) else { continue };
                if let Some(w) = ws.get_mut(id) {
                    w.quiet = false;
                }
                let r = WatchResp {
                    watch_id: *id,
                    events: &msg.events,
                    ..Default::default()
                };
                if !send_msg(&out, sid, &pb::watch_resp(&hdr(&sh, msg.rev), &r)) {
                    break false;
                }
            }
            In::Req(b) => match pb::watch_req(&b) {
                Err(e) => {
                    let (c, e) = bad(e);
                    out.headers(sid, err_trailers(c, &e), true);
                    break false;
                }
                Ok(WatchReq::Create(mut c)) => {
                    if c.key.is_empty() {
                        c.key = vec![0];
                    }
                    let id = if c.watch_id != 0 {
                        c.watch_id
                    } else {
                        while ws.contains_key(&next_id) {
                            next_id += 1;
                        }
                        next_id += 1;
                        next_id - 1
                    };
                    if ws.contains_key(&id) {
                        let r = WatchResp {
                            watch_id: -1,
                            created: true,
                            canceled: true,
                            cancel_reason: "mvcc: duplicate watch ID provided on the WatchStream",
                            ..Default::default()
                        };
                        send_msg(&out, sid, &pb::watch_resp(&hdr(&sh, cur_rev(&sh)), &r));
                        continue;
                    }
                    if let Some(hub) = create_watch(&sh, sid, &out, &tx, id, &c) {
                        ws.insert(
                            id,
                            WatchState {
                                hub,
                                progress: c.progress_notify,
                                quiet: true,
                            },
                        );
                        by_hub.insert(hub, id);
                    }
                }
                Ok(WatchReq::Cancel(id)) => {
                    if let Some(w) = ws.remove(&id) {
                        by_hub.remove(&w.hub);
                        unregister(&sh, w.hub);
                        let r = WatchResp {
                            watch_id: id,
                            canceled: true,
                            ..Default::default()
                        };
                        send_msg(&out, sid, &pb::watch_resp(&hdr(&sh, cur_rev(&sh)), &r));
                    }
                }
                Ok(WatchReq::Progress) => {
                    // 和 etcd 3.6 一样：watch_id 是 -1（对这个流上的所有 watch）
                    let r = WatchResp {
                        watch_id: -1,
                        ..Default::default()
                    };
                    send_msg(&out, sid, &pb::watch_resp(&hdr(&sh, cur_rev(&sh)), &r));
                }
                Ok(WatchReq::Other) => {}
            },
        }
    };
    for w in ws.values() {
        unregister(&sh, w.hub);
    }
    if end {
        out.headers(sid, ok_trailers(), true);
    }
}

/// 建一个 watch：在同一个修订号上取历史和登记（拿着状态机的读锁），送 created 和历史。
/// 起点已经被压缩掉时送 created 和一条带 compact_revision 的 canceled（和 etcd 一样），返回 None。
fn create_watch(
    sh: &Arc<Shared>,
    sid: u32,
    out: &Out,
    tx: &Sender<In>,
    id: i64,
    c: &pb::WatchCreate,
) -> Option<i64> {
    let m = sh.mvcc.read().unwrap();
    let cur = m.rev;
    let start = c.start_revision;
    let history = if start > 0 && start <= cur {
        match m.history(&c.key, &c.range_end, start, c.prev_kv) {
            Ok(h) => Some(h),
            Err(_) => {
                let compact = m.compact_rev;
                drop(m);
                let r = WatchResp {
                    watch_id: id,
                    created: true,
                    ..Default::default()
                };
                send_msg(out, sid, &pb::watch_resp(&hdr(sh, cur), &r));
                let r = WatchResp {
                    watch_id: id,
                    canceled: true,
                    compact_revision: compact,
                    ..Default::default()
                };
                send_msg(out, sid, &pb::watch_resp(&hdr(sh, 0), &r));
                return None;
            }
        }
    } else {
        None
    };
    let (wtx, wrx) = mpsc::channel::<WatchMsg>();
    let hub = {
        let mut h = sh.watch.lock().unwrap();
        sh.watchers.fetch_add(1, Ordering::SeqCst);
        h.next_id += 1;
        let hub = h.next_id - 1;
        h.list.push(Watcher {
            id: hub,
            key: c.key.clone(),
            end: c.range_end.clone(),
            prev_kv: c.prev_kv,
            no_put: c.no_put,
            no_delete: c.no_delete,
            from: (cur + 1).max(start),
            tx: wtx,
        });
        hub
    };
    drop(m);
    // 状态机送来的事件转进这个流的通道（watch 取消时状态机那头的发送端没了，这个线程就退出）
    let tx = tx.clone();
    let _ = std::thread::Builder::new()
        .name("grpc-watch-fwd".into())
        .spawn(move || {
            for msg in wrx {
                if tx.send(In::Events(hub, msg)).is_err() {
                    return;
                }
            }
        });
    let r = WatchResp {
        watch_id: id,
        created: true,
        ..Default::default()
    };
    send_msg(out, sid, &pb::watch_resp(&hdr(sh, cur), &r));
    if let Some(h) = history {
        // 和 etcd 一样，历史合成几批送（header 是当前修订号），每批最多 1000 个事件，同一个修订号的不拆开
        let evs: Vec<(i64, crate::mvcc::Event)> = h
            .into_iter()
            .filter(|(_, _, e)| match e.kind {
                EventType::Put => !c.no_put,
                EventType::Delete => !c.no_delete,
            })
            .map(|(r, _, e)| (r, e))
            .collect();
        let mut i = 0;
        while i < evs.len() {
            let mut j = (i + 1000).min(evs.len());
            while j < evs.len() && evs[j].0 == evs[j - 1].0 {
                j += 1;
            }
            let batch: Vec<crate::mvcc::Event> = evs[i..j].iter().map(|(_, e)| e.clone()).collect();
            let r = WatchResp {
                watch_id: id,
                events: &batch,
                ..Default::default()
            };
            send_msg(out, sid, &pb::watch_resp(&hdr(sh, cur), &r));
            i = j;
        }
    }
    Some(hub)
}

// ------------------------------------------------------------------ LeaseKeepAlive

fn keepalive_stream(sh: Arc<Shared>, sid: u32, out: Out, rx: Receiver<In>, _tx: Sender<In>) {
    out.headers(sid, resp_headers(), false);
    while let Ok(m) = rx.recv() {
        match m {
            In::Req(b) => {
                let id = match pb::ints::<1>(&b) {
                    Ok([id]) => id,
                    Err(e) => {
                        let (c, e) = bad(e);
                        out.headers(sid, err_trailers(c, &e), true);
                        return;
                    }
                };
                // 和 etcd 一样：header 是续期之前的；租约不存在时 TTL 是 0（不报错）
                let h = hdr(&sh, cur_rev(&sh));
                let ttl = match api::lease_keepalive(&sh, id) {
                    Ok((ttl, _)) => ttl,
                    Err(e) if e == "etcdserver: requested lease not found" => 0,
                    Err(e) => {
                        let (c, e) = fail(e);
                        out.headers(sid, err_trailers(c, &e), true);
                        return;
                    }
                };
                let mut e = Enc::new();
                pb::header(&mut e, 1, &h);
                e.i64(2, id).i64(3, ttl);
                if !send_msg(&out, sid, &e.done()) {
                    return;
                }
            }
            In::Bad((c, e)) => {
                out.headers(sid, err_trailers(c, &e), true);
                return;
            }
            In::End => {
                out.headers(sid, ok_trailers(), true);
                return;
            }
            In::Reset => return,
            In::Events(..) => {}
        }
    }
}

// ------------------------------------------------------------------ Snapshot

/// 快照：akv 自己的状态机格式（不是 boltdb 文件，etcdutl 不能用它恢复），按 etcd 的样子补到 512 字节的
/// 整数倍、最后加 32 字节的 SHA-256，所以 `etcdctl snapshot save` 能存下来。
/// 文件 = `AKVSNAP1` + 长度（8 字节小端）+ 状态机快照 + 补的 0 + SHA-256（前面所有字节的）。
pub fn snapshot_file(state: &[u8]) -> Vec<u8> {
    let mut b = Vec::with_capacity(state.len() + 600);
    b.extend_from_slice(b"AKVSNAP1");
    b.extend_from_slice(&(state.len() as u64).to_le_bytes());
    b.extend_from_slice(state);
    while b.len() % 512 != 0 {
        b.push(0);
    }
    let sum = sha256(&b);
    b.extend_from_slice(&sum);
    b
}

fn snapshot_stream(sh: Arc<Shared>, sid: u32, out: Out, rx: Receiver<In>, _tx: Sender<In>) {
    // 请求是空的：等它发完
    loop {
        match rx.recv() {
            Ok(In::End) => break,
            Ok(In::Req(_)) | Ok(In::Events(..)) => {}
            Ok(In::Bad((c, e))) => return send_err(&out, sid, c, &e),
            Ok(In::Reset) | Err(_) => return,
        }
    }
    let (state, rev) = {
        let m = sh.mvcc.read().unwrap();
        (m.snapshot(), m.rev)
    };
    let file = snapshot_file(&state);
    drop(state);
    out.headers(sid, resp_headers(), false);
    let h = hdr(&sh, rev);
    let mut sent = 0;
    for chunk in file.chunks(32 * 1024) {
        sent += chunk.len();
        let mut e = Enc::new();
        pb::header(&mut e, 1, &h);
        e.u64(2, (file.len() - sent) as u64)
            .bytes(3, chunk)
            .str(4, api::STORAGE_VERSION);
        if !send_msg(&out, sid, &e.done()) {
            return;
        }
    }
    out.headers(sid, ok_trailers(), true);
}

// ------------------------------------------------------------------ 校验和

struct Crc32(u32);

impl Crc32 {
    fn new() -> Crc32 {
        Crc32(0xffff_ffff)
    }
    fn update(&mut self, b: &[u8]) {
        for &x in b {
            let mut c = (self.0 ^ x as u32) & 0xff;
            for _ in 0..8 {
                c = if c & 1 != 0 {
                    0xedb8_8320 ^ (c >> 1)
                } else {
                    c >> 1
                };
            }
            self.0 = (self.0 >> 8) ^ c;
        }
    }
    fn finish(&self) -> u32 {
        !self.0
    }
}

/// SHA-256（FIPS 180-4）
pub fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let mut msg = data.to_vec();
    let bits = (data.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bits.to_be_bytes());
    for block in msg.chunks(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes(block[i * 4..i * 4 + 4].try_into().unwrap());
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let mut v = h;
        for i in 0..64 {
            let s1 = v[4].rotate_right(6) ^ v[4].rotate_right(11) ^ v[4].rotate_right(25);
            let ch = (v[4] & v[5]) ^ (!v[4] & v[6]);
            let t1 = v[7]
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = v[0].rotate_right(2) ^ v[0].rotate_right(13) ^ v[0].rotate_right(22);
            let maj = (v[0] & v[1]) ^ (v[0] & v[2]) ^ (v[1] & v[2]);
            let t2 = s0.wrapping_add(maj);
            v = [
                t1.wrapping_add(t2),
                v[0],
                v[1],
                v[2],
                v[3].wrapping_add(t1),
                v[4],
                v[5],
                v[6],
            ];
        }
        for i in 0..8 {
            h[i] = h[i].wrapping_add(v[i]);
        }
    }
    let mut out = [0u8; 32];
    for i in 0..8 {
        out[i * 4..i * 4 + 4].copy_from_slice(&h[i].to_be_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    #[test]
    fn sha256_and_crc32_known_answers() {
        assert_eq!(
            hex(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            hex(&sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        let long = vec![b'a'; 1000];
        assert_eq!(
            hex(&sha256(&long)),
            "41edece42d63e8d9bf515a9ba6932e1c20cbc9f5a5d134645adb5db1b9737ea3"
        );
        let mut c = Crc32::new();
        c.update(b"123456789");
        assert_eq!(c.finish(), 0xcbf4_3926);
    }

    #[test]
    fn snapshot_file_has_etcd_checksum_layout() {
        let f = snapshot_file(b"state");
        // etcdctl 只认 (大小 % 512) == 32 的快照
        assert_eq!(f.len() % 512, 32);
        assert_eq!(&f[..8], b"AKVSNAP1");
        assert_eq!(&f[f.len() - 32..], &sha256(&f[..f.len() - 32]));
    }

    #[test]
    fn grpc_messages_split_across_frames() {
        let mut m = Msgs::default();
        let a = frame_msg(b"hello");
        let b = frame_msg(b"");
        let mut all = a.clone();
        all.extend_from_slice(&b);
        m.push(&all[..3]);
        assert!(m.next().is_none());
        m.push(&all[3..]);
        assert_eq!(m.next().unwrap().unwrap(), b"hello");
        assert_eq!(m.next().unwrap().unwrap(), b"");
        assert!(m.next().is_none());
        m.push(&[1, 0, 0, 0, 0]);
        assert_eq!(m.next().unwrap().unwrap_err().0, code::UNIMPLEMENTED);
        assert_eq!(pct("a b%\n"), "a b%25%0A");
    }
}
