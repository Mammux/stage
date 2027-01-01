//! Actors, the actor table and in-kernel message sending.
//!
//! Kernel actors are Rust closures running in S-mode and address each other
//! directly by `ActorId`. User actors (milestone 5b) are closures too: their
//! behaviour enters U-mode in the actor's domain and addresses others only
//! through the domain's capability table (see `user`).

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::cell::UnsafeCell;
use core::ptr;
use core::sync::atomic::{fence, AtomicBool, AtomicPtr, AtomicU32, AtomicU64, AtomicU8, Ordering::*};

use abi::{Error, Message};
use lockfree::mailbox::Mailbox;
use lockfree::pool::Pool;
use spin::{Mutex, Once};

use alloc::sync::Arc;

use crate::cap::{Cap, ReplyCap};
use crate::domain::Domain;
use crate::sched::{self, Hart};

/// Upper bound on live actors.
pub const MAX_ACTORS: usize = 4096;
/// Default mailbox bound (the design's "bounded mailboxes").
pub const MAILBOX_CAPACITY: usize = 1024;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ActorId {
    pub index: u32,
    pub gen: u32,
}

impl ActorId {
    pub const fn pack(self) -> u64 {
        ((self.gen as u64) << 32) | self.index as u64
    }
    pub const fn unpack(v: u64) -> Self {
        ActorId { index: v as u32, gen: (v >> 32) as u32 }
    }
}

#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Status {
    Idle = 0,
    Queued = 1,
    Running = 2,
    Dead = 3,
}

pub struct Envelope {
    /// Tag and data words. `msg.caps` is unused inside the kernel: the
    /// transferred capabilities travel in `caps` and are installed in the
    /// receiver's window when the message is delivered (review change C).
    pub msg: Message,
    /// From the capability the sender used (0 for kernel senders).
    pub badge: u64,
    pub caps: [Option<Cap>; 2],
    /// The continuation: a one-shot reply capability. Dropping the envelope
    /// with the continuation unused sends the asker `#broken`.
    pub reply: Option<ReplyCap>,
    /// Bytes copied with the message (at most `abi::PAYLOAD_MAX`).
    pub payload: Option<Box<[u8]>>,
    /// `(hart << 56) | per-hart counter`, unique without a global clock.
    pub trace_seq: u64,
    /// How the message travels (an `abi::kind` value): through an actor
    /// capability, a reply capability, as notification bits or as a
    /// `#broken` notice. Shown to the receiver in `Delivery::kind`.
    pub kind: u32,
    /// The domain whose kernel-memory quota paid for this envelope, and how
    /// much; given back when the envelope is dropped (change G).
    pub payer: Option<(Arc<Domain>, u32)>,
}

impl Drop for Envelope {
    fn drop(&mut self) {
        if let Some((d, n)) = self.payer.take() {
            d.credit_kmem(n as u64);
        }
    }
}

/// What one envelope costs a domain's kernel-memory quota, before payload.
pub const ENVELOPE_COST: u32 = core::mem::size_of::<lockfree::mailbox::Node<Envelope>>() as u32;

pub type Behaviour = Box<dyn FnMut(&mut Ctx, Envelope) + Send>;

pub struct Actor {
    pub id: ActorId,
    pub status: AtomicU8,
    pub mailbox: Mailbox<Envelope>,
    /// Notification word (design review change D). Interrupts and timer
    /// expiries OR a bit in here instead of queueing an envelope, so
    /// kernel-originated events never allocate, never fail with `Full` and
    /// coalesce during a storm. No banker is charged for them.
    pub notify: AtomicU64,
    /// Set while a hart throws away a dead actor's mailbox.
    draining: AtomicBool,
    /// Handed to the reclaimer (once).
    retired: AtomicBool,
    /// Continuations that get `#down(reason)` when the actor dies (`#monitor`).
    monitors: Mutex<Vec<ReplyCap>>,
    /// Why the actor died (an `abi::down` value), once it has.
    death: AtomicU64,
    /// One-time `#writable(slot)` waiters: senders that got `Full` with
    /// WANT_WRITABLE (review change E), each with its reserved envelope.
    writable: Mutex<Vec<(ReplyCap, u64)>>,
    has_writable: AtomicBool,
    /// References that can still reach the actor (direction 12): actor
    /// capabilities with SEND, reply capabilities, and what the kernel
    /// keeps on behalf of one (a banker, an interrupt subscriber, a
    /// pending `#alarm` or `#after`). See `ActorRef`.
    refs: AtomicU32,
    /// Set when `refs` drops to zero; delivered as `#unreferenced` once
    /// the mailbox is empty (user actors only).
    unref: AtomicBool,
    /// The domain of a user actor (None for kernel actors).
    pub domain: Option<Arc<Domain>>,
    /// Only touched by the hart that holds the actor in `Running`.
    behaviour: UnsafeCell<Behaviour>,
}

