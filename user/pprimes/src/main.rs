//! `run pprimes N [WORKERS] [quiet] [crash|hang]`: the first N primes,
//! ten to a line, exactly as `primes` prints them, found by worker actors
//! that run on several harts at once.
//!
//! The workers speak the [`Sieve`] protocol, written as one method with
//! `rt::actor!`: a worker is a trait impl, and the main actor asks
//! through the generated `SieveClient`. They are a supervised
//! [`Team`]: started in the program's own domain with the capabilities
//! of `Setup::Workers`, watched, and restarted if one dies.
//!
//! The main actor cuts the numbers into blocks of [`BLOCK`] and keeps
//! [`QUEUED`] blocks asked of each worker: an `rt::exec` task per
//! request a worker may have out (an asker) asks, waits for the answer,
//! files the primes and asks for the next block. A watchdog stops a
//! worker that keeps a request longer than [`DEADLINE_MS`]. A worker tests what it is
//! asked for, for at most [`ROUND_MS`], and says where it stopped; the
//! rest of the block is asked again. Answers come back in any order: the
//! main actor keeps up to [`SLOTS`] blocks and prints a block once all
//! blocks below it are printed, flushing the console every
//! [`PER_FLUSH`] lines. It hands out no block more than `SLOTS` past the
//! oldest unprinted one, so a slow worker holds up the others rather than
//! filling memory.
//!
//! A block whose ask broke (its worker died, or hung and the watchdog
//! stopped it) is asked again once a worker is up,
//! so the output is the same. `crash` makes one worker fault on one
//! block, `hang` makes one keep the request unanswered, to show that.
//!
//! With `quiet`, only the last prime and the time it took are printed.
//! The time also goes to the kernel log either way.
#![no_std]
#![no_main]

use core::fmt::{self, Write};

use rt::abi::{tag, Delivery, NO_CAP, PAYLOAD_MAX};
use rt::actor::Bytes;
use rt::abi::{kind, Message, REPLY_NEW};
use rt::exec::{notified, CallError, Executor};
use rt::program::{Started, Workers};
use rt::team::{Event, Restart, Team};

const PER_LINE: usize = 10;
/// Most workers, whatever the argument or the number of harts.
const MAX_WORKERS: usize = 8;
/// Blocks asked of a worker at a time, so that it has the next one in
/// its mailbox while its last answer travels.
const QUEUED: u32 = 2;
/// Blocks kept between the oldest unprinted block and the newest asked.
const SLOTS: usize = 4 * MAX_WORKERS;
/// Numbers in a block. The first block, from 3, holds 564 primes; no
/// block holds more, so a block's primes fit one answer.
const BLOCK: u64 = 4096;
/// Longest a worker tests before it answers: well inside the 20 ms slice.
const ROUND_MS: u64 = 4;
/// Longest the main actor waits for an answer before it stops the worker;
/// the watchdog looks twice per deadline.
const DEADLINE_MS: u64 = 1000;
/// The `exec::notify` bit that wakes askers with nothing to do.
const WAKE: u64 = 1 << 63;
/// Lines printed between two console flushes (the console relay keeps
/// 16 KiB for a peer's program).
const PER_FLUSH: usize = 100;
/// Primes in one answer: 16-bit offsets in a payload.
const MAX_FOUND: usize = PAYLOAD_MAX / 2;
/// The block that `crash` or `hang` makes trouble on.
const TROUBLE_BLOCK: u64 = 3;

/// What a worker should do wrong (`Sieve::block`'s `trouble`).
const CRASH: u64 = 1;
const HANG: u64 = 2;

rt::actor! {
    /// Tests numbers for primality.
    pub actor Sieve {
        client SieveClient;
        /// Test the odd numbers from `lo` (odd) up to `hi` for at most
        /// `round` ticks: the number of primes, the first number not
        /// tested, and the primes as 16-bit offsets from `lo`. `trouble`
        /// is for tests ([`CRASH`]).
        fn block(lo: u64, hi: u64, round: u64, trouble: u64) -> (u64, u64, Bytes<PAYLOAD_MAX>);
    }
}

