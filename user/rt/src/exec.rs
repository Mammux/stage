//! A tiny per-actor executor (design review 2, change J): request/reply
//! code written with `async`/`.await` instead of a badge field per
//! outstanding request.
//!
//! An actor keeps an [`Executor`] in its state and hands every delivery to
//! [`Executor::deliver`] first. A task is any `Future<Output = ()>` that
//! fits in `S` bytes; [`Executor::spawn`] stores it in a fixed slot (no
//! heap) and polls it once. Tasks wait for:
//!
//! - an answer: [`ask`] sends with `REPLY_NEW` at once and returns an
//!   [`Asked`] future, which completes with the [`Reply`] (or the
//!   `#broken` notice: check its `kind`). Only deliveries the
//!   kernel marks as replies complete it, so a forged badge cannot.
//! - room in a mailbox: [`send_when_ready`] sends, and on `Full` waits for
//!   the kernel's one-time `#writable` before trying again.
//! - notification bits: [`notified`] completes when a `#notify` carries any
//!   of the given bits (interrupts and `#alarm`s).
//!
//! A task is polled only from `deliver`, inside the handler of the
//! delivery that woke it, so the receive window and payload of *that*
//! delivery are valid while the task runs on. Several asks can be in
//! flight in one task ([`join`]); only the one that completes last can
//! still read its payload or keep its capabilities.
//!
//! The actor rule from the design applies: while a task waits, other
//! messages run, so actor state can change across an `.await`. Do not hold
//! references into actor state across one.

use core::future::Future;
use core::mem::MaybeUninit;
use core::pin::Pin;
use core::ptr;
use core::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};

use abi::{kind, tag, BrokenReason, CapSlot, Delivery, Error, Message, NO_CAP, REPLY_NEW};

/// Asks one task can wait for at the same time.
const ASKS: usize = 4;

/// What a task is waiting for. The task's waker points here.
struct Wait {
    badges: [u64; ASKS],
    got: [Option<Reply>; ASKS],
    writable: CapSlot,
    writable_seen: bool,
    bits: u64,
    bits_seen: u64,
}

impl Wait {
    const fn new() -> Self {
        Wait { badges: [0; ASKS], got: [None; ASKS], writable: NO_CAP, writable_seen: false, bits: 0, bits_seen: 0 }
    }
}

static VTABLE: RawWakerVTable = RawWakerVTable::new(|p| RawWaker::new(p, &VTABLE), |_| {}, |_| {}, |_| {});

/// The `Wait` of the task being polled. Futures from this module only
/// work inside an `Executor`'s task.
fn wait<'a>(cx: &Context<'a>) -> &'a mut Wait {
    let w = cx.waker();
    assert!(ptr::eq(w.vtable(), &VTABLE), "rt::exec futures must run in an rt::exec::Executor");
    // SAFETY: the executor made this waker from the task's own Wait, which
    // outlives the poll and is touched by nothing else during it.
    unsafe { &mut *(w.data() as *mut Wait) }
}

/// Room for one task of up to `S` bytes, type-erased.
struct Task<const S: usize> {
    live: bool,
    mem: MaybeUninit<[u128; S]>,
    poll: unsafe fn(*mut u8, &mut Context) -> Poll<()>,
    drop: unsafe fn(*mut u8),
    wait: Wait,
}

/// Up to `N` tasks of up to `S` × 16 bytes each.
pub struct Executor<const N: usize, const S: usize> {
    tasks: [Task<S>; N],
}

unsafe fn poll_as<F: Future<Output = ()>>(p: *mut u8, cx: &mut Context) -> Poll<()> {
    // SAFETY: `p` holds an F that never moves while it is live.
    Pin::new_unchecked(&mut *(p as *mut F)).poll(cx)
}

unsafe fn drop_as<F>(p: *mut u8) {
    ptr::drop_in_place(p as *mut F);
}

unsafe fn no_poll(_: *mut u8, _: &mut Context) -> Poll<()> {
    Poll::Ready(())
}

unsafe fn no_drop(_: *mut u8) {}

