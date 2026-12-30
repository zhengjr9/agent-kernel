//! CEL（Common Expression Language）的求值器，给 CRD 的 `x-kubernetes-validations`、
//! ValidatingAdmissionPolicy（`vap.rs`）和准入 webhook 的 `matchConditions` 用。
//!
//! 语言：字面量（整数、`u` 结尾的无符号整数、浮点、单双引号 / 三引号 / `r` 原样字符串、`b"…"` 字节串、
//! true/false/null、列表 `[…]`、映射 `{k: v}`，列表和映射里的可选元素 `[?x]` / `{?k: v}`）、变量、
//! 字段 `a.b`、下标 `x[i]` / `m["k"]`、可选字段 `a.?b` / `a[?k]`、运算 `! - * / % + - < <= > >= == != in
//! && || ?:`（`&&` / `||` 和 CEL 一样可交换：一边出错、另一边能决定结果时不算错）、类型名（`int`、`string`……）。
//! 宏：`has`、`all`、`exists`、`exists_one`、`map`（两个和三个参数）、`filter`、两个变量的 `all` / `exists` /
//! `existsOne` / `transformList` / `transformMap`、`cel.bind`、`optMap`、`optFlatMap`。
//! 函数库（Kubernetes 的 CEL 环境里有的）：标准库（`size`、`contains`、`startsWith`、`endsWith`、`matches`、
//! 类型转换 `int` `uint` `double` `string` `bool` `bytes` `dyn` `type`、`timestamp` / `duration` 和它们的
//! `getFullYear` … `getMilliseconds`（可带时区）），strings 扩展（`charAt`、`indexOf`、`lastIndexOf`、
//! `lowerAscii`、`upperAscii`、`replace`、`split`、`substring`、`trim`、`join`、`reverse`、`strings.quote`、
//! `format`），Kubernetes 的 lists（`isSorted`、`sum`、`min`、`max`、`indexOf`、`lastIndexOf`）和 cel-go 的
//! lists 扩展（`slice`、`flatten`、`distinct`、`reverse`、`sort`、`lists.range`），sets（`sets.contains`、
//! `sets.equivalent`、`sets.intersects`），regex（`find`、`findAll`），url（`url`、`isURL`、`getScheme` …
//! `getQuery`），ip / cidr（`ip`、`isIP`、`cidr`、`isCIDR`、`family`、`isLoopback` … `containsIP`、
//! `containsCIDR`、`masked`、`prefixLength`），quantity（`quantity`、`isQuantity`、`add`、`sub`、
//! `compareTo`、`isLessThan`、`isGreaterThan`、`asInteger`、`asApproximateFloat`、`isInteger`、`sign`），
//! math（`math.greatest`、`math.least`、`math.ceil`、`math.floor`、`math.round`、`math.abs`、`math.sign`、
//! `math.isNaN`、`math.isInf`、`math.isFinite`），optional（`optional.of`、`optional.none`、
//! `optional.ofNonZeroValue`、`hasValue`、`value`、`orValue`、`or`），authorizer（ValidatingAdmissionPolicy 的
//! `authorizer.group(…).resource(…).namespace(…).name(…).check(verb).allowed()` 等，见 [`Authz`]）。
//!
//! 代价：求值时按 cel-go 的方式记“实际代价”（每个节点 1，字符串和列表的操作按长度另加），超过上限时报
//! `operation cancelled: actual cost limit exceeded`；[`estimate`] 按 schema 给出的最大长度
//! （`maxLength` / `maxItems` / `maxProperties`，没写时按 3 MiB 的请求大小推）静态估算最坏代价，
//! 顺便做字段的静态检查（schema 里没有的字段在编译时就报 `undefined field`）。
//! 和 cel-go 的不同：类型检查只按 schema 查字段和明显的字面量类型，别的类型错误在求值时才报；
//! 估算的数字和 cel-go 的不完全一样（同一个量级）。

use crate::json::Json;
use std::net::IpAddr;

// ------------------------------------------------------------------ 值

#[derive(Debug, Clone, PartialEq)]
pub enum Val {
    Null,
    Bool(bool),
    Int(i64),
    Uint(u64),
    Double(f64),
    Str(String),
    List(Vec<Val>),
    Map(Vec<(Val, Val)>),
    Type(String),
    Bytes(Vec<u8>),
    /// Unix 纪元起的纳秒
    Timestamp(i128),
    /// 纳秒
    Duration(i128),
    Quantity(Quantity),
    Optional(Option<Box<Val>>),
    Url(Box<Url>),
    Ip(IpAddr),
    /// 写下来的地址和前缀长度
    Cidr(IpAddr, u8),
    Authz(Box<Authz>),
}

const NS: i128 = 1_000_000_000;
/// timestamp 的范围（和 CEL 一样）：0001-01-01T00:00:00Z ..= 9999-12-31T23:59:59.999999999Z
const TS_MIN: i128 = -62_135_596_800 * NS;
const TS_MAX: i128 = 253_402_300_799 * NS + 999_999_999;
/// duration 的范围（cel-go 用 Go 的 time.Duration，±292 年）
const DUR_MAX: i128 = i64::MAX as i128;

impl Val {
    pub fn from_json(j: &Json) -> Val {
        match j {
            Json::Null => Val::Null,
            Json::Bool(b) => Val::Bool(*b),
            Json::Num(n) if n.fract() == 0.0 && n.abs() < 9.0e15 => Val::Int(*n as i64),
            Json::Num(n) => Val::Double(*n),
            Json::Str(s) => Val::Str(s.clone()),
            Json::Arr(a) => Val::List(a.iter().map(Val::from_json).collect()),
            Json::Obj(m) => Val::Map(
                m.iter()
                    .map(|(k, v)| (Val::Str(k.clone()), Val::from_json(v)))
                    .collect(),
            ),
        }
    }

    /// 按 OpenAPI schema 转换（和 Kubernetes 一样：`type: number` 是 double，`format: date-time` 的字符串是
    /// timestamp，`format: duration` 是 duration，`format: byte` 是 bytes，`x-kubernetes-int-or-string` 保持原样）。
    pub fn from_json_schema(j: &Json, sch: Option<&Json>) -> Val {
        let Some(s) = sch else {
            return Val::from_json(j);
        };
        let ty = s.get("type").and_then(Json::str).unwrap_or("");
        let fmt = s.get("format").and_then(Json::str).unwrap_or("");
        match (j, ty) {
            (Json::Num(n), "number") => Val::Double(*n),
            (Json::Str(x), "string") => match fmt {
                "date-time" => parse_timestamp(x)
                    .map(Val::Timestamp)
                    .unwrap_or_else(|_| Val::Str(x.clone())),
                "duration" => parse_duration(x)
                    .map(Val::Duration)
                    .unwrap_or_else(|_| Val::Str(x.clone())),
                "byte" => crate::json::b64_decode(x)
                    .map(Val::Bytes)
                    .unwrap_or_else(|| Val::Str(x.clone())),
                _ => Val::Str(x.clone()),
            },
            (Json::Arr(a), _) => {
                let it = s.get("items");
                Val::List(a.iter().map(|x| Val::from_json_schema(x, it)).collect())
            }
            (Json::Obj(m), _) => {
                let props = s.get("properties");
                let extra = s
                    .get("additionalProperties")
                    .filter(|x| matches!(x, Json::Obj(_)));
                Val::Map(
                    m.iter()
                        .map(|(k, v)| {
                            let ps = props.and_then(|p| p.get(k)).or(extra);
                            (Val::Str(k.clone()), Val::from_json_schema(v, ps))
                        })
                        .collect(),
                )
            }
            _ => Val::from_json(j),
        }
    }

    pub fn type_name(&self) -> &'static str {
        match self {
            Val::Null => "null_type",
            Val::Bool(_) => "bool",
            Val::Int(_) => "int",
            Val::Uint(_) => "uint",
            Val::Double(_) => "double",
            Val::Str(_) => "string",
            Val::List(_) => "list",
            Val::Map(_) => "map",
            Val::Type(_) => "type",
            Val::Bytes(_) => "bytes",
            Val::Timestamp(_) => "google.protobuf.Timestamp",
            Val::Duration(_) => "google.protobuf.Duration",
            Val::Quantity(_) => "kubernetes.Quantity",
            Val::Optional(_) => "optional_type",
            Val::Url(_) => "kubernetes.URL",
            Val::Ip(_) => "net.IP",
            Val::Cidr(..) => "net.CIDR",
            Val::Authz(a) => a.type_name(),
        }
    }

    /// 转回 JSON（`messageExpression` 的结果、VAP 的 auditAnnotations 用）
    pub fn to_json(&self) -> Json {
        match self {
            Val::Null | Val::Optional(None) | Val::Authz(_) => Json::Null,
            Val::Bool(b) => Json::Bool(*b),
            Val::Int(i) => Json::Num(*i as f64),
            Val::Uint(u) => Json::Num(*u as f64),
            Val::Double(d) => Json::Num(*d),
            Val::Str(s) | Val::Type(s) => Json::Str(s.clone()),
            Val::List(l) => Json::Arr(l.iter().map(Val::to_json).collect()),
            Val::Map(m) => Json::Obj(
                m.iter()
                    .map(|(k, v)| (to_string(k).unwrap_or_default(), v.to_json()))
                    .collect(),
            ),
            Val::Optional(Some(v)) => v.to_json(),
            o => Json::Str(to_string(o).unwrap_or_default()),
        }
    }

    /// 零值（`optional.ofNonZeroValue` 用）
    fn is_zero(&self) -> bool {
        match self {
            Val::Null => true,
            Val::Bool(b) => !b,
            Val::Int(i) => *i == 0,
            Val::Uint(u) => *u == 0,
            Val::Double(d) => *d == 0.0,
            Val::Str(s) => s.is_empty(),
            Val::Bytes(b) => b.is_empty(),
            Val::List(l) => l.is_empty(),
            Val::Map(m) => m.is_empty(),
            Val::Timestamp(t) => *t == 0,
            Val::Duration(d) => *d == 0,
            Val::Optional(o) => o.is_none(),
            _ => false,
        }
    }
}

// ------------------------------------------------------------------ 词法

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Num(String),
    Str(String),
    Bytes(Vec<u8>),
    Id(String),
    Op(String),
}

fn push_char(ch: char, v: &mut Vec<u8>) {
    let mut b = [0u8; 4];
    v.extend_from_slice(ch.encode_utf8(&mut b).as_bytes());
}

fn lex(s: &str) -> Result<Vec<Tok>, String> {
    let c: Vec<char> = s.chars().collect();
    let mut i = 0;
    let mut out = Vec::new();
    while i < c.len() {
        let ch = c[i];
        if ch.is_whitespace() {
            i += 1;
            continue;
        }
        // 注释
        if ch == '/' && c.get(i + 1) == Some(&'/') {
            while i < c.len() && c[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if ch.is_ascii_digit() || (ch == '.' && c.get(i + 1).is_some_and(|d| d.is_ascii_digit())) {
            let st = i;
            if ch == '0' && matches!(c.get(i + 1), Some('x' | 'X')) {
                i += 2;
                while i < c.len() && c[i].is_ascii_hexdigit() {
                    i += 1;
                }
            } else {
                while i < c.len() && c[i].is_ascii_digit() {
                    i += 1;
                }
                // 小数点后面要是数字（`1.size()` 这样的不算小数）
                if i < c.len() && c[i] == '.' && c.get(i + 1).is_some_and(|d| d.is_ascii_digit()) {
                    i += 1;
                    while i < c.len() && c[i].is_ascii_digit() {
                        i += 1;
                    }
                }
                if i < c.len() && matches!(c[i], 'e' | 'E') {
                    i += 1;
                    if i < c.len() && matches!(c[i], '+' | '-') {
                        i += 1;
                    }
                    while i < c.len() && c[i].is_ascii_digit() {
                        i += 1;
                    }
                }
            }
            if i < c.len() && matches!(c[i], 'u' | 'U') {
                i += 1;
            }
            out.push(Tok::Num(c[st..i].iter().collect()));
            continue;
        }
        // 前缀：r（原样）、b（字节串），可以组合
        let mut j = i;
        let (mut raw, mut bytes) = (false, false);
        while j < c.len() && j - i < 2 && matches!(c[j], 'r' | 'R' | 'b' | 'B') {
            if matches!(c[j], 'r' | 'R') {
                raw = true;
            } else {
                bytes = true;
            }
            j += 1;
        }
        let quoted = matches!(c.get(j), Some('"' | '\''));
        if ch == '"' || ch == '\'' || (j > i && quoted) {
            i = j;
            let q = c[i];
            let triple = c.get(i + 1) == Some(&q) && c.get(i + 2) == Some(&q);
            i += if triple { 3 } else { 1 };
            let mut v: Vec<u8> = Vec::new();
            loop {
                let Some(&x) = c.get(i) else {
                    return Err("unterminated string".into());
                };
                if x == q && (!triple || (c.get(i + 1) == Some(&q) && c.get(i + 2) == Some(&q))) {
                    i += if triple { 3 } else { 1 };
                    break;
                }
                if !triple && x == '\n' {
                    return Err("unterminated string (newline in a quoted literal)".into());
                }
                if x == '\\' && !raw {
                    let e = *c.get(i + 1).ok_or("bad escape")?;
                    i += 2;
                    match e {
                        'n' => v.push(b'\n'),
                        't' => v.push(b'\t'),
                        'r' => v.push(b'\r'),
                        'a' => v.push(7),
                        'b' => v.push(8),
                        'f' => v.push(12),
                        'v' => v.push(11),
                        '\\' | '"' | '\'' | '`' | '?' => v.push(e as u8),
                        'x' | 'X' => {
                            let h: String =
                                c.get(i..i + 2).ok_or("bad \\x escape")?.iter().collect();
                            i += 2;
                            let n = u8::from_str_radix(&h, 16).map_err(|_| "bad \\x escape")?;
                            if bytes {
                                v.push(n);
                            } else {
                                push_char(n as char, &mut v);
                            }
                        }
                        'u' | 'U' => {
                            let w = if e == 'u' { 4 } else { 8 };
                            let h: String =
                                c.get(i..i + w).ok_or("bad \\u escape")?.iter().collect();
                            i += w;
                            let ch = char::from_u32(
                                u32::from_str_radix(&h, 16).map_err(|_| "bad \\u escape")?,
                            )
                            .ok_or("bad \\u escape")?;
                            push_char(ch, &mut v);
                        }
                        '0'..='3' => {
                            let o: String = c
                                .get(i - 1..i + 2)
                                .ok_or("bad octal escape")?
                                .iter()
                                .collect();
                            i += 2;
                            let n = u8::from_str_radix(&o, 8).map_err(|_| "bad octal escape")?;
                            if bytes {
                                v.push(n);
                            } else {
                                push_char(n as char, &mut v);
                            }
                        }
                        o => return Err(format!("unknown escape \\{o}")),
                    }
                    continue;
                }
                push_char(x, &mut v);
                i += 1;
            }
            if bytes {
                out.push(Tok::Bytes(v));
            } else {
                out.push(Tok::Str(
                    String::from_utf8(v).map_err(|_| "invalid UTF-8 in string literal")?,
                ));
            }
            continue;
        }
        if ch.is_alphabetic() || ch == '_' {
            let st = i;
            while i < c.len() && (c[i].is_alphanumeric() || c[i] == '_') {
                i += 1;
            }
            out.push(Tok::Id(c[st..i].iter().collect()));
            continue;
        }
        let two: String = c[i..(i + 2).min(c.len())].iter().collect();
        if ["&&", "||", "==", "!=", "<=", ">="].contains(&two.as_str()) {
            out.push(Tok::Op(two));
            i += 2;
            continue;
        }
        if "+-*/%<>!?:.,()[]{}".contains(ch) {
            out.push(Tok::Op(ch.to_string()));
            i += 1;
            continue;
        }
        return Err(format!("unexpected character {ch:?}"));
    }
    Ok(out)
}

// ------------------------------------------------------------------ 语法

#[derive(Debug, Clone)]
enum Expr {
    Lit(Val),
    Ident(String),
    Field(Box<Expr>, String),
    /// `a.?b`
    OptField(Box<Expr>, String),
    Index(Box<Expr>, Box<Expr>),
    /// `a[?b]`
    OptIndex(Box<Expr>, Box<Expr>),
    Call(Option<Box<Expr>>, String, Vec<Expr>),
    Unary(char, Box<Expr>),
    Bin(String, Box<Expr>, Box<Expr>),
    Cond(Box<Expr>, Box<Expr>, Box<Expr>),
    /// (元素, 是不是可选元素 `?x`)
    List(Vec<(Expr, bool)>),
    Map(Vec<(Expr, Expr, bool)>),
}

/// 表达式嵌套的上限（防止深递归把栈用完）
const MAX_DEPTH: usize = 48;
/// 表达式源码长度上限（防病态输入）
const MAX_SRC: usize = 100_000;

struct P {
    t: Vec<Tok>,
    i: usize,
    depth: usize,
}

impl P {
    fn peek_op(&self, o: &str) -> bool {
        matches!(self.t.get(self.i), Some(Tok::Op(x)) if x == o)
    }
    fn eat(&mut self, o: &str) -> bool {
        if self.peek_op(o) {
            self.i += 1;
            true
        } else {
            false
        }
    }
    fn want(&mut self, o: &str) -> Result<(), String> {
        if self.eat(o) {
            Ok(())
        } else {
            Err(format!(
                "expected {o:?}{}",
                match self.t.get(self.i) {
                    Some(t) => format!(", found {t:?}"),
                    None => " at the end of the expression".into(),
                }
            ))
        }
    }
    fn expr(&mut self) -> Result<Expr, String> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err("expression recursion limit exceeded".into());
        }
        let c = self.or()?;
        let r = if self.eat("?") {
            let a = self.or()?;
            self.want(":")?;
            let b = self.expr()?;
            Expr::Cond(Box::new(c), Box::new(a), Box::new(b))
        } else {
            c
        };
        self.depth -= 1;
        Ok(r)
    }
    fn or(&mut self) -> Result<Expr, String> {
        let mut l = self.and()?;
        while self.eat("||") {
            l = Expr::Bin("||".into(), Box::new(l), Box::new(self.and()?));
        }
        Ok(l)
    }
    fn and(&mut self) -> Result<Expr, String> {
        let mut l = self.rel()?;
        while self.eat("&&") {
            l = Expr::Bin("&&".into(), Box::new(l), Box::new(self.rel()?));
        }
        Ok(l)
    }
    fn rel(&mut self) -> Result<Expr, String> {
        let mut l = self.add()?;
        loop {
            let op = match self.t.get(self.i) {
                Some(Tok::Op(o)) if ["<", "<=", ">", ">=", "==", "!="].contains(&o.as_str()) => {
                    o.clone()
                }
                Some(Tok::Id(x)) if x == "in" => "in".into(),
                _ => return Ok(l),
            };
            self.i += 1;
            l = Expr::Bin(op, Box::new(l), Box::new(self.add()?));
        }
    }
    fn add(&mut self) -> Result<Expr, String> {
        let mut l = self.mul()?;
        loop {
            let op = if self.eat("+") {
                "+"
            } else if self.eat("-") {
                "-"
            } else {
                return Ok(l);
            };
            l = Expr::Bin(op.into(), Box::new(l), Box::new(self.mul()?));
        }
    }
    fn mul(&mut self) -> Result<Expr, String> {
        let mut l = self.unary()?;
        loop {
            let op = if self.eat("*") {
                "*"
            } else if self.eat("/") {
                "/"
            } else if self.eat("%") {
                "%"
            } else {
                return Ok(l);
            };
            l = Expr::Bin(op.into(), Box::new(l), Box::new(self.unary()?));
        }
    }
    fn unary(&mut self) -> Result<Expr, String> {
        self.depth += 1;
        if self.depth > MAX_DEPTH * 2 {
            return Err("expression recursion limit exceeded".into());
        }
        let r = if self.eat("!") {
            Expr::Unary('!', Box::new(self.unary()?))
        } else if self.eat("-") {
            // `-9223372036854775808` 这样的字面量
            let mut lit = None;
            if let Some(Tok::Num(n)) = self.t.get(self.i).cloned() {
                if !n.ends_with(['u', 'U']) && !n.contains(['.', 'e', 'E']) && !n.starts_with("0x")
                {
                    if let Ok(v) = format!("-{n}").parse::<i64>() {
                        self.i += 1;
                        lit = Some(self.postfix(Expr::Lit(Val::Int(v)))?);
                    }
                }
            }
            match lit {
                Some(l) => l,
                None => Expr::Unary('-', Box::new(self.unary()?)),
            }
        } else {
            self.member()?
        };
        self.depth -= 1;
        Ok(r)
    }
    fn args(&mut self, close: &str) -> Result<Vec<Expr>, String> {
        let mut v = Vec::new();
        if self.eat(close) {
            return Ok(v);
        }
        loop {
            v.push(self.expr()?);
            if self.eat(close) {
                return Ok(v);
            }
            self.want(",")?;
            if self.eat(close) {
                return Ok(v);
            }
        }
    }
    fn member(&mut self) -> Result<Expr, String> {
        let e = self.primary()?;
        self.postfix(e)
    }
    fn postfix(&mut self, mut e: Expr) -> Result<Expr, String> {
        loop {
            if self.eat(".") {
                let opt = self.eat("?");
                let Some(Tok::Id(name)) = self.t.get(self.i).cloned() else {
                    return Err("expected a field name after '.'".into());
                };
                self.i += 1;
                if !opt && self.eat("(") {
                    let a = self.args(")")?;
                    e = Expr::Call(Some(Box::new(e)), name, a);
                } else if opt {
                    e = Expr::OptField(Box::new(e), name);
                } else {
                    e = Expr::Field(Box::new(e), name);
                }
            } else if self.eat("[") {
                let opt = self.eat("?");
                let ix = self.expr()?;
                self.want("]")?;
                e = if opt {
                    Expr::OptIndex(Box::new(e), Box::new(ix))
                } else {
                    Expr::Index(Box::new(e), Box::new(ix))
                };
            } else {
                return Ok(e);
            }
        }
    }
    fn primary(&mut self) -> Result<Expr, String> {
        let t = self
            .t
            .get(self.i)
            .cloned()
            .ok_or("unexpected end of expression")?;
        self.i += 1;
        Ok(match t {
            Tok::Num(n) => Expr::Lit(num_lit(&n)?),
            Tok::Str(s) => Expr::Lit(Val::Str(s)),
            Tok::Bytes(b) => Expr::Lit(Val::Bytes(b)),
            Tok::Id(id) => match id.as_str() {
                "true" => Expr::Lit(Val::Bool(true)),
                "false" => Expr::Lit(Val::Bool(false)),
                "null" => Expr::Lit(Val::Null),
                _ if self.eat("(") => Expr::Call(None, id, self.args(")")?),
                _ => Expr::Ident(id),
            },
            Tok::Op(o) if o == "(" => {
                let e = self.expr()?;
                self.want(")")?;
                e
            }
            Tok::Op(o) if o == "." => {
                // `.name` 开头的绝对名字，和不带点的一样
                match self.t.get(self.i).cloned() {
                    Some(Tok::Id(id)) => {
                        self.i += 1;
                        if self.eat("(") {
                            Expr::Call(None, id, self.args(")")?)
                        } else {
                            Expr::Ident(id)
                        }
                    }
                    _ => return Err("expected a name after '.'".into()),
                }
            }
            Tok::Op(o) if o == "[" => {
                let mut v = Vec::new();
                if !self.eat("]") {
                    loop {
                        let opt = self.eat("?");
                        v.push((self.expr()?, opt));
                        if self.eat("]") {
                            break;
                        }
                        self.want(",")?;
                        if self.eat("]") {
                            break;
                        }
                    }
                }
                Expr::List(v)
            }
            Tok::Op(o) if o == "{" => {
                let mut v = Vec::new();
                if !self.eat("}") {
                    loop {
                        let opt = self.eat("?");
                        let k = self.expr()?;
                        self.want(":")?;
                        v.push((k, self.expr()?, opt));
                        if self.eat("}") {
                            break;
                        }
                        self.want(",")?;
                        if self.eat("}") {
                            break;
                        }
                    }
                }
                Expr::Map(v)
            }
            Tok::Op(o) => return Err(format!("unexpected {o:?}")),
        })
    }
}

