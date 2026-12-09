//! Milestone demos. Each one is started with a `done` actor to which it
//! reports `#done(ok)`; the runner chains them and powers off at the end.
//! `cargo xtask test` boots each with `-append demo=<name>` and looks for
//! `PASS` plus a successful QEMU exit.

use abi::{tag, Message};

use crate::actor::{self, ActorId, Ctx};
use crate::arch;
use crate::kprintln;
use crate::sched::{self, Hart};

pub const ALL: &[&str] = &["hello", "pingpong", "fanout", "notify"];

/// Start the demos named in `names` (comma separated, or "all").
pub fn start(hart: &Hart, names: &'static str, timebase_hz: u64) {
    let list: alloc::vec::Vec<&'static str> =
        if names == "all" { ALL.to_vec() } else { names.split(',').filter(|s| !s.is_empty()).collect() };
    let mut next = 0usize;
    let mut failures = 0u64;
    let runner = actor::spawn(move |cx: &mut Ctx, env| {
        if env.msg.tag == tag!("done") {
            if env.msg.data[0] == 0 {
                failures += 1;
            }
        }
        if next < list.len() {
            let name = list[next];
            next += 1;
            kprintln!("--- demo {name} ---");
            if !launch(cx, name, cx.me, timebase_hz) {
                kprintln!("unknown demo {name}");
                failures += 1;
                let me = cx.me;
                let _ = cx.send(me, None, Message::new(tag!("skip")));
            }
        } else {
            let hs = sched::harts();
            for h in hs {
                kprintln!(
                    "hart {}: {} messages delivered, {} steals",
                    h.id,
                    h.delivered.load(core::sync::atomic::Ordering::Relaxed),
                    h.steals.load(core::sync::atomic::Ordering::Relaxed)
                );
            }
            if failures == 0 {
                kprintln!("PASS");
                cx.shutdown(true);
            } else {
                kprintln!("FAIL ({failures} demo(s) failed)");
                cx.shutdown(false);
            }
        }
    });
    actor::send(hart, runner, None, Message::new(tag!("start")), 0).unwrap();
}

fn launch(cx: &mut Ctx, name: &str, done: ActorId, tb: u64) -> bool {
    match name {
        "hello" => {
            kprintln!("RESULT hello: booted on {} hart(s)", sched::harts().len());
            cx.send(done, None, Message::with(tag!("done"), [1])).unwrap();
        }
        "pingpong" => pingpong(cx, done, tb),
        "fanout" => fanout(cx, done, tb),
        "notify" => notify_storm(cx, done),
        _ => return false,
    }
    true
}

/// Milestone 2: a ping-pong pair exchanges 1,000,000 messages.
fn pingpong(cx: &mut Ctx, done: ActorId, tb: u64) {
    const MESSAGES: u64 = 1_000_000;
    let pong = cx.spawn(|cx, env| {
        if env.msg.tag == tag!("ping") {
            cx.reply(&env, Message::with(tag!("pong"), [env.msg.data[0] + 1])).unwrap();
        }
    });
    let mut t0 = 0u64;
    let ping = cx.spawn(move |cx, env| {
        let me = cx.me;
        match env.msg.tag {
            t if t == tag!("start") => {
                t0 = arch::time();
                cx.send(pong, Some(me), Message::with(tag!("ping"), [0])).unwrap();
            }
            t if t == tag!("pong") => {
                let rounds = env.msg.data[0];
                if rounds * 2 < MESSAGES {
                    cx.send(pong, Some(me), Message::with(tag!("ping"), [rounds])).unwrap();
                } else {
                    let ticks = (arch::time() - t0).max(1);
                    let ms = ticks * 1000 / tb;
                    let rate = MESSAGES * tb / ticks;
                    kprintln!("RESULT pingpong: {MESSAGES} messages in {ms} ms, {rate} msg/s");
                    cx.send(done, None, Message::with(tag!("done"), [1])).unwrap();
                    cx.stop();
                    actor::kill(pong);
                }
            }
            _ => {}
        }
    });
    cx.send(ping, None, Message::new(tag!("start"))).unwrap();
}

/// Deterministic busy work for the fan-out test.
fn work(seed: u64, i: u64, iters: u32) -> u64 {
    let mut x = seed ^ (i.wrapping_mul(0x9E37_79B9_7F4A_7C15)) | 1;
    let mut acc = 0u64;
    for _ in 0..iters {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        acc = acc.wrapping_add(x);
    }
    acc
}

