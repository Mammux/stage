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
//! - `#list(skip)` + optional path payload, with a continuation:
//!   `#files(count, free bytes)` for that directory (or the capability's
//!   own): `count` entries in all, and from the `skip`th on as many lines
//!   as fit, `name size` for a file and `name/ entries` for a directory.
//! - `#dir(readonly)` + path payload, with a continuation: `#directory`
//!   with caps[0] = a capability confined to that directory (badge
//!   `abi::fs::DIR | id`), writable if this one is and `readonly` is 0.
//!
//! Directories: every file and directory is one entry of the table
//! (`abi::disk`), naming its parent by id. Names in requests are paths,
//! `/`-separated, resolved from the directory of the capability they come
//! through; there is no `..`, so a directory capability cannot reach
//! outside its directory, and `#read` checks that the file is inside it.
//! Requests through a directory capability whose directory was removed
//! answer `#error(Dead)`. New conditions answer the codes in `abi::fs`
//! (`NOT_FOUND`, `NOT_DIR`, `IS_DIR`, `NOT_EMPTY`, `EXISTS`).
//!
//! Writing (direction 13), only through a capability whose badge has
//! `abi::fs::WRITE` (or none, root's own), else `#error(BadCap)`:
//!
//! - `#create` + name payload, with a continuation: after earlier table
//!   changes, compact live files if no other writer is live, and answer
//!   `#writer(room)` with caps[0] = a handle capability for a new, empty
//!   version of that file, and the bytes it can hold (the largest free
//!   run of sectors). Up to four files are written at once; a fifth
//!   `#create` takes the place of a writer that has been idle for 30 s,
//!   or gets `#error(Full)`.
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
//! - `#remove(recursive)` + name payload, with a continuation: `#ok`, or
//!   `#error`. An empty directory can be removed too, and with
//!   `recursive` not 0 a directory and everything in it, in one commit.
//! - `#rename(split)` + paths payload, with a continuation: the entry at
//!   `paths[..split]` moves to `paths[split..]` (a new name, another
//!   directory or both) in one commit, and answers `#ok`. A file there is
//!   replaced; a directory there answers `EXISTS`, and a directory cannot
//!   move into itself (`INTO_ITSELF`). Open files read on: the entry
//!   keeps its slot and generation.
//! - `#mkdir` + path payload, with a continuation: `#ok(id)`.
//!
//! Table changes (creates, commits, removes, renames and new directories)
//! run one at a time, in order.
//! Data only goes to free sectors, so a crash at any point leaves either
//! the old or the new directory, and the files it names intact. Files are
//! contiguous: a writer reserves the largest free run when it is created,
//! and gives back what it did not use when it commits. Before a create
//! reserves its run, compaction moves live files down into free runs one
//! file per table commit when no other writer is live, merging free space
//! at the end of the disk.
#![no_std]
#![no_main]

use rt::protocols::blk;
use rt::fs as fs_protocol;
use rt::fs::{Incoming, Request, Response, WriterRequest};
use rt::protocols::Code;
use rt::abi::disk::{self, Entry, PathError, Walk, DIR_BYTES, DIR_SLOT, MAX_ENTRIES, NAME_MAX, ROOT};
use rt::abi::{fs as badge, rights, tag, CapSlot, Delivery, Error, Message, NO_CAP, PAYLOAD_MAX};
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
    e: Entry,
    /// Bumped when the slot's file is replaced or removed.
    gen: u16,
    live: bool,
}

