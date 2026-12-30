//! 一个 akv 副本：驱动 Raft 的事件循环、副本之间的连接、状态机和等待中的请求。
//!
//! 一个线程跑事件循环（[`Node::run`]），别的线程（客户端连接、副本连接）只往它的通道里送东西：
//! - 每一轮先把通道里攒着的东西全拿出来：所有提案合成一批交给 Raft（批量），所有线性一致读合成一个
//!   ReadIndex；
//! - 然后处理 Raft 的 ready：主副本的消息马上发（和自己写盘并行），写盘（一次 fsync），发其余的消息，
//!   把已提交的条目应用到状态机（一次拿写锁），回答等着的请求，交给 watch；
//! - 每 100 毫秒一个 tick（心跳、选举超时、租约过期）。
//!
//! 写请求：条目内容是 `请求编号 + 操作`。哪个副本收到请求就在哪个副本等，它应用这条时回答（跟随者的
//! 提案由 Raft 转给主副本）。读请求：默认线性一致（ReadIndex），`serializable` 直接读本地。
use crate::codec::{R, W};
use crate::mvcc::{ApplyResp, Event, KvError, Mvcc, Op};
use crate::raft::{
    Change, ConfChange, ConfState, Config, Entry, Id, Kind, Msg, ProposeError, Raft, Role, Snapshot,
};
use crate::wal::{decode_msg, encode_msg, Wal};
use std::collections::{BTreeMap, HashMap};
use std::io::{BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(7);

#[derive(Debug, Clone)]
pub struct Member {
    pub id: Id,
    pub name: String,
    pub peer: String,
    pub client: String,
    pub learner: bool,
}

impl Member {
    fn encode(&self) -> Vec<u8> {
        let mut w = W::new();
        w.bytes(self.name.as_bytes())
            .bytes(self.peer.as_bytes())
            .bytes(self.client.as_bytes());
        w.b
    }
    fn decode(id: Id, b: &[u8], learner: bool) -> Member {
        let mut r = R::new(b);
        let mut s = || {
            r.bytes()
                .map(|x| String::from_utf8_lossy(x).into_owned())
                .unwrap_or_default()
        };
        Member {
            id,
            name: s(),
            peer: s(),
            client: s(),
            learner,
        }
    }
}

#[derive(Debug, Clone)]
pub struct NodeConfig {
    pub id: Id,
    pub name: String,
    pub data_dir: PathBuf,
    pub listen_peer: String,
    pub client_addr: String,
    /// 新集群的初始成员（编号 → 副本地址、客户端地址）；加入已有集群时是现在的成员
    pub initial: BTreeMap<Id, (String, String)>,
    /// 加入已有的集群（不按初始成员引导）
    pub join: bool,
    pub tick: Duration,
    pub election_ticks: u32,
    /// 应用了这么多条就存一次快照、压缩日志（etcd 的 --snapshot-count）
    pub snapshot_count: u64,
    pub cluster_id: u64,
    pub no_sync: bool,
    /// 副本之间的共享令牌：非空时每条副本连接先发一帧令牌，对不上的连接直接关掉
    pub peer_token: String,
}

/// 写请求的结果：状态机的回答和应用后的修订号。
pub type WriteResult = Result<(ApplyResp, i64), String>;

/// 回答带着请求的标签（客户端线程的通道是复用的，超时的旧回答靠标签丢掉）。
pub type Reply<T> = Sender<(u64, T)>;

pub enum Input {
    Propose {
        op: Op,
        tx: Reply<WriteResult>,
        tag: u64,
    },
    /// 线性一致读的屏障：状态机应用到确认的位置时回 Ok
    Read {
        tx: Reply<Result<(), String>>,
        tag: u64,
    },
    /// 后台线程写好了快照文件
    SnapSaved {
        index: u64,
        term: u64,
        data: Vec<u8>,
    },
    Conf {
        cc: ConfChange,
        tx: Sender<Result<(), String>>,
    },
    Transfer {
        to: Id,
        tx: Sender<Result<(), String>>,
    },
    Msg(Msg),
}

/// 客户端线程也要看的状态。
#[derive(Debug, Clone, Default)]
pub struct Status {
    pub leader: Id,
    pub term: u64,
    pub role: &'static str,
    pub commit: u64,
    pub applied: u64,
    pub members: BTreeMap<Id, Member>,
    pub db_keys: usize,
    /// 压缩到哪一条（之前的日志在快照里）
    pub snap_index: u64,
    pub last_index: u64,
    /// 发给落后副本的完整快照、从主副本收到并装上的快照
    pub snapshots_sent: u64,
    pub snapshots_installed: u64,
    /// 主副本：每个成员（包括 learner）确认复制到的位置；不是主副本时为空
    pub matched: BTreeMap<Id, u64>,
}

pub struct WatchMsg {
    pub rev: i64,
    pub events: Vec<Event>,
}

pub struct Watcher {
    pub id: i64,
    pub key: Vec<u8>,
    pub end: Vec<u8>,
    pub prev_kv: bool,
    pub no_put: bool,
    pub no_delete: bool,
    /// 只送修订号不小于这个的事件（注册时已经送过历史）
    pub from: i64,
    pub tx: Sender<WatchMsg>,
}

#[derive(Default)]
pub struct WatchHub {
    pub next_id: i64,
    pub list: Vec<Watcher>,
}

impl WatchHub {
    fn dispatch(&mut self, rev: i64, events: &[Event]) {
        self.list.retain(|w| {
            if rev < w.from {
                return true;
            }
            let evs: Vec<Event> = events
                .iter()
                .filter(|e| crate::mvcc::in_range(&e.kv.key, &w.key, &w.end))
                .filter(|e| match e.kind {
                    crate::mvcc::EventType::Put => !w.no_put,
                    crate::mvcc::EventType::Delete => !w.no_delete,
                })
                .map(|e| {
                    let mut e = e.clone();
                    if !w.prev_kv {
                        e.prev = None;
                    }
                    e
                })
                .collect();
            if evs.is_empty() {
                return true;
            }
            w.tx.send(WatchMsg { rev, events: evs }).is_ok()
        });
    }
}

pub struct Shared {
    pub id: Id,
    pub cluster_id: u64,
    pub mvcc: RwLock<Mvcc>,
    pub watch: Mutex<WatchHub>,
    pub status: Mutex<Status>,
    /// 租约到期时间（每个副本都按应用的顺序记；主副本据此撤销）
    pub lease_expiry: Mutex<HashMap<i64, Instant>>,
    pub input: Sender<Input>,
    /// 正在 watch 的数量（没有时状态机不记事件内容）
    pub watchers: std::sync::atomic::AtomicUsize,
    /// `Node::open` 以后由驱动方设置的选项（不放进 NodeConfig，免得改所有建 NodeConfig 的地方）
    pub ext: Ext,
}

/// 可选的行为（默认都关着，和以前一样）。
#[derive(Default)]
pub struct Ext {
    /// 主副本自动提升追上了的 learner（etcd 没有；akv 的扩展）
    pub auto_promote: std::sync::atomic::AtomicBool,
    /// `--auto-compaction-mode periodic`：只留这么长时间以内的修订号（主副本按 etcd 的算法提交压缩）
    pub periodic_compaction: Mutex<Option<Duration>>,
    /// etcd 的 --max-request-bytes（默认 1.5 MiB）：watch 分片的大小按它算
    pub max_request_bytes: std::sync::atomic::AtomicUsize,
    /// 客户端接口是 https 时，转给主副本的请求用的 TLS 客户端配置
    pub client_tls: std::sync::OnceLock<Arc<rustls::ClientConfig>>,
    /// 租约检查点的间隔（etcd 的 --experimental-enable-lease-checkpoint，间隔默认 5 分钟）；None 不做
    pub lease_checkpoint: Mutex<Option<Duration>>,
    /// 认证发的令牌（经日志发到每个副本，不存进快照）：令牌 → (用户, 发令牌时认证的修订号, 过期时间)
    pub tokens: Mutex<HashMap<String, (String, u64, Instant)>>,
}

/// 令牌多久不用就过期（etcd 的 --auth-token-ttl 默认 300 秒）
pub const TOKEN_TTL: Duration = Duration::from_secs(300);

/// 副本之间的 TLS：监听用的服务端配置和连别的副本用的客户端配置
#[derive(Clone)]
pub struct PeerTls {
    pub server: Arc<rustls::ServerConfig>,
    pub client: Arc<rustls::ClientConfig>,
}

/// etcd 的 readyPercent：learner 复制到的位置至少是主副本的 90% 才算追上
pub fn learner_ready(learner_match: u64, leader_match: u64) -> bool {
    learner_match as f64 >= leader_match as f64 * 0.9
}

// ------------------------------------------------------------------ 副本之间的连接

struct Transport {
    peers: BTreeMap<Id, SyncSender<Msg>>,
    token: String,
    tls: Option<Arc<rustls::ClientConfig>>,
    /// 副本的地址、有没有正在发的大快照（大快照单独一条连接分块发，见 `send_snapshot`）
    addrs: BTreeMap<Id, (String, Arc<std::sync::atomic::AtomicBool>)>,
}

/// 快照比这个大就分块、单独一条连接发（不堵住给这个副本的心跳和日志复制）。`AKV_SNAPSHOT_CHUNK` 可以改（测试用）。
pub fn snapshot_chunk() -> usize {
    std::env::var("AKV_SNAPSHOT_CHUNK")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|v| *v >= 1024)
        .unwrap_or(1 << 20)
}