fn num_lit(n: &str) -> Result<Val, String> {
    let bad = || format!("invalid number {n}");
    if let Some(u) = n.strip_suffix(['u', 'U']) {
        let v = if let Some(h) = u.strip_prefix("0x").or(u.strip_prefix("0X")) {
            u64::from_str_radix(h, 16)
        } else {
            u.parse()
        };
        return v.map(Val::Uint).map_err(|_| bad());
    }
    if let Some(h) = n.strip_prefix("0x").or(n.strip_prefix("0X")) {
        return i64::from_str_radix(h, 16).map(Val::Int).map_err(|_| bad());
    }
    if n.contains(['.', 'e', 'E']) {
        return n.parse().map(Val::Double).map_err(|_| bad());
    }
    n.parse().map(Val::Int).map_err(|_| bad())
}

// ------------------------------------------------------------------ 编译

#[derive(Debug, Clone)]
pub struct Program {
    expr: Expr,
    /// 用到了 `oldSelf`（转换规则）
    pub uses_old: bool,
    /// 用到的变量
    pub vars_used: Vec<String>,
}

/// 名字空间里的函数（`strings.quote` 这样写的）
const NAMESPACES: &[&str] = &["strings", "sets", "math", "optional", "cel", "lists"];
/// 类型名（`type(x) == int`）
const TYPE_NAMES: &[&str] = &[
    "int",
    "uint",
    "double",
    "bool",
    "string",
    "bytes",
    "list",
    "map",
    "null_type",
    "type",
];

/// 编译一条 CRD 规则（变量 `self`、`oldSelf`）。
pub fn compile(src: &str) -> Result<Program, String> {
    compile_with(src, &["self", "oldSelf"])
}

/// 按给定的变量编译。
pub fn compile_with(src: &str, vars: &[&str]) -> Result<Program, String> {
    if src.len() > MAX_SRC {
        return Err("expression is too long".into());
    }
    let mut p = P {
        t: lex(src)?,
        i: 0,
        depth: 0,
    };
    if p.t.is_empty() {
        return Err("empty expression".into());
    }
    let expr = p.expr()?;
    if p.i != p.t.len() {
        return Err(format!(
            "unexpected token after the expression: {:?}",
            p.t[p.i]
        ));
    }
    let mut scope: Vec<String> = vars.iter().map(|s| s.to_string()).collect();
    let expr = resolve(expr, &mut scope)?;
    let mut used = Vec::new();
    collect_vars(&expr, vars, &mut vec![], &mut used);
    Ok(Program {
        uses_old: used.iter().any(|v| v == "oldSelf"),
        vars_used: used,
        expr,
    })
}

fn is_macro(name: &str, n: usize, has_recv: bool) -> bool {
    has_recv
        && match name {
            "all" | "exists" | "exists_one" | "existsOne" => n == 2 || n == 3,
            "map" => n == 2 || n == 3,
            "filter" | "optMap" | "optFlatMap" => n == 2,
            "transformList" | "transformMap" => n == 3 || n == 4,
            _ => false,
        }
}

/// 宏的循环变量个数
fn macro_vars(name: &str, n: usize) -> usize {
    if matches!(name, "transformList" | "transformMap")
        || (n == 3 && matches!(name, "all" | "exists" | "exists_one" | "existsOne"))
    {
        2
    } else {
        1
    }
}

fn resolve_all(v: Vec<Expr>, scope: &mut Vec<String>) -> Result<Vec<Expr>, String> {
    v.into_iter().map(|a| resolve(a, scope)).collect()
}

/// 名字解析：检查变量都声明过，名字空间里的函数改成 `ns.f` 的全局函数，类型名变成类型字面量。
fn resolve(e: Expr, scope: &mut Vec<String>) -> Result<Expr, String> {
    let bx = |e: Expr| Box::new(e);
    Ok(match e {
        Expr::Ident(x) => {
            if scope.contains(&x) {
                Expr::Ident(x)
            } else if TYPE_NAMES.contains(&x.as_str()) {
                Expr::Lit(Val::Type(x))
            } else {
                return Err(format!("undeclared reference to '{x}'"));
            }
        }
        Expr::Lit(v) => Expr::Lit(v),
        Expr::Field(a, f) => {
            // google.protobuf.Timestamp / Duration 这样的类型名
            if let Expr::Field(g, p) = &*a {
                if matches!(&**g, Expr::Ident(x) if x == "google" && !scope.contains(x))
                    && p == "protobuf"
                    && matches!(f.as_str(), "Timestamp" | "Duration")
                {
                    return Ok(Expr::Lit(Val::Type(format!("google.protobuf.{f}"))));
                }
            }
            Expr::Field(bx(resolve(*a, scope)?), f)
        }
        Expr::OptField(a, f) => Expr::OptField(bx(resolve(*a, scope)?), f),
        Expr::Unary(o, a) => Expr::Unary(o, bx(resolve(*a, scope)?)),
        Expr::Index(a, b) => Expr::Index(bx(resolve(*a, scope)?), bx(resolve(*b, scope)?)),
        Expr::OptIndex(a, b) => Expr::OptIndex(bx(resolve(*a, scope)?), bx(resolve(*b, scope)?)),
        Expr::Bin(o, a, b) => Expr::Bin(o, bx(resolve(*a, scope)?), bx(resolve(*b, scope)?)),
        Expr::Cond(a, b, c) => Expr::Cond(
            bx(resolve(*a, scope)?),
            bx(resolve(*b, scope)?),
            bx(resolve(*c, scope)?),
        ),
        Expr::List(v) => Expr::List(
            v.into_iter()
                .map(|(x, o)| Ok((resolve(x, scope)?, o)))
                .collect::<Result<_, String>>()?,
        ),
        Expr::Map(v) => Expr::Map(
            v.into_iter()
                .map(|(a, b, o)| Ok((resolve(a, scope)?, resolve(b, scope)?, o)))
                .collect::<Result<_, String>>()?,
        ),
        Expr::Call(recv, name, args) => {
            // ns.f(…)
            if let Some(Expr::Ident(ns)) = recv.as_deref() {
                if NAMESPACES.contains(&ns.as_str()) && !scope.contains(ns) {
                    let full = format!("{ns}.{name}");
                    if full == "cel.bind" {
                        let Ok([Expr::Ident(v), init, body]) = <[Expr; 3]>::try_from(args) else {
                            return Err("cel.bind() wants (variable, init, expression)".into());
                        };
                        let init = resolve(init, scope)?;
                        scope.push(v.clone());
                        let body = resolve(body, scope);
                        scope.pop();
                        return Ok(Expr::Call(None, full, vec![Expr::Ident(v), init, body?]));
                    }
                    return Ok(Expr::Call(None, full, resolve_all(args, scope)?));
                }
            }
            if is_macro(&name, args.len(), recv.is_some()) {
                let r = resolve(*recv.unwrap(), scope)?;
                let nvars = macro_vars(&name, args.len());
                let mut out = Vec::new();
                for a in args.iter().take(nvars) {
                    let Expr::Ident(v) = a else {
                        return Err(format!(
                            "{name}() wants a variable name as its first argument"
                        ));
                    };
                    out.push(Expr::Ident(v.clone()));
                    scope.push(v.clone());
                }
                let rest = resolve_all(args.into_iter().skip(nvars).collect(), scope);
                scope.truncate(scope.len() - nvars);
                out.extend(rest?);
                return Ok(Expr::Call(Some(bx(r)), name, out));
            }
            if recv.is_none() && name == "has" {
                return match <[Expr; 1]>::try_from(args) {
                    Ok([Expr::Field(a, f)]) => Ok(Expr::Call(
                        None,
                        name,
                        vec![Expr::Field(bx(resolve(*a, scope)?), f)],
                    )),
                    _ => Err("has() wants a field selection such as has(self.field)".into()),
                };
            }
            let recv = match recv {
                Some(r) => Some(bx(resolve(*r, scope)?)),
                None => None,
            };
            Expr::Call(recv, name, resolve_all(args, scope)?)
        }
    })
}

/// 宏和 cel.bind 绑定的变量名
fn bound_vars(recv: bool, name: &str, args: &[Expr]) -> Vec<String> {
    let n = if name == "cel.bind" {
        1
    } else if is_macro(name, args.len(), recv) {
        macro_vars(name, args.len())
    } else {
        0
    };
    args.iter()
        .take(n)
        .filter_map(|a| match a {
            Expr::Ident(v) => Some(v.clone()),
            _ => None,
        })
        .collect()
}

fn collect_vars(e: &Expr, vars: &[&str], bound: &mut Vec<String>, out: &mut Vec<String>) {
    match e {
        Expr::Ident(x) => {
            if !bound.contains(x) && vars.contains(&x.as_str()) && !out.contains(x) {
                out.push(x.clone());
            }
        }
        Expr::Lit(_) => {}
        Expr::Field(a, _) | Expr::OptField(a, _) | Expr::Unary(_, a) => {
            collect_vars(a, vars, bound, out)
        }
        Expr::Index(a, b) | Expr::OptIndex(a, b) | Expr::Bin(_, a, b) => {
            collect_vars(a, vars, bound, out);
            collect_vars(b, vars, bound, out);
        }
        Expr::Cond(a, b, c) => {
            collect_vars(a, vars, bound, out);
            collect_vars(b, vars, bound, out);
            collect_vars(c, vars, bound, out);
        }
        Expr::List(v) => v
            .iter()
            .for_each(|(x, _)| collect_vars(x, vars, bound, out)),
        Expr::Map(v) => v.iter().for_each(|(a, b, _)| {
            collect_vars(a, vars, bound, out);
            collect_vars(b, vars, bound, out);
        }),
        Expr::Call(r, name, args) => {
            if let Some(r) = r {
                collect_vars(r, vars, bound, out);
            }
            let nb = bound_vars(r.is_some(), name, args);
            if name == "cel.bind" && args.len() == 3 {
                collect_vars(&args[1], vars, bound, out);
                bound.extend(nb);
                collect_vars(&args[2], vars, bound, out);
                bound.pop();
                return;
            }
            let n = nb.len();
            bound.extend(nb);
            for a in &args[n..] {
                collect_vars(a, vars, bound, out);
            }
            bound.truncate(bound.len() - n);
        }
    }
}

// ------------------------------------------------------------------ 求值

/// 求值的选项
pub struct Opts<'a> {
    /// 实际代价的上限（Kubernetes 的 PerCallLimit 是 1,000,000）
    pub cost_limit: u64,
    /// `authorizer` 变量背后的授权检查
    pub authz: Option<&'a dyn Fn(&AuthzReq) -> Result<(bool, String), String>>,
}

/// Kubernetes 对一条表达式的实际代价上限（apiserver 的 `PerCallLimit`）
pub const PER_CALL_LIMIT: u64 = 1_000_000;
pub const COST_EXCEEDED: &str = "operation cancelled: actual cost limit exceeded";

impl Default for Opts<'_> {
    fn default() -> Self {
        Opts {
            cost_limit: PER_CALL_LIMIT,
            authz: None,
        }
    }
}

struct Env<'a> {
    vars: Vec<(String, Val)>,
    cost: u64,
    limit: u64,
    exceeded: bool,
    authz: Option<&'a dyn Fn(&AuthzReq) -> Result<(bool, String), String>>,
}

fn err<T>(m: impl Into<String>) -> Result<T, String> {
    Err(m.into())
}

fn no_overload<T>(f: &str, args: &[&Val]) -> Result<T, String> {
    let t: Vec<&str> = args.iter().map(|v| v.type_name()).collect();
    err(format!(
        "found no matching overload for '{f}' applied to '({})'",
        t.join(", ")
    ))
}

fn num(v: &Val) -> Option<f64> {
    match v {
        Val::Int(i) => Some(*i as f64),
        Val::Uint(u) => Some(*u as f64),
        Val::Double(d) => Some(*d),
        _ => None,
    }
}

/// CEL 的相等：不同类型不相等（不报错），数值跨类型按值比较
pub fn eq(a: &Val, b: &Val) -> bool {
    match (a, b) {
        (Val::List(x), Val::List(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(p, q)| eq(p, q))
        }
        (Val::Map(x), Val::Map(y)) => {
            x.len() == y.len()
                && x.iter()
                    .all(|(k, v)| y.iter().any(|(k2, v2)| eq(k, k2) && eq(v, v2)))
        }
        (Val::Optional(x), Val::Optional(y)) => match (x, y) {
            (None, None) => true,
            (Some(p), Some(q)) => eq(p, q),
            _ => false,
        },
        (Val::Quantity(x), Val::Quantity(y)) => x.cmp(y) == std::cmp::Ordering::Equal,
        (Val::Int(x), Val::Uint(y)) | (Val::Uint(y), Val::Int(x)) => *x >= 0 && *x as u64 == *y,
        (Val::Int(x), Val::Double(y)) | (Val::Double(y), Val::Int(x)) => (*x as f64) == *y,
        (Val::Uint(x), Val::Double(y)) | (Val::Double(y), Val::Uint(x)) => (*x as f64) == *y,
        _ => a == b,
    }
}

fn cmp(a: &Val, b: &Val) -> Result<std::cmp::Ordering, String> {
    use std::cmp::Ordering;
    match (a, b) {
        (Val::Str(x), Val::Str(y)) => Ok(x.cmp(y)),
        (Val::Bytes(x), Val::Bytes(y)) => Ok(x.cmp(y)),
        (Val::Bool(x), Val::Bool(y)) => Ok(x.cmp(y)),
        (Val::Int(x), Val::Int(y)) => Ok(x.cmp(y)),
        (Val::Uint(x), Val::Uint(y)) => Ok(x.cmp(y)),
        (Val::Int(x), Val::Uint(y)) => Ok(if *x < 0 {
            Ordering::Less
        } else {
            (*x as u64).cmp(y)
        }),
        (Val::Uint(x), Val::Int(y)) => Ok(if *y < 0 {
            Ordering::Greater
        } else {
            x.cmp(&(*y as u64))
        }),
        (Val::Timestamp(x), Val::Timestamp(y)) | (Val::Duration(x), Val::Duration(y)) => {
            Ok(x.cmp(y))
        }
        _ => match (num(a), num(b)) {
            (Some(p), Some(q)) => p.partial_cmp(&q).ok_or("NaN comparison".into()),
            _ => no_overload("_<_", &[a, b]),
        },
    }
}

