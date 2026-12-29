//! 抢占式调度器：内核线程、每个 CPU 一个运行队列、定时器驱动的时间片、优先级、睡眠/唤醒、空闲 `hlt`。
//!
//! ## 任务接口（给以后的用户态进程用）
//!
//! 调度的单位是内核线程（[`Thread`]）：一块自己的内核栈、保存的现场（切换时只存被调用者保存的
//! 寄存器和 RFLAGS，栈指针记在 `Thread::rsp`）、优先级、可选的 CPU 绑定。内核目标是软浮点
//! （x86_64-unknown-none 不用 SSE），所以切换线程时不存 FPU/SSE 状态；用户态进程的 FPU/SSE 状态
//! 由进程自己在进出用户态时 `fxrstor` / `fxsave`（见 process.rs），中间换了线程也不要紧。
//!
//! - [`spawn`]`(名字, 优先级, 绑定的 CPU, 闭包)`：建线程放进运行队列，返回线程号；闭包返回线程就退出；
//! - [`yield_now`]：让出 CPU（还是就绪的，排到同优先级的队尾）；
//! - [`wait_until`]`(键, 条件, 超时)`：条件不成立就睡在“键”（任意地址）上，直到有人 [`wake`]`(键)` 或超时；
//!   条件在调度器锁里检查，唤醒方先改条件再唤醒，不会丢唤醒；
//! - [`sleep_ms`]：睡指定的毫秒数，不占 CPU；
//! - [`Event`]：事件计数（eventcount），`wait(看到的计数, 超时)` / `notify()`；
//! - [`Mutex`]：睡眠锁，拿不到就睡（持锁时可以被抢占、可以睡眠）；
//! - [`exit`]：结束当前线程（栈在切走之后由下一个线程释放）。
//!
//! 用户态进程跑在这些线程里：节点 agent 给每个用户态程序的 Pod 起一个任务线程，线程关中断、
//! 装上进程的 CR3 和 FPU 状态、在每 CPU 数据（[`PerCpu`]）里记下自己的栈指针和进程的现场，
//! `swapgs` 以后 `iretq` 进用户态。系统调用（SYSCALL）、异常和中断（包括时钟中断）从用户态进来时
//! 先 `swapgs`，在每个 CPU 自己的 TSS.rsp0 中转栈上把现场存进进程，然后直接切回那个线程的栈，
//! 从“进用户态”的调用返回（见 process.rs）。所以用户程序和内核线程一样被同一个时钟中断抢占：
//! 线程回到内核以后在 [`preempt_point`] 让出 CPU；切换线程时不用改 rsp0。
//! 阻塞的系统调用（`sleep`、等标准输入）就用上面的 `sleep_ms` / `Event`。
//!
//! ## 优先级
//!
//! 0 最高。0 给内核自己的线程（节点 agent 的分发线程、网络），1–3 给 Pod：控制面在 RUN 里带
//! `prio=`（PriorityClass 的值和 QoS 等级换算出来，见 ak-controller 的 `scheduler.rs`）。
//! 挑线程时严格按优先级，同一级里轮转；为了不让低优先级饿死，排队等了 [`AGE_MS`] 的线程每等
//! 这么久有效优先级升一级（最多升到 1，不会和内核线程抢）。
//!
//! ## 运行队列和负载均衡
//!
//! 每个 CPU 一个按优先级分级的队列，整个调度器一把关中断的自旋锁（CPU 不多，一把锁足够简单可靠）。
//! 线程变成就绪时放到：绑定的 CPU → 它上次跑的 CPU（空闲的话）→ 任意空闲 CPU → 排队最短的 CPU，
//! 目标 CPU 在空闲或者要被抢占时发调度 IPI。CPU 自己的队列空了就从排队最长的 CPU 偷一个没绑定的线程。
//!
//! ## 时间片和抢占
//!
//! 每个 CPU 的 APIC 定时器 [`HZ`] 次每秒；每次时钟中断当前线程的时间片减一，用完（[`SLICE_TICKS`]）
//! 或者有更高优先级的线程就绪时，在中断返回前（`idt.rs` 的 `ak_irq` 末尾调 [`preempt`]）换线程。
//! 被打断的线程的现场（中断帧 + 全部通用寄存器）就在它自己的栈上，换回来时从中断里 `iretq` 接着跑。
//! 持有自旋锁时中断是关着的，所以不会在自旋锁里被抢占。
use crate::sync::SpinLock;
use alloc::boxed::Box;
use alloc::collections::{BTreeMap, VecDeque};
use alloc::string::String;
use alloc::vec::Vec;
use core::arch::global_asm;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

pub const MAX_CPUS: usize = 16;
/// 时钟中断频率
pub const HZ: u64 = 100;
pub const TICK_MS: u64 = 1000 / HZ;
/// 时间片（时钟中断数）
pub const SLICE_TICKS: u32 = 2;
/// 优先级级数（0 最高）
pub const LEVELS: usize = 4;
/// 排队这么久有效优先级升一级
pub const AGE_MS: u64 = 100;
const STACK_SIZE: usize = 256 * 1024;

