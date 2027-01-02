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
//! ## CPU 份额（按时间的加权公平调度）
//!
//! 同一个优先级里按 Pod 分组（[`set_group`]，Pod 的任务线程开始时设，它起的线程——Linux 程序的线程和进程——
//! 继承）加权公平地分 CPU 时间，和 Linux 的 CFS / cgroup 的 cpu.shares 一样：
//! - 权重按 `requests.cpu`：`max(2, 毫核 × 1024 / 1000)`（Kubernetes 给 cgroup 的 cpu.shares 的算法），
//!   没写 requests 的是 2；内核自己的线程（不在组里）是 1024；
//! - 每个组一个虚拟运行时间：每跑一个时钟中断加 `1024 × 1000 / 权重`，同一级的队列里先挑虚拟运行时间最小的组的线程，
//!   所以长期看各组拿到的 CPU 时间和权重成正比；组睡了一阵再醒来时虚拟运行时间提到最小值减一个时间片
//!   （不能攒着睡觉的时间一下子占满 CPU）；
//! - `limits.cpu` 是带宽上限（CFS 的 quota / period）：每 [`PERIOD_MS`] 毫秒最多跑 `毫核 × 周期 / 1000` 的时间
//!   （所有 CPU 上加起来），用完了这个组的线程到下一个周期之前都不挑（throttled），和 Linux 一样。
//! 不同优先级之间还是严格按优先级（加上老化），份额只在同一级里起作用。
//!
//! ## 运行队列和负载均衡
//!
//! 每个 CPU 一个按优先级分级的运行队列，各有自己的关中断自旋锁（[`RQ`]），没有全局的调度器锁：
//! 一个 CPU 挑线程、换线程只拿自己的队列锁，别的 CPU 的队列只 `try_lock`（偷、拉、比虚拟运行时间），
//! 所以几个 CPU 同时调度不互相排队。线程本身的状态是原子的（状态和“等待代数”合在一个 64 位里，
//! 唤醒用比较交换，只有一个唤醒方能把它从 Blocked 变成就绪）；线程表（按线程号找线程、统计用）、
//! 等待队列（按键散列的几个桶）、有到点时间的睡眠线程、CPU 份额的组各有自己的小锁。
//! 锁的顺序：线程表 → 运行队列（只阻塞地拿一把，别的都是 try_lock）→ 组；等待桶 → 到点表。
//!
//! 换线程时被换下去的线程标着 `on_cpu`，直到新线程在这个 CPU 上跑起来才清掉；唤醒方把它放进队列之前
//! 先等这个标记清掉（和 Linux 的 `ttwu` 等 `p->on_cpu` 一样），所以队列里的线程不会还在别的 CPU 上用着栈。
//!
//! - **唤醒时放在哪个 CPU**：绑定的 CPU → 它上次跑的 CPU（空闲的话；缓存是热的）→ 任意空闲 CPU →
//!   排队最短的 CPU，但上次跑的 CPU 只比最短的多一个时还放回那里（缓存亲和）。目标 CPU 空闲或者在跑
//!   优先级更低的线程时发调度 IPI；
//! - **空闲时偷**：CPU 自己的队列空了，就从排队最长的 CPU 偷一个没绑定的线程；
//! - **定时拉**：每 [`BALANCE_TICKS`] 个时钟中断看一眼，最忙的 CPU（排队的 + 正在跑的）比自己多两个以上时
//!   从它的队尾拉一个没绑定的线程过来（[`PULLS`]）；忙的 CPU 排着能挪走的线程、又有 CPU 停着没有时钟时，
//!   忙的那个发 IPI 叫醒它来偷（无时钟空闲的 CPU 自己不会醒来看）；
//! - **CPU 份额**：同一级里别的 CPU 上排着虚拟运行时间更小的组的线程（没绑定的）时，挑线程的 CPU 把它拿过来跑。
//!
//! ## 无时钟空闲
//!
//! 启动处理器（0 号 CPU）的时钟一直开着：它负责叫醒到点的睡眠线程、给 CPU 份额的组补配额。别的 CPU 进
//! 空闲循环、队列里没有线程时停掉自己的 APIC 定时器再 `hlt`（[`NOHZ`] 记次数），被调度 IPI 或者设备中断
//! 叫醒、要跑线程时再打开周期的时钟。命令行 `nohz=0` 时所有 CPU 一直有时钟。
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
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering};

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
/// CPU 带宽限制（`limits.cpu`）的周期
pub const PERIOD_MS: u64 = 100;
/// 不在组里的线程（内核自己的）的权重
pub const DEFAULT_WEIGHT: u64 = 1024;
/// 每隔几个时钟中断做一次定时的负载均衡（拉线程）
pub const BALANCE_TICKS: u64 = 4;
const STACK_SIZE: usize = 256 * 1024;

pub type Tid = u32;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum State {
    Ready,
    Running,
    /// 睡在某个键上（键 0 表示纯睡眠），`wake_at` 非 0 时到点自己醒
    Blocked,
    Dead,
    /// 唤醒方刚把它从 Blocked 拿出来、正要放进某个运行队列
    Waking,
}

impl State {
    fn bits(self) -> u64 {
        match self {
            State::Ready => 0,
            State::Running => 1,
            State::Blocked => 2,
            State::Dead => 3,
            State::Waking => 4,
        }
    }
    fn of(v: u64) -> State {
        match v & 0xff {
            0 => State::Ready,
            1 => State::Running,
            2 => State::Blocked,
            3 => State::Dead,
            _ => State::Waking,
        }
    }
}

/// 不在任何运行队列里
const NO_RQ: usize = usize::MAX;

pub struct Thread {
    pub id: Tid,
    pub name: String,
    /// 换下去时的栈指针（只有换它下去的 CPU 写、换它上来的 CPU 读，中间隔着 `on_cpu`）
    rsp: UnsafeCell<u64>,
    /// 线程栈（带保护页，见 kstack.rs）
    stack: Option<crate::kstack::Stack>,
    /// 低 8 位是 [`State`]，其余是等待代数（每睡一次加一：唤醒方按代数比较交换，旧的唤醒不会叫醒新的一次睡眠）
    st: AtomicU64,
    /// 正在某个 CPU 上（包括正在被换下去、栈还在用）
    on_cpu: AtomicBool,
    pub prio: u8,
    /// 优先级继承：比它优先级高的线程在等它拿着的睡眠锁时，临时升到那个优先级（LEVELS 表示没有）
    boost: AtomicU8,
    pub pin: Option<usize>,
    /// 上次跑的 CPU
    cpu: AtomicUsize,
    /// 排在哪个 CPU 的队列里（[`NO_RQ`] 表示不在；只在拿着那个队列的锁时改）
    rq: AtomicUsize,
    /// 排在第几级（拿着队列锁时改）
    lvl: AtomicUsize,
    key: AtomicUsize,
    wake_at: AtomicU64,
    /// 进入就绪队列的时间（毫秒），老化用
    ready_at: AtomicU64,
    entry: UnsafeCell<Option<Box<dyn FnOnce() + Send>>>,
    idle: bool,
    /// 跑了多少个时钟中断
    pub ticks: AtomicU64,
    /// 被换上 CPU 的次数
    pub runs: AtomicU64,
    /// 被抢占（时间片用完或让给高优先级）的次数
    pub preempted: AtomicU64,
    /// CPU 份额的组（0 是不在组里）
    group: AtomicU32,
}

