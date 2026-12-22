//! Socket rings (web server design, step 3): the stack's end.
//!
//! A server sends `#attach_ring(port)` with caps [ring buffer, a
//! capability to itself] and a continuation. The stack keeps the buffer
//! (the server allocated it and `#share`d it), listens on `port` for the
//! ring, and answers `#ok` with a badged capability to itself, through
//! which the server sends `#ring` when it has added submissions or freed
//! completion slots the stack waited for.
//!
//! From then on the ring replaces messages for that port's connections:
//! `ACCEPTED`, `DATA`, `SENT` and `CLOSED` go into the completion queue
//! (receive chunks are the stack's to hand out), and `WRITE`,
//! `WRITE_SHARED`, `WRITE_REF`, `CONSUMED` and `CLOSE` come from the
//! submission queue. `WRITE_REF` points into the server's file cache,
//! which it gives the stack read-only with `#cache` (step 6). A full completion queue is
//! the ring's version of no listener credit: what cannot be completed
//! waits in the connection's receive queue or the pending list, as for a
//! message listener, and `#closed` events wait in a list of their own. A
//! handshake is taken only while the ring has at least `RX_RESERVE` free
//! receive chunks, so a flood of new connections cannot starve old ones.
//!
//! Everything read from the ring is checked: chunk numbers and lengths
//! against the arenas, connections against the ring's own port.

use rt::abi::{rights, tag, CapSlot, Error, Message, NO_CAP};
use sockring::{cq, sq, Armed, Entry, Ring, CHUNK as RCHUNK, RX_CHUNKS, TX_CHUNKS};

use super::{tcb, Listener, State, MAX_CONNS, RST};
use crate::Stack;

pub const MAX_RINGS: usize = 4;
/// Badge of the capability a ring's server wakes the stack through:
/// `RING_BADGE | ring`. Bit 48 is never set in a connection badge.
pub const RING_BADGE: u64 = super::CONN_BADGE | 1 << 48;
/// Handshakes wait while fewer receive chunks than this are free.
const RX_RESERVE: u32 = 64;
/// Submissions taken per handler run.
const SQ_BATCH: u32 = 256;
const NO_CHUNK: u32 = u32::MAX;

pub struct RingState {
    pub used: bool,
    base: usize,
    buf: CapSlot,
    worker: CapSlot,
    listener: u8,
    rx_free: [u16; RX_CHUNKS as usize],
    rx_nfree: u32,
    /// Receive chunks are filled in turn: pieces of several connections'
    /// data share one, and each piece is a reference until `CONSUMED`.
    rx_refs: [u16; RX_CHUNKS as usize],
    /// The chunk being filled (`NO_CHUNK` for none) and its next free byte.
    fill: u32,
    fill_off: u32,
    /// `#closed` events that found the completion queue full.
    closed_head: u32,
    closed_tail: u32,
    /// Completions added in this handler run (a wake-up may be due).
    pushed: bool,
    /// Waiting for the server to free completion slots.
    want_room: bool,
    /// The stack's copy of the current `WRITE_SHARED` run (pool chunk, or
    /// 0), held once by the ring, and the transmit chunk and length it
    /// came from.
    shared: u32,
    shared_from: (u32, u32),
    pub shared_writes: u64,
    /// The server's file cache (`#cache`): capability, address, bytes.
    cache_buf: CapSlot,
    cache: usize,
    cache_len: usize,
    pub ref_writes: u64,
    /// Bytes sent by reference, and bytes copied out of transmit chunks.
    pub ref_bytes: u64,
    pub tx_bytes: u64,
    // Counters.
    pub submissions: u64,
    pub completions: u64,
    pub wakes_sent: u64,
    pub bad: u64,
}

const EMPTY: RingState = RingState {
    used: false,
    base: 0,
    buf: NO_CAP,
    worker: NO_CAP,
    listener: 0,
    rx_free: [0; RX_CHUNKS as usize],
    rx_nfree: 0,
    rx_refs: [0; RX_CHUNKS as usize],
    fill: NO_CHUNK,
    fill_off: 0,
    closed_head: 0,
    closed_tail: 0,
    pushed: false,
    want_room: false,
    shared: 0,
    shared_from: (0, 0),
    shared_writes: 0,
    cache_buf: NO_CAP,
    cache: 0,
    cache_len: 0,
    ref_writes: 0,
    ref_bytes: 0,
    tx_bytes: 0,
    submissions: 0,
    completions: 0,
    wakes_sent: 0,
    bad: 0,
};

