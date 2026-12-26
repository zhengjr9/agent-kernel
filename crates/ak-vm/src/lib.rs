//! AgentScript —— 内核内置的沙箱虚拟机。
//!
//! 语言是一个很小的 Forth 方言：编译成字节码后在内核里解释执行，
//! 每条指令消耗燃料（fuel），栈深、调用深度、输出和字符串长度都有上限，
//! 任务只能调用它被授予（caps）的工具。任务和 AI Agent 的 Hook 都跑在这里。
//!
//! ```text
//! : sq dup * ;            \ 定义词
//! 5 sq .                  \ 输出 25
//! 10 0 do i . loop        \ 计数循环
//! "hello" " world" cat .  \ 字符串
//! "plan?" ask .           \ 调用 ask 工具（需要 caps=ask）
//! ```
#![no_std]
extern crate alloc;

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    Int(i64),
    Str(String),
}

impl Value {
    pub fn truthy(&self) -> bool {
        match self {
            Value::Int(n) => *n != 0,
            Value::Str(s) => !s.is_empty(),
        }
    }
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Value::Int(n) => write!(f, "{n}"),
            Value::Str(s) => f.write_str(s),
        }
    }
}

/// 宿主（内核 / 模拟节点）提供给脚本的工具。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tool {
    /// `node` ( -- name ) 当前节点名，无需授权
    Node,
    /// `clock` ( -- secs ) 节点运行秒数，无需授权
    Clock,
    /// `kv!` ( key val -- ) 写节点本地记忆，需要 caps=kv
    KvSet,
    /// `kv@` ( key -- val ) 读节点本地记忆，需要 caps=kv
    KvGet,
    /// `ask` ( prompt -- answer ) 向控制面的模型/Agent 提问，需要 caps=ask
    Ask,
    /// `notify` ( text -- ) 往集群事件流发一条事件，需要 caps=notify
    Notify,
    /// `env@` ( name -- value ) 读 Pod 的环境变量（来自 env / ConfigMap / Secret），无需授权
    Env,
    /// `call` ( service request -- response ) 调用集群里的另一个 Agent 服务，需要 caps=call
    Call,
    /// `api` ( method path body -- response ) 以 Pod 的 ServiceAccount 身份调用集群 API，需要 caps=api
    Api,
    /// `http` ( method url body -- response ) 经节点的网卡发 HTTP 请求，需要 caps=http
    Http,
    /// `tcp` ( addr data -- response ) 开一条 TCP 连接到 `主机:端口`，发出 data、关掉写方向，
    /// 读到对方关闭为止，返回读到的字节，需要 caps=tcp
    Tcp,
    /// `udp` ( addr data -- reply ) 发一个 UDP 数据报到 `主机:端口`，返回 3 秒内回来的第一个数据报，需要 caps=udp
    Udp,
    /// `file@` ( path -- content ) 读 Pod 挂载的卷里的文件，无需授权（只能访问挂载了卷的路径）
    FileGet,
    /// `file!` ( path content -- ) 写文件
    FilePut,
    /// `file-` ( path -- ) 删文件
    FileDel,
    /// `files` ( dir -- names ) 列目录，每行一个名字，子目录带 `/`
    Files,
    /// `stdin@` ( -- line ) 读一行标准输入（`kubectl exec -i` / `attach -i` 送进来的），带着行尾的换行；
    /// 输入结束时是空串。没有接 stdin 的 Pod 直接读到结束。无需授权
    Stdin,
    /// `key@` ( -- keys ) 读终端送来的按键：终端在原始模式（`"raw" tty!`）时一有按键就返回
    /// （方向键是 `ESC [ A` 这样的转义序列），普通模式时返回一整行。输入结束时是空串。无需授权
    Key,
    /// `tty!` ( mode -- ) 设终端模式：`raw`（按键逐个送来、不回显、Ctrl-C 也作为按键）、
    /// `cooked`（按行编辑，默认）、`noecho` / `echo`（按行编辑时回不回显，输密码用）。无需授权
    TtySet,
    /// `tty@` ( -- size ) 终端大小，`列x行`（比如 `120x40`）；没有终端时是 `80x24`。无需授权
    TtyGet,
    /// `chat` ( conv message -- reply ) 多轮对话：控制面按 Pod + 会话名保存历史，需要 caps=ask
    Chat,
    /// `chat-sys` ( conv system -- ) 设置会话的系统提示词，需要 caps=ask
    ChatSystem,
    /// `chat-reset` ( conv -- ) 清空会话历史，需要 caps=ask
    ChatReset,
    /// `agent` ( goal -- answer ) 让模型驱动：模型可以调用 Pod 声明的工具，直到给出答案，需要 caps=ask
    Agent,
}

