//! Interposition (milestone 8): proxy actors that stand between clients and
//! a target. Clients get a capability to the proxy instead of the target;
//! they cannot tell the difference, which is the paper's "if it quacks like
//! a duck" principle, and the kernel keeps a single send path.
//!
//! A proxy forwards a message by passing its receive-window slots straight
//! into its own send: transferred capabilities go along unchanged and the
//! client's continuation travels with the message, so the target answers
//! the client directly.
//!
//! Three flavours, each a plain struct in the program's memory that a
//! handler drives (see [`proxy_entry!`](crate::proxy_entry)):
//! - [`Monitor`] forwards everything and tells an observer
//!   `#observed(badge, tag, data0, data1)`. Capabilities are not copied.
//! - [`Intention`] checks a precondition and either forwards or answers
//!   the client's continuation with `#violation(tag)`.
//! - [`Scheduler`] decides when messages reach the target: it keeps at most
//!   `limit` requests outstanding there and holds the rest in its own queue,
//!   in arrival order. With `limit = 1` it is a serializer.

use abi::{CapSlot, Delivery, Error, Message, NO_CAP, REPLY_NEW};
use protocols::proxy::{Notice, Refusal};
use protocols::Code;

use crate::{drop_cap, keep, send, send_buf};

/// What every proxy does with a delivery.
pub trait Proxy {
    fn handle(&mut self, d: &Delivery);
}

/// The message in `d`, with its transferred capabilities still in the
/// receive window.
pub fn message(d: &Delivery) -> Message {
    Message { tag: d.tag, data: d.data, caps: d.caps }
}

/// Forward `d` to `target` unchanged, continuation included.
pub fn forward(target: CapSlot, d: &Delivery) -> Result<u64, Error> {
    // SAFETY: the payload belongs to this delivery.
    send_buf(target, d.reply, &message(d), unsafe { d.payload() })
}

/// Define a handler entry that runs the proxy whose address is the actor's
/// state (spawn `#actor(entry, &PROXY as *const _ as u64)`).
#[macro_export]
macro_rules! proxy_entry {
    ($name:ident, $ty:ty) => {
        #[no_mangle]
        pub extern "C" fn $name(state: usize, d: &'static $crate::abi::Delivery) -> ! {
            $crate::reclaim(d);
            // SAFETY: the creator passed the address of a `$ty` that only
            // this actor uses.
            let p = unsafe { &mut *(state as *mut $ty) };
            $crate::proxy::Proxy::handle(p, d);
            $crate::done()
        }
    };
}

pub struct Monitor {
    pub target: CapSlot,
    pub observer: CapSlot,
    pub forwarded: u64,
}

impl Monitor {
    pub const fn new() -> Self {
        Monitor { target: NO_CAP, observer: NO_CAP, forwarded: 0 }
    }
}

impl Proxy for Monitor {
    fn handle(&mut self, d: &Delivery) {
        let note = Notice::Observed { badge: d.badge, tag: d.tag, data0: d.data[0], data1: d.data[1] };
        let _ = send(self.observer, NO_CAP, &note.encode().message);
        if forward(self.target, d).is_ok() {
            self.forwarded += 1;
        }
    }
}

pub struct Intention {
    pub target: CapSlot,
    /// The precondition: true lets the message through.
    pub check: fn(&Delivery) -> bool,
    pub violations: u64,
}

impl Intention {
    pub const fn new(check: fn(&Delivery) -> bool) -> Self {
        Intention { target: NO_CAP, check, violations: 0 }
    }
}

impl Proxy for Intention {
    fn handle(&mut self, d: &Delivery) {
        if (self.check)(d) {
            let _ = forward(self.target, d);
            return;
        }
        self.violations += 1;
        crate::println!("intention: rejected #{:x} with data {:?}", d.tag, &d.data[..2]);
        // The continuation, if any, learns why; dropping it instead would
        // only say #broken.
        let _ = crate::respond(d.reply, Refusal::Violation { tag: d.tag, data0: d.data[0] });
    }
}

