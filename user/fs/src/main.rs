//! Read-only file system actor (milestone 7) over a flat archive on disk.
//!
//! The disk holds a `STAGEARC` archive (the same format as the initial
//! archive, with every file starting on a 512-byte sector). `#start` with
//! caps [name server lookup capability] and a continuation: the actor
//! looks the block driver up by name (direction 11), reads the directory
//! from the first four sectors and answers `#ok(files)`.
//!
//! The block driver can be restarted under a new actor by its supervisor.
//! When a send to it fails with `Dead`, the file system keeps the
//! request, looks `blk` up again (waiting until it is registered) and
//! sends it to the new driver. Requests that were already at the old
//! driver were the caller's: their continuations break with `HolderDead`.
//! `#crash` through the unbadged capability faults on purpose, to try out
//! supervision.
//!
//! - `#open` + name payload, with a continuation: `#file(index, size)`, or
//!   `#error` if there is no such file.
//! - `#read(index, offset)` with a continuation, `offset` a multiple of 512:
//!   the actor turns it into a `#read(sector, count)` to the block driver
//!   and passes the caller's continuation along, so the driver answers the
//!   caller directly with `#done(status, sector)` and up to 2 KiB of data.
//!   The last chunk is padded to a whole sector; the caller knows the size.
//! - `#list` with a continuation: a `#files(count)` whose payload lists one
//!   `name size` per line.
#![no_std]
#![no_main]

use protocols::fs as fs_protocol;
use protocols::fs::{FsError, Incoming, Request, Response};
use rt::abi::{tag, ArchiveEntry, ArchiveHeader, CapSlot, Delivery, Error, Message, ARCHIVE_MAGIC, NO_CAP, PAYLOAD_MAX};
use rt::exec::{ask, Executor};

const SECTOR: u64 = 512;
const MAX_FILES: usize = (PAYLOAD_MAX - 16) / 32;

/// Reads that wait for the block driver to come back.
const PENDING: usize = 8;

struct Fs {
    names: CapSlot,
    blk: CapSlot,
    count: usize,
    files: [ArchiveEntry; MAX_FILES],
    /// `(continuation, sector, count)` of reads the old driver refused.
    pending: [(CapSlot, u64, u64); PENDING],
    reconnecting: bool,
    exec: Executor<2, 32>,
}

static mut FS: Fs = Fs {
    names: NO_CAP,
    blk: NO_CAP,
    count: 0,
    files: [ArchiveEntry { name: [0; 16], offset: 0, len: 0 }; MAX_FILES],
    pending: [(NO_CAP, 0, 0); PENDING],
    reconnecting: false,
    exec: Executor::new(),
};

/// The actor's state. Tasks call this afresh after every `.await`.
fn me() -> &'static mut Fs {
    unsafe { &mut *core::ptr::addr_of_mut!(FS) }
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

/// `#start`: find the driver, read the directory, answer `k`.
async fn start(k: CapSlot) {
    let mut reply = Message::with(tag!("error"), [Error::Dead.code() as u64]);
    // A driver that dies under us is looked up again, a few times.
    for _ in 0..4 {
        if !find_blk().await {
            break;
        }
        let count = (PAYLOAD_MAX as u64) / SECTOR;
        let Ok(a) = ask(me().blk, &Message::with(tag!("read"), [0, count])) else { continue };
        let d = a.await;
        if d.tag != tag!("done") {
            continue;
        }
        let ok = d.data[0] == 0;
        reply = match ok.then(|| load_dir(me(), d.payload())).flatten() {
            Some(n) => {
                rt::println!("fs: {} file(s) on disk", n);
                Message::with(tag!("ok"), [n as u64])
            }
            None => {
                rt::println!("fs: no archive on disk");
                Message::with(tag!("error"), [Error::BadAddr.code() as u64])
            }
        };
        break;
    }
    let _ = rt::send(k, NO_CAP, &reply);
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
            match rt::send(fs.blk, p.0, &Message::with(tag!("read"), [p.1, p.2])) {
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
    respond(reply, Response::Error(FsError::from_code(e.code())));
}

fn respond(reply: CapSlot, response: Response<'_>) {
    let wire = response.encode();
    let _ = rt::send_buf(reply, NO_CAP, &wire.message, wire.payload);
}

fn handle_request(fs: &mut Fs, incoming: Incoming<'_>) {
    match incoming.request {
        Request::Open { name: want } => match fs.files[..fs.count].iter().position(|e| name(e) == want) {
            Some(i) => respond(incoming.reply, Response::File { index: i as u64, size: fs.files[i].len }),
            None => error(incoming.reply, Error::BadCap),
        },
        Request::Read { file, offset } => {
            let i = file as usize;
            let Some(e) = fs.files[..fs.count].get(i) else {
                return error(incoming.reply, Error::BadCap);
            };
            if offset % SECTOR != 0 || offset >= e.len {
                return error(incoming.reply, Error::BadAddr);
            }
            let sectors = (e.len - offset).div_ceil(SECTOR).min(PAYLOAD_MAX as u64 / SECTOR);
            let sector = (e.offset + offset) / SECTOR;
            let m = Message::with(tag!("read"), [sector, sectors]);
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
            respond(incoming.reply, Response::Files { count: fs.count as u64, listing: &out[..n] });
        }
    }
}

/// Parse the directory sectors; returns the number of files.
fn load_dir(fs: &mut Fs, dir: &[u8]) -> Option<usize> {
    if dir.len() < 16 {
        return None;
    }
    let h = unsafe { (dir.as_ptr() as *const ArchiveHeader).read_unaligned() };
    let n = h.count as usize;
    if h.magic != ARCHIVE_MAGIC || n > MAX_FILES || 16 + 32 * n > dir.len() {
        return None;
    }
    for i in 0..n {
        let e = unsafe { (dir.as_ptr().add(16 + 32 * i) as *const ArchiveEntry).read_unaligned() };
        if e.offset % SECTOR != 0 {
            return None;
        }
        fs.files[i] = e;
    }
    fs.count = n;
    Some(n)
}

/// `name size\n` lines for `#list`.
fn listing(fs: &Fs, out: &mut [u8; PAYLOAD_MAX]) -> usize {
    let mut len = 0;
    let mut put = |b: &[u8]| {
        let n = b.len().min(PAYLOAD_MAX - len);
        out[len..len + n].copy_from_slice(&b[..n]);
        len += n;
    };
    for e in &fs.files[..fs.count] {
        put(name(e));
        put(b" ");
        let mut digits = [0u8; 20];
        let mut i = digits.len();
        let mut v = e.len;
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

fn fs(_state: usize, d: &'static Delivery) {
    let fs = me();
    if fs.exec.deliver(d) {
        return;
    }
    if fs_protocol::is_request_tag(d.tag) {
        match fs_protocol::decode_request(d) {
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