static mut RINGS: [RingState; MAX_RINGS] = [EMPTY; MAX_RINGS];
static mut CLOSED: [[(u32, u16); MAX_CONNS]; MAX_RINGS] = [[(0, 0); MAX_CONNS]; MAX_RINGS];

pub fn rings() -> &'static mut [RingState; MAX_RINGS] {
    unsafe { &mut *core::ptr::addr_of_mut!(RINGS) }
}
fn closed_list(r: usize) -> &'static mut [(u32, u16); MAX_CONNS] {
    unsafe { &mut (*core::ptr::addr_of_mut!(CLOSED))[r] }
}

/// Where ring `r`'s file cache is mapped.
pub(super) fn cache_at(r: usize) -> usize {
    rings()[r].cache
}

fn ring(r: usize) -> Ring {
    // SAFETY: the stack keeps the buffer capability while the ring is
    // used, so it stays mapped.
    unsafe { Ring::at(rings()[r].base) }
}

impl Stack {
    /// The ring of connection `i`'s listener, if it has one.
    pub(super) fn ring_of(&self, i: usize) -> Option<usize> {
        let r = self.tcp.listeners[tcb(i).listener as usize].ring;
        (r != NO_RING).then_some(r as usize)
    }

    /// `#attach_ring(port)` with caps [buffer, server]: the badged
    /// capability to wake the stack through.
    pub fn attach_ring(&mut self, port: u16, buf: CapSlot, addr: u64, pages: u32, worker: CapSlot) -> Result<CapSlot, Error> {
        if (pages as usize) < sockring::PAGES || addr == 0 {
            return Err(Error::BadAddr);
        }
        let r = rings().iter().position(|s| !s.used).ok_or(Error::Full)?;
        let l = self.tcp.listeners.iter().position(|l| l.cap == NO_CAP).ok_or(Error::Full)?;
        let wake = rt::mint(self.me, RING_BADGE | r as u64, rights::SEND | rights::GRANT)?;
        let s = &mut rings()[r];
        *s = EMPTY;
        s.used = true;
        s.base = addr as usize;
        s.buf = rt::keep(buf)?;
        s.worker = rt::keep(worker)?;
        s.listener = l as u8;
        for c in 0..RX_CHUNKS {
            s.rx_free[c as usize] = (RX_CHUNKS - 1 - c) as u16;
        }
        s.rx_nfree = RX_CHUNKS;
        self.tcp.listeners[l] = Listener { port, cap: s.worker, credit: i64::MAX, ring: r as u8, owner: 0, watch: 0 };
        // Take whatever was submitted before we were ready.
        self.ring_poll(r);
        Ok(wake)
    }

    /// `#cache` through ring `r`'s wake capability, with caps [a
    /// read-only buffer]: the file cache that `WRITE_REF` points into.
    /// Given once.
    pub fn ring_cache(&mut self, r: usize, buf: CapSlot, addr: u64, pages: u32) -> Result<(), Error> {
        let s = &mut rings()[r];
        if !s.used || s.cache_buf != NO_CAP || addr == 0 || pages == 0 {
            return Err(Error::BadAddr);
        }
        s.cache_buf = rt::keep(buf)?;
        s.cache = addr as usize;
        s.cache_len = pages as usize * sockring::PAGE;
        Ok(())
    }

    /// The server of the ring for `port` is gone: reset every connection
    /// of that ring (the peers learn at once), and free the ring and its
    /// listener, so that a restarted server can attach a new one. The
    /// buffer goes once the server's side of it is gone too.
    pub fn ring_detach(&mut self, port: u16) {
        let Some(r) = rings().iter().position(|s| s.used && self.tcp.listeners[s.listener as usize].port == port) else { return };
        let l = rings()[r].listener;
        let mut reset = 0;
        for i in 0..MAX_CONNS {
            let c = tcb(i);
            if c.listener == l && !matches!(c.state, State::Free | State::TimeWait) {
                let (ip, lport, rport, seq) = (c.ip, c.lport, c.rport, c.snd_nxt);
                self.tcp_segment(ip, lport, rport, seq, 0, RST, 0, &[]);
                self.free(i, false);
                reset += 1;
            }
        }
        let s = &mut rings()[r];
        let shared = core::mem::replace(&mut s.shared, 0);
        let (buf, worker, cache) = (s.buf, s.worker, s.cache_buf);
        *s = EMPTY;
        if cache != NO_CAP {
            let _ = rt::drop_cap(cache);
        }
        if shared != 0 {
            self.shared_release(shared);
        }
        let _ = rt::drop_cap(buf);
        let _ = rt::drop_cap(worker);
        self.tcp.listeners[l as usize] = Listener { port: 0, cap: NO_CAP, credit: 0, ring: NO_RING, owner: 0, watch: 0 };
        rt::println!("tcpip: the server on port {} went away: {} connection(s) reset", port, reset);
    }

