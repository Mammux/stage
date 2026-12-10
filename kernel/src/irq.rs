//! PLIC interrupts as notification bits.
//!
//! On a supervisor external interrupt the kernel claims the source,
//! completes it, disables it, and sets the subscribed actor's notification
//! bit. The source stays disabled until the driver sends `#ack` to its IRQ
//! line actor, so a level-triggered device cannot cause a storm while its
//! driver is waiting to run. Many interrupts before the driver runs collapse
//! into one `#notify`. Nothing on this path allocates.
//!
//! All sources are routed to the boot hart's S-mode context for now; driver
//! actors can later be pinned to that hart.

use core::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering::*};

use abi::tag;

use crate::actor::{self, ActorId, Ctx, Envelope};
use crate::arch;
use crate::sched::Hart;

pub const MAX_IRQ: usize = 64;

static PLIC_BASE: AtomicUsize = AtomicUsize::new(0);
static TARGET_HART: AtomicUsize = AtomicUsize::new(0);
/// Packed subscriber ActorId + 1 (0 = none), per source.
static SUBSCRIBER: [AtomicU64; MAX_IRQ] = [const { AtomicU64::new(0) }; MAX_IRQ];
static BIT: [AtomicU64; MAX_IRQ] = [const { AtomicU64::new(0) }; MAX_IRQ];
pub static CLAIMED: AtomicU64 = AtomicU64::new(0);

/// S-mode context of a hart on QEMU virt (M-mode is 2h, S-mode 2h+1).
fn ctx(hart: usize) -> usize {
    2 * hart + 1
}

fn priority(irq: usize) -> usize {
    PLIC_BASE.load(Relaxed) + 4 * irq
}
fn enable_word(irq: usize) -> usize {
    PLIC_BASE.load(Relaxed) + 0x2000 + ctx(TARGET_HART.load(Relaxed)) * 0x80 + (irq / 32) * 4
}
fn threshold() -> usize {
    PLIC_BASE.load(Relaxed) + 0x20_0000 + ctx(TARGET_HART.load(Relaxed)) * 0x1000
}
fn claim_reg() -> usize {
    threshold() + 4
}

/// The enable bits we want, per 32-source word. Line actors on any hart
/// and the interrupt path all change them, so a read-modify-write of the
/// PLIC register itself could lose an update (two devices share a word).
static ENABLED: [AtomicU32; MAX_IRQ / 32] = [const { AtomicU32::new(0) }; MAX_IRQ / 32];

fn set_enabled(irq: usize, on: bool) {
    let shadow = &ENABLED[irq / 32];
    let bit = 1u32 << (irq % 32);
    if on {
        shadow.fetch_or(bit, SeqCst);
    } else {
        shadow.fetch_and(!bit, SeqCst);
    }
    // Write until the register holds the latest wish: whoever writes a
    // stale value sees the shadow changed under it and writes again.
    loop {
        let v = shadow.load(SeqCst);
        arch::write32(enable_word(irq), v);
        if shadow.load(SeqCst) == v {
            break;
        }
    }
    if on {
        // QEMU's PLIC does not re-evaluate its output when an enable bit
        // changes, so a source that went pending while disabled (a device
        // that finished before its driver's #subscribe or #ack reached the
        // line actor) would never interrupt. Rewriting the threshold makes
        // it look again; on real hardware this is a no-op.
        arch::write32(threshold(), 0);
    }
}

/// Route all sources to `hart`'s S-mode context with threshold 0.
pub fn init(plic_base: usize, hart: usize) {
    PLIC_BASE.store(plic_base, Relaxed);
    TARGET_HART.store(hart, Relaxed);
    arch::write32(threshold(), 0);
}

pub fn on_interrupt(hart: &Hart) {
    loop {
        let irq = arch::read32(claim_reg()) as usize;
        if irq == 0 {
            break;
        }
        CLAIMED.fetch_add(1, Relaxed);
        // Complete while still enabled (the PLIC ignores completions for
        // disabled sources), then disable until the driver's #ack.
        arch::write32(claim_reg(), irq as u32);
        if irq < MAX_IRQ {
            set_enabled(irq, false);
            let sub = SUBSCRIBER[irq].load(Acquire);
            if sub != 0 {
                let _ = actor::notify(hart, ActorId::unpack(sub - 1), BIT[irq].load(Relaxed));
            }
        }
    }
}

/// Behaviour of the IRQ line actor for source `irq`:
/// `#subscribe(bit)` (the continuation names the subscriber), `#ack`, `#mask`, `#unmask`.
pub fn line(irq: usize) -> impl FnMut(&mut Ctx, Envelope) + Send {
    assert!(irq > 0 && irq < MAX_IRQ);
    move |_cx: &mut Ctx, mut env: Envelope| match env.msg.tag {
        t if t == tag!("subscribe") => {
            // A subscription is never cancelled, so its reference is kept
            // for good: a driver subscribed to a line stays reachable.
            if let Some(sub) = env.reply.take().map(|r| r.into_target().forever()) {
                BIT[irq].store(1 << env.msg.data[0], Relaxed);
                SUBSCRIBER[irq].store(sub.pack() + 1, Release);
                arch::write32(priority(irq), 1);
                set_enabled(irq, true);
            }
        }
        t if t == tag!("ack") || t == tag!("unmask") => set_enabled(irq, true),
        t if t == tag!("mask") => set_enabled(irq, false),
        _ => {}
    }
}
