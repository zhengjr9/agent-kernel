//! 一个任务里的并发：AgentScript 的 `par`（几个执行令牌并发跑）和模型一轮里要的几个工具调用
//! （控制面一次发来几个 `TOOLCALL`）。只在并发模式（[`crate::serve`]）下并发，单线程模式下照旧按顺序。
//!
//! 每条“线”是任务线程起的一个线程（[`Runtime::spawn`]），有自己的 `TaskHost`：和任务共用节点的状态
//! （kv、Hook、链路、平台，拿着大锁时才用）、任务的权限、挂载和 NetworkPolicy，自己的信箱和调用编号。
//! 所以每次工具调用照样经过预算、tool.call / tool.result Hook、人工批准、配额和幂等键：
//!
//! - **预算**：几条线的调用记在任务的同一份计数上（拿着大锁数，不会多算少算）；
//! - **调用编号（幂等键）**：`par` 开始时任务的编号是 S，第 i 条线的第 k 次调用的编号是
//!   `S + 1 + i·LANE_BLOCK + k`，和线谁先跑无关，所以检查点恢复后整个 `par` 重跑时，有副作用的调用
//!   照样按编号认出“已经做过”（`BEGIN` 回缓存的结果）；`par` 结束后任务的编号跳到 `S + n·LANE_BLOCK`；
//!   模型的并行工具调用的编号是 `TOOL_LANE_SEQ + 控制面的调用号`（批准请求按它区分）；
//! - **线发给控制面的请求**带 `lane=<k>`，控制面的回答原样带回（控制面的 lanes.rs），按它进这条线的信箱；
//! - **检查点**：线里不做（`par` 做完后才在任务上做一次）；
//! - **取消**：CANCEL 进任务的信箱，任务线程看到后叫所有线在下一个检查点停下，等它们都停了才返回；
//! - **不能在线里用的**：`stdin@` / `key@`（终端只有一个），线里的 `par` 和线里 `agent` 的工具调用按顺序跑。
//!
//! 副作用的先后：几条线之间没有先后（谁先拿到大锁谁先做），一条线里的调用按程序的顺序；`par` 的结果
//! 和输出按线的顺序排，和完成的先后无关。
use super::*;
use alloc::boxed::Box;
use core::sync::atomic::{AtomicBool, Ordering};

/// 一条线最多调用多少次工具（调用编号按块分给各条线）
pub const LANE_BLOCK: u64 = 1 << 20;
/// 模型并行的工具调用（`TOOLCALL` 的线）用的调用编号从这里开始
pub const TOOL_LANE_SEQ: u64 = 1 << 62;

/// 线的信箱：任务号的高位放线号（任务号是 Pod 的编号，远小于 2^40）
pub fn lane_key(task: u64, lane: u64) -> u64 {
    task | (lane << 40)
}

/// 任务（线的发起方）这边的记录：在任务的 `TaskHost` 里，堆上的地址不变，线拿着它的裸指针
pub(crate) struct LaneSet {
    /// 叫线停下（任务被取消了、`agent` 已经结束了）
    pub cancel: AtomicBool,
    /// 还在跑的线（拿着大锁改）
    pub active: usize,
    /// `par` 的各条线的结果
    pub outs: Vec<Option<ak_vm::LaneOut>>,
    /// 下一个线号
    pub next: u64,
}

/// `TaskHost` 里和线有关的部分
#[derive(Default)]
pub(crate) struct LaneCtx {
    /// 这是第几条线（0 是任务自己）
    pub lane: u64,
    /// 线：发起它的任务的 `TaskHost` 的地址（0 是没有）
    pub up: usize,
    /// 线：发起方的 [`LaneSet::cancel`] 的地址
    pub cancel: usize,
    /// `par` 的线：调用编号到这里就用完了（0 是不限）
    pub limit: u64,
    /// 任务：正在跑的线
    pub set: Option<Box<LaneSet>>,
}

/// 线要做的事
enum Job {
    Par {
        prog: usize,
        lane: ak_vm::Lane,
        lim: Limits,
    },
    Tool(String),
}

impl<'a> TaskHost<'a> {
    /// 发给控制面、要等回答的请求：线发的带上 `lane=`
    pub(crate) fn lane_tag(&self, request: String) -> String {
        if self.lanes.lane == 0 {
            return request;
        }
        let body = request.trim_end_matches('\n');
        format!("{body} lane={}\n", self.lanes.lane)
    }

