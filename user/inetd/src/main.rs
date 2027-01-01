//! Traditional internet small services on shard 0.
//!
//! One actor answers the classic internet ports:
//!
//! | Port | Service | RFC | TCP | UDP |
//! |------|---------|-----|-----|-----|
//! | 9 | discard | 863 | drains and closes | drops datagrams |
//! | 13 | daytime | 867 | date and time, then closes | date and time |
//! | 17 | quote of the day | 865 | one quote, then closes | one quote |
//! | 19 | chargen | 864 | printable character stream until the peer closes | one pattern datagram |
//! | 37 | time | 868 | seconds since 1900 as four big-endian bytes | the same four bytes |
//! | 79 | finger | 1288 | answers one query line and closes | |
//!
//! `echod` serves the echo service on port 7. This actor is loaded by the
//! root actor on shard 0 and restarted with it, like `echod`.
//!
//! Each TCP listener and UDP socket is registered through a capability to
//! this actor with a badge naming its port, so its events identify their
//! service. Connections live in a small fixed table; a peer sends one
//! query line to finger, and the read window is returned as data is
//! consumed. Chargen paces its stream by the count of acknowledged bytes
//! (`#sent`) so the stack's send buffer never overflows.
//!
//! Finger has no passwd database or `.plan` files on Stage: it answers
//! with the three built-in profiles (`root`, `user`, `admin`), a list for
//! an empty query, and "no such user" otherwise. It does not forward
//! queries to another host.
#![no_std]
#![no_main]

use core::fmt::Write;

use rt::abi::{rights, tag, CapSlot, Delivery, Message, NO_CAP, REPLY_NEW};
use rt::calendar::{civil, now_ns, MONTHS, WEEKDAYS};
use rt::println;

const PORT_DISCARD: u16 = 9;
const PORT_DAYTIME: u16 = 13;
const PORT_QOTD: u16 = 17;
const PORT_CHARGEN: u16 = 19;
const PORT_TIME: u16 = 37;
const PORT_FINGER: u16 = 79;

const PORTS: [u16; 6] = [PORT_DISCARD, PORT_DAYTIME, PORT_QOTD, PORT_CHARGEN, PORT_TIME, PORT_FINGER];
const UDP_PORTS: [u16; 5] = [PORT_DISCARD, PORT_DAYTIME, PORT_QOTD, PORT_CHARGEN, PORT_TIME];
const OPENINGS: u8 = (PORTS.len() + UDP_PORTS.len()) as u8;

/// Listener credit: messages the stack may send before `#credit` returns
/// one. Small services handle one event at a time and return credit at
/// once, so this only bounds a burst.
const CREDIT: u64 = 64;
/// At most this many connections are open at once; a new one beyond that
/// is closed at once.
const SLOTS: usize = 16;
/// The longest finger query kept; a longer one is answered as a query of
/// this length.
const QUERY_MAX: usize = 128;

/// Badge bits on the capabilities this actor hands the stack to register
/// listeners and UDP binds; the low 16 bits carry the port.
const LISTEN_BADGE: u64 = 1 << 63 | 1 << 42;
const UDP_BADGE: u64 = 1 << 63 | 1 << 43;
const PORT_MASK: u64 = 0xffff;

const QOTD: &[u8] = b"Fortune favors the bold.\r\n";
const CHARGEN_LINE: usize = 72;
const CHARGEN_CHUNK: usize = 512;
const CHARGEN_HIGH_WATER: u32 = 1024;

struct Buf<const N: usize> {
    bytes: [u8; N],
    len: usize,
}

impl<const N: usize> Buf<N> {
    const fn new() -> Buf<N> {
        Buf { bytes: [0; N], len: 0 }
    }
    fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

impl<const N: usize> Write for Buf<N> {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let n = s.len().min(N - self.len);
        self.bytes[self.len..self.len + n].copy_from_slice(&s.as_bytes()[..n]);
        self.len += n;
        Ok(())
    }
}

struct Ip(u64);
impl core::fmt::Display for Ip {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        let b = (self.0 as u32).to_be_bytes();
        write!(f, "{}.{}.{}.{}", b[0], b[1], b[2], b[3])
    }
}

#[derive(Clone, Copy)]
struct Slot {
    active: bool,
    conn: u32,
    cap: CapSlot,
    port: u16,
    /// Next chargen line.
    line: u32,
    /// Chargen bytes queued at the stack and not yet acknowledged.
    pending: u32,
    /// Finger query bytes kept.
    qlen: u16,
    /// Finger answer was sent; further input is only consumed.
    answered: bool,
    query: [u8; QUERY_MAX],
}

const EMPTY_SLOT: Slot = Slot {
    active: false,
    conn: 0,
    cap: NO_CAP,
    port: 0,
    line: 0,
    pending: 0,
    qlen: 0,
    answered: false,
    query: [0; QUERY_MAX],
};

