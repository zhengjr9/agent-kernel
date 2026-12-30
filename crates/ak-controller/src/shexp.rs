//! 内置 shell（`shell.rs`）的展开和几个纯计算的内置命令：
//!
//! - 参数展开：`${#X}`、`${X:-默认}` / `${X-默认}`、`${X:+替换}` / `${X+替换}`、`${X:?消息}` / `${X?消息}`、
//!   `${X#模式}` / `${X##模式}`、`${X%模式}` / `${X%%模式}`（模式里 `*`、`?`、`[…]`），
//!   `${X:偏移}` / `${X:偏移:长度}`；默认值、替换值里可以再有 `$Y`、`${…}`、`$((…))`；
//! - 算术展开 `$((…))`：64 位整数，`+ - * / % **`、`<< >>`、`< <= > >= == !=`、`& ^ |`、`&& ||`、`!`、`~`、
//!   `? :`、括号，十进制和 `0x` 十六进制；变量直接写名字（`$((n + 1))`、`$((n+1))`），没设的是 0；
//! - `test` / `[ … ]`：`-z -n = != ==`、`-eq -ne -lt -le -gt -ge`、`! ( ) -a -o`，文件的 `-e -f -d -s`；
//! - `printf`：`%s %d %i %u %x %X %o %c %b %%`，标志 `-` `0` `+` 空格、宽度、精度，`\n \t \\ \0NNN` 转义，
//!   参数比格式多时格式重复用。
//!
//! `${X:=默认}` 这样会赋值的展开不支持（展开时不改变量），会报错。
use std::cmp::Ordering;

/// 一个 `${…}` 里面的东西（不含花括号）或 `((…))` 算术展开 → 值。`get` 取变量（没有的是空串）。
pub fn expand(expr: &str, get: &dyn Fn(&str) -> String) -> Result<String, String> {
    if let Some(a) = expr.strip_prefix("((") {
        return arith(a, get).map(|v| v.to_string());
    }
    if expr == "~" {
        let h = get("HOME");
        return Ok(if h.is_empty() { "/root".into() } else { h });
    }
    if let Some(name) = expr.strip_prefix('#') {
        if !name.is_empty() && valid_name(name) {
            return Ok(get(name).chars().count().to_string());
        }
    }
    let n = name_len(expr);
    if n == 0 {
        return Err(format!("${{{expr}}}: bad substitution"));
    }
    let (name, rest) = expr.split_at(n);
    let val = get(name);
    let set = is_set(name, get);
    if rest.is_empty() {
        return Ok(val);
    }
    let word = |w: &str| inline(w, get);
    let (colon, op_rest) = match rest.strip_prefix(':') {
        Some(r) => (true, r),
        None => (false, rest),
    };
    // “有值”：带冒号时要非空，不带冒号时设了就算
    let has = if colon { !val.is_empty() } else { set };
    let mut ch = op_rest.chars();
    match ch.next() {
        Some('-') => Ok(if has { val } else { word(ch.as_str())? }),
        Some('+') => Ok(if has {
            word(ch.as_str())?
        } else {
            String::new()
        }),
        Some('?') => {
            if has {
                Ok(val)
            } else {
                let m = word(ch.as_str())?;
                Err(format!(
                    "{name}: {}",
                    if m.is_empty() {
                        "parameter null or not set".to_string()
                    } else {
                        m
                    }
                ))
            }
        }
        Some('=') => Err(format!(
            "${{{expr}}}: assigning expansions are not supported, use {name}=${{{name}:-…}}"
        )),
        _ if colon => {
            // ${X:偏移} / ${X:偏移:长度}
            let (off, len) = match op_rest.split_once(':') {
                Some((o, l)) => (o, Some(l)),
                None => (op_rest, None),
            };
            let chars: Vec<char> = val.chars().collect();
            let off = arith(off, get)?;
            let start = if off < 0 {
                (chars.len() as i64 + off).max(0) as usize
            } else {
                (off as usize).min(chars.len())
            };
            let end = match len {
                None => chars.len(),
                Some(l) => {
                    let l = arith(l, get)?;
                    if l < 0 {
                        ((chars.len() as i64 + l).max(start as i64)) as usize
                    } else {
                        (start + l as usize).min(chars.len())
                    }
                }
            };
            Ok(chars[start..end.max(start)].iter().collect())
        }
        Some('#') => {
            let (long, pat) = match ch.as_str().strip_prefix('#') {
                Some(p) => (true, p),
                None => (false, ch.as_str()),
            };
            let pat = word(pat)?;
            Ok(strip_prefix(&val, &pat, long))
        }
        Some('%') => {
            let (long, pat) = match ch.as_str().strip_prefix('%') {
                Some(p) => (true, p),
                None => (false, ch.as_str()),
            };
            let pat = word(pat)?;
            Ok(strip_suffix(&val, &pat, long))
        }
        _ => Err(format!("${{{expr}}}: bad substitution")),
    }
}

