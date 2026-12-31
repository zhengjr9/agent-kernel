//! 服务型 Pod 的请求并发处理（并发模式，[`crate::serve`]）。
//!
//! 以前分发线程收到一个请求（从 Pod 网络进来的连接、控制面转来的 `INVOKE`、节点端口就地交给本节点端点的）
//! 就当场跑一次程序，跑完才看下一个请求：同一个节点上所有服务型 Pod 的请求一个一个地跑，一个慢请求挡住所有的。
//! 现在分发线程只做登记（[`Agent::dispatch_request`]），每个请求在自己的**请求线程**里跑
//! （[`Runtime::spawn`]，名字 `svc-<Pod>-<线号>`），和任务线程一样拿锁准备、放开大锁执行程序：
//!
//! - **并发上限**：每个 Pod 同时最多 `conc` 个请求（Pod 的注解 `ak.agent/max-concurrent-requests`，
//!   RUN 的 `svcconc=`，默认 [`SVC_DEFAULT_CONC`]；写 1 就是以前一个一个跑的样子），整个节点最多
//!   [`SVC_NODE_MAX`] 个请求线程；
//! - **背压**：满了的请求排队（每个 Pod 最多 `qmax` 个，`ak.agent/max-queued-requests` / `svcq=`，默认
//!   [`SVC_DEFAULT_QUEUE`]），队也满了马上回 `503`（SERVED 的 `status=busy`），不会无限地堆在节点上；
//! - **超时**：每个请求从到达节点开始最多 `timeout_ms`（`ak.agent/request-timeout`，秒，`svcto=` 是毫秒，
//!   默认 [`SVC_DEFAULT_TIMEOUT_MS`]，0 不限）：排队排到超时的回 `504` 不再跑；在跑的到点时马上回 `504`，
//!   同时叫它停下（取消标志，程序在下一个检查点、等待里看到，和 CANCEL 一样），它的并发名额等它真的停了才还；
//! - **取消**：Pod 停止服务（`UNSERVE`、同一个地址端口换了新的 Pod）时排队的回 `503`，在跑的在宽限期
//!   （UNSERVE 的 `grace=`；没有时按各自的超时）内做完，到点叫它们停下；网络命名空间等最后一个请求结束才拆；
//! - **按行的连接**：同一条连接（`REQUEST_CONN`）上的请求按到达的顺序一个接一个地跑（平台本来就在回答之前
//!   不交下一行，控制面转来的带 `conn=` 的 `LINE` 也一样），不同的连接之间并发；
//! - **一样的规则**：请求照样走 [`Agent::run_request`]：NetworkPolicy、task.start / tool.call / tool.result
//!   Hook、人工批准、预算（每个请求从 Pod 的 `spec.agent` 开始算）、控制面的配额，SERVED 照样发。
//!
//! 请求线程发给控制面、要等回答的请求带 `lane=<线号>`（和 `par` 的线一样，见 lanes.rs），控制面原样带回，
//! 回答进这个请求自己的信箱，所以同一个 Pod 的几个请求同时等 `ask` / `call` / `kv` 分得清。每个请求占一块
//! 线号（[`REQ_LANE_BASE`] 起，每块 [`REQ_LANE_SPAN`] 个），请求里的 `par` 的线用这一块里的线号。
//!
//! 单线程模式（没有 [`Runtime`] 的平台）照旧当场跑。
use super::*;
use alloc::boxed::Box;
use core::sync::atomic::{AtomicBool, Ordering};

/// 每个服务型 Pod 默认同时处理几个请求
pub const SVC_DEFAULT_CONC: u32 = 8;
/// 每个服务型 Pod 默认最多排队几个请求
pub const SVC_DEFAULT_QUEUE: u32 = 64;
/// 每个请求默认最多多久（毫秒）：和控制面等节点回答的 120 秒一样
pub const SVC_DEFAULT_TIMEOUT_MS: u64 = 120_000;
/// 整个节点同时最多几个请求线程
pub const SVC_NODE_MAX: usize = 64;
/// 请求的线号从这里开始（任务的 `par` 的线从 1 数，远到不了这里）
pub const REQ_LANE_BASE: u64 = 1 << 20;
/// 每个请求占的线号块（请求自己 + 它的 `par` 最多 127 条线）
pub const REQ_LANE_SPAN: u64 = 128;
/// 线号块的个数（线号要放得进信箱键的 24 位）
const REQ_LANE_SLOTS: u64 = 0x7000;