impl Tool {
    pub fn name(self) -> &'static str {
        match self {
            Tool::Node => "node",
            Tool::Clock => "clock",
            Tool::KvSet => "kv!",
            Tool::KvGet => "kv@",
            Tool::Ask => "ask",
            Tool::Notify => "notify",
            Tool::Env => "env@",
            Tool::Call => "call",
            Tool::Api => "api",
            Tool::Http => "http",
            Tool::Tcp => "tcp",
            Tool::Udp => "udp",
            Tool::FileGet => "file@",
            Tool::FilePut => "file!",
            Tool::FileDel => "file-",
            Tool::Files => "files",
            Tool::Stdin => "stdin@",
            Tool::Key => "key@",
            Tool::TtySet => "tty!",
            Tool::TtyGet => "tty@",
            Tool::Chat => "chat",
            Tool::ChatSystem => "chat-sys",
            Tool::ChatReset => "chat-reset",
            Tool::Agent => "agent",
        }
    }
    /// 使用该工具需要的权限名；`None` 表示无需授权。
    pub fn cap(self) -> Option<&'static str> {
        match self {
            Tool::Node | Tool::Clock | Tool::Env => None,
            Tool::KvSet | Tool::KvGet => Some("kv"),
            Tool::Ask => Some("ask"),
            Tool::Notify => Some("notify"),
            Tool::Call => Some("call"),
            Tool::Api => Some("api"),
            Tool::Http => Some("http"),
            Tool::Tcp => Some("tcp"),
            Tool::Udp => Some("udp"),
            Tool::FileGet | Tool::FilePut | Tool::FileDel | Tool::Files | Tool::Stdin => None,
            Tool::Key | Tool::TtySet | Tool::TtyGet => None,
            Tool::Chat | Tool::ChatSystem | Tool::ChatReset | Tool::Agent => Some("ask"),
        }
    }
    fn arity(self) -> usize {
        match self {
            Tool::Node | Tool::Clock | Tool::Stdin | Tool::Key | Tool::TtyGet => 0,
            Tool::TtySet => 1,
            Tool::KvGet | Tool::Ask | Tool::Notify | Tool::Env => 1,
            Tool::KvSet | Tool::Call | Tool::Tcp | Tool::Udp => 2,
            Tool::Api | Tool::Http => 3,
            Tool::FileGet | Tool::FileDel | Tool::Files => 1,
            Tool::FilePut => 2,
            Tool::Chat | Tool::ChatSystem => 2,
            Tool::ChatReset | Tool::Agent => 1,
        }
    }
    pub fn from_word(w: &str) -> Option<Tool> {
        Some(match w {
            "node" => Tool::Node,
            "clock" => Tool::Clock,
            "kv!" => Tool::KvSet,
            "kv@" => Tool::KvGet,
            "ask" => Tool::Ask,
            "notify" => Tool::Notify,
            "env@" => Tool::Env,
            "call" => Tool::Call,
            "api" => Tool::Api,
            "http" => Tool::Http,
            "tcp" => Tool::Tcp,
            "udp" => Tool::Udp,
            "file@" => Tool::FileGet,
            "file!" => Tool::FilePut,
            "file-" => Tool::FileDel,
            "files" => Tool::Files,
            "stdin@" => Tool::Stdin,
            "key@" => Tool::Key,
            "tty!" => Tool::TtySet,
            "tty@" => Tool::TtyGet,
            "chat" => Tool::Chat,
            "chat-sys" => Tool::ChatSystem,
            "chat-reset" => Tool::ChatReset,
            "agent" => Tool::Agent,
            _ => return None,
        })
    }
}

