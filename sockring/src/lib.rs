//! Socket rings: shared memory between a TCP shard and a server
//! (web server design, step 3).
//!
//! A ring is one buffer capability (design review 2, change K) that the
//! server allocates and shares with the stack. It holds, at fixed offsets:
//!
//! | Region            | Size            | Written by | Holds                          |
//! |-------------------|-----------------|------------|--------------------------------|
//! | header            | 4 KiB           | both       | queue indices, wake-up flags   |
//! | submission queue  | 2,048 × 32 B    | server     | write, consumed, close         |
//! | completion queue  | 2,048 × 32 B    | stack      | accepted, data, sent, closed   |
//! | receive arena     | 960 × 2 KiB     | stack      | received bytes                 |
//! | transmit arena    | 960 × 2 KiB     | server     | bytes to send                  |
//!
//! Each queue has one producer and one consumer. A consumer that finds
//! its queue empty arms it ([`Consumer::arm`]); a producer that has added
//! entries and finds it armed disarms it and sends the consumer one wake-up
//! message ([`Producer::wake_needed`]). So at most one wake-up per queue
//! is ever in flight, however much traffic there is.
//!
//! Who owns which chunk: the stack hands out pieces of receive chunks in
//! `DATA` (small pieces of several connections share a chunk) and gets
//! each back in `CONSUMED`. The server fills transmit chunks and
//! names them in `WRITE`; the stack copies the bytes before it takes the
//! entry ([`Consumer::peek`], then [`Consumer::advance`]), so a chunk is
//! the server's again once the stack's consumer index has passed it. Neither side keeps its free list in shared memory.
//!
//! The memory is shared with the other side, which may be buggy: a reader
//! copies each entry out once ([`Consumer::pop`]) and checks every index
//! and length before using it.
#![cfg_attr(not(any(test, loom)), no_std)]

mod sync;

use core::sync::atomic::Ordering::*;
use sync::{fence, AtomicU32};

pub const PAGE: usize = 4096;
pub const ENTRY: usize = 32;
pub const SQ_LEN: u32 = 2048;
pub const CQ_LEN: u32 = 2048;
pub const CHUNK: usize = 2048;
pub const RX_CHUNKS: u32 = 960;
pub const TX_CHUNKS: u32 = 960;

pub const HEADER_OFF: usize = 0;
pub const SQ_OFF: usize = PAGE;
pub const CQ_OFF: usize = SQ_OFF + SQ_LEN as usize * ENTRY;
pub const RX_OFF: usize = CQ_OFF + CQ_LEN as usize * ENTRY;
pub const TX_OFF: usize = RX_OFF + RX_CHUNKS as usize * CHUNK;
pub const SIZE: usize = TX_OFF + TX_CHUNKS as usize * CHUNK;
/// Pages of a ring buffer (under the 1,024-page limit of a buffer).
pub const PAGES: usize = SIZE.div_ceil(PAGE);

/// Submission operations (server to stack).
pub mod sq {
    /// `chunk` of the transmit arena holds `len` bytes for `conn`.
    pub const WRITE: u16 = 1;
    /// The piece of receive `chunk` that `DATA` gave for `conn` is dealt
    /// with (`len` = its length): the stack may reuse the space and opens
    /// the connection's window by `len`.
    pub const CONSUMED: u16 = 2;
    /// Close our side of `conn` once what was written has been sent.
    pub const CLOSE: u16 = 3;
    /// As `WRITE`, but the same bytes go to many connections: the stack
    /// keeps one copy for all of them. `a` = 0 starts a run (the stack
    /// copies `chunk`), `a` = 1 continues the run before it with the same
    /// bytes (`chunk` and `len` must match). The server keeps the chunk
    /// until the stack has passed the run's last entry.
    pub const WRITE_SHARED: u16 = 4;
    /// Send `len` bytes from offset `a` of the server's file cache (a
    /// read-only buffer it gave the stack with `#cache`): nothing is
    /// copied into the transmit arena, and a retransmission reads the
    /// cache again. Nothing more may be written to `conn` until the peer
    /// has acknowledged these bytes (`SENT`).
    pub const WRITE_REF: u16 = 5;
}

