//! Kubernetes 的 protobuf 编码（`application/vnd.kubernetes.protobuf`），按消息表做的通用编解码。
//!
//! 消息表 `pbschema.txt` 由 `scripts/gen-pbschema.py` 从 k8s.io/api 和 k8s.io/apimachinery 的
//! `generated.proto` 和 Go 的结构体标签生成：内置资源各个 GA 组版本（core/v1、apps/v1、batch/v1……）
//! 的所有消息，每个字段的号、类型、JSON 名，`json:",inline"` 的内嵌消息，以及 omitempty 的非指针
//! 标量（解码时零值省掉，和 Go 的 encoding/json 一样）。
//!
//! - 回答：akd 的回答是 JSON，`encode_resp` 按 `apiVersion` / `kind` 找到消息，JSON → protobuf，
//!   套上 `k8s\0` + runtime.Unknown 的信封。表里没有的字段（akd 自己的扩展，比如 Pod 的 `program`）
//!   丢掉，和 Kubernetes 的 typed 客户端看不到不认识的字段一样。
//! - watch：`application/vnd.kubernetes.protobuf;stream=watch`，每个事件是 4 字节大端长度加
//!   meta.v1.WatchEvent（不带信封），事件里的对象是带信封的 protobuf（`watch_frame`）。
//! - 请求体：`decode_envelope` 把 kubectl / client-go 发的 protobuf 请求体转回 JSON（`pb.rs` 手写的
//!   那几种以外的所有内置类型都走这里）。
//!
//! 特殊消息按 Kubernetes 的 JSON 写法转换：Time（RFC 3339，秒）、MicroTime（6 位小数）、Duration
//! （Go 的时长写法）、Quantity（字符串）、IntOrString（数字或字符串）、RawExtension / FieldsV1
//! （原样的 JSON）、Verbs / ExtraValue 这种切片类型（JSON 数组）。
use crate::json::Json;
use std::collections::HashMap;
use std::sync::OnceLock;

const SCHEMA: &str = include_str!("pbschema.txt");

/// protobuf 的媒体类型
pub const MEDIA: &str = "application/vnd.kubernetes.protobuf";

#[derive(Debug, Clone, Copy, PartialEq)]
enum Sc {
    Str,
    I32,
    I64,
    U32,
    U64,
    Bool,
    Bytes,
    F64,
    F32,
}

#[derive(Debug, Clone)]
enum Ty {
    Sc(Sc),
    Msg(usize),
    /// map<string, 值>
    Map(Box<Ty>),
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Sp {
    None,
    Time,
    MicroTime,
    Duration,
    FieldsV1,
    Quantity,
    IntOrStr,
    Raw,
    /// 只有一个 `repeated items` 字段的切片类型（meta.v1.Verbs、ExtraValue）：JSON 里是数组
    List,
    /// apiextensions 的 JSONSchemaPropsOrArray：JSON 里是 schema（字段 1）或 schema 的数组（字段 2）
    OrArray,
    /// JSONSchemaPropsOrBool：JSON 里是布尔（字段 1 `allows`）或 schema（字段 2，`allows` 是 true）
    OrBool,
    /// JSONSchemaPropsOrStringArray：JSON 里是 schema（字段 1）或字符串数组（字段 2）
    OrStrArr,
}

#[derive(Debug, Clone)]
struct Fld {
    json: String,
    num: u64,
    rep: bool,
    inline: bool,
    omit_zero: bool,
    ty: Ty,
}

#[derive(Debug)]
struct Msg {
    sp: Sp,
    fields: Vec<Fld>,
}

struct Table {
    msgs: Vec<Msg>,
    by_name: HashMap<String, usize>,
}

fn table() -> &'static Table {
    static T: OnceLock<Table> = OnceLock::new();
    T.get_or_init(|| {
        let lines: Vec<&str> = SCHEMA
            .lines()
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .collect();
        let mut by_name = HashMap::new();
        for (i, l) in lines.iter().enumerate() {
            let head = l.split(' ').next().unwrap_or("");
            let name = head.split('!').next().unwrap_or(head);
            by_name.insert(name.to_string(), i);
        }
        let ty_of = |t: &str| -> Ty {
            fn one(t: &str, by_name: &HashMap<String, usize>) -> Ty {
                match t {
                    "s" => Ty::Sc(Sc::Str),
                    "i32" => Ty::Sc(Sc::I32),
                    "i64" => Ty::Sc(Sc::I64),
                    "u32" => Ty::Sc(Sc::U32),
                    "u64" => Ty::Sc(Sc::U64),
                    "b" => Ty::Sc(Sc::Bool),
                    "y" => Ty::Sc(Sc::Bytes),
                    "d" => Ty::Sc(Sc::F64),
                    "f" => Ty::Sc(Sc::F32),
                    _ if t.starts_with('{') => Ty::Map(Box::new(one(&t[1..t.len() - 1], by_name))),
                    // 表里没有的消息（不应该出现）：当成字节
                    _ => by_name
                        .get(t)
                        .map(|&i| Ty::Msg(i))
                        .unwrap_or(Ty::Sc(Sc::Bytes)),
                }
            }
            one(t, &by_name)
        };
        let mut msgs = Vec::with_capacity(lines.len());
        for l in &lines {
            let mut parts = l.split(' ');
            let head = parts.next().unwrap_or("");
            let sp = match head.split_once('!').map(|x| x.1) {
                Some("time") => Sp::Time,
                Some("microtime") => Sp::MicroTime,
                Some("duration") => Sp::Duration,
                Some("fieldsv1") => Sp::FieldsV1,
                Some("quantity") => Sp::Quantity,
                Some("intorstr") => Sp::IntOrStr,
                Some("raw") => Sp::Raw,
                Some("list") => Sp::List,
                Some("orarray") => Sp::OrArray,
                Some("orbool") => Sp::OrBool,
                Some("orstrarr") => Sp::OrStrArr,
                _ => Sp::None,
            };
            let mut fields = Vec::new();
            for f in parts {
                let mut f = f;
                let (mut rep, mut inline, mut omit_zero) = (false, false, false);
                loop {
                    match f.as_bytes().first() {
                        Some(b'*') => rep = true,
                        Some(b'^') => inline = true,
                        Some(b'~') => omit_zero = true,
                        _ => break,
                    }
                    f = &f[1..];
                }
                let Some((json, rest)) = f.split_once('=') else {
                    continue;
                };
                let Some((num, t)) = rest.split_once(':') else {
                    continue;
                };
                fields.push(Fld {
                    json: json.to_string(),
                    num: num.parse().unwrap_or(0),
                    rep,
                    inline,
                    omit_zero,
                    ty: ty_of(t),
                });
            }
            msgs.push(Msg { sp, fields });
        }
        Table { msgs, by_name }
    })
}

