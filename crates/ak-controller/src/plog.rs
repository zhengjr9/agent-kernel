//! `--data-dir` 的增量持久化：基础快照 `state.json` 加一个只往后追加的改动日志 `state.log`。
//!
//! 以前每秒把整个状态序列化一遍、和上次写的比较、有变化就整个重写 `state.json`；状态有几 MB 时每秒都要
//! 序列化几 MB。现在每秒只取 `Ch::Log` 那一份记下的改动（`track.rs`、`fieldtrack.rs`：哪些对象、Pod 的
//! 哪些成员可能改了），只序列化这些，和上次写下的内容的哈希比较，真的变了的写成一条日志记录追加到
//! `state.log`，fsync 以后才算落盘（`persist::flush` 也是追加一条）。日志长到比基础快照大（至少 1 MiB）或者
//! 离上次压缩十分钟以上时压缩：整个状态写成新的 `state.json`，日志清空。
//!
//! 日志的格式：头 24 字节（`AKSTLOG1`、基础快照的长度 u64、基础快照的 CRC32C u32、头本身的 CRC32C u32），
//! 后面每条记录是长度 u32、CRC32C u32 和内容（小端）。内容是一个 JSON 数组，每项一个改动：
//! - `["P", 字段, 值]`：普通字段整个换掉；
//! - `["E", 字段, 键, 对象]`：放进（或替换）一个对象；`["D", 字段, 键]`：删掉一个对象；
//! - `["M", 字段, 键, {成员: 值, …}]`：只换掉对象的几个顶层成员（Pod 的状态变了）；
//! - `["I", 字段, 键, 身份, 元素或 null]`：只换掉对象的一个元素（一个 CRD 下的一个自定义对象）。
//!
//! 崩溃安全：
//! - 追加到一半崩溃：最后一条记录不完整或 CRC 不对，启动时从那里截掉，前面的照样用；
//! - 日志的头记着它跟着哪个基础快照（长度和 CRC32C）。压缩时先写好新快照和新的空日志（各自的临时文件，
//!   fsync），再先换快照、后换日志（rename，再 fsync 目录）。在两次 rename 之间崩溃时，新快照配的是旧日志，
//!   头对不上，旧日志就不用（新快照里已经有它的全部内容）；
//! - 启动时读完快照和日志以后马上压缩一次，之后从干净的日志开始。
//!
//! 恢复时快照照旧整个 `persist::restore`，日志里的改动和高可用的跟随者一样一个对象一个对象地放
//! （`persist::FIELDS` 的 `put` / `del` / `put_item`；`M` 是把对象现在的样子改掉那几个成员再放）。
//! 交叉检查（`AKD_PERSIST_CHECK=1`，单元测试里总是开着）：每追加一条，都从磁盘上的快照和日志恢复一份，
//! 和按现在的整个状态恢复的结果比较，不一样时报 `CHECK FAILED` 并马上压缩。
use crate::json::{self, Json, Obj};
use crate::persist::{Ch, Elems, Kind, FIELDS};
use crate::state::State;
use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::hash::{Hash, Hasher};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const MAGIC: &[u8; 8] = b"AKSTLOG1";
const HEADER: usize = 24;
/// 日志至少长到这么大才压缩
const COMPACT_MIN: u64 = 1 << 20;
/// 日志里有东西、离上次压缩这么久时压缩
const COMPACT_EVERY: Duration = Duration::from_secs(600);
/// 一条记录最长（读的时候比这个长的当作坏了）
const MAX_RECORD: u32 = 1 << 30;

pub fn log_file(dir: &Path) -> PathBuf {
    dir.join("state.log")
}

/// 内容的哈希（两个不同种子的 SipHash，128 位）：只用来判断“和上次写下的一样”
type H = (u64, u64);

fn hash(s: &str) -> H {
    let mut a = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut a);
    let mut b = std::collections::hash_map::DefaultHasher::new();
    0x9e37_79b9_7f4a_7c15u64.hash(&mut b);
    s.hash(&mut b);
    (a.finish(), b.finish())
}

/// 一个对象上次写下的样子
enum OC {
    Whole(H),
    /// 按顶层成员记（Pod）：成员 → 哈希，按顺序
    Parts(Vec<(String, H)>),
    /// 写下的是某几个元素（`I`），整个对象的哈希不知道了：下次整个给出来时总是写
    Unknown,
}

enum FC {
    Plain(H),
    Keyed(HashMap<String, OC>),
}

/// 计数（`/metrics` 的 `ak_persist_*`）
static RECORDS: AtomicU64 = AtomicU64::new(0);
static RECORD_BYTES: AtomicU64 = AtomicU64::new(0);
static COMPACTIONS: AtomicU64 = AtomicU64::new(0);
static LOG_BYTES: AtomicU64 = AtomicU64::new(0);
static CHECK_BAD: AtomicU64 = AtomicU64::new(0);
static CHECK_RUNS: AtomicU64 = AtomicU64::new(0);

