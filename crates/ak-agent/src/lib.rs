//! 节点 agent：内核启动后直接运行的“kubelet”，外加 AI Agent 的 Hook 总线。
//!
//! 这一层不关心自己跑在裸机内核里还是宿主进程里：
//! 通过 [`Link`] 收发控制面消息，通过 [`Platform`] 拿时间和内存信息。
//! 内核用串口实现它们，`ak-node-sim` 用 TCP 实现它们（方便测试和本地开发）。
//!
//! ## Hook 点
//!
//! AI Agent 通过控制面把 AgentScript 程序挂到内核的 Hook 点上，
//! 内核在对应时刻同步执行，程序的初始栈就是事件内容：
//!
//! | Hook 点      | 初始栈                         | 能否拦截 |
//! |--------------|--------------------------------|----------|
//! | `boot`       | 节点名                         | 否       |
//! | `task.start` | 任务 id, 程序源码              | 能       |
//! | `tool.call`  | 任务 id, 工具名, 第一个参数    | 能       |
//! | `task.exit`  | 任务 id, 状态, 输出            | 否       |
//! | `heartbeat`  | 运行秒数                       | 否       |
//!
//! 可拦截的 Hook：程序结束时栈顶为假（0 或空串）即拒绝。
//! Hook 输出的任何文本都会作为 `EVENT` 送回控制面，订阅事件流的 AI Agent 就能看到。
#![no_std]
extern crate alloc;

use ak_proto::{split_list, Line, Msg};
use ak_vm::{Exec, Host, Limits, Program, Tool, Value};
use alloc::collections::{BTreeMap, VecDeque};
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

pub trait Link {
    /// 非阻塞读一个字节。
    fn read_byte(&mut self) -> Option<u8>;
    fn write_str(&mut self, s: &str);
}

pub trait Platform {
    /// 单调递增的运行秒数。
    fn uptime_secs(&mut self) -> u64;
    fn free_mem_mb(&mut self) -> u64;
    /// 内存紧张（心跳里 `pressure=1`，控制面据此给节点报 MemoryPressure、不再往这里调度）
    fn mem_pressure(&mut self) -> bool {
        false
    }
    /// 本地控制台日志。
    fn console(&mut self, s: &str);
    /// 没事可做时调用（内核里可以 `pause`）。
    fn idle(&mut self) {}
    /// 节点的 IPv4 地址（有网卡时）。
    fn ip(&mut self) -> Option<String> {
        None
    }
    /// `http` 工具：发一个 `http://` 请求，返回 (状态码, 响应体)。主机是域名时 `ip` 是解析好的地址；
    /// `source` 是发起请求的 Pod（`命名空间/名字`），写进 `X-AK-Source` 头，接收方节点按它执行 NetworkPolicy。
    fn http(
        &mut self,
        _method: &str,
        _url: &str,
        _body: &str,
        _ip: Option<[u8; 4]>,
        _source: &str,
    ) -> Result<(u16, String), String> {
        Err("this node has no network".into())
    }
    /// 平台支持不阻塞的 `http`（[`Platform::http_begin`] / [`Platform::http_poll`]）时返回 true。
    /// 这样等对方回应时节点还能接自己服务型 Pod 的请求，两个节点互相调用时不会互相卡住。
    fn http_async(&self) -> bool {
        false
    }
    /// 发出请求，返回一个编号。
    fn http_begin(
        &mut self,
        _method: &str,
        _url: &str,
        _body: &str,
        _ip: Option<[u8; 4]>,
        _source: &str,
    ) -> Result<u32, String> {
        Err("non-blocking http is not supported here".into())
    }
    /// 推进一次；完成时返回结果（之后这个编号就无效了）。
    fn http_poll(&mut self, _id: u32) -> Option<Result<(u16, String), String>> {
        Some(Err("non-blocking http is not supported here".into()))
    }
    /// 不要这个请求的结果了（任务被取消）。
    fn http_abort(&mut self, _id: u32) {}
    /// 节点本地磁盘（内核里是 virtio-blk 上的 akfs，模拟节点是宿主上的一个目录）。
    /// 路径是磁盘上的完整路径；没有磁盘时返回错误。
    fn disk_read(&mut self, _path: &str) -> Result<Option<Vec<u8>>, String> {
        Err("this node has no disk".into())
    }
    fn disk_write(&mut self, _path: &str, _data: &[u8]) -> Result<(), String> {
        Err("this node has no disk".into())
    }
    fn disk_delete(&mut self, _path: &str) -> Result<bool, String> {
        Err("this node has no disk".into())
    }
    /// 前缀下的文件：(完整路径, 长度)
    /// 之后的 disk_* 调用以这个身份做权限检查（Pod 的 runAsUser / runAsGroup；内核的 akfs v2 有属主和权限位）。
    /// 不检查权限的平台什么也不做。
    fn fs_cred(&mut self, _uid: u32, _gid: u32) {}
    /// 建目录（含上级目录，root 身份）：hostPath（DirectoryOrCreate）和 local-path 卷的根目录在任务开始前建好。
    fn disk_mkdir(&mut self, _path: &str, _mode: u32) -> Result<(), String> {
        Ok(())
    }
    /// 列一层目录（子目录带 `/`）；None 表示平台没有真正的目录，按 [`Platform::disk_list`] 的前缀推出来。
    fn disk_readdir(&mut self, _path: &str) -> Option<Result<Vec<String>, String>> {
        None
    }
    /// 上次崩溃的记录已经报告给控制面了（内核在磁盘的崩溃记录块上做个标记）。
    fn crash_reported(&mut self) {}
    /// 控制面要求关机（`off`）或重启（`reboot`）。内核经 ACPI 做；不支持的平台返回错误。
    fn power(&mut self, action: &str) -> Result<(), String> {
        Err(format!("power {action} is not supported on this node"))
    }
    fn disk_list(&mut self, _prefix: &str) -> Result<Vec<(String, u64)>, String> {
        Err("this node has no disk".into())
    }
    /// 查一个完整域名的 A 记录（集群 DNS 或节点的 DNS 服务器）。
    fn resolve(&mut self, _name: &str) -> Result<[u8; 4], String> {
        Err("this node has no network".into())
    }
    /// 控制面在 WELCOME 里告诉节点集群 DNS 的端口（和控制面同一台机器）。
    fn set_dns(&mut self, _port: u16) {}
    /// 控制面分配的 Pod 网络地址（WELCOME 的 `podip=`）。
    fn set_pod_ip(&mut self, _ip: &str) {}
    /// 服务型 Pod：在 Pod 网络上的这个 Pod 自己的地址（`ip`，空表示节点的 Pod IP）上监听一个端口，
    /// 按 `proto` 收请求（见 [`Proto`]）。
    fn listen(&mut self, _ip: &str, _port: u16, _proto: Proto) -> Result<(), String> {
        Err("this node has no pod network".into())
    }
    fn unlisten(&mut self, _ip: &str, _port: u16) {}
    /// 取一个已经收完的入站请求。
    fn accept(&mut self) -> Option<Incoming> {
        None
    }
    /// 给入站请求回响应并关掉连接（[`Proto::Line`] 的连接写完不关，等下一行）。
    fn respond(&mut self, _conn: u32, _code: u16, _body: &str) {}
}

/// 把一个 Agent 任务放进隔离环境（内核里是 L2 guest）执行。
///
/// 实现方在隔离环境里编译并运行 `src`，每次工具调用都要回到这里调用 `host`，
/// 这样 tool.call Hook、kv、ask、call 仍然由 L1 的 agent 处理。
pub trait Isolator {
    /// 隔离方式的名字（比如 `l2`），对应 Pod 的 `runtimeClassName`
    fn kind(&self) -> &'static str;
    fn run(
        &mut self,
        src: &str,
        caps: &[&str],
        lim: &Limits,
        host: &mut dyn ak_vm::Host,
    ) -> Result<ak_vm::Exec, String>;
}

/// 用户态程序（ring 3 进程）的运行时：内核里是 ELF 装载器 + 系统调用（kernel/src/syscall.rs）。
///
/// 程序的工具调用（系统调用 `tool`）、标准输入、睡眠时的心跳都经 `host` 回到 agent，
/// 和 AgentScript 任务走同一套权限检查和 Hook。退出码放在返回的 `Exec::stack[0]`。
pub trait ProcessRuntime {
    fn run(&mut self, spec: &ProcSpec, host: &mut dyn ak_vm::Host) -> Result<ak_vm::Exec, String>;
}

/// 一个用户态程序任务。
pub struct ProcSpec<'a> {
    /// ELF 映像
    pub elf: &'a [u8],
    /// argv（argv[0] 是程序路径）
    pub argv: Vec<String>,
    pub env: &'a BTreeMap<String, String>,
    pub caps: &'a [&'a str],
    /// CPU 时间预算：1 fuel = 10 微秒 CPU 时间
    pub fuel: u64,
    /// 内存上限（字节，0 不限）
    pub mem: usize,
    /// 落在节点磁盘上的挂载（文件系统系统调用直接走内核的 VFS）
    pub mounts: &'a [LocalMount],
    pub uid: u32,
    pub gid: u32,
    /// 输出上限（字节）
    pub max_out: usize,
}

#[derive(Debug, Clone)]
pub struct NodeInfo {
    pub name: String,
    pub cpus: u32,
    pub mem_mb: u64,
    /// on / off / unsupported / locked
    pub vmx: String,
    /// 是否运行在另一层 hypervisor 之上（CPUID hypervisor 位）
    pub nested: bool,
    /// 硬件虚拟化类型：vmx（Intel VT-x）/ svm（AMD-V）/ none
    pub virt: String,
    /// 启动时 L2 guest 自检结果：pass / fail / skip
    pub l2: String,
    pub arch: &'static str,
    /// 加入集群用的引导令牌（控制面开启 --node-token 时必须匹配）
    pub token: Option<String>,
    /// 节点的 IPv4 地址；有地址的节点才提供 `http` 工具
    pub ip: Option<String>,
    /// Pod 网络：`l2`（内核接在控制面提供的二层网段上）、`host`（模拟节点，用宿主的回环地址），空表示没有
    pub podnet: Option<&'static str>,
    /// 节点本地磁盘的大小（MiB，0 表示没有）；有磁盘的节点能跑 `hostPath` 和 `local` 卷
    pub disk_mb: u64,
    /// 开机时找到的设备（HELLO 的 `dev=`，控制面变成节点标签 `ak.agent/dev.<名字>=true`）
    pub devices: Vec<String>,
    /// 节点内核的能力（HELLO 的 `feat=`，比如 `usermode`：能跑 ELF 用户程序）
    pub features: Vec<String>,
}

/// 落在节点本地磁盘上的挂载（`hostPath`、`local` PV）：Pod 里的挂载路径 → 磁盘上的路径前缀。
#[derive(Debug, Clone, PartialEq)]
pub struct LocalMount {
    pub path: String,
    pub prefix: String,
    pub read_only: bool,
    /// 容量上限（字节，0 表示不限）
    pub cap: u64,
}

/// RUN 的 `local=`：一行一个挂载，`挂载路径<TAB>磁盘前缀<TAB>ro|rw<TAB>容量`。
pub fn parse_local_mounts(s: &str) -> Vec<LocalMount> {
    s.lines()
        .filter_map(|l| {
            let mut f = l.split('\t');
            Some(LocalMount {
                path: f.next()?.to_string(),
                prefix: f.next()?.to_string(),
                read_only: f.next()? == "ro",
                cap: f.next().and_then(|c| c.parse().ok()).unwrap_or(0),
            })
        })
        .collect()
}

/// 规整 Pod 里的路径：必须是绝对路径，不能有 `..`，去掉多余的 `/`。
fn clean_path(p: &str) -> Result<String, String> {
    if !p.starts_with('/') {
        return Err(format!("{p}: path must be absolute"));
    }
    let mut parts = Vec::new();
    for c in p.split('/') {
        match c {
            "" | "." => {}
            ".." => return Err(format!("{p}: '..' is not allowed")),
            c => parts.push(c),
        }
    }
    Ok(format!("/{}", parts.join("/")))
}

/// 服务型 Pod 收到的一个请求（Pod 网络上的入站连接）。
#[derive(Debug, Clone, Default)]
pub struct Incoming {
    /// 平台内部的连接号，回响应时用
    pub conn: u32,
    /// 连接打到的本地地址（这个 Pod 的 IP）；空表示不知道，只按端口找
    pub ip: String,
    pub port: u16,
    pub method: String,
    pub path: String,
    pub body: String,
    /// 发起方节点上的 agent 写的 `X-AK-Source`（`命名空间/Pod 名`），NetworkPolicy 按它判断
    pub source: String,
}

/// 服务型 Pod 的端口按什么收请求。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Proto {
    /// HTTP/1.1：一个请求跑一次程序，输出是响应体
    Http,
    /// 原始 TCP（端口名 `tcp` / `tcp-…`）：读到对方关掉写方向或停顿，整段字节是请求（方法 `TCP`），
    /// 输出原样写回后关闭
    Tcp,
    /// 按行的交互式 TCP（端口名 `line` / `line-…`）：连接一直开着，每收到一行跑一次程序
    /// （方法 `LINE`，请求体是这一行，不带换行），输出加上换行写回；对方关掉连接时结束
    Line,
    /// UDP（`protocol: UDP` 的端口）：每个数据报跑一次程序（方法 `UDP`），输出作为一个数据报回给发送方
    Udp,
}

impl Proto {
    pub fn parse(s: &str) -> Proto {
        match s {
            "tcp" => Proto::Tcp,
            "line" => Proto::Line,
            "udp" => Proto::Udp,
            _ => Proto::Http,
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            Proto::Http => "http",
            Proto::Tcp => "tcp",
            Proto::Line => "line",
            Proto::Udp => "udp",
        }
    }
}

/// 按行协议的一条输出：末尾没有换行时补一个。
fn line_out(mut s: String) -> String {
    if !s.ends_with('\n') {
        s.push('\n');
    }
    s
}

/// 整段字节按行拆开（最后一行可以不带换行；`\r\n` 也算一行）。
fn split_lines(body: &str) -> Vec<String> {
    body.split_inclusive('\n')
        .map(|l| l.trim_end_matches('\n').trim_end_matches('\r').to_string())
        .collect()
}

/// 节点上一个服务型 Pod（Pod 规格里写了 `ports`）：一直处于 Running，每来一个请求跑一次程序。
struct Server {
    id: u64,
    proto: Proto,
    /// 这个 Pod 自己的 IP（RUN 的 `podip=`；老的控制面不给时是节点的 Pod IP）
    ip: String,
    port: u16,
    fuel: u64,
    mem: usize,
    caps: Vec<String>,
    env: BTreeMap<String, String>,
    src: String,
    /// NetworkPolicy：允许访问的来源（`命名空间/Pod 名`）；None 表示不限
    allow: Option<Vec<String>>,
    /// NetworkPolicy：这个 Pod 自己发请求时的出站白名单
    egress: Option<String>,
    /// 落在节点磁盘上的挂载
    local: Vec<LocalMount>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookPoint {
    Boot,
    TaskStart,
    ToolCall,
    TaskExit,
    Heartbeat,
}

impl HookPoint {
    pub fn parse(s: &str) -> Option<HookPoint> {
        Some(match s {
            "boot" => HookPoint::Boot,
            "task.start" => HookPoint::TaskStart,
            "tool.call" => HookPoint::ToolCall,
            "task.exit" => HookPoint::TaskExit,
            "heartbeat" => HookPoint::Heartbeat,
            _ => return None,
        })
    }
    pub fn name(self) -> &'static str {
        match self {
            HookPoint::Boot => "boot",
            HookPoint::TaskStart => "task.start",
            HookPoint::ToolCall => "tool.call",
            HookPoint::TaskExit => "task.exit",
            HookPoint::Heartbeat => "heartbeat",
        }
    }
    pub fn can_deny(self) -> bool {
        matches!(self, HookPoint::TaskStart | HookPoint::ToolCall)
    }
}

