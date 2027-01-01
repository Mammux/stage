//! The broker's state: exchanges, queues, bindings, consumers, the
//! messages delivered and not yet acknowledged, and every stored
//! message's reference count. One actor owns it and calls it one
//! request at a time, so nothing here is shared or locked.
//!
//! Messages are [`Handle`]s into the store; the broker never sees bytes.
//! A message's reference count is the number of queue entries and
//! unacknowledged deliveries that hold it; when it reaches zero the
//! broker tells [`Out::free`].
//!
//! **Credit.** Each consumer may hold `prefetch` unacknowledged
//! deliveries (its channel's `basic.qos` when it started, 256 for 0).
//! A delivery uses one; its acknowledgement gives it back. A consumer
//! with `no_ack` is acknowledged by its connection actor itself once the
//! delivery is written, so it is held back by how fast that actor writes.
//!
//! **Order.** A queue delivers from its head, round robin over its
//! consumers with credit. A message given back (`nack` or `reject` with
//! requeue, `basic.recover`, a channel or connection that closes) goes
//! back to the head, in its original order, marked redelivered.

use crate::store::Handle;
use crate::topic;
use crate::wire::code;

pub const MAX_EXCHANGES: usize = 64;
pub const MAX_QUEUES: usize = 256;
pub const MAX_BINDINGS: usize = 1024;
pub const MAX_CONSUMERS: usize = 256;
/// Connection and session actors, by index.
pub const MAX_OWNERS: usize = 64;
/// Channels per owner, numbered 1 to `MAX_CHANNELS`.
pub const MAX_CHANNELS: usize = 16;
/// Queue entries: a message routed to three queues takes three.
pub const ENTRIES: usize = 8192;
/// Deliveries not yet acknowledged, in all.
pub const UNACKED: usize = 4096;
/// A consumer's credit when its channel asked for prefetch 0.
pub const DEFAULT_PREFETCH: u16 = 256;

pub(crate) const NIL: u32 = u32::MAX;
/// No consumer (a `basic.get`).
pub const NO_CONSUMER: u16 = u16::MAX;

/// An owner of channels: a connection or session actor, by index.
pub type Owner = u16;

/// A name: an AMQP short string.
#[derive(Clone, Copy)]
pub struct Name {
    len: u8,
    b: [u8; 255],
}

impl Name {
    pub const EMPTY: Name = Name { len: 0, b: [0; 255] };

    pub fn new(s: &[u8]) -> Option<Name> {
        if s.len() > 255 {
            return None;
        }
        let mut n = Name { len: s.len() as u8, b: [0; 255] };
        n.b[..s.len()].copy_from_slice(s);
        Some(n)
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.b[..self.len as usize]
    }

    /// `prefix` and the decimal digits of `n`.
    fn numbered(prefix: &[u8], n: u64) -> Name {
        let mut digits = [0u8; 20];
        let mut i = digits.len();
        let mut v = n;
        loop {
            i -= 1;
            digits[i] = b'0' + (v % 10) as u8;
            v /= 10;
            if v == 0 {
                break;
            }
        }
        let mut out = Name::new(prefix).unwrap_or(Name::EMPTY);
        let d = &digits[i..];
        let at = out.len as usize;
        out.b[at..at + d.len()].copy_from_slice(d);
        out.len += d.len() as u8;
        out
    }
}

impl PartialEq for Name {
    fn eq(&self, o: &Name) -> bool {
        self.as_bytes() == o.as_bytes()
    }
}

impl core::fmt::Debug for Name {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        write!(f, "{:?}", core::str::from_utf8(self.as_bytes()).unwrap_or("?"))
    }
}

/// An exchange's type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Direct,
    Fanout,
    Topic,
}

impl Kind {
    pub fn parse(s: &[u8]) -> Option<Kind> {
        match s {
            b"direct" => Some(Kind::Direct),
            b"fanout" => Some(Kind::Fanout),
            b"topic" => Some(Kind::Topic),
            _ => None,
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Exchange {
    pub(crate) used: bool,
    pub(crate) builtin: bool,
    pub(crate) durable: bool,
    pub(crate) kind: Kind,
    pub(crate) name: Name,
}

#[derive(Clone, Copy)]
pub(crate) struct Queue {
    pub(crate) used: bool,
    pub(crate) gen: u16,
    pub(crate) durable: bool,
    /// For an exclusive queue, its owner.
    pub(crate) owner: Option<Owner>,
    pub(crate) auto_delete: bool,
    /// Whether it ever had a consumer (auto-delete waits for one).
    pub(crate) had_consumer: bool,
    pub(crate) head: u32,
    pub(crate) tail: u32,
    pub(crate) len: u32,
    /// Where round robin starts looking for the next consumer.
    pub(crate) rr: u16,
    pub(crate) name: Name,
}

#[derive(Clone, Copy)]
pub(crate) struct Binding {
    pub(crate) used: bool,
    pub(crate) exchange: u16,
    pub(crate) queue: u16,
    pub(crate) key: Name,
}

#[derive(Clone, Copy)]
struct Consumer {
    used: bool,
    gen: u16,
    owner: Owner,
    channel: u16,
    queue: u16,
    exclusive: bool,
    credit: u16,
    tag: Name,
}

#[derive(Clone, Copy)]
pub(crate) struct Entry {
    pub(crate) handle: Handle,
    pub(crate) next: u32,
    pub(crate) redelivered: bool,
    pub(crate) persistent: bool,
}

#[derive(Clone, Copy)]
pub(crate) struct Unacked {
    pub(crate) handle: Handle,
    pub(crate) next: u32,
    pub(crate) tag: u64,
    pub(crate) queue: u16,
    pub(crate) queue_gen: u16,
    pub(crate) consumer: u16,
    pub(crate) consumer_gen: u16,
    pub(crate) persistent: bool,
}

#[derive(Clone, Copy)]
pub(crate) struct Chan {
    open: bool,
    /// `channel.flow`: deliveries paused.
    paused: bool,
    prefetch: u16,
    next_tag: u64,
    /// Unacknowledged deliveries, oldest (lowest tag) first.
    pub(crate) head: u32,
    pub(crate) tail: u32,
}

const CHAN: Chan = Chan { open: false, paused: false, prefetch: 0, next_tag: 1, head: NIL, tail: NIL };

/// What the broker asks of the actors around it.
pub trait Out {
    /// Send `owner` a delivery on `channel` for `consumer` (an index; the
    /// owner knows its tag from [`Broker::consume`]). False if the owner
    /// cannot take it now (its mailbox is full): the broker keeps the
    /// message and tries again on the next [`Broker::pump`] (call one
    /// soon, such as when that owner next sends something).
    fn deliver(&mut self, owner: Owner, channel: u16, consumer: u16, tag: u64, handle: Handle, redelivered: bool) -> bool;
    /// Nobody holds this message any more.
    fn free(&mut self, handle: Handle);
    /// `consumer` of `owner` on `channel` was cancelled by the broker
    /// (its queue was deleted): `basic.cancel` to the client.
    fn cancelled(&mut self, owner: Owner, channel: u16, consumer: u16);
}

/// Why a publish was not taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PublishError {
    /// An AMQP reply code (a missing exchange: 404).
    Code(u16),
    /// No room for the queue entries now: hold the publisher back and try
    /// again.
    Full,
}

/// What `basic.get` found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Got {
    pub tag: u64,
    pub handle: Handle,
    pub redelivered: bool,
    /// Messages left in the queue.
    pub remaining: u32,
}

/// The broker: `M` is the number of chunks in the message store (the
/// most messages that can exist).
pub struct Broker<const M: usize> {
    pub(crate) exchanges: [Exchange; MAX_EXCHANGES],
    pub(crate) queues: [Queue; MAX_QUEUES],
    pub(crate) bindings: [Binding; MAX_BINDINGS],
    consumers: [Consumer; MAX_CONSUMERS],
    pub(crate) entries: [Entry; ENTRIES],
    pub(crate) free_entry: u32,
    pub(crate) entries_used: u32,
    pub(crate) unacked: [Unacked; UNACKED],
    pub(crate) free_unacked: u32,
    pub(crate) unacked_used: u32,
    pub(crate) chans: [[Chan; MAX_CHANNELS]; MAX_OWNERS],
    pub(crate) refs: [u16; M],
    /// Queues that may have something to deliver.
    dirty: [u64; MAX_QUEUES / 64],
    /// Queues whose consumer's owner could not take a delivery: tried
    /// again on the next pump.
    retry: [u64; MAX_QUEUES / 64],
    /// Numbers for server-named queues and consumer tags.
    pub(crate) serial: u64,
    /// For requeueing in order: the entry each queue last took back in
    /// this operation.
    cursor: [u32; MAX_QUEUES],
    /// Persistent state (durable exchanges, queues, bindings or messages)
    /// changed since the flag was last taken.
    pub(crate) durable_dirty: bool,
}

pub(crate) const EXCHANGE: Exchange = Exchange { used: false, builtin: false, durable: false, kind: Kind::Direct, name: Name::EMPTY };
pub(crate) const QUEUE: Queue = Queue { used: false, gen: 0, durable: false, owner: None, auto_delete: false, had_consumer: false, head: NIL, tail: NIL, len: 0, rr: 0, name: Name::EMPTY };
pub(crate) const BINDING: Binding = Binding { used: false, exchange: 0, queue: 0, key: Name::EMPTY };
const CONSUMER: Consumer = Consumer { used: false, gen: 0, owner: 0, channel: 0, queue: 0, exclusive: false, credit: 0, tag: Name::EMPTY };
pub(crate) const ENTRY: Entry = Entry { handle: Handle(0), next: NIL, redelivered: false, persistent: false };
pub(crate) const UNACK: Unacked = Unacked { handle: Handle(0), next: NIL, tag: 0, queue: 0, queue_gen: 0, consumer: 0, consumer_gen: 0, persistent: false };

/// The exchanges every broker has.
const BUILTIN: [(&[u8], Kind); 4] = [(b"", Kind::Direct), (b"amq.direct", Kind::Direct), (b"amq.fanout", Kind::Fanout), (b"amq.topic", Kind::Topic)];

impl<const M: usize> Broker<M> {
    /// An empty broker, all zero bytes (so a `static` of it costs no
    /// space in the program file); call [`init`](Self::init) before use.
    #[allow(clippy::new_without_default)]
    pub const fn new() -> Broker<M> {
        // SAFETY: every field is an integer, a bool, a field-less enum
        // whose first variant is 0, or an `Option<u16>` (`None` is 0);
        // const evaluation rejects the value otherwise.
        unsafe { core::mem::MaybeUninit::zeroed().assume_init() }
    }