/// 分块帧的标记（普通帧的长度不会这么大）
const CHUNK_MARK: u32 = u32::MAX;

impl Transport {
    fn add(&mut self, id: Id, addr: String) {
        if self.peers.contains_key(&id) {
            return;
        }
        self.addrs.insert(
            id,
            (
                addr.clone(),
                Arc::new(std::sync::atomic::AtomicBool::new(false)),
            ),
        );
        let (tx, rx) = mpsc::sync_channel::<Msg>(8192);
        self.peers.insert(id, tx);
        let token = self.token.clone();
        let tls = self.tls.clone();
        std::thread::Builder::new()
            .name(format!("peer-{id}"))
            .spawn(move || peer_sender(addr, token, tls, rx))
            .ok();
    }
    fn remove(&mut self, id: Id) {
        self.peers.remove(&id);
        self.addrs.remove(&id);
    }
    fn send(&self, msgs: Vec<Msg>) {
        let chunk = snapshot_chunk();
        for m in msgs {
            let big = m.snapshot.as_ref().is_some_and(|s| s.data.len() > chunk);
            if let (true, Some((addr, busy))) = (big, self.addrs.get(&m.to)) {
                // 已经有一份在发：这份丢掉（Raft 过一会儿会重发）
                if busy.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    continue;
                }
                let (addr, busy) = (addr.clone(), busy.clone());
                let (token, tls) = (self.token.clone(), self.tls.clone());
                std::thread::spawn(move || {
                    let to = m.to;
                    let idx = m.snapshot.as_ref().map(|s| s.index).unwrap_or(0);
                    match send_snapshot(&addr, &token, tls, m, chunk) {
                        Ok((bytes, n)) => eprintln!(
                            "[akv] sent the snapshot at index {idx} to member {to:x}: {bytes} bytes in {n} chunks"
                        ),
                        Err(e) => eprintln!(
                            "[akv] sending the snapshot at index {idx} to member {to:x} failed: {e}"
                        ),
                    }
                    busy.store(false, std::sync::atomic::Ordering::SeqCst);
                });
                continue;
            }
            if let Some(tx) = self.peers.get(&m.to) {
                // 队列满了就丢：Raft 会重发
                if let Err(TrySendError::Full(_)) = tx.try_send(m) {}
            }
        }
    }
}

/// 一个副本的发送线程：一条持久的 TCP 连接，一次把队列里攒的消息全写出去。
/// 连接的第一帧（有令牌时）：魔数加令牌。
fn hello(token: &str) -> Vec<u8> {
    let mut b = HELLO.to_vec();
    b.extend_from_slice(token.as_bytes());
    let mut f = (b.len() as u32).to_le_bytes().to_vec();
    f.extend_from_slice(&b);
    f
}

const HELLO: &[u8] = b"AKV-PEER-TOKEN:";

/// 副本连接：明文或 TLS
enum PeerConn {
    Plain(TcpStream),
    Tls(Box<rustls::StreamOwned<rustls::ClientConnection, TcpStream>>),
}

impl Write for PeerConn {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        match self {
            PeerConn::Plain(s) => s.write(b),
            PeerConn::Tls(s) => s.write(b),
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            PeerConn::Plain(s) => s.flush(),
            PeerConn::Tls(s) => s.flush(),
        }
    }
}

fn connect_peer(
    addr: &str,
    token: &str,
    tls: &Option<Arc<rustls::ClientConfig>>,
) -> std::io::Result<PeerConn> {
    let sa = addr
        .parse()
        .map_err(|_| std::io::Error::other(format!("bad peer address {addr}")))?;
    let mut s = match tls {
        None => TcpStream::connect_timeout(&sa, Duration::from_millis(500)).map(|s| {
            let _ = s.set_nodelay(true);
            PeerConn::Plain(s)
        })?,
        Some(cfg) => PeerConn::Tls(Box::new(crate::tls::connect(
            cfg,
            addr,
            Duration::from_millis(1000),
        )?)),
    };
    let tcp = match &s {
        PeerConn::Plain(t) => t,
        PeerConn::Tls(t) => &t.sock,
    };
    tcp.set_write_timeout(Some(Duration::from_secs(5)))?;
    if !token.is_empty() {
        s.write_all(&hello(token))?;
    }
    Ok(s)
}

/// 大快照：单独一条连接，先发一块块的数据（`CHUNK_MARK`、总长 u64、这块的长度 u32、数据），
/// 最后发数据是空的快照消息，接收方把攒好的数据填进去再交给 Raft。返回 (字节数, 块数)。
fn send_snapshot(
    addr: &str,
    token: &str,
    tls: Option<Arc<rustls::ClientConfig>>,
    mut m: Msg,
    chunk: usize,
) -> std::io::Result<(usize, usize)> {
    let data = m
        .snapshot
        .as_mut()
        .map(|s| std::mem::take(&mut s.data))
        .unwrap_or_default();
    let mut c = connect_peer(addr, token, &tls)?;
    let mut n = 0;
    for part in data.chunks(chunk) {
        let mut h = Vec::with_capacity(16);
        h.extend_from_slice(&CHUNK_MARK.to_le_bytes());
        h.extend_from_slice(&(data.len() as u64).to_le_bytes());
        h.extend_from_slice(&(part.len() as u32).to_le_bytes());
        c.write_all(&h)?;
        c.write_all(part)?;
        n += 1;
    }
    let b = encode_msg(&m);
    c.write_all(&(b.len() as u32).to_le_bytes())?;
    c.write_all(&b)?;
    c.flush()?;
    Ok((data.len(), n))
}