fn truthy(v: Val, what: &str) -> Result<bool, String> {
    match v {
        Val::Bool(b) => Ok(b),
        o => no_overload(what, &[&o]),
    }
}

fn size(v: &Val) -> Result<i64, String> {
    Ok(match v {
        Val::Str(s) => s.chars().count() as i64,
        Val::Bytes(b) => b.len() as i64,
        Val::List(l) => l.len() as i64,
        Val::Map(m) => m.len() as i64,
        o => return no_overload("size", &[o]),
    })
}

fn map_get<'a>(m: &'a [(Val, Val)], k: &Val) -> Option<&'a Val> {
    m.iter().find(|(x, _)| eq(x, k)).map(|(_, v)| v)
}

fn field(v: &Val, name: &str) -> Result<Val, String> {
    match v {
        Val::Map(m) => map_get(m, &Val::Str(name.into()))
            .cloned()
            .ok_or_else(|| format!("no such key: {name}")),
        // 可选值上的选择：结果也是可选值
        Val::Optional(None) => Ok(Val::Optional(None)),
        Val::Optional(Some(x)) => Ok(Val::Optional(opt_field(x, name)?.map(Box::new))),
        Val::Authz(a) => a.field(name),
        o => err(format!(
            "type '{}' does not support field selection",
            o.type_name()
        )),
    }
}

fn opt_field(v: &Val, name: &str) -> Result<Option<Val>, String> {
    match v {
        Val::Map(m) => Ok(map_get(m, &Val::Str(name.into())).cloned()),
        Val::Optional(None) => Ok(None),
        Val::Optional(Some(x)) => opt_field(x, name),
        o => err(format!(
            "type '{}' does not support field selection",
            o.type_name()
        )),
    }
}

fn index(v: &Val, i: &Val) -> Result<Option<Val>, String> {
    match v {
        Val::List(l) => {
            let n = match i {
                Val::Int(n) => *n,
                Val::Uint(n) => *n as i64,
                Val::Double(d) if d.fract() == 0.0 => *d as i64,
                o => return no_overload("_[_]", &[v, o]),
            };
            Ok(usize::try_from(n).ok().and_then(|n| l.get(n)).cloned())
        }
        Val::Map(m) => Ok(map_get(m, i).cloned()),
        Val::Optional(None) => Ok(None),
        Val::Optional(Some(x)) => index(x, i),
        o => err(format!(
            "type '{}' does not support indexing",
            o.type_name()
        )),
    }
}

impl Env<'_> {
    fn get(&self, x: &str) -> Result<Val, String> {
        self.vars
            .iter()
            .rev()
            .find(|(n, _)| n == x)
            .map(|(_, v)| v.clone())
            .ok_or_else(|| format!("undeclared reference to '{x}'"))
    }

    fn charge(&mut self, n: u64) -> Result<(), String> {
        self.cost = self.cost.saturating_add(n);
        if self.cost > self.limit {
            self.exceeded = true;
            return err(COST_EXCEEDED);
        }
        Ok(())
    }

    /// 按长度另加的代价（cel-go 的“遍历代价”：每 10 个字符 / 元素记 1）
    fn charge_len(&mut self, len: usize) -> Result<(), String> {
        self.charge((len as u64).div_ceil(10))
    }

    fn eval(&mut self, e: &Expr) -> Result<Val, String> {
        if !matches!(e, Expr::Lit(_)) {
            self.charge(1)?;
        }
        match e {
            Expr::Lit(v) => Ok(v.clone()),
            Expr::Ident(x) => self.get(x),
            Expr::Field(a, f) => {
                let v = self.eval(a)?;
                field(&v, f)
            }
            Expr::OptField(a, f) => {
                let v = self.eval(a)?;
                Ok(Val::Optional(opt_field(&v, f)?.map(Box::new)))
            }
            Expr::Index(a, i) => {
                let (v, i) = (self.eval(a)?, self.eval(i)?);
                match (&v, index(&v, &i)?) {
                    (Val::Optional(_), r) => Ok(Val::Optional(r.map(Box::new))),
                    (_, Some(r)) => Ok(r),
                    (Val::List(_), None) => err(format!("index out of range: {}", show(&i))),
                    (_, None) => err(format!("no such key: {}", show(&i))),
                }
            }
            Expr::OptIndex(a, i) => {
                let (v, i) = (self.eval(a)?, self.eval(i)?);
                Ok(Val::Optional(index(&v, &i)?.map(Box::new)))
            }
            Expr::Unary('!', a) => Ok(Val::Bool(!truthy(self.eval(a)?, "!_")?)),
            Expr::Unary(_, a) => match self.eval(a)? {
                Val::Int(i) => i
                    .checked_neg()
                    .map(Val::Int)
                    .ok_or("integer overflow".into()),
                Val::Double(d) => Ok(Val::Double(-d)),
                Val::Duration(d) => Ok(Val::Duration(-d)),
                o => no_overload("-_", &[&o]),
            },
            Expr::Cond(c, a, b) => {
                if truthy(self.eval(c)?, "_?_:_")? {
                    self.eval(a)
                } else {
                    self.eval(b)
                }
            }
            Expr::List(v) => {
                let mut out = Vec::new();
                for (x, opt) in v {
                    let val = self.eval(x)?;
                    if *opt {
                        match val {
                            Val::Optional(Some(x)) => out.push(*x),
                            Val::Optional(None) => {}
                            o => return no_overload("optional list element", &[&o]),
                        }
                    } else {
                        out.push(val);
                    }
                }
                Ok(Val::List(out))
            }
            Expr::Map(v) => {
                let mut m: Vec<(Val, Val)> = Vec::new();
                for (k, x, opt) in v {
                    let k = self.eval(k)?;
                    if !matches!(k, Val::Str(_) | Val::Int(_) | Val::Uint(_) | Val::Bool(_)) {
                        return err(format!("unsupported key type: {}", k.type_name()));
                    }
                    let val = self.eval(x)?;
                    let val = if *opt {
                        match val {
                            Val::Optional(Some(x)) => *x,
                            Val::Optional(None) => continue,
                            o => return no_overload("optional map entry", &[&o]),
                        }
                    } else {
                        val
                    };
                    if m.iter().any(|(x, _)| eq(x, &k)) {
                        return err(format!("Failed with repeated key: {}", show(&k)));
                    }
                    m.push((k, val));
                }
                Ok(Val::Map(m))
            }
            Expr::Bin(op, a, b) => self.bin(op, a, b),
            Expr::Call(recv, name, args) => self.call(recv.as_deref(), name, args),
        }
    }

    fn bin(&mut self, op: &str, a: &Expr, b: &Expr) -> Result<Val, String> {
        if op == "&&" || op == "||" {
            // CEL 的逻辑运算可交换：一边出错、另一边已经能决定结果时不算错（代价超限除外）
            let want = op == "||";
            let l = self.eval(a).and_then(|v| truthy(v, op));
            if self.exceeded {
                return err(COST_EXCEEDED);
            }
            if l == Ok(want) {
                return Ok(Val::Bool(want));
            }
            let r = self.eval(b).and_then(|v| truthy(v, op));
            if self.exceeded {
                return err(COST_EXCEEDED);
            }
            return match (l, r) {
                (_, Ok(x)) if x == want => Ok(Val::Bool(want)),
                (Ok(_), Ok(_)) => Ok(Val::Bool(!want)),
                (Err(e), _) | (_, Err(e)) => Err(e),
            };
        }
        let (l, r) = (self.eval(a)?, self.eval(b)?);
        binop(self, op, l, r)
    }
}

fn add_ts(t: i128, d: i128) -> Result<Val, String> {
    let r = t.checked_add(d).ok_or("timestamp overflow")?;
    if !(TS_MIN..=TS_MAX).contains(&r) {
        return err("timestamp overflow");
    }
    Ok(Val::Timestamp(r))
}

fn dur(d: i128) -> Result<Val, String> {
    if d.abs() > DUR_MAX {
        return err("duration overflow");
    }
    Ok(Val::Duration(d))
}

fn binop(env: &mut Env<'_>, op: &str, l: Val, r: Val) -> Result<Val, String> {
    use std::cmp::Ordering::*;
    let fname = |o: &str| format!("_{o}_");
    Ok(match op {
        "==" | "!=" => {
            if let (Val::Str(x), Val::Str(y)) = (&l, &r) {
                env.charge_len(x.len().min(y.len()))?;
            }
            Val::Bool(eq(&l, &r) == (op == "=="))
        }
        "<" => Val::Bool(cmp(&l, &r)? == Less),
        "<=" => Val::Bool(cmp(&l, &r)? != Greater),
        ">" => Val::Bool(cmp(&l, &r)? == Greater),
        ">=" => Val::Bool(cmp(&l, &r)? != Less),
        "in" => Val::Bool(match &r {
            Val::List(v) => {
                env.charge_len(v.len())?;
                v.iter().any(|x| eq(x, &l))
            }
            Val::Map(m) => m.iter().any(|(k, _)| eq(k, &l)),
            o => return no_overload("@in", &[&l, o]),
        }),
        "+" => match (l, r) {
            (Val::Int(x), Val::Int(y)) => Val::Int(x.checked_add(y).ok_or("integer overflow")?),
            (Val::Uint(x), Val::Uint(y)) => Val::Uint(x.checked_add(y).ok_or("integer overflow")?),
            (Val::Str(x), Val::Str(y)) => {
                env.charge_len(x.len() + y.len())?;
                Val::Str(x + &y)
            }
            (Val::Bytes(mut x), Val::Bytes(y)) => {
                x.extend(y);
                Val::Bytes(x)
            }
            (Val::List(mut x), Val::List(y)) => {
                env.charge_len(x.len() + y.len())?;
                x.extend(y);
                Val::List(x)
            }
            (Val::Timestamp(t), Val::Duration(d)) | (Val::Duration(d), Val::Timestamp(t)) => {
                add_ts(t, d)?
            }
            (Val::Duration(a), Val::Duration(b)) => dur(a + b)?,
            (x, y) => match (num(&x), num(&y)) {
                (Some(p), Some(q))
                    if matches!(x, Val::Double(_)) || matches!(y, Val::Double(_)) =>
                {
                    Val::Double(p + q)
                }
                _ => return no_overload(&fname("+"), &[&x, &y]),
            },
        },
        "-" => match (l, r) {
            (Val::Timestamp(a), Val::Timestamp(b)) => dur(a - b)?,
            (Val::Timestamp(t), Val::Duration(d)) => add_ts(t, -d)?,
            (Val::Duration(a), Val::Duration(b)) => dur(a - b)?,
            (l, r) => arith(op, l, r)?,
        },
        "*" | "/" | "%" => arith(op, l, r)?,
        o => return err(format!("unknown operator {o}")),
    })
}

fn arith(op: &str, l: Val, r: Val) -> Result<Val, String> {
    Ok(match (l, r) {
        (Val::Int(x), Val::Int(y)) => Val::Int(
            match op {
                "-" => x.checked_sub(y),
                "*" => x.checked_mul(y),
                "/" if y == 0 => return err("division by zero"),
                "/" => x.checked_div(y),
                _ if y == 0 => return err("modulus by zero"),
                _ => x.checked_rem(y),
            }
            .ok_or("integer overflow")?,
        ),
        (Val::Uint(x), Val::Uint(y)) => Val::Uint(match op {
            "-" => x.checked_sub(y).ok_or("unsigned integer overflow")?,
            "*" => x.checked_mul(y).ok_or("unsigned integer overflow")?,
            "/" => x.checked_div(y).ok_or("division by zero")?,
            _ => x.checked_rem(y).ok_or("modulus by zero")?,
        }),
        (x, y) if op != "%" && (matches!(x, Val::Double(_)) || matches!(y, Val::Double(_))) => {
            let (Some(p), Some(q)) = (num(&x), num(&y)) else {
                return no_overload(&format!("_{op}_"), &[&x, &y]);
            };
            Val::Double(match op {
                "-" => p - q,
                "*" => p * q,
                _ => p / q,
            })
        }
        (x, y) => return no_overload(&format!("_{op}_"), &[&x, &y]),
    })
}

/// 给错误消息用的值的写法
fn show(v: &Val) -> String {
    match v {
        Val::Str(s) => format!("{s:?}"),
        o => to_string(o).unwrap_or_else(|_| o.type_name().to_string()),
    }
}

/// 公开的求值入口：`vars` 是变量和值，返回结果和实际代价。
pub fn run(p: &Program, vars: Vec<(String, Val)>, opts: &Opts<'_>) -> Result<(Val, u64), String> {
    let mut env = Env {
        vars,
        cost: 0,
        limit: opts.cost_limit,
        exceeded: false,
        authz: opts.authz,
    };
    let r = env.eval(&p.expr);
    if env.exceeded {
        return err(COST_EXCEEDED);
    }
    r.map(|v| (v, env.cost))
}

/// 求值：规则必须得出 bool。`old` 是转换规则的 `oldSelf`。
pub fn eval(p: &Program, this: &Json, old: Option<&Json>) -> Result<bool, String> {
    let mut vars = vec![("self".to_string(), Val::from_json(this))];
    if let Some(o) = old {
        vars.push(("oldSelf".into(), Val::from_json(o)));
    }
    match run(p, vars, &Opts::default())?.0 {
        Val::Bool(b) => Ok(b),
        o => err(format!(
            "rule did not evaluate to a bool (got {})",
            o.type_name()
        )),
    }
}

// ------------------------------------------------------------------ 宏和函数

impl Env<'_> {
    fn call(&mut self, recv: Option<&Expr>, name: &str, args: &[Expr]) -> Result<Val, String> {
        if let Some(r) = recv {
            if is_macro(name, args.len(), true) {
                return self.comprehension(r, name, args);
            }
        }
        match name {
            "has" if recv.is_none() => {
                let [Expr::Field(a, f)] = args else {
                    return err("has() wants a field selection");
                };
                return match self.eval(a)? {
                    Val::Map(m) => Ok(Val::Bool(map_get(&m, &Val::Str(f.clone())).is_some())),
                    Val::Optional(None) => Ok(Val::Bool(false)),
                    Val::Optional(Some(x)) => match *x {
                        Val::Map(m) => Ok(Val::Bool(map_get(&m, &Val::Str(f.clone())).is_some())),
                        o => err(format!("has() is not defined on {}", o.type_name())),
                    },
                    o => err(format!("has() is not defined on {}", o.type_name())),
                };
            }
            "cel.bind" => {
                let [Expr::Ident(v), init, body] = args else {
                    return err("cel.bind() wants (variable, init, expression)");
                };
                let x = self.eval(init)?;
                self.vars.push((v.clone(), x));
                let r = self.eval(body);
                self.vars.pop();
                return r;
            }
            _ => {}
        }
        let mut av = Vec::new();
        if let Some(r) = recv {
            av.push(self.eval(r)?);
        }
        for a in args {
            av.push(self.eval(a)?);
        }
        self.function(name, recv.is_some(), av)
    }

    fn comprehension(&mut self, r: &Expr, name: &str, args: &[Expr]) -> Result<Val, String> {
        let range = self.eval(r)?;
        // optMap / optFlatMap：可选值上的宏
        if matches!(name, "optMap" | "optFlatMap") {
            let [Expr::Ident(var), body] = args else {
                return err(format!("{name}() wants (variable, expression)"));
            };
            return match range {
                Val::Optional(None) => Ok(Val::Optional(None)),
                Val::Optional(Some(x)) => {
                    self.vars.push((var.clone(), *x));
                    let r = self.eval(body);
                    self.vars.pop();
                    let r = r?;
                    if name == "optMap" {
                        Ok(Val::Optional(Some(Box::new(r))))
                    } else {
                        match r {
                            o @ Val::Optional(_) => Ok(o),
                            o => no_overload("optFlatMap", &[&o]),
                        }
                    }
                }
                o => no_overload(name, &[&o]),
            };
        }
        let nvars = macro_vars(name, args.len());
        let vars: Vec<String> = args[..nvars]
            .iter()
            .map(|a| match a {
                Expr::Ident(v) => v.clone(),
                _ => String::new(),
            })
            .collect();
        let body = &args[nvars..];
        // (第一个变量, 第二个变量) 的序列：列表是 (下标, 元素)，映射是 (键, 值)；一个变量时只用前一个……
        let is_list = matches!(range, Val::List(_));
        let items: Vec<(Val, Val)> = match range {
            Val::List(l) => l
                .into_iter()
                .enumerate()
                .map(|(i, v)| (Val::Int(i as i64), v))
                .collect(),
            Val::Map(m) => m,
            o => return err(format!("{name}() is not defined on {}", o.type_name())),
        };
        let mut out = Vec::new();
        let mut out_map: Vec<(Val, Val)> = Vec::new();
        let mut count = 0;
        let mut first_err = None;
        for (k, v) in items {
            self.charge(1)?;
            // 一个变量：列表绑定元素，映射绑定键
            let elem = if nvars == 1 {
                if is_list {
                    v.clone()
                } else {
                    k.clone()
                }
            } else {
                Val::Null
            };
            if nvars == 1 {
                self.vars.push((vars[0].clone(), elem.clone()));
            } else {
                self.vars.push((vars[0].clone(), k.clone()));
                self.vars.push((vars[1].clone(), v.clone()));
            }
            let res = (|| -> Result<Option<Val>, String> {
                match name {
                    "map" if body.len() == 2 => {
                        if truthy(self.eval(&body[0])?, "map")? {
                            Ok(Some(self.eval(&body[1])?))
                        } else {
                            Ok(None)
                        }
                    }
                    "transformList" | "transformMap" if body.len() == 2 => {
                        if truthy(self.eval(&body[0])?, name)? {
                            Ok(Some(self.eval(&body[1])?))
                        } else {
                            Ok(None)
                        }
                    }
                    _ => Ok(Some(self.eval(&body[0])?)),
                }
            })();
            self.vars.truncate(self.vars.len() - nvars);
            if self.exceeded {
                return err(COST_EXCEEDED);
            }
            match name {
                "map" | "transformList" => {
                    if let Some(x) = res? {
                        out.push(x);
                    }
                }
                "transformMap" => {
                    if let Some(x) = res? {
                        out_map.push((k, x));
                    }
                }
                "filter" => {
                    if truthy(res?.unwrap_or(Val::Bool(false)), "filter")? {
                        out.push(elem);
                    }
                }
                _ => match res.and_then(|v| truthy(v.unwrap_or(Val::Null), name)) {
                    Ok(true) => {
                        count += 1;
                        if name == "exists" {
                            return Ok(Val::Bool(true));
                        }
                    }
                    Ok(false) => {
                        if name == "all" {
                            return Ok(Val::Bool(false));
                        }
                    }
                    Err(e) => {
                        first_err.get_or_insert(e);
                    }
                },
            }
        }
        match name {
            "map" | "filter" | "transformList" => Ok(Val::List(out)),
            "transformMap" => Ok(Val::Map(out_map)),
            _ => match first_err {
                Some(e) => Err(e),
                None => Ok(Val::Bool(match name {
                    "all" => true,
                    "exists" => false,
                    _ => count == 1,
                })),
            },
        }
    }

    fn function(&mut self, name: &str, method: bool, av: Vec<Val>) -> Result<Val, String> {
        // 代价：字符串和列表参数按长度另加
        let len: usize = av
            .iter()
            .map(|v| match v {
                Val::Str(s) => s.len(),
                Val::Bytes(b) => b.len(),
                Val::List(l) => l.len(),
                Val::Map(m) => m.len(),
                _ => 0,
            })
            .sum();
        if !matches!(
            name,
            "size" | "type" | "dyn" | "hasValue" | "value" | "orValue"
        ) {
            self.charge_len(len)?;
        }
        if name == "matches" || name == "find" || name == "findAll" {
            // 正则：字符串长度 × 模式长度的四分之一（cel-go 的估计）
            if let (Some(Val::Str(a)), Some(Val::Str(b))) = (av.first(), av.get(1)) {
                self.charge(((a.len() as u64) * (b.len() as u64)) / 4)?;
            }
        }
        if name == "check" {
            if let Some(Val::Authz(_)) = av.first() {
                // 授权检查在 Kubernetes 里记 350,000
                self.charge(350_000)?;
                let verb = match av.get(1) {
                    Some(Val::Str(v)) => v.clone(),
                    _ => return err("check() wants a verb"),
                };
                let Val::Authz(a) = &av[0] else {
                    unreachable!()
                };
                let Some(f) = self.authz else {
                    return err("authorizer is not available in this context");
                };
                return a.check(&verb, f);
            }
        }
        call_fn(name, method, av)
    }
}

