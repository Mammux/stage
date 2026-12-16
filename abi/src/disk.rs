//! The disk format of the writable file system (direction 13), shared by
//! the file system actor and the kernel build, which formats the disk
//! image.
//!
//! The disk is copy-on-write: new data only goes to free sectors, and a
//! change becomes visible when a new directory table is written. There are
//! two table slots; each commit writes the slot that is *not* current,
//! with the next sequence number and a checksum. Mounting takes the valid
//! slot with the higher sequence number, so a commit torn by a crash
//! leaves the previous table in force, and the data it names was never
//! overwritten.
//!
//! ```text
//! sector 0                superblock (SUPER_MAGIC, version, sectors, data start)
//! sectors 1 ..= 64        table slot A
//! sectors 65 ..= 128      table slot B
//! sectors DATA_START ..   file data, each file one contiguous run of sectors
//! ```
//!
//! A table slot is a [`DirHeader`] and up to [`MAX_ENTRIES`] [`Entry`]
//! records. Every file and directory of the whole tree is one entry, which
//! names its parent directory by id; the root directory is [`ROOT`] and
//! has no entry. Only the header and the entries in use are written (and
//! checksummed), so a commit costs what the tree holds, not the slot.
//!
//! Paths are names separated by `/`, resolved from a directory (see
//! [`walk`]). There is no `..`: a path cannot leave the directory it starts
//! from, which is what makes a directory capability confine its holder.

pub const SECTOR: usize = 512;
pub const SUPER_MAGIC: u64 = u64::from_le_bytes(*b"STAGEFS1");
pub const DIR_MAGIC: u64 = u64::from_le_bytes(*b"STAGEDIR");
/// 2: directories (one table of entries with parents). 1 was a flat list
/// of 127 files.
pub const VERSION: u64 = 2;
/// Sectors per table slot.
pub const DIR_SECTORS: u64 = 64;
pub const DIR_BYTES: usize = DIR_SECTORS as usize * SECTOR;
/// The first sector of slot 0 and slot 1.
pub const DIR_SLOT: [u64; 2] = [1, 1 + DIR_SECTORS];
/// The first data sector.
pub const DATA_START: u64 = 160;
/// Bytes of the table header and of one entry.
const HEADER: usize = 32;
const ENTRY: usize = 64;
/// Files and directories on a disk: what fits in one slot after the header.
pub const MAX_ENTRIES: usize = (DIR_BYTES - HEADER) / ENTRY;
/// The size of the disk image the build makes: 16 MiB.
pub const IMAGE_SECTORS: u64 = 32768;
/// The longest name of one file or directory.
pub const NAME_MAX: usize = 32;
/// The longest path.
pub const PATH_MAX: usize = 255;
/// The root directory's id.
pub const ROOT: u32 = 0;
/// [`Entry::kind`].
pub const FILE: u32 = 0;
pub const DIR: u32 = 1;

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
    /// [`checksum`] of the slot's used bytes with this field zero.
    pub sum: u64,
}

/// One file or directory.
///
/// ```text
/// 0   name, NUL-padded (NAME_MAX bytes)
/// 32  parent directory id (u32)
/// 36  id (u32; directories' ids are what directory capabilities name)
/// 40  kind (u32: FILE or DIR)
/// 44  reserved (u32, zero)
/// 48  byte offset of the data on the disk (u64; files)
/// 56  length in bytes (u64; files)
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry {
    pub name: [u8; NAME_MAX],
    pub parent: u32,
    pub id: u32,
    pub kind: u32,
    pub offset: u64,
    pub len: u64,
}

impl Entry {
    pub const EMPTY: Entry = Entry { name: [0; NAME_MAX], parent: 0, id: 0, kind: FILE, offset: 0, len: 0 };

