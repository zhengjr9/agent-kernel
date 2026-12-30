//! 小正则引擎（`match?` / `match` / `match-named` / `match-all` / `replace-re` 用）。
//!
//! 支持：字面字符、`.`、字符类 `[a-z0-9_-]` / `[^…]`（类里可以写 `\d \w \s \p{…}`）、`\d \D \w \W \s \S \b \B`、
//! Unicode 类 `\p{L}` `\p{Lu}` `\p{Ll}` `\p{N}` `\p{P}` `\p{Z}` 和文字 `\p{Han}` `\p{Hiragana}` `\p{Katakana}`
//! `\p{Hangul}` `\p{Latin}` `\p{Greek}` `\p{Cyrillic}` `\p{Arabic}` `\p{Hebrew}` `\p{Thai}` `\p{Devanagari}`（`\P{…}` 取反）、
//! 转义的元字符、`^` `$`、捕获分组 `( )`、命名分组 `(?<名字> )` / `(?P<名字> )`、不捕获的 `(?: )`、`|`、
//! 量词 `* + ? {n} {n,} {n,m}`（后面带 `?` 是非贪婪）、反向引用 `\1`…`\9` / `\k<名字>` / `(?P=名字)`、
//! 环视 `(?= )` `(?! )` `(?<= )` `(?<! )`，开头的 `(?i)` 表示整个模式不区分大小写。和多数语言的 search 一样不锚定。
//!
//! 两个引擎：没有反向引用和环视的模式用 Thompson NFA + Pike VM，不回溯、不递归，时间是
//! O(文本长度 × 模式长度)；用到反向引用或环视的模式用回溯（显式栈，环视按嵌套深度递归，最多 32 层），
//! 两者的匹配优先级一样（最左、按分支和贪婪的顺序）。两个引擎都有步数上限，病态的模式报错而不是卡住。
//! `\p{L}` 这些按 Rust `char` 的 Unicode 属性（字母、数字、大小写、空白）；`\p{P}` 是 ASCII 标点加上
//! 常用的标点区段，不是完整的 Unicode 一般类别表。
use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

const MAX_PROG: usize = 4096;
const MAX_NEST: usize = 32;
/// 每次匹配最多推进这么多个线程步
pub const STEP_LIMIT: usize = 4_000_000;