fn want_str<'a>(name: &str, v: Option<&'a Val>) -> Result<&'a str, String> {
    match v {
        Some(Val::Str(s)) => Ok(s),
        Some(o) => no_overload(name, &[o]),
        None => err(format!("{name}() is missing an argument")),
    }
}

fn want_int(name: &str, v: Option<&Val>) -> Result<i64, String> {
    match v {
        Some(Val::Int(i)) => Ok(*i),
        Some(Val::Uint(u)) => i64::try_from(*u).map_err(|_| "integer overflow".into()),
        Some(o) => no_overload(name, &[o]),
        None => err(format!("{name}() is missing an argument")),
    }
}

fn chars_of(s: &str) -> Vec<char> {
    s.chars().collect()
}

/// 不需要求值环境的函数
fn call_fn(name: &str, method: bool, av: Vec<Val>) -> Result<Val, String> {
    let refs: Vec<&Val> = av.iter().collect();
    let s = |i: usize| want_str(name, av.get(i));
    let n = av.len();
    let first = av.first();
    // 先按接收者的类型分
    match (name, first) {
        // ---- 可选值
        ("hasValue", Some(Val::Optional(o))) if n == 1 => return Ok(Val::Bool(o.is_some())),
        ("value", Some(Val::Optional(o))) if n == 1 => {
            return o
                .as_deref()
                .cloned()
                .ok_or_else(|| "optional.none() dereference".into())
        }
        ("orValue", Some(Val::Optional(o))) if n == 2 => {
            return Ok(o.as_deref().cloned().unwrap_or_else(|| av[1].clone()))
        }
        ("or", Some(Val::Optional(o))) if n == 2 => {
            return match (o, &av[1]) {
                (Some(_), _) => Ok(av[0].clone()),
                (None, x @ Val::Optional(_)) => Ok(x.clone()),
                (None, x) => no_overload("or", &[&av[0], x]),
            }
        }
        // ---- quantity
        (_, Some(Val::Quantity(q))) if method => return q.method(name, &av[1..]),
        // ---- url
        (_, Some(Val::Url(u))) if method => return u.method(name, n),
        // ---- ip / cidr
        (_, Some(Val::Ip(ip))) if method && name != "string" => return ip_method(*ip, name, n),
        (_, Some(Val::Cidr(a, p))) if method => return cidr_method(*a, *p, name, &av[1..]),
        // ---- authorizer
        (_, Some(Val::Authz(a))) if method => return a.method(name, &av[1..]),
        // ---- timestamp / duration
        (_, Some(Val::Timestamp(t))) if method && name.starts_with("get") => {
            let tz = match av.get(1) {
                Some(Val::Str(z)) => Some(z.as_str()),
                Some(o) => return no_overload(name, &[&av[0], o]),
                None => None,
            };
            return ts_part(*t, name, tz);
        }
        (_, Some(Val::Duration(d))) if method && name.starts_with("get") && n == 1 => {
            return Ok(Val::Int(match name {
                "getHours" => (*d / (3600 * NS)) as i64,
                "getMinutes" => (*d / (60 * NS)) as i64,
                "getSeconds" => (*d / NS) as i64,
                "getMilliseconds" => (*d / 1_000_000) as i64,
                _ => return no_overload(name, &refs),
            }))
        }
        _ => {}
    }
    Ok(match (name, n) {
        // ---- 标准库
        ("size", 1) => Val::Int(size(&av[0])?),
        ("dyn", 1) => av[0].clone(),
        ("type", 1) => Val::Type(av[0].type_name().into()),
        ("startsWith", 2) => Val::Bool(s(0)?.starts_with(s(1)?)),
        ("endsWith", 2) => Val::Bool(s(0)?.ends_with(s(1)?)),
        ("contains", 2) => Val::Bool(s(0)?.contains(s(1)?)),
        ("matches", 2) => Val::Bool(crate::regex::Regex::new(s(1)?)?.is_match(s(0)?)?),
        ("int", 1) => match &av[0] {
            Val::Int(i) => Val::Int(*i),
            Val::Uint(u) => Val::Int(i64::try_from(*u).map_err(|_| "integer overflow")?),
            Val::Double(d) if d.is_finite() && d.abs() < 9.223_372_036_854_775e18 => {
                Val::Int(d.trunc() as i64)
            }
            Val::Double(_) => return err("integer overflow"),
            Val::Str(x) => Val::Int(
                x.parse()
                    .map_err(|_| format!("cannot convert {x:?} to int"))?,
            ),
            Val::Timestamp(t) => Val::Int(t.div_euclid(NS) as i64),
            Val::Duration(d) => Val::Int(*d as i64),
            o => return no_overload("int", &[o]),
        },
        ("uint", 1) => match &av[0] {
            Val::Int(i) => Val::Uint(u64::try_from(*i).map_err(|_| "unsigned integer overflow")?),
            Val::Uint(u) => Val::Uint(*u),
            Val::Double(d) if d.is_finite() && *d >= 0.0 && *d < 1.844_674_407_370_955e19 => {
                Val::Uint(d.trunc() as u64)
            }
            Val::Double(_) => return err("unsigned integer overflow"),
            Val::Str(x) => Val::Uint(
                x.parse()
                    .map_err(|_| format!("cannot convert {x:?} to uint"))?,
            ),
            o => return no_overload("uint", &[o]),
        },
        ("double", 1) => match &av[0] {
            Val::Str(x) => Val::Double(
                x.parse()
                    .map_err(|_| format!("cannot convert {x:?} to double"))?,
            ),
            v => Val::Double(num(v).ok_or_else(|| {
                format!(
                    "found no matching overload for 'double' applied to '({})'",
                    v.type_name()
                )
            })?),
        },
        ("string", 1) => Val::Str(to_string(&av[0])?),
        ("bool", 1) => match &av[0] {
            Val::Bool(b) => Val::Bool(*b),
            Val::Str(x) => match x.as_str() {
                "true" | "TRUE" | "True" | "t" | "1" => Val::Bool(true),
                "false" | "FALSE" | "False" | "f" | "0" => Val::Bool(false),
                _ => return err(format!("cannot convert {x:?} to bool")),
            },
            o => return no_overload("bool", &[o]),
        },
        ("bytes", 1) => match &av[0] {
            Val::Str(x) => Val::Bytes(x.as_bytes().to_vec()),
            Val::Bytes(b) => Val::Bytes(b.clone()),
            o => return no_overload("bytes", &[o]),
        },
        ("timestamp", 1) => match &av[0] {
            Val::Str(x) => Val::Timestamp(parse_timestamp(x)?),
            Val::Int(i) => add_ts(0, *i as i128 * NS)?,
            Val::Timestamp(t) => Val::Timestamp(*t),
            o => return no_overload("timestamp", &[o]),
        },
        ("duration", 1) => match &av[0] {
            Val::Str(x) => Val::Duration(parse_duration(x)?),
            Val::Duration(d) => Val::Duration(*d),
            o => return no_overload("duration", &[o]),
        },
        // ---- strings 扩展
        ("charAt", 2) => {
            let c = chars_of(s(0)?);
            let i = want_int(name, av.get(1))?;
            if i < 0 || i as usize > c.len() {
                return err(format!("index out of range: {i}"));
            }
            Val::Str(c.get(i as usize).map(|x| x.to_string()).unwrap_or_default())
        }
        ("indexOf" | "lastIndexOf", 2 | 3) if matches!(av[0], Val::Str(_)) => {
            let hay = chars_of(s(0)?);
            let needle = chars_of(s(1)?);
            let last = name == "lastIndexOf";
            let off = match av.get(2) {
                Some(x) => want_int(name, Some(x))?,
                None if last => hay.len() as i64,
                None => 0,
            };
            if off < 0 || off as usize > hay.len() {
                return err(format!("index out of range: {off}"));
            }
            let off = off as usize;
            let at = |i: usize| hay.get(i..i + needle.len()) == Some(&needle[..]);
            let r = if last {
                (0..=off.min(hay.len().saturating_sub(needle.len())))
                    .rev()
                    .find(|&i| at(i))
            } else {
                (off..=hay.len()).find(|&i| at(i))
            };
            Val::Int(r.map(|i| i as i64).unwrap_or(-1))
        }
        ("lowerAscii", 1) => Val::Str(s(0)?.to_ascii_lowercase()),
        ("upperAscii", 1) => Val::Str(s(0)?.to_ascii_uppercase()),
        ("trim", 1) => Val::Str(s(0)?.trim().to_string()),
        ("replace", 3 | 4) => {
            let (h, from, to) = (s(0)?, s(1)?, s(2)?);
            let limit = match av.get(3) {
                Some(x) => want_int(name, Some(x))?,
                None => -1,
            };
            if limit < 0 {
                Val::Str(h.replace(from, to))
            } else {
                Val::Str(h.replacen(from, to, limit as usize))
            }
        }
        ("split", 2 | 3) => {
            let (h, sep) = (s(0)?, s(1)?);
            let limit = match av.get(2) {
                Some(x) => want_int(name, Some(x))?,
                None => -1,
            };
            let parts: Vec<Val> = if limit == 0 {
                vec![]
            } else if sep.is_empty() {
                let c = chars_of(h);
                let lim = if limit < 0 { c.len() } else { limit as usize };
                let mut v: Vec<String> = c.iter().map(|x| x.to_string()).collect();
                if lim < v.len() && lim > 0 {
                    let tail: String = v[lim - 1..].concat();
                    v.truncate(lim - 1);
                    v.push(tail);
                }
                v.into_iter().map(Val::Str).collect()
            } else if limit < 0 {
                h.split(sep).map(|x| Val::Str(x.into())).collect()
            } else {
                h.splitn(limit as usize, sep)
                    .map(|x| Val::Str(x.into()))
                    .collect()
            };
            Val::List(parts)
        }
        ("substring", 2 | 3) => {
            let c = chars_of(s(0)?);
            let a = want_int(name, av.get(1))?;
            let b = match av.get(2) {
                Some(x) => want_int(name, Some(x))?,
                None => c.len() as i64,
            };
            if a < 0 || b < a || b as usize > c.len() {
                return err(format!(
                    "index out of range: {}",
                    if a < 0 || a as usize > c.len() { a } else { b }
                ));
            }
            Val::Str(c[a as usize..b as usize].iter().collect())
        }
        ("reverse", 1) if matches!(av[0], Val::Str(_)) => Val::Str(s(0)?.chars().rev().collect()),
        ("join", 1 | 2) => {
            let Val::List(l) = &av[0] else {
                return no_overload(name, &refs);
            };
            let sep = match av.get(1) {
                Some(x) => want_str(name, Some(x))?,
                None => "",
            };
            let mut parts = Vec::new();
            for x in l {
                match x {
                    Val::Str(p) => parts.push(p.as_str()),
                    o => return no_overload("join", &[o]),
                }
            }
            Val::Str(parts.join(sep))
        }
        ("strings.quote", 1) => Val::Str(quote(s(0)?)),
        ("format", 2) => {
            let Val::List(a) = &av[1] else {
                return no_overload(name, &refs);
            };
            Val::Str(format_str(s(0)?, a)?)
        }
        // ---- regex
        ("find", 2) => {
            let h = s(0)?;
            let re = crate::regex::Regex::new(s(1)?)?;
            let c = chars_of(h);
            Val::Str(match re.find_from(h, 0)? {
                Some((a, b)) => c[a..b.min(c.len())].iter().collect(),
                None => String::new(),
            })
        }
        ("findAll", 2 | 3) => {
            let h = s(0)?;
            let re = crate::regex::Regex::new(s(1)?)?;
            let limit = match av.get(2) {
                Some(x) => want_int(name, Some(x))?,
                None => -1,
            };
            let c = chars_of(h);
            let mut out = Vec::new();
            let mut at = 0;
            while at <= c.len() && (limit < 0 || (out.len() as i64) < limit) {
                let Some((a, b)) = re.find_from(h, at)? else {
                    break;
                };
                out.push(Val::Str(c[a..b.min(c.len())].iter().collect()));
                at = if b > a { b } else { b + 1 };
            }
            Val::List(out)
        }
        // ---- lists
        ("isSorted", 1) => match &av[0] {
            Val::List(l) => Val::Bool(
                l.windows(2)
                    .map(|w| cmp(&w[0], &w[1]))
                    .collect::<Result<Vec<_>, _>>()?
                    .iter()
                    .all(|o| *o != std::cmp::Ordering::Greater),
            ),
            o => return no_overload(name, &[o]),
        },
        ("sum", 1) => match &av[0] {
            Val::List(l) => {
                let mut acc: Option<Val> = None;
                for x in l {
                    acc = Some(match acc {
                        None => x.clone(),
                        Some(a) => binop_pure("+", a, x.clone())?,
                    });
                }
                acc.unwrap_or(Val::Int(0))
            }
            o => return no_overload(name, &[o]),
        },
        ("min" | "max", 1) if method => match &av[0] {
            Val::List(l) if !l.is_empty() => extreme(name == "min", l)?,
            Val::List(_) => return err(format!("{name}() wants a non-empty list")),
            o => return no_overload(name, &[o]),
        },
        ("indexOf" | "lastIndexOf", 2) => match &av[0] {
            Val::List(l) => {
                let it = l.iter().enumerate();
                let r = if name == "indexOf" {
                    it.clone().find(|(_, x)| eq(x, &av[1]))
                } else {
                    it.rev().find(|(_, x)| eq(x, &av[1]))
                };
                Val::Int(r.map(|(i, _)| i as i64).unwrap_or(-1))
            }
            o => return no_overload(name, &[o]),
        },
        ("slice", 3) => match &av[0] {
            Val::List(l) => {
                let (a, b) = (want_int(name, av.get(1))?, want_int(name, av.get(2))?);
                if a < 0 || b < a || b as usize > l.len() {
                    return err(format!(
                        "cannot slice({a}, {b}), list is length {}",
                        l.len()
                    ));
                }
                Val::List(l[a as usize..b as usize].to_vec())
            }
            o => return no_overload(name, &[o]),
        },
        ("flatten", 1 | 2) => match &av[0] {
            Val::List(l) => {
                let depth = match av.get(1) {
                    Some(x) => want_int(name, Some(x))?,
                    None => 1,
                };
                if depth < 0 {
                    return err("level must be non-negative");
                }
                Val::List(flatten(l, depth))
            }
            o => return no_overload(name, &[o]),
        },
        ("distinct", 1) => match &av[0] {
            Val::List(l) => {
                let mut out: Vec<Val> = Vec::new();
                for x in l {
                    if !out.iter().any(|y| eq(x, y)) {
                        out.push(x.clone());
                    }
                }
                Val::List(out)
            }
            o => return no_overload(name, &[o]),
        },
        ("reverse", 1) => match &av[0] {
            Val::List(l) => Val::List(l.iter().rev().cloned().collect()),
            o => return no_overload(name, &[o]),
        },
        ("sort", 1) => match &av[0] {
            Val::List(l) => {
                let mut v = l.clone();
                let mut bad = None;
                v.sort_by(|a, b| {
                    cmp(a, b).unwrap_or_else(|e| {
                        bad.get_or_insert(e);
                        std::cmp::Ordering::Equal
                    })
                });
                if let Some(e) = bad {
                    return Err(e);
                }
                Val::List(v)
            }
            o => return no_overload(name, &[o]),
        },
        ("first" | "last", 1) => match &av[0] {
            Val::List(l) => Val::Optional(
                if name == "first" { l.first() } else { l.last() }
                    .cloned()
                    .map(Box::new),
            ),
            o => return no_overload(name, &[o]),
        },
        ("lists.range", 1) => {
            let n = want_int(name, av.first())?;
            if n > 1_000_000 {
                return err(COST_EXCEEDED);
            }
            Val::List((0..n.max(0)).map(Val::Int).collect())
        }
        // ---- sets
        ("sets.contains" | "sets.equivalent" | "sets.intersects", 2) => {
            let (Val::List(a), Val::List(b)) = (&av[0], &av[1]) else {
                return no_overload(name, &refs);
            };
            let has = |l: &[Val], x: &Val| l.iter().any(|y| eq(x, y));
            Val::Bool(match name {
                "sets.contains" => b.iter().all(|x| has(a, x)),
                "sets.equivalent" => b.iter().all(|x| has(a, x)) && a.iter().all(|x| has(b, x)),
                _ => b.iter().any(|x| has(a, x)),
            })
        }
        // ---- math
        ("math.greatest" | "math.least", _) if n >= 1 => {
            let items: Vec<Val> = match (&av[0], n) {
                (Val::List(l), 1) => l.clone(),
                _ => av.clone(),
            };
            if items.is_empty() {
                return err(format!("{name}() wants at least one argument"));
            }
            for x in &items {
                if num(x).is_none() {
                    return no_overload(name, &[x]);
                }
            }
            extreme(name == "math.least", &items)?
        }
        ("math.ceil" | "math.floor" | "math.round" | "math.trunc", 1) => match &av[0] {
            Val::Double(d) => Val::Double(match name {
                "math.ceil" => d.ceil(),
                "math.floor" => d.floor(),
                "math.round" => d.round(),
                _ => d.trunc(),
            }),
            o => return no_overload(name, &[o]),
        },
        ("math.abs", 1) => match &av[0] {
            Val::Int(i) => Val::Int(i.checked_abs().ok_or("integer overflow")?),
            Val::Uint(u) => Val::Uint(*u),
            Val::Double(d) => Val::Double(d.abs()),
            o => return no_overload(name, &[o]),
        },
        ("math.sign", 1) => match &av[0] {
            Val::Int(i) => Val::Int(i.signum()),
            Val::Uint(u) => Val::Uint((*u > 0) as u64),
            Val::Double(d) => Val::Double(if *d == 0.0 || d.is_nan() {
                *d
            } else {
                d.signum()
            }),
            o => return no_overload(name, &[o]),
        },
        ("math.isNaN" | "math.isInf" | "math.isFinite", 1) => match &av[0] {
            Val::Double(d) => Val::Bool(match name {
                "math.isNaN" => d.is_nan(),
                "math.isInf" => d.is_infinite(),
                _ => d.is_finite(),
            }),
            o => return no_overload(name, &[o]),
        },
        // ---- optional
        ("optional.of", 1) => Val::Optional(Some(Box::new(av[0].clone()))),
        ("optional.none", 0) => Val::Optional(None),
        ("optional.ofNonZeroValue", 1) => {
            if av[0].is_zero() {
                Val::Optional(None)
            } else {
                Val::Optional(Some(Box::new(av[0].clone())))
            }
        }
        // ---- url
        ("url", 1) => Val::Url(Box::new(Url::parse(s(0)?)?)),
        ("isURL", 1) => Val::Bool(Url::parse(s(0)?).is_ok()),
        // ---- ip / cidr
        ("ip", 1) => Val::Ip(parse_ip(s(0)?)?),
        ("isIP", 1) => Val::Bool(parse_ip(s(0)?).is_ok()),
        ("cidr", 1) => {
            let (a, p) = parse_cidr(s(0)?)?;
            Val::Cidr(a, p)
        }
        ("isCIDR", 1) => Val::Bool(parse_cidr(s(0)?).is_ok()),
        ("ip.isCanonical", 1) => {
            let a = parse_ip(s(0)?)?;
            Val::Bool(a.to_string() == s(0)?)
        }
        // ---- quantity
        ("quantity", 1) => Val::Quantity(Quantity::parse(s(0)?)?),
        ("isQuantity", 1) => Val::Bool(Quantity::parse(s(0)?).is_ok()),
        _ => {
            return err(format!(
                "found no matching overload for '{name}' applied to '({})'",
                refs.iter()
                    .map(|v| v.type_name())
                    .collect::<Vec<_>>()
                    .join(", ")
            ))
        }
    })
}