fn peer_sender(
    addr: String,
    token: String,
    tls: Option<Arc<rustls::ClientConfig>>,
    rx: Receiver<Msg>,
) {
    let mut conn: Option<PeerConn> = None;
    let mut buf = Vec::with_capacity(1 << 20);
    let mut backoff = Instant::now();
    loop {
        let Ok(first) = rx.recv() else { return };
        buf.clear();
        let push = |m: &Msg, buf: &mut Vec<u8>| {
            let b = encode_msg(m);
            buf.extend_from_slice(&(b.len() as u32).to_le_bytes());
            buf.extend_from_slice(&b);
        };
        push(&first, &mut buf);
        while buf.len() < (4 << 20) {
            match rx.try_recv() {
                Ok(m) => push(&m, &mut buf),
                Err(_) => break,
            }
        }
        if conn.is_none() {
            if Instant::now() < backoff {
                continue; // 刚连不上：这批丢掉
            }
            if addr.parse::<std::net::SocketAddr>().is_err() {
                return;
            }
            match connect_peer(&addr, &token, &tls) {
                Ok(s) => conn = Some(s),
                Err(_) => {
                    backoff = Instant::now() + Duration::from_millis(200);
                    continue;
                }
            }
        }
        if let Some(s) = conn.as_mut() {
            if s.write_all(&buf).and_then(|_| s.flush()).is_err() {
                conn = None;
            }
        }
    }
}

/// 收副本发来的消息，交给事件循环。
fn peer_listener(
    l: TcpListener,
    token: String,
    tls: Option<Arc<rustls::ServerConfig>>,
    input: Sender<Input>,
) {
    for s in l.incoming().flatten() {
        let input = input.clone();
        let token = token.clone();
        let tls = tls.clone();
        let _ = s.set_nodelay(true);
        std::thread::spawn(move || {
            let s: Box<dyn Read + Send> = match tls {
                None => Box::new(s),
                Some(cfg) => match crate::tls::accept(&cfg, s) {
                    Ok((c, tcp)) => Box::new(rustls::StreamOwned::new(c, tcp)),
                    Err(_) => return,
                },
            };
            let mut r = BufReader::with_capacity(1 << 20, s);
            let mut len = [0u8; 4];
            let mut body = Vec::new();
            // 分块发来的快照数据：(总长, 已收到的)
            let mut snap: Option<(usize, Vec<u8>)> = None;
            let mut chunks = 0usize;
            if !token.is_empty() {
                // 先核对令牌（固定时间比较），对不上就断开
                let want = hello(&token);
                let mut got = vec![0u8; want.len()];
                if r.read_exact(&mut got).is_err()
                    || got.iter().zip(&want).fold(0u8, |a, (x, y)| a | (x ^ y)) != 0
                {
                    return;
                }
            }
            loop {
                if r.read_exact(&mut len).is_err() {
                    return;
                }
                if u32::from_le_bytes(len) == CHUNK_MARK {
                    let mut h = [0u8; 12];
                    if r.read_exact(&mut h).is_err() {
                        return;
                    }
                    let total = u64::from_le_bytes(h[..8].try_into().unwrap()) as usize;
                    let n = u32::from_le_bytes(h[8..].try_into().unwrap()) as usize;
                    let (t, buf) = snap.get_or_insert_with(|| (total, Vec::new()));
                    if *t != total || buf.len() + n > total || total > 16 << 30 {
                        return;
                    }
                    let at = buf.len();
                    buf.resize(at + n, 0);
                    if r.read_exact(&mut buf[at..]).is_err() {
                        return;
                    }
                    chunks += 1;
                    continue;
                }
                let n = u32::from_le_bytes(len) as usize;
                if n > 512 << 20 {
                    return;
                }
                body.resize(n, 0);
                if r.read_exact(&mut body).is_err() {
                    return;
                }
                match decode_msg(&body) {
                    Ok(mut m) => {
                        // 分块的快照收齐了：数据填回消息里
                        if let (Some((total, buf)), Some(sn)) = (snap.take(), m.snapshot.as_mut()) {
                            if buf.len() != total || !sn.data.is_empty() {
                                return;
                            }
                            eprintln!(
                                "[akv] received the snapshot at index {} from member {:x}: {total} bytes in {chunks} chunks",
                                sn.index, m.from
                            );
                            sn.data = buf;
                            chunks = 0;
                        }
                        if input.send(Input::Msg(m)).is_err() {
                            return;
                        }
                    }
                    Err(_) => return,
                }
            }
        });
    }
}

// ------------------------------------------------------------------ 事件循环

struct Pending {
    tx: Reply<WriteResult>,
    tag: u64,
    at: Instant,
}

pub struct Node {
    cfg: NodeConfig,
    raft: Raft,
    wal: Wal,
    shared: Arc<Shared>,
    rx: Receiver<Input>,
    transport: Transport,
    members: BTreeMap<Id, Member>,
    waiters: HashMap<u64, Pending>,
    conf_waiters: HashMap<u64, (Sender<Result<(), String>>, Instant)>,
    reads: HashMap<u64, Vec<(Reply<Result<(), String>>, u64)>>,
    /// 后台在写的快照（写完之前不再起新的）
    snapshotting: bool,
    /// 已确认、等状态机追上的读：(位置, 编号)
    ready_reads: Vec<(u64, u64)>,
    next_req: u64,
    next_ctx: u64,
    was_leader: bool,
    /// 主副本已经提交撤销的过期租约（不重复提）
    revoking: HashMap<i64, Instant>,
    /// AKV_PROF=1 时每 5 秒打印事件循环的时间花在哪
    prof: Option<Prof>,
    snaps_sent: u64,
    snaps_installed: u64,
    /// 周期压缩：主副本记下的 (时刻, 修订号)
    compact_samples: std::collections::VecDeque<(Instant, i64)>,
    next_sample: Instant,
    last_compact: Instant,
    /// 自动提升：上次为某个 learner 提议提升的时刻（不重复提）
    promoting: HashMap<Id, Instant>,
    /// 下一次租约检查点
    next_checkpoint: Instant,
}

#[derive(Default)]
struct Prof {
    since: Option<Instant>,
    input: Duration,
    ready: Duration,
    send: Duration,
    wal: Duration,
    apply: Duration,
    readies: u64,
    entries: u64,
    applied: u64,
    inputs: u64,
}

fn now_nanos() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(1)
}

impl Node {
    /// 打开数据目录，恢复状态，起副本之间的监听。返回节点（还没开始跑）和共享状态。
    pub fn open(cfg: NodeConfig) -> std::io::Result<(Node, Arc<Shared>)> {
        Self::open_tls(cfg, None)
    }

