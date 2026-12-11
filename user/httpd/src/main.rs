//! A web server on a socket ring (web server design, step 3).
//!
//! One worker actor serves HTTP/1.1 on port 80: `GET` and `HEAD`,
//! keep-alive, static files from the disk's `www/` directory and `/stats`.
//! It talks to the TCP stack through a socket ring (`sockring`) instead of
//! messages, so a connection costs it a 24-byte record and nothing in the
//! kernel.
//!
//! Setup from the root actor: `#start` with caps [memory actor, our
//! domain], `#grant` with caps [the stack, ourselves], `#names` with caps
//! [a name server lookup capability], then `#init` with a continuation.
//! The worker allocates the ring (`#alloc_buf`), shares it with the stack
//! (`#share`, `#attach_ring(80)`), reads every `www/` file from the file
//! system into a file cache (one more buffer), answers `#ok(files)`, and
//! takes completions from then on.
//!
//! Each connection is a small state machine: reading a request, sending a
//! response, closing. A request is parsed in place in its receive chunk; one
//! split over several chunks is put together in one of 128 scratch buffers
//! of 4 KiB (a longer one gets 431). A response is copied into transmit
//! chunks while the connection has under 16 KiB unacknowledged and chunks
//! are free; it resumes when the stack reports bytes acknowledged (`SENT`)
//! or gives chunks back. Step 6: the stack also holds the file cache
//! read-only (`#cache`), so a body of 4 KiB or more goes as one
//! `WRITE_REF` that points into it: the header is the only part copied,
//! and the connection takes its next request once the peer has
//! acknowledged the whole response. A second request that comes before the response
//! is finished waits in the scratch buffer (no pipelining).
#![no_std]
#![no_main]

use core::fmt::Write as _;
use core::sync::atomic::Ordering::Relaxed;

use rt::abi::{kind, rights, tag, CapSlot, Delivery, Error, Message, NO_CAP};
use rt::exec::{ask, ask_buf, Executor, Reply};
use rt::println;
use sockring::{cq, sq, Armed, Consumer, Entry, Producer, Ring, CHUNK, RX_CHUNKS, SQ_LEN, TX_CHUNKS};

const PORT: u64 = 80;
/// Connection numbers the stack hands out (its table size).
const CONNS: usize = 16384;
/// Most bytes a connection may have unacknowledged at the stack.
const SENDBUF: u32 = 16384;
/// Completions taken per handler run.
const BATCH: u32 = 256;
/// Request scratch buffers.
const SCRATCH: usize = 128;
const SCRATCH_SIZE: usize = 4096;
/// Receive pieces that can wait to be given back (each `DATA` is one; the
/// stack completes at most a queue's worth before we take them).
const CONSUMED_MAX: usize = 2 * sockring::CQ_LEN as usize;
/// Files in the cache.
const FILES: usize = 32;

// Connection states.
const FREE: u8 = 0;
const READ: u8 = 1;
const SEND: u8 = 2;
const CLOSING: u8 = 3;
/// Subscribed to `/events`: waits for pushes, reads nothing more.
const EVENTS: u8 = 4;

// Connection flags.
const KEEP: u8 = 1;
const HEAD: u8 = 2;
const HDR_SENT: u8 = 4;
const WAITING: u8 = 8;
/// The body went as a file-cache reference; the response is finished once
/// the peer has acknowledged everything.
const REF: u8 = 16;

/// File bodies at least this long go by reference (`WRITE_REF`) once the
/// stack has the file cache; shorter ones are copied into the response's
/// chunk with the header.
const REF_MIN: u32 = 4096;

/// What a response sends after its header.
const INLINE: u16 = 0xffff;
/// `/events`: a header, then the connection stays open for pushes.
const STREAM: u16 = 0xfffe;

/// One connection: 24 bytes.
#[derive(Clone, Copy)]
#[repr(C)]
struct Conn {
    gen: u16,
    state: u8,
    flags: u8,
    /// File index, or `INLINE` (the whole response fits in one chunk).
    file: u16,
    status: u16,
    /// Scratch buffer + 1 (0 = none) and the bytes in it.
    scratch: u16,
    scratch_len: u16,
    /// Body bytes written so far.
    off: u32,
    /// Bytes written that the peer has not acknowledged yet.
    unacked: u32,
    requests: u32,
}

const NO_CONN: Conn = Conn { gen: 0, state: FREE, flags: 0, file: 0, status: 0, scratch: 0, scratch_len: 0, off: 0, unacked: 0, requests: 0 };

#[derive(Clone, Copy)]
struct File {
    name: [u8; 16],
    name_len: u8,
    off: u32,
    len: u32,
}

