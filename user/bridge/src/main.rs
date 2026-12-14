//! A bridge between two Stage instances (networked messages, steps 3 to
//! 5), in a domain of its own, one per link.
//!
//! It owns one TCP connection to the peer's bridge and turns messages
//! into frames (`stage-protocols::link`) and frames back into messages,
//! with three tables, after CapTP in E:
//!
//! - **exports**: capabilities this side has sent the peer, by an id the
//!   peer names them with. A `Deliver` frame for an export is sent to the
//!   capability as it was received, badge and all. Export 0 is the
//!   registry: a name server lookup that answers only for the names the
//!   creator published (`#publish`), and `#linkstats`.
//! - **imports**: the peer's exports, each stood in for by a proxy actor
//!   (`rt::bridge::Proxy`) in this domain. A proxy forwards every request
//!   through a capability to the bridge badged with its index, and says
//!   `#dropped` when nothing can reach it any more; the bridge then sends
//!   `Drop`, and the peer lets go of the real capability.
//! - **questions**: continuations of local askers kept under an id the
//!   peer answers with; and **answers** owed: the reply badges of this
//!   side's asks for the peer's questions.
//!
//! Proxies come from a pool spawned ahead, so decoding a frame never
//! waits for the spawn actor in the middle; a frame that needs more
//! proxies than the pool holds waits in the receive buffer.
//!
//! Flow control: each side may send the other `CREDIT` `Deliver` frames
//! before the other acknowledges them with `Credit`, which it does once it
//! has delivered them locally. A local receiver that is `Full` makes the
//! bridge wait for `#writable` with the frame still in its receive
//! buffer: it reads no further, gives no TCP window back, and the peer
//! stops. Locally, a request the link has no room for is answered
//! `#error(Full)`, as a caretaker in front of a full actor would.
//!
//! The link is lost when the connection closes, a frame is malformed, or
//! nothing arrives for `SILENCE_S` seconds (a `Ping` goes out every
//! second). Then every question breaks (`#broken(Dropped)`), every proxy
//! is killed (sends to it fail with `Dead`), every export is dropped, and
//! later requests are refused with `#error(Dead)`.
//!
//! Requests from the creator come through its control capability
//! (`CONTROL` badge, see `protocols::bridge::Request`).
#![no_std]
#![no_main]

use rt::abi::{kind, rights, tag, CapSlot, Delivery, Error, Message, NO_CAP, PAYLOAD_MAX, REPLY_NEW};
use rt::bridge::{Proxy, CLIENT};
use rt::println;
use rt::protocols::bridge::{pack_name, ProxyRequest, Request, Response, ACCEPT, CONNECT, CONTROL, TRUST_ENTRY};
use rt::protocols::domain::{SpawnReply, SpawnRequest};
use rt::protocols::link::{CapDesc, Frame, LinkError, Msg, FRAME_MAX, REGISTRY, VERSION};
use rt::protocols::names;
use rt::protocols::Code;

// Badges of the capabilities to the bridge. Bit 63, so none can pass
// for a reply badge. The creator's is `CONTROL`.
/// The TCP connection's events (`#route` holder and `#connect`).
const EVENTS: u64 = 1 << 63 | 2 << 48;
/// A proxy's forward capability, | its index.
const FWD: u64 = 1 << 63 | 4 << 48;
/// A proxy's report capability, | its index.
const CTL: u64 = 1 << 63 | 5 << 48;
const KIND: u64 = 0xffff << 48;

/// Imports (proxies) at once, and spare proxies kept spawned.
const MAX_PROXIES: usize = 256;
const POOL: usize = 8;
/// Exports at once (ids 1..).
const MAX_EXPORTS: usize = 256;
/// Local askers waiting for the peer, and the peer's waiting for us.
const MAX_QUESTIONS: usize = 64;
const MAX_ANSWERS: usize = 16;
/// `Deliver` frames each side may have unacknowledged.
const CREDIT: u16 = 32;
/// Frames read per handler run before continuing with `#more`.
const BATCH: u32 = 32;
/// Receive and transmit buffers.
const RX: usize = 8192;
const TX: usize = 65536;
/// Bytes the stack keeps per connection (`tcp::SENDBUF`): never more in
/// flight.
const SENDBUF: usize = 16384;
/// Route credit: the stack's events come with 32 messages of credit; give
/// it back in batches of this many.
const ROUTE_BATCH: u64 = 8;
/// Keepalive: a `Ping` every second; the link is lost after this many
/// seconds without a frame.
const SILENCE_S: u64 = 5;
/// Instances trusted at once (`Trust`).
const MAX_TRUST: usize = 32;

#[derive(Clone, Copy, PartialEq)]
enum Wait {
    None,
    /// For a spare proxy.
    Pool,
    /// For `#writable` from a full local receiver.
    Writable,
    /// For an answer slot, or room in the transmit buffer.
    Room,
}

#[derive(Clone, Copy)]
struct Import {
    used: bool,
    /// The peer's export this proxy stands for.
    remote: u32,
    kill: CapSlot,
    fwd: CapSlot,
    ctl: CapSlot,
}

const NO_IMPORT: Import = Import { used: false, remote: 0, kill: NO_CAP, fwd: NO_CAP, ctl: NO_CAP };

