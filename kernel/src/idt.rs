//! 中断描述符表：256 个向量的汇编桩。
//!
//! - 0–31 是 CPU 异常（`isr_common`）：内核态的异常打印寄存器、缺页原因（含保护页 → 内核栈溢出）、
//!   按帧指针回溯调用栈，有磁盘时写一份崩溃记录（crash.rs），然后停机；
//! - 32–255 是外部中断和 IPI（`irq_common`）：保存全部通用寄存器后调 [`ak_irq`]，按向量分发
//!   （APIC 定时器、调度 IPI、串口、virtio 的 MSI-X，见 `apic.rs` 的向量表），处理完发 EOI，
//!   需要换线程时在这里调 `sched::preempt`（被打断的线程的现场就留在它自己的栈上，换回来时
//!   从这里 `iretq` 接着跑）。每个向量收到多少次中断记在 [`COUNTS`] 里；
//! - 从用户态（CS 的 RPL = 3）进来的异常和中断：桩先 `swapgs`（用户态时 GS 基址是用户的，
//!   内核的每 CPU 数据在 KERNEL_GS_BASE 里），中断照常分发、发 EOI，然后现场存进当前进程的上下文，
//!   回到进入用户态的那个内核调用点（`process::Process::enter` 返回）。用户进程跑在调度器的内核线程里，
//!   所以时钟中断打断用户程序以后，那个线程回到内核再决定让不让出 CPU（见 process.rs）。
//!
//! 桩在高半区的别名地址上执行（IDT 里的门、IDTR 都是别名地址，见 paging.rs）：从用户态进来时 CR3 还是进程的，
//! 里面只有内核的别名。所以每个桩先看 CR3，不是内核的就换上（`IDT_KCR3` 宏），再用绝对地址调 Rust 的
//! 处理函数（处理函数照常在低地址上跑）。非 IST 的向量只有从用户态来（之后不再从这个帧返回，
//! 回到 enter 的调用点）和内核态（CR3 本来就是内核的）两种，所以不用把用户的 CR3 换回去；
//! 回用户态那条 iretq 出错的情况也是按用户态陷入处理。IST 上的向量按值保存、恢复 CR3（entry.rs）。
//!
//! 双重错误 IST1、NMI IST2、机器检查 IST3、#DB IST4（偏执入口，见 entry.rs），每个 CPU 的 TSS 各有一套，
//! 见 gdt.rs。缺页不走 IST：内核栈溢出时缺页的帧压不上去，变成双重错误，在 IST1 上报告。
use core::arch::{asm, global_asm};
use core::sync::atomic::{AtomicU64, Ordering};

