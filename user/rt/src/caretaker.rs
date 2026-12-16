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

use abi::{kind, rights, CapSlot, Delivery, Error, NO_CAP};
use protocols::caretaker::{Request, Response};
use protocols::domain::SpawnRequest;
use protocols::Code;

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
        if d.badge == FORWARD {
            return self.forward(d);
        }
        let Ok(Some(r)) = Request::decode(d, &[]) else { return };
        match (d.badge, r) {
            (0, Request::Take { target, me, spawn }) if !self.set_up => {
                self.target = CapSlot(target as u32);
                self.me = CapSlot(me as u32);
                self.spawn = CapSlot(spawn as u32);
                self.set_up = true;
            }
            (REVOKE, Request::Retarget { target }) => {
                // Direction 11: a supervisor points the caretaker at the
                // restarted service, so clients keep their capability.
                if self.revoked {
                    return refuse(d, Error::Dead);
                }
                let Ok(new) = crate::keep(target) else {
                    return refuse(d, Error::BadCap);
                };
                let _ = drop_cap(core::mem::replace(&mut self.target, new));
                let _ = crate::respond(d.reply, Response::Ok);
            }
            (REVOKE, Request::Revoke) => {
                if self.revoked {
                    return refuse(d, Error::Dead);
                }
                self.revoked = true;
                let _ = drop_cap(core::mem::replace(&mut self.target, NO_CAP));
                // The spawn actor stops us and answers the revoker's
                // continuation with #ok once we are dead.
                let me = core::mem::replace(&mut self.me, NO_CAP);
                let e = crate::send_done(self.spawn, d.reply, &SpawnRequest::Stop { actor: me }.encode().message);
                self.me = me;
                refuse(d, e);
            }
            _ => {}
        }
    }

    /// Pass a message from a client on to the target, unchanged.
    fn forward(&mut self, d: &Delivery) {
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
}

/// Answer `d`'s continuation, if any, with `#error(e)`.
fn refuse(d: &Delivery, e: Error) {
    let _ = crate::respond(d.reply, Response::Error { code: Code::from_error(e) });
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
    take_giving(actor, target, spawn, rights::SEND)
}

/// [`take`], with `forward` carrying `forward_rights`: SEND and GRANT for
/// a grantor that keeps it and hands each client its own SEND-only copy
/// (`mint(forward, 0, SEND)`; a badged capability cannot be re-badged, so
/// copies are minted from the forward capability, not the revoke one).
pub fn take_giving(actor: CapSlot, target: CapSlot, spawn: CapSlot, forward_rights: u8) -> Result<Revocable, Error> {
    let me = mint(actor, 0, rights::SEND | rights::KILL)?;
    let forward = mint(actor, FORWARD, forward_rights)?;
    let revoke = mint(actor, REVOKE, rights::SEND | rights::GRANT)?;
    // Queued before anyone else can have a capability to the caretaker,
    // so it is the first message it handles.
    send(actor, NO_CAP, &Request::Take { target: target.0 as u64, me: me.0 as u64, spawn: spawn.0 as u64 }.encode().message)?;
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
    caretaker_giving(spawn, domain, entry, state, target, rights::SEND).await
}

/// [`caretaker`], with a forward capability carrying `forward_rights`
/// (see [`take_giving`]).
pub async fn caretaker_giving(
    spawn: CapSlot,
    domain: CapSlot,
    entry: u64,
    state: *mut Caretaker,
    target: CapSlot,
    forward_rights: u8,
) -> Result<Revocable, Error> {
    // SAFETY: the caller gives us a Caretaker no actor uses yet.
    unsafe { state.write(Caretaker::new()) };
    let actor = crate::domain::Spawn(spawn).actor(domain, entry, state as u64).await?;
    take_giving(actor, target, spawn, forward_rights)
}

/// Point the caretaker at `target` instead (direction 11): `#retarget`
/// through the revoke capability, so the clients' forward capabilities
/// reach a restarted service. The caretaker owns `target` from now on.
/// `reply` gets `#ok`, or `#error(Dead)` once revoked.
pub fn retarget(revoker: CapSlot, target: CapSlot, reply: CapSlot) -> Result<u64, Error> {
    send(revoker, reply, &Request::Retarget { target }.encode().message)
}

/// Revoke: `#revoke` through the revoke capability, with `reply` (a reply
/// slot, `REPLY_NEW`, or `NO_CAP`). The continuation gets `#ok` once the
/// caretaker is dead, `#error(Dead)` if it was already revoked, or
/// `#broken` if it died some other way first. A send that fails with
/// `Dead` means it is gone already.
pub fn revoke(revoker: CapSlot, reply: CapSlot) -> Result<u64, Error> {
    send(revoker, reply, &Request::Revoke.encode().message)
}
