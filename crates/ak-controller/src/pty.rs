//! 终端（`kubectl exec -t` / `attach -t`）：相当于内核里 tty 的线路规程加上一个小 readline。
//!
//! kubectl 在 `-t` 时把本地终端设成原始模式，按键原样经 WebSocket 的通道 0 送过来，终端大小走通道 4。
//! Agent 的程序跑在节点上，终端在控制面这一侧，所以按键先到这里：
//!
//! - 普通模式（cooked，默认）：这里做行编辑并回显——左右方向键、Home / End、Ctrl-A / Ctrl-E 移光标，
//!   退格、Delete、Ctrl-U / Ctrl-K / Ctrl-W 删除，上下方向键和 Ctrl-P / Ctrl-N 翻历史，Tab 补全，
//!   Ctrl-L 清屏，回车把一整行交出去，Ctrl-C 是中断，Ctrl-Z 是挂起（交给 shell 的作业控制），
//!   空行上的 Ctrl-D 是输入结束。中文这样的宽字符按两列算。
//! - 原始模式（程序调了 `"raw" tty!`）：按键原样交给程序，不回显，Ctrl-C、Ctrl-Z 也只是按键。
//! - 不回显（`"noecho" tty!`）：照常按行编辑，但不把输入写回终端（输密码）。
//!
//! 输出方向：普通模式下 `\n` 写成 `\r\n`；原始模式下原样写（和 termios 的 OPOST 关掉一样）。
//! 光标所在行在输入之前已经有的内容（程序打的提示符）记在 [`Pty::prompt`] 里，重画这一行时带上它。
//! 后台作业的输出用 [`Pty::print_above`] 写：先擦掉正在编辑的这一行，写完输出再把提示符和这一行画回来。

/// 按键处理的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ev {
    /// 回车：一整行（不带换行）
    Line(String),
    /// 空行上按了 Ctrl-D
    Eof,
    /// Ctrl-C
    Intr,
    /// Ctrl-Z（不回显，也不动正在编辑的行：前台有作业时由 shell 调 [`Pty::cancel_line`]）
    Susp,
    /// 原始模式下的按键
    Raw(Vec<u8>),
}

#[derive(Debug, Default)]
pub struct Pty {
    pub raw: bool,
    /// 普通模式下回显（noecho 时为 false）
    pub noecho: bool,
    pub cols: u16,
    pub rows: u16,
    /// 光标所在行在输入之前的内容（提示符），重画时带上
    pub prompt: String,
    /// Tab 补全的候选词
    pub words: Vec<String>,
    line: Vec<char>,
    cur: usize,
    hist: Vec<String>,
    /// 正在翻历史：第几条，和翻之前正在编辑的那一行
    hpos: Option<usize>,
    stash: Vec<char>,
    /// 没收完的转义序列
    esc: Vec<u8>,
    /// 没收完的 UTF-8 字符
    utf8: Vec<u8>,
}

/// 字符在终端上占几列：中日韩文字、全角符号、大部分 emoji 两列，其余一列。
pub fn width(c: char) -> usize {
    let u = c as u32;
    let wide = matches!(u,
        0x1100..=0x115F | 0x2E80..=0x303E | 0x3041..=0x33FF | 0x3400..=0x4DBF | 0x4E00..=0x9FFF
        | 0xA000..=0xA4CF | 0xAC00..=0xD7A3 | 0xF900..=0xFAFF | 0xFE30..=0xFE4F | 0xFF00..=0xFF60
        | 0xFFE0..=0xFFE6 | 0x1F300..=0x1F64F | 0x1F900..=0x1FAFF | 0x20000..=0x3FFFD);
    if c < ' ' {
        0
    } else if wide {
        2
    } else {
        1
    }
}

/// 一段文字占几列，跳过 ANSI 转义序列（提示符里的颜色）。
pub fn text_width(s: &str) -> usize {
    let mut w = 0;
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c == '\x1b' {
            if it.peek() == Some(&'[') {
                it.next();
                for d in it.by_ref() {
                    if d.is_ascii_alphabetic() || d == '~' {
                        break;
                    }
                }
            }
            continue;
        }
        w += width(c);
    }
    w
}

/// 光标左移 n 列。
fn left(out: &mut Vec<u8>, n: usize) {
    if n > 0 {
        out.extend_from_slice(format!("\x1b[{n}D").as_bytes());
    }
}

impl Pty {
    pub fn new() -> Pty {
        Pty {
            cols: 80,
            rows: 24,
            ..Pty::default()
        }
    }

    /// 正在编辑的这一行（还没回车）。
    pub fn pending(&self) -> String {
        self.line.iter().collect()
    }