struct Inetd {
    stack: CapSlot,
    me: CapSlot,
    init: CapSlot,
    openings: u8,
    errors: u8,
    timebase: u64,
    epoch_ns: u64,
    slots: [Slot; SLOTS],
    accepted: u64,
    served: u64,
}

static mut I: Inetd = Inetd {
    stack: NO_CAP,
    me: NO_CAP,
    init: NO_CAP,
    openings: 0,
    errors: 0,
    timebase: 10_000_000,
    epoch_ns: 0,
    slots: [EMPTY_SLOT; SLOTS],
    accepted: 0,
    served: 0,
};

fn state() -> &'static mut Inetd {
    // SAFETY: one actor, one delivery at a time.
    unsafe { &mut *core::ptr::addr_of_mut!(I) }
}

fn now_seconds(i: &Inetd) -> u64 {
    now_ns(i.epoch_ns, i.timebase) / 1_000_000_000
}

fn daytime(i: &Inetd) -> Buf<64> {
    let c = civil(now_seconds(i));
    let mut b = Buf::<64>::new();
    let _ = write!(
        b,
        "{} {} {:2} {:02}:{:02}:{:02} {}\r\n",
        WEEKDAYS[c.weekday as usize],
        MONTHS[(c.month - 1) as usize],
        c.day,
        c.hour,
        c.minute,
        c.second,
        c.year
    );
    b
}

fn time_seconds(i: &Inetd) -> u32 {
    // RFC 868 counts seconds from 1900-01-01, 2,208,988,800 before Unix.
    (now_seconds(i) + 2_208_988_800) as u32
}

/// Fill `out` with consecutive 72-character printable lines, each line
/// starting one character later in the ASCII sequence.
fn chargen_lines(mut line: u32, out: &mut [u8]) -> usize {
    let mut n = 0;
    while n + CHARGEN_LINE + 1 <= out.len() {
        for k in 0..CHARGEN_LINE {
            out[n + k] = b'!' + ((line as usize + k) % 94) as u8;
        }
        out[n + CHARGEN_LINE] = b'\n';
        n += CHARGEN_LINE + 1;
        line = line.wrapping_add(1);
    }
    n
}

fn chargen_datagram(seed: u32, out: &mut [u8]) -> usize {
    let len = (80 + (seed as usize % 432)).min(out.len());
    let filled = chargen_lines(seed, &mut out[..len]);
    for (k, b) in out.iter_mut().enumerate().skip(filled) {
        *b = b'!' + ((seed as usize + k) % 94) as u8;
    }
    len
}

fn finger_answer(q: &[u8], out: &mut Buf<512>) {
    let q = core::str::from_utf8(q).unwrap_or("?").trim();
    if q.is_empty() {
        let _ = out.write_str("Login   Name                 Project\r\n");
        let _ = out.write_str("root    Stage root actor     Stage actor microkernel\r\n");
        let _ = out.write_str("user    Stage user profile   interactive shell\r\n");
        let _ = out.write_str("admin   Stage admin profile  system administration\r\n");
        return;
    }
    if q.contains('@') {
        let _ = out.write_str("finger: forwarding to another host is not supported\r\n");
        return;
    }
    let profile = if q.eq_ignore_ascii_case("root") {
        Some(("root", "Stage root actor", "Stage actor microkernel", "  Start with `help`; the docs and `run hello` show the rest.\r\n"))
    } else if q.eq_ignore_ascii_case("user") {
        Some(("user", "Stage user profile", "interactive shell", "  A user-profile shell may list the disk and run programs.\r\n"))
    } else if q.eq_ignore_ascii_case("admin") {
        Some(("admin", "Stage admin profile", "system administration", "  An admin shell may also revoke capabilities and crash services.\r\n"))
    } else {
        None
    };
    match profile {
        Some((login, name, project, plan)) => {
            let _ = write!(out, "Login: {}\r\nName: {}\r\nProject: {}\r\nPlan:\r\n{}", login, name, project, plan);
        }
        None => {
            let _ = write!(out, "finger: {}: no such user.\r\n", q);
        }
    }
}

fn credit(i: &mut Inetd, port: u16) {
    let _ = rt::send(i.stack, NO_CAP, &Message::with(tag!("credit"), [port as u64, 1]));
}

fn find(i: &Inetd, conn: u32) -> Option<usize> {
    i.slots.iter().position(|s| s.active && s.conn == conn)
}

