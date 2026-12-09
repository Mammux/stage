//! Loom model of the kernel's actor status protocol (kernel/src/actor.rs
//! `send`/`notify` and kernel/src/sched.rs `run_actor`), built from the real
//! mailbox and pool. It checks the property the protocol exists for: a
//! message or notification bit is never left behind on an actor that no
//! run queue holds.
//!
//! Loom treats SeqCst loads and stores like acquire/release, so without the
//! explicit SeqCst fences below it finds a store-buffering interleaving that
//! loses a wakeup. C++/Rust SeqCst forbids that interleaving, but the
//! fences make the guarantee explicit and checkable, and the kernel uses
//! the same fences.

use core::sync::atomic::Ordering::*;
use loom::sync::atomic::{fence, AtomicU64, AtomicU8, AtomicUsize};
use loom::sync::Arc;
use loom::thread;

use crate::mailbox::Mailbox;
use crate::pool::Pool;

const IDLE: u8 = 0;
const QUEUED: u8 = 1;
const RUNNING: u8 = 2;

struct Actor {
    status: AtomicU8,
    mailbox: Mailbox<u64>,
    notify: AtomicU64,
    /// Stands in for "is on a run queue": incremented by whoever moves the
    /// actor Idle -> Queued, consumed by the runner.
    tokens: AtomicUsize,
}

impl Actor {
    fn has_work(&self) -> bool {
        self.mailbox.len() > 0 || self.notify.load(SeqCst) != 0
    }
    fn wake(&self) {
        // Pairs with the fence after the runner's Idle store (store-buffering:
        // either we see Idle, or the runner sees our push).
        fence(SeqCst);
        if self.status.compare_exchange(IDLE, QUEUED, SeqCst, SeqCst).is_ok() {
            self.tokens.fetch_add(1, SeqCst);
        }
    }
}

/// One `run_actor` pass if a token is available. Returns (messages, bits) delivered.
fn run_once(a: &Actor, pools: &[Pool<u64>], me: usize) -> (u64, u64) {
    let mut t = a.tokens.load(SeqCst);
    loop {
        if t == 0 {
            return (0, 0);
        }
        match a.tokens.compare_exchange(t, t - 1, SeqCst, SeqCst) {
            Ok(_) => break,
            Err(cur) => t = cur,
        }
    }
    assert!(a.status.compare_exchange(QUEUED, RUNNING, SeqCst, SeqCst).is_ok(), "token without Queued");
    let (mut msgs, mut bits) = (0, 0);
    loop {
        let b = a.notify.swap(0, SeqCst);
        if b != 0 {
            bits |= b;
            continue;
        }
        match unsafe { a.mailbox.pop(pools, me) } {
            Some(v) => msgs += v,
            None => break,
        }
    }
    a.status.store(IDLE, SeqCst);
    fence(SeqCst);
    if a.has_work() {
        a.wake();
    }
    (msgs, bits)
}

#[test]
fn no_lost_wakeups() {
    loom::model(|| {
        let pools = Arc::new([Pool::new(0), Pool::new(1)]);
        let a = Arc::new(Actor {
            status: AtomicU8::new(IDLE),
            mailbox: Mailbox::new(4),
            notify: AtomicU64::new(0),
            tokens: AtomicUsize::new(0),
        });

        // A sender on hart 1: push, then try Idle -> Queued.
        let sender = {
            let (a, pools) = (a.clone(), pools.clone());
            thread::spawn(move || {
                unsafe { a.mailbox.push(1, &pools[1]).unwrap() };
                a.wake();
            })
        };
        // An interrupt on another hart: raise a bit, then try Idle -> Queued.
        let irq = {
            let a = a.clone();
            thread::spawn(move || {
                a.notify.fetch_or(4, SeqCst);
                a.wake();
            })
        };

        // Hart 0 runs the actor whenever it is queued, concurrently...
        let (mut msgs, mut bits) = run_once(&a, &*pools, 0);
        sender.join().unwrap();
        irq.join().unwrap();
        // ...and after everyone is done, drains whatever is still queued.
        loop {
            let (m, b) = run_once(&a, &*pools, 0);
            msgs += m;
            bits |= b;
            if a.tokens.load(SeqCst) == 0 {
                break;
            }
        }
        assert_eq!(a.status.load(SeqCst), IDLE);
        assert_eq!(msgs, 1, "message left behind");
        assert_eq!(bits, 4, "notification left behind");
    });
}