global_asm!(
    r#"
    // 在别名地址上执行：CR3 不是内核的（从用户态来）就换成内核的；只用栈上的一个临时位置
    .macro IDT_KCR3
    push rax
    mov rax, cr3
    cmp rax, qword ptr [rip + AK_KERNEL_CR3]
    je 81f
    mov rax, qword ptr [rip + AK_KERNEL_CR3]
    mov cr3, rax
81:
    pop rax
    .endm
    // 用绝对地址调 Rust 的处理函数（低地址；桩自己在别名地址上，rel32 的 call 会落到别名上）
    .macro IDT_CALL f
    mov rax, offset \f
    call rax
    .endm

    .macro ISR_NOERR n
    isr_\n:
        push 0
        push \n
        jmp isr_common
    .endm
    .macro ISR_ERR n
    isr_\n:
        push \n
        jmp isr_common
    .endm
    // IST 上的异常：偏执入口（按 MSR_GS_BASE 的值判断要不要 swapgs，见 entry.rs）
    .macro PARANOID_NOERR n
    isr_\n:
        push 0
        push \n
        jmp ak_paranoid_entry
    .endm
    .macro PARANOID_ERR n
    isr_\n:
        push \n
        jmp ak_paranoid_entry
    .endm

    .section .text
    ISR_NOERR 0
    PARANOID_NOERR 1
    // NMI：自己的入口（嵌套处理，见 entry.rs）
isr_2:
    jmp ak_nmi_entry
    ISR_NOERR 3
    ISR_NOERR 4
    ISR_NOERR 5
    ISR_NOERR 6
    ISR_NOERR 7
    PARANOID_ERR 8
    ISR_NOERR 9
    ISR_ERR 10
    ISR_ERR 11
    ISR_ERR 12
    ISR_ERR 13
    ISR_ERR 14
    ISR_NOERR 15
    ISR_NOERR 16
    ISR_ERR 17
    PARANOID_NOERR 18
    ISR_NOERR 19
    ISR_NOERR 20
    ISR_ERR 21
    ISR_NOERR 22
    ISR_NOERR 23
    ISR_NOERR 24
    ISR_NOERR 25
    ISR_NOERR 26
    ISR_NOERR 27
    ISR_NOERR 28
    ISR_ERR 29
    ISR_ERR 30
    ISR_NOERR 31

    .macro IRQ n
    irq_\n:
        push 0
        push \n
        jmp irq_common
    .endm
    .macro IRQ_ENTRY n
        .quad irq_\n
    .endm
    .altmacro
    .set i, 32
    .rept 224
    IRQ %i
    .set i, i + 1
    .endr

    // 栈上（从低到高）：向量、错误码、rip、cs、rflags、rsp、ss；保存完 15 个通用寄存器后 cs 在 [rsp + 18*8]
irq_common:
    IDT_KCR3
    test qword ptr [rsp + 24], 3
    jz 1f
    swapgs
1:
    push rax
    push rbx
    push rcx
    push rdx
    push rsi
    push rdi
    push rbp
    push r8
    push r9
    push r10
    push r11
    push r12
    push r13
    push r14
    push r15
    mov rdi, rsp
    cld
    test qword ptr [rsp + 18*8], 3
    jnz 5f
    mov rbx, rsp
    and rsp, -16
    IDT_CALL ak_irq
    mov rsp, rbx
    pop r15
    pop r14
    pop r13
    pop r12
    pop r11
    pop r10
    pop r9
    pop r8
    pop rbp
    pop rdi
    pop rsi
    pop rdx
    pop rcx
    pop rbx
    pop rax
    add rsp, 16
    iretq
5:
    // 用户态被中断：分发完回到进程运行时（不返回）
    and rsp, -16
    IDT_CALL ak_user_irq
6:
    hlt
    jmp 6b

isr_common:
    IDT_KCR3
    test qword ptr [rsp + 24], 3
    jnz 3f
    // 内核态：出错的是不是回用户态的那条 iretq（ak_user_iret）？是的话 GS 已经是用户的，
    // 按用户态陷入处理（见 entry.rs 的 ak_bad_iret）
    push rax
    lea rax, [rip + ak_user_iret]
    cmp [rsp + 8 + 16], rax
    pop rax
    jne 1f
    swapgs
    cld
    push rax
    push rbx
    push rcx
    push rdx
    push rsi
    push rdi
    push rbp
    push r8
    push r9
    push r10
    push r11
    push r12
    push r13
    push r14
    push r15
    mov rdi, rsp
    and rsp, -16
    IDT_CALL ak_bad_iret
    ud2
3:
    swapgs
1:
    cld
    push rax
    push rbx
    push rcx
    push rdx
    push rsi
    push rdi
    push rbp
    push r8
    push r9
    push r10
    push r11
    push r12
    push r13
    push r14
    push r15
    mov rdi, rsp
    // 从用户态来的：交给进程运行时（不返回，直接回到 enter 的调用者）
    test qword ptr [rsp + 18*8], 3
    jnz 5f
    // 内核态：预期中的（测试用的 int3）处理完返回，其余的崩溃停机（entry.rs 的 ak_kernel_trap）
    mov rbx, rsp
    and rsp, -16
    IDT_CALL ak_kernel_trap
    mov rsp, rbx
    pop r15
    pop r14
    pop r13
    pop r12
    pop r11
    pop r10
    pop r9
    pop r8
    pop rbp
    pop rdi
    pop rsi
    pop rdx
    pop rcx
    pop rbx
    pop rax
    add rsp, 16
    iretq
5:
    and rsp, -16
    IDT_CALL ak_user_trap
4:
    hlt
    jmp 4b

    .section .rodata
    .balign 8
    .global ak_isr_table
ak_isr_table:
    .irp n, 0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31
    .quad isr_\n
    .endr
    .set i, 32
    .rept 224
    IRQ_ENTRY %i
    .set i, i + 1
    .endr
"#
);

