//! The file system actor: read-only over a flat archive in milestone 7,
//! writable since direction 13, over the copy-on-write format in
//! `abi::disk`.
//!
//! `#start(timebase_hz)` with caps [name server lookup capability, its own
//! capability (unbadged, SEND and GRANT)] and a continuation: the actor
//! looks the block driver up by name (direction 11), reads the superblock
//! and both directory slots, mounts the newer valid one and answers
//! `#ok(files)`.
//!
//! The block driver can be restarted under a new actor by its supervisor.
//! When a send to it fails with `Dead`, the file system looks `blk` up
//! again (waiting until it is registered) and sends the request to the new
//! driver. Reads that were already at the old driver were the caller's:
//! their continuations break with `HolderDead`. `#crash` through the
//! unbadged capability faults on purpose, to try out supervision.
//!
//! Reading, through any capability:
//!
//! - `#open` + name payload, with a continuation: `#file(index, size)`, or
//!   `#error` if there is no such file. The index names this version of
//!   the file: once the file is replaced or removed, reads with it fail
//!   with `#error(Dead)`.
//! - `#read(index, offset)` with a continuation, `offset` a multiple of 512:
//!   the actor turns it into a `#read(sector, count)` to the block driver
//!   and passes the caller's continuation along, so the driver answers the
//!   caller directly with `#done(status, sector)` and up to 2 KiB of data.
//!   The last chunk is padded to a whole sector; the caller knows the size.
//! - `#list` with a continuation: `#files(count, free bytes)` whose payload
//!   lists one `name size` per line.
//!
//! Writing (direction 13), only through a capability whose badge has
//! `abi::fs::WRITE` (or none, root's own), else `#error(BadCap)`:
//!
//! - `#create` + name payload, with a continuation: `#writer(room)` with
//!   caps[0] = a handle capability for a new, empty version of that file,
//!   and the bytes it can hold (the largest free run of sectors). Up to
//!   four files are written at once; a fifth `#create` takes the place of
//!   a writer that has been idle for 30 s, or gets `#error(Full)`.
//! - through the handle, `#write` + up to 2 KiB of payload, with a
//!   continuation: `#ok(length so far)` once the bytes are buffered or on
//!   the disk. Wait for it before the next `#write`.
//! - through the handle, `#commit` with a continuation: the data is
//!   written and flushed, then a new directory goes to the slot that is
//!   not current, and is flushed. `#ok(length)` then; from now on the name
//!   is the new version (an existing file of that name is replaced). The
//!   handle is spent.
//! - through the handle, `#abort`: the new version is dropped (ignored
//!   while a write or the commit is under way).
//! - `#remove` + name payload, with a continuation: `#ok`, or `#error`.
//!
//! Directory changes (commits and removes) run one at a time, in order.
//! Data only goes to free sectors, so a crash at any point leaves either
//! the old or the new directory, and the files it names intact. Files are
//! contiguous: a writer reserves the largest free run when it is created,
//! and gives back what it did not use when it commits.
#![no_std]
#![no_main]

use protocols::blk;
use protocols::fs as fs_protocol;
use protocols::fs::{Incoming, Request, Response, WriterRequest};
use protocols::Code;
use rt::abi::disk::{self, DIR_BYTES, DIR_SLOT, MAX_FILES};
use rt::abi::{fs as badge, rights, tag, ArchiveEntry, CapSlot, Delivery, Error, Message, NO_CAP, PAYLOAD_MAX};
use rt::exec::{ask_buf, Executor};

const SECTOR: u64 = 512;
/// Bytes per block-driver request.
const CHUNK: usize = PAYLOAD_MAX;

/// Reads that wait for the block driver to come back.
const PENDING: usize = 8;
/// Files being written at once.
const WRITERS: usize = 4;
/// Directory changes waiting for their turn.
const CHANGES: usize = 8;
/// A writer idle this long may lose its place to a new `#create`.
const IDLE_S: u64 = 30;

#[derive(Clone, Copy)]
struct File {
    e: ArchiveEntry,
    /// Bumped when the slot's file is replaced or removed.
    gen: u16,
    live: bool,
}

