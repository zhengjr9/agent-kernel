/* 内核按物理地址 1 MiB 链接，启动时恒等映射前 1 GiB。 */
ENTRY(pvh_start32)

SECTIONS
{
    . = 1M;
    __kernel_start = .;

    .note.pvh : ALIGN(4) { KEEP(*(.note.pvh)) }

    .text : ALIGN(4K) {
        KEEP(*(.text.boot))
        *(.text .text.*)
    }
    .rodata : ALIGN(4K) { *(.rodata .rodata.*) }
    .data : ALIGN(4K) { *(.data .data.*) }
    .bss : ALIGN(4K) {
        __bss_start = .;
        *(.bss .bss.*)
        *(COMMON)
        __bss_end = .;
    }
    __kernel_end = .;

    /DISCARD/ : { *(.eh_frame*) *(.comment) *(.note.gnu*) }
}