struct Httpd {
    memory: CapSlot,
    domain: CapSlot,
    stack: CapSlot,
    me: CapSlot,
    names: CapSlot,
    /// Capability that wakes the stack for our ring.
    wake: CapSlot,
    ring_buf: CapSlot,
    cache_buf: CapSlot,
    base: usize,
    cache: usize,
    /// The stack has a read-only copy of the file cache (`#cache`).
    cache_shared: bool,
    ready: bool,
    more_pending: bool,
    files: [File; FILES],
    nfiles: usize,
    /// Transmit chunks: free list, and the chunk each submission slot
    /// carries (+ 1), to take back once the stack has passed the slot.
    tx_free: [u16; TX_CHUNKS as usize],
    tx_nfree: u32,
    tx_slot: [u16; SQ_LEN as usize],
    reclaimed: u32,
    /// Receive pieces to give back that found the submission queue full.
    consumed: [Entry; CONSUMED_MAX],
    nconsumed: usize,
    /// Connections waiting for transmit chunks or submission slots.
    waiting: [u32; CONNS],
    wait_head: u32,
    wait_tail: u32,
    scratch_free: [u16; SCRATCH],
    nscratch: usize,
    // Counters.
    accepted: u64,
    requests: u64,
    responses: [u64; 6],
    open: u32,
    peak: u32,
    bytes_out: u64,
    wakes_sent: u64,
    wakes_got: u64,
    batches: u64,
    /// `/events` subscribers.
    subscribers: u32,
    /// A push being written: its transmit chunk, length, the next
    /// connection to look at, whether the stack's run has begun, and the
    /// submission slot of the run's last entry (+ 1, or 0 for none yet).
    push_chunk: u16,
    push_len: u32,
    push_next: u32,
    pushing: bool,
    push_last: u32,
    pushes: u64,
    events_out: u64,
    events_dropped: u64,
    /// File bodies sent by reference, and their bytes; bytes copied into
    /// transmit chunks.
    ref_bodies: u64,
    ref_bytes: u64,
    copied_bytes: u64,
}

static mut H: Httpd = Httpd {
    memory: NO_CAP,
    domain: NO_CAP,
    stack: NO_CAP,
    me: NO_CAP,
    names: NO_CAP,
    wake: NO_CAP,
    ring_buf: NO_CAP,
    cache_buf: NO_CAP,
    base: 0,
    cache: 0,
    cache_shared: false,
    ready: false,
    more_pending: false,
    files: [File { name: [0; 16], name_len: 0, off: 0, len: 0 }; FILES],
    nfiles: 0,
    tx_free: [0; TX_CHUNKS as usize],
    tx_nfree: 0,
    tx_slot: [0; SQ_LEN as usize],
    reclaimed: 0,
    consumed: [Entry { op: 0, gen: 0, conn: 0, chunk: 0, len: 0, a: 0, b: 0 }; CONSUMED_MAX],
    nconsumed: 0,
    waiting: [0; CONNS],
    wait_head: 0,
    wait_tail: 0,
    scratch_free: [0; SCRATCH],
    nscratch: 0,
    accepted: 0,
    requests: 0,
    responses: [0; 6],
    open: 0,
    peak: 0,
    bytes_out: 0,
    wakes_sent: 0,
    wakes_got: 0,
    batches: 0,
    subscribers: 0,
    push_chunk: 0,
    push_len: 0,
    push_next: 0,
    pushing: false,
    push_last: 0,
    pushes: 0,
    events_out: 0,
    events_dropped: 0,
    ref_bodies: 0,
    ref_bytes: 0,
    copied_bytes: 0,
};
static mut CONN: [Conn; CONNS] = [NO_CONN; CONNS];
static mut SCRATCH_BUF: [[u8; SCRATCH_SIZE]; SCRATCH] = [[0; SCRATCH_SIZE]; SCRATCH];
static mut EXEC: Executor<2, 64> = Executor::new();

fn h() -> &'static mut Httpd {
    unsafe { &mut *core::ptr::addr_of_mut!(H) }
}
fn conn(i: usize) -> &'static mut Conn {
    unsafe { &mut (*core::ptr::addr_of_mut!(CONN))[i] }
}
fn scratch(s: u16) -> &'static mut [u8; SCRATCH_SIZE] {
    unsafe { &mut (*core::ptr::addr_of_mut!(SCRATCH_BUF))[s as usize - 1] }
}
fn exec() -> &'static mut Executor<2, 64> {
    unsafe { &mut *core::ptr::addr_of_mut!(EXEC) }
}
fn ring() -> Ring {
    // SAFETY: we keep the ring's buffer capability, so it stays mapped.
    unsafe { Ring::at(h().base) }
}
fn ends() -> (Producer, Consumer) {
    ring().server()
}

// ---- Setup ----------------------------------------------------------------

