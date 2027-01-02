//! The first user image (milestone 5b): the root actor, an in-domain echo
//! server, and a victim that the kernel loads into a second domain.
//!
//! The root actor walks through the capability rules step by step and
//! reports `#done(ok, step)` to the kernel's test reporter.
#![no_std]
#![no_main]

use rt::abi::{rights, tag, window, BrokenReason, CapSlot, Delivery, Error, Message, NO_CAP, PAYLOAD_MAX, REPLY_NEW};
use rt::println;

mod boot;
mod checkpoint;
mod proxies;
mod revoke;
mod run;
mod entropy;
mod gui;
mod keys;
mod link;
mod relay;
mod sessions;
mod supervise;
mod unref;
mod users;
mod wall;

// The image header the kernel reads: handler entries by role, then state
// pointers, then the end of the image's memory.
core::arch::global_asm!(
    r#"
    .section .header, "a"
    .balign 8
    .ascii "STAGEIMG"
    .dword root_main, victim_main, echo_main, bench_main, pong_main, spinner_main
    .dword burner_main, producer_main, consumer_main, banker_main, proxy_demo_main, flooder_main
    .dword bufpeer_main, bench_caretaker_main, revoke_demo_main, supervise_demo_main
    .dword unref_demo_main, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0
    .dword 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, BENCH_CARE, 0, 0
    .dword 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0
    .dword __image_end
"#
);

/// Slots the kernel fills in the root domain before `#start`.
const TIMER: CapSlot = CapSlot(0);
const REPORT: CapSlot = CapSlot(1);
const BLACKHOLE: CapSlot = CapSlot(2);
const VICTIM: CapSlot = CapSlot(3);
const ECHO: CapSlot = CapSlot(4);
/// The root actor itself (to try forging a reply to its own ask).
const SELF: CapSlot = CapSlot(5);
/// A second victim: it keeps a reply capability, then faults.
const HOLDER: CapSlot = CapSlot(6);
/// For the buffer steps: the memory actor, the root domain (MAP), a peer
/// in the victim's domain, and a kernel probe that says whether an
/// address is mapped in the root domain right now.
const MEMORY: CapSlot = CapSlot(7);
const MY_DOMAIN: CapSlot = CapSlot(8);
const PEER: CapSlot = CapSlot(9);
const PROBE: CapSlot = CapSlot(10);
const DOMAIN_STATS: CapSlot = CapSlot(11);
const BUF_PAGES: u64 = ring::PAGES as u64;
static mut BUF: CapSlot = NO_CAP;
static mut BUF_VA: usize = 0;
static mut RING_SUM: u64 = 0;

static mut STEP: u64 = 0;
static mut EXPECT: u64 = 0;
/// Set when the forged `#now` arrives marked as a request.
static mut FORGED_SEEN: bool = false;

fn report(ok: bool, step: u64) {
    let _ = rt::send(REPORT, NO_CAP, &Message::with(tag!("done"), [ok as u64, step]));
}

fn check(cond: bool, what: &str) -> Result<(), ()> {
    if cond {
        println!("root: ok   {}", what);
        Ok(())
    } else {
        println!("root: FAIL {}", what);
        Err(())
    }
}

/// Ask `target` with a fresh reply capability; remember its badge.
fn ask(target: CapSlot, m: &Message) -> Result<(), ()> {
    match rt::send(target, REPLY_NEW, m) {
        Ok(badge) => {
            unsafe { EXPECT = badge };
            Ok(())
        }
        Err(e) => {
            println!("root: FAIL send: {:?}", e);
            Err(())
        }
    }
}

