//! `run amqpd &`: a small AMQP 0-9-1 broker on TCP port 5672.
//!
//! Its manifest asks for `listen(5672)`, `workers`, `timer`, `data` (the
//! users file) and `provide("amqp")` (sessions for programs). It is one
//! domain of actors (`docs/subsystems/amqp.md`):
//!
//! * the **main actor** (state 0) listens on the port, starts the others
//!   as a supervised [`Team`], hands each accepted connection to a free
//!   connection actor and keeps a 250 ms tick going;
//! * the **broker actor** (member 0, [`broker`]) owns every exchange,
//!   queue, binding and consumer (`amqp::broker::Broker`) and sends
//!   deliveries to the connection actors;
//! * 16 **connection actors** (members 1 to 16, [`conn`]) each speak AMQP
//!   with one client at a time: they parse frames, ask the broker, and
//!   write methods and messages back;
//! * 16 **session actors** (members 17 to 32, [`session`]) each serve one
//!   Stage program whose manifest asks for `service("amqp")`: root asks
//!   the main actor (manifest `provide("amqp")`) for a session when it
//!   starts such a program.
//!
//! Message bodies never travel in messages: they live in one [`STORE`]
//! of 2 KiB chunks that every actor of the domain shares (a lock-free
//! free list), and actors pass handles to them. The broker frees a
//! message when nothing holds it any more.
#![no_std]
#![no_main]

mod broker;
mod conn;
mod session;
mod users;

use core::fmt::Write;

use amqp::store::Store;
use rt::abi::{kind, rights, tag, CapSlot, Delivery, Message, NO_CAP, REPLY_NEW};
use rt::net::{accepted, event_of, Listener};
use rt::exec::Executor;
use rt::program::{Caps, Started};
use rt::team::{Event, Restart, Team};

/// The port, as the manifest says.
pub const PORT: u16 = 5672;
/// Connection actors: the most clients at once.
pub const CONNS: usize = 16;
/// Chunks in the message store (4 MiB).
pub const CHUNKS: usize = 2048;
/// Longest message body accepted.
pub const MAX_BODY: usize = 64 * 1024;

/// The message store every actor of the domain shares.
pub static STORE: Store<CHUNKS> = Store::new();

/// Badges (bit 63 set: the kernel's reply badges carry the hart id).
/// A connection's events, from the stack, at its connection actor.
pub const CONN_EVENTS: u64 = 1 << 63 | 0xa3_0001;
/// The broker's messages at a connection actor.
pub const FROM_BROKER: u64 = 1 << 63 | 0xa3_0002;
/// The broker's `#more` to itself.
pub const BROKER_MORE: u64 = 1 << 63 | 0xa3_0003;
/// An owner's capability to the broker: this bit and the owner number.
pub const OWNER: u64 = 1 << 63 | 1 << 40;
/// A program's capability to its session: this bit, a number that
/// changes with each session, and the session.
pub const CLIENT: u64 = 1 << 63 | 1 << 41;
/// Team members: the broker, the connection actors, the session actors.
const MEMBERS: usize = 1 + CONNS + session::SESSIONS;
/// The first session actor's member number (and owner number).
const FIRST_SESSION: usize = CONNS + 1;

/// How often the main actor ticks the connection actors.
const TICK_MS: u64 = 250;

static mut EXEC: Executor<1, 1024> = Executor::new();

fn exec() -> &'static mut Executor<1, 1024> {
    // SAFETY: only the main actor uses it.
    unsafe { &mut *core::ptr::addr_of_mut!(EXEC) }
}

static mut TEAM: Team<MEMBERS> = Team::new();

fn team() -> &'static mut Team<MEMBERS> {
    // SAFETY: only the main actor touches the team, one delivery at a time.
    unsafe { &mut *core::ptr::addr_of_mut!(TEAM) }
}

/// A connection actor, as the main actor sees it.
#[derive(Clone, Copy)]
struct Slot {
    /// It has a connection (or one is being routed to it).
    busy: bool,
    /// The badge of the `#route` ask in flight, and our copy of the
    /// connection's capability until it is answered.
    route: u64,
    conn: CapSlot,
    /// The badge of the `#take` ask, answered when the connection ends.
    take: u64,
}

const SLOT: Slot = Slot { busy: false, route: 0, conn: NO_CAP, take: 0 };

/// A session actor, as the main actor sees it.
#[derive(Clone, Copy)]
struct Seat {
    /// The badge of the `#open` ask (answered when the session ends);
    /// 0 when free.
    open: u64,
    /// The program's client badge, and the badge of our `#monitor` of it.
    client: u64,
    watch: u64,
}

const SEAT: Seat = Seat { open: 0, client: 0, watch: 0 };

