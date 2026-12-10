//! Deferred freeing (design review 2, change H): dead actors and the
//! address spaces of destroyed domains are freed only once no hart can
//! still be using them.
//!
//! A hart passes a *quiescent state* at the top of every scheduler loop,
//! where it holds no reference to any actor, and while it sleeps in `wfi`.
//! Garbage retired when a hart's counter read `n` is safe from that hart
//! once the counter has reached `n + 2`: a whole loop iteration then began
//! after the retirement. Before bumping its counter, a hart that sees a
//! new space epoch leaves any user address space for the kernel's, so a
//! freed page table is never the one in its `satp`.

use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering::SeqCst};

use spin::Mutex;

use crate::actor::ActorBox;
use crate::mem::paging::{self, AddressSpace};
use crate::mem::frame;
use crate::sched::{self, Hart, MAX_HARTS};

pub enum Garbage {
    Actor(ActorBox),
    /// A destroyed domain's page table and the frames it owned.
    Space(AddressSpace, Vec<usize>),
}

struct Retired {
    what: Garbage,
    snap: [u64; MAX_HARTS],
}

static RETIRED: Mutex<Vec<Retired>> = Mutex::new(Vec::new());
/// Bumped when an address space is retired.
static SPACE_EPOCH: AtomicU64 = AtomicU64::new(0);
/// Things freed so far (for the reclamation demo).
pub static FREED: AtomicU64 = AtomicU64::new(0);

pub fn retire(what: Garbage) {
    if matches!(what, Garbage::Space(..)) {
        SPACE_EPOCH.fetch_add(1, SeqCst);
    }
    let mut snap = [0; MAX_HARTS];
    for h in sched::harts() {
        snap[h.id] = h.qs.load(SeqCst);
    }
    RETIRED.lock().push(Retired { what, snap });
}

/// Things retired but not yet freed.
pub fn pending() -> usize {
    RETIRED.lock().len()
}

/// Called at the top of each hart's scheduler loop.
pub fn quiescent(hart: &Hart) {
    let epoch = SPACE_EPOCH.load(SeqCst);
    if hart.space_epoch.load(SeqCst) != epoch {
        hart.space_epoch.store(epoch, SeqCst);
        paging::activate_kernel();
    }
    hart.qs.fetch_add(1, SeqCst);
    collect();
}

/// Free what every hart is done with.
fn collect() {
    let ready: Vec<Garbage> = {
        let Some(mut r) = RETIRED.try_lock() else { return };
        if r.is_empty() {
            return;
        }
        let harts = sched::harts();
        let quiet = |x: &Retired| {
            harts.iter().all(|h| h.sleeping.load(SeqCst) || h.qs.load(SeqCst).wrapping_sub(x.snap[h.id]) >= 2)
        };
        let mut ready = Vec::new();
        let mut i = 0;
        while i < r.len() {
            if quiet(&r[i]) {
                ready.push(r.swap_remove(i).what);
            } else {
                i += 1;
            }
        }
        ready
    };
    for g in ready {
        match g {
            // SAFETY: every hart has passed a quiescent state since.
            Garbage::Actor(a) => unsafe { a.free() },
            Garbage::Space(space, frames) => {
                drop(space);
                for pa in frames {
                    frame::free(pa);
                }
            }
        }
        FREED.fetch_add(1, SeqCst);
    }
}
