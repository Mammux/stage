//! Links to other Stage instances (networked messages; named links).
//!
//! Root keeps a table of links, each a bridge (`user/bridge`) in a domain
//! of its own on shard 0 of the stack:
//!
//! - with `link=listen` at boot, root listens on TCP port 4433 and starts
//!   a bridge for every connection it accepts (`ACCEPT`), one at a time:
//!   the listener has one message of credit, so the stack holds a new
//!   connection's bytes back until its bridge has routed them;
//! - with `link=connect:PORT` at boot, or the shell's `link connect`
//!   (`#linkto(ip, port)`), it starts a bridge that connects (`CONNECT`).
//!
//! Each bridge publishes `lecho` (a small echo service in root's domain,
//! started with the first link) and `fs`. Once a link is up, root looks
//! the peer's `fs` up through its registry and registers the proxy with
//! our name server as `fs@NAME`, after the name the peer gave in its
//! `Hello`: the shell's `NAME:` names (`ls beta:`, `cat beta:FILE`,
//! `cp beta:A B`) use it. A link to a name already linked, or to our own
//! name, is closed. When a link is lost, root unregisters `fs@NAME` and
//! ends the bridge's domain. An outbound link retries from its first
//! failed attempt and reconnects after loss as a new session (a new
//! bridge and handshake, with backoff 1, 2, 4, 8, 16, then 30 s), until
//! stopped with `link close NAME`; an inbound link takes over the old
//! lost row's session when its peer comes back. `#links` lists the table
//! for the shell, with the session number of each up link.
//!
//! With `demo=link` (the kernel adds `LINK_CHECKS` to the boot word) the
//! connecting end instead checks, through the bridge and the peer's (see
//! xtask):
//! 1. the peer's registry, and `lecho` and `fs` found through it with
//!    `rt::nameserver::lookup`, unchanged;
//! 2. 100 asks to the peer's `lecho`, answered in order with their
//!    payloads, and the round trip;
//! 3. the peer's disk listed through `rt::fs::Fs`, unchanged;
//! 4. a capability to our own `lecho` sent to the peer, which asks it and
//!    answers with what it said (questions both ways);
//! 5. 5,000 one-way messages through `rt::bridge::Push`, whose barrier
//!    windows keep the link's data queue from overflowing: the peer counts
//!    them all;
//! 6. a name the peer does not publish is not found;
//! 7. once we drop our proxies, the peer's bridge holds no exports;
//! 8. after "link: freeze the peer now" (xtask stops the peer's QEMU),
//!    the keepalive gives up within seconds, the ask in flight breaks,
//!    and sends to the proxies fail with `Dead`.
//!
//! It runs on an executor of its own, with room for the clients' copy
//! buffers.

use rt::abi::{kind, rights, tag, CapSlot, Delivery, Error, Message, NO_CAP};
use rt::bridge::Bridge;
use rt::exec::{call, call_buf, CallError, Executor};
use rt::fs::Fs;
use rt::println;
use rt::protocols::bridge::{addr, pack_name, Request, ACCEPT, CONNECT, CONTROL, TRUST_ENTRY, TRUST_HEADER};
use rt::protocols::domain::SpawnRequest;
use rt::protocols::peers::{parse_ca, parse_line, PeerPolicy};

use crate::boot::{admin, b, client, load_program_with, net_client, only, NET_KMEM, ROOT_DOMAIN, SPAWN, TIMER};
use crate::sessions::sleep_ms;

/// In the boot word: run `demo=link`'s checks (kernel `LINK_CHECKS`).
const CHECKS: u64 = 4;
/// The TCP port links are accepted on (`link=listen`).
const PORT: u16 = 4433;
/// The host, as the guest sees it on QEMU's user network.
const HOST: u32 = 0x0a00_0202;
/// One-way messages in the flow-control check.
const TALLY: u64 = 5000;
/// Links at once.
const MAX_LINKS: usize = 8;
/// Badge of root's listener capability (the stack's `#accepted`).
const ACCEPTS: u64 = 1 << 63 | 0x6c69_6e6b;

/// The checks (`demo=link`) need room for the clients' copy buffers; the
/// links' own tasks less.
static mut LX: Executor<1, 2048> = Executor::new();
static mut CX: Executor<4, 128> = Executor::new();

fn lx() -> &'static mut Executor<1, 2048> {
    unsafe { &mut *core::ptr::addr_of_mut!(LX) }
}

fn cx() -> &'static mut Executor<4, 128> {
    unsafe { &mut *core::ptr::addr_of_mut!(CX) }
}

#[derive(Clone, Copy, PartialEq)]
enum State {
    Free,
    Connecting,
    Up,
    /// An outbound link waiting for its next reconnect attempt.
    Retrying,
    Lost,
}

#[derive(Clone, Copy)]
struct Link {
    state: State,
    /// Accepted (else we connected), and the other end's address.
    inbound: bool,
    ip: u32,
    port: u16,
    name: [u8; 16],
    name_len: usize,
    ctl: CapSlot,
    dom: CapSlot,
    /// Badge of our `WaitLost`, while the link is up.
    lost_badge: u64,
    why: [u8; 96],
    why_len: usize,
    /// Our proxy for the peer's runner (`run`), while the link is up.
    run: CapSlot,
    /// The guest domain the peer's programs run under (`run.rs`), made
    /// at its first `#run`.
    guest: CapSlot,
    /// Outbound links retry from the first attempt and reconnect after a
    /// session is lost (until closed manually).
    auto: bool,
    /// Failed reconnect attempts since the last up link, and the
    /// generation of the timer that will try next.
    retries: u32,
    retry_gen: u32,
    retry_at: u64,
    /// Successful sessions on this link slot (1 for the first up).
    session: u32,
    /// What our `peers` file permits this peer to do here, and the budgets
    /// of the programs it runs here.
    policy: PeerPolicy,
}

const NO_LINK: Link = Link { state: State::Free, inbound: false, ip: 0, port: 0, name: [0; 16], name_len: 0, ctl: NO_CAP, dom: NO_CAP, lost_badge: 0, why: [0; 96], why_len: 0, run: NO_CAP, guest: NO_CAP, auto: false, retries: 0, retry_gen: 0, retry_at: 0, session: 0, policy: PeerPolicy::new() };

/// Badge of the runner capability root offers each link's peer as `run`
/// (`RUNNER | generation << 8 | slot`): requests through it are the
/// peer's, and name the link they came through.
const RUNNER: u64 = 1 << 63 | 0x72_756e << 16;
const RUNNER_MASK: u64 = !0xffff;

/// Each slot's generation, bumped when it is reused, so a capability for
/// a lost link never reaches the link that took its slot.
static mut GENS: [u8; MAX_LINKS] = [0; MAX_LINKS];

fn runner_badge(i: usize) -> u64 {
    RUNNER | (unsafe { GENS[i] } as u64) << 8 | i as u64
}

struct Links {
    table: [Link; MAX_LINKS],
    listening: bool,
    /// A client capability to the stack, for listener credit.
    stack: CapSlot,
    lecho: CapSlot,
    lecho_started: bool,
    /// The disk's `peers` file as `Trust` entries, read once, and the
    /// policy for each entry by the same index.
    ca_key: [u8; 32],
    trust: [u8; MAX_TRUST * TRUST_ENTRY],
    policies: [PeerPolicy; MAX_TRUST],
    n_trust: usize,
    trust_read: bool,
    trust_done: bool,
}

static mut TRUST_WIRE: [u8; TRUST_HEADER + MAX_TRUST * TRUST_ENTRY] = [0; TRUST_HEADER + MAX_TRUST * TRUST_ENTRY];

