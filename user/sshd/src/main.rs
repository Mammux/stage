//! The SSH server (SSH design, steps 6 to 8).
//!
//! One program in two roles, each in a domain of its own, like the telnet
//! server:
//!
//! - **The server** (`#start(timebase, devices)` from root, which
//!   supervises it). It listens on TCP port 22 of stack shard 0. For each
//!   connection it asks root to load this program again under its own
//!   domain as the connection actor (root gives that domain bigger stacks
//!   and a longer slice for the key exchange), puts a caretaker in front
//!   of the key keeper, the entropy actor and the file system for it, and
//!   monitors it. At most `MAX_CONNS` connections at once; more are closed
//!   at accept, and one that has not logged in after `LOGIN_GRACE_S` is
//!   ended.
//! - **The connection actor** (`#conn`, see `conn.rs`): SSH's transport,
//!   public-key login and the session channel over the connection, routed
//!   to it so the server never sees its bytes. After login
//!   (`#logged_in(profile)`) the server revokes its entropy and file
//!   system caretakers; the key keeper's stays for rekeying. When the
//!   client asks for a shell (`#shell`), the server has root load one
//!   under its domain, wires it with the profile's capabilities, each
//!   behind a caretaker, and with the connection actor as its terminal.
//!
//! Teardown, whatever ended the connection (the actor's `#ended`, or a
//! `#down` from either actor): revoke every caretaker of the connection,
//! kill both domains, close the connection.
#![no_std]
#![no_main]

mod conn;
mod wire;

use core::mem::MaybeUninit;

use rt::abi::{kind, rights, tag, CapSlot, Delivery, Error, Message, NO_CAP, REPLY_NEW};
use rt::caretaker::{Caretaker, Revocable};
use rt::exec::{ask, ask_buf, Executor};
use rt::names::Names;
use rt::println;
use rt::protocols::users as users_proto;

const PORT: u64 = 22;
const MAX_CONNS: usize = 8;
const LISTEN_CREDIT: u64 = 32;

/// Seconds from accept to login, at most.
const LOGIN_GRACE_S: u32 = 30;
/// Connections from one address that have not logged in, at most (SSH
/// design, step 8): one source cannot hold every slot with half-open
/// logins.
const MAX_UNAUTH_PER_SOURCE: usize = 4;

/// What a connection actor gets through caretakers: its name for each,
/// and the server's source capability (with GRANT).
const CONN_CAPS: [(u64, u64); 4] = [
    (tag!("keys"), tag!("keys")),
    (tag!("entropy"), tag!("entropy")),
    (tag!("fs"), tag!("fs")),
    (tag!("users"), tag!("users")),
];
/// Revoked at login: the entropy actor, the file system and the users service.
const AT_LOGIN: [usize; 3] = [1, 2, 3];

/// The profiles (SSH design, "What a session shell can reach"): the
/// shell's name for each capability and the server's source of it.
const ADMIN: [(u64, u64); 15] = [
    (tag!("timer"), tag!("timer")),
    (tag!("spawn"), tag!("spawn")),
    (tag!("memory"), tag!("memory")),
    // Direction 13: the admin profile may write files.
    (tag!("fs"), tag!("fsw")),
    (tag!("root"), tag!("admin")),
    (tag!("names"), tag!("names")),
    (tag!("tracer"), tag!("tracer")),
    (tag!("net"), tag!("net")),
    (tag!("net1"), tag!("net1")),
    (tag!("net2"), tag!("net2")),
    (tag!("net3"), tag!("net3")),
    (tag!("web"), tag!("web")),
    (tag!("web1"), tag!("web1")),
    (tag!("web2"), tag!("web2")),
    (tag!("web3"), tag!("web3")),
];
const USER: [(u64, u64); 6] = [
    (tag!("timer"), tag!("timer")),
    (tag!("spawn"), tag!("spawn")),
    (tag!("memory"), tag!("memory")),
    (tag!("fs"), tag!("fs")),
    (tag!("root"), tag!("user")),
    (tag!("net"), tag!("stats")),
];
pub const PROFILE_ADMIN: u64 = 1;
pub const PROFILE_USER: u64 = 2;