pub type Tid = u32;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum State {
    Ready,
    Running,
    /// 睡在某个键上（键 0 表示纯睡眠），`wake_at` 非 0 时到点自己醒
    Blocked,
    Dead,
}

pub struct Thread {
    pub id: Tid,
    pub name: String,
    rsp: u64,
    /// 线程栈（带保护页，见 kstack.rs）
    stack: Option<crate::kstack::Stack>,
    pub state: State,
    pub prio: u8,
    /// 优先级继承：比它优先级高的线程在等它拿着的睡眠锁时，临时升到那个优先级（LEVELS 表示没有）
    boost: u8,
    pub pin: Option<usize>,
    cpu: usize,
    key: usize,
    wake_at: u64,
    /// 进入就绪队列的时间（毫秒），老化用
    ready_at: u64,
    entry: Option<Box<dyn FnOnce() + Send>>,
    idle: bool,
    /// 跑了多少个时钟中断
    pub ticks: u64,
    /// 被换上 CPU 的次数
    pub runs: u64,
    /// 被抢占（时间片用完或让给高优先级）的次数
    pub preempted: u64,
}

/// 每个 CPU 的数据，GS 基址指向它的别名地址（`gs:[0]` 是自己的别名地址；用户态陷入时 CR3 还是
/// 进程的，入口汇编在换 CR3 之前就经 GS 访问它，见 paging.rs）。
///
/// 接着的三个字段给用户态进程的进出内核用（process.rs 的汇编按 [`OFF_USER_KRSP`] 这些偏移经 GS 访问）：
/// 进用户态的那个内核线程的栈指针、当前进程的寄存器现场、SYSCALL 入口暂存的用户栈指针。
/// 用户态时 GS 基址是用户的（进出时 `swapgs`），这块数据的地址在 KERNEL_GS_BASE 里。
#[repr(C)]
pub struct PerCpu {
    self_ptr: u64,
    pub user_krsp: u64,
    pub user_ctx: u64,
    pub user_scratch: u64,
    /// 要进用户态的进程的 CR3（进用户态的汇编最后一步装上）
    pub user_cr3: u64,
    /// 进用户态前、回来后各加一（奇数表示正在用户态跑 `user_cr3`）：TLB 击落用（process.rs 的 shootdown）
    pub user_seq: AtomicU64,
    pub index: usize,
    pub apic_id: u32,
    pub online: AtomicBool,
    current: Tid,
    idle: Tid,
    need_resched: AtomicBool,
    slice: u32,
    /// 切走的线程已经死了：切过去之后由新线程释放它
    dead: Option<Tid>,
    pub ticks: AtomicU64,
    pub idle_ticks: AtomicU64,
    pub switches: AtomicU64,
    /// 正在 `hlt`
    halted: AtomicBool,
    /// 这个 CPU 的 APIC 定时器开了
    timer_on: AtomicBool,
}

impl PerCpu {
    const fn new() -> PerCpu {
        PerCpu {
            self_ptr: 0,
            user_krsp: 0,
            user_ctx: 0,
            user_scratch: 0,
            user_cr3: 0,
            user_seq: AtomicU64::new(0),
            index: 0,
            apic_id: 0,
            online: AtomicBool::new(false),
            current: 0,
            idle: 0,
            need_resched: AtomicBool::new(false),
            slice: SLICE_TICKS,
            dead: None,
            ticks: AtomicU64::new(0),
            idle_ticks: AtomicU64::new(0),
            switches: AtomicU64::new(0),
            halted: AtomicBool::new(false),
            timer_on: AtomicBool::new(false),
        }
    }
}

pub const OFF_USER_KRSP: usize = core::mem::offset_of!(PerCpu, user_krsp);
pub const OFF_USER_CTX: usize = core::mem::offset_of!(PerCpu, user_ctx);
pub const OFF_USER_SCRATCH: usize = core::mem::offset_of!(PerCpu, user_scratch);
pub const OFF_USER_CR3: usize = core::mem::offset_of!(PerCpu, user_cr3);

static mut CPUS: [PerCpu; MAX_CPUS] = [const { PerCpu::new() }; MAX_CPUS];
/// 上线了的 CPU 数
pub static NCPUS: AtomicUsize = AtomicUsize::new(1);
static STARTED: AtomicBool = AtomicBool::new(false);
pub static PREEMPTIONS: AtomicU64 = AtomicU64::new(0);
pub static STEALS: AtomicU64 = AtomicU64::new(0);

struct Sched {
    threads: BTreeMap<Tid, Box<Thread>>,
    queues: [[VecDeque<Tid>; LEVELS]; MAX_CPUS],
    /// 有到点时间的睡眠线程
    timed: Vec<Tid>,
    next_id: Tid,
}

static SCHED: SpinLock<Sched> = SpinLock::new(Sched {
    threads: BTreeMap::new(),
    queues: [const { [const { VecDeque::new() }; LEVELS] }; MAX_CPUS],
    timed: Vec::new(),
    next_id: 1,
});

pub fn cpu(i: usize) -> &'static PerCpu {
    unsafe { &(*core::ptr::addr_of!(CPUS))[i] }
}