static mut LINKS: Links = Links {
    table: [NO_LINK; MAX_LINKS],
    listening: false,
    stack: NO_CAP,
    lecho: NO_CAP,
    lecho_started: false,
    ca_key: [0; 32],
    trust: [0; MAX_TRUST * TRUST_ENTRY],
    policies: [PeerPolicy::new(); MAX_TRUST],
    n_trust: 0,
    trust_read: false,
    trust_done: false,
};

/// Instances in `peers` we keep.
const MAX_TRUST: usize = 32;
/// The key keeper's badge bit for links (`sshkeys`' `LINK_ONLY`).
const LINK_ONLY: u64 = 1 << 40;

/// Read the disk's `peers` (lines `NAME HEX`, `#` for comments) into
/// `Trust` entries, once.
async fn read_peers() {
    let l = links();
    if l.trust_read || !b().disk {
        // Another link's task may be reading it.
        while !links().trust_done && b().disk {
            sleep_ms(10).await;
        }
        return;
    }
    l.trust_read = true;
    let fs = Fs(crate::boot::sup().actor(crate::boot::FS_CHILD));
    // Static, so the task stays small (a spawned task is built on the
    // stack first).
    static mut PEERS_TEXT: [u8; 2048] = [0; 2048];
    let text = unsafe { &mut *core::ptr::addr_of_mut!(PEERS_TEXT) };
    let mut len = 0;
    if let Ok(f) = fs.open(b"peers").await {
        while len < f.size.min(text.len() as u64) as usize {
            match fs.read(f, len as u64, &mut text[len..]).await {
                Ok(0) | Err(_) => break,
                Ok(n) => len += n,
            }
        }
    }
    for line in text[..len].split(|&c| c == b'\n') {
        if let Some(ca) = parse_ca(line) {
            l.ca_key = ca;
            continue;
        }
        if l.n_trust == MAX_TRUST {
            break;
        }
        let Some(peer) = parse_line(line) else { continue };
        let base = l.n_trust * TRUST_ENTRY;
        l.trust[base..base + TRUST_ENTRY].copy_from_slice(&peer.trust);
        l.policies[l.n_trust] = peer.policy;
        l.n_trust += 1;
    }
    l.trust_done = true;
    println!("link: {} instance(s) in peers", l.n_trust);
}

fn links() -> &'static mut Links {
    unsafe { &mut *core::ptr::addr_of_mut!(LINKS) }
}

impl Links {
    fn policy_for(&self, name: &[u8]) -> PeerPolicy {
        let mut padded = [0u8; 16];
        let n = name.len().min(16);
        padded[..n].copy_from_slice(&name[..n]);
        (0..self.n_trust)
            .find(|&i| self.trust[i * TRUST_ENTRY..i * TRUST_ENTRY + 16] == padded)
            .map_or_else(PeerPolicy::new, |i| self.policies[i])
    }
}

/// Send the current CA key and trust entries to a bridge.
fn send_trust(ctl: CapSlot) -> Result<(), Error> {
    let l = links();
    let wire = unsafe { &mut *core::ptr::addr_of_mut!(TRUST_WIRE) };
    wire[..TRUST_HEADER].copy_from_slice(&l.ca_key);
    let n = l.n_trust * TRUST_ENTRY;
    wire[TRUST_HEADER..TRUST_HEADER + n].copy_from_slice(&l.trust[..n]);
    let w = Request::Trust { peers: &wire[..TRUST_HEADER + n] }.encode();
    rt::send_buf(ctl, NO_CAP, &w.message, w.payload).map(|_| ())
}

/// Drop `name` from the trust table (returns whether it was there).
fn remove_trust(name: &[u8]) -> bool {
    let l = links();
    if name.len() > 16 {
        return false;
    }
    let mut padded = [0u8; 16];
    padded[..name.len()].copy_from_slice(name);
    let Some(i) = (0..l.n_trust).find(|&i| l.trust[i * TRUST_ENTRY..i * TRUST_ENTRY + 16] == padded) else { return false };
    for j in i..l.n_trust - 1 {
        l.trust.copy_within((j + 1) * TRUST_ENTRY..(j + 2) * TRUST_ENTRY, j * TRUST_ENTRY);
        l.policies[j] = l.policies[j + 1];
    }
    l.n_trust -= 1;
    true
}

/// Revoke a peer at runtime: remove it from the trust table, push the
/// updated table to every bridge and close any current link to it.
fn revoke_peer(name: &[u8], cont: CapSlot) {
    if !remove_trust(name) {
        return answer(cont, false, b"not in peers");
    }
    let l = links();
    for i in 0..MAX_LINKS {
        let ctl = l.table[i].ctl;
        if ctl != NO_CAP {
            let _ = send_trust(ctl);
        }
    }
    for i in 0..MAX_LINKS {
        let link = &mut l.table[i];
        if link.state != State::Free && link.name_len == name.len() && &link.name[..link.name_len] == name {
            link.auto = false;
            link.set_why(b"revoked");
            if link.state == State::Up {
                let _ = rt::send(link.ctl, NO_CAP, &Request::Close.encode().message);
            } else if link.state == State::Retrying {
                link.retry_gen = link.retry_gen.wrapping_add(1);
                link.retry_at = 0;
                end(i);
            }
        }
    }
    answer(cont, true, b"revoked it");
}

/// Rekey an up link in band: the bridge answers the caller's continuation.
fn rekey_link(name: &[u8], cont: CapSlot) {
    let Some(l) = links().table.iter().find(|l| l.state == State::Up && l.name_len == name.len() && &l.name[..l.name_len] == name) else {
        return answer(cont, false, b"no up link to that instance");
    };
    if rt::send(l.ctl, cont, &Request::Rekey.encode().message).is_err() {
        answer(cont, false, b"could not reach the bridge");
    }
}

/// Budgets of programs link `i`'s peer runs here: (CPU ms, pages, kernel
/// memory bytes). The runner and its console relay both use these.
pub fn peer_budgets(i: usize) -> (u64, u64, u64) {
    let p = if i < MAX_LINKS { links().table[i].policy } else { PeerPolicy::new() };
    (p.cpu_ms, p.pages, p.kmem)
}

fn text(b: &[u8]) -> &str {
    core::str::from_utf8(b).unwrap_or("?")
}

impl Link {
    fn name(&self) -> &str {
        text(&self.name[..self.name_len])
    }
    fn set_why(&mut self, why: &[u8]) {
        let n = why.len().min(self.why.len());
        self.why[..n].copy_from_slice(&why[..n]);
        self.why_len = n;
    }
}