    /// Forget everything, giving back every message the broker still
    /// holds: the queues, the unacknowledged deliveries, and then the
    /// tables. For a broker restart.
    pub fn clear(&mut self, out: &mut impl Out) {
        for q in 0..MAX_QUEUES {
            let mut e = self.queues[q].head;
            while e != NIL {
                let en = self.entries[e as usize];
                self.unref(en.handle, out);
                e = en.next;
            }
        }
        for o in 0..MAX_OWNERS {
            for c in 0..MAX_CHANNELS {
                let mut u = self.chans[o][c].head;
                while u != NIL {
                    let un = self.unacked[u as usize];
                    self.unref(un.handle, out);
                    u = un.next;
                }
            }
        }
        self.init();
    }

    /// Make the free lists and the built-in exchanges (and forget
    /// everything else: also for a restart). Element by element, so
    /// nothing the size of a table is built on the stack.
    pub fn init(&mut self) {
        self.exchanges.iter_mut().for_each(|x| *x = EXCHANGE);
        self.queues.iter_mut().for_each(|x| *x = QUEUE);
        self.bindings.iter_mut().for_each(|x| *x = BINDING);
        self.consumers.iter_mut().for_each(|x| *x = CONSUMER);
        self.chans.iter_mut().flatten().for_each(|x| *x = CHAN);
        self.refs.iter_mut().for_each(|x| *x = 0);
        self.cursor.iter_mut().for_each(|x| *x = NIL);
        self.dirty = [0; MAX_QUEUES / 64];
        self.retry = [0; MAX_QUEUES / 64];
        self.serial = 0;
        self.durable_dirty = false;
        self.free_entry = NIL;
        for i in (0..ENTRIES).rev() {
            self.entries[i] = Entry { next: self.free_entry, ..ENTRY };
            self.free_entry = i as u32;
        }
        self.free_unacked = NIL;
        for i in (0..UNACKED).rev() {
            self.unacked[i] = Unacked { next: self.free_unacked, ..UNACK };
            self.free_unacked = i as u32;
        }
        self.entries_used = 0;
        self.unacked_used = 0;
        for (i, (n, k)) in BUILTIN.iter().enumerate() {
            self.exchanges[i] = Exchange { used: true, builtin: true, durable: true, kind: *k, name: Name::new(n).unwrap() };
        }
    }

    /// Whether the persistent state changed since the last call.
    pub fn take_durable_dirty(&mut self) -> bool {
        core::mem::replace(&mut self.durable_dirty, false)
    }

    // ---- Counting --------------------------------------------------------

    /// Messages waiting in queues (entries), and delivered but not yet
    /// acknowledged.
    pub fn counts(&self) -> (u32, u32) {
        (self.entries_used, self.unacked_used)
    }

    /// Messages the broker holds (with a reference count above zero).
    pub fn messages(&self) -> usize {
        self.refs.iter().filter(|&&r| r > 0).count()
    }

    pub fn queue_count(&self) -> usize {
        self.queues.iter().filter(|q| q.used).count()
    }

    pub fn consumer_count(&self) -> usize {
        self.consumers.iter().filter(|c| c.used).count()
    }

    // ---- Lookup ----------------------------------------------------------

    fn exchange(&self, name: &[u8]) -> Option<usize> {
        self.exchanges.iter().position(|e| e.used && e.name.as_bytes() == name)
    }

    fn queue(&self, name: &[u8]) -> Option<usize> {
        self.queues.iter().position(|q| q.used && q.name.as_bytes() == name)
    }

    /// The queue `name` if `owner` may use it: 404 if there is none, 405
    /// if it is another connection's exclusive queue.
    fn queue_for(&self, owner: Owner, name: &[u8]) -> Result<usize, u16> {
        let q = self.queue(name).ok_or(code::NOT_FOUND)?;
        match self.queues[q].owner {
            Some(o) if o != owner => Err(code::RESOURCE_LOCKED),
            _ => Ok(q),
        }
    }

    fn chan(&mut self, owner: Owner, channel: u16) -> Option<&mut Chan> {
        let c = self.chans.get_mut(owner as usize)?.get_mut((channel as usize).checked_sub(1)?)?;
        c.open.then_some(c)
    }

    fn consumers_of(&self, q: usize) -> u32 {
        self.consumers.iter().filter(|c| c.used && c.queue as usize == q).count() as u32
    }

    fn mark(&mut self, q: usize) {
        self.dirty[q / 64] |= 1 << (q % 64);
    }

    // ---- Channels --------------------------------------------------------

