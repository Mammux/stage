//! The first user image (milestone 5b): the root actor, an in-domain echo
//! server, and a victim that the kernel loads into a second domain.
//!
//! The root actor walks through the capability rules step by step and
//! reports `#done(ok, step)` to the kernel's test reporter.
#![no_std]
#![no_main]

use rt::abi::{rights, tag, window, BrokenReason, CapSlot, Delivery, Error, Message, NO_CAP, REPLY_NEW};
use rt::println;

mod boot;

// The image header the kernel reads: handler entries by role, then state
// pointers, then the end of the image's memory.
core::arch::global_asm!(
    r#"
    .section .header, "a"
    .balign 8
    .ascii "STAGEIMG"
    .dword root_main, victim_main, echo_main, bench_main, pong_main, 0
    .dword 0, 0, 0, 0, 0, 0
    .dword __image_end
"#
);

/// Slots the kernel fills in the root domain before `#start`.
const TIMER: CapSlot = CapSlot(0);
const REPORT: CapSlot = CapSlot(1);
const BLACKHOLE: CapSlot = CapSlot(2);
const VICTIM: CapSlot = CapSlot(3);
const ECHO: CapSlot = CapSlot(4);

static mut STEP: u64 = 0;
static mut EXPECT: u64 = 0;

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
    check(rt::send(REPORT, NO_CAP, &g) == Err(Error::BadCap), "transfer without GRANT gives BadCap")?;
    check(rt::drop_cap(m).is_ok() && rt::drop_cap(m) == Err(Error::BadCap), "drop, then the slot is empty")?;

    ask(TIMER, &Message::new(tag!("now")))
}

fn advance(step: u64, d: &Delivery) -> Result<(), ()> {
    let expect = unsafe { EXPECT };
    let matches = |t: u64| d.tag == t && d.badge == expect;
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
            report(true, step);
            Ok(())
        }
        _ => {
            println!("root: FAIL unexpected message {:#x} badge {} at step {}", d.tag, d.badge, step);
            Err(())
        }
    }
}

fn root(_state: usize, d: &Delivery) {
    if d.tag == tag!("boot") || boot::active() {
        return boot::handle(d);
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
    if d.tag == tag!("crash") {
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

/// Benchmark server: answers `#ping` through the reply capability with a
/// tail send.
fn pong(_state: usize, d: &Delivery) {
    if d.tag == tag!("ping") {
        let _ = rt::send_done(d.reply, NO_CAP, &Message::new(tag!("pong")));
    }
}

rt::entry!(root_main, root);
rt::entry!(bench_main, bench);
rt::entry!(pong_main, pong);
rt::entry!(echo_main, echo);
rt::entry!(victim_main, victim);