    /// 同 [`Node::open`]，`peer_tls` 有时副本之间走 TLS。
    pub fn open_tls(
        cfg: NodeConfig,
        peer_tls: Option<PeerTls>,
    ) -> std::io::Result<(Node, Arc<Shared>)> {
        let (mut wal, rec) = Wal::open(&cfg.data_dir)?;
        wal.no_sync = cfg.no_sync;
        let mut members: BTreeMap<Id, Member> = BTreeMap::new();
        let mut snap = rec.snapshot.clone().unwrap_or_default();
        let mut mvcc = Mvcc::new();
        if let Some(s) = &rec.snapshot {
            let (m, mem) = decode_state(&s.data).map_err(std::io::Error::other)?;
            mvcc = m;
            members = mem;
        }
        if snap.index == 0 {
            // 初始配置：新集群是初始成员；加入已有的集群时也一样（等主副本发来的日志或快照）
            for (id, (peer, client)) in &cfg.initial {
                snap.conf.voters.insert(*id);
                members.insert(
                    *id,
                    Member {
                        id: *id,
                        name: format!("m{id}"),
                        peer: peer.clone(),
                        client: client.clone(),
                        learner: false,
                    },
                );
            }
            if cfg.join {
                // 加入已有的集群：自己的身份（learner 还是投票成员）由日志里的配置变更决定
                snap.conf.voters.remove(&cfg.id);
            }
        }
        let mut rc = Config::new(cfg.id);
        rc.election_tick = cfg.election_ticks;
        let raft = Raft::new(rc, &snap, rec.entries, rec.hs);
        let (tx, rx) = mpsc::channel();
        let shared = Arc::new(Shared {
            id: cfg.id,
            cluster_id: cfg.cluster_id,
            mvcc: RwLock::new(mvcc),
            watch: Mutex::new(WatchHub::default()),
            status: Mutex::new(Status::default()),
            lease_expiry: Mutex::new(HashMap::new()),
            input: tx.clone(),
            watchers: std::sync::atomic::AtomicUsize::new(0),
            ext: Ext {
                max_request_bytes: std::sync::atomic::AtomicUsize::new(1536 * 1024),
                ..Default::default()
            },
        });
        let l = TcpListener::bind(&cfg.listen_peer)?;
        let token = cfg.peer_token.clone();
        let stls = peer_tls.as_ref().map(|p| p.server.clone());
        std::thread::Builder::new()
            .name("peer-listener".into())
            .spawn(move || peer_listener(l, token, stls, tx))?;
        let mut transport = Transport {
            addrs: BTreeMap::new(),
            peers: BTreeMap::new(),
            token: cfg.peer_token.clone(),
            tls: peer_tls.map(|p| p.client),
        };
        for m in members.values() {
            if m.id != cfg.id {
                transport.add(m.id, m.peer.clone());
            }
        }
        // 租约：恢复的租约都从现在起重新计时
        {
            let mut e = shared.lease_expiry.lock().unwrap();
            for l in shared.mvcc.read().unwrap().leases.values() {
                let left = if l.remaining > 0 { l.remaining } else { l.ttl };
                e.insert(
                    l.id,
                    Instant::now() + Duration::from_secs(left.max(1) as u64),
                );
            }
        }
        let next_req = (cfg.id << 48) ^ (now_nanos() & 0xffff_ffff_ffff);
        let node = Node {
            raft,
            wal,
            shared: shared.clone(),
            rx,
            transport,
            members,
            waiters: HashMap::new(),
            conf_waiters: HashMap::new(),
            reads: HashMap::new(),
            ready_reads: Vec::new(),
            snapshotting: false,
            next_req,
            // 读请求的编号在整个集群里唯一（主副本按编号记着各副本转来的读）
            next_ctx: (cfg.id << 40) | 1,
            was_leader: false,
            revoking: HashMap::new(),
            prof: std::env::var("AKV_PROF").is_ok().then(Prof::default),
            snaps_sent: 0,
            snaps_installed: 0,
            compact_samples: Default::default(),
            next_sample: Instant::now(),
            last_compact: Instant::now(),
            promoting: HashMap::new(),
            next_checkpoint: Instant::now(),
            cfg,
        };
        Ok((node, shared))
    }

