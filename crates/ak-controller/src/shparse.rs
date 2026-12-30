//! shell（`shell.rs`）的语法：一行 → 命令列表（`;` `&`）→ 与或链（`&&` `||`）→ 管道（`|`）→ 简单命令，
//! 以及执行前的变量展开。
//!
//! 一条简单命令有两种：
//!
//! - **shell 命令**：（跳过开头的 `名字=值` 赋值后）第一个词是内置命令，或者只有赋值。按 sh 的规则切词：
//!   单引号里原样、双引号里展开 `$X` / `${X}` / `$?`、反斜杠转义下一个字符、`<` `>` `>>` 重定向、`#` 注释。
//! - **AgentScript**：其余的。原文基本照搬给 AgentScript：双引号字符串原样（`\"` 之类的转义也原样留给
//!   AgentScript），`( … )` 和 `\ ` 注释原样，`<` `>` 是比较词不是重定向。只在下面几处和 sh 一样：
//!   `|` `||` `&&` `&` 以及定义（`: 名字 … ;`）外面的 `;` 分开命令；`$X` 展开（不在字符串里时原样插进源码，
//!   在字符串里时按 AgentScript 的字符串转义插进去）；单引号 `'…'` 变成一个 AgentScript 字符串、里面不展开。
//!
//! 这里只管语法，不碰会话状态：展开时变量的值经回调取。

/// 一个 shell 词由几段拼起来。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Part {
    /// 没加引号的字面字符
    Lit(String),
    /// 引号里的（或者反斜杠转义的）字面字符：不切分
    Quoted(String),
    /// 没加引号的 `$X`：展开后按空白切成几个词
    Var(String),
    /// 双引号里的 `$X`：展开后不切分
    QVar(String),
}

pub type Word = Vec<Part>;

