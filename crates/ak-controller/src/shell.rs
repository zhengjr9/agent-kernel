//! Pod 里的交互式 shell：`kubectl exec -it POD -- sh`（`bash`、`ash`、`zsh`、`dash`、`aksh` 也行），
//! 以及 `kubectl exec POD -- sh -c 命令` / `sh 文件`。
//!
//! Agent 的 Pod 里没有 /bin/sh，跑的是 AgentScript，所以这里在控制面上给每个会话做一个 shell。分成几块：
//!
//! - `shparse.rs`：语法（列表、与或链、管道、复合命令、函数、here-doc、AgentScript 段）；
//! - `shexp.rs`：参数展开、算术、`test`、`printf`；
//! - `shell_exec.rs`：执行（每个作业一个线程，管道的各段同时跑），作业控制，伴随 Pod；
//! - `shell_builtin.rs`：内置命令；`shell_io.rs`：管道、文件、描述符表；
//! - 这个文件：终端那一头。终端（`pty.rs`）负责按键、行编辑、历史和 Tab 补全；回车后的一行交给解析器，
//!   没写完（引号、`if` 没有 `fi`、here-doc 的正文……）就出 `PS2`（`> `）接着读；解析出来的与或链一条一条地
//!   作为作业交给执行的线程。作业的输出、状态变化经一个通道回到这里写到终端：前台作业的直接写，后台作业的
//!   按整行插到正在编辑的行上方（`Pty::print_above`）。Ctrl-C / Ctrl-Z 发给占着终端的作业；前台作业读终端时
//!   （`read`、`cat`，或者读 `stdin@` 的 AgentScript）把敲的行交给它。
//!
//! 不带 `-t`、stdin 是管道时（`kubectl exec -i POD -- sh < script`）没有提示符、回显和作业通知，标准错误走
//! 单独的 stderr 通道；输入读完后等后台作业跑完再退出。命令行上给了参数（`sh -c 命令`、`sh 文件`）时只跑那个
//! 脚本，终端（或者 stdin）的输入只给读输入的命令。
use crate::exec::{chan, finish_code, frame, Frames, ShortReads};
use crate::pty::{Ev, Pty};
use crate::shell_exec::{
    resume_job, signal_job, stop_job, Ctx, Event, Globals, Interp, JState, JobCtl, Var,
};
use crate::shell_io::Fds;
use crate::shparse::{self, AndOr, List};
use crate::Shared;
use std::collections::{BTreeMap, VecDeque};
use std::io::{Read, Write};
use std::sync::mpsc::{sync_channel, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// 当作 shell 处理的命令名。
pub const SHELLS: &[&str] = &[
    "sh",
    "bash",
    "ash",
    "zsh",
    "dash",
    "aksh",
    "/bin/sh",
    "/bin/bash",
    "/bin/ash",
    "/bin/zsh",
];

/// 空闲多久没输入就关掉会话。
const IDLE: Duration = Duration::from_secs(1800);
/// 会话结束时 EXIT trap 最多跑这么久。
const EXIT_TRAP_LIMIT: Duration = Duration::from_secs(30);

/// Tab 补全的词：内置命令、AgentScript 的工具和常用的词、shell 的保留字、定义了的函数。
fn words(funcs: &[String]) -> Vec<String> {
    let tools = [
        "node", "clock", "kv!", "kv@", "ask", "notify", "env@", "call", "api", "http", "tcp",
        "udp", "file@", "file!", "file-", "files", "stdin@", "key@", "tty!", "tty@", "time", "ms",
    ];
    let core = [
        "emit", "dup", "drop", "swap", "over", "rot", "cat", "len", "num", "if", "then", "else",
        "times", "loop",
    ];
    let reserved = [
        "elif", "fi", "for", "in", "do", "done", "while", "until", "case", "esac", "function",
    ];
    let mut v: Vec<String> = crate::shell_builtin::BUILTINS
        .iter()
        .filter(|b| !b.starts_with('/'))
        .chain(tools.iter())
        .chain(core.iter())
        .chain(reserved.iter())
        .map(|s| s.to_string())
        .chain(funcs.iter().cloned())
        .collect();
    v.sort();
    v.dedup();
    v
}

/// 会话开始时的 shell 状态：Pod 的环境变量（export 的），当前目录 `/`。
fn globals(st: &Shared, ns: &str, pod: &str) -> Globals {
    let mut base = BTreeMap::new();
    base.insert("POD_NAME".to_string(), pod.to_string());
    base.insert("POD_NAMESPACE".to_string(), ns.to_string());
    {
        let s = st.lock().unwrap();
        if let Some(t) = s.find_pod(ns, pod).and_then(|id| s.tasks.get(&id)) {
            if let Ok(vars) = crate::k8s::resolve_env(&s, ns, &t.spec.env) {
                base.extend(vars);
            }
        }
    }
    let var = |v: &str, exported| Var {
        val: v.into(),
        exported,
        readonly: false,
    };
    let mut vars: BTreeMap<String, Var> = base
        .iter()
        .map(|(k, v)| (k.clone(), var(v, true)))
        .collect();
    vars.insert("PWD".into(), var("/", false));
    vars.entry("PS2".into()).or_insert_with(|| var("> ", false));
    vars.entry("HOSTNAME".into())
        .or_insert_with(|| var(pod, false));
    Globals {
        vars,
        cwd: "/".into(),
        base,
        ..Globals::default()
    }
}

/// 写到终端的东西（按顺序在一轮处理之后写出去）。
#[derive(Debug, Clone, PartialEq)]
enum Out {
    /// 前台的输出；Some 时先把终端设成（程序的）原始 / 普通模式
    Fg(String, Option<bool>),
    /// 前台的标准错误（终端上和标准输出一样，不带 `-t` 时走 stderr 通道）
    Err(String),
    /// 后台作业的输出：插在正在编辑的行上方（第二项：是不是标准错误）
    Bg(String, bool),
}

/// 会话：终端那一头的状态。
struct Sh {
    ctx: Arc<Ctx>,
    rx: Receiver<Event>,
    /// 会话的 shell 状态（变量、函数、当前目录、选项、trap），前台作业直接用它
    g: Arc<Mutex<Globals>>,
    /// 会话的位置参数（`set -- a b`）
    args: Arc<Mutex<Vec<String>>>,
    /// 会话自己（不是作业）做事时用的“作业”：起后台作业
    shjob: Arc<JobCtl>,
    tty: bool,
    /// 命令行上给了脚本（`sh -c …`）：不出提示符，敲的行只给读输入的命令
    script: bool,
    /// `$?`
    status: i32,
    /// 前台作业
    fg: Option<u64>,
    /// 这一行还没跑的与或链
    items: VecDeque<AndOr>,
    /// 还没交出去的行（第二项：提前敲的，执行时在提示符后面再显示一次，和 readline 一样）
    queue: VecDeque<(String, bool)>,
    /// 没写完的命令（出了 `PS2` 接着读）
    pending: String,
    /// 一行跑完了，要显示提示符
    need_prompt: bool,
    /// 输入读完了（stdin 的管道关了）
    eof: bool,
    /// 会话的退出码（决定退出了）
    exit: Option<i32>,
    /// 在跑会话的 EXIT trap：跑完以这个退出码退出
    exiting: Option<(i32, Instant)>,
    /// 后台作业还没写完一整行的输出：作业 → (标准输出, 标准错误)
    partial: BTreeMap<u64, (String, String)>,
    /// 上次看到的后台作业的状态（变了的在提示符之前报告）
    seen: BTreeMap<u64, JState>,
    out: Vec<Out>,
}

impl Sh {
    fn new(st: &Shared, ns: &str, pod: &str, tty: bool, script: bool) -> Sh {
        let (tx, rx) = sync_channel(4096);
        let ctx = Ctx::new(st, ns, pod, tty, tx);
        let g = Arc::new(Mutex::new(globals(st, ns, pod)));
        let shjob = JobCtl::new(0, 0, "", false, g.clone());
        Sh {
            ctx,
            rx,
            g,
            args: Arc::new(Mutex::new(Vec::new())),
            shjob,
            tty,
            script,
            status: 0,
            fg: None,
            items: VecDeque::new(),
            queue: VecDeque::new(),
            pending: String::new(),
            need_prompt: false,
            eof: false,
            exit: None,
            exiting: None,
            partial: BTreeMap::new(),
            seen: BTreeMap::new(),
            out: Vec::new(),
        }
    }

    fn interactive(&self) -> bool {
        self.tty && !self.script
    }

    fn prompt(&self) -> String {
        if !self.interactive() {
            return String::new();
        }
        if !self.pending.is_empty() {
            return self
                .g
                .lock()
                .unwrap()
                .get("PS2")
                .unwrap_or("> ")
                .to_string();
        }
        let mark = if self.status == 0 { "32" } else { "31" };
        let cwd = self.g.lock().unwrap().cwd.clone();
        format!(
            "\x1b[1;{mark}m{}\x1b[0m:\x1b[1;34m{cwd}\x1b[0m$ ",
            self.ctx.pod
        )
    }

    fn job(&self, key: u64) -> Option<Arc<JobCtl>> {
        self.ctx.jobs.lock().unwrap().map.get(&key).cloned()
    }

    /// 占着终端的作业：前台作业；它在 `fg` 另一个作业时是那个作业（一路跟下去）。
    fn focus(&self) -> Option<Arc<JobCtl>> {
        let mut j = self.job(self.fg?)?;
        for _ in 0..16 {
            let t = j.m.lock().unwrap().fg_target;
            match t.and_then(|k| self.job(k)) {
                Some(n) => j = n,
                None => break,
            }
        }
        Some(j)
    }

    /// 作业的输出算前台的吗（前台作业、它 `fg` 的作业，会话自己）。
    fn is_front(&self, key: u64) -> bool {
        if key == 0 {
            return true;
        }
        let mut k = self.fg;
        for _ in 0..16 {
            match k {
                Some(x) if x == key => return true,
                Some(x) => k = self.job(x).and_then(|j| j.m.lock().unwrap().fg_target),
                None => return false,
            }
        }
        false
    }

    /// 占着终端、在读终端的伴随 Pod。
    fn focus_pod(&self) -> Option<u64> {
        self.focus()?.m.lock().unwrap().tty_pod
    }

    /// 前台作业的内置命令在读终端：(在读, 不回显)。
    fn focus_reading(&self) -> (bool, bool) {
        match self.focus() {
            Some(j) => {
                let s = j.m.lock().unwrap();
                (s.reading && s.tty_pod.is_none(), s.noecho)
            }
            None => (false, false),
        }
    }

    // ------------------------------------------------------------------ 作业的输出和状态

    fn drain_events(&mut self) {
        while let Ok(e) = self.rx.try_recv() {
            match e {
                Event::Out {
                    job,
                    err,
                    text,
                    raw,
                } => self.output(job, err, text, raw),
                Event::Ahead(t) => {
                    for l in t.split_inclusive('\n') {
                        if let Some(l) = l.strip_suffix('\n') {
                            self.queue
                                .push_back((l.trim_end_matches('\r').into(), true));
                        }
                    }
                }
                Event::Changed => {}
            }
        }
    }

    fn output(&mut self, job: u64, err: bool, text: String, raw: Option<bool>) {
        if self.is_front(job) {
            if err {
                self.out.push(Out::Err(text));
            } else {
                self.out.push(Out::Fg(text, raw));
            }
            return;
        }
        // 后台作业：攒成整行
        let p = self.partial.entry(job).or_default();
        let buf = if err { &mut p.1 } else { &mut p.0 };
        buf.push_str(&text);
        if let Some(k) = buf.rfind('\n') {
            let rest = buf.split_off(k + 1);
            let line = std::mem::replace(buf, rest);
            self.out.push(Out::Bg(line, err));
        }
    }

    /// 作业结束了：没写完一行的输出也写出去。
    fn flush_partial(&mut self, key: u64) {
        if let Some((o, e)) = self.partial.remove(&key) {
            for (t, err) in [(o, false), (e, true)] {
                if !t.is_empty() {
                    self.out.push(Out::Bg(format!("{t}\n"), err));
                }
            }
        }
    }

    /// 看前台作业：跑完了就记下退出码，被挂起了就让出终端。
    fn check_fg(&mut self) {
        let Some(k) = self.fg else { return };
        let Some(j) = self.job(k) else {
            self.fg = None;
            self.need_prompt = true;
            return;
        };
        let (state, status, exit, abort, killed) = {
            let s = j.m.lock().unwrap();
            (s.state, s.status, s.exit, s.abort, s.killed)
        };
        match state {
            JState::Running => {}
            JState::Stopped(_) => {
                // Ctrl-Z 在 suspend 里处理了；这里是别的作业 `kill -STOP` 了它
                self.drain_events();
                self.stopped(&j);
            }
            JState::Done => {
                // 作业写的东西都在它结束之前送进了通道
                self.drain_events();
                self.flush_partial(k);
                self.fg = None;
                {
                    let mut jobs = self.ctx.jobs.lock().unwrap();
                    jobs.fg = None;
                    jobs.reap(k);
                }
                self.status = status;
                self.seen.remove(&k);
                if let Some(c) = exit {
                    self.items.clear();
                    self.quit(c);
                } else if abort || killed.is_some() {
                    // 展开出错、Ctrl-C：这一行剩下的不跑了
                    self.items.clear();
                }
                if self.items.is_empty() {
                    self.need_prompt = true;
                }
            }
        }
    }

    /// 占着终端的作业停下了：报告，让出终端，`$?` 是 148。
    fn stopped(&mut self, j: &Arc<JobCtl>) {
        let k = j.key;
        let line = {
            let mut jobs = self.ctx.jobs.lock().unwrap();
            let n = jobs.next_num();
            {
                let mut s = j.m.lock().unwrap();
                if s.num == 0 {
                    s.num = n;
                }
                s.bg = false;
                s.report = false;
                self.seen.insert(k, s.state);
            }
            jobs.touch(k);
            if jobs.fg == Some(k) {
                jobs.fg = None;
            }
            jobs.line(k, false)
        };
        self.out.push(Out::Fg(format!("{line}\n"), None));
        if self.fg == Some(k) {
            self.fg = None;
            self.status = 148;
            if self.items.is_empty() {
                self.need_prompt = true;
            }
        }
    }

    /// 下一个提示符之前：报告后台作业的变化（跑完了、被停掉了、挂起了）。
    fn notices(&mut self) {
        let jobs: Vec<(u32, u64, Arc<JobCtl>)> = {
            let jobs = self.ctx.jobs.lock().unwrap();
            jobs.map
                .iter()
                .map(|(k, j)| (j.m.lock().unwrap().num, *k, j.clone()))
                .collect()
        };
        let mut todo: Vec<(u32, u64)> = Vec::new();
        for (num, k, j) in &jobs {
            if Some(*k) == self.fg {
                continue;
            }
            let mut s = j.m.lock().unwrap();
            let changed = s.bg && s.state != JState::Running && self.seen.get(k) != Some(&s.state);
            if s.report || changed {
                s.report = false;
                todo.push((*num, *k));
            }
            self.seen.insert(*k, s.state);
        }
        todo.sort();
        for (_, k) in todo {
            self.flush_partial(k);
            let line = self.ctx.jobs.lock().unwrap().line(k, false);
            if self.interactive() {
                self.out.push(Out::Fg(format!("{line}\n"), None));
            }
            let done = self
                .job(k)
                .is_some_and(|j| j.m.lock().unwrap().state == JState::Done);
            if done {
                self.ctx.jobs.lock().unwrap().reap(k);
                self.seen.remove(&k);
            }
        }
        // 不带终端时不报告，跑完的作业在这里拿掉
        if !self.interactive() {
            for (_, k, j) in &jobs {
                if Some(*k) != self.fg && j.m.lock().unwrap().state == JState::Done {
                    self.flush_partial(*k);
                    self.ctx.jobs.lock().unwrap().reap(*k);
                    self.seen.remove(k);
                }
            }
        }
    }

    /// 有挂起的 / 在跑的作业吗（exit 之前警告）。
    fn live_jobs(&self) -> Option<&'static str> {
        let jobs = self.ctx.jobs.lock().unwrap();
        let mut running = false;
        for j in jobs.map.values() {
            let s = j.m.lock().unwrap();
            match s.state {
                JState::Stopped(_) => return Some("There are stopped jobs.\n"),
                JState::Running => running = true,
                JState::Done => {}
            }
        }
        running.then_some("There are running jobs.\n")
    }

    fn running_jobs(&self) -> bool {
        let jobs = self.ctx.jobs.lock().unwrap();
        jobs.map
            .values()
            .any(|j| j.m.lock().unwrap().state == JState::Running)
    }

    // ------------------------------------------------------------------ 跑命令

    fn parse(&self, src: &str) -> Result<List, shparse::Error> {
        let funcs: Vec<String> = self.g.lock().unwrap().funcs.keys().cloned().collect();
        shparse::parse(src, &|w| {
            crate::shell_builtin::is_builtin(w) || funcs.iter().any(|f| f == w)
        })
    }

    /// 跑一条与或链：`&` 结尾的是后台作业，别的是前台作业（用会话的 shell 状态，自己一个线程）。
    fn launch(&mut self, ao: AndOr) {
        if ao.bg {
            let mut it = Interp::new(&self.ctx, &self.shjob, self.g.clone(), Fds::term());
            it.args = self.args.lock().unwrap().clone();
            it.status = self.status;
            it.interactive = self.interactive();
            it.spawn_bg(&ao);
            self.status = 0;
            return;
        }
        let job = {
            let mut jobs = self.ctx.jobs.lock().unwrap();
            let key = jobs.next_key;
            jobs.next_key += 1;
            jobs.next_pid += 1;
            let job = JobCtl::new(key, jobs.next_pid, &ao.text, false, self.g.clone());
            jobs.map.insert(key, job.clone());
            jobs.fg = Some(key);
            job
        };
        self.fg = Some(job.key);
        let mut it = Interp::new(&self.ctx, &job, self.g.clone(), Fds::term());
        it.args = self.args.lock().unwrap().clone();
        it.args_out = Some(self.args.clone());
        it.status = self.status;
        it.interactive = self.interactive();
        std::thread::spawn(move || {
            let mut it = it;
            it.run_job(&[ao], false)
        });
    }

    /// 决定退出：有 EXIT trap 先跑它。
    fn quit(&mut self, code: i32) {
        if self.exiting.is_some() {
            return;
        }
        let trap = self.g.lock().unwrap().traps.remove("EXIT");
        match trap.filter(|t| !t.is_empty()).map(|t| self.parse(&t)) {
            Some(Ok(l)) if !l.is_empty() => {
                self.exiting = Some((code, Instant::now()));
                self.status = code;
                self.items = l
                    .into_iter()
                    .map(|mut a| {
                        a.bg = false;
                        a
                    })
                    .collect();
            }
            _ => self.exit = Some(code),
        }
    }

    /// 一行输入（shell 不忙的时候）：接到没写完的命令后面，解析出来就跑。
    fn take_line(&mut self, line: String, again: bool) {
        if again && self.interactive() {
            self.out.push(Out::Fg(format!("{line}\n"), None));
        }
        if self.pending.is_empty() {
            let t = line.trim_start();
            if !t.starts_with("exit") && !t.starts_with("logout") {
                self.ctx
                    .exit_warned
                    .store(false, std::sync::atomic::Ordering::SeqCst);
            }
        }
        self.pending.push_str(&line);
        self.pending.push('\n');
        match self.parse(&self.pending) {
            Ok(items) => {
                self.pending.clear();
                self.items = items.into();
                self.need_prompt = true;
            }
            // 没写完：出 PS2 接着读
            Err(shparse::Error::Incomplete(_)) => self.need_prompt = true,
            Err(e) => {
                self.pending.clear();
                self.out.push(Out::Err(format!("sh: {e}\n")));
                self.status = 2;
                self.need_prompt = true;
                // 管道送进来的脚本里的语法错误：和 sh 一样结束
                if !self.interactive() {
                    self.quit(2);
                }
            }
        }
    }

    /// 输入完了还有没写完的命令。
    fn unfinished(&mut self) {
        if self.pending.is_empty() {
            return;
        }
        let e = match self.parse(&self.pending) {
            Err(e) => e.to_string(),
            Ok(_) => "syntax error: unexpected end of file".into(),
        };
        self.pending.clear();
        self.out.push(Out::Err(format!("sh: {e}\n")));
        self.status = 2;
        self.need_prompt = true;
    }

    /// 往前推：看作业、跑这一行剩下的、显示提示符、取下一行。
    fn pump(&mut self, hist: &[String]) {
        loop {
            self.drain_events();
            self.check_fg();
            if let Some((code, since)) = self.exiting {
                if (self.fg.is_none() && self.items.is_empty()) || since.elapsed() > EXIT_TRAP_LIMIT
                {
                    self.exit = Some(code);
                }
            }
            if self.exit.is_some() {
                break;
            }
            if self.fg.is_some() {
                self.feed_reader();
                break;
            }
            if let Some(item) = self.items.pop_front() {
                *self.ctx.history.lock().unwrap() = hist.to_vec();
                self.launch(item);
                continue;
            }
            if self.need_prompt {
                self.need_prompt = false;
                self.notices();
                if !self.script {
                    let p = self.prompt();
                    self.out.push(Out::Fg(p, None));
                }
            }
            if self.script {
                // 命令行上的脚本跑完了
                self.notices();
                self.quit(self.status);
                continue;
            }
            let Some((line, again)) = self.queue.pop_front() else {
                if self.eof && !self.pending.is_empty() {
                    self.unfinished();
                    if !self.interactive() {
                        self.quit(2);
                    }
                    continue;
                }
                break;
            };
            self.take_line(line, again);
        }
    }

    /// 前台作业的内置命令在读终端：提前敲的行给它，输入读完了告诉它。
    fn feed_reader(&mut self) {
        let (reading, _) = self.focus_reading();
        if !reading || self.ctx.has_line() {
            return;
        }
        if let Some((l, _)) = self.queue.pop_front() {
            self.ctx.push_line(Some(format!("{l}\n")));
        } else if self.eof {
            self.ctx.push_line(None);
        }
    }

    /// 敲了一行（回车，或者管道来的一行）。
    fn line(&mut self, l: String) {
        if self.tty {
            if let Some(id) = self.focus_pod() {
                // 前台的 AgentScript 在读终端
                let mut b = l.into_bytes();
                b.push(b'\n');
                crate::stdio::push(&mut self.ctx.st.lock().unwrap(), id, &b);
                return;
            }
        }
        if self.focus_reading().0 && self.queue.is_empty() && !self.ctx.has_line() {
            self.ctx.push_line(Some(format!("{l}\n")));
            return;
        }
        let ahead = self.tty && self.fg.is_some() && !self.script;
        self.queue.push_back((l, ahead));
    }

    /// 终端上的 Ctrl-D。
    fn eof_key(&mut self) {
        if let Some(id) = self.focus_pod() {
            crate::stdio::close(&mut self.ctx.st.lock().unwrap(), id);
            return;
        }
        if self.focus_reading().0 {
            self.ctx.push_line(None);
            return;
        }
        if self.fg.is_some() || self.script {
            return;
        }
        if !self.pending.is_empty() {
            self.unfinished();
            return;
        }
        let warned = self
            .ctx
            .exit_warned
            .swap(true, std::sync::atomic::Ordering::SeqCst);
        match self.live_jobs() {
            Some(w) if !warned => {
                self.out.push(Out::Fg(w.into(), None));
                self.need_prompt = true;
            }
            _ => {
                self.out.push(Out::Fg("exit\n".into(), None));
                self.quit(self.status);
            }
        }
    }

    /// Ctrl-C：停掉占着终端的作业，这一行剩下的不跑了（作业设了 INT 的 trap 时交给 trap）。
    fn interrupt(&mut self) {
        let Some(j) = self.focus() else {
            self.pending.clear();
            self.status = 130;
            self.need_prompt = true;
            return;
        };
        let trapped =
            j.m.lock()
                .unwrap()
                .g
                .lock()
                .unwrap()
                .traps
                .contains_key("INT");
        signal_job(&self.ctx, &j, 2);
        if !trapped {
            self.items.clear();
        }
    }

    /// Ctrl-Z：挂起占着终端的作业（`wait` 不挂起，和 bash 一样）。
    fn suspend(&mut self, pty: &mut Pty, echo: &mut Vec<u8>) {
        let Some(j) = self.focus() else { return };
        if j.m.lock().unwrap().waiting {
            return;
        }
        pty.cancel_line("^Z", echo);
        stop_job(&self.ctx, &j, "");
        self.stopped(&j);
    }

    /// 会话结束：停掉作业（`nohup` / `disown` 的除外），删掉它们的伴随 Pod。
    fn kill_all(&mut self) {
        let jobs: Vec<Arc<JobCtl>> = self
            .ctx
            .jobs
            .lock()
            .unwrap()
            .map
            .values()
            .cloned()
            .collect();
        for j in jobs {
            let mut s = j.m.lock().unwrap();
            if s.nohup || s.disowned || s.state == JState::Done {
                continue;
            }
            s.killed = Some(1);
            let pods: Vec<u64> = s.pods.iter().map(|(p, _)| *p).collect();
            drop(s);
            {
                let mut g = self.ctx.st.lock().unwrap();
                for p in pods {
                    g.delete_pod(p);
                }
            }
            resume_job(&self.ctx, &j);
            j.cv.notify_all();
        }
        self.ctx.detach();
    }

    fn resize(&mut self, w: u16, h: u16) {
        *self.ctx.size.lock().unwrap() = (w, h);
        let jobs: Vec<Arc<JobCtl>> = self
            .ctx
            .jobs
            .lock()
            .unwrap()
            .map
            .values()
            .cloned()
            .collect();
        let mut s = self.ctx.st.lock().unwrap();
        for j in jobs {
            if let Some(id) = j.m.lock().unwrap().tty_pod {
                crate::stdio::resize(&mut s, id, w, h);
            }
        }
    }

    /// 终端的模式跟着占着终端的那个：AgentScript 的 `tty!`、`key@`，`read -s`。
    fn sync_pty(&self, pty: &mut Pty) {
        if !self.tty {
            return;
        }
        if let Some(id) = self.focus_pod() {
            crate::exec::sync_pty(&self.ctx.st, id, pty);
        } else {
            pty.raw = false;
            pty.noecho = self.focus_reading().1;
        }
    }

    /// 都跑完了（不带终端时：输入读完、命令和后台作业都跑完就退出）。
    fn drained(&self) -> bool {
        self.eof
            && self.queue.is_empty()
            && self.items.is_empty()
            && self.pending.is_empty()
            && self.fg.is_none()
            && self.exiting.is_none()
            && !self.running_jobs()
    }
}