pub struct Writer {
    dir: PathBuf,
    file: File,
    /// 基础快照的大小
    base_len: u64,
    /// 日志现在的长度（包括头）
    log_len: u64,
    compacted: Instant,
    cache: HashMap<&'static str, FC>,
    /// 写失败过：下次整个压缩（记下的改动已经取走了）
    broken: bool,
    check: bool,
}

fn check_on() -> bool {
    cfg!(test) || std::env::var("AKD_PERSIST_CHECK").is_ok_and(|v| v == "1")
}

fn header(base: &[u8]) -> [u8; HEADER] {
    let mut h = [0u8; HEADER];
    h[..8].copy_from_slice(MAGIC);
    h[8..16].copy_from_slice(&(base.len() as u64).to_le_bytes());
    h[16..20].copy_from_slice(&ak_kv::codec::crc32c(base).to_le_bytes());
    let c = ak_kv::codec::crc32c(&h[..20]);
    h[20..24].copy_from_slice(&c.to_le_bytes());
    h
}

fn write_file(path: &Path, parts: &[&[u8]]) -> std::io::Result<()> {
    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(path)?;
    for p in parts {
        f.write_all(p)?;
    }
    f.sync_all()
}

fn sync_dir(dir: &Path) {
    if let Ok(d) = File::open(dir) {
        let _ = d.sync_all();
    }
}

fn open_append(path: &Path) -> std::io::Result<File> {
    OpenOptions::new().append(true).open(path)
}

// ------------------------------------------------------------------ 压缩

/// 整个状态：序列化出快照的文本，同时把 `Ch::Log` 那一份记录清掉、记下每个对象的哈希。
/// 文本和 `persist::snapshot` 的一样（单元测试检查）。
fn full_text(s: &mut State, cache: &mut HashMap<&'static str, FC>) -> String {
    cache.clear();
    let mut o = Obj::new();
    for f in FIELDS {
        match &f.kind {
            Kind::Plain { ser, .. } => {
                let v = ser(s);
                cache.insert(f.name, FC::Plain(hash(&v)));
                o = o.raw(f.name, &v);
            }
            Kind::Keyed {
                take, put_member, ..
            } => {
                let e = take(s, true, Ch::Log);
                let mut m = HashMap::with_capacity(e.changed.len());
                let mut texts = Vec::with_capacity(e.changed.len());
                for (k, v) in e.changed {
                    let Some(v) = v else { continue };
                    m.insert(k, remember(&v, put_member.is_some()));
                    texts.push(v);
                }
                cache.insert(f.name, FC::Keyed(m));
                o = o.raw(f.name, &json::arr(texts));
            }
        }
    }
    o.finish()
}

/// 一个整个给出来的对象记下的样子：能按成员放的字段（Pod）按顶层成员记
fn remember(text: &str, by_member: bool) -> OC {
    if by_member {
        if let Some(sp) = crate::ha::split_fast(text) {
            return OC::Parts(sp.parts.iter().map(|(n, v)| (n.clone(), hash(v))).collect());
        }
    }
    OC::Whole(hash(text))
}

impl Writer {
    /// 压缩：整个状态写成新的 `state.json`，日志清空。调用方拿着状态锁时取文本（`full_text`），
    /// 文件在锁外写。
    fn install(
        dir: &Path,
        text: &str,
        cache: HashMap<&'static str, FC>,
    ) -> std::io::Result<Writer> {
        let snap = dir.join("state.json.tmp");
        let log = dir.join("state.log.tmp");
        write_file(&snap, &[text.as_bytes()])?;
        write_file(&log, &[&header(text.as_bytes())])?;
        // 先换快照、后换日志：两次之间崩溃时旧日志的头对不上新快照，不会被用
        std::fs::rename(&snap, crate::persist::state_file(dir))?;
        std::fs::rename(&log, log_file(dir))?;
        sync_dir(dir);
        let file = open_append(&log_file(dir))?;
        COMPACTIONS.fetch_add(1, Ordering::Relaxed);
        LOG_BYTES.store(HEADER as u64, Ordering::Relaxed);
        Ok(Writer {
            dir: dir.to_path_buf(),
            file,
            base_len: text.len() as u64,
            log_len: HEADER as u64,
            compacted: Instant::now(),
            cache,
            broken: false,
            check: check_on(),
        })
    }

    fn should_compact(&self) -> bool {
        self.broken
            || self.log_len > COMPACT_MIN.max(self.base_len)
            || (self.log_len > HEADER as u64 && self.compacted.elapsed() >= COMPACT_EVERY)
    }

    // -------------------------------------------------------------- 改动 → 记录