async fn call(target: CapSlot, m: &Message) -> Result<Reply, Error> {
    let d = ask(target, m)?.await;
    if d.kind == kind::BROKEN {
        return Err(Error::Dead);
    }
    if d.tag == tag!("error") {
        return Err(Error::from_code(d.data[0] as i64).unwrap_or(Error::BadCap));
    }
    Ok(d)
}

/// A new buffer of `pages` pages: (capability, address).
async fn alloc_buf(pages: usize) -> Result<(CapSlot, usize), Error> {
    let mut m = Message::with(tag!("alloc_buf"), [pages as u64]);
    m.caps[0] = h().domain;
    let d = call(h().memory, &m).await?;
    Ok((rt::keep(d.caps[0])?, d.data[0] as usize))
}

async fn init(k: CapSlot) {
    let r = setup().await;
    let m = match r {
        Ok(n) => Message::with(tag!("ok"), [n as u64]),
        Err(e) => {
            println!("httpd: setup failed: {:?}", e);
            Message::with(tag!("error"), [e.code() as u64])
        }
    };
    let _ = rt::send(k, NO_CAP, &m);
    if r.is_ok() {
        h().ready = true;
        poll();
    }
}

async fn setup() -> Result<usize, Error> {
    // The ring, and a copy of its capability for the stack.
    let (buf, base) = alloc_buf(sockring::PAGES).await?;
    let s = h();
    s.ring_buf = buf;
    s.base = base;
    for c in 0..TX_CHUNKS {
        s.tx_free[c as usize] = (TX_CHUNKS - 1 - c) as u16;
    }
    s.tx_nfree = TX_CHUNKS;
    for i in 0..SCRATCH {
        s.scratch_free[i] = (SCRATCH - i) as u16;
    }
    s.nscratch = SCRATCH;
    let mut m = Message::with(tag!("share"), [rights::WRITE as u64]);
    m.caps[0] = buf;
    let d = call(h().memory, &m).await?;
    h().ring_buf = rt::keep(d.caps[0])?;
    let mut m = Message::with(tag!("attach_ring"), [PORT]);
    m.caps = [d.caps[1], h().me];
    let d = call(h().stack, &m).await?;
    h().wake = rt::keep(d.caps[0])?;
    let n = load_files().await.unwrap_or(0);
    if n > 0 {
        // Step 6: the stack gets the file cache read-only, so large
        // bodies go by reference instead of through the transmit arena.
        let mut m = Message::with(tag!("share"), [0]);
        m.caps[0] = h().cache_buf;
        let d = call(h().memory, &m).await?;
        h().cache_buf = rt::keep(d.caps[0])?;
        let mut m = Message::new(tag!("cache"));
        m.caps[0] = d.caps[1];
        h().cache_shared = call(h().wake, &m).await.is_ok();
    }
    println!("httpd: serving {} file(s) on port {} through a socket ring", n, PORT);
    Ok(n)
}

/// Read every `www/` file into the file cache.
async fn load_files() -> Result<usize, Error> {
    let fs = rt::nameserver::lookup(h().names, tag!("fs"), false).await?;
    let d = call(fs, &Message::new(tag!("list"))).await?;
    let list = d.payload();
    // `name size` lines.
    let mut total = 0usize;
    let s = h();
    for line in list.split(|&c| c == b'\n') {
        let Some(sp) = line.iter().position(|&c| c == b' ') else { continue };
        let (name, size) = (&line[..sp], &line[sp + 1..]);
        let Some(name) = name.strip_prefix(b"www/") else { continue };
        let size = size.iter().fold(0usize, |a, &c| a * 10 + (c - b'0') as usize);
        if s.nfiles == FILES || name.len() > 16 {
            continue;
        }
        let f = &mut s.files[s.nfiles];
        f.name[..name.len()].copy_from_slice(name);
        f.name_len = name.len() as u8;
        f.off = total as u32;
        f.len = size as u32;
        total += size.next_multiple_of(512);
        s.nfiles += 1;
    }
    if s.nfiles == 0 {
        return Ok(0);
    }
    let (buf, cache) = alloc_buf(total.div_ceil(4096)).await?;
    h().cache_buf = buf;
    h().cache = cache;
    for i in 0..h().nfiles {
        let f = h().files[i];
        let mut path = [0u8; 20];
        path[..4].copy_from_slice(b"www/");
        path[4..4 + f.name_len as usize].copy_from_slice(&f.name[..f.name_len as usize]);
        let d = ask_buf(fs, &Message::new(tag!("open")), &path[..4 + f.name_len as usize])?.await;
        if d.tag != tag!("file") {
            return Err(Error::BadCap);
        }
        let index = d.data[0];
        let mut off = 0u64;
        while off < f.len as u64 {
            let d = call(fs, &Message::with(tag!("read"), [index, off])).await?;
            let data = d.payload();
            if d.tag != tag!("done") || d.data[0] != 0 || data.is_empty() {
                return Err(Error::BadAddr);
            }
            let n = data.len().min((f.len as u64 - off) as usize);
            // SAFETY: inside the cache buffer, which we hold.
            unsafe { core::ptr::copy_nonoverlapping(data.as_ptr(), (cache + f.off as usize + off as usize) as *mut u8, n) };
            off += data.len() as u64;
        }
    }
    let _ = rt::drop_cap(fs);
    Ok(h().nfiles)
}

