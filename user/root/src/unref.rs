//! Direction 12: reclamation through kernel reference counts. The kernel
//! counts the references that can still reach an actor (actor capabilities
//! with SEND, reply capabilities, and what it keeps for one: a banker, a
//! subscriber, a pending alarm or timeout). When the last one goes, the
//! actor gets `#unreferenced` after everything already in its mailbox, and
//! `rt::entry!` ends it. The demo actor checks:
//!
//! 1. a worker whose only capability is dropped first handles the requests
//!    already sent to it, then ends: its monitor gets `#down(stopped)`;
//! 2. a copy keeps it alive: after the original is dropped it still
//!    answers through the copy, and ends when the copy goes;
//! 3. a KILL-only capability does not keep it alive (it cannot reach it);
//! 4. its own ask keeps it alive: dropped while a holder has its request,
//!    it ends only after the answer has come back and been handled;
//! 5. a capability kept by another actor keeps it alive, and dropping
//!    that one ends it;
//! 6. destroying the domain that holds the last capability ends it;
//! 7. churn: 100,000 workers are spawned, asked once and dropped, one
//!    after another. The actor table has 4,096 slots, so this only works if they
//!    are reclaimed; actor slots, kernel heap and frames in use must be
//!    the same before and after.
//!
//! The kernel fills slots 0 SPAWN, 1 REPORT, 2 SELF, 3 DOMAIN (this one)
//! and 4 OTHER (a second domain with this image), and sends `#start`.
//! `#measure` to REPORT answers `#measure(heap bytes, actor slots in use,
//! frames in use, #unreferenced notices so far)` once dead actors have
//! been freed. The demo answers `#done(ok, checks, churned)`.

use core::sync::atomic::{AtomicU64, Ordering::SeqCst};

use rt::abi::{down, kind, rights, tag, CapSlot, Delivery, Error, Message, NO_CAP};
use rt::exec::{ask, join, Asked, Executor};
use rt::println;

const SPAWN: CapSlot = CapSlot(0);
const REPORT: CapSlot = CapSlot(1);
const DOMAIN: CapSlot = CapSlot(3);
const OTHER: CapSlot = CapSlot(4);

/// Workers spawned in part 7.
pub const CHURN: u64 = 100_000;
/// Spawned before the first measurement, so pools and lists have grown.
const WARMUP: u64 = 2_000;

static BUMPS: AtomicU64 = AtomicU64::new(0);
static COMPLETED: AtomicU64 = AtomicU64::new(0);

/// A worker: counts `#bump`s, answers `#ping` with `#pong`, and on
/// `#go(target)` asks the target `#hold`, counting the answer when it
/// comes. Ended by `rt::entry!` on `#unreferenced`.
fn worker(_state: usize, d: &Delivery) {
    match d.tag {
        t if t == tag!("bump") => {
            BUMPS.fetch_add(1, SeqCst);
        }
        t if t == tag!("ping") => {
            let _ = rt::send_done(d.reply, NO_CAP, &Message::new(tag!("pong")));
        }
        t if t == tag!("go") && d.caps[0] != NO_CAP => {
            let _ = rt::send(d.caps[0], rt::abi::REPLY_NEW, &Message::new(tag!("hold")));
        }
        t if t == tag!("held") && d.kind == kind::REPLY => {
            COMPLETED.fetch_add(1, SeqCst);
        }
        _ => {}
    }
}
rt::entry!(unref_worker_main, worker);

/// Keeps the continuation of one `#hold` until `#release`; `#status`
/// answers whether it holds one.
static mut HELD: CapSlot = NO_CAP;
fn holder(_state: usize, d: &Delivery) {
    let held = unsafe { &mut *core::ptr::addr_of_mut!(HELD) };
    match d.tag {
        t if t == tag!("hold") => *held = rt::keep(d.reply).unwrap_or(NO_CAP),
        t if t == tag!("status") => {
            let _ = rt::send(d.reply, NO_CAP, &Message::with(tag!("status"), [(*held != NO_CAP) as u64]));
        }
        t if t == tag!("release") => {
            let k = core::mem::replace(held, NO_CAP);
            let _ = rt::send(k, NO_CAP, &Message::new(tag!("held")));
            let _ = rt::send(d.reply, NO_CAP, &Message::new(tag!("ok")));
        }
        _ => {}
    }
}
rt::entry!(unref_holder_main, holder);

/// Keeps one capability from `#keep`; `#bump` passes a `#bump` on through
/// it, `#drop` drops it. Both answer `#ok`. Each domain has its own copy
/// of this static.
static mut KEPT: CapSlot = NO_CAP;
fn keeper(_state: usize, d: &Delivery) {
    let kept = unsafe { &mut *core::ptr::addr_of_mut!(KEPT) };
    let ok = match d.tag {
        t if t == tag!("keep") => {
            *kept = rt::keep(d.caps[0]).unwrap_or(NO_CAP);
            *kept != NO_CAP
        }
        t if t == tag!("bump") => rt::send(*kept, NO_CAP, &Message::new(tag!("bump"))).is_ok(),
        t if t == tag!("drop") => rt::drop_cap(core::mem::replace(kept, NO_CAP)).is_ok(),
        _ => return,
    };
    let m = if ok { Message::new(tag!("ok")) } else { Message::new(tag!("error")) };
    let _ = rt::send(d.reply, NO_CAP, &m);
}
rt::entry!(unref_keeper_main, keeper);