/// 这个线号是不是一个请求自己的（不是请求里的 `par` 的线）
pub fn is_request_lane(lane: u64) -> bool {
    lane >= REQ_LANE_BASE
        && lane < REQ_LANE_BASE + REQ_LANE_SLOTS * REQ_LANE_SPAN
        && (lane - REQ_LANE_BASE) % REQ_LANE_SPAN == 0
}

/// 回答往哪里送
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reply {
    /// 平台的入站连接（`raw`：节点端口上的原始 TCP，按 200 回）
    Conn { conn: u32, raw: bool },
    /// 控制面转来的 `INVOKE`：回 `INVOKED call=…`
    Invoke(u64),
}

/// 排队的请求
struct Pending {
    req: Incoming,
    reply: Reply,
    /// 节点端口转来的，NetworkPolicy 已经查过了
    trusted: bool,
    /// 到点（毫秒，0 不限）
    deadline: u64,
    /// 按行的连接号（0 是不用排序的请求）
    conn: u32,
}

/// 在跑的请求
struct Flight {
    /// 叫它停下（地址交给请求线程的宿主，[`lanes::LaneCtx::cancel`]）
    cancel: Box<AtomicBool>,
    /// 已经替它回过了（超时）：它自己结束时不再回
    responded: bool,
    deadline: u64,
    conn: u32,
    reply: Reply,
}

/// 一个服务型 Pod 的请求
#[derive(Default)]
struct PodQ {
    /// 线号 → 在跑的请求
    active: BTreeMap<u64, Flight>,
    queue: VecDeque<Pending>,
    /// 停止服务了，在跑的都结束时要拆的网络命名空间（Pod 的地址）
    gone: Option<String>,
    /// 停止服务了：不再开始新的请求
    stopped: bool,
}

/// 节点上所有服务型 Pod 的请求
#[derive(Default)]
pub(crate) struct Svc {
    pods: BTreeMap<u64, PodQ>,
    /// 下一个线号块
    next: u64,
    /// 在跑的请求线程
    total: usize,
    /// 计数：回了 503（队满）、超时、开始过的请求
    pub rejected: u64,
    pub timed_out: u64,
    pub started: u64,
}

/// 交给请求线程的活
pub(crate) struct Work {
    pod: u64,
    lane: u64,
    cancel: usize,
    req: Incoming,
    trusted: bool,
}

/// 把回答送出去
fn send_reply(reply: Reply, code: u16, body: &str, link: &mut dyn Link, plat: &mut dyn Platform) {
    match reply {
        Reply::Conn { conn, raw } => {
            plat.respond(conn, if raw && code != 403 { 200 } else { code }, body)
        }
        Reply::Invoke(call) => link.write_str(
            &Line::new("INVOKED")
                .num("call", call)
                .num("code", code as u64)
                .text("body", body)
                .finish(),
        ),
    }
}

/// 节点替请求回的错误（按行的请求回答要以换行结尾）
fn err_body(msg: &str) -> String {
    let mut s = String::from(msg);
    if !s.ends_with('\n') {
        s.push('\n');
    }
    s
}

impl Agent {
    /// 服务型 Pod `servers[i]` 收到一个请求：并发模式下登记、排队、交给请求线程；单线程模式下当场跑。
    pub(crate) fn dispatch_request(
        &mut self,
        i: usize,
        req: Incoming,
        reply: Reply,
        trusted: bool,
        link: &mut dyn Link,
        plat: &mut dyn Platform,
    ) {
        if self.rt.is_none() || self.spawner.is_none() {
            self.nodeports.trust_next = trusted;
            let (code, out) = self.run_request(i, &req, link, plat);
            send_reply(reply, code, &out, link, plat);
            return;
        }
        let s = &self.servers[i];
        let (pod, conc, qmax, timeout) = (s.id, s.conc.max(1) as usize, s.qmax, s.timeout_ms);
        // 按行的连接上的请求要排序（同一条连接一个接一个）
        let conn = if s.proto == Proto::Line && req.conn != 0 {
            req.conn
        } else {
            0
        };
        let now = plat.millis();
        let total = self.svc.total;
        let q = self.svc.pods.entry(pod).or_default();
        let busy_conn = conn != 0
            && (q.active.values().any(|f| f.conn == conn)
                || q.queue.iter().any(|p| p.conn == conn));
        let can_start =
            q.active.len() < conc && total < SVC_NODE_MAX && q.queue.is_empty() && !busy_conn;
        if !can_start && q.queue.len() >= qmax as usize {
            // 背压：排不下了
            self.svc.rejected += 1;
            let body = err_body(&format!(
                "too many requests: pod is busy ({} in flight, {} queued)",
                q.active.len(),
                q.queue.len()
            ));
            link.write_str(
                &Line::new("SERVED")
                    .num("task", pod)
                    .kv("status", "busy")
                    .text("source", &req.source)
                    .finish(),
            );
            send_reply(reply, 503, &body, link, plat);
            return;
        }
        q.queue.push_back(Pending {
            req,
            reply,
            trusted,
            deadline: if timeout > 0 { now + timeout } else { 0 },
            conn,
        });
        self.svc_start_ready(pod, link, plat);
    }