fn connect_tcp(i: &mut Inetd, port: u16, d: &Delivery) {
    let conn = d.data[0] as u32;
    let Ok(cap) = rt::keep(d.caps[0]) else { return };
    let Some(s) = i.slots.iter().position(|s| !s.active) else {
        let _ = rt::send(cap, NO_CAP, &Message::new(tag!("close")));
        let _ = rt::drop_cap(cap);
        return;
    };
    i.slots[s] = Slot { active: true, conn, cap, port, ..EMPTY_SLOT };
    i.accepted += 1;
    if i.accepted <= 8 || i.accepted.is_multiple_of(1000) {
        println!("inetd: port {} connection {} from {}:{} ({} so far)", port, conn, Ip(d.data[1]), d.data[2], i.accepted);
    }
    match port {
        PORT_DAYTIME => {
            let text = daytime(i);
            let cap = i.slots[s].cap;
            let _ = rt::send_buf(cap, NO_CAP, &Message::new(tag!("write")), text.as_bytes());
            let _ = rt::send(cap, NO_CAP, &Message::new(tag!("close")));
        }
        PORT_QOTD => {
            let cap = i.slots[s].cap;
            let _ = rt::send_buf(cap, NO_CAP, &Message::new(tag!("write")), QOTD);
            let _ = rt::send(cap, NO_CAP, &Message::new(tag!("close")));
        }
        PORT_TIME => {
            let secs = time_seconds(i).to_be_bytes();
            let cap = i.slots[s].cap;
            let _ = rt::send_buf(cap, NO_CAP, &Message::new(tag!("write")), &secs);
            let _ = rt::send(cap, NO_CAP, &Message::new(tag!("close")));
        }
        PORT_CHARGEN => {
            let mut chunk = [0u8; CHARGEN_CHUNK];
            let line = i.slots[s].line;
            let n = chargen_lines(line, &mut chunk);
            let cap = i.slots[s].cap;
            if rt::send_buf(cap, NO_CAP, &Message::new(tag!("write")), &chunk[..n]).is_ok() {
                i.slots[s].pending = n as u32;
                i.slots[s].line = line.wrapping_add((n / (CHARGEN_LINE + 1)) as u32);
            }
        }
        _ => {}
    }
}

fn data_tcp(i: &mut Inetd, port: u16, d: &Delivery) {
    let conn = d.data[0] as u32;
    let data = unsafe { d.payload() };
    let Some(s) = find(i, conn) else { return };
    let cap = i.slots[s].cap;
    match i.slots[s].port {
        PORT_FINGER => {
            let mut answer = Buf::<512>::new();
            let mut ready = false;
            {
                let slot = &mut i.slots[s];
                if !slot.answered {
                    for &b in data {
                        if b == b'\r' || b == b'\n' {
                            ready = true;
                            slot.answered = true;
                            break;
                        }
                        if slot.qlen as usize >= QUERY_MAX {
                            ready = true;
                            slot.answered = true;
                            break;
                        }
                        slot.query[slot.qlen as usize] = b;
                        slot.qlen += 1;
                    }
                }
            }
            if ready {
                let slot = &i.slots[s];
                finger_answer(&slot.query[..slot.qlen as usize], &mut answer);
                let _ = rt::send_buf(cap, NO_CAP, &Message::new(tag!("write")), answer.as_bytes());
                let _ = rt::send(cap, NO_CAP, &Message::new(tag!("close")));
            }
            let _ = rt::send(cap, NO_CAP, &Message::with(tag!("read"), [data.len() as u64]));
        }
        PORT_DISCARD => {
            let _ = rt::send(cap, NO_CAP, &Message::with(tag!("read"), [data.len() as u64]));
        }
        _ => {
            // A day/time/qotd/chargen client should not send data; keep
            // its window open anyway.
            let _ = rt::send(cap, NO_CAP, &Message::with(tag!("read"), [data.len() as u64]));
        }
    }
    let _ = port;
}

fn sent_tcp(i: &mut Inetd, d: &Delivery) {
    let conn = d.data[0] as u32;
    let ack = d.data[1] as u32;
    let Some(s) = find(i, conn) else { return };
    if i.slots[s].port != PORT_CHARGEN {
        return;
    }
    i.slots[s].pending = i.slots[s].pending.saturating_sub(ack);
    let cap = i.slots[s].cap;
    while i.slots[s].active && i.slots[s].pending < CHARGEN_HIGH_WATER {
        let mut chunk = [0u8; CHARGEN_CHUNK];
        let line = i.slots[s].line;
        let n = chargen_lines(line, &mut chunk);
        if n == 0 || rt::send_buf(cap, NO_CAP, &Message::new(tag!("write")), &chunk[..n]).is_err() {
            break;
        }
        i.slots[s].pending = i.slots[s].pending.saturating_add(n as u32);
        i.slots[s].line = line.wrapping_add((n / (CHARGEN_LINE + 1)) as u32);
    }
}

