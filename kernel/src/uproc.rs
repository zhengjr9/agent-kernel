//! `binary` Pod 的进程模型（内核自己的系统调用 ABI）：一个 Pod 里可以有几个进程（`fork`、`exec`、`wait`），
//! 一个进程里可以有几个线程（`clone`：共用地址空间，各有各的栈、寄存器和 TLS），还有信号（处理函数、掩码、
//! `kill`、默认动作）、管道和按描述符的文件（带偏移，不再每次调用都给路径）。
//!
//! - **调度**：一个 Pod 的所有用户线程都在这个 Pod 的任务线程里轮流跑（M:1）：每次挑一个能跑的线程进用户态，
//!   跑到陷入（系统调用、缺页、时钟中断打断）为止。挑线程按时间加权公平（和 CFS 一样）：每个线程一个
//!   虚拟运行时间，跑了多少微秒就加 `微秒 × 1024 / 权重`，权重按 nice 值（Linux 的 `sched_prio_to_weight` 表，
//!   nice 0 = 1024，每差一级约 1.25 倍），先挑虚拟运行时间最小的。新线程从当前最小值开始。整个 Pod 和别的
//!   Pod 之间照旧按 `requests.cpu` / `limits.cpu` 分（sched.rs 的组）。
//! - **阻塞**：管道读写、`wait`、`sleep`、`futex_wait`、`thread_join`、`pause` 在条件不满足时把线程挂起
//!   （现场留着，系统调用下一轮重试），别的线程接着跑；都挂着时任务线程放开大锁睡一小会儿。
//!   挂着的线程收到要处理的信号时系统调用返回 -EINTR。读标准输入还是同步地等控制面（这时整个 Pod 等着）。
//! - **fork**：写时复制（`AddressSpace::clone_cow`，和 Linux 兼容层同一套：父子共用页、谁先写谁复制，
//!   映像里只读的段照旧只读）；描述符表复制一份、打开的文件（偏移、管道）父子共用；信号处理照抄、挂起的信号清空。
//! - **exec**：路径和 `binary` 一样找（节点磁盘上的卷直接读、控制面的卷经 file 工具、可以是 base64）；
//!   换一个新的地址空间，这个进程别的线程结束，`O_CLOEXEC` 的描述符关掉，有处理函数的信号恢复默认。
//! - **线程和 TLS**：程序的 `PT_TLS` 是模板，每个线程一块（variant II，FS 基址指着线程控制块，见
//!   `Process::new_tls`）；`clone` 可以给自己的 TLS 指针。`exit` 结束整个进程（Linux 的 exit_group），
//!   `thread_exit` 只结束一个线程，`thread_join` 等它、拿到退出码。
//! - **信号**：1–63 号，编号和默认动作和 Linux 一样（SIGCHLD / SIGCONT / SIGURG / SIGWINCH 默认忽略，
//!   SIGSTOP 之类没有作业控制、当成忽略，别的结束进程，退出码 128 + 信号）。处理函数在用户栈上得到一个帧
//!   （保存的寄存器、x87/SSE 状态、原来的掩码），返回到 `sigaction` 给的 restorer（运行库里的
//!   `sigreturn` 桩）。CPU 异常（缺页、#GP、除零、非法指令、int3）有处理函数时投递给它（`rsi` 是出错地址），
//!   没有时照旧杀掉进程。SIGKILL 不能捕获、不能屏蔽。
//! - **Pod 和 1 号进程**：Pod 的第一个进程相当于容器的 1 号进程：它结束时 Pod 结束（还活着的进程一起结束），
//!   它的退出码就是容器的退出码；父进程先结束的进程过继给它。取消（CANCEL）时给所有进程发 SIGTERM，
//!   宽限期（`terminationGracePeriodSeconds`，最多 30 秒）到了还没结束的直接结束。
//! - **限制**：CPU 时间（fuel）按整个 Pod 所有线程加起来算；内存上限按 Pod 里所有进程常驻的页 + 页表 +
//!   答应了还没碰的页算（fork 借来还没写的页不重复算），超了 grow / fork / exec 返回 -ENOMEM，
//!   写时复制或者按需分页时超了以 OOMKilled（137）结束。
use crate::process::{Process, SpawnErr, Trap, UThread};
use crate::syscall::{self as sc, BigLock, Run};
use ak_agent::ProcSpec;
use ak_proto::akfs2::{Cred, O_APPEND, O_CREATE, O_TRUNC};
use ak_vm::{Exec, Host, Tool};
use alloc::collections::{BTreeMap, VecDeque};
use alloc::format;
use alloc::rc::Rc;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use core::cell::RefCell;

const EPERM: i64 = 1;
const ENOENT: i64 = 2;
const ESRCH: i64 = 3;
const EINTR: i64 = 4;
const ENOEXEC: i64 = 8;
const EBADF: i64 = 9;
const ECHILD: i64 = 10;
const EAGAIN: i64 = 11;
const ENOMEM: i64 = 12;
const EFAULT: i64 = 14;
const EISDIR: i64 = 21;
const EINVAL: i64 = 22;
const EMFILE: i64 = 24;
const ESPIPE: i64 = 29;
const EROFS: i64 = 30;
const EPIPE: i64 = 32;
const EDEADLK: i64 = 35;
const ENOSYS: i64 = 38;
const ETIMEDOUT: i64 = 110;

pub const SIGKILL: u32 = 9;
pub const SIGSEGV: u32 = 11;
pub const SIGPIPE: u32 = 13;
pub const SIGTERM: u32 = 15;
pub const SIGCHLD: u32 = 17;
pub const SIGSTOP: u32 = 19;
const NSIG: usize = 64;
/// sigaction 的 handler：默认动作 / 忽略
const SIG_DFL: u64 = 0;
const SIG_IGN: u64 = 1;
/// sigaction 的标志
const SA_NODEFER: u64 = 1;
const SA_RESETHAND: u64 = 2;
/// open 的标志（1 创建、2 截断、4 追加和文件系统调用一样）
const O_CLOEXEC: u64 = 8;
const O_WRONLY: u64 = 16;
const O_RDWR: u64 = 32;
/// wait 的标志
const WNOHANG: u64 = 1;
/// 没收到宽限期（老的控制面）时 SIGTERM 之后等多久（和 Linux 程序的 Pod 一样）
const DEFAULT_GRACE_MS: u64 = 30_000;
/// 所有线程都挂着时任务线程一次最多睡多久（毫秒）
const IDLE_MS: u64 = 50;
/// 管道的容量
const PIPE_CAP: usize = 64 * 1024;
/// 一个进程最多的描述符数
const MAX_FDS: i32 = 1024;
/// 一个 Pod 最多的线程数（所有进程加起来）
const MAX_THREADS: usize = 256;
/// 信号帧的魔数（sigreturn 检查）
const FRAME_MAGIC: u64 = 0x414b_5349_4746_524d;
/// 信号帧：魔数、掩码、寄存器（UserCtx 20 个字）、x87/SSE（512 字节）
const FRAME_CTX: u64 = 16;
const FRAME_FX: u64 = 16 + 160;
const FRAME_SIZE: u64 = FRAME_FX + 512;

/// nice −20..19 → 权重（Linux 的 sched_prio_to_weight）
const WEIGHTS: [u64; 40] = [
    88761, 71755, 56483, 46273, 36291, 29154, 23254, 18705, 14949, 11916, 9548, 7620, 6100, 4904,
    3906, 3121, 2501, 1991, 1586, 1277, 1024, 820, 655, 526, 423, 335, 272, 215, 172, 137, 110, 87,
    70, 56, 45, 36, 29, 23, 18, 15,
];

fn weight(nice: i32) -> u64 {
    WEIGHTS[(nice.clamp(-20, 19) + 20) as usize]
}

fn bit(s: u32) -> u64 {
    1u64 << (s - 1)
}

/// 不能屏蔽的信号
const UNBLOCKABLE: u64 = (1 << (SIGKILL - 1)) | (1 << (SIGSTOP - 1));

/// 默认动作是忽略的信号：SIGCHLD、SIGCONT、SIGURG、SIGWINCH，以及没有作业控制时的 SIGSTOP / SIGTSTP / SIGTTIN / SIGTTOU
fn default_ignored(s: u32) -> bool {
    matches!(s, 17 | 18 | 19 | 20 | 21 | 22 | 23 | 28) || s >= 32
}

// ------------------------------------------------------------------ 打开的文件

struct Pipe {
    buf: VecDeque<u8>,
    readers: u32,
    writers: u32,
}

enum Kind {
    /// 标准输入（`kubectl attach/exec -i`）
    Stdin,
    /// Pod 的日志（标准输出、标准错误）
    Log,
    PipeR(Rc<RefCell<Pipe>>),
    PipeW(Rc<RefCell<Pipe>>),
    /// 节点磁盘上的卷（hostPath、local）：按偏移读写 VFS
    Disk {
        full: String,
        cred: Cred,
        ro: bool,
        dir: bool,
    },
    /// 控制面的卷（ConfigMap、PVC……）：打开时整个读进来，写了以后整个写回去
    Remote {
        path: String,
        data: Vec<u8>,
    },
}