struct Bridge {
    timebase: u64,
    mode: u64,
    addr: u64,
    stack: CapSlot,
    timer: CapSlot,
    spawn: CapSlot,
    domain: CapSlot,
    names: CapSlot,
    me: CapSlot,
    conn: CapSlot,
    init: CapSlot,
    peer_ask: CapSlot,
    /// The creator's `WaitLost`, and why the link went.
    wait_lost: CapSlot,
    why: &'static str,
    up: bool,
    lost: bool,
    /// This instance's name, and the peer's from its `Hello`.
    name: [u64; 2],
    peer_name: [u64; 2],
    /// The key keeper (link key only), our `#linkpublic` ask's badge, and
    /// our link host key once it answered.
    keys: CapSlot,
    key_ask: u64,
    key: Option<[u8; 32]>,
    /// The instances we link with: (zero-padded name, public key).
    trust: [([u8; 16], [u8; 32]); MAX_TRUST],
    n_trust: usize,
    hello_sent: bool,
    published: [u64; 16],
    n_published: usize,
    // Receive side (the bytes are in `RXBUF`).
    rx_len: usize,
    wait: Wait,
    /// Proxies made for the frame at the head of `rx` that could not be
    /// delivered yet (a full receiver): used again when it is retried.
    held: [CapSlot; 2],
    more_pending: bool,
    route_owed: u64,
    credit_owed: u16,
    last_rx: u64,
    // Transmit side: frames waiting, how many bytes at the front may go
    // (`Deliver` frames need the peer's credit), bytes the stack holds.
    tx: [u8; TX],
    tx_len: usize,
    tx_ok: usize,
    in_flight: usize,
    peer_credit: u16,
    // Tables.
    exports: [CapSlot; MAX_EXPORTS],
    imports: [Import; MAX_PROXIES],
    /// Spare proxies: (index, unbadged actor capability).
    pool: [(u16, CapSlot); POOL],
    pool_len: usize,
    /// Reply badges of `#actor` asks for the pool, by proxy index.
    spawning: [(u64, u16); POOL],
    /// Proxy indexes in use or being spawned.
    taken: [bool; MAX_PROXIES],
    questions: [CapSlot; MAX_QUESTIONS],
    /// (reply badge, the peer's question id), 0 = free.
    answers: [(u64, u32); MAX_ANSWERS],
    tick: u64,
    // Counters.
    frames_in: u64,
    frames_out: u64,
    refused: u64,
}

static mut B: Bridge = Bridge {
    timebase: 10_000_000,
    mode: 0,
    addr: 0,
    stack: NO_CAP,
    timer: NO_CAP,
    spawn: NO_CAP,
    domain: NO_CAP,
    names: NO_CAP,
    me: NO_CAP,
    conn: NO_CAP,
    init: NO_CAP,
    peer_ask: NO_CAP,
    wait_lost: NO_CAP,
    why: "",
    up: false,
    lost: false,
    name: [0; 2],
    peer_name: [0; 2],
    keys: NO_CAP,
    key_ask: 0,
    key: None,
    trust: [([0; 16], [0; 32]); MAX_TRUST],
    n_trust: 0,
    hello_sent: false,
    published: [0; 16],
    n_published: 0,
    rx_len: 0,
    wait: Wait::None,
    held: [NO_CAP; 2],
    more_pending: false,
    route_owed: 0,
    credit_owed: 0,
    last_rx: 0,
    tx: [0; TX],
    tx_len: 0,
    tx_ok: 0,
    in_flight: 0,
    peer_credit: 0,
    exports: [NO_CAP; MAX_EXPORTS],
    imports: [NO_IMPORT; MAX_PROXIES],
    pool: [(0, NO_CAP); POOL],
    pool_len: 0,
    spawning: [(0, 0); POOL],
    taken: [false; MAX_PROXIES],
    questions: [NO_CAP; MAX_QUESTIONS],
    answers: [(0, 0); MAX_ANSWERS],
    tick: 0,
    frames_in: 0,
    frames_out: 0,
    refused: 0,
};

/// Bytes from the peer not yet read as frames. Apart from `B`, so a
/// frame can borrow them while the bridge's state changes.
static mut RXBUF: [u8; RX] = [0; RX];

fn rx() -> &'static mut [u8; RX] {
    unsafe { &mut *core::ptr::addr_of_mut!(RXBUF) }
}

/// The proxies' states, one per index; each only written by its proxy.
static mut PROXIES: [Proxy; MAX_PROXIES] = [const { Proxy::new() }; MAX_PROXIES];
rt::bridge_proxy_entry!(proxy_main);

fn b() -> &'static mut Bridge {
    unsafe { &mut *core::ptr::addr_of_mut!(B) }
}

fn refuse(reply: CapSlot, e: Error) {
    if reply != NO_CAP {
        let _ = rt::respond(reply, Response::Error { code: Code::from_error(e) });
    }
}

fn ms_now() -> u64 {
    rt::time() * 1000 / b().timebase.max(1)
}

struct Ip(u64);
impl core::fmt::Display for Ip {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        let x = (self.0 as u32).to_be_bytes();
        write!(f, "{}.{}.{}.{}", x[0], x[1], x[2], x[3])
    }
}

// ---- Proxies -------------------------------------------------------------