#[derive(Clone, Copy)]
struct Writer {
    live: bool,
    gen: u64,
    name: [u8; 16],
    /// Byte offset of the reserved run on the disk, and its end.
    start: u64,
    limit: u64,
    /// Bytes already on the disk (a multiple of `CHUNK`).
    written: u64,
    /// Bytes in the writer's buffer after those.
    fill: usize,
    /// A write or the commit of this file is under way.
    busy: bool,
    last: u64,
}

const NO_WRITER: Writer = Writer { live: false, gen: 0, name: [0; 16], start: 0, limit: 0, written: 0, fill: 0, busy: false, last: 0 };
const NO_ENTRY: ArchiveEntry = ArchiveEntry { name: [0; 16], offset: 0, len: 0 };
const NO_FILE: File = File { e: NO_ENTRY, gen: 0, live: false };

#[derive(Clone, Copy)]
enum Change {
    None,
    /// Commit writer `w` and answer `k`.
    Commit(usize, CapSlot),
    /// Remove the file named `name[..len]` and answer `k`.
    Remove([u8; 16], usize, CapSlot),
}

struct Fs {
    names: CapSlot,
    blk: CapSlot,
    me: CapSlot,
    timebase: u64,
    sectors: u64,
    data_start: u64,
    /// The current directory slot and its sequence number.
    slot: usize,
    seq: u64,
    files: [File; MAX_FILES],
    /// `(continuation, sector, count)` of reads the old driver refused.
    pending: [(CapSlot, u64, u64); PENDING],
    reconnecting: bool,
    writers: [Writer; WRITERS],
    /// Two chunks per writer: a full one being written, then the rest.
    bufs: [[u8; 2 * CHUNK]; WRITERS],
    next_gen: u64,
    changes: [Change; CHANGES],
    changing: bool,
    dir: [u8; DIR_BYTES],
    entries: [ArchiveEntry; MAX_FILES],
    exec: Executor<8, 64>,
}

static mut FS: Fs = Fs {
    names: NO_CAP,
    blk: NO_CAP,
    me: NO_CAP,
    timebase: 10_000_000,
    sectors: 0,
    data_start: 0,
    slot: 0,
    seq: 0,
    files: [NO_FILE; MAX_FILES],
    pending: [(NO_CAP, 0, 0); PENDING],
    reconnecting: false,
    writers: [NO_WRITER; WRITERS],
    bufs: [[0; 2 * CHUNK]; WRITERS],
    next_gen: 1,
    changes: [Change::None; CHANGES],
    changing: false,
    dir: [0; DIR_BYTES],
    entries: [NO_ENTRY; MAX_FILES],
    exec: Executor::new(),
};

/// The actor's state. Tasks call this afresh after every `.await`.
fn me() -> &'static mut Fs {
    unsafe { &mut *core::ptr::addr_of_mut!(FS) }
}

/// The directory buffer, for reads and writes that outlive a borrow of
/// the state.
fn dirbuf() -> &'static mut [u8; DIR_BYTES] {
    unsafe { &mut *core::ptr::addr_of_mut!(FS.dir) }
}

fn buf(w: usize) -> &'static mut [u8; 2 * CHUNK] {
    unsafe { &mut *core::ptr::addr_of_mut!(FS.bufs[w]) }
}

/// Find the block driver by name, waiting until one is registered.
async fn find_blk() -> bool {
    match rt::nameserver::lookup(me().names, tag!("blk"), true).await {
        Ok(c) => {
            let fs = me();
            if fs.blk != NO_CAP {
                let _ = rt::drop_cap(fs.blk);
            }
            fs.blk = c;
            true
        }
        Err(_) => false,
    }
}