const CARES: usize = CONN_CAPS.len() + ADMIN.len();

/// The badge of a connection actor's capability that the stack's routed
/// events come through (0: from its server).
pub const ROUTE: u64 = 1 << 63 | 3;
/// Badges of the shell's capabilities to the connection actor: its
/// terminal, and its report (`#done` when it exits).
pub const TTY: u64 = 1 << 63 | 1;
pub const BYE: u64 = 1 << 63 | 2;
/// Badge of a connection actor's capability to its server: `SESS | i`.
const SESS: u64 = 1 << 63 | 1 << 40;

static mut NAMES: Names<32> = Names::new();

fn names() -> &'static mut Names<32> {
    unsafe { &mut *core::ptr::addr_of_mut!(NAMES) }
}

pub fn cap(name: u64) -> CapSlot {
    names().get(name)
}

#[derive(Clone, Copy, PartialEq)]
enum Role {
    Unset,
    Server,
    Conn,
}

static mut ROLE: Role = Role::Unset;

fn sshd(_state: usize, d: &'static Delivery) {
    if names().grant(d) {
        return;
    }
    match unsafe { ROLE } {
        Role::Conn => conn::handle(d),
        _ => server(d),
    }
}

rt::entry!(_start, sshd);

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
    conn_no: u64,
    conn_badge: u64,
    conn: CapSlot,
    cdom: CapSlot,
    cact: CapSlot,
    sdom: CapSlot,
    shell: CapSlot,
    cares: [Option<Revocable>; CARES],
    down_c: u64,
    down_s: u64,
    /// 0 until login, then `PROFILE_ADMIN` or `PROFILE_USER`.
    profile: u64,
    /// The client asked for a shell.
    shell_asked: bool,
    /// Seconds since accept, until login.
    age: u32,
    /// Order of acceptance (the stack reuses connection numbers).
    seq: u64,
    /// The peer's IPv4 address.
    source: u64,
    /// What the listener got before the connection was routed: the
    /// client sends its version line at once.
    early: [u8; 1024],
    early_len: usize,
    closed_early: bool,
    /// The login name (payload of `#logged_in`), and whether it is a named
    /// account or remote principal that uses a filesystem namespace.
    user: [u8; users_proto::PRINCIPAL_MAX],
    user_len: u8,
    new_mode: bool,
    /// The session namespace and session id from the users service, and the
    /// root capability minted for this session.
    user_ns: CapSlot,
    user_root: CapSlot,
    user_sid: u64,
}

const NO_SESSION: Session =
    Session {
    st: St::Free,
    conn_no: 0,
    conn_badge: 0,
    conn: NO_CAP,
    cdom: NO_CAP,
    cact: NO_CAP,
    sdom: NO_CAP,
    shell: NO_CAP,
    cares: [None; CARES],
    down_c: 0,
    down_s: 0,
    profile: 0,
    shell_asked: false,
    age: 0,
    seq: 0,
    source: 0,
    early: [0; 1024],
    early_len: 0,
    closed_early: false,
    user: [0; users_proto::PRINCIPAL_MAX],
    user_len: 0,
    new_mode: false,
    user_ns: NO_CAP,
    user_root: NO_CAP,
    user_sid: 0,
};

struct Server {
    exec: Executor<8, 512>,
    timebase: u64,
    devices: u64,
    owed: u64,
    served: u64,
    accepted: u64,
    sessions: [Session; MAX_CONNS],
}

static mut S: Server = Server { exec: Executor::new(), timebase: 0, devices: 0, owed: 0, served: 0, accepted: 0, sessions: [NO_SESSION; MAX_CONNS] };
static mut CARE: [[MaybeUninit<Caretaker>; CARES]; MAX_CONNS] = [const { [const { MaybeUninit::uninit() }; CARES] }; MAX_CONNS];
rt::caretaker_entry!(care_main);