struct Main {
    caps: Caps,
    start: Option<Started>,
    listener: Option<Listener>,
    listen_ask: u64,
    init_ask: u64,
    running: bool,
    alarm: u64,
    tick: u64,
    slots: [Slot; CONNS + 1],
    seats: [Seat; session::SESSIONS],
    sessions: u64,
    accepted: u64,
    refused: u64,
}

static mut MAIN: Main = Main { caps: Caps::new(), start: None, listener: None, listen_ask: 0, init_ask: 0, running: false, alarm: 0, tick: 0, slots: [SLOT; CONNS + 1], seats: [SEAT; session::SESSIONS], sessions: 0, accepted: 0, refused: 0 };

fn m() -> &'static mut Main {
    // SAFETY: only the main actor (state 0) touches it.
    unsafe { &mut *core::ptr::addr_of_mut!(MAIN) }
}

fn say(args: core::fmt::Arguments) {
    if let Some(mut s) = m().start {
        let _ = s.console.write_fmt(args);
    }
}

/// Give up: tell the shell, stop the team.
fn fail(why: &str) {
    say(format_args!("amqpd: {}\r\n", why));
    team().stop();
    if let Some(s) = m().start.take() {
        let _ = s.exit(1);
    }
    m().running = false;
}

/// Start once the start message and the capabilities are in: read the
/// users file, then start the team.
async fn begin() {
    let m = m();
    let Some(mut start) = m.start else { return };
    if let Some(data) = m.caps.data() {
        match users::load(data).await {
            Ok(0) => {}
            Ok(n) => {
                let _ = write!(start.console, "amqpd: {} user(s) in data/amqpd/users\r\n", n);
            }
            Err(e) => {
                let _ = write!(start.console, "amqpd: could not read data/amqpd/users: {:?}\r\n", e);
            }
        }
    }
    let Some(l) = m.caps.listener() else { return fail("no listen(5672) grant") };
    if !m.caps.workers.ready() || m.caps.workers.timer == NO_CAP {
        return fail("no workers or timer grant");
    }
    STORE.init();
    team().add(_start, 1, Restart::Permanent);
    for i in 1..MEMBERS {
        team().add(_start, i as u64 + 1, Restart::Permanent);
    }
    team().limit(5, start.timebase);
    if team().start(&m.caps.workers).is_err() {
        return fail("could not start the broker");
    }
    m.tick = start.timebase * TICK_MS / 1000;
    m.listener = Some(l);
    m.running = true;
    arm();
}

fn arm() {
    let m = m();
    let after = Message::with(tag!("after"), [m.tick, tag!("tick"), 0, 0]);
    m.alarm = rt::send(m.caps.workers.timer, REPLY_NEW, &after).unwrap_or(0);
}

/// Listen once the broker is up, with credit for an `#accepted` per
/// connection actor (a program listener's connections send no events
/// until they are routed).
fn listen() {
    let m = m();
    let Some(l) = m.listener else { return };
    if m.listen_ask != 0 {
        return;
    }
    let mut msg = Message::with(tag!("listen"), [l.port as u64, CONNS as u64]);
    msg.caps[0] = l.events;
    m.listen_ask = rt::send(l.stack, REPLY_NEW, &msg).unwrap_or(0);
}

/// Wire the broker and connection actor `i` to each other: the broker
/// gets a capability to `i` for deliveries, `i` one to the broker badged
/// with its owner number.
fn wire(i: usize) {
    if !team().is_up(0) || !team().is_up(i) {
        return;
    }
    let (b, c) = (team().cap(0), team().cap(i));
    if let Ok(to_conn) = rt::mint(c, FROM_BROKER, rights::SEND) {
        let mut msg = Message::with(tag!("owner"), [i as u64]);
        msg.caps[0] = to_conn;
        let _ = rt::send(b, NO_CAP, &msg);
    }
    if let Ok(to_broker) = rt::mint(b, OWNER | i as u64, rights::SEND) {
        let mut msg = Message::new(tag!("wire"));
        msg.caps[0] = to_broker;
        let _ = rt::send(c, NO_CAP, &msg);
    }
}

fn broker_up() {
    let b = team().cap(0);
    let m = m();
    m.init_ask = 0;
    if let Ok(me) = rt::mint(b, BROKER_MORE, rights::SEND) {
        let mut msg = Message::new(tag!("init"));
        msg.caps[0] = me;
        if let Some(data) = m.caps.data() {
            msg.caps[1] = data.0;
        }
        m.init_ask = rt::send(b, REPLY_NEW, &msg).unwrap_or(0);
    }
    if m.init_ask == 0 {
        // No data capability (or no broker mailbox): ready at once.
        wire_all_and_listen();
    }
}

