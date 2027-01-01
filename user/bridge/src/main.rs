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
//!   creator published (`#publish`) or offered with a capability of its
//!   own (`#offer`), and `#linkstats`.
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
//! stops. The bridge has separate control and data transmit queues, so a
//! data backlog waiting for peer credit never blocks `Credit`, `Answer`,
//! `Broken` or `Pong` frames; `Deliver` frames wait in their own queue for
//! peer credit and are refused only when that queue is full. Locally, a
//! request the link has no room for is answered `#error(Full)`, as a
//! caretaker in front of a full actor would.
//!
//! The link is lost when the connection closes, a frame is malformed, or
//! nothing arrives for `SILENCE_S` seconds (a `Ping` goes out every
//! second). Then every question breaks (`#broken(Dropped)`), every proxy
//! is killed (sends to it fail with `Dead`), every export is dropped, and
//! later requests are refused with `#error(Dead)`.
//!
//! Requests from the creator come through its control capability
//! (`CONTROL` badge, see `protocols::bridge::Request`).
//!
//! Named links: the link starts with a handshake (see
//! `protocols::link`): both `Hello`s carry a name, a link host key the
//! creator's `Trust` list must pair with that name, and an X25519 key;
//! both sides sign the transcript through the key keeper (`Auth`) and
//! seal every later frame with ChaCha20-Poly1305. The link is up only
//! once the peer's signature checks.
#![no_std]
#![no_main]

use rt::abi::{kind, rights, tag, CapSlot, Delivery, Error, Message, NO_CAP, PAYLOAD_MAX, REPLY_NEW};
use rt::bridge::{Proxy, CLIENT};
use rt::println;
use rt::protocols::bridge::{pack_name, ProxyRequest, Request, Response, ACCEPT, BARRIER, CONNECT, CONTROL, TRUST_ENTRY, TRUST_HEADER};
use rt::protocols::domain::{SpawnReply, SpawnRequest};
use rt::protocols::link::{CapDesc, Frame, LinkError, Msg, FRAME_MAX, REGISTRY, VERSION};
use sshcrypto::cipher::{ChachaPoly, TAG_LEN};

/// The longest frame on the wire, sealed.
const WIRE_MAX: usize = FRAME_MAX + TAG_LEN;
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
/// Receive buffer, control transmit queue (everything except `Deliver`),
/// and data transmit queue (`Deliver` frames only). Keeping controls apart
/// means a full data queue waiting for peer credit cannot block `Credit`,
/// `Pong`, `Answer` or `Broken` frames: no deadlock under bidirectional
/// one-way load.
const RX: usize = 8192;
const TX_CTL: usize = 64 * 1024;
const TX_DATA: usize = 128 * 1024;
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
/// The longest `Hello` frame.
const HELLO_MAX: usize = 4 + 1 + 5 + 16 + 64;
/// Frame type byte of `Rekey` (matching `protocols::link`).
const REKEY: u8 = 11;

