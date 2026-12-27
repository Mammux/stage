//! The telnet server (SSH design, step 3): remote shells without
//! cryptography, with the guest profile.
//!
//! One program in two roles, each in a domain of its own:
//!
//! - **The server** (`#start(timebase, devices)` from root, which
//!   supervises it). It listens on TCP port 23 of stack shard 0. For each
//!   connection it asks root to load two programs under its own domain
//!   (`#load`, root's server badge): this program again, as the
//!   connection actor, and the shell, as the session shell. It puts a
//!   caretaker in front of every capability of the guest profile (timer,
//!   spawn, memory, file system, root's user badge, the stack's
//!   statistics-only badge), wires the shell with them, and monitors both
//!   actors. At most `MAX_SESSIONS` at once; more are told so and closed.
//! - **The connection actor** (`#conn`). The server routes the connection
//!   to it (`#route`), so the server never sees session bytes; it is the
//!   shell's terminal (`console`, `tty`) and `report`. Input: telnet
//!   commands (IAC sequences) are dropped, CR LF and CR NUL become CR, and
//!   the rest goes to the shell as `#bytes`. Output: 0xFF is doubled, and
//!   at most 16 KiB is unacknowledged at the stack; the rest waits for
//!   `#sent`. It tells the server `#ended` when the peer closes or the
//!   shell exits.
//!
//! Teardown, whatever ended the session (exit, the peer, a fault in either
//! domain): revoke every caretaker of the session, kill both domains, and
//! close the connection. If the server itself dies, the kernel destroys
//! the session domains with its own, and root restarts it.
#![no_std]
#![no_main]

use core::mem::MaybeUninit;

use rt::abi::{kind, rights, tag, CapSlot, Delivery, Error, Message, NO_CAP, PAYLOAD_MAX, REPLY_NEW};
use rt::caretaker::{Caretaker, Revocable};
use rt::console;
use rt::exec::{ask, ask_buf, Executor};
use rt::names::Names;
use rt::println;

const PORT: u64 = 23;
const MAX_SESSIONS: usize = 4;
/// Messages the stack may send the server before it gives credit back.
const LISTEN_CREDIT: u64 = 32;

/// The guest profile: the shell's name for each capability, and the name
/// of the server's source capability (with GRANT) it is made from.
const PROFILE: [(u64, u64); 6] = [
    (tag!("timer"), tag!("timer")),
    (tag!("spawn"), tag!("spawn")),
    (tag!("memory"), tag!("memory")),
    (tag!("fs"), tag!("fs")),
    (tag!("root"), tag!("user")),
    (tag!("net"), tag!("stats")),
];

/// Badges of the capabilities to a connection actor (0: its server).
const TTY: u64 = 1 << 63 | 1;
const BYE: u64 = 1 << 63 | 2;
const ROUTE: u64 = 1 << 63 | 3;
/// Badge of a connection actor's capability to its server: `SESS | i`.
const SESS: u64 = 1 << 63 | 1 << 40;

static mut NAMES: Names<14> = Names::new();

fn names() -> &'static mut Names<14> {
    unsafe { &mut *core::ptr::addr_of_mut!(NAMES) }
}

fn cap(name: u64) -> CapSlot {
    names().get(name)
}

#[derive(Clone, Copy, PartialEq)]
enum Role {
    Unset,
    Server,
    Conn,
}

static mut ROLE: Role = Role::Unset;

fn telnetd(state: usize, d: &'static Delivery) {
    match unsafe { ROLE } {
        Role::Conn => conn(state, d),
        _ => server(state, d),
    }
}

rt::entry!(_start, telnetd);

// ---- The server ---------------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
enum St {
    Free,
    Starting,
    Live,
    Ending,
}