extern "C" {
    static ak_isr_table: [u64; 256];
}

/// 用户程序的时间片计时器（没有周期时钟中断、`irq=poll` 时才用的 LAPIC 一次性计时器，见 utimer.rs）。
/// 0xE0–0xEF 是重映射过的 8259 的向量，所以放在 0xF0
pub const VEC_UTIMER: u8 = 0xF0;
pub const VEC_SPURIOUS: u8 = crate::apic::VEC_SPURIOUS;

#[repr(C)]
pub struct Frame {
    pub r15: u64,
    pub r14: u64,
    pub r13: u64,
    pub r12: u64,
    pub r11: u64,
    pub r10: u64,
    pub r9: u64,
    pub r8: u64,
    pub rbp: u64,
    pub rdi: u64,
    pub rsi: u64,
    pub rdx: u64,
    pub rcx: u64,
    pub rbx: u64,
    pub rax: u64,
    pub vector: u64,
    pub error: u64,
    pub rip: u64,
    pub cs: u64,
    pub rflags: u64,
    pub rsp: u64,
    pub ss: u64,
}

const NAMES: [&str; 32] = [
    "divide error",
    "debug",
    "NMI",
    "breakpoint",
    "overflow",
    "bound range",
    "invalid opcode",
    "device not available",
    "double fault",
    "coproc overrun",
    "invalid TSS",
    "segment not present",
    "stack fault",
    "general protection",
    "page fault",
    "reserved",
    "x87 fp",
    "alignment check",
    "machine check",
    "SIMD fp",
    "virtualization",
    "control protection",
    "reserved",
    "reserved",
    "reserved",
    "reserved",
    "reserved",
    "reserved",
    "hypervisor injection",
    "VMM communication",
    "security",
    "reserved",
];

pub fn name(vector: u64) -> &'static str {
    match vector as u8 {
        VEC_UTIMER => "timer",
        crate::apic::VEC_TIMER => "timer",
        VEC_SPURIOUS => "spurious interrupt",
        v => NAMES.get(v as usize).copied().unwrap_or("interrupt"),
    }
}

/// 缺页错误码的文字说明。
pub fn pf_reason(error: u64) -> &'static str {
    match (error & 1 != 0, error & 2 != 0, error & 16 != 0) {
        (_, _, true) => "instruction fetch",
        (false, false, _) => "read of an unmapped address",
        (false, true, _) => "write to an unmapped address",
        (true, false, _) => "read of a protected page",
        (true, true, _) => "write to a read-only or protected page",
    }
}

#[repr(C, align(16))]
struct Idt([u64; 512]);
static mut IDT: Idt = Idt([0; 512]);

#[repr(C, packed)]
struct Idtr {
    limit: u16,
    base: u64,
}

/// 每个向量收到的中断次数（所有 CPU 加起来）。
pub static COUNTS: [AtomicU64; 256] = [const { AtomicU64::new(0) }; 256];

pub fn count(v: u8) -> u64 {
    COUNTS[v as usize].load(Ordering::Relaxed)
}

/// 一段向量收到的中断次数之和。
pub fn count_range(a: u8, b: u8) -> u64 {
    (a..=b).map(count).sum()
}

/// 设备驱动挂的中断处理函数（中断上下文里跑：只能碰自旋锁保护的数据、唤醒等待者）。
static HANDLERS: crate::sync::SpinLock<[Option<fn(u8)>; 256]> =
    crate::sync::SpinLock::new([None; 256]);

pub fn set_handler(vector: u8, f: fn(u8)) {
    HANDLERS.lock()[vector as usize] = Some(f);
}