fn valid_name(n: &str) -> bool {
    n.chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        || matches!(n, "?" | "$" | "!" | "#" | "@" | "*")
        || (!n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
}

/// 开头变量名的长度
fn name_len(e: &str) -> usize {
    let mut it = e.char_indices();
    match it.next() {
        Some((_, c)) if c.is_ascii_alphabetic() || c == '_' => e
            .char_indices()
            .find(|(_, c)| !(c.is_ascii_alphanumeric() || *c == '_'))
            .map(|(i, _)| i)
            .unwrap_or(e.len()),
        Some((_, c)) if c.is_ascii_digit() => e
            .char_indices()
            .find(|(_, c)| !c.is_ascii_digit())
            .map(|(i, _)| i)
            .unwrap_or(e.len()),
        Some((_, '?' | '$' | '!' | '#' | '@' | '*')) => 1,
        _ => 0,
    }
}

fn is_set(name: &str, get: &dyn Fn(&str) -> String) -> bool {
    // 特殊参数总是设了的；普通变量按“值非空或者被标记为设了”判断（get 的约定：没设的变量是空串，
    // 设成空串的变量 shell 传 "\u{0}set" 进来问）
    matches!(name, "?" | "$" | "!" | "#" | "0")
        || !get(name).is_empty()
        || get(&format!("\u{0}set:{name}")) == "1"
}

/// 默认值、模式里的 `$X`、`${…}`、`$((…))`
pub fn inline(w: &str, get: &dyn Fn(&str) -> String) -> Result<String, String> {
    let mut out = String::new();
    let cs: Vec<char> = w.chars().collect();
    let mut i = 0;
    while i < cs.len() {
        let c = cs[i];
        if c == '\\' && i + 1 < cs.len() {
            out.push(cs[i + 1]);
            i += 2;
            continue;
        }
        if c != '$' || i + 1 >= cs.len() {
            out.push(c);
            i += 1;
            continue;
        }
        if cs[i + 1] == '{' {
            let mut depth = 1;
            let mut j = i + 2;
            while j < cs.len() && depth > 0 {
                match cs[j] {
                    '{' => depth += 1,
                    '}' => depth -= 1,
                    _ => {}
                }
                j += 1;
            }
            if depth != 0 {
                return Err("bad substitution: missing `}'".into());
            }
            let inner: String = cs[i + 2..j - 1].iter().collect();
            out.push_str(&expand(&inner, get)?);
            i = j;
        } else if cs[i + 1] == '(' && cs.get(i + 2) == Some(&'(') {
            let rest: String = cs[i + 3..].iter().collect();
            let end = arith_end(&rest).ok_or("missing `))'")?;
            out.push_str(&arith(&rest[..end], get)?.to_string());
            i += 3 + rest[..end + 2].chars().count();
        } else {
            let rest: String = cs[i + 1..].iter().collect();
            let n = name_len(&rest);
            if n == 0 {
                out.push('$');
                i += 1;
            } else {
                out.push_str(&get(&rest[..n]));
                i += 1 + rest[..n].chars().count();
            }
        }
    }
    Ok(out)
}

/// `$((` 后面的文本里，配对的 `))` 从哪里开始（字节下标）
pub fn arith_end(s: &str) -> Option<usize> {
    let b = s.as_bytes();
    let mut depth = 0i32;
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'(' => depth += 1,
            b')' if depth == 0 => {
                return (b.get(i + 1) == Some(&b')')).then_some(i);
            }
            b')' => depth -= 1,
            _ => {}
        }
        i += 1;
    }
    None
}