#[derive(Clone, Copy)]
struct Session {
    st: St,
    /// The stack's connection number and badge, and our capability to it.
    conn_no: u64,
    conn_badge: u64,
    conn: CapSlot,
    /// The connection actor's and the shell's domains and actors.
    cdom: CapSlot,
    cact: CapSlot,
    sdom: CapSlot,
    shell: CapSlot,
    cares: [Option<Revocable>; 6],
    /// Badges of the `#down` monitors of the two actors.
    down_c: u64,
    down_s: u64,
    /// Bytes the listener got before the connection actor existed.
    early: [u8; 512],
    early_len: usize,
    closed_early: bool,
}

const NO_SESSION: Session = Session {
    st: St::Free,
    conn_no: 0,
    conn_badge: 0,
    conn: NO_CAP,
    cdom: NO_CAP,
    cact: NO_CAP,
    sdom: NO_CAP,
    shell: NO_CAP,
    cares: [None; 6],
    down_c: 0,
    down_s: 0,
    early: [0; 512],
    early_len: 0,
    closed_early: false,
};

struct Server {
    exec: Executor<6, 256>,
    timebase: u64,
    devices: u64,
    owed: u64,
    served: u64,
    sessions: [Session; MAX_SESSIONS],
}

static mut S: Server = Server { exec: Executor::new(), timebase: 0, devices: 0, owed: 0, served: 0, sessions: [NO_SESSION; MAX_SESSIONS] };
static mut CARE: [[MaybeUninit<Caretaker>; 6]; MAX_SESSIONS] = [const { [const { MaybeUninit::uninit() }; 6] }; MAX_SESSIONS];
rt::caretaker_entry!(care_main);

fn srv() -> &'static mut Server {
    unsafe { &mut *core::ptr::addr_of_mut!(S) }
}

fn sess(i: usize) -> &'static mut Session {
    &mut srv().sessions[i]
}

fn server(_state: usize, d: &'static Delivery) {
    if d.badge == 0 && d.is_request() && d.tag == tag!("crash") {
        println!("telnetd: crashing on request");
        rt::crash();
    }
    let s = srv();
    if s.exec.deliver(d) {
        return;
    }
    if names().grant(d) {
        return;
    }
    if d.kind == kind::REPLY && d.tag == tag!("down") {
        // One of a session's actors went down.
        if let Some(i) = (0..MAX_SESSIONS).find(|&i| sess(i).st == St::Live && (sess(i).down_c == d.badge || sess(i).down_s == d.badge)) {
            let which = if sess(i).down_c == d.badge { "its connection actor went down" } else { "its shell went down" };
            end(i, which);
        }
        return;
    }
    match d.tag {
        t if t == tag!("start") && d.badge == 0 && unsafe { ROLE } == Role::Unset => {
            unsafe { ROLE = Role::Server };
            s.timebase = d.data[0];
            s.devices = d.data[1];
            let k = rt::keep(d.reply).unwrap_or(NO_CAP);
            if s.exec.spawn(listen(k)).is_err() {
                println!("telnetd: no room to start");
            }
        }
        t if t == tag!("conn") && d.badge == 0 && unsafe { ROLE } == Role::Unset => {
            unsafe { ROLE = Role::Conn };
            conn(0, d);
        }
        t if t == tag!("accepted") && d.badge == 0 => {
            listener_message();
            accept(d);
        }
        t if (t == tag!("data") || t == tag!("sent") || t == tag!("closed")) && d.badge == 0 => {
            listener_message();
            // Events for a connection not routed yet: keep them for its
            // connection actor.
            let Some(i) = (0..MAX_SESSIONS).find(|&i| sess(i).st != St::Free && sess(i).conn_no == d.data[0] && sess(i).conn_badge == d.data[2]) else {
                return;
            };
            let x = sess(i);
            if t == tag!("closed") {
                if x.st == St::Live {
                    let _ = rt::send(x.cact, NO_CAP, &Message::new(tag!("closed")));
                } else {
                    x.closed_early = true;
                }
            } else if t == tag!("data") {
                // SAFETY: the payload belongs to this delivery.
                let p = unsafe { d.payload() };
                if x.st == St::Live {
                    let _ = rt::send_buf(x.cact, NO_CAP, &Message::new(tag!("data")), p);
                } else {
                    let n = p.len().min(x.early.len() - x.early_len);
                    x.early[x.early_len..x.early_len + n].copy_from_slice(&p[..n]);
                    x.early_len += n;
                    // What does not fit is dropped, but its credit still
                    // goes back, or the window would stay shut.
                    let _ = rt::send(x.conn, NO_CAP, &Message::with(tag!("read"), [(p.len() - n) as u64]));
                }
            }
        }
        t if t == tag!("ended") && d.badge & !0xff == SESS => {
            let i = (d.badge & 0xff) as usize;
            if i < MAX_SESSIONS && sess(i).st == St::Live {
                end(i, if d.data[0] == 1 { "the shell exited" } else { "the peer closed" });
            }
        }
        _ => {}
    }
}