/// One request to the block driver. If the driver has gone (or refused),
/// look it up again and retry, a few times. `None` if it never answered
/// with `#done`; otherwise its status.
async fn blk(r: blk::Request<'static>, mut out: Option<&mut [u8]>) -> Option<u64> {
    let wire = r.encode();
    for _ in 0..4 {
        if let Ok(a) = ask_buf(me().blk, &wire.message, wire.payload) {
            let d = a.await;
            let done = d.with_payload(|p| match blk::Response::decode(&d, p) {
                Ok(blk::Response::Done(x)) => {
                    let mut status = x.status;
                    if let Some(out) = out.as_deref_mut() {
                        if x.data.len() < out.len() {
                            status = status.max(1);
                        } else {
                            out.copy_from_slice(&x.data[..out.len()]);
                        }
                    }
                    Some(status)
                }
                _ => None,
            });
            if done.is_some() {
                return done;
            }
        }
        if !find_blk().await {
            break;
        }
    }
    None
}

/// Read into `out` (a whole number of sectors) from `sector` on.
async fn read_into(sector: u64, out: &'static mut [u8]) -> bool {
    let mut done = 0;
    while done < out.len() {
        let n = (out.len() - done).min(CHUNK);
        let r = blk::Request::Read { sector: sector + done as u64 / SECTOR, count: n as u64 / SECTOR };
        if blk(r, Some(&mut out[done..done + n])).await != Some(0) {
            return false;
        }
        done += n;
    }
    true
}

/// Write `data` (a whole number of sectors) from `sector` on.
async fn write_from(sector: u64, data: &'static [u8]) -> bool {
    let mut done = 0;
    while done < data.len() {
        let n = (data.len() - done).min(CHUNK);
        let r = blk::Request::Write { sector: sector + done as u64 / SECTOR, data: &data[done..done + n] };
        if blk(r, None).await != Some(0) {
            return false;
        }
        done += n;
    }
    true
}

async fn flush() -> bool {
    blk(blk::Request::Flush, None).await == Some(0)
}

fn fail_start(k: CapSlot, why: &str, e: Error) {
    rt::println!("fs: {}", why);
    let _ = rt::send(k, NO_CAP, &Message::with(tag!("error"), [e.code() as u64]));
}

/// `#start`: find the driver, mount the newer directory, answer `k`.
async fn start(k: CapSlot) {
    if !find_blk().await {
        return fail_start(k, "no block driver", Error::Dead);
    }
    if !read_into(0, &mut dirbuf()[..SECTOR as usize]).await {
        return fail_start(k, "cannot read the superblock", Error::Dead);
    }
    let Some(s) = disk::parse_super(&dirbuf()[..SECTOR as usize]) else {
        return fail_start(k, "no file system on the disk", Error::BadAddr);
    };
    // Both slots; the newer valid one wins, and is read again.
    let mut best: Option<(usize, u64)> = None;
    for (i, &first) in DIR_SLOT.iter().enumerate() {
        if !read_into(first, dirbuf()).await {
            return fail_start(k, "cannot read the directory", Error::Dead);
        }
        if let Some(h) = disk::parse_dir(dirbuf()) {
            if best.is_none_or(|(_, seq)| h.seq > seq) {
                best = Some((i, h.seq));
            }
        }
    }
    let Some((slot, _)) = best else {
        return fail_start(k, "no valid directory on the disk", Error::BadAddr);
    };
    if slot == 0 && !read_into(DIR_SLOT[0], dirbuf()).await {
        return fail_start(k, "cannot read the directory", Error::Dead);
    }
    let fs = me();
    let Some(h) = disk::parse_dir(&fs.dir) else {
        return fail_start(k, "the directory changed under us", Error::BadAddr);
    };
    let n = h.count as usize;
    for i in 0..n {
        fs.files[i] = File { e: disk::entry(&fs.dir, i), gen: 1, live: true };
    }
    (fs.sectors, fs.data_start, fs.slot, fs.seq) = (s.sectors, s.data_start, slot, h.seq);
    let slot_name = if slot == 0 { 'A' } else { 'B' };
    rt::println!("fs: {} file(s) on disk, directory {} in slot {}, {} KiB free", n, h.seq, slot_name, free_bytes(fs) / 1024);
    let _ = rt::send(k, NO_CAP, &Message::with(tag!("ok"), [n as u64]));
}

