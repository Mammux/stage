//! A supervised team of actors in a program's own domain: worker actors
//! that are restarted when they die, in a few lines.
//!
//! [`Supervisor`](crate::supervisor::Supervisor) restarts services that
//! each have a domain of their own, started by an `async` conversation. A
//! [`Team`] is the light version for actors a program starts in its own
//! domain with [`Workers`] (an entry and a state word each), as `pprimes`
//! does: no executor task, no name server.
//!
//! ```ignore
//! static mut TEAM: Team<4> = Team::new();
//!
//! // Once the program has its Workers (Setup::Workers):
//! for i in 0..4 {
//!     team().add(_start, i + 1, Restart::Permanent);
//! }
//! team().limit(5, timebase);          // at most 5 restarts a second
//! team().start(&workers)?;
//!
//! // In the handler, for every delivery:
//! match team().handle(d) {
//!     Event::Up(i) => { /* team().cap(i) is member i's capability */ }
//!     Event::Down { member, restarting, .. } => { /* its asks broke */ }
//!     Event::GaveUp { .. } => { /* every member is stopped */ }
//!     Event::None => { /* not the team's: handle d */ }
//! }
//! ```
//!
//! [`start`](Team::start) asks the spawn actor for every member at once
//! and returns; each member comes up as an [`Event::Up`] when its `#actor`
//! answer arrives, and is then watched with `#monitor`. When a member
//! goes down, its [`Restart`] policy says whether it is started again
//! (one for one: the others keep running). More than the
//! [limit](Team::limit) of restarts in the period gives up: every member
//! is stopped. [`stop`](Team::stop) ends the team on purpose; its members'
//! deaths are then not restarts.
//!
//! The team holds each member's capability (SEND, GRANT, KILL). Hand out
//! `rt::mint(team.cap(i), badge, SEND)` copies, or ask through it. A
//! member's capability changes when it is restarted: look it up with
//! [`cap`](Team::cap) each time rather than keeping it.
//!
//! Its asks to the spawn actor are plain sends whose answers come to the
//! actor's handler, so the team works with or without an
//! [`exec`](crate::exec) executor; hand it every delivery the executor
//! does not take.

use abi::{down, kind, rights, CapSlot, Delivery, Error, NO_CAP, REPLY_NEW};
use protocols::domain::{SpawnReply, SpawnRequest};

use crate::program::Workers;
use crate::supervisor::Limit;

/// A handler entry, as [`rt::entry!`](crate::entry) defines one.
pub type Entry = extern "C" fn(usize, &'static Delivery) -> !;

/// When a member that went down is started again (Erlang's names).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Restart {
    /// Always.
    Permanent,
    /// Only if it died abnormally: it faulted or overran its slice (not
    /// when it was stopped or ended itself).
    Transient,
    /// Never.
    Temporary,
}

impl Restart {
    fn wants(self, reason: u64) -> bool {
        match self {
            Restart::Permanent => true,
            Restart::Transient => reason == down::FAULTED || reason == down::OVERRUN,
            Restart::Temporary => false,
        }
    }
}

/// What a delivery meant to the team.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// Not the team's.
    None,
    /// Member `.0` is running, for the first time or again: its
    /// capability is [`Team::cap`].
    Up(usize),
    /// `member` went down (`abi::down` reason; 0 if it could not be
    /// started); `restarting` if a new one is on its way. Its asks have
    /// broken or will break.
    Down { member: usize, reason: u64, restarting: bool },
    /// `member` went down and the restart limit is reached: every member
    /// has been stopped, and nothing is restarted any more.
    GaveUp { member: usize, reason: u64 },
}

/// A request slot at one member, from [`Team::pick`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ticket {
    pub member: usize,
    /// The member's capability when it was picked.
    pub cap: CapSlot,
    gen: u32,
}

#[derive(Clone, Copy)]
struct Member {
    entry: Option<Entry>,
    state: u64,
    restart: Restart,
    /// SEND, GRANT, KILL; `NO_CAP` while down.
    actor: CapSlot,
    /// Badge of the `#actor` ask in flight, or of the `#monitor` of the
    /// running incarnation; 0 for none.
    starting: u64,
    watch: u64,
    restarts: u32,
    /// Requests out at it ([`Team::pick`]), and its incarnation.
    load: u32,
    gen: u32,
    /// A client found it dead before its `#down` came ([`Team::lost`]).
    lost: bool,
}

