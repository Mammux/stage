//! An Erlang-style supervisor (design direction 11): one-for-one restarts
//! with a restart limit per time window.
//!
//! A [`Supervisor`] is bookkeeping that an actor keeps in its state, next
//! to an [`exec`](crate::exec) executor; how to start child `i` is the
//! actor's own `async` function, because starting a program in Stage is a
//! conversation (a domain, its pages, an actor, setup messages). The
//! supervisor does the rest:
//!
//! - [`start`] runs the start function until the child is up and then
//!   [`adopts`](Supervisor::adopt) it: it monitors the child's actor with
//!   the spawn actor's `#monitor`, and publishes the child's client
//!   capability under the child's label in a
//!   [name server](crate::nameserver). A start that fails counts as a
//!   restart, and is tried again while the limit allows.
//! - The actor hands every delivery to [`Supervisor::handle`] (after its
//!   executor). A `#down` from a child's monitor gives
//!   [`Event::Restart`]: the actor spawns a task that calls [`start`] for
//!   that child, and only that child (one-for-one). The other children
//!   keep running untouched.
//! - More than `intensity` restarts within `period` ticks give
//!   [`Event::GaveUp`] instead: the supervisor withdraws every child's
//!   name, stops every child (kills its domain, or stops its actor if it
//!   has none) and starts nothing again. What happens then is the
//!   actor's policy: report it, or end so that its own supervisor sees it
//!   go down.
//!
//! A child that has a domain of its own gets a fresh one on every restart:
//! [`Supervisor::adopt`] destroys the old incarnation's domain (spawn
//! `#kill`, which needs BANK) only once the new one is up. A driver's new
//! incarnation resets its device first, so the device can no longer write
//! into the old domain's DMA pages when they are freed.
//!
//! Children are found by name, not by the capability their clients got at
//! boot: a client whose send fails with `Dead` looks the name up again
//! (with `wait`) and gets the restarted child. A client that holds a
//! [caretaker](crate::caretaker)'s forward capability instead keeps it:
//! the supervisor's start function points the caretaker at the new child
//! with `#retarget`.

use core::future::Future;

use abi::{CapSlot, Delivery, Error, NO_CAP, REPLY_NEW};
use protocols::domain::{SpawnReply, SpawnRequest};

use crate::{drop_cap, mint, send};

/// A running child, as its start function returns it.
#[derive(Clone, Copy, Debug)]
pub struct Child {
    /// The child's actor, unbadged, with KILL: monitored, and stopped if
    /// the supervisor gives up.
    pub actor: CapSlot,
    /// The child's domain with BANK, destroyed when the child is replaced
    /// or the supervisor gives up; `NO_CAP` if the child runs in a domain
    /// it shares with others.
    pub domain: CapSlot,
    /// What clients get from the name server under the child's label: an
    /// actor capability with GRANT (badged, so clients' copies cannot be
    /// re-badged). `NO_CAP` publishes nothing.
    pub publish: CapSlot,
}

/// What a delivery meant to the supervisor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// Not the supervisor's.
    None,
    /// Child `.0` went down (`abi::down` reason `.1`): restart it.
    Restart(usize, u64),
    /// Child `.0` went down and the restart limit is reached: every child
    /// has been stopped and nothing is restarted any more.
    GaveUp(usize, u64),
}

#[derive(Clone, Copy)]
struct Kid {
    label: &'static str,
    child: Option<Child>,
    /// Badge of the `#monitor` continuation of the current incarnation.
    watch: u64,
    restarts: u64,
}

/// Restart times remembered (the limit can be at most this).
const HISTORY: usize = 16;

/// A restart limit: at most `intensity` restarts in any `period` timer
/// ticks. Shared by [`Supervisor`] and [`Team`](crate::team::Team).
#[derive(Clone, Copy, Debug)]
pub struct Limit {
    intensity: usize,
    period: u64,
    history: [u64; HISTORY],
}

impl Limit {
    /// At most `intensity` (below 16) restarts in any `period` ticks.
    pub const fn new(intensity: usize, period: u64) -> Self {
        assert!(intensity < HISTORY);
        Limit { intensity, period, history: [0; HISTORY] }
    }

    /// Count a restart now. False if that would be more than `intensity`
    /// within `period`.
    pub fn note(&mut self) -> bool {
        let now = crate::time();
        let recent = self.history.iter().filter(|&&t| t != 0 && now.saturating_sub(t) < self.period).count();
        if recent >= self.intensity {
            return false;
        }
        // Overwrite the oldest entry.
        let oldest = (0..HISTORY).min_by_key(|&k| self.history[k]).unwrap();
        self.history[oldest] = now.max(1);
        true
    }
}

/// Supervises `N` children, one for one.
pub struct Supervisor<const N: usize> {
    spawn: CapSlot,
    names: CapSlot,
    limit: Limit,
    kids: [Kid; N],
    gave_up: bool,
}

impl<const N: usize> Supervisor<N> {
    /// Children by label (their names in the name server).
    pub const fn new(labels: [&'static str; N]) -> Self {
        let mut kids = [Kid { label: "", child: None, watch: 0, restarts: 0 }; N];
        let mut i = 0;
        while i < N {
            kids[i].label = labels[i];
            i += 1;
        }
        Supervisor { spawn: NO_CAP, names: NO_CAP, limit: Limit::new(3, 0), kids, gave_up: false }
    }

    /// `spawn`: a spawn capability (to monitor, stop and kill). `names`: a
    /// name server's register capability, or `NO_CAP`. At most
    /// `intensity` restarts in any `period` ticks; one more gives up.
    pub fn configure(&mut self, spawn: CapSlot, names: CapSlot, intensity: usize, period: u64) {
        (self.spawn, self.names, self.limit) = (spawn, names, Limit::new(intensity, period));
    }

    /// The index of the child labelled `label`.
    pub fn index(&self, label: &str) -> Option<usize> {
        self.kids.iter().position(|k| k.label == label)
    }

    pub fn label(&self, i: usize) -> &'static str {
        self.kids[i].label
    }

