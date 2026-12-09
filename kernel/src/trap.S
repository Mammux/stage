# Supervisor trap vector. In milestone 4 every trap is taken in S-mode
# (actors are kernel closures), and only at the scheduler's interrupt
# window or in wfi, so the handler runs on the current kernel stack.
# Saves the caller-saved registers, calls trap_handler(frame), returns.

    .section .text
    .align  4
    .globl  __trap_vector
__trap_vector:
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
