//! A small single-producer/single-consumer shared-memory ring over a
//! buffer capability: fixed 1 KiB slots, 32 slots, one page of header and
//! metadata, 8 pages of slot data (`PAGES` = 9). The producer writes a
//! message once into the shared buffer and publishes its length; the
//! consumer reads the bytes directly through the same mapping and advances
//! the head when it is done. No bytes are copied through a message.
//!
//! The layout uses 32-bit little-endian atomics, so the same addresses mean
//! the same bytes in every domain holding the buffer capability. One side
//! is the producer and one is the consumer; violating that or calling the
//! API with a buffer shorter than `SIZE` is a caller bug.

#![no_std]

use core::sync::atomic::{AtomicU32, Ordering::*};

/// Bytes in one ring slot.
pub const SLOT: usize = 1024;
/// Slots in the ring.
pub const SLOTS: usize = 32;
/// Pages a ring buffer needs: one header page and eight data pages.
pub const PAGES: usize = 9;
/// Bytes the ring covers.
pub const SIZE: usize = PAGES * 4096;

const SLOT_LEN: usize = 16;
const DATA_OFF: usize = 4096;
const CLOSED: usize = 8;

/// A ring at a mapped buffer address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ring {
    base: usize,
}

impl Ring {
    /// Construct a ring at `base`, which must be `SIZE` bytes long and
    /// writable by the caller's mapping if the caller writes.
    ///
    /// # Safety
    /// `base` must point at `SIZE` bytes of mapped buffer memory alive for
    /// the returned ring's use, with the alignment of a page.
    pub const unsafe fn at(base: usize) -> Ring {
        Ring { base }
    }

    /// The producer end.
    pub const fn producer(self) -> Producer {
        Producer { ring: self }
    }

    /// The consumer end.
    pub const fn consumer(self) -> Consumer {
        Consumer { ring: self }
    }

    fn head(&self) -> &AtomicU32 {
        unsafe { &*(self.base as *const AtomicU32) }
    }

    fn tail(&self) -> &AtomicU32 {
        unsafe { &*(self.base as *const AtomicU32).add(1) }
    }

    fn slot_len(&self, slot: usize) -> &AtomicU32 {
        unsafe { &*(self.base as *const AtomicU32).add((SLOT_LEN + slot * 4) / 4) }
    }

    fn closed_flag(&self) -> &AtomicU32 {
        unsafe { &*(self.base as *const AtomicU32).add(CLOSED / 4) }
    }

    fn data(&self, slot: usize) -> *mut u8 {
        (self.base + DATA_OFF + slot * SLOT) as *mut u8
    }
}

/// The producer end: pushes at most `SLOT` bytes into the next free slot.
#[derive(Clone, Copy)]
pub struct Producer {
    ring: Ring,
}

impl Producer {
    /// Push `data` if it fits a slot and the ring is not full; the bytes
    /// are copied once into the shared slot, not through a message.
    pub fn push(&self, data: &[u8]) -> bool {
        if data.len() > SLOT || self.ring.closed_flag().load(Acquire) != 0 {
            return false;
        }
        let tail = self.ring.tail().load(Relaxed);
        let head = self.ring.head().load(Acquire);
        if tail.wrapping_sub(head) >= SLOTS as u32 {
            return false;
        }
        let slot = (tail as usize) % SLOTS;
        // SAFETY: slot is outside [head, tail), so the consumer is not
        // reading it; the buffer is mapped writable for the producer.
        unsafe { core::ptr::copy_nonoverlapping(data.as_ptr(), self.ring.data(slot), data.len()) };
        self.ring.slot_len(slot).store(data.len() as u32, Relaxed);
        self.ring.tail().store(tail.wrapping_add(1), Release);
        true
    }

    /// Free slots right now (at most `SLOTS`).
    pub fn space(&self) -> usize {
        let tail = self.ring.tail().load(Relaxed);
        let head = self.ring.head().load(Acquire);
        SLOTS.saturating_sub(tail.wrapping_sub(head) as usize)
    }

