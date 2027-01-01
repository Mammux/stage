//! Per-hart scheduling: each hart runs its own loop over its own run queue
//! of actors with pending messages. As in Tokio, the queue is a bounded FIFO
//! ring (owner pops the oldest, thieves take half), a one-entry LIFO slot
//! for the most recently woken actor, and an overflow queue for when the
//! ring is full. Request/response pairs stay hot in cache, and nothing
//! queued earlier can be starved by a stream of newer work. Idle harts steal whole actors
//! from busy ones and sleep in `wfi`; senders wake them with an IPI.
//! There is no global lock and no global run queue.

use alloc::boxed::Box;
use alloc::collections::VecDeque;
use core::sync::atomic::{fence, AtomicBool, AtomicU32, AtomicU64, Ordering::*};

use lockfree::pool::Pool;
use lockfree::runq::LocalQueue;
use spin::{Mutex, Once};

use crate::actor::{self, ActorId, Ctx, Envelope, Status};
use crate::arch;
use crate::timer::{self, TimerQueue};
use crate::trap;

/// Messages delivered to one actor before the hart moves on.
pub const BATCH: usize = 16;
pub const MAX_HARTS: usize = 8;
/// Slots in each hart's FIFO ring; beyond this, actors go to the overflow queue.
pub const RING_SIZE: usize = 256;
/// After this many consecutive picks from the LIFO slot, the hart takes
/// the oldest actor from its FIFO queue instead.
pub const LIFO_LIMIT: u32 = 3;
/// After this many consecutive picks from the latency queue, one normal
/// pick gets a turn so priority work cannot starve the system.
pub const HIGH_LIMIT: u32 = 4;
const EMPTY: u64 = u64::MAX;

pub struct Hart {
    pub id: usize,
    /// Bounded FIFO ring: owner pops at the head, thieves steal half.
    pub runq: LocalQueue,
    /// Used when the ring is full; thieves may take from it too.
    pub overflow: Mutex<VecDeque<u64>>,
    /// Latency-class actors, picked before normal work on this hart.
    high: Mutex<VecDeque<u64>>,
    high_streak: AtomicU32,
    /// Most recently woken actor (packed id, or EMPTY). Owner only; not stealable.
    lifo: AtomicU64,
    lifo_streak: AtomicU32,
    /// Actors whose domain has this hart as its home, in order. Never
    /// stolen; other harts push here and wake this one.
    pub pinned: Mutex<VecDeque<u64>>,
    /// Alternates between the pinned queue and the run queue first, so
    /// neither starves the other.
    turn: AtomicBool,
    pub idle: AtomicBool,
    /// Per-hart event counter for trace sequence numbers.
    seq: AtomicU64,
    rng: AtomicU64,
    pub delivered: AtomicU64,
    /// Ticks spent in user handlers (the system monitor's CPU graph).
    pub busy: AtomicU64,
    pub steals: AtomicU64,
    /// This hart's timer queue. Touched by actor handlers on this hart and
    /// by its timer interrupt, which never interrupts a handler.
    pub timers: Mutex<TimerQueue>,
    /// Kernel ticks seen by this hart.
    pub ticks: AtomicU64,
    /// Set while the trap handler runs (the allocator counts allocations
    /// made inside it; there should be none).
    pub in_trap: AtomicBool,
    pub trap_allocs: AtomicU64,
    /// Last ASID generation this hart flushed its TLB for.
    pub asid_gen: AtomicU64,
    /// Bumped at the top of every scheduler loop: a quiescent state, in
    /// which this hart holds no reference to any actor (design review 2,
    /// change H: dead actors are freed once every hart has passed one).
    pub qs: AtomicU64,
    /// Set while this hart sleeps in `wfi` with nothing in hand, which
    /// counts as quiescent too.
    pub sleeping: AtomicBool,
    /// The last address-space epoch this hart has seen (see `reclaim`).
    pub space_epoch: AtomicU64,
    /// When the user handler running here must end (timer ticks;
    /// `u64::MAX` when none runs). The timer is programmed for it, so an
    /// overrun is caught on time rather than at the next kernel tick.
    pub slice_end: AtomicU64,
    /// The deadline last handed to `sbi_set_timer`.
    pub armed: AtomicU64,
}