// SAFETY: `behaviour` is only accessed by the single hart that won the
// Queued -> Running transition; everything else is atomic.
unsafe impl Sync for Actor {}

impl Actor {
    pub fn status(&self) -> Status {
        match self.status.load(SeqCst) {
            0 => Status::Idle,
            1 => Status::Queued,
            2 => Status::Running,
            _ => Status::Dead,
        }
    }

    /// True if a message or a notification is waiting. Safe from any hart.
    pub fn has_work(&self) -> bool {
        self.mailbox.len() > 0 || self.notify.load(SeqCst) != 0 || self.unref.load(SeqCst)
    }

    /// Next thing to deliver: pending notification bits first, as one
    /// `#notify(bits)` message (the runtime maps bits to the `#irq` or
    /// `#timeout` the actor registered), then the oldest mailbox message.
    ///
    /// # Safety
    /// Caller must hold this actor in the `Running` state.
    pub unsafe fn next_envelope(&self, hart: &Hart, pools: &[Pool<Envelope>]) -> Option<Envelope> {
        let bits = self.notify.swap(0, SeqCst);
        if bits != 0 {
            let msg = Message::with(abi::tag!("notify"), [bits]);
            let seq = hart.next_seq();
            crate::trace::notify(hart, seq, self.id, bits);
            return Some(Envelope { msg, badge: 0, caps: [None, None], reply: None, payload: None, trace_seq: seq, kind: abi::kind::NOTIFY, payer: None });
        }
        let env = self.mailbox.pop(pools, hart.id);
        if env.is_some() && self.has_writable.load(Relaxed) && self.mailbox.len() <= self.mailbox.capacity() / 2 {
            self.fire_writable();
        }
        if env.is_none() && self.mailbox.len() == 0 && self.unref.load(SeqCst) {
            // Last of all, once everything sent before the last reference
            // went has been delivered. A reference made since (the actor's
            // own ask) cancels it; dropping that one raises it again.
            if self.unref.swap(false, SeqCst) && self.refs.load(SeqCst) == 0 {
                let seq = hart.next_seq();
                let msg = Message::new(abi::tag!("unreferenced"));
                crate::trace::notify(hart, seq, self.id, 0);
                return Some(Envelope { msg, badge: 0, caps: [None, None], reply: None, payload: None, trace_seq: seq, kind: abi::kind::NOTIFY, payer: None });
            }
        }
        env
    }

    /// Tell every `#writable` waiter that the mailbox has room again.
    fn fire_writable(&self) {
        let waiters = {
            let mut w = self.writable.lock();
            self.has_writable.store(false, SeqCst);
            core::mem::take(&mut *w)
        };
        for (k, slot) in waiters {
            k.send(Message::with(abi::tag!("writable"), [slot]), [None, None]);
        }
    }

    /// # Safety
    /// Caller must hold this actor in the `Running` state.
    pub unsafe fn behaviour(&self) -> &mut Behaviour {
        &mut *self.behaviour.get()
    }
}

/// Throw away everything in a dead actor's mailbox. Continuations in it
/// break with `Undeliverable`. Only one hart drains at a time (`draining`),
/// so the single-consumer rule of the mailbox holds; a sender that raced
/// with the kill and pushed afterwards drains again itself (see `send`).
fn drain(hart: &Hart, a: &Actor) {
    loop {
        if a.draining.swap(true, SeqCst) {
            return;
        }
        // SAFETY: the `draining` flag makes us the only consumer; the actor
        // is Dead, so no hart runs it.
        while let Some(mut env) = unsafe { a.mailbox.pop(sched::pools(), hart.id) } {
            if let Some(r) = env.reply.take() {
                r.break_with(abi::BrokenReason::Undeliverable);
            }
        }
        a.draining.store(false, SeqCst);
        if a.mailbox.len() == 0 {
            return;
        }
    }
}