// ---- The ring ---------------------------------------------------------------

/// Take transmit chunks back from submissions the stack has passed.
fn reclaim() {
    let (p, _) = ends();
    let upto = p.consumed();
    let s = h();
    while s.reclaimed != upto {
        let slot = &mut s.tx_slot[(s.reclaimed % SQ_LEN) as usize];
        if *slot != 0 {
            s.tx_free[s.tx_nfree as usize] = *slot - 1;
            s.tx_nfree += 1;
            *slot = 0;
        }
        s.reclaimed = s.reclaimed.wrapping_add(1);
    }
}

/// Submit `e`; false if the queue is full.
fn submit(e: Entry) -> bool {
    let (mut p, _) = ends();
    let slot = p.next();
    if !p.push(e) {
        return false;
    }
    if e.op == sq::WRITE {
        h().tx_slot[(slot % SQ_LEN) as usize] = e.chunk as u16 + 1;
    }
    true
}

/// The piece of a receive chunk that `DATA` `e` gave is dealt with.
fn give_back(e: &Entry) {
    let c = Entry { op: sq::CONSUMED, ..*e };
    if !submit(c) {
        let s = h();
        s.consumed[s.nconsumed] = c;
        s.nconsumed += 1;
    }
}

fn close(i: usize) {
    let c = conn(i);
    if c.state == EVENTS {
        h().subscribers -= 1;
    }
    let _ = submit(Entry { op: sq::CLOSE, gen: c.gen, conn: i as u32, ..Default::default() });
    c.state = CLOSING;
}

fn free_conn(i: usize) {
    let c = conn(i);
    if c.scratch != 0 {
        let s = h();
        s.scratch_free[s.nscratch] = c.scratch;
        s.nscratch += 1;
    }
    if c.state != FREE {
        h().open -= 1;
    }
    if c.state == EVENTS {
        h().subscribers -= 1;
    }
    c.state = FREE;
    c.scratch = 0;
    c.scratch_len = 0;
}

/// Take completions until the queue is empty or the batch is done, then
/// let the stack know about what we submitted.
fn poll() {
    let s = h();
    if !s.ready {
        return;
    }
    s.batches += 1;
    reclaim();
    // Receive chunks that waited for submission slots.
    while h().nconsumed > 0 {
        let c = h().consumed[h().nconsumed - 1];
        if !submit(c) {
            break;
        }
        h().nconsumed -= 1;
    }
    let (_, mut cqc) = ends();
    let mut taken = 0;
    let mut stalled = false;
    loop {
        // Each completion may need a few submissions.
        let (p, _) = ends();
        if p.room() < 4 || h().nconsumed > 0 {
            stalled = true;
            break;
        }
        if taken == BATCH {
            more();
            break;
        }
        let Some(e) = cqc.pop() else {
            match cqc.arm() {
                Armed::Go => continue,
                Armed::Sleep | Armed::WakeComing => break,
            }
        };
        taken += 1;
        completion(e);
    }
    resume_waiting();
    push_pump();
    if h().wait_head != h().wait_tail || stalled || h().pushing {
        // Short of chunks or slots: the stack wakes us once it has taken
        // submissions. If it took some meanwhile, go on now.
        let rg = ring();
        let hd = rg.header();
        hd.sq_room_armed.0.swap(1, core::sync::atomic::Ordering::SeqCst);
        core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
        let (p, _) = ends();
        if p.consumed() != h().reclaimed && hd.sq_room_armed.0.swap(0, core::sync::atomic::Ordering::SeqCst) != 0 {
            more();
        }
    }
    let r = ring();
    let (p, _) = ends();
    let wake = (taken > 0 && r.room_wake_needed()) | p.wake_needed();
    if wake {
        let s = h();
        s.wakes_sent += 1;
        r.header().server_wakes.0.fetch_add(1, Relaxed);
        let _ = rt::send(s.wake, NO_CAP, &Message::new(tag!("ring")));
    }
}

/// Come back for the rest in a handler run of its own.
fn more() {
    let s = h();
    if !s.more_pending && rt::send(s.me, NO_CAP, &Message::new(tag!("more"))).is_ok() {
        s.more_pending = true;
    }
}