pub trait Host {
    /// 执行一次工具调用。`args` 按压栈顺序排列。
    fn call(&mut self, tool: Tool, args: Vec<Value>) -> Result<Option<Value>, String>;
    /// 长任务执行期间每 [`TICK_EVERY`] 条指令调用一次，宿主可以借机发心跳。
    fn tick(&mut self) {}
    /// 宿主要求中止这次运行（比如控制面取消了任务）：返回原因，虚拟机在下一个 tick 停下。
    fn cancelled(&self) -> Option<String> {
        None
    }
    /// 程序到目前为止的全部输出（每次 tick 和每次调工具之前）：宿主可以把新的部分实时送出去。
    fn flush(&mut self, _out: &str) {}
}

pub const TICK_EVERY: u64 = 4096;

/// 什么工具都没有的宿主（用于测试或纯计算）。
pub struct NoHost;
impl Host for NoHost {
    fn call(&mut self, tool: Tool, _args: Vec<Value>) -> Result<Option<Value>, String> {
        Err(format!("tool {} unavailable", tool.name()))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Op {
    Lit(Value),
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Eq,
    Lt,
    Gt,
    Not,
    And,
    Or,
    Dup,
    Drop,
    Swap,
    Over,
    Rot,
    Emit,
    EmitSp,
    Cr,
    Cat,
    Len,
    ToNum,
    Jz(usize),
    Jmp(usize),
    Call(usize),
    Ret,
    Do,
    Loop(usize),
    I,
    Tool(Tool),
    Halt,
}

#[derive(Debug, Clone)]
pub struct Program {
    code: Vec<Op>,
    entry: usize,
    /// 程序实际用到的工具权限（排序去重），便于审计。
    pub uses: Vec<&'static str>,
}

impl Program {
    pub fn len(&self) -> usize {
        self.code.len()
    }
    pub fn is_empty(&self) -> bool {
        self.code.is_empty()
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub fuel: u64,
    pub max_stack: usize,
    pub max_rstack: usize,
    pub max_out: usize,
    pub max_str: usize,
    /// 内存上限（字节，0 表示不限）：栈上的值加上已输出的内容。对应 Pod 的 `limits.memory`。
    pub max_mem: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            fuel: 100_000,
            max_stack: 1024,
            max_rstack: 256,
            max_out: 64 * 1024,
            max_str: 4096,
            max_mem: 0,
        }
    }
}

/// 一个值占用的字节数（内存上限按它计）。
fn value_size(v: &Value) -> usize {
    match v {
        Value::Int(_) => 16,
        Value::Str(s) => 24 + s.len(),
    }
}

/// 超出 `limits.memory` 时的错误（控制面据此把 Pod 标成 OOMKilled）。
pub const OOM: &str = "memory limit exceeded (OOMKilled)";

/// 执行结果：无论成功失败都带回已产生的输出和消耗的燃料。
#[derive(Debug, Clone)]
pub struct Exec {
    pub result: Result<(), String>,
    pub out: String,
    pub fuel_used: u64,
    pub stack: Vec<Value>,
}

impl Exec {
    /// Hook 判定：成功且栈顶为真（或栈空）即放行。
    pub fn allows(&self) -> bool {
        self.result.is_ok() && self.stack.last().map(Value::truthy).unwrap_or(true)
    }
}

// ---------------------------------------------------------------- 词法

#[derive(Debug, PartialEq)]
enum Tok {
    Word(String),
    Str(String),
}

fn tokenize(src: &str) -> Result<Vec<Tok>, String> {
    let mut toks = Vec::new();
    let mut it = src.chars().peekable();
    while let Some(&c) = it.peek() {
        if c.is_whitespace() {
            it.next();
        } else if c == '"' {
            it.next();
            let mut s = String::new();
            loop {
                match it.next() {
                    None => return Err("unterminated string".into()),
                    Some('"') => break,
                    Some('\\') => match it.next() {
                        Some('n') => s.push('\n'),
                        Some('t') => s.push('\t'),
                        Some(o) => s.push(o),
                        None => return Err("unterminated string".into()),
                    },
                    Some(o) => s.push(o),
                }
            }
            toks.push(Tok::Str(s));
        } else {
            let mut w = String::new();
            while let Some(&c) = it.peek() {
                if c.is_whitespace() {
                    break;
                }
                w.push(c);
                it.next();
            }
            match w.as_str() {
                "\\" => {
                    // 行注释
                    for c in it.by_ref() {
                        if c == '\n' {
                            break;
                        }
                    }
                }
                "(" => {
                    // 块注释，直到 ')'
                    let mut closed = false;
                    for c in it.by_ref() {
                        if c == ')' {
                            closed = true;
                            break;
                        }
                    }
                    if !closed {
                        return Err("unterminated comment".into());
                    }
                }
                _ => toks.push(Tok::Word(w)),
            }
        }
    }
    Ok(toks)
}

// ---------------------------------------------------------------- 编译

enum Ctl {
    If(usize),
    Else(usize),
    Begin(usize),
    Do(usize),
}

/// 编译源码。`granted` 是任务被授予的权限，程序用到未授权的工具会在编译期被拒绝。
pub fn compile(src: &str, granted: &[&str]) -> Result<Program, String> {
    let toks = tokenize(src)?;
    let mut code: Vec<Op> = Vec::new();
    let mut words: BTreeMap<String, usize> = BTreeMap::new();
    let mut ctl: Vec<Ctl> = Vec::new();
    // 正在定义的词：(名字, 起始地址, 跳过定义体的 Jmp 位置, 定义开始时的控制栈深度)
    let mut defining: Option<(String, usize, usize, usize)> = None;
    let mut uses: Vec<&'static str> = Vec::new();
    let mut i = 0;
    while i < toks.len() {
        let t = &toks[i];
        i += 1;
        let w = match t {
            Tok::Str(s) => {
                code.push(Op::Lit(Value::Str(s.clone())));
                continue;
            }
            Tok::Word(w) => w.as_str(),
        };
        if let Ok(n) = w.parse::<i64>() {
            code.push(Op::Lit(Value::Int(n)));
            continue;
        }
        let op = match w {
            "+" => Op::Add,
            "-" => Op::Sub,
            "*" => Op::Mul,
            "/" => Op::Div,
            "mod" => Op::Mod,
            "=" => Op::Eq,
            "<" => Op::Lt,
            ">" => Op::Gt,
            "not" => Op::Not,
            "and" => Op::And,
            "or" => Op::Or,
            "dup" => Op::Dup,
            "drop" => Op::Drop,
            "swap" => Op::Swap,
            "over" => Op::Over,
            "rot" => Op::Rot,
            "emit" => Op::Emit,
            "." => Op::EmitSp,
            "cr" => Op::Cr,
            "cat" => Op::Cat,
            "len" => Op::Len,
            "num" => Op::ToNum,
            "i" => Op::I,
            ":" => {
                if defining.is_some() {
                    return Err("nested definition".into());
                }
                let name = match toks.get(i) {
                    Some(Tok::Word(n)) => n.clone(),
                    _ => return Err("expected name after ':'".into()),
                };
                i += 1;
                let jmp = code.len();
                code.push(Op::Jmp(0));
                defining = Some((name, code.len(), jmp, ctl.len()));
                continue;
            }
            ";" => {
                let (name, start, jmp, depth) = defining.take().ok_or("';' without ':'")?;
                if ctl.len() != depth {
                    return Err(format!("unbalanced control flow in '{name}'"));
                }
                code.push(Op::Ret);
                code[jmp] = Op::Jmp(code.len());
                words.insert(name, start);
                continue;
            }
            "recurse" => {
                let (_, start, _, _) = defining.as_ref().ok_or("'recurse' outside definition")?;
                Op::Call(*start)
            }
            "exit" => {
                if defining.is_some() {
                    Op::Ret
                } else {
                    Op::Halt
                }
            }
            "if" => {
                ctl.push(Ctl::If(code.len()));
                code.push(Op::Jz(0));
                continue;
            }
            "else" => {
                match ctl.pop() {
                    Some(Ctl::If(at)) => {
                        ctl.push(Ctl::Else(code.len()));
                        code.push(Op::Jmp(0));
                        code[at] = Op::Jz(code.len());
                    }
                    _ => return Err("'else' without 'if'".into()),
                }
                continue;
            }
            "then" => {
                match ctl.pop() {
                    Some(Ctl::If(at)) => code[at] = Op::Jz(code.len()),
                    Some(Ctl::Else(at)) => code[at] = Op::Jmp(code.len()),
                    _ => return Err("'then' without 'if'".into()),
                }
                continue;
            }
            "begin" => {
                ctl.push(Ctl::Begin(code.len()));
                continue;
            }
            "until" => {
                match ctl.pop() {
                    Some(Ctl::Begin(at)) => code.push(Op::Jz(at)),
                    _ => return Err("'until' without 'begin'".into()),
                }
                continue;
            }
            "do" => {
                code.push(Op::Do);
                ctl.push(Ctl::Do(code.len()));
                continue;
            }
            "loop" => {
                match ctl.pop() {
                    Some(Ctl::Do(at)) => code.push(Op::Loop(at)),
                    _ => return Err("'loop' without 'do'".into()),
                }
                continue;
            }
            _ => {
                if let Some(&addr) = words.get(w) {
                    Op::Call(addr)
                } else if let Some(tool) = Tool::from_word(w) {
                    if let Some(cap) = tool.cap() {
                        if !granted.contains(&cap) {
                            return Err(format!("capability denied: '{w}' needs cap '{cap}'"));
                        }
                        if !uses.contains(&cap) {
                            uses.push(cap);
                        }
                    }
                    Op::Tool(tool)
                } else {
                    return Err(format!("unknown word '{w}'"));
                }
            }
        };
        code.push(op);
    }
    if defining.is_some() {
        return Err("unterminated definition".into());
    }
    if !ctl.is_empty() {
        return Err("unbalanced control flow".into());
    }
    code.push(Op::Halt);
    uses.sort_unstable();
    // 入口：第一条不属于定义体的指令，即 0（定义体都被 Jmp 跳过）
    Ok(Program {
        code,
        entry: 0,
        uses,
    })
}

// ---------------------------------------------------------------- 执行

struct M<'a> {
    stack: Vec<Value>,
    rstack: Vec<usize>,
    loops: Vec<(i64, i64)>,
    out: String,
    lim: &'a Limits,
    mem: usize,
}

