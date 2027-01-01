//! ak-kernel 用户态运行库：系统调用封装、`_start` 入口、输出宏、一个只增不减的堆分配器。
//!
//! 系统调用约定（和 Linux 的寄存器约定一样，编号是 ak-kernel 自己的）：`rax` 放编号，
//! 参数依次放 `rdi rsi rdx r10 r8 r9`，返回值在 `rax`，负数是错误码（-errno）。
//! 编号和语义见 kernel/src/syscall.rs 和 docs/DESIGN.md。
#![no_std]

extern crate alloc;

use core::arch::{asm, global_asm};

pub const SYS_EXIT: u64 = 0;
pub const SYS_WRITE: u64 = 1;
pub const SYS_READ: u64 = 2;
pub const SYS_YIELD: u64 = 3;
pub const SYS_SLEEP: u64 = 4;
pub const SYS_GROW: u64 = 5;
pub const SYS_TIME: u64 = 6;
pub const SYS_TOOL: u64 = 7;
pub const SYS_RANDOM: u64 = 8;
pub const SYS_GETPID: u64 = 9;
pub const SYS_GETUID: u64 = 10;
pub const SYS_FS_READ: u64 = 11;
pub const SYS_FS_WRITE: u64 = 12;
pub const SYS_FS_STAT: u64 = 13;
pub const SYS_FS_MKDIR: u64 = 14;
pub const SYS_FS_UNLINK: u64 = 15;
pub const SYS_FS_READDIR: u64 = 16;
pub const SYS_FS_CHMOD: u64 = 17;
pub const SYS_FS_CHOWN: u64 = 18;
// 进程、线程、信号、管道、描述符（kernel/src/uproc.rs）
pub const SYS_FORK: u64 = 19;
pub const SYS_EXEC: u64 = 20;
pub const SYS_WAIT: u64 = 21;
pub const SYS_CLONE: u64 = 22;
pub const SYS_THREAD_EXIT: u64 = 23;
pub const SYS_THREAD_JOIN: u64 = 24;
pub const SYS_FSBASE: u64 = 25;
pub const SYS_KILL: u64 = 26;
pub const SYS_SIGACTION: u64 = 27;
pub const SYS_SIGRETURN: u64 = 28;
pub const SYS_SIGPROCMASK: u64 = 29;
pub const SYS_PIPE: u64 = 30;
pub const SYS_OPEN: u64 = 31;
pub const SYS_CLOSE: u64 = 32;
pub const SYS_LSEEK: u64 = 33;
pub const SYS_DUP2: u64 = 34;
pub const SYS_FSTAT: u64 = 35;
pub const SYS_GETPPID: u64 = 36;
pub const SYS_NICE: u64 = 37;
pub const SYS_GETTID: u64 = 38;
pub const SYS_FUTEX_WAIT: u64 = 39;
pub const SYS_FUTEX_WAKE: u64 = 40;
pub const SYS_PAUSE: u64 = 41;
pub const SYS_SIGPENDING: u64 = 42;
pub const SYS_TKILL: u64 = 43;
/// 把文件写回节点磁盘（akfs 是回写缓存：不 fsync 的话最多 5 秒后才落盘）
pub const SYS_FSYNC: u64 = 44;
/// vDSO 算不了的时钟（进程 / 线程的 CPU 时间）走它：编号和 Linux 的 clock_gettime 一样
pub const SYS_CLOCK_GETTIME: u64 = 228;

pub const SIGHUP: u32 = 1;
pub const SIGINT: u32 = 2;
pub const SIGSEGV: u32 = 11;
pub const SIGKILL: u32 = 9;
pub const SIGUSR1: u32 = 10;
pub const SIGUSR2: u32 = 12;
pub const SIGPIPE: u32 = 13;
pub const SIGALRM: u32 = 14;
pub const SIGTERM: u32 = 15;
pub const SIGCHLD: u32 = 17;
pub const SIG_DFL: u64 = 0;
pub const SIG_IGN: u64 = 1;
pub const SA_NODEFER: u64 = 1;
pub const SA_RESETHAND: u64 = 2;
pub const SIG_BLOCK: u64 = 0;
pub const SIG_UNBLOCK: u64 = 1;
pub const SIG_SETMASK: u64 = 2;
pub const WNOHANG: u64 = 1;
pub const O_RDONLY: u64 = 0;
pub const O_CLOEXEC: u64 = 8;
pub const O_WRONLY: u64 = 16;
pub const O_RDWR: u64 = 32;
pub const SEEK_SET: u64 = 0;
pub const SEEK_CUR: u64 = 1;
pub const SEEK_END: u64 = 2;