fn start() -> Result<(), ()> {
    println!("root: hello from U-mode");
    let m = Message::new(tag!("x"));
    check(rt::send(CapSlot(999), NO_CAP, &m) == Err(Error::BadCap), "forged slot 999 gives BadCap")?;
    check(rt::send(window(0), NO_CAP, &m) == Err(Error::BadCap), "empty window slot gives BadCap")?;
    let mut bad = m;
    bad.caps[0] = CapSlot(77);
    check(rt::send(REPORT, NO_CAP, &bad) == Err(Error::BadCap), "forged transferred cap gives BadCap")?;
    check(rt::debug_raw(0xFFFF_FFC0_8000_0000, 16) == Err(Error::BadAddr), "kernel pointer gives BadAddr")?;
    check(rt::debug_raw(0x2000_0000, 16) == Err(Error::BadAddr), "unmapped pointer gives BadAddr")?;

    let m = rt::mint(REPORT, 7, rights::SEND).map_err(|_| ())?;
    check(rt::mint(m, 8, rights::SEND) == Err(Error::BadCap), "re-badging a badged cap gives BadCap")?;
    check(rt::mint(m, 0, rights::SEND | rights::GRANT) == Err(Error::BadCap), "minting more rights gives BadCap")?;
    let mut g = Message::new(tag!("x"));
    g.caps[0] = m;
    check(rt::send(REPORT, NO_CAP, &g).is_ok(), "a cap without GRANT can be handed over")?;
    check(rt::drop_cap(m) == Err(Error::BadCap), "handing over a cap without GRANT moves it: the slot is empty")?;
    let m = rt::mint(REPORT, 9, rights::SEND).map_err(|_| ())?;
    check(rt::drop_cap(m).is_ok() && rt::drop_cap(m) == Err(Error::BadCap), "drop, then the slot is empty")?;

    ask(TIMER, &Message::new(tag!("now")))?;
    // Try to forge the timer's answer: a capability to ourselves minted
    // with the pending ask's badge. The kernel marks it as a request, so
    // it can never be taken for the reply (design review 2, change I).
    let forged = rt::mint(SELF, unsafe { EXPECT }, rights::SEND).map_err(|_| ())?;
    rt::send(forged, NO_CAP, &Message::with(tag!("now"), [0xbad])).map_err(|_| ())?;
    Ok(())
}

