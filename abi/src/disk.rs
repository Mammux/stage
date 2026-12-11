//! The disk format of the writable file system (direction 13), shared by
//! the file system actor and the kernel build, which formats the disk
//! image.
//!
//! The disk is copy-on-write: new data only goes to free sectors, and a
//! change becomes visible when a new directory is written. There are two
//! directory slots; each commit writes the slot that is *not* current,
//! with the next sequence number and a checksum. Mounting takes the valid
//! slot with the higher sequence number, so a commit torn by a crash
//! leaves the previous directory in force, and the data it names was never
//! overwritten.
//!
//! ```text
//! sector 0                superblock (SUPER_MAGIC, version, sectors, data start)
//! sectors 1 ..= 8         directory slot A
//! sectors 9 ..= 16        directory slot B
//! sectors DATA_START ..   file data, each file one contiguous run of sectors
//! ```
//!
//! A directory slot is a [`DirHeader`] and up to [`MAX_FILES`]
//! [`ArchiveEntry`](crate::ArchiveEntry) records: the name, the byte offset
//! of the file on the disk (a multiple of [`SECTOR`]) and its length.

use crate::ArchiveEntry;

pub const SECTOR: usize = 512;
pub const SUPER_MAGIC: u64 = u64::from_le_bytes(*b"STAGEFS1");
pub const DIR_MAGIC: u64 = u64::from_le_bytes(*b"STAGEDIR");
pub const VERSION: u64 = 1;
/// Sectors per directory slot.
pub const DIR_SECTORS: u64 = 8;
pub const DIR_BYTES: usize = DIR_SECTORS as usize * SECTOR;
/// The first sector of slot 0 and slot 1.
pub const DIR_SLOT: [u64; 2] = [1, 1 + DIR_SECTORS];
/// The first data sector.
pub const DATA_START: u64 = 32;
/// Files in a directory: what fits in one slot after the header.
pub const MAX_FILES: usize = (DIR_BYTES - core::mem::size_of::<DirHeader>()) / core::mem::size_of::<ArchiveEntry>();
/// The size of the disk image the build makes: 16 MiB.
pub const IMAGE_SECTORS: u64 = 32768;

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct Super {
    pub magic: u64,
    pub version: u64,
    pub sectors: u64,
    pub data_start: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct DirHeader {
    pub magic: u64,
    /// Higher is newer.
    pub seq: u64,
    pub count: u64,
    /// [`checksum`] of the slot with this field zero.
    pub sum: u64,
}

const SUM_AT: usize = 24;

/// FNV-1a over a directory slot, reading the checksum field as zero.
pub fn checksum(slot: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for (i, &b) in slot.iter().enumerate() {
        let b = if (SUM_AT..SUM_AT + 8).contains(&i) { 0 } else { b };
        h = (h ^ b as u64).wrapping_mul(0x0100_0000_01b3);
    }
    h
}

fn get(b: &[u8], at: usize) -> u64 {
    let mut w = [0u8; 8];
    w.copy_from_slice(&b[at..at + 8]);
    u64::from_le_bytes(w)
}

fn put(b: &mut [u8], at: usize, v: u64) {
    b[at..at + 8].copy_from_slice(&v.to_le_bytes());
}

/// Parse sector 0; `None` if it is not this file system.
pub fn parse_super(s: &[u8]) -> Option<Super> {
    if s.len() < 32 || get(s, 0) != SUPER_MAGIC || get(s, 8) != VERSION {
        return None;
    }
    let sup = Super { magic: get(s, 0), version: get(s, 8), sectors: get(s, 16), data_start: get(s, 24) };
    (sup.data_start >= DIR_SLOT[1] + DIR_SECTORS && sup.data_start <= sup.sectors).then_some(sup)
}

/// Check a directory slot; returns its header if it is valid.
pub fn parse_dir(slot: &[u8]) -> Option<DirHeader> {
    if slot.len() < DIR_BYTES {
        return None;
    }
    let slot = &slot[..DIR_BYTES];
    let h = DirHeader { magic: get(slot, 0), seq: get(slot, 8), count: get(slot, 16), sum: get(slot, 24) };
    (h.magic == DIR_MAGIC && h.count as usize <= MAX_FILES && h.sum == checksum(slot)).then_some(h)
}

/// Entry `i` of a directory slot.
pub fn entry(slot: &[u8], i: usize) -> ArchiveEntry {
    let at = 32 + 32 * i;
    let mut name = [0u8; 16];
    name.copy_from_slice(&slot[at..at + 16]);
    ArchiveEntry { name, offset: get(slot, at + 16), len: get(slot, at + 24) }
}

/// Write a directory slot with `entries` and sequence number `seq`.
pub fn write_dir(slot: &mut [u8], seq: u64, entries: &[ArchiveEntry]) {
    assert!(entries.len() <= MAX_FILES && slot.len() >= DIR_BYTES);
    let slot = &mut slot[..DIR_BYTES];
    slot.fill(0);
    put(slot, 0, DIR_MAGIC);
    put(slot, 8, seq);
    put(slot, 16, entries.len() as u64);
    for (i, e) in entries.iter().enumerate() {
        let at = 32 + 32 * i;
        slot[at..at + 16].copy_from_slice(&e.name);
        put(slot, at + 16, e.offset);
        put(slot, at + 24, e.len);
    }
    let sum = checksum(slot);
    put(slot, SUM_AT, sum);
}

/// The valid slot with the higher sequence number, as `(slot, header)`.
pub fn current(a: &[u8], b: &[u8]) -> Option<(usize, DirHeader)> {
    match (parse_dir(a), parse_dir(b)) {
        (Some(x), Some(y)) if y.seq > x.seq => Some((1, y)),
        (Some(x), _) => Some((0, x)),
        (None, Some(y)) => Some((1, y)),
        (None, None) => None,
    }
}

/// A file name as stored: 1 to 16 bytes, printable ASCII, no spaces or
/// NULs.
pub fn valid_name(name: &[u8]) -> bool {
    (1..=16).contains(&name.len()) && name.iter().all(|&c| (0x21..0x7f).contains(&c))
}

/// Format `img` (a whole number of sectors) with `files`, packed from
/// `DATA_START` on. Returns `false` if they do not fit.
pub fn format(img: &mut [u8], files: &[(&[u8], &[u8])]) -> bool {
    if img.len() % SECTOR != 0 || files.len() > MAX_FILES || files.iter().any(|(n, _)| !valid_name(n)) {
        return false;
    }
    let sectors = (img.len() / SECTOR) as u64;
    img.fill(0);
    put(img, 0, SUPER_MAGIC);
    put(img, 8, VERSION);
    put(img, 16, sectors);
    put(img, 24, DATA_START);
    let mut entries = [ArchiveEntry { name: [0; 16], offset: 0, len: 0 }; MAX_FILES];
    let mut at = DATA_START as usize * SECTOR;
    for (i, (name, data)) in files.iter().enumerate() {
        if at + data.len() > img.len() {
            return false;
        }
        entries[i].name[..name.len()].copy_from_slice(name);
        entries[i].offset = at as u64;
        entries[i].len = data.len() as u64;
        img[at..at + data.len()].copy_from_slice(data);
        at += data.len().next_multiple_of(SECTOR);
    }
    let a = DIR_SLOT[0] as usize * SECTOR;
    write_dir(&mut img[a..a + DIR_BYTES], 1, &entries[..files.len()]);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_and_parse() {
        let mut img = [0u8; 64 * SECTOR];
        assert!(format(&mut img, &[(b"hello", b"hi there"), (b"www/a", &[7u8; 600])]));
        assert!(parse_super(&img[..SECTOR]).is_some());
        let a = &img[SECTOR..SECTOR + DIR_BYTES];
        let b = &img[9 * SECTOR..9 * SECTOR + DIR_BYTES];
        let (slot, h) = current(a, b).unwrap();
        assert_eq!((slot, h.seq, h.count), (0, 1, 2));
        let e = entry(a, 1);
        assert_eq!(&e.name[..5], b"www/a");
        assert_eq!(e.offset, (DATA_START + 1) * SECTOR as u64);
        assert_eq!(img[e.offset as usize], 7);
    }

    #[test]
    fn newer_valid_slot_wins_and_torn_slot_is_ignored() {
        let e = [ArchiveEntry { name: *b"x\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0", offset: 16384, len: 3 }];
        let mut a = [0u8; DIR_BYTES];
        let mut b = [0u8; DIR_BYTES];
        write_dir(&mut a, 4, &e);
        write_dir(&mut b, 5, &[]);
        assert_eq!(current(&a, &b).unwrap().0, 1);
        b[100] ^= 1; // torn
        assert_eq!(current(&a, &b).unwrap().0, 0);
        assert!(MAX_FILES >= 127);
    }

    #[test]
    fn names() {
        assert!(valid_name(b"notes.txt"));
        assert!(!valid_name(b""));
        assert!(!valid_name(b"a b"));
        assert!(!valid_name(b"seventeen-bytes!!"));
    }
}