/// Unicode 属性
#[derive(Debug, Clone, Copy, PartialEq)]
enum Prop {
    Letter,
    Upper,
    Lower,
    Number,
    Punct,
    Space,
    /// 文字：一组码位区间
    Script(&'static [(u32, u32)]),
}

const HAN: &[(u32, u32)] = &[
    (0x2E80, 0x2FDF),
    (0x3005, 0x3007),
    (0x3021, 0x3029),
    (0x3038, 0x303B),
    (0x3400, 0x4DBF),
    (0x4E00, 0x9FFF),
    (0xF900, 0xFAFF),
    (0x20000, 0x323AF),
];
const HIRAGANA: &[(u32, u32)] = &[(0x3041, 0x309F), (0x1B001, 0x1B11F)];
const KATAKANA: &[(u32, u32)] = &[
    (0x30A1, 0x30FF),
    (0x31F0, 0x31FF),
    (0x32D0, 0x32FE),
    (0xFF66, 0xFF9D),
];
const HANGUL: &[(u32, u32)] = &[
    (0x1100, 0x11FF),
    (0x3131, 0x318E),
    (0xA960, 0xA97F),
    (0xAC00, 0xD7AF),
    (0xD7B0, 0xD7FF),
];
const LATIN: &[(u32, u32)] = &[
    (0x41, 0x5A),
    (0x61, 0x7A),
    (0xAA, 0xAA),
    (0xBA, 0xBA),
    (0xC0, 0xD6),
    (0xD8, 0xF6),
    (0xF8, 0x24F),
    (0x1E00, 0x1EFF),
    (0xFF21, 0xFF3A),
    (0xFF41, 0xFF5A),
];
const GREEK: &[(u32, u32)] = &[(0x370, 0x3FF), (0x1F00, 0x1FFF)];
const CYRILLIC: &[(u32, u32)] = &[(0x400, 0x52F), (0x2DE0, 0x2DFF), (0xA640, 0xA69F)];
const ARABIC: &[(u32, u32)] = &[
    (0x600, 0x6FF),
    (0x750, 0x77F),
    (0xFB50, 0xFDFF),
    (0xFE70, 0xFEFF),
];
const HEBREW: &[(u32, u32)] = &[(0x591, 0x5F4), (0xFB1D, 0xFB4F)];
const THAI: &[(u32, u32)] = &[(0xE01, 0xE5B)];
const DEVANAGARI: &[(u32, u32)] = &[(0x900, 0x97F), (0xA8E0, 0xA8FF)];
/// ASCII 以外常用的标点区段
const PUNCT: &[(u32, u32)] = &[
    (0xA1, 0xA1),
    (0xA7, 0xA7),
    (0xAB, 0xAB),
    (0xB6, 0xB7),
    (0xBB, 0xBB),
    (0xBF, 0xBF),
    (0x2010, 0x2027),
    (0x2030, 0x205E),
    (0x3001, 0x3003),
    (0x3008, 0x3011),
    (0x3014, 0x301F),
    (0x30FB, 0x30FB),
    (0xFF01, 0xFF03),
    (0xFF05, 0xFF0A),
    (0xFF0C, 0xFF0F),
    (0xFF1A, 0xFF1B),
    (0xFF1F, 0xFF20),
    (0xFF3B, 0xFF3D),
    (0xFF3F, 0xFF3F),
    (0xFF5B, 0xFF5B),
    (0xFF5D, 0xFF5D),
    (0xFF5F, 0xFF65),
];

fn in_ranges(c: char, r: &[(u32, u32)]) -> bool {
    let c = c as u32;
    r.iter().any(|(a, b)| (*a..=*b).contains(&c))
}

impl Prop {
    fn parse(name: &str) -> Option<Prop> {
        Some(match name {
            "L" | "Letter" | "Alphabetic" => Prop::Letter,
            "Lu" | "Uppercase_Letter" | "Uppercase" => Prop::Upper,
            "Ll" | "Lowercase_Letter" | "Lowercase" => Prop::Lower,
            "N" | "Nd" | "Number" | "Digit" => Prop::Number,
            "P" | "Punctuation" => Prop::Punct,
            "Z" | "Zs" | "White_Space" | "Space" => Prop::Space,
            "Han" => Prop::Script(HAN),
            "Hiragana" => Prop::Script(HIRAGANA),
            "Katakana" => Prop::Script(KATAKANA),
            "Hangul" => Prop::Script(HANGUL),
            "Latin" => Prop::Script(LATIN),
            "Greek" => Prop::Script(GREEK),
            "Cyrillic" => Prop::Script(CYRILLIC),
            "Arabic" => Prop::Script(ARABIC),
            "Hebrew" => Prop::Script(HEBREW),
            "Thai" => Prop::Script(THAI),
            "Devanagari" => Prop::Script(DEVANAGARI),
            _ => return None,
        })
    }
    fn has(self, c: char) -> bool {
        match self {
            Prop::Letter => c.is_alphabetic(),
            Prop::Upper => c.is_uppercase(),
            Prop::Lower => c.is_lowercase(),
            Prop::Number => c.is_numeric(),
            Prop::Punct => c.is_ascii_punctuation() || in_ranges(c, PUNCT),
            Prop::Space => c.is_whitespace(),
            Prop::Script(r) => in_ranges(c, r),
        }
    }
}

/// 字符类：区间、Unicode 属性（各自可以取反），整体也可以取反
#[derive(Debug, Clone, Default)]
pub struct Class {
    ranges: Vec<(char, char)>,
    props: Vec<(Prop, bool)>,
    neg: bool,
}

impl Class {
    fn of(ranges: Vec<(char, char)>, neg: bool) -> Class {
        Class {
            ranges,
            props: Vec::new(),
            neg,
        }
    }
    fn prop(p: Prop, neg: bool) -> Class {
        Class {
            ranges: Vec::new(),
            props: vec![(p, neg)],
            neg: false,
        }
    }
    fn hit(&self, c: char, raw: char, icase: bool) -> bool {
        let up = if icase {
            raw.to_uppercase().next()
        } else {
            None
        };
        let inr = |x: char| self.ranges.iter().any(|(a, b)| (*a..=*b).contains(&x));
        let hit = inr(c)
            || inr(raw)
            || up.is_some_and(inr)
            || self.props.iter().any(|(p, n)| p.has(raw) != *n);
        hit != self.neg
    }
}

#[derive(Debug, Clone)]
enum Node {
    Char(char),
    Any,
    Class(Class),
    Start,
    End,
    WordB(bool),
    Alt(Vec<Node>),
    Concat(Vec<Node>),
    Repeat(Box<Node>, usize, Option<usize>, bool),
    Group(Box<Node>, Option<usize>),
    /// 反向引用（分组号）
    Backref(usize),
    /// 环视：（内容，往后看，取反）
    Look(Box<Node>, bool, bool),
    /// 按名字的反向引用：分析完整个模式以后才知道号码
    NamedRef(String),
}

#[derive(Debug, Clone)]
enum Inst {
    Char(char),
    Any,
    Class(Class),
    Start,
    End,
    WordB(bool),
    Split(usize, usize),
    Jmp(usize),
    Save(usize),
    Match,
    // 下面的只出现在回溯引擎的程序里
    Backref(usize),
    /// 环视：子程序、往后看、取反、内容的最大长度（往后看时从哪里开始试）
    Look(usize, bool, bool, Option<usize>),
    /// 循环体开始时记下位置；结尾时位置没动就不再循环（空循环会无限转）
    LoopMark(usize),
    LoopCheck(usize),
}

#[derive(Debug, Clone)]
pub struct Regex {
    prog: Vec<Inst>,
    groups: usize,
    icase: bool,
    /// 命名分组：（名字，号码）
    names: Vec<(String, usize)>,
    /// 用回溯引擎（模式里有反向引用或环视）
    backtrack: bool,
    /// 环视的子程序
    subs: Vec<Vec<Inst>>,
    loops: usize,
}

fn digit() -> Vec<(char, char)> {
    vec![('0', '9')]
}
fn word() -> Vec<(char, char)> {
    vec![('a', 'z'), ('A', 'Z'), ('0', '9'), ('_', '_')]
}
fn space() -> Vec<(char, char)> {
    vec![
        (' ', ' '),
        ('\t', '\t'),
        ('\n', '\n'),
        ('\r', '\r'),
        ('\x0b', '\x0c'),
    ]
}

struct Parser<'a> {
    s: &'a [char],
    i: usize,
    groups: usize,
    depth: usize,
    names: Vec<(String, usize)>,
    /// 用到了反向引用或环视
    advanced: bool,
}