    /// 拿走正在编辑的那一行（程序开始逐键读的时候，已经敲进去的字交给它）。
    pub fn take_pending(&mut self) -> String {
        self.cur = 0;
        std::mem::take(&mut self.line).into_iter().collect()
    }

    /// 历史（最早的在前）。
    pub fn history(&self) -> &[String] {
        &self.hist
    }

    /// 普通模式下的输出要写成什么：`\n` → `\r\n`。原始模式原样。
    pub fn output(&self, text: &str) -> Vec<u8> {
        if self.raw {
            return text.as_bytes().to_vec();
        }
        let mut o = Vec::with_capacity(text.len() + 8);
        let mut prev = 0u8;
        for b in text.bytes() {
            if b == b'\n' && prev != b'\r' {
                o.push(b'\r');
            }
            o.push(b);
            prev = b;
        }
        o
    }

    /// 记下输出之后光标所在行已经有的内容（下一次重画时当提示符）。
    pub fn after_output(&mut self, text: &str) {
        match text.rfind('\n') {
            Some(i) => self.prompt = text[i + 1..].to_string(),
            None => self.prompt.push_str(text),
        }
        if self.prompt.len() > 512 {
            self.prompt.clear();
        }
    }

    /// 处理客户端送来的一段按键；要回显的写进 `out`。
    pub fn feed(&mut self, data: &[u8], out: &mut Vec<u8>) -> Vec<Ev> {
        if self.raw {
            self.esc.clear();
            self.utf8.clear();
            return if data.is_empty() {
                Vec::new()
            } else {
                vec![Ev::Raw(data.to_vec())]
            };
        }
        let mut evs = Vec::new();
        for &b in data {
            if let Some(e) = self.byte(b, out) {
                evs.push(e);
            }
        }
        evs
    }

    fn byte(&mut self, b: u8, out: &mut Vec<u8>) -> Option<Ev> {
        // 转义序列：ESC [ … 字母或 ~，ESC O 字母
        if !self.esc.is_empty() {
            self.esc.push(b);
            let done = match self.esc.as_slice() {
                [0x1b, b'[' | b'O'] => false,
                [0x1b, b'[' | b'O', .., last] => last.is_ascii_alphabetic() || *last == b'~',
                [0x1b, _] => true,
                _ => true,
            };
            if self.esc.len() > 8 || done {
                let seq = std::mem::take(&mut self.esc);
                self.escape(&seq, out);
            }
            return None;
        }
        // UTF-8 多字节字符
        if b >= 0x80 {
            self.utf8.push(b);
            if let Ok(s) = std::str::from_utf8(&self.utf8) {
                let c = s.chars().next().unwrap();
                self.utf8.clear();
                self.insert(c, out);
            } else if self.utf8.len() >= 4 {
                self.utf8.clear();
            }
            return None;
        }
        self.utf8.clear();
        match b {
            0x1b => self.esc.push(b),
            b'\r' | b'\n' => {
                let text = self.pending();
                self.end(out);
                if !self.noecho {
                    out.extend_from_slice(b"\r\n");
                }
                let h = text.trim_end().to_string();
                if !h.trim().is_empty() && self.hist.last() != Some(&h) && !self.noecho {
                    self.hist.push(h);
                    if self.hist.len() > 500 {
                        self.hist.remove(0);
                    }
                }
                self.line.clear();
                self.cur = 0;
                self.hpos = None;
                self.prompt.clear();
                return Some(Ev::Line(text));
            }
            0x03 => {
                self.cancel_line("^C", out);
                return Some(Ev::Intr);
            }
            0x1a => return Some(Ev::Susp),
            0x04 => {
                if self.line.is_empty() {
                    return Some(Ev::Eof);
                }
                if self.cur < self.line.len() {
                    self.line.remove(self.cur);
                    self.redraw(out);
                }
            }
            0x7f | 0x08 => {
                if self.cur > 0 {
                    self.cur -= 1;
                    let c = self.line.remove(self.cur);
                    if self.cur == self.line.len() && !self.noecho {
                        // 删的是最后一个字：退回去、擦掉
                        let w = width(c);
                        for _ in 0..w {
                            out.extend_from_slice(b"\x08 \x08");
                        }
                    } else {
                        self.redraw(out);
                    }
                }
            }
            0x01 => self.move_to(0, out),
            0x05 => self.move_to(self.line.len(), out),
            0x02 => self.move_to(self.cur.saturating_sub(1), out),
            0x06 => self.move_to((self.cur + 1).min(self.line.len()), out),
            0x15 => {
                self.line.drain(..self.cur);
                self.cur = 0;
                self.redraw(out);
            }
            0x0b => {
                self.line.truncate(self.cur);
                self.redraw(out);
            }
            0x17 => {
                let mut i = self.cur;
                while i > 0 && self.line[i - 1] == ' ' {
                    i -= 1;
                }
                while i > 0 && self.line[i - 1] != ' ' {
                    i -= 1;
                }
                self.line.drain(i..self.cur);
                self.cur = i;
                self.redraw(out);
            }
            0x0c => {
                out.extend_from_slice(b"\x1b[H\x1b[2J");
                self.redraw(out);
            }
            0x10 => self.history_step(true, out),
            0x0e => self.history_step(false, out),
            b'\t' => self.complete(out),
            b if b >= 0x20 => self.insert(b as char, out),
            _ => {}
        }
        None
    }