/// 按向量分发一个中断（内核态和用户态被打断时都走这里），发 EOI。
fn dispatch(v: u8) {
    COUNTS[v as usize].fetch_add(1, Ordering::Relaxed);
    match v {
        // APIC 伪中断不发 EOI；8259 已经屏蔽，它的伪中断也不发
        VEC_SPURIOUS => {}
        v if (crate::apic::VEC_PIC..crate::apic::VEC_PIC + 16).contains(&v) => {}
        VEC_UTIMER => crate::utimer::eoi(),
        crate::apic::VEC_TIMER => {
            crate::apic::eoi();
            // AMD 上踢 L2 guest 的临时中断（见 apic::kick_at）不当时钟中断算
            if !crate::apic::kick_fired() {
                crate::sched::timer_tick();
            }
        }
        crate::apic::VEC_RESCHED => {
            crate::apic::eoi();
            crate::sched::need_resched();
        }
        v => {
            let h = unsafe { HANDLERS.get_unchecked()[v as usize] };
            if let Some(h) = h {
                h(v);
            }
            crate::apic::eoi();
        }
    }
}

#[no_mangle]
extern "C" fn ak_irq(f: &mut Frame) {
    crate::entry::check_irq_stack(f.rsp);
    dispatch(f.vector as u8);
    // 从中断返回前看要不要换线程（时间片用完、更高优先级的线程醒了）
    crate::sched::preempt();
}

/// 用户态被中断：照常分发，然后回到进程运行时（`Process::enter` 返回 `Trap::Preempt`），
/// 由那个内核线程决定让不让出 CPU。
#[no_mangle]
extern "C" fn ak_user_irq(f: &Frame) -> ! {
    dispatch(f.vector as u8);
    crate::process::user_trap(f)
}

/// 用户态的 CPU 异常：交给进程运行时（杀掉进程），内核照常运行。
#[no_mangle]
extern "C" fn ak_user_trap(f: &Frame) -> ! {
    crate::process::user_trap(f)
}

pub fn init() {
    unsafe {
        let idt = &mut *core::ptr::addr_of_mut!(IDT);
        for (v, &h) in ak_isr_table.iter().enumerate() {
            // 门里是桩的别名地址：用户态时 CR3 里只有内核的别名
            let h = crate::paging::alias(h);
            use crate::entry::{IST_DB, IST_DF, IST_MC, IST_NMI};
            let ist: u64 = match v {
                1 => IST_DB,
                2 => IST_NMI,
                8 => IST_DF,
                18 => IST_MC,
                _ => 0,
            };
            // 中断门：present, type 0xE，DPL 0（int3 是 DPL 3：用户态的 int3 得到 #BP 而不是 #GP）；
            // 选择子 0x08；IST 在 bit 32..34
            let attr: u64 = if v == 3 { 0xee } else { 0x8e };
            idt.0[v * 2] = (h & 0xffff)
                | ((crate::gdt::KCODE as u64) << 16)
                | (ist << 32)
                | (attr << 40)
                | ((h >> 16) & 0xffff) << 48;
            idt.0[v * 2 + 1] = h >> 32;
        }
    }
    load();
}

/// 测试钩子（`crashtest=dfault`）：把一个向量的门设成不存在。之后这个向量的异常在投递时
/// 再出 #NP，两个“contributory”异常叠在一起就是双重错误（IST1）。
pub fn clear_present(v: u8) {
    unsafe {
        let idt = &mut *core::ptr::addr_of_mut!(IDT);
        idt.0[v as usize * 2] &= !(1 << 47);
    }
}

/// 装载 IDT（每个 CPU 各装一次，表是共用的）。
pub fn load() {
    unsafe {
        let idt = &*core::ptr::addr_of!(IDT);
        let r = Idtr {
            limit: (512 * 8 - 1) as u16,
            base: crate::paging::alias(idt.0.as_ptr() as u64),
        };
        asm!("lidt [{}]", in(reg) &r, options(readonly, nostack));
    }
}
