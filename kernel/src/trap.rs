//! Trap handling. Every interrupt that matters to an actor leaves the
//! kernel as a notification bit or a reserved envelope, never as a freshly
//! allocated message.
//!
//! Kernel actors run to completion with interrupts off. The scheduler opens a
//! short interrupt window between actors and sleeps in `wfi`, so a trap in
//! S-mode never interrupts a handler or a kernel lock holder. User handlers
//! run with interrupts enabled; their traps go through `user::user_trap`,
//! which handles interrupts with [`interrupt`] and resumes the handler.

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
    // 0 in sscratch means "trapped from S-mode" to the vector.
    unsafe { core::arch::asm!("csrw sscratch, zero") };
    // User handlers may read the time CSR (rdtime).
    unsafe { core::arch::asm!("csrw scounteren, {}", in(reg) 2usize) };
    arch::set_stvec(__trap_vector as *const () as usize);
    arch::sie_set(arch::SIE_SSIE | arch::SIE_STIE | arch::SIE_SEIE);
}

#[no_mangle]
extern "C" fn trap_handler(frame: &mut TrapFrame) {
    let scause = arch::scause();
    if scause & INTERRUPT == 0 || !interrupt(scause) {
        panic!(
            "unexpected {} {} at sepc={:#x} stval={:#x}",
            if scause & INTERRUPT != 0 { "interrupt" } else { "exception" },
            scause & !INTERRUPT,
            frame.sepc,
            arch::stval()
        );
    }
}

/// Handle an interrupt cause; false if it is not one we expect.
pub fn interrupt(scause: usize) -> bool {
    let hart = sched::current();
    hart.in_trap.store(true, Relaxed);
    let known = match scause & !INTERRUPT {
        S_SOFT => {
            arch::sip_clear(arch::SIP_SSIP); // "look at your queue"
            true
        }
        S_TIMER => {
            timer::on_interrupt(hart);
            true
        }
        S_EXTERNAL => {
            irq::on_interrupt(hart);
            true
        }
        _ => false,
    };
    hart.in_trap.store(false, Relaxed);
    known
}

pub const fn is_interrupt(scause: usize) -> bool {
    scause & INTERRUPT != 0
}
