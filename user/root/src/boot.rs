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
//!
//! With a disk (milestone 7) it also starts the virtio-blk driver and the
//! file system actor: it maps the device registers into the driver's
//! domain, hands the driver the memory actor, its own domain, the DMA
//! capability and the IRQ line, waits for `#init` to answer, starts the
//! file system on top and `#alloc`s the buffer that programs from disk are
//! read into (see `run.rs`). Only then does the shell get `#ready`.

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
pub const SELF: CapSlot = CapSlot(6);
pub const ROOT_DOMAIN: CapSlot = CapSlot(7);
/// The kernel's trace service (milestone 8).
const TRACER: CapSlot = CapSlot(8);
// Only with a disk:
const DMA: CapSlot = CapSlot(9);
const BLK_MMIO: CapSlot = CapSlot(10);
const BLK_LINE: CapSlot = CapSlot(11);

const PROGRAMS: [&str; 4] = ["console", "shell", "blk", "fs"];
const CONSOLE: usize = 0;
const SHELL: usize = 1;
const BLK: usize = 2;
const FS: usize = 3;
/// Where the console and block drivers see their device registers.
const UART_VA: u64 = 0x1000_0000;
const BLK_VA: u64 = 0x1000_0000;

#[derive(Clone, Copy, PartialEq)]
enum Phase {
    Idle,
    Domain,
    Synced,
    Actor,
    Mmio,
    BlkMmio,
    BlkInit,
    FsStart,
    Buffer,
    Done,
}

struct Boot {
    phase: Phase,
    prog: usize,
    expect: u64,
    timebase: u64,
    archive_len: usize,
    programs: usize,
    domains: [CapSlot; 4],
    actors: [CapSlot; 4],
    entry: u64,
}

static mut B: Boot =
    Boot { phase: Phase::Idle, prog: 0, expect: 0, timebase: 0, archive_len: 0, programs: 2, domains: [NO_CAP; 4], actors: [NO_CAP; 4], entry: 0 };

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
pub fn load(elf: &[u8], dom: CapSlot) -> Result<u64, &'static str> {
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

/// Start the console driver and the shell and connect them.
fn wire(b: &mut Boot) {
    let (console, shell) = (b.actors[CONSOLE], b.actors[SHELL]);
    grant(console, tag!("start"), UART_VA, [UART_LINE, shell]);
    grant(shell, tag!("start"), b.timebase, [console, REPORT]);
    grant(shell, tag!("grant"), 0, [TIMER, SPAWN]);
    grant(shell, tag!("grant"), 0, [b.domains[SHELL], NO_CAP]);
    // `ls` and `run` go to the root actor, `trace` to the trace service.
    grant(shell, tag!("grant"), 0, [SELF, TRACER]);
    grant(shell, tag!("ready"), (b.programs > FS) as u64, [NO_CAP, NO_CAP]);
    println!("root: console driver and shell wired up");
    b.phase = Phase::Done;
}

pub fn handle(d: &Delivery) {
    let b = unsafe { &mut *core::ptr::addr_of_mut!(B) };
    if b.phase == Phase::Done {
        return crate::run::handle(d, MEMORY, SPAWN, b.actors[CONSOLE], b.actors[FS]);
    }
    if d.tag == tag!("boot") && b.phase == Phase::Idle {
        b.archive_len = d.data[0] as usize;
        b.timebase = d.data[1];
        b.programs = if d.data[2] != 0 { 4 } else { 2 };
        println!("root: booting from a {} byte archive{}", b.archive_len, if d.data[2] != 0 { ", with a disk" } else { "" });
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
            let Ok(dom) = rt::keep(d.caps[0]) else {
                return fail("keep domain");
            };
            b.domains[b.prog] = dom;
            let Some(elf) = find(PROGRAMS[b.prog]) else {
                return fail("program not in archive");
            };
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
            let Ok(a) = rt::keep(d.caps[0]) else {
                return fail("keep actor");
            };
            b.actors[b.prog] = a;
            println!("root: {} started at entry {:#x}", PROGRAMS[b.prog], b.entry);
            b.prog += 1;
            if b.prog < b.programs {
                return start_program(b);
            }
            let mut m = Message::with(tag!("map_mmio"), [UART_VA]);
            m.caps = [b.domains[CONSOLE], UART_MMIO];
            ask(b, MEMORY, &m, Phase::Mmio);
        }
        (Phase::Mmio, t) if t == tag!("ok") => {
            if b.programs <= FS {
                return wire(b);
            }
            let mut m = Message::with(tag!("map_mmio"), [BLK_VA]);
            m.caps = [b.domains[BLK], BLK_MMIO];
            ask(b, MEMORY, &m, Phase::BlkMmio);
        }
        (Phase::BlkMmio, t) if t == tag!("ok") => {
            let blk = b.actors[BLK];
            grant(blk, tag!("start"), BLK_VA, [MEMORY, b.domains[BLK]]);
            grant(blk, tag!("grant"), 0, [DMA, BLK_LINE]);
            ask(b, blk, &Message::new(tag!("init")), Phase::BlkInit);
        }
        (Phase::BlkInit, t) if t == tag!("ok") => {
            let mut m = Message::new(tag!("start"));
            m.caps[0] = b.actors[BLK];
            ask(b, b.actors[FS], &m, Phase::FsStart);
        }
        (Phase::FsStart, t) if t == tag!("ok") => {
            let mut m = Message::with(tag!("alloc"), [crate::run::BUF_VA, crate::run::BUF_PAGES, prot::R | prot::W]);
            m.caps[0] = ROOT_DOMAIN;
            if rt::send(MEMORY, NO_CAP, &m).is_err() {
                return fail("alloc load buffer");
            }
            ask(b, MEMORY, &Message::new(tag!("sync")), Phase::Buffer);
        }
        (Phase::Buffer, t) if t == tag!("ok") => wire(b),
        _ => {}
    }
}