pub const O_CREATE: u64 = 1;
pub const O_TRUNC: u64 = 2;
pub const O_APPEND: u64 = 4;

pub const EPERM: i64 = 1;
pub const ENOENT: i64 = 2;
pub const EFAULT: i64 = 14;
pub const EACCES: i64 = 13;
pub const ENOMEM: i64 = 12;
pub const EINTR: i64 = 4;
pub const EBADF: i64 = 9;
pub const ECHILD: i64 = 10;
pub const EAGAIN: i64 = 11;
pub const EPIPE: i64 = 32;
pub const EINVAL: i64 = 22;
pub const ETIMEDOUT: i64 = 110;

/// 原始系统调用。
///
/// # Safety
/// 参数里的指针由内核按进程页表检查，坏指针只会得到 -EFAULT。
#[inline(always)]
pub unsafe fn syscall6(n: u64, a: u64, b: u64, c: u64, d: u64, e: u64, f: u64) -> i64 {
    let r: i64;
    asm!("syscall", inlateout("rax") n as i64 => r, in("rdi") a, in("rsi") b, in("rdx") c,
         in("r10") d, in("r8") e, in("r9") f, lateout("rcx") _, lateout("r11") _, options(nostack));
    r
}

pub fn exit(code: i32) -> ! {
    unsafe { syscall6(SYS_EXIT, code as u64, 0, 0, 0, 0, 0) };
    loop {
        core::hint::spin_loop();
    }
}

pub fn write(fd: u64, b: &[u8]) -> i64 {
    unsafe { syscall6(SYS_WRITE, fd, b.as_ptr() as u64, b.len() as u64, 0, 0, 0) }
}

pub fn read(fd: u64, b: &mut [u8]) -> i64 {
    unsafe { syscall6(SYS_READ, fd, b.as_mut_ptr() as u64, b.len() as u64, 0, 0, 0) }
}

pub fn yield_now() {
    unsafe { syscall6(SYS_YIELD, 0, 0, 0, 0, 0, 0) };
}

pub fn sleep_ms(ms: u64) {
    unsafe { syscall6(SYS_SLEEP, ms, 0, 0, 0, 0, 0) };
}

/// 向内核要 `bytes` 字节新的清零内存，返回起始地址或者 -errno。
pub fn grow(bytes: u64) -> i64 {
    unsafe { syscall6(SYS_GROW, bytes, 0, 0, 0, 0, 0) }
}

/// 0：开机以来的毫秒；1：unix 时间（秒）；2：本进程用掉的 CPU 时间（微秒）
pub fn time(which: u64) -> i64 {
    unsafe { syscall6(SYS_TIME, which, 0, 0, 0, 0, 0) }
}

pub fn random(b: &mut [u8]) -> i64 {
    unsafe {
        syscall6(
            SYS_RANDOM,
            b.as_mut_ptr() as u64,
            b.len() as u64,
            0,
            0,
            0,
            0,
        )
    }
}

pub fn getpid() -> i64 {
    unsafe { syscall6(SYS_GETPID, 0, 0, 0, 0, 0, 0) }
}

/// (uid, gid)
pub fn getuid() -> (u32, u32) {
    let r = unsafe { syscall6(SYS_GETUID, 0, 0, 0, 0, 0, 0) } as u64;
    (r as u32, (r >> 32) as u32)
}