    /// 取 `Ch::Log` 那一份记下的改动，和上次写下的比较，变了的写成记录的各项（JSON 文本）
    fn delta(&mut self, s: &mut State) -> Vec<String> {
        let mut ops = Vec::new();
        for f in FIELDS {
            let name = f.name;
            match &f.kind {
                Kind::Plain { ser, .. } => {
                    let v = ser(s);
                    let h = hash(&v);
                    if !matches!(self.cache.get(name), Some(FC::Plain(o)) if *o == h) {
                        ops.push(format!("[\"P\",{},{v}]", json::esc(name)));
                        self.cache.insert(name, FC::Plain(h));
                    }
                }
                Kind::Keyed {
                    take,
                    one,
                    put_member,
                    ..
                } => {
                    if !matches!(self.cache.get(name), Some(FC::Keyed(_))) {
                        self.cache.insert(name, FC::Keyed(HashMap::new()));
                    }
                    let Some(FC::Keyed(objs)) = self.cache.get_mut(name) else {
                        continue;
                    };
                    let e: Elems = take(s, false, Ch::Log);
                    let by_member = put_member.is_some();
                    let mut seen = HashSet::new();
                    for (k, v) in e.changed {
                        match v {
                            Some(text) => {
                                if e.all {
                                    seen.insert(k.clone());
                                }
                                whole(&mut ops, objs, name, k, &text, by_member);
                            }
                            None => {
                                if objs.remove(&k).is_some() {
                                    ops.push(format!(
                                        "[\"D\",{},{}]",
                                        json::esc(name),
                                        json::esc(&k)
                                    ));
                                }
                            }
                        }
                    }
                    if e.all {
                        let gone: Vec<String> = objs
                            .keys()
                            .filter(|k| !seen.contains(*k))
                            .cloned()
                            .collect();
                        for k in gone {
                            objs.remove(&k);
                            ops.push(format!("[\"D\",{},{}]", json::esc(name), json::esc(&k)));
                        }
                    }
                    // 只改了几个元素的对象（自定义对象）：已经写下过的对象只写这几个元素
                    for (k, p) in e.partial {
                        if objs.contains_key(&k) {
                            for (id, item) in &p.items {
                                ops.push(format!(
                                    "[\"I\",{},{},{},{}]",
                                    json::esc(name),
                                    json::esc(&k),
                                    json::esc(id),
                                    item.as_deref().unwrap_or("null")
                                ));
                            }
                            objs.insert(k, OC::Unknown);
                            continue;
                        }
                        match one(s, &k) {
                            Some(text) => whole(&mut ops, objs, name, k, &text, by_member),
                            None => {
                                objs.remove(&k);
                            }
                        }
                    }
                    // 按顶层成员给出来的对象（Pod）：只比较、只写序列化了的成员
                    for (k, m) in e.members {
                        if let Some(OC::Parts(old)) = objs.get_mut(&k) {
                            let same_names = old.len() == m.len()
                                && old.iter().zip(&m).all(|((a, _), (b, _))| a == b);
                            if same_names {
                                let mut changed = Obj::new();
                                let mut any = false;
                                for ((_, oh), (n, v)) in old.iter_mut().zip(&m) {
                                    if let Some(v) = v {
                                        let h = hash(v);
                                        if *oh != h {
                                            *oh = h;
                                            changed = changed.raw(n, v);
                                            any = true;
                                        }
                                    }
                                }
                                if any {
                                    ops.push(format!(
                                        "[\"M\",{},{},{}]",
                                        json::esc(name),
                                        json::esc(&k),
                                        changed.finish()
                                    ));
                                }
                                continue;
                            }
                        }
                        let text = crate::persist::join_members(&m).or_else(|| one(s, &k));
                        match text {
                            Some(text) => whole(&mut ops, objs, name, k, &text, by_member),
                            None => {
                                if objs.remove(&k).is_some() {
                                    ops.push(format!(
                                        "[\"D\",{},{}]",
                                        json::esc(name),
                                        json::esc(&k)
                                    ));
                                }
                            }
                        }
                    }
                }
            }
        }
        ops
    }

    /// 把一条记录追加到日志并 fsync
    fn append(&mut self, ops: &[String]) -> std::io::Result<()> {
        let payload = format!("[{}]", ops.join(","));
        let mut rec = Vec::with_capacity(payload.len() + 8);
        rec.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        rec.extend_from_slice(&ak_kv::codec::crc32c(payload.as_bytes()).to_le_bytes());
        rec.extend_from_slice(payload.as_bytes());
        self.file.write_all(&rec)?;
        self.file.sync_data()?;
        self.log_len += rec.len() as u64;
        RECORDS.fetch_add(1, Ordering::Relaxed);
        RECORD_BYTES.fetch_add(rec.len() as u64, Ordering::Relaxed);
        LOG_BYTES.store(self.log_len, Ordering::Relaxed);
        Ok(())
    }
}

/// 一个整个给出来的对象：和上次写下的不一样才写（能按成员比较的、成员和上次一样时只写变了的成员）
fn whole(
    ops: &mut Vec<String>,
    objs: &mut HashMap<String, OC>,
    name: &str,
    k: String,
    text: &str,
    by_member: bool,
) {
    if let Some(sp) = by_member.then(|| crate::ha::split_fast(text)).flatten() {
        let now: Vec<(String, H)> = sp.parts.iter().map(|(n, v)| (n.clone(), hash(v))).collect();
        if let Some(OC::Parts(old)) = objs.get(&k) {
            if old.len() == now.len() && old.iter().zip(&now).all(|(x, y)| x.0 == y.0) {
                let mut changed = Obj::new();
                let mut any = false;
                for ((o, n), (mn, v)) in old.iter().zip(&now).zip(&sp.parts) {
                    if o.1 != n.1 {
                        changed = changed.raw(mn, v);
                        any = true;
                    }
                }
                if any {
                    ops.push(format!(
                        "[\"M\",{},{},{}]",
                        json::esc(name),
                        json::esc(&k),
                        changed.finish()
                    ));
                }
                objs.insert(k, OC::Parts(now));
                return;
            }
        }
        ops.push(format!(
            "[\"E\",{},{},{text}]",
            json::esc(name),
            json::esc(&k)
        ));
        objs.insert(k, OC::Parts(now));
        return;
    }
    let h = hash(text);
    if matches!(objs.get(&k), Some(OC::Whole(o)) if *o == h) {
        return;
    }
    ops.push(format!(
        "[\"E\",{},{},{text}]",
        json::esc(name),
        json::esc(&k)
    ));
    objs.insert(k, OC::Whole(h));
}