#[allow(clippy::mut_from_ref)]
fn cpu_mut(i: usize) -> &'static mut PerCpu {
    unsafe { &mut (*core::ptr::addr_of_mut!(CPUS))[i] }
}

/// 当前 CPU 的编号（0 是启动处理器）。
#[inline]
pub fn this_cpu() -> usize {
    let p: u64;
    unsafe {
        core::arch::asm!("mov {}, gs:[0]", out(reg) p, options(nostack, readonly, preserves_flags))
    };
    if p == 0 {
        return 0;
    }
    unsafe { (*(p as *const PerCpu)).index }
}

/// 把 GS 基址指向第 `i` 个 CPU 的数据（每个 CPU 上线时调一次，要在任何每 CPU 访问之前）。
pub fn set_gs(i: usize, apic_id: u32) {
    let c = cpu_mut(i);
    c.self_ptr = crate::paging::alias(c as *const PerCpu as u64);
    c.index = i;
    c.apic_id = apic_id;
    unsafe { crate::io::wrmsr(0xC000_0101, c.self_ptr) };
}

/// 只记下第 `i` 个 CPU 的编号和 APIC ID（启动 AP 之前由启动处理器填）。
pub fn set_gs_slot(i: usize, apic_id: u32) {
    let c = cpu_mut(i);
    c.self_ptr = crate::paging::alias(c as *const PerCpu as u64);
    c.index = i;
    c.apic_id = apic_id;
}

pub fn started() -> bool {
    STARTED.load(Ordering::Acquire)
}

fn now() -> u64 {
    crate::clock::millis()
}

// ------------------------------------------------------------------ 上下文切换

global_asm!(
    r#"
    .section .text
    .global ak_switch
// ak_switch(rdi = 存旧栈指针的地方, rsi = 新栈指针)
ak_switch:
    push rbp
    push rbx
    push r12
    push r13
    push r14
    push r15
    pushfq
    mov [rdi], rsp
    mov rsp, rsi
    popfq
    pop r15
    pop r14
    pop r13
    pop r12
    pop rbx
    pop rbp
    ret

// 新线程第一次被换上来时从这里开始（栈上是 ak_switch 弹出的现场，返回地址指向这里）
ak_thread_start:
    and rsp, -16
    call ak_thread_entry
    ud2
"#
);

extern "C" {
    fn ak_switch(old: *mut u64, new: u64);
    fn ak_thread_start();
}

/// 新线程的入口：先把调度器锁放掉（切换时锁是换走的那个线程拿着的），开中断，跑闭包。
#[no_mangle]
extern "C" fn ak_thread_entry() -> ! {
    let c = this_cpu();
    let f = {
        let s = unsafe { SCHED.get_unchecked() };
        after_switch(s, c);
        let id = cpu(c).current;
        s.threads.get_mut(&id).and_then(|t| t.entry.take())
    };
    unsafe { SCHED.raw_unlock() };
    crate::sync::irq_restore(true);
    if let Some(f) = f {
        f();
    }
    exit()
}

/// 切换之后（在新线程的栈上、还拿着调度器锁）：释放上一个死掉的线程。
fn after_switch(s: &mut Sched, c: usize) {
    if let Some(dead) = cpu_mut(c).dead.take() {
        s.threads.remove(&dead);
    }
}

// ------------------------------------------------------------------ 初始化

/// 启动处理器：把正在跑的启动流程登记成线程（`boot`，优先级 0），建每个 CPU 的空闲线程。
/// 之后才能 spawn；定时器在 [`start`] 里打开。
pub fn init_bsp() {
    let mut s = SCHED.lock();
    let boot = new_thread(&mut s, "boot", 0, Some(0), None, false);
    s.threads.get_mut(&boot).unwrap().state = State::Running;
    cpu_mut(0).current = boot;
    let idle = new_thread(&mut s, "idle0", (LEVELS - 1) as u8, Some(0), None, true);
    prepare_stack(&mut s, idle, idle_loop_entry);
    cpu_mut(0).idle = idle;
    cpu_mut(0).online.store(true, Ordering::Release);
}

fn idle_loop_entry() {
    idle_loop()
}

fn new_thread(
    s: &mut Sched,
    name: &str,
    prio: u8,
    pin: Option<usize>,
    entry: Option<Box<dyn FnOnce() + Send>>,
    idle: bool,
) -> Tid {
    let id = s.next_id;
    s.next_id += 1;
    s.threads.insert(
        id,
        Box::new(Thread {
            id,
            name: name.into(),
            rsp: 0,
            stack: None,
            state: State::Ready,
            prio: prio.min(LEVELS as u8 - 1),
            boost: LEVELS as u8,
            pin,
            cpu: pin.unwrap_or(0),
            key: 0,
            wake_at: 0,
            ready_at: 0,
            entry,
            idle,
            ticks: 0,
            runs: 0,
            preempted: 0,
        }),
    );
    id
}