/// Once the broker has loaded its durable state: wire the actors and listen.
fn wire_all_and_listen() {
    for i in 1..MEMBERS {
        wire(i);
    }
    listen();
}

/// A new connection from the stack: hand it to a free connection actor
/// (`#take`, answered when the connection ends), then route its events
/// there; the take is in the actor's mailbox ahead of any event.
fn accept(c: rt::net::Conn) {
    let m = m();
    let free = (1..=CONNS).find(|&i| !m.slots[i].busy && team().is_up(i));
    let close = |c: rt::net::Conn| {
        let _ = rt::send(c.cap, NO_CAP, &Message::new(tag!("close")));
        let _ = rt::drop_cap(c.cap);
        credit();
    };
    let Some(i) = free else {
        // Nobody free: close it at once.
        m.refused += 1;
        return close(c);
    };
    let timebase = m.start.map_or(10_000_000, |s| s.timebase);
    let mut take = Message::with(tag!("take"), [c.badge, c.ip as u64, c.port as u64, timebase]);
    take.caps[0] = c.cap;
    let Ok(t) = rt::send(team().cap(i), REPLY_NEW, &take) else { return close(c) };
    m.slots[i] = Slot { busy: true, route: 0, conn: c.cap, take: t };
    let route = rt::mint(team().cap(i), CONN_EVENTS, rights::SEND).and_then(|holder| {
        let mut msg = Message::new(tag!("route"));
        msg.caps[0] = holder;
        rt::send(c.cap, REPLY_NEW, &msg)
    });
    match route {
        Ok(b) => m.slots[i].route = b,
        Err(_) => abort(i),
    }
}

/// The connection of slot `i` could not be routed: its actor lets it go
/// (and answers `#take`), and we close it.
fn abort(i: usize) {
    let s = &mut m().slots[i];
    let _ = rt::send(team().cap(i), NO_CAP, &Message::new(tag!("abort")));
    let _ = rt::send(s.conn, NO_CAP, &Message::new(tag!("close")));
    let _ = rt::drop_cap(s.conn);
    s.conn = NO_CAP;
    credit();
}

/// One message of listener credit back.
fn credit() {
    if let Some(l) = m().listener {
        l.credit(1);
    }
}

/// The stack answered the `#route` for slot `i`.
fn routed(i: usize, d: &Delivery) {
    let m = m();
    m.slots[i].route = 0;
    if m.slots[i].take == 0 {
        // Its actor is already done with it.
        let _ = rt::drop_cap(m.slots[i].conn);
        m.slots[i] = SLOT;
        return credit();
    }
    if d.kind != kind::REPLY || d.tag != tag!("ok") {
        return abort(i);
    }
    m.accepted += 1;
    // Our copy: the actor has its own.
    let _ = rt::drop_cap(m.slots[i].conn);
    m.slots[i].conn = NO_CAP;
    credit();
}

/// The connection of slot `i` ended (its actor answered `#take`) or its
/// actor died (`#broken`): the broker forgets that owner then.
fn ended(i: usize, d: &Delivery) {
    let m = m();
    m.slots[i].take = 0;
    if m.slots[i].route == 0 {
        m.slots[i] = SLOT;
    }
    // `Ok(1)`: the actor said `#bye` to the broker itself.
    let told = d.kind == kind::REPLY && d.tag == tag!("ok") && d.data[0] == 1;
    if !told && team().is_up(0) {
        let _ = rt::send(team().cap(0), NO_CAP, &Message::with(tag!("lost"), [i as u64]));
    }
}

/// Root asks for a session for a program it is starting
/// (`protocols::amqp::Factory`): pick a free session actor, watch the
/// program, open the session with a capability to the program, and
/// answer with a SEND-only capability to the session.
fn session(d: &Delivery) {
    use rt::protocols::amqp::{Factory, FactoryReply};
    let m = m();
    let refuse = |d: &Delivery| {
        let _ = rt::respond(d.reply, FactoryReply::Error { code: rt::protocols::Code::Full });
    };
    let Ok(Some(Factory::Session { events, .. })) = Factory::decode(d, &[]) else { return refuse(d) };
    let free = (0..session::SESSIONS).find(|&k| m.seats[k].open == 0 && team().is_up(FIRST_SESSION + k));
    let (Some(k), true) = (free, m.running && team().is_up(0)) else { return refuse(d) };
    let i = FIRST_SESSION + k;
    m.sessions += 1;
    let client = CLIENT | (m.sessions & 0xff_ffff) << 8 | k as u64;
    // The events capability has GRANT: each send copies it.
    let mut open = Message::with(tag!("open"), [client]);
    open.caps[0] = events;
    let Ok(o) = rt::send(team().cap(i), REPLY_NEW, &open) else { return refuse(d) };
    let watch = rt::protocols::domain::SpawnRequest::Monitor { actor: events }.encode();
    let w = rt::send(m.caps.workers.spawn, REPLY_NEW, &watch.message).unwrap_or(0);
    m.seats[k] = Seat { open: o, client, watch: w };
    let Ok(cap) = rt::mint(team().cap(i), client, rights::SEND) else {
        let _ = rt::send(team().cap(i), NO_CAP, &Message::with(tag!("end"), [client]));
        return refuse(d);
    };
    if rt::respond(d.reply, FactoryReply::Session { session: cap }).is_err() {
        let _ = rt::drop_cap(cap);
        let _ = rt::send(team().cap(i), NO_CAP, &Message::with(tag!("end"), [client]));
    }
}

