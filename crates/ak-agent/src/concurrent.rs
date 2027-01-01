//! 并发模式：一个节点同时跑多个任务。
//!
//! [`serve`] 把 agent、链路和平台放到堆上，由一把大锁（[`Runtime::lock`]）保护，然后：
//!
//! - 调用它的线程变成**分发线程**：拿着锁处理控制面的消息（注册、心跳、Hook、服务型 Pod 的请求），
//!   没事做就放锁睡到下一个事件（新消息、设备中断、任务结束，最多 [`Runtime::poll_ms`] 毫秒）；
//! - 每个 RUN 起一个**任务线程**（[`Runtime::spawn`]，优先级来自 RUN 的 `prio=`）：拿锁做准备
//!   （task.start Hook、编译、拍一份服务型 Pod 列表的快照），然后**放开锁执行程序**，只在调工具、
//!   每 [`TICK_MS`] 毫秒的 tick、有新输出要实时送出时拿锁（见 [`Released`]）。所以几个 CPU 密集的
//!   任务真正并行，等控制面回答 / 等网络 / `sleep` 的任务不占 CPU；
//! - 链路上收到的消息由拿着锁的那个线程分拣（`Io::pump`）：发给某个任务的进它的信箱，其余的给分发线程；
//! - 同时跑的普通任务不超过任务槽数（[`Agent::slots`]），多出来的 RUN 排队，有空槽再开始。
//!
//! 共享状态的引用（kv、Hook、链路、平台）只在拿着锁时使用：任务线程里的 `TaskHost` 由裸指针构造，
//! 锁外执行程序时不碰它们。L2 沙箱的每个槽（一个 guest）同时给一个任务用，同一个命名空间的任务可以加入在跑的
//! 多 vCPU guest（[`Isolator::split_for`]），都用着时别的 L2 任务等着。
use super::*;
use alloc::boxed::Box;

/// `sleep` 每次最多睡这么久再看一眼信箱（CANCEL 会叫醒它，这只是兜底）
pub(crate) const SLEEP_SLICE_MS: u64 = 1000;
/// 锁外跑程序时，至少隔这么久才拿锁做一次 tick（看 CANCEL / STOP / STREAM）
pub(crate) const TICK_MS: u64 = 10;

/// 一个要在任务线程里跑的 RUN（从 RUN 消息里解析好的全部参数）。
pub(crate) struct Job {
    pub id: u64,
    pub fuel: u64,
    pub caps: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub iso: Option<String>,
    pub src: String,
    pub mem: usize,
    pub run: u64,
    pub local: Vec<LocalMount>,
    pub egress: Option<String>,
    pub stream: bool,
    pub prio: u8,
    /// 治理和可靠性设置（预算、批准、检查点和从哪个检查点接着跑）
    pub opts: TaskOpts,
    /// 用户态程序（RUN 的 `bin=` 和 `args=`）；None 是 AgentScript 程序
    pub bin: Option<(String, Vec<String>)>,
    /// Pod 的身份（securityContext.runAsUser / runAsGroup）
    pub uid: u32,
    pub gid: u32,
    /// Pod 自己的地址（RUN 的 `podip=` / `podip6=`）：任务跑的时候有自己的网络命名空间
    pub ip4: Option<String>,
    pub ip6: Option<String>,
    /// OCI 镜像的容器（RUN 的 `img=`）
    pub img: Option<crate::ImageRun>,
    /// CPU 份额：`requests.cpu` / `limits.cpu`（毫核，RUN 的 `cpu=` / `cpulim=`，0 是没写）
    pub cpu_req: u64,
    pub cpu_lim: u64,
}