/// 给线程分一块栈，伪造一份 `ak_switch` 能弹出的现场：返回地址是 `ak_thread_start`，RFLAGS 关中断。
fn prepare_stack(s: &mut Sched, id: Tid, f: fn()) {
    let t = s.threads.get_mut(&id).unwrap();
    if t.entry.is_none() {
        t.entry = Some(Box::new(f));
    }
    let stack = crate::kstack::alloc(STACK_SIZE);
    let top = stack.top();
    unsafe {
        let mut sp = top as *mut u64;
        let mut push = |v: u64| {
            sp = sp.sub(1);
            *sp = v;
        };
        push(0); // 对齐
        push(ak_thread_start as *const () as u64);
        for _ in 0..6 {
            push(0); // rbp rbx r12 r13 r14 r15
        }
        push(0x2); // RFLAGS：IF=0
        t.rsp = sp as u64;
    }
    t.stack = Some(stack);
}

/// AP 上线：把 AP 的启动栈登记成它的空闲线程，打开它的定时器，进入空闲循环。不返回。
pub fn ap_enter(c: usize) -> ! {
    {
        let mut s = SCHED.lock();
        let name = alloc::format!("idle{c}");
        let idle = new_thread(&mut s, &name, (LEVELS - 1) as u8, Some(c), None, true);
        s.threads.get_mut(&idle).unwrap().state = State::Running;
        cpu_mut(c).idle = idle;
        cpu_mut(c).current = idle;
    }
    cpu(c).online.store(true, Ordering::Release);
    crate::sync::irq_restore(true);
    idle_loop()
}

/// 打开所有已上线 CPU 的时钟（启动处理器自己的；AP 在 ap_enter 里），开中断。
pub fn start() {
    STARTED.store(true, Ordering::Release);
    if crate::apic::enabled() {
        crate::apic::timer_periodic(1_000_000 / HZ);
        cpu(0).timer_on.store(true, Ordering::Relaxed);
        // 已经上线、在空闲循环里等着的 AP：发个 IPI 叫醒它们，在空闲循环里开自己的定时器
        for i in 1..NCPUS.load(Ordering::Relaxed) {
            crate::apic::send_ipi(cpu(i).apic_id, crate::apic::VEC_RESCHED);
        }
    }
    crate::sync::irq_restore(true);
}

// ------------------------------------------------------------------ 建线程、挑线程

/// 建一个内核线程。`prio` 0 最高；`pin` 绑定到某个 CPU（L2 沙箱的线程要绑在启动处理器上）。
pub fn spawn(name: &str, prio: u8, pin: Option<usize>, f: impl FnOnce() + Send + 'static) -> Tid {
    let mut s = SCHED.lock();
    let id = new_thread(&mut s, name, prio, pin, Some(Box::new(f)), false);
    prepare_stack(&mut s, id, || {});
    make_ready(&mut s, id);
    id
}

/// 线程变成就绪：挑一个 CPU 放进它的队列，需要的话叫醒那个 CPU。
fn make_ready(s: &mut Sched, id: Tid) {
    let n = NCPUS.load(Ordering::Relaxed);
    let (prio, pin, last) = {
        let t = s.threads.get_mut(&id).unwrap();
        t.state = State::Ready;
        t.ready_at = now();
        t.key = 0;
        t.wake_at = 0;
        (level(t) as u8, t.pin, t.cpu)
    };
    s.timed.retain(|&x| x != id);
    // 空闲：在跑空闲线程、而且队列里也没有别人在等（刚放进去还没来得及换上去的也算）
    let idle = |c: usize| {
        cpu(c).online.load(Ordering::Relaxed)
            && cpu(c).current == cpu(c).idle
            && s.queues[c].iter().all(|q| q.is_empty())
    };
    let target = match pin {
        Some(c) => c,
        None if last < n && idle(last) => last,
        None => (0..n)
            .filter(|&c| cpu(c).online.load(Ordering::Relaxed))
            .find(|&c| idle(c))
            .unwrap_or_else(|| {
                (0..n)
                    .filter(|&c| cpu(c).online.load(Ordering::Relaxed))
                    .min_by_key(|&c| s.queues[c].iter().map(|q| q.len()).sum::<usize>())
                    .unwrap_or(0)
            }),
    };
    let was_idle = idle(target);
    s.queues[target][prio as usize].push_back(id);
    // 目标 CPU 空闲，或者在跑更低优先级的线程：让它重新挑
    let cur = cpu(target).current;
    let cur_prio = s.threads.get(&cur).map(|t| level(t) as u8).unwrap_or(0);
    if was_idle || cur == cpu(target).idle || prio < cur_prio {
        cpu(target).need_resched.store(true, Ordering::Release);
        if target != this_cpu() && started() {
            crate::apic::send_ipi(cpu(target).apic_id, crate::apic::VEC_RESCHED);
        }
    }
}

/// 排在哪一级队列里：自己的优先级和继承来的优先级里高的那个。
fn level(t: &Thread) -> usize {
    t.prio.min(t.boost) as usize
}

/// 有效优先级：排队等得越久越高（最多升到 1）；继承来的优先级不老化。
fn effective(t: &Thread, now: u64) -> usize {
    let aged = (now.saturating_sub(t.ready_at) / AGE_MS) as usize;
    let own = if t.prio == 0 {
        0
    } else {
        (t.prio as usize).saturating_sub(aged).max(1)
    };
    own.min(t.boost as usize)
}

