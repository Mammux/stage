//! Trap handling. Every interrupt that matters to an actor leaves the
//! kernel as a notification bit or a reserved envelope, never as a freshly
//! allocated message.
//!
//! Until user mode exists (milestone 5), actors are kernel closures that run
//! to completion with interrupts off. The scheduler opens a short interrupt
//! window between actors and sleeps in `wfi`, so a trap never interrupts a
//! handler or a kernel lock holder. Once actors run in U-mode, their
//! interrupts trap directly.

use core::sync::atomic::Ordering::*;

use crate::{arch, irq, sched, timer};

#[repr(C)]
pub struct TrapFrame {
    pub regs: [usize; 16],
    pub sepc: usize,
    pub sstatus: usize,
}

const INTERRUPT: usize = 1 << 63;
const S_SOFT: usize = 1;
const S_TIMER: usize = 5;
const S_EXTERNAL: usize = 9;

extern "C" {
    fn __trap_vector();
}

/// Point stvec at the trap vector and enable software, timer and external
/// interrupts in `sie`. Each hart calls this for itself.
pub fn init_hart() {
    arch::set_stvec(__trap_vector as *const () as usize);
    arch::sie_set(arch::SIE_SSIE | arch::SIE_STIE | arch::SIE_SEIE);
}

#[no_mangle]
extern "C" fn trap_handler(frame: &mut TrapFrame) {
    let hart = sched::current();
    hart.in_trap.store(true, Relaxed);
    let scause = arch::scause();
    match (scause & INTERRUPT != 0, scause & !INTERRUPT) {
        (true, S_SOFT) => arch::sip_clear(arch::SIP_SSIP), // "look at your queue"
        (true, S_TIMER) => timer::on_interrupt(hart),
        (true, S_EXTERNAL) => irq::on_interrupt(hart),
        (int, code) => panic!(
            "unexpected {} {code} at sepc={:#x} stval={:#x}",
            if int { "interrupt" } else { "exception" },
            frame.sepc,
            arch::stval()
        ),
    }
    hart.in_trap.store(false, Relaxed);
}
