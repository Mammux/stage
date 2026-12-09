//! Minimal SBI calls (OpenSBI in M-mode provides these).

use core::arch::asm;

const EID_LEGACY_PUTCHAR: usize = 0x01;
#[allow(dead_code)] // timer interrupts arrive in milestone 4
const EID_TIME: usize = 0x5449_4D45;
const EID_IPI: usize = 0x0073_5049;
const EID_HSM: usize = 0x0048_534D;
const EID_SRST: usize = 0x5352_5354;

#[inline(always)]
fn call(eid: usize, fid: usize, a0: usize, a1: usize, a2: usize) -> (isize, usize) {
    let (err, val);
    unsafe {
        asm!("ecall",
            inlateout("a0") a0 => err,
            inlateout("a1") a1 => val,
            in("a2") a2,
            in("a6") fid,
            in("a7") eid,
            options(nostack));
    }
    (err, val)
}

pub fn console_putchar(c: u8) {
    call(EID_LEGACY_PUTCHAR, 0, c as usize, 0, 0);
}

#[allow(dead_code)]
pub fn set_timer(stime: u64) {
    call(EID_TIME, 0, stime as usize, 0, 0);
}

/// Send a supervisor software interrupt to the harts in `mask` (relative to hart 0).
pub fn send_ipi(mask: usize) {
    call(EID_IPI, 0, mask, 0, 0);
}

pub fn hart_start(hartid: usize, start_addr: usize, opaque: usize) -> Result<(), isize> {
    match call(EID_HSM, 0, hartid, start_addr, opaque) {
        (0, _) => Ok(()),
        (e, _) => Err(e),
    }
}

/// Power off the machine. QEMU exits with status 0 on success and 1 on failure.
pub fn shutdown(success: bool) -> ! {
    let reason = if success { 0 } else { 1 }; // NoReason / SystemFailure
    call(EID_SRST, 0, 0, reason, 0);
    loop {
        unsafe { asm!("wfi") };
    }
}