fn advance(step: u64, d: &Delivery) -> Result<(), ()> {
    let expect = unsafe { EXPECT };
    let matches = |t: u64| d.tag == t && d.is_reply(expect);
    match step {
        0 if d.tag == tag!("start") => start(),
        1 if matches(tag!("now")) => {
            println!("root: ok   #now = {} through a reply capability", d.data[0]);
            ask(BLACKHOLE, &Message::new(tag!("ignore")))
        }
        2 if matches(tag!("broken")) => {
            check(d.data[0] == BrokenReason::Dropped as u64, "dropped request gives #broken(Dropped)")?;
            ask(ECHO, &Message::with(tag!("ping"), [41]))
        }
        3 if matches(tag!("pong")) => {
            check(d.data[0] == 42, "in-domain echo kept the reply cap and answered")?;
            let mut m = Message::new(tag!("forward"));
            m.caps[0] = TIMER;
            ask(ECHO, &m)
        }
        4 if matches(tag!("now")) => {
            println!("root: ok   echo passed our reply cap on to the timer it was granted");
            ask(VICTIM, &Message::new(tag!("crash")))
        }
        5 if matches(tag!("broken")) => {
            check(d.data[0] == BrokenReason::HolderDead as u64, "server fault gives #broken(HolderDead)")?;
            let dead = rt::send(VICTIM, NO_CAP, &Message::new(tag!("crash"))) == Err(Error::Dead);
            check(dead, "the faulted actor is Dead")?;
            check(unsafe { FORGED_SEEN }, "a message with a pending ask's badge arrives as a request, not as the reply")?;
            // The holder keeps our reply capability in its table, then
            // faults in a later handler.
            ask(HOLDER, &Message::new(tag!("hold")))?;
            rt::send(HOLDER, NO_CAP, &Message::new(tag!("crash"))).map_err(|_| ())?;
            Ok(())
        }
        6 if matches(tag!("broken")) => {
            check(d.data[0] == BrokenReason::HolderDead as u64, "a kept reply cap breaks with #broken(HolderDead) when its holder dies")?;
            // Buffers (design review 2, change K).
            let mut m = Message::with(tag!("alloc_buf"), [BUF_PAGES]);
            m.caps[0] = MY_DOMAIN;
            ask(MEMORY, &m)
        }
        7 if matches(tag!("buf")) => {
            let va = d.data[0] as usize;
            check(d.cap_addr[0] == va as u64 && d.cap_pages[0] == BUF_PAGES as u32, "#alloc_buf gives a buffer capability and its address")?;
            let b = rt::keep(d.caps[0]).map_err(|_| ())?;
            unsafe { (BUF, BUF_VA) = (b, va) };
            // SAFETY: the buffer is mapped writable in this domain.
            let bytes = unsafe { core::slice::from_raw_parts_mut(va as *mut u8, BUF_PAGES as usize * 4096) };
            for (i, x) in bytes.iter_mut().enumerate() {
                *x = i as u8;
            }
            // Hand it to the peer in the other domain; it moves.
            let mut m = Message::new(tag!("hold"));
            m.caps[0] = b;
            rt::send(PEER, NO_CAP, &m).map_err(|_| ())?;
            ask(PROBE, &Message::with(tag!("mapped"), [va as u64]))
        }
        8 if matches(tag!("mapped")) => {
            check(d.data[0] == 0, "a buffer sent away is unmapped from the sender")?;
            ask(PEER, &Message::new(tag!("give")))
        }
        9 if matches(tag!("sum")) => {
            let n = BUF_PAGES as u64 * 4096;
            let want = (0..n).map(|i| i & 0xff).sum::<u64>();
            check(d.data[0] == want && d.data[1] == unsafe { BUF_VA } as u64, "the peer read every byte at the same address")?;
            let b = rt::keep(d.caps[0]).map_err(|_| ())?;
            unsafe { BUF = b };
            // SAFETY: mapped again, now that it came back.
            let first = unsafe { (BUF_VA as *const u8).read_volatile() };
            check(first == 0xAB, "the buffer came back with the peer's write")?;
            let mut m = Message::with(tag!("share"), [0]);
            m.caps[0] = b;
            ask(MEMORY, &m)
        }
        10 if matches(tag!("buf")) => {
            let b = rt::keep(d.caps[0]).map_err(|_| ())?;
            unsafe { BUF = b };
            check(d.cap_addr[1] == unsafe { BUF_VA } as u64, "#share gives a second, read-only capability")?;
            let mut m = Message::new(tag!("peek"));
            m.caps[0] = d.caps[1];
            ask(PEER, &m)
        }
        11 if matches(tag!("peeked")) => {
            // SAFETY: still mapped here, because we kept the original.
            let first = unsafe { (BUF_VA as *const u8).read_volatile() };
            check(d.data[0] == 0xAB && first == 0xAB, "both domains see the shared buffer")?;
            // Share it writable again for a zero-copy ring between domains.
            let mut m = Message::with(tag!("share"), [rights::WRITE as u64]);
            m.caps[0] = unsafe { BUF };
            ask(MEMORY, &m)
        }
        12 if matches(tag!("buf")) => {
            let b = rt::keep(d.caps[0]).map_err(|_| ())?;
            let copy = rt::keep(d.caps[1]).map_err(|_| ())?;
            unsafe { BUF = b };
            check(d.cap_addr[0] == unsafe { BUF_VA } as u64 && d.cap_addr[1] == unsafe { BUF_VA } as u64, "#share(WRITE) maps the same buffer writable")?;
            // The buffer was filled with a byte pattern earlier: clear the
            // ring header page before initialising the shared ring.
            let header = unsafe { core::slice::from_raw_parts_mut(unsafe { BUF_VA } as *mut u8, 4096) };
            header.fill(0);
            let mut data = [0u8; 128];
            for (i, x) in data.iter_mut().enumerate() {
                *x = (i * 3) as u8;
            }
            let ring = unsafe { ring::Ring::at(unsafe { BUF_VA }) };
            check(ring.producer().push(&data), "the producer put a slot in the shared ring")?;
            unsafe { RING_SUM = data.iter().map(|&x| x as u64).sum() };
            let mut m = Message::new(tag!("ring"));
            m.caps[0] = copy;
            ask(PEER, &m)
        }
        13 if matches(tag!("ringed")) => {
            check(d.data[0] == unsafe { RING_SUM } && d.data[1] == 128, "the other domain read the slot directly from the shared ring")?;
            let ring = unsafe { ring::Ring::at(unsafe { BUF_VA }) };
            check(ring.consumer().peek().is_none(), "the consumer advanced the shared ring head")?;
            ask(PEER, &Message::new(tag!("unring")))
        }
        14 if matches(tag!("unringed")) => {
            let mut m = Message::new(tag!("bufstats"));
            m.caps[0] = DOMAIN_STATS;
            ask(MEMORY, &m)
        }
        15 if matches(tag!("bufstats")) => {
            check(d.data[0] == BUF_PAGES && d.data[1] == BUF_PAGES, "#bufstats counts owned and mapped buffer pages")?;
            let mut m = Message::new(tag!("free"));
            m.caps[0] = unsafe { BUF };
            ask(MEMORY, &m)
        }
        16 if matches(tag!("ok")) => {
            ask(PROBE, &Message::with(tag!("mapped"), [unsafe { BUF_VA } as u64]))
        }
        17 if matches(tag!("mapped")) => {
            check(d.data[0] == 0, "#free unmaps it")?;
            report(true, step);
            Ok(())
        }
        _ => {
            println!("root: FAIL unexpected message {:#x} badge {} at step {}", d.tag, d.badge, step);
            Err(())
        }
    }
}

