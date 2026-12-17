/* Programs loaded by the root actor's ELF loader. Each output section
   starts on a page, so no page is shared by segments with different
   permissions. */
ENTRY(_start)
SECTIONS
{
    . = 0x100000;
    .text : { *(.text._start) *(.text .text.*) }
    . = ALIGN(4096);
    .rodata : { *(.rodata .rodata.* .srodata .srodata.*) }
    . = ALIGN(4096);
    .data : { *(.data .data.* .sdata .sdata.*) }
    .bss : { *(.bss .bss.* .sbss .sbss.*) }
    /* The capability manifest (rt::manifest!): read by the root actor
       from the file, never loaded. */
    .stage.manifest 0 (INFO) : { KEEP(*(.stage.manifest)) }
    /DISCARD/ : { *(.eh_frame .eh_frame_hdr .comment) }
}