    /// `channel.open`: `channel` (1 to [`MAX_CHANNELS`]) of `owner` starts
    /// afresh. 504 if it is out of range or open already.
    pub fn open_channel(&mut self, owner: Owner, channel: u16) -> Result<(), u16> {
        let c = self.chans.get_mut(owner as usize).and_then(|o| o.get_mut((channel as usize).checked_sub(1)?)).ok_or(code::CHANNEL_ERROR)?;
        if c.open {
            return Err(code::CHANNEL_ERROR);
        }
        *c = Chan { open: true, ..CHAN };
        Ok(())
    }

    /// `basic.qos`: the credit of consumers started on this channel from
    /// now on (0: [`DEFAULT_PREFETCH`]).
    pub fn qos(&mut self, owner: Owner, channel: u16, prefetch: u16) -> Result<(), u16> {
        self.chan(owner, channel).ok_or(code::CHANNEL_ERROR)?.prefetch = prefetch;
        Ok(())
    }

    /// `channel.flow`: pause or resume deliveries on the channel.
    pub fn flow(&mut self, owner: Owner, channel: u16, active: bool, out: &mut impl Out) -> Result<(), u16> {
        self.chan(owner, channel).ok_or(code::CHANNEL_ERROR)?.paused = !active;
        if active {
            self.mark_consumed(owner, Some(channel));
            let _ = out;
        }
        Ok(())
    }

    /// Mark the queues that consumers of `owner` (on `channel`, or all)
    /// read from.
    fn mark_consumed(&mut self, owner: Owner, channel: Option<u16>) {
        for i in 0..MAX_CONSUMERS {
            let c = self.consumers[i];
            if c.used && c.owner == owner && channel.is_none_or(|ch| ch == c.channel) {
                self.mark(c.queue as usize);
            }
        }
    }

    /// `channel.close` (either side), or the channel's connection ended:
    /// its consumers end and its unacknowledged messages go back to their
    /// queues.
    pub fn close_channel(&mut self, owner: Owner, channel: u16, out: &mut impl Out) {
        if self.chan(owner, channel).is_none() {
            return;
        }
        for i in 0..MAX_CONSUMERS {
            let c = self.consumers[i];
            if c.used && c.owner == owner && c.channel == channel {
                self.end_consumer(i, out);
            }
        }
        self.requeue_where(owner, channel, |_| true, out);
        let c = &mut self.chans[owner as usize][channel as usize - 1];
        *c = CHAN;
    }

    /// The owner (a connection or session actor) is gone: every channel
    /// closes, and its exclusive queues are deleted.
    pub fn close_owner(&mut self, owner: Owner, out: &mut impl Out) {
        if owner as usize >= MAX_OWNERS {
            return;
        }
        for ch in 1..=MAX_CHANNELS as u16 {
            self.close_channel(owner, ch, out);
        }
        for q in 0..MAX_QUEUES {
            if self.queues[q].used && self.queues[q].owner == Some(owner) {
                self.delete_queue_at(q, out);
            }
        }
    }

    // ---- Exchanges -------------------------------------------------------

    /// `exchange.declare` (non-durable). 403 for a new `amq.` name, 406
    /// for one that exists with another type, 404 for a passive one that
    /// does not exist, 503 for an unknown type, 506 with no room.
    pub fn declare_exchange(&mut self, name: &[u8], kind: &[u8], passive: bool) -> Result<(), u16> {
        self.declare_exchange_with(name, kind, passive, false)
    }

    /// `exchange.declare`, with `durable`: the exchange survives a broker
    /// restart if `durable`.
    pub fn declare_exchange_with(&mut self, name: &[u8], kind: &[u8], passive: bool, durable: bool) -> Result<(), u16> {
        if let Some(e) = self.exchange(name) {
            if !passive && Kind::parse(kind) != Some(self.exchanges[e].kind) {
                return Err(code::PRECONDITION_FAILED);
            }
            return Ok(());
        }
        if passive {
            return Err(code::NOT_FOUND);
        }
        if name.is_empty() || name.starts_with(b"amq.") {
            return Err(code::ACCESS_REFUSED);
        }
        let kind = Kind::parse(kind).ok_or(code::COMMAND_INVALID)?;
        let slot = self.exchanges.iter().position(|e| !e.used).ok_or(code::RESOURCE_ERROR)?;
        self.exchanges[slot] = Exchange { used: true, builtin: false, durable, kind, name: Name::new(name).ok_or(code::SYNTAX_ERROR)? };
        if durable {
            self.durable_dirty = true;
        }
        Ok(())
    }

    /// `exchange.delete`, with its bindings. 404 if there is none, 403
    /// for a built-in one, 406 if `if_unused` and it has bindings.
    pub fn delete_exchange(&mut self, name: &[u8], if_unused: bool) -> Result<(), u16> {
        let e = self.exchange(name).ok_or(code::NOT_FOUND)?;
        if self.exchanges[e].builtin {
            return Err(code::ACCESS_REFUSED);
        }
        let bound = |b: &Binding| b.used && b.exchange as usize == e;
        if if_unused && self.bindings.iter().any(bound) {
            return Err(code::PRECONDITION_FAILED);
        }
        for b in self.bindings.iter_mut() {
            if b.used && b.exchange as usize == e {
                *b = BINDING;
            }
        }
        if self.exchanges[e].durable {
            self.durable_dirty = true;
        }
        self.exchanges[e] = EXCHANGE;
        Ok(())
    }

    // ---- Queues ----------------------------------------------------------

    /// `queue.declare` for `owner` (non-durable): the queue's name (made
    /// up for an empty one), its messages and its consumers. 404 for a
    /// passive one that does not exist, 405 for another owner's exclusive
    /// queue, 403 for a new `amq.` name, 506 with no room.
    pub fn declare_queue(&mut self, owner: Owner, name: &[u8], passive: bool, exclusive: bool, auto_delete: bool) -> Result<(Name, u32, u32), u16> {
        self.declare_queue_with(owner, name, passive, false, exclusive, auto_delete)
    }

    /// `queue.declare`, with `durable`: the queue, its bindings and its
    /// persistent messages survive a broker restart if `durable` (which
    /// cannot be exclusive or auto-delete).
    pub fn declare_queue_with(&mut self, owner: Owner, name: &[u8], passive: bool, durable: bool, exclusive: bool, auto_delete: bool) -> Result<(Name, u32, u32), u16> {
        if durable && (exclusive || auto_delete) {
            return Err(code::PRECONDITION_FAILED);
        }
        if !name.is_empty() {
            if let Some(q) = self.queue(name) {
                let q = self.queue_for(owner, name).map(|_| q)?;
                return Ok((self.queues[q].name, self.queues[q].len, self.consumers_of(q)));
            }
            if passive {
                return Err(code::NOT_FOUND);
            }
            if name.starts_with(b"amq.") {
                return Err(code::ACCESS_REFUSED);
            }
        } else if passive {
            return Err(code::NOT_FOUND);
        }
        let slot = self.queues.iter().position(|q| !q.used).ok_or(code::RESOURCE_ERROR)?;
        let n = if name.is_empty() {
            self.serial += 1;
            Name::numbered(b"amq.gen-", self.serial)
        } else {
            Name::new(name).ok_or(code::SYNTAX_ERROR)?
        };
        let gen = self.queues[slot].gen.wrapping_add(1);
        self.queues[slot] = Queue { used: true, gen, durable, owner: exclusive.then_some(owner), auto_delete, name: n, ..QUEUE };
        if durable {
            self.durable_dirty = true;
        }
        Ok((n, 0, 0))
    }

