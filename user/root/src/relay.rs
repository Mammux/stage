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
//!
//! Each link's relay is an actor of its own (its state is the link's
//! slot), and is also the banker of that link's programs (step 5): the
//! kernel's `#exhausted` carries no badge, so the actor it reaches says
//! which link it is about. A program that runs out of its CPU budget,
//! page budget or kernel-memory quota is killed, and the peer hears
//! `#failed` with the reason. When the link is lost, root tells the
//! relay before it kills the link's guest domain.

use core::fmt::Write;

use rt::abi::{kind, tag, CapSlot, Delivery, Message, NO_CAP, PAYLOAD_MAX, REPLY_NEW};
use rt::console::{Request as Console, Response as ConsoleResponse};
use rt::domain::SpawnRequest;
use rt::println;
use rt::program::{Args, Request as Program};

use crate::boot::{ROOT_DOMAIN, SPAWN};

/// Links, as in `link.rs`.
const SLOTS: usize = 8;
/// Room for what a program writes between two flushes: `primes` writes
/// up to about 11 KiB in its first round.
const BUF: usize = 16384;

/// Badges of the relay's capabilities: the program's console and root's
/// `#begin` and `#ending`. The banker's notices come unbadged.
const CON: u64 = 1 << 63 | 0x72_6c79 << 16 | 0x100;
const CTL: u64 = 1 << 63 | 0x72_6c79 << 16 | 0x200;

/// Why root ends a program (`#ending(why)`).
pub const LINK_LOST: u64 = 1;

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
    /// Budgets from this peer's `peers` policy: CPU ms, pages, kmem bytes.
    cpu_ms: u64,
    pages: u64,
    kmem: u64,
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
    why: [u8; 96],
    why_len: usize,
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
    cpu_ms: 0,
    pages: 0,
    kmem: 0,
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
    why: [0; 96],
    why_len: 0,
    flushes: [NO_CAP; 4],
};

/// Only the slot's relay actor touches a busy slot; root fills a free one
/// and then sends `#begin`.
static mut SLOTS_: [Slot; SLOTS] = [FREE; SLOTS];
/// Each slot's relay actor (all rights), once spawned.
static mut ACTORS: [CapSlot; SLOTS] = [NO_CAP; SLOTS];

fn slot(i: usize) -> &'static mut Slot {
    unsafe { &mut (*core::ptr::addr_of_mut!(SLOTS_))[i] }
}

/// Whether link `i` has a program running here.
pub fn busy(i: usize) -> bool {
    slot(i).busy
}

/// Link `i`'s relay actor, spawned the first time; a banker capability
/// to it for the program's domain (SEND only: it moves).
pub async fn banker(i: usize) -> Result<CapSlot, &'static str> {
    let relay = actor(i).await?;
    rt::mint(relay, 0, rt::abi::rights::SEND).map_err(|_| "no console relay")
}

async fn actor(i: usize) -> Result<CapSlot, &'static str> {
    let actors = unsafe { &mut *core::ptr::addr_of_mut!(ACTORS) };
    if actors[i] == NO_CAP {
        actors[i] = rt::domain::Spawn(SPAWN).actor(ROOT_DOMAIN, relay_main as *const () as u64, i as u64).await.map_err(|_| "no console relay")?;
    }
    Ok(actors[i])
}

/// Start `actor` (the program's first actor, in domain `dom`) for link
/// `i`'s peer, `name`: its console is the relay, writing to the peer's
/// `console`; `cont` hears its answer. Takes `console`, `cont` and `dom`
/// (also on failure); `actor` stays the caller's.
pub fn begin(i: usize, name: &[u8], actor: CapSlot, dom: CapSlot, console: CapSlot, cont: CapSlot, timebase: u64, args: Args) -> Result<(), &'static str> {
    let give_back = || {
        for c in [console, dom] {
            let _ = rt::drop_cap(c);
        }
        let _ = rt::send_buf(cont, NO_CAP, &Message::new(tag!("failed")), b"no console relay");
    };
    let relay = unsafe { (*core::ptr::addr_of!(ACTORS))[i] };
    let (Ok(mine), Ok(ctl)) = (rt::mint(relay, CON, rt::abi::rights::SEND), rt::mint(relay, CTL, rt::abi::rights::SEND)) else {
        give_back();
        return Err("");
    };
    let s = slot(i);
    *s = FREE;
    (s.busy, s.console, s.cont, s.dom, s.mine, s.timebase, s.args) = (true, console, cont, dom, mine, timebase, args);
    s.name_len = name.len().min(16);
    s.name[..s.name_len].copy_from_slice(&name[..s.name_len]);
    (s.cpu_ms, s.pages, s.kmem) = crate::link::peer_budgets(i);
    // The actor has GRANT, so the relay gets a copy.
    let mut m = Message::new(tag!("begin"));
    m.caps[0] = actor;
    let sent = rt::send(ctl, NO_CAP, &m);
    if sent.is_err() {
        // The relay never saw the slot.
        let _ = rt::drop_cap(mine);
        let _ = rt::drop_cap(ctl);
        *s = FREE;
        give_back();
        return Err("");
    }
    Ok(())
}

/// Link `i` is lost: its relay ends the program (root kills the guest
/// domain next), and says why.
pub fn link_lost(i: usize) {
    let relay = unsafe { (*core::ptr::addr_of!(ACTORS))[i] };
    if relay == NO_CAP || !busy(i) {
        return;
    }
    if let Ok(ctl) = rt::mint(relay, CTL, rt::abi::rights::SEND) {
        let _ = rt::send(ctl, NO_CAP, &Message::with(tag!("ending"), [LINK_LOST]));
        let _ = rt::drop_cap(ctl);
    }
}