#[derive(Clone, Copy)]
struct Writer {
    live: bool,
    gen: u64,
    /// The directory the file goes to, and its name there.
    parent: u32,
    name: [u8; NAME_MAX],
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

const NO_WRITER: Writer = Writer { live: false, gen: 0, parent: ROOT, name: [0; NAME_MAX], start: 0, limit: 0, written: 0, fill: 0, busy: false, last: 0 };
const NO_FILE: File = File { e: Entry::EMPTY, gen: 0, live: false };

#[derive(Clone, Copy)]
enum Change {
    None,
    /// Make a new version of `name` in `parent`, compacting if needed, and
    /// answer `k` with a writer handle.
    Create(u32, [u8; NAME_MAX], CapSlot),
    /// Commit writer `w` and answer `k`.
    Commit(usize, CapSlot),
    /// Remove the entry named `name` in directory `parent`, and answer `k`.
    Remove(u32, [u8; NAME_MAX], CapSlot),
    /// Make the directory `name` in directory `parent`, and answer `k`.
    Mkdir(u32, [u8; NAME_MAX], CapSlot),
    /// Remove the directory `name` in `parent` and everything in it.
    RemoveAll(u32, [u8; NAME_MAX], CapSlot),
    /// Move `(parent, name)` to `(parent, name)`, and answer `k`.
    Rename(u32, [u8; NAME_MAX], u32, [u8; NAME_MAX], CapSlot),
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
    files: [File; MAX_ENTRIES],
    /// The id the next new entry gets.
    next_id: u32,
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
    entries: [Entry; MAX_ENTRIES],
    /// Scratch for `largest_gap`, too big for the stack.
    runs: [(u64, u64); MAX_ENTRIES + WRITERS],
    /// Scratch for `remove_all`: the slots being removed.
    doomed: [bool; MAX_ENTRIES],
    /// Scratch for `remove_all`'s directory queue and compaction's sorted
    /// file order.
    worklist: [u32; MAX_ENTRIES],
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
    files: [NO_FILE; MAX_ENTRIES],
    next_id: ROOT + 1,
    pending: [(NO_CAP, 0, 0); PENDING],
    reconnecting: false,
    writers: [NO_WRITER; WRITERS],
    bufs: [[0; 2 * CHUNK]; WRITERS],
    next_gen: 1,
    changes: [Change::None; CHANGES],
    changing: false,
    dir: [0; DIR_BYTES],
    entries: [Entry::EMPTY; MAX_ENTRIES],
    runs: [(0, 0); MAX_ENTRIES + WRITERS],
    doomed: [false; MAX_ENTRIES],
    worklist: [0; MAX_ENTRIES],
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
                Ok(blk::Response::Done { mut status, data, .. }) => {
                    if let Some(out) = out.as_deref_mut() {
                        if data.len() < out.len() {
                            status = status.max(1);
                        } else {
                            out.copy_from_slice(&data[..out.len()]);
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
        fs.next_id = fs.next_id.max(fs.files[i].e.id + 1);
    }
    (fs.sectors, fs.data_start, fs.slot, fs.seq) = (s.sectors, s.data_start, slot, h.seq);
    let slot_name = if slot == 0 { 'A' } else { 'B' };
    let dirs = fs.files[..n].iter().filter(|f| f.e.is_dir()).count();
    rt::println!("fs: {} file(s) and {} directories on disk, table {} in slot {}, {} KiB free", n - dirs, dirs, h.seq, slot_name, free_bytes(fs) / 1024);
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

/// A name as stored, NUL-padded.
fn stored(name: &[u8]) -> [u8; NAME_MAX] {
    let mut n = [0u8; NAME_MAX];
    n[..name.len()].copy_from_slice(name);
    n
}

/// A stored name, without the padding.
fn unpad(n: &[u8; NAME_MAX]) -> &[u8] {
    &n[..n.iter().position(|&c| c == 0).unwrap_or(NAME_MAX)]
}

fn error(reply: CapSlot, e: Error) {
    respond(reply, Response::Error { code: Code::from_error(e) });
}

/// `#error` with one of `abi::fs`'s codes.
fn fail(reply: CapSlot, code: i64) {
    respond(reply, Response::Error { code: Code::from_code(code) });
}

fn respond(reply: CapSlot, response: Response<'_>) {
    let _ = rt::respond(reply, response);
}

/// The entry named `name` in directory `dir`: its index and, for a
/// directory, its id.
fn child(fs: &Fs, dir: u32, name: &[u8]) -> Option<(usize, Option<u32>)> {
    let i = fs.files.iter().position(|f| f.live && f.e.parent == dir && f.e.name() == name)?;
    Some((i, fs.files[i].e.is_dir().then_some(fs.files[i].e.id)))
}

/// Resolve `path` from directory `base`.
fn walk<'a>(fs: &Fs, base: u32, path: &'a [u8]) -> Result<Walk<'a>, PathError> {
    disk::walk(path, base, |d, n| child(fs, d, n))
}

/// The entry of directory `id` (the root has none).
fn dir_entry(fs: &Fs, id: u32) -> Option<usize> {
    fs.files.iter().position(|f| f.live && f.e.is_dir() && f.e.id == id)
}

fn dir_exists(fs: &Fs, id: u32) -> bool {
    id == ROOT || dir_entry(fs, id).is_some()
}

/// Whether directory `dir` is `base` or inside it.
fn within(fs: &Fs, mut dir: u32, base: u32) -> bool {
    for _ in 0..=MAX_ENTRIES {
        if dir == base {
            return true;
        }
        match dir_entry(fs, dir) {
            Some(i) => dir = fs.files[i].e.parent,
            None => return false,
        }
    }
    false
}

/// The directory a capability's badge starts from: the root, or the
/// directory it is confined to, if that still exists.
fn base(fs: &Fs, b: u64) -> Result<u32, Error> {
    match badge::dir_id(b) {
        None => Ok(ROOT),
        Some(id) if dir_exists(fs, id) => Ok(id),
        Some(_) => Err(Error::Dead),
    }
}

/// Answer a path that names nothing.
fn path_error(reply: CapSlot, e: PathError) {
    match e {
        PathError::Bad => error(reply, Error::BadAddr),
        PathError::NotFound => fail(reply, badge::NOT_FOUND),
        PathError::NotDir => fail(reply, badge::NOT_DIR),
    }
}

fn private_name(name: &[u8]) -> bool {
    name == b"home" || name == b"tmp" || name == b"accounts"
}

/// Whether a path's first component is a private top-level name.
fn private_path(path: &[u8]) -> bool {
    let p = path.strip_prefix(b"/").unwrap_or(path);
    private_name(p.split(|&c| c == b'/').next().unwrap_or(b""))
}

/// Whether the entry at slot `i` is under (or is) a private top-level name.
fn inside_private(fs: &Fs, i: usize) -> bool {
    let mut e = &fs.files[i].e;
    for _ in 0..=MAX_ENTRIES {
        if e.parent == ROOT {
            return private_name(e.name());
        }
        let Some(p) = dir_entry(fs, e.parent) else { return false };
        e = &fs.files[p].e;
    }
    false
}

fn handle_request(fs: &mut Fs, incoming: Incoming<'_>) {
    let may_write = incoming.badge == 0 || incoming.badge & badge::WRITE != 0;
    let reply = incoming.reply;
    let base = match base(fs, incoming.badge) {
        Ok(b) => b,
        Err(e) => return error(reply, e),
    };
    let hidden = base == ROOT && incoming.badge & badge::HIDE_PRIVATE != 0;
    match incoming.request {
        Request::Open { name: want } => {
            if hidden && private_path(want) {
                return fail(reply, badge::NOT_FOUND);
            }
            match walk(fs, base, want) {
                Ok(Walk { found: Some((i, None)), .. }) => respond(reply, Response::File { index: index(fs, i), size: fs.files[i].e.len }),
                Ok(w) if w.dir().is_some() => fail(reply, badge::IS_DIR),
                Ok(_) | Err(PathError::Bad) | Err(PathError::NotFound) => error(reply, Error::BadCap),
                Err(e) => path_error(reply, e),
            }
        }
        Request::Read { file, offset } => {
            let Some(e) = by_index(fs, file) else {
                return error(reply, Error::Dead);
            };
            // An index can be guessed: a confined capability reads only
            // files inside its directory.
            if base != ROOT && !within(fs, e.parent, base) {
                return error(reply, Error::Dead);
            }
            // A hidden view also refuses private files by index.
            if hidden {
                let slot = (file & 0xffff) as usize;
                if inside_private(fs, slot) {
                    return fail(reply, badge::NOT_FOUND);
                }
            }
            if offset % SECTOR != 0 || offset >= e.len {
                return error(reply, Error::BadAddr);
            }
            let sectors = (e.len - offset).div_ceil(SECTOR).min(PAYLOAD_MAX as u64 / SECTOR);
            let sector = (e.offset + offset) / SECTOR;
            let m = blk::Request::Read { sector, count: sectors }.encode().message;
            // The caller's continuation goes along: the driver answers it
            // directly. While we find a restarted driver, reads wait.
            let sent = if fs.reconnecting { Err(Error::Dead) } else { rt::send(fs.blk, reply, &m) };
            match sent {
                Ok(_) => {}
                Err(Error::Dead) => match (fs.pending.iter().position(|p| p.0 == NO_CAP), rt::keep(reply)) {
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
                Err(e) => error(reply, e),
            }
        }
        Request::List { skip, path } => {
            if hidden && private_path(path) {
                return fail(reply, badge::NOT_FOUND);
            }
            match walk(fs, base, path) {
                Ok(w) => match w.dir() {
                    Some(dir) => {
                        let mut out = [0u8; PAYLOAD_MAX];
                        let (count, n) = listing(fs, dir, skip, &mut out, hidden);
                        respond(reply, Response::Files { count, free_bytes: free_bytes(fs), listing: &out[..n] });
                    }
                    None if w.found.is_some() => fail(reply, badge::NOT_DIR),
                    None => fail(reply, badge::NOT_FOUND),
                },
                Err(e) => path_error(reply, e),
            }
        }
        Request::Dir { readonly, path } => {
            if hidden && private_path(path) {
                return fail(reply, badge::NOT_FOUND);
            }
            match walk(fs, base, path) {
                Ok(w) => match w.dir() {
                    Some(dir) => {
                        let write = may_write && readonly == 0;
                        let keep_hidden = incoming.badge & badge::HIDE_PRIVATE;
                        let Ok(cap) = rt::mint(fs.me, badge::dir(dir, write) | keep_hidden, rights::SEND | rights::GRANT) else {
                            return error(reply, Error::Full);
                        };
                        let _ = rt::send(reply, NO_CAP, &Response::Directory { dir: cap }.encode().message);
                        let _ = rt::drop_cap(cap);
                    }
                    None if w.found.is_some() => fail(reply, badge::NOT_DIR),
                    None => fail(reply, badge::NOT_FOUND),
                },
                Err(e) => path_error(reply, e),
            }
        }
        Request::Create { name } if may_write => {
            let w = match walk(fs, base, name) {
                Ok(w) if w.name.is_empty() => return error(reply, Error::BadAddr),
                Ok(Walk { found: Some((_, Some(_))), .. }) => return fail(reply, badge::IS_DIR),
                Ok(w) => w,
                Err(e) => return path_error(reply, e),
            };
            let Ok(k) = rt::keep(reply) else { return };
            queue(fs, Change::Create(w.parent, stored(w.name), k));
        }
        Request::Remove { recursive, name } if may_write => match walk(fs, base, name) {
            Ok(w) if w.name.is_empty() => error(reply, Error::BadAddr),
            Ok(Walk { found: None, .. }) => error(reply, Error::BadCap),
            Ok(w) => {
                let Ok(k) = rt::keep(reply) else { return };
                let n = stored(w.name);
                queue(fs, if recursive != 0 { Change::RemoveAll(w.parent, n, k) } else { Change::Remove(w.parent, n, k) });
            }
            Err(e) => path_error(reply, e),
        },
        Request::Rename { split, paths } if may_write => {
            let Some((from, to)) = (split as usize <= paths.len()).then(|| paths.split_at(split as usize)) else {
                return error(reply, Error::BadAddr);
            };
            let (f, t) = match (walk(fs, base, from), walk(fs, base, to)) {
                (Err(e), _) | (_, Err(e)) => return path_error(reply, e),
                (Ok(f), Ok(t)) => (f, t),
            };
            if f.name.is_empty() || t.name.is_empty() {
                return error(reply, Error::BadAddr);
            }
            if f.found.is_none() {
                return fail(reply, badge::NOT_FOUND);
            }
            let Ok(k) = rt::keep(reply) else { return };
            queue(fs, Change::Rename(f.parent, stored(f.name), t.parent, stored(t.name), k));
        }
        Request::Mkdir { path } if may_write => match walk(fs, base, path) {
            Ok(w) if w.name.is_empty() => error(reply, Error::BadAddr),
            Ok(Walk { found: Some(_), .. }) => fail(reply, badge::EXISTS),
            Ok(w) => {
                let Ok(k) = rt::keep(reply) else { return };
                queue(fs, Change::Mkdir(w.parent, stored(w.name), k));
            }
            Err(e) => path_error(reply, e),
        },
        Request::Create { .. } | Request::Remove { .. } | Request::Mkdir { .. } | Request::Rename { .. } => error(reply, Error::BadCap),
    }
}

fn ok(reply: CapSlot, v: u64) {
    respond(reply, Response::Ok { value: v });
}

/// The bytes a file occupies on the disk.
fn span(e: &Entry) -> u64 {
    e.len.div_ceil(SECTOR).max(1) * SECTOR
}

fn live_files(fs: &Fs) -> impl Iterator<Item = &File> {
    fs.files.iter().filter(|f| f.live && !f.e.is_dir())
}

/// The largest free run of the disk (not a live file, not reserved by a
/// writer), as `(start, end)` byte offsets.
fn largest_gap(fs: &mut Fs) -> (u64, u64) {
    let mut n = 0;
    for i in 0..MAX_ENTRIES {
        let f = fs.files[i];
        if f.live && !f.e.is_dir() {
            fs.runs[n] = (f.e.offset, f.e.offset + span(&f.e));
            n += 1;
        }
    }
    for w in 0..WRITERS {
        let w = fs.writers[w];
        if w.live {
            fs.runs[n] = (w.start, w.limit);
            n += 1;
        }
    }
    let runs = &mut fs.runs[..n];
    runs.sort_unstable();
    let end = fs.sectors * SECTOR;
    let mut best = (0, 0);
    let mut at = fs.data_start * SECTOR;
    for &(s, e) in runs.iter().chain(core::iter::once(&(end, end))) {
        if s > at && s - at > best.1 - best.0 {
            best = (at, s);
        }
        at = at.max(e);
    }
    best
}

fn free_bytes(fs: &Fs) -> u64 {
    let total = (fs.sectors - fs.data_start) * SECTOR;
    total.saturating_sub(live_files(fs).map(|f| span(&f.e)).sum::<u64>())
}

/// Directory `dir`'s entries, from the `skip`th on, as `name size\n` and
/// `name/ entries\n` lines, as many whole lines as fit; and how many
/// entries it has in all.
fn listing(fs: &Fs, dir: u32, skip: u64, out: &mut [u8; PAYLOAD_MAX], hide: bool) -> (u64, usize) {
    let mut len = 0;
    let mut count = 0u64;
    let mut full = false;
    for f in fs.files.iter().filter(|f| f.live && f.e.parent == dir) {
        if hide && dir == ROOT && private_name(f.e.name()) {
            continue;
        }
        count += 1;
        if count <= skip || full {
            continue;
        }
        let mut line = [0u8; NAME_MAX + 24];
        let name = f.e.name();
        line[..name.len()].copy_from_slice(name);
        let mut n = name.len();
        let size = if f.e.is_dir() {
            line[n] = b'/';
            n += 1;
            fs.files.iter().filter(|c| c.live && c.e.parent == f.e.id).count() as u64
        } else {
            f.e.len
        };
        line[n] = b' ';
        n += 1;
        let mut digits = [0u8; 20];
        let mut i = digits.len();
        let mut v = size;
        loop {
            i -= 1;
            digits[i] = b'0' + (v % 10) as u8;
            v /= 10;
            if v == 0 {
                break;
            }
        }
        line[n..n + 20 - i].copy_from_slice(&digits[i..]);
        n += 20 - i;
        line[n] = b'\n';
        n += 1;
        if len + n > PAYLOAD_MAX {
            full = true;
            continue;
        }
        out[len..len + n].copy_from_slice(&line[..n]);
        len += n;
    }
    (count, len)
}

/// What `#file` hands out for slot `i`: its generation and the slot.
fn index(fs: &Fs, i: usize) -> u64 {
    (fs.files[i].gen as u64) << 16 | i as u64
}

/// The file an index names, if that version still exists.
fn by_index(fs: &Fs, index: u64) -> Option<&Entry> {
    let f = fs.files.get((index & 0xffff) as usize)?;
    (f.live && !f.e.is_dir() && f.gen as u64 == index >> 16).then_some(&f.e)
}

/// Pack live files toward the start of the data area, one file per table
/// commit. Each destination is in a run that held no live file before the
/// move, so the table in force always names complete data; a crash leaves
/// either the old offsets or the moved one. Stop on the first disk error.
async fn compact() {
    let mut budget = 2 * MAX_ENTRIES + 8;
    while budget > 0 {
        budget -= 1;
        let Some((i, from, to, sectors)) = plan_move(me()) else { return };
        if !copy_range(from / SECTOR, to / SECTOR, sectors).await || !flush().await {
            rt::println!("fs: compaction stopped: a disk operation failed");
            return;
        }
        let fs = me();
        let before = fs.files[i].e.offset;
        fs.files[i].e.offset = to;
        if !write_dir().await {
            me().files[i].e.offset = before;
            rt::println!("fs: writing the table failed; compaction stopped");
            return;
        }
    }
}

/// Copy `sectors` sectors from `src` to `dst`. Compaction only chooses a
/// destination disjoint from every live file, so the source is untouched
/// for the old table.
async fn copy_range(src: u64, dst: u64, sectors: u64) -> bool {
    let mut done = 0;
    while done < sectors {
        let n = (((sectors - done) * SECTOR).min(CHUNK as u64)) as usize;
        if !read_into(src + done, &mut buf(0)[..n]).await {
            return false;
        }
        if !write_from(dst + done, &buf(0)[..n]).await {
            return false;
        }
        done += (n / SECTOR as usize) as u64;
    }
    true
}

/// The next file to move for compaction, as `(slot, from, to, sectors)`.
/// Live files are walked in offset order: a file larger than the gap before
/// it moves to another free run (usually the tail) so its old run merges
/// with the gap; when no run can hold it, it stays and the scan goes on.
fn plan_move(fs: &mut Fs) -> Option<(usize, u64, u64, u64)> {
    let mut n = 0;
    for i in 0..MAX_ENTRIES {
        let f = fs.files[i];
        if f.live && !f.e.is_dir() {
            fs.worklist[n] = i as u32;
            n += 1;
        }
    }
    if n == 0 {
        return None;
    }
    let files = &fs.files;
    fs.worklist[..n].sort_unstable_by_key(|&i| files[i as usize].e.offset);
    let base = fs.data_start * SECTOR;
    let end = fs.sectors * SECTOR;
    let mut cursor = base;
    for k in 0..n {
        let i = fs.worklist[k] as usize;
        let e = fs.files[i].e;
        let sp = span(&e);
        let at = e.offset;
        let file_end = at.saturating_add(sp);
        if at == cursor {
            cursor = file_end;
            continue;
        }
        if at > cursor {
            let gap = at - cursor;
            if sp <= gap {
                return Some((i, at, cursor, sp / SECTOR));
            }
            if let Some(to) = free_run(fs, n, sp, end) {
                return Some((i, at, to, sp / SECTOR));
            }
            cursor = file_end;
            continue;
        }
        cursor = cursor.max(file_end);
    }
    None
}

/// The highest free run that can hold `need` bytes, or `None`.
fn free_run(fs: &Fs, n: usize, need: u64, end: u64) -> Option<u64> {
    let mut at = fs.data_start * SECTOR;
    let mut best = None;
    for k in 0..n {
        let e = fs.files[fs.worklist[k] as usize].e;
        let s = e.offset;
        let file_end = s.saturating_add(span(&e));
        if s > at && s - at >= need {
            best = Some(at);
        }
        at = at.max(file_end);
    }
    if end > at && end - at >= need {
        best = Some(at);
    }
    best
}

/// `#create`: compact if there are no other writers, reserve the largest
/// free run for a new version of the file in `parent`, and hand out a
/// handle to it.
async fn create_change(parent: u32, name: [u8; NAME_MAX], k: CapSlot) {
    let fs = me();
    if !dir_exists(fs, parent) {
        return fail(k, badge::NOT_FOUND);
    }
    if matches!(child(fs, parent, unpad(&name)), Some((_, Some(_)))) {
        return fail(k, badge::IS_DIR);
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
            None => return error(k, Error::Full),
        },
    };
    // Compaction moves live files into free runs; a live writer's
    // reserved run is not in the table yet, so leave it alone.
    if !me().writers.iter().any(|x| x.live) {
        compact().await;
    }
    let fs = me();
    let (start, limit) = largest_gap(fs);
    let gen = fs.next_gen & 0xffff_ffff;
    fs.next_gen += 1;
    let Ok(cap) = rt::mint(fs.me, badge::HANDLE | gen << 8 | w as u64, rights::SEND | rights::GRANT) else {
        return error(k, Error::Full);
    };
    fs.writers[w] = Writer { live: true, gen, parent, name, start, limit, written: 0, fill: 0, busy: false, last: rt::time() };
    let wire = Response::Writer { room: limit - start, handle: cap }.encode();
    if rt::send(k, NO_CAP, &wire.message).is_err() {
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

/// Queue a table change, and start the task that makes them if it is not
/// running.
fn queue(fs: &mut Fs, c: Change) {
    let Some(i) = fs.changes.iter().position(|c| matches!(c, Change::None)) else {
        match c {
            Change::Commit(w, k) => {
                fs.writers[w].busy = false;
                error(k, Error::Full);
            }
            Change::Create(_, _, k) | Change::Remove(_, _, k) | Change::Mkdir(_, _, k) | Change::RemoveAll(_, _, k) | Change::Rename(_, _, _, _, k) => error(k, Error::Full),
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

/// Make the queued table changes, oldest first.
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
            Change::Create(parent, n, k) => create_change(parent, n, k).await,
            Change::Commit(w, k) => commit(w, k).await,
            Change::Remove(parent, n, k) => remove(parent, n, k).await,
            Change::Mkdir(parent, n, k) => mkdir(parent, n, k).await,
            Change::RemoveAll(parent, n, k) => remove_all(parent, n, k).await,
            Change::Rename(fp, f, tp, t, k) => rename(fp, f, tp, t, k).await,
            Change::None => {}
        }
    }
}

/// Write the table as it is in memory to the slot that is not current,
/// and flush; then that slot is current. On failure the old table stays
/// in force.
async fn write_dir() -> bool {
    let fs = me();
    let mut n = 0;
    for i in 0..MAX_ENTRIES {
        if fs.files[i].live {
            fs.entries[n] = fs.files[i].e;
            n += 1;
        }
    }
    let next = 1 - fs.slot;
    let bytes = disk::write_dir(&mut fs.dir, fs.seq + 1, &fs.entries[..n]);
    if !(write_from(DIR_SLOT[next], &dirbuf()[..bytes]).await && flush().await) {
        return false;
    }
    let fs = me();
    fs.slot = next;
    fs.seq += 1;
    true
}

/// A free slot of the table.
fn free_slot(fs: &Fs) -> Option<usize> {
    fs.files.iter().position(|f| !f.live)
}

/// Commit writer `w`: the rest of its data and a flush, then the table.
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
    // The directory may have gone, or the name become a directory, while
    // the file was written.
    if !dir_exists(fs, x.parent) {
        return fail(k, badge::NOT_FOUND);
    }
    let len = x.written + x.fill as u64;
    let i = match child(fs, x.parent, unpad(&x.name)) {
        Some((_, Some(_))) => return fail(k, badge::IS_DIR),
        Some((i, None)) => i,
        None => match free_slot(fs) {
            Some(i) => i,
            None => return error(k, Error::Full),
        },
    };
    let before = fs.files[i];
    let id = if before.live { before.e.id } else { fs.next_id };
    let e = Entry { name: x.name, parent: x.parent, id, kind: disk::FILE, offset: x.start, len };
    fs.files[i] = File { e, gen: before.gen.wrapping_add(1).max(1), live: true };
    if !before.live {
        fs.next_id += 1;
    }
    if !write_dir().await {
        me().files[i] = before;
        rt::println!("fs: writing the table failed; nothing changed");
        return error(k, Error::BadAddr);
    }
    ok(k, len);
}

/// Remove the file or empty directory `n` in `parent`.
async fn remove(parent: u32, n: [u8; NAME_MAX], k: CapSlot) {
    let fs = me();
    let i = match child(fs, parent, unpad(&n)) {
        None => return error(k, Error::BadCap),
        Some((_, Some(id))) if fs.files.iter().any(|f| f.live && f.e.parent == id) => return fail(k, badge::NOT_EMPTY),
        Some((i, _)) => i,
    };
    let before = fs.files[i];
    fs.files[i].live = false;
    fs.files[i].gen = before.gen.wrapping_add(1).max(1);
    if !write_dir().await {
        me().files[i] = before;
        return error(k, Error::BadAddr);
    }
    ok(k, 0);
}

/// Make the directory `n` in `parent`; answer its id.
async fn mkdir(parent: u32, n: [u8; NAME_MAX], k: CapSlot) {
    let fs = me();
    if !dir_exists(fs, parent) {
        return fail(k, badge::NOT_FOUND);
    }
    if child(fs, parent, unpad(&n)).is_some() {
        return fail(k, badge::EXISTS);
    }
    let Some(i) = free_slot(fs) else { return error(k, Error::Full) };
    let before = fs.files[i];
    let id = fs.next_id;
    fs.next_id += 1;
    let e = Entry { name: n, parent, id, kind: disk::DIR, offset: 0, len: 0 };
    fs.files[i] = File { e, gen: before.gen.wrapping_add(1).max(1), live: true };
    if !write_dir().await {
        me().files[i] = before;
        return error(k, Error::BadAddr);
    }
    ok(k, id as u64);
}


/// Remove `n` in `parent` and, if it is a directory, everything in it, in
/// one commit.
async fn remove_all(parent: u32, n: [u8; NAME_MAX], k: CapSlot) {
    let fs = me();
    let Some((top, _)) = child(fs, parent, unpad(&n)) else { return error(k, Error::BadCap) };
    // Mark the entry and, through a worklist of directories, everything
    // under it: one pass over the table per directory.
    fs.doomed = [false; MAX_ENTRIES];
    fs.doomed[top] = true;
    let mut queued = 0;
    if fs.files[top].e.is_dir() {
        fs.worklist[0] = fs.files[top].e.id;
        queued = 1;
    }
    let mut next = 0;
    while next < queued {
        let d = fs.worklist[next];
        next += 1;
        for i in 0..MAX_ENTRIES {
            let f = fs.files[i];
            if f.live && !fs.doomed[i] && f.e.parent == d {
                fs.doomed[i] = true;
                if f.e.is_dir() {
                    fs.worklist[queued] = f.e.id;
                    queued += 1;
                }
            }
        }
    }
    let mut count = 0;
    for i in 0..MAX_ENTRIES {
        if fs.doomed[i] {
            fs.files[i].live = false;
            count += 1;
        }
    }
    let written = write_dir().await;
    let fs = me();
    for i in 0..MAX_ENTRIES {
        if fs.doomed[i] {
            if written {
                fs.files[i].gen = fs.files[i].gen.wrapping_add(1).max(1);
            } else {
                fs.files[i].live = true;
            }
        }
    }
    if !written {
        return error(k, Error::BadAddr);
    }
    ok(k, count);
}

/// Move `(fp, f)` to `(tp, t)`.
async fn rename(fp: u32, f: [u8; NAME_MAX], tp: u32, t: [u8; NAME_MAX], k: CapSlot) {
    let fs = me();
    let Some((i, dir)) = child(fs, fp, unpad(&f)) else { return fail(k, badge::NOT_FOUND) };
    if !dir_exists(fs, tp) {
        return fail(k, badge::NOT_FOUND);
    }
    if let Some(id) = dir {
        if within(fs, tp, id) {
            return fail(k, badge::INTO_ITSELF);
        }
    }
    // What is there already: itself (nothing to do), a file to replace,
    // or a directory, which stays.
    let replaced = match child(fs, tp, unpad(&t)) {
        Some((j, _)) if j == i => return ok(k, 0),
        Some((_, Some(_))) => return fail(k, badge::EXISTS),
        Some((_, None)) if dir.is_some() => return fail(k, badge::NOT_DIR),
        Some((j, None)) => Some(j),
        None => None,
    };
    let before = fs.files[i];
    let gone = replaced.map(|j| (j, fs.files[j]));
    fs.files[i].e.parent = tp;
    fs.files[i].e.name = t;
    if let Some((j, _)) = gone {
        fs.files[j].live = false;
    }
    if !write_dir().await {
        let fs = me();
        fs.files[i] = before;
        if let Some((j, old)) = gone {
            fs.files[j] = old;
        }
        return error(k, Error::BadAddr);
    }
    if let Some((j, old)) = gone {
        me().files[j].gen = old.gen.wrapping_add(1).max(1);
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