    /// 开始排着的、能开始的请求（拿着大锁调用）
    fn svc_start_ready(&mut self, pod: u64, link: &mut dyn Link, plat: &mut dyn Platform) {
        let Some(sp) = self.spawner else { return };
        let Some(rt) = self.rt else { return };
        loop {
            let conc = match self.servers.iter().find(|s| s.id == pod) {
                Some(s) => s.conc.max(1) as usize,
                None => return,
            };
            if self.svc.total >= SVC_NODE_MAX {
                return;
            }
            let Some(q) = self.svc.pods.get_mut(&pod) else {
                return;
            };
            if q.stopped || q.active.len() >= conc {
                return;
            }
            // 第一个能开始的：按行的连接上已经有在跑的请求时，这条连接后面的都等着（保持顺序）
            let Some(k) = q
                .queue
                .iter()
                .position(|p| p.conn == 0 || !q.active.values().any(|f| f.conn == p.conn))
            else {
                return;
            };
            let p = q.queue.remove(k).unwrap();
            // 线号：每个请求一块，跳过这个 Pod 还在用的
            let mut lane;
            loop {
                lane = REQ_LANE_BASE + (self.svc.next % REQ_LANE_SLOTS) * REQ_LANE_SPAN;
                self.svc.next += 1;
                if !q.active.contains_key(&lane) {
                    break;
                }
            }
            let cancel = Box::new(AtomicBool::new(false));
            let addr = &*cancel as *const AtomicBool as usize;
            q.active.insert(
                lane,
                Flight {
                    cancel,
                    responded: false,
                    deadline: p.deadline,
                    conn: p.conn,
                    reply: p.reply,
                },
            );
            self.svc.total += 1;
            self.svc.started += 1;
            // 先开信箱：线程起来之前控制面就可能有发给它的消息（RESYNC）
            self.io.mail.entry(lanes::lane_key(pod, lane)).or_default();
            let work = Work {
                pod,
                lane,
                cancel: addr,
                req: p.req,
                trusted: p.trusted,
            };
            if !(sp.svc)(sp.addr, rt, work) {
                plat.console(&format!(
                    "[agent] pod task {pod}: cannot start a request thread\n"
                ));
                self.svc_finish(
                    pod,
                    lane,
                    503,
                    "cannot start a request thread\n",
                    link,
                    plat,
                );
                return;
            }
        }
    }

    /// 请求线程结束了（或者起不来）：还名额，没回答过的话回答，接着开始排队的（拿着大锁调用）
    fn svc_finish(
        &mut self,
        pod: u64,
        lane: u64,
        code: u16,
        out: &str,
        link: &mut dyn Link,
        plat: &mut dyn Platform,
    ) {
        self.io.mail.remove(&lanes::lane_key(pod, lane));
        let Some(q) = self.svc.pods.get_mut(&pod) else {
            return;
        };
        let Some(f) = q.active.remove(&lane) else {
            return;
        };
        self.svc.total = self.svc.total.saturating_sub(1);
        if !f.responded {
            send_reply(f.reply, code, out, link, plat);
        }
        if q.stopped {
            // 停止服务了：最后一个请求结束时拆网络命名空间
            if q.active.is_empty() {
                if let Some(ip) = q.gone.take() {
                    plat.netns_down(&ip);
                }
                self.svc.pods.remove(&pod);
            }
            return;
        }
        if q.active.is_empty() && q.queue.is_empty() {
            self.svc.pods.remove(&pod);
            return;
        }
        self.svc_start_ready(pod, link, plat);
    }