/// 调节点 agent 的工具（和 AgentScript 里同名的词一样，按 Pod 的 caps 检查权限）。
/// `args` 按压栈顺序；结果写进 `out`，返回写了多少字节；出错时返回 -errno，错误信息也写进 `out`。
pub fn tool(name: &str, args: &[&str], out: &mut [u8]) -> i64 {
    let mut buf = alloc::vec::Vec::new();
    for (i, a) in args.iter().enumerate() {
        if i > 0 {
            buf.push(0);
        }
        buf.extend_from_slice(a.as_bytes());
    }
    unsafe {
        syscall6(
            SYS_TOOL,
            name.as_ptr() as u64,
            name.len() as u64,
            buf.as_ptr() as u64,
            if args.is_empty() {
                u64::MAX
            } else {
                buf.len() as u64
            },
            out.as_mut_ptr() as u64,
            out.len() as u64,
        )
    }
}

pub fn fs_read(path: &str, off: u64, b: &mut [u8]) -> i64 {
    unsafe {
        syscall6(
            SYS_FS_READ,
            path.as_ptr() as u64,
            path.len() as u64,
            off,
            b.as_mut_ptr() as u64,
            b.len() as u64,
            0,
        )
    }
}

pub fn fs_write(path: &str, off: u64, b: &[u8], flags: u64) -> i64 {
    unsafe {
        syscall6(
            SYS_FS_WRITE,
            path.as_ptr() as u64,
            path.len() as u64,
            off,
            b.as_ptr() as u64,
            b.len() as u64,
            flags,
        )
    }
}

/// 文件的元数据（和内核的布局一致）
#[repr(C)]
#[derive(Default, Debug, Clone, Copy)]
pub struct Stat {
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub nlink: u32,
    pub size: u64,
    pub mtime: u64,
    pub ino: u64,
}

pub fn fs_stat(path: &str) -> Result<Stat, i64> {
    let mut st = Stat::default();
    let r = unsafe {
        syscall6(
            SYS_FS_STAT,
            path.as_ptr() as u64,
            path.len() as u64,
            &mut st as *mut Stat as u64,
            0,
            0,
            0,
        )
    };
    if r < 0 {
        Err(r)
    } else {
        Ok(st)
    }
}

pub fn fs_mkdir(path: &str, mode: u32) -> i64 {
    unsafe {
        syscall6(
            SYS_FS_MKDIR,
            path.as_ptr() as u64,
            path.len() as u64,
            mode as u64,
            0,
            0,
            0,
        )
    }
}

pub fn fs_unlink(path: &str) -> i64 {
    unsafe {
        syscall6(
            SYS_FS_UNLINK,
            path.as_ptr() as u64,
            path.len() as u64,
            0,
            0,
            0,
            0,
        )
    }
}

pub fn fs_readdir(path: &str, b: &mut [u8]) -> i64 {
    unsafe {
        syscall6(
            SYS_FS_READDIR,
            path.as_ptr() as u64,
            path.len() as u64,
            b.as_mut_ptr() as u64,
            b.len() as u64,
            0,
            0,
        )
    }
}

pub fn fs_chmod(path: &str, mode: u32) -> i64 {
    unsafe {
        syscall6(
            SYS_FS_CHMOD,
            path.as_ptr() as u64,
            path.len() as u64,
            mode as u64,
            0,
            0,
            0,
        )
    }
}

pub fn fs_chown(path: &str, uid: u32, gid: u32) -> i64 {
    unsafe {
        syscall6(
            SYS_FS_CHOWN,
            path.as_ptr() as u64,
            path.len() as u64,
            uid as u64,
            gid as u64,
            0,
            0,
        )
    }
}

pub struct Stdout;
impl core::fmt::Write for Stdout {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        write(1, s.as_bytes());
        Ok(())
    }
}

#[macro_export]
macro_rules! print {
    ($($t:tt)*) => {{ let _ = core::fmt::Write::write_fmt(&mut $crate::Stdout, format_args!($($t)*)); }};
}
#[macro_export]
macro_rules! println {
    () => { $crate::print!("\n") };
    ($($t:tt)*) => {{ $crate::print!($($t)*); $crate::print!("\n"); }};
}

/// 定义程序入口：`ak_user::entry!(main);`，`fn main(args: &[&str], env: &[&str]) -> i32`。
#[macro_export]
macro_rules! entry {
    ($main:path) => {
        #[no_mangle]
        extern "C" fn ak_user_main(argc: usize, argv: *const *const u8) -> i32 {
            let (args, env) = unsafe { $crate::args(argc, argv) };
            $main(&args, &env)
        }
    };
}