fn closed_tcp(i: &mut Inetd, port: u16, d: &Delivery) {
    let conn = d.data[0] as u32;
    let Some(s) = find(i, conn) else { return };
    let cap = i.slots[s].cap;
    let _ = rt::send(cap, NO_CAP, &Message::new(tag!("close")));
    let _ = rt::drop_cap(cap);
    i.slots[s] = EMPTY_SLOT;
    i.served += 1;
    if i.served <= 8 || i.served.is_multiple_of(1000) {
        println!("inetd: port {} connection {} closed ({} served so far)", port, conn, i.served);
    }
}

fn datagram(i: &mut Inetd, d: &Delivery) {
    let (src, sport, port) = (d.data[0], d.data[1], d.data[2] as u16);
    match port {
        PORT_DISCARD => {}
        PORT_DAYTIME => {
            let text = daytime(i);
            let _ = rt::send_buf(i.stack, NO_CAP, &Message::with(tag!("sendto"), [src, sport, port as u64]), text.as_bytes());
        }
        PORT_QOTD => {
            let _ = rt::send_buf(i.stack, NO_CAP, &Message::with(tag!("sendto"), [src, sport, port as u64]), QOTD);
        }
        PORT_CHARGEN => {
            let mut out = [0u8; 512];
            let n = chargen_datagram((src as u32) ^ (sport as u32), &mut out);
            let _ = rt::send_buf(i.stack, NO_CAP, &Message::with(tag!("sendto"), [src, sport, port as u64]), &out[..n]);
        }
        PORT_TIME => {
            let secs = time_seconds(i).to_be_bytes();
            let _ = rt::send_buf(i.stack, NO_CAP, &Message::with(tag!("sendto"), [src, sport, port as u64]), &secs);
        }
        _ => {}
    }
}

fn inetd(_state: usize, d: &Delivery) {
    if d.badge == 0 && d.is_request() && d.tag == tag!("crash") {
        println!("inetd: crashing on request");
        rt::crash();
    }
    let i = state();
    if d.badge & !PORT_MASK == LISTEN_BADGE {
        let port = (d.badge & PORT_MASK) as u16;
        match d.tag {
            t if t == tag!("accepted") => {
                connect_tcp(i, port, d);
                credit(i, port);
            }
            t if t == tag!("data") => {
                data_tcp(i, port, d);
                credit(i, port);
            }
            t if t == tag!("sent") => {
                sent_tcp(i, d);
                credit(i, port);
            }
            t if t == tag!("closed") => closed_tcp(i, port, d),
            _ => {}
        }
        return;
    }
    if d.tag == tag!("datagram") {
        datagram(i, d);
        return;
    }
    match d.tag {
        t if t == tag!("start") => {
            i.stack = rt::keep(d.caps[0]).expect("stack cap");
            i.me = rt::keep(d.caps[1]).expect("own cap");
            i.init = rt::keep(d.reply).unwrap_or(NO_CAP);
            i.timebase = d.data[0].max(1);
            i.epoch_ns = d.data[1];
            i.openings = 0;
            i.errors = 0;
            for &port in &PORTS {
                let Ok(cap) = rt::mint(i.me, LISTEN_BADGE | port as u64, rights::SEND) else {
                    i.errors += 1;
                    i.openings += 1;
                    continue;
                };
                let mut m = Message::with(tag!("listen"), [port as u64, CREDIT]);
                m.caps[0] = cap;
                if rt::send(i.stack, REPLY_NEW, &m).is_err() {
                    i.errors += 1;
                    i.openings += 1;
                }
            }
            for &port in &UDP_PORTS {
                let Ok(cap) = rt::mint(i.me, UDP_BADGE | port as u64, rights::SEND) else {
                    i.errors += 1;
                    i.openings += 1;
                    continue;
                };
                let mut m = Message::with(tag!("bind"), [port as u64]);
                m.caps[0] = cap;
                if rt::send(i.stack, REPLY_NEW, &m).is_err() {
                    i.errors += 1;
                    i.openings += 1;
                }
            }
            finish_open(i);
        }
        t if (t == tag!("ok") || t == tag!("error")) && i.init != NO_CAP => {
            if t == tag!("error") {
                i.errors += 1;
            }
            i.openings += 1;
            finish_open(i);
        }
        _ => {}
    }
}

fn finish_open(i: &mut Inetd) {
    if i.openings < OPENINGS || i.init == NO_CAP {
        return;
    }
    if i.errors > 0 {
        println!("inetd: {} of {} listeners could not be opened", i.errors, OPENINGS);
    } else {
        println!("inetd: small services on ports 9, 13, 17, 19, 37 and 79");
    }
    let _ = rt::send(i.init, NO_CAP, &Message::new(tag!("ok")));
    i.init = NO_CAP;
}

rt::entry!(_start, inetd);
