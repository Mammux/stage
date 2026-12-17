//! `run pprimes N [WORKERS] [quiet]`: the first N primes, ten to a line,
//! exactly as `primes` prints them, found by worker actors that run on
//! several harts at once.
//!
//! The program's main actor starts `WORKERS` actors (one per hart by
//! default) in its own domain with the capabilities of `Setup::Workers`.
//! It cuts the numbers into blocks of [`BLOCK`] and keeps [`QUEUED`]
//! blocks asked of each worker. A worker tests what it is asked for, for
//! at most [`ROUND_MS`], and answers with the primes it found and where it
//! stopped; the main actor asks it again for the rest of an unfinished
//! block. Answers come back in any order: the main actor keeps up to
//! [`SLOTS`] blocks and prints a block once all blocks below it are
//! printed, flushing the console every [`PER_FLUSH`] lines. It hands out
//! no block more than `SLOTS` past the oldest unprinted one, so a slow
//! worker holds up the others rather than filling memory.
//!
//! Worker answers are not waited for in a task: they reach the main
//! actor's handler, which files them and starts the printing task when
//! the oldest block is complete. Only the printing task waits, for the
//! console's `#flush`.
//!
//! With `quiet`, only the last prime and the time it took are printed.
//! The time also goes to the kernel log either way.
#![no_std]
#![no_main]

use core::fmt::{self, Write};

use rt::abi::{kind, tag, CapSlot, Delivery, Message, NO_CAP, PAYLOAD_MAX, REPLY_NEW};
use rt::exec::Executor;
use rt::program::{Started, Workers};

const PER_LINE: usize = 10;
/// Most workers, whatever the argument or the number of harts.
const MAX_WORKERS: usize = 8;
/// Blocks asked of a worker at a time, so that it has the next one in
/// its mailbox while its last answer travels.
const QUEUED: usize = 2;
/// Blocks kept between the oldest unprinted block and the newest asked.
const SLOTS: usize = 4 * MAX_WORKERS;
/// Numbers in a block. The first block, from 3, holds 564 primes; no
/// block holds more, so a block's primes fit one answer.
const BLOCK: u64 = 4096;
/// Longest a worker tests before it answers: well inside the 20 ms slice.
const ROUND_MS: u64 = 4;
/// Lines printed between two console flushes (the console relay keeps
/// 16 KiB for a peer's program).
const PER_FLUSH: usize = 100;
/// Primes in one answer: 16-bit offsets in a payload.
const MAX_FOUND: usize = PAYLOAD_MAX / 2;

/// Whether odd `n` is a prime, by trial division with odd divisors.
fn is_odd_prime(n: u64) -> bool {
    n >= 3 && (1..).map(|i| 2 * i + 1).take_while(|k| k * k <= n).all(|k| n % k != 0)
}

// ---------------------------------------------------------------- workers

/// A worker's handler: `#block(lo, hi, round)` tests the odd numbers
/// from `lo` (odd) up to `hi` for at most `round` ticks and answers
/// `#primes(count, next)`, with the primes as 16-bit offsets from `lo`
/// in the payload and `next` the first number it did not test. A worker
/// touches no statics, so workers can run at the same time on any harts.
fn worker(d: &Delivery) {
    if d.tag != tag!("block") || d.kind != kind::REQUEST {
        return;
    }
    let (lo, hi, round) = (d.data[0], d.data[1], d.data[2]);
    let began = rt::time();
    let mut out = [0u8; PAYLOAD_MAX];
    let (mut found, mut k) = (0, lo);
    while k < hi && found < MAX_FOUND && k - lo <= u16::MAX as u64 {
        if is_odd_prime(k) {
            out[2 * found..2 * found + 2].copy_from_slice(&((k - lo) as u16).to_le_bytes());
            found += 1;
        }
        k += 2;
        if rt::time() - began >= round {
            break;
        }
    }
    let m = Message::with(tag!("primes"), [found as u64, k.min(hi)]);
    let _ = rt::send_buf_done(d.reply, NO_CAP, &m, &out[..2 * found]);
}

// ------------------------------------------------------------ main actor

#[derive(Clone, Copy, PartialEq, Eq)]
enum Is {
    Free,
    /// Asked of `worker`, answer under `badge`, from `at` on.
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
    badge: u64,
    worker: usize,
    /// Primes found, as offsets from `lo`, and how many are printed.
    count: usize,
    shown: usize,
    primes: [u16; MAX_FOUND],
}

