//! 用户进程：ring 3、独立的地址空间（每个进程一个 CR3），SYSCALL 进内核。
//!
//! 运行模型是“跑到陷入为止”：[`Process::enter`] 关中断、装上进程的 CR3 和 FPU 状态、`swapgs`、
//! `iretq` 进用户态；用户程序做系统调用（SYSCALL）、出异常、或者被中断（时钟中断、设备中断）时，
//! 现场存进进程的 [`UserCtx`]，控制流回到 `enter` 的调用者并返回一个 [`Trap`]。
//! 内核这一侧（syscall.rs 的进程运行时）决定处理系统调用后接着跑、让出 CPU、还是杀掉进程。
//!
//! 进程跑在调度器的内核线程里（节点 agent 的任务线程）：进出内核用的“调用点”（进用户态的那个线程的
//! 栈指针）和当前进程的现场指针在每 CPU 数据里（`sched::PerCpu`，汇编经 GS 访问），陷入时先用
//! 这个 CPU 的 TSS.RSP0 中转栈，存完现场马上切回那个线程的栈。所以用户程序被时钟中断打断后，
//! 它的线程在内核里由调度器正常地抢占、换到别的 CPU 上再进用户态都可以（见 sched.rs）。
//! 进用户态的过程关着中断（中途不会被换走），回来后恢复。内核按软浮点编译，用户的 x87/SSE 状态
//! 由进程自己在进出时 `fxrstor` / `fxsave`。
//!
//! [`Sched`] 是一个最小的协作式 task 接口（spawn / block / wake / next_ready），现在只有自检用；
//! 真正跑 Pod 的进程由调度器的线程承载。
//!
//! 隔离：用户页映射在 PML4 第 0–255 项（带 U 位）；进程的页表里没有内核的恒等映射，只有第 256 项的
//! 内核别名、不带 U 位（入口代码在那里换上内核的 CR3，见 paging.rs），用户态读写或执行内核地址都是缺页，进程被杀；不同进程的 CR3 不同，看不到彼此的页。
//! 系统调用访问用户内存时按进程页表逐页查到物理地址再访问（不依赖当前 CR3，也不会因为坏指针让内核缺页）。
use crate::paging::{AddressSpace, MapErr, NX, USER_TOP, W};
use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use core::arch::global_asm;

/// 用户态的寄存器现场（字段顺序和偏移被下面的汇编使用）。
#[repr(C)]
#[derive(Default, Clone, Debug)]
pub struct UserCtx {
    pub rax: u64,
    pub rbx: u64,
    pub rcx: u64,
    pub rdx: u64,
    pub rsi: u64,
    pub rdi: u64,
    pub rbp: u64,
    pub r8: u64,
    pub r9: u64,
    pub r10: u64,
    pub r11: u64,
    pub r12: u64,
    pub r13: u64,
    pub r14: u64,
    pub r15: u64,
    pub rip: u64,    // 120
    pub rsp: u64,    // 128
    pub rflags: u64, // 136
    pub error: u64,
    pub cr2: u64,
}

const TRAP_SYSCALL: u64 = 0x100;

// 下面汇编里直接写的选择子（iretq 回用户态的 SS = 0x33、CS = 0x3b，回内核后数据段 0x10）要和 gdt.rs 一致
const _: () = assert!(
    crate::gdt::UDATA == 0x33
        && crate::gdt::UCODE == 0x3b
        && crate::gdt::KDATA == 0x10
        && crate::gdt::TSS_SEL == 0x18
);