struct OFile {
    kind: Kind,
    off: u64,
    /// open 的标志（访问方式、追加）
    flags: u64,
}

impl OFile {
    fn new(kind: Kind, flags: u64) -> Rc<RefCell<OFile>> {
        match &kind {
            Kind::PipeR(p) => p.borrow_mut().readers += 1,
            Kind::PipeW(p) => p.borrow_mut().writers += 1,
            _ => {}
        }
        Rc::new(RefCell::new(OFile {
            kind,
            off: 0,
            flags,
        }))
    }
    fn can_read(&self) -> bool {
        self.flags & O_WRONLY == 0
    }
    fn can_write(&self) -> bool {
        self.flags & (O_WRONLY | O_RDWR) != 0
    }
}

impl Drop for OFile {
    fn drop(&mut self) {
        match &self.kind {
            Kind::PipeR(p) => p.borrow_mut().readers -= 1,
            Kind::PipeW(p) => p.borrow_mut().writers -= 1,
            _ => {}
        }
    }
}

#[derive(Clone)]
struct Fd {
    f: Rc<RefCell<OFile>>,
    cloexec: bool,
}

#[derive(Clone, Copy, Default)]
struct Act {
    handler: u64,
    restorer: u64,
    mask: u64,
    flags: u64,
}

// ------------------------------------------------------------------ 进程和线程

struct Proc {
    /// 地址空间、堆、身份；结束以后（僵尸）是 None，内存已经还回去
    p: Option<Process>,
    ppid: u32,
    fds: BTreeMap<i32, Fd>,
    acts: [Act; NSIG],
    /// 发给整个进程的、还没投递的信号
    pending: u64,
    env: Vec<String>,
    name: String,
    /// 结束了：wait 状态（和 Linux 的编码一样：正常退出 `码 << 8`，被信号结束是信号号）
    status: Option<i32>,
    /// 已经结束的线程用掉的 CPU（微秒）
    dead_cpu: u64,
}

impl Proc {
    fn mem(&mut self) -> &mut Process {
        self.p.as_mut().expect("live process")
    }
}

/// 挂起的系统调用的状态（下一轮重试时用）
#[derive(Default, Clone, Copy)]
struct Wait {
    deadline: Option<u64>,
    futex: Option<u64>,
    woken: bool,
}

#[derive(PartialEq, Clone, Copy)]
enum St {
    Run,
    /// 系统调用挂着（rax 还是系统调用号，下一轮重试）
    Blocked,
    /// 线程结束了，等 thread_join 拿走退出码
    Done(i32),
}

struct Thr {
    pid: u32,
    ut: UThread,
    st: St,
    w: Wait,
    mask: u64,
    pending: u64,
    vr: u64,
    nice: i32,
}

/// 一个系统调用的结果
enum R {
    Val(i64),
    /// 条件不满足，挂起（截止时刻，None 是一直等）
    Block(Option<u64>),
    /// 现场已经改好了（sigreturn、exec），不写 rax
    NoRet,
    /// 调用的线程 / 进程已经没了（exit、被信号结束）
    Gone,
}

/// Pod 结束的方式：结果、退出码
type End = (Result<(), String>, i32);

struct Pod<'a, 'b> {
    run: Run<'a>,
    host: &'b mut dyn Host,
    big: BigLock,
    procs: BTreeMap<u32, Proc>,
    threads: BTreeMap<u32, Thr>,
    init: u32,
    end: Option<End>,
    /// 用户代码的内存上限（页）
    limit: u64,
    /// CPU 时间预算（微秒）
    budget_us: u64,
    /// 所有线程（包括结束了的）用掉的 CPU（微秒）
    cpu_us: u64,
    /// 取消了：SIGTERM 已经发出，宽限期到这个时刻
    cancel: Option<(String, u64)>,
    /// 统计：fork、exec、线程、投递的信号
    forks: u64,
    execs: u64,
    clones: u64,
    signals: u64,
    /// 用过的内存的峰值（页）
    peak: u64,
}

pub fn run(spec: &ProcSpec, host: &mut dyn Host) -> Result<Exec, String> {
    let envs: Vec<String> = spec.env.iter().map(|(k, v)| format!("{k}={v}")).collect();
    let argv: Vec<&str> = spec.argv.iter().map(String::as_str).collect();
    let envp: Vec<&str> = envs.iter().map(String::as_str).collect();
    let limit = if spec.mem > 0 {
        spec.mem as u64
    } else {
        sc::DEFAULT_MEM.min(crate::mm::free_bytes() / 2)
    };
    crate::virtio_rng::reseed();
    let mut p = match Process::spawn(spec.elf, &argv, &envp, limit) {
        Ok(p) => p,
        Err(SpawnErr::Bad(e)) => {
            return Ok(sc::done(String::new(), Err(format!("exec: {e}")), 0, 126))
        }
        Err(SpawnErr::OverLimit) => {
            return Ok(sc::done(
                String::new(),
                Err(format!(
                "memory limit exceeded (OOMKilled): the program needs more than {} KiB to start",
                limit >> 10
            )),
                0,
                137,
            ))
        }
        Err(SpawnErr::NoMemory) => {
            return Ok(sc::done(
                String::new(),
                Err("exec: out of memory".into()),
                0,
                137,
            ))
        }
    };
    p.uid = spec.uid;
    p.gid = spec.gid;
    // 上限按整个 Pod 查（这里），进程自己的不再查
    p.mem_limit = 0;
    crate::println!(
        "[proc] pid {} {} started (uid {}, {} KiB mapped, limits: {} ms cpu, {} KiB memory){}",
        p.pid,
        argv.first().copied().unwrap_or("?"),
        p.uid,
        p.mem_pages() * 4,
        spec.fuel / 100,
        limit >> 10,
        match p.tls {
            Some(t) => format!(", TLS {} bytes", t.memsz),
            None => String::new(),
        }
    );
    let pid = p.pid;
    let mut main = UThread::new();
    *main.ctx = (*p.ctx).clone();
    main.fs_base = p.fs_base;
    let stdin = OFile::new(Kind::Stdin, 0);
    let log = OFile::new(Kind::Log, O_WRONLY);
    let mut fds = BTreeMap::new();
    fds.insert(
        0,
        Fd {
            f: stdin,
            cloexec: false,
        },
    );
    for fd in [1, 2] {
        fds.insert(
            fd,
            Fd {
                f: log.clone(),
                cloexec: false,
            },
        );
    }
    let mut pod = Pod {
        run: Run {
            spec,
            out: String::new(),
            stdin: Vec::new(),
            stdin_eof: false,
            syscalls: 0,
            overflow: false,
        },
        host,
        // 调用时拿着大锁（并发模式）；只有要碰节点共享状态的陷入才再拿
        big: BigLock {
            rt: spec.rt,
            held: true,
            taken: 0,
        },
        procs: BTreeMap::new(),
        threads: BTreeMap::new(),
        init: pid,
        end: None,
        limit: limit.div_ceil(4096),
        budget_us: spec.fuel.saturating_mul(10),
        cpu_us: 0,
        cancel: None,
        forks: 0,
        execs: 0,
        clones: 0,
        signals: 0,
        peak: 0,
    };
    pod.procs.insert(
        pid,
        Proc {
            p: Some(p),
            ppid: 0,
            fds,
            acts: [Act::default(); NSIG],
            pending: 0,
            env: envs.clone(),
            name: argv.first().copied().unwrap_or("?").to_string(),
            status: None,
            dead_cpu: 0,
        },
    );
    pod.threads.insert(
        pid,
        Thr {
            pid,
            ut: main,
            st: St::Run,
            w: Wait::default(),
            mask: 0,
            pending: 0,
            vr: 0,
            nice: 0,
        },
    );
    let (result, code) = pod.main_loop();
    // 返回时拿着锁（调用方的约定）
    pod.big.take();
    // 还没结束的全部结束（1 号进程结束了；或者 CPU / 输出上限、取消）
    let rest: Vec<u32> = pod
        .procs
        .iter()
        .filter(|(_, p)| p.status.is_none())
        .map(|(k, _)| *k)
        .collect();
    let peak = pod.peak.max(pod.mem_used());
    for k in rest {
        pod.kill_process(k, SIGKILL as i32);
    }
    let cpu = pod.cpu_us;
    crate::println!(
        "[proc] pid {pid} exited with code {code} ({} ms cpu, peak {} KiB, {} syscalls, node lock taken {} times, {} forks, {} execs, {} threads, {} signals){}",
        cpu / 1000,
        peak * 4,
        pod.run.syscalls,
        pod.big.taken,
        pod.forks,
        pod.execs,
        pod.clones,
        pod.signals,
        match &result {
            Err(e) if code > 128 => format!(": {e}"),
            _ => String::new(),
        }
    );
    pod.host.flush(&pod.run.out);
    let out = core::mem::take(&mut pod.run.out);
    Ok(sc::done(out, result, cpu / 10, code))
}

