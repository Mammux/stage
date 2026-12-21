//! The message store: fixed chunks of [`CHUNK`] bytes in shared memory,
//! so a message body is written once and every actor of `amqpd` passes
//! an 8-byte [`Handle`] instead of bytes.
//!
//! A message is a chain of chunks. The first one begins with a small
//! header (body length, exchange, routing key, properties), the body
//! follows and runs on into the next chunks. A handle names the first
//! chunk and that chunk's generation, which changes whenever the chunk is
//! taken from the free list, so a stale handle reads as `None`.
//!
//! **Who touches what.** Free chunks are on a lock-free stack ([`FreeList`],
//! a Treiber stack whose head carries a counter, so it has no ABA
//! problem): connection actors on any hart take chunks, the broker gives
//! them back. A chunk taken from the list belongs to whoever took it
//! until it is handed on with a message (the kernel's message passing
//! orders the writes before the reads), so chunk bytes need no locks.

use core::cell::UnsafeCell;

use crate::sync::{AtomicU32, AtomicU64, Ordering::*};

/// Bytes in one chunk.
pub const CHUNK: usize = 2048;

/// Longest exchange name and routing key (AMQP short strings).
pub const NAME_MAX: usize = 255;

/// Room in the first chunk for the header and the properties: a message
/// whose properties do not fit is refused.
pub const PROPS_MAX: usize = CHUNK - HEADER - 2 * NAME_MAX;

/// Body length (4), properties length (2), exchange and key lengths (1
/// each).
const HEADER: usize = 8;

/// No chunk (the end of a chain or of the free list).
const NIL: u32 = u32::MAX;

/// A stored message: its first chunk (low 16 bits) and that chunk's
/// generation (the next 16).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Handle(pub u32);

impl Handle {
    pub fn chunk(self) -> usize {
        (self.0 & 0xffff) as usize
    }

    fn gen(self) -> u32 {
        self.0 >> 16
    }
}

/// The free chunks: a Treiber stack of indices with a counter in the
/// head's upper half.
pub struct FreeList<const N: usize> {
    head: AtomicU64,
    next: [AtomicU32; N],
    free: AtomicU32,
}

impl<const N: usize> FreeList<N> {
    #[cfg(not(loom))]
    #[allow(clippy::new_without_default)]
    pub const fn new() -> FreeList<N> {
        assert!(N > 0 && N < 0xffff);
        // All zero (a `static` of it costs no space in the program file):
        // `fill` makes the list.
        FreeList { head: AtomicU64::new(0), next: [const { AtomicU32::new(0) }; N], free: AtomicU32::new(0) }
    }

    #[cfg(loom)]
    pub fn new() -> FreeList<N> {
        FreeList { head: AtomicU64::new(NIL as u64), next: core::array::from_fn(|_| AtomicU32::new(NIL)), free: AtomicU32::new(0) }
    }

    /// Put every chunk on the list (once, before anyone takes one).
    pub fn fill(&self) {
        self.head.store(NIL as u64, Relaxed);
        self.free.store(0, Relaxed);
        for i in (0..N as u32).rev() {
            self.push(i);
        }
    }