// ------------------------------------------------------------------ 恢复

/// 读日志得到的结果
#[derive(Debug, Default)]
pub struct Replayed {
    /// 用上的记录
    pub records: u64,
    /// 日志的尾巴坏了（写到一半崩溃），从这里截掉
    pub torn: bool,
    /// 日志的头对不上基础快照（压缩到一半崩溃），整个没用
    pub stale: bool,
    /// 应用不上的改动（不该有）
    pub failed: u64,
}

/// 把日志里的一条改动放进状态
fn apply_op(s: &mut State, op: &Json) -> Result<(), String> {
    let a = op.arr().ok_or("op is not an array")?;
    let kind = a.first().and_then(Json::str).ok_or("op kind")?;
    let fname = a.get(1).and_then(Json::str).ok_or("op field")?;
    let fd = crate::persist::field(fname).ok_or_else(|| format!("unknown field {fname}"))?;
    match (kind, &fd.kind) {
        ("P", Kind::Plain { put, .. }) => put(s, a.get(2).unwrap_or(&Json::Null)),
        ("E", Kind::Keyed { put, .. }) => put(s, a.get(3).ok_or("object")?),
        ("D", Kind::Keyed { del, .. }) => {
            let k = a.get(2).and_then(Json::str).ok_or("key")?;
            del(s, k);
            Ok(())
        }
        ("M", Kind::Keyed { one, put, .. }) => {
            let k = a.get(2).and_then(Json::str).ok_or("key")?;
            let text = one(s, k).ok_or_else(|| format!("object {fname}/{k} is missing"))?;
            let mut obj = Json::parse(&text)?;
            for (m, v) in a.get(3).and_then(Json::obj).ok_or("members")? {
                obj.set(m, v.clone());
            }
            put(s, &obj)
        }
        (
            "I",
            Kind::Keyed {
                put_item: Some(put_item),
                ..
            },
        ) => {
            let k = a.get(2).and_then(Json::str).ok_or("key")?;
            let id = a.get(3).and_then(Json::str).ok_or("item id")?;
            let item = a.get(4).filter(|v| **v != Json::Null);
            if put_item(s, k, id, item) {
                Ok(())
            } else {
                Err(format!("item {fname}/{k}/{id} does not apply"))
            }
        }
        _ => Err(format!("op {kind} does not fit field {fname}")),
    }
}

/// 基础快照已经恢复进 `s` 以后：读日志、应用里面的改动。坏了的尾巴截掉。
pub fn replay(s: &mut State, dir: &Path, base: &[u8]) -> Replayed {
    let mut r = Replayed::default();
    let path = log_file(dir);
    let Ok(data) = std::fs::read(&path) else {
        return r;
    };
    if data.len() < HEADER || data[..HEADER] != header(base) {
        r.stale = true;
        return r;
    }
    let mut i = HEADER;
    while i < data.len() {
        let ok = data.len() - i >= 8 && {
            let len = u32::from_le_bytes(data[i..i + 4].try_into().unwrap_or_default());
            let crc = u32::from_le_bytes(data[i + 4..i + 8].try_into().unwrap_or_default());
            len <= MAX_RECORD
                && data.len() - i - 8 >= len as usize
                && ak_kv::codec::crc32c(&data[i + 8..i + 8 + len as usize]) == crc
        };
        if !ok {
            r.torn = true;
            break;
        }
        let len = u32::from_le_bytes(data[i..i + 4].try_into().unwrap_or_default()) as usize;
        let payload = String::from_utf8_lossy(&data[i + 8..i + 8 + len]);
        match Json::parse(&payload) {
            Ok(j) => {
                for op in j.arr().unwrap_or(&[]) {
                    if let Err(e) = apply_op(s, op) {
                        r.failed += 1;
                        eprintln!("[persist] {}: a change does not apply: {e}", path.display());
                    }
                }
            }
            Err(e) => {
                r.failed += 1;
                eprintln!("[persist] {}: a record does not parse: {e}", path.display());
            }
        }
        r.records += 1;
        i += 8 + len;
    }
    if r.torn {
        // 截掉坏了的尾巴（马上就会压缩；压缩失败时接着往后追加也不会接在坏数据后面）
        if let Ok(f) = OpenOptions::new().write(true).open(&path) {
            let _ = f.set_len(i as u64);
            let _ = f.sync_all();
        }
    }
    crate::netpol::sync_ns_labels(s);
    r
}