global_asm!(
    r#"
    .section .text
    // 进用户态（rdi = 进程的现场，gs:[cr3] = 进程的 CR3）：调用时中断必须关着。
    // 先在内核的 CR3 下记下调用点、换到别名地址上的代码和栈（进程的页表里只有内核的别名），
    // 压好 iret 帧，最后才装进程的 CR3、swapgs、iretq。ss 是 iret 帧里的 SS（edgetest 故意给错的）
    .macro ENTER_USER ss
    push rbx
    push rbp
    push r12
    push r13
    push r14
    push r15
    mov gs:[{krsp}], rsp
    mov gs:[{ctx}], rdi
    // 别名的基址（KASLR 每次开机随机，paging.rs 的 AK_ALIAS_BASE；这时 CR3 还是内核的）。
    // 线程栈一般在内核栈区（高半区，两张页表里地址一样），退回到堆上的栈（低地址）才换成别名
    mov rax, qword ptr [rip + AK_ALIAS_BASE]
    bt rsp, 63
    jc 76f
    or rsp, rax
76:
    lea rcx, [rip + 77f]
    or rcx, rax
    jmp rcx
77:
    push \ss
    push qword ptr [rdi + 128]
    push qword ptr [rdi + 136]
    push 0x3b
    push qword ptr [rdi + 120]
    // 用户的 rax 先放栈上：装 CR3 要借 rax
    push qword ptr [rdi + 0]
    mov rbx, [rdi + 8]
    mov rcx, [rdi + 16]
    mov rdx, [rdi + 24]
    mov rsi, [rdi + 32]
    mov rbp, [rdi + 48]
    mov r8, [rdi + 56]
    mov r9, [rdi + 64]
    mov r10, [rdi + 72]
    mov r11, [rdi + 80]
    mov r12, [rdi + 88]
    mov r13, [rdi + 96]
    mov r14, [rdi + 104]
    mov r15, [rdi + 112]
    mov rdi, [rdi + 40]
    // 从这里到 iretq 完成之间 CR3 是进程的：只碰别名地址（代码、栈、GS 指向的每 CPU 数据）
    mov rax, gs:[{cr3}]
    mov cr3, rax
    pop rax
    // 用户态的 GS 基址是用户的（KERNEL_GS_BASE 里一直是 0），内核的每 CPU 数据换进 KERNEL_GS_BASE。
    // 从这里到 iretq 完成之间 CPU 还在 ring 0、GS 已经是用户的：NMI / #MC / #DB 走偏执入口，
    // iretq 本身出错由 idt.rs 按地址 ak_user_iret 认出来（见 entry.rs）
    swapgs
    .endm

    .global ak_enter_user
ak_enter_user:
    ENTER_USER 0x33
    .global ak_user_iret
ak_user_iret:
    iretq

    // 测试用的进入用户态：和 ak_enter_user 一样，但 iret 帧里的 SS 是内核数据段（RPL 0），
    // iretq 回 ring 3 时在 ring 0 出 #GP，GS 已经是用户的、CR3 是进程的：测 ak_bad_iret 的修复
    .global ak_edge_enter_bad_ss
ak_edge_enter_bad_ss:
    ENTER_USER 0x10
    jmp ak_user_iret

    // SYSCALL 入口（LSTAR，别名地址）：rcx = 用户 rip，r11 = 用户 rflags，rsp 还是用户栈，CR3 是进程的，
    // 中断已被 FMASK 关掉。先 swapgs 换回内核的 GS（每 CPU 数据是别名地址），借 rsp 换上内核的 CR3，
    // 再借 rsp 指向当前进程的上下文来保存寄存器（NMI 用 IST，不会踩到这里）。
    .global ak_syscall_entry
ak_syscall_entry:
    swapgs
    mov gs:[{scratch}], rsp
    mov rsp, qword ptr [rip + AK_KERNEL_CR3]
    mov cr3, rsp
    mov rsp, gs:[{ctx}]
    mov [rsp + 0], rax
    mov [rsp + 8], rbx
    mov [rsp + 16], rcx
    mov [rsp + 24], rdx
    mov [rsp + 32], rsi
    mov [rsp + 40], rdi
    mov [rsp + 48], rbp
    mov [rsp + 56], r8
    mov [rsp + 64], r9
    mov [rsp + 72], r10
    mov [rsp + 80], r11
    mov [rsp + 88], r12
    mov [rsp + 96], r13
    mov [rsp + 104], r14
    mov [rsp + 112], r15
    mov [rsp + 120], rcx
    mov [rsp + 136], r11
    mov rax, gs:[{scratch}]
    mov [rsp + 128], rax
    mov eax, 0x100
    jmp 2f

    // 异常 / 中断路径（idt.rs 的桩已经 swapgs，user_trap 存好现场后调用）：rdi = 陷入码
    .global ak_return_to_kernel
ak_return_to_kernel:
    mov rax, rdi
2:
    mov rsp, gs:[{krsp}]
    mov dx, 0x10
    mov ds, dx
    mov es, dx
    mov ss, dx
    cld
    pop r15
    pop r14
    pop r13
    pop r12
    pop rbp
    pop rbx
    ret
"#,
    krsp = const crate::sched::OFF_USER_KRSP,
    ctx = const crate::sched::OFF_USER_CTX,
    scratch = const crate::sched::OFF_USER_SCRATCH,
    cr3 = const crate::sched::OFF_USER_CR3,
);

/// 进入用户态的汇编（`ak_enter_user`；edgetest 换成故意出错的版本）
pub type EnterFn = unsafe extern "C" fn(ctx: *mut UserCtx) -> u64;

extern "C" {
    fn ak_enter_user(ctx: *mut UserCtx) -> u64;
    fn ak_return_to_kernel(code: u64) -> !;
    fn ak_syscall_entry();
}

/// 平时进用户态用的汇编（`ak_enter_user`）
pub fn default_enter() -> EnterFn {
    ak_enter_user
}

