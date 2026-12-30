//! 内置 shell 的执行：每个作业一个线程，在线程里按语法树（`shparse.rs`）一条条地跑命令。
//!
//! - 会话的状态（变量、函数、当前目录、`set` 的选项、`trap`）在 [`Globals`] 里。前台作业直接用会话的那份
//!   （`cd`、赋值、函数定义改的是会话），后台作业、管道的各段、`( … )`、`$( … )` 用一份复制品（子 shell）。
//! - 管道的各段各是一个线程，同时跑，中间是有界的管道（`shell_io.rs`）：前一段边写后一段边读，
//!   `yes | head -n 3` 这样接不会结束的程序也行；读的一方不要了，写的一方就停下（相当于 SIGPIPE，退出码 141）。
//! - 不是 shell 命令的是一段 AgentScript：在目标 Pod 的节点上起伴随 Pod 跑，标准输入是管道或者文件时边读边
//!   送给它的 `stdin@`，它的输出边跑边写到标准输出，出错的原因写到标准错误。
//! - 作业控制：终端那边（`shell.rs`）经 [`JobCtl`] 停下（Ctrl-Z）、接着跑、停掉（Ctrl-C、`kill`）作业，
//!   作业的线程在每条命令之前和每次等待时看一眼；挂起时节点上的伴随 Pod 也被 `STOP`。
//!   设了 `trap` 的信号不停掉作业：正在等的那条命令被打断（退出码 128+信号），然后跑 trap 的命令。
use crate::shell_io::{pipe, DataIn, Fd, Fds, FileOut, Try, WErr};
use crate::shparse::{
    self, aslit, AndOr, Assign, CTok, Cmd, Compound, Conn, List, Part, Pipeline, ROp, Redir, SPart,
    Word,
};
use crate::Shared;
use std::collections::{BTreeMap, VecDeque};
use std::sync::mpsc::{SyncSender, TrySendError};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// 管道送给 AgentScript 时，节点那边的输入缓冲里最多攒这么多
const FEED_AHEAD: usize = 256 * 1024;
/// 不超过这么多的管道输入也放进环境变量 `STDIN`（AgentScript 的字符串最长 4096 字节）
const MAX_STDIN_ENV: usize = 4096;
/// 为了 `STDIN` 最多等前一段这么久
const STDIN_WAIT: Duration = Duration::from_secs(5);
/// 前台命令等节点等了这么久，提示一下是谁占着节点
const WAIT_HINT: Duration = Duration::from_secs(2);
/// 函数最多嵌套这么多层
const MAX_DEPTH: u32 = 200;

/// 一个 shell 变量。
#[derive(Debug, Clone)]
pub struct Var {
    pub val: String,
    pub exported: bool,
    pub readonly: bool,
}

/// `set -e -u -x -f -C`、`set -o pipefail`。
#[derive(Debug, Clone, Default)]
pub struct Opts {
    pub errexit: bool,
    pub nounset: bool,
    pub xtrace: bool,
    pub noglob: bool,
    pub noclobber: bool,
    pub pipefail: bool,
}

/// shell 的状态：前台作业和会话共用，子 shell 复制一份。
#[derive(Debug, Clone, Default)]
pub struct Globals {
    pub vars: BTreeMap<String, Var>,
    pub funcs: BTreeMap<String, Arc<Cmd>>,
    pub cwd: String,
    pub opts: Opts,
    /// 信号名（`EXIT` `INT` `TERM` `HUP` …）→ 命令；空串是忽略这个信号
    pub traps: BTreeMap<String, String>,
    /// 会话开始时 Pod 的环境变量（伴随 Pod 本来就有，只把改过的传过去）
    pub base: BTreeMap<String, String>,
    /// 会话的 `$?`
    pub status: i32,
}

impl Globals {
    /// 子 shell 的状态：trap 复位（忽略的信号还是忽略）。
    pub fn sub(&self) -> Globals {
        let mut g = self.clone();
        g.traps.retain(|_, v| v.is_empty());
        g
    }

    pub fn get(&self, k: &str) -> Option<&str> {
        self.vars.get(k).map(|v| v.val.as_str())
    }

    pub fn set(&mut self, k: &str, v: &str) -> Result<(), String> {
        match self.vars.get_mut(k) {
            Some(x) if x.readonly => return Err(format!("{k}: readonly variable")),
            Some(x) => x.val = v.to_string(),
            None => {
                self.vars.insert(
                    k.to_string(),
                    Var {
                        val: v.to_string(),
                        exported: false,
                        readonly: false,
                    },
                );
            }
        }
        if k == "PWD" {
            self.cwd = v.to_string();
        }
        Ok(())
    }

    /// 传给伴随 Pod 的环境变量：export 了、和 Pod 本来的不一样的；Pod 本来有、在这里 unset 了的给空串
    /// （`env@` 读不存在的变量也是空串）。
    pub fn export_env(&self) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = self
            .vars
            .iter()
            .filter(|(k, v)| v.exported && self.base.get(*k) != Some(&v.val))
            .map(|(k, v)| (k.clone(), v.val.clone()))
            .collect();
        for k in self.base.keys() {
            if !self.vars.get(k).is_some_and(|v| v.exported) {
                out.push((k.clone(), String::new()));
            }
        }
        out
    }

    /// `$-`
    pub fn flags(&self, interactive: bool) -> String {
        let o = &self.opts;
        [
            (o.errexit, 'e'),
            (o.noglob, 'f'),
            (interactive, 'i'),
            (o.nounset, 'u'),
            (o.xtrace, 'x'),
            (o.noclobber, 'C'),
        ]
        .iter()
        .filter(|(on, _)| *on)
        .map(|(_, c)| *c)
        .collect()
    }
}

/// 控制流：不是正常结束的情况。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Flow {
    Break(u32),
    Continue(u32),
    Return(i32),
    Exit(i32),
    /// 作业被信号停掉了
    Killed(i32),
    /// 正在等的事被一个设了 trap 的信号打断
    Intr(i32),
    /// 展开出错（`${X:?}`、`set -u` …）：这一行剩下的不跑了
    Abort,
    /// 写到没人读的管道（SIGPIPE）
    Epipe,
}