impl<const N: usize, const S: usize> Executor<N, S> {
    #[allow(clippy::new_without_default)]
    pub const fn new() -> Self {
        Executor {
            tasks: [const { Task { live: false, mem: MaybeUninit::uninit(), poll: no_poll, drop: no_drop, wait: Wait::new() } }; N],
        }
    }

    /// No task is running.
    pub fn idle(&self) -> bool {
        self.tasks.iter().all(|t| !t.live)
    }

    /// Start a task and run it until it first waits. Gives the future back
    /// if every slot is taken.
    ///
    /// Panics if the future is bigger than a slot (`S` × 16 bytes).
    pub fn spawn<F: Future<Output = ()>>(&mut self, f: F) -> Result<(), F> {
        assert!(core::mem::size_of::<F>() <= core::mem::size_of::<[u128; S]>(), "task too big for the executor");
        assert!(core::mem::align_of::<F>() <= 16);
        let Some(i) = self.tasks.iter().position(|t| !t.live) else { return Err(f) };
        let t = &mut self.tasks[i];
        // SAFETY: size and alignment checked; the slot is free.
        unsafe { (t.mem.as_mut_ptr() as *mut F).write(f) };
        t.poll = poll_as::<F>;
        t.drop = drop_as::<F>;
        t.wait = Wait::new();
        t.live = true;
        self.run(i);
        Ok(())
    }

    fn run(&mut self, i: usize) {
        let t = &mut self.tasks[i];
        let waker = unsafe { Waker::from_raw(RawWaker::new(&mut t.wait as *mut Wait as *const (), &VTABLE)) };
        let mut cx = Context::from_waker(&waker);
        // SAFETY: the slot is live and holds the type `poll` was made for.
        if let Poll::Ready(()) = unsafe { (t.poll)(t.mem.as_mut_ptr() as *mut u8, &mut cx) } {
            unsafe { (t.drop)(t.mem.as_mut_ptr() as *mut u8) };
            t.live = false;
        }
    }

    /// Wake the tasks waiting in [`notified`] for any of `bits`, as a
    /// kernel `#notify` with them would, and run them on: for events of
    /// the actor's own (work to do, a worker back up). Call it from the
    /// handler, not from a task. Pick bits the kernel does not use for
    /// this actor (its interrupts and alarms). True if a task ran.
    pub fn notify(&mut self, bits: u64) -> bool {
        let mut woke = false;
        for i in 0..N {
            let t = &mut self.tasks[i];
            if t.live && t.wait.bits & bits != 0 {
                t.wait.bits_seen |= bits & t.wait.bits;
                woke = true;
                self.run(i);
            }
        }
        woke
    }

    /// Hand a delivery to the task waiting for it, and run that task on.
    /// False if no task was waiting for it: the actor's own handler deals
    /// with it then.
    pub fn deliver(&mut self, d: &'static Delivery) -> bool {
        let mut woke = false;
        for i in 0..N {
            let t = &mut self.tasks[i];
            if !t.live {
                continue;
            }
            let w = &mut t.wait;
            let hit = match d.kind {
                kind::REPLY | kind::BROKEN => {
                    if let Some(k) = w.badges.iter().position(|&b| b != 0 && b == d.badge) {
                        w.badges[k] = 0;
                        w.got[k] = Some(Reply { d: *d, page: d });
                        true
                    } else if d.kind == kind::REPLY && d.tag == tag!("writable") && w.writable != NO_CAP && d.data[0] == w.writable.0 as u64 {
                        w.writable = NO_CAP;
                        w.writable_seen = true;
                        true
                    } else {
                        false
                    }
                }
                kind::NOTIFY if w.bits & d.data[0] != 0 => {
                    w.bits_seen |= d.data[0] & w.bits;
                    true
                }
                _ => false,
            };
            if hit {
                woke = true;
                self.run(i);
                // An answer belongs to one task; a #writable or #notify may
                // concern several.
                if d.kind != kind::NOTIFY && d.tag != tag!("writable") {
                    break;
                }
            }
        }
        woke
    }
}