/// Give the listener's credit back in batches.
fn listener_message() {
    let s = srv();
    s.owed += 1;
    if s.owed >= 8 {
        let _ = rt::send(cap(tag!("stack")), NO_CAP, &Message::with(tag!("credit"), [PORT, s.owed]));
        s.owed = 0;
    }
}

async fn listen(k: CapSlot) {
    let mut m = Message::with(tag!("listen"), [PORT, LISTEN_CREDIT]);
    m.caps[0] = cap(tag!("self"));
    let ok = match ask(cap(tag!("stack")), &m) {
        Ok(a) => a.await.tag == tag!("ok"),
        Err(_) => false,
    };
    if ok {
        println!("telnetd: listening on port {} (guest profile, at most {} sessions)", PORT, MAX_SESSIONS);
    }
    let _ = rt::send(k, NO_CAP, &Message::new(if ok { tag!("ok") } else { tag!("error") }));
}

fn accept(d: &Delivery) {
    let Ok(c) = rt::keep(d.caps[0]) else { return };
    let free = (0..MAX_SESSIONS).find(|&i| sess(i).st == St::Free);
    let started = free.is_some_and(|i| {
        *sess(i) = Session { st: St::Starting, conn_no: d.data[0], conn_badge: d.data[3], conn: c, ..NO_SESSION };
        srv().exec.spawn(setup(i)).is_ok()
    });
    if !started {
        if let Some(i) = free {
            sess(i).st = St::Free;
        }
        let _ = rt::send_buf(c, NO_CAP, &Message::new(tag!("write")), b"telnetd: too many sessions, try again later\r\n");
        let _ = rt::send(c, NO_CAP, &Message::new(tag!("close")));
        let _ = rt::drop_cap(c);
        println!("telnetd: a connection refused: too many sessions");
    }
}

/// Ask root to load `name` into a new domain under ours.
async fn load(name: &str) -> Result<(CapSlot, CapSlot), Error> {
    let mut m = Message::new(tag!("load"));
    m.caps[0] = cap(tag!("domain"));
    let d = ask_buf(cap(tag!("root")), &m, name.as_bytes())?.await;
    if d.kind != kind::REPLY || d.tag != tag!("loaded") {
        return Err(Error::Dead);
    }
    Ok((rt::keep(d.caps[0])?, rt::keep(d.caps[1])?))
}

fn named(to: CapSlot, caps: [(u64, CapSlot); 2]) -> Result<(), Error> {
    rt::names::grant(to, caps).map(|_| ())
}

async fn setup(i: usize) {
    if let Err(e) = wire(i).await {
        println!("telnetd: session {} could not start: {:?}", i, e);
        end(i, "it could not start");
    }
}