    /// Chunks on the list now (a snapshot).
    pub fn len(&self) -> usize {
        self.free.load(Relaxed) as usize
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn pop(&self) -> Option<u32> {
        let mut h = self.head.load(Acquire);
        loop {
            let i = h as u32;
            if i == NIL {
                return None;
            }
            // A stale read of `next` is harmless: the counter makes the
            // exchange fail if the head moved meanwhile.
            let next = self.next[i as usize].load(Relaxed);
            let new = ((h >> 32) + 1) << 32 | next as u64;
            match self.head.compare_exchange_weak(h, new, AcqRel, Acquire) {
                Ok(_) => {
                    self.free.fetch_sub(1, Relaxed);
                    return Some(i);
                }
                Err(now) => h = now,
            }
        }
    }

    pub fn push(&self, i: u32) {
        debug_assert!((i as usize) < N);
        let mut h = self.head.load(Relaxed);
        loop {
            self.next[i as usize].store(h as u32, Relaxed);
            let new = ((h >> 32) + 1) << 32 | i as u64;
            match self.head.compare_exchange_weak(h, new, Release, Relaxed) {
                Ok(_) => {
                    self.free.fetch_add(1, Relaxed);
                    return;
                }
                Err(now) => h = now,
            }
        }
    }
}

/// `N` chunks and their free list. Put it in a `static` and call
/// [`Store::init`] once.
pub struct Store<const N: usize> {
    list: FreeList<N>,
    /// Each chunk's generation (bumped when it is taken).
    gens: [AtomicU32; N],
    /// The next chunk of a message, written by the chunk's owner.
    links: [UnsafeCell<u32>; N],
    data: [UnsafeCell<[u8; CHUNK]>; N],
}

// SAFETY: chunk bytes and links are only touched by the chunk's owner
// (see the module comment); the rest is atomic.
unsafe impl<const N: usize> Sync for Store<N> {}

/// What a stored message says about itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Meta<'a> {
    pub exchange: &'a [u8],
    pub key: &'a [u8],
    pub properties: &'a [u8],
    pub body_len: usize,
}

/// Why a message could not be stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StoreError {
    /// Not enough free chunks now (wait, and hold the publisher back).
    Full,
    /// Properties or names that do not fit the first chunk.
    TooLarge,
}

impl<const N: usize> Store<N> {
    #[cfg(not(loom))]
    #[allow(clippy::new_without_default)]
    pub const fn new() -> Store<N> {
        Store { list: FreeList::new(), gens: [const { AtomicU32::new(0) }; N], links: [const { UnsafeCell::new(0) }; N], data: [const { UnsafeCell::new([0; CHUNK]) }; N] }
    }

    #[cfg(loom)]
    pub fn new() -> Store<N> {
        Store { list: FreeList::new(), gens: core::array::from_fn(|_| AtomicU32::new(0)), links: core::array::from_fn(|_| UnsafeCell::new(NIL)), data: core::array::from_fn(|_| UnsafeCell::new([0; CHUNK])) }
    }

    pub fn init(&self) {
        self.list.fill();
    }

    /// Free chunks now.
    pub fn free_chunks(&self) -> usize {
        self.list.len()
    }

    /// Chunks a message with these parts needs.
    pub fn chunks_for(exchange: &[u8], key: &[u8], properties: &[u8], body_len: usize) -> usize {
        (HEADER + exchange.len() + key.len() + properties.len() + body_len).div_ceil(CHUNK).max(1)
    }

