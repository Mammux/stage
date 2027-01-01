//! The connection actor: SSH's transport layer (RFC 4253, SSH design
//! step 6) over one routed TCP connection.
//!
//! - Version exchange, then binary packets: unencrypted until the first
//!   NEWKEYS, then `chacha20-poly1305@openssh.com` (block size 8, the
//!   length encrypted apart, a 16-byte tag).
//! - Key exchange: `mlkem768x25519-sha256` or `curve25519-sha256`, host
//!   key `ssh-ed25519`, signed by the key keeper (`#sign` of the 32-byte
//!   exchange hash through a caretaker). Strict kex
//!   (`kex-strict-s-v00@openssh.com`): KEXINIT must come first, nothing
//!   else may come during the first exchange, and sequence numbers start
//!   again at every NEWKEYS. `ext-info-s`: EXT_INFO with
//!   `server-sig-algs` after the first NEWKEYS.
//! - Rekeying: the client may start a new exchange at any time; the
//!   server starts one after 1 GiB in either direction.
//! - Randomness: one 32-byte seed from the entropy actor, then a ChaCha20
//!   generator of its own.
//!
//! - Login (RFC 4252, step 7): `publickey` with `ssh-ed25519` only,
//!   against `authorized_keys`, read once through a file system caretaker
//!   before the key exchange. A query without a signature gets PK_OK if
//!   the key is listed; a signed request is checked over the session
//!   identifier. The line's `stage-profile=admin|user` (default user)
//!   fixes the profile, which the server is told (`#logged_in`). Six
//!   failures end the connection.
//! - The connection protocol (RFC 4254): one `session` channel, with
//!   `pty-req`, `shell` and `window-change`; everything else is refused.
//!   `shell` makes the server start the session shell, whose terminal we
//!   are: channel data goes to it as `#bytes` (CR LF, CR NUL and bare LF
//!   become CR), its `#write` comes back as channel data within the
//!   client's window. We give the client a 64 KiB window and top it up
//!   as the shell takes the bytes. When the shell exits we send
//!   `exit-status`, EOF and CLOSE.

use rt::console;
use rt::fs::Fs;
use rt::abi::{kind, tag, CapSlot, Delivery, Message, NO_CAP, PAYLOAD_MAX};
use rt::exec::{ask, ask_buf, Executor};
use rt::println;
use rt::protocols::users as users_proto;
use sshcrypto::cipher::{ChachaPoly, TAG_LEN};
use sshcrypto::kex;
use sshcrypto::rng::Rng;
use sshcrypto::sha2::{Digest, Sha256};

use crate::wire::{base64, first_common, has, R, W};
use crate::{cap, BYE, PROFILE_ADMIN, PROFILE_USER, ROUTE, TTY};

const VERSION: &[u8] = b"SSH-2.0-Stage_0.1";
const KEX_ALGS: [&[u8]; 3] = [b"mlkem768x25519-sha256", b"curve25519-sha256", b"curve25519-sha256@libssh.org"];
const HOSTKEY: &[u8] = b"ssh-ed25519";
const CIPHER: &[u8] = b"chacha20-poly1305@openssh.com";

/// The largest packet accepted (RFC 4253 asks for 35,000) and buffers.
const PACKET_MAX: usize = 35_000;
const IN_MAX: usize = 40 * 1024;
const OUT_MAX: usize = 48 * 1024;
/// Bytes written to the stack and not yet acknowledged, at most.
const IN_FLIGHT: usize = 16 * 1024;
/// The stack's initial window: credit we start with.
const INITIAL_CREDIT: usize = 4096;
/// Rekey after this many bytes in either direction.
const REKEY_BYTES: u64 = 1 << 30;
const ROUTE_BATCH: u64 = 8;
/// The channel window we give the client, and the largest data packet.
const WINDOW: u32 = 64 * 1024;
const CHAN_MAX_PACKET: u32 = 32 * 1024;
/// Shell output waiting for the client's window.
const CHOUT_MAX: usize = 32 * 1024;
/// `authorized_keys`: at most this long and this many keys.
const AUTH_MAX: usize = 8192;
const MAX_KEYS: usize = 32;
const MAX_ATTEMPTS: u32 = 6;

// Message numbers.
const DISCONNECT: u8 = 1;
const IGNORE: u8 = 2;
const UNIMPLEMENTED: u8 = 3;
const DEBUG: u8 = 4;
const SERVICE_REQUEST: u8 = 5;
const SERVICE_ACCEPT: u8 = 6;
const EXT_INFO: u8 = 7;
const KEXINIT: u8 = 20;
const NEWKEYS: u8 = 21;
const KEX_ECDH_INIT: u8 = 30;
const KEX_ECDH_REPLY: u8 = 31;
const USERAUTH_REQUEST: u8 = 50;
const USERAUTH_FAILURE: u8 = 51;
const USERAUTH_SUCCESS: u8 = 52;
const USERAUTH_PK_OK: u8 = 60;
const GLOBAL_REQUEST: u8 = 80;
const REQUEST_FAILURE: u8 = 82;
const CHANNEL_OPEN: u8 = 90;
const CHANNEL_OPEN_CONFIRMATION: u8 = 91;
const CHANNEL_OPEN_FAILURE: u8 = 92;
const CHANNEL_WINDOW_ADJUST: u8 = 93;
const CHANNEL_DATA: u8 = 94;
const CHANNEL_EXTENDED_DATA: u8 = 95;
const CHANNEL_EOF: u8 = 96;
const CHANNEL_CLOSE: u8 = 97;
const CHANNEL_REQUEST: u8 = 98;
const CHANNEL_SUCCESS: u8 = 99;
const CHANNEL_FAILURE: u8 = 100;

// Disconnect reasons.
const PROTOCOL_ERROR: u32 = 2;
const KEY_EXCHANGE_FAILED: u32 = 3;
const MAC_ERROR: u32 = 5;
const SERVICE_NOT_AVAILABLE: u32 = 7;
const NO_MORE_AUTH_METHODS: u32 = 14;

#[derive(Clone, Copy, PartialEq)]
enum Phase {
    Version,
    Packets,
    Closed,
}

#[derive(Clone, Copy, PartialEq)]
enum Alg {
    Hybrid,
    Curve,
}

