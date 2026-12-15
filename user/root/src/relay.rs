//! The console relay for programs a linked instance runs here (remote
//! run, step 3).
//!
//! A program a peer starts through its runner (`link.rs`, `run.rs`) does
//! not get the peer's console proxy itself. A console's `#write` is
//! one-way, and a bridge with a full transmit buffer drops one-way sends,
//! so output could be lost. It gets a capability to the relay instead,
//! one actor in root's domain with a slot per link:
//!
//! * `#write` is copied into the slot's buffer (16 KiB; what does not fit
//!   is counted and reported as lost);
//! * the relay forwards the buffer to the peer's console 2 KiB at a time,
//!   each `#write` followed by a `#flush` ask, and sends the next only
//!   when that is answered: output takes credit from the far end;
//! * the program's own `#flush` is answered once everything before it is
//!   out;
//! * the relay sends the program `#start` and keeps the continuation, so
//!   the program's answer (`#exited`, or `#broken` if it dies) reaches the
//!   peer only after its output;
//! * if a forward fails, the peer's console is gone (its session ended,
//!   or the link): the relay kills the program's domain.
//!
//! When the program has answered and its output is out, the relay answers
//! the peer and kills the program's domain.

use rt::abi::{kind, tag, CapSlot, Delivery, Message, NO_CAP, PAYLOAD_MAX, REPLY_NEW};
use rt::console::Request as Console;
use rt::domain::SpawnRequest;
use rt::println;
use rt::program::{Args, Request as Program};

use crate::boot::{ROOT_DOMAIN, SPAWN};

/// Links, as in `link.rs`.
const SLOTS: usize = 8;
/// Room for what a program writes between two flushes: `primes` writes
/// up to about 11 KiB in its first round.
const BUF: usize = 16384;

/// Badges of the relay's capabilities: the program's console
/// (`CON | slot`) and root's `#begin` (`CTL | slot`).
const RELAY: u64 = 1 << 63 | 0x72_6c79 << 16;
const CON: u64 = RELAY | 0x100;
const CTL: u64 = RELAY | 0x200;
const KIND: u64 = !0xff;

struct Slot {
    busy: bool,
    /// The peer's console (a proxy), the peer's continuation and the
    /// program's domain.
    console: CapSlot,
    cont: CapSlot,
    dom: CapSlot,
    /// The program's console: a capability to us, sent in `#start`.
    mine: CapSlot,
    timebase: u64,
    args: Args,
    name: [u8; 16],
    name_len: usize,
    buf: [u8; BUF],
    len: usize,
    lost: u64,
    /// Reply badges of our forward's `#flush` and of `#start`.
    fwd: u64,
    exit: u64,
    /// The program has answered (or died): its answer.
    ended: bool,
    broken: bool,
    answer: Message,
    payload: [u8; 128],
    plen: usize,
    /// Why it ended before answering, if root or the relay ended it.
    why: &'static str,
    /// The program's `#flush` asks waiting for the buffer to empty.
    flushes: [CapSlot; 4],
}

const FREE: Slot = Slot {
    busy: false,
    console: NO_CAP,
    cont: NO_CAP,
    dom: NO_CAP,
    mine: NO_CAP,
    timebase: 0,
    args: Args::empty(),
    name: [0; 16],
    name_len: 0,
    buf: [0; BUF],
    len: 0,
    lost: 0,
    fwd: 0,
    exit: 0,
    ended: false,
    broken: false,
    answer: Message { tag: 0, data: [0; 5], caps: [NO_CAP; 2] },
    payload: [0; 128],
    plen: 0,
    why: "",
    flushes: [NO_CAP; 4],
};

/// Only the relay actor touches a busy slot; root fills a free one and
/// then sends `#begin`.
static mut SLOTS_: [Slot; SLOTS] = [FREE; SLOTS];
/// The relay actor (all rights), once spawned.
static mut ACTOR: CapSlot = NO_CAP;

fn slot(i: usize) -> &'static mut Slot {
    unsafe { &mut (*core::ptr::addr_of_mut!(SLOTS_))[i] }
}

/// Whether link `i` has a program running here.
pub fn busy(i: usize) -> bool {
    slot(i).busy
}

