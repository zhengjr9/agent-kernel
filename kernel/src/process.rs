//! 用户进程：ring 3、独立的地址空间（每个进程一个 CR3），SYSCALL 进内核。
//!
//! 运行模型是“跑到陷入为止”：[`Process::enter`] 装上进程的 CR3、开中断、`iretq` 进用户态，
//! 用户程序做系统调用（SYSCALL）、出异常、或者时间片计时器到点时，现场存进进程的 [`UserCtx`]，
//! 控制流回到 `enter` 的调用者并返回一个 [`Trap`]。内核这一侧（syscall.rs 的进程运行时）决定
//! 处理系统调用后接着跑、让出给节点 agent（心跳、控制面消息）、还是杀掉进程。
//! 这样进程在现在的单核轮询主循环上协作地运行；task 接口（spawn / block / wake / yield，见 [`Sched`]）
//! 很小，kernel-cpu 那边的抢占式调度器合并时可以直接接管：每个进程有自己的上下文，
//! 进内核用的是 TSS.RSP0 的陷入栈和 `ak_kernel_rsp` 里存的调用点，换成每个 CPU 一份即可。
//!
//! 隔离：用户页只映射在 PML4 第 1–255 项（带 U 位），内核的恒等映射在第 0 项、不带 U 位，
//! 用户态读写或执行内核地址都是缺页，进程被杀；不同进程的 CR3 不同，看不到彼此的页。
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
    .global ak_enter_user
ak_enter_user:
    push rbx
    push rbp
    push r12
    push r13
    push r14
    push r15
    mov [rip + ak_kernel_rsp], rsp
    mov [rip + ak_cur_ctx], rdi
    push 0x33
    push qword ptr [rdi + 128]
    push qword ptr [rdi + 136]
    push 0x3b
    push qword ptr [rdi + 120]
    mov rax, [rdi + 0]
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
    iretq

    // SYSCALL 入口（LSTAR）：rcx = 用户 rip，r11 = 用户 rflags，rsp 还是用户栈，中断已被 FMASK 关掉。
    // 借 rsp 指向当前进程的上下文来保存寄存器（NMI 用 IST，不会踩到这里）。
    .global ak_syscall_entry
ak_syscall_entry:
    mov [rip + ak_scratch_rsp], rsp
    mov rsp, [rip + ak_cur_ctx]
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
    mov rax, [rip + ak_scratch_rsp]
    mov [rsp + 128], rax
    mov eax, 0x100
    jmp 2f

    // 异常 / 中断路径（idt.rs 的 ak_user_trap 存好现场后调用）：rdi = 陷入码
    .global ak_return_to_kernel
ak_return_to_kernel:
    mov rax, rdi
2:
    mov rsp, [rip + ak_kernel_rsp]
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

    .section .bss
    .balign 8
    .global ak_kernel_rsp
ak_kernel_rsp:
    .skip 8
    .global ak_cur_ctx
ak_cur_ctx:
    .skip 8
ak_scratch_rsp:
    .skip 8
"#
);

extern "C" {
    fn ak_enter_user(ctx: *mut UserCtx) -> u64;
    fn ak_return_to_kernel(code: u64) -> !;
    fn ak_syscall_entry();
    static mut ak_cur_ctx: *mut UserCtx;
}

/// 用户态陷入（idt.rs 的汇编桩在 CS 的 RPL = 3 时调过来）：现场存进当前进程，回到 enter 的调用点。
#[no_mangle]
extern "C" fn ak_user_trap(f: &crate::idt::Frame) -> ! {
    unsafe {
        let c = &mut *ak_cur_ctx;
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
        if f.vector == crate::idt::VEC_UTIMER as u64 {
            crate::utimer::eoi();
        }
        ak_return_to_kernel(f.vector)
    }
}

/// 打开 SYSCALL/SYSRET：EFER.SCE、STAR（段选择子）、LSTAR（入口）、FMASK（进内核时清 IF/TF/DF/AC）。
pub fn init() {
    use crate::io::{rdmsr, wrmsr};
    unsafe {
        wrmsr(0xC000_0080, rdmsr(0xC000_0080) | 1);
        wrmsr(
            0xC000_0081,
            (crate::gdt::STAR_USER_BASE as u64) << 48 | (crate::gdt::KCODE as u64) << 32,
        );
        wrmsr(0xC000_0082, ak_syscall_entry as *const () as u64);
        wrmsr(0xC000_0084, 0x4_0700);
    }
}

/// 进程陷入内核的原因。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Trap {
    Syscall,
    /// 时间片到了
    Preempt,
    /// CPU 异常：向量、错误码、缺页地址、出错的指令地址
    Fault {
        vector: u64,
        error: u64,
        cr2: u64,
        rip: u64,
    },
}

#[repr(C, align(16))]
struct Fx([u8; 512]);

/// 栈顶（用户地址空间最高处往下留 64 KiB 空洞）和大小
pub const STACK_TOP: u64 = USER_TOP - 0x1_0000;
pub const STACK_PAGES: u64 = 32;
/// `mem_grow` 的堆从这里往上长
pub const HEAP_BASE: u64 = 0x0000_1000_0000_0000;