pub struct Conn {
    conn: CapSlot,
    server: CapSlot,
    keys: CapSlot,
    entropy: CapSlot,
    fs: CapSlot,
    users: CapSlot,
    shell: CapSlot,
    exec: Executor<2, 512>,
    rng: Option<Rng>,
    host_pub: [u8; 32],
    phase: Phase,
    // Input: bytes from the stack, and the credit it still has from us.
    inb: [u8; IN_MAX],
    ilen: usize,
    credit: usize,
    owed: u64,
    // Output: bytes for the stack.
    out: [u8; OUT_MAX],
    olen: usize,
    unacked: usize,
    v_c: [u8; 255],
    v_c_len: usize,
    // Key exchange.
    i_s: [u8; 512],
    i_s_len: usize,
    i_c: [u8; 4096],
    i_c_len: usize,
    alg: Option<Alg>,
    /// Between a KEXINIT and the client's NEWKEYS.
    in_kex: bool,
    /// We sent our KEXINIT for the exchange in progress.
    sent_kexinit: bool,
    /// Waiting for the key keeper's signature: input waits too.
    signing: bool,
    strict: bool,
    ext_info: bool,
    session_id: Option<[u8; 32]>,
    /// The client-to-server keys of the exchange in progress, used from
    /// the client's NEWKEYS on.
    next_rx: Option<ChachaPoly>,
    rx: Option<ChachaPoly>,
    tx: Option<ChachaPoly>,
    seq_rx: u32,
    seq_tx: u32,
    /// Packets received, for strict kex: the first must be KEXINIT.
    packets_rx: u64,
    bytes_since_kex: u64,
    pub kexes: u32,
    ended: bool,
    /// The server has handed over what came before the route (`#routed`);
    /// until then routed events wait in `HELD`.
    routed: bool,
    held_len: usize,
    held_closed: bool,
    // Login.
    keys_pub: [[u8; 32]; MAX_KEYS],
    keys_admin: [bool; MAX_KEYS],
    nkeys: usize,
    attempts: u32,
    /// A login lookup for the users service is in flight: input waits.
    authing: bool,
    auth_signed: bool,
    auth_user: [u8; users_proto::PRINCIPAL_MAX],
    auth_user_len: u8,
    auth_key: [u8; 32],
    auth_blob: [u8; 64],
    auth_blob_len: u8,
    /// 0 until login, then the profile.
    profile: u64,
    // The session channel.
    chan: bool,
    peer_chan: u32,
    peer_window: u64,
    peer_max: u32,
    /// Window we still give the client, and what the shell has taken
    /// since we last topped it up.
    our_window: u32,
    taken: u32,
    shell_asked: bool,
    cr: bool,
    cols: u32,
    rows: u32,
    pend_len: usize,
    chout_len: usize,
    dropped: u64,
    /// A shell's `#flush`, answered once its output is on its way.
    flush_waiter: CapSlot,
    /// The shell exited: close the channel once its output is out.
    exit_pending: bool,
    sent_close: bool,
}

/// Channel data for the shell, not yet taken (fits the whole window).
static mut PEND: [u8; WINDOW as usize] = [0; WINDOW as usize];
/// The shell's output, not yet in channel data.
static mut CHOUT: [u8; CHOUT_MAX] = [0; CHOUT_MAX];
/// `authorized_keys` as read.
static mut AUTH: [u8; AUTH_MAX] = [0; AUTH_MAX];

static mut HELD: [u8; 8192] = [0; 8192];

pub static mut C: Conn = Conn {
    conn: NO_CAP,
    server: NO_CAP,
    keys: NO_CAP,
    entropy: NO_CAP,
    fs: NO_CAP,
    users: NO_CAP,
    shell: NO_CAP,
    exec: Executor::new(),
    rng: None,
    host_pub: [0; 32],
    phase: Phase::Version,
    inb: [0; IN_MAX],
    ilen: 0,
    credit: INITIAL_CREDIT,
    owed: 0,
    out: [0; OUT_MAX],
    olen: 0,
    unacked: 0,
    v_c: [0; 255],
    v_c_len: 0,
    i_s: [0; 512],
    i_s_len: 0,
    i_c: [0; 4096],
    i_c_len: 0,
    alg: None,
    in_kex: false,
    sent_kexinit: false,
    signing: false,
    strict: false,
    ext_info: false,
    session_id: None,
    next_rx: None,
    rx: None,
    tx: None,
    seq_rx: 0,
    seq_tx: 0,
    packets_rx: 0,
    bytes_since_kex: 0,
    kexes: 0,
    ended: false,
    routed: false,
    held_len: 0,
    held_closed: false,
    keys_pub: [[0; 32]; MAX_KEYS],
    keys_admin: [false; MAX_KEYS],
    nkeys: 0,
    attempts: 0,
    authing: false,
    auth_signed: false,
    auth_user: [0; users_proto::PRINCIPAL_MAX],
    auth_user_len: 0,
    auth_key: [0; 32],
    auth_blob: [0; 64],
    auth_blob_len: 0,
    profile: 0,
    chan: false,
    peer_chan: 0,
    peer_window: 0,
    peer_max: 0,
    our_window: 0,
    taken: 0,
    shell_asked: false,
    cr: false,
    cols: 0,
    rows: 0,
    pend_len: 0,
    chout_len: 0,
    dropped: 0,
    flush_waiter: NO_CAP,
    exit_pending: false,
    sent_close: false,
};

fn me() -> &'static mut Conn {
    unsafe { &mut *core::ptr::addr_of_mut!(C) }
}

/// Scratch space for one packet (payload or wire form).
static mut SCRATCH: [u8; PACKET_MAX + 64] = [0; PACKET_MAX + 64];
static mut PAYLOAD: [u8; PACKET_MAX] = [0; PACKET_MAX];

