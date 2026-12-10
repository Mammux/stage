//! Direction 11: supervision and the name server, all in one domain. The
//! demo actor runs an `rt::supervisor` with two children, `a` and `b`
//! (actors in its own domain), and an `rt::nameserver`, and checks:
//!
//! 1. both children are published under their names and answer;
//! 2. a client's lookup capability cannot register, a missing name
//!    answers `#none`, and a capability from a lookup is SEND only;
//! 3. a lookup with `wait` is answered when the name is registered;
//! 4. one for one: when `a` faults, the supervisor restarts it; looking
//!    `a` up again finds the new incarnation, the old capability is
//!    `Dead`, and `b` is untouched (same incarnation, same capability);
//! 5. the restart limit (2 in 1 s) counts per time window: a third
//!    restart well after the first two is allowed;
//! 6. past the limit the supervisor gives up: `b` is stopped, both
//!    names are gone, and nothing is restarted.
//!
//! The kernel fills slots 0 SPAWN, 1 REPORT, 2 SELF, 3 DOMAIN, 4 TIMER and
//! sends `#start(timebase_hz)`; the demo answers `#done(ok, checks,
//! restarts of a, restarts of b)`.

use core::sync::atomic::{AtomicU64, Ordering::SeqCst};

use rt::abi::{down, kind, rights, tag, CapSlot, Delivery, Error, Message, NO_CAP};
use rt::exec::{ask, Executor};
use rt::nameserver::{NameServer, Names};
use rt::println;
use rt::supervisor::{Child, Event, Supervisor};

const SPAWN: CapSlot = CapSlot(0);
const REPORT: CapSlot = CapSlot(1);
const DOMAIN: CapSlot = CapSlot(3);
const TIMER: CapSlot = CapSlot(4);

const A: usize = 0;
const B: usize = 1;

static mut EXEC: Executor<3, 160> = Executor::new();
static mut SUP: Supervisor<2> = Supervisor::new(["a", "b"]);
static mut NS: NameServer = NameServer::new();
static mut NAMES: Option<Names> = None;
rt::nameserver_entry!(supervise_nameserver_main);

static mut TIMEBASE: u64 = 10_000_000;
static mut CHECKS: u64 = 0;
static mut OK: bool = true;
/// Incarnations started so far; each child is told its number.
static STARTED: AtomicU64 = AtomicU64::new(0);

fn sup() -> &'static mut Supervisor<2> {
    unsafe { &mut *core::ptr::addr_of_mut!(SUP) }
}
fn exec() -> &'static mut Executor<3, 160> {
    unsafe { &mut *core::ptr::addr_of_mut!(EXEC) }
}
fn names() -> Names {
    unsafe { NAMES }.expect("name server")
}

fn check(cond: bool, what: &str) {
    unsafe {
        CHECKS += 1;
        OK &= cond;
    }
    println!("supervise: {} {}", if cond { "ok  " } else { "FAIL" }, what);
}

/// A child: its state word is its incarnation number. `#who` answers
/// `#me(incarnation)`; `#crash` through the unbadged capability faults.
fn child(state: usize, d: &Delivery) {
    if d.tag == tag!("who") {
        let _ = rt::send(d.reply, NO_CAP, &Message::with(tag!("me"), [state as u64]));
    } else if d.tag == tag!("crash") && d.badge == 0 {
        rt::crash();
    }
}
rt::entry!(supervise_child_main, child);

/// Start child `i`: a new actor in this domain, published with a badge of
/// its own (bit 63) and GRANT, so the name server can hand out copies.
async fn start_child(i: usize) -> Result<Child, Error> {
    let n = STARTED.fetch_add(1, SeqCst) + 1;
    let mut m = Message::with(tag!("actor"), [supervise_child_main as *const () as u64, n]);
    m.caps[0] = DOMAIN;
    let d = ask(SPAWN, &m)?.await;
    if d.tag != tag!("actor") || d.kind != kind::REPLY {
        return Err(Error::Dead);
    }
    let actor = rt::keep(d.caps[0])?;
    let publish = rt::mint(actor, 1 << 63 | 0x5c_0000 | i as u64, rights::SEND | rights::GRANT)?;
    Ok(Child { actor, domain: NO_CAP, publish })
}

async fn restart(i: usize) {
    let _ = rt::supervisor::start(sup, i, start_child).await;
}

/// `#who` through `cap`: the incarnation, or `None` if it is gone.
async fn who(cap: CapSlot) -> Option<u64> {
    let d = ask(cap, &Message::new(tag!("who"))).ok()?.await;
    (d.tag == tag!("me") && d.kind == kind::REPLY).then_some(d.data[0])
}

/// Look `name` up until the capability found answers: a capability that
/// died after the name server handed it out is looked up again.
async fn find(lookup: CapSlot, name: u64) -> Option<(CapSlot, u64)> {
    for _ in 0..20 {
        let cap = rt::nameserver::lookup(lookup, name, true).await.ok()?;
        if let Some(n) = who(cap).await {
            return Some((cap, n));
        }
        let _ = rt::drop_cap(cap);
    }
    None
}

/// Make child `i` fault, through the supervisor's own capability.
fn crash(i: usize) -> bool {
    rt::send(sup().actor(i), NO_CAP, &Message::new(tag!("crash"))).is_ok()
}

async fn sleep_ms(ms: u64) {
    let ticks = ms * unsafe { TIMEBASE } / 1000;
    if let Ok(a) = ask(TIMER, &Message::with(tag!("after"), [ticks, tag!("woke"), 0, 0])) {
        a.await;
    }
}