    /// Start a message of `body_len` bytes, taking every chunk it needs
    /// now (all or none): write the body with [`MessageWriter::write`].
    pub fn begin(&self, exchange: &[u8], key: &[u8], properties: &[u8], body_len: usize) -> Result<MessageWriter<'_, N>, StoreError> {
        if exchange.len() > NAME_MAX || key.len() > NAME_MAX || properties.len() > PROPS_MAX || body_len > u32::MAX as usize {
            return Err(StoreError::TooLarge);
        }
        let need = Self::chunks_for(exchange, key, properties, body_len);
        if need > N {
            return Err(StoreError::TooLarge);
        }
        let mut first = NIL;
        let mut last = NIL;
        for _ in 0..need {
            let Some(c) = self.list.pop() else {
                // Give back what we took.
                self.free_chain(first);
                return Err(StoreError::Full);
            };
            // SAFETY: we own `c` (just taken from the list).
            unsafe { *self.links[c as usize].get() = NIL };
            if first == NIL {
                first = c;
            } else {
                // SAFETY: we own `last`.
                unsafe { *self.links[last as usize].get() = c };
            }
            last = c;
        }
        let gen = self.gens[first as usize].fetch_add(1, Relaxed).wrapping_add(1) & 0xffff;
        let mut w = MessageWriter { store: self, handle: Handle(gen << 16 | first), cur: first, pos: 0, left: body_len };
        w.put(&(body_len as u32).to_le_bytes());
        w.put(&(properties.len() as u16).to_le_bytes());
        w.put(&[exchange.len() as u8, key.len() as u8]);
        w.put(exchange);
        w.put(key);
        w.put(properties);
        Ok(w)
    }

    fn bytes(&self, c: u32) -> &[u8; CHUNK] {
        // SAFETY: the caller holds a handle to a message that has this
        // chunk, so nobody writes it any more.
        unsafe { &*self.data[c as usize].get() }
    }

    fn link(&self, c: u32) -> u32 {
        // SAFETY: as for `bytes`.
        unsafe { *self.links[c as usize].get() }
    }

    fn valid(&self, h: Handle) -> bool {
        h.chunk() < N && self.gens[h.chunk()].load(Relaxed) & 0xffff == h.gen()
    }

    /// The message's header, or `None` for a stale handle.
    pub fn meta(&self, h: Handle) -> Option<Meta<'_>> {
        if !self.valid(h) {
            return None;
        }
        let b = self.bytes(h.chunk() as u32);
        let body_len = u32::from_le_bytes(b[..4].try_into().unwrap()) as usize;
        let plen = u16::from_le_bytes(b[4..6].try_into().unwrap()) as usize;
        let (el, kl) = (b[6] as usize, b[7] as usize);
        let e = HEADER;
        let k = e + el;
        let p = k + kl;
        Some(Meta { exchange: &b[e..k], key: &b[k..p], properties: &b[p..p + plen], body_len })
    }

    /// The body, as the pieces it lies in, in order.
    pub fn body(&self, h: Handle) -> impl Iterator<Item = &[u8]> + '_ {
        let start = self.meta(h).map(|m| (HEADER + m.exchange.len() + m.key.len() + m.properties.len(), m.body_len));
        let mut cur = if start.is_some() { h.chunk() as u32 } else { NIL };
        let (mut pos, mut left) = start.unwrap_or((0, 0));
        core::iter::from_fn(move || {
            while cur != NIL && left > 0 {
                let b = self.bytes(cur);
                let n = (CHUNK - pos).min(left);
                let piece = &b[pos..pos + n];
                left -= n;
                pos += n;
                if pos == CHUNK {
                    cur = self.link(cur);
                    pos = 0;
                }
                if n > 0 {
                    return Some(piece);
                }
            }
            None
        })
    }

    /// Copy up to `out.len()` body bytes starting at `offset`; how many.
    pub fn read_body(&self, h: Handle, offset: usize, out: &mut [u8]) -> usize {
        let mut skip = offset;
        let mut n = 0;
        for piece in self.body(h) {
            if skip >= piece.len() {
                skip -= piece.len();
                continue;
            }
            let p = &piece[skip..];
            skip = 0;
            let k = p.len().min(out.len() - n);
            out[n..n + k].copy_from_slice(&p[..k]);
            n += k;
            if n == out.len() {
                break;
            }
        }
        n
    }

    /// Give the message's chunks back. The handle (and every copy of it)
    /// is stale from now on. False if it already was.
    pub fn free(&self, h: Handle) -> bool {
        if !self.valid(h) {
            return false;
        }
        // Stale at once, before the chunks can be taken again.
        self.gens[h.chunk()].fetch_add(1, Relaxed);
        self.free_chain(h.chunk() as u32);
        true
    }

    fn free_chain(&self, mut c: u32) {
        while c != NIL {
            let next = self.link(c);
            self.list.push(c);
            c = next;
        }
    }
}