/// Completion operations (stack to server).
pub mod cq {
    /// A new connection: `a` = peer address, `b` = peer port << 16 | local port.
    pub const ACCEPTED: u16 = 1;
    /// Receive `chunk` holds `len` bytes of `conn` from offset `a`.
    /// Pieces of several connections may share a chunk.
    pub const DATA: u16 = 2;
    /// The peer acknowledged `len` more bytes of `conn`.
    pub const SENT: u16 = 3;
    /// The peer closed `conn`, or it was reset; nothing more comes for it.
    pub const CLOSED: u16 = 4;
}

/// Frame rings (web server design, step 4): the same layout between the
/// network driver (the "stack" side: it takes submissions and completes)
/// and a shard of the TCP stack (the "server" side). Each entry is one
/// Ethernet frame in one chunk; `conn`, `gen`, `a` and `b` are unused.
/// The driver owns the receive arena's chunks until it hands one over in
/// `FRAME`, and gets it back in `FREE`; a transmit chunk is the shard's
/// again once the driver's consumer index has passed its `TX`. At most
/// `RX_CHUNKS + TX_CHUNKS` entries are ever outstanding, fewer than
/// either queue holds, so neither side ever finds a queue full.
pub mod frame {
    /// Submission: transmit the `len` bytes of transmit `chunk`.
    pub const TX: u16 = 1;
    /// Submission: receive `chunk` is free again.
    pub const FREE: u16 = 2;
    /// Completion: receive `chunk` holds a frame of `len` bytes.
    pub const FRAME: u16 = 1;
}

const _: () = assert!(RX_CHUNKS + TX_CHUNKS <= SQ_LEN && RX_CHUNKS <= CQ_LEN);

/// One queue entry. A connection is named by its index and the low 16
/// bits of its generation, so an entry for an earlier user of the same
/// index is recognised and ignored.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct Entry {
    pub op: u16,
    pub gen: u16,
    pub conn: u32,
    pub chunk: u32,
    pub len: u32,
    pub a: u64,
    pub b: u64,
}

const _: () = assert!(core::mem::size_of::<Entry>() == ENTRY);
const _: () = assert!(PAGES <= 1024);

/// Indices and flags of one queue, each on its own cache line.
#[repr(C, align(64))]
pub struct Line(pub AtomicU32);

/// The ring's header, at offset 0.
#[repr(C)]
pub struct Header {
    pub sq_head: Line,
    pub sq_tail: Line,
    /// The stack waits for submissions.
    pub sq_armed: Line,
    pub cq_head: Line,
    pub cq_tail: Line,
    /// The server waits for completions.
    pub cq_armed: Line,
    /// The stack waits for room in the completion queue.
    pub cq_room_armed: Line,
    /// The server waits for the stack to take submissions (for room in
    /// the submission queue, or for transmit chunks back).
    pub sq_room_armed: Line,
    /// Wake-up messages sent, by the stack and by the server (statistics).
    pub stack_wakes: Line,
    pub server_wakes: Line,
}

const _: () = assert!(core::mem::size_of::<Header>() <= PAGE);

/// The queue state one side works with: shared indices and flag, and the
/// slots. Built by [`Ring`].
pub struct Queue {
    head: *const AtomicU32,
    tail: *const AtomicU32,
    armed: *const AtomicU32,
    slots: *mut Entry,
    len: u32,
}

/// The producing end of a queue.
pub struct Producer(Queue);
/// The consuming end of a queue.
pub struct Consumer(Queue);

/// What [`Consumer::arm`] found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Armed {
    /// The queue is empty and armed: the producer will wake us.
    Sleep,
    /// Entries came in meanwhile and the producer has already disarmed
    /// the queue: a wake-up is on its way, so end this run and take
    /// them then.
    WakeComing,
    /// Entries came in meanwhile; we disarmed it ourselves: go on.
    Go,
}

impl Queue {
    fn head(&self) -> &AtomicU32 {
        unsafe { &*self.head }
    }
    fn tail(&self) -> &AtomicU32 {
        unsafe { &*self.tail }
    }
    fn armed(&self) -> &AtomicU32 {
        unsafe { &*self.armed }
    }
}

// SAFETY: the pointers name shared memory that lives as long as the ring.
unsafe impl Send for Producer {}
unsafe impl Send for Consumer {}

impl Producer {
    /// Add `e`; false if the queue is full.
    pub fn push(&mut self, e: Entry) -> bool {
        let q = &self.0;
        let t = q.tail().load(Relaxed);
        let h = q.head().load(Acquire);
        if t.wrapping_sub(h) >= q.len {
            return false;
        }
        // SAFETY: in range; the consumer does not read this slot until
        // the tail moves past it.
        unsafe { q.slots.add((t % q.len) as usize).write_volatile(e) };
        q.tail().store(t.wrapping_add(1), Release);
        true
    }

