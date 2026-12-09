//! Per-hart scheduling: each hart runs its own loop over its own run queue
//! of actors with pending messages. The queue is a Chase–Lev deque used in
//! FIFO order (the owner takes from the top, like a thief), plus a
//! one-entry LIFO slot for the most recently woken actor, as Tokio does:
//! request/response pairs stay hot in cache, and nothing queued earlier can
//! be starved by a stream of newer work. Idle harts steal whole actors
//! from busy ones and sleep in `wfi`; senders wake them with an IPI.
//! There is no global lock and no global run queue.

use alloc::boxed::Box;
use core::sync::atomic::{fence, AtomicBool, AtomicU32, AtomicU64, Ordering::*};

use lockfree::deque::{Deque, Steal};
use spin::Once;

use crate::actor::{self, ActorId, Ctx, Status, MAX_ACTORS};
use crate::arch;

/// Messages delivered to one actor before the hart moves on.
pub const BATCH: usize = 16;
pub const MAX_HARTS: usize = 8;
/// After this many consecutive picks from the LIFO slot, the hart takes
/// the oldest actor from its FIFO queue instead.
pub const LIFO_LIMIT: u32 = 3;
const EMPTY: u64 = u64::MAX;

pub struct Hart {
    pub id: usize,
    /// Owner pushes/pops at the bottom, thieves steal at the top.
    pub runq: Deque,
    /// Most recently woken actor (packed id, or EMPTY). Owner only; not stealable.
    lifo: AtomicU64,
    lifo_streak: AtomicU32,
    pub idle: AtomicBool,
    /// Per-hart event counter for trace sequence numbers.
    seq: AtomicU64,
    rng: AtomicU64,
    pub delivered: AtomicU64,
    pub steals: AtomicU64,
}

impl Hart {
    fn new(id: usize) -> Self {
        Hart {
            id,
            runq: Deque::new(MAX_ACTORS),
            lifo: AtomicU64::new(EMPTY),
            lifo_streak: AtomicU32::new(0),
            idle: AtomicBool::new(false),
            seq: AtomicU64::new(0),
            rng: AtomicU64::new(0x9E37_79B9_7F4A_7C15 ^ (id as u64 + 1)),
            delivered: AtomicU64::new(0),
            steals: AtomicU64::new(0),
        }
    }

    /// Owner only (relaxed is enough: no other hart writes these).
    pub fn next_seq(&self) -> u64 {
        let n = self.seq.load(Relaxed) + 1;
        self.seq.store(n, Relaxed);
        ((self.id as u64) << 56) | n
    }

    fn rand(&self) -> u64 {
        let mut x = self.rng.load(Relaxed);
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.rng.store(x, Relaxed);
        x
    }
}

static HARTS: Once<Box<[Hart]>> = Once::new();

/// Create per-hart structures for `n` harts. Boot hart only, before others start.
pub fn init(n: usize) {
    HARTS.call_once(|| (0..n.min(MAX_HARTS)).map(Hart::new).collect());
}

pub fn harts() -> &'static [Hart] {
    HARTS.get().expect("harts not initialised")
}

/// Install `tp` for this hart. Must run on the hart itself.
pub fn enter(hartid: usize) -> &'static Hart {
    let h = &harts()[hartid];
    arch::set_tp(h as *const Hart as usize);
    arch::sie_set(arch::SIE_SSIE);
    h
}

/// The current hart, via `tp`.
#[allow(dead_code)]
pub fn current() -> &'static Hart {
    unsafe { &*(arch::tp() as *const Hart) }
}

/// Hart id if this hart has called `enter` (used by the logger during boot).
pub fn try_hart_id() -> Option<usize> {
    let hs = HARTS.get()?;
    let tp = arch::tp();
    hs.iter().find(|h| *h as *const Hart as usize == tp).map(|h| h.id)
}

/// Where `enqueue` puts an actor.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Place {
    /// A newly woken actor: the LIFO slot, for locality with its sender.
    Next,
    /// An actor that used up its batch: the back of the FIFO queue.
    Back,
}

