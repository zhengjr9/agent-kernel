//! 异常处理：32 个异常向量的汇编桩 + 统一的 Rust 处理函数。
//!
//! - 内核态的异常：打印寄存器、缺页原因（含保护页 → 内核栈溢出）、按帧指针回溯调用栈，
//!   有磁盘时写一份崩溃记录（crash.rs），然后停机（下次开机报告给控制面）；
//! - 用户态（CS 的 RPL = 3）的异常和计时器中断：现场存进当前进程的上下文，回到进入用户态的那个
//!   内核调用点（`process::enter_user` 返回），由进程运行时决定杀掉进程还是接着跑，内核照常运行。
//! 双重错误、NMI 用 IST1，缺页用 IST2（内核栈溢出时还有栈可用），见 gdt.rs。
//! 内核态不开中断；只有跑用户程序时开 IF，接收 LAPIC 的时间片计时器（向量 0xEF，见 utimer.rs）。
use core::arch::{asm, global_asm};

global_asm!(
    r#"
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

    .section .text
    ISR_NOERR 0
    ISR_NOERR 1
    ISR_NOERR 2
    ISR_NOERR 3
    ISR_NOERR 4
    ISR_NOERR 5
    ISR_NOERR 6
    ISR_NOERR 7
    ISR_ERR 8
    ISR_NOERR 9
    ISR_ERR 10
    ISR_ERR 11
    ISR_ERR 12
    ISR_ERR 13
    ISR_ERR 14
    ISR_NOERR 15
    ISR_NOERR 16
    ISR_ERR 17
    ISR_NOERR 18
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
    ISR_NOERR 239
    ISR_NOERR 255

isr_common:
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
    // 从用户态来的：交给进程运行时（不返回，直接回到 enter_user 的调用者）
    test qword ptr [rsp + 18*8], 3
    jnz 5f
    mov rbx, rsp
    and rsp, -16
    call ak_exception
    // 处理函数返回表示可以继续（比如内核态收到的计时器中断）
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
    call ak_user_trap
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
    .global ak_isr_extra
ak_isr_extra:
    .quad isr_239
    .quad isr_255
"#
);

extern "C" {
    static ak_isr_table: [u64; 32];
    static ak_isr_extra: [u64; 2];
}

/// 用户态时间片计时器的向量（LAPIC 一次性计时器，见 utimer.rs）
pub const VEC_UTIMER: u8 = 239;
pub const VEC_SPURIOUS: u8 = 255;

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
        VEC_SPURIOUS => "spurious interrupt",
        v => NAMES.get(v as usize).copied().unwrap_or("?"),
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

#[no_mangle]
extern "C" fn ak_exception(f: &Frame) {
    // 内核态（不开中断）还是收到了时间片计时器或者伪中断：确认后接着跑
    if f.vector == VEC_UTIMER as u64 {
        crate::utimer::eoi();
        return;
    }
    if f.vector == VEC_SPURIOUS as u64 {
        return;
    }
    crate::crash::exception(f)
}

#[repr(C, align(16))]
struct Idt([u64; 512]);
static mut IDT: Idt = Idt([0; 512]);

#[repr(C, packed)]
struct Idtr {
    limit: u16,
    base: u64,
}

pub fn init() {
    unsafe {
        let idt = &mut *core::ptr::addr_of_mut!(IDT);
        let mut set = |v: usize, h: u64, ist: u64| {
            // 中断门：present, DPL0, type 0xE；选择子 0x08；IST 在 bit 32..34
            idt.0[v * 2] = (h & 0xffff)
                | (0x08 << 16)
                | (ist << 32)
                | (0x8e << 40)
                | ((h >> 16) & 0xffff) << 48;
            idt.0[v * 2 + 1] = h >> 32;
        };
        for (v, &h) in ak_isr_table.iter().enumerate() {
            let ist = match v {
                2 | 8 => 1,
                14 => 2,
                _ => 0,
            };
            set(v, h, ist);
        }
        set(VEC_UTIMER as usize, ak_isr_extra[0], 0);
        set(VEC_SPURIOUS as usize, ak_isr_extra[1], 0);
        let r = Idtr {
            limit: (512 * 8 - 1) as u16,
            base: idt.0.as_ptr() as u64,
        };
        asm!("lidt [{}]", in(reg) &r, options(readonly, nostack));
    }
}
