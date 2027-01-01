//! AgentScript —— 内核内置的沙箱虚拟机。
//!
//! 语言是一个很小的 Forth 方言：编译成字节码后在内核里解释执行，
//! 每条指令消耗燃料（fuel），栈深、调用深度、输出、字符串长度、容器大小和内存都有上限，
//! 任务只能调用它被授予（caps）的工具。任务和 AI Agent 的 Hook 都跑在这里。
//!
//! ```text
//! : sq dup * ;                      \ 定义词
//! 5 sq .                            \ 输出 25
//! 10 0 do i . loop                  \ 计数循环
//! "hello" " world" cat .            \ 字符串
//! 1.5 2 * .                         \ 浮点：3.0
//! [ 1 2 3 ] for dup * . next        \ 列表和遍历
//! { "a" 1 } "b" 2 put >json .       \ 映射和 JSON：{"a":1,"b":2}
//! 10 -> n  n n * .                  \ 命名值
//! try "q" ask . catch "error" get . end   \ 异常
//! "plan?" ask .                     \ 调用 ask 工具（需要 caps=ask）
//! ```
//!
//! 值是不可变的（列表和映射写时复制）。每个程序都会先载入一小段标准库（见 [`PRELUDE`]）。
//! 运行中的状态可以在工具调用之后存成检查点（[`Host::checkpoint`]），之后用 [`resume`] 接着跑。
#![no_std]
extern crate alloc;

pub mod json;
mod machine;
pub mod math;
pub mod regex;
mod snapshot;
mod value;
pub mod wire;
mod words;

pub use value::{value_size, List, Map, Value};

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

/// 宿主（内核 / 模拟节点）提供给脚本的工具。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tool {
    /// `node` ( -- name ) 当前节点名，无需授权
    Node,
    /// `clock` ( -- secs ) 节点运行秒数，无需授权
    Clock,
    /// `kv!` ( key val -- ) 写 Pod 的记忆（控制面持久化、复制），需要 caps=kv
    KvSet,
    /// `kv@` ( key -- val ) 读 Pod 的记忆（没有这个键时是空串），需要 caps=kv
    KvGet,
    /// `kv-` ( key -- ) 删一个键，需要 caps=kv
    KvDel,
    /// `kvs` ( prefix -- keys ) 列出以 prefix 开头的键（列表），需要 caps=kv
    KvList,
    /// `hist+` ( conversation role text -- ) 往一段对话历史末尾加一条消息，需要 caps=kv
    HistAdd,
    /// `hist@` ( conversation n -- messages ) 最近 n 条消息（`{"role","text","ts"}` 的列表，n 为 0 时全部），需要 caps=kv
    HistGet,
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
    /// `sleep` ( ms -- ) 睡指定的毫秒数：任务让出 CPU，不消耗燃料（最多一天）。无需授权
    Sleep,
    /// `time` ( -- secs ) 墙上时间，Unix 秒（内核节点按 CMOS 实时时钟算）。无需授权
    Time,
    /// `ms` ( -- millis ) 节点开机以来的毫秒数（单调递增，量时间用）。无需授权
    Ms,
    /// `ping` ( host -- ms ) 发一个 ICMP / ICMPv6 回显请求（主机名、IPv4 或 IPv6 地址），返回往返毫秒数，
    /// 3 秒没有回答时报错，需要 caps=ping
    Ping,
    /// `pub` ( topic message -- ) 往命名空间的消息总线上发一条，需要 caps=bus
    Publish,
    /// `sub` ( topic -- ) 从现在开始收这个主题，需要 caps=bus
    Subscribe,
    /// `recv` ( topic ms -- message ) 等下一条消息（`{"topic","id","from","data","reply"}`），超时报错，需要 caps=bus
    Receive,
    /// `request` ( topic message ms -- reply ) 发一条带回信地址的消息，等回答，需要 caps=bus
    Request,
    /// `reply` ( message reply -- ) 回答收到的请求，需要 caps=bus
    Reply,
    /// `agents` ( skill -- list ) 在跑的、声明了这个技能的 Agent（`""` 是全部），需要 caps=bus
    Agents,
    /// `handoff` ( skill message -- reply ) 交给会这个技能的 Agent，等它回答，需要 caps=bus
    Handoff,
    /// `delegate` ( goal options -- answer ) 建一个子 Agent（带预算）去做，等它的答案，需要 caps=delegate
    Delegate,
    /// `file64@` ( path -- base64 ) 读文件，内容按字节、base64 编码（二进制文件用），无需授权
    FileGet64,
    /// `file64!` ( path base64 -- ) 写文件，内容是 base64 解码后的字节
    FilePut64,
}