/// In the victim's domain: holds a buffer it is sent (`#hold`), sums its
/// bytes and sends it back with a write of its own (`#give`), and reads
/// the first byte of a shared one (`#peek`).
static mut HELD: CapSlot = NO_CAP;
static mut HELD_VA: u64 = 0;
static mut RING_BUF: CapSlot = NO_CAP;
fn bufpeer(_state: usize, d: &Delivery) {
    if d.tag == tag!("hold") {
        unsafe { (HELD, HELD_VA) = (rt::keep(d.caps[0]).expect("keep"), d.cap_addr[0]) };
        return;
    }
    if d.tag == tag!("unring") {
        let c = unsafe { core::mem::replace(&mut *core::ptr::addr_of_mut!(RING_BUF), NO_CAP) };
        let _ = rt::drop_cap(c);
        let _ = rt::send(d.reply, NO_CAP, &Message::new(tag!("unringed")));
        return;
    }
    if d.tag == tag!("ring") {
        let cap = rt::keep(d.caps[0]).expect("keep ring");
        let va = d.cap_addr[0] as usize;
        unsafe { *core::ptr::addr_of_mut!(RING_BUF) = cap };
        let ring = unsafe { ring::Ring::at(va) };
        let consumer = ring.consumer();
        let Some(slot) = consumer.peek() else {
            let _ = rt::send(d.reply, NO_CAP, &Message::with(tag!("ringed"), [0, 0]));
            return;
        };
        let bytes = unsafe { consumer.bytes(slot) };
        let sum = bytes.iter().map(|&x| x as u64).sum::<u64>();
        let len = bytes.len() as u64;
        consumer.advance();
        let _ = rt::send(d.reply, NO_CAP, &Message::with(tag!("ringed"), [sum, len]));
        return;
    }
    let k = d.reply;
    if d.tag == tag!("give") {
        let (b, va) = unsafe { (HELD, HELD_VA) };
        // SAFETY: mapped in this domain while we hold the capability.
        let bytes = unsafe { core::slice::from_raw_parts_mut(va as *mut u8, BUF_PAGES as usize * 4096) };
        let sum = bytes.iter().map(|&x| x as u64).sum::<u64>();
        bytes[0] = 0xAB;
        let mut m = Message::with(tag!("sum"), [sum, va]);
        m.caps[0] = b;
        let _ = rt::send(k, NO_CAP, &m);
    } else if d.tag == tag!("peek") {
        // SAFETY: mapped while the capability sits in our receive window.
        let first = unsafe { (d.cap_addr[0] as *const u8).read_volatile() };
        let _ = rt::send(k, NO_CAP, &Message::with(tag!("peeked"), [first as u64]));
    }
}

fn root(_state: usize, d: &'static Delivery) {
    if d.tag == tag!("boot") || boot::active() {
        return boot::handle(d);
    }
    if d.tag == tag!("now") && d.data[0] == 0xbad {
        // The forgery: same tag and badge as the reply we wait for.
        unsafe { FORGED_SEEN = d.is_request() && d.badge != 0 };
        return;
    }
    let step = unsafe { STEP };
    match advance(step, d) {
        Ok(()) => unsafe { STEP = step + 1 },
        Err(()) => {
            report(false, step);
            unsafe { STEP = 99 };
        }
    }
}

/// In the root's domain: `#ping(n)` keeps the reply capability in a slot
/// and answers through it; `#forward` passes the caller's reply capability
/// on to the capability it was granted.
fn echo(_state: usize, d: &Delivery) {
    if d.tag == tag!("ping") {
        let k = rt::keep(d.reply).expect("keep");
        rt::send(k, NO_CAP, &Message::with(tag!("pong"), [d.data[0] + 1])).expect("reply");
    } else if d.tag == tag!("forward") {
        let e = rt::send_done(d.caps[0], d.reply, &Message::new(tag!("now")));
        panic!("forward failed: {:?}", e);
    }
}

/// Loaded into a separate domain. `#crash` touches an unmapped address.
fn victim(_state: usize, d: &Delivery) {
    if d.tag == tag!("hold") {
        // Keep the continuation in the domain's table and never answer.
        let _ = rt::keep(d.reply);
    } else if d.tag == tag!("crash") {
        println!("victim: touching an unmapped address");
        rt::crash();
    }
}