    fn escape(&mut self, seq: &[u8], out: &mut Vec<u8>) {
        match seq {
            [0x1b, b'[' | b'O', b'A'] => self.history_step(true, out),
            [0x1b, b'[' | b'O', b'B'] => self.history_step(false, out),
            [0x1b, b'[' | b'O', b'C'] => self.move_to((self.cur + 1).min(self.line.len()), out),
            [0x1b, b'[' | b'O', b'D'] => self.move_to(self.cur.saturating_sub(1), out),
            [0x1b, b'[' | b'O', b'H'] | [0x1b, b'[', b'1' | b'7', b'~'] => self.move_to(0, out),
            [0x1b, b'[' | b'O', b'F'] | [0x1b, b'[', b'4' | b'8', b'~'] => {
                self.move_to(self.line.len(), out)
            }
            [0x1b, b'[', b'3', b'~'] => {
                if self.cur < self.line.len() {
                    self.line.remove(self.cur);
                    self.redraw(out);
                }
            }
            // 别的序列（功能键等）不理；ESC 后面跟着普通字符时，那个字符照常处理
            [0x1b, c] if *c != b'[' && *c != b'O' => {
                let _ = self.byte(*c, out);
            }
            _ => {}
        }
    }

    fn insert(&mut self, c: char, out: &mut Vec<u8>) {
        self.line.insert(self.cur, c);
        self.cur += 1;
        if self.noecho {
            return;
        }
        let mut b = [0u8; 4];
        if self.cur == self.line.len() {
            out.extend_from_slice(c.encode_utf8(&mut b).as_bytes());
        } else if text_width(&self.prompt) + self.line.iter().map(|c| width(*c)).sum::<usize>()
            < self.cols as usize
        {
            // 一行放得下：只写新字和它后面的部分，再把光标退回来
            out.extend_from_slice(c.encode_utf8(&mut b).as_bytes());
            let tail: String = self.line[self.cur..].iter().collect();
            out.extend_from_slice(tail.as_bytes());
            left(out, text_width(&tail));
        } else {
            self.redraw(out);
        }
    }

    fn move_to(&mut self, to: usize, out: &mut Vec<u8>) {
        if to == self.cur {
            return;
        }
        if !self.noecho {
            if to < self.cur {
                let w: usize = self.line[to..self.cur].iter().map(|c| width(*c)).sum();
                left(out, w);
            } else {
                let w: usize = self.line[self.cur..to].iter().map(|c| width(*c)).sum();
                out.extend_from_slice(format!("\x1b[{w}C").as_bytes());
            }
        }
        self.cur = to;
    }

    /// 放弃正在编辑的这一行：光标挪到行尾，写上 `mark`（`^C`、`^Z`）换行，清掉这一行。
    pub fn cancel_line(&mut self, mark: &str, out: &mut Vec<u8>) {
        self.end(out);
        out.extend_from_slice(mark.as_bytes());
        out.extend_from_slice(b"\r\n");
        self.line.clear();
        self.cur = 0;
        self.hpos = None;
        self.prompt.clear();
    }

    /// 在正在编辑的这一行上方插进一段输出（后台作业的输出，应当以换行结尾）：回到行首擦掉这一行，
    /// 写输出（`\n` 写成 `\r\n`），再把提示符和已经敲的字画回来、光标放回原处。
    pub fn print_above(&self, text: &str) -> Vec<u8> {
        let mut o = Vec::new();
        let editing = !self.raw && (!self.line.is_empty() || !self.prompt.is_empty());
        if editing {
            o.extend_from_slice(b"\r\x1b[K");
        }
        let mut prev = 0u8;
        for b in text.bytes() {
            if b == b'\n' && prev != b'\r' {
                o.push(b'\r');
            }
            o.push(b);
            prev = b;
        }
        if editing {
            o.extend_from_slice(self.prompt.as_bytes());
            if !self.noecho {
                let t: String = self.line.iter().collect();
                o.extend_from_slice(t.as_bytes());
                let back: usize = self.line[self.cur..].iter().map(|c| width(*c)).sum();
                left(&mut o, back);
            }
        }
        o
    }