impl Hart {
    fn new(id: usize) -> Self {
        Hart {
            id,
            runq: LocalQueue::new(RING_SIZE),
            overflow: Mutex::new(VecDeque::new()),
            high: Mutex::new(VecDeque::with_capacity(256)),
            high_streak: AtomicU32::new(0),
            lifo: AtomicU64::new(EMPTY),
            lifo_streak: AtomicU32::new(0),
            idle: AtomicBool::new(false),
            seq: AtomicU64::new(0),
            rng: AtomicU64::new(0x9E37_79B9_7F4A_7C15 ^ (id as u64 + 1)),
            delivered: AtomicU64::new(0),
            busy: AtomicU64::new(0),
            steals: AtomicU64::new(0),
            // Room for every actor that could be pinned here, so that a
            // wake-up from an interrupt never allocates.
            pinned: Mutex::new(VecDeque::with_capacity(256)),
            turn: AtomicBool::new(false),
            timers: Mutex::new(TimerQueue::new()),
            ticks: AtomicU64::new(0),
            in_trap: AtomicBool::new(false),
            trap_allocs: AtomicU64::new(0),
            asid_gen: AtomicU64::new(0),
            qs: AtomicU64::new(0),
            sleeping: AtomicBool::new(false),
            space_epoch: AtomicU64::new(0),
            slice_end: AtomicU64::new(u64::MAX),
            armed: AtomicU64::new(u64::MAX),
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
/// Envelope pools, one per hart (index = hart id): a local free list plus a
/// remote free list for envelopes delivered on other harts.
static POOLS: Once<Box<[Pool<Envelope>]>> = Once::new();

/// Create per-hart structures for `n` harts. Boot hart only, before others start.
pub fn init(n: usize) {
    let n = n.min(MAX_HARTS);
    HARTS.call_once(|| (0..n).map(Hart::new).collect());
    POOLS.call_once(|| (0..n as u32).map(Pool::new).collect());
}

pub fn pools() -> &'static [Pool<Envelope>] {
    POOLS.get().expect("pools not initialised")
}

pub fn harts() -> &'static [Hart] {
    HARTS.get().expect("harts not initialised")
}

/// Install `tp` for this hart. Must run on the hart itself.
pub fn enter(hartid: usize) -> &'static Hart {
    let h = &harts()[hartid];
    arch::set_tp(h as *const Hart as usize);
    trap::init_hart();
    timer::init_hart(h);
    h
}

/// The current hart, via `tp`.
pub fn current() -> &'static Hart {
    unsafe { &*(arch::tp() as *const Hart) }
}

/// The current hart, if this hart has called `enter`.
pub fn try_current() -> Option<&'static Hart> {
    let hs = HARTS.get()?;
    let tp = arch::tp();
    hs.iter().find(|h| *h as *const Hart as usize == tp)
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
///
/// An actor with a home hart goes to that hart's pinned queue instead,
/// and an idle home hart gets an IPI.
pub fn enqueue(hart: &Hart, id: ActorId, place: Place, home: Option<usize>, class: u8) {
    let high = class == abi::sched::LATENCY as u8;
    if let Some(h) = home.and_then(|h| harts().get(h)) {
        if high {
            h.high.lock().push_back(id.pack());
        } else {
            h.pinned.lock().push_back(id.pack());
        }
        if h.id != hart.id {
            // Pairs with the fence in `idle`: either we see its flag, or it
            // sees our push.
            fence(SeqCst);
            if h.idle.load(Relaxed) && h.idle.swap(false, AcqRel) {
                crate::sbi::send_ipi(1 << h.id);
            }
        }
        return;
    }
    if high {
        hart.high.lock().push_back(id.pack());
        wake_one(hart);
        return;
    }
    let displaced = match place {
        Place::Next => hart.lifo.swap(id.pack(), Relaxed),
        Place::Back => id.pack(),
    };
    if displaced != EMPTY {
        push_back(hart, displaced);
    }
    if !hart.runq.is_empty() || !hart.high.lock().is_empty() {
        wake_one(hart);
    }
}

/// Back of this hart's FIFO ring, or its overflow queue if the ring is full.
fn push_back(hart: &Hart, v: u64) {
    if let Err(v) = hart.runq.push(v) {
        hart.overflow.lock().push_back(v);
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

/// Steal half of a random victim's ring (or one entry of its overflow queue).
/// Only called when this hart's own ring is empty, so the stolen half fits.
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
        let got = victim.runq.steal_half_into(&hart.runq).or_else(|| victim.overflow.lock().pop_front());
        if let Some(v) = got {
            hart.steals.fetch_add(1, Relaxed);
            return Some(ActorId::unpack(v));
        }
    }
    None
}

