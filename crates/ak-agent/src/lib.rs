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
//! | Hook 点           | 初始栈                         | 能否拦截 |
//! |-------------------|--------------------------------|----------|
//! | `boot`            | 节点名                         | 否       |
//! | `task.start`      | 任务 id, 程序源码              | 能       |
//! | `tool.call`       | 任务 id, 工具名, 第一个参数    | 能       |
//! | `tool.result`     | 任务 id, 工具名, 结果或错误    | 否       |
//! | `model.before`    | 任务 id, 提示词                | 能       |
//! | `model.after`     | 任务 id, 提示词, 回答          | 能       |
//! | `task.exit`       | 任务 id, 状态, 输出            | 否       |
//! | `heartbeat`       | 运行秒数                       | 否       |
//! | `memory.pressure` | 空闲 MiB, 总 MiB               | 否       |
//!
//! 完整的事件内容（全部工具参数、命名空间、Pod 名……）用 `event` 词取，是一个映射。
//! 可拦截的 Hook：程序结束时栈顶为假（0 或空串）即拒绝；栈顶是以 `approval` 开头的字符串时
//! 这次工具调用要人工批准（任务停在这里，等用户经 API / akctl / kubectl 批准或拒绝）。
//! 带命名空间的 Hook 只看这个命名空间里的任务（节点级的点不触发）。
//! Hook 输出的任何文本都会作为 `EVENT` 送回控制面，订阅事件流的 AI Agent 就能看到；
//! 拒绝和要批准的判定另外作为 `AUDIT` 送回，控制面持久化成审计记录。
#![no_std]
extern crate alloc;

mod concurrent;
pub use concurrent::serve;
// 一个任务里的并发：`par` 和模型并行的工具调用
mod lanes;
pub use lanes::{lane_key, LANE_BLOCK, TOOL_LANE_SEQ};
// 节点自己的地址上的 NodePort
mod nodeport;
// 按 Pod 的内存压力（memory.pressure Hook 的 Pod 级触发）
mod podmem;
// Hook 的 kv：持久化在控制面、`cluster/` 的键在节点之间共享
mod hookkv;
pub use hookkv::CLUSTER_PREFIX as HOOK_KV_CLUSTER_PREFIX;
// 服务型 Pod 的请求并发处理（每个请求一个线程，按 Pod 限并发、排队、超时和取消）
mod svcpar;
pub use svcpar::{SVC_DEFAULT_CONC, SVC_DEFAULT_QUEUE, SVC_DEFAULT_TIMEOUT_MS, SVC_NODE_MAX};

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
    /// 不阻塞地推进一下 I/O（内核里推进网络栈）。并发模式下等待前调用，代替 [`Platform::idle`]。
    fn poll_io(&mut self) {}
    /// 开机以来的毫秒数（`ms` 工具、`sleep` 的计时）。
    fn millis(&mut self) -> u64 {
        self.uptime_secs() * 1000
    }
    /// 墙上时间，Unix 秒（`time` 工具）；不知道时是 0。
    fn wall_secs(&mut self) -> u64 {
        0
    }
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
    /// 在节点自己的地址上开一个节点端口（NodePort，见 nodeport.rs）：内核节点是上联网卡的地址和 Pod 网络上
    /// 节点的地址，模拟节点是 `--node-ip`。返回开在了哪些地址上；收到的请求照样从 [`Platform::accept`] 来，
    /// `Incoming::ip` 是这些地址之一，回答照样用 [`Platform::respond`]（可以晚一点回）
    fn node_port_open(&mut self, _port: u16, _proto: Proto) -> Result<Vec<String>, String> {
        Err("this node cannot open node ports".into())
    }
    fn node_port_close(&mut self, _port: u16, _udp: bool) {}
    fn accept(&mut self) -> Option<Incoming> {
        None
    }
    /// 给入站请求回响应并关掉连接（[`Proto::Line`] 的连接写完不关，等下一行）。
    fn respond(&mut self, _conn: u32, _code: u16, _body: &str) {}
    /// Pod 的网络命名空间：地址是 `ip4`（和 `ip6`，空表示没有 IPv6）的 Pod 在这个节点上开始了
    /// （任务开始、服务型 Pod 开始监听之前调）。平台给它一份自己的协议栈状态（地址、端口空间、
    /// 连接表），没有这种能力的平台什么也不做。成对调用，平台按次数计数。
    fn netns_up(&mut self, _ip4: &str, _ip6: &str) {}
    /// 这个 Pod 不用它的网络命名空间了（任务结束、服务型 Pod 停止服务）。
    fn netns_down(&mut self, _ip4: &str) {}
    /// 接下来发起的连接（`http` / `http_begin`、UDP、ping）属于哪个 Pod（它的 IPv4 地址）：
    /// 发往 Pod 网络的流量用这个 Pod 自己的地址作源地址；None 回到节点自己的协议栈。
    fn netns_use(&mut self, _ip4: Option<&str>) {}
    /// 查一个完整域名的 AAAA 记录。
    fn resolve6(&mut self, _name: &str) -> Result<[u8; 16], String> {
        Err("this node cannot resolve IPv6 addresses".into())
    }
    /// 平台给每个 Pod 隔离回环：Pod 发往 127.0.0.0/8、`::1` 的流量只到它自己（内核节点）。
    /// 模拟节点和宿主机共用回环，返回 false。
    fn pod_loopback(&self) -> bool {
        false
    }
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
    /// 同一个运行时还能再同时跑一个任务时，给一个独立的句柄（内核里是另一个 L2 槽；扔掉句柄时还回去）。
    /// 默认没有：任务要等这个运行时空出来。
    fn split(&mut self) -> Option<alloc::boxed::Box<dyn Isolator>> {
        None
    }
    /// 任务线程能在任何 CPU 上跑（默认不能：绑在启动处理器上）
    fn any_cpu(&self) -> bool {
        false
    }
    /// 同 [`Isolator::split`]，但知道任务属于哪个组（Pod 的命名空间）：运行时没有空的实例时，
    /// 可以让同一组的任务共用一个实例（内核里是加入一个在跑的 L2 guest：在它空着的 vCPU 上跑，没有空 vCPU 时
    /// 在已经有任务的 vCPU 上当 guest 的第二个线程）。
    /// 默认就是 `split`。
    fn split_for(&mut self, _group: &str) -> Option<alloc::boxed::Box<dyn Isolator>> {
        self.split()
    }
    /// 运行时的全部容量都经 `split_for` 的句柄发出去（内核的 L2 运行时：每个槽、每个 vCPU 都是句柄）：
    /// `split_for` 给不出句柄时任务等着再要，而不是把运行时本身拿走独占。默认不是。
    fn shared(&self) -> bool {
        false
    }
    /// 下一个任务的 Pod 要几个 CPU（按 `limits.cpu`，没有时按 `requests.cpu`，向上取整到整核，见
    /// [`pod_vcpus`]；0 是没说）：内核的 L2 运行时按它定新开的 guest 有几个 vCPU。默认忽略。
    fn want_vcpus(&mut self, _n: usize) {}
    /// 运行时里的任务能做检查点、能从检查点接着跑（内核的 L2 运行时：guest 里的虚拟机把状态序列化成和 L1 一样的
    /// 检查点，经 [`ak_vm::Host::checkpoint`] 交回；开始时经 [`ak_vm::Host::take_resume`] 拿检查点）。默认不能。
    fn checkpoints(&self) -> bool {
        false
    }
}

/// Pod 的 CPU（毫核：`limits.cpu`，没写时 `requests.cpu`）→ 隔离运行时的 vCPU 数：向上取整到整核，最多 4 个
/// （内核的 L2 guest 最多 4 个 vCPU，另外不超过节点的 CPU 数和 `l2maxvcpus`，由运行时自己再截）。0 是没写
pub fn pod_vcpus(req_milli: u64, lim_milli: u64) -> usize {
    let m = if lim_milli > 0 { lim_milli } else { req_milli };
    m.div_ceil(1000).min(4) as usize
}

/// 并发运行任务的能力：内核里是调度器的内核线程，模拟节点是宿主线程。
///
/// 有了它，节点同时跑多个任务（任务槽 = [`Agent::slots`]），见 [`serve`]。节点 agent 的全部共享状态
/// （kv、Hook、链路、平台、网络栈）由一把大锁（[`Runtime::lock`]）保护；任务的程序在锁外执行
/// （多个任务真正并行），每次调工具、每次 tick 时拿锁。等控制面回答、等网络、`sleep` 时放锁睡眠。
pub trait Runtime: Sync {
    /// 起一个线程跑 `job`。`prio` 0 最高（Pod 用 1–3）；`boot_cpu` 为 true 时要绑在启动处理器上
    /// （L2 沙箱的硬件虚拟化状态只在那个 CPU 上）。起不来时返回 false。
    fn spawn(
        &self,
        name: &str,
        prio: u8,
        boot_cpu: bool,
        job: alloc::boxed::Box<dyn FnOnce() + Send>,
    ) -> bool;
    /// 大锁。
    fn lock(&self);
    fn unlock(&self);
    /// 事件计数：先读 [`Runtime::seq`]、检查条件，不成立再 [`Runtime::wait`]。
    fn seq(&self) -> u64;
    /// 计数还是 `seen` 就睡，最多 `max_ms` 毫秒。调用时不能拿着大锁。
    fn wait(&self, seen: u64, max_ms: u64);
    /// 有新消息、任务结束、设备中断：叫醒等着的线程。
    fn notify(&self);
    /// 单调毫秒（不用拿锁）。
    fn now_ms(&self) -> u64;
    /// 没有事件时最多睡多久再自己看一眼（毫秒）：设备有中断时可以长一些，全靠轮询的平台要短。
    fn poll_ms(&self) -> u64 {
        5
    }
    /// 当前线程（任务线程）和它以后起的线程按 `requests.cpu` / `limits.cpu`（毫核，0 是没写）分 CPU 时间；
    /// 不支持的平台什么也不做
    fn cpu_share(&self, _task: u64, _req_milli: u64, _lim_milli: u64) {}
}

/// 用户态程序（ring 3 进程）的运行时：内核里是 ELF 装载器 + 系统调用（kernel/src/syscall.rs）。
///
/// 程序的工具调用（系统调用 `tool`）、标准输入、睡眠时的心跳都经 `host` 回到 agent，
/// 和 AgentScript 任务走同一套权限检查和 Hook。退出码放在返回的 `Exec::stack[0]`。
///
/// 并发模式下几个任务线程同时跑各自的程序，所以 `run` 只拿 `&self`。`host` 是拿着大锁的宿主：
/// 运行时执行用户代码之前用 [`ProcSpec::rt`] 放开大锁，陷入内核以后再拿回来。
pub trait ProcessRuntime {
    fn run(&self, spec: &ProcSpec, host: &mut dyn ak_vm::Host) -> Result<ak_vm::Exec, String>;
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
    /// 并发模式的运行时（大锁）：用户代码在锁外执行；None 是单线程模式
    pub rt: Option<&'static dyn Runtime>,
    /// OCI 镜像的容器（RUN 的 `img=`）：这时 `elf` 是空的，程序按 `argv[0]` 在镜像的根文件系统里找，
    /// 用 Linux 的系统调用 ABI 跑（内核的 linux.rs）
    pub image: Option<ImageRun>,
}

/// OCI 镜像容器的运行参数（RUN 的 `img=`，一行一项：`rootfs sha256:…`、`size N`、`image 名字@摘要`、
/// `cwd /工作目录`、`remote /挂载路径 ro|rw`、`resolv resolv.conf 的一行`、`hosts IP 名字…`）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ImageRun {
    /// 根文件系统归档的摘要：节点按它向控制面要内容（`IMAGE`），收齐后校验
    pub rootfs: String,
    pub size: u64,
    /// 镜像（`名字@sha256:…`，日志用）
    pub image: String,
    /// 工作目录（镜像的 WorkingDir，或者 Pod 的 workingDir）
    pub cwd: String,
    /// 落在控制面的卷（ConfigMap、Secret、PVC、emptyDir）挂在 Pod 里的路径和是否只读
    pub remote: Vec<(String, bool)>,
    /// 容器的 `/etc/resolv.conf`（`resolv 一行`，控制面按 dnsPolicy / dnsConfig 生成）；空的时候不写
    pub resolv: Vec<String>,
    /// `spec.hostAliases`（`hosts IP 名字…`），接在 `/etc/hosts` 后面
    pub hosts: Vec<String>,
    /// 容器名（`name 名字`；老的控制面不发，是空的）
    pub name: String,
    /// Pod 的 restartPolicy（`restart Always|OnFailure|Never`）：多容器 Pod 由节点按它重启容器
    pub restart: String,
    /// 多容器 Pod 的其余容器（RUN 的 `ctrs=`）：initContainers、sidecar（`restartPolicy: Always` 的
    /// init 容器）和 `containers[1..]`。空的时候是只有一个容器的 Pod（照旧由控制面重启）
    pub more: Vec<CtrRun>,
    /// `terminationGracePeriodSeconds`（`grace 秒`）：多容器 Pod 的主容器都结束以后，sidecar 收到 SIGTERM
    /// 后最多再等多久
    pub grace: Option<u64>,
    /// Pod 的 `requests.memory`（`memreq 字节`）：节点按 Kubernetes 的 LimitedSwap 规则算 Pod 能用多少交换区，
    /// 按 kubelet 的公式算 Burstable Pod 的 `oom_score_adj`
    pub mem_req: u64,
    /// Pod 的 QoS 类（`qos Guaranteed|Burstable|BestEffort`；老的控制面不发，是空的）
    pub qos: String,
}

/// 多容器 Pod 里的一个容器（RUN 的 `ctrs=` 一行一个，每行是一条 `CTR kind= name= …` 消息的格式）
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CtrRun {
    /// `init`（按顺序跑完一个再下一个）、`sidecar`（init 容器里 `restartPolicy: Always` 的，一直跑）、
    /// `main`（`containers[]`，一起跑）
    pub kind: String,
    pub name: String,
    /// argv（argv[0] 是命令，在这个容器的镜像里按 PATH 找）
    pub argv: Vec<String>,
    pub env: BTreeMap<String, String>,
    /// 这个容器落在节点磁盘上的挂载
    pub local: Vec<LocalMount>,
    pub uid: u32,
    pub gid: u32,
    /// `resources.limits.memory`（字节，0 是跟 Pod 的一样）
    pub mem: usize,
    /// 镜像的参数（和 `img=` 一样的写法）
    pub img: ImageRun,
}

impl CtrRun {
    /// `ctrs=` 的内容：一行一个容器
    pub fn parse_all(s: &str) -> Vec<CtrRun> {
        s.lines()
            .filter_map(Msg::parse)
            .filter(|m| m.verb == "CTR")
            .map(|m| CtrRun {
                kind: m.get("kind").unwrap_or("main").into(),
                name: m.get("name").unwrap_or("").into(),
                argv: m
                    .get_text("argv")
                    .map(|a| a.lines().map(String::from).collect())
                    .unwrap_or_default(),
                env: parse_env(&m.get_text("env").unwrap_or_default()),
                local: m
                    .get_text("local")
                    .map(|l| parse_local_mounts(&l))
                    .unwrap_or_default(),
                uid: m.get_u64("uid").unwrap_or(0) as u32,
                gid: m.get_u64("gid").unwrap_or(0) as u32,
                mem: m.get_u64("mem").unwrap_or(0) as usize,
                img: ImageRun::parse(&m.get_text("img").unwrap_or_default()),
            })
            .collect()
    }
}

impl ImageRun {
    pub fn parse(s: &str) -> ImageRun {
        let mut r = ImageRun {
            cwd: "/".into(),
            ..ImageRun::default()
        };
        for l in s.lines() {
            let (k, v) = l.split_once(' ').unwrap_or((l, ""));
            match k {
                "rootfs" => r.rootfs = v.into(),
                "size" => r.size = v.parse().unwrap_or(0),
                "image" => r.image = v.into(),
                "cwd" if v.starts_with('/') => r.cwd = v.into(),
                "remote" => {
                    let (p, ro) = v.rsplit_once(' ').unwrap_or((v, "rw"));
                    r.remote.push((p.into(), ro == "ro"));
                }
                "resolv" => r.resolv.push(v.into()),
                "hosts" => r.hosts.push(v.into()),
                "name" => r.name = v.into(),
                "restart" => r.restart = v.into(),
                "grace" => r.grace = v.parse().ok(),
                "memreq" => r.mem_req = v.parse().unwrap_or(0),
                "qos" => r.qos = v.into(),
                _ => {}
            }
        }
        r
    }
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
    /// 连接的对端地址（IPv4 或 IPv6 文本，不带端口）；空表示不知道（比如经控制面转来的请求）。
    /// 每个 Pod 有自己的网络命名空间时，这就是发起方 Pod 的 IP，NetworkPolicy 优先按它判断
    pub peer: String,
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
#[derive(Clone)]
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
    /// 这个 Pod 的 IPv6 地址（RUN 的 `podip6=`；空表示单栈）
    ip6: String,
    /// 每个请求的治理设置（RUN 里的 budget= approve= maxstr= …）：每个请求从这一份开始（预算按请求算）
    opts: TaskOpts,
    /// Pod 的身份（securityContext.runAsUser / runAsGroup）
    uid: u32,
    gid: u32,
    /// 并发模式下同时处理几个请求、最多排队几个、每个请求最多多久（毫秒，0 不限），见 svcpar.rs
    conc: u32,
    qmax: u32,
    timeout_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookPoint {
    Boot,
    TaskStart,
    ToolCall,
    TaskExit,
    Heartbeat,
    ToolResult,
    ModelBefore,
    ModelAfter,
    MemoryPressure,
}

/// 节点上的 Hook 点（控制面上还有 `admission` 和 `schedule`，不下发到节点）。
pub const NODE_HOOK_POINTS: &[HookPoint] = &[
    HookPoint::Boot,
    HookPoint::TaskStart,
    HookPoint::ToolCall,
    HookPoint::TaskExit,
    HookPoint::Heartbeat,
    HookPoint::ToolResult,
    HookPoint::ModelBefore,
    HookPoint::ModelAfter,
    HookPoint::MemoryPressure,
];

impl HookPoint {
    pub fn parse(s: &str) -> Option<HookPoint> {
        NODE_HOOK_POINTS.iter().copied().find(|p| p.name() == s)
    }
    pub fn name(self) -> &'static str {
        match self {
            HookPoint::Boot => "boot",
            HookPoint::TaskStart => "task.start",
            HookPoint::ToolCall => "tool.call",
            HookPoint::TaskExit => "task.exit",
            HookPoint::Heartbeat => "heartbeat",
            HookPoint::ToolResult => "tool.result",
            HookPoint::ModelBefore => "model.before",
            HookPoint::ModelAfter => "model.after",
            HookPoint::MemoryPressure => "memory.pressure",
        }
    }
    pub fn can_deny(self) -> bool {
        matches!(
            self,
            HookPoint::TaskStart
                | HookPoint::ToolCall
                | HookPoint::ModelBefore
                | HookPoint::ModelAfter
        )
    }
    /// 节点级的点：不属于某个任务，带命名空间的 Hook 不触发
    pub fn node_level(self) -> bool {
        matches!(
            self,
            HookPoint::Boot | HookPoint::Heartbeat | HookPoint::MemoryPressure
        )
    }
}

/// 一次 Hook 判定的结果
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Allow,
    Deny(u64),
    /// 要人工批准：(Hook id, 理由)
    Approval(u64, String),
}

/// Hook 可用的权限：不允许在 Hook 里再 `ask`，避免拦截路径上出现阻塞的网络往返。
pub const HOOK_CAPS: &[&str] = &["kv", "notify"];
/// 节点支持的任务权限。
pub const TASK_CAPS: &[&str] = &[
    "kv", "ask", "notify", "call", "api", "http", "tcp", "udp", "ping",
    // 消息总线 / 发现 / 委派：在控制面做（agentbus.rs），节点只转发
    "bus", "delegate",
];

const HOOK_LIMITS: Limits = Limits {
    fuel: 20_000,
    max_stack: 256,
    max_rstack: 64,
    max_out: 4096,
    max_str: ak_vm::DEFAULT_MAX_STR,
    max_mem: 0,
    max_items: 4096,
};
const MAX_HOOKS: usize = 64;
const MAX_FUEL: u64 = 10_000_000;
const ASK_TIMEOUT_SECS: u64 = 120;
/// ask / chat / agent 等模型的时间：控制面在等模型时每隔一段时间发 KEEPALIVE，收到就再等 [`KEEPALIVE_GRACE_SECS`]
const MODEL_TIMEOUT_SECS: u64 = 150;
const KEEPALIVE_GRACE_SECS: u64 = 90;
/// Pod 导出给模型的词每次调用的燃料
const WORD_FUEL: u64 = 200_000;
const HELLO_EVERY: u64 = 3;
const HB_EVERY: u64 = 5;
/// 一行消息的上限：检查点（RUN 的 resume=、CKPT）和大字符串都按十六进制编码，体积翻倍
const MAX_LINE: usize = 2 * 1024 * 1024;
/// 检查点的上限（编码前）；更大的不存，任务照常跑，只是不能接着跑
pub const MAX_CHECKPOINT: usize = 384 * 1024;
/// 等人工批准的默认时长（秒）
pub const APPROVAL_TIMEOUT_SECS: u64 = 600;
/// `sleep` 最多睡一天
const MAX_SLEEP_MS: i64 = 86_400_000;

pub struct Hook {
    pub id: u64,
    pub point: HookPoint,
    pub owner: String,
    /// 注册这个 Hook 的用户（控制面认证过的身份）
    pub user: String,
    /// 只看这个命名空间的任务（None 是全集群）
    pub ns: Option<String>,
    pub prog: Program,
    pub fires: u64,
    pub denies: u64,
}

/// 一个任务的治理和可靠性设置（RUN 里带来，来自 Pod 的 `spec.agent`）。
#[derive(Debug, Clone, Default)]
pub struct TaskOpts {
    /// 检查点 + 幂等键（`spec.agent.checkpoint: true`）
    pub ckpt: bool,
    /// 字符串上限（0 是默认的 64 KiB）
    pub max_str: usize,
    /// 每种工具最多调用多少次（`*` 是全部工具加起来）
    pub budget: BTreeMap<String, u64>,
    /// 调用前要人工批准的工具
    pub approve: Vec<String>,
    pub approve_timeout: u64,
    /// 从这个检查点接着跑
    pub resume: Option<String>,
    /// 已经调用过的工具次数（检查点恢复时从检查点来）；每次调用的编号，也就是幂等键
    pub seq: u64,
    /// 每种工具已经调用的次数（预算按它算，检查点里带着）
    pub counts: BTreeMap<String, u64>,
    /// 这是 Pod 的第几次运行（CKPT 带上，控制面按它丢掉旧运行的检查点）
    pub run: u64,
    /// 正在执行模型要的一次工具调用（`TOOLCALL`）：里面的等待不处理下一个 TOOLCALL，放进 `deferred`
    /// 留给外层的 `agent`
    pub in_model_tool: bool,
    pub deferred: VecDeque<String>,
    /// 控制面上数的工具配额管着的工具（RUN 的 `quota=`，`*` 是全部）：调用前先问控制面
    pub quota: Vec<String>,
    /// 这次运行上一次发出去的检查点（seq, 状态）：下一次只发和它不同的部分（增量检查点）
    pub ckpt_last: Option<(u64, String)>,
    /// 这次运行发了几次检查点（每 [`CKPT_FULL_EVERY`] 次发一次整份）
    pub ckpt_sent: u64,
    /// 控制面预支的工具配额：工具 → (还能在本地扣几次, 批的时刻)；跑完时没用完的还回去（toolquota.rs 的“预支”）
    pub quota_left: BTreeMap<String, (u64, u64)>,
    /// 配额管着的调用：问了控制面几次、一共几次调用（日志用）
    pub quota_stats: (u64, u64),
}

/// 有副作用的调用的结果大于这个时分块报给控制面（每块一行 DONE，十六进制后 256 KiB）
pub const DONE_CHUNK: usize = 128 * 1024;
/// 大于这个的结果不报（控制面不缓存，重放时“结果未知”）
pub const DONE_MAX: usize = 16 << 20;

/// 增量检查点之间每隔几次发一次整份（控制面漏了一次增量时很快补上）
pub const CKPT_FULL_EVERY: u64 = 8;

/// `a=1,b=2` → 映射
pub fn parse_counts(s: &str) -> BTreeMap<String, u64> {
    s.split(',')
        .filter_map(|kv| kv.split_once('='))
        .filter_map(|(k, v)| Some((k.to_string(), v.parse().ok()?)))
        .collect()
}