    /// `queue.bind`. 404 if the queue or exchange is missing; binding
    /// twice is binding once.
    pub fn bind(&mut self, owner: Owner, queue: &[u8], exchange: &[u8], key: &[u8]) -> Result<(), u16> {
        let q = self.queue_for(owner, queue)?;
        let e = self.exchange(exchange).ok_or(code::NOT_FOUND)?;
        if exchange.is_empty() {
            // The default exchange binds every queue by its name, and no
            // other way.
            return Err(code::ACCESS_REFUSED);
        }
        let key = Name::new(key).ok_or(code::SYNTAX_ERROR)?;
        if self.bindings.iter().any(|b| b.used && b.queue as usize == q && b.exchange as usize == e && b.key == key) {
            return Ok(());
        }
        let slot = self.bindings.iter().position(|b| !b.used).ok_or(code::RESOURCE_ERROR)?;
        self.bindings[slot] = Binding { used: true, exchange: e as u16, queue: q as u16, key };
        if self.queues[q].durable && self.exchanges[e].durable {
            self.durable_dirty = true;
        }
        Ok(())
    }

    /// `queue.unbind`. Unbinding what is not bound is fine.
    pub fn unbind(&mut self, owner: Owner, queue: &[u8], exchange: &[u8], key: &[u8]) -> Result<(), u16> {
        let q = self.queue_for(owner, queue)?;
        let e = self.exchange(exchange).ok_or(code::NOT_FOUND)?;
        let mut removed = false;
        for b in self.bindings.iter_mut() {
            if b.used && b.queue as usize == q && b.exchange as usize == e && b.key.as_bytes() == key {
                *b = BINDING;
                removed = true;
            }
        }
        if removed && self.queues[q].durable && self.exchanges[e].durable {
            self.durable_dirty = true;
        }
        Ok(())
    }

    /// `queue.purge`: drop the waiting messages; how many.
    pub fn purge(&mut self, owner: Owner, queue: &[u8], out: &mut impl Out) -> Result<u32, u16> {
        let q = self.queue_for(owner, queue)?;
        Ok(self.drain(q, out))
    }

    fn drain(&mut self, q: usize, out: &mut impl Out) -> u32 {
        let n = self.queues[q].len;
        while let Some((h, _, _)) = self.pop_entry(q) {
            self.unref(h, out);
        }
        if n > 0 && self.queues[q].durable {
            self.durable_dirty = true;
        }
        n
    }

    /// `queue.delete`: the messages it had. 406 if `if_unused` and it has
    /// consumers, or `if_empty` and it has messages.
    pub fn delete_queue(&mut self, owner: Owner, queue: &[u8], if_unused: bool, if_empty: bool, out: &mut impl Out) -> Result<u32, u16> {
        let q = self.queue_for(owner, queue)?;
        if (if_unused && self.consumers_of(q) > 0) || (if_empty && self.queues[q].len > 0) {
            return Err(code::PRECONDITION_FAILED);
        }
        Ok(self.delete_queue_at(q, out))
    }

    fn delete_queue_at(&mut self, q: usize, out: &mut impl Out) -> u32 {
        for (i, c) in self.consumers.iter_mut().enumerate() {
            if c.used && c.queue as usize == q {
                out.cancelled(c.owner, c.channel, i as u16);
                c.used = false;
            }
        }
        for b in self.bindings.iter_mut() {
            if b.used && b.queue as usize == q {
                *b = BINDING;
            }
        }
        let durable = self.queues[q].durable;
        let n = self.drain(q, out);
        let gen = self.queues[q].gen;
        self.queues[q] = Queue { gen, ..QUEUE };
        if durable {
            self.durable_dirty = true;
        }
        n
    }

    // ---- Consumers -------------------------------------------------------

    /// `basic.consume` on `channel` of `owner`: the consumer's index (for
    /// deliveries) and its tag (made up for an empty one). 530 for a tag
    /// the channel already uses, 403 if the queue has an exclusive
    /// consumer or this one wants to be exclusive and it has others.
    pub fn consume(&mut self, owner: Owner, channel: u16, queue: &[u8], tag: &[u8], exclusive: bool) -> Result<(u16, Name), u16> {
        let prefetch = self.chan(owner, channel).ok_or(code::CHANNEL_ERROR)?.prefetch;
        let q = self.queue_for(owner, queue)?;
        let tag = if tag.is_empty() {
            self.serial += 1;
            Name::numbered(b"amq.ctag-", self.serial)
        } else {
            Name::new(tag).ok_or(code::SYNTAX_ERROR)?
        };
        if self.consumers.iter().any(|c| c.used && c.owner == owner && c.channel == channel && c.tag == tag) {
            return Err(code::NOT_ALLOWED);
        }
        let others = self.consumers.iter().filter(|c| c.used && c.queue as usize == q);
        if others.clone().any(|c| c.exclusive) || (exclusive && others.count() > 0) {
            return Err(code::ACCESS_REFUSED);
        }
        let slot = self.consumers.iter().position(|c| !c.used).ok_or(code::RESOURCE_ERROR)?;
        let gen = self.consumers[slot].gen.wrapping_add(1);
        let credit = if prefetch == 0 { DEFAULT_PREFETCH } else { prefetch };
        self.consumers[slot] = Consumer { used: true, gen, owner, channel, queue: q as u16, exclusive, credit, tag };
        self.queues[q].had_consumer = true;
        self.mark(q);
        Ok((slot as u16, tag))
    }

    /// `basic.cancel`: the consumer's index, or `None` if the channel has
    /// no consumer with this tag (which is not an error).
    pub fn cancel(&mut self, owner: Owner, channel: u16, tag: &[u8], out: &mut impl Out) -> Option<u16> {
        let i = self.consumers.iter().position(|c| c.used && c.owner == owner && c.channel == channel && c.tag.as_bytes() == tag)?;
        self.end_consumer(i, out);
        Some(i as u16)
    }

    /// The consumer's tag, for its owner.
    pub fn consumer_tag(&self, consumer: u16) -> Option<&[u8]> {
        self.consumers.get(consumer as usize).filter(|c| c.used).map(|c| c.tag.as_bytes())
    }

    fn end_consumer(&mut self, i: usize, out: &mut impl Out) {
        let q = self.consumers[i].queue as usize;
        self.consumers[i].used = false;
        // An auto-delete queue goes with its last consumer.
        if self.queues[q].used && self.queues[q].auto_delete && self.queues[q].had_consumer && self.consumers_of(q) == 0 {
            self.delete_queue_at(q, out);
        }
    }

    // ---- Messages --------------------------------------------------------

    fn unref(&mut self, h: Handle, out: &mut impl Out) {
        let r = &mut self.refs[h.chunk()];
        *r = r.saturating_sub(1);
        if *r == 0 {
            out.free(h);
        }
    }

    fn take_entry(&mut self) -> Option<u32> {
        let e = self.free_entry;
        if e == NIL {
            return None;
        }
        self.free_entry = self.entries[e as usize].next;
        self.entries_used += 1;
        Some(e)
    }

    pub(crate) fn push_entry(&mut self, q: usize, h: Handle, redelivered: bool, persistent: bool) {
        let Some(e) = self.take_entry() else { return };
        self.entries[e as usize] = Entry { handle: h, next: NIL, redelivered, persistent };
        let qu = &mut self.queues[q];
        if qu.tail == NIL {
            qu.head = e;
        } else {
            self.entries[qu.tail as usize].next = e;
        }
        qu.tail = e;
        qu.len += 1;
    }

