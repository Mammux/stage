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
//! read into (see `run.rs`).
//!
//! With a network card it starts the virtio-net driver, the TCP/IP stack
//! and the echo service the same way: map the card's registers into the
//! driver's domain, hand it the memory actor, its domain, the DMA
//! capability, its IRQ line and the stack, wait for `#init` to answer with
//! the MAC address, then start the stack on top and the echo service on
//! the stack. The shell gets the stack for `ping` and `netstat`. Only then
//! does the shell get `#ready`.

use rt::abi::layout::ARCHIVE_BASE;
use rt::abi::{prot, rights, tag, ArchiveEntry, ArchiveHeader, CapSlot, Delivery, Message, ARCHIVE_MAGIC, NO_CAP, PAYLOAD_MAX, REPLY_NEW};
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
// Only with a disk or a network card:
const DMA: CapSlot = CapSlot(9);
// Only with a disk:
const BLK_MMIO: CapSlot = CapSlot(10);
const BLK_LINE: CapSlot = CapSlot(11);
// The network card's registers and line come after the disk's, if any.

const PROGRAMS: [&str; 7] = ["console", "shell", "blk", "fs", "net", "tcpip", "echod"];
const CONSOLE: usize = 0;
const SHELL: usize = 1;
const BLK: usize = 2;
const FS: usize = 3;
const NET: usize = 4;
const TCPIP: usize = 5;
const ECHOD: usize = 6;
/// Where the drivers see their device registers.
const UART_VA: u64 = 0x1000_0000;
const BLK_VA: u64 = 0x1000_0000;
const NET_VA: u64 = 0x1000_0000;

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
    Caretaker,
    NetMmio,
    NetInit,
    StackUp,
    EchoUp,
    Done,
}

struct Boot {
    phase: Phase,
    prog: usize,
    expect: u64,
    timebase: u64,
    archive_len: usize,
    disk: bool,
    net: bool,
    domains: [CapSlot; 7],
    actors: [CapSlot; 7],
    entry: u64,
}

static mut B: Boot = Boot {
    phase: Phase::Idle,
    prog: 0,
    expect: 0,
    timebase: 0,
    archive_len: 0,
    disk: false,
    net: false,
    domains: [NO_CAP; 7],
    actors: [NO_CAP; 7],
    entry: 0,
};

impl Boot {
    fn wanted(&self, prog: usize) -> bool {
        match prog {
            CONSOLE | SHELL => true,
            BLK | FS => self.disk,
            _ => self.net,
        }
    }
    /// The next program to load from `self.prog` on, if any is left.
    fn next_program(&mut self) -> bool {
        while self.prog < PROGRAMS.len() && !self.wanted(self.prog) {
            self.prog += 1;
        }
        self.prog < PROGRAMS.len()
    }
    fn net_slots(&self) -> (CapSlot, CapSlot) {
        let first = if self.disk { 12 } else { 10 };
        (CapSlot(first), CapSlot(first + 1))
    }
}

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

/// The caretaker in front of the shell's file system capability
/// (direction 10), and the capabilities it gave out.
static mut FS_CARE: rt::caretaker::Caretaker = rt::caretaker::Caretaker::new();
rt::caretaker_entry!(fs_caretaker_main);
pub static mut SHELL_FS: Option<rt::caretaker::Revocable> = None;

fn start_program(b: &mut Boot) {
    println!("root: loading {}", PROGRAMS[b.prog]);
    ask(b, SPAWN, &Message::new(tag!("domain")), Phase::Domain);
}

/// Badges of the SEND-only capabilities root hands to clients (design
/// review 2, change I). The top bit is free for a server's own badges
/// (tcpip's connections); these use bit 62 plus a client number.
pub const CLIENT: u64 = 1 << 62;

/// A badged, SEND-only copy of `slot` for a client: it can neither pass
/// the capability on, re-badge it, nor kill the actor behind it.
pub fn client(slot: CapSlot, n: u64) -> CapSlot {
    rt::mint(slot, CLIENT | n, rights::SEND).unwrap_or_else(|_| {
        fail("mint client cap");
        NO_CAP
    })
}