fn completion(e: Entry) {
    let i = e.conn as usize;
    if i >= CONNS {
        return;
    }
    match e.op {
        cq::ACCEPTED => {
            if conn(i).state != FREE {
                // An earlier connection with this number we never heard
                // the end of.
                free_conn(i);
            }
            let s = h();
            s.accepted += 1;
            s.open += 1;
            s.peak = s.peak.max(s.open);
            *conn(i) = Conn { gen: e.gen, state: READ, ..NO_CONN };
        }
        cq::DATA => {
            if e.chunk >= RX_CHUNKS || e.a as usize + e.len as usize > CHUNK {
                return;
            }
            let c = conn(i);
            if c.gen != e.gen || c.state == FREE || c.state == CLOSING {
                return give_back(&e);
            }
            // SAFETY: a piece of a receive chunk the stack handed us.
            let data = unsafe { core::slice::from_raw_parts(ring().rx(e.chunk).add(e.a as usize), e.len as usize) };
            received(i, data);
            give_back(&e);
        }
        cq::SENT => {
            let c = conn(i);
            if c.gen == e.gen && c.state != FREE {
                c.unacked = c.unacked.saturating_sub(e.len);
                if c.state == SEND {
                    pump(i);
                }
            }
        }
        cq::CLOSED => {
            let c = conn(i);
            if c.gen == e.gen && c.state != FREE {
                if c.state != CLOSING {
                    close(i);
                }
                free_conn(i);
            }
        }
        _ => {}
    }
}

fn wait(i: usize) {
    let c = conn(i);
    if c.flags & WAITING == 0 {
        c.flags |= WAITING;
        let s = h();
        s.waiting[s.wait_tail as usize % CONNS] = i as u32;
        s.wait_tail = s.wait_tail.wrapping_add(1);
    }
}

fn resume_waiting() {
    let n = h().wait_tail.wrapping_sub(h().wait_head);
    for _ in 0..n {
        if h().tx_nfree == 0 {
            return;
        }
        let s = h();
        let i = s.waiting[s.wait_head as usize % CONNS] as usize;
        s.wait_head = s.wait_head.wrapping_add(1);
        conn(i).flags &= !WAITING;
        if conn(i).state == SEND {
            pump(i);
        }
    }
}

// ---- HTTP -------------------------------------------------------------------

/// Bytes for connection `i` arrived.
fn received(i: usize, data: &[u8]) {
    let c = conn(i);
    if c.state == EVENTS {
        // A subscriber has nothing more to say.
        return;
    }
    if c.scratch == 0 && c.state == READ {
        if let Some(end) = request_end(data) {
            request(i, &data[..end]);
            return keep_rest(i, &data[end..]);
        }
    }
    keep_rest(i, data);
    if conn(i).state == READ {
        next_request(i);
    }
}

/// Keep bytes that are not (yet) a whole request in the scratch buffer.
fn keep_rest(i: usize, data: &[u8]) {
    if data.is_empty() {
        return;
    }
    let c = conn(i);
    if c.state == CLOSING || c.state == FREE {
        return;
    }
    if c.scratch == 0 {
        let s = h();
        if s.nscratch == 0 {
            return error(i, 431, false);
        }
        s.nscratch -= 1;
        c.scratch = s.scratch_free[s.nscratch];
        c.scratch_len = 0;
    }
    let len = c.scratch_len as usize;
    if len + data.len() > SCRATCH_SIZE {
        return error(i, 431, false);
    }
    scratch(c.scratch)[len..len + data.len()].copy_from_slice(data);
    c.scratch_len += data.len() as u16;
}

/// Serve a request waiting in the scratch buffer, if one is complete.
fn next_request(i: usize) {
    let c = conn(i);
    if c.scratch == 0 || c.state != READ {
        return;
    }
    let buf = scratch(c.scratch);
    let len = c.scratch_len as usize;
    let Some(end) = request_end(&buf[..len]) else { return };
    let mut req = [0u8; SCRATCH_SIZE];
    req[..end].copy_from_slice(&buf[..end]);
    buf.copy_within(end..len, 0);
    c.scratch_len = (len - end) as u16;
    if c.scratch_len == 0 {
        let s = h();
        s.scratch_free[s.nscratch] = c.scratch;
        s.nscratch += 1;
        c.scratch = 0;
    }
    request(i, &req[..end]);
}

fn request_end(b: &[u8]) -> Option<usize> {
    b.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4)
}

fn eq_nocase(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.eq_ignore_ascii_case(y))
}