/// 从 CPU `c` 的队列里挑一个（挑走），没有就从别的 CPU 偷一个没绑定的。
/// 每一级只看队头（同一级里轮转），在各级队头里挑有效优先级最高的。
fn pick(s: &mut Sched, c: usize) -> Option<Tid> {
    let now = now();
    let mut best: Option<(usize, usize)> = None; // (有效优先级, 级)
    for (lvl, q) in s.queues[c].iter().enumerate() {
        if let Some(id) = q.front() {
            let e = effective(&s.threads[id], now);
            if best.is_none_or(|b| e < b.0) {
                best = Some((e, lvl));
            }
        }
    }
    if let Some((_, lvl)) = best {
        return s.queues[c][lvl].pop_front();
    }
    // 偷：从排队最长的 CPU 拿一个没绑定的
    let n = NCPUS.load(Ordering::Relaxed);
    let victim = (0..n)
        .filter(|&o| o != c)
        .max_by_key(|&o| s.queues[o].iter().map(|q| q.len()).sum::<usize>())?;
    for lvl in 0..LEVELS {
        let pos = s.queues[victim][lvl]
            .iter()
            .position(|id| s.threads[id].pin.is_none());
        if let Some(p) = pos {
            STEALS.fetch_add(1, Ordering::Relaxed);
            return s.queues[victim][lvl].remove(p);
        }
    }
    None
}

/// 换线程。调用前当前线程的状态已经设好（Running 表示还要接着跑，会放回队列）。
/// 要求中断已关、没拿调度器锁。
fn schedule() {
    SCHED.raw_lock();
    schedule_locked();
}

/// 同 [`schedule`]，但调用方已经拿着调度器锁（从改线程状态到切走之间不能放锁，
/// 否则别的 CPU 可能在这个线程还没切走时就把它唤醒并跑在同一块栈上）。返回时锁已经放了。
fn schedule_locked() {
    let c = this_cpu();
    let s = unsafe { SCHED.get_unchecked() };
    let prev = cpu(c).current;
    let prev_running = s
        .threads
        .get(&prev)
        .is_some_and(|t| t.state == State::Running);
    let prev_idle = prev == cpu(c).idle;
    let next = match pick(s, c) {
        Some(n) => {
            // 挑出来的比还想接着跑的当前线程优先级低：当前线程接着跑，挑出来的放回去
            let np = effective(&s.threads[&n], now());
            let pp = s.threads.get(&prev).map(|t| level(t)).unwrap_or(LEVELS);
            if prev_running && !prev_idle && np > pp {
                let lvl = level(&s.threads[&n]);
                s.queues[c][lvl].push_front(n);
                prev
            } else {
                n
            }
        }
        None if prev_running => prev,
        None => cpu(c).idle,
    };
    let pc = cpu_mut(c);
    pc.need_resched.store(false, Ordering::Relaxed);
    if next == prev {
        if let Some(t) = s.threads.get_mut(&prev) {
            t.state = State::Running;
        }
        pc.slice = SLICE_TICKS;
        unsafe { SCHED.raw_unlock() };
        return;
    }
    if prev_running && !prev_idle {
        // 还没跑完、被换下来：放回自己（或绑定的）CPU 的队尾
        let t = s.threads.get_mut(&prev).unwrap();
        t.state = State::Ready;
        t.ready_at = now();
        let lvl = level(t);
        let home = t.pin.unwrap_or(c);
        s.queues[home][lvl].push_back(prev);
    } else if prev_idle {
        s.threads.get_mut(&prev).unwrap().state = State::Ready;
    } else if s.threads.get(&prev).is_some_and(|t| t.state == State::Dead) {
        pc.dead = Some(prev);
    }
    let nt = s.threads.get_mut(&next).unwrap();
    nt.state = State::Running;
    nt.cpu = c;
    nt.runs += 1;
    let new_rsp = nt.rsp;
    pc.current = next;
    pc.slice = SLICE_TICKS;
    pc.switches.fetch_add(1, Ordering::Relaxed);
    let old: *mut u64 = &mut s.threads.get_mut(&prev).unwrap().rsp;
    unsafe { ak_switch(old, new_rsp) };
    // 又换回到这个线程（可能在别的 CPU 上）
    let c = this_cpu();
    after_switch(unsafe { SCHED.get_unchecked() }, c);
    unsafe { SCHED.raw_unlock() };
}

/// 关中断跑一次 schedule，再恢复中断。
fn reschedule() {
    let irq = crate::sync::irq_save();
    schedule();
    crate::sync::irq_restore(irq);
}

// ------------------------------------------------------------------ 让出、睡眠、唤醒

/// 让出 CPU：还是就绪的，排到同优先级的队尾。
pub fn yield_now() {
    if !started() {
        core::hint::spin_loop();
        return;
    }
    poll_timers();
    reschedule();
}

