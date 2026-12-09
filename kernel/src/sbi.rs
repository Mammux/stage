//! Minimal SBI calls (OpenSBI in M-mode provides these).

use core::arch::asm;

const EID_LEGACY_PUTCHAR: usize = 0x01;
const EID_TIME: usize = 0x5449_4D45;
const EID_IPI: usize = 0x0073_5049;
const EID_HSM: usize = 0x0048_534D;
const EID_SRST: usize = 0x5352_5354;
const EID_RFENCE: usize = 0x5246_4E43;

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

pub fn set_timer(stime: u64) {
    call(EID_TIME, 0, stime as usize, 0, 0);
}

/// Send a supervisor software interrupt to the harts in `mask` (relative to hart 0).
pub fn send_ipi(mask: usize) {
    call(EID_IPI, 0, mask, 0, 0);
}

/// Flush `size` bytes at `start` for `asid` on the harts in `mask`
/// (relative to hart 0; `usize::MAX` with base -1 means all harts).
pub fn remote_sfence_vma_asid(mask: usize, start: usize, size: usize, asid: usize) {
    let (mask, base) = if mask == usize::MAX { (0, usize::MAX) } else { (mask, 0) };
    let (_err, _): (isize, usize);
    unsafe {
        asm!("ecall",
            inlateout("a0") mask => _err,
            inlateout("a1") base => _,
            in("a2") start,
            in("a3") size,
            in("a4") asid,
            in("a6") 2usize,
            in("a7") EID_RFENCE,
            options(nostack));
    }
}

pub fn hart_start(hartid: usize, start_addr: usize, opaque: usize) -> Result<(), isize> {
    match call(EID_HSM, 0, hartid, start_addr, opaque) {
        (0, _) => Ok(()),
        (e, _) => Err(e),
    }
}

/// Address of QEMU's SiFive test finisher, if the device tree has one.
static TEST_DEVICE: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

pub fn set_test_device(addr: usize) {
    TEST_DEVICE.store(addr, core::sync::atomic::Ordering::Relaxed);
}

/// Power off the machine. QEMU exits with status 0 on success and 1 on
/// failure. OpenSBI's system reset ignores the failure reason on QEMU virt,
/// so a failure is reported through the SiFive test finisher directly.
pub fn shutdown(success: bool) -> ! {
    let test = TEST_DEVICE.load(core::sync::atomic::Ordering::Relaxed);
    if !success && test != 0 {
        // FINISHER_FAIL with exit code 1.
        unsafe { core::ptr::write_volatile(test as *mut u32, 0x3333 | (1 << 16)) };
    }
    let reason = if success { 0 } else { 1 }; // NoReason / SystemFailure
    call(EID_SRST, 0, 0, reason, 0);
    loop {
        unsafe { asm!("wfi") };
    }
}