struct Slot {
    gen: AtomicU32,
    actor: AtomicPtr<Actor>,
    /// Why the slot's last actor died, for a `#monitor` that comes after
    /// the actor has been freed (valid while `gen` is one past its id's).
    death: AtomicU64,
}

struct Table {
    slots: Box<[Slot]>,
    free: Mutex<Vec<u32>>,
}

static TABLE: Once<Table> = Once::new();

pub fn init() {
    TABLE.call_once(|| Table {
        slots: (0..MAX_ACTORS).map(|_| Slot { gen: AtomicU32::new(0), actor: AtomicPtr::new(ptr::null_mut()), death: AtomicU64::new(0) }).collect(),
        free: Mutex::new((0..MAX_ACTORS as u32).rev().collect()),
    });
}

fn table() -> &'static Table {
    TABLE.get().expect("actor table not initialised")
}

/// Look up a live actor. Stale ids (old generation) give `Dead`.
pub fn get(id: ActorId) -> Result<&'static Actor, Error> {
    let slot = table().slots.get(id.index as usize).ok_or(Error::BadCap)?;
    if slot.gen.load(Acquire) != id.gen {
        return Err(Error::Dead);
    }
    let p = slot.actor.load(Acquire);
    if p.is_null() {
        return Err(Error::Dead);
    }
    // A dead actor is freed only after every hart has passed a quiescent
    // state (the top of its scheduler loop, or sleep) since it was
    // unpublished, and callers use the reference only within one pass of
    // their loop, so it stays valid for as long as it is used.
    Ok(unsafe { &*p })
}

/// Create an actor with the given behaviour. It starts `Idle` with an empty mailbox.
pub fn spawn(behaviour: impl FnMut(&mut Ctx, Envelope) + Send + 'static) -> ActorId {
    spawn_in(behaviour, None, MAILBOX_CAPACITY)
}

/// Create an actor that belongs to a domain (user actors), with its own
/// mailbox bound.
pub fn spawn_in(
    behaviour: impl FnMut(&mut Ctx, Envelope) + Send + 'static,
    domain: Option<Arc<Domain>>,
    bound: usize,
) -> ActorId {
    try_spawn_in(behaviour, domain, bound).expect("out of actor slots")
}

/// Like `spawn_in`, but None if every actor slot is taken.
pub fn try_spawn_in(
    behaviour: impl FnMut(&mut Ctx, Envelope) + Send + 'static,
    domain: Option<Arc<Domain>>,
    bound: usize,
) -> Option<ActorId> {
    let t = table();
    let index = t.free.lock().pop()?;
    let slot = &t.slots[index as usize];
    let gen = slot.gen.load(Relaxed);
    let id = ActorId { index, gen };
    let actor = Box::new(Actor {
        id,
        status: AtomicU8::new(Status::Idle as u8),
        mailbox: Mailbox::new(bound.clamp(1, MAILBOX_CAPACITY)),
        notify: AtomicU64::new(0),
        draining: AtomicBool::new(false),
        retired: AtomicBool::new(false),
        monitors: Mutex::new(Vec::new()),
        death: AtomicU64::new(0),
        writable: Mutex::new(Vec::new()),
        has_writable: AtomicBool::new(false),
        refs: AtomicU32::new(0),
        unref: AtomicBool::new(false),
        domain,
        behaviour: UnsafeCell::new(Box::new(behaviour)),
    });
    slot.actor.store(Box::into_raw(actor), Release);
    Some(id)
}

/// Mark an actor dead. Pending and future sends to it fail with `Dead`.
/// The slot's generation is bumped so old ids stay harmless; once no hart
/// can still hold the actor, it is freed and the slot reused (`collect`).
///
/// Messages already in the mailbox are thrown away and their continuations
/// break with `Undeliverable`: by the killer if the actor is not running,
/// otherwise by the hart running it once the current handler ends.
///
/// Monitors get `#down(reason)` (an `abi::down` value).
pub fn kill(id: ActorId, reason: u64) {
    let Ok(a) = get(id) else { return };
    let _ = a.death.compare_exchange(0, reason, SeqCst, SeqCst);
    let slot = &table().slots[id.index as usize];
    slot.death.store(a.death.load(SeqCst), SeqCst);
    // Only the first of two racing kills moves the generation on.
    let _ = slot.gen.compare_exchange(id.gen, id.gen.wrapping_add(1), AcqRel, Acquire);
    loop {
        let s = a.status.load(SeqCst);
        if s == Status::Dead as u8 {
            return;
        }
        if a.status.compare_exchange(s, Status::Dead as u8, SeqCst, SeqCst).is_ok() {
            let monitors = core::mem::take(&mut *a.monitors.lock());
            for m in monitors {
                m.send(Message::with(abi::tag!("down"), [reason]), [None, None]);
            }
            // Continuations it kept in its domain's table break now.
            if let Some(d) = &a.domain {
                d.break_kept(id);
            }
            if s != Status::Running as u8 {
                drain(sched::current(), a);
                retire(a);
            }
            return;
        }
    }
}