impl M<'_> {
    fn pop(&mut self) -> Result<Value, String> {
        let v = self
            .stack
            .pop()
            .ok_or_else(|| "stack underflow".to_string())?;
        self.mem -= value_size(&v);
        Ok(v)
    }
    fn charge(&mut self, n: usize) -> Result<(), String> {
        self.mem += n;
        if self.lim.max_mem > 0 && self.mem + self.out.len() > self.lim.max_mem {
            return Err(OOM.into());
        }
        Ok(())
    }
    fn pop_int(&mut self) -> Result<i64, String> {
        match self.pop()? {
            Value::Int(n) => Ok(n),
            Value::Str(_) => Err("expected integer, got string".into()),
        }
    }
    fn push(&mut self, v: Value) -> Result<(), String> {
        if self.stack.len() >= self.lim.max_stack {
            return Err("stack overflow".into());
        }
        if let Value::Str(s) = &v {
            if s.len() > self.lim.max_str {
                return Err("string too long".into());
            }
        }
        self.charge(value_size(&v))?;
        self.stack.push(v);
        Ok(())
    }
    fn write(&mut self, s: &str) -> Result<(), String> {
        if self.out.len() + s.len() > self.lim.max_out {
            return Err("output limit exceeded".into());
        }
        self.out.push_str(s);
        self.charge(0)
    }
    fn bin(&mut self, f: impl Fn(i64, i64) -> Result<i64, String>) -> Result<(), String> {
        let b = self.pop_int()?;
        let a = self.pop_int()?;
        self.push(Value::Int(f(a, b)?))
    }
}

