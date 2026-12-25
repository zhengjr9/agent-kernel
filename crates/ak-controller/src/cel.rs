//! CEL 的一个常用子集，给 CRD 的 `x-kubernetes-validations` 用。
//!
//! 支持：字面量（整数、`u` 结尾的无符号整数、浮点、单双引号和 `r` 原样字符串、true/false/null、
//! 列表 `[…]`、映射 `{k: v}`）、变量 `self` / `oldSelf`（转换规则）、字段 `self.a.b`、下标 `x[i]` / `m["k"]`、
//! 运算 `! - * / % + - < <= > >= == != in && || ?:`（`&&` / `||` 短路，和 CEL 一样一边出错另一边能决定结果时
//! 不算错）、函数和方法 `size`、`has(self.f)`、`startsWith`、`endsWith`、`contains`、`matches`（`regex.rs`）、
//! `lowerAscii`、`upperAscii`、`trim`、`indexOf`、`int()`、`uint()`、`double()`、`string()`、`bool()`、
//! `type()`、`isSorted`、`sum`、`min`、`max`，宏 `all`、`exists`、`exists_one`、`map`、`filter`。
//! 不支持：`timestamp` / `duration`、可选值 `?.`、`quantity` 这类 Kubernetes 扩展库、按 schema 推断的静态类型检查
//! （类型错误在求值时才报）、代价估算（用步数上限代替）。

use crate::json::Json;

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
}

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
    fn type_name(&self) -> &'static str {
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
        }
    }
}

