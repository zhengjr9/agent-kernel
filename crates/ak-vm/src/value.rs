//! AgentScript 的值：整数、浮点数、字符串、列表、映射、布尔、null 和执行令牌（匿名词 / 词的引用）。
//!
//! 列表和映射是不可变值（`Arc` 共享，改动时写时复制：只有一个引用时原地改），
//! 每个容器记着自己占用的字节数，内存上限按它计，不用每次递归地数。
use alloc::collections::BTreeMap;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::fmt;

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Int(i64),
    Str(String),
    Float(f64),
    List(Arc<List>),
    Map(Arc<Map>),
    /// JSON 的 `true` / `false`（`true` / `false` 词）；和整数 1 / 0 用 `=` 比较相等
    Bool(bool),
    /// JSON 的 `null`（`null` 词）；和空串用 `=` 比较相等
    Null,
    /// 执行令牌：`[: … ;]` 造的匿名词（带着按值捕获的外层命名值）或 `' 名字` 取的词，`execute` 调用
    Xt(Arc<Xt>),
}

/// 执行令牌：代码地址加上捕获的值（进入时依次放进匿名词自己的命名值里）
#[derive(Debug, Clone, PartialEq)]
pub struct Xt {
    pub addr: usize,
    pub caps: Vec<Value>,
}

/// 列表：元素加上它们占用的字节数。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct List {
    items: Vec<Value>,
    bytes: usize,
}

/// 映射：键是字符串，按键排序（遍历和 JSON 输出的顺序是确定的）。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Map {
    items: BTreeMap<String, Value>,
    bytes: usize,
}

/// 一个值占用的字节数（内存上限按它计）。
pub fn value_size(v: &Value) -> usize {
    match v {
        Value::Int(_) | Value::Float(_) => 16,
        Value::Str(s) => 24 + s.len(),
        Value::List(l) => 32 + l.bytes,
        Value::Map(m) => 32 + m.bytes,
        Value::Bool(_) | Value::Null => 16,
        Value::Xt(x) => 32 + x.caps.iter().map(value_size).sum::<usize>(),
    }
}

/// 共享的容器（还有别的引用）：弹出它只少一个引用的开销，内容还在别处
pub fn shared_ref(v: &Value) -> bool {
    match v {
        Value::List(l) => Arc::strong_count(l) > 1,
        Value::Map(m) => Arc::strong_count(m) > 1,
        Value::Xt(x) => Arc::strong_count(x) > 1,
        _ => false,
    }
}

/// 引用本身的开销（共享的容器每多一个引用算这么多）
pub const REF_SIZE: usize = 32;

fn entry_size(k: &str, v: &Value) -> usize {
    24 + k.len() + value_size(v)
}

impl List {
    pub fn new(items: Vec<Value>) -> List {
        let bytes = items.iter().map(value_size).sum();
        List { items, bytes }
    }
    pub fn items(&self) -> &[Value] {
        &self.items
    }
    pub fn len(&self) -> usize {
        self.items.len()
    }
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
    pub fn bytes(&self) -> usize {
        self.bytes
    }
    pub fn push(&mut self, v: Value) {
        self.bytes += value_size(&v);
        self.items.push(v);
    }
    pub fn pop(&mut self) -> Option<Value> {
        let v = self.items.pop()?;
        self.bytes -= value_size(&v);
        Some(v)
    }
    pub fn set(&mut self, i: usize, v: Value) -> bool {
        match self.items.get_mut(i) {
            Some(slot) => {
                self.bytes = self.bytes - value_size(slot) + value_size(&v);
                *slot = v;
                true
            }
            None => false,
        }
    }
    pub fn into_items(self) -> Vec<Value> {
        self.items
    }
}

impl Map {
    pub fn new(items: BTreeMap<String, Value>) -> Map {
        let bytes = items.iter().map(|(k, v)| entry_size(k, v)).sum();
        Map { items, bytes }
    }
    pub fn items(&self) -> &BTreeMap<String, Value> {
        &self.items
    }
    pub fn len(&self) -> usize {
        self.items.len()
    }
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
    pub fn get(&self, k: &str) -> Option<&Value> {
        self.items.get(k)
    }
    pub fn insert(&mut self, k: String, v: Value) {
        self.bytes += entry_size(&k, &v);
        if let Some(old) = self.items.insert(k.clone(), v) {
            self.bytes -= entry_size(&k, &old);
        }
    }
    pub fn remove(&mut self, k: &str) -> Option<Value> {
        let v = self.items.remove(k)?;
        self.bytes -= entry_size(k, &v);
        Some(v)
    }
}

