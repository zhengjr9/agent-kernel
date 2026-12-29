//! JSON 和值之间的转换（`json>` / `>json`，检查点也用它）。
//!
//! 对应关系：对象 ↔ 映射，数组 ↔ 列表，字符串 ↔ 字符串，不带小数点和指数的数 ↔ 整数，
//! 其余的数 ↔ 浮点（浮点输出时总带小数点或指数，所以来回转换类型不变）。
//! `true` / `false` ↔ 布尔，`null` ↔ null；NaN 和无穷大写成 `null`。执行令牌在 JSON 里是 `"<xt N>"` 这样的字符串，
//! 只有检查点的编码（[`stringify_snapshot`] / [`parse_snapshot`]）把它原样保存下来。
use crate::value::{fmt_float, Value};
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write;

/// 嵌套层数上限（解析是递归的，内核栈不大）
pub const MAX_DEPTH: usize = 64;

pub fn stringify(v: &Value) -> String {
    let mut o = String::new();
    write_value(v, &mut o, 0, false);
    o
}

/// 检查点里执行令牌的键（NUL 开头，正常的 JSON 文本几乎不会有）
pub(crate) const XT_KEY: &str = "\u{0}xt";

/// 检查点用的编码：和 [`stringify`] 一样，只是执行令牌写成 `{"\u0000xt":[地址,捕获的值…]}`
pub fn stringify_snapshot(v: &Value) -> String {
    let mut o = String::new();
    write_value(v, &mut o, 0, true);
    o
}

fn write_value(v: &Value, o: &mut String, depth: usize, snap: bool) {
    if depth > MAX_DEPTH {
        o.push_str("null");
        return;
    }
    match v {
        Value::Int(n) => {
            let _ = write!(o, "{n}");
        }
        Value::Float(f) => {
            if f.is_finite() {
                let _ = fmt_float(*f, o);
            } else {
                o.push_str("null");
            }
        }
        Value::Str(s) => write_str(s, o),
        Value::List(l) => {
            o.push('[');
            for (i, x) in l.items().iter().enumerate() {
                if i > 0 {
                    o.push(',');
                }
                write_value(x, o, depth + 1, snap);
            }
            o.push(']');
        }
        Value::Map(m) => {
            o.push('{');
            for (i, (k, x)) in m.items().iter().enumerate() {
                if i > 0 {
                    o.push(',');
                }
                write_str(k, o);
                o.push(':');
                write_value(x, o, depth + 1, snap);
            }
            o.push('}');
        }
        Value::Bool(b) => o.push_str(if *b { "true" } else { "false" }),
        Value::Null => o.push_str("null"),
        Value::Xt(x) if snap => {
            o.push('{');
            write_str(XT_KEY, o);
            let _ = write!(o, ":[{}", x.addr);
            for c in &x.caps {
                o.push(',');
                write_value(c, o, depth + 1, snap);
            }
            o.push_str("]}");
        }
        Value::Xt(x) => {
            let _ = write!(o, "\"<xt {}>\"", x.addr);
        }
    }
}

pub fn write_str(s: &str, o: &mut String) {
    o.push('"');
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\t' => o.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(o, "\\u{:04x}", c as u32);
            }
            c => o.push(c),
        }
    }
    o.push('"');
}

pub fn parse(s: &str) -> Result<Value, String> {
    parse_with(s, false)
}

/// 检查点的解码：认出 [`stringify_snapshot`] 写的执行令牌（地址由调用方再按程序检查）
pub fn parse_snapshot(s: &str) -> Result<Value, String> {
    parse_with(s, true)
}

fn parse_with(s: &str, snap: bool) -> Result<Value, String> {
    let mut p = P {
        b: s.as_bytes(),
        i: 0,
        snap,
    };
    p.ws();
    let v = p.value(0)?;
    p.ws();
    if p.i != p.b.len() {
        return Err(p.err("trailing characters"));
    }
    Ok(v)
}