/// An answer: a copy of the reply's [`Delivery`] (it derefs to one), plus
/// access to its payload while it is still in the receive page.
#[derive(Clone, Copy)]
pub struct Reply {
    d: Delivery,
    page: &'static Delivery,
}

impl core::ops::Deref for Reply {
    type Target = Delivery;
    fn deref(&self) -> &Delivery {
        &self.d
    }
}

impl Reply {
    /// Whether the receive page still holds this reply (not a later
    /// delivery, as for the earlier answer of a [`join`], or one that came
    /// after an `.await`).
    fn current(&self) -> bool {
        let p = self.page;
        p.badge == self.d.badge && p.tag == self.d.tag && p.kind == self.d.kind && p.buf_len == self.d.buf_len
    }

    /// Run `f` on the reply's payload. It is empty if a later delivery has
    /// replaced the reply in the receive page. `f` cannot `.await`, and its
    /// result cannot borrow the bytes, so no slice of the receive page
    /// outlives the delivery it belongs to.
    pub fn with_payload<R>(&self, f: impl FnOnce(&[u8]) -> R) -> R {
        if self.current() {
            // SAFETY: the receive page holds this delivery's payload, and
            // nothing can replace it while `f` runs (no await in a closure).
            f(unsafe { self.page.payload() })
        } else {
            f(&[])
        }
    }

    /// Copy the payload into `out`; how many bytes were copied.
    pub fn copy_payload(&self, out: &mut [u8]) -> usize {
        self.with_payload(|p| {
            let n = p.len().min(out.len());
            out[..n].copy_from_slice(&p[..n]);
            n
        })
    }

    /// The payload as an `N`-byte array, if it is exactly that long.
    pub fn payload_array<const N: usize>(&self) -> Option<[u8; N]> {
        self.with_payload(|p| p.try_into().ok())
    }

    /// The payload as text (`default` if it is not UTF-8), copied into `out`.
    pub fn payload_str<'a>(&self, out: &'a mut [u8], default: &'a str) -> &'a str {
        let n = self.copy_payload(out);
        core::str::from_utf8(&out[..n]).unwrap_or(default)
    }

    /// Why the ask broke, if this is a `#broken` notice.
    pub fn broken(&self) -> Option<BrokenReason> {
        if self.d.kind == kind::BROKEN {
            Some(BrokenReason::from_u64(self.d.data[0]).unwrap_or(BrokenReason::Dropped))
        } else {
            None
        }
    }

    /// The payload, valid only until the next delivery: prefer
    /// [`with_payload`](Self::with_payload) or the copying helpers. (This
    /// also shadows [`Delivery::payload`], which on a `Reply` would read
    /// past the copied header instead of the receive page.)
    ///
    /// # Safety
    /// Do not keep the slice across an `.await`, or past another ask in a
    /// [`join`]: the receive page then holds another delivery's bytes.
    pub unsafe fn payload(&self) -> &[u8] {
        if self.current() {
            self.page.payload()
        } else {
            &[]
        }
    }
}

/// Why a [`call`] did not get an ordinary answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallError {
    /// The request could not be sent (`BadCap`, `Dead`, `Full`, ...).
    Send(Error),
    /// The reply capability broke: the service died or dropped the request.
    Broken(BrokenReason),
    /// The service answered `#error(code)`; the code is the raw data word.
    Refused(i64),
}

impl CallError {
    /// The closest kernel error, for code that reports one.
    pub fn error(self) -> Error {
        match self {
            CallError::Send(e) => e,
            CallError::Broken(_) => Error::Dead,
            CallError::Refused(c) => Error::from_code(c).unwrap_or(Error::BadCap),
        }
    }
}

impl From<CallError> for Error {
    fn from(e: CallError) -> Error {
        e.error()
    }
}

/// [`ask`] and await the answer, with `#broken` and `#error(code)` turned
/// into an [`Err`]. Any other answer (including service-specific ones such
/// as `#failed`) is `Ok`.
pub async fn call(target: CapSlot, m: &Message) -> Result<Reply, CallError> {
    call_buf(target, m, &[]).await
}

