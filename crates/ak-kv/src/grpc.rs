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
use crate::tls::Sock;
use std::cell::Cell;
use std::collections::HashMap;
use std::io::BufReader;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// 一条消息最多多大（和 JSON 网关的请求体上限一样）
const MAX_MSG: usize = 64 << 20;

pub fn serve_conn(r: BufReader<Sock>, w: Sock, sh: Arc<Shared>) -> std::io::Result<()> {
    // 客户端证书的 CN（开了认证、请求没带令牌时当用户名）
    let cn = w.peer_cn();
    let pool = Rc::new(Pool::new());
    let fast: Rc<Fast> = Rc::new(Fast::new(sh.clone()));
    h2::serve(r, w, move |sid, headers, out| {
        open_stream(&sh, &pool, &fast, sid, headers, out, &cn)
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
    /// 请求头里的 grpc-encoding（空是 identity）：压缩标志是 1 的消息按它解压
    encoding: String,
}

/// 请求头里的 grpc-encoding
fn encoding_of(headers: &[(String, String)]) -> String {
    headers
        .iter()
        .find(|(n, _)| n == "grpc-encoding")
        .map(|(_, v)| v.trim().to_string())
        .filter(|v| v != "identity")
        .unwrap_or_default()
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
        if b[0] != 0 && self.encoding != "gzip" {
            // grpc-go 的文字
            return Some(Err((
                code::UNIMPLEMENTED,
                if self.encoding.is_empty() {
                    "grpc: compressed flag set with identity or empty encoding".into()
                } else {
                    format!(
                        "grpc: Decompressor is not installed for grpc-encoding \"{}\"",
                        self.encoding
                    )
                },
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
        let compressed = b[0] != 0;
        let m = b[5..5 + len].to_vec();
        self.at += 5 + len;
        let m = if compressed {
            match crate::gzip::gunzip(&m, MAX_MSG) {
                Ok(m) => m,
                Err(e) => {
                    return Some(Err((
                        code::INTERNAL,
                        format!("grpc: failed to decompress the received message: {e}"),
                    )))
                }
            }
        } else {
            m
        };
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
        ("grpc-accept-encoding", "gzip".into()),
    ]
}

fn ok_trailers() -> Headers {
    vec![("grpc-status", "0".into())]
}

fn err_trailers(c: u32, msg: &str) -> Headers {
    vec![("grpc-status", c.to_string()), ("grpc-message", pct(msg))]
}

fn send_ok(out: &Out, sid: u32, gz: bool, msg: &[u8]) {
    if gz {
        // 请求是 gzip 压缩的：回答也用 gzip（grpc-go 的服务端也这样）
        let mut h = resp_headers();
        h.push(("grpc-encoding", "gzip".into()));
        let z = crate::gzip::gzip(msg);
        let mut b = Vec::with_capacity(5 + z.len());
        b.push(1);
        b.extend_from_slice(&(z.len() as u32).to_be_bytes());
        b.extend_from_slice(&z);
        out.response(sid, h, b, ok_trailers());
    } else {
        out.response(sid, resp_headers(), frame_msg(msg), ok_trailers());
    }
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
    cn: &Option<String>,
) -> Sink {
    let ctx = api::AuthCtx {
        token: headers
            .iter()
            .find(|(n, _)| n == "token")
            .map(|(_, v)| v.clone())
            .unwrap_or_default(),
        cn: cn.clone(),
    };
    let path = headers
        .iter()
        .find(|(n, _)| n == ":path")
        .map(|(_, v)| v.clone())
        .unwrap_or_default();
    let out = out.clone();
    let grpc = headers
        .iter()
        .any(|(n, v)| n == "content-type" && v.starts_with("application/grpc"));
    if !grpc {
        let mut ctx = ctx;
        ctx.token = headers
            .iter()
            .find(|(n, _)| n == "authorization")
            .map(|(_, v)| v.clone())
            .unwrap_or_default();
        return gateway_stream(sh, pool, sid, &headers, out, ctx);
    }
    match path.as_str() {
        "/etcdserverpb.Watch/Watch" => stream_thread(
            sh,
            sid,
            out,
            encoding_of(&headers),
            "watch",
            watch_stream,
            ctx,
        ),
        "/etcdserverpb.Lease/LeaseKeepAlive" => stream_thread(
            sh,
            sid,
            out,
            encoding_of(&headers),
            "keepalive",
            keepalive_stream,
            ctx,
        ),
        "/etcdserverpb.Maintenance/Snapshot" => stream_thread(
            sh,
            sid,
            out,
            encoding_of(&headers),
            "snapshot",
            snapshot_stream,
            ctx,
        ),
        _ => {
            // 一元调用：收完一条消息，等 END_STREAM 再处理
            let sh = sh.clone();
            let pool = pool.clone();
            let fast = fast.clone();
            let enc = encoding_of(&headers);
            let gz = enc == "gzip";
            let mut msgs = Msgs {
                encoding: enc,
                ..Default::default()
            };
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
                    if let Err(e) = check_rpc(&sh, &ctx, &path, &m) {
                        return reply(&out, sid, gz, Err(e));
                    }
                    match fast.try_start(&out, sid, gz, &path, &m) {
                        Start::Done(r) => return reply(&out, sid, gz, r),
                        Start::Pending => return,
                        Start::Pool => {}
                    }
                    let (sh, out, path, ctx) = (sh.clone(), out.clone(), path.clone(), ctx.clone());
                    pool.submit(Box::new(move || {
                        reply(&out, sid, gz, unary(&sh, &ctx, &path, &m));
                    }));
                }
                _ => {}
            })
        }
    }
}

/// HTTP/2 上不是 gRPC 的请求（TLS 时 curl 之类的客户端商定了 h2）：交给 JSON 网关（watch 的流除外）
fn gateway_stream(
    sh: &Arc<Shared>,
    pool: &Rc<Pool>,
    sid: u32,
    headers: &[(String, String)],
    out: Out,
    ctx: api::AuthCtx,
) -> Sink {
    let get = |k: &str| {
        headers
            .iter()
            .find(|(n, _)| n == k)
            .map(|(_, v)| v.clone())
            .unwrap_or_default()
    };
    let (method, path) = (get(":method"), get(":path"));
    let path = path.split('?').next().unwrap_or("").to_string();
    let (sh, pool) = (sh.clone(), pool.clone());
    let mut body = Vec::new();
    Box::new(move |e| match e {
        Event::Data(d) => {
            if body.len() < MAX_MSG {
                body.extend_from_slice(d)
            }
        }
        Event::End => {
            let (sh, out, method, path, body, ctx) = (
                sh.clone(),
                out.clone(),
                method.clone(),
                path.clone(),
                std::mem::take(&mut body),
                ctx.clone(),
            );
            pool.submit(Box::new(move || {
                let (code, text) = if path == "/v3/watch" {
                    (
                        501,
                        "{\"error\":\"akv: /v3/watch needs HTTP/1.1\",\"code\":12}".to_string(),
                    )
                } else {
                    crate::server::route(&sh, &ctx, &method, &path, &body)
                };
                out.headers(
                    sid,
                    vec![
                        (":status", code.to_string()),
                        ("content-type", "application/json".into()),
                    ],
                    false,
                );
                out.data(sid, text.into_bytes(), true);
            }));
        }
        Event::Reset => {}
    })
}

fn reply(out: &Out, sid: u32, gz: bool, r: Result<Vec<u8>, Fail>) {
    match r {
        Ok(m) => send_ok(out, sid, gz, &m),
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
    gz: bool,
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

    fn try_start(&self, out: &Out, sid: u32, gz: bool, path: &str, m: &[u8]) -> Start {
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
                self.read(out, sid, gz, RKind::Range(r, o))
            }
            "/etcdserverpb.KV/Put" => {
                let op = pb::put_req(m)
                    .map_err(bad)
                    .and_then(|p| api::put_op(p).map_err(fail));
                match op {
                    Ok(op) => self.write(out, sid, gz, WKind::Put, op),
                    Err(e) => Start::Done(Err(e)),
                }
            }
            "/etcdserverpb.KV/DeleteRange" => {
                let op = pb::delete_req(m)
                    .map_err(bad)
                    .and_then(|d| api::delete_op(d).map_err(fail));
                match op {
                    Ok(op) => self.write(out, sid, gz, WKind::Delete, op),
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
                    self.read(out, sid, gz, RKind::Txn(t))
                } else {
                    self.write(out, sid, gz, WKind::Txn, Op::Txn(t))
                }
            }
            _ => Start::Pool,
        }
    }

    fn write(&self, out: &Out, sid: u32, gz: bool, kind: WKind, op: Op) -> Start {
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
                reply(&p.out, p.sid, p.gz, r);
            });
            tx
        });
        let tag = self.next_tag();
        self.w.lock().unwrap().insert(
            tag,
            Pending {
                out: out.clone(),
                sid,
                gz,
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

    fn read(&self, out: &Out, sid: u32, gz: bool, kind: RKind) -> Start {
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
                reply(&p.out, p.sid, p.gz, r.map_err(fail));
            });
            tx
        });
        let tag = self.next_tag();
        self.r.lock().unwrap().insert(
            tag,
            Pending {
                out: out.clone(),
                sid,
                gz,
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

type StreamFn = fn(Arc<Shared>, u32, Out, Receiver<In>, Sender<In>, api::AuthCtx);

fn stream_thread(
    sh: &Arc<Shared>,
    sid: u32,
    out: Out,
    encoding: String,
    name: &str,
    f: StreamFn,
    ctx: api::AuthCtx,
) -> Sink {
    let (tx, rx) = mpsc::channel();
    let (sh2, out2, tx2) = (sh.clone(), out.clone(), tx.clone());
    if std::thread::Builder::new()
        .name(format!("grpc-{name}"))
        .spawn(move || f(sh2, sid, out2, rx, tx2, ctx))
        .is_err()
    {
        send_err(&out, sid, code::UNAVAILABLE, "akv: cannot start a thread");
    }
    let mut msgs = Msgs {
        encoding,
        ..Default::default()
    };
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

/// 开了认证时，一元调用要的权限（和 etcd 一样；见 `api::authorize`）
fn check_rpc(sh: &Shared, ctx: &api::AuthCtx, path: &str, b: &[u8]) -> Result<(), Fail> {
    if !api::auth_enabled(sh) {
        return Ok(());
    }
    let (svc, method) = path
        .trim_start_matches('/')
        .split_once('/')
        .unwrap_or(("", ""));
    use api::Need;
    let needs: Vec<Need> = match (svc, method) {
        ("etcdserverpb.KV", "Range") => api::needs_range(&pb::range_req(b).map_err(bad)?.0),
        ("etcdserverpb.KV", "Put") => api::needs_put(&pb::put_req(b).map_err(bad)?),
        ("etcdserverpb.KV", "DeleteRange") => api::needs_delete(&pb::delete_req(b).map_err(bad)?),
        ("etcdserverpb.KV", "Txn") => match pb::txn_req(b) {
            Ok(t) => api::needs_txn(&t),
            Err(_) => return Ok(()), // 请求本身的错由后面报
        },
        ("etcdserverpb.Lease", "LeaseRevoke") => {
            vec![Need::LeaseRevoke(pb::ints::<1>(b).map_err(bad)?[0])]
        }
        ("etcdserverpb.Lease", "LeaseTimeToLive") => {
            let [id, keys] = pb::ints::<2>(b).map_err(bad)?;
            if keys != 0 {
                vec![Need::LeaseKeys(id)]
            } else {
                Vec::new()
            }
        }
        (
            "etcdserverpb.Cluster",
            "MemberAdd" | "MemberRemove" | "MemberUpdate" | "MemberPromote",
        ) => {
            vec![Need::Admin]
        }
        (
            "etcdserverpb.Maintenance",
            "Defragment" | "Snapshot" | "Hash" | "HashKV" | "MoveLeader" | "Downgrade",
        ) => vec![Need::Admin],
        // 和 etcd 一样，开了认证以后 AuthStatus 也只有 root 能看
        ("etcdserverpb.Auth", "Authenticate" | "UserGet" | "RoleGet") => Vec::new(),
        ("etcdserverpb.Auth", _) => vec![Need::Admin],
        _ => Vec::new(),
    };
    api::authorize(sh, ctx, &needs).map_err(fail)
}

/// 认证接口的请求里的字符串字段
fn auth_fields(b: &[u8]) -> Result<HashMap<u32, Vec<u8>>, Fail> {
    let mut m = HashMap::new();
    pb::each(b, |n, v| {
        m.insert(n, v.bytes().to_vec());
        Ok(())
    })
    .map_err(bad)?;
    Ok(m)
}

fn auth_unary(sh: &Shared, ctx: &api::AuthCtx, method: &str, b: &[u8]) -> Result<Vec<u8>, Fail> {
    let f = auth_fields(b)?;
    let s = |n: u32| {
        String::from_utf8_lossy(f.get(&n).map(|v| v.as_slice()).unwrap_or(&[])).into_owned()
    };
    let bs = |n: u32| f.get(&n).cloned().unwrap_or_default();
    let done = |rev: i64| Ok(pb::header_only(&hdr(sh, rev)));
    let list = |items: Vec<String>, rev: i64| {
        let mut e = Enc::new();
        pb::header(&mut e, 1, &hdr(sh, rev));
        for x in items {
            e.raw(2, x.as_bytes());
        }
        Ok(e.done())
    };
    match method {
        "AuthStatus" => {
            let (on, arev, rev) = api::auth_status(sh);
            let mut e = Enc::new();
            pb::header(&mut e, 1, &hdr(sh, rev));
            e.bool(2, on).u64(3, arev);
            Ok(e.done())
        }
        "Authenticate" => {
            let (token, rev) = api::authenticate(sh, &s(1), &s(2)).map_err(fail)?;
            let mut e = Enc::new();
            pb::header(&mut e, 1, &hdr(sh, rev));
            e.str(2, &token);
            Ok(e.done())
        }
        "AuthEnable" => done(api::auth_enable(sh).map_err(fail)?),
        "AuthDisable" => done(api::auth_disable(sh).map_err(fail)?),
        "UserAdd" => {
            // options（字段 3）里的 no_password（字段 1）
            let mut no_pw = false;
            if let Some(o) = f.get(&3) {
                pb::each(o, |n, v| {
                    if n == 1 {
                        no_pw = v.bool();
                    }
                    Ok(())
                })
                .map_err(bad)?;
            }
            done(api::user_add(sh, &s(1), &s(2), no_pw).map_err(fail)?)
        }
        "UserDelete" => done(api::user_delete(sh, &s(1)).map_err(fail)?),
        "UserChangePassword" => done(api::user_change_password(sh, &s(1), &s(2)).map_err(fail)?),
        "UserGrantRole" => done(api::user_grant_role(sh, &s(1), &s(2)).map_err(fail)?),
        "UserRevokeRole" => done(api::user_revoke_role(sh, &s(1), &s(2)).map_err(fail)?),
        "RoleAdd" => done(api::role_add(sh, &s(1)).map_err(fail)?),
        "RoleDelete" => done(api::role_delete(sh, &s(1)).map_err(fail)?),
        "UserGet" => {
            let (roles, rev) = api::user_get(sh, ctx, &s(1)).map_err(fail)?;
            list(roles, rev)
        }
        "UserList" => {
            let (users, rev) = api::user_list(sh).map_err(fail)?;
            list(users, rev)
        }
        "RoleList" => {
            let (roles, rev) = api::role_list(sh).map_err(fail)?;
            list(roles, rev)
        }
        "RoleGet" => {
            let (perms, rev) = api::role_get(sh, ctx, &s(1)).map_err(fail)?;
            let mut e = Enc::new();
            pb::header(&mut e, 1, &hdr(sh, rev));
            for p in perms {
                e.msg(2, |e| {
                    e.u64(1, p.typ as u64)
                        .bytes(2, &p.key)
                        .bytes(3, &p.range_end);
                });
            }
            Ok(e.done())
        }
        "RoleGrantPermission" => {
            let mut perm = crate::auth::Perm {
                typ: 0,
                key: Vec::new(),
                range_end: Vec::new(),
            };
            pb::each(&bs(2), |n, v| {
                match n {
                    1 => perm.typ = v.u64().min(2) as u8,
                    2 => perm.key = v.bytes().to_vec(),
                    3 => perm.range_end = v.bytes().to_vec(),
                    _ => {}
                }
                Ok(())
            })
            .map_err(bad)?;
            done(api::role_grant(sh, &s(1), perm).map_err(fail)?)
        }
        "RoleRevokePermission" => done(api::role_revoke(sh, &s(1), &bs(2), &bs(3)).map_err(fail)?),
        m => Err((
            code::UNIMPLEMENTED,
            format!("unknown method {m} for service etcdserverpb.Auth"),
        )),
    }
}

fn unary(sh: &Shared, ctx: &api::AuthCtx, path: &str, b: &[u8]) -> Result<Vec<u8>, Fail> {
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
        ("etcdserverpb.Cluster", "MemberUpdate") => {
            let (id, peers) = pb::member_update_req(b).map_err(bad)?;
            let (ms, _) = api::member_update(sh, id, &peers).map_err(fail)?;
            Ok(pb::members_resp(&hdr(sh, 0), None, &ms))
        }
        ("etcdserverpb.Cluster", "MemberPromote") => {
            let [id] = pb::ints::<1>(b).map_err(bad)?;
            let (ms, _) = api::member_promote(sh, ctx, id as u64).map_err(fail)?;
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
            // 和 etcd 一样，从没压缩过时 compact_revision 是 -1
            e.u64(2, h as u64)
                .i64(3, if compact == 0 { -1 } else { compact })
                .i64(4, at);
            Ok(e.done())
        }
        ("etcdserverpb.Maintenance", "Hash") => {
            let (h, _, _, cur) = hash_kv(sh, 0).map_err(fail)?;
            let mut e = Enc::new();
            pb::header(&mut e, 1, &hdr(sh, cur));
            e.u64(2, h as u64);
            Ok(e.done())
        }
        ("etcdserverpb.Auth", m) => auth_unary(sh, ctx, m, b),
        // grpc.health.v1：SERVING（有主副本时）
        ("grpc.health.v1.Health", "Check") => {
            let mut e = Enc::new();
            e.u64(1, if sh.status().leader != 0 { 1 } else { 2 });
            Ok(e.done())
        }
        ("etcdserverpb.Cluster", m) | ("etcdserverpb.Maintenance", m) if !m.is_empty() => Err((
            code::UNIMPLEMENTED,
            format!("akv: {svc}/{m} is not supported"),
        )),
        ("etcdserverpb.KV" | "etcdserverpb.Lease" | "etcdserverpb.Watch", m) => Err((
            code::UNIMPLEMENTED,
            format!("unknown method {m} for service {svc}"),
        )),
        _ => Err((code::UNIMPLEMENTED, format!("unknown service {svc}"))),
    }
}

/// 和 etcd 一样的 HashKV（见 `Mvcc::hash_kv`）。返回 (哈希, 修订号, 压缩到的修订号, 当前修订号)。
fn hash_kv(sh: &Shared, rev: i64) -> Result<(u32, i64, i64, i64), String> {
    let m = sh.mvcc.read().unwrap();
    let (h, at, compact) = m.hash_kv_full(rev).map_err(|e| e.to_string())?;
    Ok((h, at, compact, m.rev))
}

// ------------------------------------------------------------------ Watch

struct WatchState {
    /// 状态机里的 watch 编号（这个流里的编号是 map 的键）
    hub: i64,
    progress: bool,
    /// 上一次进度通知以后没送过事件
    quiet: bool,
    fragment: bool,
}

/// 分片的上限：etcd 的 --max-request-bytes（默认 1.5 MiB）加 512 KiB 的 gRPC 开销
fn fragment_limit(sh: &Shared) -> usize {
    sh.ext.max_request_bytes.load(Ordering::Relaxed) + 512 * 1024
}

/// 把一批事件按 etcd 的 sendFragments 分成几片：回答不超过 `limit` 或者只有一个事件时不分；
/// 否则每片尽量多放事件（至少一个），除了最后一片都带 fragment。返回每片的 (起, 止)。
pub fn fragments(sizes: &[usize], base: usize, limit: usize) -> Vec<(usize, usize)> {
    let total: usize = base + sizes.iter().sum::<usize>();
    if total < limit || sizes.len() < 2 {
        return vec![(0, sizes.len())];
    }
    let mut out = Vec::new();
    let mut i = 0;
    while i < sizes.len() {
        let mut cur = base + sizes[i];
        let mut j = i + 1;
        while j < sizes.len() && cur + sizes[j] < limit {
            cur += sizes[j];
            j += 1;
        }
        out.push((i, j));
        i = j;
    }
    out
}

/// 送一批事件；`fragment` 时按 [`fragments`] 分片
fn send_events(
    sh: &Shared,
    out: &Out,
    sid: u32,
    rev: i64,
    id: i64,
    events: &[crate::mvcc::Event],
    fragment: bool,
) -> bool {
    let h = hdr(sh, rev);
    if !fragment || events.len() < 2 {
        let r = WatchResp {
            watch_id: id,
            events,
            ..Default::default()
        };
        return send_msg(out, sid, &pb::watch_resp(&h, &r));
    }
    let sizes: Vec<usize> = events
        .iter()
        .map(|e| {
            let mut x = Enc::new();
            pb::event(&mut x, 11, e);
            x.done().len()
        })
        .collect();
    let base = pb::watch_resp(
        &h,
        &WatchResp {
            watch_id: id,
            fragment: true,
            ..Default::default()
        },
    )
    .len();
    let parts = fragments(&sizes, base, fragment_limit(sh));
    let n = parts.len();
    for (k, (a, b)) in parts.into_iter().enumerate() {
        let r = WatchResp {
            watch_id: id,
            events: &events[a..b],
            fragment: k + 1 < n,
            ..Default::default()
        };
        if !send_msg(out, sid, &pb::watch_resp(&h, &r)) {
            return false;
        }
    }
    true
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

fn watch_stream(
    sh: Arc<Shared>,
    sid: u32,
    out: Out,
    rx: Receiver<In>,
    tx: Sender<In>,
    ctx: api::AuthCtx,
) {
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
                let mut frag = false;
                if let Some(w) = ws.get_mut(id) {
                    w.quiet = false;
                    frag = w.fragment;
                }
                if !send_events(&sh, &out, sid, msg.rev, *id, &msg.events, frag) {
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
                    if api::authorize(
                        &sh,
                        &ctx,
                        &[api::Need::Read(c.key.clone(), c.range_end.clone())],
                    )
                    .is_err()
                    {
                        // 和 etcd 一样：watch_id 是 -1，created 和 canceled 一起送
                        let r = WatchResp {
                            watch_id: -1,
                            created: true,
                            canceled: true,
                            cancel_reason:
                                "rpc error: code = PermissionDenied desc = etcdserver: permission denied",
                            ..Default::default()
                        };
                        send_msg(&out, sid, &pb::watch_resp(&hdr(&sh, cur_rev(&sh)), &r));
                        continue;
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
                                fragment: c.fragment,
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
            send_events(sh, out, sid, cur, id, &batch, c.fragment);
            i = j;
        }
    }
    Some(hub)
}

// ------------------------------------------------------------------ LeaseKeepAlive

fn keepalive_stream(
    sh: Arc<Shared>,
    sid: u32,
    out: Out,
    rx: Receiver<In>,
    _tx: Sender<In>,
    _ctx: api::AuthCtx,
) {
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

/// akv 以前的快照格式（`bolt::restore_file` 还认它）：`AKVSNAP1` + 长度（8 字节小端）+ 状态机快照 +
/// 补到 512 字节整数倍的 0 + SHA-256。现在 `Snapshot` 发的是 bbolt 的格式（见 bolt.rs）。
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

fn snapshot_stream(
    sh: Arc<Shared>,
    sid: u32,
    out: Out,
    rx: Receiver<In>,
    _tx: Sender<In>,
    ctx: api::AuthCtx,
) {
    if let Err(e) = api::authorize(&sh, &ctx, &[api::Need::Admin]) {
        return send_err(&out, sid, api::grpc_code(&e), &e);
    }
    // 请求是空的：等它发完
    loop {
        match rx.recv() {
            Ok(In::End) => break,
            Ok(In::Req(_)) | Ok(In::Events(..)) => {}
            Ok(In::Bad((c, e))) => return send_err(&out, sid, c, &e),
            Ok(In::Reset) | Err(_) => return,
        }
    }
    // etcd 的格式：bbolt 的数据库文件，最后加 32 字节的 SHA-256（etcdutl snapshot restore 能用）
    let st = sh.status();
    let members: Vec<_> = st.members.values().cloned().collect();
    let (mut file, rev) = {
        let m = sh.mvcc.read().unwrap();
        (
            crate::bolt::etcd_db(&m, &members, st.applied, st.term),
            m.rev,
        )
    };
    let sum = sha256(&file);
    file.extend_from_slice(&sum);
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
        assert_eq!(crate::gzip::crc32(b"123456789"), 0xcbf4_3926);
    }

    #[test]
    fn watch_fragments_follow_etcd() {
        // 不超过上限、或只有一个事件：不分
        assert_eq!(fragments(&[10, 10], 5, 100), vec![(0, 2)]);
        assert_eq!(fragments(&[500], 5, 100), vec![(0, 1)]);
        // 每片尽量多放（不到上限），至少一个
        assert_eq!(
            fragments(&[40, 40, 40, 200, 10], 5, 100),
            vec![(0, 2), (2, 3), (3, 4), (4, 5)]
        );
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