fn srv() -> &'static mut Server {
    unsafe { &mut *core::ptr::addr_of_mut!(S) }
}

fn sess(i: usize) -> &'static mut Session {
    &mut srv().sessions[i]
}

fn server(d: &'static Delivery) {
    if d.badge == 0 && d.is_request() && d.tag == tag!("crash") {
        println!("sshd: crashing on request");
        rt::crash();
    }
    let s = srv();
    if s.exec.deliver(d) {
        return;
    }
    if d.kind == kind::REPLY && d.tag == tag!("down") {
        if let Some(i) = (0..MAX_CONNS).find(|&i| sess(i).st == St::Live && sess(i).down_c == d.badge) {
            end(i, "its connection actor went down");
        } else if let Some(i) = (0..MAX_CONNS).find(|&i| sess(i).st == St::Live && sess(i).down_s != 0 && sess(i).down_s == d.badge) {
            end(i, "its shell went down");
        }
        return;
    }
    if d.kind == kind::REPLY && d.tag == tag!("tick") {
        // Once a second: end connections that have not logged in in time.
        for i in 0..MAX_CONNS {
            let x = sess(i);
            if (x.st == St::Starting || x.st == St::Live) && x.profile == 0 {
                x.age += 1;
                if x.age >= LOGIN_GRACE_S && x.st == St::Live {
                    println!("sshd: connection {} did not log in within {} s", x.conn_no, LOGIN_GRACE_S);
                    end(i, "no login in time");
                }
            }
        }
        tick();
        return;
    }
    match d.tag {
        t if t == tag!("start") && d.badge == 0 && unsafe { ROLE } == Role::Unset => {
            unsafe { ROLE = Role::Server };
            s.timebase = d.data[0];
            s.devices = d.data[1];
            let k = rt::keep(d.reply).unwrap_or(NO_CAP);
            if s.exec.spawn(listen(k)).is_err() {
                println!("sshd: no room to start");
            }
            tick();
        }
        t if t == tag!("conn") && d.badge == 0 && unsafe { ROLE } == Role::Unset => {
            unsafe { ROLE = Role::Conn };
            conn::handle(d);
        }
        t if t == tag!("accepted") && d.badge == 0 => {
            listener_message();
            accept(d);
        }
        t if (t == tag!("data") || t == tag!("sent") || t == tag!("closed")) && d.badge == 0 => {
            // Events from before the connection was routed (the client
            // sends its version line at once): kept for the connection
            // actor, which gets them before anything routed.
            listener_message();
            let Some(i) = (0..MAX_CONNS).find(|&i| sess(i).st == St::Starting && sess(i).conn_no == d.data[0] && sess(i).conn_badge == d.data[2]) else {
                return;
            };
            let x = sess(i);
            if t == tag!("closed") {
                x.closed_early = true;
            } else if t == tag!("data") {
                // SAFETY: the payload belongs to this delivery.
                let p = unsafe { d.payload() };
                if x.early_len + p.len() > x.early.len() {
                    return end(i, "too much before the version exchange");
                }
                x.early[x.early_len..x.early_len + p.len()].copy_from_slice(p);
                x.early_len += p.len();
            }
        }
        t if t == tag!("ended") && d.badge & !0xff == SESS => {
            let i = (d.badge & 0xff) as usize;
            if i < MAX_CONNS && sess(i).st == St::Live {
                end(i, if d.data[0] == 1 { "the shell exited" } else { "the connection ended" });
            }
        }
        t if t == tag!("logged_in") && d.badge & !0xff == SESS => {
            let i = (d.badge & 0xff) as usize;
            let p = d.data[0];
            if i < MAX_CONNS && sess(i).st == St::Live && sess(i).profile == 0 && (p == PROFILE_ADMIN || p == PROFILE_USER) {
                let x = sess(i);
                x.profile = p;
                x.new_mode = d.data[1] != 0;
                let principal = unsafe { d.payload() };
                let n = principal.len().min(users_proto::PRINCIPAL_MAX);
                x.user[..n].copy_from_slice(&principal[..n]);
                x.user_len = n as u8;
                if s.exec.spawn(logged_in(i)).is_err() {
                    end(i, "no room after login");
                }
            }
        }
        t if t == tag!("shell") && d.badge & !0xff == SESS => {
            let i = (d.badge & 0xff) as usize;
            if i < MAX_CONNS && sess(i).st == St::Live && sess(i).profile != 0 && !sess(i).shell_asked {
                sess(i).shell_asked = true;
                if s.exec.spawn(open_shell(i)).is_err() {
                    end(i, "no room to start a shell");
                }
            }
        }
        t if t == tag!("kill_conn") && d.badge == 0 => {
            // From root (`crash ssh`): kill the actor domain of the oldest
            // logged-in connection, as a fault in it would.
            let Ok(k) = rt::keep(d.reply) else { return };
            let oldest = (0..MAX_CONNS).filter(|&i| sess(i).st == St::Live && sess(i).profile != 0 && sess(i).cdom != NO_CAP).min_by_key(|&i| sess(i).seq);
            match oldest {
                Some(i) => {
                    if s.exec.spawn(kill_conn(i, k)).is_err() {
                        let _ = rt::send_buf(k, NO_CAP, &Message::new(tag!("failed")), b"busy");
                    }
                }
                None => {
                    let _ = rt::send_buf(k, NO_CAP, &Message::new(tag!("failed")), b"no SSH connection");
                }
            }
        }
        _ => {}
    }
}