/// Round-trip benchmark client (milestone 5d). `#start(n, slot)`: ask the
/// server in `slot` `n` times, one at a time, then report `#done(n)` to the
/// reporter in slot 0. The kernel times the whole run.
static mut BENCH_LEFT: u64 = 0;
static mut BENCH_TARGET: CapSlot = NO_CAP;

fn bench(_state: usize, d: &Delivery) {
    const REPORTER: CapSlot = CapSlot(0);
    unsafe {
        if d.tag == tag!("start") {
            BENCH_LEFT = d.data[0];
            BENCH_TARGET = CapSlot(d.data[1] as u32);
        } else if d.tag == tag!("pong") {
            BENCH_LEFT -= 1;
        } else {
            return;
        }
        if BENCH_LEFT == 0 {
            let _ = rt::send_done(REPORTER, NO_CAP, &Message::with(tag!("done"), [1]));
        } else {
            let _ = rt::send_done(BENCH_TARGET, REPLY_NEW, &Message::new(tag!("ping")));
        }
    }
}

/// Direction 10: a caretaker in front of a benchmark server, to measure
/// the extra hop. The kernel spawns it with this state and sends `#take`.
#[no_mangle]
static mut BENCH_CARE: rt::caretaker::Caretaker = rt::caretaker::Caretaker::new();
rt::caretaker_entry!(bench_caretaker_main);

/// Benchmark server: answers `#ping` through the reply capability with a
/// tail send.
fn pong(_state: usize, d: &Delivery) {
    if d.tag == tag!("ping") {
        let _ = rt::send_done(d.reply, NO_CAP, &Message::new(tag!("pong")));
    }
}

// ---- Milestone 6: banker, overrun and #writable -------------------------

/// `#spin`: never returns. The kernel ends the handler when its slice runs
/// out and kills the actor (`#down(overrun)`, banker `#fault(overrun)`).
fn spinner(_state: usize, d: &Delivery) {
    if d.tag == tag!("spin") {
        loop {
            core::hint::spin_loop();
        }
    }
}

/// `#burn(ticks)`: busy for `ticks`, then the same message to itself (slot
/// 0), so each handler stays short but the domain keeps using CPU until its
/// budget runs out.
fn burner(_state: usize, d: &Delivery) {
    const SELF: CapSlot = CapSlot(0);
    if d.tag == tag!("burn") {
        rt::spin(d.data[0]);
        let _ = rt::send_done(SELF, NO_CAP, &Message::with(tag!("burn"), [d.data[0]]));
    }
}

/// Slow consumer: `#work(ticks)` takes `ticks`; `#fin` answers `#count(n)`.
static mut CONSUMED: u64 = 0;

fn consumer(_state: usize, d: &Delivery) {
    unsafe {
        if d.tag == tag!("work") {
            rt::spin(d.data[0]);
            CONSUMED += 1;
        } else if d.tag == tag!("fin") {
            let _ = rt::send_done(d.reply, NO_CAP, &Message::with(tag!("count"), [CONSUMED]));
        }
    }
}

/// Producer: `#start(n, ticks)` sends `n` `#work(ticks)` messages to the
/// consumer (slot 0) as fast as it can. When a send fails with Full it
/// asks for `#writable` and stops until the notice comes: one wait per Full,
/// no retry loop. Then `#fin` collects the consumer's count, and
/// `#done(sent, fulls, writables, consumed)` goes to the reporter (slot 1).
struct Producer {
    sent: u64,
    /// Times a send waited for `#writable` after `Full`.
    waits: u64,
}
static mut PROD: Producer = Producer { sent: 0, waits: 0 };

/// Design review 2, change G: `#flood(n)` with caps [sink] sends `n`
/// messages with 2 KiB payloads to a sink that is not running, then answers
/// `#flooded(ok, full)`. The domain's kernel-memory quota, not the kernel
/// heap, ends the flood; the answer goes through the continuation, because
/// replies never fail.
fn flooder(_state: usize, d: &Delivery) {
    if d.tag != tag!("flood") {
        return;
    }
    let Ok(sink) = rt::keep(d.caps[0]) else { return };
    let block = [0x5au8; PAYLOAD_MAX];
    let (mut ok, mut full) = (0u64, 0u64);
    for _ in 0..d.data[0] {
        match rt::send_buf(sink, NO_CAP, &Message::new(tag!("fill")), &block) {
            Ok(_) => ok += 1,
            Err(Error::Full) => full += 1,
            Err(_) => {}
        }
    }
    let _ = rt::send(d.reply, NO_CAP, &Message::with(tag!("flooded"), [ok, full]));
}