/// Hook 可用的权限：不允许在 Hook 里再 `ask`，避免拦截路径上出现阻塞的网络往返。
pub const HOOK_CAPS: &[&str] = &["kv", "notify"];
/// 节点支持的任务权限。
pub const TASK_CAPS: &[&str] = &["kv", "ask", "notify", "call", "api", "http", "tcp", "udp"];

const HOOK_LIMITS: Limits = Limits {
    fuel: 20_000,
    max_stack: 256,
    max_rstack: 64,
    max_out: 4096,
    max_str: 4096,
    max_mem: 0,
};
const MAX_HOOKS: usize = 64;
const MAX_FUEL: u64 = 10_000_000;
const ASK_TIMEOUT_SECS: u64 = 120;
const HELLO_EVERY: u64 = 3;
const HB_EVERY: u64 = 5;
const MAX_LINE: usize = 256 * 1024;

pub struct Hook {
    pub id: u64,
    pub point: HookPoint,
    pub owner: String,
    pub prog: Program,
    pub fires: u64,
    pub denies: u64,
}

/// 节点 agent 的全部可变状态，按借用需要拆成几块。
pub struct Agent {
    pub info: NodeInfo,
    io: Io,
    kv: BTreeMap<String, String>,
    hooks: Vec<Hook>,
    registered: bool,
    last_hello: Option<u64>,
    last_hb: u64,
    pub tasks_done: u64,
    boot_fired: bool,
    /// 节点支持的隔离运行时（内核在 L2 自检通过后装上）
    pub isolator: Option<alloc::boxed::Box<dyn Isolator>>,
    /// 下一个任务的内存上限（RUN 的 `mem=`，来自 Pod 的 `limits.memory`；0 不限）
    task_mem: usize,
    /// 本节点上的服务型 Pod
    servers: Vec<Server>,
    /// 下一个任务的 NetworkPolicy 出站白名单（RUN 的 `egress=`；None 不限）
    task_egress: Option<String>,
    /// 下一个任务的输出要实时送回控制面（RUN 的 `stream=1`：exec、带 stdin 的 Pod）
    task_stream: bool,
    /// 控制面分配的 Pod IP
    pod_ip: Option<String>,
    /// 当前任务是这个 Pod 的第几次运行（RUN 的 `run=`，RESULT 原样带回）
    task_run: u64,
    /// 当前任务落在节点磁盘上的挂载（RUN 的 `local=`）
    task_local: Vec<LocalMount>,
    /// 用户态程序运行时（内核的 ring 3 进程）；没有时 Pod 的 `binary` 直接失败
    pub procs: Option<alloc::boxed::Box<dyn ProcessRuntime>>,
    /// 下一个任务是用户态程序（RUN 的 `bin=`：Pod 里的路径）和它的参数（`args=`）
    task_bin: Option<(String, Vec<String>)>,
    /// 下一个任务的身份（RUN 的 `uid=` / `gid=`，来自 Pod 的 securityContext；默认 root）
    task_uid: u32,
    task_gid: u32,
    /// 上次开机内核崩溃的记录：注册后用 `CRASH` 报告一次
    pub crash: Option<String>,
    /// 刚跑完的用户态程序的退出码（RESULT 的 `code=`）
    last_exit: Option<u8>,
    /// 最近发出的 RESULT：重新注册后再发一遍（控制面换了主副本时，旧主副本可能没来得及复制），
    /// 控制面按 Pod 当前的运行次数去重
    recent: VecDeque<String>,
}

/// 收线缓冲 + 等待 ANSWER 期间积压的其他消息。
struct Io {
    buf: Vec<u8>,
    backlog: VecDeque<String>,
}

impl Io {
    fn read_line(&mut self, link: &mut dyn Link) -> Option<String> {
        while let Some(b) = link.read_byte() {
            if b == b'\n' {
                let line = String::from_utf8_lossy(&self.buf).into_owned();
                self.buf.clear();
                return Some(line);
            }
            if self.buf.len() < MAX_LINE {
                self.buf.push(b);
            }
        }
        None
    }
    fn next(&mut self, link: &mut dyn Link) -> Option<String> {
        self.backlog.pop_front().or_else(|| self.read_line(link))
    }
}

impl Agent {
    pub fn new(info: NodeInfo) -> Agent {
        Agent {
            info,
            io: Io {
                buf: Vec::new(),
                backlog: VecDeque::new(),
            },
            kv: BTreeMap::new(),
            hooks: Vec::new(),
            registered: false,
            last_hello: None,
            last_hb: 0,
            tasks_done: 0,
            boot_fired: false,
            isolator: None,
            task_mem: 0,
            servers: Vec::new(),
            task_egress: None,
            task_stream: false,
            pod_ip: None,
            task_run: 0,
            task_local: Vec::new(),
            procs: None,
            task_bin: None,
            task_uid: 0,
            task_gid: 0,
            crash: None,
            last_exit: None,
            recent: VecDeque::new(),
        }
    }

    pub fn hooks(&self) -> &[Hook] {
        &self.hooks
    }

    fn hello(&self) -> String {
        self.hello_busy(None)
    }

    /// HELLO 带上手上的任务（`busy=` 正在跑的、`serving=` 服务型 Pod），控制面重启或换了主副本后据此接着用，不重跑。
    pub fn hello_busy(&self, busy: Option<u64>) -> String {
        let serving = if self.servers.is_empty() {
            String::from("-")
        } else {
            self.servers
                .iter()
                .map(|s| format!("{}", s.id))
                .collect::<Vec<_>>()
                .join(",")
        };
        let l = Line::new("HELLO")
            .kv("node", &self.info.name)
            .num("cpus", self.info.cpus as u64)
            .num("mem_mb", self.info.mem_mb)
            .kv("vmx", &self.info.vmx)
            .num("nested", self.info.nested as u64)
            .kv("virt", &self.info.virt)
            .kv("l2", &self.info.l2)
            .kv("arch", self.info.arch)
            .kv(
                "caps",
                &TASK_CAPS
                    .iter()
                    .filter(|c| {
                        !matches!(**c, "http" | "tcp" | "udp")
                            || self.info.ip.is_some()
                            || self.info.podnet.is_some()
                    })
                    .copied()
                    .collect::<Vec<_>>()
                    .join(","),
            )
            .kv("ver", ak_proto::VERSION)
            .kv("serving", &serving);
        let l = if self.info.disk_mb > 0 {
            l.num("disk", self.info.disk_mb)
        } else {
            l
        };
        let l = if self.info.devices.is_empty() {
            l
        } else {
            l.kv("dev", &self.info.devices.join(","))
        };
        let l = if self.info.features.is_empty() {
            l
        } else {
            l.kv("feat", &self.info.features.join(","))
        };
        // 最近跑完的任务：结果在 WELCOME 之后重发，控制面先别把它们当成丢了
        let finished: Vec<String> = self
            .recent
            .iter()
            .filter_map(|r| Msg::parse(r).and_then(|m| m.get_u64("task")))
            .map(|id| format!("{id}"))
            .collect();
        let l = if finished.is_empty() {
            l
        } else {
            l.kv("finished", &finished.join(","))
        };
        let l = match busy {
            Some(b) => l.num("busy", b),
            None => l,
        };
        let l = match &self.info.ip {
            Some(ip) => l.kv("ip", ip),
            None => l,
        };
        let l = match self.info.podnet {
            Some(p) => l.kv("podnet", p),
            None => l,
        };
        match &self.info.token {
            Some(t) => l.kv("token", t).finish(),
            None => l.finish(),
        }
    }

    /// 主循环里反复调用：处理收到的消息、注册、心跳。
    pub fn poll(&mut self, link: &mut dyn Link, plat: &mut dyn Platform) {
        let now = plat.uptime_secs();
        if !self.registered && self.last_hello.map_or(true, |t| now >= t + HELLO_EVERY) {
            link.write_str(&self.hello());
            self.last_hello = Some(now);
        }
        if self.registered && now >= self.last_hb + HB_EVERY {
            self.last_hb = now;
            let free = plat.free_mem_mb();
            let pressure = plat.mem_pressure();
            link.write_str(&heartbeat_line(
                &self.info.name,
                0,
                free,
                self.tasks_done,
                self.hooks.len() as u64,
                pressure,
            ));
            self.fire(
                HookPoint::Heartbeat,
                vec![Value::Int(now as i64)],
                link,
                plat,
            );
        }
        let mut handled = false;
        while let Some(line) = self.io.next(link) {
            handled = true;
            self.handle(&line, link, plat);
        }
        // 服务型 Pod 的入站请求：在两个任务之间处理（单核，一次一个）
        if !self.servers.is_empty() {
            while let Some(req) = plat.accept() {
                handled = true;
                self.serve(req, link, plat);
            }
        }
        if !handled {
            plat.idle();
        }
    }

    fn serve(&mut self, mut req: Incoming, link: &mut dyn Link, plat: &mut dyn Platform) {
        raw_source(&mut req);
        let Some(i) = find_server(&self.servers, &req.ip, req.port) else {
            plat.respond(req.conn, 404, "no pod is serving this port\n");
            return;
        };
        let conn = req.conn;
        let (code, out) = self.run_request(i, &req, link, plat);
        plat.respond(conn, code, &out);
    }

    /// 服务型 Pod 处理一个请求：按 NetworkPolicy 检查来源，跑一次程序，返回 (状态码, 响应体)。
    fn run_request(
        &mut self,
        i: usize,
        req: &Incoming,
        link: &mut dyn Link,
        plat: &mut dyn Platform,
    ) -> (u16, String) {
        // 按行的端口收到整段字节（控制面转来的、tcp 工具发来的）：一行一行地跑
        if self.servers[i].proto == Proto::Line && req.method == "TCP" {
            let mut code = 200;
            let mut out = String::new();
            for line in split_lines(&req.body) {
                let one = Incoming {
                    conn: req.conn,
                    ip: req.ip.clone(),
                    port: req.port,
                    method: "LINE".into(),
                    path: String::new(),
                    body: line,
                    source: req.source.clone(),
                };
                let (c, o) = self.run_request(i, &one, link, plat);
                out.push_str(&o);
                if c != 200 {
                    code = c;
                    break;
                }
            }
            return (code, out);
        }
        let s = &self.servers[i];
        if let Some(allow) = &s.allow {
            if !allow.iter().any(|a| *a == req.source) {
                let id = s.id;
                link.write_str(
                    &Line::new("SERVED")
                        .num("task", id)
                        .kv("status", "denied")
                        .text("source", &req.source)
                        .finish(),
                );
                return (403, "denied by NetworkPolicy\n".into());
            }
        }
        let (id, fuel, mem, caps, src) = (s.id, s.fuel, s.mem, s.caps.clone(), s.src.clone());
        self.task_egress = s.egress.clone();
        self.task_local = s.local.clone();
        let mut env = s.env.clone();
        env.insert("REQUEST".into(), req.body.clone());
        env.insert("REQUEST_METHOD".into(), req.method.clone());
        env.insert("REQUEST_PATH".into(), req.path.clone());
        env.insert("REQUEST_SOURCE".into(), req.source.clone());
        if req.conn != 0 {
            env.insert("REQUEST_CONN".into(), format!("{}", req.conn));
        }
        let exec = self.exec_program(id, fuel, mem, &caps, &env, None, &src, link, plat);
        let (code, status, mut out) = match &exec.result {
            Ok(()) => (200, "ok", exec.out.clone()),
            Err(e) => (500, "err", format!("{}error: {e}\n", exec.out)),
        };
        if req.method == "LINE" {
            out = line_out(out);
        }
        link.write_str(
            &Line::new("SERVED")
                .num("task", id)
                .kv("status", status)
                .num("fuel", exec.fuel_used)
                .text("source", &req.source)
                .finish(),
        );
        (code, out)
    }