/// A whole request (through the blank line).
fn request(i: usize, req: &[u8]) {
    h().requests += 1;
    conn(i).requests += 1;
    let mut lines = req.split(|&c| c == b'\n').map(|l| l.strip_suffix(b"\r").unwrap_or(l));
    let first = lines.next().unwrap_or(&[]);
    let mut parts = first.split(|&c| c == b' ').filter(|p| !p.is_empty());
    let (Some(method), Some(path), Some(version)) = (parts.next(), parts.next(), parts.next()) else {
        return error(i, 400, false);
    };
    let v11 = version == b"HTTP/1.1";
    if !v11 && version != b"HTTP/1.0" {
        return error(i, 505, false);
    }
    let mut keep = v11;
    for l in lines {
        let Some(colon) = l.iter().position(|&c| c == b':') else { continue };
        if eq_nocase(&l[..colon], b"connection") {
            let v = l[colon + 1..].trim_ascii();
            if eq_nocase(v, b"close") {
                keep = false;
            } else if eq_nocase(v, b"keep-alive") {
                keep = true;
            }
        }
    }
    let head = method == b"HEAD";
    if !head && method != b"GET" {
        return error(i, 405, keep);
    }
    let path = path.split(|&c| c == b'?').next().unwrap_or(path);
    let c = conn(i);
    c.flags = if keep { KEEP } else { 0 } | if head { HEAD } else { 0 };
    c.off = 0;
    c.status = 200;
    c.state = SEND;
    if path == b"/stats" {
        c.file = INLINE;
    } else if path == b"/events" && !head {
        c.file = STREAM;
    } else {
        let name = if path == b"/" { &b"index.html"[..] } else { path.strip_prefix(b"/").unwrap_or(path) };
        let s = h();
        match s.files[..s.nfiles].iter().position(|f| &f.name[..f.name_len as usize] == name) {
            Some(f) => c.file = f as u16,
            None => {
                c.status = 404;
                c.file = INLINE;
            }
        }
    }
    pump(i);
}

fn error(i: usize, status: u16, keep: bool) {
    let c = conn(i);
    c.flags = if keep { KEEP } else { 0 };
    c.status = status;
    c.file = INLINE;
    c.off = 0;
    c.state = SEND;
    pump(i);
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        431 => "Request Header Fields Too Large",
        _ => "HTTP Version Not Supported",
    }
}

fn content_type(name: &[u8]) -> &'static str {
    if name.ends_with(b".html") {
        "text/html; charset=utf-8"
    } else if name.ends_with(b".txt") {
        "text/plain; charset=utf-8"
    } else if name.ends_with(b".css") {
        "text/css"
    } else if name.ends_with(b".js") {
        "text/javascript"
    } else {
        "application/octet-stream"
    }
}

/// Formats into a transmit chunk.
struct Out<'a> {
    buf: &'a mut [u8],
    len: usize,
}

impl core::fmt::Write for Out<'_> {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let n = s.len().min(self.buf.len() - self.len);
        self.buf[self.len..self.len + n].copy_from_slice(&s.as_bytes()[..n]);
        self.len += n;
        Ok(())
    }
}

fn header(out: &mut Out, status: u16, len: usize, ctype: &str, keep: bool) {
    let _ = write!(
        out,
        "HTTP/1.1 {} {}\r\nServer: stage-httpd\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: {}\r\n\r\n",
        status,
        reason(status),
        ctype,
        len,
        if keep { "keep-alive" } else { "close" }
    );
}

/// The text of `/stats`, or of an error page.
fn inline_body(status: u16, out: &mut Out) {
    if status != 200 {
        let _ = writeln!(out, "{} {}", status, reason(status));
        return;
    }
    let s = h();
    let rg = ring();
    let hd = rg.header();
    let _ = writeln!(out, "connections: {} open, at most {} at once, {} accepted", s.open, s.peak, s.accepted);
    let _ = writeln!(out, "requests: {}", s.requests);
    let _ = writeln!(
        out,
        "responses: {} 200, {} 404, {} 4xx other, {} 431, {} 505",
        s.responses[0], s.responses[1], s.responses[2], s.responses[3], s.responses[4]
    );
    let _ = writeln!(out, "bytes sent: {}", s.bytes_out);
    let _ = writeln!(
        out,
        "file bodies: {} by reference ({} bytes), {} bytes copied into transmit chunks",
        s.ref_bodies, s.ref_bytes, s.copied_bytes
    );
    let _ = writeln!(out, "ring: {} transmit chunk(s) free of {}, {} handler run(s)", s.tx_nfree, TX_CHUNKS, s.batches);
    let _ = writeln!(
        out,
        "wake-ups: {} from the stack, {} to the stack",
        hd.stack_wakes.0.load(Relaxed),
        hd.server_wakes.0.load(Relaxed)
    );
    let _ = writeln!(out, "scratch buffers: {} free of {}", s.nscratch, SCRATCH);
    let _ = writeln!(out, "events: {} subscriber(s), {} push(es), {} event(s) written, {} dropped", s.subscribers, s.pushes, s.events_out, s.events_dropped);
}

fn count(status: u16) {
    let k = match status {
        200 => 0,
        404 => 1,
        431 => 3,
        505 => 4,
        _ => 2,
    };
    h().responses[k] += 1;
}