    /// Room for one more completion of ring `r`, with nothing older
    /// waiting ahead of it.
    pub(super) fn ring_room(&mut self, r: usize) -> bool {
        let s = &rings()[r];
        if s.closed_head != s.closed_tail || s.want_room {
            return false;
        }
        let (_, p) = ring(r).stack();
        p.room() > 0
    }

    /// Can a handshake on ring `r` be completed now?
    pub(super) fn ring_accepts(&mut self, r: usize) -> bool {
        rings()[r].rx_nfree >= RX_RESERVE && self.ring_room(r)
    }

    fn ring_push(&mut self, r: usize, e: Entry) -> bool {
        let (_, mut p) = ring(r).stack();
        if p.push(e) {
            let s = &mut rings()[r];
            s.pushed = true;
            s.completions += 1;
            return true;
        }
        // Full: ask the server for a wake-up when it has taken some.
        if ring(r).want_room() {
            return self.ring_push(r, e);
        }
        rings()[r].want_room = true;
        false
    }

    fn entry(i: usize, op: u16) -> Entry {
        Entry { op, gen: tcb(i).gen, conn: i as u32, ..Default::default() }
    }

    /// `ACCEPTED` for a new connection.
    pub(super) fn ring_accepted(&mut self, r: usize, i: usize) -> bool {
        let c = tcb(i);
        let e = Entry { a: c.ip as u64, b: (c.rport as u64) << 16 | c.lport as u64, ..Self::entry(i, cq::ACCEPTED) };
        self.ring_push(r, e)
    }

    /// Move up to a chunk's worth of connection `i`'s received bytes into
    /// the receive arena and complete it. False if there is no room or
    /// slot. Small pieces share a chunk: a request of 40 bytes does not
    /// cost 2 KiB of arena.
    pub(super) fn ring_data(&mut self, r: usize, i: usize) -> bool {
        if !self.ring_room(r) {
            return false;
        }
        let n = (tcb(i).rq.len as usize).min(RCHUNK);
        let s = &mut rings()[r];
        if s.fill == NO_CHUNK || s.fill_off as usize + n > RCHUNK {
            // Start a new chunk; the old one is freed by its last piece.
            if s.rx_nfree == 0 {
                return false;
            }
            if s.fill != NO_CHUNK && s.rx_refs[s.fill as usize] == 0 {
                s.rx_free[s.rx_nfree as usize] = s.fill as u16;
                s.rx_nfree += 1;
            }
            s.rx_nfree -= 1;
            s.fill = s.rx_free[s.rx_nfree as usize] as u32;
            s.fill_off = 0;
        }
        let (chunk, off) = (s.fill, s.fill_off);
        // SAFETY: free bytes of a receive chunk of the mapped ring, which
        // the server does not touch until it gets the completion.
        let dst = unsafe { core::slice::from_raw_parts_mut(ring(r).rx(chunk).add(off as usize), n) };
        Self::q_peek(&tcb(i).rq, 0, dst);
        if !self.ring_push(r, Entry { chunk, len: n as u32, a: off as u64, ..Self::entry(i, cq::DATA) }) {
            return false;
        }
        let s = &mut rings()[r];
        s.rx_refs[chunk as usize] += 1;
        s.fill_off += n.next_multiple_of(8) as u32;
        self.q_pop(&mut tcb(i).rq, n);
        true
    }

    pub(super) fn ring_sent(&mut self, r: usize, i: usize, n: u32) -> bool {
        self.ring_push(r, Entry { len: n, ..Self::entry(i, cq::SENT) })
    }