/// One `#tick` from the timer in a second.
fn tick() {
    let t = srv().timebase;
    let _ = rt::send(cap(tag!("timer")), REPLY_NEW, &Message::with(tag!("after"), [t, tag!("tick"), 0, 0]));
}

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
        println!("sshd: listening on port {} (at most {} connections)", PORT, MAX_CONNS);
    }
    let _ = rt::send(k, NO_CAP, &Message::new(if ok { tag!("ok") } else { tag!("error") }));
}

fn accept(d: &Delivery) {
    let Ok(c) = rt::keep(d.caps[0]) else { return };
    let source = d.data[1];
    let unauth = (0..MAX_CONNS).filter(|&i| sess(i).st != St::Free && sess(i).profile == 0 && sess(i).source == source).count();
    if unauth >= MAX_UNAUTH_PER_SOURCE {
        let _ = rt::send(c, NO_CAP, &Message::new(tag!("close")));
        let _ = rt::drop_cap(c);
        let a = (source as u32).to_be_bytes();
        println!("sshd: a connection from {}.{}.{}.{} refused: {} not logged in from there", a[0], a[1], a[2], a[3], MAX_UNAUTH_PER_SOURCE);
        return;
    }
    let free = (0..MAX_CONNS).find(|&i| sess(i).st == St::Free);
    let started = free.is_some_and(|i| {
        srv().accepted += 1;
        *sess(i) = Session { st: St::Starting, conn_no: d.data[0], conn_badge: d.data[3], conn: c, seq: srv().accepted, source, ..NO_SESSION };
        srv().exec.spawn(setup(i)).is_ok()
    });
    if !started {
        if let Some(i) = free {
            sess(i).st = St::Free;
        }
        let _ = rt::send(c, NO_CAP, &Message::new(tag!("close")));
        let _ = rt::drop_cap(c);
        println!("sshd: a connection refused: too many at once");
    }
}

/// Ask root to load this program again into a new domain under ours.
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
    if let Err(e) = wire_up(i).await {
        println!("sshd: connection {} could not start: {:?}", i, e);
        end(i, "it could not start");
    }
}

