//! Linux 的系统调用 ABI（“personality”）：跑 OCI 镜像里的 x86_64 Linux 程序。
//!
//! 一个镜像容器的 Pod（RUN 带 `img=`）由这里跑：
//! 1. 根文件系统归档（控制面把镜像的层叠好以后写成的 `AKROOT01` 文件）按摘要向控制面要（`IMAGE`，
//!    一块 384 KiB），收齐以后算 SHA-256、和 RUN 里的摘要比对，对不上就失败；校验过的归档按摘要缓存在内存里
//!    （最多 [`CACHE_BYTES`]），下一个用同一镜像的 Pod 不用再传；
//! 2. 归档解成这个 Pod 的内存文件系统（`ak_linux::memfs`，相当于容器的可写层，Pod 结束就扔掉），
//!    Pod 的卷挂在上面（节点磁盘上的 hostPath / local 卷走内核 VFS，ConfigMap / Secret / PVC / emptyDir
//!    经控制面整文件读写）；`/proc` 的几个文件（cpuinfo、meminfo、self/maps……）按需生成；
//! 3. 按 `argv[0]` 在镜像里找程序（没有 `/` 时按 PATH 找），装载（`elf::load_linux`：静态或动态链接、
//!    PIE 或链接在 0x400000 这种传统地址上的都行；有 `PT_INTERP` 时把镜像里的 ld.so 也装上，从它开始跑），
//!    建 Linux 的初始栈（argc、argv、envp、auxv），然后“跑到陷入为止”。
//!
//! **进程和线程**：每个 Linux 线程（task）是调度器上的一个内核线程（`sched::spawn`），在锁外跑用户代码、
//! 拿着这个 Pod 自己的锁（[`Pod::lk`]）处理系统调用和缺页，只在碰节点共享的状态（控制面的链路、Pod 网络的
//! 协议栈、NAT）时才拿节点 agent 的大锁（[`node`]）：一个 Pod 的几个线程、几个进程的用户代码，和几个 Pod 的
//! 系统调用、缺页在几个 CPU 上真正并行。磁盘（hostPath 卷、交换区）的读写只占着 VFS / 交换区自己的锁，
//! 用户态缺页的换入读盘时连 Pod 锁也放开；要等控制面回答的调用（[`hcall`]）等的时候放开 Pod 锁。
//! `clone` 带 CLONE_THREAD | CLONE_VM（pthread、Rust std）时新线程共用地址空间（[`Mm`]）、文件描述符表和
//! 信号处理（[`Group`]，线程组），各有自己的寄存器、FS 基址（TLS）、x87/SSE 状态、信号屏蔽字；
//! 不带 CLONE_THREAD 的是新进程：地址空间整个复制（没有写时复制；CLONE_VM | CLONE_VFORK 时共用，
//! 父进程睡到子进程 execve 或者结束）。会等待的系统调用（`wait4`、空管道的 `read`、`futex` 的 WAIT、
//! `nanosleep`、`poll` / `epoll_wait`、`accept`……）放开锁睡（[`block`]），状态变了的一方（写管道、
//! 关描述符、进程结束、`futex` WAKE、信号、网络中断）叫醒它们。拆映射（munmap、mprotect）时
//! 同一个地址空间在别的 CPU 的用户态上跑着的线程由 TLB 击落刷掉（`process::shootdown`）。
//!
//! **信号**：每个线程组一张处理表（`rt_sigaction`），每个线程一个屏蔽字和挂起集合，发给进程的挂起在
//! 线程组上、由不屏蔽它的线程处理。回用户态之前投递：默认动作（结束整个进程、忽略），或者在用户栈
//! （SA_ONSTACK 时是备用信号栈）上建和 Linux 一样的 `rt_sigframe`，跳进处理函数，处理函数返回到
//! `sa_restorer`，`rt_sigreturn` 把现场恢复回来。被信号打断的阻塞系统调用返回 EINTR，处理函数带
//! SA_RESTART 时重新执行。SIGCHLD（子进程结束）、SIGPIPE（写没有读端的管道）、SIGALRM（alarm）、
//! CPU 异常（SIGSEGV / SIGILL / SIGFPE / SIGTRAP，可以有处理函数）都有。Pod 的 1 号进程和 Linux 容器的
//! init 一样：别人发来的、它没装处理函数的信号（包括 SIGTERM）不起作用（屏蔽着的照样挂起，signalfd 用）。
//!
//! **socket 和别的描述符**：AF_INET / AF_INET6（`linuxnet.rs`，Pod 的网络命名空间，回环，发给节点本地名字服务器
//! 的 DNS 查询经控制面交给集群 DNS）、AF_UNIX（`linuxunix.rs`）、eventfd / timerfd / signalfd（`linuxfd.rs`）。
//! 运行时还写 `/etc/resolv.conf`、`/etc/hosts`（加 hostAliases）和 `/etc/hostname`。
//!
//! **结束**：Pod 被删掉（CANCEL）时给 1 号进程发 SIGTERM，宽限期（Pod 的
//! `terminationGracePeriodSeconds`，默认 30 秒）过了还没结束就整个杀掉（137）；1 号进程结束时
//! Pod 里剩下的进程一起结束（容器的 pid 名字空间）。Pod 里的 pid 从 1 开始。
//!
//! 资源：整个 Pod 的 CPU 时间按 fuel 算（所有线程加起来）；内存上限对整个 Pod 算（所有地址空间的页
//! 加页表）；输出（标准输出和标准错误都进 Pod 的日志）超过上限杀掉。
use crate::paging::{AddressSpace, NX, USER_BASE, USER_TOP, W};
use crate::process::{Trap, UThread, HEAP_BASE, STACK_TOP};
use crate::sync::SpinLock;
use ak_agent::{ImageRun, LocalMount, ProcSpec, Runtime};
use ak_linux::errno::*;
use ak_linux::fs::{self as lfs, Files, Fs, Mount, VStat, V_APPEND, V_CREATE, V_TRUNC};
use ak_linux::futex;
use ak_linux::memfs::MemFs;
use ak_linux::nr;
use ak_linux::signal::{self as sig, Action, Info};
use ak_linux::vm::{Vmas, PROT_EXEC, PROT_READ, PROT_WRITE};
use ak_proto::akfs2::{Cred, O_APPEND, O_CREATE, O_TRUNC};
use ak_vm::{Exec, Host, Tool, Value};
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicI64, AtomicU32, AtomicU64, Ordering};

/// 时间片（毫秒），和 syscall.rs 一样
const SLICE_MS: u64 = 10;
const DEFAULT_MEM: u64 = 256 << 20;
/// 内存里最多缓存多少字节的根文件系统归档
pub const CACHE_BYTES: usize = 96 << 20;
/// 容器可写层（内存文件系统里新写的内容）的上限
const WRITABLE_CAP: usize = 64 << 20;
const STACK_SIZE: u64 = 8 << 20;
/// mmap 从这里往下分（栈下面留 16 MiB）
const MMAP_TOP: u64 = STACK_TOP - STACK_SIZE - (16 << 20);
const MMAP_BOTTOM: u64 = HEAP_BASE;
/// 动态链接器（ld.so）的装载基址（mmap 区里，映射记成 VMA，别的 mmap 绕开它）
const INTERP_BASE: u64 = 0x0000_7fe0_0000_0000;
/// vDSO 的数据页（vvar）；ELF 映像在它后面一页（栈底下面、mmap 区域上面的空隙里）
const VDSO_BASE: u64 = STACK_TOP - STACK_SIZE - (4 << 20);
/// 一个 Pod 里最多同时有几个线程（所有进程加起来）
const MAX_TASKS: usize = 256;
const DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
/// 阻塞时最多睡多久再看一眼（Pod 被删、到点的 alarm、心跳）
const BLOCK_POLL_MS: u64 = 20;
/// 没收到宽限期（老的控制面）时 SIGTERM 之后等多久
const DEFAULT_GRACE_MS: u64 = 30_000;

/// 没有节点 agent 的大锁时（单线程模式）用的锁和事件
struct Fallback {
    lock: crate::sched::Mutex,
    ev: crate::sched::Event,
}

impl Runtime for Fallback {
    fn spawn(&self, name: &str, prio: u8, _boot_cpu: bool, job: Box<dyn FnOnce() + Send>) -> bool {
        crate::sched::spawn(name, prio, None, job);
        true
    }
    fn lock(&self) {
        self.lock.lock();
    }
    fn unlock(&self) {
        self.lock.unlock();
    }
    fn seq(&self) -> u64 {
        self.ev.seq()
    }
    fn wait(&self, seen: u64, max_ms: u64) {
        self.ev.wait(seen, max_ms);
    }
    fn notify(&self) {
        self.ev.notify();
    }
    fn now_ms(&self) -> u64 {
        crate::clock::millis()
    }
}

static FALLBACK: Fallback = Fallback {
    lock: crate::sched::Mutex::new(),
    ev: crate::sched::Event::new(),
};

/// 内核命令行的内存设置（`swapbehavior=`、`overcommit=`、`overcommit_ratio=`，见 linuxswap.rs）
pub fn configure_memory(swapbehavior: Option<&str>, overcommit: Option<&str>, ratio: Option<&str>) {
    swp::configure(swapbehavior, overcommit, ratio);
}

/// `swapbehavior=NoSwap`
pub fn swap_behavior_none() -> bool {
    swp::NO_SWAP.load(core::sync::atomic::Ordering::Relaxed) != 0
}

/// vm.overcommit_memory
pub fn overcommit_mode() -> u8 {
    swp::OVERCOMMIT.load(core::sync::atomic::Ordering::Relaxed)
}

/// 起 kswapd（老化、节点内存低时换出）
pub fn start_reclaim() {
    swp::start_kswapd();
    // 打开的文件、管道的锁等久了让出 CPU（拿着锁的线程可能正被抢占）
    ak_linux::sync::set_relax(crate::sched::yield_now);
}

/// 校验过的根文件系统归档：(摘要, 内容)，最近用的在后面
static CACHE: SpinLock<Vec<(String, Arc<Vec<u8>>)>> = SpinLock::new(Vec::new());

fn cached(digest: &str) -> Option<Arc<Vec<u8>>> {
    let mut c = CACHE.lock();
    let i = c.iter().position(|(d, _)| d == digest)?;
    let e = c.remove(i);
    let v = e.1.clone();
    c.push(e);
    Some(v)
}

fn remember(digest: &str, data: Arc<Vec<u8>>) {
    let mut c = CACHE.lock();
    c.retain(|(d, _)| d != digest);
    c.push((digest.to_string(), data));
    while c.iter().map(|(_, d)| d.len()).sum::<usize>() > CACHE_BYTES && c.len() > 1 {
        c.remove(0);
    }
}

/// 缓存里有几个镜像、多少字节（`[oci]` 日志用）
pub fn cache_stats() -> (usize, usize) {
    let c = CACHE.lock();
    (c.len(), c.iter().map(|(_, d)| d.len()).sum())
}

/// 向控制面要归档，校验摘要
fn fetch(img: &ImageRun, host: &mut dyn Host) -> Result<(Arc<Vec<u8>>, bool), String> {
    if let Some(d) = cached(&img.rootfs) {
        return Ok((d, true));
    }
    let mut data: Vec<u8> = Vec::new();
    loop {
        let (total, chunk) = host
            .image(&img.rootfs, data.len() as u64)
            .map_err(|e| format!("fetching the image root filesystem: {e}"))?;
        if total > 512 << 20 {
            return Err("image root filesystem is larger than 512 MiB".into());
        }
        if data.is_empty() {
            data.reserve(total as usize);
        }
        data.extend_from_slice(&chunk);
        if data.len() as u64 >= total || chunk.is_empty() {
            break;
        }
    }
    let got = ak_linux::sha256::digest(&data);
    if got != img.rootfs {
        return Err(format!(
            "image root filesystem digest mismatch: expected {}, got {got} ({} bytes)",
            img.rootfs,
            data.len()
        ));
    }
    let d = Arc::new(data);
    remember(&img.rootfs, d.clone());
    Ok((d, false))
}

// ------------------------------------------------------------------ 进程、线程、地址空间

/// 一个地址空间（Linux 的 mm）：同一个进程的线程共用；CLONE_VM 的子进程（vfork）在 execve 之前也共用
struct Mm {
    asp: AddressSpace,
    vmas: Vmas,
    brk_start: u64,
    brk: u64,
    refs: u32,
    /// 地址空间自己的锁（Linux 的 mmap_lock + 页表锁）：只拿着 Pod 的共享锁的快路径（缺页、读写用户内存、
    /// futex）改、读这个地址空间的页表和区域时拿它；拿着 Pod 的独占锁时不用拿（没有快路径在跑）。
    /// 读写锁：只看页表、读写已经映射着的用户内存（文件、管道、socket 系统调用拷数据）拿共享的，改页表和区域
    /// （缺页、mprotect、brk、munmap、futex 登记）拿独占的。同一个进程的几个线程拷数据时不互相等：
    /// 以前是一把互斥锁，抢不到的自旋一会儿就睡下、等对方放锁时跨 CPU 叫醒，嵌套虚拟化的 Intel 机器上
    /// 两个线程做文件读写时几乎完全排队
    lk: crate::rwsem::RwSem,
}

/// 一个线程（Linux 的 task）
struct Task {
    tid: u32,
    /// 所在的线程组（进程）
    pid: u32,
    th: UThread,
    mm: *mut Mm,
    /// CLONE_CHILD_CLEARTID / set_tid_address：线程结束时把这里清零、futex 唤醒（pthread_join 等的就是它）
    clear_tid: u64,
    robust: u64,
    sigmask: u64,
    /// sigsuspend 临时换上的屏蔽字之前的值：投递信号时帧里存它，处理函数返回时恢复
    saved_mask: Option<u64>,
    /// 发给这个线程的挂起信号（tgkill、CPU 异常、SIGPIPE）
    pending: u64,
    info: [Info; 65],
    /// 备用信号栈：(ss_sp, ss_size, ss_flags)
    altstack: (u64, u64, u32),
    /// 要结束了（exit_group、致命信号、Pod 结束）：下次回到内核就退出
    kill: bool,
    /// `exit` 的退出码（线程组最后一个线程用 `exit` 结束时就是进程的退出码）
    code: i32,
    /// 系统调用被信号打断：调用号（处理函数带 SA_RESTART、或者信号被忽略时重新执行）
    restart: Option<u64>,
    /// 刚才的缺页落在共享文件映射里文件末尾以后（报 SIGBUS 而不是 SIGSEGV）
    bus: bool,
    /// 刚才的缺页碰上节点内存不够、OOM killer 杀了别的进程：等它的内存放出来再试（linuxswap.rs）
    oom_wait: bool,
    /// 刚才的缺页碰上节点内存不够、OOM killer 挑中的就是这个进程
    oom_node: bool,
    /// 从什么时候开始等 OOM 的内存（毫秒，0 是没在等）
    oom_since: u64,
    /// 正在处理用户态的缺页（不是系统调用里碰用户内存）：换入读盘时可以放开 Pod 锁
    user_fault: bool,
}

/// 一个线程组（Linux 的进程）
struct Group {
    pid: u32,
    ppid: u32,
    pgid: u32,
    sid: u32,
    files: Files,
    exe: String,
    argv: Vec<String>,
    acts: [Action; 65],
    /// 发给整个进程的挂起信号
    pending: u64,
    info: [Info; 65],
    threads: Vec<u32>,
    /// 结束了、还没被 wait 的子进程：(pid, 等待状态, 进程组)
    zombies: Vec<(u32, i32, u32)>,
    /// 整个进程要结束：等待状态（exit_group 的码，或者信号）
    exiting: Option<i32>,
    /// 为什么结束（被信号杀掉时写进日志和 terminated.message）
    why: Option<String>,
    /// vfork 的父进程在等：子进程 execve 或者结束时置位
    vfork_done: bool,
    /// alarm / setitimer(ITIMER_REAL)：到点的时刻（毫秒，0 是没有）和间隔
    alarm: (u64, u64),
    /// 已经结束的线程用掉的 CPU（微秒）
    cpu_done: u64,
    /// 作业控制：被停止信号停下了（所有线程回用户态之前停住，直到 SIGCONT）
    stopped: bool,
    /// 停下了、父进程还没用 WUNTRACED 拿走的那次停止（停它的信号）
    stop_report: Option<u32>,
    /// 继续运行了、父进程还没用 WCONTINUED 拿走
    cont_report: bool,
    /// `/proc/<pid>/oom_score_adj`（-1000..1000）：开始时是 Pod 按 QoS 算的值，子进程继承
    oom_adj: i32,
    /// 描述符表的锁：快路径（共享锁下的 read / write / close / dup / pipe……，linuxfio.rs）碰 `files` 时拿；
    /// 独占锁下不用拿（没有快路径在跑）
    files_lk: ak_linux::sync::Lk<()>,
}

/// Pod 的输入输出和卷（`ak_linux::fs::Host` 的状态）
struct PodIo<'a> {
    out: String,
    overflow: bool,
    max_out: usize,
    stdin: Vec<u8>,
    stdin_eof: bool,
    local: &'a [LocalMount],
    remote: Vec<(String, bool)>,
    cred: Cred,
    /// 正在等控制面回答的线程数（这时不 tick，见 [`tick`]）
    host_busy: u32,
}

/// 一个 Pod 的全部状态。所有字段都只在拿着这个 Pod 的锁（[`Pod::lk`]）时访问（各个线程的内核线程经裸指针
/// [`Sh`] 共用它，主线程（Pod 的任务线程）等到所有线程都结束才返回，所以指针一直有效）。
///
/// 锁的层次（只能按这个顺序拿，反过来只能 try_lock）：Pod 锁 → 登记表（linuxswap.rs 的 `REG`）→ 节点 agent
/// 的大锁 → 各自的小锁（VFS、交换区的盘、帧分配器、调度器……）。大锁只在碰节点共享的状态时才拿
/// （宿主即控制面的链路、Pod 网络的协议栈、NAT），拿着 Pod 锁的线程放开 Pod 锁之前先放开大锁。
struct Pod<'a> {
    spec: &'a ProcSpec<'a>,
    rt: &'static dyn Runtime,
    host: *mut (dyn Host + 'a),
    fs: Fs,
    io: PodIo<'a>,
    image: String,
    tasks: BTreeMap<u32, Box<Task>>,
    groups: BTreeMap<u32, Box<Group>>,
    mms: Vec<*mut Mm>,
    futex: futex::Table,
    next_vpid: u32,
    /// 已经结束的线程用掉的 CPU（微秒）
    cpu_done: u64,
    budget_us: u64,
    /// 内存上限（字节，整个 Pod）
    limit: u64,
    syscalls: AtomicU64,
    next_tick: u64,
    /// 整个 Pod 要停（CPU 时间、内存、输出超限、宽限期过了）：说明和退出码
    fatal: Option<Fatal>,
    /// 1 号进程的等待状态和说明（它结束 = 容器结束）
    init_status: Option<i32>,
    init_why: Option<String>,
    /// 还在跑的线程（内核线程）数
    live: u32,
    /// 睡在 [`block`] 里的线程数（有人在等时状态变化才去叫醒）
    waiters: AtomicU32,
    /// 收到 CANCEL：(宽限期到点的时刻, 原因)
    term: Option<(u64, String)>,
    /// 容器的环境变量 AK_STRACE=1：每个系统调用（号、参数、结果）记进节点日志，排查用
    strace: bool,
    /// 控制面转来、正在转给容器自己监听的端口的请求（port-forward、services/proxy……）
    fwds: Vec<net::Fwd>,
    /// AF_UNIX 的名字（抽象名字和路径名字），整个 Pod 一份
    unix: unixsock::Names,
    /// MAP_SHARED 的文件映射的页缓存（linuxmm.rs）
    pcache: mmx::Cache,
    /// inotify 实例（linuxinotify.rs）
    inotify: inofy::Registry,
    /// 多容器 Pod：几个容器共用的 AF_UNIX 名字（Linux 的抽象名字按网络命名空间分，Pod 里的容器共用）；
    /// 空指针时用自己的 [`Pod::unix`]
    unix_shared: *mut unixsock::Names,
    /// 这个 Pod 能用多少页交换区（Kubernetes 的 LimitedSwap，见 linuxswap.rs；0 是不换出）
    swap_limit: u64,
    /// 按 QoS 算的 `oom_score_adj`（和 kubelet 一样），1 号进程从它开始
    oom_base: i32,
    /// 交换区里记在这个 Pod 头上的槽的主人号（swap.rs）
    swap_owner: u32,
    /// Pod 自己的锁（[`plock`] 独占、[`plock_shared`] 共享，读写睡眠锁）：这个 Pod 的进程、线程、地址空间、
    /// 描述符表、信号、文件系统视图、futex 表都只在拿着它时访问——独占时什么都能碰；共享时（快路径，见
    /// [`fast_syscall`]、[`fast_fault`]）只碰线程自己的状态、自己的地址空间（拿着 [`Mm::lk`]）和 futex 表
    /// （拿着 [`Pod::futex_lk`]），其余字段只读。多容器 Pod 的几个容器共用一把（它们共用 AF_UNIX 的名字和网络
    /// 命名空间）。内核线程各拿一份引用：最后一个线程放开锁以后 Pod 可能马上就没了，锁本身得活到那之后
    lk: Arc<crate::rwsem::RwSem>,
    /// 拿着共享锁的快路径碰 futex 表时拿（独占锁下不用：没有快路径在跑）
    futex_lk: SpinLock<()>,
    /// 现在有几个这个 Pod 的线程拿着 Pod 锁（独占或者共享）在内核里
    in_kernel: AtomicU32,
    /// 统计：有几个系统调用、缺页是在这个 Pod 的另一个线程也在内核里处理的时候处理的（一把 Pod 锁时是 0）
    par_intra: AtomicU64,
    /// 统计：只拿共享锁处理完的系统调用、缺页
    fast_syscalls: AtomicU64,
    fast_faults: AtomicU64,
    /// 快路径的缺页还能用多少页（页；拿着独占锁时按内存上限减去现在用的算好，快路径用一页减一页，
    /// 不够时走慢路径：在那里换出、OOM）
    fast_budget: AtomicI64,
    /// 拿着 Pod 锁的线程现在也替这个 Pod 拿着节点 agent 的大锁（[`node`]，只在拿着 Pod 锁时读写）
    node: bool,
    /// 统计：大锁拿了几次、Pod 锁等过几次、有几个系统调用处理的时候别的 Pod 也正在内核里处理系统调用
    node_taken: u64,
    par_syscalls: AtomicU64,
    /// 用户态的缺页（按需分页、写时复制、换入）处理了几次
    faults: AtomicU64,
    /// 上次送给宿主时输出有多长（没有新输出时不为了送输出去拿大锁）
    flushed: usize,
    /// 正在用的用户内存（系统调用正在读写的缓冲区、正在补的那一页）：回收不碰它（linuxswap.rs）
    pin: Option<(usize, u64, u64)>,
    /// 这个 Pod 上次算出来的承诺量（页；别的 Pod 算全节点的 Committed_AS 时这个 Pod 正忙就用它）
    committed: core::sync::atomic::AtomicU64,
    /// 快路径读写容器的内存文件系统（`fs.mem`）时拿（睡眠锁；独占锁下不用拿）
    fs_lk: crate::sched::Mutex,
    /// 快路径往 Pod 的输出（`io.out`）里写时拿
    out_lk: SpinLock<()>,
}

/// [`run_ctr`] 的选项：多容器 Pod 的一个容器（`linuxpod.rs`）和单独一个容器的 Pod 不同的地方
pub struct CtrOpts {
    /// 设置、清除这个 Pod 的出站策略（nat.rs）；多容器时由编排的一方管
    pub nat: bool,
    /// 结束时把还没答的转发请求答掉；多容器时别的容器可能还在监听，由编排的一方答
    pub drain: bool,
    /// 几个容器共用的 AF_UNIX 名字
    pub unix: *mut unixsock::Names,
    /// 容器名（日志用；空的是单容器的 Pod）
    pub name: String,
    /// 几个容器共用的 Pod 锁（多容器 Pod 由编排的一方给；None 时自己建一把）
    pub lock: Option<Arc<crate::rwsem::RwSem>>,
}

impl Default for CtrOpts {
    fn default() -> CtrOpts {
        CtrOpts {
            nat: true,
            drain: true,
            unix: core::ptr::null_mut(),
            name: String::new(),
            lock: None,
        }
    }
}

type Sh = *mut Pod<'static>;

/// 结束整个 Pod 的原因：说明和退出码
type Fatal = (String, i32);

/// 跨内核线程传 Pod 的指针（Pod 只在拿着它的锁时访问）
struct SendPtr(Sh);
unsafe impl Send for SendPtr {}

fn pod<'a>(sh: Sh) -> &'a mut Pod<'static> {
    unsafe { &mut *sh }
}

/// 宿主（节点 agent、控制面的链路）：先拿节点 agent 的大锁（[`node`]）
fn host<'a>(sh: Sh) -> &'a mut dyn Host {
    node(sh);
    unsafe { &mut *pod(sh).host }
}

/// 拿着 Pod 锁的线程要碰节点共享的状态（宿主、Pod 网络的协议栈、NAT）：替这个 Pod 拿节点 agent 的大锁，
/// 一直拿到放开 Pod 锁的时候（[`punlock`]）。只碰 Pod 自己的状态的系统调用和缺页不拿。
fn node(sh: Sh) {
    let p = pod(sh);
    if !p.node {
        p.rt.lock();
        p.node = true;
        p.node_taken += 1;
        NODE_TAKEN.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        // 放下的 socket 在 Drop 里不能碰协议栈（那时可能没拿大锁）：拿到大锁的人替它们关
        net::close_deferred();
    }
}

/// 节点 agent 的大锁替 Linux 程序拿了几次（所有 Pod 加起来）
static NODE_TAKEN: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// 现在有几个 Linux 线程拿着各自 Pod 的锁（统计“别的 Pod 也在内核里”用）
static IN_POD: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// 拿这个 Pod 的独占锁（不能拿着大锁时调：锁的顺序是 Pod 锁在前）
fn plock(sh: Sh) {
    let lk: *const crate::rwsem::RwSem = unsafe { &*(*sh).lk };
    unsafe { (*lk).lock() };
    IN_POD.fetch_add(1, Ordering::SeqCst);
    pod(sh).in_kernel.fetch_add(1, Ordering::SeqCst);
}

/// 放开这个 Pod 的独占锁（替它拿着大锁的话先放开大锁）。放开以后不再碰 Pod。
fn punlock(sh: Sh) {
    let p = pod(sh);
    if p.node {
        p.node = false;
        p.rt.unlock();
    }
    let lk: *const crate::rwsem::RwSem = &*p.lk;
    p.in_kernel.fetch_sub(1, Ordering::SeqCst);
    IN_POD.fetch_sub(1, Ordering::SeqCst);
    unsafe { (*lk).unlock() };
}

/// 拿这个 Pod 的共享锁（快路径）。拿着它时只能碰线程自己、自己的地址空间（拿着 [`Mm::lk`]）、
/// futex 表（拿着 [`Pod::futex_lk`]），别的只读；不能再等独占锁（先 [`punlock_shared`]）
fn plock_shared(sh: Sh) {
    let lk: *const crate::rwsem::RwSem = unsafe { &*(*sh).lk };
    unsafe { (*lk).read() };
    IN_POD.fetch_add(1, Ordering::SeqCst);
    pod(sh).in_kernel.fetch_add(1, Ordering::SeqCst);
}

fn punlock_shared(sh: Sh) {
    let p = pod(sh);
    let lk: *const crate::rwsem::RwSem = &*p.lk;
    p.in_kernel.fetch_sub(1, Ordering::SeqCst);
    IN_POD.fetch_sub(1, Ordering::SeqCst);
    unsafe { (*lk).read_unlock() };
}

/// 拿着 Pod 锁的方式：独占（慢路径）或者共享（快路径）
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Excl,
    Shared,
}

fn unlock_mode(sh: Sh, m: Mode) {
    match m {
        Mode::Excl => punlock(sh),
        Mode::Shared => punlock_shared(sh),
    }
}

/// 共享锁换成独占锁（中间放开过：别的线程可能改了 Pod 的状态）
fn upgrade(sh: Sh, m: &mut Mode) {
    if *m == Mode::Shared {
        punlock_shared(sh);
        plock(sh);
        *m = Mode::Excl;
    }
}

/// 要等控制面回答的宿主调用（工具、标准输入、DNS、Service 的端点、经控制面转出去的连接）：
/// 等的时候 Pod 锁放开，别的线程照常处理系统调用（宿主等回答时自己放开大锁再拿）。
/// 调用方拿着 Pod 锁进来、拿着 Pod 锁和大锁返回（调用方多半接着碰网络）；中间 Pod 的状态可能被别的线程改了。
fn hcall<R>(sh: Sh, f: impl FnOnce(&mut dyn Host) -> R) -> R {
    let h = host(sh);
    let p = pod(sh);
    // 大锁交给这次调用：放开 Pod 锁时不放它
    p.node = false;
    let rt = p.rt;
    let lk = p.lk.clone();
    p.in_kernel.fetch_sub(1, Ordering::SeqCst);
    IN_POD.fetch_sub(1, Ordering::SeqCst);
    lk.unlock();
    let r = f(h);
    // 按顺序重新拿：先放开大锁，再拿 Pod 锁，再拿大锁
    rt.unlock();
    plock(sh);
    node(sh);
    r
}

/// 有新输出时才送给宿主（送输出要拿大锁）
fn flush_out(sh: Sh) {
    let p = pod(sh);
    if p.io.out.len() != p.flushed {
        p.flushed = p.io.out.len();
        host(sh).flush(&p.io.out);
    }
}