/// 当前线程的优先级（它新起的线程沿用）。
pub fn current_prio() -> u8 {
    let id = current();
    SCHED.lock().threads.get(&id).map(|t| t.prio).unwrap_or(2)
}

/// 当前线程号。
pub fn current() -> Tid {
    cpu(this_cpu()).current
}

/// 条件 `ready` 不成立就睡在 `key` 上，直到 [`wake`]`(key)` 或者 `timeout_ms` 毫秒（0 不限）过去。
/// `ready` 在调度器锁里调用：只能看原子变量或者自己持有的数据，不能再拿调度器锁。
/// 返回条件最后是否成立。
pub fn wait_until(key: usize, ready: impl Fn() -> bool, timeout_ms: u64) -> bool {
    if ready() {
        return true;
    }
    if !started() {
        // 调度器还没起来（启动早期）：只能忙等
        let deadline = now() + timeout_ms;
        while !ready() {
            if timeout_ms > 0 && now() >= deadline {
                return false;
            }
            core::hint::spin_loop();
        }
        return true;
    }
    let irq = crate::sync::irq_save();
    {
        SCHED.raw_lock();
        let s = unsafe { SCHED.get_unchecked() };
        if ready() {
            unsafe { SCHED.raw_unlock() };
            crate::sync::irq_restore(irq);
            return true;
        }
        let id = cpu(this_cpu()).current;
        let t = s.threads.get_mut(&id).unwrap();
        t.state = State::Blocked;
        t.key = key;
        t.wake_at = if timeout_ms > 0 {
            now() + timeout_ms
        } else {
            0
        };
        if timeout_ms > 0 {
            s.timed.push(id);
        }
        schedule_locked();
    }
    crate::sync::irq_restore(irq);
    ready()
}

/// 睡 `ms` 毫秒（不占 CPU）。
pub fn sleep_ms(ms: u64) {
    if ms == 0 {
        yield_now();
        return;
    }
    let deadline = now() + ms;
    while now() < deadline {
        let left = deadline - now();
        wait_until(0, || false, left.max(1));
    }
}

/// 叫醒睡在 `key` 上的所有线程。中断处理函数里也能调。
pub fn wake(key: usize) -> usize {
    if key == 0 {
        return 0;
    }
    let mut s = SCHED.lock();
    let ids: Vec<Tid> = s
        .threads
        .values()
        .filter(|t| t.state == State::Blocked && t.key == key)
        .map(|t| t.id)
        .collect();
    for &id in &ids {
        make_ready(&mut s, id);
    }
    ids.len()
}

/// 结束当前线程。
pub fn exit() -> ! {
    crate::sync::irq_save();
    {
        SCHED.raw_lock();
        let s = unsafe { SCHED.get_unchecked() };
        let id = cpu(this_cpu()).current;
        if let Some(t) = s.threads.get_mut(&id) {
            t.state = State::Dead;
        }
        schedule_locked();
    }
    unreachable!("dead thread scheduled again")
}

// ------------------------------------------------------------------ 中断里的部分

/// 时钟中断（每个 CPU 自己的）：记账、叫醒到点的睡眠线程、时间片用完就要求换线程。
pub fn timer_tick() {
    let c = this_cpu();
    let pc = cpu_mut(c);
    pc.ticks.fetch_add(1, Ordering::Relaxed);
    if !started() {
        return;
    }
    let mut s = SCHED.lock();
    let now = now();
    wake_due(&mut s, now);
    let cur = pc.current;
    if cur == pc.idle {
        pc.idle_ticks.fetch_add(1, Ordering::Relaxed);
        // 空闲：别的 CPU 有排队的就去偷
        let n = NCPUS.load(Ordering::Relaxed);
        let mine: usize = s.queues[c].iter().map(|q| q.len()).sum();
        let others = (0..n).filter(|&o| o != c).any(|o| {
            s.queues[o]
                .iter()
                .flatten()
                .any(|id| s.threads[id].pin.is_none())
                && s.queues[o].iter().map(|q| q.len()).sum::<usize>() > 0
        });
        if mine > 0 || others {
            pc.need_resched.store(true, Ordering::Relaxed);
        }
    } else if let Some(prio) = s.threads.get_mut(&cur).map(|t| {
        t.ticks += 1;
        level(t)
    }) {
        pc.slice = pc.slice.saturating_sub(1);
        if pc.slice == 0 {
            // 时间片用完：同优先级（或者老化到同一级以上）有人在等才换
            let waiting = s.queues[c]
                .iter()
                .flatten()
                .any(|id| effective(&s.threads[id], now) <= prio);
            if waiting {
                pc.need_resched.store(true, Ordering::Relaxed);
            } else {
                pc.slice = SLICE_TICKS;
            }
        }
    }
}

/// 叫醒到点的睡眠线程。
fn wake_due(s: &mut Sched, now: u64) {
    if s.timed.is_empty() {
        return;
    }
    let due: Vec<Tid> = s
        .timed
        .iter()
        .copied()
        .filter(|id| {
            s.threads
                .get(id)
                .is_some_and(|t| t.state == State::Blocked && t.wake_at != 0 && t.wake_at <= now)
        })
        .collect();
    for id in due {
        make_ready(s, id);
    }
    s.timed.retain(|id| {
        s.threads
            .get(id)
            .is_some_and(|t| t.state == State::Blocked && t.wake_at != 0)
    });
}