/// Write as much of connection `i`'s response as chunks and its window
/// allow.
fn pump(i: usize) {
    loop {
        let c = conn(i);
        if c.state != SEND {
            return;
        }
        if c.flags & REF != 0 {
            // Nothing more may go to the stack until the reference is
            // acknowledged.
            if c.unacked > 0 {
                return;
            }
            c.flags &= !(REF | HDR_SENT);
            c.state = READ;
            next_request(i);
            return;
        }
        if c.unacked + CHUNK as u32 > SENDBUF {
            // The stack will report acknowledged bytes.
            return;
        }
        let (p, _) = ends();
        if h().tx_nfree == 0 || p.room() < 2 {
            return wait(i);
        }
        let s = h();
        s.tx_nfree -= 1;
        let chunk = s.tx_free[s.tx_nfree as usize] as u32;
        // SAFETY: a free transmit chunk; the stack reads it only once we
        // submit it.
        let buf = unsafe { core::slice::from_raw_parts_mut(ring().tx(chunk), CHUNK) };
        let mut out = Out { buf, len: 0 };
        let keep = c.flags & KEEP != 0;
        let head = c.flags & HEAD != 0;
        let mut done;
        if c.file == STREAM {
            let _ = write!(
                out,
                "HTTP/1.1 200 OK\r\nServer: stage-httpd\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: keep-alive\r\n\r\n"
            );
            count(200);
            let len = out.len as u32;
            let ok = submit(Entry { op: sq::WRITE, gen: c.gen, conn: i as u32, chunk, len, ..Default::default() });
            debug_assert!(ok);
            c.unacked += len;
            h().bytes_out += len as u64;
            c.state = EVENTS;
            h().subscribers += 1;
            return;
        } else if c.file == INLINE {
            // The whole response in one chunk.
            let mut body = [0u8; 1536];
            let mut b = Out { buf: &mut body, len: 0 };
            inline_body(c.status, &mut b);
            let n = b.len;
            let ctype = "text/plain; charset=utf-8";
            header(&mut out, c.status, n, ctype, keep);
            if !head {
                let room = out.buf.len() - out.len;
                let n = n.min(room);
                out.buf[out.len..out.len + n].copy_from_slice(&body[..n]);
                out.len += n;
            }
            count(c.status);
            done = true;
        } else {
            let f = h().files[c.file as usize];
            if c.flags & HDR_SENT == 0 {
                header(&mut out, 200, f.len as usize, content_type(&f.name[..f.name_len as usize]), keep);
                c.flags |= HDR_SENT;
                count(200);
            }
            done = head;
            let rest = f.len - c.off;
            if !head && h().cache_shared && rest >= REF_MIN {
                // The header (if any) from a chunk, the body by reference.
                let hlen = out.len as u32;
                if hlen > 0 {
                    let ok = submit(Entry { op: sq::WRITE, gen: c.gen, conn: i as u32, chunk, len: hlen, ..Default::default() });
                    debug_assert!(ok);
                } else {
                    let s = h();
                    s.tx_free[s.tx_nfree as usize] = chunk as u16;
                    s.tx_nfree += 1;
                }
                let ok = submit(Entry { op: sq::WRITE_REF, gen: c.gen, conn: i as u32, len: rest, a: (f.off + c.off) as u64, ..Default::default() });
                debug_assert!(ok);
                c.unacked += hlen + rest;
                c.off = f.len;
                let s = h();
                s.bytes_out += (hlen + rest) as u64;
                s.ref_bodies += 1;
                s.ref_bytes += rest as u64;
                if c.flags & KEEP != 0 {
                    c.flags |= REF;
                } else {
                    c.flags &= !HDR_SENT;
                    close(i);
                }
                return;
            }
            if !head {
                let n = (f.len - c.off).min((CHUNK - out.len) as u32) as usize;
                // SAFETY: inside the file cache.
                let src = unsafe { core::slice::from_raw_parts((h().cache + (f.off + c.off) as usize) as *const u8, n) };
                out.buf[out.len..out.len + n].copy_from_slice(src);
                out.len += n;
                c.off += n as u32;
                h().copied_bytes += n as u64;
                done = c.off == f.len;
            }
        }
        let len = out.len as u32;
        let ok = submit(Entry { op: sq::WRITE, gen: c.gen, conn: i as u32, chunk, len, ..Default::default() });
        debug_assert!(ok);
        c.unacked += len;
        h().bytes_out += len as u64;
        if done {
            c.flags &= !HDR_SENT;
            if c.flags & KEEP != 0 {
                c.state = READ;
                next_request(i);
            } else {
                close(i);
            }
            return;
        }
    }
}

// ---- Pushes ------------------------------------------------------------------