    /// 服务型 Pod `pod` 停止服务（UNSERVE、被同一个地址端口上的新 Pod 换掉）：排队的回 503，在跑的在宽限期
    /// （秒）内做完，到点叫停。返回 true 表示还有在跑的请求，网络命名空间（`ip`）等它们结束再拆。
    pub(crate) fn svc_stop(
        &mut self,
        pod: u64,
        ip: &str,
        grace: Option<u64>,
        link: &mut dyn Link,
        plat: &mut dyn Platform,
    ) -> bool {
        let now = plat.millis();
        let Some(q) = self.svc.pods.get_mut(&pod) else {
            return false;
        };
        q.stopped = true;
        for p in core::mem::take(&mut q.queue) {
            send_reply(
                p.reply,
                503,
                &err_body("this pod stopped serving"),
                link,
                plat,
            );
        }
        if q.active.is_empty() {
            self.svc.pods.remove(&pod);
            return false;
        }
        if let Some(g) = grace {
            let end = now + g.saturating_mul(1000);
            for f in q.active.values_mut() {
                if f.deadline == 0 || f.deadline > end {
                    f.deadline = end;
                }
            }
        }
        q.gone = Some(ip.to_string());
        plat.console(&format!(
            "[agent] pod task {pod}: stopped serving; {} request(s) still running\n",
            q.active.len()
        ));
        true
    }

    /// 分发线程每一轮调一次：超时的回 504（在跑的叫它停下），有名额了就开始排队的。返回有没有做什么。
    pub(crate) fn svc_poll(&mut self, link: &mut dyn Link, plat: &mut dyn Platform) -> bool {
        if self.svc.pods.is_empty() {
            return false;
        }
        let now = plat.millis();
        let mut did = false;
        let mut timed_out = 0u64;
        for (pod, q) in self.svc.pods.iter_mut() {
            // 排队排到超时：不跑了
            let mut keep = VecDeque::new();
            for p in core::mem::take(&mut q.queue) {
                if p.deadline != 0 && now >= p.deadline {
                    did = true;
                    timed_out += 1;
                    link.write_str(
                        &Line::new("SERVED")
                            .num("task", *pod)
                            .kv("status", "timeout")
                            .text("source", &p.req.source)
                            .finish(),
                    );
                    send_reply(
                        p.reply,
                        504,
                        &err_body("request timed out waiting for a free slot"),
                        link,
                        plat,
                    );
                } else {
                    keep.push_back(p);
                }
            }
            q.queue = keep;
            // 在跑的到点了：马上回 504，叫它停下（名额等它真的停了才还）
            for f in q.active.values_mut() {
                if !f.responded && f.deadline != 0 && now >= f.deadline {
                    did = true;
                    timed_out += 1;
                    f.responded = true;
                    f.cancel.store(true, Ordering::Relaxed);
                    let msg = if q.stopped {
                        "request cancelled: the pod stopped serving"
                    } else {
                        "request timed out"
                    };
                    send_reply(f.reply, 504, &err_body(msg), link, plat);
                }
            }
        }
        self.svc.timed_out += timed_out;
        if did {
            if let Some(rt) = self.rt {
                rt.notify();
            }
        }
        // 整个节点的名额满过：别的 Pod 的请求结束以后这里接着开始
        let pods: Vec<u64> = self
            .svc
            .pods
            .iter()
            .filter(|(_, q)| !q.queue.is_empty() && !q.stopped)
            .map(|(p, _)| *p)
            .collect();
        for pod in pods {
            let before = self.svc.started;
            self.svc_start_ready(pod, link, plat);
            did |= self.svc.started != before;
        }
        did
    }
}

/// 起一个请求线程（[`crate::concurrent::Spawner::svc`]）
pub(crate) fn spawn<L: Link + 'static, P: Platform + 'static>(
    addr: usize,
    rt: &'static dyn Runtime,
    w: Work,
) -> bool {
    let name = format!("svc-{}-{}", w.pod, w.lane);
    // 优先级 1（Pod 里最高的）：CPU 密集的 Pod 挡不住服务型 Pod 的请求（以前它们在优先级 0 的分发线程上跑）
    rt.spawn(
        &name,
        1,
        false,
        Box::new(move || worker::<L, P>(addr, rt, w)),
    )
}