unsafe impl Sync for Thread {}
unsafe impl Send for Thread {}

impl Thread {
    fn state(&self) -> State {
        State::of(self.st.load(Ordering::Acquire))
    }
    fn gen(&self) -> u64 {
        self.st.load(Ordering::Acquire) >> 8
    }
    /// 保留代数、换状态（只有自己、或者拿着唯一入口的一方调）
    fn set_state(&self, s: State) {
        let g = self.st.load(Ordering::Acquire) >> 8;
        self.st.store(g << 8 | s.bits(), Ordering::Release);
    }
    fn group(&self) -> u32 {
        self.group.load(Ordering::Relaxed)
    }
}

/// 线程的裸指针（运行队列、等待队列里存它；指向的线程在线程表里，死了、换下去以后才释放）
#[derive(Clone, Copy, PartialEq, Eq)]
struct P(*const Thread);
unsafe impl Send for P {}

impl P {
    fn t(&self) -> &'static Thread {
        unsafe { &*self.0 }
    }
}

/// CPU 份额的一个组（一个 Pod）
pub struct CpuGroup {
    /// 权重（`requests.cpu` 换算）
    pub weight: u64,
    /// 虚拟运行时间
    vruntime: u64,
    /// 每个周期最多跑多少个时钟中断（0 是不限）
    quota: u64,
    /// 这个周期已经跑了多少个时钟中断
    used: u64,
    period_start: u64,
    /// 属于它的线程数（没有了组就删掉）
    threads: u32,
    /// 跑了多少个时钟中断、被限流了多少个周期（统计）
    pub ticks: u64,
    pub throttled: u64,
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
    /// 当前线程（只在这个 CPU 上读写）
    cur: *const Thread,
    idle: Tid,
    idle_t: *const Thread,
    need_resched: AtomicBool,
    slice: u32,
    /// 切走的线程已经死了：切过去之后由新线程释放它
    dead: Option<Tid>,
    /// 刚被换下去的线程：换过去之后由新线程清它的 `on_cpu`
    prev: *const Thread,
    /// 当前线程的级别、是不是空闲线程（别的 CPU 唤醒线程时看要不要抢占这个 CPU，不碰线程本身）
    cur_level: AtomicU8,
    cur_idle: AtomicBool,
    pub ticks: AtomicU64,
    pub idle_ticks: AtomicU64,
    pub switches: AtomicU64,
    /// 正在 `hlt`
    halted: AtomicBool,
    /// 这个 CPU 的 APIC 定时器开了
    timer_on: AtomicBool,
    /// 无时钟空闲的次数（停掉定时器再 hlt）
    pub nohz: AtomicU64,
    /// 定时拉过来的线程数、从别的 CPU 偷来的线程数
    pub pulls: AtomicU64,
    pub steals: AtomicU64,
    /// 唤醒时放回上次跑的 CPU 的次数（缓存亲和）、放到别的 CPU 的次数
    pub wake_affine: AtomicU64,
    pub wake_remote: AtomicU64,
    /// 这个 CPU 收到的设备中断（MSI-X、IOAPIC）
    pub dev_irqs: AtomicU64,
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
            cur: core::ptr::null(),
            idle: 0,
            idle_t: core::ptr::null(),
            need_resched: AtomicBool::new(false),
            slice: SLICE_TICKS,
            dead: None,
            prev: core::ptr::null(),
            cur_level: AtomicU8::new(0),
            cur_idle: AtomicBool::new(false),
            ticks: AtomicU64::new(0),
            idle_ticks: AtomicU64::new(0),
            switches: AtomicU64::new(0),
            halted: AtomicBool::new(false),
            timer_on: AtomicBool::new(false),
            nohz: AtomicU64::new(0),
            pulls: AtomicU64::new(0),
            steals: AtomicU64::new(0),
            wake_affine: AtomicU64::new(0),
            wake_remote: AtomicU64::new(0),
            dev_irqs: AtomicU64::new(0),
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
/// 定时的负载均衡拉过来的线程数（所有 CPU）
pub static PULLS: AtomicU64 = AtomicU64::new(0);
/// 无时钟空闲的次数（所有 CPU）
pub static NOHZ: AtomicU64 = AtomicU64::new(0);
/// 命令行 `nohz=0`：所有 CPU 一直有时钟
static NOHZ_ON: AtomicBool = AtomicBool::new(true);

/// 一个 CPU 的运行队列：每一级一个先进先出的队列
struct Rq {
    q: [VecDeque<P>; LEVELS],
}

static RQ: [SpinLock<Rq>; MAX_CPUS] = [const {
    SpinLock::new(Rq {
        q: [const { VecDeque::new() }; LEVELS],
    })
}; MAX_CPUS];
/// 每个 CPU 的队列里排着几个线程、其中几个没绑定（能被偷、被拉走）：不拿锁就能看的近似值
static NR: [AtomicUsize; MAX_CPUS] = [const { AtomicUsize::new(0) }; MAX_CPUS];
static NR_FREE: [AtomicUsize; MAX_CPUS] = [const { AtomicUsize::new(0) }; MAX_CPUS];
/// 每个 CPU 排着的、正在跑的线程的组里最小的虚拟运行时间（u64::MAX 是没有）：0 号 CPU 算全局的最小值用
static MINVR: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(u64::MAX) }; MAX_CPUS];

/// 线程表：线程号 → 线程（Box 的地址不变，别的地方存裸指针）
static THREADS: SpinLock<BTreeMap<Tid, Box<Thread>>> = SpinLock::new(BTreeMap::new());
static NEXT_ID: AtomicU32 = AtomicU32::new(1);

/// CPU 份额的组
static GROUPS: SpinLock<BTreeMap<u32, CpuGroup>> = SpinLock::new(BTreeMap::new());
/// 有没有组（不拿锁就能看）
static HAVE_GROUPS: AtomicBool = AtomicBool::new(false);
/// 就绪的组里最小的虚拟运行时间（单调不减）：醒来的组从这里起算
static MIN_VR: AtomicU64 = AtomicU64::new(0);

/// 等待队列：按键散列的桶，每项 (键, 线程, 代数)
const WQ_BUCKETS: usize = 64;
struct Waiter {
    key: usize,
    t: P,
    gen: u64,
}
static WQ: [SpinLock<Vec<Waiter>>; WQ_BUCKETS] = [const { SpinLock::new(Vec::new()) }; WQ_BUCKETS];
/// 有到点时间的睡眠线程：(到点时刻, 线程, 代数)
static TIMED: SpinLock<Vec<(u64, P, u64)>> = SpinLock::new(Vec::new());
/// 最早的到点时刻（不拿锁就能看，没有时是 u64::MAX）
static NEXT_DUE: AtomicU64 = AtomicU64::new(u64::MAX);

fn bucket(key: usize) -> &'static SpinLock<Vec<Waiter>> {
    &WQ[(key >> 3).wrapping_mul(0x9E37_79B9) % WQ_BUCKETS]
}