/// `#push(text)`: write `data: text` as one event into one transmit chunk,
/// to go to every subscriber. Returns the subscribers it goes to, or
/// `None` while an earlier push is still being written or no chunk is
/// free.
fn push_start(text: &[u8]) -> Option<u32> {
    let s = h();
    if !s.ready || s.pushing {
        return None;
    }
    reclaim();
    if s.tx_nfree == 0 {
        return None;
    }
    s.tx_nfree -= 1;
    let chunk = s.tx_free[s.tx_nfree as usize];
    // SAFETY: a free transmit chunk; the stack reads it only once we
    // submit it.
    let buf = unsafe { core::slice::from_raw_parts_mut(ring().tx(chunk as u32), CHUNK) };
    let mut out = Out { buf, len: 0 };
    let _ = out.write_str("data: ");
    // One line of text: an event's data ends at a line break.
    for &b in text.iter().take(CHUNK - 16) {
        let b = if b == b'\n' || b == b'\r' { b' ' } else { b };
        if out.len < CHUNK - 2 {
            out.buf[out.len] = b;
            out.len += 1;
        }
    }
    let _ = out.write_str("\n\n");
    s.push_chunk = chunk;
    s.push_len = out.len as u32;
    s.push_next = 0;
    s.push_last = 0;
    s.pushing = true;
    s.pushes += 1;
    Some(s.subscribers)
}

/// Go on writing the push: one `WRITE_SHARED` per subscriber while the
/// submission queue has room. The chunk comes back once the stack has
/// passed the last of them.
fn push_pump() {
    let s = h();
    if !s.pushing {
        return;
    }
    let len = s.push_len;
    while (s.push_next as usize) < CONNS {
        let (p, _) = ends();
        if p.room() < 8 {
            // The stack wakes us once it has taken submissions.
            return;
        }
        let i = s.push_next as usize;
        let c = conn(i);
        if c.state == EVENTS {
            if c.unacked + len > SENDBUF {
                // It has not read the last ones: it misses this one.
                s.events_dropped += 1;
            } else {
                let slot = p.next();
                let e = Entry { op: sq::WRITE_SHARED, gen: c.gen, conn: i as u32, chunk: s.push_chunk as u32, len, a: (s.push_last != 0) as u64, ..Default::default() };
                let (mut p, _) = ends();
                if !p.push(e) {
                    return;
                }
                s.push_last = slot + 1;
                c.unacked += len;
                s.bytes_out += len as u64;
                s.events_out += 1;
            }
        }
        s.push_next += 1;
    }
    // Done: the chunk is free once the stack has passed the last entry.
    s.pushing = false;
    let last = s.push_last;
    if last != 0 && (last - 1).wrapping_sub(s.reclaimed) as i32 >= 0 {
        // Not passed yet: `reclaim` frees it with that slot.
        s.tx_slot[((last - 1) % SQ_LEN) as usize] = s.push_chunk + 1;
    } else {
        s.tx_free[s.tx_nfree as usize] = s.push_chunk;
        s.tx_nfree += 1;
    }
}

// ---- The actor --------------------------------------------------------------

fn httpd(_state: usize, d: &'static Delivery) {
    if exec().deliver(d) {
        return;
    }
    let s = h();
    match d.tag {
        t if t == tag!("ring") => {
            s.wakes_got += 1;
            poll();
        }
        t if t == tag!("more") && d.badge == 0 => {
            s.more_pending = false;
            poll();
        }
        t if t == tag!("push") => {
            // SAFETY: the payload belongs to this delivery.
            let n = push_start(unsafe { d.payload() });
            let r = match n {
                Some(n) => Message::with(tag!("ok"), [n as u64]),
                None => Message::with(tag!("error"), [Error::Full.code() as u64]),
            };
            let _ = rt::send(d.reply, NO_CAP, &r);
            poll();
        }
        // From the supervisor (the only holder of our unbadged
        // capability): fault on purpose, to try out a restart.
        t if t == tag!("crash") && d.badge == 0 && d.is_request() => {
            rt::println!("httpd: crashing on request");
            rt::crash();
        }
        t if t == tag!("start") => {
            s.memory = rt::keep(d.caps[0]).expect("memory cap");
            s.domain = rt::keep(d.caps[1]).expect("domain cap");
        }
        t if t == tag!("grant") => {
            s.stack = rt::keep(d.caps[0]).expect("stack cap");
            s.me = rt::keep(d.caps[1]).expect("own cap");
        }
        t if t == tag!("names") => {
            s.names = rt::keep(d.caps[0]).expect("names cap");
        }
        t if t == tag!("init") => {
            let k = rt::keep(d.reply).expect("init continuation");
            let _ = exec().spawn(init(k));
        }
        _ => {}
    }
}

rt::entry!(_start, httpd);
