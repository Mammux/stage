//! Capabilities (milestone 5b).
//!
//! An actor capability names an actor, the rights its holder has and the
//! badge the receiver sees. A reply capability is a one-shot continuation:
//! it owns a mailbox node reserved when the request was made, so the reply
//! (or the `#broken` notice that replaces it) can neither allocate nor fail
//! with `Full` (design review change B).
//!
//! A reply capability that is dropped without being used breaks: its node
//! is delivered to the asker as `#broken(reason)` carrying the capability's
//! badge. Dropping covers every way a continuation can be lost: the holder
//! drops it, ends its handler without keeping it, faults, or dies with the
//! request still in its mailbox.

use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::mem::ManuallyDrop;

use abi::{rights, BrokenReason, CapSlot, Error, Message};
use lockfree::mailbox::Node;

use crate::actor::{self, ActorId, Envelope};
use crate::domain::Domain;
use crate::sched;

/// Upper bound on slots in one domain's cap table.
pub const MAX_SLOTS: usize = 4096;

pub enum Cap {
    Actor(ActorCap),
    Reply(ReplyCap),
    /// A protection domain, with rights (`abi::rights` SPAWN, MAP, BANK and
    /// GRANT) that say what the holder may ask the spawn and memory actors
    /// to do with it.
    Domain(Arc<Domain>, u8),
    /// One device's register range (physical base and length).
    Mmio {
        base: usize,
        len: usize,
    },
    /// The right to learn physical addresses for DMA (memory `#phys`).
    /// QEMU's virt machine has no IOMMU, so a holder can reach any memory
    /// through its device: only trusted driver domains get it. Its rights
    /// word holds GRANT or nothing: drivers get it without GRANT.
    Dma(u8),
    /// A buffer (design review 2, change K).
    Buf(crate::buf::BufCap),
}

impl Cap {
    /// A copy of the capability, if it may be passed on by copying: actor,
    /// domain and DMA capabilities with GRANT. Everything else moves (see
    /// `moves`).
    pub fn grant(&self) -> Option<Cap> {
        match self {
            Cap::Actor(a) if a.rights() & rights::GRANT != 0 => Some(Cap::Actor(a.clone())),
            Cap::Domain(d, r) if r & rights::GRANT != 0 => Some(Cap::Domain(d.clone(), *r)),
            &Cap::Dma(r) if r & rights::GRANT != 0 => Some(Cap::Dma(r)),
            Cap::Buf(b) if b.rights & rights::GRANT != 0 => b.copy(b.rights).map(Cap::Buf),
            _ => None,
        }
    }

    /// Capabilities that leave the sender's table when sent: one-shot
    /// continuations, device registers (one device, one driver), and any
    /// capability without GRANT. GRANT is the right to copy; without it a
    /// capability can still be handed over, but never duplicated, so a
    /// creator can give a client a SEND-only capability.
    pub fn moves(&self) -> bool {
        self.grant().is_none()
    }

    /// A copy with fewer rights (`mint` on a capability that is not an
    /// actor capability; these carry no badge).
    pub fn attenuate(&self, want: u8) -> Option<Cap> {
        match self {
            Cap::Domain(d, have) if want & !have == 0 => Some(Cap::Domain(d.clone(), want)),
            &Cap::Dma(have) if want & !have == 0 => Some(Cap::Dma(want)),
            Cap::Buf(b) => b.copy(want).map(Cap::Buf),
            _ => None,
        }
    }
}

/// A capability to an actor: the rights its holder has and the badge the
/// receiver sees. One with SEND is a counted reference (direction 12):
/// when the last goes, the actor hears `#unreferenced`. One without SEND
/// (KILL only) cannot reach the actor and does not count.
pub struct ActorCap {
    id: ActorId,
    rights: u8,
    badge: u64,
}

impl ActorCap {
    pub fn new(id: ActorId, rights: u8, badge: u64) -> ActorCap {
        if rights & rights::SEND != 0 {
            actor::add_ref(id);
        }
        ActorCap { id, rights, badge }
    }

    pub fn id(&self) -> ActorId {
        self.id
    }