/// 一个时钟中断记多少虚拟运行时间
fn vr_tick(weight: u64) -> u64 {
    DEFAULT_WEIGHT * 1000 / weight.max(1)
}

/// `requests.cpu`（毫核）→ 权重（Kubernetes 的 cpu.shares 算法）
pub fn weight_of(req_milli: u64) -> u64 {
    (req_milli * 1024 / 1000).max(2)
}

fn cur_thread() -> &'static Thread {
    unsafe { &*cpu(this_cpu()).cur }
}

/// 当前线程放进一个 CPU 份额的组（Pod 的任务线程开始时调；它之后起的线程继承这个组）。
/// `req_milli` 是 `requests.cpu`，`lim_milli` 是 `limits.cpu`（0 是不限）。
pub fn set_group(id: u32, req_milli: u64, lim_milli: u64) {
    let now = now();
    let quota = if lim_milli == 0 {
        0
    } else {
        (lim_milli * PERIOD_MS / 1000 / TICK_MS).max(1)
    };
    let me = cur_thread();
    let mut gs = GROUPS.lock();
    let min_vr = MIN_VR.load(Ordering::Relaxed);
    let g = gs.entry(id).or_insert(CpuGroup {
        weight: DEFAULT_WEIGHT,
        vruntime: min_vr,
        quota: 0,
        used: 0,
        period_start: now,
        threads: 0,
        ticks: 0,
        throttled: 0,
    });
    g.weight = weight_of(req_milli);
    g.quota = quota;
    HAVE_GROUPS.store(true, Ordering::Relaxed);
    let old = me.group();
    if old == id {
        return;
    }
    me.group.store(id, Ordering::Relaxed);
    if let Some(g) = gs.get_mut(&id) {
        g.threads += 1;
    }
    leave_group(&mut gs, old);
}

fn leave_group(gs: &mut BTreeMap<u32, CpuGroup>, id: u32) {
    if id == 0 {
        return;
    }
    if let Some(g) = gs.get_mut(&id) {
        g.threads = g.threads.saturating_sub(1);
        if g.threads == 0 {
            gs.remove(&id);
        }
    }
    HAVE_GROUPS.store(!gs.is_empty(), Ordering::Relaxed);
}

/// 组被限流了（这个周期的配额用完）
fn throttled(gs: &BTreeMap<u32, CpuGroup>, t: &Thread) -> bool {
    let id = t.group();
    id != 0
        && gs
            .get(&id)
            .is_some_and(|g| g.quota != 0 && g.used >= g.quota)
}

fn vr_of(gs: &BTreeMap<u32, CpuGroup>, t: &Thread) -> u64 {
    let id = t.group();
    let min = MIN_VR.load(Ordering::Relaxed);
    if id == 0 {
        min
    } else {
        gs.get(&id).map(|g| g.vruntime).unwrap_or(min)
    }
}

/// 当前线程所在组的 CPU 统计：(权重, 每个周期的配额毫秒（0 是不限）, 跑了多少毫秒, 被限流的周期数)
pub fn group_stats() -> Option<(u64, u64, u64, u64)> {
    let id = cur_thread().group();
    let gs = GROUPS.lock();
    gs.get(&id)
        .map(|g| (g.weight, g.quota * TICK_MS, g.ticks * TICK_MS, g.throttled))
}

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