    pub fn run(mut self) {
        let mut next_tick = Instant::now() + self.cfg.tick;
        // 单成员的新集群马上竞选
        if self.raft.conf.voters.len() == 1 && self.raft.is_voter(self.cfg.id) {
            self.raft.hup(false);
        }
        let mut props: Vec<(Kind, Vec<u8>)> = Vec::new();
        let mut reads: Vec<(Reply<Result<(), String>>, u64)> = Vec::new();
        loop {
            let wait = next_tick.saturating_duration_since(Instant::now());
            match self.rx.recv_timeout(wait) {
                Ok(i) => self.input(i, &mut props, &mut reads),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
            let ti = Instant::now();
            let mut n = 0;
            while let Ok(i) = self.rx.try_recv() {
                self.input(i, &mut props, &mut reads);
                n += 1;
                if n > 20_000 {
                    break;
                }
            }
            if let Some(p) = self.prof.as_mut() {
                p.input += ti.elapsed();
                p.inputs += n;
                let since = *p.since.get_or_insert_with(Instant::now);
                if since.elapsed() > Duration::from_secs(5) {
                    eprintln!(
                        "[akv prof] 5s: input {:?} ({} items) ready {:?} send {:?} wal {:?} apply {:?}; {} readies, {} entries written, {} applied",
                        p.input, p.inputs, p.ready, p.send, p.wal, p.apply, p.readies, p.entries, p.applied
                    );
                    *p = Prof {
                        since: Some(Instant::now()),
                        ..Default::default()
                    };
                }
            }
            if !props.is_empty() {
                let batch = std::mem::take(&mut props);
                let ids: Vec<u64> = batch
                    .iter()
                    .filter(|(k, _)| *k == Kind::Normal)
                    .map(|(_, d)| u64::from_le_bytes(d[..8].try_into().unwrap()))
                    .collect();
                if let Err(e) = self.raft.propose(batch) {
                    for id in ids {
                        if let Some(w) = self.waiters.remove(&id) {
                            let _ = w.tx.send((w.tag, Err(propose_err(&e))));
                        }
                    }
                }
            }
            if !reads.is_empty() {
                let ctx = self.next_ctx;
                self.next_ctx += 1;
                match self.raft.read_index(ctx) {
                    Ok(()) => {
                        self.reads.insert(ctx, std::mem::take(&mut reads));
                    }
                    Err(e) => {
                        for (tx, tag) in reads.drain(..) {
                            let _ = tx.send((tag, Err(propose_err(&e))));
                        }
                    }
                }
            }
            if Instant::now() >= next_tick {
                next_tick += self.cfg.tick;
                if next_tick < Instant::now() {
                    next_tick = Instant::now() + self.cfg.tick;
                }
                self.raft.tick();
                self.on_tick();
            }
            while self.raft.has_ready() {
                if let Err(e) = self.ready() {
                    eprintln!("[akv] storage error: {e}; exiting");
                    std::process::exit(1);
                }
            }
        }
    }

    fn input(
        &mut self,
        i: Input,
        props: &mut Vec<(Kind, Vec<u8>)>,
        reads: &mut Vec<(Reply<Result<(), String>>, u64)>,
    ) {
        match i {
            Input::Msg(m) => self.raft.step(m),
            Input::SnapSaved { index, term, data } => {
                self.snapshotting = false;
                // 这期间收到了主副本发来的更新的快照：这一份没用了
                if index <= self.raft.snap_index {
                    return;
                }
                // 快照文件已经落盘：压缩内存里的日志，换一段 WAL
                let stable = self.raft.stable;
                let after: Vec<Entry> = self
                    .raft
                    .entries_from(index + 1)
                    .iter()
                    .filter(|e| e.index <= stable)
                    .cloned()
                    .collect();
                if let Err(e) = self.wal.rotate(index, term, self.raft.hard_state(), &after) {
                    eprintln!("[akv] storage error: {e}; exiting");
                    std::process::exit(1);
                }
                self.raft.compact(index, data);
            }
            Input::Propose { op, tx, tag } => {
                self.next_req = self.next_req.wrapping_add(1);
                let id = self.next_req;
                let mut w = W::new();
                w.b.extend_from_slice(&id.to_le_bytes());
                op.encode(&mut w);
                self.waiters.insert(
                    id,
                    Pending {
                        tx,
                        tag,
                        at: Instant::now(),
                    },
                );
                props.push((Kind::Normal, w.b));
            }
            Input::Read { tx, tag } => reads.push((tx, tag)),
            Input::Conf { cc, tx } => {
                // 提升 learner：主副本先看它追上了没有（和 etcd 一样，没追上的拒绝）
                if cc.change == Change::AddVoter
                    && self.raft.role == Role::Leader
                    && self.members.get(&cc.id).is_some_and(|m| m.learner)
                {
                    let lm = self.raft.prs.get(&cc.id).map(|p| p.matched).unwrap_or(0);
                    let me = self
                        .raft
                        .prs
                        .get(&self.cfg.id)
                        .map(|p| p.matched)
                        .unwrap_or(0)
                        .max(self.raft.last_index());
                    if !learner_ready(lm, me) {
                        let _ = tx.send(Err(
                            "etcdserver: can only promote a learner member which is in sync with leader"
                                .into(),
                        ));
                        return;
                    }
                }
                self.next_req = self.next_req.wrapping_add(1);
                let id = self.next_req;
                let mut cc = cc;
                // 请求编号放在 ctx 前面
                let mut ctx = id.to_le_bytes().to_vec();
                ctx.extend_from_slice(&cc.ctx);
                cc.ctx = ctx;
                match self.raft.propose(vec![(Kind::Conf, cc.encode())]) {
                    Ok(()) => {
                        self.conf_waiters.insert(id, (tx, Instant::now()));
                    }
                    Err(e) => {
                        let _ = tx.send(Err(propose_err(&e)));
                    }
                }
            }
            Input::Transfer { to, tx } => {
                if self.raft.role != Role::Leader {
                    let _ = tx.send(Err("etcdserver: not leader".into()));
                } else if !self.raft.is_voter(to) {
                    let _ = tx.send(Err("etcdserver: bad leader transferee".into()));
                } else {
                    self.raft.transfer_leader(to);
                    // 等新主副本出来再回答（tick 里看）
                    self.conf_waiters
                        .insert(u64::MAX - to, (tx, Instant::now()));
                }
            }
        }
    }

    fn on_tick(&mut self) {
        let now = Instant::now();
        // 超时的请求
        self.waiters.retain(|_, w| {
            if now.duration_since(w.at) > REQUEST_TIMEOUT {
                let _ =
                    w.tx.send((w.tag, Err("etcdserver: request timed out".into())));
                false
            } else {
                true
            }
        });
        let leader = self.raft.leader;
        self.conf_waiters.retain(|k, (tx, at)| {
            // 换主的等待：新主副本是目标就成功
            if *k > u64::MAX - (1 << 32) {
                let to = u64::MAX - *k;
                if leader == to {
                    let _ = tx.send(Ok(()));
                    return false;
                }
            }
            if now.duration_since(*at) > REQUEST_TIMEOUT {
                let _ = tx.send(Err("etcdserver: request timed out".into()));
                false
            } else {
                true
            }
        });
        // 主副本：刚上任时把所有租约从现在起重新计时（和 etcd 一样，旧主副本那里的倒计时不算）
        let is_leader = self.raft.role == Role::Leader;
        self.check_leadership();
        if is_leader {
            // 过期的租约：提交撤销
            let expired: Vec<i64> = self
                .shared
                .lease_expiry
                .lock()
                .unwrap()
                .iter()
                .filter(|(_, t)| **t <= now)
                .map(|(id, _)| *id)
                .collect();
            for id in expired {
                if self
                    .revoking
                    .get(&id)
                    .is_some_and(|t| now.duration_since(*t) < Duration::from_secs(3))
                {
                    continue;
                }
                self.revoking.insert(id, now);
                self.next_req = self.next_req.wrapping_add(1);
                let mut w = W::new();
                w.b.extend_from_slice(&self.next_req.to_le_bytes());
                Op::LeaseRevoke(id).encode(&mut w);
                let _ = self.raft.propose(vec![(Kind::Normal, w.b)]);
            }
        }
        if is_leader {
            self.periodic_compact(now);
            self.auto_promote(now);
            self.lease_checkpoints(now);
        } else {
            self.compact_samples.clear();
        }
        // 太久没被应用的读（主副本换了）
        if self.reads.len() > 10_000 {
            for (_, v) in self.reads.drain() {
                for (tx, tag) in v {
                    let _ = tx.send((tag, Err("etcdserver: request timed out".into())));
                }
            }
        }
        if self.raft.leader == 0 && !self.reads.is_empty() {
            for (_, v) in self.reads.drain() {
                for (tx, tag) in v {
                    let _ = tx.send((tag, Err("etcdserver: leader changed".into())));
                }
            }
        }
    }

    /// 刚当上主副本：所有租约从现在起重新计时（和 etcd 一样，旧主副本那里的倒计时不算），有检查点的
    /// 租约从检查点记的剩余时间接着倒数（etcd 的 remainingTTL）。选上以后马上做（不等下一个 tick），
    /// 免得刚选上的时候 TimeToLive 回旧的数。
    fn check_leadership(&mut self) {
        let is_leader = self.raft.role == Role::Leader;
        if is_leader && !self.was_leader {
            let now = Instant::now();
            let m = self.shared.mvcc.read().unwrap();
            let mut e = self.shared.lease_expiry.lock().unwrap();
            for l in m.leases.values() {
                let left = if l.remaining > 0 { l.remaining } else { l.ttl };
                e.insert(l.id, now + Duration::from_secs(left.max(1) as u64));
            }
            self.revoking.clear();
            self.next_checkpoint = now;
        }
        self.was_leader = is_leader;
    }

    /// 提一条 Normal 的操作（不等回答）
    fn propose_op(&mut self, op: Op) {
        self.next_req = self.next_req.wrapping_add(1);
        let mut w = W::new();
        w.b.extend_from_slice(&self.next_req.to_le_bytes());
        op.encode(&mut w);
        let _ = self.raft.propose(vec![(Kind::Normal, w.b)]);
    }

    /// `--auto-compaction-mode periodic`（etcd 的 Periodic 压缩器）：每 retention/10（最多 6 分钟）记一次
    /// 当前修订号，留 retention 那么长；每 retention（最多 1 小时）把最早记下的那个修订号压缩掉。
    fn periodic_compact(&mut self, now: Instant) {
        let Some(period) = *self.shared.ext.periodic_compaction.lock().unwrap() else {
            return;
        };
        let interval = period.min(Duration::from_secs(3600));
        let sample = (interval / 10).max(self.cfg.tick);
        if now >= self.next_sample {
            let rev = self.shared.mvcc.read().unwrap().rev;
            self.compact_samples.push_back((now, rev));
            self.next_sample = now + sample;
            // 只要 retention 以内的样本，再加一个刚好超过的（那就是要压缩到的修订号）
            while self.compact_samples.len() > 1
                && now.duration_since(self.compact_samples[1].0) >= period
            {
                self.compact_samples.pop_front();
            }
        }
        if now.duration_since(self.last_compact) < interval {
            return;
        }
        let Some(&(t, rev)) = self.compact_samples.front() else {
            return;
        };
        if now.duration_since(t) < period {
            return;
        }
        self.last_compact = now;
        let cur = self.shared.mvcc.read().unwrap().compact_rev;
        if rev > cur {
            eprintln!("[akv] periodic compaction to revision {rev} (retention {period:?})");
            self.propose_op(Op::Compact(rev));
        }
    }

    /// 租约检查点：每个间隔把每个租约还剩几秒提交进日志（只提交比 TTL 短了的），换了主副本以后新的
    /// 主副本从这里接着倒数，不再从头计时。
    fn lease_checkpoints(&mut self, now: Instant) {
        let Some(every) = *self.shared.ext.lease_checkpoint.lock().unwrap() else {
            return;
        };
        if now < self.next_checkpoint {
            return;
        }
        self.next_checkpoint = now + every;
        let cps: Vec<(i64, i64)> = {
            let m = self.shared.mvcc.read().unwrap();
            let e = self.shared.lease_expiry.lock().unwrap();
            m.leases
                .values()
                .filter_map(|l| {
                    let left = e.get(&l.id)?.saturating_duration_since(now);
                    let secs = left.as_secs_f64().ceil() as i64;
                    (secs > 0 && secs < l.ttl && secs != l.remaining).then_some((l.id, secs))
                })
                .take(1000)
                .collect()
        };
        if !cps.is_empty() {
            self.propose_op(Op::LeaseCheckpoint(cps));
        }
    }

    /// 自动提升 learner：主副本看到 learner 追上了（etcd 的 90%）就提一个配置变更把它变成投票成员。
    fn auto_promote(&mut self, now: Instant) {
        if !self
            .shared
            .ext
            .auto_promote
            .load(std::sync::atomic::Ordering::Relaxed)
            || self.raft.pending_conf()
        {
            return;
        }
        let me = self.raft.last_index();
        let ready: Vec<Id> = self
            .members
            .values()
            .filter(|m| m.learner)
            .filter(|m| {
                self.raft
                    .prs
                    .get(&m.id)
                    .is_some_and(|p| p.matched > 0 && learner_ready(p.matched, me))
            })
            .map(|m| m.id)
            .collect();
        for id in ready {
            if self
                .promoting
                .get(&id)
                .is_some_and(|t| now.duration_since(*t) < Duration::from_secs(5))
            {
                continue;
            }
            self.promoting.insert(id, now);
            eprintln!("[akv] learner {id:x} caught up: promoting it to a voter");
            self.next_req = self.next_req.wrapping_add(1);
            let cc = ConfChange {
                change: Change::AddVoter,
                id,
                ctx: self.next_req.to_le_bytes().to_vec(),
            };
            let _ = self.raft.propose(vec![(Kind::Conf, cc.encode())]);
            return; // 一次一个
        }
    }

    fn ready(&mut self) -> std::io::Result<()> {
        let t0 = Instant::now();
        let mut rd = self.raft.ready();
        let t1 = Instant::now();
        // 主副本的复制消息先发（和自己写盘并行）
        self.snaps_sent += rd
            .msgs
            .iter()
            .chain(&rd.msgs_after_persist)
            .filter(|m| m.snapshot.is_some())
            .count() as u64;
        self.transport.send(std::mem::take(&mut rd.msgs));
        let t2 = Instant::now();
        if let Some(s) = &rd.snapshot {
            self.wal.save_snapshot(s, self.raft.hard_state(), &[])?;
            let (m, mem) = decode_state(&s.data).map_err(std::io::Error::other)?;
            *self.shared.mvcc.write().unwrap() = m;
            self.set_members(mem);
            self.snaps_installed += 1;
        }
        self.wal.save(rd.hard_state, &rd.entries)?;
        let t3 = Instant::now();
        self.transport
            .send(std::mem::take(&mut rd.msgs_after_persist));
        if !rd.committed.is_empty() {
            self.apply(&rd.committed);
        }
        let t4 = Instant::now();
        if let Some(p) = self.prof.as_mut() {
            p.ready += t1 - t0;
            p.send += t2 - t1;
            p.wal += t3 - t2;
            p.apply += t4 - t3;
            p.readies += 1;
            p.entries += rd.entries.len() as u64;
            p.applied += rd.committed.len() as u64;
        }
        for rs in &rd.read_states {
            self.ready_reads.push((rs.index, rs.ctx));
        }
        self.raft.advance(&rd);
        let applied = self.raft.applied;
        let reads = &mut self.reads;
        self.ready_reads.retain(|(idx, ctx)| {
            if *idx <= applied {
                if let Some(v) = reads.remove(ctx) {
                    for (tx, tag) in v {
                        let _ = tx.send((tag, Ok(())));
                    }
                }
                false
            } else {
                true
            }
        });
        // 快照和压缩：在后台写文件，写好了再压缩日志（不停下事件循环）
        if !self.snapshotting
            && (self.raft.applied >= self.raft.snap_index + self.cfg.snapshot_count
                || (self.raft.snap_wanted && self.raft.applied > self.raft.snap_index))
        {
            self.snapshot();
        }
        self.check_leadership();
        self.update_status();
        Ok(())
    }

    fn snapshot(&mut self) {
        let applied = self.raft.applied;
        let data = encode_state(&self.shared.mvcc.read().unwrap(), &self.members);
        let term = self.raft.term_at(applied).unwrap_or(self.raft.term);
        let s = Snapshot {
            index: applied,
            term,
            conf: self.raft.conf.clone(),
            data,
        };
        self.snapshotting = true;
        let dir = self.cfg.data_dir.clone();
        let no_sync = self.cfg.no_sync;
        let input = self.shared.input.clone();
        std::thread::spawn(
            move || match crate::wal::write_snapshot_file(&dir, &s, no_sync) {
                Ok(()) => {
                    let _ = input.send(Input::SnapSaved {
                        index: s.index,
                        term: s.term,
                        data: s.data,
                    });
                }
                Err(e) => {
                    eprintln!("[akv] snapshot write failed: {e}; exiting");
                    std::process::exit(1);
                }
            },
        );
    }

    fn apply(&mut self, ents: &[Entry]) {
        let mut answers: Vec<(u64, WriteResult)> = Vec::new();
        let mut all_events: Vec<(i64, Vec<Event>)> = Vec::new();
        let mut lease_updates: Vec<(i64, Option<i64>)> = Vec::new();
        {
            let mut m = self.shared.mvcc.write().unwrap();
            m.track_events = self
                .shared
                .watchers
                .load(std::sync::atomic::Ordering::SeqCst)
                > 0;
            for e in ents {
                match e.kind {
                    Kind::Normal => {
                        if e.data.len() < 8 {
                            continue; // 主副本上任的空条目
                        }
                        let id = u64::from_le_bytes(e.data[..8].try_into().unwrap());
                        let op = match Op::decode(&mut R::new(&e.data[8..])) {
                            Ok(op) => op,
                            Err(err) => {
                                answers.push((id, Err(format!("bad entry: {err}"))));
                                continue;
                            }
                        };
                        if let Op::MemberUpdate { id: mid, peer } = &op {
                            if let Some(mem) = self.members.get_mut(mid) {
                                mem.peer = peer.clone();
                                if *mid != self.cfg.id {
                                    self.transport.remove(*mid);
                                    self.transport.add(*mid, peer.clone());
                                }
                            }
                        }
                        let (r, events) = m.apply(&op);
                        if let (Op::Auth(a), Ok(_)) = (&op, &r) {
                            let mut t = self.shared.ext.tokens.lock().unwrap();
                            match a {
                                crate::auth::AuthOp::Authenticate { name, token } => {
                                    t.insert(
                                        token.clone(),
                                        (name.clone(), m.auth.revision, Instant::now() + TOKEN_TTL),
                                    );
                                }
                                crate::auth::AuthOp::Disable => t.clear(),
                                crate::auth::AuthOp::UserDelete(n)
                                | crate::auth::AuthOp::UserChangePassword { name: n, .. } => {
                                    t.retain(|_, (u, _, _)| u != n)
                                }
                                _ => {}
                            }
                        }
                        match (&op, &r) {
                            (Op::LeaseGrant { id, ttl }, Ok(_)) => {
                                lease_updates.push((*id, Some(*ttl)))
                            }
                            (Op::LeaseRevoke(id), _) => lease_updates.push((*id, None)),
                            _ => {}
                        }
                        if !events.is_empty() {
                            all_events.push((m.rev, events));
                        }
                        answers.push((
                            id,
                            r.map(|a| (a, m.rev)).map_err(|e: KvError| e.to_string()),
                        ));
                    }
                    Kind::Conf => {
                        let Ok(cc) = ConfChange::decode(&e.data) else {
                            continue;
                        };
                        let (rid, ctx) = if cc.ctx.len() >= 8 {
                            (
                                u64::from_le_bytes(cc.ctx[..8].try_into().unwrap()),
                                cc.ctx[8..].to_vec(),
                            )
                        } else {
                            (0, Vec::new())
                        };
                        self.raft.apply_conf(&cc);
                        match cc.change {
                            Change::Remove => {
                                self.members.remove(&cc.id);
                                self.transport.remove(cc.id);
                            }
                            Change::AddLearner | Change::AddVoter => {
                                let learner = !self.raft.conf.voters.contains(&cc.id);
                                let mem = if ctx.is_empty() {
                                    self.members.get(&cc.id).cloned().map(|mut x| {
                                        x.learner = learner;
                                        x
                                    })
                                } else {
                                    Some(Member::decode(cc.id, &ctx, learner))
                                };
                                if let Some(mem) = mem {
                                    if cc.id != self.cfg.id {
                                        self.transport.add(cc.id, mem.peer.clone());
                                    }
                                    self.members.insert(cc.id, mem);
                                }
                            }
                        }
                        if let Some((tx, _)) = self.conf_waiters.remove(&rid) {
                            let _ = tx.send(Ok(()));
                        }
                    }
                }
            }
        }
        if !lease_updates.is_empty() {
            let now = Instant::now();
            let mut ex = self.shared.lease_expiry.lock().unwrap();
            for (id, ttl) in lease_updates {
                match ttl {
                    Some(t) => {
                        ex.insert(id, now + Duration::from_secs(t.max(1) as u64));
                    }
                    None => {
                        ex.remove(&id);
                        self.revoking.remove(&id);
                    }
                }
            }
        }
        if !all_events.is_empty() {
            let mut hub = self.shared.watch.lock().unwrap();
            for (rev, evs) in &all_events {
                hub.dispatch(*rev, evs);
            }
        }
        for (id, r) in answers {
            if let Some(w) = self.waiters.remove(&id) {
                let _ = w.tx.send((w.tag, r));
            }
        }
    }

    fn set_members(&mut self, mem: BTreeMap<Id, Member>) {
        for id in self.members.keys().copied().collect::<Vec<_>>() {
            if !mem.contains_key(&id) {
                self.transport.remove(id);
            }
        }
        for m in mem.values() {
            if m.id != self.cfg.id {
                self.transport.add(m.id, m.peer.clone());
            }
        }
        self.members = mem;
    }

    fn update_status(&mut self) {
        let mut st = self.shared.status.lock().unwrap();
        st.leader = self.raft.leader;
        st.term = self.raft.term;
        st.role = self.raft.role.name();
        st.commit = self.raft.committed;
        st.applied = self.raft.applied;
        st.snap_index = self.raft.snap_index;
        st.last_index = self.raft.last_index();
        st.snapshots_sent = self.snaps_sent;
        st.snapshots_installed = self.snaps_installed;
        st.matched.clear();
        if self.raft.role == Role::Leader {
            st.matched
                .extend(self.raft.prs.iter().map(|(id, p)| (*id, p.matched)));
        }
        if st.members.len() != self.members.len()
            || st
                .members
                .iter()
                .zip(self.members.iter())
                .any(|((a, x), (b, y))| a != b || x.learner != y.learner || x.peer != y.peer)
        {
            st.members = self.members.clone();
        }
    }
}

fn propose_err(e: &ProposeError) -> String {
    match e {
        ProposeError::NoLeader => "etcdserver: no leader".into(),
        ProposeError::Transferring => "etcdserver: leadership transfer in progress".into(),
        ProposeError::ConfPending => {
            "etcdserver: unhealthy cluster (a membership change is pending)".into()
        }
    }
}

/// 从快照恢复（`akv --restore-snapshot`，和 `etcdutl snapshot restore` 一样每个成员各做一次）：
/// 在空的数据目录里写一个位置 1 的 Raft 快照，内容是恢复出来的状态机，成员是 `--initial-cluster`。
pub fn restore_data_dir(cfg: &NodeConfig, m: &Mvcc) -> std::io::Result<()> {
    for sub in ["snap", "wal"] {
        if let Ok(mut d) = std::fs::read_dir(cfg.data_dir.join(sub)) {
            if d.next().is_some() {
                return Err(std::io::Error::other(format!(
                    "data dir {} is not empty",
                    cfg.data_dir.display()
                )));
            }
        }
    }
    std::fs::create_dir_all(cfg.data_dir.join("snap"))?;
    std::fs::create_dir_all(cfg.data_dir.join("wal"))?;
    let mut members = BTreeMap::new();
    let mut conf = ConfState::default();
    for (id, (peer, client)) in &cfg.initial {
        conf.voters.insert(*id);
        members.insert(
            *id,
            Member {
                id: *id,
                name: format!("m{id}"),
                peer: peer.clone(),
                client: client.clone(),
                learner: false,
            },
        );
    }
    let s = Snapshot {
        index: 1,
        term: 1,
        conf,
        data: encode_state(m, &members),
    };
    crate::wal::write_snapshot_file(&cfg.data_dir, &s, cfg.no_sync)
}

/// 快照里的状态机：MVCC 和成员表。
fn encode_state(m: &Mvcc, members: &BTreeMap<Id, Member>) -> Vec<u8> {
    let mut w = W::new();
    w.u(members.len() as u64);
    for mem in members.values() {
        w.u(mem.id).bool(mem.learner).bytes(&mem.encode());
    }
    w.bytes(&m.snapshot());
    w.b
}

fn decode_state(b: &[u8]) -> Result<(Mvcc, BTreeMap<Id, Member>), String> {
    let mut r = R::new(b);
    let mut members = BTreeMap::new();
    for _ in 0..r.u()? {
        let id = r.u()?;
        let learner = r.bool()?;
        let enc = r.vec()?;
        members.insert(id, Member::decode(id, &enc, learner));
    }
    let m = Mvcc::restore(r.bytes()?)?;
    Ok((m, members))
}

// ------------------------------------------------------------------ 给客户端线程用的

type Chan<T> = (Reply<T>, Receiver<(u64, T)>);

thread_local! {
    // 每个客户端线程一对复用的通道（不用每个请求建一个）
    static WRITE_CH: std::cell::RefCell<Option<Chan<WriteResult>>> = const { std::cell::RefCell::new(None) };
    static READ_CH: std::cell::RefCell<Option<Chan<Result<(), String>>>> = const { std::cell::RefCell::new(None) };
    static TAG: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

fn wait_tagged<T>(rx: &Receiver<(u64, T)>, tag: u64, timeout: Duration) -> Option<T> {
    let end = Instant::now() + timeout;
    loop {
        let left = end.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok((t, v)) if t == tag => return Some(v),
            Ok(_) => continue, // 以前超时的请求的回答
            Err(_) => return None,
        }
    }
}

impl Shared {
    pub fn write(&self, op: Op) -> WriteResult {
        let tag = TAG.with(|t| {
            t.set(t.get() + 1);
            t.get()
        });
        WRITE_CH.with(|c| {
            let mut c = c.borrow_mut();
            let (tx, rx) = c.get_or_insert_with(mpsc::channel);
            self.input
                .send(Input::Propose {
                    op,
                    tx: tx.clone(),
                    tag,
                })
                .map_err(|_| "etcdserver: server stopped".to_string())?;
            wait_tagged(rx, tag, REQUEST_TIMEOUT + Duration::from_secs(1))
                .unwrap_or_else(|| Err("etcdserver: request timed out".into()))
        })
    }

