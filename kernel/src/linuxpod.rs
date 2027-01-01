//! 多容器 Pod：`initContainers`（按顺序一个跑完再下一个）、sidecar（`restartPolicy: Always` 的 init 容器，
//! 起来以后一直跑，主容器都结束了才收到 SIGTERM）和 `containers[]` 里的几个容器（一起跑）。
//!
//! 每个容器是 [`super::run_ctr`] 的一次运行，在自己的内核线程上：自己的根文件系统（自己镜像的内存文件系统）、
//! 自己的 pid 名字空间（1 号进程）、自己的环境变量、挂载点和内存上限；Pod 里的容器共用
//! - 网络命名空间（podnet.rs 的命名空间按 Pod IP 分，几个容器的 socket 都在 Pod 的地址上，回环互通），
//! - 卷（节点磁盘上的卷是同一个目录；控制面的卷按 Pod 读写，路径换成这个容器的挂载点，见 [`CtrHost`]），
//! - AF_UNIX 的名字（抽象名字和节点磁盘上的 socket 文件）。
//!
//! 重启在节点上做（和 kubelet 一样按容器）：主容器按 Pod 的 `restartPolicy`，sidecar 总是重启，失败的
//! init 容器在 `restartPolicy` 不是 Never 时重启；等待 10 秒起、翻倍、最多 5 分钟，跑满 10 分钟才退出的
//! 从头算。每次状态变化和新的输出用 `CTR` 报给控制面（[`Host::ctr_report`]），控制面据此给出
//! `initContainerStatuses` / `containerStatuses` 和每个容器的日志。所有主容器都结束、不再重启时 Pod 结束：
//! 都是 0 就成功，否则是第一个失败的主容器的退出码。
//!
//! 几个容器共用一个任务宿主（节点 agent 和控制面的链路）：等控制面回答的调用（卷、镜像、DNS、Service）
//! 一次只能有一个（回答不带请求编号），[`Shared::busy`] 让别的容器排队。
use super::{run_ctr, unixsock, CtrOpts, FALLBACK};
use ak_agent::{CtrRun, ImageRun, LocalMount, ProcSpec, Runtime};
use ak_proto::akfs2::Cred;
use ak_proto::Line;
use ak_vm::{Exec, Host, Invoke, Tool, Value};
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

const BACKOFF_START_MS: u64 = 10_000;
const BACKOFF_MAX_MS: u64 = 300_000;
/// 跑满这么久才退出的容器，重启的等待从头算
const BACKOFF_RESET_MS: u64 = 600_000;
/// 容器的输出攒到这么多字节或者隔了这么久就送一段给控制面
const LOG_BATCH: usize = 4096;
const LOG_MS: u64 = 200;
/// 编排的一方多久看一眼（容器结束、重启到点、CANCEL）
const POLL_MS: u64 = 50;
const DEFAULT_GRACE_MS: u64 = 30_000;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Init,
    Sidecar,
    Main,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Init => "init",
            Kind::Sidecar => "sidecar",
            Kind::Main => "main",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum St {
    /// 还没起（等前面的 init 容器）或者等着重启
    Waiting,
    Running,
    /// 结束了、不再重启
    Done,
}

/// 一个容器的定义（ProcSpec 要的东西都在这里，线程里现场借用）
struct Def {
    kind: Kind,
    name: String,
    argv: Vec<String>,
    env: BTreeMap<String, String>,
    local: Vec<LocalMount>,
    uid: u32,
    gid: u32,
    mem: usize,
    img: ImageRun,
}

/// 所有容器共用的（只在拿着大锁时访问；`unix` 在拿着共用的 Pod 锁时访问）
struct Shared {
    real: *mut dyn Host,
    rt: &'static dyn Runtime,
    /// 正在等控制面回答的容器数（0 或 1）
    busy: u32,
    unix: unixsock::Names,
    /// 几个容器共用的 Pod 锁（它们共用 [`Shared::unix`]，见 linux.rs 的 `Pod::lk`）
    lock: alloc::sync::Arc<crate::rwsem::RwSem>,
}