async fn wire_up(i: usize) -> Result<(), Error> {
    let (cdom, cact) = load("sshd").await?;
    sess(i).cdom = cdom;
    sess(i).cact = cact;
    for (k, &(_, source)) in CONN_CAPS.iter().enumerate() {
        care(i, k, source).await?;
    }
    let x = sess(i);
    named(cact, [(tag!("conn"), x.conn), (tag!("server"), rt::mint(cap(tag!("self")), SESS | i as u64, rights::SEND)?)])?;
    for (k, &(name, _)) in CONN_CAPS.iter().enumerate() {
        if let Some(r) = x.cares[k] {
            named(cact, [(name, r.forward), (0, NO_CAP)])?;
        }
    }
    rt::send(cact, NO_CAP, &Message::with(tag!("conn"), [i as u64]))?;
    route(i).await?;
    let mut m = Message::new(tag!("monitor"));
    m.caps[0] = cact;
    x.down_c = rt::send(cap(tag!("spawn")), REPLY_NEW, &m)?;
    x.st = St::Live;
    srv().served += 1;
    println!("sshd: connection {} started ({} so far)", x.conn_no, srv().served);
    Ok(())
}

/// A caretaker in slot `k` of connection `i` in front of our `source`
/// (none if we have no such capability).
async fn care(i: usize, k: usize, source: u64) -> Result<(), Error> {
    let src = cap(source);
    if src == NO_CAP {
        return Ok(());
    }
    let target = rt::mint(src, 0, rights::SEND)?;
    let state = unsafe { (*core::ptr::addr_of_mut!(CARE))[i][k].as_mut_ptr() };
    let r = rt::caretaker::caretaker(cap(tag!("spawn")), cap(tag!("domain")), care_main as *const () as u64, state, target).await?;
    sess(i).cares[k] = Some(r);
    Ok(())
}

async fn revoke(r: Revocable) -> bool {
    let ok = match ask(r.revoke, &Message::new(tag!("revoke"))) {
        Ok(a) => a.await.tag == tag!("ok"),
        Err(_) => false,
    };
    let _ = rt::drop_cap(r.revoke);
    ok
}

/// After login the connection actor needs neither entropy nor files.
async fn logged_in(i: usize) {
    let x = sess(i);
    let p = x.profile;
    let profile = if p == PROFILE_ADMIN { "admin" } else { "user" };
    if x.new_mode {
        let who = core::str::from_utf8(&x.user[..x.user_len as usize]).unwrap_or("?");
        println!("sshd: connection {} logged in as {} with the {} profile", x.conn_no, who, profile);
    } else {
        println!("sshd: connection {} logged in with the {} profile", x.conn_no, profile);
    }
    for k in AT_LOGIN {
        if let Some(r) = sess(i).cares[k].take() {
            revoke(r).await;
        }
    }
}

/// The client asked for a shell: load one under our domain and wire it
/// with the profile's capabilities and the connection actor as its
/// terminal.
async fn open_shell(i: usize) {
    if let Err(e) = shell_up(i).await {
        println!("sshd: connection {}: no shell: {:?}", sess(i).conn_no, e);
        end(i, "the shell could not start");
    }
}

/// Ask the users service for this connection's session namespace and give
/// its capability to root so the session's shell capability is badged for it.
async fn open_user_session(i: usize) -> Result<(), Error> {
    let x = sess(i);
    let principal = x.user;
    let plen = x.user_len as usize;
    let req = users_proto::Request::Open { role: (x.profile == PROFILE_ADMIN) as u64, principal: &principal[..plen] }.encode();
    let d = ask_buf(cap(tag!("users")), &req.message, req.payload)?.await;
    if d.kind != kind::REPLY || d.tag != tag!("opened") || d.caps[0] == NO_CAP {
        return Err(Error::Dead);
    }
    let sid = d.data[0];
    let transient = d.data[1] != 0;
    let ns = rt::keep(d.caps[0])?;
    let mut m = Message::with(tag!("newsession"), [(x.profile == PROFILE_ADMIN) as u64, 0, 0, 0, 0]);
    m.caps[0] = ns;
    let rd = match ask(cap(tag!("root")), &m) {
        Ok(a) => a.await,
        Err(e) => {
            let _ = rt::drop_cap(ns);
            return Err(e);
        }
    };
    if rd.kind != kind::REPLY || rd.tag != tag!("session") || rd.caps[0] == NO_CAP {
        let _ = rt::drop_cap(ns);
        let _ = rt::exec::call(cap(tag!("users")), &Message::with(tag!("end"), [sid])).await;
        return Err(Error::Dead);
    }
    let root_cap = rt::keep(rd.caps[0])?;
    let x = sess(i);
    x.user_ns = ns;
    x.user_root = root_cap;
    x.user_sid = sid;
    let who = core::str::from_utf8(&principal[..plen]).unwrap_or("?");
    println!(
        "sshd: connection {} opened session {} for {}{}",
        x.conn_no,
        sid,
        who,
        if transient { " (transient local home)" } else { "" }
    );
    Ok(())
}

