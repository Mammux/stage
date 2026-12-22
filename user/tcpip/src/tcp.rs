//! TCP for many connections (direction 9b, step 2).
//!
//! * Connections live in a table of `MAX_CONNS` records found through an
//!   open-addressing hash table keyed on (peer address, peer port, local
//!   port) with a keyed hash, so lookup does not grow with connections.
//! * Handshakes keep no state: the SYN-ACK's sequence number is a SYN
//!   cookie that encodes a time counter, the peer's MSS and a keyed hash
//!   of the connection, and a connection record is made only when the
//!   handshake's ACK brings a valid cookie back.
//! * Data waiting to be sent or acknowledged lives in 2 KiB chunks from a
//!   shared pool, linked per connection, not in a buffer inside every
//!   record. Small writes are packed into the last chunk.
//! * Timers (retransmission, TIME-WAIT) are entries in a two-level timer
//!   wheel driven by one kernel `#alarm` notification bit, armed only while
//!   the wheel holds something: the kernel keeps one timer for the whole
//!   stack, however many connections are busy.
//! * Retransmission timeout from measured round trips (RFC 6298, Karn's
//!   rule, minimum 1 s, doubled on each timeout); fast retransmit on
//!   three duplicate ACKs; Reno-style congestion window.
//! * Events to a listener are paced by aggregate credit (design review 2,
//!   change L): `#listen(port, credit)` grants that many messages, each
//!   `#accepted`, `#data` and `#sent` uses one, and `#credit(port, n)`
//!   gives `n` back. Without credit a handshake's ACK or a data segment is
//!   not taken (the peer sends it again) and acknowledged byte counts wait,
//!   so the listener's mailbox never fills. `#closed` is always sent.

use rt::abi::{rights, tag, CapSlot, Error, Message, NO_CAP, REPLY_NEW};

use crate::{be16, be32, put16, put32, seq_le, seq_lt, Stack, MY_IP, PROTO_TCP};

pub mod rings;
use rings::NO_RING;

/// Connection records.
pub const MAX_CONNS: usize = 16384;
/// Hash table slots: a power of two, at least twice `MAX_CONNS`.
const HASH_SLOTS: usize = 32768;
/// Send chunks in the pool, and their size.
const CHUNK: usize = 2048;
const CHUNKS: usize = 8192;
/// Most bytes a connection may have waiting to be sent or acknowledged.
pub const SENDBUF: usize = 16384;
/// Receive window offered at the start, until the client says otherwise.
pub const WINDOW: usize = 4096;
pub const MSS: usize = 1460;
const MAX_LISTENERS: usize = 8;
/// Active opens waiting for their SYN-ACK at once.
const MAX_CONNECTS: usize = 8;
/// Retransmissions of a SYN before `#connect` gives up: after 1 + 2 + 4
/// + 8 + 16 seconds.
const SYN_RETRIES: u8 = 4;
/// Local ports for active opens: 49152 and up (RFC 6335's dynamic range).
const EPHEMERAL: u16 = 49152;

const TICK_MS: u64 = 10;
const L0: u32 = 256;
const L1: u32 = 64;
/// RFC 6298's minimum of one second rather than Linux's 200 ms: under
/// load in QEMU a round trip grows from a millisecond to hundreds within
/// one exchange, faster than the estimate can follow, and a 200 ms floor
/// made one spurious retransmission per connection.
const MIN_RTO_MS: u32 = 1000;
const MAX_RTO_MS: u32 = 60_000;
const INIT_RTO_MS: u32 = 1000;
const TIME_WAIT_MS: u32 = 2000;
/// Delayed acknowledgements (RFC 1122 4.2.3.2): an answer sent within this
/// many ticks (100 ms) carries the ACK, which saves a frame per request.
/// Under load an answer takes tens of milliseconds, so 40 ms (Linux's
/// minimum) sent an extra ACK for most requests; this stays well below
/// the 200 ms minimum retransmission timeout of common clients.
const DELACK_TICKS: u32 = 10;
const MAX_RETRIES: u8 = 8;
/// Notification bit of the wheel's alarm.
pub const ALARM_BIT: u64 = 1;

/// Badges of connection capabilities: `CONN_BADGE | generation << 32 |
/// index`. Reply badges are a hart number above bit 56 and a sequence
/// number, so they never have the top bit set.
pub const CONN_BADGE: u64 = 1 << 63;

// TCP flags.
const FIN: u8 = 1;
const SYN: u8 = 2;
const RST: u8 = 4;
const PSH: u8 = 8;
const ACK: u8 = 16;

#[derive(Clone, Copy, PartialEq)]
#[repr(u8)]
pub enum State {
    Free = 0,
    Established,
    /// The peer has sent FIN; we may still send.
    CloseWait,
    /// We have sent (or will send) FIN.
    Closing,
    /// Both FINs are acknowledged and ours came first: absorb a late FIN.
    TimeWait,
    /// Our SYN is out (`#connect`, active open); waiting for the SYN-ACK.
    SynSent,
}

/// One connection: no buffers inside, 136 bytes.
#[derive(Clone, Copy)]
#[repr(C)]
pub struct Tcb {
    pub state: State,
    want_fin: bool,
    fin_sent: bool,
    fin_acked: bool,
    peer_fin: bool,
    /// We sent FIN before the peer did (so we owe a TIME-WAIT).
    closed_first: bool,
    dupacks: u8,
    retries: u8,
    listener: u8,
    timing: bool,
    in_pend: bool,
    /// Data came in and its acknowledgement waits for a segment of ours
    /// to ride on, or for the delayed-ACK timer.
    ack_delayed: bool,
    pub gen: u16,
    pub rport: u16,
    pub lport: u16,
    mss: u16,
    pub ip: u32,
    snd_una: u32,
    snd_nxt: u32,
    /// The highest sequence number sent so far.
    snd_max: u32,
    rcv_nxt: u32,
    peer_wnd: u32,
    /// The window we last offered, and `rcv_nxt` then.
    adv_wnd: u32,
    adv_at: u32,
    /// How many more bytes the client is ready for: the window we offer.
    credit: u32,
    cwnd: u32,
    ssthresh: u32,
    /// Smoothed round trip and its variation, in microseconds.
    srtt_us: u32,
    rttvar_us: u32,
    rto_ms: u32,
    /// Karn: the segment being timed ends at `rtt_seq`, sent at `rtt_at`.
    rtt_seq: u32,
    rtt_at: u32,
    /// Send queue: bytes from `snd_una` on, and how many of them are sent.
    sq: Q,
    q_sent: u32,
    /// Receive queue: bytes taken in (and acknowledged) while the listener
    /// had no credit, to be delivered when it has.
    rq: Q,
    /// The peer's FIN came, but `#closed` waits behind queued data.
    pend_closed: bool,
    /// The route its events take instead of the listener (`#route`): the
    /// index + 1 in `Tcp::routes`, 0 for none.
    route: u8,
    /// The program client that opened it (`#connect` through a
    /// `PROGRAM_BADGE` capability): the index + 1 in `Tcp::owners`, 0 for
    /// none.
    owner: u8,
    /// Its holder is gone (an event to it failed with `Dead`): reset it
    /// at the end of this handler run (`Stack::reap`).
    doomed: bool,
    /// Acknowledged bytes the listener has not been told about.
    unreported: u32,
    /// Timer wheel links (index + 1), slot (0 = none, 1 + slot) and
    /// deadline in ticks.
    t_next: u32,
    t_prev: u32,
    t_slot: u32,
    t_due: u32,
}

/// A queue of bytes in chunks: first and last chunk (index + 1, 0 =
/// none), bytes of the first already consumed, bytes queued. Before the
/// chunks may come a shared chunk (`write_shared`): its index + 1 in the
/// low 16 bits of `shared` and how much of it is consumed in the high
/// 16 (0 = none). Its bytes count in `len`. A shared chunk is linked into
/// no list; its `next` field counts the queues that hold it. After the
/// chunks may come a reference into a socket ring's file cache
/// (`write_ref`): the ring + 1 (0 = none), the offset in the cache and
/// the bytes still queued, which count in `len` too. Nothing may be
/// queued behind a reference.
#[derive(Clone, Copy)]
#[repr(C)]
pub struct Q {
    head: u32,
    tail: u32,
    off: u32,
    len: u32,
    shared: u32,
    rref: u32,
    roff: u32,
    rlen: u32,
}

impl Q {
    /// The shared chunk (index + 1, or 0) and the bytes of it still queued.
    fn shared(&self) -> (u32, usize) {
        let c = self.shared & 0xffff;
        if c == 0 {
            return (0, 0);
        }
        (c, chunk(c).len as usize - (self.shared >> 16) as usize)
    }
}

#[derive(Clone, Copy)]
#[repr(C)]
struct Chunk {
    next: u32,
    len: u32,
    data: [u8; CHUNK],
}

/// Connections whose events go to a holder of their own (`#route`, SSH
/// design step 2), at most this many at once.
pub const MAX_ROUTES: usize = 255;
/// Messages a new holder may get before it gives some back with
/// `#credit(0, n)` through the connection capability.
pub const ROUTE_CREDIT: i64 = 32;

/// Program clients (capability manifests, `service("net")`) with
/// connections open at once, and connections each may have.
pub const MAX_OWNERS: usize = 32;
pub const OWNER_CONNS: u16 = 16;
/// Connections whose holder died, reset at the end of a handler run.
const MAX_DOOMED: usize = 32;

/// A program client and how many connections it has open.
#[derive(Clone, Copy)]
pub struct Owner {
    pub badge: u64,
    pub conns: u16,
    /// Badge of the monitor of the program's actor, or 0 if none.
    watch: u64,
}

/// A connection's own holder: where its `#data`, `#sent` and `#closed`
/// go, with credit of its own, so one session cannot use up the
/// listener's.
#[derive(Clone, Copy)]
pub struct Route {
    pub cap: CapSlot,
    pub credit: i64,
    /// Badge of the monitor of the holder, or 0 if none.
    watch: u64,
}

