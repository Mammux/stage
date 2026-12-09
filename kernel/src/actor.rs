//! Actors, the actor table and in-kernel message sending.
//!
//! Milestones 2–3: actors are kernel Rust closures running in S-mode. There
//! are no capabilities or domains yet, so an actor is addressed directly by
//! its `ActorId`. User-mode actors, cap tables and domains replace this
//! addressing in milestone 5 without changing the scheduler.

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::cell::UnsafeCell;
use core::ptr;
use core::sync::atomic::{fence, AtomicPtr, AtomicU32, AtomicU64, AtomicU8, Ordering::*};

use abi::{Error, Message};
use lockfree::mailbox::Mailbox;
use lockfree::pool::Pool;
use spin::{Mutex, Once};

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

#[allow(dead_code)] // badge and trace_seq are read once capabilities (M5) and tracing (M8) land
pub struct Envelope {
    pub msg: Message,
    /// From the capability the sender used (0 until capabilities exist).
    pub badge: u64,
    /// The continuation: who to answer.
    pub reply: Option<ActorId>,
    /// `(hart << 56) | per-hart counter`, unique without a global clock.
    pub trace_seq: u64,
}

pub type Behaviour = Box<dyn FnMut(&mut Ctx, Envelope) + Send>;

pub struct Actor {
    #[allow(dead_code)]
    pub id: ActorId,
    pub status: AtomicU8,
    pub mailbox: Mailbox<Envelope>,
    /// Notification word (design review change D). Interrupts and timer
    /// expiries OR a bit in here instead of queueing an envelope, so
    /// kernel-originated events never allocate, never fail with `Full` and
    /// coalesce during a storm. No banker is charged for them.
    pub notify: AtomicU64,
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
        self.mailbox.len() > 0 || self.notify.load(SeqCst) != 0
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
            return Some(Envelope { msg, badge: 0, reply: None, trace_seq: hart.next_seq() });
        }
        self.mailbox.pop(pools, hart.id)
    }

    /// # Safety
    /// Caller must hold this actor in the `Running` state.
    pub unsafe fn behaviour(&self) -> &mut Behaviour {
        &mut *self.behaviour.get()
    }
}

struct Slot {
    gen: AtomicU32,
    actor: AtomicPtr<Actor>,
}

struct Table {
    slots: Box<[Slot]>,
    free: Mutex<Vec<u32>>,
}

static TABLE: Once<Table> = Once::new();

pub fn init() {
    TABLE.call_once(|| Table {
        slots: (0..MAX_ACTORS).map(|_| Slot { gen: AtomicU32::new(0), actor: AtomicPtr::new(ptr::null_mut()) }).collect(),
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
    // Actor memory is never freed while ids may refer to it (reclamation is
    // out of scope in the design's first version), so this stays valid.
    Ok(unsafe { &*p })
}

/// Create an actor with the given behaviour. It starts `Idle` with an empty mailbox.
pub fn spawn(behaviour: impl FnMut(&mut Ctx, Envelope) + Send + 'static) -> ActorId {
    let t = table();
    let index = t.free.lock().pop().expect("out of actor slots");
    let slot = &t.slots[index as usize];
    let gen = slot.gen.load(Relaxed);
    let id = ActorId { index, gen };
    let actor = Box::new(Actor {
        id,
        status: AtomicU8::new(Status::Idle as u8),
        mailbox: Mailbox::new(MAILBOX_CAPACITY),
        notify: AtomicU64::new(0),
        behaviour: UnsafeCell::new(Box::new(behaviour)),
    });
    slot.actor.store(Box::into_raw(actor), Release);
    id
}

/// Mark an actor dead. Pending and future sends to it fail with `Dead`.
/// The slot's generation is bumped so old ids stay harmless; the slot itself
/// is not reused yet because the memory is not reclaimed.
pub fn kill(id: ActorId) {
    if let Ok(a) = get(id) {
        a.status.store(Status::Dead as u8, SeqCst);
        table().slots[id.index as usize].gen.fetch_add(1, AcqRel);
    }
}

/// Enqueue a message. Never blocks and never runs the receiver directly.
pub fn send(hart: &Hart, target: ActorId, reply: Option<ActorId>, msg: Message, badge: u64) -> Result<(), Error> {
    let a = get(target)?;
    if a.status() == Status::Dead {
        return Err(Error::Dead);
    }
    let env = Envelope { msg, badge, reply, trace_seq: hart.next_seq() };
    // SAFETY: the pool indexed by this hart's id belongs to this hart.
    unsafe { a.mailbox.push(env, &sched::pools()[hart.id]) }.map_err(|_| Error::Full)?;
    // Only the sender that moves Idle -> Queued puts the actor on a run
    // queue. If the actor is Running, its hart re-checks the mailbox after
    // it sets Idle, so the message is not missed.
    wake(hart, a, target);
    Ok(())
}

/// Queue an actor that has new work if it is idle. The fence pairs with the
/// one after `run_actor` stores Idle: either we see Idle and queue the actor,
/// or that hart sees our work and requeues it (see lockfree's protocol_model).
fn wake(hart: &Hart, a: &Actor, id: ActorId) {
    fence(SeqCst);
    if a.status.compare_exchange(Status::Idle as u8, Status::Queued as u8, SeqCst, SeqCst).is_ok() {
        sched::enqueue(hart, id, sched::Place::Next);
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

    pub fn send(&mut self, target: ActorId, reply: Option<ActorId>, msg: Message) -> Result<(), Error> {
        send(self.hart, target, reply, msg, 0)
    }

    /// Messages waiting in this actor's own mailbox.
    pub fn mailbox_len(&self) -> usize {
        get(self.me).map_or(0, |a| a.mailbox.len())
    }

    pub fn notify(&mut self, target: ActorId, bits: u64) -> Result<(), Error> {
        notify(self.hart, target, bits)
    }

    /// Send to the envelope's continuation, if it has one.
    pub fn reply(&mut self, env: &Envelope, msg: Message) -> Result<(), Error> {
        match env.reply {
            Some(k) => send(self.hart, k, None, msg, 0),
            None => Err(Error::BadCap),
        }
    }

    pub fn spawn(&mut self, b: impl FnMut(&mut Ctx, Envelope) + Send + 'static) -> ActorId {
        spawn(b)
    }

    /// Stop the current actor after this handler returns.
    pub fn stop(&mut self) {
        kill(self.me);
    }

    pub fn shutdown(&mut self, success: bool) -> ! {
        crate::sbi::shutdown(success)
    }
}