    fn handle(&mut self, line: &str, link: &mut dyn Link, plat: &mut dyn Platform) {
        let Some(m) = Msg::parse(line) else { return };
        match m.verb {
            "WELCOME" => {
                if let Some(p) = m.get_u64("dns") {
                    plat.set_dns(p as u16);
                }
                if let Some(ip) = m.get("podip") {
                    self.pod_ip = Some(ip.to_string());
                    plat.set_pod_ip(ip);
                }
                // 控制面换了（重启或切换主副本）：HELLO 里报告过服务型 Pod，控制面认的接着跑、
                // 不认的会发 UNSERVE。之前的结果再发一遍，控制面没收到的这次补上。
                for r in self.recent.clone() {
                    link.write_str(&r);
                }
                if !self.registered {
                    self.registered = true;
                    self.last_hb = plat.uptime_secs();
                    plat.console(&format!(
                        "[agent] registered with control plane as {}\n",
                        self.info.name
                    ));
                }
                // 上次开机内核崩溃过：报告一次（控制面记成节点事件），然后在磁盘上标记为已报告
                if let Some(c) = self.crash.take() {
                    link.write_str(
                        &Line::new("CRASH")
                            .kv("node", &self.info.name)
                            .text("text", &c)
                            .finish(),
                    );
                    plat.crash_reported();
                    plat.console(
                        "[agent] reported the previous kernel crash to the control plane\n",
                    );
                }
                if !self.boot_fired {
                    self.boot_fired = true;
                    let name = self.info.name.clone();
                    self.fire(HookPoint::Boot, vec![Value::Str(name)], link, plat);
                }
            }
            // 控制面重启或换了连接：重新注册（Hook 会随 WELCOME 重新下发）
            "RESYNC" => {
                self.registered = false;
                self.last_hello = None;
            }
            "PING" => link.write_str(&Line::new("PONG").kv("node", &self.info.name).finish()),
            "POWER" => {
                // 控制面要求关机 / 重启（akctl node poweroff|reboot）：先回一声，再交给平台
                let action = m.get("action").unwrap_or("off");
                let reply = |st: &str, msg: &str| {
                    Line::new("POWERED")
                        .kv("node", &self.info.name)
                        .kv("action", action)
                        .kv("status", st)
                        .text("msg", msg)
                        .finish()
                };
                // 成功的话 power() 不会返回：先报告，再关机；真的返回了就是失败
                link.write_str(&reply("ok", ""));
                if let Err(e) = plat.power(action) {
                    link.write_str(&reply("err", &e));
                }
            }
            "RUN" => {
                let (Some(id), Some(src)) = (m.get_u64("task"), m.get_text("prog")) else {
                    return;
                };
                let fuel = m.get_u64("fuel").unwrap_or(100_000).min(MAX_FUEL);
                let caps: Vec<&str> = m
                    .get("caps")
                    .map(|c| split_list(c).filter(|c| TASK_CAPS.contains(c)).collect())
                    .unwrap_or_default();
                let caps: Vec<String> = caps.into_iter().map(String::from).collect();
                let env = parse_env(&m.get_text("env").unwrap_or_default());
                let iso = m.get("iso").filter(|s| !s.is_empty()).map(String::from);
                self.task_mem = m.get_u64("mem").unwrap_or(0) as usize;
                self.task_run = m.get_u64("run").unwrap_or(0);
                self.task_local = m
                    .get_text("local")
                    .map(|l| parse_local_mounts(&l))
                    .unwrap_or_default();
                self.task_egress = m.get_text("egress");
                self.task_stream = m.get("stream") == Some("1");
                self.task_uid = m.get_u64("uid").unwrap_or(0) as u32;
                self.task_gid = m.get_u64("gid").unwrap_or(0) as u32;
                self.task_bin = m.get_text("bin").filter(|b| !b.is_empty()).map(|b| {
                    let args = m
                        .get_text("args")
                        .map(|a| a.lines().map(String::from).collect())
                        .unwrap_or_default();
                    (b, args)
                });
                if let Some(port) = m.get_u64("serve") {
                    // 服务型 Pod：不马上跑，在 Pod 网络上监听端口，每来一个请求跑一次
                    let port = port as u16;
                    // 用户态程序还不能当服务型 Pod（每个请求跑一次 AgentScript）
                    let binary = self.task_bin.take().is_some();
                    let reply = |st: &str, msg: &str| {
                        Line::new("SERVING")
                            .num("task", id)
                            .num("port", port as u64)
                            .kv("status", st)
                            .text("msg", msg)
                            .finish()
                    };
                    // 每个 Pod 有自己的 IP；同一个 IP 和端口上旧的服务型 Pod 是控制面已经放弃的
                    // （比如节点短暂失联后被重新调度），换成新的
                    let ip = m
                        .get("podip")
                        .map(String::from)
                        .or_else(|| self.pod_ip.clone())
                        .unwrap_or_default();
                    if let Some(i) = self
                        .servers
                        .iter()
                        .position(|s| s.port == port && (s.ip == ip || s.id == id))
                    {
                        let old = self.servers.remove(i);
                        plat.unlisten(&old.ip, old.port);
                        plat.console(&format!(
                            "[agent] pod task {}: replaced by task {id} on port {port}\n",
                            old.id
                        ));
                    }
                    let proto = match m.get("proto") {
                        Some(p) => Proto::parse(p),
                        None if m.get("raw") == Some("1") => Proto::Tcp,
                        None => Proto::Http,
                    };
                    if binary {
                        link.write_str(&reply(
                            "err",
                            "serving pods (ports) cannot run a user-mode binary yet",
                        ));
                        return;
                    }
                    match plat.listen(&ip, port, proto) {
                        Ok(()) => {
                            plat.console(&format!(
                                "[agent] pod task {id}: serving {} on {ip}:{port}\n",
                                proto.name()
                            ));
                            self.servers.push(Server {
                                id,
                                proto,
                                ip,
                                port,
                                fuel,
                                mem: core::mem::take(&mut self.task_mem),
                                caps,
                                env,
                                src,
                                allow: m.get_text("allow").map(|a| {
                                    a.split(',')
                                        .filter(|x| !x.is_empty())
                                        .map(String::from)
                                        .collect()
                                }),
                                egress: self.task_egress.take(),
                                local: core::mem::take(&mut self.task_local),
                            });
                            link.write_str(&reply("ok", ""));
                        }
                        Err(e) => link.write_str(&reply("err", &e)),
                    }
                    return;
                }
                self.run_task_iso(id, fuel, &caps, &env, iso.as_deref(), &src, link, plat);
            }
            "INVOKE" => {
                // 控制面转来的请求（调用方不在同一个 Pod 网络上，或者来自集群外）
                let (Some(id), Some(call)) = (m.get_u64("task"), m.get_u64("call")) else {
                    return;
                };
                let (code, body) = match self.servers.iter().position(|s| s.id == id) {
                    None => (404, String::from("this pod is not serving on this node\n")),
                    Some(i) => {
                        let req = Incoming {
                            conn: m.get_u64("conn").unwrap_or(0) as u32,
                            ip: self.servers[i].ip.clone(),
                            port: self.servers[i].port,
                            method: m.get("method").unwrap_or("GET").into(),
                            path: m.get_text("path").unwrap_or_else(|| "/".into()),
                            body: m.get_text("body").unwrap_or_default(),
                            source: m.get_text("source").unwrap_or_default(),
                        };
                        self.run_request(i, &req, link, plat)
                    }
                };
                link.write_str(
                    &Line::new("INVOKED")
                        .num("call", call)
                        .num("code", code as u64)
                        .text("body", &body)
                        .finish(),
                );
            }
            "DISKRM" => {
                // 控制面删了 local PV（回收策略 Delete）：清掉磁盘上这个卷的文件
                let Some(prefix) = m
                    .get_text("prefix")
                    .filter(|p| p.starts_with('/') && p.len() > 1)
                else {
                    return;
                };
                let dir = format!("{}/", prefix.trim_end_matches('/'));
                plat.fs_cred(0, 0);
                if let Ok(files) = plat.disk_list(&dir) {
                    let n = files.len();
                    // 有真正目录的磁盘（akfs v2）：文件删完再从深到浅删目录
                    let mut dirs: Vec<String> = vec![prefix.trim_end_matches('/').to_string()];
                    for (f, _) in files {
                        let _ = plat.disk_delete(&f);
                        let mut d = f.as_str();
                        while let Some((parent, _)) = d.rsplit_once('/') {
                            if parent.len() <= dirs[0].len() {
                                break;
                            }
                            dirs.push(parent.to_string());
                            d = parent;
                        }
                    }
                    dirs.sort_by_key(|d| core::cmp::Reverse(d.len()));
                    dirs.dedup();
                    for d in &dirs {
                        let _ = plat.disk_delete(d);
                    }
                    plat.console(&format!(
                        "[agent] removed {n} file(s) under {prefix} from the local disk\n"
                    ));
                }
            }
            "UNSERVE" => {
                let Some(id) = m.get_u64("task") else { return };
                if let Some(i) = self.servers.iter().position(|s| s.id == id) {
                    let s = self.servers.remove(i);
                    plat.unlisten(&s.ip, s.port);
                    plat.console(&format!(
                        "[agent] pod task {id}: stopped serving port {}\n",
                        s.port
                    ));
                }
            }
            "POLICY" => {
                // NetworkPolicy 变了：控制面重新下发某个服务型 Pod 允许的来源
                let Some(id) = m.get_u64("task") else { return };
                if let Some(s) = self.servers.iter_mut().find(|s| s.id == id) {
                    s.allow = m.get_text("allow").map(|a| {
                        a.split(',')
                            .filter(|x| !x.is_empty())
                            .map(String::from)
                            .collect()
                    });
                }
            }
            "HOOK" => {
                let (Some(id), Some(point), Some(src)) =
                    (m.get_u64("id"), m.get("point"), m.get_text("prog"))
                else {
                    return;
                };
                let owner = m.get("owner").unwrap_or("anonymous");
                let caps: Vec<&str> = m
                    .get("caps")
                    .map(|c| split_list(c).collect())
                    .unwrap_or_default();
                let res = self.add_hook(id, point, owner, &caps, &src);
                let reply = match &res {
                    Ok(()) => Line::new("HOOKED").num("id", id).kv("status", "ok"),
                    Err(e) => Line::new("HOOKED")
                        .num("id", id)
                        .kv("status", "err")
                        .text("msg", e),
                };
                plat.console(&match &res {
                    Ok(()) => format!("[hook] #{id} attached at {point} by {owner}\n"),
                    Err(e) => format!("[hook] #{id} rejected: {e}\n"),
                });
                link.write_str(&reply.finish());
            }
            "UNHOOK" => {
                if let Some(id) = m.get_u64("id") {
                    self.hooks.retain(|h| h.id != id);
                    plat.console(&format!("[hook] #{id} detached\n"));
                }
            }
            _ => {}
        }
    }

    /// 校验并安装一个 Hook（权限限定在 [`HOOK_CAPS`] 内）。
    pub fn add_hook(
        &mut self,
        id: u64,
        point: &str,
        owner: &str,
        caps: &[&str],
        src: &str,
    ) -> Result<(), String> {
        let point =
            HookPoint::parse(point).ok_or_else(|| format!("unknown hook point '{point}'"))?;
        if let Some(bad) = caps.iter().find(|c| !HOOK_CAPS.contains(c)) {
            return Err(format!("cap '{bad}' not allowed in hooks"));
        }
        let prog = ak_vm::compile(src, caps)?;
        self.hooks.retain(|h| h.id != id);
        if self.hooks.len() >= MAX_HOOKS {
            return Err("too many hooks".into());
        }
        self.hooks.push(Hook {
            id,
            point,
            owner: owner.into(),
            prog,
            fires: 0,
            denies: 0,
        });
        Ok(())
    }

    fn fire(
        &mut self,
        point: HookPoint,
        ctx: Vec<Value>,
        link: &mut dyn Link,
        plat: &mut dyn Platform,
    ) -> Option<u64> {
        let name = self.info.name.clone();
        fire_hooks(&mut self.hooks, &mut self.kv, &name, point, ctx, link, plat)
    }

    pub fn run_task(
        &mut self,
        id: u64,
        fuel: u64,
        caps: &[String],
        src: &str,
        link: &mut dyn Link,
        plat: &mut dyn Platform,
    ) {
        self.run_task_env(id, fuel, caps, &BTreeMap::new(), src, link, plat)
    }

    /// 运行任务，`env` 是控制面从 Pod 规格（env / ConfigMap / Secret）解析出的环境变量。
    #[allow(clippy::too_many_arguments)]
    pub fn run_task_env(
        &mut self,
        id: u64,
        fuel: u64,
        caps: &[String],
        env: &BTreeMap<String, String>,
        src: &str,
        link: &mut dyn Link,
        plat: &mut dyn Platform,
    ) {
        self.run_task_iso(id, fuel, caps, env, None, src, link, plat)
    }

    /// 运行任务；`iso` 非空时放进对应的隔离运行时（如 `l2`），节点不支持就直接失败。
    #[allow(clippy::too_many_arguments)]
    pub fn run_task_iso(
        &mut self,
        id: u64,
        fuel: u64,
        caps: &[String],
        env: &BTreeMap<String, String>,
        iso: Option<&str>,
        src: &str,
        link: &mut dyn Link,
        plat: &mut dyn Platform,
    ) {
        plat.console(&format!(
            "[agent] task {id}: start (fuel={fuel}, caps={}{})\n",
            caps.join(","),
            iso.map(|i| format!(", runtime={i}")).unwrap_or_default()
        ));
        let mem = core::mem::take(&mut self.task_mem);
        let binary = self.task_bin.is_some();
        let exec = self.exec_program(id, fuel, mem, caps, env, iso, src, link, plat);
        if binary {
            self.last_exit = Some(match (&exec.result, exec.stack.first()) {
                (_, Some(Value::Int(c))) => *c as u8,
                (Ok(()), _) => 0,
                (Err(_), _) => 1,
            });
        }
        self.finish_task(id, exec, link, plat);
    }

    /// 跑一段程序（任务或者服务型 Pod 的一次请求），不发 RESULT。
    #[allow(clippy::too_many_arguments)]
    fn exec_program(
        &mut self,
        id: u64,
        fuel: u64,
        mem: usize,
        caps: &[String],
        env: &BTreeMap<String, String>,
        iso: Option<&str>,
        src: &str,
        link: &mut dyn Link,
        plat: &mut dyn Platform,
    ) -> ak_vm::Exec {
        // 先把隔离器拿出来，免得和下面 TaskHost 对 self 的借用冲突
        let mut isolator = match iso {
            None => None,
            Some(kind) => match self.isolator.take() {
                Some(i) if i.kind() == kind => Some(i),
                other => {
                    self.isolator = other;
                    return failed(format!("runtime {kind} is not available on this node"));
                }
            },
        };
        let caps_ref: Vec<&str> = caps.iter().map(String::as_str).collect();
        let bin = self.task_bin.take();
        let (uid, gid) = (
            core::mem::take(&mut self.task_uid),
            core::mem::take(&mut self.task_gid),
        );
        let mut procs = if bin.is_some() {
            self.procs.take()
        } else {
            None
        };
        let exec = if let Some(hid) = self.fire(
            HookPoint::TaskStart,
            vec![Value::Int(id as i64), Value::Str(src.into())],
            link,
            plat,
        ) {
            failed(format!("denied by hook #{hid} at task.start"))
        } else {
            // 用户态程序不编译 AgentScript
            let compiled = match &bin {
                Some(_) => Ok(None),
                None => ak_vm::compile(src, &caps_ref).map(Some),
            };
            match compiled {
                Err(e) => failed(format!("compile: {e}")),
                Ok(p) => {
                    let lim = Limits {
                        fuel,
                        max_mem: mem,
                        ..Limits::default()
                    };
                    let nhooks = self.hooks.len() as u64;
                    let egress = self.task_egress.take();
                    let hello = self.hello_busy(Some(id));
                    let mounts = core::mem::take(&mut self.task_local);
                    // 节点磁盘上的卷的根目录：hostPath（DirectoryOrCreate）0755，local-path 卷 0777
                    // （和 local-path-provisioner 一样，非 root 的 Pod 也能写），都属于 root
                    plat.fs_cred(0, 0);
                    for m in &mounts {
                        let mode = if m.prefix.starts_with("/local-path/") {
                            0o777
                        } else {
                            0o755
                        };
                        let _ = plat.disk_mkdir(&m.prefix, mode);
                    }
                    let mut host = TaskHost {
                        hello: &hello,
                        mounts: &mounts,
                        task: id,
                        local: &self.servers,
                        pod_ip: self.pod_ip.as_deref(),
                        depth: 0,
                        node_ip: self.info.ip.is_some(),
                        egress: egress.as_deref(),
                        env,
                        last_hb: &mut self.last_hb,
                        done: self.tasks_done,
                        nhooks,
                        node: &self.info.name,
                        kv: &mut self.kv,
                        hooks: &mut self.hooks,
                        io: &mut self.io,
                        link,
                        plat,
                        cancelled: false,
                        stopped: false,
                        stream: core::mem::take(&mut self.task_stream),
                        sent: 0,
                        uid,
                        gid,
                    };
                    match (bin, p) {
                        (Some((path, args)), _) => {
                            run_binary(&mut procs, &mut host, &path, args, &caps_ref, &lim)
                        }
                        (None, Some(p)) => match isolator.as_mut() {
                            // 隔离运行：程序在 L2 里重新编译执行，L1 这里只做了一次预检
                            Some(i) => i
                                .run(src, &caps_ref, &lim, &mut host)
                                .unwrap_or_else(|e| failed(format!("runtime {}: {e}", i.kind()))),
                            None => ak_vm::run(&p, Vec::new(), &lim, &mut host),
                        },
                        (None, None) => failed("nothing to run".into()),
                    }
                }
            }
        };
        if procs.is_some() {
            self.procs = procs;
        }
        if isolator.is_some() {
            self.isolator = isolator;
        }
        exec
    }