/// A copy of `slot` with only `r` (for kernel services, which ignore
/// badges, and for domain and DMA capabilities, which have none).
fn only(slot: CapSlot, r: u8) -> CapSlot {
    rt::mint(slot, 0, r).unwrap_or_else(|_| {
        fail("mint attenuated cap");
        NO_CAP
    })
}

/// `#grant` with named capabilities (`rt::names`).
fn named(to: CapSlot, caps: [(u64, CapSlot); 2]) {
    if rt::names::grant(to, caps).is_err() {
        fail("grant");
    }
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
    // Every client gets a badged SEND-only capability: it can neither copy
    // it, re-badge it, nor kill the actor behind it. Capabilities a
    // program passes along as arguments (domains, its own) keep GRANT.
    // The shell holds its own domain for spawning only, so it can neither
    // map memory nor raise its own budget.
    grant(console, tag!("start"), UART_VA, [only(UART_LINE, rights::SEND), client(shell, 1)]);
    // The shell finds its capabilities by name (rt::names), so the order
    // of these grants does not matter.
    grant(shell, tag!("start"), b.timebase, [NO_CAP, NO_CAP]);
    named(shell, [(tag!("console"), client(console, 3)), (tag!("report"), only(REPORT, rights::SEND))]);
    named(shell, [(tag!("timer"), only(TIMER, rights::SEND)), (tag!("spawn"), only(SPAWN, rights::SEND))]);
    named(shell, [(tag!("domain"), only(b.domains[SHELL], rights::SPAWN | rights::GRANT)), (0, NO_CAP)]);
    // `ls` and `run` go to the root actor, `trace` to the trace service.
    named(shell, [(tag!("root"), client(SELF, 4)), (tag!("tracer"), only(TRACER, rights::SEND))]);
    if let Some(r) = unsafe { SHELL_FS } {
        // `ls` goes to the file system through the caretaker; root keeps
        // the revoke capability.
        named(shell, [(tag!("fs"), r.forward), (0, NO_CAP)]);
    }
    if b.net {
        // `ping`, `netstat` and `netloss` go to the stack.
        named(shell, [(tag!("net"), client(b.actors[TCPIP], 5)), (0, NO_CAP)]);
    }
    grant(shell, tag!("ready"), b.disk as u64, [NO_CAP, NO_CAP]);
    println!("root: console driver and shell wired up");
    b.phase = Phase::Done;
}

/// With a network card, start its driver; otherwise wire up the shell.
fn start_net(b: &mut Boot) {
    if !b.net {
        return wire(b);
    }
    let mut m = Message::with(tag!("map_mmio"), [NET_VA]);
    m.caps = [b.domains[NET], b.net_slots().0];
    ask(b, MEMORY, &m, Phase::NetMmio);
}