async fn wire(i: usize) -> Result<(), Error> {
    let (cdom, cact) = load("telnetd").await?;
    sess(i).cdom = cdom;
    sess(i).cact = cact;
    let (sdom, shell) = load("shell").await?;
    sess(i).sdom = sdom;
    sess(i).shell = shell;
    // The guest profile, every capability behind a caretaker of its own.
    for (k, &(_, source)) in PROFILE.iter().enumerate() {
        let src = cap(source);
        if src == NO_CAP {
            continue;
        }
        let target = rt::mint(src, 0, rights::SEND)?;
        let state = unsafe { (*core::ptr::addr_of_mut!(CARE))[i][k].as_mut_ptr() };
        let r = rt::caretaker::caretaker(cap(tag!("spawn")), cap(tag!("domain")), care_main as *const () as u64, state, target).await?;
        sess(i).cares[k] = Some(r);
    }
    // The shell: the connection actor is its terminal and its report.
    let x = sess(i);
    rt::send(shell, NO_CAP, &Message::with(tag!("start"), [srv().timebase]))?;
    // Capabilities with GRANT are copied when sent: drop ours afterwards.
    let tty = rt::mint(cact, TTY, rights::SEND | rights::GRANT)?;
    let own = rt::mint(sdom, 0, rights::SPAWN | rights::GRANT)?;
    let wired = (|| {
        named(shell, [(tag!("console"), rt::mint(cact, TTY, rights::SEND)?), (tag!("tty"), tty)])?;
        named(shell, [(tag!("report"), rt::mint(cact, BYE, rights::SEND)?), (tag!("domain"), own)])?;
        for (k, &(name, _)) in PROFILE.iter().enumerate() {
            if let Some(r) = x.cares[k] {
                named(shell, [(name, r.forward), (0, NO_CAP)])?;
            }
        }
        // The connection actor: the connection, the shell, and us.
        named(cact, [(tag!("conn"), x.conn), (tag!("shell"), rt::mint(shell, 0, rights::SEND)?)])?;
        named(cact, [(tag!("server"), rt::mint(cap(tag!("self")), SESS | i as u64, rights::SEND)?), (0, NO_CAP)])?;
        rt::send(cact, NO_CAP, &Message::with(tag!("conn"), [i as u64]))
    })();
    let _ = rt::drop_cap(tty);
    let _ = rt::drop_cap(own);
    wired?;
    // Route the connection to its actor. The stack answers after every
    // event it sent us before, so once the answer is here nothing more
    // comes this way: hand over what came, then `#routed`. The actor holds
    // routed events until then, so the bytes stay in order.
    let mut m = Message::new(tag!("route"));
    m.caps[0] = rt::mint(cact, ROUTE, rights::SEND)?;
    if ask(x.conn, &m)?.await.tag != tag!("ok") {
        return Err(Error::Dead);
    }
    let x = sess(i);
    if x.early_len > 0 {
        rt::send_buf(cact, NO_CAP, &Message::new(tag!("data")), &x.early[..x.early_len])?;
        x.early_len = 0;
    }
    if x.closed_early {
        rt::send(cact, NO_CAP, &Message::new(tag!("closed")))?;
    }
    rt::send(cact, NO_CAP, &Message::new(tag!("routed")))?;
    let watch = |a: CapSlot| {
        let mut m = Message::new(tag!("monitor"));
        m.caps[0] = a;
        rt::send(cap(tag!("spawn")), REPLY_NEW, &m)
    };
    x.down_c = watch(cact)?;
    x.down_s = watch(shell)?;
    x.st = St::Live;
    srv().served += 1;
    println!("telnetd: session {} started (connection {}, {} so far)", i, x.conn_no, srv().served);
    rt::send(shell, NO_CAP, &Message::with(tag!("ready"), [srv().devices & 1, srv().devices >> 1 & 1]))?;
    Ok(())
}

/// End session `i` (once): see the module comment.
fn end(i: usize, why: &'static str) {
    let x = sess(i);
    if x.st == St::Free || x.st == St::Ending {
        return;
    }
    x.st = St::Ending;
    x.down_c = 0;
    x.down_s = 0;
    if srv().exec.spawn(teardown(i, why)).is_err() {
        // No room for the task: do what needs no waiting.
        println!("telnetd: no room to tear session {} down", i);
    }
}