/// 用户态陷入（idt.rs 的汇编桩在 CS 的 RPL = 3 时调过来，GS 已经换回内核的）：
/// 现场存进当前进程，回到 enter 的调用点。
pub fn user_trap(f: &crate::idt::Frame) -> ! {
    unsafe {
        let c = &mut *(crate::sched::this_percpu().user_ctx as *mut UserCtx);
        c.rax = f.rax;
        c.rbx = f.rbx;
        c.rcx = f.rcx;
        c.rdx = f.rdx;
        c.rsi = f.rsi;
        c.rdi = f.rdi;
        c.rbp = f.rbp;
        c.r8 = f.r8;
        c.r9 = f.r9;
        c.r10 = f.r10;
        c.r11 = f.r11;
        c.r12 = f.r12;
        c.r13 = f.r13;
        c.r14 = f.r14;
        c.r15 = f.r15;
        c.rip = f.rip;
        c.rsp = f.rsp;
        c.rflags = f.rflags;
        c.error = f.error;
        c.cr2 = if f.vector == 14 {
            crate::io::read_cr2()
        } else {
            0
        };
        // #MC：银行状态和地址放进错误码和 cr2（不是这个 CPU 的机器检查：进程接着跑）；#DB：清 DR6
        let code = crate::entry::user_trap_fixup(f, &mut c.error, &mut c.cr2);
        ak_return_to_kernel(code)
    }
}

/// 打开 SYSCALL/SYSRET：EFER.SCE、STAR（段选择子）、LSTAR（入口）、FMASK（进内核时清 IF/TF/DF/AC）。
/// 这些 MSR 每个 CPU 各有一份，每个 CPU 上线时都要调一次。KERNEL_GS_BASE 清零：用户态的 GS 基址是 0。
pub fn init() {
    use crate::io::{rdmsr, wrmsr};
    unsafe {
        wrmsr(0xC000_0102, 0);
        wrmsr(0xC000_0080, rdmsr(0xC000_0080) | 1);
        wrmsr(
            0xC000_0081,
            (crate::gdt::STAR_USER_BASE as u64) << 48 | (crate::gdt::KCODE as u64) << 32,
        );
        // 入口是别名地址：SYSCALL 进来时 CR3 还是进程的
        wrmsr(
            0xC000_0082,
            crate::paging::alias(ak_syscall_entry as *const () as u64),
        );
        wrmsr(0xC000_0084, 0x4_0700);
    }
}

/// 进程陷入内核的原因。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Trap {
    Syscall,
    /// 被中断打断了（时钟中断：时间片到了；或者设备中断）
    Preempt,
    /// CPU 异常：向量、错误码、缺页地址、出错的指令地址
    Fault {
        vector: u64,
        error: u64,
        cr2: u64,
        rip: u64,
    },
}

/// 用户态的 x87/SSE 状态（`fxsave` 的 512 字节）
#[repr(C, align(16))]
#[derive(Clone)]
pub struct Fx(pub [u8; 512]);

impl Fx {
    /// 初始的 x87/SSE 状态：FCW = 0x37F，MXCSR = 0x1F80
    pub fn initial() -> Box<Fx> {
        let mut f = Box::new(Fx([0; 512]));
        f.0[0..2].copy_from_slice(&0x037Fu16.to_le_bytes());
        f.0[24..28].copy_from_slice(&0x1F80u32.to_le_bytes());
        f
    }
}

/// 一个用户态线程的现场：寄存器、x87/SSE 状态、FS 基址、用掉的 CPU。几个线程可以共用一个地址空间
/// （Linux 的 CLONE_VM 线程，见 linux.rs），进用户态时给出那个地址空间的 CR3。
pub struct UThread {
    pub ctx: Box<UserCtx>,
    pub fx: Box<Fx>,
    pub fs_base: u64,
    /// 用户态的 GS 基址（`arch_prctl(ARCH_SET_GS)`，开了 FSGSBASE 时用户态也能直接写）
    pub gs_base: u64,
    pub cpu_tsc: u64,
}

impl UThread {
    pub fn new() -> UThread {
        UThread {
            ctx: Box::default(),
            fx: Fx::initial(),
            fs_base: 0,
            gs_base: 0,
            cpu_tsc: 0,
        }
    }

    /// 复制一份（fork、clone）：寄存器和 FPU 状态照抄，CPU 时间从零算
    pub fn copy(&self) -> UThread {
        UThread {
            ctx: self.ctx.clone(),
            fx: Box::new((*self.fx).clone()),
            fs_base: self.fs_base,
            gs_base: self.gs_base,
            cpu_tsc: 0,
        }
    }

    /// 在地址空间 `asp` 里进用户态跑，直到陷入
    pub fn enter(&mut self, asp: &AddressSpace, slice_ms: u64) -> Trap {
        let (t, tsc) = enter_raw(
            &mut self.ctx,
            &mut self.fx,
            &mut self.fs_base,
            &mut self.gs_base,
            asp,
            slice_ms,
            ak_enter_user,
            true,
        );
        self.cpu_tsc += tsc;
        t
    }

    pub fn cpu_us(&self) -> u64 {
        self.cpu_tsc * 1000 / crate::clock::tsc_per_ms().max(1)
    }
}

impl Default for UThread {
    fn default() -> Self {
        UThread::new()
    }
}