/// The driver we knew is gone: find the new one and send it the reads
/// that waited. A driver that dies again meanwhile is looked up again.
async fn reconnect() {
    rt::println!("fs: the block driver is gone; looking it up by name again");
    for _ in 0..8 {
        if !find_blk().await {
            break;
        }
        let fs = me();
        for p in fs.pending.iter_mut().filter(|p| p.0 != NO_CAP) {
            match rt::send(fs.blk, p.0, &blk::Request::Read { sector: p.1, count: p.2 }.encode().message) {
                Err(Error::Dead) => {}
                _ => p.0 = NO_CAP,
            }
        }
        if fs.pending.iter().all(|p| p.0 == NO_CAP) {
            fs.reconnecting = false;
            return;
        }
    }
    let fs = me();
    for p in fs.pending.iter_mut().filter(|p| p.0 != NO_CAP) {
        error(p.0, Error::Dead);
        p.0 = NO_CAP;
    }
    fs.reconnecting = false;
}

fn name(e: &ArchiveEntry) -> &[u8] {
    &e.name[..e.name.iter().position(|&c| c == 0).unwrap_or(16)]
}

fn error(reply: CapSlot, e: Error) {
    respond(reply, Response::Error(Code::from_error(e)));
}

fn respond(reply: CapSlot, response: Response<'_>) {
    let wire = response.encode();
    let _ = rt::send_buf(reply, NO_CAP, &wire.message, wire.payload);
}

fn handle_request(fs: &mut Fs, incoming: Incoming<'_>) {
    let may_write = incoming.badge == 0 || incoming.badge & badge::WRITE != 0;
    match incoming.request {
        Request::Open { name: want } => match find(fs, want) {
            Some(i) => respond(incoming.reply, Response::File { index: index(fs, i), size: fs.files[i].e.len }),
            None => error(incoming.reply, Error::BadCap),
        },
        Request::Read { file, offset } => {
            let Some(e) = by_index(fs, file) else {
                return error(incoming.reply, Error::Dead);
            };
            if offset % SECTOR != 0 || offset >= e.len {
                return error(incoming.reply, Error::BadAddr);
            }
            let sectors = (e.len - offset).div_ceil(SECTOR).min(PAYLOAD_MAX as u64 / SECTOR);
            let sector = (e.offset + offset) / SECTOR;
            let m = blk::Request::Read { sector, count: sectors }.encode().message;
            // The caller's continuation goes along: the driver answers it
            // directly. While we find a restarted driver, reads wait.
            let sent = if fs.reconnecting { Err(Error::Dead) } else { rt::send(fs.blk, incoming.reply, &m) };
            match sent {
                Ok(_) => {}
                Err(Error::Dead) => match (fs.pending.iter().position(|p| p.0 == NO_CAP), rt::keep(incoming.reply)) {
                    (Some(p), Ok(k)) => {
                        fs.pending[p] = (k, sector, sectors);
                        if !fs.reconnecting {
                            fs.reconnecting = true;
                            if let Err(f) = fs.exec.spawn(reconnect()) {
                                drop(f);
                                fs.reconnecting = false;
                            }
                        }
                    }
                    (_, Ok(k)) => error(k, Error::Full),
                    _ => {}
                },
                Err(e) => error(incoming.reply, e),
            }
        }
        Request::List => {
            let mut out = [0u8; PAYLOAD_MAX];
            let n = listing(fs, &mut out);
            let count = fs.files.iter().filter(|f| f.live).count() as u64;
            respond(incoming.reply, Response::Files { count, free_bytes: free_bytes(fs), listing: &out[..n] });
        }
        Request::Create { name } if may_write => create(fs, incoming.reply, name),
        Request::Remove { name } if may_write => {
            if !disk::valid_name(name) {
                return error(incoming.reply, Error::BadAddr);
            }
            let Ok(k) = rt::keep(incoming.reply) else { return };
            let mut n = [0u8; 16];
            n[..name.len()].copy_from_slice(name);
            queue(fs, Change::Remove(n, name.len(), k));
        }
        Request::Create { .. } | Request::Remove { .. } => error(incoming.reply, Error::BadCap),
    }
}