/// [`call`] with a payload.
pub async fn call_buf(target: CapSlot, m: &Message, buf: &[u8]) -> Result<Reply, CallError> {
    let d = ask_buf(target, m, buf).map_err(CallError::Send)?.await;
    if let Some(why) = d.broken() {
        return Err(CallError::Broken(why));
    }
    if d.tag == tag!("error") {
        return Err(CallError::Refused(d.data[0] as i64));
    }
    Ok(d)
}

/// An ask in flight: completes with the reply (or `#broken`). Dropped
/// before its answer (a [`within`] that timed out), it stops waiting: the
/// answer then goes to the actor's handler like any unexpected reply.
pub struct Asked {
    badge: u64,
    /// The task's `Wait`, once polled.
    wait: *mut Wait,
}

impl Asked {
    /// The badge of the reply capability (to recognise the answer by hand).
    pub fn badge(&self) -> u64 {
        self.badge
    }
}

impl Future for Asked {
    type Output = Reply;
    fn poll(self: Pin<&mut Self>, cx: &mut Context) -> Poll<Reply> {
        let me = self.get_mut();
        let w = wait(cx);
        // Already answered?
        for k in 0..ASKS {
            if let Some(d) = w.got[k] {
                if d.badge == me.badge {
                    w.got[k] = None;
                    me.wait = ptr::null_mut();
                    return Poll::Ready(d);
                }
            }
        }
        if !w.badges.contains(&me.badge) {
            let k = w.badges.iter().position(|&b| b == 0).expect("too many asks in flight in one task");
            w.badges[k] = me.badge;
        }
        me.wait = w as *mut Wait;
        Poll::Pending
    }
}

impl Drop for Asked {
    fn drop(&mut self) {
        if self.wait.is_null() {
            return;
        }
        // SAFETY: the pointer came from the task that polled this ask; an
        // Asked lives inside its task, whose Wait outlives it.
        let w = unsafe { &mut *self.wait };
        for k in 0..ASKS {
            if w.badges[k] == self.badge {
                w.badges[k] = 0;
            }
            if w.got[k].is_some_and(|d| d.badge == self.badge) {
                w.got[k] = None;
            }
        }
    }
}

/// Ask `target` with a fresh reply capability. The request goes out now;
/// await the result for the answer.
pub fn ask(target: CapSlot, m: &Message) -> Result<Asked, Error> {
    ask_buf(target, m, &[])
}

/// [`ask`] with a payload.
pub fn ask_buf(target: CapSlot, m: &Message, buf: &[u8]) -> Result<Asked, Error> {
    crate::send_buf(target, REPLY_NEW, m, buf).map(|badge| Asked { badge, wait: ptr::null_mut() })
}

/// Send `m` (with `buf`) to `target`; if its mailbox is full, wait for the
/// kernel's `#writable` and try again, instead of a retry loop. Returns how
/// many times it had to wait.
pub async fn send_when_ready(target: CapSlot, reply: CapSlot, m: &Message, buf: &[u8]) -> Result<u32, Error> {
    let mut waits = 0;
    loop {
        match crate::send_buf_or_wait(target, reply, m, buf) {
            Err(Error::Full) => {
                waits += 1;
                Writable(target).await
            }
            r => return r.map(|_| waits),
        }
    }
}

struct Writable(CapSlot);

impl Future for Writable {
    type Output = ();
    fn poll(self: Pin<&mut Self>, cx: &mut Context) -> Poll<()> {
        let w = wait(cx);
        if w.writable_seen {
            w.writable_seen = false;
            return Poll::Ready(());
        }
        w.writable = self.0;
        Poll::Pending
    }
}

/// Wait until a `#notify` carries any of `bits`; returns the ones that did.
pub fn notified(bits: u64) -> impl Future<Output = u64> {
    Notified(bits)
}

struct Notified(u64);

