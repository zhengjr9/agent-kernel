//! shell（`shell.rs`）的语法：源码 → 命令列表（`;` `&` 换行）→ 与或链（`&&` `||`）→ 管道（`|`）→ 命令。
//!
//! 命令有这几种：
//!
//! - **简单命令**：（跳过开头的 `名字=值` 赋值后）第一个词是内置命令、已经定义的函数，或者只有赋值和重定向。
//!   按 sh 的规则切词：单引号里原样、双引号里展开 `$X` / `${…}` / `$(…)` / 反引号、`$'…'` 里的 C 转义、
//!   反斜杠转义下一个字符、`#` 注释；重定向 `<` `>` `>>` `>|` `<>` `n>` `n>&m` `n<&m` `n>&-` `&>` `&>>`、
//!   here-doc `<<` / `<<-`（分隔符加了引号时正文不展开）和 here-string `<<<`。
//! - **复合命令**：`{ …; }`、`( … )`、`if` / `elif` / `else` / `fi`、`for 名字 [in 词…]; do …; done`、
//!   `for ((初始; 条件; 步进))`、`while` / `until … do … done`、`case 词 in 模式|模式) …;; esac`、`[[ … ]]`、
//!   `(( 算术 ))`，后面可以跟重定向；函数定义 `名字() 复合命令` 和 `function 名字 复合命令`。
//! - **AgentScript**：其余的。原文基本照搬给 AgentScript：双引号字符串原样（`\"` 之类的转义也原样留给
//!   AgentScript），`( … )` 和 `\ ` 注释原样，`<` `>` 是比较词不是重定向。只在下面几处和 sh 一样：
//!   `|` `||` `&&` `&`、换行、定义（`: 名字 … ;`）外面的 `;`、在 `( … )` 里时单独的 `)` 分开命令；
//!   `$X` 和 `$(…)` 展开（不在字符串里时原样插进源码，在字符串里时按 AgentScript 的字符串转义插进去）；
//!   单引号 `'…'` 变成一个 AgentScript 字符串、里面不展开。
//!
//! 没写完的输入（引号、`$(`、复合命令、行尾的 `|` `&&` `\`、here-doc 的正文）报 [`Error::Incomplete`]，
//! 终端接着读下一行（`> ` 提示符）再整个重新解析。这里只管语法，不碰会话状态。
use std::sync::{Arc, OnceLock};

/// 一个 shell 词由几段拼起来。
#[derive(Debug, Clone, PartialEq)]
pub enum Part {
    /// 没加引号的字面字符（会做路径名展开，不切分）
    Lit(String),
    /// 引号里的（或者反斜杠转义的）字面字符
    Quoted(String),
    /// `$X`、`${…}`、`$((…))`（写成 `((表达式`）；第二项：在双引号里（不切分、不做路径名展开）
    Param(String, bool),
    /// 命令替换 `$(…)` / 反引号；第二项同上
    Sub(List, bool),
    /// 词首没加引号的 `~`
    Tilde,
}

pub type Word = Vec<Part>;