    /// The running child's actor capability (unbadged, with KILL), or
    /// `NO_CAP` while it is down.
    pub fn actor(&self, i: usize) -> CapSlot {
        self.kids[i].child.map_or(NO_CAP, |c| c.actor)
    }

    /// Whether child `i` is up and monitored (its replacement has been
    /// adopted, not merely started after a `#down`).
    pub fn up(&self, i: usize) -> bool {
        self.kids[i].child.is_some() && self.kids[i].watch != 0
    }

    /// Times child `i` has been restarted.
    pub fn restarts(&self, i: usize) -> u64 {
        self.kids[i].restarts
    }

    /// True once the restart limit was reached.
    pub fn gave_up(&self) -> bool {
        self.gave_up
    }

    /// Take child `i`'s new incarnation `c` under supervision: monitor it,
    /// publish it under its label, and end the previous incarnation's
    /// domain, if it had one.
    pub fn adopt(&mut self, i: usize, c: Child) -> Result<(), Error> {
        if self.gave_up {
            stop(self.spawn, c);
            return Err(Error::Dead);
        }
        let old = self.kids[i].child.replace(c);
        let watched = mint(c.actor, 0, abi::rights::SEND)?;
        self.kids[i].watch = send(self.spawn, REPLY_NEW, &SpawnRequest::Monitor { actor: watched }.encode().message)?;
        if c.publish != NO_CAP {
            if self.names != NO_CAP {
                crate::nameserver::register(self.names, self.kids[i].label, c.publish, NO_CAP)?;
            }
            // Registering copied it (it has GRANT); ours is not needed.
            let _ = drop_cap(c.publish);
            self.kids[i].child.as_mut().unwrap().publish = NO_CAP;
        }
        if let Some(o) = old {
            retire(self.spawn, o);
        }
        Ok(())
    }

    /// Look at a delivery: a child's `#down` asks for a restart, or ends
    /// supervision once the limit is reached.
    pub fn handle(&mut self, d: &Delivery) -> Event {
        let Ok(SpawnReply::Down { reason }) = SpawnReply::decode(d, &[]) else {
            return Event::None;
        };
        let Some(i) = self.kids.iter().position(|k| k.child.is_some() && k.watch != 0 && k.watch == d.badge) else {
            return Event::None;
        };
        self.kids[i].watch = 0;
        if self.gave_up {
            return Event::None;
        }
        if self.note_restart() {
            self.kids[i].restarts += 1;
            Event::Restart(i, reason)
        } else {
            self.give_up();
            Event::GaveUp(i, reason)
        }
    }

    /// Count a restart now. False if that would be more than `intensity`
    /// within `period`.
    pub fn note_restart(&mut self) -> bool {
        self.limit.note()
    }

    /// Stop supervising: withdraw every name and stop every child.
    pub fn give_up(&mut self) {
        self.gave_up = true;
        for k in self.kids.iter_mut() {
            if self.names != NO_CAP {
                let _ = crate::nameserver::unregister(self.names, k.label);
            }
            k.watch = 0;
            if let Some(c) = k.child.take() {
                stop(self.spawn, c);
            }
        }
    }
}

/// End an old incarnation: destroy its domain (its actors die with it),
/// and let go of our capabilities.
fn retire(spawn: CapSlot, c: Child) {
    if c.domain != NO_CAP {
        let _ = send(spawn, NO_CAP, &SpawnRequest::Kill { domain: c.domain }.encode().message);
        let _ = drop_cap(c.domain);
    }
    let _ = drop_cap(c.actor);
}

/// End a running child: with its domain if it has one, else its actor.
fn stop(spawn: CapSlot, c: Child) {
    if c.domain == NO_CAP {
        let _ = send(spawn, NO_CAP, &SpawnRequest::Stop { actor: c.actor }.encode().message);
    }
    if c.publish != NO_CAP {
        let _ = drop_cap(c.publish);
    }
    retire(spawn, c);
}

/// Start (or restart) child `i` with `start` and adopt it (an
/// [`exec`](crate::exec) task). `sup` returns the actor's supervisor; it is
/// called afresh after every `.await`. A failed start counts as a restart
/// and is retried while the limit allows; past it, the supervisor gives up
/// and the error comes back.
pub async fn start<const N: usize, F, S>(sup: fn() -> &'static mut Supervisor<N>, i: usize, mut start: S) -> Result<(), Error>
where
    S: FnMut(usize) -> F,
    F: Future<Output = Result<Child, Error>>,
{
    loop {
        if sup().gave_up {
            return Err(Error::Dead);
        }
        match start(i).await {
            Ok(c) => return sup().adopt(i, c),
            Err(e) => {
                crate::println!("supervisor: starting {} failed: {:?}", sup().label(i), e);
                if !sup().note_restart() {
                    sup().give_up();
                    return Err(e);
                }
                sup().kids[i].restarts += 1;
            }
        }
    }
}
