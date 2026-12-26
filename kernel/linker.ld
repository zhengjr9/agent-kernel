/* 内核按物理地址 1 MiB 链接，恒等映射（见 paging.rs）。
   每个输出段 4 KiB 对齐，页表按段设权限：.text 只读可执行，.rodata 只读不可执行，.data/.bss 可写不可执行。 */
ENTRY(pvh_start32)

SECTIONS
{
    . = 1M;
    __kernel_start = .;

    .note.pvh : ALIGN(4) { KEEP(*(.note.pvh)) }

    .text : ALIGN(4K) {
        __text_start = .;
        KEEP(*(.text.boot))
        *(.text .text.*)
    }
    . = ALIGN(4K);
    __text_end = .;
    .rodata : ALIGN(4K) { *(.rodata .rodata.*) }
    . = ALIGN(4K);
    __rodata_end = .;
    .data : ALIGN(4K) { *(.data .data.*) }
    .bss : ALIGN(4K) {
        __bss_start = .;
        *(.bss .bss.*)
        *(COMMON)
        __bss_end = .;
    }
    . = ALIGN(4K);
    __kernel_end = .;

    /DISCARD/ : { *(.eh_frame*) *(.comment) *(.note.gnu*) }
}
