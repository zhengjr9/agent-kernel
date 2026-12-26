//! 小正则引擎（`match?` / `match` 用）：Thompson NFA + Pike VM，不回溯、不递归匹配，
//! 时间是 O(文本长度 × 模式长度)，内核的小栈也不会被病态模式撑爆。
//!
//! 支持：字面字符、`.`、字符类 `[a-z0-9_-]` / `[^…]`（类里可以写 `\d \w \s`）、`\d \D \w \W \s \S \b \B`、
//! 转义的元字符、`^` `$`、捕获分组 `( )` 和不捕获的 `(?: )`、`|`、量词 `* + ? {n} {n,} {n,m}`
//! （后面带 `?` 是非贪婪），开头的 `(?i)` 表示整个模式不区分大小写。和多数语言的 search 一样不锚定。
//! 不支持：反向引用、命名分组、环视、Unicode 类。
use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

const MAX_PROG: usize = 4096;
const MAX_NEST: usize = 32;
/// 每次匹配最多推进这么多个线程步
pub const STEP_LIMIT: usize = 4_000_000;

#[derive(Debug, Clone)]
enum Node {
    Char(char),
    Any,
    Class(Vec<(char, char)>, bool),
    Start,
    End,
    WordB(bool),
    Alt(Vec<Node>),
    Concat(Vec<Node>),
    Repeat(Box<Node>, usize, Option<usize>, bool),
    Group(Box<Node>, Option<usize>),
}

#[derive(Debug, Clone)]
enum Inst {
    Char(char),
    Any,
    Class(Vec<(char, char)>, bool),
    Start,
    End,
    WordB(bool),
    Split(usize, usize),
    Jmp(usize),
    Save(usize),
    Match,
}

#[derive(Debug, Clone)]
pub struct Regex {
    prog: Vec<Inst>,
    groups: usize,
    icase: bool,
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
        if matches!(atom, Node::Start | Node::End | Node::WordB(_)) {
            return Err("nothing to repeat".into());
        }
        Ok(Node::Repeat(Box::new(atom), min, max, lazy))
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
                let cap = if self.s[self.i..].starts_with(&['?', ':']) {
                    self.i += 2;
                    None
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
                    Node::Class(r, neg)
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
        Ok(Node::Class(ranges, neg))
    }
}

struct Emit {
    prog: Vec<Inst>,
}

impl Emit {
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
            Node::Class(r, neg) => drop(self.push(Inst::Class(r.clone(), *neg))?),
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
                        // L: split body, end; body; jmp L
                        let l = self.push(Inst::Split(0, 0))?;
                        self.node(x)?;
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
        };
        let node = p.alt()?;
        if p.i != chars.len() {
            return Err("unexpected )".into());
        }
        let mut e = Emit { prog: Vec::new() };
        e.push(Inst::Save(0))?;
        e.node(&node)?;
        e.push(Inst::Save(1))?;
        e.push(Inst::Match)?;
        Ok(Regex {
            prog: e.prog,
            groups: p.groups,
            icase,
        })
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
        let nslots = 2 * (self.groups + 1);
        let n = self.prog.len();
        let mut clist: Vec<(usize, Vec<Option<usize>>)> = Vec::new();
        let mut nlist: Vec<(usize, Vec<Option<usize>>)> = Vec::new();
        let mut seen = vec![usize::MAX; n];
        let mut matched: Option<Vec<Option<usize>>> = None;
        let mut steps = 0usize;
        for pos in 0..=text.len() {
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
                    (Inst::Class(r, neg), Some(c)) => {
                        let raw = text[pos];
                        let hit = r.iter().any(|(a, b)| {
                            (*a..=*b).contains(&c)
                                || (*a..=*b).contains(&raw)
                                || (self.icase
                                    && raw
                                        .to_uppercase()
                                        .next()
                                        .is_some_and(|u| (*a..=*b).contains(&u)))
                        });
                        hit != *neg
                    }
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
        Ok(matched.map(|caps| {
            (0..=self.groups)
                .map(|g| match (caps[2 * g], caps[2 * g + 1]) {
                    (Some(a), Some(b)) => Some((a, b)),
                    _ => None,
                })
                .collect()
        }))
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
    fn no_blowup() {
        // 回溯引擎会卡死的模式在这里是线性的
        let s = "a".repeat(5000) + "!";
        assert!(!m("^(a+)+$", &s));
    }
}