/// 进用户态的实现：返回陷入的原因和这次在用户态的 TSC 周期。`entry` 是进用户态的汇编，`check_rip` 时先检查
/// 返回地址是规范地址（不是的话不进用户态，直接按 #GP 杀进程：Intel 上 iretq 到非规范地址在 ring 0 出 #GP）。
pub fn enter_raw(
    ctx: &mut UserCtx,
    fx: &mut Fx,
    fs_base: &mut u64,
    gs_base: &mut u64,
    asp: &AddressSpace,
    slice_ms: u64,
    entry: EnterFn,
    check_rip: bool,
) -> (Trap, u64) {
    use core::sync::atomic::Ordering;
    if check_rip && !crate::entry::canonical(ctx.rip) {
        return (
            Trap::Fault {
                vector: 13,
                error: crate::entry::BAD_RIP,
                cr2: 0,
                rip: ctx.rip,
            },
            0,
        );
    }
    // 只保留用户能改的标志位，强制 IF=1、IOPL=0
    ctx.rflags = (ctx.rflags & 0xCD5) | 0x202;
    let fxp = fx.0.as_mut_ptr();
    // 从装 CR3 到 iretq、从陷入回来到换回内核的 CR3 都关着中断：这个线程不会在中途被换走
    //（每 CPU 数据里记的调用点和现场指针都是这个 CPU 的）
    let irq = crate::sync::irq_save();
    // 进程的 CR3 由进用户态的汇编最后装上（之前要用的内核数据在进程的页表里没有）
    let pc = crate::sched::this_percpu();
    // 奇数：这个 CPU 在用户态跑着这个 CR3（TLB 击落看它，见 [`shootdown`]）。先置位再看地址空间改没改过：
    // 改映射的一方先改代数（`AddressSpace::changed`）再看这个计数，两边总有一方看到另一方
    // user_cr3 先放页表地址（击落的一方看到计数是奇数时也看得到它），算好 PCID 和要不要刷以后再换成最终的值
    pc.user_cr3 = asp.cr3();
    pc.user_seq.fetch_add(1, Ordering::SeqCst);
    pc.user_cr3 = user_cr3(asp);
    unsafe { core::arch::asm!("fxrstor64 [{}]", in(reg) fxp, options(nostack)) };
    if slice_ms > 0 {
        crate::utimer::arm(slice_ms);
    }
    // IA32_FS_BASE：内核不用 FS，每次都写成这个线程的（别的线程留下的值不会漏过来）
    unsafe { crate::io::wrmsr(0xC000_0100, *fs_base) };
    // 用户的 GS 基址在内核态时放在 KERNEL_GS_BASE 里（回用户态的 swapgs 把它换进 GS）
    let fsgs = crate::entry::fsgsbase_on();
    if fsgs || *gs_base != 0 {
        unsafe { crate::io::wrmsr(0xC000_0102, *gs_base) };
    }
    let t0 = crate::clock::rdtsc();
    let code = unsafe { entry(ctx) };
    // 开了 FSGSBASE 时用户态可能自己改了 FS / GS 基址（wrfsbase / wrgsbase）：存回线程，下次进用户态再装上
    if fsgs || *gs_base != 0 {
        unsafe {
            if fsgs {
                *fs_base = crate::io::rdmsr(0xC000_0100);
            }
            *gs_base = crate::io::rdmsr(0xC000_0102);
            crate::io::wrmsr(0xC000_0102, 0);
        }
    }
    crate::entry::after_user(ctx);
    let used = crate::clock::rdtsc().wrapping_sub(t0);
    crate::sched::this_percpu()
        .user_seq
        .fetch_add(1, Ordering::SeqCst);
    crate::utimer::disarm();
    unsafe { core::arch::asm!("fxsave64 [{}]", in(reg) fxp, options(nostack)) };
    // 入口汇编已经换回内核的 CR3；万一没有（不该发生）也在开中断之前换上
    if crate::paging::read_cr3() != crate::paging::kernel_cr3() {
        crate::paging::load_kernel_cr3();
    }
    crate::sync::irq_restore(irq);
    let t = match code {
        TRAP_SYSCALL => Trap::Syscall,
        // 32 以上是中断（时钟中断、时间片计时器、设备中断）：进程没出错，只是被打断了
        c if c >= 32 => Trap::Preempt,
        vector => Trap::Fault {
            vector,
            error: ctx.error,
            cr2: ctx.cr2,
            rip: ctx.rip,
        },
    };
    (t, used)
}

/// 每个 CPU 上每个 PCID 现在装着哪个地址空间的哪一代映射
static mut PCID_TAB: [[(u64, u64); PCIDS]; crate::sched::MAX_CPUS] =
    [[(0, 0); PCIDS]; crate::sched::MAX_CPUS];
