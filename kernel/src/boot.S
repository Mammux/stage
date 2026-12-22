# Entry points. OpenSBI jumps to _start on one hart, at the kernel's
# physical load address with the MMU off, with
#   a0 = hart id, a1 = device tree address (physical).
# Secondary harts are started with sbi_hart_start and enter at the physical
# address of _secondary_start with a0 = hart id, a1 = opaque = top of their
# stack (a high-half address).
#
# Both paths turn on Sv39 with BOOT_PT (built here, before any Rust runs)
# and jump to the high-half kernel. BOOT_PT maps:
#   index 2        identity map of 0x8000_0000 (so the jump survives satp)
#   index 256..259 direct map of physical 0..4 GiB at 0xFFFF_FFC0_0000_0000
#   index 510      kernel image: 0xFFFF_FFFF_8000_0000 -> 0x8000_0000,
#                  split into 2 MiB pages, with 4 KiB pages in the 2 MiB
#                  region holding KSTACKS so each hart's stack has an
#                  unmapped guard page below it.
# The kernel keeps using this table; each domain's table copies its upper
# half (256..511), so the identity entry is never visible to user code.

    .equ    KERNEL_OFFSET, 0xFFFFFFFF00000000
    .equ    PTE_VRWXAD,  0xCF
    .equ    PTE_GLOBAL,  0x20
    .equ    SATP_SV39,   8 << 60

    .section .text.entry
    .globl _start
_start:
    csrw    sie, zero

    # Clear BSS (physical addresses: la is PC-relative). No stack yet.
    la      t0, __bss_start
    la      t1, __bss_end
1:  bgeu    t0, t1, 2f
    sd      zero, 0(t0)
    addi    t0, t0, 8
    j       1b
2:
    # Fill BOOT_PT.
    la      t0, BOOT_PT
    li      t1, (0x80000 << 10) | PTE_VRWXAD
    sd      t1, 2*8(t0)
    li      t2, 0                       # i
    li      t3, 4
3:  slli    t1, t2, 18                  # PPN of i GiB = i << 18
    slli    t1, t1, 10
    ori     t1, t1, PTE_VRWXAD | PTE_GLOBAL
    addi    t4, t2, 256
    slli    t4, t4, 3
    add     t4, t4, t0
    sd      t1, 0(t4)
    addi    t2, t2, 1
    blt     t2, t3, 3b

    # Kernel image: 2 MiB pages in BOOT_L1.
    la      t1, BOOT_L1
    srli    t1, t1, 12
    slli    t1, t1, 10
    ori     t1, t1, 0x1
    li      t2, 510*8
    add     t2, t2, t0
    sd      t1, 0(t2)

    la      t0, BOOT_L1
    li      t1, 0x80000000
    li      t2, 0
    li      t3, 512
4:  srli    t4, t1, 2
    ori     t4, t4, PTE_VRWXAD | PTE_GLOBAL
    sd      t4, 0(t0)
    addi    t0, t0, 8
    li      t4, 0x200000
    add     t1, t1, t4
    addi    t2, t2, 1
    blt     t2, t3, 4b

    # The 2 MiB region holding KSTACKS gets 4 KiB pages, then each hart's
    # first page (the guard below its stack) is cleared.
    la      t5, KSTACKS
    srli    t6, t5, 21
    slli    t6, t6, 21                  # region physical base
    li      t4, 0x80000000
    sub     t4, t6, t4
    srli    t4, t4, 21                  # BOOT_L1 index
    slli    t4, t4, 3
    la      t0, BOOT_L1
    add     t0, t0, t4
    la      t1, BOOT_L0
    srli    t1, t1, 12
    slli    t1, t1, 10
    ori     t1, t1, 0x1
    sd      t1, 0(t0)

    la      t0, BOOT_L0
    mv      t1, t6
    li      t2, 512
5:  srli    t4, t1, 2
    ori     t4, t4, PTE_VRWXAD | PTE_GLOBAL
    sd      t4, 0(t0)
    addi    t0, t0, 8
    li      t4, 4096
    add     t1, t1, t4
    addi    t2, t2, -1
    bgtz    t2, 5b

    mv      t0, t5
    li      t1, 0
    li      t2, {MAX_HARTS}
    li      t3, {KSTACK_STRIDE}
6:  sub     t4, t0, t6
    srli    t4, t4, 12
    slli    t4, t4, 3
    la      t5, BOOT_L0
    add     t5, t5, t4
    sd      zero, 0(t5)
    add     t0, t0, t3
    addi    t1, t1, 1
    blt     t1, t2, 6b

    call    enable_paging

    # sp = KSTACKS + (hartid + 1) * KSTACK_STRIDE, as a high-half address.
    la      sp, KSTACKS
    addi    t0, a0, 1
    li      t1, {KSTACK_STRIDE}
    mul     t0, t0, t1
    add     sp, sp, t0
    li      t0, KERNEL_OFFSET
    add     sp, sp, t0
    ld      t0, .Lstart_high
    jr      t0

    .globl _secondary_start
_secondary_start:
    csrw    sie, zero
    call    enable_paging
    mv      sp, a1
    ld      t0, .Lsecondary_high
    jr      t0

# Turn on Sv39 with BOOT_PT. Runs at the physical address (identity mapped).
enable_paging:
    la      t0, BOOT_PT
    srli    t0, t0, 12
    li      t1, SATP_SV39
    or      t0, t0, t1
    sfence.vma
    csrw    satp, t0
    sfence.vma
    ret

    .align 3
.Lstart_high:     .dword start_high
.Lsecondary_high: .dword secondary_high

    .section .text
# Now running in the high half.
start_high:
    .option push
    .option norelax
    la      gp, __global_pointer$
    .option pop
    call    kmain
4:  wfi
    j       4b

secondary_high:
    .option push
    .option norelax
    la      gp, __global_pointer$
    .option pop
    call    secondary_main
5:  wfi
    j       5b

    .section .bss.boot_pt
    .align  12
    .globl  BOOT_PT
BOOT_PT:
    .space  4096
    .align  12
BOOT_L1:
    .space  4096
    .align  12
BOOT_L0:
    .space  4096