fn ok(reply: CapSlot, v: u64) {
    respond(reply, Response::Ok { value: v });
}

/// The bytes a file occupies on the disk.
fn span(e: &ArchiveEntry) -> u64 {
    e.len.div_ceil(SECTOR).max(1) * SECTOR
}

/// The largest free run of the disk (not a live file, not reserved by a
/// writer), as `(start, end)` byte offsets.
fn largest_gap(fs: &Fs) -> (u64, u64) {
    let mut runs = [(0u64, 0u64); MAX_FILES + WRITERS];
    let mut n = 0;
    for f in fs.files.iter().filter(|f| f.live) {
        runs[n] = (f.e.offset, f.e.offset + span(&f.e));
        n += 1;
    }
    for w in fs.writers.iter().filter(|w| w.live) {
        runs[n] = (w.start, w.limit);
        n += 1;
    }
    runs[..n].sort_unstable();
    let end = fs.sectors * SECTOR;
    let mut best = (0, 0);
    let mut at = fs.data_start * SECTOR;
    for &(s, e) in runs[..n].iter().chain(core::iter::once(&(end, end))) {
        if s > at && s - at > best.1 - best.0 {
            best = (at, s);
        }
        at = at.max(e);
    }
    best
}

fn free_bytes(fs: &Fs) -> u64 {
    let total = (fs.sectors - fs.data_start) * SECTOR;
    total.saturating_sub(fs.files.iter().filter(|f| f.live).map(|f| span(&f.e)).sum::<u64>())
}

/// `name size\n` lines for `#list`.
fn listing(fs: &Fs, out: &mut [u8; PAYLOAD_MAX]) -> usize {
    let mut len = 0;
    let mut put = |b: &[u8]| {
        let n = b.len().min(PAYLOAD_MAX - len);
        out[len..len + n].copy_from_slice(&b[..n]);
        len += n;
    };
    for f in fs.files.iter().filter(|f| f.live) {
        put(name(&f.e));
        put(b" ");
        let mut digits = [0u8; 20];
        let mut i = digits.len();
        let mut v = f.e.len;
        loop {
            i -= 1;
            digits[i] = b'0' + (v % 10) as u8;
            v /= 10;
            if v == 0 {
                break;
            }
        }
        put(&digits[i..]);
        put(b"\n");
    }
    len
}

/// What `#file` hands out for slot `i`: its generation and the slot.
fn index(fs: &Fs, i: usize) -> u64 {
    (fs.files[i].gen as u64) << 16 | i as u64
}

/// The file an index names, if that version still exists.
fn by_index(fs: &Fs, index: u64) -> Option<&ArchiveEntry> {
    let f = fs.files.get((index & 0xffff) as usize)?;
    (f.live && f.gen as u64 == index >> 16).then_some(&f.e)
}

fn find(fs: &Fs, want: &[u8]) -> Option<usize> {
    fs.files.iter().position(|f| f.live && name(&f.e) == want)
}

/// `#create`: reserve the largest free run for a new version of the file
/// named in the payload, and hand out a handle to it.
fn create(fs: &mut Fs, reply: CapSlot, want: &[u8]) {
    if !disk::valid_name(want) {
        return error(reply, Error::BadAddr);
    }
    let now = rt::time();
    let idle = IDLE_S * fs.timebase;
    let w = match fs.writers.iter().position(|w| !w.live) {
        Some(w) => w,
        None => match fs.writers.iter().position(|w| !w.busy && now.saturating_sub(w.last) > idle) {
            Some(w) => {
                rt::println!("fs: dropping a writer idle for over {} s", IDLE_S);
                fs.writers[w].live = false;
                w
            }
            None => return error(reply, Error::Full),
        },
    };
    let (start, limit) = largest_gap(fs);
    let gen = fs.next_gen & 0xffff_ffff;
    fs.next_gen += 1;
    let Ok(cap) = rt::mint(fs.me, badge::HANDLE | gen << 8 | w as u64, rights::SEND | rights::GRANT) else {
        return error(reply, Error::Full);
    };
    let mut name = [0u8; 16];
    name[..want.len()].copy_from_slice(want);
    fs.writers[w] = Writer { live: true, gen, name, start, limit, written: 0, fill: 0, busy: false, last: now };
    let wire = Response::Writer { room: limit - start, handle: cap }.encode();
    if rt::send(reply, NO_CAP, &wire.message).is_err() {
        fs.writers[w].live = false;
    }
    let _ = rt::drop_cap(cap);
}