pub fn handle(d: &'static Delivery) {
    let c = me();
    if c.exec.deliver(d) {
        return;
    }
    if d.kind == kind::REPLY && d.tag == tag!("writable") {
        // The shell's mailbox has room again.
        return to_shell();
    }
    match (d.badge, d.tag) {
        (0, t) if t == tag!("conn") => start(),
        (0, t) if t == tag!("shell") => {
            // The server started the shell: we are its terminal.
            c.shell = cap(tag!("shell"));
            to_shell();
        }
        // SAFETY: the payload belongs to this delivery.
        (TTY, _) => match console::Request::decode(d, unsafe { d.payload() }) {
            Ok(Some(console::Request::Write { data })) => {
                let chout = unsafe { &mut *core::ptr::addr_of_mut!(CHOUT) };
                let n = data.len().min(CHOUT_MAX - c.chout_len);
                chout[c.chout_len..c.chout_len + n].copy_from_slice(&data[..n]);
                c.chout_len += n;
                c.dropped += (data.len() - n) as u64;
                pump();
            }
            Ok(Some(console::Request::Flush)) => {
                if c.chout_len == 0 {
                    let _ = rt::respond(d.reply, console::Response::Ok);
                } else {
                    if c.flush_waiter != NO_CAP {
                        let _ = rt::respond(c.flush_waiter, console::Response::Ok);
                        let _ = rt::drop_cap(c.flush_waiter);
                    }
                    c.flush_waiter = rt::keep(d.reply).unwrap_or(NO_CAP);
                }
            }
            _ => {}
        },
        (BYE, t) if t == tag!("done") => {
            c.exit_pending = true;
            pump();
        }
        // What the listener got first, from the server.
        (0, t) if t == tag!("data") => received(unsafe { d.payload() }),
        (0, t) if t == tag!("closed") => finish("the peer closed"),
        (0, t) if t == tag!("routed") => {
            c.routed = true;
            let n = c.held_len;
            c.held_len = 0;
            let held = unsafe { &*core::ptr::addr_of!(HELD) };
            received(&held[..n]);
            if c.held_closed {
                finish("the peer closed");
            }
        }
        (ROUTE, t) if t == tag!("data") => {
            // SAFETY: the payload belongs to this delivery.
            let p = unsafe { d.payload() };
            routed_message();
            if c.routed {
                received(p);
            } else {
                // Before `#routed`: after what the server still has for us.
                let held = unsafe { &mut *core::ptr::addr_of_mut!(HELD) };
                let n = p.len().min(held.len() - c.held_len);
                held[c.held_len..c.held_len + n].copy_from_slice(&p[..n]);
                c.held_len += n;
                c.credit = c.credit.saturating_sub(p.len());
            }
        }
        (ROUTE, t) if t == tag!("sent") => {
            c.unacked = c.unacked.saturating_sub(d.data[1] as usize);
            routed_message();
            flush();
            pump();
        }
        (ROUTE, t) if t == tag!("closed") => {
            routed_message();
            if c.routed {
                finish("the peer closed");
            } else {
                c.held_closed = true;
            }
        }
        _ => {}
    }
}

fn start() {
    let c = me();
    c.conn = cap(tag!("conn"));
    c.server = cap(tag!("server"));
    c.keys = cap(tag!("keys"));
    c.entropy = cap(tag!("entropy"));
    c.fs = cap(tag!("fs"));
    c.users = cap(tag!("users"));
    // Our version first; the client sends its own without waiting.
    out(VERSION);
    out(b"\r\n");
    if c.exec.spawn(seed()).is_err() {
        finish("no room to start");
    }
}

/// A seed from the entropy actor and the host's public key; then KEXINIT.
async fn seed() {
    let c = me();
    // A reply's payload lives in the receive page until the next
    // delivery: copy each before asking again.
    let seed = match ask(c.entropy, &Message::with(tag!("random"), [32])) {
        Ok(a) => a.await.payload_array::<32>(),
        Err(_) => None,
    };
    let public = match ask(me().keys, &Message::new(tag!("public"))) {
        Ok(a) => a.await.payload_array::<32>(),
        Err(_) => None,
    };
    let (Some(s), Some(p)) = (seed, public) else {
        return finish("no entropy or host key");
    };
    // Input waits until the generator is there, so read the keys first.
    let n = read_authorized().await;
    parse_authorized(n);
    let c = me();
    c.rng = Some(Rng::new(s));
    c.host_pub = p;
    send_kexinit();
    process();
}

/// Read `authorized_keys` into `AUTH`; its length (0 if none).
async fn read_authorized() -> usize {
    let fs = me().fs;
    if fs == NO_CAP {
        return 0;
    }
    let Ok(file) = Fs(fs).open(b"authorized_keys").await else { return 0 };
    let len = (file.size as usize).min(AUTH_MAX);
    let auth = unsafe { &mut *core::ptr::addr_of_mut!(AUTH) };
    let mut off = 0;
    while off < len {
        match Fs(fs).read(file, off as u64, &mut auth[off..len]).await {
            Ok(n) if n > 0 => off += n,
            _ => return 0,
        }
    }
    len
}

/// `[stage-profile=admin|user] ssh-ed25519 <base64> [comment]` lines.
fn parse_authorized(n: usize) {
    let c = me();
    let auth = unsafe { &*core::ptr::addr_of!(AUTH) };
    for line in auth[..n].split(|&b| b == b'\n') {
        let mut words = line.split(|&b| b == b' ' || b == b'\t').filter(|w| !w.is_empty());
        let Some(mut w) = words.next() else { continue };
        if w.starts_with(b"#") {
            continue;
        }
        let mut admin = false;
        if let Some(p) = w.strip_prefix(b"stage-profile=") {
            admin = p == b"admin";
            let Some(next) = words.next() else { continue };
            w = next;
        }
        let (true, Some(b64)) = (w == HOSTKEY, words.next()) else { continue };
        let mut blob = [0u8; 64];
        if let (Some(51), Some(k)) = (base64(b64, &mut blob), key_of(&blob[..51])) {
            if c.nkeys < MAX_KEYS {
                c.keys_pub[c.nkeys] = k;
                c.keys_admin[c.nkeys] = admin;
                c.nkeys += 1;
            }
        }
    }
    println!("sshd: {} key(s) allowed to log in", c.nkeys);
}

/// The Ed25519 key in an `ssh-ed25519` public key blob.
fn key_of(blob: &[u8]) -> Option<[u8; 32]> {
    let mut r = R::new(blob);
    if r.string()? != HOSTKEY {
        return None;
    }
    let k = r.string()?;
    if !r.is_empty() {
        return None;
    }
    k.try_into().ok()
}

/// Is `key` listed, and as admin? Every entry is compared, in constant
/// time.
fn listed(key: &[u8; 32]) -> Option<bool> {
    let c = me();
    let mut found = None;
    for i in 0..c.nkeys {
        if sshcrypto::ct_eq(&c.keys_pub[i], key) {
            found = Some(c.keys_admin[i]);
        }
    }
    found
}

/// One message from the stack dealt with: its credit back in batches.
fn routed_message() {
    let c = me();
    c.owed += 1;
    if c.owed >= ROUTE_BATCH {
        let _ = rt::send(c.conn, NO_CAP, &Message::with(tag!("credit"), [0, c.owed]));
        c.owed = 0;
    }
}