/// 文件系统那一侧（`ak_linux::fs::Host`）用的宿主：只在真的要找控制面时才拿大锁
#[derive(Clone, Copy)]
struct HostRef(Sh);

impl HostRef {
    fn flush(&self, _out: &str) {
        flush_out(self.0);
    }
    fn call(&self, t: Tool, args: Vec<Value>) -> Result<Option<Value>, String> {
        hcall(self.0, |h| h.call(t, args))
    }
}

/// 一个线程连同它的线程组和地址空间（系统调用里用）
#[derive(Clone, Copy)]
struct LProc {
    sh: Sh,
    t: *mut Task,
    g: *mut Group,
    m: *mut Mm,
}

#[allow(clippy::mut_from_ref)]
impl LProc {
    fn t(&self) -> &mut Task {
        unsafe { &mut *self.t }
    }
    fn g(&self) -> &mut Group {
        unsafe { &mut *self.g }
    }
    fn m(&self) -> &mut Mm {
        unsafe { &mut *self.m }
    }
    fn tid(&self) -> u32 {
        self.t().tid
    }
    fn pid(&self) -> u32 {
        self.g().pid
    }
}

fn lp_of(sh: Sh, tid: u32) -> Option<LProc> {
    let p = pod(sh);
    let t: *mut Task = &mut **p.tasks.get_mut(&tid)?;
    let tk = unsafe { &mut *t };
    let g: *mut Group = &mut **p.groups.get_mut(&tk.pid)?;
    Some(LProc { sh, t, g, m: tk.mm })
}

impl Pod<'_> {
    /// 状态变了（管道、进程、futex、信号……）：叫醒睡着的线程，让它们重新看条件
    fn kick(&self) {
        if self.waiters.load(Ordering::SeqCst) > 0 {
            self.rt.notify();
        }
    }
    /// 所有地址空间加起来的页数（映射的页 + 页表；fork 以后父子共用、还没写过的页只算一次，
    /// 共享文件映射的页算在页缓存上）
    fn mem_pages(&self) -> u64 {
        self.mms
            .iter()
            .map(|m| unsafe { (**m).asp.charged() })
            .sum::<u64>()
            + self.pcache.pages()
    }
    fn limit_pages(&self) -> u64 {
        self.limit / 4096
    }
    /// 这个容器看到的 AF_UNIX 名字（多容器 Pod 里几个容器共用一份）
    fn names(&mut self) -> &mut unixsock::Names {
        if self.unix_shared.is_null() {
            &mut self.unix
        } else {
            unsafe { &mut *self.unix_shared }
        }
    }
    /// 整个 Pod 用掉的 CPU（微秒）
    fn cpu_us(&self) -> u64 {
        self.cpu_done + self.tasks.values().map(|t| t.th.cpu_us()).sum::<u64>()
    }
}

fn new_task(tid: u32, pid: u32, th: UThread, mm: *mut Mm, sigmask: u64) -> Box<Task> {
    Box::new(Task {
        tid,
        pid,
        th,
        mm,
        clear_tid: 0,
        robust: 0,
        sigmask,
        saved_mask: None,
        pending: 0,
        info: [Info::default(); 65],
        altstack: (0, 0, sig::SS_DISABLE),
        kill: false,
        code: 0,
        restart: None,
        bus: false,
        oom_wait: false,
        oom_node: false,
        oom_since: 0,
        user_fault: false,
    })
}

#[allow(clippy::too_many_arguments)]
fn new_group(
    pid: u32,
    ppid: u32,
    pgid: u32,
    sid: u32,
    files: Files,
    exe: String,
    argv: Vec<String>,
    acts: [Action; 65],
) -> Box<Group> {
    Box::new(Group {
        pid,
        ppid,
        pgid,
        sid,
        files,
        exe,
        argv,
        acts,
        pending: 0,
        info: [Info::default(); 65],
        threads: Vec::new(),
        zombies: Vec::new(),
        exiting: None,
        why: None,
        vfork_done: false,
        alarm: (0, 0),
        cpu_done: 0,
        stopped: false,
        stop_report: None,
        cont_report: false,
        oom_adj: 0,
        files_lk: ak_linux::sync::Lk::new(()),
    })
}

struct Br<'a, 'b> {
    host: HostRef,
    io: &'a mut PodIo<'b>,
}

fn fs_err(e: &ak_proto::akfs2::FsError) -> i32 {
    e.errno() as i32
}

impl Br<'_, '_> {
    /// 卷编号 → 节点磁盘上的完整路径（hostPath / local）或者 Pod 里的路径（控制面的卷）
    fn local_full(&self, m: usize, rel: &str) -> Option<String> {
        let lm = self.io.local.get(m)?;
        let prefix = lm.prefix.trim_end_matches('/');
        Some(if rel.is_empty() {
            prefix.to_string()
        } else {
            format!("{prefix}/{rel}")
        })
    }
    fn remote_path(&self, m: usize, rel: &str) -> String {
        let base = &self.io.remote[m - self.io.local.len()].0;
        if rel.is_empty() {
            base.clone()
        } else {
            format!("{}/{rel}", base.trim_end_matches('/'))
        }
    }
    fn tool(&mut self, t: Tool, args: Vec<String>) -> Result<Option<String>, i32> {
        // 等控制面回答的时候别的线程不要 tick（tick 会把发给这个任务的回答当成别的消息读走）
        self.io.host_busy += 1;
        let r = self
            .host
            .call(t, args.into_iter().map(Value::Str).collect());
        self.io.host_busy -= 1;
        match r {
            Ok(v) => Ok(v.map(|v| v.to_string())),
            Err(e)
                if e.contains("no such file")
                    || e.contains("not mounted")
                    || e.contains("no volume") =>
            {
                Err(ENOENT)
            }
            Err(e) if e.contains("not a directory") => Err(ENOTDIR),
            Err(e) if e.contains("read-only") => Err(EROFS),
            Err(e) if e.contains("no space") => Err(ENOSPC),
            Err(e) if e.contains("denied") => Err(EPERM),
            Err(_) => Err(EIO),
        }
    }
}

impl lfs::Host for Br<'_, '_> {
    fn vrename(&mut self, m: usize, from: &str, to: &str) -> Result<(), i32> {
        match (self.local_full(m, from), self.local_full(m, to)) {
            (Some(a), Some(b)) => crate::vfs::rename(&a, &b, self.io.cred).map_err(|e| fs_err(&e)),
            // 控制面的卷：没有改名
            _ => Err(EXDEV),
        }
    }
    fn vlink(&mut self, m: usize, from: &str, to: &str) -> Result<(), i32> {
        match (self.local_full(m, from), self.local_full(m, to)) {
            (Some(a), Some(b)) => crate::vfs::link(&a, &b, self.io.cred).map_err(|e| fs_err(&e)),
            _ => Err(EPERM),
        }
    }
    fn vsymlink(&mut self, m: usize, target: &str, rel: &str) -> Result<(), i32> {
        match self.local_full(m, rel) {
            Some(p) => crate::vfs::symlink(target, &p, self.io.cred).map_err(|e| fs_err(&e)),
            None => Err(EPERM),
        }
    }
    fn vmksock(&mut self, m: usize, rel: &str, mode: u32) -> Result<u64, i32> {
        let p = self.local_full(m, rel).ok_or(EOPNOTSUPP)?;
        crate::vfs::mknod(
            &p,
            ak_proto::akfs2::S_IFSOCK | (mode & 0o7777),
            self.io.cred,
        )
        .map_err(|e| fs_err(&e))?;
        let st = crate::vfs::stat(&p, self.io.cred).map_err(|e| fs_err(&e))?;
        Ok(st.ino as u64 + 0x1_0000_0000)
    }
    fn vutimes(
        &mut self,
        m: usize,
        rel: &str,
        atime: Option<u64>,
        mtime: Option<u64>,
        now_only: bool,
    ) -> Result<(), i32> {
        match self.local_full(m, rel) {
            Some(p) => crate::vfs::set_times(&p, atime, mtime, now_only, self.io.cred)
                .map_err(|e| fs_err(&e)),
            // 控制面的卷不记时间
            None => Ok(()),
        }
    }
    fn vsync(&mut self, m: usize, rel: &str) -> Result<(), i32> {
        match self.local_full(m, rel) {
            Some(p) => crate::vfs::fsync(&p, self.io.cred).map_err(|e| fs_err(&e)),
            None => Ok(()),
        }
    }
    fn vtruncate(&mut self, m: usize, rel: &str, size: u64) -> Result<(), i32> {
        match self.local_full(m, rel) {
            Some(p) => crate::vfs::truncate(&p, size, self.io.cred).map_err(|e| fs_err(&e)),
            // 控制面的卷只有整文件读写：读出来、改长度、整个写回去
            None => {
                let old = self.vread(m, rel, 0, usize::MAX >> 1)?;
                let mut new = old;
                new.resize(size as usize, 0);
                self.vwrite(m, rel, 0, &new, V_TRUNC, 0o644).map(|_| ())
            }
        }
    }
    fn vreadlink(&mut self, m: usize, rel: &str) -> Result<String, i32> {
        match self.local_full(m, rel) {
            Some(p) => crate::vfs::readlink(&p, self.io.cred).map_err(|e| fs_err(&e)),
            None => Err(EINVAL),
        }
    }
    fn vstat(&mut self, m: usize, rel: &str) -> Result<VStat, i32> {
        if let Some(full) = self.local_full(m, rel) {
            let st = crate::vfs::stat(&full, self.io.cred).map_err(|e| fs_err(&e))?;
            return Ok(VStat {
                dir: st.is_dir(),
                size: st.size,
                mode: st.mode & 0o7777,
                uid: st.uid,
                gid: st.gid,
                mtime: st.mtime,
                ino: st.ino as u64 + 0x1_0000_0000,
                link: st.mode & ak_proto::akfs2::S_IFMT == ak_proto::akfs2::S_IFLNK,
                nlink: st.nlink,
                sock: st.mode & ak_proto::akfs2::S_IFMT == ak_proto::akfs2::S_IFSOCK,
                atime: st.atime,
                ctime: st.ctime,
            });
        }
        // 控制面的卷：文件按整个读出来看大小；读不出来再看是不是目录（列得出东西的才算）
        let p = self.remote_path(m, rel);
        if rel.is_empty() {
            return Ok(VStat {
                dir: true,
                mode: 0o755,
                ..VStat::default()
            });
        }
        match self.tool(Tool::FileGet, vec![p.clone()]) {
            Ok(t) => Ok(VStat {
                size: t.map(|t| t.len() as u64).unwrap_or(0),
                mode: 0o644,
                ..VStat::default()
            }),
            Err(_) => match self.tool(Tool::Files, vec![p]) {
                Ok(Some(l)) if !l.trim().is_empty() => Ok(VStat {
                    dir: true,
                    mode: 0o755,
                    ..VStat::default()
                }),
                _ => Err(ENOENT),
            },
        }
    }
    fn vread(&mut self, m: usize, rel: &str, off: u64, len: usize) -> Result<Vec<u8>, i32> {
        if let Some(full) = self.local_full(m, rel) {
            return crate::vfs::read_at(&full, off, len, self.io.cred).map_err(|e| fs_err(&e));
        }
        let p = self.remote_path(m, rel);
        let t = self.tool(Tool::FileGet, vec![p])?.unwrap_or_default();
        let b = t.as_bytes();
        let s = (off as usize).min(b.len());
        Ok(b[s..(s + len).min(b.len())].to_vec())
    }
    fn vwrite(
        &mut self,
        m: usize,
        rel: &str,
        off: u64,
        data: &[u8],
        flags: u32,
        mode: u32,
    ) -> Result<usize, i32> {
        if let Some(full) = self.local_full(m, rel) {
            let mut f = 0;
            if flags & V_CREATE != 0 || flags & V_TRUNC != 0 || flags & V_APPEND != 0 {
                f |= O_CREATE;
            }
            if flags & V_TRUNC != 0 {
                f |= O_TRUNC;
            }
            if flags & V_APPEND != 0 {
                f |= O_APPEND;
            }
            if f == 0 {
                f = O_CREATE;
            }
            return crate::vfs::write_at(&full, off, data, f, mode & 0o7777, self.io.cred)
                .map_err(|e| fs_err(&e));
        }
        // 控制面的卷只有整文件读写：读出旧内容、改好、整个写回去
        let p = self.remote_path(m, rel);
        let old = if flags & V_TRUNC != 0 {
            Vec::new()
        } else {
            match self.tool(Tool::FileGet, vec![p.clone()]) {
                Ok(t) => t.unwrap_or_default().into_bytes(),
                Err(ENOENT) => Vec::new(),
                Err(e) => return Err(e),
            }
        };
        let mut new = old;
        let off = if flags & V_APPEND != 0 {
            new.len()
        } else {
            off as usize
        };
        if new.len() < off + data.len() {
            new.resize(off + data.len(), 0);
        }
        new[off..off + data.len()].copy_from_slice(data);
        let text = String::from_utf8(new).map_err(|_| EINVAL)?;
        self.tool(Tool::FilePut, vec![p, text])?;
        Ok(data.len())
    }
    fn vlist(&mut self, m: usize, rel: &str) -> Result<Vec<(String, bool)>, i32> {
        if let Some(full) = self.local_full(m, rel) {
            return crate::vfs::readdir(&full, self.io.cred)
                .map(|v| v.into_iter().map(|e| (e.name, e.dir)).collect())
                .map_err(|e| fs_err(&e));
        }
        let p = self.remote_path(m, rel);
        let l = self.tool(Tool::Files, vec![p])?.unwrap_or_default();
        Ok(l.lines()
            .filter(|x| !x.is_empty())
            .map(|x| match x.strip_suffix('/') {
                Some(d) => (d.to_string(), true),
                None => (x.to_string(), false),
            })
            .collect())
    }
    fn vmkdir(&mut self, m: usize, rel: &str, mode: u32) -> Result<(), i32> {
        if let Some(full) = self.local_full(m, rel) {
            return crate::vfs::mkdir(&full, mode, self.io.cred, false).map_err(|e| fs_err(&e));
        }
        // 控制面的卷没有空目录：目录随着里面的文件出现
        Ok(())
    }
    fn vremove(&mut self, m: usize, rel: &str) -> Result<(), i32> {
        if let Some(full) = self.local_full(m, rel) {
            return crate::vfs::remove(&full, self.io.cred).map_err(|e| fs_err(&e));
        }
        let p = self.remote_path(m, rel);
        self.tool(Tool::FileDel, vec![p]).map(|_| ())
    }
    fn vchmod(&mut self, m: usize, rel: &str, mode: u32) -> Result<(), i32> {
        if let Some(full) = self.local_full(m, rel) {
            return crate::vfs::chmod(&full, mode, self.io.cred).map_err(|e| fs_err(&e));
        }
        Ok(())
    }
    fn out(&mut self, _fd: u8, data: &[u8]) -> Result<usize, i32> {
        if self.io.out.len() + data.len() > self.io.max_out {
            self.io.overflow = true;
        }
        self.io.out.push_str(&String::from_utf8_lossy(data));
        Ok(data.len())
    }
    fn stdin(&mut self, max: usize) -> Result<Vec<u8>, i32> {
        if self.io.stdin.is_empty() && !self.io.stdin_eof {
            self.host.flush(&self.io.out);
            self.io.host_busy += 1;
            let r = self.host.call(Tool::Stdin, Vec::new());
            self.io.host_busy -= 1;
            match r {
                Ok(Some(v)) => {
                    let s = v.to_string();
                    if s.is_empty() {
                        self.io.stdin_eof = true;
                    }
                    self.io.stdin.extend_from_slice(s.as_bytes());
                }
                Ok(None) => self.io.stdin_eof = true,
                Err(_) => return Err(EINTR),
            }
        }
        let k = self.io.stdin.len().min(max);
        Ok(self.io.stdin.drain(..k).collect())
    }
    fn random(&mut self, buf: &mut [u8]) {
        crate::rng::fill(buf);
    }
    fn now(&self) -> u64 {
        crate::rtc::unix_now()
    }
}

fn prot_flags(prot: u32) -> u64 {
    (if prot & PROT_WRITE != 0 { W } else { 0 }) | (if prot & PROT_EXEC != 0 { 0 } else { NX })
}

/// 按页表读用户内存（每一页都必须是映射了的用户页）
fn asp_read(asp: &AddressSpace, va: u64, len: usize) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(len);
    let mut a = va;
    while out.len() < len {
        let (pa, _) = asp.translate(a)?;
        let n = (4096 - (a % 4096) as usize).min(len - out.len());
        out.extend_from_slice(unsafe { core::slice::from_raw_parts(pa as *const u8, n) });
        a = a.checked_add(n as u64)?;
    }
    Some(out)
}

/// 按页表写用户内存（每一页都必须是映射了的、可写的用户页）
fn asp_write(asp: &AddressSpace, va: u64, data: &[u8]) -> Result<(), ()> {
    let mut done = 0;
    while done < data.len() {
        let a = va.checked_add(done as u64).ok_or(())?;
        let (pa, f) = asp.translate(a).ok_or(())?;
        if f & W == 0 {
            return Err(());
        }
        let n = (4096 - (a % 4096) as usize).min(data.len() - done);
        unsafe { core::ptr::copy_nonoverlapping(data[done..].as_ptr(), pa as *mut u8, n) };
        done += n;
    }
    Ok(())
}

impl LProc {
    /// 缺页：地址落在某个区域里、访问方式允许，就补一页清零的内存。超出 Pod 的内存上限返回 Err。
    fn fault_in(&self, va: u64, write: bool, exec: bool) -> Result<bool, ()> {
        let m = self.m();
        let page = va & !4095;
        if let Some((_, f)) = m.asp.translate(page) {
            if write && f & W == 0 {
                // 写时复制的页（fork 以后）：复制一份
                return mmx::break_cow(*self, page).map(|done| done && !(exec && f & NX != 0));
            }
            return Ok(!(exec && f & NX != 0));
        }
        let Some(v) = m.vmas.find(va) else {
            return Ok(false);
        };
        if v.prot == 0 || (write && v.prot & PROT_WRITE == 0) || (exec && v.prot & PROT_EXEC == 0) {
            return Ok(false);
        }
        // 换出去的页：从交换区读回来（linuxswap.rs）
        if m.asp.swapped > 0 && m.asp.swap_entry(page).is_some() {
            return swp::swap_in(*self, page, &v);
        }
        if v.obj != 0 {
            // 有背后对象的映射（共享映射、私有的文件映射）：页缓存里的页
            return mmx::fault(*self, &v, page, write);
        }
        let pa = swp::get_page(*self)?;
        match self.m().asp.map(page, pa, prot_flags(v.prot)) {
            Ok(()) => Ok(true),
            Err(_) => {
                crate::mm::free(pa);
                Err(())
            }
        }
    }

    /// 系统调用要访问的用户内存：先把落在区域里、还没分配的页补上
    fn touch(&self, va: u64, len: usize, write: bool) -> Result<(), i32> {
        if len == 0 {
            return Ok(());
        }
        let end = va.checked_add(len as u64).ok_or(EFAULT)?;
        if va < USER_BASE || end > USER_TOP {
            return Err(EFAULT);
        }
        let mut a = va & !4095;
        // 这一段在系统调用读写完之前不被回收（linuxswap.rs）
        swp::pin(self.sh, self.m, a, end);
        while a < end {
            match self.fault_in(a, write, false) {
                Ok(true) => {}
                Ok(false) => {
                    // 系统调用里碰到文件末尾以后的页是 EFAULT，不发 SIGBUS
                    self.t().bus = false;
                    return Err(EFAULT);
                }
                Err(()) => {
                    // 节点内存不够时系统调用直接 ENOMEM（不在系统调用中间等别人的内存）
                    let t = self.t();
                    t.oom_wait = false;
                    t.oom_node = false;
                    return Err(ENOMEM);
                }
            }
            a += 4096;
        }
        Ok(())
    }

    fn rd(&self, va: u64, len: usize) -> Result<Vec<u8>, i32> {
        if len > 16 << 20 {
            return Err(EINVAL);
        }
        self.touch(va, len, false)?;
        asp_read(&self.m().asp, va, len).ok_or(EFAULT)
    }

    fn wr(&self, va: u64, data: &[u8]) -> Result<(), i32> {
        self.touch(va, data.len(), true)?;
        asp_write(&self.m().asp, va, data).map_err(|_| EFAULT)
    }

    fn u64_at(&self, va: u64) -> Result<u64, i32> {
        let b = self.rd(va, 8)?;
        Ok(u64::from_le_bytes(b.try_into().unwrap()))
    }

    fn u32_at(&self, va: u64) -> Result<u32, i32> {
        let b = self.rd(va, 4)?;
        Ok(u32::from_le_bytes(b.try_into().unwrap()))
    }

    /// C 字符串（最长 4096 字节）
    fn cstr(&self, va: u64) -> Result<String, i32> {
        let mut out = Vec::new();
        let mut a = va;
        loop {
            let n = (4096 - (a % 4096)) as usize;
            let chunk = self.rd(a, n)?;
            if let Some(i) = chunk.iter().position(|&c| c == 0) {
                out.extend_from_slice(&chunk[..i]);
                break;
            }
            out.extend_from_slice(&chunk);
            if out.len() > 4096 {
                return Err(ENAMETOOLONG);
            }
            a += n as u64;
        }
        String::from_utf8(out).map_err(|_| EINVAL)
    }

    /// 以 NULL 结尾的字符串指针数组（argv、envp）
    fn strv(&self, va: u64) -> Result<Vec<String>, i32> {
        let mut v = Vec::new();
        if va == 0 {
            return Ok(v);
        }
        let mut total = 0;
        for i in 0..4096u64 {
            let p = self.u64_at(va + i * 8)?;
            if p == 0 {
                return Ok(v);
            }
            let s = self.cstr(p)?;
            total += s.len() + 1;
            if total > 128 * 1024 {
                return Err(E2BIG);
            }
            v.push(s);
        }
        Err(E2BIG)
    }

    /// 拆掉 `[s, e)` 的映射，页还给帧分配器；地址空间有别的线程共用时先做 TLB 击落
    fn unmap_range(&self, s: u64, e: u64) {
        let m = self.m();
        // 换出去的页：放掉交换区的槽
        swp::drop_range(m, s, e);
        let mut freed = Vec::new();
        let mut a = s & !4095;
        while a < e {
            if let Some(pa) = m.asp.unmap_keep(a) {
                freed.push(pa);
            }
            a += 4096;
        }
        if !freed.is_empty() && m.refs > 1 {
            crate::process::shootdown(m.asp.cr3());
        }
        for pa in freed {
            crate::mm::free(pa);
        }
    }
}

// ------------------------------------------------------------------ 装载

/// 装载失败：errno 和给人看的说明
type LoadErr = (i32, String);

struct Loaded {
    mm: Box<Mm>,
    th: UThread,
    exe: String,
    argv: Vec<String>,
}

// 新的工具链里 __cpuid 是安全函数，老的要 unsafe
#[allow(unused_unsafe)]
fn hwcap() -> u64 {
    unsafe { core::arch::x86_64::__cpuid(1).edx as u64 }
}

/// 按 PATH 找命令（命令里有 `/` 时原样用）
fn find_cmd(sh: Sh, files: &Files, cmd: &str, env: &[String]) -> String {
    if cmd.contains('/') || cmd.is_empty() {
        return cmd.to_string();
    }
    let p = pod(sh);
    let path = env
        .iter()
        .find_map(|e| e.strip_prefix("PATH="))
        .unwrap_or(DEFAULT_PATH)
        .to_string();
    let mut br = Br {
        host: HostRef(sh),
        io: &mut p.io,
    };
    for dir in path.split(':').filter(|d| !d.is_empty()) {
        let cand = format!("{}/{cmd}", dir.trim_end_matches('/'));
        if let Ok(st) = p.fs.statat(&mut br, files, lfs::AT_FDCWD, &cand, 0) {
            if st.mode & S_IFMT == S_IFREG && st.mode & 0o111 != 0 {
                return cand;
            }
        }
    }
    cmd.to_string()
}

fn read_file(sh: Sh, files: &Files, path: &str) -> Result<(String, Vec<u8>), LoadErr> {
    let p = pod(sh);
    let mut br = Br {
        host: HostRef(sh),
        io: &mut p.io,
    };
    p.fs.read_exec(&mut br, files, path).map_err(|e| {
        (
            e,
            match e {
                ENOENT => format!("exec {path}: no such file or directory"),
                EACCES => format!("exec {path}: permission denied"),
                _ => format!("exec {path}: error {e}"),
            },
        )
    })
}

/// 读程序、装进一个新的地址空间、建栈。`#!` 脚本换成解释器（最多 4 层）；动态链接的程序连它的
/// ld.so（`PT_INTERP`，从镜像里读）一起装上，从 ld.so 的入口开始跑（auxv 的 AT_BASE / AT_ENTRY 告诉它
/// 主程序在哪）。内存按整个 Pod 的上限算（`held` 是不算在这次装载里、但还占着的页）。
fn load(
    sh: Sh,
    files: &Files,
    path: &str,
    mut argv: Vec<String>,
    envp: &[String],
    held: u64,
) -> Result<Loaded, LoadErr> {
    let mut path = path.to_string();
    let mut data;
    let mut abs;
    let mut depth = 0;
    loop {
        (abs, data) = read_file(sh, files, &path)?;
        if data.starts_with(b"#!") && depth < 4 {
            let line_end = data
                .iter()
                .position(|&c| c == b'\n')
                .unwrap_or(data.len())
                .min(256);
            let line = String::from_utf8_lossy(&data[2..line_end])
                .trim()
                .to_string();
            let (interp, arg) = match line.split_once([' ', '\t']) {
                Some((i, a)) => (i.to_string(), Some(a.trim().to_string())),
                None => (line.clone(), None),
            };
            if interp.is_empty() {
                return Err((ENOEXEC, format!("exec {path}: empty #! line")));
            }
            let mut nv = vec![interp.clone()];
            nv.extend(arg);
            nv.push(path.clone());
            nv.extend(argv.into_iter().skip(1));
            argv = nv;
            path = interp;
            depth += 1;
            continue;
        }
        break;
    }
    let oom = || (ENOMEM, "exec: out of memory".to_string());
    let mut asp = AddressSpace::new().ok_or_else(oom)?;
    let lerr = |e: String, what: &str| {
        (
            if e.contains("out of memory") {
                ENOMEM
            } else {
                ENOEXEC
            },
            format!("exec {what}: {e}"),
        )
    };
    let img = crate::elf::load_linux(&data, &mut asp, crate::elf::LOAD_BASE)
        .map_err(|e| lerr(e, &abs))?;
    drop(data);
    let mut vmas = Vmas::new();
    for (s, e, prot) in &img.segs {
        vmas.insert(*s, *e, *prot);
    }
    // 动态链接：解释器装在 INTERP_BASE，从它的入口开始
    let (entry, at_base) = match &img.interp {
        None => (img.entry, 0),
        Some(ip) => {
            let (iabs, idata) = read_file(sh, files, ip).map_err(|(e, m)| {
                (
                    e,
                    format!("{m} (the program interpreter of {abs}; dynamically linked programs need their ld.so in the image)"),
                )
            })?;
            let ii = crate::elf::load_linux(&idata, &mut asp, INTERP_BASE)
                .map_err(|e| lerr(e, &iabs))?;
            if ii.interp.is_some() {
                return Err((
                    ENOEXEC,
                    format!("exec {iabs}: the interpreter is itself dynamic"),
                ));
            }
            for (s, e, prot) in &ii.segs {
                vmas.insert(*s, *e, *prot);
            }
            (ii.entry, ii.base)
        }
    };
    vmas.insert(STACK_TOP - STACK_SIZE, STACK_TOP, PROT_READ | PROT_WRITE);
    // 栈：字符串、16 字节随机数、平台名，然后 argc / argv / envp / auxv
    let platform = "x86_64";
    let strings: usize = argv.iter().chain(envp).map(|s| s.len() + 1).sum::<usize>()
        + abs.len()
        + 1
        + platform.len()
        + 1
        + 16;
    if strings > 256 * 1024 {
        return Err((
            E2BIG,
            "exec: arguments and environment are too large".into(),
        ));
    }
    let auxc = 19;
    let words = 1 + argv.len() + 1 + envp.len() + 1 + auxc * 2;
    let need = strings + words * 8 + 64;
    let pages = (need as u64).div_ceil(4096) + 1;
    for i in 0..pages {
        asp.map_new(STACK_TOP - (i + 1) * 4096, W | NX)
            .map_err(|_| (ENOMEM, "exec: out of memory building the stack".to_string()))?;
    }
    let p = pod(sh);
    if p.limit_pages() > 0 && held + asp.charged() > p.limit_pages() {
        return Err((
            ENOMEM,
            format!(
                "memory limit exceeded (OOMKilled): the program needs more than {} KiB to start",
                p.limit.saturating_sub(held * 4096) >> 10
            ),
        ));
    }
    let mut sp = STACK_TOP;
    let put = |asp: &AddressSpace, b: &[u8], sp: &mut u64| -> u64 {
        *sp -= b.len() as u64;
        let _ = asp_write(asp, *sp, b);
        *sp
    };
    let z = |s: &str| {
        let mut b = Vec::from(s.as_bytes());
        b.push(0);
        b
    };
    let execfn = put(&asp, &z(&abs), &mut sp);
    let plat = put(&asp, &z(platform), &mut sp);
    let mut rnd = [0u8; 16];
    crate::rng::fill(&mut rnd);
    let random = put(&asp, &rnd, &mut sp);
    let av: Vec<u64> = argv.iter().map(|a| put(&asp, &z(a), &mut sp)).collect();
    let ev: Vec<u64> = envp.iter().map(|e| put(&asp, &z(e), &mut sp)).collect();
    sp &= !15;
    let (uid, gid) = (p.fs.uid as u64, p.fs.gid as u64);
    // vDSO（clock_gettime 之类在用户态算，见 vdso.rs）；没做好时 AT_SYSINFO_EHDR 是 0，libc 走系统调用
    let vdso = crate::vdso::map(&mut asp, &mut vmas, VDSO_BASE).unwrap_or(0);
    let aux: [(u64, u64); 19] = [
        (33, vdso),
        (3, img.phdr),
        (4, img.phent),
        (5, img.phnum),
        (6, 4096),
        (7, at_base),
        (8, 0),
        (9, img.entry),
        (11, uid),
        (12, uid),
        (13, gid),
        (14, gid),
        (15, plat),
        (16, hwcap()),
        // AT_HWCAP2：HWCAP2_FSGSBASE（用户态可以用 rd/wrfsbase、rd/wrgsbase）
        (26, if crate::entry::fsgsbase_on() { 2 } else { 0 }),
        (17, 100),
        (23, 0),
        (25, random),
        (31, execfn),
    ];
    let mut w: Vec<u64> = Vec::with_capacity(words);
    w.push(av.len() as u64);
    w.extend(&av);
    w.push(0);
    w.extend(&ev);
    w.push(0);
    for (k, v) in aux {
        w.push(k);
        w.push(v);
    }
    w.extend([0, 0]);
    sp -= w.len() as u64 * 8;
    sp &= !15;
    let bytes: Vec<u8> = w.iter().flat_map(|x| x.to_le_bytes()).collect();
    asp_write(&asp, sp, &bytes)
        .map_err(|_| (EFAULT, "exec: could not build the stack".to_string()))?;
    let mut th = UThread::new();
    th.ctx.rip = entry;
    th.ctx.rsp = sp;
    th.ctx.rflags = 0x202;
    Ok(Loaded {
        mm: Box::new(Mm {
            asp,
            vmas,
            brk_start: img.brk,
            brk: img.brk,
            refs: 1,
            lk: crate::rwsem::RwSem::new(),
        }),
        th,
        exe: abs,
        argv,
    })
}