const TOOL_FUEL: u64 = 10;

/// 运行程序。`init` 是初始栈（Hook 用它传入事件内容）。
pub fn run(p: &Program, init: Vec<Value>, lim: &Limits, host: &mut dyn Host) -> Exec {
    let mut m = M {
        stack: Vec::new(),
        rstack: Vec::new(),
        loops: Vec::new(),
        out: String::new(),
        lim,
        mem: 0,
    };
    let mut fuel_used = 0u64;
    let mut result = Ok(());
    for v in init {
        if let Err(e) = m.push(v) {
            result = Err(e);
        }
    }
    if result.is_ok() {
        result = exec(p, &mut m, &mut fuel_used, host);
    }
    Exec {
        result,
        out: m.out,
        fuel_used,
        stack: m.stack,
    }
}

fn exec(p: &Program, m: &mut M, fuel_used: &mut u64, host: &mut dyn Host) -> Result<(), String> {
    let mut pc = p.entry;
    loop {
        let op = p.code.get(pc).ok_or("pc out of range")?;
        *fuel_used += if matches!(op, Op::Tool(_)) {
            TOOL_FUEL
        } else {
            1
        };
        if *fuel_used > m.lim.fuel {
            return Err("out of fuel".into());
        }
        if *fuel_used % TICK_EVERY == 0 {
            host.flush(&m.out);
            host.tick();
            if let Some(why) = host.cancelled() {
                return Err(why);
            }
        }
        pc += 1;
        match op {
            Op::Lit(v) => m.push(v.clone())?,
            Op::Add => {
                let b = m.pop()?;
                let a = m.pop()?;
                match (a, b) {
                    (Value::Int(a), Value::Int(b)) => m.push(Value::Int(a.wrapping_add(b)))?,
                    _ => return Err("'+' needs integers (use 'cat' for strings)".into()),
                }
            }
            Op::Sub => m.bin(|a, b| Ok(a.wrapping_sub(b)))?,
            Op::Mul => m.bin(|a, b| Ok(a.wrapping_mul(b)))?,
            Op::Div => m.bin(|a, b| a.checked_div(b).ok_or_else(|| "division by zero".into()))?,
            Op::Mod => m.bin(|a, b| a.checked_rem(b).ok_or_else(|| "division by zero".into()))?,
            Op::Lt => m.bin(|a, b| Ok((a < b) as i64))?,
            Op::Gt => m.bin(|a, b| Ok((a > b) as i64))?,
            Op::And => m.bin(|a, b| Ok((a != 0 && b != 0) as i64))?,
            Op::Or => m.bin(|a, b| Ok((a != 0 || b != 0) as i64))?,
            Op::Eq => {
                let b = m.pop()?;
                let a = m.pop()?;
                m.push(Value::Int((a == b) as i64))?
            }
            Op::Not => {
                let a = m.pop()?;
                m.push(Value::Int(!a.truthy() as i64))?
            }
            Op::Dup => {
                let a = m.stack.last().cloned().ok_or("stack underflow")?;
                m.push(a)?
            }
            Op::Drop => {
                m.pop()?;
            }
            Op::Swap => {
                let b = m.pop()?;
                let a = m.pop()?;
                m.push(b)?;
                m.push(a)?
            }
            Op::Over => {
                let n = m.stack.len();
                if n < 2 {
                    return Err("stack underflow".into());
                }
                let a = m.stack[n - 2].clone();
                m.push(a)?
            }
            Op::Rot => {
                let n = m.stack.len();
                if n < 3 {
                    return Err("stack underflow".into());
                }
                let a = m.stack.remove(n - 3);
                m.stack.push(a)
            }
            Op::Emit => {
                let v = m.pop()?;
                m.write(&v.to_string())?
            }
            Op::EmitSp => {
                let v = m.pop()?;
                m.write(&v.to_string())?;
                m.write(" ")?
            }
            Op::Cr => m.write("\n")?,
            Op::Cat => {
                let b = m.pop()?;
                let a = m.pop()?;
                m.push(Value::Str(format!("{a}{b}")))?
            }
            Op::Len => {
                let a = m.pop()?;
                let n = match &a {
                    Value::Str(s) => s.chars().count() as i64,
                    Value::Int(n) => n.to_string().len() as i64,
                };
                m.push(Value::Int(n))?
            }
            Op::ToNum => {
                let n = match m.pop()? {
                    Value::Int(n) => n,
                    Value::Str(s) => s
                        .trim()
                        .parse()
                        .map_err(|_| format!("not a number: {s:?}"))?,
                };
                m.push(Value::Int(n))?
            }
            Op::Jz(t) => {
                if !m.pop()?.truthy() {
                    pc = *t;
                }
            }
            Op::Jmp(t) => pc = *t,
            Op::Call(t) => {
                if m.rstack.len() >= m.lim.max_rstack {
                    return Err("call depth exceeded".into());
                }
                m.rstack.push(pc);
                pc = *t;
            }
            Op::Ret => pc = m.rstack.pop().ok_or("return stack underflow")?,
            Op::Do => {
                let start = m.pop_int()?;
                let limit = m.pop_int()?;
                if m.loops.len() >= m.lim.max_rstack {
                    return Err("loop depth exceeded".into());
                }
                m.loops.push((start, limit));
                if start >= limit {
                    // 空循环：跳到对应 Loop 之后
                    let mut depth = 0usize;
                    let mut q = pc;
                    loop {
                        match p.code.get(q).ok_or("bad loop")? {
                            Op::Do => depth += 1,
                            Op::Loop(_) if depth == 0 => break,
                            Op::Loop(_) => depth -= 1,
                            _ => {}
                        }
                        q += 1;
                    }
                    m.loops.pop();
                    pc = q + 1;
                }
            }
            Op::Loop(t) => {
                let top = m.loops.last_mut().ok_or("'loop' without 'do'")?;
                top.0 += 1;
                if top.0 < top.1 {
                    pc = *t;
                } else {
                    m.loops.pop();
                }
            }
            Op::I => {
                let i = m.loops.last().ok_or("'i' outside loop")?.0;
                m.push(Value::Int(i))?
            }
            Op::Tool(t) => {
                let n = t.arity();
                if m.stack.len() < n {
                    return Err("stack underflow".into());
                }
                let args = m.stack.split_off(m.stack.len() - n);
                m.mem -= args.iter().map(value_size).sum::<usize>();
                // 工具可能要等（stdin、网络、模型）：先把已有的输出交给宿主
                host.flush(&m.out);
                if let Some(v) = host
                    .call(*t, args)
                    .map_err(|e| format!("{}: {e}", t.name()))?
                {
                    m.push(v)?;
                }
            }
            Op::Halt => return Ok(()),
        }
    }
}