/// 一个容器的宿主：转给 Pod 的任务宿主，另外
/// - 控制面的卷：不是第一个容器时路径前面加 `/.ak-ctr/<容器名>`，控制面按这个容器的挂载点找卷；
/// - 标准输入只给第一个容器（别的读到结束）；
/// - 输出不实时送 OUT，攒一段用 `CTR what=log` 送（控制面按容器分开记）；
/// - 编排的一方要它停（sidecar 在主容器结束后）时 `cancelled` 报原因。
struct CtrHost {
    sh: *mut Shared,
    name: String,
    kind: Kind,
    primary: bool,
    sent: usize,
    last_log: u64,
    stop: Option<String>,
    grace_ms: u64,
    /// 控制面因为探针失败要停这个容器（`KILLCTR`）时给的宽限期：这一次运行用它代替 Pod 的
    kill_grace_ms: Option<u64>,
}

impl CtrHost {
    fn shared(&self) -> &mut Shared {
        unsafe { &mut *self.sh }
    }
    fn real(&self) -> &mut dyn Host {
        unsafe { &mut *self.shared().real }
    }
    /// 独占任务宿主做一次要等回答的调用
    fn exclusive<R>(&mut self, f: impl FnOnce(&mut dyn Host) -> R) -> R {
        let sh = self.shared();
        while sh.busy > 0 {
            let s = sh.rt.seq();
            sh.rt.unlock();
            sh.rt.wait(s, 5);
            sh.rt.lock();
        }
        sh.busy += 1;
        let r = f(self.real());
        let sh = self.shared();
        sh.busy -= 1;
        sh.rt.notify();
        r
    }
    fn send_log(&mut self, out: &str, force: bool) {
        if out.len() <= self.sent {
            // 新的一次运行从头开始
            if out.len() < self.sent {
                self.sent = 0;
            }
            if out.len() <= self.sent {
                return;
            }
        }
        let now = crate::clock::millis();
        if !force && out.len() - self.sent < LOG_BATCH && now < self.last_log + LOG_MS {
            return;
        }
        let name = self.name.clone();
        self.real().ctr_report(&name, "log", &out[self.sent..]);
        self.sent = out.len();
        self.last_log = now;
    }
}

impl Host for CtrHost {
    fn call(&mut self, tool: Tool, mut args: Vec<Value>) -> Result<Option<Value>, String> {
        if tool == Tool::Stdin && !self.primary {
            return Ok(None);
        }
        if !self.primary
            && matches!(
                tool,
                Tool::FileGet | Tool::FilePut | Tool::FileDel | Tool::Files
            )
        {
            if let Some(Value::Str(p)) = args.first_mut() {
                *p = format!("/.ak-ctr/{}{p}", self.name);
            }
        }
        self.exclusive(|h| h.call(tool, args))
    }
    fn tick(&mut self) {
        if self.shared().busy == 0 {
            self.real().tick();
        }
    }
    fn cancelled(&self) -> Option<String> {
        self.real().cancelled().or_else(|| self.stop.clone())
    }
    fn cancel_grace_ms(&self) -> Option<u64> {
        if self.real().cancelled().is_some() {
            return self.real().cancel_grace_ms();
        }
        Some(self.kill_grace_ms.unwrap_or(self.grace_ms))
    }
    fn pod_ip(&self) -> Option<String> {
        self.real().pod_ip()
    }
    fn service_endpoint(&mut self, ip: &str, port: u16, udp: bool) -> Result<String, String> {
        self.exclusive(|h| h.service_endpoint(ip, port, udp))
    }
    fn dns(&mut self, query: &[u8], tcp: bool, upstream: bool) -> Result<Vec<u8>, String> {
        self.exclusive(|h| h.dns(query, tcp, upstream))
    }
    fn take_invoke(&mut self) -> Option<Invoke> {
        // 转给 Pod 端口的请求：哪个容器取走都一样（连的是 Pod 网络命名空间里的端口）；init 容器不取
        if self.kind == Kind::Init {
            return None;
        }
        self.real().take_invoke()
    }
    fn invoked(&mut self, call: u64, code: u16, body: &str) {
        self.real().invoked(call, code, body);
    }
    fn flush(&mut self, out: &str) {
        self.send_log(out, false);
    }
    fn image(&mut self, digest: &str, off: u64) -> Result<(u64, Vec<u8>), String> {
        self.exclusive(|h| h.image(digest, off))
    }
    fn egress_policy(&self) -> Option<String> {
        self.real().egress_policy()
    }
    fn egress(
        &mut self,
        op: &str,
        conn: u64,
        data: &[u8],
        wait_ms: u64,
    ) -> Result<Vec<u8>, String> {
        self.exclusive(|h| h.egress(op, conn, data, wait_ms))
    }
    fn ctr_report(&mut self, ctr: &str, what: &str, text: &str) {
        self.real().ctr_report(ctr, what, text);
    }
}