    /// An entry named `name` (at most [`NAME_MAX`] bytes) in `parent`.
    pub fn new(name: &[u8], parent: u32, id: u32, kind: u32, offset: u64, len: u64) -> Entry {
        let mut e = Entry { parent, id, kind, offset, len, ..Entry::EMPTY };
        e.name[..name.len()].copy_from_slice(name);
        e
    }

    pub fn name(&self) -> &[u8] {
        &self.name[..self.name.iter().position(|&c| c == 0).unwrap_or(NAME_MAX)]
    }

    pub fn is_dir(&self) -> bool {
        self.kind == DIR
    }
}

const SUM_AT: usize = 24;

/// Bytes of a table with `count` entries.
pub const fn used_bytes(count: usize) -> usize {
    HEADER + count * ENTRY
}

/// Bytes to write for a table with `count` entries: whole sectors.
pub const fn used_sectors_bytes(count: usize) -> usize {
    used_bytes(count).div_ceil(SECTOR) * SECTOR
}

/// FNV-1a over a table's used bytes, reading the checksum field as zero.
pub fn checksum(used: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for (i, &b) in used.iter().enumerate() {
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

fn get32(b: &[u8], at: usize) -> u32 {
    let mut w = [0u8; 4];
    w.copy_from_slice(&b[at..at + 4]);
    u32::from_le_bytes(w)
}

fn put(b: &mut [u8], at: usize, v: u64) {
    b[at..at + 8].copy_from_slice(&v.to_le_bytes());
}

fn put32(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_le_bytes());
}

/// Parse sector 0; `None` if it is not this file system (or an older
/// version of it).
pub fn parse_super(s: &[u8]) -> Option<Super> {
    if s.len() < 32 || get(s, 0) != SUPER_MAGIC || get(s, 8) != VERSION {
        return None;
    }
    let sup = Super { magic: get(s, 0), version: get(s, 8), sectors: get(s, 16), data_start: get(s, 24) };
    (sup.data_start >= DIR_SLOT[1] + DIR_SECTORS && sup.data_start <= sup.sectors).then_some(sup)
}

/// Check a table slot; returns its header if it is valid.
pub fn parse_dir(slot: &[u8]) -> Option<DirHeader> {
    if slot.len() < HEADER {
        return None;
    }
    let h = DirHeader { magic: get(slot, 0), seq: get(slot, 8), count: get(slot, 16), sum: get(slot, 24) };
    if h.magic != DIR_MAGIC || h.count as usize > MAX_ENTRIES || slot.len() < used_bytes(h.count as usize) {
        return None;
    }
    (h.sum == checksum(&slot[..used_bytes(h.count as usize)])).then_some(h)
}

/// Entry `i` of a table slot.
pub fn entry(slot: &[u8], i: usize) -> Entry {
    let at = HEADER + ENTRY * i;
    let mut name = [0u8; NAME_MAX];
    name.copy_from_slice(&slot[at..at + NAME_MAX]);
    Entry { name, parent: get32(slot, at + 32), id: get32(slot, at + 36), kind: get32(slot, at + 40), offset: get(slot, at + 48), len: get(slot, at + 56) }
}

/// Write a table with `entries` and sequence number `seq` to the start of
/// `slot`; returns how many bytes to write to the disk (whole sectors).
pub fn write_dir(slot: &mut [u8], seq: u64, entries: &[Entry]) -> usize {
    assert!(entries.len() <= MAX_ENTRIES && slot.len() >= DIR_BYTES);
    let n = used_sectors_bytes(entries.len());
    let slot = &mut slot[..n];
    slot.fill(0);
    put(slot, 0, DIR_MAGIC);
    put(slot, 8, seq);
    put(slot, 16, entries.len() as u64);
    for (i, e) in entries.iter().enumerate() {
        let at = HEADER + ENTRY * i;
        slot[at..at + NAME_MAX].copy_from_slice(&e.name);
        put32(slot, at + 32, e.parent);
        put32(slot, at + 36, e.id);
        put32(slot, at + 40, e.kind);
        put(slot, at + 48, e.offset);
        put(slot, at + 56, e.len);
    }
    let sum = checksum(&slot[..used_bytes(entries.len())]);
    put(slot, SUM_AT, sum);
    n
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

/// The name of one file or directory: 1 to [`NAME_MAX`] bytes of
/// printable ASCII, no spaces, no `/`, and not `.` or `..`.
pub fn valid_name(name: &[u8]) -> bool {
    (1..=NAME_MAX).contains(&name.len()) && name.iter().all(|&c| (0x21..0x7f).contains(&c) && c != b'/') && name != b"." && name != b".."
}

/// The names of a path, without a leading or trailing `/`. `None` if the
/// path is too long or a name in it is not valid (an empty path names the
/// directory it is resolved from).
pub fn components(path: &[u8]) -> Option<impl Iterator<Item = &[u8]> + Clone> {
    if path.len() > PATH_MAX {
        return None;
    }
    let p = path.strip_prefix(b"/").unwrap_or(path);
    let p = p.strip_suffix(b"/").unwrap_or(p);
    let mut parts = p.split(|&c| c == b'/');
    if !p.is_empty() && !parts.clone().all(valid_name) {
        return None;
    }
    if p.is_empty() {
        parts.next(); // the one empty part
    }
    Some(parts)
}

/// A path that names something (not only the directory it starts from).
pub fn valid_path(path: &[u8]) -> bool {
    components(path).is_some_and(|mut c| c.next().is_some())
}

/// Why a path names nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PathError {
    /// Too long, or a name in it is not valid.
    Bad,
    /// A directory on the way does not exist.
    NotFound,
    /// A name on the way is a file.
    NotDir,
}

/// What [`walk`] found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Walk<'a> {
    /// The directory holding the last name (for an empty path, the
    /// directory the walk started from).
    pub parent: u32,
    /// The last name; empty for an empty path.
    pub name: &'a [u8],
    /// What the last name is, if it exists: the entry's index and, for a
    /// directory, its id.
    pub found: Option<(usize, Option<u32>)>,
}

