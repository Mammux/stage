# Entry points. OpenSBI jumps to _start on one hart with
#   a0 = hart id, a1 = device tree address.
# Secondary harts are started with sbi_hart_start and enter at
# _secondary_start with a0 = hart id, a1 = opaque = top of their stack.

    .section .text.entry
    .globl _start
_start:
    .option push
    .option norelax
    la      gp, __global_pointer$
    .option pop
    csrw    sie, zero

    # Clear BSS. No stack is used until this is done.
    la      t0, __bss_start
    la      t1, __bss_end
1:  bgeu    t0, t1, 2f
    sd      zero, 0(t0)
    addi    t0, t0, 8
    j       1b
2:
    # sp = KSTACKS + (hartid + 1) * KSTACK_SIZE
    la      sp, KSTACKS
    addi    t0, a0, 1
    slli    t0, t0, {KSTACK_SHIFT}
    add     sp, sp, t0
    call    kmain
3:  wfi
    j       3b

    .globl _secondary_start
_secondary_start:
    .option push
    .option norelax
    la      gp, __global_pointer$
    .option pop
    csrw    sie, zero
    mv      sp, a1
    call    secondary_main
4:  wfi
    j       4b