    /// 提交一个写请求，不等结果：回答（标签 0）以后从返回的通道里来。
    /// 同一个线程先后提交的请求按提交的顺序进日志。
    pub fn propose_async(&self, op: Op) -> Result<Receiver<(u64, WriteResult)>, String> {
        let (tx, rx) = mpsc::channel();
        self.input
            .send(Input::Propose { op, tx, tag: 0 })
            .map_err(|_| "etcdserver: server stopped".to_string())?;
        Ok(rx)
    }

    /// 线性一致读的屏障。
    pub fn read_barrier(&self) -> Result<(), String> {
        self.read_barrier_within(REQUEST_TIMEOUT)
    }

    /// 线性一致读的屏障，最多等 `timeout`。
    pub fn read_barrier_within(&self, timeout: Duration) -> Result<(), String> {
        let tag = TAG.with(|t| {
            t.set(t.get() + 1);
            t.get()
        });
        READ_CH.with(|c| {
            let mut c = c.borrow_mut();
            let (tx, rx) = c.get_or_insert_with(mpsc::channel);
            self.input
                .send(Input::Read {
                    tx: tx.clone(),
                    tag,
                })
                .map_err(|_| "etcdserver: server stopped".to_string())?;
            wait_tagged(rx, tag, timeout)
                .unwrap_or_else(|| Err("etcdserver: request timed out".into()))
        })
    }