/// Spawn proxies until the pool and the asks in flight fill it.
fn refill() {
    let s = b();
    if s.lost || s.spawn == NO_CAP {
        return;
    }
    let in_flight = s.spawning.iter().filter(|(b, _)| *b != 0).count();
    for _ in s.pool_len + in_flight..POOL {
        let Some(k) = s.taken.iter().position(|t| !t) else { return };
        let Some(slot) = s.spawning.iter().position(|(b, _)| *b == 0) else { return };
        let state = unsafe { core::ptr::addr_of_mut!(PROXIES[k]) } as u64;
        let m = SpawnRequest::Actor { entry: proxy_main as *const () as u64, state, bound: 0, domain: s.domain }.encode().message;
        // The domain capability has GRANT, so it is copied, not moved.
        match rt::send(s.spawn, REPLY_NEW, &m) {
            Ok(badge) => {
                s.taken[k] = true;
                s.spawning[slot] = (badge, k as u16);
            }
            Err(_) => return,
        }
    }
}

/// A spare proxy, set up to stand for the peer's export `remote`: the
/// SEND and GRANT capability to give out (the caller drops it after
/// sending it on).
fn make_proxy(remote: u32) -> Result<CapSlot, Error> {
    let s = b();
    if s.pool_len == 0 {
        return Err(Error::Full);
    }
    s.pool_len -= 1;
    let (k, actor) = s.pool[s.pool_len];
    let k = k as usize;
    let made = (|| {
        let client = rt::mint(actor, CLIENT, rights::SEND | rights::GRANT)?;
        let kill = rt::mint(actor, 0, rights::KILL)?;
        let fwd = rt::mint(s.me, FWD | k as u64, rights::SEND)?;
        let ctl = rt::mint(s.me, CTL | k as u64, rights::SEND)?;
        // Before anyone else can reach it, so it is the first message.
        rt::send(actor, NO_CAP, &ProxyRequest::Take { fwd: fwd.0 as u64, ctl: ctl.0 as u64 }.encode().message)?;
        Ok((client, Import { used: true, remote, kill, fwd, ctl }))
    })();
    let _ = rt::drop_cap(actor);
    refill();
    match made {
        Ok((client, imp)) => {
            s.imports[k] = imp;
            Ok(client)
        }
        Err(e) => {
            // The proxy will be unreferenced and end; its index is lost
            // until then, which is rare enough not to matter.
            Err(e)
        }
    }
}

/// Proxy `k` said nothing can reach it any more: tell the peer.
fn dropped(k: usize) {
    let s = b();
    let imp = core::mem::replace(&mut s.imports[k], NO_IMPORT);
    if !imp.used {
        return;
    }
    for c in [imp.kill, imp.fwd, imp.ctl] {
        let _ = rt::drop_cap(c);
    }
    s.taken[k] = false;
    if !s.lost {
        queue(&Frame::Drop { export: imp.remote, count: 1 });
        pump();
    }
    refill();
}

// ---- Exports and questions -------------------------------------------------

/// Keep `window` (a receive-window capability) as a new export.
fn export(window: CapSlot) -> Result<u32, Error> {
    let s = b();
    let id = (1..MAX_EXPORTS).find(|&i| s.exports[i] == NO_CAP).ok_or(Error::Full)?;
    s.exports[id] = rt::keep(window)?;
    Ok(id as u32)
}

fn unexport(id: u32) {
    let s = b();
    if let Some(c) = s.exports.get_mut(id as usize) {
        if *c != NO_CAP {
            let _ = rt::drop_cap(core::mem::replace(c, NO_CAP));
        }
    }
}

/// The capabilities of `d` as descriptors, exporting each. Buffer
/// capabilities cannot cross.
fn export_caps(d: &Delivery) -> Result<[CapDesc; 2], Error> {
    if d.cap_pages[0] != 0 || d.cap_pages[1] != 0 {
        return Err(Error::BadCap);
    }
    let mut out = [CapDesc::None; 2];
    for i in 0..2 {
        if d.caps[i] != NO_CAP {
            match export(d.caps[i]) {
                Ok(id) => out[i] = CapDesc::Export(id),
                Err(e) => {
                    for o in out.iter().take(i) {
                        if let CapDesc::Export(id) = *o {
                            unexport(id);
                        }
                    }
                    return Err(e);
                }
            }
        }
    }
    Ok(out)
}

// ---- Transmit ----------------------------------------------------------------

fn tx_free() -> usize {
    TX - b().tx_len
}

/// Room to keep for answers the peer is owed, so they always fit.
fn reserve() -> usize {
    let owed = b().answers.iter().filter(|(x, _)| *x != 0).count();
    (owed + 2) * FRAME_MAX
}

/// Append a frame to the transmit buffer. Callers check for room first;
/// a frame that does not fit ends the link.
fn queue(f: &Frame) {
    let s = b();
    let at = s.tx_len;
    match f.encode(&mut s.tx[at..]) {
        Some(n) => {
            s.tx_len += n;
            s.frames_out += 1;
        }
        None => lose("transmit buffer full"),
    }
}

