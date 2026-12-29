//! PVH 启动入口：QEMU/Firecracker/cloud-hypervisor 都能直接用 `-kernel` 加载这个 ELF。
//!
//! 进入时处于 32 位保护模式、未开分页，`ebx` 指向 `hvm_start_info`。
//! 这里建一张恒等映射前 1 GiB（2 MiB 大页）的临时页表（高半区 PML4 第 256 项是同一份的别名），打开 PAE + 长模式 + 分页，
//! 装载 64 位 GDT，跳到 64 位代码，设置栈后调用 `kmain(start_info)`。
//! 进了 Rust 之后 `paging::init` 换成内核自己的四级页表（映射全部内存、按段设权限、保护页），
//! `gdt::init` 换成带 TSS 和用户态段的 GDT。
use core::arch::global_asm;

global_asm!(
    r#"
    .section .note.pvh, "a", @note
    .balign 4
    .long 4
    .long 4
    .long 18
    .asciz "Xen"
    .long pvh_start32

    .section .text.boot, "ax"
    .code32
    .global pvh_start32
pvh_start32:
    cli
    mov esp, offset boot_stack_top
    mov edi, ebx

    mov eax, offset boot_pdpt
    or eax, 3
    mov dword ptr [boot_pml4], eax
    // 高半区别名（PML4 第 256 项，同一张 PDPT）：GDT、IDT、TSS、每 CPU 数据从一开始就按别名地址装
    //（见 paging.rs），所以启动页表里也要有
    mov dword ptr [boot_pml4 + 256*8], eax

    mov eax, offset boot_pd
    or eax, 3
    mov dword ptr [boot_pdpt], eax

    xor ecx, ecx
2:
    mov eax, ecx
    shl eax, 21
    or eax, 0x83
    mov dword ptr [boot_pd + ecx*8], eax
    mov dword ptr [boot_pd + ecx*8 + 4], 0
    inc ecx
    cmp ecx, 512
    jne 2b

    mov eax, offset boot_pml4
    mov cr3, eax

    mov eax, cr4
    or eax, 0x20
    mov cr4, eax

    mov ecx, 0xC0000080
    rdmsr
    or eax, 0x100
    wrmsr

    mov eax, cr0
    or eax, 0x80000001
    mov cr0, eax

    lgdt [gdt64_ptr]
    mov eax, 0x08
    push eax
    mov eax, offset pvh_start64
    push eax
    retf

    .code64
pvh_start64:
    mov ax, 0x10
    mov ds, ax
    mov es, ax
    mov ss, ax
    mov fs, ax
    mov gs, ax
    mov rsp, offset boot_stack_top
    mov edi, edi
    call kmain
3:
    hlt
    jmp 3b

    .section .rodata
    .balign 8
gdt64:
    .quad 0
    .quad 0x00AF9A000000FFFF
    .quad 0x00CF92000000FFFF
gdt64_end:
    .balign 8
gdt64_ptr:
    .word gdt64_end - gdt64 - 1
    .quad gdt64

    .section .bss
    .balign 4096
boot_pml4:
    .skip 4096
boot_pdpt:
    .skip 4096
boot_pd:
    .skip 4096
    // 每个栈下面留一页保护页：paging.rs 把它们设成不存在，栈溢出变成可诊断的缺页（在 IST 栈上报告）
    .global boot_stack_guard
boot_stack_guard:
    .skip 4096
boot_stack:
    .skip 256 * 1024
    .global boot_stack_top
boot_stack_top:
    // 双重错误（IST1）的栈；ist_pf 这块现在是 #DB（IST4）的栈（名字沿用，缺页不再走 IST，见 entry.rs）；
    // 用户态进来的其他异常用陷入栈（TSS.RSP0）
    .global ist_df_guard
ist_df_guard:
    .skip 4096
    .skip 16 * 1024
    .global ist_df_top
ist_df_top:
    .global ist_pf_guard
ist_pf_guard:
    .skip 4096
    .skip 32 * 1024
    .global ist_pf_top
ist_pf_top:
    .global trap_stack_guard
trap_stack_guard:
    .skip 4096
    .skip 64 * 1024
    .global trap_stack_top
trap_stack_top:
"#
);
