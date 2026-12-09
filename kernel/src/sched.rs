//! Per-hart scheduling: each hart runs its own loop over its own Chase–Lev
//! run queue of actors with pending messages. Idle harts steal whole actors
//! from busy ones and sleep in `wfi`; senders wake them with an IPI.
//! There is no global lock and no global run queue.

use alloc::boxed::Box;
use core::sync::atomic::{fence, AtomicBool, AtomicU64, Ordering::*};

use lockfree::deque::{Deque, Steal};
use spin::Once;

use crate::actor::{self, ActorId, Ctx, Status, MAX_ACTORS};
use crate::arch;

/// Messages delivered to one actor before the hart moves on.
pub const BATCH: usize = 16;
pub const MAX_HARTS: usize = 8;

pub struct Hart {
    pub id: usize,
    /// Owner pushes/pops at the bottom, thieves steal at the top.
    pub runq: Deque,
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

/// Put a newly queued actor on this hart's run queue (locality for
/// request/response pairs). Wake an idle hart only when this hart has more
/// queued work than the one actor it will run next: otherwise a ping-pong
/// pair would bounce between harts on every message.
pub fn enqueue(hart: &Hart, id: ActorId) {
    hart.runq.push(id.pack()).expect("run queue overflow: more queued actors than MAX_ACTORS");
    if hart.runq.len() > 1 {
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

fn next(hart: &Hart) -> Option<ActorId> {
    hart.runq.pop().map(ActorId::unpack).or_else(|| steal(hart))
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
        let Some(env) = (unsafe { a.mailbox.pop() }) else { break };
        unsafe { (a.behaviour())(&mut cx, env) };
        hart.delivered.fetch_add(1, Relaxed);
        if a.status() == Status::Dead {
            return;
        }
    }
    a.status.store(Status::Idle as u8, SeqCst);
    // A sender that saw Running did not queue the actor; catch its message.
    // `len` (not `is_empty`) because once Idle another hart may already be
    // the consumer.
    if a.mailbox.len() > 0
        && a.status.compare_exchange(Status::Idle as u8, Status::Queued as u8, SeqCst, SeqCst).is_ok()
    {
        enqueue(hart, id);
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