    /// Close the ring for new pushes.
    pub fn close(&self) {
        self.ring.closed_flag().store(1, Release);
    }
}

/// One published slot, ready to read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Slot {
    index: usize,
    len: usize,
}

impl Slot {
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

/// The consumer end: peeks at the next slot, reads its bytes in place and
/// advances the head when done.
#[derive(Clone, Copy)]
pub struct Consumer {
    ring: Ring,
}

impl Consumer {
    /// The next published slot, if any. The caller must call
    /// [`advance`](Self::advance) after reading it.
    pub fn peek(&self) -> Option<Slot> {
        let head = self.ring.head().load(Relaxed);
        let tail = self.ring.tail().load(Acquire);
        if head == tail {
            return None;
        }
        let index = (head as usize) % SLOTS;
        let len = self.ring.slot_len(index).load(Relaxed) as usize;
        Some(Slot { index, len: len.min(SLOT) })
    }

    /// The bytes of a slot returned by [`peek`](Self::peek).
    ///
    /// # Safety
    /// The producer must not overwrite the slot until `advance`; the bytes
    /// are valid while the ring buffer remains mapped.
    pub unsafe fn bytes(&self, slot: Slot) -> &[u8] {
        core::slice::from_raw_parts(self.ring.data(slot.index), slot.len)
    }

    /// Release the slot at the head.
    pub fn advance(&self) {
        let head = self.ring.head().load(Relaxed);
        self.ring.head().store(head.wrapping_add(1), Release);
    }

    /// Whether the producer has closed the ring.
    pub fn is_closed(&self) -> bool {
        self.ring.closed_flag().load(Acquire) != 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_fits_pages() {
        assert_eq!(SLOT_LEN + SLOTS * 4 <= 4096, true);
        assert_eq!(DATA_OFF + SLOTS * SLOT, SIZE);
        assert_eq!(PAGES, 9);
    }

    #[test]
    fn round_trip_fifo_and_wrap() {
        let mut buf = [0u8; SIZE];
        let base = buf.as_mut_ptr() as usize;
        let ring = unsafe { Ring::at(base) };
        let (p, c) = (ring.producer(), ring.consumer());
        assert_eq!(c.peek(), None);
        assert_eq!(p.space(), SLOTS);
        for i in 0..SLOTS {
            let data = [(i & 0xff) as u8; 37];
            assert!(p.push(&data));
            let s = c.peek().unwrap();
            assert_eq!(s.len(), 37);
            assert_eq!(unsafe { c.bytes(s) }, &data[..]);
            c.advance();
        }
        assert_eq!(c.peek(), None);
        assert_eq!(p.push(&[0; SLOT + 1]), false);
        // Wrapping uses the same slots again.
        for i in 0..SLOTS * 2 + 3 {
            assert!(p.push(&[i as u8; 5]));
            let s = c.peek().unwrap();
            assert_eq!(s.len(), 5);
            assert_eq!(unsafe { c.bytes(s) }, &[i as u8; 5]);
            c.advance();
        }
        p.close();
        assert!(!p.push(b"x"));
        assert!(c.is_closed());
    }

    #[test]
    fn full_and_close() {
        let mut buf = [0u8; SIZE];
        let ring = unsafe { Ring::at(buf.as_mut_ptr() as usize) };
        let (p, c) = (ring.producer(), ring.consumer());
        for i in 0..SLOTS {
            assert!(p.push(&[i as u8]));
        }
        assert_eq!(p.space(), 0);
        assert!(!p.push(b"full"));
        assert!(c.peek().is_some());
        c.advance();
        assert_eq!(p.space(), 1);
        assert!(p.push(b"again"));
        p.close();
        assert!(c.is_closed());
        assert!(!p.push(b"no"));
    }
}
