//! A name server (design direction 11): clients look capabilities up by
//! name instead of holding them from boot, so a service that is restarted
//! under a new actor is found again.
//!
//! The name server is an actor in its creator's domain, like a
//! [`caretaker`](crate::caretaker), with a [`NameServer`] as its state.
//! Two badges tell its capabilities apart:
//!
//! - [`REGISTER`] (SEND and GRANT), for a supervisor: `#register(name)`
//!   with an actor capability in caps[0] and an optional label (up to 16
//!   bytes, for `#list`) as payload; `#unregister(name)`; and everything a
//!   client may do. The capability must carry GRANT, so the server can hand
//!   out copies; a newer registration under the same name replaces the
//!   older one.
//! - [`LOOKUP`] (SEND and GRANT for the creator, who mints SEND-only copies
//!   for clients): `#lookup(name, wait)` answers `#found(name)` with a
//!   SEND-only copy of the capability (same badge, so it can neither be
//!   copied nor re-badged), or `#none(name)` if nothing is registered under
//!   that name. With `wait` set, a lookup of a missing name waits for the
//!   next registration instead (up to [`WAITERS`] at a time; more answer
//!   `#error(Full)`). `#list` answers `#names(count)` with one label per
//!   line as payload.
//!
//! A `#register` through a lookup capability answers `#error(BadCap)`.
//!
//! The server monitors every actor it registers and forgets the entry
//! when `#down` arrives, so a dead service is not handed out for long. A
//! client can still get a capability that dies a moment later: a send
//! through it then fails with `Dead`, and the client looks the name up
//! again ([`lookup`] with `wait`), which finds the restarted service once
//! its supervisor has registered it.
//!
//! Names are `tag!` values (`abi::tag_of` of the label).
//!
//! Setting one up (the creator and the server share a domain): ask the
//! spawn actor for an actor running a [`nameserver_entry!`] handler with
//! the address of a [`NameServer`] as its state, then call [`take`] with
//! the `#actor` answer's capability and a spawn capability slot; it
//! returns the register and lookup capabilities.

use abi::{kind, rights, tag, CapSlot, Delivery, Error, Message, NO_CAP, REPLY_NEW};

use crate::{drop_cap, keep, mint, send};

pub use abi::names::{LOOKUP, REGISTER};

/// Names one server keeps.
pub const ENTRIES: usize = 16;
/// Lookups that can wait for a registration at the same time.
pub const WAITERS: usize = 8;
/// Longest label kept for `#list`.
pub const LABEL: usize = 16;

#[derive(Clone, Copy)]
struct Entry {
    name: u64,
    cap: CapSlot,
    /// Badge of the `#monitor` continuation: `#down` with it ends the entry.
    watch: u64,
    label: [u8; LABEL],
    len: usize,
}

const EMPTY: Entry = Entry { name: 0, cap: NO_CAP, watch: 0, label: [0; LABEL], len: 0 };

/// A name server's state: the actor's state pointer points at one.
pub struct NameServer {
    spawn: CapSlot,
    set_up: bool,
    entries: [Entry; ENTRIES],
    waiters: [(u64, CapSlot); WAITERS],
    /// Lookups answered so far, and registrations.
    pub lookups: u64,
    pub registrations: u64,
}

impl NameServer {
    #[allow(clippy::new_without_default)]
    pub const fn new() -> Self {
        NameServer { spawn: NO_CAP, set_up: false, entries: [EMPTY; ENTRIES], waiters: [(0, NO_CAP); WAITERS], lookups: 0, registrations: 0 }
    }

