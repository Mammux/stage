//! Revocation through caretakers (design direction 10).
//!
//! A caretaker is a forwarding actor that stands in front of one
//! capability, after Redell's caretaker pattern. Whoever holds the real
//! capability (the grantor) puts a caretaker in front of it, hands out the
//! caretaker's *forward* capability instead, and keeps its *revoke*
//! capability. Revoking makes the caretaker drop the real capability and
//! end:
//!
//! - later sends through the forward capability fail with `Dead` (the
//!   caretaker's slot generation moved on), and copies of it everywhere go
//!   stale at once: nothing has to find them;
//! - a request that reached the caretaker after the revocation answers
//!   `#error(Dead)`, or breaks with `#broken(Undeliverable)` if the
//!   caretaker died first; it never reaches the target;
//! - requests already forwarded are the target's: the client's
//!   continuation travelled with them, so they are answered as usual.
//!
//! The revoker's continuation gets `#ok` from the spawn actor once the
//! caretaker is dead, so when a revoker's ask completes, no message can
//! reach the target through the caretaker any more.
//!
//! The caretaker lives in the grantor's domain, so it can use the
//! grantor's slots, and forwards with `send_done` (one system call per
//! message, no copy of the payload beyond the kernel's). Forwarding is
//! transparent, like [`proxy`](crate::proxy): the receive-window slots go
//! along, so transferred capabilities and the client's continuation reach
//! the target, and the target answers the client directly. The target
//! sees the badge of the caretaker's capability, not the client's.
//!
//! The grantor can also point the caretaker at another capability with
//! `#retarget` ([`retarget`]): a supervisor does that when it restarts the
//! service behind it (direction 11), so clients keep a working forward
//! capability across restarts.
//!
//! Not transitive: capabilities passed back through a caretaker are not
//! wrapped in caretakers of their own (a membrane can come later).
//!
//! The three capabilities to one caretaker actor are told apart by badge:
//! [`FORWARD`] (SEND only, for clients), [`REVOKE`] (SEND and GRANT, so
//! it can be passed to a supervisor) and 0, which only the creator's
//! setup message uses. A client cannot re-badge its forward capability,
//! so it cannot revoke; a `#revoke` sent through the forward capability is
//! just forwarded to the target.
//!
//! Setting one up (the creator and the caretaker share a domain):
//!
//! 1. ask the spawn actor for an actor running a [`caretaker_entry!`]
//!    handler, in the creator's domain (with SPAWN), with the address of a
//!    [`Caretaker`] that only it uses as its state;
//! 2. call [`take`] with the `#actor` answer's capability, the slot of
//!    the real capability (the caretaker owns it from now on) and the
//!    slot of a spawn capability; it returns the forward and revoke
//!    capabilities.
//!
//! [`caretaker`] does both as one `async` step on an [`exec`](crate::exec)
//! executor. [`revoke`] sends `#revoke` through the revoke capability.

use abi::{kind, rights, tag, CapSlot, Delivery, Error, Message, NO_CAP};

use crate::{drop_cap, mint, send};

pub use abi::caretaker::{FORWARD, REVOKE};

/// A caretaker's state: the actor's state pointer points at one of these.
pub struct Caretaker {
    /// The real capability (`NO_CAP` once revoked).
    target: CapSlot,
    /// The caretaker's own capability with KILL and without GRANT: it is
    /// moved to the spawn actor with `#stop`.
    me: CapSlot,
    spawn: CapSlot,
    set_up: bool,
    revoked: bool,
    /// Messages forwarded so far.
    pub forwarded: u64,
}

impl Caretaker {
    #[allow(clippy::new_without_default)]
    pub const fn new() -> Self {
        Caretaker { target: NO_CAP, me: NO_CAP, spawn: NO_CAP, set_up: false, revoked: false, forwarded: 0 }
    }

    /// True once `#revoke` has been handled.
    pub fn revoked(&self) -> bool {
        self.revoked
    }

    /// Handle one delivery: the caretaker's whole behaviour.
    pub fn handle(&mut self, d: &Delivery) {
        if d.kind != kind::REQUEST {
            return;
        }
        match d.badge {
            0 if d.tag == tag!("take") && !self.set_up => {
                self.target = CapSlot(d.data[0] as u32);
                self.me = CapSlot(d.data[1] as u32);
                self.spawn = CapSlot(d.data[2] as u32);
                self.set_up = true;
            }
            FORWARD => {
                if self.revoked || self.target == NO_CAP {
                    return refuse(d, Error::Dead);
                }
                self.forwarded += 1;
                // SAFETY: the payload belongs to this delivery.
                let e = crate::send_buf_done(self.target, d.reply, &crate::proxy::message(d), unsafe { d.payload() });
                // Only a failed send returns: the target is gone or full.
                self.forwarded -= 1;
                refuse(d, e);
            }
            REVOKE if d.tag == tag!("retarget") => {
                // Direction 11: a supervisor points the caretaker at the
                // restarted service, so clients keep their capability.
                if self.revoked {
                    return refuse(d, Error::Dead);
                }
                let Ok(new) = crate::keep(d.caps[0]) else {
                    return refuse(d, Error::BadCap);
                };
                let _ = drop_cap(core::mem::replace(&mut self.target, new));
                let _ = send(d.reply, NO_CAP, &Message::new(tag!("ok")));
            }
            REVOKE if d.tag == tag!("revoke") => {
                if self.revoked {
                    return refuse(d, Error::Dead);
                }
                self.revoked = true;
                let _ = drop_cap(core::mem::replace(&mut self.target, NO_CAP));
                // The spawn actor stops us and answers the revoker's
                // continuation with #ok once we are dead.
                let mut m = Message::new(tag!("stop"));
                m.caps[0] = core::mem::replace(&mut self.me, NO_CAP);
                let e = crate::send_done(self.spawn, d.reply, &m);
                self.me = m.caps[0];
                refuse(d, e);
            }
            _ => {}
        }
    }
}

