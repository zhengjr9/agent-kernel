//! Pod 里的交互式 shell：`kubectl exec -it POD -- sh`（`bash`、`ash`、`zsh`、`aksh` 也行）。
//!
//! Agent 的 Pod 里没有 /bin/sh，跑的是 AgentScript，所以这里在控制面上给每个会话做一个 shell：
//! 终端（`pty.rs`）负责按键、行编辑、历史和 Tab 补全，回车后的一行按 `shparse.rs` 的语法拆开：
//!
//! - 列表 `a ; b`、`a && b`、`a || b`、`! a`，`$?` 是上一条的退出码；管道 `a | b | c`；
//!   变量 `X=1`、`$X`、`${X}`、`export`、`unset`、`env`、`set`；重定向 `<`、`>`、`>>`（内置命令上）；
//!   参数展开（`${X:-默认}`、`${#X}`、`${X%%.*}`……）、算术展开 `$((…))`、词首的 `~`（见 `shexp.rs`）。
//! - 内置命令（`help`、`ls`、`cat`、`echo`、`grep`、`wc`、`head`、`tail`、`sort`、`uniq`、`tee`、`rm`、`cd`、
//!   `pwd`、`env`、`export`、`unset`、`set`、`true`、`false`、`sleep`、`test` / `[`、`printf`、`jobs`、`fg`、`bg`、`kill`、`wait`、
//!   `hostname`、`whoami`、`uname`、`history`、`clear`、`exit`）在控制面上直接做。读写文件的那些直接读写
//!   控制面上的卷（emptyDir、PVC、ConfigMap、Secret）；卷在节点本地磁盘上（hostPath、local PV）时翻译成
//!   AgentScript 的文件工具到节点上做。
//! - 其余的命令是一段 AgentScript，在目标 Pod 的节点上起一个伴随 Pod 跑（和 `kubectl exec` 一样：同样的
//!   ServiceAccount、环境变量、能力和卷），export 过的变量加进它的环境变量（`env@` 读得到）。
//!   在前台、标准输入是终端时，输出实时写到终端，终端的输入交给它的 `stdin@` / `key@`，它可以用 `tty!`
//!   切原始模式、用 `tty@` 读终端大小。
//!
//! 管道：管道的各段**依次**执行（节点可能只有一个任务槽，后一段又要读前一段的全部输出）：前一段跑完，它的全部输出
//! 作为后一段的标准输入（AgentScript 用 `stdin@` 一行一行地读、读完是空串；不超过 4 KiB 时也放在环境变量
//! `STDIN` 里，和 `kubectl exec -i` 一样）。不能拿管道接一个不会结束的程序。
//!
//! 作业控制：每条与或链是一个作业。`cmd &` 在后台跑（`[1] 1001`），`jobs`、`fg`、`bg`、`kill %n`、`wait`；
//! Ctrl-Z 挂起前台作业（控制面给节点发 `STOP`，程序停在下一个检查点，`fg` / `bg` 发 `CONT` 接着跑），
//! Ctrl-C 只停前台作业。后台作业的输出按整行插到正在编辑的行上方（`Pty::print_above`），不弄乱这一行；
//! 后台作业读终端时和真的 shell 一样停下来（`Stopped (tty input)`），`fg` 之后才把输入交给它。
//! 后台作业结束时在下一个提示符之前报告（`[1]+  Done …`）。后台的 AgentScript 作业占着节点的一个任务槽，
//! 槽都占满时前台的 AgentScript 命令要等（等得久时提示是谁占着）；内置命令不受影响。
//!
//! 不带 `-t`、stdin 是管道时（`kubectl exec -i POD -- sh < script`），每一行是一条命令，没有提示符、回显和
//! 作业通知；输入读完后等后台作业跑完再退出。
use crate::exec::{chan, finish_code, frame, start_env, Frames, ShortReads};
use crate::pty::{Ev, Pty};
use crate::shparse::{self, aslit, AndOr, Cmd as PCmd, Conn, Pipeline, Redir};
use crate::state::Phase;
use crate::Shared;
use std::collections::{BTreeMap, VecDeque};
use std::io::{Read, Write};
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

const BUILTINS: &[&str] = &[
    "help",
    "exit",
    "logout",
    "clear",
    "history",
    "cd",
    "pwd",
    "ls",
    "cat",
    "echo",
    "rm",
    "env",
    "hostname",
    "whoami",
    "uname",
    "export",
    "unset",
    "set",
    "true",
    "false",
    "sleep",
    "jobs",
    "fg",
    "bg",
    "kill",
    "wait",
    "grep",
    "wc",
    "head",
    "tail",
    "sort",
    "uniq",
    "tee",
    "test",
    "[",
    "printf",
    "\u{0}error",
];

/// 管道送给 AgentScript 的输入最多这么多（`stdio.rs` 的输入缓冲一样大）。
const MAX_PIPE: usize = 1 << 20;
/// 不超过这么多的管道输入也放进环境变量 `STDIN`（AgentScript 的字符串最长 4096 字节）。
const MAX_STDIN_ENV: usize = 4096;
/// 前台命令等节点等了这么久，提示一下是谁占着节点。
const WAIT_HINT: Duration = Duration::from_secs(2);

fn is_builtin(w: &str) -> bool {
    BUILTINS.contains(&w)
}

/// Tab 补全的词：内置命令、AgentScript 的工具和常用的词。
fn words() -> Vec<String> {
    let tools = [
        "node", "clock", "kv!", "kv@", "ask", "notify", "env@", "call", "api", "http", "tcp",
        "udp", "file@", "file!", "file-", "files", "stdin@", "key@", "tty!", "tty@", "time", "ms",
    ];
    let core = [
        "emit", "dup", "drop", "swap", "over", "rot", "cat", "len", "num", "if", "then", "else",
        "times", "loop",
    ];
    BUILTINS
        .iter()
        .filter(|b| !b.starts_with('\0'))
        .chain(tools.iter())
        .chain(core.iter())
        .map(|s| s.to_string())
        .collect()
}

