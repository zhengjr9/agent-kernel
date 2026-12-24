//! 异常处理：32 个异常向量的汇编桩 + 统一的 Rust 处理函数（打印现场后停机）。
//! 内核目前是轮询式的，不开外部中断；这里保证任何 CPU 异常都会留下可读的诊断信息。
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

isr_common:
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
    call ak_exception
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
"#
);

extern "C" {
    static ak_isr_table: [u64; 32];
}

#[repr(C)]
pub struct Frame {
    r15: u64,
    r14: u64,
    r13: u64,
    r12: u64,
    r11: u64,
    r10: u64,
    r9: u64,
    r8: u64,
    rbp: u64,
    rdi: u64,
    rsi: u64,
    rdx: u64,
    rcx: u64,
    rbx: u64,
    rax: u64,
    vector: u64,
    error: u64,
    rip: u64,
    cs: u64,
    rflags: u64,
    rsp: u64,
    ss: u64,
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

#[no_mangle]
extern "C" fn ak_exception(f: &Frame) -> ! {
    let name = NAMES.get(f.vector as usize).copied().unwrap_or("?");
    crate::println!(
        "\n!!! CPU exception {} ({}) error={:#x}",
        f.vector,
        name,
        f.error
    );
    crate::println!(
        "    rip={:#x} rsp={:#x} rflags={:#x} cr2={:#x}",
        f.rip,
        f.rsp,
        f.rflags,
        unsafe { crate::io::read_cr2() }
    );
    crate::println!(
        "    rax={:#x} rbx={:#x} rcx={:#x} rdx={:#x} rdi={:#x} rsi={:#x}",
        f.rax,
        f.rbx,
        f.rcx,
        f.rdx,
        f.rdi,
        f.rsi
    );
    crate::io::qemu_exit(0x7f);
    crate::io::halt_forever()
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
        for (v, &h) in ak_isr_table.iter().enumerate() {
            // 中断门：present, DPL0, type 0xE；选择子 0x08
            idt.0[v * 2] = (h & 0xffff) | (0x08 << 16) | (0x8e << 40) | ((h >> 16) & 0xffff) << 48;
            idt.0[v * 2 + 1] = h >> 32;
        }
        let r = Idtr {
            limit: (512 * 8 - 1) as u16,
            base: idt.0.as_ptr() as u64,
        };
        asm!("lidt [{}]", in(reg) &r, options(readonly, nostack));
    }
}