impl Parser<'_> {
    fn peek(&self) -> Option<char> {
        self.s.get(self.i).copied()
    }
    fn eat(&mut self, c: char) -> bool {
        if self.peek() == Some(c) {
            self.i += 1;
            true
        } else {
            false
        }
    }
    fn alt(&mut self) -> Result<Node, String> {
        self.depth += 1;
        if self.depth > MAX_NEST {
            return Err("regex nested too deeply".into());
        }
        let mut alts = vec![self.concat()?];
        while self.eat('|') {
            alts.push(self.concat()?);
        }
        self.depth -= 1;
        Ok(if alts.len() == 1 {
            alts.pop().unwrap()
        } else {
            Node::Alt(alts)
        })
    }
    fn concat(&mut self) -> Result<Node, String> {
        let mut v = Vec::new();
        while let Some(c) = self.peek() {
            if c == '|' || c == ')' {
                break;
            }
            let atom = self.atom()?;
            v.push(self.quant(atom)?);
        }
        Ok(Node::Concat(v))
    }
    fn number(&mut self) -> Option<usize> {
        let start = self.i;
        while self.peek().is_some_and(|c| c.is_ascii_digit()) {
            self.i += 1;
        }
        if start == self.i {
            return None;
        }
        self.s[start..self.i]
            .iter()
            .collect::<String>()
            .parse()
            .ok()
    }
    fn quant(&mut self, atom: Node) -> Result<Node, String> {
        let (min, max) = match self.peek() {
            Some('*') => (0, None),
            Some('+') => (1, None),
            Some('?') => (0, Some(1)),
            Some('{') => {
                let save = self.i;
                self.i += 1;
                let Some(n) = self.number() else {
                    self.i = save;
                    return Ok(atom);
                };
                let m = if self.eat(',') {
                    self.number()
                } else {
                    Some(n)
                };
                if !self.eat('}') {
                    return Err("bad {n,m} quantifier".into());
                }
                if m.is_some_and(|m| m < n) || n > 1000 || m.is_some_and(|m| m > 1000) {
                    return Err("bad {n,m} quantifier".into());
                }
                self.i -= 1; // 下面统一跳过结尾的字符
                (n, m)
            }
            _ => return Ok(atom),
        };
        self.i += 1;
        let lazy = self.eat('?');
        if matches!(self.peek(), Some('*' | '+' | '?')) {
            return Err("nothing to repeat".into());
        }
        if matches!(
            atom,
            Node::Start | Node::End | Node::WordB(_) | Node::Look(..)
        ) {
            return Err("nothing to repeat".into());
        }
        Ok(Node::Repeat(Box::new(atom), min, max, lazy))
    }
    /// `\p{名字}` / `\P{名字}` 的名字（反斜杠和 p 已经读过了）
    fn prop_name(&mut self) -> Result<Prop, String> {
        if !self.eat('{') {
            // 单个字母的写法：\pL
            let c = self.peek().ok_or("bad \\p")?;
            self.i += 1;
            return Prop::parse(&String::from(c)).ok_or_else(|| "unknown Unicode class".into());
        }
        let mut name = String::new();
        loop {
            match self.peek() {
                None => return Err("missing } in \\p{…}".into()),
                Some('}') => {
                    self.i += 1;
                    break;
                }
                Some(c) => {
                    name.push(c);
                    self.i += 1;
                }
            }
        }
        let name = name.strip_prefix("Script=").unwrap_or(&name);
        let name = name.strip_prefix("sc=").unwrap_or(name);
        Prop::parse(name).ok_or_else(|| alloc::format!("unknown Unicode class {name}"))
    }
    /// 名字（`<名字>` 里的，`>` 或给定的结束字符为止）
    fn name_until(&mut self, end: char) -> Result<String, String> {
        let mut n = String::new();
        loop {
            match self.peek() {
                Some(c) if c == end => {
                    self.i += 1;
                    break;
                }
                Some(c) if c.is_alphanumeric() || c == '_' => {
                    n.push(c);
                    self.i += 1;
                }
                _ => return Err("bad group name".into()),
            }
        }
        if n.is_empty() || n.starts_with(|c: char| c.is_ascii_digit()) {
            return Err("bad group name".into());
        }
        Ok(n)
    }
    fn escape_class(c: char) -> Option<(Vec<(char, char)>, bool)> {
        Some(match c {
            'd' => (digit(), false),
            'D' => (digit(), true),
            'w' => (word(), false),
            'W' => (word(), true),
            's' => (space(), false),
            'S' => (space(), true),
            _ => return None,
        })
    }
    fn escaped_char(c: char) -> char {
        match c {
            'n' => '\n',
            't' => '\t',
            'r' => '\r',
            o => o,
        }
    }
    fn atom(&mut self) -> Result<Node, String> {
        let c = self.peek().ok_or("unexpected end of regex")?;
        self.i += 1;
        Ok(match c {
            '.' => Node::Any,
            '^' => Node::Start,
            '$' => Node::End,
            '*' | '+' | '?' => return Err("nothing to repeat".into()),
            '(' => {
                let rest = &self.s[self.i..];
                let starts = |p: &str| {
                    let p: Vec<char> = p.chars().collect();
                    rest.starts_with(&p)
                };
                // 环视
                for (pre, behind, neg) in [
                    ("?=", false, false),
                    ("?!", false, true),
                    ("?<=", true, false),
                    ("?<!", true, true),
                ] {
                    if starts(pre) {
                        self.i += pre.chars().count();
                        self.advanced = true;
                        let inner = self.alt()?;
                        if !self.eat(')') {
                            return Err("missing )".into());
                        }
                        return Ok(Node::Look(Box::new(inner), behind, neg));
                    }
                }
                if starts("?P=") {
                    self.i += 3;
                    let n = self.name_until(')')?;
                    self.advanced = true;
                    return Ok(Node::NamedRef(n));
                }
                let cap = if starts("?:") {
                    self.i += 2;
                    None
                } else if starts("?<") || starts("?P<") {
                    self.i += if starts("?<") { 2 } else { 3 };
                    let n = self.name_until('>')?;
                    if self.names.iter().any(|(x, _)| *x == n) {
                        return Err(alloc::format!("duplicate group name {n}"));
                    }
                    self.groups += 1;
                    self.names.push((n, self.groups));
                    Some(self.groups)
                } else if starts("?") {
                    return Err("unsupported group syntax (?…)".into());
                } else {
                    self.groups += 1;
                    Some(self.groups)
                };
                let inner = self.alt()?;
                if !self.eat(')') {
                    return Err("missing )".into());
                }
                Node::Group(Box::new(inner), cap)
            }
            '[' => self.class()?,
            '\\' => {
                let e = self.peek().ok_or("trailing backslash")?;
                self.i += 1;
                if let Some((r, neg)) = Self::escape_class(e) {
                    Node::Class(Class::of(r, neg))
                } else if e == 'p' || e == 'P' {
                    Node::Class(Class::prop(self.prop_name()?, e == 'P'))
                } else if ('1'..='9').contains(&e) {
                    self.advanced = true;
                    Node::Backref(e as usize - '0' as usize)
                } else if e == 'k' {
                    if !self.eat('<') {
                        return Err("expected \\k<name>".into());
                    }
                    self.advanced = true;
                    Node::NamedRef(self.name_until('>')?)
                } else if e == 'b' {
                    Node::WordB(true)
                } else if e == 'B' {
                    Node::WordB(false)
                } else if e.is_ascii_alphanumeric() && !matches!(e, 'n' | 't' | 'r') {
                    return Err(alloc::format!("unsupported escape \\{e}"));
                } else {
                    Node::Char(Self::escaped_char(e))
                }
            }
            c => Node::Char(c),
        })
    }
    fn class(&mut self) -> Result<Node, String> {
        let neg = self.eat('^');
        let mut ranges = Vec::new();
        let mut props = Vec::new();
        let mut first = true;
        loop {
            let c = self.peek().ok_or("missing ]")?;
            self.i += 1;
            if c == ']' && !first {
                break;
            }
            first = false;
            let lo = if c == '\\' {
                let e = self.peek().ok_or("missing ]")?;
                self.i += 1;
                if let Some((r, false)) = Self::escape_class(e) {
                    ranges.extend(r);
                    continue;
                }
                if e == 'p' || e == 'P' {
                    props.push((self.prop_name()?, e == 'P'));
                    continue;
                }
                Self::escaped_char(e)
            } else {
                c
            };
            if self.peek() == Some('-') && self.s.get(self.i + 1).is_some_and(|c| *c != ']') {
                self.i += 1;
                let mut hi = self.peek().ok_or("missing ]")?;
                self.i += 1;
                if hi == '\\' {
                    hi = Self::escaped_char(self.peek().ok_or("missing ]")?);
                    self.i += 1;
                }
                if hi < lo {
                    return Err("bad character range".into());
                }
                ranges.push((lo, hi));
            } else {
                ranges.push((lo, lo));
            }
        }
        Ok(Node::Class(Class { ranges, props, neg }))
    }
}

