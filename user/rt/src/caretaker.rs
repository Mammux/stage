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
//! Capability-bearing answers become a membrane: a caretaker keeps the
//! client's continuation for every ask, receives the target's answer, and
//! wraps every capability in that answer with a new forward badge of the
//! same caretaker. A file-system `#dir` answer is one case of this; a
//! returned actor capability is another. Revoking or retargeting the
//! caretaker drops the wrapped capabilities too, so every capability
//! obtained through it goes stale at once. Display windows, file writers,
//! GPU modes and link registry proxies stay direct because their lifetime
//! is observed by `#unreferenced`. (Only capabilities that can be used as
//! an actor target are meaningfully forwarded this way; carry
//! domain/buffer/DMA capabilities through a separate capability when they
//! must cross a caretaker.)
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

use abi::{kind, rights, tag, CapSlot, Delivery, Error, Message, NO_CAP, REPLY_NEW};
use protocols::caretaker::{Request, Response};
use protocols::domain::SpawnRequest;
use protocols::fs::Response as FsError;
use protocols::Code;

use crate::{drop_cap, mint, send};

pub use abi::caretaker::{FORWARD, REVOKE};

/// Wrapped capabilities behind a caretaker: forward capabilities badged
/// [`WRAP_FORWARD`] + the index in `wrapped`.
const MAX_WRAPPED: usize = 16;
const WRAP_FORWARD: u64 = 1 << 63 | 0xca7e_d000;
const WRAP_INDEX_MASK: u64 = 0xff;
/// Pending addresses with a continuation: the reply badge from the target
/// and the client's continuation.
const MAX_PENDING: usize = 8;