impl Value {
    pub fn truthy(&self) -> bool {
        match self {
            Value::Int(n) => *n != 0,
            Value::Float(f) => *f != 0.0,
            Value::Str(s) => !s.is_empty(),
            Value::List(l) => !l.is_empty(),
            Value::Map(m) => !m.is_empty(),
            Value::Bool(b) => *b,
            Value::Null => false,
            Value::Xt(_) => true,
        }
    }
    pub fn str(s: &str) -> Value {
        Value::Str(s.to_string())
    }
    pub fn list(items: Vec<Value>) -> Value {
        Value::List(Arc::new(List::new(items)))
    }
    pub fn map(items: BTreeMap<String, Value>) -> Value {
        Value::Map(Arc::new(Map::new(items)))
    }
    /// 由键值对建映射（测试和宿主拼事件内容时方便）
    pub fn map_of(pairs: &[(&str, Value)]) -> Value {
        Value::map(
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
        )
    }
    pub fn type_name(&self) -> &'static str {
        match self {
            Value::Int(_) => "int",
            Value::Float(_) => "float",
            Value::Str(_) => "str",
            Value::List(_) => "list",
            Value::Map(m) if m.get("error").is_some() && m.get("kind").is_some() => "error",
            Value::Map(_) => "map",
            Value::Bool(_) => "bool",
            Value::Null => "null",
            Value::Xt(_) => "xt",
        }
    }
    /// 错误值：`{"error": 消息, "kind": 来源, ...}`
    pub fn is_error(&self) -> bool {
        self.type_name() == "error"
    }
    pub fn error(kind: &str, msg: &str) -> Value {
        Value::map_of(&[("error", Value::str(msg)), ("kind", Value::str(kind))])
    }
    /// 数值（整数或浮点）转成 f64
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Value::Int(n) => Some(*n as f64),
            Value::Float(f) => Some(*f),
            _ => None,
        }
    }
    pub fn as_list(&self) -> Option<&List> {
        match self {
            Value::List(l) => Some(l),
            _ => None,
        }
    }
    pub fn as_map(&self) -> Option<&Map> {
        match self {
            Value::Map(m) => Some(m),
            _ => None,
        }
    }
    /// 比较：数值按大小（整数和浮点之间也能比），字符串按字典序，其余只看相等。
    pub fn loose_eq(&self, o: &Value) -> bool {
        match (self, o) {
            (Value::Int(a), Value::Float(b)) | (Value::Float(b), Value::Int(a)) => {
                (*a as f64) == *b
            }
            // 以前 `json>` 把 true / false 读成 1 / 0、null 读成空串：这样比较的老程序照常工作
            (Value::Bool(b), Value::Int(n)) | (Value::Int(n), Value::Bool(b)) => *n == *b as i64,
            (Value::Null, Value::Str(s)) | (Value::Str(s), Value::Null) => s.is_empty(),
            _ => self == o,
        }
    }
}

/// 浮点数的文本：整数值带 `.0`，很大或很小的用科学计数法（和 JSON 兼容）。
pub fn fmt_float(f: f64, out: &mut dyn fmt::Write) -> fmt::Result {
    if f.is_nan() {
        return out.write_str("nan");
    }
    if f.is_infinite() {
        return out.write_str(if f > 0.0 { "inf" } else { "-inf" });
    }
    let a = if f < 0.0 { -f } else { f };
    if a != 0.0 && !(1e-6..1e16).contains(&a) {
        return write!(out, "{f:e}");
    }
    let mut s = String::new();
    let _ = write!(s, "{f}");
    if !s.contains('.') {
        s.push_str(".0");
    }
    out.write_str(&s)
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Value::Int(n) => write!(f, "{n}"),
            Value::Float(x) => fmt_float(*x, f),
            Value::Str(s) => f.write_str(s),
            // 容器按 JSON 显示
            Value::List(_) | Value::Map(_) => f.write_str(&crate::json::stringify(self)),
            Value::Bool(b) => f.write_str(if *b { "true" } else { "false" }),
            Value::Null => f.write_str("null"),
            Value::Xt(x) => write!(f, "<xt {}>", x.addr),
        }
    }
}

use core::fmt::Write as _;