/// Answer `d`'s continuation, if any, with `#error(e)`.
fn refuse(d: &Delivery, e: Error) {
    let _ = send(d.reply, NO_CAP, &Message::with(tag!("error"), [e.code() as u64]));
}

/// Define the handler entry of a caretaker whose [`Caretaker`] is the
/// actor's state.
#[macro_export]
macro_rules! caretaker_entry {
    ($name:ident) => {
        #[no_mangle]
        pub extern "C" fn $name(state: usize, d: &'static $crate::abi::Delivery) -> ! {
            $crate::reclaim(d);
            // SAFETY: the creator passed the address of a `Caretaker` that
            // only this actor uses.
            let c = unsafe { &mut *(state as *mut $crate::caretaker::Caretaker) };
            c.handle(d);
            $crate::done()
        }
    };
}

/// The two capabilities a caretaker gives out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Revocable {
    /// For clients: SEND only, badged [`FORWARD`].
    pub forward: CapSlot,
    /// For the grantor: SEND and GRANT, badged [`REVOKE`].
    pub revoke: CapSlot,
}

/// Put the caretaker `actor` (the unbadged capability the spawn actor's
/// `#actor` answer brought, kept in a slot) in front of `target`. The
/// caretaker owns `target` from now on; `spawn` must stay valid while it
/// lives. `actor` is used up.
pub fn take(actor: CapSlot, target: CapSlot, spawn: CapSlot) -> Result<Revocable, Error> {
    let me = mint(actor, 0, rights::SEND | rights::KILL)?;
    let forward = mint(actor, FORWARD, rights::SEND)?;
    let revoke = mint(actor, REVOKE, rights::SEND | rights::GRANT)?;
    // Queued before anyone else can have a capability to the caretaker,
    // so it is the first message it handles.
    send(actor, NO_CAP, &Message::with(tag!("take"), [target.0 as u64, me.0 as u64, spawn.0 as u64]))?;
    drop_cap(actor)?;
    Ok(Revocable { forward, revoke })
}

/// Create a caretaker in front of `target`: an actor at `entry` (a
/// [`caretaker_entry!`] handler) in the domain of `domain` (SPAWN), with
/// `state` as its [`Caretaker`]. Runs on an [`exec`](crate::exec) task.
pub async fn caretaker(
    spawn: CapSlot,
    domain: CapSlot,
    entry: u64,
    state: *mut Caretaker,
    target: CapSlot,
) -> Result<Revocable, Error> {
    // SAFETY: the caller gives us a Caretaker no actor uses yet.
    unsafe { state.write(Caretaker::new()) };
    let mut m = Message::with(tag!("actor"), [entry, state as u64]);
    m.caps[0] = domain;
    let d = crate::exec::ask(spawn, &m)?.await;
    if d.tag != tag!("actor") || d.kind != kind::REPLY {
        return Err(if d.tag == tag!("error") { Error::from_code(d.data[0] as i64).unwrap_or(Error::BadCap) } else { Error::Dead });
    }
    let actor = crate::keep(d.caps[0])?;
    take(actor, target, spawn)
}

/// Point the caretaker at `target` instead (direction 11): `#retarget`
/// through the revoke capability, so the clients' forward capabilities
/// reach a restarted service. The caretaker owns `target` from now on.
/// `reply` gets `#ok`, or `#error(Dead)` once revoked.
pub fn retarget(revoker: CapSlot, target: CapSlot, reply: CapSlot) -> Result<u64, Error> {
    let mut m = Message::new(tag!("retarget"));
    m.caps[0] = target;
    send(revoker, reply, &m)
}

/// Revoke: `#revoke` through the revoke capability, with `reply` (a reply
/// slot, `REPLY_NEW`, or `NO_CAP`). The continuation gets `#ok` once the
/// caretaker is dead, `#error(Dead)` if it was already revoked, or
/// `#broken` if it died some other way first. A send that fails with
/// `Dead` means it is gone already.
pub fn revoke(revoker: CapSlot, reply: CapSlot) -> Result<u64, Error> {
    send(revoker, reply, &Message::new(tag!("revoke")))
}