// ------------------------------------------------------------------ 模式

/// sh 的模式匹配：`*`、`?`、`[abc]` / `[a-z]` / `[!x]`，`\` 转义
pub fn glob_match(pat: &str, s: &str) -> bool {
    let p: Vec<char> = pat.chars().collect();
    let t: Vec<char> = s.chars().collect();
    fn class(p: &[char], mut i: usize, c: char) -> Option<(bool, usize)> {
        // p[i] == '['
        i += 1;
        let neg = matches!(p.get(i), Some('!') | Some('^'));
        if neg {
            i += 1;
        }
        let mut hit = false;
        let mut first = true;
        while i < p.len() && (p[i] != ']' || first) {
            first = false;
            if i + 2 < p.len() && p[i + 1] == '-' && p[i + 2] != ']' {
                if p[i] <= c && c <= p[i + 2] {
                    hit = true;
                }
                i += 3;
            } else {
                if p[i] == c {
                    hit = true;
                }
                i += 1;
            }
        }
        (i < p.len()).then_some((hit != neg, i + 1))
    }
    fn m(p: &[char], t: &[char]) -> bool {
        let (mut pi, mut ti) = (0, 0);
        let (mut star, mut mark) = (None, 0);
        while ti < t.len() {
            if pi < p.len() {
                match p[pi] {
                    '*' => {
                        star = Some(pi);
                        mark = ti;
                        pi += 1;
                        continue;
                    }
                    '?' => {
                        pi += 1;
                        ti += 1;
                        continue;
                    }
                    '[' => {
                        if let Some((ok, next)) = class(p, pi, t[ti]) {
                            if ok {
                                pi = next;
                                ti += 1;
                                continue;
                            }
                        } else if t[ti] == '[' {
                            pi += 1;
                            ti += 1;
                            continue;
                        }
                    }
                    '\\' if pi + 1 < p.len() => {
                        if p[pi + 1] == t[ti] {
                            pi += 2;
                            ti += 1;
                            continue;
                        }
                    }
                    c if c == t[ti] => {
                        pi += 1;
                        ti += 1;
                        continue;
                    }
                    _ => {}
                }
            }
            match star {
                Some(sp) => {
                    pi = sp + 1;
                    mark += 1;
                    ti = mark;
                }
                None => return false,
            }
        }
        p[pi..].iter().all(|c| *c == '*')
    }
    m(&p, &t)
}

fn strip_prefix(v: &str, pat: &str, long: bool) -> String {
    let idx: Vec<usize> = v
        .char_indices()
        .map(|(i, _)| i)
        .chain(std::iter::once(v.len()))
        .collect();
    let it: Box<dyn Iterator<Item = &usize>> = if long {
        Box::new(idx.iter().rev())
    } else {
        Box::new(idx.iter())
    };
    for &i in it {
        if glob_match(pat, &v[..i]) {
            return v[i..].to_string();
        }
    }
    v.to_string()
}

fn strip_suffix(v: &str, pat: &str, long: bool) -> String {
    let idx: Vec<usize> = v
        .char_indices()
        .map(|(i, _)| i)
        .chain(std::iter::once(v.len()))
        .collect();
    let it: Box<dyn Iterator<Item = &usize>> = if long {
        Box::new(idx.iter())
    } else {
        Box::new(idx.iter().rev())
    };
    for &i in it {
        if glob_match(pat, &v[i..]) {
            return v[..i].to_string();
        }
    }
    v.to_string()
}

// ------------------------------------------------------------------ 算术