struct Emit<'a> {
    prog: Vec<Inst>,
    backtrack: bool,
    subs: Vec<Vec<Inst>>,
    loops: usize,
    names: &'a [(String, usize)],
    groups: usize,
}

/// 内容的最大长度（字符数，None 是没有上限）：往后看的环视从哪里开始试
fn max_len(n: &Node) -> Option<usize> {
    Some(match n {
        Node::Char(_) | Node::Any | Node::Class(_) => 1,
        Node::Start | Node::End | Node::WordB(_) | Node::Look(..) => 0,
        Node::Backref(_) | Node::NamedRef(_) => return None,
        Node::Alt(v) => {
            let mut m = 0;
            for x in v {
                m = m.max(max_len(x)?);
            }
            m
        }
        Node::Concat(v) => {
            let mut m = 0usize;
            for x in v {
                m = m.checked_add(max_len(x)?)?;
            }
            m
        }
        Node::Repeat(x, _, max, _) => max_len(x)?.checked_mul((*max)?)?,
        Node::Group(x, _) => max_len(x)?,
    })
}

impl Emit<'_> {
    fn push(&mut self, i: Inst) -> Result<usize, String> {
        if self.prog.len() >= MAX_PROG {
            return Err("regex is too large".into());
        }
        self.prog.push(i);
        Ok(self.prog.len() - 1)
    }
    fn node(&mut self, n: &Node) -> Result<(), String> {
        match n {
            Node::Char(c) => drop(self.push(Inst::Char(*c))?),
            Node::Any => drop(self.push(Inst::Any)?),
            Node::Class(c) => drop(self.push(Inst::Class(c.clone()))?),
            Node::Backref(g) => {
                if *g > self.groups {
                    return Err(alloc::format!(
                        "backreference \\{g} to a group that does not exist"
                    ));
                }
                self.push(Inst::Backref(*g))?;
            }
            Node::NamedRef(n) => {
                let g = self
                    .names
                    .iter()
                    .find(|(x, _)| x == n)
                    .map(|(_, g)| *g)
                    .ok_or_else(|| alloc::format!("no group named {n}"))?;
                self.push(Inst::Backref(g))?;
            }
            Node::Look(x, behind, neg) => {
                // 子程序：内容加 Match，单独编译
                let mut sub = Emit {
                    prog: Vec::new(),
                    backtrack: true,
                    subs: core::mem::take(&mut self.subs),
                    loops: self.loops,
                    names: self.names,
                    groups: self.groups,
                };
                sub.node(x)?;
                sub.push(Inst::Match)?;
                self.loops = sub.loops;
                self.subs = sub.subs;
                if self.subs.len() >= MAX_NEST * 4 {
                    return Err("too many lookarounds".into());
                }
                self.subs.push(sub.prog);
                let id = self.subs.len() - 1;
                self.push(Inst::Look(id, *behind, *neg, max_len(x)))?;
            }
            Node::Start => drop(self.push(Inst::Start)?),
            Node::End => drop(self.push(Inst::End)?),
            Node::WordB(b) => drop(self.push(Inst::WordB(*b))?),
            Node::Concat(v) => {
                for x in v {
                    self.node(x)?;
                }
            }
            Node::Group(x, cap) => {
                if let Some(g) = cap {
                    self.push(Inst::Save(2 * g))?;
                }
                self.node(x)?;
                if let Some(g) = cap {
                    self.push(Inst::Save(2 * g + 1))?;
                }
            }
            Node::Alt(v) => {
                // split L1, next; L1: a; jmp end; next: split L2, ...
                let mut jumps = Vec::new();
                for (i, x) in v.iter().enumerate() {
                    if i + 1 < v.len() {
                        let s = self.push(Inst::Split(0, 0))?;
                        self.node(x)?;
                        jumps.push(self.push(Inst::Jmp(0))?);
                        let next = self.prog.len();
                        self.prog[s] = Inst::Split(s + 1, next);
                    } else {
                        self.node(x)?;
                    }
                }
                let end = self.prog.len();
                for j in jumps {
                    self.prog[j] = Inst::Jmp(end);
                }
            }
            Node::Repeat(x, min, max, lazy) => {
                for _ in 0..*min {
                    self.node(x)?;
                }
                let split = |a: usize, b: usize| {
                    if *lazy {
                        Inst::Split(b, a)
                    } else {
                        Inst::Split(a, b)
                    }
                };
                match max {
                    None => {
                        // L: split body, end; body; jmp L（回溯时 body 前后记位置，空转一圈就停）
                        let l = self.push(Inst::Split(0, 0))?;
                        let mark = self.loops;
                        if self.backtrack {
                            self.loops += 1;
                            self.push(Inst::LoopMark(mark))?;
                        }
                        self.node(x)?;
                        if self.backtrack {
                            self.push(Inst::LoopCheck(mark))?;
                        }
                        self.push(Inst::Jmp(l))?;
                        let end = self.prog.len();
                        self.prog[l] = split(l + 1, end);
                    }
                    Some(m) => {
                        let mut splits = Vec::new();
                        for _ in *min..*m {
                            splits.push(self.push(Inst::Split(0, 0))?);
                            self.node(x)?;
                        }
                        let end = self.prog.len();
                        for s in splits {
                            self.prog[s] = split(s + 1, end);
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

fn is_word(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// 匹配结果：每个分组（0 是整个匹配）在文本里的字符区间
pub type Captures = Vec<Option<(usize, usize)>>;

impl Regex {
    pub fn new(pat: &str) -> Result<Regex, String> {
        let (icase, pat) = match pat.strip_prefix("(?i)") {
            Some(p) => (true, p),
            None => (false, pat),
        };
        let chars: Vec<char> = pat.chars().collect();
        let mut p = Parser {
            s: &chars,
            i: 0,
            groups: 0,
            depth: 0,
            names: Vec::new(),
            advanced: false,
        };
        let node = p.alt()?;
        if p.i != chars.len() {
            return Err("unexpected )".into());
        }
        let mut e = Emit {
            prog: Vec::new(),
            backtrack: p.advanced,
            subs: Vec::new(),
            loops: 0,
            names: &p.names,
            groups: p.groups,
        };
        e.push(Inst::Save(0))?;
        e.node(&node)?;
        e.push(Inst::Save(1))?;
        e.push(Inst::Match)?;
        let (prog, subs, loops) = (e.prog, e.subs, e.loops);
        Ok(Regex {
            prog,
            groups: p.groups,
            icase,
            names: p.names,
            backtrack: p.advanced,
            subs,
            loops,
        })
    }

    /// 命名分组：（名字，号码）
    pub fn names(&self) -> &[(String, usize)] {
        &self.names
    }

    pub fn groups(&self) -> usize {
        self.groups
    }

    fn fold(&self, c: char) -> char {
        if self.icase {
            c.to_lowercase().next().unwrap_or(c)
        } else {
            c
        }
    }

    /// 在 `text` 里从左往右找第一个匹配。步数用完时返回错误。
    pub fn find(&self, text: &[char]) -> Result<Option<Captures>, String> {
        self.find_at(text, 0)
    }

    /// 从第 `start` 个字符开始找第一个匹配（`match-all`、`replace-re` 一个接一个地找）
    pub fn find_at(&self, text: &[char], start: usize) -> Result<Option<Captures>, String> {
        if self.backtrack {
            let mut steps = 0;
            return self.bt_find(text, start, &mut steps);
        }
        self.pike(text, start)
    }

    fn pike(&self, text: &[char], start: usize) -> Result<Option<Captures>, String> {
        let nslots = 2 * (self.groups + 1);
        let n = self.prog.len();
        let mut clist: Vec<(usize, Vec<Option<usize>>)> = Vec::new();
        let mut nlist: Vec<(usize, Vec<Option<usize>>)> = Vec::new();
        let mut seen = vec![usize::MAX; n];
        let mut matched: Option<Vec<Option<usize>>> = None;
        let mut steps = 0usize;
        for pos in start..=text.len() {
            // 还没找到匹配时，每个位置都可以开始一个新线程（优先级最低）
            if matched.is_none() {
                self.add(
                    &mut clist,
                    &mut seen,
                    pos,
                    0,
                    vec![None; nslots],
                    text,
                    &mut steps,
                )?;
            }
            if clist.is_empty() {
                break;
            }
            let c = text.get(pos).map(|c| self.fold(*c));
            nlist.clear();
            let gen = pos + 1;
            for (pc, caps) in core::mem::take(&mut clist) {
                steps += 1;
                if steps > STEP_LIMIT {
                    return Err("regex is too expensive for this input".into());
                }
                let ok = match (&self.prog[pc], c) {
                    (Inst::Match, _) => {
                        matched = Some(caps);
                        // 优先级更低的线程都不要了
                        break;
                    }
                    (Inst::Char(want), Some(c)) => self.fold(*want) == c,
                    (Inst::Any, Some(c)) => c != '\n',
                    (Inst::Class(cl), Some(c)) => cl.hit(c, text[pos], self.icase),
                    _ => false,
                };
                if ok {
                    self.add(&mut nlist, &mut seen, gen, pc + 1, caps, text, &mut steps)?;
                }
            }
            core::mem::swap(&mut clist, &mut nlist);
        }
        // 最后一个位置之后还在等的 Match
        for (pc, caps) in clist {
            if matches!(self.prog[pc], Inst::Match) {
                matched = Some(caps);
                break;
            }
        }
        Ok(matched.map(|caps| self.pairs(&caps)))
    }

    fn pairs(&self, caps: &[Option<usize>]) -> Captures {
        (0..=self.groups)
            .map(|g| match (caps[2 * g], caps[2 * g + 1]) {
                (Some(a), Some(b)) => Some((a, b)),
                _ => None,
            })
            .collect()
    }

    // ---------------------------------------------------------------- 回溯引擎

    fn bt_find(
        &self,
        text: &[char],
        start: usize,
        steps: &mut usize,
    ) -> Result<Option<Captures>, String> {
        let nslots = 2 * (self.groups + 1);
        for s in start..=text.len() {
            let mut caps = vec![None; nslots];
            let mut marks = vec![usize::MAX; self.loops];
            if self
                .bt(&self.prog, text, s, None, &mut caps, &mut marks, steps, 0)?
                .is_some()
            {
                return Ok(Some(self.pairs(&caps)));
            }
        }
        Ok(None)
    }

    /// 从 `pos` 开始按程序回溯匹配；`end` 是给往后看的环视用的：Match 只在这个位置才算。
    /// 成功时返回结束的位置，`caps` 是这次匹配的分组
    #[allow(clippy::too_many_arguments)]
    fn bt(
        &self,
        prog: &[Inst],
        text: &[char],
        pos: usize,
        end: Option<usize>,
        caps: &mut Vec<Option<usize>>,
        marks: &mut Vec<usize>,
        steps: &mut usize,
        depth: usize,
    ) -> Result<Option<usize>, String> {
        enum Undo {
            Alt(usize, usize),
            Cap(usize, Option<usize>),
            Mark(usize, usize),
        }
        if depth > MAX_NEST {
            return Err("regex lookarounds nested too deeply".into());
        }
        let mut stack: Vec<Undo> = Vec::new();
        let (mut pc, mut pos) = (0usize, pos);
        loop {
            *steps += 1;
            if *steps > STEP_LIMIT {
                return Err("regex is too expensive for this input".into());
            }
            let c = text.get(pos).map(|c| self.fold(*c));
            let ok = match &prog[pc] {
                Inst::Char(want) => {
                    let hit = c == Some(self.fold(*want));
                    if hit {
                        pos += 1;
                        pc += 1;
                    }
                    hit
                }
                Inst::Any => {
                    let hit = c.is_some_and(|c| c != '\n');
                    if hit {
                        pos += 1;
                        pc += 1;
                    }
                    hit
                }
                Inst::Class(cl) => {
                    let hit = c.is_some_and(|c| cl.hit(c, text[pos], self.icase));
                    if hit {
                        pos += 1;
                        pc += 1;
                    }
                    hit
                }
                Inst::Start => {
                    pc += 1;
                    pos == 0
                }
                Inst::End => {
                    pc += 1;
                    pos == text.len()
                }
                Inst::WordB(want) => {
                    let a = pos > 0 && is_word(text[pos - 1]);
                    let b = text.get(pos).is_some_and(|c| is_word(*c));
                    pc += 1;
                    (a != b) == *want
                }
                Inst::Split(a, b) => {
                    stack.push(Undo::Alt(*b, pos));
                    pc = *a;
                    true
                }
                Inst::Jmp(t) => {
                    pc = *t;
                    true
                }
                Inst::Save(slot) => {
                    stack.push(Undo::Cap(*slot, caps[*slot]));
                    caps[*slot] = Some(pos);
                    pc += 1;
                    true
                }
                Inst::LoopMark(k) => {
                    stack.push(Undo::Mark(*k, marks[*k]));
                    marks[*k] = pos;
                    pc += 1;
                    true
                }
                Inst::LoopCheck(k) => {
                    pc += 1;
                    marks[*k] != pos
                }
                Inst::Backref(g) => {
                    // 分组没参与匹配时按空串（和 JavaScript 一样）
                    let (a, b) = match (caps[2 * g], caps[2 * g + 1]) {
                        (Some(a), Some(b)) if a <= b => (a, b),
                        _ => (0, 0),
                    };
                    let n = b - a;
                    let hit = pos + n <= text.len()
                        && (0..n).all(|i| self.fold(text[a + i]) == self.fold(text[pos + i]));
                    *steps += n;
                    if hit {
                        pos += n;
                        pc += 1;
                    }
                    hit
                }
                Inst::Look(id, behind, neg, maxlen) => {
                    let sub = &self.subs[*id];
                    let mut c2 = caps.clone();
                    let mut m2 = marks.clone();
                    let found = if !*behind {
                        self.bt(sub, text, pos, None, &mut c2, &mut m2, steps, depth + 1)?
                            .is_some()
                    } else {
                        // 往后看：找一个正好在这里结束的匹配（内容有最大长度时只试那么远）
                        let from = maxlen.map(|m| pos.saturating_sub(m)).unwrap_or(0);
                        let mut hit = false;
                        for j in (from..=pos).rev() {
                            let mut c3 = caps.clone();
                            if self
                                .bt(sub, text, j, Some(pos), &mut c3, &mut m2, steps, depth + 1)?
                                .is_some()
                            {
                                c2 = c3;
                                hit = true;
                                break;
                            }
                        }
                        hit
                    };
                    pc += 1;
                    if found && !*neg {
                        // 肯定的环视里的分组留下来
                        for (i, v) in c2.into_iter().enumerate() {
                            if caps[i] != v {
                                stack.push(Undo::Cap(i, caps[i]));
                                caps[i] = v;
                            }
                        }
                    }
                    found != *neg
                }
                Inst::Match => {
                    if end.is_none_or(|e| e == pos) {
                        return Ok(Some(pos));
                    }
                    false
                }
            };
            if ok {
                continue;
            }
            // 失败：撤销到上一个分支点
            loop {
                match stack.pop() {
                    None => return Ok(None),
                    Some(Undo::Cap(slot, old)) => caps[slot] = old,
                    Some(Undo::Mark(k, old)) => marks[k] = old,
                    Some(Undo::Alt(p2, at)) => {
                        pc = p2;
                        pos = at;
                        break;
                    }
                }
            }
        }
    }

    /// 沿着不消耗字符的边把线程加进列表（显式栈，不递归）
    #[allow(clippy::too_many_arguments)]
    fn add(
        &self,
        list: &mut Vec<(usize, Vec<Option<usize>>)>,
        seen: &mut [usize],
        pos: usize,
        pc: usize,
        caps: Vec<Option<usize>>,
        text: &[char],
        steps: &mut usize,
    ) -> Result<(), String> {
        // seen[pc] 记的是“这一代”（位置）：同一位置同一条指令只加一次
        let mut stack = vec![(pc, caps)];
        while let Some((pc, mut caps)) = stack.pop() {
            *steps += 1;
            if *steps > STEP_LIMIT {
                return Err("regex is too expensive for this input".into());
            }
            if seen[pc] == pos {
                continue;
            }
            seen[pc] = pos;
            match &self.prog[pc] {
                Inst::Jmp(t) => stack.push((*t, caps)),
                Inst::Split(a, b) => {
                    // 后压的先处理：a 的优先级高
                    stack.push((*b, caps.clone()));
                    stack.push((*a, caps));
                }
                Inst::Save(slot) => {
                    caps[*slot] = Some(pos);
                    stack.push((pc + 1, caps));
                }
                Inst::Start => {
                    if pos == 0 {
                        stack.push((pc + 1, caps));
                    }
                }
                Inst::End => {
                    if pos == text.len() {
                        stack.push((pc + 1, caps));
                    }
                }
                Inst::WordB(want) => {
                    let a = pos > 0 && is_word(text[pos - 1]);
                    let b = text.get(pos).is_some_and(|c| is_word(*c));
                    if (a != b) == *want {
                        stack.push((pc + 1, caps));
                    }
                }
                _ => list.push((pc, caps)),
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::ToString;

    fn m(p: &str, s: &str) -> bool {
        let t: Vec<char> = s.chars().collect();
        Regex::new(p).unwrap().find(&t).unwrap().is_some()
    }
    fn cap(p: &str, s: &str) -> Vec<String> {
        let t: Vec<char> = s.chars().collect();
        Regex::new(p)
            .unwrap()
            .find(&t)
            .unwrap()
            .unwrap()
            .iter()
            .map(|c| match c {
                Some((a, b)) => t[*a..*b].iter().collect(),
                None => "-".to_string(),
            })
            .collect()
    }

    #[test]
    fn basics() {
        assert!(m("^[a-z]+$", "abc"));
        assert!(!m("^[a-z]+$", "abC"));
        assert!(m("b", "abc"));
        assert!(m(r"^\d{3}-\d{4}$", "555-1234"));
        assert!(!m(r"^\d{3}-\d{4}$", "5555-1234"));
        assert!(m("^(foo|bar)baz$", "barbaz"));
        assert!(!m("^(foo|bar)baz$", "quxbaz"));
        assert!(m(r"^v\d+(\.\d+){0,2}$", "v1.2.3"));
        assert!(!m(r"^v\d+(\.\d+){0,2}$", "v1.2.3.4"));
        assert!(m("(?i)^hello$", "HeLLo"));
        assert!(m(r"\bcat\b", "a cat sat"));
        assert!(!m(r"\bcat\b", "concatenate"));
        assert!(m("^(a*)*b$", "aaab"));
        assert!(m("^$", ""));
        assert!(Regex::new("(").is_err());
        assert!(Regex::new("a**").is_err());
        assert!(Regex::new("[z-a]").is_err());
    }

    #[test]
    fn captures_and_priority() {
        assert_eq!(
            cap(r"(\w+)@(\w+)\.com", "mail bob@ex.com now"),
            ["bob@ex.com", "bob", "ex"]
        );
        assert_eq!(cap("a+", "baaa"), ["aaa"]);
        assert_eq!(cap("a+?", "baaa"), ["a"]);
        assert_eq!(cap("(a)|(b)", "b"), ["b", "-", "b"]);
        assert_eq!(cap("x*", "abc"), [""]);
    }

    #[test]
    fn named_groups_and_unicode() {
        let r = Regex::new(r"(?<user>\w+)@(?P<host>[\w.]+)").unwrap();
        assert_eq!(r.names(), &[("user".into(), 1), ("host".into(), 2)]);
        assert_eq!(
            cap(r"(?<y>\d{4})-(?<m>\d\d)", "on 2026-12 ok"),
            ["2026-12", "2026", "12"]
        );
        assert!(m(r"^\p{Han}+$", "漢字"));
        assert!(!m(r"^\p{Han}+$", "かな"));
        assert!(m(r"^\p{Hiragana}+\p{Katakana}+$", "ひらカタ"));
        assert!(m(r"^\p{L}+$", "héllo"));
        assert!(m(r"^\p{Lu}\p{Ll}+$", "Ébène"));
        assert!(m(r"^[\p{Greek}\d]+$", "αβ12"));
        assert!(m(r"^\P{L}+$", "123!"));
        assert!(m(r"\p{P}", "你好。"));
        assert!(m(r"^\pN+$", "٣٤"));
        assert!(Regex::new(r"\p{Nope}").is_err());
        assert!(Regex::new("(?<a>x)(?<a>y)").is_err());
    }

    #[test]
    fn backreferences() {
        assert!(m(r"^(\w+) \1$", "hey hey"));
        assert!(!m(r"^(\w+) \1$", "hey you"));
        assert_eq!(
            cap(r#"(?<q>['"]).*?\k<q>"#, r#"say "hi" 'x'"#),
            [r#""hi""#, "\""]
        );
        assert!(m(r"^(?P<a>ab)(?P=a)$", "abab"));
        assert!(m(r"(?i)^(a)\1$", "aA"));
        assert_eq!(cap(r"(a+)(b+)\2\1", "xaabbbbaay"), ["aabbbbaa", "aa", "bb"]);
        assert!(Regex::new(r"(a)\2").is_err());
        assert!(Regex::new(r"\k<zz>").is_err());
        // 空循环在回溯引擎里也不会转不停
        assert!(m(r"^(a*)*\1$", "aaa"));
    }

    #[test]
    fn lookaround() {
        assert_eq!(cap(r"\w+(?=@)", "bob@ex"), ["bob"]);
        assert_eq!(cap(r"\d+(?!\d|px)", "10px 20em"), ["20"]);
        assert_eq!(cap(r"(?<=\$)\d+", "cost $42 now"), ["42"]);
        assert_eq!(cap(r"(?<!\$)\b\d+", "$42 17"), ["17"]);
        assert!(m(r"^(?=.*\d)(?=.*[a-z]).{6,}$", "abc123"));
        assert!(!m(r"^(?=.*\d)(?=.*[a-z]).{6,}$", "abcdef"));
        assert_eq!(cap(r"(?<=(\w)=)\d", "a=1"), ["1", "a"]);
        assert!(Regex::new("(?=a)*").is_err());
    }

    #[test]
    fn backtracking_is_bounded() {
        let s = "a".repeat(40) + "!";
        let t: Vec<char> = s.chars().collect();
        let r = Regex::new(r"^(a|a)*\1(?=x)$").unwrap();
        assert!(r.find(&t).is_err());
    }

    #[test]
    fn no_blowup() {
        // 回溯引擎会卡死的模式在这里是线性的
        let s = "a".repeat(5000) + "!";
        assert!(!m("^(a+)+$", &s));
    }
}