/// A counted reference to an actor (direction 12). While one exists the
/// actor can still be sent something; when the last one goes, a user
/// actor gets `#unreferenced` (after everything already in its mailbox),
/// so its runtime can end it. Capabilities hold one (`cap::ActorCap` when
/// it has SEND, `cap::ReplyCap` always), and so does the kernel wherever it
/// keeps an actor's id to message it later. References to a dead actor
/// count nothing: its id is stale, and it cannot come back.
pub struct ActorRef(ActorId);

impl ActorRef {
    pub fn new(id: ActorId) -> ActorRef {
        add_ref(id);
        ActorRef(id)
    }

    /// Take over a count already made for `id` (a continuation's).
    pub fn adopt(id: ActorId) -> ActorRef {
        ActorRef(id)
    }

    pub fn id(&self) -> ActorId {
        self.0
    }

    /// Keep the reference for good (a standing subscription that is never
    /// cancelled, such as an interrupt line's subscriber).
    pub fn forever(self) -> ActorId {
        let id = self.0;
        core::mem::forget(self);
        id
    }
}

impl Clone for ActorRef {
    fn clone(&self) -> ActorRef {
        ActorRef::new(self.0)
    }
}

impl Drop for ActorRef {
    fn drop(&mut self) {
        drop_ref(self.0);
    }
}

/// Count one more reference to `id`.
pub fn add_ref(id: ActorId) {
    if let Ok(a) = get(id) {
        a.refs.fetch_add(1, SeqCst);
    }
}

/// Count one reference to `id` fewer. The last one raises `#unreferenced`.
pub fn drop_ref(id: ActorId) {
    let Ok(a) = get(id) else { return };
    let before = a.refs.fetch_sub(1, SeqCst);
    debug_assert!(before > 0, "actor reference count underflow");
    if before == 1 && a.domain.is_some() && a.status() != Status::Dead {
        UNREFERENCED.fetch_add(1, Relaxed);
        a.unref.store(true, SeqCst);
        wake(sched::current(), a, id);
    }
}

/// `#unreferenced` notices raised so far (for the demo).
pub static UNREFERENCED: AtomicU64 = AtomicU64::new(0);

/// Register a one-time `#writable(slot)` waiter on `id` after a send to it
/// failed with Full. If the mailbox has drained meanwhile, it fires at once.
pub fn want_writable(id: ActorId, k: ReplyCap, slot: u64) {
    match get(id) {
        Ok(a) if a.status() != Status::Dead => {
            let mut w = a.writable.lock();
            // One waiter per sending actor and target is enough.
            if w.iter().any(|(old, _)| old.target() == k.target()) {
                drop(w);
                k.into_target();
                return;
            }
            w.push((k, slot));
            drop(w);
            a.has_writable.store(true, SeqCst);
            if a.mailbox.len() <= a.mailbox.capacity() / 2 {
                a.fire_writable();
            }
        }
        _ => drop(k), // #broken: the target is gone
    }
}

/// Register a continuation that gets `#down(reason)` when `id` dies, or
/// at once if it is already gone.
pub fn monitor(id: ActorId, k: ReplyCap) {
    // Look the actor up even if it is dead (its id is then stale), to
    // report why it died. Once it has been freed, the slot remembers why
    // its last actor died.
    let Some(slot) = table().slots.get(id.index as usize) else {
        return drop(k);
    };
    let a = Some(slot.actor.load(Acquire)).filter(|p| !p.is_null());
    // SAFETY: published actors are freed only after a quiescent state (see `get`).
    let a = a.map(|p| unsafe { &*p }).filter(|a| a.id == id);
    let mut reason = match slot.death.load(SeqCst) {
        r if r != 0 && slot.gen.load(Acquire) == id.gen.wrapping_add(1) => r,
        _ => abi::down::STOPPED,
    };
    if let Some(a) = a {
        let mut m = a.monitors.lock();
        if a.status() != Status::Dead {
            // One #monitor per watcher and target (change G): a second one
            // is refused, so they cannot pile up kernel memory.
            if m.iter().any(|old| old.target() == k.target()) {
                drop(m);
                k.send(Message::with(abi::tag!("error"), [Error::Full.code() as u64]), [None, None]);
                return;
            }
            m.push(k);
            return;
        }
        reason = match a.death.load(SeqCst) {
            0 => abi::down::STOPPED,
            r => r,
        };
    }
    k.send(Message::with(abi::tag!("down"), [reason]), [None, None]);
}