/// An active open whose continuation waits for the handshake.
#[derive(Clone, Copy)]
struct Connect {
    /// Connection index + 1 (0 = free) and its generation.
    conn: u32,
    gen: u16,
    reply: CapSlot,
}

#[derive(Clone, Copy)]
pub struct Listener {
    pub port: u16,
    pub cap: CapSlot,
    /// Messages the listener has room for; `i64::MAX` for no limit.
    pub credit: i64,
    /// The socket ring that stands for the listener, or `NO_RING`.
    pub ring: u8,
    /// For a program's listener (manifest `listen PORT`), its client
    /// badge: its connections count against that program's
    /// `OWNER_CONNS`. 0 for the system's own.
    pub owner: u64,
    /// Badge of the monitor of the listener's actor, or 0 if none.
    watch: u64,
}

/// The big tables are separate zero-initialised statics, so they live in
/// `.bss` and cost the program file nothing.
static mut TCBS: [Tcb; MAX_CONNS] = unsafe { core::mem::zeroed() };
static mut HASH: [u32; HASH_SLOTS] = [0; HASH_SLOTS];
static mut POOL: [Chunk; CHUNKS] = unsafe { core::mem::zeroed() };
/// Connections with acknowledged bytes waiting for listener credit:
/// (index + 1, generation), a ring.
static mut PEND: [(u32, u16); 2 * MAX_CONNS] = [(0, 0); 2 * MAX_CONNS];
/// Wheel slots: level 0, level 1, and `DUE`, the entries whose time has
/// come but which a handler run had no budget left to handle.
static mut WHEEL: [u32; (L0 + L1 + 1) as usize] = [0; (L0 + L1 + 1) as usize];
/// Delayed acknowledgements in the order they are due: (index + 1,
/// generation, due tick, the `rcv_nxt` to acknowledge). All have the same
/// delay, so a queue suffices. An entry whose ACK went out with a segment
/// stays until due; `rcv_nxt` tells it from a later delayed ACK of the
/// same connection, which must not go out early.
static mut DELACK: [(u32, u16, u32, u32); MAX_CONNS] = [(0, 0, 0, 0); MAX_CONNS];
const DUE: u32 = L0 + L1;
/// Frames and messages a handler run may send before it hands the rest of
/// its work to a `#more` to itself, to stay well inside the 20 ms slice.
pub const BUDGET: u32 = 96;

fn tcb(i: usize) -> &'static mut Tcb {
    unsafe { &mut (*core::ptr::addr_of_mut!(TCBS))[i] }
}
fn chunk(c: u32) -> &'static mut Chunk {
    unsafe { &mut (*core::ptr::addr_of_mut!(POOL))[c as usize - 1] }
}
fn hash_table() -> &'static mut [u32; HASH_SLOTS] {
    unsafe { &mut *core::ptr::addr_of_mut!(HASH) }
}
fn wheel() -> &'static mut [u32; (L0 + L1 + 1) as usize] {
    unsafe { &mut *core::ptr::addr_of_mut!(WHEEL) }
}
fn delack() -> &'static mut [(u32, u16, u32, u32); MAX_CONNS] {
    unsafe { &mut *core::ptr::addr_of_mut!(DELACK) }
}
fn pend() -> &'static mut [(u32, u16); 2 * MAX_CONNS] {
    unsafe { &mut *core::ptr::addr_of_mut!(PEND) }
}

/// The TCP layer's own state (the tables above are its too).
pub struct Tcp {
    pub listeners: [Listener; MAX_LISTENERS],
    pub routes: [Route; MAX_ROUTES],
    pub routed: u64,
    connects: [Connect; MAX_CONNECTS],
    pub owners: [Owner; MAX_OWNERS],
    /// Connections to reset (index + 1, generation): their holder died.
    doomed: [(u32, u16); MAX_DOOMED],
    doomed_n: usize,
    /// Connections reset because their holder died.
    pub orphans: u64,
    next_port: u16,
    pub connected: u64,
    secret: u64,
    /// Next never-used record and chunk; freed ones go on free lists.
    conn_hwm: u32,
    conn_free: u32,
    chunk_hwm: u32,
    chunk_free: u32,
    pub open: u32,
    chunks_used: u32,
    /// Ticks the wheel has processed up to, entries in it, alarm pending.
    now_tick: u32,
    timers: u32,
    alarm_armed: bool,
    pend_head: u32,
    pend_tail: u32,
    delack_head: u32,
    delack_tail: u32,
    // Counters.
    pub accepted: u64,
    pub closed: u64,
    pub retransmits: u64,
    pub fast_retransmits: u64,
    pub cookies_sent: u64,
    pub cookies_bad: u64,
    pub no_credit: u64,
    pub send_failures: u64,
    pub pool_empty: u64,
    pub data_segments: u64,
    pub lossy: u64,
    pub peak_open: u32,
    /// The spawn actor, to watch holders for `#down` (0: none).
    spawn: CapSlot,
}

impl Tcp {
    pub const fn new() -> Tcp {
        Tcp {
            listeners: [Listener { port: 0, cap: NO_CAP, credit: 0, ring: NO_RING, owner: 0, watch: 0 }; MAX_LISTENERS],
            routes: [Route { cap: NO_CAP, credit: 0, watch: 0 }; MAX_ROUTES],
            routed: 0,
            connects: [Connect { conn: 0, gen: 0, reply: NO_CAP }; MAX_CONNECTS],
            owners: [Owner { badge: 0, conns: 0, watch: 0 }; MAX_OWNERS],
            doomed: [(0, 0); MAX_DOOMED],
            doomed_n: 0,
            orphans: 0,
            next_port: 0,
            connected: 0,
            secret: 0,
            conn_hwm: 0,
            conn_free: 0,
            chunk_hwm: 0,
            chunk_free: 0,
            open: 0,
            chunks_used: 0,
            now_tick: 0,
            timers: 0,
            alarm_armed: false,
            pend_head: 0,
            pend_tail: 0,
            delack_head: 0,
            delack_tail: 0,
            accepted: 0,
            closed: 0,
            retransmits: 0,
            fast_retransmits: 0,
            cookies_sent: 0,
            cookies_bad: 0,
            no_credit: 0,
            send_failures: 0,
            pool_empty: 0,
            data_segments: 0,
            lossy: 0,
            peak_open: 0,
            spawn: NO_CAP,
        }
    }

    pub fn set_spawn(&mut self, spawn: CapSlot) {
        self.spawn = spawn;
    }

    /// Ask the spawn actor to tell us when `cap`'s actor dies. Returns
    /// the badge of the `#down` we will get, or 0 if it cannot be watched.
    fn watch(&self, cap: CapSlot) -> u64 {
        if self.spawn == NO_CAP {
            return 0;
        }
        let Ok(copy) = rt::mint(cap, 0, rights::SEND) else { return 0 };
        let mut m = Message::new(tag!("monitor"));
        m.caps[0] = copy;
        let watch = rt::send(self.spawn, REPLY_NEW, &m).unwrap_or(0);
        let _ = rt::drop_cap(copy);
        watch
    }
}

/// The MSS option of a SYN's options, or 536 (RFC 9293's default).
fn peer_mss(opts: &[u8]) -> u16 {
    let mut o = 0;
    while o < opts.len() {
        match opts[o] {
            0 => break,
            1 => o += 1,
            k => {
                let len = *opts.get(o + 1).unwrap_or(&0) as usize;
                if len < 2 || o + len > opts.len() {
                    break;
                }
                if k == 2 && len == 4 {
                    return be16(opts, o + 2);
                }
                o += len;
            }
        }
    }
    536
}

fn mix(mut x: u64) -> u64 {
    x ^= x >> 33;
    x = x.wrapping_mul(0xff51_afd7_ed55_8ccd);
    x ^= x >> 33;
    x = x.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    x ^ (x >> 33)
}

/// The MSS values a cookie can carry (2 bits).
const COOKIE_MSS: [u16; 4] = [536, 1220, 1440, 1460];

impl Stack {
    fn ms_now(&self) -> u64 {
        rt::time() * 1000 / self.timebase.max(1)
    }
    fn us_now(&self) -> u32 {
        (rt::time() * 1_000_000 / self.timebase.max(1)) as u32
    }
    fn tick_now(&self) -> u32 {
        (self.ms_now() / TICK_MS) as u32
    }

    pub fn tcp_init(&mut self) {
        self.tcp.secret = mix(rt::time() ^ 0x5eed_5eed_5eed_5eed) | 1;
        self.tcp.now_tick = self.tick_now();
    }

    // ---- Lookup ---------------------------------------------------------

    fn key_hash(&self, ip: u32, rport: u16, lport: u16) -> usize {
        let k = (ip as u64) << 32 | (rport as u64) << 16 | lport as u64;
        mix(k ^ self.tcp.secret) as usize & (HASH_SLOTS - 1)
    }

    fn lookup(&self, ip: u32, rport: u16, lport: u16) -> Option<usize> {
        let h = hash_table();
        let mut s = self.key_hash(ip, rport, lport);
        loop {
            let e = h[s];
            if e == 0 {
                return None;
            }
            let c = tcb(e as usize - 1);
            if c.ip == ip && c.rport == rport && c.lport == lport {
                return Some(e as usize - 1);
            }
            s = (s + 1) & (HASH_SLOTS - 1);
        }
    }

    fn hash_insert(&self, i: usize) {
        let c = tcb(i);
        let h = hash_table();
        let mut s = self.key_hash(c.ip, c.rport, c.lport);
        while h[s] != 0 {
            s = (s + 1) & (HASH_SLOTS - 1);
        }
        h[s] = i as u32 + 1;
    }

