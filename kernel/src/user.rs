//! User actors and the system-call interface (milestone 5b).
//!
//! A user actor is an actor whose behaviour enters U-mode: for every
//! delivery it installs the transferred capabilities and the reply
//! capability in the hart's receive window, writes a [`Delivery`] into the
//! domain's receive page for this hart, and calls the handler entry on the
//! hart's handler stack with `a0` = state pointer and `a1` = the delivery.
//! The handler ends with `done` or `send_done`; a fault kills the actor and
//! breaks the reply capabilities it held with `#broken(HolderDead)`.
//!
//! The seven system calls follow the register map in `abi::syscall`.

use alloc::boxed::Box;
use alloc::sync::Arc;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicU64, Ordering::*};

use abi::{rights, syscall, window, window_index, BrokenReason, CapSlot, Delivery, Error, Message, NO_CAP, REPLY_NEW};
use spin::Once;

use crate::actor::{self, ActorId, Ctx, Envelope};
use crate::cap::{require, ActorCap, Cap, ReplyCap};
use crate::domain::Domain;
use crate::sched::{self, Hart};
use crate::{arch, kprintln, trap};

// Register numbers.
const SP: usize = 2;
const T0: usize = 5;
const T1: usize = 6;
const T2: usize = 7;
const T3: usize = 28;
const A0: usize = 10;
const A1: usize = 11;
const A2: usize = 12;
const A3: usize = 13;
const A4: usize = 14;
const A5: usize = 15;
const A6: usize = 16;
const A7: usize = 17;

/// What `user_trap` tells the assembly to do.
const RESUME: usize = 0;
const DONE: usize = 1;
const FAULT: usize = 2;
const OVERRUN: usize = 3;

const ECALL_FROM_U: usize = 8;

/// Layout shared with user.S.
#[repr(C)]
pub struct UserFrame {
    regs: [usize; 32],
    sepc: usize,
    kctx: [usize; 16],
}

/// Per-hart state of the handler that is running (or last ran) here.
#[repr(C)]
struct UserCtx {
    frame: UserFrame, // first: user.S passes a pointer to it
    /// The receive window: two transferred capabilities, then the reply.
    window: [Option<Cap>; 3],
    domain: *const Domain,
    me: ActorId,
    /// scause/sepc/stval of the fault that ended the handler.
    fault: (usize, usize, usize),
    /// When the running handler's time slice ends (timer ticks).
    deadline: u64,
    /// Last value of CODE_GEN this hart synchronised its instruction cache for.
    code_gen: u64,
    /// The handler ended with `syscall::EXIT`: the actor stops.
    exit: bool,
}

/// Bumped whenever code may have been written into a domain; each hart
/// runs fence.i before its next user handler if it has not seen the bump.
pub static CODE_GEN: AtomicU64 = AtomicU64::new(0);

struct PerHart(UnsafeCell<UserCtx>);
// SAFETY: each entry is only touched by its own hart.
unsafe impl Sync for PerHart {}
// SAFETY: as above; the raw domain pointer is only valid during a handler.
unsafe impl Send for PerHart {}

static CTX: Once<Box<[PerHart]>> = Once::new();

extern "C" {
    fn enter_user(frame: *mut UserFrame) -> usize;
}

pub fn init(harts: usize) {
    CTX.call_once(|| {
        (0..harts)
            .map(|_| {
                PerHart(UnsafeCell::new(UserCtx {
                    frame: UserFrame { regs: [0; 32], sepc: 0, kctx: [0; 16] },
                    window: [None, None, None],
                    domain: core::ptr::null(),
                    me: ActorId { index: 0, gen: 0 },
                    fault: (0, 0, 0),
                    code_gen: 0,
                    deadline: u64::MAX,
                    exit: false,
                }))
            })
            .collect()
    });
}

fn ctx(hart: usize) -> *mut UserCtx {
    CTX.get().expect("user::init not called")[hart].0.get()
}

/// Spawn a user actor in `dom` running the handler at `entry`.
pub fn spawn(dom: &Arc<Domain>, entry: usize, state: usize) -> ActorId {
    spawn_bounded(dom, entry, state, actor::MAILBOX_CAPACITY)
}