fn binop_pure(op: &str, a: Val, b: Val) -> Result<Val, String> {
    let mut env = Env {
        vars: vec![],
        cost: 0,
        limit: u64::MAX,
        exceeded: false,
        authz: None,
    };
    binop(&mut env, op, a, b)
}

fn extreme(min: bool, l: &[Val]) -> Result<Val, String> {
    let mut best = l[0].clone();
    for x in &l[1..] {
        let o = cmp(x, &best)?;
        if (min && o == std::cmp::Ordering::Less) || (!min && o == std::cmp::Ordering::Greater) {
            best = x.clone();
        }
    }
    Ok(best)
}

fn flatten(l: &[Val], depth: i64) -> Vec<Val> {
    let mut out = Vec::new();
    for x in l {
        match x {
            Val::List(inner) if depth > 0 => out.extend(flatten(inner, depth - 1)),
            o => out.push(o.clone()),
        }
    }
    out
}

fn quote(s: &str) -> String {
    let mut o = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\t' => o.push_str("\\t"),
            '\r' => o.push_str("\\r"),
            '\x07' => o.push_str("\\a"),
            '\x08' => o.push_str("\\b"),
            '\x0c' => o.push_str("\\f"),
            '\x0b' => o.push_str("\\v"),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

/// 值的字符串写法（`string(x)`、`%s`）
pub fn to_string(v: &Val) -> Result<String, String> {
    Ok(match v {
        Val::Str(x) => x.clone(),
        Val::Int(i) => i.to_string(),
        Val::Uint(u) => u.to_string(),
        Val::Double(d) => fmt_double(*d),
        Val::Bool(b) => b.to_string(),
        Val::Null => "null".into(),
        Val::Bytes(b) => String::from_utf8(b.clone()).map_err(|_| "invalid UTF-8 in bytes")?,
        Val::Timestamp(t) => fmt_timestamp(*t),
        Val::Duration(d) => fmt_duration(*d),
        Val::Quantity(q) => q.to_string(),
        Val::Url(u) => u.raw.clone(),
        Val::Ip(a) => a.to_string(),
        Val::Cidr(a, p) => format!("{a}/{p}"),
        Val::Type(t) => t.clone(),
        Val::List(l) => {
            let parts: Result<Vec<String>, String> = l.iter().map(fmt_inner).collect();
            format!("[{}]", parts?.join(", "))
        }
        Val::Map(m) => {
            let mut parts = Vec::new();
            for (k, x) in m {
                parts.push(format!("{}: {}", fmt_inner(k)?, fmt_inner(x)?));
            }
            format!("{{{}}}", parts.join(", "))
        }
        Val::Optional(Some(x)) => format!("optional.of({})", fmt_inner(x)?),
        Val::Optional(None) => "optional.none()".into(),
        Val::Authz(_) => return no_overload("string", &[v]),
    })
}

fn fmt_inner(v: &Val) -> Result<String, String> {
    match v {
        Val::Str(s) => Ok(quote(s)),
        o => to_string(o),
    }
}

fn fmt_double(d: f64) -> String {
    if d.is_nan() {
        "NaN".into()
    } else if d.is_infinite() {
        if d > 0.0 { "+Inf" } else { "-Inf" }.into()
    } else if d != 0.0 && (d.abs() >= 1e21 || d.abs() < 1e-4) {
        // Go 的 %g：指数写法
        let s = format!("{d:e}");
        match s.split_once('e') {
            Some((m, e)) => {
                let ev: i32 = e.parse().unwrap_or(0);
                format!("{m}e{}{:02}", if ev < 0 { '-' } else { '+' }, ev.abs())
            }
            None => s,
        }
    } else {
        format!("{d}")
    }
}

/// strings 扩展的 `format`：`%s %d %f %.Nf %e %b %o %x %X %%`
fn format_str(f: &str, args: &[Val]) -> Result<String, String> {
    let c: Vec<char> = f.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    let mut ai = 0;
    while i < c.len() {
        if c[i] != '%' {
            out.push(c[i]);
            i += 1;
            continue;
        }
        i += 1;
        if c.get(i) == Some(&'%') {
            out.push('%');
            i += 1;
            continue;
        }
        let mut prec: Option<usize> = None;
        if c.get(i) == Some(&'.') {
            i += 1;
            let st = i;
            while i < c.len() && c[i].is_ascii_digit() {
                i += 1;
            }
            prec = Some(c[st..i].iter().collect::<String>().parse().unwrap_or(0));
        }
        let Some(&verb) = c.get(i) else {
            return err("format: unterminated formatting clause");
        };
        i += 1;
        let Some(a) = args.get(ai) else {
            return err(format!(
                "index {ai} out of range: format string has more clauses than arguments"
            ));
        };
        ai += 1;
        let as_f = |a: &Val| -> Result<f64, String> {
            num(a).ok_or_else(|| format!("format: %{verb} wants a number, got {}", a.type_name()))
        };
        match verb {
            's' => out.push_str(&to_string(a)?),
            'd' => match a {
                Val::Int(_) | Val::Uint(_) => out.push_str(&to_string(a)?),
                Val::Double(d) if d.is_nan() || d.is_infinite() => out.push_str(&fmt_double(*d)),
                o => {
                    return err(format!(
                        "format: %d wants an integer, got {}",
                        o.type_name()
                    ))
                }
            },
            'f' => {
                let d = as_f(a)?;
                out.push_str(&format!("{:.*}", prec.unwrap_or(6), d));
            }
            'e' => {
                let d = as_f(a)?;
                let s = format!("{:.*e}", prec.unwrap_or(6), d);
                let (m, e) = s.split_once('e').unwrap_or((&s, "0"));
                let ev: i32 = e.parse().unwrap_or(0);
                out.push_str(&format!(
                    "{m}e{}{:02}",
                    if ev < 0 { '-' } else { '+' },
                    ev.abs()
                ));
            }
            'b' | 'o' | 'x' | 'X' => match a {
                Val::Int(v) => out.push_str(&radix(*v as i128, verb)),
                Val::Uint(v) => out.push_str(&radix(*v as i128, verb)),
                Val::Str(s) if matches!(verb, 'x' | 'X') => {
                    out.push_str(&hex(s.as_bytes(), verb == 'X'))
                }
                Val::Bytes(b) if matches!(verb, 'x' | 'X') => out.push_str(&hex(b, verb == 'X')),
                Val::Bool(b) if verb == 'b' => out.push_str(&b.to_string()),
                o => {
                    return err(format!(
                        "format: %{verb} is not supported for {}",
                        o.type_name()
                    ))
                }
            },
            o => {
                return err(format!(
                    "could not parse formatting clause: unrecognized formatting clause \"{o}\""
                ))
            }
        }
    }
    Ok(out)
}

fn radix(v: i128, verb: char) -> String {
    let neg = v < 0;
    let u = v.unsigned_abs();
    let s = match verb {
        'b' => format!("{u:b}"),
        'o' => format!("{u:o}"),
        'x' => format!("{u:x}"),
        _ => format!("{u:X}"),
    };
    if neg {
        format!("-{s}")
    } else {
        s
    }
}

fn hex(b: &[u8], upper: bool) -> String {
    b.iter()
        .map(|x| {
            if upper {
                format!("{x:02X}")
            } else {
                format!("{x:02x}")
            }
        })
        .collect()
}

// ------------------------------------------------------------------ timestamp / duration

/// 公历日期到 Unix 纪元起的天数（Howard Hinnant 的算法，支持 1 年以前）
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
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// RFC 3339：`2023-01-02T03:04:05.123Z`、`…+09:00`
pub fn parse_timestamp(s: &str) -> Result<i128, String> {
    let bad = || format!("invalid timestamp {s:?}");
    let b = s.as_bytes();
    if b.len() < 20 {
        return Err(bad());
    }
    let dig = |r: std::ops::Range<usize>| -> Result<i64, String> {
        let t = s.get(r).ok_or_else(bad)?;
        if !t.bytes().all(|c| c.is_ascii_digit()) {
            return Err(bad());
        }
        t.parse().map_err(|_| bad())
    };
    if b[4] != b'-'
        || b[7] != b'-'
        || !matches!(b[10], b'T' | b't')
        || b[13] != b':'
        || b[16] != b':'
    {
        return Err(bad());
    }
    let (y, mo, d, h, mi, se) = (
        dig(0..4)?,
        dig(5..7)?,
        dig(8..10)?,
        dig(11..13)?,
        dig(14..16)?,
        dig(17..19)?,
    );
    let mut i = 19;
    let mut nanos: i128 = 0;
    if b.get(i) == Some(&b'.') {
        i += 1;
        let st = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        let frac = &s[st..i];
        if frac.is_empty() || frac.len() > 9 {
            return Err(bad());
        }
        nanos = format!("{frac:0<9}").parse().map_err(|_| bad())?;
    }
    let off: i64 = match &s[i..] {
        "Z" | "z" => 0,
        z if z.len() == 6 && matches!(z.as_bytes()[0], b'+' | b'-') && z.as_bytes()[3] == b':' => {
            let hh = dig(i + 1..i + 3)?;
            let mm = dig(i + 4..i + 6)?;
            if hh > 23 || mm > 59 {
                return Err(bad());
            }
            let o = hh * 3600 + mm * 60;
            if z.starts_with('-') {
                -o
            } else {
                o
            }
        }
        _ => return Err(bad()),
    };
    let mdays = [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let maxd = if mo == 2 && leap {
        29
    } else {
        *mdays.get((mo - 1).max(0) as usize).unwrap_or(&31)
    };
    if !(1..=12).contains(&mo) || d < 1 || d > maxd || h > 23 || mi > 59 || se > 60 {
        return Err(bad());
    }
    let secs = days_from_civil(y, mo, d) * 86_400 + h * 3600 + mi * 60 + se - off;
    let t = secs as i128 * NS + nanos;
    if !(TS_MIN..=TS_MAX).contains(&t) {
        return Err(bad());
    }
    Ok(t)
}

pub fn fmt_timestamp(t: i128) -> String {
    let secs = t.div_euclid(NS) as i64;
    let nanos = t.rem_euclid(NS);
    let (y, m, d) = civil_from_days(secs.div_euclid(86_400));
    let r = secs.rem_euclid(86_400);
    let mut s = format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}",
        r / 3600,
        r / 60 % 60,
        r % 60
    );
    if nanos != 0 {
        let f = format!("{nanos:09}");
        s.push('.');
        s.push_str(f.trim_end_matches('0'));
    }
    s.push('Z');
    s
}

/// Go 的 time.ParseDuration：`1h30m`、`300ms`、`1.5s`、`-2m`、`0`
pub fn parse_duration(s: &str) -> Result<i128, String> {
    let bad = || format!("invalid duration {s:?}");
    let (neg, body) = match s.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, s.strip_prefix('+').unwrap_or(s)),
    };
    if body == "0" {
        return Ok(0);
    }
    if body.is_empty() {
        return Err(bad());
    }
    let c: Vec<char> = body.chars().collect();
    let mut i = 0;
    let mut total: f64 = 0.0;
    let mut exact: i128 = 0;
    while i < c.len() {
        let st = i;
        while i < c.len() && (c[i].is_ascii_digit() || c[i] == '.') {
            i += 1;
        }
        let numtxt: String = c[st..i].iter().collect();
        if numtxt.is_empty() || numtxt == "." {
            return Err(bad());
        }
        let ust = i;
        while i < c.len() && !(c[i].is_ascii_digit() || c[i] == '.') {
            i += 1;
        }
        let unit: String = c[ust..i].iter().collect();
        let mult: i128 = match unit.as_str() {
            "ns" => 1,
            "us" | "µs" | "μs" => 1_000,
            "ms" => 1_000_000,
            "s" => NS,
            "m" => 60 * NS,
            "h" => 3600 * NS,
            _ => return Err(bad()),
        };
        if numtxt.contains('.') {
            let v: f64 = numtxt.parse().map_err(|_| bad())?;
            total += v * mult as f64;
        } else {
            let v: i128 = numtxt.parse().map_err(|_| bad())?;
            exact = exact
                .checked_add(v.checked_mul(mult).ok_or_else(bad)?)
                .ok_or_else(bad)?;
        }
    }
    let r = exact + total.round() as i128;
    if r > DUR_MAX {
        return Err(bad());
    }
    Ok(if neg { -r } else { r })
}

/// cel-go 的写法：秒数加 `s`（`5400s`、`1.5s`）
pub fn fmt_duration(d: i128) -> String {
    let neg = d < 0;
    let a = d.unsigned_abs();
    let secs = a / NS as u128;
    let frac = a % NS as u128;
    let mut s = String::new();
    if neg {
        s.push('-');
    }
    s.push_str(&secs.to_string());
    if frac != 0 {
        let f = format!("{frac:09}");
        s.push('.');
        s.push_str(f.trim_end_matches('0'));
    }
    s.push('s');
    s
}

/// 时区参数：IANA 名字（`Asia/Tokyo`）、`UTC`，或者固定偏移 `+09:00` / `-0800`
fn tz_offset(tz: &str, secs: i64) -> Result<i64, String> {
    let t = tz.trim();
    let fixed = t.strip_prefix(['+', '-']).unwrap_or(t);
    if !fixed.is_empty() && fixed.chars().all(|c| c.is_ascii_digit() || c == ':') {
        let digits: String = fixed.chars().filter(|c| c.is_ascii_digit()).collect();
        if digits.len() == 4 {
            let h: i64 = digits[..2].parse().unwrap_or(0);
            let m: i64 = digits[2..].parse().unwrap_or(0);
            let o = h * 3600 + m * 60;
            return Ok(if t.starts_with('-') { -o } else { o });
        }
        return err(format!("invalid time zone {tz:?}"));
    }
    let z = crate::tz::load(t).map_err(|e| format!("invalid time zone {tz:?}: {e}"))?;
    Ok(z.offset(secs) as i64)
}

fn ts_part(t: i128, name: &str, tz: Option<&str>) -> Result<Val, String> {
    let secs = t.div_euclid(NS) as i64;
    let nanos = t.rem_euclid(NS) as i64;
    let off = match tz {
        Some(z) => tz_offset(z, secs)?,
        None => 0,
    };
    let local = secs + off;
    let days = local.div_euclid(86_400);
    let r = local.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    Ok(Val::Int(match name {
        "getFullYear" => y,
        "getMonth" => m - 1,
        "getDate" => d,
        "getDayOfMonth" => d - 1,
        "getDayOfWeek" => (days + 4).rem_euclid(7),
        "getDayOfYear" => days - days_from_civil(y, 1, 1),
        "getHours" => r / 3600,
        "getMinutes" => r / 60 % 60,
        "getSeconds" => r % 60,
        "getMilliseconds" => nanos / 1_000_000,
        _ => return no_overload(name, &[&Val::Timestamp(t)]),
    }))
}

// ------------------------------------------------------------------ quantity

/// Kubernetes 的 resource.Quantity：值是 `m × 10^e`，记下写法（十进制后缀、二进制后缀、指数）
#[derive(Debug, Clone, PartialEq)]
pub struct Quantity {
    m: i128,
    e: i32,
    fmt: QFmt,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum QFmt {
    Dec,
    Bin,
    Exp,
}

const QTY_RE: &str =
    "quantities must match the regular expression '^([+-]?[0-9.]+)([eEinumkKMGTP]*[-+]?[0-9]*)$'";

fn pow10(n: u32) -> Option<i128> {
    10i128.checked_pow(n)
}

impl Quantity {
    pub fn parse(s: &str) -> Result<Quantity, String> {
        let bad = || QTY_RE.to_string();
        if s.is_empty() {
            return Err(bad());
        }
        let (neg, body) = match s.as_bytes()[0] {
            b'-' => (true, &s[1..]),
            b'+' => (false, &s[1..]),
            _ => (false, s),
        };
        let nend = body
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .unwrap_or(body.len());
        let (numtxt, suf) = body.split_at(nend);
        if numtxt.is_empty()
            || !numtxt.bytes().any(|c| c.is_ascii_digit())
            || numtxt.matches('.').count() > 1
        {
            return Err(bad());
        }
        let (ip, fp) = numtxt.split_once('.').unwrap_or((numtxt, ""));
        let digits = format!("{ip}{fp}");
        let digits = digits.trim_start_matches('0');
        if digits.len() > 36 {
            return Err("quantity has too many significant digits".into());
        }
        let mut m: i128 = if digits.is_empty() {
            0
        } else {
            digits.parse().map_err(|_| bad())?
        };
        let mut e: i32 = -(fp.len() as i32);
        let fmt = match suf {
            "" => QFmt::Dec,
            "Ki" | "Mi" | "Gi" | "Ti" | "Pi" | "Ei" => {
                let k = "KMGTPE".find(&suf[..1]).unwrap() as u32 + 1;
                m = m
                    .checked_mul(1024i128.pow(k))
                    .ok_or("quantity is too large")?;
                QFmt::Bin
            }
            "n" | "u" | "m" | "k" | "M" | "G" | "T" | "P" | "E" => {
                e += match suf {
                    "n" => -9,
                    "u" => -6,
                    "m" => -3,
                    "k" => 3,
                    "M" => 6,
                    "G" => 9,
                    "T" => 12,
                    "P" => 15,
                    _ => 18,
                };
                QFmt::Dec
            }
            x if x.starts_with(['e', 'E']) => {
                let ex: i32 = x[1..].parse().map_err(|_| bad())?;
                if !(-1000..=1000).contains(&ex) {
                    return Err("quantity exponent is out of range".into());
                }
                e += ex;
                QFmt::Exp
            }
            _ => return Err(bad()),
        };
        if neg {
            m = -m;
        }
        Ok(Quantity { m, e, fmt }.norm())
    }