impl Pod<'_, '_> {
    /// Pod 里所有进程用掉的内存（页）：常驻的（不算借来的）+ 页表 + 答应了还没碰的
    fn mem_used(&self) -> u64 {
        self.procs
            .values()
            .filter_map(|p| p.p.as_ref())
            .map(|p| p.mem_pages() + p.lazy)
            .sum()
    }

    fn over_limit(&self, extra: u64) -> bool {
        self.limit > 0 && self.mem_used() + extra > self.limit
    }

    fn proc_cpu(&self, pid: u32) -> u64 {
        let dead = self.procs.get(&pid).map_or(0, |p| p.dead_cpu);
        dead + self
            .threads
            .values()
            .filter(|t| t.pid == pid)
            .map(|t| t.ut.cpu_us())
            .sum::<u64>()
    }

    fn main_loop(&mut self) -> End {
        let mut next_tick = 0;
        loop {
            if let Some(e) = self.end.take() {
                // 取消以后（SIGTERM 让进程结束了）：结果照旧报取消的原因，退出码是进程的
                return match &self.cancel {
                    Some((why, _)) => (Err(why.clone()), e.1),
                    None => e,
                };
            }
            // 取消：先给所有进程发 SIGTERM，宽限期到了还没结束就直接结束
            if let Some(why) = self.host.cancelled() {
                let now = crate::clock::millis();
                match &self.cancel {
                    None => {
                        let grace = self
                            .host
                            .cancel_grace_ms()
                            .unwrap_or(DEFAULT_GRACE_MS)
                            .min(30_000);
                        crate::println!(
                            "[proc] pid {}: {why}: SIGTERM to every process, {grace} ms grace period",
                            self.init
                        );
                        self.cancel = Some((why.clone(), now + grace));
                        let all: Vec<u32> = self.live_procs();
                        for k in all {
                            self.send_proc(k, SIGTERM);
                        }
                        if grace == 0 {
                            return (Err(why), 143);
                        }
                    }
                    Some((w, until)) if now >= *until => return (Err(w.clone()), 143),
                    _ => {}
                }
            }
            // 每个时间片至少拿一次锁：送出输出、看控制面的消息（CANCEL 等）
            let now = crate::clock::millis();
            if now >= next_tick {
                next_tick = now + sc::SLICE_MS;
                self.big.take();
                self.host.flush(&self.run.out);
                self.host.tick();
            }
            self.poll_blocked();
            if self.end.is_some() {
                continue;
            }
            let Some(tid) = self.pick() else {
                // 都挂着：放开大锁睡一会儿（最近的截止时刻，最多 50 ms：能叫醒它们的只有到点、
                // 信号和取消，和以前的 sleep 一样每 50 ms 看一眼控制面）
                let now = crate::clock::millis();
                let wake = self
                    .threads
                    .values()
                    .filter(|t| t.st == St::Blocked)
                    .filter_map(|t| t.w.deadline)
                    .min()
                    .unwrap_or(now + IDLE_MS);
                let ms = wake.saturating_sub(now).clamp(1, IDLE_MS);
                self.big.release();
                match self.run.spec.rt {
                    Some(_) => crate::sched::sleep_ms(ms),
                    None => crate::clock::delay_us(ms * 1000),
                }
                continue;
            };
            // 投递信号（可能结束这个进程，或者换上处理函数）
            if !self.deliver(tid) {
                continue;
            }
            let Some(t) = self.threads.get_mut(&tid) else {
                continue;
            };
            let Some(asp) = self
                .procs
                .get(&t.pid)
                .and_then(|p| p.p.as_ref())
                .map(|p| &p.asp)
            else {
                continue;
            };
            // 用户代码在节点 agent 的大锁外跑（并发模式）
            self.big.release();
            let before = t.ut.cpu_us();
            let trap = t.ut.enter(asp, sc::SLICE_MS);
            let used = t.ut.cpu_us().saturating_sub(before);
            t.vr += used.max(1) * 1024 / weight(t.nice);
            self.cpu_us += used;
            if trap == Trap::Preempt {
                crate::sched::preempt_point();
            }
            if self.cpu_us > self.budget_us {
                return (
                    Err(format!(
                        "CPU time limit exceeded: used {} ms of {} ms (process killed)",
                        self.cpu_us / 1000,
                        self.budget_us / 1000
                    )),
                    152,
                );
            }
            if trap != Trap::Preempt {
                self.peak = self.peak.max(self.mem_used());
            }
            match trap {
                Trap::Preempt => {}
                Trap::Syscall => {
                    self.run.syscalls += 1;
                    if self.run.syscalls % 256 == 0 {
                        self.big.take();
                        self.host.tick();
                    }
                    self.do_syscall(tid);
                    if self.run.overflow {
                        return (Err("output limit exceeded (process killed)".into()), 153);
                    }
                }
                Trap::Fault {
                    vector,
                    error,
                    cr2,
                    rip,
                } => self.fault(tid, vector, error, cr2, rip),
            }
        }
    }

    fn live_procs(&self) -> Vec<u32> {
        self.procs
            .iter()
            .filter(|(_, p)| p.status.is_none())
            .map(|(k, _)| *k)
            .collect()
    }

    /// 挑下一个能跑的线程：虚拟运行时间最小的
    fn pick(&self) -> Option<u32> {
        self.threads
            .iter()
            .filter(|(_, t)| t.st == St::Run)
            .min_by_key(|(k, t)| (t.vr, **k))
            .map(|(k, _)| *k)
    }

    fn min_vr(&self) -> u64 {
        self.threads
            .values()
            .filter(|t| t.st == St::Run)
            .map(|t| t.vr)
            .min()
            .unwrap_or(0)
    }

    /// 挂着的系统调用重试一遍；有要处理的信号时返回 -EINTR
    fn poll_blocked(&mut self) {
        let blocked: Vec<u32> = self
            .threads
            .iter()
            .filter(|(_, t)| t.st == St::Blocked)
            .map(|(k, _)| *k)
            .collect();
        for tid in blocked {
            if self.end.is_some() {
                return;
            }
            let Some(t) = self.threads.get(&tid) else {
                continue;
            };
            if self.interrupting(tid, t.pid) {
                let t = self.threads.get_mut(&tid).unwrap();
                t.ut.ctx.rax = (-EINTR) as u64;
                t.w = Wait::default();
                t.st = St::Run;
                continue;
            }
            self.do_syscall(tid);
        }
    }

    /// 线程有要处理的信号（有处理函数，或者默认动作是结束）：挂着的系统调用该被打断
    fn interrupting(&mut self, tid: u32, pid: u32) -> bool {
        let Some(t) = self.threads.get(&tid) else {
            return false;
        };
        let Some(pr) = self.procs.get_mut(&pid) else {
            return false;
        };
        let pend = (t.pending | pr.pending) & !(t.mask & !UNBLOCKABLE);
        if pend == 0 {
            return false;
        }
        // 会被忽略的信号先丢掉，不打断
        for s in 1..=NSIG as u32 {
            if pend & bit(s) == 0 {
                continue;
            }
            let a = pr.acts[s as usize - 1];
            if a.handler == SIG_IGN || (a.handler == SIG_DFL && default_ignored(s)) {
                pr.pending &= !bit(s);
                if let Some(t) = self.threads.get_mut(&tid) {
                    t.pending &= !bit(s);
                }
            } else {
                return true;
            }
        }
        false
    }

    // -------------------------------------------------------------- 信号

    /// 给进程发信号（进程里随便哪个不屏蔽它的线程处理）
    fn send_proc(&mut self, pid: u32, s: u32) -> bool {
        let Some(pr) = self.procs.get_mut(&pid) else {
            return false;
        };
        if pr.status.is_some() {
            return false;
        }
        if s != 0 {
            pr.pending |= bit(s);
        }
        true
    }

    /// 进用户态之前投递挂起的信号。返回 false 表示这个线程不跑了（进程结束了）
    fn deliver(&mut self, tid: u32) -> bool {
        loop {
            let Some(t) = self.threads.get(&tid) else {
                return false;
            };
            let pid = t.pid;
            let Some(pr) = self.procs.get(&pid) else {
                return false;
            };
            let pend = (t.pending | pr.pending) & !(t.mask & !UNBLOCKABLE);
            if pend == 0 {
                return true;
            }
            let s = pend.trailing_zeros() + 1;
            {
                let t = self.threads.get_mut(&tid).unwrap();
                t.pending &= !bit(s);
            }
            let pr = self.procs.get_mut(&pid).unwrap();
            pr.pending &= !bit(s);
            let a = pr.acts[s as usize - 1];
            if s == SIGKILL || (a.handler == SIG_DFL && !default_ignored(s)) {
                self.signals += 1;
                self.kill_process(pid, s as i32);
                return false;
            }
            if a.handler == SIG_IGN || a.handler == SIG_DFL {
                continue;
            }
            self.signals += 1;
            if !self.push_frame(tid, s, 0) {
                self.kill_process(pid, SIGSEGV as i32);
                return false;
            }
        }
    }