static mut NEXT_PID: u32 = 1;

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
            pid: unsafe {
                NEXT_PID += 1;
                NEXT_PID - 1
            },
            asp,
            ctx: Box::default(),
            fx: Box::new(Fx([0; 512])),
            heap_end: HEAP_BASE,
            mem_limit: mem_limit.div_ceil(4096),
            cpu_tsc: 0,
            uid: 0,
            gid: 0,
        };
        // 初始的 x87/SSE 状态：FCW = 0x37F，MXCSR = 0x1F80
        p.fx.0[0..2].copy_from_slice(&0x037Fu16.to_le_bytes());
        p.fx.0[24..28].copy_from_slice(&0x1F80u32.to_le_bytes());
        let img = crate::elf::load(elf, &mut p.asp).map_err(|e| {
            if e.contains("out of memory") {
                SpawnErr::NoMemory
            } else {
                SpawnErr::Bad(e)
            }
        })?;
        p.check_limit()?;
        for i in 0..STACK_PAGES {
            p.asp
                .map_new(STACK_TOP - (i + 1) * 4096, W | NX)
                .map_err(|_| SpawnErr::NoMemory)?;
        }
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
        let words = 1 + av.len() + 1 + ev.len() + 1 + 2;
        sp = (sp - words as u64 * 8) & !15;
        let mut w: Vec<u64> = Vec::with_capacity(words);
        w.push(av.len() as u64);
        w.extend(&av);
        w.push(0);
        w.extend(&ev);
        w.push(0);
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

    /// 已经用掉的内存（页：映射的页 + 页表）
    pub fn mem_pages(&self) -> u64 {
        self.asp.pages + self.asp.tables
    }

    fn check_limit(&self) -> Result<(), SpawnErr> {
        if self.mem_limit > 0 && self.mem_pages() > self.mem_limit {
            return Err(SpawnErr::OverLimit);
        }
        Ok(())
    }

    /// 进用户态跑，直到陷入。`slice_ms` 是这次的时间片（0 表示不设计时器）。
    pub fn enter(&mut self, slice_ms: u64) -> Trap {
        // 只保留用户能改的标志位，强制 IF=1、IOPL=0
        self.ctx.rflags = (self.ctx.rflags & 0xCD5) | 0x202;
        let fx = self.fx.0.as_mut_ptr();
        crate::paging::load_cr3(self.asp.cr3());
        unsafe { core::arch::asm!("fxrstor64 [{}]", in(reg) fx, options(nostack)) };
        if slice_ms > 0 {
            crate::utimer::arm(slice_ms);
        }
        let t0 = crate::clock::rdtsc();
        let code = unsafe { ak_enter_user(&mut *self.ctx) };
        self.cpu_tsc += crate::clock::rdtsc().wrapping_sub(t0);
        crate::utimer::disarm();
        unsafe { core::arch::asm!("fxsave64 [{}]", in(reg) fx, options(nostack)) };
        crate::paging::load_kernel_cr3();
        match code {
            TRAP_SYSCALL => Trap::Syscall,
            c if c == crate::idt::VEC_UTIMER as u64 => Trap::Preempt,
            vector => Trap::Fault {
                vector,
                error: self.ctx.error,
                cr2: self.ctx.cr2,
                rip: self.ctx.rip,
            },
        }
    }

    pub fn cpu_us(&self) -> u64 {
        self.cpu_tsc * 1000 / crate::clock::tsc_per_ms().max(1)
    }

    /// 从用户内存读 `len` 字节：每一页都必须是映射了的用户页，否则返回 None（EFAULT）。
    pub fn read_user(&self, va: u64, len: usize) -> Option<Vec<u8>> {
        if len > 16 << 20 {
            return None;
        }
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
        let mut done = 0;
        while done < data.len() {
            let a = va.checked_add(done as u64).ok_or(())?;
            let (pa, f) = self.asp.translate(a).ok_or(())?;
            if f & W == 0 {
                return Err(());
            }
            let n = (4096 - (a % 4096) as usize).min(data.len() - done);
            unsafe { core::ptr::copy_nonoverlapping(data[done..].as_ptr(), pa as *mut u8, n) };
            done += n;
        }
        Ok(())
    }

    /// 扩大堆：映射 `bytes`（向上取整到页）清零的可写内存，返回这段的起始地址。
    pub fn grow(&mut self, bytes: u64) -> Result<u64, MapErr> {
        let pages = bytes.div_ceil(4096);
        if pages > (1 << 20) {
            return Err(MapErr::NoMemory);
        }
        if self.mem_limit > 0 && self.mem_pages() + pages > self.mem_limit {
            return Err(MapErr::NoMemory);
        }
        let start = self.heap_end;
        for i in 0..pages {
            self.asp.map_new(start + i * 4096, W | NX)?;
            if self.mem_limit > 0 && self.mem_pages() > self.mem_limit {
                return Err(MapErr::NoMemory);
            }
        }
        self.heap_end += pages * 4096;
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