    /// `CLOSED`, now or once there is room; it is never lost.
    pub(super) fn ring_closed(&mut self, r: usize, i: usize) {
        let s = &rings()[r];
        if s.closed_head == s.closed_tail && !s.want_room && self.ring_push(r, Self::entry(i, cq::CLOSED)) {
            return;
        }
        let s = &mut rings()[r];
        let list = closed_list(r);
        // At most one `CLOSED` per open connection is ever waiting.
        list[s.closed_tail as usize % MAX_CONNS] = (i as u32, tcb(i).gen);
        s.closed_tail = s.closed_tail.wrapping_add(1);
    }

    fn flush_closed(&mut self, r: usize) {
        loop {
            let s = &rings()[r];
            if s.closed_head == s.closed_tail {
                return;
            }
            let (i, gen) = closed_list(r)[s.closed_head as usize % MAX_CONNS];
            let e = Entry { op: cq::CLOSED, gen, conn: i, ..Default::default() };
            if !self.ring_push(r, e) {
                return;
            }
            let s = &mut rings()[r];
            s.closed_head = s.closed_head.wrapping_add(1);
        }
    }

    /// The connection a submission names, if it is still open and one of
    /// this ring's.
    fn ring_conn(&self, r: usize, e: &Entry) -> Option<usize> {
        let i = e.conn as usize;
        if i >= MAX_CONNS {
            return None;
        }
        let c = tcb(i);
        (c.gen == e.gen && !matches!(c.state, State::Free | State::TimeWait) && self.ring_of(i) == Some(r)).then_some(i)
    }

    /// `#ring` from the server, or our own `#more`: take submissions,
    /// then complete what waited for room.
    pub fn ring_poll(&mut self, r: usize) {
        if !rings()[r].used {
            return;
        }
        let (mut sqc, _) = ring(r).stack();
        let mut taken = 0;
        loop {
            if taken == SQ_BATCH || self.over_budget() {
                self.want_more();
                break;
            }
            let Some(e) = sqc.peek() else {
                match sqc.arm() {
                    Armed::Go => continue,
                    Armed::Sleep | Armed::WakeComing => break,
                }
            };
            taken += 1;
            rings()[r].submissions += 1;
            // Taken only once its transmit chunk has been copied.
            self.submission(r, e);
            sqc.advance();
        }
        if rings()[r].want_room {
            rings()[r].want_room = false;
        }
        // A run of shared writes that has ended lets go of its copy (one
        // that goes on in a later batch is copied again).
        if sqc.is_empty() {
            let c = core::mem::replace(&mut rings()[r].shared, 0);
            if c != 0 {
                self.shared_release(c);
            }
        }
        // A server short of submission slots or transmit chunks waits for
        // us to have taken some.
        if taken > 0 && ring(r).sq_room_wake_needed() {
            self.wake_server(r);
        }
        self.flush_closed(r);
        self.flush_pending();
    }