/// Answers for the links' tasks, the stack's `#accepted`, a link's
/// `WaitLost` answer, and the shell's `#links`, `#linkto`, `#linkclose`
/// and `#linktamper`.
pub fn deliver(d: &'static Delivery) -> bool {
    if lx().deliver(d) || cx().deliver(d) {
        return true;
    }
    if d.kind == kind::REPLY || d.kind == kind::BROKEN {
        if d.tag == tag!("linkretry") {
            retry_link_timer(d);
            return true;
        }
        let Some(i) = links().table.iter().position(|l| l.lost_badge != 0 && l.lost_badge == d.badge) else { return false };
        // SAFETY: the payload belongs to this delivery.
        lost(i, unsafe { d.payload() });
        return true;
    }
    if !d.is_request() {
        return false;
    }
    if d.badge == ACCEPTS {
        if d.tag == tag!("accepted") {
            accepted(d);
        }
        return true;
    }
    if d.badge & RUNNER_MASK == RUNNER {
        runner(d);
        return true;
    }
    if d.tag == tag!("runon") && d.badge & crate::boot::CLIENT != 0 {
        run_on(d);
        return true;
    }
    if d.tag == tag!("links") || d.tag == tag!("linkto") || d.tag == tag!("linktamper") || d.tag == tag!("linkclose") || d.tag == tag!("linkrekey") || d.tag == tag!("linkrevoke") {
        let refuse = |why: &[u8]| {
            let _ = rt::send_buf(d.reply, NO_CAP, &Message::new(tag!("failed")), why);
        };
        if !admin(d.badge) {
            refuse(b"not permitted");
        } else if !b().net {
            refuse(b"no network");
        } else if let Ok(k) = rt::keep(d.reply) {
            let started = match d.tag {
                t if t == tag!("links") => cx().spawn(list(k)).is_ok(),
                t if t == tag!("linkto") => cx().spawn(connect(d.data[0] as u32, d.data[1] as u16, k)).is_ok(),
                t if t == tag!("linkclose") => {
                    // SAFETY: the payload belongs to this delivery.
                    close_link(unsafe { d.payload() }, k);
                    true
                }
                t if t == tag!("linkrekey") => {
                    // SAFETY: the payload belongs to this delivery.
                    rekey_link(unsafe { d.payload() }, k);
                    true
                }
                t if t == tag!("linkrevoke") => {
                    // SAFETY: the payload belongs to this delivery.
                    revoke_peer(unsafe { d.payload() }, k);
                    true
                }
                _ => {
                    // SAFETY: the payload belongs to this delivery.
                    tamper(unsafe { d.payload() }, k);
                    true
                }
            };
            if !started {
                let _ = rt::send_buf(k, NO_CAP, &Message::new(tag!("failed")), b"busy, try again");
            }
        }
        return true;
    }
    false
}

/// Start what the boot word asks for, if anything: listen, or connect
/// (and with `CHECKS`, check the link).
pub fn start(word: u64) {
    let ok = match word & 3 {
        1 => cx().spawn(listen()).is_ok(),
        2 if word & CHECKS != 0 => lx().spawn(checks((word >> 8) as u16)).is_ok(),
        2 => cx().spawn(connect(HOST, (word >> 8) as u16, NO_CAP)).is_ok(),
        _ => true,
    };
    if !ok {
        println!("link: no room for the link's task");
    }
}

/// Accept links on `PORT`, one message of credit at a time.
async fn listen() {
    let l = links();
    if l.stack != NO_CAP {
        let _ = rt::drop_cap(core::mem::replace(&mut l.stack, NO_CAP));
    }
    l.stack = net_client(0, 16);
    let Ok(me) = rt::mint(crate::boot::SELF, ACCEPTS, rights::SEND | rights::GRANT) else { return };
    let mut m = Message::with(tag!("listen"), [PORT as u64, 1]);
    m.caps[0] = me;
    let r = call(l.stack, &m).await;
    let _ = rt::drop_cap(me);
    match r {
        Ok(d) if d.tag != tag!("error") => {
            l.listening = true;
            println!("link: {} accepts links on tcp port {}", text(&b().name[..b().name_len]), PORT);
        }
        _ => println!("link: could not listen on tcp port {}", PORT),
    }
}

/// The stack's shard 0 was restarted: existing links' connections are
/// gone, so mark them lost (outbound ones reconnect through the proxy),
/// and re-listen if this instance was accepting links.
pub fn shard_restarted() {
    let was_listening = links().listening;
    links().listening = false;
    for i in 0..MAX_LINKS {
        let state = links().table[i].state;
        if matches!(state, State::Up | State::Connecting) {
            lost(i, b"the network stack restarted");
        }
    }
    let _ = rt::drop_cap(core::mem::replace(&mut links().stack, NO_CAP));
    if was_listening && cx().spawn(listen()).is_err() {
        println!("link: no room to listen again after the stack restart");
    }
}

/// A free slot in the table (a lost link's is reused).
fn slot() -> Option<usize> {
    let t = &mut links().table;
    let i = t.iter().position(|l| l.state == State::Free).or_else(|| t.iter().position(|l| l.state == State::Lost))?;
    t[i] = NO_LINK;
    unsafe { GENS[i] = GENS[i].wrapping_add(1) };
    t[i].state = State::Connecting;
    Some(i)
}

/// The stack offered a connection on `PORT`: start its bridge.
fn accepted(d: &Delivery) {
    let Ok(conn) = rt::keep(d.caps[0]) else { return };
    let i = slot();
    let spawned = i.map(|i| {
        let l = &mut links().table[i];
        (l.inbound, l.ip, l.port) = (true, d.data[1] as u32, d.data[2] as u16);
        cx().spawn(async move {
            establish(i, ACCEPT, 0, conn, NO_CAP, true).await;
        })
        .is_ok()
    });
    if spawned != Some(true) {
        println!("link: refused a link from {}: no room", Ip(d.data[1] as u32));
        if let Some(i) = i {
            links().table[i] = NO_LINK;
        }
        let _ = rt::send(conn, NO_CAP, &Message::new(tag!("close")));
        let _ = rt::drop_cap(conn);
        credit();
    }
}

/// The listener's message of credit back: the next connection may come.
fn credit() {
    let _ = rt::send(links().stack, NO_CAP, &Message::with(tag!("credit"), [PORT as u64, 1]));
}

/// `#linkto(ip, port)` from the shell (`cont` answers it), or the boot
/// word's `link=connect:PORT`.
async fn connect(ip: u32, port: u16, cont: CapSlot) {
    let Some(i) = slot() else {
        return answer(cont, false, b"no room for another link");
    };
    (links().table[i].ip, links().table[i].port) = (ip, port);
    links().table[i].auto = true;
    establish(i, CONNECT, addr(ip, port), NO_CAP, cont, true).await;
}

fn answer(cont: CapSlot, ok: bool, text: &[u8]) {
    if cont != NO_CAP {
        let _ = rt::send_buf(cont, NO_CAP, &Message::new(if ok { tag!("ok") } else { tag!("failed") }), text);
    }
}