/// Bytes from the peer: buffer them, give the stack as much credit as we
/// have room for, and run what is complete.
fn received(p: &[u8]) {
    let c = me();
    if c.phase == Phase::Closed {
        return;
    }
    let n = p.len().min(IN_MAX - c.ilen);
    c.inb[c.ilen..c.ilen + n].copy_from_slice(&p[..n]);
    c.ilen += n;
    c.credit = c.credit.saturating_sub(p.len());
    c.bytes_since_kex += p.len() as u64;
    process();
    grant();
}

/// Keep the stack's credit at the room left in the input buffer (the
/// stack caps its window at 64 KiB).
fn grant() {
    let c = me();
    let room = IN_MAX - c.ilen;
    if room > c.credit && c.phase != Phase::Closed {
        let more = room - c.credit;
        let _ = rt::send(c.conn, NO_CAP, &Message::with(tag!("read"), [more as u64]));
        c.credit += more;
    }
}

fn consume(n: usize) {
    let c = me();
    c.inb.copy_within(n..c.ilen, 0);
    c.ilen -= n;
}

/// Run every complete line or packet in the input buffer.
fn process() {
    loop {
        let c = me();
        if c.signing || c.rng.is_none() || c.ended || c.authing {
            return;
        }
        match c.phase {
            Phase::Closed => return,
            Phase::Version => {
                let Some(nl) = c.inb[..c.ilen].iter().position(|&b| b == b'\n') else {
                    if c.ilen > 255 {
                        disconnect(PROTOCOL_ERROR, "no version line");
                    }
                    return;
                };
                let mut line = &c.inb[..nl];
                if line.last() == Some(&b'\r') {
                    line = &line[..line.len() - 1];
                }
                if line.starts_with(b"SSH-") {
                    if !line.starts_with(b"SSH-2.0-") || line.len() > c.v_c.len() {
                        return disconnect(PROTOCOL_ERROR, "only SSH 2.0");
                    }
                    let n = line.len();
                    c.v_c[..n].copy_from_slice(line);
                    c.v_c_len = n;
                    c.phase = Phase::Packets;
                }
                // Other lines before the version are allowed and ignored.
                consume(nl + 1);
            }
            Phase::Packets => {
                if !packet() {
                    return;
                }
            }
        }
    }
}

/// Take one packet off the input buffer and handle it; false if none is
/// complete yet.
fn packet() -> bool {
    let c = me();
    if c.ilen < 4 {
        return false;
    }
    let first: [u8; 4] = c.inb[..4].try_into().unwrap();
    let len = match &c.rx {
        Some(k) => k.length(c.seq_rx, first),
        None => u32::from_be_bytes(first),
    } as usize;
    let aligned = if c.rx.is_some() { len % 8 == 0 } else { (len + 4) % 8 == 0 };
    if !(5..=PACKET_MAX).contains(&len) || !aligned {
        disconnect(PROTOCOL_ERROR, "bad packet length");
        return false;
    }
    let tag_len = if c.rx.is_some() { TAG_LEN } else { 0 };
    let total = 4 + len + tag_len;
    if c.ilen < total {
        return false;
    }
    if let Some(k) = &c.rx {
        let mut tag = [0u8; TAG_LEN];
        tag.copy_from_slice(&c.inb[4 + len..total]);
        if !k.open(c.seq_rx, &mut c.inb[..4 + len], &tag) {
            disconnect(MAC_ERROR, "corrupt packet");
            return false;
        }
    }
    let pad = c.inb[4] as usize;
    if pad < 4 || pad + 1 > len {
        disconnect(PROTOCOL_ERROR, "bad padding");
        return false;
    }
    let n = len - 1 - pad;
    let payload = unsafe { &mut *core::ptr::addr_of_mut!(PAYLOAD) };
    payload[..n].copy_from_slice(&c.inb[5..5 + n]);
    let seq = c.seq_rx;
    c.seq_rx = c.seq_rx.wrapping_add(1);
    c.packets_rx += 1;
    consume(total);
    if n == 0 {
        disconnect(PROTOCOL_ERROR, "empty packet");
        return false;
    }
    message(&payload[..n], seq);
    true
}

/// Send one packet with `payload`.
fn send(payload: &[u8]) {
    let c = me();
    if c.phase == Phase::Closed || payload.len() > PACKET_MAX - 64 {
        return;
    }
    let aad = if c.tx.is_some() { 4 } else { 0 };
    let len = 4 + 1 + payload.len();
    let mut pad = 8 - (len - aad) % 8;
    if pad < 4 {
        pad += 8;
    }
    let packet_len = 1 + payload.len() + pad;
    let buf = unsafe { &mut *core::ptr::addr_of_mut!(SCRATCH) };
    buf[..4].copy_from_slice(&(packet_len as u32).to_be_bytes());
    buf[4] = pad as u8;
    buf[5..5 + payload.len()].copy_from_slice(payload);
    if let Some(r) = c.rng.as_mut() {
        r.fill(&mut buf[5 + payload.len()..4 + packet_len]);
    }
    let mut n = 4 + packet_len;
    if let Some(k) = &c.tx {
        let tag = k.seal(c.seq_tx, &mut buf[..n]);
        buf[n..n + TAG_LEN].copy_from_slice(&tag);
        n += TAG_LEN;
    }
    c.seq_tx = c.seq_tx.wrapping_add(1);
    c.bytes_since_kex += n as u64;
    out(&buf[..n]);
}

/// Queue bytes for the stack and send what it has room for.
fn out(p: &[u8]) {
    let c = me();
    let n = p.len().min(OUT_MAX - c.olen);
    if n < p.len() {
        println!("sshd: output buffer full, closing");
        c.phase = Phase::Closed;
    }
    c.out[c.olen..c.olen + n].copy_from_slice(&p[..n]);
    c.olen += n;
    flush();
}

fn flush() {
    let c = me();
    while c.olen > 0 && c.unacked < IN_FLIGHT {
        let n = c.olen.min(IN_FLIGHT - c.unacked).min(PAYLOAD_MAX);
        if rt::send_buf(c.conn, NO_CAP, &Message::new(tag!("write")), &c.out[..n]).is_err() {
            break;
        }
        c.unacked += n;
        c.out.copy_within(n..c.olen, 0);
        c.olen -= n;
    }
}