    fn submission(&mut self, r: usize, e: Entry) {
        match e.op {
            sq::WRITE => {
                if e.chunk >= TX_CHUNKS || e.len as usize > RCHUNK {
                    rings()[r].bad += 1;
                    return;
                }
                let Some(i) = self.ring_conn(r, &e) else { return };
                // Copy out once; the server may change the chunk later.
                let mut buf = [0u8; RCHUNK];
                let n = e.len as usize;
                // SAFETY: in the mapped ring, checked above.
                unsafe { core::ptr::copy_nonoverlapping(ring(r).tx(e.chunk), buf.as_mut_ptr(), n) };
                rings()[r].tx_bytes += n as u64;
                if self.tcp_write(i, &buf[..n]).is_err() {
                    // More than the server may have outstanding: it broke
                    // the rules, so the connection goes.
                    rings()[r].bad += 1;
                    self.abort(i);
                }
            }
            sq::WRITE_SHARED => {
                if e.chunk >= TX_CHUNKS || e.len == 0 || e.len as usize > RCHUNK {
                    rings()[r].bad += 1;
                    return;
                }
                if e.a == 0 || rings()[r].shared == 0 || rings()[r].shared_from != (e.chunk, e.len) {
                    // A new run: copy the chunk once.
                    let old = core::mem::replace(&mut rings()[r].shared, 0);
                    if old != 0 {
                        self.shared_release(old);
                    }
                    let mut buf = [0u8; RCHUNK];
                    let n = e.len as usize;
                    // SAFETY: in the mapped ring, checked above.
                    unsafe { core::ptr::copy_nonoverlapping(ring(r).tx(e.chunk), buf.as_mut_ptr(), n) };
                    match self.shared_new(&buf[..n]) {
                        Some(c) => {
                            rings()[r].shared = c;
                            rings()[r].shared_from = (e.chunk, e.len);
                        }
                        None => {
                            // No pool chunk: the subscribers miss this one.
                            self.tcp.pool_empty += 1;
                            return;
                        }
                    }
                }
                let Some(i) = self.ring_conn(r, &e) else { return };
                rings()[r].shared_writes += 1;
                let c = rings()[r].shared;
                if self.tcp_write_shared(i, c).is_err() {
                    rings()[r].bad += 1;
                    self.abort(i);
                }
            }
            sq::WRITE_REF => {
                let s = &rings()[r];
                if s.cache == 0 || e.len == 0 || e.a > s.cache_len as u64 || e.len as u64 > s.cache_len as u64 - e.a {
                    rings()[r].bad += 1;
                    return;
                }
                let Some(i) = self.ring_conn(r, &e) else { return };
                rings()[r].ref_writes += 1;
                rings()[r].ref_bytes += e.len as u64;
                if self.tcp_write_ref(i, r, e.a as u32, e.len).is_err() {
                    rings()[r].bad += 1;
                    self.abort(i);
                }
            }
            sq::CONSUMED => {
                let s = &mut rings()[r];
                if e.chunk >= RX_CHUNKS || s.rx_refs[e.chunk as usize] == 0 || e.len as usize > RCHUNK {
                    s.bad += 1;
                    return;
                }
                s.rx_refs[e.chunk as usize] -= 1;
                if s.rx_refs[e.chunk as usize] == 0 && e.chunk != s.fill {
                    s.rx_free[s.rx_nfree as usize] = e.chunk as u16;
                    s.rx_nfree += 1;
                }
                // The piece's bytes are dealt with: open the window again.
                if let Some(i) = self.ring_conn(r, &e) {
                    self.tcp_read(i, e.len as u64);
                }
            }
            sq::CLOSE => {
                if let Some(i) = self.ring_conn(r, &e) {
                    self.tcp_close(i);
                }
            }
            _ => rings()[r].bad += 1,
        }
    }

    /// Reset connection `i` and tell its listener.
    pub(super) fn abort(&mut self, i: usize) {
        let c = tcb(i);
        let (ip, lport, rport, seq) = (c.ip, c.lport, c.rport, c.snd_nxt);
        self.tcp_segment(ip, lport, rport, seq, 0, RST, 0, &[]);
        self.free(i, true);
    }

    /// End of a handler run: wake the servers whose rings got completions.
    pub fn ring_wakes(&mut self) {
        for r in 0..MAX_RINGS {
            let s = &mut rings()[r];
            if !s.used || !s.pushed {
                continue;
            }
            s.pushed = false;
            let (_, p) = ring(r).stack();
            if p.wake_needed() {
                self.wake_server(r);
            }
        }
    }

    fn wake_server(&mut self, r: usize) {
        let s = &mut rings()[r];
        s.wakes_sent += 1;
        ring(r).header().stack_wakes.0.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        let _ = rt::send(s.worker, NO_CAP, &Message::new(tag!("ring")));
    }

    /// Rings, submissions, completions, wake-ups sent and receive chunks
    /// in use, summed over the rings (for `#ringstats`).
    pub fn ring_stats(&self) -> (u64, u64, u64, u64, u64) {
        rings().iter().filter(|s| s.used).fold((0, 0, 0, 0, 0), |a, s| {
            (a.0 + 1, a.1 + s.submissions, a.2 + s.completions, a.3 + s.wakes_sent, a.4 + s.rx_refs.iter().filter(|&&n| n > 0).count() as u64)
        })
    }
}

impl Stack {
    /// Writes by reference, their bytes, and bytes copied out of transmit
    /// chunks, over every ring this shard has had since the last restart
    /// of a ring's server.
    pub fn ref_stats(&self) -> (u64, u64, u64) {
        rings().iter().fold((0, 0, 0), |a, s| (a.0 + s.ref_writes, a.1 + s.ref_bytes, a.2 + s.tx_bytes))
    }
}

pub const NO_RING: u8 = 0xff;
