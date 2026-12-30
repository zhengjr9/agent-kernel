//! 内置的词：栈、算术、比较、字符串、列表/映射、JSON、正则、异常。
use crate::machine::{Fault, M, R};
use crate::value::{value_size, Value};
use crate::Host;
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::cmp::Ordering;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum B {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Eq,
    Lt,
    Gt,
    Not,
    And,
    Or,
    Dup,
    Drop,
    Swap,
    Over,
    Rot,
    Pick,
    Depth,
    Emit,
    EmitSp,
    Cr,
    ShowStack,
    Cat,
    Len,
    ToNum,
    ToInt,
    ToFloat,
    ToStr,
    Type,
    Floor,
    Ceil,
    Round,
    Sqrt,
    Pow,
    Split,
    Join,
    Find,
    Replace,
    Slice,
    Upper,
    Lower,
    Trim,
    Starts,
    Ends,
    Contains,
    MatchQ,
    Match,
    Get,
    GetOr,
    Has,
    Put,
    Push,
    Pop,
    Del,
    Keys,
    Values,
    Sort,
    Reverse,
    Range,
    ToJson,
    FromJson,
    Throw,
    IsError,
    MkError,
    Event,
    Sin,
    Cos,
    Tan,
    Asin,
    Acos,
    Atan,
    Atan2,
    Exp,
    Ln,
    Log10,
    Log2,
    Trunc,
    Pi,
    SortKeyed,
    IsBool,
    IsNull,
    MatchNamed,
    MatchAll,
    ReplaceRe,
}

/// 词 → 内置操作
pub(crate) const NAMES: &[(&str, B)] = &[
    ("+", B::Add),
    ("-", B::Sub),
    ("*", B::Mul),
    ("/", B::Div),
    ("mod", B::Mod),
    ("=", B::Eq),
    ("<", B::Lt),
    (">", B::Gt),
    ("not", B::Not),
    ("and", B::And),
    ("or", B::Or),
    ("dup", B::Dup),
    ("drop", B::Drop),
    ("swap", B::Swap),
    ("over", B::Over),
    ("rot", B::Rot),
    ("pick", B::Pick),
    ("depth", B::Depth),
    ("emit", B::Emit),
    (".", B::EmitSp),
    ("cr", B::Cr),
    (".s", B::ShowStack),
    ("cat", B::Cat),
    ("len", B::Len),
    ("num", B::ToNum),
    ("int", B::ToInt),
    ("float", B::ToFloat),
    ("str", B::ToStr),
    ("type", B::Type),
    ("floor", B::Floor),
    ("ceil", B::Ceil),
    ("round", B::Round),
    ("sqrt", B::Sqrt),
    ("pow", B::Pow),
    ("split", B::Split),
    ("join", B::Join),
    ("find", B::Find),
    ("replace", B::Replace),
    ("slice", B::Slice),
    ("upper", B::Upper),
    ("lower", B::Lower),
    ("trim", B::Trim),
    ("starts?", B::Starts),
    ("ends?", B::Ends),
    ("contains?", B::Contains),
    ("match?", B::MatchQ),
    ("match", B::Match),
    ("get", B::Get),
    ("get-or", B::GetOr),
    ("has?", B::Has),
    ("put", B::Put),
    ("push", B::Push),
    ("pop", B::Pop),
    ("del", B::Del),
    ("keys", B::Keys),
    ("values", B::Values),
    ("sort", B::Sort),
    ("reverse", B::Reverse),
    ("range", B::Range),
    (">json", B::ToJson),
    ("json>", B::FromJson),
    ("throw", B::Throw),
    ("error?", B::IsError),
    ("error", B::MkError),
    ("event", B::Event),
    ("sin", B::Sin),
    ("cos", B::Cos),
    ("tan", B::Tan),
    ("asin", B::Asin),
    ("acos", B::Acos),
    ("atan", B::Atan),
    ("atan2", B::Atan2),
    ("exp", B::Exp),
    ("ln", B::Ln),
    ("log10", B::Log10),
    ("log2", B::Log2),
    ("trunc", B::Trunc),
    ("pi", B::Pi),
    ("sort-keyed", B::SortKeyed),
    ("bool?", B::IsBool),
    ("null?", B::IsNull),
    ("match-named", B::MatchNamed),
    ("match-all", B::MatchAll),
    ("replace-re", B::ReplaceRe),
];