/// Start link `i`'s bridge and wait for the link; then share the peer's
/// file system. Answers `cont`, if any, with what became of it.
async fn establish(i: usize, mode: u64, a: u64, conn: CapSlot, cont: CapSlot, share: bool) -> Option<CapSlot> {
    let l = links();
    if !l.lecho_started {
        l.lecho_started = true;
        match start_lecho().await {
            Ok(c) => links().lecho = c,
            Err(e) => println!("link: could not start lecho: {:?}", e),
        }
    }
    read_peers().await;
    let started = start_bridge(i, mode, a, conn).await;
    if mode == ACCEPT {
        credit();
    }
    let mut why = [0u8; 96];
    let mut w = Cursor { buf: &mut why, len: 0 };
    let peer = match started {
        Ok(ctl) => match Bridge(ctl).init().await {
            Ok(p) => Ok(p),
            Err(_) => {
                // The bridge says why.
                let mut lost = [0u8; 96];
                let n = Bridge(ctl).why(&mut lost).await;
                let _ = core::fmt::Write::write_str(&mut w, text(&lost[..n]));
                Err("")
            }
        },
        Err(_) => Err("could not start a bridge"),
    };
    let up = match peer {
        Ok((full, n)) => {
            let name = &full[..n];
            {
                let l = &mut links().table[i];
                l.name[..n].copy_from_slice(name);
                l.name_len = n;
            }
            let me = &b().name[..b().name_len];
            let twice = links().table.iter().enumerate().any(|(j, o)| j != i && o.state == State::Up && &o.name[..o.name_len] == name);
            if name == me || twice {
                links().table[i].auto = false;
                let _ = core::fmt::Write::write_fmt(&mut w, format_args!("{} is {}", text(name), if twice { "linked already" } else { "this instance's own name" }));
                let _ = call(links().table[i].ctl, &Request::Close.encode().message).await;
                None
            } else {
                Some((full, n))
            }
        }
        Err(e) => {
            let _ = core::fmt::Write::write_str(&mut w, e);
            None
        }
    };
    let Some((name, n)) = up else {
        let len = w.len;
        let (ip, port, inbound, retry, session) = {
            let l = &mut links().table[i];
            l.set_why(&why[..len]);
            (l.ip, l.port, l.inbound, l.auto && !l.inbound, l.session)
        };
        if retry && session > 0 {
            println!("link: reconnecting to {}:{} failed ({}); will try again", Ip(ip), port, text(&why[..len]));
        } else if retry {
            println!("link: could not link to {}:{} ({}); will retry", Ip(ip), port, text(&why[..len]));
        } else {
            println!("link: no link {} {}:{}: {}", if inbound { "from" } else { "to" }, Ip(ip), port, text(&why[..len]));
        }
        end(i);
        if retry {
            schedule_retry(i);
        }
        answer(cont, false, &why[..len]);
        return None;
    };
    let policy = links().policy_for(&name);
    // A new inbound connection for a peer whose old link is gone takes
    // over its history: the session number continues rather than the old
    // lost row and the new one both staying in the table.
    let mut prior_session = 0u32;
    {
        let t = &mut links().table;
        for j in 0..MAX_LINKS {
            if j != i && matches!(t[j].state, State::Lost | State::Retrying) && t[j].name_len == n && &t[j].name[..n] == &name[..n] {
                prior_session = prior_session.max(t[j].session);
                t[j] = NO_LINK;
            }
        }
    }
    let ctl = links().table[i].ctl;
    let session;
    {
        let l = &mut links().table[i];
        l.name[..n].copy_from_slice(&name[..n]);
        l.name_len = n;
        l.session = (prior_session.max(l.session)) + 1;
        session = l.session;
        l.retries = 0;
        l.retry_at = 0;
        l.retry_gen = l.retry_gen.wrapping_add(1);
        l.state = State::Up;
        l.policy = policy;
        l.lost_badge = rt::send(ctl, rt::abi::REPLY_NEW, &Request::WaitLost.encode().message).unwrap_or(0);
    }
    let peer = &links().table[i].name[..n];
    if session > 1 {
        println!("link: reconnected to {} (session {})", text(peer), session);
    } else {
        println!("link: up with {}", text(peer));
    }
    offer_users(ctl, peer);
    let mut label = [0u8; 19];
    if share {
        match share_peer_fs(ctl, peer, &mut label).await {
            Ok(run) => {
                println!("link: {}'s file system is {} (try ls {}: in the shell)", text(peer), text(&label[..3 + n]), text(peer));
                if links().table[i].state == State::Up {
                    links().table[i].run = run;
                } else if run != NO_CAP {
                    let _ = rt::drop_cap(run);
                }
            }
            Err(what) => println!("link: no file system from {}: {}", text(peer), what),
        }
    }
    let _ = core::fmt::Write::write_fmt(&mut w, format_args!("up with {}: its files are {}:NAME", text(peer), text(peer)));
    let len = w.len;
    answer(cont, true, &why[..len]);
    Some(ctl)
}

/// Link `i` is lost (its bridge answered `WaitLost`): unregister its file
/// system, end the bridge's domain, and for an outbound link that had been
/// up, schedule a reconnect as a new session.
fn lost(i: usize, why: &[u8]) {
    let l = &mut links().table[i];
    l.lost_badge = 0;
    l.set_why(why);
    let retry = l.auto && !l.inbound;
    println!("link: lost {} ({})", l.name(), text(why));
    if let Some(names) = b().names() {
        let mut label = [0u8; 19];
        let _ = rt::nameserver::unregister(names.register, fs_label(&l.name[..l.name_len], &mut label));
        let mut ulabel = [0u8; 24];
        let _ = rt::nameserver::unregister(names.register, users_label(&l.name[..l.name_len], &mut ulabel));
    }
    end(i);
    if retry {
        schedule_retry(i);
    }
}

/// Backoff before the next reconnect attempt: 1, 2, 4, 8, 16, then 30 s.
fn retry_delay(retries: u32) -> u64 {
    match retries {
        0 => 1000,
        1 => 2000,
        2 => 4000,
        3 => 8000,
        4 => 16000,
        _ => 30000,
    }
}

/// Put link `i` in [`State::Retrying`] and ask the kernel timer for the
/// next attempt. `retry_gen` makes an old timer harmless if the link is
/// closed, replaced, or reconnected before it fires.
fn schedule_retry(i: usize) {
    let delay = retry_delay(links().table[i].retries);
    let gen = {
        let l = &mut links().table[i];
        l.retry_gen = l.retry_gen.wrapping_add(1);
        l.retry_at = ms() + delay;
        l.state = State::Retrying;
        l.retry_gen
    };
    let ticks = delay * b().timebase / 1000;
    let m = Message::with(tag!("after"), [ticks, tag!("linkretry"), i as u64, gen as u64]);
    if rt::send(TIMER, rt::abi::REPLY_NEW, &m).is_err() {
        let l = &mut links().table[i];
        l.auto = false;
        l.retry_at = 0;
        l.state = State::Lost;
        println!("link: no timer to reconnect to {}", l.name());
    } else {
        let l = links().table[i];
        if l.name_len > 0 {
            println!("link: retrying {} in {} s", l.name(), delay / 1000);
        } else {
            println!("link: retrying {}:{} in {} s", Ip(l.ip), l.port, delay / 1000);
        }
    }
}

fn retry_link_timer(d: &Delivery) {
    let i = d.data[0] as usize;
    let gen = d.data[1] as u32;
    if i >= MAX_LINKS {
        return;
    }
    let (ip, port) = {
        let l = &mut links().table[i];
        if l.state != State::Retrying || l.retry_gen != gen || !l.auto || l.inbound {
            return;
        }
        l.retry_at = 0;
        l.retries = l.retries.saturating_add(1);
        l.state = State::Connecting;
        (l.ip, l.port)
    };
    println!("link: reconnecting to {}:{}", Ip(ip), port);
    if cx().spawn(retry_link(i, ip, port)).is_err() {
        println!("link: busy, will retry {}:{} later", Ip(ip), port);
        schedule_retry(i);
    }
}

async fn retry_link(i: usize, ip: u32, port: u16) {
    let _ = establish(i, CONNECT, addr(ip, port), NO_CAP, NO_CAP, true).await;
}

fn end(i: usize) {
    let l = &mut links().table[i];
    l.state = State::Lost;
    if l.dom != NO_CAP {
        let _ = rt::send(SPAWN, NO_CAP, &SpawnRequest::Kill { domain: l.dom }.encode().message);
        let _ = rt::drop_cap(core::mem::replace(&mut l.dom, NO_CAP));
    }
    if l.ctl != NO_CAP {
        let _ = rt::drop_cap(core::mem::replace(&mut l.ctl, NO_CAP));
    }
    // The peer's programs end with the link (decision 4 of the design).
    if l.guest != NO_CAP {
        if crate::relay::busy(i) {
            println!("link: ending {}'s program here: the link is gone", l.name());
        }
        crate::relay::link_lost(i);
        let _ = rt::send(SPAWN, NO_CAP, &SpawnRequest::Kill { domain: l.guest }.encode().message);
    }
    for c in [&mut l.run, &mut l.guest] {
        if *c != NO_CAP {
            let _ = rt::drop_cap(core::mem::replace(c, NO_CAP));
        }
    }
}