    pub fn rights(&self) -> u8 {
        self.rights
    }

    pub fn badge(&self) -> u64 {
        self.badge
    }
}

impl Clone for ActorCap {
    fn clone(&self) -> ActorCap {
        ActorCap::new(self.id, self.rights, self.badge)
    }
}

impl Drop for ActorCap {
    fn drop(&mut self) {
        if self.rights & rights::SEND != 0 {
            actor::drop_ref(self.id);
        }
    }
}

/// A one-shot continuation to `target` with a reserved delivery node.
/// It counts as a reference to `target` until it is used or broken.
pub struct ReplyCap {
    target: ActorId,
    badge: u64,
    node: *mut Node<Envelope>,
    /// Trace seq of the last send this continuation travelled with: the
    /// request a reply through it answers.
    origin: u64,
    /// The actor that moved it into its domain's table with `keep`. When
    /// that actor dies, the kernel breaks it with `HolderDead` (design
    /// review 2, change H), even though the domain lives on.
    holder: Option<ActorId>,
}

// SAFETY: the node is owned exclusively by this capability until delivery.
unsafe impl Send for ReplyCap {}

impl ReplyCap {
    /// Reserve a continuation to `target`. The reserved node is taken from
    /// the calling hart's pool and pre-filled with the `#broken` notice.
    pub fn new(target: ActorId, badge: u64) -> ReplyCap {
        let hart = sched::current();
        // SAFETY: this hart owns its pool.
        let node = unsafe { sched::pools()[hart.id].alloc(Self::notice(hart, badge, None)) };
        actor::add_ref(target);
        ReplyCap { target, badge, node, origin: 0, holder: None }
    }

    /// A continuation for a user actor: the reservation is paid from
    /// `payer`'s kernel-memory quota until it is used or broken, and
    /// making it fails (None) rather than panics if the heap is full.
    pub fn try_new(target: ActorId, badge: u64, payer: Option<(Arc<Domain>, u32)>) -> Option<ReplyCap> {
        let hart = sched::current();
        // SAFETY: this hart owns its pool.
        let node = unsafe { sched::pools()[hart.id].try_alloc(Self::notice(hart, badge, payer)) }.ok()?;
        actor::add_ref(target);
        Some(ReplyCap { target, badge, node, origin: 0, holder: None })
    }

    fn notice(hart: &sched::Hart, badge: u64, payer: Option<(Arc<Domain>, u32)>) -> Envelope {
        Envelope {
            msg: Message::with(abi::tag!("broken"), [BrokenReason::Dropped as u64]),
            badge,
            caps: [None, None],
            reply: None,
            payload: None,
            trace_seq: hart.next_seq(),
            kind: abi::kind::BROKEN,
            payer,
        }
    }

    /// Record the actor that keeps this continuation in its table.
    pub fn set_holder(&mut self, a: ActorId) {
        self.holder = Some(a);
    }

    pub fn holder(&self) -> Option<ActorId> {
        self.holder
    }

    /// Where the continuation leads.
    pub fn target(&self) -> ActorId {
        self.target
    }

    /// The continuation now travels with the send `seq`.
    pub fn set_origin(&mut self, seq: u64) {
        self.origin = seq;
    }

    /// Deliver the reply. Never allocates and never fails: if the asker has
    /// died, the reply is dropped.
    pub fn send(self, msg: Message, caps: [Option<Cap>; 2]) {
        self.send_with(msg, caps, None, None, None)
    }

    /// Deliver the reply with a continuation of its own.
    pub fn send_with(
        self,
        msg: Message,
        caps: [Option<Cap>; 2],
        reply: Option<ReplyCap>,
        payload: Option<Box<[u8]>>,
        payer: Option<(Arc<Domain>, u32)>,
    ) {
        let me = ManuallyDrop::new(self);
        let hart = sched::current();
        let mut env = Envelope { msg, badge: me.badge, caps, reply, payload, trace_seq: hart.next_seq(), kind: abi::kind::REPLY, payer };
        if crate::trace::on(hart) {
            let r = env.reply.as_ref().map(|r| r.target);
            crate::trace::send(hart, env.trace_seq, me.target, r, env.msg.tag, env.msg.data[0], me.origin);
        }
        if let Some(r) = env.reply.as_mut() {
            r.origin = env.trace_seq;
        }
        // SAFETY: the node is ours and in no queue. The notice it held is
        // dropped here, which gives its reservation back to the asker.
        let notice = unsafe { Node::replace(me.node, env) };
        drop(notice);
        actor::deliver_reserved(hart, me.target, me.node);
        // After the reply is in the mailbox, so `#unreferenced` comes later.
        actor::drop_ref(me.target);
    }