/// AgentScript 命令的一段。
#[derive(Debug, Clone, PartialEq)]
pub enum SPart {
    /// 原样的源码
    Code(String),
    /// `$X`：值插进源码；第二项：在字符串里面（按字符串转义插进去）
    Var(String, bool),
    /// `$(…)`：输出插进源码；第二项同上
    Sub(List, bool),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ROp {
    /// `<`
    In,
    /// `>`
    Out,
    /// `>>`
    Append,
    /// `>|`
    Clobber,
    /// `<>`
    RdWr,
    /// `n<&m`
    DupIn,
    /// `n>&m`
    DupOut,
    /// `<<` / `<<-`（strip：去掉正文每行开头的 tab）
    Here { strip: bool },
    /// `<<<`
    HereStr,
    /// `&>`
    OutErr,
    /// `&>>`
    AppendErr,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Redir {
    /// 写了的文件描述符（`2>` 的 2）
    pub fd: Option<u32>,
    pub op: ROp,
    /// 文件名 / 目标描述符 / here-string 的词
    pub target: Word,
    /// here-doc 的正文（读到正文那一行时填上）
    pub here: Option<Arc<OnceLock<Word>>>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Assign {
    pub name: String,
    pub value: Word,
    /// `X+=…`
    pub append: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Cmd {
    Simple {
        assigns: Vec<Assign>,
        words: Vec<Word>,
        redirs: Vec<Redir>,
    },
    Script {
        assigns: Vec<Assign>,
        src: Vec<SPart>,
        /// 只认写了描述符号的 `2>文件`、`1>&2`、`&>文件`（`<` `>` 本身是 AgentScript 的比较词）
        redirs: Vec<Redir>,
    },
    Compound(Box<Compound>, Vec<Redir>),
    Func(String, Arc<Cmd>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct CaseArm {
    pub pats: Vec<Word>,
    pub body: List,
    /// `;&`：接着跑下一项
    pub fall: bool,
}

/// `[[ … ]]` 里的一个记号。
#[derive(Debug, Clone, PartialEq)]
pub enum CTok {
    W(Word),
    /// `&& || ! ( ) < >`
    Op(String),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Compound {
    Group(List),
    Sub(List),
    If(Vec<(List, List)>, Option<List>),
    For(String, Option<Vec<Word>>, List),
    ForArith([String; 3], List),
    Loop { cond: List, body: List, until: bool },
    Case(Word, Vec<CaseArm>),
    Cond(Vec<CTok>),
    Arith(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Pipeline {
    /// `! 管道`：退出码取反
    pub negate: bool,
    pub cmds: Vec<Cmd>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Conn {
    And,
    Or,
}

/// 一条与或链（`a && b || c`），以 `;`、`&`、换行或结尾结束。`&` 结尾的整条链在后台跑（一个作业）。
#[derive(Debug, Clone, PartialEq)]
pub struct AndOr {
    pub first: Pipeline,
    pub rest: Vec<(Conn, Pipeline)>,
    /// 原文（作业列表里显示）
    pub text: String,
    pub bg: bool,
}

pub type List = Vec<AndOr>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// 没写完：再读一行接着解析
    Incomplete(String),
    Syntax(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Error::Incomplete(m) => write!(f, "syntax error: unexpected end of file ({m})"),
            Error::Syntax(m) => f.write_str(m),
        }
    }
}

type R<T> = Result<T, Error>;

fn inc<T>(m: &str) -> R<T> {
    Err(Error::Incomplete(m.into()))
}

fn syn<T>(m: impl Into<String>) -> R<T> {
    Err(Error::Syntax(m.into()))
}

const RESERVED: &[&str] = &[
    "if", "then", "elif", "else", "fi", "for", "in", "do", "done", "while", "until", "case",
    "esac", "{", "}", "!", "function", "[[", "]]",
];

struct P<'a> {
    c: Vec<char>,
    i: usize,
    known: &'a dyn Fn(&str) -> bool,
    /// 这次解析里定义的函数（后面的命令按 shell 命令切）
    funcs: Vec<String>,
    /// 等正文的 here-doc：(分隔符, 去 tab, 分隔符加了引号, 正文)
    #[allow(clippy::type_complexity)]
    pending: Vec<(String, bool, bool, Arc<OnceLock<Word>>)>,
    /// 在几层 `( … )` / `$( … )` 里
    paren: u32,
}

fn is_name_start(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_'
}

fn is_name(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

fn is_blank(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\r')
}

/// shell 词在这些字符处结束（没加引号时）。
fn is_meta(c: char) -> bool {
    is_blank(c) || matches!(c, '\n' | '|' | '&' | ';' | '<' | '>' | '(' | ')')
}

/// 源码 → 命令列表。`known` 判断一个词是不是内置命令或者函数（决定这条命令按 shell 还是 AgentScript 切）。
pub fn parse(src: &str, known: &dyn Fn(&str) -> bool) -> Result<List, Error> {
    let mut p = P {
        c: src.chars().collect(),
        i: 0,
        known,
        funcs: Vec::new(),
        pending: Vec::new(),
        paren: 0,
    };
    let l = p.list(&[])?;
    if p.i < p.c.len() {
        return syn(p.unexpected());
    }
    if !p.pending.is_empty() {
        let d = p.pending[0].0.clone();
        return inc(&format!("here-document delimited by `{d}'"));
    }
    Ok(l)
}

impl P<'_> {
    fn peek(&self) -> Option<char> {
        self.c.get(self.i).copied()
    }

    fn at(&self, k: usize) -> Option<char> {
        self.c.get(self.i + k).copied()
    }

    fn rest_starts(&self, s: &str) -> bool {
        s.chars().enumerate().all(|(k, c)| self.at(k) == Some(c))
    }

    /// 跳过空格、tab、续行（`\` 换行）和注释（不吃换行）。
    fn blanks(&mut self) {
        loop {
            match self.peek() {
                Some(c) if is_blank(c) => self.i += 1,
                Some('\\') if self.at(1) == Some('\n') => self.i += 2,
                Some('#') => {
                    while self.peek().is_some_and(|c| c != '\n') {
                        self.i += 1;
                    }
                }
                _ => return,
            }
        }
    }

    /// 吃掉一个换行，读等着的 here-doc 正文。
    fn newline(&mut self) -> R<()> {
        self.i += 1;
        let pending = std::mem::take(&mut self.pending);
        for (delim, strip, quoted, slot) in pending {
            let mut body = String::new();
            loop {
                let end = self.c[self.i..]
                    .iter()
                    .position(|c| *c == '\n')
                    .map(|k| self.i + k);
                let line: String = self.c[self.i..end.unwrap_or(self.c.len())].iter().collect();
                let Some(end) = end else {
                    // 最后一行没有换行：是分隔符就结束，不然分隔符那一行还没来
                    let l = if strip {
                        line.trim_start_matches('\t')
                    } else {
                        &line
                    };
                    if l == delim {
                        self.i = self.c.len();
                        break;
                    }
                    return inc(&format!("here-document delimited by `{delim}'"));
                };
                self.i = end + 1;
                let line = if strip {
                    line.trim_start_matches('\t').to_string()
                } else {
                    line
                };
                if line == delim {
                    break;
                }
                body.push_str(&line);
                body.push('\n');
            }
            let w = if quoted {
                vec![Part::Quoted(body)]
            } else {
                heredoc_word(&body, self.known)?
            };
            let _ = slot.set(w);
        }
        Ok(())
    }

    /// 跳过空白、注释和换行。
    fn linebreak(&mut self) -> R<()> {
        loop {
            self.blanks();
            if self.peek() == Some('\n') {
                self.newline()?;
            } else {
                return Ok(());
            }
        }
    }

    /// 当前位置的控制运算符。
    fn op(&self) -> Option<&'static str> {
        match (self.peek()?, self.at(1)) {
            ('|', Some('|')) => Some("||"),
            ('&', Some('&')) => Some("&&"),
            ('&', Some('>')) => None,
            (';', Some(';')) => Some(";;"),
            (';', Some('&')) => Some(";&"),
            ('|', _) => Some("|"),
            ('&', _) => Some("&"),
            (';', _) => Some(";"),
            (')', _) => Some(")"),
            ('\n', _) => Some("newline"),
            _ => None,
        }
    }

    fn unexpected(&self) -> String {
        if self.peek().is_none() {
            return "syntax error near unexpected token `newline'".into();
        }
        match self.op() {
            Some(o) => format!("syntax error near unexpected token `{o}'"),
            None => {
                let w = self.raw_word();
                format!(
                    "syntax error near unexpected token `{}'",
                    if w.is_empty() {
                        self.peek().map(String::from).unwrap_or_default()
                    } else {
                        w
                    }
                )
            }
        }
    }

    /// 当前位置的原文词（到元字符为止），判断保留字和命令名用。
    fn raw_word(&self) -> String {
        let mut k = 0;
        while self.at(k).is_some_and(|c| !is_meta(c)) {
            k += 1;
        }
        self.c[self.i..self.i + k].iter().collect()
    }

    fn eat_word(&mut self, w: &str) -> bool {
        if self.raw_word() == w {
            self.i += w.chars().count();
            true
        } else {
            false
        }
    }

    fn expect(&mut self, w: &str) -> R<()> {
        self.linebreak()?;
        if self.eat_word(w) {
            return Ok(());
        }
        if self.peek().is_none() {
            return inc(&format!("expecting `{w}'"));
        }
        syn(self.unexpected())
    }

    /// 命令列表，到 `term` 里的保留字（或者 `)`、`;;`）为止。
    fn list(&mut self, term: &[&str]) -> R<List> {
        let mut out = Vec::new();
        loop {
            self.linebreak()?;
            let Some(c) = self.peek() else {
                if !term.is_empty() {
                    return inc(&format!("expecting `{}'", term[0]));
                }
                break;
            };
            if c == ')' && (self.paren > 0 || term.contains(&")")) {
                break;
            }
            if matches!(self.op(), Some(";;" | ";&")) && term.contains(&";;") {
                break;
            }
            let w = self.raw_word();
            if term.contains(&w.as_str()) {
                break;
            }
            let start = self.i;
            let (first, rest) = self.and_or()?;
            let text: String = self.c[start..self.i].iter().collect();
            self.blanks();
            let bg = match self.op() {
                Some(";") => {
                    self.i += 1;
                    false
                }
                Some("&") => {
                    self.i += 1;
                    true
                }
                Some("newline") => {
                    self.newline()?;
                    false
                }
                Some(";;" | ";&") if term.contains(&";;") => false,
                Some(")") if self.paren > 0 || term.contains(&")") => false,
                None if self.peek().is_none() => false,
                None if term.contains(&self.raw_word().as_str()) => false,
                _ => return syn(self.unexpected()),
            };
            out.push(AndOr {
                first,
                rest,
                text: text.trim().replace('\n', " "),
                bg,
            });
        }
        Ok(out)
    }

    #[allow(clippy::type_complexity)]
    fn and_or(&mut self) -> R<(Pipeline, Vec<(Conn, Pipeline)>)> {
        let first = self.pipeline()?;
        let mut rest = Vec::new();
        loop {
            self.blanks();
            let conn = match self.op() {
                Some("&&") => Conn::And,
                Some("||") => Conn::Or,
                _ => break,
            };
            self.i += 2;
            self.linebreak()?;
            if self.peek().is_none() {
                return inc("a command after `&&' / `||'");
            }
            rest.push((conn, self.pipeline()?));
        }
        Ok((first, rest))
    }

    fn pipeline(&mut self) -> R<Pipeline> {
        self.blanks();
        let mut negate = false;
        if self.peek() == Some('!') && self.at(1).is_none_or(is_meta) {
            negate = true;
            self.i += 1;
            self.blanks();
        }
        let mut cmds = vec![self.command()?];
        loop {
            self.blanks();
            if self.op() != Some("|") {
                break;
            }
            self.i += 1;
            self.linebreak()?;
            if self.peek().is_none() {
                return inc("a command after `|'");
            }
            cmds.push(self.command()?);
        }
        Ok(Pipeline { negate, cmds })
    }

    /// `名字=` / `名字+=` 开头时返回 (名字, 追加)。
    fn assign_name(&self) -> Option<(String, bool)> {
        if !self.peek().is_some_and(is_name_start) {
            return None;
        }
        let mut k = 0;
        while self.at(k).is_some_and(is_name) {
            k += 1;
        }
        let name: String = self.c[self.i..self.i + k].iter().collect();
        match (self.at(k), self.at(k + 1)) {
            (Some('='), _) => Some((name, false)),
            (Some('+'), Some('=')) => Some((name, true)),
            _ => None,
        }
    }

    /// 当前位置是不是重定向（`<`、`>`、`2>`、`&>`）。
    fn at_redir(&self) -> bool {
        let mut k = 0;
        while self.at(k).is_some_and(|c| c.is_ascii_digit()) {
            k += 1;
        }
        match self.at(k) {
            Some('<' | '>') => true,
            Some('&') => k == 0 && self.at(1) == Some('>'),
            _ => false,
        }
    }

    fn command(&mut self) -> R<Cmd> {
        self.blanks();
        let Some(c) = self.peek() else {
            return inc("a command");
        };
        if self.op().is_some() {
            return syn(self.unexpected());
        }
        // 复合命令
        let w = self.raw_word();
        if c == '(' {
            if self.at(1) == Some('(') {
                let rest: String = self.c[self.i + 2..].iter().collect();
                if let Some(end) = crate::shexp::arith_end(&rest) {
                    let expr = rest[..end].to_string();
                    self.i += 2 + expr.chars().count() + 2;
                    return self.compound_tail(Compound::Arith(expr));
                }
            }
            self.i += 1;
            self.paren += 1;
            let l = self.list(&[])?;
            self.paren -= 1;
            if self.peek() != Some(')') {
                return inc("expecting `)'");
            }
            self.i += 1;
            return self.compound_tail(Compound::Sub(l));
        }
        match w.as_str() {
            "{" => {
                self.i += 1;
                let l = self.list(&["}"])?;
                self.expect("}")?;
                return self.compound_tail(Compound::Group(l));
            }
            "if" => {
                self.i += 2;
                let mut arms = Vec::new();
                let mut els = None;
                loop {
                    let cond = self.list(&["then"])?;
                    self.expect("then")?;
                    let body = self.list(&["elif", "else", "fi"])?;
                    arms.push((cond, body));
                    self.linebreak()?;
                    if self.eat_word("elif") {
                        continue;
                    }
                    if self.eat_word("else") {
                        els = Some(self.list(&["fi"])?);
                    }
                    self.expect("fi")?;
                    break;
                }
                return self.compound_tail(Compound::If(arms, els));
            }
            "while" | "until" => {
                self.i += w.len();
                let cond = self.list(&["do"])?;
                self.expect("do")?;
                let body = self.list(&["done"])?;
                self.expect("done")?;
                return self.compound_tail(Compound::Loop {
                    cond,
                    body,
                    until: w == "until",
                });
            }
            "for" => {
                self.i += 3;
                return self.for_cmd();
            }
            "case" => {
                self.i += 4;
                return self.case_cmd();
            }
            "[[" => {
                self.i += 2;
                return self.cond_cmd();
            }
            "function" => {
                self.i += 8;
                self.blanks();
                let name = self.raw_word();
                if name.is_empty() || !name.chars().all(|c| is_name(c) || c == '-' || c == '.') {
                    if self.peek().is_none() {
                        return inc("a function name");
                    }
                    return syn(self.unexpected());
                }
                self.i += name.chars().count();
                self.blanks();
                if self.peek() == Some('(') && self.at(1) == Some(')') {
                    self.i += 2;
                }
                return self.func_body(name);
            }
            "then" | "elif" | "else" | "fi" | "do" | "done" | "esac" | "}" | "in" | "]]" => {
                return syn(format!("syntax error near unexpected token `{w}'"));
            }
            _ => {}
        }
        // 函数定义：名字 ( )
        if !w.is_empty() && w.chars().all(|c| is_name(c) || c == '-' || c == '.') {
            let save = self.i;
            self.i += w.chars().count();
            self.blanks();
            if self.peek() == Some('(') {
                self.i += 1;
                self.blanks();
                if self.peek() == Some(')') {
                    self.i += 1;
                    return self.func_body(w);
                }
                return syn("syntax error near unexpected token `('");
            }
            self.i = save;
        }
        let mut assigns = Vec::new();
        while let Some((name, append)) = self.assign_name() {
            self.i += name.chars().count() + if append { 2 } else { 1 };
            let value = self.word()?;
            assigns.push(Assign {
                name,
                value,
                append,
            });
            self.blanks();
        }
        // 第一个词（原文）决定这条命令按什么切
        let head = self.raw_word();
        // `: 名字 … ;` 是 AgentScript 的定义；别的 `:`（`:`、`: ${X:=1}`、`: > 文件`）是 sh 的空命令
        if head == ":" && self.agentscript_def() {
            return self.script_cmd(assigns);
        }
        let shell = head.is_empty()
            || self.at_redir()
            || (self.known)(&head)
            || self.funcs.contains(&head)
            || RESERVED.contains(&head.as_str());
        if shell {
            self.simple(assigns)
        } else {
            self.script_cmd(assigns)
        }
    }

    /// 在 `:` 上：后面是一个普通的名字、这一行后面还有单独的 `;`（定义的结尾）。
    fn agentscript_def(&self) -> bool {
        let line: String = self.c[self.i + 1..]
            .iter()
            .take_while(|c| **c != '\n')
            .collect();
        if !line.starts_with(is_blank) {
            return false;
        }
        let mut toks = line.split_whitespace();
        let Some(name) = toks.next() else {
            return false;
        };
        let plain = name
            .chars()
            .next()
            .is_some_and(|c| !"$\"'`<>&|;(){}#".contains(c));
        plain && toks.any(|t| t == ";")
    }

    fn func_body(&mut self, name: String) -> R<Cmd> {
        self.linebreak()?;
        if self.peek().is_none() {
            return inc("a function body");
        }
        self.funcs.push(name.clone());
        let body = self.command()?;
        if !matches!(body, Cmd::Compound(..)) {
            return syn(format!(
                "{name}: a function body must be a compound command"
            ));
        }
        Ok(Cmd::Func(name, Arc::new(body)))
    }

    /// 复合命令后面的重定向。
    fn compound_tail(&mut self, c: Compound) -> R<Cmd> {
        let mut redirs = Vec::new();
        loop {
            self.blanks();
            if self.at_redir() {
                redirs.push(self.redir()?);
            } else {
                break;
            }
        }
        Ok(Cmd::Compound(Box::new(c), redirs))
    }

    fn for_cmd(&mut self) -> R<Cmd> {
        self.blanks();
        if self.rest_starts("((") {
            let rest: String = self.c[self.i + 2..].iter().collect();
            let Some(end) = crate::shexp::arith_end(&rest) else {
                return inc("expecting `))'");
            };
            let inner = rest[..end].to_string();
            self.i += 2 + inner.chars().count() + 2;
            let parts: Vec<&str> = inner.split(';').collect();
            if parts.len() != 3 {
                return syn("syntax error: for (( init; cond; step ))");
            }
            let three = [
                parts[0].trim().to_string(),
                parts[1].trim().to_string(),
                parts[2].trim().to_string(),
            ];
            self.blanks();
            if self.peek() == Some(';') {
                self.i += 1;
            }
            self.expect("do")?;
            let body = self.list(&["done"])?;
            self.expect("done")?;
            return self.compound_tail(Compound::ForArith(three, body));
        }
        let name = self.raw_word();
        if name.is_empty() || !name.starts_with(is_name_start) || !name.chars().all(is_name) {
            if self.peek().is_none() {
                return inc("a variable name after `for'");
            }
            return syn(format!("`{name}': not a valid identifier"));
        }
        self.i += name.chars().count();
        self.linebreak()?;
        let mut words = None;
        if self.eat_word("in") {
            let mut ws = Vec::new();
            loop {
                self.blanks();
                match self.peek() {
                    None => return inc("expecting `do'"),
                    Some(';') if self.op() == Some(";") => {
                        self.i += 1;
                        break;
                    }
                    Some('\n') => break,
                    Some(c) if is_meta(c) => return syn(self.unexpected()),
                    _ => ws.push(self.word()?),
                }
            }
            words = Some(ws);
        } else if self.peek() == Some(';') {
            self.i += 1;
        }
        self.expect("do")?;
        let body = self.list(&["done"])?;
        self.expect("done")?;
        self.compound_tail(Compound::For(name, words, body))
    }

    fn case_cmd(&mut self) -> R<Cmd> {
        self.blanks();
        if self.peek().is_none() {
            return inc("a word after `case'");
        }
        let word = self.word()?;
        self.expect("in")?;
        let mut arms = Vec::new();
        loop {
            self.linebreak()?;
            if self.peek().is_none() {
                return inc("expecting `esac'");
            }
            if self.eat_word("esac") {
                break;
            }
            if self.peek() == Some('(') {
                self.i += 1;
            }
            let mut pats = Vec::new();
            loop {
                self.blanks();
                match self.peek() {
                    None => return inc("expecting `)'"),
                    Some(c) if is_meta(c) => return syn(self.unexpected()),
                    _ => {}
                }
                pats.push(self.word()?);
                self.blanks();
                match self.peek() {
                    Some('|') => self.i += 1,
                    Some(')') => {
                        self.i += 1;
                        break;
                    }
                    None => return inc("expecting `)'"),
                    _ => return syn(self.unexpected()),
                }
            }
            let body = self.list(&["esac", ";;"])?;
            self.blanks();
            let fall = match self.op() {
                Some(";;") => {
                    self.i += 2;
                    false
                }
                Some(";&") => {
                    self.i += 2;
                    true
                }
                _ => false,
            };
            arms.push(CaseArm { pats, body, fall });
        }
        self.compound_tail(Compound::Case(word, arms))
    }

    fn cond_cmd(&mut self) -> R<Cmd> {
        let mut toks = Vec::new();
        loop {
            self.blanks();
            match self.peek() {
                None => return inc("expecting `]]'"),
                Some('\n') => {
                    self.newline()?;
                    continue;
                }
                _ => {}
            }
            if self.eat_word("]]") {
                break;
            }
            if self.rest_starts("&&") || self.rest_starts("||") {
                let two: String = self.c[self.i..self.i + 2].iter().collect();
                self.i += 2;
                toks.push(CTok::Op(two));
                continue;
            }
            match self.peek().unwrap() {
                c @ ('(' | ')' | '<' | '>') => {
                    self.i += 1;
                    toks.push(CTok::Op(c.to_string()));
                    continue;
                }
                '!' if self.at(1).is_none_or(is_meta) => {
                    self.i += 1;
                    toks.push(CTok::Op("!".into()));
                    continue;
                }
                c if is_meta(c) => return syn(self.unexpected()),
                _ => {}
            }
            // =~ 右边的正则：( ) | 也是正则的一部分
            let regex =
                matches!(toks.last(), Some(CTok::W(w)) if w == &vec![Part::Lit("=~".into())]);
            if regex {
                toks.push(CTok::W(self.regex_word()?));
            } else {
                toks.push(CTok::W(self.word()?));
            }
        }
        self.compound_tail(Compound::Cond(toks))
    }

    /// `[[ x =~ 正则 ]]` 的正则：到空白为止，括号和 `|` 算在里面。
    fn regex_word(&mut self) -> R<Word> {
        let mut w: Word = Vec::new();
        let mut depth = 0;
        loop {
            match self.peek() {
                None => return inc("expecting `]]'"),
                Some('(') => {
                    depth += 1;
                    push_lit(&mut w, false, "(");
                    self.i += 1;
                }
                Some(')') if depth > 0 => {
                    depth -= 1;
                    push_lit(&mut w, false, ")");
                    self.i += 1;
                }
                Some('|') if depth > 0 => {
                    push_lit(&mut w, false, "|");
                    self.i += 1;
                }
                Some(c) if is_meta(c) => break,
                _ => {
                    let part = self.word()?;
                    for p in part {
                        match p {
                            Part::Lit(s) => push_lit(&mut w, false, &s),
                            Part::Quoted(s) => push_lit(&mut w, true, &s),
                            o => w.push(o),
                        }
                    }
                }
            }
        }
        Ok(w)
    }

    fn simple(&mut self, assigns: Vec<Assign>) -> R<Cmd> {
        let mut words = Vec::new();
        let mut redirs = Vec::new();
        loop {
            self.blanks();
            let Some(c) = self.peek() else { break };
            if self.at_redir() {
                redirs.push(self.redir()?);
                continue;
            }
            if self.op().is_some() {
                break;
            }
            if c == '(' {
                return syn("syntax error near unexpected token `('");
            }
            words.push(self.word()?);
        }
        Ok(Cmd::Simple {
            assigns,
            words,
            redirs,
        })
    }

    fn redir(&mut self) -> R<Redir> {
        let mut fd = String::new();
        while let Some(d) = self.peek().filter(|c| c.is_ascii_digit()) {
            fd.push(d);
            self.i += 1;
        }
        let fd = if fd.is_empty() {
            None
        } else {
            Some(
                fd.parse::<u32>()
                    .ok()
                    .filter(|n| *n < 64)
                    .ok_or_else(|| Error::Syntax(format!("{fd}: bad file descriptor")))?,
            )
        };
        let ops: &[(&str, ROp)] = &[
            ("&>>", ROp::AppendErr),
            ("&>", ROp::OutErr),
            ("<<<", ROp::HereStr),
            ("<<-", ROp::Here { strip: true }),
            ("<<", ROp::Here { strip: false }),
            ("<>", ROp::RdWr),
            ("<&", ROp::DupIn),
            ("<", ROp::In),
            (">>", ROp::Append),
            (">|", ROp::Clobber),
            (">&", ROp::DupOut),
            (">", ROp::Out),
        ];
        let (s, op) = ops
            .iter()
            .find(|(s, _)| self.rest_starts(s))
            .copied()
            .ok_or_else(|| Error::Syntax(self.unexpected()))?;
        self.i += s.len();
        self.blanks();
        match self.peek() {
            None => return inc("a file name after a redirection"),
            Some(c) if is_meta(c) => return syn(self.unexpected()),
            _ => {}
        }
        if let ROp::Here { strip } = op {
            // 分隔符：原文去掉引号；有引号时正文不展开
            let start = self.i;
            let dw = self.word()?;
            let raw: String = self.c[start..self.i].iter().collect();
            let quoted = raw.contains(['\'', '"', '\\']);
            let delim: String = dw
                .iter()
                .map(|p| match p {
                    Part::Lit(s) | Part::Quoted(s) => s.clone(),
                    Part::Param(e, _) => format!("${e}"),
                    _ => String::new(),
                })
                .collect();
            let slot = Arc::new(OnceLock::new());
            self.pending.push((delim, strip, quoted, slot.clone()));
            return Ok(Redir {
                fd,
                op,
                target: Vec::new(),
                here: Some(slot),
            });
        }
        let target = self.word()?;
        Ok(Redir {
            fd,
            op,
            target,
            here: None,
        })
    }

    /// `$` 后面的东西（已经吃掉 `$`）：变量名、`{…}`、`((…))`、`(…)`。不是变量时返回 None（`$` 是字面的）。
    fn dollar(&mut self, quoted: bool) -> R<Option<Part>> {
        match self.peek() {
            Some('(') if self.at(1) == Some('(') => {
                let rest: String = self.c[self.i + 2..].iter().collect();
                if let Some(end) = crate::shexp::arith_end(&rest) {
                    let expr = &rest[..end];
                    self.i += 2 + expr.chars().count() + 2;
                    return Ok(Some(Part::Param(format!("(({expr}"), quoted)));
                }
                if !rest.contains(')') {
                    return inc("expecting `))'");
                }
                // 不是算术：$( (子 shell) )
                self.i += 1;
                Ok(Some(Part::Sub(self.subst_list()?, quoted)))
            }
            Some('(') => {
                self.i += 1;
                Ok(Some(Part::Sub(self.subst_list()?, quoted)))
            }
            Some('{') => {
                let rest: String = self.c[self.i + 1..].iter().collect();
                let Some(end) = crate::shexp::brace_end(&rest) else {
                    return inc("expecting `}'");
                };
                let name = rest[..end].to_string();
                self.i += 1 + name.chars().count() + 1;
                check_param(&name)?;
                Ok(Some(Part::Param(name, quoted)))
            }
            Some(c @ ('?' | '$' | '!' | '#' | '@' | '*' | '-' | '0'..='9')) => {
                self.i += 1;
                Ok(Some(Part::Param(c.to_string(), quoted)))
            }
            Some(c) if is_name_start(c) => {
                let mut name = String::new();
                while let Some(c) = self.peek().filter(|c| is_name(*c)) {
                    name.push(c);
                    self.i += 1;
                }
                Ok(Some(Part::Param(name, quoted)))
            }
            _ => Ok(None),
        }
    }

    /// `$(` 后面的命令列表，吃掉配对的 `)`。
    fn subst_list(&mut self) -> R<List> {
        self.paren += 1;
        let l = self.list(&[])?;
        self.paren -= 1;
        self.linebreak()?;
        match self.peek() {
            Some(')') => {
                self.i += 1;
                Ok(l)
            }
            None => inc("expecting `)'"),
            _ => syn(self.unexpected()),
        }
    }

    /// 反引号里的命令（已经吃掉开头的 `` ` ``）：`\`` `\\` `\$` 去掉反斜杠，再解析。
    fn backquote(&mut self) -> R<List> {
        let mut s = String::new();
        loop {
            match self.peek() {
                None => return inc("unterminated `"),
                Some('`') => {
                    self.i += 1;
                    break;
                }
                Some('\\') if matches!(self.at(1), Some('`' | '\\' | '$')) => {
                    s.push(self.at(1).unwrap());
                    self.i += 2;
                }
                Some(c) => {
                    s.push(c);
                    self.i += 1;
                }
            }
        }
        let mut p = P {
            c: s.chars().collect(),
            i: 0,
            known: self.known,
            funcs: self.funcs.clone(),
            pending: Vec::new(),
            paren: 0,
        };
        let l = p.list(&[]).map_err(|e| match e {
            Error::Incomplete(m) => Error::Syntax(format!("in `…`: {m}")),
            e => e,
        })?;
        if p.i < p.c.len() {
            return syn(p.unexpected());
        }
        Ok(l)
    }

    /// 一个 shell 词。
    fn word(&mut self) -> R<Word> {
        let mut w: Word = Vec::new();
        while let Some(c) = self.peek() {
            if is_meta(c) {
                break;
            }
            self.i += 1;
            match c {
                '\'' => {
                    let mut s = String::new();
                    loop {
                        match self.peek() {
                            None => return inc("unterminated quote: '"),
                            Some('\'') => {
                                self.i += 1;
                                break;
                            }
                            Some(c) => {
                                s.push(c);
                                self.i += 1;
                            }
                        }
                    }
                    w.push(Part::Quoted(String::new()));
                    push_lit(&mut w, true, &s);
                }
                '$' if self.peek() == Some('\'') => {
                    self.i += 1;
                    let mut s = String::new();
                    loop {
                        match self.peek() {
                            None => return inc("unterminated quote: $'"),
                            Some('\'') => {
                                self.i += 1;
                                break;
                            }
                            Some('\\') if self.at(1).is_some() => {
                                s.push('\\');
                                s.push(self.at(1).unwrap());
                                self.i += 2;
                            }
                            Some(c) => {
                                s.push(c);
                                self.i += 1;
                            }
                        }
                    }
                    w.push(Part::Quoted(String::new()));
                    push_lit(&mut w, true, &c_escapes(&s));
                }
                '"' => {
                    // 空的 "" 也是一个词
                    w.push(Part::Quoted(String::new()));
                    self.dquote(&mut w)?;
                }
                '`' => {
                    let l = self.backquote()?;
                    w.push(Part::Sub(l, false));
                }
                '\\' => match self.peek() {
                    Some('\n') => self.i += 1,
                    Some(n) => {
                        self.i += 1;
                        push_lit(&mut w, true, &n.to_string());
                    }
                    None => return inc("a line after `\\'"),
                },
                '$' => match self.dollar(false)? {
                    Some(p) => w.push(p),
                    None => push_lit(&mut w, false, "$"),
                },
                // 词首没加引号的 `~`（后面是 `/` 或者词结束）：家目录
                '~' if w.is_empty() && self.peek().is_none_or(|n| n == '/' || is_meta(n)) => {
                    w.push(Part::Tilde)
                }
                c => push_lit(&mut w, false, &c.to_string()),
            }
        }
        Ok(w)
    }

    /// 双引号里面（已经吃掉开头的 `"`），到配对的 `"`。
    fn dquote(&mut self, w: &mut Word) -> R<()> {
        loop {
            let Some(c) = self.peek() else {
                return inc("unterminated quote: \"");
            };
            self.i += 1;
            match c {
                '"' => return Ok(()),
                '\\' => match self.peek() {
                    Some('\n') => self.i += 1,
                    Some(n @ ('$' | '"' | '\\' | '`')) => {
                        self.i += 1;
                        push_lit(w, true, &n.to_string());
                    }
                    _ => push_lit(w, true, "\\"),
                },
                '$' => match self.dollar(true)? {
                    Some(p) => w.push(p),
                    None => push_lit(w, true, "$"),
                },
                '`' => {
                    let l = self.backquote()?;
                    w.push(Part::Sub(l, true));
                }
                c => push_lit(w, true, &c.to_string()),
            }
        }
    }

    /// AgentScript 命令：到定义外面的 `;`、`|` `&`、换行、或者（在括号里时）单独的 `)` 为止。
    fn script_cmd(&mut self, assigns: Vec<Assign>) -> R<Cmd> {
        let mut parts: Vec<SPart> = Vec::new();
        let mut code = String::new();
        let mut in_def = false;
        // 上一个字符是空白（下一个字符是词的开头）
        let mut tok_start = true;
        fn flush(parts: &mut Vec<SPart>, code: &mut String) {
            if !code.is_empty() {
                parts.push(SPart::Code(std::mem::take(code)));
            }
        }
        let mut redirs = Vec::new();
        while let Some(c) = self.peek() {
            let next_ws = self.at(1).is_none_or(|c| is_blank(c) || c == '\n');
            // 写了描述符号的重定向：`2>err`、`1>&2`、`&>all`
            if tok_start && (c.is_ascii_digit() || c == '&') && self.at_redir() {
                redirs.push(self.redir()?);
                continue;
            }
            match c {
                '\n' => break,
                c if is_blank(c) => {
                    code.push(c);
                    self.i += 1;
                    tok_start = true;
                    continue;
                }
                '|' | '&' => break,
                // `$(node emit)`、`( "x" emit )`：AgentScript 的块注释整个吃掉了，这里的 `)` 是 shell 的
                ')' if self.paren > 0 => break,
                ';' if !(in_def && tok_start && next_ws) => break,
                ';' => {
                    in_def = false;
                    code.push(';');
                    self.i += 1;
                }
                ':' if tok_start && next_ws => {
                    in_def = true;
                    code.push(':');
                    self.i += 1;
                }
                '"' => {
                    code.push('"');
                    self.i += 1;
                    loop {
                        let Some(c) = self.peek() else {
                            return inc("unterminated string");
                        };
                        self.i += 1;
                        match c {
                            '"' => {
                                code.push('"');
                                break;
                            }
                            '\\' => {
                                code.push('\\');
                                if let Some(n) = self.peek() {
                                    code.push(n);
                                    self.i += 1;
                                }
                            }
                            '$' => match self.dollar(true)? {
                                Some(Part::Sub(l, _)) => {
                                    flush(&mut parts, &mut code);
                                    parts.push(SPart::Sub(l, true));
                                }
                                Some(Part::Param(v, _)) => {
                                    flush(&mut parts, &mut code);
                                    parts.push(SPart::Var(v, true));
                                }
                                _ => code.push('$'),
                            },
                            c => code.push(c),
                        }
                    }
                }
                '\'' => {
                    self.i += 1;
                    let mut s = String::new();
                    loop {
                        match self.peek() {
                            None => return inc("unterminated quote: '"),
                            Some('\'') => {
                                self.i += 1;
                                break;
                            }
                            Some(c) => {
                                s.push(c);
                                self.i += 1;
                            }
                        }
                    }
                    code.push_str(&aslit(&s));
                }
                '\\' if tok_start && next_ws => {
                    // AgentScript 的行注释：这一行剩下的都是注释
                    while let Some(c) = self.peek() {
                        if c == '\n' {
                            break;
                        }
                        code.push(c);
                        self.i += 1;
                    }
                }
                '\\' => {
                    self.i += 1;
                    match self.peek() {
                        Some('\n') => self.i += 1,
                        Some(n) => {
                            code.push(n);
                            self.i += 1;
                        }
                        None => code.push('\\'),
                    }
                }
                '(' if tok_start && next_ws => {
                    // 块注释，原样到 `)`
                    while let Some(c) = self.peek() {
                        code.push(c);
                        self.i += 1;
                        if c == ')' {
                            break;
                        }
                    }
                }
                '`' => {
                    self.i += 1;
                    let l = self.backquote()?;
                    flush(&mut parts, &mut code);
                    parts.push(SPart::Sub(l, false));
                }
                '$' => {
                    self.i += 1;
                    match self.dollar(false)? {
                        Some(Part::Sub(l, _)) => {
                            flush(&mut parts, &mut code);
                            parts.push(SPart::Sub(l, false));
                        }
                        Some(Part::Param(v, _)) => {
                            flush(&mut parts, &mut code);
                            parts.push(SPart::Var(v, false));
                        }
                        _ => code.push('$'),
                    }
                }
                c => {
                    code.push(c);
                    self.i += 1;
                }
            }
            tok_start = false;
        }
        let trimmed = code.trim_end().len();
        code.truncate(trimmed);
        flush(&mut parts, &mut code);
        Ok(Cmd::Script {
            assigns,
            src: parts,
            redirs,
        })
    }
}

/// `${…}` 里面写得对不对（求值在执行时由 `shexp::expand` 做）。
fn check_param(name: &str) -> R<()> {
    let simple = name.chars().next().is_some_and(is_name_start) && name.chars().all(is_name)
        || matches!(name, "?" | "$" | "!" | "#" | "@" | "*" | "-")
        || (!name.is_empty() && name.chars().all(|c| c.is_ascii_digit()));
    // 参数展开的表达式：`#名字`，或者开头是变量名（数字开头的只能是数字）、特殊参数，
    // 后面跟着 `:` `-` `+` `?` `=` `#` `%` `/` `^` `,` 之一
    let expr = match name.strip_prefix('#') {
        Some(n) if !n.is_empty() => {
            n.chars().next().is_some_and(is_name_start) && n.chars().all(is_name)
                || matches!(n, "@" | "*")
                || n.chars().all(|c| c.is_ascii_digit())
        }
        _ => {
            let head = match name.chars().next() {
                Some(c) if is_name_start(c) => name.chars().take_while(|c| is_name(*c)).count(),
                Some(c) if c.is_ascii_digit() => {
                    name.chars().take_while(|c| c.is_ascii_digit()).count()
                }
                Some('?' | '$' | '!' | '#' | '@' | '*' | '-') => 1,
                _ => 0,
            };
            head > 0
                && name.chars().nth(head).is_some_and(|c| {
                    matches!(c, ':' | '-' | '+' | '?' | '=' | '#' | '%' | '/' | '^' | ',')
                })
        }
    };
    if !simple && !expr {
        return syn(format!("${{{name}}}: bad substitution"));
    }
    Ok(())
}

fn push_lit(w: &mut Word, quoted: bool, c: &str) {
    match (w.last_mut(), quoted) {
        (Some(Part::Lit(s)), false) | (Some(Part::Quoted(s)), true) => s.push_str(c),
        _ => w.push(if quoted {
            Part::Quoted(c.into())
        } else {
            Part::Lit(c.into())
        }),
    }
}

/// here-doc 的正文（分隔符没加引号）：`$…`、反引号展开，`\$` `` \` `` `\\` 和续行转义，别的原样。
fn heredoc_word(body: &str, known: &dyn Fn(&str) -> bool) -> R<Word> {
    let mut p = P {
        c: body.chars().collect(),
        i: 0,
        known,
        funcs: Vec::new(),
        pending: Vec::new(),
        paren: 0,
    };
    let mut w: Word = vec![Part::Quoted(String::new())];
    while let Some(c) = p.peek() {
        p.i += 1;
        match c {
            '\\' => match p.peek() {
                Some('\n') => p.i += 1,
                Some(n @ ('$' | '\\' | '`')) => {
                    p.i += 1;
                    push_lit(&mut w, true, &n.to_string());
                }
                _ => push_lit(&mut w, true, "\\"),
            },
            '$' => match p.dollar(true).map_err(|e| match e {
                Error::Incomplete(m) => Error::Syntax(format!("in a here-document: {m}")),
                e => e,
            })? {
                Some(x) => w.push(x),
                None => push_lit(&mut w, true, "$"),
            },
            '`' => {
                let l = p.backquote()?;
                w.push(Part::Sub(l, true));
            }
            c => push_lit(&mut w, true, &c.to_string()),
        }
    }
    Ok(w)
}

/// `$'…'` 的转义：`\n \t \r \a \b \e \f \v \\ \' \" \0NNN \xHH`。
fn c_escapes(s: &str) -> String {
    let mut out = String::new();
    let cs: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < cs.len() {
        if cs[i] != '\\' || i + 1 >= cs.len() {
            out.push(cs[i]);
            i += 1;
            continue;
        }
        i += 1;
        let c = cs[i];
        i += 1;
        match c {
            'n' => out.push('\n'),
            't' => out.push('\t'),
            'r' => out.push('\r'),
            'a' => out.push('\x07'),
            'b' => out.push('\x08'),
            'e' | 'E' => out.push('\x1b'),
            'f' => out.push('\x0c'),
            'v' => out.push('\x0b'),
            '\\' | '\'' | '"' | '?' => out.push(c),
            'x' => {
                let h: String = cs[i..]
                    .iter()
                    .take(2)
                    .take_while(|c| c.is_ascii_hexdigit())
                    .collect();
                i += h.len();
                out.push(char::from_u32(u32::from_str_radix(&h, 16).unwrap_or(0)).unwrap_or('\0'));
            }
            '0'..='7' => {
                let mut v = c.to_digit(8).unwrap();
                for _ in 0..2 {
                    match cs.get(i).and_then(|c| c.to_digit(8)) {
                        Some(d) => {
                            v = v * 8 + d;
                            i += 1;
                        }
                        None => break,
                    }
                }
                out.push(char::from_u32(v).unwrap_or('\0'));
            }
            o => {
                out.push('\\');
                out.push(o);
            }
        }
    }
    out
}

/// AgentScript 的字符串字面量（带引号，`\` `"` 和换行转义）。
pub fn aslit(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    o.push('"');
    for c in s.chars() {
        match c {
            '\\' => o.push_str("\\\\"),
            '"' => o.push_str("\\\""),
            '\n' => o.push_str("\\n"),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

#[cfg(test)]
mod tests {
    use super::*;

    fn b(w: &str) -> bool {
        matches!(
            w,
            "echo" | "cat" | "grep" | "true" | "false" | "sleep" | "exit" | "read" | "test" | ":"
        )
    }

    fn p(src: &str) -> List {
        parse(src, &b).unwrap_or_else(|e| panic!("{src}: {e}"))
    }

    fn simple(c: &Cmd) -> (&Vec<Assign>, &Vec<Word>, &Vec<Redir>) {
        match c {
            Cmd::Simple {
                assigns,
                words,
                redirs,
            } => (assigns, words, redirs),
            c => panic!("not simple: {c:?}"),
        }
    }

    fn lit(w: &Word) -> String {
        w.iter()
            .map(|p| match p {
                Part::Lit(s) | Part::Quoted(s) => s.clone(),
                Part::Param(e, q) => format!("{}${{{e}}}", if *q { "q" } else { "" }),
                Part::Sub(..) => "$(…)".into(),
                Part::Tilde => "~".into(),
            })
            .collect()
    }

    fn is_inc(src: &str) -> bool {
        matches!(parse(src, &b), Err(Error::Incomplete(_)))
    }

    fn compound(c: &Cmd) -> &Compound {
        match c {
            Cmd::Compound(c, _) => c,
            c => panic!("not compound: {c:?}"),
        }
    }

    #[test]
    fn lists_pipelines_and_background() {
        let l = p("echo a | grep a && true || false; sleep 1 & echo $X");
        assert_eq!(l.len(), 3);
        assert_eq!(l[0].first.cmds.len(), 2);
        assert_eq!(
            l[0].rest.iter().map(|(c, _)| *c).collect::<Vec<_>>(),
            vec![Conn::And, Conn::Or]
        );
        assert_eq!(l[0].text, "echo a | grep a && true || false");
        assert!(!l[0].bg && l[1].bg && !l[2].bg);
        assert_eq!(l[1].text, "sleep 1");
        assert!(p("! false")[0].first.negate);
        assert!(p("   # just a comment").is_empty());
        assert_eq!(p("echo a # c ; echo b").len(), 1);
        assert_eq!(p("echo a\necho b\n\necho c").len(), 3);
        for bad in [
            "| echo",
            "; echo",
            "echo a &&& b",
            "echo )",
            "fi",
            "echo >\n",
            "echo a b ( c",
        ] {
            assert!(
                matches!(parse(bad, &b), Err(Error::Syntax(ref m)) if m.contains("syntax error")),
                "{bad}: {:?}",
                parse(bad, &b)
            );
        }
        assert!(parse("echo ${1x}", &b)
            .unwrap_err()
            .to_string()
            .contains("bad substitution"));
    }

    #[test]
    fn incomplete_input() {
        for s in [
            "echo 'abc",
            "echo \"abc",
            "echo ${X",
            "echo $(ls",
            "echo `ls",
            "echo a |",
            "echo a &&",
            "echo a \\",
            "if true; then",
            "if true; then echo; else",
            "for i in 1 2",
            "for i in 1 2; do echo $i",
            "while true",
            "case x in",
            "case x in a) echo",
            "{ echo",
            "( echo",
            "f() {",
            "cat <<EOF\nline",
            "cat <<EOF\nline\n",
            "cat <<EOF",
            "[[ a == b",
            "\"x\" emit \"y",
        ] {
            assert!(is_inc(s), "{s}: {:?}", parse(s, &b));
        }
        assert_eq!(p("echo 'a\nb'").len(), 1);
        assert_eq!(p("echo a \\\nb").len(), 1);
        assert_eq!(p("cat <<EOF\nline\nEOF").len(), 1);
    }

    #[test]
    fn quoting_and_words() {
        let l =
            p(r#"echo '$X "q"' "$X ${X}x" $S\$X a\ b "" x$NONE ~/a ~x $'a\tb\x41' $((1+2)) "$@""#);
        let (_, w, _) = simple(&l[0].first.cmds[0]);
        let got: Vec<String> = w.iter().map(lit).collect();
        assert_eq!(
            got,
            vec![
                "echo",
                "$X \"q\"",
                "q${X} q${X}x",
                "${S}$X",
                "a b",
                "",
                "x${NONE}",
                "~/a",
                "~x",
                "a\tbA",
                "${((1+2}",
                "q${@}"
            ]
        );
        // 赋值、重定向
        let l = p("X=a$X Y= Z+=1 echo hi > out >> log < in 2>&1 3<> f &> all 2>> e >| c");
        let (a, w, r) = simple(&l[0].first.cmds[0]);
        assert_eq!(a.len(), 3);
        assert!(a[2].append && a[2].name == "Z");
        assert_eq!(w.len(), 2);
        let ops: Vec<(Option<u32>, ROp)> = r.iter().map(|r| (r.fd, r.op)).collect();
        assert_eq!(
            ops,
            vec![
                (None, ROp::Out),
                (None, ROp::Append),
                (None, ROp::In),
                (Some(2), ROp::DupOut),
                (Some(3), ROp::RdWr),
                (None, ROp::OutErr),
                (Some(2), ROp::Append),
                (None, ROp::Clobber)
            ]
        );
        assert_eq!(lit(&r[3].target), "1");
        // 只有赋值 / 只有重定向
        assert!(
            matches!(&p("X=1")[0].first.cmds[0], Cmd::Simple { words, .. } if words.is_empty())
        );
        assert!(
            matches!(&p("> f")[0].first.cmds[0], Cmd::Simple { redirs, .. } if redirs.len() == 1)
        );
        assert!(
            matches!(&p("2>/dev/null echo x")[0].first.cmds[0], Cmd::Simple { words, .. } if words.len() == 2)
        );
        // 命令替换
        let l = p("echo $(echo a; echo b) `echo c` \"$(echo \"d e\")\" $( (echo f) )");
        let (_, w, _) = simple(&l[0].first.cmds[0]);
        match &w[1][0] {
            Part::Sub(l, false) => assert_eq!(l.len(), 2),
            o => panic!("{o:?}"),
        }
        assert!(matches!(&w[2][0], Part::Sub(l, false) if l.len() == 1));
        assert!(matches!(&w[3][1], Part::Sub(_, true)));
        assert!(matches!(&w[4][0], Part::Sub(l, false) if l.len() == 1));
        assert_eq!(aslit("a\"b\\c\nd"), r#""a\"b\\c\nd""#);
    }

    #[test]
    fn here_documents() {
        let l = p(
            "cat <<EOF; echo after\nhi $X\n\\$Y `echo z`\nEOF\ncat <<-'E' <<<\"s $X\"\n\tlit $X\n\tE\n",
        );
        assert_eq!(l.len(), 3);
        let (_, _, r) = simple(&l[0].first.cmds[0]);
        let body = r[0].here.as_ref().unwrap().get().unwrap();
        assert!(
            matches!(&body[..], [Part::Quoted(a), Part::Param(x, true), Part::Quoted(b), Part::Sub(..), Part::Quoted(c)]
            if a == "hi " && x == "X" && b == "\n$Y " && c == "\n"),
            "{body:?}"
        );
        let (_, _, r) = simple(&l[2].first.cmds[0]);
        assert_eq!(
            r[0].here.as_ref().unwrap().get().unwrap(),
            &vec![Part::Quoted("lit $X\n".into())]
        );
        assert_eq!(r[1].op, ROp::HereStr);
        // 复合命令里的 here-doc
        let l = p("if true; then\ncat <<X\nin if\nX\nfi");
        assert_eq!(l.len(), 1);
    }

    #[test]
    fn compound_commands() {
        let l = p("if a=1; then echo y; elif false; then echo e; else echo n; fi > out");
        match &l[0].first.cmds[0] {
            Cmd::Compound(c, r) => {
                assert!(matches!(&**c, Compound::If(arms, Some(_)) if arms.len() == 2));
                assert_eq!(r.len(), 1);
            }
            c => panic!("{c:?}"),
        }
        let l = p("for i in a \"b c\" $X; do echo $i; done; for j; do :; done");
        assert!(
            matches!(compound(&l[0].first.cmds[0]), Compound::For(n, Some(w), b) if n == "i" && w.len() == 3 && b.len() == 1)
        );
        assert!(matches!(
            compound(&l[1].first.cmds[0]),
            Compound::For(_, None, _)
        ));
        let l = p("for ((i = 0; i < 3; i++)); do echo $i; done");
        assert!(
            matches!(compound(&l[0].first.cmds[0]), Compound::ForArith(t, _) if t[1] == "i < 3")
        );
        let l = p("while read -r x\ndo\n  echo $x\ndone < f; until false; do break; done");
        assert!(
            matches!(&l[0].first.cmds[0], Cmd::Compound(c, r) if matches!(&**c, Compound::Loop { until: false, .. }) && r.len() == 1)
        );
        let l = p("case $x in\n  a|b) echo ab ;;\n  (c*) echo c ;&\n  *) echo other\nesac");
        match compound(&l[0].first.cmds[0]) {
            Compound::Case(_, arms) => {
                assert_eq!(arms.len(), 3);
                assert_eq!(arms[0].pats.len(), 2);
                assert!(arms[1].fall && !arms[0].fall);
            }
            c => panic!("{c:?}"),
        }
        let l = p("{ echo a; echo b; } | grep a; (cd /; echo x) && echo y");
        assert!(matches!(compound(&l[0].first.cmds[0]), Compound::Group(g) if g.len() == 2));
        assert!(matches!(compound(&l[1].first.cmds[0]), Compound::Sub(_)));
        let l = p("[[ $x == a* && ! -z \"$y\" || ( $n -lt 3 ) ]] && echo ok; [[ $v =~ ^(a|b)+$ ]]");
        assert!(
            matches!(compound(&l[0].first.cmds[0]), Compound::Cond(t) if t.len() == 13),
            "{:?}",
            compound(&l[0].first.cmds[0])
        );
        assert!(
            matches!(compound(&l[1].first.cmds[0]), Compound::Cond(t) if t.len() == 3 && t[2] == CTok::W(vec![Part::Lit("^(a|b)+$".into())]))
        );
        let l = p("(( n += 2 )); ((1))");
        assert!(
            matches!(compound(&l[0].first.cmds[0]), Compound::Arith(e) if e.trim() == "n += 2")
        );
        // 函数：定义之后的调用按 shell 命令切
        let l = p("greet() { echo \"hi $1\"; }\ngreet you; function bye { echo bye; }; bye");
        assert!(matches!(&l[0].first.cmds[0], Cmd::Func(n, _) if n == "greet"));
        assert!(matches!(&l[1].first.cmds[0], Cmd::Simple { .. }));
        assert!(matches!(&l[3].first.cmds[0], Cmd::Simple { .. }));
        assert!(parse("f() echo x", &b).is_err());
    }

    #[test]
    fn agentscript_commands() {
        fn script(c: &Cmd) -> String {
            match c {
                Cmd::Script { src, .. } => src
                    .iter()
                    .map(|p| match p {
                        SPart::Code(c) => c.clone(),
                        SPart::Var(v, s) => format!("<{v}{}>", if *s { "s" } else { "" }),
                        SPart::Sub(_, s) => format!("<sub{}>", if *s { "s" } else { "" }),
                    })
                    .collect(),
                c => panic!("not a script: {c:?}"),
            }
        }
        // 不是内置命令开头的整段原样给 AgentScript：< > 是比较词，字符串和注释原样
        let l = p(r#""a|b" emit 1 2 < . ( a | b ; c ) "x;y" emit"#);
        assert_eq!(l.len(), 1);
        assert_eq!(
            script(&l[0].first.cmds[0]),
            r#""a|b" emit 1 2 < . ( a | b ; c ) "x;y" emit"#
        );
        // 定义里的 ; 是 AgentScript 的，外面的 ; 分开命令
        let l = p(": sq dup * ; 3 sq . ; echo done");
        assert_eq!(l.len(), 2);
        assert_eq!(script(&l[0].first.cmds[0]), ": sq dup * ; 3 sq .");
        // 管道两边各是什么
        let l = p(r#""hi" emit | grep h | "STDIN" env@ emit"#);
        let cmds = &l[0].first.cmds;
        assert!(matches!(cmds[0], Cmd::Script { .. }) && matches!(cmds[1], Cmd::Simple { .. }));
        // 变量和命令替换：字符串外面原样、里面按字符串转义；单引号变成字符串、不展开
        let l = p(r#"$X 2 + . "<$Q>" emit '$X "q"' emit "\$X" $(echo 1) "$(echo 2)""#);
        assert_eq!(
            script(&l[0].first.cmds[0]),
            r#"<X> 2 + . "<<Qs>>" emit "$X \"q\"" emit "\$X" <sub> "<subs>""#
        );
        // 子 shell 和块里的 AgentScript；换行分开命令
        let l = p("( \"a\" emit )\n{ \"b\" emit; }\nif true; then\n\"c\" emit\nfi");
        assert_eq!(l.len(), 3);
        match compound(&l[0].first.cmds[0]) {
            Compound::Sub(s) => assert_eq!(script(&s[0].first.cmds[0]), "\"a\" emit"),
            c => panic!("{c:?}"),
        }
        // $( ) 里的 AgentScript 到 `)` 为止（块注释整个吃掉）
        let l = p(r#"n=$(node emit) m=$("a" emit ( c ) )"#);
        match &l[0].first.cmds[0] {
            Cmd::Simple { assigns, .. } => match (&assigns[0].value[0], &assigns[1].value[0]) {
                (Part::Sub(a, false), Part::Sub(b, false)) => {
                    assert_eq!(script(&a[0].first.cmds[0]), "node emit");
                    assert_eq!(script(&b[0].first.cmds[0]), "\"a\" emit ( c )");
                }
                v => panic!("{v:?}"),
            },
            c => panic!("{c:?}"),
        }
        // AgentScript 的行注释吃掉剩下的
        assert_eq!(p(r#""x" emit \ a | b"#).len(), 1);
        assert!(is_inc(r#""abc emit"#));
    }
}