/// A request through the runner capability offered to link `i`'s peer:
/// `#run` with a command line, the program loaded and started here
/// (`run.rs`). Anything else, or a request for a link that is gone, is
/// refused.
fn runner(d: &Delivery) {
    let i = (d.badge & 0xff) as usize;
    let current = i < MAX_LINKS && d.badge == runner_badge(i) && links().table[i].state == State::Up;
    if !current {
        let _ = rt::send_buf(d.reply, NO_CAP, &Message::new(tag!("failed")), b"the link is gone");
    } else if d.tag != tag!("run") {
        let _ = rt::send(d.reply, NO_CAP, &Message::with(tag!("error"), [Error::BadCap.code() as u64]));
    } else if !links().table[i].policy.run {
        let _ = rt::send_buf(d.reply, NO_CAP, &Message::new(tag!("failed")), b"the peer may not run programs here");
    } else {
        crate::run::start(d, Some(i));
    }
}

/// A desktop shell's `#runon` waiting for its display (remote windows):
/// the link, the command, the console and the continuation.
struct RunOn {
    busy: bool,
    link: usize,
    line: [u8; 128],
    len: usize,
    console: CapSlot,
    cont: CapSlot,
}

static mut RUN_ON: RunOn = RunOn { busy: false, link: 0, line: [0; 128], len: 0, console: NO_CAP, cont: NO_CAP };

/// `#runon` from a shell: payload `HOST COMMAND`, caps[0] the console to
/// give the program (a session's `tty`), or none for ours. The command
/// goes to `HOST`'s runner as `#run`, with the shell's continuation, so
/// the program's answer reaches the shell from there. Any client that
/// may `#run` may run on a linked instance.
///
/// Remote windows: from a desktop shell (the terminal window, badge
/// `ROOT_DESKTOP`) the `#run` also carries, in caps[1], a display
/// labelled `HOST:PROGRAM` (`gui::display_for_peer`), so a graphical
/// program there opens its window here, through the bridge.
fn run_on(d: &Delivery) {
    // SAFETY: the payload belongs to this delivery.
    let line = unsafe { d.payload() };
    let (host, cmd) = match line.iter().position(|&c| c == b' ') {
        Some(k) => (&line[..k], line[k + 1..].trim_ascii()),
        None => (line, &[][..]),
    };
    let refuse = |why: &[u8]| {
        let _ = rt::send_buf(d.reply, NO_CAP, &Message::new(tag!("failed")), why);
    };
    if cmd.is_empty() {
        return refuse(b"usage: HOST:run PROGRAM [ARGS]");
    }
    let Some(l) = links().table.iter().find(|l| l.state == State::Up && &l.name[..l.name_len] == host) else {
        return refuse(b"no link to that instance (see links)");
    };
    if l.run == NO_CAP {
        return refuse(b"that instance runs no programs for us");
    }
    // A copy of the console with GRANT, so the bridge can export it.
    let console = if d.caps[0] != NO_CAP { rt::keep(d.caps[0]).ok() } else { crate::boot::console_grant().ok() };
    let Some(console) = console else { return refuse(b"no console to give it") };
    let Ok(cont) = rt::keep(d.reply) else {
        let _ = rt::drop_cap(console);
        return;
    };
    let ro = unsafe { &mut *core::ptr::addr_of_mut!(RUN_ON) };
    if d.badge == crate::boot::ROOT_DESKTOP && crate::gui::has_display() && !ro.busy {
        let link = links().table.iter().position(|x| core::ptr::eq(x, l)).unwrap_or(0);
        let n = line.len().min(ro.line.len());
        ro.line[..n].copy_from_slice(&line[..n]);
        (ro.busy, ro.link, ro.len, ro.console, ro.cont) = (true, link, n, console, cont);
        if crate::boot::exec().spawn(run_on_desktop()).is_ok() {
            return;
        }
        ro.busy = false;
    }
    send_run(l.run, cont, console, NO_CAP, cmd);
}

/// Send `#run` with `cmd` to a peer's runner; the capabilities have
/// GRANT, so they are copied: ours go.
fn send_run(run: CapSlot, cont: CapSlot, console: CapSlot, display: CapSlot, cmd: &[u8]) {
    let mut m = Message::new(tag!("run"));
    m.caps = [console, display];
    if rt::send_buf(run, cont, &m, cmd).is_err() {
        let _ = rt::send_buf(cont, NO_CAP, &Message::new(tag!("failed")), b"the link is busy or gone");
    }
    for c in [console, display] {
        if c != NO_CAP {
            let _ = rt::drop_cap(c);
        }
    }
}

/// The desktop shell's `#runon` in `RUN_ON`: a display labelled
/// `HOST:PROGRAM` for it, then the `#run`.
async fn run_on_desktop() {
    let (link, host_len) = {
        let ro = unsafe { &*core::ptr::addr_of!(RUN_ON) };
        (ro.link, ro.line[..ro.len].iter().position(|&c| c == b' ').unwrap_or(ro.len))
    };
    let display = {
        let ro = unsafe { &*core::ptr::addr_of!(RUN_ON) };
        let mut label = [0u8; 24];
        let cmd = ro.line[..ro.len].get(host_len + 1..).unwrap_or(&[]).trim_ascii();
        let prog = cmd.split(|&c| c == b' ').next().unwrap_or(&[]);
        let mut n = 0;
        for &c in ro.line[..host_len].iter().chain(b":").chain(prog) {
            if n < label.len() {
                label[n] = c;
                n += 1;
            }
        }
        let label = core::str::from_utf8(&label[..n]).unwrap_or("remote");
        crate::gui::display_for_peer(label).await.unwrap_or(NO_CAP)
    };
    let ro = unsafe { &mut *core::ptr::addr_of_mut!(RUN_ON) };
    ro.busy = false;
    let l = &links().table[link];
    let cmd = ro.line[..ro.len].get(host_len + 1..).unwrap_or(&[]).trim_ascii();
    if l.state != State::Up || l.run == NO_CAP {
        let _ = rt::send_buf(ro.cont, NO_CAP, &Message::new(tag!("failed")), b"the link is gone");
        for c in [ro.console, display] {
            if c != NO_CAP {
                let _ = rt::drop_cap(c);
            }
        }
        return;
    }
    send_run(l.run, ro.cont, ro.console, display, cmd);
}

/// Link `i`'s peer's name, for messages.
pub fn peer_name(i: usize) -> &'static str {
    links().table[i].name()
}

/// The guest domain that link `i`'s peer's programs are created under,
/// made at the first `#run`; `None` if the link is gone.
pub async fn guest(i: usize) -> Option<CapSlot> {
    if links().table[i].guest != NO_CAP {
        return Some(links().table[i].guest);
    }
    let dom = rt::domain::Spawn(SPAWN).domain(rt::domain::DomainOpts::default()).await.ok()?;
    if links().table[i].state != State::Up {
        let _ = rt::send(SPAWN, NO_CAP, &SpawnRequest::Kill { domain: dom }.encode().message);
        let _ = rt::drop_cap(dom);
        return None;
    }
    links().table[i].guest = dom;
    Some(dom)
}