unsafe fn cstr(p: *const u8) -> &'static str {
    let mut n = 0;
    while *p.add(n) != 0 {
        n += 1;
    }
    core::str::from_utf8(core::slice::from_raw_parts(p, n)).unwrap_or("")
}

/// 从栈上的 argv / envp 取参数（SysV 布局）。
///
/// # Safety
/// 只在入口处用内核建好的栈调用。
pub unsafe fn args(
    argc: usize,
    argv: *const *const u8,
) -> (alloc::vec::Vec<&'static str>, alloc::vec::Vec<&'static str>) {
    let mut a = alloc::vec::Vec::new();
    for i in 0..argc {
        a.push(cstr(*argv.add(i)));
    }
    let mut e = alloc::vec::Vec::new();
    let mut p = argv.add(argc + 1);
    while !(*p).is_null() {
        e.push(cstr(*p));
        p = p.add(1);
    }
    // envp 的 NULL 后面是 auxv（类型, 值）对，AT_NULL 结束
    let mut x = p.add(1) as *const u64;
    while *x != 0 {
        if *x == AT_SYSINFO_EHDR {
            VDSO.store(*x.add(1), core::sync::atomic::Ordering::Relaxed);
        }
        x = x.add(2);
    }
    (a, e)
}

const AT_SYSINFO_EHDR: u64 = 33;
static VDSO: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static VDSO_CLOCK: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

extern "C" {
    fn ak_user_main(argc: usize, argv: *const *const u8) -> i32;
}

#[no_mangle]
extern "C" fn ak_user_start(sp: *const u64) -> ! {
    let argc = unsafe { *sp } as usize;
    let code = unsafe { ak_user_main(argc, sp.add(1) as *const *const u8) };
    exit(code)
}

// 入口：内核把 rsp 指向 argc；对齐栈后调 Rust
global_asm!(
    r#"
    .section .text._start
    .global _start
_start:
    mov rdi, rsp
    and rsp, -16
    call ak_user_start
    ud2
"#
);

/// 只增不减的堆：不够时用 SYS_GROW 向内核要（每次至少 64 KiB）。几个线程共用：一把自旋锁
///（拿不到时让出 CPU：同一个 Pod 的线程轮流跑，拿着锁的线程要先被调度回来）。
struct Bump;
static mut CUR: u64 = 0;
static mut END: u64 = 0;
static HEAP_LOCK: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

unsafe impl core::alloc::GlobalAlloc for Bump {
    unsafe fn alloc(&self, l: core::alloc::Layout) -> *mut u8 {
        use core::sync::atomic::Ordering;
        while HEAP_LOCK
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            yield_now();
        }
        let r = self.alloc_locked(l);
        HEAP_LOCK.store(false, Ordering::Release);
        r
    }
    unsafe fn dealloc(&self, _p: *mut u8, _l: core::alloc::Layout) {}
}

impl Bump {
    unsafe fn alloc_locked(&self, l: core::alloc::Layout) -> *mut u8 {
        let a = (CUR + l.align() as u64 - 1) & !(l.align() as u64 - 1);
        if CUR == 0 || a + l.size() as u64 > END {
            let want = (l.size() as u64 + l.align() as u64).max(64 * 1024);
            let r = grow(want);
            if r < 0 {
                return core::ptr::null_mut();
            }
            // 新的一段紧接着上一段（内核的堆是连续往上长的）
            if CUR == 0 || r as u64 != END {
                CUR = r as u64;
            }
            END = r as u64 + want.div_ceil(4096) * 4096;
            return self.alloc_locked(l);
        }
        CUR = a + l.size() as u64;
        a as *mut u8
    }
}

#[global_allocator]
static ALLOC: Bump = Bump;

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    println!("panic: {info}");
    exit(101)
}

// ------------------------------------------------------------------ 进程

/// fork：父进程得到子进程号，子进程得到 0（写时复制）
pub fn fork() -> i64 {
    unsafe { syscall6(SYS_FORK, 0, 0, 0, 0, 0, 0) }
}