/// 请求线程：拿锁找到 Pod，跑一次程序（[`Agent::run_request`]，执行时放开大锁），回答，还名额。
fn worker<L: Link + 'static, P: Platform + 'static>(
    addr: usize,
    rt: &'static dyn Runtime,
    w: Work,
) {
    let p = addr as *mut crate::concurrent::Node<L, P>;
    rt.lock();
    // SAFETY: Node 泄漏在堆上、地址不变；拿着大锁时才碰它（run_request 执行程序时放锁、返回前拿回来）
    unsafe {
        let a = &mut (*p).agent;
        let cancelled = (*(w.cancel as *const AtomicBool)).load(Ordering::Relaxed);
        let (code, out) = match a.servers.iter().position(|s| s.id == w.pod) {
            _ if cancelled => (504, String::from("request timed out\n")),
            None => (503, String::from("this pod stopped serving\n")),
            Some(i) => {
                a.nodeports.trust_next = w.trusted;
                a.svc_lane = Some((w.lane, w.cancel));
                let r = a.run_request(i, &w.req, &mut (*p).link, &mut (*p).plat);
                a.svc_lane = None;
                a.nodeports.trust_next = false;
                r
            }
        };
        a.svc_finish(w.pod, w.lane, code, &out, &mut (*p).link, &mut (*p).plat);
    }
    rt.notify();
    rt.unlock();
}

