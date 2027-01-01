//! PVH 启动入口：QEMU/Firecracker/cloud-hypervisor 都能直接用 `-kernel` 加载这个 ELF。
//!
//! 进入时处于 32 位保护模式、未开分页，`ebx` 指向 `hvm_start_info`。
//! 这里建一张恒等映射前 1 GiB（2 MiB 大页）的临时页表（高半区 PML4 第 256 项是同一份的别名），打开 PAE + 长模式 + 分页，
//! 装载 64 位 GDT，跳到 64 位代码，设置栈后调用 `kmain(start_info)`。
//! 进了 Rust 之后 `paging::init` 换成内核自己的四级页表（映射全部内存、按段设权限、保护页），
//! `gdt::init` 换成带 TSS 和用户态段的 GDT。
//!
//! **开机时的 NMI**：入口的头几条指令就装上一张临时 IDT，只有 NMI（向量 2）一项，处理是计个数、
//! 直接返回（`ak_early_nmis`），所以 `idt::init` 之前来的 NMI 不会三重错误。这张表 32 位和 64 位
//! 两种格式通用：32 位保护模式下第 2 项（第 16–23 字节，8 字节一项）是 32 位的中断门，指向 32 位的处理、
//! 段选择子 0x18（GDT 里加的 32 位代码段，入口先换上这张 GDT、跳到 0x18，选择子才是已知的）；
//! 打开长模式以后（包括切到 64 位代码段之前的兼容模式）CPU 按 16 字节一项读，第 2 项（第 32–47 字节）
//! 是 64 位的中断门，指向 64 位的处理、选择子 0x08；32 位的那一项正好落在 64 位第 1 项（#DB）的低半，
//! 开机时用不到。没盖住的只剩入口最前面换 GDT、装 IDT 的几条指令。
//! 启动页表还把本地 APIC 的那 2 MiB（0xFEE00000，不可缓存）映射上：命令行 `earlynmi=1` 时
//! kmain 在装 IDT 之前经 xAPIC 的 ICR 给自己发一个 NMI（测试用，见 kernel-edge-test.sh）。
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
    // 先换上自己的 GDT，跳到 32 位代码段 0x18：临时 IDT 的门要一个已知的选择子
    lgdt [gdt64_ptr]
    push 0x18
    mov eax, offset pvh_start32_cs
    push eax
    retf
pvh_start32_cs:
    mov ax, 0x10
    mov ds, ax
    mov es, ax
    mov ss, ax
    // 临时 IDT：32 位格式的第 2 项（+16）和 64 位格式的第 2 项（+32），见模块说明
    mov eax, offset ak_early_nmi32
    mov word ptr [early_idt + 16], ax
    mov word ptr [early_idt + 18], 0x18
    mov word ptr [early_idt + 20], 0x8E00
    shr eax, 16
    mov word ptr [early_idt + 22], ax
    mov eax, offset ak_early_nmi64
    mov word ptr [early_idt + 32], ax
    mov word ptr [early_idt + 34], 0x08
    mov word ptr [early_idt + 36], 0x8E00
    shr eax, 16
    mov word ptr [early_idt + 38], ax
    lidt [early_idt_ptr]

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

    // 本地 APIC（0xFEE00000 所在的 2 MiB，第 3 GiB 的第 503 项）：不可缓存（PCD | PWT）
    mov eax, offset boot_pd_apic
    or eax, 3
    mov dword ptr [boot_pdpt + 3*8], eax
    mov dword ptr [boot_pd_apic + 503*8], 0xFEE00000 | 0x9B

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

    // 开机时的 NMI：计个数就返回（见模块说明）
    .code32
    .global ak_early_nmi32
ak_early_nmi32:
    lock inc dword ptr [ak_early_nmis]
    iretd
    .code64
    .global ak_early_nmi64
ak_early_nmi64:
    lock inc qword ptr [rip + ak_early_nmis]
    iretq

    .section .rodata
    .balign 8
gdt64:
    .quad 0
    .quad 0x00AF9A000000FFFF
    .quad 0x00CF92000000FFFF
    // 0x18：32 位平坦代码段（入口到长模式之间用，临时 IDT 的 32 位门指向它）
    .quad 0x00CF9A000000FFFF
gdt64_end:
    .balign 8
gdt64_ptr:
    .word gdt64_end - gdt64 - 1
    .quad gdt64
early_idt_ptr:
    .word 47
    .quad early_idt

    .section .data
    .balign 8
    .global ak_early_nmis
ak_early_nmis:
    .quad 0

    .section .bss
    .balign 16
early_idt:
    .skip 48
    .balign 4096
    // KASLR 在开机最早的时候往这里补随机挑的别名项（paging.rs 的 kaslr_init）
    .global boot_pml4
boot_pml4:
    .skip 4096
boot_pdpt:
    .skip 4096
boot_pd:
    .skip 4096
boot_pd_apic:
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