async fn teardown(i: usize, why: &'static str) {
    let x = sess(i);
    let mut revoked = 0;
    for k in 0..x.cares.len() {
        if let Some(r) = x.cares[k].take() {
            if let Ok(a) = ask(r.revoke, &Message::new(tag!("revoke"))) {
                if a.await.tag == tag!("ok") {
                    revoked += 1;
                }
            }
            let _ = rt::drop_cap(r.revoke);
        }
    }
    let mut killed = 0;
    for dom in [x.sdom, x.cdom] {
        if dom == NO_CAP {
            continue;
        }
        let mut m = Message::new(tag!("kill"));
        m.caps[0] = dom;
        if let Ok(a) = ask(cap(tag!("spawn")), &m) {
            if a.await.tag == tag!("ok") {
                killed += 1;
            }
        }
    }
    let x = sess(i);
    if x.conn != NO_CAP {
        let _ = rt::send(x.conn, NO_CAP, &Message::new(tag!("close")));
    }
    for c in [x.conn, x.sdom, x.cdom, x.shell, x.cact] {
        if c != NO_CAP {
            let _ = rt::drop_cap(c);
        }
    }
    println!("telnetd: session {} ended ({}): {} caretaker(s) revoked, {} domain(s) killed", i, why, revoked, killed);
    *sess(i) = NO_SESSION;
}

// ---- The connection actor -------------------------------------------------

const OUT_MAX: usize = 8192;
/// Bytes written to the stack and not yet acknowledged, at most.
const IN_FLIGHT: usize = 16 * 1024;
const ROUTE_BATCH: u64 = 8;

struct Conn {
    conn: CapSlot,
    shell: CapSlot,
    server: CapSlot,
    unacked: usize,
    out: [u8; OUT_MAX],
    olen: usize,
    dropped: u64,
    owed: u64,
    ended: bool,
    /// Telnet input state: 0 data, 1 after IAC, 2 option byte follows,
    /// 3 in a subnegotiation, 4 IAC in a subnegotiation.
    iac: u8,
    /// The last data byte was CR.
    cr: bool,
    /// The server has handed over what came before the route.
    routed: bool,
    held_len: usize,
    held_closed: bool,
}

static mut HELD: [u8; 4096] = [0; 4096];

static mut C: Conn =
    Conn { conn: NO_CAP, shell: NO_CAP, server: NO_CAP, unacked: 0, out: [0; OUT_MAX], olen: 0, dropped: 0, owed: 0, ended: false, iac: 0, cr: false, routed: false, held_len: 0, held_closed: false };

fn me() -> &'static mut Conn {
    unsafe { &mut *core::ptr::addr_of_mut!(C) }
}

const IAC: u8 = 255;
const WILL: u8 = 251;
const ECHO: u8 = 1;
const SGA: u8 = 3;