pub type X = Result<i32, Flow>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JState {
    Running,
    /// 停下了：原因（空的是 Ctrl-Z / `kill -STOP`，`tty input` 是后台作业要读终端）
    Stopped(&'static str),
    Done,
}

/// 作业的状态（终端那边和作业的线程共用）。
pub struct JobSt {
    /// 作业号（放到后台或者被挂起时才分配）
    pub num: u32,
    /// 给用户看的“进程号”（`$!`、`jobs -l`、`kill 1001`）
    pub pid: u32,
    pub text: String,
    pub bg: bool,
    pub state: JState,
    pub status: i32,
    /// 被信号停掉的（`Terminated`、`Killed` …）
    pub term: Option<&'static str>,
    /// 下一个提示符之前要报告
    pub report: bool,
    pub killed: Option<i32>,
    /// 设了 trap、还没处理的信号；gen 每来一个加一（正在等的事看到它变了就停下）
    pub sigs: Vec<i32>,
    pub gen: u64,
    /// 正在跑的伴随 Pod：(编号, 已经让节点挂起了)
    pub pods: Vec<(u64, bool)>,
    /// 在读终端的伴随 Pod
    pub tty_pod: Option<u64>,
    /// 在等终端的一行（`read`、`cat`）
    pub reading: bool,
    /// `read -s`
    pub noecho: bool,
    /// 这个作业在 `fg` 另一个作业
    pub fg_target: Option<u64>,
    /// `exit`：会话结束，退出码
    pub exit: Option<i32>,
    /// 这一行剩下的不跑了（展开出错）
    pub abort: bool,
    /// 在跑 `wait`（Ctrl-Z 对它不起作用）
    pub waiting: bool,
    /// `nohup` / `disown`：会话断开时不停掉
    pub nohup: bool,
    pub disowned: bool,
    /// 作业用的 shell 状态（看 trap 用）
    pub g: Arc<Mutex<Globals>>,
}

pub struct JobCtl {
    pub key: u64,
    pub m: Mutex<JobSt>,
    pub cv: Condvar,
}

impl JobCtl {
    pub fn new(key: u64, pid: u32, text: &str, bg: bool, g: Arc<Mutex<Globals>>) -> Arc<JobCtl> {
        Arc::new(JobCtl {
            key,
            m: Mutex::new(JobSt {
                num: 0,
                pid,
                text: text.into(),
                bg,
                state: JState::Running,
                status: 0,
                term: None,
                report: false,
                killed: None,
                sigs: Vec::new(),
                gen: 0,
                pods: Vec::new(),
                tty_pod: None,
                reading: false,
                noecho: false,
                fg_target: None,
                exit: None,
                abort: false,
                waiting: false,
                nohup: false,
                disowned: false,
                g,
            }),
            cv: Condvar::new(),
        })
    }

    pub fn gen(&self) -> u64 {
        self.m.lock().unwrap().gen
    }

    /// 等待中看一眼：被停掉了、或者来了设了 trap 的信号（gen 变了）就不等了。
    pub fn poll(&self, gen: u64) -> Result<(), Flow> {
        let s = self.m.lock().unwrap();
        if let Some(sig) = s.killed {
            return Err(Flow::Killed(sig));
        }
        if s.gen != gen {
            return Err(Flow::Intr(s.sigs.last().copied().unwrap_or(2)));
        }
        Ok(())
    }

    /// 挂起着就等到接着跑（或者被停掉）。
    pub fn wait_running(&self) -> Result<(), Flow> {
        let mut s = self.m.lock().unwrap();
        loop {
            if let Some(sig) = s.killed {
                return Err(Flow::Killed(sig));
            }
            if !matches!(s.state, JState::Stopped(_)) {
                return Ok(());
            }
            s = self
                .cv
                .wait_timeout(s, Duration::from_millis(50))
                .unwrap()
                .0;
        }
    }

    /// 睡这么久（挂起的时间不算）。
    pub fn sleep(&self, d: Duration) -> Result<(), Flow> {
        let gen = self.gen();
        let mut left = d;
        let mut s = self.m.lock().unwrap();
        loop {
            if let Some(sig) = s.killed {
                return Err(Flow::Killed(sig));
            }
            if s.gen != gen {
                return Err(Flow::Intr(s.sigs.last().copied().unwrap_or(2)));
            }
            if left.is_zero() {
                return Ok(());
            }
            let stopped = matches!(s.state, JState::Stopped(_));
            let step = left.min(Duration::from_millis(20));
            let t = Instant::now();
            s = self.cv.wait_timeout(s, step).unwrap().0;
            if !stopped {
                left = left.saturating_sub(t.elapsed());
            }
        }
    }

    pub fn stopped(&self) -> bool {
        matches!(self.m.lock().unwrap().state, JState::Stopped(_))
    }
}

/// 作业表。
#[derive(Default)]
pub struct Jobs {
    pub map: BTreeMap<u64, Arc<JobCtl>>,
    /// 当前作业（`%+`）在最后，前一个（`%-`）在倒数第二
    pub recent: Vec<u64>,
    pub next_key: u64,
    pub next_pid: u32,
    /// 会话的前台作业
    pub fg: Option<u64>,
    /// 已经从作业表里拿掉的作业的退出码（`fg` / `wait` 要）
    pub reaped: BTreeMap<u64, i32>,
    pub last_bg: Option<u32>,
}

impl Jobs {
    pub fn touch(&mut self, key: u64) {
        self.recent.retain(|k| *k != key);
        self.recent.push(key);
    }

    pub fn next_num(&self) -> u32 {
        self.map
            .values()
            .map(|j| j.m.lock().unwrap().num)
            .max()
            .unwrap_or(0)
            + 1
    }

    pub fn mark(&self, key: u64) -> char {
        let n = self.recent.len();
        if n > 0 && self.recent[n - 1] == key {
            '+'
        } else if n > 1 && self.recent[n - 2] == key {
            '-'
        } else {
            ' '
        }
    }

    /// 从作业表里拿掉一个作业。
    pub fn reap(&mut self, key: u64) {
        if let Some(j) = self.map.remove(&key) {
            self.reaped.insert(key, j.m.lock().unwrap().status);
        }
        self.recent.retain(|k| *k != key);
        if self.reaped.len() > 1000 {
            self.reaped.clear();
        }
    }

    /// `[1]+  Done                    sleep 3`（和 bash 的格式一样）。
    pub fn line(&self, key: u64, long: bool) -> String {
        let Some(j) = self.map.get(&key) else {
            return String::new();
        };
        let s = j.m.lock().unwrap();
        let amp = if s.state == JState::Running { " &" } else { "" };
        let mark = self.mark(key);
        let state = match s.state {
            JState::Running => "Running".into(),
            JState::Stopped("") => "Stopped".into(),
            JState::Stopped(r) => format!("Stopped ({r})"),
            JState::Done => match s.term {
                Some(t) => t.into(),
                None if s.status == 0 => "Done".into(),
                None => format!("Exit {}", s.status),
            },
        };
        if long {
            format!("[{}]{mark} {} {:<24}{}{amp}", s.num, s.pid, state, s.text)
        } else {
            format!("[{}]{mark}  {:<24}{}{amp}", s.num, state, s.text)
        }
    }

    /// 作业号的写法：`%1`、`1`、`%%`、`%+`、`%-`、`%命令开头`、“进程号”。
    pub fn find(&self, spec: Option<&str>) -> Result<u64, String> {
        let cur = |i: usize| -> Result<u64, String> {
            let n = self.recent.len();
            if n > i {
                Ok(self.recent[n - 1 - i])
            } else {
                Err("no current job".into())
            }
        };
        let s = match spec {
            None | Some("%") | Some("%%") | Some("%+") => return cur(0),
            Some("%-") => return cur(1),
            Some(s) if !s.starts_with('%') => {
                let p: u32 = s
                    .parse()
                    .map_err(|_| format!("{s}: arguments must be process or job IDs"))?;
                return self
                    .map
                    .iter()
                    .find(|(_, j)| j.m.lock().unwrap().pid == p)
                    .map(|(k, _)| *k)
                    .ok_or_else(|| format!("({s}) - no such process"));
            }
            Some(s) => &s[1..],
        };
        if let Ok(n) = s.parse::<u32>() {
            return self
                .map
                .iter()
                .find(|(_, j)| n > 0 && j.m.lock().unwrap().num == n)
                .map(|(k, _)| *k)
                .ok_or_else(|| format!("%{n}: no such job"));
        }
        let hits: Vec<u64> = self
            .map
            .iter()
            .filter(|(_, j)| {
                let j = j.m.lock().unwrap();
                j.num > 0 && j.text.starts_with(s)
            })
            .map(|(k, _)| *k)
            .collect();
        match hits.as_slice() {
            [k] => Ok(*k),
            [] => Err(format!("%{s}: no such job")),
            _ => Err(format!("%{s}: ambiguous job spec")),
        }
    }
}

/// 作业的线程告诉终端那边的事。
pub enum Event {
    /// 输出：作业、是不是标准错误、文本、（前台程序的）终端原始模式
    Out {
        job: u64,
        err: bool,
        text: String,
        raw: Option<bool>,
    },
    /// 前台程序没读走的输入：给 shell 当下一条命令
    Ahead(String),
    /// 作业的状态变了
    Changed,
}

/// 一个会话里所有作业共用的东西。
pub struct Ctx {
    pub st: Shared,
    pub ns: String,
    pub pod: String,
    /// 客户端是终端（`-t`）
    pub tty: bool,
    ev: Mutex<Option<SyncSender<Event>>>,
    pub jobs: Mutex<Jobs>,
    /// 终端（或者 stdin 的管道）来的、还没人读的行：读终端的命令（`read`、`cat`、读 `stdin@` 的
    /// AgentScript）从这里读，shell 空下来时从这里取下一条命令。(行（带换行），提前敲的)；None 是 Ctrl-D
    term: Mutex<VecDeque<(Option<String>, bool)>>,
    term_cv: Condvar,
    /// stdin 的管道读完了（之后读终端的命令读到结束）
    pub eof: std::sync::atomic::AtomicBool,
    pub size: Mutex<(u16, u16)>,
    pub history: Mutex<Vec<String>>,
    /// 有作业时第一次 exit 只是警告
    pub exit_warned: std::sync::atomic::AtomicBool,
    pub started: Instant,
}

/// 控制面上的文件操作的结果。
pub enum Fs {
    Done(String),
    /// 卷在节点的本地磁盘上
    Node,
}

/// 相对 cwd 的路径 → 绝对路径（处理 `.` 和 `..`）。
pub fn resolve(cwd: &str, p: &str) -> String {
    let full = if p.starts_with('/') {
        p.to_string()
    } else {
        format!("{cwd}/{p}")
    };
    let mut parts: Vec<&str> = Vec::new();
    for c in full.split('/') {
        match c {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            c => parts.push(c),
        }
    }
    format!("/{}", parts.join("/"))
}

impl Ctx {
    pub fn new(st: &Shared, ns: &str, pod: &str, tty: bool, ev: SyncSender<Event>) -> Arc<Ctx> {
        Arc::new(Ctx {
            st: st.clone(),
            ns: ns.into(),
            pod: pod.into(),
            tty,
            ev: Mutex::new(Some(ev)),
            jobs: Mutex::new(Jobs {
                next_key: 1,
                next_pid: 1000,
                ..Jobs::default()
            }),
            term: Mutex::new(VecDeque::new()),
            term_cv: Condvar::new(),
            eof: Default::default(),
            size: Mutex::new((80, 24)),
            history: Mutex::new(Vec::new()),
            exit_warned: Default::default(),
            started: Instant::now(),
        })
    }

    /// 会话结束：再写的输出扔掉，读终端读到结束。
    pub fn detach(&self) {
        *self.ev.lock().unwrap() = None;
        self.term_cv.notify_all();
    }

    fn attached(&self) -> bool {
        self.ev.lock().unwrap().is_some()
    }

    /// 送一个事件给终端那边（满了就等，等的时候看作业有没有被停掉）。
    pub fn out(&self, job: &JobCtl, err: bool, text: &str, raw: Option<bool>) -> Result<(), Flow> {
        let mut ev = Event::Out {
            job: job.key,
            err,
            text: text.into(),
            raw,
        };
        loop {
            let r = match self.ev.lock().unwrap().as_ref() {
                Some(tx) => tx.try_send(ev),
                None => return Ok(()),
            };
            match r {
                Ok(()) | Err(TrySendError::Disconnected(_)) => return Ok(()),
                Err(TrySendError::Full(e)) => {
                    ev = e;
                    if let Some(sig) = job.m.lock().unwrap().killed {
                        return Err(Flow::Killed(sig));
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        }
    }

    pub fn send(&self, e: Event) {
        if let Some(tx) = self.ev.lock().unwrap().as_ref() {
            let _ = tx.try_send(e);
        }
    }

    /// 叫醒终端那边看作业的状态。
    pub fn notify(&self) {
        self.send(Event::Changed);
    }

    /// 终端那边来了一行（None：Ctrl-D）。
    pub fn push_line(&self, l: Option<String>) {
        self.push_input(l, false);
    }

    /// 同上；ahead：前台在忙的时候提前敲的（当命令跑时在提示符后面再显示一次）。
    pub fn push_input(&self, l: Option<String>, ahead: bool) {
        self.term.lock().unwrap().push_back((l, ahead));
        self.term_cv.notify_all();
    }

    /// 程序没读走的输入放回最前面。
    pub fn unread(&self, text: &str) {
        let mut q = self.term.lock().unwrap();
        for l in text.split_inclusive('\n').rev() {
            q.push_front((Some(l.to_string()), false));
        }
        self.term_cv.notify_all();
    }

    /// 拿走最早的一行（shell 取命令、喂给节点上的程序）。
    pub fn pop_input(&self) -> Option<(Option<String>, bool)> {
        self.term.lock().unwrap().pop_front()
    }

    pub fn has_line(&self) -> bool {
        !self.term.lock().unwrap().is_empty()
    }

    pub fn input_eof(&self) -> bool {
        self.eof.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// 读终端的一行（`read`、`cat`）：前台时等终端那边交过来；后台作业要读终端时停下（`Stopped (tty input)`）。
    pub fn term_line(&self, job: &JobCtl) -> Result<Option<Vec<u8>>, Flow> {
        let gen = job.gen();
        let set = |on: bool| {
            job.m.lock().unwrap().reading = on;
        };
        set(true);
        self.notify();
        let r = (|| loop {
            if self.tty {
                let mut s = job.m.lock().unwrap();
                if s.bg && s.state == JState::Running {
                    s.state = JState::Stopped("tty input");
                    s.report = true;
                    drop(s);
                    self.notify();
                }
            }
            job.wait_running()?;
            {
                let bg = job.m.lock().unwrap().bg;
                let mut q = self.term.lock().unwrap();
                if !(bg && self.tty) {
                    if let Some((l, _)) = q.pop_front() {
                        return Ok(l.map(String::into_bytes));
                    }
                    if self.input_eof() {
                        return Ok(None);
                    }
                }
                if !self.attached() {
                    return Ok(None);
                }
                let _ = self
                    .term_cv
                    .wait_timeout(q, Duration::from_millis(20))
                    .unwrap();
            }
            job.poll(gen)?;
        })();
        set(false);
        r
    }

    /// 控制面上读写 Pod 的卷。`/dev/null` 读是空的，写进去就扔掉。
    pub fn fs(&self, op: &str, path: &str, data: &str) -> Result<Fs, String> {
        if path == "/dev/null" {
            return Ok(Fs::Done(String::new()));
        }
        let mut s = self.st.lock().unwrap();
        let id = s.find_pod(&self.ns, &self.pod).ok_or("pod is gone")?;
        match crate::storage::file_op(&mut s, id, op, path, data) {
            Ok(t) => Ok(Fs::Done(t)),
            Err(e) if e.ends_with(crate::storage::ON_NODE) => Ok(Fs::Node),
            Err(e) => Err(e),
        }
    }

    /// 在节点上跑一小段 AgentScript（读写节点本地磁盘上的卷），等它跑完，返回输出。
    pub fn aux(&self, src: &str) -> Result<String, String> {
        let id = crate::exec::start_env(&self.st, &self.ns, &self.pod, src, None, false, &[])?;
        let t = Instant::now();
        loop {
            let r = crate::stdio::read_out(&self.st.lock().unwrap(), id, 0);
            match r {
                None => return Err("pod is gone".into()),
                Some((out, true, ok, why)) => {
                    self.st.lock().unwrap().delete_pod(id);
                    return if ok { Ok(out) } else { Err(why) };
                }
                Some(_) if t.elapsed() > Duration::from_secs(60) => {
                    self.st.lock().unwrap().delete_pod(id);
                    return Err("timed out on the node".into());
                }
                Some(_) => std::thread::sleep(Duration::from_millis(10)),
            }
        }
    }

    pub fn read_file(&self, path: &str) -> Result<String, String> {
        match self.fs("read", path, "")? {
            Fs::Done(t) => Ok(t),
            Fs::Node => self.aux(&format!("{} file@ emit", aslit(path))),
        }
    }

    pub fn write_file(&self, path: &str, data: &str) -> Result<(), String> {
        match self.fs("write", path, data)? {
            Fs::Done(_) => Ok(()),
            Fs::Node => self
                .aux(&format!("{} {} file!", aslit(path), aslit(data)))
                .map(|_| ()),
        }
    }

    pub fn delete_file(&self, path: &str) -> Result<(), String> {
        match self.fs("delete", path, "")? {
            Fs::Done(_) => Ok(()),
            Fs::Node => self.aux(&format!("{} file-", aslit(path))).map(|_| ()),
        }
    }

    /// 卷的挂载点。
    pub fn mounts(&self) -> Vec<String> {
        let s = self.st.lock().unwrap();
        s.find_pod(&self.ns, &self.pod)
            .and_then(|id| s.tasks.get(&id))
            .map(|t| t.spec.mounts.iter().map(|m| m.path.clone()).collect())
            .unwrap_or_default()
    }

    /// 列一个目录：(名字, 是目录)。没挂卷的目录列出下面的挂载点；不存在是 None。
    pub fn list_dir(&self, dir: &str) -> Result<Vec<(String, bool)>, String> {
        let mounts = self.mounts();
        if !mounts
            .iter()
            .any(|m| dir == *m || dir.starts_with(&format!("{m}/")))
        {
            let pre = if dir == "/" {
                "/".to_string()
            } else {
                format!("{dir}/")
            };
            let mut below: Vec<String> = mounts
                .iter()
                .filter_map(|m| m.strip_prefix(&pre))
                .map(|r| r.split('/').next().unwrap_or(r).to_string())
                .collect();
            below.sort();
            below.dedup();
            if below.is_empty() {
                return Err(format!("{dir}: no volume is mounted here"));
            }
            return Ok(below.into_iter().map(|n| (n, true)).collect());
        }
        let text = match self.fs("list", dir, "")? {
            Fs::Done(t) => t,
            Fs::Node => self.aux(&format!("{} files emit", aslit(dir)))?,
        };
        let mut v: Vec<(String, bool)> = text
            .lines()
            .filter(|l| !l.is_empty())
            .map(|l| match l.strip_suffix('/') {
                Some(d) => (d.to_string(), true),
                None => (l.to_string(), false),
            })
            .collect();
        v.sort();
        v.dedup();
        Ok(v)
    }

    /// 文件信息：(是不是目录, 大小)；不存在是 None。
    pub fn stat(&self, p: &str) -> Option<(bool, usize)> {
        if p == "/" {
            return Some((true, 0));
        }
        if let Ok(Fs::Done(t)) = self.fs("read", p, "") {
            return Some((false, t.len()));
        }
        if self
            .mounts()
            .iter()
            .any(|m| m == p || m.starts_with(&format!("{p}/")))
        {
            return Some((true, 0));
        }
        match self.fs("list", p, "") {
            Ok(Fs::Done(t)) if !t.is_empty() => Some((true, 0)),
            _ => None,
        }
    }

    pub fn term_size(&self) -> (u16, u16) {
        *self.size.lock().unwrap()
    }
}

/// 信号：(名字, 编号)。
pub const SIGNALS: &[(&str, i32)] = &[
    ("HUP", 1),
    ("INT", 2),
    ("QUIT", 3),
    ("KILL", 9),
    ("USR1", 10),
    ("USR2", 12),
    ("PIPE", 13),
    ("ALRM", 14),
    ("TERM", 15),
    ("CONT", 18),
    ("STOP", 19),
    ("TSTP", 20),
];

pub fn signal_name(n: i32) -> &'static str {
    match n {
        1 => "Hangup",
        2 => "Interrupt",
        3 => "Quit",
        9 => "Killed",
        13 => "Broken pipe",
        _ => "Terminated",
    }
}

/// `INT`、`SIGINT`、`2`、`int` → (名字, 编号)。`EXIT` / `0` 是 (`EXIT`, 0)。
pub fn parse_signal(s: &str) -> Option<(&'static str, i32)> {
    let u = s.to_ascii_uppercase();
    let u = u.strip_prefix("SIG").unwrap_or(&u);
    if u == "EXIT" || u == "0" {
        return Some(("EXIT", 0));
    }
    SIGNALS
        .iter()
        .find(|(n, k)| *n == u || k.to_string() == u)
        .copied()
}

/// 给一个作业发信号（终端的 Ctrl-C、`kill`）：STOP / CONT 挂起、接着跑；作业设了 trap 的信号交给 trap，
/// 忽略的信号什么也不做；别的停掉作业。
pub fn signal_job(ctx: &Ctx, job: &JobCtl, sig: i32) {
    match sig {
        19 | 20 => stop_job(ctx, job, ""),
        18 => resume_job(ctx, job),
        _ => {
            let name = SIGNALS
                .iter()
                .find(|(_, k)| *k == sig)
                .map(|(n, _)| *n)
                .unwrap_or("TERM");
            let mut s = job.m.lock().unwrap();
            if s.state == JState::Done {
                return;
            }
            let trap = s.g.lock().unwrap().traps.get(name).cloned();
            match trap {
                Some(t) if sig != 9 && t.is_empty() => return,
                Some(_) if sig != 9 => {
                    s.sigs.push(sig);
                    s.gen += 1;
                    drop(s);
                }
                _ => {
                    s.killed = Some(sig);
                    let pods: Vec<u64> = s.pods.iter().map(|(p, _)| *p).collect();
                    drop(s);
                    let mut g = ctx.st.lock().unwrap();
                    for p in pods {
                        g.delete_pod(p);
                    }
                }
            }
            job.cv.notify_all();
            // 挂起着的作业要接着跑才能停下来
            resume_job(ctx, job);
        }
    }
}

/// 挂起一个作业（Ctrl-Z、`kill -STOP`）：节点上在跑的伴随 Pod 也挂起。
pub fn stop_job(ctx: &Ctx, job: &JobCtl, why: &'static str) {
    let mut s = job.m.lock().unwrap();
    if s.state != JState::Running {
        return;
    }
    s.state = JState::Stopped(why);
    let g = ctx.st.lock().unwrap();
    for (id, sent) in s.pods.iter_mut() {
        *sent = crate::stdio::signal(&g, *id, "STOP");
    }
}

/// 让挂起的作业接着跑。
pub fn resume_job(ctx: &Ctx, job: &JobCtl) {
    let mut s = job.m.lock().unwrap();
    if !matches!(s.state, JState::Stopped(_)) {
        return;
    }
    s.state = JState::Running;
    let g = ctx.st.lock().unwrap();
    for (id, sent) in s.pods.iter_mut() {
        if std::mem::take(sent) {
            crate::stdio::signal(&g, *id, "CONT");
        }
    }
    drop(g);
    job.cv.notify_all();
}

/// 一个词展开的中间结果。
enum Piece {
    /// 文本；第二项：加了引号（不切分、不当通配符）
    Text(String, bool),
    /// 没加引号的展开结果：按 IFS 切分
    Split(String),
    /// `"$@"` 的参数之间：分成两个词
    Break,
}

/// 展开中的一个词：字面值、通配模式（引号里的 `*?[]\` 前面加 `\`）。
#[derive(Default)]
struct Fld {
    lit: String,
    pat: String,
    glob: bool,
}

impl Fld {
    fn push(&mut self, s: &str, quoted: bool) {
        self.lit.push_str(s);
        for c in s.chars() {
            if quoted && matches!(c, '*' | '?' | '[' | ']' | '\\') {
                self.pat.push('\\');
            } else if !quoted && matches!(c, '*' | '?' | '[') {
                self.glob = true;
            }
            self.pat.push(c);
        }
    }
}

/// 按 IFS 切：(开头是分隔符, 切出来的词, 结尾是分隔符)。空白的分隔符连着算一个，别的分隔符每个分一次。
fn ifs_split(s: &str, ifs: &str) -> (bool, Vec<String>, bool) {
    let ws = |c: char| ifs.contains(c) && c.is_whitespace();
    let nws = |c: char| ifs.contains(c) && !c.is_whitespace();
    let cs: Vec<char> = s.chars().collect();
    let mut i = 0;
    let mut toks = Vec::new();
    let mut lead = false;
    while i < cs.len() && ws(cs[i]) {
        i += 1;
        lead = true;
    }
    if i < cs.len() && nws(cs[i]) {
        // 开头的非空白分隔符：前面是一个空词
        toks.push(String::new());
        i += 1;
        while i < cs.len() && ws(cs[i]) {
            i += 1;
        }
    }
    let mut trail = false;
    while i < cs.len() {
        let mut t = String::new();
        while i < cs.len() && !ifs.contains(cs[i]) {
            t.push(cs[i]);
            i += 1;
        }
        toks.push(t);
        trail = false;
        // 分隔符：空白* [非空白 空白*]
        let mut sep = false;
        while i < cs.len() && ws(cs[i]) {
            i += 1;
            sep = true;
        }
        if i < cs.len() && nws(cs[i]) {
            i += 1;
            sep = true;
            while i < cs.len() && ws(cs[i]) {
                i += 1;
            }
            // 两个非空白分隔符之间是空词
            if i < cs.len() && nws(cs[i]) {
                toks.push(String::new());
            }
        }
        if sep {
            trail = true;
        }
    }
    (lead, toks, trail)
}

fn has_glob(p: &str) -> bool {
    let mut esc = false;
    for c in p.chars() {
        if esc {
            esc = false;
            continue;
        }
        match c {
            '\\' => esc = true,
            '*' | '?' | '[' => return true,
            _ => {}
        }
    }
    false
}

fn unescape(p: &str) -> String {
    let mut out = String::new();
    let mut esc = false;
    for c in p.chars() {
        if c == '\\' && !esc {
            esc = true;
            continue;
        }
        esc = false;
        out.push(c);
    }
    out
}

/// 一个线程里跑命令的解释器。
pub struct Interp {
    pub ctx: Arc<Ctx>,
    pub job: Arc<JobCtl>,
    pub g: Arc<Mutex<Globals>>,
    pub fds: Fds,
    /// `$1` …
    pub args: Vec<String>,
    /// `$0`
    pub arg0: String,
    /// `$?`
    pub status: i32,
    /// 在第几层子 shell 里（0：会话的 shell 或者脚本的最外层）
    pub sub: u32,
    /// 收到设了 trap 的信号时由它跑 trap（作业最外层的解释器）
    pub owner: bool,
    /// 交互式的会话（不是脚本、不是管道送进来的）
    pub interactive: bool,
    depth: u32,
    loops: u32,
    /// 在条件里（`if` / `while` 的条件、`&&` `||` 前面的、`!`）：`set -e` 不管
    cond: u32,
    /// `source` 的层数（`return` 也能从 source 的文件里返回）
    sourced: u32,
    /// 函数的 local 变量原来的值（函数返回时恢复）
    locals: Vec<Vec<(String, Option<Var>)>>,
    /// 最近一次命令替换的退出码（只有赋值的命令的 `$?`）
    sub_status: Option<i32>,
    /// `getopts` 在一个参数里读到哪个字符
    pub optpos: usize,
    /// 作业结束时把位置参数写回这里（会话的前台作业）
    pub args_out: Option<Arc<Mutex<Vec<String>>>>,
}

impl crate::shexp::Env for Interp {
    fn get(&mut self, name: &str) -> String {
        self.var(name)
    }
    fn is_set(&mut self, name: &str) -> bool {
        match name {
            "?" | "$" | "!" | "#" | "0" | "@" | "*" | "-" => true,
            n if n.chars().all(|c| c.is_ascii_digit()) => {
                n.parse::<usize>().is_ok_and(|k| k <= self.args.len())
            }
            "RANDOM" | "SECONDS" | "PPID" => true,
            n => self.g.lock().unwrap().vars.contains_key(n),
        }
    }
    fn set(&mut self, name: &str, val: &str) -> Result<(), String> {
        self.g.lock().unwrap().set(name, val)
    }
    fn subst(&mut self, src: &str) -> Result<String, String> {
        let l = self.parse(src).map_err(|e| e.to_string())?;
        self.capture(&l)
            .map_err(|_| "command substitution failed".into())
    }
    fn nounset(&self) -> bool {
        self.g.lock().unwrap().opts.nounset
    }
}

impl Interp {
    pub fn new(ctx: &Arc<Ctx>, job: &Arc<JobCtl>, g: Arc<Mutex<Globals>>, fds: Fds) -> Interp {
        Interp {
            ctx: ctx.clone(),
            job: job.clone(),
            g,
            fds,
            args: Vec::new(),
            arg0: "sh".into(),
            status: 0,
            sub: 0,
            owner: true,
            interactive: ctx.tty,
            depth: 0,
            loops: 0,
            cond: 0,
            sourced: 0,
            locals: Vec::new(),
            sub_status: None,
            optpos: 0,
            args_out: None,
        }
    }

    /// 子 shell：复制一份状态（trap 复位），描述符共用。
    pub fn subshell(&self) -> Interp {
        let g = self.g.lock().unwrap().sub();
        Interp {
            ctx: self.ctx.clone(),
            job: self.job.clone(),
            g: Arc::new(Mutex::new(g)),
            fds: self.fds.clone(),
            args: self.args.clone(),
            arg0: self.arg0.clone(),
            status: self.status,
            sub: self.sub + 1,
            owner: false,
            interactive: self.interactive,
            depth: self.depth,
            loops: 0,
            cond: self.cond,
            sourced: 0,
            locals: Vec::new(),
            sub_status: None,
            optpos: 0,
            args_out: None,
        }
    }

    /// 变量或特殊参数的值。
    pub fn var(&self, name: &str) -> String {
        match name {
            "?" => self.status.to_string(),
            "$" => "1".into(),
            "!" => self
                .ctx
                .jobs
                .lock()
                .unwrap()
                .last_bg
                .map(|p| p.to_string())
                .unwrap_or_default(),
            "#" => self.args.len().to_string(),
            "0" => self.arg0.clone(),
            "@" | "*" => self.args.join(" "),
            "-" => self.g.lock().unwrap().flags(self.interactive),
            "RANDOM" => {
                let n = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.subsec_nanos())
                    .unwrap_or(0);
                ((n ^ (n >> 15)) % 32768).to_string()
            }
            "SECONDS" => self.ctx.started.elapsed().as_secs().to_string(),
            "PPID" => "0".into(),
            n if n.chars().all(|c| c.is_ascii_digit()) => n
                .parse::<usize>()
                .ok()
                .and_then(|k| k.checked_sub(1))
                .and_then(|k| self.args.get(k).cloned())
                .unwrap_or_default(),
            n => self.g.lock().unwrap().get(n).unwrap_or("").to_string(),
        }
    }

    pub fn cwd(&self) -> String {
        self.g.lock().unwrap().cwd.clone()
    }

    pub fn path(&self, p: &str) -> String {
        resolve(&self.cwd(), p)
    }

    fn ifs(&self) -> String {
        self.g
            .lock()
            .unwrap()
            .vars
            .get("IFS")
            .map(|v| v.val.clone())
            .unwrap_or_else(|| " \t\n".into())
    }

    /// 解析一段源码：内置命令和已经定义的函数按 shell 命令切。
    pub fn parse(&self, src: &str) -> Result<List, shparse::Error> {
        let funcs: Vec<String> = self.g.lock().unwrap().funcs.keys().cloned().collect();
        shparse::parse(src, &|w| {
            crate::shell_builtin::is_builtin(w) || funcs.iter().any(|f| f == w)
        })
    }

    // ------------------------------------------------------------------ 输出

    /// 写到标准输出。
    pub fn out(&mut self, text: &str) -> Result<(), Flow> {
        self.write_fd(1, text)
    }

    /// 写到标准错误（写不出去就算了）。
    pub fn errw(&mut self, text: &str) {
        let _ = self.write_fd(2, text);
    }

    /// 报错：`sh: …` 写到标准错误。
    pub fn err(&mut self, msg: &str) {
        let m = format!("{}\n", msg.trim_end());
        self.errw(&m);
    }

    pub fn write_fd(&mut self, n: u32, text: &str) -> Result<(), Flow> {
        let Some(fd) = self.fds.get(n).cloned() else {
            return if n == 2 { Ok(()) } else { Err(Flow::Epipe) };
        };
        match fd.write(&self.ctx, &self.job, text) {
            Ok(()) => Ok(()),
            Err(WErr::Pipe) => Err(Flow::Epipe),
            Err(WErr::Flow(f)) => Err(f),
        }
    }

    /// 展开出错：报错，这一行剩下的不跑（脚本里是退出）。
    pub fn fail(&mut self, msg: &str) -> Flow {
        self.err(&format!("sh: {msg}"));
        if self.interactive && self.sub == 0 {
            Flow::Abort
        } else {
            Flow::Exit(1)
        }
    }

    // ------------------------------------------------------------------ 执行

    /// 每条命令之前：挂起着就等；被停掉了就不跑；有设了 trap 的信号就先跑 trap。
    pub fn check(&mut self) -> Result<(), Flow> {
        self.job.wait_running()?;
        if !self.owner {
            return Ok(());
        }
        let sigs = std::mem::take(&mut self.job.m.lock().unwrap().sigs);
        for sig in sigs {
            let name = SIGNALS
                .iter()
                .find(|(_, k)| *k == sig)
                .map(|(n, _)| *n)
                .unwrap_or("TERM");
            self.run_trap(name)?;
        }
        Ok(())
    }

    /// 跑一个 trap 的命令（`$?` 不变）。
    pub fn run_trap(&mut self, name: &str) -> Result<(), Flow> {
        let Some(action) = self.g.lock().unwrap().traps.get(name).cloned() else {
            return Ok(());
        };
        if action.is_empty() {
            return Ok(());
        }
        let l = match self.parse(&action) {
            Ok(l) => l,
            Err(e) => {
                self.err(&format!("sh: trap: {e}"));
                return Ok(());
            }
        };
        let saved = self.status;
        let r = self.run_list(&l);
        self.status = saved;
        match r {
            Err(Flow::Exit(c)) => Err(Flow::Exit(c)),
            Err(Flow::Killed(s)) => Err(Flow::Killed(s)),
            _ => Ok(()),
        }
    }

    pub fn run_list(&mut self, l: &List) -> X {
        for ao in l {
            if ao.bg {
                self.spawn_bg(ao);
                self.status = 0;
                continue;
            }
            self.status = self.run_andor(ao)?;
        }
        Ok(self.status)
    }

    /// `cmd &`：一个新的后台作业（子 shell）。
    pub fn spawn_bg(&mut self, ao: &AndOr) {
        let mut ao = ao.clone();
        ao.bg = false;
        let g = Arc::new(Mutex::new(self.g.lock().unwrap().sub()));
        let (key, num, pid, job) = {
            let mut jobs = self.ctx.jobs.lock().unwrap();
            let key = jobs.next_key;
            jobs.next_key += 1;
            jobs.next_pid += 1;
            let pid = jobs.next_pid;
            let job = JobCtl::new(key, pid, &ao.text, true, g.clone());
            let num = jobs.next_num();
            job.m.lock().unwrap().num = num;
            jobs.map.insert(key, job.clone());
            jobs.touch(key);
            jobs.last_bg = Some(pid);
            (key, num, pid, job)
        };
        let _ = key;
        if self.ctx.tty && self.interactive {
            self.errw(&format!("[{num}] {pid}\n"));
        }
        let mut it = Interp::new(&self.ctx, &job, g, self.fds.clone());
        it.args = self.args.clone();
        it.arg0 = self.arg0.clone();
        it.interactive = false;
        it.sub = self.sub + 1;
        it.status = self.status;
        // 后台作业不读终端以外的标准输入时，和 sh 一样标准输入是 /dev/null（交互式时还是终端）
        if !self.ctx.tty && matches!(it.fds.get(0), Some(Fd::TermIn)) {
            it.fds.set(0, Fd::Null);
        }
        std::thread::spawn(move || {
            let mut it = it;
            it.run_job(&[ao], true)
        });
    }

    /// 作业的线程：跑完，记下退出码，告诉终端那边。own：作业有自己的状态（结束时跑它的 EXIT trap）。
    pub fn run_job(&mut self, l: &[AndOr], own: bool) {
        let mut r = self.check().and_then(|_| self.run_list(&l.to_vec()));
        // 最后一条命令被设了 trap 的信号打断：作业结束之前跑 trap
        if r.is_ok() && self.owner && !self.job.m.lock().unwrap().sigs.is_empty() {
            let status = self.status;
            if let Err(f) = self.check() {
                r = Err(f);
            }
            self.status = status;
        }
        if own {
            if let Err(Flow::Exit(c)) = r {
                self.status = c;
                r = Ok(c);
            }
            let saved = self.status;
            if let Err(f) = self.run_trap("EXIT") {
                r = Err(f);
            }
            self.status = saved;
        }
        // 会话的位置参数（`set -- a b`）留给下一行
        if let Some(a) = &self.args_out {
            *a.lock().unwrap() = self.args.clone();
        }
        let mut s = self.job.m.lock().unwrap();
        match r {
            Ok(c) => s.status = c,
            Err(Flow::Exit(c)) => {
                s.status = c;
                s.exit = Some(c);
            }
            Err(Flow::Killed(sig)) => {
                s.status = 128 + sig;
                s.term = Some(signal_name(sig));
            }
            Err(Flow::Intr(sig)) => s.status = 128 + sig,
            Err(Flow::Abort) => {
                s.status = 1;
                s.abort = true;
            }
            Err(Flow::Epipe) => s.status = 141,
            Err(Flow::Return(c)) => s.status = c,
            Err(Flow::Break(_)) | Err(Flow::Continue(_)) => s.status = 0,
        }
        s.state = JState::Done;
        drop(s);
        self.job.cv.notify_all();
        // 描述符（文件）在通知之前关掉：写的文件先落盘
        self.fds = Fds(BTreeMap::new());
        self.ctx.notify();
    }

    fn run_andor(&mut self, ao: &AndOr) -> X {
        let n = ao.rest.len();
        // 与或链里最后一条之前的都在条件里
        let mut last_ran;
        let mut status = {
            if n > 0 {
                self.cond += 1;
            }
            let r = self.run_pipeline(&ao.first);
            if n > 0 {
                self.cond -= 1;
            }
            last_ran = n == 0;
            r?
        };
        self.status = status;
        for (k, (conn, pl)) in ao.rest.iter().enumerate() {
            let go = match conn {
                Conn::And => status == 0,
                Conn::Or => status != 0,
            };
            if !go {
                last_ran = false;
                continue;
            }
            let last = k + 1 == n;
            if !last {
                self.cond += 1;
            }
            let r = self.run_pipeline(pl);
            if !last {
                self.cond -= 1;
            }
            status = r?;
            self.status = status;
            last_ran = last;
        }
        let negated = if last_ran {
            ao.rest.last().map_or(ao.first.negate, |(_, p)| p.negate)
        } else {
            true
        };
        if status != 0 && last_ran && !negated {
            self.errexit(status)?;
        }
        Ok(status)
    }

    /// `set -e`：不在条件里的命令失败了就退出。
    fn errexit(&mut self, status: i32) -> Result<(), Flow> {
        if self.cond == 0 && self.g.lock().unwrap().opts.errexit {
            return Err(Flow::Exit(status));
        }
        Ok(())
    }

    fn run_pipeline(&mut self, p: &Pipeline) -> X {
        if p.negate {
            self.cond += 1;
        }
        let r = if p.cmds.len() == 1 {
            self.run_cmd(&p.cmds[0])
        } else {
            self.run_stages(&p.cmds)
        };
        if p.negate {
            self.cond -= 1;
        }
        let s = r?;
        Ok(if p.negate { i32::from(s == 0) } else { s })
    }

    /// 多段的管道：每段一个线程（子 shell），同时跑，用管道连起来。
    fn run_stages(&mut self, cmds: &[Cmd]) -> X {
        let mut handles = Vec::new();
        let mut input: Option<Fd> = None;
        for (k, c) in cmds.iter().enumerate() {
            let mut it = self.subshell();
            if let Some(i) = input.take() {
                it.fds.set(0, i);
            }
            if k + 1 < cmds.len() {
                let (r, w) = pipe();
                it.fds.set(1, Fd::PipeW(w));
                input = Some(Fd::PipeR(r));
            }
            let c = c.clone();
            handles.push(std::thread::spawn(move || {
                let r = it.run_cmd(&c);
                // 描述符在线程结束前关掉（管道的写端关了，后一段才读到结束）
                drop(it);
                r
            }));
        }
        drop(input);
        let mut statuses = Vec::new();
        for h in handles {
            let r = h.join().unwrap_or(Err(Flow::Killed(9)));
            statuses.push(match r {
                Ok(s) => s,
                Err(Flow::Exit(c)) | Err(Flow::Return(c)) => c,
                Err(Flow::Killed(s)) | Err(Flow::Intr(s)) => 128 + s,
                Err(Flow::Epipe) => 141,
                Err(Flow::Abort) => 1,
                Err(_) => 0,
            });
        }
        let killed = self.job.m.lock().unwrap().killed;
        if let Some(sig) = killed {
            return Err(Flow::Killed(sig));
        }
        if self.g.lock().unwrap().opts.pipefail {
            return Ok(statuses
                .iter()
                .rev()
                .find(|s| **s != 0)
                .copied()
                .unwrap_or(0));
        }
        Ok(*statuses.last().unwrap_or(&0))
    }

    pub fn run_cmd(&mut self, c: &Cmd) -> X {
        self.check()?;
        let r = match c {
            Cmd::Simple {
                assigns,
                words,
                redirs,
            } => self.run_simple(assigns, words, redirs),
            Cmd::Script {
                assigns,
                src,
                redirs,
            } => self.run_script(assigns, src, redirs),
            Cmd::Compound(body, redirs) => self.with_redirs(redirs, |it| it.run_compound(body)),
            Cmd::Func(name, body) => {
                self.g
                    .lock()
                    .unwrap()
                    .funcs
                    .insert(name.clone(), body.clone());
                Ok(0)
            }
        };
        match r {
            // 被设了 trap 的信号打断：这条命令的退出码是 128+信号，trap 在下一条命令之前跑
            Err(Flow::Intr(s)) if self.owner => Ok(128 + s),
            Err(Flow::Intr(s)) => Err(Flow::Killed(s)),
            Err(Flow::Epipe) => Ok(141),
            r => r,
        }
    }

    /// 带着重定向跑：描述符表先改、跑完恢复，写的文件落盘。
    fn with_redirs(&mut self, redirs: &[Redir], f: impl FnOnce(&mut Interp) -> X) -> X {
        if redirs.is_empty() {
            return f(self);
        }
        let saved = self.fds.clone();
        let files = match self.apply_redirs(redirs) {
            Ok(files) => files,
            Err(e) => {
                self.fds = saved;
                if matches!(e, Flow::Abort | Flow::Exit(_)) {
                    return Err(e);
                }
                return Ok(1);
            }
        };
        let r = f(self);
        self.fds = saved;
        self.close_files(files);
        r
    }

    fn close_files(&mut self, files: Vec<Arc<FileOut>>) {
        for f in files {
            if let Err(e) = f.flush() {
                self.err(&format!("sh: {e}"));
            }
        }
    }

    /// 打开重定向，改描述符表。返回打开的文件（结束时落盘）。出错时已经报了错。
    pub fn apply_redirs(&mut self, redirs: &[Redir]) -> Result<Vec<Arc<FileOut>>, Flow> {
        let mut files = Vec::new();
        for r in redirs {
            let default_fd = match r.op {
                ROp::In | ROp::RdWr | ROp::DupIn | ROp::Here { .. } | ROp::HereStr => 0,
                _ => 1,
            };
            let n = r.fd.unwrap_or(default_fd);
            let target = if let Some(h) = &r.here {
                let w = h.get().cloned().unwrap_or_default();
                self.word_str(&w)?
            } else {
                self.word_str(&r.target)?
            };
            let mut open_out = |it: &mut Interp, append: bool, clobber: bool| -> Result<Fd, Flow> {
                let p = it.path(&target);
                if p == "/dev/null" {
                    return Ok(Fd::Null);
                }
                if p == "/dev/stdout" {
                    return Ok(it.fds.get(1).cloned().unwrap_or(Fd::Null));
                }
                if p == "/dev/stderr" {
                    return Ok(it.fds.get(2).cloned().unwrap_or(Fd::Null));
                }
                if !append
                    && !clobber
                    && it.g.lock().unwrap().opts.noclobber
                    && it.ctx.stat(&p).is_some()
                {
                    it.err(&format!("sh: {target}: cannot overwrite existing file"));
                    return Err(Flow::Epipe);
                }
                match FileOut::open(&it.ctx, &p, append) {
                    Ok(f) => {
                        files.push(f.clone());
                        Ok(Fd::File(f))
                    }
                    Err(e) => {
                        it.err(&format!("sh: {e}"));
                        Err(Flow::Epipe)
                    }
                }
            };
            let fd = match r.op {
                ROp::Out => open_out(self, false, false)?,
                ROp::Clobber => open_out(self, false, true)?,
                ROp::Append => open_out(self, true, false)?,
                ROp::OutErr | ROp::AppendErr => {
                    let f = open_out(self, r.op == ROp::AppendErr, false)?;
                    self.fds.set(2, f.clone());
                    self.fds.set(1, f);
                    continue;
                }
                ROp::In | ROp::RdWr => {
                    let p = self.path(&target);
                    if p == "/dev/null" {
                        Fd::Null
                    } else if p == "/dev/stdin" {
                        self.fds.get(0).cloned().unwrap_or(Fd::Null)
                    } else {
                        match self.ctx.read_file(&p) {
                            Ok(t) => Fd::Data(DataIn::new(t)),
                            Err(e) if r.op == ROp::RdWr && e.ends_with("no such file") => {
                                Fd::Data(DataIn::new(""))
                            }
                            Err(e) => {
                                self.err(&format!("sh: {e}"));
                                return Err(Flow::Epipe);
                            }
                        }
                    }
                }
                ROp::Here { .. } => Fd::Data(DataIn::new(target)),
                ROp::HereStr => Fd::Data(DataIn::new(format!("{target}\n"))),
                ROp::DupIn | ROp::DupOut => {
                    if target == "-" {
                        self.fds.close(n);
                        continue;
                    }
                    let Ok(m) = target.parse::<u32>() else {
                        // `>&文件` 是 `&>文件`
                        if r.op == ROp::DupOut && r.fd.is_none() {
                            let f = open_out(self, false, false)?;
                            self.fds.set(2, f.clone());
                            self.fds.set(1, f);
                            continue;
                        }
                        self.err(&format!("sh: {target}: ambiguous redirect"));
                        return Err(Flow::Epipe);
                    };
                    match self.fds.get(m).cloned() {
                        Some(f) => f,
                        None => {
                            self.err(&format!("sh: {m}: bad file descriptor"));
                            return Err(Flow::Epipe);
                        }
                    }
                }
            };
            self.fds.set(n, fd);
        }
        Ok(files)
    }

    /// 赋值：`X=1`（`X+=1` 接在后面）。
    fn assign(&mut self, a: &Assign) -> Result<(), Flow> {
        let v = self.word_str(&a.value)?;
        let mut g = self.g.lock().unwrap();
        let v = if a.append {
            format!("{}{v}", g.get(&a.name).unwrap_or(""))
        } else {
            v
        };
        if let Err(e) = g.set(&a.name, &v) {
            drop(g);
            return Err(self.fail(&e));
        }
        Ok(())
    }

    fn xtrace(&mut self, words: &[String]) {
        if !self.g.lock().unwrap().opts.xtrace {
            return;
        }
        let ps4 = self
            .g
            .lock()
            .unwrap()
            .get("PS4")
            .unwrap_or("+ ")
            .to_string();
        let line: Vec<String> = words.iter().map(|w| quote(w)).collect();
        self.errw(&format!("{ps4}{}\n", line.join(" ")));
    }

    fn run_simple(&mut self, assigns: &[Assign], words: &[Word], redirs: &[Redir]) -> X {
        self.sub_status = None;
        // 命令名和参数；export / local / readonly / declare 的 名字=值 参数不切分
        let mut argv: Vec<String> = Vec::new();
        for (k, w) in words.iter().enumerate() {
            let decl = k > 0
                && matches!(
                    argv.first().map(String::as_str),
                    Some("export" | "local" | "readonly" | "declare" | "typeset")
                )
                && matches!(w.first(), Some(Part::Lit(s)) if s.split_once('=').is_some_and(|(n, _)| !n.is_empty() && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')));
            if decl {
                argv.push(self.word_str(w)?);
            } else {
                argv.extend(self.fields(w)?);
            }
        }
        if argv.is_empty() {
            // 只有赋值和重定向：赋值改 shell 的变量，重定向照样打开（`> f` 新建文件）
            for a in assigns {
                self.assign(a)?;
            }
            if !assigns.is_empty() {
                let shown: Vec<String> = assigns
                    .iter()
                    .map(|a| format!("{}={}", a.name, self.var(&a.name)))
                    .collect();
                self.xtrace(&shown);
            }
            let st = self.sub_status.unwrap_or(0);
            return self.with_redirs(redirs, |_| Ok(st));
        }
        self.xtrace(&argv);
        // `exec` 只带重定向：改的是 shell 自己的描述符
        if argv.len() == 1 && argv[0] == "exec" {
            return match self.apply_redirs(redirs) {
                Ok(files) => {
                    // 打开的文件留着，到描述符关掉时落盘
                    drop(files);
                    Ok(0)
                }
                Err(_) => Ok(1),
            };
        }
        // 前置的赋值只对这条命令有效
        let mut saved: Vec<(String, Option<Var>)> = Vec::new();
        for a in assigns {
            let v = self.word_str(&a.value)?;
            let mut g = self.g.lock().unwrap();
            saved.push((a.name.clone(), g.vars.get(&a.name).cloned()));
            let old = g.vars.get(&a.name).cloned();
            g.vars.insert(
                a.name.clone(),
                Var {
                    val: if a.append {
                        format!("{}{v}", old.as_ref().map(|o| o.val.as_str()).unwrap_or(""))
                    } else {
                        v
                    },
                    exported: true,
                    readonly: false,
                },
            );
        }
        let r = self.with_redirs(redirs, |it| it.exec_argv(&argv, true));
        if !saved.is_empty() {
            let mut g = self.g.lock().unwrap();
            for (k, old) in saved.into_iter().rev() {
                match old {
                    Some(v) => {
                        g.vars.insert(k, v);
                    }
                    None => {
                        g.vars.remove(&k);
                    }
                }
            }
        }
        r
    }

    /// 按名字跑一条命令：函数、内置命令（funcs：函数优先）。
    pub fn exec_argv(&mut self, argv: &[String], funcs: bool) -> X {
        let name = argv[0].as_str();
        if funcs {
            let f = self.g.lock().unwrap().funcs.get(name).cloned();
            if let Some(body) = f {
                return self.call(name, &body, &argv[1..]);
            }
        }
        if crate::shell_builtin::is_builtin(name) {
            return crate::shell_builtin::run(self, argv);
        }
        self.err(&format!("sh: {name}: command not found"));
        Ok(127)
    }

    /// 调函数：参数换成函数的，local 变量在返回时恢复。
    pub fn call(&mut self, name: &str, body: &Arc<Cmd>, args: &[String]) -> X {
        if self.depth >= MAX_DEPTH {
            self.err(&format!(
                "sh: {name}: maximum function nesting level exceeded ({MAX_DEPTH})"
            ));
            return Ok(1);
        }
        let saved_args = std::mem::replace(&mut self.args, args.to_vec());
        let saved_loops = std::mem::take(&mut self.loops);
        self.depth += 1;
        self.locals.push(Vec::new());
        let r = self.run_cmd(body);
        let frame = self.locals.pop().unwrap_or_default();
        {
            let mut g = self.g.lock().unwrap();
            for (k, old) in frame.into_iter().rev() {
                match old {
                    Some(v) => {
                        g.vars.insert(k, v);
                    }
                    None => {
                        g.vars.remove(&k);
                    }
                }
            }
        }
        self.depth -= 1;
        self.loops = saved_loops;
        self.args = saved_args;
        match r {
            Err(Flow::Return(s)) => Ok(s),
            r => r,
        }
    }

    /// `local 名字[=值]`：记下原来的值，函数返回时恢复。
    pub fn make_local(&mut self, name: &str, val: Option<String>) -> Result<(), String> {
        let Some(frame) = self.locals.last_mut() else {
            return Err("local: can only be used in a function".into());
        };
        let mut g = self.g.lock().unwrap();
        if !frame.iter().any(|(k, _)| k == name) {
            frame.push((name.to_string(), g.vars.get(name).cloned()));
        }
        let old_export = g.vars.get(name).is_some_and(|v| v.exported);
        g.vars.insert(
            name.to_string(),
            Var {
                val: val.unwrap_or_default(),
                exported: old_export,
                readonly: false,
            },
        );
        Ok(())
    }

    pub fn in_function(&self) -> bool {
        self.depth > 0
    }

    pub fn in_loop(&self) -> u32 {
        self.loops
    }

    pub fn can_return(&self) -> bool {
        self.depth > 0 || self.sourced > 0
    }

    /// `source` / `.`：在当前的 shell 里跑一个文件。
    pub fn source(&mut self, src: &str, args: Option<Vec<String>>) -> X {
        let l = match self.parse(src) {
            Ok(l) => l,
            Err(e) => {
                self.err(&format!("sh: {e}"));
                return Ok(2);
            }
        };
        let saved = args.map(|a| std::mem::replace(&mut self.args, a));
        self.sourced += 1;
        let r = self.run_list(&l);
        self.sourced -= 1;
        if let Some(a) = saved {
            self.args = a;
        }
        match r {
            Err(Flow::Return(s)) => Ok(s),
            r => r,
        }
    }

    fn run_compound(&mut self, c: &Compound) -> X {
        match c {
            Compound::Group(l) => self.run_list(l),
            Compound::Sub(l) => {
                let mut it = self.subshell();
                let r = it.run_list(l);
                let r = it.finish_sub(r);
                self.fds_after(it);
                r
            }
            Compound::If(arms, els) => {
                for (cond, body) in arms {
                    self.cond += 1;
                    let r = self.run_list(cond);
                    self.cond -= 1;
                    if r? == 0 {
                        return self.run_list(body);
                    }
                }
                match els {
                    Some(l) => self.run_list(l),
                    None => Ok(0),
                }
            }
            Compound::Loop { cond, body, until } => {
                let mut status = 0;
                self.loops += 1;
                let r = (|| loop {
                    self.cond += 1;
                    let r = self.run_list(cond);
                    self.cond -= 1;
                    let c = r?;
                    if (c == 0) == *until {
                        return Ok(status);
                    }
                    match self.run_list(body) {
                        Ok(s) => status = s,
                        Err(Flow::Break(n)) if n > 1 => return Err(Flow::Break(n - 1)),
                        Err(Flow::Break(_)) => return Ok(0),
                        Err(Flow::Continue(n)) if n > 1 => return Err(Flow::Continue(n - 1)),
                        Err(Flow::Continue(_)) => {}
                        Err(f) => return Err(f),
                    }
                })();
                self.loops -= 1;
                r
            }
            Compound::For(name, words, body) => {
                let items = match words {
                    Some(ws) => {
                        let mut v = Vec::new();
                        for w in ws {
                            v.extend(self.fields(w)?);
                        }
                        v
                    }
                    None => self.args.clone(),
                };
                let mut status = 0;
                self.loops += 1;
                let r = (|| {
                    for it in items {
                        if let Err(e) = self.g.lock().unwrap().set(name, &it) {
                            return Err(Flow::Exit(1)).or_else(|f| {
                                let _ = e;
                                Err(f)
                            });
                        }
                        match self.run_list(body) {
                            Ok(s) => status = s,
                            Err(Flow::Break(n)) if n > 1 => return Err(Flow::Break(n - 1)),
                            Err(Flow::Break(_)) => return Ok(status),
                            Err(Flow::Continue(n)) if n > 1 => return Err(Flow::Continue(n - 1)),
                            Err(Flow::Continue(_)) => {}
                            Err(f) => return Err(f),
                        }
                    }
                    Ok(status)
                })();
                self.loops -= 1;
                r
            }
            Compound::ForArith([init, cond, step], body) => {
                self.arith(init)?;
                let mut status = 0;
                self.loops += 1;
                let r = (|| loop {
                    self.check()?;
                    if !cond.is_empty() && self.arith(cond)? == 0 {
                        return Ok(status);
                    }
                    match self.run_list(body) {
                        Ok(s) => status = s,
                        Err(Flow::Break(n)) if n > 1 => return Err(Flow::Break(n - 1)),
                        Err(Flow::Break(_)) => return Ok(status),
                        Err(Flow::Continue(n)) if n > 1 => return Err(Flow::Continue(n - 1)),
                        Err(Flow::Continue(_)) => {}
                        Err(f) => return Err(f),
                    }
                    self.arith(step)?;
                })();
                self.loops -= 1;
                r
            }
            Compound::Case(word, arms) => {
                let v = self.word_str(word)?;
                let mut status = 0;
                let mut falling = false;
                for arm in arms {
                    let mut hit = falling;
                    if !hit {
                        for p in &arm.pats {
                            let pat = self.pattern(p)?;
                            if crate::shexp::glob_match(&pat, &v) {
                                hit = true;
                                break;
                            }
                        }
                    }
                    if hit {
                        status = self.run_list(&arm.body)?;
                        if !arm.fall {
                            return Ok(status);
                        }
                        falling = true;
                    }
                }
                Ok(status)
            }
            Compound::Arith(e) => Ok(i32::from(self.arith(e)? == 0)),
            Compound::Cond(toks) => {
                let mut i = 0;
                let v = self.cond_or(toks, &mut i)?;
                if i != toks.len() {
                    return Err(self.fail("[[: syntax error in conditional expression"));
                }
                Ok(i32::from(!v))
            }
        }
    }

    /// 子 shell 跑完：exit 只退出子 shell，跑它自己的 EXIT trap。
    fn finish_sub(&mut self, r: X) -> X {
        let r = match r {
            Err(Flow::Exit(c)) => Ok(c),
            Err(Flow::Abort) => Ok(1),
            Err(Flow::Return(c)) => Ok(c),
            Err(Flow::Break(_)) | Err(Flow::Continue(_)) => Ok(self.status),
            r => r,
        };
        if let Ok(c) = r {
            self.status = c;
        }
        match self.run_trap("EXIT") {
            Err(Flow::Exit(c)) => Ok(c),
            Err(f @ Flow::Killed(_)) => Err(f),
            _ => r,
        }
    }

    /// 子 shell 结束后：它打开的描述符跟着它关掉。
    fn fds_after(&mut self, it: Interp) {
        drop(it);
    }

    /// `$(( ))` / `(( ))`：出错时报错。
    pub fn arith(&mut self, e: &str) -> Result<i64, Flow> {
        match crate::shexp::arith(e, self) {
            Ok(v) => Ok(v),
            Err(m) => Err(self.fail(&m)),
        }
    }

    // ------------------------------------------------------------------ [[ ]]

    fn cond_or(&mut self, t: &[CTok], i: &mut usize) -> Result<bool, Flow> {
        let mut v = self.cond_and(t, i)?;
        while matches!(t.get(*i), Some(CTok::Op(o)) if o == "||") {
            *i += 1;
            let w = self.cond_and(t, i)?;
            v = v || w;
        }
        Ok(v)
    }

    fn cond_and(&mut self, t: &[CTok], i: &mut usize) -> Result<bool, Flow> {
        let mut v = self.cond_not(t, i)?;
        while matches!(t.get(*i), Some(CTok::Op(o)) if o == "&&") {
            *i += 1;
            // 短路：左边是假时右边不展开
            if !v {
                let save = self.g.lock().unwrap().opts.nounset;
                let _ = save;
                self.cond_not(t, i)?;
                continue;
            }
            v = self.cond_not(t, i)?;
        }
        Ok(v)
    }

    fn cond_not(&mut self, t: &[CTok], i: &mut usize) -> Result<bool, Flow> {
        if matches!(t.get(*i), Some(CTok::Op(o)) if o == "!") {
            *i += 1;
            return Ok(!self.cond_not(t, i)?);
        }
        self.cond_prim(t, i)
    }

    fn cond_prim(&mut self, t: &[CTok], i: &mut usize) -> Result<bool, Flow> {
        let bad = |it: &mut Interp| it.fail("[[: syntax error in conditional expression");
        match t.get(*i) {
            Some(CTok::Op(o)) if o == "(" => {
                *i += 1;
                let v = self.cond_or(t, i)?;
                if !matches!(t.get(*i), Some(CTok::Op(o)) if o == ")") {
                    return Err(bad(self));
                }
                *i += 1;
                Ok(v)
            }
            Some(CTok::W(w)) => {
                let lit = |w: &Word| -> Option<String> {
                    match &w[..] {
                        [Part::Lit(s)] => Some(s.clone()),
                        _ => None,
                    }
                };
                // 一元：-z -n -e -f -d …
                if let Some(op) = lit(w).filter(|s| s.len() == 2 && s.starts_with('-')) {
                    if let Some(CTok::W(arg)) = t.get(*i + 1) {
                        let binary_next = matches!(t.get(*i + 2), Some(CTok::W(x)) if lit(x).is_some_and(|s| is_cond_binop(&s)))
                            || matches!(t.get(*i + 2), Some(CTok::Op(o)) if o == "<" || o == ">");
                        if !binary_next {
                            let a = self.word_str(arg)?;
                            *i += 2;
                            let p = self.path(&a);
                            let r = match op.as_str() {
                                "-z" => a.is_empty(),
                                "-n" => !a.is_empty(),
                                "-e" | "-a" | "-r" | "-w" | "-x" => self.ctx.stat(&p).is_some(),
                                "-f" => self.ctx.stat(&p).is_some_and(|(d, _)| !d),
                                "-d" => self.ctx.stat(&p).is_some_and(|(d, _)| d),
                                "-s" => self.ctx.stat(&p).is_some_and(|(_, n)| n > 0),
                                "-v" => crate::shexp::Env::is_set(self, &a),
                                "-t" => self.ctx.tty && a == "0" || a == "1",
                                o => {
                                    return Err(
                                        self.fail(&format!("[[: {o}: unary operator expected"))
                                    )
                                }
                            };
                            return Ok(r);
                        }
                    }
                }
                let left = self.word_str(w)?;
                *i += 1;
                let op = match t.get(*i) {
                    Some(CTok::W(x)) => lit(x).filter(|s| is_cond_binop(s)),
                    Some(CTok::Op(o)) if o == "<" || o == ">" => Some(o.clone()),
                    _ => None,
                };
                let Some(op) = op else {
                    return Ok(!left.is_empty());
                };
                *i += 1;
                let Some(CTok::W(rw)) = t.get(*i) else {
                    return Err(bad(self));
                };
                let rw = rw.clone();
                *i += 1;
                let int = |it: &mut Interp, s: &str| -> Result<i64, Flow> { it.arith(s) };
                Ok(match op.as_str() {
                    "==" | "=" => {
                        let p = self.pattern(&rw)?;
                        crate::shexp::glob_match(&p, &left)
                    }
                    "!=" => {
                        let p = self.pattern(&rw)?;
                        !crate::shexp::glob_match(&p, &left)
                    }
                    "=~" => {
                        let re = self.word_str(&rw)?;
                        match crate::regex::Regex::new(&re).and_then(|r| r.is_match(&left)) {
                            Ok(m) => m,
                            Err(e) => {
                                self.err(&format!("sh: [[: {e}"));
                                return Ok(false);
                            }
                        }
                    }
                    "<" => left < self.word_str(&rw)?,
                    ">" => left > self.word_str(&rw)?,
                    o => {
                        let r = self.word_str(&rw)?;
                        let (a, b) = (int(self, &left)?, int(self, &r)?);
                        match o {
                            "-eq" => a == b,
                            "-ne" => a != b,
                            "-lt" => a < b,
                            "-le" => a <= b,
                            "-gt" => a > b,
                            _ => a >= b,
                        }
                    }
                })
            }
            _ => Err(bad(self)),
        }
    }

    // ------------------------------------------------------------------ 展开

    /// 一个词的各段。
    fn pieces(&mut self, w: &Word) -> Result<Vec<Piece>, Flow> {
        let mut out = Vec::new();
        for p in w {
            match p {
                Part::Lit(s) => out.push(Piece::Text(s.clone(), false)),
                Part::Quoted(s) => out.push(Piece::Text(s.clone(), true)),
                Part::Tilde => {
                    let h = self.var("HOME");
                    out.push(Piece::Text(
                        if h.is_empty() { "/root".into() } else { h },
                        true,
                    ));
                }
                Part::Param(e, q) if e == "@" || e == "*" => {
                    let args = self.args.clone();
                    if *q && e == "*" {
                        let sep = self
                            .ifs()
                            .chars()
                            .next()
                            .map(String::from)
                            .unwrap_or_default();
                        out.push(Piece::Text(args.join(&sep), true));
                    } else {
                        for (k, a) in args.iter().enumerate() {
                            if k > 0 {
                                out.push(Piece::Break);
                            }
                            out.push(if *q {
                                Piece::Text(a.clone(), true)
                            } else {
                                Piece::Split(a.clone())
                            });
                        }
                    }
                }
                Part::Param(e, q) => {
                    let v = self.param(e)?;
                    out.push(if *q {
                        Piece::Text(v, true)
                    } else {
                        Piece::Split(v)
                    });
                }
                Part::Sub(l, q) => {
                    let v = self.capture(l)?;
                    out.push(if *q {
                        Piece::Text(v, true)
                    } else {
                        Piece::Split(v)
                    });
                }
            }
        }
        Ok(out)
    }

    /// `$名字` / `${…}` / `$((…))` 的值。
    fn param(&mut self, e: &str) -> Result<String, Flow> {
        let simple = e.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            || matches!(e, "?" | "$" | "!" | "#" | "-");
        if simple {
            let nounset = self.g.lock().unwrap().opts.nounset;
            if nounset
                && !matches!(e, "?" | "$" | "!" | "#" | "-" | "0")
                && !crate::shexp::Env::is_set(self, e)
            {
                return Err(self.fail(&format!("{e}: unbound variable")));
            }
            return Ok(self.var(e));
        }
        match crate::shexp::expand(e, self) {
            Ok(v) => Ok(v),
            Err(m) => Err(self.fail(&m)),
        }
    }

    /// 命令替换：在子 shell 里跑，收集标准输出，去掉末尾的换行。
    pub fn capture(&mut self, l: &List) -> Result<String, Flow> {
        let buf = Arc::new(Mutex::new(String::new()));
        let mut it = self.subshell();
        it.fds.set(1, Fd::Buf(buf.clone()));
        let r = it.run_list(l);
        let r = it.finish_sub(r);
        drop(it);
        let status = match r {
            Ok(s) => s,
            Err(Flow::Killed(s)) => return Err(Flow::Killed(s)),
            Err(_) => 1,
        };
        self.sub_status = Some(status);
        self.status = status;
        let mut s = std::mem::take(&mut *buf.lock().unwrap());
        while s.ends_with('\n') {
            s.pop();
        }
        Ok(s)
    }

    /// 展开成几个词：切分、路径名展开。
    pub fn fields(&mut self, w: &Word) -> Result<Vec<String>, Flow> {
        // "$@" 没有参数时一个词也没有
        let only_at = w.iter().all(|p| {
            matches!(p, Part::Quoted(s) if s.is_empty())
                || matches!(p, Part::Param(e, true) if e == "@")
        }) && w
            .iter()
            .any(|p| matches!(p, Part::Param(e, true) if e == "@"));
        if only_at && self.args.is_empty() {
            return Ok(Vec::new());
        }
        let pieces = self.pieces(w)?;
        let ifs = self.ifs();
        let mut fields: Vec<Fld> = Vec::new();
        let mut cur = Fld::default();
        let mut valid = false;
        for p in pieces {
            match p {
                Piece::Text(s, q) => {
                    cur.push(&s, q);
                    valid = valid || q || !s.is_empty();
                }
                Piece::Break => {
                    if valid {
                        fields.push(std::mem::take(&mut cur));
                    }
                    valid = false;
                }
                Piece::Split(s) => {
                    if ifs.is_empty() {
                        if !s.is_empty() {
                            cur.push(&s, false);
                            valid = true;
                        }
                        continue;
                    }
                    let (lead, toks, trail) = ifs_split(&s, &ifs);
                    if toks.is_empty() {
                        if lead && valid {
                            fields.push(std::mem::take(&mut cur));
                            valid = false;
                        }
                        continue;
                    }
                    if lead && valid {
                        fields.push(std::mem::take(&mut cur));
                    }
                    for (k, t) in toks.iter().enumerate() {
                        if k > 0 {
                            fields.push(std::mem::take(&mut cur));
                        }
                        cur.push(t, false);
                        valid = true;
                    }
                    if trail {
                        fields.push(std::mem::take(&mut cur));
                        valid = false;
                    }
                }
            }
        }
        if valid {
            fields.push(cur);
        }
        let noglob = self.g.lock().unwrap().opts.noglob;
        let mut out = Vec::new();
        for f in fields {
            if f.glob && !noglob {
                let hits = self.glob(&f.pat);
                if !hits.is_empty() {
                    out.extend(hits);
                    continue;
                }
            }
            out.push(f.lit);
        }
        Ok(out)
    }

    /// 展开成一个字符串，不切分、不做路径名展开（赋值、重定向的文件名、case 的词）。
    pub fn word_str(&mut self, w: &Word) -> Result<String, Flow> {
        let mut s = String::new();
        for p in self.pieces(w)? {
            match p {
                Piece::Text(t, _) | Piece::Split(t) => s.push_str(&t),
                Piece::Break => s.push(' '),
            }
        }
        Ok(s)
    }

    /// 展开成模式（case、`[[ == ]]`）：引号里的通配符是字面的。
    pub fn pattern(&mut self, w: &Word) -> Result<String, Flow> {
        let mut f = Fld::default();
        for p in self.pieces(w)? {
            match p {
                Piece::Text(t, q) => f.push(&t, q),
                Piece::Split(t) => f.push(&t, false),
                Piece::Break => f.push(" ", true),
            }
        }
        Ok(f.pat)
    }

    /// 路径名展开：`*` `?` `[…]` 对着 Pod 看到的文件（卷）。没有匹配的时候返回空。
    pub fn glob(&mut self, pat: &str) -> Vec<String> {
        let cwd = self.cwd();
        let abs = pat.starts_with('/');
        let comps: Vec<&str> = pat.split('/').filter(|c| !c.is_empty()).collect();
        let mut cur: Vec<String> = vec![if abs { "/".into() } else { String::new() }];
        let mut globbed = false;
        let mut need_check = false;
        let join = |base: &str, name: &str| -> String {
            if base.is_empty() {
                name.to_string()
            } else if base.ends_with('/') {
                format!("{base}{name}")
            } else {
                format!("{base}/{name}")
            }
        };
        for (k, comp) in comps.iter().enumerate() {
            let last = k + 1 == comps.len();
            let mut next = Vec::new();
            if has_glob(comp) {
                globbed = true;
                need_check = false;
                for base in &cur {
                    let dir = resolve(&cwd, if base.is_empty() { "." } else { base });
                    let Ok(entries) = self.ctx.list_dir(&dir) else {
                        continue;
                    };
                    for (name, is_dir) in entries {
                        if name.starts_with('.')
                            && !comp.starts_with('.')
                            && !comp.starts_with("\\.")
                        {
                            continue;
                        }
                        if !last && !is_dir {
                            continue;
                        }
                        if crate::shexp::glob_match(comp, &name) {
                            next.push(join(base, &name));
                        }
                    }
                }
            } else {
                let lit = unescape(comp);
                for base in &cur {
                    next.push(join(base, &lit));
                }
                need_check = globbed;
            }
            cur = next;
            if cur.is_empty() {
                return Vec::new();
            }
        }
        if !globbed {
            return Vec::new();
        }
        if need_check {
            let ctx = self.ctx.clone();
            cur.retain(|p| ctx.stat(&resolve(&cwd, p)).is_some());
        }
        if pat.ends_with('/') {
            cur = cur.into_iter().map(|p| format!("{p}/")).collect();
        }
        cur.sort();
        cur
    }

    // ------------------------------------------------------------------ AgentScript

    fn run_script(&mut self, assigns: &[Assign], src: &[SPart], redirs: &[Redir]) -> X {
        let mut code = String::new();
        for p in src {
            match p {
                SPart::Code(c) => code.push_str(c),
                SPart::Var(v, in_str) => {
                    let val = if v == "@" || v == "*" {
                        self.args.join(" ")
                    } else {
                        self.param(v)?
                    };
                    push_script(&mut code, &val, *in_str);
                }
                SPart::Sub(l, in_str) => {
                    let val = self.capture(l)?;
                    push_script(&mut code, &val, *in_str);
                }
            }
        }
        let mut env = Vec::new();
        for a in assigns {
            env.push((a.name.clone(), self.word_str(&a.value)?));
        }
        let shown = format!(
            "{}{code}",
            env.iter()
                .map(|(k, v)| format!("{k}={} ", quote(v)))
                .collect::<String>()
        );
        self.xtrace(&[shown]);
        self.with_redirs(redirs, |it| it.run_pod(&code, env))
    }

    /// 起一个伴随 Pod 跑这段 AgentScript，标准输入、输出接到描述符表上。
    pub fn run_pod(&mut self, src: &str, env: Vec<(String, String)>) -> X {
        let ctx = self.ctx.clone();
        let st = ctx.st.clone();
        let input = self.fds.get(0).cloned().unwrap_or(Fd::Null);
        let tty_in = matches!(input, Fd::TermIn) && ctx.tty;
        // 不带 -t 时的标准输入（stdin 的管道）：程序要读时一行一行地喂
        let term_in = matches!(input, Fd::TermIn) && !ctx.tty;
        let mut source = match &input {
            Fd::PipeR(_) | Fd::Data(_) => Some(input.clone()),
            _ => None,
        };
        let out = self.fds.get(1).cloned().unwrap_or(Fd::Null);
        let to_term = matches!(out, Fd::Term);
        let gen = self.job.gen();
        // 管道送进来的输入不长、前一段一会儿就写完时，也放进环境变量 STDIN（和 exec -i 一样）
        let mut pre: Vec<u8> = Vec::new();
        let mut src_eof = false;
        if let Some(s) = &source {
            let t = Instant::now();
            while pre.len() <= MAX_STDIN_ENV && t.elapsed() < STDIN_WAIT {
                match s.try_read(64 * 1024) {
                    Try::Data(d) => pre.extend(d),
                    Try::Eof => {
                        src_eof = true;
                        break;
                    }
                    Try::Empty => {
                        self.job.poll(gen)?;
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
            }
        }
        let stdin_env = (src_eof && pre.len() <= MAX_STDIN_ENV)
            .then(|| String::from_utf8_lossy(&pre).into_owned());
        let interactive = source.is_some() || tty_in || term_in;
        let mut envv = self.g.lock().unwrap().export_env();
        envv.extend(env);
        let id = match crate::exec::start_env(
            &st,
            &ctx.ns,
            &ctx.pod,
            src,
            stdin_env.as_deref(),
            interactive,
            &envv,
        ) {
            Ok(id) => id,
            Err(e) => {
                self.err(&e);
                return Ok(1);
            }
        };
        {
            let mut s = self.job.m.lock().unwrap();
            s.pods.push((id, false));
            if tty_in {
                s.tty_pod = Some(id);
            }
        }
        {
            let mut g = st.lock().unwrap();
            if !pre.is_empty() {
                crate::stdio::push(&mut g, id, &pre);
            }
            if src_eof {
                crate::stdio::close(&mut g, id);
                source = None;
            }
            if tty_in {
                let (c, r) = ctx.term_size();
                crate::stdio::resize(&mut g, id, c, r);
            }
        }
        let mut feed = term_in;
        let r = self.pod_loop(id, &mut source, &mut feed, &out, to_term, tty_in, gen);
        // 收尾：伴随 Pod 删掉，没读的输入还给 shell
        let left = {
            let mut g = st.lock().unwrap();
            let left = crate::stdio::take_input(&mut g, id);
            g.delete_pod(id);
            left
        };
        {
            let mut s = self.job.m.lock().unwrap();
            s.pods.retain(|(p, _)| *p != id);
            if s.tty_pod == Some(id) {
                s.tty_pod = None;
            }
        }
        if term_in && !left.is_empty() {
            ctx.unread(&String::from_utf8_lossy(&left));
        }
        if tty_in && !left.is_empty() && !self.job.m.lock().unwrap().bg {
            ctx.send(Event::Ahead(String::from_utf8_lossy(&left).into_owned()));
        }
        r
    }

    #[allow(clippy::too_many_arguments)]
    fn pod_loop(
        &mut self,
        id: u64,
        source: &mut Option<Fd>,
        feed: &mut bool,
        out: &Fd,
        to_term: bool,
        tty_in: bool,
        gen: u64,
    ) -> X {
        let ctx = self.ctx.clone();
        let st = ctx.st.clone();
        let mut sent = 0usize;
        let mut total_tail: Option<char> = None;
        let since = Instant::now();
        let mut warned = false;
        loop {
            self.job.poll(gen)?;
            // 挂起时还没开始跑的伴随 Pod：跑起来了就挂起它
            {
                let mut s = self.job.m.lock().unwrap();
                if matches!(s.state, JState::Stopped(_)) {
                    for (p, sentstop) in s.pods.iter_mut() {
                        if *p == id && !*sentstop {
                            *sentstop = crate::stdio::signal(&st.lock().unwrap(), id, "STOP");
                        }
                    }
                }
            }
            let (r, raw, waiting, pending) = {
                let g = st.lock().unwrap();
                (
                    crate::stdio::read_out(&g, id, sent),
                    crate::stdio::tty(&g, id).raw,
                    crate::stdio::wants_input(&g, id),
                    g.stdio.get(&id).map(|x| x.input.len()).unwrap_or(0),
                )
            };
            let Some((mut text, done, ok, why)) = r else {
                // 被删了（比如 Pod 被删）
                return Ok(1);
            };
            // 节点把出错的原因接在输出后面（`error: …`）：这一行写到标准错误
            let mut err_line = None;
            if done && !ok && text.ends_with('\n') {
                let start = text[..text.len() - 1].rfind('\n').map_or(0, |k| k + 1);
                let last = &text[start..];
                let generic = why.is_empty() || why == "task error";
                if last.starts_with("error: ") && (generic || last == format!("error: {why}\n")) {
                    let tail = last.to_string();
                    text.truncate(start);
                    sent += tail.len();
                    err_line = Some(tail);
                }
            }
            if !text.is_empty() {
                sent += text.len();
                total_tail = text.chars().last();
                let w = if to_term {
                    ctx.out(&self.job, false, &text, Some(raw))
                        .map_err(WErr::Flow)
                } else {
                    out.write(&ctx, &self.job, &text)
                };
                match w {
                    Ok(()) => {}
                    Err(WErr::Pipe) => return Err(Flow::Epipe),
                    Err(WErr::Flow(f)) => return Err(f),
                }
            }
            if done {
                if to_term {
                    // 程序可能切了原始模式：恢复；输出没以换行结尾时补一个
                    let nl = if total_tail.is_some_and(|c| c != '\n') {
                        "\n"
                    } else {
                        ""
                    };
                    let _ = ctx.out(&self.job, false, nl, Some(false));
                }
                if let Some(e) = err_line {
                    self.errw(&e);
                } else if !ok && why != "task error" && !why.is_empty() {
                    let all = crate::stdio::read_out(&st.lock().unwrap(), id, 0)
                        .map(|(a, ..)| a)
                        .unwrap_or_default();
                    if !all.contains(why.as_str()) {
                        self.err(&why);
                    }
                }
                return Ok(if ok { 0 } else { 1 });
            }
            // 管道 / 文件的输入：节点那边缓冲没满就接着送
            if let Some(s) = source.as_ref() {
                if pending < FEED_AHEAD {
                    match s.try_read(64 * 1024) {
                        Try::Data(d) => crate::stdio::push(&mut st.lock().unwrap(), id, &d),
                        Try::Eof => {
                            crate::stdio::close(&mut st.lock().unwrap(), id);
                            *source = None;
                        }
                        Try::Empty => {}
                    }
                }
            }
            // stdin 的管道：程序在等输入、手上的读完了才给下一行（没读走的还是 shell 的）
            if *feed && waiting && pending == 0 {
                match ctx.pop_input() {
                    Some((Some(l), _)) => {
                        crate::stdio::push(&mut st.lock().unwrap(), id, l.as_bytes())
                    }
                    Some((None, _)) => {
                        crate::stdio::close(&mut st.lock().unwrap(), id);
                        *feed = false;
                    }
                    None if ctx.input_eof() => {
                        crate::stdio::close(&mut st.lock().unwrap(), id);
                        *feed = false;
                    }
                    None => {}
                }
            }
            // 后台作业要读终端：停下
            if tty_in && waiting {
                let mut s = self.job.m.lock().unwrap();
                if s.bg && s.state == JState::Running {
                    s.state = JState::Stopped("tty input");
                    s.report = true;
                    drop(s);
                    ctx.notify();
                }
            }
            if !warned && ctx.tty && since.elapsed() > WAIT_HINT && !self.job.m.lock().unwrap().bg {
                warned = true;
                if let Some(msg) = self.busy_hint(id) {
                    let _ = ctx.out(&self.job, true, &msg, None);
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// 伴随 Pod 等了好久还没跑：节点的任务槽都占满了的话，说是谁占着。
    fn busy_hint(&self, id: u64) -> Option<String> {
        let (b, node) = {
            let s = self.ctx.st.lock().unwrap();
            s.tasks
                .get(&id)
                .filter(|t| t.phase == crate::state::Phase::Pending)
                .and_then(|t| t.spec.node.clone())
                .and_then(|n| {
                    let node = s.nodes.get(&n)?;
                    (node.running.len() >= node.slots.max(1) as usize)
                        .then(|| node.running.first().copied())
                        .flatten()
                        .map(|b| (b, n))
                })?
        };
        let jobs = self.ctx.jobs.lock().unwrap();
        let who = jobs
            .map
            .values()
            .find(|j| j.m.lock().unwrap().pods.iter().any(|(p, _)| *p == b))
            .map(|j| format!("job [{}]", j.m.lock().unwrap().num))
            .unwrap_or_else(|| "another pod".into());
        Some(format!(
            "(waiting: all task slots of node {node} are in use, {who} among them; Ctrl-C gives up)\n"
        ))
    }
}

/// 把值插进 AgentScript 源码：字符串里按字符串转义。
fn push_script(code: &mut String, val: &str, in_str: bool) {
    if in_str {
        let l = aslit(val);
        code.push_str(&l[1..l.len() - 1]);
    } else {
        code.push_str(val);
    }
}

fn is_cond_binop(s: &str) -> bool {
    matches!(
        s,
        "==" | "=" | "!=" | "=~" | "-eq" | "-ne" | "-lt" | "-le" | "-gt" | "-ge"
    )
}

/// `set` / `export` / `set -x` 显示的值：需要时加单引号。
pub fn quote(v: &str) -> String {
    if !v.is_empty()
        && v.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./:@,+=%".contains(c))
    {
        v.to_string()
    } else {
        format!("'{}'", v.replace('\'', "'\\''"))
    }
}
