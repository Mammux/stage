# Supervisor trap vector.
#
# sscratch is 0 while the hart runs in S-mode and points at the hart's
# UserFrame while it runs a user handler (see user.S). A trap from U-mode
# goes to __user_trap. A trap from S-mode happens only at the scheduler's
# interrupt window or in wfi; it runs on the current kernel stack: save the
# caller-saved registers, call trap_handler(frame), return.

    .section .text
    .align  4
    .globl  __trap_vector
__trap_vector:
    csrrw   sp, sscratch, sp
    bnez    sp, __user_trap
    csrrw   sp, sscratch, sp
    addi    sp, sp, -18*8
    sd      ra,  0*8(sp)
    sd      t0,  1*8(sp)
    sd      t1,  2*8(sp)
    sd      t2,  3*8(sp)
    sd      t3,  4*8(sp)
    sd      t4,  5*8(sp)
    sd      t5,  6*8(sp)
    sd      t6,  7*8(sp)
    sd      a0,  8*8(sp)
    sd      a1,  9*8(sp)
    sd      a2, 10*8(sp)
    sd      a3, 11*8(sp)
    sd      a4, 12*8(sp)
    sd      a5, 13*8(sp)
    sd      a6, 14*8(sp)
    sd      a7, 15*8(sp)
    csrr    t0, sepc
    sd      t0, 16*8(sp)
    csrr    t0, sstatus
    sd      t0, 17*8(sp)

    mv      a0, sp
    call    trap_handler

    ld      t0, 17*8(sp)
    csrw    sstatus, t0
    ld      t0, 16*8(sp)
    csrw    sepc, t0
    ld      ra,  0*8(sp)
    ld      t0,  1*8(sp)
    ld      t1,  2*8(sp)
    ld      t2,  3*8(sp)
    ld      t3,  4*8(sp)
    ld      t4,  5*8(sp)
    ld      t5,  6*8(sp)
    ld      t6,  7*8(sp)
    ld      a0,  8*8(sp)
    ld      a1,  9*8(sp)
    ld      a2, 10*8(sp)
    ld      a3, 11*8(sp)
    ld      a4, 12*8(sp)
    ld      a5, 13*8(sp)
    ld      a6, 14*8(sp)
    ld      a7, 15*8(sp)
    addi    sp, sp, 18*8
    sret