/// 没有时钟中断（`irq=poll`）时的兜底：在让出和空闲循环里检查到点的睡眠线程。
fn poll_timers() {
    if crate::apic::enabled() {
        return;
    }
    let mut s = SCHED.lock();
    wake_due(&mut s, now());
}

/// 让当前 CPU 下次中断返回前重新挑线程（调度 IPI）。
pub fn need_resched() {
    cpu(this_cpu()).need_resched.store(true, Ordering::Relaxed);
}

/// 中断返回前：要求换线程就换（中断还关着）。
pub fn preempt() {
    if !started() {
        return;
    }
    let c = this_cpu();
    if !cpu(c).need_resched.load(Ordering::Relaxed) {
        return;
    }
    let cur = cpu(c).current;
    if cur != cpu(c).idle {
        PREEMPTIONS.fetch_add(1, Ordering::Relaxed);
        let mut s = SCHED.lock();
        if let Some(t) = s.threads.get_mut(&cur) {
            t.preempted += 1;
        }
    }
    schedule();
}

/// 线程自己的抢占点（开着中断时调）：要求换线程（时间片用完、更高优先级的线程醒了）就换。
/// 用户态进程被时钟中断打断、回到它的内核线程以后在这里让出 CPU。
pub fn preempt_point() {
    let irq = crate::sync::irq_save();
    preempt();
    crate::sync::irq_restore(irq);
}

/// 当前 CPU 的每 CPU 数据（用户态进程的进出内核用）。
#[allow(clippy::mut_from_ref)]
pub fn this_percpu() -> &'static mut PerCpu {
    cpu_mut(this_cpu())
}

/// 空闲循环：有就绪的就换过去，没有就开中断 `hlt` 等下一个中断。
fn idle_loop() -> ! {
    loop {
        let c = this_cpu();
        if started() && crate::apic::enabled() && !cpu(c).timer_on.swap(true, Ordering::Relaxed) {
            crate::apic::timer_periodic(1_000_000 / HZ);
        }
        let irq = crate::sync::irq_save();
        let has = {
            SCHED.raw_lock();
            let s = unsafe { SCHED.get_unchecked() };
            let n = NCPUS.load(Ordering::Relaxed);
            let r = s.queues[c].iter().any(|q| !q.is_empty())
                || (0..n).any(|o| {
                    o != c
                        && s.queues[o]
                            .iter()
                            .flatten()
                            .any(|id| s.threads[id].pin.is_none())
                });
            unsafe { SCHED.raw_unlock() };
            r
        };
        if has && started() {
            schedule();
            crate::sync::irq_restore(irq);
            continue;
        }
        if !crate::apic::enabled() {
            // 没有中断：不能 hlt（没人叫醒），自己转着看到点的睡眠线程
            crate::sync::irq_restore(irq);
            poll_timers();
            core::hint::spin_loop();
            continue;
        }
        cpu(c).halted.store(true, Ordering::Relaxed);
        // sti 之后的下一条指令执行完才开中断，所以 sti; hlt 之间不会漏掉中断
        unsafe { core::arch::asm!("sti; hlt", options(nomem, nostack)) };
        cpu(c).halted.store(false, Ordering::Relaxed);
    }
}

// ------------------------------------------------------------------ 同步原语

/// 事件计数：等的一方先记下 [`Event::seq`]，检查条件，不成立再 `wait(看到的计数)`；
/// 通知的一方改完条件后 [`Event::notify`]。计数变了 wait 就返回，不会丢通知。
pub struct Event {
    seq: AtomicU64,
    waiters: AtomicUsize,
}

impl Event {
    pub const fn new() -> Event {
        Event {
            seq: AtomicU64::new(0),
            waiters: AtomicUsize::new(0),
        }
    }
    pub fn seq(&self) -> u64 {
        self.seq.load(Ordering::Acquire)
    }
    fn key(&self) -> usize {
        self as *const Event as usize
    }
    /// 计数还是 `seen` 就睡，最多 `timeout_ms`（0 不限）。返回计数是否变了。
    pub fn wait(&self, seen: u64, timeout_ms: u64) -> bool {
        self.waiters.fetch_add(1, Ordering::SeqCst);
        let r = wait_until(
            self.key(),
            || self.seq.load(Ordering::SeqCst) != seen,
            timeout_ms,
        );
        self.waiters.fetch_sub(1, Ordering::SeqCst);
        r
    }
    pub fn notify(&self) {
        self.seq.fetch_add(1, Ordering::SeqCst);
        if self.waiters.load(Ordering::SeqCst) > 0 {
            wake(self.key());
        }
    }
}