const FREE: Slot = Slot { is: Is::Free, lo: 0, hi: 0, at: 0, badge: 0, worker: 0, count: 0, shown: 0, primes: [0; MAX_FOUND] };

struct Main {
    start: Option<Started>,
    workers: Workers,
    caps: [CapSlot; MAX_WORKERS],
    queued: [usize; MAX_WORKERS],
    w: usize,
    n: u64,
    quiet: bool,
    /// Worker round, in ticks; when the work started.
    round: u64,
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
    /// The program has answered `#exited`.
    over: bool,
    slots: [Slot; SLOTS],
}

static mut M: Main = Main {
    start: None,
    workers: Workers::new(),
    caps: [NO_CAP; MAX_WORKERS],
    queued: [0; MAX_WORKERS],
    w: 0,
    n: 0,
    quiet: false,
    round: 1,
    began: 0,
    next: 0,
    head: 0,
    counted: 0,
    known: 1,
    printed: 0,
    last: 0,
    line: [0; PER_LINE],
    len: 0,
    over: false,
    slots: [FREE; SLOTS],
};

fn m() -> &'static mut Main {
    // SAFETY: only the main actor (state 0) touches it, one delivery at a
    // time; workers never do.
    unsafe { &mut *core::ptr::addr_of_mut!(M) }
}

static mut EXEC: Executor<1, 512> = Executor::new();

fn exec() -> &'static mut Executor<1, 512> {
    // SAFETY: as for `M`.
    unsafe { &mut *core::ptr::addr_of_mut!(EXEC) }
}

impl Main {
    fn slot(&mut self, block: u64) -> &mut Slot {
        &mut self.slots[(block % SLOTS as u64) as usize]
    }

    /// Ask worker `i` for the rest of `block`.
    fn ask(&mut self, block: u64, i: usize) -> Result<(), &'static str> {
        let (cap, round) = (self.caps[i], self.round);
        let s = self.slot(block);
        let msg = Message::with(tag!("block"), [s.at, s.hi, round]);
        let badge = rt::send(cap, REPLY_NEW, &msg).map_err(|_| "a worker cannot be reached")?;
        (s.is, s.badge, s.worker) = (Is::Asked, badge, i);
        self.queued[i] += 1;
        Ok(())
    }

    /// Give worker `i` new blocks, up to `QUEUED`, while more primes are
    /// needed and the window has room.
    fn hand_out(&mut self, i: usize) -> Result<(), &'static str> {
        while self.queued[i] < QUEUED && self.known < self.n && self.next < self.head + SLOTS as u64 {
            let b = self.next;
            self.next += 1;
            let lo = 3 + b * BLOCK;
            *self.slot(b) = Slot { lo, hi: lo + BLOCK, at: lo, ..FREE };
            self.ask(b, i)?;
        }
        Ok(())
    }

    fn hand_out_all(&mut self) -> Result<(), &'static str> {
        (0..self.w).try_for_each(|i| self.hand_out(i))
    }

    /// File a worker's answer; false if it is not one.
    fn answer(&mut self, d: &Delivery) -> Result<bool, &'static str> {
        let Some(b) = (self.head..self.next).find(|&b| {
            let s = self.slot(b);
            s.is == Is::Asked && s.badge == d.badge
        }) else {
            return Ok(false);
        };
        if d.kind != kind::REPLY || d.tag != tag!("primes") {
            return Err("a worker died");
        }
        // SAFETY: the payload belongs to this delivery and is read now.
        let payload = unsafe { d.payload() };
        let s = self.slot(b);
        let base = s.at - s.lo;
        let found = (d.data[0] as usize).min(payload.len() / 2);
        for c in payload[..2 * found].chunks_exact(2) {
            if s.count < MAX_FOUND {
                s.primes[s.count] = (base + u16::from_le_bytes([c[0], c[1]]) as u64) as u16;
                s.count += 1;
            }
        }
        s.at = d.data[1].max(s.at + 2).min(s.hi);
        let (i, rest) = (s.worker, s.at < s.hi);
        if !rest {
            s.is = Is::Done;
        }
        self.queued[i] -= 1;
        if rest {
            self.ask(b, i)?;
        } else {
            while self.counted < self.next && self.slot(self.counted).is == Is::Done {
                let c = self.slot(self.counted).count as u64;
                self.known += c;
                self.counted += 1;
            }
        }
        self.hand_out(i)?;
        Ok(true)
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
    fn print_some(&mut self) -> Result<(), &'static str> {
        let mut lines = 0;
        while lines < PER_FLUSH && self.printed < self.n {
            if self.printed == 0 {
                lines += self.emit(2).map_err(|_| "")? as usize;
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
                lines += self.emit(p).map_err(|_| "")? as usize;
            }
            let s = self.slot(h);
            if s.shown == s.count {
                *s = FREE;
                self.head += 1;
                self.hand_out_all()?;
            }
        }
        Ok(())
    }
}