struct Ar<'a> {
    t: Vec<String>,
    i: usize,
    get: &'a dyn Fn(&str) -> String,
}

fn tokens(s: &str) -> Result<Vec<String>, String> {
    let cs: Vec<char> = s.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    const OPS: &[&str] = &[
        "**", "<<", ">>", "<=", ">=", "==", "!=", "&&", "||", "+", "-", "*", "/", "%", "<", ">",
        "&", "^", "|", "!", "~", "(", ")", "?", ":",
    ];
    while i < cs.len() {
        let c = cs[i];
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        if c.is_ascii_alphanumeric() || c == '_' || c == '$' {
            let st = i;
            i += 1;
            while i < cs.len() && (cs[i].is_ascii_alphanumeric() || cs[i] == '_') {
                i += 1;
            }
            out.push(cs[st..i].iter().collect());
            continue;
        }
        let rest: String = cs[i..].iter().take(2).collect();
        match OPS.iter().find(|o| rest.starts_with(**o)) {
            Some(o) => {
                out.push(o.to_string());
                i += o.len();
            }
            None => {
                return Err(format!(
                    "syntax error in expression (error token is \"{c}\")"
                ))
            }
        }
    }
    Ok(out)
}

impl Ar<'_> {
    fn peek(&self) -> Option<&str> {
        self.t.get(self.i).map(String::as_str)
    }
    fn eat(&mut self, op: &str) -> bool {
        if self.peek() == Some(op) {
            self.i += 1;
            true
        } else {
            false
        }
    }
    fn ternary(&mut self) -> Result<i64, String> {
        let c = self.bin(0)?;
        if self.eat("?") {
            let a = self.ternary()?;
            if !self.eat(":") {
                return Err("expected `:' in conditional expression".into());
            }
            let b = self.ternary()?;
            return Ok(if c != 0 { a } else { b });
        }
        Ok(c)
    }
    fn bin(&mut self, level: usize) -> Result<i64, String> {
        const LEVELS: &[&[&str]] = &[
            &["||"],
            &["&&"],
            &["|"],
            &["^"],
            &["&"],
            &["==", "!="],
            &["<", "<=", ">", ">="],
            &["<<", ">>"],
            &["+", "-"],
            &["*", "/", "%"],
        ];
        if level == LEVELS.len() {
            return self.power();
        }
        let mut a = self.bin(level + 1)?;
        while let Some(op) = self.peek().filter(|o| LEVELS[level].contains(o)) {
            let op = op.to_string();
            self.i += 1;
            let b = self.bin(level + 1)?;
            a = match op.as_str() {
                "||" => (a != 0 || b != 0) as i64,
                "&&" => (a != 0 && b != 0) as i64,
                "|" => a | b,
                "^" => a ^ b,
                "&" => a & b,
                "==" => (a == b) as i64,
                "!=" => (a != b) as i64,
                "<" => (a < b) as i64,
                "<=" => (a <= b) as i64,
                ">" => (a > b) as i64,
                ">=" => (a >= b) as i64,
                "<<" => a.wrapping_shl(b as u32),
                ">>" => a.wrapping_shr(b as u32),
                "+" => a.wrapping_add(b),
                "-" => a.wrapping_sub(b),
                "*" => a.wrapping_mul(b),
                "/" | "%" if b == 0 => return Err("division by 0".into()),
                "/" => a.wrapping_div(b),
                _ => a.wrapping_rem(b),
            };
        }
        Ok(a)
    }
    fn power(&mut self) -> Result<i64, String> {
        let a = self.unary()?;
        if self.eat("**") {
            let b = self.power()?;
            if b < 0 {
                return Err("exponent less than 0".into());
            }
            return Ok(a.wrapping_pow(b.min(u32::MAX as i64) as u32));
        }
        Ok(a)
    }
    fn unary(&mut self) -> Result<i64, String> {
        if self.eat("-") {
            return Ok(self.unary()?.wrapping_neg());
        }
        if self.eat("+") {
            return self.unary();
        }
        if self.eat("!") {
            return Ok((self.unary()? == 0) as i64);
        }
        if self.eat("~") {
            return Ok(!self.unary()?);
        }
        if self.eat("(") {
            let v = self.ternary()?;
            if !self.eat(")") {
                return Err("missing `)'".into());
            }
            return Ok(v);
        }
        let Some(t) = self.peek().map(String::from) else {
            return Err("syntax error: operand expected".into());
        };
        self.i += 1;
        num(&t, self.get, 0)
    }
}