    /// 去掉末尾的 0
    fn norm(mut self) -> Quantity {
        if self.m == 0 {
            self.e = 0;
            return self;
        }
        while self.m % 10 == 0 {
            self.m /= 10;
            self.e += 1;
        }
        self
    }

    fn f64(&self) -> f64 {
        self.m as f64 * 10f64.powi(self.e)
    }

    /// 换成同一个指数（溢出时 None）
    fn aligned(&self, o: &Quantity) -> Option<(i128, i128, i32)> {
        let e = self.e.min(o.e);
        let a = self.m.checked_mul(pow10((self.e - e) as u32)?)?;
        let b = o.m.checked_mul(pow10((o.e - e) as u32)?)?;
        Some((a, b, e))
    }

    pub fn cmp(&self, o: &Quantity) -> std::cmp::Ordering {
        match self.aligned(o) {
            Some((a, b, _)) => a.cmp(&b),
            None => self
                .f64()
                .partial_cmp(&o.f64())
                .unwrap_or(std::cmp::Ordering::Equal),
        }
    }

    /// 整数值（放得进 i64 时）
    fn as_int(&self) -> Option<i64> {
        if self.e < 0 {
            return None;
        }
        let v = self.m.checked_mul(pow10(self.e as u32)?)?;
        i64::try_from(v).ok()
    }

    fn add(&self, o: &Quantity, sign: i128) -> Result<Quantity, String> {
        let (a, b, e) = self.aligned(o).ok_or("quantity overflow")?;
        let m = a
            .checked_add(b.checked_mul(sign).ok_or("quantity overflow")?)
            .ok_or("quantity overflow")?;
        Ok(Quantity {
            m,
            e,
            fmt: self.fmt,
        }
        .norm())
    }

    fn method(&self, name: &str, args: &[Val]) -> Result<Val, String> {
        let other = |i: usize| -> Result<Quantity, String> {
            match args.get(i) {
                Some(Val::Quantity(q)) => Ok(q.clone()),
                Some(Val::Int(n)) => Ok(Quantity {
                    m: *n as i128,
                    e: 0,
                    fmt: QFmt::Dec,
                }
                .norm()),
                Some(o) => no_overload(name, &[&Val::Quantity(self.clone()), o]),
                None => err(format!("{name}() is missing an argument")),
            }
        };
        Ok(match (name, args.len()) {
            ("isInteger", 0) => Val::Bool(self.as_int().is_some()),
            ("asInteger", 0) => Val::Int(self.as_int().ok_or("cannot convert value to integer")?),
            ("asApproximateFloat", 0) => Val::Double(self.f64()),
            ("sign", 0) => Val::Int(self.m.signum() as i64),
            ("add", 1) => Val::Quantity(self.add(&other(0)?, 1)?),
            ("sub", 1) => Val::Quantity(self.add(&other(0)?, -1)?),
            ("compareTo", 1) => Val::Int(match self.cmp(&other(0)?) {
                std::cmp::Ordering::Less => -1,
                std::cmp::Ordering::Equal => 0,
                std::cmp::Ordering::Greater => 1,
            }),
            ("isLessThan", 1) => Val::Bool(self.cmp(&other(0)?) == std::cmp::Ordering::Less),
            ("isGreaterThan", 1) => Val::Bool(self.cmp(&other(0)?) == std::cmp::Ordering::Greater),
            _ => return no_overload(name, &[&Val::Quantity(self.clone())]),
        })
    }
}

impl std::fmt::Display for Quantity {
    /// Kubernetes 的规范写法：二进制后缀的整数取最大的整除后缀（`1536Mi`），其余用十进制后缀
    /// （`500m`、`1k`），比纳秒还小的向上取到 `n`
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.m == 0 {
            return write!(f, "0");
        }
        if self.fmt == QFmt::Bin {
            if let Some(v) = self.as_int() {
                let v = v as i128;
                let mut k = 0;
                while k < 6 && v % 1024i128.pow(k + 1) == 0 {
                    k += 1;
                }
                if k > 0 {
                    let suf = ["", "Ki", "Mi", "Gi", "Ti", "Pi", "Ei"][k as usize];
                    return write!(f, "{}{suf}", v / 1024i128.pow(k));
                }
                if v.abs() < 1024 {
                    return write!(f, "{v}");
                }
            }
        }
        let (mut m, mut e) = (self.m, self.e);
        if e < -9 {
            // 向上取到纳秒（离 0 远的方向）
            let d = pow10((-9 - e) as u32).unwrap_or(i128::MAX);
            let q = m / d;
            m = if m % d != 0 { q + m.signum() } else { q };
            e = -9;
        }
        let e3 = (e.div_euclid(3) * 3).min(18);
        let mant = m * pow10((e - e3) as u32).unwrap_or(1);
        if self.fmt == QFmt::Exp {
            return if e3 == 0 {
                write!(f, "{mant}")
            } else {
                write!(f, "{mant}e{e3}")
            };
        }
        let suf = match e3 {
            -9 => "n",
            -6 => "u",
            -3 => "m",
            0 => "",
            3 => "k",
            6 => "M",
            9 => "G",
            12 => "T",
            15 => "P",
            _ => "E",
        };
        write!(f, "{mant}{suf}")
    }
}

// ------------------------------------------------------------------ url

#[derive(Debug, Clone, PartialEq)]
pub struct Url {
    raw: String,
    scheme: String,
    /// `host[:port]`，IPv6 带方括号
    host: String,
    path: String,
    query: String,
}

impl Url {
    /// 和 Go 的 url.ParseRequestURI 一样：绝对 URL 或者以 `/` 开头的绝对路径
    fn parse(s: &str) -> Result<Url, String> {
        let bad =
            |m: &str| format!("URL parse error during conversion from string: parse {s:?}: {m}");
        if s.is_empty() {
            return Err(bad("empty url"));
        }
        if s.chars().any(|c| c.is_control() || c == ' ') {
            return Err(bad("invalid character in URL"));
        }
        let mut u = Url {
            raw: s.to_string(),
            scheme: String::new(),
            host: String::new(),
            path: String::new(),
            query: String::new(),
        };
        let rest = if s.starts_with('/') {
            s
        } else {
            let Some((sch, rest)) = s.split_once(':') else {
                return Err(bad("invalid URI for request"));
            };
            let ok = sch.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
                && sch
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
            if !ok {
                return Err(bad("first path segment in URL cannot contain colon"));
            }
            u.scheme = sch.to_string();
            if let Some(r) = rest.strip_prefix("//") {
                let end = r.find(['/', '?']).unwrap_or(r.len());
                let auth = &r[..end];
                let host = auth.rsplit_once('@').map(|(_, h)| h).unwrap_or(auth);
                if host.starts_with('[') && !host.contains(']') {
                    return Err(bad("missing ']' in host"));
                }
                u.host = host.to_string();
                &r[end..]
            } else {
                rest
            }
        };
        let (p, q) = rest.split_once('?').unwrap_or((rest, ""));
        u.path = p.to_string();
        u.query = q.to_string();
        Ok(u)
    }

    fn hostname_port(&self) -> (String, String) {
        let h = &self.host;
        if let Some(r) = h.strip_prefix('[') {
            let (a, b) = r.split_once(']').unwrap_or((r, ""));
            return (a.to_string(), b.strip_prefix(':').unwrap_or("").to_string());
        }
        match h.rsplit_once(':') {
            Some((a, p)) if p.chars().all(|c| c.is_ascii_digit()) => (a.to_string(), p.to_string()),
            _ => (h.clone(), String::new()),
        }
    }

    fn method(&self, name: &str, n: usize) -> Result<Val, String> {
        if n != 1 {
            return no_overload(name, &[&Val::Url(Box::new(self.clone()))]);
        }
        Ok(match name {
            "getScheme" => Val::Str(self.scheme.clone()),
            "getHost" => Val::Str(self.host.clone()),
            "getHostname" => Val::Str(self.hostname_port().0),
            "getPort" => Val::Str(self.hostname_port().1),
            "getEscapedPath" => Val::Str(self.path.clone()),
            "getQuery" => {
                let mut m: Vec<(Val, Val)> = Vec::new();
                for kv in self.query.split(['&', ';']).filter(|x| !x.is_empty()) {
                    let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
                    let (k, v) = (Val::Str(unescape(k)), Val::Str(unescape(v)));
                    match m.iter_mut().find(|(x, _)| *x == k) {
                        Some((_, Val::List(l))) => l.push(v),
                        _ => m.push((k, Val::List(vec![v]))),
                    }
                }
                Val::Map(m)
            }
            _ => return no_overload(name, &[&Val::Url(Box::new(self.clone()))]),
        })
    }
}

fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' if i + 3 <= b.len() => {
                match std::str::from_utf8(&b[i + 1..i + 3])
                    .ok()
                    .and_then(|h| u8::from_str_radix(h, 16).ok())
                {
                    Some(v) => {
                        out.push(v);
                        i += 3;
                        continue;
                    }
                    None => out.push(b'%'),
                }
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

// ------------------------------------------------------------------ ip / cidr

fn parse_ip(s: &str) -> Result<IpAddr, String> {
    if s.contains('%') {
        return err(format!("IP address with zone value is not allowed: {s}"));
    }
    let a: IpAddr = s
        .parse()
        .map_err(|_| format!("IP Address {s:?} parse error during conversion from string"))?;
    if let IpAddr::V6(v6) = a {
        if v6.to_ipv4_mapped().is_some() && s.contains('.') {
            return err(format!("IPv4-mapped IPv6 address {s:?} is not allowed"));
        }
    }
    Ok(a)
}

fn parse_cidr(s: &str) -> Result<(IpAddr, u8), String> {
    let (a, p) = s.split_once('/').ok_or_else(|| {
        format!("network address parse error during conversion from string: {s:?}")
    })?;
    let ip = parse_ip(a)?;
    let max = if ip.is_ipv4() { 32 } else { 128 };
    let p: u8 = p
        .parse()
        .ok()
        .filter(|p| *p <= max && !s.ends_with("/"))
        .ok_or_else(|| {
            format!("network address parse error during conversion from string: {s:?}")
        })?;
    Ok((ip, p))
}

fn ip_bits(a: IpAddr) -> (u128, u32) {
    match a {
        IpAddr::V4(v) => (u32::from(v) as u128, 32),
        IpAddr::V6(v) => (u128::from(v), 128),
    }
}

fn masked(a: IpAddr, p: u8) -> IpAddr {
    let (b, w) = ip_bits(a);
    let mask: u128 = if p == 0 {
        0
    } else {
        (!0u128 >> (128 - w)) & !((1u128 << (w - p as u32)) - 1)
    };
    let m = b & mask;
    match a {
        IpAddr::V4(_) => IpAddr::V4((m as u32).into()),
        IpAddr::V6(_) => IpAddr::V6(m.into()),
    }
}

fn cidr_contains(a: IpAddr, p: u8, ip: IpAddr) -> bool {
    a.is_ipv4() == ip.is_ipv4() && masked(a, p) == masked(ip, p)
}

fn ip_method(a: IpAddr, name: &str, n: usize) -> Result<Val, String> {
    if n != 1 {
        return no_overload(name, &[&Val::Ip(a)]);
    }
    Ok(Val::Bool(match (name, a) {
        ("family", IpAddr::V4(_)) => return Ok(Val::Int(4)),
        ("family", IpAddr::V6(_)) => return Ok(Val::Int(6)),
        ("isUnspecified", _) => a.is_unspecified(),
        ("isLoopback", _) => a.is_loopback(),
        ("isLinkLocalMulticast", IpAddr::V4(v)) => v.octets()[..3] == [224, 0, 0],
        ("isLinkLocalMulticast", IpAddr::V6(v)) => v.segments()[0] & 0xff0f == 0xff02,
        ("isLinkLocalUnicast", IpAddr::V4(v)) => v.octets()[..2] == [169, 254],
        ("isLinkLocalUnicast", IpAddr::V6(v)) => v.segments()[0] & 0xffc0 == 0xfe80,
        ("isGlobalUnicast", IpAddr::V4(v)) => {
            !(v.is_unspecified()
                || v.is_loopback()
                || v.is_multicast()
                || v.is_broadcast()
                || v.octets()[..2] == [169, 254])
        }
        ("isGlobalUnicast", IpAddr::V6(v)) => {
            !(v.is_unspecified()
                || v.is_loopback()
                || v.is_multicast()
                || v.segments()[0] & 0xffc0 == 0xfe80)
        }
        _ => return no_overload(name, &[&Val::Ip(a)]),
    }))
}

fn cidr_method(a: IpAddr, p: u8, name: &str, args: &[Val]) -> Result<Val, String> {
    let me = Val::Cidr(a, p);
    Ok(match (name, args) {
        ("ip", []) => Val::Ip(a),
        ("masked", []) => Val::Cidr(masked(a, p), p),
        ("prefixLength", []) => Val::Int(p as i64),
        ("containsIP", [x]) => {
            let ip = match x {
                Val::Ip(i) => *i,
                Val::Str(s) => parse_ip(s)?,
                o => return no_overload(name, &[&me, o]),
            };
            Val::Bool(cidr_contains(a, p, ip))
        }
        ("containsCIDR", [x]) => {
            let (b, q) = match x {
                Val::Cidr(b, q) => (*b, *q),
                Val::Str(s) => parse_cidr(s)?,
                o => return no_overload(name, &[&me, o]),
            };
            Val::Bool(q >= p && cidr_contains(a, p, b))
        }
        _ => return no_overload(name, &[&me]),
    })
}

// ------------------------------------------------------------------ authorizer

/// 一次授权检查（`authorizer` 变量发出的），交给 [`Opts::authz`]
#[derive(Debug, Clone, PartialEq, Default)]
pub struct AuthzReq {
    /// 非资源路径（`authorizer.path('/healthz')`），资源检查时为空
    pub path: String,
    pub group: String,
    pub resource: String,
    pub subresource: String,
    pub namespace: String,
    pub name: String,
    pub verb: String,
    /// `authorizer.serviceAccount(ns, name)`：替这个 ServiceAccount 查（不写时是发请求的用户）
    pub service_account: Option<(String, String)>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Authz {
    Root {
        sa: Option<(String, String)>,
        /// `authorizer.requestResource`：这次请求的资源
        request: Option<AuthzReq>,
    },
    Path(AuthzReq),
    Group(AuthzReq),
    Resource(AuthzReq),
    Decision {
        allowed: bool,
        reason: String,
        error: Option<String>,
    },
}

impl Authz {
    fn type_name(&self) -> &'static str {
        match self {
            Authz::Root { .. } => "kubernetes.authorization.Authorizer",
            Authz::Path(_) => "kubernetes.authorization.PathCheck",
            Authz::Group(_) => "kubernetes.authorization.GroupCheck",
            Authz::Resource(_) => "kubernetes.authorization.ResourceCheck",
            Authz::Decision { .. } => "kubernetes.authorization.Decision",
        }
    }

    fn field(&self, name: &str) -> Result<Val, String> {
        match (self, name) {
            (Authz::Root { sa, request }, "requestResource") => {
                let mut r = request.clone().unwrap_or_default();
                r.service_account = sa.clone();
                Ok(Val::Authz(Box::new(Authz::Resource(r))))
            }
            _ => err(format!("no such field: {name}")),
        }
    }

    fn method(&self, name: &str, args: &[Val]) -> Result<Val, String> {
        let s = |i: usize| want_str(name, args.get(i)).map(String::from);
        let wrap = |a: Authz| Ok(Val::Authz(Box::new(a)));
        match (self, name, args.len()) {
            (Authz::Root { sa, .. }, "path", 1) => wrap(Authz::Path(AuthzReq {
                path: s(0)?,
                service_account: sa.clone(),
                ..Default::default()
            })),
            (Authz::Root { sa, .. }, "group", 1) => wrap(Authz::Group(AuthzReq {
                group: s(0)?,
                service_account: sa.clone(),
                ..Default::default()
            })),
            (Authz::Root { request, .. }, "serviceAccount", 2) => wrap(Authz::Root {
                sa: Some((s(0)?, s(1)?)),
                request: request.clone(),
            }),
            (Authz::Group(r), "resource", 1) => {
                let mut r = r.clone();
                r.resource = s(0)?;
                wrap(Authz::Resource(r))
            }
            (Authz::Resource(r), "subresource" | "namespace" | "name", 1) => {
                let mut r = r.clone();
                let v = s(0)?;
                match name {
                    "subresource" => r.subresource = v,
                    "namespace" => r.namespace = v,
                    _ => r.name = v,
                }
                wrap(Authz::Resource(r))
            }
            (Authz::Decision { allowed, .. }, "allowed", 0) => Ok(Val::Bool(*allowed)),
            (Authz::Decision { reason, .. }, "reason", 0) => Ok(Val::Str(reason.clone())),
            (Authz::Decision { error, .. }, "errored", 0) => Ok(Val::Bool(error.is_some())),
            (Authz::Decision { error, .. }, "error", 0) => {
                Ok(Val::Str(error.clone().unwrap_or_default()))
            }
            _ => no_overload(name, &[&Val::Authz(Box::new(self.clone()))]),
        }
    }

    fn check(
        &self,
        verb: &str,
        f: &dyn Fn(&AuthzReq) -> Result<(bool, String), String>,
    ) -> Result<Val, String> {
        let mut r = match self {
            Authz::Path(r) | Authz::Resource(r) => r.clone(),
            _ => return no_overload("check", &[&Val::Authz(Box::new(self.clone()))]),
        };
        r.verb = verb.to_string();
        let d = match f(&r) {
            Ok((allowed, reason)) => Authz::Decision {
                allowed,
                reason,
                error: None,
            },
            Err(e) => Authz::Decision {
                allowed: false,
                reason: String::new(),
                error: Some(e),
            },
        };
        Ok(Val::Authz(Box::new(d)))
    }
}