    pub fn conf(&self, cc: ConfChange) -> Result<(), String> {
        let (tx, rx) = mpsc::channel();
        self.input
            .send(Input::Conf { cc, tx })
            .map_err(|_| "etcdserver: server stopped".to_string())?;
        rx.recv_timeout(REQUEST_TIMEOUT + Duration::from_secs(1))
            .unwrap_or_else(|_| Err("etcdserver: request timed out".into()))
    }

    pub fn transfer(&self, to: Id) -> Result<(), String> {
        let (tx, rx) = mpsc::channel();
        self.input
            .send(Input::Transfer { to, tx })
            .map_err(|_| "etcdserver: server stopped".to_string())?;
        rx.recv_timeout(REQUEST_TIMEOUT + Duration::from_secs(1))
            .unwrap_or_else(|_| Err("etcdserver: request timed out".into()))
    }

    pub fn status(&self) -> Status {
        let mut s = self.status.lock().unwrap().clone();
        s.db_keys = self.mvcc.read().unwrap().key_count();
        s
    }

    pub fn member_change(
        &self,
        change: Change,
        id: Id,
        mem: Option<&Member>,
    ) -> Result<(), String> {
        let ctx = mem.map(|m| m.encode()).unwrap_or_default();
        self.conf(ConfChange { change, id, ctx })
    }