/// Milestone 3: fan out work to many actors across harts, fan the replies
/// back in through a join actor, and check the result is the same every round.
fn fanout(cx: &mut Ctx, done: ActorId, tb: u64) {
    const WORKERS: u64 = 32;
    const ROUNDS: u64 = 1000;
    const ITERS: u32 = 20_000;
    const SEED: u64 = 0x5747_4147_4521; // "STAGE!"

    let expected = (0..WORKERS).fold(0u64, |s, i| s.wrapping_add(work(SEED, i, ITERS)));

    let workers: alloc::vec::Vec<ActorId> = (0..WORKERS)
        .map(|_| {
            cx.spawn(|cx, env| {
                if env.msg.tag == tag!("work") {
                    let r = work(env.msg.data[0], env.msg.data[1], env.msg.data[2] as u32);
                    cx.reply(&env, Message::with(tag!("result"), [r, cx.hart_id() as u64])).unwrap();
                }
            })
        })
        .collect();

    // The driver is created first so the join actor can report to it.
    let driver_slot = alloc::sync::Arc::new(spin::Once::<ActorId>::new());
    let ds = driver_slot.clone();
    let (mut got, mut sum, mut harts_seen) = (0u64, 0u64, 0u64);
    let join = cx.spawn(move |cx, env| {
        if env.msg.tag == tag!("result") {
            sum = sum.wrapping_add(env.msg.data[0]);
            harts_seen |= 1 << env.msg.data[1];
            got += 1;
            if got == WORKERS {
                let driver = *ds.get().unwrap();
                cx.send(driver, None, Message::with(tag!("round"), [sum, harts_seen])).unwrap();
                got = 0;
                sum = 0;
                harts_seen = 0;
            }
        }
    });

    let (mut round, mut t0, mut all_harts) = (0u64, 0u64, 0u64);
    let driver = cx.spawn(move |cx, env| {
        let start_round = |cx: &mut Ctx| {
            for (i, w) in workers.iter().enumerate() {
                cx.send(*w, Some(join), Message::with(tag!("work"), [SEED, i as u64, ITERS as u64])).unwrap();
            }
        };
        match env.msg.tag {
            t if t == tag!("start") => {
                t0 = arch::time();
                start_round(cx);
            }
            t if t == tag!("round") => {
                let (sum, seen) = (env.msg.data[0], env.msg.data[1]);
                all_harts |= seen;
                if sum != expected {
                    kprintln!("RESULT fanout: round {round} gave {sum:#x}, expected {expected:#x}");
                    cx.send(done, None, Message::with(tag!("done"), [0])).unwrap();
                    cx.stop();
                    return;
                }
                round += 1;
                if round < ROUNDS {
                    start_round(cx);
                } else {
                    let ms = (arch::time() - t0) * 1000 / tb;
                    kprintln!(
                        "RESULT fanout: {ROUNDS} rounds x {WORKERS} workers identical ({expected:#x}) in {ms} ms, {} hart(s) did work",
                        all_harts.count_ones()
                    );
                    cx.send(done, None, Message::with(tag!("done"), [1])).unwrap();
                    cx.stop();
                }
            }
            _ => {}
        }
    });
    driver_slot.call_once(|| driver);
    cx.send(driver, None, Message::new(tag!("start"))).unwrap();
}

/// Change D: a notification storm from several harts. Every bit must arrive,
/// deliveries must coalesce (far fewer than raises), nothing may fail with
/// `Full`, and ordinary messages sent alongside must all arrive.
fn notify_storm(cx: &mut Ctx, done: ActorId) {
    use crate::actor::NOTIFY_TIMER;
    const PRODUCERS: u64 = 8;
    const RAISES: u64 = 20_000;
    const PING_EVERY: u64 = 1000;

    let all_bits = ((1u64 << PRODUCERS) - 1) | NOTIFY_TIMER;
    let (mut seen, mut irqs, mut timeouts, mut pings, mut fins) = (0u64, 0u64, 0u64, 0u64, 0u64);
    let target = cx.spawn(move |cx, env| {
        let me = cx.me;
        match env.msg.tag {
            t if t == tag!("irq") => {
                assert_eq!(env.msg.data[0] & NOTIFY_TIMER, 0, "timer bit delivered as #irq");
                seen |= env.msg.data[0];
                irqs += 1;
            }
            t if t == tag!("timeout") => {
                assert_eq!(env.msg.data[0], NOTIFY_TIMER);
                seen |= NOTIFY_TIMER;
                timeouts += 1;
            }
            t if t == tag!("ping") => pings += 1,
            t if t == tag!("fin") => {
                fins += 1;
                if fins == PRODUCERS {
                    // Any bit raised before a #fin is delivered before this.
                    cx.send(me, None, Message::new(tag!("check"))).unwrap();
                }
            }
            t if t == tag!("check") => {
                let raised = PRODUCERS * RAISES;
                let delivered = irqs + timeouts;
                let ok = seen == all_bits && pings == PRODUCERS * (RAISES / PING_EVERY) && delivered < raised;
                kprintln!(
                    "RESULT notify: {raised} raises from {PRODUCERS} actors -> {delivered} deliveries ({irqs} #irq, {timeouts} #timeout), {pings} pings, all bits seen: {}",
                    seen == all_bits
                );
                cx.send(done, None, Message::with(tag!("done"), [ok as u64])).unwrap();
                cx.stop();
            }
            _ => {}
        }
    });
    for p in 0..PRODUCERS {
        let bit = if p == 0 { NOTIFY_TIMER | 1 } else { 1 << p };
        let producer = cx.spawn(move |cx, env| {
            if env.msg.tag == tag!("go") {
                for i in 1..=RAISES {
                    cx.notify(target, bit).unwrap();
                    if i % PING_EVERY == 0 {
                        cx.send(target, None, Message::new(tag!("ping"))).unwrap();
                    }
                }
                cx.send(target, None, Message::new(tag!("fin"))).unwrap();
                cx.stop();
            }
        });
        cx.send(producer, None, Message::new(tag!("go"))).unwrap();
    }
}
