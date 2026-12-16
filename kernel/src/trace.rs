//! The kernel event trace (milestone 8).
//!
//! The paper defines an event as [continuation, target, message, new actor]
//! and a history as a partial order of events with no global clock. Every
//! envelope already carries a `trace_seq`, `(hart << 56) | per-hart
//! counter`; recording a send writes one [`Event`] into the sending hart's
//! own ring. `cause` is the seq of the message whose handler made the send,
//! so "precedes" is the paper's relation: an event precedes the events its
//! handler caused. A reply also names the request it answers (the last send
//! its continuation travelled with), so a request and the answer that comes
//! back later, maybe after a device interrupt, stay connected.
//!
//! Interrupts reach actors as notification bits; their delivery is recorded
//! as an event from [`IRQ`], which starts a causal chain.
//!
//! Rings are fixed per hart and written only by their hart (sends happen in
//! handlers or syscalls, never inside an interrupt that could nest), so a
//! record is a few stores. Recording is off unless enabled (boot argument
//! `trace=on`, or the trace service's `#start`), and then only for actors
//! in domains whose `traced` flag is set (all, by default; spawn
//! `#trace(on)` with a domain cap changes it). When off it costs one branch
//! per send. The trace service's `#dump` prints the rings over the UART; so
//! does a kernel panic. `cargo xtask trace` turns the dump into a graph.

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::*};

use spin::Once;

use crate::actor::ActorId;
use crate::sched::{self, Hart};

/// Events kept per hart; older ones are overwritten.
pub const RING: usize = 4096;
/// The pseudo-sender of notification deliveries (interrupts and alarms).
pub const IRQ: u64 = u64::MAX;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Event {
    /// The envelope's `trace_seq`: unique, no global clock.
    pub seq: u64,
    /// Seq of the message whose handler performed this send (0: none).
    pub cause: u64,
    /// `(domain << 32) | actor index` of sender and target; domain 0 is the
    /// kernel. The sender of a notification delivery is [`IRQ`].
    pub sender: u64,
    pub target: u64,
    /// Where the continuation points (same encoding), or 0.
    pub reply: u64,
    pub tag: u64,
    /// For a reply: seq of the request it answers (0 otherwise).
    pub answers: u64,
    /// The first data word (a byte, a sector, notification bits).
    pub data0: u64,
}

struct Ring {
    head: AtomicUsize,
    events: UnsafeCell<Box<[Event]>>,
}

// SAFETY: only the owning hart writes its ring; dumps read it while
// recording is paused.
unsafe impl Sync for Ring {}

/// What the hart is running now: the seq of the message being handled and
/// the handler's actor, or 0.
struct Current {
    cause: AtomicU64,
    actor: AtomicU64,
    traced: AtomicBool,
}

static RINGS: Once<Box<[Ring]>> = Once::new();
static CURRENT: [Current; sched::MAX_HARTS] =
    [const { Current { cause: AtomicU64::new(0), actor: AtomicU64::new(0), traced: AtomicBool::new(true) } }; sched::MAX_HARTS];
pub static ENABLED: AtomicBool = AtomicBool::new(false);

/// Allocate the rings, one per hart. Tracing is enabled at boot if `on`.
pub fn init(harts: usize, on: bool) {
    RINGS.call_once(|| {
        (0..harts)
            .map(|_| Ring { head: AtomicUsize::new(0), events: UnsafeCell::new(alloc::vec![Event::default(); RING].into_boxed_slice()) })
            .collect::<Vec<_>>()
            .into_boxed_slice()
    });
    ENABLED.store(on, SeqCst);
}

/// `(domain << 32) | index` for an actor.
pub fn who(id: ActorId) -> u64 {
    let dom = crate::actor::get(id).ok().and_then(|a| a.domain.as_ref().map(|d| d.id as u64)).unwrap_or(0);
    (dom << 32) | id.index as u64
}

/// The scheduler is about to hand `seq` to the handler of `actor`.
pub fn begin(hart: &Hart, seq: u64, actor: ActorId, traced: bool) {
    let c = &CURRENT[hart.id];
    c.cause.store(seq, Relaxed);
    c.actor.store(actor.pack() + 1, Relaxed);
    c.traced.store(traced, Relaxed);
}

/// The handler is finished.
pub fn end(hart: &Hart) {
    let c = &CURRENT[hart.id];
    c.cause.store(0, Relaxed);
    c.actor.store(0, Relaxed);
    c.traced.store(true, Relaxed);
}

#[inline]
pub fn on(hart: &Hart) -> bool {
    ENABLED.load(Relaxed) && CURRENT[hart.id].traced.load(Relaxed)
}

/// The actor whose handler runs on `hart`, if any.
fn running(hart: &Hart) -> u64 {
    match CURRENT[hart.id].actor.load(Relaxed) {
        0 => 0,
        p => who(ActorId::unpack(p - 1)),
    }
}