struct Ctr {
    def: Def,
    host: CtrHost,
    st: St,
    /// 线程还在跑
    running: bool,
    /// 线程跑完的结果（编排的一方取走）
    exec: Option<Exec>,
    restarts: u32,
    streak: u32,
    started: u64,
    /// 等着重启：到这个时刻（毫秒）再起
    next_start: u64,
    /// 上一次结束：(退出码, 原因, 说明)
    last: Option<(i32, String, String)>,
    fuel: u64,
    /// 最后一次运行的输出（第一个容器的作为 Pod 的输出）
    out: String,
}

struct SendPtr(*mut Shared, *mut Ctr);
unsafe impl Send for SendPtr {}

/// 状态报告的一行：`S state= restarts= …`
fn report(c: &mut Ctr, state: &str, reason: &str, code: Option<i32>, msg: &str) {
    let mut l = Line::new("S")
        .kv("state", state)
        .num("restarts", c.restarts as u64)
        .kv("kind", c.def.kind.name());
    if !reason.is_empty() {
        l = l.kv("reason", reason);
    }
    if let Some(code) = code {
        l = l.kv("code", &code.to_string());
    }
    if let Some((lc, lr, _)) = &c.last {
        l = l.kv("lcode", &lc.to_string()).kv("lreason", lr);
    }
    if !msg.is_empty() {
        l = l.text("msg", msg);
    }
    let text = l.finish();
    let name = c.def.name.clone();
    c.host.real().ctr_report(&name, "state", text.trim_end());
}

fn start(sh: *mut Shared, c: &mut Ctr, caps: &[String], fuel: u64, max_out: usize) {
    if c.started != 0 {
        c.restarts += 1;
    }
    c.st = St::Running;
    c.running = true;
    c.started = crate::clock::millis().max(1);
    c.host.stop = None;
    c.host.kill_grace_ms = None;
    report(c, "running", "", None, "");
    let caps: Vec<String> = caps.to_vec();
    let ptr = SendPtr(sh, c as *mut Ctr);
    let prio = crate::sched::current_prio();
    crate::sched::spawn(&format!("ctr-{}", c.def.name), prio, None, move || {
        let ptr = ptr;
        let (sh, cp) = (ptr.0, ptr.1);
        let rt = unsafe { (*sh).rt };
        rt.lock();
        let c = unsafe { &mut *cp };
        let caps_ref: Vec<&str> = caps.iter().map(String::as_str).collect();
        let spec = ProcSpec {
            elf: &[],
            argv: c.def.argv.clone(),
            env: &c.def.env,
            caps: &caps_ref,
            fuel,
            mem: c.def.mem,
            mounts: &c.def.local,
            uid: c.def.uid,
            gid: c.def.gid,
            max_out,
            rt: Some(rt),
            image: Some(c.def.img.clone()),
        };
        let opts = CtrOpts {
            nat: false,
            drain: false,
            unix: unsafe { &mut (*sh).unix },
            name: c.def.name.clone(),
            lock: Some(unsafe { (*sh).lock.clone() }),
        };
        let img = c.def.img.clone();
        let r = run_ctr(&spec, &img, &mut c.host, &opts).unwrap_or_else(|e| Exec {
            result: Err(e),
            out: String::new(),
            fuel_used: 0,
            stack: vec![Value::Int(128)],
        });
        c.exec = Some(r);
        c.running = false;
        // 放开锁以后不再碰容器：编排的一方等到所有线程都结束才释放
        rt.notify();
        rt.unlock();
    });
}

