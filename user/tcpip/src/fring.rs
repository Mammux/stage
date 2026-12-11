//! The shard's end of its frame ring with the driver (web server design,
//! step 4; layout and protocol in `sockring::frame`).
//!
//! Received frames come as `FRAME` completions in receive chunks, which go
//! back as `FREE` once handled. Frames to send are copied into transmit
//! chunks and submitted as `TX`; a chunk is ours again once the driver's
//! consumer index has passed its entry. Each side wakes the other with one
//! message only when it found its queue empty and armed it, so a busy
//! driver and a busy shard exchange no messages at all.

use crate::{tag, CapSlot, Message, Stack, NO_CAP};
use sockring::{frame, Armed, Entry, Ring, CHUNK, RX_CHUNKS, TX_CHUNKS};

const TX_N: usize = TX_CHUNKS as usize;

pub struct FrameRing {
    base: usize,
    buf: CapSlot,
    /// Free transmit chunks (a stack of them).
    tx_free: [u16; TX_N],
    tx_nfree: usize,
    /// Transmit chunks in flight, oldest first: (submission index, chunk).
    flight: [(u32, u16); TX_N],
    flight_head: usize,
    flight_len: usize,
    /// Submissions pushed in this handler run (the driver may need a
    /// wake-up).
    pushed: bool,
}

impl FrameRing {
    pub const fn new() -> FrameRing {
        FrameRing { base: 0, buf: NO_CAP, tx_free: [0; TX_N], tx_nfree: 0, flight: [(0, 0); TX_N], flight_head: 0, flight_len: 0, pushed: false }
    }

    fn ring(&self) -> Ring {
        // SAFETY: mapped while we hold `buf`.
        unsafe { Ring::at(self.base) }
    }

    /// Transmit chunks the driver has taken are free again.
    fn reclaim(&mut self) {
        if self.flight_len == 0 {
            return;
        }
        let (p, _) = self.ring().server();
        let done = p.consumed();
        while self.flight_len > 0 {
            let (idx, c) = self.flight[self.flight_head];
            // Taken once the consumer index has passed it.
            if done.wrapping_sub(idx) as i32 <= 0 {
                break;
            }
            self.flight_head = (self.flight_head + 1) % TX_N;
            self.flight_len -= 1;
            self.tx_free[self.tx_nfree] = c;
            self.tx_nfree += 1;
        }
    }

    fn push(&mut self, e: Entry) -> bool {
        let (mut p, _) = self.ring().server();
        let idx = p.next();
        if !p.push(e) {
            return false;
        }
        self.pushed = true;
        if e.op == frame::TX {
            self.flight[(self.flight_head + self.flight_len) % TX_N] = (idx, e.chunk as u16);
            self.flight_len += 1;
        }
        true
    }
}

impl Stack {
    pub(crate) fn fring_attach(&mut self, buf: CapSlot, base: usize, pages: usize) {
        if base == 0 || pages < sockring::PAGES {
            return;
        }
        let f = &mut self.fring;
        // A new driver brings a new ring: what was in flight on the old one
        // is lost, and TCP sends it again.
        if f.buf != NO_CAP {
            let _ = rt::drop_cap(f.buf);
        }
        *f = FrameRing::new();
        f.buf = rt::keep(buf).unwrap_or(NO_CAP);
        f.base = base;
        for c in 0..TX_N {
            f.tx_free[c] = (TX_N - 1 - c) as u16;
        }
        f.tx_nfree = TX_N;
        // Arm for the driver's first completions.
        self.fring_poll();
    }

    /// Submit a frame; false if no transmit chunk is free (we then get a
    /// `#fring` once the driver has taken some).
    pub(crate) fn fring_tx(&mut self, data: &[u8]) -> bool {
        let f = &mut self.fring;
        if f.base == 0 || data.len() > CHUNK {
            return false;
        }
        if f.tx_nfree == 0 {
            f.reclaim();
        }
        if f.tx_nfree == 0 {
            // Ask for a wake-up when the driver takes submissions, then
            // look once more in case it just did.
            f.ring().want_sq_taken();
            f.reclaim();
            if f.tx_nfree == 0 {
                return false;
            }
        }
        f.tx_nfree -= 1;
        let c = f.tx_free[f.tx_nfree];
        unsafe { core::ptr::copy_nonoverlapping(data.as_ptr(), f.ring().tx(c as u32), data.len()) };
        // Never full: at most TX_CHUNKS + RX_CHUNKS entries are outstanding.
        f.push(Entry { op: frame::TX, chunk: c as u32, len: data.len() as u32, ..Default::default() })
    }

    /// `#fring` (or `#more`): send what waited, then handle received
    /// frames until the queue is empty or this run's budget is spent.
    pub(crate) fn fring_poll(&mut self) {
        if self.fring.base == 0 {
            return;
        }
        self.fring.reclaim();
        self.flush_backlog();
        let r = self.fring.ring();
        let (_, mut c) = r.server();
        loop {
            while !self.over_budget() {
                let Some(e) = c.pop() else { break };
                if e.op != frame::FRAME || e.chunk >= RX_CHUNKS || e.len as usize > CHUNK {
                    continue;
                }
                self.frames_in += 1;
                // SAFETY: the driver does not touch the chunk until FREE.
                let f = unsafe { core::slice::from_raw_parts(r.rx(e.chunk) as *const u8, e.len as usize) };
                self.frame_input(f);
                self.fring.push(Entry { op: frame::FREE, chunk: e.chunk, ..Default::default() });
            }
            if !c.is_empty() {
                // Out of budget (or the backlog is long): `#more` later.
                return self.want_more();
            }
            match c.arm() {
                Armed::Go => continue,
                _ => return,
            }
        }
    }

    /// End of a handler run: wake the driver if it waits for submissions.
    pub(crate) fn fring_wake(&mut self) {
        if !self.fring.pushed {
            return;
        }
        self.fring.pushed = false;
        let (p, _) = self.fring.ring().server();
        if p.wake_needed() {
            let _ = rt::send(self.driver, NO_CAP, &Message::new(tag!("fring")));
        }
    }
}