/// Spawn a user actor with a mailbox bound of its own. The kernel starts
/// such actors itself (the root actor, demo actors) and may message them
/// by id, so it keeps a reference to them for good: they never get
/// `#unreferenced` (direction 12). Actors from the spawn actor's `#actor`
/// have only the capabilities to them.
pub fn spawn_bounded(dom: &Arc<Domain>, entry: usize, state: usize, bound: usize) -> ActorId {
    let id = try_spawn(dom, entry, state, bound).expect("out of actor slots");
    actor::ActorRef::new(id).forever();
    id
}

/// Spawn a user actor; None if every actor slot is taken or the domain
/// has been destroyed.
pub fn try_spawn(dom: &Arc<Domain>, entry: usize, state: usize, bound: usize) -> Option<ActorId> {
    let d = dom.clone();
    let mut actors = dom.actors.lock();
    if dom.dead.load(SeqCst) {
        return None;
    }
    let id = actor::try_spawn_in(
        move |cx: &mut Ctx, env: Envelope| run_handler(cx, &d, entry, state, env),
        Some(dom.clone()),
        bound,
    )?;
    // Forget the dead now and then, so a domain that spawns many short-
    // lived actors keeps a short list.
    if actors.len() >= 64 && actors.len().is_power_of_two() {
        actors.retain(|a| actor::get(*a).is_ok());
    }
    actors.push(id);
    Some(id)
}

fn slot_or_none(present: bool, s: CapSlot) -> CapSlot {
    if present {
        s
    } else {
        NO_CAP
    }
}

fn run_handler(cx: &mut Ctx, dom: &Arc<Domain>, entry: usize, state: usize, mut env: Envelope) {
    let hart = cx.hart;
    let u = ctx(hart.id);
    let [mut c0, mut c1] = core::mem::replace(&mut env.caps, [None, None]);
    let reply = env.reply.take();
    // A buffer capability maps its buffer into the receiving domain now
    // (design review 2, change K).
    let mut cap_addr = [0u64; 2];
    let mut cap_pages = [0u32; 2];
    for (i, c) in [&mut c0, &mut c1].into_iter().enumerate() {
        if let Some(Cap::Buf(b)) = c {
            b.enter(dom);
            cap_addr[i] = b.buf.va as u64;
            cap_pages[i] = b.buf.pages() as u32;
        }
    }
    let d = Delivery {
        tag: env.msg.tag,
        data: env.msg.data,
        badge: env.badge,
        caps: [slot_or_none(c0.is_some(), window(0)), slot_or_none(c1.is_some(), window(1))],
        reply: slot_or_none(reply.is_some(), window(2)),
        buf_len: env.payload.as_ref().map_or(0, |p| p.len() as u32),
        kind: env.kind,
        cap_addr,
        cap_pages,
    };
    dom.write_delivery(hart.id, &d, env.payload.as_deref());
    // SAFETY: this hart's context; no reference to it outlives a statement,
    // because user_trap reaches it through the frame pointer.
    unsafe {
        (*u).window = [c0, c1, reply.map(Cap::Reply)];
        (*u).domain = Arc::as_ptr(dom);
        (*u).me = cx.me;
        (*u).exit = false;
        let f = &mut (*u).frame;
        f.regs = [0; 32];
        f.regs[SP] = Domain::stack_top(hart.id);
        f.regs[A0] = state;
        f.regs[A1] = Domain::recv_addr(hart.id);
        f.sepc = entry;
    }
    dom.space.activate(&hart.asid_gen);
    let gen = CODE_GEN.load(Acquire);
    unsafe {
        if (*u).code_gen != gen {
            (*u).code_gen = gen;
            core::arch::asm!("fence.i");
        }
    }
    let start = arch::time();
    let deadline = start + dom.slice.load(Relaxed);
    unsafe { (*u).deadline = deadline };
    crate::timer::start_slice(hart, deadline);
    // SAFETY: the frame is set up; interrupts are off in S-mode.
    let verdict = unsafe { enter_user(&mut (*u).frame) };
    crate::timer::end_slice(hart);
    // Exact CPU accounting: the handler pays for the time it ran, syscalls
    // and interrupts taken while it ran included.
    let ran = arch::time() - start;
    dom.charge_cpu(ran);
    hart.busy.fetch_add(ran, Relaxed);
    let window = unsafe { core::mem::replace(&mut (*u).window, [None, None, None]) };
    if verdict == FAULT || verdict == OVERRUN {
        let (scause, sepc, stval) = unsafe { (*u).fault };
        let (reason, kind, word) = if verdict == OVERRUN {
            let ran = crate::timer::ticks_to_us(arch::time() - start);
            kprintln!(
                "actor {} (domain {}) overran its {} ms slice (ran {} us) at sepc={:#x}; actor killed",
                cx.me.index, dom.id, crate::timer::ticks_to_us(dom.slice.load(Relaxed)) / 1000, ran, sepc
            );
            (abi::down::OVERRUN, abi::bank::OVERRUN, ran)
        } else {
            kprintln!(
                "user fault in actor {} (domain {}): scause={} sepc={:#x} stval={:#x}; actor killed",
                cx.me.index, dom.id, scause, sepc, stval
            );
            (abi::down::FAULTED, abi::bank::FAULT, stval as u64)
        };
        // Kill first, so an asker woken by #broken already finds it Dead.
        actor::kill(cx.me, reason);
        dom.fault(kind, cx.me, word);
        for c in window.into_iter().flatten() {
            if let Cap::Reply(r) = c {
                r.break_with(BrokenReason::HolderDead);
            }
        }
        return;
    }
    // On `done`, whatever is still in the window drops here: an unused
    // reply capability breaks with #broken(Dropped).
    drop(window);
    // `done` with EXIT: the actor ends itself (direction 12).
    if unsafe { (*u).exit } {
        actor::kill(cx.me, abi::down::STOPPED);
    }
}