/// API 组 → 消息表里的包名前缀
fn pkg_of_group(group: &str) -> Option<&'static str> {
    Some(match group {
        "" => "core",
        "apps" => "apps",
        "batch" => "batch",
        "policy" => "policy",
        "autoscaling" => "autoscaling",
        "rbac.authorization.k8s.io" => "rbac",
        "networking.k8s.io" => "networking",
        "storage.k8s.io" => "storage",
        "coordination.k8s.io" => "coordination",
        "discovery.k8s.io" => "discovery",
        "events.k8s.io" => "events",
        "certificates.k8s.io" => "certificates",
        "admissionregistration.k8s.io" => "admissionregistration",
        "admission.k8s.io" => "admission",
        "authentication.k8s.io" => "authentication",
        "authorization.k8s.io" => "authorization",
        "scheduling.k8s.io" => "scheduling",
        "node.k8s.io" => "node",
        "flowcontrol.apiserver.k8s.io" => "flowcontrol",
        "resource.k8s.io" => "resource",
        "meta.k8s.io" => "meta",
        "apidiscovery.k8s.io" => "apidiscovery",
        "apiextensions.k8s.io" => "apiextensions",
        "apiregistration.k8s.io" => "apiregistration",
        _ => return None,
    })
}

/// `apiVersion` + `kind` → 消息。Status、DeleteOptions 这些 meta 的类型在每个组版本里都能用。
fn find(api_version: &str, kind: &str) -> Option<usize> {
    let t = table();
    let (group, version) = match api_version.split_once('/') {
        Some((g, v)) => (g, v),
        None => ("", api_version),
    };
    if let Some(p) = pkg_of_group(group) {
        if let Some(&i) = t.by_name.get(&format!("{p}/{version}.{kind}")) {
            return Some(i);
        }
    }
    t.by_name.get(&format!("meta/v1.{kind}")).copied()
}

/// 这个 apiVersion / kind 有 protobuf 编码吗
pub fn known(api_version: &str, kind: &str) -> bool {
    find(api_version, kind).is_some()
}

// ------------------------------------------------------------------ 编码

fn varint(out: &mut Vec<u8>, mut v: u64) {
    loop {
        let c = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(c);
            return;
        }
        out.push(c | 0x80);
    }
}

fn key(out: &mut Vec<u8>, num: u64, wire: u64) {
    varint(out, (num << 3) | wire);
}

fn put_bytes(out: &mut Vec<u8>, num: u64, b: &[u8]) {
    key(out, num, 2);
    varint(out, b.len() as u64);
    out.extend_from_slice(b);
}

fn json_text(j: &Json) -> Option<String> {
    match j {
        Json::Str(s) => Some(s.clone()),
        Json::Num(_) | Json::Bool(_) => Some(j.to_string()),
        _ => None,
    }
}

fn json_num(j: &Json) -> Option<f64> {
    match j {
        Json::Num(n) => Some(*n),
        Json::Str(s) => s.trim().parse().ok(),
        Json::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        _ => None,
    }
}

fn enc_scalar(out: &mut Vec<u8>, num: u64, sc: Sc, j: &Json) {
    match sc {
        Sc::Str => {
            if let Some(s) = json_text(j) {
                put_bytes(out, num, s.as_bytes());
            }
        }
        Sc::Bytes => {
            if let Json::Str(s) = j {
                let b = crate::json::b64_decode(s).unwrap_or_else(|| s.as_bytes().to_vec());
                put_bytes(out, num, &b);
            }
        }
        Sc::Bool => {
            let b = match j {
                Json::Bool(b) => *b,
                Json::Str(s) => s == "true",
                Json::Num(n) => *n != 0.0,
                _ => return,
            };
            key(out, num, 0);
            varint(out, b as u64);
        }
        Sc::I32 | Sc::I64 | Sc::U32 | Sc::U64 => {
            let Some(n) = json_num(j) else { return };
            key(out, num, 0);
            // 负数按 64 位补码（proto2 的 int32 / int64 都是这样）
            let v = if n < 0.0 {
                (n as i64) as u64
            } else if sc == Sc::I32 {
                n as i32 as i64 as u64
            } else {
                n as u64
            };
            varint(out, v);
        }
        Sc::F64 => {
            let Some(n) = json_num(j) else { return };
            key(out, num, 1);
            out.extend_from_slice(&n.to_le_bytes());
        }
        Sc::F32 => {
            let Some(n) = json_num(j) else { return };
            key(out, num, 5);
            out.extend_from_slice(&(n as f32).to_le_bytes());
        }
    }
}

/// 一个值（不是 repeated 的一项）
fn enc_value(out: &mut Vec<u8>, num: u64, ty: &Ty, j: &Json) {
    match ty {
        Ty::Sc(sc) => enc_scalar(out, num, *sc, j),
        Ty::Msg(m) => {
            if let Some(b) = enc_msg(*m, j) {
                put_bytes(out, num, &b);
            }
        }
        Ty::Map(v) => {
            let Json::Obj(o) = j else { return };
            for (k, x) in o {
                if matches!(x, Json::Null) {
                    continue;
                }
                let mut e = Vec::new();
                put_bytes(&mut e, 1, k.as_bytes());
                enc_value(&mut e, 2, v, x);
                put_bytes(out, num, &e);
            }
        }
    }
}

/// JSON → 一个消息的字节；JSON 的形状对不上时 None（这个字段不写）
fn enc_msg(m: usize, j: &Json) -> Option<Vec<u8>> {
    let msg = &table().msgs[m];
    let mut out = Vec::new();
    match msg.sp {
        Sp::Time | Sp::MicroTime => {
            let (s, ns) = parse_time(j.str()?)?;
            key(&mut out, 1, 0);
            varint(&mut out, s as u64);
            if msg.sp == Sp::MicroTime && ns != 0 {
                key(&mut out, 2, 0);
                varint(&mut out, ns as u64);
            }
            return Some(out);
        }
        Sp::Duration => {
            let ns = match j {
                Json::Str(s) => parse_duration(s)?,
                Json::Num(n) => *n as i64,
                _ => return None,
            };
            key(&mut out, 1, 0);
            varint(&mut out, ns as u64);
            return Some(out);
        }
        Sp::Quantity => {
            put_bytes(&mut out, 1, json_text(j)?.as_bytes());
            return Some(out);
        }
        Sp::IntOrStr => {
            match j {
                Json::Num(n) => {
                    key(&mut out, 1, 0);
                    varint(&mut out, 0);
                    key(&mut out, 2, 0);
                    varint(&mut out, (*n as i32) as i64 as u64);
                }
                Json::Str(s) => {
                    key(&mut out, 1, 0);
                    varint(&mut out, 1);
                    put_bytes(&mut out, 3, s.as_bytes());
                }
                _ => return None,
            }
            return Some(out);
        }
        Sp::Raw | Sp::FieldsV1 => {
            if matches!(j, Json::Null) {
                return None;
            }
            put_bytes(&mut out, 1, j.to_string().as_bytes());
            return Some(out);
        }
        Sp::List => {
            let f = msg.fields.first()?;
            match j {
                Json::Arr(a) => {
                    for x in a {
                        enc_value(&mut out, f.num, &f.ty, x);
                    }
                }
                Json::Null => return None,
                x => enc_value(&mut out, f.num, &f.ty, x),
            }
            return Some(out);
        }
        Sp::OrArray | Sp::OrStrArr => {
            // 字段 1 是 schema（对象），字段 2 是数组的元素
            let (one, many) = (msg.fields.first()?, msg.fields.get(1)?);
            match j {
                Json::Obj(_) => enc_value(&mut out, one.num, &one.ty, j),
                Json::Arr(a) => {
                    for x in a {
                        enc_value(&mut out, many.num, &many.ty, x);
                    }
                }
                _ => return None,
            }
            return Some(out);
        }
        Sp::OrBool => {
            let (allows, schema) = (msg.fields.first()?, msg.fields.get(1)?);
            match j {
                Json::Bool(b) => enc_scalar(&mut out, allows.num, Sc::Bool, &Json::Bool(*b)),
                Json::Obj(_) => {
                    enc_scalar(&mut out, allows.num, Sc::Bool, &Json::Bool(true));
                    enc_value(&mut out, schema.num, &schema.ty, j);
                }
                _ => return None,
            }
            return Some(out);
        }
        Sp::None => {}
    }
    let Json::Obj(_) = j else { return None };
    for f in &msg.fields {
        if f.inline {
            if let Ty::Msg(sub) = f.ty {
                if let Some(b) = enc_msg(sub, j) {
                    put_bytes(&mut out, f.num, &b);
                }
            }
            continue;
        }
        let Some(v) = j.get(&f.json) else { continue };
        if matches!(v, Json::Null) {
            continue;
        }
        if f.rep {
            match v {
                Json::Arr(a) => {
                    for x in a {
                        enc_value(&mut out, f.num, &f.ty, x);
                    }
                }
                x => enc_value(&mut out, f.num, &f.ty, x),
            }
        } else {
            enc_value(&mut out, f.num, &f.ty, v);
        }
    }
    Some(out)
}

