//! 崩溃处理：内核 panic 或内核态 CPU 异常时，把寄存器、缺页原因和按帧指针回溯的调用栈打到控制台；
//! 有磁盘时再把同样的文字写进磁盘上专门留的崩溃记录块（不经过文件系统，见 akfs2 的布局），
//! 下次开机挂载磁盘时读出来，注册后用 `CRASH` 报告给控制面（成为节点事件），然后标记为已报告。
//!
//! 崩溃路径上不分配内存（堆可能已经坏了）：文字写进一块静态缓冲区。
//! 回溯依赖帧指针（kernel/.cargo/config.toml 里 `-C force-frame-pointers=yes`），
//! 打印的是返回地址；启动方交了符号表（QEMU 的 `-initrd`：`run-node.sh` 用 `nm -n -C` 从内核映像生成，
//! 第一行是 `AKSYMS1`，之后每行 `地址 名字`，按地址排好）时每个地址后面带上函数名和偏移
//! （`#3 0x12345 ak_kernel::linux::syscall+0x1f`），记录里就是符号化的回溯；没有符号表时用
//! `addr2line -e ak-kernel <地址>` 换成源码位置。符号表只在崩溃时查（逐行扫，不分配内存）。
use crate::idt::Frame;
use core::fmt::Write;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// 崩溃记录最多这么多字节的文字
pub const TEXT_MAX: usize = 3800;

struct Buf {
    b: [u8; TEXT_MAX],
    n: usize,
}

impl Write for Buf {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let take = s.len().min(TEXT_MAX - self.n);
        self.b[self.n..self.n + take].copy_from_slice(&s.as_bytes()[..take]);
        self.n += take;
        Ok(())
    }
}

static mut BUF: Buf = Buf {
    b: [0; TEXT_MAX],
    n: 0,
};
static IN_CRASH: AtomicBool = AtomicBool::new(false);
/// 符号表：物理地址和长度（恒等映射里直接读）
static SYMS: AtomicU64 = AtomicU64::new(0);
static SYMS_LEN: AtomicU64 = AtomicU64::new(0);
const SYMS_MAGIC: &[u8] = b"AKSYMS1\n";

/// 开机时：启动模块是符号表就记下来（不是的忽略）
pub fn set_symbols(pa: u64, len: u64) {
    if len < SYMS_MAGIC.len() as u64 || len > 64 << 20 {
        return;
    }
    let head = unsafe { core::slice::from_raw_parts(pa as *const u8, SYMS_MAGIC.len()) };
    if head != SYMS_MAGIC {
        return;
    }
    SYMS.store(pa, Ordering::Relaxed);
    SYMS_LEN.store(len, Ordering::Relaxed);
    let n = unsafe { core::slice::from_raw_parts(pa as *const u8, len as usize) }
        .iter()
        .filter(|&&c| c == b'\n')
        .count();
    crate::println!(
        "[crash] kernel symbol table: {} symbols ({} KiB)",
        n - 1,
        len >> 10
    );
}

pub fn have_symbols() -> bool {
    SYMS.load(Ordering::Relaxed) != 0
}

/// 地址 → (函数名, 偏移)：找地址不大于它的最后一个符号
pub fn symbolize(addr: u64) -> Option<(&'static str, u64)> {
    let (pa, len) = (
        SYMS.load(Ordering::Relaxed),
        SYMS_LEN.load(Ordering::Relaxed),
    );
    if pa == 0 {
        return None;
    }
    let text = unsafe { core::slice::from_raw_parts(pa as *const u8, len as usize) };
    let mut best: Option<(u64, &[u8])> = None;
    for line in text[SYMS_MAGIC.len()..].split(|&c| c == b'\n') {
        let Some(sp) = line.iter().position(|&c| c == b' ') else {
            continue;
        };
        let Ok(hex) = core::str::from_utf8(&line[..sp]) else {
            continue;
        };
        let Ok(a) = u64::from_str_radix(hex, 16) else {
            continue;
        };
        if a > addr {
            break;
        }
        best = Some((a, &line[sp + 1..]));
    }
    let (a, name) = best?;
    // 离最近的符号太远（不在内核代码里）就不算
    if addr - a > 1 << 20 {
        return None;
    }
    Some((core::str::from_utf8(name).ok()?, addr - a))
}