/// 全部工具（文档和测试用）。
pub const TOOLS: &[Tool] = &[
    Tool::Node,
    Tool::Clock,
    Tool::KvSet,
    Tool::KvGet,
    Tool::KvDel,
    Tool::KvList,
    Tool::HistAdd,
    Tool::HistGet,
    Tool::Ask,
    Tool::Notify,
    Tool::Env,
    Tool::Call,
    Tool::Api,
    Tool::Http,
    Tool::Tcp,
    Tool::Udp,
    Tool::FileGet,
    Tool::FilePut,
    Tool::FileDel,
    Tool::Files,
    Tool::Stdin,
    Tool::Key,
    Tool::TtySet,
    Tool::TtyGet,
    Tool::Chat,
    Tool::ChatSystem,
    Tool::ChatReset,
    Tool::Agent,
    Tool::Sleep,
    Tool::Time,
    Tool::Ms,
    Tool::Ping,
    Tool::Publish,
    Tool::Subscribe,
    Tool::Receive,
    Tool::Request,
    Tool::Reply,
    Tool::Agents,
    Tool::Handoff,
    Tool::Delegate,
    Tool::FileGet64,
    Tool::FilePut64,
];

impl Tool {
    pub fn name(self) -> &'static str {
        match self {
            Tool::Node => "node",
            Tool::Clock => "clock",
            Tool::KvSet => "kv!",
            Tool::KvGet => "kv@",
            Tool::KvDel => "kv-",
            Tool::KvList => "kvs",
            Tool::HistAdd => "hist+",
            Tool::HistGet => "hist@",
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
            Tool::Sleep => "sleep",
            Tool::Time => "time",
            Tool::Ms => "ms",
            Tool::Ping => "ping",
            Tool::Publish => "pub",
            Tool::Subscribe => "sub",
            Tool::Receive => "recv",
            Tool::Request => "request",
            Tool::Reply => "reply",
            Tool::Agents => "agents",
            Tool::Handoff => "handoff",
            Tool::Delegate => "delegate",
            Tool::FileGet64 => "file64@",
            Tool::FilePut64 => "file64!",
        }
    }
    /// 使用该工具需要的权限名；`None` 表示无需授权。
    pub fn cap(self) -> Option<&'static str> {
        match self {
            Tool::Node | Tool::Clock | Tool::Env => None,
            Tool::KvSet | Tool::KvGet | Tool::KvDel | Tool::KvList => Some("kv"),
            Tool::HistAdd | Tool::HistGet => Some("kv"),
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
            Tool::Sleep | Tool::Time | Tool::Ms => None,
            Tool::Ping => Some("ping"),
            Tool::Publish
            | Tool::Subscribe
            | Tool::Receive
            | Tool::Request
            | Tool::Reply
            | Tool::Agents
            | Tool::Handoff => Some("bus"),
            Tool::Delegate => Some("delegate"),
            Tool::FileGet64 | Tool::FilePut64 => None,
        }
    }
    pub fn arity(self) -> usize {
        match self {
            Tool::Node | Tool::Clock | Tool::Stdin | Tool::Key | Tool::TtyGet => 0,
            Tool::Time | Tool::Ms => 0,
            Tool::TtySet | Tool::Sleep => 1,
            Tool::KvGet | Tool::KvDel | Tool::KvList | Tool::Ask | Tool::Notify | Tool::Env => 1,
            Tool::KvSet | Tool::Call | Tool::Tcp | Tool::Udp | Tool::HistGet => 2,
            Tool::Api | Tool::Http | Tool::HistAdd => 3,
            Tool::FileGet | Tool::FileDel | Tool::Files => 1,
            Tool::FilePut => 2,
            Tool::Chat | Tool::ChatSystem => 2,
            Tool::ChatReset | Tool::Agent => 1,
            Tool::Ping => 1,
            Tool::Subscribe | Tool::Agents => 1,
            Tool::Publish | Tool::Receive | Tool::Reply | Tool::Handoff | Tool::Delegate => 2,
            Tool::Request => 3,
            Tool::FileGet64 => 1,
            Tool::FilePut64 => 2,
        }
    }
    /// 工具会不会改变外部世界（检查点恢复后要防止重复执行的那些）。
    /// `api` / `http` 的 GET 由宿主按方法再细分。
    pub fn side_effect(self) -> bool {
        matches!(
            self,
            Tool::KvSet
                | Tool::KvDel
                | Tool::HistAdd
                | Tool::Notify
                | Tool::Call
                | Tool::Api
                | Tool::Http
                | Tool::Tcp
                | Tool::Udp
                | Tool::FilePut
                | Tool::FilePut64
                | Tool::FileDel
                | Tool::Chat
                | Tool::ChatSystem
                | Tool::ChatReset
                | Tool::Agent
                | Tool::Publish
                | Tool::Subscribe
                | Tool::Receive
                | Tool::Request
                | Tool::Reply
                | Tool::Handoff
                | Tool::Delegate
        )
    }
    pub fn from_word(w: &str) -> Option<Tool> {
        TOOLS.iter().copied().find(|t| t.name() == w)
    }
}