fn conn(_state: usize, d: &'static Delivery) {
    let c = me();
    if names().grant(d) {
        return;
    }
    match (d.badge, d.tag) {
        (0, t) if t == tag!("conn") => {
            c.conn = cap(tag!("conn"));
            c.shell = cap(tag!("shell"));
            c.server = cap(tag!("server"));
            // We echo, and nobody waits for go-aheads.
            out(&[IAC, WILL, ECHO, IAC, WILL, SGA]);
        }
        (0, t) if t == tag!("data") => input(unsafe { d.payload() }),
        (0, t) if t == tag!("routed") => {
            c.routed = true;
            let held = unsafe { &*core::ptr::addr_of!(HELD) };
            let n = c.held_len;
            c.held_len = 0;
            input(&held[..n]);
            if c.held_closed {
                finish(0);
            }
        }
        (ROUTE, t) if t == tag!("data") => {
            // SAFETY: the payload belongs to this delivery.
            let p = unsafe { d.payload() };
            routed_message();
            if c.routed {
                input(p);
            } else {
                // Before `#routed`: after what the server still has for us.
                let held = unsafe { &mut *core::ptr::addr_of_mut!(HELD) };
                let n = p.len().min(held.len() - c.held_len);
                held[c.held_len..c.held_len + n].copy_from_slice(&p[..n]);
                c.held_len += n;
                let _ = rt::send(c.conn, NO_CAP, &Message::with(tag!("read"), [(p.len() - n) as u64]));
            }
        }
        (ROUTE, t) if t == tag!("sent") => {
            c.unacked = c.unacked.saturating_sub(d.data[1] as usize);
            routed_message();
            flush();
        }
        (0, t) if t == tag!("closed") => finish(0),
        (ROUTE, t) if t == tag!("closed") => {
            routed_message();
            if c.routed {
                finish(0);
            } else {
                c.held_closed = true;
            }
        }
        // SAFETY: the payload belongs to this delivery.
        (TTY, _) => match console::Request::decode(d, unsafe { d.payload() }) {
            Ok(Some(console::Request::Write { data })) => {
                for chunk in data.split_inclusive(|&b| b == IAC) {
                    out(chunk);
                    if chunk.last() == Some(&IAC) {
                        out(&[IAC]);
                    }
                }
            }
            Ok(Some(console::Request::Flush)) => {
                let _ = rt::respond(d.reply, console::Response::Ok);
            }
            _ => {}
        },
        (BYE, t) if t == tag!("done") => {
            // The shell exited: what it wrote goes first, then FIN.
            flush();
            let _ = rt::send(c.conn, NO_CAP, &Message::new(tag!("close")));
            finish(1);
        }
        _ => {}
    }
}

/// One routed message dealt with: credit back in batches.
fn routed_message() {
    let c = me();
    c.owed += 1;
    if c.owed >= ROUTE_BATCH {
        let _ = rt::send(c.conn, NO_CAP, &Message::with(tag!("credit"), [0, c.owed]));
        c.owed = 0;
    }
}

/// Bytes from the peer: drop telnet commands, give the shell the rest.
fn input(p: &[u8]) {
    let c = me();
    let mut buf = [0u8; PAYLOAD_MAX];
    let mut n = 0;
    for &b in p {
        match c.iac {
            1 => {
                c.iac = match b {
                    IAC => {
                        buf[n] = IAC;
                        n += 1;
                        0
                    }
                    251..=254 => 2,
                    250 => 3,
                    _ => 0,
                };
            }
            2 => c.iac = 0,
            3 => c.iac = if b == IAC { 4 } else { 3 },
            4 => c.iac = if b == 240 { 0 } else { 3 },
            _ if b == IAC => c.iac = 1,
            _ => {
                let was_cr = core::mem::replace(&mut c.cr, b == b'\r');
                match b {
                    // CR LF and CR NUL are one CR; a bare LF is one too.
                    0 | b'\n' if was_cr => {}
                    b'\n' => {
                        buf[n] = b'\r';
                        n += 1;
                    }
                    _ => {
                        buf[n] = b;
                        n += 1;
                    }
                }
            }
        }
    }
    if n > 0 {
        let _ = rt::send_buf(c.shell, NO_CAP, &Message::new(tag!("bytes")), &buf[..n]);
    }
    // The bytes are dealt with: the stack may take more.
    let _ = rt::send(c.conn, NO_CAP, &Message::with(tag!("read"), [p.len() as u64]));
}

/// Queue bytes for the peer and send what the stack has room for.
fn out(p: &[u8]) {
    let c = me();
    let n = p.len().min(OUT_MAX - c.olen);
    c.out[c.olen..c.olen + n].copy_from_slice(&p[..n]);
    c.olen += n;
    c.dropped += (p.len() - n) as u64;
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

/// Tell the server the session is over (once): 1 if the shell exited,
/// 0 if the peer closed.
fn finish(why: u64) {
    let c = me();
    if !c.ended {
        c.ended = true;
        let _ = rt::send(c.server, NO_CAP, &Message::with(tag!("ended"), [why]));
    }
}