    /// 在用户栈上建信号帧，换到处理函数：`rdi` 信号号、`rsi` 出错地址（CPU 异常）、`rdx` 帧的地址。
    fn push_frame(&mut self, tid: u32, s: u32, addr: u64) -> bool {
        let t = self.threads.get_mut(&tid).unwrap();
        let pr = self.procs.get_mut(&t.pid).unwrap();
        let a = pr.acts[s as usize - 1];
        let p = pr.p.as_mut().unwrap();
        // 跳过 SysV 的 red zone（128 字节）；帧 16 字节对齐，下面放返回地址（restorer）：
        // 进处理函数时 rsp ≡ 8 (mod 16)，和普通的函数调用一样
        let f = (t.ut.ctx.rsp.wrapping_sub(128 + FRAME_SIZE)) & !15;
        let sp = f - 8;
        let mut frame = Vec::with_capacity(FRAME_SIZE as usize + 8);
        frame.extend_from_slice(&a.restorer.to_le_bytes());
        frame.extend_from_slice(&FRAME_MAGIC.to_le_bytes());
        frame.extend_from_slice(&t.mask.to_le_bytes());
        let c = &t.ut.ctx;
        for v in [
            c.rax, c.rbx, c.rcx, c.rdx, c.rsi, c.rdi, c.rbp, c.r8, c.r9, c.r10, c.r11, c.r12,
            c.r13, c.r14, c.r15, c.rip, c.rsp, c.rflags, c.error, c.cr2,
        ] {
            frame.extend_from_slice(&v.to_le_bytes());
        }
        frame.extend_from_slice(&t.ut.fx.0);
        if p.write_user(sp, &frame).is_err() {
            return false;
        }
        if a.flags & SA_NODEFER == 0 {
            t.mask |= bit(s);
        }
        t.mask |= a.mask & !UNBLOCKABLE;
        if a.flags & SA_RESETHAND != 0 {
            pr.acts[s as usize - 1] = Act::default();
        }
        let c = &mut t.ut.ctx;
        c.rsp = sp;
        c.rip = a.handler;
        c.rdi = s as u64;
        c.rsi = addr;
        c.rdx = f;
        // 处理函数开始时方向标志清零（SysV 的约定）
        c.rflags &= !0x400;
        true
    }

    /// sigreturn：从帧里恢复寄存器、x87/SSE 和掩码（处理函数 ret 到 restorer 以后 rsp 就是帧的地址）
    fn sigreturn(&mut self, tid: u32) -> R {
        let t = self.threads.get_mut(&tid).unwrap();
        let pr = self.procs.get_mut(&t.pid).unwrap();
        let p = pr.p.as_mut().unwrap();
        let f = t.ut.ctx.rsp;
        let Some(b) = p.read_user(f, FRAME_SIZE as usize) else {
            return R::Val(-EFAULT);
        };
        let w = |i: u64| u64::from_le_bytes(b[i as usize..i as usize + 8].try_into().unwrap());
        if w(0) != FRAME_MAGIC {
            return R::Val(-EINVAL);
        }
        t.mask = w(8) & !UNBLOCKABLE;
        let v: Vec<u64> = (0..20).map(|i| w(FRAME_CTX + i * 8)).collect();
        let c = &mut t.ut.ctx;
        (
            c.rax, c.rbx, c.rcx, c.rdx, c.rsi, c.rdi, c.rbp, c.r8, c.r9, c.r10, c.r11, c.r12,
            c.r13, c.r14, c.r15, c.rip, c.rsp, c.rflags,
        ) = (
            v[0], v[1], v[2], v[3], v[4], v[5], v[6], v[7], v[8], v[9], v[10], v[11], v[12], v[13],
            v[14], v[15], v[16], v[17],
        );
        t.ut.fx
            .0
            .copy_from_slice(&b[FRAME_FX as usize..FRAME_FX as usize + 512]);
        // MXCSR 的保留位不能置（fxrstor 会 #GP）
        let mxcsr = u32::from_le_bytes(t.ut.fx.0[24..28].try_into().unwrap()) & 0xFFFF;
        t.ut.fx.0[24..28].copy_from_slice(&mxcsr.to_le_bytes());
        R::NoRet
    }

    /// CPU 异常：能补的页补上；有处理函数的投递给它；不然按信号结束进程（1 号进程的话 Pod 就结束了，日志里写原因）
    fn fault(&mut self, tid: u32, vector: u64, error: u64, cr2: u64, rip: u64) {
        let Some(pid) = self.threads.get(&tid).map(|t| t.pid) else {
            return;
        };
        if vector == 14 {
            let fixed = self.procs.get_mut(&pid).unwrap().mem().fault(cr2, error);
            if fixed {
                if self.over_limit(0) {
                    self.end = Some((
                        Err(format!(
                            "memory limit exceeded (OOMKilled): the pod's processes use more than {} KiB",
                            self.limit * 4
                        )),
                        137,
                    ));
                }
                return;
            }
        }
        let (what, sig) = sc::describe_fault(vector, error, cr2);
        let s = sig as u32;
        let t = self.threads.get(&tid).unwrap();
        let pr = self.procs.get(&pid).unwrap();
        let a = pr.acts[s as usize - 1];
        if a.handler > SIG_IGN && t.mask & bit(s) == 0 {
            self.signals += 1;
            if self.push_frame(tid, s, if vector == 14 { cr2 } else { rip }) {
                return;
            }
        }
        let msg = format!("process {pid} killed: {what} at rip={rip:#x}");
        if pid == self.init {
            self.end = Some((Err(msg), 128 + sig));
            return;
        }
        crate::println!("[proc] {msg}");
        self.kill_process(pid, sig);
    }

    /// 结束一个进程（`status` 是 wait 状态：`码 << 8` 或者信号号）：线程全部去掉、内存和描述符放掉，
    /// 子进程过继给 1 号进程，父进程收到 SIGCHLD。1 号进程结束时 Pod 结束。
    fn exit_process(&mut self, pid: u32, status: i32) {
        let tids: Vec<u32> = self
            .threads
            .iter()
            .filter(|(_, t)| t.pid == pid)
            .map(|(k, _)| *k)
            .collect();
        let mut cpu = 0;
        for k in tids {
            if let Some(t) = self.threads.remove(&k) {
                cpu += t.ut.cpu_us();
            }
        }
        let init = self.init;
        let Some(pr) = self.procs.get_mut(&pid) else {
            return;
        };
        if pr.status.is_some() {
            return;
        }
        pr.dead_cpu += cpu;
        pr.status = Some(status);
        pr.fds.clear();
        pr.p = None;
        let ppid = pr.ppid;
        for c in self.procs.values_mut() {
            if c.ppid == pid {
                c.ppid = init;
            }
        }
        if pid == init {
            let (code, r) = if status & 0x7f == 0 {
                let c = (status >> 8) & 0xff;
                (
                    c,
                    if c == 0 {
                        Ok(())
                    } else {
                        Err(format!("process exited with code {c}"))
                    },
                )
            } else {
                let s = status & 0x7f;
                (128 + s, Err(format!("process {pid} killed by signal {s}")))
            };
            if self.end.is_none() {
                self.end = Some((r, code));
            }
            return;
        }
        // 父进程忽略 SIGCHLD 时不留僵尸（和 Linux 一样）
        if let Some(pp) = self.procs.get_mut(&ppid) {
            if pp.acts[SIGCHLD as usize - 1].handler == SIG_IGN {
                self.procs.remove(&pid);
            } else {
                pp.pending |= bit(SIGCHLD);
            }
        }
    }

    fn kill_process(&mut self, pid: u32, sig: i32) {
        self.exit_process(pid, sig & 0x7f);
    }

    // -------------------------------------------------------------- 系统调用

    fn do_syscall(&mut self, tid: u32) {
        let Some(t) = self.threads.get(&tid) else {
            return;
        };
        let c = &t.ut.ctx;
        let n = c.rax;
        let x = [c.rdi, c.rsi, c.rdx, c.r10, c.r8, c.r9];
        let pid = t.pid;
        if self.needs_lock(tid, pid, n, x[0]) {
            self.big.take();
        }
        let r = self.sys(tid, pid, n, x);
        let Some(t) = self.threads.get_mut(&tid) else {
            return;
        };
        match r {
            R::Val(v) => {
                t.ut.ctx.rax = v as u64;
                t.w = Wait::default();
                t.st = St::Run;
            }
            R::Block(deadline) => {
                t.w.deadline = deadline;
                t.st = St::Blocked;
            }
            R::NoRet => {
                t.w = Wait::default();
                t.st = St::Run;
            }
            R::Gone => {}
        }
    }