    /// Remove with backward shift, so no tombstones pile up.
    fn hash_remove(&self, i: usize) {
        let c = tcb(i);
        let h = hash_table();
        let mut s = self.key_hash(c.ip, c.rport, c.lport);
        while h[s] != i as u32 + 1 {
            if h[s] == 0 {
                return;
            }
            s = (s + 1) & (HASH_SLOTS - 1);
        }
        let mut hole = s;
        let mut j = (s + 1) & (HASH_SLOTS - 1);
        while h[j] != 0 {
            let e = tcb(h[j] as usize - 1);
            let home = self.key_hash(e.ip, e.rport, e.lport);
            // Move the entry back if its home is not between the hole and it.
            let dist_j = j.wrapping_sub(home) & (HASH_SLOTS - 1);
            let dist_hole = hole.wrapping_sub(home) & (HASH_SLOTS - 1);
            if dist_hole < dist_j {
                h[hole] = h[j];
                hole = j;
            }
            j = (j + 1) & (HASH_SLOTS - 1);
        }
        h[hole] = 0;
    }

    fn conn_alloc(&mut self) -> Option<usize> {
        let t = &mut self.tcp;
        let i = if t.conn_free != 0 {
            let i = t.conn_free as usize - 1;
            // A free record's `sq.head` links the free list.
            t.conn_free = tcb(i).sq.head;
            i
        } else if (t.conn_hwm as usize) < MAX_CONNS {
            t.conn_hwm += 1;
            t.conn_hwm as usize - 1
        } else {
            return None;
        };
        let gen = tcb(i).gen.wrapping_add(1);
        *tcb(i) = unsafe { core::mem::zeroed() };
        tcb(i).gen = gen;
        t.open += 1;
        t.peak_open = t.peak_open.max(t.open);
        Some(i)
    }

    // ---- Send queue -----------------------------------------------------

    fn chunk_alloc(&mut self) -> Option<u32> {
        let t = &mut self.tcp;
        let c = if t.chunk_free != 0 {
            let c = t.chunk_free;
            t.chunk_free = chunk(c).next;
            c
        } else if (t.chunk_hwm as usize) < CHUNKS {
            t.chunk_hwm += 1;
            t.chunk_hwm
        } else {
            return None;
        };
        chunk(c).next = 0;
        chunk(c).len = 0;
        t.chunks_used += 1;
        Some(c)
    }

    fn chunk_free(&mut self, c: u32) {
        chunk(c).next = self.tcp.chunk_free;
        self.tcp.chunk_free = c;
        self.tcp.chunks_used -= 1;
    }

    /// Append `data` to a queue; all or nothing.
    fn q_push(&mut self, q: &mut Q, mut data: &[u8]) -> Result<(), Error> {
        let tail_room = if q.tail != 0 { CHUNK - chunk(q.tail).len as usize } else { 0 };
        let need = data.len().saturating_sub(tail_room).div_ceil(CHUNK);
        if self.tcp.chunks_used as usize + need > CHUNKS {
            self.tcp.pool_empty += 1;
            return Err(Error::Full);
        }
        while !data.is_empty() {
            if q.tail == 0 || chunk(q.tail).len as usize == CHUNK {
                let n = self.chunk_alloc().ok_or(Error::Full)?;
                if q.tail == 0 {
                    q.head = n;
                } else {
                    chunk(q.tail).next = n;
                }
                q.tail = n;
            }
            let ch = chunk(q.tail);
            let at = ch.len as usize;
            let k = data.len().min(CHUNK - at);
            ch.data[at..at + k].copy_from_slice(&data[..k]);
            ch.len += k as u32;
            q.len += k as u32;
            data = &data[k..];
        }
        Ok(())
    }

    /// Copy queued bytes `[off, off + out.len())`.
    fn q_peek(q: &Q, off: usize, out: &mut [u8]) {
        let mut off = off;
        let mut done = 0;
        let (sc, slen) = q.shared();
        if sc != 0 {
            if off < slen {
                let from = (q.shared >> 16) as usize + off;
                let n = (slen - off).min(out.len());
                out[..n].copy_from_slice(&chunk(sc).data[from..from + n]);
                done = n;
                off = 0;
            } else {
                off -= slen;
            }
        }
        // Bytes in the chunks; what lies beyond them is the reference.
        let cb = q.len as usize - slen - q.rlen as usize;
        let rskip = off.saturating_sub(cb);
        let mut ch = if off < cb { q.head } else { 0 };
        let mut skip = off + q.off as usize;
        while ch != 0 && done < out.len() {
            let k = chunk(ch);
            let len = k.len as usize;
            if skip >= len {
                skip -= len;
            } else {
                let n = (len - skip).min(out.len() - done);
                out[done..done + n].copy_from_slice(&k.data[skip..skip + n]);
                done += n;
                skip = 0;
            }
            ch = k.next;
        }
        if done < out.len() && q.rref != 0 && rskip < q.rlen as usize {
            let n = (q.rlen as usize - rskip).min(out.len() - done);
            let from = rings::cache_at(q.rref as usize - 1) + q.roff as usize + rskip;
            // SAFETY: checked against the cache when the reference was
            // queued; the ring keeps the cache mapped while any connection
            // of it lives.
            unsafe { core::ptr::copy_nonoverlapping(from as *const u8, out[done..].as_mut_ptr(), n) };
        }
    }

    /// Drop `n` bytes from the front of a queue.
    fn q_pop(&mut self, q: &mut Q, n: usize) {
        let mut n = n.min(q.len as usize);
        let (sc, slen) = q.shared();
        if sc != 0 && n > 0 {
            let k = n.min(slen);
            q.len -= k as u32;
            n -= k;
            if k == slen {
                q.shared = 0;
                self.shared_release(sc);
            } else {
                q.shared += (k as u32) << 16;
            }
        }
        // The chunks first, then the reference behind them.
        let rl = q.rlen;
        let to_ref = n.saturating_sub(q.len as usize - rl as usize);
        n -= to_ref;
        q.len -= rl;
        while n > 0 && q.head != 0 {
            let h = q.head;
            let avail = chunk(h).len as usize - q.off as usize;
            let k = avail.min(n);
            q.off += k as u32;
            q.len -= k as u32;
            n -= k;
            if q.off as usize == chunk(h).len as usize {
                if q.len == 0 && q.head == q.tail {
                    // Empty: keep nothing, so the next push starts afresh.
                    q.head = 0;
                    q.tail = 0;
                    q.off = 0;
                    self.chunk_free(h);
                } else if q.head != q.tail {
                    q.head = chunk(h).next;
                    q.off = 0;
                    self.chunk_free(h);
                }
            }
        }
        q.len += rl;
        if to_ref > 0 {
            q.roff += to_ref as u32;
            q.rlen -= to_ref as u32;
            q.len -= to_ref as u32;
            if q.rlen == 0 {
                q.rref = 0;
                q.roff = 0;
            }
        }
    }

    fn q_clear(&mut self, q: &mut Q) {
        let (sc, _) = q.shared();
        if sc != 0 {
            self.shared_release(sc);
        }
        let mut ch = q.head;
        while ch != 0 {
            let next = chunk(ch).next;
            self.chunk_free(ch);
            ch = next;
        }
        *q = Q { head: 0, tail: 0, off: 0, len: 0, shared: 0, rref: 0, roff: 0, rlen: 0 };
    }

    /// A chunk holding `data` for `write_shared`, held once (by the
    /// caller, who passes it on with `shared_hold` and lets go with
    /// `shared_release`).
    pub fn shared_new(&mut self, data: &[u8]) -> Option<u32> {
        if data.is_empty() || data.len() > CHUNK {
            return None;
        }
        let c = self.chunk_alloc()?;
        chunk(c).data[..data.len()].copy_from_slice(data);
        chunk(c).len = data.len() as u32;
        chunk(c).next = 1;
        Some(c)
    }

    pub fn shared_release(&mut self, c: u32) {
        chunk(c).next -= 1;
        if chunk(c).next == 0 {
            chunk(c).len = 0;
            self.chunk_free(c);
        }
    }

    /// Queue shared chunk `c` on connection `i` and send it. A connection
    /// with bytes already queued gets a copy instead (a shared chunk can
    /// only lead a queue).
    pub fn tcp_write_shared(&mut self, i: usize, c: u32) -> Result<(), Error> {
        let t = tcb(i);
        if !matches!(t.state, State::Established | State::CloseWait) || t.want_fin {
            return Err(Error::Dead);
        }
        let len = chunk(c).len;
        if t.sq.len != 0 || t.sq.shared != 0 {
            let mut buf = [0u8; CHUNK];
            buf[..len as usize].copy_from_slice(&chunk(c).data[..len as usize]);
            return self.tcp_write(i, &buf[..len as usize]);
        }
        chunk(c).next += 1;
        let t = tcb(i);
        t.sq.shared = c;
        t.sq.len = len;
        self.output(i);
        Ok(())
    }

    /// Queue `len` bytes at `off` of ring `r`'s file cache on connection
    /// `i` and send them; the bytes are read from the cache each time a
    /// segment is built. One reference at a time, and nothing after it
    /// until it is acknowledged.
    pub fn tcp_write_ref(&mut self, i: usize, r: usize, off: u32, len: u32) -> Result<(), Error> {
        let t = tcb(i);
        if !matches!(t.state, State::Established | State::CloseWait) || t.want_fin {
            return Err(Error::Dead);
        }
        if t.sq.rref != 0 || len == 0 {
            return Err(Error::Full);
        }
        t.sq.rref = r as u32 + 1;
        t.sq.roff = off;
        t.sq.rlen = len;
        t.sq.len += len;
        self.output(i);
        Ok(())
    }

    fn enqueue(&mut self, i: usize, data: &[u8]) -> Result<(), Error> {
        if tcb(i).sq.rref != 0 {
            // Bytes cannot go behind a reference.
            return Err(Error::Full);
        }
        if tcb(i).sq.len as usize + data.len() > SENDBUF {
            return Err(Error::Full);
        }
        self.q_push(&mut tcb(i).sq, data)
    }

    fn peek(&self, i: usize, off: usize, out: &mut [u8]) {
        Self::q_peek(&tcb(i).sq, off, out)
    }

    fn dequeue(&mut self, i: usize, n: usize) {
        self.q_pop(&mut tcb(i).sq, n)
    }

