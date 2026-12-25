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
    /// 本地控制台日志。
    fn console(&mut self, s: &str);
    /// 没事可做时调用（内核里可以 `pause`）。
    fn idle(&mut self) {}
    /// 节点的 IPv4 地址（有网卡时）。
    fn ip(&mut self) -> Option<String> {
        None
    }
    /// `http` 工具：发一个 `http://` 请求，返回 (状态码, 响应体)。主机是域名时 `ip` 是解析好的地址。
    fn http(
        &mut self,
        _method: &str,
        _url: &str,
        _body: &str,
        _ip: Option<[u8; 4]>,
    ) -> Result<(u16, String), String> {
        Err("this node has no network".into())
    }
    /// 查一个完整域名的 A 记录（集群 DNS 或节点的 DNS 服务器）。
    fn resolve(&mut self, _name: &str) -> Result<[u8; 4], String> {
        Err("this node has no network".into())
    }
    /// 控制面在 WELCOME 里告诉节点集群 DNS 的端口（和控制面同一台机器）。
    fn set_dns(&mut self, _port: u16) {}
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
pub const TASK_CAPS: &[&str] = &["kv", "ask", "notify", "call", "api", "http"];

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
        }
    }

    pub fn hooks(&self) -> &[Hook] {
        &self.hooks
    }

    fn hello(&self) -> String {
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
                    .filter(|c| **c != "http" || self.info.ip.is_some())
                    .copied()
                    .collect::<Vec<_>>()
                    .join(","),
            )
            .kv("ver", ak_proto::VERSION);
        let l = match &self.info.ip {
            Some(ip) => l.kv("ip", ip),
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
            link.write_str(&heartbeat_line(
                &self.info.name,
                0,
                free,
                self.tasks_done,
                self.hooks.len() as u64,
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
        if !handled {
            plat.idle();
        }
    }

    fn handle(&mut self, line: &str, link: &mut dyn Link, plat: &mut dyn Platform) {
        let Some(m) = Msg::parse(line) else { return };
        match m.verb {
            "WELCOME" => {
                if let Some(p) = m.get_u64("dns") {
                    plat.set_dns(p as u16);
                }
                if !self.registered {
                    self.registered = true;
                    self.last_hb = plat.uptime_secs();
                    plat.console(&format!(
                        "[agent] registered with control plane as {}\n",
                        self.info.name
                    ));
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
                self.run_task_iso(id, fuel, &caps, &env, iso.as_deref(), &src, link, plat);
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
        // 先把隔离器拿出来，免得和下面 TaskHost 对 self 的借用冲突
        let mut isolator = match iso {
            None => None,
            Some(kind) => match self.isolator.take() {
                Some(i) if i.kind() == kind => Some(i),
                other => {
                    self.isolator = other;
                    self.finish_task(
                        id,
                        failed(format!("runtime {kind} is not available on this node")),
                        link,
                        plat,
                    );
                    return;
                }
            },
        };
        let caps_ref: Vec<&str> = caps.iter().map(String::as_str).collect();
        let exec = if let Some(hid) = self.fire(
            HookPoint::TaskStart,
            vec![Value::Int(id as i64), Value::Str(src.into())],
            link,
            plat,
        ) {
            failed(format!("denied by hook #{hid} at task.start"))
        } else {
            match ak_vm::compile(src, &caps_ref) {
                Err(e) => failed(format!("compile: {e}")),
                Ok(p) => {
                    let lim = Limits {
                        fuel,
                        max_mem: core::mem::take(&mut self.task_mem),
                        ..Limits::default()
                    };
                    let nhooks = self.hooks.len() as u64;
                    let mut host = TaskHost {
                        task: id,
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
                    };
                    match isolator.as_mut() {
                        // 隔离运行：程序在 L2 里重新编译执行，L1 这里只做了一次预检
                        Some(i) => i
                            .run(src, &caps_ref, &lim, &mut host)
                            .unwrap_or_else(|e| failed(format!("runtime {}: {e}", i.kind()))),
                        None => ak_vm::run(&p, Vec::new(), &lim, &mut host),
                    }
                }
            }
        };
        if isolator.is_some() {
            self.isolator = isolator;
        }
        self.finish_task(id, exec, link, plat);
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
        link.write_str(
            &Line::new("RESULT")
                .num("task", id)
                .kv("status", status)
                .num("fuel", exec.fuel_used)
                .text("out", &out)
                .finish(),
        );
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
pub fn parse_env(s: &str) -> BTreeMap<String, String> {
    s.lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.to_string(), v.replace("\\n", "\n")))
        .collect()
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
}

impl Host for TaskHost<'_> {
    fn call(&mut self, t: Tool, args: Vec<Value>) -> Result<Option<Value>, String> {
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
                // 卷在控制面：请求经链路送过去，按 Pod 的 volumeMounts 找到卷
                let get = |i: usize| args.get(i).map(|a| a.to_string()).unwrap_or_default();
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
    }
}

fn heartbeat_line(node: &str, busy: u64, free_mb: u64, done: u64, hooks: u64) -> String {
    Line::new("HB")
        .kv("node", node)
        .num("busy", busy)
        .num("free_mb", free_mb)
        .num("done", done)
        .num("hooks", hooks)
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
        let ip = match literal {
            Some(ip) => ip,
            None => {
                let ns = self
                    .env
                    .get("POD_NAMESPACE")
                    .cloned()
                    .unwrap_or_else(|| "default".into());
                let mut last = format!("cannot resolve {host}");
                let mut found = None;
                for name in ak_proto::dns::candidates(host, &ns) {
                    match self.plat.resolve(&name) {
                        Ok(ip) => {
                            found = Some(ip);
                            break;
                        }
                        Err(e) => last = e,
                    }
                }
                found.ok_or(last)?
            }
        };
        if ak_proto::dns::is_service_ip(ip) {
            return self.http_via_cp("service", method, url, body, Some(ip));
        }
        self.plat
            .http(method, url, body, literal.is_none().then_some(ip))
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
            self.link.write_str(&heartbeat_line(
                self.node,
                1,
                self.plat.free_mem_mb(),
                self.done,
                self.nhooks,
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
        self.link.write_str(&request);
        let deadline = self.plat.uptime_secs() + ASK_TIMEOUT_SECS;
        loop {
            if let Some(line) = self.io.read_line(self.link) {
                if let Some(m) = Msg::parse(&line) {
                    if m.verb == "ANSWER" && m.get_u64("task") == Some(self.task) {
                        if let Some(e) = m.get_text("error") {
                            return Err(e);
                        }
                        return m.get_text("text").ok_or_else(|| "bad answer".into());
                    }
                }
                self.io.backlog.push_back(line);
                continue;
            }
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