/// `#linkclose` with a name: close the link to that instance and stop
/// retrying it. An up link sends `Bye` and becomes lost ("closed by this
/// side"); a retrying or lost link is forgotten. A link still handshaking
/// is left alone.
fn close_link(name: &[u8], cont: CapSlot) {
    let Some(i) = links().table.iter().position(|l| l.state != State::Free && l.name_len == name.len() && &l.name[..l.name_len] == name) else {
        return answer(cont, false, b"no link to that instance");
    };
    match links().table[i].state {
        State::Connecting => return answer(cont, false, b"still linking; try again"),
        State::Up => {
            links().table[i].auto = false;
            let ctl = links().table[i].ctl;
            if rt::send(ctl, NO_CAP, &Request::Close.encode().message).is_err() {
                end(i);
                links().table[i].set_why(b"closed by this side");
                return answer(cont, true, b"closed it");
            }
            answer(cont, true, b"closing it")
        }
        State::Retrying => {
            let l = &mut links().table[i];
            l.auto = false;
            l.retry_gen = l.retry_gen.wrapping_add(1);
            l.retry_at = 0;
            end(i);
            l.set_why(b"closed by this side");
            answer(cont, true, b"closed it")
        }
        _ => {
            let l = &mut links().table[i];
            l.auto = false;
            l.set_why(b"closed by this side");
            answer(cont, true, b"closed it")
        }
    }
}

/// `#linktamper` with a name (a test hook): the link to that instance
/// flips a bit of the next frame it seals, so the peer ends the link.
fn tamper(name: &[u8], cont: CapSlot) {
    let Some(l) = links().table.iter().find(|l| l.state == State::Up && &l.name[..l.name_len] == name) else {
        return answer(cont, false, b"no link to that instance");
    };
    let _ = rt::send(l.ctl, NO_CAP, &Request::Tamper.encode().message);
    answer(cont, true, b"the next frame to it is tampered with");
}

/// `#links`: the table, as text.
async fn list(cont: CapSlot) {
    static mut LIST: [u8; 1536] = [0; 1536];
    let out = unsafe { &mut *core::ptr::addr_of_mut!(LIST) };
    let mut w = Cursor { buf: out, len: 0 };
    let _ = core::fmt::Write::write_fmt(&mut w, format_args!("this instance is {}", text(&b().name[..b().name_len])));
    if links().listening {
        let _ = core::fmt::Write::write_fmt(&mut w, format_args!(", accepting links on tcp port {}", PORT));
    }
    let _ = core::fmt::Write::write_str(&mut w, "\n");
    let mut any = false;
    for i in 0..MAX_LINKS {
        let l = links().table[i];
        if l.state == State::Free {
            continue;
        }
        any = true;
        let dir = if l.inbound { "from" } else { "to" };
        let name = if l.name_len > 0 { l.name() } else { "?" };
        let _ = match l.state {
            State::Up => match Bridge::stats(l.ctl).await {
                Ok(s) => core::fmt::Write::write_fmt(&mut w, format_args!("  {:<16} up      {} {}:{}, {} frames in, {} out, {} import(s), {} export(s), session {}\n", name, dir, Ip(l.ip), l.port, s.frames_in, s.frames_out, s.imports, s.exports, l.session)),
                Err(_) => core::fmt::Write::write_fmt(&mut w, format_args!("  {:<16} up      {} {}:{}, session {}\n", name, dir, Ip(l.ip), l.port, l.session)),
            },
            State::Connecting => core::fmt::Write::write_fmt(&mut w, format_args!("  {:<16} linking {} {}:{}\n", name, dir, Ip(l.ip), l.port)),
            State::Retrying => {
                let left = (l.retry_at.saturating_sub(ms()) + 999) / 1000;
                core::fmt::Write::write_fmt(&mut w, format_args!("  {:<16} retrying {} {}:{} in {} s: {}\n", name, dir, Ip(l.ip), l.port, left, text(&l.why[..l.why_len])))
            }
            _ => core::fmt::Write::write_fmt(&mut w, format_args!("  {:<16} lost    {} {}:{}: {}\n", name, dir, Ip(l.ip), l.port, text(&l.why[..l.why_len]))),
        };
    }
    if !any {
        let _ = core::fmt::Write::write_str(&mut w, "  no links (link connect [IP:]PORT)\n");
    }
    let len = w.len;
    answer(cont, true, &out[..len]);
}

struct Ip(u32);
impl core::fmt::Display for Ip {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        let x = self.0.to_be_bytes();
        write!(f, "{}.{}.{}.{}", x[0], x[1], x[2], x[3])
    }
}

/// `demo=link`: connect, then check the link.
async fn checks(port: u16) {
    let Some(i) = slot() else { return };
    (links().table[i].ip, links().table[i].port) = (HOST, port);
    // Without sharing the peer's file system: the checks count the
    // peer's exports.
    let Some(ctl) = establish(i, CONNECT, addr(HOST, port), NO_CAP, NO_CAP, false).await else { return };
    if let Err(what) = test(ctl, links().lecho).await {
        println!("link: check failed: {}", what);
    }
}

/// `fs@NAME` into `out`: the name server's name for the file system of
/// the linked instance `NAME`, which the shell's `NAME:` names use.
pub fn fs_label<'a>(name: &[u8], out: &'a mut [u8; 19]) -> &'a str {
    out[..3].copy_from_slice(b"fs@");
    let n = name.len().min(16);
    out[3..3 + n].copy_from_slice(&name[..n]);
    core::str::from_utf8(&out[..3 + n]).unwrap_or("fs@")
}

/// The name server label for a linked instance's users service: `users@NAME`.
fn users_label<'a>(name: &[u8], out: &'a mut [u8; 24]) -> &'a str {
    out[..6].copy_from_slice(b"users@");
    let n = name.len().min(16);
    out[6..6 + n].copy_from_slice(&name[..n]);
    core::str::from_utf8(&out[..6 + n]).unwrap_or("users@")
}

/// Offer our users service to the peer through this link, badged with the
/// peer's instance tag so delegation checks bind to the real peer.
fn offer_users(ctl: CapSlot, peer: &[u8]) {
    let u = b().users;
    if u == NO_CAP {
        return;
    }
    let name = core::str::from_utf8(peer).unwrap_or("");
    let badge = rt::protocols::users::peer_badge(name);
    let Ok(cap) = rt::mint(u, badge, rights::SEND | rights::GRANT) else { return };
    let m = Request::Offer { name: tag!("users"), actor: cap }.encode().message;
    let _ = rt::send(ctl, NO_CAP, &m);
    let _ = rt::drop_cap(cap);
}

/// The peer's `fs`, found through its registry, registered with our name
/// server as `fs@NAME`. The name server keeps a copy; the registry proxy
/// stays with us for the link's life. Also the peer's runner (`run`),
/// which root keeps for `#runon`, or `NO_CAP` if it offers none; and its
/// users service as `users@NAME` for remote logins and delegated homes.
async fn share_peer_fs(ctl: CapSlot, peer: &[u8], label: &mut [u8; 19]) -> Result<CapSlot, &'static str> {
    let registry = Bridge(ctl).peer().await.map_err(|_| "no registry proxy")?;
    let fs = rt::nameserver::lookup(registry, tag!("fs"), false).await.map_err(|_| "the peer publishes no fs")?;
    let names = b().names().ok_or("no name server")?;
    let r = rt::nameserver::register(names.register, fs_label(peer, label), fs, NO_CAP).map_err(|_| "could not register it");
    // With GRANT, so copied: ours goes.
    let _ = rt::drop_cap(fs);
    r?;
    let mut ulabel = [0u8; 24];
    let ulabel = users_label(peer, &mut ulabel);
    let mut peer_users = NO_CAP;
    for _ in 0..100 {
        if let Ok(u) = rt::nameserver::lookup(registry, tag!("users"), false).await {
            peer_users = u;
            break;
        }
        crate::sessions::sleep_ms(20).await;
    }
    if peer_users != NO_CAP {
        let r = rt::nameserver::register(names.register, ulabel, peer_users, NO_CAP);
        let _ = rt::drop_cap(peer_users);
        if r.is_ok() {
            println!("link: {}'s users service is users@{}", text(peer), text(peer));
        }
    }
    Ok(rt::nameserver::lookup(registry, tag!("run"), false).await.unwrap_or(NO_CAP))
}