fn take_lifo(hart: &Hart) -> Option<ActorId> {
    let v = hart.lifo.swap(EMPTY, Relaxed);
    if v == EMPTY {
        hart.lifo_streak.store(0, Relaxed);
        return None;
    }
    let streak = hart.lifo_streak.load(Relaxed);
    if streak < LIFO_LIMIT {
        hart.lifo_streak.store(streak + 1, Relaxed);
        return Some(ActorId::unpack(v));
    }
    // Used three times in a row: give older work a turn.
    push_back(hart, v);
    hart.lifo_streak.store(0, Relaxed);
    None
}

fn next(hart: &Hart) -> Option<ActorId> {
    let streak = hart.high_streak.load(Relaxed);
    if streak < HIGH_LIMIT {
        if let Some(v) = hart.high.lock().pop_front() {
            hart.high_streak.store(streak + 1, Relaxed);
            return Some(ActorId::unpack(v));
        }
    } else {
        hart.high_streak.store(0, Relaxed);
    }
    if let Some(id) = take_lifo(hart) {
        return Some(id);
    }
    let pinned = || hart.pinned.lock().pop_front().map(ActorId::unpack);
    let local = || hart.runq.pop().map(ActorId::unpack).or_else(|| hart.overflow.lock().pop_front().map(ActorId::unpack));
    // The turn flips only on picks from the queues: flipped on LIFO picks
    // too, a pair that fills the LIFO slot (a program and the console it
    // flushes, `LIFO_LIMIT` picks then one from the queues) always came
    // back to the same turn, and the pinned queue (the compositor) waited
    // for as long as the pair ran.
    let turn = !hart.turn.load(Relaxed);
    hart.turn.store(turn, Relaxed);
    if turn { pinned().or_else(local) } else { local().or_else(pinned) }.or_else(|| steal(hart))
}

/// The scheduler loop. From here on, everything is message delivery.
pub fn run(hart: &'static Hart) -> ! {
    loop {
        // A quiescent state: free what every hart is done with.
        crate::reclaim::quiescent(hart);
        // Pending interrupts are taken here, between actors.
        arch::interrupt_window();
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
    let class = a.domain.as_ref().map_or(abi::sched::NORMAL as u8, |d| d.class());
    let batch = match class as u64 {
        x if x == abi::sched::BATCH => 4,
        x if x == abi::sched::IDLE => 1,
        _ => BATCH,
    };
    for _ in 0..batch {
        // A domain out of CPU budget runs nothing until its banker grants more.
        if let Some(d) = &a.domain {
            if d.park(a) {
                return;
            }
        }
        // SAFETY: we hold the actor in Running, so we are its only consumer.
        let Some(env) = (unsafe { a.next_envelope(hart, pools()) }) else { break };
        let traced = a.domain.as_ref().map_or(true, |d| d.traced.load(Relaxed));
        crate::trace::begin(hart, env.trace_seq, id, traced);
        unsafe { (a.behaviour())(&mut cx, env) };
        crate::trace::end(hart);
        hart.delivered.fetch_add(1, Relaxed);
        if a.status() == Status::Dead {
            actor::reap(hart, a);
            return;
        }
    }
    // A CAS, not a store: another hart may have killed the actor meanwhile.
    if a.status.compare_exchange(Status::Running as u8, Status::Idle as u8, SeqCst, SeqCst).is_err() {
        actor::reap(hart, a);
        return;
    }
    fence(SeqCst); // pairs with the fence in actor::wake
    // A sender (or notifier) that saw Running did not queue the actor; catch
    // its message. `has_work` uses the mailbox's length counter rather than
    // its links because once Idle another hart may already be the consumer.
    if a.has_work()
        && a.status.compare_exchange(Status::Idle as u8, Status::Queued as u8, SeqCst, SeqCst).is_ok()
    {
        enqueue(hart, id, Place::Back, a.domain.as_ref().and_then(|d| d.home()), class);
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
    // Wakes on any interrupt enabled in `sie` (IPI, timer, external) even
    // with interrupts globally off; the loop's window then takes it.
    // Asleep, a hart counts as quiescent, so it must not sit on a user
    // page table that could be freed meanwhile.
    crate::mem::paging::activate_kernel();
    hart.sleeping.store(true, SeqCst);
    arch::wfi();
    hart.sleeping.store(false, SeqCst);
    arch::sip_clear(arch::SIP_SSIP);
    hart.idle.store(false, Relaxed);
}
