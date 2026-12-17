//! Capability manifests: what a disk program needs, declared in its own
//! ELF, so that the root actor grants exactly that.
//!
//! A program declares its needs with `rt::manifest!`, which writes them
//! as text, one need per line, into the ELF section [`SECTION`]:
//!
//! | line          | the program gets                                        |
//! |---------------|---------------------------------------------------------|
//! | `workers`     | `Setup::Workers`: actors of its own, on several harts   |
//! | `timer`       | `Setup::Timer`: the kernel's timer actor                |
//! | `window`      | `Setup::Display`, `Own`, `Clock`: a window, when run from a desktop shell |
//! | `shells`      | `Setup::Shells`: shells to run in its windows (the terminal) |
//! | `observe`     | `Setup::Observe`: the trace service's `#snapshot` (the monitor) |
//! | `data`        | `Setup::Data`: its own read-write directory, `data/NAME` |
//! | `dir PATH`    | `Setup::Dir`: a read-only view of directory `PATH`      |
//!
//! Every program gets its console and `#start`. One with no manifest gets
//! nothing else. Version 1: lines this version does not know are refused
//! (the program is not started), so a newer program fails loudly on an
//! older system rather than running without what it asked for.

/// The ELF section that holds a program's manifest.
pub const SECTION: &str = ".stage.manifest";

/// Most `dir` lines in one manifest.
pub const MAX_DIRS: usize = 2;

/// One need.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Need<'a> {
    Workers,
    Timer,
    Window,
    Shells,
    Observe,
    Data,
    Dir(&'a str),
}

impl<'a> Need<'a> {
    /// The need on line `line` (without its newline).
    pub fn parse(line: &'a str) -> Option<Need<'a>> {
        Some(match line.trim() {
            "workers" => Need::Workers,
            "timer" => Need::Timer,
            "window" => Need::Window,
            "shells" => Need::Shells,
            "observe" => Need::Observe,
            "data" => Need::Data,
            l => Need::Dir(l.strip_prefix("dir ").map(str::trim).filter(|p| !p.is_empty())?),
        })
    }
}

/// Why a manifest was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    NotUtf8,
    /// A line that is no need this version knows.
    Unknown,
    /// More than [`MAX_DIRS`] `dir` lines.
    TooManyDirs,
}

/// A parsed manifest.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Manifest<'a> {
    pub workers: bool,
    pub timer: bool,
    pub window: bool,
    pub shells: bool,
    pub observe: bool,
    pub data: bool,
    pub dirs: [Option<&'a str>; MAX_DIRS],
}

impl<'a> Manifest<'a> {
    /// No manifest: the console only.
    pub const NONE: Manifest<'static> = Manifest { workers: false, timer: false, window: false, shells: false, observe: false, data: false, dirs: [None; MAX_DIRS] };