    /// Free slots now (the consumer may free more meanwhile).
    pub fn room(&self) -> u32 {
        let q = &self.0;
        let used = q.tail().load(Relaxed).wrapping_sub(q.head().load(Acquire));
        q.len.saturating_sub(used)
    }

    /// The consumer's index: entries before it have been taken.
    pub fn consumed(&self) -> u32 {
        self.0.head().load(Acquire)
    }

    /// The index the next entry gets.
    pub fn next(&self) -> u32 {
        self.0.tail().load(Relaxed)
    }

    /// After pushing: true if the consumer was waiting, in which case the
    /// caller sends it one wake-up message.
    pub fn wake_needed(&self) -> bool {
        // Pairs with the fence in `Consumer::arm` (store buffering: either
        // we see the flag, or the consumer sees our entries).
        fence(SeqCst);
        self.0.armed().swap(0, SeqCst) != 0
    }
}

impl Consumer {
    /// Take the next entry (a copy).
    pub fn pop(&mut self) -> Option<Entry> {
        let e = self.peek()?;
        self.advance();
        Some(e)
    }

    /// The next entry (a copy), left in the queue. Use this when the
    /// entry names memory the producer may reuse once it is taken (a
    /// transmit chunk), and [`Consumer::advance`] once done with it.
    pub fn peek(&self) -> Option<Entry> {
        let q = &self.0;
        let h = q.head().load(Relaxed);
        let t = q.tail().load(Acquire);
        if h == t {
            return None;
        }
        // A producer that moved its tail more than a lap ahead is broken;
        // treat its queue as empty rather than read garbage.
        if t.wrapping_sub(h) > q.len {
            return None;
        }
        // SAFETY: in range; the producer does not reuse the slot until
        // the head moves past it.
        Some(unsafe { q.slots.add((h % q.len) as usize).read_volatile() })
    }

    /// Done with the entry [`Consumer::peek`] returned: the producer may
    /// reuse its slot and whatever it names.
    pub fn advance(&mut self) {
        let h = self.0.head().load(Relaxed);
        self.0.head().store(h.wrapping_add(1), Release);
    }

    pub fn is_empty(&self) -> bool {
        self.0.head().load(Relaxed) == self.0.tail().load(Acquire)
    }

    /// The queue looked empty: ask to be woken. Check the result.
    pub fn arm(&mut self) -> Armed {
        // A swap rather than a store: loom (0.7) lets a later swap of
        // ours read a value from before a plain store, which no real
        // machine does; with read-modify-writes it checks the protocol.
        self.0.armed().swap(1, SeqCst);
        fence(SeqCst);
        if self.is_empty() {
            return Armed::Sleep;
        }
        if self.0.armed().swap(0, SeqCst) == 0 {
            Armed::WakeComing
        } else {
            Armed::Go
        }
    }
}

/// A ring mapped at `base`. Each side takes the two ends it uses.
pub struct Ring {
    pub base: usize,
}

impl Ring {
    /// # Safety
    /// `base` must be the address of a mapped buffer of at least `SIZE`
    /// bytes that stays mapped while the ring and its queues are used.
    pub unsafe fn at(base: usize) -> Ring {
        Ring { base }
    }

    pub fn header(&self) -> &Header {
        unsafe { &*(self.base as *const Header) }
    }

    fn queue(&self, head: &Line, tail: &Line, armed: &Line, off: usize, len: u32) -> Queue {
        Queue { head: &head.0, tail: &tail.0, armed: &armed.0, slots: (self.base + off) as *mut Entry, len }
    }

    /// The server's ends: it submits and takes completions.
    pub fn server(&self) -> (Producer, Consumer) {
        let h = self.header();
        (
            Producer(self.queue(&h.sq_head, &h.sq_tail, &h.sq_armed, SQ_OFF, SQ_LEN)),
            Consumer(self.queue(&h.cq_head, &h.cq_tail, &h.cq_armed, CQ_OFF, CQ_LEN)),
        )
    }