/// Start `actor` (the program's first actor, in domain `dom`) for link
/// `i`'s peer, `name`: its console is the relay, writing to the peer's
/// `console`; `cont` hears its answer. Takes `console`, `cont` and `dom`
/// (also on failure); `actor` stays the caller's.
pub async fn begin(i: usize, name: &[u8], actor: CapSlot, dom: CapSlot, console: CapSlot, cont: CapSlot, timebase: u64, args: Args) -> Result<(), &'static str> {
    let give_back = |why| {
        for c in [console, dom] {
            let _ = rt::drop_cap(c);
        }
        let _ = rt::send_buf(cont, NO_CAP, &Message::new(tag!("failed")), why);
    };
    let relay = unsafe { *core::ptr::addr_of!(ACTOR) };
    let relay = if relay != NO_CAP {
        relay
    } else {
        match rt::domain::Spawn(SPAWN).actor(ROOT_DOMAIN, relay_main as *const () as u64, 0).await {
            Ok(a) => {
                unsafe { *core::ptr::addr_of_mut!(ACTOR) = a };
                a
            }
            Err(_) => {
                give_back(b"no console relay".as_slice());
                return Err("");
            }
        }
    };
    let (Ok(mine), Ok(ctl)) = (rt::mint(relay, CON | i as u64, rt::abi::rights::SEND), rt::mint(relay, CTL | i as u64, rt::abi::rights::SEND)) else {
        give_back(b"no console relay".as_slice());
        return Err("");
    };
    let s = slot(i);
    *s = FREE;
    (s.busy, s.console, s.cont, s.dom, s.mine, s.timebase, s.args) = (true, console, cont, dom, mine, timebase, args);
    s.name_len = name.len().min(16);
    s.name[..s.name_len].copy_from_slice(&name[..s.name_len]);
    // The actor has GRANT, so the relay gets a copy.
    let mut m = Message::new(tag!("begin"));
    m.caps[0] = actor;
    let sent = rt::send(ctl, NO_CAP, &m);
    let _ = rt::drop_cap(ctl);
    if sent.is_err() {
        // The relay never saw the slot.
        let _ = rt::drop_cap(mine);
        *s = FREE;
        give_back(b"no console relay".as_slice());
        return Err("");
    }
    Ok(())
}

rt::entry!(relay_main, relay);

fn relay(_state: usize, d: &Delivery) {
    if d.kind == kind::REPLY || d.kind == kind::BROKEN {
        let Some(i) = (0..SLOTS).find(|&i| slot(i).busy && d.badge != 0 && (slot(i).fwd == d.badge || slot(i).exit == d.badge)) else { return };
        let s = slot(i);
        if s.fwd == d.badge {
            s.fwd = 0;
            if d.kind == kind::BROKEN || d.tag != tag!("ok") {
                return console_gone(i);
            }
        } else {
            s.exit = 0;
            s.ended = true;
            s.broken = d.kind == kind::BROKEN;
            s.answer = Message { tag: d.tag, data: d.data, caps: [NO_CAP; 2] };
            // SAFETY: the payload belongs to this delivery.
            let p = unsafe { d.payload() };
            s.plen = p.len().min(s.payload.len());
            s.payload[..s.plen].copy_from_slice(&p[..s.plen]);
        }
        return pump(i);
    }
    if !d.is_request() {
        return;
    }
    let i = (d.badge & 0xff) as usize;
    if i >= SLOTS || !slot(i).busy {
        return;
    }
    let s = slot(i);
    match d.badge & KIND {
        CTL if d.tag == tag!("begin") => {
            let Ok(actor) = rt::keep(d.caps[0]) else { return };
            let start = Program::Start { console: s.mine, timebase: s.timebase, args: s.args.as_str().as_bytes() }.encode();
            // The console capability has no GRANT, so it moves.
            s.mine = NO_CAP;
            match rt::send_buf(actor, REPLY_NEW, &start.message, start.payload) {
                Ok(badge) => s.exit = badge,
                Err(_) => {
                    (s.ended, s.broken, s.why) = (true, true, "could not start it");
                }
            }
            let _ = rt::drop_cap(actor);
            pump(i);
        }
        CON if d.tag == tag!("write") => {
            // SAFETY: the payload belongs to this delivery.
            let data = unsafe { d.payload() };
            let n = data.len().min(BUF - s.len);
            s.buf[s.len..s.len + n].copy_from_slice(&data[..n]);
            s.len += n;
            s.lost += (data.len() - n) as u64;
            pump(i);
        }
        CON if d.tag == tag!("flush") => {
            match (s.flushes.iter().position(|c| *c == NO_CAP), rt::keep(d.reply)) {
                (Some(k), Ok(r)) => s.flushes[k] = r,
                (None, Ok(r)) => {
                    let _ = rt::send(r, NO_CAP, &Message::new(tag!("ok")));
                }
                _ => {}
            }
            pump(i);
        }
        _ => {}
    }
}