    /// Put a message back near the head of `q`: after the one put back
    /// before it in the same operation (`cursor`), so order is kept.
    fn requeue_entry(&mut self, q: usize, h: Handle, redelivered: bool, persistent: bool) -> bool {
        let Some(e) = self.take_entry() else { return false };
        let after = self.cursor[q];
        let qu = &mut self.queues[q];
        let next = if after == NIL { qu.head } else { self.entries[after as usize].next };
        self.entries[e as usize] = Entry { handle: h, next, redelivered, persistent };
        if after == NIL {
            qu.head = e;
        } else {
            self.entries[after as usize].next = e;
        }
        if next == NIL {
            qu.tail = e;
        }
        qu.len += 1;
        self.cursor[q] = e;
        self.mark(q);
        true
    }

    fn pop_entry(&mut self, q: usize) -> Option<(Handle, bool, bool)> {
        let qu = &mut self.queues[q];
        let e = qu.head;
        if e == NIL {
            return None;
        }
        let en = self.entries[e as usize];
        qu.head = en.next;
        if qu.head == NIL {
            qu.tail = NIL;
        }
        qu.len -= 1;
        if self.cursor[q] == e {
            self.cursor[q] = NIL;
        }
        self.entries[e as usize].next = self.free_entry;
        self.free_entry = e;
        self.entries_used -= 1;
        Some((en.handle, en.redelivered, en.persistent))
    }

    /// `basic.publish` of the stored message `h` to `exchange` with
    /// `key`: how many queues took it. With none, the broker keeps no
    /// reference: the caller frees it (or returns it, `mandatory`).
    pub fn publish(&mut self, exchange: &[u8], key: &[u8], h: Handle) -> Result<u32, PublishError> {
        self.publish_with(exchange, key, h, false).map(|o| o.0)
    }

    /// [`publish`](Self::publish), with `persistent` (delivery mode 2).
    /// Returns how many queues took it and whether any was durable (so a
    /// snapshot is needed).
    pub fn publish_with(&mut self, exchange: &[u8], key: &[u8], h: Handle, persistent: bool) -> Result<(u32, bool), PublishError> {
        let e = self.exchange(exchange).ok_or(PublishError::Code(code::NOT_FOUND))?;
        let mut hit = [0u64; MAX_QUEUES / 64];
        if exchange.is_empty() {
            if let Some(q) = self.queue(key) {
                hit[q / 64] |= 1 << (q % 64);
            }
        } else {
            let kind = self.exchanges[e].kind;
            for b in self.bindings.iter().filter(|b| b.used && b.exchange as usize == e) {
                let ok = match kind {
                    Kind::Direct => b.key.as_bytes() == key,
                    Kind::Fanout => true,
                    Kind::Topic => topic::matches(b.key.as_bytes(), key),
                };
                if ok {
                    hit[b.queue as usize / 64] |= 1 << (b.queue % 64);
                }
            }
        }
        let n: u32 = hit.iter().map(|w| w.count_ones()).sum();
        if n == 0 {
            return Ok((0, false));
        }
        if self.entries_used + n > ENTRIES as u32 {
            return Err(PublishError::Full);
        }
        self.refs[h.chunk()] = n as u16;
        let mut durable = false;
        for q in 0..MAX_QUEUES {
            if hit[q / 64] & 1 << (q % 64) != 0 {
                self.push_entry(q, h, false, persistent);
                self.mark(q);
                if persistent && self.queues[q].durable {
                    durable = true;
                }
            }
        }
        if durable {
            self.durable_dirty = true;
        }
        Ok((n, durable))
    }

    fn take_unacked(&mut self, owner: Owner, channel: u16, u: Unacked) -> Option<u64> {
        let i = self.free_unacked;
        if i == NIL {
            return None;
        }
        self.free_unacked = self.unacked[i as usize].next;
        self.unacked_used += 1;
        let c = &mut self.chans[owner as usize][channel as usize - 1];
        let tag = c.next_tag;
        c.next_tag += 1;
        self.unacked[i as usize] = Unacked { tag, next: NIL, ..u };
        if c.tail == NIL {
            c.head = i;
        } else {
            self.unacked[c.tail as usize].next = i;
        }
        c.tail = i;
        Some(tag)
    }

    /// `basic.get` from `queue`: the message and its delivery tag, or
    /// `None` if the queue is empty. Every message got is
    /// unacknowledged until acknowledged: with `no_ack` the caller
    /// acknowledges it itself once it is written.
    pub fn get(&mut self, owner: Owner, channel: u16, queue: &[u8]) -> Result<Option<Got>, u16> {
        self.chan(owner, channel).ok_or(code::CHANNEL_ERROR)?;
        let q = self.queue_for(owner, queue)?;
        if self.free_unacked == NIL {
            // Nothing can be handed out until something is acknowledged.
            return Ok(None);
        }
        let Some((handle, redelivered, persistent)) = self.pop_entry(q) else { return Ok(None) };
        let gen = self.queues[q].gen;
        if persistent && self.queues[q].durable {
            self.durable_dirty = true;
        }
        let u = Unacked { handle, next: NIL, tag: 0, queue: q as u16, queue_gen: gen, consumer: NO_CONSUMER, consumer_gen: 0, persistent };
        let tag = self.take_unacked(owner, channel, u).expect("checked above");
        Ok(Some(Got { tag, handle, redelivered, remaining: self.queues[q].len }))
    }

    /// Deliver what can be delivered, at most `budget` messages: whether
    /// there may be more (call again, after a `#more` to yourself).
    pub fn pump(&mut self, budget: usize, out: &mut impl Out) -> bool {
        for w in 0..self.dirty.len() {
            self.dirty[w] |= core::mem::take(&mut self.retry[w]);
        }
        let mut left = budget;
        for w in 0..self.dirty.len() {
            while self.dirty[w] != 0 {
                let q = w * 64 + self.dirty[w].trailing_zeros() as usize;
                if left == 0 {
                    return true;
                }
                left -= self.pump_queue(q, left, out);
                if left == 0 && self.dirty[w] & 1 << (q % 64) != 0 {
                    return true;
                }
            }
        }
        false
    }

    /// Deliver from `q` while it has messages and a consumer has credit:
    /// how many went. Clears `q`'s dirty bit when it can do no more now.
    fn pump_queue(&mut self, q: usize, budget: usize, out: &mut impl Out) -> usize {
        let mut sent = 0;
        while sent < budget {
            if !self.queues[q].used || self.queues[q].len == 0 || self.free_unacked == NIL {
                break;
            }
            let Some(ci) = self.next_consumer(q) else { break };
            let c = self.consumers[ci];
            let (handle, redelivered, persistent) = self.pop_entry(q).expect("len > 0");
            let u = Unacked { handle, next: NIL, tag: 0, queue: q as u16, queue_gen: self.queues[q].gen, consumer: ci as u16, consumer_gen: c.gen, persistent };
            let tag = self.take_unacked(c.owner, c.channel, u).expect("checked above");
            if !out.deliver(c.owner, c.channel, ci as u16, tag, handle, redelivered) {
                // Its owner cannot take it now: undo, and try later.
                self.untake_last(c.owner, c.channel);
                self.cursor[q] = NIL;
                self.requeue_entry(q, handle, redelivered, persistent);
                self.cursor[q] = NIL;
                self.dirty[q / 64] &= !(1 << (q % 64));
                self.retry[q / 64] |= 1 << (q % 64);
                return sent;
            }
            if persistent && self.queues[q].durable {
                self.durable_dirty = true;
            }
            self.consumers[ci].credit -= 1;
            self.queues[q].rr = ci as u16 + 1;
            sent += 1;
        }
        if sent < budget {
            self.dirty[q / 64] &= !(1 << (q % 64));
        }
        sent
    }