/// A message being written: its chunks are taken, its header written;
/// [`write`](Self::write) the body, then [`finish`](Self::finish).
/// Dropping it unfinished gives the chunks back.
pub struct MessageWriter<'a, const N: usize> {
    store: &'a Store<N>,
    handle: Handle,
    cur: u32,
    pos: usize,
    left: usize,
}

impl<'a, const N: usize> MessageWriter<'a, N> {
    fn put(&mut self, mut b: &[u8]) {
        while !b.is_empty() {
            if self.pos == CHUNK {
                self.cur = self.store.link(self.cur);
                self.pos = 0;
            }
            // SAFETY: the writer owns every chunk of its message.
            let d = unsafe { &mut *self.store.data[self.cur as usize].get() };
            let n = (CHUNK - self.pos).min(b.len());
            d[self.pos..self.pos + n].copy_from_slice(&b[..n]);
            self.pos += n;
            b = &b[n..];
        }
    }

    /// Body bytes still to come.
    pub fn left(&self) -> usize {
        self.left
    }

    /// Append body bytes; anything past the announced length is cut off.
    /// How many were taken.
    pub fn write(&mut self, b: &[u8]) -> usize {
        let n = b.len().min(self.left);
        self.put(&b[..n]);
        self.left -= n;
        n
    }

    /// The whole body is in: the message's handle. `None` (and the
    /// chunks given back) if bytes are still missing.
    pub fn finish(self) -> Option<Handle> {
        if self.left > 0 {
            return None;
        }
        let h = self.handle;
        core::mem::forget(self);
        Some(h)
    }

    /// The handle the message will have (for bookkeeping before it is
    /// finished, such as freeing it after its writer died).
    pub fn handle(&self) -> Handle {
        self.handle
    }
}