/// 当前线程要等 `owner` 拿着的锁：`owner` 的优先级比自己低就临时升到自己的级别
/// （在队列里排着的话挪到对应的那一级），免得中间优先级的线程一直占着 CPU、让锁迟迟放不掉。
fn inherit(owner: Tid) {
    let me = current();
    let mut s = SCHED.lock();
    let Some(mine) = s.threads.get(&me).map(|t| level(t)) else {
        return;
    };
    let Some(t) = s.threads.get_mut(&owner) else {
        return;
    };
    if level(t) <= mine {
        return;
    }
    let old = level(t);
    t.boost = mine as u8;
    if t.state == State::Ready {
        let n = NCPUS.load(Ordering::Relaxed);
        for c in 0..n {
            if let Some(p) = s.queues[c][old].iter().position(|&x| x == owner) {
                s.queues[c][old].remove(p);
                s.queues[c][mine].push_back(owner);
                let cur = cpu(c).current;
                let cur_lvl = s.threads.get(&cur).map(|t| level(t)).unwrap_or(0);
                if mine < cur_lvl || cur == cpu(c).idle {
                    cpu(c).need_resched.store(true, Ordering::Release);
                    if c != this_cpu() {
                        crate::apic::send_ipi(cpu(c).apic_id, crate::apic::VEC_RESCHED);
                    }
                }
                break;
            }
        }
    }
}

/// 锁放掉之后：去掉线程 `id` 继承来的优先级（它在队列里排着的话挪回自己那一级）。
fn unboost(id: Tid) {
    let mut s = SCHED.lock();
    let Some(t) = s.threads.get_mut(&id) else {
        return;
    };
    let old = level(t);
    t.boost = LEVELS as u8;
    let new = level(t);
    if t.state == State::Ready && old != new {
        let n = NCPUS.load(Ordering::Relaxed);
        for c in 0..n {
            if let Some(p) = s.queues[c][old].iter().position(|&x| x == id) {
                s.queues[c][old].remove(p);
                s.queues[c][new].push_back(id);
                break;
            }
        }
    }
}

/// 睡眠锁：拿不到就睡在锁上，放锁时叫醒等的线程。持锁时可以被抢占、可以睡眠，
/// 不能在中断处理函数里用。
pub struct Mutex {
    locked: AtomicBool,
    owner: core::sync::atomic::AtomicU32,
    /// 被等锁的线程升过优先级的那个线程（0 表示没有）
    boosted: core::sync::atomic::AtomicU32,
    waiters: AtomicUsize,
    pub contended: AtomicU64,
}

impl Mutex {
    pub const fn new() -> Mutex {
        Mutex {
            locked: AtomicBool::new(false),
            owner: core::sync::atomic::AtomicU32::new(0),
            boosted: core::sync::atomic::AtomicU32::new(0),
            waiters: AtomicUsize::new(0),
            contended: AtomicU64::new(0),
        }
    }
    fn key(&self) -> usize {
        self as *const Mutex as usize
    }
    pub fn try_lock(&self) -> bool {
        let ok = self
            .locked
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::Relaxed)
            .is_ok();
        if ok && started() {
            self.owner.store(current(), Ordering::Relaxed);
        }
        ok
    }
    pub fn lock(&self) {
        let mut spins = 0;
        loop {
            if self.try_lock() {
                return;
            }
            // 先转几圈（持锁的多半在别的 CPU 上很快就放），还拿不到再睡
            if spins < 64 && NCPUS.load(Ordering::Relaxed) > 1 {
                spins += 1;
                core::hint::spin_loop();
                continue;
            }
            self.contended.fetch_add(1, Ordering::Relaxed);
            self.waiters.fetch_add(1, Ordering::SeqCst);
            let owner = self.owner.load(Ordering::Relaxed);
            if owner != 0 && started() && self.locked.load(Ordering::SeqCst) {
                self.boosted.store(owner, Ordering::SeqCst);
                inherit(owner);
            }
            wait_until(self.key(), || !self.locked.load(Ordering::SeqCst), 0);
            self.waiters.fetch_sub(1, Ordering::SeqCst);
        }
    }
    pub fn unlock(&self) {
        self.owner.store(0, Ordering::Relaxed);
        self.locked.store(false, Ordering::SeqCst);
        let b = self.boosted.swap(0, Ordering::SeqCst);
        if b != 0 {
            unboost(b);
        }
        if started() && self.waiters.load(Ordering::SeqCst) > 0 {
            wake(self.key());
        }
    }
}

// ------------------------------------------------------------------ 统计

/// 占 CPU 最多的几个线程（不算空闲线程）：`名字(优先级/时钟中断数/被抢占次数)`，统计行用。
pub fn top(n: usize) -> String {
    let s = SCHED.lock();
    let mut v: Vec<&Thread> = s
        .threads
        .values()
        .map(|t| &**t)
        .filter(|t| !t.idle)
        .collect();
    v.sort_by_key(|t| core::cmp::Reverse(t.ticks));
    let parts: Vec<String> = v
        .iter()
        .take(n)
        .map(|t| alloc::format!("{}(p{}/{}t/{}x)", t.name, t.prio, t.ticks, t.preempted))
        .collect();
    alloc::format!("{} thread(s): {}", s.threads.len(), parts.join(" "))
}

pub fn ncpus() -> usize {
    NCPUS.load(Ordering::Relaxed)
}