/// Put a newly queued actor on this hart's run queue. Wake an idle hart
/// only when the FIFO part holds work, i.e. more than the one actor this
/// hart will run next; otherwise a ping-pong pair would bounce between
/// harts on every message.
pub fn enqueue(hart: &Hart, id: ActorId, place: Place) {
    let displaced = match place {
        Place::Next => hart.lifo.swap(id.pack(), Relaxed),
        Place::Back => id.pack(),
    };
    if displaced != EMPTY {
        hart.runq.push(displaced).expect("run queue overflow: more queued actors than MAX_ACTORS");
    }
    if !hart.runq.is_empty() {
        wake_one(hart);
    }
}

/// If some other hart is idle, clear its flag and send it an IPI so it comes
/// and looks for work. The IPI never reaches an actor.
fn wake_one(me: &Hart) {
    // Pairs with the fence in `idle`: either we see its flag, or it sees our push.
    fence(SeqCst);
    for h in harts() {
        if h.id != me.id && h.idle.load(Relaxed) && h.idle.swap(false, AcqRel) {
            crate::sbi::send_ipi(1 << h.id);
            return;
        }
    }
}

fn steal(hart: &Hart) -> Option<ActorId> {
    let hs = harts();
    let n = hs.len();
    if n < 2 {
        return None;
    }
    let start = hart.rand() as usize % n;
    for k in 0..n {
        let victim = &hs[(start + k) % n];
        if victim.id == hart.id {
            continue;
        }
        loop {
            match victim.runq.steal() {
                Steal::Success(v) => {
                    hart.steals.fetch_add(1, Relaxed);
                    return Some(ActorId::unpack(v));
                }
                Steal::Retry => continue,
                Steal::Empty => break,
            }
        }
    }
    None
}

/// Oldest actor in this hart's own FIFO queue.
fn pop_fifo(hart: &Hart) -> Option<ActorId> {
    loop {
        match hart.runq.steal() {
            Steal::Success(v) => return Some(ActorId::unpack(v)),
            Steal::Retry => continue,
            Steal::Empty => return None,
        }
    }
}

fn next(hart: &Hart) -> Option<ActorId> {
    let streak = hart.lifo_streak.load(Relaxed);
    if streak < LIFO_LIMIT {
        let v = hart.lifo.swap(EMPTY, Relaxed);
        if v != EMPTY {
            hart.lifo_streak.store(streak + 1, Relaxed);
            return Some(ActorId::unpack(v));
        }
    } else {
        // Give older work a turn; the LIFO occupant joins the back of the queue.
        let v = hart.lifo.swap(EMPTY, Relaxed);
        if v != EMPTY {
            hart.runq.push(v).expect("run queue overflow");
        }
    }
    hart.lifo_streak.store(0, Relaxed);
    pop_fifo(hart).or_else(|| steal(hart))
}

/// The scheduler loop. From here on, everything is message delivery.
pub fn run(hart: &'static Hart) -> ! {
    loop {
        match next(hart) {
            Some(id) => run_actor(hart, id),
            None => idle(hart),
        }
    }
}

fn run_actor(hart: &Hart, id: ActorId) {
    let Ok(a) = actor::get(id) else { return };
    if a.status.compare_exchange(Status::Queued as u8, Status::Running as u8, SeqCst, SeqCst).is_err() {
        return; // killed while queued
    }
    let mut cx = Ctx { hart, me: id };
    for _ in 0..BATCH {
        // SAFETY: we hold the actor in Running, so we are its only consumer.
        let Some(env) = (unsafe { a.next_envelope(hart) }) else { break };
        unsafe { (a.behaviour())(&mut cx, env) };
        hart.delivered.fetch_add(1, Relaxed);
        if a.status() == Status::Dead {
            return;
        }
    }
    a.status.store(Status::Idle as u8, SeqCst);
    // A sender (or notifier) that saw Running did not queue the actor; catch
    // its message. `has_work` uses the mailbox's length counter rather than
    // its links because once Idle another hart may already be the consumer.
    if a.has_work()
        && a.status.compare_exchange(Status::Idle as u8, Status::Queued as u8, SeqCst, SeqCst).is_ok()
    {
        enqueue(hart, id, Place::Back);
    }
}

fn idle(hart: &Hart) {
    hart.idle.store(true, SeqCst);
    fence(SeqCst);
    if let Some(id) = next(hart) {
        hart.idle.store(false, Relaxed);
        run_actor(hart, id);
        return;
    }
    arch::wfi();
    arch::sip_clear(arch::SIP_SSIP);
    hart.idle.store(false, Relaxed);
}