/// Largest payload a [`Scheduler`] holds for a queued message.
pub const HELD_MAX: usize = 256;
/// Most requests a [`Scheduler`] lets the target work on at once.
pub const LIMIT_MAX: usize = 8;

#[derive(Clone, Copy)]
struct Held {
    msg: Message,
    reply: CapSlot,
    len: usize,
    buf: [u8; HELD_MAX],
}

const NOTHING: Held = Held { msg: Message { tag: 0, data: [0; 5], caps: [NO_CAP; 2] }, reply: NO_CAP, len: 0, buf: [0; HELD_MAX] };

pub struct Scheduler<const N: usize> {
    pub target: CapSlot,
    /// Requests allowed at the target at once (1: a serializer).
    pub limit: usize,
    queue: [Held; N],
    head: usize,
    len: usize,
    /// (badge of our continuation, client's continuation) per request at
    /// the target.
    out: [(u64, CapSlot); LIMIT_MAX],
    outstanding: usize,
    /// How many requests were ever held back, and the most outstanding.
    pub held: u64,
    pub max_outstanding: usize,
}

impl<const N: usize> Scheduler<N> {
    pub const fn new(limit: usize) -> Self {
        Scheduler {
            target: NO_CAP,
            limit,
            queue: [NOTHING; N],
            head: 0,
            len: 0,
            out: [(0, NO_CAP); LIMIT_MAX],
            outstanding: 0,
            held: 0,
            max_outstanding: 0,
        }
    }

    /// Send a request to the target with our own continuation, and remember
    /// the client's.
    fn dispatch(&mut self, m: &Message, client: CapSlot, payload: &[u8]) {
        match send_buf(self.target, REPLY_NEW, m, payload) {
            Ok(badge) => {
                self.out[self.outstanding] = (badge, client);
                self.outstanding += 1;
                self.max_outstanding = self.max_outstanding.max(self.outstanding);
            }
            Err(e) => {
                refuse(client, e);
            }
        }
    }

    fn next(&mut self) {
        while self.outstanding < self.limit.min(LIMIT_MAX) && self.len > 0 {
            let h = self.queue[self.head % N];
            self.head += 1;
            self.len -= 1;
            self.dispatch(&h.msg, h.reply, &h.buf[..h.len]);
            // Kept capabilities were copied (or, for continuations, moved).
            for c in h.msg.caps {
                if c != NO_CAP {
                    let _ = drop_cap(c);
                }
            }
        }
    }
}

impl<const N: usize> Proxy for Scheduler<N> {
    fn handle(&mut self, d: &Delivery) {
        // SAFETY: the payload belongs to this delivery.
        let payload = unsafe { d.payload() };
        // An answer from the target: pass it to the client it belongs to.
        if let Some(i) = self.out[..self.outstanding].iter().position(|&(b, _)| d.is_reply(b)) {
            let client = self.out[i].1;
            self.out[i] = self.out[self.outstanding - 1];
            self.outstanding -= 1;
            let _ = send_buf(client, d.reply, &message(d), payload);
            return self.next();
        }
        // A one-way message needs no ordering against answers.
        if d.reply == NO_CAP {
            let _ = forward(self.target, d);
            return;
        }
        let Ok(client) = keep(d.reply) else { return };
        if self.outstanding < self.limit.min(LIMIT_MAX) && self.len == 0 {
            return self.dispatch(&message(d), client, payload);
        }
        // Hold it: keep what came with it, so it survives this handler.
        if self.len == N || payload.len() > HELD_MAX {
            refuse(client, Error::Full);
            return;
        }
        let mut h = Held { msg: message(d), reply: client, len: payload.len(), buf: [0; HELD_MAX] };
        h.buf[..payload.len()].copy_from_slice(payload);
        for c in h.msg.caps.iter_mut() {
            if *c != NO_CAP {
                *c = keep(*c).unwrap_or(NO_CAP);
            }
        }
        self.queue[(self.head + self.len) % N] = h;
        self.len += 1;
        self.held += 1;
    }
}

/// Answer `client` with `#error(e)`.
fn refuse(client: CapSlot, e: Error) {
    let _ = send(client, NO_CAP, &Refusal::Error { code: Code::from_error(e) }.encode().message);
}