    /// Handle one delivery: the name server's whole behaviour.
    pub fn handle(&mut self, d: &Delivery) {
        if d.kind == kind::REPLY && d.tag == tag!("down") {
            if let Some(e) = self.entries.iter_mut().find(|e| e.name != 0 && e.watch == d.badge) {
                let _ = drop_cap(e.cap);
                *e = EMPTY;
            }
            return;
        }
        if d.kind != kind::REQUEST {
            return;
        }
        match (d.badge, d.tag) {
            (0, t) if t == tag!("take") && !self.set_up => {
                self.spawn = CapSlot(d.data[0] as u32);
                self.set_up = true;
            }
            (REGISTER, t) if t == tag!("register") => {
                let r = self.register(d);
                answer(d, r.map(|_| Message::new(tag!("ok"))));
            }
            (REGISTER, t) if t == tag!("unregister") => {
                if let Some(e) = self.entries.iter_mut().find(|e| e.name != 0 && e.name == d.data[0]) {
                    let _ = drop_cap(e.cap);
                    *e = EMPTY;
                }
                answer(d, Ok(Message::new(tag!("ok"))));
            }
            (REGISTER | LOOKUP, t) if t == tag!("lookup") => self.lookup(d),
            (REGISTER | LOOKUP, t) if t == tag!("list") => {
                let mut out = [0u8; ENTRIES * (LABEL + 1)];
                let mut n = 0;
                let mut count = 0;
                for e in self.entries.iter().filter(|e| e.name != 0) {
                    out[n..n + e.len].copy_from_slice(&e.label[..e.len]);
                    out[n + e.len] = b'\n';
                    n += e.len + 1;
                    count += 1;
                }
                let _ = crate::send_buf(d.reply, NO_CAP, &Message::with(tag!("names"), [count]), &out[..n]);
            }
            (LOOKUP, t) if t == tag!("register") || t == tag!("unregister") => answer(d, Err(Error::BadCap)),
            _ => {}
        }
    }

    fn register(&mut self, d: &Delivery) -> Result<(), Error> {
        let name = d.data[0];
        if name == 0 {
            return Err(Error::BadCap);
        }
        let cap = keep(d.caps[0])?;
        // It must be an actor capability with GRANT: we hand out copies.
        let Ok(watched) = mint(cap, 0, rights::SEND) else {
            let _ = drop_cap(cap);
            return Err(Error::BadCap);
        };
        let i = match self.entries.iter().position(|e| e.name == name) {
            Some(i) => {
                let _ = drop_cap(self.entries[i].cap);
                i
            }
            None => match self.entries.iter().position(|e| e.name == 0) {
                Some(i) => i,
                None => {
                    let _ = drop_cap(watched);
                    let _ = drop_cap(cap);
                    return Err(Error::Full);
                }
            },
        };
        let mut m = Message::new(tag!("monitor"));
        m.caps[0] = watched;
        let watch = send(self.spawn, REPLY_NEW, &m).unwrap_or(0);
        // SAFETY: the payload belongs to this delivery.
        let label = unsafe { d.payload() };
        let len = label.len().min(LABEL);
        let mut e = Entry { name, cap, watch, label: [0; LABEL], len };
        e.label[..len].copy_from_slice(&label[..len]);
        self.entries[i] = e;
        self.registrations += 1;
        // Answer the lookups that waited for this name.
        for w in self.waiters.iter_mut().filter(|w| w.0 == name) {
            found(cap, name, w.1);
            *w = (0, NO_CAP);
        }
        Ok(())
    }

    fn lookup(&mut self, d: &Delivery) {
        let (name, wait) = (d.data[0], d.data[1] != 0);
        self.lookups += 1;
        if let Some(e) = self.entries.iter().find(|e| e.name != 0 && e.name == name) {
            return found(e.cap, name, d.reply);
        }
        if !wait {
            let _ = send(d.reply, NO_CAP, &Message::with(tag!("none"), [name]));
            return;
        }
        match self.waiters.iter().position(|w| w.0 == 0) {
            Some(i) => match keep(d.reply) {
                Ok(k) => self.waiters[i] = (name, k),
                Err(_) => {}
            },
            None => answer(d, Err(Error::Full)),
        }
    }
}

/// Answer `reply` with `#found(name)` and a SEND-only copy of `cap`.
fn found(cap: CapSlot, name: u64, reply: CapSlot) {
    let mut m = Message::with(tag!("found"), [name]);
    m.caps[0] = mint(cap, 0, rights::SEND).unwrap_or(NO_CAP);
    if send(reply, NO_CAP, &m).is_err() && m.caps[0] != NO_CAP {
        let _ = drop_cap(m.caps[0]);
    }
}

fn answer(d: &Delivery, r: Result<Message, Error>) {
    let m = r.unwrap_or_else(|e| Message::with(tag!("error"), [e.code() as u64]));
    let _ = send(d.reply, NO_CAP, &m);
}