fn nul_join(list: &[&str]) -> alloc::vec::Vec<u8> {
    let mut b = alloc::vec::Vec::new();
    for (i, a) in list.iter().enumerate() {
        if i > 0 {
            b.push(0);
        }
        b.extend_from_slice(a.as_bytes());
    }
    b
}

/// exec：换成 `path` 的程序（成功时不返回）。`env` 为 None 时沿用现在的环境变量。
pub fn exec(path: &str, argv: &[&str], env: Option<&[&str]>) -> i64 {
    let a = nul_join(argv);
    let e = env.map(nul_join);
    unsafe {
        syscall6(
            SYS_EXEC,
            path.as_ptr() as u64,
            path.len() as u64,
            a.as_ptr() as u64,
            a.len() as u64,
            e.as_ref().map_or(0, |e| e.as_ptr() as u64),
            e.as_ref().map_or(u64::MAX, |e| e.len() as u64),
        )
    }
}

/// wait：等子进程（`pid` = -1 任意一个）结束，返回 (进程号, wait 状态)；WNOHANG 时没有结束的返回 (0, 0)
pub fn wait(pid: i64, flags: u64) -> Result<(i64, i32), i64> {
    let mut st: i32 = 0;
    let r = unsafe {
        syscall6(
            SYS_WAIT,
            pid as u64,
            &mut st as *mut i32 as u64,
            flags,
            0,
            0,
            0,
        )
    };
    if r < 0 {
        Err(r)
    } else {
        Ok((r, st))
    }
}

/// wait 状态：正常退出时的退出码
pub fn exit_code(status: i32) -> Option<i32> {
    (status & 0x7f == 0).then_some((status >> 8) & 0xff)
}

/// wait 状态：被信号结束时的信号号
pub fn term_signal(status: i32) -> Option<i32> {
    (status & 0x7f != 0).then_some(status & 0x7f)
}

pub fn getppid() -> i64 {
    unsafe { syscall6(SYS_GETPPID, 0, 0, 0, 0, 0, 0) }
}

pub fn gettid() -> i64 {
    unsafe { syscall6(SYS_GETTID, 0, 0, 0, 0, 0, 0) }
}

/// 设自己（tid 0）或同一个进程里别的线程的 nice 值（−20..19，调低要 root），返回设完的 nice
pub fn set_nice(tid: u64, nice: i32) -> i64 {
    let r = unsafe { syscall6(SYS_NICE, tid, nice as i64 as u64, 1, 0, 0, 0) };
    if r < 0 {
        r
    } else {
        r - 20
    }
}

// ------------------------------------------------------------------ 线程

struct Start {
    f: fn(u64) -> i32,
    arg: u64,
}

extern "C" fn thread_start(p: *mut Start) -> ! {
    let s = unsafe { alloc::boxed::Box::from_raw(p) };
    let code = (s.f)(s.arg);
    thread_exit(code)
}

/// 起一个线程（共用地址空间，内核按程序的 PT_TLS 给它一块自己的 TLS），返回线程号
pub fn spawn_thread(f: fn(u64) -> i32, arg: u64, stack_bytes: u64) -> i64 {
    let st = grow(stack_bytes.max(16 * 1024));
    if st < 0 {
        return st;
    }
    let p = alloc::boxed::Box::into_raw(alloc::boxed::Box::new(Start { f, arg }));
    let r = unsafe {
        syscall6(
            SYS_CLONE,
            thread_start as *const () as u64,
            st as u64 + stack_bytes.max(16 * 1024),
            p as u64,
            0,
            0,
            0,
        )
    };
    if r < 0 {
        drop(unsafe { alloc::boxed::Box::from_raw(p) });
    }
    r
}

/// 只结束这个线程（进程里最后一个线程结束时进程也结束）
pub fn thread_exit(code: i32) -> ! {
    unsafe { syscall6(SYS_THREAD_EXIT, code as u64, 0, 0, 0, 0, 0) };
    loop {
        core::hint::spin_loop();
    }
}

/// 等线程结束，返回它的退出码
pub fn thread_join(tid: i64) -> i64 {
    unsafe { syscall6(SYS_THREAD_JOIN, tid as u64, 0, 0, 0, 0, 0) }
}