rt::entry!(relay_main, relay);

struct WhyBuf<'a> {
    buf: &'a mut [u8],
    len: usize,
}

impl Write for WhyBuf<'_> {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let n = s.len().min(self.buf.len() - self.len);
        self.buf[self.len..self.len + n].copy_from_slice(&s.as_bytes()[..n]);
        self.len += n;
        Ok(())
    }
}

fn set_why(s: &mut Slot, text: &str) {
    let n = text.len().min(s.why.len());
    s.why[..n].copy_from_slice(&text.as_bytes()[..n]);
    s.why_len = n;
}

fn why(s: &Slot) -> &str {
    core::str::from_utf8(&s.why[..s.why_len]).unwrap_or("failed")
}

fn budget_why(s: &mut Slot, kind: u64) {
    let (cpu_ms, pages, kmem) = (s.cpu_ms, s.pages, s.kmem);
    let len = {
        let mut w = WhyBuf { buf: &mut s.why, len: 0 };
        match kind {
            rt::abi::bank::CPU => {
                if cpu_ms % 1000 == 0 {
                    let _ = write!(w, "it used its CPU budget ({} s)", cpu_ms / 1000);
                } else {
                    let _ = write!(w, "it used its CPU budget ({} ms)", cpu_ms);
                }
            }
            rt::abi::bank::PAGES => {
                let bytes = pages.saturating_mul(4096);
                if bytes % (1 << 20) == 0 {
                    let _ = write!(w, "it used its page budget ({} MiB)", bytes >> 20);
                } else if bytes % 1024 == 0 {
                    let _ = write!(w, "it used its page budget ({} KiB)", bytes >> 10);
                } else {
                    let _ = write!(w, "it used its page budget ({} bytes)", bytes);
                }
            }
            _ => {
                if kmem % (1 << 20) == 0 {
                    let _ = write!(w, "it used its kernel memory quota ({} MiB)", kmem >> 20);
                } else if kmem % 1024 == 0 {
                    let _ = write!(w, "it used its kernel memory quota ({} KiB)", kmem >> 10);
                } else {
                    let _ = write!(w, "it used its kernel memory quota ({} bytes)", kmem);
                }
            }
        }
        w.len
    };
    s.why_len = len;
}

fn relay(i: usize, d: &Delivery) {
    if i >= SLOTS || !slot(i).busy {
        return;
    }
    let s = slot(i);
    if d.kind == kind::REPLY || d.kind == kind::BROKEN {
        if d.badge == 0 || (s.fwd != d.badge && s.exit != d.badge) {
            return;
        }
        if s.fwd == d.badge {
            s.fwd = 0;
            if !matches!(ConsoleResponse::decode(d, &[]), Ok(ConsoleResponse::Ok)) {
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
    if d.badge == 0 && d.tag == tag!("exhausted") {
        // The banker's notice for the program's domain, with a BANK
        // capability to it: end it.
        if s.why_len == 0 {
            budget_why(s, d.data[0]);
        }
        let _ = rt::send(SPAWN, NO_CAP, &SpawnRequest::Kill { domain: d.caps[0] }.encode().message);
        return;
    }
    if !d.is_request() {
        return;
    }
    match d.badge {
        CTL if d.tag == tag!("ending") => {
            if s.why_len == 0 && d.data[0] == LINK_LOST {
                set_why(s, "the link was lost");
            }
        }
        CTL if d.tag == tag!("begin") => {
            let Ok(actor) = rt::keep(d.caps[0]) else { return };
            let start = Program::Start { console: s.mine, timebase: s.timebase, args: s.args.as_str().as_bytes() }.encode();
            // The console capability has no GRANT, so it moves.
            s.mine = NO_CAP;
            match rt::send_buf(actor, REPLY_NEW, &start.message, start.payload) {
                Ok(badge) => s.exit = badge,
                Err(_) => {
                    (s.ended, s.broken) = (true, true);
                    set_why(s, "could not start it");
                }
            }
            let _ = rt::drop_cap(actor);
            pump(i);
        }
        // SAFETY: the payload belongs to this delivery.
        CON => match Console::decode(d, unsafe { d.payload() }) {
            Ok(Some(Console::Write { data })) => {
                let n = data.len().min(BUF - s.len);
                s.buf[s.len..s.len + n].copy_from_slice(&data[..n]);
                s.len += n;
                s.lost += (data.len() - n) as u64;
                pump(i);
            }
            Ok(Some(Console::Flush)) => {
                match (s.flushes.iter().position(|c| *c == NO_CAP), rt::keep(d.reply)) {
                    (Some(k), Ok(r)) => s.flushes[k] = r,
                    (None, Ok(r)) => {
                        let _ = rt::respond(r, ConsoleResponse::Ok);
                    }
                    _ => {}
                }
                pump(i);
            }
            _ => {}
        },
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
        let _ = rt::respond(core::mem::replace(c, NO_CAP), ConsoleResponse::Ok);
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
    if s.why_len == 0 {
        set_why(s, "its console is gone");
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
    } else if s.why_len > 0 {
        let why = why(s);
        let _ = rt::send_buf(s.cont, NO_CAP, &Message::new(tag!("failed")), why.as_bytes());
        println!("relay: {}'s program ended: {}{}", name, why, Lost(s.lost));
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