    /// The stack's ends: it takes submissions and completes.
    pub fn stack(&self) -> (Consumer, Producer) {
        let h = self.header();
        (
            Consumer(self.queue(&h.sq_head, &h.sq_tail, &h.sq_armed, SQ_OFF, SQ_LEN)),
            Producer(self.queue(&h.cq_head, &h.cq_tail, &h.cq_armed, CQ_OFF, CQ_LEN)),
        )
    }

    /// Receive chunk `c` (`c < RX_CHUNKS`).
    pub fn rx(&self, c: u32) -> *mut u8 {
        debug_assert!(c < RX_CHUNKS);
        (self.base + RX_OFF + c as usize * CHUNK) as *mut u8
    }

    /// Transmit chunk `c` (`c < TX_CHUNKS`).
    pub fn tx(&self, c: u32) -> *mut u8 {
        debug_assert!(c < TX_CHUNKS);
        (self.base + TX_OFF + c as usize * CHUNK) as *mut u8
    }

    /// The stack ran out of completion slots: it asks the server for a
    /// wake-up once the server has taken entries. True if the server has
    /// meanwhile taken some, so the stack can go on at once.
    pub fn want_room(&self) -> bool {
        let h = self.header();
        Self::want(&h.cq_room_armed, &h.cq_head, &h.cq_tail, CQ_LEN)
    }

    /// The server took completions: true if the stack waits for room and
    /// should get a wake-up.
    pub fn room_wake_needed(&self) -> bool {
        Self::wake(&self.header().cq_room_armed)
    }

    /// The server is short of submission slots or transmit chunks: it
    /// asks the stack for a wake-up once the stack has taken submissions.
    /// True if the queue has room now, so the server can go on at once.
    pub fn want_sq_room(&self) -> bool {
        let h = self.header();
        Self::want(&h.sq_room_armed, &h.sq_head, &h.sq_tail, SQ_LEN)
    }

    /// The server waits for the stack to take submissions, whatever room
    /// the queue has (a frame ring's server waits for transmit chunks,
    /// which come back as the stack takes their entries). The caller looks
    /// again at what was taken after this, as the wake-up may have been
    /// missed just before.
    pub fn want_sq_taken(&self) {
        self.header().sq_room_armed.0.swap(1, SeqCst);
        fence(SeqCst);
    }

    /// The stack took submissions: true if the server waits and should
    /// get a wake-up.
    pub fn sq_room_wake_needed(&self) -> bool {
        Self::wake(&self.header().sq_room_armed)
    }

    fn want(flag: &Line, head: &Line, tail: &Line, len: u32) -> bool {
        flag.0.swap(1, SeqCst);
        fence(SeqCst);
        let used = tail.0.load(Relaxed).wrapping_sub(head.0.load(Acquire));
        used < len && flag.0.swap(0, SeqCst) != 0
    }

    fn wake(flag: &Line) -> bool {
        fence(SeqCst);
        flag.0.load(Relaxed) != 0 && flag.0.swap(0, SeqCst) != 0
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;

    #[repr(align(4096))]
    #[derive(Clone)]
    struct Page([u8; PAGE]);

    fn ring() -> (Vec<Page>, Ring) {
        let mem = vec![Page([0; PAGE]); PAGES];
        let r = unsafe { Ring::at(mem.as_ptr() as usize) };
        (mem, r)
    }

    #[test]
    fn layout() {
        assert_eq!(SQ_OFF, 4096);
        assert_eq!(CQ_OFF, 4096 + 65536);
        assert_eq!(PAGES, 993);
        assert!(SIZE <= 1024 * PAGE);
    }

    #[test]
    fn fifo_and_full() {
        let (_m, r) = ring();
        let (mut p, _) = r.server();
        let (mut c, _) = r.stack();
        for i in 0..SQ_LEN {
            assert!(p.push(Entry { conn: i, ..Default::default() }));
        }
        assert!(!p.push(Entry::default()));
        assert_eq!(p.room(), 0);
        for i in 0..SQ_LEN {
            assert_eq!(c.pop().unwrap().conn, i);
        }
        assert!(c.pop().is_none());
        assert_eq!(p.consumed(), SQ_LEN);
        // Wrap around the index space.
        for i in 0..3 * SQ_LEN {
            assert!(p.push(Entry { conn: i, ..Default::default() }));
            assert_eq!(c.pop().unwrap().conn, i);
        }
    }

    #[test]
    fn wake_once() {
        let (_m, r) = ring();
        let (mut p, _) = r.server();
        let (mut c, _) = r.stack();
        // Not armed: no wake-up.
        p.push(Entry::default());
        assert!(!p.wake_needed());
        assert_eq!(c.arm(), Armed::Go);
        c.pop();
        assert_eq!(c.arm(), Armed::Sleep);
        p.push(Entry::default());
        assert!(p.wake_needed());
        p.push(Entry::default());
        assert!(!p.wake_needed(), "one wake-up in flight at most");
    }

    #[test]
    fn broken_producer_is_ignored() {
        let (_m, r) = ring();
        let (mut c, _) = r.stack();
        r.header().sq_tail.0.store(SQ_LEN + 5, SeqCst);
        assert!(c.pop().is_none());
    }

    #[test]
    fn room() {
        let (_m, r) = ring();
        let (_, mut sc) = r.server();
        let (_, mut cp) = r.stack();
        for _ in 0..CQ_LEN {
            assert!(cp.push(Entry::default()));
        }
        assert!(!r.want_room());
        sc.pop();
        assert!(r.room_wake_needed());
        assert!(!r.room_wake_needed());
        assert_eq!(cp.room(), 1);
    }
}

/// Loom model of the armed flag: however the two sides interleave, no
/// entry is left in the queue while its consumer sleeps, and at most one
/// wake-up message is in flight.
#[cfg(all(test, loom))]
mod model {
    use super::*;
    use loom::sync::atomic::AtomicUsize;
    use loom::sync::Arc;
    use loom::thread;

