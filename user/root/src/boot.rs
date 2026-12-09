//! Booting the system (milestone 5c): the root actor's user-space ELF
//! loader.
//!
//! On `#boot(archive_len, timebase_hz)` the root actor finds the programs in
//! the initial archive (mapped read-only at `ARCHIVE_BASE`) and, for each:
//! asks the spawn actor for a domain, asks the memory actor to `#alloc` the
//! pages of every loadable segment and `#load` the file bytes into them,
//! waits for `#sync`, and asks the spawn actor for an actor at the ELF
//! entry. Then it maps the UART into the console driver's domain and wires
//! console driver and shell together. Every step is a message; the root
//! actor's handler is a state machine over the replies.

use rt::abi::layout::ARCHIVE_BASE;
use rt::abi::{prot, tag, ArchiveEntry, ArchiveHeader, CapSlot, Delivery, Message, ARCHIVE_MAGIC, NO_CAP, PAYLOAD_MAX, REPLY_NEW};
use rt::println;

// Slots the kernel fills before `#boot`.
const TIMER: CapSlot = CapSlot(0);
const REPORT: CapSlot = CapSlot(1);
const SPAWN: CapSlot = CapSlot(2);
const MEMORY: CapSlot = CapSlot(3);
const UART_LINE: CapSlot = CapSlot(4);
const UART_MMIO: CapSlot = CapSlot(5);

const PROGRAMS: [&str; 2] = ["console", "shell"];
/// Where the console driver sees the UART registers.
const UART_VA: u64 = 0x1000_0000;

#[derive(Clone, Copy, PartialEq)]
enum Phase {
    Idle,
    Domain,
    Synced,
    Actor,
    Mmio,
    Done,
}

struct Boot {
    phase: Phase,
    prog: usize,
    expect: u64,
    timebase: u64,
    archive_len: usize,
    domains: [CapSlot; 2],
    actors: [CapSlot; 2],
    entry: u64,
}

static mut B: Boot = Boot {
    phase: Phase::Idle,
    prog: 0,
    expect: 0,
    timebase: 0,
    archive_len: 0,
    domains: [NO_CAP; 2],
    actors: [NO_CAP; 2],
    entry: 0,
};

pub fn active() -> bool {
    unsafe { B.phase != Phase::Idle }
}

fn fail(what: &str) {
    println!("root: boot failed: {}", what);
    let _ = rt::send(REPORT, NO_CAP, &Message::with(tag!("done"), [0, 0]));
    unsafe { B.phase = Phase::Done };
}

fn ask(b: &mut Boot, target: CapSlot, m: &Message, next: Phase) {
    match rt::send(target, REPLY_NEW, m) {
        Ok(badge) => {
            b.expect = badge;
            b.phase = next;
        }
        Err(e) => {
            println!("root: send failed: {:?}", e);
            fail("send");
        }
    }
}

fn archive() -> &'static [u8] {
    unsafe { core::slice::from_raw_parts(ARCHIVE_BASE as *const u8, B.archive_len) }
}

fn find(name: &str) -> Option<&'static [u8]> {
    let a = archive();
    let h = unsafe { (a.as_ptr() as *const ArchiveHeader).read_unaligned() };
    if h.magic != ARCHIVE_MAGIC {
        return None;
    }
    let entries = a.as_ptr().wrapping_add(core::mem::size_of::<ArchiveHeader>()) as *const ArchiveEntry;
    for i in 0..h.count as usize {
        let e = unsafe { entries.add(i).read_unaligned() };
        let n = e.name.iter().position(|&c| c == 0).unwrap_or(16);
        if &e.name[..n] == name.as_bytes() {
            return a.get(e.offset as usize..(e.offset + e.len) as usize);
        }
    }
    None
}

