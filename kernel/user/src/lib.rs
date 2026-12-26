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

pub const O_CREATE: u64 = 1;
pub const O_TRUNC: u64 = 2;
pub const O_APPEND: u64 = 4;

pub const EPERM: i64 = 1;
pub const ENOENT: i64 = 2;
pub const EFAULT: i64 = 14;
pub const EACCES: i64 = 13;
pub const ENOMEM: i64 = 12;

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
    (a, e)
}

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

/// 只增不减的堆：不够时用 SYS_GROW 向内核要（每次至少 64 KiB）。
struct Bump;
static mut CUR: u64 = 0;
static mut END: u64 = 0;

unsafe impl core::alloc::GlobalAlloc for Bump {
    unsafe fn alloc(&self, l: core::alloc::Layout) -> *mut u8 {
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
            return self.alloc(l);
        }
        CUR = a + l.size() as u64;
        a as *mut u8
    }
    unsafe fn dealloc(&self, _p: *mut u8, _l: core::alloc::Layout) {}
}

#[global_allocator]
static ALLOC: Bump = Bump;

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    println!("panic: {info}");
    exit(101)
}