/// Called from user.S for every trap taken in U-mode.
#[no_mangle]
extern "C" fn user_trap(frame: *mut UserFrame) -> usize {
    let scause = arch::scause();
    if trap::is_interrupt(scause) {
        if !trap::interrupt(scause) {
            return fault(frame as *mut UserCtx, scause);
        }
        // The kernel tick lands here while a handler runs: end it if it has
        // run past its slice.
        let u = frame as *mut UserCtx;
        // SAFETY: this hart's context.
        if arch::time() >= unsafe { (*u).deadline } {
            unsafe { (*u).fault = (scause, (*u).frame.sepc, 0) };
            return OVERRUN;
        }
        return RESUME;
    }
    let u = frame as *mut UserCtx;
    if scause != ECALL_FROM_U {
        if stale_tlb(u, scause) {
            return RESUME;
        }
        return fault(u, scause);
    }
    // SAFETY: this hart's context, set up by run_handler.
    let u = unsafe { &mut *u };
    u.frame.sepc += 4;
    let hart = sched::current();
    // SAFETY: run_handler holds an Arc to the domain for the whole handler.
    let dom = unsafe { &*u.domain };
    let r = u.frame.regs;
    let nr = r[A7] & 0xff;
    let result: Result<(usize, usize), Error> = match nr {
        syscall::SEND | syscall::SEND_DONE => {
            let res = sys_send(u, hart, dom, &r);
            if nr == syscall::SEND_DONE && res.is_ok() {
                u.exit = r[A7] & syscall::EXIT != 0;
                return DONE;
            }
            res.map(|badge| (0, badge as usize))
        }
        syscall::DONE => {
            u.exit = r[A7] & syscall::EXIT != 0;
            return DONE;
        }
        syscall::KEEP => sys_keep(u, dom, CapSlot(r[A0] as u32)).map(|s| (s.0 as usize, 0)),
        syscall::MINT => sys_mint(u, dom, CapSlot(r[A0] as u32), r[A1] as u64, r[A2] as u8).map(|s| (s.0 as usize, 0)),
        syscall::DROP => u.take(dom, CapSlot(r[A0] as u32)).map(|_| (0, 0)).ok_or(Error::BadCap),
        syscall::DEBUG => sys_debug(u, dom, r[A0], r[A1]).map(|_| (0, 0)),
        _ => Err(Error::BadCap),
    };
    match result {
        Ok((a0, a1)) => {
            u.frame.regs[A0] = a0;
            u.frame.regs[A1] = a1;
        }
        Err(e) => u.frame.regs[A0] = e.code() as usize,
    }
    RESUME
}