/// Write what may go to the stack: whole frames, `Deliver` frames only
/// with the peer's credit, at most `SENDBUF` bytes in flight.
fn pump() {
    let s = b();
    if s.conn == NO_CAP || s.lost {
        return;
    }
    while s.tx_ok < s.tx_len {
        let at = s.tx_ok;
        let n = u32::from_le_bytes(s.tx[at..at + 4].try_into().unwrap()) as usize + 4;
        if s.tx[at + 4] == 2 {
            // A Deliver frame (type 2) uses one of the peer's credit.
            if s.peer_credit == 0 {
                break;
            }
            s.peer_credit -= 1;
        }
        s.tx_ok += n;
    }
    let mut sent = 0;
    while sent < s.tx_ok && s.in_flight < SENDBUF {
        let n = (s.tx_ok - sent).min(PAYLOAD_MAX).min(SENDBUF - s.in_flight);
        if rt::send_buf(s.conn, NO_CAP, &Message::new(tag!("write")), &s.tx[sent..sent + n]).is_err() {
            break;
        }
        s.in_flight += n;
        sent += n;
    }
    if sent > 0 {
        s.tx.copy_within(sent..s.tx_len, 0);
        s.tx_len -= sent;
        s.tx_ok -= sent;
    }
}

// ---- Receive -------------------------------------------------------------

/// What became of the frame at the head of the receive buffer.
enum Done {
    /// Consumed.
    Next,
    /// Not yet: leave it there until `wait` is over.
    Stall(Wait),
}

/// Make proxies for a frame's descriptors; `None` (and nothing made) if
/// the pool is short.
fn proxies_for(caps: [CapDesc; 2]) -> Result<Option<[CapSlot; 2]>, LinkError> {
    let s = b();
    let mut need = 0;
    for c in caps {
        match c {
            CapDesc::None => {}
            CapDesc::Export(_) => need += 1,
            CapDesc::Yours(_) => return Err(LinkError::BadCap(2)),
        }
    }
    if s.held != [NO_CAP; 2] {
        return Ok(Some(core::mem::replace(&mut s.held, [NO_CAP; 2])));
    }
    if s.pool_len < need {
        return Ok(None);
    }
    let mut out = [NO_CAP; 2];
    for (i, c) in caps.iter().enumerate() {
        if let CapDesc::Export(e) = *c {
            // The pool was checked; a failure here leaves a hole, and the
            // peer's export is dropped when nobody uses it.
            out[i] = make_proxy(e).unwrap_or(NO_CAP);
            if out[i] == NO_CAP {
                queue(&Frame::Drop { export: e, count: 1 });
            }
        }
    }
    Ok(Some(out))
}

fn drop_all(caps: [CapSlot; 2]) {
    for c in caps {
        if c != NO_CAP {
            let _ = rt::drop_cap(c);
        }
    }
}

fn message(m: &Msg, caps: [CapSlot; 2]) -> Message {
    Message { tag: m.tag, data: m.data, caps }
}

/// A `Deliver` frame: send the message to the export it names.
fn deliver(target: u32, question: u32, m: &Msg) -> Result<Done, LinkError> {
    let s = b();
    if question != 0 && !s.answers.iter().any(|(x, _)| *x == 0) {
        return Ok(Done::Stall(Wait::Room));
    }
    if target == REGISTRY {
        return Ok(registry(question, m));
    }
    let Some(&to) = s.exports.get(target as usize).filter(|c| **c != NO_CAP) else {
        if question != 0 {
            queue(&Frame::Broken { question, reason: rt::abi::BrokenReason::Undeliverable as u8 });
        }
        s.credit_owed += 1;
        return Ok(Done::Next);
    };
    let Some(caps) = proxies_for(m.caps)? else { return Ok(Done::Stall(Wait::Pool)) };
    let reply = if question != 0 { REPLY_NEW } else { NO_CAP };
    match rt::send_buf_or_wait(to, reply, &message(m, caps), m.payload) {
        Ok(badge) => {
            if question != 0 {
                let slot = s.answers.iter().position(|(x, _)| *x == 0).unwrap();
                s.answers[slot] = (badge, question);
            }
            drop_all(caps);
            s.credit_owed += 1;
            Ok(Done::Next)
        }
        Err(Error::Full) => {
            // Wait for #writable with the frame where it is.
            s.held = caps;
            Ok(Done::Stall(Wait::Writable))
        }
        Err(e) => {
            // Gone (a revoked caretaker, a dead service): the asker hears
            // it as an error, as a local sender would.
            drop_all(caps);
            if question != 0 {
                answer_error(question, e);
            }
            s.credit_owed += 1;
            Ok(Done::Next)
        }
    }
}

fn answer_error(question: u32, e: Error) {
    let msg = Msg { tag: tag!("error"), data: [Code::from_error(e).code(), 0, 0, 0, 0], caps: [CapDesc::None; 2], payload: &[] };
    queue(&Frame::Answer { question, msg });
}

/// Export 0, the registry: lookups of published names go to the name
/// server, `#linkstats` is answered here.
fn registry(question: u32, m: &Msg) -> Done {
    let s = b();
    s.credit_owed += 1;
    if m.tag == tag!("linkstats") {
        if question != 0 {
            let st = stats();
            let msg = Msg { tag: st.tag, data: st.data, caps: [CapDesc::None; 2], payload: &[] };
            queue(&Frame::Answer { question, msg });
        }
        return Done::Next;
    }
    if m.tag != tag!("lookup") || m.caps != [CapDesc::None; 2] {
        if question != 0 {
            answer_error(question, Error::BadCap);
        }
        return Done::Next;
    }
    let name = m.data[0];
    if !s.published[..s.n_published].contains(&name) {
        if question != 0 {
            let none = names::Response::None { name }.encode().message;
            queue(&Frame::Answer { question, msg: Msg { tag: none.tag, data: none.data, caps: [CapDesc::None; 2], payload: &[] } });
        }
        return Done::Next;
    }
    // Never wait for a registration on the peer's behalf.
    let ask = names::Request::Lookup { name, wait: 0 }.encode().message;
    match rt::send(s.names, if question != 0 { REPLY_NEW } else { NO_CAP }, &ask) {
        Ok(badge) if question != 0 => {
            let slot = s.answers.iter().position(|(x, _)| *x == 0).unwrap();
            s.answers[slot] = (badge, question);
        }
        Ok(_) => {}
        Err(e) if question != 0 => answer_error(question, e),
        Err(_) => {}
    }
    Done::Next
}