/// 命令行 `nohz=0`：关掉无时钟空闲
pub fn set_nohz(on: bool) {
    NOHZ_ON.store(on, Ordering::Relaxed);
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

/// 新线程的入口：先把这个 CPU 的队列锁放掉（切换时锁是换走的那个线程拿着的），开中断，跑闭包。
#[no_mangle]
extern "C" fn ak_thread_entry() -> ! {
    let c = this_cpu();
    let dead = after_switch(c);
    let f = unsafe { (*cpu(c).cur).entry.get().as_mut().unwrap().take() };
    unsafe { RQ[c].raw_unlock() };
    reap(dead);
    crate::sync::irq_restore(true);
    if let Some(f) = f {
        f();
    }
    exit()
}

/// 切换之后（在新线程的栈上、还拿着这个 CPU 的队列锁）：被换下去的线程不再用它的栈了（清 `on_cpu`），
/// 返回要释放的死线程（放开队列锁以后再释放：线程表的锁在队列锁前面）。
fn after_switch(c: usize) -> Option<Tid> {
    let pc = cpu_mut(c);
    let prev = core::mem::replace(&mut pc.prev, core::ptr::null());
    if !prev.is_null() {
        unsafe { (*prev).on_cpu.store(false, Ordering::Release) };
    }
    pc.dead.take()
}

/// 释放死掉的线程（栈、线程表里的项、组的计数）。调用时不拿队列锁。
fn reap(dead: Option<Tid>) {
    let Some(id) = dead else { return };
    let t = THREADS.lock().remove(&id);
    if let Some(t) = t {
        let g = t.group();
        if g != 0 {
            leave_group(&mut GROUPS.lock(), g);
        }
        drop(t);
    }
}

// ------------------------------------------------------------------ 初始化

/// 启动处理器：把正在跑的启动流程登记成线程（`boot`，优先级 0），建每个 CPU 的空闲线程。
/// 之后才能 spawn；定时器在 [`start`] 里打开。
pub fn init_bsp() {
    let boot = new_thread("boot", 0, Some(0), None, false);
    boot.t().set_state(State::Running);
    boot.t().on_cpu.store(true, Ordering::Relaxed);
    let pc = cpu_mut(0);
    pc.current = boot.t().id;
    pc.cur = boot.0;
    let idle = new_thread("idle0", (LEVELS - 1) as u8, Some(0), None, true);
    prepare_stack(idle, idle_loop_entry);
    pc.idle = idle.t().id;
    pc.idle_t = idle.0;
    pc.online.store(true, Ordering::Release);
}

fn idle_loop_entry() {
    idle_loop()
}

fn new_thread(
    name: &str,
    prio: u8,
    pin: Option<usize>,
    entry: Option<Box<dyn FnOnce() + Send>>,
    idle: bool,
) -> P {
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let t = Box::new(Thread {
        id,
        name: name.into(),
        rsp: UnsafeCell::new(0),
        stack: None,
        st: AtomicU64::new(State::Ready.bits()),
        on_cpu: AtomicBool::new(false),
        prio: prio.min(LEVELS as u8 - 1),
        boost: AtomicU8::new(LEVELS as u8),
        pin,
        cpu: AtomicUsize::new(pin.unwrap_or(0)),
        rq: AtomicUsize::new(NO_RQ),
        lvl: AtomicUsize::new(0),
        key: AtomicUsize::new(0),
        wake_at: AtomicU64::new(0),
        ready_at: AtomicU64::new(0),
        entry: UnsafeCell::new(entry),
        idle,
        ticks: AtomicU64::new(0),
        runs: AtomicU64::new(0),
        preempted: AtomicU64::new(0),
        group: AtomicU32::new(0),
    });
    let p = P(&*t as *const Thread);
    THREADS.lock().insert(id, t);
    p
}

/// 给线程分一块栈，伪造一份 `ak_switch` 能弹出的现场：返回地址是 `ak_thread_start`，RFLAGS 关中断。
/// 线程还没放进任何队列，只有调用方碰它。
fn prepare_stack(p: P, f: fn()) {
    let t = unsafe { &mut *(p.0 as *mut Thread) };
    if t.entry.get_mut().is_none() {
        *t.entry.get_mut() = Some(Box::new(f));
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
        *t.rsp.get_mut() = sp as u64;
    }
    t.stack = Some(stack);
}

/// AP 上线：把 AP 的启动栈登记成它的空闲线程，打开它的定时器，进入空闲循环。不返回。
pub fn ap_enter(c: usize) -> ! {
    {
        let name = alloc::format!("idle{c}");
        let idle = new_thread(&name, (LEVELS - 1) as u8, Some(c), None, true);
        idle.t().set_state(State::Running);
        idle.t().on_cpu.store(true, Ordering::Relaxed);
        let pc = cpu_mut(c);
        pc.idle = idle.t().id;
        pc.idle_t = idle.0;
        pc.current = idle.t().id;
        pc.cur = idle.0;
        pc.cur_idle.store(true, Ordering::Relaxed);
        pc.cur_level.store((LEVELS - 1) as u8, Ordering::Relaxed);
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

// ------------------------------------------------------------------ 建线程、放进队列

/// 建一个内核线程。`prio` 0 最高；`pin` 绑定到某个 CPU（L2 沙箱的线程要绑在启动处理器上）。
pub fn spawn(name: &str, prio: u8, pin: Option<usize>, f: impl FnOnce() + Send + 'static) -> Tid {
    let p = new_thread(name, prio, pin, Some(Box::new(f)), false);
    // CPU 份额的组：继承起它的线程的（Pod 的线程起的线程还在这个 Pod 里）
    let parent = if cpu(this_cpu()).cur.is_null() {
        0
    } else {
        cur_thread().group()
    };
    if parent != 0 {
        let mut gs = GROUPS.lock();
        if let Some(g) = gs.get_mut(&parent) {
            g.threads += 1;
            p.t().group.store(parent, Ordering::Relaxed);
        }
    }
    prepare_stack(p, || {});
    let id = p.t().id;
    make_ready(p);
    id
}

/// 一个 CPU 现在的负担：排队的 + 正在跑的（不算空闲线程）
fn load(c: usize) -> usize {
    NR[c].load(Ordering::Relaxed) + usize::from(!cpu(c).cur_idle.load(Ordering::Relaxed))
}

fn online(c: usize) -> bool {
    cpu(c).online.load(Ordering::Relaxed)
}

/// 空闲：在跑空闲线程、而且队列里也没有别人在等（刚放进去还没来得及换上去的也算）
fn idle_cpu(c: usize) -> bool {
    online(c) && cpu(c).cur_idle.load(Ordering::Relaxed) && NR[c].load(Ordering::Relaxed) == 0
}

/// 线程变成就绪：挑一个 CPU 放进它的队列，需要的话叫醒那个 CPU。调用方不拿任何队列锁；
/// 线程是新建的、或者调用方刚把它从 Blocked 换成 Waking（只有这一方能放它进队列）。
fn make_ready(p: P) {
    let t = p.t();
    // 它可能还在原来的 CPU 上被换下去（刚睡下就被叫醒）：等那个 CPU 不再用它的栈
    while t.on_cpu.load(Ordering::Acquire) {
        core::hint::spin_loop();
    }
    let n = NCPUS.load(Ordering::Relaxed);
    t.ready_at.store(now(), Ordering::Relaxed);
    t.key.store(0, Ordering::Relaxed);
    t.wake_at.store(0, Ordering::Relaxed);
    let group = t.group();
    // 睡了一阵的组醒来：虚拟运行时间不低于最小值减一个时间片（不能攒着睡觉的时间）
    if group != 0 {
        let floor = MIN_VR
            .load(Ordering::Relaxed)
            .saturating_sub(vr_tick(DEFAULT_WEIGHT) * SLICE_TICKS as u64);
        if let Some(g) = GROUPS.lock().get_mut(&group) {
            g.vruntime = g.vruntime.max(floor);
        }
    }
    let last = t.cpu.load(Ordering::Relaxed);
    let target = match t.pin {
        Some(c) => c,
        None if last < n && idle_cpu(last) => last,
        None => match (0..n).find(|&c| idle_cpu(c)) {
            Some(c) => c,
            None => {
                let best = (0..n)
                    .filter(|&c| online(c))
                    .min_by_key(|&c| load(c))
                    .unwrap_or(0);
                // 缓存亲和：上次跑的 CPU 只比最闲的多一个时还放回那里
                if last < n && online(last) && load(last) <= load(best) + 1 {
                    last
                } else {
                    best
                }
            }
        },
    };
    let me = this_cpu();
    if t.pin.is_none() {
        if target == last {
            cpu(me).wake_affine.fetch_add(1, Ordering::Relaxed);
        } else {
            cpu(me).wake_remote.fetch_add(1, Ordering::Relaxed);
        }
    }
    let lvl = level(t);
    {
        let mut rq = RQ[target].lock();
        let was_idle = idle_cpu(target);
        t.set_state(State::Ready);
        t.lvl.store(lvl, Ordering::Relaxed);
        t.rq.store(target, Ordering::Relaxed);
        rq.q[lvl].push_back(p);
        NR[target].fetch_add(1, Ordering::Relaxed);
        if t.pin.is_none() {
            NR_FREE[target].fetch_add(1, Ordering::Relaxed);
        }
        // 目标 CPU 空闲，或者在跑更低优先级的线程：让它重新挑
        let tc = cpu(target);
        let cur_lvl = tc.cur_level.load(Ordering::Relaxed) as usize;
        if was_idle || tc.cur_idle.load(Ordering::Relaxed) || lvl < cur_lvl {
            tc.need_resched.store(true, Ordering::Release);
            if target != me && started() {
                crate::apic::send_ipi(tc.apic_id, crate::apic::VEC_RESCHED);
            }
        }
    }
}

/// 排在哪一级队列里：自己的优先级和继承来的优先级里高的那个。
fn level(t: &Thread) -> usize {
    t.prio.min(t.boost.load(Ordering::Relaxed)) as usize
}

/// 有效优先级：排队等得越久越高（最多升到 1）；继承来的优先级不老化。
fn effective(t: &Thread, now: u64) -> usize {
    let aged = (now.saturating_sub(t.ready_at.load(Ordering::Relaxed)) / AGE_MS) as usize;
    let own = if t.prio == 0 {
        0
    } else {
        (t.prio as usize).saturating_sub(aged).max(1)
    };
    own.min(t.boost.load(Ordering::Relaxed) as usize)
}

/// 从队列 `c` 里拿走一个线程（拿着那个队列的锁）
fn dequeue(rq: &mut Rq, c: usize, lvl: usize, i: usize) -> Option<P> {
    let p = rq.q[lvl].remove(i)?;
    let t = p.t();
    t.rq.store(NO_RQ, Ordering::Relaxed);
    NR[c].fetch_sub(1, Ordering::Relaxed);
    if t.pin.is_none() {
        NR_FREE[c].fetch_sub(1, Ordering::Relaxed);
    }
    Some(p)
}

/// 一级队列里该挑谁：没被限流的线程里所在组的虚拟运行时间最小的（一样时按排队顺序）。返回队列里的位置。
fn candidate(gs: &BTreeMap<u32, CpuGroup>, q: &VecDeque<P>, steal: bool) -> Option<usize> {
    let mut best: Option<(u64, usize)> = None;
    for (i, p) in q.iter().enumerate() {
        let t = p.t();
        if (steal && t.pin.is_some()) || throttled(gs, t) {
            continue;
        }
        let vr = vr_of(gs, t);
        if best.is_none_or(|b| vr < b.0) {
            best = Some((vr, i));
        }
    }
    best.map(|b| b.1)
}

/// 从 CPU `c` 的队列里挑一个（挑走），没有就从别的 CPU 偷一个没绑定的（别的队列只 try_lock）。
/// 每一级只看队头（同一级里轮转），在各级队头里挑有效优先级最高的。
fn pick(rq: &mut Rq, c: usize) -> Option<P> {
    let now = now();
    let groups = HAVE_GROUPS.load(Ordering::Relaxed);
    let gs = GROUPS.lock();
    let mut best: Option<(usize, usize, usize)> = None; // (有效优先级, 级, 位置)
    for lvl in 0..LEVELS {
        if let Some(i) = candidate(&gs, &rq.q[lvl], false) {
            let e = effective(rq.q[lvl][i].t(), now);
            if best.is_none_or(|b| e < b.0) {
                best = Some((e, lvl, i));
            }
        }
    }
    let n = NCPUS.load(Ordering::Relaxed);
    // CPU 份额是全局的：别的 CPU 上排着同一级、虚拟运行时间更小的组的线程（没绑定的）时，把它拿过来跑
    //（每个 CPU 只看自己的队列的话，两个组各占一个 CPU 时就分不出权重）
    if groups && best.is_some() {
        let mine = best.map(|(e, lvl, i)| (e, vr_of(&gs, rq.q[lvl][i].t())));
        for o in (0..n).filter(|&o| o != c && NR_FREE[o].load(Ordering::Relaxed) > 0) {
            let Some(mut orq) = RQ[o].try_lock() else {
                continue;
            };
            let mut found: Option<(usize, usize)> = None;
            for lvl in 0..LEVELS {
                if let Some(i) = candidate(&gs, &orq.q[lvl], true) {
                    let t = orq.q[lvl][i].t();
                    let (e, vr) = (effective(t, now), vr_of(&gs, t));
                    if mine.is_some_and(|(me, mvr)| e < me || (e == me && vr < mvr)) {
                        found = Some((lvl, i));
                        break;
                    }
                }
            }
            if let Some((lvl, i)) = found {
                STEALS.fetch_add(1, Ordering::Relaxed);
                cpu(c).steals.fetch_add(1, Ordering::Relaxed);
                return dequeue(&mut orq, o, lvl, i);
            }
        }
    }
    if let Some((_, lvl, i)) = best {
        return dequeue(rq, c, lvl, i);
    }
    // 偷：从排队最长的 CPU 拿一个没绑定的
    let mut victims: Vec<usize> = (0..n)
        .filter(|&o| o != c && NR_FREE[o].load(Ordering::Relaxed) > 0)
        .collect();
    victims.sort_by_key(|&o| core::cmp::Reverse(NR[o].load(Ordering::Relaxed)));
    for o in victims {
        let Some(mut orq) = RQ[o].try_lock() else {
            continue;
        };
        for lvl in 0..LEVELS {
            if let Some(i) = candidate(&gs, &orq.q[lvl], true) {
                STEALS.fetch_add(1, Ordering::Relaxed);
                cpu(c).steals.fetch_add(1, Ordering::Relaxed);
                return dequeue(&mut orq, o, lvl, i);
            }
        }
    }
    None
}

/// 换线程。调用前当前线程的状态已经设好（Running 表示还要接着跑，会放回队列）。
/// 要求中断已关、没拿队列锁。
fn schedule() {
    RQ[this_cpu()].raw_lock();
    schedule_locked();
}

/// 同 [`schedule`]，但调用方已经拿着这个 CPU 的队列锁。返回时锁已经放了。
fn schedule_locked() {
    let c = this_cpu();
    let rq = unsafe { RQ[c].get_unchecked() };
    let pc = cpu_mut(c);
    let prev = P(pc.cur);
    let pt = prev.t();
    let prev_state = pt.state();
    let prev_running = prev_state == State::Running;
    let prev_idle = pt.idle;
    // 当前线程的组被限流了：不能接着跑
    let prev_throttled = pt.group() != 0 && throttled(&GROUPS.lock(), pt);
    let next = match pick(rq, c) {
        Some(n) => {
            // 挑出来的比还想接着跑的当前线程优先级低：当前线程接着跑，挑出来的放回去
            let np = effective(n.t(), now());
            let pp = level(pt);
            if prev_running && !prev_idle && !prev_throttled && np > pp {
                let nt = n.t();
                let lvl = level(nt);
                // 偷来的放进自己的队列（它没绑定，或者就绑在这个 CPU 上）
                nt.lvl.store(lvl, Ordering::Relaxed);
                nt.rq.store(c, Ordering::Relaxed);
                rq.q[lvl].push_front(n);
                NR[c].fetch_add(1, Ordering::Relaxed);
                if nt.pin.is_none() {
                    NR_FREE[c].fetch_add(1, Ordering::Relaxed);
                }
                prev
            } else {
                n
            }
        }
        None if prev_running && !prev_throttled => prev,
        None => P(pc.idle_t),
    };
    pc.need_resched.store(false, Ordering::Relaxed);
    if next == prev {
        if prev_state != State::Running && !prev_idle {
            pt.set_state(State::Running);
        }
        pc.slice = SLICE_TICKS;
        unsafe { RQ[c].raw_unlock() };
        return;
    }
    if prev_running && !prev_idle {
        // 还没跑完、被换下来：放回这个 CPU 的队尾（它在这里跑，所以没绑定、或者就绑在这里）
        pt.set_state(State::Ready);
        pt.ready_at.store(now(), Ordering::Relaxed);
        let lvl = level(pt);
        pt.lvl.store(lvl, Ordering::Relaxed);
        pt.rq.store(c, Ordering::Relaxed);
        rq.q[lvl].push_back(prev);
        NR[c].fetch_add(1, Ordering::Relaxed);
        if pt.pin.is_none() {
            NR_FREE[c].fetch_add(1, Ordering::Relaxed);
            // 有停着时钟在睡的 CPU：叫醒它来偷（它自己不会醒来看）
            kick_idle(c);
        }
    } else if prev_idle {
        pt.set_state(State::Ready);
    } else if prev_state == State::Dead {
        pc.dead = Some(pt.id);
    }
    let nt = next.t();
    // 无时钟空闲的 CPU 在中断里（hlt 被 IPI 或设备中断打断）直接换上线程：先把时钟打开
    if !nt.idle && !pc.timer_on.load(Ordering::Relaxed) && started() && crate::apic::enabled() {
        crate::apic::timer_periodic(1_000_000 / HZ);
        pc.timer_on.store(true, Ordering::Relaxed);
    }
    // 队列里的线程不会还在别的 CPU 上（唤醒方等过 on_cpu；被换下来放回队列的，在换它的 CPU 清掉 on_cpu
    // 之前那个队列一直锁着）；空闲线程只在自己的 CPU 上
    nt.on_cpu.store(true, Ordering::Relaxed);
    nt.set_state(State::Running);
    nt.cpu.store(c, Ordering::Relaxed);
    nt.runs.fetch_add(1, Ordering::Relaxed);
    let new_rsp = unsafe { *nt.rsp.get() };
    pc.prev = prev.0;
    pc.current = nt.id;
    pc.cur = next.0;
    pc.cur_idle.store(nt.idle, Ordering::Relaxed);
    pc.cur_level.store(level(nt) as u8, Ordering::Relaxed);
    pc.slice = SLICE_TICKS;
    pc.switches.fetch_add(1, Ordering::Relaxed);
    let old: *mut u64 = pt.rsp.get();
    // 当前线程在运行 L2 guest 的 vCPU（Intel）：在这个 CPU 上 VMCLEAR 它的 VMCS，到别的 CPU 上再 VMPTRLD
    crate::vmx::sched_out();
    unsafe { ak_switch(old, new_rsp) };
    // 又换回到这个线程（可能在别的 CPU 上；那个 CPU 换它上来时拿着的是那个 CPU 的队列锁）
    let c = this_cpu();
    let dead = after_switch(c);
    unsafe { RQ[c].raw_unlock() };
    reap(dead);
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
    let c = cpu(this_cpu());
    if c.cur.is_null() {
        return 2;
    }
    unsafe { (*c.cur).prio }
}

/// 当前线程号。
pub fn current() -> Tid {
    cpu(this_cpu()).current
}

/// 条件 `ready` 不成立就睡在 `key` 上，直到 [`wake`]`(key)` 或者 `timeout_ms` 毫秒（0 不限）过去。
/// `ready` 在等待桶的锁里调用：只能看原子变量或者自己持有的数据，不能再拿调度器的锁。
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
    let me = cur_thread();
    let p = P(me as *const Thread);
    let gen = me.gen() + 1;
    let b = bucket(key);
    b.raw_lock();
    // 唤醒方先改条件、再拿这个桶的锁：在桶锁里看条件就不会丢唤醒
    if ready() {
        unsafe { b.raw_unlock() };
        crate::sync::irq_restore(irq);
        return true;
    }
    me.st
        .store(gen << 8 | State::Blocked.bits(), Ordering::Release);
    me.key.store(key, Ordering::Relaxed);
    if key != 0 {
        unsafe { b.get_unchecked() }.push(Waiter { key, t: p, gen });
    }
    if timeout_ms > 0 {
        let at = now() + timeout_ms;
        me.wake_at.store(at, Ordering::Relaxed);
        TIMED.raw_lock();
        unsafe { TIMED.get_unchecked() }.push((at, p, gen));
        NEXT_DUE.fetch_min(at, Ordering::SeqCst);
        unsafe { TIMED.raw_unlock() };
    }
    unsafe { b.raw_unlock() };
    schedule();
    // 醒了（被叫醒或者到点）：把自己在桶和到点表里剩下的项去掉（之后谁也不再拿着指向自己的指针）
    if key != 0 {
        b.raw_lock();
        unsafe { b.get_unchecked() }.retain(|w| !(w.t == p && w.gen == gen));
        unsafe { b.raw_unlock() };
    }
    if timeout_ms > 0 {
        TIMED.raw_lock();
        unsafe { TIMED.get_unchecked() }.retain(|e| !(e.1 == p && e.2 == gen));
        unsafe { TIMED.raw_unlock() };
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

/// 把睡着的线程（代数 `gen`）换成 Waking：成功的一方负责把它放进队列
fn claim(t: &Thread, gen: u64) -> bool {
    t.st.compare_exchange(
        gen << 8 | State::Blocked.bits(),
        gen << 8 | State::Waking.bits(),
        Ordering::AcqRel,
        Ordering::Relaxed,
    )
    .is_ok()
}

/// 叫醒睡在 `key` 上的所有线程。中断处理函数里也能调。
pub fn wake(key: usize) -> usize {
    if key == 0 {
        return 0;
    }
    let mut woken: Vec<P> = Vec::new();
    {
        let mut b = bucket(key).lock();
        b.retain(|w| {
            if w.key != key {
                return true;
            }
            // 比较交换在桶锁里做：线程醒来以后要拿这把锁才能去掉自己的项，所以这时它还活着
            if claim(w.t.t(), w.gen) {
                woken.push(w.t);
            }
            false
        });
    }
    let n = woken.len();
    for p in woken {
        make_ready(p);
    }
    n
}

/// 结束当前线程。
pub fn exit() -> ! {
    crate::sync::irq_save();
    {
        let c = this_cpu();
        RQ[c].raw_lock();
        cur_thread().set_state(State::Dead);
        schedule_locked();
    }
    unreachable!("dead thread scheduled again")
}

// ------------------------------------------------------------------ 中断里的部分

/// 时钟中断（每个 CPU 自己的）：记账、叫醒到点的睡眠线程、时间片用完就要求换线程、定时的负载均衡。
pub fn timer_tick() {
    let c = this_cpu();
    let pc = cpu_mut(c);
    let tick = pc.ticks.fetch_add(1, Ordering::Relaxed) + 1;
    if !started() {
        return;
    }
    let now = now();
    wake_due(now);
    if c == 0 {
        refill(now);
    }
    let n = NCPUS.load(Ordering::Relaxed);
    let cur = P(pc.cur);
    let ct = cur.t();
    // 自己的队列里最小的虚拟运行时间（0 号 CPU 用它更新全局的最小值）
    if HAVE_GROUPS.load(Ordering::Relaxed) {
        let rq = RQ[c].lock();
        let gs = GROUPS.lock();
        let mut m = u64::MAX;
        for p in rq.q.iter().flatten().chain((!ct.idle).then_some(&cur)) {
            let g = p.t().group();
            if let Some(g) = gs.get(&g) {
                m = m.min(g.vruntime);
            }
        }
        MINVR[c].store(m, Ordering::Relaxed);
    } else {
        MINVR[c].store(u64::MAX, Ordering::Relaxed);
    }
    if ct.idle {
        pc.idle_ticks.fetch_add(1, Ordering::Relaxed);
        // 空闲：自己队列里有、或者别的 CPU 有能偷的就去挑
        let others = (0..n).any(|o| o != c && NR_FREE[o].load(Ordering::Relaxed) > 0);
        if NR[c].load(Ordering::Relaxed) > 0 || others {
            pc.need_resched.store(true, Ordering::Relaxed);
        }
        return;
    }
    ct.ticks.fetch_add(1, Ordering::Relaxed);
    let prio = level(ct);
    // CPU 份额：记虚拟运行时间和这个周期用掉的配额；配额用完就换下来
    let group = ct.group();
    if group != 0 {
        let mut over = false;
        if let Some(g) = GROUPS.lock().get_mut(&group) {
            g.vruntime += vr_tick(g.weight);
            g.ticks += 1;
            g.used += 1;
            if g.quota != 0 && g.used >= g.quota {
                if g.used == g.quota {
                    g.throttled += 1;
                }
                over = true;
            }
        }
        if over {
            pc.need_resched.store(true, Ordering::Relaxed);
        }
    }
    pc.slice = pc.slice.saturating_sub(1);
    if pc.slice == 0 {
        // 时间片用完：同优先级（或者老化到同一级以上）有人在等才换；有 CPU 份额的组时
        // 别的 CPU 上排着的（没绑定的）也算
        let mut waiting = {
            let rq = RQ[c].lock();
            rq.q.iter().flatten().any(|p| effective(p.t(), now) <= prio)
        };
        if !waiting && HAVE_GROUPS.load(Ordering::Relaxed) {
            waiting = (0..n).any(|o| o != c && NR_FREE[o].load(Ordering::Relaxed) > 0);
        }
        if waiting {
            pc.need_resched.store(true, Ordering::Relaxed);
        } else {
            pc.slice = SLICE_TICKS;
        }
    }
    if tick % BALANCE_TICKS == 0 {
        balance(c, n);
    }
}

/// 叫醒一个停着时钟在 `hlt` 的空闲 CPU（`c` 的队列里有能挪走的线程）
fn kick_idle(c: usize) {
    let n = NCPUS.load(Ordering::Relaxed);
    if let Some(o) =
        (0..n).find(|&o| o != c && idle_cpu(o) && cpu(o).halted.load(Ordering::Relaxed))
    {
        if started() {
            crate::apic::send_ipi(cpu(o).apic_id, crate::apic::VEC_RESCHED);
        }
    }
}

/// 定时的负载均衡：最忙的 CPU 比自己多两个以上时从它的队尾拉一个没绑定的线程过来；
/// 自己排着能挪走的线程、又有停着时钟在睡的 CPU 时，叫醒它来偷。中断里调（关着中断）。
fn balance(c: usize, n: usize) {
    let mine = load(c);
    if NR_FREE[c].load(Ordering::Relaxed) > 0 {
        kick_idle(c);
    }
    let Some(busiest) = (0..n)
        .filter(|&o| o != c && online(o) && NR_FREE[o].load(Ordering::Relaxed) > 0)
        .max_by_key(|&o| load(o))
    else {
        return;
    };
    if load(busiest) < mine + 2 {
        return;
    }
    let got = {
        let Some(mut orq) = RQ[busiest].try_lock() else {
            return;
        };
        let mut got = None;
        // 从最不急的一级、队尾拿（最近才排进去、缓存最冷的）
        'outer: for lvl in (0..LEVELS).rev() {
            for i in (0..orq.q[lvl].len()).rev() {
                if orq.q[lvl][i].t().pin.is_none() {
                    got = dequeue(&mut orq, busiest, lvl, i);
                    break 'outer;
                }
            }
        }
        got
    };
    let Some(p) = got else { return };
    PULLS.fetch_add(1, Ordering::Relaxed);
    cpu(c).pulls.fetch_add(1, Ordering::Relaxed);
    let t = p.t();
    let lvl = level(t);
    let mut rq = RQ[c].lock();
    t.lvl.store(lvl, Ordering::Relaxed);
    t.rq.store(c, Ordering::Relaxed);
    rq.q[lvl].push_back(p);
    NR[c].fetch_add(1, Ordering::Relaxed);
    NR_FREE[c].fetch_add(1, Ordering::Relaxed);
    let pc = cpu(c);
    if pc.cur_idle.load(Ordering::Relaxed) || lvl < pc.cur_level.load(Ordering::Relaxed) as usize {
        pc.need_resched.store(true, Ordering::Relaxed);
    }
}

/// CPU 带宽：过了一个周期的组重新给配额（被限流的线程又能挑了：叫排着它们的 CPU 重新挑），
/// 顺便更新最小的虚拟运行时间（0 号 CPU 的时钟中断里）
fn refill(now: u64) {
    if !HAVE_GROUPS.load(Ordering::Relaxed) {
        return;
    }
    let n = NCPUS.load(Ordering::Relaxed);
    let mut woke = false;
    {
        let mut gs = GROUPS.lock();
        for g in gs.values_mut() {
            if now >= g.period_start + PERIOD_MS {
                if g.quota != 0 && g.used >= g.quota {
                    woke = true;
                }
                g.used = 0;
                g.period_start = now - (now - g.period_start) % PERIOD_MS;
            }
        }
    }
    // 只看有线程在跑或者排队的组（睡着的组的虚拟运行时间不算）：各 CPU 在自己的时钟中断里算好
    let m = (0..n)
        .map(|c| MINVR[c].load(Ordering::Relaxed))
        .min()
        .unwrap_or(u64::MAX);
    if m != u64::MAX {
        MIN_VR.fetch_max(m, Ordering::Relaxed);
    }
    if woke {
        for c in 0..n {
            if NR[c].load(Ordering::Relaxed) > 0 {
                cpu(c).need_resched.store(true, Ordering::Release);
                if c != this_cpu() {
                    crate::apic::send_ipi(cpu(c).apic_id, crate::apic::VEC_RESCHED);
                }
            }
        }
    }
}

/// 叫醒到点的睡眠线程。
fn wake_due(now: u64) {
    if now < NEXT_DUE.load(Ordering::SeqCst) {
        return;
    }
    let mut due: Vec<P> = Vec::new();
    {
        let mut tm = TIMED.lock();
        tm.retain(|&(at, p, gen)| {
            if at > now {
                return true;
            }
            if claim(p.t(), gen) {
                due.push(p);
            }
            false
        });
        let next = tm.iter().map(|e| e.0).min().unwrap_or(u64::MAX);
        NEXT_DUE.store(next, Ordering::SeqCst);
    }
    for p in due {
        make_ready(p);
    }
}

/// 没有时钟中断（`irq=poll`）时的兜底：在让出和空闲循环里检查到点的睡眠线程。
fn poll_timers() {
    if crate::apic::enabled() {
        return;
    }
    wake_due(now());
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
    let ct = cur_thread();
    if !ct.idle {
        PREEMPTIONS.fetch_add(1, Ordering::Relaxed);
        ct.preempted.fetch_add(1, Ordering::Relaxed);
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

/// 空闲循环：有就绪的就换过去，没有就开中断 `hlt` 等下一个中断（不是 0 号 CPU 时先停掉自己的时钟）。
fn idle_loop() -> ! {
    loop {
        let c = this_cpu();
        let irq = crate::sync::irq_save();
        if started() && crate::apic::enabled() && !cpu(c).timer_on.swap(true, Ordering::Relaxed) {
            crate::apic::timer_periodic(1_000_000 / HZ);
        }
        let n = NCPUS.load(Ordering::Relaxed);
        let has = NR[c].load(Ordering::Relaxed) > 0
            || (0..n).any(|o| o != c && NR_FREE[o].load(Ordering::Relaxed) > 0);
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
        let pc = cpu(c);
        MINVR[c].store(u64::MAX, Ordering::Relaxed);
        // 无时钟空闲：0 号 CPU 管到点的睡眠线程和配额，别的 CPU 停掉自己的定时器（中断关着，停的时候
        // 不会有半截的时钟中断）；IPI、设备中断叫醒它以后上面再打开
        if c != 0
            && started()
            && NOHZ_ON.load(Ordering::Relaxed)
            && pc.timer_on.load(Ordering::Relaxed)
        {
            crate::apic::timer_stop();
            pc.timer_on.store(false, Ordering::Relaxed);
            pc.nohz.fetch_add(1, Ordering::Relaxed);
            NOHZ.fetch_add(1, Ordering::Relaxed);
        }
        pc.halted.store(true, Ordering::Relaxed);
        // 停时钟以后、hlt 之前有人放了线程进来（它看到的还不是 halted，可能没发 IPI）：再看一眼
        if NR[c].load(Ordering::Relaxed) > 0 || pc.need_resched.load(Ordering::Relaxed) {
            pc.halted.store(false, Ordering::Relaxed);
            crate::sync::irq_restore(irq);
            continue;
        }
        // sti 之后的下一条指令执行完才开中断，所以 sti; hlt 之间不会漏掉中断
        unsafe { core::arch::asm!("sti; hlt", options(nomem, nostack)) };
        pc.halted.store(false, Ordering::Relaxed);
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

/// 排着的线程换一级（继承优先级、去掉继承的优先级）：拿着线程表的锁（线程不会被释放），
/// 再拿它所在队列的锁，还在那里就挪过去
fn requeue_level(t: &Thread) {
    let r = t.rq.load(Ordering::Relaxed);
    if r == NO_RQ {
        return;
    }
    let mut rq = RQ[r].lock();
    if t.rq.load(Ordering::Relaxed) != r {
        return;
    }
    let old = t.lvl.load(Ordering::Relaxed);
    let new = level(t);
    if old == new {
        return;
    }
    let me = t as *const Thread;
    if let Some(p) = rq.q[old].iter().position(|x| x.0 == me) {
        let x = rq.q[old].remove(p).unwrap();
        rq.q[new].push_back(x);
        t.lvl.store(new, Ordering::Relaxed);
        let pc = cpu(r);
        let cur_lvl = pc.cur_level.load(Ordering::Relaxed) as usize;
        if new < cur_lvl || pc.cur_idle.load(Ordering::Relaxed) {
            pc.need_resched.store(true, Ordering::Release);
            if r != this_cpu() {
                crate::apic::send_ipi(pc.apic_id, crate::apic::VEC_RESCHED);
            }
        }
    }
}

/// 当前线程要等 `owner` 拿着的锁：`owner` 的优先级比自己低就临时升到自己的级别
/// （在队列里排着的话挪到对应的那一级），免得中间优先级的线程一直占着 CPU、让锁迟迟放不掉。
fn inherit(owner: Tid) {
    let mine = level(cur_thread());
    let threads = THREADS.lock();
    let Some(t) = threads.get(&owner) else {
        return;
    };
    if level(t) <= mine {
        return;
    }
    t.boost.store(mine as u8, Ordering::Relaxed);
    requeue_level(t);
}

/// 锁放掉之后：去掉线程 `id` 继承来的优先级（它在队列里排着的话挪回自己那一级）。
fn unboost(id: Tid) {
    let threads = THREADS.lock();
    let Some(t) = threads.get(&id) else {
        return;
    };
    t.boost.store(LEVELS as u8, Ordering::Relaxed);
    requeue_level(t);
    // 正在跑的线程（就是自己）：这个 CPU 记的当前级别跟着改
    if id == current() {
        cpu(this_cpu())
            .cur_level
            .store(level(t) as u8, Ordering::Relaxed);
    }
}

/// 锁（[`Mutex`]、[`crate::rwsem::RwSem`]）抢不到时先自旋几圈再睡
pub const SPIN_BEFORE_SLEEP: u32 = 2048;

/// 睡眠锁：拿不到就睡在锁上，放锁时叫醒等的线程。持锁时可以被抢占、可以睡眠，
/// 不能在中断处理函数里用。
pub struct Mutex {
    locked: AtomicBool,
    owner: AtomicU32,
    /// 被等锁的线程升过优先级的那个线程（0 表示没有）
    boosted: AtomicU32,
    waiters: AtomicUsize,
    pub contended: AtomicU64,
}

impl Mutex {
    pub const fn new() -> Mutex {
        Mutex {
            locked: AtomicBool::new(false),
            owner: AtomicU32::new(0),
            boosted: AtomicU32::new(0),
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
            // 先转一阵（持锁的多半在别的 CPU 上很快就放），还拿不到再睡。转得太短时锁一被抢就睡下、
            // 放锁的一方再跨 CPU 叫醒（IPI、对方重新开时钟），嵌套虚拟化里这一来回要几十到上百微秒，
            // 比临界区长得多；[`SPIN_BEFORE_SLEEP`] 圈 PAUSE 大约几十微秒
            if spins < SPIN_BEFORE_SLEEP && NCPUS.load(Ordering::Relaxed) > 1 {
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
    let threads = THREADS.lock();
    let mut v: Vec<&Thread> = threads.values().map(|t| &**t).filter(|t| !t.idle).collect();
    v.sort_by_key(|t| core::cmp::Reverse(t.ticks.load(Ordering::Relaxed)));
    let parts: Vec<String> = v
        .iter()
        .take(n)
        .map(|t| {
            alloc::format!(
                "{}(p{}/{}t/{}x)",
                t.name,
                t.prio,
                t.ticks.load(Ordering::Relaxed),
                t.preempted.load(Ordering::Relaxed)
            )
        })
        .collect();
    alloc::format!("{} thread(s): {}", threads.len(), parts.join(" "))
}

/// 每个 CPU 的运行队列（统计行用）：`rq=排队数/… pulls=… steals=… affine=唤醒放回原 CPU 的/放到别处的 nohz=…`
pub fn rq_summary() -> String {
    let n = ncpus();
    let join = |f: &dyn Fn(usize) -> u64| {
        (0..n)
            .map(|c| alloc::format!("{}", f(c)))
            .collect::<Vec<_>>()
            .join("/")
    };
    let affine: u64 = (0..n)
        .map(|c| cpu(c).wake_affine.load(Ordering::Relaxed))
        .sum();
    let remote: u64 = (0..n)
        .map(|c| cpu(c).wake_remote.load(Ordering::Relaxed))
        .sum();
    alloc::format!(
        "rq={} runs={} pulls={} cpu_steals={} affine={affine}/{remote} nohz={}",
        join(&|c| NR[c].load(Ordering::Relaxed) as u64),
        join(&|c| cpu(c).switches.load(Ordering::Relaxed)),
        join(&|c| cpu(c).pulls.load(Ordering::Relaxed)),
        join(&|c| cpu(c).steals.load(Ordering::Relaxed)),
        join(&|c| cpu(c).nohz.load(Ordering::Relaxed)),
    )
}

pub fn ncpus() -> usize {
    NCPUS.load(Ordering::Relaxed)
}