/// 从磁盘上的快照和日志恢复一份状态（检查用）
fn load_fresh(dir: &Path) -> Result<State, String> {
    let base = std::fs::read(crate::persist::state_file(dir)).map_err(|e| e.to_string())?;
    let mut s = State::default();
    crate::persist::restore(&mut s, &String::from_utf8_lossy(&base))?;
    let r = replay(&mut s, dir, &base);
    if r.stale || r.torn || r.failed > 0 {
        return Err(format!("log: {r:?}"));
    }
    Ok(s)
}

// ------------------------------------------------------------------ 每秒一次

/// 写日志的一方（后台线程和 `flush` 共用；拿着它的锁时不会有别人写文件）
static WRITER: std::sync::Mutex<Option<Writer>> = std::sync::Mutex::new(None);

/// 启动时：基础快照和日志恢复完以后马上压缩一次（日志从空的开始），之后的改动追加
pub fn start(st: &crate::Shared, dir: &Path) -> std::io::Result<()> {
    let mut w = WRITER.lock().unwrap_or_else(|e| e.into_inner());
    compact(&mut w, st, dir)
}

fn compact(w: &mut Option<Writer>, st: &crate::Shared, dir: &Path) -> std::io::Result<()> {
    let (text, cache) = {
        let mut s = st.lock().unwrap();
        crate::rv::sync(&mut s);
        let mut cache = HashMap::new();
        let text = full_text(&mut s, &mut cache);
        (text, cache)
    };
    *w = None;
    *w = Some(Writer::install(dir, &text, cache)?);
    Ok(())
}

/// 把到现在为止的改动落盘：追加一条记录（没有改动时什么都不写），该压缩时压缩。写盘失败时返回错误
/// （下一次整个压缩）。
pub fn step(st: &crate::Shared, dir: &Path) -> std::io::Result<()> {
    let mut g = WRITER.lock().unwrap_or_else(|e| e.into_inner());
    step_in(&mut g, st, dir).map(|_| ())
}

/// 一次 `step` 做了什么（测试用）
#[derive(Debug, Default, PartialEq)]
pub struct Stepped {
    pub compacted: bool,
    /// 追加的记录里有几项改动
    pub ops: usize,
    /// 交叉检查的结果（开着检查、追加了记录时）
    pub check: Option<bool>,
}

fn step_in(g: &mut Option<Writer>, st: &crate::Shared, dir: &Path) -> std::io::Result<Stepped> {
    if g.as_ref().is_none_or(Writer::should_compact) {
        compact(g, st, dir)?;
        return Ok(Stepped {
            compacted: true,
            ..Default::default()
        });
    }
    let Some(w) = g.as_mut() else {
        return Ok(Stepped::default());
    };
    let (ops, want) = {
        let mut s = st.lock().unwrap();
        crate::rv::sync(&mut s);
        let ops = w.delta(&mut s);
        let want = (w.check && !ops.is_empty()).then(|| crate::persist::snapshot(&s));
        (ops, want)
    };
    let mut out = Stepped {
        ops: ops.len(),
        ..Default::default()
    };
    if ops.is_empty() {
        return Ok(out);
    }
    if let Err(e) = w.append(&ops) {
        w.broken = true;
        return Err(e);
    }
    if let Some(want) = want {
        CHECK_RUNS.fetch_add(1, Ordering::Relaxed);
        let mut fresh = State::default();
        let want =
            crate::persist::restore(&mut fresh, &want).map(|_| crate::persist::snapshot(&fresh));
        let got = load_fresh(&w.dir).map(|s| crate::persist::snapshot(&s));
        let ok = want.is_ok() && want == got;
        out.check = Some(ok);
        if !ok {
            CHECK_BAD.fetch_add(1, Ordering::Relaxed);
            eprintln!(
                "[persist] CHECK FAILED: {} plus {} does not restore to the current state; compacting",
                crate::persist::state_file(&w.dir).display(),
                log_file(&w.dir).display()
            );
            w.broken = true;
        }
    }
    Ok(out)
}