impl Walk<'_> {
    /// The directory the path names, if it names one.
    pub fn dir(&self) -> Option<u32> {
        if self.name.is_empty() {
            Some(self.parent)
        } else {
            self.found?.1
        }
    }
}

/// Resolve `path` from directory `from`. `child(dir, name)` looks a name
/// up in a directory: the entry's index and, for a directory, its id.
pub fn walk<'a>(path: &'a [u8], from: u32, mut child: impl FnMut(u32, &[u8]) -> Option<(usize, Option<u32>)>) -> Result<Walk<'a>, PathError> {
    let mut parts = components(path).ok_or(PathError::Bad)?.peekable();
    let mut w = Walk { parent: from, name: b"", found: None };
    while let Some(name) = parts.next() {
        let found = child(w.parent, name);
        if parts.peek().is_none() {
            return Ok(Walk { parent: w.parent, name, found });
        }
        w.parent = match found {
            Some((_, Some(id))) => id,
            Some((_, None)) => return Err(PathError::NotDir),
            None => return Err(PathError::NotFound),
        };
    }
    Ok(w)
}

/// Format `img` (a whole number of sectors) with `files`, packed from
/// `DATA_START` on. File names are paths from the root; the directories
/// on their way are made as needed. Returns `false` if they do not fit,
/// or a path is not valid or names a file on the way.
pub fn format(img: &mut [u8], files: &[(&[u8], &[u8])]) -> bool {
    if img.len() % SECTOR != 0 || img.len() < DATA_START as usize * SECTOR || files.iter().any(|(n, _)| !valid_path(n)) {
        return false;
    }
    let sectors = (img.len() / SECTOR) as u64;
    img.fill(0);
    put(img, 0, SUPER_MAGIC);
    put(img, 8, VERSION);
    put(img, 16, sectors);
    put(img, 24, DATA_START);
    let mut entries = [Entry::EMPTY; MAX_ENTRIES];
    let mut n = 0;
    let mut next_id = ROOT + 1;
    let mut at = DATA_START as usize * SECTOR;
    for (path, data) in files {
        let mut parent = ROOT;
        let mut parts = components(path).unwrap().peekable();
        while let Some(name) = parts.next() {
            let found = entries[..n].iter().position(|e| e.parent == parent && e.name() == name);
            let last = parts.peek().is_none();
            if last {
                if found.is_some() || n == MAX_ENTRIES || at + data.len() > img.len() {
                    return false;
                }
                entries[n] = Entry::new(name, parent, next_id, FILE, at as u64, data.len() as u64);
                next_id += 1;
                n += 1;
                img[at..at + data.len()].copy_from_slice(data);
                at += data.len().next_multiple_of(SECTOR);
            } else {
                parent = match found {
                    Some(i) if entries[i].is_dir() => entries[i].id,
                    Some(_) => return false,
                    None if n == MAX_ENTRIES => return false,
                    None => {
                        entries[n] = Entry::new(name, parent, next_id, DIR, 0, 0);
                        next_id += 1;
                        n += 1;
                        next_id - 1
                    }
                };
            }
        }
    }
    let a = DIR_SLOT[0] as usize * SECTOR;
    write_dir(&mut img[a..a + DIR_BYTES], 1, &entries[..n]);
    true
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::format;
    use std::vec;
    use std::vec::Vec;

    fn slot(img: &[u8], i: usize) -> &[u8] {
        let a = DIR_SLOT[i] as usize * SECTOR;
        &img[a..a + DIR_BYTES]
    }

    /// A walk over a table, as the file system does it.
    fn lookup<'a>(t: &[Entry], path: &'a [u8], from: u32) -> Result<Walk<'a>, PathError> {
        walk(path, from, |dir, name| {
            let i = t.iter().position(|e| e.parent == dir && e.name() == name)?;
            Some((i, t[i].is_dir().then_some(t[i].id)))
        })
    }

    #[test]
    fn format_makes_directories_and_parses_back() {
        let mut img = vec![0u8; 256 * SECTOR];
        assert!(format(&mut img, &[(b"hello", b"hi there"), (b"www/a", &[7u8; 600]), (b"www/b", b"b"), (b"etc/ssh/keys", b"k")]));
        assert!(parse_super(&img[..SECTOR]).is_some());
        let (s, h) = current(slot(&img, 0), slot(&img, 1)).unwrap();
        assert_eq!((s, h.seq, h.count), (0, 1, 7));
        let t: Vec<Entry> = (0..h.count as usize).map(|i| entry(slot(&img, 0), i)).collect();
        // hello, www/, www/a, www/b, etc/, etc/ssh/, etc/ssh/keys
        assert_eq!(t[1].name(), b"www");
        assert!(t[1].is_dir() && t[1].parent == ROOT);
        assert_eq!((t[2].name(), t[2].parent), (&b"a"[..], t[1].id));
        assert_eq!(t[2].offset, (DATA_START + 1) * SECTOR as u64);
        assert_eq!(img[t[2].offset as usize], 7);
        let w = lookup(&t, b"etc/ssh/keys", ROOT).unwrap();
        assert_eq!(w.found, Some((6, None)));
        assert_eq!(t[6].len, 1);
    }

    #[test]
    fn format_refuses_a_file_on_the_way_and_duplicates() {
        let mut img = vec![0u8; 256 * SECTOR];
        assert!(!format(&mut img, &[(b"a", b"1"), (b"a/b", b"2")]));
        assert!(!format(&mut img, &[(b"a", b"1"), (b"a", b"2")]));
        assert!(!format(&mut img, &[(b"../x", b"1")]));
    }

    #[test]
    fn newer_valid_slot_wins_and_torn_slot_is_ignored() {
        let e = [Entry::new(b"x", ROOT, 1, FILE, 16384 * 8, 3)];
        let mut a = vec![0u8; DIR_BYTES];
        let mut b = vec![0u8; DIR_BYTES];
        assert_eq!(write_dir(&mut a, 4, &e), SECTOR);
        write_dir(&mut b, 5, &[]);
        assert_eq!(current(&a, &b).unwrap().0, 1);
        b[20] ^= 1; // torn
        assert_eq!(current(&a, &b).unwrap().0, 0);
        a[HEADER + 33] ^= 1; // an entry torn
        assert!(current(&a, &b).is_none());
        assert!(MAX_ENTRIES >= 500);
    }

    #[test]
    fn a_full_table_round_trips() {
        let mut t = [Entry::EMPTY; MAX_ENTRIES];
        for (i, e) in t.iter_mut().enumerate() {
            *e = Entry::new(format!("f{i}").as_bytes(), ROOT, i as u32 + 1, FILE, i as u64 * 512, 1);
        }
        let mut s = vec![0u8; DIR_BYTES];
        assert_eq!(write_dir(&mut s, 9, &t), DIR_BYTES);
        let h = parse_dir(&s).unwrap();
        assert_eq!(h.count as usize, MAX_ENTRIES);
        assert_eq!(entry(&s, MAX_ENTRIES - 1), t[MAX_ENTRIES - 1]);
    }

    #[test]
    fn names_and_paths() {
        assert!(valid_name(b"notes.txt"));
        assert!(valid_name(&[b'n'; 32]));
        assert!(!valid_name(&[b'n'; 33]));
        assert!(!valid_name(b""));
        assert!(!valid_name(b"a b"));
        assert!(!valid_name(b"a/b"));
        assert!(!valid_name(b".."));
        assert!(!valid_name(b"."));
        assert!(valid_path(b"www/index.html"));
        assert!(valid_path(b"/www/"));
        assert!(!valid_path(b""));
        assert!(!valid_path(b"/"));
        assert!(!valid_path(b"a//b"));
        assert!(!valid_path(b"www/../readme"));
        assert!(!valid_path(&[b'a'; PATH_MAX + 1]));
        assert_eq!(components(b"").unwrap().count(), 0);
        assert_eq!(components(b"/").unwrap().count(), 0);
    }

    #[test]
    fn walks_stay_inside_their_directory() {
        let www = 2;
        let t = [
            Entry::new(b"readme", ROOT, 1, FILE, 0, 1),
            Entry::new(b"www", ROOT, www, DIR, 0, 0),
            Entry::new(b"index.html", www, 3, FILE, 0, 1),
        ];
        // From the root.
        let w = lookup(&t, b"www/index.html", ROOT).unwrap();
        assert_eq!((w.parent, w.name, w.found), (www, &b"index.html"[..], Some((2, None))));
        assert_eq!(lookup(&t, b"www", ROOT).unwrap().dir(), Some(www));
        assert_eq!(lookup(&t, b"", ROOT).unwrap().dir(), Some(ROOT));
        // From www: its files, and nothing outside.
        assert_eq!(lookup(&t, b"index.html", www).unwrap().found, Some((2, None)));
        assert_eq!(lookup(&t, b"/index.html", www).unwrap().found, Some((2, None)));
        assert_eq!(lookup(&t, b"readme", www).unwrap().found, None);
        assert_eq!(lookup(&t, b"../readme", www), Err(PathError::Bad));
        // A new name, a missing directory, and a file on the way.
        let w = lookup(&t, b"www/new", ROOT).unwrap();
        assert_eq!((w.parent, w.found), (www, None));
        assert_eq!(lookup(&t, b"nope/new", ROOT), Err(PathError::NotFound));
        assert_eq!(lookup(&t, b"readme/x", ROOT), Err(PathError::NotDir));
        assert_eq!(lookup(&t, b"readme", ROOT).unwrap().dir(), None);
    }
}