/// The writer a handle badge names, if it is still live.
fn writer(fs: &Fs, b: u64) -> Option<usize> {
    let w = (b & 0xff) as usize;
    let x = fs.writers.get(w)?;
    (x.live && x.gen == (b >> 8) & 0xffff_ffff).then_some(w)
}

fn ok_len(k: CapSlot, x: &Writer) {
    ok(k, x.written + x.fill as u64);
}

/// Writer `w`'s first chunk is full: write it to the disk, move the rest
/// down, and answer `k`.
async fn spill(w: usize, gen: u64, k: CapSlot) {
    let x = me().writers[w];
    let ok_disk = write_from((x.start + x.written) / SECTOR, &buf(w)[..CHUNK]).await;
    let fs = me();
    let x = &mut fs.writers[w];
    if !x.live || x.gen != gen {
        return error(k, Error::Dead);
    }
    x.busy = false;
    if !ok_disk {
        x.live = false;
        rt::println!("fs: a write to the disk failed; the new file is dropped");
        return error(k, Error::BadAddr);
    }
    x.written += CHUNK as u64;
    x.fill -= CHUNK;
    let fill = x.fill;
    buf(w).copy_within(CHUNK..CHUNK + fill, 0);
    ok_len(k, &fs.writers[w]);
}

/// A message through a handle capability.
fn handle(fs: &mut Fs, d: &Delivery) {
    let Some(w) = writer(fs, d.badge) else {
        if d.is_request() {
            error(d.reply, Error::Dead);
        }
        return;
    };
    fs.writers[w].last = rt::time();
    let x = fs.writers[w];
    let request = match WriterRequest::decode(d, unsafe { d.payload() }) {
        Ok(Some(request)) => request,
        _ => return,
    };
    match request {
        WriterRequest::Abort => {
            if !x.busy {
                fs.writers[w].live = false;
            }
        }
        _ if x.busy => error(d.reply, Error::Full),
        WriterRequest::Write { data: p } => {
            if x.start + x.written + (x.fill + p.len()) as u64 > x.limit {
                return error(d.reply, Error::Full);
            }
            buf(w)[x.fill..x.fill + p.len()].copy_from_slice(p);
            fs.writers[w].fill += p.len();
            if x.fill + p.len() < CHUNK {
                return ok_len(d.reply, &fs.writers[w]);
            }
            let Ok(k) = rt::keep(d.reply) else { return };
            fs.writers[w].busy = true;
            if let Err(f) = fs.exec.spawn(spill(w, x.gen, k)) {
                drop(f);
                me().writers[w].busy = false;
                error(k, Error::Full);
            }
        }
        WriterRequest::Commit => {
            let Ok(k) = rt::keep(d.reply) else { return };
            fs.writers[w].busy = true;
            queue(fs, Change::Commit(w, k));
        }
    }
}

/// Queue a directory change, and start the task that makes them if it is
/// not running.
fn queue(fs: &mut Fs, c: Change) {
    let Some(i) = fs.changes.iter().position(|c| matches!(c, Change::None)) else {
        match c {
            Change::Commit(w, k) => {
                fs.writers[w].busy = false;
                error(k, Error::Full);
            }
            Change::Remove(_, _, k) => error(k, Error::Full),
            Change::None => {}
        }
        return;
    };
    fs.changes[i] = c;
    if !fs.changing {
        fs.changing = true;
        if let Err(f) = fs.exec.spawn(changes()) {
            drop(f);
            fs.changing = false;
        }
    }
}

