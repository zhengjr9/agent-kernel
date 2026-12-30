//! 一个小的正则引擎，给 CRD schema 的 `pattern` 用（Kubernetes 用 Go 的 RE2 语法，这里覆盖常用的部分）。
//!
//! 支持：字面字符、`.`、字符类 `[a-z0-9_-]` / `[^…]`（类里可以写 `\d \w \s`）、`\d \D \w \W \s \S \b \B`
//! 和转义的元字符、`^` `$`、分组 `( )` / `(?: )`、`|`、量词 `* + ? {n} {n,} {n,m}`（后面带 `?` 的非贪婪
//! 量词按同样的语义处理，只影响找到哪个匹配，不影响有没有匹配）。和 Go 的 `MatchString` 一样不锚定：
//! 字符串里任何位置匹配上就算。回溯实现，带步数上限，防止病态的模式卡住 API 服务器。
//! 不支持：命名分组、反向引用、Unicode 类（`\p{…}`）、标志（`(?i)` 只支持开头的整个模式大小写不敏感）。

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
    Repeat(Box<Node>, usize, Option<usize>),
}

#[derive(Debug, Clone)]
pub struct Regex {
    node: Node,
    icase: bool,
}

const STEP_LIMIT: usize = 200_000;

struct Parser<'a> {
    s: &'a [char],
    i: usize,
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
        let mut alts = vec![self.concat()?];
        while self.eat('|') {
            alts.push(self.concat()?);
        }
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
    fn quant(&mut self, atom: Node) -> Result<Node, String> {
        let (min, max) = match self.peek() {
            Some('*') => (0, None),
            Some('+') => (1, None),
            Some('?') => (0, Some(1)),
            Some('{') => {
                let save = self.i;
                self.i += 1;
                let num = |p: &mut Self| -> Option<usize> {
                    let st = p.i;
                    while p.peek().is_some_and(|c| c.is_ascii_digit()) {
                        p.i += 1;
                    }
                    p.s[st..p.i].iter().collect::<String>().parse().ok()
                };
                let Some(a) = num(self) else {
                    // 不是量词的 `{`：当字面字符
                    self.i = save;
                    return Ok(atom);
                };
                let b = if self.eat(',') { num(self) } else { Some(a) };
                if !self.eat('}') {
                    self.i = save;
                    return Ok(atom);
                }
                if b.is_some_and(|b| b < a) || a > 1000 || b.is_some_and(|b| b > 1000) {
                    return Err("invalid repeat count".into());
                }
                self.i -= 1;
                (a, b)
            }
            _ => return Ok(atom),
        };
        self.i += 1;
        self.eat('?');
        if matches!(atom, Node::Start | Node::End | Node::WordB(_)) {
            return Err("missing argument to repetition operator".into());
        }
        let n = Node::Repeat(Box::new(atom), min, max);
        if matches!(self.peek(), Some('*' | '+' | '?')) {
            return Err("invalid nested repetition operator".into());
        }
        Ok(n)
    }
    fn escape(
        &mut self,
        in_class: bool,
    ) -> Result<Result<char, (Vec<(char, char)>, bool)>, String> {
        let c = self.peek().ok_or("trailing backslash")?;
        self.i += 1;
        Ok(match c {
            'd' => Err((digit(), false)),
            'D' => Err((digit(), true)),
            'w' => Err((word(), false)),
            'W' => Err((word(), true)),
            's' => Err((space(), false)),
            'S' => Err((space(), true)),
            'n' => Ok('\n'),
            't' => Ok('\t'),
            'r' => Ok('\r'),
            'f' => Ok('\x0c'),
            'v' => Ok('\x0b'),
            'x' => {
                let h: String = self
                    .s
                    .get(self.i..self.i + 2)
                    .ok_or("bad \\x escape")?
                    .iter()
                    .collect();
                self.i += 2;
                Ok(
                    char::from_u32(u32::from_str_radix(&h, 16).map_err(|_| "bad \\x escape")?)
                        .ok_or("bad \\x escape")?,
                )
            }
            'b' | 'B' if !in_class => return Err("\\b handled by caller".into()),
            'p' | 'P' => return Err("unicode classes (\\p) are not supported".into()),
            c if c.is_ascii_alphanumeric() => return Err(format!("invalid escape sequence \\{c}")),
            c => Ok(c),
        })
    }
    fn atom(&mut self) -> Result<Node, String> {
        let c = self.peek().ok_or("unexpected end")?;
        self.i += 1;
        Ok(match c {
            '.' => Node::Any,
            '^' => Node::Start,
            '$' => Node::End,
            '*' | '+' | '?' => return Err("missing argument to repetition operator".into()),
            '(' => {
                if self.eat('?') {
                    if !self.eat(':') {
                        return Err("only (?:...) groups are supported".into());
                    }
                }
                let n = self.alt()?;
                if !self.eat(')') {
                    return Err("missing closing )".into());
                }
                n
            }
            ')' => return Err("unexpected )".into()),
            '[' => self.class()?,
            '\\' => {
                if self.eat('b') {
                    return Ok(Node::WordB(true));
                }
                if self.eat('B') {
                    return Ok(Node::WordB(false));
                }
                match self.escape(false)? {
                    Ok(c) => Node::Char(c),
                    Err((r, neg)) => Node::Class(r, neg),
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
            let c = self.peek().ok_or("missing closing ]")?;
            if c == ']' && !first {
                self.i += 1;
                break;
            }
            first = false;
            self.i += 1;
            let lo = if c == '\\' {
                match self.escape(true)? {
                    Ok(c) => c,
                    Err((r, false)) => {
                        ranges.extend(r);
                        continue;
                    }
                    Err((_, true)) => {
                        return Err("negated classes inside [...] are not supported".into())
                    }
                }
            } else if c == '[' && self.peek() == Some(':') {
                // POSIX 类 [:alpha:] 这类
                let end = self.s[self.i..]
                    .windows(2)
                    .position(|w| w == [':', ']'])
                    .ok_or("bad POSIX class")?;
                let name: String = self.s[self.i + 1..self.i + end].iter().collect();
                self.i += end + 2;
                ranges.extend(match name.as_str() {
                    "alpha" => vec![('a', 'z'), ('A', 'Z')],
                    "digit" => digit(),
                    "alnum" => vec![('a', 'z'), ('A', 'Z'), ('0', '9')],
                    "upper" => vec![('A', 'Z')],
                    "lower" => vec![('a', 'z')],
                    "space" => space(),
                    "xdigit" => vec![('0', '9'), ('a', 'f'), ('A', 'F')],
                    "word" => word(),
                    _ => return Err(format!("unknown POSIX class {name}")),
                });
                continue;
            } else {
                c
            };
            if self.peek() == Some('-') && self.s.get(self.i + 1).is_some_and(|c| *c != ']') {
                self.i += 1;
                let hc = self.peek().ok_or("missing closing ]")?;
                self.i += 1;
                let hi = if hc == '\\' {
                    match self.escape(true)? {
                        Ok(c) => c,
                        Err(_) => return Err("bad character class range".into()),
                    }
                } else {
                    hc
                };
                if hi < lo {
                    return Err(format!("invalid character class range {lo}-{hi}"));
                }
                ranges.push((lo, hi));
            } else {
                ranges.push((lo, lo));
            }
        }
        Ok(Node::Class(ranges, neg))
    }
}

impl Regex {
    pub fn new(pat: &str) -> Result<Regex, String> {
        let (icase, pat) = match pat.strip_prefix("(?i)") {
            Some(p) => (true, p),
            None => (false, pat),
        };
        let chars: Vec<char> = pat.chars().collect();
        let mut p = Parser { s: &chars, i: 0 };
        let node = p.alt()?;
        if p.i != chars.len() {
            return Err("unexpected )".into());
        }
        Ok(Regex { node, icase })
    }

    /// 字符串里有没有地方匹配上；步数用完时返回 Err。长字符串在大栈的线程里匹配（回溯的深度跟着长度走）。
    pub fn is_match(&self, s: &str) -> Result<bool, String> {
        if s.len() > 100_000 {
            return Err("value is too long to check against the pattern".into());
        }
        if s.len() > 1_000 {
            let (me, s) = (self.clone(), s.to_string());
            return std::thread::Builder::new()
                .stack_size(256 << 20)
                .spawn(move || me.is_match_here(&s))
                .map_err(|e| e.to_string())?
                .join()
                .map_err(|_| "pattern matcher failed".to_string())?;
        }
        self.is_match_here(s)
    }

    /// 最左边的匹配（和 Go 的 `FindString` 一样，同一个起点上按回溯的先后取第一个）：
    /// 返回匹配的字符下标范围 `[开始, 结束)`；步数用完时返回 Err。CEL 的 `find` / `findAll` 用。
    pub fn find_from(&self, s: &str, from: usize) -> Result<Option<(usize, usize)>, String> {
        if s.len() > 100_000 {
            return Err("value is too long to check against the pattern".into());
        }
        let text: Vec<char> = if self.icase {
            s.chars().flat_map(|c| c.to_lowercase()).collect()
        } else {
            s.chars().collect()
        };
        let m = Matcher {
            t: &text,
            steps: std::cell::Cell::new(0),
            icase: self.icase,
        };
        for start in from..=text.len() {
            let mut end = None;
            if m.run(&self.node, start, &mut |j| {
                end = Some(j);
                true
            }) {
                return Ok(end.map(|e| (start, e)));
            }
            if m.over() {
                return Err("pattern is too expensive to evaluate".into());
            }
        }
        Ok(None)
    }

    fn is_match_here(&self, s: &str) -> Result<bool, String> {
        let text: Vec<char> = if self.icase {
            s.chars().flat_map(|c| c.to_lowercase()).collect()
        } else {
            s.chars().collect()
        };
        let m = Matcher {
            t: &text,
            steps: std::cell::Cell::new(0),
            icase: self.icase,
        };
        for start in 0..=text.len() {
            if m.run(&self.node, start, &mut |_| true) {
                return Ok(true);
            }
            if m.over() {
                return Err("pattern is too expensive to evaluate".into());
            }
        }
        Ok(false)
    }
}

struct Matcher<'a> {
    t: &'a [char],
    steps: std::cell::Cell<usize>,
    icase: bool,
}

fn is_word(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

impl Matcher<'_> {
    fn over(&self) -> bool {
        self.steps.get() > STEP_LIMIT
    }
    fn run(&self, n: &Node, i: usize, k: &mut dyn FnMut(usize) -> bool) -> bool {
        self.steps.set(self.steps.get() + 1);
        if self.over() {
            return false;
        }
        match n {
            Node::Char(c) => {
                let want = if self.icase {
                    c.to_lowercase().next().unwrap_or(*c)
                } else {
                    *c
                };
                self.t.get(i) == Some(&want) && k(i + 1)
            }
            Node::Any => self.t.get(i).is_some_and(|c| *c != '\n') && k(i + 1),
            Node::Class(r, neg) => match self.t.get(i) {
                Some(&c) => {
                    let hit = r.iter().any(|(a, b)| {
                        (*a..=*b).contains(&c)
                            || (self.icase
                                && c.to_uppercase()
                                    .next()
                                    .is_some_and(|u| (*a..=*b).contains(&u)))
                    });
                    hit != *neg && k(i + 1)
                }
                None => false,
            },
            Node::Start => i == 0 && k(i),
            Node::End => i == self.t.len() && k(i),
            Node::WordB(want) => {
                let a = i > 0 && is_word(self.t[i - 1]);
                let b = self.t.get(i).is_some_and(|c| is_word(*c));
                ((a != b) == *want) && k(i)
            }
            Node::Alt(v) => v.iter().any(|x| self.run(x, i, k)),
            Node::Concat(v) => self.seq(v, i, k),
            Node::Repeat(x, min, max) => self.rep(x, *min, *max, 0, i, k),
        }
    }
    fn seq(&self, v: &[Node], i: usize, k: &mut dyn FnMut(usize) -> bool) -> bool {
        match v.split_first() {
            None => k(i),
            Some((first, rest)) => self.run(first, i, &mut |j| self.seq(rest, j, k)),
        }
    }
    fn rep(
        &self,
        x: &Node,
        min: usize,
        max: Option<usize>,
        count: usize,
        i: usize,
        k: &mut dyn FnMut(usize) -> bool,
    ) -> bool {
        if max.is_none_or(|m| count < m) {
            // 已经够最少次数以后，空匹配不再往下转（防止死循环）
            let more = self.run(x, i, &mut |j| {
                (j != i || count < min) && self.rep(x, min, max, count + 1, j, k)
            });
            if more {
                return true;
            }
        }
        count >= min && k(i)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(p: &str, s: &str) -> bool {
        Regex::new(p).unwrap().is_match(s).unwrap()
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
        assert!(m(r"^[a-z0-9]([-a-z0-9]*[a-z0-9])?$", "my-app-1"));
        assert!(!m(r"^[a-z0-9]([-a-z0-9]*[a-z0-9])?$", "my-app-"));
        assert!(m(r"^v\d+(\.\d+){0,2}$", "v1.2.3"));
        assert!(!m(r"^v\d+(\.\d+){0,2}$", "v1.2.3.4"));
        assert!(m("^(?:a|b)*c$", "ababc"));
        assert!(m("(?i)^hello$", "HeLLo"));
        assert!(m(r"\bcat\b", "a cat sat"));
        assert!(!m(r"\bcat\b", "concatenate"));
        assert!(m("^[^/]+$", "abc"));
        assert!(!m("^[^/]+$", "a/c"));
        assert!(m("^[[:alpha:]]+$", "Abc"));
        assert!(m("^a{2,}$", "aaaa") && !m("^a{2,}$", "a"));
        assert!(m("^(a*)*b$", "aaab"));
        assert!(Regex::new("(").is_err());
        assert!(Regex::new("a**").is_err());
        assert!(Regex::new("[z-a]").is_err());
        assert!(Regex::new(r"\p{L}").is_err());
    }

    #[test]
    fn pathological_patterns_hit_the_step_limit() {
        let r = Regex::new("^(a+)+$").unwrap();
        let s = "a".repeat(40) + "!";
        assert!(r.is_match(&s).is_err());
    }
}