/// AgentScript 命令的一段。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SPart {
    /// 原样的源码
    Code(String),
    /// 字符串外面的 `$X`：值原样插进源码
    Var(String),
    /// 字符串里面的 `$X`：值按字符串转义插进去
    StrVar(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Redir {
    /// `< 文件`
    In(Word),
    /// `> 文件`
    Out(Word),
    /// `>> 文件`
    Append(Word),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cmd {
    Shell {
        assigns: Vec<(String, Word)>,
        words: Vec<Word>,
        redirs: Vec<Redir>,
    },
    Script {
        assigns: Vec<(String, Word)>,
        src: Vec<SPart>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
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

/// 一条与或链（`a && b || c`），以 `;`、`&` 或行尾结束。`&` 结尾的整条链在后台跑（一个作业）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AndOr {
    pub first: Pipeline,
    pub rest: Vec<(Conn, Pipeline)>,
    /// 原文（作业列表里显示）
    pub text: String,
    pub bg: bool,
}

struct P<'a> {
    c: Vec<char>,
    i: usize,
    builtin: &'a dyn Fn(&str) -> bool,
}

fn is_name_start(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_'
}

fn is_name(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

fn is_ws(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\r' | '\n')
}

/// shell 词在这些字符处结束（没加引号时）。
fn is_meta(c: char) -> bool {
    is_ws(c) || matches!(c, '|' | '&' | ';' | '<' | '>')
}

/// 一行 → 与或链的列表。`builtin` 判断一个词是不是内置命令（决定这条命令按 shell 还是 AgentScript 切）。
pub fn parse(line: &str, builtin: &dyn Fn(&str) -> bool) -> Result<Vec<AndOr>, String> {
    let mut p = P {
        c: line.chars().collect(),
        i: 0,
        builtin,
    };
    p.list()
}

impl P<'_> {
    fn peek(&self) -> Option<char> {
        self.c.get(self.i).copied()
    }

    fn at(&self, k: usize) -> Option<char> {
        self.c.get(self.i + k).copied()
    }

    fn skip_ws(&mut self) {
        while self.peek().is_some_and(is_ws) {
            self.i += 1;
        }
    }

    /// 当前位置的控制运算符。
    fn op(&self) -> Option<&'static str> {
        match (self.peek()?, self.at(1)) {
            ('|', Some('|')) => Some("||"),
            ('&', Some('&')) => Some("&&"),
            ('|', _) => Some("|"),
            ('&', _) => Some("&"),
            (';', _) => Some(";"),
            _ => None,
        }
    }

    fn unexpected(&self) -> String {
        match self.op() {
            Some(o) => format!("syntax error near unexpected token `{o}'"),
            None => "syntax error near unexpected token `newline'".into(),
        }
    }

    fn list(&mut self) -> Result<Vec<AndOr>, String> {
        let mut out = Vec::new();
        loop {
            self.skip_ws();
            if self.peek().is_none() || self.peek() == Some('#') {
                break;
            }
            let start = self.i;
            let (first, rest) = self.and_or()?;
            let text: String = self.c[start..self.i].iter().collect();
            self.skip_ws();
            let bg = match self.op() {
                Some(";") => {
                    self.i += 1;
                    false
                }
                Some("&") => {
                    self.i += 1;
                    true
                }
                None if self.peek().is_none() => false,
                _ => return Err(self.unexpected()),
            };
            out.push(AndOr {
                first,
                rest,
                text: text.trim().to_string(),
                bg,
            });
        }
        Ok(out)
    }

    #[allow(clippy::type_complexity)]
    fn and_or(&mut self) -> Result<(Pipeline, Vec<(Conn, Pipeline)>), String> {
        let first = self.pipeline()?;
        let mut rest = Vec::new();
        loop {
            self.skip_ws();
            let conn = match self.op() {
                Some("&&") => Conn::And,
                Some("||") => Conn::Or,
                _ => break,
            };
            self.i += 2;
            rest.push((conn, self.pipeline()?));
        }
        Ok((first, rest))
    }

    fn pipeline(&mut self) -> Result<Pipeline, String> {
        self.skip_ws();
        let mut negate = false;
        if self.peek() == Some('!') && self.at(1).is_none_or(is_ws) {
            negate = true;
            self.i += 1;
        }
        let mut cmds = vec![self.cmd()?];
        loop {
            self.skip_ws();
            if self.op() != Some("|") {
                break;
            }
            self.i += 1;
            cmds.push(self.cmd()?);
        }
        Ok(Pipeline { negate, cmds })
    }

    /// `名字=` 开头时返回名字。
    fn assign_name(&self) -> Option<String> {
        if !self.peek().is_some_and(is_name_start) {
            return None;
        }
        let mut k = 0;
        while self.at(k).is_some_and(is_name) {
            k += 1;
        }
        (self.at(k) == Some('=')).then(|| self.c[self.i..self.i + k].iter().collect())
    }

    fn cmd(&mut self) -> Result<Cmd, String> {
        self.skip_ws();
        if self.peek().is_none() || self.op().is_some() {
            return Err(self.unexpected());
        }
        let mut assigns = Vec::new();
        while let Some(name) = self.assign_name() {
            self.i += name.chars().count() + 1;
            let w = self.word()?;
            assigns.push((name, w));
            self.skip_ws();
        }
        // 第一个词（原文）决定这条命令按什么切
        let mut k = 0;
        while self.at(k).is_some_and(|c| !is_meta(c)) {
            k += 1;
        }
        let head: String = self.c[self.i..self.i + k].iter().collect();
        if head.is_empty() || head.starts_with('#') || (self.builtin)(&head) {
            self.shell_cmd(assigns)
        } else {
            self.script_cmd(assigns)
        }
    }

    fn shell_cmd(&mut self, assigns: Vec<(String, Word)>) -> Result<Cmd, String> {
        let mut words = Vec::new();
        let mut redirs = Vec::new();
        loop {
            self.skip_ws();
            let Some(c) = self.peek() else { break };
            if self.op().is_some() {
                break;
            }
            if c == '#' {
                // 注释到行尾
                self.i = self.c.len();
                break;
            }
            if c == '<' || c == '>' {
                let append = c == '>' && self.at(1) == Some('>');
                self.i += if append { 2 } else { 1 };
                self.skip_ws();
                if self.peek().is_none_or(is_meta) {
                    return Err(self.unexpected());
                }
                let w = self.word()?;
                redirs.push(match (c, append) {
                    ('<', _) => Redir::In(w),
                    (_, true) => Redir::Append(w),
                    _ => Redir::Out(w),
                });
                continue;
            }
            words.push(self.word()?);
        }
        Ok(Cmd::Shell {
            assigns,
            words,
            redirs,
        })
    }

    /// `$` 后面的变量名：`NAME`、`{NAME}`、`?` `$` `!` `#` 和数字。不是变量时返回 None（`$` 是字面的）。
    /// `${…}` 里可以是参数展开的表达式（`X:-默认`、`#X`、`X%%.*`……），`$((…))` 返回 `((表达式`，
    /// 都在执行时由 `shexp::expand` 求值。
    fn var(&mut self) -> Result<Option<String>, String> {
        match self.peek() {
            Some('(') if self.at(1) == Some('(') => {
                let rest: String = self.c[self.i + 2..].iter().collect();
                let end = crate::shexp::arith_end(&rest).ok_or("bad substitution: missing `))'")?;
                let expr = &rest[..end];
                self.i += 2 + expr.chars().count() + 2;
                Ok(Some(format!("(({expr}")))
            }
            Some('(') => Err("command substitution $( … ) is not supported".into()),
            Some('{') => {
                let mut name = String::new();
                let mut depth = 0;
                self.i += 1;
                loop {
                    match self.peek() {
                        None => return Err("bad substitution: missing `}'".into()),
                        Some('}') if depth == 0 => {
                            self.i += 1;
                            break;
                        }
                        Some(c) => {
                            match c {
                                '{' => depth += 1,
                                '}' => depth -= 1,
                                _ => {}
                            }
                            name.push(c);
                            self.i += 1;
                        }
                    }
                }
                let simple = name.chars().next().is_some_and(is_name_start)
                    && name.chars().all(is_name)
                    || matches!(name.as_str(), "?" | "$" | "!" | "#")
                    || (!name.is_empty() && name.chars().all(|c| c.is_ascii_digit()));
                // 参数展开的表达式：`#名字`，或者开头是变量名（数字开头的只能是数字）、特殊参数，
                // 后面跟着 `:` `-` `+` `?` `=` `#` `%` 之一
                let expr = match name.strip_prefix('#') {
                    Some(n) if !n.is_empty() => {
                        n.chars().next().is_some_and(is_name_start) && n.chars().all(is_name)
                    }
                    _ => {
                        let head = match name.chars().next() {
                            Some(c) if is_name_start(c) => {
                                name.chars().take_while(|c| is_name(*c)).count()
                            }
                            Some(c) if c.is_ascii_digit() => {
                                name.chars().take_while(|c| c.is_ascii_digit()).count()
                            }
                            Some('?' | '$' | '!' | '#' | '@' | '*') => 1,
                            _ => 0,
                        };
                        head > 0
                            && name.chars().nth(head).is_some_and(|c| {
                                matches!(c, ':' | '-' | '+' | '?' | '=' | '#' | '%')
                            })
                    }
                };
                if !simple && !expr {
                    return Err(format!("${{{name}}}: bad substitution"));
                }
                Ok(Some(name))
            }
            Some(c @ ('?' | '$' | '!' | '#' | '0'..='9')) => {
                self.i += 1;
                Ok(Some(c.to_string()))
            }
            Some(c) if is_name_start(c) => {
                let mut name = String::new();
                while let Some(c) = self.peek().filter(|c| is_name(*c)) {
                    name.push(c);
                    self.i += 1;
                }
                Ok(Some(name))
            }
            _ => Ok(None),
        }
    }

    /// 一个 shell 词。
    fn word(&mut self) -> Result<Word, String> {
        let mut w: Word = Vec::new();
        fn push(w: &mut Word, quoted: bool, c: &str) {
            match (w.last_mut(), quoted) {
                (Some(Part::Lit(s)), false) | (Some(Part::Quoted(s)), true) => s.push_str(c),
                _ => w.push(if quoted {
                    Part::Quoted(c.into())
                } else {
                    Part::Lit(c.into())
                }),
            }
        }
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
                            None => return Err("unterminated quote: '".into()),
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
                    push(&mut w, true, &s);
                }
                '"' => {
                    // 空的 "" 也是一个词
                    w.push(Part::Quoted(String::new()));
                    loop {
                        let Some(c) = self.peek() else {
                            return Err("unterminated quote: \"".into());
                        };
                        self.i += 1;
                        match c {
                            '"' => break,
                            '\\' => match self.peek() {
                                Some(n @ ('$' | '"' | '\\' | '`' | '\n')) => {
                                    self.i += 1;
                                    push(&mut w, true, &n.to_string());
                                }
                                _ => push(&mut w, true, "\\"),
                            },
                            '$' => match self.var()? {
                                Some(v) => w.push(Part::QVar(v)),
                                None => push(&mut w, true, "$"),
                            },
                            c => push(&mut w, true, &c.to_string()),
                        }
                    }
                }
                '\\' => match self.peek() {
                    Some(n) => {
                        self.i += 1;
                        push(&mut w, true, &n.to_string());
                    }
                    None => push(&mut w, false, "\\"),
                },
                '$' => match self.var()? {
                    Some(v) => w.push(Part::Var(v)),
                    None => push(&mut w, false, "$"),
                },
                // 词首没加引号的 `~`（后面是 `/` 或者词结束）：家目录
                '~' if w.is_empty() && self.peek().is_none_or(|n| n == '/' || is_meta(n)) => {
                    w.push(Part::QVar("~".into()))
                }
                c => push(&mut w, false, &c.to_string()),
            }
        }
        Ok(w)
    }

    /// AgentScript 命令：到定义外面的 `;`、或者 `|` `&` 为止。
    fn script_cmd(&mut self, assigns: Vec<(String, Word)>) -> Result<Cmd, String> {
        let mut parts: Vec<SPart> = Vec::new();
        let mut code = String::new();
        let mut in_def = false;
        // 上一个字符是空白（下一个字符是词的开头）
        let mut tok_start = true;
        let flush = |parts: &mut Vec<SPart>, code: &mut String| {
            if !code.is_empty() {
                parts.push(SPart::Code(std::mem::take(code)));
            }
        };
        while let Some(c) = self.peek() {
            let next_ws = self.at(1).is_none_or(is_ws);
            match c {
                c if is_ws(c) => {
                    code.push(c);
                    self.i += 1;
                    tok_start = true;
                    continue;
                }
                '|' | '&' => break,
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
                            return Err("unterminated string".into());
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
                            '$' => match self.var()? {
                                Some(v) => {
                                    flush(&mut parts, &mut code);
                                    parts.push(SPart::StrVar(v));
                                }
                                None => code.push('$'),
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
                            None => return Err("unterminated quote: '".into()),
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
                    if let Some(n) = self.peek() {
                        code.push(n);
                        self.i += 1;
                    } else {
                        code.push('\\');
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
                '$' => {
                    self.i += 1;
                    match self.var()? {
                        Some(v) => {
                            flush(&mut parts, &mut code);
                            parts.push(SPart::Var(v));
                        }
                        None => code.push('$'),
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
        })
    }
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

/// 展开一个词，不切分（赋值的值、重定向的文件名）。
pub fn expand_word(w: &Word, get: &dyn Fn(&str) -> String) -> String {
    let mut s = String::new();
    for p in w {
        match p {
            Part::Lit(x) | Part::Quoted(x) => s.push_str(x),
            Part::Var(v) | Part::QVar(v) => s.push_str(&get(v)),
        }
    }
    s
}

/// 展开命令的词：没加引号的变量按空白切开，展开成空的（没加引号的）词去掉。
pub fn expand_words(ws: &[Word], get: &dyn Fn(&str) -> String) -> Vec<String> {
    let mut fields = Vec::new();
    for w in ws {
        let mut cur = String::new();
        let mut valid = false;
        for p in w {
            match p {
                Part::Lit(x) | Part::Quoted(x) => {
                    cur.push_str(x);
                    valid = true;
                }
                Part::QVar(v) => {
                    cur.push_str(&get(v));
                    valid = true;
                }
                Part::Var(v) => {
                    let val = get(v);
                    if val.is_empty() {
                        continue;
                    }
                    if val.starts_with(is_ws) && valid {
                        fields.push(std::mem::take(&mut cur));
                        valid = false;
                    }
                    for (k, piece) in val.split_whitespace().enumerate() {
                        if k > 0 {
                            fields.push(std::mem::take(&mut cur));
                        }
                        cur.push_str(piece);
                        valid = true;
                    }
                    if val.ends_with(is_ws) && valid {
                        fields.push(std::mem::take(&mut cur));
                        valid = false;
                    }
                }
            }
        }
        if valid {
            fields.push(cur);
        }
    }
    fields
}

/// 展开 AgentScript 命令的源码。
pub fn expand_script(parts: &[SPart], get: &dyn Fn(&str) -> String) -> String {
    let mut s = String::new();
    for p in parts {
        match p {
            SPart::Code(c) => s.push_str(c),
            SPart::Var(v) => s.push_str(&get(v)),
            SPart::StrVar(v) => {
                let l = aslit(&get(v));
                s.push_str(&l[1..l.len() - 1]);
            }
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn b(w: &str) -> bool {
        matches!(
            w,
            "echo" | "cat" | "grep" | "true" | "false" | "sleep" | "exit"
        )
    }

    fn p(line: &str) -> Vec<AndOr> {
        parse(line, &b).unwrap_or_else(|e| panic!("{line}: {e}"))
    }

    fn vars(name: &str) -> String {
        match name {
            "X" => "1".into(),
            "S" => " a  b ".into(),
            "Q" => "say \"hi\"\n".into(),
            "?" => "3".into(),
            _ => String::new(),
        }
    }

    fn words(c: &Cmd) -> Vec<String> {
        match c {
            Cmd::Shell { words, .. } => expand_words(words, &vars),
            _ => panic!("not a shell command: {c:?}"),
        }
    }

    fn script(c: &Cmd) -> String {
        match c {
            Cmd::Script { src, .. } => expand_script(src, &vars),
            _ => panic!("not a script: {c:?}"),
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
        assert_eq!(words(&l[2].first.cmds[0]), ["echo", "1"]);
        assert!(p("! false")[0].first.negate);
        assert!(p("   # just a comment").is_empty());
        assert_eq!(p("echo a # c ; echo b").len(), 1);
        for bad in [
            "| echo",
            "echo a |",
            "echo a && ",
            "; echo",
            "echo a &&& b",
            "echo >",
        ] {
            assert!(
                parse(bad, &b).unwrap_err().contains("syntax error"),
                "{bad}"
            );
        }
        assert!(parse("echo 'abc", &b).unwrap_err().contains("unterminated"));
        assert!(parse("echo ${X", &b).is_err());
        assert!(parse("echo ${1x}", &b)
            .unwrap_err()
            .contains("bad substitution"));
    }

    #[test]
    fn quoting_and_expansion() {
        let c = &p(r#"echo '$X "q"' "$X ${X}x $S" $S\$X a\ b "" $NONE '' x$NONE"#)[0]
            .first
            .cmds[0];
        assert_eq!(
            words(c),
            vec![
                "echo",
                "$X \"q\"",
                "1 1x  a  b ",
                "a",
                "b",
                "$X",
                "a b",
                "",
                "",
                "x"
            ]
        );
        let c = &p(r#"echo "a\"b\\c\d" \"$?\""#)[0].first.cmds[0];
        assert_eq!(words(c), ["echo", "a\"b\\c\\d", "\"3\""]);
        // 赋值、重定向
        match &p("X=a$X Y= echo hi > out >> log < in")[0].first.cmds[0] {
            Cmd::Shell {
                assigns,
                words,
                redirs,
            } => {
                assert_eq!(assigns.len(), 2);
                assert_eq!(expand_word(&assigns[0].1, &vars), "a1");
                assert_eq!(expand_word(&assigns[1].1, &vars), "");
                assert_eq!(expand_words(words, &vars), ["echo", "hi"]);
                assert!(matches!(
                    &redirs[..],
                    [Redir::Out(_), Redir::Append(_), Redir::In(_)]
                ));
            }
            c => panic!("{c:?}"),
        }
        // 只有赋值
        assert!(matches!(&p("X=1")[0].first.cmds[0], Cmd::Shell { words, .. } if words.is_empty()));
        assert_eq!(aslit("a\"b\\c\nd"), r#""a\"b\\c\nd""#);
    }

    #[test]
    fn agentscript_commands() {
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
        assert!(matches!(cmds[0], Cmd::Script { .. }) && matches!(cmds[1], Cmd::Shell { .. }));
        assert_eq!(script(&cmds[2]), r#""STDIN" env@ emit"#);
        // 变量：字符串外面原样插进去，里面按字符串转义；单引号变成字符串、不展开；\$ 留给 AgentScript
        let l = p(r#"$X 2 + . "<$Q>" emit '$X "q"' emit "\$X" emit"#);
        assert_eq!(
            script(&l[0].first.cmds[0]),
            r#"1 2 + . "<say \"hi\"\n>" emit "$X \"q\"" emit "\$X" emit"#
        );
        // 前置赋值也认
        match &p(r#"G=hey "G" env@ emit &"#)[0] {
            AndOr {
                first, bg: true, ..
            } => match &first.cmds[0] {
                Cmd::Script { assigns, src } => {
                    assert_eq!(assigns[0].0, "G");
                    assert_eq!(expand_script(src, &vars), r#""G" env@ emit"#);
                }
                c => panic!("{c:?}"),
            },
            a => panic!("{a:?}"),
        }
        // AgentScript 的行注释吃掉剩下的
        assert_eq!(p(r#""x" emit \ a | b"#).len(), 1);
        assert!(parse(r#""abc emit"#, &b)
            .unwrap_err()
            .contains("unterminated"));
    }
}
