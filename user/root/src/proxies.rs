//! Milestone 8: the three proxy flavours from `rt::proxy`, all in one
//! domain with the actors they stand in front of.
//!
//! - A monitor in front of a server: three requests get their answers from
//!   the server directly, and the observer (this actor) sees three
//!   `#observed`.
//! - An intention in front of the same server lets `#add(5, 1)` through and
//!   answers `#add(500, 1)` itself with `#violation`.
//! - A serializer (a scheduler proxy with limit 1) in front of a slow server
//!   that keeps each request's continuation and answers later, telling how
//!   many requests it had open. Five requests sent at once reach it one at a
//!   time and are answered in order.
//!
//! The kernel fills slots 0 SPAWN, 1 REPORT, 2 SELF, 3 DOMAIN and sends
//! `#start`.

use rt::abi::{tag, CapSlot, Delivery, Message, NO_CAP, REPLY_NEW};
use rt::println;
use rt::proxy::{Intention, Monitor, Scheduler};

const SPAWN: CapSlot = CapSlot(0);
const REPORT: CapSlot = CapSlot(1);
const SELF: CapSlot = CapSlot(2);
const DOMAIN: CapSlot = CapSlot(3);

static mut MON: Monitor = Monitor::new();
static mut INT: Intention = Intention::new(small_add);
static mut SER: Scheduler<8> = Scheduler::new(1);

rt::proxy_entry!(proxy_monitor_main, Monitor);
rt::proxy_entry!(proxy_intention_main, Intention);
rt::proxy_entry!(proxy_serializer_main, Scheduler<8>);

/// The intention: only `#add` with a first operand below 100.
fn small_add(d: &Delivery) -> bool {
    d.tag == tag!("add") && d.data[0] < 100
}

/// A server that answers `#add(a, b)` with `#sum(a + b)` at once.
fn server(_state: usize, d: &Delivery) {
    if d.tag == tag!("add") {
        let _ = rt::send(d.reply, NO_CAP, &Message::with(tag!("sum"), [d.data[0] + d.data[1], 0]));
    }
}
rt::entry!(proxy_server_main, server);

/// A server that keeps each request open until a `#tick` it sends itself,
/// and reports how many requests it had open when it answers.
struct Slow {
    me: CapSlot,
    open: [(CapSlot, u64); 8],
    n: usize,
}
static mut SLOW: Slow = Slow { me: NO_CAP, open: [(NO_CAP, 0); 8], n: 0 };

fn slow(_state: usize, d: &Delivery) {
    let s = unsafe { &mut *core::ptr::addr_of_mut!(SLOW) };
    match d.tag {
        t if t == tag!("self") => s.me = rt::keep(d.caps[0]).unwrap_or(NO_CAP),
        t if t == tag!("add") && s.n < s.open.len() => {
            let Ok(r) = rt::keep(d.reply) else { return };
            s.open[s.n] = (r, d.data[0] + d.data[1]);
            s.n += 1;
            let _ = rt::send(s.me, NO_CAP, &Message::new(tag!("tick")));
        }
        t if t == tag!("tick") && s.n > 0 => {
            let (r, sum) = s.open[0];
            let open = s.n as u64;
            s.open.copy_within(1..s.n, 0);
            s.n -= 1;
            let _ = rt::send(r, NO_CAP, &Message::with(tag!("sum"), [sum, open]));
        }
        _ => {}
    }
}
rt::entry!(proxy_slow_main, slow);

/// Spawned in this order: server, slow server, monitor, intention,
/// serializer.
const ACTORS: usize = 5;

struct Demo {
    spawn_badges: [u64; ACTORS],
    slots: [CapSlot; ACTORS],
    spawned: usize,
    mon_badges: [u64; 3],
    sums_via_monitor: u64,
    observed: u64,
    int_ok: u64,
    int_bad: u64,
    good: bool,
    violation: bool,
    ser_badges: [u64; 5],
    ser_next: usize,
    ser_in_order: bool,
    ser_one_open: bool,
    finished: bool,
}