/// Called by the scheduler when an actor it was running turned out dead.
pub fn reap(hart: &Hart, a: &Actor) {
    drain(hart, a);
    retire(a);
}

/// Unpublish a dead, stopped actor (no hart runs it any more) and hand it
/// to the reclaimer (design review 2, change H). Its slot's generation was
/// bumped when it was killed, so old capabilities already fail with Dead.
fn retire(a: &Actor) {
    if a.retired.swap(true, SeqCst) {
        return;
    }
    let slot = &table().slots[a.id.index as usize];
    let p = slot.actor.swap(ptr::null_mut(), SeqCst);
    if !p.is_null() {
        crate::reclaim::retire(crate::reclaim::Garbage::Actor(ActorBox(p)));
    }
}

/// A retired actor, owned by the reclaimer.
pub struct ActorBox(*mut Actor);

// SAFETY: unpublished; only the reclaimer touches it.
unsafe impl Send for ActorBox {}

impl ActorBox {
    /// Free the actor and put its slot back on the free list.
    ///
    /// # Safety
    /// No hart may still hold a reference to it (a quiescent state has
    /// passed on every hart since it was retired).
    pub unsafe fn free(self) {
        let a = Box::from_raw(self.0);
        let index = a.id.index;
        drop(a);
        table().free.lock().push(index);
    }
}

/// Call `f` with every live actor (the system monitor's `#snapshot`).
/// As with [`get`], the references are only good within the caller's
/// pass of its scheduler loop.
pub fn each(mut f: impl FnMut(&Actor)) {
    for slot in table().slots.iter() {
        let p = slot.actor.load(Acquire);
        if p.is_null() {
            continue;
        }
        // SAFETY: as in `get`.
        let a = unsafe { &*p };
        if a.status() != Status::Dead {
            f(a);
        }
    }
}

/// Actor slots in use, freed ones excluded (for the reclamation demo).
pub fn live() -> usize {
    MAX_ACTORS - table().free.lock().len()
}

/// Enqueue a message. Never blocks and never runs the receiver directly.
pub fn send(hart: &Hart, target: ActorId, mut env: Envelope) -> Result<(), (Error, Envelope)> {
    let a = match get(target) {
        Ok(a) if a.status() != Status::Dead => a,
        Ok(_) => return Err((Error::Dead, env)),
        Err(e) => return Err((e, env)),
    };
    let seq = env.trace_seq;
    let traced = crate::trace::on(hart).then(|| (env.reply.as_ref().map(|r| r.target()), env.msg.tag, env.msg.data[0]));
    if let Some(r) = env.reply.as_mut() {
        r.set_origin(seq);
    }
    // SAFETY: the pool indexed by this hart's id belongs to this hart.
    if let Err(full) = unsafe { a.mailbox.push(env, &sched::pools()[hart.id]) } {
        return Err((Error::Full, full.0));
    }
    if let Some((reply, tag, data0)) = traced {
        crate::trace::send(hart, seq, target, reply, tag, data0, 0);
    }
    // Only the sender that moves Idle -> Queued puts the actor on a run
    // queue. If the actor is Running, its hart re-checks the mailbox after
    // it sets Idle, so the message is not missed.
    wake(hart, a, target);
    // If the receiver died while we pushed, its drain may have missed our
    // message; drain again so a continuation in it still breaks.
    if a.status() == Status::Dead {
        drain(hart, a);
    }
    Ok(())
}

/// Send a plain message with no continuation (boot code, outside any actor).
pub fn post(hart: &Hart, target: ActorId, msg: Message) -> Result<(), Error> {
    send(hart, target, envelope(hart, msg, None)).map_err(|(e, _)| e)
}

