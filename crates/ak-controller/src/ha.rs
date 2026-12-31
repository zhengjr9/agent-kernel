//! 控制面高可用：每个 akd 副本里嵌着一个 akv 成员（`ak-kv` crate：etcd 风格的 Raft + MVCC），
//! 控制面的状态存成 akv 里的键，日志里记的是对每个对象的写入和删除。
//!
//! - 键的布局（和 kube-apiserver 把对象存进 etcd 的做法一样，一个对象一个键）：
//!   `/ak/e/<字段>/<对象>` 是列表字段（Pod、ConfigMap、事件……按 `id`、`meta` 的命名空间/名字或 `name`
//!   认身份）里的一个对象，`/ak/f/<字段>` 是其他顶层字段的值（列表字段在这里只记对象的顺序），
//!   `/ak/fields` 是顶层字段的顺序。状态和 `state.json` 是同一格式。
//! - 主副本：状态里要复制的集合都是 `track::Tracked` 表，改对象的地方（API 写请求、控制器、调度器、
//!   节点报告）都通过它的方法改，表就记下改过哪些对象（拿不到 `&mut BTreeMap`，漏记过不了编译）。
//!   提交时（`replicate`）只把记下的对象序列化（`persist::FIELDS` 里每个字段的 `take`），和上次提交
//!   出去的内容（`Tip`：akv 里 `/ak/` 下各个键的文本）比较，变了的写成 Put、没了的写成 Delete，
//!   加了或删了对象时再写一次顺序；计数器之类的小字段每次整段比较。不用每次把整个状态序列化一遍再
//!   比较。拆开存的大对象（见下面 `split`）和上次提交的各部分逐个比较：序列化出来的文本不解析，扫一遍
//!   找顶层成员的边界（`split_fast`），上次的部分记在 `Tip` 里；一个 CRD 的自定义对象是两层都记着改动的
//!   表，只序列化改了的那几个自定义对象、只写它们的元素（`persist::Partial`、`partial_ops`），跟随者也只放
//!   那几个元素（`apply_item`）。刚接手和有事务没提交（重新同步）时整个比较一次。一次请求的改动放进一个事务（一条 Raft
//!   日志），等它提交（多数副本写盘确认）才回复；2 秒内提交不了就回 503（这次写入可能生效也可能不
//!   生效，和 etcd 超时一样）。调度器绑好的 Pod 等包含这次绑定的事务提交以后才把 RUN 发给节点
//!   （`State::held_runs`）。控制器和调度器的其他改动每 200 ms 提交一次。每个事务都带着一个比较：
//!   `/akha/leader` 的值还是这个主副本上任时写的“编号:任期”，所以退位的旧主副本迟到的事务不会覆盖
//!   新主副本的状态。
//! - 每个副本（包括主副本）watch 整个键空间，按修订号顺序把提交的改动应用到“已提交的状态”上。
//!   跟随者的内存状态只改动提交过来的对象（`persist::FIELDS` 里的 `put`/`del`）；修订号接不上
//!   （装了主副本发来的快照）或者键的布局不认识时整个重建。跟随者的内存状态总是已提交的状态。
//!   主副本的内存状态可以跑在已提交的状态前面；退位时丢掉没提交的部分，回到已提交的状态。
//! - 交叉检查（测试里和 `AKD_HA_CHECK=1` 时）：主副本每次提交后把 `Tip` 拼成的状态和整个状态的快照
//!   比较，跟随者每次应用后把内存状态和按已提交的状态整个恢复的结果比较；对不上时记进
//!   `/ha/status` 的 `check`，按整个状态重新同步。
//! - 当选：akv 选出主副本后，akd 先写一次 `/akha/leader`（提交以后，之前任期的日志也都提交并应用了），
//!   再从已提交的状态接手，开始调度和接受节点连接。
//! - 读：主副本用 ReadIndex（向多数副本确认自己还是主副本）后回答，确认不了回 503。
//! - Raft 本身（PreVote、CheckQuorum、流水线复制、批量写盘、快照）都在 akv 里：选举超时 1–2 秒，
//!   心跳 100 ms，每 100 条日志存一次快照并压缩，落后太多的副本收快照。日志和快照在数据目录的
//!   `kv/` 下（WAL 带 CRC，追加后 fsync）。副本之间的连接先发 `--ha-token` 认证。
use crate::json::{Json, Obj};
use crate::state::State;
use crate::Shared;
use ak_kv::mvcc::{
    ApplyResp, Cmp, Compare, DeleteReq, EventType, Op, OpResp, PutReq, RangeReq, ReqOp, Target,
    TxnReq,
};
use ak_kv::node::{Node, NodeConfig, Shared as Kv, WatchMsg, Watcher, WriteResult};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// 控制器和调度器的改动多久提交一次
const HEARTBEAT: Duration = Duration::from_millis(200);
/// learner 确认复制到的位置离提交的位置不超过这么多条就升为投票成员
const PROMOTE_SLACK: u64 = 20;
/// 多久看一次有没有该升的 learner
const PROMOTE_EVERY: Duration = Duration::from_millis(300);
const SYNC_WAIT: Duration = Duration::from_secs(2);
const READ_WAIT: Duration = Duration::from_secs(2);
const TICK: Duration = Duration::from_millis(100);
const ELECTION_TICKS: u32 = 10;
/// 应用了这么多条日志就存一次快照、压缩日志
const SNAPSHOT_COUNT: u64 = 100;
/// MVCC 只留最近这么多个修订号的历史
const RETENTION: i64 = 1000;

const FIELDS_KEY: &str = "/ak/fields";
const LEADER_KEY: &[u8] = b"/akha/leader";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Follower,
    Candidate,
    Leader,
}