    const LEN: u32 = 2;

    /// Loom's atomics must be loom objects, so the model builds the
    /// header and the slots itself instead of laying them over a buffer.
    struct Shared {
        h: Header,
        slots: Vec<Entry>,
        /// Wake-up messages sent and not yet received.
        wakes: AtomicUsize,
    }

    fn line() -> Line {
        Line(AtomicU32::new(0))
    }

    fn queue(s: &Shared) -> Queue {
        Queue { head: &s.h.sq_head.0, tail: &s.h.sq_tail.0, armed: &s.h.sq_armed.0, slots: s.slots.as_ptr() as *mut Entry, len: LEN }
    }

    /// One handler run of the consumer: take everything, then arm.
    fn run(c: &mut Consumer, got: &mut u32) {
        loop {
            while c.pop().is_some() {
                *got += 1;
            }
            match c.arm() {
                Armed::Sleep | Armed::WakeComing => return,
                Armed::Go => {}
            }
        }
    }

    #[test]
    fn armed_flag() {
        loom::model(|| {
            let h = Header {
                sq_head: line(),
                sq_tail: line(),
                sq_armed: line(),
                cq_head: line(),
                cq_tail: line(),
                cq_armed: line(),
                cq_room_armed: line(),
                sq_room_armed: line(),
                stack_wakes: line(),
                server_wakes: line(),
            };
            let s = Arc::new(Shared { h, slots: vec![Entry::default(); LEN as usize], wakes: AtomicUsize::new(0) });
            let s2 = s.clone();
            let producer = thread::spawn(move || {
                let mut p = Producer(queue(&s2));
                for i in 0..2 {
                    assert!(p.push(Entry { conn: i, ..Default::default() }));
                    if p.wake_needed() {
                        let w = s2.wakes.fetch_add(1, SeqCst);
                        assert_eq!(w, 0, "two wake-ups in flight");
                    }
                }
            });
            let mut c = Consumer(queue(&s));
            let mut got = 0;
            // The consumer's first run (as after attaching), then one run
            // per wake-up it receives.
            run(&mut c, &mut got);
            let mut spins = 0;
            while got < 2 && spins < 3 {
                if s.wakes.load(SeqCst) > 0 {
                    s.wakes.fetch_sub(1, SeqCst);
                    run(&mut c, &mut got);
                } else {
                    thread::yield_now();
                    spins += 1;
                }
            }
            producer.join().unwrap();
            // Everything after the producer is done: deliver what is in flight.
            while s.wakes.load(SeqCst) > 0 {
                s.wakes.fetch_sub(1, SeqCst);
                run(&mut c, &mut got);
            }
            assert_eq!(got, 2, "an entry was left behind while the consumer slept: armed {} head {} tail {}", s.h.sq_armed.0.load(SeqCst), s.h.sq_head.0.load(SeqCst), s.h.sq_tail.0.load(SeqCst));
        });
    }
}