pub fn counts_wire(c: &BTreeMap<String, u64>) -> String {
    c.iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join(",")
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
    /// 控制面开着集群 DNS（WELCOME 带 `dns=`）：有上联网卡的节点直接向它查名字，否则经控制面解析
    cluster_dns: bool,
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
    /// 下一个任务的治理和可靠性设置（RUN 的 ckpt= budget= approve= resume= ...）
    task_opts: TaskOpts,
    /// 上次触发 memory.pressure 的时间（还在压力下时每分钟最多一次）
    pressure_at: Option<u64>,
    /// 任务槽：同时跑几个普通任务（HELLO 的 `slots=`，控制面按它调度）。只有并发模式（[`serve`]）
    /// 能大于 1；默认等于 CPU 数
    pub slots: u32,
    /// HELLO 里额外报告的字段（比如内核报中断方式 `irq=x2apic`）
    pub hello_extra: Vec<(&'static str, String)>,
    /// 并发模式：运行时、正在跑的任务、等空槽的 RUN（见 `concurrent.rs`）
    rt: Option<&'static dyn Runtime>,
    running: Vec<u64>,
    queued: VecDeque<String>,
    spawner: Option<concurrent::Spawner>,
    /// 下一个任务（或这次请求的服务型 Pod）自己的地址（RUN 的 `podip=` / `podip6=`）：
    /// 它的网络命名空间，发起的连接用这个源地址
    task_ip4: Option<String>,
    task_ip6: Option<String>,
    /// 下一个任务是 OCI 镜像的容器（RUN 的 `img=`）
    task_img: Option<ImageRun>,
    /// 隔离运行时能在任何 CPU 上跑（[`Isolator::any_cpu`]；运行时被任务拿走时也记得）
    iso_any_cpu: bool,
    /// 节点自己的地址上的节点端口（nodeport.rs）
    nodeports: nodeport::NodePorts,
    /// 服务型 Pod 正在处理和排队的请求（并发模式，svcpar.rs）
    svc: svcpar::Svc,
    /// 下一次 `exec_program` 是 svcpar 的请求线程：(线号, 取消标志的地址)
    svc_lane: Option<(u64, usize)>,
    /// 注册时节点手里有 Hook 的 kv（控制面重启过，节点没有）：节点的为准，控制面发回来的旧份不要（hookkv.rs）
    hkv_own: bool,
}

/// 收线缓冲 + 等待 ANSWER 期间积压的其他消息。
///
/// 并发模式（`routed`）下几个任务和分发线程共用一条链路：谁拿着大锁谁就把链路上收齐的行
/// 全读出来分好（[`Io::pump`]）：发给某个正在跑的任务的（`ANSWER` / `CANCEL` / `STOP` / `CONT` /
/// `STREAM` / `KEEPALIVE` / `TOOLCALL`，带 `task=`）放进那个任务的信箱，其余的进 `backlog` 给分发线程。
struct Io {
    buf: Vec<u8>,
    backlog: VecDeque<String>,
    routed: bool,
    mail: BTreeMap<u64, VecDeque<String>>,
    rt: Option<&'static dyn Runtime>,
    /// 最近一次 [`Io::read_for`] 开始时的事件计数：之后等待时用它，查完信箱到睡下之间来的事件不会丢
    seen: u64,
    /// 正在跑的 Linux 镜像容器（任务号）：发给它们的 INVOKE 也进它们的信箱（交给容器自己监听的端口）
    images: alloc::collections::BTreeSet<u64>,
    /// 在跑的 Pod 的内存（任务号 → 用量、上限……，见 podmem.rs）
    pods: BTreeMap<u64, podmem::PodMem>,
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
        if self.routed {
            self.pump(link);
            return self.backlog.pop_front();
        }
        self.backlog.pop_front().or_else(|| self.read_line(link))
    }
    /// 并发模式：把链路上收齐的行都读出来分进信箱和 backlog。
    fn pump(&mut self, link: &mut dyn Link) {
        while let Some(line) = self.read_line(link) {
            let to = Msg::parse(&line)
                .filter(|m| {
                    matches!(
                        m.verb,
                        "ANSWER"
                            | "CANCEL"
                            | "STOP"
                            | "CONT"
                            | "STREAM"
                            | "KEEPALIVE"
                            | "TOOLCALL"
                            | "KILLCTR"
                    ) || (m.verb == "INVOKE"
                        && m.get_u64("task").is_some_and(|t| self.images.contains(&t)))
                })
                .and_then(|m| {
                    let t = m.get_u64("task")?;
                    // 任务里一条线（lanes.rs）的回答：进那条线的信箱（线已经结束了就进任务的）
                    match m.get_u64("lane").filter(|k| *k > 0) {
                        Some(k) if self.mail.contains_key(&lanes::lane_key(t, k)) => {
                            Some(lanes::lane_key(t, k))
                        }
                        _ => Some(t),
                    }
                })
                .filter(|t| self.mail.contains_key(t));
            match to {
                Some(t) => {
                    self.mail.get_mut(&t).unwrap().push_back(line);
                    if let Some(rt) = self.rt {
                        rt.notify();
                    }
                }
                None => self.backlog.push_back(line),
            }
        }
    }
    /// 任务 `task` 要的下一行：单线程模式下就是链路上的下一行；并发模式下只给它信箱里的
    /// （第一次调用时给它开信箱）。
    fn read_for(&mut self, link: &mut dyn Link, task: u64) -> Option<String> {
        if !self.routed {
            return self.read_line(link);
        }
        if let Some(rt) = self.rt {
            self.seen = rt.seq();
        }
        self.mail.entry(task).or_default();
        self.pump(link);
        self.mail.get_mut(&task).and_then(|q| q.pop_front())
    }
}