fn disconnect(reason: u32, why: &str) {
    let c = me();
    if c.phase == Phase::Closed {
        return;
    }
    let mut b = [0u8; 128];
    let mut w = W::new(&mut b);
    w.u8(DISCONNECT).u32(reason).string(why.as_bytes()).string(b"");
    let n = w.n;
    if c.phase == Phase::Packets {
        send(&b[..n]);
    }
    c.phase = Phase::Closed;
    let _ = rt::send(c.conn, NO_CAP, &Message::new(tag!("close")));
    println!("sshd: disconnecting: {}", why);
    finish(why);
}

/// Tell the server the connection is over (once): `#ended(1)` if the
/// shell exited, `#ended(0)` otherwise.
fn finish(why: &str) {
    let c = me();
    if !c.ended {
        c.ended = true;
        println!("sshd: connection over: {}", why);
        c.phase = Phase::Closed;
        let code = c.exit_pending as u64;
        let _ = rt::send_buf(c.server, NO_CAP, &Message::with(tag!("ended"), [code]), why.as_bytes());
    }
}

// ---- Messages -----------------------------------------------------------

fn message(p: &[u8], seq: u32) {
    let c = me();
    let kex_msg = matches!(p[0], KEXINIT | NEWKEYS | KEX_ECDH_INIT);
    // Strict kex: the first packet is KEXINIT (checked there), and nothing
    // but the exchange's own messages until the first one ends.
    if c.strict && c.kexes == 0 && !kex_msg {
        return disconnect(PROTOCOL_ERROR, "unexpected message during strict key exchange");
    }
    if p[0] >= CHANNEL_OPEN && c.profile == 0 {
        return disconnect(PROTOCOL_ERROR, "channel message before login");
    }
    match p[0] {
        DISCONNECT => {
            c.phase = Phase::Closed;
            finish("the client disconnected");
        }
        IGNORE | DEBUG | UNIMPLEMENTED => {}
        KEXINIT => kexinit(p),
        KEX_ECDH_INIT => ecdh_init(p),
        NEWKEYS => newkeys(),
        _ if c.in_kex => disconnect(PROTOCOL_ERROR, "unexpected message during key exchange"),
        SERVICE_REQUEST => {
            let mut r = R::new(&p[1..]);
            match r.string() {
                Some(b"ssh-userauth") => {
                    let mut b = [0u8; 32];
                    let mut w = W::new(&mut b);
                    w.u8(SERVICE_ACCEPT).string(b"ssh-userauth");
                    let n = w.n;
                    send(&b[..n]);
                }
                _ => disconnect(SERVICE_NOT_AVAILABLE, "no such service"),
            }
        }
        USERAUTH_REQUEST => userauth(p),
        CHANNEL_OPEN => channel_open(p),
        CHANNEL_WINDOW_ADJUST => {
            let mut r = R::new(&p[1..]);
            if let (Some(0), Some(n), true) = (r.u32(), r.u32(), c.chan) {
                c.peer_window = (c.peer_window + n as u64).min(u32::MAX as u64);
                pump();
            }
        }
        CHANNEL_DATA | CHANNEL_EXTENDED_DATA => {
            let mut r = R::new(&p[1..]);
            let _ = r.u32();
            if p[0] == CHANNEL_EXTENDED_DATA {
                let _ = r.u32();
            }
            let Some(data) = r.string() else { return disconnect(PROTOCOL_ERROR, "bad channel data") };
            if !c.chan || data.len() > c.our_window as usize {
                return disconnect(PROTOCOL_ERROR, "channel data beyond the window");
            }
            c.our_window -= data.len() as u32;
            if p[0] == CHANNEL_DATA {
                input(data);
            } else {
                c.taken += data.len() as u32;
            }
            to_shell();
        }
        CHANNEL_EOF | CHANNEL_SUCCESS | CHANNEL_FAILURE => {}
        CHANNEL_CLOSE => {
            if c.chan && !c.sent_close {
                close_channel();
            }
            finish("the client closed the channel");
        }
        CHANNEL_REQUEST => channel_request(p),
        GLOBAL_REQUEST => {
            let mut r = R::new(&p[1..]);
            let _ = r.string();
            if r.bool() == Some(true) {
                send(&[REQUEST_FAILURE]);
            }
        }
        _ => {
            let mut b = [0u8; 8];
            let mut w = W::new(&mut b);
            w.u8(UNIMPLEMENTED).u32(seq);
            let n = w.n;
            send(&b[..n]);
        }
    }
    if c.phase == Phase::Packets && !c.in_kex && c.bytes_since_kex > REKEY_BYTES {
        // Our turn to start a new exchange.
        send_kexinit();
    }
}

fn send_kexinit() {
    let c = me();
    let Some(rng) = c.rng.as_mut() else { return };
    let cookie: [u8; 16] = rng.bytes();
    let first = c.session_id.is_none();
    let mut kexes = [0u8; 160];
    let mut kw = W::new(&mut kexes);
    kw.bytes(KEX_ALGS[0]).bytes(b",").bytes(KEX_ALGS[1]).bytes(b",").bytes(KEX_ALGS[2]);
    if first {
        kw.bytes(b",ext-info-s,kex-strict-s-v00@openssh.com");
    }
    let kn = kw.n;
    let mut w = W::new(&mut c.i_s);
    w.u8(KEXINIT).bytes(&cookie).string(&kexes[..kn]).string(HOSTKEY).string(CIPHER).string(CIPHER);
    // Never used: the cipher brings its own integrity, so no MAC is
    // negotiated; a name is listed only because the field may not be empty.
    w.string(b"hmac-sha2-256").string(b"hmac-sha2-256").string(b"none").string(b"none");
    w.string(b"").string(b"").bool(false).u32(0);
    c.i_s_len = w.n;
    c.sent_kexinit = true;
    c.in_kex = true;
    let n = c.i_s_len;
    let copy = c.i_s;
    send(&copy[..n]);
}