static mut D: Demo = Demo {
    spawn_badges: [0; ACTORS],
    slots: [NO_CAP; ACTORS],
    spawned: 0,
    mon_badges: [0; 3],
    sums_via_monitor: 0,
    observed: 0,
    int_ok: 0,
    int_bad: 0,
    good: false,
    violation: false,
    ser_badges: [0; 5],
    ser_next: 0,
    ser_in_order: true,
    ser_one_open: true,
    finished: false,
};

fn ask(target: CapSlot, m: &Message) -> u64 {
    rt::send(target, REPLY_NEW, m).unwrap_or(0)
}

fn add(a: u64, b: u64) -> Message {
    Message::with(tag!("add"), [a, b])
}

fn run_tests(d: &mut Demo) {
    let [server, slow, mon, int, ser] = d.slots;
    unsafe {
        MON.target = server;
        MON.observer = SELF;
        INT.target = server;
        SER.target = slow;
    }
    let mut m = Message::new(tag!("self"));
    m.caps[0] = slow;
    let _ = rt::send(slow, NO_CAP, &m);
    for i in 0..3 {
        d.mon_badges[i] = ask(mon, &add(i as u64, 10));
    }
    d.int_ok = ask(int, &add(5, 1));
    d.int_bad = ask(int, &add(500, 1));
    for i in 0..5 {
        d.ser_badges[i] = ask(ser, &add(i as u64, 100));
    }
}

fn finish(d: &mut Demo) {
    let done = d.sums_via_monitor == 3 && d.observed == 3 && d.good && d.violation && d.ser_next == 5;
    if !done || d.finished {
        return;
    }
    d.finished = true;
    let (max_open, held) = unsafe { (SER.max_outstanding, SER.held) };
    let ok = d.ser_in_order && d.ser_one_open && max_open == 1;
    println!("proxies: serializer held {} request(s), at most {} at the server, in order: {}", held, max_open, d.ser_in_order);
    let m = Message::with(tag!("done"), [ok as u64, d.observed, unsafe { INT.violations }, max_open as u64, held]);
    let _ = rt::send(REPORT, NO_CAP, &m);
}

fn demo(_state: usize, m: &Delivery) {
    let d = unsafe { &mut *core::ptr::addr_of_mut!(D) };
    match m.tag {
        t if t == tag!("start") => {
            let entries = [
                proxy_server_main as *const () as u64,
                proxy_slow_main as *const () as u64,
                proxy_monitor_main as *const () as u64,
                proxy_intention_main as *const () as u64,
                proxy_serializer_main as *const () as u64,
            ];
            let states = [
                0,
                0,
                core::ptr::addr_of!(MON) as u64,
                core::ptr::addr_of!(INT) as u64,
                core::ptr::addr_of!(SER) as u64,
            ];
            for i in 0..ACTORS {
                let mut s = Message::with(tag!("actor"), [entries[i], states[i]]);
                s.caps[0] = DOMAIN;
                d.spawn_badges[i] = ask(SPAWN, &s);
            }
        }
        t if t == tag!("actor") => {
            let Some(i) = d.spawn_badges.iter().position(|&b| m.is_reply(b)) else { return };
            d.slots[i] = rt::keep(m.caps[0]).unwrap_or(NO_CAP);
            d.spawned += 1;
            if d.spawned == ACTORS {
                run_tests(d);
            }
        }
        t if t == tag!("observed") => {
            if m.data[1] == tag!("add") {
                d.observed += 1;
            }
        }
        t if t == tag!("sum") => {
            if let Some(i) = d.mon_badges.iter().position(|&b| m.is_reply(b)) {
                d.sums_via_monitor += (m.data[0] == i as u64 + 10) as u64;
            } else if m.is_reply(d.int_ok) {
                d.good = m.data[0] == 6;
            } else if let Some(i) = d.ser_badges.iter().position(|&b| m.is_reply(b)) {
                d.ser_in_order &= i == d.ser_next && m.data[0] == i as u64 + 100;
                d.ser_one_open &= m.data[1] == 1;
                d.ser_next += 1;
            }
        }
        t if t == tag!("violation") && m.is_reply(d.int_bad) => d.violation = true,
        _ => {}
    }
    finish(d);
}
rt::entry!(proxy_demo_main, demo);
