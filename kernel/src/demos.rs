//! Milestone demos. Each one is started with a `done` actor to which it
//! reports `#done(ok)`; the runner chains them and powers off at the end.
//! `cargo xtask test` boots each with `-append demo=<name>` and looks for
//! `PASS` plus a successful QEMU exit.

use abi::{tag, Message};

use crate::actor::{self, ActorId, Ctx};
use crate::arch;
use crate::kprintln;
use crate::sched::{self, Hart};

/// `echo`, `shell` and `net` are left out of `all` because they wait for keyboard input.
pub const ALL: &[&str] = &["hello", "pingpong", "fanout", "notify", "timer", "paging", "user", "bench", "banker", "proxy", "revoke", "supervise", "reclaim", "unref"];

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
                    "hart {}: {} messages delivered, {} steals, {} envelope nodes allocated, {} ticks",
                    h.id,
                    h.delivered.load(core::sync::atomic::Ordering::Relaxed),
                    h.steals.load(core::sync::atomic::Ordering::Relaxed),
                    sched::pools()[h.id].created(),
                    h.ticks.load(core::sync::atomic::Ordering::Relaxed)
                );
            }
            // Interrupts must become notification bits or reserved envelopes:
            // no heap allocation may happen inside the trap handler, ever.
            let trap_allocs: u64 = hs.iter().map(|h| h.trap_allocs.load(core::sync::atomic::Ordering::Relaxed)).sum();
            if trap_allocs != 0 {
                kprintln!("{trap_allocs} heap allocation(s) inside the trap handler");
                failures += 1;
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
    actor::post(hart, runner, Message::new(tag!("start"))).unwrap();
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
        "timer" => timer_demo(cx, done),
        "echo" => echo(cx, done),
        "user" => user_demo(cx, done),
        "shell" | "net" | "telnet" | "ssh" | "link" | "users" => shell_demo(cx, done, tb, 0),
        "sessions" => shell_demo(cx, done, tb, 4),
        "entropy" => shell_demo(cx, done, tb, 16),
        "keys" => shell_demo(cx, done, tb, 32),
        // The GUI design's demos: the normal boot with a GPU, and a test.
        "gpu" => shell_demo(cx, done, tb, abi::boot::GPU_TEST),
        "windows" => shell_demo(cx, done, tb, abi::boot::WINDOWS_TEST),
        "input" => shell_demo(cx, done, tb, abi::boot::INPUT_TEST),
        "term" => shell_demo(cx, done, tb, abi::boot::TERM_TEST),
        "winrevoke" => shell_demo(cx, done, tb, abi::boot::WINREVOKE_TEST),
        "winrestart" => shell_demo(cx, done, tb, abi::boot::WINRESTART_TEST),
        "embed" => shell_demo(cx, done, tb, abi::boot::EMBED_TEST),
        "clock" => shell_demo(cx, done, tb, abi::boot::CLOCK_TEST),
        "monitor" => shell_demo(cx, done, tb, abi::boot::MONITOR_TEST),
        "ui" => shell_demo(cx, done, tb, abi::boot::UI_TEST),
        "drawlist" => shell_demo(cx, done, tb, abi::boot::DRAWLIST_TEST),
        "checkpoint" => shell_demo(cx, done, tb, abi::boot::CHECKPOINT_TEST),
        "rwindow" => shell_demo(cx, done, tb, abi::boot::RWINDOW_TEST),
        "bench" => bench_demo(cx, done, tb),
        "banker" => banker_demo(cx, done, tb),
        "schedule" => schedule_demo(cx, done, tb),
        "proxy" => proxy_demo(cx, done),
        "revoke" => revoke_demo(cx, done),
        "supervise" => supervise_demo(cx, done, tb),
        "reclaim" => reclaim_demo(cx, done),
        "unref" => unref_demo(cx, done),
        "paging" => {
            let ok = paging_demo(cx);
            cx.send(done, None, Message::with(tag!("done"), [ok as u64])).unwrap();
        }
        _ => return false,
    }
    true
}