    /// 光标挪到行尾（回车、Ctrl-C 之前）。
    fn end(&mut self, out: &mut Vec<u8>) {
        let n = self.line.len();
        self.move_to(n, out);
    }

    /// 重画这一行：回到行首，写提示符和整行，清掉后面的，再把光标挪回去。
    fn redraw(&self, out: &mut Vec<u8>) {
        if self.noecho {
            return;
        }
        out.push(b'\r');
        out.extend_from_slice(self.prompt.as_bytes());
        let text: String = self.line.iter().collect();
        out.extend_from_slice(text.as_bytes());
        out.extend_from_slice(b"\x1b[K");
        let back: usize = self.line[self.cur..].iter().map(|c| width(*c)).sum();
        left(out, back);
    }

    fn history_step(&mut self, up: bool, out: &mut Vec<u8>) {
        if self.hist.is_empty() || self.noecho {
            return;
        }
        let next = match (self.hpos, up) {
            (None, true) => {
                self.stash = self.line.clone();
                Some(self.hist.len() - 1)
            }
            (None, false) => return,
            (Some(0), true) => Some(0),
            (Some(i), true) => Some(i - 1),
            (Some(i), false) if i + 1 < self.hist.len() => Some(i + 1),
            (Some(_), false) => None,
        };
        self.hpos = next;
        self.line = match next {
            Some(i) => self.hist[i].chars().collect(),
            None => std::mem::take(&mut self.stash),
        };
        self.cur = self.line.len();
        self.redraw(out);
    }