/// Whether odd `n` is a prime, by trial division with odd divisors.
fn is_odd_prime(n: u64) -> bool {
    n >= 3 && (1..).map(|i| 2 * i + 1).take_while(|k| k * k <= n).all(|k| n % k != 0)
}

// ---------------------------------------------------------------- workers

/// A worker. It touches no statics, so workers can run at the same time
/// on any harts.
struct Worker;

impl Sieve for Worker {
    fn block(&mut self, lo: u64, hi: u64, round: u64, trouble: u64) -> (u64, u64, Bytes<PAYLOAD_MAX>) {
        if trouble == CRASH {
            rt::crash();
        }
        let began = rt::time();
        let mut out = Bytes::new();
        let (mut found, mut k) = (0, lo);
        while k < hi && found < MAX_FOUND && k - lo <= u16::MAX as u64 {
            if is_odd_prime(k) {
                out.extend(&((k - lo) as u16).to_le_bytes());
                found += 1;
            }
            k += 2;
            if rt::time() - began >= round {
                break;
            }
        }
        (found as u64, k.min(hi), out)
    }
}

fn worker(d: &'static Delivery) {
    // `hang`: keep the continuation and never answer.
    if d.tag == tag!("block") && d.data[3] == HANG {
        let _ = rt::keep(d.reply);
        return;
    }
    Worker.serve(d);
}

// ------------------------------------------------------------ main actor

#[derive(Clone, Copy, PartialEq, Eq)]
enum Is {
    Free,
    /// To be asked (again) from `at` on.
    Waiting,
    /// Asked; an ask task waits for the answer.
    Asked,
    /// All its primes are in.
    Done,
}

/// One block of numbers, `lo..hi`.
#[derive(Clone, Copy)]
struct Slot {
    is: Is,
    lo: u64,
    hi: u64,
    /// The first number not yet tested.
    at: u64,
    /// Primes found, as offsets from `lo`, and how many are printed.
    count: usize,
    shown: usize,
    primes: [u16; MAX_FOUND],
}

const FREE: Slot = Slot { is: Is::Free, lo: 0, hi: 0, at: 0, count: 0, shown: 0, primes: [0; MAX_FOUND] };

struct Main {
    start: Option<Started>,
    workers: Workers,
    n: u64,
    w: usize,
    quiet: bool,
    /// Trouble to make once, on `TROUBLE_BLOCK`.
    trouble: u64,
    /// Worker round and answer deadline, in ticks; when the work started.
    round: u64,
    deadline: u64,
    began: u64,
    /// The next block to hand out, the oldest unprinted one, and the
    /// first block not yet counted in `known`.
    next: u64,
    head: u64,
    counted: u64,
    /// Primes in the blocks below `counted`, with 2.
    known: u64,
    printed: u64,
    last: u64,
    line: [u64; PER_LINE],
    len: usize,
    /// Workers restarted, workers the watchdog stopped.
    restarts: u32,
    timeouts: u32,
    /// Per asker (worker `k / QUEUED`): when its ask went out, 0 if none.
    asked_at: [u64; ASKERS],
    /// Askers waiting for work, and workers found dead but not yet back up.
    idle: usize,
    dead: [bool; MAX_WORKERS],
    /// The badge of the watchdog's `#after`.
    alarm: u64,
    printing: bool,
    /// The arguments are read and the workers asked for.
    running: bool,
    /// The program has answered `#exited`.
    over: bool,
    slots: [Slot; SLOTS],
}

static mut M: Main = Main {
    start: None,
    workers: Workers::new(),
    n: 0,
    w: 0,
    quiet: false,
    trouble: 0,
    round: 1,
    deadline: 1,
    began: 0,
    next: 0,
    head: 0,
    counted: 0,
    known: 1,
    printed: 0,
    last: 0,
    line: [0; PER_LINE],
    len: 0,
    restarts: 0,
    timeouts: 0,
    asked_at: [0; ASKERS],
    idle: 0,
    dead: [false; MAX_WORKERS],
    alarm: 0,
    printing: false,
    running: false,
    over: false,
    slots: [FREE; SLOTS],
};