// ------------------------------------------------------------------ 静态估算和检查

/// 一个值在 schema 里的形状（静态检查和代价估算用）
#[derive(Debug, Clone, PartialEq)]
pub enum Shape {
    Dyn,
    Bool,
    Int,
    Uint,
    Double,
    /// 最大长度（字节）
    Str(u64),
    Bytes(u64),
    Ts,
    Dur,
    /// (最多几个元素, 元素)
    List(u64, Box<Shape>),
    /// 有 properties 的对象；extra 是别的字段的类型（`additionalProperties` /
    /// `x-kubernetes-preserve-unknown-fields`），None 表示没有别的字段
    Obj(Vec<(String, Shape)>, Option<Box<Shape>>),
    /// (最多几个键, 值)
    Map(u64, Box<Shape>),
}

/// Kubernetes 估算时假定的最大请求大小（3 MiB）
pub const MAX_REQUEST: u64 = 3 * 1024 * 1024;
/// 一条规则的估算代价上限（apiserver 的 StaticEstimatedCostLimit）
pub const RULE_COST_LIMIT: u64 = 10_000_000;
/// 一个 CRD 所有规则的估算代价总和上限（StaticEstimatedCRDCostLimit）
pub const CRD_COST_LIMIT: u64 = 100_000_000;

/// JSON 里这个 schema 的值最少占几个字节（推算没写 maxItems 的列表最多几个元素）
fn min_size(sch: &Json) -> u64 {
    match sch.get("type").and_then(Json::str) {
        Some("string") => 2,
        Some("boolean") => 4,
        Some("integer" | "number") => 1,
        _ => 2,
    }
}

impl Shape {
    /// 由 OpenAPI v3 schema 推出形状
    pub fn of(sch: &Json) -> Shape {
        let n = |k: &str| sch.get(k).and_then(Json::u64);
        let pres = sch
            .get("x-kubernetes-preserve-unknown-fields")
            .and_then(Json::bool)
            == Some(true);
        if sch.get("x-kubernetes-int-or-string").and_then(Json::bool) == Some(true) {
            return Shape::Dyn;
        }
        match sch.get("type").and_then(Json::str) {
            Some("string") => {
                let max = n("maxLength").unwrap_or(MAX_REQUEST);
                match sch.get("format").and_then(Json::str) {
                    Some("date-time") => Shape::Ts,
                    Some("duration") => Shape::Dur,
                    Some("byte") => Shape::Bytes(max),
                    _ => Shape::Str(max.saturating_mul(4).min(MAX_REQUEST)),
                }
            }
            Some("integer") => Shape::Int,
            Some("number") => Shape::Double,
            Some("boolean") => Shape::Bool,
            Some("array") => {
                let items = sch.get("items");
                let max = n("maxItems")
                    .unwrap_or_else(|| MAX_REQUEST / (items.map(min_size).unwrap_or(2) + 1));
                Shape::List(max, Box::new(items.map(Shape::of).unwrap_or(Shape::Dyn)))
            }
            Some("object") | None => {
                let props = sch.get("properties").and_then(Json::obj);
                let extra = sch
                    .get("additionalProperties")
                    .filter(|x| matches!(x, Json::Obj(_)));
                match (props, extra) {
                    (Some(p), _) => Shape::Obj(
                        p.iter().map(|(k, v)| (k.clone(), Shape::of(v))).collect(),
                        if pres {
                            Some(Box::new(Shape::Dyn))
                        } else {
                            extra.map(|e| Box::new(Shape::of(e)))
                        },
                    ),
                    (None, Some(e)) => {
                        let max =
                            n("maxProperties").unwrap_or_else(|| MAX_REQUEST / (min_size(e) + 4));
                        Shape::Map(max, Box::new(Shape::of(e)))
                    }
                    (None, None) if pres || sch.get("type").is_none() => Shape::Dyn,
                    (None, None) => Shape::Obj(vec![], None),
                }
            }
            _ => Shape::Dyn,
        }
    }

    /// 元素 / 字符最多几个（推不出来的按请求大小）
    fn len(&self) -> u64 {
        match self {
            Shape::Str(n) | Shape::Bytes(n) | Shape::List(n, _) | Shape::Map(n, _) => *n,
            Shape::Obj(p, None) => p.len() as u64,
            Shape::Obj(..) | Shape::Dyn => MAX_REQUEST / 3,
            _ => 1,
        }
    }

    fn class(&self) -> Option<&'static str> {
        Some(match self {
            Shape::Bool => "bool",
            Shape::Int => "int",
            Shape::Uint => "uint",
            Shape::Double => "double",
            Shape::Str(_) => "string",
            Shape::Bytes(_) => "bytes",
            Shape::Ts => "google.protobuf.Timestamp",
            Shape::Dur => "google.protobuf.Duration",
            Shape::List(..) => "list",
            Shape::Obj(..) | Shape::Map(..) => "map",
            Shape::Dyn => return None,
        })
    }
}

/// 估算的结果：最坏情况的代价（cel-go 的“估算代价”）
struct Est {
    cost: f64,
    shape: Shape,
}

fn lit_shape(v: &Val) -> Shape {
    match v {
        Val::Bool(_) => Shape::Bool,
        Val::Int(_) => Shape::Int,
        Val::Uint(_) => Shape::Uint,
        Val::Double(_) => Shape::Double,
        Val::Str(s) => Shape::Str(s.len() as u64),
        Val::Bytes(b) => Shape::Bytes(b.len() as u64),
        _ => Shape::Dyn,
    }
}

struct Checker {
    vars: Vec<(String, Shape)>,
}

impl Checker {
    fn est(&mut self, e: &Expr) -> Result<Est, String> {
        let one = |shape: Shape, cost: f64| Ok(Est { cost, shape });
        match e {
            Expr::Lit(v) => one(lit_shape(v), 0.0),
            Expr::Ident(x) => {
                let s = self
                    .vars
                    .iter()
                    .rev()
                    .find(|(n, _)| n == x)
                    .map(|(_, s)| s.clone())
                    .unwrap_or(Shape::Dyn);
                one(s, 1.0)
            }
            Expr::Field(a, f) | Expr::OptField(a, f) => {
                let a = self.est(a)?;
                let s = match &a.shape {
                    Shape::Obj(p, extra) => match p.iter().find(|(k, _)| k == f) {
                        Some((_, s)) => s.clone(),
                        None => match extra {
                            Some(x) => (**x).clone(),
                            None => return err(format!("undefined field '{f}'")),
                        },
                    },
                    Shape::Map(_, v) => (**v).clone(),
                    Shape::Dyn => Shape::Dyn,
                    o => {
                        return err(format!(
                            "type '{}' does not support field selection",
                            o.class().unwrap_or("dyn")
                        ))
                    }
                };
                one(s, a.cost + 1.0)
            }
            Expr::Index(a, i) | Expr::OptIndex(a, i) => {
                let (a, i) = (self.est(a)?, self.est(i)?);
                let s = match &a.shape {
                    Shape::List(_, el) => (**el).clone(),
                    Shape::Map(_, v) => (**v).clone(),
                    Shape::Obj(_, Some(x)) => (**x).clone(),
                    _ => Shape::Dyn,
                };
                one(s, a.cost + i.cost + 1.0)
            }
            Expr::Unary(op, a) => {
                let a = self.est(a)?;
                one(if *op == '!' { Shape::Bool } else { a.shape }, a.cost + 1.0)
            }
            Expr::Cond(c, a, b) => {
                let (c, a, b) = (self.est(c)?, self.est(a)?, self.est(b)?);
                let s = if a.shape == b.shape {
                    a.shape
                } else {
                    Shape::Dyn
                };
                one(s, c.cost + a.cost.max(b.cost) + 1.0)
            }
            Expr::List(v) => {
                let mut cost = 1.0;
                let mut el = None;
                for (x, _) in v {
                    let e = self.est(x)?;
                    cost += e.cost;
                    el = Some(match el {
                        None => e.shape,
                        Some(s) if s == e.shape => s,
                        _ => Shape::Dyn,
                    });
                }
                one(
                    Shape::List(v.len() as u64, Box::new(el.unwrap_or(Shape::Dyn))),
                    cost,
                )
            }
            Expr::Map(v) => {
                let mut cost = 1.0;
                for (k, x, _) in v {
                    cost += self.est(k)?.cost + self.est(x)?.cost;
                }
                one(Shape::Map(v.len() as u64, Box::new(Shape::Dyn)), cost)
            }
            Expr::Bin(op, a, b) => {
                let (a, b) = (self.est(a)?, self.est(b)?);
                let mut cost = a.cost + b.cost + 1.0;
                let (ca, cb) = (a.shape.class(), b.shape.class());
                let numeric = |c: Option<&str>| matches!(c, Some("int" | "uint" | "double"));
                if let (Some(x), Some(y)) = (ca, cb) {
                    let both_num = numeric(ca) && numeric(cb);
                    let ok = match op.as_str() {
                        "==" | "!=" | "<" | "<=" | ">" | ">=" => x == y || both_num,
                        _ => true,
                    };
                    if !ok {
                        let f = match op.as_str() {
                            "==" => "_==_",
                            "!=" => "_!=_",
                            "<" => "_<_",
                            "<=" => "_<=_",
                            ">" => "_>_",
                            _ => "_>=_",
                        };
                        return err(format!(
                            "found no matching overload for '{f}' applied to '({x}, {y})'"
                        ));
                    }
                }
                let shape = match op.as_str() {
                    "==" | "!=" | "<" | "<=" | ">" | ">=" | "in" | "&&" | "||" => {
                        if matches!(op.as_str(), "==" | "!=") {
                            cost += (a.shape.len().min(b.shape.len()) as f64) * 0.1;
                        }
                        if op == "in" {
                            cost += b.shape.len() as f64 * 0.1;
                        }
                        Shape::Bool
                    }
                    "+" => match (&a.shape, &b.shape) {
                        (Shape::Str(x), Shape::Str(y)) => {
                            cost += (x + y) as f64 * 0.1;
                            Shape::Str(x + y)
                        }
                        (Shape::List(x, e), Shape::List(y, _)) => {
                            cost += (x + y) as f64 * 0.1;
                            Shape::List(x + y, e.clone())
                        }
                        (Shape::Dur, Shape::Ts) => Shape::Ts,
                        (s, _) => s.clone(),
                    },
                    "-" => match (&a.shape, &b.shape) {
                        (Shape::Ts, Shape::Ts) => Shape::Dur,
                        (s, _) => s.clone(),
                    },
                    _ => a.shape,
                };
                one(shape, cost)
            }
            Expr::Call(recv, name, args) => self.call(recv.as_deref(), name, args),
        }
    }

    fn call(&mut self, recv: Option<&Expr>, name: &str, args: &[Expr]) -> Result<Est, String> {
        if name == "cel.bind" {
            if let [Expr::Ident(v), init, body] = args {
                let i = self.est(init)?;
                self.vars.push((v.clone(), i.shape));
                let b = self.est(body);
                self.vars.pop();
                let b = b?;
                return Ok(Est {
                    cost: i.cost + b.cost,
                    shape: b.shape,
                });
            }
        }
        if name == "has" && recv.is_none() {
            let a = self.est(&args[0])?;
            return Ok(Est {
                cost: a.cost,
                shape: Shape::Bool,
            });
        }
        if let Some(r) = recv {
            if is_macro(name, args.len(), true) {
                let range = self.est(r)?;
                let nvars = macro_vars(name, args.len());
                let (n, k, v) = match &range.shape {
                    Shape::List(n, el) => (*n, Shape::Int, (**el).clone()),
                    Shape::Map(n, val) => (*n, Shape::Str(MAX_REQUEST), (**val).clone()),
                    Shape::Obj(p, extra) => (
                        p.len() as u64 + if extra.is_some() { MAX_REQUEST / 4 } else { 0 },
                        Shape::Str(MAX_REQUEST),
                        Shape::Dyn,
                    ),
                    s => (s.len(), Shape::Dyn, Shape::Dyn),
                };
                let one_var = match &range.shape {
                    Shape::List(..) => v.clone(),
                    _ => k.clone(),
                };
                let names: Vec<String> = args[..nvars]
                    .iter()
                    .filter_map(|a| match a {
                        Expr::Ident(x) => Some(x.clone()),
                        _ => None,
                    })
                    .collect();
                if nvars == 1 {
                    self.vars.push((names[0].clone(), one_var.clone()));
                } else {
                    self.vars.push((names[0].clone(), k));
                    self.vars.push((names[1].clone(), v));
                }
                let mut body_cost = 0.0;
                let mut body_shape = Shape::Dyn;
                let mut failed = None;
                for b in &args[nvars..] {
                    match self.est(b) {
                        Ok(e) => {
                            body_cost += e.cost;
                            body_shape = e.shape;
                        }
                        Err(e) => {
                            failed = Some(e);
                            break;
                        }
                    }
                }
                self.vars.truncate(self.vars.len() - names.len());
                if let Some(e) = failed {
                    return Err(e);
                }
                if matches!(name, "optMap" | "optFlatMap") {
                    return Ok(Est {
                        cost: range.cost + body_cost,
                        shape: Shape::Dyn,
                    });
                }
                let shape = match name {
                    "map" | "transformList" => Shape::List(n, Box::new(body_shape)),
                    "filter" => Shape::List(n, Box::new(one_var)),
                    "transformMap" => Shape::Map(n, Box::new(body_shape)),
                    _ => Shape::Bool,
                };
                return Ok(Est {
                    cost: range.cost + n as f64 * (body_cost + 1.0),
                    shape,
                });
            }
        }
        let mut cost = 1.0;
        let mut shapes = Vec::new();
        if let Some(r) = recv {
            let e = self.est(r)?;
            cost += e.cost;
            shapes.push(e.shape);
        }
        for a in args {
            let e = self.est(a)?;
            cost += e.cost;
            shapes.push(e.shape);
        }
        let len0 = shapes.first().map(Shape::len).unwrap_or(0);
        let total_len: u64 = shapes
            .iter()
            .map(|s| match s {
                Shape::Str(_) | Shape::Bytes(_) | Shape::List(..) | Shape::Map(..) => s.len(),
                _ => 0,
            })
            .sum();
        if !matches!(
            name,
            "size" | "type" | "dyn" | "hasValue" | "value" | "orValue"
        ) {
            cost += total_len as f64 * 0.1;
        }
        if matches!(name, "matches" | "find" | "findAll") {
            let pat = match args.last() {
                Some(Expr::Lit(Val::Str(p))) => p.len() as u64,
                _ => len0,
            };
            cost += (len0 as f64) * (pat as f64) * 0.25;
        }
        if name == "check" {
            cost += 350_000.0;
        }
        let shape = match name {
            "size" | "int" | "indexOf" | "lastIndexOf" | "compareTo" | "sign" | "asInteger"
            | "getFullYear" | "getMonth" | "getDate" | "getDayOfMonth" | "getDayOfWeek"
            | "getDayOfYear" | "getHours" | "getMinutes" | "getSeconds" | "getMilliseconds"
            | "prefixLength" | "family" => Shape::Int,
            "startsWith" | "endsWith" | "contains" | "matches" | "isSorted" | "isURL" | "isIP"
            | "isCIDR" | "isQuantity" | "hasValue" | "isInteger" | "isLessThan"
            | "isGreaterThan" | "containsIP" | "containsCIDR" | "allowed" | "errored" | "bool" => {
                Shape::Bool
            }
            "lowerAscii" | "upperAscii" | "trim" | "replace" | "substring" | "charAt"
            | "reverse" | "find" | "format" | "strings.quote" => Shape::Str(len0.max(1) * 2),
            "string" => Shape::Str(len0.max(64)),
            "join" => Shape::Str(MAX_REQUEST),
            "split" | "findAll" => Shape::List(len0, Box::new(Shape::Str(len0))),
            "double" | "asApproximateFloat" => Shape::Double,
            "uint" => Shape::Uint,
            "timestamp" => Shape::Ts,
            "duration" => Shape::Dur,
            "slice" | "distinct" | "sort" | "flatten" => {
                shapes.first().cloned().unwrap_or(Shape::Dyn)
            }
            _ => Shape::Dyn,
        };
        Ok(Est { cost, shape })
    }
}

/// 按变量的形状静态检查一条编译好的规则，返回估算的最坏代价。
pub fn estimate(p: &Program, vars: &[(&str, Shape)]) -> Result<u64, String> {
    let mut c = Checker {
        vars: vars
            .iter()
            .map(|(n, s)| (n.to_string(), s.clone()))
            .collect(),
    };
    let e = c.est(&p.expr)?;
    Ok(e.cost.ceil().min(u64::MAX as f64) as u64)
}

/// 超出估算代价上限时的消息（和 apiserver 一样）
pub fn over_budget(cost: u64, limit: u64) -> String {
    let factor = cost as f64 / limit as f64;
    format!(
        "estimated rule cost exceeds budget by factor of {}x (try simplifying the rule, or adding maxItems, maxProperties, and maxLength where arrays, maps, and strings are declared)",
        fmt_factor(factor)
    )
}