struct P<'a> {
    b: &'a [u8],
    i: usize,
    snap: bool,
}

impl P<'_> {
    fn err(&self, what: &str) -> String {
        alloc::format!("json: {what} at byte {}", self.i)
    }
    fn ws(&mut self) {
        while self.i < self.b.len() && matches!(self.b[self.i], b' ' | b'\t' | b'\n' | b'\r') {
            self.i += 1;
        }
    }
    fn lit(&mut self, w: &str, v: Value) -> Result<Value, String> {
        if self.b[self.i..].starts_with(w.as_bytes()) {
            self.i += w.len();
            Ok(v)
        } else {
            Err(self.err("unexpected token"))
        }
    }
    fn value(&mut self, depth: usize) -> Result<Value, String> {
        if depth > MAX_DEPTH {
            return Err(self.err("nested too deeply"));
        }
        match self.b.get(self.i) {
            None => Err(self.err("unexpected end")),
            Some(b'{') => {
                self.i += 1;
                let mut m = BTreeMap::new();
                self.ws();
                if self.b.get(self.i) == Some(&b'}') {
                    self.i += 1;
                    return Ok(Value::map(m));
                }
                let done = |m: BTreeMap<String, Value>, snap: bool| -> Result<Value, String> {
                    if snap && m.len() == 1 {
                        if let Some(Value::List(l)) = m.get(XT_KEY) {
                            let (Some(Value::Int(a)), rest) = (l.items().first(), &l.items()[1..])
                            else {
                                return Err("json: bad execution token".into());
                            };
                            return Ok(Value::Xt(alloc::sync::Arc::new(crate::value::Xt {
                                addr: (*a).max(0) as usize,
                                caps: rest.to_vec(),
                            })));
                        }
                    }
                    Ok(Value::map(m))
                };
                loop {
                    self.ws();
                    if self.b.get(self.i) != Some(&b'"') {
                        return Err(self.err("expected a string key"));
                    }
                    let k = self.string()?;
                    self.ws();
                    if self.b.get(self.i) != Some(&b':') {
                        return Err(self.err("expected ':'"));
                    }
                    self.i += 1;
                    self.ws();
                    let v = self.value(depth + 1)?;
                    m.insert(k, v);
                    self.ws();
                    match self.b.get(self.i) {
                        Some(b',') => self.i += 1,
                        Some(b'}') => {
                            self.i += 1;
                            return done(m, self.snap);
                        }
                        _ => return Err(self.err("expected ',' or '}'")),
                    }
                }
            }
            Some(b'[') => {
                self.i += 1;
                let mut v = Vec::new();
                self.ws();
                if self.b.get(self.i) == Some(&b']') {
                    self.i += 1;
                    return Ok(Value::list(v));
                }
                loop {
                    self.ws();
                    v.push(self.value(depth + 1)?);
                    self.ws();
                    match self.b.get(self.i) {
                        Some(b',') => self.i += 1,
                        Some(b']') => {
                            self.i += 1;
                            return Ok(Value::list(v));
                        }
                        _ => return Err(self.err("expected ',' or ']'")),
                    }
                }
            }
            Some(b'"') => self.string().map(Value::Str),
            Some(b't') => self.lit("true", Value::Bool(true)),
            Some(b'f') => self.lit("false", Value::Bool(false)),
            Some(b'n') => self.lit("null", Value::Null),
            Some(_) => self.number(),
        }
    }
    fn number(&mut self) -> Result<Value, String> {
        let start = self.i;
        let mut float = false;
        while let Some(&c) = self.b.get(self.i) {
            match c {
                b'0'..=b'9' | b'-' | b'+' => {}
                b'.' | b'e' | b'E' => float = true,
                _ => break,
            }
            self.i += 1;
        }
        let t = core::str::from_utf8(&self.b[start..self.i]).unwrap_or("");
        if t.is_empty() {
            return Err(self.err("unexpected character"));
        }
        if !float {
            if let Ok(n) = t.parse::<i64>() {
                return Ok(Value::Int(n));
            }
        }
        t.parse::<f64>()
            .map(Value::Float)
            .map_err(|_| self.err("bad number"))
    }
    fn hex4(&mut self) -> Result<u32, String> {
        let h = self
            .b
            .get(self.i..self.i + 4)
            .and_then(|h| core::str::from_utf8(h).ok())
            .and_then(|h| u32::from_str_radix(h, 16).ok())
            .ok_or_else(|| self.err("bad \\u escape"))?;
        self.i += 4;
        Ok(h)
    }
    fn string(&mut self) -> Result<String, String> {
        self.i += 1; // 开头的引号
        let mut out = String::new();
        loop {
            let start = self.i;
            while let Some(&c) = self.b.get(self.i) {
                if c == b'"' || c == b'\\' {
                    break;
                }
                self.i += 1;
            }
            out.push_str(
                core::str::from_utf8(&self.b[start..self.i]).map_err(|_| self.err("bad utf-8"))?,
            );
            match self.b.get(self.i) {
                None => return Err(self.err("unterminated string")),
                Some(b'"') => {
                    self.i += 1;
                    return Ok(out);
                }
                _ => {
                    self.i += 1;
                    let e = *self.b.get(self.i).ok_or_else(|| self.err("bad escape"))?;
                    self.i += 1;
                    match e {
                        b'n' => out.push('\n'),
                        b't' => out.push('\t'),
                        b'r' => out.push('\r'),
                        b'b' => out.push('\u{8}'),
                        b'f' => out.push('\u{c}'),
                        b'/' => out.push('/'),
                        b'\\' => out.push('\\'),
                        b'"' => out.push('"'),
                        b'u' => {
                            let mut c = self.hex4()?;
                            if (0xd800..0xdc00).contains(&c)
                                && self.b.get(self.i..self.i + 2) == Some(b"\\u")
                            {
                                self.i += 2;
                                let lo = self.hex4()?;
                                c = 0x10000
                                    + ((c - 0xd800) << 10)
                                    + (lo.wrapping_sub(0xdc00) & 0x3ff);
                            }
                            out.push(char::from_u32(c).unwrap_or('\u{fffd}'));
                        }
                        _ => return Err(self.err("bad escape")),
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let src = r#"{"a":[1,2.5,"x\n\"y\"",{"b":-3}],"c":"é☃","d":2.0,"e":1e300}"#;
        let v = parse(src).unwrap();
        let s = stringify(&v);
        assert_eq!(parse(&s).unwrap(), v);
        assert!(s.contains("\"d\":2.0"), "{s}");
        assert_eq!(parse("true").unwrap(), Value::Bool(true));
        assert_eq!(parse("null").unwrap(), Value::Null);
        let b = parse(r#"{"a":true,"b":false,"c":null,"d":[null]}"#).unwrap();
        assert_eq!(stringify(&b), r#"{"a":true,"b":false,"c":null,"d":[null]}"#);
        let xt = Value::Xt(alloc::sync::Arc::new(crate::value::Xt {
            addr: 7,
            caps: alloc::vec![Value::Int(3)],
        }));
        let l = Value::list(alloc::vec![xt.clone()]);
        assert_eq!(parse_snapshot(&stringify_snapshot(&l)).unwrap(), l);
        assert_eq!(stringify(&l), r#"["<xt 7>"]"#);
        assert_eq!(parse(r#""\ud83d\ude00""#).unwrap(), Value::str("😀"));
        assert!(parse("[1,").is_err());
        assert!(parse("{\"a\" 1}").is_err());
        assert!(parse("1 2").is_err());
        let deep = "[".repeat(100) + &"]".repeat(100);
        assert!(parse(&deep).is_err());
    }
}