const EMPTY: Member = Member { entry: None, state: 0, restart: Restart::Temporary, actor: NO_CAP, starting: 0, watch: 0, restarts: 0, load: 0, gen: 0, lost: false };

/// Up to `N` actors in the program's domain, supervised one for one.
pub struct Team<const N: usize> {
    spawn: CapSlot,
    domain: CapSlot,
    members: [Member; N],
    len: usize,
    limit: Limit,
    gave_up: bool,
    stopped: bool,
}

impl<const N: usize> Team<N> {
    /// An empty team; the limit is 3 restarts in 10,000,000 ticks (one
    /// second on QEMU `virt`) until [`limit`](Team::limit) sets another.
    #[allow(clippy::new_without_default)]
    pub const fn new() -> Self {
        Team { spawn: NO_CAP, domain: NO_CAP, members: [EMPTY; N], len: 0, limit: Limit::new(3, 10_000_000), gave_up: false, stopped: false }
    }

    /// The team with one more member, entering at `entry` with `state`
    /// (for a team written out in a `static`).
    pub const fn child(mut self, entry: Entry, state: u64, restart: Restart) -> Self {
        assert!(self.len < N, "the team is full");
        self.members[self.len] = Member { entry: Some(entry), state, restart, ..EMPTY };
        self.len += 1;
        self
    }

    /// Add a member before [`start`](Team::start): its index, or `None`
    /// if the team is full.
    pub fn add(&mut self, entry: Entry, state: u64, restart: Restart) -> Option<usize> {
        if self.len == N {
            return None;
        }
        self.members[self.len] = Member { entry: Some(entry), state, restart, ..EMPTY };
        self.len += 1;
        Some(self.len - 1)
    }

    /// At most `intensity` (below 16) restarts in any `period` ticks; one
    /// more gives up.
    pub fn limit(&mut self, intensity: usize, period: u64) {
        self.limit = Limit::new(intensity, period);
    }

    /// Start every member, with the spawn actor and domain of `w` (which
    /// keeps them: the team only uses them). Members come up as
    /// [`Event::Up`].
    pub fn start(&mut self, w: &Workers) -> Result<(), Error> {
        if !w.ready() {
            return Err(Error::BadCap);
        }
        (self.spawn, self.domain) = (w.spawn, w.domain);
        (0..self.len).try_for_each(|i| self.launch(i))
    }

    fn launch(&mut self, i: usize) -> Result<(), Error> {
        let m = &mut self.members[i];
        let entry = m.entry.ok_or(Error::BadCap)? as usize as u64;
        let w = SpawnRequest::Actor { entry, state: m.state, bound: 0, domain: self.domain }.encode();
        m.starting = crate::send(self.spawn, REPLY_NEW, &w.message)?;
        Ok(())
    }

    /// Members in the team.
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Member `i`'s capability (SEND, GRANT, KILL), or `NO_CAP` while it
    /// is down.
    pub fn cap(&self, i: usize) -> CapSlot {
        self.members[i].actor
    }

    /// Whether member `i` is running.
    pub fn is_up(&self, i: usize) -> bool {
        self.members[i].actor != NO_CAP
    }

    /// Times member `i` has been restarted.
    pub fn restarts(&self, i: usize) -> u32 {
        self.members[i].restarts
    }

    /// True once the restart limit was reached.
    pub fn gave_up(&self) -> bool {
        self.gave_up
    }

    /// Look at a delivery: the spawn actor's answers and the members'
    /// `#down`s are the team's.
    pub fn handle(&mut self, d: &Delivery) -> Event {
        if d.badge == 0 || (d.kind != kind::REPLY && d.kind != kind::BROKEN) {
            return Event::None;
        }
        if let Some(i) = (0..self.len).find(|&i| self.members[i].starting == d.badge) {
            self.members[i].starting = 0;
            return self.started(i, d);
        }
        if let Some(i) = (0..self.len).find(|&i| self.members[i].watch == d.badge) {
            self.members[i].watch = 0;
            let reason = match SpawnReply::decode(d, &[]) {
                Ok(SpawnReply::Down { reason }) => reason,
                // The spawn actor refused to watch it: treat it as gone.
                _ => down::STOPPED,
            };
            let m = &mut self.members[i];
            m.load = 0;
            if m.actor != NO_CAP {
                let _ = crate::drop_cap(m.actor);
                m.actor = NO_CAP;
            }
            return self.went_down(i, reason);
        }
        Event::None
    }