// ------------------------------------------------------------------ 运行

/// /proc 里不随进程变的几个文件（Pod 开始时生成）
fn proc_files(fs: &mut Fs, limit: u64) {
    let cpus = crate::sched::ncpus();
    let mut cpuinfo = String::new();
    for c in 0..cpus {
        cpuinfo.push_str(&format!(
            "processor\t: {c}\nvendor_id\t: agent-kernel\nmodel name\t: x86_64 (agent-kernel)\ncpu MHz\t\t: {}\nflags\t\t: fpu sse sse2\n\n",
            crate::clock::tsc_per_ms() / 1000
        ));
    }
    let meminfo = meminfo(None, limit, 0, 0, 0);
    let now = crate::rtc::unix_now();
    for (path, body) in [
        ("cpuinfo", cpuinfo),
        ("meminfo", meminfo),
        (
            "version",
            "Linux version 6.1.0-agent-kernel (agent-kernel) #1 SMP\n".to_string(),
        ),
        (
            "uptime",
            format!("{}.00 0.00\n", crate::clock::millis() / 1000),
        ),
        ("filesystems", "nodev\tproc\nnodev\ttmpfs\n".to_string()),
        ("sys/kernel/pid_max", "4194304\n".to_string()),
        ("sys/kernel/osrelease", "6.1.0-agent-kernel\n".to_string()),
        (
            "sys/vm/overcommit_memory",
            format!(
                "{}\n",
                swp::OVERCOMMIT.load(core::sync::atomic::Ordering::Relaxed)
            ),
        ),
        (
            "sys/vm/overcommit_ratio",
            format!(
                "{}\n",
                swp::OVERCOMMIT_RATIO.load(core::sync::atomic::Ordering::Relaxed)
            ),
        ),
        ("sys/vm/swappiness", "60\n".to_string()),
    ] {
        put_file(fs, &format!("/proc/{path}"), body.as_bytes(), now);
    }
}

/// `/proc/meminfo`：MemTotal 是 Pod 的内存上限（和 LXCFS 一样按容器看），MemFree 是上限里还剩的
/// （不超过节点的空闲内存），SwapTotal / SwapFree 是 Pod 的交换区份额和还剩的；CommitLimit / Committed_AS
/// 是整个节点的（overcommit，见 linuxswap.rs）。`resident` / `swapped` / `swap_limit` 是页数。
fn meminfo(sh: Option<Sh>, limit: u64, resident: u64, swapped: u64, swap_limit: u64) -> String {
    let kb = limit >> 10;
    let free = (crate::mm::free_bytes() >> 10)
        .min(kb)
        .min(kb.saturating_sub(resident * 4));
    // Cached：节点磁盘的页缓存；Shmem：被共享的页（写时复制的 fork、共享映射、vDSO）
    let cached = crate::vfs::page_cache().2 as u64 * 4;
    let shmem = crate::mm::shared_pages() * 4;
    // Dirty：节点磁盘的回写缓存里还没写回的块
    let dirty = crate::vfs::writeback_stats().1 as u64 * 4;
    format!(
        "MemTotal:       {kb} kB\nMemFree:        {free} kB\nMemAvailable:   {free} kB\nBuffers:               0 kB\nCached:         {cached} kB\nShmem:          {shmem} kB\nDirty:          {dirty} kB\nWriteback:             0 kB\nSwapTotal:      {} kB\nSwapFree:       {} kB\nCommitLimit:    {} kB\nCommitted_AS:   {} kB\n",
        swap_limit * 4,
        swap_limit.saturating_sub(swapped) * 4,
        swp::commit_limit() * 4,
        sh.map(swp::committed).unwrap_or(0) * 4,
    )
}

/// 会变的整个 Pod（或节点）的 /proc 文件：meminfo、vmstat、swaps（打开时重新生成）
fn proc_global(sh: Sh, path: &str) {
    let p = pod(sh);
    let now = crate::rtc::unix_now();
    let body = match path {
        "/proc/meminfo" => meminfo(
            Some(sh),
            p.limit,
            p.mem_pages(),
            swp::pod_swapped(sh),
            p.swap_limit,
        ),
        "/proc/vmstat" => {
            use core::sync::atomic::Ordering::Relaxed;
            format!(
                "nr_free_pages {}\npswpin {}\npswpout {}\npgsteal_anon {}\npgsteal_file {}\noom_kill {}\n",
                crate::mm::free_pages(),
                crate::swap::IN.load(Relaxed),
                crate::swap::OUT.load(Relaxed),
                swp::STEAL_ANON.load(Relaxed),
                swp::STEAL_FILE.load(Relaxed),
                swp::OOM_KILLS.load(Relaxed),
            )
        }
        "/proc/locks" => locks::proc_locks(sh),
        "/proc/swaps" => {
            let mut t = String::from("Filename\t\t\t\tType\t\tSize\t\tUsed\t\tPriority\n");
            if crate::swap::enabled() {
                let total = crate::swap::total_pages();
                t.push_str(&format!(
                    "/dev/vdb                                partition\t{}\t\t{}\t\t-2\n",
                    total * 4,
                    (total - crate::swap::free_pages()) * 4
                ));
            }
            t
        }
        _ => return,
    };
    put_file(&mut p.fs, path, body.as_bytes(), now);
}

/// 和 kubelet 一样由运行时管的 `/etc/hostname`、`/etc/hosts`（加上 hostAliases）、`/etc/resolv.conf`（控制面按
/// dnsPolicy / dnsConfig 生成，名字服务器是节点本地的 169.254.20.10，见 linuxnet.rs）；镜像里没有
/// `/etc/nsswitch.conf` 时补一个 `hosts: files dns`（glibc 没有它时先问 DNS、DNS 说没有就不看 /etc/hosts）。
/// 这些都盖过镜像里的；Pod 的卷挂在 /etc 上时以卷为准。
fn etc_files(fs: &mut Fs, spec: &ProcSpec, pod_ip: Option<String>) {
    let now = crate::rtc::unix_now();
    let name = spec.env.get("HOSTNAME").cloned().unwrap_or_default();
    let mut hosts = String::from(
        "# Kubernetes-managed hosts file.\n127.0.0.1\tlocalhost\n::1\tlocalhost ip6-localhost ip6-loopback\n",
    );
    if let (Some(ip), false) = (pod_ip, name.is_empty()) {
        hosts.push_str(&format!("{ip}\t{name}\n"));
    }
    let img = spec.image.as_ref();
    if img.is_some_and(|i| !i.hosts.is_empty()) {
        hosts.push_str("\n# Entries added by HostAliases.\n");
        for h in &img.unwrap().hosts {
            let (ip, names) = h.split_once(' ').unwrap_or((h, ""));
            hosts.push_str(&format!("{ip}\t{}\n", names.replace(' ', "\t")));
        }
    }
    if !name.is_empty() {
        put_file(fs, "/etc/hostname", format!("{name}\n").as_bytes(), now);
    }
    put_file(fs, "/etc/hosts", hosts.as_bytes(), now);
    if let Some(i) = img.filter(|i| !i.resolv.is_empty()) {
        let mut r = i.resolv.join("\n");
        r.push('\n');
        put_file(fs, "/etc/resolv.conf", r.as_bytes(), now);
        if fs.mem.lookup_path("etc/nsswitch.conf").is_none() {
            put_file(
                fs,
                "/etc/nsswitch.conf",
                b"# written by agent-kernel: the image has none\nhosts: files dns\nnetworks: files\n",
                now,
            );
        }
    }
}

/// 在内存文件系统里放一个只读文件（目录不存在就建；已经有了就换掉）
fn put_file(fs: &mut Fs, path: &str, body: &[u8], now: u64) {
    let (dir, name) = path.rsplit_once('/').unwrap_or(("", path));
    let d = fs.mem.mkdir_p(dir, now);
    let _ = fs.mem.unlink_name(d, name);
    let _ = fs.mem.create(
        d,
        name,
        ak_linux::memfs::Node::File(body.to_vec()),
        0o444,
        0,
        0,
        now,
    );
}

/// 跑一个镜像容器（ProcessRuntime::run 在 `spec.image` 有值时调过来，拿着大锁）
pub fn run(spec: &ProcSpec, img: &ImageRun, host: &mut dyn Host) -> Result<Exec, String> {
    // 多容器 Pod（init 容器、sidecar、几个容器）由 linuxpod.rs 编排，每个容器再回到这里的 run_ctr
    if !img.more.is_empty() {
        return podrun::run(spec, img, host);
    }
    run_ctr(spec, img, host, &CtrOpts::default())
}

/// 跑一个容器（单容器 Pod 的那一个，或者多容器 Pod 里的一个）
pub fn run_ctr(
    spec: &ProcSpec,
    img: &ImageRun,
    host: &mut dyn Host,
    opts: &CtrOpts,
) -> Result<Exec, String> {
    let t0 = crate::clock::millis();
    let (archive, hit) = match fetch(img, host) {
        Ok(a) => a,
        Err(e) => return Ok(done(String::new(), Err(e), 0, 128)),
    };
    let mem = match MemFs::from_archive(&archive, WRITABLE_CAP) {
        Ok(m) => m,
        Err(e) => return Ok(done(String::new(), Err(format!("image: {e}")), 0, 128)),
    };
    drop(archive);
    let (nf, nd) = mem.counts();
    let (cn, cb) = cache_stats();
    crate::println!(
        "[oci] {}: root filesystem {} ({} KiB, {nf} files, {nd} dirs, {} in {} ms; cache {cn} image(s), {} KiB)",
        img.image,
        &img.rootfs[..img.rootfs.len().min(19)],
        img.size >> 10,
        if hit { "cached" } else { "fetched and verified" },
        crate::clock::millis() - t0,
        cb >> 10
    );
    let mut mounts = Vec::new();
    for (i, m) in spec.mounts.iter().enumerate() {
        mounts.push(Mount {
            path: m.path.clone(),
            id: i,
            ro: m.read_only,
        });
    }
    for (i, (path, ro)) in img.remote.iter().enumerate() {
        // 同一路径节点磁盘上也有的（不会发生）以磁盘上的为准
        if spec.mounts.iter().any(|m| &m.path == path) {
            continue;
        }
        mounts.push(Mount {
            path: path.clone(),
            id: spec.mounts.len() + i,
            ro: *ro,
        });
    }
    let mut fs = Fs::new(mem, mounts, spec.uid, spec.gid);
    // 节点磁盘上的卷（hostPath / local）里的符号链接：路径解析时跟随（akfs v2 有符号链接）
    if !spec.mounts.is_empty() {
        let prefixes: Vec<String> = spec
            .mounts
            .iter()
            .map(|m| m.prefix.trim_end_matches('/').to_string())
            .collect();
        let cred = Cred {
            uid: spec.uid,
            gid: spec.gid,
        };
        fs.vol_links = Some(Box::new(move |m, rel| {
            let pre = prefixes.get(m)?;
            let full = if rel.is_empty() {
                pre.clone()
            } else {
                format!("{pre}/{rel}")
            };
            crate::vfs::readlink(&full, cred).ok()
        }));
    }
    let limit = if spec.mem > 0 {
        spec.mem as u64
    } else {
        DEFAULT_MEM.min(crate::mm::free_bytes() / 2)
    };
    proc_files(&mut fs, limit);
    etc_files(&mut fs, spec, host.pod_ip());
    // 没有大锁的单线程模式：用自己的锁当大锁，规矩一样
    let rt: &'static dyn Runtime = match spec.rt {
        Some(rt) => rt,
        None => {
            FALLBACK.lock();
            &FALLBACK
        }
    };
    let mut pod = Pod {
        spec,
        rt,
        host: host as *mut dyn Host,
        fs,
        io: PodIo {
            out: String::new(),
            overflow: false,
            max_out: spec.max_out,
            stdin: Vec::new(),
            stdin_eof: false,
            local: spec.mounts,
            remote: img.remote.clone(),
            cred: Cred {
                uid: spec.uid,
                gid: spec.gid,
            },
            host_busy: 0,
        },
        image: if opts.name.is_empty() {
            img.image.clone()
        } else {
            format!("{} (container {})", img.image, opts.name)
        },
        tasks: BTreeMap::new(),
        groups: BTreeMap::new(),
        mms: Vec::new(),
        futex: futex::Table::new(),
        next_vpid: 2,
        cpu_done: 0,
        budget_us: spec.fuel.saturating_mul(10),
        limit,
        syscalls: AtomicU64::new(0),
        next_tick: 0,
        fatal: None,
        init_status: None,
        init_why: None,
        live: 0,
        waiters: AtomicU32::new(0),
        term: None,
        strace: spec.env.get("AK_STRACE").is_some_and(|v| v == "1"),
        fwds: Vec::new(),
        unix: Default::default(),
        pcache: Default::default(),
        inotify: Default::default(),
        unix_shared: opts.unix,
        swap_limit: swp::swap_limit(img),
        oom_base: swp::oom_base(img),
        swap_owner: crate::swap::new_owner(),
        lk: opts
            .lock
            .clone()
            .unwrap_or_else(|| Arc::new(crate::rwsem::RwSem::new())),
        // 进来时拿着大锁（调用方的约定；单线程模式是上面拿的那把）
        node: true,
        node_taken: 0,
        par_syscalls: AtomicU64::new(0),
        faults: AtomicU64::new(0),
        futex_lk: SpinLock::new(()),
        in_kernel: AtomicU32::new(0),
        par_intra: AtomicU64::new(0),
        fast_syscalls: AtomicU64::new(0),
        fast_faults: AtomicU64::new(0),
        fast_budget: AtomicI64::new(0),
        flushed: 0,
        pin: None,
        committed: core::sync::atomic::AtomicU64::new(0),
        fs_lk: crate::sched::Mutex::new(),
        out_lk: SpinLock::new(()),
    };
    // 生命周期只是借用检查的事：所有线程都在这个函数返回之前结束
    let sh: Sh = (&mut pod as *mut Pod<'_>).cast();
    // 集群外的出站流量（nat.rs）按 Pod 的 NetworkPolicy egress 放行
    let pod_ip = self::host(sh).pod_ip().and_then(|a| {
        let v: Vec<u8> = a.split('.').filter_map(|x| x.parse().ok()).collect();
        <[u8; 4]>::try_from(v).ok()
    });
    let pod_ip = pod_ip.filter(|_| opts.nat);
    if let Some(ip) = pod_ip {
        crate::nat::set_policy(ip, self::host(sh).egress_policy());
    }
    // 换成 Pod 锁（锁的顺序：Pod 锁在大锁前面，所以先放开大锁）；要碰节点状态时再拿大锁
    {
        let p = self::pod(sh);
        p.node = false;
        p.rt.unlock();
    }
    plock(sh);
    // 页回收和 OOM killer 看得到这个 Pod（并发运行时的 Pod）
    let registered = spec.rt.is_some();
    if registered {
        swp::register(sh);
    }
    let r = run_pod(sh, spec, img, opts.drain);
    if registered {
        swp::unregister(sh);
    }
    if let Some(ip) = pod_ip {
        node(sh);
        crate::nat::set_policy(ip, None);
    }
    // 返回时拿着大锁（调用方的约定）、不拿 Pod 锁
    node(sh);
    {
        let p = self::pod(sh);
        p.node = false;
        p.in_kernel.fetch_sub(1, Ordering::SeqCst);
        IN_POD.fetch_sub(1, Ordering::SeqCst);
        p.lk.unlock();
    }
    if spec.rt.is_none() {
        FALLBACK.unlock();
    }
    r
}

fn run_pod(sh: Sh, spec: &ProcSpec, img: &ImageRun, drain: bool) -> Result<Exec, String> {
    let envp: Vec<String> = spec.env.iter().map(|(k, v)| format!("{k}={v}")).collect();
    let mut files = Files::stdio();
    // 工作目录：镜像里没有就建（和 Docker 的 WORKDIR 一样）
    {
        let p = pod(sh);
        let mut br = Br {
            host: HostRef(sh),
            io: &mut p.io,
        };
        let cwd = img.cwd.clone();
        if p.fs.chdir(&mut br, &mut files, &cwd).is_err() {
            let mut acc = String::new();
            for c in cwd.split('/').filter(|c| !c.is_empty()) {
                acc.push('/');
                acc.push_str(c);
                let _ = p.fs.mkdirat(&mut br, &files, lfs::AT_FDCWD, &acc, 0o755);
            }
            let _ = p.fs.chdir(&mut br, &mut files, &cwd);
        }
    }
    crate::virtio_rng::reseed();
    let argv0 = spec.argv.first().cloned().unwrap_or_default();
    let path = find_cmd(sh, &files, &argv0, &envp);
    let l = match load(sh, &files, &path, spec.argv.clone(), &envp, 0) {
        Ok(l) => l,
        Err((e, msg)) => {
            let code = match e {
                ENOENT => 127,
                ENOMEM if msg.contains("OOMKilled") => 137,
                _ => 126,
            };
            return Ok(done(String::new(), Err(msg), 0, code));
        }
    };
    let p = pod(sh);
    let mm = Box::into_raw(l.mm);
    p.mms.push(mm);
    let mut g = new_group(1, 0, 1, 1, files, l.exe, l.argv, [Action::default(); 65]);
    g.threads.push(1);
    g.oom_adj = p.oom_base;
    p.groups.insert(1, g);
    let mut th = l.th;
    th.ctx.rflags = 0x202;
    p.tasks.insert(1, new_task(1, 1, th, mm, 0));
    p.live = 1;
    let kb = p.mem_pages() * 4;
    crate::println!(
        "[proc] {} started as pid 1 of {} (linux abi, uid {}, {kb} KiB mapped, limits: {} ms cpu, {} KiB memory)",
        p.groups[&1].exe,
        p.image,
        spec.uid,
        spec.fuel / 100,
        p.limit >> 10
    );
    task_main(sh, 1);
    let p = pod(sh);
    p.live -= 1;
    // 剩下的线程：1 号进程结束了就全部结束（容器的 pid 名字空间），等它们都退出
    while p.live > 0 {
        if p.init_status.is_some() || p.fatal.is_some() {
            kill_all(sh);
        }
        tick(sh, false);
        let p = pod(sh);
        let s = p.rt.seq();
        p.waiters.fetch_add(1, Ordering::SeqCst);
        let rt = p.rt;
        punlock(sh);
        rt.wait(s, BLOCK_POLL_MS);
        plock(sh);
        let p = pod(sh);
        p.waiters.fetch_sub(1, Ordering::SeqCst);
    }
    // 容器结束了：还没答完的、还没取走的请求都答“容器不在了”
    for f in core::mem::take(&mut p.fwds) {
        host(sh).invoked(f.call, 503, "the container exited\n");
        net::fwd_abort(f);
    }
    while drain {
        let Some(inv) = host(sh).take_invoke() else {
            break;
        };
        host(sh).invoked(inv.call, 503, "the container exited\n");
    }
    let cpu = p.cpu_us();
    let pages = p.mem_pages();
    let (result, code) = match (p.fatal.take(), p.init_status) {
        (Some((m, c)), _) => (Err(m), c),
        (None, Some(st)) if st & 0x7f == 0 => {
            let c = (st >> 8) & 0xff;
            (
                if c == 0 {
                    Ok(())
                } else {
                    Err(format!("process exited with code {c}"))
                },
                c,
            )
        }
        (None, Some(st)) => (
            Err(p
                .init_why
                .take()
                .unwrap_or_else(|| format!("process killed by signal {}", st & 0x7f))),
            128 + (st & 0x7f),
        ),
        (None, None) => (Err("the container ended without a status".into()), 128),
    };
    let tlb = if crate::paging::pcid_on() {
        let k = crate::process::PCID_KEEP.load(core::sync::atomic::Ordering::Relaxed);
        let f = crate::process::PCID_FLUSH.load(core::sync::atomic::Ordering::Relaxed);
        format!(
            ", PCID kept the TLB on {k} of {} returns to user mode",
            k + f
        )
    } else {
        String::new()
    };
    let share = match crate::sched::group_stats() {
        Some((w, q, _, th)) if q > 0 => {
            format!(
                ", cpu weight {w}, quota {q} ms per {} ms, throttled {th} times",
                crate::sched::PERIOD_MS
            )
        }
        Some((w, _, _, _)) => format!(", cpu weight {w}"),
        None => String::new(),
    };
    // 锁的统计：有几个系统调用处理的时候别的 Pod 也在内核里（大锁下是 0），替这个 Pod 拿了几次大锁，
    // Pod 锁被抢过几次（同一个 Pod 的几个线程，或者 kswapd、OOM killer）；只拿共享锁处理完的系统调用和缺页、
    // 其中有几个是这个 Pod 的别的线程也在内核里的时候处理的（一把 Pod 锁时是 0）
    let locks = format!(
        ", {} page faults, {} of the syscalls in parallel with another pod's, node lock taken {} times, pod lock contended {} times, \
         {} syscalls and {} page faults on the shared pod lock, {} handled while another thread of the pod was in the kernel",
        p.faults.load(Ordering::Relaxed),
        p.par_syscalls.load(Ordering::Relaxed),
        p.node_taken,
        p.lk.contended.load(Ordering::Relaxed) + p.lk.read_contended.load(Ordering::Relaxed),
        p.fast_syscalls.load(Ordering::Relaxed),
        p.fast_faults.load(Ordering::Relaxed),
        p.par_intra.load(Ordering::Relaxed),
    );
    // 节点累计：全节点回收放开别的 Pod 的锁以后写盘的页、写完之前从内存读回的页（swap.rs 的写回表）
    let locks = if crate::swap::enabled() {
        use core::sync::atomic::Ordering::Relaxed;
        format!(
            "{locks}, node swap-outs written outside other pods' locks {} ({} read back before written)",
            crate::swap::WB_PAGES.load(Relaxed),
            crate::swap::WB_HITS.load(Relaxed)
        )
    } else {
        locks
    };
    crate::println!(
        "[proc] pid 1 of {} exited with code {code} ({} ms cpu, {} KiB at exit, {} syscalls{locks}{share}{tlb}){}",
        p.image,
        cpu / 1000,
        pages * 4,
        p.syscalls.load(Ordering::Relaxed),
        match &result {
            Err(e) if code > 128 => format!(": {e}"),
            _ => String::new(),
        }
    );
    // 剩下的地址空间（不该有：每个线程结束时放掉自己的那份）
    for m in p.mms.drain(..) {
        drop(unsafe { Box::from_raw(m) });
    }
    mmx::drop_all(sh);
    locks::pod_gone(sh);
    host(sh).flush(&p.io.out);
    Ok(done(core::mem::take(&mut p.io.out), result, cpu / 10, code))
}

fn done(out: String, result: Result<(), String>, fuel: u64, code: i32) -> Exec {
    Exec {
        result,
        out,
        fuel_used: fuel,
        stack: vec![Value::Int(code as i64)],
    }
}

/// 整个 Pod 停下：所有线程下次回到内核时退出，睡着的叫醒
fn fatal(sh: Sh, why: String, code: i32) {
    let p = pod(sh);
    if p.fatal.is_none() {
        p.fatal = Some((why, code));
    }
    kill_all(sh);
}

fn kill_all(sh: Sh) {
    let p = pod(sh);
    for t in p.tasks.values_mut() {
        t.kill = true;
    }
    p.kick();
    for &m in &p.mms {
        crate::process::kick_user(unsafe { (*m).asp.cr3() });
    }
}

/// 隔一个时间片做一次的事：送输出、心跳、看 CANCEL（给 1 号进程发 SIGTERM，宽限期过了整个杀掉）、
/// 到点的 alarm。`force` 时不管隔了多久。
/// 控制面转来的请求：取新来的，已经在转的推一步，转完的回答回去（tick 里，没有别的线程在宿主调用里时）
fn forward(sh: Sh) {
    let p = pod(sh);
    let h = host(sh);
    let pod_ip = h
        .pod_ip()
        .and_then(|s| ak_proto::dns::parse_ipv4(&s))
        .map(smoltcp::wire::Ipv4Address::from);
    while let Some(inv) = h.take_invoke() {
        let r = match pod_ip {
            Some(ip) => net::fwd_start(ip, &inv),
            None => Err((502, "this pod has no address on the pod network\n".into())),
        };
        match r {
            Ok(f) => p.fwds.push(f),
            Err((code, body)) => h.invoked(inv.call, code, &body),
        }
    }
    let mut i = 0;
    while i < p.fwds.len() {
        match net::fwd_step(&mut p.fwds[i]) {
            Some((code, body)) => {
                let f = p.fwds.swap_remove(i);
                h.invoked(f.call, code, &body);
            }
            None => i += 1,
        }
    }
}

fn tick(sh: Sh, force: bool) {
    let p = pod(sh);
    let now = crate::clock::millis();
    if !force && now < p.next_tick {
        return;
    }
    p.next_tick = now + SLICE_MS;
    // CPU 时间（共享锁下的快路径不查，每个时间片在这里查一次）
    let used = p.cpu_us();
    if used > p.budget_us && p.fatal.is_none() {
        let why = format!(
            "CPU time limit exceeded: used {} ms of {} ms (process killed)",
            used / 1000,
            p.budget_us / 1000
        );
        fatal(sh, why, 152);
    }
    let h = host(sh);
    if p.io.host_busy == 0 {
        h.flush(&p.io.out);
        // 这个 Pod 的内存（节点按 Pod 记下，memory.pressure Hook 看它离 limits.memory 多远）
        h.mem_usage(ak_vm::MemUsage {
            used: p.mem_pages() * 4096,
            swap: swp::pod_swapped(sh) * 4096,
            reclaimed: swp::reclaimed(sh) * 4096,
        });
        h.tick();
        forward(sh);
    }
    match &p.term {
        None => {
            if let Some(why) = h.cancelled() {
                let grace = h.cancel_grace_ms().unwrap_or(DEFAULT_GRACE_MS);
                crate::println!(
                    "[proc] {}: {why}: SIGTERM to pid 1, {} ms grace period",
                    p.image,
                    grace
                );
                p.term = Some((now + grace, why));
                // 和容器运行时一样从 pid 名字空间外面发：1 号进程没装处理函数时不起作用
                send_group(
                    sh,
                    1,
                    sig::SIGTERM,
                    Info {
                        signo: sig::SIGTERM,
                        code: sig::SI_USER,
                        ..Info::default()
                    },
                );
            }
        }
        Some((at, why)) if now >= *at => {
            let why = format!("{why}: killed after the grace period (SIGKILL)");
            fatal(sh, why, 137);
        }
        Some(_) => {}
    }
    // alarm（ITIMER_REAL）
    let due: Vec<u32> = p
        .groups
        .values_mut()
        .filter(|g| g.alarm.0 != 0 && now >= g.alarm.0)
        .map(|g| {
            g.alarm.0 = if g.alarm.1 > 0 { now + g.alarm.1 } else { 0 };
            g.pid
        })
        .collect();
    for pid in due {
        send_group(
            sh,
            pid,
            sig::SIGALRM,
            Info {
                signo: sig::SIGALRM,
                code: sig::SI_KERNEL,
                ..Info::default()
            },
        );
    }
    // 快路径的缺页还能用多少页（拿着独占锁：这时没有快路径在跑）
    refresh_budget(sh);
}

/// 最近一个到点的 alarm（阻塞时最多睡到那时）
fn next_alarm(sh: Sh) -> u64 {
    pod(sh)
        .groups
        .values()
        .filter(|g| g.alarm.0 != 0)
        .map(|g| g.alarm.0)
        .min()
        .unwrap_or(u64::MAX)
}