static mut EXEC: Executor<1, 512> = Executor::new();
static mut CHECKS: u64 = 0;
static mut OK: bool = true;
static mut CHURNED: u64 = 0;

fn check(cond: bool, what: &str) {
    unsafe {
        CHECKS += 1;
        OK &= cond;
    }
    println!("unref: {} {}", if cond { "ok  " } else { "FAIL" }, what);
}

/// A new actor in `dom` running `main`: its SEND|GRANT|KILL capability.
async fn spawn(dom: CapSlot, main: u64) -> CapSlot {
    let mut m = Message::with(tag!("actor"), [main, 0]);
    m.caps[0] = dom;
    let Ok(a) = ask(SPAWN, &m) else { return NO_CAP };
    let d = a.await;
    if d.tag != tag!("actor") {
        return NO_CAP;
    }
    rt::keep(d.caps[0]).unwrap_or(NO_CAP)
}

/// Watch `cap`'s actor: the answer is `#down(reason)` when it ends.
fn monitor(cap: CapSlot) -> Result<Asked, Error> {
    let mut m = Message::new(tag!("monitor"));
    m.caps[0] = cap;
    ask(SPAWN, &m)
}

fn stopped(d: &rt::exec::Reply) -> bool {
    d.tag == tag!("down") && d.data[0] == down::STOPPED
}

async fn ask_tag(to: CapSlot, m: &Message) -> u64 {
    match ask(to, m) {
        Ok(a) => a.await.tag,
        Err(_) => 0,
    }
}

/// `#measure` from the kernel: heap, actor slots, frames, notices.
async fn measure() -> [u64; 5] {
    match ask(REPORT, &Message::new(tag!("measure"))) {
        Ok(a) => a.await.data,
        Err(_) => [0; 5],
    }
}

/// Part 7: `n` times, spawn a worker, ask it once, drop it. One at a
/// time: with every hart busy, QEMU's own scheduling on the host can
/// stretch a handler past its 20 ms slice now and then.
async fn churn(n: u64) -> u64 {
    let mut done = 0;
    for _ in 0..n {
        let w = spawn(DOMAIN, (unref_worker_main as *const () as u64)).await;
        if w == NO_CAP {
            break;
        }
        let pong = ask_tag(w, &Message::new(tag!("ping"))).await == tag!("pong");
        let _ = rt::drop_cap(w);
        if !pong {
            break;
        }
        done += 1;
    }
    done
}