fn kexinit(p: &[u8]) {
    let c = me();
    if p.len() > c.i_c.len() {
        return disconnect(PROTOCOL_ERROR, "KEXINIT too long");
    }
    if c.in_kex && c.i_c_len > 0 && c.alg.is_some() {
        return disconnect(PROTOCOL_ERROR, "second KEXINIT in one exchange");
    }
    if p.len() < 17 {
        return disconnect(PROTOCOL_ERROR, "KEXINIT too short");
    }
    c.i_c[..p.len()].copy_from_slice(p);
    c.i_c_len = p.len();
    let mut r = R::new(&p[17..]);
    let lists: [Option<&[u8]>; 8] = core::array::from_fn(|_| r.string());
    let [Some(kex_l), Some(host_l), Some(enc_cs), Some(enc_sc), Some(_), Some(_), Some(comp_cs), Some(comp_sc)] = lists else {
        return disconnect(PROTOCOL_ERROR, "bad KEXINIT");
    };
    if c.session_id.is_none() {
        c.strict = has(kex_l, b"kex-strict-c-v00@openssh.com");
        if c.strict && c.packets_rx != 1 {
            return disconnect(PROTOCOL_ERROR, "strict key exchange: KEXINIT was not the first packet");
        }
        c.ext_info = has(kex_l, b"ext-info-c");
    }
    c.alg = match first_common(kex_l, &KEX_ALGS) {
        Some(b"mlkem768x25519-sha256") => Some(Alg::Hybrid),
        Some(_) => Some(Alg::Curve),
        None => None,
    };
    let fits = has(host_l, HOSTKEY) && has(enc_cs, CIPHER) && has(enc_sc, CIPHER) && has(comp_cs, b"none") && has(comp_sc, b"none");
    if c.alg.is_none() || !fits {
        return disconnect(KEY_EXCHANGE_FAILED, "no common algorithms");
    }
    if !c.sent_kexinit {
        // The client started a new exchange: answer with ours.
        send_kexinit();
    }
}

fn hash_string(h: &mut Sha256, s: &[u8]) {
    h.update((s.len() as u32).to_be_bytes());
    h.update(s);
}

fn ecdh_init(p: &[u8]) {
    let c = me();
    let (Some(alg), true) = (c.alg, c.in_kex && c.sent_kexinit && c.i_c_len > 0) else {
        return disconnect(PROTOCOL_ERROR, "KEX_ECDH_INIT out of turn");
    };
    let mut r = R::new(&p[1..]);
    let Some(q_c) = r.string() else { return disconnect(PROTOCOL_ERROR, "bad KEX_ECDH_INIT") };
    let rng = c.rng.as_mut().unwrap();
    // Q_S and K (as it is hashed: an mpint for curve25519, a string for
    // the hybrid).
    let mut q_s = [0u8; kex::HYBRID_REPLY_LEN];
    let mut k_enc = [0u8; 69];
    let (q_s_len, k_len) = match alg {
        Alg::Curve => match kex::x25519(rng.bytes(), q_c) {
            Ok((ours, k)) => {
                q_s[..32].copy_from_slice(&ours);
                let mut m = [0u8; 65];
                let n = crate::wire::mpint(&k, &mut m);
                k_enc[..n].copy_from_slice(&m[..n]);
                (32, n)
            }
            Err(_) => return disconnect(KEY_EXCHANGE_FAILED, "bad curve25519 key"),
        },
        Alg::Hybrid => match kex::hybrid(q_c, rng.bytes(), rng.bytes()) {
            Ok((reply, k)) => {
                q_s.copy_from_slice(&reply);
                k_enc[..4].copy_from_slice(&32u32.to_be_bytes());
                k_enc[4..36].copy_from_slice(&k);
                (kex::HYBRID_REPLY_LEN, 36)
            }
            Err(_) => return disconnect(KEY_EXCHANGE_FAILED, "bad hybrid key"),
        },
    };
    let mut k_s = [0u8; 51];
    let mut w = W::new(&mut k_s);
    w.string(HOSTKEY).string(&c.host_pub);
    let mut h = Sha256::new();
    hash_string(&mut h, &c.v_c[..c.v_c_len]);
    hash_string(&mut h, VERSION);
    hash_string(&mut h, &c.i_c[..c.i_c_len]);
    hash_string(&mut h, &c.i_s[..c.i_s_len]);
    hash_string(&mut h, &k_s);
    hash_string(&mut h, q_c);
    hash_string(&mut h, &q_s[..q_s_len]);
    h.update(&k_enc[..k_len]);
    let hash: [u8; 32] = h.finalize().into();
    let sid = *c.session_id.get_or_insert(hash);
    // Keys: client to server ('C'), server to client ('D'); 64 bytes each.
    let derive = |letter: u8| {
        let k1 = sshcrypto::sha256(&[&k_enc[..k_len], &hash, &[letter], &sid]);
        let k2 = sshcrypto::sha256(&[&k_enc[..k_len], &hash, &k1]);
        let mut key = [0u8; 64];
        key[..32].copy_from_slice(&k1);
        key[32..].copy_from_slice(&k2);
        key
    };
    let (mut kc, mut kd) = (derive(b'C'), derive(b'D'));
    c.next_rx = Some(ChachaPoly::new(&kc));
    let tx = ChachaPoly::new(&kd);
    kc.fill(0);
    kd.fill(0);
    k_enc.fill(0);
    // The reply waits for the key keeper's signature; input waits too.
    c.signing = true;
    if c.exec.spawn(reply(hash, k_s, q_s, q_s_len, tx)).is_err() {
        disconnect(KEY_EXCHANGE_FAILED, "no room to sign");
    }
}

async fn reply(hash: [u8; 32], k_s: [u8; 51], q_s: [u8; kex::HYBRID_REPLY_LEN], q_s_len: usize, tx: ChachaPoly) {
    let sig = match ask_buf(me().keys, &Message::new(tag!("sign")), &hash) {
        Ok(a) => a.await,
        Err(_) => return disconnect(KEY_EXCHANGE_FAILED, "the host key is gone"),
    };
    let Some(sig) = sig.payload_array::<64>() else {
        return disconnect(KEY_EXCHANGE_FAILED, "no signature");
    };
    let c = me();
    let buf = unsafe { &mut *core::ptr::addr_of_mut!(PAYLOAD) };
    let mut sig_blob = [0u8; 83];
    let mut w = W::new(&mut sig_blob);
    w.string(HOSTKEY).string(&sig);
    let mut w = W::new(&mut buf[..]);
    w.u8(KEX_ECDH_REPLY).string(&k_s).string(&q_s[..q_s_len]).string(&sig_blob);
    let n = w.n;
    let mut copy = [0u8; 1400];
    copy[..n].copy_from_slice(&buf[..n]);
    send(&copy[..n]);
    send(&[NEWKEYS]);
    c.tx = Some(tx);
    if c.strict {
        c.seq_tx = 0;
    }
    if c.ext_info && c.kexes == 0 {
        let mut b = [0u8; 64];
        let mut w = W::new(&mut b);
        w.u8(EXT_INFO).u32(1).string(b"server-sig-algs").string(HOSTKEY);
        let n = w.n;
        send(&b[..n]);
    }
    c.signing = false;
    process();
    grant();
}