#[derive(Debug, Clone)]
enum Expr {
    Lit(Val),
    Ident(String),
    Field(Box<Expr>, String),
    Index(Box<Expr>, Box<Expr>),
    Call(Option<Box<Expr>>, String, Vec<Expr>),
    Unary(char, Box<Expr>),
    Bin(String, Box<Expr>, Box<Expr>),
    Cond(Box<Expr>, Box<Expr>, Box<Expr>),
    List(Vec<Expr>),
    Map(Vec<(Expr, Expr)>),
}

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Num(String),
    Str(String),
    Id(String),
    Op(String),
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
        if ch.is_ascii_digit() || (ch == '.' && c.get(i + 1).is_some_and(|d| d.is_ascii_digit())) {
            let st = i;
            if ch == '0' && matches!(c.get(i + 1), Some('x' | 'X')) {
                i += 2;
                while i < c.len() && c[i].is_ascii_hexdigit() {
                    i += 1;
                }
            } else {
                while i < c.len() && (c[i].is_ascii_digit() || c[i] == '.') {
                    i += 1;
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
        let raw = matches!(ch, 'r' | 'R') && matches!(c.get(i + 1), Some('"' | '\''));
        if ch == '"' || ch == '\'' || raw {
            if raw {
                i += 1;
            }
            let q = c[i];
            let triple = c.get(i + 1) == Some(&q) && c.get(i + 2) == Some(&q);
            i += if triple { 3 } else { 1 };
            let mut v = String::new();
            loop {
                let Some(&x) = c.get(i) else {
                    return Err("unterminated string".into());
                };
                if x == q && (!triple || (c.get(i + 1) == Some(&q) && c.get(i + 2) == Some(&q))) {
                    i += if triple { 3 } else { 1 };
                    break;
                }
                if x == '\\' && !raw {
                    let e = *c.get(i + 1).ok_or("bad escape")?;
                    i += 2;
                    v.push(match e {
                        'n' => '\n',
                        't' => '\t',
                        'r' => '\r',
                        '\\' => '\\',
                        '"' => '"',
                        '\'' => '\'',
                        'u' => {
                            let h: String =
                                c.get(i..i + 4).ok_or("bad \\u escape")?.iter().collect();
                            i += 4;
                            char::from_u32(
                                u32::from_str_radix(&h, 16).map_err(|_| "bad \\u escape")?,
                            )
                            .ok_or("bad \\u escape")?
                        }
                        o => return Err(format!("unknown escape \\{o}")),
                    });
                    continue;
                }
                v.push(x);
                i += 1;
            }
            out.push(Tok::Str(v));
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

struct P {
    t: Vec<Tok>,
    i: usize,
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
            Err(format!("expected {o:?}"))
        }
    }
    fn expr(&mut self) -> Result<Expr, String> {
        let c = self.or()?;
        if self.eat("?") {
            let a = self.expr()?;
            self.want(":")?;
            let b = self.expr()?;
            return Ok(Expr::Cond(Box::new(c), Box::new(a), Box::new(b)));
        }
        Ok(c)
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
        if self.eat("!") {
            return Ok(Expr::Unary('!', Box::new(self.unary()?)));
        }
        if self.eat("-") {
            return Ok(Expr::Unary('-', Box::new(self.unary()?)));
        }
        self.member()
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
        let mut e = self.primary()?;
        loop {
            if self.eat(".") {
                let Some(Tok::Id(name)) = self.t.get(self.i).cloned() else {
                    return Err("expected a field name after '.'".into());
                };
                self.i += 1;
                if self.eat("(") {
                    let a = self.args(")")?;
                    e = Expr::Call(Some(Box::new(e)), name, a);
                } else {
                    e = Expr::Field(Box::new(e), name);
                }
            } else if self.eat("[") {
                let ix = self.expr()?;
                self.want("]")?;
                e = Expr::Index(Box::new(e), Box::new(ix));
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
            Tok::Op(o) if o == "[" => Expr::List(self.args("]")?),
            Tok::Op(o) if o == "{" => {
                let mut v = Vec::new();
                if !self.eat("}") {
                    loop {
                        let k = self.expr()?;
                        self.want(":")?;
                        v.push((k, self.expr()?));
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

#[derive(Debug, Clone)]
pub struct Program {
    expr: Expr,
    pub uses_old: bool,
}

/// 编译一条规则。
pub fn compile(src: &str) -> Result<Program, String> {
    let mut p = P { t: lex(src)?, i: 0 };
    let expr = p.expr()?;
    if p.i != p.t.len() {
        return Err(format!(
            "unexpected token after the expression: {:?}",
            p.t[p.i]
        ));
    }
    let uses_old = lex(src)?.iter().any(|t| *t == Tok::Id("oldSelf".into()));
    check_idents(&expr, &mut vec!["self".into(), "oldSelf".into()])?;
    Ok(Program { expr, uses_old })
}

fn check_idents(e: &Expr, scope: &mut Vec<String>) -> Result<(), String> {
    match e {
        Expr::Ident(x) if !scope.contains(x) => Err(format!("undeclared reference to '{x}'")),
        Expr::Ident(_) | Expr::Lit(_) => Ok(()),
        Expr::Field(a, _) | Expr::Unary(_, a) => check_idents(a, scope),
        Expr::Index(a, b) | Expr::Bin(_, a, b) => {
            check_idents(a, scope)?;
            check_idents(b, scope)
        }
        Expr::Cond(a, b, c) => {
            check_idents(a, scope)?;
            check_idents(b, scope)?;
            check_idents(c, scope)
        }
        Expr::List(v) => v.iter().try_for_each(|x| check_idents(x, scope)),
        Expr::Map(v) => v.iter().try_for_each(|(a, b)| {
            check_idents(a, scope)?;
            check_idents(b, scope)
        }),
        Expr::Call(recv, name, args) => {
            if let Some(r) = recv {
                check_idents(r, scope)?;
            }
            let is_macro = recv.is_some()
                && matches!(
                    name.as_str(),
                    "all" | "exists" | "exists_one" | "map" | "filter"
                )
                && args.len() == 2;
            if is_macro {
                let Expr::Ident(v) = &args[0] else {
                    return Err(format!(
                        "{name}() wants a variable name as its first argument"
                    ));
                };
                scope.push(v.clone());
                let r = check_idents(&args[1], scope);
                scope.pop();
                return r;
            }
            if recv.is_none() && name == "has" {
                return match args.as_slice() {
                    [Expr::Field(a, _)] => check_idents(a, scope),
                    _ => Err("has() wants a field selection such as has(self.field)".into()),
                };
            }
            args.iter().try_for_each(|x| check_idents(x, scope))
        }
    }
}

struct Env<'a> {
    vars: Vec<(String, Val)>,
    steps: &'a mut usize,
}

const STEP_LIMIT: usize = 100_000;

fn err<T>(m: impl Into<String>) -> Result<T, String> {
    Err(m.into())
}

fn num(v: &Val) -> Option<f64> {
    match v {
        Val::Int(i) => Some(*i as f64),
        Val::Uint(u) => Some(*u as f64),
        Val::Double(d) => Some(*d),
        _ => None,
    }
}

fn eq(a: &Val, b: &Val) -> bool {
    match (a, b) {
        (Val::List(x), Val::List(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(p, q)| eq(p, q))
        }
        (Val::Map(x), Val::Map(y)) => {
            x.len() == y.len()
                && x.iter()
                    .all(|(k, v)| y.iter().any(|(k2, v2)| eq(k, k2) && eq(v, v2)))
        }
        _ => match (num(a), num(b)) {
            (Some(p), Some(q)) => p == q,
            _ => a == b,
        },
    }
}

fn cmp(a: &Val, b: &Val) -> Result<std::cmp::Ordering, String> {
    use std::cmp::Ordering;
    match (a, b) {
        (Val::Str(x), Val::Str(y)) => Ok(x.cmp(y)),
        (Val::Bool(x), Val::Bool(y)) => Ok(x.cmp(y)),
        (Val::Int(x), Val::Int(y)) => Ok(x.cmp(y)),
        (Val::Uint(x), Val::Uint(y)) => Ok(x.cmp(y)),
        _ => match (num(a), num(b)) {
            (Some(p), Some(q)) => p.partial_cmp(&q).ok_or("NaN comparison".into()),
            _ => Err(format!(
                "no such overload: {} < {}",
                a.type_name(),
                b.type_name()
            )),
        }
        .map(|o: Ordering| o),
    }
}

fn truthy(v: Val, what: &str) -> Result<bool, String> {
    match v {
        Val::Bool(b) => Ok(b),
        o => err(format!("{what} wants a bool, got {}", o.type_name())),
    }
}

fn size(v: &Val) -> Result<i64, String> {
    Ok(match v {
        Val::Str(s) => s.chars().count() as i64,
        Val::List(l) => l.len() as i64,
        Val::Map(m) => m.len() as i64,
        o => return err(format!("no such overload: size({})", o.type_name())),
    })
}

fn field(v: &Val, name: &str) -> Result<Val, String> {
    match v {
        Val::Map(m) => m
            .iter()
            .find(|(k, _)| *k == Val::Str(name.into()))
            .map(|(_, v)| v.clone())
            .ok_or_else(|| format!("no such key: {name}")),
        o => err(format!(
            "type '{}' does not support field selection",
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

    fn eval(&mut self, e: &Expr) -> Result<Val, String> {
        *self.steps += 1;
        if *self.steps > STEP_LIMIT {
            return err("rule is too expensive to evaluate (step limit)");
        }
        match e {
            Expr::Lit(v) => Ok(v.clone()),
            Expr::Ident(x) => self.get(x),
            Expr::Field(a, f) => {
                let v = self.eval(a)?;
                field(&v, f)
            }
            Expr::Index(a, i) => {
                let (v, i) = (self.eval(a)?, self.eval(i)?);
                match (&v, &i) {
                    (Val::List(l), _) => {
                        let n = match i {
                            Val::Int(n) => n,
                            Val::Uint(n) => n as i64,
                            Val::Double(d) if d.fract() == 0.0 => d as i64,
                            _ => return err("list index must be an integer"),
                        };
                        l.get(usize::try_from(n).map_err(|_| "index out of range")?)
                            .cloned()
                            .ok_or_else(|| format!("index out of range: {n}"))
                    }
                    (Val::Map(m), _) => m
                        .iter()
                        .find(|(k, _)| eq(k, &i))
                        .map(|(_, v)| v.clone())
                        .ok_or_else(|| "no such key".to_string()),
                    _ => err(format!(
                        "type '{}' does not support indexing",
                        v.type_name()
                    )),
                }
            }
            Expr::Unary('!', a) => Ok(Val::Bool(!truthy(self.eval(a)?, "!")?)),
            Expr::Unary(_, a) => match self.eval(a)? {
                Val::Int(i) => i
                    .checked_neg()
                    .map(Val::Int)
                    .ok_or("integer overflow".into()),
                Val::Double(d) => Ok(Val::Double(-d)),
                o => err(format!("no such overload: -{}", o.type_name())),
            },
            Expr::Cond(c, a, b) => {
                if truthy(self.eval(c)?, "?:")? {
                    self.eval(a)
                } else {
                    self.eval(b)
                }
            }
            Expr::List(v) => Ok(Val::List(
                v.iter().map(|x| self.eval(x)).collect::<Result<_, _>>()?,
            )),
            Expr::Map(v) => {
                let mut m = Vec::new();
                for (k, x) in v {
                    m.push((self.eval(k)?, self.eval(x)?));
                }
                Ok(Val::Map(m))
            }
            Expr::Bin(op, a, b) => self.bin(op, a, b),
            Expr::Call(recv, name, args) => self.call(recv.as_deref(), name, args),
        }
    }

    fn bin(&mut self, op: &str, a: &Expr, b: &Expr) -> Result<Val, String> {
        if op == "&&" || op == "||" {
            // CEL 的逻辑运算可交换：一边出错、另一边已经能决定结果时不算错
            let want = op == "||";
            let l = self.eval(a).and_then(|v| truthy(v, op));
            if l == Ok(want) {
                return Ok(Val::Bool(want));
            }
            let r = self.eval(b).and_then(|v| truthy(v, op));
            return match (l, r) {
                (_, Ok(x)) if x == want => Ok(Val::Bool(want)),
                (Ok(_), Ok(_)) => Ok(Val::Bool(!want)),
                (Err(e), _) | (_, Err(e)) => Err(e),
            };
        }
        let (l, r) = (self.eval(a)?, self.eval(b)?);
        use std::cmp::Ordering::*;
        Ok(match op {
            "==" => Val::Bool(eq(&l, &r)),
            "!=" => Val::Bool(!eq(&l, &r)),
            "<" => Val::Bool(cmp(&l, &r)? == Less),
            "<=" => Val::Bool(cmp(&l, &r)? != Greater),
            ">" => Val::Bool(cmp(&l, &r)? == Greater),
            ">=" => Val::Bool(cmp(&l, &r)? != Less),
            "in" => Val::Bool(match &r {
                Val::List(v) => v.iter().any(|x| eq(x, &l)),
                Val::Map(m) => m.iter().any(|(k, _)| eq(k, &l)),
                o => return err(format!("no such overload: in {}", o.type_name())),
            }),
            "+" => match (l, r) {
                (Val::Int(x), Val::Int(y)) => Val::Int(x.checked_add(y).ok_or("integer overflow")?),
                (Val::Uint(x), Val::Uint(y)) => {
                    Val::Uint(x.checked_add(y).ok_or("integer overflow")?)
                }
                (Val::Str(x), Val::Str(y)) => Val::Str(x + &y),
                (Val::List(mut x), Val::List(y)) => {
                    x.extend(y);
                    Val::List(x)
                }
                (x, y) => match (num(&x), num(&y)) {
                    (Some(p), Some(q))
                        if matches!(x, Val::Double(_)) || matches!(y, Val::Double(_)) =>
                    {
                        Val::Double(p + q)
                    }
                    _ => {
                        return err(format!(
                            "no such overload: {} + {}",
                            x.type_name(),
                            y.type_name()
                        ))
                    }
                },
            },
            "-" | "*" | "/" | "%" => match (l, r) {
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
                (Val::Uint(x), Val::Uint(y)) => Val::Uint(
                    match op {
                        "-" => x.checked_sub(y),
                        "*" => x.checked_mul(y),
                        "/" => x.checked_div(y),
                        _ => x.checked_rem(y),
                    }
                    .ok_or("integer overflow or division by zero")?,
                ),
                (x, y)
                    if op != "%"
                        && (matches!(x, Val::Double(_)) || matches!(y, Val::Double(_))) =>
                {
                    let (Some(p), Some(q)) = (num(&x), num(&y)) else {
                        return err(format!(
                            "no such overload: {} {op} {}",
                            x.type_name(),
                            y.type_name()
                        ));
                    };
                    Val::Double(match op {
                        "-" => p - q,
                        "*" => p * q,
                        _ => p / q,
                    })
                }
                (x, y) => {
                    return err(format!(
                        "no such overload: {} {op} {}",
                        x.type_name(),
                        y.type_name()
                    ))
                }
            },
            o => return err(format!("unknown operator {o}")),
        })
    }

    fn call(&mut self, recv: Option<&Expr>, name: &str, args: &[Expr]) -> Result<Val, String> {
        // 宏
        if let (Some(r), true) = (
            recv,
            matches!(name, "all" | "exists" | "exists_one" | "map" | "filter"),
        ) {
            let [Expr::Ident(var), body] = args else {
                return err(format!("{name}() wants (variable, expression)"));
            };
            let items: Vec<Val> = match self.eval(r)? {
                Val::List(l) => l,
                Val::Map(m) => m.into_iter().map(|(k, _)| k).collect(),
                o => return err(format!("{name}() is not defined on {}", o.type_name())),
            };
            let mut out = Vec::new();
            let mut count = 0;
            let mut first_err = None;
            for it in items {
                self.vars.push((var.clone(), it.clone()));
                let r = self.eval(body);
                self.vars.pop();
                match name {
                    "map" => out.push(r?),
                    "filter" => {
                        if truthy(r?, "filter")? {
                            out.push(it);
                        }
                    }
                    _ => match r.and_then(|v| truthy(v, name)) {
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
            return match name {
                "map" | "filter" => Ok(Val::List(out)),
                _ => match first_err {
                    Some(e) => Err(e),
                    None => Ok(Val::Bool(match name {
                        "all" => true,
                        "exists" => false,
                        _ => count == 1,
                    })),
                },
            };
        }
        if recv.is_none() && name == "has" {
            let [Expr::Field(a, f)] = args else {
                return err("has() wants a field selection");
            };
            return match self.eval(a)? {
                Val::Map(m) => Ok(Val::Bool(m.iter().any(|(k, _)| *k == Val::Str(f.clone())))),
                o => err(format!("has() is not defined on {}", o.type_name())),
            };
        }
        let mut av = Vec::new();
        if let Some(r) = recv {
            av.push(self.eval(r)?);
        }
        for a in args {
            av.push(self.eval(a)?);
        }
        let s = |i: usize| -> Result<&str, String> {
            match av.get(i) {
                Some(Val::Str(s)) => Ok(s),
                Some(o) => err(format!("{name}() wants a string, got {}", o.type_name())),
                None => err(format!("{name}() is missing an argument")),
            }
        };
        Ok(match (name, av.len()) {
            ("size", 1) => Val::Int(size(&av[0])?),
            ("startsWith", 2) => Val::Bool(s(0)?.starts_with(s(1)?)),
            ("endsWith", 2) => Val::Bool(s(0)?.ends_with(s(1)?)),
            ("contains", 2) => Val::Bool(s(0)?.contains(s(1)?)),
            ("matches", 2) => Val::Bool(crate::regex::Regex::new(s(1)?)?.is_match(s(0)?)?),
            ("lowerAscii", 1) => Val::Str(s(0)?.to_ascii_lowercase()),
            ("upperAscii", 1) => Val::Str(s(0)?.to_ascii_uppercase()),
            ("trim", 1) => Val::Str(s(0)?.trim().to_string()),
            ("indexOf", 2) => Val::Int(
                s(0)?
                    .find(s(1)?)
                    .map(|b| s(0).map(|x| x[..b].chars().count() as i64).unwrap_or(-1))
                    .unwrap_or(-1),
            ),
            ("int", 1) => match &av[0] {
                Val::Int(i) => Val::Int(*i),
                Val::Uint(u) => Val::Int(i64::try_from(*u).map_err(|_| "integer overflow")?),
                Val::Double(d) if d.is_finite() => Val::Int(d.trunc() as i64),
                Val::Str(x) => Val::Int(
                    x.parse()
                        .map_err(|_| format!("cannot convert {x:?} to int"))?,
                ),
                o => return err(format!("no such overload: int({})", o.type_name())),
            },
            ("uint", 1) => match &av[0] {
                Val::Int(i) => Val::Uint(u64::try_from(*i).map_err(|_| "integer overflow")?),
                Val::Uint(u) => Val::Uint(*u),
                Val::Str(x) => Val::Uint(
                    x.parse()
                        .map_err(|_| format!("cannot convert {x:?} to uint"))?,
                ),
                o => return err(format!("no such overload: uint({})", o.type_name())),
            },
            ("double", 1) => match &av[0] {
                Val::Str(x) => Val::Double(
                    x.parse()
                        .map_err(|_| format!("cannot convert {x:?} to double"))?,
                ),
                v => Val::Double(
                    num(v).ok_or(format!("no such overload: double({})", v.type_name()))?,
                ),
            },
            ("string", 1) => Val::Str(match &av[0] {
                Val::Str(x) => x.clone(),
                Val::Int(i) => i.to_string(),
                Val::Uint(u) => u.to_string(),
                Val::Double(d) => d.to_string(),
                Val::Bool(b) => b.to_string(),
                o => return err(format!("no such overload: string({})", o.type_name())),
            }),
            ("bool", 1) => match &av[0] {
                Val::Bool(b) => Val::Bool(*b),
                Val::Str(x) if x == "true" => Val::Bool(true),
                Val::Str(x) if x == "false" => Val::Bool(false),
                o => return err(format!("no such overload: bool({})", o.type_name())),
            },
            ("type", 1) => Val::Type(av[0].type_name().into()),
            ("isSorted", 1) => match &av[0] {
                Val::List(l) => Val::Bool(
                    l.windows(2)
                        .map(|w| cmp(&w[0], &w[1]))
                        .collect::<Result<Vec<_>, _>>()?
                        .iter()
                        .all(|o| *o != std::cmp::Ordering::Greater),
                ),
                o => return err(format!("isSorted() is not defined on {}", o.type_name())),
            },
            ("sum", 1) => match &av[0] {
                Val::List(l) => {
                    let mut acc = Val::Int(0);
                    for x in l {
                        acc = match (acc, x) {
                            (Val::Int(a), Val::Int(b)) => {
                                Val::Int(a.checked_add(*b).ok_or("integer overflow")?)
                            }
                            (a, b) => Val::Double(
                                num(&a).unwrap_or(0.0) + num(b).ok_or("sum() wants numbers")?,
                            ),
                        };
                    }
                    acc
                }
                o => return err(format!("sum() is not defined on {}", o.type_name())),
            },
            ("min" | "max", 1) => match &av[0] {
                Val::List(l) if !l.is_empty() => {
                    let mut best = l[0].clone();
                    for x in &l[1..] {
                        let o = cmp(x, &best)?;
                        if (name == "min" && o == std::cmp::Ordering::Less)
                            || (name == "max" && o == std::cmp::Ordering::Greater)
                        {
                            best = x.clone();
                        }
                    }
                    best
                }
                _ => return err(format!("{name}() wants a non-empty list")),
            },
            _ => {
                return err(format!(
                    "found no matching overload for '{name}' with {} argument(s)",
                    av.len()
                ))
            }
        })
    }
}

/// 求值：规则必须得出 bool。`old` 是转换规则的 `oldSelf`。
pub fn eval(p: &Program, this: &Json, old: Option<&Json>) -> Result<bool, String> {
    let mut steps = 0;
    let mut env = Env {
        vars: vec![("self".into(), Val::from_json(this))],
        steps: &mut steps,
    };
    if let Some(o) = old {
        env.vars.push(("oldSelf".into(), Val::from_json(o)));
    }
    match env.eval(&p.expr)? {
        Val::Bool(b) => Ok(b),
        o => err(format!(
            "rule did not evaluate to a bool (got {})",
            o.type_name()
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(rule: &str, this: &str) -> Result<bool, String> {
        eval(&compile(rule)?, &Json::parse(this).unwrap(), None)
    }

    #[test]
    fn common_rules() {
        let o = r#"{"replicas":3,"maxReplicas":5,"name":"web-1","tags":["a","b"],"env":[{"name":"A","value":"1"}],"opt":null}"#;
        assert_eq!(run("self.replicas <= self.maxReplicas", o), Ok(true));
        assert_eq!(run("self.replicas > self.maxReplicas", o), Ok(false));
        assert_eq!(
            run("self.name.startsWith('web') && size(self.name) < 10", o),
            Ok(true)
        );
        assert_eq!(run("self.name.matches('^[a-z]+-[0-9]+$')", o), Ok(true));
        assert_eq!(run("has(self.missing) || self.replicas == 3", o), Ok(true));
        assert_eq!(run("!has(self.missing)", o), Ok(true));
        assert_eq!(run("self.tags.all(t, t in ['a', 'b', 'c'])", o), Ok(true));
        assert_eq!(
            run("self.env.exists(e, e.name == 'A' && e.value == '1')", o),
            Ok(true)
        );
        assert_eq!(run("self.tags.exists_one(t, t == 'a')", o), Ok(true));
        assert_eq!(run("self.env.map(e, e.name) == ['A']", o), Ok(true));
        assert_eq!(run("size(self.tags.filter(t, t != 'a')) == 1", o), Ok(true));
        assert_eq!(run("self.replicas % 2 == 1 ? true : false", o), Ok(true));
        assert_eq!(run("double(self.replicas) / 2.0 == 1.5", o), Ok(true));
        assert_eq!(run("'k' in {'k': 1}", o), Ok(true));
        assert_eq!(
            run("[1, 2, 3].isSorted() && [3, 1].sum() == 4", o),
            Ok(true)
        );
        assert_eq!(run("type(self.name) == type('x')", o), Ok(true));
        // 缺的字段：求值出错；|| 的另一边是 true 时不算错
        assert!(run("self.missing == 1", o)
            .unwrap_err()
            .contains("no such key"));
        assert_eq!(run("self.missing == 1 || true", o), Ok(true));
        assert!(run("self.replicas", o).is_err());
        assert!(run("1 / 0 == 0", o).is_err());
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
    }
}