fn m() -> &'static mut Main {
    // SAFETY: only the main actor (state 0) touches it, one delivery at a
    // time; workers never do.
    unsafe { &mut *core::ptr::addr_of_mut!(M) }
}

/// One asker per request a worker may have out.
const ASKERS: usize = MAX_WORKERS * QUEUED as usize;
/// The askers, the printer and the start-up.
const TASKS: usize = ASKERS + 2;
static mut EXEC: Executor<TASKS, 40> = Executor::new();

fn exec() -> &'static mut Executor<TASKS, 40> {
    // SAFETY: as for `M`.
    unsafe { &mut *core::ptr::addr_of_mut!(EXEC) }
}

static mut TEAM: Team<MAX_WORKERS> = Team::new();

fn team() -> &'static mut Team<MAX_WORKERS> {
    // SAFETY: as for `M`.
    unsafe { &mut *core::ptr::addr_of_mut!(TEAM) }
}

impl Main {
    fn slot(&mut self, block: u64) -> &mut Slot {
        &mut self.slots[(block % SLOTS as u64) as usize]
    }

    /// The next block to ask for: one waiting to be asked again, or a new
    /// one while more primes are needed and the window has room.
    fn next_block(&mut self) -> Option<u64> {
        if let Some(b) = (self.head..self.next).find(|&b| self.slots[(b % SLOTS as u64) as usize].is == Is::Waiting) {
            return Some(b);
        }
        if self.known < self.n && self.next < self.head + SLOTS as u64 {
            let b = self.next;
            self.next += 1;
            let lo = 3 + b * BLOCK;
            *self.slot(b) = Slot { is: Is::Waiting, lo, hi: lo + BLOCK, at: lo, ..FREE };
            return Some(b);
        }
        None
    }

    /// Whether an idle asker could get a block now.
    fn has_work(&self) -> bool {
        (self.head..self.next).any(|b| self.slots[(b % SLOTS as u64) as usize].is == Is::Waiting)
            || (self.known < self.n && self.next < self.head + SLOTS as u64)
    }

    /// Wake idle askers if there is work for them.
    fn wake(&mut self) {
        if self.idle > 0 && self.has_work() {
            exec().notify(WAKE);
        }
    }

    /// The watchdog's round: stop a worker whose ask is older than the
    /// deadline (the team restarts it), and look again in half of one.
    fn watch(&mut self) {
        let now = rt::time();
        for k in 0..ASKERS {
            let at = self.asked_at[k];
            if at != 0 && now - at > self.deadline {
                self.asked_at[k] = 0;
                self.timeouts += 1;
                team().kill(k / QUEUED as usize);
            }
        }
        let m = Message::with(tag!("after"), [self.deadline / 2, tag!("woke")]);
        self.alarm = if self.workers.timer == NO_CAP { 0 } else { rt::send(self.workers.timer, REPLY_NEW, &m).unwrap_or(0) };
    }

    /// File `found` primes from an answer about `block`; true if the
    /// block is complete.
    fn file(&mut self, block: u64, found: u64, next: u64, offsets: &[u8]) {
        let s = self.slot(block);
        let base = s.at - s.lo;
        for c in offsets.chunks_exact(2).take(found as usize) {
            if s.count < MAX_FOUND {
                s.primes[s.count] = (base + u16::from_le_bytes([c[0], c[1]]) as u64) as u16;
                s.count += 1;
            }
        }
        s.at = next.max(s.at + 2).min(s.hi);
        if s.at < s.hi {
            s.is = Is::Waiting;
            return;
        }
        s.is = Is::Done;
        while self.counted < self.next && self.slot(self.counted).is == Is::Done {
            let c = self.slot(self.counted).count as u64;
            self.known += c;
            self.counted += 1;
        }
    }

    /// The oldest block is complete (or there is no block to wait for).
    fn printable(&mut self) -> bool {
        self.printed == 0 || self.printed >= self.n || {
            let h = self.head;
            self.head < self.next && self.slot(h).is == Is::Done
        }
    }