/// Record a send from the running handler (or from kernel code outside
/// any actor).
pub fn send(hart: &Hart, seq: u64, target: ActorId, reply: Option<ActorId>, tag: u64, data0: u64, answers: u64) {
    if !on(hart) {
        return;
    }
    let e = Event {
        seq,
        cause: CURRENT[hart.id].cause.load(Relaxed),
        sender: running(hart),
        target: who(target),
        reply: reply.map_or(0, who),
        tag,
        answers,
        data0,
    };
    push(hart, e);
}

/// Record the delivery of notification bits as an event from [`IRQ`].
pub fn notify(hart: &Hart, seq: u64, target: ActorId, bits: u64) {
    if !ENABLED.load(Relaxed) {
        return;
    }
    let e = Event { seq, cause: 0, sender: IRQ, target: who(target), reply: 0, tag: abi::tag!("notify"), answers: 0, data0: bits };
    push(hart, e);
}

fn push(hart: &Hart, e: Event) {
    let Some(rings) = RINGS.get() else { return };
    let r = &rings[hart.id];
    let i = r.head.load(Relaxed);
    // SAFETY: only this hart writes its ring.
    unsafe { (*r.events.get())[i % RING] = e };
    r.head.store(i + 1, Release);
}

/// Print every ring over the UART, oldest event first, and empty them.
/// Recording is paused meanwhile. Returns the number of events printed.
pub fn dump() -> usize {
    let was = ENABLED.swap(false, SeqCst);
    let Some(rings) = RINGS.get() else { return 0 };
    let mut n = 0;
    crate::kprintln!("TRACE BEGIN {} hart(s)", rings.len());
    for (h, r) in rings.iter().enumerate() {
        let head = r.head.load(Acquire);
        let start = head.saturating_sub(RING);
        // SAFETY: recording is paused; at worst a hart that was mid-record
        // finishes one store.
        let events = unsafe { &*r.events.get() };
        for i in start..head {
            let e = events[i % RING];
            crate::kprintln!(
                "TRACE {:x} {:x} {:x} {:x} {:x} {:x} {:x} {:x}",
                e.seq, e.cause, e.sender, e.target, e.reply, e.tag, e.answers, e.data0
            );
            n += 1;
        }
        if head > RING {
            crate::kprintln!("TRACE LOST hart {} {}", h, head - RING);
        }
        r.head.store(0, Release);
    }
    names();
    crate::kprintln!("TRACE END {} event(s)", n);
    ENABLED.store(was, SeqCst);
    n
}

/// Names of the kernel actors, for the graph.
fn names() {
    let Some(s) = crate::SERVICES.get() else { return };
    let name = |id: ActorId, n: &str| crate::kprintln!("TRACE NAME {:x} {}", who(id), n);
    name(s.timer, "timer");
    name(s.spawn, "spawn");
    name(s.memory, "memory");
    if let Some(l) = s.uart_line {
        name(l, "uart-irq");
    }
    if let Some((_, l)) = s.blk {
        name(l, "blk-irq");
    }
    if let Some(t) = s.trace {
        name(t, "tracer");
    }
}

/// Messages between domains in the rings since `cursors` (one per hart),
/// which move to the rings' heads: the busiest [`abi::snapshot::MAX_FLOWS`].
fn flows(cursors: &mut Vec<usize>) -> Vec<abi::snapshot::Flow> {
    use abi::snapshot::{Flow, INTERRUPTS, MAX_FLOWS};
    let mut out: Vec<Flow> = Vec::new();
    let Some(rings) = RINGS.get() else { return out };
    cursors.resize(rings.len(), 0);
    let dom = |w: u64| if w == IRQ { INTERRUPTS } else { (w >> 32) as u32 };
    for (r, cursor) in rings.iter().zip(cursors.iter_mut()) {
        let head = r.head.load(Acquire);
        // `#start` and `#dump` empty the rings.
        if head < *cursor {
            *cursor = 0;
        }
        let events = r.events.get();
        for i in (*cursor).max(head.saturating_sub(RING))..head {
            // SAFETY: the ring is never freed; a slot its hart is writing
            // now reads as a torn event, which only miscounts one flow.
            let e = unsafe { core::ptr::read_volatile(&(&*events)[i % RING]) };
            if e.seq == 0 && e.target == 0 {
                continue;
            }
            let (from, to) = (dom(e.sender), dom(e.target));
            match out.iter_mut().find(|f| f.from == from && f.to == to) {
                Some(f) => f.count += 1,
                None => out.push(Flow { from, to, count: 1 }),
            }
        }
        *cursor = head;
    }
    out.sort_unstable_by(|a, b| b.count.cmp(&a.count).then(a.from.cmp(&b.from)).then(a.to.cmp(&b.to)));
    out.truncate(MAX_FLOWS);
    out
}