/// 线程指针（FS 基址）
pub fn fs_base() -> u64 {
    unsafe { syscall6(SYS_FSBASE, 0, 0, 0, 0, 0, 0) as u64 }
}

/// `*addr == val` 时睡到被 futex_wake 叫醒（timeout_ms 0 = 一直等）：0 / -EAGAIN / -ETIMEDOUT / -EINTR
pub fn futex_wait(addr: &core::sync::atomic::AtomicU32, val: u32, timeout_ms: u64) -> i64 {
    unsafe {
        syscall6(
            SYS_FUTEX_WAIT,
            addr as *const _ as u64,
            val as u64,
            timeout_ms,
            0,
            0,
            0,
        )
    }
}

pub fn futex_wake(addr: &core::sync::atomic::AtomicU32, n: u64) -> i64 {
    unsafe { syscall6(SYS_FUTEX_WAKE, addr as *const _ as u64, n, 0, 0, 0, 0) }
}

// ------------------------------------------------------------------ 信号

global_asm!(
    r#"
    .section .text.ak_sigreturn
    .global ak_sigreturn
ak_sigreturn:
    mov eax, 28
    syscall
    ud2
"#
);

extern "C" {
    fn ak_sigreturn();
}

/// 信号处理函数：(信号号, 出错地址（CPU 异常时）, 信号帧的地址)
pub type Handler = extern "C" fn(u64, u64, u64);

/// 装处理函数；返回原来的 handler（SIG_DFL / SIG_IGN / 函数地址）
pub fn sigaction(sig: u32, h: Handler, mask: u64, flags: u64) -> i64 {
    unsafe {
        syscall6(
            SYS_SIGACTION,
            sig as u64,
            h as usize as u64,
            ak_sigreturn as *const () as u64,
            mask,
            flags,
            0,
        )
    }
}

/// 恢复默认动作（SIG_DFL）或者忽略（SIG_IGN）
pub fn signal_disp(sig: u32, disp: u64) -> i64 {
    unsafe { syscall6(SYS_SIGACTION, sig as u64, disp, 0, 0, 0, 0) }
}

pub fn sigmask_bit(sig: u32) -> u64 {
    1 << (sig - 1)
}

/// 改信号掩码，返回原来的
pub fn sigprocmask(how: u64, set: u64) -> u64 {
    unsafe { syscall6(SYS_SIGPROCMASK, how, set, 0, 0, 0, 0) as u64 }
}

pub fn sigpending() -> u64 {
    unsafe { syscall6(SYS_SIGPENDING, 0, 0, 0, 0, 0, 0) as u64 }
}

/// 给进程发信号：pid > 0 一个进程，0 整个 Pod，-1 Pod 里除了自己的所有进程
pub fn kill(pid: i64, sig: u32) -> i64 {
    unsafe { syscall6(SYS_KILL, pid as u64, sig as u64, 0, 0, 0, 0) }
}

/// 给同一个进程里的一个线程发信号
pub fn tkill(tid: i64, sig: u32) -> i64 {
    unsafe { syscall6(SYS_TKILL, tid as u64, sig as u64, 0, 0, 0, 0) }
}

/// 等一个信号（返回 -EINTR）
pub fn pause() -> i64 {
    unsafe { syscall6(SYS_PAUSE, 0, 0, 0, 0, 0, 0) }
}

// ------------------------------------------------------------------ 描述符

/// 管道：(读端, 写端)
pub fn pipe(flags: u64) -> Result<(i32, i32), i64> {
    let mut fds = [0i32; 2];
    let r = unsafe { syscall6(SYS_PIPE, fds.as_mut_ptr() as u64, flags, 0, 0, 0, 0) };
    if r < 0 {
        Err(r)
    } else {
        Ok((fds[0], fds[1]))
    }
}

pub fn open(path: &str, flags: u64, mode: u32) -> i64 {
    unsafe {
        syscall6(
            SYS_OPEN,
            path.as_ptr() as u64,
            path.len() as u64,
            flags,
            mode as u64,
            0,
            0,
        )
    }
}