/// Define the handler entry of a name server whose [`NameServer`] is the
/// actor's state.
#[macro_export]
macro_rules! nameserver_entry {
    ($name:ident) => {
        #[no_mangle]
        pub extern "C" fn $name(state: usize, d: &'static $crate::abi::Delivery) -> ! {
            $crate::reclaim(d);
            // SAFETY: the creator passed the address of a `NameServer`
            // that only this actor uses.
            let s = unsafe { &mut *(state as *mut $crate::nameserver::NameServer) };
            s.handle(d);
            $crate::done()
        }
    };
}

/// The two capabilities a name server gives its creator.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Names {
    /// SEND and GRANT, badged [`REGISTER`]: for supervisors.
    pub register: CapSlot,
    /// SEND and GRANT, badged [`LOOKUP`]: mint SEND-only copies of it for
    /// clients ([`client`]).
    pub lookup: CapSlot,
}

impl Names {
    /// A SEND-only lookup capability for a client.
    pub fn client(&self) -> Result<CapSlot, Error> {
        mint(self.lookup, 0, rights::SEND)
    }
}

/// Make the name server `actor` (the unbadged capability the spawn
/// actor's `#actor` answer brought, kept in a slot) ready; `spawn` is a
/// spawn capability slot in the shared domain that must stay valid while
/// it lives (it monitors with it). `actor` is used up.
pub fn take(actor: CapSlot, spawn: CapSlot) -> Result<Names, Error> {
    let register = mint(actor, REGISTER, rights::SEND | rights::GRANT)?;
    let lookup = mint(actor, LOOKUP, rights::SEND | rights::GRANT)?;
    // Queued before anyone else holds a capability to the server.
    send(actor, NO_CAP, &Message::with(tag!("take"), [spawn.0 as u64]))?;
    drop_cap(actor)?;
    Ok(Names { register, lookup })
}

/// Start a name server: an actor at `entry` (a [`nameserver_entry!`]
/// handler) in the domain of `domain` (SPAWN), with `state` as its
/// [`NameServer`]. Runs on an [`exec`](crate::exec) task.
pub async fn start(spawn: CapSlot, domain: CapSlot, entry: u64, state: *mut NameServer) -> Result<Names, Error> {
    // SAFETY: the caller gives us a NameServer no actor uses yet.
    unsafe { state.write(NameServer::new()) };
    let mut m = Message::with(tag!("actor"), [entry, state as u64]);
    m.caps[0] = domain;
    let d = crate::exec::ask(spawn, &m)?.await;
    if d.tag != tag!("actor") || d.kind != kind::REPLY {
        return Err(Error::Dead);
    }
    take(keep(d.caps[0])?, spawn)
}

/// `#register(name)`: publish `cap` (an actor capability with GRANT; it
/// is copied) under `label`'s name, through a register capability. `reply`
/// gets `#ok` or `#error`.
pub fn register(names: CapSlot, label: &str, cap: CapSlot, reply: CapSlot) -> Result<u64, Error> {
    let mut m = Message::with(tag!("register"), [abi::tag_of(label)]);
    m.caps[0] = cap;
    crate::send_buf(names, reply, &m, label.as_bytes())
}

/// `#unregister(name)` through a register capability.
pub fn unregister(names: CapSlot, label: &str) -> Result<u64, Error> {
    send(names, NO_CAP, &Message::with(tag!("unregister"), [abi::tag_of(label)]))
}

/// Look `name` up (an [`exec`](crate::exec) task): the capability, kept
/// in a slot of this domain, or `Err(BadCap)` if nothing is registered
/// under it. With `wait`, a missing name waits for its registration.
pub async fn lookup(names: CapSlot, name: u64, wait: bool) -> Result<CapSlot, Error> {
    let d = crate::exec::ask(names, &Message::with(tag!("lookup"), [name, wait as u64]))?.await;
    match d.tag {
        t if t == tag!("found") && d.kind == kind::REPLY => keep(d.caps[0]),
        t if t == tag!("error") && d.kind == kind::REPLY => Err(Error::from_code(d.data[0] as i64).unwrap_or(Error::BadCap)),
        t if t == tag!("none") && d.kind == kind::REPLY => Err(Error::BadCap),
        _ => Err(Error::Dead),
    }
}
