//! Small RISC-V helpers (CSR access, wfi).

use core::arch::asm;

pub const SIE_SSIE: usize = 1 << 1;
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
