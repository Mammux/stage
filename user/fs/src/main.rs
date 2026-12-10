//! Read-only file system actor (milestone 7) over a flat archive on disk.
//!
//! The disk holds a `STAGEARC` archive (the same format as the initial
//! archive, with every file starting on a 512-byte sector). `#start` with
//! caps [block driver] and a continuation: the actor reads the directory
//! from the first four sectors and answers `#ok(files)`.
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

use rt::abi::{tag, ArchiveEntry, ArchiveHeader, CapSlot, Delivery, Error, Message, ARCHIVE_MAGIC, NO_CAP, PAYLOAD_MAX, REPLY_NEW};

const SECTOR: u64 = 512;
const MAX_FILES: usize = (PAYLOAD_MAX - 16) / 32;

struct Fs {
    blk: CapSlot,
    start: CapSlot,
    dir_badge: u64,
    count: usize,
    files: [ArchiveEntry; MAX_FILES],
}

static mut FS: Fs = Fs { blk: NO_CAP, start: NO_CAP, dir_badge: 0, count: 0, files: [ArchiveEntry { name: [0; 16], offset: 0, len: 0 }; MAX_FILES] };

fn name(e: &ArchiveEntry) -> &[u8] {
    &e.name[..e.name.iter().position(|&c| c == 0).unwrap_or(16)]
}

fn error(reply: CapSlot, e: Error) {
    let _ = rt::send(reply, NO_CAP, &Message::with(tag!("error"), [e.code() as u64]));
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

fn fs(_state: usize, d: &Delivery) {
    let fs = unsafe { &mut *core::ptr::addr_of_mut!(FS) };
    match d.tag {
        t if t == tag!("start") => {
            fs.blk = rt::keep(d.caps[0]).expect("block driver cap");
            fs.start = rt::keep(d.reply).expect("start continuation");
            let count = (PAYLOAD_MAX as u64) / SECTOR;
            fs.dir_badge = rt::send(fs.blk, REPLY_NEW, &Message::with(tag!("read"), [0, count])).unwrap_or(0);
        }
        t if t == tag!("done") && d.is_reply(fs.dir_badge) => {
            let ok = d.data[0] == 0;
            let reply = match ok.then(|| load_dir(fs, unsafe { d.payload() })).flatten() {
                Some(n) => {
                    rt::println!("fs: {} file(s) on disk", n);
                    Message::with(tag!("ok"), [n as u64])
                }
                None => {
                    rt::println!("fs: no archive on disk");
                    Message::with(tag!("error"), [Error::BadAddr.code() as u64])
                }
            };
            let _ = rt::send(fs.start, NO_CAP, &reply);
        }
        t if t == tag!("open") => {
            let want = unsafe { d.payload() };
            match fs.files[..fs.count].iter().position(|e| name(e) == want) {
                Some(i) => {
                    let m = Message::with(tag!("file"), [i as u64, fs.files[i].len]);
                    let _ = rt::send(d.reply, NO_CAP, &m);
                }
                None => error(d.reply, Error::BadCap),
            }
        }
        t if t == tag!("read") => {
            let (i, off) = (d.data[0] as usize, d.data[1]);
            let Some(e) = fs.files[..fs.count].get(i) else {
                return error(d.reply, Error::BadCap);
            };
            if off % SECTOR != 0 || off >= e.len {
                return error(d.reply, Error::BadAddr);
            }
            let sectors = (e.len - off).div_ceil(SECTOR).min(PAYLOAD_MAX as u64 / SECTOR);
            let m = Message::with(tag!("read"), [(e.offset + off) / SECTOR, sectors]);
            // The caller's continuation goes along: the driver answers it.
            if rt::send(fs.blk, d.reply, &m).is_err() {
                error(d.reply, Error::Dead);
            }
        }
        t if t == tag!("list") => {
            let mut out = [0u8; PAYLOAD_MAX];
            let n = listing(fs, &mut out);
            let _ = rt::send_buf(d.reply, NO_CAP, &Message::with(tag!("files"), [fs.count as u64]), &out[..n]);
        }
        _ => {}
    }
}

rt::entry!(_start, fs);