impl Agent {
    pub fn new(info: NodeInfo) -> Agent {
        Agent {
            info,
            io: Io {
                buf: Vec::new(),
                backlog: VecDeque::new(),
                routed: false,
                mail: BTreeMap::new(),
                rt: None,
                seen: 0,
                images: Default::default(),
                pods: BTreeMap::new(),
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
            cluster_dns: false,
            task_run: 0,
            task_local: Vec::new(),
            procs: None,
            task_bin: None,
            task_uid: 0,
            task_gid: 0,
            crash: None,
            last_exit: None,
            recent: VecDeque::new(),
            task_opts: TaskOpts::default(),
            pressure_at: None,
            slots: 1,
            hello_extra: Vec::new(),
            rt: None,
            running: Vec::new(),
            queued: VecDeque::new(),
            spawner: None,
            task_ip4: None,
            task_ip6: None,
            task_img: None,
            iso_any_cpu: false,
            nodeports: Default::default(),
            svc: Default::default(),
            svc_lane: None,
            hkv_own: false,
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
                    // ping 要真的 ICMP：只有接在二层 Pod 网络上的内核节点有
                    .filter(|c| {
                        **c != "ping" || self.info.podnet.is_some_and(|p| p.starts_with("l2"))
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
        // 手上的任务：正在跑的、排队等空槽的（并发模式下可能有好几个）
        let mut ids: Vec<u64> = self.running.clone();
        ids.extend(
            self.queued
                .iter()
                .filter_map(|r| Msg::parse(r).and_then(|m| m.get_u64("task"))),
        );
        if let Some(b) = busy {
            if !ids.contains(&b) {
                ids.push(b);
            }
        }
        let l = if ids.is_empty() {
            l
        } else {
            l.kv(
                "busy",
                &ids.iter()
                    .map(|i| format!("{i}"))
                    .collect::<Vec<_>>()
                    .join(","),
            )
        };
        let mut l = l.num("slots", self.slots as u64);
        for (k, v) in &self.hello_extra {
            l = l.kv(k, v);
        }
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
        if !self.poll_once(link, plat) {
            plat.idle();
        }
    }

    /// 同 [`Agent::poll`]，但没事做时不调 `idle`；返回这一轮有没有处理什么。
    pub fn poll_once(&mut self, link: &mut dyn Link, plat: &mut dyn Platform) -> bool {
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
                self.running.len() as u64,
                free,
                self.tasks_done,
                self.hooks.len() as u64,
                pressure,
                &podmem::podmem_field(&self.io.pods),
            ));
            self.fire(
                HookPoint::Heartbeat,
                vec![Value::Int(now as i64)],
                link,
                plat,
            );
            // 节点内存紧张（空闲不到四分之一，或者平台自己报告了压力，即 HB 的 `pressure=1`）：
            // 触发 memory.pressure，压力持续时每分钟一次
            let total = self.info.mem_mb;
            // 按 Pod：离自己的 limits.memory 不到四分之一、或者在被回收的 Pod 各触发一次（podmem.rs）
            let pods = self.pod_mem_check(now, free, total, link, plat);
            if (total > 0 && free * 4 < total) || pressure {
                if self.pressure_at.is_none_or(|t| now >= t + 60) {
                    self.pressure_at = Some(now);
                    let ctx = vec![Value::Int(free as i64), Value::Int(total as i64)];
                    let ev = with(
                        event_of(HookPoint::MemoryPressure, &self.info.name, None, &ctx),
                        &[
                            ("scope", Value::str("node")),
                            ("free", Value::Int(free as i64)),
                            ("total", Value::Int(total as i64)),
                            ("pods", pods),
                        ],
                    );
                    self.fire_in(HookPoint::MemoryPressure, ctx, ev, None, link, plat);
                }
            } else {
                self.pressure_at = None;
            }
        }
        let mut handled = false;
        while let Some(line) = self.io.next(link) {
            handled = true;
            // 节点端口：最近一次收到控制面的消息（nodeport.rs 按它判断 akd 还在不在）
            self.nodeports.last_rx = plat.millis();
            self.handle(&line, link, plat);
        }
        // 服务型 Pod 的入站请求：单线程模式下在两个任务之间处理；并发模式下由分发线程处理，
        // 和正在跑的任务同时进行
        if !self.servers.is_empty() || !self.nodeports.open.is_empty() {
            while let Some(req) = plat.accept() {
                handled = true;
                self.serve(req, link, plat);
            }
        }
        // 服务型 Pod 的请求：超时的回 504、有名额了开始排队的（svcpar.rs）
        if self.svc_poll(link, plat) {
            handled = true;
        }
        self.node_port_expire(plat);
        // 节点端口直接转给别的节点上的 Pod 的请求有回答了（nodeport.rs）
        if self.node_port_poll(plat) {
            handled = true;
        }
        // 并发模式：有空槽了就开始排队的任务
        if self.rt.is_some() {
            while self.running.len() < self.slots as usize {
                let Some(line) = self.queued.pop_front() else {
                    break;
                };
                handled = true;
                // 排队的时候就被取消了：不跑
                let id = Msg::parse(&line).and_then(|m| m.get_u64("task"));
                let cancelled = id
                    .and_then(|t| self.io.mail.get(&t))
                    .is_some_and(|q| q.iter().any(|l| l.starts_with("CANCEL ")));
                if cancelled {
                    if let Some(t) = id {
                        self.io.mail.remove(&t);
                    }
                    continue;
                }
                self.handle(&line, link, plat);
            }
        }
        handled
    }

    fn serve(&mut self, mut req: Incoming, link: &mut dyn Link, plat: &mut dyn Platform) {
        raw_source(&mut req);
        // 节点自己的地址上的节点端口：交给控制面选端点（nodeport.rs）
        if find_server(&self.servers, &req.ip, req.port).is_none()
            && self.node_port_request(&req, link, plat)
        {
            return;
        }
        let Some(i) = find_server(&self.servers, &req.ip, req.port) else {
            plat.respond(req.conn, 404, "no pod is serving this port\n");
            return;
        };
        let reply = svcpar::Reply::Conn {
            conn: req.conn,
            raw: false,
        };
        self.dispatch_request(i, req, reply, false, link, plat);
    }

    /// 服务型 Pod 处理一个请求：按 NetworkPolicy 检查来源，跑一次程序，返回 (状态码, 响应体)。
    fn run_request(
        &mut self,
        i: usize,
        req: &Incoming,
        link: &mut dyn Link,
        plat: &mut dyn Platform,
    ) -> (u16, String) {
        // 节点端口在本节点上就地交给端点（nodeport.rs）：NetworkPolicy 已经查过了
        let np_trusted = core::mem::take(&mut self.nodeports.trust_next);
        // svcpar 的请求线程：每一行都在这个线程自己的线（信箱）上跑
        let svc = self.svc_lane;
        // 按行的端口收到整段字节（控制面转来的、tcp 工具发来的）：一行一行地跑
        if self.servers[i].proto == Proto::Line && req.method == "TCP" {
            let pod = self.servers[i].id;
            let mut code = 200;
            let mut out = String::new();
            for line in split_lines(&req.body) {
                // 并发模式下跑一行时放开过大锁，服务型 Pod 的列表可能变了：按编号重新找
                let Some(i) = self.servers.iter().position(|s| s.id == pod) else {
                    self.svc_lane = None;
                    code = 503;
                    out.push_str("this pod stopped serving\n");
                    break;
                };
                let one = Incoming {
                    conn: req.conn,
                    ip: req.ip.clone(),
                    port: req.port,
                    method: "LINE".into(),
                    path: String::new(),
                    body: line,
                    source: req.source.clone(),
                    peer: req.peer.clone(),
                };
                self.nodeports.trust_next = np_trusted;
                self.svc_lane = svc;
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
        // NetworkPolicy：对端是 Pod 网络上的 Pod 地址时按地址判断（Pod 有自己的网络命名空间，
        // 源地址就是它自己），否则按发起方 agent 写的来源名字
        let mut source = req.source.clone();
        // 节点端口转来的（nodeport.rs）：NetworkPolicy 在收到请求的节点上按端点表查过了
        let via_node_port = np_trusted || self.node_port_trusted(s.id, &req.source);
        if let Some(allow) = s.allow.as_ref().filter(|_| !via_node_port) {
            match policy_source(allow, &req.source, &req.peer) {
                Some(verified) => source = verified,
                None => {
                    let id = s.id;
                    let who = if req.peer.is_empty() {
                        req.source.clone()
                    } else {
                        format!("{} ({})", req.source, req.peer)
                    };
                    link.write_str(
                        &Line::new("SERVED")
                            .num("task", id)
                            .kv("status", "denied")
                            .text("source", &who)
                            .finish(),
                    );
                    self.svc_lane = None;
                    return (403, "denied by NetworkPolicy\n".into());
                }
            }
        }
        let (id, fuel, mem, caps, src) = (s.id, s.fuel, s.mem, s.caps.clone(), s.src.clone());
        self.task_egress = s.egress.clone();
        self.task_local = s.local.clone();
        // 每个请求按这个 Pod 的 spec.agent 跑一次（预算、要批准的工具、字符串上限），身份是 Pod 的
        self.task_opts = s.opts.clone();
        self.task_uid = s.uid;
        self.task_gid = s.gid;
        self.task_stream = false;
        // 处理请求的程序在这个 Pod 自己的网络命名空间里发起连接
        self.task_ip4 = Some(s.ip.clone()).filter(|x| !x.is_empty());
        self.task_ip6 = Some(s.ip6.clone()).filter(|x| !x.is_empty());
        let mut env = s.env.clone();
        env.insert("REQUEST".into(), req.body.clone());
        env.insert("REQUEST_METHOD".into(), req.method.clone());
        env.insert("REQUEST_PATH".into(), req.path.clone());
        env.insert("REQUEST_SOURCE".into(), source);
        // 节点端口转来的请求（`Cluster`）：Pod 看不到客户端地址（相当于 SNAT），对端是转发的节点，不给 Pod
        let peer = if req.source.starts_with("nodeport:") {
            String::new()
        } else {
            req.peer.clone()
        };
        env.insert("REQUEST_PEER".into(), peer);
        if req.conn != 0 {
            env.insert("REQUEST_CONN".into(), format!("{}", req.conn));
        }
        let exec = self.exec_program(id, fuel, mem, &caps, &env, None, &src, link, plat);
        if self.io.routed {
            // 请求线程用的是自己的线的信箱
            let lane = svc.map(|(k, _)| k).unwrap_or(0);
            self.io.mail.remove(&lanes::lane_key(id, lane));
        }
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
        // 并发模式：发给某个任务的消息和它的 RUN 一起收到（分拣时它还没开信箱）：现在转给它
        if self.io.routed
            && matches!(
                m.verb,
                "ANSWER"
                    | "CANCEL"
                    | "STOP"
                    | "CONT"
                    | "STREAM"
                    | "KEEPALIVE"
                    | "TOOLCALL"
                    | "KILLCTR"
            )
            || (m.verb == "INVOKE"
                && m.get_u64("task")
                    .is_some_and(|t| self.io.images.contains(&t)))
        {
            if let Some(q) = m.get_u64("task").and_then(|t| self.io.mail.get_mut(&t)) {
                q.push_back(String::from(line));
                if let Some(rt) = self.rt {
                    rt.notify();
                }
                return;
            }
        }
        match m.verb {
            // 控制面发回来的 Hook 的 kv（注册时恢复的、别的节点写的共享键，见 hookkv.rs）
            "HKV" => self.hkv_apply(&m),
            "WELCOME" => {
                self.cluster_dns = false;
                if let Some(p) = m.get_u64("dns") {
                    plat.set_dns(p as u16);
                    self.cluster_dns = true;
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
                // Hook 的 kv：节点手里的交给控制面，或者等控制面把存着的发回来（hookkv.rs）
                self.hkv_welcome(link);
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
                if self.io.routed {
                    // 并发模式：马上发 HELLO（报告所有正在跑的任务），再告诉等着回答的任务把请求重发一遍
                    link.write_str(&self.hello());
                    self.last_hello = Some(plat.uptime_secs());
                    for q in self.io.mail.values_mut() {
                        q.push_back(String::from(line));
                    }
                    if let Some(rt) = self.rt {
                        rt.notify();
                    }
                }
            }
            // 并发模式下还在排队的任务被取消：不跑了（正在跑的任务的 CANCEL 进了它的信箱）
            "CANCEL" => {
                if let Some(id) = m.get_u64("task") {
                    self.queued
                        .retain(|r| Msg::parse(r).and_then(|q| q.get_u64("task")) != Some(id));
                }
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
                // 并发模式：任务槽满了就排队（控制面按 slots= 调度，一般不会发生）
                if self.rt.is_some()
                    && m.get("serve").is_none()
                    && self.running.len() >= self.slots as usize
                {
                    if !self.running.contains(&id) {
                        // 排队时就开信箱：STREAM / STOP / CANCEL 先存着，开始跑时就能看到
                        self.io.mail.entry(id).or_default();
                        self.queued.push_back(String::from(line));
                    }
                    return;
                }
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
                // 这个 Pod 自己的地址（每个 Pod 一个网络命名空间）
                self.task_ip4 = m.get("podip").filter(|x| !x.is_empty()).map(String::from);
                self.task_ip6 = m.get("podip6").filter(|x| !x.is_empty()).map(String::from);
                self.task_stream = m.get("stream") == Some("1");
                self.task_opts = TaskOpts {
                    ckpt: m.get("ckpt") == Some("1"),
                    max_str: m
                        .get_u64("maxstr")
                        .map(|n| (n as usize).min(ak_vm::MAX_STR_CEILING))
                        .unwrap_or(0),
                    budget: m
                        .get_text("budget")
                        .map(|b| parse_counts(&b))
                        .unwrap_or_default(),
                    approve: m
                        .get_text("approve")
                        .map(|a| {
                            a.split(',')
                                .filter(|x| !x.is_empty())
                                .map(String::from)
                                .collect()
                        })
                        .unwrap_or_default(),
                    approve_timeout: m
                        .get_u64("approve_timeout")
                        .unwrap_or(APPROVAL_TIMEOUT_SECS),
                    resume: m.get_text("resume").filter(|r| !r.is_empty()),
                    seq: m.get_u64("seq").unwrap_or(0),
                    counts: m
                        .get_text("counts")
                        .map(|c| parse_counts(&c))
                        .unwrap_or_default(),
                    run: m.get_u64("run").unwrap_or(0),
                    in_model_tool: false,
                    deferred: VecDeque::new(),
                    quota: m
                        .get_text("quota")
                        .map(|q| {
                            q.split(',')
                                .filter(|x| !x.is_empty())
                                .map(String::from)
                                .collect()
                        })
                        .unwrap_or_default(),
                    ckpt_last: None,
                    ckpt_sent: 0,
                    quota_left: BTreeMap::new(),
                    quota_stats: (0, 0),
                };
                self.task_uid = m.get_u64("uid").unwrap_or(0) as u32;
                self.task_gid = m.get_u64("gid").unwrap_or(0) as u32;
                self.task_bin = m.get_text("bin").filter(|b| !b.is_empty()).map(|b| {
                    let args = m
                        .get_text("args")
                        .map(|a| a.lines().map(String::from).collect())
                        .unwrap_or_default();
                    (b, args)
                });
                // OCI 镜像的容器：`bin=` 是要执行的命令（在镜像里按 PATH 找），`img=` 是镜像的参数
                self.task_img = m
                    .get_text("img")
                    .filter(|_| self.task_bin.is_some())
                    .map(|t| ImageRun::parse(&t));
                // 多容器 Pod 的其余容器
                if let (Some(i), Some(c)) = (self.task_img.as_mut(), m.get_text("ctrs")) {
                    i.more = CtrRun::parse_all(&c);
                }
                if let Some(port) = m.get_u64("serve") {
                    // 服务型 Pod：不马上跑，在 Pod 网络上监听端口，每来一个请求跑一次
                    let port = port as u16;
                    // 用户态程序还不能当服务型 Pod（每个请求跑一次 AgentScript）
                    let binary = self.task_bin.take().is_some();
                    // 服务型 Pod 的地址记在 Server 里，不留给下一个任务
                    let ip6 = self.task_ip6.take().unwrap_or_default();
                    self.task_ip4 = None;
                    self.task_img = None;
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
                        // 还在处理的请求做完再拆网络命名空间（svcpar.rs）
                        if !self.svc_stop(old.id, &old.ip, None, link, plat) {
                            plat.netns_down(&old.ip);
                        }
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
                    // 先给这个 Pod 建好网络命名空间（它自己的地址、端口空间和连接表），再在里面监听
                    plat.netns_up(&ip, &ip6);
                    let listened = plat.listen(&ip, port, proto);
                    if listened.is_err() {
                        plat.netns_down(&ip);
                    }
                    match listened {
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
                                ip6,
                                opts: core::mem::take(&mut self.task_opts),
                                uid: core::mem::take(&mut self.task_uid),
                                gid: core::mem::take(&mut self.task_gid),
                                conc: m
                                    .get_u64("svcconc")
                                    .map(|n| n.clamp(1, SVC_NODE_MAX as u64) as u32)
                                    .unwrap_or(SVC_DEFAULT_CONC),
                                qmax: m
                                    .get_u64("svcq")
                                    .map(|n| n.min(4096) as u32)
                                    .unwrap_or(SVC_DEFAULT_QUEUE),
                                timeout_ms: m.get_u64("svcto").unwrap_or(SVC_DEFAULT_TIMEOUT_MS),
                            });
                            self.task_stream = false;
                            link.write_str(&reply("ok", ""));
                        }
                        Err(e) => link.write_str(&reply("err", &e)),
                    }
                    return;
                }
                if self.rt.is_some() {
                    let job = concurrent::Job {
                        id,
                        fuel,
                        caps,
                        env,
                        iso,
                        src,
                        mem: core::mem::take(&mut self.task_mem),
                        run: core::mem::take(&mut self.task_run),
                        local: core::mem::take(&mut self.task_local),
                        egress: self.task_egress.take(),
                        stream: core::mem::take(&mut self.task_stream),
                        prio: m.get_u64("prio").unwrap_or(2).clamp(1, 3) as u8,
                        opts: core::mem::take(&mut self.task_opts),
                        bin: self.task_bin.take(),
                        uid: core::mem::take(&mut self.task_uid),
                        gid: core::mem::take(&mut self.task_gid),
                        ip4: self.task_ip4.take(),
                        ip6: self.task_ip6.take(),
                        img: self.task_img.take(),
                        cpu_req: m.get_u64("cpu").unwrap_or(0),
                        cpu_lim: m.get_u64("cpulim").unwrap_or(0),
                    };
                    self.start_job(job, plat);
                    return;
                }
                self.run_task_iso(id, fuel, &caps, &env, iso.as_deref(), &src, link, plat);
            }
            "INVOKE" => {
                // 控制面转来的请求（调用方不在同一个 Pod 网络上，或者来自集群外）
                let (Some(id), Some(call)) = (m.get_u64("task"), m.get_u64("call")) else {
                    return;
                };
                // 并发模式：交给 svcpar（按 Pod 限并发、排队、超时），做完了它回 INVOKED
                if self.rt.is_some() && self.spawner.is_some() {
                    if let Some(i) = self.servers.iter().position(|s| s.id == id) {
                        let req = Incoming {
                            conn: m.get_u64("conn").unwrap_or(0) as u32,
                            ip: self.servers[i].ip.clone(),
                            port: self.servers[i].port,
                            method: m.get("method").unwrap_or("GET").into(),
                            path: m.get_text("path").unwrap_or_else(|| "/".into()),
                            body: m.get_text("body").unwrap_or_default(),
                            source: m.get_text("source").unwrap_or_default(),
                            peer: m.get("peer").unwrap_or("").into(),
                        };
                        self.dispatch_request(
                            i,
                            req,
                            svcpar::Reply::Invoke(call),
                            false,
                            link,
                            plat,
                        );
                        return;
                    }
                }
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
                            peer: m.get("peer").unwrap_or("").into(),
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
            // 节点端口的表、控制面对节点端口上的请求的回答（nodeport.rs）
            "NODEPORTS" => self.on_nodeports(&m, plat),
            "NPDONE" => self.on_npdone(&m, plat),
            // akd 还在（节点端口用，收到任何消息都会记下时间）
            "NPKEEP" => {}
            "UNSERVE" => {
                let Some(id) = m.get_u64("task") else { return };
                if let Some(i) = self.servers.iter().position(|s| s.id == id) {
                    let s = self.servers.remove(i);
                    plat.unlisten(&s.ip, s.port);
                    // 正在处理的请求：宽限期内做完（没给宽限期时按各自的超时），排队的回 503；
                    // 都做完了再拆网络命名空间（svcpar.rs）
                    let grace = m.get_u64("grace");
                    if !self.svc_stop(id, &s.ip, grace, link, plat) {
                        plat.netns_down(&s.ip);
                    }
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
                let user = m.get_text("user").unwrap_or_else(|| owner.to_string());
                let ns = m.get("ns").filter(|n| !n.is_empty() && *n != "-");
                let caps: Vec<&str> = m
                    .get("caps")
                    .map(|c| split_list(c).collect())
                    .unwrap_or_default();
                let res = self.add_hook_scoped(id, point, owner, &user, ns, &caps, &src);
                let reply = match &res {
                    Ok(()) => Line::new("HOOKED").num("id", id).kv("status", "ok"),
                    Err(e) => Line::new("HOOKED")
                        .num("id", id)
                        .kv("status", "err")
                        .text("msg", e),
                };
                plat.console(&match &res {
                    Ok(()) => format!("[hook] #{id} attached at {point} by {owner} ({user})\n"),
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
        self.add_hook_scoped(id, point, owner, owner, None, caps, src)
    }

    /// 同上，带上注册者和命名空间。
    #[allow(clippy::too_many_arguments)]
    pub fn add_hook_scoped(
        &mut self,
        id: u64,
        point: &str,
        owner: &str,
        user: &str,
        ns: Option<&str>,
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
            user: user.into(),
            ns: ns.map(String::from),
            prog,
            fires: 0,
            denies: 0,
        });
        Ok(())
    }

    /// 节点级的点，或者不需要额外事件内容的点
    fn fire(
        &mut self,
        point: HookPoint,
        ctx: Vec<Value>,
        link: &mut dyn Link,
        plat: &mut dyn Platform,
    ) -> Decision {
        let ev = event_of(point, &self.info.name, None, &ctx);
        self.fire_in(point, ctx, ev, None, link, plat)
    }

    fn fire_in(
        &mut self,
        point: HookPoint,
        ctx: Vec<Value>,
        ev: Value,
        scope: Option<&Scope>,
        link: &mut dyn Link,
        plat: &mut dyn Platform,
    ) -> Decision {
        let name = self.info.name.clone();
        fire_hooks(
            &mut self.hooks,
            &mut self.kv,
            &name,
            point,
            ctx,
            ev,
            scope,
            link,
            plat,
        )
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
        self.io.pod_mem_begin(id, env, mem as u64);
        // Pod 的网络命名空间：跑的时候在，跑完就拆
        let ns = self.task_ip4.clone();
        if let Some(ip) = &ns {
            plat.netns_up(ip, self.task_ip6.as_deref().unwrap_or(""));
        }
        let exec = self.exec_program(id, fuel, mem, caps, env, iso, src, link, plat);
        if let Some(ip) = &ns {
            plat.netns_down(ip);
        }
        if binary {
            self.last_exit = Some(exit_code(&exec));
        }
        let scope = scope_of(id, env);
        self.finish_task(id, exec, Some(&scope), link, plat);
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
        // svcpar 的请求线程（svcpar.rs）：自己的线（信箱、取消标志），等待时不接别的入站请求（分发线程在接），
        // 本节点服务型 Pod 的列表用一份快照（分发线程在这个请求放开大锁时可能改它）
        let svc = self.svc_lane.take();
        let servers_snap: Vec<Server> = if svc.is_some() {
            self.servers.clone()
        } else {
            Vec::new()
        };
        let bin = self.task_bin.take();
        let own4 = self.task_ip4.take();
        let own6 = self.task_ip6.take();
        let img = self.task_img.take();
        let (uid, gid) = (
            core::mem::take(&mut self.task_uid),
            core::mem::take(&mut self.task_gid),
        );
        let scope = scope_of(id, env);
        let ctx = vec![Value::Int(id as i64), Value::Str(src.into())];
        let ev = with(
            event_of(HookPoint::TaskStart, &self.info.name, Some(&scope), &ctx),
            &[
                ("program", Value::str(src)),
                (
                    "caps",
                    Value::list(caps.iter().map(|c| Value::str(c)).collect()),
                ),
            ],
        );
        let mut opts = core::mem::take(&mut self.task_opts);
        if bin.is_some() || iso.is_some() && !isolator.as_ref().is_some_and(|i| i.checkpoints()) {
            // 用户态程序不做检查点（进程的状态拿不出来）；隔离运行时能做检查点时（L2 沙箱：guest 里的虚拟机
            // 自己序列化）照常做，不能时也不做
            opts.ckpt = false;
            opts.resume = None;
        }
        let start = self.fire_in(HookPoint::TaskStart, ctx, ev, Some(&scope), link, plat);
        let exec = if let Decision::Deny(hid) | Decision::Approval(hid, _) = start {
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
                        max_str: if opts.max_str > 0 {
                            opts.max_str
                        } else {
                            ak_vm::DEFAULT_MAX_STR
                        },
                        ..Limits::default()
                    };
                    let resume = opts.resume.take();
                    if resume.is_none() {
                        // 从头跑：编号和计数从零开始
                        opts.seq = 0;
                        opts.counts.clear();
                    }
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
                        local: if svc.is_some() {
                            &servers_snap
                        } else {
                            &self.servers
                        },
                        pod_ip: self.pod_ip.as_deref(),
                        depth: 0,
                        node_ip: self.info.ip.is_some(),
                        cluster_dns: self.cluster_dns,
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
                        grace_ms: None,
                        stopped: false,
                        stream: core::mem::take(&mut self.task_stream),
                        sent: 0,
                        opts,
                        caps,
                        src,
                        rt: self.rt,
                        accept: svc.is_none(),
                        uid,
                        gid,
                        own4: own4.as_deref(),
                        own6: own6.as_deref(),
                        image: img.is_some(),
                        invokes: VecDeque::new(),
                        ctr_kills: VecDeque::new(),
                        lanes: match svc {
                            Some((lane, cancel)) => lanes::LaneCtx {
                                lane,
                                cancel,
                                ..Default::default()
                            },
                            None => Default::default(),
                        },
                    };
                    let e = match (bin, p) {
                        (Some((path, args)), _) => run_binary(
                            self.procs.as_deref(),
                            &mut host,
                            &path,
                            args,
                            &caps_ref,
                            &lim,
                            img,
                        ),
                        (None, Some(p)) => match isolator.as_mut() {
                            // 隔离运行：程序在 L2 里重新编译执行，L1 这里只做了一次预检
                            // 检查点交给运行时：guest 开始时经 take_resume 拿走，接着跑不了时 resume_failed
                            Some(i) => {
                                host.opts.resume = resume.clone();
                                i.run(src, &caps_ref, &lim, &mut host).unwrap_or_else(|e| {
                                    failed(format!("runtime {}: {e}", i.kind()))
                                })
                            }
                            // 并发模式下（分发线程跑服务型 Pod 的请求）程序在大锁外执行
                            None => run_vm(&p, &lim, &mut host, resume.as_deref()),
                        },
                        (None, None) => failed("nothing to run".into()),
                    };
                    // 预支了没用完的工具配额还给控制面（任务的 RESULT、请求的 SERVED 之前）
                    host.quota_return();
                    e
                }
            }
        };
        if isolator.is_some() {
            self.isolator = isolator;
        }
        exec
    }

    fn finish_task(
        &mut self,
        id: u64,
        exec: ak_vm::Exec,
        scope: Option<&Scope>,
        link: &mut dyn Link,
        plat: &mut dyn Platform,
    ) {
        self.tasks_done += 1;
        self.io.pods.remove(&id);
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
        let ctx = vec![
            Value::Int(id as i64),
            Value::Str(status.into()),
            Value::Str(out),
        ];
        let ev = with(
            event_of(HookPoint::TaskExit, &self.info.name, scope, &ctx),
            &[
                ("status", Value::str(status)),
                ("fuel", Value::Int(exec.fuel_used as i64)),
            ],
        );
        self.fire_in(HookPoint::TaskExit, ctx, ev, scope, link, plat);
    }
}

/// 环境变量的线上格式：`名字=值` 一行一个（整体十六进制编码放在 RUN 的 env 字段里）。
/// 按 (IP, 端口) 找服务型 Pod；`ip` 空时只看端口（不知道连接打到哪个地址）。
/// 原始 TCP 的请求：别的节点上的 agent（`tcp` 工具）连 Pod IP 时先发一行 `AK-SOURCE 命名空间/Pod 名`，
/// 和 HTTP 的 `X-AK-Source` 一样给 NetworkPolicy 用；拿掉这一行，剩下的才是请求体。
/// 只留下程序里的词定义（`: 名字 … ;`），去掉顶层代码：Pod 导出给模型的词单独编译运行时用。
/// 认得字符串（`"…"`，里面的 `\` 转义）和注释（`\ …` 到行尾、`( … )`）。
pub fn definitions_only(src: &str) -> String {
    let b = src.as_bytes();
    let mut out = String::new();
    let mut i = 0;
    let mut start: Option<usize> = None;
    let at_word_start = |i: usize| i == 0 || b[i - 1].is_ascii_whitespace();
    let word_end = |i: usize| i + 1 >= b.len() || b[i + 1].is_ascii_whitespace();
    while i < b.len() {
        let c = b[i];
        if c == b'"' && at_word_start(i) {
            i += 1;
            while i < b.len() && b[i] != b'"' {
                if b[i] == b'\\' {
                    i += 1;
                }
                i += 1;
            }
            i += 1;
            continue;
        }
        if at_word_start(i) && word_end(i) {
            match c {
                b'\\' => {
                    while i < b.len() && b[i] != b'\n' {
                        i += 1;
                    }
                    continue;
                }
                b'(' => {
                    while i < b.len() && b[i] != b')' {
                        i += 1;
                    }
                    i += 1;
                    continue;
                }
                b':' if start.is_none() => start = Some(i),
                b';' => {
                    if let Some(s0) = start.take() {
                        out.push_str(&src[s0..=i]);
                        out.push('\n');
                    }
                }
                _ => {}
            }
        }
        i += 1;
    }
    out
}

/// 对端地址是不是 Pod 网络上某个 Pod 自己的地址（不是节点地址 `.1` / `::1`）。
pub fn is_pod_peer(peer: &str) -> bool {
    match ak_proto::ipv6::IpAddr::parse(peer) {
        Some(ak_proto::ipv6::IpAddr::V4(a)) => ak_proto::dns::is_pod_ip(a) && a[3] != 1,
        Some(ak_proto::ipv6::IpAddr::V6(a)) => {
            ak_proto::ipv6::is_pod_ip6(&a) && !(a[8..15].iter().all(|b| *b == 0) && a[15] == 1)
        }
        None => false,
    }
}

/// NetworkPolicy 的来源白名单（RUN / POLICY 的 `allow=`，逗号分隔），每项是：
/// - `命名空间/Pod 名`，后面可以跟 `@地址`（这个 Pod 的 IPv4、IPv6 地址，可以有几个）；
/// - `net:网段[!例外…]`（ipBlock；IPv6 的写在方括号里：`net:[fd00::/8]`）。
///
/// 对端是 Pod 网络上的 Pod 地址时按地址查：每个 Pod 有自己的网络命名空间，源地址就是发起方 Pod 自己的，
/// 比发起方 agent 写的 `X-AK-Source` / `AK-SOURCE` 可靠；对端地址不知道或是节点地址（经控制面转来的请求、
/// 没有网络命名空间的节点）时按名字查。放行时返回核实过的来源（按地址查到的是那个 Pod 的名字），拒绝时返回 None。
pub fn policy_source(allow: &[String], source: &str, peer: &str) -> Option<String> {
    let peer_ip = ak_proto::ipv6::IpAddr::parse(peer);
    let in_net = |e: &str| {
        let Some(body) = e.strip_prefix("net:") else {
            return false;
        };
        match &peer_ip {
            Some(ak_proto::ipv6::IpAddr::V4(a)) => {
                ak_proto::policy::entry_allows(&format!("{body}:*"), u32::from_be_bytes(*a), 0)
            }
            Some(ak_proto::ipv6::IpAddr::V6(a)) => {
                ak_proto::policy::entry_allows6(&format!("{body}:*"), a, 0)
            }
            None => false,
        }
    };
    if is_pod_peer(peer) {
        let ip = peer_ip?;
        for e in allow {
            if e.starts_with("net:") {
                continue;
            }
            let mut parts = e.split('@');
            let name = parts.next().unwrap_or("");
            if parts.any(|a| ak_proto::ipv6::IpAddr::parse(a) == Some(ip)) {
                return Some(name.to_string());
            }
        }
        // ipBlock 也可以选中 Pod 的地址（k8s 里一般不这么用，但语义上是允许的）
        return allow
            .iter()
            .any(|e| in_net(e))
            .then(|| String::from(source));
    }
    let ok = allow
        .iter()
        .any(|e| (!e.starts_with("net:") && e.split('@').next() == Some(source)) || in_net(e));
    ok.then(|| String::from(source))
}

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

/// 执行程序，或者从检查点接着执行（检查点用不了就从头跑，并告诉控制面）。
/// 并发模式（`host.rt`）下程序在大锁外执行：调用时拿着锁，返回时也拿着锁。
fn run_vm(p: &Program, lim: &Limits, host: &mut TaskHost<'_>, resume: Option<&str>) -> Exec {
    if let Some(state) = resume {
        let r = match host.rt {
            Some(rt) => {
                rt.unlock();
                let r = ak_vm::resume(p, state, lim, &mut concurrent::Released::new(host, rt));
                rt.lock();
                r
            }
            None => ak_vm::resume(p, state, lim, host),
        };
        match r {
            Ok(e) => return e,
            Err(why) => host.resume_failed(&why),
        }
    }
    match host.rt {
        Some(rt) => concurrent::run_unlocked(p, lim, host, rt),
        None => ak_vm::run(p, Vec::new(), lim, host),
    }
}

fn scope_of(id: u64, env: &BTreeMap<String, String>) -> Scope {
    Scope {
        task: id,
        ns: env
            .get("POD_NAMESPACE")
            .cloned()
            .unwrap_or_else(|| "default".into()),
        pod: env.get("POD_NAME").cloned().unwrap_or_default(),
    }
}

/// 跑一个用户态程序任务：先把 ELF 读出来，再交给进程运行时。
pub(crate) fn run_binary(
    procs: Option<&dyn ProcessRuntime>,
    host: &mut TaskHost,
    path: &str,
    args: Vec<String>,
    caps: &[&str],
    lim: &Limits,
    image: Option<ImageRun>,
) -> Exec {
    let Some(procs) = procs else {
        return failed("this node cannot run user-mode binaries".into());
    };
    // 镜像里的程序由运行时在镜像的根文件系统里找
    let elf = match &image {
        Some(_) => Vec::new(),
        None => match host.load_binary(path) {
            Ok(b) => b,
            Err(e) => return failed(format!("{path}: {e}")),
        },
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
        rt: host.rt,
        image,
    };
    procs.run(&spec, host).unwrap_or_else(failed)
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

/// 用户态程序的退出码（RESULT 的 `code=`）：运行时放在 `Exec::stack[0]`
pub(crate) fn exit_code(exec: &Exec) -> u8 {
    match (&exec.result, exec.stack.first()) {
        (_, Some(Value::Int(c))) => *c as u8,
        (Ok(()), _) => 0,
        (Err(_), _) => 1,
    }
}

fn failed(msg: String) -> Exec {
    Exec {
        result: Err(msg),
        out: String::new(),
        fuel_used: 0,
        stack: Vec::new(),
    }
}

/// 任务的身份：带命名空间的 Hook 按它过滤
pub struct Scope {
    pub task: u64,
    pub ns: String,
    pub pod: String,
}

/// `event` 词看到的事件内容
fn event_of(point: HookPoint, node: &str, scope: Option<&Scope>, ctx: &[Value]) -> Value {
    let mut m = BTreeMap::new();
    m.insert("point".to_string(), Value::str(point.name()));
    m.insert("node".to_string(), Value::str(node));
    if let Some(s) = scope {
        m.insert("task".to_string(), Value::Int(s.task as i64));
        m.insert("namespace".to_string(), Value::str(&s.ns));
        m.insert("pod".to_string(), Value::str(&s.pod));
    }
    m.insert("stack".to_string(), Value::list(ctx.to_vec()));
    Value::map(m)
}

/// 往事件内容里再加几项
fn with(ev: Value, extra: &[(&str, Value)]) -> Value {
    match ev {
        Value::Map(mut m) => {
            let mm = alloc::sync::Arc::make_mut(&mut m);
            for (k, v) in extra {
                mm.insert((*k).to_string(), v.clone());
            }
            Value::Map(m)
        }
        other => other,
    }
}

/// 依次执行某个 Hook 点上的所有 Hook；可拦截点上第一个拒绝（或要批准）的 Hook 决定结果。
#[allow(clippy::too_many_arguments)]
fn fire_hooks(
    hooks: &mut [Hook],
    kv: &mut BTreeMap<String, String>,
    node: &str,
    point: HookPoint,
    ctx: Vec<Value>,
    ev: Value,
    scope: Option<&Scope>,
    link: &mut dyn Link,
    plat: &mut dyn Platform,
) -> Decision {
    let mut decision = Decision::Allow;
    // 初始栈上的字符串截到 Hook 的上限（完整内容在 event 里）
    let ctx: Vec<Value> = ctx
        .into_iter()
        .map(|v| match v {
            Value::Str(s) if s.len() > HOOK_LIMITS.max_str => {
                let mut cut = HOOK_LIMITS.max_str;
                while !s.is_char_boundary(cut) {
                    cut -= 1;
                }
                Value::Str(s[..cut].to_string())
            }
            v => v,
        })
        .collect();
    for h in hooks.iter_mut().filter(|h| h.point == point) {
        // 带命名空间的 Hook 只看这个命名空间的任务
        if let Some(ns) = &h.ns {
            if scope.is_none_or(|s| s.ns != *ns) {
                continue;
            }
        }
        h.fires += 1;
        let mut host = HookHost {
            node,
            kv,
            link: &mut *link,
            source: h.id,
            ev: &ev,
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
        if !point.can_deny() {
            continue;
        }
        let verdict = e.verdict();
        if verdict == ak_vm::Verdict::Allow {
            continue;
        }
        let (word, d) = match verdict {
            ak_vm::Verdict::Approval(why) => ("approval", Decision::Approval(h.id, why)),
            _ => {
                h.denies += 1;
                ("deny", Decision::Deny(h.id))
            }
        };
        plat.console(&format!(
            "[hook] #{} ({}) {} at {}\n",
            h.id,
            h.owner,
            if word == "deny" {
                "denied"
            } else {
                "asked for approval"
            },
            point.name()
        ));
        // 判定的审计记录：控制面持久化
        let detail = match &d {
            Decision::Approval(_, why) => why.clone(),
            _ => text.clone(),
        };
        let tool = ev
            .as_map()
            .and_then(|m| m.get("tool"))
            .map(|t| t.to_string())
            .unwrap_or_default();
        let mut l = Line::new("AUDIT")
            .kv("kind", &format!("hook.{word}"))
            .num("hook", h.id)
            .kv("point", point.name())
            .text("user", &h.user)
            .text("tool", &tool)
            .text("detail", &detail);
        if let Some(sc) = scope {
            l = l.num("task", sc.task);
        }
        link.write_str(&l.finish());
        if decision == Decision::Allow
            || matches!(decision, Decision::Approval(..)) && matches!(d, Decision::Deny(_))
        {
            decision = d;
        }
    }
    decision
}

/// Hook 能用的工具：节点名、时钟、节点本地的 Hook 记忆（不是任务的记忆）、发事件。
fn hook_tool(
    t: Tool,
    args: &[Value],
    node: &str,
    kv: &mut BTreeMap<String, String>,
    link: &mut dyn Link,
    source: &str,
) -> Result<Option<Value>, String> {
    match t {
        Tool::Node => Ok(Some(Value::Str(node.into()))),
        Tool::Clock => Ok(Some(Value::Int(0))),
        // 改动顺手告诉控制面（持久化、`cluster/` 的键转给别的节点，见 hookkv.rs）
        Tool::KvSet => {
            hookkv::set(kv, link, args[0].to_string(), args[1].to_string())?;
            Ok(None)
        }
        Tool::KvGet => Ok(Some(Value::Str(
            kv.get(&args[0].to_string()).cloned().unwrap_or_default(),
        ))),
        Tool::KvDel => {
            hookkv::del(kv, link, &args[0].to_string());
            Ok(None)
        }
        Tool::KvList => {
            let p = args[0].to_string();
            Ok(Some(Value::list(
                kv.keys()
                    .filter(|k| k.starts_with(&p))
                    .map(|k| Value::str(k))
                    .collect(),
            )))
        }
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
        _ => Err("not available in hooks".into()),
    }
}

struct HookHost<'a> {
    node: &'a str,
    kv: &'a mut BTreeMap<String, String>,
    link: &'a mut dyn Link,
    source: u64,
    ev: &'a Value,
}

impl Host for HookHost<'_> {
    fn call(&mut self, t: Tool, args: Vec<Value>) -> Result<Option<Value>, String> {
        let src = format!("hook:{}", self.source);
        hook_tool(t, &args, self.node, self.kv, self.link, &src)
    }
    fn context(&self) -> Option<Value> {
        Some(self.ev.clone())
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
    /// 控制面开着集群 DNS（有上联网卡的节点直接向它查名字）
    cluster_dns: bool,
    /// NetworkPolicy 出站白名单（None 不限）
    egress: Option<&'a str>,
    task: u64,
    env: &'a BTreeMap<String, String>,
    last_hb: &'a mut u64,
    done: u64,
    nhooks: u64,
    node: &'a str,
    /// Hook 的节点本地记忆（任务的记忆在控制面）
    kv: &'a mut BTreeMap<String, String>,
    hooks: &'a mut Vec<Hook>,
    io: &'a mut Io,
    link: &'a mut dyn Link,
    plat: &'a mut dyn Platform,
    /// 控制面发了 CANCEL（Pod 被删掉、或者已经在别的节点上重跑）
    cancelled: bool,
    /// CANCEL 带的宽限期（毫秒）
    grace_ms: Option<u64>,
    /// 控制面发了 STOP（终端里按了 Ctrl-Z）还没发 CONT：下一次 tick 停在那里等
    stopped: bool,
    /// 输出实时送回控制面（`OUT`）：RUN 带 `stream=1`，或者跑着的时候控制面发了 `STREAM`
    /// （有人 attach 或者 `logs -f`）
    stream: bool,
    /// 已经送出去的输出长度
    sent: usize,
    /// 治理和可靠性：预算、要批准的工具、检查点、调用编号
    opts: TaskOpts,
    /// 任务被授予的权限：模型驱动的工具调用（`TOOLCALL`）在节点上再按它检查一遍
    caps: &'a [String],
    /// 任务的程序源码：Pod 导出给模型的 AgentScript 词从这里取定义
    src: &'a str,
    /// 并发模式的运行时：等待时放开大锁睡眠（None 是单线程模式，等待时调 `Platform::idle`）
    rt: Option<&'static dyn Runtime>,
    /// 等待时可以接本节点服务型 Pod 的入站请求。并发模式的任务线程里是 false：分发线程在接，
    /// 而且任务线程里的服务型 Pod 列表（`local`）是开始时拍的快照
    accept: bool,
    /// Pod 的身份（securityContext.runAsUser / runAsGroup）：节点磁盘上的文件按它检查权限
    uid: u32,
    gid: u32,
    /// 这个 Pod 自己的地址（它的网络命名空间）：发起的连接用它作源地址，回环只到它自己。
    /// None 是没有自己地址的 Pod（节点不在 Pod 网络里），用节点的协议栈
    own4: Option<&'a str>,
    own6: Option<&'a str>,
    /// 跑的是 Linux 镜像容器：控制面转给这个 Pod 的 INVOKE 交给它自己监听的端口（[`Host::take_invoke`]）
    image: bool,
    invokes: VecDeque<ak_vm::Invoke>,
    /// 控制面要停掉的多容器 Pod 里的容器（`KILLCTR`）：(容器名, 原因, 宽限期秒数)
    ctr_kills: VecDeque<(String, String, u64)>,
    /// 这个任务里并发的线（`par`、模型并行的工具调用，见 lanes.rs）
    lanes: lanes::LaneCtx,
}

/// `stdin@` 等一行输入最多等多久（有人在终端前慢慢打字）
const STDIN_TIMEOUT_SECS: u64 = 3600;

/// 被取消的任务的错误信息
pub const CANCELLED: &str = "cancelled by the control plane";

/// 工具有没有结果值（检查点恢复时按它还原缓存的结果）
fn returns_value(t: Tool) -> bool {
    !matches!(
        t,
        Tool::KvSet
            | Tool::KvDel
            | Tool::HistAdd
            | Tool::Notify
            | Tool::FilePut
            | Tool::FileDel
            | Tool::TtySet
            | Tool::Publish
            | Tool::Subscribe
            | Tool::Reply
    )
}

/// 结果是 JSON（列表、映射）的工具：控制面回的文本按 JSON 解析（检查点恢复时缓存的结果也一样）
fn returns_json(t: Tool) -> bool {
    matches!(t, Tool::Receive | Tool::Agents)
}

/// 这次调用会不会改变外部世界（`api` / `http` 的 GET、HEAD 不算）
fn side_effect(t: Tool, args: &[Value]) -> bool {
    if matches!(t, Tool::Api | Tool::Http) {
        let m = args
            .first()
            .map(|a| a.to_string().to_uppercase())
            .unwrap_or_default();
        return !matches!(m.as_str(), "GET" | "HEAD");
    }
    t.side_effect()
}

impl TaskHost<'_> {
    fn scope(&self) -> Scope {
        Scope {
            task: self.task,
            ns: self
                .env
                .get("POD_NAMESPACE")
                .cloned()
                .unwrap_or_else(|| "default".into()),
            pod: self.env.get("POD_NAME").cloned().unwrap_or_default(),
        }
    }

    fn fire(&mut self, point: HookPoint, ctx: Vec<Value>, extra: &[(&str, Value)]) -> Decision {
        if !self.hooks.iter().any(|h| h.point == point) {
            return Decision::Allow;
        }
        let sc = self.scope();
        let ev = with(event_of(point, self.node, Some(&sc), &ctx), extra);
        fire_hooks(
            self.hooks,
            self.kv,
            self.node,
            point,
            ctx,
            ev,
            Some(&sc),
            self.link,
            self.plat,
        )
    }

    /// 检查点模式下给发往控制面的请求带上这次调用的编号（幂等键）
    fn tag(&self, l: Line) -> Line {
        if self.opts.ckpt {
            l.num("idem", self.opts.seq)
        } else {
            l
        }
    }

    /// 预算：每种工具（和 `*` 全部工具）最多调用多少次
    fn charge_budget(&mut self, t: Tool) -> Result<(), String> {
        for key in [t.name(), "*"] {
            let used = self.counts_mut().get(key).copied().unwrap_or(0);
            if let Some(&max) = self.opts.budget.get(key) {
                if used >= max {
                    let what = if key == "*" { "tool calls" } else { key };
                    self.link.write_str(
                        &Line::new("AUDIT")
                            .kv("kind", "budget")
                            .num("task", self.task)
                            .text("tool", t.name())
                            .text("detail", &format!("budget of {max} {what} used up"))
                            .finish(),
                    );
                    return Err(format!("budget exceeded: {max} {what} allowed"));
                }
            }
        }
        // 跨 Pod、按时间窗的配额在控制面上数：这个工具有配额时先问一下（用完了的错误能 try 接住）
        // 控制面一次可能批好几次（`ok N 时刻`）：批下来的在本地扣完才再问，不是每次都来回
        if self.opts.quota.iter().any(|q| q == "*" || q == t.name()) {
            let have = self
                .quota_left_mut()
                .get(t.name())
                .is_some_and(|(n, _)| *n > 0);
            self.opts.quota_stats.1 += 1;
            if !have {
                self.opts.quota_stats.0 += 1;
            }
            match have {
                true => {
                    if let Some((n, _)) = self.quota_left_mut().get_mut(t.name()) {
                        *n -= 1;
                    }
                }
                false => {
                    let line = Line::new("QUOTA")
                        .num("task", self.task)
                        .kv("tool", t.name())
                        .kv("want", "1")
                        .finish();
                    let a = self.wait_answer(line)?;
                    let mut w = a.split_whitespace().skip(1);
                    let n: u64 = w.next().and_then(|x| x.parse().ok()).unwrap_or(1);
                    let at: u64 = w.next().and_then(|x| x.parse().ok()).unwrap_or(0);
                    if n > 1 {
                        self.quota_left_mut()
                            .insert(t.name().to_string(), (n - 1, at));
                    }
                }
            }
        }
        // 几条线（lanes.rs）记在任务的同一份计数上
        for key in [t.name(), "*"] {
            *self.counts_mut().entry(key.to_string()).or_insert(0) += 1;
        }
        Ok(())
    }

    /// 人工批准：控制面建一条批准请求，任务停在这里等用户批准或拒绝（超时算拒绝）
    fn approval(&mut self, t: Tool, args: &[Value], by: &str, why: &str) -> Result<(), String> {
        let line = Line::new("APPROVE")
            .num("task", self.task)
            .num("seq", self.opts.seq)
            .kv("tool", t.name())
            .text("args", &ak_vm::json::stringify(&Value::list(args.to_vec())))
            .text("by", by)
            .text("reason", why)
            .num("timeout", self.opts.approve_timeout)
            .finish();
        self.plat.console(&format!(
            "[agent] task {}: {} waits for approval ({by})\n",
            self.task,
            t.name()
        ));
        let r = self.wait_answer_for(line, self.opts.approve_timeout + 30);
        match r {
            Ok(_) => Ok(()),
            Err(e) if e == CANCELLED => Err(e),
            Err(e) => Err(format!("not approved: {e}")),
        }
    }

    /// 检查点模式下有副作用的调用：先问控制面这个编号的调用以前有没有做过
    /// （恢复之后重放到这里）。没做过返回 None 接着做；做完了返回缓存的结果；做了一半返回错误。
    fn begin(&mut self, t: Tool) -> Option<Result<Option<Value>, String>> {
        let line = Line::new("BEGIN")
            .num("task", self.task)
            .num("seq", self.opts.seq)
            .kv("tool", t.name())
            .finish();
        match self.wait_answer(line) {
            Err(e) => Some(Err(e)),
            Ok(a) if a == "new" => None,
            Ok(a) => {
                // 分块存的大结果：`parts\n块数\nok|err\n校验和`，一块一块要回来（控制面的 bigresult.rs）
                let a = match a.strip_prefix("parts\n") {
                    Some(head) => match self.fetch_parts(t, head) {
                        Ok(full) => full,
                        Err(e) => return Some(Err(e)),
                    },
                    None => a,
                };
                // "ok\n结果" 或 "err\n错误"
                let (st, text) = a.split_once('\n').unwrap_or((a.as_str(), ""));
                self.plat.console(&format!(
                    "[agent] task {}: call #{} ({}) already done before the restart; using its result\n",
                    self.task,
                    self.opts.seq,
                    t.name()
                ));
                Some(if st == "ok" {
                    Ok(returns_value(t).then(|| {
                        if returns_json(t) {
                            ak_vm::json::parse(text).unwrap_or_else(|_| Value::str(text))
                        } else {
                            Value::str(text)
                        }
                    }))
                } else {
                    Err(text.to_string())
                })
            }
        }
    }

    /// 重放到一个结果很大的调用：按块要回来，拼好核对校验和，返回 "ok\n结果" / "err\n错误"
    fn fetch_parts(&mut self, t: Tool, head: &str) -> Result<String, String> {
        let mut w = head.lines();
        let n: u64 = w.next().and_then(|x| x.parse().ok()).unwrap_or(0);
        let st = w.next().unwrap_or("err").to_string();
        let sum: u64 = w.next().and_then(|x| x.parse().ok()).unwrap_or(0);
        let mut all = String::new();
        for i in 0..n {
            let line = Line::new("BEGIN")
                .num("task", self.task)
                .num("seq", self.opts.seq)
                .kv("tool", t.name())
                .num("part", i)
                .finish();
            all.push_str(&self.wait_answer(line)?);
        }
        if ak_proto::delta::fnv64(&all) != sum {
            return Err(format!(
                "outcome unknown: the cached result of call #{} does not match its checksum",
                self.opts.seq
            ));
        }
        Ok(format!("{st}\n{all}"))
    }

    /// 有副作用的调用做完了：告诉控制面结果（恢复后重放到这个编号时直接用）。
    /// 结果大于 [`DONE_CHUNK`] 时分块报（控制面一块一个对象存，见它的 bigresult.rs），大于 [`DONE_MAX`] 的不报
    /// （控制面不缓存，重放时“结果未知”）
    fn done(&mut self, r: &Result<Option<Value>, String>) {
        let (st, text) = match r {
            Ok(v) => ("ok", v.as_ref().map(|v| v.to_string()).unwrap_or_default()),
            Err(e) => ("err", e.clone()),
        };
        if text.len() > DONE_MAX {
            return;
        }
        if text.len() > DONE_CHUNK {
            // 按字符边界切，每块不超过 DONE_CHUNK 字节
            let mut parts = Vec::new();
            let mut rest = text.as_str();
            while !rest.is_empty() {
                let mut cut = rest.len().min(DONE_CHUNK);
                while !rest.is_char_boundary(cut) {
                    cut -= 1;
                }
                parts.push(&rest[..cut]);
                rest = &rest[cut..];
            }
            let sum = ak_proto::delta::fnv64(&text);
            for (i, p) in parts.iter().enumerate() {
                self.link.write_str(
                    &Line::new("DONE")
                        .num("task", self.task)
                        .num("seq", self.opts.seq)
                        .kv("status", st)
                        .num("part", i as u64)
                        .num("parts", parts.len() as u64)
                        .num("sum", sum)
                        .text("text", p)
                        .finish(),
                );
            }
            return;
        }
        self.link.write_str(
            &Line::new("DONE")
                .num("task", self.task)
                .num("seq", self.opts.seq)
                .kv("status", st)
                .text("text", &text)
                .finish(),
        );
    }

    /// 任务的记忆在控制面：按 Pod 的作用域存，持久化、复制
    fn kv(&mut self, t: Tool, args: &[Value]) -> Result<Option<Value>, String> {
        let get = |i: usize| args.get(i).map(|a| a.to_string()).unwrap_or_default();
        let (op, l) = match t {
            Tool::KvSet => (
                "set",
                Line::new("KV").text("key", &get(0)).text("val", &get(1)),
            ),
            Tool::KvGet => ("get", Line::new("KV").text("key", &get(0))),
            Tool::KvDel => ("del", Line::new("KV").text("key", &get(0))),
            Tool::KvList => ("list", Line::new("KV").text("key", &get(0))),
            Tool::HistAdd => (
                "hist-add",
                Line::new("KV")
                    .text("key", &get(0))
                    .text("role", &get(1))
                    .text("val", &get(2)),
            ),
            _ => (
                "hist-get",
                Line::new("KV").text("key", &get(0)).text("n", &get(1)),
            ),
        };
        let line = self.tag(l.num("task", self.task).kv("op", op)).finish();
        let a = self.wait_answer(line)?;
        Ok(match t {
            Tool::KvSet | Tool::KvDel | Tool::HistAdd => None,
            Tool::KvList | Tool::HistGet => {
                Some(ak_vm::json::parse(&a).map_err(|e| format!("bad answer: {e}"))?)
            }
            _ => Some(Value::Str(a)),
        })
    }

    /// 经控制面的模型调用：`chat` / `chat-sys` / `chat-reset` / `agent`
    fn model_call(&mut self, t: Tool, args: &[Value]) -> Result<Option<Value>, String> {
        let arg0 = args.first().map(|a| a.to_string()).unwrap_or_default();
        match t {
            Tool::Chat | Tool::ChatSystem | Tool::ChatReset => {
                // 多轮对话：历史在控制面（按 Pod 和会话名），这里只送会话名和这一轮的内容
                let get = |i: usize| args.get(i).map(|a| a.to_string()).unwrap_or_default();
                let op = match t {
                    Tool::Chat => "send",
                    Tool::ChatSystem => "system",
                    _ => "reset",
                };
                let line = self
                    .model_seq(Line::new("CHAT").num("task", self.task))
                    .kv("op", op)
                    .text("conv", &arg0)
                    .text("text", &get(1))
                    .finish();
                let a = self.wait_answer_for(line, MODEL_TIMEOUT_SECS)?;
                Ok((t == Tool::Chat).then_some(Value::Str(a)))
            }
            Tool::Agent => {
                // 模型驱动的循环在控制面；它要调工具时发 TOOLCALL 过来，在这里（按本任务的权限和 Hook）执行
                let line = self
                    .model_seq(Line::new("AGENT").num("task", self.task))
                    .text("goal", &arg0)
                    .finish();
                self.wait_answer_for(line, MODEL_TIMEOUT_SECS)
                    .map(|a| Some(Value::Str(a)))
            }
            _ => Err("unsupported".into()),
        }
    }

    /// 真正执行一个工具
    fn dispatch(&mut self, t: Tool, args: &[Value]) -> Result<Option<Value>, String> {
        let src = format!("task:{}", self.task);
        match t {
            Tool::Node => return Ok(Some(Value::Str(self.node.into()))),
            Tool::KvSet
            | Tool::KvGet
            | Tool::KvDel
            | Tool::KvList
            | Tool::HistAdd
            | Tool::HistGet => return self.kv(t, args),
            Tool::Notify => {
                let l = Line::new("EVENT")
                    .kv("node", self.node)
                    .kv("source", &src)
                    .kv("point", "notify")
                    .num("task", self.task);
                let l = self.tag(l).text("text", &args[0].to_string()).finish();
                self.link.write_str(&l);
                return Ok(None);
            }
            Tool::Ask | Tool::Chat | Tool::Agent => {
                // 发给模型的内容：ask 的提示词、chat 这一轮的话、agent 的目标
                let prompt = match t {
                    Tool::Chat => args.get(1).map(|a| a.to_string()).unwrap_or_default(),
                    _ => args[0].to_string(),
                };
                match self.fire(
                    HookPoint::ModelBefore,
                    vec![Value::Int(self.task as i64), Value::str(&prompt)],
                    &[("prompt", Value::str(&prompt))],
                ) {
                    Decision::Deny(h) => {
                        return Err(format!("denied by hook #{h} at model.before"))
                    }
                    Decision::Approval(h, why) => {
                        self.approval(t, args, &format!("hook:{h}"), &why)?
                    }
                    Decision::Allow => {}
                }
                let answer = match t {
                    Tool::Ask => self.ask(&prompt)?,
                    _ => match self.model_call(t, args)? {
                        Some(v) => v.to_string(),
                        None => String::new(),
                    },
                };
                let ctx = vec![
                    Value::Int(self.task as i64),
                    Value::str(&prompt),
                    Value::str(&answer),
                ];
                match self.fire(
                    HookPoint::ModelAfter,
                    ctx,
                    &[
                        ("prompt", Value::str(&prompt)),
                        ("answer", Value::str(&answer)),
                    ],
                ) {
                    Decision::Allow => {}
                    Decision::Deny(h) | Decision::Approval(h, _) => {
                        return Err(format!("answer withheld by hook #{h} at model.after"))
                    }
                }
                return Ok(Some(Value::Str(answer)));
            }
            _ => {}
        }
        let arg0 = args.first().map(|a| a.to_string()).unwrap_or_default();
        let _ = &arg0;
        match t {
            Tool::Env => Ok(Some(Value::Str(
                self.env
                    .get(&args.first().map(|a| a.to_string()).unwrap_or_default())
                    .cloned()
                    .unwrap_or_default(),
            ))),
            Tool::Clock => Ok(Some(Value::Int(self.plat.uptime_secs() as i64))),
            Tool::Ms => Ok(Some(Value::Int(self.plat.millis() as i64))),
            Tool::Time => Ok(Some(Value::Int(self.plat.wall_secs() as i64))),
            Tool::Sleep => {
                let ms = match args.first() {
                    Some(Value::Int(n)) => (*n).clamp(0, MAX_SLEEP_MS) as u64,
                    _ => return Err("sleep needs a number of milliseconds".into()),
                };
                self.sleep(ms).map(|()| None)
            }
            Tool::Ask => self.ask(&arg0).map(|a| Some(Value::Str(a))),
            Tool::Call => {
                let req = args.get(1).map(|a| a.to_string()).unwrap_or_default();
                let line = self
                    .tag(Line::new("CALL"))
                    .num("task", self.task)
                    .kv("svc", &args[0].to_string())
                    .text("req", &req)
                    .finish();
                self.wait_answer(line).map(|a| Some(Value::Str(a)))
            }
            Tool::FileGet
            | Tool::FilePut
            | Tool::FileDel
            | Tool::Files
            | Tool::FileGet64
            | Tool::FilePut64 => {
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
                    // 二进制：控制面那边按字节读写，ANSWER / data 是 base64
                    Tool::FileGet64 => "read64",
                    Tool::FilePut64 => "write64",
                    _ => "list",
                };
                let line = self
                    .tag(Line::new("FILE"))
                    .num("task", self.task)
                    .kv("op", op)
                    .text("path", &get(0))
                    .text("data", &get(1))
                    .finish();
                let r = self.wait_answer(line)?;
                Ok(match t {
                    Tool::FilePut | Tool::FileDel | Tool::FilePut64 => None,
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
            Tool::Ping => {
                let host = args.first().map(|a| a.to_string()).unwrap_or_default();
                self.ping(&host).map(|ms| Some(Value::Int(ms)))
            }
            Tool::Api => {
                // 参数按压栈顺序：方法、路径、请求体；控制面以 Pod 的 ServiceAccount 身份执行
                let get = |i: usize| args.get(i).map(|a| a.to_string()).unwrap_or_default();
                let line = self
                    .tag(Line::new("API"))
                    .num("task", self.task)
                    .kv("method", &get(0).to_uppercase())
                    .text("path", &get(1))
                    .text("body", &get(2))
                    .finish();
                self.wait_answer(line).map(|a| Some(Value::Str(a)))
            }
            Tool::ChatSystem | Tool::ChatReset => self.model_call(t, args),
            Tool::Publish
            | Tool::Subscribe
            | Tool::Receive
            | Tool::Request
            | Tool::Reply
            | Tool::Agents
            | Tool::Handoff => {
                // 消息总线和发现在控制面（见 akd 的 agentbus.rs）
                let get = |i: usize| args.get(i).map(|a| a.to_string()).unwrap_or_default();
                let ms = |i: usize| match args.get(i) {
                    Some(Value::Int(n)) => (*n).clamp(1, 3_600_000) as u64,
                    _ => 30_000,
                };
                let (op, topic, text, wait) = match t {
                    Tool::Publish => ("pub", get(0), get(1), 0),
                    Tool::Subscribe => ("sub", get(0), String::new(), 0),
                    Tool::Receive => ("recv", get(0), String::new(), ms(1)),
                    Tool::Request => ("request", get(0), get(1), ms(2)),
                    // 收到的消息（映射）整个送回去，控制面从里面取回信地址
                    Tool::Reply => ("reply", get(0), get(1), 0),
                    Tool::Agents => ("agents", get(0), String::new(), 0),
                    _ => ("handoff", get(0), get(1), 120_000),
                };
                let line = self
                    .tag(Line::new("BUS"))
                    .num("task", self.task)
                    .kv("op", op)
                    .text("topic", &topic)
                    .text("text", &text)
                    .num("ms", wait)
                    .num("seq", self.opts.seq)
                    .finish();
                let a = self.wait_answer_for(line, wait / 1000 + 30)?;
                Ok(if returns_json(t) {
                    Some(ak_vm::json::parse(&a).map_err(|e| format!("bad answer: {e}"))?)
                } else if returns_value(t) {
                    Some(Value::Str(a))
                } else {
                    None
                })
            }
            Tool::Delegate => {
                // 控制面建一个子 Agent 的 Pod，等它跑完（等的时候控制面发 KEEPALIVE）
                let goal = args.first().map(|a| a.to_string()).unwrap_or_default();
                let opts = match args.get(1) {
                    Some(v @ Value::Map(_)) => v.to_string(),
                    Some(Value::Str(s)) if s.trim_start().starts_with('{') => s.clone(),
                    _ => "{}".into(),
                };
                let line = self
                    .tag(Line::new("DELEGATE"))
                    .num("task", self.task)
                    .text("goal", &goal)
                    .text("opts", &opts)
                    .num("seq", self.opts.seq)
                    .finish();
                self.wait_answer_for(line, MODEL_TIMEOUT_SECS)
                    .map(|a| Some(Value::Str(a)))
            }
            _ => Err("unsupported".into()),
        }
    }
}

impl Host for TaskHost<'_> {
    fn mem_usage(&mut self, u: ak_vm::MemUsage) {
        // `par` 的线各有自己的虚拟机：只记主线的（线用的是 par 开始时剩下的额度）
        if self.lanes.lane == 0 {
            self.io.pod_mem_usage(self.task, u);
        }
    }
    fn call(&mut self, t: Tool, args: Vec<Value>) -> Result<Option<Value>, String> {
        // 挂起了就停在这个工具调用之前（大部分时间花在等工具的程序，Ctrl-Z 马上生效）
        self.pause();
        if let Some(why) = self.cancelled() {
            return Err(why);
        }
        // 线（lanes.rs）里不能用终端；一条线的调用编号用完了也不行
        if self.lanes.lane != 0 {
            if matches!(t, Tool::Stdin | Tool::Key) {
                return Err(format!("{} cannot be used inside par", t.name()));
            }
            if self.lanes.limit != 0 && self.opts.seq + 1 >= self.lanes.limit {
                return Err("too many tool calls in one par lane".into());
            }
        }
        // 这次调用的编号（检查点恢复后重放时编号一样，控制面按它去重）
        self.opts.seq += 1;
        self.charge_budget(t)?;
        let arg0 = args.first().map(|a| a.to_string()).unwrap_or_default();
        let ctx = vec![
            Value::Int(self.task as i64),
            Value::Str(t.name().into()),
            Value::Str(arg0),
        ];
        let all = Value::list(args.clone());
        let extra = [
            ("tool", Value::str(t.name())),
            ("args", all.clone()),
            ("seq", Value::Int(self.opts.seq as i64)),
        ];
        match self.fire(HookPoint::ToolCall, ctx, &extra) {
            Decision::Deny(hid) => return Err(format!("denied by hook #{hid}")),
            Decision::Approval(hid, why) => {
                self.approval(t, &args, &format!("hook:{hid}"), &why)?
            }
            Decision::Allow => {}
        }
        if self.opts.approve.iter().any(|a| a == t.name() || a == "*") {
            self.approval(t, &args, "policy", "spec.agent.approval")?;
        }
        let effect = self.opts.ckpt && self.depth == 0 && side_effect(t, &args);
        if effect {
            if let Some(r) = self.begin(t) {
                return r;
            }
        }
        let r = self.dispatch(t, &args);
        if effect {
            self.done(&r);
        }
        if self.hooks.iter().any(|h| h.point == HookPoint::ToolResult) {
            let (ok, text) = match &r {
                Ok(v) => (1, v.clone().unwrap_or(Value::Str(String::new()))),
                Err(e) => (0, Value::str(e)),
            };
            let ctx = vec![
                Value::Int(self.task as i64),
                Value::Str(t.name().into()),
                text.clone(),
            ];
            self.fire(
                HookPoint::ToolResult,
                ctx,
                &[
                    ("tool", Value::str(t.name())),
                    ("args", all),
                    ("ok", Value::Int(ok)),
                    ("result", text),
                ],
            );
        }
        r
    }
    fn wants_checkpoint(&self) -> bool {
        // 线里不做检查点（`par` 做完以后在任务上做）
        self.opts.ckpt && self.depth == 0 && self.lanes.lane == 0
    }
    fn par(
        &mut self,
        p: &Program,
        lanes: &[ak_vm::Lane],
        lim: &Limits,
    ) -> Option<Vec<ak_vm::LaneOut>> {
        self.par_lanes(p, lanes, lim)
    }
    fn take_resume(&mut self) -> Option<String> {
        if self.depth != 0 || self.lanes.lane != 0 {
            return None;
        }
        self.opts.resume.take()
    }
    /// 检查点用不了：从头跑（编号和计数清零），发 `checkpoint.discarded` 事件
    fn resume_failed(&mut self, why: &str) {
        let id = self.task;
        self.plat.console(&format!(
            "[agent] task {id}: cannot resume from the checkpoint ({why}); starting over\n"
        ));
        self.link.write_str(
            &Line::new("EVENT")
                .kv("node", self.node)
                .kv("source", &format!("task:{id}"))
                .kv("point", "checkpoint.discarded")
                .text("text", why)
                .finish(),
        );
        self.opts.seq = 0;
        self.opts.counts.clear();
    }
    fn checkpoint(&mut self, state: String) {
        if state.len() > MAX_CHECKPOINT {
            self.plat.console(&format!(
                "[agent] task {}: checkpoint of {} bytes is too large; not saved\n",
                self.task,
                state.len()
            ));
            return;
        }
        let line = Line::new("CKPT")
            .num("task", self.task)
            .num("run", self.opts.run)
            .num("seq", self.opts.seq)
            .text("counts", &counts_wire(&self.opts.counts));
        // 增量：和上一次发的比，只发中间变了的部分；变化太大（省不到四分之一）或者到了该发整份的时候发整份
        let full = self.opts.ckpt_sent % CKPT_FULL_EVERY == 0;
        let line = match &self.opts.ckpt_last {
            Some((base, old)) if !full => {
                // 自己先拼一遍：拼不回原样（不是 JSON 对象之类）就发整份
                let d = ak_proto::delta::diff_obj(old, &state).filter(|d| {
                    d.len() * 4 < state.len() * 3
                        && ak_proto::delta::apply_obj(old, d).as_deref() == Some(state.as_str())
                });
                match d {
                    Some(d) => line
                        .num("base", *base)
                        .num("blen", old.len() as u64)
                        .text("mid", &d)
                        .num("sum", ak_proto::delta::fnv64(&state)),
                    None => line.text("state", &state),
                }
            }
            _ => line.text("state", &state),
        };
        self.link.write_str(&line.finish());
        self.opts.ckpt_sent += 1;
        self.opts.ckpt_last = Some((self.opts.seq, state));
    }
    fn tick(&mut self) {
        self.heartbeat();
        // 算得久的任务也要看控制面发来的消息：CANCEL 停下这个任务，RESYNC 重新注册，
        // 本节点服务型 Pod 的请求就地处理（嵌套运行的不看，消息留给外层）
        if self.depth == 0 {
            while let Some(line) = self
                .io
                .read_for(self.link, lanes::lane_key(self.task, self.lanes.lane))
            {
                if let Some(m) = Msg::parse(&line) {
                    if m.verb == "CANCEL" && m.get_u64("task") == Some(self.task) {
                        self.cancelled = true;
                        self.grace_ms = m.get_u64("grace").map(|s| s.saturating_mul(1000));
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
        (self.cancelled || self.lane_cancelled()).then(|| CANCELLED.to_string())
    }

    fn cancel_grace_ms(&self) -> Option<u64> {
        self.grace_ms
    }

    fn pod_ip(&self) -> Option<String> {
        self.own4.map(String::from)
    }

    fn egress_policy(&self) -> Option<String> {
        self.egress.map(String::from)
    }

    fn take_invoke(&mut self) -> Option<ak_vm::Invoke> {
        self.invokes.pop_front()
    }

    fn take_ctr_kill(&mut self) -> Option<(String, String, u64)> {
        self.ctr_kills.pop_front()
    }

    fn invoked(&mut self, call: u64, code: u16, body: &str) {
        self.link.write_str(
            &Line::new("INVOKED")
                .num("call", call)
                .num("code", code as u64)
                .text("body", body)
                .finish(),
        );
    }

    fn dns(&mut self, query: &[u8], tcp: bool, upstream: bool) -> Result<Vec<u8>, String> {
        // 集群 DNS 在控制面（akd 的 netsvc）：报文原样经链路过去（RESOLVE raw=），回答原样回来
        let mut l = Line::new("RESOLVE")
            .num("task", self.task)
            .kv("raw", &ak_proto::dns::to_hex(query));
        if tcp {
            l = l.kv("tcp", "1");
        }
        if upstream {
            l = l.kv("upstream", "1");
        }
        let a = self.wait_answer(l.finish())?;
        ak_proto::dns::from_hex(&a).ok_or_else(|| "bad DNS answer from the control plane".into())
    }

    fn service_endpoint(&mut self, ip: &str, port: u16, udp: bool) -> Result<String, String> {
        let host = if ip.contains(':') {
            format!("[{ip}]")
        } else {
            ip.to_string()
        };
        let url = format!("{}://{host}:{port}", if udp { "udp" } else { "tcp" });
        let (code, body) = self.http_via_cp_ip(
            "service",
            if udp { "UDP" } else { "TCP" },
            &url,
            "",
            Some(ip.to_string()),
        )?;
        match code {
            // 控制面选好的端点在同一个 Pod 网络上：直连
            0 => Ok(body.trim().to_string()),
            403 => Err(format!("connection to {ip}:{port} denied by NetworkPolicy")),
            _ => Err(format!(
                "service {ip}:{port}: no endpoint on this pod network ({})",
                body.trim_end()
            )),
        }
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

    fn ctr_report(&mut self, ctr: &str, what: &str, text: &str) {
        // 多容器 Pod：容器的状态和输出（`CTR task= run= name= what= text=`，见 3 节“OCI 容器镜像”）
        self.link.write_str(
            &Line::new("CTR")
                .num("task", self.task)
                .num("run", self.opts.run)
                .kv("name", ctr)
                .kv("what", what)
                .text("text", text)
                .finish(),
        );
    }

    fn egress(
        &mut self,
        op: &str,
        conn: u64,
        data: &[u8],
        wait_ms: u64,
    ) -> Result<Vec<u8>, String> {
        // 经控制面转出去的集群外 TCP 连接（`EGRESS task= op= conn= data=十六进制 wait=`，见 3 节“OCI 容器镜像”）
        let line = Line::new("EGRESS")
            .num("task", self.task)
            .kv("op", op)
            .num("conn", conn)
            .kv("data", &ak_proto::hex_encode(data))
            .num("wait", wait_ms)
            .finish();
        let a = self.wait_answer(line)?;
        ak_proto::hex_decode(&a).ok_or_else(|| "malformed egress answer".into())
    }

    fn image(&mut self, digest: &str, off: u64) -> Result<(u64, Vec<u8>), String> {
        // 镜像的根文件系统归档在控制面：`IMAGE` 要一块，ANSWER 的文本是 `总长\nbase64`
        let line = Line::new("IMAGE")
            .num("task", self.task)
            .kv("digest", digest)
            .num("off", off)
            .finish();
        let a = self.wait_answer(line)?;
        let (total, b64) = a.split_once('\n').ok_or("malformed image chunk")?;
        let total = total.parse().map_err(|_| "malformed image chunk")?;
        Ok((total, decode_binary(b64.as_bytes())?))
    }
}

fn heartbeat_line(
    node: &str,
    busy: u64,
    free_mb: u64,
    done: u64,
    hooks: u64,
    pressure: bool,
    podmem: &str,
) -> String {
    let l = Line::new("HB")
        .kv("node", node)
        .num("busy", busy)
        .num("free_mb", free_mb)
        .num("done", done)
        .num("hooks", hooks)
        .num("pressure", pressure as u64);
    // 在跑的 Pod 的内存（`任务:用量:上限:交换:回收`，字节；控制面的 PodMetrics 用，见 podmem.rs）
    if podmem.is_empty() {
        l.finish()
    } else {
        l.kv("podmem", podmem).finish()
    }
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
        let (host, port_text) =
            ak_proto::ipv6::split_host_port(hostport).unwrap_or((hostport, None));
        let literal = ak_proto::dns::parse_ipv4(host);
        let path = rest.find('/').map(|i| &rest[i..]).unwrap_or("/");
        let port: u16 = port_text.and_then(|p| p.parse().ok()).unwrap_or(80);
        let ip = match self.resolve_addr(host)? {
            ak_proto::ipv6::IpAddr::V4(a) => a,
            // IPv6：Service 的 IPv6 ClusterIP、Pod 的 IPv6 地址
            ak_proto::ipv6::IpAddr::V6(a) => return self.http6(method, a, port, path, body),
        };
        if self.own_loopback(&ak_proto::ipv6::IpAddr::V4(ip)) {
            // Pod 自己的回环：只到这个 Pod 自己的端口
            return self.loopback_call(port, method, path, body);
        }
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

    /// 名字经控制面解析（RESOLVE）：节点只有 Pod 网卡（没有上联网卡），或者有上联网卡但控制面没开集群 DNS
    /// （上联网卡上 DHCP 给的名字服务器不认识集群里的名字）。两块网卡都没有的节点照旧问 Platform（它会报没有网络）。
    fn names_via_cp(&self) -> bool {
        (!self.node_ip && self.pod_ip.is_some()) || (self.node_ip && !self.cluster_dns)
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
        if self.names_via_cp() {
            // 节点没有上联网卡（只有 Pod 网卡），或者控制面没开集群 DNS（akd 没有 --dns：上联网卡上的 DHCP
            // 名字服务器不认识集群里的名字）：经控制面解析，控制面按集群状态答，别的名字用它那台机器的解析器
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

    /// 主机名 → 地址（IPv4 或 IPv6）：字面量直接用（IPv6 可以带方括号）；域名先查 A 记录，
    /// 没有 A 记录时查 AAAA（只有 IPv6 地址的 Service：`ipFamilies: [IPv6]`）。
    fn resolve_addr(&mut self, host: &str) -> Result<ak_proto::ipv6::IpAddr, String> {
        use ak_proto::ipv6::IpAddr;
        if let Some(a) = IpAddr::parse(host) {
            return Ok(a);
        }
        if host.eq_ignore_ascii_case("localhost") {
            return Ok(IpAddr::V4([127, 0, 0, 1]));
        }
        let e4 = match self.resolve_host(host) {
            Ok(a) => return Ok(IpAddr::V4(a)),
            Err(e) => e,
        };
        if e4 == CANCELLED {
            return Err(e4);
        }
        self.resolve_host6(host).map(IpAddr::V6).map_err(|_| e4)
    }

    /// AAAA：和 [`TaskHost::resolve_host`] 一样按 search 规则补全。
    fn resolve_host6(&mut self, host: &str) -> Result<[u8; 16], String> {
        let ns = self
            .env
            .get("POD_NAMESPACE")
            .cloned()
            .unwrap_or_else(|| "default".into());
        if self.names_via_cp() {
            let a = self.wait_answer(
                Line::new("RESOLVE")
                    .num("task", self.task)
                    .text("name", host)
                    .text("ns", &ns)
                    .kv("type", "AAAA")
                    .finish(),
            )?;
            return ak_proto::ipv6::parse_ipv6(a.trim())
                .ok_or_else(|| format!("{host}: no IPv6 address"));
        }
        let mut last = format!("{host}: no IPv6 address");
        for name in ak_proto::dns::candidates(host, &ns) {
            match self.plat.resolve6(&name) {
                Ok(ip) => return Ok(ip),
                Err(e) => last = e,
            }
        }
        Err(last)
    }

    /// 内核节点上有自己网络命名空间的 Pod 发往回环地址：只到它自己。
    fn own_loopback(&self, a: &ak_proto::ipv6::IpAddr) -> bool {
        self.own4.is_some() && self.plat.pod_loopback() && ak_proto::ipv6::is_loopback(a)
    }

    /// Pod 自己的回环（127.0.0.1 / ::1 / localhost）：这个 Pod 自己在这个端口上服务就就地跑，
    /// 否则和 Linux 一样马上 connection refused（不会到节点或者同一个节点上别的 Pod）。
    fn loopback_call(
        &mut self,
        port: u16,
        method: &str,
        path: &str,
        body: &str,
    ) -> Result<(u16, String), String> {
        let own = self.own4.and_then(ak_proto::dns::parse_ipv4);
        let source = self.source();
        if let Some(a) = own {
            if let Some(r) = self.local_call(a, port, method, path, body, &source) {
                return r.map_err(|_| format!("connection to 127.0.0.1:{port} refused"));
            }
        }
        Err(format!("connection to 127.0.0.1:{port} refused"))
    }

    /// 节点在内核的二层 Pod 网络（10.244.0.0/16、fd00:10:244::/56）上。
    fn on_l2_podnet(&self) -> bool {
        self.pod_ip
            .and_then(ak_proto::dns::parse_ipv4)
            .is_some_and(|o| o[0] == 10 && o[1] == 244)
    }

    /// 出站白名单（IPv4 和 IPv6，TCP）。
    fn check_egress_addr(&self, ip: &ak_proto::ipv6::IpAddr, port: u16) -> Result<(), String> {
        self.check_egress_addr_p(ip, port, "TCP")
    }

    /// 同上，协议是 `proto`（`TCP` / `UDP`）。
    fn check_egress_addr_p(
        &self,
        ip: &ak_proto::ipv6::IpAddr,
        port: u16,
        proto: &str,
    ) -> Result<(), String> {
        match (self.egress, ip) {
            (_, ak_proto::ipv6::IpAddr::V4(a)) => self.check_egress_p(*a, port, proto),
            (Some(list), a) if !ak_proto::policy::allows_addr_p(list, a, port, proto) => Err(
                format!("connection to {}:{port} denied by NetworkPolicy", a.host()),
            ),
            _ => Ok(()),
        }
    }

    /// IPv6 目标的 `http`：
    /// - Service 的 IPv6 ClusterIP（fd00:10:96::/112）：交给控制面选端点（同一个 Pod 网络上直连端点的
    ///   IPv6 地址，否则控制面转过去）；
    /// - 本节点 Pod 的 IPv6 地址：就地跑；别的 Pod 的 IPv6 地址：经 Pod 网络直连（源地址是这个 Pod 的 IPv6 地址）；
    /// - 其他 IPv6 地址：节点没有 IPv6 的上联，连不过去。
    fn http6(
        &mut self,
        method: &str,
        a: [u8; 16],
        port: u16,
        path: &str,
        body: &str,
    ) -> Result<(u16, String), String> {
        use ak_proto::ipv6::{fmt_ipv6, is_pod_ip6, is_service_ip6, IpAddr};
        let addr = IpAddr::V6(a);
        if self.own_loopback(&addr) {
            return self.loopback_call(port, method, path, body);
        }
        let source = self.source();
        let url = format!("http://[{}]:{port}{path}", fmt_ipv6(&a));
        if is_service_ip6(&a) {
            let (code, b) =
                self.http_via_cp_ip("service", method, &url, body, Some(fmt_ipv6(&a)))?;
            if code != 0 {
                return Ok((code, b));
            }
            // 控制面选好的端点（`[地址]:端口`，端点没有 IPv6 地址时是 IPv4 的）
            let (h, p) = ak_proto::ipv6::split_host_port(b.trim()).ok_or("malformed endpoint")?;
            let ep = IpAddr::parse(h).ok_or("malformed endpoint")?;
            let p: u16 = p.and_then(|p| p.parse().ok()).unwrap_or(80);
            self.check_egress_addr(&ep, p)?;
            if let Some(r) = self.local_call_addr(&ep, p, method, path, body, &source) {
                return r;
            }
            let target = format!("http://{}:{p}{path}", ep.host());
            let v4 = match ep {
                IpAddr::V4(x) => Some(x),
                IpAddr::V6(_) => None,
            };
            return self.net_http(method, &target, body, v4, &source);
        }
        self.check_egress_addr(&addr, port)?;
        if let Some(r) = self.local_call_addr(&addr, port, method, path, body, &source) {
            return r;
        }
        if is_pod_ip6(&a) && !self.on_l2_podnet() {
            return self.http_via_cp_ip("pod", method, &url, body, Some(fmt_ipv6(&a)));
        }
        let r = self.net_http(method, &url, body, None, &source);
        match r {
            Err(e) if is_pod_ip6(&a) && e != CANCELLED => self
                .http_via_cp_ip("pod", method, &url, body, Some(fmt_ipv6(&a)))
                .map_err(|e2| format!("{e}; via the control plane: {e2}")),
            r => r,
        }
    }

    /// [`TaskHost::local_call`]，IPv6 的 Pod 地址按它对应的 IPv4 地址找本节点的服务型 Pod。
    fn local_call_addr(
        &mut self,
        ip: &ak_proto::ipv6::IpAddr,
        port: u16,
        method: &str,
        path: &str,
        body: &str,
        source: &str,
    ) -> Option<Result<(u16, String), String>> {
        let (v4, peer) = match ip {
            ak_proto::ipv6::IpAddr::V4(a) => (*a, self.own4),
            // 经 IPv6 连过去时，对端地址是调用方 Pod 的 IPv6 地址
            ak_proto::ipv6::IpAddr::V6(a) => (ak_proto::ipv6::v4_of_pod6(a)?, self.own6),
        };
        let peer = peer.unwrap_or("").to_string();
        self.local_call_from(v4, port, method, path, body, source, &peer)
    }

    /// `tcp` / `udp` 工具发往 IPv6 地址：路由和 [`TaskHost::http6`] 一样。
    fn tcp6(&mut self, a: [u8; 16], port: u16, data: &str, udp: bool) -> Result<String, String> {
        use ak_proto::ipv6::{fmt_ipv6, is_pod_ip6, is_service_ip6, IpAddr};
        let (scheme, method) = if udp { ("udp", "UDP") } else { ("tcp", "TCP") };
        let addr_text = format!("[{}]:{port}", fmt_ipv6(&a));
        let via_cp = |code: u16, body: String| match code {
            200 => Ok(body),
            403 => Err(format!("connection to {addr_text} denied by NetworkPolicy")),
            _ => Err(format!("{}", body.trim_end())),
        };
        let source = self.source();
        let mut target = IpAddr::V6(a);
        let mut port = port;
        if self.own_loopback(&target) {
            return self
                .loopback_call(port, method, "", data)
                .and_then(|(c, b)| via_cp(c, b));
        }
        if is_service_ip6(&a) {
            let url = format!("{scheme}://[{}]:{port}", fmt_ipv6(&a));
            let (code, body) =
                self.http_via_cp_ip("service", method, &url, data, Some(fmt_ipv6(&a)))?;
            if code != 0 {
                return via_cp(code, body);
            }
            let (h, p) =
                ak_proto::ipv6::split_host_port(body.trim()).ok_or("malformed endpoint")?;
            target = IpAddr::parse(h).ok_or("malformed endpoint")?;
            port = p.and_then(|p| p.parse().ok()).ok_or("malformed endpoint")?;
        }
        self.check_egress_addr_p(&target, port, method)?;
        if let Some(r) = self.local_call_addr(&target, port, method, "", data, &source) {
            let (code, body) = r?;
            return via_cp(code, body);
        }
        let url = format!("{scheme}://{}:{port}", target.host());
        let pod = match target {
            IpAddr::V4(x) => ak_proto::dns::is_pod_ip(x),
            IpAddr::V6(x) => is_pod_ip6(&x),
        };
        let ip_text = target.text();
        if pod && target.is_v6() && !self.on_l2_podnet() {
            let (code, body) = self.http_via_cp_ip("pod", method, &url, data, Some(ip_text))?;
            return via_cp(code, body);
        }
        let payload = if pod {
            format!("{RAW_SOURCE}{source}\n{data}")
        } else {
            data.to_string()
        };
        let v4 = match target {
            IpAddr::V4(x) => Some(x),
            IpAddr::V6(_) => None,
        };
        match self.net_http(method, &url, &payload, v4, &source) {
            Ok((_, body)) => Ok(body),
            Err(e) if pod && e != CANCELLED => {
                let (code, body) = self
                    .http_via_cp_ip("pod", method, &url, data, Some(ip_text))
                    .map_err(|e2| format!("{e}; via the control plane: {e2}"))?;
                via_cp(code, body)
            }
            Err(e) => Err(e),
        }
    }

    /// `ping` 工具：ICMP / ICMPv6 回显，返回往返的毫秒数。Pod 网络上的地址从 Pod 自己的网络命名空间发出；
    /// Service 的 ClusterIP 是虚拟的、不回 ping（和 kube-proxy 一样）；Pod 自己的回环马上回答。
    fn ping(&mut self, host: &str) -> Result<i64, String> {
        use ak_proto::ipv6::IpAddr;
        let addr = self.resolve_addr(host)?;
        // 回环和这个 Pod 自己的地址：自己回答
        let own = [self.own4, self.own6]
            .iter()
            .flatten()
            .any(|o| IpAddr::parse(o) == Some(addr));
        if own || self.own_loopback(&addr) {
            return Ok(0);
        }
        let svc = match addr {
            IpAddr::V4(a) => ak_proto::dns::is_service_ip(a),
            IpAddr::V6(a) => ak_proto::ipv6::is_service_ip6(&a),
        };
        if svc {
            return Err(format!(
                "{}: a Service IP is virtual and does not answer ping",
                addr.text()
            ));
        }
        let v4 = match addr {
            IpAddr::V4(x) => Some(x),
            IpAddr::V6(_) => None,
        };
        let source = self.source();
        let url = format!("icmp://{}", addr.host());
        let (_, rtt) = self.net_http("PING", &url, "", v4, &source)?;
        rtt.trim()
            .parse::<i64>()
            .map_err(|_| format!("ping {}: malformed reply", addr.text()))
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
        let host = host
            .strip_prefix('[')
            .and_then(|h| h.strip_suffix(']'))
            .unwrap_or(host);
        let ip = match self.resolve_addr(host)? {
            ak_proto::ipv6::IpAddr::V4(a) => a,
            ak_proto::ipv6::IpAddr::V6(a) => return self.tcp6(a, port, data, udp),
        };
        if self.own_loopback(&ak_proto::ipv6::IpAddr::V4(ip)) {
            let (code, body) = self.loopback_call(port, method, "", data)?;
            return match code {
                200 => Ok(body),
                _ => Err(format!("{}", body.trim_end())),
            };
        }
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
        self.check_egress_p(ip, port, method)?;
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
        let peer = self.own4.unwrap_or("").to_string();
        self.local_call_from(ip, port, method, path, body, source, &peer)
    }

    /// [`TaskHost::local_call`]，`peer` 是服务方看到的对端地址（调用方 Pod 自己的 IPv4 或 IPv6 地址）。
    #[allow(clippy::too_many_arguments)]
    fn local_call_from(
        &mut self,
        ip: [u8; 4],
        port: u16,
        method: &str,
        path: &str,
        body: &str,
        source: &str,
        peer: &str,
    ) -> Option<Result<(u16, String), String>> {
        // 本节点的地址：节点的 Pod IP，或者本节点某个服务型 Pod 的 IP
        let mine = |a: &str| ak_proto::dns::parse_ipv4(a) == Some(ip);
        if !self.pod_ip.is_some_and(mine) && !self.local.iter().any(|s| mine(&s.ip)) {
            return None;
        }
        let text = format!("{}.{}.{}.{}", ip[0], ip[1], ip[2], ip[3]);
        let node_addr = self.pod_ip.is_some_and(mine) && !self.local.iter().any(|s| mine(&s.ip));
        let found = find_server(self.local, &text, port);
        // 节点自己的地址上没有服务型 Pod 的端口（比如节点端口，nodeport.rs）：并发模式下分发线程在接，
        // 经网络连过去（单线程模式下 agent 不能自己连自己）
        if found.is_none() && node_addr && self.rt.is_some() {
            return None;
        }
        let Some(idx) = found else {
            return Some(Err(format!(
                "connection to {}.{}.{}.{}:{port} refused",
                ip[0], ip[1], ip[2], ip[3]
            )));
        };
        if self.depth >= 4 {
            return Some(Err("too many nested pod-to-pod calls on this node".into()));
        }
        // 同一个节点上就地跑：对端地址就是调用方 Pod 自己的地址（和走网络时一样）
        let (code, out) = self.serve_local(idx, method, path, body, source, peer);
        Some(Ok((code, out)))
    }

    /// 等待里没事做：单线程模式下调 `Platform::idle`；并发模式下推进一下 I/O，放开大锁睡到有新事件
    /// （最多几毫秒，兼当轮询的兜底）。
    fn idle(&mut self) {
        match self.rt {
            None => self.plat.idle(),
            Some(rt) => {
                self.plat.poll_io();
                let seen = self.io.seen;
                rt.unlock();
                rt.wait(seen, rt.poll_ms());
                rt.lock();
            }
        }
    }

    /// `sleep` 工具：睡到点为止，不消耗燃料。期间照样处理发给这个任务的消息（CANCEL 马上生效，
    /// STOP 的话醒来后停在下一个检查点），并发模式下放开大锁真正睡眠。
    fn sleep(&mut self, ms: u64) -> Result<(), String> {
        let deadline = self.plat.millis().saturating_add(ms);
        loop {
            if self.lane_cancelled() {
                self.cancelled = true;
                return Err(CANCELLED.into());
            }
            if let Some(line) = self
                .io
                .read_for(self.link, lanes::lane_key(self.task, self.lanes.lane))
            {
                if let Some(m) = Msg::parse(&line) {
                    if m.verb == "CANCEL" && m.get_u64("task") == Some(self.task) && self.depth == 0
                    {
                        self.cancelled = true;
                        return Err(CANCELLED.into());
                    }
                }
                self.serve_while_waiting(Some(line));
                continue;
            }
            self.serve_while_waiting(None);
            let now = self.plat.millis();
            if now >= deadline {
                return Ok(());
            }
            self.heartbeat();
            match self.rt {
                None => self.plat.idle(),
                Some(rt) => {
                    self.plat.poll_io();
                    let seen = self.io.seen;
                    rt.unlock();
                    rt.wait(seen, (deadline - now).min(concurrent::SLEEP_SLICE_MS));
                    rt.lock();
                }
            }
        }
    }

    /// 被挂起（STOP）：程序停在这里不往下执行，照常心跳、处理别的消息，直到 CONT 或 CANCEL。
    /// 在 tick 和每次调工具之前看一次（嵌套运行的不看）。
    fn pause(&mut self) {
        if self.depth > 0 {
            return;
        }
        while self.stopped && !self.cancelled {
            if let Some(line) = self
                .io
                .read_for(self.link, lanes::lane_key(self.task, self.lanes.lane))
            {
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
            self.idle();
        }
    }

    /// 在等待中（等控制面回答、等对方节点回应）照样处理本节点服务型 Pod 的请求：
    /// 从 Pod 网络进来的连接、控制面转来的 INVOKE。别的消息留给主循环。
    fn serve_while_waiting(&mut self, line: Option<String>) {
        if let Some(line) = line {
            let mut handled = false;
            if let Some(m) = Msg::parse(&line) {
                if m.verb == "INVOKE" && self.image && m.get_u64("task") == Some(self.task) {
                    // 发给这个镜像容器的请求：运行时下一次 tick 取走，转到容器自己监听的端口
                    if let Some(call) = m.get_u64("call") {
                        self.invokes.push_back(ak_vm::Invoke {
                            call,
                            port: m.get_u64("port").unwrap_or(0) as u16,
                            method: m.get("method").unwrap_or("GET").into(),
                            path: m.get_text("path").unwrap_or_else(|| "/".into()),
                            body: m.get_text("body").unwrap_or_default(),
                        });
                    }
                    handled = true;
                } else if m.verb == "KILLCTR" && m.get_u64("task") == Some(self.task) {
                    // 多容器 Pod 的一个容器的探针失败了：运行时下一次编排时取走（kernel/src/linuxpod.rs）
                    self.ctr_kills.push_back((
                        m.get("name").unwrap_or("").to_string(),
                        m.get_text("why").unwrap_or_default(),
                        m.get_u64("grace").unwrap_or(1),
                    ));
                    handled = true;
                } else if m.verb == "STREAM" && m.get_u64("task") == Some(self.task) {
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
                    // （并发模式下分发线程已经发过报告了所有任务的 HELLO）
                    if !self.io.routed {
                        self.link.write_str(self.hello);
                    }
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
                                m.get("peer").unwrap_or(""),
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
        if self.depth < 4 && self.accept {
            if let Some(mut req) = self.plat.accept() {
                raw_source(&mut req);
                let (code, out) = match find_server(self.local, &req.ip, req.port) {
                    Some(idx) => self.serve_local(
                        idx,
                        &req.method,
                        &req.path,
                        &req.body,
                        &req.source,
                        &req.peer,
                    ),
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
        // 连接从这个 Pod 自己的网络命名空间发出（源地址是 Pod 的地址）；建好连接就切回节点的
        self.plat.netns_use(self.own4);
        if !self.plat.http_async() {
            let r = self.plat.http(method, url, body, ip, source);
            self.plat.netns_use(None);
            return r;
        }
        let h = self.plat.http_begin(method, url, body, ip, source);
        self.plat.netns_use(None);
        let h = h?;
        loop {
            if let Some(r) = self.plat.http_poll(h) {
                return r;
            }
            self.heartbeat();
            let line = self.io.read_for(self.link, self.task);
            if line.is_none() && self.rt.is_some() {
                self.idle();
            }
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
        peer: &str,
    ) -> (u16, String) {
        if self.local[idx].proto == Proto::Line && method == "TCP" {
            let mut code = 200;
            let mut out = String::new();
            for line in split_lines(body) {
                let (c, o) = self.serve_local(idx, "LINE", "", &line, source, peer);
                out.push_str(&o);
                if c != 200 {
                    code = c;
                    break;
                }
            }
            return (code, out);
        }
        let srv = &self.local[idx];
        let mut verified = source.to_string();
        if let Some(allow) = &srv.allow {
            match policy_source(allow, source, peer) {
                Some(v) => verified = v,
                None => {
                    let who = if peer.is_empty() {
                        source.to_string()
                    } else {
                        format!("{source} ({peer})")
                    };
                    self.link.write_str(
                        &Line::new("SERVED")
                            .num("task", srv.id)
                            .kv("status", "denied")
                            .text("source", &who)
                            .finish(),
                    );
                    return (403, "denied by NetworkPolicy\n".into());
                }
            }
        }
        let caps: Vec<&str> = srv.caps.iter().map(String::as_str).collect();
        let mut env = srv.env.clone();
        env.insert("REQUEST".into(), body.into());
        env.insert("REQUEST_METHOD".into(), method.into());
        env.insert("REQUEST_PATH".into(), path.into());
        env.insert("REQUEST_SOURCE".into(), verified);
        env.insert("REQUEST_PEER".into(), peer.into());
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
                    cluster_dns: self.cluster_dns,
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
                    grace_ms: None,
                    stopped: false,
                    stream: false,
                    sent: 0,
                    opts: TaskOpts::default(),
                    caps: &srv.caps,
                    src: &srv.src,
                    rt: self.rt,
                    accept: self.accept,
                    uid: 0,
                    gid: 0,
                    own4: Some(srv.ip.as_str()).filter(|x| !x.is_empty()),
                    own6: Some(srv.ip6.as_str()).filter(|x| !x.is_empty()),
                    image: false,
                    invokes: VecDeque::new(),
                    ctr_kills: VecDeque::new(),
                    lanes: Default::default(),
                };
                ak_vm::run(&p, Vec::new(), &lim, &mut host)
            }
        };
        if self.io.routed {
            self.io.mail.remove(&srv.id);
        }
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
        // file64!：先把 base64 解码成字节
        let decoded;
        let data: &[u8] = if t == Tool::FilePut64 {
            match ak_proto::b64::decode(data) {
                Some(b) => {
                    decoded = b;
                    &decoded
                }
                None => return Some(Err("file64!: content is not base64".into())),
            }
        } else {
            data.as_bytes()
        };
        Some(match t {
            Tool::FileGet => match self.plat.disk_read(&full) {
                Ok(Some(b)) => Ok(Some(Value::Str(String::from_utf8_lossy(&b).into_owned()))),
                Ok(None) => Err(format!("{path}: no such file")),
                Err(e) => Err(e),
            },
            Tool::FileGet64 => match self.plat.disk_read(&full) {
                Ok(Some(b)) => Ok(Some(Value::Str(ak_proto::b64::encode(&b)))),
                Ok(None) => Err(format!("{path}: no such file")),
                Err(e) => Err(e),
            },
            Tool::FilePut | Tool::FilePut64 => {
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
                self.plat.disk_write(&full, data).map(|_| None)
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
        self.check_egress_p(ip, port, "TCP")
    }

    fn check_egress_p(&self, ip: [u8; 4], port: u16, proto: &str) -> Result<(), String> {
        match self.egress {
            Some(list) if !ak_proto::policy::allows_p(list, ip, port, proto) => Err(format!(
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
        let ip = ip.map(|a| format!("{}.{}.{}.{}", a[0], a[1], a[2], a[3]));
        self.http_via_cp_ip(mode, method, url, body, ip)
    }

    /// 同上，地址是文本（IPv6 的 ClusterIP、Pod 地址）。
    fn http_via_cp_ip(
        &mut self,
        mode: &str,
        method: &str,
        url: &str,
        body: &str,
        ip: Option<String>,
    ) -> Result<(u16, String), String> {
        let mut line = Line::new("HTTP")
            .num("task", self.task)
            .kv("mode", mode)
            .kv("method", method)
            .text("url", url)
            .text("body", body);
        if let Some(a) = ip {
            line = line.kv("ip", &a);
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
        // 并发模式下心跳由分发线程发
        if self.rt.is_some() {
            return;
        }
        let now = self.plat.uptime_secs();
        if now >= *self.last_hb + HB_EVERY {
            *self.last_hb = now;
            let free = self.plat.free_mem_mb();
            let pressure = self.plat.mem_pressure();
            let pm = podmem::podmem_field(&self.io.pods);
            self.link.write_str(&heartbeat_line(
                self.node,
                1,
                free,
                self.done,
                self.nhooks,
                pressure,
                &pm,
            ));
        }
    }

    /// 把问题发给控制面，阻塞等待对应的 ANSWER；期间收到的其他消息先积压。
    fn ask(&mut self, prompt: &str) -> Result<String, String> {
        let req = self
            .model_seq(Line::new("ASK").num("task", self.task))
            .text("prompt", prompt)
            .finish();
        self.wait_answer_for(req, MODEL_TIMEOUT_SECS)
    }

    /// ASK / CHAT / AGENT 带上这次调用的编号（`seq=`）：akd 重启或换了主副本以后节点重发请求时，
    /// 控制面按 (任务, 编号, 内容) 认出是同一个请求，接着做或者直接回已经有的答案。
    /// 模型调用的工具里面（Pod 导出的词又调了 ask）和嵌套运行里不带：那里的编号会重复。
    fn model_seq(&self, l: Line) -> Line {
        if self.depth == 0 && !self.opts.in_model_tool {
            l.num("seq", self.opts.seq)
        } else {
            l
        }
    }

    /// 控制面的模型循环要调一个工具（`TOOLCALL`）：按任务的权限检查、经 tool.call Hook，在本节点执行。
    /// `name` 是 AgentScript 的工具词（`kv@`、`http`…）、`word:名字`（Pod 导出的词）或
    /// `mcp:服务器/工具`（只做授权，真正的 MCP 请求由控制面发）。
    fn model_tool(&mut self, m: &Msg) -> Result<String, String> {
        // 模型驱动的调用发生在一次 `agent` 调用里面：检查点和幂等键只管程序自己的调用
        //（恢复时整个 `agent` 调用用缓存的结果，里面的调用不会再来），所以这里先关掉检查点，
        // 调用编号也不往前走，免得和程序后面的调用撞号
        let (ckpt, seq, inner) = (self.opts.ckpt, self.opts.seq, self.opts.in_model_tool);
        self.opts.ckpt = false;
        self.opts.in_model_tool = true;
        let r = self.model_tool_inner(m);
        self.opts.ckpt = ckpt;
        self.opts.seq = seq;
        self.opts.in_model_tool = inner;
        r
    }

    fn model_tool_inner(&mut self, m: &Msg) -> Result<String, String> {
        let name = m.get_text("name").unwrap_or_default();
        let n = m.get_u64("n").unwrap_or(0).min(8) as usize;
        // 带类型的参数（`j{i}=1`）是 JSON：解析成整数、布尔、列表、映射这些 AgentScript 的值
        let mut args: Vec<Value> = Vec::new();
        for i in 0..n {
            let a = m.get_text(&format!("a{i}")).unwrap_or_default();
            if m.get(&format!("j{i}")) == Some("1") {
                args.push(ak_vm::json::parse(&a).map_err(|e| format!("argument {i}: {e}"))?);
            } else {
                args.push(Value::Str(a));
            }
        }
        let granted = |cap: &str| self.caps.iter().any(|c| c == cap);
        if let Some(rest) = name.strip_prefix("mcp:") {
            if !granted("http") {
                return Err("capability denied: MCP tools need cap 'http'".into());
            }
            let ctx = vec![
                Value::Int(self.task as i64),
                Value::Str("mcp".into()),
                Value::Str(rest.into()),
            ];
            // MCP 请求由控制面发；Hook 看到的是工具名 `mcp` 和 `服务器/工具`
            let extra = [
                ("tool", Value::str("mcp")),
                ("args", Value::list(alloc::vec![Value::str(rest)])),
                ("seq", Value::Int(self.opts.seq as i64)),
            ];
            match self.fire(HookPoint::ToolCall, ctx, &extra) {
                Decision::Deny(hid) => return Err(format!("denied by hook #{hid}")),
                Decision::Approval(hid, why) => {
                    let args = [Value::str("MCP"), Value::str(rest)];
                    self.approval(Tool::Http, &args, &format!("hook:{hid}"), &why)?
                }
                Decision::Allow => {}
            }
            return Ok("approved".into());
        }
        if let Some(op) = name.strip_prefix("model:") {
            // 模型调的 ask_model / chat_send / sub_agent：控制面去问模型，这里只按 Pod 的权限和
            // model.before / model.after Hook 授权（和程序自己调 ask 时一样）
            if !granted("ask") {
                return Err("capability denied: model tools need cap 'ask'".into());
            }
            let get = |i: usize| args.get(i).map(|a| a.to_string()).unwrap_or_default();
            let prompt = get(0);
            return match op {
                "before" => {
                    match self.fire(
                        HookPoint::ModelBefore,
                        alloc::vec![Value::Int(self.task as i64), Value::str(&prompt)],
                        &[("prompt", Value::str(&prompt))],
                    ) {
                        Decision::Deny(h) => Err(format!("denied by hook #{h} at model.before")),
                        Decision::Approval(h, why) => {
                            let a = [Value::str(&prompt)];
                            self.approval(Tool::Ask, &a, &format!("hook:{h}"), &why)?;
                            Ok("approved".into())
                        }
                        Decision::Allow => Ok("approved".into()),
                    }
                }
                "after" => {
                    let answer = get(1);
                    let ctx = alloc::vec![
                        Value::Int(self.task as i64),
                        Value::str(&prompt),
                        Value::str(&answer),
                    ];
                    match self.fire(
                        HookPoint::ModelAfter,
                        ctx,
                        &[
                            ("prompt", Value::str(&prompt)),
                            ("answer", Value::str(&answer)),
                        ],
                    ) {
                        Decision::Allow => Ok("approved".into()),
                        Decision::Deny(h) | Decision::Approval(h, _) => {
                            Err(format!("answer withheld by hook #{h} at model.after"))
                        }
                    }
                }
                _ => Err(format!("unknown model operation {op}")),
            };
        }
        if let Some(word) = name.strip_prefix("word:") {
            // Pod 程序里定义的词：只取定义（不跑顶层代码），参数按顺序压栈，输出加栈顶作为结果
            if !word.chars().all(|c| !c.is_whitespace()) || word.is_empty() {
                return Err("bad word name".into());
            }
            let caps: Vec<&str> = self.caps.iter().map(String::as_str).collect();
            let src = format!("{}\n{word}\n", definitions_only(self.src));
            let p = ak_vm::compile(&src, &caps).map_err(|e| format!("compile: {e}"))?;
            let lim = Limits {
                fuel: WORD_FUEL,
                ..Limits::default()
            };
            let exec = ak_vm::run(&p, args, &lim, self);
            exec.result?;
            let mut out = exec.out;
            if let Some(top) = exec.stack.last() {
                if !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                }
                out.push_str(&top.to_string());
            }
            return Ok(out);
        }
        let t = Tool::from_word(&name).ok_or_else(|| format!("unknown tool '{name}'"))?;
        // ask / chat / agent 由控制面做（`model:`，上面）；终端只能读一行（`stdin@`，人在终端前敲回车）和
        // 看大小，不能改模式（原始模式下 Ctrl-C 不再停程序）、不能读单个按键
        if matches!(
            t,
            Tool::Ask
                | Tool::Chat
                | Tool::ChatSystem
                | Tool::ChatReset
                | Tool::Agent
                | Tool::Key
                | Tool::TtySet
        ) {
            return Err(format!("tool '{name}' cannot be called by the model"));
        }
        if let Some(cap) = t.cap() {
            if !granted(cap) {
                return Err(format!("capability denied: '{name}' needs cap '{cap}'"));
            }
        }
        // 和程序自己调用一样走 TaskHost::call（tool.call Hook、NetworkPolicy、卷的挂载表）
        let r = self.call(t, args)?;
        Ok(r.map(|v| v.to_string()).unwrap_or_else(|| "ok".into()))
    }

    /// 发出请求（ASK / CALL），阻塞等待同一任务的 ANSWER；ANSWER 带 error 字段表示失败。
    fn wait_answer(&mut self, request: String) -> Result<String, String> {
        self.wait_answer_for(request, ASK_TIMEOUT_SECS)
    }

    fn wait_answer_for(&mut self, request: String, timeout: u64) -> Result<String, String> {
        // 线（lanes.rs）发的请求带 `lane=`，回答进它自己的信箱
        let request = self.lane_tag(request);
        let r = self.wait_answer_inner(request, timeout);
        // 等的是 `agent` 时模型的工具调用可能起了线：返回之前等它们都结束（出错返回时叫它们停下）
        if self.lanes.set.is_some() {
            self.join_lanes(r.is_err());
            self.lanes.set = None;
        }
        r
    }

    fn wait_answer_inner(&mut self, request: String, timeout: u64) -> Result<String, String> {
        self.link.write_str(&request);
        let mut deadline = self.plat.uptime_secs() + timeout;
        loop {
            if self.lane_cancelled() {
                self.cancelled = true;
                return Err(CANCELLED.into());
            }
            // 嵌套运行（等回答时就地处理了本节点服务型 Pod 的请求，那个程序又等它自己的回答）时，
            // 给这个任务的 ANSWER / CANCEL（还有模型那边的 KEEPALIVE / TOOLCALL）可能已经被放进积压里了：
            // 先从积压里找（并发模式下每个任务有自己的信箱，积压里不会有）。正在执行模型的一次工具调用时，
            // 下一个 TOOLCALL 先放在这个任务自己的 `deferred` 里，留给外层的 `agent`
            let in_tool = self.opts.in_model_tool;
            let mine = if self.io.routed {
                None
            } else {
                self.io.backlog.iter().position(|l| {
                    Msg::parse(l).is_some_and(|m| {
                        matches!(m.verb, "ANSWER" | "CANCEL" | "KEEPALIVE" | "TOOLCALL")
                            && m.get_u64("task") == Some(self.task)
                    })
                })
            };
            let line = match mine {
                Some(i) => self.io.backlog.remove(i),
                None if !in_tool && !self.opts.deferred.is_empty() => {
                    self.opts.deferred.pop_front()
                }
                None => self
                    .io
                    .read_for(self.link, lanes::lane_key(self.task, self.lanes.lane)),
            };
            if let Some(line) = line {
                if let Some(m) = Msg::parse(&line) {
                    // 控制面还在等模型（KEEPALIVE）或者模型要调工具（TOOLCALL）：等待时间往后延
                    if m.verb == "KEEPALIVE" && m.get_u64("task") == Some(self.task) {
                        deadline = deadline.max(self.plat.uptime_secs() + KEEPALIVE_GRACE_SECS);
                        continue;
                    }
                    if m.verb == "TOOLCALL" && m.get_u64("task") == Some(self.task) {
                        if in_tool {
                            self.opts.deferred.push_back(line);
                            continue;
                        }
                        // 并发模式下每个工具调用起一条线（lanes.rs），控制面一次发来的几个并发执行
                        if self.tool_lane(&line) {
                            deadline = deadline.max(self.plat.uptime_secs() + KEEPALIVE_GRACE_SECS);
                            continue;
                        }
                        let call = m.get_u64("call").unwrap_or(0);
                        let r = self.model_tool(&m);
                        let l = Line::new("TOOLRESULT")
                            .num("task", self.task)
                            .num("call", call);
                        self.link.write_str(&match r {
                            Ok(t) => l.kv("status", "ok").text("text", &t).finish(),
                            Err(e) => l.kv("status", "err").text("text", &e).finish(),
                        });
                        deadline = deadline.max(self.plat.uptime_secs() + KEEPALIVE_GRACE_SECS);
                        continue;
                    }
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
                        if !self.io.routed {
                            self.link.write_str(self.hello);
                        }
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
            self.idle();
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;

    /// RUN 的 `img=` 里控制面附上的 Pod 级内存信息：requests.memory 和 QoS 类（节点的交换区份额、oom_score_adj）
    #[test]
    fn image_run_memory_request_and_qos() {
        let r = ImageRun::parse("ref r/x\nmemreq 67108864\nqos Burstable");
        assert_eq!(r.mem_req, 64 << 20);
        assert_eq!(r.qos, "Burstable");
        // 老的控制面不发：0 和空串（节点按“不换出、不偏向谁”处理）
        let r = ImageRun::parse("ref r/x");
        assert_eq!((r.mem_req, r.qos.as_str()), (0, ""));
        assert_eq!(ImageRun::parse("memreq junk").mem_req, 0);
    }

    /// NetworkPolicy 的来源判断：对端是 Pod 地址时按地址（不信发起方写的名字），`net:` 项是 ipBlock，
    /// 对端不知道或是节点地址时按名字。
    #[test]
    fn policy_source_by_peer_address() {
        let allow: Vec<String> = [
            "default/api@10.244.1.5@fd00:10:244:1::5",
            "net:192.0.2.0/24!192.0.2.9/32",
            "net:[fd00:10:244:3::/64]",
        ]
        .iter()
        .map(|x| x.to_string())
        .collect();
        // 按地址认出 api，名字以地址为准（发起方声称自己是谁不算数）
        assert_eq!(
            policy_source(&allow, "default/whoever", "10.244.1.5").as_deref(),
            Some("default/api")
        );
        assert_eq!(
            policy_source(&allow, "", "fd00:10:244:1::5").as_deref(),
            Some("default/api")
        );
        // 冒名：名字对、地址不对
        assert!(policy_source(&allow, "default/api", "10.244.1.6").is_none());
        // IPv6 的 ipBlock：另一个节点的 /64 里的 Pod
        assert!(policy_source(&allow, "default/x", "fd00:10:244:3::7").is_some());
        assert!(policy_source(&allow, "default/x", "fd00:10:244:4::7").is_none());
        // IPv4 的 ipBlock 和例外：集群外的客户端（LoadBalancer 的 Local 保留了它的地址）
        assert!(policy_source(&allow, "", "192.0.2.1").is_some());
        assert!(policy_source(&allow, "", "192.0.2.9").is_none());
        // 对端不知道（经控制面转来）或者是节点地址：按名字
        assert!(policy_source(&allow, "default/api", "").is_some());
        assert!(policy_source(&allow, "default/api", "10.244.1.1").is_some());
        assert!(policy_source(&allow, "default/other", "").is_none());
        assert!(is_pod_peer("10.244.1.5") && !is_pod_peer("10.244.1.1"));
        assert!(is_pod_peer("fd00:10:244:1::5") && !is_pod_peer("fd00:10:244:1::1"));
        assert!(!is_pod_peer("127.0.0.1") && !is_pod_peer(""));
    }
    use std::collections::VecDeque as Q;

    /// 节点链路的另一头：记下发出的消息，顺便扮演控制面回答 KV / BEGIN / APPROVE
    #[derive(Default)]
    struct Pipe {
        rx: Q<u8>,
        tx: String,
        /// 控制面那边的任务记忆
        store: BTreeMap<String, String>,
        /// APPROVE 的回答：None 不回答（任务一直等），Some(true) 批准，Some(false) 拒绝
        approve: Option<bool>,
        /// BEGIN 的回答：做过了的调用编号 → "ok\n结果"
        done: BTreeMap<u64, String>,
        /// 扮演控制面的 Agent 循环：收到这个编号的 TOOLRESULT 以后回答 `agent`
        agent_answer: Option<(u64, String)>,
        /// 分块缓存的大结果：`BEGIN … part=i` 回第 i 块
        parts: Vec<String>,
    }
    impl Link for Pipe {
        fn read_byte(&mut self) -> Option<u8> {
            self.rx.pop_front()
        }
        fn write_str(&mut self, s: &str) {
            self.tx.push_str(s);
            for l in s.lines() {
                let Some(m) = Msg::parse(l) else { continue };
                let task = m.get_u64("task").unwrap_or(0);
                let ans = Line::new("ANSWER").num("task", task);
                let reply = match m.verb {
                    "KV" => {
                        let key = m.get_text("key").unwrap_or_default();
                        let text = match m.get("op") {
                            Some("set") => {
                                self.store
                                    .insert(key, m.get_text("val").unwrap_or_default());
                                String::new()
                            }
                            Some("get") => self.store.get(&key).cloned().unwrap_or_default(),
                            Some("del") => {
                                self.store.remove(&key);
                                String::new()
                            }
                            Some("list") => ak_vm::json::stringify(&Value::list(
                                self.store
                                    .keys()
                                    .filter(|k| k.starts_with(&key))
                                    .map(|k| Value::str(k))
                                    .collect(),
                            )),
                            _ => "[]".into(),
                        };
                        Some(ans.text("text", &text))
                    }
                    "BEGIN" if m.get_u64("part").is_some() => {
                        let i = m.get_u64("part").unwrap() as usize;
                        Some(ans.text("text", &self.parts[i]))
                    }
                    "BEGIN" => {
                        let seq = m.get_u64("seq").unwrap_or(0);
                        Some(ans.text(
                            "text",
                            self.done.get(&seq).map(String::as_str).unwrap_or("new"),
                        ))
                    }
                    "TOOLRESULT"
                        if self
                            .agent_answer
                            .as_ref()
                            .is_some_and(|(n, _)| m.get_u64("call") == Some(*n)) =>
                    {
                        let text = self.agent_answer.take().unwrap().1;
                        Some(ans.text("text", &text))
                    }
                    // 工具配额：一次批 4 次（预支）
                    "QUOTA" if m.get("op") != Some("return") => Some(ans.text("text", "ok 4 123")),
                    "APPROVE" => match self.approve {
                        Some(true) => Some(ans.text("text", "approved")),
                        Some(false) => Some(ans.text("error", "denied by alice")),
                        None => None,
                    },
                    _ => None,
                };
                if let Some(r) = reply {
                    self.rx.extend(r.finish().bytes());
                }
            }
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
    fn model_driven_tool_calls_run_on_the_node() {
        let (mut a, mut p, mut c) = (agent(), Pipe::default(), Clock(0));
        a.poll(&mut p, &mut c);
        p.take();
        p.feed("WELCOME node=n1\n");
        let prog = ": dbl ( n -- 2n ) num 2 * ;\n: kind dup type swap len cat ;\n\"goal\" agent . \"k\" kv@ .";
        p.feed(
            &Line::new("RUN")
                .num("task", 9)
                .kv("caps", "ask,kv")
                .text("prog", prog)
                .finish(),
        );
        // 控制面在 Agent 循环里发来的工具调用：内置工具、导出的词、没授权的工具、模型不能调的工具、MCP 授权
        let call = |n: u64, name: &str, args: &[&str]| {
            let mut l = Line::new("TOOLCALL")
                .num("task", 9)
                .num("call", n)
                .text("name", name)
                .num("n", args.len() as u64);
            for (i, a) in args.iter().enumerate() {
                l = l.text(&format!("a{i}"), a);
            }
            l.finish()
        };
        p.feed(&call(1, "kv!", &["k", "v1"]));
        p.feed(&call(2, "word:dbl", &["21"]));
        p.feed(&call(3, "http", &["GET", "http://x/", ""]));
        p.feed(&call(4, "key@", &[]));
        p.feed(&call(5, "mcp:calc/add", &[]));
        // 带类型的参数（j0=1）按 JSON 解析成 AgentScript 的值；model:before 由 Hook 授权
        p.feed(
            &Line::new("TOOLCALL")
                .num("task", 9)
                .num("call", 6)
                .text("name", "word:kind")
                .num("n", 1)
                .text("a0", "[1,2,3]")
                .kv("j0", "1")
                .finish(),
        );
        p.feed(&call(7, "model:before", &["hi"]));
        p.feed("KEEPALIVE task=9\n");
        // 控制面在最后一个工具结果回来以后才回答 `agent`（kv! 要等控制面回答，那时后面的 TOOLCALL 已经到了）
        p.agent_answer = Some((7, "fin".into()));
        a.poll(&mut p, &mut c);
        let out = p.take();
        let res: Vec<(u64, String, String)> = out
            .lines()
            .filter_map(Msg::parse)
            .filter(|m| m.verb == "TOOLRESULT")
            .map(|m| {
                (
                    m.get_u64("call").unwrap(),
                    m.get("status").unwrap().to_string(),
                    m.get_text("text").unwrap(),
                )
            })
            .collect();
        assert_eq!(res[0], (1, "ok".into(), "ok".into()));
        assert_eq!(res[1], (2, "ok".into(), "42".into()));
        assert_eq!(res[2].1, "err");
        assert!(res[2].2.contains("needs cap 'http'"), "{}", res[2].2);
        assert!(res[3].2.contains("cannot be called by the model"));
        assert!(res[4].2.contains("MCP tools need cap 'http'"));
        assert_eq!(res[5], (6, "ok".into(), "list3".into()));
        assert_eq!(res[6], (7, "ok".into(), "approved".into()));
        assert!(out.contains("AGENT task=9"));
        assert_eq!(result_of(&out, 9), ("ok".into(), "fin v1 ".into()));
    }

    #[test]
    fn definitions_only_keeps_words() {
        let src =
            "\\ comment : not-a-def\n: a 1 ; \"x ; y\" . ( : b ; ) : c ( n -- n ) dup * ;\n c .";
        assert_eq!(definitions_only(src), ": a 1 ;\n: c ( n -- n ) dup * ;\n");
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
                .text("prog", "0 500000 0 do 1 + loop .")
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

    /// Pod 的 CPU → L2 guest 的 vCPU 数，经 Isolator::want_vcpus 交给运行时
    #[test]
    fn pod_vcpus_from_cpu_resources() {
        // limits.cpu 优先，没有时 requests.cpu，向上取整到整核，最多 4 个，都没写是 0（用节点的默认）
        assert_eq!(pod_vcpus(0, 0), 0);
        assert_eq!(pod_vcpus(0, 2000), 2);
        assert_eq!(pod_vcpus(0, 1000), 1);
        assert_eq!(pod_vcpus(500, 0), 1);
        assert_eq!(pod_vcpus(3000, 1500), 2);
        assert_eq!(pod_vcpus(0, 16000), 4);
        assert_eq!(pod_vcpus(100, 0), 1);
        struct Rec(usize);
        impl Isolator for Rec {
            fn kind(&self) -> &'static str {
                "rec"
            }
            fn run(
                &mut self,
                _src: &str,
                _caps: &[&str],
                _lim: &Limits,
                _host: &mut dyn ak_vm::Host,
            ) -> Result<ak_vm::Exec, String> {
                Err("not here".into())
            }
            fn want_vcpus(&mut self, n: usize) {
                self.0 = n;
            }
        }
        let mut r = Rec(0);
        r.want_vcpus(pod_vcpus(0, 2000));
        assert_eq!(r.0, 2);
    }

    /// 默认的 split_for 就是 split，默认不是“全部容量都经句柄发出去”的运行时（任务拿走运行时本身）
    #[test]
    fn isolator_split_for_defaults_to_split() {
        let mut f = FakeL2(0);
        assert!(f.split_for("default").is_none());
        assert!(!f.shared());
        // 能分句柄的运行时：split_for 按组给句柄（同组的才共用一个实例）
        struct Grouped(Option<String>);
        impl Isolator for Grouped {
            fn kind(&self) -> &'static str {
                "l2"
            }
            fn run(
                &mut self,
                _src: &str,
                _caps: &[&str],
                _lim: &Limits,
                _host: &mut dyn ak_vm::Host,
            ) -> Result<ak_vm::Exec, String> {
                Err("not here".into())
            }
            fn split_for(&mut self, group: &str) -> Option<alloc::boxed::Box<dyn Isolator>> {
                match &self.0 {
                    Some(g) if g != group => None,
                    _ => {
                        self.0 = Some(group.into());
                        Some(alloc::boxed::Box::new(Grouped(Some(group.into()))))
                    }
                }
            }
            fn shared(&self) -> bool {
                true
            }
        }
        let mut g = Grouped(None);
        assert!(g.split_for("a").is_some());
        assert!(g.split_for("a").is_some());
        assert!(g.split_for("b").is_none());
        assert!(g.shared());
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
        // 任务的记忆在控制面（节点上的 kv 只给 Hook 用）
        assert_eq!(p.store.get("k").map(String::as_str), Some("7"));
        assert!(a.kv.is_empty());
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
            hello.contains("caps=kv,ask,notify,call,api,bus,delegate ")
                || hello.contains("caps=kv,ask,notify,call,api,bus,delegate\n"),
            "{hello}"
        );
        a.info.ip = Some("10.0.2.15".into());
        assert!(
            a.hello().contains("caps=kv,ask,notify,call,api,http")
                && a.hello().contains("ip=10.0.2.15")
        );
        // 控制面开着集群 DNS（dns=）：Platform::resolve 向它查名字（这里的假实现答集群里的 web）
        p.feed("WELCOME node=n1 dns=5353\n");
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
    fn names_go_through_the_control_plane_without_cluster_dns() {
        // 有上联网卡、但控制面没开集群 DNS（WELCOME 没有 dns=）：上联网卡上的名字服务器不认识集群里的名字，
        // 改经控制面解析（RESOLVE），不调 Platform::resolve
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
                _m: &str,
                _url: &str,
                _b: &str,
                _ip: Option<[u8; 4]>,
                _source: &str,
            ) -> Result<(u16, String), String> {
                Ok((200, "direct".into()))
            }
            fn resolve(&mut self, _name: &str) -> Result<[u8; 4], String> {
                panic!("the platform's resolver must not be asked")
            }
        }
        let mut a = agent();
        a.info.ip = Some("10.0.2.15".into());
        let (mut p, mut w) = (Pipe::default(), Web);
        p.feed("WELCOME node=n1\n");
        a.poll(&mut p, &mut w);
        p.take();
        p.feed(
            &Line::new("RUN")
                .num("task", 1)
                .kv("caps", "http")
                .text("prog", "\"get\" \"http://web/hi\" \"\" http emit")
                .finish(),
        );
        p.feed(
            &Line::new("ANSWER")
                .num("task", 1)
                .text("text", "10.0.2.2")
                .finish(),
        );
        a.poll(&mut p, &mut w);
        let out = p.take();
        assert!(out.contains("RESOLVE task=1 "), "{out}");
        assert_eq!(result_of(&out, 1), ("ok".into(), "direct".into()));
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
            peer: String::new(),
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
            peer: String::new(),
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
    fn lines_of<'a>(tx: &'a str, verb: &str) -> Vec<Msg<'a>> {
        tx.lines()
            .filter_map(Msg::parse)
            .filter(|m| m.verb == verb)
            .collect()
    }

    fn pod_run(id: u64, ns: &str, caps: &str, prog: &str) -> Line {
        Line::new("RUN")
            .num("task", id)
            .kv("caps", caps)
            .text("env", &format!("POD_NAMESPACE={ns}\nPOD_NAME=p{id}"))
            .text("prog", prog)
    }

    #[test]
    fn namespaced_hooks_see_full_arguments() {
        let (mut a, mut p, mut c) = (agent(), Pipe::default(), Clock(0));
        a.registered = true;
        // team-a 的策略：POST 一律拒绝；看的是第一个参数之外的完整参数（event 的 args）
        a.add_hook_scoped(
            1,
            "tool.call",
            "policy",
            "alice",
            Some("team-a"),
            &[],
            r#"event "args" get 1 get "http://evil" starts? not"#,
        )
        .unwrap();
        let prog = r#"try "GET" "http://evil/x" "" http emit catch error-msg emit end"#;
        p.feed(&pod_run(1, "team-a", "http", prog).finish());
        p.feed(&pod_run(2, "team-b", "http", prog).finish());
        a.poll(&mut p, &mut c);
        let tx = p.take();
        assert!(result_of(&tx, 1).1.contains("denied by hook #1"), "{tx}");
        // 别的命名空间的任务这个 Hook 看不见（http 因为没有网络失败，不是被拒绝）
        let other = result_of(&tx, 2).1;
        assert!(!other.contains("denied by hook"), "{other}");
        let audit = lines_of(&tx, "AUDIT");
        assert_eq!(audit.len(), 1);
        assert_eq!(audit[0].get("kind"), Some("hook.deny"));
        assert_eq!(audit[0].get_text("user").as_deref(), Some("alice"));
        assert_eq!(audit[0].get_u64("task"), Some(1));
    }

    #[test]
    fn approval_flow_and_budgets() {
        let (mut a, mut p, mut c) = (agent(), Pipe::default(), Clock(0));
        a.registered = true;
        a.add_hook(
            2,
            "tool.call",
            "guard",
            &[],
            r#"drop swap drop "notify" = if "approval: notifications need a human" else 1 then"#,
        )
        .unwrap();
        p.approve = Some(true);
        p.feed(&pod_run(1, "default", "notify", r#""hi" notify "sent" emit"#).finish());
        a.poll(&mut p, &mut c);
        let tx = p.take();
        assert_eq!(result_of(&tx, 1), ("ok".into(), "sent".into()));
        let req = lines_of(&tx, "APPROVE");
        assert_eq!(req.len(), 1);
        assert_eq!(req[0].get_text("by").as_deref(), Some("hook:2"));
        assert_eq!(
            req[0].get_text("reason").as_deref(),
            Some("notifications need a human")
        );
        assert_eq!(req[0].get_text("args").as_deref(), Some("[\"hi\"]"));
        // 拒绝：工具调用失败，程序能接住
        p.approve = Some(false);
        p.feed(
            &pod_run(
                2,
                "default",
                "notify",
                r#"try "hi" notify catch error-msg emit end"#,
            )
            .finish(),
        );
        a.poll(&mut p, &mut c);
        assert_eq!(result_of(&p.take(), 2).1, "not approved: denied by alice");
        // spec.agent.approval 列出的工具（策略，不需要 Hook）
        a.hooks.clear();
        p.feed(
            &pod_run(3, "default", "kv", r#""k" "v" kv! "ok" emit"#)
                .text("approve", "kv!")
                .finish(),
        );
        a.poll(&mut p, &mut c);
        let tx = p.take();
        assert!(result_of(&tx, 3)
            .1
            .contains("kv!: not approved: denied by alice"));
        assert_eq!(
            lines_of(&tx, "APPROVE")[0].get_text("by").as_deref(),
            Some("policy")
        );
        // 预算：kv@ 最多两次
        p.feed(
            &pod_run(
                4,
                "default",
                "kv",
                r#"5 0 do try "k" kv@ drop "." emit catch error-msg emit end loop"#,
            )
            .text("budget", "kv@=2")
            .finish(),
        );
        a.poll(&mut p, &mut c);
        let tx = p.take();
        assert_eq!(result_of(&tx, 4).1, "..budget exceeded: 2 kv@ allowedbudget exceeded: 2 kv@ allowedbudget exceeded: 2 kv@ allowed");
        assert!(lines_of(&tx, "AUDIT")
            .iter()
            .any(|m| m.get("kind") == Some("budget")));
    }

    #[test]
    fn model_and_result_hooks() {
        let (mut a, mut p, mut c) = (agent(), Pipe::default(), Clock(0));
        a.registered = true;
        a.add_hook(
            1,
            "model.before",
            "p",
            &[],
            r#"swap drop "secret" contains? not"#,
        )
        .unwrap();
        a.add_hook(
            2,
            "model.after",
            "p",
            &[],
            r#"-rot 2drop "leak" contains? not"#,
        )
        .unwrap();
        a.add_hook(3, "tool.result", "audit", &[], r#"event "ok" get . emit"#)
            .unwrap();
        p.feed(
            &pod_run(
                1,
                "default",
                "ask",
                r#"try "the secret" ask catch error-msg emit end"#,
            )
            .finish(),
        );
        a.poll(&mut p, &mut c);
        let tx = p.take();
        assert!(result_of(&tx, 1)
            .1
            .contains("denied by hook #1 at model.before"));
        assert!(!tx.contains("ASK "), "the prompt never left the node");
        // 回答里有不该出去的内容：model.after 扣下
        p.feed(
            &pod_run(
                2,
                "default",
                "ask",
                r#"try "hello" ask emit catch error-msg emit end"#,
            )
            .finish(),
        );
        p.feed(
            &Line::new("ANSWER")
                .num("task", 2)
                .text("text", "a leak")
                .finish(),
        );
        a.poll(&mut p, &mut c);
        let tx = p.take();
        assert!(tx.contains("ASK "));
        assert_eq!(
            result_of(&tx, 2).1,
            "answer withheld by hook #2 at model.after"
        );
        let ev: Vec<String> = lines_of(&tx, "EVENT")
            .iter()
            .filter_map(|m| m.get_text("text"))
            .collect();
        assert!(ev.iter().any(|t| t.starts_with("0 ")), "{ev:?}");
    }

    #[test]
    fn incremental_checkpoints() {
        let (mut a, mut p, mut c) = (agent(), Pipe::default(), Clock(0));
        a.registered = true;
        // 一个大的命名值一直不变：后面的检查点只带变了的字段
        let prog =
            r#""" 300 0 do "abcdefghij" cat loop -> big 12 0 do "hit" notify loop big len ."#;
        p.feed(
            &pod_run(1, "default", "notify", prog)
                .kv("ckpt", "1")
                .num("run", 1)
                .finish(),
        );
        a.poll(&mut p, &mut c);
        let tx = p.take();
        assert_eq!(result_of(&tx, 1).1, "3000 ");
        let ck = lines_of(&tx, "CKPT");
        assert_eq!(ck.len(), 12);
        let mut state = String::new();
        let mut full = Vec::new();
        for (i, m) in ck.iter().enumerate() {
            match m.get_text("state") {
                Some(st) => {
                    full.push(i);
                    state = st;
                }
                None => {
                    let mid = m.get_text("mid").unwrap();
                    assert!(mid.len() < 400, "delta of {} bytes", mid.len());
                    state = ak_proto::delta::apply_obj(&state, &mid).unwrap();
                    assert_eq!(m.get_u64("sum"), Some(ak_proto::delta::fnv64(&state)));
                    assert_eq!(m.get_u64("base"), Some(i as u64));
                }
            }
            assert!(state.len() > 3000);
        }
        // 第一个和每隔 CKPT_FULL_EVERY 个是整份
        assert_eq!(full, [0, CKPT_FULL_EVERY as usize]);
    }

    #[test]
    fn checkpoints_and_idempotent_resume() {
        let (mut a, mut p, mut c) = (agent(), Pipe::default(), Clock(0));
        a.registered = true;
        let prog = r#"0 -> n 3 0 do "hit" notify n 1 + -> n "k" n kv! loop "n=" emit n ."#;
        p.feed(
            &pod_run(1, "default", "kv,notify", prog)
                .kv("ckpt", "1")
                .num("run", 1)
                .finish(),
        );
        a.poll(&mut p, &mut c);
        let tx = p.take();
        assert_eq!(result_of(&tx, 1).1, "n=3 ");
        let ck = lines_of(&tx, "CKPT");
        assert_eq!(ck.len(), 6, "one checkpoint after every tool call");
        let seqs: Vec<u64> = ck.iter().map(|m| m.get_u64("seq").unwrap()).collect();
        assert_eq!(seqs, [1, 2, 3, 4, 5, 6]);
        assert_eq!(
            ck[2].get_text("counts").as_deref(),
            Some("*=3,kv!=1,notify=2")
        );
        // 有副作用的调用先 BEGIN、做完 DONE，请求带幂等键
        assert_eq!(lines_of(&tx, "BEGIN").len(), 6);
        assert_eq!(lines_of(&tx, "DONE").len(), 6);
        assert!(lines_of(&tx, "EVENT")
            .iter()
            .all(|m| m.get_u64("idem").is_some()));
        // 第一个是整份，后面的是增量（和上一个比，只带中间变了的那段），拼出来和整份一样
        assert!(ck[0].get_text("state").is_some());
        let mut states: Vec<String> = Vec::new();
        for (i, m) in ck.iter().enumerate() {
            match m.get_text("state") {
                Some(st) => states.push(st),
                None => {
                    assert_eq!(m.get_u64("base"), Some(seqs[i - 1]));
                    let old = &states[i - 1];
                    assert_eq!(m.get_u64("blen"), Some(old.len() as u64));
                    let mid = m.get_text("mid").unwrap_or_default();
                    assert!(mid.len() < old.len() / 2, "the delta is small");
                    let st = ak_proto::delta::apply_obj(old, &mid).unwrap();
                    assert_eq!(m.get_u64("sum"), Some(ak_proto::delta::fnv64(&st)));
                    states.push(st);
                }
            }
        }
        // 小的状态（这里约 160 字节）增量省不了多少，发整份
        // 在另一个节点上从第 3 次调用之后的检查点接着跑：第 4 次调用控制面说做过了，用缓存的结果
        let state = states[2].clone();
        let (mut b, mut q) = (agent(), Pipe::default());
        b.registered = true;
        q.done.insert(4, "ok\n".into());
        q.feed(
            &pod_run(1, "default", "kv,notify", prog)
                .kv("ckpt", "1")
                .num("run", 2)
                .num("seq", 3)
                .text("counts", "*=3,kv!=1,notify=2")
                .text("resume", &state)
                .finish(),
        );
        b.poll(&mut q, &mut c);
        let tx = q.take();
        assert_eq!(result_of(&tx, 1).1, "n=3 ");
        // 第 4 次（notify）没有再发出去，只有第 6 次的 notify
        let notes: Vec<u64> = lines_of(&tx, "EVENT")
            .iter()
            .filter(|m| m.get("point") == Some("notify"))
            .filter_map(|m| m.get_u64("idem"))
            .collect();
        assert_eq!(notes, [5]);
        assert_eq!(
            lines_of(&tx, "CKPT").first().and_then(|m| m.get_u64("seq")),
            Some(4)
        );
        assert_eq!(q.store.get("k").map(String::as_str), Some("3"));
        // 坏的检查点：从头跑，并且告诉控制面
        q.feed(
            &pod_run(9, "default", "", "1 .")
                .kv("ckpt", "1")
                .text("resume", "{}")
                .finish(),
        );
        b.poll(&mut q, &mut c);
        let tx = q.take();
        assert_eq!(result_of(&tx, 9).1, "1 ");
        assert!(lines_of(&tx, "EVENT")
            .iter()
            .any(|m| m.get("point") == Some("checkpoint.discarded")));
    }
    /// 能做检查点的假隔离器（和内核的 L2 运行时一样：开始时 take_resume 拿检查点，接着跑不了时 resume_failed）
    struct CkL2;
    impl Isolator for CkL2 {
        fn kind(&self) -> &'static str {
            "l2"
        }
        fn checkpoints(&self) -> bool {
            true
        }
        fn run(
            &mut self,
            src: &str,
            caps: &[&str],
            lim: &Limits,
            host: &mut dyn ak_vm::Host,
        ) -> Result<ak_vm::Exec, String> {
            let p = ak_vm::compile(src, caps).map_err(|e| e.to_string())?;
            if let Some(st) = host.take_resume() {
                match ak_vm::resume(&p, &st, lim, host) {
                    Ok(e) => return Ok(e),
                    Err(why) => host.resume_failed(&why),
                }
            }
            Ok(ak_vm::run(&p, Vec::new(), lim, host))
        }
    }

    /// 隔离运行时里的任务也做检查点、也能接着跑；检查点和 L1 的是同一个格式（L2 的接着在 L1 上跑，反过来也行）
    #[test]
    fn isolated_tasks_checkpoint_and_resume_across_runtimes() {
        let prog = r#"0 -> n 3 0 do "hit" notify n 1 + -> n "k" n kv! loop "n=" emit n ."#;
        let run = |a: &mut Agent, p: &mut Pipe, iso: bool, extra: &[(&str, &str)]| {
            let mut l = pod_run(1, "default", "kv,notify", prog).kv("ckpt", "1");
            if iso {
                l = l.kv("iso", "l2");
            }
            for (k, v) in extra {
                l = if *k == "resume" || *k == "counts" {
                    l.text(k, v)
                } else {
                    l.kv(k, v)
                };
            }
            p.feed(&l.finish());
            a.poll(p, &mut Clock(0));
            p.take()
        };
        // 不能做检查点的隔离器：不做（和以前一样）
        let (mut a, mut p) = (agent(), Pipe::default());
        a.registered = true;
        a.isolator = Some(alloc::boxed::Box::new(FakeL2(0)));
        let tx = run(&mut a, &mut p, true, &[("run", "1")]);
        assert!(lines_of(&tx, "CKPT").is_empty());
        // 能做的：每次工具调用以后一个检查点，增量照常
        a.isolator = Some(alloc::boxed::Box::new(CkL2));
        let tx = run(&mut a, &mut p, true, &[("run", "1")]);
        assert_eq!(result_of(&tx, 1).1, "n=3 ");
        let ck = lines_of(&tx, "CKPT");
        assert_eq!(ck.len(), 6);
        assert_eq!(
            lines_of(&tx, "BEGIN").len(),
            6,
            "idempotency keys as for L1"
        );
        let state = ck[2].get_text("state").unwrap_or_else(|| {
            // 第 3 个是增量：按前两个拼出来
            let s0 = ck[0].get_text("state").unwrap();
            let s1 = ak_proto::delta::apply_obj(&s0, &ck[1].get_text("mid").unwrap()).unwrap();
            ak_proto::delta::apply_obj(&s1, &ck[2].get_text("mid").unwrap()).unwrap()
        });
        // L2 的检查点在 L1 上接着跑（另一个节点，没有隔离器）：第 4 次调用做过了，不再发
        let (mut b, mut q) = (agent(), Pipe::default());
        b.registered = true;
        q.done.insert(4, "ok\n".into());
        let resume = [
            ("run", "2"),
            ("seq", "3"),
            ("counts", "*=3,kv!=1,notify=2"),
            ("resume", state.as_str()),
        ];
        let tx = run(&mut b, &mut q, false, &resume);
        assert_eq!(result_of(&tx, 1).1, "n=3 ");
        let notes = |tx: &str| -> Vec<u64> {
            lines_of(tx, "EVENT")
                .iter()
                .filter(|m| m.get("point") == Some("notify"))
                .filter_map(|m| m.get_u64("idem"))
                .collect()
        };
        assert_eq!(notes(&tx), [5]);
        // 同一个检查点在 L2 里接着跑：一样
        let (mut c, mut r) = (agent(), Pipe::default());
        c.registered = true;
        c.isolator = Some(alloc::boxed::Box::new(CkL2));
        r.done.insert(4, "ok\n".into());
        let tx = run(&mut c, &mut r, true, &resume);
        assert_eq!(result_of(&tx, 1).1, "n=3 ");
        assert_eq!(notes(&tx), [5]);
        assert_eq!(
            lines_of(&tx, "CKPT").first().and_then(|m| m.get_u64("seq")),
            Some(4)
        );
        // 坏的检查点：L2 里从头跑，编号从 0 开始，控制面收到 checkpoint.discarded
        let tx = run(
            &mut c,
            &mut r,
            true,
            &[("run", "3"), ("seq", "3"), ("resume", "{}")],
        );
        assert_eq!(result_of(&tx, 1).1, "n=3 ");
        assert!(lines_of(&tx, "EVENT")
            .iter()
            .any(|m| m.get("point") == Some("checkpoint.discarded")));
        assert_eq!(
            lines_of(&tx, "CKPT").first().and_then(|m| m.get_u64("seq")),
            Some(1)
        );
    }

    #[test]
    fn memory_pressure_hook_fires_when_free_memory_is_low() {
        struct Low(u64, u64);
        impl Platform for Low {
            fn uptime_secs(&mut self) -> u64 {
                self.0
            }
            fn free_mem_mb(&mut self) -> u64 {
                self.1
            }
            fn console(&mut self, _: &str) {}
        }
        let (mut a, mut p) = (agent(), Pipe::default());
        a.registered = true;
        a.add_hook(
            1,
            "memory.pressure",
            "ops",
            &[],
            r#"swap "free " swap cat "/" cat swap cat emit"#,
        )
        .unwrap();
        let mut c = Low(10, 100);
        a.poll(&mut p, &mut c);
        assert!(!p.take().contains("free "), "100 of 128 MiB free is fine");
        c = Low(20, 20);
        a.poll(&mut p, &mut c);
        assert!(p
            .take()
            .contains(&Line::new("x").text("t", "free 20/128").finish()[2..]));
        // 一分钟里只触发一次
        c = Low(30, 20);
        a.poll(&mut p, &mut c);
        assert!(!p.take().contains("EVENT"));
    }
    #[test]
    fn memory_pressure_per_pod_near_its_limit_or_reclaimed() {
        struct Plenty(u64);
        impl Platform for Plenty {
            fn uptime_secs(&mut self) -> u64 {
                self.0
            }
            fn free_mem_mb(&mut self) -> u64 {
                100
            }
            fn console(&mut self, _: &str) {}
        }
        let (mut a, mut p) = (agent(), Pipe::default());
        a.registered = true;
        // 节点级的 Hook：每次都报是哪一种、哪个 Pod、离上限多远
        a.add_hook(
            1,
            "memory.pressure",
            "ops",
            &[],
            r#"drop drop event "scope" get emit " " emit event "pod" get emit " " emit
               event "percent" get . event "reason" get emit"#,
        )
        .unwrap();
        // team-a 的 Hook 只看 team-a 的 Pod
        a.add_hook_scoped(
            2,
            "memory.pressure",
            "a",
            "alice",
            Some("team-a"),
            &[],
            r#""team-a sees " emit event "pod" get emit"#,
        )
        .unwrap();
        let env = |ns: &str, pod: &str| {
            let mut e = BTreeMap::new();
            e.insert("POD_NAMESPACE".to_string(), ns.to_string());
            e.insert("POD_NAME".to_string(), pod.to_string());
            e
        };
        a.io.pod_mem_begin(7, &env("team-a", "big"), 1000);
        a.io.pod_mem_begin(8, &env("default", "small"), 1000);
        a.io.pod_mem_begin(9, &env("default", "linux"), 0);
        a.io.pod_mem_usage(
            7,
            ak_vm::MemUsage {
                used: 900,
                ..Default::default()
            },
        );
        a.io.pod_mem_usage(
            8,
            ak_vm::MemUsage {
                used: 100,
                ..Default::default()
            },
        );
        a.poll(&mut p, &mut Plenty(10));
        let tx = p.take();
        let events: Vec<String> = lines_of(&tx, "EVENT")
            .iter()
            .filter(|m| m.get("point") == Some("memory.pressure"))
            .filter_map(|m| m.get_text("text"))
            .collect();
        assert_eq!(
            events,
            ["pod big 90 limit", "team-a sees big"],
            "only the pod near its limit, and the namespaced hook sees its own pod: {tx}"
        );
        // 心跳里带着每个 Pod 的用量（控制面的 PodMetrics 用）
        let hb = lines_of(&tx, "HB");
        assert_eq!(
            hb[0].get("podmem"),
            Some("7:900:1000:0:0,8:100:1000:0:0,9:0:0:0:0")
        );
        // 压力还在：一分钟里不再触发
        a.poll(&mut p, &mut Plenty(20));
        assert!(!p.take().contains("memory.pressure"));
        // 没有上限的 Linux 程序的 Pod 被回收了（换出去 4 页）：按 reclaim 触发
        a.io.pod_mem_usage(
            9,
            ak_vm::MemUsage {
                used: 50,
                swap: 16384,
                reclaimed: 16384,
            },
        );
        a.poll(&mut p, &mut Plenty(30));
        let tx = p.take();
        assert!(
            tx.contains(&Line::new("x").text("t", "pod linux 0 reclaim").finish()[2..]),
            "{tx}"
        );
        // 节点自己内存紧张时：节点级的那次带着所有 Pod 的列表
        struct Low(u64);
        impl Platform for Low {
            fn uptime_secs(&mut self) -> u64 {
                self.0
            }
            fn free_mem_mb(&mut self) -> u64 {
                10
            }
            fn console(&mut self, _: &str) {}
        }
        a.hooks.clear();
        a.add_hook(
            3,
            "memory.pressure",
            "ops",
            &[],
            r#"drop drop event "scope" get "node" = if
                 event "pods" get len . event "pods" get 0 get "pod" get emit then"#,
        )
        .unwrap();
        a.poll(&mut p, &mut Low(40));
        let tx = p.take();
        assert!(
            tx.contains(&Line::new("x").text("t", "3 big").finish()[2..]),
            "{tx}"
        );
        // 任务结束：不再记它
        a.finish_task(7, failed("x".into()), None, &mut p, &mut Low(41));
        assert!(!a.io.pods.contains_key(&7));
    }

    #[test]
    fn hook_kv_is_restored_from_and_reported_to_the_control_plane() {
        let hkv = |op: &str, k: &str, v: &str, flag: &str| {
            let mut l = Line::new("HKV").kv("op", op).text("key", k).text("val", v);
            if !flag.is_empty() {
                l = l.kv(flag, "1");
            }
            l.finish()
        };
        let welcome = Line::new("WELCOME").kv("node", "n1").finish();
        // 刚开机（表是空的）：控制面发回来的那份用上
        let (mut a, mut p) = (agent(), Pipe::default());
        p.feed(&welcome);
        p.feed(&hkv("put", "count", "5", "load"));
        p.feed(&hkv("put", "cluster/leader", "n2", "load"));
        a.poll(&mut p, &mut Clock(0));
        assert_eq!(a.kv.get("count").map(String::as_str), Some("5"));
        assert_eq!(a.kv.get("cluster/leader").map(String::as_str), Some("n2"));
        assert!(!p.take().contains("HKV"), "nothing to hand over");
        // Hook 改了 kv：告诉控制面
        a.add_hook(
            1,
            "heartbeat",
            "ops",
            &["kv"],
            r#"drop "count" "6" kv! "gone" kv-"#,
        )
        .unwrap();
        a.poll(&mut p, &mut Clock(10));
        let tx = p.take();
        let sets: Vec<Msg> = lines_of(&tx, "HKV");
        assert_eq!(sets.len(), 1, "deleting a missing key sends nothing: {tx}");
        assert_eq!(
            (
                sets[0].get("op"),
                sets[0].get_text("key").as_deref(),
                sets[0].get_text("val").as_deref()
            ),
            (Some("set"), Some("count"), Some("6"))
        );
        // 控制面重启过、节点没有：节点的表为准，整张交上去，控制面发回来的旧份不要
        p.feed(&welcome);
        p.feed(&hkv("put", "count", "5", "load"));
        // 别的节点写的共享键、API 删的键照做
        p.feed(&hkv("put", "cluster/leader", "n3", ""));
        a.poll(&mut p, &mut Clock(11));
        let tx = p.take();
        let h = lines_of(&tx, "HKV");
        assert_eq!(h[0].get("op"), Some("replace"), "{tx}");
        assert!(h[1..].iter().all(|m| m.get("op") == Some("set")
            && m.get_text("key").as_deref() != Some("cluster/leader")));
        assert_eq!(a.kv.get("count").map(String::as_str), Some("6"));
        assert_eq!(a.kv.get("cluster/leader").map(String::as_str), Some("n3"));
        p.feed(&hkv("del", "count", "", "force"));
        a.poll(&mut p, &mut Clock(12));
        assert!(!a.kv.contains_key("count"));
    }

    #[test]
    fn tool_quota_grants_save_round_trips_and_the_rest_goes_back() {
        let (mut a, mut p) = (agent(), Pipe::default());
        a.registered = true;
        p.feed(
            &Line::new("RUN")
                .num("task", 1)
                .kv("caps", "notify")
                .text("quota", "notify")
                .text("prog", r#"5 0 do "x" notify loop "done" emit"#)
                .finish(),
        );
        a.poll(&mut p, &mut Clock(0));
        let tx = p.take();
        assert_eq!(result_of(&tx, 1).1, "done");
        let q = lines_of(&tx, "QUOTA");
        let asks: Vec<&Msg> = q.iter().filter(|m| m.get("op").is_none()).collect();
        assert_eq!(
            asks.len(),
            2,
            "4 of the 5 calls come from the first grant: {tx}"
        );
        assert!(asks.iter().all(|m| m.get("want") == Some("1")));
        let back: Vec<&Msg> = q.iter().filter(|m| m.get("op") == Some("return")).collect();
        assert_eq!(back.len(), 1, "{tx}");
        assert_eq!(
            (
                back[0].get_u64("n"),
                back[0].get_u64("at"),
                back[0].get("tool")
            ),
            (Some(3), Some(123), Some("notify"))
        );
        // 还回去的在 RESULT 之前
        assert!(tx.find("op=return").unwrap() < tx.find("RESULT").unwrap());
    }

    #[test]
    fn big_results_are_reported_and_replayed_in_chunks() {
        struct Big;
        impl Platform for Big {
            fn uptime_secs(&mut self) -> u64 {
                0
            }
            fn free_mem_mb(&mut self) -> u64 {
                100
            }
            fn console(&mut self, _: &str) {}
            fn http(
                &mut self,
                _: &str,
                _: &str,
                _: &str,
                _: Option<[u8; 4]>,
                _: &str,
            ) -> Result<(u16, String), String> {
                Ok((200, "é".repeat(150_000)))
            }
        }
        let run = |p: &mut Pipe| {
            p.feed(
                &Line::new("RUN")
                    .num("task", 1)
                    .kv("caps", "http")
                    .kv("ckpt", "1")
                    .num("maxstr", 1 << 20)
                    .text("prog", r#""POST" "http://10.0.0.5/" "" http len ."#)
                    .finish(),
            );
        };
        // 300000 字节的结果：分三块报，每块在字符边界上，拼起来校验和对得上
        let (mut a, mut p) = (agent(), Pipe::default());
        a.registered = true;
        run(&mut p);
        a.poll(&mut p, &mut Big);
        let tx = p.take();
        assert_eq!(result_of(&tx, 1).1, "150000 ");
        let done = lines_of(&tx, "DONE");
        assert_eq!(done.len(), 3, "{}", &tx[..tx.len().min(400)]);
        let all: String = done.iter().map(|m| m.get_text("text").unwrap()).collect();
        assert_eq!(all, "é".repeat(150_000));
        assert!(done.iter().all(|m| m.get_u64("parts") == Some(3)
            && m.get_u64("sum") == Some(ak_proto::delta::fnv64(&all))));
        // 重放：控制面回块数，节点一块一块要回来，不再调用 http
        let (mut b, mut q) = (agent(), Pipe::default());
        b.registered = true;
        let text = "z".repeat(200_000);
        q.parts = vec![text[..150_000].to_string(), text[150_000..].to_string()];
        q.done.insert(
            1,
            format!("parts\n2\nok\n{}", ak_proto::delta::fnv64(&text)),
        );
        run(&mut q);
        struct NoHttp;
        impl Platform for NoHttp {
            fn uptime_secs(&mut self) -> u64 {
                0
            }
            fn free_mem_mb(&mut self) -> u64 {
                100
            }
            fn console(&mut self, _: &str) {}
        }
        b.poll(&mut q, &mut NoHttp);
        let tx = q.take();
        assert_eq!(result_of(&tx, 1).1, "200000 ", "the cached result was used");
        assert_eq!(lines_of(&tx, "BEGIN").len(), 3);
        // 校验和不对：结果未知
        let (mut c, mut r) = (agent(), Pipe::default());
        c.registered = true;
        r.parts = vec!["x".into()];
        r.done.insert(1, "parts\n1\nok\n1".into());
        run(&mut r);
        c.poll(&mut r, &mut NoHttp);
        let (st, out) = result_of(&r.take(), 1);
        assert!(
            st == "err" && out.contains("does not match its checksum"),
            "{out}"
        );
    }

    #[test]
    fn answer_arriving_during_a_nested_wait_is_not_lost() {
        // 外层任务 1 等 call 的回答；这时本节点服务型 Pod 7 的请求进来，它的程序要 kv（等控制面回答）。
        // 任务 1 的 ANSWER 在 Pod 7 等 kv 的时候到达，不能丢在积压里。
        let (mut a, mut p, mut c) = (agent(), Pipe::default(), Clock(0));
        a.registered = true;
        a.servers.push(Server {
            id: 7,
            proto: Proto::Http,
            ip: String::new(),
            port: 8080,
            fuel: 10_000,
            mem: 0,
            caps: vec!["kv".into()],
            env: BTreeMap::new(),
            src: r#""n" kv@ emit"#.into(),
            allow: None,
            egress: None,
            local: Vec::new(),
            ip6: String::new(),
            opts: TaskOpts::default(),
            uid: 0,
            gid: 0,
            conc: SVC_DEFAULT_CONC,
            qmax: SVC_DEFAULT_QUEUE,
            timeout_ms: SVC_DEFAULT_TIMEOUT_MS,
        });
        p.store.insert("n".into(), "42".into());
        p.feed(
            &Line::new("RUN")
                .num("task", 1)
                .kv("caps", "call")
                .text("prog", r#""svc" "x" call emit"#)
                .finish(),
        );
        // 控制面转来的请求先到，然后是任务 1 的回答；Pod 7 的 kv 回答由 Pipe 在它发 KV 时排在后面
        p.feed(
            &Line::new("INVOKE")
                .num("task", 7)
                .num("call", 1)
                .kv("method", "GET")
                .finish(),
        );
        p.feed(
            &Line::new("ANSWER")
                .num("task", 1)
                .text("text", "pong")
                .finish(),
        );
        a.poll(&mut p, &mut c);
        let tx = p.take();
        assert_eq!(result_of(&tx, 1), ("ok".into(), "pong".into()));
        assert!(tx.contains("INVOKED"));
    }
    /// 并发模式（[`serve`]）：宿主线程当任务线程，两个任务同时跑、回答分到各自的信箱、
    /// 槽满了排队、`sleep` 不占着节点。
    mod concurrent {
        use super::*;
        use std::sync::{Arc, Condvar, Mutex};
        use std::time::{Duration, Instant};

        struct StdRt {
            locked: Mutex<bool>,
            lock_cv: Condvar,
            seq: Mutex<u64>,
            seq_cv: Condvar,
            t0: Instant,
        }
        impl Runtime for StdRt {
            fn spawn(
                &self,
                name: &str,
                _prio: u8,
                _boot_cpu: bool,
                job: alloc::boxed::Box<dyn FnOnce() + Send>,
            ) -> bool {
                std::thread::Builder::new()
                    .name(name.into())
                    .spawn(job)
                    .is_ok()
            }
            fn lock(&self) {
                let mut g = self.locked.lock().unwrap();
                while *g {
                    g = self.lock_cv.wait(g).unwrap();
                }
                *g = true;
            }
            fn unlock(&self) {
                *self.locked.lock().unwrap() = false;
                self.lock_cv.notify_one();
            }
            fn seq(&self) -> u64 {
                *self.seq.lock().unwrap()
            }
            fn wait(&self, seen: u64, max_ms: u64) {
                let g = self.seq.lock().unwrap();
                let _ =
                    self.seq_cv
                        .wait_timeout_while(g, Duration::from_millis(max_ms.max(1)), |v| {
                            *v == seen
                        });
            }
            fn notify(&self) {
                *self.seq.lock().unwrap() += 1;
                self.seq_cv.notify_all();
            }
            fn now_ms(&self) -> u64 {
                self.t0.elapsed().as_millis() as u64
            }
        }

        #[derive(Clone, Default)]
        struct Shared {
            rx: Arc<Mutex<Q<u8>>>,
            tx: Arc<Mutex<String>>,
        }
        impl Link for Shared {
            fn read_byte(&mut self) -> Option<u8> {
                self.rx.lock().unwrap().pop_front()
            }
            fn write_str(&mut self, s: &str) {
                self.tx.lock().unwrap().push_str(s)
            }
        }
        impl Shared {
            fn feed(&self, s: &str) {
                self.rx.lock().unwrap().extend(s.bytes())
            }
            fn out(&self) -> String {
                self.tx.lock().unwrap().clone()
            }
            /// 等输出里出现 `pat`，返回等了多久
            fn wait_for(&self, pat: &str, secs: u64) -> Duration {
                let t = Instant::now();
                while !self.out().contains(pat) {
                    assert!(
                        t.elapsed() < Duration::from_secs(secs),
                        "timed out waiting for {pat:?} in:\n{}",
                        self.out()
                    );
                    std::thread::sleep(Duration::from_millis(2));
                }
                t.elapsed()
            }
        }
        struct Wall(Instant);
        impl Platform for Wall {
            fn uptime_secs(&mut self) -> u64 {
                self.0.elapsed().as_secs()
            }
            fn millis(&mut self) -> u64 {
                self.0.elapsed().as_millis() as u64
            }
            fn free_mem_mb(&mut self) -> u64 {
                100
            }
            fn console(&mut self, _: &str) {}
        }

        fn run(id: u64, caps: &str, prog: &str) -> String {
            Line::new("RUN")
                .num("task", id)
                .num("fuel", 5_000_000)
                .kv("caps", caps)
                .text("prog", prog)
                .finish()
        }

        #[test]
        fn two_slots_run_tasks_at_the_same_time() {
            let rt: &'static StdRt = alloc::boxed::Box::leak(alloc::boxed::Box::new(StdRt {
                locked: Mutex::new(false),
                lock_cv: Condvar::new(),
                seq: Mutex::new(0),
                seq_cv: Condvar::new(),
                t0: Instant::now(),
            }));
            let link = Shared::default();
            let l2 = link.clone();
            std::thread::spawn(move || {
                let mut a = agent();
                a.slots = 2;
                serve(a, l2, Wall(Instant::now()), rt)
            });
            link.wait_for("HELLO node=n1", 5);
            assert!(link.out().contains(" slots=2"), "{}", link.out());
            link.feed("WELCOME node=n1\n");
            // 任务 1 睡 400 ms；任务 2 在它睡着的时候问控制面，回答进任务 2 的信箱；
            // 任务 3 等空槽（RUN 和紧跟着的 CANCEL 一起到的任务 4 不跑）
            link.feed(&run(1, "-", "\"a\" emit 400 sleep \"b\" emit"));
            link.feed(&run(2, "ask", "\"q\" ask emit"));
            link.feed(&run(3, "-", "\"third\" emit"));
            let t0 = Instant::now();
            link.wait_for("ASK task=2", 5);
            link.feed(
                &Line::new("ANSWER")
                    .num("task", 2)
                    .text("text", "hi")
                    .finish(),
            );
            link.wait_for("RESULT task=2", 5);
            // 任务 2 跑完时任务 1 还在睡
            assert!(!link.out().contains("RESULT task=1"), "{}", link.out());
            link.wait_for("RESULT task=3", 5);
            link.wait_for("RESULT task=1", 5);
            let took = t0.elapsed();
            let tx = link.out();
            assert_eq!(result_of(&tx, 1), ("ok".into(), "ab".into()));
            assert_eq!(result_of(&tx, 2), ("ok".into(), "hi".into()));
            assert_eq!(result_of(&tx, 3), ("ok".into(), "third".into()));
            assert!(took >= Duration::from_millis(390), "{took:?}");
            // 任务 3 是在任务 2 让出槽以后才开始的
            let r2 = tx.find("RESULT task=2").unwrap();
            let r3 = tx.find("RESULT task=3").unwrap();
            assert!(r2 < r3, "{tx}");
            link.feed(&run(4, "-", "1000 sleep \"never\" emit"));
            link.feed(&Line::new("CANCEL").num("task", 4).finish());
            link.wait_for("RESULT task=4", 5);
            assert!(result_of(&link.out(), 4).1.contains(CANCELLED));
            // CPU 密集的任务在大锁外跑：两个一起跑时链路还能及时回 PONG
            link.feed(&run(5, "-", "0 500000 0 do 1 + loop ."));
            link.feed(&run(6, "-", "0 500000 0 do 1 + loop ."));
            std::thread::sleep(Duration::from_millis(20));
            link.feed("PING\n");
            let pong = link.wait_for("PONG node=n1", 5);
            link.wait_for("RESULT task=5", 60);
            link.wait_for("RESULT task=6", 60);
            assert!(pong < Duration::from_secs(2), "PONG took {pong:?}");
        }

        fn start() -> Shared {
            let rt: &'static StdRt = alloc::boxed::Box::leak(alloc::boxed::Box::new(StdRt {
                locked: Mutex::new(false),
                lock_cv: Condvar::new(),
                seq: Mutex::new(0),
                seq_cv: Condvar::new(),
                t0: Instant::now(),
            }));
            let link = Shared::default();
            let l2 = link.clone();
            std::thread::spawn(move || {
                let mut a = agent();
                a.slots = 2;
                serve(a, l2, Wall(Instant::now()), rt)
            });
            link.wait_for("HELLO node=n1", 5);
            link.feed("WELCOME node=n1\n");
            link
        }

        /// 发出去的某个动词的消息
        fn sent<'a>(tx: &'a str, verb: &str) -> Vec<Msg<'a>> {
            tx.lines()
                .filter_map(Msg::parse)
                .filter(|m| m.verb == verb)
                .collect()
        }

        /// `par`：几条线同时问控制面（请求带 `lane=`），回答按 `lane=` 进各自的信箱，结果按线的顺序；
        /// 两条各睡 300 ms 的线一共只要 300 ms 左右；预算记在任务的同一份计数上
        #[test]
        fn par_runs_lanes_concurrently() {
            let link = start();
            link.feed(&run(
                1,
                "ask",
                "[ [: \"q1\" ask ;] [: \"q2\" ask ;] ] par >json emit",
            ));
            // 两条线的 ASK 都发出去了（还没有回答）
            let t = Instant::now();
            while sent(&link.out(), "ASK").len() < 2 {
                assert!(t.elapsed() < Duration::from_secs(5), "{}", link.out());
                std::thread::sleep(Duration::from_millis(2));
            }
            let tx = link.out();
            let asks = sent(&tx, "ASK");
            let lane_of = |q: &str| {
                asks.iter()
                    .find(|m| m.get_text("prompt").as_deref() == Some(q))
                    .and_then(|m| m.get_u64("lane"))
                    .unwrap()
            };
            let (l1, l2) = (lane_of("q1"), lane_of("q2"));
            assert_ne!(l1, l2);
            // 调用编号按线分块，和谁先发无关
            let seq_of = |q: &str| {
                asks.iter()
                    .find(|m| m.get_text("prompt").as_deref() == Some(q))
                    .and_then(|m| m.get_u64("seq"))
                    .unwrap()
            };
            assert_eq!(seq_of("q1"), 1);
            assert_eq!(seq_of("q2"), 1 + LANE_BLOCK);
            // 先回第二条线，再回第一条
            for (lane, text) in [(l2, "a2"), (l1, "a1")] {
                link.feed(
                    &Line::new("ANSWER")
                        .num("task", 1)
                        .text("text", text)
                        .num("lane", lane)
                        .finish(),
                );
            }
            link.wait_for("RESULT task=1", 5);
            assert_eq!(
                result_of(&link.out(), 1),
                ("ok".into(), "[\"a1\",\"a2\"]".into())
            );
            // 并发地睡
            let t0 = Instant::now();
            link.feed(&run(
                2,
                "-",
                "[ [: 300 sleep 1 ;] [: 300 sleep 2 ;] [: 300 sleep 3 ;] ] par >json emit",
            ));
            link.wait_for("RESULT task=2", 5);
            let took = t0.elapsed();
            assert_eq!(result_of(&link.out(), 2), ("ok".into(), "[1,2,3]".into()));
            assert!(took < Duration::from_millis(800), "{took:?}");
            // 预算：三条线各调一次 ask，只给两次：一条线失败，par 抛出它的错误
            link.feed(
                &Line::new("RUN")
                    .num("task", 3)
                    .num("fuel", 5_000_000)
                    .kv("caps", "ask")
                    .text("budget", "ask=2")
                    .text(
                        "prog",
                        "try [ [: \"x\" ask ;] [: \"y\" ask ;] [: \"z\" ask ;] ] par drop \"none\" emit catch \"error\" get emit end",
                    )
                    .finish(),
            );
            let t = Instant::now();
            loop {
                let tx = link.out();
                let n = sent(&tx, "ASK")
                    .iter()
                    .filter(|m| m.get_u64("task") == Some(3))
                    .count();
                if n == 2 {
                    break;
                }
                assert!(t.elapsed() < Duration::from_secs(5), "{tx}");
                std::thread::sleep(Duration::from_millis(2));
            }
            std::thread::sleep(Duration::from_millis(50));
            let tx = link.out();
            for m in sent(&tx, "ASK")
                .iter()
                .filter(|m| m.get_u64("task") == Some(3))
            {
                link.feed(
                    &Line::new("ANSWER")
                        .num("task", 3)
                        .text("text", "ok")
                        .num("lane", m.get_u64("lane").unwrap())
                        .finish(),
                );
            }
            link.wait_for("RESULT task=3", 5);
            let (st, out) = result_of(&link.out(), 3);
            assert_eq!(st, "ok");
            assert!(out.contains("budget exceeded"), "{out}");
            // 取消：几条线都在睡，CANCEL 让它们都停下
            link.feed(&run(4, "-", "[ [: 5000 sleep ;] [: 5000 sleep ;] ] par"));
            std::thread::sleep(Duration::from_millis(100));
            link.feed(&Line::new("CANCEL").num("task", 4).finish());
            let waited = link.wait_for("RESULT task=4", 5);
            assert!(waited < Duration::from_secs(3), "{waited:?}");
            assert!(result_of(&link.out(), 4).1.contains(CANCELLED));
            // 线里不能读终端
            link.feed(&run(
                5,
                "-",
                "try [ [: stdin@ ;] [: 1 ;] ] par catch \"error\" get emit end",
            ));
            link.wait_for("RESULT task=5", 5);
            assert!(result_of(&link.out(), 5).1.contains("inside par"));
        }

        /// 检查点模式下线里有副作用的调用：BEGIN / DONE 按线的编号块，`par` 做完以后才发检查点，
        /// 检查点的编号跳过所有的块；恢复后重跑时 BEGIN 回缓存的结果，不再做一遍
        #[test]
        fn par_side_effects_keep_idempotency_keys() {
            let link = start();
            let prog = "[ [: \"a\" \"1\" kv! ;] [: \"b\" \"2\" kv! ;] ] par drop \"ok\" emit";
            link.feed(
                &Line::new("RUN")
                    .num("task", 1)
                    .num("fuel", 5_000_000)
                    .kv("caps", "kv")
                    .kv("ckpt", "1")
                    .text("prog", prog)
                    .finish(),
            );
            // 两条线都先问 BEGIN；第二条线（编号 1+LANE_BLOCK）恢复前已经做过
            let t = Instant::now();
            while sent(&link.out(), "BEGIN").len() < 2 {
                assert!(t.elapsed() < Duration::from_secs(5), "{}", link.out());
                std::thread::sleep(Duration::from_millis(2));
            }
            let tx = link.out();
            let begins = sent(&tx, "BEGIN");
            let mut seqs: Vec<u64> = begins.iter().map(|m| m.get_u64("seq").unwrap()).collect();
            seqs.sort();
            assert_eq!(seqs, vec![1, 1 + LANE_BLOCK]);
            for m in &begins {
                let seq = m.get_u64("seq").unwrap();
                let text = if seq == 1 { "new" } else { "ok\n" };
                link.feed(
                    &Line::new("ANSWER")
                        .num("task", 1)
                        .text("text", text)
                        .num("lane", m.get_u64("lane").unwrap())
                        .finish(),
                );
            }
            // 第一条线接着做 kv!（控制面回答）
            let t = Instant::now();
            while !sent(&link.out(), "KV")
                .iter()
                .any(|m| m.get("op") == Some("set"))
            {
                assert!(t.elapsed() < Duration::from_secs(5), "{}", link.out());
                std::thread::sleep(Duration::from_millis(2));
            }
            let tx = link.out();
            let kv: Vec<_> = sent(&tx, "KV");
            assert_eq!(
                kv.len(),
                1,
                "only the lane that was not done before runs kv!: {tx}"
            );
            assert_eq!(kv[0].get_u64("idem"), Some(1));
            link.feed(
                &Line::new("ANSWER")
                    .num("task", 1)
                    .text("text", "")
                    .num("lane", kv[0].get_u64("lane").unwrap())
                    .finish(),
            );
            link.wait_for("\nRESULT task=1", 5);
            let tx = link.out();
            assert_eq!(result_of(&tx, 1), ("ok".into(), "ok".into()));
            // DONE 只有做了的那一次；par 之后的检查点编号是 2·LANE_BLOCK
            let dones = sent(&tx, "DONE");
            assert_eq!(dones.len(), 1);
            assert_eq!(dones[0].get_u64("seq"), Some(1));
            let ck = sent(&tx, "CKPT");
            assert!(!ck.is_empty(), "{tx}");
            assert_eq!(ck.last().unwrap().get_u64("seq"), Some(2 * LANE_BLOCK));
        }

        /// 模型一轮要了几个工具调用：控制面一次发来几个 TOOLCALL，节点并发执行，各自回 TOOLRESULT
        #[test]
        fn model_tool_calls_run_concurrently() {
            let link = start();
            link.feed(&run(1, "ask", "\"goal\" agent emit"));
            link.wait_for("AGENT task=1", 5);
            let t0 = Instant::now();
            for call in 1..=3u64 {
                link.feed(
                    &Line::new("TOOLCALL")
                        .num("task", 1)
                        .num("call", call)
                        .text("name", "sleep")
                        .num("n", 1)
                        .text("a0", "300")
                        .kv("j0", "1")
                        .finish(),
                );
            }
            let t = Instant::now();
            while sent(&link.out(), "TOOLRESULT").len() < 3 {
                assert!(t.elapsed() < Duration::from_secs(5), "{}", link.out());
                std::thread::sleep(Duration::from_millis(2));
            }
            let took = t0.elapsed();
            assert!(took < Duration::from_millis(800), "{took:?}");
            let tx = link.out();
            let mut calls: Vec<u64> = sent(&tx, "TOOLRESULT")
                .iter()
                .map(|m| {
                    assert_eq!(m.get("status"), Some("ok"));
                    m.get_u64("call").unwrap()
                })
                .collect();
            calls.sort();
            assert_eq!(calls, vec![1, 2, 3]);
            link.feed(
                &Line::new("ANSWER")
                    .num("task", 1)
                    .text("text", "done")
                    .finish(),
            );
            link.wait_for("\nRESULT task=1", 5);
            assert_eq!(result_of(&link.out(), 1), ("ok".into(), "done".into()));
        }
    }
}