/// The producer runs as a task on an `rt::exec` executor (design review 2,
/// change J): `send_when_ready` sends, and on `Full` waits for the
/// kernel's one-time `#writable` before sending again, with no retry loop
/// and no state machine.
static mut PEXEC: rt::exec::Executor<1, 16> = rt::exec::Executor::new();

const CONSUMER: CapSlot = CapSlot(0);

async fn produce(n: u64, ticks: u64) {
    let p = unsafe { &mut *core::ptr::addr_of_mut!(PROD) };
    let work = Message::with(tag!("work"), [ticks]);
    for _ in 0..n {
        match rt::exec::send_when_ready(CONSUMER, NO_CAP, &work, &[]).await {
            Ok(waits) => {
                p.sent += 1;
                p.waits += waits as u64;
            }
            Err(_) => return,
        }
    }
    // The consumer answers `#fin` with `#count(consumed)`.
    if let Ok(waits) = rt::exec::send_when_ready(CONSUMER, REPLY_NEW, &Message::new(tag!("fin")), &[]).await {
        p.waits += waits as u64;
    }
}

fn producer(_state: usize, d: &'static Delivery) {
    const REPORTER: CapSlot = CapSlot(1);
    let ex = unsafe { &mut *core::ptr::addr_of_mut!(PEXEC) };
    if ex.deliver(d) {
        return;
    }
    let p = unsafe { &*core::ptr::addr_of!(PROD) };
    match d.tag {
        t if t == tag!("start") => {
            let _ = ex.spawn(produce(d.data[0], d.data[1]));
        }
        t if t == tag!("count") => {
            // Every wait was one Full answered by one #writable.
            let m = Message::with(tag!("done"), [p.sent, p.waits, p.waits, d.data[0]]);
            let _ = rt::send_done(REPORTER, NO_CAP, &m);
        }
        _ => {}
    }
}

/// A banker (policy in user space). `#config(grant_ms, max_grants)`, then:
/// `#exhausted(kind, used)` with the domain cap: grant `grant_ms` more the
/// first `max_grants` times, then kill the domain. `#fault(kind, actor)`:
/// pass it on. Every decision is reported to the reporter (slot 0) as
/// `#saw(event, kind, actor, word)`; event 1 = exhausted, 2 = fault,
/// 3 = granted, 4 = killed. For an overrun `word` is how long the handler
/// ran, in microseconds.
static mut GRANT_MS: u64 = 0;
static mut MAX_GRANTS: u64 = 0;
static mut GRANTS: u64 = 0;

fn banker(_state: usize, d: &Delivery) {
    const REPORTER: CapSlot = CapSlot(0);
    const SPAWN: CapSlot = CapSlot(1);
    let saw = |event: u64, kind: u64| {
        let _ = rt::send(REPORTER, NO_CAP, &Message::with(tag!("saw"), [event, kind, d.data[1], d.data[2]]));
    };
    unsafe {
        match d.tag {
            t if t == tag!("config") => {
                GRANT_MS = d.data[0];
                MAX_GRANTS = d.data[1];
            }
            t if t == tag!("exhausted") => {
                saw(1, d.data[0]);
                let mut m = if GRANTS < MAX_GRANTS {
                    GRANTS += 1;
                    saw(3, d.data[0]);
                    Message::with(tag!("grant"), [GRANT_MS])
                } else {
                    saw(4, d.data[0]);
                    Message::new(tag!("kill"))
                };
                m.caps[0] = d.caps[0];
                let _ = rt::send(SPAWN, NO_CAP, &m);
            }
            t if t == tag!("fault") => saw(2, d.data[0]),
            _ => {}
        }
    }
}

rt::entry!(spinner_main, spinner);
rt::entry!(burner_main, burner);
rt::entry!(producer_main, producer);
rt::entry!(flooder_main, flooder);
rt::entry!(bufpeer_main, bufpeer);
rt::entry!(consumer_main, consumer);
rt::entry!(banker_main, banker);
rt::entry!(root_main, root);
rt::entry!(bench_main, bench);
rt::entry!(pong_main, pong);
rt::entry!(echo_main, echo);
rt::entry!(victim_main, victim);