/// Session `k` ended (its actor answered `#open`) or its actor died.
fn session_ended(k: usize, d: &Delivery) {
    m().seats[k] = SEAT;
    let told = d.kind == kind::REPLY && d.tag == tag!("ok") && d.data[0] == 1;
    if !told && team().is_up(0) {
        let _ = rt::send(team().cap(0), NO_CAP, &Message::with(tag!("lost"), [(FIRST_SESSION + k) as u64]));
    }
}

fn main_handle(d: &'static Delivery) {
    let m = m();
    if exec().deliver(d) || m.caps.take(d) {
        return;
    }
    if d.badge == rt::protocols::program::PROVIDER && d.is_request() {
        return session(d);
    }
    if m.start.is_none() {
        if let Some(Ok(s)) = Started::from(d).map(Started::keep) {
            m.start = Some(s);
            let _ = exec().spawn(begin());
        }
        return;
    }
    if !m.running {
        return;
    }
    if let Some(r) = accepted(d) {
        match r {
            Ok(c) => accept(c),
            Err(_) => credit(),
        }
        return;
    }
    // An event of a connection not yet routed: not ours to read (the
    // stack holds them back while we have no credit); give the credit back.
    if d.badge == protocols_listen_events() && event_of(d).is_some() {
        credit();
        return;
    }
    if d.badge != 0 && d.badge == m.alarm {
        for i in 1..=CONNS {
            if m.slots[i].take != 0 && team().is_up(i) {
                let _ = rt::send(team().cap(i), NO_CAP, &Message::new(tag!("tick")));
            }
        }
        arm();
        return;
    }
    if d.badge != 0 && d.badge == m.listen_ask {
        if d.kind != kind::REPLY || d.tag != tag!("ok") {
            return fail("could not listen on tcp port 5672");
        }
        say(format_args!("amqpd: listening on tcp port {}\r\n", PORT));
        return;
    }
    if d.badge != 0 && d.badge == m.init_ask {
        m.init_ask = 0;
        if d.kind != kind::REPLY || d.tag != tag!("ok") {
            return fail("could not recover the broker state");
        }
        return wire_all_and_listen();
    }
    if d.badge != 0 {
        if let Some(i) = (1..=CONNS).find(|&i| m.slots[i].route == d.badge) {
            return routed(i, d);
        }
        if let Some(i) = (1..=CONNS).find(|&i| m.slots[i].take == d.badge) {
            return ended(i, d);
        }
        if let Some(k) = (0..session::SESSIONS).find(|&k| m.seats[k].open == d.badge) {
            return session_ended(k, d);
        }
        if let Some(k) = (0..session::SESSIONS).find(|&k| m.seats[k].watch == d.badge) {
            // The program died: end its session.
            m.seats[k].watch = 0;
            let _ = rt::send(team().cap(FIRST_SESSION + k), NO_CAP, &Message::with(tag!("end"), [m.seats[k].client]));
            return;
        }
    }
    match team().handle(d) {
        Event::None => {}
        Event::Up(0) => broker_up(),
        Event::Up(i) => wire(i),
        Event::Down { member: 0, .. } => {
            // Everything the broker knew is gone: so are the connections
            // and the sessions.
            m.init_ask = 0;
            for i in 1..MEMBERS {
                team().kill(i);
            }
        }
        Event::Down { .. } => {}
        Event::GaveUp { .. } => fail("the broker or its connections keep dying"),
    }
}

fn protocols_listen_events() -> u64 {
    rt::protocols::program::LISTEN_EVENTS
}

fn handle(state: usize, d: &'static Delivery) {
    match state {
        0 => main_handle(d),
        1 => broker::handle(d),
        s if s - 1 <= CONNS => conn::handle(s - 1, d),
        s => session::handle(s - 1 - FIRST_SESSION, d),
    }
}

// What it needs from the root actor: actors of its own, the timer, its
// data directory (the users file) and the right to listen on its port;
// and it provides the `amqp` service to programs.
rt::manifest!(workers, timer, data, listen(5672), provide("amqp"));
rt::entry!(_start, handle);