pub trait Host {
    /// 执行一次工具调用。`args` 按压栈顺序排列。
    fn call(&mut self, tool: Tool, args: Vec<Value>) -> Result<Option<Value>, String>;
    /// 长任务执行期间每 [`TICK_EVERY`] 条指令调用一次，宿主可以借机发心跳。
    fn tick(&mut self) {}
    /// 宿主要求中止这次运行（比如控制面取消了任务）：返回原因，虚拟机在下一个 tick 停下。
    /// 工具调用失败时也会问一次：这时返回 Some 表示失败是因为取消，`try` 接不住。
    fn cancelled(&self) -> Option<String> {
        None
    }
    /// 取消时控制面给的宽限期（毫秒，Pod 的 `terminationGracePeriodSeconds`）：Linux 镜像容器先发
    /// SIGTERM，过了宽限期再强制结束。None 是没给（老的控制面）。
    fn cancel_grace_ms(&self) -> Option<u64> {
        None
    }
    /// 这个 Pod 在 Pod 网络上的 IPv4 地址（Linux 镜像容器的 socket 在它的网络命名空间里）
    fn pod_ip(&self) -> Option<String> {
        None
    }
    /// Service 的 ClusterIP:端口 → 控制面选的端点（`地址:端口`，IPv6 是 `[地址]:端口`）。
    /// 控制面按 NetworkPolicy 检查；端点不在同一个 Pod 网络上时报错（Linux 程序的连接只能直连）。
    fn service_endpoint(&mut self, _ip: &str, _port: u16, _udp: bool) -> Result<String, String> {
        Err("no cluster services here".into())
    }
    /// 一个原始的 DNS 查询（Linux 镜像容器发给节点本地名字服务器的报文）交给集群 DNS，返回原始的回答。
    /// `tcp`：查询是从 TCP 来的（回答不按 UDP 的大小截断）；`upstream`：`dnsPolicy: Default`，直接问上游。
    fn dns(&mut self, _query: &[u8], _tcp: bool, _upstream: bool) -> Result<Vec<u8>, String> {
        Err("no cluster DNS here".into())
    }
    /// 控制面转给这个容器自己监听的端口的一个请求（`kubectl port-forward`、`services/proxy`、Ingress、
    /// 不在 Pod 网络上的调用方）：Linux 镜像容器的运行时在 tick 里取走，连到容器的端口上转过去。
    fn take_invoke(&mut self) -> Option<Invoke> {
        None
    }
    /// [`Host::take_invoke`] 取走的请求的回答（HTTP 状态码和响应体；原始 TCP 是收到的全部字节）
    fn invoked(&mut self, _call: u64, _code: u16, _body: &str) {}
    /// 程序到目前为止的全部输出（每次 tick 和每次调工具之前）：宿主可以把新的部分实时送出去。
    fn flush(&mut self, _out: &str) {}
    /// `event` 词返回的事件内容（Hook 用它拿到完整的事件：全部参数、命名空间、Pod 名……）。
    fn context(&self) -> Option<Value> {
        None
    }
    /// 宿主要不要检查点。为真时每次工具调用成功之后都会调用 [`Host::checkpoint`]。
    fn wants_checkpoint(&self) -> bool {
        false
    }
    /// 一个检查点：完整的虚拟机状态（栈、命名值、循环、异常处理、程序计数器、输出、燃料），
    /// 交给 [`resume`] 就能从这里接着跑。
    fn checkpoint(&mut self, _state: String) {}
    /// OCI 镜像的根文件系统归档（按摘要）从 `off` 开始的一块：返回 (总长, 这一块)。只有节点 agent 的任务宿主实现
    fn image(&mut self, _digest: &str, _off: u64) -> Result<(u64, Vec<u8>), String> {
        Err("this host cannot fetch container images".into())
    }
    /// 这个 Pod 的出站白名单（NetworkPolicy 的 egress，`ak_proto::policy` 的格式）；None 是不受出站策略约束。
    /// Linux 镜像容器连集群外的地址时，节点的地址转换按它放行
    fn egress_policy(&self) -> Option<String> {
        None
    }
    /// 多容器 Pod 里一个容器的报告（节点的运行时发给控制面）：`what` 是 `state`（状态一行）或
    /// `log`（新的一段输出），`ctr` 是容器名。只有节点 agent 的任务宿主实现
    fn ctr_report(&mut self, _ctr: &str, _what: &str, _text: &str) {}
    /// 控制面要停掉多容器 Pod 里的一个容器（它的 liveness / startup 探针失败了）：(容器名, 原因, 宽限期秒数)。
    /// 节点的运行时在编排时取走，停掉那个容器、按重启策略重启。只有节点 agent 的任务宿主实现
    fn take_ctr_kill(&mut self) -> Option<(String, String, u64)> {
        None
    }
    /// 集群外的 TCP 连接经控制面转出去（节点没有上联网卡时，Linux 镜像容器的 `connect`）：`op` 是
    /// `open`（`data` 是 `地址:端口`，回连接号）、`send`、`recv`（最多等 `wait_ms` 毫秒，回收到的字节，
    /// 对方关了时回 Err("eof")）、`shut`（关写方向）、`close`。只有节点 agent 的任务宿主实现
    fn egress(
        &mut self,
        _op: &str,
        _conn: u64,
        _data: &[u8],
        _wait_ms: u64,
    ) -> Result<Vec<u8>, String> {
        Err("no egress relay here".into())
    }
    /// `par`：几条线（[`Lane`]）并发跑。宿主自己并发执行（每条线用 [`run_lane`]，各自一个宿主）时返回
    /// 按线的顺序排好的结果；返回 None 时虚拟机在这个宿主上按顺序一条条跑（默认）。
    /// `lim` 是每条线的上限（燃料、内存、输出都是 `par` 开始时剩下的）。
    fn par(&mut self, _p: &Program, _lanes: &[Lane], _lim: &Limits) -> Option<Vec<LaneOut>> {
        None
    }
    /// 隔离运行时（L2 沙箱）里的任务开始时：拿走要从它接着跑的检查点（只给一次，None 是从头跑）。
    /// 检查点的格式和 [`Host::checkpoint`] 收到的一样，guest 里同一份虚拟机代码用 [`resume`] 接着跑。
    fn take_resume(&mut self) -> Option<String> {
        None
    }
    /// [`Host::take_resume`] 给的检查点用不了（程序换了、内容坏了）：任务从头跑，宿主把调用编号和
    /// 计数清零，并告诉控制面（`why` 是 [`resume`] 的错误）。
    fn resume_failed(&mut self, _why: &str) {}
    /// 这个任务现在用了多少内存（每 4096 条指令和程序结束时报一次；Linux 程序的 Pod 由内核的 Linux 层
    /// 每个时间片报一次）：节点按 Pod 记下来，`memory.pressure` Hook 按它看 Pod 离 `limits.memory` 多远
    fn mem_usage(&mut self, _u: MemUsage) {}
}