/// Link `i`'s bridge in a domain of its own, set up: its control
/// capability (also in the table). `conn` is the accepted connection for
/// `ACCEPT`. Returns once the bridge has taken everything (and, for
/// `ACCEPT`, routed the connection's events to itself).
async fn start_bridge(i: usize, mode: u64, a: u64, conn: CapSlot) -> Result<CapSlot, Error> {
    let (dom, br) = match load_program_with("bridge", NET_KMEM, 0).await {
        Ok(x) => x,
        Err(e) => {
            if conn != NO_CAP {
                let _ = rt::drop_cap(conn);
            }
            return Err(e);
        }
    };
    let ctl = rt::mint(br, CONTROL, rights::SEND)?;
    (links().table[i].ctl, links().table[i].dom) = (ctl, dom);
    let names = b().names().ok_or(Error::BadCap)?;
    let send = |m: Message| rt::send(ctl, NO_CAP, &m).map(|_| ());
    let [name0, name1] = pack_name(&b().name[..b().name_len]);
    let stack = if mode == ACCEPT { conn } else { net_client(0, 16) };
    send(Request::Start { timebase: b().timebase, mode, addr: a, name0, name1, stack, timer: only(TIMER, rights::SEND) }.encode().message)?;
    // With GRANT, so copied: ours go after.
    let (spawn, own) = (only(SPAWN, rights::SEND), only(dom, rights::SPAWN | rights::GRANT));
    send(Request::Grant { spawn, domain: own }.encode().message)?;
    // The link key and whom to trust, before `Names` starts the link.
    let keys = rt::mint(b().sshkeys, crate::boot::CLIENT | LINK_ONLY | 21, rights::SEND)?;
    let entropy = if b().entropy != NO_CAP { client(b().entropy, 21) } else { NO_CAP };
    send(Request::Keys { keys, entropy }.encode().message)?;
    send_trust(ctl)?;
    let me = only(br, rights::SEND | rights::GRANT);
    send(Request::Names { names: names.client()?, me }.encode().message)?;
    let _ = rt::drop_cap(own);
    let _ = rt::drop_cap(me);
    let _ = rt::drop_cap(br);
    for name in [tag!("lecho"), tag!("fs")] {
        send(Request::Publish { name }.encode().message)?;
    }
    // The runner, for this link alone. With GRANT, so the bridge can mint
    // SEND-only copies for the peer; the send copies it, so ours goes.
    let runner = rt::mint(crate::boot::SELF, runner_badge(i), rights::SEND | rights::GRANT)?;
    let offered = send(Request::Offer { name: tag!("run"), actor: runner }.encode().message);
    let _ = rt::drop_cap(runner);
    offered?;
    // Answered once the bridge has handled all of the above.
    Bridge::stats(ctl).await?;
    Ok(ctl)
}

// ---- lecho --------------------------------------------------------------

/// `lecho`: `#echo(x)` answers `#echo(x)` with the same payload;
/// `#call_back(x)` with caps [cb] asks `cb` `#echo(x + 1)` and answers
/// with what came back.
struct Lecho {
    /// (reply badge of our ask, the caller's continuation, cb).
    waiting: [(u64, CapSlot, CapSlot); 4],
    /// `#tally` messages seen (one-way); `#count` answers with it.
    tally: u64,
}

static mut LECHO: Lecho = Lecho { waiting: [(0, NO_CAP, NO_CAP); 4], tally: 0 };
rt::entry!(lecho_main, lecho);

fn lecho(_state: usize, d: &Delivery) {
    let l = unsafe { &mut *core::ptr::addr_of_mut!(LECHO) };
    if d.kind == kind::REPLY || d.kind == kind::BROKEN {
        let Some(w) = l.waiting.iter_mut().find(|w| w.0 == d.badge && w.0 != 0) else { return };
        let (_, k, cb) = core::mem::replace(w, (0, NO_CAP, NO_CAP));
        let m = if d.kind == kind::REPLY && d.tag == tag!("echo") { Message::with(tag!("echo"), [d.data[0]]) } else { Message::with(tag!("error"), [Error::Dead.code() as u64]) };
        let _ = rt::send(k, NO_CAP, &m);
        let _ = rt::drop_cap(cb);
        return;
    }
    if !d.is_request() {
        return;
    }
    match d.tag {
        t if t == tag!("echo") => {
            // SAFETY: the payload belongs to this delivery.
            let _ = rt::send_buf(d.reply, NO_CAP, &Message { tag: tag!("echo"), data: d.data, caps: [NO_CAP; 2] }, unsafe { d.payload() });
        }
        t if t == tag!("tally") => l.tally += 1,
        t if t == tag!("count") => {
            let _ = rt::send(d.reply, NO_CAP, &Message::with(tag!("count"), [l.tally]));
        }
        t if t == tag!("call_back") => {
            let (Ok(cb), Some(slot)) = (rt::keep(d.caps[0]), l.waiting.iter().position(|w| w.0 == 0)) else {
                let _ = rt::send(d.reply, NO_CAP, &Message::with(tag!("error"), [Error::Full.code() as u64]));
                return;
            };
            let Ok(k) = rt::keep(d.reply) else { return };
            match rt::send(cb, rt::abi::REPLY_NEW, &Message::with(tag!("echo"), [d.data[0] + 1])) {
                Ok(badge) => l.waiting[slot] = (badge, k, cb),
                Err(e) => {
                    let _ = rt::send(k, NO_CAP, &Message::with(tag!("error"), [e.code() as u64]));
                    let _ = rt::drop_cap(cb);
                }
            }
        }
        _ => {}
    }
}

/// Start `lecho` in root's domain and register it: our own capability to
/// it (SEND and GRANT).
async fn start_lecho() -> Result<CapSlot, Error> {
    let actor = rt::domain::Spawn(SPAWN).actor(ROOT_DOMAIN, lecho_main as *const () as u64, 0).await?;
    let names = b().names().ok_or(Error::BadCap)?;
    let c = rt::mint(actor, crate::boot::CLIENT | 17, rights::SEND | rights::GRANT)?;
    rt::nameserver::register(names.register, "lecho", c, NO_CAP)?;
    Ok(c)
}

// ---- The checks -------------------------------------------------------------

fn ms() -> u64 {
    rt::time() * 1000 / b().timebase.max(1)
}