async fn run() {
    let entry = supervise_nameserver_main as *const () as u64;
    let Ok(n) = rt::nameserver::start(SPAWN, DOMAIN, entry, core::ptr::addr_of_mut!(NS)).await else {
        return check(false, "name server started");
    };
    unsafe { NAMES = Some(n) };
    let second = unsafe { TIMEBASE };
    sup().configure(SPAWN, n.register, 2, second);
    let up = rt::supervisor::start(sup, A, start_child).await.is_ok() && rt::supervisor::start(sup, B, start_child).await.is_ok();
    let Ok(client) = n.client() else { return check(false, "a client lookup capability") };

    // 1. Published and answering.
    let (Some((a1, ia)), Some((b1, ib))) = (find(client, tag!("a")).await, find(client, tag!("b")).await) else {
        return check(false, "both children found by name");
    };
    check(up && ia == 1 && ib == 2, "the supervisor started a and b, and both are found by name");

    // 2. What a client cannot do.
    let mut m = Message::with(tag!("register"), [tag!("evil")]);
    m.caps[0] = rt::mint(b1, 0, rights::SEND).unwrap_or(NO_CAP);
    let refused = match ask(client, &m) {
        Ok(a) => {
            let d = a.await;
            d.tag == tag!("error") && d.data[0] == Error::BadCap.code() as u64
        }
        Err(_) => false,
    };
    check(refused, "a #register through a client's lookup capability is refused");
    let none = rt::nameserver::lookup(client, tag!("nobody"), false).await == Err(Error::BadCap);
    check(none, "a missing name answers #none");
    check(rt::mint(a1, 0, rights::SEND | rights::GRANT) == Err(Error::BadCap), "a capability from a lookup cannot be copied");

    // 3. A lookup that waits for its name.
    let waiting = ask(client, &Message::with(tag!("lookup"), [tag!("late"), 1]));
    let published = rt::mint(sup().actor(B), 1 << 63 | 0x5c_1a7e, rights::SEND | rights::GRANT).unwrap_or(NO_CAP);
    let _ = rt::nameserver::register(names().register, "late", published, NO_CAP);
    let _ = rt::drop_cap(published);
    let late = match waiting {
        Ok(w) => {
            let d = w.await;
            if d.tag == tag!("found") {
                rt::keep(d.caps[0]).ok()
            } else {
                None
            }
        }
        Err(_) => None,
    };
    let late_ok = match late {
        Some(c) => {
            let n = who(c).await;
            let _ = rt::drop_cap(c);
            n == Some(ib)
        }
        None => false,
    };
    check(late_ok, "a lookup with wait is answered when the name is registered");
    let _ = rt::nameserver::unregister(names().register, "late");

    // 4. One for one.
    check(crash(A), "a crashed on request");
    let found = find(client, tag!("a")).await;
    let dead = rt::send(a1, NO_CAP, &Message::new(tag!("who"))) == Err(Error::Dead);
    let b_same = who(b1).await == Some(ib);
    check(
        matches!(found, Some((_, i)) if i > ib) && dead && b_same && sup().restarts(A) == 1 && sup().restarts(B) == 0,
        "a was restarted and is found again by name; its old capability is Dead; b is untouched",
    );
    if let Some((c, _)) = found {
        let _ = rt::drop_cap(c);
    }

    // 5. The limit counts restarts per window: a second restart now, a
    // third after the window has passed.
    crash(A);
    let second_ok = find(client, tag!("a")).await.is_some();
    sleep_ms(1200).await;
    crash(A);
    let third = find(client, tag!("a")).await;
    check(second_ok && third.is_some() && !sup().gave_up() && sup().restarts(A) == 3, "restarts per window: a third restart after the window passed is allowed");

    // 6. Two more within the window: the fourth restart is allowed, the
    // fifth is one too many, and the supervisor stops b.
    crash(A);
    let fourth = find(client, tag!("a")).await.is_some();
    crash(A);
    let mut b_stopped = false;
    for _ in 0..200 {
        if who(b1).await.is_none() {
            b_stopped = true;
            break;
        }
        sleep_ms(5).await;
    }
    let gone_a = rt::nameserver::lookup(client, tag!("a"), false).await == Err(Error::BadCap);
    let gone_b = rt::nameserver::lookup(client, tag!("b"), false).await == Err(Error::BadCap);
    check(
        fourth && sup().gave_up() && b_stopped && gone_a && gone_b,
        "past the limit the supervisor gives up: b is stopped and both names are gone",
    );
    check(rt::send(b1, NO_CAP, &Message::new(tag!("who"))) == Err(Error::Dead), "b's capability is Dead after the supervisor gave up");
}

async fn demo_task() {
    run().await;
    let (ok, n) = unsafe { (OK, CHECKS) };
    let m = Message::with(tag!("done"), [ok as u64, n, sup().restarts(A), sup().restarts(B)]);
    let _ = rt::send(REPORT, NO_CAP, &m);
}

fn demo(_state: usize, d: &'static Delivery) {
    if exec().deliver(d) {
        return;
    }
    match sup().handle(d) {
        Event::Restart(i, why) => {
            println!("supervise: {} went down ({}), restarting it", sup().label(i), down::name(why));
            if exec().spawn(restart(i)).is_err() {
                check(false, "room for a restart task");
            }
        }
        Event::GaveUp(i, why) => println!("supervise: {} went down ({}) once too often: giving up", sup().label(i), down::name(why)),
        Event::None => {
            if d.tag == tag!("start") && d.kind == kind::REQUEST {
                unsafe { TIMEBASE = d.data[0] };
                if exec().spawn(demo_task()).is_err() {
                    println!("supervise: FAIL the demo task does not fit");
                }
            }
        }
    }
}
rt::entry!(supervise_demo_main, demo);