fn fmt_factor(f: f64) -> String {
    if f >= 100.0 {
        format!("more than 100")
    } else {
        format!("{f:.1}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_s(rule: &str, this: &str) -> Result<bool, String> {
        eval(&compile(rule)?, &Json::parse(this).unwrap(), None)
    }

    fn v(expr: &str) -> Result<Val, String> {
        let p = compile_with(expr, &["self"])?;
        run(&p, vec![("self".into(), Val::Null)], &Opts::default()).map(|x| x.0)
    }

    fn t(expr: &str) {
        assert_eq!(v(expr), Ok(Val::Bool(true)), "{expr}");
    }

    #[test]
    fn common_rules() {
        let o = r#"{"replicas":3,"maxReplicas":5,"name":"web-1","tags":["a","b"],"env":[{"name":"A","value":"1"}],"opt":null}"#;
        assert_eq!(run_s("self.replicas <= self.maxReplicas", o), Ok(true));
        assert_eq!(run_s("self.replicas > self.maxReplicas", o), Ok(false));
        assert_eq!(
            run_s("self.name.startsWith('web') && size(self.name) < 10", o),
            Ok(true)
        );
        assert_eq!(run_s("self.name.matches('^[a-z]+-[0-9]+$')", o), Ok(true));
        assert_eq!(
            run_s("has(self.missing) || self.replicas == 3", o),
            Ok(true)
        );
        assert_eq!(run_s("!has(self.missing)", o), Ok(true));
        assert_eq!(run_s("self.tags.all(t, t in ['a', 'b', 'c'])", o), Ok(true));
        assert_eq!(
            run_s("self.env.exists(e, e.name == 'A' && e.value == '1')", o),
            Ok(true)
        );
        assert_eq!(run_s("self.tags.exists_one(t, t == 'a')", o), Ok(true));
        assert_eq!(run_s("self.env.map(e, e.name) == ['A']", o), Ok(true));
        assert_eq!(
            run_s("size(self.tags.filter(t, t != 'a')) == 1", o),
            Ok(true)
        );
        assert_eq!(run_s("self.replicas % 2 == 1 ? true : false", o), Ok(true));
        assert_eq!(run_s("double(self.replicas) / 2.0 == 1.5", o), Ok(true));
        assert_eq!(run_s("'k' in {'k': 1}", o), Ok(true));
        assert_eq!(
            run_s("[1, 2, 3].isSorted() && [3, 1].sum() == 4", o),
            Ok(true)
        );
        assert_eq!(run_s("type(self.name) == type('x')", o), Ok(true));
        assert!(run_s("self.missing == 1", o)
            .unwrap_err()
            .contains("no such key"));
        assert_eq!(run_s("self.missing == 1 || true", o), Ok(true));
        assert!(run_s("self.replicas", o).is_err());
        assert!(run_s("1 / 0 == 0", o).is_err());
        assert!(compile("self.replicas <").is_err());
        assert!(compile("foo.bar == 1")
            .unwrap_err()
            .contains("undeclared reference"));
        assert!(compile("has(self)").is_err());
    }

    #[test]
    fn transition_rules() {
        let p = compile("self >= oldSelf").unwrap();
        assert!(p.uses_old);
        assert_eq!(eval(&p, &Json::Num(5.0), Some(&Json::Num(3.0))), Ok(true));
        assert_eq!(eval(&p, &Json::Num(2.0), Some(&Json::Num(3.0))), Ok(false));
        assert!(!compile("self > 0").unwrap().uses_old);
        // 宏里的同名变量不算
        assert!(!compile("[1].all(oldSelf, oldSelf > 0)").unwrap().uses_old);
    }

    #[test]
    fn strings_ext() {
        t("'hello'.charAt(1) == 'e'");
        t("'hello'.charAt(5) == ''");
        t("'hello mellow'.indexOf('ello', 2) == 7");
        t("'hello mellow'.lastIndexOf('ello') == 7");
        t("'hello mellow'.lastIndexOf('ello', 6) == 1");
        t("'abc'.indexOf('') == 0 && 'abc'.lastIndexOf('') == 3");
        t("'a,b,c'.split(',') == ['a', 'b', 'c']");
        t("'a,b,c'.split(',', 2) == ['a', 'b,c']");
        t("'hello'.substring(1, 3) == 'el' && 'hello'.substring(2) == 'llo'");
        t("'aaa'.replace('a', 'b', 2) == 'bba'");
        t("['x', 'y'].join('-') == 'x-y' && ['x'].join() == 'x'");
        t("'abc'.reverse() == 'cba'");
        t(r#"strings.quote('a"b') == '"a\\"b"'"#);
        t("'%s has %d items (%.2f)'.format(['x', 3, 1.5]) == 'x has 3 items (1.50)'");
        t("'%x %X %o %b'.format([255, 255, 8, 5]) == 'ff FF 10 101'");
        t("'%s'.format([[1, 'a']]) == '[1, \"a\"]'");
        assert!(v("'%d'.format(['x'])").is_err());
        t("'αβγ'.size() == 3 && 'αβγ'.substring(1) == 'βγ'");
        assert!(v("'abc'.substring(2, 1)")
            .unwrap_err()
            .contains("out of range"));
    }

    #[test]
    fn lists_sets_regex_math() {
        t("[1, 2, 3, 2].indexOf(2) == 1 && [1, 2, 3, 2].lastIndexOf(2) == 3");
        t("[1, 2, 3].min() == 1 && [1, 2, 3].max() == 3 && [1.5, 2.5].sum() == 4.0");
        t("[1, 2, 3, 4].slice(1, 3) == [2, 3]");
        t("[[1], [2, [3]]].flatten() == [1, 2, [3]] && [[1], [2, [3]]].flatten(2) == [1, 2, 3]");
        t("[1, 2, 1].distinct() == [1, 2] && [3, 1, 2].sort() == [1, 2, 3]");
        t("[1, 2].reverse() == [2, 1] && lists.range(3) == [0, 1, 2]");
        t("[1].first().value() == 1 && !([].last().hasValue())");
        t("sets.contains([1, 2, 3], [2, 3]) && !sets.contains([1], [2])");
        t("sets.equivalent([1, 2], [2, 1, 1]) && sets.intersects([1, 2], [2, 5])");
        t("'abc 123 def 456'.find('[0-9]+') == '123'");
        t("'abc 123 def 456'.findAll('[0-9]+') == ['123', '456']");
        t("'abc 123 def 456'.findAll('[0-9]+', 1) == ['123']");
        t("'xyz'.find('[0-9]') == ''");
        t("math.greatest(1, 5, 3) == 5 && math.least([4, 2]) == 2");
        t("math.ceil(1.2) == 2.0 && math.floor(-1.2) == -2.0 && math.round(2.5) == 3.0");
        t("math.abs(-3) == 3 && math.sign(-2.0) == -1.0 && math.isNaN(0.0 / 0.0)");
        t("[1, 2, 3].all(i, v, v > i)");
        t("[1, 2, 3].exists(i, v, i == 2 && v == 3)");
        t("{'a': 1, 'b': 2}.all(k, v, v > 0)");
        t("[1, 2, 3].map(x, x > 1, x * 10) == [20, 30]");
        t("[1, 2, 3].transformList(i, v, i > 0, v * 2) == [4, 6]");
        t("{'a': 1}.transformMap(k, v, v + 1) == {'a': 2}");
        t("cel.bind(x, [1, 2, 3], x.size() == 3 && x[0] == 1)");
        t("{'a': 1}.map(k, k) == ['a']");
    }

    #[test]
    fn time_types() {
        t("timestamp('2023-01-02T03:04:05Z') < timestamp('2023-01-02T03:04:06Z')");
        t("timestamp('2023-01-02T03:04:05.5+01:00') == timestamp('2023-01-02T02:04:05.5Z')");
        t("string(timestamp('2023-01-02T03:04:05.120Z')) == '2023-01-02T03:04:05.12Z'");
        t("timestamp('2023-01-02T03:04:05Z') + duration('1h') == timestamp('2023-01-02T04:04:05Z')");
        t("timestamp('2023-01-02T03:04:05Z') - timestamp('2023-01-01T03:04:05Z') == duration('24h')");
        t("duration('1h30m') > duration('89m') && duration('1.5s') == duration('1500ms')");
        t("duration('90m').getHours() == 1 && duration('90m').getMinutes() == 90");
        t("string(duration('90m')) == '5400s' && string(duration('-1.5s')) == '-1.5s'");
        t("timestamp('2024-03-01T00:00:00Z').getFullYear() == 2024");
        t("timestamp('2024-03-01T00:00:00Z').getMonth() == 2");
        t("timestamp('2024-03-01T00:00:00Z').getDayOfYear() == 60");
        t("timestamp('2024-03-01T00:00:00Z').getDayOfWeek() == 5");
        t("timestamp('2024-03-01T00:00:00Z').getDate() == 1 && timestamp('2024-03-01T00:00:00Z').getDayOfMonth() == 0");
        t("timestamp('2024-03-01T00:00:00Z').getHours('+09:00') == 9");
        t("timestamp('2024-03-01T00:00:00Z').getDate('-01:00') == 29");
        t("timestamp('2024-03-01T00:00:00Z').getHours('UTC') == 0");
        t("int(timestamp('1970-01-01T00:01:00Z')) == 60 && timestamp(60) == timestamp('1970-01-01T00:01:00Z')");
        t("type(timestamp('2024-03-01T00:00:00Z')) == google.protobuf.Timestamp");
        assert!(v("timestamp('2024-13-01T00:00:00Z')").is_err());
        assert!(v("duration('5x')").is_err());
        assert!(v("timestamp('9999-12-31T23:59:59Z') + duration('1s')").is_err());
    }

    #[test]
    fn quantities() {
        t("quantity('1Gi').isGreaterThan(quantity('1G'))");
        t("quantity('500m').compareTo(quantity('0.5')) == 0");
        t("quantity('1.5Gi').asInteger() == 1610612736");
        t("!quantity('1.5').isInteger() && quantity('2k').isInteger()");
        t("quantity('100Mi').add(quantity('100Mi')) == quantity('200Mi')");
        t("string(quantity('1.5Gi')) == '1536Mi'");
        t("string(quantity('0.5')) == '500m' && string(quantity('1000')) == '1k'");
        t("string(quantity('1500')) == '1500' && string(quantity('1e3')) == '1e3'");
        t("quantity('2').sub(1).asInteger() == 1 && quantity('-3').sign() == -1");
        t("quantity('1').asApproximateFloat() == 1.0");
        t("isQuantity('1Ki') && !isQuantity('1KiB') && !isQuantity('')");
        assert!(v("quantity('1.5').asInteger()").is_err());
    }

    #[test]
    fn url_ip_cidr() {
        t("url('https://example.com:8080/a/b?x=1&x=2&y=').getScheme() == 'https'");
        t("url('https://example.com:8080/a/b').getHost() == 'example.com:8080'");
        t("url('https://example.com:8080/a/b').getHostname() == 'example.com'");
        t("url('https://example.com:8080/a/b').getPort() == '8080'");
        t("url('https://[::1]:80/').getHostname() == '::1'");
        t("url('https://e.com/a%20b').getEscapedPath() == '/a%20b'");
        t("url('https://e.com/?x=1&x=2&y=a+b').getQuery() == {'x': ['1', '2'], 'y': ['a b']}");
        t("url('/just/a/path').getHost() == '' && isURL('/x') && !isURL('relative/path')");
        t("ip('10.0.0.1').family() == 4 && ip('::1').family() == 6");
        t("ip('127.0.0.1').isLoopback() && ip('0.0.0.0').isUnspecified()");
        t("ip('169.254.1.1').isLinkLocalUnicast() && ip('fe80::1').isLinkLocalUnicast()");
        t("ip('8.8.8.8').isGlobalUnicast() && !ip('127.0.0.1').isGlobalUnicast()");
        t("ip('224.0.0.1').isLinkLocalMulticast()");
        t("cidr('10.0.0.0/8').containsIP(ip('10.1.2.3')) && cidr('10.0.0.0/8').containsIP('10.1.2.3')");
        t("!cidr('10.0.0.0/8').containsIP('11.0.0.1') && !cidr('10.0.0.0/8').containsIP('::1')");
        t("cidr('10.0.0.0/8').containsCIDR('10.1.0.0/16') && !cidr('10.1.0.0/16').containsCIDR('10.0.0.0/8')");
        t("cidr('192.168.1.5/24').masked() == cidr('192.168.1.0/24') && cidr('192.168.1.5/24').ip() == ip('192.168.1.5')");
        t("cidr('2001:db8::/32').prefixLength() == 32 && string(cidr('10.0.0.0/8')) == '10.0.0.0/8'");
        t("isIP('1.2.3.4') && !isIP('1.2.3') && !isIP('::ffff:1.2.3.4') && isCIDR('::/0') && !isCIDR('1.2.3.4/33')");
    }

    #[test]
    fn optionals() {
        let p = compile_with("self.?a.?b.orValue(5)", &["self"]).unwrap();
        let r = |j: &str| {
            run(
                &p,
                vec![("self".into(), Val::from_json(&Json::parse(j).unwrap()))],
                &Opts::default(),
            )
            .unwrap()
            .0
        };
        assert_eq!(r(r#"{"a":{"b":2}}"#), Val::Int(2));
        assert_eq!(r(r#"{"a":{}}"#), Val::Int(5));
        assert_eq!(r(r#"{}"#), Val::Int(5));
        t("optional.of(1).hasValue() && !optional.none().hasValue()");
        t("optional.none().or(optional.of(2)).value() == 2");
        t("optional.ofNonZeroValue('').orValue('d') == 'd'");
        t("optional.of(3).optMap(x, x * 2).value() == 6");
        t("[1, ?optional.none(), ?optional.of(2)] == [1, 2]");
        t("{'a': 1, ?'b': optional.none()} == {'a': 1}");
        t("{'k': 1}[?'k'].value() == 1 && !{'k': 1}[?'x'].hasValue()");
        t("[1, 2][?5].orValue(0) == 0");
        assert!(v("optional.none().value()")
            .unwrap_err()
            .contains("dereference"));
    }

    #[test]
    fn misc_semantics() {
        t("1 == 1u && 1 == 1.0 && 1u < 2 && -1 < 0u");
        t("b'abc' == bytes('abc') && size(b'\\x00\\x01') == 2");
        t("string(b'hi') == 'hi'");
        t("'\\u00e9' == 'é' && r'\\n' == '\\\\n'");
        t("'''multi\nline'''.contains('\\n')");
        t("type(1) == int && type('a') == string && type([]) == list && type({}) == map");
        t("dyn(1) == 1 && int('42') == 42 && uint(3) == 3u && bool('true')");
        t("-9223372036854775808 < 0");
        t("[1, 2] + [3] == [1, 2, 3] && 'a' + 'b' == 'ab'");
        t("{'a': [1, {'b': true}]}.a[1].b");
        assert!(v("9223372036854775807 + 1")
            .unwrap_err()
            .contains("overflow"));
        assert!(v("{'a': 1, 'a': 2}").is_err());
        assert!(v("[1][5]").unwrap_err().contains("out of range"));
        assert!(v("'a' < 1").is_err());
        // 注释
        t("true // 结尾的注释");
        // 嵌套太深
        let deep = format!("{}1{}", "(".repeat(200), ")".repeat(200));
        assert!(compile(&deep).unwrap_err().contains("recursion"));
    }

    #[test]
    fn cost_limit() {
        let p = compile_with(
            "lists.range(2000).all(x, lists.range(2000).all(y, x + y >= 0))",
            &[],
        )
        .unwrap();
        let e = run(&p, vec![], &Opts::default()).unwrap_err();
        assert_eq!(e, COST_EXCEEDED);
        // && / || 不吞掉代价超限
        let p = compile_with(
            "true || lists.range(2000).all(x, lists.range(2000).all(y, x >= 0))",
            &[],
        )
        .unwrap();
        assert_eq!(
            run(&p, vec![], &Opts::default()).unwrap().0,
            Val::Bool(true)
        );
        let p = compile_with(
            "lists.range(2000).all(x, lists.range(2000).all(y, x >= 0)) || true",
            &[],
        )
        .unwrap();
        assert_eq!(
            run(&p, vec![], &Opts::default()).unwrap_err(),
            COST_EXCEEDED
        );
        let p = compile_with("[1, 2, 3].all(x, x > 0)", &[]).unwrap();
        let (_, c) = run(&p, vec![], &Opts::default()).unwrap();
        assert!(c > 3 && c < 50, "{c}");
    }

    #[test]
    fn static_estimate_and_fields() {
        let sch = Json::parse(
            r#"{"type":"object","properties":{
                "names":{"type":"array","items":{"type":"string"}},
                "small":{"type":"array","maxItems":10,"items":{"type":"string","maxLength":20}},
                "n":{"type":"integer"},
                "meta":{"type":"object","x-kubernetes-preserve-unknown-fields":true},
                "m":{"type":"object","additionalProperties":{"type":"string"}}}}"#,
        )
        .unwrap();
        let shape = Shape::of(&sch);
        let est = |r: &str| {
            estimate(
                &compile(r)?,
                &[("self", shape.clone()), ("oldSelf", shape.clone())],
            )
        };
        assert!(
            est("self.small.all(x, self.small.all(y, x != y || x == y))").unwrap()
                < RULE_COST_LIMIT
        );
        let big = est("self.names.all(x, self.names.all(y, x == y))").unwrap();
        assert!(big > RULE_COST_LIMIT, "{big}");
        assert!(over_budget(big, RULE_COST_LIMIT).contains("exceeds budget by factor of"));
        assert!(est("self.names.all(x, x.size() < 10)").unwrap() < RULE_COST_LIMIT);
        assert_eq!(est("self.nope == 1").unwrap_err(), "undefined field 'nope'");
        assert!(est("has(self.nope)")
            .unwrap_err()
            .contains("undefined field"));
        assert!(est("self.meta.anything == 1").is_ok());
        assert!(est("self.m.anything == 'x'").is_ok());
        assert!(est("self.n == 'x'")
            .unwrap_err()
            .contains("no matching overload for '_==_' applied to '(int, string)'"));
        assert!(est("self.n == 1.0").is_ok());
        assert!(est("self.small.exists(s, s.foo == 1)")
            .unwrap_err()
            .contains("does not support field selection"));
    }

    #[test]
    fn schema_typed_values() {
        let sch = Json::parse(
            r#"{"type":"object","properties":{"t":{"type":"string","format":"date-time"},
               "d":{"type":"string","format":"duration"},"x":{"type":"number"}}}"#,
        )
        .unwrap();
        let obj = Json::parse(r#"{"t":"2024-01-01T00:00:00Z","d":"1h","x":2}"#).unwrap();
        let v = Val::from_json_schema(&obj, Some(&sch));
        let p = compile_with(
            "self.t + self.d == timestamp('2024-01-01T01:00:00Z') && type(self.x) == double",
            &["self"],
        )
        .unwrap();
        assert_eq!(
            run(&p, vec![("self".into(), v)], &Opts::default())
                .unwrap()
                .0,
            Val::Bool(true)
        );
    }

    #[test]
    fn authorizer() {
        let f = |r: &AuthzReq| -> Result<(bool, String), String> {
            if r.verb == "boom" {
                return Err("authorizer failed".into());
            }
            Ok((
                r.resource == "deployments" && r.namespace == "ns1" && r.verb == "update",
                format!("checked {}/{}", r.group, r.resource),
            ))
        };
        let opts = Opts {
            cost_limit: 10 * PER_CALL_LIMIT,
            authz: Some(&f),
        };
        let root = Val::Authz(Box::new(Authz::Root {
            sa: None,
            request: Some(AuthzReq {
                group: "apps".into(),
                resource: "deployments".into(),
                namespace: "ns1".into(),
                ..Default::default()
            }),
        }));
        let go = |e: &str| {
            let p = compile_with(e, &["authorizer"]).unwrap();
            run(&p, vec![("authorizer".into(), root.clone())], &opts).map(|x| x.0)
        };
        assert_eq!(
            go("authorizer.group('apps').resource('deployments').namespace('ns1').check('update').allowed()"),
            Ok(Val::Bool(true))
        );
        assert_eq!(
            go("authorizer.group('apps').resource('deployments').namespace('ns2').check('update').allowed()"),
            Ok(Val::Bool(false))
        );
        assert_eq!(
            go("authorizer.requestResource.check('update').allowed()"),
            Ok(Val::Bool(true))
        );
        assert_eq!(
            go("authorizer.requestResource.check('update').reason()"),
            Ok(Val::Str("checked apps/deployments".into()))
        );
        assert_eq!(
            go("authorizer.requestResource.check('boom').errored()"),
            Ok(Val::Bool(true))
        );
        assert_eq!(
            go("authorizer.path('/healthz').check('get').allowed()"),
            Ok(Val::Bool(false))
        );
    }
}