/// Prometheus 文本格式的计数（接在 `/metrics` 后面）
pub fn metrics() -> String {
    let mut o = String::new();
    let mut one = |name: &str, kind: &str, help: &str, v: u64| {
        o.push_str(&format!(
            "# HELP {name} {help}\n# TYPE {name} {kind}\n{name} {v}\n"
        ));
    };
    one(
        "ak_persist_log_records_total",
        "counter",
        "Records appended to the --data-dir state log.",
        RECORDS.load(Ordering::Relaxed),
    );
    one(
        "ak_persist_log_record_bytes_total",
        "counter",
        "Bytes appended to the --data-dir state log.",
        RECORD_BYTES.load(Ordering::Relaxed),
    );
    one(
        "ak_persist_compactions_total",
        "counter",
        "Times the state log was compacted into a new state.json.",
        COMPACTIONS.load(Ordering::Relaxed),
    );
    one(
        "ak_persist_log_bytes",
        "gauge",
        "Current size of the state log.",
        LOG_BYTES.load(Ordering::Relaxed),
    );
    if check_on() {
        one(
            "ak_persist_check_runs_total",
            "counter",
            "State log cross-checks run (AKD_PERSIST_CHECK=1).",
            CHECK_RUNS.load(Ordering::Relaxed),
        );
        one(
            "ak_persist_check_failures_total",
            "counter",
            "State log cross-checks that did not match the current state.",
            CHECK_BAD.load(Ordering::Relaxed),
        );
    }
    o
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ha::tests::{call, mutate};

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ak-plog-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    const CRD: &str = r#"{"apiVersion":"apiextensions.k8s.io/v1","kind":"CustomResourceDefinition",
      "metadata":{"name":"widgets.example.com"},
      "spec":{"group":"example.com","scope":"Namespaced",
        "names":{"plural":"widgets","singular":"widget","kind":"Widget"},
        "versions":[{"name":"v1","served":true,"storage":true,
          "schema":{"openAPIV3Schema":{"type":"object","x-kubernetes-preserve-unknown-fields":true}}}]}}"#;

    fn seeded() -> crate::Shared {
        let st = crate::new_state();
        {
            let mut s = st.lock().unwrap();
            crate::storage::bootstrap(&mut s);
            crate::auth::bootstrap(&mut s);
        }
        assert_eq!(
            call(
                &st,
                "POST",
                "/apis/apiextensions.k8s.io/v1/customresourcedefinitions",
                CRD
            ),
            201
        );
        st
    }

    /// 从磁盘上恢复的状态（和 akd 启动时一样：快照 + 日志）
    fn reload(dir: &Path) -> String {
        let base = std::fs::read(crate::persist::state_file(dir)).unwrap();
        let mut s = State::default();
        crate::persist::restore(&mut s, &String::from_utf8_lossy(&base)).unwrap();
        let r = replay(&mut s, dir, &base);
        assert_eq!(r.failed, 0, "{r:?}");
        crate::persist::snapshot(&s)
    }

    fn restored(snap: &str) -> String {
        let mut s = State::default();
        crate::persist::restore(&mut s, snap).unwrap();
        crate::persist::snapshot(&s)
    }

    #[test]
    fn the_compacted_text_is_the_snapshot() {
        let st = seeded();
        let mut rng: u64 = 7;
        for _ in 0..200 {
            rng = rng
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            mutate(&st, (rng >> 33) % 21, (rng >> 13) % 1000);
        }
        let mut s = st.lock().unwrap();
        let mut cache = HashMap::new();
        let text = full_text(&mut s, &mut cache);
        assert_eq!(text, crate::persist::snapshot(&s));
    }

    /// 随机改动状态，每一步追加一条记录：每次交叉检查都通过（磁盘上的快照 + 日志恢复出来的和现在的
    /// 状态一样），只写了改动（记录比整个快照小得多），Pod 只写改了的成员；中途压缩过也一样。
    #[test]
    fn the_log_restores_to_the_current_state() {
        let dir = tmp("random");
        let st = seeded();
        let mut w = None;
        assert!(step_in(&mut w, &st, &dir).unwrap().compacted);
        let mut rng: u64 = 0x2545_f491_4f6c_dd1d;
        let mut rand = move || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };
        let (mut checks, mut ops) = (0, 0);
        for step in 0..400 {
            for _ in 0..(rand() % 4) {
                mutate(&st, rand() % 21, rand() % 1000);
            }
            if step == 200 {
                // 中途压缩一次
                w.as_mut().unwrap().broken = true;
            }
            let r = step_in(&mut w, &st, &dir).unwrap();
            ops += r.ops;
            if let Some(ok) = r.check {
                assert!(ok, "step {step}: the log does not restore to the state");
                checks += 1;
            }
        }
        let snap = crate::persist::snapshot(&st.lock().unwrap());
        assert_eq!(reload(&dir), restored(&snap));
        let log = String::from_utf8_lossy(&std::fs::read(log_file(&dir)).unwrap()).into_owned();
        let log_len = std::fs::metadata(log_file(&dir)).unwrap().len();
        eprintln!(
            "{checks} checks, {ops} changes, log {log_len} bytes, state {} bytes",
            snap.len()
        );
        assert!(checks > 100 && ops > 300, "{checks} checks / {ops} ops");
        // Pod 按成员写：日志里有 M 记录
        assert!(log.contains("[\"M\",\"pods\""), "member records");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 一个服务型 Pod 的状态变了：日志里只有改了的几个成员，没有它的程序
    #[test]
    fn a_pod_status_update_writes_only_its_members() {
        let dir = tmp("member");
        let st = seeded();
        let id = st.lock().unwrap().submit(crate::state::TaskSpec {
            src: format!("\\ big\n{}", ": w \"x\" emit ;\n".repeat(50)),
            fuel: 1000,
            ..Default::default()
        });
        let mut w = None;
        step_in(&mut w, &st, &dir).unwrap();
        let before = std::fs::metadata(log_file(&dir)).unwrap().len();
        {
            let mut s = st.lock().unwrap();
            let t = s.tasks.get_mut(&id).unwrap();
            t.served = 41;
            t.pod_ip = Some("10.1.2.3".into());
        }
        let r = step_in(&mut w, &st, &dir).unwrap();
        assert_eq!(r.check, Some(true));
        let log = std::fs::read(log_file(&dir)).unwrap();
        let rec = String::from_utf8_lossy(&log[before as usize + 8..]);
        assert!(
            rec.contains(r#"{"pod_ip":"10.1.2.3","served":41}"#),
            "{rec}"
        );
        assert!(
            !rec.contains("emit"),
            "the program is not written again: {rec}"
        );
        // 什么都没改时什么都不写（watch 缓存的记录器是进程里共用的，并行跑的别的测试会往里记东西，
        // 所以这里不看 `watchcache` 字段）
        let len = std::fs::metadata(log_file(&dir)).unwrap().len() as usize;
        let r = step_in(&mut w, &st, &dir).unwrap();
        let log = std::fs::read(log_file(&dir)).unwrap();
        let rec = String::from_utf8_lossy(&log[len..]);
        assert!(
            r.ops == 0 || !rec.contains("[\"M\",\"pods\"") && !rec.contains("[\"E\",\"pods\""),
            "{rec}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 崩溃：写到一半的记录截掉，前面的照样用；压缩到一半（新快照、旧日志）时旧日志不用
    #[test]
    fn crashes_lose_at_most_the_unfinished_record() {
        let dir = tmp("crash");
        let st = seeded();
        let ns = "/api/v1/namespaces/default";
        let mut w = None;
        step_in(&mut w, &st, &dir).unwrap();
        call(
            &st,
            "POST",
            &format!("{ns}/configmaps"),
            r#"{"metadata":{"name":"a"},"data":{"k":"1"}}"#,
        );
        step_in(&mut w, &st, &dir).unwrap();
        let after_a = restored(&crate::persist::snapshot(&st.lock().unwrap()));
        let len_a = std::fs::metadata(log_file(&dir)).unwrap().len();
        call(
            &st,
            "POST",
            &format!("{ns}/configmaps"),
            r#"{"metadata":{"name":"b"},"data":{"k":"2"}}"#,
        );
        step_in(&mut w, &st, &dir).unwrap();
        let after_b = restored(&crate::persist::snapshot(&st.lock().unwrap()));
        assert_eq!(reload(&dir), after_b);
        // 最后一条只写了一半
        let full = std::fs::read(log_file(&dir)).unwrap();
        for cut in [len_a as usize + 3, len_a as usize + 8, full.len() - 1] {
            std::fs::write(log_file(&dir), &full[..cut]).unwrap();
            let base = std::fs::read(crate::persist::state_file(&dir)).unwrap();
            let mut s = State::default();
            crate::persist::restore(&mut s, &String::from_utf8_lossy(&base)).unwrap();
            let r = replay(&mut s, &dir, &base);
            assert!(r.torn && r.records == 1, "{r:?}");
            assert_eq!(crate::persist::snapshot(&s), after_a);
            assert_eq!(
                std::fs::metadata(log_file(&dir)).unwrap().len(),
                len_a,
                "the torn tail is cut off"
            );
        }
        // 内容坏了（CRC 不对）也一样
        let mut bad = full.clone();
        let last = bad.len() - 2;
        bad[last] ^= 0x55;
        std::fs::write(log_file(&dir), &bad).unwrap();
        assert_eq!(reload(&dir), after_a);
        // 压缩到一半：新的 state.json 已经换上，日志还是旧的
        std::fs::write(log_file(&dir), &full).unwrap();
        let old_log = full.clone();
        w.as_mut().unwrap().broken = true;
        call(
            &st,
            "POST",
            &format!("{ns}/configmaps"),
            r#"{"metadata":{"name":"c"},"data":{"k":"3"}}"#,
        );
        assert!(step_in(&mut w, &st, &dir).unwrap().compacted);
        let after_c = restored(&crate::persist::snapshot(&st.lock().unwrap()));
        std::fs::write(log_file(&dir), &old_log).unwrap();
        let base = std::fs::read(crate::persist::state_file(&dir)).unwrap();
        let mut s = State::default();
        crate::persist::restore(&mut s, &String::from_utf8_lossy(&base)).unwrap();
        let r = replay(&mut s, &dir, &base);
        assert!(r.stale && r.records == 0, "{r:?}");
        assert_eq!(crate::persist::snapshot(&s), after_c);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// akd 的启动：`persist::load` 读快照和日志、马上压缩；之后的改动接着追加
    #[test]
    fn load_reads_the_log_and_compacts() {
        let dir = tmp("load");
        let st = seeded();
        let mut w = None;
        step_in(&mut w, &st, &dir).unwrap();
        call(
            &st,
            "POST",
            "/api/v1/namespaces/default/configmaps",
            r#"{"metadata":{"name":"kept"},"data":{"k":"v"}}"#,
        );
        step_in(&mut w, &st, &dir).unwrap();
        assert!(!std::fs::read_to_string(crate::persist::state_file(&dir))
            .unwrap()
            .contains("kept"));
        let st2 = crate::new_state();
        assert!(crate::persist::load(&st2, &dir).unwrap());
        let s2 = st2.lock().unwrap();
        assert!(s2
            .configmaps
            .contains_key(&("default".to_string(), "kept".to_string())));
        drop(s2);
        assert!(std::fs::read_to_string(crate::persist::state_file(&dir))
            .unwrap()
            .contains("kept"));
        assert_eq!(
            std::fs::metadata(log_file(&dir)).unwrap().len(),
            HEADER as u64
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 测量：1000 个 ConfigMap、400 个 Pod（一半带 1 KiB 的程序）、一个 CRD 下 1000 个自定义对象时，
    /// 一个 Pod 的状态变了以后落盘一次的时间：以前（整个状态序列化、比较、整个写 `state.json` 并 fsync）
    /// 和现在（只序列化改了的、追加一条记录并 fsync）。
    /// `cargo test -p ak-controller --release -- --ignored bench_persist --nocapture`
    #[test]
    #[ignore]
    fn bench_persist() {
        let dir = tmp("bench");
        let st = seeded();
        {
            let mut s = st.lock().unwrap();
            for i in 0..1000 {
                let meta = crate::state::Meta {
                    name: format!("cm-{i}"),
                    namespace: "default".into(),
                    ..Default::default()
                };
                s.configmaps.insert(
                    ("default".into(), format!("cm-{i}")),
                    crate::k8s::ConfigMap {
                        meta,
                        data: vec![("key".into(), format!("value number {i} with some text"))],
                        created: 1,
                    },
                );
            }
            for i in 0..400 {
                s.submit(crate::state::TaskSpec {
                    src: if i % 2 == 0 {
                        format!("{i} .")
                    } else {
                        format!(
                            "\\ service {i}\n{}",
                            ": handle \"REQUEST\" env@ \"ok \" swap cat emit ;\n".repeat(20)
                        )
                    },
                    fuel: 1000,
                    ..Default::default()
                });
            }
            let crd = "widgets.example.com".to_string();
            for i in 0..1000 {
                let obj = Json::parse(&format!(
                    r#"{{"apiVersion":"example.com/v1","kind":"Widget","metadata":{{"name":"w-{i}","namespace":"default"}},"spec":{{"size":{i},"note":"a custom object with a little text in it"}}}}"#
                ))
                .unwrap();
                s.custom.entry(crd.clone()).or_default().insert(
                    ("default".into(), format!("w-{i}")),
                    crate::crd::CustomObj {
                        obj,
                        created: 1,
                        uid: format!("uid-{i}"),
                        generation: 1,
                        managed: Vec::new(),
                    },
                );
            }
        }
        let mut w = None;
        step_in(&mut w, &st, &dir).unwrap();
        w.as_mut().unwrap().check = false;
        let ids: Vec<u64> = st.lock().unwrap().tasks.keys().copied().collect();
        let n = 200;
        let change = |i: usize| {
            let mut s = st.lock().unwrap();
            let t = s.tasks.get_mut(&ids[(i * 7) % ids.len()]).unwrap();
            t.served += 1;
            t.phase = if i % 2 == 0 {
                crate::state::Phase::Running
            } else {
                crate::state::Phase::Pending
            };
        };
        // 以前：整个序列化，和上次比较，变了就整个写（临时文件 + fsync + rename）
        let mut last = String::new();
        let t0 = Instant::now();
        let mut locked = Duration::ZERO;
        for i in 0..n {
            change(i);
            let l0 = Instant::now();
            let snap = {
                let mut s = st.lock().unwrap();
                crate::rv::sync(&mut s);
                crate::persist::snapshot(&s)
            };
            locked += l0.elapsed();
            if snap != last {
                write_file(&dir.join("old.json.tmp"), &[snap.as_bytes()]).unwrap();
                std::fs::rename(dir.join("old.json.tmp"), dir.join("old.json")).unwrap();
                last = snap;
            }
        }
        let old = t0.elapsed();
        let old_lock = locked;
        // 现在：追加一条记录
        let t0 = Instant::now();
        let mut bytes = 0;
        let before = w.as_ref().unwrap().log_len;
        for i in 0..n {
            change(i);
            let r = step_in(&mut w, &st, &dir).unwrap();
            assert!(!r.compacted && r.ops > 0);
        }
        let new = t0.elapsed();
        bytes += w.as_ref().unwrap().log_len - before;
        // 状态锁里的时间（取改动、序列化）
        let mut locked = Duration::ZERO;
        for i in 0..n {
            change(i);
            let l0 = Instant::now();
            let mut s = st.lock().unwrap();
            crate::rv::sync(&mut s);
            let ops = w.as_mut().unwrap().delta(&mut s);
            locked += l0.elapsed();
            drop(s);
            w.as_mut().unwrap().append(&ops).unwrap();
        }
        eprintln!(
            "BENCHP state {} bytes: whole snapshot {:.0} us per write ({:.0} us under the state lock), \
             incremental log {:.0} us per write ({:.1} us under the state lock, {} bytes per record)",
            last.len(),
            old.as_micros() as f64 / n as f64,
            old_lock.as_micros() as f64 / n as f64,
            new.as_micros() as f64 / n as f64,
            locked.as_micros() as f64 / n as f64,
            bytes / n as u64
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