/// 用户地址空间用 PCID 1..=PCIDS（0 是内核的）：编号取模，撞了就刷一次
const PCIDS: usize = 63;
/// 回用户态时 TLB 项还能用（不刷）/ 要刷的次数
pub static PCID_KEEP: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
pub static PCID_FLUSH: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// 进用户态要装的 CR3：开了 PCID 时带上这个地址空间的 PCID；这个 CPU 上这个 PCID 装的正是这个地址空间、
/// 映射也没改过时置第 63 位（不刷 TLB），否则让 CPU 刷掉这个 PCID 的旧项。关着中断调。
fn user_cr3(asp: &AddressSpace) -> u64 {
    use core::sync::atomic::Ordering;
    let cr3 = asp.cr3();
    if !crate::paging::pcid_on() {
        return cr3;
    }
    let slot = (asp.id % PCIDS as u64) as usize;
    let gen = asp.gen.load(Ordering::SeqCst);
    let c = crate::sched::this_cpu();
    let e = unsafe { &mut (*core::ptr::addr_of_mut!(PCID_TAB))[c][slot] };
    let pcid = slot as u64 + 1;
    if *e == (asp.id, gen) {
        PCID_KEEP.fetch_add(1, Ordering::Relaxed);
        cr3 | pcid | (1 << 63)
    } else {
        *e = (asp.id, gen);
        PCID_FLUSH.fetch_add(1, Ordering::Relaxed);
        cr3 | pcid
    }
}

/// TLB 击落：地址空间 `cr3` 拆了映射或者降了权限之后（页还没还给帧分配器）调。别的 CPU 正在用户态跑
/// 这个地址空间的（同一个进程的线程），给它发调度 IPI：它陷入内核时换 CR3、TLB 跟着刷掉；
/// 等到它离开用户态（每 CPU 的 `user_seq` 变了）才返回。在内核态的 CPU 下次进用户态时装 CR3，本来就会刷。
pub fn shootdown(cr3: u64) {
    use core::sync::atomic::Ordering;
    let me = crate::sched::this_cpu();
    let n = crate::sched::ncpus();
    let mut wait: Vec<(usize, u64)> = Vec::new();
    for c in 0..n {
        if c == me {
            continue;
        }
        let pc = crate::sched::cpu(c);
        let seq = pc.user_seq.load(Ordering::SeqCst);
        if seq & 1 == 1 && pc.user_cr3 & 0x000F_FFFF_FFFF_F000 == cr3 {
            crate::apic::send_ipi(pc.apic_id, crate::apic::VEC_RESCHED);
            wait.push((c, seq));
        }
    }
    let deadline = crate::clock::millis() + 1000;
    for (c, seq) in wait {
        while crate::sched::cpu(c).user_seq.load(Ordering::SeqCst) == seq
            && crate::clock::millis() < deadline
        {
            core::hint::spin_loop();
        }
    }
}

/// 别的 CPU 上正在用户态跑地址空间 `cr3` 的线程：发调度 IPI 让它马上回到内核（不等它；有挂起的信号、
/// 要结束时，它回到自己的内核线程就去处理，不用等下一个时钟中断）。返回发了几个
pub fn kick_user(cr3: u64) -> usize {
    use core::sync::atomic::Ordering;
    let me = crate::sched::this_cpu();
    let mut k = 0;
    for c in 0..crate::sched::ncpus() {
        if c == me {
            continue;
        }
        let pc = crate::sched::cpu(c);
        if pc.user_seq.load(Ordering::SeqCst) & 1 == 1 && pc.user_cr3 & 0x000F_FFFF_FFFF_F000 == cr3
        {
            crate::apic::send_ipi(pc.apic_id, crate::apic::VEC_RESCHED);
            k += 1;
        }
    }
    KICKS.fetch_add(k as u64, Ordering::Relaxed);
    k
}

/// [`kick_user`] 发过几个 IPI（统计）
pub static KICKS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// 栈顶（用户地址空间最高处往下留 64 KiB 空洞）和大小
pub const STACK_TOP: u64 = USER_TOP - 0x1_0000;
pub const STACK_PAGES: u64 = 32;
/// `mem_grow` 的堆从这里往上长
pub const HEAP_BASE: u64 = 0x0000_1000_0000_0000;

static NEXT_PID: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(1);

/// 新的进程号 / 线程号（和进程共用一个编号空间，整个节点不重复）
pub fn next_pid() -> u32 {
    NEXT_PID.fetch_add(1, core::sync::atomic::Ordering::Relaxed)
}

/// vDSO 在 `binary` 程序里的位置（数据页，ELF 映像在下一页；auxv 的 AT_SYSINFO_EHDR 给出映像的地址）
pub const VDSO_BASE: u64 = STACK_TOP - 0x1000_0000;
/// auxv 的类型
const AT_PAGESZ: u64 = 6;
const AT_ENTRY: u64 = 9;
const AT_SYSINFO_EHDR: u64 = 33;
/// 线程控制块（TCB）的大小：第一个字是线程指针自己（x86_64 的 TLS variant II），留 64 字节
const TCB_SIZE: u64 = 64;

