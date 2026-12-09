/* Flat user image: the ImageHeader first, everything RWX in one region
   (milestone 5b simplification; per-segment permissions come with the
   user-space ELF loader in 5c). */
ENTRY(root_main)
SECTIONS
{
    . = 0x10000;
    .header : { KEEP(*(.header)) }
    .text : { *(.text .text.*) }
    .rodata : ALIGN(8) { *(.rodata .rodata.* .srodata .srodata.*) }
    .data : ALIGN(8) { *(.data .data.* .sdata .sdata.*) }
    .bss : ALIGN(8) { *(.bss .bss.* .sbss .sbss.*) }
    . = ALIGN(8);
    __image_end = .;
    /DISCARD/ : { *(.eh_frame .eh_frame_hdr .comment) }
}