    /// Deliver `#broken(reason)` to the asker.
    pub fn break_with(self, reason: BrokenReason) {
        let me = ManuallyDrop::new(self);
        let hart = sched::current();
        // SAFETY: the node is ours and holds the pre-filled notice.
        unsafe {
            Node::with_value(me.node, |v| {
                if let Some(e) = v {
                    e.msg.data[0] = reason as u64;
                    crate::trace::send(hart, e.trace_seq, me.target, None, e.msg.tag, reason as u64, me.origin);
                }
            })
        };
        actor::deliver_reserved(sched::current(), me.target, me.node);
        actor::drop_ref(me.target);
    }

    /// Give up the reserved node without notifying anyone and return the
    /// reference to the target. Kernel services that keep a continuation as
    /// a standing subscription (an interrupt line's subscriber, an alarm's
    /// owner) use this: they address the actor directly from then on, and
    /// the reference keeps counting until they drop it.
    pub fn into_target(self) -> actor::ActorRef {
        let me = ManuallyDrop::new(self);
        let hart = sched::current();
        // SAFETY: the node is ours and in no queue.
        unsafe { lockfree::pool::discard(me.node, sched::pools(), hart.id) };
        // The count this continuation held moves to the reference.
        actor::ActorRef::adopt(me.target)
    }

    /// Hand out the reserved node itself, already holding `env`, for a
    /// kernel service that delivers it later (the timer's `#after`).
    pub fn into_reserved(self, msg: Message) -> (actor::ActorRef, *mut Node<Envelope>) {
        let me = ManuallyDrop::new(self);
        // The timeout keeps paying for the node until it is delivered.
        // SAFETY: the node is ours and in no queue.
        let payer = unsafe { Node::with_value(me.node, |v| v.as_mut().and_then(|e| e.payer.take())) };
        let env = Envelope { msg, badge: me.badge, caps: [None, None], reply: None, payload: None, trace_seq: 0, kind: abi::kind::REPLY, payer };
        // SAFETY: as above.
        unsafe { Node::replace(me.node, env) };
        (actor::ActorRef::adopt(me.target), me.node)
    }
}

impl Drop for ReplyCap {
    fn drop(&mut self) {
        let r = ReplyCap { target: self.target, badge: self.badge, node: self.node, origin: self.origin, holder: None };
        r.break_with(BrokenReason::Dropped);
    }
}

/// A domain's capability table: slot numbers index it.
pub struct CapTable {
    slots: Vec<Option<Cap>>,
    free: Vec<u32>,
    /// Capabilities live in the table (not slots ever allocated).
    live: usize,
    /// The most capabilities that may be live at once (`#quota`).
    limit: usize,
}

impl CapTable {
    pub const fn new() -> Self {
        CapTable { slots: Vec::new(), free: Vec::new(), live: 0, limit: MAX_SLOTS }
    }

    /// Set the live-capability limit (0 restores `MAX_SLOTS`). Existing
    /// capabilities stay; new ones fail with `Full` until the count is
    /// below the limit.
    pub fn set_limit(&mut self, limit: usize) {
        self.limit = if limit == 0 { MAX_SLOTS } else { limit.min(MAX_SLOTS) };
    }

    /// Bytes of kernel heap the table's two vectors hold now.
    fn allocated_bytes(&self) -> u64 {
        (self.slots.capacity() * core::mem::size_of::<Option<Cap>>()
            + self.free.capacity() * core::mem::size_of::<u32>()) as u64
    }