pub fn handle(d: &Delivery) {
    let b = unsafe { &mut *core::ptr::addr_of_mut!(B) };
    if b.phase == Phase::Done {
        return crate::run::handle(d, MEMORY, SPAWN, b.actors[CONSOLE], b.actors[FS]);
    }
    if d.tag == tag!("boot") && b.phase == Phase::Idle {
        b.archive_len = d.data[0] as usize;
        b.timebase = d.data[1];
        b.disk = d.data[2] & 1 != 0;
        b.net = d.data[2] & 2 != 0;
        println!(
            "root: booting from a {} byte archive{}{}",
            b.archive_len,
            if b.disk { ", with a disk" } else { "" },
            if b.net { ", with a network card" } else { "" }
        );
        return start_program(b);
    }
    if !d.is_reply(b.expect) {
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
            if b.next_program() {
                return start_program(b);
            }
            let mut m = Message::with(tag!("map_mmio"), [UART_VA]);
            m.caps = [b.domains[CONSOLE], UART_MMIO];
            ask(b, MEMORY, &m, Phase::Mmio);
        }
        (Phase::Mmio, t) if t == tag!("ok") => {
            if !b.disk {
                return start_net(b);
            }
            let mut m = Message::with(tag!("map_mmio"), [BLK_VA]);
            m.caps = [b.domains[BLK], BLK_MMIO];
            ask(b, MEMORY, &m, Phase::BlkMmio);
        }
        (Phase::BlkMmio, t) if t == tag!("ok") => {
            let blk = b.actors[BLK];
            grant(blk, tag!("start"), BLK_VA, [only(MEMORY, rights::SEND), only(b.domains[BLK], rights::MAP | rights::GRANT)]);
            grant(blk, tag!("grant"), 0, [only(DMA, rights::GRANT), only(BLK_LINE, rights::SEND)]);
            ask(b, blk, &Message::new(tag!("init")), Phase::BlkInit);
        }
        (Phase::BlkInit, t) if t == tag!("ok") => {
            let mut m = Message::new(tag!("start"));
            m.caps[0] = client(b.actors[BLK], 6);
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
        (Phase::Buffer, t) if t == tag!("ok") => {
            // Direction 10: the shell gets the file system through a
            // caretaker in this domain, so that it can be revoked.
            let mut m = Message::with(tag!("actor"), [fs_caretaker_main as *const () as u64, core::ptr::addr_of!(FS_CARE) as u64]);
            m.caps[0] = ROOT_DOMAIN;
            ask(b, SPAWN, &m, Phase::Caretaker);
        }
        (Phase::Caretaker, t) if t == tag!("actor") => {
            let Ok(actor) = rt::keep(d.caps[0]) else {
                return fail("keep caretaker");
            };
            // The caretaker owns a badged SEND-only capability to the file
            // system of its own; root keeps the real one for `run`.
            match rt::caretaker::take(actor, client(b.actors[FS], 10), SPAWN) {
                Ok(r) => unsafe { SHELL_FS = Some(r) },
                Err(_) => return fail("caretaker"),
            }
            start_net(b)
        }
        (Phase::NetMmio, t) if t == tag!("ok") => {
            let (net, stack) = (b.actors[NET], b.actors[TCPIP]);
            grant(net, tag!("start"), NET_VA, [only(MEMORY, rights::SEND), only(b.domains[NET], rights::MAP | rights::GRANT)]);
            grant(net, tag!("grant"), 0, [only(DMA, rights::GRANT), only(b.net_slots().1, rights::SEND)]);
            grant(net, tag!("attach"), 0, [client(stack, 7), NO_CAP]);
            ask(b, net, &Message::new(tag!("init")), Phase::NetInit);
        }
        (Phase::NetInit, t) if t == tag!("ok") => {
            let (net, stack) = (b.actors[NET], b.actors[TCPIP]);
            // Frames that arrived before the driver's interrupt was
            // subscribed raised no interrupt: let it look once.
            grant(net, tag!("poll"), 0, [NO_CAP, NO_CAP]);
            let mut m = Message::with(tag!("start"), [b.timebase, d.data[0]]);
            m.caps = [client(net, 8), only(TIMER, rights::SEND)];
            if rt::send(stack, NO_CAP, &m).is_err() {
                return fail("start stack");
            }
            // The stack's own capability, unbadged, to mint connection
            // capabilities from; without KILL.
            let mut m = Message::new(tag!("grant"));
            m.caps[0] = only(stack, rights::SEND | rights::GRANT);
            ask(b, stack, &m, Phase::StackUp);
        }
        (Phase::StackUp, t) if t == tag!("ok") => {
            let mut m = Message::new(tag!("start"));
            // The echo service passes its own capability to the stack as
            // the listener, so that one keeps GRANT.
            m.caps = [client(b.actors[TCPIP], 9), only(b.actors[ECHOD], rights::SEND | rights::GRANT)];
            ask(b, b.actors[ECHOD], &m, Phase::EchoUp);
        }
        // Wait until the echo service listens, so nothing it prints mixes
        // with the shell's first prompt.
        (Phase::EchoUp, t) if t == tag!("ok") => wire(b),
        _ => {}
    }
}
