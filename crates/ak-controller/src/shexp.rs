//! 内置 shell（`shell.rs`）的展开和几个纯计算的内置命令：
//!
//! - 参数展开：`${#X}`、`${X:-默认}` / `${X-默认}`、`${X:=默认}` / `${X=默认}`（没值时赋上）、
//!   `${X:+替换}` / `${X+替换}`、`${X:?消息}` / `${X?消息}`、`${X#模式}` / `${X##模式}`、
//!   `${X%模式}` / `${X%%模式}`、`${X/模式/替换}` / `${X//模式/替换}` / `${X/#模式/替换}` / `${X/%模式/替换}`、
//!   `${X^^}` / `${X,,}` / `${X^}` / `${X,}`（大小写）、`${X:偏移}` / `${X:偏移:长度}`；
//!   默认值、模式、替换里可以再有引号、`$Y`、`${…}`、`$((…))`、`$(…)` 和反引号；
//! - 算术展开 `$((…))`：64 位整数，C 的运算符和优先级，包括赋值 `= += -= *= /= %= <<= >>= &= ^= |=`、
//!   `++` / `--`（前缀和后缀）、逗号、`**`、`? :`，`&&` `||` `? :` 短路（不走的一边不赋值、不报除以 0）；
//!   十进制、`0x` 十六进制、`0` 开头的八进制；变量直接写名字，没设的是 0，值本身又可以是表达式；
//! - `test` / `[ … ]`：`-z -n = != ==`、`-eq -ne -lt -le -gt -ge`、`! ( ) -a -o`，文件的 `-e -f -d -s`；
//! - `printf`：`%s %d %i %u %x %X %o %c %b %%`，标志 `-` `0` `+` 空格、宽度、精度，`\n \t \\ \0NNN` 转义，
//!   参数比格式多时格式重复用。
//!
//! 变量经 [`Env`] 读写，命令替换也经它跑（这里只管语法和计算）。
use std::cmp::Ordering;

/// 展开时要用到的 shell 状态。
pub trait Env {
    /// 变量或特殊参数的值，没有的是空串
    fn get(&mut self, name: &str) -> String;
    /// 设了没有（设成空串也算设了）
    fn is_set(&mut self, name: &str) -> bool;
    /// 赋值（`${X:=…}`、`$((X += 1))`）
    fn set(&mut self, name: &str, val: &str) -> Result<(), String>;
    /// 命令替换 `$(…)`：跑这段源码，返回它的标准输出（去掉末尾的换行）
    fn subst(&mut self, _src: &str) -> Result<String, String> {
        Err("command substitution is not available here".into())
    }
    /// `set -u`：展开没设的变量是错误
    fn nounset(&self) -> bool {
        false
    }
}

/// 只有变量的环境（测试和不能跑命令的地方用）。
#[derive(Debug, Default, Clone)]
pub struct MapEnv(pub std::collections::BTreeMap<String, String>);

impl Env for MapEnv {
    fn get(&mut self, name: &str) -> String {
        self.0.get(name).cloned().unwrap_or_default()
    }
    fn is_set(&mut self, name: &str) -> bool {
        self.0.contains_key(name)
    }
    fn set(&mut self, name: &str, val: &str) -> Result<(), String> {
        self.0.insert(name.into(), val.into());
        Ok(())
    }
}

/// `get`，`set -u` 时没设的变量报错。
fn get_checked(env: &mut dyn Env, name: &str) -> Result<String, String> {
    if env.nounset() && !special(name) && !env.is_set(name) {
        return Err(format!("{name}: unbound variable"));
    }
    Ok(env.get(name))
}

fn special(name: &str) -> bool {
    matches!(name, "?" | "$" | "!" | "#" | "0" | "@" | "*" | "-")
}