    /// The next consumer of `q` with credit, round robin.
    fn next_consumer(&self, q: usize) -> Option<usize> {
        let start = self.queues[q].rr as usize;
        (0..MAX_CONSUMERS).map(|k| (start + k) % MAX_CONSUMERS).find(|&i| {
            let c = &self.consumers[i];
            c.used && c.queue as usize == q && c.credit > 0 && !self.chans[c.owner as usize][c.channel as usize - 1].paused
        })
    }

    /// Undo the last `take_unacked` on this channel (its tag too).
    fn untake_last(&mut self, owner: Owner, channel: u16) {
        let c = self.chans[owner as usize][channel as usize - 1];
        let last = c.tail;
        // Find the one before it.
        let mut prev = NIL;
        let mut i = c.head;
        while i != last {
            prev = i;
            i = self.unacked[i as usize].next;
        }
        let ch = &mut self.chans[owner as usize][channel as usize - 1];
        if prev == NIL {
            ch.head = NIL;
        } else {
            self.unacked[prev as usize].next = NIL;
        }
        ch.tail = prev;
        ch.next_tag -= 1;
        self.unacked[last as usize].next = self.free_unacked;
        self.free_unacked = last;
        self.unacked_used -= 1;
    }

    /// `basic.ack`: done with the delivery `tag` (and, with `multiple`,
    /// every earlier one; tag 0 with `multiple` is all). 406 for a tag
    /// that was never delivered on this channel or is already done.
    pub fn ack(&mut self, owner: Owner, channel: u16, tag: u64, multiple: bool, out: &mut impl Out) -> Result<(), u16> {
        self.settle(owner, channel, tag, multiple, false, out)
    }

    /// `basic.nack` (and `basic.reject`, which is not `multiple`): give
    /// the deliveries back to their queues (`requeue`) or drop them.
    pub fn nack(&mut self, owner: Owner, channel: u16, tag: u64, multiple: bool, requeue: bool, out: &mut impl Out) -> Result<(), u16> {
        self.settle(owner, channel, tag, multiple, requeue, out)
    }

    /// `basic.recover`: every unacknowledged delivery of the channel goes
    /// back to its queue.
    pub fn recover(&mut self, owner: Owner, channel: u16, out: &mut impl Out) -> Result<(), u16> {
        self.chan(owner, channel).ok_or(code::CHANNEL_ERROR)?;
        self.requeue_where(owner, channel, |_| true, out);
        Ok(())
    }

    fn settle(&mut self, owner: Owner, channel: u16, tag: u64, multiple: bool, requeue: bool, out: &mut impl Out) -> Result<(), u16> {
        let c = *self.chan(owner, channel).ok_or(code::CHANNEL_ERROR)?;
        if tag >= c.next_tag || (tag == 0 && !multiple) {
            return Err(code::PRECONDITION_FAILED);
        }
        let all = multiple && tag == 0;
        if !multiple {
            // The one tag must still be outstanding.
            let mut i = c.head;
            while i != NIL && self.unacked[i as usize].tag != tag {
                i = self.unacked[i as usize].next;
            }
            if i == NIL {
                return Err(code::PRECONDITION_FAILED);
            }
        }
        let pick = |t: u64| all || (multiple && t <= tag) || t == tag;
        if requeue {
            self.requeue_where(owner, channel, pick, out);
        } else {
            self.remove_where(owner, channel, pick, out);
        }
        Ok(())
    }

    /// Take the channel's unacknowledged deliveries whose tag `pick`s
    /// out of its list, calling `f` with each, oldest first.
    fn take_where(&mut self, owner: Owner, channel: u16, pick: impl Fn(u64) -> bool, mut f: impl FnMut(&mut Self, Unacked)) {
        let mut prev = NIL;
        let mut i = self.chans[owner as usize][channel as usize - 1].head;
        while i != NIL {
            let u = self.unacked[i as usize];
            let next = u.next;
            if pick(u.tag) {
                let ch = &mut self.chans[owner as usize][channel as usize - 1];
                if prev == NIL {
                    ch.head = next;
                } else {
                    self.unacked[prev as usize].next = next;
                }
                if ch.tail == i {
                    ch.tail = prev;
                }
                self.unacked[i as usize].next = self.free_unacked;
                self.free_unacked = i;
                self.unacked_used -= 1;
                f(self, u);
            } else {
                prev = i;
            }
            i = next;
        }
    }

    /// Give a delivery's credit back to its consumer, if it still exists.
    fn give_credit(&mut self, u: &Unacked) {
        if let Some(c) = self.consumers.get_mut(u.consumer as usize) {
            if c.used && c.gen == u.consumer_gen {
                c.credit += 1;
                let q = c.queue as usize;
                self.mark(q);
            }
        }
    }

    fn remove_where(&mut self, owner: Owner, channel: u16, pick: impl Fn(u64) -> bool, out: &mut impl Out) {
        self.take_where(owner, channel, pick, |b, u| {
            b.give_credit(&u);
            let q = u.queue as usize;
            if u.persistent && b.queues[q].used && b.queues[q].durable && b.queues[q].gen == u.queue_gen {
                b.durable_dirty = true;
            }
            b.unref(u.handle, out);
        });
    }