fn num(t: &str, get: &dyn Fn(&str) -> String, depth: u32) -> Result<i64, String> {
    let t = t.strip_prefix('$').unwrap_or(t);
    if t.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        if let Some(h) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
            return i64::from_str_radix(h, 16).map_err(|_| format!("{t}: invalid number"));
        }
        if t.len() > 1 && t.starts_with('0') {
            return i64::from_str_radix(&t[1..], 8)
                .map_err(|_| format!("{t}: invalid octal number"));
        }
        return t.parse().map_err(|_| format!("{t}: invalid number"));
    }
    // 变量：值本身又可以是表达式（和 bash 一样），没设的是 0
    let v = get(t);
    let v = v.trim();
    if v.is_empty() {
        return Ok(0);
    }
    if depth > 8 {
        return Err(format!("{t}: expression recursion level exceeded"));
    }
    if let Ok(n) = v.parse() {
        return Ok(n);
    }
    let mut a = Ar {
        t: tokens(v)?,
        i: 0,
        get,
    };
    let r = a.ternary()?;
    let _ = depth;
    Ok(r)
}

pub fn arith(s: &str, get: &dyn Fn(&str) -> String) -> Result<i64, String> {
    // 里面的 $X / ${X} 先展开
    let s = inline(s, get)?;
    let mut a = Ar {
        t: tokens(&s)?,
        i: 0,
        get,
    };
    if a.t.is_empty() {
        return Ok(0);
    }
    let v = a.ternary()?;
    if a.i != a.t.len() {
        return Err(format!(
            "syntax error in expression (error token is \"{}\")",
            a.t[a.i]
        ));
    }
    Ok(v)
}

// ------------------------------------------------------------------ test

/// 文件信息：(是不是目录, 大小)；None 是不存在
pub type Stat<'a> = &'a dyn Fn(&str) -> Option<(bool, usize)>;

pub fn test(args: &[&str], stat: Stat) -> Result<bool, String> {
    if args.is_empty() {
        return Ok(false);
    }
    let mut t = T {
        a: args,
        i: 0,
        stat,
    };
    let v = t.or()?;
    if t.i != args.len() {
        return Err(format!("test: {}: unexpected argument", args[t.i]));
    }
    Ok(v)
}

struct T<'a, 'b> {
    a: &'a [&'a str],
    i: usize,
    stat: Stat<'b>,
}