pub struct Process {
    pub pid: u32,
    pub asp: AddressSpace,
    pub ctx: Box<UserCtx>,
    fx: Box<Fx>,
    pub heap_end: u64,
    /// 内存上限（页，0 不限）
    pub mem_limit: u64,
    /// 用掉的 CPU 时间（TSC 周期）
    pub cpu_tsc: u64,
    pub uid: u32,
    pub gid: u32,
    /// 用户态的 FS 基址（Linux 程序用 arch_prctl(ARCH_SET_FS) 设的 TLS 指针；每次进用户态写进 MSR）
    pub fs_base: u64,
    pub gs_base: u64,
    /// 堆（`grow`）和栈里答应了、还没碰过的页（按需分页：第一次访问时缺页才分配；内存上限按
    /// “已经映射的 + 答应了还没映射的”检查，和 overcommit 的严格模式一样，所以 grow 照旧在超出上限时失败）
    pub lazy: u64,
    /// 程序的 `PT_TLS`（线程局部存储的模板）：每个线程一份，见 [`Process::new_tls`]
    pub tls: Option<crate::elf::Tls>,
    /// vDSO 的 ELF 映像地址（0：没映射）
    pub vdso: u64,
    /// 映像里可写的段（fork 以后写时复制的页只有在这里、堆里、栈里才复制成可写的，`.text` / `.rodata` 照旧只读）
    pub wsegs: Vec<(u64, u64)>,
}

#[derive(Debug)]
pub enum SpawnErr {
    NoMemory,
    OverLimit,
    Bad(String),
}

impl Process {
    /// 装载 ELF、建栈（SysV 风格：argc、argv、envp、auxv），准备好第一次进入用户态。
    pub fn spawn(
        elf: &[u8],
        argv: &[&str],
        envp: &[&str],
        mem_limit: u64,
    ) -> Result<Process, SpawnErr> {
        let asp = AddressSpace::new().ok_or(SpawnErr::NoMemory)?;
        let mut p = Process {
            pid: NEXT_PID.fetch_add(1, core::sync::atomic::Ordering::Relaxed),
            asp,
            ctx: Box::default(),
            fx: Fx::initial(),
            heap_end: HEAP_BASE,
            mem_limit: mem_limit.div_ceil(4096),
            cpu_tsc: 0,
            uid: 0,
            gid: 0,
            fs_base: 0,
            gs_base: 0,
            lazy: STACK_PAGES,
            tls: None,
            vdso: 0,
            wsegs: Vec::new(),
        };
        let img = crate::elf::load(elf, &mut p.asp).map_err(|e| {
            if e.contains("out of memory") {
                SpawnErr::NoMemory
            } else {
                SpawnErr::Bad(e)
            }
        })?;
        p.tls = img.tls;
        p.wsegs = img.writable.clone();
        // vDSO（和 Linux 程序共用同一份物理页：时间在用户态算，见 vdso.rs）
        p.vdso = crate::vdso::map_plain(&mut p.asp, VDSO_BASE).unwrap_or(0);
        // 主线程的 TLS 块
        if p.tls.is_some() {
            p.fs_base = p.new_tls().map_err(|_| SpawnErr::OverLimit)?;
        }
        // 栈（STACK_PAGES 页）按需分配：下面写 argv / envp 时碰到的页才映射
        p.check_limit()?;
        // 栈布局（从高往低）：字符串区、对齐、auxv(AT_NULL)、envp、NULL、argv、NULL、argc
        let mut sp = STACK_TOP;
        let ptrs = |list: &[&str], sp: &mut u64, p: &mut Process| -> Result<Vec<u64>, SpawnErr> {
            let mut v = Vec::new();
            for s in list {
                *sp -= s.len() as u64 + 1;
                let mut b = Vec::from(s.as_bytes());
                b.push(0);
                p.write_user(*sp, &b).map_err(|_| SpawnErr::OverLimit)?;
                v.push(*sp);
            }
            Ok(v)
        };
        let total: usize = argv.iter().chain(envp).map(|s| s.len() + 1).sum();
        if total > 64 * 1024 {
            return Err(SpawnErr::Bad(
                "arguments and environment are larger than 64 KiB".into(),
            ));
        }
        let av = ptrs(argv, &mut sp, &mut p)?;
        let ev = ptrs(envp, &mut sp, &mut p)?;
        let mut aux: Vec<u64> = alloc::vec![AT_PAGESZ, 4096, AT_ENTRY, img.entry];
        if p.vdso != 0 {
            aux.extend([AT_SYSINFO_EHDR, p.vdso]);
        }
        let words = 1 + av.len() + 1 + ev.len() + 1 + aux.len() + 2;
        sp = (sp - words as u64 * 8) & !15;
        let mut w: Vec<u64> = Vec::with_capacity(words);
        w.push(av.len() as u64);
        w.extend(&av);
        w.push(0);
        w.extend(&ev);
        w.push(0);
        w.extend(&aux);
        w.extend([0, 0]); // AT_NULL
        let bytes: Vec<u8> = w.iter().flat_map(|x| x.to_le_bytes()).collect();
        p.write_user(sp, &bytes).map_err(|_| SpawnErr::OverLimit)?;
        p.ctx.rip = img.entry;
        p.ctx.rsp = sp;
        p.ctx.rdi = av.len() as u64;
        p.ctx.rsi = sp + 8;
        p.ctx.rflags = 0x202;
        Ok(p)
    }

    /// 已经用掉的内存（页：映射的页 + 页表；fork 以后从父进程借来、还没写过的页和 vDSO 不算）
    pub fn mem_pages(&self) -> u64 {
        self.asp.charged()
    }

