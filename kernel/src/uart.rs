//! Console driver for the NS16550A UART, as a kernel actor. Before user
//! mode (milestones 2–4) drivers are kernel code and use the registers
//! directly; in milestone 5 this moves to a user domain with the registers
//! mapped through `#map_mmio`.
//!
//! * `#start(line, timer)`: subscribe to the IRQ line on notification bit 0 and
//!   enable the receive interrupt.
//! * `#subscribe` (continuation = subscriber): receive `#byte(b)` for input.
//! * `#notify(bits)`: read the receive FIFO in rounds of up to 64 bytes,
//!   send `#byte` to subscribers, then `#ack` the IRQ line once it is empty.
//!   If a subscriber is full, stop reading (the UART FIFO holds the input
//!   back) and retry on a 1 ms `#alarm`.
//! * `#putc(c)`: write one byte.

use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering::*};

use abi::{tag, Message};

use crate::actor::{ActorId, ActorRef, Ctx, Envelope};
use crate::arch;

const RBR: usize = 0; // receive buffer (read)
const THR: usize = 0; // transmit holding (write)
const IER: usize = 1; // interrupt enable
const LSR: usize = 5; // line status
const LSR_DATA_READY: u8 = 1 << 0;
const LSR_THR_EMPTY: u8 = 1 << 5;
const IER_RX_AVAILABLE: u8 = 1 << 0;

/// `#notify` deliveries the console has handled (for the echo demo).
pub static NOTIFIES: AtomicU64 = AtomicU64::new(0);

pub fn putc_raw(base: usize, c: u8) {
    while arch::read8(base + LSR) & LSR_THR_EMPTY == 0 {}
    arch::write8(base + THR, c);
}

/// Bytes read per round before the console lets other actors run.
const ROUND: usize = 64;
const BIT_RETRY: u64 = 1 << 1;

pub fn behaviour(base: usize) -> impl FnMut(&mut Ctx, Envelope) + Send {
    let mut line: Option<ActorId> = None;
    let mut timer: Option<ActorId> = None;
    let mut subscribers: Vec<ActorRef> = Vec::new();
    // A byte that some subscriber could not take yet, and the index of the
    // first subscriber still owed it.
    let mut held: Option<(u8, usize)> = None;
    let mut waiting = false;

    // Deliver `b` to subscribers from index `from`. On Full, remember where
    // we stopped.
    fn offer(cx: &mut Ctx, subs: &[ActorRef], b: u8, from: usize) -> Option<usize> {
        for (i, s) in subs.iter().enumerate().skip(from) {
            if cx.send(s.id(), None, Message::with(tag!("byte"), [b as u64])) == Err(abi::Error::Full) {
                return Some(i);
            }
        }
        None
    }

    move |cx: &mut Ctx, mut env: Envelope| match env.msg.tag {
        t if t == tag!("start") => {
            let l = ActorId::unpack(env.msg.data[0]);
            line = Some(l);
            timer = Some(ActorId::unpack(env.msg.data[1]));
            let me = cx.me;
            cx.send(l, Some(me), Message::with(tag!("subscribe"), [0])).unwrap();
            arch::write8(base + IER, IER_RX_AVAILABLE);
            // Input that arrived before the receive interrupt was enabled may
            // never raise one; read whatever is already waiting.
            cx.send(me, None, Message::new(tag!("more"))).unwrap();
        }
        t if t == tag!("subscribe") => {
            if let Some(s) = env.reply.take().map(|r| r.into_target()) {
                let _ = cx.send(s.id(), None, Message::new(tag!("subscribed")));
                subscribers.push(s);
            }
        }
        // Interrupt (bit 0), retry alarm (bit 1), or "more" after a full round.
        t if t == tag!("notify") || t == tag!("more") => {
            if t == tag!("notify") {
                NOTIFIES.fetch_add(1, Relaxed);
                if env.msg.data[0] & BIT_RETRY != 0 {
                    waiting = false;
                }
            }
            if waiting {
                return; // a retry alarm is pending; it will resume us
            }
            // Flow control without dropping input: if a subscriber is full,
            // stop reading. The UART FIFO fills and the sender is held back,
            // as with real hardware. A 1 ms alarm retries (milestone 6 swaps
            // this for #writable).
            // Backpressure without #writable (milestone 6): stop taking input
            // while our own mailbox (mostly #putc, i.e. output the host is
            // slow to take) or a subscriber's mailbox is a quarter full.
            // With an echo subscriber that bounds both queues well below
            // their capacity.
            let limit = crate::actor::MAILBOX_CAPACITY / 4;
            let mut stalled = cx.mailbox_len() > limit || subscribers.iter().any(|s| crate::actor::mailbox_len(s.id()) > limit);
            if let Some((b, from)) = if stalled { None } else { held.take() } {
                if let Some(i) = offer(cx, &subscribers, b, from) {
                    held = Some((b, i));
                    stalled = true;
                }
            }
            let mut n = 0;
            while !stalled && n < ROUND && arch::read8(base + LSR) & LSR_DATA_READY != 0 {
                let b = arch::read8(base + RBR);
                n += 1;
                if let Some(i) = offer(cx, &subscribers, b, 0) {
                    held = Some((b, i));
                    stalled = true;
                }
            }
            let me = cx.me;
            let more = !stalled && n == ROUND && cx.send(me, None, Message::new(tag!("more"))).is_ok();
            if stalled || (n == ROUND && !more) {
                waiting = true;
                if let Some(tm) = timer {
                    let ms = crate::timer::ms_to_ticks(1);
                    cx.send(tm, Some(me), Message::with(tag!("alarm"), [ms, BIT_RETRY.trailing_zeros() as u64])).unwrap();
                }
            } else if more {
                // Subscribers run before we read more.
            } else if let Some(l) = line {
                // FIFO empty: re-enable the interrupt source.
                cx.send(l, None, Message::new(tag!("ack"))).unwrap();
            }
        }
        t if t == tag!("putc") => putc_raw(base, env.msg.data[0] as u8),
        // Replies once everything sent to the console before it is written.
        t if t == tag!("sync") => {
            let _ = cx.reply(&mut env, Message::new(tag!("synced")));
        }
        _ => {}
    }
}