impl Future for Notified {
    type Output = u64;
    fn poll(self: Pin<&mut Self>, cx: &mut Context) -> Poll<u64> {
        let w = wait(cx);
        if w.bits_seen & self.0 != 0 {
            let seen = w.bits_seen & self.0;
            w.bits_seen &= !seen;
            w.bits &= !seen;
            return Poll::Ready(seen);
        }
        w.bits |= self.0;
        Poll::Pending
    }
}

/// Wait for two futures at once; completes when both have.
pub async fn join<A: Future, B: Future>(a: A, b: B) -> (A::Output, B::Output) {
    Join { a: Some(a), b: Some(b), ra: None, rb: None }.await
}

struct Join<A: Future, B: Future> {
    a: Option<A>,
    b: Option<B>,
    ra: Option<A::Output>,
    rb: Option<B::Output>,
}

impl<A: Future, B: Future> Future for Join<A, B> {
    type Output = (A::Output, B::Output);
    fn poll(self: Pin<&mut Self>, cx: &mut Context) -> Poll<Self::Output> {
        // SAFETY: the inner futures are never moved out while pinned; they
        // are dropped in place by setting the Option to None.
        let me = unsafe { self.get_unchecked_mut() };
        if let Some(a) = me.a.as_mut() {
            if let Poll::Ready(r) = unsafe { Pin::new_unchecked(a) }.poll(cx) {
                me.ra = Some(r);
                me.a = None;
            }
        }
        if let Some(b) = me.b.as_mut() {
            if let Poll::Ready(r) = unsafe { Pin::new_unchecked(b) }.poll(cx) {
                me.rb = Some(r);
                me.b = None;
            }
        }
        if me.a.is_none() && me.b.is_none() {
            Poll::Ready((me.ra.take().unwrap(), me.rb.take().unwrap()))
        } else {
            Poll::Pending
        }
    }
}

/// Wait `ticks` timer ticks: `#after` to `timer` (a capability to the
/// kernel's timer actor). Returns at once if the timer cannot be asked.
pub async fn sleep(timer: CapSlot, ticks: u64) {
    let m = Message::with(abi::tag!("after"), [ticks, abi::tag!("woke"), 0, 0]);
    if let Ok(a) = ask(timer, &m) {
        a.await;
    }
}

/// A [`within`] whose time ran out first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TimedOut;

/// Run `f` for at most `ticks` timer ticks: its output, or [`TimedOut`]
/// (`#after` to `timer`, a capability to the kernel's timer actor). On a
/// time-out `f` is dropped: its asks stop waiting, and their answers,
/// should they still come, go to the actor's handler, as does the
/// timer's `#woke` when `f` finishes first. If the timer cannot be asked,
/// the time is up at once.
///
/// ```ignore
/// match within(timer, timebase, Worker(cap).work(n)).await {
///     Ok(Ok(v)) => {}
///     Ok(Err(e)) => {}            // it died, or refused
///     Err(TimedOut) => {}         // it hangs: stop it
/// }
/// ```
pub async fn within<F: Future>(timer: CapSlot, ticks: u64, f: F) -> Result<F::Output, TimedOut> {
    let m = Message::with(abi::tag!("after"), [ticks, abi::tag!("woke"), 0, 0]);
    let Ok(alarm) = ask(timer, &m) else { return Err(TimedOut) };
    Within { f, alarm }.await
}

struct Within<F> {
    f: F,
    alarm: Asked,
}

impl<F: Future> Future for Within<F> {
    type Output = Result<F::Output, TimedOut>;
    fn poll(self: Pin<&mut Self>, cx: &mut Context) -> Poll<Self::Output> {
        // SAFETY: `f` is never moved out of the pinned struct; `alarm` is
        // Unpin.
        let me = unsafe { self.get_unchecked_mut() };
        if let Poll::Ready(v) = unsafe { Pin::new_unchecked(&mut me.f) }.poll(cx) {
            return Poll::Ready(Ok(v));
        }
        if Pin::new(&mut me.alarm).poll(cx).is_ready() {
            return Poll::Ready(Err(TimedOut));
        }
        Poll::Pending
    }
}