/// Milestone 2: a ping-pong pair exchanges 1,000,000 messages.
fn pingpong(cx: &mut Ctx, done: ActorId, tb: u64) {
    const MESSAGES: u64 = 1_000_000;
    let pong = cx.spawn(|cx, mut env| {
        if env.msg.tag == tag!("ping") {
            let n = env.msg.data[0] + 1;
            cx.reply(&mut env, Message::with(tag!("pong"), [n])).unwrap();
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
                    actor::kill(pong, abi::down::STOPPED);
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
            cx.spawn(|cx, mut env| {
                if env.msg.tag == tag!("work") {
                    let r = work(env.msg.data[0], env.msg.data[1], env.msg.data[2] as u32);
                    cx.reply(&mut env, Message::with(tag!("result"), [r, cx.hart_id() as u64])).unwrap();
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
    const PRODUCERS: u64 = 8;
    const RAISES: u64 = 20_000;
    const PING_EVERY: u64 = 1000;

    // Producer p raises bit p; producer 0 also raises bit 63.
    let all_bits = ((1u64 << PRODUCERS) - 1) | 1 << 63;
    let (mut seen, mut deliveries, mut pings, mut fins) = (0u64, 0u64, 0u64, 0u64);
    let target = cx.spawn(move |cx, env| {
        let me = cx.me;
        match env.msg.tag {
            t if t == tag!("notify") => {
                assert_ne!(env.msg.data[0], 0, "#notify with no bits");
                seen |= env.msg.data[0];
                deliveries += 1;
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
                let ok = seen == all_bits && pings == PRODUCERS * (RAISES / PING_EVERY) && deliveries < raised;
                kprintln!(
                    "RESULT notify: {raised} raises from {PRODUCERS} actors -> {deliveries} #notify deliveries, {pings} pings, all bits seen: {}",
                    seen == all_bits
                );
                cx.send(done, None, Message::with(tag!("done"), [ok as u64])).unwrap();
                cx.stop();
            }
            _ => {}
        }
    });
    for p in 0..PRODUCERS {
        let bit = if p == 0 { 1 | 1 << 63 } else { 1 << p };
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

/// Milestone 4: `#after` timeouts fire on time and in deadline order, an
/// `#alarm` arrives as a notification bit, and `#now` answers.
fn timer_demo(cx: &mut Ctx, done: ActorId) {
    use crate::timer;
    const DELAYS_MS: [u64; 5] = [200, 5, 100, 20, 50];
    const ALARM_MS: u64 = 30;
    const ALARM_BIT: u64 = 3;
    const TOLERANCE_MS: u64 = 10;

    let svc = crate::SERVICES.get().unwrap();
    let timer_actor = svc.timer;
    let mut fired: alloc::vec::Vec<u64> = alloc::vec::Vec::new();
    let (mut max_late_us, mut early, mut alarm_late_us, mut alarm_seen, mut now_ok) = (0u64, false, 0u64, false, false);
    let mut t_alarm_req = 0u64;
    let demo = cx.spawn(move |cx, env| {
        let me = cx.me;
        match env.msg.tag {
            t if t == tag!("start") => {
                let now = arch::time();
                for (i, ms) in DELAYS_MS.iter().enumerate() {
                    let m = Message::with(tag!("after"), [timer::ms_to_ticks(*ms), tag!("fired"), i as u64, now]);
                    cx.send(timer_actor, Some(me), m).unwrap();
                }
                t_alarm_req = now;
                cx.send(timer_actor, Some(me), Message::with(tag!("alarm"), [timer::ms_to_ticks(ALARM_MS), ALARM_BIT])).unwrap();
                cx.send(timer_actor, Some(me), Message::new(tag!("now"))).unwrap();
            }
            t if t == tag!("now") => now_ok = env.msg.data[0] > 0,
            t if t == tag!("notify") => {
                if env.msg.data[0] & (1 << ALARM_BIT) != 0 {
                    alarm_seen = true;
                    let due = t_alarm_req + timer::ms_to_ticks(ALARM_MS);
                    let now = arch::time();
                    early |= now < due;
                    alarm_late_us = timer::ticks_to_us(now.saturating_sub(due));
                }
            }
            t if t == tag!("fired") => {
                let (i, requested) = (env.msg.data[0], env.msg.data[1]);
                let due = requested + timer::ms_to_ticks(DELAYS_MS[i as usize]);
                let now = arch::time();
                early |= now < due;
                max_late_us = max_late_us.max(timer::ticks_to_us(now.saturating_sub(due)));
                fired.push(DELAYS_MS[i as usize]);
                if fired.len() == DELAYS_MS.len() {
                    let in_order = fired.windows(2).all(|w| w[0] <= w[1]);
                    let ok = in_order && !early && alarm_seen && now_ok && max_late_us < TOLERANCE_MS * 1000 && alarm_late_us < TOLERANCE_MS * 1000;
                    kprintln!(
                        "RESULT timer: #after fired in order {:?} (in order: {in_order}), max lateness {max_late_us} us, early: {early}; #alarm bit seen: {alarm_seen}, lateness {alarm_late_us} us; #now: {now_ok}",
                        fired
                    );
                    cx.send(done, None, Message::with(tag!("done"), [ok as u64])).unwrap();
                    cx.stop();
                }
            }
            _ => {}
        }
    });
    cx.send(demo, None, Message::new(tag!("start"))).unwrap();
}

/// Milestone 4: typing into the QEMU console echoes through the console
/// actor. Ends at `q`. Also reports how many UART interrupts were claimed,
/// how many `#notify` deliveries they turned into, and how many heap
/// allocations happened inside the trap handler (must be zero).
fn echo(cx: &mut Ctx, done: ActorId) {
    use core::sync::atomic::Ordering::Relaxed;
    let Some(console) = crate::SERVICES.get().unwrap().console else {
        kprintln!("RESULT echo: no console");
        cx.send(done, None, Message::with(tag!("done"), [0])).unwrap();
        return;
    };
    let (mut bytes, mut dropped) = (0u64, 0u64);
    let e = cx.spawn(move |cx, env| {
        let me = cx.me;
        match env.msg.tag {
            t if t == tag!("start") => {
                cx.send(console, Some(me), Message::new(tag!("subscribe"))).unwrap();
            }
            t if t == tag!("subscribed") => kprintln!("echo: type something, end with q"),
            t if t == tag!("byte") => {
                let b = env.msg.data[0];
                bytes += 1;
                if b == b'\r' as u64 {
                    cx.send(console, None, Message::with(tag!("putc"), [b'\r' as u64])).unwrap();
                    cx.send(console, None, Message::with(tag!("putc"), [b'\n' as u64])).unwrap();
                } else if cx.send(console, None, Message::with(tag!("putc"), [b])).is_err() {
                    dropped += 1;
                }
                if b == b'q' as u64 {
                    // Report once the console has written everything.
                    cx.send(console, Some(me), Message::new(tag!("sync"))).unwrap();
                }
            }
            t if t == tag!("synced") => {
                {
                    let trap_allocs: u64 = sched::harts().iter().map(|h| h.trap_allocs.load(Relaxed)).sum();
                    let claimed = crate::irq::CLAIMED.load(Relaxed);
                    let notifies = crate::uart::NOTIFIES.load(Relaxed);
                    kprintln!("");
                    kprintln!(
                        "RESULT echo: {bytes} bytes echoed ({dropped} dropped), {claimed} UART interrupts claimed -> {notifies} #notify deliveries, {trap_allocs} heap allocations in the trap handler"
                    );
                    cx.send(done, None, Message::with(tag!("done"), [(trap_allocs == 0 && dropped == 0) as u64])).unwrap();
                    cx.stop();
                }
            }
            _ => {}
        }
    });
    cx.send(e, None, Message::new(tag!("start"))).unwrap();
}

/// The user image built from ../user by build.rs.
static USER_IMAGE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/root.img"));

#[repr(C, align(4096))]
struct PageAligned<T: ?Sized>(T);

/// The initial archive (console, shell, block driver and file system ELF files), page aligned
/// so its pages can be mapped into the root domain as they are.
/// The SSH host key's seed (SSH design, step 5), made by build.rs.
static SECRETS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/secrets.img"));
static ARCHIVE: &PageAligned<[u8]> = &PageAligned(*include_bytes!(concat!(env!("OUT_DIR"), "/archive.img")));

/// Milestone 5c: boot a user-mode system. The root actor gets the initial
/// archive (mapped read-only at `ARCHIVE_BASE`) and capabilities to the
/// timer, a reporter, the spawn and memory actors, the UART's IRQ line and
/// the UART's register range. Its ELF loader starts the console driver and
/// the shell in domains of their own; the shell reports `#done` on `exit`.
/// The user-mode system with the console shell. `test` adds bits to the
/// root actor's device word that make it run a test after boot: 4 the
/// session shells (SSH design, step 1), 16 the entropy actor (step 4),
/// 32 the host key keeper and the cryptography (step 5).
/// `telnet=off` at boot: root starts no telnet server (SSH design, step 3).
pub static TELNET_OFF: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
/// The keyboard layout from `keymap=` (`abi::boot::KEYMAP_SHIFT`).
pub static KEYMAP: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// The screen size from `screen=`, as `abi::boot::SCREEN_SHIFT` packs it.
pub static SCREEN: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// `screen=WIDTHxHEIGHT`: the size packed at `abi::boot::SCREEN_SHIFT`,
/// if it is one (16 to `abi::boot::SCREEN_MAX` each way).
pub fn screen_arg(arg: Option<&str>) -> Option<u64> {
    let (w, h) = arg?.split_once('x')?;
    let (w, h) = (w.parse::<u64>().ok()?, h.parse::<u64>().ok()?);
    let ok = |v: u64| (16..=abi::boot::SCREEN_MAX).contains(&v);
    (ok(w) && ok(h)).then_some((w | h << 12) << abi::boot::SCREEN_SHIFT)
}

/// `keymap=`: the layout's number, if it names one.
pub fn keymap_arg(arg: Option<&str>) -> Option<u64> {
    match arg? {
        "us" => Some(0),
        "no" => Some(1),
        _ => None,
    }
}

/// `link=listen` or `link=connect:PORT` at boot (networked messages):
/// root starts a bridge that waits for a peer on TCP port 4433, or
/// connects to the host's PORT (10.0.2.2), which the peer's QEMU forwards
/// to its port 4433. Passed on as `#boot`'s data word 4: 1 for listen,
/// 2 | PORT << 8 for connect, 0 for neither, with [`LINK_CHECKS`] added
/// for `demo=link`.
pub static LINK: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// In `#boot`'s link word: run `demo=link`'s checks (connecting end)
/// instead of only offering the peer's file system to the shell.
pub const LINK_CHECKS: u64 = 4;

/// `name=NAME` at boot: the instance's name for links, 1 to 16 bytes of
/// `a-z`, `0-9` and `-`. Root finds it in the secrets page.
pub static NAME: spin::Once<([u8; abi::layout::NAME_MAX], usize)> = spin::Once::new();

/// `linkkey=HEX` at boot: the seed of the instance's link host key, 64
/// hex digits. Root finds it in the secrets page and hands it to the key
/// keeper.
pub static LINK_KEY: spin::Once<[u8; 32]> = spin::Once::new();

pub fn key_arg(arg: Option<&str>) -> Option<[u8; 32]> {
    let a = arg?.as_bytes();
    if a.len() != 64 {
        return None;
    }
    let mut k = [0u8; 32];
    for (i, pair) in a.chunks(2).enumerate() {
        let hex = |c: u8| (c as char).to_digit(16);
        k[i] = (hex(pair[0])? * 16 + hex(pair[1])?) as u8;
    }
    Some(k)
}

/// A valid instance name, or `None`.
pub fn name_arg(arg: Option<&str>) -> Option<([u8; abi::layout::NAME_MAX], usize)> {
    let a = arg?.as_bytes();
    if a.is_empty() || a.len() > abi::layout::NAME_MAX || !a.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-') {
        return None;
    }
    let mut n = [0u8; abi::layout::NAME_MAX];
    n[..a.len()].copy_from_slice(a);
    Some((n, a.len()))
}

pub fn link_arg(arg: Option<&str>) -> u64 {
    match arg {
        Some("listen") => 1,
        Some(a) => a.strip_prefix("connect:").and_then(|p| p.parse::<u16>().ok()).map_or(0, |p| 2 | (p as u64) << 8),
        None => 0,
    }
}

fn shell_demo(cx: &mut Ctx, done: ActorId, tb: u64, test: u64) {
    let test = test | (TELNET_OFF.load(core::sync::atomic::Ordering::Relaxed) as u64) << 6 | KEYMAP.load(core::sync::atomic::Ordering::Relaxed) << abi::boot::KEYMAP_SHIFT
        | SCREEN.load(core::sync::atomic::Ordering::Relaxed);
    use crate::cap::Cap;
    use crate::domain::Domain;
    use crate::mem::{paging::PTE_R, paging::PTE_W, virt_to_phys, PAGE_SIZE};
    use crate::user;

    let svc = crate::SERVICES.get().unwrap();
    let (Some(line), Some(uart)) = (svc.uart_line, svc.uart) else {
        kprintln!("shell: no UART");
        cx.send(done, None, Message::with(tag!("done"), [0])).unwrap();
        return;
    };
    let dom = Domain::new().expect("out of memory");
    // The root domain has no kernel-memory limit (it loads every program).
    dom.kmem_left.store(i64::MAX, core::sync::atomic::Ordering::SeqCst);
    dom.kmem_quota.store(i64::MAX, core::sync::atomic::Ordering::SeqCst);
    dom.set_name(b"root");
    let h = dom.load_image(USER_IMAGE).expect("bad user image");
    let archive = &ARCHIVE.0;
    let base = virt_to_phys(archive.as_ptr() as usize);
    for i in 0..archive.len().div_ceil(PAGE_SIZE) {
        dom.map_phys(abi::layout::ARCHIVE_BASE + i * PAGE_SIZE, base + i * PAGE_SIZE, PTE_R).expect("map archive");
    }
    // One writable page with the host key's seed, for the root actor only.
    dom.alloc_page(abi::layout::SECRETS_BASE, PTE_R | PTE_W).expect("secrets page");
    dom.write_user(abi::layout::SECRETS_BASE, SECRETS).expect("secrets");
    if let Some(k) = LINK_KEY.get() {
        dom.write_user(abi::layout::SECRETS_BASE + abi::layout::SECRETS_LINK_KEY, k).expect("link key");
    }
    if let Some((name, len)) = NAME.get() {
        dom.write_user(abi::layout::SECRETS_BASE + abi::layout::SECRETS_NAME, &name[..*len]).expect("name");
    }
    let root = user::spawn(&dom, h.entries[0] as usize, h.states[0] as usize);
    let reporter = cx.spawn(move |cx, env| {
        if env.msg.tag == tag!("done") {
            let ok = env.msg.data[0] == 1;
            kprintln!("RESULT shell: user-mode shell ran {} command(s), its checks (crash isolated and reported, if run) passed: {}", env.msg.data[1], ok);
            cx.send(done, None, Message::with(tag!("done"), [ok as u64])).unwrap();
        }
    });
    {
        let mut t = dom.caps.lock();
        for id in [svc.timer, reporter, svc.spawn, svc.memory, line] {
            let _ = t.insert(Cap::Actor(crate::cap::ActorCap::new(id, abi::rights::ALL, 0)), &dom);
        }
        let _ = t.insert(Cap::Mmio { base: uart.base, len: uart.size.max(PAGE_SIZE) }, &dom);
        // Milestone 7: the root actor itself and its domain, then, with a
        // disk, the DMA right and the block device's registers and line.
        let _ = t.insert(Cap::Actor(crate::cap::ActorCap::new(root, abi::rights::ALL, 0)), &dom);
        let _ = t.insert(Cap::Domain(dom.clone(), abi::rights::DOMAIN_ALL), &dom);
        // Milestone 8: the trace service.
        let _ = t.insert(Cap::Actor(crate::cap::ActorCap::new(svc.trace.expect("trace service"), abi::rights::ALL, 0)), &dom);
        // A network card adds its registers and line after the disk's, and
        // gets the same DMA right.
        // GUI design, steps 1 and 3: then the GPU's and the input devices'.
        let [kbd, tablet] = svc.input;
        if [svc.blk, svc.net, svc.rng, svc.gpu, kbd, tablet].iter().any(Option::is_some) {
            let _ = t.insert(Cap::Dma(abi::rights::GRANT), &dom);
        }
        for (regs, line) in [svc.blk, svc.net, svc.rng, svc.gpu, kbd, tablet].into_iter().flatten() {
            let _ = t.insert(Cap::Mmio { base: regs.base, len: regs.size.max(PAGE_SIZE) }, &dom);
            let _ = t.insert(Cap::Actor(crate::cap::ActorCap::new(line, abi::rights::ALL, 0)), &dom);
        }
        // The clock app: the real-time clock's registers, after the input
        // devices', for the root actor to read the wall-clock time.
        if let Some(rtc) = svc.rtc {
            let _ = t.insert(Cap::Mmio { base: rtc.base, len: rtc.size.max(PAGE_SIZE) }, &dom);
        }
    }
    let devices = svc.blk.is_some() as u64
        | (svc.net.is_some() as u64) << 1
        | (svc.rng.is_some() as u64) << 3
        | if svc.gpu.is_some() { abi::boot::GPU } else { 0 }
        | (svc.input.iter().flatten().count() as u64) << abi::boot::INPUT_SHIFT
        | if svc.rtc.is_some() { abi::boot::RTC } else { 0 }
        | test;
    let harts = crate::sched::harts().len() as u64;
    let link = LINK.load(core::sync::atomic::Ordering::Relaxed);
    cx.send(root, None, Message::with(tag!("boot"), [archive.len() as u64, tb, devices, harts, link])).unwrap();
}

/// Milestone 8: monitor, intention and serializer proxies from `rt::proxy`
/// (see user/root/src/proxies.rs), all in one user domain.
fn proxy_demo(cx: &mut Ctx, done: ActorId) {
    use crate::cap::Cap;
    use crate::domain::Domain;
    use crate::user;

    let svc = crate::SERVICES.get().unwrap();
    let dom = Domain::new().expect("out of memory");
    let h = dom.load_image(USER_IMAGE).expect("bad user image");
    let demo = user::spawn(&dom, h.entries[10] as usize, 0);
    let reporter = cx.spawn(move |cx, env| {
        if env.msg.tag == tag!("done") {
            let d = env.msg.data;
            let ok = d[0] == 1 && d[1] == 3 && d[2] == 1;
            kprintln!(
                "RESULT proxy: monitor observed {} of 3, intention rejected {}, serializer kept {} request(s) at the server at a time and answered in order: {}",
                d[1], d[2], d[3], ok
            );
            cx.send(done, None, Message::with(tag!("done"), [ok as u64])).unwrap();
        }
    });
    {
        let mut t = dom.caps.lock();
        for id in [svc.spawn, reporter, demo] {
            let _ = t.insert(Cap::Actor(crate::cap::ActorCap::new(id, abi::rights::ALL, 0)), &dom);
        }
        let _ = t.insert(Cap::Domain(dom.clone(), abi::rights::DOMAIN_ALL), &dom);
    }
    cx.send(demo, None, Message::new(tag!("start"))).unwrap();
}

/// Direction 10: revocation through caretakers from `rt::caretaker` (see
/// user/root/src/revoke.rs), in one user domain.
fn revoke_demo(cx: &mut Ctx, done: ActorId) {
    use crate::cap::Cap;
    use crate::domain::Domain;
    use crate::user;

    let svc = crate::SERVICES.get().unwrap();
    let dom = Domain::new().expect("out of memory");
    let h = dom.load_image(USER_IMAGE).expect("bad user image");
    let demo = user::spawn(&dom, h.entries[14] as usize, 0);
    let reporter = cx.spawn(move |cx, env| {
        if env.msg.tag == tag!("done") {
            let d = env.msg.data;
            let ok = d[0] == 1 && d[1] == 18;
            kprintln!(
                "RESULT revoke: {} of 18 checks ran, all passed: {}; the server answered {} request(s), none after its caretaker was revoked",
                d[1], d[0] == 1, d[2]
            );
            cx.send(done, None, Message::with(tag!("done"), [ok as u64])).unwrap();
        }
    });
    {
        let mut t = dom.caps.lock();
        for id in [svc.spawn, reporter, demo] {
            let _ = t.insert(Cap::Actor(crate::cap::ActorCap::new(id, abi::rights::ALL, 0)), &dom);
        }
        let _ = t.insert(Cap::Domain(dom.clone(), abi::rights::DOMAIN_ALL), &dom);
    }
    cx.send(demo, None, Message::new(tag!("start"))).unwrap();
}

/// Direction 11: supervision and the name server from `rt::supervisor`
/// and `rt::nameserver` (see user/root/src/supervise.rs), in one user
/// domain.
fn supervise_demo(cx: &mut Ctx, done: ActorId, tb: u64) {
    use crate::cap::Cap;
    use crate::domain::Domain;
    use crate::user;

    const CHECKS: u64 = 10;
    let svc = crate::SERVICES.get().unwrap();
    let dom = Domain::new().expect("out of memory");
    let h = dom.load_image(USER_IMAGE).expect("bad user image");
    let demo = user::spawn(&dom, h.entries[15] as usize, 0);
    let reporter = cx.spawn(move |cx, env| {
        if env.msg.tag == tag!("done") {
            let d = env.msg.data;
            let ok = d[0] == 1 && d[1] == CHECKS && d[2] == 4 && d[3] == 0;
            kprintln!(
                "RESULT supervise: {} of {CHECKS} checks ran, all passed: {}; a was restarted {} time(s), b {} time(s), then the supervisor gave up: {ok}",
                d[1], d[0] == 1, d[2], d[3]
            );
            cx.send(done, None, Message::with(tag!("done"), [ok as u64])).unwrap();
        }
    });
    {
        let mut t = dom.caps.lock();
        for id in [svc.spawn, reporter, demo] {
            let _ = t.insert(Cap::Actor(crate::cap::ActorCap::new(id, abi::rights::ALL, 0)), &dom);
        }
        let _ = t.insert(Cap::Domain(dom.clone(), abi::rights::DOMAIN_ALL), &dom);
        let _ = t.insert(Cap::Actor(crate::cap::ActorCap::new(svc.timer, abi::rights::SEND, 0)), &dom);
    }
    cx.send(demo, None, Message::with(tag!("start"), [tb])).unwrap();
}

/// Direction 12: reclamation through reference counts and `#unreferenced`
/// (see user/root/src/unref.rs). The kernel side answers `#measure` once
/// what died has been freed, and reports.
fn unref_demo(cx: &mut Ctx, done: ActorId) {
    use crate::cap::{ActorCap, Cap, ReplyCap};
    use crate::domain::Domain;
    use crate::mem::{frame, heap_used};
    use crate::user;

    const CHECKS: u64 = 7;
    const CHURN: u64 = 100_000;
    let svc = crate::SERVICES.get().unwrap();
    let dom = Domain::new().expect("out of memory");
    let h = dom.load_image(USER_IMAGE).expect("bad user image");
    let other = Domain::new().expect("out of memory");
    other.load_image(USER_IMAGE).expect("bad user image");
    let demo = user::spawn(&dom, h.entries[16] as usize, 0);
    let notices = || actor::UNREFERENCED.load(core::sync::atomic::Ordering::SeqCst);
    let start = notices();
    // `#measure`: wait until nothing retired is left to free and the
    // number of actor slots in use has held still for a while (workers
    // dropped last may still be ending), then answer.
    let mut waiting: Option<ReplyCap> = None;
    // The last two measurements: before and after the churn.
    let mut seen = [[0u64; 5]; 2];
    let (mut last, mut still, mut turns) = (0usize, 0u32, 0u32);
    let reporter = cx.spawn(move |cx, mut env| {
        let me = cx.me;
        let t = env.msg.tag;
        if t == tag!("measure") {
            waiting = env.reply.take();
            (last, still, turns) = (actor::live(), 0, 0);
            cx.send(me, None, Message::new(tag!("settle"))).unwrap();
        } else if t == tag!("settle") {
            turns += 1;
            let live = actor::live();
            if crate::reclaim::pending() > 0 || live != last {
                (last, still) = (live, 0);
            } else {
                still += 1;
            }
            if still < 50 && turns < 200_000 {
                cx.send(me, None, Message::new(tag!("settle"))).unwrap();
            } else if let Some(k) = waiting.take() {
                let m = Message::with(tag!("measure"), [heap_used() as u64, live as u64, frame::stats().0 as u64, notices() - start]);
                seen = [seen[1], m.data];
                k.send(m, [None, None]);
            }
        } else if t == tag!("down") {
            // The demo actor ended before reporting: say why rather than
            // leave the test to time out.
            kprintln!("RESULT unref: the demo actor went down ({}) before it finished", abi::down::name(env.msg.data[0]));
            cx.send(done, None, Message::with(tag!("done"), [0])).unwrap();
        } else if t == tag!("done") {
            let d = env.msg.data;
            let ok = d[0] == 1 && d[1] == CHECKS && d[2] == CHURN;
            let [a, b] = seen;
            kprintln!(
                "RESULT unref: {} of {CHECKS} checks ran, all passed: {}; {} actors reclaimed after their last capability went ({} #unreferenced in all): {ok}",
                d[1], d[0] == 1, d[2], notices() - start
            );
            kprintln!(
                "RESULT unref: across the churn actor slots in use {} -> {}, frames {} -> {}, kernel heap {} -> {} bytes",
                a[1], b[1], a[2], b[2], a[0], b[0]
            );
            cx.send(done, None, Message::with(tag!("done"), [ok as u64])).unwrap();
        }
    });
    {
        let mut t = dom.caps.lock();
        for id in [svc.spawn, reporter, demo] {
            let _ = t.insert(Cap::Actor(ActorCap::new(id, abi::rights::ALL, 0)), &dom);
        }
        let _ = t.insert(Cap::Domain(dom.clone(), abi::rights::DOMAIN_ALL), &dom);
        let _ = t.insert(Cap::Domain(other, abi::rights::DOMAIN_ALL), &dom);
    }
    actor::monitor(demo, ReplyCap::new(reporter, 0));
    cx.send(demo, None, Message::new(tag!("start"))).unwrap();
}

/// Milestone 6: the banker, overrun and `#writable`, in five parts, each
/// with user actors from the root image and a user-mode banker.
///
/// 1. Overrun: two spinners loop forever in their handlers, one in a domain
///    with a 20 ms slice and one with 60 ms (both set explicitly, whatever
///    the boot default). The kernel ends each when its slice runs out, to
///    within a few milliseconds: `#down(overrun)` to a monitor, `#fault`
///    with the time it ran to the banker. A ping sent to a server in
///    another domain right after the spin still gets answered, and quickly.
/// 2. Budget: a burner in a domain with 30 ms of CPU keeps itself busy with
///    short handlers. Each time the budget runs out the domain is suspended
///    and the banker gets `#exhausted`; it grants 30 ms twice, then kills
///    the domain.
/// 3. Flow control: a producer sends 2000 messages to a slow consumer with
///    a mailbox bound of 16, using WANT_WRITABLE. Every Full is followed by
///    exactly one `#writable` and no retries; the consumer gets all 2000.
/// 4. Kernel memory: a flooder with 64 KiB of quota fills a suspended
///    sink's mailbox, gets `Full` and one `#exhausted(KMEM)`, and the bytes
///    come back when the sink drains.
/// 5. Cap-table growth: a domain with a small kernel-memory quota inserts
///    capabilities until its table cannot grow, gets one `#exhausted(KMEM)`,
///    and can still reuse a slot it freed without another charge.
fn banker_demo(cx: &mut Ctx, done: ActorId, tb: u64) {
    use crate::cap::{Cap, ReplyCap};
    use crate::domain::Domain;
    use crate::services::budget;
    use crate::user;
    const STORM: u64 = 2000;
    /// The two spinners' slices, in milliseconds.
    const SLICE: [u64; 2] = [20, 60];

    let svc = crate::SERVICES.get().unwrap();
    let image = |d: &alloc::sync::Arc<Domain>| d.load_image(USER_IMAGE).expect("bad user image");
    let actor_cap = |id| Cap::Actor(crate::cap::ActorCap::new(id, abi::rights::ALL, 0));
    let new_domain = || Domain::new().expect("out of memory");

    // The banker, in a domain of its own.
    let k = new_domain();
    let h = image(&k);
    let e = |i: usize| h.entries[i] as usize;
    let banker = user::spawn(&k, e(9), 0);
    // Part 1: spinner in S, a pong server in Q.
    let s = new_domain();
    image(&s);
    budget(&s, 0, 0, 0, SLICE[0], &Some(actor_cap(banker)));
    let spinner = user::spawn(&s, e(5), 0);
    let s2 = new_domain();
    image(&s2);
    budget(&s2, 0, 0, 0, SLICE[1], &Some(actor_cap(banker)));
    let spinner2 = user::spawn(&s2, e(5), 0);
    let q = new_domain();
    image(&q);
    let pong = user::spawn(&q, e(4), 0);
    // Part 2: burner in B with 30 ms of CPU.
    let b = new_domain();
    image(&b);
    budget(&b, 30, 0, 0, 0, &Some(actor_cap(banker)));
    let burner = user::spawn(&b, e(6), 0);
    let _ = b.caps.lock().insert(actor_cap(burner), &b);
    // Part 3: consumer (bound 16) in C, producer in P.
    let c = new_domain();
    image(&c);
    let consumer = user::spawn_bounded(&c, e(8), 0, 16);
    let p = new_domain();
    image(&p);
    let producer = user::spawn(&p, e(7), 0);
    // Part 4 (design review 2, change G): a flooder in F with a 64 KiB
    // kernel-memory quota, whose banker is the reporter, against a sink in
    // Z that is not running (its domain is suspended).
    const FLOOD: u64 = 200;
    const QUOTA: u64 = 64 * 1024;
    let f = new_domain();
    image(&f);
    budget(&f, 0, 0, QUOTA, 0, &None);
    let flooder = user::spawn(&f, e(11), 0);
    let z = new_domain();
    image(&z);
    let sink = user::spawn(&z, e(2), 0);
    let mut flooded = None;
    let mut kmem_notices = 0u64;
    // Part 5: cap-table growth comes out of the kernel-memory quota.
    const CAP_QUOTA: u64 = 512;
    let capdom = new_domain();
    budget(&capdom, 0, 0, CAP_QUOTA, 0, &None);
    let mut cap_res = (0u64, 0u64, false, false, 0u64);
    let mut cap_notices = 0u64;

    let mut phase = 0u32;
    let mut t_spin = 0u64;
    let mut pong_ms = None;
    let mut down = [0u64; 3]; // by monitor badge: spinner, burner, spinner2
    let mut saw = [0u64; 5]; // by event: exhausted, fault, granted, killed
    let mut fault_kind = [0u64; 2];
    let mut ran_us = [0u64; 2]; // how long each spinner ran, from #fault
    let mut ok = true;
    let ms = move |ticks: u64| ticks * 1000 / tb;
    let reporter = cx.spawn(move |cx, env| {
        let me = cx.me;
        let d = env.msg.data;
        match env.msg.tag {
            t if t == tag!("start") => {
                kprintln!("banker: part 1, an actor that never returns from its handler");
                actor::monitor(spinner, ReplyCap::new(me, 1));
                actor::monitor(spinner2, ReplyCap::new(me, 3));
                cx.send(spinner, None, Message::new(tag!("spin"))).unwrap();
                cx.send(spinner2, None, Message::new(tag!("spin"))).unwrap();
                t_spin = arch::time();
                cx.send(pong, Some(me), Message::new(tag!("ping"))).unwrap();
                phase = 1;
            }
            t if t == tag!("pong") && phase == 1 => pong_ms = Some(ms(arch::time() - t_spin)),
            t if t == tag!("down") => down[(env.badge - 1) as usize] = d[0],
            t if t == tag!("saw") => {
                saw[d[0] as usize] += 1;
                if d[0] == 2 {
                    let i = (d[2] == spinner2.index as u64) as usize;
                    fault_kind[i] = d[1];
                    ran_us[i] = d[3];
                }
            }
            t if t == tag!("done") && phase == 3 => {
                let (sent, fulls, writables, consumed) = (d[0], d[1], d[2], d[3]);
                let good = sent == STORM && consumed == STORM && fulls > 0 && fulls == writables;
                kprintln!(
                    "RESULT banker: flow control: {sent} sent, {consumed} consumed, {fulls} Full -> {writables} #writable, no retries: {good}"
                );
                ok &= good;
                kprintln!("banker: part 4, {FLOOD} messages of {} bytes from a domain with {} KiB of kernel memory", abi::PAYLOAD_MAX, QUOTA / 1024);
                z.suspend_explicit();
                *f.banker.lock() = Some(actor::ActorRef::new(me));
                let m = Message::with(tag!("flood"), [FLOOD]);
                // The answer comes through a continuation: replies never
                // fail, even from a domain whose quota is used up.
                let mut env = actor::envelope(cx.hart, m, Some(me));
                env.caps[0] = Some(actor_cap(sink));
                let _ = actor::send(cx.hart, flooder, env);
                phase = 4;
                return;
            }
            t if t == tag!("exhausted") && d[0] == abi::bank::KMEM => {
                if phase == 4 {
                    kmem_notices += 1;
                } else if phase >= 6 {
                    cap_notices += 1;
                }
            }
            t if t == tag!("flooded") && phase == 4 => {
                flooded = Some((d[0], d[1]));
                // Let the sink run: it drains, and every byte goes back.
                z.resume_explicit();
                cx.send(sink, Some(me), Message::with(tag!("ping"), [0])).unwrap();
                phase = 5;
                return;
            }
            t if t == tag!("pong") && phase == 5 => {
                let (sent, fulls) = flooded.unwrap();
                let left = f.kmem_left.load(core::sync::atomic::Ordering::SeqCst) as u64;
                // The flooder kept its sink capability: one four-slot
                // cap-table growth stays charged until the domain goes.
                let table = 4 * (core::mem::size_of::<Option<Cap>>() + core::mem::size_of::<u32>()) as u64;
                let good = sent > 0 && fulls > 0 && sent + fulls == FLOOD && kmem_notices == 1 && left == QUOTA - table;
                kprintln!(
                    "RESULT banker: kernel memory: {sent} sent, {fulls} Full, {kmem_notices} #exhausted(kmem); after the sink drained, {left} of {QUOTA} bytes back ({table} kept by the cap table): {good}"
                );
                ok &= good;
                kprintln!("banker: part 5, cap-table growth charged to a domain with {CAP_QUOTA} bytes of kernel-memory quota");
                *capdom.banker.lock() = Some(actor::ActorRef::new(me));
                let mut inserted = 0u64;
                loop {
                    if capdom.caps.lock().insert(Cap::Dma(0), &capdom).is_ok() {
                        inserted += 1;
                    } else {
                        break;
                    }
                }
                let left = capdom.kmem_left.load(core::sync::atomic::Ordering::SeqCst) as u64;
                let freed = capdom.caps.lock().take(abi::CapSlot(0)).is_some();
                let reused = capdom.caps.lock().insert(Cap::Dma(0), &capdom).is_ok();
                let left_reused = capdom.kmem_left.load(core::sync::atomic::Ordering::SeqCst) as u64;
                cap_res = (inserted, left, freed, reused, left_reused);
                cx.send(me, None, Message::new(tag!("captable"))).unwrap();
                phase = 6;
                return;
            }
            t if t == tag!("captable") && phase == 6 => {
                let (inserted, left, freed, reused, left_reused) = cap_res;
                let good = inserted > 0
                    && inserted < crate::cap::MAX_SLOTS as u64
                    && left > 0
                    && left < CAP_QUOTA
                    && freed
                    && reused
                    && left_reused == left
                    && cap_notices == 1;
                kprintln!(
                    "RESULT banker: cap table: {inserted} slots inserted until Full, {left} of {CAP_QUOTA} bytes left, freed slot reused without a charge: {good}; one #exhausted(kmem): {}",
                    cap_notices == 1
                );
                ok &= good;
                kprintln!("RESULT banker: all five parts pass: {ok}");
                cx.send(done, None, Message::with(tag!("done"), [ok as u64])).unwrap();
                phase = 7;
                return;
            }
            _ => {}
        }
        if phase == 1 && down[0] != 0 && down[2] != 0 && pong_ms.is_some() && saw[2] >= 2 {
            let over = |i: usize| down[[0, 2][i]] == abi::down::OVERRUN && fault_kind[i] == abi::bank::OVERRUN;
            // Ended at the slice, not a kernel tick (10 ms) later.
            let on_time = |i: usize| ran_us[i] >= SLICE[i] * 1000 && ran_us[i] < SLICE[i] * 1000 + 5000;
            let good = over(0) && over(1) && on_time(0) && on_time(1) && pong_ms.unwrap() < 200;
            kprintln!(
                "RESULT banker: overrun: spinners with {} and {} ms slices ended with #down(overrun) and #fault(overrun) after {} and {} us; another domain answered a ping after {} ms: {good}",
                SLICE[0], SLICE[1], ran_us[0], ran_us[1], pong_ms.unwrap()
            );
            ok &= good;
            kprintln!("banker: part 2, a domain with 30 ms of CPU and a banker that grants twice");
            actor::monitor(burner, ReplyCap::new(me, 2));
            cx.send(burner, None, Message::with(tag!("burn"), [tb / 1000])).unwrap();
            phase = 2;
        } else if phase == 2 && down[1] != 0 {
            let used = ms(b.cpu_used.load(core::sync::atomic::Ordering::Relaxed));
            let good = down[1] == abi::down::KILLED && saw[1] == 3 && saw[3] == 2 && saw[4] == 1 && used >= 90;
            kprintln!(
                "RESULT banker: budget: {} #exhausted, {} grants, {} kill; burner used {used} ms of CPU and ended with #down(killed): {good}",
                saw[1], saw[3], saw[4]
            );
            ok &= good;
            kprintln!("banker: part 3, {STORM} messages to a consumer with a mailbox bound of 16");
            cx.send(producer, None, Message::with(tag!("start"), [STORM, tb / 10_000])).unwrap();
            phase = 3;
        }
    });
    let _ = k.caps.lock().insert(actor_cap(reporter), &k);
    let _ = k.caps.lock().insert(actor_cap(svc.spawn), &k);
    let _ = p.caps.lock().insert(actor_cap(consumer), &p);
    let _ = p.caps.lock().insert(actor_cap(reporter), &p);
    cx.send(banker, None, Message::with(tag!("config"), [30, 2])).unwrap();
    cx.send(reporter, None, Message::new(tag!("start"))).unwrap();
}

/// Scheduling contexts, explicit suspend/resume and latency class: two
/// burnout domains pinned to hart 0 (the first LATENCY, the second NORMAL)
/// plus a supervisor actor that drives spawn `#context`, `#suspend` and
/// `#resume` through the real spawn requests.
fn schedule_demo(cx: &mut Ctx, done: ActorId, tb: u64) {
    use crate::cap::{ActorCap, Cap, ReplyCap};
    use crate::domain::Domain;
    use crate::user;

    let svc = crate::SERVICES.get().unwrap();
    let mk = |class: u64| {
        let d = Domain::new().expect("out of memory");
        let h = d.load_image(USER_IMAGE).expect("bad user image");
        let actor = user::spawn(&d, h.entries[6] as usize, 0);
        d.home.store(0, core::sync::atomic::Ordering::SeqCst);
        d.set_class(class);
        let _ = d.caps.lock().insert(Cap::Actor(ActorCap::new(actor, abi::rights::ALL, 0)), &d);
        (d, actor)
    };
    let (hi, hi_actor) = mk(abi::sched::NORMAL);
    let (lo, lo_actor) = mk(abi::sched::NORMAL);
    let mut phase = 0u32;
    let mut ok = true;
    let mut hi_used = 0u64;
    let mut hi_susp = 0u64;
    let mut hi_resumed = 0u64;
    let mut lo_used = 0u64;
    let reporter = cx.spawn(move |cx, env| {
        let me = cx.me;
        let send_ctx = |cx: &mut Ctx, dom: &alloc::sync::Arc<Domain>, class: u64, badge: u64| {
            let m = Message::with(tag!("context"), [class, 0]);
            let mut e = actor::envelope(cx.hart, m, None);
            e.reply = Some(ReplyCap::new(cx.me, badge));
            e.caps[0] = Some(Cap::Domain(dom.clone(), abi::rights::BANK));
            let _ = actor::send(cx.hart, svc.spawn, e);
        };
        let send_susp = |cx: &mut Ctx, dom: &alloc::sync::Arc<Domain>, resume: bool, badge: u64| {
            let m = Message::new(if resume { tag!("resume") } else { tag!("suspend") });
            let mut e = actor::envelope(cx.hart, m, None);
            e.reply = Some(ReplyCap::new(cx.me, badge));
            e.caps[0] = Some(Cap::Domain(dom.clone(), abi::rights::BANK));
            let _ = actor::send(cx.hart, svc.spawn, e);
        };
        let arm = |cx: &mut Ctx, ticks: u64, tag: u64| {
            let _ = cx.send(svc.timer, Some(me), Message::with(tag!("after"), [ticks, tag, 0, 0]));
        };
        match env.msg.tag {
            t if t == tag!("start") => {
                send_ctx(cx, &hi, abi::sched::LATENCY, 1);
                phase = 1;
            }
            t if t == tag!("ok") => match phase {
                1 => {
                    ok &= hi.class() as u64 == abi::sched::LATENCY;
                    send_ctx(cx, &lo, abi::sched::NORMAL, 2);
                    phase = 2;
                }
                2 => {
                    ok &= lo.class() as u64 == abi::sched::NORMAL;
                    let _ = cx.send(hi_actor, None, Message::with(tag!("burn"), [0]));
                    let _ = cx.send(lo_actor, None, Message::with(tag!("burn"), [0]));
                    arm(cx, tb / 50, tag!("wake1"));
                    phase = 3;
                }
                4 => {
                    hi_susp = hi.cpu_used.load(core::sync::atomic::Ordering::Relaxed);
                    arm(cx, tb / 100, tag!("wake2"));
                    phase = 5;
                }
                6 => {
                    hi_resumed = hi.cpu_used.load(core::sync::atomic::Ordering::Relaxed);
                    arm(cx, tb / 100, tag!("wake3"));
                    phase = 7;
                }
                _ => {}
            },
            t if t == tag!("wake1") && phase == 3 => {
                hi_used = hi.cpu_used.load(core::sync::atomic::Ordering::Relaxed);
                lo_used = lo.cpu_used.load(core::sync::atomic::Ordering::Relaxed);
                ok &= hi_used > tb / 200 && hi_used > lo_used * 2;
                send_susp(cx, &hi, false, 3);
                phase = 4;
            }
            t if t == tag!("wake2") && phase == 5 => {
                let now = hi.cpu_used.load(core::sync::atomic::Ordering::Relaxed);
                ok &= hi.is_suspended() && now <= hi_susp.saturating_add(tb / 1000);
                send_susp(cx, &hi, true, 4);
                phase = 6;
            }
            t if t == tag!("wake3") && phase == 7 => {
                let now = hi.cpu_used.load(core::sync::atomic::Ordering::Relaxed);
                ok &= !hi.is_suspended() && now > hi_resumed.saturating_add(tb / 1000);
                hi.destroy();
                lo.destroy();
                kprintln!(
                    "RESULT schedule: context, latency class, suspend and resume ok: {ok} (hi {hi_used} ticks, lo {lo_used}, paused {hi_susp} -> {now})"
                );
                cx.send(done, None, Message::with(tag!("done"), [ok as u64])).unwrap();
                phase = 8;
            }
            _ => {}
        }
    });
    cx.send(reporter, None, Message::new(tag!("start"))).unwrap();
}

/// Milestone 5d: ask round trips between user actors, in one domain and
/// across two. A client in domain A asks a server `ROUNDS` times, one ask
/// at a time (`send_done` with `REPLY_NEW`; the server answers with
/// `send_done` to the reply capability): first a server in its own domain,
/// then one in domain B, then the one in domain B through a caretaker in
/// its own domain (direction 10), to measure the extra hop. The kernel
/// times each run.
fn bench_demo(cx: &mut Ctx, done: ActorId, tb: u64) {
    use crate::cap::Cap;
    use crate::domain::Domain;
    use crate::user;
    const ROUNDS: u64 = 20_000;

    let a = Domain::new().expect("out of memory");
    let h = a.load_image(USER_IMAGE).expect("bad user image");
    let b = Domain::new().expect("out of memory");
    b.load_image(USER_IMAGE).expect("bad user image");
    let client = user::spawn(&a, h.entries[3] as usize, 0);
    let local = user::spawn(&a, h.entries[4] as usize, 0);
    let remote = user::spawn(&b, h.entries[4] as usize, 0);
    // Direction 10: a caretaker in the server's domain, in front of it.
    let care = user::spawn(&b, h.entries[13] as usize, h.states[13] as usize);
    let svc = crate::SERVICES.get().unwrap();
    let take = {
        let mut t = b.caps.lock();
        let mut slot = |c: Cap| t.insert(c, &b).map(|s| s.0 as u64).unwrap_or(u32::MAX as u64);
        let target = slot(Cap::Actor(crate::cap::ActorCap::new(remote, abi::rights::SEND, 0)));
        let me = slot(Cap::Actor(crate::cap::ActorCap::new(care, abi::rights::SEND | abi::rights::KILL, 0)));
        let spawn = slot(Cap::Actor(crate::cap::ActorCap::new(svc.spawn, abi::rights::SEND, 0)));
        Message::with(tag!("take"), [target, me, spawn])
    };
    actor::post(cx.hart, care, take).unwrap();

    let mut phase = 0;
    let mut t0 = 0;
    let mut us = [0u64; 3];
    let reporter = cx.spawn(move |cx, env| {
        if env.msg.tag == tag!("start") || env.msg.tag == tag!("done") {
            let now = arch::time();
            if phase > 0 {
                us[phase - 1] = (now - t0) * 1_000_000 / tb;
            }
            if phase < 3 {
                phase += 1;
                t0 = arch::time();
                // Slot 1: the in-domain server; slot 2: the other domain's;
                // slot 3: the same server through a caretaker.
                cx.send(client, None, Message::with(tag!("start"), [ROUNDS, phase as u64])).unwrap();
            } else {
                let per = |u: u64| u as f64 / ROUNDS as f64;
                kprintln!(
                    "RESULT bench: ask round trip in one domain {:.2} us, across domains {:.2} us ({} rounds each, {} ASID bits)",
                    per(us[0]),
                    per(us[1]),
                    ROUNDS,
                    crate::mem::paging::asid_bits()
                );
                kprintln!(
                    "RESULT bench: across domains through a caretaker {:.2} us, the extra hop costs {:.2} us",
                    per(us[2]),
                    per(us[2]) - per(us[1])
                );
                cx.send(done, None, Message::with(tag!("done"), [1])).unwrap();
            }
        }
    });
    {
        let mut t = a.caps.lock();
        for id in [reporter, local, remote] {
            let _ = t.insert(Cap::Actor(crate::cap::ActorCap::new(id, abi::rights::ALL, 0)), &a);
        }
        let _ = t.insert(Cap::Actor(crate::cap::ActorCap::new(care, abi::rights::SEND, abi::caretaker::FORWARD)), &a);
    }
    cx.send(reporter, None, Message::new(tag!("start"))).unwrap();
}

/// Design review 2, change H: actors and domains are reclaimed. Part 1
/// creates 100,000 actors in rounds of 1,000, more than the table's 4,096
/// slots: half are kernel actors that answer a ping and stop themselves
/// (freed after dying while running), half user actors in one domain that
/// are killed before they ever run. Kernel heap and actor slots in use must
/// come back to where they were after the first round. Part 2 destroys 20
/// domains, each with three actors and a kept continuation: every
/// continuation must break with `DomainDestroyed`, and every frame the
/// domains had (image, stacks, receive pages, page tables) must come back.
fn reclaim_demo(cx: &mut Ctx, done: ActorId) {
    use crate::cap::{Cap, ReplyCap};
    use crate::domain::Domain;
    use crate::mem::{frame, heap_used};
    use crate::user;
    const ROUNDS: u32 = 100;
    const PER_ROUND: u32 = 500; // of each kind
    const DOMAINS: u64 = 20;

    let churn = Domain::new().expect("out of memory");
    let h = churn.load_image(USER_IMAGE).expect("bad user image");
    let entry = h.entries[2] as usize;
    let state = h.states[2] as usize;
    let mut round = 0u32;
    let mut pongs = 0u32;
    let mut base = (0usize, 0usize); // heap bytes, actor slots
    let mut peak_live = 0usize;
    let mut created = 0u64;
    // Part 2.
    let mut frames_before = 0usize;
    let mut destroyed = 0u64;
    let mut broken = 0u64;
    let mut ticks = 0u32;
    let mut part1 = false;
    let driver = cx.spawn(move |cx, env| {
        let me = cx.me;
        let t = env.msg.tag;
        // Between rounds, let every hart pass a quiescent state so that
        // what died is freed, then measure.
        if t == tag!("pong") && { pongs += 1; pongs == PER_ROUND } || t == tag!("settle") {
            peak_live = peak_live.max(actor::live());
            ticks += 1;
            if crate::reclaim::pending() > 0 && ticks < 100_000 {
                cx.send(me, None, Message::new(tag!("settle"))).unwrap();
                return;
            }
        }
        if t == tag!("start") || (t == tag!("settle") || t == tag!("pong")) && pongs == PER_ROUND {
            ticks = 0;
            if round == 1 {
                base = (heap_used(), actor::live());
            }
            if round == ROUNDS {
                let (heap, live) = (heap_used(), actor::live());
                // Leaking would cost tens of megabytes; per-hart envelope pools
                // and vectors may still grow a little with more harts.
                part1 = heap <= base.0 + 64 * 1024 && live <= base.1 + 2;
                kprintln!(
                    "RESULT reclaim: {created} actors created in {ROUNDS} rounds (table has {} slots, at most {peak_live} in use); heap {} -> {} bytes, slots in use {} -> {}: {part1}",
                    actor::MAX_ACTORS, base.0, heap, base.1, live
                );
                frames_before = frame::stats().0;
                cx.send(me, None, Message::new(tag!("domain"))).unwrap();
                return;
            }
            round += 1;
            pongs = 0;
            for _ in 0..PER_ROUND {
                let a = cx.spawn(move |cx, _| {
                    let _ = cx.send(me, None, Message::new(tag!("pong")));
                    actor::kill(cx.me, abi::down::STOPPED);
                });
                cx.send(a, None, Message::new(tag!("ping"))).unwrap();
                let u = user::spawn(&churn, entry, state);
                actor::kill(u, abi::down::KILLED);
                created += 2;
            }
        } else if t == tag!("domain") {
            // Build a domain, give it actors and a kept continuation (one
            // whose asker is this driver), then destroy it.
            let d = Domain::new().expect("out of memory");
            let h = d.load_image(USER_IMAGE).expect("bad user image");
            for _ in 0..3 {
                user::spawn(&d, h.entries[2] as usize, h.states[2] as usize);
            }
            let k = ReplyCap::try_new(me, 0xD0 + destroyed, None).expect("out of memory");
            let _ = d.caps.lock().insert(Cap::Reply(k), &d);
            // The domain holds a capability to itself, as a root would.
            let _ = d.caps.lock().insert(Cap::Domain(d.clone(), abi::rights::DOMAIN_ALL), &d);
            d.destroy();
            drop(d);
            destroyed += 1;
        } else if t == tag!("broken") {
            if abi::BrokenReason::from_u64(env.msg.data[0]) == Some(abi::BrokenReason::DomainDestroyed) {
                broken += 1;
            }
            if destroyed < DOMAINS {
                cx.send(me, None, Message::new(tag!("domain"))).unwrap();
            } else {
                cx.send(me, None, Message::new(tag!("tick"))).unwrap();
            }
        } else if t == tag!("tick") {
            // Let every hart pass a quiescent state, then count frames.
            ticks += 1;
            let after = frame::stats().0;
            if after > frames_before && ticks < 100_000 {
                cx.send(me, None, Message::new(tag!("tick"))).unwrap();
                return;
            }
            let good = broken == DOMAINS && after <= frames_before;
            kprintln!(
                "RESULT reclaim: {destroyed} domains destroyed, {broken} kept continuations broke with DomainDestroyed; frames in use {frames_before} -> {after} after {ticks} turn(s): {good}"
            );
            cx.send(done, None, Message::with(tag!("done"), [(part1 && good) as u64])).unwrap();
        }
    });
    cx.send(driver, None, Message::new(tag!("start"))).unwrap();
}

/// Milestone 5b: user mode, capabilities and `#broken`. Loads the user
/// image into two domains: the root actor and an echo server in one, a
/// victim in the other. The root actor gets capabilities to the timer, a
/// reporter, a kernel "black hole" that drops every request, the victim and
/// the echo server, then walks through the capability rules (see
/// user/root/src/main.rs) and reports `#done(ok, step)`.
fn user_demo(cx: &mut Ctx, done: ActorId) {
    use crate::cap::Cap;
    use crate::domain::Domain;
    use crate::user;

    let svc = crate::SERVICES.get().unwrap();
    let root_dom = Domain::new().expect("out of memory");
    let h = root_dom.load_image(USER_IMAGE).expect("bad user image");
    let victim_dom = Domain::new().expect("out of memory");
    victim_dom.load_image(USER_IMAGE).expect("bad user image");
    let root = user::spawn(&root_dom, h.entries[0] as usize, h.states[0] as usize);
    let victim = user::spawn(&victim_dom, h.entries[1] as usize, h.states[1] as usize);
    let echo = user::spawn(&root_dom, h.entries[2] as usize, h.states[2] as usize);
    // A second victim that keeps a reply capability, then faults (design
    // review 2, change H): the kept capability must break.
    let holder = user::spawn(&victim_dom, h.entries[1] as usize, h.states[1] as usize);
    // Buffers (change K): a peer in the victim's domain, and a probe that
    // says whether an address is mapped in the root domain.
    let peer = user::spawn(&victim_dom, h.entries[12] as usize, h.states[12] as usize);
    let probe_dom = alloc::sync::Arc::downgrade(&root_dom);
    let map_probe = cx.spawn(move |_, mut env| {
        if let (Some(k), Some(d)) = (env.reply.take(), probe_dom.upgrade()) {
            let mapped = d.space.table.lock().translate(env.msg.data[0] as usize).is_some();
            k.send(Message::with(tag!("mapped"), [mapped as u64]), [None, None]);
        }
    });
    let blackhole = cx.spawn(|_, _| {});
    let reporter = cx.spawn(move |cx, env| {
        if env.msg.tag == tag!("done") {
            let ok = env.msg.data[0] == 1;
            let victim_dead = actor::get(victim).is_err() && actor::get(holder).is_err();
            let bufs = crate::buf::LIVE.load(core::sync::atomic::Ordering::SeqCst);
            kprintln!("user: buffers alive at the end: {bufs}");
            let ok = ok && bufs == 0;
            let root_alive = actor::get(root).is_ok() && actor::get(echo).is_ok();
            kprintln!(
                "RESULT user: root actor passed all {} steps in U-mode: {}; faulting victim killed: {}, root domain unharmed: {}",
                env.msg.data[1], ok, victim_dead, root_alive
            );
            cx.send(done, None, Message::with(tag!("done"), [(ok && victim_dead && root_alive) as u64])).unwrap();
        }
    });
    {
        let mut t = root_dom.caps.lock();
        for id in [svc.timer, reporter, blackhole, victim, echo, root, holder, svc.memory] {
            let _ = t.insert(Cap::Actor(crate::cap::ActorCap::new(id, abi::rights::ALL, 0)), &root_dom);
        }
        // Slot 8: MAP only, so it moves when sent and the root domain does
        // not keep a capability to itself.
        let _ = t.insert(Cap::Domain(root_dom.clone(), abi::rights::MAP), &root_dom);
        for id in [peer, map_probe] {
            let _ = t.insert(Cap::Actor(crate::cap::ActorCap::new(id, abi::rights::ALL, 0)), &root_dom);
        }
        // Slot 11: one more MAP-only domain cap, consumed by #bufstats.
        let _ = t.insert(Cap::Domain(root_dom.clone(), abi::rights::MAP), &root_dom);
    }
    kprintln!("user: root domain {} and victim domain {} loaded ({} byte image)", root_dom.id, victim_dom.id, USER_IMAGE.len());

    // Kernel-side check first: a request still in the mailbox of an actor
    // that is killed breaks with #broken(Undeliverable). (With more than one
    // hart the server may already have taken it, then dropped it: Dropped.)
    let server = cx.spawn(|_, _| {});
    let probe = cx.spawn(move |cx, env| {
        if env.msg.tag == tag!("start") {
            let me = cx.me;
            cx.send(server, Some(me), Message::new(tag!("ask"))).unwrap();
            actor::kill(server, abi::down::STOPPED);
        } else if env.msg.tag == tag!("broken") {
            let reason = abi::BrokenReason::from_u64(env.msg.data[0]);
            let ok = matches!(reason, Some(abi::BrokenReason::Undeliverable | abi::BrokenReason::Dropped));
            kprintln!("user: killed server's queued request came back as #broken({})", reason.map_or("?", |r| r.name()));
            if ok {
                cx.send(root, None, Message::new(tag!("start"))).unwrap();
            } else {
                cx.send(done, None, Message::with(tag!("done"), [0])).unwrap();
            }
        }
    });
    cx.send(probe, None, Message::new(tag!("start"))).unwrap();
}

/// Milestone 5a: per-domain Sv39 tables. Builds two address spaces that map
/// different frames at the same user address, switches between them on
/// this hart, and checks each sees its own frame; unmaps and checks the
/// mapping is gone; and runs the ASID allocator through a rollover with a
/// small width.
fn paging_demo(cx: &mut Ctx) -> bool {
    use crate::mem::{self, frame, paging::*};
    const VA: usize = 0x1000_0000;
    let mut ok = true;

    let a = AddressSpace::new().expect("no memory");
    let b = AddressSpace::new().expect("no memory");
    let (fa, fb) = (frame::alloc().unwrap(), frame::alloc().unwrap());
    a.table.lock().map(VA, fa, PTE_R | PTE_W).unwrap();
    b.table.lock().map(VA, fb, PTE_R | PTE_W).unwrap();
    ok &= a.table.lock().map(VA, fb, PTE_R) == Err(MapError::AlreadyMapped);
    ok &= a.table.lock().map(0, fb, PTE_R) == Err(MapError::BadAddr);
    ok &= a.table.lock().map(USER_TOP, fb, PTE_R) == Err(MapError::BadAddr);

    // Write through each address space's user mapping, then read back
    // through the direct map.
    arch::user_access(true);
    for (asp, val) in [(&a, 0xAAAA_u64), (&b, 0xBBBB), (&a, 0xAAAB)] {
        asp.activate(&cx.hart.asid_gen);
        unsafe {
            let p = VA as *mut u64;
            let before = p.read_volatile();
            p.write_volatile(val);
            // Same VA, other space: must not see the other one's value.
            ok &= before != if val == 0xBBBB { 0xAAAA } else { 0xBBBB };
        }
    }
    arch::user_access(false);
    mem::paging::activate_kernel();
    let read = |pa: usize| unsafe { (mem::phys_to_virt(pa) as *const u64).read_volatile() };
    ok &= read(fa) == 0xAAAB && read(fb) == 0xBBBB;
    let distinct_asids = asid_bits() == 0 || a.asid() != b.asid();

    ok &= a.table.lock().translate(VA + 8) == Some((fa + 8, PTE_R | PTE_W | PTE_U | PTE_V | PTE_A | PTE_D));
    ok &= a.table.lock().unmap(VA) == Some(fa);
    a.fence_page(VA);
    ok &= a.table.lock().translate(VA).is_none();

    // ASID rollover with 2 bits: ASIDs 1..=3, then a new generation.
    let mut al = AsidAllocator::new(2);
    let slots: alloc::vec::Vec<u64> = (0..3).map(|_| al.assign(0)).collect();
    let gen1 = al.generation;
    let kept = al.assign(slots[0]) == slots[0];
    let fourth = al.assign(0);
    let rolled = al.generation == gen1 + 1 && fourth & 0xffff == 1;
    let renewed = al.assign(slots[1]) >> 16 == al.generation;
    ok &= kept && rolled && renewed && distinct_asids;

    drop(a);
    drop(b);
    frame::free(fa);
    frame::free(fb);
    ok &= frame::stats().0 == 0;
    kprintln!(
        "RESULT paging: two address spaces at the same VA kept apart: {}, ASIDs {} and distinct, rollover ok: {}, frames all freed: {}",
        read(fa) == 0xAAAB && read(fb) == 0xBBBB,
        asid_bits(),
        kept && rolled && renewed,
        frame::stats().0 == 0
    );
    ok
}