async fn shell_up(i: usize) -> Result<(), Error> {
    let new_mode = sess(i).new_mode;
    if new_mode {
        open_user_session(i).await?;
    }
    let (sdom, shell) = load("shell").await?;
    let x = sess(i);
    x.sdom = sdom;
    x.shell = shell;
    let profile: &[(u64, u64)] = if x.profile == PROFILE_ADMIN { &ADMIN } else { &USER };
    let base = CONN_CAPS.len();
    for (k, &(name, source)) in profile.iter().enumerate() {
        if new_mode && (name == tag!("fs") || name == tag!("root")) {
            continue;
        }
        care(i, base + k, source).await?;
    }
    let x = sess(i);
    let cact = x.cact;
    let ns = x.user_ns;
    let session_root = x.user_root;
    let mut user_cap = NO_CAP;
    if new_mode {
        let principal = &x.user[..x.user_len as usize];
        if !principal.contains(&b'@') {
            let who = core::str::from_utf8(principal).unwrap_or("");
            if let Ok(c) = rt::mint(cap(tag!("users")), users_proto::session_badge(who), rights::SEND) {
                user_cap = c;
            }
        }
    }
    rt::send(shell, NO_CAP, &Message::with(tag!("start"), [srv().timebase]))?;
    // Capabilities with GRANT are copied when sent: drop ours afterwards.
    let tty = rt::mint(cact, TTY, rights::SEND | rights::GRANT)?;
    let own = rt::mint(sdom, 0, rights::SPAWN | rights::GRANT)?;
    let wired = (|| {
        named(shell, [(tag!("console"), rt::mint(cact, TTY, rights::SEND)?), (tag!("tty"), tty)])?;
        named(shell, [(tag!("report"), rt::mint(cact, BYE, rights::SEND)?), (tag!("domain"), own)])?;
        for (k, &(name, _)) in profile.iter().enumerate() {
            if new_mode && (name == tag!("fs") || name == tag!("root")) {
                continue;
            }
            if let Some(r) = x.cares[base + k] {
                named(shell, [(name, r.forward), (0, NO_CAP)])?;
            }
        }
        if new_mode {
            if ns != NO_CAP {
                named(shell, [(tag!("fs"), ns), (0, NO_CAP)])?;
            }
            if session_root != NO_CAP {
                named(shell, [(tag!("root"), session_root), (0, NO_CAP)])?;
            }
            if user_cap != NO_CAP {
                named(shell, [(tag!("users"), user_cap), (0, NO_CAP)])?;
            }
        }
        named(cact, [(tag!("shell"), rt::mint(shell, 0, rights::SEND)?), (0, NO_CAP)])?;
        rt::send(cact, NO_CAP, &Message::new(tag!("shell")))
    })();
    let _ = rt::drop_cap(tty);
    let _ = rt::drop_cap(own);
    wired?;
    let mut m = Message::new(tag!("monitor"));
    m.caps[0] = shell;
    x.down_s = rt::send(cap(tag!("spawn")), REPLY_NEW, &m)?;
    let devices = srv().devices;
    rt::send(shell, NO_CAP, &Message::with(tag!("ready"), [devices & 1, devices >> 1 & 1]))?;
    let n = x.cares.iter().filter(|c| c.is_some()).count();
    println!("sshd: connection {}: shell started ({} caretaker(s) in use)", x.conn_no, n);
    Ok(())
}