fn newkeys() {
    let c = me();
    let Some(k) = c.next_rx.take() else {
        return disconnect(PROTOCOL_ERROR, "NEWKEYS out of turn");
    };
    c.rx = Some(k);
    if c.strict {
        c.seq_rx = 0;
    }
    c.in_kex = false;
    c.sent_kexinit = false;
    c.i_c_len = 0;
    c.alg = None;
    c.kexes += 1;
    c.bytes_since_kex = 0;
    if c.kexes == 1 {
        println!("sshd: keys exchanged{}", if c.strict { " (strict kex)" } else { "" });
    } else {
        println!("sshd: keys exchanged again (exchange {})", c.kexes);
    }
    pump();
}

// ---- Login ----------------------------------------------------------------

fn userauth(p: &[u8]) {
    let c = me();
    if c.profile != 0 {
        // Requests after success are ignored (RFC 4252, section 5.1).
        return;
    }
    if c.authing {
        return;
    }
    let mut r = R::new(&p[1..]);
    let (Some(user), Some(service), Some(method)) = (r.string(), r.string(), r.string()) else {
        return disconnect(PROTOCOL_ERROR, "bad USERAUTH_REQUEST");
    };
    if method == b"none" {
        return auth_failure(false);
    }
    if service != b"ssh-connection" || method != b"publickey" {
        return auth_failure(true);
    }
    let (Some(signed), Some(alg), Some(blob)) = (r.bool(), r.string(), r.string()) else {
        return disconnect(PROTOCOL_ERROR, "bad publickey request");
    };
    let Some(key) = (if alg == HOSTKEY { key_of(blob) } else { None }) else {
        println!("sshd: refused a public key that is not in authorized_keys");
        return auth_failure(true);
    };
    if signed {
        let Some(sig_blob) = r.string() else {
            return disconnect(PROTOCOL_ERROR, "bad publickey request");
        };
        let mut sr = R::new(sig_blob);
        let (Some(HOSTKEY), Some(sig)) = (sr.string(), sr.string()) else {
            return auth_failure(true);
        };
        // What the client signed (RFC 4252, section 7).
        let Some(sid) = c.session_id else { return auth_failure(true) };
        let mut data = [0u8; 1024];
        let mut w = W::new(&mut data);
        w.string(&sid).u8(USERAUTH_REQUEST).string(user).string(service).string(b"publickey").bool(true).string(alg).string(blob);
        let n = w.n;
        if n >= data.len() || !sshcrypto::ed25519::verify(&key, &data[..n], sig) {
            println!("sshd: a login signature did not check");
            return auth_failure(true);
        }
    }
    let c = me();
    let un = user.len().min(users_proto::PRINCIPAL_MAX);
    c.auth_user[..un].copy_from_slice(&user[..un]);
    c.auth_user_len = un as u8;
    c.auth_key = key;
    let bn = blob.len().min(64);
    c.auth_blob[..bn].copy_from_slice(&blob[..bn]);
    c.auth_blob_len = bn as u8;
    c.auth_signed = signed;
    c.authing = true;
    if c.exec.spawn(lookup_login()).is_err() {
        c.authing = false;
        auth_failure(true);
    }
}

/// Ask the users service (or the legacy `authorized_keys` table) whether
/// the pending public key may log in, and finish the authentication.
async fn lookup_login() {
    let c = me();
    let user = c.auth_user;
    let ulen = c.auth_user_len as usize;
    let key = c.auth_key;
    let users_cap = c.users;
    let mut answered_keys = false;
    let mut authorized = false;
    let mut role = 0u64;
    let mut new_mode = false;
    if users_cap != NO_CAP {
        let principal = &user[..ulen];
        let req = users_proto::Request::Keys { principal }.encode();
        if let Ok(a) = ask_buf(users_cap, &req.message, req.payload) {
            let d = a.await;
            if d.kind == kind::REPLY && d.tag == tag!("keys") {
                answered_keys = true;
                let count = (d.data[1] as usize).min(users_proto::MAX_KEYS);
                let mut found = false;
                d.with_payload(|p| {
                    if p.len() == count * 32 {
                        for i in 0..count {
                            if sshcrypto::ct_eq(&p[i * 32..(i + 1) * 32], &key) {
                                found = true;
                            }
                        }
                    }
                });
                if found {
                    authorized = true;
                    role = d.data[0];
                    new_mode = true;
                }
            }
        }
    }
    let has_at = user[..ulen].contains(&b'@');
    if !authorized && !answered_keys && !has_at {
        // Legacy local login: any key in authorized_keys, with its profile.
        if let Some(admin) = listed(&key) {
            authorized = true;
            role = admin as u64;
            new_mode = false;
        }
    }
    finish_auth(authorized, role, new_mode);
}

fn finish_auth(authorized: bool, role: u64, new_mode: bool) {
    let c = me();
    c.authing = false;
    if !authorized {
        println!("sshd: refused a public key that is not in authorized_keys");
        auth_failure(true);
        process();
        grant();
        return;
    }
    if !c.auth_signed {
        let mut b = [0u8; 128];
        let mut w = W::new(&mut b);
        w.u8(USERAUTH_PK_OK).string(HOSTKEY).string(&c.auth_blob[..c.auth_blob_len as usize]);
        let n = w.n;
        send(&b[..n]);
        process();
        grant();
        return;
    }
    send(&[USERAUTH_SUCCESS]);
    c.profile = if role != 0 { PROFILE_ADMIN } else { PROFILE_USER };
    let user = c.auth_user;
    let ulen = c.auth_user_len as usize;
    let m = Message::with(tag!("logged_in"), [c.profile, new_mode as u64]);
    let _ = rt::send_buf(c.server, NO_CAP, &m, &user[..ulen]);
    process();
    grant();
}

/// USERAUTH_FAILURE, or the end after too many.
fn auth_failure(counts: bool) {
    let c = me();
    if counts {
        c.attempts += 1;
        if c.attempts >= MAX_ATTEMPTS {
            return disconnect(NO_MORE_AUTH_METHODS, "too many authentication failures");
        }
    }
    let mut b = [0u8; 32];
    let mut w = W::new(&mut b);
    w.u8(USERAUTH_FAILURE).string(b"publickey").bool(false);
    let n = w.n;
    send(&b[..n]);
}