    /// Add `p` to the output; true if that ended a line.
    fn emit(&mut self, p: u64) -> Result<bool, ()> {
        self.printed += 1;
        self.last = p;
        if self.quiet {
            return Ok(false);
        }
        self.line[self.len] = p;
        self.len += 1;
        if self.len == PER_LINE || self.printed == self.n {
            let mut console = self.start.ok_or(())?.console;
            write!(console, "{}\r\n", Spaced(&self.line[..self.len])).map_err(drop)?;
            self.len = 0;
            return Ok(true);
        }
        Ok(false)
    }

    /// Print what is ready, up to `PER_FLUSH` lines.
    fn print_some(&mut self) -> Result<(), ()> {
        let mut lines = 0;
        while lines < PER_FLUSH && self.printed < self.n {
            if self.printed == 0 {
                lines += self.emit(2)? as usize;
                continue;
            }
            let h = self.head;
            if h >= self.next || self.slot(h).is != Is::Done {
                break;
            }
            while lines < PER_FLUSH && self.printed < self.n {
                let s = self.slot(h);
                if s.shown == s.count {
                    break;
                }
                let p = s.lo + s.primes[s.shown] as u64;
                s.shown += 1;
                lines += self.emit(p)? as usize;
            }
            let s = self.slot(h);
            if s.shown == s.count {
                *s = FREE;
                self.head += 1;
            }
        }
        Ok(())
    }
}

/// Asker `k`: ask worker `k / QUEUED` for one block after another, and
/// file the answers, so the worker always has up to `QUEUED` requests.
/// With nothing to ask (no block, or the worker is down) it waits for
/// [`WAKE`]. An ask that failed or broke (the worker died, or the
/// watchdog stopped it because it hangs) leaves the block waiting for
/// another ask.
async fn asker(k: usize) {
    let i = k / QUEUED as usize;
    loop {
        let m = m();
        if m.over {
            return;
        }
        let cap = team().cap(i);
        let block = if cap != NO_CAP && !m.dead[i] { m.next_block() } else { None };
        let Some(block) = block else {
            m.idle += 1;
            notified(WAKE).await;
            m.idle -= 1;
            continue;
        };
        let s = m.slot(block);
        s.is = Is::Asked;
        let (at, hi) = (s.at, s.hi);
        let trouble = if block == TROUBLE_BLOCK { core::mem::take(&mut m.trouble) } else { 0 };
        m.asked_at[k] = rt::time();
        let answer = SieveClient(cap).block(at, hi, m.round, trouble).await;
        // Actor state may have changed during the wait: look again.
        let m = self::m();
        m.asked_at[k] = 0;
        if m.over {
            return;
        }
        match answer {
            Ok((found, next, offsets)) => m.file(block, found, next, &offsets),
            // It died before or while it was asked: wait for its restart.
            Err(CallError::Broken(_) | CallError::Send(_)) => {
                // Unless it is back up already.
                m.dead[i] |= team().cap(i) == cap;
                m.slot(block).is = Is::Waiting;
            }
            Err(CallError::Refused(_)) => return fail("a worker refused a block"),
        }
    }
}

/// Print until the oldest block is incomplete; the handler starts this
/// again when it completes. Ends the program after the last prime.
async fn printer() {
    let m = m();
    m.printing = true;
    while !m.over {
        if m.print_some().is_err() {
            return fail("");
        }
        let Some(start) = m.start else { break };
        if !m.quiet && start.console.flush().await.is_err() {
            return fail("");
        }
        if m.over {
            break;
        }
        if m.printed >= m.n {
            return finish().await;
        }
        if !m.printable() {
            break;
        }
    }
    m.printing = false;
}

/// The last prime is out: report the time, let the workers go, answer.
async fn finish() {
    let m = m();
    let Some(mut start) = m.start else { return };
    let ms = (rt::time() - m.began) * 1000 / start.timebase.max(1);
    rt::println!("pprimes: {} primes with {} worker(s) in {} ms, {} restart(s)", m.n, m.w, ms, m.restarts);
    if m.quiet {
        let _ = write!(start.console, "prime {} is {}: {} worker(s), {} ms\r\n", m.n, m.last, m.w, ms);
    }
    if m.restarts > 0 {
        let _ = write!(start.console, "pprimes: {} worker restart(s), {} time-out(s)\r\n", m.restarts, m.timeouts);
    }
    let _ = start.console.flush().await;
    end(0);
}