    fn requeue_where(&mut self, owner: Owner, channel: u16, pick: impl Fn(u64) -> bool, out: &mut impl Out) {
        self.cursor = [NIL; MAX_QUEUES];
        self.take_where(owner, channel, pick, |b, u| {
            b.give_credit(&u);
            let q = u.queue as usize;
            let alive = b.queues[q].used && b.queues[q].gen == u.queue_gen;
            if alive && b.queues[q].durable && u.persistent {
                b.durable_dirty = true;
            }
            if !(alive && b.requeue_entry(q, u.handle, true, u.persistent)) {
                b.unref(u.handle, out);
            }
        });
        self.cursor = [NIL; MAX_QUEUES];
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::boxed::Box;
    use std::collections::{BTreeMap, BTreeSet};
    use std::vec::Vec;

    /// Records what the broker asks for; can refuse deliveries.
    #[derive(Default)]
    struct Rec {
        delivered: Vec<(Owner, u16, u16, u64, Handle, bool)>,
        freed: Vec<Handle>,
        cancelled: Vec<(Owner, u16, u16)>,
        refuse: bool,
    }

    impl Out for Rec {
        fn deliver(&mut self, owner: Owner, channel: u16, consumer: u16, tag: u64, handle: Handle, redelivered: bool) -> bool {
            if self.refuse {
                return false;
            }
            self.delivered.push((owner, channel, consumer, tag, handle, redelivered));
            true
        }
        fn free(&mut self, handle: Handle) {
            self.freed.push(handle);
        }
        fn cancelled(&mut self, owner: Owner, channel: u16, consumer: u16) {
            self.cancelled.push((owner, channel, consumer));
        }
    }

    fn broker() -> Box<Broker<1024>> {
        // Too big for the test thread's stack: build it in place.
        let mut b: Box<Broker<1024>> = unsafe {
            let layout = std::alloc::Layout::new::<Broker<1024>>();
            let p = std::alloc::alloc_zeroed(layout) as *mut Broker<1024>;
            Box::from_raw(p)
        };
        b.init();
        b
    }

    fn h(i: u32) -> Handle {
        Handle(i)
    }

    #[test]
    fn clear_frees_every_message() {
        let mut b = broker();
        let mut out = Rec::default();
        b.declare_queue(0, b"q", false, false, false).unwrap();
        b.open_channel(1, 1).unwrap();
        b.qos(1, 1, 1).unwrap();
        b.consume(1, 1, b"q", b"c", false).unwrap();
        for i in 10..13 {
            b.publish(b"", b"q", h(i)).unwrap();
        }
        b.pump(64, &mut out);
        assert_eq!(out.delivered.len(), 1);
        out.freed.clear();
        b.clear(&mut out);
        assert_eq!(out.freed.iter().copied().collect::<BTreeSet<_>>(), [h(10), h(11), h(12)].into());
        assert_eq!(out.freed.len(), 3);
        assert_eq!(b.counts(), (0, 0));
        assert_eq!(b.messages(), 0);
        assert_eq!(b.queue_count(), 0);
        assert_eq!(b.consumer_count(), 0);
    }

    #[test]
    fn work_queue_round_robin_with_prefetch() {
        let mut b = broker();
        let mut out = Rec::default();
        let (q, _, _) = b.declare_queue(0, b"work", false, false, false).unwrap();
        assert_eq!(q.as_bytes(), b"work");
        for (o, ch) in [(1, 1), (2, 1)] {
            b.open_channel(o, ch).unwrap();
            b.qos(o, ch, 1).unwrap();
            b.consume(o, ch, b"work", b"c", false).unwrap();
        }
        for i in 0..10 {
            assert_eq!(b.publish(b"", b"work", h(i)), Ok(1));
        }
        assert!(!b.pump(64, &mut out));
        // Prefetch 1: one each.
        assert_eq!(out.delivered.len(), 2);
        assert_ne!(out.delivered[0].0, out.delivered[1].0);
        // Ack owner 1's: it gets the next.
        let (o, ch, _, tag, _, _) = out.delivered[0];
        b.ack(o, ch, tag, false, &mut out).unwrap();
        assert_eq!(out.freed, [h(0)]);
        b.pump(64, &mut out);
        assert_eq!(out.delivered.len(), 3);
        assert_eq!(out.delivered[2].0, o);
        assert_eq!(out.delivered[2].4, h(2));
        // Unknown and repeated tags are refused.
        assert_eq!(b.ack(o, ch, tag, false, &mut out), Err(code::PRECONDITION_FAILED));
        assert_eq!(b.ack(o, ch, 99, false, &mut out), Err(code::PRECONDITION_FAILED));
    }

    #[test]
    fn fanout_and_topic_count_references() {
        let mut b = broker();
        let mut out = Rec::default();
        b.declare_exchange(b"logs", b"fanout", false).unwrap();
        for q in [&b"a"[..], b"b", b"c"] {
            b.declare_queue(0, q, false, false, false).unwrap();
            b.bind(0, q, b"logs", b"").unwrap();
        }
        // Bound twice: still one copy.
        b.bind(0, b"a", b"amq.topic", b"x.*").unwrap();
        b.bind(0, b"a", b"amq.topic", b"#").unwrap();
        assert_eq!(b.publish(b"logs", b"", h(1)), Ok(3));
        assert_eq!(b.publish(b"amq.topic", b"x.y", h(2)), Ok(1));
        assert_eq!(b.publish(b"amq.topic", b"", h(3)), Ok(1));
        assert_eq!(b.publish(b"amq.direct", b"x", h(4)), Ok(0));
        assert_eq!(b.publish(b"nope", b"x", h(5)), Err(PublishError::Code(code::NOT_FOUND)));
        assert_eq!(b.messages(), 3);
        // Purging two of the three copies keeps the message.
        assert_eq!(b.purge(0, b"b", &mut out), Ok(1));
        assert_eq!(b.purge(0, b"c", &mut out), Ok(1));
        assert!(out.freed.is_empty());
        assert_eq!(b.delete_queue(0, b"a", false, false, &mut out), Ok(3));
        assert_eq!(out.freed.iter().copied().collect::<BTreeSet<_>>(), [h(1), h(2), h(3)].into());
        assert_eq!(b.counts(), (0, 0));
    }

    #[test]
    fn requeue_keeps_order_and_marks_redelivered() {
        let mut b = broker();
        let mut out = Rec::default();
        b.declare_queue(0, b"q", false, false, false).unwrap();
        b.open_channel(1, 1).unwrap();
        for i in 0..5 {
            b.publish(b"", b"q", h(i)).unwrap();
        }
        let (c, _) = b.consume(1, 1, b"q", b"", false).unwrap();
        b.pump(64, &mut out);
        assert_eq!(out.delivered.len(), 5);
        // Nack 2..4 with requeue (multiple up to tag 4 except 1, acked).
        b.ack(1, 1, 1, false, &mut out).unwrap();
        b.cancel(1, 1, b.consumer_tag(c).unwrap().to_vec().as_slice(), &mut out).unwrap();
        b.nack(1, 1, 4, true, true, &mut out).unwrap();
        // 5 is still out; 2, 3, 4 back at the head in order.
        let mut got = Vec::new();
        while let Some(g) = b.get(1, 1, b"q").unwrap() {
            got.push((g.handle, g.redelivered));
        }
        assert_eq!(got, [(h(1), true), (h(2), true), (h(3), true)]);
        // Closing the channel puts back 5 and the three got, in the
        // order they were delivered (tag order).
        b.close_channel(1, 1, &mut out);
        b.open_channel(1, 1).unwrap();
        let mut got = Vec::new();
        while let Some(g) = b.get(1, 1, b"q").unwrap() {
            got.push(g.handle);
        }
        assert_eq!(got, [h(4), h(1), h(2), h(3)]);
        assert_eq!(out.freed, [h(0)]);
    }

    #[test]
    fn a_lost_owner_gives_everything_back() {
        let mut b = broker();
        let mut out = Rec::default();
        b.declare_queue(0, b"shared", false, false, false).unwrap();
        b.declare_queue(1, b"mine", false, true, false).unwrap();
        assert_eq!(b.declare_queue(2, b"mine", false, false, false).err(), Some(code::RESOURCE_LOCKED));
        assert_eq!(b.bind(2, b"mine", b"amq.fanout", b"").err(), Some(code::RESOURCE_LOCKED));
        b.publish(b"", b"mine", h(9)).unwrap();
        b.open_channel(1, 3).unwrap();
        b.consume(1, 3, b"shared", b"t", false).unwrap();
        for i in 0..3 {
            b.publish(b"", b"shared", h(i)).unwrap();
        }
        b.pump(64, &mut out);
        assert_eq!(b.counts(), (1, 3));
        b.close_owner(1, &mut out);
        // Exclusive queue gone with its message; the shared one has its
        // three back.
        assert_eq!(out.freed, [h(9)]);
        assert_eq!(b.queue_count(), 1);
        assert_eq!(b.counts(), (3, 0));
        assert_eq!(b.consumer_count(), 0);
    }

    #[test]
    fn auto_delete_and_cancel_notices() {
        let mut b = broker();
        let mut out = Rec::default();
        let (n, _, _) = b.declare_queue(5, b"", false, true, true).unwrap();
        assert_eq!(n.as_bytes(), b"amq.gen-1");
        b.open_channel(5, 1).unwrap();
        let (c, tag) = b.consume(5, 1, n.as_bytes(), b"", false).unwrap();
        assert_eq!(tag.as_bytes(), b"amq.ctag-2");
        assert_eq!(b.consume(5, 1, n.as_bytes(), tag.as_bytes(), false).err(), Some(code::NOT_ALLOWED));
        assert_eq!(b.cancel(5, 1, tag.as_bytes(), &mut out), Some(c));
        assert_eq!(b.queue_count(), 0, "auto-delete went with its last consumer");
        // A deleted queue cancels its consumers.
        b.declare_queue(0, b"x", false, false, false).unwrap();
        let (c2, _) = b.consume(5, 1, b"x", b"k", false).unwrap();
        b.delete_queue(0, b"x", false, false, &mut out).unwrap();
        assert_eq!(out.cancelled, [(5, 1, c2)]);
    }

    #[test]
    fn refused_deliveries_wait_and_flow_pauses() {
        let mut b = broker();
        let mut out = Rec { refuse: true, ..Default::default() };
        b.declare_queue(0, b"q", false, false, false).unwrap();
        b.open_channel(1, 1).unwrap();
        b.consume(1, 1, b"q", b"c", false).unwrap();
        b.publish(b"", b"q", h(1)).unwrap();
        b.publish(b"", b"q", h(2)).unwrap();
        b.pump(64, &mut out);
        assert_eq!(b.counts(), (2, 0));
        out.refuse = false;
        b.flow(1, 1, false, &mut out).unwrap();
        // Something else marks the queue dirty again.
        b.publish(b"", b"q", h(3)).unwrap();
        b.pump(64, &mut out);
        assert!(out.delivered.is_empty(), "paused");
        b.flow(1, 1, true, &mut out).unwrap();
        b.pump(64, &mut out);
        let got: Vec<_> = out.delivered.iter().map(|d| (d.3, d.4, d.5)).collect();
        assert_eq!(got, [(1, h(1), false), (2, h(2), false), (3, h(3), false)]);
    }

    #[test]
    fn exchanges_are_checked() {
        let mut b = broker();
        assert_eq!(b.declare_exchange(b"amq.mine", b"direct", false), Err(code::ACCESS_REFUSED));
        assert_eq!(b.declare_exchange(b"x", b"headers", false), Err(code::COMMAND_INVALID));
        assert_eq!(b.declare_exchange(b"x", b"topic", true), Err(code::NOT_FOUND));
        b.declare_exchange(b"x", b"topic", false).unwrap();
        assert_eq!(b.declare_exchange(b"x", b"direct", false), Err(code::PRECONDITION_FAILED));
        assert_eq!(b.declare_exchange(b"x", b"", true), Ok(()));
        assert_eq!(b.declare_exchange(b"amq.topic", b"topic", false), Ok(()));
        b.declare_queue(0, b"q", false, false, false).unwrap();
        b.bind(0, b"q", b"x", b"a.#").unwrap();
        assert_eq!(b.bind(0, b"q", b"", b"q"), Err(code::ACCESS_REFUSED));
        assert_eq!(b.delete_exchange(b"x", true), Err(code::PRECONDITION_FAILED));
        assert_eq!(b.delete_exchange(b"amq.topic", false), Err(code::ACCESS_REFUSED));
        b.delete_exchange(b"x", false).unwrap();
        assert_eq!(b.publish(b"x", b"a", h(0)), Err(PublishError::Code(code::NOT_FOUND)));
        assert_eq!(b.declare_queue(0, b"amq.q", false, false, false).err(), Some(code::ACCESS_REFUSED));
    }

    /// A scripted run of every operation, with random choices: each
    /// message published is, at the end, delivered and acknowledged
    /// exactly once or still queued, and nothing is freed twice.
    #[test]
    fn model_every_message_once() {
        let mut b = broker();
        let mut out = Rec::default();
        let mut seed = 0x1234_5678_9abc_def0u64;
        let mut rnd = |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        for q in [&b"q0"[..], b"q1"] {
            b.declare_queue(0, q, false, false, false).unwrap();
            b.bind(0, q, b"amq.fanout", b"").unwrap();
        }
        let mut next = 0u32;
        let mut live: BTreeMap<Handle, u32> = BTreeMap::new();
        // Outstanding deliveries per (owner, channel).
        let mut outstanding: BTreeMap<(Owner, u16), Vec<(u64, Handle)>> = BTreeMap::new();
        let mut consumed: BTreeMap<Handle, u32> = BTreeMap::new();
        let mut open: BTreeSet<(Owner, u16)> = BTreeSet::new();
        for step in 0..20000 {
            let (o, ch) = (1 + rnd(3) as Owner, 1 + rnd(2) as u16);
            match rnd(10) {
                0..=2 => {
                    if next < 1000 {
                        let hh = h(next);
                        next += 1;
                        let ex: &[u8] = if rnd(2) == 0 { b"amq.fanout" } else { b"" };
                        let n = b.publish(ex, b"q0", hh).unwrap();
                        live.insert(hh, n);
                    }
                }
                3 => {
                    if open.insert((o, ch)) {
                        b.open_channel(o, ch).unwrap();
                        b.qos(o, ch, 1 + rnd(4) as u16).unwrap();
                        let q: &[u8] = if rnd(2) == 0 { b"q0" } else { b"q1" };
                        b.consume(o, ch, q, b"c", false).unwrap();
                    }
                }
                4 => {
                    if open.remove(&(o, ch)) {
                        b.close_channel(o, ch, &mut out);
                        outstanding.remove(&(o, ch));
                    }
                }
                5..=7 => {
                    if let Some(v) = outstanding.get_mut(&(o, ch)) {
                        if !v.is_empty() {
                            let k = rnd(v.len() as u64) as usize;
                            let (tag, hh) = v.remove(k);
                            if rnd(4) == 0 {
                                b.nack(o, ch, tag, false, true, &mut out).unwrap();
                            } else {
                                b.ack(o, ch, tag, false, &mut out).unwrap();
                                *consumed.entry(hh).or_default() += 1;
                            }
                        }
                    }
                }
                8 => {
                    if open.contains(&(o, ch)) && rnd(5) == 0 {
                        b.recover(o, ch, &mut out).unwrap();
                        outstanding.remove(&(o, ch));
                    }
                }
                _ => {
                    b.pump(1 + rnd(8) as usize, &mut out);
                }
            }
            for d in out.delivered.drain(..) {
                outstanding.entry((d.0, d.1)).or_default().push((d.3, d.4));
            }
            let _ = step;
        }
        // Drain: everyone acknowledges everything until nothing is left.
        for (o, ch) in open.iter().copied().collect::<Vec<_>>() {
            let _ = (o, ch);
        }
        for _ in 0..100000 {
            b.pump(64, &mut out);
            for d in out.delivered.drain(..) {
                outstanding.entry((d.0, d.1)).or_default().push((d.3, d.4));
            }
            let mut any = false;
            for (&(o, ch), v) in outstanding.iter_mut() {
                for (tag, hh) in v.drain(..) {
                    b.ack(o, ch, tag, false, &mut out).unwrap();
                    *consumed.entry(hh).or_default() += 1;
                    any = true;
                }
            }
            if !any && b.counts().1 == 0 {
                break;
            }
        }
        // Whatever is left waits in a queue with no consumer (q1 if
        // nobody consumes it): purge it and count.
        let (waiting, unacked) = b.counts();
        assert_eq!(unacked, 0);
        let mut purged = 0;
        for q in [&b"q0"[..], b"q1"] {
            purged += b.purge(0, q, &mut out).unwrap();
        }
        assert_eq!(purged, waiting);
        // Every message: freed exactly once, consumed no more often than
        // the queues it went to.
        let freed: BTreeMap<Handle, usize> = out.freed.iter().fold(BTreeMap::new(), |mut m, h| {
            *m.entry(*h).or_default() += 1;
            m
        });
        for (hh, n) in &live {
            let f = freed.get(hh).copied().unwrap_or(0);
            if *n == 0 {
                assert_eq!(f, 0, "{hh:?} unrouted: the caller frees it");
            } else {
                assert_eq!(f, 1, "{hh:?} freed {f} times");
            }
            assert!(consumed.get(hh).copied().unwrap_or(0) <= *n);
        }
        assert_eq!(b.messages(), 0);
        assert_eq!(b.counts(), (0, 0));
    }
}