// ---- The session channel ------------------------------------------------

fn channel_open(p: &[u8]) {
    let c = me();
    let mut r = R::new(&p[1..]);
    let (Some(kind), Some(sender), Some(window), Some(max)) = (r.string(), r.u32(), r.u32(), r.u32()) else {
        return disconnect(PROTOCOL_ERROR, "bad CHANNEL_OPEN");
    };
    let mut b = [0u8; 96];
    let mut w = W::new(&mut b);
    if kind == b"session" && !c.chan {
        c.chan = true;
        c.peer_chan = sender;
        c.peer_window = window as u64;
        c.peer_max = max;
        c.our_window = WINDOW;
        w.u8(CHANNEL_OPEN_CONFIRMATION).u32(sender).u32(0).u32(WINDOW).u32(CHAN_MAX_PACKET);
    } else {
        // SSH_OPEN_ADMINISTRATIVELY_PROHIBITED.
        w.u8(CHANNEL_OPEN_FAILURE).u32(sender).u32(1).string(b"one session channel only").string(b"");
    }
    let n = w.n;
    send(&b[..n]);
}

fn channel_request(p: &[u8]) {
    let c = me();
    let mut r = R::new(&p[1..]);
    let (Some(0), Some(kind), Some(want_reply), true) = (r.u32(), r.string(), r.bool(), c.chan) else {
        return disconnect(PROTOCOL_ERROR, "bad CHANNEL_REQUEST");
    };
    let ok = match kind {
        b"pty-req" => {
            let (_term, cols, rows) = (r.string(), r.u32(), r.u32());
            c.cols = cols.unwrap_or(0);
            c.rows = rows.unwrap_or(0);
            true
        }
        b"window-change" => {
            // Recorded; the shell has no use for it yet.
            c.cols = r.u32().unwrap_or(c.cols);
            c.rows = r.u32().unwrap_or(c.rows);
            true
        }
        b"shell" if !c.shell_asked => {
            c.shell_asked = true;
            let _ = rt::send(c.server, NO_CAP, &Message::new(tag!("shell")));
            true
        }
        _ => false,
    };
    if want_reply {
        let mut b = [0u8; 8];
        let mut w = W::new(&mut b);
        w.u8(if ok { CHANNEL_SUCCESS } else { CHANNEL_FAILURE }).u32(c.peer_chan);
        let n = w.n;
        send(&b[..n]);
    }
}

/// Channel data for the shell: CR LF, CR NUL and a bare LF become CR.
fn input(data: &[u8]) {
    let c = me();
    let pend = unsafe { &mut *core::ptr::addr_of_mut!(PEND) };
    for &b in data {
        let was_cr = core::mem::replace(&mut c.cr, b == b'\r');
        let b = match b {
            0 | b'\n' if was_cr => {
                c.taken += 1;
                continue;
            }
            b'\n' => b'\r',
            b => b,
        };
        // Fits: what waits here is within the window we gave.
        if c.pend_len < pend.len() {
            pend[c.pend_len] = b;
            c.pend_len += 1;
        }
    }
}

/// Hand the shell what waits for it, as far as its mailbox has room, and
/// top up the client's window.
fn to_shell() {
    let c = me();
    let pend = unsafe { &mut *core::ptr::addr_of_mut!(PEND) };
    let mut off = 0;
    while c.shell != NO_CAP && off < c.pend_len {
        let n = (c.pend_len - off).min(PAYLOAD_MAX);
        if rt::send_buf_or_wait(c.shell, NO_CAP, &Message::new(tag!("bytes")), &pend[off..off + n]).is_err() {
            break;
        }
        off += n;
    }
    if off > 0 {
        pend.copy_within(off..c.pend_len, 0);
        c.pend_len -= off;
        c.taken += off as u32;
    }
    if c.taken >= WINDOW / 4 && c.phase == Phase::Packets && !c.in_kex && !c.sent_close {
        let mut b = [0u8; 16];
        let mut w = W::new(&mut b);
        w.u8(CHANNEL_WINDOW_ADJUST).u32(c.peer_chan).u32(c.taken);
        let n = w.n;
        send(&b[..n]);
        c.our_window += c.taken;
        c.taken = 0;
    }
}

/// Shell output into channel data, as far as the client's window and our
/// output buffer allow; then a waiting `#flush`, and the end of the
/// channel once the shell has exited.
fn pump() {
    let c = me();
    if c.phase != Phase::Packets || c.in_kex || !c.chan || c.sent_close {
        return;
    }
    let chout = unsafe { &mut *core::ptr::addr_of_mut!(CHOUT) };
    let mut b = [0u8; 16 * 1024 + 16];
    while c.chout_len > 0 && c.peer_window > 0 && c.olen < OUT_MAX / 2 {
        let n = c.chout_len.min(c.peer_window as usize).min(c.peer_max as usize).min(16 * 1024);
        let mut w = W::new(&mut b);
        w.u8(CHANNEL_DATA).u32(c.peer_chan).string(&chout[..n]);
        let m = w.n;
        send(&b[..m]);
        chout.copy_within(n..c.chout_len, 0);
        c.chout_len -= n;
        c.peer_window -= n as u64;
    }
    if c.chout_len == 0 && c.flush_waiter != NO_CAP {
        let _ = rt::respond(c.flush_waiter, console::Response::Ok);
        let _ = rt::drop_cap(c.flush_waiter);
        c.flush_waiter = NO_CAP;
    }
    if c.exit_pending && c.chout_len == 0 {
        let mut b = [0u8; 48];
        let mut w = W::new(&mut b);
        w.u8(CHANNEL_REQUEST).u32(c.peer_chan).string(b"exit-status").bool(false).u32(0);
        let n = w.n;
        send(&b[..n]);
        let mut w = W::new(&mut b);
        w.u8(CHANNEL_EOF).u32(c.peer_chan);
        let n = w.n;
        send(&b[..n]);
        close_channel();
    }
}

fn close_channel() {
    let c = me();
    let mut b = [0u8; 8];
    let mut w = W::new(&mut b);
    w.u8(CHANNEL_CLOSE).u32(c.peer_chan);
    let n = w.n;
    send(&b[..n]);
    c.sent_close = true;
}