/// 交互式 shell（`kubectl exec -it POD -- sh`）或者读管道的 shell（`kubectl exec -i POD -- sh < script`）。
pub fn run<S: Read + Write>(
    stream: &mut S,
    st: &Shared,
    ns: &str,
    name: &str,
    tty: bool,
    stdin: bool,
) -> std::io::Result<()> {
    run_args(stream, st, ns, name, tty, stdin, &[])
}

/// 同上；`args` 是命令行上 shell 后面的参数（`sh -c 命令`、`sh 文件 参数…`）。
pub fn run_args<S: Read + Write>(
    stream: &mut S,
    st: &Shared,
    ns: &str,
    name: &str,
    tty: bool,
    stdin: bool,
    args: &[String],
) -> std::io::Result<()> {
    let _short = ShortReads::on();
    let script = !args.is_empty();
    let mut frames = Frames { buf: Vec::new() };
    let mut pty = Pty::new();
    let mut sh = Sh::new(st, ns, name, tty, script);
    pty.words = words(&[]);
    let mut pipe_buf: Vec<u8> = Vec::new();
    sh.eof = !stdin;
    let mut last_input = Instant::now();
    let mut last_ping = Instant::now();
    // 写到终端：普通模式 \n → \r\n，并记下当前行（重画用）；不带 -t 时标准错误走通道 2
    let write = |stream: &mut S, pty: &mut Pty, o: Out| -> std::io::Result<()> {
        let (text, ch, above, raw) = match o {
            Out::Fg(t, raw) => (t, 1, false, raw),
            Out::Err(t) => (t, if tty { 1 } else { 2 }, false, None),
            Out::Bg(t, err) => (t, if err && !tty { 2 } else { 1 }, true, None),
        };
        if let Some(r) = raw {
            pty.raw = r;
        }
        if text.is_empty() {
            return Ok(());
        }
        let bytes = if !tty {
            text.into_bytes()
        } else if above {
            pty.print_above(&text)
        } else {
            pty.after_output(&text);
            pty.output(&text)
        };
        for c in bytes.chunks(32 * 1024) {
            stream.write_all(&chan(ch, c))?;
        }
        Ok(())
    };
    if script {
        // 命令行上的脚本：交给内置的 sh 跑（`sh -c …` 的选项、`$0`、位置参数都按它）
        let line: Vec<String> = std::iter::once("sh".to_string())
            .chain(args.iter().map(|a| crate::shell_exec::quote(a)))
            .collect();
        match sh.parse(&line.join(" ")) {
            Ok(l) => sh.items = l.into(),
            Err(e) => {
                sh.out.push(Out::Err(format!("sh: {e}\n")));
                sh.status = 2;
            }
        }
    } else if tty {
        let banner = {
            let s = st.lock().unwrap();
            let node = s
                .find_pod(ns, name)
                .and_then(|id| s.tasks.get(&id))
                .and_then(|t| t.node.clone())
                .unwrap_or_default();
            format!(
                "\x1b[1magent-kernel shell\x1b[0m on pod {ns}/{name} (node {node}). Type help for commands.\n"
            )
        };
        write(stream, &mut pty, Out::Fg(banner, None))?;
        let p = sh.prompt();
        write(stream, &mut pty, Out::Fg(p, None))?;
    }
    loop {
        // 客户端发来的
        let got = match frames.poll(stream) {
            Ok(f) => f,
            Err(_) => {
                sh.kill_all();
                return Ok(());
            }
        };
        let mut echo = Vec::new();
        let mut evs: Vec<Ev> = Vec::new();
        for (op, p) in got {
            match op {
                8 => {
                    sh.kill_all();
                    let _ = stream.write_all(&frame(8, &1000u16.to_be_bytes()));
                    return Ok(());
                }
                9 => stream.write_all(&frame(10, &p))?,
                1 | 2 => match p.split_first() {
                    Some((0, data)) => {
                        last_input = Instant::now();
                        if tty {
                            sh.sync_pty(&mut pty);
                            evs.extend(pty.feed(data, &mut echo));
                        } else {
                            pipe_buf.extend_from_slice(data);
                            while let Some(k) = pipe_buf.iter().position(|b| *b == b'\n') {
                                let l: Vec<u8> = pipe_buf.drain(..=k).collect();
                                let l = String::from_utf8_lossy(&l[..l.len() - 1])
                                    .trim_end_matches('\r')
                                    .to_string();
                                evs.push(Ev::Line(l));
                            }
                        }
                    }
                    Some((255, rest)) if rest.first() == Some(&0) => {
                        if !pipe_buf.is_empty() {
                            let l =
                                String::from_utf8_lossy(&std::mem::take(&mut pipe_buf)).to_string();
                            evs.push(Ev::Line(l));
                        }
                        sh.eof = true;
                    }
                    Some((4, data)) => {
                        if let Some((w, h)) = crate::exec::parse_resize(data) {
                            pty.cols = w;
                            pty.rows = h;
                            sh.resize(w, h);
                        }
                    }
                    _ => {}
                },
                _ => {}
            }
        }
        // 按键的结果
        for ev in evs {
            match ev {
                Ev::Line(l) => sh.line(l),
                Ev::Raw(b) => {
                    if let Some(id) = sh.focus_pod() {
                        crate::stdio::push(&mut st.lock().unwrap(), id, &b);
                    }
                }
                Ev::Eof => sh.eof_key(),
                Ev::Intr => sh.interrupt(),
                Ev::Susp => sh.suspend(&mut pty, &mut echo),
            }
        }
        if !echo.is_empty() {
            stream.write_all(&chan(1, &echo))?;
        }
        sh.pump(pty.history());
        // 不带终端：输入读完、命令和后台作业都跑完了（先跑 EXIT trap）
        if !tty && !script && sh.exit.is_none() && sh.drained() {
            sh.quit(sh.status);
            sh.pump(pty.history());
        }
        if tty {
            let funcs: Vec<String> = sh.g.lock().unwrap().funcs.keys().cloned().collect();
            let w = words(&funcs);
            if pty.words != w {
                pty.words = w;
            }
        }
        sh.sync_pty(&mut pty);
        for o in std::mem::take(&mut sh.out) {
            write(stream, &mut pty, o)?;
        }
        stream.flush()?;
        // 结束：exit、管道输入读完且命令（包括后台作业）都跑完
        if let Some(code) = sh.exit {
            sh.kill_all();
            return finish_code(stream, code as i64, "", tty);
        }
        if sh.fg.is_none() && !sh.running_jobs() && last_input.elapsed() > IDLE {
            sh.kill_all();
            write(
                stream,
                &mut pty,
                Out::Fg("\nidle for 30 minutes; logging out\n".into(), None),
            )?;
            return finish_code(stream, 0, "", tty);
        }
        if last_ping.elapsed() > Duration::from_secs(15) {
            stream.write_all(&frame(9, b""))?;
            last_ping = Instant::now();
        }
    }
}

#[cfg(test)]
#[path = "shell_tests.rs"]
mod tests;
