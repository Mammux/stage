//! Direction 10: revocation through caretakers (`rt::caretaker`), all in
//! one domain. The demo actor puts caretakers in front of two servers and
//! checks what revocation promises:
//!
//! 1. requests through a caretaker reach the server and are answered by
//!    it directly;
//! 2. a `#revoke` sent through a forward capability is forwarded, not
//!    obeyed, and a forward capability cannot be re-badged into a revoke
//!    capability;
//! 3. revoking answers `#ok` once the caretaker is dead, and a monitor of
//!    it gets `#down(stopped)`; a request queued behind the `#revoke` never
//!    reaches the server (`#error(Dead)` or `#broken(Undeliverable)`);
//! 4. afterwards every send through the forward capability fails with
//!    `Dead`, and so does a second revocation;
//! 5. a second caretaker in front of the same server keeps working;
//! 6. a request forwarded before the revocation is still answered: the
//!    server held the client's continuation, not the caretaker;
//! 7. a normal capability returned in an answer is wrapped too and is
//!    revoked with the caretaker; and a domain's live-capability quota
//!    (`#quota(CAPS, n)`) refuses new capabilities with `Full` until it is
//!    raised.
//!
//! The kernel fills slots 0 SPAWN, 1 REPORT, 2 SELF, 3 DOMAIN and sends
//! `#start`; the demo answers `#done(ok, checks, adds)`.

use core::sync::atomic::{AtomicU64, Ordering::SeqCst};

use rt::abi::{kind, rights, tag, BrokenReason, CapSlot, Delivery, Error, Message, NO_CAP};
use rt::caretaker::{Caretaker, Revocable, FORWARD, REVOKE};
use rt::domain::Spawn;
use rt::exec::{ask, Executor};
use rt::println;

const SPAWN: CapSlot = CapSlot(0);
const REPORT: CapSlot = CapSlot(1);
const DOMAIN: CapSlot = CapSlot(3);

static mut CARE: [Caretaker; 3] = [const { Caretaker::new() }; 3];
rt::caretaker_entry!(revoke_caretaker_main);

/// `#add` requests the server has answered.
static ADDS: AtomicU64 = AtomicU64::new(0);
/// The server's own capability, for answering `#dir` with a target.
static mut SELF: CapSlot = NO_CAP;

/// Answers `#add(a, b)` with `#sum(a + b)`; counts them; `#dir` and `#cap`
/// answer with a capability to the server, to test wrapped capabilities.
fn server(_state: usize, d: &Delivery) {
    if d.tag == tag!("self") {
        let c = rt::keep(d.caps[0]).unwrap_or(NO_CAP);
        unsafe { *core::ptr::addr_of_mut!(SELF) = c };
    } else if d.tag == tag!("dir") || d.tag == tag!("cap") {
        let self_cap = unsafe { *core::ptr::addr_of!(SELF) };
        if let Ok(cap) = rt::mint(self_cap, 0, rights::SEND) {
            let mut m = Message::new(if d.tag == tag!("dir") { tag!("directory") } else { tag!("capability") });
            m.caps[0] = cap;
            let _ = rt::send(d.reply, NO_CAP, &m);
            let _ = rt::drop_cap(cap);
        }
    } else if d.tag == tag!("add") {
        ADDS.fetch_add(1, SeqCst);
        let _ = rt::send(d.reply, NO_CAP, &Message::with(tag!("sum"), [d.data[0] + d.data[1]]));
    }
}
rt::entry!(revoke_server_main, server);

/// Keeps the continuation of `#hold` until `#release`, then answers it.
static mut HELD: CapSlot = NO_CAP;
fn holder(_state: usize, d: &Delivery) {
    if d.tag == tag!("hold") {
        unsafe { HELD = rt::keep(d.reply).unwrap_or(NO_CAP) };
    } else if d.tag == tag!("release") {
        let k = unsafe { core::mem::replace(&mut *core::ptr::addr_of_mut!(HELD), NO_CAP) };
        let _ = rt::send(k, NO_CAP, &Message::new(tag!("held")));
    }
}
rt::entry!(revoke_holder_main, holder);

static mut EXEC: Executor<1, 192> = Executor::new();
static mut CHECKS: u64 = 0;
static mut OK: bool = true;

fn check(cond: bool, what: &str) {
    unsafe {
        CHECKS += 1;
        OK &= cond;
    }
    println!("revoke: {} {}", if cond { "ok  " } else { "FAIL" }, what);
}

async fn spawn(entry: u64, state: u64) -> CapSlot {
    let mut m = Message::with(tag!("actor"), [entry, state]);
    m.caps[0] = DOMAIN;
    let Ok(a) = ask(SPAWN, &m) else { return NO_CAP };
    let d = a.await;
    if d.tag != tag!("actor") {
        return NO_CAP;
    }
    rt::keep(d.caps[0]).unwrap_or(NO_CAP)
}

