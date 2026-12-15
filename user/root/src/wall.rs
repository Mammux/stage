//! Wall-clock time (the clock app): QEMU `virt`'s Goldfish real-time
//! clock, read once at boot.
//!
//! The kernel finds the clock in the device tree and puts its registers
//! after the input devices' in the root actor's capability table (boot
//! bit `abi::boot::RTC`). The root actor maps them into its own domain,
//! reads the time in nanoseconds since 1970 (`TIME_LOW` first, which
//! latches `TIME_HIGH`), and keeps the Unix time at timer tick 0. From
//! then on the wall clock is that plus `rt::time()`, so nothing reads the
//! device again. Without a clock the epoch stays 0: apps show the time
//! since boot.

use rt::abi::CapSlot;
use rt::calendar::civil;
use rt::domain::Memory;
use rt::println;

use crate::boot::{b, MEMORY, ROOT_DOMAIN};

/// Where the root actor sees the clock's registers.
const RTC_VA: u64 = 0x10_0000_0000;

/// Unix time in nanoseconds at timer tick 0 (0 without a clock).
static mut EPOCH_NS: u64 = 0;

/// The clock's registers: after the input devices'.
fn rtc_slot() -> CapSlot {
    let gpu = b().gpu as u32;
    CapSlot(10 + 2 * (b().disk as u32 + b().net as u32 + b().rng as u32 + gpu + b().inputs as u32))
}

/// Ticks to nanoseconds without overflow for any uptime.
fn ticks_ns(ticks: u64) -> u64 {
    let tb = b().timebase.max(1);
    (ticks / tb) * 1_000_000_000 + (ticks % tb) * 1_000_000_000 / tb
}

/// Read the clock once, if there is one.
pub async fn start() {
    if !b().rtc {
        println!("root: no real-time clock: wall-clock time counts from boot");
        return;
    }
    let Ok(regs) = Memory(MEMORY).map_mmio(ROOT_DOMAIN, RTC_VA, rtc_slot()).await else {
        println!("root: could not map the real-time clock");
        return;
    };
    // SAFETY: the registers are mapped at RTC_VA; TIME_LOW (offset 0)
    // latches TIME_HIGH (offset 4).
    let ns = unsafe {
        let lo = core::ptr::read_volatile(RTC_VA as *const u32) as u64;
        let hi = core::ptr::read_volatile((RTC_VA + 4) as *const u32) as u64;
        hi << 32 | lo
    };
    let epoch = ns.saturating_sub(ticks_ns(rt::time()));
    unsafe { EPOCH_NS = epoch };
    let _ = rt::drop_cap(regs);
    let t = civil(ns / 1_000_000_000);
    println!("root: wall clock {}", t);
}

/// Unix time in nanoseconds at timer tick 0, for programs that show the
/// time (`#clock`).
pub fn epoch_ns() -> u64 {
    unsafe { EPOCH_NS }
}