fn buf() -> &'static mut Buf {
    unsafe { &mut *core::ptr::addr_of_mut!(BUF) }
}

/// 同时写控制台和崩溃缓冲区
macro_rules! out {
    ($($t:tt)*) => {{
        let _ = write!(buf(), $($t)*);
        // 崩溃的 CPU 可能正拿着控制台锁：拿不到也照样打印
        crate::serial::_print_force(format_args!($($t)*));
    }};
}

/// 回溯的一行：地址，有符号表时带上函数名
fn frame(i: usize, a: u64) {
    // 返回地址按 a - 1 查（调用的是不返回的函数时，返回地址正好是下一个函数的开头）
    let look = if i > 0 { a.saturating_sub(1) } else { a };
    // 在别名上执行的代码（入口桩）：减去 KASLR 挑的别名基址，就是映像里的地址，符号表照样能用
    let img = crate::paging::unalias(look);
    let shown = if img != look {
        alloc::format!("{a:#x} (image {:#x})", img + (a - look))
    } else {
        alloc::format!("{a:#x}")
    };
    match symbolize(img).filter(|_| a != 0) {
        Some((name, off)) => {
            let off = off + (a - look);
            let n = if name.len() > 100 { &name[..100] } else { name };
            out!("      #{i} {shown} {n}+{off:#x}\n")
        }
        None => out!("      #{i} {shown}\n"),
    }
}

/// 沿帧指针回溯：`[rbp]` 是上一帧的 rbp，`[rbp+8]` 是返回地址。
fn backtrace(mut rbp: u64, rip: u64) {
    if have_symbols() {
        out!("    backtrace:\n");
    } else {
        out!("    backtrace (addr2line -e ak-kernel):\n");
    }
    frame(0, rip);
    for i in 1..24 {
        if rbp == 0
            || rbp % 8 != 0
            || crate::paging::kernel_translate(rbp).is_none()
            || crate::paging::kernel_translate(rbp + 8).is_none()
        {
            break;
        }
        let (next, ret) = unsafe { ((rbp as *const u64).read(), ((rbp + 8) as *const u64).read()) };
        if ret == 0 {
            break;
        }
        frame(i, ret);
        if next <= rbp {
            break;
        }
        rbp = next;
    }
}

fn begin() -> bool {
    if IN_CRASH.swap(true, Ordering::SeqCst) {
        // 崩溃处理本身又出错了：别再递归，直接停
        crate::io::qemu_exit(0x7f);
        crate::io::halt_forever();
    }
    buf().n = 0;
    // 其余 CPU 停下（NMI，见 entry.rs），免得它们接着往控制台和磁盘写
    crate::entry::stop_other_cpus();
    true
}

fn finish(code: u8) -> ! {
    let b = buf();
    let text = core::str::from_utf8(&b.b[..b.n]).unwrap_or("(crash text not utf-8)");
    if crate::vfs::write_crash_record(text) {
        crate::println!("    crash record written to the node disk; reported on next boot");
    }
    crate::io::qemu_exit(code);
    crate::io::halt_forever()
}

/// 崩溃记录里记下 KASLR 的布局（别名和内核栈区的基址、相对固定布局的偏移）：高半区的地址减去它就能对上
/// 映像和符号表（映像本身不重定位）
fn kaslr_line() {
    let (sa, sk) = crate::paging::kaslr_slide();
    out!(
        "    kaslr: {} alias {:#x} (slide {sa:#x}), kernel stacks {:#x} (slide {sk:#x})\n",
        if crate::paging::kaslr_on() {
            "on"
        } else {
            "off"
        },
        crate::paging::alias_base(),
        crate::kstack::base()
    );
}