/// Build an envelope for a kernel-originated send: no caps, and a fresh
/// continuation to `reply` if given.
pub fn envelope(hart: &Hart, msg: Message, reply: Option<ActorId>) -> Envelope {
    Envelope {
        msg,
        badge: 0,
        caps: [None, None],
        reply: reply.map(|k| ReplyCap::new(k, 0)),
        payload: None,
        trace_seq: hart.next_seq(),
        kind: abi::kind::REQUEST,
        payer: None,
    }
}

/// Queue an actor that has new work if it is idle. The fence pairs with the
/// one after `run_actor` stores Idle: either we see Idle and queue the actor,
/// or that hart sees our work and requeues it (see lockfree's protocol_model).
fn wake(hart: &Hart, a: &Actor, id: ActorId) {
    fence(SeqCst);
    if a.status.compare_exchange(Status::Idle as u8, Status::Queued as u8, SeqCst, SeqCst).is_ok() {
        let (home, class) = match &a.domain {
            Some(d) => (d.home(), d.class()),
            None => (None, abi::sched::NORMAL as u8),
        };
        sched::enqueue(hart, id, sched::Place::Next, home, class);
    }
}

/// Raise notification bits on an actor and queue it if it is idle. Used for
/// interrupts and timer expiries; never allocates and never fails with Full.
pub fn notify(hart: &Hart, target: ActorId, bits: u64) -> Result<(), Error> {
    let a = get(target)?;
    if a.status() == Status::Dead {
        return Err(Error::Dead);
    }
    a.notify.fetch_or(bits, SeqCst);
    wake(hart, a, target);
    Ok(())
}

/// Deliver an envelope whose mailbox node was reserved when the request was
/// made (timeouts now; replies and notices in milestone 5). Never allocates
/// and never fails with `Full`. If the target has died, the reserved
/// envelope is dropped and its node goes home.
pub fn deliver_reserved(hart: &Hart, target: ActorId, node: *mut lockfree::mailbox::Node<Envelope>) {
    match get(target) {
        Ok(a) if a.status() != Status::Dead => {
            // SAFETY: the node came from Pool::alloc and is in no queue.
            unsafe { a.mailbox.push_reserved(node) };
            wake(hart, a, target);
            if a.status() == Status::Dead {
                drain(hart, a);
            }
        }
        _ => unsafe { lockfree::pool::discard(node, sched::pools(), hart.id) },
    }
}

/// Messages waiting in an actor's mailbox (0 if it is gone).
pub fn mailbox_len(id: ActorId) -> usize {
    get(id).map_or(0, |a| a.mailbox.len())
}

/// What a running kernel actor can do.
pub struct Ctx<'a> {
    pub hart: &'a Hart,
    pub me: ActorId,
}

impl Ctx<'_> {
    pub fn hart_id(&self) -> usize {
        self.hart.id
    }

    /// Send `msg`, with a continuation to `reply` if given. If the send
    /// fails, the unused continuation is given up silently.
    pub fn send(&mut self, target: ActorId, reply: Option<ActorId>, msg: Message) -> Result<(), Error> {
        send(self.hart, target, envelope(self.hart, msg, reply)).map_err(|(e, mut env)| {
            if let Some(r) = env.reply.take() {
                r.into_target();
            }
            e
        })
    }


    /// Messages waiting in this actor's own mailbox.
    pub fn mailbox_len(&self) -> usize {
        get(self.me).map_or(0, |a| a.mailbox.len())
    }

    pub fn notify(&mut self, target: ActorId, bits: u64) -> Result<(), Error> {
        notify(self.hart, target, bits)
    }

    /// Answer through the envelope's continuation, if it has one. Replies
    /// use the node reserved by the asker, so they never fail with `Full`.
    pub fn reply(&mut self, env: &mut Envelope, msg: Message) -> Result<(), Error> {
        match env.reply.take() {
            Some(r) => {
                r.send(msg, [None, None]);
                Ok(())
            }
            None => Err(Error::BadCap),
        }
    }

    pub fn spawn(&mut self, b: impl FnMut(&mut Ctx, Envelope) + Send + 'static) -> ActorId {
        spawn(b)
    }

    /// Stop the current actor after this handler returns.
    pub fn stop(&mut self) {
        kill(self.me, abi::down::STOPPED);
    }

    pub fn shutdown(&mut self, success: bool) -> ! {
        crate::sbi::shutdown(success)
    }
}