    fn queue_clear(&mut self, i: usize) {
        self.q_clear(&mut tcb(i).sq);
        self.q_clear(&mut tcb(i).rq);
        tcb(i).q_sent = 0;
    }

    // ---- Timer wheel ----------------------------------------------------

    fn timer_cancel(&mut self, i: usize) {
        let c = tcb(i);
        if c.t_slot == 0 {
            return;
        }
        let (next, prev, slot) = (c.t_next, c.t_prev, c.t_slot - 1);
        if prev != 0 {
            tcb(prev as usize - 1).t_next = next;
        } else {
            wheel()[slot as usize] = next;
        }
        if next != 0 {
            tcb(next as usize - 1).t_prev = prev;
        }
        c.t_slot = 0;
        c.t_next = 0;
        c.t_prev = 0;
        self.tcp.timers -= 1;
    }

    fn timer_link(&mut self, i: usize) {
        let due = tcb(i).t_due;
        let now = self.tcp.now_tick;
        let delta = due.wrapping_sub(now);
        let slot = if (delta as i32) <= 0 {
            DUE
        } else if delta < L0 {
            due % L0
        } else {
            let due = if delta >= L0 * (L1 - 1) { now + L0 * (L1 - 1) - 1 } else { due };
            tcb(i).t_due = due;
            L0 + (due / L0) % L1
        };
        self.timer_link_at(i, slot);
    }

    fn timer_link_at(&mut self, i: usize, slot: u32) {
        let head = wheel()[slot as usize];
        let c = tcb(i);
        c.t_slot = slot + 1;
        c.t_next = head;
        c.t_prev = 0;
        if head != 0 {
            tcb(head as usize - 1).t_prev = i as u32 + 1;
        }
        wheel()[slot as usize] = i as u32 + 1;
        self.tcp.timers += 1;
    }

    fn timer_set(&mut self, i: usize, ms: u32) {
        self.timer_cancel(i);
        // The wheel may lag the clock: count from the present.
        let now = self.tick_now().max(self.tcp.now_tick);
        tcb(i).t_due = now + (ms as u64).div_ceil(TICK_MS).max(1) as u32;
        self.timer_link(i);
        self.arm_alarm();
    }

    fn arm_alarm(&mut self) {
        if self.tcp.alarm_armed || (self.tcp.timers == 0 && self.tcp.delack_head == self.tcp.delack_tail) {
            return;
        }
        let ticks = self.timebase * TICK_MS / 1000;
        if rt::send(self.timer, REPLY_NEW, &Message::with(tag!("alarm"), [ticks, ALARM_BIT.trailing_zeros() as u64])).is_ok() {
            self.tcp.alarm_armed = true;
        }
    }

    /// The wheel's alarm went off: move every tick up to now, then handle
    /// what is due, as far as this run's budget goes.
    pub fn tcp_tick(&mut self) {
        self.tcp.alarm_armed = false;
        let target = self.tick_now();
        // After a long gap, jump; due entries still fire (they are late).
        if target.wrapping_sub(self.tcp.now_tick) > 4 * L0 {
            self.tcp.now_tick = target - 4 * L0;
        }
        while seq_lt(self.tcp.now_tick, target) {
            let t = self.tcp.now_tick + 1;
            self.tcp.now_tick = t;
            if t % L0 == 0 {
                // Cascade the next level-1 slot into level 0.
                self.relink_slot(L0 + (t / L0) % L1);
            }
            // Entries of this tick go to `DUE` (or, a lap early, stay).
            self.relink_slot(t % L0);
        }
        self.run_due();
        self.arm_alarm();
    }

    /// Take every entry out of `slot` and link it again where it belongs now.
    fn relink_slot(&mut self, slot: u32) {
        let mut e = wheel()[slot as usize];
        wheel()[slot as usize] = 0;
        while e != 0 {
            let i = e as usize - 1;
            e = tcb(i).t_next;
            let c = tcb(i);
            c.t_slot = 0;
            c.t_next = 0;
            c.t_prev = 0;
            self.tcp.timers -= 1;
            self.timer_link(i);
        }
    }

    /// Handle due timers until the budget runs out.
    pub fn run_due(&mut self) {
        // Delayed acknowledgements whose time has come.
        while self.tcp.delack_head != self.tcp.delack_tail {
            let (e, gen, due, rcv) = delack()[self.tcp.delack_head as usize % MAX_CONNS];
            if seq_lt(self.tcp.now_tick, due) {
                break;
            }
            if self.over_budget() {
                return self.want_more();
            }
            self.tcp.delack_head = self.tcp.delack_head.wrapping_add(1);
            let i = e as usize - 1;
            let c = tcb(i);
            if c.gen == gen && c.ack_delayed && c.rcv_nxt == rcv && !matches!(c.state, State::Free | State::TimeWait) {
                self.ack_now(i);
            }
        }
        loop {
            let e = wheel()[DUE as usize];
            if e == 0 {
                return;
            }
            if self.over_budget() {
                return self.want_more();
            }
            let i = e as usize - 1;
            self.timer_cancel(i);
            self.on_timer(i);
        }
    }

    fn on_timer(&mut self, i: usize) {
        let c = tcb(i);
        match c.state {
            State::Free => {}
            State::TimeWait => self.free(i, false),
            State::SynSent => {
                c.retries += 1;
                if c.retries > SYN_RETRIES {
                    return self.free(i, true);
                }
                self.tcp.retransmits += 1;
                c.rto_ms = (c.rto_ms * 2).min(MAX_RTO_MS);
                self.send_syn(i);
            }
            _ if !Self::outstanding(c) => {}
            _ => {
                c.retries += 1;
                if c.retries > MAX_RETRIES {
                    let (ip, l, r, nxt) = (c.ip, c.lport, c.rport, c.snd_nxt);
                    self.tcp_segment(ip, l, r, nxt, 0, RST, 0, &[]);
                    return self.free(i, true);
                }
                self.tcp.retransmits += 1;

                let flight = c.snd_max.wrapping_sub(c.snd_una);
                c.ssthresh = (flight / 2).max(2 * c.mss as u32);
                c.cwnd = c.mss as u32;
                c.rto_ms = (c.rto_ms * 2).min(MAX_RTO_MS);
                c.timing = false;
                c.dupacks = 0;
                // Go back to the first unacknowledged byte.
                c.snd_nxt = c.snd_una;
                c.q_sent = 0;
                c.fin_sent = false;
                self.output(i);
            }
        }
    }