/// runtime.Unknown 信封（不带 `k8s\0`）
fn unknown(api_version: &str, kind: &str, raw: &[u8]) -> Vec<u8> {
    let mut tm = Vec::new();
    put_bytes(&mut tm, 1, api_version.as_bytes());
    put_bytes(&mut tm, 2, kind.as_bytes());
    let mut out = Vec::new();
    put_bytes(&mut out, 1, &tm);
    put_bytes(&mut out, 2, raw);
    put_bytes(&mut out, 3, b"");
    put_bytes(&mut out, 4, b"");
    out
}

/// 一个 JSON 对象（带 apiVersion / kind）→ `k8s\0` + runtime.Unknown；表里没有这个类型时 None。
pub fn encode_object(j: &Json) -> Option<Vec<u8>> {
    let api_version = j.get("apiVersion").and_then(Json::str)?;
    let kind = j.get("kind").and_then(Json::str)?;
    let m = find(api_version, kind)?;
    let raw = enc_msg(m, j)?;
    let mut out = b"k8s\0".to_vec();
    out.extend(unknown(api_version, kind, &raw));
    Some(out)
}

/// JSON 文本的回答 → protobuf；不认识的类型 None（照旧发 JSON）
pub fn encode_text(body: &str) -> Option<Vec<u8>> {
    encode_object(&Json::parse(body).ok()?)
}

/// watch 的一帧：4 字节大端长度 + meta.v1.WatchEvent{type, object: RawExtension{带信封的对象}}
pub fn watch_frame(ty: &str, obj: &str) -> Option<Vec<u8>> {
    let o = encode_text(obj)?;
    let mut raw = Vec::new();
    put_bytes(&mut raw, 1, &o);
    let mut ev = Vec::new();
    put_bytes(&mut ev, 1, ty.as_bytes());
    put_bytes(&mut ev, 2, &raw);
    let mut out = (ev.len() as u32).to_be_bytes().to_vec();
    out.extend(ev);
    Some(out)
}

/// 客户端要不要 protobuf：Accept 里 protobuf 排在 JSON 前面（或者没有 JSON）
pub fn wanted(accept: &str) -> bool {
    let a = accept.to_ascii_lowercase();
    match (a.find(MEDIA), a.find("application/json")) {
        (Some(p), Some(j)) => p < j,
        (Some(_), None) => true,
        _ => false,
    }
}

/// 客户端只收 protobuf（没有 JSON 也没有 `*/*`）：没有 protobuf 编码的类型要回 406
pub fn only(accept: &str) -> bool {
    let a = accept.to_ascii_lowercase();
    a.contains(MEDIA)
        && !a.contains("application/json")
        && !a.contains("*/*")
        && !a.contains("application/*")
}

/// 自定义资源在 kube-apiserver 里是 `*unstructured.Unstructured`，protobuf 的序列化器编不了它
/// （apimachinery 的 errNotMarshalable）：回答 406 NotAcceptable，请求体 400
pub fn not_marshalable(list: bool) -> String {
    format!(
        "object *unstructured.Unstructured{} does not implement the protobuf marshalling interface and cannot be encoded to a protobuf message",
        if list { "List" } else { "" }
    )
}