    /// Tab：补全光标前的这个词。只有一个候选时补全并加一个空格；几个候选时补到公共前缀，
    /// 已经补不下去时在下一行列出候选再重画。
    fn complete(&mut self, out: &mut Vec<u8>) {
        let mut start = self.cur;
        while start > 0 && !matches!(self.line[start - 1], ' ' | '"') {
            start -= 1;
        }
        let prefix: String = self.line[start..self.cur].iter().collect();
        let mut cands: Vec<&String> = self
            .words
            .iter()
            .filter(|w| w.starts_with(&prefix) && w.len() > prefix.len())
            .collect();
        cands.sort();
        cands.dedup();
        if cands.is_empty() {
            out.push(0x07);
            return;
        }
        let mut common: String = cands[0].clone();
        for c in &cands[1..] {
            while !c.starts_with(&common) {
                common.pop();
            }
        }
        let mut add: Vec<char> = common[prefix.len()..].chars().collect();
        if cands.len() == 1 {
            add.push(' ');
        }
        if add.is_empty() {
            let list: Vec<&str> = cands.iter().map(|s| s.as_str()).collect();
            out.extend_from_slice(b"\r\n");
            out.extend_from_slice(list.join("  ").as_bytes());
            out.extend_from_slice(b"\r\n");
            self.redraw(out);
            return;
        }
        for c in add {
            self.insert(c, out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(p: &mut Pty, keys: &[u8]) -> (Vec<Ev>, String) {
        let mut out = Vec::new();
        let ev = p.feed(keys, &mut out);
        (ev, String::from_utf8_lossy(&out).into_owned())
    }

    #[test]
    fn editing_keys() {
        let mut p = Pty::new();
        // 普通输入回显；左移两格插入、行中间退格
        let (ev, echo) = feed(&mut p, b"helo");
        assert!(ev.is_empty());
        assert_eq!(echo, "helo");
        feed(&mut p, b"\x1b[D");
        let (_, echo) = feed(&mut p, b"l");
        assert_eq!(echo, "lo\x1b[1D", "只写新字和后面的部分");
        assert_eq!(p.pending(), "hello");
        // Home、Ctrl-K 删到行尾、End、Ctrl-W 删一个词
        feed(&mut p, b"\x01");
        feed(&mut p, b"\x1b[C\x1b[C\x0b");
        assert_eq!(p.pending(), "he");
        feed(&mut p, b"\x05 world");
        feed(&mut p, b"\x17");
        assert_eq!(p.pending(), "he ");
        // Delete 删光标下的字，Ctrl-U 删到行首
        feed(&mut p, b"\x01\x1b[3~");
        assert_eq!(p.pending(), "e ");
        feed(&mut p, b"\x05\x15");
        assert_eq!(p.pending(), "");
        // 回车交出一行
        let (ev, echo) = feed(&mut p, b"abc\r");
        assert_eq!(ev, vec![Ev::Line("abc".into())]);
        assert!(echo.ends_with("\r\n"));
    }

    #[test]
    fn history_and_signals() {
        let mut p = Pty::new();
        feed(&mut p, b"one\rtwo\r");
        // 上：two，再上：one，下：two，再下：回到正在编辑的那一行
        feed(&mut p, b"x");
        feed(&mut p, b"\x1b[A");
        assert_eq!(p.pending(), "two");
        feed(&mut p, b"\x1b[A");
        assert_eq!(p.pending(), "one");
        feed(&mut p, b"\x1b[B\x1b[B");
        assert_eq!(p.pending(), "x");
        let (ev, echo) = feed(&mut p, b"\x03");
        assert_eq!(ev, vec![Ev::Intr]);
        assert!(echo.contains("^C"));
        assert_eq!(p.pending(), "");
        let (ev, _) = feed(&mut p, b"\x04");
        assert_eq!(ev, vec![Ev::Eof]);
        assert_eq!(p.history(), ["one", "two"]);
    }

    #[test]
    fn completion_wide_chars_raw_and_noecho() {
        let mut p = Pty::new();
        p.words = vec!["history".into(), "hostname".into(), "help".into()];
        feed(&mut p, b"hi\t");
        assert_eq!(p.pending(), "history ");
        feed(&mut p, b"\x15h\t");
        // 三个候选、公共前缀就是 h：列出候选
        let (_, echo) = feed(&mut p, b"\t");
        assert!(echo.contains("help  history  hostname"), "{echo:?}");
        // 宽字符：退格擦两列
        let mut q = Pty::new();
        let (_, echo) = feed(&mut q, "中".as_bytes());
        assert_eq!(echo, "中");
        let (_, echo) = feed(&mut q, b"\x7f");
        assert_eq!(echo, "\x08 \x08\x08 \x08");
        assert_eq!(text_width("\x1b[1;32mpod\x1b[0m:中$ "), 8);
        // 原始模式：按键原样交给程序，不回显
        q.raw = true;
        let (ev, echo) = feed(&mut q, b"\x1b[A\x03");
        assert_eq!(ev, vec![Ev::Raw(b"\x1b[A\x03".to_vec())]);
        assert!(echo.is_empty());
        assert_eq!(q.output("a\nb"), b"a\nb");
        q.raw = false;
        assert_eq!(q.output("a\nb"), b"a\r\nb");
        // 不回显：照样交出一行，不进历史
        q.noecho = true;
        let (ev, echo) = feed(&mut q, b"secret\r");
        assert_eq!(ev, vec![Ev::Line("secret".into())]);
        assert!(echo.is_empty());
        assert!(q.history().is_empty());
    }

    #[test]
    fn suspend_and_output_above_the_line() {
        let mut p = Pty::new();
        p.after_output("pod:/$ ");
        feed(&mut p, b"abcd\x1b[D\x1b[D");
        // Ctrl-Z 不回显也不动这一行，由 shell 决定
        let (ev, echo) = feed(&mut p, b"\x1a");
        assert_eq!(ev, vec![Ev::Susp]);
        assert!(echo.is_empty());
        assert_eq!(p.pending(), "abcd");
        // 后台输出：擦掉这一行，写输出，再画回提示符和 abcd，光标退回两列
        let o = String::from_utf8(p.print_above("[1] done\nx\n")).unwrap();
        assert_eq!(o, "\r\x1b[K[1] done\r\nx\r\npod:/$ abcd\x1b[2D");
        // 前台有作业时 shell 放弃这一行
        let mut out = Vec::new();
        p.cancel_line("^Z", &mut out);
        assert!(String::from_utf8_lossy(&out).ends_with("^Z\r\n"));
        assert_eq!(p.pending(), "");
        // 光标在行首、没有提示符时直接写
        assert_eq!(p.print_above("y\n"), b"y\r\n");
        // 原始模式下 Ctrl-Z 是按键
        p.raw = true;
        assert_eq!(feed(&mut p, b"\x1a").0, vec![Ev::Raw(vec![0x1a])]);
    }

    #[test]
    fn redraw_keeps_the_prompt() {
        let mut p = Pty::new();
        p.after_output("banner\n> ");
        assert_eq!(p.prompt, "> ");
        feed(&mut p, b"ac\x1b[Db");
        let mut out = Vec::new();
        p.feed(b"\x0c", &mut out);
        let s = String::from_utf8_lossy(&out);
        assert!(s.contains("\r> abc"), "{s:?}");
    }
}