    // ---- Output ---------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub fn tcp_segment(&mut self, dst: u32, sport: u16, dport: u16, seq: u32, ack: u32, flags: u8, wnd: u16, data: &[u8]) {
        let mut b = [0u8; 20 + MSS];
        let mut hl = 20;
        if flags & SYN != 0 {
            // Maximum segment size option.
            b[20] = 2;
            b[21] = 4;
            put16(&mut b, 22, MSS as u16);
            hl = 24;
        }
        let n = hl + data.len().min(MSS);
        put16(&mut b, 0, sport);
        put16(&mut b, 2, dport);
        put32(&mut b, 4, seq);
        put32(&mut b, 8, ack);
        b[12] = ((hl / 4) as u8) << 4;
        b[13] = flags;
        put16(&mut b, 14, wnd);
        b[hl..n].copy_from_slice(&data[..n - hl]);
        let sum = crate::checksum(&b[..n], crate::pseudo(MY_IP, dst, PROTO_TCP, n));
        put16(&mut b, 16, sum);
        self.ip_send(dst, PROTO_TCP, &b[..n]);
    }

    #[allow(clippy::too_many_arguments)]
    fn reset(&mut self, dst: u32, sport: u16, dport: u16, seg_seq: u32, seg_ack: u32, flags: u8, seg_len: u32) {
        if flags & ACK != 0 {
            self.tcp_segment(dst, sport, dport, seg_ack, 0, RST, 0, &[]);
        } else {
            self.tcp_segment(dst, sport, dport, 0, seg_seq.wrapping_add(seg_len), RST | ACK, 0, &[]);
        }
    }

    /// Send a segment of connection `i` with the current acknowledgement
    /// and window (the client's credit).
    fn conn_segment(&mut self, i: usize, seq: u32, flags: u8, data: &[u8]) {
        let c = tcb(i);
        c.ack_delayed = false;
        let wnd = c.credit.min(u16::MAX as u32);
        c.adv_wnd = wnd;
        c.adv_at = c.rcv_nxt;
        let (ip, l, r, rcv) = (c.ip, c.lport, c.rport, c.rcv_nxt);
        self.tcp_segment(ip, l, r, seq, rcv, flags, wnd as u16, data);
    }

    fn ack_now(&mut self, i: usize) {
        let nxt = tcb(i).snd_nxt;
        self.conn_segment(i, nxt, ACK, &[]);
    }

    fn outstanding(c: &Tcb) -> bool {
        c.state != State::Free && c.state != State::TimeWait && c.snd_una != c.snd_max
    }

    /// Send what the peer's window and the congestion window allow, then
    /// the FIN once everything else is out.
    fn output(&mut self, i: usize) {
        loop {
            let c = tcb(i);
            let win = c.peer_wnd.min(c.cwnd) as usize;
            let room = win.saturating_sub(c.q_sent as usize);
            let n = (c.sq.len as usize - c.q_sent as usize).min(c.mss as usize).min(room);
            if n == 0 {
                break;
            }
            let mut data = [0u8; MSS];
            let off = c.q_sent as usize;
            self.peek(i, off, &mut data[..n]);
            let c = tcb(i);
            let seq = c.snd_nxt;
            c.q_sent += n as u32;
            c.snd_nxt = c.snd_nxt.wrapping_add(n as u32);
            let new = seq_lt(c.snd_max, c.snd_nxt);
            if new {
                c.snd_max = c.snd_nxt;
                if !c.timing {
                    c.timing = true;
                    c.rtt_seq = c.snd_nxt;
                    c.rtt_at = self.us_now();
                }
            }
            self.tcp.data_segments += 1;
            if self.tcp.lossy != 0 && self.tcp.data_segments.is_multiple_of(self.tcp.lossy) {
                continue; // "lost" on the way, for testing
            }
            self.conn_segment(i, seq, ACK | PSH, &data[..n]);
        }
        let c = tcb(i);
        if c.want_fin && !c.fin_sent && !c.fin_acked && c.q_sent == c.sq.len {
            c.fin_sent = true;
            let seq = c.snd_nxt;
            c.snd_nxt = c.snd_nxt.wrapping_add(1);
            if seq_lt(c.snd_max, c.snd_nxt) {
                c.snd_max = c.snd_nxt;
            }
            self.conn_segment(i, seq, FIN | ACK, &[]);
        }
        let c = tcb(i);
        if Self::outstanding(c) && c.t_slot == 0 {
            let rto = c.rto_ms;
            self.timer_set(i, rto);
        }
    }

    /// Resend the first unacknowledged segment (fast retransmit).
    fn retransmit_first(&mut self, i: usize) {
        let c = tcb(i);
        let n = (c.sq.len as usize).min(c.mss as usize).min(c.snd_max.wrapping_sub(c.snd_una) as usize);
        if n == 0 {
            return;
        }
        let mut data = [0u8; MSS];
        self.peek(i, 0, &mut data[..n]);
        let una = tcb(i).snd_una;
        self.conn_segment(i, una, ACK | PSH, &data[..n]);
    }

    // ---- Events to the listener -----------------------------------------

    fn listener(&mut self, i: usize) -> &mut Listener {
        let l = tcb(i).listener as usize;
        &mut self.tcp.listeners[l]
    }

    /// Where connection `i`'s events go, and the credit they use: its
    /// route's if it has one, else its listener's.
    /// A connection a program's listener accepted and has not routed yet:
    /// its events wait for the `#route` (which the program sends once it
    /// has an actor for it), so the listener gets only `#accepted` and
    /// may hold credit for several at once.
    fn held(i: usize) -> bool {
        let c = tcb(i);
        c.route == 0 && c.owner != 0
    }

    fn target(&mut self, i: usize) -> (CapSlot, &mut i64) {
        match tcb(i).route {
            0 => {
                let l = self.listener(i);
                (l.cap, &mut l.credit)
            }
            r => {
                let r = &mut self.tcp.routes[r as usize - 1];
                (r.cap, &mut r.credit)
            }
        }
    }

    /// Use one message of the connection's listener's credit.
    fn take_credit(&mut self, i: usize) -> bool {
        if let Some(r) = self.ring_of(i) {
            return self.ring_room(r);
        }
        if Self::held(i) {
            return false;
        }
        let (_, credit) = self.target(i);
        if *credit <= 0 {
            return false;
        }
        if *credit != i64::MAX {
            *credit -= 1;
        }
        true
    }

    /// A message the credit was taken for could not be sent (the kernel
    /// said `Full`, say for the domain's kernel-memory quota): give it back.
    fn refund_credit(&mut self, i: usize) {
        if self.ring_of(i).is_some() {
            self.tcp.send_failures += 1;
            return;
        }
        let (_, credit) = self.target(i);
        if *credit != i64::MAX {
            *credit += 1;
        }
        self.tcp.send_failures += 1;
    }

    fn badge(i: usize) -> u64 {
        CONN_BADGE | (tcb(i).gen as u64) << 32 | i as u64
    }

    /// Tell the listener about acknowledged bytes now, or once it has
    /// credit again.
    fn report_sent(&mut self, i: usize, n: u32) {
        tcb(i).unreported += n;
        self.deliver(i);
    }

    /// Send the listener what connection `i` has waiting, in order: queued
    /// data, acknowledged byte counts, then `#closed`. What credit does not
    /// cover waits in the pending ring.
    fn deliver(&mut self, i: usize) {
        if let Some(r) = self.ring_of(i) {
            loop {
                let c = tcb(i);
                if c.rq.len > 0 {
                    if !self.ring_data(r, i) {
                        break;
                    }
                    continue;
                }
                if c.unreported > 0 {
                    if !self.ring_sent(r, i, c.unreported) {
                        break;
                    }
                    tcb(i).unreported = 0;
                    continue;
                }
                if c.pend_closed {
                    c.pend_closed = false;
                    self.tell_closed(i);
                }
                break;
            }
            return self.wait_pending(i);
        }
        loop {
            let c = tcb(i);
            if c.rq.len > 0 {
                if !self.take_credit(i) {
                    break;
                }
                let mut buf = [0u8; rt::abi::PAYLOAD_MAX];
                let n = (tcb(i).rq.len as usize).min(buf.len());
                Self::q_peek(&tcb(i).rq, 0, &mut buf[..n]);
                let m = Message::with(tag!("data"), [i as u64, 0, Self::badge(i)]);
                let cap = self.target(i).0;
                if let Err(e) = rt::send_buf(cap, NO_CAP, &m, &buf[..n]) {
                    self.refund_credit(i);
                    self.send_failed(i, e);
                    break;
                }
                self.q_pop(&mut tcb(i).rq, n);
                continue;
            }
            if c.unreported > 0 {
                if !self.take_credit(i) {
                    break;
                }
                let m = Message::with(tag!("sent"), [i as u64, tcb(i).unreported as u64, Self::badge(i)]);
                let cap = self.target(i).0;
                if let Err(e) = rt::send(cap, NO_CAP, &m) {
                    self.refund_credit(i);
                    self.send_failed(i, e);
                    break;
                }
                tcb(i).unreported = 0;
                continue;
            }
            if c.pend_closed {
                c.pend_closed = false;
                self.tell_closed(i);
            }
            break;
        }
        self.wait_pending(i);
    }

    /// Whatever connection `i` could not deliver waits in the pending ring.
    fn wait_pending(&mut self, i: usize) {
        let c = tcb(i);
        if (c.rq.len > 0 || c.unreported > 0 || c.pend_closed) && !c.in_pend {
            self.tcp.no_credit += 1;
            c.in_pend = true;
            let ring = pend();
            let slot = self.tcp.pend_tail as usize % ring.len();
            ring[slot] = (i as u32 + 1, c.gen);
            self.tcp.pend_tail = self.tcp.pend_tail.wrapping_add(1);
        }
    }

    /// Credit came back: deliver what waited, oldest first.
    pub fn flush_pending(&mut self) {
        let waiting = self.tcp.pend_tail.wrapping_sub(self.tcp.pend_head);
        let mut looked = 0;
        // Each entry is looked at once per call: one that cannot be
        // delivered goes to the back again.
        while self.tcp.pend_head != self.tcp.pend_tail && looked < waiting {
            looked += 1;
            if self.over_budget() {
                return self.want_more();
            }
            let ring = pend();
            let (e, gen) = ring[self.tcp.pend_head as usize % ring.len()];
            let i = e as usize - 1;
            let c = tcb(i);
            if c.gen != gen || c.state == State::Free || !c.in_pend {
                self.tcp.pend_head = self.tcp.pend_head.wrapping_add(1);
                continue;
            }
            self.tcp.pend_head = self.tcp.pend_head.wrapping_add(1);
            let ready = match self.ring_of(i) {
                Some(r) => self.ring_room(r),
                None => *self.target(i).1 > 0,
            };
            if !ready {
                // Its listener still has no room: to the back, so that
                // others' listeners are not held up behind it.
                let ring = pend();
                ring[self.tcp.pend_tail as usize % ring.len()] = (e, gen);
                self.tcp.pend_tail = self.tcp.pend_tail.wrapping_add(1);
                continue;
            }
            tcb(i).in_pend = false;
            self.deliver(i);
        }
    }

    fn tell_closed(&mut self, i: usize) {
        if let Some(r) = self.ring_of(i) {
            return self.ring_closed(r, i);
        }
        if Self::held(i) {
            tcb(i).pend_closed = true;
            return self.wait_pending(i);
        }
        let (cap, credit) = self.target(i);
        if *credit != i64::MAX {
            *credit -= 1;
        }
        let _ = rt::send(cap, NO_CAP, &Message::with(tag!("closed"), [i as u64, 0, Self::badge(i)]));
    }

    /// An event for connection `i` could not be sent. If it has a holder
    /// of its own and that holder is gone (a program that ended without
    /// closing it), reset the connection at the end of this handler run:
    /// nobody is left to read or close it.
    fn send_failed(&mut self, i: usize, e: Error) {
        let c = tcb(i);
        // A program's connection (one it opened, or one its listener
        // accepted) has nobody else to close it either.
        if e != Error::Dead || (c.route == 0 && c.owner == 0) || c.doomed {
            return;
        }
        c.doomed = true;
        let t = &mut self.tcp;
        if t.doomed_n < MAX_DOOMED {
            t.doomed[t.doomed_n] = (i as u32 + 1, c.gen);
            t.doomed_n += 1;
        }
    }

    /// Reset the connections whose holder died (`send_failed`). One that
    /// did not fit the list stays doomed and is reset by its next event.
    pub fn reap(&mut self) {
        while self.tcp.doomed_n > 0 {
            self.tcp.doomed_n -= 1;
            let (k, gen) = self.tcp.doomed[self.tcp.doomed_n];
            let i = k as usize - 1;
            let c = tcb(i);
            if c.gen != gen || !c.doomed || c.state == State::Free {
                continue;
            }
            self.orphan(i);
        }
    }

    /// Reset connection `i` at once, with RST if it was not already in
    /// TIME-WAIT: nobody is left to read or close it.
    fn orphan(&mut self, i: usize) {
        let c = tcb(i);
        if c.state == State::Free {
            return;
        }
        c.doomed = true;
        if c.state != State::TimeWait {
            let (ip, l, r, nxt) = (c.ip, c.lport, c.rport, c.snd_nxt);
            self.tcp_segment(ip, l, r, nxt, 0, RST, 0, &[]);
        }
        self.tcp.orphans += 1;
        self.free(i, false);
    }

    /// Reset every live connection matching `pred`.
    fn orphan_where(&mut self, pred: impl Fn(&Tcb) -> bool) {
        for i in 0..MAX_CONNS {
            let hit = {
                let c = tcb(i);
                c.state != State::Free && !c.doomed && pred(c)
            };
            if hit {
                self.orphan(i);
            }
        }
    }

    /// `#down` from a monitor we registered: reset the connections whose
    /// holder (or listener) actor has died, without waiting for an event.
    pub fn holder_down(&mut self, watch: u64) {
        if watch == 0 {
            return;
        }
        for o in 0..MAX_OWNERS {
            if self.tcp.owners[o].watch == watch {
                self.tcp.owners[o].watch = 0;
                self.orphan_where(|c| c.owner as usize == o + 1);
            }
        }
        for r in 0..MAX_ROUTES {
            if self.tcp.routes[r].cap != NO_CAP && self.tcp.routes[r].watch == watch {
                self.tcp.routes[r].watch = 0;
                self.orphan_where(|c| c.route as usize == r + 1);
            }
        }
        for l in 0..MAX_LISTENERS {
            if self.tcp.listeners[l].cap != NO_CAP && self.tcp.listeners[l].watch == watch {
                let port = self.tcp.listeners[l].port;
                self.unlisten(l);
                self.orphan_where(|c| c.listener as usize == l && c.lport == port);
            }
        }
    }

    fn free(&mut self, i: usize, tell: bool) {
        let c = tcb(i);
        if c.state == State::Free {
            return;
        }
        let was_open = c.state != State::TimeWait;
        let syn_sent = c.state == State::SynSent;
        self.timer_cancel(i);
        self.hash_remove(i);
        self.queue_clear(i);
        if syn_sent {
            // Never established: the asker hears, the holder does not.
            if let Some(reply) = self.take_connect(i) {
                let _ = rt::send(reply, NO_CAP, &Message::with(tag!("error"), [Error::Dead.code() as u64]));
                let _ = rt::drop_cap(reply);
            }
            self.tcp.closed += 1;
        } else if was_open {
            self.tcp.closed += 1;
            if tell {
                self.tell_closed(i);
            }
        }
        self.unroute(i);
        let c = tcb(i);
        if c.owner > 0 {
            let o = &mut self.tcp.owners[c.owner as usize - 1];
            o.conns = o.conns.saturating_sub(1);
            c.owner = 0;
        }
        c.state = State::Free;
        c.in_pend = false;
        c.sq.head = self.tcp.conn_free;
        self.tcp.conn_free = i as u32 + 1;
        self.tcp.open -= 1;
    }

    // ---- Input ----------------------------------------------------------

    fn cookie(&self, ip: u32, rport: u16, lport: u16, isn: u32, t: u32) -> u32 {
        let k = (ip as u64) << 32 | (rport as u64) << 16 | lport as u64;
        let h = mix(k ^ self.tcp.secret ^ mix((isn as u64) << 8 | t as u64));
        (h as u32) & 0x01ff_ffff
    }

    /// Our sequence number for a SYN: 5 bits of a 64-second counter, 2
    /// bits of MSS, 25 bits of keyed hash.
    fn syn_cookie(&self, ip: u32, rport: u16, lport: u16, isn: u32, mss_idx: u32) -> u32 {
        let t = (self.ms_now() >> 16) as u32 & 31;
        t << 27 | mss_idx << 25 | self.cookie(ip, rport, lport, isn, t)
    }

    /// The MSS a returning cookie carries, if it is one of ours and recent.
    fn check_cookie(&self, ip: u32, rport: u16, lport: u16, isn: u32, cookie: u32) -> Option<u16> {
        let now = (self.ms_now() >> 16) as u32 & 31;
        let t = cookie >> 27;
        if t != now && t != (now + 31) & 31 {
            return None;
        }
        if cookie & 0x01ff_ffff != self.cookie(ip, rport, lport, isn, t) {
            return None;
        }
        Some(COOKIE_MSS[(cookie >> 25 & 3) as usize])
    }

    fn listener_for(&self, port: u16) -> Option<usize> {
        self.tcp.listeners.iter().position(|l| l.port == port && l.cap != NO_CAP)
    }

    pub fn tcp_input(&mut self, src: u32, b: &[u8]) {
        if b.len() < 20 || crate::checksum(b, crate::pseudo(src, MY_IP, PROTO_TCP, b.len())) != 0 {
            return;
        }
        let (sport, dport) = (be16(b, 0), be16(b, 2));
        let (seq, ack) = (be32(b, 4), be32(b, 8));
        let off = (b[12] >> 4) as usize * 4;
        let flags = b[13];
        if off < 20 || off > b.len() {
            return;
        }
        let wnd = be16(b, 14) as u32;
        let data = &b[off..];
        let seg_len = data.len() as u32 + (flags & SYN != 0) as u32 + (flags & FIN != 0) as u32;
        let i = match self.lookup(src, sport, dport) {
            Some(i) => i,
            None => {
                if flags & RST != 0 {
                    return;
                }
                if flags & SYN != 0 && flags & ACK == 0 {
                    return self.syn(src, sport, dport, seq, &b[20..off]);
                }
                if flags & (SYN | FIN) == 0 && flags & ACK != 0 {
                    match self.cookie_ack(src, sport, dport, seq, ack, wnd) {
                        Some(i) => i,
                        None => return,
                    }
                } else {
                    return self.reset(src, dport, sport, seq, ack, flags, seg_len);
                }
            }
        };
        if tcb(i).state == State::SynSent {
            return self.syn_sent(i, seq, ack, flags, wnd, &b[20..off]);
        }
        if flags & RST != 0 {
            return self.free(i, true);
        }
        let c = tcb(i);
        if c.state == State::TimeWait {
            // A FIN again: our last ACK was lost.
            if flags & FIN != 0 {
                self.ack_now(i);
                self.timer_set(i, TIME_WAIT_MS);
            }
            return;
        }
        if flags & SYN != 0 {
            // The peer did not see our acknowledgement: send it again.
            return self.ack_now(i);
        }
        if flags & ACK == 0 {
            return;
        }
        let old_wnd = c.peer_wnd;
        c.peer_wnd = wnd;
        // Acknowledgement.
        if seq_lt(c.snd_una, ack) && seq_le(ack, c.snd_max) {
            let n = ack.wrapping_sub(c.snd_una);
            c.snd_una = ack;
            c.retries = 0;
            c.dupacks = 0;
            // Our FIN is the last sequence number, once it has been sent.
            let mut data_acked = n as usize;
            if c.fin_sent && ack == c.snd_max && c.want_fin {
                c.fin_acked = true;
                data_acked -= 1;
            }
            let data_acked = data_acked.min(c.sq.len as usize);
            if c.timing && seq_le(c.rtt_seq, ack) {
                c.timing = false;
                let r = self.us_now().wrapping_sub(c.rtt_at);
                let c = tcb(i);
                if c.srtt_us == 0 {
                    c.srtt_us = r;
                    c.rttvar_us = r / 2;
                } else {
                    let err = c.srtt_us.abs_diff(r);
                    c.rttvar_us = (3 * c.rttvar_us + err) / 4;
                    c.srtt_us = (7 * c.srtt_us + r) / 8;
                }
                c.rto_ms = ((c.srtt_us + (4 * c.rttvar_us).max(10_000)) / 1000).clamp(MIN_RTO_MS, MAX_RTO_MS);
            }
            let c = tcb(i);
            let mss = c.mss as u32;
            if c.cwnd < c.ssthresh {
                c.cwnd += (n).min(mss);
            } else {
                c.cwnd += (mss * mss / c.cwnd.max(1)).max(1);
            }
            c.cwnd = c.cwnd.min(1 << 20);
            self.dequeue(i, data_acked);
            let c = tcb(i);
            c.q_sent = c.q_sent.saturating_sub(data_acked as u32);
            // After going back, the peer may have had the later segments.
            if seq_lt(c.snd_nxt, ack) {
                c.snd_nxt = ack;
                c.q_sent = ack.wrapping_sub(c.snd_una).min(c.sq.len);
            }
            if Self::outstanding(c) {
                let rto = c.rto_ms;
                self.timer_set(i, rto);
            } else {
                self.timer_cancel(i);
            }
            if data_acked > 0 {
                self.report_sent(i, data_acked as u32);
            }
            if tcb(i).fin_acked && tcb(i).peer_fin {
                return self.finish(i);
            }
        } else if ack == c.snd_una && data.is_empty() && flags & FIN == 0 && Self::outstanding(c) && wnd == old_wnd {
            c.dupacks = c.dupacks.saturating_add(1);
            if c.dupacks == 3 {
                let flight = c.snd_max.wrapping_sub(c.snd_una);
                c.ssthresh = (flight / 2).max(2 * c.mss as u32);
                c.cwnd = c.ssthresh;
                c.timing = false;
                self.tcp.fast_retransmits += 1;
                self.retransmit_first(i);
            }
        }
        // Data, in order only, and only what fits the window we offered.
        // Straight to the listener if nothing is queued and it has credit;
        // otherwise into the receive queue (it is within our window, so we
        // acknowledge it) until it has.
        let mut ack_needed = false;
        let c = tcb(i);
        if !data.is_empty() {
            ack_needed = true;
            if seq == c.rcv_nxt && !c.peer_fin && data.len() <= c.credit as usize {
                let mut taken = false;
                if c.rq.len == 0 && self.ring_of(i).is_none() && self.take_credit(i) {
                    let cap = self.target(i).0;
                    let m = Message::with(tag!("data"), [i as u64, 0, Self::badge(i)]);
                    taken = match rt::send_buf(cap, NO_CAP, &m, data) {
                        Ok(_) => true,
                        Err(e) => {
                            self.refund_credit(i);
                            self.send_failed(i, e);
                            false
                        }
                    };
                }
                if !taken && self.q_push(&mut tcb(i).rq, data).is_ok() {
                    taken = true;
                    self.deliver(i);
                }
                if taken {
                    let c = tcb(i);
                    c.rcv_nxt = c.rcv_nxt.wrapping_add(data.len() as u32);
                    c.credit -= data.len() as u32;
                }
            }
        }
        let c = tcb(i);
        if flags & FIN != 0 && seq.wrapping_add(data.len() as u32) == c.rcv_nxt && !c.peer_fin {
            c.rcv_nxt = c.rcv_nxt.wrapping_add(1);
            c.peer_fin = true;
            ack_needed = true;
            if c.state == State::Established {
                c.state = State::CloseWait;
            }
            if c.rq.len > 0 {
                c.pend_closed = true;
                self.deliver(i);
            } else {
                self.tell_closed(i);
            }
        }
        let c = tcb(i);
        if ack_needed {
            if flags & FIN != 0 || c.ack_delayed || c.state != State::Established {
                // A FIN, or a second segment unacknowledged: now.
                self.ack_now(i);
            } else {
                self.delay_ack(i);
            }
        }
        let c = tcb(i);
        if c.fin_acked && c.peer_fin {
            return self.finish(i);
        }
        self.output(i);
    }

    /// Acknowledge connection `i`'s data with the next segment we send, or
    /// after `DELACK_TICKS` at the latest.
    fn delay_ack(&mut self, i: usize) {
        if self.tcp.delack_tail.wrapping_sub(self.tcp.delack_head) as usize >= MAX_CONNS {
            return self.ack_now(i);
        }
        let c = tcb(i);
        c.ack_delayed = true;
        let due = self.tick_now().wrapping_add(DELACK_TICKS);
        delack()[self.tcp.delack_tail as usize % MAX_CONNS] = (i as u32 + 1, c.gen, due, c.rcv_nxt);
        self.tcp.delack_tail = self.tcp.delack_tail.wrapping_add(1);
        self.arm_alarm();
    }

    /// Both FINs are acknowledged: free the record, after a TIME-WAIT if
    /// ours came first.
    fn finish(&mut self, i: usize) {
        let c = tcb(i);
        if c.closed_first {
            self.tcp.closed += 1;
            c.state = State::TimeWait;
            self.timer_set(i, TIME_WAIT_MS);
        } else {
            self.free(i, false);
        }
    }

    /// A SYN for a port with a listener: answer with a cookie, keep nothing.
    fn syn(&mut self, src: u32, sport: u16, dport: u16, seq: u32, opts: &[u8]) {
        if self.listener_for(dport).is_none() {
            return self.reset(src, dport, sport, seq, 0, SYN, 1);
        }
        let peer_mss = peer_mss(opts);
        let idx = COOKIE_MSS.iter().rposition(|&m| m <= peer_mss).unwrap_or(0) as u32;
        let iss = self.syn_cookie(src, sport, dport, seq, idx);
        self.tcp.cookies_sent += 1;
        self.tcp_segment(src, dport, sport, iss, seq.wrapping_add(1), SYN | ACK, WINDOW as u16, &[]);
    }

    // ---- Active open (`#connect`) ----------------------------------------

    /// `#connect(ip, port)` with caps [holder] and a continuation: open a
    /// connection to `ip:port`. Its events go to `holder`, as if routed
    /// there (`#route`), with route credit. The continuation gets `#ok(conn,
    /// ip, port, badge)` with the connection capability once the handshake
    /// is done, or `#error(Dead)` after a reset or `SYN_RETRIES`
    /// retransmissions. A failure to start answers at once.
    ///
    /// `owner` is the badge of a program client (`PROGRAM_BADGE`), which
    /// may have `OWNER_CONNS` connections open at once.
    pub fn tcp_connect(&mut self, ip: u32, port: u16, holder: CapSlot, reply: CapSlot, owner: Option<u64>) -> Result<(), Error> {
        if reply == NO_CAP || holder == NO_CAP || port == 0 {
            return Err(Error::BadCap);
        }
        let slot = self.tcp.connects.iter().position(|c| c.conn == 0).ok_or(Error::Full)?;
        let (owner, badge) = match owner {
            None => (0, 0),
            Some(b) => {
                let o = self.tcp.owners.iter().position(|o| o.conns > 0 && o.badge == b).or_else(|| self.tcp.owners.iter().position(|o| o.conns == 0)).ok_or(Error::Full)?;
                if self.tcp.owners[o].conns >= OWNER_CONNS {
                    return Err(Error::Full);
                }
                (o + 1, b)
            }
        };
        let route = self.tcp.routes.iter().position(|r| r.cap == NO_CAP).ok_or(Error::Full)?;
        // A local port no connection to this peer uses.
        let mut lport = 0;
        for _ in 0..16384 {
            let p = EPHEMERAL + self.tcp.next_port % 16384;
            self.tcp.next_port = self.tcp.next_port.wrapping_add(1);
            if self.lookup(ip, port, p).is_none() && self.listener_for(p).is_none() {
                lport = p;
                break;
            }
        }
        if lport == 0 {
            return Err(Error::Full);
        }
        let holder = rt::keep(holder)?;
        let reply = match rt::keep(reply) {
            Ok(r) => r,
            Err(e) => {
                let _ = rt::drop_cap(holder);
                return Err(e);
            }
        };
        let Some(i) = self.conn_alloc() else {
            let _ = rt::drop_cap(holder);
            let _ = rt::drop_cap(reply);
            return Err(Error::Full);
        };
        let watch = if owner == 0 { self.tcp.watch(holder) } else { 0 };
        self.tcp.routes[route] = Route { cap: holder, credit: ROUTE_CREDIT, watch };
        self.tcp.routed += 1;
        let iss = mix(self.tcp.secret ^ rt::time() ^ (i as u64) << 40) as u32;
        let c = tcb(i);
        c.state = State::SynSent;
        c.route = route as u8 + 1;
        if owner > 0 {
            let fresh = self.tcp.owners[owner - 1].badge != badge;
            if fresh {
                self.tcp.owners[owner - 1].badge = badge;
                self.tcp.owners[owner - 1].watch = 0;
            }
            self.tcp.owners[owner - 1].conns += 1;
            if self.tcp.owners[owner - 1].watch == 0 {
                let watch = self.tcp.watch(holder);
                self.tcp.owners[owner - 1].watch = watch;
            }
            tcb(i).owner = owner as u8;
        }
        c.ip = ip;
        c.rport = port;
        c.lport = lport;
        c.snd_una = iss;
        c.snd_nxt = iss.wrapping_add(1);
        c.snd_max = c.snd_nxt;
        c.credit = WINDOW as u32;
        c.adv_wnd = WINDOW as u32;
        c.mss = MSS as u16;
        c.rto_ms = INIT_RTO_MS;
        let gen = c.gen;
        self.tcp.connects[slot] = Connect { conn: i as u32 + 1, gen, reply };
        self.hash_insert(i);
        self.send_syn(i);
        Ok(())
    }

    /// Our SYN for connection `i`, and its retransmission timer.
    fn send_syn(&mut self, i: usize) {
        let c = tcb(i);
        let (ip, l, r, iss, rto) = (c.ip, c.lport, c.rport, c.snd_una, c.rto_ms);
        self.tcp_segment(ip, l, r, iss, 0, SYN, WINDOW as u16, &[]);
        self.timer_set(i, rto);
    }

    /// Take the continuation of connection `i`'s `#connect`, if it waits.
    fn take_connect(&mut self, i: usize) -> Option<CapSlot> {
        let gen = tcb(i).gen;
        let c = self.tcp.connects.iter_mut().find(|c| c.conn == i as u32 + 1 && c.gen == gen)?;
        c.conn = 0;
        Some(core::mem::replace(&mut c.reply, NO_CAP))
    }

    /// A segment for a connection in `SynSent`: a SYN-ACK for our SYN
    /// completes the handshake; a reset for it ends the attempt.
    fn syn_sent(&mut self, i: usize, seq: u32, ack: u32, flags: u8, wnd: u32, opts: &[u8]) {
        let c = tcb(i);
        let ours = flags & ACK != 0 && ack == c.snd_max;
        if flags & ACK != 0 && !ours {
            let (ip, l, r) = (c.ip, c.lport, c.rport);
            if flags & RST == 0 {
                self.tcp_segment(ip, l, r, ack, 0, RST, 0, &[]);
            }
            return;
        }
        if flags & RST != 0 {
            if ours {
                self.free(i, true);
            }
            return;
        }
        if flags & SYN == 0 || !ours {
            return;
        }
        let mss = peer_mss(opts);
        let c = tcb(i);
        c.state = State::Established;
        c.rcv_nxt = seq.wrapping_add(1);
        c.snd_una = ack;
        c.snd_nxt = ack;
        c.snd_max = ack;
        c.peer_wnd = wnd;
        c.mss = mss.min(MSS as u16);
        c.cwnd = 10 * c.mss as u32;
        c.ssthresh = 64 * 1024;
        c.retries = 0;
        c.rto_ms = INIT_RTO_MS;
        self.timer_cancel(i);
        self.ack_now(i);
        let Some(reply) = self.take_connect(i) else { return };
        let c = tcb(i);
        let (ip, port) = (c.ip, c.rport);
        let sent = match rt::mint(self.me, Self::badge(i), rights::SEND | rights::GRANT) {
            Ok(cap) => {
                let mut m = Message::with(tag!("ok"), [i as u64, ip as u64, port as u64, Self::badge(i)]);
                m.caps[0] = cap;
                let sent = rt::send(reply, NO_CAP, &m).is_ok();
                let _ = rt::drop_cap(cap);
                sent
            }
            Err(_) => false,
        };
        let _ = rt::drop_cap(reply);
        if sent {
            self.tcp.connected += 1;
        } else {
            // Nobody holds the connection: reset it.
            let c = tcb(i);
            let (l, nxt) = (c.lport, c.snd_nxt);
            self.tcp_segment(ip, l, port, nxt, 0, RST, 0, &[]);
            self.free(i, false);
        }
    }

    /// The ACK that completes a handshake: if it carries a valid cookie
    /// and the listener has room, make the connection and hand the
    /// listener a capability for it.
    fn cookie_ack(&mut self, src: u32, sport: u16, dport: u16, seq: u32, ack: u32, wnd: u32) -> Option<usize> {
        let iss = ack.wrapping_sub(1);
        let peer_isn = seq.wrapping_sub(1);
        let Some(mss) = self.check_cookie(src, sport, dport, peer_isn, iss) else {
            self.tcp.cookies_bad += 1;
            self.reset(src, dport, sport, seq, ack, ACK, 0);
            return None;
        };
        let l = self.listener_for(dport)?;
        let ring = self.tcp.listeners[l].ring;
        let room = if ring != NO_RING { self.ring_accepts(ring as usize) } else { self.tcp.listeners[l].credit > 0 };
        // A program's listener: room in its connection limit too.
        let owner = match self.tcp.listeners[l].owner {
            0 => None,
            b => Some((self.owner_slot(b), b)),
        };
        if !room || owner.is_some_and(|(o, _)| o.is_none()) {
            // No room to tell the listener: let the peer try again.
            self.tcp.no_credit += 1;
            return None;
        }
        let i = self.conn_alloc()?;
        if let Some((Some(o), b)) = owner {
            let ow = &mut self.tcp.owners[o];
            if ow.badge != b {
                ow.badge = b;
                ow.watch = 0;
            }
            ow.conns += 1;
            tcb(i).owner = o as u8 + 1;
        }
        let c = tcb(i);
        c.state = State::Established;
        c.ip = src;
        c.rport = sport;
        c.lport = dport;
        c.listener = l as u8;
        c.snd_una = ack;
        c.snd_nxt = ack;
        c.snd_max = ack;
        c.rcv_nxt = seq;
        c.peer_wnd = wnd;
        c.credit = WINDOW as u32;
        c.adv_wnd = WINDOW as u32;
        c.adv_at = seq;
        c.mss = mss.min(MSS as u16);
        c.cwnd = 10 * c.mss as u32;
        c.ssthresh = 64 * 1024;
        c.rto_ms = INIT_RTO_MS;
        self.hash_insert(i);
        self.tcp.accepted += 1;
        if ring != NO_RING {
            if !self.ring_accepted(ring as usize, i) {
                self.tcp.accepted -= 1;
                self.free(i, false);
                self.tcp.closed -= 1;
                return None;
            }
            return Some(i);
        }
        let _ = self.take_credit(i);
        let Ok(cap) = rt::mint(self.me, Self::badge(i), rights::SEND | rights::GRANT) else {
            self.tcp_segment(src, dport, sport, ack, 0, RST, 0, &[]);
            self.free(i, false);
            return None;
        };
        let mut m = Message::with(tag!("accepted"), [i as u64, src as u64, sport as u64, Self::badge(i)]);
        m.caps[0] = cap;
        let listener = self.tcp.listeners[l].cap;
        let sent = rt::send(listener, NO_CAP, &m);
        let _ = rt::drop_cap(cap);
        if sent == Err(Error::Dead) && self.tcp.listeners[l].owner != 0 {
            // A program's listener that died: the port is free again.
            self.unlisten(l);
        }
        if sent.is_err() {
            // The listener never heard of it: undo, and let the peer's
            // next segment try again.
            self.refund_credit(i);
            self.tcp.accepted -= 1;
            self.free(i, false);
            self.tcp.closed -= 1;
            return None;
        }
        Some(i)
    }

    // ---- Requests through connection capabilities ------------------------

    /// The connection a badge names, if it still exists.
    pub fn conn_of(badge: u64) -> Option<usize> {
        let i = (badge & 0xffff_ffff) as usize;
        let gen = (badge >> 32 & 0xffff) as u16;
        (i < MAX_CONNS && tcb(i).gen == gen && !matches!(tcb(i).state, State::Free | State::TimeWait)).then_some(i)
    }

    pub fn tcp_write(&mut self, i: usize, data: &[u8]) -> Result<(), Error> {
        let c = tcb(i);
        if !matches!(c.state, State::Established | State::CloseWait) || c.want_fin {
            return Err(Error::Dead);
        }
        self.enqueue(i, data)?;
        self.output(i);
        Ok(())
    }

    /// `#read(n)`: the client has dealt with `n` more bytes.
    pub fn tcp_read(&mut self, i: usize, n: u64) {
        let c = tcb(i);
        c.credit = (c.credit as u64 + n).min(u16::MAX as u64) as u32;
        // Tell a peer we had slowed down that it may go on: the window it
        // still sees is what we last offered less what it sent since.
        // (Waiting for a delayed acknowledgement here stalls a sender that
        // has used its window for 100 ms.)
        let left = c.adv_wnd.saturating_sub(c.rcv_nxt.wrapping_sub(c.adv_at));
        if left < WINDOW as u32 / 2 && c.credit >= WINDOW as u32 / 2 {
            self.ack_now(i);
        }
    }

    pub fn tcp_close(&mut self, i: usize) {
        let c = tcb(i);
        if matches!(c.state, State::Established | State::CloseWait) {
            c.want_fin = true;
            if !c.peer_fin {
                c.closed_first = true;
            }
            c.state = State::Closing;
            self.output(i);
        }
    }

    /// `#route` through connection `i`'s capability, with caps [holder]:
    /// its `#data`, `#sent` and `#closed` go to `holder` from now on, with
    /// `ROUTE_CREDIT` messages of credit of its own. Routing again moves
    /// them once more. Not for connections that belong to a socket ring.
    pub fn tcp_route(&mut self, i: usize, holder: CapSlot) -> Result<(), Error> {
        if self.ring_of(i).is_some() || holder == NO_CAP {
            return Err(Error::BadCap);
        }
        let r = match tcb(i).route {
            0 => self.tcp.routes.iter().position(|r| r.cap == NO_CAP).ok_or(Error::Full)?,
            r => r as usize - 1,
        };
        let cap = rt::keep(holder)?;
        let old = core::mem::replace(&mut self.tcp.routes[r], Route { cap, credit: ROUTE_CREDIT, watch: 0 });
        if old.cap != NO_CAP {
            let _ = rt::drop_cap(old.cap);
        }
        tcb(i).route = r as u8 + 1;
        self.tcp.routed += 1;
        // Anything that waited for the listener's credit may go now.
        self.deliver(i);
        Ok(())
    }

    /// `#credit(0, n)` through a routed connection's capability.
    pub fn route_credit(&mut self, i: usize, n: u64) {
        if let r @ 1.. = tcb(i).route {
            let c = &mut self.tcp.routes[r as usize - 1].credit;
            *c = c.saturating_add(n.min(i64::MAX as u64) as i64);
            self.flush_pending();
        }
    }

    /// The connection is gone: its route's holder is dropped.
    fn unroute(&mut self, i: usize) {
        if let r @ 1.. = tcb(i).route {
            let route = core::mem::replace(&mut self.tcp.routes[r as usize - 1], Route { cap: NO_CAP, credit: 0, watch: 0 });
            let _ = rt::drop_cap(route.cap);
            tcb(i).route = 0;
        }
    }

    /// Routes in use.
    pub fn routes_used(&self) -> u64 {
        self.tcp.routes.iter().filter(|r| r.cap != NO_CAP).count() as u64
    }

    /// `#listen(port, credit)` with caps [listener]. `owner` is the
    /// badge of a program client (`PROGRAM_BADGE | LISTEN_BADGE`), whose
    /// connections count against its `OWNER_CONNS`. A port that a
    /// program listens on is refused with `Full` unless that program has
    /// died (a `#listener` notice to it fails): then the new listener
    /// takes the port over. A program may not take a port the system
    /// listens on.
    pub fn tcp_listen(&mut self, port: u16, cap: CapSlot, credit: u64, owner: u64) -> Result<(), Error> {
        if cap == NO_CAP {
            return Err(Error::BadCap);
        }
        if let Some(l) = self.listener_for(port) {
            let old = &self.tcp.listeners[l];
            if old.owner != 0 {
                if rt::send(old.cap, NO_CAP, &Message::with(tag!("listener"), [port as u64])) != Err(Error::Dead) {
                    return Err(Error::Full);
                }
                self.unlisten(l);
            } else if owner != 0 {
                // The system's own port.
                return Err(Error::Full);
            }
        }
        let slot = self.tcp.listeners.iter().position(|l| l.cap == NO_CAP).ok_or(Error::Full)?;
        let cap = rt::keep(cap)?;
        let watch = self.tcp.watch(cap);
        self.tcp.listeners[slot] = Listener { port, cap, credit: if credit == 0 { i64::MAX } else { credit as i64 }, ring: NO_RING, owner, watch };
        Ok(())
    }

    /// Forget listener `l` (a program's that died). Its connections that
    /// were never routed elsewhere are reset by their next event.
    fn unlisten(&mut self, l: usize) {
        let old = core::mem::replace(&mut self.tcp.listeners[l], Listener { port: 0, cap: NO_CAP, credit: 0, ring: NO_RING, owner: 0, watch: 0 });
        let _ = rt::drop_cap(old.cap);
    }

    /// The owner slot for program badge `b`: the one it has, or a free
    /// one; `None` if it has `OWNER_CONNS` already or no slot is free.
    fn owner_slot(&self, b: u64) -> Option<usize> {
        let o = self.tcp.owners.iter().position(|o| o.badge == b && (o.conns > 0 || o.watch != 0)).or_else(|| self.tcp.owners.iter().position(|o| o.conns == 0))?;
        (self.tcp.owners[o].conns < OWNER_CONNS).then_some(o)
    }

    /// `#credit(port, n)` from a listener.
    pub fn tcp_credit(&mut self, port: u16, n: u64) {
        if let Some(l) = self.tcp.listeners.iter_mut().find(|l| l.port == port && l.cap != NO_CAP) {
            if l.credit != i64::MAX {
                l.credit = l.credit.saturating_add(n as i64);
            }
            self.flush_pending();
        }
    }

    pub fn chunks_used(&self) -> u32 {
        self.tcp.chunks_used
    }
}
