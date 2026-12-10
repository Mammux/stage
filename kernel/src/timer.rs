//! Timer service. Each hart keeps its own queue of deadlines and programs
//! its next one with `sbi_set_timer`. Two kinds of requests:
//!
//! * `#alarm(ticks, bit)`: sets a notification bit on the requester when it
//!   expires. Costs nothing to deliver.
//! * `#after(ticks, tag, d0, d1)`: sends `{tag, d0, d1}` to the requester
//!   later. The envelope (and its mailbox node) is reserved when the request
//!   is made, so the timeout can neither allocate nor fail with `Full`.
//! * `#now`: replies `#now(time)`.
//!
//! The kernel's own tick (every 10 ms) is one more entry. A user handler's
//! slice is not an entry: while one runs, the hart's timer is programmed
//! for whichever comes first, the queue's next deadline or the end of the
//! slice (`Hart::slice_end`), so an overrun is caught when it happens.
//!
//! The queue is a binary heap rather than a hashed timer wheel: simpler,
//! O(log n), and plenty for the number of timers a small system has.
//!
//! In the capability world (milestone 5) the requester is named by the
//! reply capability; for kernel actors it is the envelope's continuation.

use alloc::collections::BinaryHeap;
use core::cmp::Ordering as CmpOrdering;
use core::sync::atomic::{AtomicU64, Ordering::*};

use abi::{tag, Message};
use lockfree::mailbox::Node;

use crate::actor::{self, ActorRef, Ctx, Envelope};
use crate::sched::Hart;
use crate::{arch, sbi};

static TIMEBASE_HZ: AtomicU64 = AtomicU64::new(10_000_000);

pub fn set_timebase(hz: u64) {
    TIMEBASE_HZ.store(hz, Relaxed);
}

pub fn timebase() -> u64 {
    TIMEBASE_HZ.load(Relaxed)
}

/// Kernel tick period in timebase ticks (10 ms).
pub fn tick_period() -> u64 {
    timebase() / 100
}

pub fn ms_to_ticks(ms: u64) -> u64 {
    ms * timebase() / 1000
}

pub fn ticks_to_us(t: u64) -> u64 {
    t * 1_000_000 / timebase()
}

struct NodePtr(*mut Node<Envelope>);
// SAFETY: the node is owned by exactly one timer entry until it is delivered.
unsafe impl Send for NodePtr {}

enum Entry {
    Tick,
    // Each holds a counted reference (direction 12): an actor waiting for
    // its alarm or timeout is still reachable.
    Alarm { actor: ActorRef, bit: u64 },
    After { target: ActorRef, node: NodePtr },
}

struct Timer {
    deadline: u64,
    seq: u64,
    entry: Entry,
}

// Min-heap on (deadline, seq): reversed comparisons.
impl PartialEq for Timer {
    fn eq(&self, o: &Self) -> bool {
        (self.deadline, self.seq) == (o.deadline, o.seq)
    }
}
impl Eq for Timer {}
impl PartialOrd for Timer {
    fn partial_cmp(&self, o: &Self) -> Option<CmpOrdering> {
        Some(self.cmp(o))
    }
}
impl Ord for Timer {
    fn cmp(&self, o: &Self) -> CmpOrdering {
        (o.deadline, o.seq).cmp(&(self.deadline, self.seq))
    }
}

pub struct TimerQueue {
    heap: BinaryHeap<Timer>,
    seq: u64,
}

impl TimerQueue {
    pub fn new() -> Self {
        TimerQueue { heap: BinaryHeap::with_capacity(64), seq: 0 }
    }

    fn insert(&mut self, deadline: u64, entry: Entry) {
        self.seq += 1;
        self.heap.push(Timer { deadline, seq: self.seq, entry });
    }

    fn next_deadline(&self) -> Option<u64> {
        self.heap.peek().map(|t| t.deadline)
    }
}

/// Start this hart's kernel tick. Called on each hart from `sched::enter`.
pub fn init_hart(hart: &Hart) {
    let mut q = hart.timers.lock();
    q.insert(arch::time() + tick_period(), Entry::Tick);
    program(hart, &q);
}

/// Program the hart's timer for its next event: the queue's first deadline
/// or the end of the running handler's slice.
fn program(hart: &Hart, q: &TimerQueue) {
    let at = q.next_deadline().unwrap_or(u64::MAX).min(hart.slice_end.load(Relaxed));
    hart.armed.store(at, Relaxed);
    sbi::set_timer(at);
}

/// A user handler starts on this hart and must end by `end`. Costs an SBI
/// call only when the timer is not already due earlier (usually the kernel
/// tick is, and the slice is armed when it fires).
pub fn start_slice(hart: &Hart, end: u64) {
    hart.slice_end.store(end, Relaxed);
    if end < hart.armed.load(Relaxed) {
        program(hart, &hart.timers.lock());
    }
}

/// The handler is over. The timer may still fire at the old slice end; that
/// interrupt finds nothing due and reprograms.
pub fn end_slice(hart: &Hart) {
    hart.slice_end.store(u64::MAX, Relaxed);
}

/// Supervisor timer interrupt: fire everything that is due, then program
/// the next deadline. Allocates nothing: the tick re-inserts into the slot
/// its own pop freed, and `#after` envelopes were reserved up front.
pub fn on_interrupt(hart: &Hart) {
    let now = arch::time();
    let mut q = hart.timers.lock();
    while q.next_deadline().is_some_and(|d| d <= now) {
        let t = q.heap.pop().unwrap();
        match t.entry {
            Entry::Tick => {
                hart.ticks.fetch_add(1, Relaxed);
                // Keep the tick phase; skip missed periods rather than bunching.
                let mut next = t.deadline + tick_period();
                if next <= now {
                    next = now + tick_period();
                }
                q.insert(next, Entry::Tick);
            }
            Entry::Alarm { actor, bit } => {
                let _ = actor::notify(hart, actor.id(), bit);
            }
            Entry::After { target, node } => actor::deliver_reserved(hart, target.id(), node.0),
        }
    }
    // Also clears the pending timer interrupt.
    program(hart, &q);
}

fn schedule(hart: &Hart, deadline: u64, entry: Entry) {
    let mut q = hart.timers.lock();
    q.insert(deadline, entry);
    if deadline < hart.armed.load(Relaxed) {
        program(hart, &q);
    }
}

/// Behaviour of the kernel timer actor.
pub fn behaviour() -> impl FnMut(&mut Ctx, Envelope) + Send {
    |cx: &mut Ctx, env: Envelope| {
        let now = arch::time();
        let mut env = env;
        let Some(requester) = env.reply.take() else { return };
        match env.msg.tag {
            t if t == tag!("alarm") => {
                let (ticks, bit) = (env.msg.data[0], env.msg.data[1] % 64);
                schedule(cx.hart, now + ticks, Entry::Alarm { actor: requester.into_target(), bit: 1 << bit });
            }
            t if t == tag!("after") => {
                let d = env.msg.data;
                let msg = Message::with(d[1], [d[2], d[3]]);
                // The reply capability's reserved node carries the message.
                let (target, node) = requester.into_reserved(msg);
                schedule(cx.hart, now + d[0], Entry::After { target, node: NodePtr(node) });
            }
            t if t == tag!("now") => {
                requester.send(Message::with(tag!("now"), [now]), [None, None]);
            }
            _ => {}
        }
    }
}