    fn finish_task(
        &mut self,
        id: u64,
        exec: ak_vm::Exec,
        link: &mut dyn Link,
        plat: &mut dyn Platform,
    ) {
        self.tasks_done += 1;
        let (status, out) = match &exec.result {
            Ok(()) => ("ok", exec.out.clone()),
            Err(e) => ("err", format!("{}error: {e}\n", exec.out)),
        };
        plat.console(&format!(
            "[agent] task {id}: {status} (fuel used {})\n",
            exec.fuel_used
        ));
        let mut l = Line::new("RESULT")
            .num("task", id)
            .kv("status", status)
            .num("fuel", exec.fuel_used);
        // 用户态程序的退出码（AgentScript 任务没有：控制面按 ok/err 给 0/1）
        if let Some(code) = core::mem::take(&mut self.last_exit) {
            l = l.num("code", code as u64);
        }
        if self.task_run > 0 {
            l = l.num("run", core::mem::take(&mut self.task_run));
        }
        let line = l.text("out", &out).finish();
        link.write_str(&line);
        self.recent.push_back(line);
        while self.recent.len() > 8 {
            self.recent.pop_front();
        }
        self.fire(
            HookPoint::TaskExit,
            vec![
                Value::Int(id as i64),
                Value::Str(status.into()),
                Value::Str(out),
            ],
            link,
            plat,
        );
    }
}

/// 环境变量的线上格式：`名字=值` 一行一个（整体十六进制编码放在 RUN 的 env 字段里）。
/// 按 (IP, 端口) 找服务型 Pod；`ip` 空时只看端口（不知道连接打到哪个地址）。
/// 原始 TCP 的请求：别的节点上的 agent（`tcp` 工具）连 Pod IP 时先发一行 `AK-SOURCE 命名空间/Pod 名`，
/// 和 HTTP 的 `X-AK-Source` 一样给 NetworkPolicy 用；拿掉这一行，剩下的才是请求体。
fn raw_source(req: &mut Incoming) {
    if req.method != "TCP" && req.method != "UDP" {
        return;
    }
    if let Some(rest) = req.body.strip_prefix(RAW_SOURCE) {
        if let Some((src, body)) = rest.split_once('\n') {
            req.source = src.trim().to_string();
            req.body = body.to_string();
        }
    }
}

/// `tcp` 工具连别的 Pod 时的第一行（见 [`raw_source`]）。
pub const RAW_SOURCE: &str = "AK-SOURCE ";

fn find_server(servers: &[Server], ip: &str, port: u16) -> Option<usize> {
    servers
        .iter()
        .position(|s| s.port == port && (ip.is_empty() || s.ip.is_empty() || s.ip == ip))
}

pub fn parse_env(s: &str) -> BTreeMap<String, String> {
    s.lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.to_string(), v.replace("\\n", "\n")))
        .collect()
}

/// 跑一个用户态程序任务：先把 ELF 读出来，再交给进程运行时。
fn run_binary(
    procs: &mut Option<alloc::boxed::Box<dyn ProcessRuntime>>,
    host: &mut TaskHost,
    path: &str,
    args: Vec<String>,
    caps: &[&str],
    lim: &Limits,
) -> Exec {
    let Some(rt) = procs.as_mut() else {
        return failed("this node cannot run user-mode binaries".into());
    };
    let elf = match host.load_binary(path) {
        Ok(b) => b,
        Err(e) => return failed(format!("{path}: {e}")),
    };
    let mut argv = vec![path.to_string()];
    argv.extend(args);
    let (env, mounts, uid, gid) = (host.env, host.mounts, host.uid, host.gid);
    let spec = ProcSpec {
        elf: &elf,
        argv,
        env,
        caps,
        fuel: lim.fuel,
        mem: lim.max_mem,
        mounts,
        uid,
        gid,
        max_out: lim.max_out,
    };
    rt.run(&spec, host).unwrap_or_else(failed)
}

/// 控制面那边的卷（ConfigMap、Secret、PVC）里是文本：程序要 base64 编码以后放进去；
/// 内容本身就以 ELF 魔数开头时原样用。
pub fn decode_binary(text: &[u8]) -> Result<Vec<u8>, String> {
    if text.starts_with(b"\x7fELF") {
        return Ok(text.to_vec());
    }
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0);
    for &c in text {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            b' ' | b'\n' | b'\r' | b'\t' => continue,
            _ => return Err("not an ELF file and not base64 text".into()),
        } as u32;
        acc = acc << 6 | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Ok(out)
}

fn failed(msg: String) -> Exec {
    Exec {
        result: Err(msg),
        out: String::new(),
        fuel_used: 0,
        stack: Vec::new(),
    }
}

/// 依次执行某个 Hook 点上的所有 Hook；可拦截点上第一个拒绝的 Hook id 作为返回值。
fn fire_hooks(
    hooks: &mut [Hook],
    kv: &mut BTreeMap<String, String>,
    node: &str,
    point: HookPoint,
    ctx: Vec<Value>,
    link: &mut dyn Link,
    plat: &mut dyn Platform,
) -> Option<u64> {
    let mut denied = None;
    for h in hooks.iter_mut().filter(|h| h.point == point) {
        h.fires += 1;
        let mut host = HookHost {
            node,
            kv,
            link: &mut *link,
            source: h.id,
        };
        let e = ak_vm::run(&h.prog, ctx.clone(), &HOOK_LIMITS, &mut host);
        let mut text = e.out.clone();
        if let Err(err) = &e.result {
            text.push_str(&format!("hook error: {err}"));
        }
        if !text.is_empty() {
            link.write_str(
                &Line::new("EVENT")
                    .kv("node", node)
                    .kv("source", &format!("hook:{}", h.id))
                    .kv("point", point.name())
                    .text("text", &text)
                    .finish(),
            );
        }
        if point.can_deny() && !e.allows() {
            h.denies += 1;
            plat.console(&format!(
                "[hook] #{} ({}) denied at {}\n",
                h.id,
                h.owner,
                point.name()
            ));
            if denied.is_none() {
                denied = Some(h.id);
            }
        }
    }
    denied
}

fn local_tool(
    t: Tool,
    args: &[Value],
    node: &str,
    kv: &mut BTreeMap<String, String>,
    link: &mut dyn Link,
    source: &str,
) -> Option<Result<Option<Value>, String>> {
    Some(match t {
        Tool::Node => Ok(Some(Value::Str(node.into()))),
        Tool::KvSet => {
            if kv.len() >= 1024 {
                return Some(Err("kv full".into()));
            }
            kv.insert(args[0].to_string(), args[1].to_string());
            Ok(None)
        }
        Tool::KvGet => Ok(Some(Value::Str(
            kv.get(&args[0].to_string()).cloned().unwrap_or_default(),
        ))),
        Tool::Notify => {
            link.write_str(
                &Line::new("EVENT")
                    .kv("node", node)
                    .kv("source", source)
                    .kv("point", "notify")
                    .text("text", &args[0].to_string())
                    .finish(),
            );
            Ok(None)
        }
        _ => return None,
    })
}

struct HookHost<'a> {
    node: &'a str,
    kv: &'a mut BTreeMap<String, String>,
    link: &'a mut dyn Link,
    source: u64,
}

impl Host for HookHost<'_> {
    fn call(&mut self, t: Tool, args: Vec<Value>) -> Result<Option<Value>, String> {
        let src = format!("hook:{}", self.source);
        match local_tool(t, &args, self.node, self.kv, self.link, &src) {
            Some(r) => r,
            None if t == Tool::Clock => Ok(Some(Value::Int(0))),
            None => Err("not available in hooks".into()),
        }
    }
}

struct TaskHost<'a> {
    /// 任务运行中控制面要求重新注册（RESYNC）时发的 HELLO（带 `busy=` 这个任务）
    hello: &'a str,
    /// 落在节点磁盘上的挂载（`hostPath` / `local` 卷）：file 工具在节点上直接读写
    mounts: &'a [LocalMount],
    /// 本节点的服务型 Pod：请求发给自己节点上的 Pod 时就地运行（单核轮询的 agent 不能自己连自己）
    local: &'a [Server],
    pod_ip: Option<&'a str>,
    /// 就地调用的嵌套深度（防止 Pod 自己调用自己没完没了）
    depth: u8,
    /// 节点有上联网卡（有自己的 IP）
    node_ip: bool,
    /// NetworkPolicy 出站白名单（None 不限）
    egress: Option<&'a str>,
    task: u64,
    env: &'a BTreeMap<String, String>,
    last_hb: &'a mut u64,
    done: u64,
    nhooks: u64,
    node: &'a str,
    kv: &'a mut BTreeMap<String, String>,
    hooks: &'a mut Vec<Hook>,
    io: &'a mut Io,
    link: &'a mut dyn Link,
    plat: &'a mut dyn Platform,
    /// 控制面发了 CANCEL（Pod 被删掉、或者已经在别的节点上重跑）
    cancelled: bool,
    /// 控制面发了 STOP（终端里按了 Ctrl-Z）还没发 CONT：下一次 tick 停在那里等
    stopped: bool,
    /// 输出实时送回控制面（`OUT`）：RUN 带 `stream=1`，或者跑着的时候控制面发了 `STREAM`
    /// （有人 attach 或者 `logs -f`）
    stream: bool,
    /// 已经送出去的输出长度
    sent: usize,
    /// Pod 的身份（securityContext.runAsUser / runAsGroup）：节点磁盘上的文件按它检查权限
    uid: u32,
    gid: u32,
}

/// `stdin@` 等一行输入最多等多久（有人在终端前慢慢打字）
const STDIN_TIMEOUT_SECS: u64 = 3600;

/// 被取消的任务的错误信息
pub const CANCELLED: &str = "cancelled by the control plane";

impl Host for TaskHost<'_> {
    fn call(&mut self, t: Tool, args: Vec<Value>) -> Result<Option<Value>, String> {
        // 挂起了就停在这个工具调用之前（大部分时间花在等工具的程序，Ctrl-Z 马上生效）
        self.pause();
        if let Some(why) = self.cancelled() {
            return Err(why);
        }
        let arg0 = args.first().map(|a| a.to_string()).unwrap_or_default();
        let ctx = vec![
            Value::Int(self.task as i64),
            Value::Str(t.name().into()),
            Value::Str(arg0.clone()),
        ];
        if let Some(hid) = fire_hooks(
            self.hooks,
            self.kv,
            self.node,
            HookPoint::ToolCall,
            ctx,
            self.link,
            self.plat,
        ) {
            return Err(format!("denied by hook #{hid}"));
        }
        let src = format!("task:{}", self.task);
        if let Some(r) = local_tool(t, &args, self.node, self.kv, self.link, &src) {
            return r;
        }
        match t {
            Tool::Env => Ok(Some(Value::Str(
                self.env.get(&arg0).cloned().unwrap_or_default(),
            ))),
            Tool::Clock => Ok(Some(Value::Int(self.plat.uptime_secs() as i64))),
            Tool::Ask => self.ask(&arg0).map(|a| Some(Value::Str(a))),
            Tool::Call => {
                let req = args.get(1).map(|a| a.to_string()).unwrap_or_default();
                let line = Line::new("CALL")
                    .num("task", self.task)
                    .kv("svc", &arg0)
                    .text("req", &req)
                    .finish();
                self.wait_answer(line).map(|a| Some(Value::Str(a)))
            }
            Tool::FileGet | Tool::FilePut | Tool::FileDel | Tool::Files => {
                let get = |i: usize| args.get(i).map(|a| a.to_string()).unwrap_or_default();
                // 落在节点磁盘上的卷（hostPath、local）：在这里直接读写
                if let Some(r) = self.local_file(t, &get(0), &get(1)) {
                    return r;
                }
                // 其他卷在控制面：请求经链路送过去，按 Pod 的 volumeMounts 找到卷
                let op = match t {
                    Tool::FileGet => "read",
                    Tool::FilePut => "write",
                    Tool::FileDel => "delete",
                    _ => "list",
                };
                let line = Line::new("FILE")
                    .num("task", self.task)
                    .kv("op", op)
                    .text("path", &get(0))
                    .text("data", &get(1))
                    .finish();
                let r = self.wait_answer(line)?;
                Ok(match t {
                    Tool::FilePut | Tool::FileDel => None,
                    _ => Some(Value::Str(r)),
                })
            }
            Tool::Http => {
                let get = |i: usize| args.get(i).map(|a| a.to_string()).unwrap_or_default();
                let (code, body) = self.http(&get(0).to_uppercase(), &get(1), &get(2))?;
                if (200..300).contains(&code) {
                    Ok(Some(Value::Str(body)))
                } else {
                    let snippet: String = body.chars().take(200).collect();
                    Err(alloc::format!("HTTP {code}: {}", snippet.trim_end()))
                }
            }
            Tool::Stdin | Tool::Key => {
                // 控制面有一行就回一行（带换行），输入结束时回空串；key@ 有按键就回
                let mut line = Line::new("READ").num("task", self.task);
                if t == Tool::Key {
                    line = line.kv("mode", "key");
                }
                self.wait_answer_for(line.finish(), STDIN_TIMEOUT_SECS)
                    .map(|a| Some(Value::Str(a)))
            }
            Tool::TtySet | Tool::TtyGet => {
                // 终端在控制面那一侧（kubectl 的连接上），模式和大小都问控制面
                let mut line = Line::new("TTY").num("task", self.task);
                line = if t == Tool::TtySet {
                    let mode = args.first().map(|a| a.to_string()).unwrap_or_default();
                    line.kv("op", "set").text("mode", &mode)
                } else {
                    line.kv("op", "size")
                };
                let a = self.wait_answer(line.finish())?;
                Ok((t == Tool::TtyGet).then_some(Value::Str(a)))
            }
            Tool::Tcp | Tool::Udp => {
                let get = |i: usize| args.get(i).map(|a| a.to_string()).unwrap_or_default();
                self.tcp(&get(0), &get(1), t == Tool::Udp)
                    .map(|r| Some(Value::Str(r)))
            }
            Tool::Api => {
                // 参数按压栈顺序：方法、路径、请求体；控制面以 Pod 的 ServiceAccount 身份执行
                let get = |i: usize| args.get(i).map(|a| a.to_string()).unwrap_or_default();
                let line = Line::new("API")
                    .num("task", self.task)
                    .kv("method", &get(0).to_uppercase())
                    .text("path", &get(1))
                    .text("body", &get(2))
                    .finish();
                self.wait_answer(line).map(|a| Some(Value::Str(a)))
            }
            _ => Err("unsupported".into()),
        }
    }
    fn tick(&mut self) {
        self.heartbeat();
        // 算得久的任务也要看控制面发来的消息：CANCEL 停下这个任务，RESYNC 重新注册，
        // 本节点服务型 Pod 的请求就地处理（嵌套运行的不看，消息留给外层）
        if self.depth == 0 {
            while let Some(line) = self.io.read_line(self.link) {
                if let Some(m) = Msg::parse(&line) {
                    if m.verb == "CANCEL" && m.get_u64("task") == Some(self.task) {
                        self.cancelled = true;
                        continue;
                    }
                }
                self.serve_while_waiting(Some(line));
            }
            self.serve_while_waiting(None);
            self.pause();
        }
    }

    fn cancelled(&self) -> Option<String> {
        self.cancelled.then(|| CANCELLED.to_string())
    }

    fn flush(&mut self, out: &str) {
        if !self.stream || out.len() <= self.sent {
            return;
        }
        self.link.write_str(
            &Line::new("OUT")
                .num("task", self.task)
                .text("text", &out[self.sent..])
                .finish(),
        );
        self.sent = out.len();
    }
}