/// The system monitor's view (`#snapshot(first, record)`): harts,
/// domains from number `first` on, and, in the first part, the flows
/// since the last snapshot. `record` turns recording on if it is off.
/// The layout is `abi::snapshot`'s.
fn snapshot(first: usize, record: bool, cursors: &mut Vec<usize>) -> alloc::boxed::Box<[u8]> {
    use abi::snapshot as s;
    if record {
        ENABLED.store(true, SeqCst);
    }
    // Every domain with a live actor, the kernel's actors as domain 0.
    let mut domains: Vec<s::Domain> = Vec::new();
    let mut seen = |id: u32, d: Option<&alloc::sync::Arc<crate::domain::Domain>>, queued: u32| {
        let i = match domains.iter().position(|x| x.id == id) {
            Some(i) => i,
            None => {
                domains.push(match d {
                    Some(d) => d.stats(),
                    None => s::Domain {
                        id: s::KERNEL,
                        cpu_left: s::UNLIMITED,
                        pages_left: s::UNLIMITED32,
                        kmem_quota: s::UNLIMITED32,
                        name: s::name_bytes(b"kernel"),
                        ..Default::default()
                    },
                });
                domains.len() - 1
            }
        };
        let x = &mut domains[i];
        x.actors = x.actors.saturating_add(1);
        x.queued = x.queued.saturating_add(queued);
        x.deepest = x.deepest.max(queued);
    };
    crate::actor::each(|a| {
        let q = a.mailbox.len() as u32;
        match &a.domain {
            Some(d) => seen(d.id, Some(d), q),
            None => seen(s::KERNEL, None, q),
        }
    });
    domains.sort_unstable_by_key(|d| d.id);
    let harts = sched::harts();
    let nh = harts.len().min(sched::MAX_HARTS);
    let fl = if first == 0 { flows(cursors) } else { Vec::new() };
    let first = first.min(domains.len());
    let n = (domains.len() - first).min(s::room(nh, fl.len()));
    let h = s::Header {
        version: s::VERSION,
        flags: if ENABLED.load(Relaxed) { s::RECORDING } else { 0 },
        harts: nh as u8,
        flows: fl.len() as u8,
        domains_total: domains.len() as u16,
        first: first as u16,
        domains: n as u16,
        actors: crate::actor::live() as u16,
        now: crate::arch::time(),
        timebase: crate::timer::timebase(),
    };
    let mut buf = alloc::vec![0u8; abi::PAYLOAD_MAX];
    let mut w = s::Writer::new(&mut buf, &h);
    for hart in &harts[..nh] {
        w.hart(&s::Hart { busy: hart.busy.load(Relaxed), delivered: hart.delivered.load(Relaxed) });
    }
    for f in &fl {
        w.flow(f);
    }
    for d in &domains[first..first + n] {
        w.domain(d);
    }
    let len = w.len();
    buf.truncate(len);
    buf.into_boxed_slice()
}

/// Behaviour of the trace service: `#start` (empty the rings and record),
/// `#stop`, `#dump` (print the rings and empty them; answers `#ok(events)`)
/// and `#snapshot(first, record)` (the system monitor's view, answered
/// `#snapshot` with an `abi::snapshot` payload).
///
/// Only `#snapshot` is open to a badged capability: the root actor gives
/// the monitor app one, so it can watch the system without stopping,
/// dumping or clearing the trace.
pub fn behaviour() -> impl FnMut(&mut crate::actor::Ctx, crate::actor::Envelope) + Send {
    use abi::{tag, Error, Message};
    let mut cursors: Vec<usize> = Vec::new();
    move |cx, mut env| {
        if env.msg.tag == tag!("snapshot") {
            let Some(r) = env.reply.take() else { return };
            let payload = snapshot(env.msg.data[0] as usize, env.msg.data[1] != 0, &mut cursors);
            r.send_with(Message::new(tag!("snapshot")), [None, None], None, Some(payload), None);
            return;
        }
        if env.badge != 0 {
            let _ = cx.reply(&mut env, Message::with(tag!("error"), [Error::BadCap.code() as u64]));
            return;
        }
        let n = match env.msg.tag {
            t if t == tag!("start") => {
                if let Some(rings) = RINGS.get() {
                    for r in rings.iter() {
                        r.head.store(0, Release);
                    }
                }
                ENABLED.store(true, SeqCst);
                0
            }
            t if t == tag!("stop") => {
                ENABLED.store(false, SeqCst);
                0
            }
            t if t == tag!("dump") => dump(),
            _ => return,
        };
        let _ = cx.reply(&mut env, Message::with(tag!("ok"), [n as u64]));
    }
}