/// A page fault on a page that is mapped by now, with the needed
/// permission: the memory actor mapped it from another hart (for example a
/// buffer `#alloc`ed into a running domain), and this hart's TLB may still
/// hold the old invalid entry. Flush that address and retry the access.
fn stale_tlb(u: *mut UserCtx, scause: usize) -> bool {
    use crate::mem::paging::{PTE_R, PTE_U, PTE_W, PTE_X};
    let need = match scause {
        12 => PTE_X,
        13 => PTE_R,
        15 => PTE_W,
        _ => return false,
    };
    let va = arch::stval();
    // SAFETY: this hart's context; run_handler holds the domain.
    let dom = unsafe { &*(*u).domain };
    let Some((_, flags)) = dom.space.table.lock().translate(va) else {
        return false;
    };
    if flags & (PTE_U | need) != PTE_U | need {
        return false;
    }
    unsafe { core::arch::asm!("sfence.vma {}", in(reg) va) };
    true
}

fn fault(u: *mut UserCtx, scause: usize) -> usize {
    // SAFETY: this hart's context.
    unsafe { (*u).fault = (scause, (*u).frame.sepc, arch::stval()) };
    FAULT
}

impl UserCtx {
    /// The running handler's domain, as an owned `Arc`.
    fn domain_arc(&self) -> Arc<Domain> {
        // SAFETY: run_handler set `domain` from an Arc it holds for the
        // whole handler; taking one more strong count keeps it alive.
        unsafe {
            Arc::increment_strong_count(self.domain);
            Arc::from_raw(self.domain)
        }
    }

    fn with<R>(&self, dom: &Domain, s: CapSlot, f: impl FnOnce(&Cap) -> R) -> Option<R> {
        match window_index(s) {
            Some(i) => self.window[i as usize].as_ref().map(f),
            None => dom.caps.lock().get(s).map(f),
        }
    }

    fn take(&mut self, dom: &Domain, s: CapSlot) -> Option<Cap> {
        match window_index(s) {
            Some(i) => self.window[i as usize].take(),
            None => dom.caps.lock().take(s),
        }
    }

    fn restore(&mut self, dom: &Domain, s: CapSlot, cap: Cap) {
        match window_index(s) {
            Some(i) => self.window[i as usize] = Some(cap),
            None => dom.caps.lock().restore(s, cap),
        }
    }
}

enum Dest {
    Actor(ActorId, u64),
    Reply,
}