impl Role {
    pub fn name(self) -> &'static str {
        match self {
            Role::Follower => "follower",
            Role::Candidate => "candidate",
            Role::Leader => "leader",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Peer {
    pub id: u64,
    /// API 地址（`--api`）
    pub api: String,
    /// 副本之间 Raft 消息的地址
    pub raft: String,
}

#[derive(Debug, Clone)]
pub struct HaConfig {
    /// 本副本的编号
    pub id: u64,
    /// 启动时的副本（包括自己）。之后成员以 akv 的成员表为准（`akctl ha add/remove` 改的）
    pub peers: Vec<Peer>,
    /// 副本之间互相认证用的共享令牌
    pub token: String,
    pub dir: Option<PathBuf>,
    /// 加入已经在跑的集群（`--join`）：`peers` 是现在的成员加上自己，自己先是 learner
    pub join: bool,
}

// ------------------------------------------------------------------ 已提交的状态

enum Def {
    Plain(Json),
    /// 列表字段：对象的顺序（对象在 `elems` 里）
    Keyed(Vec<String>),
}

/// akv 里 `/ak/` 下的键在内存里的样子，能拼回一份状态快照。
#[derive(Default)]
struct Mirror {
    rev: i64,
    fields: Vec<String>,
    defs: HashMap<String, Def>,
    elems: HashMap<String, HashMap<String, Json>>,
    /// 拆开存的对象的各部分（`/ak/m/<字段>/<对象>/<部分>`，见 `split`）：字段 → 对象 → 部分 → 值
    parts: HashMap<String, HashMap<String, HashMap<String, Json>>>,
}

// ------------------------------------------------------------------ 拆开存的对象（字段级的复制）
//
// 序列化以后不小于 `SPLIT_MIN` 字节的对象拆开存：`/ak/e/<字段>/<对象>` 只放一个标记
// `{"$members":[成员名…],"$arrays":{"items":[元素身份…]}}`，每个顶层成员一个键
// `/ak/m/<字段>/<对象>/<成员>`；成员 `items` 是有身份的元素组成的数组时（一个 CRD 的所有自定义对象、
// 一个对象的模板历史）每个元素再各一个键 `…/items[<身份>]`。对象改了以后主副本只写变了的那几个部分
// （Pod 的 phase 变了只写 `phase`，一个自定义对象改了只写它那一个元素），成员或元素增删时再写一次标记。
// 跟随者应用时按已提交的状态拼出整个对象再放进内存状态。对象一旦拆开就一直拆开存，直到被删掉。

/// 对象序列化以后到这么大才拆开存
const SPLIT_MIN: usize = 512;

/// 拆开以后的样子：标记 + 部分（名字 → 文本）
pub(crate) struct Split {
    marker: Json,
    pub(crate) parts: Vec<(String, String)>,
}

/// 数组元素的身份：自定义对象按 `obj.metadata` 的命名空间和名字，模板历史按 `num`（`/` 换成 `|`）
fn item_id(e: &Json) -> Option<String> {
    if let Some(m) = e.at(&["obj", "metadata"]) {
        let ns = m.get("namespace").and_then(Json::str).unwrap_or("");
        let n = m.get("name").and_then(Json::str)?;
        return Some(format!("{ns}|{n}").replace('/', "|"));
    }
    if let Some(n) = e.get("num").and_then(Json::u64) {
        return Some(format!("#{n}"));
    }
    elem_key(e).map(|k| k.replace('/', "|"))
}

fn split(v: &Json) -> Option<Split> {
    let o = v.obj()?;
    let mut members = Vec::new();
    let mut arrays = Vec::new();
    let mut parts = Vec::new();
    for (name, val) in o {
        if name.contains('/') || name.contains('[') || name.starts_with('$') {
            return None;
        }
        members.push(Json::Str(name.clone()));
        let ids: Option<Vec<String>> = match val {
            Json::Arr(a) if name == "items" && !a.is_empty() => a.iter().map(item_id).collect(),
            _ => None,
        };
        match ids.filter(|ids| ids.iter().collect::<BTreeSet<_>>().len() == ids.len()) {
            Some(ids) => {
                for (id, e) in ids.iter().zip(val.arr().unwrap_or(&[])) {
                    parts.push((format!("{name}[{id}]"), e.to_string()));
                }
                arrays.push((
                    name.clone(),
                    Json::Arr(ids.into_iter().map(Json::Str).collect()),
                ));
            }
            None => parts.push((name.clone(), val.to_string())),
        }
    }
    let mut marker = vec![("$members".to_string(), Json::Arr(members))];
    if !arrays.is_empty() {
        marker.push(("$arrays".to_string(), Json::Obj(arrays)));
    }
    Some(Split {
        marker: Json::Obj(marker),
        parts,
    })
}

/// 标记 + 部分 → 整个对象（缺了部分时 None）
fn assemble(marker: &Json, parts: Option<&HashMap<String, Json>>) -> Option<Json> {
    let members = marker.get("$members")?.arr()?;
    let arrays = marker.get("$arrays");
    let mut out = Vec::with_capacity(members.len());
    for m in members {
        let m = m.str()?;
        let v = match arrays.and_then(|a| a.get(m)).and_then(Json::arr) {
            Some(ids) => Json::Arr(
                ids.iter()
                    .map(|id| parts?.get(&format!("{m}[{}]", id.str()?)).cloned())
                    .collect::<Option<Vec<_>>>()?,
            ),
            None => parts?.get(m)?.clone(),
        };
        out.push((m.to_string(), v));
    }
    Some(Json::Obj(out))
}

fn is_marker(j: &Json) -> bool {
    j.get("$members").is_some()
}

/// `/ak/m/<字段>/<对象>/<部分>` → (字段, 对象, 部分)
fn part_key(k: &str) -> Option<(&str, &str, &str)> {
    let (f, rest) = k.strip_prefix("/ak/m/")?.split_once('/')?;
    let (obj, part) = rest.rsplit_once('/')?;
    Some((f, obj, part))
}

/// 删掉一个列表字段所有拆开存的部分（前缀 `/ak/m/<字段>/`）
fn del_parts(f: &str) -> ReqOp {
    ReqOp::Delete(DeleteReq {
        key: format!("/ak/m/{f}/").into_bytes(),
        range_end: format!("/ak/m/{f}0").into_bytes(),
        ..Default::default()
    })
}

/// 对象 JSON 文本的顶层成员 → 拆开存的样子，不整个解析（只扫一遍找成员的边界，成员的值就是原文的那一段）。
/// 和 [`split`] 一样的条件（成员名里没有 `/`、`[`，不以 `$` 开头）；有 `items` 数组（要按元素的身份拆）、
/// 成员名有转义或者文本不是对象时返回 None，调用方退回到解析的路子（`split`）。
pub(crate) fn split_fast(text: &str) -> Option<Split> {
    let b = text.as_bytes();
    let mut i = 0;
    let ws = |i: &mut usize| {
        while *i < b.len() && matches!(b[*i], b' ' | b'\n' | b'\r' | b'\t') {
            *i += 1;
        }
    };
    // 跳过一个字符串（`i` 在开头的引号上），返回结尾引号之后的位置
    fn skip_str(b: &[u8], mut i: usize) -> Option<usize> {
        i += 1;
        while i < b.len() {
            match b[i] {
                b'\\' => i += 2,
                b'"' => return Some(i + 1),
                _ => i += 1,
            }
        }
        None
    }
    // 跳过一个值，返回它之后的位置
    fn skip_val(b: &[u8], mut i: usize) -> Option<usize> {
        match *b.get(i)? {
            b'"' => skip_str(b, i),
            b'{' | b'[' => {
                let mut depth = 0usize;
                while i < b.len() {
                    match b[i] {
                        b'"' => {
                            i = skip_str(b, i)?;
                            continue;
                        }
                        b'{' | b'[' => depth += 1,
                        b'}' | b']' => {
                            depth -= 1;
                            if depth == 0 {
                                return Some(i + 1);
                            }
                        }
                        _ => {}
                    }
                    i += 1;
                }
                None
            }
            _ => {
                while i < b.len() && !matches!(b[i], b',' | b'}' | b']') {
                    i += 1;
                }
                Some(i)
            }
        }
    }
    ws(&mut i);
    if b.get(i) != Some(&b'{') {
        return None;
    }
    i += 1;
    let mut members = Vec::new();
    let mut parts = Vec::new();
    loop {
        ws(&mut i);
        match b.get(i)? {
            b'}' => break,
            b',' => {
                i += 1;
                continue;
            }
            b'"' => {}
            _ => return None,
        }
        let kend = skip_str(b, i)?;
        let name = &text[i + 1..kend - 1];
        if name.contains(['\\', '/', '[']) || name.starts_with('$') {
            return None;
        }
        i = kend;
        ws(&mut i);
        if b.get(i) != Some(&b':') {
            return None;
        }
        i += 1;
        ws(&mut i);
        let vstart = i;
        i = skip_val(b, i)?;
        let val = text[vstart..i].trim_end();
        if name == "items" && val.starts_with('[') {
            return None;
        }
        members.push(Json::Str(name.to_string()));
        parts.push((name.to_string(), val.to_string()));
    }
    ws(&mut i);
    if i + 1 != b.len() {
        return None;
    }
    Some(Split {
        marker: Json::Obj(vec![("$members".to_string(), Json::Arr(members))]),
        parts,
    })
}

/// 对象文本 → 拆开存的样子（先不解析地扫，不行再解析）
fn split_text(text: &str) -> Option<Split> {
    split_fast(text).or_else(|| Json::parse(text).ok().as_ref().and_then(split))
}

/// 主副本：一个对象从 `prev`（上次提交的样子，没有时是新对象）变成 `text` 要写的操作；返回操作和这个对象
/// 现在提交出去的样子。拆开存的对象和上次的各部分逐个比较（上次的部分记在 `Tip` 里，不用再拆一遍）。
fn object_ops(f: &str, k: &str, prev: Option<&TObj>, text: &str) -> (Vec<ReqOp>, TObj) {
    let mut out = Vec::new();
    let was_split = matches!(prev, Some(TObj::Split { .. }));
    let whole = |out: &mut Vec<ReqOp>| {
        if !matches!(prev, Some(TObj::Whole(t)) if t == text) {
            out.push(put(format!("/ak/e/{f}/{k}"), text.to_string()));
        }
    };
    if !was_split && text.len() < SPLIT_MIN {
        whole(&mut out);
        return (out, TObj::Whole(text.to_string()));
    }
    let Some(new) = split_text(text) else {
        // 拆不开了（不是对象）：整个写，删掉原来的部分
        if let Some(TObj::Split { parts, .. }) = prev {
            for name in parts.keys() {
                out.push(del(format!("/ak/m/{f}/{k}/{name}")));
            }
        }
        whole(&mut out);
        return (out, TObj::Whole(text.to_string()));
    };
    let (old_marker, old_parts) = match prev {
        Some(TObj::Split { marker, parts }) => (Some(marker), Some(parts)),
        _ => (None, None),
    };
    let mut now = HashSet::new();
    for (name, v) in &new.parts {
        now.insert(name.as_str());
        if old_parts.and_then(|o| o.get(name)) != Some(v) {
            out.push(put(format!("/ak/m/{f}/{k}/{name}"), v.clone()));
        }
    }
    for name in old_parts
        .into_iter()
        .flat_map(|o| o.keys())
        .filter(|n| !now.contains(n.as_str()))
    {
        out.push(del(format!("/ak/m/{f}/{k}/{name}")));
    }
    if old_marker != Some(&new.marker) {
        out.push(put(format!("/ak/e/{f}/{k}"), new.marker.to_string()));
    }
    (
        out,
        TObj::Split {
            marker: new.marker,
            parts: new.parts.into_iter().collect(),
        },
    )
}

/// 主副本：拆开存的对象里只改了几个 `items` 的元素（`persist::Partial`）时要写的操作，并更新 `Tip` 里这个对象
/// 的标记和部分。对象的元素没有分开存（标记里没有 `$arrays.items`）或者元素要删光（拆开存的布局要变）时
/// None，调用方整个序列化。
fn partial_ops(
    f: &str,
    k: &str,
    marker: &mut Json,
    parts: &mut HashMap<String, String>,
    p: &crate::persist::Partial,
) -> Option<Vec<ReqOp>> {
    marker.at(&["$arrays", "items"])?.arr()?;
    if p.ids.as_ref().is_some_and(|ids| ids.is_empty()) {
        return None;
    }
    #[cfg(test)]
    tests::PARTIAL_OPS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut out = Vec::new();
    for (id, v) in &p.items {
        let name = format!("items[{id}]");
        match v {
            Some(text) => {
                if parts.get(&name) != Some(text) {
                    out.push(put(format!("/ak/m/{f}/{k}/{name}"), text.clone()));
                    parts.insert(name, text.clone());
                }
            }
            None => {
                if parts.remove(&name).is_some() {
                    out.push(del(format!("/ak/m/{f}/{k}/{name}")));
                }
            }
        }
    }
    if let Some(ids) = &p.ids {
        let now = Json::Arr(ids.iter().cloned().map(Json::Str).collect());
        if marker.at(&["$arrays", "items"]) != Some(&now) {
            if let Some(a) = marker.get_mut("$arrays") {
                a.set("items", now);
            }
            out.push(put(format!("/ak/e/{f}/{k}"), marker.to_string()));
        }
    }
    Some(out)
}

/// 主副本：一个按顶层成员给出来的对象（`persist::Elems::members`，Pod）要写的操作，并更新 `Tip`。
/// 拆开存、成员和上次一样时只比较序列化了的成员（没序列化的成员没变），写变了的那几个；整个存的小对象
/// 用上次的原文拼出整个文本再比较。上次的样子里缺了没序列化的成员（没有提交过、布局不一样）时 None，
/// 调用方整个序列化。
fn member_ops(
    f: &str,
    k: &str,
    prev: Option<&mut TObj>,
    m: &[(&'static str, Option<String>)],
) -> Option<Vec<ReqOp>> {
    let prev = prev?;
    if let TObj::Whole(text) = &*prev {
        let old = split_fast(text)?;
        let old: HashMap<&str, &str> = old
            .parts
            .iter()
            .map(|(a, b)| (a.as_str(), b.as_str()))
            .collect();
        let full: Vec<(&str, Option<String>)> = m
            .iter()
            .map(|(n, v)| (*n, v.clone().or_else(|| old.get(n).map(|x| x.to_string()))))
            .collect();
        let new = crate::persist::join_members(&full)?;
        if *text == new {
            return Some(Vec::new());
        }
        let (ops, now) = object_ops(f, k, Some(&*prev), &new);
        *prev = now;
        return Some(ops);
    }
    let TObj::Split { marker, parts } = prev else {
        return None;
    };
    let names = marker.get("$members")?.arr()?;
    if marker.get("$arrays").is_some()
        || names.len() != m.len()
        || names.iter().zip(m).any(|(a, (b, _))| a.str() != Some(b))
    {
        return None;
    }
    if m.iter()
        .any(|(n, v)| v.is_none() && !parts.contains_key(*n))
    {
        return None;
    }
    #[cfg(test)]
    tests::MEMBER_OPS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut out = Vec::new();
    for (n, v) in m {
        if let Some(v) = v {
            if parts.get(*n) != Some(v) {
                out.push(put(format!("/ak/m/{f}/{k}/{n}"), v.clone()));
                parts.insert(n.to_string(), v.clone());
            }
        }
    }
    Some(out)
}

/// 主副本：删掉一个对象要写的操作
fn delete_ops(f: &str, k: &str, prev: Option<&TObj>) -> Vec<ReqOp> {
    let mut out = vec![del(format!("/ak/e/{f}/{k}"))];
    if let Some(TObj::Split { parts, .. }) = prev {
        for name in parts.keys() {
            out.push(del(format!("/ak/m/{f}/{k}/{name}")));
        }
    }
    out
}

impl Mirror {
    fn is_empty(&self) -> bool {
        self.fields.is_empty() && self.defs.is_empty()
    }

    fn apply_kv(&mut self, key: &[u8], value: Option<&[u8]>) {
        let Ok(k) = std::str::from_utf8(key) else {
            return;
        };
        let parse = |v: &[u8]| Json::parse(&String::from_utf8_lossy(v)).unwrap_or(Json::Null);
        if k == FIELDS_KEY {
            self.fields = value
                .map(parse)
                .and_then(|j| {
                    j.arr()
                        .map(|a| a.iter().filter_map(|x| x.str().map(String::from)).collect())
                })
                .unwrap_or_default();
        } else if let Some(f) = k.strip_prefix("/ak/f/") {
            match value {
                Some(v) => {
                    let j = parse(v);
                    // `{"$keyed":true}`；老的布局在这里记着对象的顺序（`{"$keyed":[…]}`），顺序不用管
                    let order = j
                        .obj()
                        .filter(|o| o.len() == 1)
                        .and_then(|_| j.get("$keyed"))
                        .filter(|k| matches!(k, Json::Arr(_) | Json::Bool(true)))
                        .map(|_| Vec::new());
                    let d = match order {
                        Some(o) => Def::Keyed(o),
                        None => Def::Plain(j),
                    };
                    self.defs.insert(f.to_string(), d);
                }
                None => {
                    self.defs.remove(f);
                }
            }
        } else if let Some((f, e)) = k.strip_prefix("/ak/e/").and_then(|r| r.split_once('/')) {
            match value {
                Some(v) => {
                    self.elems
                        .entry(f.to_string())
                        .or_default()
                        .insert(e.to_string(), parse(v));
                }
                None => {
                    if let Some(m) = self.elems.get_mut(f) {
                        m.remove(e);
                    }
                }
            }
        } else if let Some((f, obj, part)) = part_key(k) {
            match value {
                Some(v) => {
                    self.parts
                        .entry(f.to_string())
                        .or_default()
                        .entry(obj.to_string())
                        .or_default()
                        .insert(part.to_string(), parse(v));
                }
                None => {
                    if let Some(m) = self.parts.get_mut(f) {
                        if let Some(o) = m.get_mut(obj) {
                            o.remove(part);
                            if o.is_empty() {
                                m.remove(obj);
                            }
                        }
                    }
                }
            }
        }
    }

    /// 拆开存的对象的一个部分现在的样子
    fn part(&self, f: &str, k: &str, p: &str) -> Option<Json> {
        self.parts.get(f)?.get(k)?.get(p).cloned()
    }

    /// 一个对象现在的样子（拆开存的拼起来）
    fn object(&self, f: &str, k: &str) -> Option<Json> {
        let e = self.elems.get(f)?.get(k)?;
        if is_marker(e) {
            assemble(e, self.parts.get(f).and_then(|m| m.get(k)))
        } else {
            Some(e.clone())
        }
    }

    fn to_json(&self) -> Result<Json, String> {
        let mut out = Vec::new();
        for f in &self.fields {
            let v = match self.defs.get(f) {
                Some(Def::Plain(j)) => j.clone(),
                Some(Def::Keyed(_)) => {
                    // 对象按键排好（状态里的表本来就是有序的，恢复时不看顺序）
                    let mut keys: Vec<&String> = self
                        .elems
                        .get(f)
                        .into_iter()
                        .flat_map(|m| m.keys())
                        .collect();
                    keys.sort();
                    let mut items = Vec::with_capacity(keys.len());
                    for k in keys {
                        items.push(
                            self.object(f, k)
                                .ok_or_else(|| format!("object {f}/{k} is missing"))?,
                        );
                    }
                    Json::Arr(items)
                }
                None => return Err(format!("field {f} is missing")),
            };
            out.push((f.clone(), v));
        }
        Ok(Json::Obj(out))
    }

    /// 从 MVCC 当前的内容整个重建。
    fn load(kv: &ak_kv::mvcc::Mvcc) -> Mirror {
        let mut m = Mirror {
            rev: kv.rev,
            ..Default::default()
        };
        let r = kv.range(&RangeReq {
            key: b"/ak/".to_vec(),
            range_end: b"/ak0".to_vec(),
            ..Default::default()
        });
        if let Ok(r) = r {
            for x in r.kvs {
                m.apply_kv(&x.key, Some(&x.value));
            }
        }
        m
    }
}

// ------------------------------------------------------------------ 状态 → 操作（整个比较）

/// 列表里对象的身份：`id`，或者 `meta` 的命名空间/名字，或者 `name`。
fn elem_key(e: &Json) -> Option<String> {
    if let Some(id) = e.get("id").and_then(Json::u64) {
        return Some(format!("#{id}"));
    }
    if let Some(m) = e.get("meta") {
        let ns = m.get("namespace").and_then(Json::str).unwrap_or("");
        let name = m.get("name").and_then(Json::str)?;
        return Some(format!("{ns}/{name}"));
    }
    e.get("name").and_then(Json::str).map(|n| format!("n:{n}"))
}

/// 列表能不能一个对象一个键地存：每个元素都有身份，而且不重复
fn keyed(a: &[Json]) -> Option<Vec<String>> {
    let keys: Vec<String> = a.iter().map(elem_key).collect::<Option<_>>()?;
    let uniq: BTreeSet<&String> = keys.iter().collect();
    (uniq.len() == keys.len()).then_some(keys)
}

fn put(k: String, v: String) -> ReqOp {
    ReqOp::Put(PutReq {
        key: k.into_bytes(),
        value: v.into_bytes(),
        ..Default::default()
    })
}

fn del(k: String) -> ReqOp {
    ReqOp::Delete(DeleteReq {
        key: k.into_bytes(),
        ..Default::default()
    })
}

/// 删掉一个列表字段的所有对象（前缀 `/ak/e/<字段>/`）
fn del_elems(f: &str) -> ReqOp {
    ReqOp::Delete(DeleteReq {
        key: format!("/ak/e/{f}/").into_bytes(),
        range_end: format!("/ak/e/{f}0").into_bytes(),
        ..Default::default()
    })
}

/// 列表字段的标记：对象各自一个键，顺序不记（加删对象时不用重写整个字段的顺序）
fn keyed_flag() -> String {
    r#"{"$keyed":true}"#.to_string()
}

/// 比较用：顶层的数组（列表字段）的元素按内容排好，和顺序无关（列表字段在 akv 里不记顺序）
fn canonical(j: &Json) -> Json {
    match j {
        Json::Obj(o) => Json::Obj(
            o.iter()
                .map(|(k, v)| {
                    let v = match v.arr() {
                        Some(a) => {
                            let mut a: Vec<(String, Json)> =
                                a.iter().map(|e| (e.to_string(), e.clone())).collect();
                            a.sort_by(|x, y| x.0.cmp(&y.0));
                            Json::Arr(a.into_iter().map(|x| x.1).collect())
                        }
                        _ => v.clone(),
                    };
                    (k.clone(), v)
                })
                .collect(),
        ),
        o => o.clone(),
    }
}

fn keyed_marker(order: &[String]) -> String {
    Obj::new()
        .raw("$keyed", &crate::json::str_arr(order))
        .finish()
}

/// 两版状态之间的操作：变了的对象 Put，没了的对象 Delete（整个比较）。提交时不用它（见 `gen_ops`），
/// 测试里拿它和增量生成的操作对照。
pub fn ops(old: &Json, new: &Json) -> Vec<ReqOp> {
    let o: &[(String, Json)] = old.obj().unwrap_or(&[]);
    let Some(n) = new.obj() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let ok: Vec<&String> = o.iter().map(|(k, _)| k).collect();
    let nk: Vec<&String> = n.iter().map(|(k, _)| k).collect();
    if ok != nk || old.obj().is_none() {
        out.push(put(
            FIELDS_KEY.into(),
            crate::json::str_arr(nk.iter().copied()),
        ));
    }
    for (f, v) in n {
        let prev = o.iter().find(|(k, _)| k == f).map(|x| &x.1);
        if prev == Some(v) {
            continue;
        }
        let prev_keyed = prev
            .and_then(Json::arr)
            .and_then(|pa| keyed(pa).map(|pk| (pk, pa)));
        match v.arr().and_then(|na| keyed(na).map(|k| (k, na))) {
            Some((keys, na)) => match &prev_keyed {
                Some((pk, pa)) => {
                    let at: HashMap<&String, usize> =
                        pk.iter().enumerate().map(|(i, k)| (k, i)).collect();
                    for (k, e) in keys.iter().zip(na) {
                        if at.get(k).map(|&i| &pa[i]) != Some(e) {
                            out.push(put(format!("/ak/e/{f}/{k}"), e.to_string()));
                        }
                    }
                    let now: BTreeSet<&String> = keys.iter().collect();
                    for k in pk.iter().filter(|k| !now.contains(k)) {
                        out.push(del(format!("/ak/e/{f}/{k}")));
                    }
                    if *pk != keys {
                        out.push(put(format!("/ak/f/{f}"), keyed_marker(&keys)));
                    }
                }
                None => {
                    for (k, e) in keys.iter().zip(na) {
                        out.push(put(format!("/ak/e/{f}/{k}"), e.to_string()));
                    }
                    out.push(put(format!("/ak/f/{f}"), keyed_marker(&keys)));
                }
            },
            None => {
                out.push(put(format!("/ak/f/{f}"), v.to_string()));
                if prev_keyed.is_some() {
                    out.push(del_elems(f));
                }
            }
        }
    }
    for (f, _) in o.iter().filter(|(k, _)| !nk.contains(&k)) {
        out.push(del(format!("/ak/f/{f}")));
        out.push(del_elems(f));
    }
    out
}

fn op_bytes(o: &ReqOp) -> u64 {
    match o {
        ReqOp::Put(p) => (p.key.len() + p.value.len()) as u64,
        ReqOp::Delete(d) => (d.key.len() + d.range_end.len()) as u64,
        _ => 0,
    }
}

// ------------------------------------------------------------------ 改动 → 操作（增量）

/// 主副本最后提交出去的内容：和 akv 里 `/ak/` 下的键一一对应（对象是序列化好的文本）。
/// 用来判断记下“可能改过”的对象是不是真的变了，变了才写。
#[derive(Default)]
struct Tip {
    fields: Vec<String>,
    defs: HashMap<String, TDef>,
}

enum TDef {
    Plain(String),
    Keyed {
        order: Vec<String>,
        elems: HashMap<String, TObj>,
    },
}

/// 一个对象上次提交出去的样子
#[derive(Debug, Clone, PartialEq)]
enum TObj {
    /// 整个存（`/ak/e/<字段>/<对象>` 是对象的文本）
    Whole(String),
    /// 拆开存（见 `split`）：标记和各部分的文本
    Split {
        marker: Json,
        parts: HashMap<String, String>,
    },
}

impl Tip {
    fn from_mirror(m: &Mirror) -> Tip {
        let mut t = Tip {
            fields: m.fields.clone(),
            defs: HashMap::new(),
        };
        for (f, d) in &m.defs {
            let d = match d {
                Def::Plain(j) => TDef::Plain(j.to_string()),
                Def::Keyed(order) => {
                    let mut elems = HashMap::new();
                    for (k, v) in m.elems.get(f).into_iter().flatten() {
                        let o = if is_marker(v) {
                            let parts = m
                                .parts
                                .get(f)
                                .and_then(|p| p.get(k))
                                .map(|p| {
                                    p.iter().map(|(a, b)| (a.clone(), b.to_string())).collect()
                                })
                                .unwrap_or_default();
                            TObj::Split {
                                marker: v.clone(),
                                parts,
                            }
                        } else {
                            TObj::Whole(v.to_string())
                        };
                        elems.insert(k.clone(), o);
                    }
                    TDef::Keyed {
                        order: order.clone(),
                        elems,
                    }
                }
            };
            t.defs.insert(f.clone(), d);
        }
        t
    }

    /// 拼成整个状态（检查用）
    fn to_json(&self) -> Result<Json, String> {
        let mut m = Mirror::default();
        let enc = |v: &str| Some(v.as_bytes().to_vec());
        m.apply_kv(
            FIELDS_KEY.as_bytes(),
            enc(&crate::json::str_arr(&self.fields)).as_deref(),
        );
        for (f, d) in &self.defs {
            match d {
                TDef::Plain(v) => m.apply_kv(format!("/ak/f/{f}").as_bytes(), Some(v.as_bytes())),
                TDef::Keyed { elems, .. } => {
                    m.apply_kv(
                        format!("/ak/f/{f}").as_bytes(),
                        Some(keyed_flag().as_bytes()),
                    );
                    for (k, v) in elems {
                        match v {
                            TObj::Whole(t) => {
                                m.apply_kv(format!("/ak/e/{f}/{k}").as_bytes(), Some(t.as_bytes()))
                            }
                            TObj::Split { marker, parts } => {
                                m.apply_kv(
                                    format!("/ak/e/{f}/{k}").as_bytes(),
                                    Some(marker.to_string().as_bytes()),
                                );
                                for (p, t) in parts {
                                    m.apply_kv(
                                        format!("/ak/m/{f}/{k}/{p}").as_bytes(),
                                        Some(t.as_bytes()),
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
        m.to_json()
    }
}

/// 主副本：把状态里记下的改动（见 `track.rs`）和 `tip` 比较，变了的对象写成 Put、没了的写成
/// Delete，并更新 `tip`。`full` 时每个字段都整个比较（接手、重新同步时）。
fn gen_ops(s: &mut State, tip: &mut Tip, full: bool) -> Vec<ReqOp> {
    use crate::persist::{Kind, FIELDS};
    let mut out = Vec::new();
    let names: Vec<String> = FIELDS.iter().map(|f| f.name.to_string()).collect();
    if tip.fields != names {
        out.push(put(FIELDS_KEY.into(), crate::json::str_arr(&names)));
        for f in tip.fields.iter().filter(|f| !names.contains(f)) {
            out.push(del(format!("/ak/f/{f}")));
            out.push(del_elems(f));
            out.push(del_parts(f));
            tip.defs.remove(f);
        }
        tip.fields = names;
    }
    for f in FIELDS {
        let name = f.name;
        match &f.kind {
            Kind::Plain { ser, .. } => {
                let v = ser(s);
                match tip.defs.get(name) {
                    Some(TDef::Plain(old)) if *old == v => {}
                    prev => {
                        if matches!(prev, Some(TDef::Keyed { .. })) {
                            out.push(del_elems(name));
                            out.push(del_parts(name));
                        }
                        out.push(put(format!("/ak/f/{name}"), v.clone()));
                        tip.defs.insert(name.to_string(), TDef::Plain(v));
                    }
                }
            }
            Kind::Keyed { take, one, .. } => {
                let was_keyed = matches!(tip.defs.get(name), Some(TDef::Keyed { .. }));
                let e = take(s, full || !was_keyed, crate::persist::Ch::Ha);
                if !was_keyed {
                    tip.defs.insert(
                        name.to_string(),
                        TDef::Keyed {
                            order: Vec::new(),
                            elems: HashMap::new(),
                        },
                    );
                }
                let Some(TDef::Keyed { order, elems }) = tip.defs.get_mut(name) else {
                    continue;
                };
                let mut seen = HashSet::new();
                for (k, v) in e.changed {
                    match v {
                        Some(text) => {
                            if !matches!(elems.get(&k), Some(TObj::Whole(t)) if *t == text) {
                                let (ops, now) = object_ops(name, &k, elems.get(&k), &text);
                                out.extend(ops);
                                elems.insert(k.clone(), now);
                            }
                            if e.all {
                                seen.insert(k);
                            }
                        }
                        None => {
                            if let Some(prev) = elems.remove(&k) {
                                out.extend(delete_ops(name, &k, Some(&prev)));
                            }
                        }
                    }
                }
                // 只改了里面几个元素的对象：拆开存、元素各一个键时只写这几个元素（不序列化整个对象）；
                // 不是这样存的（还没拆开、元素没有分开存）时整个序列化，和上面一样比较
                for (k, p) in e.partial {
                    if let Some(TObj::Split { marker, parts }) = elems.get_mut(&k) {
                        if let Some(ops) = partial_ops(name, &k, marker, parts, &p) {
                            out.extend(ops);
                            continue;
                        }
                    }
                    match one(s, &k) {
                        Some(text) => {
                            if !matches!(elems.get(&k), Some(TObj::Whole(t)) if *t == text) {
                                let (ops, now) = object_ops(name, &k, elems.get(&k), &text);
                                out.extend(ops);
                                elems.insert(k.clone(), now);
                            }
                        }
                        None => {
                            if let Some(prev) = elems.remove(&k) {
                                out.extend(delete_ops(name, &k, Some(&prev)));
                            }
                        }
                    }
                }
                // 按顶层成员给出来的对象（Pod）：只比较、只写序列化了的成员；上次提交的样子用不上时整个序列化
                for (k, m) in e.members {
                    if let Some(ops) = member_ops(name, &k, elems.get_mut(&k), &m) {
                        out.extend(ops);
                        continue;
                    }
                    let text = match crate::persist::join_members(&m) {
                        Some(t) => Some(t),
                        None => one(s, &k),
                    };
                    match text {
                        Some(text) => {
                            if !matches!(elems.get(&k), Some(TObj::Whole(t)) if *t == text) {
                                let (ops, now) = object_ops(name, &k, elems.get(&k), &text);
                                out.extend(ops);
                                elems.insert(k.clone(), now);
                            }
                        }
                        None => {
                            if let Some(prev) = elems.remove(&k) {
                                out.extend(delete_ops(name, &k, Some(&prev)));
                            }
                        }
                    }
                }
                if e.all {
                    let gone: Vec<String> = elems
                        .keys()
                        .filter(|k| !seen.contains(*k))
                        .cloned()
                        .collect();
                    for k in gone {
                        let prev = elems.remove(&k);
                        out.extend(delete_ops(name, &k, prev.as_ref()));
                    }
                }
                // 对象的顺序不写（见 `keyed_flag`）：只在变成列表字段时写一次标记
                if !was_keyed {
                    out.push(put(format!("/ak/f/{name}"), keyed_flag()));
                }
                if let Some(o) = e.order {
                    *order = o;
                }
            }
        }
    }
    out
}

/// 跟随者：把一个提交的键的改动应用到内存状态上（只动这一个对象）。
/// 这个键是拆开存的对象的一部分（或者它的标记）时：(字段, 对象)
fn split_target(key: &[u8], value: Option<&[u8]>) -> Option<(String, String)> {
    let k = std::str::from_utf8(key).ok()?;
    if let Some((f, obj, _)) = part_key(k) {
        return Some((f.to_string(), obj.to_string()));
    }
    let (f, obj) = k.strip_prefix("/ak/e/")?.split_once('/')?;
    let v = Json::parse(&String::from_utf8_lossy(value?)).ok()?;
    is_marker(&v).then(|| (f.to_string(), obj.to_string()))
}

/// 跟随者：应用一个提交的键的改动，返回改了哪个字段。拆开存的对象只改了 `items` 的一个元素时只放这一个
/// 元素（[`apply_item`]）；否则按已提交的状态（`object` 拼出来的，这一批的改动都已经在里面了）放整个对象，
/// 一批里同一个对象只拼一次（`assembled`）。`Err` 是没法单独应用，要整个重建。
fn apply_event(
    s: &mut State,
    key: &[u8],
    v: Option<&[u8]>,
    assembled: &mut HashSet<(String, String)>,
    object: &dyn Fn(&State, &str, &str) -> Option<Json>,
    part: &dyn Fn(&State, &str, &str, &str) -> Option<Json>,
) -> Result<&'static str, ()> {
    match split_target(key, v) {
        Some(t) if assembled.contains(&t) => Ok(""),
        Some((f, obj)) => match apply_item(s, key, v).or_else(|| apply_member(s, key, v, part)) {
            Some(f) => Ok(f),
            None => {
                let j = object(s, &f, &obj);
                let r = apply_assembled(s, &f, &obj, j);
                assembled.insert((f, obj));
                r
            }
        },
        None => apply_state_kv(s, key, v),
    }
}

/// 跟随者：提交的键是拆开存的对象的一个元素（`/ak/m/<字段>/<对象>/items[<身份>]`），而且这个字段能单独放
/// 一个元素（`persist` 的 `put_item`）时只放这一个元素，返回字段名；不行时 None（调用方拼出整个对象）。
fn apply_item(s: &mut State, key: &[u8], value: Option<&[u8]>) -> Option<&'static str> {
    let k = std::str::from_utf8(key).ok()?;
    let (f, obj, part) = part_key(k)?;
    let id = part.strip_prefix("items[")?.strip_suffix(']')?;
    let fd = crate::persist::field(f)?;
    let crate::persist::Kind::Keyed {
        put_item: Some(put_item),
        ..
    } = &fd.kind
    else {
        return None;
    };
    let item = match value {
        Some(v) => Some(Json::parse(&String::from_utf8_lossy(v)).ok()?),
        None => None,
    };
    let ok = put_item(s, obj, id, item.as_ref());
    #[cfg(test)]
    if ok {
        tests::PUT_ITEMS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    ok.then_some(fd.name)
}

/// 跟随者：提交的键是拆开存的对象的一个顶层成员（`/ak/m/<字段>/<对象>/<成员>`），而且这个字段能单独放
/// 一个成员（`persist` 的 `put_member`，Pod）时只放这一个成员，返回字段名；不行时 None（调用方拼出整个对象）。
/// `part` 取已提交的状态里同一个对象的别的成员（放这个成员要用到的，见 `PutMember::needs`）。
fn apply_member(
    s: &mut State,
    key: &[u8],
    value: Option<&[u8]>,
    part: &dyn Fn(&State, &str, &str, &str) -> Option<Json>,
) -> Option<&'static str> {
    let k = std::str::from_utf8(key).ok()?;
    let (f, obj, member) = part_key(k)?;
    if member.contains('[') {
        return None;
    }
    let fd = crate::persist::field(f)?;
    let crate::persist::Kind::Keyed {
        put_member: Some(pm),
        ..
    } = &fd.kind
    else {
        return None;
    };
    let v = Json::parse(&String::from_utf8_lossy(value?)).ok()?;
    let extra: Vec<Option<Json>> = (pm.needs)(member)
        .iter()
        .map(|n| part(s, f, obj, n))
        .collect();
    let ok = (pm.put)(s, obj, member, &v, &extra);
    #[cfg(test)]
    if ok {
        tests::PUT_MEMBERS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    ok.then_some(fd.name)
}

/// 跟随者：把拼好的拆开存的对象放进内存状态（拼不出来、已经删掉时删掉）
fn apply_assembled(s: &mut State, f: &str, obj: &str, j: Option<Json>) -> Result<&'static str, ()> {
    let fd = crate::persist::field(f).ok_or(())?;
    let crate::persist::Kind::Keyed { put, del, .. } = &fd.kind else {
        return Err(());
    };
    match j {
        Some(j) => put(s, &j).map_err(|_| ())?,
        None => {
            if !del(s, obj) {
                return Err(());
            }
        }
    }
    Ok(fd.name)
}

/// 返回改了哪个字段；`Err` 表示这个改动没法单独应用（布局不认识），要整个重建。
fn apply_state_kv(s: &mut State, key: &[u8], value: Option<&[u8]>) -> Result<&'static str, ()> {
    use crate::persist::{field, Kind, FIELDS};
    let k = std::str::from_utf8(key).map_err(|_| ())?;
    let parse = |v: &[u8]| Json::parse(&String::from_utf8_lossy(v)).map_err(|_| ());
    if k == FIELDS_KEY {
        let j = parse(value.ok_or(())?)?;
        let names: Vec<&str> = j.arr().ok_or(())?.iter().filter_map(Json::str).collect();
        let ours: Vec<&str> = FIELDS.iter().map(|f| f.name).collect();
        return if names == ours { Ok("") } else { Err(()) };
    }
    if let Some(f) = k.strip_prefix("/ak/f/") {
        let fd = field(f).ok_or(())?;
        let j = parse(value.ok_or(())?)?;
        return match &fd.kind {
            Kind::Plain { put, .. } => {
                put(s, &j).map_err(|_| ())?;
                Ok(fd.name)
            }
            // 列表字段的顺序：状态里的表本来就是有序的，不用管；是普通值说明布局不一样
            Kind::Keyed { .. } => {
                if j.get("$keyed").is_some() {
                    Ok(fd.name)
                } else {
                    Err(())
                }
            }
        };
    }
    if let Some((f, e)) = k.strip_prefix("/ak/e/").and_then(|r| r.split_once('/')) {
        let fd = field(f).ok_or(())?;
        let Kind::Keyed { put, del, .. } = &fd.kind else {
            return Err(());
        };
        match value {
            Some(v) => put(s, &parse(v)?).map_err(|_| ())?,
            None => {
                if !del(s, e) {
                    return Err(());
                }
            }
        }
        return Ok(fd.name);
    }
    // `/akha/` 之类：不是状态
    Ok("")
}

// ------------------------------------------------------------------ 提交出去的事务

#[derive(Default)]
struct Track {
    /// 最后一个提交出去的事务的序号
    next: u64,
    /// 有结果的事务到哪个序号了（结果按序号顺序来）
    done: u64,
    /// 没提交成功的事务的序号（最近的）
    failed: VecDeque<u64>,
    /// 有事务失败了：下次和已提交的状态比较，把可能丢掉的改动重新写一遍
    resync: bool,
}

#[derive(Default)]
struct Props {
    track: Mutex<Track>,
    cv: Condvar,
    queue: Mutex<VecDeque<(u64, Receiver<(u64, WriteResult)>)>>,
    qcv: Condvar,
}

/// 后台线程：按顺序等每个事务的结果。
fn collect(p: Arc<Props>) {
    loop {
        let (seq, rx) = {
            let mut q = p.queue.lock().unwrap();
            loop {
                if let Some(x) = q.pop_front() {
                    break x;
                }
                q = p.qcv.wait(q).unwrap();
            }
        };
        let r = rx.recv_timeout(ak_kv::node::REQUEST_TIMEOUT + Duration::from_secs(2));
        let ok = matches!(
            r,
            Ok((
                _,
                Ok((
                    ApplyResp::Op(OpResp::Txn {
                        succeeded: true,
                        ..
                    }),
                    _
                ))
            ))
        );
        let mut t = p.track.lock().unwrap();
        t.done = t.done.max(seq);
        if !ok {
            t.failed.push_back(seq);
            if t.failed.len() > 1000 {
                t.failed.pop_front();
            }
            t.resync = true;
        }
        p.cv.notify_all();
    }
}

// ------------------------------------------------------------------ 副本的状态

pub struct HaState {
    pub cfg: HaConfig,
    pub kv: Arc<Kv>,
    /// 只有接手了状态的主副本是 Leader
    pub role: Role,
    leader_term: u64,
    /// 这个主副本上任时写进 `/akha/leader` 的值
    fence: Vec<u8>,
    pub leader_since: Instant,
    /// 已提交的状态
    applied: Mirror,
    applied_text: String,
    applied_stale: bool,
    /// 主副本最后提交出去的内容
    tip: Tip,
    /// 下次提交时每个字段都整个比较（刚接手时）
    full_next: bool,
    /// 交叉检查：每次提交（跟随者每次应用）后把增量的结果和整个状态比较。测试里和
    /// `AKD_HA_CHECK=1` 时打开；对不上时记下来、按整个状态重新同步
    pub check: bool,
    check_runs: u64,
    check_leader_bad: u64,
    check_follower_bad: u64,
    props: Arc<Props>,
    watch: Option<Receiver<WatchMsg>>,
    installed_seen: u64,
    /// 跟随者还没有按已提交的状态整个重建过（启动时内存里可能有本地的东西）：第一次应用时整个重建
    follower_fresh: bool,
    /// 正在升为投票成员的 learner
    promoting: Arc<Mutex<BTreeSet<u64>>>,
    proposals: u64,
    operations: u64,
    op_bytes: u64,
    /// 主副本在状态锁里生成事务花的时间（纳秒）和次数
    pub rep_nanos: u64,
    pub rep_count: u64,
    /// 跟随者把提交的改动应用到内存状态花的时间（纳秒）和次数
    pub apply_nanos: u64,
    pub apply_count: u64,
}

impl HaState {
    /// 打开（或新建）本副本的 akv 成员，开始它的事件循环。
    pub fn new(cfg: HaConfig) -> Result<HaState, String> {
        let me = cfg
            .peers
            .iter()
            .find(|p| p.id == cfg.id)
            .ok_or("this replica is not in --peers")?
            .clone();
        let dir = match &cfg.dir {
            Some(d) => d.join("kv"),
            None => {
                let d =
                    std::env::temp_dir().join(format!("akd-ha-{}-{}", cfg.id, std::process::id()));
                eprintln!(
                    "[ha] no --data-dir: the replicated log is kept in {} for this run only",
                    d.display()
                );
                d
            }
        };
        let mut ids = String::new();
        for p in &cfg.peers {
            ids.push_str(&format!("{}={},", p.id, p.raft));
        }
        let kc = NodeConfig {
            id: cfg.id,
            name: format!("akd-{}", cfg.id),
            data_dir: dir,
            listen_peer: me.raft.clone(),
            client_addr: me.api.clone(),
            initial: cfg
                .peers
                .iter()
                .map(|p| (p.id, (p.raft.clone(), p.api.clone())))
                .collect::<BTreeMap<_, _>>(),
            join: cfg.join,
            tick: TICK,
            election_ticks: ELECTION_TICKS,
            snapshot_count: SNAPSHOT_COUNT,
            cluster_id: ak_kv::node::member_id(&ids),
            no_sync: false,
            peer_token: cfg.token.clone(),
        };
        let (node, kv) =
            Node::open(kc).map_err(|e| format!("could not open the replicated log: {e}"))?;
        // 整个键空间都 watch：修订号连续，接不上就是装了快照
        let (tx, rx) = mpsc::channel();
        let applied = {
            let mut m = kv.mvcc.write().unwrap();
            m.retention = RETENTION;
            let mirror = Mirror::load(&m);
            let mut hub = kv.watch.lock().unwrap();
            kv.watchers
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            hub.next_id += 1;
            let id = hub.next_id - 1;
            hub.list.push(Watcher {
                id,
                key: vec![0],
                end: vec![0],
                prev_kv: false,
                no_put: false,
                no_delete: false,
                from: m.rev + 1,
                tx,
            });
            mirror
        };
        thread::Builder::new()
            .name("akv".into())
            .spawn(move || node.run())
            .map_err(|e| e.to_string())?;
        if applied.rev > 1 {
            eprintln!(
                "[ha] replica {} read its log: revision {}",
                cfg.id, applied.rev
            );
        }
        let mut h = HaState {
            cfg,
            kv,
            role: Role::Follower,
            leader_term: 0,
            fence: Vec::new(),
            leader_since: Instant::now(),
            applied,
            applied_text: String::new(),
            applied_stale: true,
            tip: Tip::default(),
            full_next: false,
            check: cfg!(test) || std::env::var("AKD_HA_CHECK").is_ok_and(|v| v == "1"),
            check_runs: 0,
            check_leader_bad: 0,
            check_follower_bad: 0,
            props: Arc::new(Props::default()),
            watch: Some(rx),
            installed_seen: 0,
            follower_fresh: true,
            promoting: Arc::new(Mutex::new(BTreeSet::new())),
            proposals: 0,
            operations: 0,
            op_bytes: 0,
            rep_nanos: 0,
            rep_count: 0,
            apply_nanos: 0,
            apply_count: 0,
        };
        h.refresh_text();
        Ok(h)
    }

    fn refresh_text(&mut self) {
        if !self.applied_stale {
            return;
        }
        self.applied_stale = false;
        self.applied_text = if self.applied.is_empty() {
            String::new()
        } else {
            match self.applied.to_json() {
                Ok(j) => j.to_string(),
                Err(e) => {
                    eprintln!("[ha] the committed state does not add up ({e}); reloading it");
                    self.applied = Mirror::load(&self.kv.mvcc.read().unwrap());
                    self.applied
                        .to_json()
                        .map(|j| j.to_string())
                        .unwrap_or_default()
                }
            }
        };
    }

    /// 本副本当上主副本的那个任期（模型 harness 的线程按它判断自己是不是还在同一任期里）
    pub fn leader_term(&self) -> u64 {
        self.leader_term
    }

    /// 主副本的编号（akv 的主副本）
    pub fn leader(&self) -> Option<u64> {
        let l = self.kv.status.lock().unwrap().leader;
        (l != 0).then_some(l)
    }

    /// 跟随者：主副本的 API 地址（转发写请求用）。自己是 akv 的主副本但还没接手状态时是 None。
    /// 地址来自 akv 的成员表（成员的客户端地址就是副本的 API 地址），所以后来加入的副本也找得到。
    pub fn leader_api(&self) -> Option<String> {
        let st = self.kv.status.lock().unwrap();
        let l = st.leader;
        if l == 0 || l == self.cfg.id {
            return None;
        }
        st.members
            .get(&l)
            .map(|m| m.client.clone())
            .filter(|c| !c.is_empty())
            .or_else(|| {
                self.cfg
                    .peers
                    .iter()
                    .find(|p| p.id == l)
                    .map(|p| p.api.clone())
            })
    }

    /// 这个副本已经被删出集群了
    pub fn removed(&self) -> bool {
        let st = self.kv.status.lock().unwrap();
        !st.members.is_empty() && !st.members.contains_key(&self.cfg.id)
    }

    /// 现在的成员（akv 的成员表）
    pub fn members_json(&self) -> String {
        let st = self.kv.status.lock().unwrap();
        crate::json::arr(st.members.values().map(|m| {
            let mut o = Obj::new()
                .n("id", m.id)
                .s("api", &m.client)
                .s("raft", &m.peer)
                .b("learner", m.learner);
            if let Some(x) = st.matched.get(&m.id) {
                o = o.n("matched", *x);
            }
            o.finish()
        }))
    }

    pub fn status_json(&self) -> String {
        let s = self.kv.status();
        let me = s.members.get(&self.cfg.id);
        let removed = !s.members.is_empty() && me.is_none();
        let role = match (self.role, s.role) {
            _ if removed => "removed",
            (Role::Leader, _) => "leader",
            (_, "leader") | (_, "candidate") => "candidate",
            // PreVote 阶段还没开始真正的选举（任期没变），对外还是跟随者
            _ => "follower",
        };
        let mut o = Obj::new()
            .n("id", self.cfg.id)
            .s("role", role)
            .s("store", "akv")
            .n("term", s.term)
            .n("commitIndex", s.commit)
            .n("lastApplied", s.applied)
            .n("lastIndex", s.last_index)
            .n("snapshotIndex", s.snap_index)
            .n("revision", self.applied.rev)
            .n("keys", s.db_keys as u64)
            .n(
                "replicas",
                s.members.values().filter(|m| !m.learner).count() as u64,
            )
            .n(
                "learners",
                s.members.values().filter(|m| m.learner).count() as u64,
            )
            .b("learner", me.is_some_and(|m| m.learner))
            .raw(
                "replication",
                &Obj::new()
                    .n("transactions", self.proposals)
                    .n("operations", self.operations)
                    .n("operationBytes", self.op_bytes)
                    .n("snapshotsSent", s.snapshots_sent)
                    .n("snapshotsInstalled", s.snapshots_installed)
                    .finish(),
            );
        let avg = |n: u64, c: u64| if c == 0 { 0 } else { n / c / 1000 };
        o = o.raw(
            "timing",
            &Obj::new()
                .n("replicates", self.rep_count)
                .n("replicateMicros", avg(self.rep_nanos, self.rep_count))
                .n("applies", self.apply_count)
                .n("applyMicros", avg(self.apply_nanos, self.apply_count))
                .finish(),
        );
        if self.check {
            o = o.raw(
                "check",
                &Obj::new()
                    .n("runs", self.check_runs)
                    .n("leaderMismatches", self.check_leader_bad)
                    .n("followerMismatches", self.check_follower_bad)
                    .finish(),
            );
        }
        if s.leader != 0 {
            o = o.n("leader", s.leader);
        }
        o.finish()
    }
}

// ------------------------------------------------------------------ 状态替换

/// 用一份快照整体替换状态，保留本地才有的东西（认证配置、高可用状态、节点连接、事件）。
fn apply_snapshot(s: &mut State, snap: &str) -> Result<(), String> {
    let mut fresh = State::default();
    crate::persist::restore(&mut fresh, snap)?;
    fresh.auth = std::mem::take(&mut s.auth);
    fresh.ha = s.ha.take();
    fresh.nodes = std::mem::take(&mut s.nodes);
    fresh.events = std::mem::take(&mut s.events);
    fresh.dns_port = s.dns_port;
    fresh.hook_keys = std::mem::take(&mut s.hook_keys);
    fresh.require_signed_hooks = s.require_signed_hooks;
    fresh.copy_counters_from(s);
    *s = fresh;
    Ok(())
}

/// 启动时：日志里有状态就从它恢复（`state.json` 可能是主副本没提交的状态）。
pub fn boot(st: &Shared) {
    let mut s = st.lock().unwrap();
    let text = match s.ha.as_ref() {
        Some(h) if !h.applied_text.is_empty() => h.applied_text.clone(),
        _ => return,
    };
    if let Err(e) = apply_snapshot(&mut s, &text) {
        eprintln!("[ha] could not restore the replicated state: {e}");
    }
}

/// 把 watch 来的已提交改动应用到已提交的状态上；跟随者的内存状态只改动提交过来的对象
/// （装了快照、修订号接不上或者布局不认识时整个重建）。返回已提交状态的修订号。
fn sync(st: &Shared, rx: &Receiver<WatchMsg>, wait: Duration) -> i64 {
    let mut msgs = Vec::new();
    if let Ok(m) = rx.recv_timeout(wait) {
        msgs.push(m);
        while let Ok(m) = rx.try_recv() {
            msgs.push(m);
        }
    }
    let mut s = st.lock().unwrap();
    let t0 = Instant::now();
    let Some(h) = s.ha.as_mut() else { return 0 };
    let (installed, snap_at) = {
        let k = h.kv.status.lock().unwrap();
        (k.snapshots_installed, k.snap_index)
    };
    let mut rebuild = installed != h.installed_seen;
    if rebuild {
        h.installed_seen = installed;
        eprintln!(
            "[ha] replica {} installed a snapshot at {snap_at}",
            h.cfg.id
        );
    }
    let from = h.applied.rev;
    let mut changed = false;
    if !rebuild {
        for m in &msgs {
            if m.rev <= h.applied.rev {
                continue;
            }
            if m.rev != h.applied.rev + 1 {
                rebuild = true;
                break;
            }
            for e in &m.events {
                let v = (e.kind == EventType::Put).then_some(&e.kv.value[..]);
                h.applied.apply_kv(&e.kv.key, v);
            }
            h.applied.rev = m.rev;
            changed = true;
        }
    }
    if rebuild {
        h.applied = Mirror::load(&h.kv.mvcc.read().unwrap());
        changed = true;
    }
    if !changed {
        return h.applied.rev;
    }
    h.applied_stale = true;
    let rev = h.applied.rev;
    if h.role == Role::Leader {
        return rev;
    }
    let check = h.check;
    // 跟随者：只改动提交过来的对象
    let mut full = rebuild || std::mem::take(&mut h.follower_fresh);
    let mut touched = BTreeSet::new();
    if !full {
        // 这一批里已经整个拼过的拆开存的对象（已提交的状态里已经有这一批的改动，拼一次就够了）
        let mut assembled: HashSet<(String, String)> = HashSet::new();
        'apply: for m in msgs.iter().filter(|m| m.rev > from && m.rev <= rev) {
            for e in &m.events {
                let v = (e.kind == EventType::Put).then_some(&e.kv.value[..]);
                // 拆开存的对象：只改了 `items` 的一个元素时只放这一个元素（`put_item`）；否则按已提交的
                // 状态拼出整个对象
                let r = apply_event(
                    &mut s,
                    &e.kv.key,
                    v,
                    &mut assembled,
                    &|s, f, o| s.ha.as_ref().and_then(|h| h.applied.object(f, o)),
                    &|s, f, o, p| s.ha.as_ref().and_then(|h| h.applied.part(f, o, p)),
                );
                match r {
                    Ok(f) => {
                        touched.insert(f);
                    }
                    Err(()) => {
                        full = true;
                        break 'apply;
                    }
                }
            }
        }
    }
    if full {
        let Some(h) = s.ha.as_mut() else { return rev };
        h.refresh_text();
        let text = h.applied_text.clone();
        if !text.is_empty() {
            if let Err(e) = apply_snapshot(&mut s, &text) {
                eprintln!("[ha] could not apply the committed state: {e}");
            }
        } else {
            // 本地的 akv 日志还在从头追（已提交的状态里还只有 `/akha/leader` 这类键）：
            // 这次没有可以整个装上的状态，内存里还是 state.json 里的（可能是旧主副本没提交的）状态。
            // 下一次有状态的时候还要整个装一次，不能接着增量应用，否则会在旧状态上叠加。
            h.follower_fresh = true;
        }
    } else {
        crate::persist::after_update(&s, &touched);
    }
    // 跟随者不提交，记下的改动没用
    for f in crate::persist::FIELDS {
        if let crate::persist::Kind::Keyed { clean, .. } = &f.kind {
            clean(&mut s);
        }
    }
    if let Some(h) = s.ha.as_mut() {
        h.apply_nanos += t0.elapsed().as_nanos() as u64;
        h.apply_count += 1;
    }
    if check && !full {
        follower_check(&mut s);
    }
    rev
}

/// 交叉检查（跟随者）：增量应用的结果要和按已提交的状态整个恢复的结果一样。
fn follower_check(s: &mut State) {
    let Some(h) = s.ha.as_mut() else { return };
    h.refresh_text();
    let text = h.applied_text.clone();
    h.check_runs += 1;
    let mut fresh = State::default();
    let want = match crate::persist::restore(&mut fresh, &text) {
        Ok(()) => crate::persist::snapshot(&fresh),
        Err(_) => return,
    };
    if crate::persist::snapshot(s) != want {
        let Some(h) = s.ha.as_mut() else { return };
        h.check_follower_bad += 1;
        eprintln!(
            "[ha] CHECK FAILED: replica {} applied the committed changes incrementally and got a \
             different state than restoring the whole committed state; rebuilding it",
            h.cfg.id
        );
        if let Err(e) = apply_snapshot(s, &text) {
            eprintln!("[ha] could not apply the committed state: {e}");
        }
    }
}

/// akv 选出了本副本当主副本：写一次 `/akha/leader`（提交后之前的日志也都应用了），接手已提交的状态。
fn take_over(st: &Shared, rx: &Receiver<WatchMsg>, term: u64) {
    let (kv, id) = {
        let s = st.lock().unwrap();
        let Some(h) = s.ha.as_ref() else { return };
        (h.kv.clone(), h.cfg.id)
    };
    let fence = format!("{id}:{term}").into_bytes();
    let rev = match kv.write(Op::Put(PutReq {
        key: LEADER_KEY.to_vec(),
        value: fence.clone(),
        ..Default::default()
    })) {
        Ok((_, rev)) => rev,
        Err(e) => {
            eprintln!("[ha] replica {id} could not take over as leader: {e}");
            return;
        }
    };
    let end = Instant::now() + SYNC_WAIT;
    while sync(st, rx, Duration::from_millis(20)) < rev && Instant::now() < end {}
    let mut s = st.lock().unwrap();
    let Some(h) = s.ha.as_mut() else { return };
    let ks = h.kv.status();
    if ks.role != "leader" || ks.term != term || h.applied.rev < rev {
        return;
    }
    h.refresh_text();
    let text = h.applied_text.clone();
    h.fence = fence;
    h.role = Role::Leader;
    h.leader_term = term;
    h.leader_since = Instant::now();
    // 已提交的内容就是 akv 里的；状态是按它重建的，第一次提交时整个比较一遍
    // （恢复时会把有些字段规整一下，比如没在跑的 Pod 不记节点）
    h.tip = Tip::from_mirror(&h.applied);
    h.full_next = true;
    h.props.track.lock().unwrap().resync = false;
    eprintln!(
        "[ha] replica {id} is the leader (term {term}, log at {}, revision {rev})",
        ks.last_index
    );
    if !text.is_empty() {
        if let Err(e) = apply_snapshot(&mut s, &text) {
            eprintln!("[ha] could not load the committed state: {e}");
        }
    }
    // watch 缓存（rv.rs）接着上一个主副本的：客户端手里的 resourceVersion 接着有效
    crate::rv::restore(&s);
}

/// 不再是主副本：丢掉没提交的改动，回到已提交的状态。
fn step_down(s: &mut State) {
    let Some(h) = s.ha.as_mut() else { return };
    if h.role != Role::Leader {
        return;
    }
    h.role = Role::Follower;
    h.tip = Tip::default();
    h.refresh_text();
    let text = h.applied_text.clone();
    eprintln!(
        "[ha] replica {} steps down (term {})",
        h.cfg.id,
        h.kv.status.lock().unwrap().term
    );
    s.held_runs.clear();
    if !text.is_empty() {
        let _ = apply_snapshot(s, &text);
    }
}

/// 主副本：把状态里记下的改动（和上次提交出去的内容比较，变了的对象）写成一个事务提交出去。
/// `wait` 时等到这个事务（以及之前的）提交（最多 2 秒），返回是否提交。
pub fn replicate(st: &Shared, wait: bool) -> bool {
    let (props, from, target) = {
        let mut s = st.lock().unwrap();
        if s.ha.as_ref().is_none_or(|h| h.role != Role::Leader) {
            return false;
        }
        let t0 = Instant::now();
        let Some(h) = s.ha.as_mut() else { return false };
        let props = h.props.clone();
        let mut t = props.track.lock().unwrap();
        let from = t.done;
        let mut full = std::mem::take(&mut h.full_next);
        if t.resync {
            if t.done < t.next {
                // 还有事务没有结果：等它们都有了结果，再和 akv 里的内容比较
                return false;
            }
            // 有事务没提交：和 akv 里现在的内容（之前的事务都有结果了）整个比较，可能丢掉的改动重新写
            t.resync = false;
            h.tip = Tip::from_mirror(&Mirror::load(&h.kv.mvcc.read().unwrap()));
            full = true;
        }
        let check = h.check;
        let fence = h.fence.clone();
        let kv = h.kv.clone();
        let mut tip = std::mem::take(&mut h.tip);
        // watch 缓存里新记下的版本号（rv.rs）跟着这次一起提交
        crate::rv::sync(&mut s);
        let ops = gen_ops(&mut s, &mut tip, full);
        let bad = check && {
            let want = Json::parse(&crate::persist::snapshot(&s)).ok();
            want.is_none()
                || want.map(|w| canonical(&w)) != tip.to_json().ok().map(|t| canonical(&t))
        };
        let Some(h) = s.ha.as_mut() else { return false };
        h.tip = tip;
        if check {
            h.check_runs += 1;
        }
        if bad {
            // 增量的结果和整个状态对不上：这次不提交，下次整个比较
            h.check_leader_bad += 1;
            eprintln!(
                "[ha] CHECK FAILED: replica {} built a transaction from the recorded changes that \
                 does not add up to the whole state; resyncing",
                h.cfg.id
            );
            t.resync = true;
            return false;
        }
        if !ops.is_empty() {
            let n = ops.len() as u64;
            let bytes: u64 = ops.iter().map(op_bytes).sum();
            let txn = Op::Txn(TxnReq {
                compare: vec![Compare {
                    target: Target::Value,
                    result: Cmp::Equal,
                    key: LEADER_KEY.to_vec(),
                    range_end: Vec::new(),
                    num: 0,
                    value: fence,
                }],
                success: ops,
                failure: Vec::new(),
            });
            // 在状态锁里交给 akv：事务按这里的顺序进日志
            match kv.propose_async(txn) {
                Ok(rx) => {
                    t.next += 1;
                    let seq = t.next;
                    props.queue.lock().unwrap().push_back((seq, rx));
                    props.qcv.notify_one();
                    h.proposals += 1;
                    h.operations += n;
                    h.op_bytes += bytes;
                }
                Err(e) => {
                    eprintln!("[ha] could not propose: {e}");
                    t.resync = true;
                    return false;
                }
            }
        }
        h.rep_nanos += t0.elapsed().as_nanos() as u64;
        h.rep_count += 1;
        let target = t.next;
        drop(t);
        (props, from, target)
    };
    if !wait {
        return true;
    }
    let end = Instant::now() + SYNC_WAIT;
    let mut t = props.track.lock().unwrap();
    while t.done < target {
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        t = props.cv.wait_timeout(t, left).unwrap().0;
    }
    let ok = t.done >= target && !t.failed.iter().any(|&f| f > from && f <= target);
    drop(t);
    ok && st.lock().unwrap().is_leader()
}

/// 读请求能不能在这个副本上直接回答：不是高可用，或者是主副本而且 ReadIndex 确认了自己还是主副本。
pub fn read_ok(st: &Shared) -> bool {
    let kv = {
        let s = st.lock().unwrap();
        match s.ha.as_ref() {
            None => return true,
            Some(h) if h.role != Role::Leader => return false,
            Some(h) => h.kv.clone(),
        }
    };
    kv.read_barrier_within(READ_WAIT).is_ok() && st.lock().unwrap().is_leader()
}

/// `/ha/status`：这个副本的 Raft 和复制状态。
pub fn handle(
    st: &Shared,
    method: &str,
    path: &str,
    _token: Option<&str>,
    _body: &str,
) -> (u16, String) {
    let s = st.lock().unwrap();
    let Some(h) = s.ha.as_ref() else {
        return (
            404,
            r#"{"message":"high availability is not enabled"}"#.into(),
        );
    };
    if path == "/ha/status" && method == "GET" {
        return (200, h.status_json());
    }
    (404, r#"{"message":"not found"}"#.into())
}

fn msg(code: u16, m: &str) -> (u16, String) {
    (code, Obj::new().s("message", m).finish())
}

/// `/ha/members`（管理员，跟随者转给主副本）：
/// - `GET /ha/members`：现在的成员
/// - `POST /ha/members`，`{"id":4,"api":"10.0.0.4:8080","raft":"10.0.0.4:18080"}`（`raft` 可以不写，默认
///   API 端口加 10000）：把新副本加成 learner。回答里的 `peers` 是新副本启动时用的 `--peers`
///   （再加 `--join`）。新副本追上日志以后，主副本自动把它升为投票成员。
/// - `DELETE /ha/members/<编号>`：删掉一个副本（可以是主副本自己：提交以后它退位，剩下的副本选出
///   新的主副本）。不能删掉最后一个投票成员。
pub fn members_api(st: &Shared, method: &str, path: &str, body: &str) -> (u16, String) {
    let (kv, me) = {
        let s = st.lock().unwrap();
        let Some(h) = s.ha.as_ref() else {
            return msg(404, "high availability is not enabled");
        };
        if h.role != Role::Leader {
            return msg(503, "this replica is not the leader; retry in a moment");
        }
        (h.kv.clone(), h.cfg.id)
    };
    let list = |kv: &Kv| {
        let st = kv.status();
        let peers: Vec<String> = st
            .members
            .values()
            .map(|m| format!("{}={}@{}", m.id, m.client, m.peer))
            .collect();
        (st, peers.join(","))
    };
    let members = || st.lock().unwrap().ha.as_ref().map(|h| h.members_json());
    let tail = path.trim_end_matches('/').strip_prefix("/ha/members");
    match (method, tail) {
        ("GET", Some("")) => {
            let (ks, peers) = list(&kv);
            let o = Obj::new()
                .n("leader", ks.leader)
                .raw("members", &members().unwrap_or("[]".into()))
                .s("peers", &peers);
            (200, o.finish())
        }
        ("POST", Some("")) => {
            let Ok(j) = Json::parse(body) else {
                return msg(
                    400,
                    "the body must be JSON like {\"id\":4,\"api\":\"10.0.0.4:8080\"}",
                );
            };
            let Some(id) = j.get("id").and_then(Json::u64) else {
                return msg(400, "id (a number above 0) is required");
            };
            let Some(api) = j.get("api").and_then(Json::str) else {
                return msg(
                    400,
                    "api (the new replica's --api address, IP:port) is required",
                );
            };
            let spec = match j.get("raft").and_then(Json::str) {
                Some(r) => format!("{id}={api}@{r}"),
                None => format!("{id}={api}"),
            };
            let p = match parse_peers(&spec) {
                Ok(mut v) => v.remove(0),
                Err(e) => return msg(400, &e),
            };
            let (ks, _) = list(&kv);
            if ks.members.contains_key(&id) {
                return msg(409, &format!("replica {id} is already a member"));
            }
            if let Some(m) = ks
                .members
                .values()
                .find(|m| m.peer == p.raft || m.client == p.api)
            {
                return msg(
                    409,
                    &format!("replica {} already uses {} / {}", m.id, m.client, m.peer),
                );
            }
            let mem = ak_kv::node::Member {
                id,
                name: format!("akd-{id}"),
                peer: p.raft.clone(),
                client: p.api.clone(),
                learner: true,
            };
            if let Err(e) = kv.member_change(ak_kv::raft::Change::AddLearner, id, Some(&mem)) {
                return msg(503, &format!("could not add replica {id}: {e}"));
            }
            settle(&kv, |st| st.members.contains_key(&id));
            eprintln!(
                "[ha] replica {me} added replica {id} ({} / raft {}) as a learner",
                p.api, p.raft
            );
            let (_, peers) = list(&kv);
            let o = Obj::new()
                .raw(
                    "member",
                    &Obj::new()
                        .n("id", id)
                        .s("api", &p.api)
                        .s("raft", &p.raft)
                        .b("learner", true)
                        .finish(),
                )
                .raw("members", &members().unwrap_or("[]".into()))
                .s("peers", &peers);
            (201, o.finish())
        }
        ("DELETE", Some(rest)) if rest.starts_with('/') => {
            let Ok(id) = rest[1..].parse::<u64>() else {
                return msg(400, "usage: DELETE /ha/members/<id>");
            };
            let (ks, _) = list(&kv);
            let Some(m) = ks.members.get(&id) else {
                return msg(404, &format!("replica {id} is not a member"));
            };
            let voters = ks.members.values().filter(|m| !m.learner).count();
            if !m.learner && voters <= 1 {
                return msg(409, "cannot remove the only voting replica");
            }
            if let Err(e) = kv.member_change(ak_kv::raft::Change::Remove, id, None) {
                return msg(503, &format!("could not remove replica {id}: {e}"));
            }
            settle(&kv, |st| !st.members.contains_key(&id));
            eprintln!("[ha] replica {me} removed replica {id} from the cluster");
            let o = Obj::new()
                .n("removed", id)
                .b("wasLeader", id == me)
                .raw("members", &members().unwrap_or("[]".into()));
            (200, o.finish())
        }
        _ => msg(404, "not found"),
    }
}

/// 配置变更应用以后，akv 的状态（成员表）稍后才更新：等一下（最多 2 秒）
fn settle(kv: &Kv, done: impl Fn(&ak_kv::node::Status) -> bool) {
    let end = Instant::now() + SYNC_WAIT;
    while !done(&kv.status.lock().unwrap()) && Instant::now() < end {
        thread::sleep(Duration::from_millis(5));
    }
}

/// 主副本：追上日志的 learner 升为投票成员（和 etcd 的 promote 一样，要它确认复制到的位置离提交的
/// 位置不远）。在后台线程里做，不挡着提交。
fn promote_learners(h: &HaState) {
    let st = h.kv.status();
    for m in st.members.values().filter(|m| m.learner) {
        let matched = st.matched.get(&m.id).copied().unwrap_or(0);
        if matched == 0 || matched + PROMOTE_SLACK < st.commit {
            continue;
        }
        if !h.promoting.lock().unwrap().insert(m.id) {
            continue;
        }
        let (kv, busy, id, me) = (h.kv.clone(), h.promoting.clone(), m.id, h.cfg.id);
        thread::spawn(move || {
            match kv.member_change(ak_kv::raft::Change::AddVoter, id, None) {
                Ok(()) => eprintln!(
                    "[ha] replica {me} promoted replica {id} to a voting member (it caught up to {matched})"
                ),
                Err(e) => eprintln!("[ha] could not promote replica {id}: {e}"),
            }
            busy.lock().unwrap().remove(&id);
        });
    }
}

/// 后台线程：应用已提交的改动，跟着 akv 的选举接手或退位；主副本定期提交控制器的改动。
pub fn run(st: Shared) {
    let (rx, props) = {
        let mut s = st.lock().unwrap();
        let Some(h) = s.ha.as_mut() else { return };
        let Some(rx) = h.watch.take() else { return };
        (rx, h.props.clone())
    };
    thread::Builder::new()
        .name("ha-collect".into())
        .spawn(move || collect(props))
        .ok();
    let mut last_beat = Instant::now();
    let mut last_promote = Instant::now();
    loop {
        sync(&st, &rx, Duration::from_millis(20));
        let (ks, role, term) = {
            let s = st.lock().unwrap();
            let Some(h) = s.ha.as_ref() else { return };
            (h.kv.status(), h.role, h.leader_term)
        };
        if role == Role::Leader && (ks.role != "leader" || ks.term != term) {
            step_down(&mut st.lock().unwrap());
            continue;
        }
        if role != Role::Leader {
            if ks.role == "leader" {
                take_over(&st, &rx, ks.term);
            }
            continue;
        }
        if last_promote.elapsed() >= PROMOTE_EVERY {
            last_promote = Instant::now();
            if let Some(h) = st.lock().unwrap().ha.as_ref() {
                promote_learners(h);
            }
        }
        // 写前复制：调度器绑好的 Pod 等包含绑定的事务提交以后，才把 RUN 发给节点
        let runs = std::mem::take(&mut st.lock().unwrap().held_runs);
        if runs.is_empty() {
            if last_beat.elapsed() >= HEARTBEAT {
                replicate(&st, false);
                last_beat = Instant::now();
            }
            continue;
        }
        let ok = replicate(&st, true);
        last_beat = Instant::now();
        let mut s = st.lock().unwrap();
        let leader = s.is_leader();
        if ok {
            for (node, line) in runs {
                if let Some(n) = s.nodes.get(&node) {
                    n.send(line);
                }
            }
        } else if leader {
            // 没提交：下一轮再试（不发 RUN，节点不会先跑起来）
            let later = std::mem::take(&mut s.held_runs);
            s.held_runs = runs;
            s.held_runs.extend(later);
        }
        // 不再是主副本：丢掉，新的主副本按提交过的状态接手
    }
}

/// 解析 `--peers 1=10.0.0.1:8080,2=10.0.0.2:8080,3=…`（各副本的 API 地址）。副本之间 Raft 的地址
/// 默认是同一个 IP、端口加 10000（大于 55535 时减 10000），也可以写成 `1=10.0.0.1:8080@10.0.0.1:2380`。
pub fn parse_peers(s: &str) -> Result<Vec<Peer>, String> {
    let mut v: Vec<Peer> = Vec::new();
    for p in s.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let (id, addr) = p
            .split_once('=')
            .ok_or_else(|| format!("peer {p:?} should look like 1=127.0.0.1:8080"))?;
        let id: u64 = id.parse().map_err(|_| format!("bad peer id in {p:?}"))?;
        if id == 0 {
            return Err(format!("peer ids start at 1 in {p:?}"));
        }
        let (api, raft) = match addr.split_once('@') {
            Some((a, r)) => (a, Some(r)),
            None => (addr, None),
        };
        let sa = api
            .parse::<std::net::SocketAddr>()
            .map_err(|_| format!("peer address must be IP:port in {p:?}"))?;
        let raft = match raft {
            Some(r) => r
                .parse::<std::net::SocketAddr>()
                .map_err(|_| format!("raft address must be IP:port in {p:?}"))?,
            None => {
                let mut r = sa;
                let port = sa.port();
                r.set_port(if port <= 55535 {
                    port + 10000
                } else {
                    port - 10000
                });
                r
            }
        };
        if v.iter().any(|x| x.id == id) {
            return Err(format!("duplicate peer id {id}"));
        }
        v.push(Peer {
            id,
            api: sa.to_string(),
            raft: raft.to_string(),
        });
    }
    if v.is_empty() {
        return Err("--peers is empty".into());
    }
    Ok(v)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// 只写了几个元素的拆开存的对象、跟随者只放了一个元素的次数（测试里看这两条路走到了没有）
    pub static PARTIAL_OPS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    pub static PUT_ITEMS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    pub static MEMBER_OPS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    pub static PUT_MEMBERS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    /// 在一个模拟的键值表上执行操作（Put、单键和前缀 Delete）。
    fn run_ops(kv: &mut BTreeMap<Vec<u8>, Vec<u8>>, ops: &[ReqOp]) {
        for o in ops {
            match o {
                ReqOp::Put(p) => {
                    kv.insert(p.key.clone(), p.value.clone());
                }
                ReqOp::Delete(d) if d.range_end.is_empty() => {
                    kv.remove(&d.key);
                }
                ReqOp::Delete(d) => kv.retain(|k, _| !(*k >= d.key && *k < d.range_end)),
                _ => panic!("unexpected op"),
            }
        }
    }

    fn mirror_of(kv: &BTreeMap<Vec<u8>, Vec<u8>>) -> Json {
        let mut m = Mirror::default();
        for (k, v) in kv {
            m.apply_kv(k, Some(v));
        }
        m.to_json().unwrap()
    }

    #[test]
    fn state_changes_become_per_object_operations() {
        let st = crate::new_state();
        let mut s = st.lock().unwrap();
        crate::storage::bootstrap(&mut s);
        let a = crate::persist::snapshot(&s);
        for i in 0..5 {
            s.submit(crate::state::TaskSpec {
                src: format!("{i} ."),
                ..Default::default()
            });
        }
        let b = crate::persist::snapshot(&s);
        let id = *s.tasks.keys().next().unwrap();
        s.tasks.get_mut(&id).unwrap().output = "changed".into();
        let last = *s.tasks.keys().last().unwrap();
        s.delete_pod(last);
        let c = crate::persist::snapshot(&s);
        let (ja, jb, jc) = (
            Json::parse(&a).unwrap(),
            Json::parse(&b).unwrap(),
            Json::parse(&c).unwrap(),
        );
        assert_eq!(ja.to_string(), a, "snapshots round-trip through Json");
        let mut kv = BTreeMap::new();
        run_ops(&mut kv, &ops(&Json::Null, &ja));
        assert_eq!(canonical(&mirror_of(&kv)), canonical(&ja));
        run_ops(&mut kv, &ops(&ja, &jb));
        assert_eq!(canonical(&mirror_of(&kv)), canonical(&jb));
        let o3 = ops(&jb, &jc);
        run_ops(&mut kv, &o3);
        assert_eq!(canonical(&mirror_of(&kv)), canonical(&jc));
        // 第三步只写了变了的那个 Pod、删了被删的 Pod（加上顺序），不碰其他 Pod
        let puts: Vec<String> = o3
            .iter()
            .filter_map(|o| match o {
                ReqOp::Put(p) => Some(String::from_utf8_lossy(&p.key).into_owned()),
                _ => None,
            })
            .collect();
        assert!(
            puts.iter().any(|k| k.ends_with(&format!("/#{id}"))),
            "{puts:?}"
        );
        assert!(
            o3.iter().any(|o| matches!(o, ReqOp::Delete(d)
                if String::from_utf8_lossy(&d.key).ends_with(&format!("/#{last}")))),
            "{o3:?}"
        );
        let bytes: u64 = o3.iter().map(op_bytes).sum();
        assert!((bytes as usize) < c.len() / 2, "{bytes} vs {}", c.len());
        // 没变就没有操作
        assert!(ops(&jc, &jc).is_empty());
    }

    #[test]
    fn big_objects_replicate_only_their_changed_parts() {
        let st = crate::new_state();
        let crd = r#"{"apiVersion":"apiextensions.k8s.io/v1","kind":"CustomResourceDefinition",
          "metadata":{"name":"widgets.example.com"},
          "spec":{"group":"example.com","scope":"Namespaced",
            "names":{"plural":"widgets","singular":"widget","kind":"Widget"},
            "versions":[{"name":"v1","served":true,"storage":true,
              "schema":{"openAPIV3Schema":{"type":"object","x-kubernetes-preserve-unknown-fields":true}}}]}}"#;
        assert_eq!(
            call(
                &st,
                "POST",
                "/apis/apiextensions.k8s.io/v1/customresourcedefinitions",
                crd
            ),
            201
        );
        for i in 0..20 {
            let body = format!(
                r#"{{"apiVersion":"example.com/v1","kind":"Widget","metadata":{{"name":"w{i}"}},"spec":{{"size":{i}}}}}"#
            );
            assert_eq!(
                call(
                    &st,
                    "POST",
                    "/apis/example.com/v1/namespaces/default/widgets",
                    &body
                ),
                201
            );
        }
        let id = st.lock().unwrap().submit(crate::state::TaskSpec {
            src: format!("{} .", "1 ".repeat(2000)),
            fuel: 1000,
            ..Default::default()
        });
        let mut tip = Tip::default();
        let mut kv = BTreeMap::new();
        let first = gen_ops(&mut st.lock().unwrap(), &mut tip, true);
        run_ops(&mut kv, &first);
        let follower = crate::new_state();
        crate::persist::restore(&mut follower.lock().unwrap(), &mirror_of(&kv).to_string())
            .unwrap();
        // Pod 的 phase 和一个自定义对象变了
        {
            let mut s = st.lock().unwrap();
            let t = s.tasks.get_mut(&id).unwrap();
            t.phase = crate::state::Phase::Running;
            t.node = Some("n1".into());
        }
        assert_eq!(
            call(
                &st,
                "PATCH",
                "/apis/example.com/v1/namespaces/default/widgets/w7",
                r#"{"spec":{"size":70}}"#
            ),
            200
        );
        let ops2 = gen_ops(&mut st.lock().unwrap(), &mut tip, false);
        let keys: Vec<String> = ops2
            .iter()
            .filter_map(|o| match o {
                ReqOp::Put(p) => Some(String::from_utf8_lossy(&p.key).into_owned()),
                _ => None,
            })
            .collect();
        assert!(
            keys.contains(&format!("/ak/m/pods/#{id}/phase")),
            "{keys:?}"
        );
        assert!(
            keys.contains(&"/ak/m/custom/n:widgets.example.com/items[default|w7]".to_string()),
            "{keys:?}"
        );
        assert!(
            !keys
                .iter()
                .any(|k| k.ends_with("/spec") || k.contains("items[default|w8]")),
            "{keys:?}"
        );
        let bytes: u64 = ops2.iter().map(op_bytes).sum();
        let whole = crate::persist::snapshot(&st.lock().unwrap()).len() as u64;
        assert!(
            bytes < 1500,
            "{bytes} bytes for a phase change and one custom object (state is {whole})"
        );
        let events = run_ops_events(&mut kv, &ops2);
        let snap = crate::persist::snapshot(&st.lock().unwrap());
        assert_eq!(
            canonical(&mirror_of(&kv)),
            canonical(&Json::parse(&snap).unwrap())
        );
        // 跟随者按已提交的状态拼出整个对象
        let mut applied = Mirror::default();
        for (k, v) in &kv {
            applied.apply_kv(k, Some(v));
        }
        let mut f = follower.lock().unwrap();
        let mut done = HashSet::new();
        for (k, v) in &events {
            apply_event(
                &mut f,
                k,
                v.as_deref(),
                &mut done,
                &|_, fd, o| applied.object(fd, o),
                &|_, fd, o, p| applied.part(fd, o, p),
            )
            .unwrap();
        }
        assert_eq!(crate::persist::snapshot(&f), snap);
        // 删掉拆开存的对象：标记和各部分都删掉
        drop(f);
        st.lock().unwrap().delete_pod(id);
        let ops3 = gen_ops(&mut st.lock().unwrap(), &mut tip, false);
        run_ops(&mut kv, &ops3);
        assert!(!kv
            .keys()
            .any(|k| k.starts_with(format!("/ak/m/pods/#{id}/").as_bytes())));
    }

    #[test]
    fn the_leader_check_does_not_depend_on_object_order() {
        let st = crate::new_state();
        for kind in ["configmaps", "secrets"] {
            let body = r#"{"metadata":{"name":"same","annotations":{"a":"1"}}}"#;
            assert_eq!(
                call(
                    &st,
                    "POST",
                    &format!("/api/v1/namespaces/default/{kind}"),
                    body
                ),
                201
            );
        }
        let mut tip = Tip::default();
        let mut s = st.lock().unwrap();
        gen_ops(&mut s, &mut tip, true);
        let want = Json::parse(&crate::persist::snapshot(&s)).unwrap();
        assert_eq!(canonical(&want), canonical(&tip.to_json().unwrap()));
    }

    #[test]
    fn fields_can_switch_between_lists_and_values() {
        let a = Json::parse(r#"{"x":[{"name":"a"},{"name":"b"}],"y":1}"#).unwrap();
        let b = Json::parse(r#"{"y":2,"x":[{"name":"a"},{"name":"a"}]}"#).unwrap();
        let c = Json::parse(r#"{"x":[{"name":"c"}],"z":[]}"#).unwrap();
        let mut kv = BTreeMap::new();
        for (old, new) in [(&Json::Null, &a), (&a, &b), (&b, &c), (&c, &a)] {
            run_ops(&mut kv, &ops(old, new));
            assert_eq!(canonical(&mirror_of(&kv)), canonical(new));
        }
        // 换成普通值时旧的对象键都删掉了
        run_ops(&mut kv, &ops(&a, &b));
        assert!(!kv.keys().any(|k| k.starts_with(b"/ak/e/")), "{kv:?}");
    }

    #[test]
    fn peers_parse_with_default_and_explicit_raft_addresses() {
        let p =
            parse_peers("1=127.0.0.1:8080, 2=127.0.0.1:60000,3=10.0.0.3:80@10.0.0.3:2380").unwrap();
        assert_eq!(p[0].raft, "127.0.0.1:18080");
        assert_eq!(p[1].raft, "127.0.0.1:50000");
        assert_eq!(p[2].api, "10.0.0.3:80");
        assert_eq!(p[2].raft, "10.0.0.3:2380");
        assert!(parse_peers("1=x").is_err());
        assert!(parse_peers("1=127.0.0.1:1,1=127.0.0.1:2").is_err());
        assert!(parse_peers("").is_err());
    }

    fn free_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    fn peer(id: u64) -> Peer {
        Peer {
            id,
            api: format!("127.0.0.1:{}", free_port()),
            raft: format!("127.0.0.1:{}", free_port()),
        }
    }

    fn start(id: u64, peers: &[Peer], dir: &std::path::Path, token: &str) -> Shared {
        start_as(id, peers, dir, token, false)
    }

    fn start_as(id: u64, peers: &[Peer], dir: &std::path::Path, token: &str, join: bool) -> Shared {
        let st = crate::new_state();
        let h = HaState::new(HaConfig {
            id,
            peers: peers.to_vec(),
            token: token.into(),
            dir: Some(dir.join(format!("r{id}"))),
            join,
        })
        .unwrap();
        st.lock().unwrap().ha = Some(h);
        boot(&st);
        let s2 = st.clone();
        thread::spawn(move || run(s2));
        st
    }

    fn wait(what: &str, secs: u64, f: impl Fn() -> bool) {
        let end = Instant::now() + Duration::from_secs(secs);
        while !f() {
            assert!(Instant::now() < end, "timed out waiting for {what}");
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// 3 个副本选出主副本，主副本的改动作为事务提交后跟随者的状态一样，跟随者不回答读请求；
    /// 令牌不对的副本连不进集群。
    #[test]
    fn three_replicas_replicate_through_akv() {
        let dir = std::env::temp_dir().join(format!("ak-ha-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let peers: Vec<Peer> = (1..=3).map(peer).collect();
        let sts: Vec<Shared> = (1..=3).map(|i| start(i, &peers, &dir, "t")).collect();
        let leader = || sts.iter().position(|s| s.lock().unwrap().is_leader());
        wait("a leader", 15, || leader().is_some());
        let l = leader().unwrap();
        {
            let mut s = sts[l].lock().unwrap();
            crate::storage::bootstrap(&mut s);
            for i in 0..3 {
                s.submit(crate::state::TaskSpec {
                    src: format!("{i} ."),
                    fuel: 1000,
                    ..Default::default()
                });
            }
        }
        assert!(replicate(&sts[l], true));
        assert!(read_ok(&sts[l]));
        let want = crate::persist::snapshot(&sts[l].lock().unwrap());
        for (i, s) in sts.iter().enumerate() {
            if i == l {
                continue;
            }
            assert!(!read_ok(s), "a follower does not answer reads");
            wait("the follower applies the transaction", 10, || {
                crate::persist::snapshot(&s.lock().unwrap()) == want
            });
            let api = s.lock().unwrap().ha.as_ref().unwrap().leader_api();
            assert_eq!(api.as_deref(), Some(peers[l].api.as_str()));
        }
        let status = sts[l].lock().unwrap().ha.as_ref().unwrap().status_json();
        assert!(status.contains(r#""role":"leader""#), "{status}");
        // 跟随者头一次拿到状态时是整个装上的（不检查）：再提交一次，让它们增量应用
        sts[l].lock().unwrap().submit(crate::state::TaskSpec {
            src: "3 .".into(),
            fuel: 1000,
            ..Default::default()
        });
        assert!(replicate(&sts[l], true));
        let want = crate::persist::snapshot(&sts[l].lock().unwrap());
        for (i, s) in sts.iter().enumerate() {
            if i != l {
                wait("the follower applies the second transaction", 10, || {
                    crate::persist::snapshot(&s.lock().unwrap()) == want
                });
            }
        }
        // 交叉检查（测试里总是开着）：增量的结果和整个状态一样
        for st in &sts {
            let h = st.lock().unwrap();
            let h = h.ha.as_ref().unwrap();
            assert!(h.check_runs > 0, "{}", h.status_json());
            assert_eq!(
                h.check_leader_bad + h.check_follower_bad,
                0,
                "{}",
                h.status_json()
            );
        }
        assert!(status.contains(r#""store":"akv""#), "{status}");
        // 令牌不对的副本连不进来：拿不到日志，也当不上主副本
        let mut odd = peers.clone();
        odd.push(peer(9));
        let intruder = start(9, &odd, &dir, "wrong");
        thread::sleep(Duration::from_secs(3));
        assert!(!intruder.lock().unwrap().is_leader());
        assert_eq!(intruder.lock().unwrap().tasks.len(), 0);
    }
    fn voters(st: &Shared) -> Vec<u64> {
        let s = st.lock().unwrap();
        let ks = s.ha.as_ref().unwrap().kv.status();
        ks.members
            .values()
            .filter(|m| !m.learner)
            .map(|m| m.id)
            .collect()
    }

    /// 在线改成员：加第 4 个副本（learner，追上以后自动升为投票成员，状态和主副本一样），
    /// 删掉主副本自己（它退位，剩下的选出新主副本，数据都在），再删一个跟随者。
    #[test]
    fn members_join_and_leave_online() {
        let dir = std::env::temp_dir().join(format!("ak-ha-members-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut peers: Vec<Peer> = (1..=3).map(peer).collect();
        let mut sts: Vec<Shared> = (1..=3).map(|i| start(i, &peers, &dir, "t")).collect();
        let leader = |sts: &[Shared]| {
            sts.iter().position(|s| {
                s.lock().unwrap().is_leader() && !s.lock().unwrap().ha.as_ref().unwrap().removed()
            })
        };
        wait("a leader", 15, || leader(&sts).is_some());
        let l = leader(&sts).unwrap();
        {
            let mut s = sts[l].lock().unwrap();
            crate::storage::bootstrap(&mut s);
            for i in 0..150 {
                s.submit(crate::state::TaskSpec {
                    src: format!("{i} ."),
                    fuel: 1000,
                    ..Default::default()
                });
            }
        }
        assert!(replicate(&sts[l], true));
        // 加第 4 个副本
        let p4 = peer(4);
        let body = format!(r#"{{"id":4,"api":"{}","raft":"{}"}}"#, p4.api, p4.raft);
        let (code, out) = members_api(&sts[l], "POST", "/ha/members", &body);
        assert_eq!(code, 201, "{out}");
        assert!(out.contains(r#""learner":true"#), "{out}");
        let (code, out) = members_api(&sts[l], "POST", "/ha/members", &body);
        assert_eq!(code, 409, "{out}");
        peers.push(p4);
        sts.push(start_as(4, &peers, &dir, "t", true));
        // 一边写一边追
        for i in 0..20 {
            {
                let mut s = sts[l].lock().unwrap();
                s.submit(crate::state::TaskSpec {
                    src: format!("late {i} ."),
                    fuel: 1000,
                    ..Default::default()
                });
            }
            assert!(replicate(&sts[l], true));
        }
        wait("replica 4 is promoted to a voter", 20, || {
            voters(&sts[l]).contains(&4)
        });
        let want = crate::persist::snapshot(&sts[l].lock().unwrap());
        wait("replica 4 has the whole state", 20, || {
            crate::persist::snapshot(&sts[3].lock().unwrap()) == want
        });
        assert_eq!(
            sts[3]
                .lock()
                .unwrap()
                .ha
                .as_ref()
                .unwrap()
                .leader_api()
                .as_deref(),
            Some(peers[l].api.as_str()),
            "the new replica knows where to forward requests"
        );
        // 删掉主副本自己
        let old = l;
        let (code, out) = members_api(&sts[old], "DELETE", &format!("/ha/members/{}", old + 1), "");
        assert_eq!(code, 200, "{out}");
        wait("the removed leader steps down", 10, || {
            !sts[old].lock().unwrap().is_leader()
        });
        wait("the others elect a new leader", 20, || {
            leader(&sts).is_some_and(|i| i != old)
        });
        let nl = leader(&sts).unwrap();
        assert!(sts[old].lock().unwrap().ha.as_ref().unwrap().removed());
        assert!(!voters(&sts[nl]).contains(&(old as u64 + 1)));
        assert_eq!(sts[nl].lock().unwrap().tasks.len(), 170, "data is intact");
        // 再删一个跟随者，剩下两个照样提交
        let f = (0..4).find(|&i| i != old && i != nl).unwrap();
        let (code, out) = members_api(&sts[nl], "DELETE", &format!("/ha/members/{}", f + 1), "");
        assert_eq!(code, 200, "{out}");
        {
            let mut s = sts[nl].lock().unwrap();
            s.submit(crate::state::TaskSpec {
                src: "after .".into(),
                fuel: 1000,
                ..Default::default()
            });
        }
        assert!(replicate(&sts[nl], true));
        assert_eq!(voters(&sts[nl]).len(), 2);
        let (code, _) = members_api(&sts[nl], "DELETE", "/ha/members/99", "");
        assert_eq!(code, 404);
        for st in &sts {
            let h = st.lock().unwrap();
            let h = h.ha.as_ref().unwrap();
            assert_eq!(
                h.check_leader_bad + h.check_follower_bad,
                0,
                "{}",
                h.status_json()
            );
        }
    }

    /// 一批操作在模拟的键值表上执行，返回 watch 会收到的事件（键，新值；删掉的是 None）。
    fn run_ops_events(
        kv: &mut BTreeMap<Vec<u8>, Vec<u8>>,
        ops: &[ReqOp],
    ) -> Vec<(Vec<u8>, Option<Vec<u8>>)> {
        let mut ev = Vec::new();
        for o in ops {
            match o {
                ReqOp::Put(p) => {
                    kv.insert(p.key.clone(), p.value.clone());
                    ev.push((p.key.clone(), Some(p.value.clone())));
                }
                ReqOp::Delete(d) if d.range_end.is_empty() => {
                    if kv.remove(&d.key).is_some() {
                        ev.push((d.key.clone(), None));
                    }
                }
                ReqOp::Delete(d) => {
                    let gone: Vec<Vec<u8>> = kv
                        .keys()
                        .filter(|k| **k >= d.key && **k < d.range_end)
                        .cloned()
                        .collect();
                    for k in gone {
                        kv.remove(&k);
                        ev.push((k, None));
                    }
                }
                _ => panic!("unexpected op"),
            }
        }
        ev
    }

    pub(crate) fn call(st: &Shared, method: &str, path: &str, body: &str) -> u16 {
        let ctype = if method == "PATCH" {
            "application/merge-patch+json"
        } else {
            "application/json"
        };
        crate::k8s_api::route(
            &crate::api::Req {
                method: method.into(),
                path: path.into(),
                body: body.into(),
                ctype: ctype.into(),
                ..Default::default()
            },
            st,
        )
        .code
    }

    /// 随机改一下状态：API 的增删改（ConfigMap、Secret、Deployment、命名空间、Service、带注解的对象、
    /// 自定义资源）、控制器、节点报告的结果、直接改 Pod、Hook。
    pub(crate) fn mutate(st: &Shared, what: u64, r: u64) {
        let n = r % 7;
        let ns = "/api/v1/namespaces/default";
        match what {
            0 => {
                call(
                    st,
                    "POST",
                    &format!("{ns}/configmaps"),
                    &format!(r#"{{"metadata":{{"name":"cm-{n}"}},"data":{{"v":"{r}"}}}}"#),
                );
            }
            1 => {
                call(
                    st,
                    "PATCH",
                    &format!("{ns}/configmaps/cm-{n}"),
                    &format!(r#"{{"data":{{"w":"{r}"}}}}"#),
                );
            }
            2 => {
                call(st, "DELETE", &format!("{ns}/configmaps/cm-{n}"), "");
            }
            3 => {
                st.lock().unwrap().submit(crate::state::TaskSpec {
                    // 一半的 Pod 带一段长一点的程序（拆开存，按成员复制）
                    src: if r % 2 == 0 {
                        format!("{r} .")
                    } else {
                        format!("\\ pod {r}\n{}", ": w \"x\" emit ;\n".repeat(40))
                    },
                    fuel: 1000,
                    ..Default::default()
                });
            }
            4 => {
                let mut s = st.lock().unwrap();
                let ids: Vec<u64> = s.tasks.keys().copied().collect();
                if let Some(&id) = ids.get(r as usize % ids.len().max(1)) {
                    if r % 2 == 0 {
                        let t = s.tasks.get_mut(&id).unwrap();
                        t.phase = crate::state::Phase::Running;
                        t.node = Some("n1".into());
                        t.started = Some(r);
                    } else {
                        s.finish_task("n1", id, r % 3 != 0, format!("out {r}"), r % 100);
                    }
                }
            }
            5 => {
                let mut s = st.lock().unwrap();
                let ids: Vec<u64> = s.tasks.keys().copied().collect();
                if let Some(&id) = ids.get(r as usize % ids.len().max(1)) {
                    s.delete_pod(id);
                }
            }
            6 => {
                call(
                    st,
                    "POST",
                    "/apis/apps/v1/namespaces/default/deployments",
                    &format!(
                        r#"{{"metadata":{{"name":"d-{}"}},"spec":{{"replicas":{},"template":{{"metadata":{{"labels":{{"app":"d{}"}}}},"spec":{{"program":"{r} ."}}}}}}}}"#,
                        n % 3,
                        r % 3,
                        n % 3
                    ),
                );
            }
            7 => {
                call(
                    st,
                    "PATCH",
                    &format!("/apis/apps/v1/namespaces/default/deployments/d-{}", n % 3),
                    &format!(r#"{{"spec":{{"replicas":{}}}}}"#, r % 4),
                );
            }
            8 => {
                call(
                    st,
                    "DELETE",
                    &format!("/apis/apps/v1/namespaces/default/deployments/d-{}", n % 3),
                    "",
                );
            }
            9 => {
                call(
                    st,
                    "POST",
                    "/api/v1/namespaces",
                    &format!(
                        r#"{{"metadata":{{"name":"ns-{}","labels":{{"x":"{r}"}}}}}}"#,
                        n % 3
                    ),
                );
            }
            10 => {
                call(
                    st,
                    "DELETE",
                    &format!("/api/v1/namespaces/ns-{}", n % 3),
                    "",
                );
            }
            11 => {
                call(
                    st,
                    "POST",
                    &format!("{ns}/secrets"),
                    &format!(r#"{{"metadata":{{"name":"s-{n}"}},"stringData":{{"k":"{r}"}}}}"#),
                );
            }
            12 => {
                call(st, "DELETE", &format!("{ns}/secrets/s-{n}"), "");
            }
            13 => {
                call(
                    st,
                    "POST",
                    &format!("{ns}/services"),
                    &format!(
                        r#"{{"metadata":{{"name":"svc-{n}","annotations":{{"a":"{r}"}}}},"spec":{{"selector":{{"app":"x"}},"ports":[{{"port":80}}]}}}}"#
                    ),
                );
            }
            14 => {
                call(st, "DELETE", &format!("{ns}/services/svc-{n}"), "");
            }
            15 => {
                call(
                    st,
                    "POST",
                    "/apis/example.com/v1/namespaces/default/widgets",
                    &format!(
                        r#"{{"apiVersion":"example.com/v1","kind":"Widget","metadata":{{"name":"w-{n}"}},"spec":{{"size":{r}}}}}"#
                    ),
                );
            }
            16 => {
                call(
                    st,
                    "DELETE",
                    &format!("/apis/example.com/v1/namespaces/default/widgets/w-{n}"),
                    "",
                );
            }
            17 => {
                let mut s = st.lock().unwrap();
                if r % 2 == 0 {
                    s.add_hook("task.exit", "t", vec![], format!("{r} drop"));
                } else if let Some(&id) = s.hooks.keys().next() {
                    s.remove_hook(id);
                }
            }
            18 => {
                // 改一个已有的自定义对象（拆开存的对象里只改一个元素：主副本只写这个元素，跟随者只放这个元素）
                call(
                    st,
                    "PATCH",
                    &format!("/apis/example.com/v1/namespaces/default/widgets/w-{n}"),
                    &format!(r#"{{"spec":{{"size":{}}}}}"#, r + 1),
                );
            }
            19 => {
                // 只改 Pod 的状态（按顶层成员复制：主副本只序列化、只写这几个成员，跟随者只放这几个成员）
                let mut s = st.lock().unwrap();
                let ids: Vec<u64> = s.tasks.keys().copied().collect();
                if let Some(&id) = ids.get(r as usize % ids.len().max(1)) {
                    let t = s.tasks.get_mut(&id).unwrap();
                    t.served += r;
                    match r % 4 {
                        0 => t.pod_ip = Some(format!("10.0.0.{}", r % 250)),
                        1 => t.phase = crate::state::Phase::Pending,
                        2 => {
                            t.phase = crate::state::Phase::Running;
                            t.node = Some(format!("n{}", r % 3));
                        }
                        _ => t.output.push_str("more"),
                    }
                }
            }
            _ => crate::k8s::reconcile(&mut st.lock().unwrap()),
        }
    }

    /// 增量地生成操作（只看记下改过的对象）和整个比较两版状态（`ops`）的结果要一样：随机改动状态，
    /// 每一步两种操作各自在一个模拟的键值表上执行，拼出来的状态都等于整个状态的快照；跟随者按
    /// 增量操作的事件只改动对象，结果和按快照整个恢复一样。
    #[test]
    fn incremental_operations_match_the_full_diff() {
        let st = crate::new_state();
        {
            let mut s = st.lock().unwrap();
            crate::storage::bootstrap(&mut s);
            crate::auth::bootstrap(&mut s);
        }
        let crd = r#"{"apiVersion":"apiextensions.k8s.io/v1","kind":"CustomResourceDefinition",
          "metadata":{"name":"widgets.example.com"},
          "spec":{"group":"example.com","scope":"Namespaced",
            "names":{"plural":"widgets","singular":"widget","kind":"Widget"},
            "versions":[{"name":"v1","served":true,"storage":true,
              "schema":{"openAPIV3Schema":{"type":"object","x-kubernetes-preserve-unknown-fields":true}}}]}}"#;
        assert_eq!(
            call(
                &st,
                "POST",
                "/apis/apiextensions.k8s.io/v1/customresourcedefinitions",
                crd
            ),
            201
        );
        let follower = crate::new_state();
        let mut tip = Tip::default();
        let mut kv_inc = BTreeMap::new();
        let mut kv_full = BTreeMap::new();
        let mut prev = Json::Null;
        let mut rng: u64 = 0x2545_f491_4f6c_dd1d;
        let mut rand = move || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };
        let (mut puts_inc, mut puts_full) = (0usize, 0usize);
        let (mut bytes_inc, mut bytes_full) = (0u64, 0u64);
        for step in 0..600 {
            // 一次提交之间改几处
            for _ in 0..(rand() % 4) {
                let what = rand() % 21;
                mutate(&st, what, rand() % 1000);
            }
            let mut s = st.lock().unwrap();
            let inc = gen_ops(&mut s, &mut tip, step % 151 == 0);
            let snap = crate::persist::snapshot(&s);
            drop(s);
            let new = Json::parse(&snap).unwrap();
            let full = ops(&prev, &new);
            puts_inc += inc.len();
            puts_full += full.len();
            bytes_inc += inc.iter().map(op_bytes).sum::<u64>();
            bytes_full += full.iter().map(op_bytes).sum::<u64>();
            let events = run_ops_events(&mut kv_inc, &inc);
            run_ops(&mut kv_full, &full);
            prev = new.clone();
            let want = canonical(&new);
            assert_eq!(
                canonical(&mirror_of(&kv_inc)),
                want,
                "incremental, step {step}"
            );
            assert_eq!(
                canonical(&mirror_of(&kv_full)),
                want,
                "full diff, step {step}"
            );
            assert_eq!(canonical(&tip.to_json().unwrap()), want, "tip, step {step}");
            // 跟随者
            let mut f = follower.lock().unwrap();
            let mut touched = BTreeSet::new();
            let mut applied = Mirror::default();
            for (k, v) in &kv_inc {
                applied.apply_kv(k, Some(v));
            }
            let mut done = HashSet::new();
            for (k, v) in &events {
                let r = apply_event(
                    &mut f,
                    k,
                    v.as_deref(),
                    &mut done,
                    &|_, fd, o| applied.object(fd, o),
                    &|_, fd, o, p| applied.part(fd, o, p),
                );
                assert!(r.is_ok(), "step {step}: {}", String::from_utf8_lossy(k));
                touched.insert(r.unwrap());
            }
            crate::persist::after_update(&f, &touched);
            let mut fresh = State::default();
            crate::persist::restore(&mut fresh, &snap).unwrap();
            assert_eq!(
                crate::persist::snapshot(&f),
                crate::persist::snapshot(&fresh),
                "follower, step {step}"
            );
        }
        let s = st.lock().unwrap();
        eprintln!(
            "incremental: {puts_inc} operations ({bytes_inc} bytes), full diff: {puts_full} ({bytes_full} bytes); {} pods, {} configmaps, {} deployments, {} custom",
            s.tasks.len(),
            s.configmaps.len(),
            s.deployments.len(),
            s.custom.values().map(|m| m.len()).sum::<usize>()
        );
        // 自定义对象只写、只放改了的那个元素的路子走到了
        let (po, pi) = (
            PARTIAL_OPS.load(std::sync::atomic::Ordering::Relaxed),
            PUT_ITEMS.load(std::sync::atomic::Ordering::Relaxed),
        );
        eprintln!("partial objects: {po}, single items applied: {pi}");
        assert!(po > 10 && pi > 10, "partial {po} / items {pi}");
        // Pod 只序列化、只写改了的成员，跟随者只放这几个成员的路子也走到了
        let (mo, pm) = (
            MEMBER_OPS.load(std::sync::atomic::Ordering::Relaxed),
            PUT_MEMBERS.load(std::sync::atomic::Ordering::Relaxed),
        );
        eprintln!("pods by member: {mo}, single members applied: {pm}");
        assert!(mo > 10 && pm > 10, "members {mo} / put {pm}");
        assert!(
            puts_inc > 600 && !s.tasks.is_empty(),
            "the run did something"
        );
        // 拆开存的对象只写变了的部分：复制的字节数比按整个对象写少
        assert!(
            bytes_inc * 10 < bytes_full * 8,
            "field-level replication writes fewer bytes ({bytes_inc} vs {bytes_full})"
        );
    }

    /// 测量：1000 个 ConfigMap、200 个 Pod 时，主副本每次提交生成事务的时间和跟随者应用一次改动的时间。
    /// `cargo test -p ak-controller --release -- --ignored bench_replicate --nocapture`
    #[test]
    #[ignore]
    fn bench_replicate() {
        let dir = std::env::temp_dir().join(format!("ak-ha-bench-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let peers: Vec<Peer> = (1..=3).map(peer).collect();
        let sts: Vec<Shared> = (1..=3).map(|i| start(i, &peers, &dir, "t")).collect();
        let leader = || sts.iter().position(|s| s.lock().unwrap().is_leader());
        wait("a leader", 15, || leader().is_some());
        let l = leader().unwrap();
        // 量的是正常运行时的开销：不做交叉检查
        for s in &sts {
            s.lock().unwrap().ha.as_mut().unwrap().check = false;
        }
        {
            let mut s = sts[l].lock().unwrap();
            crate::storage::bootstrap(&mut s);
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
            for i in 0..200 {
                s.submit(crate::state::TaskSpec {
                    src: format!("{i} ."),
                    fuel: 1000,
                    ..Default::default()
                });
            }
            // 像样一点的 Pod：1 KiB 左右的程序、几个环境变量和标签（服务型 Pod 的状态一直在变）
            for i in 0..200 {
                let id = s.submit(crate::state::TaskSpec {
                    src: format!(
                        "\\ service {i}\n{}",
                        ": handle \"REQUEST\" env@ \"ok \" swap cat emit ;\n".repeat(20)
                    ),
                    fuel: 100_000,
                    env: (0..6)
                        .map(|k| crate::state::EnvVar::Value {
                            name: format!("VAR_{k}"),
                            value: format!("value {k} for pod {i}"),
                        })
                        .collect(),
                    ..Default::default()
                });
                let t = s.tasks.get_mut(&id).unwrap();
                t.meta.labels = vec![
                    ("app".into(), "svc".into()),
                    ("tier".into(), "backend".into()),
                ];
            }
        }
        assert!(replicate(&sts[l], true));
        let want = crate::persist::snapshot(&sts[l].lock().unwrap());
        for s in &sts {
            wait("followers catch up", 20, || {
                crate::persist::snapshot(&s.lock().unwrap()) == want
            });
        }
        let reset = |s: &Shared| {
            let mut g = s.lock().unwrap();
            let h = g.ha.as_mut().unwrap();
            h.rep_nanos = 0;
            h.rep_count = 0;
            h.apply_nanos = 0;
            h.apply_count = 0;
        };
        for s in &sts {
            reset(s);
        }
        let ids: Vec<u64> = sts[l].lock().unwrap().tasks.keys().copied().collect();
        let n = 50;
        for i in 0..n {
            {
                let mut s = sts[l].lock().unwrap();
                let id = ids[i % ids.len()];
                *s.tasks.get_mut(&id).unwrap().output = format!("output {i}");
            }
            assert!(replicate(&sts[l], true));
        }
        let want = crate::persist::snapshot(&sts[l].lock().unwrap());
        for s in &sts {
            wait("followers apply", 20, || {
                crate::persist::snapshot(&s.lock().unwrap()) == want
            });
        }
        let (busy_n, busy_ns) = {
            let g = sts[l].lock().unwrap();
            let h = g.ha.as_ref().unwrap();
            (h.rep_count, h.rep_nanos)
        };
        for _ in 0..n {
            replicate(&sts[l], false);
        }
        {
            let g = sts[l].lock().unwrap();
            let h = g.ha.as_ref().unwrap();
            let (c, ns) = (h.rep_count - busy_n, h.rep_nanos - busy_ns);
            eprintln!(
                "BENCH leader, nothing changed: {c} replicates, {:.1} us each",
                ns as f64 / c.max(1) as f64 / 1000.0
            );
        }
        let g = sts[l].lock().unwrap();
        let h = g.ha.as_ref().unwrap();
        let (rep_count, rep_nanos) = (busy_n, busy_ns);
        eprintln!(
            "BENCH state {} bytes; leader, one pod changed: {} replicates, {:.1} us each (includes the 200 ms heartbeat ones)",
            want.len(),
            rep_count,
            rep_nanos as f64 / rep_count.max(1) as f64 / 1000.0
        );
        let _ = h;
        drop(g);
        for (i, s) in sts.iter().enumerate() {
            if i == l {
                continue;
            }
            let g = s.lock().unwrap();
            let h = g.ha.as_ref().unwrap();
            eprintln!(
                "BENCH follower {}: {} applies, {:.1} us each",
                i + 1,
                h.apply_count,
                h.apply_nanos as f64 / h.apply_count.max(1) as f64 / 1000.0
            );
        }
    }

    /// 测量（字段级的改动）：1000 个 ConfigMap、200 个 Pod、一个 CRD 下 1000 个自定义对象时，
    /// 改一个 Pod、改一个自定义对象、什么都没改时主副本生成事务的时间和跟随者应用一次的时间。
    /// `cargo test -p ak-controller --release -- --ignored bench_replicate_fields --nocapture`
    #[test]
    #[ignore]
    fn bench_replicate_fields() {
        let dir = std::env::temp_dir().join(format!("ak-ha-benchf-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let peers: Vec<Peer> = (1..=3).map(peer).collect();
        let sts: Vec<Shared> = (1..=3).map(|i| start(i, &peers, &dir, "t")).collect();
        let leader = || sts.iter().position(|s| s.lock().unwrap().is_leader());
        wait("a leader", 15, || leader().is_some());
        let l = leader().unwrap();
        for s in &sts {
            s.lock().unwrap().ha.as_mut().unwrap().check = false;
        }
        let crd = "widgets.example.com".to_string();
        {
            let mut s = sts[l].lock().unwrap();
            crate::storage::bootstrap(&mut s);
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
            for i in 0..200 {
                s.submit(crate::state::TaskSpec {
                    src: format!("{i} ."),
                    fuel: 1000,
                    ..Default::default()
                });
            }
            // 像样一点的 Pod：1 KiB 左右的程序、几个环境变量和标签（服务型 Pod 的状态一直在变）
            for i in 0..200 {
                let id = s.submit(crate::state::TaskSpec {
                    src: format!(
                        "\\ service {i}\n{}",
                        ": handle \"REQUEST\" env@ \"ok \" swap cat emit ;\n".repeat(20)
                    ),
                    fuel: 100_000,
                    env: (0..6)
                        .map(|k| crate::state::EnvVar::Value {
                            name: format!("VAR_{k}"),
                            value: format!("value {k} for pod {i}"),
                        })
                        .collect(),
                    ..Default::default()
                });
                let t = s.tasks.get_mut(&id).unwrap();
                t.meta.labels = vec![
                    ("app".into(), "svc".into()),
                    ("tier".into(), "backend".into()),
                ];
            }
            for i in 0..1000 {
                let obj = Json::parse(&format!(
                    r#"{{"apiVersion":"example.com/v1","kind":"Widget","metadata":{{"name":"w-{i}","namespace":"default","labels":{{"app":"bench"}}}},"spec":{{"size":{i},"color":"red","note":"a custom object with a little text in it"}},"status":{{"phase":"Ready","observed":{i}}}}}"#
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
        assert!(replicate(&sts[l], true));
        let want = crate::persist::snapshot(&sts[l].lock().unwrap());
        for s in &sts {
            wait("followers catch up", 30, || {
                crate::persist::snapshot(&s.lock().unwrap()) == want
            });
        }
        let ids: Vec<u64> = sts[l].lock().unwrap().tasks.keys().copied().collect();
        let n = 50;
        let measure = |what: &str, change: &dyn Fn(&mut State, usize)| {
            for s in &sts {
                let mut g = s.lock().unwrap();
                let h = g.ha.as_mut().unwrap();
                h.rep_nanos = 0;
                h.rep_count = 0;
                h.apply_nanos = 0;
                h.apply_count = 0;
            }
            for i in 0..n {
                change(&mut sts[l].lock().unwrap(), i);
                assert!(replicate(&sts[l], true));
            }
            let want = crate::persist::snapshot(&sts[l].lock().unwrap());
            for s in &sts {
                wait("followers apply", 30, || {
                    crate::persist::snapshot(&s.lock().unwrap()) == want
                });
            }
            let g = sts[l].lock().unwrap();
            let h = g.ha.as_ref().unwrap();
            let lead = h.rep_nanos as f64 / h.rep_count.max(1) as f64 / 1000.0;
            drop(g);
            let mut fol = Vec::new();
            for (i, s) in sts.iter().enumerate() {
                if i != l {
                    let g = s.lock().unwrap();
                    let h = g.ha.as_ref().unwrap();
                    fol.push(h.apply_nanos as f64 / h.apply_count.max(1) as f64 / 1000.0);
                }
            }
            eprintln!(
                "BENCHF {what}: leader {lead:.1} us per replicate, followers {:.1} / {:.1} us per apply",
                fol[0], fol[1]
            );
        };
        measure("one pod changed", &|s, i| {
            let id = ids[i % ids.len()];
            *s.tasks.get_mut(&id).unwrap().output = format!("output {i}");
        });
        let big: Vec<u64> = {
            let g = sts[l].lock().unwrap();
            g.tasks
                .iter()
                .filter(|(_, t)| t.spec.fuel == 100_000)
                .map(|(k, _)| *k)
                .collect()
        };
        measure("one pod's status changed (1 KiB program)", &|s, i| {
            let id = big[i % big.len()];
            let t = s.tasks.get_mut(&id).unwrap();
            t.served += 1;
            t.phase = if i % 2 == 0 {
                crate::state::Phase::Running
            } else {
                crate::state::Phase::Pending
            };
        });
        measure("one custom object of 1000 changed", &|s, i| {
            let key = ("default".to_string(), format!("w-{}", (i * 37) % 1000));
            let o = s.custom.get_mut(&crd).unwrap().get_mut(&key).unwrap();
            o.obj.set(
                "status",
                Json::parse(&format!(r#"{{"phase":"Ready","observed":{i}}}"#)).unwrap(),
            );
        });
        measure("nothing changed", &|_, _| {});
        eprintln!("BENCHF state {} bytes", want.len());
    }
}