    /// 要不要拿节点 agent 的大锁：工具、标准输入、VFS、控制面的卷、exec、睡眠和让出要；只碰 Pod 自己的
    /// （进程、线程、信号、管道、日志、内存、时钟）不要
    fn needs_lock(&self, tid: u32, pid: u32, n: u64, a: u64) -> bool {
        match n {
            // sleep 只有第一次（送出输出）要锁，挂着重试时不要
            4 => self
                .threads
                .get(&tid)
                .is_none_or(|t| t.w.deadline.is_none()),
            0 | 5 | 6 | 8 | 9 | 10 | 19 | 21..=30 | 32 | 34 | 36..=43 | 228 | 229 | 309 => false,
            1 | 2 | 33 | 35 => {
                let Some(fd) = self.procs.get(&pid).and_then(|p| p.fds.get(&(a as i32))) else {
                    return false;
                };
                let k = &fd.f.borrow().kind;
                !matches!(k, Kind::Log | Kind::PipeR(_) | Kind::PipeW(_))
            }
            _ => true,
        }
    }

    fn sys(&mut self, tid: u32, pid: u32, n: u64, x: [u64; 6]) -> R {
        let [a, b, d, e, _f, _g] = x;
        match n {
            0 => {
                self.exit_process(pid, ((a as i32) & 0xff) << 8);
                R::Gone
            }
            1 => self.write(tid, pid, a as i32, b, d),
            2 => self.read(tid, pid, a as i32, b, d),
            3 => {
                self.host.flush(&self.run.out);
                self.host.tick();
                // 排到同一个 Pod 里别的能跑的线程后面，再让出 CPU（放开大锁）
                let max = self
                    .threads
                    .values()
                    .filter(|t| t.st == St::Run)
                    .map(|t| t.vr)
                    .max()
                    .unwrap_or(0);
                if let Some(t) = self.threads.get_mut(&tid) {
                    t.vr = t.vr.max(max) + 1;
                }
                if let Some(rt) = self.run.spec.rt {
                    rt.unlock();
                    crate::sched::yield_now();
                    rt.lock();
                }
                R::Val(0)
            }
            4 => {
                if self
                    .threads
                    .get(&tid)
                    .is_some_and(|t| t.w.deadline.is_none())
                {
                    self.host.flush(&self.run.out);
                }
                let dl = self.deadline(tid, a.min(3_600_000));
                if crate::clock::millis() >= dl {
                    R::Val(0)
                } else {
                    R::Block(Some(dl))
                }
            }
            6 => match a {
                0 => R::Val(crate::clock::millis() as i64),
                1 => R::Val(crate::rtc::unix_now() as i64),
                2 => R::Val(self.proc_cpu(pid) as i64),
                _ => R::Val(-EINVAL),
            },
            5 | 7..=18 => {
                let before = self.mem_used();
                let pr = self.procs.get_mut(&pid).unwrap();
                let p = pr.p.as_mut().unwrap();
                // grow：按整个 Pod 的上限查
                if n == 5 && self.limit > 0 && before + a.div_ceil(4096) > self.limit {
                    return R::Val(-ENOMEM);
                }
                R::Val(sc::old_sys(p, &mut self.run, self.host, n, x))
            }
            19 => self.fork(tid, pid),
            20 => self.exec(tid, pid, x),
            21 => self.wait(tid, pid, a as i64, b, d),
            22 => self.clone(tid, pid, a, b, d, e),
            23 => {
                let others = self
                    .threads
                    .iter()
                    .any(|(k, t)| t.pid == pid && *k != tid && !matches!(t.st, St::Done(_)));
                if !others {
                    self.exit_process(pid, ((a as i32) & 0xff) << 8);
                    return R::Gone;
                }
                let t = self.threads.get_mut(&tid).unwrap();
                t.st = St::Done(a as i32);
                R::Gone
            }
            24 => {
                let target = a as u32;
                if target == tid {
                    return R::Val(-EDEADLK);
                }
                match self.threads.get(&target) {
                    Some(t) if t.pid == pid => match t.st {
                        St::Done(c) => {
                            let t = self.threads.remove(&target).unwrap();
                            if let Some(pr) = self.procs.get_mut(&pid) {
                                pr.dead_cpu += t.ut.cpu_us();
                            }
                            R::Val(c as i64)
                        }
                        _ => R::Block(None),
                    },
                    _ => R::Val(-ESRCH),
                }
            }
            25 => {
                let t = self.threads.get_mut(&tid).unwrap();
                match a {
                    0 => R::Val(t.ut.fs_base as i64),
                    1 if crate::entry::canonical(b) && b < crate::paging::USER_TOP => {
                        t.ut.fs_base = b;
                        R::Val(0)
                    }
                    _ => R::Val(-EINVAL),
                }
            }
            26 => self.kill(pid, a as i64, b),
            27 => {
                let s = a as usize;
                if s == 0 || s > NSIG || s == SIGKILL as usize || s == SIGSTOP as usize {
                    return R::Val(-EINVAL);
                }
                let pr = self.procs.get_mut(&pid).unwrap();
                let old = pr.acts[s - 1].handler;
                pr.acts[s - 1] = Act {
                    handler: b,
                    restorer: d,
                    mask: e & !UNBLOCKABLE,
                    flags: x[4],
                };
                // 改成忽略：已经挂着的这个信号丢掉
                if b == SIG_IGN || (b == SIG_DFL && default_ignored(s as u32)) {
                    pr.pending &= !bit(s as u32);
                }
                R::Val(old as i64)
            }
            28 => self.sigreturn(tid),
            29 => {
                let t = self.threads.get_mut(&tid).unwrap();
                let old = t.mask;
                let set = b & !UNBLOCKABLE;
                match a {
                    0 => t.mask |= set,
                    1 => t.mask &= !set,
                    2 => t.mask = set,
                    3 => {}
                    _ => return R::Val(-EINVAL),
                }
                R::Val(old as i64)
            }
            30 => self.pipe(pid, a, b),
            31 => self.open(pid, a, b, d, e),
            32 => {
                let pr = self.procs.get_mut(&pid).unwrap();
                match pr.fds.remove(&(a as i32)) {
                    Some(_) => R::Val(0),
                    None => R::Val(-EBADF),
                }
            }
            33 => self.lseek(pid, a as i32, b as i64, d),
            34 => {
                let pr = self.procs.get_mut(&pid).unwrap();
                let Some(fd) = pr.fds.get(&(a as i32)).cloned() else {
                    return R::Val(-EBADF);
                };
                let to = if b as i64 == -1 {
                    match (0..MAX_FDS).find(|k| !pr.fds.contains_key(k)) {
                        Some(k) => k,
                        None => return R::Val(-EMFILE),
                    }
                } else if (b as i64) < 0 || b as i64 >= MAX_FDS as i64 {
                    return R::Val(-EBADF);
                } else {
                    b as i32
                };
                pr.fds.insert(
                    to,
                    Fd {
                        f: fd.f,
                        cloexec: false,
                    },
                );
                R::Val(to as i64)
            }
            35 => self.fstat(pid, a as i32, b),
            36 => R::Val(self.procs.get(&pid).map_or(0, |p| p.ppid) as i64),
            37 => {
                // nice(线程号 0=自己, 值, 0 读 / 1 设) → 20 + nice
                let target = if a == 0 { tid } else { a as u32 };
                let root = self
                    .procs
                    .get(&pid)
                    .and_then(|p| p.p.as_ref())
                    .map_or(false, |p| p.uid == 0);
                let Some(t) = self.threads.get_mut(&target) else {
                    return R::Val(-ESRCH);
                };
                if t.pid != pid {
                    return R::Val(-ESRCH);
                }
                if d == 1 {
                    let v = (b as i64).clamp(-20, 19) as i32;
                    // 调高优先级（nice 变小）要 root
                    if v < t.nice && !root {
                        return R::Val(-EPERM);
                    }
                    t.nice = v;
                }
                R::Val(20 + t.nice as i64)
            }
            38 => R::Val(tid as i64),
            39 => self.futex_wait(tid, pid, a, b, d),
            40 => {
                let mut k = 0;
                for t in self.threads.values_mut() {
                    if k >= b.max(1) {
                        break;
                    }
                    if t.pid == pid && t.st == St::Blocked && t.w.futex == Some(a) && !t.w.woken {
                        t.w.woken = true;
                        k += 1;
                    }
                }
                R::Val(k as i64)
            }
            // pause：等一个信号（投递时被打断，返回 -EINTR）
            41 => R::Block(None),
            42 => {
                let t = self.threads.get(&tid).unwrap();
                let pr = self.procs.get(&pid).unwrap();
                R::Val(((t.pending | pr.pending) & t.mask) as i64)
            }
            43 => {
                let s = b as u32;
                if s as usize > NSIG {
                    return R::Val(-EINVAL);
                }
                match self.threads.get_mut(&(a as u32)) {
                    Some(t) if t.pid == pid && !matches!(t.st, St::Done(_)) => {
                        if s != 0 {
                            t.pending |= bit(s);
                        }
                        R::Val(0)
                    }
                    _ => R::Val(-ESRCH),
                }
            }
            // fsync(fd)：节点磁盘的 akfs 是回写缓存，写下去的数据马上看得到，落盘要等 fsync、
            // sync、5 秒的回写线程、卸载或关机；这里把这个文件的脏页写回（一个带日志的事务）
            44 => {
                let Some(fd) = self.procs.get(&pid).and_then(|p| p.fds.get(&(a as i32))) else {
                    return R::Val(-EBADF);
                };
                let f = fd.f.borrow();
                match &f.kind {
                    Kind::Disk { full, cred, .. } => match crate::vfs::fsync(full, *cred) {
                        Ok(()) => R::Val(0),
                        Err(e) => R::Val(sc::errno(&e)),
                    },
                    // 控制面的卷关闭时整个写回去，这里没有要落盘的
                    Kind::Remote { .. } => R::Val(0),
                    Kind::Stdin | Kind::Log | Kind::PipeR(_) | Kind::PipeW(_) => R::Val(-EINVAL),
                }
            }
            // clock_gettime / clock_getres（Linux 的编号：vDSO 算不了的时钟走这里）
            228 => {
                let ns = match a {
                    0 | 5 => crate::clock::unix_nanos(),
                    1 | 4 | 6 | 7 => crate::clock::nanos(),
                    2 => self.proc_cpu(pid) * 1000,
                    3 => self.threads.get(&tid).map_or(0, |t| t.ut.cpu_us()) * 1000,
                    _ => return R::Val(-EINVAL),
                };
                let mut ts = [0u8; 16];
                ts[..8].copy_from_slice(&(ns / 1_000_000_000).to_le_bytes());
                ts[8..].copy_from_slice(&(ns % 1_000_000_000).to_le_bytes());
                self.put(pid, b, &ts)
            }
            229 => {
                if b == 0 {
                    return R::Val(0);
                }
                let mut ts = [0u8; 16];
                ts[8..].copy_from_slice(&1u64.to_le_bytes());
                self.put(pid, b, &ts)
            }
            309 => {
                let cpu = crate::sched::this_cpu() as u32;
                if a != 0 {
                    if let R::Val(e) = self.put(pid, a, &cpu.to_le_bytes()) {
                        if e < 0 {
                            return R::Val(e);
                        }
                    }
                }
                R::Val(0)
            }
            _ => R::Val(-ENOSYS),
        }
    }