fn name_of(b: B) -> &'static str {
    NAMES
        .iter()
        .find(|(_, x)| *x == b)
        .map(|(n, _)| *n)
        .unwrap_or("?")
}

pub(crate) fn builtin(w: &str) -> Option<B> {
    NAMES.iter().find(|(n, _)| *n == w).map(|(_, b)| *b)
}

/// 两个数的算术：都是整数时按整数（溢出回绕），有浮点时按浮点
fn arith(a: Value, b: Value, op: B) -> R<Value> {
    match (&a, &b) {
        (Value::Int(x), Value::Int(y)) => {
            let (x, y) = (*x, *y);
            Ok(Value::Int(match op {
                B::Add => x.wrapping_add(y),
                B::Sub => x.wrapping_sub(y),
                B::Mul => x.wrapping_mul(y),
                B::Div => x.checked_div(y).ok_or("division by zero")?,
                _ => x.checked_rem(y).ok_or("division by zero")?,
            }))
        }
        _ => {
            let (Some(x), Some(y)) = (a.as_f64(), b.as_f64()) else {
                let w = match op {
                    B::Add => "'+' needs numbers (use 'cat' for strings)",
                    B::Sub => "'-' needs numbers",
                    B::Mul => "'*' needs numbers",
                    B::Div => "'/' needs numbers",
                    _ => "'mod' needs numbers",
                };
                return Err(w.into());
            };
            if matches!(op, B::Div | B::Mod) && y == 0.0 {
                return Err("division by zero".into());
            }
            Ok(Value::Float(match op {
                B::Add => x + y,
                B::Sub => x - y,
                B::Mul => x * y,
                B::Div => x / y,
                _ => x - trunc(x / y) * y,
            }))
        }
    }
}

use crate::math::{floor, trunc};

fn to_int(x: f64, what: &str) -> R<i64> {
    if !x.is_finite() || x.abs() >= 9.2e18 {
        return Err(format!("'{what}': {x} does not fit in an integer").into());
    }
    Ok(x as i64)
}

/// 排序和 `<` `>` 的顺序：数值按大小，字符串按字典序；数值排在字符串前面
fn order(a: &Value, b: &Value) -> Option<Ordering> {
    match (a, b) {
        (Value::Int(x), Value::Int(y)) => Some(x.cmp(y)),
        (Value::Str(x), Value::Str(y)) => Some(x.cmp(y)),
        _ => match (a.as_f64(), b.as_f64()) {
            (Some(x), Some(y)) => x.partial_cmp(&y),
            _ => None,
        },
    }
}

fn sort_key(a: &Value, b: &Value) -> Ordering {
    let rank = |v: &Value| match v {
        Value::Int(_) | Value::Float(_) => 0,
        Value::Str(_) => 1,
        _ => 2,
    };
    // 键是列表时按元素逐个比（sort-by 用 [ 主键 次键 ] 这样的键）
    if let (Value::List(x), Value::List(y)) = (a, b) {
        for (p, q) in x.items().iter().zip(y.items()) {
            match sort_key(p, q) {
                Ordering::Equal => {}
                o => return o,
            }
        }
        return x.len().cmp(&y.len());
    }
    order(a, b).unwrap_or_else(|| rank(a).cmp(&rank(b)))
}

/// 下标：负数从末尾数
fn index(i: i64, len: usize) -> Option<usize> {
    let i = if i < 0 { len as i64 + i } else { i };
    (i >= 0 && (i as usize) < len).then_some(i as usize)
}

/// 区间 [start, end)：负数从末尾数，越界的截到两端
fn range(start: i64, end: i64, len: usize) -> (usize, usize) {
    let fix = |i: i64| {
        let i = if i < 0 { len as i64 + i } else { i };
        i.clamp(0, len as i64) as usize
    };
    let (a, b) = (fix(start), fix(end));
    (a, b.max(a))
}

fn char_find(hay: &str, needle: &str) -> i64 {
    match hay.find(needle) {
        Some(b) => hay[..b].chars().count() as i64,
        None => -1,
    }
}