impl T<'_, '_> {
    fn or(&mut self) -> Result<bool, String> {
        let mut v = self.and()?;
        while self.a.get(self.i) == Some(&"-o") {
            self.i += 1;
            let w = self.and()?;
            v = v || w;
        }
        Ok(v)
    }
    fn and(&mut self) -> Result<bool, String> {
        let mut v = self.not()?;
        while self.a.get(self.i) == Some(&"-a") {
            self.i += 1;
            let w = self.not()?;
            v = v && w;
        }
        Ok(v)
    }
    fn not(&mut self) -> Result<bool, String> {
        if self.a.get(self.i) == Some(&"!") && self.a.len() - self.i > 1 {
            self.i += 1;
            return Ok(!self.not()?);
        }
        self.prim()
    }
    fn prim(&mut self) -> Result<bool, String> {
        let a = self.a;
        let i = self.i;
        let Some(&x) = a.get(i) else {
            return Err("test: argument expected".into());
        };
        if x == "(" {
            self.i += 1;
            let v = self.or()?;
            if a.get(self.i) != Some(&")") {
                return Err("test: `)' expected".into());
            }
            self.i += 1;
            return Ok(v);
        }
        // 二元
        if let (Some(op), Some(&y)) = (a.get(i + 1), a.get(i + 2)) {
            let int = |s: &str| -> Result<i64, String> {
                s.trim()
                    .parse()
                    .map_err(|_| format!("test: {s}: integer expression expected"))
            };
            let r = match *op {
                "=" | "==" => Some(x == y),
                "!=" => Some(x != y),
                "<" => Some(x < y),
                ">" => Some(x > y),
                "-eq" => Some(int(x)? == int(y)?),
                "-ne" => Some(int(x)? != int(y)?),
                "-lt" => Some(int(x)?.cmp(&int(y)?) == Ordering::Less),
                "-le" => Some(int(x)? <= int(y)?),
                "-gt" => Some(int(x)? > int(y)?),
                "-ge" => Some(int(x)? >= int(y)?),
                _ => None,
            };
            if let Some(r) = r {
                self.i += 3;
                return Ok(r);
            }
        }
        // 一元
        if let Some(&y) = a.get(i + 1) {
            let r = match x {
                "-z" => Some(y.is_empty()),
                "-n" => Some(!y.is_empty()),
                "-e" => Some((self.stat)(y).is_some()),
                "-f" => Some((self.stat)(y).is_some_and(|(d, _)| !d)),
                "-d" => Some((self.stat)(y).is_some_and(|(d, _)| d)),
                "-s" => Some((self.stat)(y).is_some_and(|(_, n)| n > 0)),
                "-r" | "-w" => Some((self.stat)(y).is_some()),
                _ => None,
            };
            if let Some(r) = r {
                self.i += 2;
                return Ok(r);
            }
            if x.starts_with('-') && x.len() == 2 && !matches!(a.get(i + 2), Some(_)) {
                return Err(format!("test: {x}: unary operator expected"));
            }
        }
        self.i += 1;
        Ok(!x.is_empty())
    }
}

// ------------------------------------------------------------------ printf

fn escapes(s: &str, stop_at_c: bool) -> (String, bool) {
    let mut out = String::new();
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match it.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('a') => out.push('\x07'),
            Some('b') => out.push('\x08'),
            Some('f') => out.push('\x0c'),
            Some('v') => out.push('\x0b'),
            Some('e') => out.push('\x1b'),
            Some('\\') => out.push('\\'),
            Some('c') if stop_at_c => return (out, true),
            Some('0') => {
                let mut v = 0u32;
                for _ in 0..3 {
                    match it.peek().and_then(|c| c.to_digit(8)) {
                        Some(d) => {
                            v = v * 8 + d;
                            it.next();
                        }
                        None => break,
                    }
                }
                out.push(char::from_u32(v).unwrap_or('\0'));
            }
            Some(o) => {
                out.push('\\');
                out.push(o);
            }
            None => out.push('\\'),
        }
    }
    (out, false)
}

fn pad(s: String, left: bool, zero: bool, width: usize) -> String {
    let n = s.chars().count();
    if n >= width {
        return s;
    }
    let fill = width - n;
    if left {
        format!("{s}{}", " ".repeat(fill))
    } else if zero {
        let (sign, digits) = match s.strip_prefix('-') {
            Some(d) => ("-", d.to_string()),
            None => ("", s),
        };
        format!("{sign}{}{digits}", "0".repeat(fill))
    } else {
        format!("{}{s}", " ".repeat(fill))
    }
}