/// Forward what is buffered, one `#write` and `#flush` at a time; with
/// nothing left, answer the program's flushes, and finish if it has
/// answered.
fn pump(i: usize) {
    let s = slot(i);
    if s.fwd != 0 {
        return;
    }
    if s.len > 0 && s.console != NO_CAP {
        let n = s.len.min(PAYLOAD_MAX);
        let w = Console::Write { data: &s.buf[..n] }.encode();
        let sent = rt::send_buf(s.console, NO_CAP, &w.message, w.payload).and_then(|_| rt::send(s.console, REPLY_NEW, &Console::Flush.encode().message));
        match sent {
            Ok(badge) => {
                s.fwd = badge;
                s.buf.copy_within(n..s.len, 0);
                s.len -= n;
            }
            Err(_) => console_gone(i),
        }
        return;
    }
    for c in s.flushes.iter_mut().filter(|c| **c != NO_CAP) {
        let _ = rt::send(core::mem::replace(c, NO_CAP), NO_CAP, &Message::new(tag!("ok")));
    }
    if s.ended {
        finish(i);
    }
}

/// The peer's console is gone: nobody sees the program any more, so end
/// it. Its continuation breaks, and the relay finishes then.
fn console_gone(i: usize) {
    let s = slot(i);
    if s.console != NO_CAP {
        let _ = rt::drop_cap(core::mem::replace(&mut s.console, NO_CAP));
    }
    s.len = 0;
    if s.why.is_empty() {
        s.why = "its console is gone";
    }
    if s.ended {
        return finish(i);
    }
    kill(s.dom);
}

fn kill(dom: CapSlot) {
    let _ = rt::send(SPAWN, NO_CAP, &SpawnRequest::Kill { domain: dom }.encode().message);
}

/// Answer the peer and end the program's domain.
fn finish(i: usize) {
    let s = slot(i);
    let name = core::str::from_utf8(&s.name[..s.name_len]).unwrap_or("?");
    if !s.broken {
        let _ = rt::send_buf(s.cont, NO_CAP, &s.answer, &s.payload[..s.plen]);
        println!("relay: {}'s program answered #{}{}", name, tag_name(s.answer.tag), Lost(s.lost));
    } else if !s.why.is_empty() {
        let _ = rt::send_buf(s.cont, NO_CAP, &Message::new(tag!("failed")), s.why.as_bytes());
        println!("relay: {}'s program ended: {}{}", name, s.why, Lost(s.lost));
    } else {
        // The asker hears #broken.
        let _ = rt::drop_cap(s.cont);
        println!("relay: {}'s program died before it answered{}", name, Lost(s.lost));
    }
    kill(s.dom);
    for c in [s.dom, s.console, s.mine].into_iter().chain(s.flushes) {
        if c != NO_CAP {
            let _ = rt::drop_cap(c);
        }
    }
    *s = FREE;
}

fn tag_name(t: u64) -> &'static str {
    match t {
        t if t == tag!("exited") => "exited",
        t if t == tag!("failed") => "failed",
        _ => "answer",
    }
}

/// ", N byte(s) of output lost" when there were.
struct Lost(u64);
impl core::fmt::Display for Lost {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        if self.0 > 0 {
            write!(f, ", {} byte(s) of its output lost (it wrote more than {} bytes without a flush)", self.0, BUF)?;
        }
        Ok(())
    }
}