/// 等 `cond` 成立：不成立就放开 Pod 锁（和大锁）睡一会儿（最多 [`BLOCK_POLL_MS`]，状态变了的一方会叫醒）再看。
/// 线程要结束时返回 Err(EINTR)；`intr` 时有要处理的信号也返回 Err(EINTR)；过了 `deadline`（毫秒时钟）
/// 返回 Err(ETIMEDOUT)。
fn block<R>(
    lp: LProc,
    deadline: Option<u64>,
    intr: bool,
    mut cond: impl FnMut(&mut Pod<'static>) -> Option<R>,
) -> Result<R, i32> {
    let sh = lp.sh;
    // 进来时替这个 Pod 拿着大锁的（等的条件看网络协议栈），每次醒来都再拿
    let had = pod(sh).node;
    loop {
        let p = pod(sh);
        if let Some(r) = cond(p) {
            return Ok(r);
        }
        if lp.t().kill || p.fatal.is_some() {
            return Err(EINTR);
        }
        if intr && deliverable(lp).is_some() {
            return Err(EINTR);
        }
        let now = crate::clock::millis();
        if deadline.is_some_and(|d| now >= d) {
            return Err(ETIMEDOUT);
        }
        tick(sh, false);
        let mut ms = BLOCK_POLL_MS;
        if let Some(d) = deadline {
            ms = ms.min(d.saturating_sub(now).max(1));
        }
        ms = ms.min(next_alarm(sh).saturating_sub(now).max(1));
        let p = pod(sh);
        let s = p.rt.seq();
        p.waiters.fetch_add(1, Ordering::SeqCst);
        let rt = p.rt;
        punlock(sh);
        rt.wait(s, ms);
        plock(sh);
        if had {
            node(sh);
        }
        let p = pod(sh);
        p.waiters.fetch_sub(1, Ordering::SeqCst);
    }
}

/// [`block`] 的快路径版本：调用方拿着共享锁（`mode` 进来时是 Shared），`cond` 只能看线程自己的状态和
/// futex 表（自己拿 futex 表的锁）。该 tick 的时候临时换成独占锁 tick 一下（`mode` 跟着变）。
fn block_shared<R>(
    lp: LProc,
    mode: &mut Mode,
    deadline: Option<u64>,
    intr: bool,
    mut cond: impl FnMut(&Pod<'static>) -> Option<R>,
) -> Result<R, i32> {
    let sh = lp.sh;
    loop {
        let p = pod(sh);
        // 先登记、记下事件计数，再看条件：叫醒的一方（改了条件以后 kick）不会漏掉
        p.waiters.fetch_add(1, Ordering::SeqCst);
        let s = p.rt.seq();
        let r = (|| {
            if let Some(r) = cond(p) {
                return Some(Ok(r));
            }
            if lp.t().kill || p.fatal.is_some() {
                return Some(Err(EINTR));
            }
            if intr && deliverable(lp).is_some() {
                return Some(Err(EINTR));
            }
            if deadline.is_some_and(|d| crate::clock::millis() >= d) {
                return Some(Err(ETIMEDOUT));
            }
            None
        })();
        if let Some(r) = r {
            p.waiters.fetch_sub(1, Ordering::SeqCst);
            return r;
        }
        let now = crate::clock::millis();
        if now >= p.next_tick {
            // 送输出、心跳、看 CANCEL、alarm 要独占锁：换过去 tick 完接着用独占锁等（条件照样看得到）
            p.waiters.fetch_sub(1, Ordering::SeqCst);
            upgrade(sh, mode);
            tick(sh, false);
            continue;
        }
        let mut ms = BLOCK_POLL_MS.min(p.next_tick.saturating_sub(now).max(1));
        if let Some(d) = deadline {
            ms = ms.min(d.saturating_sub(now).max(1));
        }
        let rt = p.rt;
        let m = *mode;
        unlock_mode(sh, m);
        rt.wait(s, ms);
        match m {
            Mode::Excl => plock(sh),
            Mode::Shared => plock_shared(sh),
        }
        pod(sh).waiters.fetch_sub(1, Ordering::SeqCst);
    }
}

/// 一个线程的内核线程：跑到线程结束。调用时拿着 Pod 的独占锁，返回时也拿着。
///
/// 回到内核以后先只拿 Pod 的共享锁：时钟中断打断、快路径的系统调用（[`fast_syscall`]）、按需分页和写时复制的
/// 缺页（[`fast_fault`]）在共享锁下处理，同一个 Pod 的几个线程、几个进程同时处理；要碰 Pod 共享的状态时
/// （别的系统调用、慢的缺页、tick、投递信号、作业控制、结束）换成独占锁。
fn task_main(sh: Sh, tid: u32) {
    let mut mode = Mode::Excl;
    loop {
        let p = pod(sh);
        let Some(lp) = lp_of(sh, tid) else {
            break;
        };
        if mode == Mode::Shared {
            // 共享锁下只看要不要换成独占锁（看的字段只有拿着独占锁的人改，这时没人在改）
            let t = lp.t();
            let need = p.fatal.is_some()
                || t.kill
                || crate::clock::millis() >= p.next_tick
                || lp.g().stopped
                || p.io.overflow
                || deliverable(lp).is_some();
            if need {
                upgrade(sh, &mut mode);
                continue;
            }
        } else {
            if p.fatal.is_some() {
                break;
            }
            if lp.t().kill {
                break;
            }
            tick(sh, false);
            if lp.t().kill || pod(sh).fatal.is_some() {
                break;
            }
            deliver(lp);
            if lp.t().kill {
                break;
            }
            if lp.g().stopped {
                // 作业控制：整个进程停着，等 SIGCONT（或者 SIGKILL）
                let pid = lp.pid();
                let _ = block(lp, None, false, |p| match p.groups.get(&pid) {
                    Some(g) if g.stopped => None,
                    _ => Some(()),
                });
                continue;
            }
            // 快路径的缺页还能用多少页（这时没有快路径在跑，算得准）
            refresh_budget(sh);
        }
        // 地址空间在这个线程跑的时候不会被释放（线程拿着它的一份引用）
        let asp: *const AddressSpace = &lp.m().asp;
        let th: *mut UThread = &mut lp.t().th;
        // 用户代码在 Pod 锁和大锁外跑：几个 Pod、一个 Pod 的几个线程在几个 CPU 上真正并行
        unlock_mode(sh, mode);
        let trap = unsafe { (*th).enter(&*asp, SLICE_MS) };
        if trap == Trap::Preempt {
            crate::sched::preempt_point();
        }
        let p = pod(sh);
        match trap {
            Trap::Preempt => {
                plock_shared(sh);
                mode = Mode::Shared;
                continue;
            }
            Trap::Syscall => {
                let n = unsafe { (*th).ctx.rax };
                if FAST_NRS.contains(&n) || fio::NRS.contains(&n) {
                    plock_shared(sh);
                    mode = Mode::Shared;
                    count_syscall(sh);
                    if fast_syscall(lp, n, &mut mode) {
                        let p = pod(sh);
                        p.fast_syscalls.fetch_add(1, Ordering::Relaxed);
                        // futex WAKE 叫醒了别的线程（别的快路径调用不改别人等的状态）
                        if n == nr::FUTEX {
                            p.kick();
                        }
                        continue;
                    }
                    // 快路径做不了（要补页、要碰别的状态）：什么都还没做，换独占锁按慢路径重做
                    upgrade(sh, &mut mode);
                } else {
                    plock(sh);
                    mode = Mode::Excl;
                    count_syscall(sh);
                }
            }
            Trap::Fault { vector: 14, .. } => {
                plock_shared(sh);
                mode = Mode::Shared;
                p.faults.fetch_add(1, Ordering::Relaxed);
                count_par(sh);
                if let Trap::Fault { error, cr2, .. } = trap {
                    if fast_fault(lp, cr2, error) {
                        pod(sh).fast_faults.fetch_add(1, Ordering::Relaxed);
                        lp.t().oom_since = 0;
                        continue;
                    }
                }
                upgrade(sh, &mut mode);
            }
            Trap::Fault { .. } => {
                plock(sh);
                mode = Mode::Excl;
            }
        }
        // 慢路径：拿着独占锁
        let p = pod(sh);
        let used = p.cpu_us();
        if used > p.budget_us {
            let why = format!(
                "CPU time limit exceeded: used {} ms of {} ms (process killed)",
                used / 1000,
                p.budget_us / 1000
            );
            fatal(sh, why, 152);
            break;
        }
        match trap {
            Trap::Preempt => {}
            Trap::Syscall => {
                syscall(lp);
                swp::unpin(sh);
                let p = pod(sh);
                p.kick();
                if p.io.overflow {
                    fatal(sh, "output limit exceeded (process killed)".into(), 153);
                }
            }
            Trap::Fault {
                vector: 14,
                error,
                cr2,
                rip,
            } => {
                swp::pin(sh, lp.m, cr2 & !4095, (cr2 & !4095) + 4096);
                lp.t().user_fault = true;
                let r = lp.fault_in(cr2, error & 2 != 0, error & 16 != 0);
                lp.t().user_fault = false;
                swp::unpin(sh);
                match r {
                    Ok(true) => lp.t().oom_since = 0,
                    Ok(false) if core::mem::take(&mut lp.t().bus) => {
                        // 共享文件映射里文件末尾以后的页
                        force_signal(
                        lp,
                        sig::SIGBUS,
                        sig::BUS_ADRERR,
                        cr2,
                        format!("bus error (beyond the end of a mapped file) at {cr2:#x} rip={rip:#x}"),
                    );
                    }
                    Ok(false) => {
                        let (what, s) = crate::syscall::describe_fault(14, error, cr2);
                        let code = if error & 1 != 0 {
                            sig::SEGV_ACCERR
                        } else {
                            sig::SEGV_MAPERR
                        };
                        force_signal(lp, s as u32, code, cr2, format!("{what} at rip={rip:#x}"));
                    }
                    Err(()) if core::mem::take(&mut lp.t().oom_wait) => {
                        // 节点内存不够、OOM killer 杀了别的进程：放开锁等它的内存放出来，再试这条指令
                        let now = crate::clock::millis();
                        let t = lp.t();
                        if t.oom_since == 0 {
                            t.oom_since = now;
                        }
                        if now - t.oom_since > 10_000 {
                            fatal(
                                sh,
                                "OOMKilled: the node ran out of memory (waited 10 s for the OOM killer's victim)".into(),
                                137,
                            );
                        } else {
                            punlock(sh);
                            crate::sched::sleep_ms(20);
                            plock(sh);
                        }
                    }
                    Err(()) if core::mem::take(&mut lp.t().oom_node) => {
                        // OOM killer 挑中了这个进程（已经杀了），或者没有能杀的
                        if !lp.t().kill && pod(sh).fatal.is_none() {
                            fatal(sh, "OOMKilled: the node ran out of memory".into(), 137);
                        }
                    }
                    Err(()) => {
                        let why = format!(
                            "memory limit exceeded (OOMKilled): limit {} KiB",
                            pod(sh).limit >> 10
                        );
                        fatal(sh, why, 137);
                    }
                }
            }
            Trap::Fault {
                vector,
                error,
                cr2,
                rip,
            } => {
                let (what, s) = crate::syscall::describe_fault(vector, error, cr2);
                force_signal(
                    lp,
                    s as u32,
                    sig::SI_KERNEL,
                    rip,
                    format!("{what} at rip={rip:#x}"),
                );
            }
        }
    }
    upgrade(sh, &mut mode);
    exit_thread(sh, tid);
}

/// 数一个系统调用：别的 Pod 的线程这时也拿着它们自己的 Pod 锁在内核里的（一把大锁下这不会发生）、
/// 这个 Pod 的别的线程也在内核里的（一把 Pod 锁下这不会发生）
fn count_syscall(sh: Sh) {
    let p = pod(sh);
    p.syscalls.fetch_add(1, Ordering::Relaxed);
    if IN_POD.load(Ordering::SeqCst) > p.in_kernel.load(Ordering::SeqCst) {
        p.par_syscalls.fetch_add(1, Ordering::Relaxed);
    }
    count_par(sh);
}

/// 这个 Pod 的别的线程也拿着 Pod 锁在内核里（只有共享锁下才会）
fn count_par(sh: Sh) {
    let p = pod(sh);
    if p.in_kernel.load(Ordering::SeqCst) > 1 {
        p.par_intra.fetch_add(1, Ordering::Relaxed);
    }
}

// ------------------------------------------------------------------ 快路径（只拿 Pod 的共享锁）

/// 快路径处理的系统调用：只碰线程自己的状态、自己的地址空间、futex 表的
const FAST_NRS: [u64; 23] = [
    nr::MMAP,
    nr::MUNMAP,
    nr::MPROTECT,
    nr::BRK,
    nr::GETPID,
    nr::GETTID,
    nr::GETPPID,
    nr::GETUID,
    nr::GETEUID,
    nr::GETGID,
    nr::GETEGID,
    nr::CLOCK_GETTIME,
    nr::CLOCK_GETRES,
    nr::GETTIMEOFDAY,
    nr::TIME,
    nr::GETRANDOM,
    nr::GETCPU,
    nr::SCHED_GETAFFINITY,
    nr::SCHED_YIELD,
    nr::MADVISE,
    nr::RT_SIGPROCMASK,
    nr::FUTEX,
    nr::NANOSLEEP,
];

/// 快路径的缺页能用多少页：内存上限减去现在用的（拿着独占锁时调，这时没有快路径在跑）
fn refresh_budget(sh: Sh) {
    let p = pod(sh);
    let b = if p.limit_pages() == 0 {
        i64::MAX / 2
    } else {
        p.limit_pages() as i64 - p.mem_pages() as i64
    };
    p.fast_budget.store(b, Ordering::SeqCst);
}

/// 快路径要 `n` 页：预算里扣，扣不出来（快到内存上限了）返回 false（走慢路径，在那里换出、OOM）
fn reserve(sh: Sh, n: i64) -> bool {
    let p = pod(sh);
    if p.fast_budget.fetch_sub(n, Ordering::SeqCst) >= n {
        true
    } else {
        p.fast_budget.fetch_add(n, Ordering::SeqCst);
        false
    }
}

fn refund(sh: Sh, n: i64) {
    if n != 0 {
        pod(sh).fast_budget.fetch_add(n, Ordering::SeqCst);
    }
}

/// 拿着地址空间的锁读用户内存（每一页都已经映射着；没映射的返回 None，调用方走慢路径去补）
fn fast_rd(lp: LProc, va: u64, len: usize) -> Option<Vec<u8>> {
    let m = lp.m();
    m.lk.read();
    let r = asp_read(&m.asp, va, len);
    m.lk.read_unlock();
    r
}

/// 拿着地址空间的锁写用户内存（每一页都已经映射着、可写；写时复制的页返回 Err，调用方走慢路径）
fn fast_wr(lp: LProc, va: u64, data: &[u8]) -> Result<(), ()> {
    let m = lp.m();
    m.lk.read();
    let r = asp_write(&m.asp, va, data);
    m.lk.read_unlock();
    r
}

/// 写用户内存：快的不行就换成独占锁、按慢路径补页再写（只用在已经做完、不会重做的那一步之后）
fn wr_any(lp: LProc, mode: &mut Mode, va: u64, data: &[u8]) -> Result<(), i32> {
    if *mode == Mode::Shared {
        if fast_wr(lp, va, data).is_ok() {
            return Ok(());
        }
        upgrade(lp.sh, mode);
    }
    let r = lp.wr(va, data);
    swp::unpin(lp.sh);
    r
}

/// 系统调用的快路径（拿着共享锁进来）：处理了（结果写进 rax）返回 true；返回 false 时什么都还没做，
/// 调用方换成独占锁按慢路径重做。处理中间可能换成了独占锁（`mode`）。
fn fast_syscall(lp: LProc, n: u64, mode: &mut Mode) -> bool {
    let sh = lp.sh;
    let c = &lp.t().th.ctx;
    let x = [c.rdi, c.rsi, c.rdx, c.r10, c.r8, c.r9];
    let [a, b, d, _e, _f, _g] = x;
    // strace 要把每个调用记进日志：走慢路径
    if pod(sh).strace {
        return false;
    }
    let r: Result<i64, i32> = match n {
        nr::GETPID => Ok(lp.pid() as i64),
        nr::GETTID => Ok(lp.tid() as i64),
        nr::GETPPID => Ok(lp.g().ppid as i64),
        nr::GETUID | nr::GETEUID => Ok(pod(sh).fs.uid as i64),
        nr::GETGID | nr::GETEGID => Ok(pod(sh).fs.gid as i64),
        nr::MADVISE => Ok(0),
        nr::CLOCK_GETTIME | nr::CLOCK_GETRES => {
            // 进程的 CPU 时间要加别的线程的（它们正在改）：走慢路径
            if a == 2 {
                return false;
            }
            let Some((s, ns)) = clock(a, lp) else {
                return false;
            };
            if b != 0 {
                let t = if n == nr::CLOCK_GETRES {
                    ts(0, 1_000_000)
                } else {
                    ts(s, ns)
                };
                if fast_wr(lp, b, &t).is_err() {
                    return false;
                }
            }
            Ok(0)
        }
        nr::GETTIMEOFDAY => {
            let (s, ns) = clock(0, lp).unwrap_or((0, 0));
            if a != 0 && fast_wr(lp, a, &ts(s, ns / 1000)).is_err() {
                return false;
            }
            Ok(0)
        }
        nr::TIME => {
            let s = crate::rtc::unix_now();
            if a != 0 && fast_wr(lp, a, &s.to_le_bytes()).is_err() {
                return false;
            }
            Ok(s as i64)
        }
        nr::GETRANDOM => {
            if b > 4096 {
                return false;
            }
            let mut buf = vec![0u8; b as usize];
            crate::rng::fill(&mut buf);
            if fast_wr(lp, a, &buf).is_err() {
                return false;
            }
            Ok(buf.len() as i64)
        }
        nr::GETCPU => {
            let cpu = crate::sched::this_cpu() as u32;
            if a != 0 && fast_wr(lp, a, &cpu.to_le_bytes()).is_err() {
                return false;
            }
            if b != 0 && fast_wr(lp, b, &0u32.to_le_bytes()).is_err() {
                return false;
            }
            Ok(0)
        }
        nr::SCHED_GETAFFINITY => {
            if b < 8 {
                Err(EINVAL)
            } else {
                let n = crate::sched::ncpus().clamp(1, 64);
                let mask = if n == 64 { u64::MAX } else { (1u64 << n) - 1 };
                if fast_wr(lp, d, &mask.to_le_bytes()).is_err() {
                    return false;
                }
                Ok(8)
            }
        }
        nr::SCHED_YIELD => {
            let m = *mode;
            unlock_mode(sh, m);
            crate::sched::yield_now();
            match m {
                Mode::Excl => plock(sh),
                Mode::Shared => plock_shared(sh),
            }
            Ok(0)
        }
        nr::RT_SIGPROCMASK => {
            // 只改自己的屏蔽字（放开了屏蔽的挂起信号在回用户态之前投递：那时换独占锁）
            let set = if b != 0 {
                match fast_rd(lp, b, 8) {
                    Some(v) => Some(u64::from_le_bytes(v.try_into().unwrap())),
                    None => return false,
                }
            } else {
                None
            };
            if set.is_some() && !(0..=2).contains(&a) {
                Err(EINVAL)
            } else {
                let t = lp.t();
                if d != 0 && fast_wr(lp, d, &t.sigmask.to_le_bytes()).is_err() {
                    return false;
                }
                if let Some(set) = set {
                    t.sigmask = match a {
                        0 => t.sigmask | set,
                        1 => t.sigmask & !set,
                        _ => set,
                    } & !sig::UNBLOCKABLE;
                }
                Ok(0)
            }
        }
        nr::FUTEX => match fast_futex(lp, x, mode) {
            Some(r) => r,
            None => return false,
        },
        nr::MMAP => match fast_mmap(lp, x) {
            Some(r) => r,
            None => return false,
        },
        nr::MUNMAP => match fast_munmap(lp, a, b) {
            Some(r) => r,
            None => return false,
        },
        nr::MPROTECT => match fast_mprotect(lp, a, b, d) {
            Some(r) => r,
            None => return false,
        },
        nr::BRK => match fast_brk(lp, a) {
            Some(r) => r,
            None => return false,
        },
        n if fio::NRS.contains(&n) => match fio::fast(lp, n, x, mode) {
            Some(r) => r,
            None => return false,
        },
        nr::NANOSLEEP => {
            // 睡之前要送输出（拿大锁）时走慢路径
            let p = pod(sh);
            if p.io.out.len() != p.flushed {
                return false;
            }
            let Some(req) = fast_rd(lp, a, 16) else {
                return false;
            };
            let s = i64::from_le_bytes(req[..8].try_into().unwrap());
            let ns = i64::from_le_bytes(req[8..].try_into().unwrap());
            if s < 0 || !(0..1_000_000_000).contains(&ns) {
                Err(EINVAL)
            } else {
                let ms = (s as u64).saturating_mul(1000) + (ns as u64).div_ceil(1_000_000);
                let until = crate::clock::millis() + ms.min(86_400_000_000);
                match block_shared(lp, mode, Some(until), true, |_| None::<()>) {
                    Err(ETIMEDOUT) | Ok(()) => {
                        if b != 0 {
                            let _ = wr_any(lp, mode, b, &[0u8; 16]);
                        }
                        Ok(0)
                    }
                    Err(err) => {
                        if b != 0 {
                            let left = until.saturating_sub(crate::clock::millis());
                            let _ =
                                wr_any(lp, mode, b, &ts(left / 1000, (left % 1000) * 1_000_000));
                        }
                        Err(err)
                    }
                }
            }
        }
        _ => return false,
    };
    let v = match r {
        Ok(v) => v,
        Err(e) => -(e as i64),
    };
    lp.t().th.ctx.rax = v as u64;
    true
}

/// futex 的快路径：私有的、匿名共享映射里的 futex（键不用页缓存的对象、值所在的页已经映射着）。
/// 返回 None 时什么都还没做（走慢路径）。值的检查和登记等待在 futex 表的锁里一起做（WAKE 也拿它），
/// 所以“看到值没变、睡下”和“改了值、叫醒”不会错开。
fn fast_futex(lp: LProc, x: [u64; 6], mode: &mut Mode) -> Option<Result<i64, i32>> {
    let [ua, op, val, timeout, _ua2, val3] = x;
    let sh = lp.sh;
    let cmd = op & 0x7f;
    if ua % 4 != 0 {
        return None;
    }
    if !matches!(
        cmd,
        FUTEX_WAIT | FUTEX_WAIT_BITSET | FUTEX_WAKE | FUTEX_WAKE_BITSET
    ) {
        return None;
    }
    let bitset = match cmd {
        FUTEX_WAIT | FUTEX_WAKE => u32::MAX,
        _ => val3 as u32,
    };
    if bitset == 0 {
        return Some(Err(EINVAL));
    }
    let wait = matches!(cmd, FUTEX_WAIT | FUTEX_WAIT_BITSET);
    // 超时（只读用户内存，什么都还没改）
    let deadline = if wait && timeout != 0 {
        let b = fast_rd(lp, timeout, 16)?;
        let s = i64::from_le_bytes(b[..8].try_into().unwrap());
        let ns = i64::from_le_bytes(b[8..].try_into().unwrap());
        if s < 0 || !(0..1_000_000_000).contains(&ns) {
            return Some(Err(EINVAL));
        }
        let ms = (s as u64).saturating_mul(1000) + (ns as u64).div_ceil(1_000_000);
        if cmd == FUTEX_WAIT {
            Some(crate::clock::millis() + ms)
        } else {
            let clk = if op & FUTEX_CLOCK_REALTIME != 0 { 0 } else { 1 };
            let (s, ns) = clock(clk, lp).unwrap_or((0, 0));
            let now = s * 1000 + ns / 1_000_000;
            Some(crate::clock::millis() + ms.saturating_sub(now))
        }
    } else {
        None
    };
    let p = pod(sh);
    let m = lp.m();
    let tid = lp.tid();
    m.lk.lock();
    // 键：私有的按（地址空间, 地址）；没带 FUTEX_PRIVATE_FLAG 的在共享文件映射里时要页缓存的对象：走慢路径
    if op & FUTEX_PRIVATE_FLAG == 0 && m.vmas.find(ua).is_some_and(|v| v.shared && v.obj != 0) {
        m.lk.unlock();
        return None;
    }
    let Some(cur) = asp_read(&m.asp, ua, 4) else {
        // 页还没映射：慢路径补上
        m.lk.unlock();
        return None;
    };
    let (space, key) = futex_key(lp, ua, op);
    let fl = p.futex_lk.lock();
    let r = if wait {
        if u32::from_le_bytes(cur.try_into().unwrap()) != val as u32 {
            Some(Err(EAGAIN))
        } else {
            unsafe { (*core::ptr::addr_of_mut!((*sh).futex)).wait(space, key, tid, bitset) };
            None
        }
    } else {
        let k =
            unsafe { (*core::ptr::addr_of_mut!((*sh).futex)).wake(space, key, val as u32, bitset) };
        Some(Ok(k as i64))
    };
    drop(fl);
    m.lk.unlock();
    if let Some(r) = r {
        return Some(r);
    }
    // 睡到被叫醒（或者超时、信号、线程要结束）
    let r = block_shared(lp, mode, deadline, true, |p| {
        let _g = p.futex_lk.lock();
        p.futex.woken(tid).then_some(())
    });
    {
        let _g = pod(sh).futex_lk.lock();
        unsafe { (*core::ptr::addr_of_mut!((*sh).futex)).leave(tid) };
    }
    Some(r.map(|_| 0))
}

/// 匿名私有映射的 mmap（不带 MAP_FIXED）：只改自己的地址空间的区域（拿着它的锁）。文件映射、共享映射、
/// 固定地址的（可能要拆掉原来的映射）、严格记账的 overcommit（要看全节点的承诺量）返回 None（走慢路径）
fn fast_mmap(lp: LProc, x: [u64; 6]) -> Option<Result<i64, i32>> {
    let [addr, len, prot, flags, _fd, off] = x;
    const MAP_SHARED: u64 = 0x01;
    const MAP_FIXED: u64 = 0x10;
    const MAP_ANONYMOUS: u64 = 0x20;
    const MAP_FIXED_NOREPLACE: u64 = 0x100000;
    if flags & MAP_ANONYMOUS == 0
        || flags & (MAP_SHARED | MAP_FIXED | MAP_FIXED_NOREPLACE) != 0
        || swp::OVERCOMMIT.load(Ordering::Relaxed) == 2
    {
        return None;
    }
    if len == 0 || off % 4096 != 0 {
        return Some(Err(EINVAL));
    }
    let prot = prot as u32 & 7;
    if prot & PROT_WRITE != 0 && prot & PROT_EXEC != 0 {
        return Some(Err(EACCES));
    }
    let size = match len.checked_add(4095) {
        Some(v) => v & !4095,
        None => return Some(Err(ENOMEM)),
    };
    if prot & PROT_WRITE != 0 && !swp::may_commit(lp.sh, size / 4096) {
        return Some(Err(ENOMEM));
    }
    let m = lp.m();
    m.lk.lock();
    let hint_ok = addr != 0
        && addr % 4096 == 0
        && addr >= MMAP_BOTTOM
        && addr.saturating_add(size) <= MMAP_TOP
        && !m.vmas.iter().any(|v| v.start < addr + size && addr < v.end);
    let start = if hint_ok {
        Some(addr)
    } else {
        m.vmas.find_free(size, MMAP_BOTTOM, MMAP_TOP)
    };
    let r = match start {
        Some(start) => {
            // 挑的是空着的地方：不会盖住别的映射
            let old = m.vmas.insert_ext(start, start + size, prot, false, 0, 0);
            debug_assert!(old.is_empty());
            Ok(start as i64)
        }
        None => Err(ENOMEM),
    };
    m.lk.unlock();
    Some(r)
}

/// munmap：要拆的全是匿名私有映射、地址空间里没有换出去的页和交换缓存时在这里拆（拿着地址空间的锁；
/// 有别的线程共用这个地址空间时先做 TLB 击落再放页）。别的返回 None（走慢路径）
fn fast_munmap(lp: LProc, a: u64, b: u64) -> Option<Result<i64, i32>> {
    if a % 4096 != 0 || b == 0 {
        return Some(Err(EINVAL));
    }
    let end = a.saturating_add(b.div_ceil(4096) * 4096).min(USER_TOP);
    let sh = lp.sh;
    let m = lp.m();
    m.lk.lock();
    let simple = m.asp.swapped == 0
        && !m.asp.has_swcache()
        && m.vmas
            .iter()
            .filter(|v| v.start < end && a < v.end)
            .all(|v| v.obj == 0 && !v.shared);
    if !simple {
        m.lk.unlock();
        return None;
    }
    let before = m.asp.charged();
    let mut freed = Vec::new();
    for (s, e) in m.vmas.remove(a, end) {
        let mut va = s & !4095;
        while va < e {
            if let Some(pa) = m.asp.unmap_keep(va) {
                freed.push(pa);
            }
            va += 4096;
        }
    }
    // 别的 CPU 上跑着同一个地址空间的线程可能还缓存着这些页：先击落，再还页
    if !freed.is_empty() && m.refs > 1 {
        crate::process::shootdown(m.asp.cr3());
    }
    for pa in freed {
        crate::mm::free(pa);
    }
    refund(sh, before as i64 - m.asp.charged() as i64);
    m.lk.unlock();
    Some(Ok(0))
}

/// mprotect 的快路径：范围里全是匿名私有映射、地址空间里没有换出去的页时拿着地址空间的锁改区域和页表
/// （权限变了、别的 CPU 上跑着同一个地址空间的线程时 TLB 击落）。别的返回 None（走慢路径）
fn fast_mprotect(lp: LProc, a: u64, b: u64, d: u64) -> Option<Result<i64, i32>> {
    if a % 4096 != 0 {
        return Some(Err(EINVAL));
    }
    let prot = d as u32 & 7;
    if prot & PROT_WRITE != 0 && prot & PROT_EXEC != 0 {
        return Some(Err(EACCES));
    }
    let end = a.saturating_add(b.div_ceil(4096) * 4096);
    let m = lp.m();
    m.lk.lock();
    let simple = m.asp.swapped == 0
        && !m.asp.has_swcache()
        && m.vmas
            .iter()
            .filter(|v| v.start < end && a < v.end)
            .all(|v| v.obj == 0 && !v.shared);
    if !simple {
        m.lk.unlock();
        return None;
    }
    if !m.vmas.protect(a, end, prot) {
        m.lk.unlock();
        return Some(Err(ENOMEM));
    }
    let mut va = a;
    let mut changed = false;
    while va < end {
        changed |= m.asp.set_prot(va, prot_flags(prot), prot != 0);
        va += 4096;
    }
    if changed && m.refs > 1 {
        crate::process::shootdown(m.asp.cr3());
    }
    m.lk.unlock();
    Some(Ok(0))
}

/// brk 的快路径（拿着地址空间的锁）：往上长（不是严格记账时）只加区域；往回缩时要拆的页都是匿名私有、
/// 没有换出去的页才在这里拆（和 munmap 的快路径一样先击落再放页）。别的返回 None
fn fast_brk(lp: LProc, want: u64) -> Option<Result<i64, i32>> {
    if swp::OVERCOMMIT.load(Ordering::Relaxed) == 2 {
        return None;
    }
    let sh = lp.sh;
    let m = lp.m();
    m.lk.lock();
    let r = (|| {
        if want <= m.brk_start {
            return Some(m.brk as i64);
        }
        let new_top = want.div_ceil(4096) * 4096;
        let old_top = m.brk.div_ceil(4096) * 4096;
        if new_top > old_top {
            if new_top >= MMAP_BOTTOM
                || m.vmas
                    .iter()
                    .any(|v| v.start < new_top && old_top < v.end && v.start >= old_top)
            {
                return Some(m.brk as i64);
            }
            if !swp::may_commit(sh, (new_top - old_top) / 4096) {
                return Some(m.brk as i64);
            }
            let start = m.brk_start.div_ceil(4096) * 4096;
            m.vmas.insert(start, new_top, PROT_READ | PROT_WRITE);
        } else if new_top < old_top {
            let simple = m.asp.swapped == 0
                && !m.asp.has_swcache()
                && m.vmas
                    .iter()
                    .filter(|v| v.start < old_top && new_top < v.end)
                    .all(|v| v.obj == 0 && !v.shared);
            if !simple {
                return None;
            }
            let before = m.asp.charged();
            let mut freed = Vec::new();
            for (s, e) in m.vmas.remove(new_top, old_top) {
                let mut va = s & !4095;
                while va < e {
                    if let Some(pa) = m.asp.unmap_keep(va) {
                        freed.push(pa);
                    }
                    va += 4096;
                }
            }
            if !freed.is_empty() && m.refs > 1 {
                crate::process::shootdown(m.asp.cr3());
            }
            for pa in freed {
                crate::mm::free(pa);
            }
            refund(sh, before as i64 - m.asp.charged() as i64);
        }
        m.brk = want;
        Some(want as i64)
    })();
    m.lk.unlock();
    r.map(Ok)
}

/// 用户态缺页的快路径（拿着共享锁进来）：区域里的匿名私有页第一次碰（补一页清零的）、写时复制的页第一次写
/// （复制一份）、别的线程刚补好的页，拿着地址空间自己的锁在这里处理；文件映射、共享映射、换出去的页、
/// 快到内存上限、节点内存不够、不该访问的地址返回 false（走慢路径：换入、回收、OOM、信号）。
fn fast_fault(lp: LProc, cr2: u64, error: u64) -> bool {
    let sh = lp.sh;
    let m = lp.m();
    let page = cr2 & !4095;
    let write = error & 2 != 0;
    let exec = error & 16 != 0;
    m.lk.lock();
    let r = (|| -> Option<()> {
        if let Some((pa, f)) = m.asp.translate(page) {
            if exec && f & NX != 0 {
                return None;
            }
            if !write || f & W != 0 {
                // 别的线程刚补好（或者刚复制好）
                return Some(());
            }
            // 写时复制：借来的页（页缓存）、交换缓存里的页走慢路径
            let ef = m.asp.entry_flags(page)?;
            if ef & crate::paging::COW == 0
                || ef & crate::paging::BORROW != 0
                || m.asp.in_swcache(page)
            {
                return None;
            }
            let v = m.vmas.find(page)?;
            if v.prot & PROT_WRITE == 0 {
                return None;
            }
            let before = m.asp.charged();
            let want = if crate::mm::refs(pa) > 1 { 1 } else { 0 };
            if want > 0 && !reserve(sh, want) {
                return None;
            }
            match m.asp.break_cow(page, true) {
                Ok(true) => {
                    // 别的 CPU 上跑着同一个地址空间的线程可能缓存着旧页的只读映射
                    if m.refs > 1 {
                        crate::process::shootdown(m.asp.cr3());
                    }
                    let used = m.asp.charged() as i64 - before as i64;
                    refund(sh, want - used);
                    Some(())
                }
                _ => {
                    refund(sh, want);
                    None
                }
            }
        } else {
            let v = m.vmas.find(cr2)?;
            if v.prot == 0
                || (write && v.prot & PROT_WRITE == 0)
                || (exec && v.prot & PROT_EXEC == 0)
                || v.obj != 0
            {
                return None;
            }
            if m.asp.swapped > 0 && m.asp.swap_entry(page).is_some() {
                return None;
            }
            // 一页，加上最多三页页表
            if !reserve(sh, 4) {
                return None;
            }
            let Some(pa) = crate::mm::alloc_user_zeroed() else {
                refund(sh, 4);
                return None;
            };
            let before = m.asp.charged();
            match m.asp.map(page, pa, prot_flags(v.prot)) {
                Ok(()) => {
                    let used = m.asp.charged() as i64 - before as i64;
                    refund(sh, 4 - used);
                    Some(())
                }
                Err(_) => {
                    crate::mm::free(pa);
                    refund(sh, 4);
                    None
                }
            }
        }
    })();
    m.lk.unlock();
    r.is_some()
}

/// 起一个内核线程跑线程 `tid`
fn spawn_task(sh: Sh, tid: u32) {
    let p = pod(sh);
    p.live += 1;
    let ptr = SendPtr(sh);
    let prio = crate::sched::current_prio();
    // 新线程自己拿一份 Pod 锁的引用：它最后放开锁的时候 Pod 可能已经没了
    let lk = p.lk.clone();
    crate::sched::spawn(&format!("lx-{tid}"), prio, None, move || {
        let ptr = ptr;
        let sh = ptr.0;
        let _keep = lk;
        plock(sh);
        task_main(sh, tid);
        let p = pod(sh);
        p.live -= 1;
        p.kick();
        // 放开锁以后不再碰 Pod：主线程看到 live == 0 就会返回、释放它
        let rt = p.rt;
        rt.notify();
        punlock(sh);
    });
}

// ------------------------------------------------------------------ 线程和进程的结束

/// 线程退出（拿着 Pod 锁）：清 clear_tid 并唤醒、离开线程组；线程组空了就是进程结束
fn exit_thread(sh: Sh, tid: u32) {
    let p = pod(sh);
    let Some(t) = p.tasks.remove(&tid) else {
        return;
    };
    p.futex.leave(tid);
    let cpu = t.th.cpu_us();
    p.cpu_done += cpu;
    let mm = t.mm;
    let pid = t.pid;
    if t.clear_tid != 0 {
        let m = unsafe { &mut *mm };
        if m.refs > 1 {
            if let Some(g) = p.groups.get_mut(&pid) {
                let lp = LProc {
                    sh,
                    t: core::ptr::null_mut(),
                    g: &mut **g,
                    m: mm,
                };
                let _ = mmx::write_user(lp, t.clear_tid, &0u32.to_le_bytes());
            }
            p.futex.wake(mm as u64, t.clear_tid, 1, u32::MAX);
        }
    }
    release_mm(sh, mm);
    let last = match p.groups.get_mut(&pid) {
        Some(g) => {
            g.cpu_done += cpu;
            g.threads.retain(|&x| x != tid);
            g.threads.is_empty()
        }
        None => false,
    };
    if last {
        group_dead(sh, pid, sig::exit_status(t.code));
    }
    p.kick();
}

/// 放掉一份地址空间的引用；没人用了就释放（页表和页还给帧分配器）
fn release_mm(sh: Sh, m: *mut Mm) {
    let p = pod(sh);
    let mm = unsafe { &mut *m };
    mm.refs -= 1;
    if mm.refs == 0 {
        p.futex.drop_space(m as u64);
        p.mms.retain(|&x| x != m);
        drop(unsafe { Box::from_raw(m) });
        // 没人映射的共享文件页写回、释放
        mmx::sync_all(sh, true);
    }
}

/// 进程的最后一个线程结束了：关掉它的文件、子进程过继给 1 号进程、通知父进程（SIGCHLD、wait4）
fn group_dead(sh: Sh, pid: u32, last: i32) {
    let p = pod(sh);
    let Some(g) = p.groups.remove(&pid) else {
        return;
    };
    let status = g.exiting.unwrap_or(last);
    for o in p.groups.values_mut() {
        if o.ppid == pid {
            o.ppid = 1;
        }
    }
    if pid == 1 {
        p.init_status = Some(status);
        p.init_why = g.why.clone();
        kill_all(sh);
    } else {
        if status & 0x7f != 0 {
            // 被信号杀掉的进程：说明进日志（shell 也会打印，但不是所有父进程都会）
            if let Some(m) = &g.why {
                p.io.out.push_str(&format!("[pid {pid}] {m}\n"));
            }
        }
        if let Some(pg) = p.groups.get_mut(&g.ppid) {
            let a = pg.acts[sig::SIGCHLD as usize];
            if a.handler != sig::SIG_IGN && a.flags & sig::SA_NOCLDWAIT == 0 {
                pg.zombies.push((pid, status, g.pgid));
            }
            let (code, st) = if status & 0x7f == 0 {
                (sig::CLD_EXITED, (status >> 8) & 0xff)
            } else {
                (sig::CLD_KILLED, status & 0x7f)
            };
            let ppid = g.ppid;
            send_group(
                sh,
                ppid,
                sig::SIGCHLD,
                Info {
                    signo: sig::SIGCHLD,
                    code,
                    pid,
                    status: st,
                    ..Info::default()
                },
            );
        }
    }
    // 文件在这里关掉（管道的写端没了，读的一方读到结束）；进程的 POSIX 文件锁放掉
    locks::process_gone(sh, pid);
    drop(g);
    pod(sh).kick();
}

/// 整个进程结束（exit_group、致命信号）：所有线程下次回到内核时退出
fn group_exit(sh: Sh, pid: u32, status: i32, why: Option<String>) {
    let p = pod(sh);
    let Some(g) = p.groups.get_mut(&pid) else {
        return;
    };
    if g.exiting.is_none() {
        g.exiting = Some(status);
        g.why = why;
    }
    let ts = g.threads.clone();
    for t in ts {
        if let Some(t) = p.tasks.get_mut(&t) {
            t.kill = true;
        }
    }
    p.kick();
    kick_group(sh, pid);
}

// ------------------------------------------------------------------ 信号

/// 发给进程。1 号进程和 Linux 容器的 init 一样：没装处理函数的信号（SIGKILL 也是）别人发来不起作用。
fn send_group(sh: Sh, pid: u32, s: u32, info: Info) -> bool {
    let p = pod(sh);
    if !p.groups.contains_key(&pid) {
        return false;
    }
    if s == 0 || s > sig::NSIG {
        return true;
    }
    jobctl_on_send(sh, pid, s);
    let p = pod(sh);
    let g = p.groups.get_mut(&pid).unwrap();
    let a = g.acts[s as usize];
    // 和 Linux 一样，屏蔽着的信号不算“忽略”（处理方式可能在解除屏蔽之前改掉，signalfd / sigtimedwait
    // 也要拿到它）：照样挂起，1 号进程也是
    let blocked = p
        .tasks
        .values()
        .any(|t| t.pid == pid && t.sigmask & sig::bit(s) != 0)
        && s != sig::SIGKILL
        && s != sig::SIGSTOP;
    if !blocked && pid == 1 && (a.handler == sig::SIG_DFL || a.handler == sig::SIG_IGN) {
        return true;
    }
    if !blocked && sig::disposition(s, &a) == sig::Disposition::Ignore {
        return true;
    }
    let g = p.groups.get_mut(&pid).unwrap();
    g.pending |= sig::bit(s);
    g.info[s as usize] = info;
    if s == sig::SIGKILL {
        let why = format!("process {pid} killed by signal {s}");
        group_exit(sh, pid, sig::signal_status(s), Some(why));
    }
    p.kick();
    kick_group(sh, pid);
    true
}

/// 进程 `pid` 的线程在别的 CPU 的用户态上跑着：叫它们马上回到内核（处理信号、结束）
fn kick_group(sh: Sh, pid: u32) {
    let p = pod(sh);
    let mut seen: Vec<u64> = Vec::new();
    for t in p.tasks.values().filter(|t| t.pid == pid) {
        let cr3 = unsafe { (*t.mm).asp.cr3() };
        if !seen.contains(&cr3) {
            seen.push(cr3);
            crate::process::kick_user(cr3);
        }
    }
}

/// 作业控制在发信号的时候就生效（和 Linux 的 prepare_signal 一样）：SIGCONT 让停着的进程继续、
/// 丢掉挂起的停止信号（处理方式是忽略也一样）；停止信号丢掉挂起的 SIGCONT。
fn jobctl_on_send(sh: Sh, pid: u32, s: u32) {
    const STOPS: u64 = sig::bit(sig::SIGSTOP)
        | sig::bit(sig::SIGTSTP)
        | sig::bit(sig::SIGTTIN)
        | sig::bit(sig::SIGTTOU);
    let p = pod(sh);
    let Some(g) = p.groups.get_mut(&pid) else {
        return;
    };
    let clear = if s == sig::SIGCONT {
        STOPS
    } else if STOPS & sig::bit(s) != 0 {
        sig::bit(sig::SIGCONT)
    } else {
        return;
    };
    g.pending &= !clear;
    let resumed = s == sig::SIGCONT && g.stopped;
    if resumed {
        g.stopped = false;
        g.stop_report = None;
        g.cont_report = true;
    }
    let ts = g.threads.clone();
    for t in ts {
        if let Some(t) = p.tasks.get_mut(&t) {
            t.pending &= !clear;
        }
    }
    if resumed {
        notify_parent(sh, pid, sig::CLD_CONTINUED, sig::SIGCONT as i32);
        pod(sh).kick();
    }
}

/// 子进程停下 / 继续了：给父进程发 SIGCHLD（父进程的 SIGCHLD 带 SA_NOCLDSTOP 时不发；wait 照样报）
fn notify_parent(sh: Sh, pid: u32, code: i32, status: i32) {
    let p = pod(sh);
    let Some(ppid) = p.groups.get(&pid).map(|g| g.ppid) else {
        return;
    };
    let Some(pg) = p.groups.get(&ppid) else {
        return;
    };
    if pg.acts[sig::SIGCHLD as usize].flags & sig::SA_NOCLDSTOP != 0 {
        p.kick();
        return;
    }
    send_group(
        sh,
        ppid,
        sig::SIGCHLD,
        Info {
            signo: sig::SIGCHLD,
            code,
            pid,
            status,
            ..Info::default()
        },
    );
}

/// 发给一个线程（tgkill、SIGPIPE）
fn send_thread(sh: Sh, tid: u32, s: u32, info: Info) -> bool {
    let p = pod(sh);
    let Some(t) = p.tasks.get_mut(&tid) else {
        return false;
    };
    if s == 0 || s > sig::NSIG {
        return true;
    }
    let pid = t.pid;
    let blocked = t.sigmask & sig::bit(s) != 0 && s != sig::SIGKILL && s != sig::SIGSTOP;
    jobctl_on_send(sh, pid, s);
    let p = pod(sh);
    let a = p.groups[&pid].acts[s as usize];
    if !blocked
        && pid == 1
        && (a.handler == sig::SIG_DFL || a.handler == sig::SIG_IGN)
        && s != sig::SIGPIPE
    {
        return true;
    }
    if !blocked && sig::disposition(s, &a) == sig::Disposition::Ignore {
        return true;
    }
    let t = p.tasks.get_mut(&tid).unwrap();
    t.pending |= sig::bit(s);
    t.info[s as usize] = info;
    let cr3 = unsafe { (*t.mm).asp.cr3() };
    if s == sig::SIGKILL {
        let why = format!("process {pid} killed by signal {s}");
        group_exit(sh, pid, sig::signal_status(s), Some(why));
    }
    p.kick();
    // 它在别的 CPU 的用户态上跑着：叫它马上回到内核处理（不等下一个时钟中断）
    crate::process::kick_user(cr3);
    true
}

/// CPU 异常（SIGSEGV、SIGILL、SIGFPE、SIGTRAP、SIGBUS）：有处理函数、没被屏蔽就交给它，
/// 否则整个进程结束（1 号进程也是）
fn force_signal(lp: LProc, s: u32, code: i32, addr: u64, what: String) {
    let a = lp.g().acts[s as usize];
    let blocked = lp.t().sigmask & sig::bit(s) != 0;
    if sig::disposition(s, &a) == sig::Disposition::Handler && !blocked {
        let t = lp.t();
        t.pending |= sig::bit(s);
        t.info[s as usize] = Info {
            signo: s,
            code,
            addr,
            ..Info::default()
        };
        return;
    }
    let why = format!("process {} killed: {what}", lp.pid());
    group_exit(lp.sh, lp.pid(), sig::signal_status(s), Some(why));
}

/// 现在能投递的信号（挂起、没被屏蔽、处理方式不是忽略）
fn deliverable(lp: LProc) -> Option<u32> {
    let t = lp.t();
    let g = lp.g();
    let mut set = (t.pending | g.pending) & !(t.sigmask & !sig::UNBLOCKABLE);
    while let Some(s) = sig::first(set) {
        if sig::disposition(s, &g.acts[s as usize]) != sig::Disposition::Ignore {
            return Some(s);
        }
        set &= !sig::bit(s);
    }
    None
}

/// 回用户态之前：被打断的系统调用要不要重新执行，然后投递一个信号（默认动作，或者建帧进处理函数）
fn deliver(lp: LProc) {
    let t = lp.t();
    let g = lp.g();
    // 忽略的挂起信号直接丢掉
    let mut set = (t.pending | g.pending) & !(t.sigmask & !sig::UNBLOCKABLE);
    let mut picked = None;
    while let Some(s) = sig::first(set) {
        let a = g.acts[s as usize];
        let from_t = t.pending & sig::bit(s) != 0;
        let info = if from_t {
            t.pending &= !sig::bit(s);
            t.info[s as usize]
        } else {
            g.pending &= !sig::bit(s);
            g.info[s as usize]
        };
        match sig::disposition(s, &a) {
            sig::Disposition::Ignore => set &= !sig::bit(s),
            // 1 号进程屏蔽着时挂起、后来解除屏蔽的信号，处理方式还是默认的：和 Linux 的 init 一样不起作用
            sig::Disposition::Terminate
                if g.pid == 1
                    && a.handler == sig::SIG_DFL
                    && s != sig::SIGKILL
                    && s != sig::SIGPIPE =>
            {
                set &= !sig::bit(s)
            }
            d => {
                picked = Some((s, a, info, d));
                break;
            }
        }
    }
    let restart = t.restart.take();
    let Some((s, a, info, d)) = picked else {
        if let Some(n) = restart {
            // 打断它的信号被忽略了：重新执行
            t.th.ctx.rip -= 2;
            t.th.ctx.rax = n;
        }
        return;
    };
    if d == sig::Disposition::Terminate {
        let why = format!("process {} killed by signal {s}", g.pid);
        group_exit(lp.sh, g.pid, sig::signal_status(s), Some(why));
        return;
    }
    if d == sig::Disposition::Stop {
        // 作业控制：整个进程停下（每个线程回用户态之前停住），告诉父进程；
        // 被打断的系统调用在 SIGCONT 以后重新执行
        if let Some(n) = restart {
            t.th.ctx.rip -= 2;
            t.th.ctx.rax = n;
        }
        if !g.stopped {
            g.stopped = true;
            g.stop_report = Some(s);
            g.cont_report = false;
            let pid = g.pid;
            notify_parent(lp.sh, pid, sig::CLD_STOPPED, s as i32);
        }
        return;
    }
    if let Some(n) = restart {
        if a.flags & sig::SA_RESTART != 0 {
            t.th.ctx.rip -= 2;
            t.th.ctx.rax = n;
        }
    }
    // 处理函数：建帧
    let c = &t.th.ctx;
    let regs = sig::Regs {
        r8: c.r8,
        r9: c.r9,
        r10: c.r10,
        r11: c.r11,
        r12: c.r12,
        r13: c.r13,
        r14: c.r14,
        r15: c.r15,
        rdi: c.rdi,
        rsi: c.rsi,
        rbp: c.rbp,
        rbx: c.rbx,
        rdx: c.rdx,
        rax: c.rax,
        rcx: c.rcx,
        rsp: c.rsp,
        rip: c.rip,
        rflags: c.rflags,
    };
    let (ss, size, fl) = t.altstack;
    let on_alt = fl & sig::SS_DISABLE == 0 && c.rsp > ss && c.rsp <= ss + size;
    let sp = if a.flags & sig::SA_ONSTACK != 0 && fl & sig::SS_DISABLE == 0 && !on_alt {
        ss + size
    } else {
        c.rsp - 128
    };
    let oldmask = t.saved_mask.take().unwrap_or(t.sigmask);
    let alt = (ss, size, if on_alt { sig::SS_ONSTACK } else { fl });
    let b = sig::build(
        sp,
        &regs,
        &t.th.fx.0,
        if a.flags & sig::SA_RESTORER != 0 {
            a.restorer
        } else {
            0
        },
        oldmask,
        &info,
        alt,
        c.error,
        0,
        c.cr2,
    );
    if lp.wr(b.frame, &b.bytes).is_err() {
        // 栈放不下信号帧：和 Linux 一样按 SIGSEGV 结束
        let why = format!(
            "process {} killed: no room on the stack for the frame of signal {s}",
            g.pid
        );
        group_exit(lp.sh, g.pid, sig::signal_status(sig::SIGSEGV), Some(why));
        return;
    }
    let c = &mut t.th.ctx;
    c.rsp = b.frame;
    c.rip = a.handler;
    c.rdi = s as u64;
    c.rsi = b.info;
    c.rdx = b.uc;
    c.rax = 0;
    // 清 TF、DF
    c.rflags &= !((1 << 8) | (1 << 10));
    let mut m = oldmask | a.mask;
    if a.flags & sig::SA_NODEFER == 0 {
        m |= sig::bit(s);
    }
    t.sigmask = m & !sig::UNBLOCKABLE;
    if a.flags & sig::SA_RESETHAND != 0 {
        g.acts[s as usize] = Action::default();
    }
}

/// rt_sigreturn：从处理函数返回时 rsp 指着 ucontext（pretcode 已经被 `ret` 弹掉）
fn sigreturn(lp: LProc) -> Result<(), i32> {
    let uc = lp.t().th.ctx.rsp;
    let b = lp.rd(uc, sig::UC_LEN)?;
    let (r, mask, fp) = sig::parse_uc(&b).ok_or(EFAULT)?;
    if fp != 0 {
        let fx = lp.rd(fp, 512)?;
        let t = lp.t();
        // MXCSR 的保留位不能置（fxrstor 会在内核里 #GP）：按 CPU 报的 MXCSR_MASK 清掉
        let mut mmask = u32::from_le_bytes(t.th.fx.0[28..32].try_into().unwrap());
        if mmask == 0 {
            mmask = 0xFFBF;
        }
        let mut nf = [0u8; 512];
        nf.copy_from_slice(&fx);
        let mx = u32::from_le_bytes(nf[24..28].try_into().unwrap()) & mmask;
        nf[24..28].copy_from_slice(&mx.to_le_bytes());
        nf[28..32].copy_from_slice(&mmask.to_le_bytes());
        t.th.fx.0 = nf;
    }
    let t = lp.t();
    let c = &mut t.th.ctx;
    c.r8 = r.r8;
    c.r9 = r.r9;
    c.r10 = r.r10;
    c.r11 = r.r11;
    c.r12 = r.r12;
    c.r13 = r.r13;
    c.r14 = r.r14;
    c.r15 = r.r15;
    c.rdi = r.rdi;
    c.rsi = r.rsi;
    c.rbp = r.rbp;
    c.rbx = r.rbx;
    c.rdx = r.rdx;
    c.rax = r.rax;
    c.rcx = r.rcx;
    c.rsp = r.rsp;
    c.rip = r.rip;
    c.rflags = r.rflags;
    t.sigmask = mask & !sig::UNBLOCKABLE;
    Ok(())
}

/// kill：pid > 0 一个进程，0 自己的进程组，-1 除了 1 号进程和自己的所有进程，< -1 进程组 -pid
fn kill(lp: LProc, pid: i64, s: u32) -> Result<i64, i32> {
    if s > sig::NSIG {
        return Err(EINVAL);
    }
    let sh = lp.sh;
    let info = Info {
        signo: s,
        code: sig::SI_USER,
        pid: lp.pid(),
        uid: pod(sh).fs.uid,
        ..Info::default()
    };
    let targets: Vec<u32> = {
        let p = pod(sh);
        match pid {
            p0 if p0 > 0 => {
                if !p.groups.contains_key(&(p0 as u32)) {
                    return Err(ESRCH);
                }
                vec![p0 as u32]
            }
            0 => {
                let pg = lp.g().pgid;
                p.groups
                    .values()
                    .filter(|g| g.pgid == pg)
                    .map(|g| g.pid)
                    .collect()
            }
            -1 => p
                .groups
                .keys()
                .copied()
                .filter(|&x| x != 1 && x != lp.pid())
                .collect(),
            n => {
                let pg = (-n) as u32;
                p.groups
                    .values()
                    .filter(|g| g.pgid == pg)
                    .map(|g| g.pid)
                    .collect()
            }
        }
    };
    if targets.is_empty() {
        return Err(ESRCH);
    }
    for t in targets {
        // 发给自己的、发给当前线程更直接（马上就在回用户态前投递）
        if t == lp.pid() && s != 0 && pod(sh).groups[&t].threads.len() == 1 {
            send_thread(sh, lp.tid(), s, info);
        } else {
            send_group(sh, t, s, info);
        }
    }
    Ok(0)
}

// ------------------------------------------------------------------ clone、execve

const CLONE_VM: u64 = 0x100;
const CLONE_FILES: u64 = 0x400;
const CLONE_SIGHAND: u64 = 0x800;
const CLONE_VFORK: u64 = 0x4000;
const CLONE_PARENT: u64 = 0x8000;
const CLONE_THREAD: u64 = 0x10000;
const CLONE_SETTLS: u64 = 0x80000;
const CLONE_PARENT_SETTID: u64 = 0x100000;
const CLONE_CHILD_CLEARTID: u64 = 0x200000;
const CLONE_CHILD_SETTID: u64 = 0x1000000;

/// fork / vfork / clone：新线程（CLONE_THREAD）或者新进程，返回新的 tid / pid
fn clone(lp: LProc, flags: u64, newsp: u64, ptid: u64, ctid: u64, tls: u64) -> Result<i64, i32> {
    let sh = lp.sh;
    let p = pod(sh);
    if p.tasks.len() >= MAX_TASKS {
        return Err(EAGAIN);
    }
    if flags & CLONE_THREAD != 0 && (flags & CLONE_VM == 0 || flags & CLONE_SIGHAND == 0) {
        return Err(EINVAL);
    }
    let tid = p.next_vpid;
    let mut th = lp.t().th.copy();
    th.ctx.rax = 0;
    if newsp != 0 {
        th.ctx.rsp = newsp;
    }
    if flags & CLONE_SETTLS != 0 {
        if tls >= USER_TOP {
            return Err(EPERM);
        }
        th.fs_base = tls;
    }
    let mm = if flags & CLONE_VM != 0 {
        lp.m().refs += 1;
        lp.m() as *mut Mm
    } else {
        // 新的地址空间：写时复制（父子共用所有的页，私有页两边都只读，谁先写谁复制一份）
        let pm = lp.m();
        let used = pm.asp.tables;
        // 子进程的页表算在 Pod 头上：在上限边上时先换出冷页腾地方（linuxswap.rs），腾不出来才 ENOMEM
        swp::charge(lp.sh, used).map_err(|_| ENOMEM)?;
        let p = pod(lp.sh);
        let pm = lp.m();
        let (asp, downgraded) = pm.asp.clone_cow().ok_or(ENOMEM)?;
        // 父进程别的线程在别的 CPU 上可能还缓存着可写的映射
        if downgraded && pm.refs > 1 {
            crate::process::shootdown(pm.asp.cr3());
        }
        let m = Box::into_raw(Box::new(Mm {
            asp,
            vmas: pm.vmas.clone(),
            brk_start: pm.brk_start,
            brk: pm.brk,
            refs: 1,
            lk: crate::rwsem::RwSem::new(),
        }));
        p.mms.push(m);
        m
    };
    p.next_vpid += 1;
    let pid = if flags & CLONE_THREAD != 0 {
        lp.g().threads.push(tid);
        lp.pid()
    } else {
        let g = lp.g();
        let files = if flags & CLONE_FILES != 0 {
            // 不带 CLONE_THREAD 的 CLONE_FILES 共用描述符表：这里是复制（打开的文件仍然共享）
            g.files.clone()
        } else {
            g.files.clone()
        };
        let mut ng = new_group(
            tid,
            if flags & CLONE_PARENT != 0 {
                g.ppid
            } else {
                g.pid
            },
            g.pgid,
            g.sid,
            files,
            g.exe.clone(),
            g.argv.clone(),
            g.acts,
        );
        ng.threads.push(tid);
        ng.oom_adj = g.oom_adj;
        p.groups.insert(tid, ng);
        tid
    };
    let mut t = new_task(tid, pid, th, mm, lp.t().sigmask);
    t.altstack = if flags & CLONE_VM != 0 && flags & CLONE_VFORK == 0 {
        (0, 0, sig::SS_DISABLE)
    } else {
        lp.t().altstack
    };
    if flags & CLONE_CHILD_CLEARTID != 0 {
        t.clear_tid = ctid;
    }
    if flags & CLONE_CHILD_SETTID != 0 {
        let m = unsafe { &mut *mm };
        let child = LProc {
            sh,
            t: &mut *t,
            g: lp.g(),
            m,
        };
        let _ = child.wr(ctid, &tid.to_le_bytes());
    }
    if flags & CLONE_PARENT_SETTID != 0 {
        let _ = lp.wr(ptid, &tid.to_le_bytes());
    }
    p.tasks.insert(tid, t);
    spawn_task(sh, tid);
    if flags & CLONE_VFORK != 0 {
        // 父进程睡到子进程 execve 或者结束（共用地址空间时子进程在用父进程的内存）
        let _ = block(lp, None, false, |p| match p.groups.get(&tid) {
            Some(g) if !g.vfork_done => None,
            _ => Some(()),
        });
    }
    Ok(tid as i64)
}

/// execve：别的线程先结束，换上新程序的地址空间和寄存器，关掉 CLOEXEC 的描述符，处理函数复位
fn execve(lp: LProc, path: &str, argv: Vec<String>, envp: Vec<String>) -> Result<(), i32> {
    let sh = lp.sh;
    if lp.g().threads.len() > 1 {
        let me = lp.tid();
        let others: Vec<u32> = lp
            .g()
            .threads
            .iter()
            .copied()
            .filter(|&t| t != me)
            .collect();
        let p = pod(sh);
        for t in &others {
            if let Some(t) = p.tasks.get_mut(t) {
                t.kill = true;
            }
        }
        p.kick();
        let g = lp.g;
        block(lp, None, false, |_| {
            (unsafe { &*g }.threads.len() <= 1).then_some(())
        })?;
    }
    let p = pod(sh);
    // 旧的地址空间只有自己用时，新程序装好以后它就放掉：内存上限按“别的”地址空间算
    let mine = lp.m();
    let held = p.mem_pages()
        - if mine.refs == 1 {
            mine.asp.pages + mine.asp.tables
        } else {
            0
        };
    let l = load(sh, &lp.g().files, &path, argv, &envp, held).map_err(|(e, _)| e)?;
    let p = pod(sh);
    let nm = Box::into_raw(l.mm);
    p.mms.push(nm);
    let t = lp.t();
    let old = t.mm;
    t.mm = nm;
    let cpu = t.th.cpu_us();
    p.cpu_done += cpu;
    lp.g().cpu_done += cpu;
    t.th = l.th;
    t.clear_tid = 0;
    t.robust = 0;
    t.altstack = (0, 0, sig::SS_DISABLE);
    release_mm(sh, old);
    locks::exec_closing(lp);
    let g = lp.g();
    g.exe = l.exe;
    g.argv = l.argv;
    g.files.exec();
    for a in g.acts.iter_mut() {
        if a.handler != sig::SIG_IGN {
            *a = Action::default();
        }
    }
    g.vfork_done = true;
    p.kick();
    Ok(())
}

/// 现在的时间：(秒, 纳秒)。实时时钟 = 开机时读的 RTC + 单调时钟
fn clock(id: u64, lp: LProc) -> Option<(u64, u64)> {
    // 和 vDSO 的算法一样（vdso.rs），程序混着用系统调用和 vDSO 时时间不会倒退
    let mono_ns = crate::clock::nanos();
    match id {
        // REALTIME、REALTIME_COARSE
        0 | 5 => {
            let ns = crate::clock::unix_nanos();
            Some((ns / 1_000_000_000, ns % 1_000_000_000))
        }
        // MONOTONIC、MONOTONIC_RAW、MONOTONIC_COARSE、BOOTTIME
        1 | 4 | 6 | 7 => Some((mono_ns / 1_000_000_000, mono_ns % 1_000_000_000)),
        // PROCESS_CPUTIME_ID
        2 => {
            let us = group_cpu(lp);
            Some((us / 1_000_000, (us % 1_000_000) * 1000))
        }
        // THREAD_CPUTIME_ID
        3 => {
            let us = lp.t().th.cpu_us();
            Some((us / 1_000_000, (us % 1_000_000) * 1000))
        }
        _ => None,
    }
}

/// 一个进程的所有线程用掉的 CPU（微秒）
fn group_cpu(lp: LProc) -> u64 {
    let p = pod(lp.sh);
    let g = lp.g();
    g.cpu_done
        + g.threads
            .iter()
            .filter_map(|t| p.tasks.get(t))
            .map(|t| t.th.cpu_us())
            .sum::<u64>()
}

fn ts(s: u64, ns: u64) -> [u8; 16] {
    let mut b = [0u8; 16];
    b[..8].copy_from_slice(&s.to_le_bytes());
    b[8..].copy_from_slice(&ns.to_le_bytes());
    b
}

/// timespec → 毫秒
fn ts_ms(lp: LProc, va: u64) -> Result<u64, i32> {
    let b = lp.rd(va, 16)?;
    let s = i64::from_le_bytes(b[..8].try_into().unwrap());
    let ns = i64::from_le_bytes(b[8..].try_into().unwrap());
    if s < 0 || !(0..1_000_000_000).contains(&ns) {
        return Err(EINVAL);
    }
    Ok((s as u64).saturating_mul(1000) + (ns as u64).div_ceil(1_000_000))
}

fn rlimit(res: u64) -> (u64, u64) {
    match res {
        // RLIMIT_STACK
        3 => (STACK_SIZE, u64::MAX),
        // RLIMIT_NOFILE
        7 => (lfs::MAX_FDS as u64, lfs::MAX_FDS as u64),
        // RLIMIT_NPROC
        6 => (MAX_TASKS as u64, MAX_TASKS as u64),
        _ => (u64::MAX, u64::MAX),
    }
}

/// 系统调用不写返回值的情况（execve 成功、rt_sigreturn、exit）
enum Act {
    NoRet,
}

fn syscall(lp: LProc) {
    let c = &lp.t().th.ctx;
    let (n, a, b, d, e, f, g) = (c.rax, c.rdi, c.rsi, c.rdx, c.r10, c.r8, c.r9);
    // inotify：改文件系统的调用之前记下路径，成功以后发事件
    let pend = inofy::before(lp, n, [a, b, d, e, f, g]);
    let res = sys(lp, n, [a, b, d, e, f, g]);
    if let (Some(pd), Ok(r)) = (pend, &res) {
        inofy::after(lp, pd, r);
    }
    let r = match res {
        Ok(Ok(v)) => v,
        Ok(Err(errno)) => -(errno as i64),
        Err(Act::NoRet) => return,
    };
    if pod(lp.sh).strace {
        crate::println!(
            "[strace] {} {n}({a:#x}, {b:#x}, {d:#x}, {e:#x}, {f:#x}, {g:#x}) = {r}",
            lp.tid()
        );
    }
    // 线程在这次系统调用里被换掉（execve）的不写
    if let Some(t) = pod(lp.sh).tasks.get_mut(&lp.tid()) {
        t.th.ctx.rax = r as u64;
    }
}

/// /proc/self/… 换成 /proc/<pid>/…，按需生成会变的文件（maps、status、cmdline、stat）
fn proc_path(lp: LProc, path: &str) -> String {
    if matches!(
        path,
        "/proc/meminfo" | "/proc/vmstat" | "/proc/swaps" | "/proc/locks"
    ) {
        proc_global(lp.sh, path);
        return path.to_string();
    }
    let pid = lp.pid();
    let path = if let Some(r) = path
        .strip_prefix("/proc/self/")
        .or_else(|| path.strip_prefix("/proc/thread-self/"))
    {
        format!("/proc/{pid}/{r}")
    } else if path == "/proc/self" {
        format!("/proc/{pid}")
    } else {
        return path.to_string();
    };
    let p = pod(lp.sh);
    let now = crate::rtc::unix_now();
    let mut maps = String::new();
    for v in lp.m().vmas.iter() {
        let tag = match v.start {
            VDSO_BASE => "                          [vvar]",
            x if x == VDSO_BASE + 4096 => "                          [vdso]",
            x if x == STACK_TOP - STACK_SIZE => "                          [stack]",
            _ => "",
        };
        maps.push_str(&format!(
            "{:08x}-{:08x} {}{}{}{} {:08x} 00:00 0{tag}\n",
            v.start,
            v.end,
            if v.prot & PROT_READ != 0 { 'r' } else { '-' },
            if v.prot & PROT_WRITE != 0 { 'w' } else { '-' },
            if v.prot & PROT_EXEC != 0 { 'x' } else { '-' },
            if v.shared { 's' } else { 'p' },
            v.pgoff * 4096,
        ));
    }
    let g = lp.g();
    let name = g.exe.rsplit('/').next().unwrap_or("").to_string();
    let status = format!(
        "Name:\t{name}\nState:\t{}\nTgid:\t{pid}\nPid:\t{pid}\nPPid:\t{}\nUid:\t{u}\t{u}\t{u}\t{u}\nGid:\t{gg}\t{gg}\t{gg}\t{gg}\nThreads:\t{}\nVmRSS:\t{} kB\nVmSwap:\t{} kB\n",
        if g.stopped { "T (stopped)" } else { "R (running)" },
        g.ppid,
        g.threads.len(),
        lp.m().asp.charged() * 4,
        lp.m().asp.swapped * 4,
        u = p.fs.uid,
        gg = p.fs.gid,
    );
    let mut cmdline = Vec::new();
    for a in &g.argv {
        cmdline.extend_from_slice(a.as_bytes());
        cmdline.push(0);
    }
    let stat = format!(
        "{pid} ({name}) R {} {} {} 0 -1 0 0 0 0 0 {} 0 0 0 20 0 {} 0 0 0 0\n",
        g.ppid,
        g.pgid,
        g.sid,
        group_cpu(lp) / 10_000,
        g.threads.len()
    );
    let base = format!("/proc/{pid}");
    // oom_score_adj 可以写（调高；写的值在 OOM killer 挑进程、下次打开时读回来），oom_score 只读
    swp::sync_adj(lp.sh, pid);
    let p = pod(lp.sh);
    let adj = p.groups.get(&pid).map(|g| g.oom_adj).unwrap_or(0);
    {
        let path = format!("{base}/oom_score_adj");
        let (dir, file) = path.rsplit_once('/').unwrap();
        let d = p.fs.mem.mkdir_p(dir, now);
        let _ = p.fs.mem.unlink_name(d, file);
        let _ = p.fs.mem.create(
            d,
            file,
            ak_linux::memfs::Node::File(format!("{adj}\n").into_bytes()),
            0o644,
            p.fs.uid,
            p.fs.gid,
            now,
        );
    }
    let score = swp::oom_score(lp.sh, pid);
    let p = pod(lp.sh);
    put_file(
        &mut p.fs,
        &format!("{base}/oom_score"),
        format!("{score}\n").as_bytes(),
        now,
    );
    put_file(&mut p.fs, &format!("{base}/maps"), maps.as_bytes(), now);
    put_file(&mut p.fs, &format!("{base}/status"), status.as_bytes(), now);
    put_file(&mut p.fs, &format!("{base}/cmdline"), &cmdline, now);
    put_file(&mut p.fs, &format!("{base}/stat"), stat.as_bytes(), now);
    put_file(
        &mut p.fs,
        &format!("{base}/comm"),
        format!("{name}\n").as_bytes(),
        now,
    );
    path
}

/// 描述符开着 O_NONBLOCK 吗
fn nonblocking(lp: LProc, fd: i32) -> bool {
    lp.g()
        .files
        .get(fd)
        .is_ok_and(|f| f.borrow().flags & lfs::O_NONBLOCK != 0)
}

/// read：空管道（写端还在）没开 O_NONBLOCK 时睡到有数据或者写端都关了
fn read_blocking(lp: LProc, fd: i32, len: usize, at: Option<u64>) -> Result<Vec<u8>, i32> {
    let sh = lp.sh;
    let nb = nonblocking(lp, fd);
    let r = block(lp, None, true, |p| {
        let mut br = Br {
            host: HostRef(sh),
            io: &mut p.io,
        };
        match p.fs.read(&mut br, &lp.g().files, fd, len, at) {
            Err(EAGAIN) if !nb => None,
            r => Some(r),
        }
    });
    match r {
        Ok(r) => r,
        Err(EINTR) => {
            lp.t().restart = Some(nr::READ);
            Err(EINTR)
        }
        Err(e) => Err(e),
    }
}

/// write：满了的管道没开 O_NONBLOCK 时睡到写得进去；读端都关了是 EPIPE，并且给这个线程发 SIGPIPE
fn write_blocking(lp: LProc, fd: i32, data: &[u8], at: Option<u64>) -> Result<usize, i32> {
    let sh = lp.sh;
    let nb = nonblocking(lp, fd);
    let mut done = 0;
    loop {
        let r = block(lp, None, true, |p| {
            let mut br = Br {
                host: HostRef(sh),
                io: &mut p.io,
            };
            match p.fs.write(&mut br, &lp.g().files, fd, &data[done..], at) {
                Err(EAGAIN) if !nb => None,
                r => Some(r),
            }
        });
        match r {
            Ok(Ok(k)) => {
                done += k;
                pod(sh).kick();
                if done >= data.len() || k == 0 || nb || at.is_some() {
                    return Ok(done);
                }
            }
            Ok(Err(EPIPE)) => {
                send_thread(
                    sh,
                    lp.tid(),
                    sig::SIGPIPE,
                    Info {
                        signo: sig::SIGPIPE,
                        code: sig::SI_USER,
                        pid: lp.pid(),
                        ..Info::default()
                    },
                );
                return if done > 0 { Ok(done) } else { Err(EPIPE) };
            }
            Ok(Err(e)) => return if done > 0 { Ok(done) } else { Err(e) },
            Err(EINTR) if done > 0 => return Ok(done),
            Err(EINTR) => {
                lp.t().restart = Some(nr::WRITE);
                return Err(EINTR);
            }
            Err(e) => return Err(e),
        }
    }
}

/// 一个描述符的就绪状态（poll / select / epoll）
fn fd_ready(lp: LProc, fd: i32) -> u16 {
    let files = &lp.g().files;
    if files.get(fd).is_err() {
        return lfs::POLLNVAL;
    }
    if let Some(s) = net::sock_of(files, fd) {
        return net::poll(lp, &s);
    }
    if let Some(x) = lfd::of(files, fd) {
        return lfd::poll(lp, &x);
    }
    if let Some(x) = inofy::of(files, fd) {
        return inofy::poll(&x);
    }
    if let Some(ep) = epoll_of(files, fd) {
        return if epoll_scan(lp, &ep, false).is_empty() {
            0
        } else {
            lfs::POLLIN
        };
    }
    pod(lp.sh).fs.poll(files, fd).unwrap_or(lfs::POLLNVAL)
}

// ------------------------------------------------------------------ futex

const FUTEX_WAIT: u64 = 0;
const FUTEX_WAKE: u64 = 1;
const FUTEX_REQUEUE: u64 = 3;
const FUTEX_CMP_REQUEUE: u64 = 4;
const FUTEX_WAKE_OP: u64 = 5;
const FUTEX_WAIT_BITSET: u64 = 9;
const FUTEX_WAKE_BITSET: u64 = 10;
const FUTEX_CLOCK_REALTIME: u64 = 256;
const FUTEX_PRIVATE_FLAG: u64 = 128;
/// 进程之间共享的 futex 的“地址空间”：文件映射按（对象, 偏移）、匿名的共享映射按物理地址。
/// 这两个值的第 47 位是 1、更高位是 0，不是规范地址，和 `Mm` 的指针（[`futex_key`] 的另一种键）撞不上
const FUTEX_SHARED_OBJ: u64 = 1 << 47;
const FUTEX_SHARED_PHYS: u64 = 3 << 46;

/// futex 的键（和 Linux 的 get_futex_key 一样）：没带 FUTEX_PRIVATE_FLAG、地址在 MAP_SHARED 的映射里时，
/// 映射同一处的几个进程（glibc 的 PTHREAD_PROCESS_SHARED 互斥锁、条件变量、信号量）得到同一个键；
/// 其余按（地址空间, 用户地址）
fn futex_key(lp: LProc, ua: u64, op: u64) -> (u64, u64) {
    let private = (lp.m() as *mut Mm as u64, ua);
    if op & FUTEX_PRIVATE_FLAG != 0 {
        return private;
    }
    let Some(v) = lp.m().vmas.find(ua) else {
        return private;
    };
    if !v.shared {
        return private;
    }
    if v.obj != 0 {
        return (
            FUTEX_SHARED_OBJ | v.obj,
            v.page_of(ua) * 4096 + (ua & 0xfff),
        );
    }
    match lp.m().asp.translate(ua) {
        Some((pa, _)) => (FUTEX_SHARED_PHYS, pa),
        None => private,
    }
}

/// futex(uaddr, op, val, timeout / val2, uaddr2, val3)：键是（地址空间，地址）
fn futex_op(lp: LProc, x: [u64; 6]) -> Result<i64, i32> {
    let [ua, op, val, timeout, ua2, val3] = x;
    let sh = lp.sh;
    let cmd = op & 0x7f;
    if ua % 4 != 0 {
        return Err(EINVAL);
    }
    // 先读一下值：页还没映射时补上（匿名的共享映射按物理页算键）
    lp.u32_at(ua)?;
    let (space, ua_k) = futex_key(lp, ua, op);
    match cmd {
        FUTEX_WAIT | FUTEX_WAIT_BITSET => {
            let bitset = if cmd == FUTEX_WAIT {
                u32::MAX
            } else {
                val3 as u32
            };
            if bitset == 0 {
                return Err(EINVAL);
            }
            // 超时：FUTEX_WAIT 是相对的，WAIT_BITSET 是绝对时刻（MONOTONIC 或 REALTIME）
            let deadline = if timeout == 0 {
                None
            } else {
                let ms = ts_ms(lp, timeout)?;
                if cmd == FUTEX_WAIT {
                    Some(crate::clock::millis() + ms)
                } else {
                    let clk = if op & FUTEX_CLOCK_REALTIME != 0 { 0 } else { 1 };
                    let (s, ns) = clock(clk, lp).unwrap_or((0, 0));
                    let now = s * 1000 + ns / 1_000_000;
                    Some(crate::clock::millis() + ms.saturating_sub(now))
                }
            };
            if lp.u32_at(ua)? != val as u32 {
                return Err(EAGAIN);
            }
            let tid = lp.tid();
            pod(sh).futex.wait(space, ua_k, tid, bitset);
            let r = block(lp, deadline, true, |p| p.futex.woken(tid).then_some(()));
            pod(sh).futex.leave(tid);
            r.map(|_| 0)
        }
        FUTEX_WAKE | FUTEX_WAKE_BITSET => {
            let bitset = if cmd == FUTEX_WAKE {
                u32::MAX
            } else {
                val3 as u32
            };
            let k = pod(sh).futex.wake(space, ua_k, val as u32, bitset);
            pod(sh).kick();
            Ok(k as i64)
        }
        FUTEX_REQUEUE | FUTEX_CMP_REQUEUE => {
            if cmd == FUTEX_CMP_REQUEUE && lp.u32_at(ua)? != val3 as u32 {
                return Err(EAGAIN);
            }
            // 挪到的地址按它自己的键（同一个空间的才能挪：和 Linux 一样，私有和共享的不混）
            let (space2, ua2_k) = futex_key(lp, ua2, op);
            if space2 != space {
                return Err(EINVAL);
            }
            let k = pod(sh)
                .futex
                .requeue(space, ua_k, val as u32, ua2_k, timeout as u32);
            pod(sh).kick();
            Ok(k as i64)
        }
        FUTEX_WAKE_OP => {
            let old = lp.u32_at(ua2)?;
            let (new, ok) = futex::wake_op(val3 as u32, old);
            lp.wr(ua2, &new.to_le_bytes())?;
            let (space2, ua2_k) = futex_key(lp, ua2, op);
            let p = pod(sh);
            let mut k = p.futex.wake(space, ua_k, val as u32, u32::MAX);
            if ok {
                k += p.futex.wake(space2, ua2_k, timeout as u32, u32::MAX);
            }
            p.kick();
            Ok(k as i64)
        }
        _ => Err(ENOSYS),
    }
}

// ------------------------------------------------------------------ epoll

/// epoll 实例：关心的描述符、事件和用户数据（按描述符号记，水平触发；EPOLLET 时 EPOLLOUT 只在变成可写时报，
/// EPOLLONESHOT 报一次以后停掉）
struct Epoll {
    list: core::cell::RefCell<Vec<(i32, u32, u64, u16)>>,
}

impl lfs::ExtFile for Epoll {
    fn mode(&self) -> u32 {
        0
    }
    fn as_any(&self) -> &dyn core::any::Any {
        self
    }
}

const EPOLLIN: u32 = 0x1;
const EPOLLOUT: u32 = 0x4;
const EPOLLERR: u32 = 0x8;
const EPOLLHUP: u32 = 0x10;
const EPOLLRDHUP: u32 = 0x2000;
const EPOLLONESHOT: u32 = 1 << 30;
const EPOLLET: u32 = 1 << 31;

fn epoll_of(files: &Files, fd: i32) -> Option<alloc::sync::Arc<dyn lfs::ExtFile>> {
    let f = files.get(fd).ok()?;
    let b = f.borrow();
    match &b.obj {
        lfs::Obj::Ext(x) if x.as_any().is::<Epoll>() => Some(x.clone()),
        _ => None,
    }
}

fn epoll_create(lp: LProc, flags: u32) -> Result<i64, i32> {
    let ep: alloc::sync::Arc<dyn lfs::ExtFile> = alloc::sync::Arc::new(Epoll {
        list: core::cell::RefCell::new(Vec::new()),
    });
    let p = pod(lp.sh);
    let cloexec = flags & lfs::O_CLOEXEC != 0;
    p.fs.install_ext(&mut lp.g().files, ep, lfs::O_RDWR, cloexec)
        .map(|fd| fd as i64)
}

fn epoll_ctl(lp: LProc, epfd: i32, op: u32, fd: i32, ev: u64) -> Result<i64, i32> {
    let ep = epoll_of(&lp.g().files, epfd).ok_or(EINVAL)?;
    lp.g().files.get(fd)?;
    if fd == epfd {
        return Err(EINVAL);
    }
    let (events, data) = if op != 2 {
        let b = lp.rd(ev, 12)?;
        (
            u32::from_le_bytes(b[..4].try_into().unwrap()),
            u64::from_le_bytes(b[4..12].try_into().unwrap()),
        )
    } else {
        (0, 0)
    };
    let e = ep.as_any().downcast_ref::<Epoll>().unwrap();
    let mut l = e.list.borrow_mut();
    let i = l.iter().position(|x| x.0 == fd);
    match (op, i) {
        // EPOLL_CTL_ADD
        (1, None) => l.push((fd, events, data, 0)),
        (1, Some(_)) => return Err(EEXIST),
        // EPOLL_CTL_DEL
        (2, Some(i)) => {
            l.remove(i);
        }
        // EPOLL_CTL_MOD
        (3, Some(i)) => l[i] = (fd, events, data, 0),
        (2 | 3, None) => return Err(ENOENT),
        _ => return Err(EINVAL),
    }
    Ok(0)
}

/// 现在就绪的项：(事件, 数据)。`consume` 时记下这次报过的状态（EPOLLET / EPOLLONESHOT 用）
fn epoll_scan(
    lp: LProc,
    ep: &alloc::sync::Arc<dyn lfs::ExtFile>,
    consume: bool,
) -> Vec<(u32, u64)> {
    let e = ep.as_any().downcast_ref::<Epoll>().unwrap();
    let mut out = Vec::new();
    let mut l = e.list.borrow_mut();
    for item in l.iter_mut() {
        let (fd, events, data, last) = *item;
        if events & !(EPOLLET | EPOLLONESHOT) == 0 {
            continue;
        }
        let r = fd_ready(lp, fd);
        let mut rev = 0u32;
        if r & lfs::POLLIN != 0 {
            rev |= EPOLLIN;
        }
        if r & lfs::POLLOUT != 0 {
            rev |= EPOLLOUT;
        }
        if r & lfs::POLLERR != 0 {
            rev |= EPOLLERR;
        }
        if r & lfs::POLLHUP != 0 {
            rev |= EPOLLHUP | (events & EPOLLRDHUP);
        }
        // POLLRDHUP（对端关了写方向，AF_UNIX 报）
        if r & 0x2000 != 0 {
            rev |= events & EPOLLRDHUP;
        }
        if r & lfs::POLLNVAL != 0 {
            continue;
        }
        let mut rev = rev & (events | EPOLLERR | EPOLLHUP);
        if events & EPOLLET != 0 && last & lfs::POLLOUT != 0 {
            // 边沿触发：一直可写的不再重复报
            rev &= !EPOLLOUT;
        }
        if rev == 0 {
            if consume && r & lfs::POLLOUT == 0 {
                item.3 = 0;
            }
            continue;
        }
        out.push((rev, data));
        if consume {
            item.3 = r;
            if events & EPOLLONESHOT != 0 {
                item.1 = 0;
            }
        }
    }
    out
}

fn epoll_wait(lp: LProc, epfd: i32, evs: u64, max: i32, timeout: i32) -> Result<i64, i32> {
    if max <= 0 {
        return Err(EINVAL);
    }
    let ep = epoll_of(&lp.g().files, epfd).ok_or(EINVAL)?;
    let deadline = (timeout >= 0).then(|| crate::clock::millis() + timeout as u64);
    let r = match block(lp, deadline, true, |_| {
        let got = epoll_scan(lp, &ep, true);
        (!got.is_empty() || timeout == 0).then_some(got)
    }) {
        Err(ETIMEDOUT) => Vec::new(),
        r => r?,
    };
    let n = r.len().min(max as usize);
    let mut b = Vec::with_capacity(n * 12);
    for (ev, data) in &r[..n] {
        b.extend_from_slice(&ev.to_le_bytes());
        b.extend_from_slice(&data.to_le_bytes());
    }
    lp.wr(evs, &b)?;
    Ok(n as i64)
}

/// 系统调用：Ok(Ok(返回值))、Ok(Err(errno))，或者 Err(Act::NoRet)：不写返回值
fn sys(lp: LProc, n: u64, x: [u64; 6]) -> Result<Result<i64, i32>, Act> {
    let pod = self::pod(lp.sh);
    let host = HostRef(lp.sh);
    let [a, b, d, e, f, _g] = x;
    let fd = a as i32;
    macro_rules! br {
        () => {
            &mut Br {
                host,
                io: &mut pod.io,
            }
        };
    }
    macro_rules! tryr {
        ($e:expr) => {
            match $e {
                Ok(v) => v,
                Err(err) => return Ok(Err(err)),
            }
        };
    }
    let v: i64 = match n {
        nr::READ | nr::PREAD64 => {
            let at = (n == nr::PREAD64).then_some(e);
            if let Some(s) = net::sock_of(&lp.g().files, fd) {
                let data = tryr!(net::recv(lp, fd, &s, d as usize));
                tryr!(lp.wr(b, &data));
                return Ok(Ok(data.len() as i64));
            }
            if let Some(x) = lfd::of(&lp.g().files, fd) {
                let data = tryr!(lfd::read(lp, fd, &x, d as usize));
                tryr!(lp.wr(b, &data));
                return Ok(Ok(data.len() as i64));
            }
            if let Some(x) = inofy::of(&lp.g().files, fd) {
                let data = match inofy::read(lp, fd, &x, d as usize) {
                    Err(EINTR) => {
                        lp.t().restart = Some(nr::READ);
                        return Ok(Err(EINTR));
                    }
                    r => tryr!(r),
                };
                tryr!(lp.wr(b, &data));
                return Ok(Ok(data.len() as i64));
            }
            if n == nr::READ && fd == 0 {
                host.flush(&pod.io.out);
            }
            mmx::before_io(lp, fd);
            let data = tryr!(read_blocking(lp, fd, d as usize, at));
            tryr!(lp.wr(b, &data));
            data.len() as i64
        }
        nr::WRITE | nr::PWRITE64 => {
            let at = (n == nr::PWRITE64).then_some(e);
            let data = tryr!(lp.rd(b, (d as usize).min(1 << 20)));
            if let Some(s) = net::sock_of(&lp.g().files, fd) {
                return Ok(net::send(lp, fd, &s, &data).map(|k| k as i64));
            }
            if let Some(x) = lfd::of(&lp.g().files, fd) {
                return Ok(lfd::write(lp, fd, &x, &data).map(|k| k as i64));
            }
            let k = mmx::before_io(lp, fd);
            let r = write_blocking(lp, fd, &data, at);
            mmx::after_write(lp.sh, k);
            tryr!(r) as i64
        }
        nr::READV | nr::WRITEV => {
            if d > 1024 {
                return Ok(Err(EINVAL));
            }
            let iov = tryr!(lp.rd(b, d as usize * 16));
            let parts: Vec<(u64, usize)> = (0..d as usize)
                .map(|i| {
                    (
                        u64::from_le_bytes(iov[i * 16..i * 16 + 8].try_into().unwrap()),
                        u64::from_le_bytes(iov[i * 16 + 8..i * 16 + 16].try_into().unwrap())
                            as usize,
                    )
                })
                .collect();
            let sock = net::sock_of(&lp.g().files, fd);
            if n == nr::WRITEV {
                // 拼成一次写（管道和 socket 上不会被别的写插进来）
                let mut all = Vec::new();
                for (base, len) in &parts {
                    if *len > 0 {
                        all.extend(tryr!(lp.rd(*base, (*len).min(1 << 20))));
                    }
                    if all.len() > 4 << 20 {
                        break;
                    }
                }
                if let Some(s) = sock {
                    return Ok(net::send(lp, fd, &s, &all).map(|k| k as i64));
                }
                let k = mmx::before_io(lp, fd);
                let r = write_blocking(lp, fd, &all, None);
                mmx::after_write(lp.sh, k);
                tryr!(r) as i64
            } else {
                if fd == 0 {
                    host.flush(&pod.io.out);
                }
                let want: usize = parts.iter().map(|p| p.1).sum::<usize>().min(16 << 20);
                if sock.is_none() {
                    mmx::before_io(lp, fd);
                }
                let data = match &sock {
                    Some(s) => tryr!(net::recv(lp, fd, s, want)),
                    None => tryr!(read_blocking(lp, fd, want, None)),
                };
                let mut off = 0;
                for (base, len) in parts {
                    if off >= data.len() {
                        break;
                    }
                    let k = len.min(data.len() - off);
                    tryr!(lp.wr(base, &data[off..off + k]));
                    off += k;
                }
                data.len() as i64
            }
        }
        nr::OPEN | nr::CREAT | nr::OPENAT => {
            let (dirfd, p, flags, mode) = match n {
                nr::OPEN => (lfs::AT_FDCWD, a, b as u32, d as u32),
                nr::CREAT => (
                    lfs::AT_FDCWD,
                    a,
                    lfs::O_CREAT | lfs::O_WRONLY | lfs::O_TRUNC,
                    b as u32,
                ),
                _ => (a as i32, b, d as u32, e as u32),
            };
            let path = proc_path(lp, &tryr!(lp.cstr(p)));
            tryr!(pod
                .fs
                .openat(br!(), &mut lp.g().files, dirfd, &path, flags, mode)) as i64
        }
        nr::CLOSE => {
            locks::closing(lp, fd);
            tryr!(lp.g().files.close(fd));
            0
        }
        nr::STAT | nr::LSTAT | nr::FSTAT | nr::NEWFSTATAT => {
            let st = match n {
                nr::FSTAT => tryr!(pod.fs.fstat(br!(), &lp.g().files, fd)),
                nr::NEWFSTATAT => {
                    let path = tryr!(lp.cstr(b));
                    tryr!(pod
                        .fs
                        .statat(br!(), &lp.g().files, a as i32, &path, e as u32))
                }
                _ => {
                    let path = tryr!(lp.cstr(a));
                    let fl = if n == nr::LSTAT {
                        lfs::AT_SYMLINK_NOFOLLOW
                    } else {
                        0
                    };
                    tryr!(pod
                        .fs
                        .statat(br!(), &lp.g().files, lfs::AT_FDCWD, &path, fl))
                }
            };
            let out = if n == nr::NEWFSTATAT { d } else { b };
            tryr!(lp.wr(out, &st.to_stat()));
            0
        }
        nr::STATX => {
            let path = tryr!(lp.cstr(b));
            let st = tryr!(pod
                .fs
                .statat(br!(), &lp.g().files, a as i32, &path, d as u32));
            tryr!(lp.wr(f, &st.to_statx()));
            0
        }
        nr::LSEEK => tryr!(pod.fs.lseek(br!(), &lp.g().files, fd, b as i64, d as u32)) as i64,
        nr::GETDENTS64 => {
            let data =
                tryr!(pod
                    .fs
                    .getdents64(br!(), &lp.g().files, fd, (d as usize).min(1 << 20)));
            tryr!(lp.wr(b, &data));
            data.len() as i64
        }
        nr::IOCTL => {
            tryr!(lp.g().files.get(fd));
            match b {
                // FIONBIO：*arg 非 0 时开 O_NONBLOCK
                0x5421 => {
                    let on = tryr!(lp.u32_at(d)) != 0;
                    if let Ok(f) = lp.g().files.get(fd) {
                        let mut f = f.borrow_mut();
                        if on {
                            f.flags |= lfs::O_NONBLOCK;
                        } else {
                            f.flags &= !lfs::O_NONBLOCK;
                        }
                    }
                    0
                }
                // FIONREAD：socket 和管道里能读的字节数
                0x541B => {
                    let k = match net::sock_of(&lp.g().files, fd) {
                        Some(s) => {
                            node(lp.sh);
                            net::pending(&s)
                        }
                        None => match inofy::of(&lp.g().files, fd) {
                            Some(x) => inofy::pending_bytes(&x),
                            None => tryr!(pod.fs.fstat(br!(), &lp.g().files, fd)).size as usize,
                        },
                    };
                    tryr!(lp.wr(d, &(k as u32).to_le_bytes()));
                    0
                }
                // FIOCLEX / FIONCLEX
                0x5451 | 0x5450 => {
                    if let Some(Some(x)) = lp.g().files.fds.get_mut(fd as usize) {
                        x.cloexec = b == 0x5451;
                    }
                    0
                }
                // TCGETS、TIOCGWINSZ、TIOCGPGRP……：标准输入输出不是终端
                _ => return Ok(Err(ENOTTY)),
            }
        }
        nr::FCNTL => {
            let file = tryr!(lp.g().files.get(fd));
            match b {
                // F_DUPFD / F_DUPFD_CLOEXEC
                0 | 1030 => tryr!(lp.g().files.install(file, b == 1030, d as usize)) as i64,
                // F_GETFD
                1 => lp.g().files.fds[fd as usize]
                    .as_ref()
                    .map(|x| x.cloexec as i64)
                    .unwrap_or(0),
                // F_SETFD
                2 => {
                    if let Some(Some(x)) = lp.g().files.fds.get_mut(fd as usize) {
                        x.cloexec = d & 1 != 0;
                    }
                    0
                }
                // F_GETFL
                3 => file.borrow().flags as i64,
                // F_SETFL：只有 O_APPEND、O_NONBLOCK 能改
                4 => {
                    let mut fl = file.borrow_mut();
                    let keep = fl.flags & !(lfs::O_APPEND | lfs::O_NONBLOCK);
                    fl.flags = keep | (d as u32 & (lfs::O_APPEND | lfs::O_NONBLOCK));
                    0
                }
                // F_GETLK / F_SETLK / F_SETLKW、F_OFD_GETLK / F_OFD_SETLK / F_OFD_SETLKW（linuxlock.rs）
                5..=7 | 36..=38 => tryr!(locks::fcntl(lp, fd, b, d)),
                // F_GETPIPE_SZ
                1032 => 65536,
                _ => return Ok(Err(EINVAL)),
            }
        }
        nr::DUP => {
            let file = tryr!(lp.g().files.get(fd));
            tryr!(lp.g().files.install(file, false, 0)) as i64
        }
        nr::DUP2 | nr::DUP3 => {
            if n == nr::DUP3 && a == b {
                return Ok(Err(EINVAL));
            }
            if n == nr::DUP2 && a == b {
                tryr!(lp.g().files.get(fd));
                return Ok(Ok(b as i64));
            }
            tryr!(lp.g().files.get(fd));
            locks::closing(lp, b as i32);
            tryr!(lp
                .g()
                .files
                .dup2(fd, b as i32, d as u32 & lfs::O_CLOEXEC != 0)) as i64
        }
        nr::PIPE | nr::PIPE2 => {
            let (r, w) = tryr!(pod
                .fs
                .pipe(&mut lp.g().files, if n == nr::PIPE2 { b as u32 } else { 0 }));
            let mut buf = [0u8; 8];
            buf[..4].copy_from_slice(&r.to_le_bytes());
            buf[4..].copy_from_slice(&w.to_le_bytes());
            if let Err(err) = lp.wr(a, &buf) {
                let _ = lp.g().files.close(r);
                let _ = lp.g().files.close(w);
                return Ok(Err(err));
            }
            0
        }
        nr::POLL | nr::PPOLL => {
            if b > 1024 {
                return Ok(Err(EINVAL));
            }
            let deadline = if n == nr::POLL {
                let ms = d as i32;
                (ms >= 0).then(|| crate::clock::millis() + ms as u64)
            } else if d != 0 {
                Some(crate::clock::millis() + tryr!(ts_ms(lp, d)))
            } else {
                None
            };
            let saved = lp.t().sigmask;
            if n == nr::PPOLL && e != 0 {
                lp.t().sigmask = tryr!(lp.u64_at(e)) & !sig::UNBLOCKABLE;
            }
            let mut buf = tryr!(lp.rd(a, b as usize * 8));
            let r = block(lp, None, true, |_| {
                let mut ready = 0;
                for i in 0..b as usize {
                    let pfd = i32::from_le_bytes(buf[i * 8..i * 8 + 4].try_into().unwrap());
                    let ev = u16::from_le_bytes(buf[i * 8 + 4..i * 8 + 6].try_into().unwrap());
                    let rev = if pfd < 0 {
                        0
                    } else {
                        fd_ready(lp, pfd) & (ev | lfs::POLLERR | lfs::POLLHUP | lfs::POLLNVAL)
                    };
                    buf[i * 8 + 6..i * 8 + 8].copy_from_slice(&rev.to_le_bytes());
                    if rev != 0 {
                        ready += 1;
                    }
                }
                let timed_out = deadline.is_some_and(|dl| crate::clock::millis() >= dl);
                (ready > 0 || timed_out).then_some(ready)
            });
            if n == nr::PPOLL && e != 0 {
                if r == Err(EINTR) {
                    lp.t().saved_mask = Some(saved);
                } else {
                    lp.t().sigmask = saved;
                }
            }
            let ready = tryr!(r);
            tryr!(lp.wr(a, &buf));
            ready
        }
        nr::SELECT | nr::PSELECT6 => {
            // select(nfds, readfds, writefds, exceptfds, timeval*)；pselect6 的超时是 timespec，第 6 个参数是 { sigset*, 大小 }
            let nfds = (a as usize).min(1024);
            let words = nfds.div_ceil(64);
            let deadline = if f == 0 {
                None
            } else if n == nr::SELECT {
                let tv = tryr!(lp.rd(f, 16));
                let s = i64::from_le_bytes(tv[..8].try_into().unwrap()).max(0) as u64;
                let us = i64::from_le_bytes(tv[8..].try_into().unwrap()).max(0) as u64;
                Some(crate::clock::millis() + s * 1000 + us.div_ceil(1000))
            } else {
                Some(crate::clock::millis() + tryr!(ts_ms(lp, f)))
            };
            let read_set = |va: u64| -> Result<Vec<u64>, i32> {
                if va == 0 || words == 0 {
                    return Ok(vec![0; words]);
                }
                let bytes = lp.rd(va, words * 8)?;
                Ok(bytes
                    .chunks(8)
                    .map(|c| u64::from_le_bytes(c.try_into().unwrap()))
                    .collect())
            };
            let want = [tryr!(read_set(b)), tryr!(read_set(d)), tryr!(read_set(e))];
            let saved = lp.t().sigmask;
            let sm = x[5];
            if n == nr::PSELECT6 && sm != 0 {
                let m = tryr!(lp.u64_at(sm));
                if m != 0 {
                    lp.t().sigmask = tryr!(lp.u64_at(m)) & !sig::UNBLOCKABLE;
                }
            }
            let r = block(lp, None, true, |_| {
                let mut got = [vec![0u64; words], vec![0u64; words], vec![0u64; words]];
                let mut count = 0;
                for fdn in 0..nfds {
                    let (w, bit) = (fdn / 64, 1u64 << (fdn % 64));
                    if (want[0][w] | want[1][w] | want[2][w]) & bit == 0 {
                        continue;
                    }
                    let rev = fd_ready(lp, fdn as i32);
                    let hits = [
                        rev & (lfs::POLLIN | lfs::POLLHUP | lfs::POLLERR) != 0,
                        rev & (lfs::POLLOUT | lfs::POLLERR) != 0,
                        false,
                    ];
                    for k in 0..3 {
                        if want[k][w] & bit != 0 && hits[k] {
                            got[k][w] |= bit;
                            count += 1;
                        }
                    }
                }
                let timed_out = deadline.is_some_and(|dl| crate::clock::millis() >= dl);
                (count > 0 || timed_out).then_some((count, got))
            });
            if n == nr::PSELECT6 && sm != 0 {
                if r == Err(EINTR) {
                    lp.t().saved_mask = Some(saved);
                } else {
                    lp.t().sigmask = saved;
                }
            }
            let (count, got) = tryr!(r);
            for (k, va) in [b, d, e].iter().enumerate() {
                if *va != 0 && words > 0 {
                    let bytes: Vec<u8> = got[k].iter().flat_map(|w| w.to_le_bytes()).collect();
                    tryr!(lp.wr(*va, &bytes));
                }
            }
            count
        }
        nr::MMAP => tryr!(mmap(lp, x)),
        nr::MUNMAP => {
            if a % 4096 != 0 || b == 0 {
                return Ok(Err(EINVAL));
            }
            let end = a.saturating_add(b.div_ceil(4096) * 4096).min(USER_TOP);
            for (s, e) in lp.m().vmas.remove(a, end) {
                lp.unmap_range(s, e);
            }
            mmx::sync_all(lp.sh, true);
            0
        }
        nr::GETCPU => {
            let cpu = crate::sched::this_cpu() as u32;
            if a != 0 {
                tryr!(lp.wr(a, &cpu.to_le_bytes()));
            }
            if b != 0 {
                tryr!(lp.wr(b, &0u32.to_le_bytes()));
            }
            0
        }
        nr::MSYNC => {
            if a % 4096 != 0 {
                return Ok(Err(EINVAL));
            }
            mmx::sync_all(lp.sh, false);
            // MS_SYNC：写回到文件以后再等节点磁盘的回写缓存落盘
            if d & 4 != 0 {
                let _ = crate::vfs::sync_all();
            }
            0
        }
        nr::MPROTECT => {
            if a % 4096 != 0 {
                return Ok(Err(EINVAL));
            }
            // mprotect(addr, len, prot)
            let prot = d as u32 & 7;
            if prot & PROT_WRITE != 0 && prot & PROT_EXEC != 0 {
                return Ok(Err(EACCES));
            }
            let end = a.saturating_add(b.div_ceil(4096) * 4096);
            if !lp.m().vmas.protect(a, end, prot) {
                return Ok(Err(ENOMEM));
            }
            let m = lp.m();
            let mut va = a;
            let mut changed = false;
            while va < end {
                // PROT_NONE：页留着（内容不丢），只是用户态不能访问（去掉 U 位）
                changed |= m.asp.set_prot(va, prot_flags(prot), prot != 0);
                va += 4096;
            }
            if changed && m.refs > 1 {
                crate::process::shootdown(m.asp.cr3());
            }
            0
        }
        nr::BRK => {
            let m = lp.m();
            let want = a;
            if want <= m.brk_start {
                return Ok(Ok(m.brk as i64));
            }
            let new_top = want.div_ceil(4096) * 4096;
            let old_top = m.brk.div_ceil(4096) * 4096;
            if new_top > old_top {
                if new_top >= MMAP_BOTTOM
                    || m.vmas
                        .iter()
                        .any(|v| v.start < new_top && old_top < v.end && v.start >= old_top)
                {
                    return Ok(Ok(m.brk as i64));
                }
                if !swp::may_commit(lp.sh, (new_top - old_top) / 4096) {
                    return Ok(Ok(m.brk as i64));
                }
                let start = m.brk_start.div_ceil(4096) * 4096;
                m.vmas.insert(start, new_top, PROT_READ | PROT_WRITE);
            } else if new_top < old_top {
                for (s, e) in m.vmas.remove(new_top, old_top) {
                    lp.unmap_range(s, e);
                }
            }
            m.brk = want;
            want as i64
        }
        nr::MADVISE => 0,
        // posix_fadvise（coreutils 的 cut、wc 会调）：只是提示
        nr::FADVISE64 => {
            tryr!(lp.g().files.get(a as i32));
            0
        }
        nr::MREMAP => return Ok(Err(ENOMEM)),
        nr::RT_SIGACTION => {
            let s = a as usize;
            if s == 0 || s > 64 {
                return Ok(Err(EINVAL));
            }
            if d != 0 {
                tryr!(lp.wr(d, &lp.g().acts[s].to_bytes()));
            }
            if b != 0 {
                if s == sig::SIGKILL as usize || s == sig::SIGSTOP as usize {
                    return Ok(Err(EINVAL));
                }
                let mut act = Action::from_bytes(&tryr!(lp.rd(b, 32)));
                act.mask &= !sig::UNBLOCKABLE;
                lp.g().acts[s] = act;
                // 改成忽略：已经挂起的这个信号丢掉
                if sig::disposition(s as u32, &act) == sig::Disposition::Ignore {
                    lp.g().pending &= !sig::bit(s as u32);
                    let tids = lp.g().threads.clone();
                    for t in tids {
                        if let Some(t) = pod.tasks.get_mut(&t) {
                            t.pending &= !sig::bit(s as u32);
                        }
                    }
                }
            }
            0
        }
        nr::RT_SIGPROCMASK => {
            let t = lp.t();
            if d != 0 {
                tryr!(lp.wr(d, &t.sigmask.to_le_bytes()));
            }
            if b != 0 {
                let set = tryr!(lp.u64_at(b));
                let t = lp.t();
                t.sigmask = match a {
                    0 => t.sigmask | set,
                    1 => t.sigmask & !set,
                    2 => set,
                    _ => return Ok(Err(EINVAL)),
                } & !sig::UNBLOCKABLE;
            }
            0
        }
        nr::SIGALTSTACK => {
            let (ss, size, fl) = lp.t().altstack;
            let rsp = lp.t().th.ctx.rsp;
            let on = fl & sig::SS_DISABLE == 0 && rsp > ss && rsp <= ss + size;
            if b != 0 {
                // stack_t：ss_sp、ss_flags、ss_size
                let mut old = [0u8; 24];
                old[..8].copy_from_slice(&ss.to_le_bytes());
                let f = if on { sig::SS_ONSTACK } else { fl };
                old[8..12].copy_from_slice(&f.to_le_bytes());
                old[16..24].copy_from_slice(&size.to_le_bytes());
                tryr!(lp.wr(b, &old));
            }
            if a != 0 {
                if on {
                    return Ok(Err(EPERM));
                }
                let n = tryr!(lp.rd(a, 24));
                let sp = u64::from_le_bytes(n[..8].try_into().unwrap());
                let fl = u32::from_le_bytes(n[8..12].try_into().unwrap());
                let size = u64::from_le_bytes(n[16..24].try_into().unwrap());
                if fl & sig::SS_DISABLE != 0 {
                    lp.t().altstack = (0, 0, sig::SS_DISABLE);
                } else if fl != 0 {
                    return Ok(Err(EINVAL));
                } else if size < 2048 {
                    return Ok(Err(ENOMEM));
                } else {
                    lp.t().altstack = (sp, size, 0);
                }
            }
            0
        }
        nr::RT_SIGRETURN => {
            if sigreturn(lp).is_err() {
                let why = format!(
                    "process {} killed: bad signal frame in rt_sigreturn",
                    lp.pid()
                );
                group_exit(lp.sh, lp.pid(), sig::signal_status(sig::SIGSEGV), Some(why));
            }
            return Err(Act::NoRet);
        }
        nr::SCHED_YIELD => {
            punlock(lp.sh);
            crate::sched::yield_now();
            plock(lp.sh);
            0
        }
        nr::NANOSLEEP | nr::CLOCK_NANOSLEEP => {
            let (req, rem, abs) = if n == nr::NANOSLEEP {
                (a, b, false)
            } else {
                (d, e, b & 1 != 0)
            };
            let mut ms = tryr!(ts_ms(lp, req));
            if abs {
                let (s, ns) =
                    clock(if n == nr::CLOCK_NANOSLEEP { a } else { 1 }, lp).unwrap_or((0, 0));
                ms = ms.saturating_sub(s * 1000 + ns / 1_000_000);
            }
            host.flush(&pod.io.out);
            let until = crate::clock::millis() + ms.min(86_400_000_000);
            match block(lp, Some(until), true, |_| None::<()>) {
                Err(ETIMEDOUT) | Ok(()) => {
                    if rem != 0 && !abs {
                        let _ = lp.wr(rem, &[0u8; 16]);
                    }
                    0
                }
                Err(err) => {
                    if rem != 0 && !abs {
                        let left = until.saturating_sub(crate::clock::millis());
                        let _ = lp.wr(rem, &ts(left / 1000, (left % 1000) * 1_000_000));
                    }
                    return Ok(Err(err));
                }
            }
        }
        nr::GETPID => lp.pid() as i64,
        nr::GETTID => lp.tid() as i64,
        nr::GETPPID => lp.g().ppid as i64,
        nr::GETUID | nr::GETEUID => pod.fs.uid as i64,
        nr::GETGID | nr::GETEGID => pod.fs.gid as i64,
        nr::SETUID | nr::SETGID => {
            if pod.fs.uid != 0 && a as u32 != pod.fs.uid {
                return Ok(Err(EPERM));
            }
            if n == nr::SETUID {
                pod.fs.uid = a as u32;
                pod.io.cred.uid = a as u32;
            } else {
                pod.fs.gid = a as u32;
                pod.io.cred.gid = a as u32;
            }
            0
        }
        nr::GETGROUPS => 0,
        nr::SETPGID => {
            let target = if a == 0 { lp.pid() } else { a as u32 };
            let pg = if b == 0 { target } else { b as u32 };
            match pod.groups.get_mut(&target) {
                Some(g) => {
                    g.pgid = pg;
                    0
                }
                None => return Ok(Err(ESRCH)),
            }
        }
        nr::GETPGRP => lp.g().pgid as i64,
        nr::GETPGID | nr::GETSID => {
            let target = if a == 0 { lp.pid() } else { a as u32 };
            match pod.groups.get(&target) {
                Some(g) if n == nr::GETPGID => g.pgid as i64,
                Some(g) => g.sid as i64,
                None => return Ok(Err(ESRCH)),
            }
        }
        nr::SETSID => {
            let g = lp.g();
            g.sid = g.pid;
            g.pgid = g.pid;
            g.pid as i64
        }
        nr::UMASK => {
            let old = lp.g().files.umask;
            lp.g().files.umask = a as u32 & 0o777;
            old as i64
        }
        nr::UNAME => {
            let mut u = [0u8; 65 * 6];
            let host_name = pod
                .spec
                .env
                .get("HOSTNAME")
                .or_else(|| pod.spec.env.get("POD_NAME"))
                .cloned()
                .unwrap_or_else(|| "agent-kernel".into());
            for (i, s) in [
                "Linux",
                host_name.as_str(),
                "6.1.0-agent-kernel",
                "#1 SMP agent-kernel",
                "x86_64",
                "(none)",
            ]
            .iter()
            .enumerate()
            {
                let k = s.len().min(64);
                u[i * 65..i * 65 + k].copy_from_slice(&s.as_bytes()[..k]);
            }
            tryr!(lp.wr(a, &u));
            0
        }
        nr::ARCH_PRCTL => match a {
            // ARCH_SET_FS
            0x1002 => {
                if b >= USER_TOP {
                    return Ok(Err(EPERM));
                }
                lp.t().th.fs_base = b;
                0
            }
            // ARCH_GET_FS
            0x1003 => {
                tryr!(lp.wr(b, &lp.t().th.fs_base.to_le_bytes()));
                0
            }
            // ARCH_SET_GS
            0x1001 => {
                if b >= USER_TOP {
                    return Ok(Err(EPERM));
                }
                lp.t().th.gs_base = b;
                0
            }
            // ARCH_GET_GS
            0x1004 => {
                tryr!(lp.wr(b, &lp.t().th.gs_base.to_le_bytes()));
                0
            }
            _ => return Ok(Err(EINVAL)),
        },
        nr::SET_TID_ADDRESS => {
            lp.t().clear_tid = a;
            lp.tid() as i64
        }
        nr::SET_ROBUST_LIST => {
            lp.t().robust = a;
            0
        }
        nr::GET_ROBUST_LIST => {
            let t = pod.tasks.get(&(if a == 0 { lp.tid() } else { a as u32 }));
            let Some(t) = t else {
                return Ok(Err(ESRCH));
            };
            let h = t.robust;
            tryr!(lp.wr(b, &h.to_le_bytes()));
            tryr!(lp.wr(d, &24u64.to_le_bytes()));
            0
        }
        nr::RSEQ => return Ok(Err(ENOSYS)),
        nr::FUTEX => tryr!(futex_op(lp, x)),
        nr::SCHED_GETAFFINITY => {
            if b < 8 {
                return Ok(Err(EINVAL));
            }
            // 所有在线的 CPU（线程真的会跑在它们上面）
            let n = crate::sched::ncpus().clamp(1, 64);
            let mask = if n == 64 { u64::MAX } else { (1u64 << n) - 1 };
            tryr!(lp.wr(d, &mask.to_le_bytes()));
            8
        }
        nr::CLOCK_GETTIME | nr::CLOCK_GETRES => {
            let Some((s, ns)) = clock(a, lp) else {
                return Ok(Err(EINVAL));
            };
            if b != 0 {
                if n == nr::CLOCK_GETRES {
                    tryr!(lp.wr(b, &ts(0, 1_000_000)));
                } else {
                    tryr!(lp.wr(b, &ts(s, ns)));
                }
            }
            0
        }
        nr::GETTIMEOFDAY => {
            let (s, ns) = clock(0, lp).unwrap_or((0, 0));
            if a != 0 {
                tryr!(lp.wr(a, &ts(s, ns / 1000)));
            }
            0
        }
        nr::TIME => {
            let s = crate::rtc::unix_now();
            if a != 0 {
                tryr!(lp.wr(a, &s.to_le_bytes()));
            }
            s as i64
        }
        nr::GETRANDOM => {
            let mut buf = vec![0u8; b.min(1 << 20) as usize];
            crate::rng::fill(&mut buf);
            tryr!(lp.wr(a, &buf));
            buf.len() as i64
        }
        nr::PRLIMIT64 | nr::GETRLIMIT => {
            let (res, old) = if n == nr::GETRLIMIT { (a, b) } else { (b, e) };
            if old != 0 {
                let (cur, max) = rlimit(res);
                let mut buf = [0u8; 16];
                buf[..8].copy_from_slice(&cur.to_le_bytes());
                buf[8..].copy_from_slice(&max.to_le_bytes());
                tryr!(lp.wr(old, &buf));
            }
            0
        }
        nr::SETRLIMIT => 0,
        nr::GETRUSAGE => {
            let mut buf = [0u8; 144];
            let us = group_cpu(lp);
            buf[..16].copy_from_slice(&ts(us / 1_000_000, us % 1_000_000));
            tryr!(lp.wr(b, &buf));
            0
        }
        nr::TIMES => {
            if a != 0 {
                let ticks = group_cpu(lp) / 10_000;
                let mut buf = [0u8; 32];
                buf[..8].copy_from_slice(&ticks.to_le_bytes());
                tryr!(lp.wr(a, &buf));
            }
            (crate::clock::millis() / 10) as i64
        }
        nr::SYSINFO => {
            let mut buf = [0u8; 112];
            buf[..8].copy_from_slice(&(crate::clock::millis() / 1000).to_le_bytes());
            buf[32..40].copy_from_slice(&pod.limit.to_le_bytes());
            let free = pod.limit.saturating_sub(pod.mem_pages() * 4096);
            buf[40..48].copy_from_slice(&free.to_le_bytes());
            buf[80..82].copy_from_slice(&(pod.tasks.len() as u16).to_le_bytes());
            buf[104..108].copy_from_slice(&1u32.to_le_bytes());
            tryr!(lp.wr(a, &buf));
            0
        }
        nr::GETCWD => {
            let mut cwd = lp.g().files.cwd.clone().into_bytes();
            cwd.push(0);
            if cwd.len() > b as usize {
                return Ok(Err(ERANGE));
            }
            tryr!(lp.wr(a, &cwd));
            cwd.len() as i64
        }
        nr::CHDIR => {
            let path = tryr!(lp.cstr(a));
            tryr!(pod.fs.chdir(br!(), &mut lp.g().files, &path));
            0
        }
        nr::FCHDIR => {
            tryr!(pod.fs.fchdir(br!(), &mut lp.g().files, fd));
            0
        }
        nr::MKDIR | nr::MKDIRAT => {
            let (dirfd, p, mode) = if n == nr::MKDIR {
                (lfs::AT_FDCWD, a, b)
            } else {
                (a as i32, b, d)
            };
            let path = tryr!(lp.cstr(p));
            tryr!(pod
                .fs
                .mkdirat(br!(), &lp.g().files, dirfd, &path, mode as u32));
            0
        }
        nr::UNLINK | nr::RMDIR | nr::UNLINKAT => {
            let (dirfd, p, flags) = match n {
                nr::UNLINK => (lfs::AT_FDCWD, a, 0),
                nr::RMDIR => (lfs::AT_FDCWD, a, lfs::AT_REMOVEDIR),
                _ => (a as i32, b, d as u32),
            };
            let path = tryr!(lp.cstr(p));
            tryr!(pod.fs.unlinkat(br!(), &lp.g().files, dirfd, &path, flags));
            0
        }
        nr::RENAME | nr::RENAMEAT | nr::RENAMEAT2 => {
            let (od, op, nd, np) = if n == nr::RENAME {
                (lfs::AT_FDCWD, a, lfs::AT_FDCWD, b)
            } else {
                (a as i32, b, d as i32, e)
            };
            let from = tryr!(lp.cstr(op));
            let to = tryr!(lp.cstr(np));
            tryr!(pod.fs.renameat(br!(), &lp.g().files, od, &from, nd, &to));
            0
        }
        nr::LINK | nr::LINKAT => {
            let (od, op, nd, np) = if n == nr::LINK {
                (lfs::AT_FDCWD, a, lfs::AT_FDCWD, b)
            } else {
                (a as i32, b, d as i32, e)
            };
            let from = tryr!(lp.cstr(op));
            let to = tryr!(lp.cstr(np));
            tryr!(pod.fs.linkat(br!(), &lp.g().files, od, &from, nd, &to));
            0
        }
        nr::SYMLINK | nr::SYMLINKAT => {
            let (t, dirfd, p) = if n == nr::SYMLINK {
                (a, lfs::AT_FDCWD, b)
            } else {
                (a, b as i32, d)
            };
            let target = tryr!(lp.cstr(t));
            let path = tryr!(lp.cstr(p));
            tryr!(pod
                .fs
                .symlinkat(br!(), &lp.g().files, &target, dirfd, &path));
            0
        }
        nr::READLINK | nr::READLINKAT => {
            let (dirfd, p, buf, cap) = if n == nr::READLINK {
                (lfs::AT_FDCWD, a, b, d)
            } else {
                (a as i32, b, d, e)
            };
            let path = tryr!(lp.cstr(p));
            let target = if path == "/proc/self/exe" {
                lp.g().exe.clone()
            } else {
                tryr!(pod.fs.readlinkat(br!(), &lp.g().files, dirfd, &path))
            };
            let k = target.len().min(cap as usize);
            tryr!(lp.wr(buf, &target.as_bytes()[..k]));
            k as i64
        }
        nr::CHMOD | nr::FCHMODAT => {
            let (dirfd, p, mode) = if n == nr::CHMOD {
                (lfs::AT_FDCWD, a, b)
            } else {
                (a as i32, b, d)
            };
            let path = tryr!(lp.cstr(p));
            tryr!(pod
                .fs
                .chmodat(br!(), &lp.g().files, dirfd, &path, mode as u32));
            0
        }
        nr::FCHMOD => {
            tryr!(pod.fs.fchmod(br!(), &lp.g().files, fd, b as u32));
            0
        }
        nr::CHOWN | nr::LCHOWN | nr::FCHOWNAT => {
            let (dirfd, p, uid, gid, follow) = match n {
                nr::CHOWN => (lfs::AT_FDCWD, a, b, d, true),
                nr::LCHOWN => (lfs::AT_FDCWD, a, b, d, false),
                _ => (a as i32, b, d, e, f as u32 & lfs::AT_SYMLINK_NOFOLLOW == 0),
            };
            let path = tryr!(lp.cstr(p));
            tryr!(pod
                .fs
                .chownat(&lp.g().files, dirfd, &path, uid as u32, gid as u32, follow));
            0
        }
        nr::FCHOWN => {
            if pod.fs.uid != 0 {
                return Ok(Err(EPERM));
            }
            0
        }
        nr::ACCESS | nr::FACCESSAT | nr::FACCESSAT2 => {
            let (dirfd, p, mode) = if n == nr::ACCESS {
                (lfs::AT_FDCWD, a, b)
            } else {
                (a as i32, b, d)
            };
            let path = tryr!(lp.cstr(p));
            tryr!(pod
                .fs
                .accessat(br!(), &lp.g().files, dirfd, &path, mode as u32));
            0
        }
        nr::UTIMENSAT | nr::UTIMES | nr::FUTIMESAT => {
            // utimensat(dirfd, path, times[2] timespec, flags)、utimes(path, times[2] timeval)、
            // futimesat(dirfd, path, times[2] timeval)：时间是 NULL 时两个都设成现在
            let (dirfd, p, tv, ns) = match n {
                nr::UTIMES => (lfs::AT_FDCWD, a, b, false),
                nr::FUTIMESAT => (a as i32, b, d, false),
                _ => (a as i32, b, d, true),
            };
            let now = crate::rtc::unix_now();
            const UTIME_NOW: i64 = (1 << 30) - 1;
            const UTIME_OMIT: i64 = (1 << 30) - 2;
            let (at, mt, now_only) = if tv == 0 {
                (Some(now), Some(now), true)
            } else {
                let raw = tryr!(lp.rd(tv, 32));
                let sec =
                    |i: usize| i64::from_le_bytes(raw[i * 16..i * 16 + 8].try_into().unwrap());
                let sub =
                    |i: usize| i64::from_le_bytes(raw[i * 16 + 8..i * 16 + 16].try_into().unwrap());
                let one = |i: usize| -> Result<Option<u64>, i32> {
                    if ns && sub(i) == UTIME_OMIT {
                        return Ok(None);
                    }
                    if ns && sub(i) == UTIME_NOW {
                        return Ok(Some(now));
                    }
                    let lim = if ns { 1_000_000_000 } else { 1_000_000 };
                    if !(0..lim).contains(&sub(i)) || sec(i) < 0 {
                        return Err(EINVAL);
                    }
                    Ok(Some(sec(i) as u64))
                };
                let at = tryr!(one(0));
                let mt = tryr!(one(1));
                let now_only = ns
                    && [0, 1]
                        .iter()
                        .all(|&i| sub(i) == UTIME_NOW || sub(i) == UTIME_OMIT);
                (at, mt, now_only)
            };
            let follow = !(ns && e as u32 & lfs::AT_SYMLINK_NOFOLLOW != 0);
            let path = if p == 0 {
                if !ns {
                    return Ok(Err(EFAULT));
                }
                None
            } else {
                Some(tryr!(lp.cstr(p)))
            };
            if at.is_some() || mt.is_some() {
                tryr!(pod.fs.utimensat(
                    br!(),
                    &lp.g().files,
                    dirfd,
                    path.as_deref(),
                    at,
                    mt,
                    now_only,
                    follow
                ));
            } else if let Some(path) = &path {
                tryr!(pod.fs.statat(br!(), &lp.g().files, dirfd, path, 0));
            }
            0
        }
        nr::TRUNCATE => {
            let path = tryr!(lp.cstr(a));
            tryr!(pod.fs.truncate_path(br!(), &lp.g().files, &path, b));
            0
        }
        nr::FTRUNCATE => {
            let k = mmx::before_io(lp, fd);
            let r = pod.fs.truncate_fd(br!(), &lp.g().files, fd, b);
            mmx::after_write(lp.sh, k);
            tryr!(r);
            0
        }
        nr::FLOCK => tryr!(locks::flock(lp, fd, b as u32)),
        nr::FSYNC | nr::FDATASYNC => {
            // 节点磁盘上的文件：回写缓存里它的数据写回（一个事务），返回时已经在盘上
            tryr!(pod.fs.fsync_fd(br!(), &lp.g().files, fd));
            0
        }
        nr::SYNC | nr::SYNCFS => {
            if n == nr::SYNCFS {
                tryr!(lp.g().files.get(fd));
            }
            let _ = crate::vfs::sync_all();
            0
        }
        nr::STATFS | nr::FSTATFS => {
            let mut buf = [0u8; 120];
            buf[..8].copy_from_slice(&0x0102_1994u64.to_le_bytes()); // TMPFS_MAGIC
            buf[8..16].copy_from_slice(&4096u64.to_le_bytes());
            let blocks = (WRITABLE_CAP as u64 + pod.fs.mem.used as u64) / 4096;
            let free = (pod.fs.mem.cap.saturating_sub(pod.fs.mem.used) / 4096) as u64;
            buf[16..24].copy_from_slice(&blocks.to_le_bytes());
            buf[24..32].copy_from_slice(&free.to_le_bytes());
            buf[32..40].copy_from_slice(&free.to_le_bytes());
            buf[40..48].copy_from_slice(&65536u64.to_le_bytes());
            buf[48..56].copy_from_slice(&65536u64.to_le_bytes());
            buf[64..72].copy_from_slice(&255u64.to_le_bytes());
            buf[72..80].copy_from_slice(&4096u64.to_le_bytes());
            tryr!(lp.wr(b, &buf));
            0
        }
        nr::PRCTL => match a {
            // PR_SET_NAME / PR_GET_NAME / PR_SET_PDEATHSIG / PR_SET_NO_NEW_PRIVS
            15 | 1 | 38 => 0,
            16 => {
                let mut name = [0u8; 16];
                let base = lp.g().exe.rsplit('/').next().unwrap_or("").as_bytes();
                let k = base.len().min(15);
                name[..k].copy_from_slice(&base[..k]);
                tryr!(lp.wr(b, &name));
                0
            }
            _ => return Ok(Err(EINVAL)),
        },
        nr::ALARM => {
            let now = crate::clock::millis();
            let g = lp.g();
            let left = if g.alarm.0 > now {
                (g.alarm.0 - now).div_ceil(1000)
            } else {
                0
            };
            g.alarm = if a == 0 { (0, 0) } else { (now + a * 1000, 0) };
            left as i64
        }
        nr::SETITIMER | nr::GETITIMER => {
            // 只有 ITIMER_REAL（0）：到点发 SIGALRM
            if a != 0 {
                return Ok(Err(EINVAL));
            }
            let now = crate::clock::millis();
            let g = lp.g();
            let (old_int, old_val) = (g.alarm.1, g.alarm.0.saturating_sub(now));
            let tv = |ms: u64| {
                let mut b = [0u8; 16];
                b[..8].copy_from_slice(&(ms / 1000).to_le_bytes());
                b[8..].copy_from_slice(&((ms % 1000) * 1000).to_le_bytes());
                b
            };
            let out = if n == nr::GETITIMER { b } else { d };
            if out != 0 {
                let mut o = [0u8; 32];
                o[..16].copy_from_slice(&tv(old_int));
                o[16..].copy_from_slice(&tv(old_val));
                tryr!(lp.wr(out, &o));
            }
            if n == nr::SETITIMER && b != 0 {
                let v = tryr!(lp.rd(b, 32));
                let ms = |o: usize| {
                    let s = u64::from_le_bytes(v[o..o + 8].try_into().unwrap());
                    let us = u64::from_le_bytes(v[o + 8..o + 16].try_into().unwrap());
                    s.saturating_mul(1000) + us.div_ceil(1000)
                };
                let (int, val) = (ms(0), ms(16));
                lp.g().alarm = if val == 0 { (0, 0) } else { (now + val, int) };
            }
            0
        }
        nr::SOCKET
        | nr::SOCKETPAIR
        | nr::BIND
        | nr::LISTEN
        | nr::ACCEPT
        | nr::ACCEPT4
        | nr::CONNECT
        | nr::SENDTO
        | nr::RECVFROM
        | nr::SENDMSG
        | nr::RECVMSG
        | nr::SHUTDOWN
        | nr::GETSOCKNAME
        | nr::GETPEERNAME
        | nr::SETSOCKOPT
        | nr::GETSOCKOPT
        | nr::SENDMMSG
        | nr::RECVMMSG => tryr!(net::sys(lp, n, x)),
        nr::EPOLL_CREATE | nr::EPOLL_CREATE1 => tryr!(epoll_create(
            lp,
            if n == nr::EPOLL_CREATE { 0 } else { a as u32 }
        )),
        nr::EPOLL_CTL => tryr!(epoll_ctl(lp, a as i32, b as u32, d as i32, e)),
        nr::EPOLL_WAIT | nr::EPOLL_PWAIT => {
            let saved = lp.t().sigmask;
            if n == nr::EPOLL_PWAIT && f != 0 {
                lp.t().sigmask = tryr!(lp.u64_at(f)) & !sig::UNBLOCKABLE;
            }
            let r = epoll_wait(lp, a as i32, b, d as i32, e as i32);
            if n == nr::EPOLL_PWAIT && f != 0 {
                if r == Err(EINTR) {
                    lp.t().saved_mask = Some(saved);
                } else {
                    lp.t().sigmask = saved;
                }
            }
            tryr!(r)
        }
        nr::RT_SIGSUSPEND | nr::PAUSE => {
            // 换上临时的屏蔽字睡到有信号；投递时帧里存原来的屏蔽字（处理函数返回时恢复）
            let saved = lp.t().sigmask;
            if n == nr::RT_SIGSUSPEND {
                lp.t().sigmask = tryr!(lp.u64_at(a)) & !sig::UNBLOCKABLE;
            }
            let _ = block(lp, None, true, |_| None::<()>);
            if n == nr::RT_SIGSUSPEND {
                if deliverable(lp).is_some() {
                    lp.t().saved_mask = Some(saved);
                } else {
                    lp.t().sigmask = saved;
                }
            }
            return Ok(Err(EINTR));
        }
        nr::RT_SIGPENDING => {
            let set = (lp.t().pending | lp.g().pending) & lp.t().sigmask;
            tryr!(lp.wr(a, &set.to_le_bytes()));
            0
        }
        nr::RT_SIGTIMEDWAIT => {
            // 等 set 里的信号（它们应该是屏蔽着的），拿走一个，返回信号号
            let set = tryr!(lp.u64_at(a)) & !sig::UNBLOCKABLE;
            let deadline = if d != 0 {
                Some(crate::clock::millis() + tryr!(ts_ms(lp, d)))
            } else {
                None
            };
            let r = block(lp, deadline, true, |_| {
                let t = lp.t();
                let g = lp.g();
                let s = sig::first((t.pending | g.pending) & set)?;
                let info = if t.pending & sig::bit(s) != 0 {
                    t.pending &= !sig::bit(s);
                    t.info[s as usize]
                } else {
                    g.pending &= !sig::bit(s);
                    g.info[s as usize]
                };
                Some((s, info))
            });
            let (s, info) = match r {
                Err(ETIMEDOUT) => return Ok(Err(EAGAIN)),
                r => tryr!(r),
            };
            if b != 0 {
                tryr!(lp.wr(b, &info.to_bytes()));
            }
            s as i64
        }
        nr::SCHED_SETAFFINITY => 0,
        nr::EVENTFD | nr::EVENTFD2 => tryr!(lfd::eventfd(
            lp,
            a as u32,
            if n == nr::EVENTFD { 0 } else { b as u32 }
        )),
        nr::TIMERFD_CREATE => tryr!(lfd::timerfd_create(lp, a as u32, b as u32)),
        nr::INOTIFY_INIT => tryr!(inofy::init(lp, 0)),
        nr::INOTIFY_INIT1 => tryr!(inofy::init(lp, a as u32)),
        nr::INOTIFY_ADD_WATCH => {
            let path = tryr!(lp.cstr(b));
            tryr!(inofy::add_watch(lp, a as i32, &path, d as u32))
        }
        nr::INOTIFY_RM_WATCH => tryr!(inofy::rm_watch(lp, a as i32, b as i32)),
        nr::TIMERFD_SETTIME => tryr!(lfd::timerfd_settime(lp, a as i32, b as u32, d, e)),
        nr::TIMERFD_GETTIME => tryr!(lfd::timerfd_gettime(lp, a as i32, b)),
        nr::SIGNALFD | nr::SIGNALFD4 => tryr!(lfd::signalfd(
            lp,
            a as i32,
            b,
            d,
            if n == nr::SIGNALFD { 0 } else { e as u32 }
        )),
        nr::KILL => tryr!(kill(lp, a as i32 as i64, b as u32)),
        nr::TKILL | nr::TGKILL => {
            let (tg, tid, s) = if n == nr::TGKILL {
                (Some(a as u32), b as u32, d as u32)
            } else {
                (None, a as u32, b as u32)
            };
            if s > sig::NSIG {
                return Ok(Err(EINVAL));
            }
            match pod.tasks.get(&tid) {
                Some(t) if tg.is_none_or(|g| g == t.pid) => {}
                _ => return Ok(Err(ESRCH)),
            }
            let info = Info {
                signo: s,
                code: sig::SI_TKILL,
                pid: lp.pid(),
                uid: pod.fs.uid,
                ..Info::default()
            };
            send_thread(lp.sh, tid, s, info);
            0
        }
        nr::EXIT => {
            let t = lp.t();
            t.code = a as i32;
            t.kill = true;
            return Err(Act::NoRet);
        }
        nr::EXIT_GROUP => {
            group_exit(lp.sh, lp.pid(), sig::exit_status(a as i32), None);
            return Err(Act::NoRet);
        }
        nr::FORK => tryr!(clone(lp, 0, 0, 0, 0, 0)),
        nr::VFORK => tryr!(clone(lp, CLONE_VM | CLONE_VFORK, 0, 0, 0, 0)),
        nr::CLONE => {
            // clone(flags, newsp, parent_tid, child_tid, tls)
            tryr!(clone(lp, a, b, d, e, f))
        }
        nr::CLONE3 => {
            // struct clone_args：flags、pidfd、child_tid、parent_tid、exit_signal、stack、stack_size、tls
            if b < 64 {
                return Ok(Err(EINVAL));
            }
            let c = tryr!(lp.rd(a, 64));
            let q = |i: usize| u64::from_le_bytes(c[i * 8..i * 8 + 8].try_into().unwrap());
            let sp = if q(5) != 0 { q(5) + q(6) } else { 0 };
            tryr!(clone(lp, q(0), sp, q(3), q(2), q(7)))
        }
        nr::EXECVE => {
            let path = tryr!(lp.cstr(a));
            let argv = tryr!(lp.strv(b));
            let envp = tryr!(lp.strv(d));
            tryr!(execve(lp, &path, argv, envp));
            // 新程序的寄存器已经设好，不写返回值
            return Err(Act::NoRet);
        }
        nr::WAIT4 => {
            // wait4(pid, status, options, rusage)：pid > 0 那个子进程，-1 任意一个，0 同一个进程组的，
            // < -1 进程组 -pid 的；WNOHANG 1、WUNTRACED 2（报停下）、WCONTINUED 8（报继续）
            let pid = a as i32 as i64;
            let nohang = d & 1 != 0;
            let me = lp.pid();
            let mypg = lp.g().pgid;
            let want = move |c: u32, pg: u32| match pid {
                -1 => true,
                0 => pg == mypg,
                x if x < 0 => pg as i64 == -x,
                x => c as i64 == x,
            };
            let r = block(lp, None, true, |p| {
                if let Some(r) = wait_jobctl(p, me, &want, d & 2 != 0, d & 8 != 0, true) {
                    return Some(Ok(r));
                }
                let g = p.groups.get_mut(&me)?;
                if let Some(i) = g.zombies.iter().position(|(c, _, pg)| want(*c, *pg)) {
                    let (c, st, _) = g.zombies.remove(i);
                    return Some(Ok((c, st)));
                }
                let live = p
                    .groups
                    .values()
                    .any(|c| c.ppid == me && want(c.pid, c.pgid));
                if !live {
                    return Some(Err(ECHILD));
                }
                nohang.then_some(Ok((0, 0)))
            });
            let (c, st) = match r {
                Err(EINTR) => {
                    lp.t().restart = Some(n);
                    return Ok(Err(EINTR));
                }
                r => tryr!(tryr!(r)),
            };
            if c != 0 {
                if b != 0 {
                    tryr!(lp.wr(b, &st.to_le_bytes()));
                }
                if e != 0 {
                    let _ = lp.wr(e, &[0u8; 144]);
                }
            }
            c as i64
        }
        nr::WAITID => {
            // waitid(idtype, id, infop, options)：P_ALL 0、P_PID 1、P_PGID 2；WNOHANG 1、WSTOPPED 2、
            // WEXITED 4、WCONTINUED 8、WNOWAIT 0x1000000
            let me = lp.pid();
            let nohang = e & 1 != 0;
            let nowait = e & 0x0100_0000 != 0;
            let want = move |c: u32, pg: u32| {
                a == 0 || (a == 1 && c as u64 == b) || (a == 2 && pg as u64 == b)
            };
            let r = block(lp, None, true, |p| {
                if let Some(r) = wait_jobctl(p, me, &want, e & 2 != 0, e & 8 != 0, !nowait) {
                    return Some(Ok(r));
                }
                let g = p.groups.get_mut(&me)?;
                if e & 4 == 0 {
                    // 不等结束的子进程
                } else if let Some(i) = g.zombies.iter().position(|(c, _, pg)| want(*c, *pg)) {
                    let (c, st, _) = g.zombies[i];
                    if !nowait {
                        g.zombies.remove(i);
                    }
                    return Some(Ok((c, st)));
                }
                let live = p
                    .groups
                    .values()
                    .any(|c| c.ppid == me && want(c.pid, c.pgid));
                if !live {
                    return Some(Err(ECHILD));
                }
                nohang.then_some(Ok((0, 0)))
            });
            let (p, st) = tryr!(tryr!(r));
            if d != 0 {
                let mut info = [0u8; 128];
                if p != 0 {
                    info[..4].copy_from_slice(&sig::SIGCHLD.to_le_bytes());
                    let (code, status) = if st == sig::CONTINUED_STATUS {
                        (sig::CLD_CONTINUED, sig::SIGCONT as i32)
                    } else if st & 0xff == 0x7f {
                        (sig::CLD_STOPPED, (st >> 8) & 0xff)
                    } else if st & 0x7f == 0 {
                        (sig::CLD_EXITED, (st >> 8) & 0xff)
                    } else {
                        (sig::CLD_KILLED, st & 0x7f)
                    };
                    info[8..12].copy_from_slice(&code.to_le_bytes());
                    info[16..20].copy_from_slice(&p.to_le_bytes());
                    info[24..28].copy_from_slice(&status.to_le_bytes());
                }
                tryr!(lp.wr(d, &info));
            }
            0
        }
        _ => {
            crate::println!(
                "[linux] pid {} ({}): unsupported system call {n}",
                lp.pid(),
                lp.g().exe
            );
            return Ok(Err(ENOSYS));
        }
    };
    Ok(Ok(v))
}

/// wait 的作业控制部分：子进程停下了（`stopped`，WUNTRACED / WSTOPPED）或者继续了（`cont`，WCONTINUED）、
/// 还没报过的，返回 (pid, 等待状态)；`take` 时报过就清掉（WNOWAIT 不清）
fn wait_jobctl(
    p: &mut Pod<'static>,
    me: u32,
    want: &dyn Fn(u32, u32) -> bool,
    stopped: bool,
    cont: bool,
    take: bool,
) -> Option<(u32, i32)> {
    if !stopped && !cont {
        return None;
    }
    for c in p.groups.values_mut() {
        if c.ppid != me || !want(c.pid, c.pgid) || c.exiting.is_some() {
            continue;
        }
        if stopped {
            if let Some(s) = c.stop_report {
                if take {
                    c.stop_report = None;
                }
                return Some((c.pid, sig::stop_status(s)));
            }
        }
        if cont && c.cont_report {
            if take {
                c.cont_report = false;
            }
            return Some((c.pid, sig::CONTINUED_STATUS));
        }
    }
    None
}

/// mmap：匿名映射只记下区域（第一次访问时缺页补页），私有的文件映射马上把文件内容复制进去，
/// 共享的文件映射映射页缓存里的页（linuxmm.rs）；MAP_SHARED 的匿名映射 fork 以后父子共用
fn mmap(lp: LProc, x: [u64; 6]) -> Result<i64, i32> {
    let [addr, len, prot, flags, fd, off] = x;
    const MAP_FIXED: u64 = 0x10;
    const MAP_ANONYMOUS: u64 = 0x20;
    const MAP_FIXED_NOREPLACE: u64 = 0x100000;
    if len == 0 || off % 4096 != 0 {
        return Err(EINVAL);
    }
    let prot = prot as u32 & 7;
    if prot & PROT_WRITE != 0 && prot & PROT_EXEC != 0 {
        // W^X：可写又可执行的映射不给
        return Err(EACCES);
    }
    let sh = lp.sh;
    let m = lp.m();
    let size = len.checked_add(4095).ok_or(ENOMEM)? & !4095;
    let fixed = flags & (MAP_FIXED | MAP_FIXED_NOREPLACE) != 0;
    let start = if fixed {
        if addr % 4096 != 0 {
            return Err(EINVAL);
        }
        let end = addr.checked_add(size).ok_or(ENOMEM)?;
        if addr < USER_BASE || end > USER_TOP {
            return Err(ENOMEM);
        }
        if flags & MAP_FIXED_NOREPLACE != 0 && m.vmas.iter().any(|v| v.start < end && addr < v.end)
        {
            return Err(EEXIST);
        }
        addr
    } else {
        let hint_ok = addr != 0
            && addr % 4096 == 0
            && addr >= MMAP_BOTTOM
            && addr.saturating_add(size) <= MMAP_TOP
            && !m.vmas.iter().any(|v| v.start < addr + size && addr < v.end);
        if hint_ok {
            addr
        } else {
            m.vmas
                .find_free(size, MMAP_BOTTOM, MMAP_TOP)
                .ok_or(ENOMEM)?
        }
    };
    const MAP_SHARED: u64 = 0x01;
    // MAP_SHARED 或者 MAP_SHARED_VALIDATE
    let shared = flags & MAP_SHARED != 0;
    if shared && flags & MAP_ANONYMOUS == 0 {
        // 共享的文件映射：映射页缓存里的页（几个进程映射同一个文件看到的是同一页）
        let p = pod(sh);
        let key = p.fs.file_key(&lp.g().files, fd as i32);
        let Some(key) = key else {
            // 设备（/dev/zero）之类：当作共享的匿名映射
            return mmap(lp, [addr, len, prot as u64, flags | MAP_ANONYMOUS, fd, off]);
        };
        // 可写的共享映射要求描述符是可写打开的
        let writable_fd = lp
            .g()
            .files
            .get(fd as i32)
            .map(|f| f.borrow().flags & lfs::O_ACCMODE != lfs::O_RDONLY)
            .unwrap_or(false);
        if prot & PROT_WRITE != 0 && !writable_fd {
            return Err(EACCES);
        }
        mmx::before_io(lp, fd as i32);
        let obj = p.pcache.new_obj(Some(key));
        for (s, e) in m
            .vmas
            .insert_ext(start, start + size, prot, true, obj, off / 4096)
        {
            lp.unmap_range(s, e);
        }
        return Ok(start as i64);
    }
    // 私有的文件映射：内存文件系统和节点磁盘上的文件按需从文件读（借页缓存的页，写时复制）；
    // 控制面那一侧的卷每次读都是链路上的一来一回，还是映射时整段读进来
    if flags & MAP_ANONYMOUS == 0 {
        let p = pod(sh);
        let lazy = match p.fs.file_key(&lp.g().files, fd as i32) {
            Some(k @ ak_linux::fs::FileKey::Mem(_)) => Some(k),
            Some(k @ ak_linux::fs::FileKey::Vol(m, _)) if m < p.spec.mounts.len() => Some(k),
            _ => None,
        };
        if let Some(key) = lazy {
            let readable = lp
                .g()
                .files
                .get(fd as i32)
                .map(|f| f.borrow().flags & lfs::O_ACCMODE != lfs::O_WRONLY)
                .unwrap_or(false);
            if !readable {
                return Err(EACCES);
            }
            if prot & PROT_WRITE != 0 && !swp::may_commit(lp.sh, size / 4096) {
                return Err(ENOMEM);
            }
            mmx::before_io(lp, fd as i32);
            let obj = p.pcache.new_obj(Some(key));
            for (s, e) in m
                .vmas
                .insert_ext(start, start + size, prot, false, obj, off / 4096)
            {
                lp.unmap_range(s, e);
            }
            return Ok(start as i64);
        }
    }
    // 私有可写的映射、共享的匿名映射要算进承诺量（overcommit）
    if (prot & PROT_WRITE != 0 || shared) && !swp::may_commit(lp.sh, size / 4096) {
        return Err(ENOMEM);
    }
    let data = if flags & MAP_ANONYMOUS == 0 {
        let p = pod(sh);
        Some(p.fs.file_bytes(
            &mut Br {
                host: HostRef(sh),
                io: &mut p.io,
            },
            &lp.g().files,
            fd as i32,
            off,
            size as usize,
        )?)
    } else {
        None
    };
    // 共享的匿名映射：背后是页缓存里的一个匿名对象（fork 以后谁先碰的页另一边也看得到）
    let obj = if shared && data.is_none() {
        pod(sh).pcache.new_obj(None)
    } else {
        0
    };
    for (s, e) in m.vmas.insert_ext(start, start + size, prot, shared, obj, 0) {
        lp.unmap_range(s, e);
    }
    if let Some(data) = data {
        // 文件的内容：先按可写映射上去复制，再改成要的权限
        let p = pod(sh);
        let mut va = start;
        let mut i = 0;
        let _ = p;
        while i < data.len() {
            let pa = swp::get_page(lp).map_err(|_| {
                let t = lp.t();
                t.oom_wait = false;
                t.oom_node = false;
                ENOMEM
            })?;
            if m.asp.map(va, pa, W | NX).is_err() {
                crate::mm::free(pa);
                return Err(ENOMEM);
            }
            let k = (data.len() - i).min(4096);
            asp_write(&m.asp, va, &data[i..i + k]).map_err(|_| EFAULT)?;
            m.asp.set_prot(va, prot_flags(prot), prot != 0);
            va += 4096;
            i += k;
        }
    }
    Ok(start as i64)
}

#[path = "linuxfio.rs"]
mod fio;
#[path = "linuxinotify.rs"]
mod inofy;
#[path = "linuxfd.rs"]
mod lfd;
#[path = "linuxlock.rs"]
mod locks;
#[path = "linuxmm.rs"]
mod mmx;
#[path = "linuxnet.rs"]
mod net;
#[path = "linuxpod.rs"]
mod podrun;
#[path = "linuxrelay.rs"]
mod relay;
#[path = "linuxswap.rs"]
mod swp;
#[path = "linuxunix.rs"]
mod unixsock;