    /// 发起方叫这条线停下了
    pub(crate) fn lane_cancelled(&self) -> bool {
        // SAFETY: cancel 指向发起方堆上的 LaneSet，线都结束之前它不会被释放
        self.lanes.cancel != 0
            && unsafe { (*(self.lanes.cancel as *const AtomicBool)).load(Ordering::Relaxed) }
    }

    /// 预算的计数：线记在任务那一份上（拿着大锁时调用）
    /// 控制面预支的工具配额（线和任务共用一份）
    pub(crate) fn quota_left_mut(&mut self) -> &mut BTreeMap<String, (u64, u64)> {
        if self.lanes.up != 0 {
            // SAFETY: 同 counts_mut
            unsafe { &mut (*(self.lanes.up as *mut TaskHost<'a>)).opts.quota_left }
        } else {
            &mut self.opts.quota_left
        }
    }

    /// 跑完了：预支了没用完的工具配额还给控制面（不等回答；线不还，任务自己还）
    pub(crate) fn quota_return(&mut self) {
        if self.lanes.up != 0 {
            return;
        }
        let (asks, calls) = core::mem::take(&mut self.opts.quota_stats);
        if asks > 0 {
            self.plat.console(&format!(
                "[agent] task {}: quota grants: {asks} request(s) for {calls} call(s)\n",
                self.task
            ));
        }
        let left = core::mem::take(&mut self.opts.quota_left);
        for (tool, (n, at)) in left {
            if n > 0 {
                self.link.write_str(
                    &Line::new("QUOTA")
                        .num("task", self.task)
                        .kv("tool", &tool)
                        .kv("op", "return")
                        .num("n", n)
                        .num("at", at)
                        .finish(),
                );
            }
        }
    }

    pub(crate) fn counts_mut(&mut self) -> &mut BTreeMap<String, u64> {
        if self.lanes.up != 0 {
            // SAFETY: 发起方等着所有线结束才返回；拿着大锁时只有一个线程碰它
            unsafe { &mut (*(self.lanes.up as *mut TaskHost<'a>)).opts.counts }
        } else {
            &mut self.opts.counts
        }
    }

    /// 能不能在这里起线：并发模式、任务自己或者服务型 Pod 的一个请求（svcpar.rs；不是线、不是嵌套运行）
    fn can_lane(&self) -> bool {
        self.rt.is_some()
            && self.io.routed
            && self.lanes.up == 0
            && (self.lanes.lane == 0 || crate::svcpar::is_request_lane(self.lanes.lane))
            && self.depth == 0
    }

    /// 这个宿主起的第 `n` 条线的线号：任务的从 1 数，服务型 Pod 的请求的线号接在请求自己的线号后面
    /// （每个请求占一块线号，见 [`crate::svcpar::REQ_LANE_SPAN`]）；用完了是 None
    fn sub_lane(&self, n: u64) -> Option<u64> {
        if self.lanes.lane == 0 {
            return Some(n);
        }
        (n < crate::svcpar::REQ_LANE_SPAN).then_some(self.lanes.lane + n)
    }

    /// 线用的宿主：共用节点的状态，自己的信箱、调用编号和取消状态
    ///
    /// SAFETY: 拿着大锁调用；返回的宿主和 `self` 指向同一批共享状态（kv、Hook、链路、平台），
    /// 和并发模式下几个任务线程的宿主一样，只在拿着大锁时用它们
    unsafe fn lane_host(&mut self, lane: u64, seq: u64, limit: u64) -> TaskHost<'a> {
        let mut opts = self.opts.clone();
        opts.seq = seq;
        opts.resume = None;
        opts.deferred = VecDeque::new();
        opts.ckpt_last = None;
        let cancel = self
            .lanes
            .set
            .as_ref()
            .map(|s| &s.cancel as *const AtomicBool as usize)
            .unwrap_or(0);
        TaskHost {
            hello: self.hello,
            mounts: self.mounts,
            local: self.local,
            pod_ip: self.pod_ip,
            depth: self.depth,
            node_ip: self.node_ip,
            cluster_dns: self.cluster_dns,
            egress: self.egress,
            task: self.task,
            env: self.env,
            last_hb: &mut *(self.last_hb as *mut u64),
            done: self.done,
            nhooks: self.nhooks,
            node: self.node,
            kv: &mut *(self.kv as *mut BTreeMap<String, String>),
            hooks: &mut *(self.hooks as *mut Vec<Hook>),
            io: &mut *(self.io as *mut Io),
            link: &mut *(self.link as *mut (dyn Link + 'a)),
            plat: &mut *(self.plat as *mut (dyn Platform + 'a)),
            cancelled: false,
            grace_ms: None,
            stopped: false,
            stream: false,
            sent: 0,
            opts,
            caps: self.caps,
            src: self.src,
            rt: self.rt,
            accept: false,
            uid: self.uid,
            gid: self.gid,
            own4: self.own4,
            own6: self.own6,
            image: false,
            invokes: VecDeque::new(),
            ctr_kills: VecDeque::new(),
            lanes: LaneCtx {
                lane,
                up: self as *mut TaskHost<'a> as usize,
                cancel,
                limit,
                set: None,
            },
        }
    }

    /// 起一条线（拿着大锁调用）。起不来时返回 false
    fn spawn_lane(&mut self, seq: u64, job: Job) -> bool {
        let Some(rt) = self.rt else { return false };
        let set = self.lanes.set.get_or_insert_with(|| {
            Box::new(LaneSet {
                cancel: AtomicBool::new(false),
                active: 0,
                outs: Vec::new(),
                next: 1,
            })
        });
        let n = set.next;
        let Some(k) = self.sub_lane(n) else {
            return false;
        };
        if let Some(set) = self.lanes.set.as_mut() {
            set.next += 1;
        }
        let mailbox = lane_key(self.task, k);
        // 先开信箱：线发出请求之前回答不会来，但线程起来之前链路上可能已经有它的消息了（重发）
        self.io.mail.entry(mailbox).or_default();
        let addr = self as *mut TaskHost<'a> as usize;
        let ok = rt.spawn(
            &format!("task-{}-lane-{k}", self.task),
            2,
            false,
            Box::new(move || lane_thread(addr, rt, k, seq, job)),
        );
        if ok {
            if let Some(s) = self.lanes.set.as_mut() {
                s.active += 1;
            }
        } else {
            self.io.mail.remove(&mailbox);
        }
        ok
    }

    /// 等所有的线结束（拿着大锁调用，等待时放锁）。`stop`：叫它们停下
    pub(crate) fn join_lanes(&mut self, stop: bool) {
        loop {
            let active = self.lanes.set.as_ref().map(|s| s.active).unwrap_or(0);
            if active == 0 {
                break;
            }
            if stop || self.cancelled || self.lane_cancelled() {
                if let Some(s) = self.lanes.set.as_ref() {
                    s.cancel.store(true, Ordering::Relaxed);
                }
            }
            // 任务自己的信箱：CANCEL 叫线停下，别的消息照常处理
            while let Some(line) = self.io.read_for(self.link, self.task) {
                if let Some(m) = Msg::parse(&line) {
                    if m.verb == "CANCEL" && m.get_u64("task") == Some(self.task) {
                        self.cancelled = true;
                        self.grace_ms = m.get_u64("grace").map(|s| s.saturating_mul(1000));
                        if let Some(s) = self.lanes.set.as_ref() {
                            s.cancel.store(true, Ordering::Relaxed);
                        }
                        continue;
                    }
                    if m.verb == "TOOLCALL" && m.get_u64("task") == Some(self.task) {
                        // `agent` 已经结束了还来的（不该有）：留给下一次
                        self.opts.deferred.push_back(line);
                        continue;
                    }
                }
                self.serve_while_waiting(Some(line));
            }
            self.serve_while_waiting(None);
            self.heartbeat();
            self.idle();
        }
        if let Some(s) = self.lanes.set.as_mut() {
            s.cancel.store(false, Ordering::Relaxed);
        }
    }

    /// 模型要的一个工具调用（`TOOLCALL`）：能并发时起一条线做，返回 true；否则调用方照旧当场做
    pub(crate) fn tool_lane(&mut self, line: &str) -> bool {
        if !self.can_lane() {
            return false;
        }
        let Some(m) = Msg::parse(line) else {
            return false;
        };
        // 终端只有一个：读终端的调用当场做（控制面也不会把它和别的调用放在同一批里）
        let name = m.get_text("name").unwrap_or_default();
        if matches!(name.as_str(), "stdin@" | "key@" | "tty!") {
            return false;
        }
        let call = m.get_u64("call").unwrap_or(0);
        self.spawn_lane(TOOL_LANE_SEQ | call, Job::Tool(line.to_string()))
    }

    /// `par`：每条线一个线程。不能并发时返回 None（虚拟机按顺序跑）
    pub(crate) fn par_lanes(
        &mut self,
        p: &Program,
        lanes: &[ak_vm::Lane],
        lim: &Limits,
    ) -> Option<Vec<ak_vm::LaneOut>> {
        if !self.can_lane() || lanes.len() < 2 || self.lanes.set.is_some() {
            return None;
        }
        // 服务型 Pod 的请求：线号不够分时按顺序跑
        if self.sub_lane(lanes.len() as u64).is_none() {
            return None;
        }
        let base = self.opts.seq;
        let n = lanes.len();
        let mut outs: Vec<Option<ak_vm::LaneOut>> = (0..n).map(|_| None).collect();
        self.lanes.set = Some(Box::new(LaneSet {
            cancel: AtomicBool::new(false),
            active: 0,
            outs: (0..n).map(|_| None).collect(),
            next: 1,
        }));
        for (i, l) in lanes.iter().enumerate() {
            let seq = base + i as u64 * LANE_BLOCK;
            let job = Job::Par {
                prog: p as *const Program as usize,
                lane: l.clone(),
                lim: *lim,
            };
            if !self.spawn_lane(seq, job) {
                outs[i] = Some(ak_vm::LaneOut {
                    result: Err(ak_vm::LaneError::Fatal(
                        "par: cannot start a lane thread".into(),
                    )),
                    out: String::new(),
                    fuel_used: 0,
                });
            }
        }
        self.join_lanes(false);
        let set = self.lanes.set.take();
        if let Some(set) = set {
            for (i, o) in set.outs.into_iter().enumerate() {
                if let Some(o) = o {
                    outs[i] = Some(o);
                }
            }
        }
        // 后面的调用接在所有线的编号块之后
        self.opts.seq = base + n as u64 * LANE_BLOCK;
        let cancelled = self.cancelled;
        Some(
            outs.into_iter()
                .map(|o| {
                    o.unwrap_or_else(|| ak_vm::LaneOut {
                        result: Err(ak_vm::LaneError::Fatal(if cancelled {
                            CANCELLED.into()
                        } else {
                            "par: lane ended without a result".into()
                        })),
                        out: String::new(),
                        fuel_used: 0,
                    })
                })
                .collect(),
        )
    }
}

/// 线程：拿锁做出线的宿主，做完把结果交回发起方
fn lane_thread(addr: usize, rt: &'static dyn Runtime, k: u64, seq: u64, job: Job) {
    rt.lock();
    // SAFETY: 发起方的宿主在所有线结束之前一直在（它在 join_lanes 里等）；拿着大锁时才碰它
    unsafe {
        let parent = &mut *(addr as *mut TaskHost<'static>);
        let mailbox = lane_key(parent.task, k);
        let limit = match &job {
            Job::Par { .. } => seq + LANE_BLOCK,
            Job::Tool(_) => 0,
        };
        let mut h = parent.lane_host(k, seq, limit);
        match job {
            Job::Par { prog, lane, lim } => {
                let p = &*(prog as *const Program);
                let out = concurrent::run_lane_unlocked(p, &lane, &lim, &mut h, rt);
                drop(h);
                if let Some(s) = parent.lanes.set.as_mut() {
                    if let Some(slot) = s.outs.get_mut(lane.index) {
                        *slot = Some(out);
                    }
                }
            }
            Job::Tool(line) => {
                if let Some(m) = Msg::parse(&line) {
                    let call = m.get_u64("call").unwrap_or(0);
                    let r = h.model_tool(&m);
                    let l = Line::new("TOOLRESULT")
                        .num("task", h.task)
                        .num("call", call);
                    h.link.write_str(&match r {
                        Ok(t) => l.kv("status", "ok").text("text", &t).finish(),
                        Err(e) => l.kv("status", "err").text("text", &e).finish(),
                    });
                }
                drop(h);
            }
        }
        parent.io.mail.remove(&mailbox);
        if let Some(s) = parent.lanes.set.as_mut() {
            s.active = s.active.saturating_sub(1);
        }
    }
    rt.notify();
    rt.unlock();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lane_keys_and_seq_blocks() {
        assert_eq!(lane_key(7, 0), 7);
        assert_ne!(lane_key(7, 1), lane_key(7, 2));
        assert_ne!(lane_key(7, 1), 7);
        // 编号块：第 i 条线的编号落在自己的块里，彼此不重叠
        let base = 41u64;
        let a = base + 1 + LANE_BLOCK * 0 + 5;
        let b = base + 1 + LANE_BLOCK;
        assert!(a < b);
        assert!(TOOL_LANE_SEQ > base + 16 * LANE_BLOCK);
    }
}