/// A caretaker's state: the actor's state pointer points at one of these.
pub struct Caretaker {
    /// The real capability (`NO_CAP` once revoked).
    target: CapSlot,
    /// Capabilities obtained through this caretaker, each behind a
    /// forward badge of this caretaker.
    wrapped: [CapSlot; MAX_WRAPPED],
    /// A capability to this caretaker with GRANT, for minting wrapped
    /// forward capabilities.
    self_cap: CapSlot,
    /// Requests with a continuation whose answer from the target is on
    /// its way.
    pending: [(u64, CapSlot); MAX_PENDING],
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
        Caretaker {
            target: NO_CAP,
            wrapped: [NO_CAP; MAX_WRAPPED],
            self_cap: NO_CAP,
            pending: [(0, NO_CAP); MAX_PENDING],
            me: NO_CAP,
            spawn: NO_CAP,
            set_up: false,
            revoked: false,
            forwarded: 0,
        }
    }

    /// True once `#revoke` has been handled.
    pub fn revoked(&self) -> bool {
        self.revoked
    }

    /// Handle one delivery: the caretaker's whole behaviour.
    pub fn handle(&mut self, d: &Delivery) {
        if d.kind != kind::REQUEST {
            self.reply(d);
            return;
        }
        let is_wrap_forward = (d.badge & !WRAP_INDEX_MASK) == WRAP_FORWARD;
        if d.badge == FORWARD || is_wrap_forward {
            return match self.target_for(d.badge) {
                Some(t) => self.forward_to(t, d),
                None => refuse(d, Error::Dead),
            };
        }
        let Ok(Some(r)) = Request::decode(d, &[]) else { return };
        match (d.badge, r) {
            (0, Request::Take { target, me, spawn }) if !self.set_up => {
                self.target = CapSlot(target as u32);
                self.me = CapSlot(me as u32);
                self.spawn = CapSlot(spawn as u32);
                if d.caps[0] != NO_CAP {
                    if let Ok(s) = crate::keep(d.caps[0]) {
                        self.self_cap = s;
                    }
                }
                self.set_up = true;
                // The creator's continuation (if it sent one): a forward
                // capability handed out before this is handled would reach
                // a caretaker whose target is still unset, since the take
                // and the client's first request may come from different
                // harts.
                if d.reply != NO_CAP {
                    let _ = crate::respond(d.reply, Response::Ok);
                }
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
                self.drop_wrapped();
                let _ = drop_cap(core::mem::replace(&mut self.target, new));
                let _ = crate::respond(d.reply, Response::Ok);
            }
            (REVOKE, Request::Revoke) => {
                if self.revoked {
                    return refuse(d, Error::Dead);
                }
                self.revoked = true;
                self.drop_wrapped();
                let _ = drop_cap(core::mem::replace(&mut self.target, NO_CAP));
                if self.self_cap != NO_CAP {
                    let _ = drop_cap(core::mem::replace(&mut self.self_cap, NO_CAP));
                }
                for p in self.pending.iter_mut() {
                    if p.1 != NO_CAP {
                        fail_reply(core::mem::replace(&mut p.1, NO_CAP), Error::Dead);
                    }
                    p.0 = 0;
                }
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

    /// The real target behind a forward badge, if it is still valid.
    fn target_for(&self, b: u64) -> Option<CapSlot> {
        if self.revoked {
            return None;
        }
        if b == FORWARD {
            return (self.target != NO_CAP).then_some(self.target);
        }
        let i = (b & WRAP_INDEX_MASK) as usize;
        (i < MAX_WRAPPED && self.wrapped[i] != NO_CAP).then_some(self.wrapped[i])
    }

    /// Drop every capability obtained through this caretaker; their
    /// forward badges stay dead.
    fn drop_wrapped(&mut self) {
        for t in self.wrapped.iter_mut() {
            if *t != NO_CAP {
                let _ = drop_cap(core::mem::replace(t, NO_CAP));
            }
        }
        for p in self.pending.iter_mut() {
            if p.1 != NO_CAP {
                fail_reply(core::mem::replace(&mut p.1, NO_CAP), Error::Dead);
            }
            p.0 = 0;
        }
    }

    /// Pass a one-way message from a client on to the target unchanged;
    /// asks get our own continuation so the answer can go through the
    /// membrane, except requests whose answer carries a capability whose
    /// lifetime is observed by `#unreferenced` (windows, file writers,
    /// framebuffers) or a link registry proxy, which stay direct.
    fn forward_to(&mut self, target: CapSlot, d: &Delivery) {
        if self.revoked || target == NO_CAP {
            return refuse(d, Error::Dead);
        }
        if d.reply != NO_CAP && !stays_direct(d.tag) {
            return self.intercept(target, d);
        }
        self.forwarded += 1;
        // SAFETY: the payload belongs to this delivery.
        let e = crate::send_buf_done(target, d.reply, &crate::proxy::message(d), unsafe { d.payload() });
        // Only a failed send returns: the target is gone or full.
        self.forwarded -= 1;
        refuse(d, e);
    }

    /// Forward a request with our own continuation, so capability-bearing
    /// answers can be put behind us.
    fn intercept(&mut self, target: CapSlot, d: &Delivery) {
        let Some(p) = self.pending.iter().position(|p| p.0 == 0) else {
            return refuse(d, Error::Full);
        };
        let Ok(client_reply) = crate::keep(d.reply) else {
            return refuse(d, Error::Dead);
        };
        // SAFETY: the payload belongs to this delivery.
        match crate::send_buf(target, REPLY_NEW, &crate::proxy::message(d), unsafe { d.payload() }) {
            Ok(badge) => {
                self.pending[p] = (badge, client_reply);
                self.forwarded += 1;
            }
            Err(e) => fail_reply(client_reply, e),
        }
    }

    /// Keep the target's returned capabilities and give the client
    /// forward badges of this caretaker instead.
    fn wrap_caps(&mut self, d: &Delivery, m: &mut Message) -> Result<[CapSlot; 2], Error> {
        let mut idx = [usize::MAX; 2];
        let mut slots = self.wrapped.iter().enumerate().filter(|(_, c)| **c == NO_CAP).map(|(i, _)| i);
        for i in 0..2 {
            if d.caps[i] != NO_CAP {
                idx[i] = slots.next().ok_or(Error::Full)?;
            }
        }
        let mut minted = [NO_CAP; 2];
        for i in 0..2 {
            if d.caps[i] == NO_CAP {
                continue;
            }
            let Ok(cap) = crate::keep(d.caps[i]) else {
                self.rollback(&idx, &minted);
                return Err(Error::BadCap);
            };
            self.wrapped[idx[i]] = cap;
            match crate::mint(self.self_cap, WRAP_FORWARD | idx[i] as u64, rights::SEND) {
                Ok(f) => {
                    minted[i] = f;
                    m.caps[i] = f;
                }
                Err(e) => {
                    let _ = drop_cap(cap);
                    self.wrapped[idx[i]] = NO_CAP;
                    self.rollback(&idx, &minted);
                    return Err(e);
                }
            }
        }
        Ok(minted)
    }

    fn rollback(&mut self, idx: &[usize; 2], minted: &[CapSlot; 2]) {
        for i in 0..2 {
            if minted[i] != NO_CAP {
                let _ = drop_cap(minted[i]);
            }
            if idx[i] != usize::MAX && self.wrapped[idx[i]] != NO_CAP {
                let _ = drop_cap(core::mem::replace(&mut self.wrapped[idx[i]], NO_CAP));
            }
        }
    }

    /// A reply to one of our intercepted requests.
    fn reply(&mut self, d: &Delivery) {
        let Some(p) = self.pending.iter().position(|p| p.0 != 0 && p.0 == d.badge) else { return };
        let (_, client_reply) = core::mem::replace(&mut self.pending[p], (0, NO_CAP));
        if d.kind == kind::BROKEN {
            // Dropping the client's continuation gives it #broken(Dropped),
            // the same answer a target that drops a direct request gives.
            let _ = drop_cap(client_reply);
            return;
        }
        let mut m = crate::proxy::message(d);
        let minted = match self.wrap_caps(d, &mut m) {
            Ok(m) => m,
            Err(e) => return fail_reply(client_reply, e),
        };
        // SAFETY: the payload belongs to this delivery.
        let _ = crate::send_buf(client_reply, NO_CAP, &m, unsafe { d.payload() });
        let _ = drop_cap(client_reply);
        for f in minted {
            if f != NO_CAP {
                let _ = drop_cap(f);
            }
        }
    }
}

/// Whether a request's answer keeps its capability outside the membrane:
/// display windows (`#window`, `#listwindow`), file writers (`#create`),
/// the GPU framebuffer (`#mode`) and a link registry proxy (`#peer`).
/// Their lifetime is observed by the kernel's `#unreferenced`; a wrapped
/// copy held here would outlive the client's own copy.
fn stays_direct(t: u64) -> bool {
    t == tag!("window") || t == tag!("listwindow") || t == tag!("create") || t == tag!("mode") || t == tag!("peer")
}

/// Answer a kept client continuation with `#error(e)` and drop it.
fn fail_reply(reply: CapSlot, e: Error) {
    let m = FsError::Error { code: Code::from_error(e) }.encode().message;
    let _ = crate::send(reply, NO_CAP, &m);
    let _ = drop_cap(reply);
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
/// lives. `actor` is used up. Returns only once the caretaker has handled
/// the take, so its forward capability is usable at once even on several
/// harts.
pub async fn take(actor: CapSlot, target: CapSlot, spawn: CapSlot) -> Result<Revocable, Error> {
    take_giving(actor, target, spawn, rights::SEND).await
}

/// [`take`], with `forward` carrying `forward_rights`: SEND and GRANT for
/// a grantor that keeps it and hands each client its own SEND-only copy
/// (`mint(forward, 0, SEND)`; a badged capability cannot be re-badged, so
/// copies are minted from the forward capability, not the revoke one).
pub async fn take_giving(actor: CapSlot, target: CapSlot, spawn: CapSlot, forward_rights: u8) -> Result<Revocable, Error> {
    let me = mint(actor, 0, rights::SEND | rights::KILL)?;
    let self_cap = mint(actor, 0, rights::SEND | rights::GRANT)?;
    let forward = mint(actor, FORWARD, forward_rights)?;
    let revoke = mint(actor, REVOKE, rights::SEND | rights::GRANT)?;
    let mut m = Request::Take { target: target.0 as u64, me: me.0 as u64, spawn: spawn.0 as u64 }.encode().message;
    m.caps[0] = self_cap;
    let asked = crate::exec::ask(actor, &m);
    let _ = drop_cap(self_cap);
    let reply = match asked {
        Ok(a) => a.await,
        Err(e) => {
            let _ = drop_cap(actor);
            return Err(e);
        }
    };
    drop_cap(actor)?;
    if reply.kind != kind::REPLY || reply.tag != tag!("ok") {
        return Err(Error::Dead);
    }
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
    take_giving(actor, target, spawn, forward_rights).await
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