    fn put(&mut self, pid: u32, va: u64, data: &[u8]) -> R {
        let p = self.procs.get_mut(&pid).unwrap().mem();
        match p.write_user(va, data) {
            Ok(()) => R::Val(0),
            Err(()) => R::Val(-EFAULT),
        }
    }

    /// 挂起的系统调用的截止时刻：第一次调用时定下来，重试时沿用
    fn deadline(&mut self, tid: u32, ms: u64) -> u64 {
        let t = self.threads.get_mut(&tid).unwrap();
        *t.w.deadline.get_or_insert(crate::clock::millis() + ms)
    }

    fn fork(&mut self, tid: u32, pid: u32) -> R {
        if self.threads.len() >= MAX_THREADS {
            return R::Val(-EAGAIN);
        }
        let pr = self.procs.get_mut(&pid).unwrap();
        let Some(child) = pr.mem().fork() else {
            return R::Val(-ENOMEM);
        };
        let cpid = child.pid;
        let c = Proc {
            p: Some(child),
            ppid: pid,
            fds: pr.fds.clone(),
            acts: pr.acts,
            pending: 0,
            env: pr.env.clone(),
            name: pr.name.clone(),
            status: None,
            dead_cpu: 0,
        };
        self.procs.insert(cpid, c);
        if self.over_limit(0) {
            self.procs.remove(&cpid);
            return R::Val(-ENOMEM);
        }
        let t = self.threads.get(&tid).unwrap();
        let mut ut = t.ut.copy();
        ut.ctx.rax = 0;
        let nt = Thr {
            pid: cpid,
            ut,
            st: St::Run,
            w: Wait::default(),
            mask: t.mask,
            pending: 0,
            vr: t.vr,
            nice: t.nice,
        };
        self.threads.insert(cpid, nt);
        self.forks += 1;
        R::Val(cpid as i64)
    }

    fn clone(&mut self, tid: u32, pid: u32, entry: u64, stack: u64, arg: u64, tls: u64) -> R {
        if self.threads.len() >= MAX_THREADS {
            return R::Val(-EAGAIN);
        }
        let limit_hit = self.over_limit(1);
        let pr = self.procs.get_mut(&pid).unwrap();
        let p = pr.mem();
        let fs = if tls != 0 {
            tls
        } else {
            if limit_hit {
                return R::Val(-ENOMEM);
            }
            match p.new_tls() {
                Ok(v) => v,
                Err(()) => return R::Val(-ENOMEM),
            }
        };
        // 入口像被调用的函数：栈 16 字节对齐再放一个 0 当返回地址（线程函数返回时缺页在 0，运行库的入口调 thread_exit）
        let sp = (stack & !15) - 8;
        if p.write_user(sp, &0u64.to_le_bytes()).is_err() {
            return R::Val(-EFAULT);
        }
        let ntid = crate::process::next_pid();
        let mut ut = UThread::new();
        ut.ctx.rip = entry;
        ut.ctx.rsp = sp;
        ut.ctx.rdi = arg;
        ut.ctx.rflags = 0x202;
        ut.fs_base = fs;
        let me = self.threads.get(&tid).unwrap();
        let (mask, nice) = (me.mask, me.nice);
        let vr = self.min_vr();
        self.threads.insert(
            ntid,
            Thr {
                pid,
                ut,
                st: St::Run,
                w: Wait::default(),
                mask,
                pending: 0,
                vr,
                nice,
            },
        );
        self.clones += 1;
        R::Val(ntid as i64)
    }

    fn wait(&mut self, _tid: u32, pid: u32, want: i64, status: u64, flags: u64) -> R {
        let kids: Vec<(u32, Option<i32>)> = self
            .procs
            .iter()
            .filter(|(k, c)| c.ppid == pid && (want <= 0 || **k as i64 == want))
            .map(|(k, c)| (*k, c.status))
            .collect();
        if kids.is_empty() {
            return R::Val(-ECHILD);
        }
        if let Some(&(k, Some(st))) = kids.iter().find(|(_, s)| s.is_some()) {
            if status != 0 {
                if let R::Val(e) = self.put(pid, status, &st.to_le_bytes()) {
                    if e < 0 {
                        return R::Val(e);
                    }
                }
            }
            let c = self.procs.remove(&k).unwrap();
            if let Some(pr) = self.procs.get_mut(&pid) {
                pr.dead_cpu += c.dead_cpu;
            }
            return R::Val(k as i64);
        }
        if flags & WNOHANG != 0 {
            return R::Val(0);
        }
        R::Block(None)
    }

    fn kill(&mut self, me: u32, target: i64, s: u64) -> R {
        let s = s as u32;
        if s as usize > NSIG {
            return R::Val(-EINVAL);
        }
        let list: Vec<u32> = match target {
            t if t > 0 => {
                if !self
                    .procs
                    .get(&(t as u32))
                    .is_some_and(|p| p.status.is_none())
                {
                    return R::Val(-ESRCH);
                }
                vec![t as u32]
            }
            // 0：整个 Pod（相当于进程组），-1：Pod 里除了自己以外的所有进程
            0 => self.live_procs(),
            -1 => self.live_procs().into_iter().filter(|k| *k != me).collect(),
            _ => return R::Val(-ESRCH),
        };
        for k in list {
            self.send_proc(k, s);
        }
        R::Val(0)
    }

    fn futex_wait(&mut self, tid: u32, pid: u32, addr: u64, val: u64, ms: u64) -> R {
        let t = self.threads.get(&tid).unwrap();
        if t.w.futex == Some(addr) {
            // 重试：只看有没有被叫醒、超时了没有
            if t.w.woken {
                return R::Val(0);
            }
            if t.w.deadline.is_some_and(|d| crate::clock::millis() >= d) {
                return R::Val(-ETIMEDOUT);
            }
            return R::Block(t.w.deadline);
        }
        if addr % 4 != 0 {
            return R::Val(-EINVAL);
        }
        let p = self.procs.get_mut(&pid).unwrap().mem();
        let Some(b) = p.read_user(addr, 4) else {
            return R::Val(-EFAULT);
        };
        if u32::from_le_bytes(b.try_into().unwrap()) != val as u32 {
            return R::Val(-EAGAIN);
        }
        let dl = (ms > 0).then(|| crate::clock::millis() + ms);
        let t = self.threads.get_mut(&tid).unwrap();
        t.w.futex = Some(addr);
        t.w.woken = false;
        R::Block(dl)
    }