    pub fn conf_state(&self) -> ConfState {
        let st = self.status.lock().unwrap();
        let mut c = ConfState::default();
        for m in st.members.values() {
            if m.learner {
                c.learners.insert(m.id);
            } else {
                c.voters.insert(m.id);
            }
        }
        c
    }
}

/// 按副本地址算出成员编号（和 etcd 一样由地址决定，FNV-1a）。
pub fn member_id(peer: &str) -> Id {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in peer.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    (h & 0x7fff_ffff_ffff_ffff).max(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::raft::MsgType;

    #[test]
    fn big_snapshots_go_in_chunks_and_arrive_whole() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap().to_string();
        let (tx, rx) = mpsc::channel::<Input>();
        std::thread::spawn(move || peer_listener(l, "tok".into(), None, tx));
        let data: Vec<u8> = (0..300_000u32).map(|i| (i * 7 % 251) as u8).collect();
        let mut m = Msg::new(MsgType::Snap, 2);
        m.from = 1;
        m.term = 3;
        m.snapshot = Some(Snapshot {
            index: 42,
            term: 3,
            conf: Default::default(),
            data: data.clone(),
        });
        let (bytes, n) = send_snapshot(&addr, "tok", None, m, 4096).unwrap();
        assert_eq!((bytes, n), (300_000, 74));
        let Input::Msg(got) = rx.recv_timeout(Duration::from_secs(5)).unwrap() else {
            panic!("not a message")
        };
        let s = got.snapshot.unwrap();
        assert_eq!((got.from, s.index, s.term), (1, 42, 3));
        assert!(s.data == data, "the snapshot data arrive whole");
        // 令牌不对的连接收不到
        let mut m = Msg::new(MsgType::Snap, 2);
        m.snapshot = Some(Snapshot::default());
        let _ = send_snapshot(&addr, "wrong", None, m, 4096);
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
    }
}