/// 一个任务（Pod）的内存用量（字节；回收是累计放出来的页的字节数）
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MemUsage {
    /// 在用的内存：AgentScript 虚拟机是栈、命名值、容器和输出（和 `limits.memory` 比的那个数），
    /// Linux 程序是所有地址空间驻留的页、页表和页缓存
    pub used: u64,
    /// 换到交换区的（只有 Linux 程序的 Pod 有）
    pub swap: u64,
    /// 开始以来被回收（换出、丢掉干净的文件页）的字节数，累计
    pub reclaimed: u64,
}

/// `par` 的一条线：一个执行令牌和 `par` 开始时命名值（全局）的一份拷贝。
/// 每条线在自己的虚拟机里从空栈开始跑这个执行令牌，跑完以后栈顶是它的结果（空栈是 `null`）；
/// 线里改的全局命名值不带回来。
#[derive(Debug, Clone)]
pub struct Lane {
    /// 第几条（从 0 开始）
    pub index: usize,
    pub(crate) xt: alloc::sync::Arc<value::Xt>,
    pub(crate) globals: Vec<Value>,
}

/// 一条线的结果
#[derive(Debug, Clone)]
pub struct LaneOut {
    pub result: Result<Value, LaneError>,
    /// 这条线的输出（`par` 结束后按线的顺序接到程序的输出后面）
    pub out: String,
    pub fuel_used: u64,
}

/// 线里没接住的错误：`try` 能接住的（错误映射）和接不住的（燃料、内存、取消）
#[derive(Debug, Clone)]
pub enum LaneError {
    Catch(Value),
    Fatal(String),
}

impl LaneError {
    pub fn message(&self) -> String {
        match self {
            LaneError::Fatal(s) => s.clone(),
            LaneError::Catch(v) => machine::fault_message(machine::Fault::Catch(v.clone())),
        }
    }
}

/// `par` 最多几条线
pub const MAX_LANES: usize = 16;

/// 在 `host` 上跑一条线（宿主并发执行 `par` 时每个线程调一次）。
pub fn run_lane(p: &Program, lane: &Lane, lim: &Limits, host: &mut dyn Host) -> LaneOut {
    machine::run_lane(p, lane, lim, host)
}

/// 控制面转来的一个请求（见 [`Host::take_invoke`]）
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invoke {
    pub call: u64,
    /// 容器的端口（0 是没说：用容器的第一个端口）
    pub port: u16,
    /// HTTP 方法；`TCP` 是原始字节（写完关掉写的一半，读到对方关）
    pub method: String,
    pub path: String,
    pub body: String,
}

pub const TICK_EVERY: u64 = 4096;