#[derive(Clone, Copy, PartialEq)]
enum Wait {
    None,
    /// For a spare proxy.
    Pool,
    /// For `#writable` from a full local receiver.
    Writable,
    /// For an answer slot.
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
    /// The CA that signs peer certificates (zero: legacy exact-key pins).
    ca_key: [u8; 32],
    /// The instances we link with: (zero-padded name, public key, CA cert).
    trust: [([u8; 16], [u8; 32], [u8; 64]); MAX_TRUST],
    n_trust: usize,
    // The handshake (see `protocols::link`).
    entropy: CapSlot,
    eph_ask: u64,
    /// Our X25519 secret for this link, until the shared secret is made.
    eph: Option<[u8; 32]>,
    /// Both `Hello` frames as sent, and the peer's host key.
    my_hello: [u8; HELLO_MAX],
    my_hello_len: usize,
    peer_hello: [u8; HELLO_MAX],
    peer_hello_len: usize,
    peer_key: [u8; 32],
    /// The transcript hash, and our ask to the keeper to sign it.
    h: Option<[u8; 32]>,
    sign_ask: u64,
    /// The current transcript hash, updated by each in-band rekey.
    link_h: [u8; 32],
    /// The keys, by direction, until our `Auth` goes (tx) and the peer's
    /// checks (rx).
    keys_out: Option<[u8; 64]>,
    keys_in: Option<[u8; 64]>,
    authed: bool,
    auth_sent: bool,
    /// In-band rekey state: our random ask, ephemeral secret/public, the
    /// peer's ephemeral, the next keys, and sequencing flags.
    rekey_active: bool,
    rekey_reply: CapSlot,
    rekey_ask: u64,
    rekey_secret: Option<[u8; 32]>,
    rekey_my_eph: Option<[u8; 32]>,
    rekey_peer_eph: Option<[u8; 32]>,
    rekey_new: Option<([u8; 32], [u8; 64], [u8; 64])>,
    rekey_pending: bool,
    rekey_sent: bool,
    rekey_wait: bool,
    /// Sealing: control frames in the queue before `ctl_plain_end` go as
    /// they are; each after is sealed into `out` just before it is sent.
    tx_cipher: Option<ChachaPoly>,
    tx_seq: u32,
    /// Opening: frames in `rx` from `rx_enc_from` on are sealed; those
    /// before `rx_open` are opened already (tags still in place).
    rx_cipher: Option<ChachaPoly>,
    rx_seq: u32,
    rx_enc_from: usize,
    rx_open: usize,
    /// Test hook (`Tamper`): flip a bit of the next sealed frame.
    tamper: bool,
    hello_sent: bool,
    published: [u64; 16],
    n_published: usize,
    /// Names offered with a capability for this link (`Offer`).
    offered: [(u64, CapSlot); 4],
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
    // Transmit side: plaintext frames waiting in the control and data
    // queues; the plain control prefix before `Auth`; one sealed frame
    // being handed to the stack (so sequence numbers follow the wire);
    // bytes the stack holds; and the peer's credit for `Deliver` frames.
    ctl: [u8; TX_CTL],
    ctl_len: usize,
    ctl_plain_end: usize,
    data: [u8; TX_DATA],
    data_len: usize,
    out: [u8; WIRE_MAX],
    out_len: usize,
    out_pos: usize,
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
    ca_key: [0; 32],
    trust: [([0; 16], [0; 32], [0; 64]); MAX_TRUST],
    n_trust: 0,
    entropy: NO_CAP,
    eph_ask: 0,
    eph: None,
    my_hello: [0; HELLO_MAX],
    my_hello_len: 0,
    peer_hello: [0; HELLO_MAX],
    peer_hello_len: 0,
    peer_key: [0; 32],
    h: None,
    sign_ask: 0,
    link_h: [0; 32],
    keys_out: None,
    keys_in: None,
    authed: false,
    auth_sent: false,
    rekey_active: false,
    rekey_reply: NO_CAP,
    rekey_ask: 0,
    rekey_secret: None,
    rekey_my_eph: None,
    rekey_peer_eph: None,
    rekey_new: None,
    rekey_pending: false,
    rekey_sent: false,
    rekey_wait: false,
    tx_cipher: None,
    tx_seq: 0,
    rx_cipher: None,
    rx_seq: 0,
    rx_enc_from: 0,
    rx_open: 0,
    tamper: false,
    hello_sent: false,
    published: [0; 16],
    n_published: 0,
    offered: [(0, NO_CAP); 4],
    rx_len: 0,
    wait: Wait::None,
    held: [NO_CAP; 2],
    more_pending: false,
    route_owed: 0,
    credit_owed: 0,
    last_rx: 0,
    ctl: [0; TX_CTL],
    ctl_len: 0,
    ctl_plain_end: 0,
    data: [0; TX_DATA],
    data_len: 0,
    out: [0; WIRE_MAX],
    out_len: 0,
    out_pos: 0,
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
        // A slot whose proxy ended is used again: start it afresh, or the
        // new proxy would ignore its `Take` and forward through the old
        // proxy's (dropped) capability.
        unsafe { *core::ptr::addr_of_mut!(PROXIES[k]) = Proxy::new() };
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
        queue_ctl(&Frame::Drop { export: imp.remote, count: 1 });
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

/// Append a control frame (anything but `Deliver`) to its queue. Control
/// frames are only bounded by the control queue, never by data backpressure.
fn queue_ctl(f: &Frame) {
    let s = b();
    let at = s.ctl_len;
    match f.encode(&mut s.ctl[at..]) {
        Some(n) => {
            s.ctl_len += n;
            s.frames_out += 1;
        }
        None => lose("control transmit queue full"),
    }
}

/// Append a `Deliver` frame to the data queue. Callers check for room first;
/// a frame that does not fit ends the link.
fn queue_data(f: &Frame) {
    let s = b();
    let at = s.data_len;
    match f.encode(&mut s.data[at..]) {
        Some(n) => {
            s.data_len += n;
            s.frames_out += 1;
        }
        None => lose("data transmit queue full"),
    }
}

/// Queue one accumulated `Credit` if the control queue has room; called
/// from `receive` and from `pump` once a control frame has drained.
fn queue_credit() {
    let s = b();
    if s.lost || s.credit_owed == 0 {
        return;
    }
    let n = s.credit_owed;
    let need = Frame::Credit { n }.len();
    if TX_CTL - s.ctl_len >= need {
        queue_ctl(&Frame::Credit { n });
        s.credit_owed = 0;
    }
}

/// Length of the plaintext frame at the front of `buf`, checked.
fn front_len(buf: &[u8]) -> Option<usize> {
    if buf.len() < 4 {
        return None;
    }
    let n = u32::from_le_bytes(buf[..4].try_into().unwrap()) as usize + 4;
    (n >= 5 && n <= FRAME_MAX && n <= buf.len()).then_some(n)
}

/// Write what may go to the stack: one frame at a time, sealed in wire
/// order just before it is sent; controls have priority over `Deliver`
/// frames, and a `Deliver` frame needs the peer's credit.
fn pump() {
    queue_credit();
    let s = b();
    if s.conn == NO_CAP || s.lost {
        return;
    }
    loop {
        // Finish handing the sealed frame at `out` to the stack.
        if s.out_pos < s.out_len {
            while s.out_pos < s.out_len && s.in_flight < SENDBUF {
                let n = (s.out_len - s.out_pos).min(PAYLOAD_MAX).min(SENDBUF - s.in_flight);
                if rt::send_buf(s.conn, NO_CAP, &Message::new(tag!("write")), &s.out[s.out_pos..s.out_pos + n]).is_err() {
                    return;
                }
                s.in_flight += n;
                s.out_pos += n;
            }
            if s.out_pos < s.out_len {
                return;
            }
            s.out_pos = 0;
            s.out_len = 0;
        }
        if s.rekey_wait {
            return;
        }
        // Pick the next frame: controls first, then data with credit.
        let data = if s.ctl_len > 0 {
            false
        } else if s.data_len > 0 && s.peer_credit > 0 {
            true
        } else {
            return;
        };
        let Some(n) = front_len(if data { &s.data[..s.data_len] } else { &s.ctl[..s.ctl_len] }) else {
            return lose("a queued frame is malformed");
        };
        if data {
            s.out[..n].copy_from_slice(&s.data[..n]);
        } else {
            s.out[..n].copy_from_slice(&s.ctl[..n]);
        }
        let from_rekey = !data && s.out[4] == REKEY;
        let plain = !data && (s.tx_cipher.is_none() || n <= s.ctl_plain_end);
        let wire = if plain {
            n
        } else {
            let Some(c) = s.tx_cipher.as_ref() else {
                return lose("a sealed frame was queued before the keys");
            };
            let tag = c.seal(s.tx_seq, &mut s.out[..n]);
            s.out[n..n + TAG_LEN].copy_from_slice(&tag);
            if core::mem::take(&mut s.tamper) {
                s.out[4] ^= 1;
            }
            s.tx_seq = s.tx_seq.wrapping_add(1);
            n + TAG_LEN
        };
        if data {
            s.data.copy_within(n..s.data_len, 0);
            s.data_len -= n;
            s.peer_credit -= 1;
        } else {
            s.ctl.copy_within(n..s.ctl_len, 0);
            s.ctl_len -= n;
            if plain {
                s.ctl_plain_end = s.ctl_plain_end.saturating_sub(n);
            }
        }
        s.out_len = wire;
        s.out_pos = 0;
        if from_rekey {
            s.rekey_pending = false;
            s.rekey_sent = true;
            if s.rekey_new.is_some() {
                finish_rekey();
            } else {
                s.rekey_wait = true;
            }
        }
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
                queue_ctl(&Frame::Drop { export: e, count: 1 });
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
    if m.tag == BARRIER {
        // A flow-control barrier: answer it here, in frame order, after
        // every earlier Deliver has been handed to its target.
        if question != 0 {
            let ok = Msg { tag: tag!("ok"), data: [0; 5], caps: [CapDesc::None; 2], payload: &[] };
            queue_ctl(&Frame::Answer { question, msg: ok });
        }
        s.credit_owed += 1;
        return Ok(Done::Next);
    }
    if question != 0 && !s.answers.iter().any(|(x, _)| *x == 0) {
        return Ok(Done::Stall(Wait::Room));
    }
    if target == REGISTRY {
        return Ok(registry(question, m));
    }
    let Some(&to) = s.exports.get(target as usize).filter(|c| **c != NO_CAP) else {
        if question != 0 {
            queue_ctl(&Frame::Broken { question, reason: rt::abi::BrokenReason::Undeliverable as u8 });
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
    queue_ctl(&Frame::Answer { question, msg });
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
            queue_ctl(&Frame::Answer { question, msg });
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
    if let Some(&(_, c)) = s.offered.iter().find(|(n, c)| *n == name && *c != NO_CAP) {
        if question != 0 {
            // A copy of our own for the peer, under a new export id.
            let id = rt::mint(c, 0, rights::SEND).and_then(|copy| {
                let id = (1..MAX_EXPORTS).find(|&i| s.exports[i] == NO_CAP).ok_or(Error::Full);
                match id {
                    Ok(id) => {
                        s.exports[id] = copy;
                        Ok(id as u32)
                    }
                    Err(e) => {
                        let _ = rt::drop_cap(copy);
                        Err(e)
                    }
                }
            });
            match id {
                Ok(id) => {
                    let found = names::Response::Found { name, actor: NO_CAP }.encode().message;
                    let caps = [CapDesc::Export(id), CapDesc::None];
                    queue_ctl(&Frame::Answer { question, msg: Msg { tag: found.tag, data: found.data, caps, payload: &[] } });
                }
                Err(e) => answer_error(question, e),
            }
        }
        return Done::Next;
    }
    if !s.published[..s.n_published].contains(&name) {
        if question != 0 {
            let none = names::Response::None { name }.encode().message;
            queue_ctl(&Frame::Answer { question, msg: Msg { tag: none.tag, data: none.data, caps: [CapDesc::None; 2], payload: &[] } });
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
                queue_ctl(&Frame::Drop { export: e, count: 1 });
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
        Frame::Hello { version, credit, name, key, eph } => {
            if version != VERSION {
                return Err(LinkError::BadFields(1));
            }
            if s.peer_name != [0; 2] || name.is_empty() {
                // One Hello per link, and every instance has a name.
                return Err(LinkError::BadFields(1));
            }
            let mut padded = [0u8; 16];
            padded[..name.len()].copy_from_slice(name);
            let known = trusted(s, &padded);
            if known.map(|t| t.0) != Some(key) {
                println!("bridge: refused {}: {}", core::str::from_utf8(name).unwrap_or("?"), if known.is_some() { "its key is not the one in peers" } else { "not in peers" });
                queue_ctl(&Frame::Bye { reason: 2 });
                pump();
                lose(if known.is_some() { "refused: its key is not the one in peers" } else { "refused: not in peers" });
                return Ok(Done::Next);
            }
            let cert = known.map(|t| t.1).unwrap_or([0; 64]);
            if cert != [0; 64] && (s.ca_key == [0; 32] || !sshcrypto::link::verify_cert(&s.ca_key, name, &key, &cert)) {
                println!("bridge: refused {}: its certificate does not verify", core::str::from_utf8(name).unwrap_or("?"));
                queue_ctl(&Frame::Bye { reason: 2 });
                pump();
                lose("refused: its certificate does not verify");
                return Ok(Done::Next);
            }
            s.peer_credit = credit;
            s.peer_name = pack_name(name);
            s.peer_key = key;
            transcript(Some(eph));
            Ok(Done::Next)
        }
        Frame::Auth { sig } => {
            let Some(h) = s.h.filter(|_| !s.authed) else { return Err(LinkError::BadFields(10)) };
            if !sshcrypto::link::verify(&s.peer_key, &h, &sig) {
                println!("bridge: refused {}: its signature does not check", peer_name());
                lose("refused: its signature does not check");
                return Ok(Done::Next);
            }
            // Everything the peer sends after this is sealed.
            s.authed = true;
            s.rx_cipher = s.keys_in.take().map(|k| ChachaPoly::new(&k));
            up_if_ready();
            Ok(Done::Next)
        }
        _ if !s.authed && !matches!(*f, Frame::Ping { .. } | Frame::Pong { .. } | Frame::Bye { .. }) => {
            // Nothing else before the peer has proved who it is.
            Err(LinkError::BadFields(0))
        }
        Frame::Deliver { target, question, ref msg } => deliver(target, question, msg),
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
            queue_ctl(&Frame::Pong { nonce });
            Ok(Done::Next)
        }
        Frame::Pong { .. } => Ok(Done::Next),
        Frame::Rekey { eph } => {
            on_rekey(eph);
            Ok(Done::Next)
        }
        Frame::Bye { reason } => {
            lose(match reason {
                2 => "refused by the peer: this instance's name or key is not in its peers",
                1 => "the peer could not read our frames",
                _ => "the peer closed the link",
            });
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
        // A sealed frame is opened in place first, once.
        let sealed = s.rx_cipher.is_some() && used >= s.rx_enc_from;
        if sealed && used >= s.rx_open {
            match open_sealed(used) {
                Ok(true) => {}
                Ok(false) => break,
                Err(why) => {
                    println!("bridge: {}", why);
                    return lose(why);
                }
            }
        }
        // The frame borrows the buffer; copy it out of `s` first.
        let buf: &[u8] = &rx()[used..s.rx_len];
        if !sealed && buf.len() > 4 && buf[4] == 1 {
            // A Hello, kept as it came for the transcript.
            let n = (u32::from_le_bytes(buf[..4].try_into().unwrap()) as usize + 4).min(HELLO_MAX).min(buf.len());
            s.peer_hello[..n].copy_from_slice(&buf[..n]);
            s.peer_hello_len = n;
        }
        match Frame::decode(buf) {
            Ok(None) => break,
            Err(e) => {
                println!("bridge: malformed frame from the peer ({:?})", e);
                queue_ctl(&Frame::Bye { reason: 1 });
                pump();
                return lose("malformed frame");
            }
            Ok(Some((f, len))) => match frame(&f) {
                Ok(Done::Next) => {
                    used += len + if sealed { TAG_LEN } else { 0 };
                    n += 1;
                    s.frames_in += 1;
                    if s.lost {
                        return;
                    }
                    if !sealed && s.rx_cipher.is_some() {
                        // That was the peer's Auth: all after it is sealed.
                        s.rx_enc_from = used;
                        s.rx_open = used;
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
        s.rx_enc_from = s.rx_enc_from.saturating_sub(used);
        s.rx_open = s.rx_open.saturating_sub(used);
        // The TCP window comes back as the buffer empties.
        let _ = rt::send(s.conn, NO_CAP, &Message::with(tag!("read"), [used as u64]));
    }
    queue_credit();
    pump();
}

/// Open the sealed frame at `at` in the receive buffer in place: `Ok(true)`
/// once it is plain (its tag stays behind it), `Ok(false)` if it has not
/// all come yet, `Err` if it fails its check.
fn open_sealed(at: usize) -> Result<bool, &'static str> {
    let s = b();
    let c = s.rx_cipher.as_ref().unwrap();
    let buf = &mut rx()[at..s.rx_len];
    if buf.len() < 4 {
        return Ok(false);
    }
    // The length word is little-endian in the frame; `length` reads the
    // plain bytes big-endian.
    let len = u32::from_le_bytes(c.length(s.rx_seq, buf[..4].try_into().unwrap()).to_be_bytes()) as usize;
    if len == 0 || len + 4 > FRAME_MAX {
        return Err("a sealed frame's length is wrong");
    }
    if buf.len() < 4 + len + TAG_LEN {
        return Ok(false);
    }
    let (packet, tag) = buf[..4 + len + TAG_LEN].split_at_mut(4 + len);
    if !c.open(s.rx_seq, packet, tag) {
        return Err("a frame from the peer failed its check");
    }
    packet[..4].copy_from_slice(&(len as u32).to_le_bytes());
    s.rx_seq = s.rx_seq.wrapping_add(1);
    s.rx_open = at + 4 + len + TAG_LEN;
    Ok(true)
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
    // The wire size of a `Deliver` frame depends only on its payload
    // length; refuse before exporting capabilities or taking a question
    // slot if the data queue cannot hold it.
    let payload_len = unsafe { d.payload() }.len();
    let need = Frame::Deliver { target: 0, question: 0, msg: Msg { tag: 0, data: [0; 5], caps: [CapDesc::None; 2], payload: &[] } }.len() + payload_len;
    if TX_DATA - s.data_len < need {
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
    queue_data(&Frame::Deliver { target: imp.remote, question, msg: Msg { tag: d.tag, data: d.data, caps, payload } });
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
        queue_ctl(&Frame::Broken { question, reason: d.data[0] as u8 });
    } else {
        let caps = export_caps(d).unwrap_or([CapDesc::None; 2]);
        // SAFETY: the payload belongs to this delivery.
        let payload = unsafe { d.payload() };
        queue_ctl(&Frame::Answer { question, msg: Msg { tag: d.tag, data: d.data, caps, payload } });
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

/// Our `Hello`, once the connection is up, the keeper has told us our
/// key and the entropy actor has given us a secret for this link.
fn hello() {
    let s = b();
    let (Some(key), Some(secret)) = (s.key, s.eph) else { return };
    if s.conn == NO_CAP || s.hello_sent || s.lost {
        return;
    }
    // Our X25519 public key (the shared secret comes with the peer's).
    let Ok((eph, _)) = sshcrypto::kex::x25519(secret, &[9; 32]) else { return };
    s.hello_sent = true;
    let (name, n) = rt::protocols::bridge::unpack_name(s.name);
    let f = Frame::Hello { version: VERSION, credit: CREDIT, name: &name[..n], key, eph };
    s.my_hello_len = f.encode(&mut s.my_hello).unwrap_or(0);
    queue_ctl(&f);
    pump();
    transcript(None);
}

fn peer_name() -> &'static str {
    static mut NAME: [u8; 16] = [0; 16];
    let (n, len) = rt::protocols::bridge::unpack_name(b().peer_name);
    let out = unsafe { &mut *core::ptr::addr_of_mut!(NAME) };
    *out = n;
    core::str::from_utf8(&out[..len]).unwrap_or("?")
}

/// Once both `Hello` frames are in (`peer_eph` with the peer's): the
/// shared secret, the transcript hash and the keys; then ask the keeper to
/// sign the hash.
fn transcript(peer_eph: Option<[u8; 32]>) {
    static mut PEER_EPH: Option<[u8; 32]> = None;
    let pe = unsafe { &mut *core::ptr::addr_of_mut!(PEER_EPH) };
    if peer_eph.is_some() {
        *pe = peer_eph;
    }
    let s = b();
    let (Some(secret), Some(theirs)) = (s.eph, *pe) else { return };
    if !s.hello_sent || s.h.is_some() {
        return;
    }
    let Ok((_, shared)) = sshcrypto::kex::x25519(secret, &theirs) else {
        return lose("refused: the peer's X25519 key is weak");
    };
    s.eph = None;
    let (mine, peers) = (&s.my_hello[..s.my_hello_len], &s.peer_hello[..s.peer_hello_len]);
    let connecting = s.mode == CONNECT;
    let h = if connecting { sshcrypto::link::transcript(mine, peers, &shared) } else { sshcrypto::link::transcript(peers, mine, &shared) };
    let (c2a, a2c) = sshcrypto::link::keys(&shared, &h);
    (s.keys_out, s.keys_in) = if connecting { (Some(c2a), Some(a2c)) } else { (Some(a2c), Some(c2a)) };
    s.h = Some(h);
    s.link_h = h;
    match rt::send_buf(s.keys, REPLY_NEW, &Message::new(tag!("linksign")), &h) {
        Ok(badge) => s.sign_ask = badge,
        Err(_) => lose("the key keeper did not answer"),
    }
}

/// The keeper signed our transcript hash: send `Auth`, and seal all we
/// send after it.
fn signed(sig: &[u8]) {
    let s = b();
    let Ok(sig) = <[u8; 64]>::try_from(sig) else { return lose("the key keeper would not sign") };
    queue_ctl(&Frame::Auth { sig });
    s.ctl_plain_end = s.ctl_len;
    s.tx_cipher = s.keys_out.take().map(|k| ChachaPoly::new(&k));
    s.auth_sent = true;
    pump();
    up_if_ready();
}

/// Look up a zero-padded name in the trust table.
fn trusted(s: &Bridge, name: &[u8; 16]) -> Option<([u8; 32], [u8; 64])> {
    let e = s.trust[..s.n_trust].iter().find(|t| &t.0 == name)?;
    Some((e.1, e.2))
}

/// Derive the next keys once both new ephemerals are known.
fn try_rekey_keys() {
    let s = b();
    if s.rekey_new.is_some() {
        return;
    }
    let (Some(secret), Some(my), Some(peer)) = (s.rekey_secret, s.rekey_my_eph, s.rekey_peer_eph) else { return };
    let Ok((_, shared)) = sshcrypto::kex::x25519(secret, &peer) else {
        return lose("rekey: the peer's X25519 key is weak");
    };
    let connecting = s.mode == CONNECT;
    let (conn, acc) = if connecting { (my, peer) } else { (peer, my) };
    let (h, c2a, a2c) = sshcrypto::link::rekey_keys(&shared, &s.link_h, &conn, &acc);
    s.rekey_new = Some((h, c2a, a2c));
}

/// Install the derived keys once our own `Rekey` frame has gone out.
fn finish_rekey() {
    let s = b();
    let (Some((h, c2a, a2c)), true) = (s.rekey_new, s.rekey_sent) else { return };
    let (tx, rx) = if s.mode == CONNECT { (c2a, a2c) } else { (a2c, c2a) };
    s.tx_cipher = Some(ChachaPoly::new(&tx));
    s.rx_cipher = Some(ChachaPoly::new(&rx));
    s.tx_seq = 0;
    s.rx_seq = 0;
    s.link_h = h;
    s.rekey_active = false;
    s.rekey_pending = false;
    s.rekey_sent = false;
    s.rekey_wait = false;
    s.rekey_secret = None;
    s.rekey_my_eph = None;
    s.rekey_peer_eph = None;
    s.rekey_new = None;
    s.rekey_ask = 0;
    let reply = core::mem::replace(&mut s.rekey_reply, NO_CAP);
    if reply != NO_CAP {
        let _ = rt::respond(reply, Response::Ok);
    }
    println!("bridge: rekeyed link with {}, sealed with fresh keys", peer_name());
}

/// A `Rekey` frame arrived.
fn on_rekey(eph: [u8; 32]) {
    let s = b();
    if !s.authed || s.lost {
        return;
    }
    if s.rekey_peer_eph.is_some() {
        return lose("a duplicate rekey request");
    }
    s.rekey_peer_eph = Some(eph);
    if s.rekey_secret.is_some() {
        try_rekey_keys();
        if s.lost {
            return;
        }
        if s.rekey_sent {
            finish_rekey();
            pump();
        }
    } else if s.rekey_active {
        // Our entropy request is still in flight; its answer completes this.
    } else {
        s.rekey_active = true;
        let ask = rt::send(s.entropy, REPLY_NEW, &Message::with(tag!("random"), [32])).unwrap_or(0);
        if ask == 0 {
            return lose("rekey: no entropy source");
        }
        s.rekey_ask = ask;
    }
}

/// Both `Auth` frames done: the link is up.
fn up_if_ready() {
    let s = b();
    if !(s.authed && s.auth_sent) || s.up || s.lost {
        return;
    }
    s.up = true;
    println!("bridge: link up with {}, key checked, sealed ({} credit each way)", peer_name(), CREDIT);
    if s.init != NO_CAP {
        let _ = rt::respond(core::mem::replace(&mut s.init, NO_CAP), up());
    }
    if s.peer_ask != NO_CAP && s.pool_len > 0 {
        peer(core::mem::replace(&mut s.peer_ask, NO_CAP));
    }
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
    if TX_CTL - s.ctl_len >= (Frame::Ping { nonce: s.tick }).len() {
        queue_ctl(&Frame::Ping { nonce: s.tick });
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
    // Rekey state dies with the link.
    let rekey_reply = core::mem::replace(&mut s.rekey_reply, NO_CAP);
    if rekey_reply != NO_CAP {
        refuse(rekey_reply, Error::Dead);
    }
    s.rekey_active = false;
    s.rekey_ask = 0;
    s.rekey_secret = None;
    s.rekey_my_eph = None;
    s.rekey_peer_eph = None;
    s.rekey_new = None;
    s.rekey_pending = false;
    s.rekey_sent = false;
    s.rekey_wait = false;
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

/// Take the accepted connection, or connect, once everything is granted.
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
        Request::Keys { keys, entropy } => {
            s.keys = rt::keep(keys).unwrap_or(NO_CAP);
            s.key_ask = rt::send(s.keys, REPLY_NEW, &Message::new(tag!("linkpublic"))).unwrap_or(0);
            s.entropy = rt::keep(entropy).unwrap_or(NO_CAP);
            s.eph_ask = rt::send(s.entropy, REPLY_NEW, &Message::with(tag!("random"), [32])).unwrap_or(0);
            if s.eph_ask == 0 {
                lose("no entropy source, so no link key exchange");
            }
        }
        Request::Tamper => {
            s.tamper = true;
            let _ = rt::respond(d.reply, Response::Ok);
        }
        Request::Rekey => {
            if !s.up || s.lost {
                refuse(d.reply, Error::Dead);
            } else if s.rekey_active || s.rekey_pending || s.rekey_reply != NO_CAP {
                refuse(d.reply, Error::Full);
            } else if let Ok(k) = rt::keep(d.reply) {
                s.rekey_active = true;
                s.rekey_reply = k;
                s.rekey_ask = rt::send(s.entropy, REPLY_NEW, &Message::with(tag!("random"), [32])).unwrap_or(0);
                if s.rekey_ask == 0 {
                    s.rekey_active = false;
                    let k = core::mem::replace(&mut s.rekey_reply, NO_CAP);
                    refuse(k, Error::Dead);
                }
            }
        }
        Request::Trust { peers } => {
            if peers.len() < TRUST_HEADER || (peers.len() - TRUST_HEADER) % TRUST_ENTRY != 0 {
                return refuse(d.reply, Error::BadCap);
            }
            s.ca_key.copy_from_slice(&peers[..TRUST_HEADER]);
            s.n_trust = 0;
            for e in peers[TRUST_HEADER..].chunks_exact(TRUST_ENTRY).take(MAX_TRUST) {
                s.trust[s.n_trust] = (e[..16].try_into().unwrap(), e[16..48].try_into().unwrap(), e[48..112].try_into().unwrap());
                s.n_trust += 1;
            }
            // If the link is already up, its peer must still be trusted.
            if s.up && s.peer_name != [0; 2] {
                let mut padded = [0u8; 16];
                padded[..8].copy_from_slice(&s.peer_name[0].to_le_bytes());
                padded[8..].copy_from_slice(&s.peer_name[1].to_le_bytes());
                let known = trusted(s, &padded);
                let ok = known.is_some_and(|(key, cert)| {
                    key == s.peer_key && (cert == [0; 64] || (s.ca_key != [0; 32] && sshcrypto::link::verify_cert(&s.ca_key, core::str::from_utf8(&padded).unwrap_or("").trim_end_matches('\0').as_bytes(), &key, &cert)))
                });
                if !ok {
                    queue_ctl(&Frame::Bye { reason: 2 });
                    pump();
                    lose("peer was revoked");
                }
            }
        }
        Request::Publish { name } => {
            if s.n_published < s.published.len() {
                s.published[s.n_published] = name;
                s.n_published += 1;
            }
        }
        Request::Offer { name, actor } => {
            let kept = rt::keep(actor).unwrap_or(NO_CAP);
            match s.offered.iter_mut().find(|(_, c)| *c == NO_CAP) {
                Some(o) if kept != NO_CAP => *o = (name, kept),
                _ if kept != NO_CAP => {
                    let _ = rt::drop_cap(kept);
                }
                _ => {}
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
                queue_ctl(&Frame::Bye { reason: 0 });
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
        if s.eph_ask != 0 && d.badge == s.eph_ask {
            s.eph_ask = 0;
            // SAFETY: the payload belongs to this delivery.
            match <[u8; 32]>::try_from(unsafe { d.payload() }) {
                Ok(e) if d.tag == tag!("random") => {
                    s.eph = Some(e);
                    hello();
                }
                _ => lose("no random bytes for the link key exchange"),
            }
            return;
        }
        if s.rekey_ask != 0 && d.badge == s.rekey_ask {
            s.rekey_ask = 0;
            // SAFETY: the payload belongs to this delivery.
            let Ok(secret) = <[u8; 32]>::try_from(unsafe { d.payload() }) else {
                return lose("rekey: no random bytes");
            };
            if d.tag != tag!("random") {
                return lose("rekey: no random bytes");
            }
            let Ok((eph, _)) = sshcrypto::kex::x25519(secret, &[9; 32]) else {
                return lose("rekey: X25519 failed");
            };
            s.rekey_secret = Some(secret);
            s.rekey_my_eph = Some(eph);
            try_rekey_keys();
            if s.lost {
                return;
            }
            queue_ctl(&Frame::Rekey { eph });
            s.rekey_pending = true;
            pump();
            return;
        }
        if s.sign_ask != 0 && d.badge == s.sign_ask {
            s.sign_ask = 0;
            // SAFETY: the payload belongs to this delivery.
            return signed(if d.tag == tag!("signature") { unsafe { d.payload() } } else { &[] });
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