fn regex_of(m: &mut M, pat: &str) -> R<crate::regex::Regex> {
    m.burn(pat.len() * 16)?;
    crate::regex::Regex::new(pat).map_err(|e| Fault::from(format!("regex: {e}")))
}

/// 新的列表/映射：拿出唯一的那份（共享时复制一份）
fn own_list(v: Value) -> R<crate::value::List> {
    match v {
        Value::List(l) => Ok(Arc::try_unwrap(l).unwrap_or_else(|a| (*a).clone())),
        o => Err(format!("expected list, got {}", o.type_name()).into()),
    }
}

pub(crate) fn apply(b: B, m: &mut M, host: &mut dyn Host) -> R<()> {
    match b {
        B::Add | B::Sub | B::Mul | B::Div | B::Mod => {
            let y = m.pop()?;
            let x = m.pop()?;
            let v = arith(x, y, b)?;
            m.push(v)?
        }
        B::Eq => {
            let y = m.pop()?;
            let x = m.pop()?;
            m.push(Value::Int(x.loose_eq(&y) as i64))?
        }
        B::Lt | B::Gt => {
            let y = m.pop()?;
            let x = m.pop()?;
            let o = order(&x, &y).ok_or_else(|| {
                Fault::from(format!(
                    "cannot compare {} with {}",
                    x.type_name(),
                    y.type_name()
                ))
            })?;
            let r = if b == B::Lt {
                o == Ordering::Less
            } else {
                o == Ordering::Greater
            };
            m.push(Value::Int(r as i64))?
        }
        B::Not => {
            let a = m.pop()?;
            m.push(Value::Int(!a.truthy() as i64))?
        }
        B::And | B::Or => {
            let y = m.pop()?.truthy();
            let x = m.pop()?.truthy();
            let r = if b == B::And { x && y } else { x || y };
            m.push(Value::Int(r as i64))?
        }
        B::Dup => {
            let a = m.stack.last().cloned().ok_or("stack underflow")?;
            m.push(a)?
        }
        B::Drop => {
            m.pop()?;
        }
        B::Swap => {
            m.need(2)?;
            let n = m.stack.len();
            m.stack.swap(n - 1, n - 2);
        }
        B::Over => {
            m.need(2)?;
            let a = m.stack[m.stack.len() - 2].clone();
            m.push(a)?
        }
        B::Rot => {
            m.need(3)?;
            let n = m.stack.len();
            let a = m.stack.remove(n - 3);
            m.stack.push(a)
        }
        B::Pick => {
            let k = m.pop_int()?;
            let n = m.stack.len();
            if k < 0 || k as usize >= n {
                return Err("stack underflow".into());
            }
            let a = m.stack[n - 1 - k as usize].clone();
            m.push(a)?
        }
        B::Depth => {
            let n = m.stack.len() as i64;
            m.push(Value::Int(n))?
        }
        B::Emit => {
            let v = m.pop()?;
            m.write(&v.to_string())?
        }
        B::EmitSp => {
            let v = m.pop()?;
            m.write(&v.to_string())?;
            m.write(" ")?
        }
        B::Cr => m.write("\n")?,
        B::ShowStack => {
            let mut s = format!("<{}> ", m.stack.len());
            for v in &m.stack {
                s.push_str(&match v {
                    Value::Str(x) => {
                        let mut q = String::new();
                        crate::json::write_str(x, &mut q);
                        q
                    }
                    v => v.to_string(),
                });
                s.push(' ');
            }
            s.push('\n');
            m.write(&s)?
        }
        B::Cat => {
            let y = m.pop()?;
            let x = m.pop()?;
            let v = match (x, y) {
                (Value::List(a), Value::List(c)) => {
                    m.burn(a.len() + c.len())?;
                    let mut l = own_list(Value::List(a))?;
                    for v in c.items() {
                        l.push(v.clone());
                    }
                    Value::List(Arc::new(l))
                }
                (Value::Map(a), Value::Map(c)) => {
                    m.burn(a.len() + c.len())?;
                    let mut mm = Arc::try_unwrap(a).unwrap_or_else(|a| (*a).clone());
                    for (k, v) in c.items() {
                        mm.insert(k.clone(), v.clone());
                    }
                    Value::Map(Arc::new(mm))
                }
                (x, y) => {
                    let s = format!("{x}{y}");
                    m.burn(s.len())?;
                    Value::Str(s)
                }
            };
            m.push(v)?
        }
        B::Len => {
            let a = m.pop()?;
            let n = match &a {
                Value::Str(s) => s.chars().count() as i64,
                Value::Int(n) => n.to_string().len() as i64,
                Value::Float(_) => a.to_string().len() as i64,
                Value::List(l) => l.len() as i64,
                Value::Map(mm) => mm.len() as i64,
                Value::Bool(_) => a.to_string().len() as i64,
                Value::Null => 0,
                Value::Xt(_) => return Err("'len' of an execution token".into()),
            };
            m.push(Value::Int(n))?
        }
        B::ToNum | B::ToInt | B::ToFloat => {
            let a = m.pop()?;
            let v = match (b, a) {
                (_, Value::Str(s)) => {
                    let t = s.trim();
                    match t.parse::<i64>() {
                        Ok(n) if b != B::ToFloat => Value::Int(n),
                        Ok(n) => Value::Float(n as f64),
                        Err(_) => match t.parse::<f64>() {
                            Ok(f) if b == B::ToInt => Value::Int(to_int(f, "int")?),
                            Ok(f) => Value::Float(f),
                            Err(_) => return Err(format!("not a number: {s:?}").into()),
                        },
                    }
                }
                (B::ToFloat, Value::Int(n)) => Value::Float(n as f64),
                (B::ToInt, Value::Float(f)) => Value::Int(to_int(f, "int")?),
                (_, v @ (Value::Int(_) | Value::Float(_))) => v,
                (_, v) => return Err(format!("not a number: {}", v.type_name()).into()),
            };
            m.push(v)?
        }
        B::ToStr => {
            let a = m.pop()?;
            m.push(Value::Str(a.to_string()))?
        }
        B::Type => {
            let a = m.pop()?;
            m.push(Value::str(a.type_name()))?
        }
        B::Floor | B::Ceil | B::Round => {
            let a = m.pop()?;
            let v = match a {
                Value::Int(n) => Value::Int(n),
                Value::Float(f) => {
                    let r = match b {
                        B::Floor => floor(f),
                        B::Ceil => crate::math::ceil(f),
                        _ => crate::math::round(f),
                    };
                    Value::Int(to_int(r, "round")?)
                }
                o => return Err(format!("expected a number, got {}", o.type_name()).into()),
            };
            m.push(v)?
        }
        B::Sqrt => {
            let a = m.pop()?;
            let x = a.as_f64().ok_or("'sqrt' needs a number")?;
            if x < 0.0 {
                return Err("'sqrt' of a negative number".into());
            }
            m.push(Value::Float(crate::math::sqrt(x)))?
        }
        B::Pow => {
            let e = m.pop()?;
            let x = m.pop()?;
            let v = match (x, e) {
                (Value::Int(x), Value::Int(e)) if e >= 0 => {
                    let e = u32::try_from(e).map_err(|_| "'pow': exponent too large")?;
                    Value::Int(x.checked_pow(e).ok_or("'pow': integer overflow")?)
                }
                (x, Value::Int(e)) => {
                    let mut base = x.as_f64().ok_or("'pow' needs numbers")?;
                    let mut n = e.unsigned_abs();
                    let mut r = 1.0;
                    while n > 0 {
                        if n & 1 == 1 {
                            r *= base;
                        }
                        base *= base;
                        n >>= 1;
                    }
                    Value::Float(if e < 0 { 1.0 / r } else { r })
                }
                (x, e) => {
                    let (Some(x), Some(e)) = (x.as_f64(), e.as_f64()) else {
                        return Err("'pow' needs numbers".into());
                    };
                    Value::Float(crate::math::pow(x, e))
                }
            };
            m.push(v)?
        }
        B::Split => {
            let sep = m.pop_str()?;
            let s = m.pop_str()?;
            m.burn(s.len())?;
            let parts: Vec<Value> = if sep.is_empty() {
                s.chars().map(|c| Value::Str(c.to_string())).collect()
            } else {
                s.split(sep.as_str()).map(Value::str).collect()
            };
            m.push(Value::list(parts))?
        }
        B::Join => {
            let sep = m.pop()?.to_string();
            let l = m.pop()?;
            let l = l.as_list().ok_or("'join' needs a list")?;
            let mut s = String::new();
            for (i, v) in l.items().iter().enumerate() {
                if i > 0 {
                    s.push_str(&sep);
                }
                s.push_str(&v.to_string());
                if s.len() > m.lim.max_str {
                    return Err("string too long".into());
                }
            }
            m.burn(s.len())?;
            m.push(Value::Str(s))?
        }
        B::Find => {
            let needle = m.pop()?.to_string();
            let hay = m.pop()?;
            let i = match &hay {
                Value::List(l) => l
                    .items()
                    .iter()
                    .position(|v| {
                        v.loose_eq(&Value::Str(needle.clone())) || v.to_string() == needle
                    })
                    .map(|i| i as i64)
                    .unwrap_or(-1),
                v => {
                    let s = v.to_string();
                    m.burn(s.len())?;
                    char_find(&s, &needle)
                }
            };
            m.push(Value::Int(i))?
        }
        B::Replace => {
            let to = m.pop()?.to_string();
            let from = m.pop()?.to_string();
            let s = m.pop_str()?;
            if from.is_empty() {
                return Err("'replace': empty pattern".into());
            }
            m.burn(s.len())?;
            m.push(Value::Str(s.replace(&from, &to)))?
        }
        B::Slice => {
            let end = m.pop_int()?;
            let start = m.pop_int()?;
            let v = m.pop()?;
            let r = match v {
                Value::List(l) => {
                    let (a, e) = range(start, end, l.len());
                    m.burn(e - a)?;
                    Value::list(l.items()[a..e].to_vec())
                }
                v => {
                    let s = v.to_string();
                    m.burn(s.len())?;
                    let n = s.chars().count();
                    let (a, e) = range(start, end, n);
                    Value::Str(s.chars().skip(a).take(e - a).collect())
                }
            };
            m.push(r)?
        }
        B::Upper | B::Lower | B::Trim => {
            let s = m.pop()?.to_string();
            m.burn(s.len())?;
            let r = match b {
                B::Upper => s.to_uppercase(),
                B::Lower => s.to_lowercase(),
                _ => s.trim().to_string(),
            };
            m.push(Value::Str(r))?
        }
        B::Starts | B::Ends => {
            let x = m.pop()?.to_string();
            let s = m.pop()?.to_string();
            let r = if b == B::Starts {
                s.starts_with(&x)
            } else {
                s.ends_with(&x)
            };
            m.push(Value::Int(r as i64))?
        }
        B::Contains => {
            let x = m.pop()?;
            let c = m.pop()?;
            let r = match &c {
                Value::List(l) => {
                    m.burn(l.len())?;
                    l.items().iter().any(|v| v.loose_eq(&x))
                }
                Value::Map(mm) => mm.get(&x.to_string()).is_some(),
                v => {
                    let s = v.to_string();
                    m.burn(s.len())?;
                    s.contains(&x.to_string())
                }
            };
            m.push(Value::Int(r as i64))?
        }
        B::MatchQ | B::Match => {
            let pat = m.pop()?.to_string();
            let s = m.pop()?.to_string();
            let re = regex_of(m, &pat)?;
            let text: Vec<char> = s.chars().collect();
            m.burn(text.len() * (1 + pat.len() / 8))?;
            let found = re
                .find(&text)
                .map_err(|e| Fault::from(format!("regex: {e}")))?;
            if b == B::MatchQ {
                m.push(Value::Int(found.is_some() as i64))?
            } else {
                // 匹配上时是 [ 整个匹配 分组1 … ]（没参与匹配的分组是空串），没匹配上是空列表
                let caps = found
                    .map(|c| {
                        c.iter()
                            .map(|g| match g {
                                Some((a, e)) => Value::Str(text[*a..*e].iter().collect()),
                                None => Value::Str(String::new()),
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                m.push(Value::list(caps))?
            }
        }
        B::Get | B::GetOr | B::Has => {
            let default = if b == B::GetOr { Some(m.pop()?) } else { None };
            let k = m.pop()?;
            let c = m.pop()?;
            let found = match (&c, &k) {
                (Value::List(l), Value::Int(i)) => index(*i, l.len()).map(|i| l.items()[i].clone()),
                (Value::List(_), _) => return Err("list index must be an integer".into()),
                (Value::Map(mm), k) => mm.get(&k.to_string()).cloned(),
                (Value::Str(s), Value::Int(i)) => {
                    let n = s.chars().count();
                    index(*i, n)
                        .and_then(|i| s.chars().nth(i))
                        .map(|ch| Value::Str(ch.to_string()))
                }
                (o, _) => {
                    return Err(format!("cannot index into {}", o.type_name()).into());
                }
            };
            match (b, found) {
                (B::Has, f) => m.push(Value::Int(f.is_some() as i64))?,
                (_, Some(v)) => m.push(v)?,
                (B::GetOr, None) => m.push(default.unwrap_or(Value::Int(0)))?,
                (_, None) => {
                    return Err(match c {
                        Value::Map(_) => format!("no such key: {k}"),
                        _ => format!("index out of range: {k}"),
                    }
                    .into())
                }
            }
        }
        B::Put => {
            let v = m.pop()?;
            let k = m.pop()?;
            let c = m.pop()?;
            let r = match c {
                Value::Map(mm) => {
                    let mut mm = Arc::try_unwrap(mm).unwrap_or_else(|a| (*a).clone());
                    mm.insert(k.to_string(), v);
                    Value::Map(Arc::new(mm))
                }
                Value::List(_) => {
                    let Value::Int(i) = k else {
                        return Err("list index must be an integer".into());
                    };
                    let mut l = own_list(c)?;
                    let i = index(i, l.len()).ok_or("index out of range")?;
                    l.set(i, v);
                    Value::List(Arc::new(l))
                }
                o => return Err(format!("cannot put into {}", o.type_name()).into()),
            };
            m.push(r)?
        }
        B::Push => {
            let v = m.pop()?;
            let c = m.pop()?;
            let mut l = own_list(c)?;
            l.push(v);
            m.push(Value::List(Arc::new(l)))?
        }
        B::Pop => {
            let c = m.pop()?;
            let mut l = own_list(c)?;
            let v = l.pop().ok_or("'pop' from an empty list")?;
            m.push(Value::List(Arc::new(l)))?;
            m.push(v)?
        }
        B::Del => {
            let k = m.pop()?;
            let c = m.pop()?;
            let r = match c {
                Value::Map(mm) => {
                    let mut mm = Arc::try_unwrap(mm).unwrap_or_else(|a| (*a).clone());
                    mm.remove(&k.to_string());
                    Value::Map(Arc::new(mm))
                }
                Value::List(l) => {
                    let Value::Int(i) = k else {
                        return Err("list index must be an integer".into());
                    };
                    let i = index(i, l.len()).ok_or("index out of range")?;
                    let mut items = own_list(Value::List(l))?.into_items();
                    items.remove(i);
                    Value::list(items)
                }
                o => return Err(format!("cannot delete from {}", o.type_name()).into()),
            };
            m.push(r)?
        }
        B::Keys | B::Values => {
            let c = m.pop()?;
            let mm = c.as_map().ok_or("expected a map")?;
            m.burn(mm.len())?;
            let v: Vec<Value> = if b == B::Keys {
                mm.items().keys().map(|k| Value::Str(k.clone())).collect()
            } else {
                mm.items().values().cloned().collect()
            };
            m.push(Value::list(v))?
        }
        B::Sort | B::Reverse => {
            let c = m.pop()?;
            let r = match c {
                Value::Str(s) if b == B::Reverse => Value::Str(s.chars().rev().collect()),
                c => {
                    let mut items = own_list(c)?.into_items();
                    m.burn(items.len() * 4)?;
                    if b == B::Sort {
                        items.sort_by(sort_key);
                    } else {
                        items.reverse();
                    }
                    Value::list(items)
                }
            };
            m.push(r)?
        }
        B::Range => {
            let n = m.pop_int()?;
            if n < 0 || n as usize > m.lim.max_items {
                return Err("'range': size out of bounds".into());
            }
            m.burn(n as usize)?;
            m.push(Value::list((0..n).map(Value::Int).collect()))?
        }
        B::ToJson => {
            let v = m.pop()?;
            m.burn(value_size(&v))?;
            m.push(Value::Str(crate::json::stringify(&v)))?
        }
        B::FromJson => {
            let s = m.pop()?.to_string();
            m.burn(s.len() * 2)?;
            let v = crate::json::parse(&s).map_err(Fault::from)?;
            m.push(v)?
        }
        B::Throw => {
            let v = m.pop()?;
            let e = match v {
                v if v.is_error() => v,
                Value::Str(s) => Value::error("throw", &s),
                v => {
                    let mut e = Value::error("throw", &v.to_string());
                    if let Value::Map(mm) = &mut e {
                        Arc::make_mut(mm).insert("value".into(), v);
                    }
                    e
                }
            };
            return Err(Fault::Catch(e));
        }
        B::IsError => {
            let v = m.pop()?;
            m.push(Value::Int(v.is_error() as i64))?
        }
        B::MkError => {
            let s = m.pop()?.to_string();
            m.push(Value::error("throw", &s))?
        }
        B::Sin
        | B::Cos
        | B::Tan
        | B::Asin
        | B::Acos
        | B::Atan
        | B::Exp
        | B::Ln
        | B::Log10
        | B::Log2
        | B::Trunc => {
            let a = m.pop()?;
            let x = a
                .as_f64()
                .ok_or_else(|| Fault::from(format!("expected a number, got {}", a.type_name())))?;
            use crate::math as mm;
            let r = match b {
                B::Sin => mm::sin(x),
                B::Cos => mm::cos(x),
                B::Tan => mm::tan(x),
                B::Asin => mm::asin(x),
                B::Acos => mm::acos(x),
                B::Atan => mm::atan(x),
                B::Exp => mm::exp(x),
                B::Ln => mm::ln(x),
                B::Log10 => mm::log10(x),
                B::Log2 => mm::log2(x),
                _ => mm::trunc(x),
            };
            if matches!(b, B::Ln | B::Log10 | B::Log2) && x <= 0.0 {
                return Err(format!("'{}' of a number that is not positive", name_of(b)).into());
            }
            if matches!(b, B::Asin | B::Acos) && !(-1.0..=1.0).contains(&x) {
                return Err(format!("'{}' needs a number between -1 and 1", name_of(b)).into());
            }
            m.push(Value::Float(r))?
        }
        B::Atan2 => {
            let x = m.pop()?.as_f64().ok_or("'atan2' needs numbers")?;
            let y = m.pop()?.as_f64().ok_or("'atan2' needs numbers")?;
            m.push(Value::Float(crate::math::atan2(y, x)))?
        }
        B::Pi => m.push(Value::Float(crate::math::PI))?,
        B::SortKeyed => {
            // ( items keys -- sorted )：按对应的键稳定排序（`sort-by` 用它）
            let keys = own_list(m.pop()?)?.into_items();
            let items = own_list(m.pop()?)?.into_items();
            if keys.len() != items.len() {
                return Err("'sort-keyed': the lists differ in length".into());
            }
            m.burn(items.len() * 8)?;
            let mut pairs: Vec<(Value, Value)> = keys.into_iter().zip(items).collect();
            pairs.sort_by(|a, c| sort_key(&a.0, &c.0));
            m.push(Value::list(pairs.into_iter().map(|p| p.1).collect()))?
        }
        B::MatchNamed | B::MatchAll => {
            let pat = m.pop()?.to_string();
            let s = m.pop()?.to_string();
            let re = regex_of(m, &pat)?;
            let text: Vec<char> = s.chars().collect();
            m.burn(text.len() * (1 + pat.len() / 8))?;
            let piece = |a: usize, e: usize| Value::Str(text[a..e].iter().collect());
            let group_list = |c: &crate::regex::Captures| {
                Value::list(
                    c.iter()
                        .map(|g| match g {
                            Some((a, e)) => piece(*a, *e),
                            None => Value::Str(String::new()),
                        })
                        .collect(),
                )
            };
            if b == B::MatchNamed {
                // { "0" 整个匹配 名字 分组 … }，没匹配上是空映射
                let mut out = BTreeMap::new();
                if let Some(c) = re
                    .find(&text)
                    .map_err(|e| Fault::from(format!("regex: {e}")))?
                {
                    if let Some((a, e)) = c[0] {
                        out.insert("0".to_string(), piece(a, e));
                    }
                    for (name, g) in re.names() {
                        let v = match c.get(*g).copied().flatten() {
                            Some((a, e)) => piece(a, e),
                            None => Value::Str(String::new()),
                        };
                        out.insert(name.clone(), v);
                    }
                }
                m.push(Value::map(out))?
            } else {
                // 每个不重叠的匹配一个 [ 整个匹配 分组1 … ]
                let mut all = Vec::new();
                let mut at = 0;
                while at <= text.len() {
                    let Some(c) = re
                        .find_at(&text, at)
                        .map_err(|e| Fault::from(format!("regex: {e}")))?
                    else {
                        break;
                    };
                    let (a, e) = c[0].unwrap_or((at, at));
                    all.push(group_list(&c));
                    if all.len() > m.lim.max_items {
                        return Err("list too long".into());
                    }
                    m.burn(64)?;
                    at = if e > a { e } else { e + 1 };
                }
                m.push(Value::list(all))?
            }
        }
        B::ReplaceRe => {
            // ( s 模式 替换 -- s' )：全部替换；替换里 $0…$9 是分组，${名字} 是命名分组，$$ 是 $
            let rep = m.pop()?.to_string();
            let pat = m.pop()?.to_string();
            let s = m.pop()?.to_string();
            let re = regex_of(m, &pat)?;
            let text: Vec<char> = s.chars().collect();
            m.burn(text.len() * (1 + pat.len() / 8))?;
            let rc: Vec<char> = rep.chars().collect();
            let mut out = String::new();
            let mut at = 0;
            let mut last = 0;
            while at <= text.len() {
                let Some(c) = re
                    .find_at(&text, at)
                    .map_err(|e| Fault::from(format!("regex: {e}")))?
                else {
                    break;
                };
                let (a, e) = c[0].unwrap_or((at, at));
                out.extend(&text[last..a]);
                let grp = |g: usize, out: &mut String| {
                    if let Some(Some((x, y))) = c.get(g) {
                        out.extend(&text[*x..*y]);
                    }
                };
                let mut i = 0;
                while i < rc.len() {
                    if rc[i] == '$' && i + 1 < rc.len() {
                        let n = rc[i + 1];
                        if n == '$' {
                            out.push('$');
                            i += 2;
                            continue;
                        }
                        if let Some(d) = n.to_digit(10) {
                            grp(d as usize, &mut out);
                            i += 2;
                            continue;
                        }
                        if n == '{' {
                            if let Some(close) = rc[i + 2..].iter().position(|c| *c == '}') {
                                let name: String = rc[i + 2..i + 2 + close].iter().collect();
                                let g = name.parse::<usize>().ok().or_else(|| {
                                    re.names().iter().find(|(x, _)| *x == name).map(|p| p.1)
                                });
                                match g {
                                    Some(g) => grp(g, &mut out),
                                    None => {
                                        return Err(
                                            format!("'replace-re': no group named {name}").into()
                                        )
                                    }
                                }
                                i += 3 + close;
                                continue;
                            }
                        }
                    }
                    out.push(rc[i]);
                    i += 1;
                }
                if out.len() > m.lim.max_str {
                    return Err("string too long".into());
                }
                last = e;
                if e > a {
                    at = e;
                } else {
                    // 空匹配：原样带上下一个字符再往后找
                    if e < text.len() {
                        out.push(text[e]);
                    }
                    last = e + 1;
                    at = e + 1;
                }
            }
            if last < text.len() {
                out.extend(&text[last..]);
            }
            m.push(Value::Str(out))?
        }
        B::IsBool | B::IsNull => {
            let v = m.pop()?;
            let r = if b == B::IsBool {
                matches!(v, Value::Bool(_))
            } else {
                matches!(v, Value::Null)
            };
            m.push(Value::Int(r as i64))?
        }
        B::Event => {
            let v = host
                .context()
                .unwrap_or_else(|| Value::map(BTreeMap::new()));
            m.push(v)?
        }
    }
    Ok(())
}