    // -------------------------------------------------------------- exec

    /// 按 `binary` 一样的规则读程序：节点磁盘上的卷直接读、控制面的卷经 file 工具（可以是 base64）
    fn load_program(&mut self, pid: u32, path: &str) -> Result<Vec<u8>, i64> {
        let path = sc::clean(path)?;
        let p = self.procs.get(&pid).unwrap().p.as_ref().unwrap();
        let cred = Cred {
            uid: p.uid,
            gid: p.gid,
        };
        if let Some((full, _)) = sc::local_path(self.run.spec.mounts, &path) {
            let st = crate::vfs::stat(&full, cred).map_err(|e| sc::errno(&e).abs())?;
            if st.is_dir() {
                return Err(EISDIR);
            }
            if st.size > 64 << 20 {
                return Err(ENOMEM);
            }
            let b = crate::vfs::read_at(&full, 0, st.size as usize, cred)
                .map_err(|e| sc::errno(&e).abs())?;
            return ak_agent::decode_binary(&b).map_err(|_| ENOEXEC);
        }
        let s = sc::via_tool(self.host, Tool::FileGet, vec![path])?.unwrap_or_default();
        ak_agent::decode_binary(s.as_bytes()).map_err(|_| ENOEXEC)
    }

    fn exec(&mut self, tid: u32, pid: u32, x: [u64; 6]) -> R {
        let [pa, pl, aa, al, ea, el] = x;
        let pr = self.procs.get_mut(&pid).unwrap();
        let p = pr.mem();
        let path = match sc::user_str(p, pa, pl) {
            Ok(s) => s,
            Err(e) => return R::Val(-e),
        };
        let list = |p: &mut Process, a: u64, l: u64| -> Result<Vec<String>, i64> {
            if l == 0 {
                return Ok(Vec::new());
            }
            if l > 64 * 1024 {
                return Err(EINVAL);
            }
            let b = p.read_user(a, l as usize).ok_or(EFAULT)?;
            Ok(b.split(|c| *c == 0)
                .map(|s| String::from_utf8_lossy(s).into_owned())
                .collect())
        };
        let mut argv = match list(p, aa, al) {
            Ok(v) => v,
            Err(e) => return R::Val(-e),
        };
        let envp = if el == u64::MAX {
            pr.env.clone()
        } else {
            match list(pr.mem(), ea, el) {
                Ok(v) => v,
                Err(e) => return R::Val(-e),
            }
        };
        let elf = match self.load_program(pid, &path) {
            Ok(b) => b,
            Err(e) => return R::Val(-e),
        };
        if argv.is_empty() {
            argv.push(path.clone());
        }
        let av: Vec<&str> = argv.iter().map(String::as_str).collect();
        let ev: Vec<&str> = envp.iter().map(String::as_str).collect();
        let mut np = match Process::spawn(&elf, &av, &ev, 0) {
            Ok(p) => p,
            Err(SpawnErr::Bad(_)) => return R::Val(-ENOEXEC),
            Err(_) => return R::Val(-ENOMEM),
        };
        // 新映像换上去之前查上限（旧的地址空间那时就放掉了）
        let old = self.procs.get(&pid).unwrap().p.as_ref().unwrap();
        if self.limit > 0
            && self.mem_used() - (old.mem_pages() + old.lazy) + np.mem_pages() + np.lazy
                > self.limit
        {
            return R::Val(-ENOMEM);
        }
        np.pid = pid;
        np.uid = old.uid;
        np.gid = old.gid;
        np.mem_limit = 0;
        // 这个进程别的线程结束
        let others: Vec<u32> = self
            .threads
            .iter()
            .filter(|(k, t)| t.pid == pid && **k != tid)
            .map(|(k, _)| *k)
            .collect();
        let mut dead = 0;
        for k in others {
            if let Some(t) = self.threads.remove(&k) {
                dead += t.ut.cpu_us();
            }
        }
        let pr = self.procs.get_mut(&pid).unwrap();
        pr.dead_cpu += dead;
        pr.fds.retain(|_, f| !f.cloexec);
        for a in pr.acts.iter_mut() {
            if a.handler > SIG_IGN {
                *a = Act::default();
            }
        }
        pr.env = envp;
        pr.name = path;
        let t = self.threads.get_mut(&tid).unwrap();
        *t.ut.ctx = (*np.ctx).clone();
        *t.ut.fx = (*crate::process::Fx::initial()).clone();
        t.ut.fs_base = np.fs_base;
        t.ut.gs_base = 0;
        pr.p = Some(np);
        self.execs += 1;
        R::NoRet
    }

    // -------------------------------------------------------------- 描述符

    fn fd(&self, pid: u32, fd: i32) -> Option<Rc<RefCell<OFile>>> {
        self.procs.get(&pid)?.fds.get(&fd).map(|f| f.f.clone())
    }

    fn new_fd(&mut self, pid: u32, f: Rc<RefCell<OFile>>, cloexec: bool) -> Result<i32, i64> {
        let pr = self.procs.get_mut(&pid).unwrap();
        let k = (0..MAX_FDS)
            .find(|k| !pr.fds.contains_key(k))
            .ok_or(EMFILE)?;
        pr.fds.insert(k, Fd { f, cloexec });
        Ok(k)
    }

    fn pipe(&mut self, pid: u32, out: u64, flags: u64) -> R {
        let pipe = Rc::new(RefCell::new(Pipe {
            buf: VecDeque::new(),
            readers: 0,
            writers: 0,
        }));
        let cloexec = flags & O_CLOEXEC != 0;
        let r = OFile::new(Kind::PipeR(pipe.clone()), 0);
        let w = OFile::new(Kind::PipeW(pipe), O_WRONLY);
        let Ok(rf) = self.new_fd(pid, r, cloexec) else {
            return R::Val(-EMFILE);
        };
        let Ok(wf) = self.new_fd(pid, w, cloexec) else {
            self.procs.get_mut(&pid).unwrap().fds.remove(&rf);
            return R::Val(-EMFILE);
        };
        let mut b = [0u8; 8];
        b[..4].copy_from_slice(&rf.to_le_bytes());
        b[4..].copy_from_slice(&wf.to_le_bytes());
        match self.put(pid, out, &b) {
            R::Val(0) => R::Val(0),
            r => {
                let pr = self.procs.get_mut(&pid).unwrap();
                pr.fds.remove(&rf);
                pr.fds.remove(&wf);
                r
            }
        }
    }

    fn open(&mut self, pid: u32, pa: u64, pl: u64, flags: u64, mode: u64) -> R {
        let pr = self.procs.get_mut(&pid).unwrap();
        let p = pr.mem();
        let cred = Cred {
            uid: p.uid,
            gid: p.gid,
        };
        let path = match sc::user_str(p, pa, pl).and_then(|s| sc::clean(&s)) {
            Ok(s) => s,
            Err(e) => return R::Val(-e),
        };
        let writes = flags & (O_WRONLY | O_RDWR) != 0;
        let fsflags = flags as u32 & (O_CREATE | O_TRUNC);
        let kind = if let Some((full, ro)) = sc::local_path(self.run.spec.mounts, &path) {
            if (writes || fsflags != 0) && ro {
                return R::Val(-EROFS);
            }
            if fsflags != 0 {
                if let Err(e) =
                    crate::vfs::write_at(&full, 0, &[], fsflags, (mode as u32) & 0o7777, cred)
                {
                    return R::Val(sc::errno(&e));
                }
            }
            let st = match crate::vfs::stat(&full, cred) {
                Ok(s) => s,
                Err(e) => return R::Val(sc::errno(&e)),
            };
            if st.is_dir() && writes {
                return R::Val(-EISDIR);
            }
            Kind::Disk {
                full,
                cred,
                ro,
                dir: st.is_dir(),
            }
        } else {
            // 控制面的卷：整个读进来（截断的不读）
            let data = if flags & O_TRUNC as u64 != 0 {
                Vec::new()
            } else {
                match sc::via_tool(self.host, Tool::FileGet, vec![path.clone()]) {
                    Ok(v) => v.unwrap_or_default().into_bytes(),
                    Err(e) if e == ENOENT && flags & O_CREATE as u64 != 0 => Vec::new(),
                    Err(e) => return R::Val(-e),
                }
            };
            Kind::Remote { path, data }
        };
        let f = OFile::new(kind, flags & (O_WRONLY | O_RDWR | O_APPEND as u64));
        // 截断 / 创建控制面上的文件：马上写回（空的）
        if writes && flags & (O_TRUNC | O_CREATE) as u64 != 0 {
            let r = self.flush_remote(&f);
            if r < 0 {
                return R::Val(r);
            }
        }
        match self.new_fd(pid, f, flags & O_CLOEXEC != 0) {
            Ok(k) => R::Val(k as i64),
            Err(e) => R::Val(-e),
        }
    }