/// Make the queued directory changes, oldest first.
async fn changes() {
    loop {
        let fs = me();
        let c = fs.changes[0];
        if matches!(c, Change::None) {
            fs.changing = false;
            return;
        }
        fs.changes.copy_within(1.., 0);
        fs.changes[CHANGES - 1] = Change::None;
        match c {
            Change::Commit(w, k) => commit(w, k).await,
            Change::Remove(n, len, k) => remove(n, len, k).await,
            Change::None => {}
        }
    }
}

/// Write the directory as it is in memory to the slot that is not
/// current, and flush; then that slot is current. On failure the old
/// directory stays in force.
async fn write_dir() -> bool {
    let fs = me();
    let mut n = 0;
    for i in 0..MAX_FILES {
        if fs.files[i].live {
            fs.entries[n] = fs.files[i].e;
            n += 1;
        }
    }
    let next = 1 - fs.slot;
    disk::write_dir(&mut fs.dir, fs.seq + 1, &fs.entries[..n]);
    if !(write_from(DIR_SLOT[next], dirbuf()).await && flush().await) {
        return false;
    }
    let fs = me();
    fs.slot = next;
    fs.seq += 1;
    true
}

/// Commit writer `w`: the rest of its data and a flush, then the
/// directory.
async fn commit(w: usize, k: CapSlot) {
    let x = me().writers[w];
    if !x.live {
        return error(k, Error::Dead);
    }
    // The tail, padded with zeros to whole sectors.
    let tail = (x.fill as u64).div_ceil(SECTOR) as usize * SECTOR as usize;
    buf(w)[x.fill..tail].fill(0);
    let ok_data = write_from((x.start + x.written) / SECTOR, &buf(w)[..tail]).await && flush().await;
    let fs = me();
    fs.writers[w].live = false;
    fs.writers[w].busy = false;
    if !ok_data {
        rt::println!("fs: writing the new file failed; nothing changed");
        return error(k, Error::BadAddr);
    }
    let len = x.written + x.fill as u64;
    let e = ArchiveEntry { name: x.name, offset: x.start, len };
    let Some(i) = find(fs, name(&e)).or_else(|| fs.files.iter().position(|f| !f.live)) else {
        return error(k, Error::Full);
    };
    let before = fs.files[i];
    fs.files[i] = File { e, gen: before.gen.wrapping_add(1).max(1), live: true };
    if !write_dir().await {
        me().files[i] = before;
        rt::println!("fs: writing the directory failed; nothing changed");
        return error(k, Error::BadAddr);
    }
    ok(k, len);
}

async fn remove(n: [u8; 16], len: usize, k: CapSlot) {
    let fs = me();
    let Some(i) = find(fs, &n[..len]) else { return error(k, Error::BadCap) };
    let before = fs.files[i];
    fs.files[i].live = false;
    fs.files[i].gen = before.gen.wrapping_add(1).max(1);
    if !write_dir().await {
        me().files[i] = before;
        return error(k, Error::BadAddr);
    }
    ok(k, 0);
}

fn fs(_state: usize, d: &'static Delivery) {
    let fs = me();
    if fs.exec.deliver(d) {
        return;
    }
    if d.badge & badge::HANDLE == badge::HANDLE {
        return handle(fs, d);
    }
    if fs_protocol::is_request_tag(d.tag) {
        match fs_protocol::decode_request(d, unsafe { d.payload() }) {
            Ok(Some(incoming)) => {
                handle_request(fs, incoming);
                return;
            }
            Ok(None) => {}
            Err(_) => {
                if d.is_request() {
                    error(d.reply, Error::BadAddr);
                }
                return;
            }
        }
    }
    match d.tag {
        t if t == tag!("start") && fs.names == NO_CAP => {
            fs.names = rt::keep(d.caps[0]).expect("name server cap");
            fs.me = rt::keep(d.caps[1]).expect("own cap");
            if d.data[0] != 0 {
                fs.timebase = d.data[0];
            }
            let k = rt::keep(d.reply).expect("start continuation");
            let _ = fs.exec.spawn(start(k));
        }
        t if t == tag!("crash") && d.badge == 0 && d.is_request() => {
            rt::println!("fs: crashing on request");
            rt::crash();
        }
        _ => {}
    }
}

rt::entry!(_start, fs);
