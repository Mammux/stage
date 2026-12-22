/* Stage kernel. Linked in the high half (0xFFFFFFFF80200000) and loaded by
 * OpenSBI at its physical default jump address (0x80200000); boot.S turns
 * on Sv39 and jumps up. */
OUTPUT_ARCH(riscv)
ENTRY(_start)
KERNEL_OFFSET = 0xFFFFFFFF00000000;
BASE_ADDRESS = 0xFFFFFFFF80200000;

SECTIONS
{
    . = BASE_ADDRESS;
    __kernel_start = .;

    .text : AT(ADDR(.text) - KERNEL_OFFSET) {
        KEEP(*(.text.entry))
        *(.text .text.*)
    }

    . = ALIGN(4K);
    .rodata : AT(ADDR(.rodata) - KERNEL_OFFSET) {
        *(.rodata .rodata.*)
        *(.srodata .srodata.*)
    }

    . = ALIGN(4K);
    .data : AT(ADDR(.data) - KERNEL_OFFSET) {
        *(.data .data.*)
        __global_pointer$ = . + 0x800;
        *(.sdata .sdata.*)
    }

    . = ALIGN(4K);
    .bss (NOLOAD) : AT(ADDR(.bss) - KERNEL_OFFSET) {
        __bss_start = .;
        *(.sbss .sbss.*)
        . = ALIGN(0x200000);
        __kstacks_start = .;
        *(.bss.stacks)
        . = ALIGN(4096);
        __kstacks_end = .;
        *(.bss .bss.*)
        __bss_end = .;
    }

    . = ALIGN(4K);
    __kernel_end = .;

    /DISCARD/ : {
        *(.eh_frame)
        *(.eh_frame_hdr)
    }
}