fn code_of(e: &Exec) -> i32 {
    match e.stack.first() {
        Some(Value::Int(c)) => *c as i32,
        _ if e.result.is_ok() => 0,
        _ => 1,
    }
}

fn def_of(c: &CtrRun) -> Def {
    Def {
        kind: match c.kind.as_str() {
            "init" => Kind::Init,
            "sidecar" => Kind::Sidecar,
            _ => Kind::Main,
        },
        name: c.name.clone(),
        argv: c.argv.clone(),
        env: c.env.clone(),
        local: c.local.clone(),
        uid: c.uid,
        gid: c.gid,
        mem: c.mem,
        img: c.img.clone(),
    }
}

/// 跑一个多容器的 Pod（调用时拿着大锁，返回时也拿着）
pub fn run(spec: &ProcSpec, img: &ImageRun, host: &mut dyn Host) -> Result<Exec, String> {
    let rt: &'static dyn Runtime = match spec.rt {
        Some(rt) => rt,
        None => {
            FALLBACK.lock();
            &FALLBACK
        }
    };
    let real: *mut (dyn Host + '_) = host;
    // 生命周期只是借用检查的事：所有容器的线程都在这个函数返回之前结束
    let real: *mut (dyn Host + 'static) = unsafe { core::mem::transmute(real) };
    let mut shared = Box::new(Shared {
        real,
        rt,
        busy: 0,
        unix: Default::default(),
        lock: alloc::sync::Arc::new(crate::rwsem::RwSem::new()),
    });
    let sh: *mut Shared = &mut *shared;
    let policy = match img.restart.as_str() {
        "OnFailure" | "Never" => img.restart.clone(),
        _ => "Always".to_string(),
    };
    let grace_ms = img.grace.map(|g| g * 1000).unwrap_or(DEFAULT_GRACE_MS);
    let mut primary_img = img.clone();
    primary_img.more.clear();
    let primary = Def {
        kind: Kind::Main,
        name: if img.name.is_empty() {
            "app".into()
        } else {
            img.name.clone()
        },
        argv: spec.argv.clone(),
        env: spec.env.clone(),
        local: spec.mounts.to_vec(),
        uid: spec.uid,
        gid: spec.gid,
        mem: spec.mem,
        img: primary_img,
    };
    // 顺序：init 容器（含 sidecar）按写的顺序，然后第一个容器，然后其余的主容器
    let mut defs: Vec<Def> = img
        .more
        .iter()
        .filter(|c| c.kind == "init" || c.kind == "sidecar")
        .map(def_of)
        .collect();
    let primary_idx = defs.len();
    defs.push(primary);
    defs.extend(
        img.more
            .iter()
            .filter(|c| c.kind != "init" && c.kind != "sidecar")
            .map(def_of),
    );
    // Pod 级的 requests.memory 和 QoS（交换区的份额、oom_score_adj）每个容器都一样
    for d in defs.iter_mut() {
        d.img.mem_req = img.mem_req;
        d.img.qos = img.qos.clone();
    }
    let mut ctrs: Vec<Box<Ctr>> = defs
        .into_iter()
        .enumerate()
        .map(|(i, def)| {
            Box::new(Ctr {
                host: CtrHost {
                    sh,
                    name: def.name.clone(),
                    kind: def.kind,
                    primary: i == primary_idx,
                    sent: 0,
                    last_log: 0,
                    stop: None,
                    grace_ms,
                    kill_grace_ms: None,
                },
                def,
                st: St::Waiting,
                running: false,
                exec: None,
                restarts: 0,
                streak: 0,
                started: 0,
                next_start: 0,
                last: None,
                fuel: 0,
                out: String::new(),
            })
        })
        .collect();
    let caps: Vec<String> = spec.caps.iter().map(|c| c.to_string()).collect();
    // 节点磁盘上的卷的根目录（第一个容器的由 agent 建好了）
    for c in &ctrs {
        for m in &c.def.local {
            let mode = if m.prefix.starts_with("/local-path/") {
                0o777
            } else {
                0o755
            };
            let _ = crate::vfs::mkdir(&m.prefix, mode, Cred::ROOT, true);
        }
    }
    let pod_ip = host
        .pod_ip()
        .and_then(|s| ak_proto::dns::parse_ipv4(&s))
        .map(|a| <[u8; 4]>::from(a));
    if let Some(ip) = pod_ip {
        crate::nat::set_policy(ip, host.egress_policy());
    }
    let names: Vec<String> = ctrs
        .iter()
        .map(|c| format!("{} ({})", c.def.name, c.def.kind.name()))
        .collect();
    crate::println!(
        "[pod] {} containers: {}; restartPolicy {policy}",
        ctrs.len(),
        names.join(", ")
    );
    for c in ctrs.iter_mut() {
        let why = if c.def.kind == Kind::Main && primary_idx > 0 {
            "PodInitializing"
        } else {
            "ContainerCreating"
        };
        report(c, "waiting", why, None, "");
    }
    // 编排
    let mut init_next = 0usize;
    let mut mains_started = false;
    // init 容器失败、不再重启：(容器名, 退出码, 说明)
    let mut init_failed: Option<(String, i32, String)> = None;
    let mut finishing = false;
    let mut last_tick = 0u64;
    loop {
        let now = crate::clock::millis();
        let cancelled = host_cancelled(sh);
        // 结束了的容器
        for c in ctrs.iter_mut() {
            let Some(e) = c.exec.take() else { continue };
            let code = code_of(&e);
            c.fuel += e.fuel_used;
            c.host.send_log(&e.out, true);
            c.host.sent = 0;
            let msg = e.result.as_ref().err().cloned().unwrap_or_default();
            let reason = if code == 0 {
                "Completed"
            } else if msg.contains("OOMKilled") {
                "OOMKilled"
            } else {
                "Error"
            };
            c.out = e.out;
            c.last = Some((code, reason.into(), msg.clone()));
            let ran = now.saturating_sub(c.started);
            let restart = cancelled.is_none()
                && !finishing
                && init_failed.is_none()
                && match c.def.kind {
                    Kind::Init => code != 0 && policy != "Never",
                    Kind::Sidecar => true,
                    Kind::Main => policy == "Always" || (policy == "OnFailure" && code != 0),
                };
            crate::println!(
                "[pod] container {} ({}) exited with code {code}{}",
                c.def.name,
                c.def.kind.name(),
                if restart { "; restarting" } else { "" }
            );
            if restart {
                if ran >= BACKOFF_RESET_MS {
                    c.streak = 0;
                }
                let wait = (BACKOFF_START_MS << c.streak.min(10)).min(BACKOFF_MAX_MS);
                c.streak += 1;
                c.next_start = now + wait;
                c.st = St::Waiting;
                report(
                    c,
                    "waiting",
                    "CrashLoopBackOff",
                    None,
                    &format!(
                        "back-off {}s restarting failed container={}",
                        wait / 1000,
                        c.def.name
                    ),
                );
            } else {
                c.st = St::Done;
                report(c, "terminated", reason, Some(code), &msg);
                if c.def.kind == Kind::Init && code != 0 && init_failed.is_none() {
                    init_failed = Some((c.def.name.clone(), code, msg));
                }
            }
        }
        // 控制面要停掉的容器（liveness / startup 探针失败）：停这一次运行，结束后按重启策略重启
        while let Some((name, why, grace)) = unsafe { (*(*sh).real).take_ctr_kill() } {
            match ctrs.iter_mut().find(|c| c.def.name == name) {
                Some(c) if c.running && c.host.stop.is_none() => {
                    crate::println!("[pod] stopping container {name}: {why}");
                    c.host.kill_grace_ms = Some(grace.saturating_mul(1000));
                    c.host.stop = Some(why);
                }
                _ => crate::println!("[pod] KILLCTR for container {name}, which is not running"),
            }
        }
        let running = ctrs.iter().filter(|c| c.running).count();
        if cancelled.is_some() || init_failed.is_some() || finishing {
            // 不再起新的；还在跑的 sidecar 叫它停（CANCEL 时每个容器自己看到）
            if running == 0 {
                break;
            }
        } else {
            // init 容器：一个跑完（成功）再起下一个；sidecar 起来就算好了，接着往下
            while init_next < primary_idx {
                let c = &mut ctrs[init_next];
                match (c.def.kind, c.st) {
                    (Kind::Sidecar, St::Running) => init_next += 1,
                    (Kind::Init, St::Done) => init_next += 1,
                    (_, St::Waiting) if !c.running && now >= c.next_start => {
                        start(sh, c, &caps, spec.fuel, spec.max_out);
                        if c.def.kind != Kind::Sidecar {
                            break;
                        }
                    }
                    _ => break,
                }
            }
            if init_next >= primary_idx && !mains_started {
                mains_started = true;
                for c in ctrs[primary_idx..].iter_mut() {
                    start(sh, c, &caps, spec.fuel, spec.max_out);
                }
            }
            // 到点的重启（主容器、已经起过的 sidecar）
            for (i, c) in ctrs.iter_mut().enumerate() {
                let eligible = (i >= primary_idx && mains_started)
                    || (c.def.kind == Kind::Sidecar && i < init_next);
                if eligible
                    && c.st == St::Waiting
                    && !c.running
                    && c.started != 0
                    && now >= c.next_start
                {
                    start(sh, c, &caps, spec.fuel, spec.max_out);
                }
            }
            // 主容器都结束了、不再重启：sidecar 收到 SIGTERM（宽限期是 Pod 的）
            if mains_started && ctrs[primary_idx..].iter().all(|c| c.st == St::Done) {
                finishing = true;
            }
        }
        if finishing || init_failed.is_some() {
            for c in ctrs.iter_mut() {
                if c.running && c.host.stop.is_none() {
                    c.host.stop = Some(if init_failed.is_some() {
                        "an init container failed".into()
                    } else {
                        "the main containers finished".into()
                    });
                }
            }
        }
        // 没有容器在跑（init 容器等着重启时）也要心跳、看 CANCEL
        if now >= last_tick + 100 && unsafe { (*sh).busy } == 0 {
            last_tick = now;
            unsafe { (*(*sh).real).tick() };
        }
        let s = rt.seq();
        rt.unlock();
        rt.wait(s, POLL_MS);
        rt.lock();
    }
    let h = unsafe { &mut *(*sh).real };
    while let Some(inv) = h.take_invoke() {
        h.invoked(inv.call, 503, "the pod's containers exited\n");
    }
    if let Some(ip) = pod_ip {
        crate::nat::set_policy(ip, None);
    }
    let fuel: u64 = ctrs.iter().map(|c| c.fuel).sum();
    let out = core::mem::take(&mut ctrs[primary_idx].out);
    let cancelled = host_cancelled(sh);
    let (result, code) = if let Some((n, c, m)) = init_failed {
        (Err(format!("init container {n} failed: {m}")), c)
    } else {
        let bad = ctrs[primary_idx..]
            .iter()
            .find_map(|c| c.last.as_ref().filter(|l| l.0 != 0).map(|l| (c, l)));
        match (bad, cancelled) {
            (Some((c, l)), _) => (Err(format!("container {}: {}", c.def.name, l.2)), l.0),
            (None, Some(why)) if ctrs[primary_idx..].iter().any(|c| c.last.is_none()) => {
                (Err(why), 137)
            }
            (None, _) => (Ok(()), 0),
        }
    };
    crate::println!("[pod] the pod's containers finished: exit code {code}");
    if spec.rt.is_none() {
        FALLBACK.unlock();
    }
    drop(ctrs);
    drop(shared);
    Ok(Exec {
        result,
        out,
        fuel_used: fuel,
        stack: vec![Value::Int(code as i64)],
    })
}

fn host_cancelled(sh: *mut Shared) -> Option<String> {
    unsafe { (*(*sh).real).cancelled() }
}