fn stats() -> Message {
    let s = b();
    let r = Response::Stats {
        exports: s.exports.iter().filter(|c| **c != NO_CAP).count() as u64,
        imports: s.imports.iter().filter(|i| i.used).count() as u64,
        questions: (s.questions.iter().filter(|c| **c != NO_CAP).count() as u64) << 32 | s.answers.iter().filter(|(x, _)| *x != 0).count() as u64,
        frames: s.frames_in << 32 | (s.frames_out & 0xffff_ffff),
        refused: s.refused,
    };
    r.encode().message
}

/// An `Answer` frame: answer the local asker's kept continuation.
fn answered(question: u32, m: &Msg) -> Result<Done, LinkError> {
    let s = b();
    let Some(slot) = (question as usize).checked_sub(1).filter(|&q| q < MAX_QUESTIONS && s.questions[q] != NO_CAP) else {
        // Not ours (any more): its capabilities' proxies are not made, so
        // tell the peer to drop them.
        for c in m.caps {
            if let CapDesc::Export(e) = c {
                queue(&Frame::Drop { export: e, count: 1 });
            }
        }
        return Ok(Done::Next);
    };
    let Some(caps) = proxies_for(m.caps)? else { return Ok(Done::Stall(Wait::Pool)) };
    let k = core::mem::replace(&mut s.questions[slot], NO_CAP);
    // Sending through a reply capability uses it up; an asker that is
    // gone drops the proxies with the message.
    let _ = rt::send_buf(k, NO_CAP, &message(m, caps), m.payload);
    drop_all(caps);
    Ok(Done::Next)
}

/// Handle the frame at the head of the receive buffer.
fn frame(f: &Frame) -> Result<Done, LinkError> {
    let s = b();
    match *f {
        Frame::Hello { version, credit, name, key } => {
            if version != VERSION {
                return Err(LinkError::BadFields(1));
            }
            if s.up || name.is_empty() {
                // One Hello per link, and every instance has a name.
                return Err(LinkError::BadFields(1));
            }
            let mut padded = [0u8; 16];
            padded[..name.len()].copy_from_slice(name);
            let known = s.trust[..s.n_trust].iter().find(|t| t.0 == padded);
            if known.map(|t| t.1) != Some(key) {
                println!("bridge: refused {}: {}", core::str::from_utf8(name).unwrap_or("?"), if known.is_some() { "its key is not the one in peers" } else { "not in peers" });
                queue(&Frame::Bye { reason: 2 });
                pump();
                lose(if known.is_some() { "refused: its key is not the one in peers" } else { "refused: not in peers" });
                return Ok(Done::Next);
            }
            s.peer_credit = credit;
            s.peer_name = pack_name(name);
            s.up = true;
            println!("bridge: link up with {} ({} credit each way)", core::str::from_utf8(name).unwrap_or("?"), credit);
            if s.init != NO_CAP {
                let _ = rt::respond(core::mem::replace(&mut s.init, NO_CAP), up());
            }
            Ok(Done::Next)
        }
        Frame::Deliver { target, question, ref msg } => {
            if tx_free() < reserve() + FRAME_MAX {
                return Ok(Done::Stall(Wait::Room));
            }
            deliver(target, question, msg)
        }
        Frame::Answer { question, ref msg } => answered(question, msg),
        Frame::Broken { question, .. } => {
            // Dropping the kept continuation breaks it for the asker.
            if let Some(q) = (question as usize).checked_sub(1).filter(|&q| q < MAX_QUESTIONS) {
                if s.questions[q] != NO_CAP {
                    let _ = rt::drop_cap(core::mem::replace(&mut s.questions[q], NO_CAP));
                }
            }
            Ok(Done::Next)
        }
        Frame::Drop { export, .. } => {
            unexport(export);
            Ok(Done::Next)
        }
        Frame::Credit { n } => {
            s.peer_credit = s.peer_credit.saturating_add(n);
            Ok(Done::Next)
        }
        Frame::Ping { nonce } => {
            queue(&Frame::Pong { nonce });
            Ok(Done::Next)
        }
        Frame::Pong { .. } => Ok(Done::Next),
        Frame::Bye { .. } => {
            lose("the peer closed the link");
            Ok(Done::Next)
        }
    }
}