/// 一步到位：编译并运行。
pub fn eval(
    src: &str,
    granted: &[&str],
    init: Vec<Value>,
    lim: &Limits,
    host: &mut dyn Host,
) -> Exec {
    match compile(src, granted) {
        Ok(p) => run(&p, init, lim, host),
        Err(e) => Exec {
            result: Err(format!("compile: {e}")),
            out: String::new(),
            fuel_used: 0,
            stack: Vec::new(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    fn out(src: &str) -> String {
        let e = eval(src, &[], vec![], &Limits::default(), &mut NoHost);
        assert!(e.result.is_ok(), "{:?}", e.result);
        e.out
    }

    #[test]
    fn arithmetic_and_words() {
        assert_eq!(out("1 2 + ."), "3 ");
        assert_eq!(out(": sq dup * ; 7 sq ."), "49 ");
        assert_eq!(out("10 3 mod . 10 3 / ."), "1 3 ");
    }

    #[test]
    fn control_flow() {
        assert_eq!(out("5 0 do i . loop"), "0 1 2 3 4 ");
        assert_eq!(out("0 0 do i . loop \"x\" emit"), "x");
        assert_eq!(out("1 if \"y\" else \"n\" then emit"), "y");
        assert_eq!(out("0 if \"y\" else \"n\" then emit"), "n");
        assert_eq!(out("3 begin dup . 1 - dup 0 = until drop"), "3 2 1 ");
        assert_eq!(out("3 0 do 2 0 do i . loop loop"), "0 1 0 1 0 1 ");
    }

    #[test]
    fn recursion() {
        assert_eq!(
            out(": fact dup 1 > if dup 1 - recurse * then ; 10 fact ."),
            "3628800 "
        );
    }

    #[test]
    fn strings_and_comments() {
        assert_eq!(
            out("\"a\" \"b\" cat 1 cat emit ( comment ) \\ line\n cr"),
            "ab1\n"
        );
        assert_eq!(out("\"héllo\" len ."), "5 ");
        assert_eq!(out("\" 41\" num 1 + ."), "42 ");
    }

    #[test]
    fn memory_limit() {
        let p = compile("0 1000 0 do \"xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\" loop", &[]).unwrap();
        let lim = Limits {
            max_mem: 4096,
            ..Limits::default()
        };
        let e = run(&p, vec![], &lim, &mut NoHost);
        assert_eq!(e.result, Err(OOM.into()));
        // 同一个程序不设上限时只受栈深限制
        let p = compile("0 100 0 do \"xx\" drop loop", &[]).unwrap();
        assert!(run(&p, vec![], &lim, &mut NoHost).result.is_ok());
    }

    #[test]
    fn sandbox_limits() {
        let lim = Limits {
            fuel: 1000,
            ..Limits::default()
        };
        let e = eval("begin 0 until", &[], vec![], &lim, &mut NoHost);
        assert_eq!(e.result, Err("out of fuel".into()));
        let e = eval(
            ": f recurse ; f",
            &[],
            vec![],
            &Limits::default(),
            &mut NoHost,
        );
        assert_eq!(e.result, Err("call depth exceeded".into()));
        let e = eval("1 0 /", &[], vec![], &Limits::default(), &mut NoHost);
        assert_eq!(e.result, Err("division by zero".into()));
        let e = eval("drop", &[], vec![], &Limits::default(), &mut NoHost);
        assert_eq!(e.result, Err("stack underflow".into()));
    }

    #[test]
    fn capabilities_checked_at_compile_time() {
        let e = eval("\"hi\" ask .", &[], vec![], &Limits::default(), &mut NoHost);
        assert!(e.result.unwrap_err().contains("capability denied"));
        let p = compile("\"k\" \"v\" kv! \"q\" ask drop", &["kv", "ask"]).unwrap();
        assert_eq!(p.uses, vec!["ask", "kv"]);
    }

    struct Echo;
    impl Host for Echo {
        fn call(&mut self, t: Tool, a: Vec<Value>) -> Result<Option<Value>, String> {
            match t {
                Tool::Ask => Ok(Some(Value::Str(format!("re:{}", a[0])))),
                Tool::Node => Ok(Some(Value::Str("n1".into()))),
                _ => Ok(None),
            }
        }
    }

    #[test]
    fn tools_and_hook_verdict() {
        let e = eval(
            "node \": \" cat \"x\" ask cat emit",
            &["ask"],
            vec![],
            &Limits::default(),
            &mut Echo,
        );
        assert_eq!(e.out, "n1: re:x");
        // Hook：事件内容作为初始栈，栈顶为真放行
        let deny = eval(
            "\"rm\" = not",
            &[],
            vec![Value::Str("rm".into())],
            &Limits::default(),
            &mut NoHost,
        );
        assert!(!deny.allows());
        let allow = eval(
            "\"rm\" = not",
            &[],
            vec![Value::Str("ls".into())],
            &Limits::default(),
            &mut NoHost,
        );
        assert!(allow.allows());
    }

    #[test]
    fn compile_errors() {
        assert!(compile("if", &[]).is_err());
        assert!(compile(": x", &[]).is_err());
        assert!(compile("then", &[]).is_err());
        assert!(compile("frobnicate", &[]).is_err());
        assert!(compile("\"open", &[]).is_err());
    }
}