/// `send`: a0 target, a1 reply (NO_CAP, REPLY_NEW or a reply capability to
/// pass on), a2 tag, a3-a6 and t0 data, t1 two transferred slots, t2/t3 a
/// buffer (not until 5c). Returns the new reply badge for REPLY_NEW.
///
/// Every slot is checked before anything moves, so a failed send leaves
/// the caller's capabilities as they were.
fn sys_send(u: &mut UserCtx, hart: &Hart, dom: &Domain, r: &[usize; 32]) -> Result<u64, Error> {
    let target = CapSlot(r[A0] as u32);
    let reply_slot = CapSlot(r[A1] as u32);
    let msg = Message {
        tag: r[A2] as u64,
        data: [r[A3] as u64, r[A4] as u64, r[A5] as u64, r[A6] as u64, r[T0] as u64],
        caps: [NO_CAP; 2],
    };
    let cap_slots = [CapSlot(r[T1] as u32), CapSlot((r[T1] >> 32) as u32)];
    // A payload is copied now, so the sender may reuse its buffer at once.
    let payload = match r[T3] {
        0 => None,
        n if n > abi::PAYLOAD_MAX => return Err(Error::BadAddr),
        n => {
            // Fallible: an exhausted kernel heap is a Full, not a panic.
            let mut v = alloc::vec::Vec::new();
            v.try_reserve_exact(n).map_err(|_| Error::Full)?;
            v.resize(n, 0u8);
            let mut b = v.into_boxed_slice();
            dom.read_user(r[T2], &mut b)?;
            Some(b)
        }
    };

    let dest = u
        .with(dom, target, |c| match *c {
            Cap::Actor(ref a) => require(a.rights(), rights::SEND).map(|_| Dest::Actor(a.id(), a.badge())),
            Cap::Reply(_) => Ok(Dest::Reply),
            _ => Err(Error::BadCap),
        })
        .ok_or(Error::BadCap)??;
    // Slots whose capability moves (reply capabilities) must be distinct.
    let mut moved: [CapSlot; 4] = [NO_CAP; 4];
    if let Dest::Reply = dest {
        moved[0] = target;
    }
    for (i, &s) in cap_slots.iter().enumerate() {
        if s == NO_CAP {
            continue;
        }
        let moves = u.with(dom, s, |c| c.moves()).ok_or(Error::BadCap)?;
        if moves {
            moved[1 + i] = s;
        }
    }
    if reply_slot != NO_CAP && reply_slot != REPLY_NEW {
        let ok = u.with(dom, reply_slot, |c| matches!(c, Cap::Reply(_))).ok_or(Error::BadCap)?;
        if !ok {
            return Err(Error::BadCap);
        }
        moved[3] = reply_slot;
    }
    for i in 0..4 {
        for j in i + 1..4 {
            if moved[i] != NO_CAP && moved[i] == moved[j] {
                return Err(Error::BadCap);
            }
        }
    }

    // Kernel memory (design review 2, change G): the envelope and its
    // payload, and a new continuation's reserved node, come out of the
    // sender's quota before anything moves, so Full leaves it all as it was.
    let me = u.domain_arc();
    let payload_len = payload.as_ref().map_or(0, |p| p.len() as u32);
    let msg_cost = match dest {
        Dest::Actor(..) => actor::ENVELOPE_COST + payload_len,
        // A reply never fails; its payload is taken even past the quota.
        Dest::Reply => payload_len,
    };
    match dest {
        Dest::Actor(..) if !me.charge_kmem(msg_cost as u64) => return Err(Error::Full),
        Dest::Actor(..) => {}
        Dest::Reply => me.force_kmem(msg_cost as u64),
    }
    let mut badge_out = 0;
    let reply = match reply_slot {
        REPLY_NEW => {
            let cost = actor::ENVELOPE_COST;
            badge_out = hart.next_seq();
            let rc = if me.charge_kmem(cost as u64) {
                ReplyCap::try_new(u.me, badge_out, Some((me.clone(), cost))).or_else(|| {
                    me.credit_kmem(cost as u64);
                    None
                })
            } else {
                None
            };
            if rc.is_none() {
                me.credit_kmem(msg_cost as u64);
                return Err(Error::Full);
            }
            rc
        }
        _ => None,
    };
    let payer = (msg_cost != 0).then(|| (me.clone(), msg_cost));

    // Everything checked and paid for: move or copy. A buffer that moves
    // is unmapped from the sender (with a remote fence) before it leaves.
    let caps = cap_slots.map(|s| {
        if s == NO_CAP {
            None
        } else if moved.contains(&s) {
            let mut c = u.take(dom, s);
            if let Some(Cap::Buf(b)) = &mut c {
                b.leave();
            }
            c
        } else {
            u.with(dom, s, |c| c.grant()).flatten()
        }
    });
    let reply = match reply_slot {
        NO_CAP => None,
        REPLY_NEW => reply,
        s => match u.take(dom, s) {
            Some(Cap::Reply(rc)) => Some(rc),
            _ => unreachable!("checked above"),
        },
    };

    match dest {
        Dest::Reply => {
            let Some(Cap::Reply(rc)) = u.take(dom, target) else { unreachable!("checked above") };
            rc.send_with(msg, caps, reply, payload, payer);
            Ok(badge_out)
        }
        Dest::Actor(id, badge) => {
            let env = Envelope { msg, badge, caps, reply, payload, trace_seq: hart.next_seq(), kind: abi::kind::REQUEST, payer };
            match actor::send(hart, id, env) {
                Ok(()) => Ok(badge_out),
                Err((e, mut env)) => {
                    // Full with WANT_WRITABLE: one #writable(target slot)
                    // later instead of a retry loop. Its envelope is
                    // reserved now, like a reply's.
                    // At most one per sender and target, so it is taken
                    // even past the quota.
                    if e == Error::Full && r[A7] & syscall::WANT_WRITABLE != 0 {
                        let cost = actor::ENVELOPE_COST;
                        me.force_kmem(cost as u64);
                        match ReplyCap::try_new(u.me, 0, Some((me.clone(), cost))) {
                            Some(k) => actor::want_writable(id, k, target.0 as u64),
                            None => me.credit_kmem(cost as u64),
                        }
                    }
                    // Put moved capabilities back where they came from.
                    for (i, c) in env.caps.iter_mut().enumerate() {
                        if let Some(mut c) = c.take().filter(|c| c.moves()) {
                            if let Cap::Buf(b) = &mut c {
                                b.enter(&me);
                            }
                            u.restore(dom, cap_slots[i], c);
                        }
                    }
                    if let Some(rc) = env.reply.take() {
                        if reply_slot == REPLY_NEW {
                            rc.into_target();
                        } else {
                            u.restore(dom, reply_slot, Cap::Reply(rc));
                        }
                    }
                    Err(e)
                }
            }
        }
    }
}