    /// The answer to member `i`'s `#actor`.
    fn started(&mut self, i: usize, d: &Delivery) -> Event {
        let actor = match SpawnReply::decode(d, &[]) {
            Ok(SpawnReply::Actor { actor }) => crate::keep(actor).ok(),
            _ => None,
        };
        let Some(actor) = actor else { return self.went_down(i, 0) };
        if self.stopped || self.gave_up {
            stop(self.spawn, actor);
            return Event::None;
        }
        self.members[i].actor = actor;
        self.members[i].gen = self.members[i].gen.wrapping_add(1);
        (self.members[i].load, self.members[i].lost) = (0, false);
        let watched = crate::mint(actor, 0, rights::SEND);
        let watch = watched.and_then(|w| crate::send(self.spawn, REPLY_NEW, &SpawnRequest::Monitor { actor: w }.encode().message));
        match watch {
            Ok(b) => self.members[i].watch = b,
            // Unwatched, it could die unseen: count it as down now.
            Err(_) => {
                stop(self.spawn, actor);
                self.members[i].actor = NO_CAP;
                return self.went_down(i, 0);
            }
        }
        Event::Up(i)
    }

    fn went_down(&mut self, i: usize, reason: u64) -> Event {
        if self.stopped || self.gave_up {
            return Event::Down { member: i, reason, restarting: false };
        }
        // A failed start (reason 0) counts like a crash.
        if reason != 0 && !self.members[i].restart.wants(reason) {
            return Event::Down { member: i, reason, restarting: false };
        }
        if self.limit.note() {
            self.members[i].restarts += 1;
            if self.launch(i).is_ok() {
                return Event::Down { member: i, reason, restarting: true };
            }
        }
        self.halt();
        self.gave_up = true;
        Event::GaveUp { member: i, reason }
    }

    /// Stop member `i` (one that hangs, say): it goes down with reason
    /// `stopped` and is restarted if its policy is `Permanent`.
    pub fn kill(&mut self, i: usize) {
        let m = &mut self.members[i];
        if m.actor != NO_CAP {
            let _ = crate::send(self.spawn, NO_CAP, &SpawnRequest::Stop { actor: m.actor }.encode().message);
        }
    }

    /// The team as a worker pool: the running member with the fewest
    /// requests out, if that is below `most`, counted as one more. Hand
    /// the ticket back to [`done`](Team::done) when the answer (or
    /// `#broken`) is in. A member that goes down starts again from none,
    /// and tickets from before are ignored.
    pub fn pick(&mut self, most: u32) -> Option<Ticket> {
        let i = (0..self.len).filter(|&i| self.members[i].actor != NO_CAP && !self.members[i].lost && self.members[i].load < most).min_by_key(|&i| self.members[i].load)?;
        self.members[i].load += 1;
        Some(Ticket { member: i, cap: self.members[i].actor, gen: self.members[i].gen })
    }

    /// A request from [`pick`](Team::pick) is over.
    pub fn done(&mut self, t: Ticket) {
        let m = &mut self.members[t.member];
        if m.gen == t.gen && m.actor != NO_CAP {
            m.load = m.load.saturating_sub(1);
        }
    }

    /// The member of `t` could not be reached (`Dead`) or broke the
    /// request: pick no more requests for it until it is up again. Its
    /// `#down` follows and restarts it.
    pub fn lost(&mut self, t: Ticket) {
        let m = &mut self.members[t.member];
        if m.gen == t.gen {
            m.lost = true;
        }
    }

    /// Requests out at member `i`.
    pub fn load(&self, i: usize) -> u32 {
        self.members[i].load
    }

    /// Stop every member on purpose; nothing is restarted after this.
    pub fn stop(&mut self) {
        self.stopped = true;
        self.halt();
    }

    fn halt(&mut self) {
        for m in self.members[..self.len].iter_mut() {
            // A start in flight is stopped when its answer comes; a
            // `#down` still to come is consumed as a final `Down`.
            m.load = 0;
            if m.actor != NO_CAP {
                stop(self.spawn, m.actor);
                m.actor = NO_CAP;
            }
        }
    }
}

/// `#stop` an actor and let go of our capability to it.
fn stop(spawn: CapSlot, actor: CapSlot) {
    let _ = crate::send(spawn, abi::NO_CAP, &SpawnRequest::Stop { actor }.encode().message);
    let _ = crate::drop_cap(actor);
}