/// 什么工具都没有的宿主（用于测试或纯计算）。
pub struct NoHost;
impl Host for NoHost {
    fn call(&mut self, tool: Tool, _args: Vec<Value>) -> Result<Option<Value>, String> {
        Err(format!("tool {} unavailable", tool.name()))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Op {
    Lit(Value),
    B(words::B),
    Jz(usize),
    Jmp(usize),
    Call(usize),
    Ret,
    /// 定义体开头：给命名值留 n 个位置
    Enter(usize),
    /// ( limit start -- )，空循环直接跳到出口
    Do(usize),
    Loop(usize),
    I,
    /// ( coll -- 元素 )，空容器直接跳到出口
    For(usize),
    Next(usize),
    /// 进入 try 块，参数是 catch 的地址
    Try(usize),
    EndTry,
    LGet(usize),
    LSet(usize),
    GGet(usize),
    GSet(usize),
    /// `[` / `{`：记下栈的位置（true 表示映射）
    Mark(bool),
    MkList,
    MkMap,
    Tool(Tool),
    Halt,
    /// 匿名词的开头：留 n 个命名值，再从栈上依次取出捕获的值放进 caps 列出的位置
    EnterQ(usize, Vec<usize>),
    /// `;]`：栈顶 n 个捕获的值和地址做成执行令牌
    MkXt(usize, usize),
    /// `execute` ( … xt -- … )
    Exec,
    /// 匿名词里的 `recurse`：把自己捕获的值再传一遍
    Recurse(usize),
    /// `par` ( [xt …] -- [结果 …] )：几个执行令牌并发跑（宿主决定怎么并发，见 [`Host::par`]）
    Par,
}

#[derive(Debug, Clone)]
pub struct Program {
    pub(crate) code: Vec<Op>,
    pub(crate) entry: usize,
    pub(crate) nglobals: usize,
    /// 程序实际用到的工具权限（排序去重），便于审计。
    pub uses: Vec<&'static str>,
    /// 源码（连同标准库）的指纹：检查点只能恢复到同一个程序上
    pub hash: u64,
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
    /// 单个字符串的最大字节数（Pod 可以调，见 `spec.agent.maxString`）
    pub max_str: usize,
    /// 内存上限（字节，0 表示不限）：栈上的值、命名值、循环里的容器，加上已输出的内容。
    /// 对应 Pod 的 `limits.memory`。
    pub max_mem: usize,
    /// 单个列表或映射的最大元素个数
    pub max_items: usize,
}

/// 默认的字符串上限（以前是 4 KiB）
pub const DEFAULT_MAX_STR: usize = 64 * 1024;
/// Pod 能设的字符串上限的上限
pub const MAX_STR_CEILING: usize = 1 << 20;

impl Default for Limits {
    fn default() -> Self {
        Limits {
            fuel: 100_000,
            max_stack: 1024,
            max_rstack: 256,
            max_out: 64 * 1024,
            max_str: DEFAULT_MAX_STR,
            max_mem: 0,
            max_items: 65_536,
        }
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

/// Hook 的判定。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Allow,
    Deny,
    /// 要人工批准：栈顶是以 `approval` 开头的字符串，后面的部分是理由
    Approval(String),
}

impl Exec {
    /// Hook 判定：成功且栈顶为真（或栈空）即放行。
    pub fn allows(&self) -> bool {
        self.verdict() != Verdict::Deny
    }
    pub fn verdict(&self) -> Verdict {
        if self.result.is_err() {
            return Verdict::Deny;
        }
        match self.stack.last() {
            None => Verdict::Allow,
            Some(Value::Str(s)) if s.starts_with("approval") => Verdict::Approval(
                s["approval".len()..]
                    .trim_start_matches([':', ' '])
                    .to_string(),
            ),
            Some(v) if v.truthy() => Verdict::Allow,
            Some(_) => Verdict::Deny,
        }
    }
}

/// 每个程序前面都载入的标准库（AgentScript 写的，词表见 DESIGN.md）。
pub const PRELUDE: &str = include_str!("prelude.ak");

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

/// 浮点字面量：以数字（或正负号/小数点加数字）开头、能解析成 f64 的词（`inf`、`nan` 这样的词不算）。
fn float_literal(w: &str) -> Option<f64> {
    let b = w.as_bytes();
    let digit_at = |i: usize| b.get(i).is_some_and(|c| c.is_ascii_digit());
    let ok = digit_at(0)
        || (matches!(b.first(), Some(b'-' | b'+' | b'.'))
            && (digit_at(1) || (b.get(1) == Some(&b'.') && digit_at(2))));
    if !ok {
        return None;
    }
    w.parse::<f64>().ok()
}

// ---------------------------------------------------------------- 编译

enum Ctl {
    If(usize),
    Else(usize),
    Begin(usize),
    While(usize, usize),
    Do(usize),
    For(usize),
    Try(usize),
    Catch(usize),
}

/// 正在定义的词
struct Def {
    name: String,
    start: usize,
    jmp: usize,
    depth: usize,
    locals: BTreeMap<String, usize>,
    /// 匿名词（`[: … ;]`）：能按值捕获外层词的命名值
    quote: bool,
    /// 捕获：（匿名词里的位置，外层的位置）
    caps: Vec<(usize, usize)>,
}

const KEYWORDS: &[&str] = &[
    ":", ";", "recurse", "exit", "if", "else", "then", "begin", "until", "while", "repeat", "do",
    "loop", "i", "for", "next", "try", "catch", "end", "[", "]", "{", "}", "->", "[:", ";]", "'",
    "execute", "true", "false", "null", "par",
];

struct Compiler {
    code: Vec<Op>,
    words: BTreeMap<String, usize>,
    globals: BTreeMap<String, usize>,
    ctl: Vec<Ctl>,
    /// 正在定义的词：最外层是 `:` 定义或顶层的匿名词，里面是嵌套的匿名词
    defs: Vec<Def>,
    uses: Vec<&'static str>,
    /// `' 内置的词` 生成的小定义（同一个词只生成一次）
    stubs: BTreeMap<String, usize>,
    /// 标准库里的词：命名值可以和它们同名（遮住它们）
    prelude: Vec<String>,
}

impl Compiler {
    fn reserved(&self, w: &str) -> bool {
        KEYWORDS.contains(&w)
            || words::builtin(w).is_some()
            || Tool::from_word(w).is_some()
            || w.parse::<i64>().is_ok()
            || float_literal(w).is_some()
    }

    /// 名字在第 level 层定义里的命名值位置：匿名词里用到外层词的命名值时记一个捕获
    fn resolve(&mut self, level: usize, name: &str) -> Option<usize> {
        if let Some(&s) = self.defs[level].locals.get(name) {
            return Some(s);
        }
        if level == 0 || !self.defs[level].quote {
            return None;
        }
        let outer = self.resolve(level - 1, name)?;
        let d = &mut self.defs[level];
        let n = d.locals.len();
        d.locals.insert(name.to_string(), n);
        d.caps.push((n, outer));
        Some(n)
    }

    /// `' 名字` 的地址：定义过的词直接用；内置的词和工具生成一个只做这一件事的小定义
    fn word_addr(&mut self, name: &str, granted: &[&str]) -> Result<usize, String> {
        if let Some(&a) = self.words.get(name) {
            return Ok(a);
        }
        if let Some(&a) = self.stubs.get(name) {
            return Ok(a);
        }
        let op = if let Some(b) = words::builtin(name) {
            Op::B(b)
        } else if let Some(tool) = Tool::from_word(name) {
            if let Some(cap) = tool.cap() {
                if !granted.contains(&cap) {
                    return Err(format!("capability denied: '{name}' needs cap '{cap}'"));
                }
                if !self.uses.contains(&cap) {
                    self.uses.push(cap);
                }
            }
            Op::Tool(tool)
        } else if name == "execute" {
            Op::Exec
        } else if name == "par" {
            Op::Par
        } else {
            return Err(format!("\"'\" needs the name of a word, got '{name}'"));
        };
        let jmp = self.code.len();
        self.code.push(Op::Jmp(0));
        let start = self.code.len();
        self.code.push(Op::Enter(0));
        self.code.push(op);
        self.code.push(Op::Ret);
        self.code[jmp] = Op::Jmp(self.code.len());
        self.stubs.insert(name.to_string(), start);
        Ok(start)
    }

    fn feed(&mut self, src: &str, granted: &[&str]) -> Result<(), String> {
        let toks = tokenize(src)?;
        let mut i = 0;
        while i < toks.len() {
            let t = &toks[i];
            i += 1;
            let w = match t {
                Tok::Str(s) => {
                    self.code.push(Op::Lit(Value::Str(s.clone())));
                    continue;
                }
                Tok::Word(w) => w.as_str(),
            };
            if let Ok(n) = w.parse::<i64>() {
                self.code.push(Op::Lit(Value::Int(n)));
                continue;
            }
            if let Some(f) = float_literal(w) {
                self.code.push(Op::Lit(Value::Float(f)));
                continue;
            }
            let here = self.code.len();
            let op = match w {
                "i" => Op::I,
                ":" => {
                    if !self.defs.is_empty() {
                        return Err("nested definition".into());
                    }
                    let name = match toks.get(i) {
                        Some(Tok::Word(n)) => n.clone(),
                        _ => return Err("expected name after ':'".into()),
                    };
                    i += 1;
                    if KEYWORDS.contains(&name.as_str()) || self.globals.contains_key(&name) {
                        return Err(format!("cannot define '{name}': the name is taken"));
                    }
                    let jmp = self.code.len();
                    self.code.push(Op::Jmp(0));
                    let start = self.code.len();
                    self.code.push(Op::Enter(0));
                    self.defs.push(Def {
                        name,
                        start,
                        jmp,
                        depth: self.ctl.len(),
                        locals: BTreeMap::new(),
                        quote: false,
                        caps: Vec::new(),
                    });
                    continue;
                }
                ";" => {
                    match self.defs.last() {
                        None => return Err("';' without ':'".into()),
                        Some(d) if d.quote => {
                            return Err("';' inside '[:' (close it with ';]')".into())
                        }
                        _ => {}
                    }
                    let d = self.defs.pop().ok_or("';' without ':'")?;
                    if self.ctl.len() != d.depth {
                        return Err(format!("unbalanced control flow in '{}'", d.name));
                    }
                    self.code.push(Op::Ret);
                    self.code[d.jmp] = Op::Jmp(self.code.len());
                    self.code[d.start] = Op::Enter(d.locals.len());
                    self.words.insert(d.name, d.start);
                    continue;
                }
                "[:" => {
                    // 匿名词：和定义一样编译在原地（跳过去），运行到这里时做成执行令牌
                    if self.defs.len() >= 16 {
                        return Err("'[:' nested too deeply".into());
                    }
                    let jmp = self.code.len();
                    self.code.push(Op::Jmp(0));
                    let start = self.code.len();
                    self.code.push(Op::EnterQ(0, Vec::new()));
                    self.defs.push(Def {
                        name: "[: … ;]".into(),
                        start,
                        jmp,
                        depth: self.ctl.len(),
                        locals: BTreeMap::new(),
                        quote: true,
                        caps: Vec::new(),
                    });
                    continue;
                }
                ";]" => {
                    if !self.defs.last().is_some_and(|d| d.quote) {
                        return Err("';]' without '[:'".into());
                    }
                    let d = self.defs.pop().ok_or("';]' without '[:'")?;
                    if self.ctl.len() != d.depth {
                        return Err("unbalanced control flow in '[: … ;]'".into());
                    }
                    self.code.push(Op::Ret);
                    self.code[d.jmp] = Op::Jmp(self.code.len());
                    self.code[d.start] =
                        Op::EnterQ(d.locals.len(), d.caps.iter().map(|c| c.0).collect());
                    // 在外层：按顺序取出要捕获的值，和地址一起做成执行令牌
                    for (_, outer) in &d.caps {
                        self.code.push(Op::LGet(*outer));
                    }
                    self.code.push(Op::MkXt(d.start, d.caps.len()));
                    continue;
                }
                "'" => {
                    let name = match toks.get(i) {
                        Some(Tok::Word(n)) => n.clone(),
                        _ => return Err("expected a word after \"'\"".into()),
                    };
                    i += 1;
                    let addr = self.word_addr(&name, granted)?;
                    Op::Lit(Value::Xt(alloc::sync::Arc::new(value::Xt {
                        addr,
                        caps: Vec::new(),
                    })))
                }
                "execute" => Op::Exec,
                "par" => Op::Par,
                "true" => Op::Lit(Value::Bool(true)),
                "false" => Op::Lit(Value::Bool(false)),
                "null" => Op::Lit(Value::Null),
                "recurse" => {
                    let d = self.defs.last().ok_or("'recurse' outside definition")?;
                    if d.quote {
                        Op::Recurse(d.start)
                    } else {
                        Op::Call(d.start)
                    }
                }
                "exit" => {
                    if !self.defs.is_empty() {
                        Op::Ret
                    } else {
                        Op::Halt
                    }
                }
                "if" => {
                    self.ctl.push(Ctl::If(here));
                    Op::Jz(0)
                }
                "else" => {
                    match self.ctl.pop() {
                        Some(Ctl::If(at)) => {
                            self.ctl.push(Ctl::Else(here));
                            self.code.push(Op::Jmp(0));
                            self.code[at] = Op::Jz(self.code.len());
                        }
                        _ => return Err("'else' without 'if'".into()),
                    }
                    continue;
                }
                "then" => {
                    match self.ctl.pop() {
                        Some(Ctl::If(at)) => self.code[at] = Op::Jz(here),
                        Some(Ctl::Else(at)) => self.code[at] = Op::Jmp(here),
                        _ => return Err("'then' without 'if'".into()),
                    }
                    continue;
                }
                "begin" => {
                    self.ctl.push(Ctl::Begin(here));
                    continue;
                }
                "until" => match self.ctl.pop() {
                    Some(Ctl::Begin(at)) => Op::Jz(at),
                    _ => return Err("'until' without 'begin'".into()),
                },
                "while" => match self.ctl.pop() {
                    Some(Ctl::Begin(at)) => {
                        self.ctl.push(Ctl::While(at, here));
                        Op::Jz(0)
                    }
                    _ => return Err("'while' without 'begin'".into()),
                },
                "repeat" => match self.ctl.pop() {
                    Some(Ctl::While(start, jz)) => {
                        self.code.push(Op::Jmp(start));
                        self.code[jz] = Op::Jz(self.code.len());
                        continue;
                    }
                    _ => return Err("'repeat' without 'begin ... while'".into()),
                },
                "do" => {
                    self.ctl.push(Ctl::Do(here));
                    Op::Do(0)
                }
                "loop" => match self.ctl.pop() {
                    Some(Ctl::Do(at)) => {
                        self.code.push(Op::Loop(at + 1));
                        self.code[at] = Op::Do(self.code.len());
                        continue;
                    }
                    _ => return Err("'loop' without 'do'".into()),
                },
                "for" => {
                    self.ctl.push(Ctl::For(here));
                    Op::For(0)
                }
                "next" => match self.ctl.pop() {
                    Some(Ctl::For(at)) => {
                        self.code.push(Op::Next(at + 1));
                        self.code[at] = Op::For(self.code.len());
                        continue;
                    }
                    _ => return Err("'next' without 'for'".into()),
                },
                "try" => {
                    self.ctl.push(Ctl::Try(here));
                    Op::Try(0)
                }
                "catch" => match self.ctl.pop() {
                    Some(Ctl::Try(at)) => {
                        self.code.push(Op::EndTry);
                        self.ctl.push(Ctl::Catch(self.code.len()));
                        self.code.push(Op::Jmp(0));
                        self.code[at] = Op::Try(self.code.len());
                        continue;
                    }
                    _ => return Err("'catch' without 'try'".into()),
                },
                "end" => match self.ctl.pop() {
                    Some(Ctl::Catch(at)) => {
                        self.code[at] = Op::Jmp(here);
                        continue;
                    }
                    _ => return Err("'end' without 'try ... catch'".into()),
                },
                "[" => Op::Mark(false),
                "]" => Op::MkList,
                "{" => Op::Mark(true),
                "}" => Op::MkMap,
                "->" => {
                    let name = match toks.get(i) {
                        Some(Tok::Word(n)) => n.clone(),
                        _ => return Err("expected a name after '->'".into()),
                    };
                    i += 1;
                    let user_word = self.words.contains_key(&name) && !self.prelude.contains(&name);
                    if self.reserved(&name) || user_word {
                        return Err(format!("cannot bind '{name}': the name is taken"));
                    }
                    // 定义里：顶层已经有这个名字时改顶层的，否则是这个词自己的局部命名值
                    // （匿名词里是外层词的命名值时，改的是捕获下来的那一份）
                    let global = self.globals.get(&name).copied();
                    let top = self.defs.len().checked_sub(1);
                    match top.and_then(|t| self.resolve(t, &name)) {
                        Some(slot) => Op::LSet(slot),
                        None => match (top, global) {
                            (Some(t), None) => {
                                let d = &mut self.defs[t];
                                let n = d.locals.len();
                                d.locals.insert(name, n);
                                Op::LSet(n)
                            }
                            _ => {
                                let n = self.globals.len();
                                let slot = *self.globals.entry(name).or_insert(n);
                                Op::GSet(slot)
                            }
                        },
                    }
                }
                _ => {
                    let top = self.defs.len().checked_sub(1);
                    if let Some(slot) = top.and_then(|t| self.resolve(t, w)) {
                        Op::LGet(slot)
                    } else if let Some(&slot) = self.globals.get(w) {
                        Op::GGet(slot)
                    } else if let Some(&addr) = self.words.get(w) {
                        Op::Call(addr)
                    } else if let Some(b) = words::builtin(w) {
                        Op::B(b)
                    } else if let Some(tool) = Tool::from_word(w) {
                        if let Some(cap) = tool.cap() {
                            if !granted.contains(&cap) {
                                return Err(format!("capability denied: '{w}' needs cap '{cap}'"));
                            }
                            if !self.uses.contains(&cap) {
                                self.uses.push(cap);
                            }
                        }
                        Op::Tool(tool)
                    } else {
                        return Err(format!("unknown word '{w}'"));
                    }
                }
            };
            self.code.push(op);
        }
        if let Some(d) = self.defs.last() {
            return Err(if d.quote {
                "unterminated '[:'".into()
            } else {
                "unterminated definition".into()
            });
        }
        if !self.ctl.is_empty() {
            return Err("unbalanced control flow".into());
        }
        Ok(())
    }
}

/// FNV-1a
fn fnv(parts: &[&str]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for p in parts {
        for b in p.bytes().chain(core::iter::once(0)) {
            h ^= b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
    }
    h
}

/// 编译源码。`granted` 是任务被授予的权限，程序用到未授权的工具会在编译期被拒绝。
pub fn compile(src: &str, granted: &[&str]) -> Result<Program, String> {
    let mut c = Compiler {
        code: Vec::new(),
        words: BTreeMap::new(),
        globals: BTreeMap::new(),
        ctl: Vec::new(),
        defs: Vec::new(),
        uses: Vec::new(),
        stubs: BTreeMap::new(),
        prelude: Vec::new(),
    };
    c.feed(PRELUDE, &[]).map_err(|e| format!("prelude: {e}"))?;
    c.prelude = c.words.keys().cloned().collect();
    c.feed(src, granted)?;
    c.code.push(Op::Halt);
    c.uses.sort_unstable();
    // 入口：第一条不属于定义体的指令，即 0（定义体都被 Jmp 跳过）
    Ok(Program {
        code: c.code,
        entry: 0,
        nglobals: c.globals.len(),
        uses: c.uses,
        hash: fnv(&[PRELUDE, src]),
    })
}

// ---------------------------------------------------------------- 执行

/// 运行程序。`init` 是初始栈（Hook 用它传入事件内容）。
pub fn run(p: &Program, init: Vec<Value>, lim: &Limits, host: &mut dyn Host) -> Exec {
    let mut m = machine::M::new(p, lim);
    let mut result = m.init(init);
    if result.is_ok() {
        result = m.exec(p, host);
    }
    m.finish(result)
}

/// 从检查点接着运行：`state` 是 [`Host::checkpoint`] 收到的内容，必须来自同一个程序。
/// 检查点不对（程序变了、内容坏了、超出了这次的上限）时返回错误，这时调用方应该从头运行。
pub fn resume(p: &Program, state: &str, lim: &Limits, host: &mut dyn Host) -> Result<Exec, String> {
    let mut m = snapshot::restore(p, state, lim)?;
    let result = m.exec(p, host);
    Ok(m.finish(result))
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

/// 标准库和内置的词（文档、编辑器补全用）。
pub fn vocabulary() -> Vec<&'static str> {
    let mut v: Vec<&'static str> = KEYWORDS.to_vec();
    v.extend(words::NAMES.iter().map(|(n, _)| *n));
    for line in PRELUDE.lines() {
        if let Some(rest) = line.strip_prefix(": ") {
            if let Some(name) = rest.split_whitespace().next() {
                v.push(name);
            }
        }
    }
    v.extend(TOOLS.iter().map(|t| t.name()));
    v
}

#[cfg(test)]
mod tests;