thread_local! {
    /// 这次请求的回答是自定义资源（crd.rs 设，`write_resp` 取走）
    static UNSTRUCTURED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// 这次请求由自定义资源的处理程序回答（回答里的对象是 unstructured 的）
pub fn mark_unstructured() {
    UNSTRUCTURED.with(|u| u.set(true));
}

/// 取走 [`mark_unstructured`] 的标记
pub fn take_unstructured() -> bool {
    UNSTRUCTURED.with(|u| u.replace(false))
}

/// kube-apiserver 编码自定义资源失败时的回答：protobuf 的 meta.v1.Status（406 NotAcceptable），
/// 和 apiserver 的 `SerializeObject` 一样用同一个（protobuf）编码器写出错误
pub fn not_marshalable_status(list: bool) -> Vec<u8> {
    let st = crate::json::Obj::new()
        .s("kind", "Status")
        .s("apiVersion", "v1")
        .raw("metadata", "{}")
        .s("status", "Failure")
        .s("message", &not_marshalable(list))
        .s("reason", "NotAcceptable")
        .n("code", 406)
        .finish();
    encode_text(&st).unwrap_or_default()
}

thread_local! {
    /// 这次请求要的元数据转换（`as=PartialObjectMetadata[List]`）：(kind, 版本)
    static META: std::cell::RefCell<Option<(String, String)>> = const { std::cell::RefCell::new(None) };
}

/// 按规整过的 Accept 记下这次请求要不要只回元数据（第一项是 `as=PartialObjectMetadata` /
/// `as=PartialObjectMetadataList;g=meta.k8s.io`，metadata 客户端和垃圾回收器这样要）
pub fn set_meta_target(accept: &str) {
    let t = accept_clauses(accept)
        .into_iter()
        .next()
        .and_then(|(_, p, _)| {
            let get = |k: &str| p.iter().find(|(a, _)| a == k).map(|(_, v)| v.clone());
            let kind = get("as")?;
            (kind.starts_with("PartialObjectMetadata")
                && get("g").as_deref() == Some("meta.k8s.io"))
            .then(|| (kind, get("v").unwrap_or_else(|| "v1".into())))
        });
    META.with(|m| *m.borrow_mut() = t);
}

/// 这次请求要的元数据转换（没有时 None）
pub fn meta_target() -> Option<(String, String)> {
    META.with(|m| m.borrow().clone())
}

fn partial(meta: Option<&Json>, version: &str) -> Json {
    Json::Obj(vec![
        ("kind".into(), Json::Str("PartialObjectMetadata".into())),
        (
            "apiVersion".into(),
            Json::Str(format!("meta.k8s.io/{version}")),
        ),
        (
            "metadata".into(),
            meta.cloned().unwrap_or(Json::Obj(vec![])),
        ),
    ])
}

/// 回答（JSON 的对象或列表）按 `as=PartialObjectMetadata[List]` 转成只有元数据的样子，和
/// kube-apiserver 的 `asPartialObjectMetadata[List]` 一样；Status 不转。要了对象却是列表（或者反过来）
/// 时 Err（406 的消息）。
pub fn as_partial(body: &str, kind: &str, version: &str) -> Result<Option<String>, String> {
    let Ok(j) = Json::parse(body) else {
        return Ok(None);
    };
    if j.get("kind").and_then(Json::str) == Some("Status") {
        return Ok(None);
    }
    let list = j.get("items").is_some_and(|i| matches!(i, Json::Arr(_)));
    let tname = j.get("kind").and_then(Json::str).unwrap_or("object");
    match (kind, list) {
        ("PartialObjectMetadata", false) => Ok(Some(partial(j.get("metadata"), version).to_string())),
        ("PartialObjectMetadataList", true) => {
            let items: Vec<Json> = j
                .get("items")
                .and_then(Json::arr)
                .unwrap_or(&[])
                .iter()
                .map(|x| partial(x.get("metadata"), version))
                .collect();
            Ok(Some(
                Json::Obj(vec![
                    ("kind".into(), Json::Str("PartialObjectMetadataList".into())),
                    ("apiVersion".into(), Json::Str(format!("meta.k8s.io/{version}"))),
                    (
                        "metadata".into(),
                        j.get("metadata").cloned().unwrap_or(Json::Obj(vec![])),
                    ),
                    ("items".into(), Json::Arr(items)),
                ])
                .to_string(),
            ))
        }
        ("PartialObjectMetadata", true) => Err(format!(
            "you requested PartialObjectMetadata, but the requested object is a list ({tname})"
        )),
        ("PartialObjectMetadataList", false) => Err(format!(
            "you requested PartialObjectMetadataList, but the requested object is not a list ({tname})"
        )),
        _ => Ok(None),
    }
}

/// watch 事件里的对象：要元数据时转成 PartialObjectMetadata
pub fn partial_event(obj: &str) -> Option<String> {
    let (_, v) = meta_target()?;
    as_partial(obj, "PartialObjectMetadata", &v).ok().flatten()
}

/// Accept 里的一项：(媒体类型, 参数, 原文)
fn accept_clauses(accept: &str) -> Vec<(String, Vec<(String, String)>, String)> {
    let mut out: Vec<(f64, usize, (String, Vec<(String, String)>, String))> = Vec::new();
    for (i, c) in accept.split(',').enumerate() {
        let c = c.trim();
        if c.is_empty() {
            continue;
        }
        let mut parts = c.split(';');
        let media = parts.next().unwrap_or("").trim().to_ascii_lowercase();
        let mut q = 1.0;
        let mut params = Vec::new();
        for p in parts {
            let Some((k, v)) = p.split_once('=') else {
                continue;
            };
            let (k, v) = (
                k.trim().to_ascii_lowercase(),
                v.trim().trim_matches('"').to_string(),
            );
            if k == "q" {
                q = v.parse().unwrap_or(1.0);
            } else {
                params.push((k, v));
            }
        }
        if q <= 0.0 {
            continue;
        }
        out.push((q, i, (media, params, c.to_string())));
    }
    // 和 goautoneg 一样按 q 从大到小、同样的 q 时具体的类型在通配符前面（排序是稳定的）
    let spec = |m: &str| -> u8 {
        match m {
            "*/*" => 0,
            m if m.ends_with("/*") => 1,
            _ => 2,
        }
    };
    out.sort_by(|a, b| {
        b.0.partial_cmp(&a.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(spec(&b.2 .0).cmp(&spec(&a.2 .0)))
            .then(a.1.cmp(&b.1))
    });
    out.into_iter().map(|x| x.2).collect()
}

/// 资源路径上的 Accept 按 kube-apiserver 的协商规整一遍（`negotiation.NegotiateMediaTypeOptions`
/// 和 `RequestScope.AllowsMediaTypeTransform`）：
/// - 按 q 和具体程度排好；
/// - `as=Table` 只能是 JSON / YAML：protobuf 的 Table（`application/vnd.kubernetes.protobuf;as=Table`）
///   这一项去掉（Kubernetes 的 Table 没有 protobuf 编码，`meta.v1.Table` 不在 generated.proto 里）；
/// - 协商只看第一个能用的项：它不要转换（没有 `as=`）时，后面要表格的项也去掉（回答是对象本身）。
///
/// 一项都不剩时返回 None（406）。没有 Accept 时原样返回。
pub fn normalize_accept(accept: &str) -> Option<String> {
    if accept.trim().is_empty() {
        return Some(String::new());
    }
    let mut kept: Vec<(String, Vec<(String, String)>, String)> = accept_clauses(accept)
        .into_iter()
        .filter(|(m, p, _)| {
            let table = p.iter().any(|(k, v)| k == "as" && v == "Table");
            !(table && m == MEDIA)
        })
        .collect();
    if kept.is_empty() {
        return None;
    }
    if !kept[0].1.iter().any(|(k, _)| k == "as") {
        let first = kept.remove(0);
        kept.retain(|(_, p, _)| !p.iter().any(|(k, v)| k == "as" && v == "Table"));
        kept.insert(0, first);
    }
    Some(kept.into_iter().map(|c| c.2).collect::<Vec<_>>().join(","))
}

// ------------------------------------------------------------------ 解码

#[derive(Clone, Copy)]
enum W<'a> {
    Int(u64),
    Fixed64(u64),
    Fixed32(u32),
    Bytes(&'a [u8]),
}

fn read_varint(b: &mut &[u8]) -> Result<u64, String> {
    let mut v = 0u64;
    for i in 0..10 {
        let (&c, rest) = b.split_first().ok_or("truncated protobuf")?;
        *b = rest;
        v |= ((c & 0x7f) as u64) << (7 * i);
        if c & 0x80 == 0 {
            return Ok(v);
        }
    }
    Err("bad varint".into())
}

fn wire_fields(mut b: &[u8]) -> Result<Vec<(u64, W<'_>)>, String> {
    let mut out = Vec::new();
    while !b.is_empty() {
        let k = read_varint(&mut b)?;
        let w = match k & 7 {
            0 => W::Int(read_varint(&mut b)?),
            1 => {
                let x = b.get(..8).ok_or("truncated protobuf")?;
                b = &b[8..];
                W::Fixed64(u64::from_le_bytes(x.try_into().unwrap()))
            }
            5 => {
                let x = b.get(..4).ok_or("truncated protobuf")?;
                b = &b[4..];
                W::Fixed32(u32::from_le_bytes(x.try_into().unwrap()))
            }
            2 => {
                let n = read_varint(&mut b)? as usize;
                let x = b.get(..n).ok_or("truncated protobuf")?;
                b = &b[n..];
                W::Bytes(x)
            }
            w => return Err(format!("unsupported protobuf wire type {w}")),
        };
        out.push((k >> 3, w));
    }
    Ok(out)
}

fn text_of(w: W<'_>) -> Result<String, String> {
    match w {
        W::Bytes(b) => {
            String::from_utf8(b.to_vec()).map_err(|_| "string field is not UTF-8".into())
        }
        _ => Err("expected a length-delimited field".into()),
    }
}

/// 一个标量的值；repeated 的数值可能是 packed（一个 bytes 里好几个）
fn dec_scalars(sc: Sc, w: W<'_>) -> Result<Vec<Json>, String> {
    let int = |v: u64| -> Json {
        match sc {
            Sc::I32 => Json::Num(v as i32 as f64),
            Sc::I64 => Json::Num(v as i64 as f64),
            Sc::U32 => Json::Num(v as u32 as f64),
            Sc::Bool => Json::Bool(v != 0),
            _ => Json::Num(v as f64),
        }
    };
    Ok(match (sc, w) {
        (Sc::Str, w) => vec![Json::Str(text_of(w)?)],
        (Sc::Bytes, W::Bytes(b)) => vec![Json::Str(crate::json::b64_encode(b))],
        (Sc::F64, W::Fixed64(v)) => vec![Json::Num(f64::from_bits(v))],
        (Sc::F32, W::Fixed32(v)) => vec![Json::Num(f32::from_bits(v) as f64)],
        (Sc::F64, W::Bytes(mut b)) => {
            let mut out = Vec::new();
            while b.len() >= 8 {
                out.push(Json::Num(f64::from_le_bytes(b[..8].try_into().unwrap())));
                b = &b[8..];
            }
            out
        }
        (Sc::F32, W::Bytes(mut b)) => {
            let mut out = Vec::new();
            while b.len() >= 4 {
                out.push(Json::Num(
                    f32::from_le_bytes(b[..4].try_into().unwrap()) as f64
                ));
                b = &b[4..];
            }
            out
        }
        (_, W::Int(v)) => vec![int(v)],
        (_, W::Bytes(mut b)) => {
            let mut out = Vec::new();
            while !b.is_empty() {
                out.push(int(read_varint(&mut b)?));
            }
            out
        }
        _ => return Err("protobuf wire type does not match the field".into()),
    })
}

fn dec_value(ty: &Ty, w: W<'_>) -> Result<Vec<Json>, String> {
    match ty {
        Ty::Sc(sc) => dec_scalars(*sc, w),
        Ty::Msg(m) => match w {
            W::Bytes(b) => Ok(vec![dec_msg(*m, b)?]),
            _ => Err("expected a message".into()),
        },
        Ty::Map(_) => Err("nested map".into()),
    }
}

fn is_zero(j: &Json) -> bool {
    match j {
        Json::Str(s) => s.is_empty(),
        Json::Num(n) => *n == 0.0,
        Json::Bool(b) => !b,
        _ => false,
    }
}

fn dec_msg(m: usize, b: &[u8]) -> Result<Json, String> {
    let msg = &table().msgs[m];
    let wf = wire_fields(b)?;
    let get_int = |n: u64| -> u64 {
        wf.iter()
            .filter(|(k, _)| *k == n)
            .filter_map(|(_, w)| match w {
                W::Int(v) => Some(*v),
                _ => None,
            })
            .next_back()
            .unwrap_or(0)
    };
    let get_bytes = |n: u64| -> Option<&[u8]> {
        wf.iter()
            .filter(|(k, _)| *k == n)
            .filter_map(|(_, w)| match w {
                W::Bytes(b) => Some(*b),
                _ => None,
            })
            .next_back()
    };
    match msg.sp {
        Sp::Time | Sp::MicroTime => {
            let s = get_int(1) as i64;
            let ns = get_int(2) as i64;
            // Go 的零时间（0001-01-01）在 JSON 里是 null
            if s == -62_135_596_800 && ns == 0 {
                return Ok(Json::Null);
            }
            return Ok(Json::Str(fmt_time(s, ns, msg.sp == Sp::MicroTime)));
        }
        Sp::Duration => return Ok(Json::Str(fmt_duration(get_int(1) as i64))),
        Sp::Quantity => {
            return Ok(Json::Str(
                get_bytes(1)
                    .map(|b| String::from_utf8_lossy(b).into_owned())
                    .unwrap_or_else(|| "0".into()),
            ))
        }
        Sp::IntOrStr => {
            return Ok(if get_int(1) == 1 {
                Json::Str(
                    get_bytes(3)
                        .map(|b| String::from_utf8_lossy(b).into_owned())
                        .unwrap_or_default(),
                )
            } else {
                Json::Num(get_int(2) as i32 as f64)
            })
        }
        Sp::Raw | Sp::FieldsV1 => {
            let Some(raw) = get_bytes(1) else {
                return Ok(Json::Null);
            };
            if raw.starts_with(b"k8s\0") {
                return decode_envelope(raw).and_then(|t| Json::parse(&t));
            }
            return Json::parse(&String::from_utf8_lossy(raw));
        }
        Sp::List => {
            let mut out = Vec::new();
            if let Some(f) = msg.fields.first() {
                for (n, w) in &wf {
                    if *n == f.num {
                        out.extend(dec_value(&f.ty, *w)?);
                    }
                }
            }
            return Ok(Json::Arr(out));
        }
        Sp::OrArray | Sp::OrStrArr | Sp::OrBool => {
            // 和 Go 的 MarshalJSON 一样：OrArray / OrStrArr 有数组元素时是数组，否则是 schema；
            // OrBool 有 schema 时是 schema，否则是 `allows`
            let (Some(a), Some(b)) = (msg.fields.first(), msg.fields.get(1)) else {
                return Ok(Json::Null);
            };
            let (schema_f, other) = if msg.sp == Sp::OrBool { (b, a) } else { (a, b) };
            let schema = match get_bytes(schema_f.num) {
                Some(x) => Some(
                    dec_value(&schema_f.ty, W::Bytes(x))?
                        .pop()
                        .unwrap_or(Json::Null),
                ),
                None => None,
            };
            if msg.sp == Sp::OrBool {
                return Ok(schema.unwrap_or(Json::Bool(get_int(other.num) != 0)));
            }
            let mut items = Vec::new();
            for (n, w) in &wf {
                if *n == other.num {
                    items.extend(dec_value(&other.ty, *w)?);
                }
            }
            if !items.is_empty() {
                return Ok(Json::Arr(items));
            }
            return Ok(schema.unwrap_or(Json::Null));
        }
        Sp::None => {}
    }
    let mut out: Vec<(String, Json)> = Vec::new();
    for f in &msg.fields {
        let ws: Vec<W<'_>> = wf
            .iter()
            .filter(|(n, _)| *n == f.num)
            .map(|(_, w)| *w)
            .collect();
        if ws.is_empty() {
            continue;
        }
        if f.inline {
            if let (Ty::Msg(sub), Some(W::Bytes(b))) = (&f.ty, ws.last()) {
                if let Json::Obj(inner) = dec_msg(*sub, b)? {
                    out.extend(inner);
                }
            }
            continue;
        }
        let v = match &f.ty {
            Ty::Map(vt) => {
                let mut o = Vec::new();
                for w in ws {
                    let W::Bytes(e) = w else { continue };
                    let mut k = String::new();
                    let mut v = None;
                    for (n, x) in wire_fields(e)? {
                        match n {
                            1 => k = text_of(x)?,
                            2 => v = dec_value(vt, x)?.into_iter().next(),
                            _ => {}
                        }
                    }
                    let v = v.unwrap_or(match &**vt {
                        Ty::Sc(Sc::Str) | Ty::Sc(Sc::Bytes) => Json::Str(String::new()),
                        _ => Json::Null,
                    });
                    o.retain(|(kk, _): &(String, Json)| *kk != k);
                    o.push((k, v));
                }
                Json::Obj(o)
            }
            ty if f.rep => {
                let mut a = Vec::new();
                for w in ws {
                    a.extend(dec_value(ty, w)?);
                }
                Json::Arr(a)
            }
            ty => {
                let v = dec_value(ty, *ws.last().unwrap())?
                    .pop()
                    .unwrap_or(Json::Null);
                if f.omit_zero && is_zero(&v) {
                    continue;
                }
                if matches!(v, Json::Null) {
                    continue;
                }
                v
            }
        };
        out.push((f.json.clone(), v));
    }
    Ok(Json::Obj(out))
}

/// `k8s\0` + runtime.Unknown 的请求体 → JSON 文本（带 apiVersion / kind）。
pub fn decode_envelope(body: &[u8]) -> Result<String, String> {
    let rest = body
        .strip_prefix(b"k8s\0")
        .ok_or("protobuf body without the k8s envelope")?;
    let (mut api_version, mut kind, mut raw) = (String::new(), String::new(), &[][..]);
    for (n, w) in wire_fields(rest)? {
        match (n, w) {
            (1, W::Bytes(tm)) => {
                for (m, x) in wire_fields(tm)? {
                    match m {
                        1 => api_version = text_of(x)?,
                        2 => kind = text_of(x)?,
                        _ => {}
                    }
                }
            }
            (2, W::Bytes(b)) => raw = b,
            _ => {}
        }
    }
    let m = find(&api_version, &kind)
        .ok_or_else(|| format!("protobuf encoding is not supported for {api_version} {kind}"))?;
    let j = dec_msg(m, raw)?;
    let mut obj = vec![
        ("apiVersion".to_string(), Json::Str(api_version)),
        ("kind".to_string(), Json::Str(kind)),
    ];
    if let Json::Obj(rest) = j {
        obj.extend(
            rest.into_iter()
                .filter(|(k, _)| k != "apiVersion" && k != "kind"),
        );
    }
    Ok(Json::Obj(obj).to_string())
}

/// 带信封的对象 → JSON（测试和 watch 帧的检查用）
pub fn decode_object(b: &[u8]) -> Result<Json, String> {
    Json::parse(&decode_envelope(b)?)
}

// ------------------------------------------------------------------ 时间和时长

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// RFC 3339 → (秒, 纳秒)
fn parse_time(s: &str) -> Option<(i64, i64)> {
    let b = s.as_bytes();
    if b.len() < 20 || b[4] != b'-' || b[7] != b'-' || !(b[10] == b'T' || b[10] == b't') {
        return None;
    }
    let n = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    let (y, mo, d, h, mi, se) = (
        n(0..4)?,
        n(5..7)?,
        n(8..10)?,
        n(11..13)?,
        n(14..16)?,
        n(17..19)?,
    );
    let mut rest = &s[19..];
    let mut ns = 0i64;
    if let Some(r) = rest.strip_prefix('.') {
        let end = r.find(|c: char| !c.is_ascii_digit()).unwrap_or(r.len());
        let digits = &r[..end.min(9)];
        ns = format!("{digits:0<9}").parse().ok()?;
        rest = &r[end..];
    }
    let off = match rest {
        "Z" | "z" => 0,
        _ => {
            let sign = match rest.as_bytes().first()? {
                b'+' => 1,
                b'-' => -1,
                _ => return None,
            };
            let oh: i64 = rest.get(1..3)?.parse().ok()?;
            let om: i64 = rest.get(4..6)?.parse().ok()?;
            sign * (oh * 3600 + om * 60)
        }
    };
    Some((
        days_from_civil(y, mo, d) * 86_400 + h * 3600 + mi * 60 + se - off,
        ns,
    ))
}

fn fmt_time(s: i64, ns: i64, micro: bool) -> String {
    let (y, mo, d) = civil_from_days(s.div_euclid(86_400));
    let t = s.rem_euclid(86_400);
    let base = format!(
        "{y:04}-{mo:02}-{d:02}T{:02}:{:02}:{:02}",
        t / 3600,
        t % 3600 / 60,
        t % 60
    );
    if micro {
        format!("{base}.{:06}Z", ns / 1000)
    } else {
        format!("{base}Z")
    }
}

/// Go 的时长写法 → 纳秒
fn parse_duration(s: &str) -> Option<i64> {
    let (neg, mut rest) = match s.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, s.strip_prefix('+').unwrap_or(s)),
    };
    if rest == "0" {
        return Some(0);
    }
    let mut total = 0f64;
    if rest.is_empty() {
        return None;
    }
    while !rest.is_empty() {
        let e = rest.find(|c: char| !(c.is_ascii_digit() || c == '.'))?;
        let v: f64 = rest[..e].parse().ok()?;
        rest = &rest[e..];
        let ue = rest
            .find(|c: char| c.is_ascii_digit() || c == '.')
            .unwrap_or(rest.len());
        let mul = match &rest[..ue] {
            "ns" => 1.0,
            "us" | "µs" | "μs" => 1e3,
            "ms" => 1e6,
            "s" => 1e9,
            "m" => 60e9,
            "h" => 3600e9,
            _ => return None,
        };
        total += v * mul;
        rest = &rest[ue..];
    }
    let n = total.round() as i64;
    Some(if neg { -n } else { n })
}