/// `crash ssh`: kill connection `i`'s actor domain; its `#down` then
/// ends the connection like any fault.
async fn kill_conn(i: usize, k: CapSlot) {
    let x = sess(i);
    let no = x.conn_no;
    let mut m = Message::new(tag!("kill"));
    m.caps[0] = x.cdom;
    let ok = match ask(cap(tag!("spawn")), &m) {
        Ok(a) => a.await.tag == tag!("ok"),
        Err(_) => false,
    };
    if ok {
        println!("sshd: connection {}'s actor domain killed on request", no);
        let _ = rt::send(k, NO_CAP, &Message::with(tag!("killed"), [no]));
    } else {
        let _ = rt::send_buf(k, NO_CAP, &Message::new(tag!("failed")), b"the kill failed");
    }
    let _ = rt::drop_cap(k);
}

/// Route connection `i` to its actor, then hand the actor what the
/// listener got before, then `#routed`. The stack answers `#route` after
/// every event it sent the listener before it, so once the answer is
/// here nothing more comes this way; the actor holds routed events until
/// `#routed`, so the bytes stay in order.
pub async fn route(i: usize) -> Result<(), Error> {
    let x = sess(i);
    let mut m = Message::new(tag!("route"));
    m.caps[0] = rt::mint(x.cact, ROUTE, rights::SEND)?;
    let d = ask(x.conn, &m)?.await;
    if d.tag != tag!("ok") {
        return Err(Error::Dead);
    }
    let x = sess(i);
    if x.early_len > 0 {
        rt::send_buf(x.cact, NO_CAP, &Message::new(tag!("data")), &x.early[..x.early_len])?;
        x.early_len = 0;
    }
    if x.closed_early {
        rt::send(x.cact, NO_CAP, &Message::new(tag!("closed")))?;
    }
    rt::send(x.cact, NO_CAP, &Message::new(tag!("routed")))?;
    Ok(())
}

/// End connection `i` (once).
fn end(i: usize, why: &'static str) {
    let x = sess(i);
    if x.st == St::Free || x.st == St::Ending {
        return;
    }
    x.st = St::Ending;
    x.down_c = 0;
    x.down_s = 0;
    if srv().exec.spawn(teardown(i, why)).is_err() {
        println!("sshd: no room to tear connection {} down", i);
    }
}

async fn teardown(i: usize, why: &'static str) {
    let mut revoked = 0;
    for k in 0..CARES {
        if let Some(r) = sess(i).cares[k].take() {
            if revoke(r).await {
                revoked += 1;
            }
        }
    }
    let mut killed = 0;
    for dom in [sess(i).sdom, sess(i).cdom] {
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
    let (new_mode, sid, ns, root_cap) = (x.new_mode, x.user_sid, x.user_ns, x.user_root);
    if x.conn != NO_CAP {
        let _ = rt::send(x.conn, NO_CAP, &Message::new(tag!("close")));
    }
    if new_mode {
        if root_cap != NO_CAP {
            let _ = rt::drop_cap(root_cap);
        }
        if cap(tag!("users")) != NO_CAP {
            let _ = rt::exec::call(cap(tag!("users")), &Message::with(tag!("end"), [sid])).await;
        }
        let _ = rt::exec::call(cap(tag!("root")), &Message::with(tag!("endsession"), [sid])).await;
        if ns != NO_CAP {
            let _ = rt::drop_cap(ns);
        }
    }
    for c in [x.conn, x.cdom, x.cact, x.sdom, x.shell] {
        if c != NO_CAP {
            let _ = rt::drop_cap(c);
        }
    }
    println!("sshd: connection {} ended ({}): {} caretaker(s) revoked, {} domain(s) killed", x.conn_no, why, revoked, killed);
    *sess(i) = NO_SESSION;
}