async fn test(ctl: CapSlot, mine: CapSlot) -> Result<(), &'static str> {
    let mut peer_name = [0u8; 16];
    let mut peer_name_len = 0usize;
    if let Some(l) = links().table.iter().find(|l| l.ctl == ctl) {
        peer_name_len = l.name_len;
        peer_name[..peer_name_len].copy_from_slice(&l.name[..peer_name_len]);
    }
    // 1. The peer's registry, and what it publishes.
    let registry = Bridge(ctl).peer().await.map_err(|_| "no registry proxy")?;
    let lecho = rt::nameserver::lookup(registry, tag!("lecho"), false).await.map_err(|_| "lecho not found")?;
    let fs = rt::nameserver::lookup(registry, tag!("fs"), false).await.map_err(|_| "fs not found")?;
    println!("link: found the peer's lecho and fs through its registry");

    // 2. Asks in order, with payloads.
    let t0 = rt::time();
    let mut ok = 0;
    for i in 0..100u64 {
        let mut text = [0u8; 32];
        let n = fmt(&mut text, i);
        let d = call_buf(lecho, &Message::with(tag!("echo"), [i]), &text[..n]).await.map_err(|_| "an echo failed")?;
        let mut back = [0u8; 32];
        let m = d.copy_payload(&mut back);
        if d.tag == tag!("echo") && d.data[0] == i && back[..m] == text[..n] {
            ok += 1;
        }
    }
    let us = (rt::time() - t0) * 1_000_000 / b().timebase.max(1) / 100;
    println!("link: {} of 100 asks to the peer's lecho answered in order with their payloads, {} us per round trip", ok, us);

    // 2b. Rekey in band; the same link keeps working with new keys.
    let rekeyed = Bridge(ctl).rekey().await.is_ok();
    let echo_after_rekey = if rekeyed { call(lecho, &Message::with(tag!("echo"), [7])).await.is_ok() } else { false };
    println!("link: rekeyed the sealed link in band: {}, echo afterwards: {}", rekeyed, echo_after_rekey);

    // 3. The peer's disk, through the typed client, unchanged.
    let mut listing = [0u8; 1024];
    let l = Fs(fs).list(&mut listing).await.map_err(|_| "ls failed")?;
    let text = core::str::from_utf8(&listing[..l.len]).unwrap_or("");
    let hello = text.lines().any(|line| line.trim_start().starts_with("hello "));
    println!("link: ls on the peer's disk through rt::fs: {} file(s), hello among them: {}", l.count, hello);

    // 4. A capability of ours, used by the peer to ask us.
    let mut m = Message::with(tag!("call_back"), [41]);
    m.caps[0] = mine;
    let d = call(lecho, &m).await.map_err(|_| "call_back failed")?;
    println!("link: the peer asked our lecho through a capability we sent it, and answered {}", if d.tag == tag!("echo") { d.data[0] } else { 0 });

    // 4b. One-way messages, many times the link's credit, through the
    // credit-aware push helper: its barrier windows keep the data queue
    // from overflowing, so none is lost.
    let t0 = rt::time();
    let mut push = rt::bridge::Push::new(lecho);
    for i in 0..TALLY {
        push.send(&Message::with(tag!("tally"), [i]), &[0; 64]).await.map_err(|_| "a tally send failed")?;
    }
    push.flush().await.map_err(|_| "a tally barrier failed")?;
    let tallied = call(lecho, &Message::new(tag!("count"))).await.map_err(|_| "count failed")?.data[0];
    let ms_taken = (rt::time() - t0) * 1000 / b().timebase.max(1);
    println!("link: {} one-way messages through Push, the peer counted {} ({} ms)", TALLY, tallied, ms_taken);

    // 5. What the peer does not publish.
    let hidden = rt::nameserver::lookup(registry, tag!("blk"), false).await;
    println!("link: a name the peer does not publish is not found: {}", hidden.is_err());

    // 6. Our proxies go; so do the peer's exports.
    let _ = rt::drop_cap(lecho);
    let _ = rt::drop_cap(fs);
    let mut exports = u64::MAX;
    let mut checks = 0;
    while exports != 0 && checks < 50 {
        sleep_ms(100).await;
        checks += 1;
        exports = Bridge::stats(registry).await.map(|s| s.exports).unwrap_or(u64::MAX);
    }
    println!("link: after we dropped our proxies the peer holds {} export(s)", exports);
    // 6b. The peer's runner: a program it does not have is refused, and
    // `hello` runs there, writing to our console, and answers us.
    let run = rt::nameserver::lookup(registry, tag!("run"), false).await.map_err(|_| "run not found")?;
    let missing = call_buf(run, &Message::new(tag!("run")), b"nosuch").await.map_err(|_| "run nosuch failed")?;
    let refused = missing.tag == tag!("failed");
    let console = crate::boot::console_grant().map_err(|_| "no console to give")?;
    let mut m = Message::new(tag!("run"));
    m.caps[0] = console;
    let exited = |r: &Result<rt::exec::Reply, CallError>| matches!(r.as_ref().map(|d| rt::program::Response::decode(d, &[])), Ok(Ok(rt::program::Response::Exited { code: 0 })));
    let ran = exited(&call_buf(run, &m, b"hello").await);
    // Through the console relay (step 3): 2,000 primes, 200 lines, every
    // one of them shown here (xtask counts them).
    let ran_primes = exited(&call_buf(run, &m, b"primes 2000").await);
    let _ = rt::drop_cap(console);
    let _ = rt::drop_cap(run);
    println!("link: the peer's runner refused a program it does not have: {}; ran hello there for us: {}; ran primes 2000: {}", refused, ran, ran_primes);
    let st = Bridge::stats(ctl).await.map_err(|_| "no stats")?;
    println!("link: our bridge: {} import(s), {} question(s) waiting, {} frames in, {} out, {} refused", st.imports, st.asked, st.frames_in, st.frames_out, st.refused);

    // 7. The peer stops answering (xtask freezes its QEMU): the keepalive
    // notices, and the ask in flight breaks.
    let lecho = rt::nameserver::lookup(registry, tag!("lecho"), false).await.map_err(|_| "lecho not found again")?;
    println!("link: freeze the peer now");
    let t0 = ms();
    let mut broke = None;
    while ms() - t0 < 60_000 {
        let r = call(lecho, &Message::with(tag!("echo"), [0])).await;
        if let Err(e) = r {
            broke = Some((ms() - t0, matches!(e, CallError::Broken(_))));
            break;
        }
        sleep_ms(100).await;
    }
    let Some((after, broken)) = broke else { return Err("asks still answered 60 s after the freeze") };
    println!("link: after the freeze an ask in flight ended {} after {} ms", if broken { "with #broken" } else { "without an answer" }, after);
    let mut dead = false;
    for _ in 0..20 {
        if let Err(Error::Dead) = rt::send(lecho, NO_CAP, &Message::with(tag!("echo"), [0])) {
            dead = true;
            break;
        }
        sleep_ms(50).await;
    }
    println!("link: sends to the dead link's proxies fail with Dead: {}", dead);
    // 8. Runtime revocation removes the peer from this instance's trust table.
    let before = links().n_trust;
    let revoked = peer_name_len > 0 && remove_trust(&peer_name[..peer_name_len]) && links().n_trust + 1 == before;
    println!("link: runtime revocation removed the peer from peers: {}", revoked);
    if ok == 100 && hello && exports == 0 && refused && ran && ran_primes && broken && dead && rekeyed && echo_after_rekey && revoked && d.tag == tag!("echo") && d.data[0] == 42 && hidden.is_err() && tallied == TALLY {
        println!("link: all checks passed");
    }
    Ok(())
}

/// "ping N" into `out`; its length.
fn fmt(out: &mut [u8], i: u64) -> usize {
    let mut w = Cursor { buf: out, len: 0 };
    let _ = core::fmt::Write::write_fmt(&mut w, format_args!("ping {}", i));
    w.len
}

struct Cursor<'a> {
    buf: &'a mut [u8],
    len: usize,
}

impl core::fmt::Write for Cursor<'_> {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let n = s.len().min(self.buf.len() - self.len);
        self.buf[self.len..self.len + n].copy_from_slice(&s.as_bytes()[..n]);
        self.len += n;
        Ok(())
    }
}
