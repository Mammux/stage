//! Small RISC-V helpers (CSR access, wfi).

use core::arch::asm;

pub const SIE_SSIE: usize = 1 << 1;
pub const SIE_STIE: usize = 1 << 5;
pub const SIE_SEIE: usize = 1 << 9;
pub const SIP_SSIP: usize = 1 << 1;

#[inline(always)]
pub fn time() -> u64 {
    let t: u64;
    unsafe { asm!("csrr {}, time", out(reg) t) };
    t
}

#[inline(always)]
pub fn wfi() {
    unsafe { asm!("wfi", options(nomem, nostack)) };
}

#[inline(always)]
pub fn sie_set(bits: usize) {
    unsafe { asm!("csrs sie, {}", in(reg) bits) };
}

#[inline(always)]
pub fn sip_clear(bits: usize) {
    unsafe { asm!("csrc sip, {}", in(reg) bits) };
}

#[inline(always)]
pub fn set_tp(v: usize) {
    unsafe { asm!("mv tp, {}", in(reg) v) };
}

#[inline(always)]
pub fn tp() -> usize {
    let v: usize;
    unsafe { asm!("mv {}, tp", out(reg) v) };
    v
}

/// Disable supervisor interrupts globally. Milestones 1–3 run with them off;
/// IPIs still wake `wfi` because `sie.SSIE` is set.
#[inline(always)]
pub fn interrupts_off() {
    unsafe { asm!("csrci sstatus, 2") };
}

#[inline(always)]
pub fn set_stvec(v: usize) {
    unsafe { asm!("csrw stvec, {}", in(reg) v) };
}

#[inline(always)]
pub fn scause() -> usize {
    let v: usize;
    unsafe { asm!("csrr {}, scause", out(reg) v) };
    v
}

#[inline(always)]
pub fn stval() -> usize {
    let v: usize;
    unsafe { asm!("csrr {}, stval", out(reg) v) };
    v
}

/// Briefly enable supervisor interrupts so pending ones are taken here,
/// at a point where no handler or kernel lock is active.
#[inline(always)]
pub fn interrupt_window() {
    unsafe { asm!("csrsi sstatus, 2", "nop", "csrci sstatus, 2") };
}

#[inline(always)]
pub fn read32(addr: usize) -> u32 {
    unsafe { core::ptr::read_volatile(addr as *const u32) }
}

#[inline(always)]
pub fn write32(addr: usize, v: u32) {
    unsafe { core::ptr::write_volatile(addr as *mut u32, v) }
}

#[inline(always)]
pub fn read8(addr: usize) -> u8 {
    unsafe { core::ptr::read_volatile(addr as *const u8) }
}

#[inline(always)]
pub fn write8(addr: usize, v: u8) {
    unsafe { core::ptr::write_volatile(addr as *mut u8, v) }
}

/// Allow S-mode loads and stores to user pages (sstatus.SUM).
#[inline(always)]
pub fn user_access(on: bool) {
    if on {
        unsafe { asm!("csrs sstatus, {}", in(reg) 1usize << 18) };
    } else {
        unsafe { asm!("csrc sstatus, {}", in(reg) 1usize << 18) };
    }
}