/// `keep(window slot)`: move a received capability into the cap table.
fn sys_keep(u: &mut UserCtx, dom: &Domain, s: CapSlot) -> Result<CapSlot, Error> {
    window_index(s).ok_or(Error::BadCap)?;
    let mut cap = u.take(dom, s).ok_or(Error::BadCap)?;
    if let Cap::Reply(r) = &mut cap {
        r.set_holder(u.me);
    }
    let me = u.domain_arc();
    let res = me.caps.lock().insert(cap, &me);
    res.map_err(|cap| {
        u.restore(dom, s, cap);
        Error::Full
    })
}

/// `mint(slot, badge, rights)`: a copy of an actor capability with a subset
/// of its rights and, if it is not badged yet, a badge; or a copy of a
/// domain or DMA capability with a subset of its rights (badge 0). Minting
/// copies, so the source needs GRANT, like a transfer that copies.
fn sys_mint(u: &mut UserCtx, dom: &Domain, s: CapSlot, badge: u64, want: u8) -> Result<CapSlot, Error> {
    let new = u
        .with(dom, s, |c| match *c {
            Cap::Actor(ref a) => {
                let (have, old) = (a.rights(), a.badge());
                if have & rights::GRANT == 0 || want & !have != 0 || (badge != 0 && old != 0) {
                    Err(Error::BadCap)
                } else {
                    Ok(Cap::Actor(ActorCap::new(a.id(), want, if badge != 0 { badge } else { old })))
                }
            }
            ref c if badge == 0 && c.grant().is_some() => c.attenuate(want).ok_or(Error::BadCap),
            _ => Err(Error::BadCap),
        })
        .ok_or(Error::BadCap)??;
    let mut new = new;
    let me = u.domain_arc();
    if let Cap::Buf(b) = &mut new {
        b.enter(&me);
    }
    let res = me.caps.lock().insert(new, &me).map_err(|_| Error::Full);
    res
}

/// `debug(ptr, len)`: print user bytes on the kernel console.
fn sys_debug(u: &UserCtx, dom: &Domain, ptr: usize, len: usize) -> Result<(), Error> {
    let mut buf = [0u8; 160];
    let n = len.min(buf.len());
    dom.read_user(ptr, &mut buf[..n])?;
    let s = core::str::from_utf8(&buf[..n]).unwrap_or("<not utf-8>");
    kprintln!("[d{}.a{}] {}", dom.id, u.me.index, s);
    Ok(())
}