/// Read frames from the receive buffer, at most `BATCH` per run.
fn receive() {
    let s = b();
    if s.lost {
        return;
    }
    s.wait = Wait::None;
    let mut used = 0;
    let mut n = 0;
    loop {
        if n == BATCH {
            if !s.more_pending {
                s.more_pending = true;
                let _ = rt::send(s.me, NO_CAP, &Message::new(tag!("more")));
            }
            break;
        }
        // The frame borrows the buffer; copy it out of `s` first.
        let buf: &[u8] = &rx()[used..s.rx_len];
        match Frame::decode(buf) {
            Ok(None) => break,
            Err(e) => {
                println!("bridge: malformed frame from the peer ({:?})", e);
                queue(&Frame::Bye { reason: 1 });
                pump();
                return lose("malformed frame");
            }
            Ok(Some((f, len))) => match frame(&f) {
                Ok(Done::Next) => {
                    used += len;
                    n += 1;
                    s.frames_in += 1;
                    if s.lost {
                        return;
                    }
                }
                Ok(Done::Stall(w)) => {
                    s.wait = w;
                    break;
                }
                Err(e) => {
                    println!("bridge: bad frame from the peer ({:?})", e);
                    return lose("bad frame");
                }
            },
        }
    }
    if used > 0 {
        rx().copy_within(used..s.rx_len, 0);
        s.rx_len -= used;
        // The TCP window comes back as the buffer empties.
        let _ = rt::send(s.conn, NO_CAP, &Message::with(tag!("read"), [used as u64]));
    }
    if s.credit_owed > 0 && tx_free() > FRAME_MAX {
        queue(&Frame::Credit { n: s.credit_owed });
        s.credit_owed = 0;
    }
    pump();
}

/// Bytes from the peer.
fn data(bytes: &[u8]) {
    let s = b();
    s.last_rx = ms_now();
    if s.rx_len + bytes.len() > RX {
        // The stack sends no more than the window we gave it back.
        return lose("receive buffer overrun");
    }
    rx()[s.rx_len..s.rx_len + bytes.len()].copy_from_slice(bytes);
    s.rx_len += bytes.len();
    if s.wait == Wait::None {
        receive();
    }
}

// ---- Requests from proxies -----------------------------------------------------

/// A request through proxy `k`: send it to the peer's export.
fn outgoing(k: usize, d: &Delivery) {
    let s = b();
    let imp = s.imports[k];
    if s.lost || !imp.used {
        return refuse(d.reply, Error::Dead);
    }
    if tx_free() < reserve() + FRAME_MAX {
        s.refused += 1;
        return refuse(d.reply, Error::Full);
    }
    let mut question = 0;
    let mut kept = NO_CAP;
    if d.reply != NO_CAP {
        let Some(q) = s.questions.iter().position(|c| *c == NO_CAP) else {
            s.refused += 1;
            return refuse(d.reply, Error::Full);
        };
        let Ok(k) = rt::keep(d.reply) else { return };
        s.questions[q] = k;
        kept = k;
        question = q as u32 + 1;
    }
    let caps = match export_caps(d) {
        Ok(c) => c,
        Err(e) => {
            if kept != NO_CAP {
                s.questions[question as usize - 1] = NO_CAP;
                let _ = rt::respond(kept, Response::Error { code: Code::from_error(e) });
            }
            return;
        }
    };
    // SAFETY: the payload belongs to this delivery.
    let payload = unsafe { d.payload() };
    queue(&Frame::Deliver { target: imp.remote, question, msg: Msg { tag: d.tag, data: d.data, caps, payload } });
    pump();
}

/// An answer, or a break, for one of the peer's questions.
fn local_answer(slot: usize, d: &Delivery) {
    let s = b();
    let (_, question) = core::mem::replace(&mut s.answers[slot], (0, 0));
    if s.lost {
        return;
    }
    if d.kind == kind::BROKEN {
        queue(&Frame::Broken { question, reason: d.data[0] as u8 });
    } else {
        let caps = export_caps(d).unwrap_or([CapDesc::None; 2]);
        // SAFETY: the payload belongs to this delivery.
        let payload = unsafe { d.payload() };
        queue(&Frame::Answer { question, msg: Msg { tag: d.tag, data: d.data, caps, payload } });
    }
    pump();
    // A frame may have waited for the answer slot or the room.
    if s.wait == Wait::Room {
        receive();
    }
}

// ---- The link ------------------------------------------------------------

/// The connection is up: say hello and start the keepalive.
fn connected(conn: CapSlot) {
    let s = b();
    s.conn = conn;
    s.last_rx = ms_now();
    hello();
    pump();
    arm_tick();
}

/// Our `Hello`, once the connection is up and the keeper has told us our
/// key.
fn hello() {
    let s = b();
    let Some(key) = s.key else { return };
    if s.conn == NO_CAP || s.hello_sent || s.lost {
        return;
    }
    s.hello_sent = true;
    let (name, n) = rt::protocols::bridge::unpack_name(s.name);
    queue(&Frame::Hello { version: VERSION, credit: CREDIT, name: &name[..n], key });
    pump();
}

fn arm_tick() {
    let s = b();
    let ticks = s.timebase;
    let _ = rt::send(s.timer, REPLY_NEW, &Message::with(tag!("after"), [ticks, tag!("linktick"), 0, 0]));
}

/// Once a second: ping the peer, and give up on a silent one.
fn tick() {
    let s = b();
    if s.lost {
        return;
    }
    if ms_now().saturating_sub(s.last_rx) > SILENCE_S * 1000 {
        return lose("nothing from the peer for 5 s");
    }
    s.tick += 1;
    if tx_free() > FRAME_MAX {
        queue(&Frame::Ping { nonce: s.tick });
        pump();
    }
    arm_tick();
}