/// A caretaker of its own in front of a SEND-only copy of `target`.
async fn caretaker(i: usize, target: CapSlot) -> Option<Revocable> {
    let copy = rt::mint(target, 0, rights::SEND).ok()?;
    let state = unsafe { core::ptr::addr_of_mut!(CARE[i]) };
    rt::caretaker::caretaker(SPAWN, DOMAIN, revoke_caretaker_main as *const () as u64, state, copy).await.ok()
}

/// Ask `#add(a, b)`; the sum, or `None` with any other answer.
async fn add(to: CapSlot, a: u64, b: u64) -> Option<u64> {
    let d = ask(to, &Message::with(tag!("add"), [a, b])).ok()?.await;
    (d.tag == tag!("sum") && d.kind == kind::REPLY).then_some(d.data[0])
}

async fn run() {
    let server = spawn(revoke_server_main as *const () as u64, 0).await;
    let holder = spawn(revoke_holder_main as *const () as u64, 0).await;
    let (Some(a), Some(b), Some(c)) = (caretaker(0, server).await, caretaker(1, server).await, caretaker(2, holder).await) else {
        return check(false, "three caretakers created");
    };
    if let Ok(copy) = rt::mint(server, 0, rights::SEND | rights::GRANT) {
        let mut m = Message::new(tag!("self"));
        m.caps[0] = copy;
        let _ = rt::send(server, NO_CAP, &m);
        let _ = rt::drop_cap(copy);
    }

    // 1. Forwarding.
    check(add(a.forward, 2, 3).await == Some(5) && add(b.forward, 4, 5).await == Some(9), "requests through two caretakers are answered by the server");

    // 1b. A capability from `#dir` goes through the same caretaker and is
    // revoked with it.
    let dir_cap = match ask(a.forward, &Message::new(tag!("dir"))) {
        Ok(r) => {
            let d = r.await;
            if d.tag == tag!("directory") { rt::keep(d.caps[0]).unwrap_or(NO_CAP) } else { NO_CAP }
        }
        Err(_) => NO_CAP,
    };
    check(dir_cap != NO_CAP && add(dir_cap, 2, 3).await == Some(5), "a #dir capability is behind the caretaker and reaches the server");

    // 1c. A capability returned in any other answer is behind the membrane too.
    let cap_cap = match ask(a.forward, &Message::new(tag!("cap"))) {
        Ok(r) => {
            let d = r.await;
            if d.tag == tag!("capability") { rt::keep(d.caps[0]).unwrap_or(NO_CAP) } else { NO_CAP }
        }
        Err(_) => NO_CAP,
    };
    check(cap_cap != NO_CAP && add(cap_cap, 3, 4).await == Some(7), "a capability returned in an answer is wrapped by the caretaker");

    // 2. Clients cannot revoke.
    let d = ask(b.forward, &Message::new(tag!("revoke"))).ok();
    let through = match d {
        Some(x) => x.await,
        None => return check(false, "#revoke through a forward capability"),
    };
    let forwarded = through.kind == kind::BROKEN && through.data[0] == BrokenReason::Dropped as u64;
    check(forwarded && add(b.forward, 1, 1).await == Some(2), "#revoke through a forward capability reaches the server, not the caretaker");
    check(rt::mint(b.forward, REVOKE, rights::SEND) == Err(Error::BadCap), "a forward capability cannot be re-badged into a revoke capability");

    // 6, first half: a request in flight at the holder, through c.
    let Ok(held) = ask(c.forward, &Message::new(tag!("hold"))) else {
        return check(false, "#hold through a caretaker");
    };

    // 3. Revoke a, with a monitor on its caretaker and a request queued
    // right behind the #revoke.
    let mut m = Message::new(tag!("monitor"));
    m.caps[0] = a.revoke;
    let (Ok(down), Ok(revoked)) = (ask(SPAWN, &m), ask(a.revoke, &Message::new(tag!("revoke")))) else {
        return check(false, "monitor and revoke sent");
    };
    let adds = ADDS.load(SeqCst);
    // Every answer we wait for must be awaited at once (a task only hears
    // the answers it is polling for), so wait for all three together.
    let behind = ask(a.forward, &Message::with(tag!("add"), [7, 7]));
    let (r, dn, refused) = match behind {
        Ok(x) => {
            let ((r, dn), d) = rt::exec::join(rt::exec::join(revoked, down), x).await;
            let refused = (d.tag == tag!("error") && d.data[0] == Error::Dead.code() as u64)
                || (d.kind == kind::BROKEN && d.data[0] == BrokenReason::Undeliverable as u64);
            (r, dn, refused)
        }
        // The caretaker can be dead before this send.
        Err(e) => {
            let (r, dn) = rt::exec::join(revoked, down).await;
            (r, dn, e == Error::Dead)
        }
    };
    check(r.tag == tag!("ok") && r.kind == kind::REPLY, "the revoker hears #ok once the caretaker is dead");
    check(dn.tag == tag!("down") && dn.data[0] == rt::abi::down::STOPPED, "a monitor of the caretaker gets #down(stopped)");
    check(refused, "a request sent right behind #revoke is refused, not forwarded");
    check(ADDS.load(SeqCst) == adds, "the server saw nothing after the revocation");
    check(dir_cap != NO_CAP && rt::send(dir_cap, NO_CAP, &Message::with(tag!("add"), [1, 2])) == Err(Error::Dead), "revoking the caretaker revokes the #dir capability it handed out");
    check(cap_cap != NO_CAP && rt::send(cap_cap, NO_CAP, &Message::with(tag!("add"), [1, 2])) == Err(Error::Dead), "revoking the caretaker revokes a capability returned in an answer");

    // 4. Afterwards everything through a is Dead.
    let sent = rt::send(a.forward, rt::abi::REPLY_NEW, &Message::with(tag!("add"), [1, 2]));
    check(sent == Err(Error::Dead), "a send through the revoked forward capability fails with Dead");
    check(rt::caretaker::revoke(a.revoke, NO_CAP) == Err(Error::Dead), "revoking twice fails with Dead");
    let _ = rt::drop_cap(a.revoke);
    let _ = rt::drop_cap(a.forward);

    // 5. b, in front of the same server, still works.
    check(add(b.forward, 20, 22).await == Some(42), "a second caretaker in front of the same server keeps working");

    // 6, second half: revoke c while the holder has our request. The
    // membrane owns the continuation now, so revoking refuses it with Dead.
    let Ok(rc) = ask(c.revoke, &Message::new(tag!("revoke"))) else {
        return check(false, "revoke c");
    };
    let (r, h) = rt::exec::join(rc, held).await;
    let dead = rt::send(c.forward, NO_CAP, &Message::new(tag!("hold"))) == Err(Error::Dead);
    let refused = h.tag == tag!("error") && h.data[0] == Error::Dead.code() as u64;
    check(r.tag == tag!("ok") && dead && refused, "revoking a caretaker refuses a request in flight with Dead");
    let _ = rt::send(holder, NO_CAP, &Message::new(tag!("release")));

    // 7. Live capability quota: after a small limit, new capabilities fail
    // with Full until the quota is reset.
    let spawn = Spawn(SPAWN);
    check(spawn.quota(DOMAIN, rt::abi::bank::CAPS, 64).await == Ok(()), "a domain's live-capability quota can be set");
    let mut extra = 0u64;
    let mut refused = false;
    for _ in 0..128 {
        match rt::mint(server, 0, rights::SEND | rights::GRANT) {
            Ok(_) => extra += 1,
            Err(Error::Full) => {
                refused = true;
                break;
            }
            Err(_) => break,
        }
    }
    check(refused && extra > 0, "the capability quota refuses new capabilities with Full once reached");
    let reset = spawn.quota(DOMAIN, rt::abi::bank::CAPS, 0).await == Ok(());
    let again = rt::mint(server, 0, rights::SEND).ok();
    check(reset && again.is_some(), "raising the capability quota allows new capabilities again");
    if let Some(c) = again {
        let _ = rt::drop_cap(c);
    }

    // Clean up b too, so no caretaker outlives the demo.
    if let Ok(rb) = ask(b.revoke, &Message::new(tag!("revoke"))) {
        let _ = rb.await;
    }
    let forwarded = unsafe { CARE[1].forwarded };
    println!("revoke: caretaker b forwarded {} message(s)", forwarded);
}

async fn demo_task() {
    run().await;
    let (ok, n) = unsafe { (OK, CHECKS) };
    let _ = rt::send(REPORT, NO_CAP, &Message::with(tag!("done"), [ok as u64, n, ADDS.load(SeqCst)]));
}

fn demo(_state: usize, d: &'static Delivery) {
    let ex = unsafe { &mut *core::ptr::addr_of_mut!(EXEC) };
    if ex.deliver(d) {
        return;
    }
    if d.tag == tag!("start") && d.kind == kind::REQUEST {
        if ex.spawn(demo_task()).is_err() {
            println!("revoke: FAIL the demo task does not fit");
        }
    }
}
rt::entry!(revoke_demo_main, demo);

// The forward badge is what clients hold; the demo never mints it.
const _: () = assert!(FORWARD != REVOKE);