/// Stop with `why` on the terminal (nothing if it is empty).
fn fail(why: &str) {
    let m = m();
    if let (Some(mut start), false) = (m.start, why.is_empty()) {
        let _ = write!(start.console, "pprimes: {}\r\n", why);
    }
    end(2);
}

/// Answer `#exited(code)`, stop the workers and drop the capabilities for
/// starting them.
fn end(code: u64) {
    let m = m();
    if m.over {
        return;
    }
    m.over = true;
    team().stop();
    m.workers.drop_caps();
    if let Some(start) = m.start {
        let _ = start.exit(code);
    }
}

/// Read the arguments and start the workers; they come up as
/// `Event::Up`, and get blocks from then on.
async fn begin() {
    let m = m();
    let Some(mut start) = m.start else { return };
    let mut words = start.args.words();
    let n = words.next().and_then(|w| w.parse::<u64>().ok());
    let mut w = m.workers.harts as usize;
    let mut usage = n.is_none();
    for word in words {
        match word.parse::<usize>() {
            _ if word == "quiet" => m.quiet = true,
            _ if word == "crash" => m.trouble = CRASH,
            _ if word == "hang" => m.trouble = HANG,
            Ok(k) if (1..=MAX_WORKERS).contains(&k) => w = k,
            _ => usage = true,
        }
    }
    if usage {
        let _ = write!(start.console, "usage: run pprimes N [WORKERS 1-{}] [quiet] [crash|hang]\r\n", MAX_WORKERS);
        let _ = start.console.flush().await;
        return end(1);
    }
    (m.n, m.w) = (n.unwrap_or(0), w.min(MAX_WORKERS));
    m.round = (start.timebase * ROUND_MS / 1000).max(1);
    m.deadline = start.timebase * DEADLINE_MS / 1000;
    for i in 0..m.w {
        team().add(_start, i as u64 + 1, Restart::Permanent);
    }
    // At most 3 restarts a second.
    team().limit(3, start.timebase);
    if team().start(&m.workers).is_err() {
        let _ = write!(start.console, "pprimes: no capability to start workers with\r\n");
        let _ = start.console.flush().await;
        return end(3);
    }
    m.began = rt::time();
    m.running = true;
    // The askers wait until their workers are up.
    for k in 0..m.w * QUEUED as usize {
        let _ = exec().spawn(asker(k));
    }
    m.watch();
}

/// Numbers separated by spaces.
struct Spaced<'a>(&'a [u64]);

impl fmt::Display for Spaced<'_> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let mut sep = "";
        for n in self.0 {
            write!(f, "{sep}{n}")?;
            sep = " ";
        }
        Ok(())
    }
}

fn handle(state: usize, d: &'static Delivery) {
    if state != 0 {
        return worker(d);
    }
    let m = m();
    if m.alarm != 0 && d.badge == m.alarm && d.kind == kind::REPLY {
        m.alarm = 0;
        if !m.over {
            m.watch();
        }
        return;
    }
    if !exec().deliver(d) {
        if m.workers.take(d) {
            return;
        }
        if m.start.is_none() {
            let Some(Ok(start)) = Started::from(d).map(Started::keep) else { return };
            m.start = Some(start);
            let _ = exec().spawn(begin());
        } else {
            match team().handle(d) {
                Event::None => {}
                Event::Up(i) => m.dead[i] = false,
                // Reported at the end: the kernel log would cut into the
                // lines on the terminal.
                Event::Down { restarting: true, .. } => m.restarts += 1,
                Event::Down { restarting: false, .. } => {}
                Event::GaveUp { .. } => return fail("the workers keep dying"),
            }
        }
    }
    if m.over || !m.running {
        return;
    }
    m.wake();
    if !m.printing && m.printable() {
        let _ = exec().spawn(printer());
    }
}

// What it needs from the root actor: actors of its own and the timer.
rt::manifest!(workers, timer);
rt::entry!(_start, handle);