    /// 写时复制的 fork：新进程和这个共用所有的页（可写的私有页两边都改成只读、谁先写谁复制），
    /// 堆和栈里答应了还没碰的页子进程也照样答应。寄存器在调用方的线程里（[`UThread::copy`]）。
    pub fn fork(&mut self) -> Option<Process> {
        let (asp, _) = self.asp.clone_cow()?;
        Some(Process {
            pid: next_pid(),
            asp,
            ctx: Box::default(),
            fx: Fx::initial(),
            heap_end: self.heap_end,
            mem_limit: self.mem_limit,
            cpu_tsc: 0,
            uid: self.uid,
            gid: self.gid,
            fs_base: 0,
            gs_base: 0,
            lazy: self.lazy,
            tls: self.tls,
            vdso: self.vdso,
            wsegs: self.wsegs.clone(),
        })
    }

    /// 这一页本来是不是可写的（映像的可写段、堆、栈）
    pub fn writable_at(&self, va: u64) -> bool {
        let page = va & !4095;
        (HEAP_BASE..self.heap_end).contains(&page)
            || (STACK_TOP - STACK_PAGES * 4096..STACK_TOP).contains(&page)
            || self.wsegs.iter().any(|&(s, e)| (s..e).contains(&page))
    }

    /// 给一个新线程做一块 TLS（x86_64 的 variant II）：从堆上要一段，低处按对齐放 `PT_TLS` 的初始内容
    ///（`.tdata` 抄过来、`.tbss` 清零），紧接着是线程控制块，它的第一个字是它自己的地址。返回线程指针
    ///（FS 基址）。程序没有 `PT_TLS` 时只有线程控制块。
    pub fn new_tls(&mut self) -> Result<u64, ()> {
        let (memsz, align, filesz, vaddr) = match self.tls {
            Some(t) => (t.memsz, t.align.max(16), t.filesz, t.vaddr),
            None => (0, 16, 0, 0),
        };
        let blk = memsz.div_ceil(align) * align;
        let base = self.grow(blk + TCB_SIZE + align).map_err(|_| ())?;
        // 线程指针要按 align 对齐，TLS 块在它下面
        let tp = (base + blk + align - 1) & !(align - 1);
        let start = tp - blk;
        if filesz > 0 {
            let init = self.read_user(vaddr, filesz as usize).ok_or(())?;
            self.write_user(start, &init)?;
        }
        self.write_user(tp, &tp.to_le_bytes())?;
        Ok(tp)
    }

    /// 用户态缺页：堆和栈里没碰过的页补上（按需分页），写时复制的页第一次写时复制一份（fork 以后）。
    /// 返回 true 表示处理好了、接着跑。
    pub fn fault(&mut self, cr2: u64, error: u64) -> bool {
        // 取指令（第 4 位）不补页
        if error & 16 != 0 {
            return false;
        }
        if error & 1 == 0 {
            return self.fault_in(cr2);
        }
        // 页在，写的时候缺页：写时复制（只读的段照样只读：那是真的段错误）
        if error & 2 != 0 && self.writable_at(cr2) {
            return matches!(self.asp.break_cow(cr2 & !4095, true), Ok(true));
        }
        false
    }

    fn check_limit(&self) -> Result<(), SpawnErr> {
        if self.mem_limit > 0 && self.mem_pages() + self.lazy > self.mem_limit {
            return Err(SpawnErr::OverLimit);
        }
        Ok(())
    }

    /// 按需分页：`va` 落在堆（`grow` 答应的范围）或栈里、还没映射，就补一页清零的可写内存。
    /// 返回 true 表示这一页现在映射着。
    pub fn fault_in(&mut self, va: u64) -> bool {
        let page = va & !4095;
        if self.asp.translate(page).is_some() {
            return true;
        }
        let in_heap = (HEAP_BASE..self.heap_end).contains(&page);
        let in_stack = (STACK_TOP - STACK_PAGES * 4096..STACK_TOP).contains(&page);
        if !in_heap && !in_stack {
            return false;
        }
        if self.asp.map_new(page, W | NX).is_err() {
            return false;
        }
        self.lazy = self.lazy.saturating_sub(1);
        true
    }

    /// 系统调用要访问的用户内存：堆和栈里还没碰过的页先补上
    fn touch(&mut self, va: u64, len: usize) {
        let Some(end) = va.checked_add(len as u64) else {
            return;
        };
        let mut a = va & !4095;
        while a < end {
            if !self.fault_in(a) {
                return;
            }
            a += 4096;
        }
    }

    /// 进用户态跑，直到陷入。`slice_ms` 是这次的时间片（0 表示不设计时器）。
    pub fn enter(&mut self, slice_ms: u64) -> Trap {
        self.enter_via(slice_ms, ak_enter_user, true)
    }