    /// Parse the text of a manifest section.
    pub fn parse(text: &'a [u8]) -> Result<Manifest<'a>, Error> {
        let text = core::str::from_utf8(text).map_err(|_| Error::NotUtf8)?;
        let mut m = Manifest::NONE;
        let mut dirs = 0;
        for line in text.split('\n').map(str::trim).filter(|l| !l.is_empty()) {
            match Need::parse(line).ok_or(Error::Unknown)? {
                Need::Workers => m.workers = true,
                Need::Timer => m.timer = true,
                Need::Window => m.window = true,
                Need::Shells => m.shells = true,
                Need::Observe => m.observe = true,
                Need::Data => m.data = true,
                Need::Dir(p) => {
                    *m.dirs.get_mut(dirs).ok_or(Error::TooManyDirs)? = Some(p);
                    dirs += 1;
                }
            }
        }
        Ok(m)
    }

    /// The manifest of `elf`: [`Manifest::NONE`] if it has no
    /// [`SECTION`] (or is not an ELF this can read).
    pub fn of_elf(elf: &'a [u8]) -> Result<Manifest<'a>, Error> {
        match section(elf, SECTION) {
            Some(text) => Manifest::parse(text),
            None => Ok(Manifest::NONE),
        }
    }

    /// The needs, in the order of the table above, for messages: calls
    /// `f` with each one's name (`dir` with its path).
    pub fn each(&self, mut f: impl FnMut(&str, Option<&str>)) {
        for (on, name) in [(self.workers, "workers"), (self.timer, "timer"), (self.window, "window"), (self.shells, "shells"), (self.observe, "observe"), (self.data, "data")] {
            if on {
                f(name, None);
            }
        }
        for p in self.dirs.iter().flatten() {
            f("dir", Some(p));
        }
    }
}

fn u16_at(b: &[u8], o: usize) -> Option<usize> {
    Some(u16::from_le_bytes(b.get(o..o + 2)?.try_into().ok()?) as usize)
}

fn u32_at(b: &[u8], o: usize) -> Option<usize> {
    Some(u32::from_le_bytes(b.get(o..o + 4)?.try_into().ok()?) as usize)
}

fn u64_at(b: &[u8], o: usize) -> Option<usize> {
    Some(u64::from_le_bytes(b.get(o..o + 8)?.try_into().ok()?) as usize)
}

/// The bytes of the section called `name` in a 64-bit little-endian
/// ELF, if it has one.
pub fn section<'a>(elf: &'a [u8], name: &str) -> Option<&'a [u8]> {
    if elf.get(..4)? != b"\x7fELF" || *elf.get(4)? != 2 || *elf.get(5)? != 1 {
        return None;
    }
    let (shoff, shentsize, shnum, shstrndx) = (u64_at(elf, 0x28)?, u16_at(elf, 0x3a)?, u16_at(elf, 0x3c)?, u16_at(elf, 0x3e)?);
    if shentsize < 64 {
        return None;
    }
    let header = |i: usize| shoff.checked_add(i.checked_mul(shentsize)?);
    let strtab = header(shstrndx)?;
    let (str_off, str_size) = (u64_at(elf, strtab + 0x18)?, u64_at(elf, strtab + 0x20)?);
    let names = elf.get(str_off..str_off.checked_add(str_size)?)?;
    for i in 0..shnum {
        let h = header(i)?;
        let at = u32_at(elf, h)?;
        let n = names.get(at..)?;
        let n = &n[..n.iter().position(|&b| b == 0)?];
        if n == name.as_bytes() {
            let (off, size) = (u64_at(elf, h + 0x18)?, u64_at(elf, h + 0x20)?);
            return elf.get(off..off.checked_add(size)?);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::vec::Vec;

    /// A minimal ELF: the header, a null section, the manifest section
    /// and the section-name table.
    fn elf(manifest: &[u8]) -> Vec<u8> {
        let names = b"\0.stage.manifest\0.shstrtab\0";
        let mut e = std::vec![0u8; 64];
        e[..6].copy_from_slice(b"\x7fELF\x02\x01");
        let text_off = e.len();
        e.extend_from_slice(manifest);
        let names_off = e.len();
        e.extend_from_slice(names);
        let shoff = e.len();
        let mut sh = |name: u32, off: usize, size: usize| {
            let mut h = [0u8; 64];
            h[..4].copy_from_slice(&name.to_le_bytes());
            h[0x18..0x20].copy_from_slice(&(off as u64).to_le_bytes());
            h[0x20..0x28].copy_from_slice(&(size as u64).to_le_bytes());
            e.extend_from_slice(&h);
        };
        sh(0, 0, 0);
        sh(1, text_off, manifest.len());
        sh(17, names_off, names.len());
        e[0x28..0x30].copy_from_slice(&(shoff as u64).to_le_bytes());
        e[0x3a..0x3c].copy_from_slice(&64u16.to_le_bytes());
        e[0x3c..0x3e].copy_from_slice(&3u16.to_le_bytes());
        e[0x3e..0x40].copy_from_slice(&2u16.to_le_bytes());
        e
    }

    #[test]
    fn finds_the_section_and_parses_it() {
        let e = elf(b"workers\ntimer\ndata\ndir www\n");
        let m = Manifest::of_elf(&e).unwrap();
        assert!(m.workers && m.timer && m.data && !m.window && !m.observe);
        assert_eq!(m.dirs, [Some("www"), None]);
        let mut seen = Vec::new();
        m.each(|n, p| seen.push((std::string::String::from(n), p.map(std::string::String::from))));
        assert_eq!(seen.len(), 4);
        assert_eq!(seen[3], ("dir".into(), Some("www".into())));
    }

    #[test]
    fn no_section_means_the_console_only() {
        assert_eq!(Manifest::of_elf(&[0u8; 64]), Ok(Manifest::NONE));
        assert_eq!(Manifest::of_elf(b"\x7fELF"), Ok(Manifest::NONE));
    }

    #[test]
    fn refuses_what_it_does_not_know() {
        assert_eq!(Manifest::parse(b"workers\nnet\n"), Err(Error::Unknown));
        assert_eq!(Manifest::parse(b"dir \n"), Err(Error::Unknown));
        assert_eq!(Manifest::parse(b"dir a\ndir b\ndir c\n"), Err(Error::TooManyDirs));
        assert_eq!(Manifest::parse(&[0xff]), Err(Error::NotUtf8));
        assert_eq!(Manifest::parse(b""), Ok(Manifest::NONE));
    }
}
