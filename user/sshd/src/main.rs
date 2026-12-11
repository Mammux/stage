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
//!   of the key keeper and the entropy actor for it, and monitors it. At
//!   most `MAX_CONNS` connections at once; more are closed at accept.
//! - **The connection actor** (`#conn`, see `conn.rs`): SSH's transport
//!   over the connection, routed to it so the server never sees its bytes.
//!
//! Teardown, whatever ended the connection (the actor's `#ended`, or its
//! `#down`): revoke its caretakers, kill its domain, close the connection.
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

const PORT: u64 = 22;
const MAX_CONNS: usize = 8;
const LISTEN_CREDIT: u64 = 32;

/// What a connection actor gets through caretakers: its name for each,
/// and the server's source capability (with GRANT).
const CONN_CAPS: [(u64, u64); 2] = [(tag!("keys"), tag!("keys")), (tag!("entropy"), tag!("entropy"))];
const CARES: usize = CONN_CAPS.len();

/// The badge of a connection actor's capability that the stack's routed
/// events come through (0: from its server).
pub const ROUTE: u64 = 1 << 63 | 3;
/// Badge of a connection actor's capability to its server: `SESS | i`.
const SESS: u64 = 1 << 63 | 1 << 40;

static mut NAMES: Names<14> = Names::new();

fn names() -> &'static mut Names<14> {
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
    cares: [Option<Revocable>; CARES],
    down_c: u64,
    /// What the listener got before the connection was routed: the
    /// client sends its version line at once.
    early: [u8; 1024],
    early_len: usize,
    closed_early: bool,
}

const NO_SESSION: Session =
    Session { st: St::Free, conn_no: 0, conn_badge: 0, conn: NO_CAP, cdom: NO_CAP, cact: NO_CAP, cares: [None; CARES], down_c: 0, early: [0; 1024], early_len: 0, closed_early: false };

struct Server {
    exec: Executor<8, 192>,
    timebase: u64,
    devices: u64,
    owed: u64,
    served: u64,
    sessions: [Session; MAX_CONNS],
}

static mut S: Server = Server { exec: Executor::new(), timebase: 0, devices: 0, owed: 0, served: 0, sessions: [NO_SESSION; MAX_CONNS] };
static mut CARE: [[MaybeUninit<Caretaker>; CARES]; MAX_CONNS] = [const { [const { MaybeUninit::uninit() }; CARES] }; MAX_CONNS];
rt::caretaker_entry!(care_main);

fn srv() -> &'static mut Server {
    unsafe { &mut *core::ptr::addr_of_mut!(S) }
}

fn sess(i: usize) -> &'static mut Session {
    &mut srv().sessions[i]
}

fn server(d: &'static Delivery) {
    let s = srv();
    if s.exec.deliver(d) {
        return;
    }
    if d.kind == kind::REPLY && d.tag == tag!("down") {
        if let Some(i) = (0..MAX_CONNS).find(|&i| sess(i).st == St::Live && sess(i).down_c == d.badge) {
            end(i, "its connection actor went down");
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
                println!("sshd: no room to start");
            }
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
                end(i, "the connection ended");
            }
        }
        _ => {}
    }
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
    let free = (0..MAX_CONNS).find(|&i| sess(i).st == St::Free);
    let started = free.is_some_and(|i| {
        *sess(i) = Session { st: St::Starting, conn_no: d.data[0], conn_badge: d.data[3], conn: c, ..NO_SESSION };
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
        let target = rt::mint(cap(source), 0, rights::SEND)?;
        let state = unsafe { (*core::ptr::addr_of_mut!(CARE))[i][k].as_mut_ptr() };
        let r = rt::caretaker::caretaker(cap(tag!("spawn")), cap(tag!("domain")), care_main as *const () as u64, state, target).await?;
        sess(i).cares[k] = Some(r);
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
    if srv().exec.spawn(teardown(i, why)).is_err() {
        println!("sshd: no room to tear connection {} down", i);
    }
}

async fn teardown(i: usize, why: &'static str) {
    let x = sess(i);
    let mut revoked = 0;
    for k in 0..CARES {
        if let Some(r) = x.cares[k].take() {
            if let Ok(a) = ask(r.revoke, &Message::new(tag!("revoke"))) {
                if a.await.tag == tag!("ok") {
                    revoked += 1;
                }
            }
            let _ = rt::drop_cap(r.revoke);
        }
    }
    let x = sess(i);
    let mut killed = 0;
    if x.cdom != NO_CAP {
        let mut m = Message::new(tag!("kill"));
        m.caps[0] = x.cdom;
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
    for c in [x.conn, x.cdom, x.cact] {
        if c != NO_CAP {
            let _ = rt::drop_cap(c);
        }
    }
    println!("sshd: connection {} ended ({}): {} caretaker(s) revoked, {} domain(s) killed", x.conn_no, why, revoked, killed);
    *sess(i) = NO_SESSION;
}