impl<'a, const N: usize> Drop for MessageWriter<'a, N> {
    fn drop(&mut self) {
        self.store.free(self.handle);
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;
    use std::boxed::Box;
    use std::vec::Vec;

    fn store<const N: usize>() -> Box<Store<N>> {
        let s = Box::new(Store::new());
        s.init();
        s
    }

    #[test]
    fn writes_and_reads_back() {
        let s = store::<8>();
        let body: Vec<u8> = (0..5000u32).map(|i| (i * 7) as u8).collect();
        let mut w = s.begin(b"amq.topic", b"a.b", b"\x80\x00\x0atext/plain", body.len()).unwrap();
        assert_eq!(s.free_chunks(), 5);
        for part in body.chunks(333) {
            assert_eq!(w.write(part), part.len());
        }
        assert_eq!(w.write(b"extra"), 0);
        let h = w.finish().unwrap();
        let m = s.meta(h).unwrap();
        assert_eq!((m.exchange, m.key, m.body_len), (&b"amq.topic"[..], &b"a.b"[..], 5000));
        assert_eq!(m.properties, b"\x80\x00\x0atext/plain");
        let back: Vec<u8> = s.body(h).flatten().copied().collect();
        assert_eq!(back, body);
        let mut part = [0u8; 100];
        assert_eq!(s.read_body(h, 2040, &mut part), 100);
        assert_eq!(&part[..], &body[2040..2140]);
        assert_eq!(s.read_body(h, 4950, &mut part), 50);
        assert!(s.free(h));
        assert!(!s.free(h));
        assert_eq!(s.meta(h), None);
        assert_eq!(s.body(h).count(), 0);
        assert_eq!(s.free_chunks(), 8);
    }

    #[test]
    fn empty_bodies_and_exact_fits() {
        let s = store::<4>();
        let h = s.begin(b"", b"q", b"\x00\x00", 0).unwrap().finish().unwrap();
        assert_eq!(s.body(h).count(), 0);
        assert_eq!(s.meta(h).unwrap().body_len, 0);
        // A body that ends exactly at a chunk's end.
        let n = CHUNK - HEADER - 1 - 2;
        let mut w = s.begin(b"", b"q", b"\x00\x00", n).unwrap();
        w.write(&std::vec![9u8; n]);
        let h2 = w.finish().unwrap();
        assert_eq!(s.free_chunks(), 2);
        assert_eq!(s.body(h2).map(|p| p.len()).sum::<usize>(), n);
        s.free(h);
        s.free(h2);
        assert_eq!(s.free_chunks(), 4);
    }

    #[test]
    fn full_and_too_large() {
        let s = store::<4>();
        let big = s.begin(b"", b"", b"\x00\x00", 3 * CHUNK).unwrap().finish();
        assert_eq!(big, None, "unfinished: chunks given back");
        assert_eq!(s.free_chunks(), 4);
        let mut w = s.begin(b"", b"", b"\x00\x00", 3 * CHUNK - 100).unwrap();
        w.write(&std::vec![1u8; 3 * CHUNK - 100]);
        let h = w.finish().unwrap();
        assert_eq!(s.begin(b"", b"", b"\x00\x00", CHUNK).err(), Some(StoreError::Full));
        assert_eq!(s.free_chunks(), 1, "a failed begin gives its chunks back");
        assert_eq!(s.begin(b"", b"", b"\x00\x00", 5 * CHUNK).err(), Some(StoreError::TooLarge));
        assert_eq!(s.begin(&[b'x'; 256], b"", b"\x00\x00", 0).err(), Some(StoreError::TooLarge));
        assert_eq!(s.begin(b"", b"", &[0u8; PROPS_MAX + 1], 0).err(), Some(StoreError::TooLarge));
        s.free(h);
        assert_eq!(s.free_chunks(), 4);
    }

    #[test]
    fn stale_handles_after_reuse() {
        let s = store::<2>();
        let h1 = s.begin(b"", b"a", b"\x00\x00", 0).unwrap().finish().unwrap();
        s.free(h1);
        let h2 = s.begin(b"", b"b", b"\x00\x00", 0).unwrap().finish().unwrap();
        assert_eq!(h1.chunk(), h2.chunk());
        assert_ne!(h1, h2);
        assert_eq!(s.meta(h1), None);
        assert_eq!(s.meta(h2).unwrap().key, b"b");
    }

    #[test]
    fn many_threads_take_and_give() {
        let s: &'static Store<64> = Box::leak(store::<64>());
        let ts: Vec<_> = (0..4)
            .map(|t| {
                std::thread::spawn(move || {
                    for i in 0..2000 {
                        let n = (i + t) % 3000;
                        if let Ok(mut w) = s.begin(b"", b"k", b"\x00\x00", n) {
                            w.write(&std::vec![t as u8; n]);
                            let h = w.finish().unwrap();
                            assert!(s.body(h).flatten().all(|&b| b == t as u8));
                            assert!(s.free(h));
                        }
                    }
                })
            })
            .collect();
        for t in ts {
            t.join().unwrap();
        }
        assert_eq!(s.free_chunks(), 64);
    }
}

#[cfg(all(test, loom))]
mod loom_tests {
    use super::FreeList;
    use loom::sync::Arc;

    /// Two takers and a giver race on a list of two; every chunk is
    /// taken by one of them only, and all come back.
    #[test]
    fn free_list_races() {
        loom::model(|| {
            let l = Arc::new(FreeList::<2>::new());
            l.fill();
            let a = {
                let l = l.clone();
                loom::thread::spawn(move || l.pop())
            };
            let b = {
                let l = l.clone();
                loom::thread::spawn(move || {
                    let x = l.pop();
                    if let Some(x) = x {
                        l.push(x);
                    }
                    x
                })
            };
            let ga = a.join().unwrap();
            let _gb = b.join().unwrap();
            let mut left = std::vec::Vec::new();
            while let Some(x) = l.pop() {
                left.push(x);
            }
            if let Some(x) = ga {
                assert!(!left.contains(&x));
                left.push(x);
            }
            left.sort();
            assert_eq!(left, [0, 1]);
        });
    }
}