/// 内核态 CPU 异常（idt.rs 调过来）。
pub fn exception(f: &Frame) -> ! {
    begin();
    let cr2 = unsafe { crate::io::read_cr2() };
    out!(
        "\n!!! CPU exception {} ({}) error={:#x} in {} mode\n",
        f.vector,
        crate::idt::name(f.vector),
        f.error,
        if f.cs & 3 == 3 { "user" } else { "kernel" }
    );
    kaslr_line();
    // 入口栈（中转栈、IST 栈）是别名地址：按低地址找保护页
    let gcr2 = crate::paging::unalias(cr2);
    let grsp = crate::paging::unalias(f.rsp);
    let guard = crate::paging::in_guard(gcr2)
        .or_else(|| crate::kstack::in_guard(gcr2).then_some("kernel thread stack"));
    if f.vector == 14 {
        match guard {
            Some(stack) if grsp.abs_diff(gcr2) < 64 * 1024 => {
                out!("    kernel stack overflow: {stack} hit its guard page at {cr2:#x}\n")
            }
            Some(stack) => out!(
                "    access to the guard page below the {stack} at {cr2:#x} ({})\n",
                crate::idt::pf_reason(f.error)
            ),
            None if cr2 < 4096 => out!(
                "    null pointer dereference ({})\n",
                crate::idt::pf_reason(f.error)
            ),
            None => out!(
                "    page fault: {} at {cr2:#x}\n",
                crate::idt::pf_reason(f.error)
            ),
        }
    }
    if f.vector == 18 {
        // 用户态来的（处理器现场坏了）在 entry.rs 里已经读走了银行，用记下的那份
        let mut m = crate::entry::mce_take();
        if m.status == 0 {
            m = crate::entry::last_mce();
        }
        out!(
            "    machine check: bank {} status={:#x} addr={:#x} mcg_status={:#x}{}\n",
            m.bank,
            m.status,
            m.addr,
            m.mcg_status,
            if f.cs & 3 == 3 {
                " (processor context corrupt, from user mode)"
            } else {
                " (in kernel mode)"
            }
        );
    }
    if f.vector == 8 {
        // 缺页不走 IST：栈指针已经落进保护页时缺页的帧压不上去，CPU 转成双重错误（IST1）。
        // CR2 还是那次缺页的地址，栈指针就在它附近
        match guard {
            Some(stack) if grsp.abs_diff(gcr2) < 64 * 1024 => out!(
                "    kernel stack overflow: {stack} hit its guard page at {cr2:#x} (the page fault could not be pushed on that stack: double fault, handled on IST1)\n"
            ),
            _ => out!(
                "    double fault: an exception while delivering another one (handled on IST1)\n"
            ),
        }
    }
    out!(
        "    rip={:#x} rsp={:#x} rflags={:#x} cr2={:#x} cs={:#x}\n",
        f.rip,
        f.rsp,
        f.rflags,
        cr2,
        f.cs
    );
    out!(
        "    rax={:#x} rbx={:#x} rcx={:#x} rdx={:#x} rsi={:#x} rdi={:#x}\n",
        f.rax,
        f.rbx,
        f.rcx,
        f.rdx,
        f.rsi,
        f.rdi
    );
    out!(
        "    rbp={:#x} r8={:#x} r9={:#x} r10={:#x} r11={:#x} r12={:#x}\n",
        f.rbp,
        f.r8,
        f.r9,
        f.r10,
        f.r11,
        f.r12
    );
    out!(
        "    r13={:#x} r14={:#x} r15={:#x} cr3={:#x}\n",
        f.r13,
        f.r14,
        f.r15,
        crate::paging::read_cr3()
    );
    backtrace(f.rbp, f.rip);
    finish(0x7f)
}

/// 内核 panic（main.rs 的 panic_handler 调过来）。
pub fn panic(info: &core::panic::PanicInfo) -> ! {
    begin();
    out!(
        "\n!!! kernel panic on cpu {}: {info}\n",
        crate::sched::this_cpu()
    );
    kaslr_line();
    let (rbp, rsp): (u64, u64);
    unsafe {
        core::arch::asm!("mov {}, rbp", "mov {}, rsp", out(reg) rbp, out(reg) rsp, options(nomem, nostack));
    }
    out!(
        "    rsp={rsp:#x} rbp={rbp:#x} cr3={:#x}\n",
        crate::paging::read_cr3()
    );
    backtrace(rbp, 0);
    finish(0x7e)
}