async fn run() {
    let worker = (unref_worker_main as *const () as u64);

    // 1. The last capability goes: queued requests first, then the end.
    let w = spawn(DOMAIN, worker).await;
    let Ok(down1) = monitor(w) else { return check(false, "monitor a worker") };
    let before = BUMPS.load(SeqCst);
    for _ in 0..3 {
        let _ = rt::send(w, NO_CAP, &Message::new(tag!("bump")));
    }
    let _ = rt::drop_cap(w);
    let d = down1.await;
    check(stopped(&d) && BUMPS.load(SeqCst) == before + 3, "dropping the only capability ends the worker after the 3 requests already sent");

    // 2. A copy keeps it alive.
    let w = spawn(DOMAIN, worker).await;
    let (Ok(copy), Ok(down2)) = (rt::mint(w, 0, rights::SEND), monitor(w)) else { return check(false, "copy and monitor a worker") };
    let _ = rt::drop_cap(w);
    let (d, pong) = join(down2, async {
        let pong = ask_tag(copy, &Message::new(tag!("ping"))).await == tag!("pong");
        let _ = rt::drop_cap(copy);
        pong
    })
    .await;
    check(pong && stopped(&d), "a copy keeps the worker alive; it ends when the copy is dropped");

    // 3. KILL only does not count.
    let w = spawn(DOMAIN, worker).await;
    let (Ok(kill), Ok(down3)) = (rt::mint(w, 0, rights::KILL), monitor(w)) else { return check(false, "KILL-only copy") };
    let _ = rt::drop_cap(w);
    let d = down3.await;
    let cannot_send = rt::send(kill, NO_CAP, &Message::new(tag!("ping"))) == Err(Error::BadCap);
    let _ = rt::drop_cap(kill);
    check(stopped(&d) && cannot_send, "a KILL-only capability cannot reach the worker and does not keep it alive");

    // 4. The worker's own ask keeps it alive.
    let s = spawn(DOMAIN, (unref_holder_main as *const () as u64)).await;
    let w = spawn(DOMAIN, worker).await;
    let Ok(down4) = monitor(w) else { return check(false, "monitor the asking worker") };
    let completed = COMPLETED.load(SeqCst);
    let mut go = Message::new(tag!("go"));
    go.caps[0] = s;
    let _ = rt::send(w, NO_CAP, &go);
    let _ = rt::drop_cap(w);
    let (d, (held, alive)) = join(down4, async {
        // Wait until the holder has the worker's request.
        let mut held = false;
        for _ in 0..10_000 {
            let Ok(a) = ask(s, &Message::new(tag!("status"))) else { break };
            if a.await.data[0] == 1 {
                held = true;
                break;
            }
        }
        // Still waiting for its answer, so not ended yet.
        let alive = COMPLETED.load(SeqCst) == completed;
        let _ = ask_tag(s, &Message::new(tag!("release"))).await;
        (held, alive)
    })
    .await;
    let _ = rt::drop_cap(s);
    check(
        held && alive && stopped(&d) && COMPLETED.load(SeqCst) == completed + 1,
        "a worker dropped while its own ask is pending ends only after the answer came back",
    );

    // 5. Another actor's kept capability keeps it alive.
    let k = spawn(DOMAIN, (unref_keeper_main as *const () as u64)).await;
    let w = spawn(DOMAIN, worker).await;
    let Ok(down5) = monitor(w) else { return check(false, "monitor the kept worker") };
    let mut keep = Message::new(tag!("keep"));
    keep.caps[0] = w;
    let kept = ask_tag(k, &keep).await == tag!("ok");
    let _ = rt::drop_cap(w);
    let before = BUMPS.load(SeqCst);
    let (d, (bumped, dropped)) = join(down5, async {
        // The keeper's #bump is in the worker's mailbox before the keeper
        // drops its capability, so the worker handles it before it ends.
        let bumped = ask_tag(k, &Message::new(tag!("bump"))).await == tag!("ok");
        let dropped = ask_tag(k, &Message::new(tag!("drop"))).await == tag!("ok");
        (bumped, dropped)
    })
    .await;
    let _ = rt::drop_cap(k);
    check(
        kept && bumped && dropped && stopped(&d) && BUMPS.load(SeqCst) == before + 1,
        "a capability another actor kept keeps the worker alive; dropping it ends the worker",
    );

    // 6. Destroying the domain that holds the last capability.
    let k = spawn(OTHER, (unref_keeper_main as *const () as u64)).await;
    let w = spawn(DOMAIN, worker).await;
    let Ok(down6) = monitor(w) else { return check(false, "monitor the worker kept in the other domain") };
    let mut keep = Message::new(tag!("keep"));
    keep.caps[0] = w;
    let kept = ask_tag(k, &keep).await == tag!("ok");
    let _ = rt::drop_cap(w);
    let _ = rt::drop_cap(k);
    let mut kill = Message::new(tag!("kill"));
    kill.caps[0] = OTHER;
    let (d, killed) = join(down6, async { ask_tag(SPAWN, &kill).await == tag!("ok") }).await;
    check(kept && killed && stopped(&d), "destroying the domain that held the last capability ends the worker");

    // 7. Churn.
    let warm = churn(WARMUP).await;
    let m0 = measure().await;
    let n = churn(CHURN).await;
    let m1 = measure().await;
    unsafe { CHURNED = n };
    println!(
        "unref: {} workers spawned, asked and dropped; actor slots in use {} -> {}, frames {} -> {}, kernel heap {} -> {} bytes, {} #unreferenced",
        n, m0[1], m1[1], m0[2], m1[2], m0[0], m1[0], m1[3] - m0[3]
    );
    // Envelopes, mailboxes and actors live on the kernel heap: a leak of
    // a few bytes per worker would be hundreds of kilobytes. Per-hart
    // envelope pools may still grow a little with more harts.
    let flat = m1[1] <= m0[1] && m1[2] <= m0[2] && m1[0] <= m0[0] + 128 * 1024;
    check(warm == WARMUP && n == CHURN && m1[3] - m0[3] >= CHURN && flat, "100,000 workers dropped after one ask each are all reclaimed: actor slots, heap and frames stay flat");
}

async fn demo_task() {
    run().await;
    let (ok, n, churned) = unsafe { (OK, CHECKS, CHURNED) };
    let _ = rt::send(REPORT, NO_CAP, &Message::with(tag!("done"), [ok as u64, n, churned]));
}

fn demo(_state: usize, d: &'static Delivery) {
    let ex = unsafe { &mut *core::ptr::addr_of_mut!(EXEC) };
    if ex.deliver(d) {
        return;
    }
    if d.tag == tag!("start") && d.kind == kind::REQUEST && ex.spawn(demo_task()).is_err() {
        println!("unref: FAIL the demo task does not fit");
    }
}
rt::entry!(unref_demo_main, demo);
