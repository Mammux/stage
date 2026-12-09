# Entering and leaving user mode (milestone 5b).
#
# A UserFrame (user.rs) holds the 32 user registers (x0 unused), sepc, and
# the kernel context saved by enter_user: ra, sp, gp, tp, s0-s11. Leaving
# user mode for good (done, send_done or a fault) restores that context, so
# enter_user returns to the scheduler like a longjmp; Rust frames are never
# abandoned because user_trap has already returned by then.

    .equ    UF_SEPC, 32*8
    .equ    UF_KCTX, 33*8

    .section .text
    .globl  enter_user
# usize enter_user(UserFrame *frame): run the user handler described by
# frame; returns user_trap's verdict once it ends.
enter_user:
    sd      ra,  UF_KCTX+0*8(a0)
    sd      sp,  UF_KCTX+1*8(a0)
    sd      gp,  UF_KCTX+2*8(a0)
    sd      tp,  UF_KCTX+3*8(a0)
    sd      s0,  UF_KCTX+4*8(a0)
    sd      s1,  UF_KCTX+5*8(a0)
    sd      s2,  UF_KCTX+6*8(a0)
    sd      s3,  UF_KCTX+7*8(a0)
    sd      s4,  UF_KCTX+8*8(a0)
    sd      s5,  UF_KCTX+9*8(a0)
    sd      s6,  UF_KCTX+10*8(a0)
    sd      s7,  UF_KCTX+11*8(a0)
    sd      s8,  UF_KCTX+12*8(a0)
    sd      s9,  UF_KCTX+13*8(a0)
    sd      s10, UF_KCTX+14*8(a0)
    sd      s11, UF_KCTX+15*8(a0)
    # sret goes to U-mode (SPP = 0).
    li      t0, 1 << 8
    csrc    sstatus, t0
    mv      t6, a0
    j       __resume_user

# t6 = frame. Load sepc and every user register, mark "in user mode" in
# sscratch, and sret.
__resume_user:
    ld      t0, UF_SEPC(t6)
    csrw    sepc, t0
    csrw    sscratch, t6
    ld      x1,  1*8(t6)
    ld      x2,  2*8(t6)
    ld      x3,  3*8(t6)
    ld      x4,  4*8(t6)
    ld      x5,  5*8(t6)
    ld      x6,  6*8(t6)
    ld      x7,  7*8(t6)
    ld      x8,  8*8(t6)
    ld      x9,  9*8(t6)
    ld      x10, 10*8(t6)
    ld      x11, 11*8(t6)
    ld      x12, 12*8(t6)
    ld      x13, 13*8(t6)
    ld      x14, 14*8(t6)
    ld      x15, 15*8(t6)
    ld      x16, 16*8(t6)
    ld      x17, 17*8(t6)
    ld      x18, 18*8(t6)
    ld      x19, 19*8(t6)
    ld      x20, 20*8(t6)
    ld      x21, 21*8(t6)
    ld      x22, 22*8(t6)
    ld      x23, 23*8(t6)
    ld      x24, 24*8(t6)
    ld      x25, 25*8(t6)
    ld      x26, 26*8(t6)
    ld      x27, 27*8(t6)
    ld      x28, 28*8(t6)
    ld      x29, 29*8(t6)
    ld      x30, 30*8(t6)
    ld      x31, 31*8(t6)
    sret

# Trap from U-mode: sp = frame, sscratch = user sp.
    .globl  __user_trap
__user_trap:
    sd      x1,  1*8(sp)
    sd      x3,  3*8(sp)
    sd      x4,  4*8(sp)
    sd      x5,  5*8(sp)
    sd      x6,  6*8(sp)
    sd      x7,  7*8(sp)
    sd      x8,  8*8(sp)
    sd      x9,  9*8(sp)
    sd      x10, 10*8(sp)
    sd      x11, 11*8(sp)
    sd      x12, 12*8(sp)
    sd      x13, 13*8(sp)
    sd      x14, 14*8(sp)
    sd      x15, 15*8(sp)
    sd      x16, 16*8(sp)
    sd      x17, 17*8(sp)
    sd      x18, 18*8(sp)
    sd      x19, 19*8(sp)
    sd      x20, 20*8(sp)
    sd      x21, 21*8(sp)
    sd      x22, 22*8(sp)
    sd      x23, 23*8(sp)
    sd      x24, 24*8(sp)
    sd      x25, 25*8(sp)
    sd      x26, 26*8(sp)
    sd      x27, 27*8(sp)
    sd      x28, 28*8(sp)
    sd      x29, 29*8(sp)
    sd      x30, 30*8(sp)
    sd      x31, 31*8(sp)
    csrrw   t0, sscratch, zero      # back in S-mode: sscratch = 0
    sd      t0,  2*8(sp)
    csrr    t0, sepc
    sd      t0, UF_SEPC(sp)
    # Kernel context: the stack, gp and tp enter_user was called with.
    mv      s0, sp
    ld      gp, UF_KCTX+2*8(s0)
    ld      tp, UF_KCTX+3*8(s0)
    ld      sp, UF_KCTX+1*8(s0)
    mv      a0, s0
    call    user_trap
    bnez    a0, 1f
    mv      t6, s0
    j       __resume_user
1:  # The handler has ended: return from enter_user with a0.
    mv      t6, s0
    ld      ra,  UF_KCTX+0*8(t6)
    ld      sp,  UF_KCTX+1*8(t6)
    ld      gp,  UF_KCTX+2*8(t6)
    ld      tp,  UF_KCTX+3*8(t6)
    ld      s0,  UF_KCTX+4*8(t6)
    ld      s1,  UF_KCTX+5*8(t6)
    ld      s2,  UF_KCTX+6*8(t6)
    ld      s3,  UF_KCTX+7*8(t6)
    ld      s4,  UF_KCTX+8*8(t6)
    ld      s5,  UF_KCTX+9*8(t6)
    ld      s6,  UF_KCTX+10*8(t6)
    ld      s7,  UF_KCTX+11*8(t6)
    ld      s8,  UF_KCTX+12*8(t6)
    ld      s9,  UF_KCTX+13*8(t6)
    ld      s10, UF_KCTX+14*8(t6)
    ld      s11, UF_KCTX+15*8(t6)
    ret