    fn flush_remote(&mut self, f: &Rc<RefCell<OFile>>) -> i64 {
        let of = f.borrow();
        if let Kind::Remote { path, data } = &of.kind {
            let Ok(s) = String::from_utf8(data.clone()) else {
                return -EINVAL;
            };
            if let Err(e) = sc::via_tool(self.host, Tool::FilePut, vec![path.clone(), s]) {
                return -e;
            }
        }
        0
    }

    fn write(&mut self, _tid: u32, pid: u32, fd: i32, buf: u64, len: u64) -> R {
        let Some(f) = self.fd(pid, fd) else {
            return R::Val(-EBADF);
        };
        if !f.borrow().can_write() {
            return R::Val(-EBADF);
        }
        let p = self.procs.get_mut(&pid).unwrap().mem();
        let Some(bytes) = p.read_user(buf, len.min(1 << 20) as usize) else {
            return R::Val(-EFAULT);
        };
        let mut guard = f.borrow_mut();
        let of = &mut *guard;
        let off = of.off;
        let append = of.flags & O_APPEND as u64 != 0;
        match &mut of.kind {
            Kind::Log => {
                let bytes = &bytes[..bytes.len().min(64 * 1024)];
                if self.run.out.len() + bytes.len() > self.run.spec.max_out {
                    self.run.overflow = true;
                }
                self.run.out.push_str(&String::from_utf8_lossy(bytes));
                R::Val(bytes.len() as i64)
            }
            Kind::PipeW(pp) => {
                let mut pp = pp.borrow_mut();
                if pp.readers == 0 {
                    drop(pp);
                    drop(guard);
                    self.send_proc(pid, SIGPIPE);
                    return R::Val(-EPIPE);
                }
                let room = PIPE_CAP - pp.buf.len();
                if room == 0 {
                    return R::Block(None);
                }
                let k = room.min(bytes.len());
                pp.buf.extend(&bytes[..k]);
                R::Val(k as i64)
            }
            Kind::Disk {
                full,
                cred,
                ro,
                dir,
            } => {
                if *ro {
                    return R::Val(-EROFS);
                }
                if *dir {
                    return R::Val(-EISDIR);
                }
                let (at, fl) = if append { (0, O_APPEND) } else { (off, 0) };
                match crate::vfs::write_at(full, at, &bytes, fl, 0o644, *cred) {
                    Ok(n) => {
                        let n = n as u64;
                        of.off = if append {
                            crate::vfs::stat(full, *cred)
                                .map(|s| s.size)
                                .unwrap_or(off + n)
                        } else {
                            off + n
                        };
                        R::Val(n as i64)
                    }
                    Err(e) => R::Val(sc::errno(&e)),
                }
            }
            Kind::Remote { data, .. } => {
                let at = if append { data.len() } else { off as usize };
                if data.len() < at {
                    data.resize(at, 0);
                }
                let end = at + bytes.len();
                if data.len() < end {
                    data.resize(end, 0);
                }
                data[at..end].copy_from_slice(&bytes);
                of.off = end as u64;
                drop(guard);
                let r = self.flush_remote(&f);
                if r < 0 {
                    return R::Val(r);
                }
                R::Val(bytes.len() as i64)
            }
            Kind::Stdin | Kind::PipeR(_) => R::Val(-EBADF),
        }
    }

    fn read(&mut self, _tid: u32, pid: u32, fd: i32, buf: u64, len: u64) -> R {
        let Some(f) = self.fd(pid, fd) else {
            return R::Val(-EBADF);
        };
        if !f.borrow().can_read() {
            return R::Val(-EBADF);
        }
        let len = len.min(1 << 20) as usize;
        let data: Vec<u8> = {
            let mut guard = f.borrow_mut();
            let of = &mut *guard;
            let off = of.off;
            match &mut of.kind {
                Kind::Stdin => {
                    if self.run.stdin.is_empty() && !self.run.stdin_eof {
                        self.host.flush(&self.run.out);
                        match self.host.call(Tool::Stdin, Vec::new()) {
                            Ok(Some(v)) => {
                                let s = v.to_string();
                                if s.is_empty() {
                                    self.run.stdin_eof = true;
                                }
                                self.run.stdin.extend_from_slice(s.as_bytes());
                            }
                            Ok(None) => self.run.stdin_eof = true,
                            Err(m) => {
                                drop(guard);
                                self.end = Some((Err(m), 143));
                                return R::Gone;
                            }
                        }
                    }
                    let k = self.run.stdin.len().min(len);
                    self.run.stdin.drain(..k).collect()
                }
                Kind::Log => return R::Val(-EBADF),
                Kind::PipeW(_) => return R::Val(-EBADF),
                Kind::PipeR(pp) => {
                    let mut pp = pp.borrow_mut();
                    if pp.buf.is_empty() {
                        if pp.writers == 0 {
                            Vec::new()
                        } else {
                            return R::Block(None);
                        }
                    } else {
                        let k = pp.buf.len().min(len);
                        pp.buf.drain(..k).collect()
                    }
                }
                Kind::Disk {
                    full, cred, dir, ..
                } => {
                    if *dir {
                        return R::Val(-EISDIR);
                    }
                    match crate::vfs::read_at(full, off, len, *cred) {
                        Ok(d) => {
                            of.off += d.len() as u64;
                            d
                        }
                        Err(e) => return R::Val(sc::errno(&e)),
                    }
                }
                Kind::Remote { data, .. } => {
                    let st = (off as usize).min(data.len());
                    let k = (data.len() - st).min(len);
                    let d = data[st..st + k].to_vec();
                    of.off += k as u64;
                    d
                }
            }
        };
        let p = self.procs.get_mut(&pid).unwrap().mem();
        match p.write_user(buf, &data) {
            Ok(()) => R::Val(data.len() as i64),
            Err(()) => R::Val(-EFAULT),
        }
    }

    fn lseek(&mut self, pid: u32, fd: i32, off: i64, whence: u64) -> R {
        let Some(f) = self.fd(pid, fd) else {
            return R::Val(-EBADF);
        };
        let mut guard = f.borrow_mut();
        let of = &mut *guard;
        let size = match &of.kind {
            Kind::Disk { full, cred, .. } => match crate::vfs::stat(full, *cred) {
                Ok(s) => s.size as i64,
                Err(e) => return R::Val(sc::errno(&e)),
            },
            Kind::Remote { data, .. } => data.len() as i64,
            _ => return R::Val(-ESPIPE),
        };
        let base = match whence {
            0 => 0,
            1 => of.off as i64,
            2 => size,
            _ => return R::Val(-EINVAL),
        };
        let n = base.saturating_add(off);
        if n < 0 {
            return R::Val(-EINVAL);
        }
        of.off = n as u64;
        R::Val(n)
    }

    fn fstat(&mut self, pid: u32, fd: i32, out: u64) -> R {
        let Some(f) = self.fd(pid, fd) else {
            return R::Val(-EBADF);
        };
        // 布局和 fs_stat 一样：mode uid gid nlink size mtime ino
        let mut buf = [0u8; 40];
        {
            let of = f.borrow();
            let (mode, uid, gid, nlink, size, mtime, ino): (u32, u32, u32, u32, u64, u64, u64) =
                match &of.kind {
                    Kind::Disk { full, cred, .. } => match crate::vfs::stat(full, *cred) {
                        Ok(s) => (s.mode, s.uid, s.gid, s.nlink, s.size, s.mtime, s.ino as u64),
                        Err(e) => return R::Val(sc::errno(&e)),
                    },
                    Kind::Remote { data, .. } => (0o100644, 0, 0, 1, data.len() as u64, 0, 0),
                    // 管道：S_IFIFO；标准输入输出：字符设备
                    Kind::PipeR(p) | Kind::PipeW(p) => {
                        (0o010600, 0, 0, 1, p.borrow().buf.len() as u64, 0, 0)
                    }
                    Kind::Stdin | Kind::Log => (0o020620, 0, 0, 1, 0, 0, 0),
                };
            buf[0..4].copy_from_slice(&mode.to_le_bytes());
            buf[4..8].copy_from_slice(&uid.to_le_bytes());
            buf[8..12].copy_from_slice(&gid.to_le_bytes());
            buf[12..16].copy_from_slice(&nlink.to_le_bytes());
            buf[16..24].copy_from_slice(&size.to_le_bytes());
            buf[24..32].copy_from_slice(&mtime.to_le_bytes());
            buf[32..40].copy_from_slice(&ino.to_le_bytes());
        }
        self.put(pid, out, &buf)
    }
}