/// 起任务线程的办法（类型擦掉了的 `Node<L, P>` 地址和对应的函数）。
#[derive(Clone, Copy)]
pub(crate) struct Spawner {
    pub(crate) addr: usize,
    f: fn(usize, &'static dyn Runtime, Job) -> bool,
    /// 节点上的隔离运行时（用着的时候 `Agent::isolator` 是 None，任务要等）
    iso: Option<&'static str>,
    /// 起服务型 Pod 的请求线程（svcpar.rs）
    pub(crate) svc: fn(usize, &'static dyn Runtime, crate::svcpar::Work) -> bool,
}

pub(crate) struct Node<L, P> {
    pub(crate) agent: Agent,
    pub(crate) link: L,
    pub(crate) plat: P,
}

/// 并发模式的主循环：调用的线程成为分发线程，不返回。`agent.slots` 由调用方设好（默认 1）。
pub fn serve<L: Link + 'static, P: Platform + 'static>(
    mut agent: Agent,
    link: L,
    plat: P,
    rt: &'static dyn Runtime,
) -> ! {
    agent.rt = Some(rt);
    agent.io.routed = true;
    agent.io.rt = Some(rt);
    let iso = agent.isolator.as_ref().map(|i| i.kind());
    agent.iso_any_cpu = agent.isolator.as_ref().is_some_and(|i| i.any_cpu());
    let p: *mut Node<L, P> = Box::leak(Box::new(Node { agent, link, plat }));
    unsafe {
        (*p).agent.spawner = Some(Spawner {
            addr: p as usize,
            f: spawn_worker::<L, P>,
            iso,
            svc: crate::svcpar::spawn::<L, P>,
        });
    }
    loop {
        rt.lock();
        let seen = rt.seq();
        // SAFETY: Node 泄漏在堆上、地址不变；拿着大锁时只有这个线程访问它
        let busy = unsafe { (*p).agent.poll_once(&mut (*p).link, &mut (*p).plat) };
        if !busy {
            unsafe { (*p).plat.poll_io() };
        }
        rt.unlock();
        if !busy {
            rt.wait(seen, rt.poll_ms());
        }
    }
}

impl Agent {
    /// 分发线程收到 RUN（并发模式）：登记、开信箱、起任务线程。
    pub(crate) fn start_job(&mut self, job: Job, plat: &mut dyn Platform) {
        if self.running.contains(&job.id) {
            return;
        }
        let (Some(sp), Some(rt)) = (self.spawner, self.rt) else {
            return;
        };
        let id = job.id;
        self.running.push(id);
        self.io.mail.entry(id).or_default();
        if job.img.is_some() {
            self.io.images.insert(id);
        }
        if !(sp.f)(sp.addr, rt, job) {
            self.running.retain(|&r| r != id);
            self.io.mail.remove(&id);
            self.io.images.remove(&id);
            plat.console(&format!("[agent] task {id}: cannot start a task thread\n"));
        }
    }
}

fn spawn_worker<L: Link + 'static, P: Platform + 'static>(
    addr: usize,
    rt: &'static dyn Runtime,
    job: Job,
) -> bool {
    let name = format!("task-{}", job.id);
    // 隔离运行时的任务绑在启动处理器上，除非运行时能在任何 CPU 上跑（AMD 的 L2）
    // SAFETY: 分发线程拿着大锁调这里（见 start_job）
    let any = unsafe {
        let p = addr as *const Node<L, P>;
        (*p).agent.isolator.as_ref().is_some_and(|i| i.any_cpu()) || (*p).agent.iso_any_cpu
    };
    let (prio, boot) = (job.prio, job.iso.is_some() && !any);
    rt.spawn(
        &name,
        prio,
        boot,
        Box::new(move || worker::<L, P>(addr, rt, job)),
    )
}

/// 任务线程：准备、锁外执行、发 RESULT、让出任务槽。
fn worker<L: Link + 'static, P: Platform + 'static>(
    addr: usize,
    rt: &'static dyn Runtime,
    job: Job,
) {
    let p = addr as *mut Node<L, P>;
    // 这个线程（和它起的线程）按 Pod 的 requests.cpu / limits.cpu 分 CPU 时间
    rt.cpu_share(job.id, job.cpu_req, job.cpu_lim);
    rt.lock();
    // SAFETY: 见 serve；run_job 进出时都拿着锁
    unsafe {
        (*p).agent
            .io
            .pod_mem_begin(job.id, &job.env, job.mem as u64);
        // Pod 的网络命名空间：任务跑的时候在，跑完就拆
        if let Some(ip) = &job.ip4 {
            (*p).plat.netns_up(ip, job.ip6.as_deref().unwrap_or(""));
        }
        let exec = run_job(p, rt, &job);
        if let Some(ip) = &job.ip4 {
            (*p).plat.netns_down(ip);
        }
        (*p).agent.task_run = job.run;
        if job.bin.is_some() {
            (*p).agent.last_exit = Some(exit_code(&exec));
        }
        let scope = scope_of(job.id, &job.env);
        (*p).agent
            .finish_task(job.id, exec, Some(&scope), &mut (*p).link, &mut (*p).plat);
        (*p).agent.running.retain(|&r| r != job.id);
        (*p).agent.io.mail.remove(&job.id);
        (*p).agent.io.images.remove(&job.id);
    }
    rt.notify();
    rt.unlock();
}

/// 拿着锁进来、拿着锁返回；中间执行程序时放锁。
unsafe fn run_job<L: Link + 'static, P: Platform + 'static>(
    p: *mut Node<L, P>,
    rt: &'static dyn Runtime,
    job: &Job,
) -> Exec {
    let id = job.id;
    (*p).plat.console(&format!(
        "[agent] task {id}: start (fuel={}, caps={}{}, prio={})\n",
        job.fuel,
        job.caps.join(","),
        job.iso
            .as_deref()
            .map(|i| match crate::pod_vcpus(job.cpu_req, job.cpu_lim) {
                0 => format!(", runtime={i}"),
                n => format!(", runtime={i}, vcpus={n}"),
            })
            .unwrap_or_default(),
        job.prio
    ));
    // 隔离运行时：节点上有但正被别的任务用着时等它（被取消就不等了）
    let mut iso: Option<Box<dyn Isolator>> = None;
    // 用的是运行时分出来的句柄（另一个槽）：用完扔掉，不还回去
    let mut split = false;
    if let Some(kind) = job.iso.as_deref() {
        loop {
            match (*p).agent.isolator.take() {
                Some(mut i) if i.kind() == kind => {
                    (*p).agent.iso_any_cpu = i.any_cpu();
                    // 同一个命名空间的任务可以共用一个多 vCPU 的 L2 guest（没有空槽时）
                    let ns = job
                        .env
                        .get("POD_NAMESPACE")
                        .map(String::as_str)
                        .unwrap_or("default");
                    if let Some(h) = i.split_for(ns) {
                        (*p).agent.isolator = Some(i);
                        iso = Some(h);
                        split = true;
                        break;
                    } else if !i.shared() {
                        iso = Some(i);
                        break;
                    }
                    // 句柄都发出去了：运行时留在原地，等有任务还回来或者能加入别的任务的实例时再要
                    (*p).agent.isolator = Some(i);
                }
                Some(other) => {
                    (*p).agent.isolator = Some(other);
                    return failed(format!("runtime {kind} is not available on this node"));
                }
                None => {
                    let has = (*p).agent.spawner.and_then(|s| s.iso) == Some(kind);
                    if !has {
                        return failed(format!("runtime {kind} is not available on this node"));
                    }
                }
            }
            // 等运行时空出来（被取消就不等了）
            let cancel = (*p)
                .agent
                .io
                .mail
                .get(&id)
                .is_some_and(|q| q.iter().any(|l| l.starts_with("CANCEL ")));
            if cancel {
                return failed(CANCELLED.into());
            }
            let seen = rt.seq();
            rt.unlock();
            rt.wait(seen, 20);
            rt.lock();
            (*p).agent.io.pump(&mut (*p).link);
        }
    }
    let give_back = move |iso: Option<Box<dyn Isolator>>| {
        if iso.is_some() && !split {
            (*p).agent.isolator = iso;
        }
    };
    let caps_ref: Vec<&str> = job.caps.iter().map(String::as_str).collect();
    let name = (*p).agent.info.name.clone();
    let scope = scope_of(id, &job.env);
    let ctx = vec![Value::Int(id as i64), Value::Str(job.src.clone())];
    let ev = with(
        event_of(HookPoint::TaskStart, &name, Some(&scope), &ctx),
        &[
            ("program", Value::str(&job.src)),
            (
                "caps",
                Value::list(job.caps.iter().map(|c| Value::str(c)).collect()),
            ),
        ],
    );
    let mut opts = job.opts.clone();
    if job.bin.is_some() || job.iso.is_some() && !iso.as_ref().is_some_and(|i| i.checkpoints()) {
        // 用户态程序不做检查点（进程的状态拿不出来）；隔离运行时能做时（L2 沙箱：guest 里的虚拟机自己序列化）照常做
        opts.ckpt = false;
        opts.resume = None;
    }
    let start = (*p).agent.fire_in(
        HookPoint::TaskStart,
        ctx,
        ev,
        Some(&scope),
        &mut (*p).link,
        &mut (*p).plat,
    );
    if let Decision::Deny(hid) | Decision::Approval(hid, _) = start {
        give_back(iso);
        return failed(format!("denied by hook #{hid} at task.start"));
    }
    // 用户态程序不编译 AgentScript
    let prog = match &job.bin {
        Some(_) => None,
        None => match ak_vm::compile(&job.src, &caps_ref) {
            Ok(prog) => Some(prog),
            Err(e) => {
                give_back(iso);
                return failed(format!("compile: {e}"));
            }
        },
    };
    let lim = Limits {
        fuel: job.fuel,
        max_mem: job.mem,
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
    // 这些在任务跑着的时候分发线程可能会改：拍一份快照
    let hello = (*p).agent.hello_busy(Some(id));
    let local: Vec<Server> = (*p).agent.servers.clone();
    let pod_ip = (*p).agent.pod_ip.clone();
    let node_ip = (*p).agent.info.ip.is_some();
    let cluster_dns = (*p).agent.cluster_dns;
    let done = (*p).agent.tasks_done;
    let nhooks = (*p).agent.hooks.len() as u64;
    let mut host = TaskHost {
        hello: &hello,
        mounts: &job.local,
        task: id,
        local: &local,
        pod_ip: pod_ip.as_deref(),
        depth: 0,
        node_ip,
        cluster_dns,
        egress: job.egress.as_deref(),
        env: &job.env,
        last_hb: &mut (*p).agent.last_hb,
        done,
        nhooks,
        node: &name,
        kv: &mut (*p).agent.kv,
        hooks: &mut (*p).agent.hooks,
        io: &mut (*p).agent.io,
        link: &mut (*p).link,
        plat: &mut (*p).plat,
        cancelled: false,
        grace_ms: None,
        stopped: false,
        stream: job.stream,
        sent: 0,
        rt: Some(rt),
        accept: false,
        opts,
        caps: &job.caps,
        src: &job.src,
        uid: job.uid,
        gid: job.gid,
        own4: job.ip4.as_deref(),
        own6: job.ip6.as_deref(),
        image: job.img.is_some(),
        invokes: alloc::collections::VecDeque::new(),
        ctr_kills: alloc::collections::VecDeque::new(),
        lanes: Default::default(),
    };
    // 节点磁盘上的卷的根目录：hostPath（DirectoryOrCreate）0755，local-path 卷 0777，都属于 root
    host.plat.fs_cred(0, 0);
    for m in &job.local {
        let mode = if m.prefix.starts_with("/local-path/") {
            0o777
        } else {
            0o755
        };
        let _ = host.plat.disk_mkdir(&m.prefix, mode);
    }
    let exec = match (&job.bin, prog, iso.as_mut()) {
        // 用户态程序：运行时执行用户代码时放开大锁（见 `ProcSpec::rt`），系统调用拿着锁处理
        (Some((path, args)), _, _) => run_binary(
            (*p).agent.procs.as_deref(),
            &mut host,
            path,
            args.clone(),
            &caps_ref,
            &lim,
            job.img.clone(),
        ),
        (None, _, Some(i)) => {
            // 隔离运行时按 Pod 的 CPU 定 guest 的 vCPU 数（L2：limits.cpu / requests.cpu 向上取整）
            i.want_vcpus(crate::pod_vcpus(job.cpu_req, job.cpu_lim));
            // 检查点交给运行时：guest 开始时经 take_resume 拿走
            host.opts.resume = resume.clone();
            rt.unlock();
            let r = i.run(&job.src, &caps_ref, &lim, &mut Released::new(&mut host, rt));
            rt.lock();
            r.unwrap_or_else(|e| failed(format!("runtime {}: {e}", i.kind())))
        }
        (None, Some(prog), None) => run_vm(&prog, &lim, &mut host, resume.as_deref()),
        (None, None, None) => failed("nothing to run".into()),
    };
    // 预支了没用完的工具配额还给控制面（在 RESULT 之前）
    host.quota_return();
    drop(host);
    give_back(iso);
    exec
}

/// 拿着锁调用：放开锁执行程序，工具调用和 tick 时再拿锁；返回时又拿着锁。
pub(crate) fn run_unlocked(
    prog: &Program,
    lim: &Limits,
    host: &mut TaskHost<'_>,
    rt: &'static dyn Runtime,
) -> Exec {
    rt.unlock();
    let e = ak_vm::run(prog, Vec::new(), lim, &mut Released::new(host, rt));
    rt.lock();
    e
}

/// 拿着锁调用：放开锁跑 `par` 的一条线，返回时又拿着锁（见 lanes.rs）。
pub(crate) fn run_lane_unlocked(
    p: &Program,
    lane: &ak_vm::Lane,
    lim: &Limits,
    host: &mut TaskHost<'_>,
    rt: &'static dyn Runtime,
) -> ak_vm::LaneOut {
    rt.unlock();
    let o = ak_vm::run_lane(p, lane, lim, &mut Released::new(host, rt));
    rt.lock();
    o
}

/// 在大锁外执行程序时给虚拟机的宿主：每个回调拿锁再交给真正的 `TaskHost`。
pub(crate) struct Released<'h, 'a> {
    host: &'h mut TaskHost<'a>,
    rt: &'static dyn Runtime,
    next_tick: u64,
    /// 虚拟机在锁外报的内存用量：下次拿锁（工具调用、tick）时交给 `TaskHost`
    mem: Option<ak_vm::MemUsage>,
}

impl<'h, 'a> Released<'h, 'a> {
    pub(crate) fn new(host: &'h mut TaskHost<'a>, rt: &'static dyn Runtime) -> Self {
        Released {
            host,
            rt,
            next_tick: 0,
            mem: None,
        }
    }
}

impl Host for Released<'_, '_> {
    fn call(&mut self, t: Tool, args: Vec<Value>) -> Result<Option<Value>, String> {
        self.rt.lock();
        if let Some(u) = self.mem.take() {
            self.host.mem_usage(u);
        }
        let r = self.host.call(t, args);
        self.rt.unlock();
        r
    }
    fn tick(&mut self) {
        // 每 4096 条指令一次太频繁了（几个任务会抢锁）：隔 TICK_MS 才真正看一眼
        let now = self.rt.now_ms();
        if now < self.next_tick {
            return;
        }
        self.next_tick = now + TICK_MS;
        self.rt.lock();
        if let Some(u) = self.mem.take() {
            self.host.mem_usage(u);
        }
        self.host.tick();
        self.rt.unlock();
    }
    fn cancelled(&self) -> Option<String> {
        self.host.cancelled()
    }
    fn cancel_grace_ms(&self) -> Option<u64> {
        self.host.cancel_grace_ms()
    }
    fn pod_ip(&self) -> Option<String> {
        self.host.pod_ip()
    }
    fn egress_policy(&self) -> Option<String> {
        self.host.egress_policy()
    }
    fn take_invoke(&mut self) -> Option<ak_vm::Invoke> {
        self.rt.lock();
        let r = self.host.take_invoke();
        self.rt.unlock();
        r
    }
    fn take_ctr_kill(&mut self) -> Option<(String, String, u64)> {
        self.rt.lock();
        let r = self.host.take_ctr_kill();
        self.rt.unlock();
        r
    }
    fn invoked(&mut self, call: u64, code: u16, body: &str) {
        self.rt.lock();
        self.host.invoked(call, code, body);
        self.rt.unlock();
    }
    fn service_endpoint(&mut self, ip: &str, port: u16, udp: bool) -> Result<String, String> {
        self.rt.lock();
        let r = self.host.service_endpoint(ip, port, udp);
        self.rt.unlock();
        r
    }
    fn dns(&mut self, query: &[u8], tcp: bool, upstream: bool) -> Result<Vec<u8>, String> {
        self.rt.lock();
        let r = self.host.dns(query, tcp, upstream);
        self.rt.unlock();
        r
    }
    fn wants_checkpoint(&self) -> bool {
        self.host.wants_checkpoint()
    }
    fn checkpoint(&mut self, state: String) {
        self.rt.lock();
        self.host.checkpoint(state);
        self.rt.unlock();
    }
    fn take_resume(&mut self) -> Option<String> {
        self.host.take_resume()
    }
    fn mem_usage(&mut self, u: ak_vm::MemUsage) {
        // 锁外：先记下，拿锁时再交
        self.mem = Some(u);
    }
    fn resume_failed(&mut self, why: &str) {
        self.rt.lock();
        self.host.resume_failed(why);
        self.rt.unlock();
    }
    fn flush(&mut self, out: &str) {
        if !self.host.stream || out.len() <= self.host.sent {
            return;
        }
        self.rt.lock();
        self.host.flush(out);
        self.rt.unlock();
    }
    fn par(
        &mut self,
        p: &Program,
        lanes: &[ak_vm::Lane],
        lim: &Limits,
    ) -> Option<Vec<ak_vm::LaneOut>> {
        self.rt.lock();
        let r = self.host.par(p, lanes, lim);
        self.rt.unlock();
        r
    }
}