    /// [`Process::enter`] 的实现：`entry` 是进用户态的汇编，`check_rip` 时先检查返回地址是规范地址。
    /// edgetest 用别的 `entry` / 关掉检查来测 iretq 出错时的修复（entry.rs）。
    pub fn enter_via(&mut self, slice_ms: u64, entry: EnterFn, check_rip: bool) -> Trap {
        let (t, tsc) = enter_raw(
            &mut self.ctx,
            &mut self.fx,
            &mut self.fs_base,
            &mut self.gs_base,
            &self.asp,
            slice_ms,
            entry,
            check_rip,
        );
        self.cpu_tsc += tsc;
        t
    }

    /// 从用户内存读 `len` 字节：每一页都必须是映射了的用户页（堆和栈里没碰过的页先补上），否则返回 None（EFAULT）。
    pub fn read_user(&mut self, va: u64, len: usize) -> Option<Vec<u8>> {
        if len > 16 << 20 {
            return None;
        }
        self.touch(va, len);
        let mut out = Vec::with_capacity(len);
        let mut a = va;
        while out.len() < len {
            let (pa, _) = self.asp.translate(a)?;
            let n = (4096 - (a % 4096) as usize).min(len - out.len());
            out.extend_from_slice(unsafe { core::slice::from_raw_parts(pa as *const u8, n) });
            a = a.checked_add(n as u64)?;
        }
        Some(out)
    }

    /// 写用户内存：每一页都必须是映射了的、可写的用户页。
    pub fn write_user(&mut self, va: u64, data: &[u8]) -> Result<(), ()> {
        self.touch(va, data.len());
        let mut done = 0;
        while done < data.len() {
            let a = va.checked_add(done as u64).ok_or(())?;
            let (mut pa, f) = self.asp.translate(a).ok_or(())?;
            if f & W == 0 {
                // 写时复制的页（fork 以后）：先复制一份自己的
                if !self.writable_at(a) {
                    return Err(());
                }
                match self.asp.break_cow(a & !4095, true) {
                    Ok(true) => pa = self.asp.translate(a).ok_or(())?.0,
                    _ => return Err(()),
                }
            }
            let n = (4096 - (a % 4096) as usize).min(data.len() - done);
            unsafe { core::ptr::copy_nonoverlapping(data[done..].as_ptr(), pa as *mut u8, n) };
            done += n;
        }
        Ok(())
    }

    /// 扩大堆：答应 `bytes`（向上取整到页）清零的可写内存，返回这段的起始地址。页不马上分配：
    /// 第一次访问时缺页补上（[`Process::fault_in`]）。答应的加上已经映射的超过内存上限时失败。
    pub fn grow(&mut self, bytes: u64) -> Result<u64, MapErr> {
        let pages = bytes.div_ceil(4096);
        if pages > (1 << 22) {
            return Err(MapErr::NoMemory);
        }
        if self.mem_limit > 0 && self.mem_pages() + self.lazy + pages > self.mem_limit {
            return Err(MapErr::NoMemory);
        }
        let start = self.heap_end;
        self.heap_end += pages * 4096;
        self.lazy += pages;
        Ok(start)
    }
}

// ------------------------------------------------------------------ task 接口

/// 进程的调度状态。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum State {
    Ready,
    /// 睡到这个时刻（毫秒时钟）
    Sleeping(u64),
    Exited(i32),
}

/// 最小的 task 接口：spawn / block / wake / yield。现在由进程运行时在节点 agent 的主循环里驱动
/// （协作式：系统调用和时间片计时器处让出）；kernel-cpu 的抢占式调度器合并时实现同一组操作即可。
pub struct Sched {
    pub procs: Vec<(Process, State)>,
}

impl Sched {
    pub const fn new() -> Sched {
        Sched { procs: Vec::new() }
    }
    pub fn spawn(&mut self, p: Process) -> u32 {
        let pid = p.pid;
        self.procs.push((p, State::Ready));
        pid
    }
    pub fn get(&mut self, pid: u32) -> Option<&mut (Process, State)> {
        self.procs.iter_mut().find(|(p, _)| p.pid == pid)
    }
    pub fn block(&mut self, pid: u32, until_ms: u64) {
        if let Some(e) = self.get(pid) {
            e.1 = State::Sleeping(until_ms);
        }
    }
    /// 睡够了的进程变回就绪。
    pub fn wake(&mut self, now_ms: u64) {
        for (_, s) in self.procs.iter_mut() {
            if let State::Sleeping(t) = *s {
                if now_ms >= t {
                    *s = State::Ready;
                }
            }
        }
    }
    /// 让出：下一个就绪的进程（轮转）。
    pub fn next_ready(&mut self, after: u32) -> Option<u32> {
        let n = self.procs.len();
        let start = self
            .procs
            .iter()
            .position(|(p, _)| p.pid == after)
            .map_or(0, |i| i + 1);
        (0..n)
            .map(|k| &self.procs[(start + k) % n])
            .find(|(_, s)| *s == State::Ready)
            .map(|(p, _)| p.pid)
    }
    pub fn remove(&mut self, pid: u32) -> Option<Process> {
        let i = self.procs.iter().position(|(p, _)| p.pid == pid)?;
        Some(self.procs.remove(i).0)
    }
}