/// 一个 `${…}` 里面的东西（不含花括号）或 `((…))` 算术展开 → 值。
pub fn expand(expr: &str, env: &mut dyn Env) -> Result<String, String> {
    if let Some(a) = expr.strip_prefix("((") {
        return arith(a, env).map(|v| v.to_string());
    }
    if expr == "~" {
        let h = env.get("HOME");
        return Ok(if h.is_empty() { "/root".into() } else { h });
    }
    if let Some(name) = expr.strip_prefix('#') {
        if !name.is_empty() && valid_name(name) {
            return Ok(get_checked(env, name)?.chars().count().to_string());
        }
    }
    let n = name_len(expr);
    if n == 0 {
        return Err(format!("${{{expr}}}: bad substitution"));
    }
    let (name, rest) = expr.split_at(n);
    if rest.is_empty() {
        return get_checked(env, name);
    }
    let val = env.get(name);
    let set = special(name) || env.is_set(name);
    let (colon, op_rest) = match rest.strip_prefix(':') {
        Some(r) => (true, r),
        None => (false, rest),
    };
    // “有值”：带冒号时要非空，不带冒号时设了就算
    let has = if colon { !val.is_empty() } else { set };
    let mut ch = op_rest.chars();
    let op = ch.next();
    let arg = ch.as_str();
    // 不是 :- := :+ :? 的操作要先看变量设了没有（set -u）
    let check = |env: &mut dyn Env| -> Result<(), String> {
        if env.nounset() && !set {
            return Err(format!("{name}: unbound variable"));
        }
        Ok(())
    };
    match op {
        Some('-') => Ok(if has { val } else { inline(arg, env)? }),
        Some('=') => {
            if has {
                return Ok(val);
            }
            if !valid_ident(name) {
                return Err(format!("${name}: cannot assign in this way"));
            }
            let v = inline(arg, env)?;
            env.set(name, &v)?;
            Ok(v)
        }
        Some('+') => Ok(if has {
            inline(arg, env)?
        } else {
            String::new()
        }),
        Some('?') => {
            if has {
                Ok(val)
            } else {
                let m = inline(arg, env)?;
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
        _ if colon => {
            check(env)?;
            // ${X:偏移} / ${X:偏移:长度}
            let (off, len) = match split_top(op_rest, ':') {
                Some((o, l)) => (o, Some(l)),
                None => (op_rest, None),
            };
            let chars: Vec<char> = val.chars().collect();
            let off = arith(off, env)?;
            let start = if off < 0 {
                (chars.len() as i64 + off).max(0) as usize
            } else {
                (off as usize).min(chars.len())
            };
            let end = match len {
                None => chars.len(),
                Some(l) => {
                    let l = arith(l, env)?;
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
            check(env)?;
            let (long, pat) = match arg.strip_prefix('#') {
                Some(p) => (true, p),
                None => (false, arg),
            };
            let pat = inline_pat(pat, env)?;
            Ok(strip_prefix(&val, &pat, long))
        }
        Some('%') => {
            check(env)?;
            let (long, pat) = match arg.strip_prefix('%') {
                Some(p) => (true, p),
                None => (false, arg),
            };
            let pat = inline_pat(pat, env)?;
            Ok(strip_suffix(&val, &pat, long))
        }
        Some('/') => {
            check(env)?;
            // ${X/模式/替换}：// 全部，/# 开头，/% 结尾
            let (mode, body) = match arg.chars().next() {
                Some(c @ ('/' | '#' | '%')) => (c, &arg[1..]),
                _ => (' ', arg),
            };
            let (pat, rep) = match split_top(body, '/') {
                Some((p, r)) => (p, r),
                None => (body, ""),
            };
            let pat = inline_pat(pat, env)?;
            let rep = inline(rep, env)?;
            Ok(replace(&val, &pat, &rep, mode))
        }
        Some(c @ ('^' | ',')) => {
            check(env)?;
            let all = arg.starts_with(c);
            let up = c == '^';
            let conv = |s: &str| {
                if up {
                    s.to_uppercase()
                } else {
                    s.to_lowercase()
                }
            };
            Ok(if all {
                conv(&val)
            } else {
                let mut it = val.chars();
                match it.next() {
                    Some(f) => conv(&f.to_string()) + it.as_str(),
                    None => String::new(),
                }
            })
        }
        _ => Err(format!("${{{expr}}}: bad substitution")),
    }
}

/// 在最外层（不在引号、`${}`、`$()` 里）的第一个 `sep` 处切开。
fn split_top(s: &str, sep: char) -> Option<(&str, &str)> {
    let mut depth = 0i32;
    let mut q: Option<char> = None;
    let mut esc = false;
    for (i, c) in s.char_indices() {
        if esc {
            esc = false;
            continue;
        }
        match (q, c) {
            (_, '\\') if q != Some('\'') => esc = true,
            (Some(x), c) if c == x => q = None,
            (Some(_), _) => {}
            (None, '\'' | '"') => q = Some(c),
            (None, '{' | '(') => depth += 1,
            (None, '}' | ')') => depth -= 1,
            (None, c) if c == sep && depth == 0 => return Some((&s[..i], &s[i + 1..])),
            _ => {}
        }
    }
    None
}

/// 把 `v` 里匹配模式的部分换掉：mode ' ' 第一个，'/' 全部，'#' 开头，'%' 结尾（都是最长匹配）。
fn replace(v: &str, pat: &str, rep: &str, mode: char) -> String {
    let idx: Vec<usize> = v
        .char_indices()
        .map(|(i, _)| i)
        .chain(std::iter::once(v.len()))
        .collect();
    match mode {
        '#' => {
            for &e in idx.iter().rev() {
                if glob_match(pat, &v[..e]) {
                    return format!("{rep}{}", &v[e..]);
                }
            }
            v.to_string()
        }
        '%' => {
            for &s in &idx {
                if glob_match(pat, &v[s..]) {
                    return format!("{}{rep}", &v[..s]);
                }
            }
            v.to_string()
        }
        _ => {
            if pat.is_empty() {
                return v.to_string();
            }
            let mut out = String::new();
            let mut k = 0;
            let mut done = false;
            while k < idx.len() - 1 {
                let s = idx[k];
                let hit = (!done)
                    .then(|| {
                        idx[k + 1..]
                            .iter()
                            .rev()
                            .find(|&&e| glob_match(pat, &v[s..e]))
                            .copied()
                    })
                    .flatten();
                match hit {
                    Some(e) => {
                        out.push_str(rep);
                        k = idx.iter().position(|&x| x == e).unwrap();
                        if mode != '/' {
                            done = true;
                        }
                    }
                    None => {
                        out.push_str(&v[s..idx[k + 1]]);
                        k += 1;
                    }
                }
            }
            out
        }
    }
}

fn valid_ident(n: &str) -> bool {
    n.chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn valid_name(n: &str) -> bool {
    valid_ident(n) || special(n) || (!n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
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
        Some((_, '?' | '$' | '!' | '#' | '@' | '*' | '-')) => 1,
        _ => 0,
    }
}

/// 默认值、替换值里的 `$X`、`${…}`、`$((…))`、`$(…)`、反引号和引号：展开成普通的字符串。
pub fn inline(w: &str, env: &mut dyn Env) -> Result<String, String> {
    inline_mode(w, env, false)
}

/// 同 [`inline`]，结果是模式：引号里的 `* ? [ ] \` 前面加 `\`，不当通配符。
pub fn inline_pat(w: &str, env: &mut dyn Env) -> Result<String, String> {
    inline_mode(w, env, true)
}

fn inline_mode(w: &str, env: &mut dyn Env, pat: bool) -> Result<String, String> {
    let mut out = String::new();
    let cs: Vec<char> = w.chars().collect();
    let lit = |out: &mut String, c: char| {
        if pat && matches!(c, '*' | '?' | '[' | ']' | '\\') {
            out.push('\\');
        }
        out.push(c);
    };
    let mut i = 0;
    let mut dq = false;
    while i < cs.len() {
        let c = cs[i];
        if c == '\\' && i + 1 < cs.len() {
            // 双引号里只有 $ ` " \ 能转义
            if dq && !matches!(cs[i + 1], '$' | '`' | '"' | '\\') {
                lit(&mut out, '\\');
                i += 1;
                continue;
            }
            lit(&mut out, cs[i + 1]);
            i += 2;
            continue;
        }
        if c == '"' {
            dq = !dq;
            i += 1;
            continue;
        }
        if c == '\'' && !dq {
            let end = cs[i + 1..]
                .iter()
                .position(|x| *x == '\'')
                .ok_or("unterminated quote: '")?;
            for &x in &cs[i + 1..i + 1 + end] {
                lit(&mut out, x);
            }
            i += end + 2;
            continue;
        }
        if c == '`' {
            let end = cs[i + 1..]
                .iter()
                .position(|x| *x == '`')
                .ok_or("unterminated `")?;
            let src: String = cs[i + 1..i + 1 + end].iter().collect();
            push_val(&mut out, &env.subst(&src)?, pat && dq);
            i += end + 2;
            continue;
        }
        if c != '$' || i + 1 >= cs.len() {
            if dq {
                lit(&mut out, c);
            } else {
                out.push(c);
            }
            i += 1;
            continue;
        }
        let rest: String = cs[i + 1..].iter().collect();
        if cs[i + 1] == '{' {
            let inner_len = brace_end(&rest[1..]).ok_or("bad substitution: missing `}'")?;
            let inner = &rest[1..1 + inner_len];
            let v = expand(inner, env)?;
            push_val(&mut out, &v, pat && dq);
            i += 2 + inner.chars().count() + 1;
        } else if cs[i + 1] == '(' && cs.get(i + 2) == Some(&'(') {
            let end = arith_end(&rest[2..]).ok_or("missing `))'")?;
            out.push_str(&arith(&rest[2..2 + end], env)?.to_string());
            i += 3 + rest[2..2 + end + 2].chars().count();
        } else if cs[i + 1] == '(' {
            let end = paren_end(&rest[1..]).ok_or("missing `)'")?;
            let v = env.subst(&rest[1..1 + end])?;
            push_val(&mut out, &v, pat && dq);
            i += 2 + rest[1..1 + end].chars().count() + 1;
        } else {
            let n = name_len(&rest);
            if n == 0 {
                out.push('$');
                i += 1;
            } else {
                let v = get_checked(env, &rest[..n])?;
                push_val(&mut out, &v, pat && dq);
                i += 1 + rest[..n].chars().count();
            }
        }
    }
    Ok(out)
}

fn push_val(out: &mut String, v: &str, escape: bool) {
    for c in v.chars() {
        if escape && matches!(c, '*' | '?' | '[' | ']' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
}

/// `{` 后面的文本里配对的 `}` 在哪里（字节下标），跳过引号和嵌套的 `{}`。
pub fn brace_end(s: &str) -> Option<usize> {
    let mut depth = 0i32;
    let mut q: Option<char> = None;
    let mut esc = false;
    for (i, c) in s.char_indices() {
        if esc {
            esc = false;
            continue;
        }
        match (q, c) {
            (Some('\''), '\'') => q = None,
            (Some('\''), _) => {}
            (_, '\\') => esc = true,
            (Some('"'), '"') => q = None,
            (None, '\'' | '"') => q = Some(c),
            (_, '{') => depth += 1,
            (_, '}') if depth == 0 => return Some(i),
            (_, '}') => depth -= 1,
            _ => {}
        }
    }
    None
}

/// `(` 后面的文本里配对的 `)` 在哪里（字节下标），跳过引号。
pub fn paren_end(s: &str) -> Option<usize> {
    let mut depth = 0i32;
    let mut q: Option<char> = None;
    let mut esc = false;
    for (i, c) in s.char_indices() {
        if esc {
            esc = false;
            continue;
        }
        match (q, c) {
            (Some('\''), '\'') => q = None,
            (Some('\''), _) => {}
            (_, '\\') => esc = true,
            (Some('"'), '"') => q = None,
            (Some(_), _) => {}
            (None, '\'' | '"') => q = Some(c),
            (None, '(') => depth += 1,
            (None, ')') if depth == 0 => return Some(i),
            (None, ')') => depth -= 1,
            _ => {}
        }
    }
    None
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

/// 算术表达式：边解析边求值；`live` 是假的时候只解析（`&&` `||` `? :` 不走的一边），不赋值也不报错。
struct Ar<'a> {
    t: Vec<String>,
    i: usize,
    env: &'a mut dyn Env,
    depth: u32,
}

fn tokens(s: &str) -> Result<Vec<String>, String> {
    let cs: Vec<char> = s.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    // 长的在前面
    const OPS: &[&str] = &[
        "<<=", ">>=", "**", "<<", ">>", "<=", ">=", "==", "!=", "&&", "||", "++", "--", "+=", "-=",
        "*=", "/=", "%=", "&=", "^=", "|=", "+", "-", "*", "/", "%", "<", ">", "&", "^", "|", "!",
        "~", "(", ")", "?", ":", "=", ",",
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
        let rest: String = cs[i..].iter().take(3).collect();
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

fn is_ident(t: &str) -> bool {
    let t = t.strip_prefix('$').unwrap_or(t);
    t.chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
}

const ASSIGN: &[&str] = &[
    "=", "+=", "-=", "*=", "/=", "%=", "<<=", ">>=", "&=", "^=", "|=",
];

fn binop(op: &str, a: i64, b: i64, live: bool) -> Result<i64, String> {
    Ok(match op {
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
        "/" | "%" if b == 0 => {
            if live {
                return Err("division by 0".into());
            }
            0
        }
        "/" => a.wrapping_div(b),
        "%" => a.wrapping_rem(b),
        "**" => {
            if b < 0 {
                if live {
                    return Err("exponent less than 0".into());
                }
                return Ok(0);
            }
            a.wrapping_pow(b.min(u32::MAX as i64) as u32)
        }
        o => return Err(format!("{o}: unknown operator")),
    })
}

impl Ar<'_> {
    fn peek(&self) -> Option<&str> {
        self.t.get(self.i).map(String::as_str)
    }
    fn at(&self, k: usize) -> Option<&str> {
        self.t.get(self.i + k).map(String::as_str)
    }
    fn eat(&mut self, op: &str) -> bool {
        if self.peek() == Some(op) {
            self.i += 1;
            true
        } else {
            false
        }
    }
    fn var(&mut self, name: &str, live: bool) -> Result<i64, String> {
        if !live {
            return Ok(0);
        }
        num(name, self.env, self.depth)
    }
    fn store(&mut self, name: &str, v: i64, live: bool) -> Result<(), String> {
        if live {
            let n = name.strip_prefix('$').unwrap_or(name);
            self.env.set(n, &v.to_string())?;
        }
        Ok(())
    }
    fn comma(&mut self, live: bool) -> Result<i64, String> {
        let mut v = self.assign(live)?;
        while self.eat(",") {
            v = self.assign(live)?;
        }
        Ok(v)
    }
    fn assign(&mut self, live: bool) -> Result<i64, String> {
        if let (Some(n), Some(op)) = (self.peek(), self.at(1)) {
            if is_ident(n) && ASSIGN.contains(&op) {
                let (n, op) = (n.to_string(), op.to_string());
                self.i += 2;
                let b = self.assign(live)?;
                let v = if op == "=" {
                    b
                } else {
                    let a = self.var(&n, live)?;
                    binop(&op[..op.len() - 1], a, b, live)?
                };
                self.store(&n, v, live)?;
                return Ok(v);
            }
        }
        self.ternary(live)
    }
    fn ternary(&mut self, live: bool) -> Result<i64, String> {
        let c = self.bin(0, live)?;
        if self.eat("?") {
            let a = self.assign(live && c != 0)?;
            if !self.eat(":") {
                return Err("expected `:' in conditional expression".into());
            }
            let b = self.assign(live && c == 0)?;
            return Ok(if c != 0 { a } else { b });
        }
        Ok(c)
    }
    fn bin(&mut self, level: usize, live: bool) -> Result<i64, String> {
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
            return self.power(live);
        }
        let mut a = self.bin(level + 1, live)?;
        while let Some(op) = self.peek().filter(|o| LEVELS[level].contains(o)) {
            let op = op.to_string();
            self.i += 1;
            // 短路：|| 左边是真、&& 左边是假时右边不求值
            let right_live = match op.as_str() {
                "||" => live && a == 0,
                "&&" => live && a != 0,
                _ => live,
            };
            let b = self.bin(level + 1, right_live)?;
            a = binop(&op, a, b, live)?;
        }
        Ok(a)
    }
    fn power(&mut self, live: bool) -> Result<i64, String> {
        let a = self.unary(live)?;
        if self.eat("**") {
            let b = self.power(live)?;
            return binop("**", a, b, live);
        }
        Ok(a)
    }
    fn unary(&mut self, live: bool) -> Result<i64, String> {
        for op in ["++", "--"] {
            if self.peek() == Some(op) && self.at(1).is_some_and(is_ident) {
                self.i += 1;
                let n = self.peek().unwrap().to_string();
                self.i += 1;
                let v = self.var(&n, live)? + if op == "++" { 1 } else { -1 };
                self.store(&n, v, live)?;
                return Ok(v);
            }
        }
        if self.eat("-") {
            return Ok(self.unary(live)?.wrapping_neg());
        }
        if self.eat("+") {
            return self.unary(live);
        }
        if self.eat("!") {
            return Ok((self.unary(live)? == 0) as i64);
        }
        if self.eat("~") {
            return Ok(!self.unary(live)?);
        }
        if self.eat("(") {
            let v = self.comma(live)?;
            if !self.eat(")") {
                return Err("missing `)'".into());
            }
            return Ok(v);
        }
        let Some(t) = self.peek().map(String::from) else {
            return Err("syntax error: operand expected".into());
        };
        if !t
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
        {
            return Err(format!(
                "syntax error: operand expected (error token is \"{t}\")"
            ));
        }
        self.i += 1;
        if is_ident(&t) {
            // 后缀 ++ / --
            for op in ["++", "--"] {
                if self.peek() == Some(op) {
                    self.i += 1;
                    let v = self.var(&t, live)?;
                    self.store(&t, v + if op == "++" { 1 } else { -1 }, live)?;
                    return Ok(v);
                }
            }
            return self.var(&t, live);
        }
        if !live {
            return Ok(0);
        }
        num(&t, self.env, self.depth)
    }
}

fn num(t: &str, env: &mut dyn Env, depth: u32) -> Result<i64, String> {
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
    if env.nounset() && !env.is_set(t) && !special(t) {
        return Err(format!("{t}: unbound variable"));
    }
    let v = env.get(t);
    let v = v.trim();
    if v.is_empty() {
        return Ok(0);
    }
    if let Ok(n) = v.parse() {
        return Ok(n);
    }
    if depth > 8 {
        return Err(format!("{t}: expression recursion level exceeded"));
    }
    eval(v, env, depth + 1)
}

fn eval(s: &str, env: &mut dyn Env, depth: u32) -> Result<i64, String> {
    let t = tokens(s)?;
    if t.is_empty() {
        return Ok(0);
    }
    let mut a = Ar {
        t,
        i: 0,
        env,
        depth,
    };
    let v = a.comma(true)?;
    if a.i != a.t.len() {
        return Err(format!(
            "syntax error in expression (error token is \"{}\")",
            a.t[a.i]
        ));
    }
    Ok(v)
}

/// `$((…))` 里面的表达式（里面的 `$X` / `${X}` / `$(…)` 先展开）。
pub fn arith(s: &str, env: &mut dyn Env) -> Result<i64, String> {
    let s = inline(s, env)?;
    eval(&s, env, 0)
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
                    .or_else(|_| num(a.trim(), &mut MapEnv::default(), 0))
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

    fn env() -> MapEnv {
        let mut m = MapEnv::default();
        for (k, v) in [
            ("A", "hello.tar.gz"),
            ("N", "7"),
            ("E", ""),
            ("HOME", "/home/me"),
            ("X", "N*2"),
            ("P", "a-b-c"),
        ] {
            m.0.insert(k.into(), v.into());
        }
        m
    }

    #[test]
    fn parameters() {
        let mut m = env();
        let mut e = |s: &str| expand(s, &mut m);
        assert_eq!(e("A").unwrap(), "hello.tar.gz");
        assert_eq!(e("#A").unwrap(), "12");
        assert_eq!(e("U:-dflt").unwrap(), "dflt");
        assert_eq!(e("E:-dflt").unwrap(), "dflt");
        assert_eq!(e("E-dflt").unwrap(), "");
        assert_eq!(e("U-$N").unwrap(), "7");
        assert_eq!(e("U:-${A%%.*}").unwrap(), "hello");
        assert_eq!(e("U:-'a  b'\"$N\"").unwrap(), "a  b7");
        assert_eq!(e("N:+set").unwrap(), "set");
        assert_eq!(e("U:+set").unwrap(), "");
        assert!(e("U:?missing").unwrap_err().contains("U: missing"));
        assert_eq!(e("A#*.").unwrap(), "tar.gz");
        assert_eq!(e("A##*.").unwrap(), "gz");
        assert_eq!(e("A%.*").unwrap(), "hello.tar");
        assert_eq!(e("A%%.*").unwrap(), "hello");
        assert_eq!(e("A%\"*\"").unwrap(), "hello.tar.gz");
        assert_eq!(e("A:0:5").unwrap(), "hello");
        assert_eq!(e("A:6").unwrap(), "tar.gz");
        assert_eq!(e("A: -2").unwrap(), "gz");
        assert_eq!(e("A:N-6:$((1+1))").unwrap(), "el");
        assert_eq!(e("~").unwrap(), "/home/me");
        // 替换
        assert_eq!(e("P/-/+").unwrap(), "a+b-c");
        assert_eq!(e("P//-/+").unwrap(), "a+b+c");
        assert_eq!(e("P//-").unwrap(), "abc");
        assert_eq!(e("P/#a/X").unwrap(), "X-b-c");
        assert_eq!(e("P/%c/X").unwrap(), "a-b-X");
        assert_eq!(e("P/b*/Z").unwrap(), "a-Z");
        assert_eq!(e("A/[lo]/_").unwrap(), "he_lo.tar.gz");
        assert_eq!(e("P^^").unwrap(), "A-B-C");
        assert_eq!(e("P^").unwrap(), "A-b-c");
        assert_eq!(e("A,,").unwrap(), "hello.tar.gz");
        assert!(e("1bad").is_err());
        assert!(e("-x").is_err());
        // 赋值的展开
        assert_eq!(e("U:=new").unwrap(), "new");
        assert_eq!(e("U").unwrap(), "new");
        assert_eq!(e("E=x").unwrap(), "");
        assert_eq!(e("E:=x$N").unwrap(), "x7");
        assert_eq!(m.0["E"], "x7");
        assert!(expand("1:=x", &mut m).is_err());
    }

    struct Strict(MapEnv);
    impl Env for Strict {
        fn get(&mut self, n: &str) -> String {
            self.0.get(n)
        }
        fn is_set(&mut self, n: &str) -> bool {
            self.0.is_set(n)
        }
        fn set(&mut self, n: &str, v: &str) -> Result<(), String> {
            self.0.set(n, v)
        }
        fn subst(&mut self, src: &str) -> Result<String, String> {
            Ok(format!("<{src}>"))
        }
        fn nounset(&self) -> bool {
            true
        }
    }

    #[test]
    fn nounset_and_substitution() {
        let mut s = Strict(env());
        assert!(expand("U", &mut s)
            .unwrap_err()
            .contains("U: unbound variable"));
        assert!(expand("#U", &mut s).is_err());
        assert!(expand("U%x", &mut s).is_err());
        assert_eq!(expand("U:-ok", &mut s).unwrap(), "ok");
        assert_eq!(expand("E", &mut s).unwrap(), "");
        assert!(arith("U + 1", &mut s).is_err());
        assert_eq!(inline("a $(echo x) `b`", &mut s).unwrap(), "a <echo x> <b>");
        assert_eq!(expand("U:-$(date)", &mut s).unwrap(), "<date>");
    }

    #[test]
    fn arithmetic() {
        let mut m = env();
        let mut a = |s: &str| arith(s, &mut m);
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
        // 赋值
        assert_eq!(a("C = 5").unwrap(), 5);
        assert_eq!(a("C += 2, C *= 3").unwrap(), 21);
        assert_eq!(a("C++").unwrap(), 21);
        assert_eq!(a("++C").unwrap(), 23);
        assert_eq!(a("C--, --C").unwrap(), 21);
        assert_eq!(a("C <<= 1").unwrap(), 42);
        assert_eq!(a("C %= 5").unwrap(), 2);
        assert_eq!(a("D = C = 9").unwrap(), 9);
        // 短路：不走的一边不赋值、不报错
        assert_eq!(a("0 && (C = 100)").unwrap(), 0);
        assert_eq!(a("1 || 1 / 0").unwrap(), 1);
        assert_eq!(a("1 ? 3 : (C = 50)").unwrap(), 3);
        assert_eq!(a("C").unwrap(), 9);
        assert!(a("3 = 4").is_err());
        assert_eq!(m.0["D"], "9");
        assert_eq!(arith_end("1+(2*3))) rest"), Some(7));
        assert_eq!(inline("n=$((N+1)) ${A%%.*}", &mut m).unwrap(), "n=8 hello");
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
                && glob_match("a\\*", "a*")
                && !glob_match("a\\*", "ab")
        );
    }
}