#[cfg(test)]
mod tests {
    extern crate std;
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
            job: Box<dyn FnOnce() + Send>,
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
            let _ = self
                .seq_cv
                .wait_timeout_while(g, Duration::from_millis(max_ms.max(1)), |v| *v == seen);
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
        rx: Arc<Mutex<VecDeque<u8>>>,
        tx: Arc<Mutex<String>>,
        /// 平台：待交出的入站请求、回过的 (连接号, 状态码, 响应体, 第几毫秒)
        incoming: Arc<Mutex<VecDeque<Incoming>>>,
        responses: Arc<Mutex<Vec<(u32, u16, String, u64)>>>,
        netns: Arc<Mutex<Vec<String>>>,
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
        fn wait(&self, what: &str, secs: u64, ok: impl Fn(&Shared) -> bool) -> Duration {
            let t = Instant::now();
            while !ok(self) {
                assert!(
                    t.elapsed() < Duration::from_secs(secs),
                    "timed out waiting for {what}:\n{}\n{:?}",
                    self.out(),
                    self.responses.lock().unwrap()
                );
                std::thread::sleep(Duration::from_millis(2));
            }
            t.elapsed()
        }
        fn invoked(&self) -> Vec<(u64, u64, String)> {
            self.out()
                .lines()
                .filter_map(Msg::parse)
                .filter(|m| m.verb == "INVOKED")
                .map(|m| {
                    (
                        m.get_u64("call").unwrap(),
                        m.get_u64("code").unwrap(),
                        m.get_text("body").unwrap_or_default(),
                    )
                })
                .collect()
        }
    }
    struct Plat(Instant, Shared);
    impl Platform for Plat {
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
        fn listen(&mut self, _ip: &str, _port: u16, _proto: Proto) -> Result<(), String> {
            Ok(())
        }
        fn accept(&mut self) -> Option<Incoming> {
            self.1.incoming.lock().unwrap().pop_front()
        }
        fn respond(&mut self, conn: u32, code: u16, body: &str) {
            let t = self.0.elapsed().as_millis() as u64;
            self.1
                .responses
                .lock()
                .unwrap()
                .push((conn, code, body.into(), t));
        }
        fn netns_up(&mut self, ip4: &str, _ip6: &str) {
            self.1.netns.lock().unwrap().push(format!("up {ip4}"));
        }
        fn netns_down(&mut self, ip4: &str) {
            self.1.netns.lock().unwrap().push(format!("down {ip4}"));
        }
    }

    fn agent() -> Agent {
        Agent::new(NodeInfo {
            name: "n1".into(),
            cpus: 2,
            mem_mb: 512,
            vmx: "off".into(),
            virt: "none".into(),
            l2: "skip".into(),
            nested: false,
            arch: "x86_64",
            token: None,
            ip: None,
            podnet: Some("host"),
            disk_mb: 0,
            devices: Vec::new(),
            features: Vec::new(),
        })
    }

    fn start() -> (Shared, &'static StdRt) {
        let rt: &'static StdRt = Box::leak(Box::new(StdRt {
            locked: Mutex::new(false),
            lock_cv: Condvar::new(),
            seq: Mutex::new(0),
            seq_cv: Condvar::new(),
            t0: Instant::now(),
        }));
        let link = Shared::default();
        let l2 = link.clone();
        let plat = Plat(Instant::now(), link.clone());
        std::thread::spawn(move || {
            let mut a = agent();
            a.slots = 2;
            serve(a, l2, plat, rt)
        });
        link.wait("HELLO", 5, |l| l.out().contains("HELLO node=n1"));
        link.feed("WELCOME node=n1\n");
        (link, rt)
    }

    /// 一个服务型 Pod：`extra` 是 RUN 额外的字段
    fn serve_pod(link: &Shared, id: u64, proto: &str, prog: &str, extra: &[(&str, u64)]) {
        let mut l = Line::new("RUN")
            .num("task", id)
            .num("fuel", 5_000_000)
            .kv("caps", "ask,kv")
            .num("serve", 8080)
            .kv("podip", &format!("10.244.1.{id}"));
        if proto != "http" {
            l = l.kv("proto", proto);
        }
        for (k, v) in extra {
            l = l.num(k, *v);
        }
        link.feed(&l.text("prog", prog).finish());
        link.wait("SERVING", 5, |l| {
            l.out()
                .contains(&format!("SERVING task={id} port=8080 status=ok"))
        });
    }

    fn invoke(link: &Shared, pod: u64, call: u64, body: &str) {
        link.feed(
            &Line::new("INVOKE")
                .num("task", pod)
                .num("call", call)
                .kv("method", "POST")
                .text("body", body)
                .finish(),
        );
    }

    /// 同一个 Pod 的 8 个各睡 300 ms 的请求：一共 300 ms 左右（以前要 2.4 秒），回答各是各的；
    /// 不同 Pod 的请求也同时跑；并发上限 1 的 Pod 还是一个一个跑
    #[test]
    fn requests_run_concurrently() {
        let (link, _) = start();
        serve_pod(
            &link,
            7,
            "http",
            "300 sleep \"r:\" \"REQUEST\" env@ cat emit",
            &[],
        );
        serve_pod(
            &link,
            8,
            "http",
            "300 sleep \"s:\" \"REQUEST\" env@ cat emit",
            &[],
        );
        let t0 = Instant::now();
        for c in 1..=8u64 {
            invoke(&link, 7, c, &format!("a{c}"));
        }
        for c in 9..=12u64 {
            invoke(&link, 8, c, &format!("b{c}"));
        }
        link.wait("12 answers", 10, |l| l.invoked().len() == 12);
        let took = t0.elapsed();
        assert!(took < Duration::from_millis(1500), "took {took:?}");
        for (call, code, body) in link.invoked() {
            assert_eq!(code, 200, "{body}");
            if call <= 8 {
                assert_eq!(body, format!("r:a{call}"));
            } else {
                assert_eq!(body, format!("s:b{call}"));
            }
        }
        assert_eq!(
            link.out().matches("SERVED task=7 status=ok").count(),
            8,
            "{}",
            link.out()
        );
        // 并发上限 1：两个各睡 200 ms 的请求一共 400 ms 以上
        serve_pod(&link, 9, "http", "200 sleep \"x\" emit", &[("svcconc", 1)]);
        let t0 = Instant::now();
        invoke(&link, 9, 20, "");
        invoke(&link, 9, 21, "");
        link.wait("serial answers", 10, |l| {
            l.invoked().iter().filter(|x| x.0 >= 20).count() == 2
        });
        assert!(
            t0.elapsed() >= Duration::from_millis(390),
            "{:?}",
            t0.elapsed()
        );
    }

    /// 几个请求同时等控制面回答（`ask`）：请求带各自的 `lane=`，回答按它进各自的信箱
    #[test]
    fn concurrent_requests_get_their_own_answers() {
        let (link, _) = start();
        serve_pod(&link, 7, "http", "\"REQUEST\" env@ ask emit", &[]);
        for c in 1..=3u64 {
            invoke(&link, 7, c, &format!("q{c}"));
        }
        link.wait("3 asks", 5, |l| l.out().matches("ASK task=7").count() == 3);
        let tx = link.out();
        let asks: Vec<(String, u64)> = tx
            .lines()
            .filter_map(Msg::parse)
            .filter(|m| m.verb == "ASK")
            .map(|m| (m.get_text("prompt").unwrap(), m.get_u64("lane").unwrap()))
            .collect();
        let lanes: alloc::collections::BTreeSet<u64> = asks.iter().map(|a| a.1).collect();
        assert_eq!(lanes.len(), 3, "{tx}");
        assert!(lanes.iter().all(|l| is_request_lane(*l)), "{lanes:?}");
        // 倒着回答
        for (q, lane) in asks.iter().rev() {
            link.feed(
                &Line::new("ANSWER")
                    .num("task", 7)
                    .num("lane", *lane)
                    .text("text", &format!("ans-{q}"))
                    .finish(),
            );
        }
        link.wait("3 answers", 5, |l| l.invoked().len() == 3);
        for (call, code, body) in link.invoked() {
            assert_eq!((code, body), (200, format!("ans-q{call}")));
        }
    }

    /// 背压：并发 2、队列 1 的 Pod 一下来 5 个请求：2 个跑、1 个排队、2 个马上 503；
    /// 超时：排队的和在跑的到点回 504，在跑的被叫停（名额还回来以后新请求照常）
    #[test]
    fn backpressure_and_timeouts() {
        let (link, _) = start();
        serve_pod(
            &link,
            7,
            "http",
            "\"REQUEST\" env@ \"slow\" = if 5000 sleep then \"done\" emit",
            &[("svcconc", 2), ("svcq", 1), ("svcto", 600)],
        );
        let t0 = Instant::now();
        for c in 1..=5u64 {
            invoke(&link, 7, c, "slow");
        }
        // 两个马上 503
        link.wait("503s", 5, |l| {
            l.invoked().iter().filter(|x| x.1 == 503).count() == 2
        });
        assert!(
            t0.elapsed() < Duration::from_millis(400),
            "{:?}",
            t0.elapsed()
        );
        assert_eq!(link.out().matches("SERVED task=7 status=busy").count(), 2);
        // 600 ms 后：在跑的两个 504（被叫停），排队的一个也 504
        link.wait("504s", 5, |l| {
            l.invoked().iter().filter(|x| x.1 == 504).count() == 3
        });
        let took = t0.elapsed();
        assert!(
            took >= Duration::from_millis(550) && took < Duration::from_millis(2500),
            "{took:?}"
        );
        // 被叫停的请求真的停了（SERVED err，带取消的原因），名额还回来了：新请求马上跑完。
        // 排队的那个比前两个晚几毫秒到期：前两个停下、还了名额的时候它要是还没到期，就会开始跑、
        // 再在跑着的时候到期被叫停（SERVED err），否则在队里到期（SERVED timeout）——两种都对
        link.wait("cancelled SERVED", 5, |l| {
            let out = l.out();
            let err = out.matches("SERVED task=7 status=err").count();
            let queued = out.matches("SERVED task=7 status=timeout").count();
            err >= 2 && err + queued == 3
        });
        invoke(&link, 7, 9, "fast");
        link.wait("fast answer", 5, |l| l.invoked().iter().any(|x| x.0 == 9));
        let fast = link.invoked().into_iter().find(|x| x.0 == 9).unwrap();
        assert_eq!((fast.1, fast.2.as_str()), (200, "done"));
    }

    /// 按行的连接：同一条连接上的行按顺序一个一个跑，不同的连接并发
    #[test]
    fn line_connections_keep_order() {
        let (link, _) = start();
        serve_pod(
            &link,
            7,
            "line",
            "\"REQUEST\" env@ \"a\" = if 300 sleep then \"REQUEST\" env@ emit",
            &[],
        );
        let line = |conn: u64, call: u64, body: &str| {
            link.feed(
                &Line::new("INVOKE")
                    .num("task", 7)
                    .num("call", call)
                    .kv("method", "LINE")
                    .num("conn", conn)
                    .text("body", body)
                    .finish(),
            );
        };
        let t0 = Instant::now();
        // 连接 1：a（慢）然后 b；连接 2：c（快）
        line(1, 1, "a");
        line(1, 2, "b");
        line(2, 3, "c");
        link.wait("3 answers", 5, |l| l.invoked().len() == 3);
        let order: Vec<u64> = link.invoked().iter().map(|x| x.0).collect();
        // c 不等 a；b 在 a 之后
        assert_eq!(order, vec![3, 1, 2], "{}", link.out());
        assert!(t0.elapsed() < Duration::from_millis(1500));
        for (_, code, body) in link.invoked() {
            assert_eq!(code, 200);
            assert!(body.ends_with('\n'), "{body:?}");
        }
    }

    /// 请求里的 `par`：线用请求那一块的线号，几条线并发；预算每个请求从 Pod 的设置开始算
    #[test]
    fn par_and_budgets_inside_requests() {
        let (link, _) = start();
        serve_pod(
            &link,
            7,
            "http",
            "[ [: 200 sleep 1 ;] [: 200 sleep 2 ;] ] par >json emit",
            &[],
        );
        let t0 = Instant::now();
        for c in 1..=3u64 {
            invoke(&link, 7, c, "");
        }
        link.wait("3 answers", 5, |l| l.invoked().len() == 3);
        assert!(
            t0.elapsed() < Duration::from_millis(550),
            "{:?}",
            t0.elapsed()
        );
        for (_, code, body) in link.invoked() {
            assert_eq!((code, body.as_str()), (200, "[1,2]"));
        }
        // 预算 kv@=1：每个请求第二次 kv@ 失败，下一个请求重新有一次
        link.feed(
            &Line::new("RUN")
                .num("task", 8)
                .num("fuel", 5_000_000)
                .kv("caps", "kv")
                .num("serve", 8080)
                .kv("podip", "10.244.1.8")
                .text("budget", "kv@=1")
                .text(
                    "prog",
                    "\"a\" kv@ drop try \"b\" kv@ drop \"two\" emit catch drop \"one\" emit end",
                )
                .finish(),
        );
        link.wait("SERVING", 5, |l| {
            l.out().contains("SERVING task=8 port=8080 status=ok")
        });
        for c in 10..=11u64 {
            invoke(&link, 8, c, "");
            link.wait("KV", 5, |l| {
                l.out()
                    .lines()
                    .filter_map(Msg::parse)
                    .filter(|m| m.verb == "KV" && m.get_u64("task") == Some(8))
                    .count()
                    == (c - 9) as usize
            });
            let tx = link.out();
            let lane = tx
                .lines()
                .filter_map(Msg::parse)
                .filter(|m| m.verb == "KV" && m.get_u64("task") == Some(8))
                .last()
                .and_then(|m| m.get_u64("lane"))
                .unwrap();
            link.feed(
                &Line::new("ANSWER")
                    .num("task", 8)
                    .num("lane", lane)
                    .text("text", "v")
                    .finish(),
            );
            link.wait("answer", 5, |l| l.invoked().iter().any(|x| x.0 == c));
        }
        for (call, code, body) in link.invoked().into_iter().filter(|x| x.0 >= 10) {
            assert_eq!((code, body.as_str()), (200, "one"), "call {call}");
        }
    }

    /// 从 Pod 网络进来的连接（平台的 accept）也并发；UNSERVE 时排队的 503，在跑的做完，做完才拆网络命名空间
    #[test]
    fn platform_requests_and_unserve_drain() {
        let (link, _) = start();
        serve_pod(&link, 7, "http", "300 sleep \"ok\" emit", &[("svcconc", 2)]);
        let t0 = Instant::now();
        for c in 1..=4u32 {
            link.incoming.lock().unwrap().push_back(Incoming {
                conn: c,
                ip: "10.244.1.7".into(),
                port: 8080,
                method: "GET".into(),
                path: "/".into(),
                ..Default::default()
            });
        }
        link.feed("PING\n");
        // 两个在跑、两个排队的时候停止服务
        link.wait("pong", 5, |l| l.out().contains("PONG"));
        std::thread::sleep(Duration::from_millis(50));
        link.feed(&Line::new("UNSERVE").num("task", 7).num("grace", 5).finish());
        link.wait("4 responses", 5, |l| l.responses.lock().unwrap().len() == 4);
        let r = link.responses.lock().unwrap().clone();
        let ok = r.iter().filter(|x| x.1 == 200).count();
        let gone = r.iter().filter(|x| x.1 == 503).count();
        assert_eq!((ok, gone), (2, 2), "{r:?}");
        // 网络命名空间在两个请求做完以后才拆
        link.wait("netns down", 5, |l| {
            l.netns
                .lock()
                .unwrap()
                .iter()
                .any(|x| x == "down 10.244.1.7")
        });
        assert!(t0.elapsed() >= Duration::from_millis(250));
        let ok_at = r.iter().filter(|x| x.1 == 200).map(|x| x.3).max().unwrap();
        let _ = ok_at;
    }
}