fn u16_at(b: &[u8], o: usize) -> usize {
    u16::from_le_bytes([b[o], b[o + 1]]) as usize
}
fn u32_at(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}
fn u64_at(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

/// Send `#alloc` and `#load` for every PT_LOAD segment of `elf` into the
/// domain in `dom`. Returns the entry point.
fn load(elf: &[u8], dom: CapSlot) -> Result<u64, &'static str> {
    if elf.len() < 64 || &elf[..4] != b"\x7fELF" || elf[4] != 2 || u16_at(elf, 0x12) != 0xf3 {
        return Err("not a 64-bit RISC-V ELF");
    }
    let (phoff, phentsize, phnum) = (u64_at(elf, 0x20) as usize, u16_at(elf, 0x36), u16_at(elf, 0x38));
    for i in 0..phnum {
        let ph = phoff + i * phentsize;
        if ph + 56 > elf.len() {
            return Err("truncated program header");
        }
        if u32_at(elf, ph) != 1 {
            continue;
        }
        let flags = u32_at(elf, ph + 4);
        let (off, vaddr) = (u64_at(elf, ph + 8) as usize, u64_at(elf, ph + 16));
        let (filesz, memsz) = (u64_at(elf, ph + 32) as usize, u64_at(elf, ph + 40));
        let file = elf.get(off..off + filesz).ok_or("segment outside the file")?;
        let start = vaddr & !0xfff;
        let pages = (vaddr + memsz - start).div_ceil(4096);
        let mut p = 0;
        if flags & 4 != 0 {
            p |= prot::R;
        }
        if flags & 2 != 0 {
            p |= prot::W;
        }
        if flags & 1 != 0 {
            p |= prot::X;
        }
        let mut m = Message::with(tag!("alloc"), [start, pages, p]);
        m.caps[0] = dom;
        rt::send(MEMORY, NO_CAP, &m).map_err(|_| "alloc")?;
        for (k, chunk) in file.chunks(PAYLOAD_MAX).enumerate() {
            let mut m = Message::with(tag!("load"), [vaddr + (k * PAYLOAD_MAX) as u64]);
            m.caps[0] = dom;
            rt::send_buf(MEMORY, NO_CAP, &m, chunk).map_err(|_| "load")?;
        }
    }
    Ok(u64_at(elf, 0x18))
}

fn start_program(b: &mut Boot) {
    println!("root: loading {}", PROGRAMS[b.prog]);
    ask(b, SPAWN, &Message::new(tag!("domain")), Phase::Domain);
}

fn grant(to: CapSlot, tag: u64, data: u64, caps: [CapSlot; 2]) {
    let mut m = Message::with(tag, [data]);
    m.caps = caps;
    if rt::send(to, NO_CAP, &m).is_err() {
        fail("grant");
    }
}

pub fn handle(d: &Delivery) {
    let b = unsafe { &mut *core::ptr::addr_of_mut!(B) };
    if d.tag == tag!("boot") && b.phase == Phase::Idle {
        b.archive_len = d.data[0] as usize;
        b.timebase = d.data[1];
        println!("root: booting from a {} byte archive", b.archive_len);
        return start_program(b);
    }
    if d.badge != b.expect {
        return;
    }
    if d.tag == tag!("error") {
        return fail("a service returned #error");
    }
    match (b.phase, d.tag) {
        (Phase::Domain, t) if t == tag!("domain") => {
            let Ok(dom) = rt::keep(d.caps[0]) else { return fail("keep domain") };
            b.domains[b.prog] = dom;
            let Some(elf) = find(PROGRAMS[b.prog]) else { return fail("program not in archive") };
            match load(elf, dom) {
                Ok(entry) => b.entry = entry,
                Err(e) => return fail(e),
            }
            ask(b, MEMORY, &Message::new(tag!("sync")), Phase::Synced);
        }
        (Phase::Synced, t) if t == tag!("ok") => {
            let mut m = Message::with(tag!("actor"), [b.entry, 0]);
            m.caps[0] = b.domains[b.prog];
            ask(b, SPAWN, &m, Phase::Actor);
        }
        (Phase::Actor, t) if t == tag!("actor") => {
            let Ok(a) = rt::keep(d.caps[0]) else { return fail("keep actor") };
            b.actors[b.prog] = a;
            println!("root: {} started at entry {:#x}", PROGRAMS[b.prog], b.entry);
            b.prog += 1;
            if b.prog < PROGRAMS.len() {
                return start_program(b);
            }
            let mut m = Message::with(tag!("map_mmio"), [UART_VA]);
            m.caps = [b.domains[0], UART_MMIO];
            ask(b, MEMORY, &m, Phase::Mmio);
        }
        (Phase::Mmio, t) if t == tag!("ok") => {
            let (console, shell) = (b.actors[0], b.actors[1]);
            grant(console, tag!("start"), UART_VA, [UART_LINE, shell]);
            grant(shell, tag!("start"), b.timebase, [console, REPORT]);
            grant(shell, tag!("grant"), 0, [TIMER, SPAWN]);
            grant(shell, tag!("grant"), 0, [b.domains[1], NO_CAP]);
            grant(shell, tag!("ready"), 0, [NO_CAP, NO_CAP]);
            println!("root: console driver and shell wired up");
            b.phase = Phase::Done;
        }
        _ => {}
    }
}