/// 相对 cwd 的路径 → 绝对路径（处理 `.` 和 `..`）。
fn resolve(cwd: &str, p: &str) -> String {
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

/// 一个 shell 变量。
#[derive(Debug, Clone)]
struct Var {
    val: String,
    exported: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JState {
    Running,
    /// 停下了：原因（空的是 Ctrl-Z / `kill -STOP`，`tty input` 是后台作业要读终端）
    Stopped(&'static str),
    Done,
}

/// 一个作业：一条与或链，一次跑其中一条管道，管道的各段依次跑。
struct Job {
    /// 作业号（放到后台或者被挂起时才分配）
    num: u32,
    /// 给用户看的“进程号”（`$!`、`jobs -l`、`kill 1001`）
    pid: u32,
    text: String,
    bg: bool,
    state: JState,
    /// 最近一条管道的退出码，结束后是整个作业的
    status: i32,
    /// 被信号停掉的（`Terminated`、`Killed` …）
    term: Option<&'static str>,
    ao: AndOr,
    /// 与或链里已经看过几条管道
    pos: usize,
    run: Option<Run>,
    /// 下一个提示符之前要报告（后台作业结束、读终端停下、被信号挂起）
    report: bool,
    /// 已经让节点挂起了当前的伴随 Pod
    stop_sent: bool,
}

/// 一条管道的执行。
struct Run {
    cmds: Vec<PCmd>,
    negate: bool,
    idx: usize,
    /// 上一段的输出（下一段的输入）
    carry: Option<String>,
    stage: Option<Stage>,
    /// 在“子 shell”里：后台作业或者多段的管道。cd、export、变量赋值、exit 不改会话的状态
    sub: bool,
    status: i32,
}

/// 管道的一段：依次做几步（读 `<` 的文件、执行命令、写 `>` 的文件）。
struct Stage {
    ops: VecDeque<Op>,
    /// 命令的标准输入：None 是终端
    input: Option<String>,
    /// 收集起来的输出（给下一段或者写文件）
    output: Option<String>,
    /// 输出收集起来而不是写到终端
    capture: bool,
    status: i32,
    active: Option<Active>,
}

enum Op {
    Read(String),
    Exec(Exec),
    Write {
        path: String,
        append: bool,
        /// None：写这一段收集到的输出
        data: Option<String>,
    },
}

enum Exec {
    Assign(Vec<(String, String)>),
    Builtin(Vec<String>),
    /// AgentScript 源码和这条命令自己的环境变量（`X=1 cmd`）
    Script(String, Vec<(String, String)>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Purpose {
    /// 读 `<` 的文件
    Input,
    /// 命令本身
    Cmd,
    /// 写 `>` 的文件
    Write,
}

/// 正在等的事。
enum Active {
    Pod {
        id: u64,
        /// 已经送到终端的输出长度
        sent: usize,
        purpose: Purpose,
        /// 标准输入是终端
        tty_in: bool,
        since: Instant,
        warned: bool,
    },
    Sleep {
        until: Instant,
        /// 挂起时还剩多久
        left: Option<Duration>,
    },
    /// `wait`：等这些作业；zero 时退出码总是 0（不带参数的 wait）
    Wait { keys: Vec<u64>, zero: bool },
    /// `fg`：这个作业到前台，等它结束或者再被挂起
    Fg(u64),
}

/// 写到终端的东西（按顺序在一轮处理之后写出去）。
enum Out {
    /// 前台的输出；Some 时先把终端设成（程序的）原始 / 普通模式
    Fg(String, Option<bool>),
    /// 后台作业的输出：插在正在编辑的行上方
    Bg(String),
    Clear,
}

/// 内置命令的结果。
#[derive(Default)]
struct Res {
    out: String,
    /// 写到终端（不进管道）的错误信息
    err: String,
    status: i32,
    /// 要写的文件：(路径, 追加, 内容)（`tee`）
    writes: Vec<(String, bool, String)>,
    clear: bool,
}

enum BOut {
    Res(Res),
    /// 文件在节点的本地磁盘上（或者要读终端）：改成这段 AgentScript 到节点上做
    Script(String),
    Sleep(Duration),
    Wait(Vec<u64>, bool),
    Fg(u64),
}

fn ok(out: String) -> Result<BOut, String> {
    Ok(BOut::Res(Res {
        out,
        ..Res::default()
    }))
}

/// 控制面上的文件操作的结果。
enum Fs {
    Done(String),
    /// 卷在节点的本地磁盘上
    Node,
}

/// 信号：(名字, 编号)。
const SIGNALS: &[(&str, i32)] = &[
    ("HUP", 1),
    ("INT", 2),
    ("KILL", 9),
    ("TERM", 15),
    ("CONT", 18),
    ("STOP", 19),
    ("TSTP", 20),
];

fn signal_name(n: i32) -> &'static str {
    match n {
        1 => "Hangup",
        2 => "Interrupt",
        9 => "Killed",
        _ => "Terminated",
    }
}

/// `sleep` 的参数：秒，可以是小数，可以带 s / m / h。
fn parse_duration(a: &str) -> Option<Duration> {
    let (num, mul) = match a.chars().last()? {
        's' => (&a[..a.len() - 1], 1.0),
        'm' => (&a[..a.len() - 1], 60.0),
        'h' => (&a[..a.len() - 1], 3600.0),
        _ => (a, 1.0),
    };
    let v: f64 = num.parse().ok()?;
    (v.is_finite() && v >= 0.0).then(|| Duration::from_secs_f64((v * mul).min(1e7)))
}

/// `set` / `export` 显示的值：需要时加单引号。
fn quote(v: &str) -> String {
    if !v.is_empty()
        && v.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./:@,+=%".contains(c))
    {
        v.to_string()
    } else {
        format!("'{}'", v.replace('\'', "'\\''"))
    }
}

impl Job {
    fn active(&self) -> Option<&Active> {
        self.run.as_ref()?.stage.as_ref()?.active.as_ref()
    }

    fn active_mut(&mut self) -> Option<&mut Active> {
        self.run.as_mut()?.stage.as_mut()?.active.as_mut()
    }

    fn pod(&self) -> Option<u64> {
        match self.active()? {
            Active::Pod { id, .. } => Some(*id),
            _ => None,
        }
    }

    /// 正在读终端的伴随 Pod。
    fn tty_pod(&self) -> Option<u64> {
        match self.active()? {
            Active::Pod {
                id, tty_in: true, ..
            } => Some(*id),
            _ => None,
        }
    }

    fn state_text(&self) -> String {
        match self.state {
            JState::Running => "Running".into(),
            JState::Stopped("") => "Stopped".into(),
            JState::Stopped(r) => format!("Stopped ({r})"),
            JState::Done => match self.term {
                Some(t) => t.into(),
                None if self.status == 0 => "Done".into(),
                None => format!("Exit {}", self.status),
            },
        }
    }
}

/// 停掉一个作业（删掉它的伴随 Pod），退出码 128 + 信号。
fn kill_job(st: &Shared, job: &mut Job, sig: i32) {
    if let Some(id) = job.pod() {
        st.lock().unwrap().delete_pod(id);
    }
    job.run = None;
    job.state = JState::Done;
    job.status = 128 + sig;
    job.term = Some(signal_name(sig));
}

/// 与或链里下一条要跑的管道。
fn next_pipeline(job: &mut Job) -> Option<Pipeline> {
    if job.pos == 0 {
        job.pos = 1;
        return Some(job.ao.first.clone());
    }
    while job.pos - 1 < job.ao.rest.len() {
        let (conn, pl) = &job.ao.rest[job.pos - 1];
        job.pos += 1;
        let go = match conn {
            Conn::And => job.status == 0,
            Conn::Or => job.status != 0,
        };
        if go {
            return Some(pl.clone());
        }
    }
    None
}

/// 会话的状态。
struct Sh {
    ns: String,
    pod: String,
    cwd: String,
    tty: bool,
    /// `$?`
    status: i32,
    vars: BTreeMap<String, Var>,
    /// 会话开始时 Pod 的环境变量（伴随 Pod 本来就有，只把改过的传过去）
    base: BTreeMap<String, String>,
    jobs: BTreeMap<u64, Job>,
    next_key: u64,
    next_pid: u32,
    /// 前台作业
    fg: Option<u64>,
    /// 当前作业（`%+`）在最后，前一个（`%-`）在倒数第二
    recent: Vec<u64>,
    /// 已经从作业表里拿掉的作业的退出码（`fg` / `wait` 要）
    reaped: BTreeMap<u64, i32>,
    last_bg: Option<u32>,
    /// 这一行还没跑的与或链
    items: VecDeque<AndOr>,
    /// 还没执行的行（第二项：提前敲的，执行时在提示符后面再显示一次，和 readline 一样）
    queue: Vec<(String, bool)>,
    /// 一行跑完了，要显示提示符
    need_prompt: bool,
    /// exit 的退出码
    exit: Option<i64>,
    /// 有作业时第一次 exit 只是警告
    exit_warned: bool,
    cols: u16,
    rows: u16,
    out: Vec<Out>,
}

impl Sh {
    fn new(st: &Shared, ns: &str, pod: &str, tty: bool) -> Sh {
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
        let mut vars: BTreeMap<String, Var> = base
            .iter()
            .map(|(k, v)| {
                (
                    k.clone(),
                    Var {
                        val: v.clone(),
                        exported: true,
                    },
                )
            })
            .collect();
        vars.insert(
            "PWD".into(),
            Var {
                val: "/".into(),
                exported: false,
            },
        );
        Sh {
            ns: ns.into(),
            pod: pod.into(),
            cwd: "/".into(),
            tty,
            status: 0,
            vars,
            base,
            jobs: BTreeMap::new(),
            next_key: 1,
            next_pid: 1000,
            fg: None,
            recent: Vec::new(),
            reaped: BTreeMap::new(),
            last_bg: None,
            items: VecDeque::new(),
            queue: Vec::new(),
            need_prompt: false,
            exit: None,
            exit_warned: false,
            cols: 80,
            rows: 24,
            out: Vec::new(),
        }
    }

    fn prompt(&self) -> String {
        if !self.tty {
            return String::new();
        }
        let mark = if self.status == 0 { "32" } else { "31" };
        format!(
            "\x1b[1;{mark}m{}\x1b[0m:\x1b[1;34m{}\x1b[0m$ ",
            self.pod, self.cwd
        )
    }

    /// 变量的值（没有的是空串）。
    fn get(&self, name: &str) -> String {
        match name {
            "?" => self.status.to_string(),
            "$" => "1".into(),
            "!" => self.last_bg.map(|p| p.to_string()).unwrap_or_default(),
            "#" => "0".into(),
            "0" => "sh".into(),
            n if n.chars().all(|c| c.is_ascii_digit()) => String::new(),
            n => self.vars.get(n).map(|v| v.val.clone()).unwrap_or_default(),
        }
    }

    fn set_var(&mut self, k: &str, v: &str) {
        match self.vars.get_mut(k) {
            Some(x) => x.val = v.to_string(),
            None => {
                self.vars.insert(
                    k.to_string(),
                    Var {
                        val: v.to_string(),
                        exported: false,
                    },
                );
            }
        }
    }

    /// 传给伴随 Pod 的环境变量：export 了、和 Pod 本来的不一样的；Pod 本来有、在这里 unset 了的给空串
    /// （`env@` 读不存在的变量也是空串）。
    fn export_env(&self) -> Vec<(String, String)> {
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

    fn emit(&mut self, bg: bool, text: &str) {
        if text.is_empty() {
            return;
        }
        if bg {
            let mut t = text.to_string();
            if !t.ends_with('\n') {
                t.push('\n');
            }
            self.out.push(Out::Bg(t));
        } else {
            self.out.push(Out::Fg(text.to_string(), None));
        }
    }

    fn err(&mut self, bg: bool, msg: &str) {
        let m = format!("{}\n", msg.trim_end());
        self.emit(bg, &m);
    }

    /// 前台的作业里此刻占着终端的那个（前台在跑 `fg` 时是被 fg 的作业）。
    fn focus(&self) -> Option<u64> {
        let k = self.fg?;
        match self.jobs.get(&k).and_then(|j| j.active()) {
            Some(Active::Fg(t)) if self.jobs.contains_key(t) => Some(*t),
            _ => Some(k),
        }
    }

    /// 占着终端、在读终端的伴随 Pod。
    fn focus_pod(&self) -> Option<u64> {
        self.jobs.get(&self.focus()?)?.tty_pod()
    }

    fn next_num(&self) -> u32 {
        self.jobs.values().map(|j| j.num).max().unwrap_or(0) + 1
    }

    fn touch(&mut self, key: u64) {
        self.recent.retain(|k| *k != key);
        self.recent.push(key);
    }

    fn mark(&self, key: u64) -> char {
        let n = self.recent.len();
        if n > 0 && self.recent[n - 1] == key {
            '+'
        } else if n > 1 && self.recent[n - 2] == key {
            '-'
        } else {
            ' '
        }
    }

    /// `[1]+  Done                    sleep 3`（和 bash 的格式一样）。
    fn job_line(&self, key: u64, job: &Job, long: bool) -> String {
        let amp = if job.state == JState::Running {
            " &"
        } else {
            ""
        };
        let mark = self.mark(key);
        if long {
            format!(
                "[{}]{mark} {} {:<24}{}{amp}",
                job.num,
                job.pid,
                job.state_text(),
                job.text
            )
        } else {
            format!(
                "[{}]{mark}  {:<24}{}{amp}",
                job.num,
                job.state_text(),
                job.text
            )
        }
    }

    /// 作业号的写法：`%1`、`1`、`%%`、`%+`、`%-`、`%命令开头`。
    fn job_ref(&self, spec: Option<&str>) -> Result<u64, String> {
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
            Some(s) => s.strip_prefix('%').unwrap_or(s),
        };
        if let Ok(n) = s.parse::<u32>() {
            return self
                .jobs
                .iter()
                .find(|(_, j)| j.num == n && n > 0)
                .map(|(k, _)| *k)
                .ok_or_else(|| format!("%{n}: no such job"));
        }
        let hits: Vec<u64> = self
            .jobs
            .iter()
            .filter(|(_, j)| j.num > 0 && j.text.starts_with(s))
            .map(|(k, _)| *k)
            .collect();
        match hits.as_slice() {
            [k] => Ok(*k),
            [] => Err(format!("%{s}: no such job")),
            _ => Err(format!("%{s}: ambiguous job spec")),
        }
    }

    /// 挂起一个作业。
    fn stop_job(&mut self, st: &Shared, key: u64, job: &mut Job, why: &'static str) {
        job.state = JState::Stopped(why);
        if job.num == 0 {
            job.num = self.next_num();
        }
        self.touch(key);
        let now = Instant::now();
        match job.active_mut() {
            Some(Active::Pod { id, .. }) if why.is_empty() => {
                let id = *id;
                job.stop_sent = crate::stdio::signal(&st.lock().unwrap(), id, "STOP");
            }
            Some(Active::Sleep { until, left }) => {
                *left = Some(until.saturating_duration_since(now));
            }
            _ => {}
        }
    }

    /// 让挂起的作业接着跑。
    fn resume(&mut self, st: &Shared, job: &mut Job) {
        if !matches!(job.state, JState::Stopped(_)) {
            return;
        }
        let sent = std::mem::take(&mut job.stop_sent);
        match job.active_mut() {
            Some(Active::Pod { id, .. }) if sent => {
                let id = *id;
                crate::stdio::signal(&st.lock().unwrap(), id, "CONT");
            }
            Some(Active::Sleep { until, left }) => {
                if let Some(d) = left.take() {
                    *until = Instant::now() + d;
                }
            }
            _ => {}
        }
        job.state = JState::Running;
    }

    /// 删掉所有作业的伴随 Pod（会话结束）。
    fn kill_all(&mut self, st: &Shared) {
        let mut s = st.lock().unwrap();
        for j in self.jobs.values() {
            if let Some(id) = j.pod() {
                s.delete_pod(id);
            }
        }
        self.jobs.clear();
    }

    /// 还有挂起的 / 在跑的作业吗（exit 之前警告）。
    fn live_jobs(&self) -> Option<&'static str> {
        if self
            .jobs
            .values()
            .any(|j| matches!(j.state, JState::Stopped(_)))
        {
            Some("There are stopped jobs.\n")
        } else if self.jobs.values().any(|j| j.state == JState::Running) {
            Some("There are running jobs.\n")
        } else {
            None
        }
    }

    /// 控制面上读写 Pod 的卷。`/dev/null` 读是空的，写进去就扔掉。
    fn fs(&self, st: &Shared, op: &str, path: &str, data: &str) -> Result<Fs, String> {
        if path == "/dev/null" {
            return Ok(Fs::Done(String::new()));
        }
        let mut s = st.lock().unwrap();
        let id = s.find_pod(&self.ns, &self.pod).ok_or("pod is gone")?;
        match crate::storage::file_op(&mut s, id, op, path, data) {
            Ok(t) => Ok(Fs::Done(t)),
            Err(e) if e.ends_with(crate::storage::ON_NODE) => Ok(Fs::Node),
            Err(e) => Err(e),
        }
    }

    /// 起一个与或链：前台的等它跑完，后台的报个作业号接着往下走。
    fn launch(&mut self, item: AndOr) {
        let key = self.next_key;
        self.next_key += 1;
        self.next_pid += 1;
        let mut job = Job {
            num: 0,
            pid: self.next_pid,
            text: item.text.clone(),
            bg: item.bg,
            state: JState::Running,
            status: self.status,
            term: None,
            ao: item,
            pos: 0,
            run: None,
            report: false,
            stop_sent: false,
        };
        if job.bg {
            job.num = self.next_num();
            self.touch(key);
            self.last_bg = Some(job.pid);
            self.status = 0;
            if self.tty {
                self.out
                    .push(Out::Fg(format!("[{}] {}\n", job.num, job.pid), None));
            }
        } else {
            self.fg = Some(key);
        }
        self.jobs.insert(key, job);
    }

    /// 一段管道 → 要做的几步。变量在这里（跑到这一段时）展开。
    /// `$?` 是这个作业里上一条管道的退出码（作业开始时是会话的）。
    fn build_stage(&self, cmd: &PCmd, input: Option<String>, last: bool, status: i32) -> Stage {
        // 参数展开、算术展开出错（`${X:?}`、除以 0……）时这条命令不跑，报错，退出码 1
        let failed: std::cell::RefCell<Option<String>> = Default::default();
        let get = |n: &str| {
            if n == "?" {
                return status.to_string();
            }
            match self.expand(n, status) {
                Ok(v) => v,
                Err(e) => {
                    failed.borrow_mut().get_or_insert(e);
                    String::new()
                }
            }
        };
        let mut ops = VecDeque::new();
        let mut capture = !last;
        match cmd {
            PCmd::Shell {
                assigns,
                words,
                redirs,
            } => {
                let assigns: Vec<(String, String)> = assigns
                    .iter()
                    .map(|(k, w)| (k.clone(), shparse::expand_word(w, &get)))
                    .collect();
                // export 的参数是赋值：不按空白切开
                let head = shparse::expand_words(&words[..words.len().min(1)], &get);
                let argv = if head.first().map(String::as_str) == Some("export") {
                    let mut a = head;
                    a.extend(words[1..].iter().map(|w| shparse::expand_word(w, &get)));
                    a
                } else {
                    shparse::expand_words(words, &get)
                };
                let (mut rin, mut rout) = (None, None);
                for r in redirs {
                    match r {
                        Redir::In(w) => rin = Some(shparse::expand_word(w, &get)),
                        Redir::Out(w) => rout = Some((shparse::expand_word(w, &get), false)),
                        Redir::Append(w) => rout = Some((shparse::expand_word(w, &get), true)),
                    }
                }
                if let Some(p) = rin {
                    ops.push_back(Op::Read(resolve(&self.cwd, &p)));
                }
                ops.push_back(Op::Exec(if argv.is_empty() {
                    Exec::Assign(assigns)
                } else {
                    Exec::Builtin(argv)
                }));
                if let Some((p, append)) = rout {
                    capture = true;
                    ops.push_back(Op::Write {
                        path: resolve(&self.cwd, &p),
                        append,
                        data: None,
                    });
                }
            }
            PCmd::Script { assigns, src } => {
                let env = assigns
                    .iter()
                    .map(|(k, w)| (k.clone(), shparse::expand_word(w, &get)))
                    .collect();
                ops.push_back(Op::Exec(Exec::Script(
                    shparse::expand_script(src, &get),
                    env,
                )));
            }
        }
        if let Some(e) = failed.into_inner() {
            ops = VecDeque::from([Op::Exec(Exec::Builtin(vec![
                "\u{0}error".into(),
                format!("sh: {e}"),
            ]))]);
        }
        Stage {
            ops,
            input,
            output: None,
            capture,
            status: 0,
            active: None,
        }
    }

    /// 一个 `$…` 的值：普通变量直接取，`${…}` 的表达式和 `$((…))` 交给 `shexp`。
    fn expand(&self, n: &str, status: i32) -> Result<String, String> {
        let plain = n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            || matches!(n, "?" | "$" | "!" | "#");
        if plain {
            return Ok(self.get(n));
        }
        crate::shexp::expand(n, &|x: &str| {
            if x == "?" {
                status.to_string()
            } else if let Some(v) = x.strip_prefix("\u{0}set:") {
                if self.vars.contains_key(v) { "1" } else { "" }.into()
            } else {
                self.get(x)
            }
        })
    }

    /// 输出：收集起来（给下一段 / 写文件）或者写到终端。
    fn deliver(&mut self, stage: &mut Stage, bg: bool, text: &str) {
        if stage.capture {
            stage.output.get_or_insert_default().push_str(text);
        } else {
            self.emit(bg, text);
        }
    }

    /// 起一个伴随 Pod 跑这段 AgentScript。命令（Purpose::Cmd）的标准输入是这一段的输入，没有时是终端。
    fn start_pod(
        &mut self,
        st: &Shared,
        stage: &mut Stage,
        src: &str,
        env: Vec<(String, String)>,
        purpose: Purpose,
        bg: bool,
    ) {
        let data = if purpose == Purpose::Cmd {
            stage.input.take()
        } else {
            None
        };
        let tty_in = purpose == Purpose::Cmd && data.is_none() && self.tty;
        let interactive = data.is_some() || tty_in;
        let stdin_env = data.as_deref().filter(|d| d.len() <= MAX_STDIN_ENV);
        let mut envv = self.export_env();
        envv.extend(env);
        match start_env(st, &self.ns, &self.pod, src, stdin_env, interactive, &envv) {
            Ok(id) => {
                let mut cut = false;
                {
                    let mut s = st.lock().unwrap();
                    if let Some(d) = &data {
                        let mut n = d.len().min(MAX_PIPE);
                        while !d.is_char_boundary(n) {
                            n -= 1;
                        }
                        cut = n < d.len();
                        crate::stdio::push(&mut s, id, &d.as_bytes()[..n]);
                        crate::stdio::close(&mut s, id);
                    }
                    if tty_in {
                        crate::stdio::resize(&mut s, id, self.cols, self.rows);
                    }
                }
                if cut {
                    self.err(bg, "sh: pipe: input cut to 1 MiB");
                }
                stage.active = Some(Active::Pod {
                    id,
                    sent: 0,
                    purpose,
                    tty_in,
                    since: Instant::now(),
                    warned: false,
                });
            }
            Err(e) => {
                self.err(bg, &e);
                stage.status = 1;
            }
        }
    }

    /// 做这一段的下一步。
    fn run_op(
        &mut self,
        st: &Shared,
        op: Op,
        stage: &mut Stage,
        sub: bool,
        bg: bool,
        hist: &[String],
    ) {
        match op {
            Op::Read(path) => match self.fs(st, "read", &path, "") {
                Ok(Fs::Done(t)) => stage.input = Some(t),
                Ok(Fs::Node) => self.start_pod(
                    st,
                    stage,
                    &format!("{} file@ emit", aslit(&path)),
                    Vec::new(),
                    Purpose::Input,
                    bg,
                ),
                Err(e) => {
                    self.err(bg, &format!("sh: {e}"));
                    stage.status = 1;
                    stage.ops.clear();
                }
            },
            Op::Exec(Exec::Assign(a)) => {
                if !sub {
                    for (k, v) in a {
                        self.set_var(&k, &v);
                    }
                }
                stage.status = 0;
            }
            Op::Exec(Exec::Script(src, env)) => {
                self.start_pod(st, stage, &src, env, Purpose::Cmd, bg)
            }
            Op::Exec(Exec::Builtin(argv)) => {
                let input = stage.input.clone();
                match self.builtin(st, &argv, input.as_deref(), sub, hist) {
                    Ok(BOut::Res(r)) => {
                        if r.clear && !stage.capture {
                            self.out.push(Out::Clear);
                        } else {
                            self.deliver(stage, bg, &r.out);
                        }
                        self.emit(bg, &r.err);
                        stage.status = r.status;
                        for (p, append, d) in r.writes.into_iter().rev() {
                            stage.ops.push_front(Op::Write {
                                path: p,
                                append,
                                data: Some(d),
                            });
                        }
                    }
                    Ok(BOut::Script(src)) => {
                        self.start_pod(st, stage, &src, Vec::new(), Purpose::Cmd, bg)
                    }
                    Ok(BOut::Sleep(d)) => {
                        stage.active = Some(Active::Sleep {
                            until: Instant::now() + d,
                            left: None,
                        })
                    }
                    Ok(BOut::Wait(keys, zero)) => stage.active = Some(Active::Wait { keys, zero }),
                    Ok(BOut::Fg(k)) => stage.active = Some(Active::Fg(k)),
                    Err(e) => {
                        self.err(bg, &e);
                        stage.status = 1;
                    }
                }
            }
            Op::Write { path, append, data } => {
                let data = data.unwrap_or_else(|| stage.output.take().unwrap_or_default());
                let full = if append {
                    match self.fs(st, "read", &path, "") {
                        Ok(Fs::Done(old)) => Ok(Some(old + &data)),
                        Ok(Fs::Node) => Ok(None),
                        // 还没有这个文件：>> 新建
                        Err(e) if e.ends_with("no such file") => Ok(Some(data.clone())),
                        Err(e) => Err(e),
                    }
                } else {
                    Ok(Some(data.clone()))
                };
                let r = match full {
                    Ok(Some(text)) => self.fs(st, "write", &path, &text),
                    Ok(None) => Ok(Fs::Node),
                    Err(e) => Err(e),
                };
                match r {
                    Ok(Fs::Done(_)) => {}
                    Ok(Fs::Node) => {
                        let f = aslit(&path);
                        let body = aslit(&data);
                        let src = if append {
                            format!("{f} {f} file@ {body} cat file!")
                        } else {
                            format!("{f} {body} file!")
                        };
                        self.start_pod(st, stage, &src, Vec::new(), Purpose::Write, bg);
                    }
                    Err(e) => {
                        self.err(bg, &format!("sh: {e}"));
                        stage.status = 1;
                    }
                }
            }
        }
    }

    /// 看一眼正在等的事。返回 Some(true)：等完了；Some(false)：还在等；None：后台作业要读终端，停下。
    fn poll_active(&mut self, st: &Shared, stage: &mut Stage, bg: bool) -> Option<bool> {
        let Some(active) = stage.active.as_mut() else {
            return Some(true);
        };
        match active {
            Active::Sleep { until, left } => {
                if left.is_none() && Instant::now() >= *until {
                    stage.active = None;
                    stage.status = 0;
                    return Some(true);
                }
                Some(false)
            }
            Active::Wait { keys, zero } => {
                let running = keys
                    .iter()
                    .any(|k| self.jobs.get(k).is_some_and(|j| j.state == JState::Running));
                if running {
                    return Some(false);
                }
                stage.status = match keys.last() {
                    _ if *zero => 0,
                    None => 0,
                    Some(k) => match self.jobs.get(k) {
                        Some(j) if matches!(j.state, JState::Stopped(_)) => 148,
                        Some(j) => j.status,
                        None => self.reaped.get(k).copied().unwrap_or(0),
                    },
                };
                stage.active = None;
                Some(true)
            }
            Active::Fg(k) => {
                let k = *k;
                stage.status = match self.jobs.get(&k) {
                    Some(j) if j.state == JState::Running => return Some(false),
                    Some(j) if matches!(j.state, JState::Stopped(_)) => 148,
                    Some(j) => j.status,
                    None => self.reaped.get(&k).copied().unwrap_or(0),
                };
                stage.active = None;
                Some(true)
            }
            Active::Pod {
                id,
                sent,
                purpose,
                tty_in,
                since,
                warned,
            } => {
                let (id, purpose, tty_in) = (*id, *purpose, *tty_in);
                let (r, raw, waiting) = {
                    let s = st.lock().unwrap();
                    (
                        crate::stdio::read_out(&s, id, *sent),
                        crate::stdio::tty(&s, id).raw,
                        crate::stdio::wants_input(&s, id),
                    )
                };
                let stream = purpose == Purpose::Cmd && !stage.capture;
                let Some((text, done, ok, why)) = r else {
                    // 被删了（比如 Pod 被删）
                    stage.active = None;
                    stage.status = 1;
                    return Some(true);
                };
                if !done {
                    if stream && !text.is_empty() {
                        if bg {
                            // 后台：只写完整的行，免得半行插在别人中间
                            let upto = text.rfind('\n').map_or(0, |i| i + 1);
                            *sent += upto;
                            let t = text[..upto].to_string();
                            self.emit(true, &t);
                        } else {
                            *sent += text.len();
                            self.out.push(Out::Fg(text, Some(raw)));
                        }
                    }
                    if bg && tty_in && waiting {
                        return None;
                    }
                    if !bg && self.tty && !*warned && since.elapsed() > WAIT_HINT {
                        *warned = true;
                        let busy = {
                            let s = st.lock().unwrap();
                            s.tasks
                                .get(&id)
                                .filter(|t| t.phase == Phase::Pending)
                                .and_then(|t| t.spec.node.clone())
                                .and_then(|n| {
                                    let node = s.nodes.get(&n)?;
                                    // 节点的任务槽都占满了才提示（取第一个占着槽的）
                                    (node.running.len() >= node.slots.max(1) as usize)
                                        .then(|| node.running.first().copied())
                                        .flatten()
                                        .map(|b| (b, n))
                                })
                        };
                        if let Some((b, node)) = busy {
                            let who = self
                                .jobs
                                .values()
                                .find(|j| j.pod() == Some(b))
                                .map(|j| format!("job [{}]", j.num))
                                .unwrap_or_else(|| "another pod".into());
                            self.out.push(Out::Fg(
                                format!("(waiting: all task slots of node {node} are in use, {who} among them; Ctrl-C gives up)\n"),
                                None,
                            ));
                        }
                    }
                    return Some(false);
                }
                let all = crate::stdio::read_out(&st.lock().unwrap(), id, 0)
                    .map(|(a, ..)| a)
                    .unwrap_or_default();
                match purpose {
                    Purpose::Cmd if stage.capture => {
                        stage.output.get_or_insert_default().push_str(&all);
                    }
                    Purpose::Cmd if bg => {
                        let rest = all.get(*sent..).unwrap_or("").to_string();
                        self.emit(true, &rest);
                    }
                    Purpose::Cmd => {
                        self.out.push(Out::Fg(text, Some(raw)));
                        self.out.push(Out::Fg(String::new(), Some(false)));
                        if !all.is_empty() && !all.ends_with('\n') {
                            self.out.push(Out::Fg("\n".into(), None));
                        }
                    }
                    Purpose::Input if ok => stage.input = Some(all.clone()),
                    _ => {}
                }
                if !ok && why != "task error" && !all.contains(why.as_str()) {
                    self.err(bg, &why);
                }
                if !ok && purpose == Purpose::Input {
                    stage.ops.clear();
                }
                // 命令没读的输入是给 shell 的下一条命令
                let left = {
                    let mut g = st.lock().unwrap();
                    let left = crate::stdio::take_input(&mut g, id);
                    g.delete_pod(id);
                    left
                };
                if purpose == Purpose::Cmd && tty_in && !bg {
                    let text = String::from_utf8_lossy(&left);
                    let mut ahead: Vec<(String, bool)> =
                        text.lines().map(|l| (l.to_string(), true)).collect();
                    ahead.append(&mut self.queue);
                    self.queue = ahead;
                }
                stage.status = if ok { 0 } else { 1 };
                stage.active = None;
                Some(true)
            }
        }
    }

    /// 让一个作业往前走，直到它要等什么（伴随 Pod、sleep、别的作业）或者跑完。
    fn drive(&mut self, st: &Shared, job: &mut Job, hist: &[String]) {
        loop {
            if job.state != JState::Running {
                return;
            }
            let bg = job.bg;
            if job.run.is_none() {
                match next_pipeline(job) {
                    Some(pl) => {
                        let sub = bg || pl.cmds.len() > 1;
                        job.run = Some(Run {
                            cmds: pl.cmds,
                            negate: pl.negate,
                            idx: 0,
                            carry: None,
                            stage: None,
                            sub,
                            status: 0,
                        });
                    }
                    None => {
                        job.state = JState::Done;
                        return;
                    }
                }
            }
            let run = job.run.as_mut().unwrap();
            if run.stage.is_none() {
                if run.idx >= run.cmds.len() {
                    let s = run.status;
                    job.status = if run.negate { i32::from(s == 0) } else { s };
                    job.run = None;
                    continue;
                }
                let input = if run.idx == 0 {
                    None
                } else {
                    Some(run.carry.take().unwrap_or_default())
                };
                let last = run.idx + 1 == run.cmds.len();
                let stage = self.build_stage(&run.cmds[run.idx], input, last, job.status);
                run.stage = Some(stage);
            }
            let sub = run.sub;
            let mut stage = run.stage.take().unwrap();
            match self.poll_active(st, &mut stage, bg) {
                Some(false) => {
                    job.run.as_mut().unwrap().stage = Some(stage);
                    return;
                }
                None => {
                    job.run.as_mut().unwrap().stage = Some(stage);
                    job.state = JState::Stopped("tty input");
                    job.report = self.tty;
                    return;
                }
                Some(true) => {}
            }
            if let Some(op) = stage.ops.pop_front() {
                self.run_op(st, op, &mut stage, sub, bg, hist);
                job.run.as_mut().unwrap().stage = Some(stage);
                continue;
            }
            // 这一段做完了
            let run = job.run.as_mut().unwrap();
            run.status = stage.status;
            run.carry = Some(stage.output.unwrap_or_default());
            run.idx += 1;
        }
    }

    /// 一个作业 drive 完：跑完的从作业表里拿掉（后台的留到报告之后）。
    fn settle(&mut self, key: u64, mut job: Job) {
        if job.state != JState::Done {
            self.jobs.insert(key, job);
            return;
        }
        if self.fg == Some(key) {
            self.status = job.status;
            self.fg = None;
        }
        if job.bg && self.tty {
            job.report = true;
            self.jobs.insert(key, job);
        } else {
            self.reaped.insert(key, job.status);
            self.recent.retain(|k| *k != key);
        }
    }

    /// 从作业表里拿掉一个跑完的作业。
    fn reap(&mut self, key: u64) {
        if let Some(j) = self.jobs.remove(&key) {
            self.reaped.insert(key, j.status);
        }
        self.recent.retain(|k| *k != key);
    }

    /// 下一个提示符之前：报告后台作业的变化。
    fn notices(&mut self) {
        let mut keys: Vec<(u32, u64)> = self
            .jobs
            .iter()
            .filter(|(_, j)| j.report)
            .map(|(k, j)| (j.num, *k))
            .collect();
        keys.sort();
        for (_, k) in keys {
            let line = self.job_line(k, &self.jobs[&k], false);
            self.out.push(Out::Fg(format!("{line}\n"), None));
            let j = self.jobs.get_mut(&k).unwrap();
            j.report = false;
            if j.state == JState::Done {
                self.reap(k);
            }
        }
    }

    /// 往前推：所有作业各走一步；没有前台作业时跑这一行剩下的、显示提示符、取下一行。
    fn pump(&mut self, st: &Shared, hist: &[String]) {
        loop {
            // 挂起时还没开始跑的伴随 Pod：跑起来了就挂起它
            for j in self.jobs.values_mut() {
                if j.state == JState::Stopped("") && !j.stop_sent {
                    if let Some(id) = j.pod() {
                        j.stop_sent = crate::stdio::signal(&st.lock().unwrap(), id, "STOP");
                    }
                }
            }
            let keys: Vec<u64> = self.jobs.keys().copied().collect();
            for k in keys {
                if let Some(mut j) = self.jobs.remove(&k) {
                    self.drive(st, &mut j, hist);
                    self.settle(k, j);
                }
            }
            if self.reaped.len() > 1000 {
                self.reaped.clear();
            }
            if self.fg.is_some() || self.exit.is_some() {
                break;
            }
            if let Some(item) = self.items.pop_front() {
                self.launch(item);
                continue;
            }
            if self.need_prompt {
                self.need_prompt = false;
                if self.tty {
                    self.notices();
                }
                let p = self.prompt();
                self.out.push(Out::Fg(p, None));
            }
            if self.queue.is_empty() {
                break;
            }
            let (line, again) = self.queue.remove(0);
            if again {
                self.out.push(Out::Fg(format!("{line}\n"), None));
            }
            let t = line.trim_start();
            if !t.starts_with("exit") && !t.starts_with("logout") {
                self.exit_warned = false;
            }
            self.need_prompt = true;
            match shparse::parse(&line, &is_builtin) {
                Ok(items) => self.items = items.into(),
                Err(e) => {
                    self.err(false, &format!("sh: {e}"));
                    self.status = 2;
                }
            }
        }
    }

    /// Ctrl-C：停掉前台作业，这一行剩下的不跑了。
    fn interrupt(&mut self, st: &Shared) {
        let Some(f) = self.focus() else {
            self.status = 130;
            self.need_prompt = true;
            return;
        };
        for k in [Some(f), self.fg].into_iter().flatten() {
            if let Some(j) = self.jobs.get_mut(&k) {
                kill_job(st, j, 2);
                j.term = None;
                j.bg = false;
            }
        }
        self.items.clear();
    }

    /// Ctrl-Z：挂起前台作业。
    fn suspend(&mut self, st: &Shared, pty: &mut Pty, echo: &mut Vec<u8>) {
        let Some(f) = self.focus() else { return };
        let Some(mut j) = self.jobs.remove(&f) else {
            return;
        };
        if matches!(j.active(), Some(Active::Wait { .. })) {
            self.jobs.insert(f, j);
            return;
        }
        pty.cancel_line("^Z", echo);
        self.stop_job(st, f, &mut j, "");
        j.bg = false;
        let line = self.job_line(f, &j, false);
        self.out.push(Out::Fg(format!("{line}\n"), None));
        self.jobs.insert(f, j);
        if self.fg == Some(f) {
            self.fg = None;
            self.status = 148;
        }
    }

    // ------------------------------------------------------------------ 内置命令

    /// 读过滤命令（grep、wc …）的输入：文件或者标准输入。
    fn filter_input(
        &self,
        st: &Shared,
        name: &str,
        files: &[&str],
        input: Option<&str>,
    ) -> Result<String, String> {
        if files.is_empty() {
            return input.map(str::to_string).ok_or_else(|| {
                format!("{name}: reading the terminal is not supported; pipe something in or name a file")
            });
        }
        let mut all = String::new();
        for f in files {
            match self.fs(st, "read", &resolve(&self.cwd, f), "") {
                Ok(Fs::Done(t)) => all.push_str(&t),
                Ok(Fs::Node) => {
                    return Err(format!(
                        "{name}: {f} is on the node's disk; use cat {f} | {name} …"
                    ))
                }
                Err(e) => return Err(format!("{name}: {e}")),
            }
        }
        Ok(all)
    }

    /// 内置命令。sub：在子 shell 里（不改会话状态）。
    fn builtin(
        &mut self,
        st: &Shared,
        argv: &[String],
        input: Option<&str>,
        sub: bool,
        hist: &[String],
    ) -> Result<BOut, String> {
        let name = argv[0].as_str();
        let args: Vec<&str> = argv[1..].iter().map(String::as_str).collect();
        let cwd = self.cwd.clone();
        let path = |p: &str| resolve(&cwd, p);
        // 选项：-abc 这样的一串字母（遇到 -- 或者不是选项的就停）
        let flags = |known: &str| -> Result<(String, Vec<&str>), String> {
            let mut f = String::new();
            let mut i = 0;
            while i < args.len() {
                let a = args[i];
                if a == "--" {
                    i += 1;
                    break;
                }
                if a.len() < 2 || !a.starts_with('-') {
                    break;
                }
                for c in a[1..].chars() {
                    if !known.contains(c) {
                        return Err(format!("{name}: -{c}: unknown option"));
                    }
                    f.push(c);
                }
                i += 1;
            }
            Ok((f, args[i..].to_vec()))
        };
        match name {
            "help" => ok(HELP.into()),
            "exit" | "logout" => {
                let code = match args.first() {
                    Some(a) => a
                        .parse::<i64>()
                        .map_err(|_| format!("exit: {a}: numeric argument required"))?,
                    None => self.status as i64,
                };
                if sub {
                    return Ok(BOut::Res(Res {
                        status: (code & 255) as i32,
                        ..Res::default()
                    }));
                }
                if let Some(w) = self.live_jobs().filter(|_| !self.exit_warned) {
                    self.exit_warned = true;
                    return Ok(BOut::Res(Res {
                        err: w.into(),
                        status: 1,
                        ..Res::default()
                    }));
                }
                self.exit = Some(code);
                ok(String::new())
            }
            "clear" => Ok(BOut::Res(Res {
                out: "\x1b[H\x1b[2J".into(),
                clear: true,
                ..Res::default()
            })),
            "history" => ok(hist
                .iter()
                .enumerate()
                .map(|(i, h)| format!("{:>5}  {h}\n", i + 1))
                .collect()),
            "pwd" => ok(format!("{}\n", self.cwd)),
            "cd" => {
                let (to, show) = match args.first().copied() {
                    None => ("/".to_string(), false),
                    Some("-") => (self.get("OLDPWD"), true),
                    Some(d) => (path(d), false),
                };
                let to = if to.is_empty() { "/".into() } else { to };
                if !sub {
                    let old = std::mem::replace(&mut self.cwd, to.clone());
                    self.set_var("OLDPWD", &old);
                    self.set_var("PWD", &to);
                }
                ok(if show {
                    format!("{to}\n")
                } else {
                    String::new()
                })
            }
            "ls" => {
                if args.len() > 1 {
                    return Err("ls: one directory at a time".into());
                }
                let dir = path(args.first().copied().unwrap_or("."));
                // 根目录下面只有卷的挂载点
                let mounts: Vec<String> = {
                    let s = st.lock().unwrap();
                    s.find_pod(&self.ns, &self.pod)
                        .and_then(|id| s.tasks.get(&id))
                        .map(|t| t.spec.mounts.iter().map(|m| m.path.clone()).collect())
                        .unwrap_or_default()
                };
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
                        .map(|r| r.split('/').next().unwrap_or(r).to_string() + "/")
                        .collect();
                    below.sort();
                    below.dedup();
                    if below.is_empty() {
                        return Err(format!("ls: {dir}: no volume is mounted here"));
                    }
                    return ok(below.join("\n") + "\n");
                }
                match self
                    .fs(st, "list", &dir, "")
                    .map_err(|e| format!("ls: {e}"))?
                {
                    Fs::Done(t) if t.is_empty() => ok(String::new()),
                    Fs::Done(t) => ok(format!("{}\n", t.trim_end_matches('\n'))),
                    Fs::Node => Ok(BOut::Script(format!("{} files emit", aslit(&dir)))),
                }
            }
            "cat" => {
                if args.is_empty() || args == ["-"] {
                    return match input {
                        Some(i) => ok(i.to_string()),
                        // 读终端：交给 AgentScript 一行一行地读到 Ctrl-D
                        None => Ok(BOut::Script(
                            "begin stdin@ dup len 0 = if drop 1 else emit 0 then until".into(),
                        )),
                    };
                }
                let mut r = Res::default();
                for a in &args {
                    match self.fs(st, "read", &path(a), "") {
                        Ok(Fs::Done(t)) => r.out.push_str(&t),
                        Ok(Fs::Node) => {
                            let src: String = args
                                .iter()
                                .map(|a| format!("{} file@ emit ", aslit(&path(a))))
                                .collect();
                            return Ok(BOut::Script(src));
                        }
                        Err(e) => {
                            r.err.push_str(&format!("cat: {e}\n"));
                            r.status = 1;
                        }
                    }
                }
                Ok(BOut::Res(r))
            }
            "rm" => {
                let (_, files) = flags("rf")?;
                if files.is_empty() {
                    return Err("rm: missing file name".into());
                }
                let mut r = Res::default();
                for a in &files {
                    match self.fs(st, "delete", &path(a), "") {
                        Ok(Fs::Done(_)) => {}
                        Ok(Fs::Node) => {
                            let src: String = files
                                .iter()
                                .map(|a| format!("{} file- ", aslit(&path(a))))
                                .collect();
                            return Ok(BOut::Script(src));
                        }
                        Err(e) => {
                            r.err.push_str(&format!("rm: {e}\n"));
                            r.status = 1;
                        }
                    }
                }
                Ok(BOut::Res(r))
            }
            "echo" => {
                let (nl, rest) = match args.first() {
                    Some(&"-n") => (false, &args[1..]),
                    _ => (true, &args[..]),
                };
                let mut t = rest.join(" ");
                if nl {
                    t.push('\n');
                }
                ok(t)
            }
            "true" => ok(String::new()),
            // 展开出错（见 build_stage）
            "\u{0}error" => Err(args.join(" ")),
            "printf" => {
                let fmt = args
                    .first()
                    .ok_or("printf: usage: printf format [arguments]")?;
                ok(crate::shexp::printf(fmt, &args[1..])?)
            }
            "test" | "[" => {
                let a: Vec<&str> = if name == "[" {
                    match args.split_last() {
                        Some((&"]", rest)) => rest.to_vec(),
                        _ => return Err("[: missing `]'".into()),
                    }
                } else {
                    args.clone()
                };
                // 文件测试：控制面上的卷（卷在节点本地磁盘上时当作不存在）
                let stat = |p: &str| -> Option<(bool, usize)> {
                    let p = path(p);
                    match self.fs(st, "read", &p, "") {
                        Ok(Fs::Done(t)) => return Some((false, t.len())),
                        _ => {}
                    }
                    match self.fs(st, "list", &p, "") {
                        Ok(Fs::Done(_)) => Some((true, 0)),
                        _ => None,
                    }
                };
                match crate::shexp::test(&a, &stat) {
                    Ok(true) => ok(String::new()),
                    Ok(false) => Ok(BOut::Res(Res {
                        status: 1,
                        ..Res::default()
                    })),
                    Err(e) => Err(e),
                }
            }
            "false" => Ok(BOut::Res(Res {
                status: 1,
                ..Res::default()
            })),
            "sleep" => {
                let a = args.first().ok_or("sleep: missing operand")?;
                let d = parse_duration(a)
                    .ok_or_else(|| format!("sleep: invalid time interval '{a}'"))?;
                Ok(BOut::Sleep(d))
            }
            "env" => {
                if !args.is_empty() {
                    return Err(
                        "env: running a command is not supported (write NAME=value command)".into(),
                    );
                }
                ok(self
                    .vars
                    .iter()
                    .filter(|(_, v)| v.exported)
                    .map(|(k, v)| format!("{k}={}\n", v.val))
                    .collect())
            }
            "set" => {
                if !args.is_empty() {
                    return Err("set: options are not supported".into());
                }
                ok(self
                    .vars
                    .iter()
                    .map(|(k, v)| format!("{k}={}\n", quote(&v.val)))
                    .collect())
            }
            "export" => {
                let (f, names) = flags("np")?;
                if names.is_empty() {
                    return ok(self
                        .vars
                        .iter()
                        .filter(|(_, v)| v.exported)
                        .map(|(k, v)| format!("export {k}={}\n", quote(&v.val)))
                        .collect());
                }
                for a in names {
                    let (k, v) = match a.split_once('=') {
                        Some((k, v)) => (k, Some(v)),
                        None => (a, None),
                    };
                    let valid = k.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
                        && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
                    if !valid {
                        return Err(format!("export: `{a}': not a valid identifier"));
                    }
                    if sub {
                        continue;
                    }
                    if let Some(v) = v {
                        self.set_var(k, v);
                    }
                    let var = self.vars.entry(k.to_string()).or_insert(Var {
                        val: String::new(),
                        exported: false,
                    });
                    var.exported = !f.contains('n');
                }
                ok(String::new())
            }
            "unset" => {
                let (_, names) = flags("vf")?;
                if !sub {
                    for n in names {
                        self.vars.remove(n);
                    }
                }
                ok(String::new())
            }
            "hostname" => ok(format!("{}\n", self.pod)),
            "whoami" => {
                let s = st.lock().unwrap();
                let sa = s
                    .find_pod(&self.ns, &self.pod)
                    .and_then(|id| s.tasks.get(&id))
                    .and_then(|t| t.spec.service_account.clone())
                    .unwrap_or_else(|| "default".into());
                ok(format!("system:serviceaccount:{}:{sa}\n", self.ns))
            }
            "uname" => {
                let s = st.lock().unwrap();
                let node = s
                    .find_pod(&self.ns, &self.pod)
                    .and_then(|id| s.tasks.get(&id))
                    .and_then(|t| t.node.clone())
                    .unwrap_or_default();
                let kind = s
                    .nodes
                    .get(&node)
                    .map(|n| format!("virt={} {}", n.virt, n.version))
                    .unwrap_or_default();
                ok(if args.first() == Some(&"-a") {
                    format!("AgentKernel {node} {kind} x86_64 AgentScript\n")
                } else {
                    "AgentKernel\n".into()
                })
            }
            "grep" => {
                let (f, rest) = flags("vicnqFE")?;
                let (pat, files) = rest.split_first().ok_or("grep: missing pattern")?;
                let text = self.filter_input(st, "grep", files, input)?;
                let icase = f.contains('i');
                let re = if f.contains('F') {
                    None
                } else {
                    let p = if icase {
                        format!("(?i){pat}")
                    } else {
                        pat.to_string()
                    };
                    Some(crate::regex::Regex::new(&p).map_err(|e| format!("grep: {e}"))?)
                };
                let needle = pat.to_lowercase();
                let mut out = String::new();
                let mut n = 0;
                for (i, line) in text.lines().enumerate() {
                    let hit = match &re {
                        Some(r) => r.is_match(line).map_err(|e| format!("grep: {e}"))?,
                        None if icase => line.to_lowercase().contains(&needle),
                        None => line.contains(pat),
                    };
                    if hit != f.contains('v') {
                        n += 1;
                        if f.contains('n') {
                            out.push_str(&format!("{}:", i + 1));
                        }
                        out.push_str(line);
                        out.push('\n');
                    }
                }
                if f.contains('c') {
                    out = format!("{n}\n");
                }
                if f.contains('q') {
                    out.clear();
                }
                Ok(BOut::Res(Res {
                    out,
                    status: i32::from(n == 0),
                    ..Res::default()
                }))
            }
            "wc" => {
                let (f, files) = flags("lwc")?;
                let text = self.filter_input(st, "wc", &files, input)?;
                let counts = [
                    ('l', text.matches('\n').count()),
                    ('w', text.split_whitespace().count()),
                    ('c', text.len()),
                ];
                let cols: Vec<usize> = counts
                    .iter()
                    .filter(|(c, _)| f.is_empty() || f.contains(*c))
                    .map(|(_, n)| *n)
                    .collect();
                ok(if cols.len() == 1 {
                    format!("{}\n", cols[0])
                } else {
                    cols.iter()
                        .map(|n| format!("{n:>7}"))
                        .collect::<Vec<_>>()
                        .join(" ")
                        + "\n"
                })
            }
            "head" | "tail" => {
                // -n N、-nN、-N
                let mut n = 10usize;
                let mut files = Vec::new();
                let mut i = 0;
                while i < args.len() {
                    let a = args[i];
                    if a == "-n" {
                        i += 1;
                        n = args
                            .get(i)
                            .and_then(|v| v.parse().ok())
                            .ok_or_else(|| format!("{name}: -n needs a number"))?;
                    } else if let Some(v) = a
                        .strip_prefix("-n")
                        .or_else(|| a.strip_prefix('-'))
                        .filter(|v| !v.is_empty())
                    {
                        n = v
                            .parse()
                            .map_err(|_| format!("{name}: {a}: invalid number of lines"))?;
                    } else {
                        files.push(a);
                    }
                    i += 1;
                }
                let text = self.filter_input(st, name, &files, input)?;
                let lines: Vec<&str> = text.lines().collect();
                let pick = if name == "head" {
                    &lines[..n.min(lines.len())]
                } else {
                    &lines[lines.len().saturating_sub(n)..]
                };
                ok(pick.iter().map(|l| format!("{l}\n")).collect())
            }
            "sort" => {
                let (f, files) = flags("rnu")?;
                let text = self.filter_input(st, "sort", &files, input)?;
                let mut lines: Vec<&str> = text.lines().collect();
                if f.contains('n') {
                    let key = |l: &str| -> f64 {
                        let t = l.trim_start();
                        let end = t
                            .char_indices()
                            .find(|(i, c)| {
                                !(c.is_ascii_digit() || *c == '.' || (*i == 0 && *c == '-'))
                            })
                            .map_or(t.len(), |(i, _)| i);
                        t[..end].parse().unwrap_or(0.0)
                    };
                    lines.sort_by(|a, b| key(a).total_cmp(&key(b)).then(a.cmp(b)));
                } else {
                    lines.sort();
                }
                if f.contains('r') {
                    lines.reverse();
                }
                if f.contains('u') {
                    lines.dedup();
                }
                ok(lines.iter().map(|l| format!("{l}\n")).collect())
            }
            "uniq" => {
                let (f, files) = flags("c")?;
                let text = self.filter_input(st, "uniq", &files, input)?;
                let mut out = String::new();
                let mut it = text.lines().peekable();
                while let Some(l) = it.next() {
                    let mut n = 1;
                    while it.peek() == Some(&l) {
                        it.next();
                        n += 1;
                    }
                    if f.contains('c') {
                        out.push_str(&format!("{n:>7} {l}\n"));
                    } else {
                        out.push_str(&format!("{l}\n"));
                    }
                }
                ok(out)
            }
            "tee" => {
                let (f, files) = flags("a")?;
                let text =
                    input.ok_or("tee: reading the terminal is not supported; pipe something in")?;
                Ok(BOut::Res(Res {
                    out: text.to_string(),
                    writes: files
                        .iter()
                        .map(|p| (path(p), f.contains('a'), text.to_string()))
                        .collect(),
                    ..Res::default()
                }))
            }
            "jobs" => {
                let (f, _) = flags("lp")?;
                let mut keys: Vec<(u32, u64)> = self
                    .jobs
                    .iter()
                    .filter(|(_, j)| j.num > 0)
                    .map(|(k, j)| (j.num, *k))
                    .collect();
                keys.sort();
                let mut out = String::new();
                for (_, k) in keys {
                    let j = &self.jobs[&k];
                    if f.contains('p') {
                        out.push_str(&format!("{}\n", j.pid));
                    } else {
                        out.push_str(&self.job_line(k, j, f.contains('l')));
                        out.push('\n');
                    }
                    // 列出来就算报告过了
                    let j = self.jobs.get_mut(&k).unwrap();
                    j.report = false;
                    if j.state == JState::Done {
                        self.reap(k);
                    }
                }
                ok(out)
            }
            "fg" | "bg" => {
                if sub {
                    return Err(format!(
                        "{name}: no job control in a pipeline or background job"
                    ));
                }
                let k = self
                    .job_ref(args.first().copied())
                    .map_err(|e| format!("{name}: {e}"))?;
                let mut j = self.jobs.remove(&k).unwrap();
                if j.state == JState::Done {
                    self.jobs.insert(k, j);
                    return Err(format!("{name}: job has terminated"));
                }
                if name == "bg" && j.state == JState::Running && j.bg {
                    let n = j.num;
                    self.jobs.insert(k, j);
                    return Ok(BOut::Res(Res {
                        err: format!("bg: job {n} already in background\n"),
                        ..Res::default()
                    }));
                }
                self.resume(st, &mut j);
                j.report = false;
                let text = j.text.clone();
                let num = j.num;
                if name == "fg" {
                    j.bg = false;
                    self.recent.retain(|x| *x != k);
                    self.jobs.insert(k, j);
                    self.out.push(Out::Fg(format!("{text}\n"), None));
                    Ok(BOut::Fg(k))
                } else {
                    j.bg = true;
                    self.touch(k);
                    self.jobs.insert(k, j);
                    ok(format!("[{num}]{} {text} &\n", self.mark(k)))
                }
            }
            "kill" => {
                let mut sig = 15;
                let mut targets = Vec::new();
                let mut i = 0;
                while i < args.len() {
                    let a = args[i];
                    if a == "-l" {
                        return ok(SIGNALS
                            .iter()
                            .map(|(n, k)| format!("{k}) SIG{n}\n"))
                            .collect());
                    }
                    let s = if a == "-s" {
                        i += 1;
                        Some(*args.get(i).ok_or("kill: -s needs a signal name")?)
                    } else if targets.is_empty() && a.starts_with('-') && a.len() > 1 {
                        Some(&a[1..])
                    } else {
                        None
                    };
                    match s {
                        Some(s) => {
                            let s = s.strip_prefix("SIG").unwrap_or(s);
                            sig = SIGNALS
                                .iter()
                                .find(|(n, k)| n.eq_ignore_ascii_case(s) || k.to_string() == s)
                                .map(|(_, k)| *k)
                                .ok_or_else(|| {
                                    format!("kill: {s}: invalid signal specification")
                                })?;
                        }
                        None => targets.push(a),
                    }
                    i += 1;
                }
                if targets.is_empty() {
                    return Err("kill: usage: kill [-s sigspec | -signum] %job | pid ...".into());
                }
                let mut r = Res::default();
                for t in targets {
                    let k = if t.starts_with('%') {
                        self.job_ref(Some(t))
                    } else {
                        t.parse::<u32>()
                            .ok()
                            .and_then(|p| {
                                self.jobs.iter().find(|(_, j)| j.pid == p).map(|(k, _)| *k)
                            })
                            .ok_or_else(|| format!("({t}) - no such process"))
                    };
                    let k = match k {
                        Ok(k) => k,
                        Err(e) => {
                            r.err.push_str(&format!("kill: {e}\n"));
                            r.status = 1;
                            continue;
                        }
                    };
                    let mut j = self.jobs.remove(&k).unwrap();
                    match sig {
                        _ if j.state == JState::Done => {}
                        19 | 20 => {
                            self.stop_job(st, k, &mut j, "");
                            j.report = self.tty;
                        }
                        18 => {
                            self.resume(st, &mut j);
                            j.bg = true;
                        }
                        s => {
                            kill_job(st, &mut j, s);
                            j.bg = true;
                            j.report = self.tty;
                        }
                    }
                    self.jobs.insert(k, j);
                }
                Ok(BOut::Res(r))
            }
            "wait" => {
                if args.is_empty() {
                    // 不带参数：等所有的，退出码是 0
                    return Ok(BOut::Wait(self.jobs.keys().copied().collect(), true));
                }
                let mut keys = Vec::new();
                for a in &args {
                    keys.push(self.job_ref(Some(a)).map_err(|e| format!("wait: {e}"))?);
                }
                Ok(BOut::Wait(keys, false))
            }
            _ => Err(format!("{name}: not implemented")),
        }
    }
}

const HELP: &str = "\
This is the agent-kernel shell. Lines that are not built-in commands run as AgentScript
in this pod (same ServiceAccount, env, capabilities and volumes), for example:
  \"hello\" emit          node emit          \"GREETING\" env@ emit
Shell syntax: a | b   a ; b   a && b   a || b   ! a   a &   X=1   $X ${X} $? $!
  ${X:-dflt} ${X:+alt} ${X:?msg} ${#X} ${X#pat} ${X%pat} ${X:1:2}   $((N + 1))   ~
  'single' \"double $X\" \\x   < FILE   > FILE   >> FILE (on built-in commands)
  Pipeline stages run one after another; AgentScript reads its input with stdin@.
Built-in commands:
  ls [dir]   cat [FILE…]   echo [-n] TEXT   rm FILE…   cd [dir|-]   pwd   tee [-a] FILE…
  grep [-vicnqF] PAT   wc [-lwc]   head|tail [-n N]   sort [-rnu]   uniq [-c]
  env   export [NAME[=V]…]   unset NAME…   set   true   false   sleep SECS
  test EXPR   [ EXPR ]   printf FORMAT [ARG…]
  jobs [-lp]   fg [%n]   bg [%n]   kill [-SIG] %n|pid   wait [%n…]
  hostname   whoami   uname [-a]   history   clear   help   exit [code]
Keys: arrows and Home/End edit the line, Up/Down walk the history, Tab completes,
Ctrl-C stops the foreground job, Ctrl-Z suspends it, Ctrl-D on an empty line exits.
";

/// 跑一个 shell 会话，直到 exit、空行上的 Ctrl-D、stdin 结束或客户端断开。
pub fn run<S: Read + Write>(
    stream: &mut S,
    st: &Shared,
    ns: &str,
    name: &str,
    tty: bool,
    stdin: bool,
) -> std::io::Result<()> {
    let _short = ShortReads::on();
    let mut frames = Frames { buf: Vec::new() };
    let mut pty = Pty::new();
    pty.words = words();
    let mut sh = Sh::new(st, ns, name, tty);
    let mut pipe_buf: Vec<u8> = Vec::new();
    let mut stdin_eof = !stdin;
    let mut last_input = Instant::now();
    let mut last_ping = Instant::now();
    // 写到终端：普通模式 \n → \r\n，并记下当前行（重画用）
    let write_out = |stream: &mut S, pty: &mut Pty, text: &str| -> std::io::Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        let bytes = if tty {
            pty.after_output(text);
            pty.output(text)
        } else {
            text.as_bytes().to_vec()
        };
        for c in bytes.chunks(32 * 1024) {
            stream.write_all(&chan(1, c))?;
        }
        Ok(())
    };
    let flush = |stream: &mut S, pty: &mut Pty, sh: &mut Sh| -> std::io::Result<()> {
        for o in std::mem::take(&mut sh.out) {
            match o {
                Out::Fg(text, raw) => {
                    if let Some(r) = raw {
                        pty.raw = r;
                    }
                    write_out(stream, pty, &text)?;
                }
                Out::Bg(text) => {
                    let bytes = if tty {
                        pty.print_above(&text)
                    } else {
                        text.into_bytes()
                    };
                    for c in bytes.chunks(32 * 1024) {
                        stream.write_all(&chan(1, c))?;
                    }
                }
                Out::Clear => {
                    stream.write_all(&chan(1, b"\x1b[H\x1b[2J"))?;
                    pty.prompt.clear();
                }
            }
        }
        Ok(())
    };
    if tty {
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
        write_out(stream, &mut pty, &banner)?;
        let p = sh.prompt();
        write_out(stream, &mut pty, &p)?;
    }
    loop {
        // 客户端发来的
        let got = match frames.poll(stream) {
            Ok(f) => f,
            Err(_) => {
                sh.kill_all(st);
                return Ok(());
            }
        };
        let mut echo = Vec::new();
        let mut evs: Vec<Ev> = Vec::new();
        for (op, p) in got {
            match op {
                8 => {
                    sh.kill_all(st);
                    let _ = stream.write_all(&frame(8, &1000u16.to_be_bytes()));
                    return Ok(());
                }
                9 => stream.write_all(&frame(10, &p))?,
                1 | 2 => match p.split_first() {
                    Some((0, data)) => {
                        last_input = Instant::now();
                        if tty {
                            if let Some(id) = sh.focus_pod() {
                                crate::exec::sync_pty(st, id, &mut pty);
                            } else {
                                pty.raw = false;
                                pty.noecho = false;
                            }
                            evs.extend(pty.feed(data, &mut echo));
                        } else {
                            pipe_buf.extend_from_slice(data);
                            while let Some(k) = pipe_buf.iter().position(|b| *b == b'\n') {
                                let l: Vec<u8> = pipe_buf.drain(..=k).collect();
                                let l = String::from_utf8_lossy(&l).trim_end().to_string();
                                evs.push(Ev::Line(l));
                            }
                        }
                    }
                    Some((255, rest)) if rest.first() == Some(&0) => {
                        if !pipe_buf.is_empty() {
                            let l = String::from_utf8_lossy(&std::mem::take(&mut pipe_buf))
                                .trim_end()
                                .to_string();
                            evs.push(Ev::Line(l));
                        }
                        stdin_eof = true;
                    }
                    Some((4, data)) => {
                        if let Some((w, h)) = crate::exec::parse_resize(data) {
                            pty.cols = w;
                            pty.rows = h;
                            sh.cols = w;
                            sh.rows = h;
                            let mut s = st.lock().unwrap();
                            for j in sh.jobs.values() {
                                if let Some(id) = j.tty_pod() {
                                    crate::stdio::resize(&mut s, id, w, h);
                                }
                            }
                        }
                    }
                    _ => {}
                },
                _ => {}
            }
        }
        // 按键的结果
        for ev in evs {
            let pod = sh.focus_pod();
            match ev {
                // 前台命令在读终端：输入交给它
                Ev::Line(l) if tty && pod.is_some() => {
                    let mut l = l.into_bytes();
                    l.push(b'\n');
                    crate::stdio::push(&mut st.lock().unwrap(), pod.unwrap(), &l);
                }
                // 前台在忙、不读终端：提前敲的命令
                Ev::Line(l) => sh.queue.push((l, tty && sh.fg.is_some())),
                Ev::Raw(b) => {
                    if let Some(id) = pod {
                        crate::stdio::push(&mut st.lock().unwrap(), id, &b);
                    }
                }
                Ev::Eof => {
                    if let Some(id) = pod {
                        crate::stdio::close(&mut st.lock().unwrap(), id);
                    } else if sh.fg.is_none() {
                        if let Some(w) = sh.live_jobs().filter(|_| !sh.exit_warned) {
                            sh.exit_warned = true;
                            sh.out.push(Out::Fg(w.into(), None));
                            sh.need_prompt = true;
                        } else {
                            sh.out.push(Out::Fg("exit\n".into(), None));
                            sh.exit = Some(sh.status as i64);
                        }
                    }
                }
                Ev::Intr => sh.interrupt(st),
                Ev::Susp => sh.suspend(st, &mut pty, &mut echo),
            }
        }
        if !echo.is_empty() {
            stream.write_all(&chan(1, &echo))?;
        }
        sh.pump(st, pty.history());
        // 前台命令在读终端：终端的模式跟着它（tty!、key@）
        if tty {
            if let Some(id) = sh.focus_pod() {
                crate::exec::sync_pty(st, id, &mut pty);
            }
        }
        flush(stream, &mut pty, &mut sh)?;
        stream.flush()?;
        // 结束：exit、管道输入读完且命令（包括后台作业）都跑完
        let drained = !tty
            && stdin_eof
            && sh.queue.is_empty()
            && sh.items.is_empty()
            && sh.fg.is_none()
            && !sh.jobs.values().any(|j| j.state == JState::Running);
        if let Some(code) = sh.exit.or(drained.then_some(sh.status as i64)) {
            sh.kill_all(st);
            return finish_code(stream, code, "", tty);
        }
        if sh.fg.is_none()
            && !sh.jobs.values().any(|j| j.state == JState::Running)
            && last_input.elapsed() > IDLE
        {
            sh.kill_all(st);
            write_out(stream, &mut pty, "\nidle for 30 minutes; logging out\n")?;
            return finish_code(stream, 0, "", tty);
        }
        if last_ping.elapsed() > Duration::from_secs(15) {
            stream.write_all(&frame(9, b""))?;
            last_ping = Instant::now();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{Mount, VolSource, Volume};

    /// 一个 Pod：/data 是 emptyDir（在控制面上），/host 是 hostPath（在节点上）；没有节点。
    fn state() -> Shared {
        let st: Shared = std::sync::Arc::new(std::sync::Mutex::new(crate::state::State::default()));
        let vol = |n: &str, source| Volume {
            name: n.into(),
            source,
        };
        let mnt = |n: &str, p: &str| Mount {
            volume: n.into(),
            path: p.into(),
            read_only: false,
        };
        st.lock()
            .unwrap()
            .create_pod(
                crate::state::Meta {
                    name: "p".into(),
                    namespace: "default".into(),
                    ..Default::default()
                },
                crate::state::TaskSpec {
                    src: "\"up\" emit".into(),
                    fuel: 10,
                    volumes: vec![
                        vol("d", VolSource::EmptyDir { size_limit: None }),
                        vol(
                            "h",
                            VolSource::HostPath {
                                path: "/tmp/h".into(),
                            },
                        ),
                    ],
                    mounts: vec![mnt("d", "/data"), mnt("h", "/host")],
                    ..Default::default()
                },
            )
            .unwrap();
        st
    }

    fn shell(st: &Shared) -> Sh {
        let mut sh = Sh::new(st, "default", "p", true);
        sh.cwd = "/data".into();
        sh
    }

    /// 写到终端的东西，提示符写成 `$ `。
    fn out(sh: &mut Sh) -> String {
        let p = sh.prompt();
        std::mem::take(&mut sh.out)
            .into_iter()
            .map(|o| match o {
                Out::Fg(t, _) | Out::Bg(t) => t,
                Out::Clear => "<clear>".into(),
            })
            .collect::<String>()
            .replace(&p, "$ ")
            .replace("\x1b[1;31mp\x1b[0m:\x1b[1;34m/data\x1b[0m$ ", "$ ")
            .replace("\x1b[1;32mp\x1b[0m:\x1b[1;34m/data\x1b[0m$ ", "$ ")
            .replace("\x1b[1;31mp\x1b[0m:\x1b[1;34m/\x1b[0m$ ", "$ ")
            .replace("\x1b[1;32mp\x1b[0m:\x1b[1;34m/\x1b[0m$ ", "$ ")
    }

    /// 跑一行，返回写到终端的东西。
    fn line(sh: &mut Sh, st: &Shared, l: &str) -> String {
        sh.queue.push((l.into(), false));
        tick(sh, st)
    }

    fn tick(sh: &mut Sh, st: &Shared) -> String {
        sh.pump(st, &["one".into(), "two".into()]);
        out(sh)
    }

    #[test]
    fn paths_and_builtins() {
        assert_eq!(resolve("/a/b", "../c/./d"), "/a/c/d");
        assert_eq!(resolve("/a", "/x"), "/x");
        assert_eq!(resolve("/", ".."), "/");
        let st = state();
        let mut sh = shell(&st);
        // 根目录下面是卷的挂载点；没挂卷的目录直接说没有
        assert_eq!(line(&mut sh, &st, "ls /"), "data/\nhost/\n$ ");
        assert!(line(&mut sh, &st, "ls /etc").contains("ls: /etc: no volume is mounted here"));
        assert_eq!(sh.status, 1);
        // 控制面上的卷：直接读写
        assert_eq!(
            line(&mut sh, &st, "echo hi > f; echo \"more  text\" >> f; cat f"),
            "hi\nmore  text\n$ "
        );
        assert_eq!(
            line(&mut sh, &st, "cat f | tee g | wc -l; cat g | head -n 1"),
            "2\nhi\n$ "
        );
        assert_eq!(line(&mut sh, &st, "ls"), "f\ng\n$ ");
        assert_eq!(line(&mut sh, &st, "grep -n more < f"), "2:more  text\n$ ");
        assert_eq!(line(&mut sh, &st, "echo new >> new; cat new"), "new\n$ ");
        assert_eq!(line(&mut sh, &st, "rm f new; ls"), "g\n$ ");
        assert!(line(&mut sh, &st, "cat f").contains("cat: /data/f: no such file"));
        assert!(line(&mut sh, &st, "wc -l < f && echo no").contains("sh: /data/f: no such file"));
        assert_eq!(sh.status, 1);
        assert!(line(&mut sh, &st, "echo x > /nowhere/f").contains("no volume is mounted"));
        // 节点本地磁盘上的卷：交给 AgentScript 到节点上做（这里没有节点，起不来）
        assert!(line(&mut sh, &st, "cat /host/a").contains("pod has no node"));
        assert!(line(&mut sh, &st, "echo x > /host/a").contains("pod has no node"));
        // 别的内置命令
        assert_eq!(line(&mut sh, &st, "cd .."), "$ ");
        assert_eq!(sh.cwd, "/");
        assert_eq!(line(&mut sh, &st, "pwd; cd /x/y; cd -"), "/\n/\n$ ");
        assert_eq!(line(&mut sh, &st, "history | tail -n 1"), "    2  two\n$ ");
        assert_eq!(line(&mut sh, &st, "  # comment"), "$ ");
        assert_eq!(line(&mut sh, &st, "echo 'a  b' | wc -c"), "5\n$ ");
        assert!(line(&mut sh, &st, "echo a | | b").contains("syntax error"));
        assert_eq!(sh.status, 2);
        assert!(sh.prompt().contains("p\x1b[0m:\x1b[1;34m/"));
        assert_eq!(line(&mut sh, &st, "clear"), "<clear>$ ");
        assert_eq!(
            line(&mut sh, &st, "hostname; whoami"),
            "p\nsystem:serviceaccount:default:default\n$ "
        );
        // exit 的退出码；不带参数时是 $?
        line(&mut sh, &st, "false; exit");
        assert_eq!(sh.exit, Some(1));
    }

    #[test]
    fn expansions_test_and_printf() {
        let st = state();
        let mut sh = shell(&st);
        assert_eq!(
            line(
                &mut sh,
                &st,
                "F=report.tar.gz; N=4; echo ${F%%.*} ${F#*.} ${#F} ${U:-none} ${N:+set} $((N * 3 + 1)) ${F:0:6}"
            ),
            "report tar.gz 13 none set 13 report\n$ "
        );
        assert_eq!(
            line(
                &mut sh,
                &st,
                "[ $N -gt 3 ] && echo big; test -z \"$U\" || echo no; [ a = b ]; echo $?"
            ),
            "big\n1\n$ "
        );
        assert_eq!(
            line(&mut sh, &st, "printf '%s=%03d\\n' a 7 b 42 | cat"),
            "a=007\nb=042\n$ "
        );
        assert_eq!(
            line(
                &mut sh,
                &st,
                "echo ${U:?is required}; echo $? $((1 / 0)); echo after"
            ),
            "sh: U: is required\nsh: division by 0\nafter\n$ "
        );
        assert_eq!(
            line(&mut sh, &st, "HOME=/data; echo ~ ~/x '~'"),
            "/data /data/x ~\n$ "
        );
        assert_eq!(line(&mut sh, &st, "[ 1 -lt 2"), "[: missing `]'\n$ ");
    }

    #[test]
    fn lists_variables_and_pipes() {
        let st = state();
        let mut sh = shell(&st);
        assert_eq!(
            line(
                &mut sh,
                &st,
                "true && echo yes || echo no; false && echo yes || echo no"
            ),
            "yes\nno\n$ "
        );
        assert_eq!(
            line(&mut sh, &st, "false; echo $?; ! false; echo $?"),
            "1\n0\n$ "
        );
        assert_eq!(
            line(&mut sh, &st, "false || echo \"or $?\" && echo $?"),
            "or 1\n0\n$ "
        );
        assert_eq!(
            line(
                &mut sh,
                &st,
                "X='a  b'; echo $X \"$X\" '$X' ${X}c; Y=$X; echo \"[$Y]\""
            ),
            "a b a  b $X a bc\n[a  b]\n$ "
        );
        // 变量在跑到这条命令时才展开
        assert_eq!(line(&mut sh, &st, "N=1; echo $N; N=2; echo $N"), "1\n2\n$ ");
        // export / env / unset：只有 export 的进 env，传给 AgentScript 的是改过的
        line(&mut sh, &st, "export GREETING=hi Z; LOCAL=1");
        let env = line(&mut sh, &st, "env");
        assert!(
            env.contains("GREETING=hi\n") && env.contains("POD_NAME=p\n") && !env.contains("LOCAL"),
            "{env}"
        );
        let e = sh.export_env();
        assert!(
            e.contains(&("GREETING".into(), "hi".into())) && e.contains(&("Z".into(), "".into()))
        );
        assert!(!e.iter().any(|(k, _)| k == "POD_NAME" || k == "LOCAL"));
        line(&mut sh, &st, "export X='two words'");
        assert_eq!(sh.get("X"), "two words");
        line(&mut sh, &st, "unset POD_NAME GREETING");
        assert!(sh
            .export_env()
            .contains(&("POD_NAME".into(), String::new())));
        assert!(line(&mut sh, &st, "set").contains("LOCAL=1\n"));
        assert_eq!(line(&mut sh, &st, "export -p | grep Z"), "export Z=''\n$ ");
        // 管道里的内置命令
        assert_eq!(
            line(
                &mut sh,
                &st,
                "echo -n 'b\na\nb\nc' | sort | uniq -c | sort -rn | head -n 1"
            ),
            "      2 b\n$ "
        );
        assert_eq!(
            line(&mut sh, &st, "echo x | grep -c y; echo $?"),
            "0\n1\n$ "
        );
        assert_eq!(line(&mut sh, &st, "echo Abc | grep -i '^a.c$'"), "Abc\n$ ");
        assert_eq!(
            line(&mut sh, &st, "echo one two | wc"),
            "      1       2       8\n$ "
        );
        // 管道和后台里的 cd、赋值不改会话
        line(&mut sh, &st, "cd / | true; Q=1 | true");
        assert_eq!((sh.cwd.as_str(), sh.get("Q")), ("/data", String::new()));
        // 读终端的过滤命令
        assert!(line(&mut sh, &st, "grep x").contains("pipe something in"));
        // 重定向到 /dev/null
        assert_eq!(
            line(&mut sh, &st, "echo hidden > /dev/null; cat < /dev/null"),
            "$ "
        );
    }

    #[test]
    fn background_jobs_and_job_control() {
        let st = state();
        let mut sh = shell(&st);
        let mut pty = Pty::new();
        let mut echo = Vec::new();
        // 后台作业：作业号和“进程号”，jobs 列出来
        assert_eq!(line(&mut sh, &st, "sleep 30 &"), "[1] 1001\n$ ");
        assert_eq!(sh.get("!"), "1001");
        assert_eq!(
            line(&mut sh, &st, "sleep 0.05 && echo bg-done &"),
            "[2] 1002\n$ "
        );
        let o = line(&mut sh, &st, "jobs");
        assert!(
            o.contains("[1]-  Running                 sleep 30 &\n"),
            "{o}"
        );
        assert!(o.contains("[2]+  Running                 sleep 0.05 && echo bg-done &\n"));
        // 第二个作业跑完了：输出插在上方，下一个提示符之前报告 Done
        std::thread::sleep(Duration::from_millis(80));
        assert_eq!(tick(&mut sh, &st), "bg-done\n");
        let o = line(&mut sh, &st, "true");
        assert_eq!(
            o,
            "[2]+  Done                    sleep 0.05 && echo bg-done\n$ "
        );
        assert!(!line(&mut sh, &st, "jobs").contains("[2]"));
        // kill %1：下一个提示符之前报告 Terminated
        let o = line(&mut sh, &st, "kill %1; echo sent");
        assert_eq!(o, "sent\n[1]+  Terminated              sleep 30\n$ ");
        assert!(sh.jobs.is_empty());
        assert!(line(&mut sh, &st, "fg").contains("fg: no current job"));
        assert!(line(&mut sh, &st, "kill %7").contains("kill: %7: no such job"));
        // Ctrl-Z 挂起前台作业，bg 让它在后台接着跑，fg 拿回前台，Ctrl-C 停掉
        assert_eq!(line(&mut sh, &st, "sleep 30 && echo after"), "");
        assert!(sh.fg.is_some());
        sh.suspend(&st, &mut pty, &mut echo);
        assert_eq!(
            tick(&mut sh, &st),
            "[1]+  Stopped                 sleep 30 && echo after\n$ "
        );
        assert_eq!(sh.get("?"), "148");
        assert!(line(&mut sh, &st, "jobs").contains("[1]+  Stopped"));
        // 有挂起的作业时第一次 exit 只是警告
        assert!(line(&mut sh, &st, "exit").contains("There are stopped jobs."));
        assert!(sh.exit.is_none());
        assert_eq!(
            line(&mut sh, &st, "bg %1"),
            "[1]+ sleep 30 && echo after &\n$ "
        );
        assert!(line(&mut sh, &st, "jobs").contains("Running"));
        assert_eq!(line(&mut sh, &st, "fg"), "sleep 30 && echo after\n");
        assert!(sh.fg.is_some() && sh.focus() != sh.fg);
        sh.interrupt(&st);
        assert_eq!(tick(&mut sh, &st), "$ ");
        assert_eq!(sh.status, 130);
        assert!(sh.jobs.is_empty());
        // fg 一个挂起的 sleep：剩下的时间接着睡，然后跑与或链剩下的
        line(&mut sh, &st, "sleep 0.05 && echo woke");
        sh.suspend(&st, &mut pty, &mut echo);
        tick(&mut sh, &st);
        std::thread::sleep(Duration::from_millis(80));
        assert_eq!(tick(&mut sh, &st), "", "a stopped sleep does not finish");
        assert_eq!(line(&mut sh, &st, "fg %1"), "sleep 0.05 && echo woke\n");
        std::thread::sleep(Duration::from_millis(80));
        assert_eq!(tick(&mut sh, &st), "woke\n$ ");
        // wait 等后台作业
        line(&mut sh, &st, "sleep 0.05 &");
        assert_eq!(line(&mut sh, &st, "wait %1; echo waited $?"), "");
        std::thread::sleep(Duration::from_millis(80));
        let o = tick(&mut sh, &st);
        assert!(o.starts_with("waited 0\n[1]+  Done"), "{o:?}");
        // Ctrl-Z 对 wait 不起作用，Ctrl-C 停掉 wait 本身、不停后台作业
        line(&mut sh, &st, "sleep 30 &");
        line(&mut sh, &st, "wait");
        sh.suspend(&st, &mut pty, &mut echo);
        assert!(sh.fg.is_some());
        sh.interrupt(&st);
        tick(&mut sh, &st);
        assert_eq!(sh.status, 130);
        assert!(line(&mut sh, &st, "jobs").contains("Running"));
        // kill -STOP / -CONT / -9
        assert!(
            line(&mut sh, &st, "kill -STOP %1").contains("[1]+  Stopped                 sleep 30")
        );
        line(&mut sh, &st, "kill -s CONT %+");
        let o = line(&mut sh, &st, "jobs -l");
        assert!(
            o.starts_with(&format!("[1]+ {} Running", sh.get("!"))),
            "{o}"
        );
        let o = line(&mut sh, &st, "kill -9 $!");
        assert!(
            o.contains("[1]+  Killed                  sleep 30"),
            "{o:?}"
        );
        assert!(sh.jobs.is_empty());
    }
}