/// Print until the oldest block is incomplete; the handler starts this
/// again when it completes. Ends the program after the last prime.
async fn printer() {
    let m = m();
    while !m.over {
        if let Err(why) = m.print_some() {
            return fail(why);
        }
        let Some(start) = m.start else { return };
        if !m.quiet && start.console.flush().await.is_err() {
            return fail("");
        }
        if m.over {
            return;
        }
        if m.printed >= m.n {
            return finish().await;
        }
        if !m.printable() {
            return;
        }
    }
}

/// The last prime is out: report the time, let the workers go, answer.
async fn finish() {
    let m = m();
    let Some(mut start) = m.start else { return };
    let ms = (rt::time() - m.began) * 1000 / start.timebase.max(1);
    rt::println!("pprimes: {} primes with {} worker(s) in {} ms", m.n, m.w, ms);
    if m.quiet {
        let _ = write!(start.console, "prime {} is {}: {} worker(s), {} ms\r\n", m.n, m.last, m.w, ms);
        let _ = start.console.flush().await;
    }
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

/// Answer `#exited(code)` and drop the workers (they end once nothing
/// refers to them) and the capabilities for starting them.
fn end(code: u64) {
    let m = m();
    if m.over {
        return;
    }
    m.over = true;
    for c in m.caps.iter_mut().filter(|c| **c != NO_CAP) {
        let _ = rt::drop_cap(*c);
        *c = NO_CAP;
    }
    m.workers.drop_caps();
    if let Some(start) = m.start {
        let _ = start.exit(code);
    }
}

/// Start the workers and hand out the first blocks.
async fn begin() {
    let m = m();
    let Some(mut start) = m.start else { return };
    let mut words = start.args.words();
    let n = words.next().and_then(|w| w.parse::<u64>().ok());
    let mut w = m.workers.harts as usize;
    let mut quiet = false;
    let mut usage = n.is_none();
    for word in words {
        match word.parse::<usize>() {
            _ if word == "quiet" => quiet = true,
            Ok(k) if (1..=MAX_WORKERS).contains(&k) => w = k,
            _ => usage = true,
        }
    }
    if usage {
        let _ = write!(start.console, "usage: run pprimes N [WORKERS 1-{}] [quiet]\r\n", MAX_WORKERS);
        let _ = start.console.flush().await;
        return end(1);
    }
    if !m.workers.ready() {
        let _ = write!(start.console, "pprimes: no capability to start workers with\r\n");
        let _ = start.console.flush().await;
        return end(3);
    }
    (m.n, m.w, m.quiet) = (n.unwrap_or(0), w.min(MAX_WORKERS), quiet);
    m.round = (start.timebase * ROUND_MS / 1000).max(1);
    let entry = _start as *const () as u64;
    for i in 0..m.w {
        match m.workers.start(entry, i as u64 + 1).await {
            Ok(c) => m.caps[i] = c,
            Err(_) => return fail("could not start the workers"),
        }
    }
    m.began = rt::time();
    if let Err(why) = m.hand_out_all() {
        return fail(why);
    }
    // Nothing to wait for (N is 0 or 1): print now.
    if m.next == 0 {
        printer().await;
    }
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
    if exec().deliver(d) {
        return;
    }
    let m = m();
    if m.workers.take(d) {
        return;
    }
    if m.start.is_none() {
        let Some(Ok(start)) = Started::from(d).map(Started::keep) else { return };
        m.start = Some(start);
        let _ = exec().spawn(begin());
        return;
    }
    if m.over {
        return;
    }
    match m.answer(d) {
        Err(why) => fail(why),
        Ok(true) if exec().idle() && m.printable() => {
            let _ = exec().spawn(printer());
        }
        Ok(_) => {}
    }
}

rt::entry!(_start, handle);