/// 纳秒 → Go 的 `time.Duration.String()`
fn fmt_duration(ns: i64) -> String {
    if ns == 0 {
        return "0s".into();
    }
    let neg = ns < 0;
    let u = ns.unsigned_abs();
    let frac = |v: u64, unit: u64| -> String {
        let int = v / unit;
        let f = v % unit;
        if f == 0 {
            int.to_string()
        } else {
            let w = unit.to_string().len() - 1;
            let fs = format!("{f:0w$}");
            format!("{int}.{}", fs.trim_end_matches('0'))
        }
    };
    let s = if u < 1_000 {
        format!("{u}ns")
    } else if u < 1_000_000 {
        format!("{}µs", frac(u, 1_000))
    } else if u < 1_000_000_000 {
        format!("{}ms", frac(u, 1_000_000))
    } else {
        let h = u / 3_600_000_000_000;
        let m = u / 60_000_000_000 % 60;
        let sec = u % 60_000_000_000;
        let mut out = String::new();
        if h > 0 {
            out.push_str(&format!("{h}h"));
        }
        if h > 0 || m > 0 {
            out.push_str(&format!("{m}m"));
        }
        out.push_str(&format!("{}s", frac(sec, 1_000_000_000)));
        out
    };
    if neg {
        format!("-{s}")
    } else {
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip(text: &str) -> Json {
        let j = Json::parse(text).unwrap();
        let b = encode_object(&j).expect("encodable");
        assert_eq!(&b[..4], b"k8s\0");
        decode_object(&b).unwrap()
    }

    #[test]
    fn schema_has_the_built_in_kinds() {
        for (av, k) in [
            ("v1", "Pod"),
            ("v1", "PodList"),
            ("v1", "Status"),
            ("apps/v1", "Deployment"),
            ("batch/v1", "CronJob"),
            ("networking.k8s.io/v1", "Ingress"),
            ("rbac.authorization.k8s.io/v1", "ClusterRoleBinding"),
            ("autoscaling/v2", "HorizontalPodAutoscaler"),
            ("flowcontrol.apiserver.k8s.io/v1", "FlowSchema"),
            ("meta.k8s.io/v1", "PartialObjectMetadataList"),
        ] {
            assert!(known(av, k), "{av} {k}");
        }
        assert!(!known("example.com/v1", "Widget"));
        // 每个消息引用的消息都在表里（生成器的输出完整）
        for l in SCHEMA.lines().filter(|l| !l.starts_with('#')) {
            for f in l.split(' ').skip(1) {
                let t = f
                    .split_once(':')
                    .unwrap()
                    .1
                    .trim_matches(|c| c == '{' || c == '}');
                if t.contains('.') {
                    assert!(table().by_name.contains_key(t), "{t} in {l}");
                }
            }
        }
    }

    #[test]
    fn pod_round_trips_with_special_types() {
        let pod = r#"{"apiVersion":"v1","kind":"Pod","metadata":{"name":"p","namespace":"default","uid":"u-1","resourceVersion":"42","creationTimestamp":"2024-02-29T23:59:58Z","labels":{"app":"web"},"managedFields":[{"manager":"kubectl","operation":"Apply","apiVersion":"v1","time":"2024-03-01T00:00:00Z","fieldsType":"FieldsV1","fieldsV1":{"f:spec":{"f:containers":{}}}}]},"spec":{"containers":[{"name":"c","image":"busybox","command":["sh","-c","echo hi"],"ports":[{"containerPort":8080,"protocol":"TCP"}],"resources":{"limits":{"cpu":"500m","memory":"64Mi"}},"livenessProbe":{"httpGet":{"path":"/","port":"http"},"periodSeconds":5}}],"volumes":[{"name":"v","emptyDir":{"sizeLimit":"1Gi"}},{"name":"cm","configMap":{"name":"conf","defaultMode":420}}],"restartPolicy":"Never","terminationGracePeriodSeconds":0,"program":"akd-only field"},"status":{"phase":"Running","podIP":"10.0.0.5","startTime":"2024-03-01T00:00:01Z","containerStatuses":[{"name":"c","ready":true,"restartCount":0,"image":"busybox","imageID":"","state":{"running":{"startedAt":"2024-03-01T00:00:02Z"}}}]}}"#;
        let j = roundtrip(pod);
        assert_eq!(j.at(&["metadata", "name"]).unwrap().str(), Some("p"));
        assert_eq!(
            j.at(&["metadata", "creationTimestamp"]).unwrap().str(),
            Some("2024-02-29T23:59:58Z")
        );
        assert_eq!(
            j.at(&["metadata", "managedFields"]).unwrap().arr().unwrap()[0]
                .at(&["fieldsV1", "f:spec"])
                .is_some(),
            true
        );
        let c = &j.at(&["spec", "containers"]).unwrap().arr().unwrap()[0];
        assert_eq!(
            c.at(&["resources", "limits", "cpu"]).unwrap().str(),
            Some("500m")
        );
        assert_eq!(
            c.at(&["livenessProbe", "httpGet", "port"]).unwrap().str(),
            Some("http")
        );
        assert_eq!(c.get("command").unwrap().arr().unwrap().len(), 3);
        assert_eq!(
            c.at(&["ports"]).unwrap().arr().unwrap()[0]
                .get("containerPort")
                .unwrap()
                .u64(),
            Some(8080)
        );
        // 内嵌的 VolumeSource 展开在 Volume 里
        let v = j.at(&["spec", "volumes"]).unwrap().arr().unwrap();
        assert_eq!(
            v[0].at(&["emptyDir", "sizeLimit"]).unwrap().str(),
            Some("1Gi")
        );
        assert_eq!(
            v[1].at(&["configMap", "defaultMode"]).unwrap().u64(),
            Some(420)
        );
        // 指针字段的 0 留着，akd 自己的字段丢掉
        assert_eq!(
            j.at(&["spec", "terminationGracePeriodSeconds"])
                .unwrap()
                .u64(),
            Some(0)
        );
        assert!(j.at(&["spec", "program"]).is_none());
        assert_eq!(j.at(&["status", "podIP"]).unwrap().str(), Some("10.0.0.5"));
        // EphemeralContainer 的 EphemeralContainerCommon 是内嵌的（Go 标签里没有 name=）
        let e = roundtrip(
            r#"{"apiVersion":"v1","kind":"Pod","metadata":{"name":"p"},"spec":{"ephemeralContainers":[{"name":"dbg","image":"busybox","stdin":true,"targetContainerName":"agent"}]}}"#,
        );
        let ec = &e
            .at(&["spec", "ephemeralContainers"])
            .unwrap()
            .arr()
            .unwrap()[0];
        assert_eq!(ec.get("name").unwrap().str(), Some("dbg"));
        assert_eq!(ec.get("targetContainerName").unwrap().str(), Some("agent"));
    }

    #[test]
    fn lists_status_and_watch_frames() {
        let list = r#"{"apiVersion":"apps/v1","kind":"DeploymentList","metadata":{"resourceVersion":"7"},"items":[{"metadata":{"name":"a"},"spec":{"replicas":0,"strategy":{"type":"RollingUpdate","rollingUpdate":{"maxSurge":"25%","maxUnavailable":1}}}}]}"#;
        let j = roundtrip(list);
        let d = &j.get("items").unwrap().arr().unwrap()[0];
        assert_eq!(d.at(&["spec", "replicas"]).unwrap().u64(), Some(0));
        assert_eq!(
            d.at(&["spec", "strategy", "rollingUpdate", "maxSurge"])
                .unwrap()
                .str(),
            Some("25%")
        );
        assert_eq!(
            d.at(&["spec", "strategy", "rollingUpdate", "maxUnavailable"])
                .unwrap()
                .u64(),
            Some(1)
        );
        let st = roundtrip(
            r#"{"kind":"Status","apiVersion":"v1","metadata":{},"status":"Failure","message":"nope","reason":"NotFound","details":{"name":"x","kind":"pods"},"code":404}"#,
        );
        assert_eq!(st.get("code").unwrap().u64(), Some(404));
        assert_eq!(st.at(&["details", "kind"]).unwrap().str(), Some("pods"));
        let f = watch_frame("ADDED", r#"{"apiVersion":"v1","kind":"ConfigMap","metadata":{"name":"c"},"data":{"k":"v"},"binaryData":{"b":"AAE="}}"#).unwrap();
        let n = u32::from_be_bytes(f[..4].try_into().unwrap()) as usize;
        assert_eq!(n, f.len() - 4);
        let wf = wire_fields(&f[4..]).unwrap();
        assert!(matches!(wf[0], (1, W::Bytes(b"ADDED"))));
        let W::Bytes(raw) = wf[1].1 else { panic!() };
        let W::Bytes(obj) = wire_fields(raw).unwrap()[0].1 else {
            panic!()
        };
        let cm = decode_object(obj).unwrap();
        assert_eq!(cm.at(&["data", "k"]).unwrap().str(), Some("v"));
        assert_eq!(cm.at(&["binaryData", "b"]).unwrap().str(), Some("AAE="));
    }

    #[test]
    fn scalar_conversions() {
        assert_eq!(parse_time("1970-01-01T00:00:10Z"), Some((10, 0)));
        assert_eq!(
            parse_time("2024-01-01T09:00:00+09:00").unwrap().0,
            1_704_067_200
        );
        assert_eq!(
            fmt_time(1_704_067_200, 123_456_000, true),
            "2024-01-01T00:00:00.123456Z"
        );
        for (s, n) in [
            ("1h0m0s", 3_600_000_000_000i64),
            ("1m30s", 90_000_000_000),
            ("500ms", 500_000_000),
            ("1.5s", 1_500_000_000),
            ("0s", 0),
        ] {
            assert_eq!(parse_duration(s), Some(n), "{s}");
            assert_eq!(fmt_duration(n), s);
        }
        // 负的 int32 按 10 字节的补码
        let j = roundtrip(
            r#"{"apiVersion":"v1","kind":"Event","metadata":{"name":"e"},"count":-1,"eventTime":"2024-01-01T00:00:00.500000Z"}"#,
        );
        assert_eq!(j.get("count").unwrap().i64(), Some(-1));
        assert_eq!(
            j.get("eventTime").unwrap().str(),
            Some("2024-01-01T00:00:00.500000Z")
        );
        assert!(wanted("application/vnd.kubernetes.protobuf, */*"));
        assert!(!wanted(
            "application/json, application/vnd.kubernetes.protobuf"
        ));
        assert!(only("application/vnd.kubernetes.protobuf"));
        assert!(!only("application/vnd.kubernetes.protobuf, */*"));
    }

    #[test]
    fn apiextensions_and_apiregistration_round_trip() {
        let crd = r#"{"apiVersion":"apiextensions.k8s.io/v1","kind":"CustomResourceDefinition","metadata":{"name":"widgets.ex.test","uid":"u","resourceVersion":"7","creationTimestamp":"2024-01-01T00:00:00Z"},"spec":{"group":"ex.test","names":{"plural":"widgets","singular":"widget","kind":"Widget","listKind":"WidgetList","shortNames":["wd"]},"scope":"Namespaced","versions":[{"name":"v1","served":true,"storage":true,"schema":{"openAPIV3Schema":{"type":"object","x-kubernetes-preserve-unknown-fields":true,"properties":{"spec":{"type":"object","required":["color"],"properties":{"color":{"type":"string","enum":["red","blue"],"default":"red"},"size":{"type":"integer","minimum":1,"maximum":10.5},"tags":{"type":"array","items":{"type":"string"},"x-kubernetes-list-type":"set"},"pair":{"type":"array","items":[{"type":"string"},{"type":"integer"}]},"extra":{"type":"object","additionalProperties":{"type":"string"}},"free":{"type":"object","additionalProperties":false},"dep":{"type":"object","dependencies":{"a":["b","c"],"d":{"type":"object"}}}},"x-kubernetes-validations":[{"rule":"self.size > 0","message":"positive"}]}}}},"subresources":{"status":{},"scale":{"specReplicasPath":".spec.size","statusReplicasPath":".status.size"}},"additionalPrinterColumns":[{"name":"Color","type":"string","jsonPath":".spec.color"}]}],"conversion":{"strategy":"Webhook","webhook":{"conversionReviewVersions":["v1"],"clientConfig":{"url":"https://x/convert","caBundle":"AAEC"}}}},"status":{"acceptedNames":{"plural":"widgets","kind":"Widget"},"storedVersions":["v1"],"conditions":[{"type":"Established","status":"True","lastTransitionTime":"2024-01-01T00:00:01Z","reason":"InitialNamesAccepted","message":"ok"}]}}"#;
        let j = roundtrip(crd);
        let want = Json::parse(crd).unwrap();
        // 字段的顺序按消息表，比较时不管顺序
        fn canon(j: &Json) -> Json {
            match j {
                Json::Obj(o) => {
                    let mut v: Vec<(String, Json)> =
                        o.iter().map(|(k, x)| (k.clone(), canon(x))).collect();
                    v.sort_by(|a, b| a.0.cmp(&b.0));
                    Json::Obj(v)
                }
                Json::Arr(a) => Json::Arr(a.iter().map(canon).collect()),
                x => x.clone(),
            }
        }
        let path = |j: &Json, p: &[&str]| j.at(p).map(canon);
        for p in [
            &["spec", "versions"][..],
            &["spec", "conversion"],
            &["spec", "names"],
            &["status"],
        ] {
            assert_eq!(path(&j, p), path(&want, p), "{p:?}");
        }
        assert_eq!(
            j.at(&["metadata", "name"]).unwrap().str(),
            Some("widgets.ex.test")
        );
        let svc = r#"{"apiVersion":"apiregistration.k8s.io/v1","kind":"APIService","metadata":{"name":"v1.ext.test"},"spec":{"group":"ext.test","version":"v1","service":{"namespace":"default","name":"ext","port":443},"insecureSkipTLSVerify":true,"groupPriorityMinimum":1000,"versionPriority":15},"status":{"conditions":[{"type":"Available","status":"True","lastTransitionTime":"2024-01-01T00:00:00Z","reason":"Passed","message":"all checks passed"}]}}"#;
        let j = roundtrip(svc);
        let want = Json::parse(svc).unwrap();
        assert_eq!(path(&j, &["spec"]), path(&want, &["spec"]));
        assert_eq!(path(&j, &["status"]), path(&want, &["status"]));
        assert!(known(
            "apiextensions.k8s.io/v1",
            "CustomResourceDefinitionList"
        ));
        assert!(known("apiregistration.k8s.io/v1", "APIServiceList"));
        // Kubernetes 的 Table 没有 protobuf 编码
        assert!(!known("meta.k8s.io/v1", "Table"));
    }

    #[test]
    fn accept_negotiation_like_the_apiserver() {
        // kubectl get 的表格请求原样
        let k = "application/json;as=Table;v=v1;g=meta.k8s.io,application/json;as=Table;v=v1beta1;g=meta.k8s.io,application/json";
        assert_eq!(normalize_accept(k).unwrap(), k);
        // protobuf 的表格不能用：跳到下一项，回答是对象本身
        let a = normalize_accept(
            "application/vnd.kubernetes.protobuf;as=Table;v=v1;g=meta.k8s.io, application/json",
        )
        .unwrap();
        assert_eq!(a, "application/json");
        assert!(normalize_accept(
            "application/vnd.kubernetes.protobuf;as=Table;v=v1;g=meta.k8s.io"
        )
        .is_none());
        // 第一项不要转换：后面的表格项不算
        let a = normalize_accept(
            "application/vnd.kubernetes.protobuf, application/json;as=Table;g=meta.k8s.io;v=v1",
        )
        .unwrap();
        assert_eq!(a, "application/vnd.kubernetes.protobuf");
        // q 值和通配符的顺序
        let a = normalize_accept(
            "*/*;q=0.5, application/json;q=0.8, application/vnd.kubernetes.protobuf",
        )
        .unwrap();
        assert!(wanted(&a), "{a}");
        let a = normalize_accept("application/vnd.kubernetes.protobuf;q=0.5, application/json")
            .unwrap();
        assert!(!wanted(&a), "{a}");
        // PartialObjectMetadata 可以是 protobuf
        let pm = "application/vnd.kubernetes.protobuf;as=PartialObjectMetadataList;g=meta.k8s.io;v=v1,application/json";
        assert_eq!(normalize_accept(pm).unwrap(), pm);
        assert_eq!(normalize_accept("").unwrap(), "");
        // 自定义资源编不了时的 406：protobuf 的 Status
        let st = decode_object(&not_marshalable_status(true)).unwrap();
        assert_eq!(st.get("code").unwrap().i64(), Some(406));
        assert_eq!(st.get("reason").unwrap().str(), Some("NotAcceptable"));
        assert!(st
            .get("message")
            .unwrap()
            .str()
            .unwrap()
            .contains("*unstructured.UnstructuredList does not implement"));
    }
}