    /// Capacity the next slot growth goes to: powers of two from 4.
    fn grown_capacity(old: usize) -> usize {
        if old == 0 {
            4.min(MAX_SLOTS)
        } else {
            (old * 2).min(MAX_SLOTS)
        }
    }

    /// Bytes the next new slot would add to the table's allocations. The
    /// free list is kept at the same capacity as the slots, so taking a
    /// capability never allocates.
    fn growth_bytes(&self) -> u64 {
        if self.slots.len() >= MAX_SLOTS {
            return 0;
        }
        let slots_cap = if self.slots.len() == self.slots.capacity() {
            Self::grown_capacity(self.slots.capacity())
        } else {
            self.slots.capacity()
        };
        let free_cap = self.free.capacity().max(slots_cap);
        let slots_add = slots_cap.saturating_sub(self.slots.capacity()) * core::mem::size_of::<Option<Cap>>();
        let free_add = free_cap.saturating_sub(self.free.capacity()) * core::mem::size_of::<u32>();
        (slots_add + free_add) as u64
    }

    /// Reserve the capacity planned by `growth_bytes`; false if the kernel
    /// heap is exhausted.
    fn grow(&mut self) -> bool {
        let slots_cap = if self.slots.len() == self.slots.capacity() && self.slots.len() < MAX_SLOTS {
            Self::grown_capacity(self.slots.capacity())
        } else {
            self.slots.capacity()
        };
        if slots_cap > self.slots.capacity() {
            let add = slots_cap - self.slots.len();
            if self.slots.try_reserve_exact(add).is_err() {
                return false;
            }
        }
        let free_cap = self.free.capacity().max(slots_cap);
        if free_cap > self.free.capacity() {
            let add = free_cap - self.free.len();
            if self.free.try_reserve_exact(add).is_err() {
                return false;
            }
        }
        true
    }

    /// Insert a capability. A new slot charges its backing storage to
    /// `payer`'s kernel-memory quota; a reused slot is already paid for.
    pub fn insert(&mut self, cap: Cap, payer: &Arc<Domain>) -> Result<CapSlot, Cap> {
        if self.live >= self.limit {
            return Err(cap);
        }
        if let Some(i) = self.free.pop() {
            self.slots[i as usize] = Some(cap);
            self.live += 1;
            return Ok(CapSlot(i));
        }
        if self.slots.len() >= MAX_SLOTS {
            return Err(cap);
        }
        let cost = self.growth_bytes();
        if cost > 0 {
            if !payer.charge_kmem(cost) {
                return Err(cap);
            }
            let before = self.allocated_bytes();
            if !self.grow() {
                let spent = self.allocated_bytes() - before;
                payer.credit_kmem(cost - spent);
                return Err(cap);
            }
        }
        self.slots.push(Some(cap));
        self.live += 1;
        Ok(CapSlot(self.slots.len() as u32 - 1))
    }

    pub fn get(&self, s: CapSlot) -> Option<&Cap> {
        self.slots.get(s.0 as usize)?.as_ref()
    }

    pub fn take(&mut self, s: CapSlot) -> Option<Cap> {
        let c = self.slots.get_mut(s.0 as usize)?.take()?;
        self.free.push(s.0);
        self.live -= 1;
        Some(c)
    }

    /// Take out every capability for which `f` is true.
    pub fn take_where(&mut self, mut f: impl FnMut(&Cap) -> bool) -> Vec<Cap> {
        let mut out = Vec::new();
        for (i, s) in self.slots.iter_mut().enumerate() {
            if s.as_ref().is_some_and(&mut f) {
                out.push(s.take().unwrap());
                self.free.push(i as u32);
                self.live -= 1;
            }
        }
        out
    }

    /// Put a capability back into the slot it was just taken from.
    pub fn restore(&mut self, s: CapSlot, cap: Cap) {
        if let Some(pos) = self.free.iter().rposition(|&f| f == s.0) {
            self.free.swap_remove(pos);
        }
        self.slots[s.0 as usize] = Some(cap);
        self.live += 1;
    }
}

/// Rights check helper for syscalls.
pub fn require(r: u8, need: u8) -> Result<(), Error> {
    if r & need == need {
        Ok(())
    } else {
        Err(Error::BadCap)
    }
}