fn heartbeat_line(
    node: &str,
    busy: u64,
    free_mb: u64,
    done: u64,
    hooks: u64,
    pressure: bool,
) -> String {
    Line::new("HB")
        .kv("node", node)
        .num("busy", busy)
        .num("free_mb", free_mb)
        .num("done", done)
        .num("hooks", hooks)
        .num("pressure", pressure as u64)
        .finish()
}

impl TaskHost<'_> {
    /// `http` 工具：
    /// - `https://`：经控制面出站（控制面做 TLS 和证书校验，节点内核里没有 TLS）；
    /// - 主机是域名：按 k8s 的 search 规则查 DNS（`web` → `web.<ns>.svc.cluster.local`）；
    /// - 地址落在 Service 段（10.96.0.0/16，也就是 ClusterIP）：交给控制面转给 Service 的后端；
    /// - 其他：节点自己连过去。
    fn http(&mut self, method: &str, url: &str, body: &str) -> Result<(u16, String), String> {
        let (scheme, rest) = url
            .split_once("://")
            .ok_or("URL must start with http:// or https://")?;
        if scheme == "https" {
            return self.http_via_cp("egress", method, url, body, None);
        }
        if scheme != "http" {
            return Err(format!("unsupported URL scheme {scheme}"));
        }
        let hostport = rest.split('/').next().unwrap_or("");
        let host = match hostport.rsplit_once(':') {
            Some((h, _)) => h,
            None => hostport,
        };
        let literal = ak_proto::dns::parse_ipv4(host);
        let ip = self.resolve_host(host)?;
        let source = self.source();
        if ak_proto::dns::is_service_ip(ip) {
            // 发往 ClusterIP 的请求由控制面按 NetworkPolicy 检查
            let (code, body2) = self.http_via_cp("service", method, url, body, Some(ip))?;
            // 状态码 0：后端是服务型 Pod，控制面给出它在 Pod 网络上的地址（kube-proxy 选好的端点），节点直接连过去
            if code == 0 {
                let ep = body2.trim();
                let path = rest.find('/').map(|i| &rest[i..]).unwrap_or("/");
                let target = format!("http://{ep}{path}");
                let a = ep.split(':').next().and_then(ak_proto::dns::parse_ipv4);
                let p = ep
                    .rsplit(':')
                    .next()
                    .and_then(|p| p.parse().ok())
                    .unwrap_or(80);
                if let Some(a) = a {
                    self.check_egress(a, p)?;
                    if let Some(r) = self.local_call(a, p, method, path, body, &source) {
                        return r;
                    }
                }
                return self.net_http(method, &target, body, a, &source);
            }
            return Ok((code, body2));
        }
        let port = hostport
            .rsplit_once(':')
            .and_then(|(_, p)| p.parse().ok())
            .unwrap_or(80);
        self.check_egress(ip, port)?;
        let path = rest.find('/').map(|i| &rest[i..]).unwrap_or("/");
        if let Some(r) = self.local_call(ip, port, method, path, body, &source) {
            return r;
        }
        // 别的 Pod 网络上的 Pod IP（比如模拟节点访问内核节点的 Pod）：连不过去，经控制面转发
        let own = self.pod_ip.and_then(ak_proto::dns::parse_ipv4);
        if ak_proto::dns::is_pod_ip(ip) && own.map(|o| o[..2] != ip[..2]).unwrap_or(true) {
            return self.http_via_cp("pod", method, url, body, Some(ip));
        }
        let r = self.net_http(method, url, body, literal.is_none().then_some(ip), &source);
        // 同一个地址段、但其实在别的宿主机上的 Pod（模拟节点的 127.10.0.0/16 每台机器都有一份；没有覆盖网络
        // 互联的内核节点也一样）：直连不上时经控制面转发
        match r {
            Err(e) if ak_proto::dns::is_pod_ip(ip) && e != CANCELLED => self
                .http_via_cp("pod", method, url, body, Some(ip))
                .map_err(|e2| format!("{e}; via the control plane: {e2}")),
            r => r,
        }
    }

    /// 主机名 → 地址：IP 字面量直接用；域名按 k8s 的 search 规则查 DNS（只有 Pod 网卡的节点经控制面解析）。
    fn resolve_host(&mut self, host: &str) -> Result<[u8; 4], String> {
        if let Some(ip) = ak_proto::dns::parse_ipv4(host) {
            return Ok(ip);
        }
        let ns = self
            .env
            .get("POD_NAMESPACE")
            .cloned()
            .unwrap_or_else(|| "default".into());
        let mut last = format!("cannot resolve {host}");
        let mut found = None;
        if !self.node_ip && self.pod_ip.is_some() {
            // 节点没有上联网卡（只有 Pod 网卡）：经控制面解析
            let a = self.wait_answer(
                Line::new("RESOLVE")
                    .num("task", self.task)
                    .text("name", host)
                    .text("ns", &ns)
                    .finish(),
            )?;
            found = ak_proto::dns::parse_ipv4(a.trim());
        } else {
            for name in ak_proto::dns::candidates(host, &ns) {
                match self.plat.resolve(&name) {
                    Ok(ip) => {
                        found = Some(ip);
                        break;
                    }
                    Err(e) => last = e,
                }
            }
        }
        found.ok_or(last)
    }

    /// 这个 Pod 是谁（`命名空间/Pod 名`），NetworkPolicy 按它判断来源。
    fn source(&self) -> String {
        format!(
            "{}/{}",
            self.env
                .get("POD_NAMESPACE")
                .map(String::as_str)
                .unwrap_or("default"),
            self.env.get("POD_NAME").map(String::as_str).unwrap_or("")
        )
    }

    /// `tcp` 工具：`主机:端口` 和要发的字节。路由和 `http` 一样：ClusterIP 交给控制面选端点
    /// （同一个 Pod 网络上就直连端点），本节点的 Pod 就地跑，别的 Pod 网络经控制面转发，其余节点自己连。
    /// 连 Pod IP 时先发一行 `AK-SOURCE 命名空间/Pod 名`（接收方按它执行 NetworkPolicy）。
    /// `udp` 为 true 时是 `udp` 工具：一个数据报去、一个数据报回，路由一样。
    fn tcp(&mut self, addr: &str, data: &str, udp: bool) -> Result<String, String> {
        let (scheme, method, tool) = if udp {
            ("udp", "UDP", "udp")
        } else {
            ("tcp", "TCP", "tcp")
        };
        let addr = addr
            .strip_prefix("tcp://")
            .or_else(|| addr.strip_prefix("udp://"))
            .unwrap_or(addr);
        let (host, port) = addr
            .rsplit_once(':')
            .ok_or_else(|| format!("{tool} needs host:port, got {addr:?}"))?;
        let port: u16 = port
            .parse()
            .ok()
            .filter(|p| *p > 0)
            .ok_or_else(|| format!("bad port in {addr:?}"))?;
        let ip = self.resolve_host(host)?;
        let source = self.source();
        let text = |a: [u8; 4]| format!("{}.{}.{}.{}", a[0], a[1], a[2], a[3]);
        let via_cp = |code: u16, body: String| match code {
            200 => Ok(body),
            403 => Err(format!("connection to {addr} denied by NetworkPolicy")),
            _ => Err(format!("{}", body.trim_end())),
        };
        let (ip, port) = if ak_proto::dns::is_service_ip(ip) {
            let url = format!("{scheme}://{}:{port}", text(ip));
            let (code, body) = self.http_via_cp("service", method, &url, data, Some(ip))?;
            if code != 0 {
                return via_cp(code, body);
            }
            // 控制面选好的端点（同一个 Pod 网络上）：节点直连
            let ep = body.trim();
            let (a, p) = ep.rsplit_once(':').ok_or("malformed endpoint")?;
            (
                ak_proto::dns::parse_ipv4(a).ok_or("malformed endpoint")?,
                p.parse().map_err(|_| "malformed endpoint")?,
            )
        } else {
            (ip, port)
        };
        self.check_egress(ip, port)?;
        if let Some(r) = self.local_call(ip, port, method, "", data, &source) {
            let (code, body) = r?;
            return via_cp(code, body);
        }
        let own = self.pod_ip.and_then(ak_proto::dns::parse_ipv4);
        let pod = ak_proto::dns::is_pod_ip(ip);
        if pod && own.map(|o| o[..2] != ip[..2]).unwrap_or(true) {
            let url = format!("{scheme}://{}:{port}", text(ip));
            let (code, body) = self.http_via_cp("pod", method, &url, data, Some(ip))?;
            return via_cp(code, body);
        }
        let payload = if pod {
            format!("{RAW_SOURCE}{source}\n{data}")
        } else {
            data.to_string()
        };
        let url = format!("{scheme}://{}:{port}", text(ip));
        match self.net_http(method, &url, &payload, Some(ip), &source) {
            Ok((_, body)) => Ok(body),
            // 直连不上的 Pod IP（在别的宿主机上）：经控制面转发
            Err(e) if pod && e != CANCELLED => {
                let (code, body) = self
                    .http_via_cp("pod", method, &url, data, Some(ip))
                    .map_err(|e2| format!("{e}; via the control plane: {e2}"))?;
                via_cp(code, body)
            }
            Err(e) => Err(e),
        }
    }

    /// 目标是本节点 Pod IP 上的服务型 Pod：直接在这里跑它的程序（和从网络进来的请求一样检查来源、记 SERVED）。
    fn local_call(
        &mut self,
        ip: [u8; 4],
        port: u16,
        method: &str,
        path: &str,
        body: &str,
        source: &str,
    ) -> Option<Result<(u16, String), String>> {
        // 本节点的地址：节点的 Pod IP，或者本节点某个服务型 Pod 的 IP
        let mine = |a: &str| ak_proto::dns::parse_ipv4(a) == Some(ip);
        if !self.pod_ip.is_some_and(mine) && !self.local.iter().any(|s| mine(&s.ip)) {
            return None;
        }
        let text = format!("{}.{}.{}.{}", ip[0], ip[1], ip[2], ip[3]);
        let Some(idx) = find_server(self.local, &text, port) else {
            return Some(Err(format!(
                "connection to {}.{}.{}.{}:{port} refused",
                ip[0], ip[1], ip[2], ip[3]
            )));
        };
        if self.depth >= 4 {
            return Some(Err("too many nested pod-to-pod calls on this node".into()));
        }
        let (code, out) = self.serve_local(idx, method, path, body, source);
        Some(Ok((code, out)))
    }

    /// 被挂起（STOP）：程序停在这里不往下执行，照常心跳、处理别的消息，直到 CONT 或 CANCEL。
    /// 在 tick 和每次调工具之前看一次（嵌套运行的不看）。
    fn pause(&mut self) {
        if self.depth > 0 {
            return;
        }
        while self.stopped && !self.cancelled {
            if let Some(line) = self.io.read_line(self.link) {
                if let Some(m) = Msg::parse(&line) {
                    if m.verb == "CANCEL" && m.get_u64("task") == Some(self.task) {
                        self.cancelled = true;
                        break;
                    }
                }
                self.serve_while_waiting(Some(line));
                continue;
            }
            self.serve_while_waiting(None);
            self.heartbeat();
            self.plat.idle();
        }
    }

    /// 在等待中（等控制面回答、等对方节点回应）照样处理本节点服务型 Pod 的请求：
    /// 从 Pod 网络进来的连接、控制面转来的 INVOKE。别的消息留给主循环。
    fn serve_while_waiting(&mut self, line: Option<String>) {
        if let Some(line) = line {
            let mut handled = false;
            if let Some(m) = Msg::parse(&line) {
                if m.verb == "STREAM" && m.get_u64("task") == Some(self.task) {
                    // 有人要实时看这个任务的输出：下一次 flush 把到目前为止的都送出去
                    self.stream = true;
                    handled = true;
                } else if matches!(m.verb, "STOP" | "CONT") && m.get_u64("task") == Some(self.task)
                {
                    // 作业控制（shell 里的 Ctrl-Z / fg / bg）：在等回答的时候收到的，下一次 tick 生效
                    self.stopped = m.verb == "STOP";
                    handled = true;
                } else if m.verb == "RESYNC" {
                    // 控制面重启或换了主副本：马上重新注册并报告这个任务还在跑，免得被当成丢了重排
                    self.link.write_str(self.hello);
                    handled = true;
                } else if m.verb == "INVOKE" && self.depth < 4 {
                    if let (Some(id), Some(call)) = (m.get_u64("task"), m.get_u64("call")) {
                        if let Some(idx) = self.local.iter().position(|s| s.id == id) {
                            let (code, out) = self.serve_local(
                                idx,
                                m.get("method").unwrap_or("GET"),
                                &m.get_text("path").unwrap_or_else(|| "/".into()),
                                &m.get_text("body").unwrap_or_default(),
                                &m.get_text("source").unwrap_or_default(),
                            );
                            self.link.write_str(
                                &Line::new("INVOKED")
                                    .num("call", call)
                                    .num("code", code as u64)
                                    .text("body", &out)
                                    .finish(),
                            );
                            handled = true;
                        }
                    }
                }
            }
            if !handled {
                self.io.backlog.push_back(line);
            }
        }
        if self.depth < 4 {
            if let Some(mut req) = self.plat.accept() {
                raw_source(&mut req);
                let (code, out) = match find_server(self.local, &req.ip, req.port) {
                    Some(idx) => {
                        self.serve_local(idx, &req.method, &req.path, &req.body, &req.source)
                    }
                    None => (404, "no pod is serving this port\n".into()),
                };
                self.plat.respond(req.conn, code, &out);
            }
        }
    }

    /// 发请求到网络上；平台支持时一边等一边服务本节点的 Pod。
    fn net_http(
        &mut self,
        method: &str,
        url: &str,
        body: &str,
        ip: Option<[u8; 4]>,
        source: &str,
    ) -> Result<(u16, String), String> {
        if !self.plat.http_async() {
            return self.plat.http(method, url, body, ip, source);
        }
        let h = self.plat.http_begin(method, url, body, ip, source)?;
        loop {
            if let Some(r) = self.plat.http_poll(h) {
                return r;
            }
            self.heartbeat();
            let line = self.io.read_line(self.link);
            if self.depth == 0 {
                if let Some(m) = line.as_deref().and_then(Msg::parse) {
                    if m.verb == "CANCEL" && m.get_u64("task") == Some(self.task) {
                        self.cancelled = true;
                        self.plat.http_abort(h);
                        return Err(CANCELLED.into());
                    }
                }
            }
            self.serve_while_waiting(line);
        }
    }

    /// 跑本节点一个服务型 Pod 的程序处理一个请求（检查来源、记 SERVED），返回 (状态码, 响应体)。
    fn serve_local(
        &mut self,
        idx: usize,
        method: &str,
        path: &str,
        body: &str,
        source: &str,
    ) -> (u16, String) {
        if self.local[idx].proto == Proto::Line && method == "TCP" {
            let mut code = 200;
            let mut out = String::new();
            for line in split_lines(body) {
                let (c, o) = self.serve_local(idx, "LINE", "", &line, source);
                out.push_str(&o);
                if c != 200 {
                    code = c;
                    break;
                }
            }
            return (code, out);
        }
        let srv = &self.local[idx];
        if let Some(allow) = &srv.allow {
            if !allow.iter().any(|a| a == source) {
                self.link.write_str(
                    &Line::new("SERVED")
                        .num("task", srv.id)
                        .kv("status", "denied")
                        .text("source", source)
                        .finish(),
                );
                return (403, "denied by NetworkPolicy\n".into());
            }
        }
        let caps: Vec<&str> = srv.caps.iter().map(String::as_str).collect();
        let mut env = srv.env.clone();
        env.insert("REQUEST".into(), body.into());
        env.insert("REQUEST_METHOD".into(), method.into());
        env.insert("REQUEST_PATH".into(), path.into());
        env.insert("REQUEST_SOURCE".into(), source.into());
        let exec = match ak_vm::compile(&srv.src, &caps) {
            Err(e) => failed(format!("compile: {e}")),
            Ok(p) => {
                let lim = Limits {
                    fuel: srv.fuel,
                    max_mem: srv.mem,
                    ..Limits::default()
                };
                let mut host = TaskHost {
                    hello: self.hello,
                    mounts: &srv.local,
                    local: self.local,
                    pod_ip: self.pod_ip,
                    depth: self.depth + 1,
                    node_ip: self.node_ip,
                    egress: srv.egress.as_deref(),
                    task: srv.id,
                    env: &env,
                    last_hb: self.last_hb,
                    done: self.done,
                    nhooks: self.nhooks,
                    node: self.node,
                    kv: self.kv,
                    hooks: self.hooks,
                    io: self.io,
                    link: self.link,
                    plat: self.plat,
                    cancelled: false,
                    stopped: false,
                    stream: false,
                    sent: 0,
                    uid: 0,
                    gid: 0,
                };
                ak_vm::run(&p, Vec::new(), &lim, &mut host)
            }
        };
        let (code, status, mut out) = match &exec.result {
            Ok(()) => (200, "ok", exec.out.clone()),
            Err(e) => (500, "err", format!("{}error: {e}\n", exec.out)),
        };
        if method == "LINE" {
            out = line_out(out);
        }
        self.link.write_str(
            &Line::new("SERVED")
                .num("task", srv.id)
                .kv("status", status)
                .num("fuel", exec.fuel_used)
                .text("source", source)
                .finish(),
        );
        (code, out)
    }

    /// 读用户态程序：节点磁盘上的卷（hostPath、local）直接读字节，其他卷经控制面读文本再 base64 解码。
    fn load_binary(&mut self, path: &str) -> Result<Vec<u8>, String> {
        let p = clean_path(path)?;
        let m = self
            .mounts
            .iter()
            .filter(|m| p == m.path || p.starts_with(&format!("{}/", m.path)))
            .max_by_key(|m| m.path.len())
            .cloned();
        if let Some(m) = m {
            let rel = p[m.path.len()..].trim_start_matches('/');
            let full = format!("{}/{rel}", m.prefix.trim_end_matches('/'));
            self.plat.fs_cred(self.uid, self.gid);
            let b = self.plat.disk_read(&full)?.ok_or("no such file")?;
            return decode_binary(&b);
        }
        match self.call(Tool::FileGet, vec![Value::Str(p)])? {
            Some(Value::Str(t)) => decode_binary(t.as_bytes()),
            _ => Err("not a file".into()),
        }
    }

    /// file 工具访问落在节点磁盘上的挂载；路径不在这类挂载下时返回 None（交给控制面）。
    fn local_file(
        &mut self,
        t: Tool,
        path: &str,
        data: &str,
    ) -> Option<Result<Option<Value>, String>> {
        let path = match clean_path(path) {
            Ok(p) => p,
            Err(e) => return Some(Err(e)),
        };
        let m = self
            .mounts
            .iter()
            .filter(|m| path == m.path || path.starts_with(&format!("{}/", m.path)))
            .max_by_key(|m| m.path.len())?
            .clone();
        let rel = path[m.path.len()..].trim_start_matches('/');
        let prefix = m.prefix.trim_end_matches('/');
        let full = if rel.is_empty() {
            String::from(prefix)
        } else {
            format!("{prefix}/{rel}")
        };
        let writing = matches!(t, Tool::FilePut | Tool::FileDel);
        if writing && m.read_only {
            return Some(Err(format!("{path}: read-only file system")));
        }
        self.plat.fs_cred(self.uid, self.gid);
        Some(match t {
            Tool::FileGet => match self.plat.disk_read(&full) {
                Ok(Some(b)) => Ok(Some(Value::Str(String::from_utf8_lossy(&b).into_owned()))),
                Ok(None) => Err(format!("{path}: no such file")),
                Err(e) => Err(e),
            },
            Tool::FilePut => {
                if rel.is_empty() {
                    return Some(Err(format!("{path}: is a directory")));
                }
                if m.cap > 0 {
                    // 容量按卷里所有文件的大小算（覆盖写时不算旧内容）
                    let used: u64 = match self.plat.disk_list(&format!("{prefix}/")) {
                        Ok(v) => v.iter().filter(|(n, _)| *n != full).map(|(_, l)| *l).sum(),
                        Err(e) => return Some(Err(e)),
                    };
                    self.plat.fs_cred(self.uid, self.gid);
                    if used + data.len() as u64 > m.cap {
                        return Some(Err(format!(
                            "{path}: no space left on device (volume capacity {} bytes)",
                            m.cap
                        )));
                    }
                }
                self.plat.disk_write(&full, data.as_bytes()).map(|_| None)
            }
            Tool::FileDel => match self.plat.disk_delete(&full) {
                Ok(true) => Ok(None),
                Ok(false) => Err(format!("{path}: no such file")),
                Err(e) => Err(e),
            },
            _ if self.plat.disk_readdir(&full).is_some() => {
                // 有真正目录的文件系统（akfs v2）：列这一层，子目录带 /
                self.plat
                    .disk_readdir(&full)
                    .unwrap()
                    .map(|v| Some(Value::Str(v.join("\n"))))
            }
            _ => {
                // 只列一层，子目录带 /（和控制面里的卷一样）
                let dir = format!("{full}/");
                match self.plat.disk_list(&dir) {
                    Err(e) => Err(e),
                    Ok(files) => {
                        let mut names: Vec<String> = files
                            .iter()
                            .filter_map(|(n, _)| {
                                let r = n.strip_prefix(&dir)?;
                                Some(match r.split_once('/') {
                                    Some((d, _)) => format!("{d}/"),
                                    None => r.to_string(),
                                })
                            })
                            .collect();
                        names.dedup();
                        Ok(Some(Value::Str(names.join("\n"))))
                    }
                }
            }
        })
    }

    fn check_egress(&self, ip: [u8; 4], port: u16) -> Result<(), String> {
        match self.egress {
            Some(list) if !ak_proto::policy::allows(list, ip, port) => Err(format!(
                "connection to {}.{}.{}.{}:{port} denied by NetworkPolicy",
                ip[0], ip[1], ip[2], ip[3]
            )),
            _ => Ok(()),
        }
    }

    fn http_via_cp(
        &mut self,
        mode: &str,
        method: &str,
        url: &str,
        body: &str,
        ip: Option<[u8; 4]>,
    ) -> Result<(u16, String), String> {
        let mut line = Line::new("HTTP")
            .num("task", self.task)
            .kv("mode", mode)
            .kv("method", method)
            .text("url", url)
            .text("body", body);
        if let Some(a) = ip {
            line = line.kv("ip", &format!("{}.{}.{}.{}", a[0], a[1], a[2], a[3]));
        }
        // 回答是 "状态码\n响应体"
        let a = self.wait_answer(line.finish())?;
        let (code, rest) = a.split_once('\n').unwrap_or((a.as_str(), ""));
        let code = code
            .trim()
            .parse::<u16>()
            .map_err(|_| "malformed answer from the control plane".to_string())?;
        Ok((code, rest.into()))
    }

    fn heartbeat(&mut self) {
        let now = self.plat.uptime_secs();
        if now >= *self.last_hb + HB_EVERY {
            *self.last_hb = now;
            let free = self.plat.free_mem_mb();
            let pressure = self.plat.mem_pressure();
            self.link.write_str(&heartbeat_line(
                self.node,
                1,
                free,
                self.done,
                self.nhooks,
                pressure,
            ));
        }
    }

    /// 把问题发给控制面，阻塞等待对应的 ANSWER；期间收到的其他消息先积压。
    fn ask(&mut self, prompt: &str) -> Result<String, String> {
        let req = Line::new("ASK")
            .num("task", self.task)
            .text("prompt", prompt)
            .finish();
        self.wait_answer(req)
    }

    /// 发出请求（ASK / CALL），阻塞等待同一任务的 ANSWER；ANSWER 带 error 字段表示失败。
    fn wait_answer(&mut self, request: String) -> Result<String, String> {
        self.wait_answer_for(request, ASK_TIMEOUT_SECS)
    }

    fn wait_answer_for(&mut self, request: String, timeout: u64) -> Result<String, String> {
        self.link.write_str(&request);
        let deadline = self.plat.uptime_secs() + timeout;
        loop {
            if let Some(line) = self.io.read_line(self.link) {
                if let Some(m) = Msg::parse(&line) {
                    if m.verb == "ANSWER" && m.get_u64("task") == Some(self.task) {
                        if let Some(e) = m.get_text("error") {
                            return Err(e);
                        }
                        return m.get_text("text").ok_or_else(|| "bad answer".into());
                    }
                    if m.verb == "CANCEL" && m.get_u64("task") == Some(self.task) && self.depth == 0
                    {
                        self.cancelled = true;
                        return Err(CANCELLED.into());
                    }
                    // 控制面重启或换了副本：新的控制面不知道这个请求。重新注册（报告这个任务还在跑），
                    // 再把请求发一遍
                    if m.verb == "RESYNC" {
                        self.link.write_str(self.hello);
                        self.link.write_str(&request);
                        continue;
                    }
                }
                self.serve_while_waiting(Some(line));
                continue;
            }
            self.serve_while_waiting(None);
            if self.plat.uptime_secs() > deadline {
                return Err("timeout waiting for answer".into());
            }
            self.heartbeat();
            self.plat.idle();
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::collections::VecDeque as Q;

    #[derive(Default)]
    struct Pipe {
        rx: Q<u8>,
        tx: String,
    }
    impl Link for Pipe {
        fn read_byte(&mut self) -> Option<u8> {
            self.rx.pop_front()
        }
        fn write_str(&mut self, s: &str) {
            self.tx.push_str(s)
        }
    }
    impl Pipe {
        fn feed(&mut self, s: &str) {
            self.rx.extend(s.bytes())
        }
        fn take(&mut self) -> String {
            core::mem::take(&mut self.tx)
        }
    }
    struct Clock(u64);
    impl Platform for Clock {
        fn uptime_secs(&mut self) -> u64 {
            self.0
        }
        fn free_mem_mb(&mut self) -> u64 {
            100
        }
        fn console(&mut self, _: &str) {}
    }

    fn agent() -> Agent {
        Agent::new(NodeInfo {
            name: "n1".into(),
            cpus: 1,
            mem_mb: 128,
            vmx: "off".into(),
            virt: "none".into(),
            l2: "skip".into(),
            nested: false,
            arch: "x86_64",
            token: None,
            ip: None,
            podnet: None,
            disk_mb: 0,
            devices: Vec::new(),
            features: Vec::new(),
        })
    }

    fn result_of(tx: &str, task: u64) -> (String, String) {
        for l in tx.lines() {
            let m = Msg::parse(l).unwrap();
            if m.verb == "RESULT" && m.get_u64("task") == Some(task) {
                return (m.get("status").unwrap().into(), m.get_text("out").unwrap());
            }
        }
        panic!("no result in {tx}");
    }

    #[test]
    fn registers_and_runs_tasks() {
        let (mut a, mut p, mut c) = (agent(), Pipe::default(), Clock(0));
        a.poll(&mut p, &mut c);
        assert!(p.take().starts_with("HELLO node=n1"));
        p.feed("WELCOME node=n1\n");
        p.feed(
            &Line::new("RUN")
                .num("task", 7)
                .kv("caps", "kv")
                .text("prog", "\"k\" 42 kv! \"k\" kv@ node cat .")
                .finish(),
        );
        a.poll(&mut p, &mut c);
        assert_eq!(result_of(&p.take(), 7), ("ok".into(), "42n1 ".into()));
        c.0 = 10;
        a.poll(&mut p, &mut c);
        assert!(p.take().starts_with("HB node=n1"));
    }

    #[test]
    fn cancel_stops_a_long_running_task() {
        let (mut a, mut p, mut c) = (agent(), Pipe::default(), Clock(0));
        a.poll(&mut p, &mut c);
        p.take();
        p.feed("WELCOME node=n1\n");
        // 一个要跑很久的循环；CANCEL 已经在链路里排着，第一次 tick 就会看到
        p.feed(
            &Line::new("RUN")
                .num("task", 9)
                .num("fuel", 5_000_000)
                .text("prog", "0 2000000 0 do 1 + loop .")
                .finish(),
        );
        p.feed("CANCEL task=9\n");
        a.poll(&mut p, &mut c);
        let out = p.take();
        let (status, text) = result_of(&out, 9);
        assert_eq!(status, "err", "{out}");
        assert!(text.contains("cancelled"), "{text}");
        assert!(
            out.contains("fuel=4096"),
            "stopped at the first tick: {out}"
        );
        // 别的任务的 CANCEL 不影响
        p.feed(
            &Line::new("RUN")
                .num("task", 10)
                .text("prog", "1 2 + .")
                .finish(),
        );
        p.feed("CANCEL task=9\n");
        a.poll(&mut p, &mut c);
        assert_eq!(result_of(&p.take(), 10), ("ok".into(), "3 ".into()));
    }

    /// STOP 挂起正在跑的任务：程序停在下一个 tick，直到 CONT（接着跑完）或 CANCEL（停下）。
    #[test]
    fn stop_pauses_a_task_until_cont_or_cancel() {
        use core::cell::RefCell;
        use std::rc::Rc;
        struct L(Rc<RefCell<Q<u8>>>, String);
        impl Link for L {
            fn read_byte(&mut self) -> Option<u8> {
                self.0.borrow_mut().pop_front()
            }
            fn write_str(&mut self, s: &str) {
                self.1.push_str(s)
            }
        }
        // 挂起期间每 idle 一次计一次数；第 50 次时控制面送来 then 这一行
        struct P {
            rx: Rc<RefCell<Q<u8>>>,
            idles: u32,
            then: &'static str,
        }
        impl Platform for P {
            fn uptime_secs(&mut self) -> u64 {
                0
            }
            fn free_mem_mb(&mut self) -> u64 {
                100
            }
            fn console(&mut self, _: &str) {}
            fn idle(&mut self) {
                self.idles += 1;
                if self.idles == 50 {
                    self.rx.borrow_mut().extend(self.then.bytes());
                }
            }
        }
        for (then, ok, text) in [
            ("CONT task=9\n", "ok", "20000 "),
            ("CANCEL task=9\n", "err", CANCELLED),
        ] {
            let rx = Rc::new(RefCell::new(Q::new()));
            let mut l = L(rx.clone(), String::new());
            let mut plat = P {
                rx: rx.clone(),
                idles: 0,
                then,
            };
            let mut a = agent();
            rx.borrow_mut().extend(b"WELCOME node=n1\n".iter());
            a.poll(&mut l, &mut plat);
            let run = Line::new("RUN")
                .num("task", 9)
                .num("fuel", 5_000_000)
                .text("prog", "0 20000 0 do 1 + loop .")
                .finish();
            // 别的任务的 STOP 不影响；这个任务的 STOP 第一次 tick 就看到
            let feed = format!("{run}STOP task=8\nSTOP task=9\n");
            rx.borrow_mut().extend(feed.bytes());
            plat.idles = 0;
            a.poll(&mut l, &mut plat);
            let (status, out) = result_of(&l.1, 9);
            assert_eq!(status, ok, "{}", l.1);
            assert!(out.contains(text), "{out}");
            assert!(plat.idles >= 50, "waited while stopped: {}", plat.idles);
        }
    }

    /// 假隔离器：在“另一个环境”里重新编译执行，工具调用照样回到 L1 的 host。
    struct FakeL2(u32);
    impl Isolator for FakeL2 {
        fn kind(&self) -> &'static str {
            "l2"
        }
        fn run(
            &mut self,
            src: &str,
            caps: &[&str],
            lim: &Limits,
            host: &mut dyn ak_vm::Host,
        ) -> Result<ak_vm::Exec, String> {
            self.0 += 1;
            let mut e = ak_vm::eval(src, caps, Vec::new(), lim, host);
            e.out = format!("[l2] {}", e.out);
            Ok(e)
        }
    }

    #[test]
    fn isolated_runtime_routes_tools_through_l1() {
        let (mut a, mut p, mut c) = (agent(), Pipe::default(), Clock(0));
        p.feed("WELCOME node=n1\n");
        a.poll(&mut p, &mut c);
        p.take();
        let run = |id: u64| {
            Line::new("RUN")
                .num("task", id)
                .kv("caps", "kv")
                .kv("iso", "l2")
                .text("prog", "\"k\" 7 kv! \"k\" kv@ .")
                .finish()
        };
        // 没装隔离器：直接失败，不会退回到 L1 里跑
        p.feed(&run(1));
        a.poll(&mut p, &mut c);
        let (st, out) = result_of(&p.take(), 1);
        assert_eq!(st, "err");
        assert!(out.contains("runtime l2 is not available"), "{out}");
        // 装上之后在“L2”里跑，kv 写进的是 L1 agent 的记忆
        a.isolator = Some(alloc::boxed::Box::new(FakeL2(0)));
        p.feed(&run(2));
        a.poll(&mut p, &mut c);
        assert_eq!(result_of(&p.take(), 2), ("ok".into(), "[l2] 7 ".into()));
        assert_eq!(a.kv.get("k").map(String::as_str), Some("7"));
        assert!(a.isolator.is_some());
    }

    #[test]
    fn http_tool_goes_through_the_platform() {
        struct Web;
        impl Platform for Web {
            fn uptime_secs(&mut self) -> u64 {
                0
            }
            fn free_mem_mb(&mut self) -> u64 {
                100
            }
            fn console(&mut self, _: &str) {}
            fn http(
                &mut self,
                m: &str,
                url: &str,
                _b: &str,
                ip: Option<[u8; 4]>,
                _source: &str,
            ) -> Result<(u16, String), String> {
                Ok(match (url, ip) {
                    ("http://10.0.2.2/ok", None) => (200, alloc::format!("{m} ok")),
                    ("http://files.example.com/a", Some([10, 0, 2, 2])) => (200, "by name".into()),
                    _ => (404, "not found".into()),
                })
            }
            fn resolve(&mut self, name: &str) -> Result<[u8; 4], String> {
                match name {
                    "web.default.svc.cluster.local" => Ok([10, 96, 0, 10]),
                    "files.example.com" => Ok([10, 0, 2, 2]),
                    _ => Err("no such host".into()),
                }
            }
        }
        let mut a = agent();
        let (mut p, mut w) = (Pipe::default(), Web);
        // 没有 IP 的节点不宣称有 http 工具
        a.poll(&mut p, &mut w);
        let hello = p.take();
        assert!(
            hello.contains("caps=kv,ask,notify,call,api ")
                || hello.contains("caps=kv,ask,notify,call,api\n"),
            "{hello}"
        );
        a.info.ip = Some("10.0.2.15".into());
        assert!(
            a.hello().contains("caps=kv,ask,notify,call,api,http")
                && a.hello().contains("ip=10.0.2.15")
        );
        p.feed("WELCOME node=n1\n");
        a.poll(&mut p, &mut w);
        p.take();
        let run = |id: u64, url: &str| {
            Line::new("RUN")
                .num("task", id)
                .kv("caps", "http")
                .text("prog", &alloc::format!("\"get\" \"{url}\" \"\" http emit"))
                .finish()
        };
        p.feed(&run(1, "http://10.0.2.2/ok"));
        a.poll(&mut p, &mut w);
        assert_eq!(result_of(&p.take(), 1), ("ok".into(), "GET ok".into()));
        p.feed(&run(2, "http://10.0.2.2/nope"));
        a.poll(&mut p, &mut w);
        let (st, out) = result_of(&p.take(), 2);
        assert_eq!(st, "err");
        assert!(out.contains("HTTP 404"), "{out}");
        // 域名：先查 DNS，Host 还是域名
        p.feed(&run(3, "http://files.example.com/a"));
        a.poll(&mut p, &mut w);
        assert_eq!(result_of(&p.take(), 3), ("ok".into(), "by name".into()));
        // Service 名解析到 ClusterIP：交给控制面，回答是 "状态码\n响应体"
        p.feed(&run(4, "http://web/hi"));
        p.feed(
            &ak_proto::Line::new("ANSWER")
                .num("task", 4)
                .text("text", "200\nfrom web")
                .finish(),
        );
        a.poll(&mut p, &mut w);
        let out = p.take();
        assert!(out.contains("HTTP task=4 mode=service method=GET"), "{out}");
        assert!(out.contains("ip=10.96.0.10"), "{out}");
        assert_eq!(result_of(&out, 4), ("ok".into(), "from web".into()));
        // https 经控制面出站
        p.feed(&run(5, "https://secure.example.com/"));
        p.feed(
            &ak_proto::Line::new("ANSWER")
                .num("task", 5)
                .text("text", "503\ndown")
                .finish(),
        );
        a.poll(&mut p, &mut w);
        let out = p.take();
        assert!(out.contains("HTTP task=5 mode=egress"), "{out}");
        assert!(result_of(&out, 5).1.contains("HTTP 503: down"), "{out}");
        p.feed(&run(6, "http://nowhere/"));
        a.poll(&mut p, &mut w);
        assert!(result_of(&p.take(), 6).1.contains("no such host"));
    }

    #[test]
    fn serving_pods_policy_and_egress() {
        #[derive(Default)]
        struct PodPlat {
            ip: String,
            listening: Vec<u16>,
            incoming: Q<Incoming>,
            responses: Vec<(u32, u16, String)>,
        }
        impl Platform for PodPlat {
            fn uptime_secs(&mut self) -> u64 {
                0
            }
            fn free_mem_mb(&mut self) -> u64 {
                100
            }
            fn console(&mut self, _: &str) {}
            fn set_pod_ip(&mut self, ip: &str) {
                self.ip = ip.into();
            }
            fn listen(&mut self, _ip: &str, port: u16, _proto: Proto) -> Result<(), String> {
                self.listening.push(port);
                Ok(())
            }
            fn unlisten(&mut self, _ip: &str, port: u16) {
                self.listening.retain(|p| *p != port);
            }
            fn accept(&mut self) -> Option<Incoming> {
                self.incoming.pop_front()
            }
            fn respond(&mut self, conn: u32, code: u16, body: &str) {
                self.responses.push((conn, code, body.into()));
            }
            fn http(
                &mut self,
                _m: &str,
                _u: &str,
                _b: &str,
                _ip: Option<[u8; 4]>,
                _s: &str,
            ) -> Result<(u16, String), String> {
                Ok((200, "remote".into()))
            }
        }
        let mut a = agent();
        a.info.podnet = Some("l2");
        let (mut p, mut w) = (Pipe::default(), PodPlat::default());
        a.poll(&mut p, &mut w);
        assert!(p.take().contains("podnet=l2"));
        p.feed("WELCOME node=n1 podip=10.244.0.5\n");
        a.poll(&mut p, &mut w);
        p.take();
        assert_eq!(w.ip, "10.244.0.5");
        // 服务型 Pod：只允许 default/good 访问
        p.feed(
            &Line::new("RUN")
                .num("task", 1)
                .num("serve", 8080)
                .text("allow", "default/good")
                .text("prog", "\"from \" emit \"REQUEST_SOURCE\" env@ emit")
                .finish(),
        );
        a.poll(&mut p, &mut w);
        assert!(p.take().contains("SERVING task=1 port=8080 status=ok"));
        assert_eq!(w.listening, [8080]);
        let req = |conn: u32, src: &str| Incoming {
            conn,
            ip: String::new(),
            port: 8080,
            method: "GET".into(),
            path: "/".into(),
            body: String::new(),
            source: src.into(),
        };
        w.incoming.push_back(req(7, "default/good"));
        w.incoming.push_back(req(8, "default/bad"));
        a.poll(&mut p, &mut w);
        a.poll(&mut p, &mut w);
        assert_eq!(w.responses[0], (7, 200, "from default/good".into()));
        assert_eq!(w.responses[1].1, 403);
        let out = p.take();
        assert!(out.contains("SERVED task=1 status=ok"), "{out}");
        assert!(out.contains("SERVED task=1 status=denied"), "{out}");
        // 控制面转来的请求
        p.feed(
            &Line::new("INVOKE")
                .num("task", 1)
                .num("call", 3)
                .kv("method", "GET")
                .text("path", "/")
                .text("body", "")
                .text("source", "default/good")
                .finish(),
        );
        a.poll(&mut p, &mut w);
        assert!(p.take().contains("INVOKED call=3 code=200"));
        // 本节点的 Pod 访问本节点的 Pod IP：就地运行，照样检查来源（这个任务没有 POD_NAME，来源是 "default/"）
        let run = |id: u64, extra: Option<&str>, url: &str| {
            let mut l = Line::new("RUN").num("task", id).kv("caps", "http");
            if let Some(e) = extra {
                l = l.text("egress", e);
            }
            l.text("prog", &alloc::format!("\"GET\" \"{url}\" \"\" http emit"))
                .finish()
        };
        p.feed(&run(2, None, "http://10.244.0.5:8080/"));
        a.poll(&mut p, &mut w);
        let (st, out) = result_of(&p.take(), 2);
        assert_eq!(st, "err");
        assert!(out.contains("HTTP 403"), "{out}");
        p.feed(
            &Line::new("POLICY")
                .num("task", 1)
                .text("allow", "default/good,default/")
                .finish(),
        );
        p.feed(&run(3, None, "http://10.244.0.5:8080/"));
        a.poll(&mut p, &mut w);
        a.poll(&mut p, &mut w);
        assert_eq!(
            result_of(&p.take(), 3),
            ("ok".into(), "from default/".into())
        );
        // 出站白名单
        p.feed(&run(4, Some("10.0.2.0/24:80"), "http://10.0.2.2/x"));
        a.poll(&mut p, &mut w);
        assert_eq!(result_of(&p.take(), 4), ("ok".into(), "remote".into()));
        p.feed(&run(5, Some("10.0.2.0/24:80"), "http://10.0.3.2/x"));
        a.poll(&mut p, &mut w);
        let (st, out) = result_of(&p.take(), 5);
        assert_eq!(st, "err");
        assert!(out.contains("denied by NetworkPolicy"), "{out}");
        // 同一端口换新任务（控制面重新调度过）：旧的让位
        p.feed(
            &Line::new("RUN")
                .num("task", 9)
                .num("serve", 8080)
                .text("prog", "\"v2\" emit")
                .finish(),
        );
        a.poll(&mut p, &mut w);
        assert!(p.take().contains("SERVING task=9 port=8080 status=ok"));
        p.feed("UNSERVE task=9\n");
        a.poll(&mut p, &mut w);
        assert!(w.listening.is_empty());
    }

    #[test]
    fn resync_triggers_new_hello() {
        let (mut a, mut p, mut c) = (agent(), Pipe::default(), Clock(0));
        p.feed("WELCOME node=n1\n");
        a.poll(&mut p, &mut c);
        p.take();
        p.feed("RESYNC\n");
        a.poll(&mut p, &mut c);
        a.poll(&mut p, &mut c);
        assert!(p.take().contains("HELLO node=n1"));
    }

    #[test]
    fn call_waits_for_answer_or_error() {
        let (mut a, mut p, mut c) = (agent(), Pipe::default(), Clock(0));
        p.feed("WELCOME node=n1\n");
        p.feed(
            &Line::new("RUN")
                .num("task", 8)
                .kv("caps", "call")
                .text("prog", "\"echo\" \"ping\" call emit")
                .finish(),
        );
        p.feed(
            &Line::new("ANSWER")
                .num("task", 8)
                .text("text", "pong")
                .finish(),
        );
        p.feed(
            &Line::new("RUN")
                .num("task", 9)
                .kv("caps", "call")
                .text("prog", "\"nope\" \"x\" call emit")
                .finish(),
        );
        p.feed(
            &Line::new("ANSWER")
                .num("task", 9)
                .text("error", "service not found")
                .finish(),
        );
        a.poll(&mut p, &mut c);
        let tx = p.take();
        assert!(tx.contains("CALL task=8 svc=echo"), "{tx}");
        assert_eq!(result_of(&tx, 8), ("ok".into(), "pong".into()));
        assert!(result_of(&tx, 9).1.contains("call: service not found"));
    }

    #[test]
    fn env_is_visible_to_the_task() {
        let (mut a, mut p, mut c) = (agent(), Pipe::default(), Clock(0));
        p.feed("WELCOME node=n1\n");
        p.feed(
            &Line::new("RUN")
                .num("task", 5)
                .text("env", "GREETING=hi\nTARGET=world")
                .text(
                    "prog",
                    "\"GREETING\" env@ \" \" cat \"TARGET\" env@ cat \"NOPE\" env@ cat emit",
                )
                .finish(),
        );
        a.poll(&mut p, &mut c);
        assert_eq!(result_of(&p.take(), 5), ("ok".into(), "hi world".into()));
    }

    #[test]
    fn survives_control_plane_failover_mid_task() {
        let (mut a, mut p, mut c) = (agent(), Pipe::default(), Clock(0));
        p.feed("WELCOME node=n1\n");
        p.feed(
            &Line::new("RUN")
                .num("task", 7)
                .num("run", 2)
                .kv("caps", "ask")
                .text("prog", "\"q?\" ask .")
                .finish(),
        );
        // 任务等回答时控制面换了：重新注册时报告 busy=7，并把 ASK 再发一遍
        p.feed("RESYNC\n");
        p.feed(
            &Line::new("ANSWER")
                .num("task", 7)
                .text("text", "late")
                .finish(),
        );
        a.poll(&mut p, &mut c);
        let tx = p.take();
        assert!(
            tx.lines()
                .any(|l| l.starts_with("HELLO") && l.contains("busy=7") && l.contains("serving=-")),
            "{tx}"
        );
        assert_eq!(tx.matches("ASK task=7").count(), 2, "{tx}");
        assert!(tx.contains("RESULT task=7 status=ok fuel="), "{tx}");
        assert!(tx.contains(" run=2 out="), "{tx}");
        // 重新注册后把最近的结果再发一遍（新的控制面可能没收到）
        p.feed("WELCOME node=n1\n");
        a.poll(&mut p, &mut c);
        assert!(p.take().contains("RESULT task=7 status=ok"));
    }

    #[test]
    fn ask_round_trip_with_backlog() {
        let (mut a, mut p, mut c) = (agent(), Pipe::default(), Clock(0));
        p.feed("WELCOME node=n1\n");
        p.feed(
            &Line::new("RUN")
                .num("task", 1)
                .kv("caps", "ask")
                .text("prog", "\"q?\" ask .")
                .finish(),
        );
        // ANSWER 之前先来一条别的 RUN，应当在 ask 结束后被处理
        p.feed(
            &Line::new("RUN")
                .num("task", 2)
                .text("prog", "1 1 + .")
                .finish(),
        );
        p.feed(
            &Line::new("ANSWER")
                .num("task", 1)
                .text("text", "yes")
                .finish(),
        );
        a.poll(&mut p, &mut c);
        let tx = p.take();
        assert!(tx.contains("ASK task=1"));
        assert_eq!(result_of(&tx, 1).1, "yes ");
        assert_eq!(result_of(&tx, 2).1, "2 ");
    }

    #[test]
    fn unreachable_pod_ip_falls_back_to_the_control_plane() {
        // 模拟节点：127.10.0.0/16 每台机器都有一份，别的机器上的 Pod 直连不上时经控制面转发
        struct NoRoute;
        impl Platform for NoRoute {
            fn uptime_secs(&mut self) -> u64 {
                0
            }
            fn free_mem_mb(&mut self) -> u64 {
                100
            }
            fn console(&mut self, _: &str) {}
            fn http(
                &mut self,
                _m: &str,
                u: &str,
                _b: &str,
                _ip: Option<[u8; 4]>,
                _s: &str,
            ) -> Result<(u16, String), String> {
                Err(alloc::format!("connection to {u} failed: refused"))
            }
        }
        let mut a = agent();
        a.info.podnet = Some("host/b");
        let (mut p, mut w) = (Pipe::default(), NoRoute);
        a.poll(&mut p, &mut w);
        p.feed("WELCOME node=n1 podip=127.10.2.1\n");
        a.poll(&mut p, &mut w);
        p.take();
        p.feed(
            &Line::new("RUN")
                .num("task", 1)
                .kv("caps", "http,tcp")
                .text(
                    "prog",
                    "\"GET\" \"http://127.10.1.2:8080/x\" \"\" http emit \"127.10.1.2:7000\" \"d\" tcp emit",
                )
                .finish(),
        );
        // 控制面的两个回答先排好（任务等回答时从链路上读）
        p.feed(
            &Line::new("ANSWER")
                .num("task", 1)
                .text("text", "200\nvia-cp ")
                .finish(),
        );
        p.feed(
            &Line::new("ANSWER")
                .num("task", 1)
                .text("text", "200\ntcp")
                .finish(),
        );
        a.poll(&mut p, &mut w);
        let out = p.take();
        assert!(out.contains("HTTP task=1 mode=pod method=GET"), "{out}");
        assert!(out.contains("HTTP task=1 mode=pod method=TCP"), "{out}");
        assert_eq!(result_of(&out, 1), ("ok".into(), "via-cp tcp".into()));
    }

    #[test]
    fn raw_tcp_serving_and_tool() {
        #[derive(Default)]
        struct RawPlat {
            raw: Vec<(u16, Proto)>,
            incoming: Q<Incoming>,
            responses: Vec<(u32, u16, String)>,
            sent: Vec<(String, String)>,
        }
        impl Platform for RawPlat {
            fn uptime_secs(&mut self) -> u64 {
                0
            }
            fn free_mem_mb(&mut self) -> u64 {
                100
            }
            fn console(&mut self, _: &str) {}
            fn listen(&mut self, _ip: &str, port: u16, proto: Proto) -> Result<(), String> {
                self.raw.push((port, proto));
                Ok(())
            }
            fn accept(&mut self) -> Option<Incoming> {
                self.incoming.pop_front()
            }
            fn respond(&mut self, conn: u32, code: u16, body: &str) {
                self.responses.push((conn, code, body.into()));
            }
            fn http(
                &mut self,
                _m: &str,
                u: &str,
                b: &str,
                _ip: Option<[u8; 4]>,
                _s: &str,
            ) -> Result<(u16, String), String> {
                self.sent.push((u.into(), b.into()));
                Ok((200, "pong".into()))
            }
        }
        let mut a = agent();
        a.info.podnet = Some("l2");
        let (mut p, mut w) = (Pipe::default(), RawPlat::default());
        a.poll(&mut p, &mut w);
        p.feed("WELCOME node=n1 podip=10.244.0.1\n");
        a.poll(&mut p, &mut w);
        p.take();
        // 原始 TCP 的服务型 Pod：只允许 default/good
        p.feed(
            &Line::new("RUN")
                .num("task", 1)
                .num("serve", 7000)
                .kv("raw", "1")
                .kv("podip", "10.244.0.2")
                .text("allow", "default/good")
                .text(
                    "prog",
                    "\"REQUEST_METHOD\" env@ \" \" cat \"REQUEST\" env@ cat emit",
                )
                .finish(),
        );
        a.poll(&mut p, &mut w);
        assert!(p.take().contains("SERVING task=1 port=7000 status=ok"));
        assert_eq!(w.raw, [(7000, Proto::Tcp)]);
        let req = |conn: u32, body: &str| Incoming {
            conn,
            ip: "10.244.0.2".into(),
            port: 7000,
            method: "TCP".into(),
            path: String::new(),
            body: body.into(),
            source: String::new(),
        };
        // 别的节点上的 agent 先发一行 AK-SOURCE；没有这一行的（集群外的客户端）按策略拒绝
        w.incoming
            .push_back(req(1, &alloc::format!("{RAW_SOURCE}default/good\nhello")));
        w.incoming.push_back(req(2, "hello"));
        a.poll(&mut p, &mut w);
        a.poll(&mut p, &mut w);
        assert_eq!(w.responses[0], (1, 200, "TCP hello".into()));
        assert_eq!(w.responses[1].1, 403);
        let out = p.take();
        assert!(out.contains("SERVED task=1 status=ok"), "{out}");
        // tcp 工具：连本节点的 Pod 就地跑（来源是这个任务，没有 POD_NAME 时是 "default/"，被拒绝）
        let run = |id: u64, prog: &str| {
            Line::new("RUN")
                .num("task", id)
                .kv("caps", "tcp")
                .text("prog", prog)
                .finish()
        };
        p.feed(&run(2, "\"10.244.0.2:7000\" \"x\" tcp emit"));
        a.poll(&mut p, &mut w);
        let (st, out) = result_of(&p.take(), 2);
        assert_eq!(st, "err");
        assert!(out.contains("denied by NetworkPolicy"), "{out}");
        // 别的节点上的 Pod IP：经平台连过去，第一行是 AK-SOURCE
        p.feed(&run(3, "\"10.244.1.2:7000\" \"ping\" tcp emit"));
        a.poll(&mut p, &mut w);
        assert_eq!(result_of(&p.take(), 3), ("ok".into(), "pong".into()));
        assert_eq!(
            w.sent.last().unwrap(),
            &(
                "tcp://10.244.1.2:7000".to_string(),
                alloc::format!("{RAW_SOURCE}default/\nping")
            )
        );
        // udp 工具：同样带 AK-SOURCE，地址是 udp://
        p.feed(
            &Line::new("RUN")
                .num("task", 8)
                .kv("caps", "udp")
                .text("prog", "\"10.244.1.2:53\" \"q\" udp emit")
                .finish(),
        );
        a.poll(&mut p, &mut w);
        assert_eq!(result_of(&p.take(), 8), ("ok".into(), "pong".into()));
        assert_eq!(
            w.sent.last().unwrap(),
            &(
                "udp://10.244.1.2:53".to_string(),
                alloc::format!("{RAW_SOURCE}default/\nq")
            )
        );
        // 集群外的地址：原样发，不加 AK-SOURCE
        p.feed(&run(4, "\"10.0.2.2:6379\" \"PING\" tcp emit"));
        a.poll(&mut p, &mut w);
        assert_eq!(result_of(&p.take(), 4), ("ok".into(), "pong".into()));
        assert_eq!(w.sent.last().unwrap().1, "PING");
        // 没有 caps=tcp 不能用；地址要带端口
        p.feed(
            &Line::new("RUN")
                .num("task", 5)
                .text("prog", "\"10.0.2.2:1\" \"x\" tcp emit")
                .finish(),
        );
        a.poll(&mut p, &mut w);
        assert_eq!(result_of(&p.take(), 5).0, "err");
        p.feed(&run(6, "\"10.0.2.2\" \"x\" tcp emit"));
        a.poll(&mut p, &mut w);
        assert!(result_of(&p.take(), 6).1.contains("host:port"));
        // 按行的端口：每一行跑一次，输出补上换行；整段字节（控制面转来的）按行拆开
        p.feed(
            &Line::new("RUN")
                .num("task", 7)
                .num("serve", 7100)
                .kv("proto", "line")
                .kv("podip", "10.244.0.3")
                .text("prog", "\"<\" \"REQUEST\" env@ cat \">\" cat emit")
                .finish(),
        );
        a.poll(&mut p, &mut w);
        assert!(p.take().contains("SERVING task=7 port=7100 status=ok"));
        assert_eq!(w.raw.last().unwrap(), &(7100, Proto::Line));
        let mut l = req(9, "one");
        l.ip = "10.244.0.3".into();
        l.port = 7100;
        l.method = "LINE".into();
        w.incoming.push_back(l);
        a.poll(&mut p, &mut w);
        assert_eq!(w.responses.last().unwrap(), &(9, 200, "<one>\n".into()));
        p.feed(
            &Line::new("INVOKE")
                .num("task", 7)
                .num("call", 4)
                .kv("method", "TCP")
                .text("path", "")
                .text("body", "a\r\nb\n")
                .text("source", "")
                .finish(),
        );
        a.poll(&mut p, &mut w);
        let out = p.take();
        assert!(out.contains("INVOKED call=4 code=200"), "{out}");
        assert!(
            out.contains(&Line::new("x").text("body", "<a>\n<b>\n").finish()[2..]),
            "{out}"
        );
    }

    #[test]
    fn live_output_and_stdin() {
        let mut a = agent();
        let (mut p, mut w) = (Pipe::default(), Clock(0));
        a.poll(&mut p, &mut w);
        p.take();
        // stream=1：调工具之前把已有的输出送上来；stdin@ 发 READ，等 ANSWER 里的一行
        p.feed(
            &Line::new("RUN")
                .num("task", 1)
                .kv("stream", "1")
                .text("prog", "\"hi \" emit stdin@ emit stdin@ len . \"end\" emit")
                .finish(),
        );
        p.feed(
            &Line::new("ANSWER")
                .num("task", 1)
                .text("text", "x\n")
                .finish(),
        );
        p.feed(&Line::new("ANSWER").num("task", 1).text("text", "").finish());
        a.poll(&mut p, &mut w);
        let out = p.take();
        let first_out = out.find("OUT task=1").expect(&out);
        let first_read = out.find("READ task=1").expect(&out);
        assert!(first_out < first_read, "{out}");
        assert!(
            out.contains(&Line::new("OUT").num("task", 1).text("text", "x\n").finish()),
            "{out}"
        );
        assert_eq!(result_of(&out, 1), ("ok".into(), "hi x\n0 end".into()));
        // 没有 stream=1：不发 OUT，直到控制面发 STREAM，之后第一次 flush 把到目前为止的都送上来
        p.feed(
            &Line::new("RUN")
                .num("task", 2)
                .text("prog", "\"a\" emit stdin@ drop \"b\" emit node drop")
                .finish(),
        );
        p.feed(&Line::new("STREAM").num("task", 2).finish());
        p.feed(&Line::new("ANSWER").num("task", 2).text("text", "").finish());
        a.poll(&mut p, &mut w);
        let out = p.take();
        assert_eq!(out.matches("OUT task=2").count(), 1, "{out}");
        assert!(
            out.contains(&Line::new("OUT").num("task", 2).text("text", "ab").finish()),
            "{out}"
        );
    }

    #[test]
    fn hooks_can_deny_and_observe() {
        let (mut a, mut p, mut c) = (agent(), Pipe::default(), Clock(0));
        p.feed("WELCOME node=n1\n");
        // 策略 Agent：禁止任何任务调用 ask
        p.feed(
            &Line::new("HOOK")
                .num("id", 1)
                .kv("point", "tool.call")
                .kv("owner", "policy")
                .text(
                    "prog",
                    "drop swap drop \"ask\" = if \"blocked ask\" emit 0 else 1 then",
                )
                .finish(),
        );
        // 审计 Agent：记录每个结束的任务
        p.feed(
            &Line::new("HOOK")
                .num("id", 2)
                .kv("point", "task.exit")
                .kv("owner", "audit")
                .kv("caps", "kv")
                .text(
                    "prog",
                    "drop swap \"task \" swap cat \" \" cat swap cat emit",
                )
                .finish(),
        );
        p.feed(
            &Line::new("RUN")
                .num("task", 3)
                .kv("caps", "ask")
                .text("prog", "\"x\" ask .")
                .finish(),
        );
        p.feed(&Line::new("RUN").num("task", 4).text("prog", "5 .").finish());
        a.poll(&mut p, &mut c);
        let tx = p.take();
        assert!(tx.contains("HOOKED id=1 status=ok"));
        let (st, out) = result_of(&tx, 3);
        assert_eq!(st, "err");
        assert!(out.contains("denied by hook #1"), "{out}");
        assert_eq!(result_of(&tx, 4), ("ok".into(), "5 ".into()));
        let events: Vec<String> = tx
            .lines()
            .filter_map(Msg::parse)
            .filter(|m| m.verb == "EVENT")
            .map(|m| m.get_text("text").unwrap())
            .collect();
        assert!(events.contains(&"blocked ask".to_string()), "{events:?}");
        assert!(events.contains(&"task 4 ok".to_string()), "{events:?}");
        assert_eq!(a.hooks()[0].denies, 1);
    }

    #[test]
    fn task_start_hook_denies() {
        let (mut a, mut p, mut c) = (agent(), Pipe::default(), Clock(0));
        a.add_hook(9, "task.start", "guard", &[], "swap drop len 100 <")
            .unwrap();
        a.registered = true;
        p.feed(&Line::new("RUN").num("task", 1).text("prog", "1 .").finish());
        a.poll(&mut p, &mut c);
        assert_eq!(result_of(&p.take(), 1).0, "ok");
        let long = "1 drop ".repeat(30);
        p.feed(&Line::new("RUN").num("task", 2).text("prog", &long).finish());
        a.poll(&mut p, &mut c);
        assert!(result_of(&p.take(), 2).1.contains("denied by hook #9"));
        assert!(a.add_hook(10, "tool.call", "x", &["ask"], "1").is_err());
        assert!(a.add_hook(11, "nope", "x", &[], "1").is_err());
    }
}