pub fn close(fd: i64) -> i64 {
    unsafe { syscall6(SYS_CLOSE, fd as u64, 0, 0, 0, 0, 0) }
}

pub fn fsync(fd: i64) -> i64 {
    unsafe { syscall6(SYS_FSYNC, fd as u64, 0, 0, 0, 0, 0) }
}

pub fn lseek(fd: i64, off: i64, whence: u64) -> i64 {
    unsafe { syscall6(SYS_LSEEK, fd as u64, off as u64, whence, 0, 0, 0) }
}

/// 把 `old` 复制到 `new`（new = -1：最小的空号）
pub fn dup2(old: i64, new: i64) -> i64 {
    unsafe { syscall6(SYS_DUP2, old as u64, new as u64, 0, 0, 0, 0) }
}

pub fn fstat(fd: i64) -> Result<Stat, i64> {
    let mut st = Stat::default();
    let r = unsafe {
        syscall6(
            SYS_FSTAT,
            fd as u64,
            &mut st as *mut Stat as u64,
            0,
            0,
            0,
            0,
        )
    };
    if r < 0 {
        Err(r)
    } else {
        Ok(st)
    }
}

// ------------------------------------------------------------------ vDSO

unsafe fn rd<T: Copy>(a: u64) -> T {
    core::ptr::read_unaligned(a as *const T)
}

/// 在 vDSO（auxv 的 AT_SYSINFO_EHDR）的符号表里找一个函数
pub fn vdso_sym(name: &str) -> Option<u64> {
    let base = VDSO.load(core::sync::atomic::Ordering::Relaxed);
    if base == 0 {
        return None;
    }
    unsafe {
        if rd::<[u8; 4]>(base) != *b"\x7fELF" {
            return None;
        }
        let phoff: u64 = rd(base + 32);
        let phnum: u16 = rd(base + 56);
        let mut dynv = 0;
        for i in 0..phnum as u64 {
            let ph = base + phoff + i * 56;
            if rd::<u32>(ph) == 2 {
                dynv = base + rd::<u64>(ph + 16);
            }
        }
        if dynv == 0 {
            return None;
        }
        let (mut hash, mut symtab, mut strtab) = (0, 0, 0);
        let mut d = dynv;
        loop {
            let tag: u64 = rd(d);
            let val: u64 = rd(d + 8);
            match tag {
                0 => break,
                4 => hash = base + val,
                5 => strtab = base + val,
                6 => symtab = base + val,
                _ => {}
            }
            d += 16;
        }
        if hash == 0 || symtab == 0 || strtab == 0 {
            return None;
        }
        let n: u32 = rd(hash + 4);
        for i in 1..n as u64 {
            let s = symtab + i * 24;
            let nm = cstr((strtab + rd::<u32>(s) as u64) as *const u8);
            if nm == name {
                return Some(base + rd::<u64>(s + 8));
            }
        }
    }
    None
}

/// clock_gettime：0 REALTIME / 1 MONOTONIC 在 vDSO 里算（不进内核），2 进程 / 3 线程的 CPU 时间
/// vDSO 转发成系统调用。返回纳秒。没有 vDSO 时直接发系统调用。
pub fn clock_ns(clk: u64) -> i64 {
    let mut ts = [0u64; 2];
    let mut f = VDSO_CLOCK.load(core::sync::atomic::Ordering::Relaxed);
    if f == 0 {
        f = vdso_sym("__vdso_clock_gettime").unwrap_or(1);
        VDSO_CLOCK.store(f, core::sync::atomic::Ordering::Relaxed);
    }
    let r = if f > 1 {
        let g: extern "C" fn(u64, *mut [u64; 2]) -> i64 = unsafe { core::mem::transmute(f) };
        g(clk, &mut ts)
    } else {
        unsafe { syscall6(SYS_CLOCK_GETTIME, clk, ts.as_mut_ptr() as u64, 0, 0, 0, 0) }
    };
    if r < 0 {
        return r;
    }
    (ts[0] * 1_000_000_000 + ts[1]) as i64
}

/// 有没有 vDSO
pub fn has_vdso() -> bool {
    vdso_sym("__vdso_clock_gettime").is_some()
}