/// The link is gone: break every question, kill every proxy, drop every
/// export. Later requests are refused with `Dead`.
fn lose(why: &'static str) {
    let s = b();
    if s.lost {
        return;
    }
    s.lost = true;
    s.up = false;
    let (mut q, mut p, mut e) = (0, 0, 0);
    for c in s.questions.iter_mut().filter(|c| **c != NO_CAP) {
        let _ = rt::drop_cap(core::mem::replace(c, NO_CAP));
        q += 1;
    }
    for imp in s.imports.iter_mut().filter(|i| i.used) {
        // The KILL capability moves to the spawn actor.
        let _ = rt::send(s.spawn, NO_CAP, &SpawnRequest::Stop { actor: imp.kill }.encode().message);
        let _ = rt::drop_cap(imp.fwd);
        let _ = rt::drop_cap(imp.ctl);
        *imp = NO_IMPORT;
        p += 1;
    }
    for c in s.exports.iter_mut().filter(|c| **c != NO_CAP) {
        let _ = rt::drop_cap(core::mem::replace(c, NO_CAP));
        e += 1;
    }
    drop_all(core::mem::replace(&mut s.held, [NO_CAP; 2]));
    s.answers = [(0, 0); MAX_ANSWERS];
    if s.conn != NO_CAP {
        let _ = rt::send(s.conn, NO_CAP, &Message::new(tag!("close")));
    }
    println!("bridge: link lost ({}): {} question(s) broken, {} proxy(ies) killed, {} export(s) dropped", why, q, p, e);
    s.why = why;
    if s.wait_lost != NO_CAP {
        let _ = rt::send_buf(core::mem::replace(&mut s.wait_lost, NO_CAP), NO_CAP, &Response::Ok.encode().message, why.as_bytes());
    }
    if s.init != NO_CAP {
        refuse(core::mem::replace(&mut s.init, NO_CAP), Error::Dead);
    }
    if s.peer_ask != NO_CAP {
        refuse(core::mem::replace(&mut s.peer_ask, NO_CAP), Error::Dead);
    }
}

/// Start listening or connecting, once everything is granted.
fn open() {
    let s = b();
    if s.me == NO_CAP || s.stack == NO_CAP {
        return;
    }
    match s.mode {
        ACCEPT => {
            // The creator accepted the connection: its events come here
            // from now on, with route credit; the stack held them back.
            let conn = s.stack;
            if let Ok(h) = rt::mint(s.me, EVENTS, rights::SEND) {
                let mut m = Message::new(tag!("route"));
                m.caps[0] = h;
                let _ = rt::send(conn, NO_CAP, &m);
                let _ = rt::drop_cap(h);
            }
            connected(conn);
        }
        CONNECT => {
            let Ok(h) = rt::mint(s.me, EVENTS, rights::SEND | rights::GRANT) else { return };
            let mut m = Message::with(tag!("connect"), [s.addr >> 16, s.addr & 0xffff]);
            m.caps[0] = h;
            let r = rt::send(s.stack, REPLY_NEW, &m);
            let _ = rt::drop_cap(h);
            println!("bridge: connecting to {}:{}", Ip(s.addr >> 16), s.addr & 0xffff);
            if r.is_err() {
                lose("the stack refused #connect");
            }
        }
        _ => {}
    }
}

// ---- Dispatch ------------------------------------------------------------

fn control(d: &Delivery) {
    let s = b();
    // SAFETY: the payload belongs to this delivery.
    let Ok(Some(r)) = Request::decode(d, unsafe { d.payload() }) else {
        return refuse(d.reply, Error::BadCap);
    };
    match r {
        Request::Start { timebase, mode, addr, name0, name1, stack, timer } => {
            s.timebase = timebase;
            s.name = [name0, name1];
            s.mode = mode;
            s.addr = addr;
            s.stack = rt::keep(stack).unwrap_or(NO_CAP);
            s.timer = rt::keep(timer).unwrap_or(NO_CAP);
        }
        Request::Grant { spawn, domain } => {
            s.spawn = rt::keep(spawn).unwrap_or(NO_CAP);
            s.domain = rt::keep(domain).unwrap_or(NO_CAP);
            refill();
        }
        Request::Names { names, me } => {
            s.names = rt::keep(names).unwrap_or(NO_CAP);
            s.me = rt::keep(me).unwrap_or(NO_CAP);
            open();
        }
        Request::Keys { keys } => {
            s.keys = rt::keep(keys).unwrap_or(NO_CAP);
            s.key_ask = rt::send(s.keys, REPLY_NEW, &Message::new(tag!("linkpublic"))).unwrap_or(0);
        }
        Request::Trust { peers } => {
            for e in peers.chunks_exact(TRUST_ENTRY).take(MAX_TRUST - s.n_trust) {
                s.trust[s.n_trust] = (e[..16].try_into().unwrap(), e[16..].try_into().unwrap());
                s.n_trust += 1;
            }
        }
        Request::Publish { name } => {
            if s.n_published < s.published.len() {
                s.published[s.n_published] = name;
                s.n_published += 1;
            }
        }
        Request::Init => {
            if s.up {
                let _ = rt::respond(d.reply, up());
            } else if s.lost {
                refuse(d.reply, Error::Dead);
            } else if let Ok(k) = rt::keep(d.reply) {
                s.init = k;
            }
        }
        Request::Peer => {
            if s.lost || !s.up {
                return refuse(d.reply, Error::Dead);
            }
            if s.pool_len == 0 {
                // The pool is filling: answer when a proxy is spare.
                if let Ok(k) = rt::keep(d.reply) {
                    s.peer_ask = k;
                }
                return;
            }
            peer(d.reply);
        }
        Request::Stats => {
            let _ = rt::send(d.reply, NO_CAP, &stats());
        }
        Request::Close => {
            if !s.lost {
                queue(&Frame::Bye { reason: 0 });
                pump();
                lose("closed by this side");
            }
            let _ = rt::respond(d.reply, Response::Ok);
        }
        Request::WaitLost => {
            if s.lost {
                let _ = rt::send_buf(d.reply, NO_CAP, &Response::Ok.encode().message, s.why.as_bytes());
            } else if let Ok(k) = rt::keep(d.reply) {
                if s.wait_lost != NO_CAP {
                    let _ = rt::drop_cap(s.wait_lost);
                }
                s.wait_lost = k;
            }
        }
    }
}