pub fn printf(fmt: &str, args: &[&str]) -> Result<String, String> {
    let mut out = String::new();
    let mut ai = 0;
    let fc: Vec<char> = fmt.chars().collect();
    loop {
        let mut used = false;
        let mut i = 0;
        let mut lit = String::new();
        while i < fc.len() {
            if fc[i] != '%' {
                lit.push(fc[i]);
                i += 1;
                continue;
            }
            out.push_str(&escapes(&std::mem::take(&mut lit), false).0);
            i += 1;
            if fc.get(i) == Some(&'%') {
                out.push('%');
                i += 1;
                continue;
            }
            let (mut left, mut zero, mut plus, mut space) = (false, false, false, false);
            while let Some(&f) = fc.get(i) {
                match f {
                    '-' => left = true,
                    '0' => zero = true,
                    '+' => plus = true,
                    ' ' => space = true,
                    _ => break,
                }
                i += 1;
            }
            let mut width = String::new();
            while let Some(d) = fc.get(i).filter(|c| c.is_ascii_digit()) {
                width.push(*d);
                i += 1;
            }
            let mut prec: Option<usize> = None;
            if fc.get(i) == Some(&'.') {
                i += 1;
                let mut p = String::new();
                while let Some(d) = fc.get(i).filter(|c| c.is_ascii_digit()) {
                    p.push(*d);
                    i += 1;
                }
                prec = Some(p.parse().unwrap_or(0));
            }
            let width: usize = width.parse().unwrap_or(0);
            let conv = *fc.get(i).ok_or("printf: missing format character")?;
            i += 1;
            let arg = args.get(ai).copied();
            if arg.is_some() {
                used = true;
            }
            ai += 1;
            let a = arg.unwrap_or("");
            let int = |a: &str| -> Result<i64, String> {
                if a.is_empty() {
                    return Ok(0);
                }
                if let Some(c) = a.strip_prefix('\'').or_else(|| a.strip_prefix('"')) {
                    return Ok(c.chars().next().map(|c| c as i64).unwrap_or(0));
                }
                a.trim()
                    .parse()
                    .or_else(|_| num(a.trim(), &|_| String::new(), 0))
                    .map_err(|_| format!("printf: {a}: invalid number"))
            };
            let s = match conv {
                's' => {
                    let mut s = a.to_string();
                    if let Some(p) = prec {
                        s = s.chars().take(p).collect();
                    }
                    s
                }
                'b' => {
                    let (s, stop) = escapes(a, true);
                    if stop {
                        out.push_str(&pad(s, left, false, width));
                        return Ok(out);
                    }
                    s
                }
                'c' => a.chars().next().map(String::from).unwrap_or_default(),
                'd' | 'i' => {
                    let v = int(a)?;
                    let mut s = v.to_string();
                    if let Some(p) = prec {
                        let digits = s.trim_start_matches('-');
                        if digits.len() < p {
                            s = format!(
                                "{}{}{digits}",
                                if v < 0 { "-" } else { "" },
                                "0".repeat(p - digits.len())
                            );
                        }
                    }
                    if v >= 0 && plus {
                        s = format!("+{s}");
                    } else if v >= 0 && space {
                        s = format!(" {s}");
                    }
                    s
                }
                'u' => (int(a)? as u64).to_string(),
                'x' => format!("{:x}", int(a)?),
                'X' => format!("{:X}", int(a)?),
                'o' => format!("{:o}", int(a)?),
                o => return Err(format!("printf: %{o}: invalid conversion specification")),
            };
            out.push_str(&pad(s, left, zero && !left && conv != 's', width));
        }
        out.push_str(&escapes(&lit, false).0);
        // 参数没用完：格式再来一遍
        if !used || ai >= args.len() {
            break;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(k: &str) -> String {
        match k {
            "A" => "hello.tar.gz".into(),
            "N" => "7".into(),
            "E" => String::new(),
            "\u{0}set:E" => "1".into(),
            "HOME" => "/home/me".into(),
            "X" => "N*2".into(),
            _ => String::new(),
        }
    }

    #[test]
    fn parameters() {
        let e = |s: &str| expand(s, &env);
        assert_eq!(e("A").unwrap(), "hello.tar.gz");
        assert_eq!(e("#A").unwrap(), "12");
        assert_eq!(e("U:-dflt").unwrap(), "dflt");
        assert_eq!(e("E:-dflt").unwrap(), "dflt");
        assert_eq!(e("E-dflt").unwrap(), "");
        assert_eq!(e("U-$N").unwrap(), "7");
        assert_eq!(e("U:-${A%%.*}").unwrap(), "hello");
        assert_eq!(e("N:+set").unwrap(), "set");
        assert_eq!(e("U:+set").unwrap(), "");
        assert!(e("U:?missing").unwrap_err().contains("U: missing"));
        assert_eq!(e("A#*.").unwrap(), "tar.gz");
        assert_eq!(e("A##*.").unwrap(), "gz");
        assert_eq!(e("A%.*").unwrap(), "hello.tar");
        assert_eq!(e("A%%.*").unwrap(), "hello");
        assert_eq!(e("A:0:5").unwrap(), "hello");
        assert_eq!(e("A:6").unwrap(), "tar.gz");
        assert_eq!(e("A: -2").unwrap(), "gz");
        assert_eq!(e("~").unwrap(), "/home/me");
        assert!(e("U:=x").is_err());
        assert!(e("1bad").is_err());
        assert!(e("-x").is_err());
    }

    #[test]
    fn arithmetic() {
        let a = |s: &str| arith(s, &env);
        assert_eq!(a("1 + 2 * 3").unwrap(), 7);
        assert_eq!(a("(1 + 2) * 3").unwrap(), 9);
        assert_eq!(a("N * 2 + $N").unwrap(), 21);
        assert_eq!(a("2 ** 10").unwrap(), 1024);
        assert_eq!(a("N > 5 && N < 10").unwrap(), 1);
        assert_eq!(a("N % 4 == 3 ? 100 : 200").unwrap(), 100);
        assert_eq!(a("0x10 + 010").unwrap(), 24);
        assert_eq!(a("-N + ~0").unwrap(), -8);
        assert_eq!(a("1 << 4 | 1").unwrap(), 17);
        assert_eq!(a("UNSET + 1").unwrap(), 1);
        assert_eq!(a("X + 1").unwrap(), 15);
        assert!(a("1 / 0").is_err());
        assert!(a("1 +").is_err());
        assert_eq!(arith_end("1+(2*3))) rest"), Some(7));
        assert_eq!(inline("n=$((N+1)) ${A%%.*}", &env).unwrap(), "n=8 hello");
    }

    #[test]
    fn tests_and_printf() {
        let stat = |p: &str| match p {
            "/d" => Some((true, 0)),
            "/f" => Some((false, 3)),
            "/empty" => Some((false, 0)),
            _ => None,
        };
        let t = |a: &[&str]| test(a, &stat).unwrap();
        assert!(t(&["-z", ""]) && t(&["-n", "x"]) && t(&["a", "=", "a"]) && t(&["a", "!=", "b"]));
        assert!(t(&["3", "-lt", "10"]) && !t(&["3", "-gt", "10"]));
        assert!(t(&["-d", "/d"]) && t(&["-f", "/f"]) && !t(&["-f", "/d"]) && !t(&["-s", "/empty"]));
        assert!(t(&["!", "-e", "/nope"]) && t(&["-e", "/f", "-a", "(", "x", "-o", "", ")"]));
        assert!(t(&["x"]) && !t(&[""]) && !t(&[]));
        assert!(test(&["a", "-eq", "1"], &stat).is_err());
        assert_eq!(
            printf("%s=%d\\n", &["a", "1", "b", "2"]).unwrap(),
            "a=1\nb=2\n"
        );
        assert_eq!(
            printf(
                "[%5s][%-4s][%05d][%.2s][%x]",
                &["ab", "c", "-42", "xyz", "255"]
            )
            .unwrap(),
            "[   ab][c   ][-0042][xy][ff]"
        );
        assert_eq!(
            printf("%b|%c|%%|%+d", &["a\\tb", "xyz", "3"]).unwrap(),
            "a\tb|x|%|+3"
        );
        assert_eq!(printf("no args\\n", &[]).unwrap(), "no args\n");
        assert!(
            glob_match("*.t?t", "a.txt")
                && glob_match("[a-c]*", "beta")
                && !glob_match("[!a]*", "abc")
        );
    }
}