fn up() -> Response {
    let [name0, name1] = b().peer_name;
    Response::Up { name0, name1 }
}

/// Answer `reply` with a proxy for the peer's registry.
fn peer(reply: CapSlot) {
    match make_proxy(REGISTRY) {
        Ok(p) => {
            let _ = rt::respond(reply, Response::Peer { registry: p });
            let _ = rt::drop_cap(p);
        }
        Err(e) => refuse(reply, e),
    }
}

/// Events from the stack about the connection.
fn tcp_event(d: &Delivery) {
    let s = b();
    if d.badge == EVENTS {
        s.route_owed += 1;
        if s.route_owed >= ROUTE_BATCH && s.conn != NO_CAP {
            let _ = rt::send(s.conn, NO_CAP, &Message::with(tag!("credit"), [0, s.route_owed]));
            s.route_owed = 0;
        }
    }
    match d.tag {
        t if t == tag!("data") => {
            // SAFETY: the payload belongs to this delivery.
            data(unsafe { d.payload() });
        }
        t if t == tag!("sent") => {
            s.in_flight = s.in_flight.saturating_sub(d.data[1] as usize);
            pump();
            if s.wait == Wait::Room {
                receive();
            }
        }
        t if t == tag!("closed") => lose("the connection closed"),
        _ => {}
    }
}

fn handle(_state: usize, d: &Delivery) {
    let s = b();
    // Answers to our own asks: the spawn actor, the stack, the timer, and
    // the local services answering the peer's questions.
    if d.kind == kind::REPLY || d.kind == kind::BROKEN {
        if let Some(i) = s.spawning.iter().position(|(x, _)| *x == d.badge && *x != 0) {
            let (_, k) = core::mem::replace(&mut s.spawning[i], (0, 0));
            match SpawnReply::decode(d, &[]) {
                Ok(SpawnReply::Actor { actor }) if !s.lost => match rt::keep(actor) {
                    Ok(a) => {
                        s.pool[s.pool_len] = (k, a);
                        s.pool_len += 1;
                    }
                    Err(_) => s.taken[k as usize] = false,
                },
                _ => s.taken[k as usize] = false,
            }
            if s.peer_ask != NO_CAP && s.pool_len > 0 {
                peer(core::mem::replace(&mut s.peer_ask, NO_CAP));
            }
            if s.wait == Wait::Pool {
                receive();
            }
            return refill();
        }
        if let Some(i) = s.answers.iter().position(|(x, _)| *x == d.badge && *x != 0) {
            return local_answer(i, d);
        }
        if s.key_ask != 0 && d.badge == s.key_ask {
            s.key_ask = 0;
            // SAFETY: the payload belongs to this delivery.
            match <[u8; 32]>::try_from(unsafe { d.payload() }) {
                Ok(k) if d.tag == tag!("public") => {
                    s.key = Some(k);
                    hello();
                }
                _ => lose("this instance has no link key (boot with name= through xtask, which adds linkkey=)"),
            }
            return;
        }
        if d.tag == tag!("writable") {
            if s.wait == Wait::Writable {
                receive();
            }
            return;
        }
        if d.tag == tag!("linktick") {
            return tick();
        }
        // #connect's answer.
        if d.tag == tag!("ok") && s.mode == CONNECT && s.conn == NO_CAP && d.caps[0] != NO_CAP {
            if let Ok(c) = rt::keep(d.caps[0]) {
                println!("bridge: connected to {}:{}", Ip(d.data[1]), d.data[2]);
                connected(c);
            }
            return;
        }
        if d.tag == tag!("error") && s.mode == CONNECT && s.conn == NO_CAP {
            return lose("could not connect");
        }
        return;
    }
    if d.kind != kind::REQUEST {
        return;
    }
    match d.badge & KIND {
        b if b == FWD & KIND => {
            let k = (d.badge & 0xffff) as usize;
            if k < MAX_PROXIES {
                outgoing(k, d);
            } else {
                refuse(d.reply, Error::BadCap);
            }
        }
        b if b == CTL & KIND => {
            let k = (d.badge & 0xffff) as usize;
            if k < MAX_PROXIES && d.tag == tag!("dropped") {
                dropped(k);
            }
        }
        b if b == CONTROL & KIND => control(d),
        b if b == EVENTS & KIND => tcp_event(d),
        _ if d.badge == 0 && d.tag == tag!("more") => {
            s.more_pending = false;
            if s.wait == Wait::None {
                receive();
            }
        }
        _ => refuse(d.reply, Error::BadCap),
    }
}

rt::entry!(_start, handle);
