//! Booting the system (milestone 5c), and supervising its services
//! (direction 11).
//!
//! On `#boot(archive_len, timebase_hz, devices)` the root actor starts one
//! `rt::exec` task that does the whole boot, one `ask` after another. For
//! each program it finds the ELF in the initial archive (mapped read-only
//! at `ARCHIVE_BASE`), asks the spawn actor for a domain, asks the memory
//! actor to `#alloc` the pages of every loadable segment and `#load` the
//! file bytes into them, waits for `#sync`, and asks the spawn actor for an
//! actor at the ELF entry (`load_program`, the user-space ELF loader).
//! Then it maps the UART into the console driver's domain and starts a
//! name server (`rt::nameserver`) in its own domain.
//!
//! With a disk (milestone 7), the virtio-blk driver and the file system
//! are children of a one-for-one supervisor (`rt::supervisor`, direction
//! 11): at most three restarts in ten seconds. `start_blk` maps the device
//! registers into a fresh driver domain (the memory actor hands the
//! register capability back, so this works again on a restart), hands the
//! driver the memory actor, its own domain, the DMA capability and the IRQ
//! line, and waits for `#init` to answer. `start_fs` hands the file system
//! a lookup capability to the name server: it finds the driver by name. The
//! supervisor publishes both under their names. The shell reaches the file
//! system through a caretaker (direction 10), which `start_fs` points at
//! every new file system actor, so the shell's capability survives
//! restarts. The root actor also allocates the buffer that programs from
//! disk are read into (see `run.rs`).
//!
//! With a network card it starts the virtio-net driver, the TCP/IP stack
//! and the echo service: map the card's registers into the driver's
//! domain, hand it the memory actor, its domain, the DMA capability, its
//! IRQ line and the stack, wait for `#init` to answer with the MAC address,
//! then start the stack on top and the echo service on the stack. The
//! shell gets the stack for `ping` and `netstat`. Only then does the shell
//! get `#ready`.
//!
//! After boot the root actor serves the shell: `#ls`, `#run` and `#revoke`
//! (see `run.rs`), and `#crash` with a service's name as payload, which
//! makes that child fault on purpose and answers `#restarted(restarts)`
//! once the supervisor has it back, or `#failed`.

use rt::abi::layout::ARCHIVE_BASE;
use rt::abi::{down, kind, prot, rights, tag, ArchiveEntry, ArchiveHeader, CapSlot, Delivery, Error, Message, ARCHIVE_MAGIC, NO_CAP, PAYLOAD_MAX};
use rt::exec::{ask, Executor, Reply};
use rt::nameserver::{NameServer, Names};
use rt::println;
use rt::supervisor::{Child, Event, Supervisor};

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
// Only with a disk (the register capability moves to a new slot each time
// the memory actor hands it back):
const BLK_LINE: CapSlot = CapSlot(11);
// The network card's registers and line come after the disk's, if any.

/// Where the drivers see their device registers.
const UART_VA: u64 = 0x1000_0000;
const BLK_VA: u64 = 0x1000_0000;
const NET_VA: u64 = 0x1000_0000;
const RNG_VA: u64 = 0x1000_0000;

/// The supervised children.
const BLK: usize = 0;
const FS: usize = 1;
pub const FS_CHILD: usize = FS;
/// At most this many restarts in `PERIOD_S` seconds.
const INTENSITY: usize = 3;
const PERIOD_S: u64 = 10;

pub struct Boot {
    started: bool,
    booted: bool,
    pub timebase: u64,
    archive_len: usize,
    pub disk: bool,
    net: bool,
    console: CapSlot,
    blk_mmio: CapSlot,
    names: Option<Names>,
    net_stack: CapSlot,
    /// A shell's `#crash`: the child and the shell's continuation.
    crash: Option<(usize, CapSlot)>,
    /// The console shell, and whether to run the session test after boot
    /// (`demo=sessions`).
    pub shell: CapSlot,
    sessions: bool,
    /// An entropy device (SSH design, step 4), the entropy actor on top of
    /// it, and whether to test it after boot (`demo=entropy`).
    rng: bool,
    pub entropy: CapSlot,
    entropy_test: bool,
    /// The host key's keeper (SSH design, step 5), and whether to test it
    /// and time the cryptography after boot (`demo=keys`).
    pub sshkeys: CapSlot,
    keys_test: bool,
}

static mut B: Boot = Boot {
    started: false,
    booted: false,
    timebase: 0,
    archive_len: 0,
    disk: false,
    net: false,
    console: NO_CAP,
    blk_mmio: CapSlot(10),
    names: None,
    net_stack: NO_CAP,
    crash: None,
    shell: NO_CAP,
    sessions: false,
    rng: false,
    entropy: NO_CAP,
    entropy_test: false,
    sshkeys: NO_CAP,
    keys_test: false,
};

static mut EXEC: Executor<4, 192> = Executor::new();
static mut SUP: Supervisor<2> = Supervisor::new(["blk", "fs"]);
static mut NS: NameServer = NameServer::new();
rt::nameserver_entry!(nameserver_main);

/// The root actor's state. Tasks call these afresh after every `.await`.
pub fn b() -> &'static mut Boot {
    unsafe { &mut *core::ptr::addr_of_mut!(B) }
}
pub fn sup() -> &'static mut Supervisor<2> {
    unsafe { &mut *core::ptr::addr_of_mut!(SUP) }
}
pub fn exec() -> &'static mut Executor<4, 192> {
    unsafe { &mut *core::ptr::addr_of_mut!(EXEC) }
}

pub fn active() -> bool {
    b().started
}

pub fn fail(what: &str) {
    println!("root: boot failed: {}", what);
    let _ = rt::send(REPORT, NO_CAP, &Message::with(tag!("done"), [0, 0]));
}

/// Ask and wait: the answer, or the error it carries (`Dead` if the
/// request broke).
pub async fn call(target: CapSlot, m: &Message) -> Result<Reply, Error> {
    let d = ask(target, m)?.await;
    if d.kind == kind::BROKEN {
        return Err(Error::Dead);
    }
    if d.tag == tag!("error") {
        return Err(Error::from_code(d.data[0] as i64).unwrap_or(Error::BadCap));
    }
    Ok(d)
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

/// Badges of the SEND-only capabilities root hands to clients (design
/// review 2, change I). The top bit is free for a server's own badges
/// (tcpip's connections); these use bit 62 plus a client number.
pub const CLIENT: u64 = 1 << 62;

/// Client badges of the root actor (SSH design, step 1): the console
/// shell's (all operations), an admin session's and a user session's
/// (`#ls` and `#run` only).
pub const ROOT_CONSOLE: u64 = CLIENT | 4;
pub const ROOT_ADMIN: u64 = CLIENT | 6;
pub const ROOT_USER: u64 = CLIENT | 7;

/// May a request with this badge `#revoke` and `#crash`?
pub fn admin(badge: u64) -> bool {
    badge == ROOT_CONSOLE || badge == ROOT_ADMIN
}

/// A badged, SEND-only copy of `slot` for a client: it can neither pass
/// the capability on, re-badge it, nor kill the actor behind it.
pub fn client(slot: CapSlot, n: u64) -> CapSlot {
    rt::mint(slot, CLIENT | n, rights::SEND).unwrap_or_else(|_| {
        println!("root: cannot mint a client capability");
        NO_CAP
    })
}

/// A copy of `slot` with only `r` (for kernel services, which ignore
/// badges, and for domain and DMA capabilities, which have none).
pub fn only(slot: CapSlot, r: u8) -> CapSlot {
    rt::mint(slot, 0, r).unwrap_or_else(|_| {
        println!("root: cannot mint an attenuated capability");
        NO_CAP
    })
}

/// `#grant` with named capabilities (`rt::names`).
pub fn named(to: CapSlot, caps: [(u64, CapSlot); 2]) -> Result<(), &'static str> {
    rt::names::grant(to, caps).map(|_| ()).map_err(|_| "grant")
}

pub fn grant(to: CapSlot, tag: u64, data: u64, caps: [CapSlot; 2]) -> Result<(), Error> {
    let mut m = Message::with(tag, [data]);
    m.caps = caps;
    rt::send(to, NO_CAP, &m).map(|_| ())
}

/// The user-space ELF loader: a fresh domain with `name` from the initial
/// archive loaded into it, and an actor at its entry. Returns the domain
/// (all rights) and the actor (unbadged, all rights).
async fn load_program(name: &str) -> Result<(CapSlot, CapSlot), Error> {
    load_under(name, NO_CAP).await
}

/// `load_program` with the new domain created under `parent` (a domain
/// capability with SPAWN, or `NO_CAP`): destroying the parent destroys it.
pub async fn load_under(name: &str, parent: CapSlot) -> Result<(CapSlot, CapSlot), Error> {
    load_with(name, parent, 0).await
}

/// `load_under` with a handler time slice of `slice_ms` (0: the default),
/// for programs whose handlers run long, such as a key exchange.
pub async fn load_with(name: &str, parent: CapSlot, slice_ms: u64) -> Result<(CapSlot, CapSlot), Error> {
    println!("root: loading {}", name);
    let mut m = Message::with(tag!("domain"), [0, 0, 0, slice_ms]);
    m.caps[1] = parent;
    let d = call(SPAWN, &m).await?;
    let dom = rt::keep(d.caps[0])?;
    let started = async {
        let elf = find(name).ok_or(Error::BadCap)?;
        let entry = load(elf, dom).map_err(|e| {
            println!("root: {}: {}", name, e);
            Error::BadAddr
        })?;
        call(MEMORY, &Message::new(tag!("sync"))).await?;
        let mut m = Message::with(tag!("actor"), [entry, 0]);
        m.caps[0] = dom;
        let d = call(SPAWN, &m).await?;
        let actor = rt::keep(d.caps[0])?;
        println!("root: {} started at entry {:#x}", name, entry);
        Ok(actor)
    };
    match started.await {
        Ok(actor) => Ok((dom, actor)),
        Err(e) => {
            let _ = rt::drop_cap(dom);
            Err(e)
        }
    }
}

/// The caretaker in front of the shell's file system capability
/// (direction 10), and the capabilities it gave out.
static mut FS_CARE: rt::caretaker::Caretaker = rt::caretaker::Caretaker::new();
rt::caretaker_entry!(fs_caretaker_main);
pub static mut SHELL_FS: Option<rt::caretaker::Revocable> = None;

/// Start the virtio-blk driver in a domain of its own.
async fn start_blk() -> Result<Child, Error> {
    let (dom, blk) = load_program("blk").await?;
    let up = async {
        let mut m = Message::with(tag!("map_mmio"), [BLK_VA]);
        m.caps = [dom, b().blk_mmio];
        b().blk_mmio = NO_CAP;
        let d = call(MEMORY, &m).await?;
        // The register capability comes back, for the next restart.
        b().blk_mmio = rt::keep(d.caps[0])?;
        grant(blk, tag!("start"), BLK_VA, [only(MEMORY, rights::SEND), only(dom, rights::MAP | rights::GRANT)])?;
        grant(blk, tag!("grant"), 0, [only(DMA, rights::GRANT), only(BLK_LINE, rights::SEND)])?;
        call(blk, &Message::new(tag!("init"))).await?;
        // Clients get a badged capability without KILL; with GRANT, so
        // the name server can hand out SEND-only copies.
        rt::mint(blk, CLIENT | 6, rights::SEND | rights::GRANT)
    };
    match up.await {
        Ok(publish) => Ok(Child { actor: blk, domain: dom, publish }),
        Err(e) => Err(abandon(dom, blk, e)),
    }
}

/// Start the file system in a domain of its own; it finds the driver by
/// name.
async fn start_fs() -> Result<Child, Error> {
    let (dom, fs) = load_program("fs").await?;
    let up = async {
        let mut m = Message::new(tag!("start"));
        m.caps[0] = b().names.ok_or(Error::BadCap)?.client()?;
        call(fs, &m).await?;
        // The shell's caretaker now forwards to this file system.
        if let Some(r) = unsafe { SHELL_FS } {
            let _ = rt::caretaker::retarget(r.revoke, client(fs, 10), NO_CAP);
        }
        rt::mint(fs, CLIENT | 11, rights::SEND | rights::GRANT)
    };
    match up.await {
        Ok(publish) => Ok(Child { actor: fs, domain: dom, publish }),
        Err(e) => Err(abandon(dom, fs, e)),
    }
}

/// A start that failed half way: end the new domain.
fn abandon(dom: CapSlot, actor: CapSlot, e: Error) -> Error {
    let mut m = Message::new(tag!("kill"));
    m.caps[0] = dom;
    let _ = rt::send(SPAWN, NO_CAP, &m);
    let _ = rt::drop_cap(dom);
    let _ = rt::drop_cap(actor);
    e
}

async fn start_child(i: usize) -> Result<Child, Error> {
    match i {
        BLK => start_blk().await,
        _ => start_fs().await,
    }
}

/// Restart child `i` after it went down, and answer a `#crash` that
/// waited for it.
async fn restart(i: usize) {
    let r = rt::supervisor::start(sup, i, start_child).await;
    let label = sup().label(i);
    let n = sup().restarts(i);
    match r {
        Ok(()) => println!("root: {} is back (restart {})", label, n),
        Err(e) => println!("root: {} could not be restarted: {:?}", label, e),
    }
    if let Some((c, k)) = b().crash {
        if c == i {
            b().crash = None;
            let m = if r.is_ok() { Message::with(tag!("restarted"), [n]) } else { Message::new(tag!("failed")) };
            let _ = rt::send_buf(k, NO_CAP, &m, if r.is_ok() { b"" } else { b"could not restart it" });
        }
    }
}

/// Start the console driver and the shell, then the services, and connect
/// the shell to them.
async fn boot() -> Result<(), &'static str> {
    let (console_dom, console) = load_program("console").await.map_err(|_| "load console")?;
    let (shell_dom, shell) = load_program("shell").await.map_err(|_| "load shell")?;
    b().console = console;
    let mut m = Message::with(tag!("map_mmio"), [UART_VA]);
    m.caps = [console_dom, UART_MMIO];
    call(MEMORY, &m).await.map_err(|_| "map the UART")?;

    // The name server lives in the root domain.
    let names = rt::nameserver::start(SPAWN, ROOT_DOMAIN, nameserver_main as *const () as u64, core::ptr::addr_of_mut!(NS))
        .await
        .map_err(|_| "name server")?;
    b().names = Some(names);

    if b().disk {
        sup().configure(SPAWN, names.register, INTENSITY, PERIOD_S * b().timebase);
        rt::supervisor::start(sup, BLK, start_child).await.map_err(|_| "start blk")?;
        rt::supervisor::start(sup, FS, start_child).await.map_err(|_| "start fs")?;
        let mut m = Message::with(tag!("alloc"), [crate::run::BUF_VA, crate::run::BUF_PAGES, prot::R | prot::W]);
        m.caps[0] = ROOT_DOMAIN;
        rt::send(MEMORY, NO_CAP, &m).map_err(|_| "alloc load buffer")?;
        call(MEMORY, &Message::new(tag!("sync"))).await.map_err(|_| "alloc load buffer")?;
        // Direction 10: the shell gets the file system through a caretaker
        // in this domain, so that it can be revoked. The caretaker owns a
        // badged SEND-only capability to the file system of its own; root
        // keeps the real one for `run`.
        let state = core::ptr::addr_of_mut!(FS_CARE);
        let fs = client(sup().actor(FS), 10);
        let r = rt::caretaker::caretaker(SPAWN, ROOT_DOMAIN, fs_caretaker_main as *const () as u64, state, fs).await.map_err(|_| "caretaker")?;
        unsafe { SHELL_FS = Some(r) };
    }
    if b().net {
        start_net().await.map_err(|_| "start the network")?;
    }
    if b().rng {
        start_entropy().await.map_err(|_| "start the entropy source")?;
    }
    start_sshkeys().await.map_err(|_| "start the host key keeper")?;
    wire(console, shell, shell_dom)
}

fn net_slots() -> (CapSlot, CapSlot) {
    let first = if b().disk { 12 } else { 10 };
    (CapSlot(first), CapSlot(first + 1))
}

/// The entropy device's registers and line come after the disk's and the
/// network card's.
fn rng_slots() -> (CapSlot, CapSlot) {
    let first = 10 + 2 * b().disk as u32 + 2 * b().net as u32;
    (CapSlot(first), CapSlot(first + 1))
}

/// The host key's keeper (SSH design, step 5), in a domain of its own.
/// The kernel put the key's seed in the secrets page; it goes to `sshkeys`
/// and the page is wiped, so after boot only `sshkeys` holds the key.
async fn start_sshkeys() -> Result<(), Error> {
    let page = unsafe { core::slice::from_raw_parts_mut(rt::abi::layout::SECRETS_BASE as *mut u8, 32) };
    let (_, keys) = load_program("sshkeys").await?;
    let sent = rt::send_buf(keys, NO_CAP, &Message::new(tag!("start")), page);
    for b in page.iter_mut() {
        unsafe { core::ptr::write_volatile(b, 0) };
    }
    sent?;
    b().sshkeys = keys;
    Ok(())
}

/// The virtio-rng driver and the entropy actor on top of it (SSH design,
/// step 4), each in a domain of its own. Nobody but the root actor holds
/// the entropy actor yet; the SSH server will.
async fn start_entropy() -> Result<(), Error> {
    let (rng_dom, rng) = load_program("rng").await?;
    let (_, entropy) = load_program("entropy").await?;
    let mut m = Message::with(tag!("map_mmio"), [RNG_VA]);
    m.caps = [rng_dom, rng_slots().0];
    call(MEMORY, &m).await?;
    grant(rng, tag!("start"), RNG_VA, [only(MEMORY, rights::SEND), only(rng_dom, rights::MAP | rights::GRANT)])?;
    grant(rng, tag!("grant"), 0, [only(DMA, rights::GRANT), only(rng_slots().1, rights::SEND)])?;
    call(rng, &Message::new(tag!("init"))).await?;
    grant(entropy, tag!("start"), b().timebase, [client(rng, 13), only(TIMER, rights::SEND)])?;
    call(entropy, &Message::new(tag!("init"))).await?;
    b().entropy = entropy;
    Ok(())
}

/// The network card's driver, the stack on top and the echo service on
/// the stack.
async fn start_net() -> Result<(), Error> {
    let (net_dom, net) = load_program("net").await?;
    let (_, stack) = load_program("tcpip").await?;
    let (_, echod) = load_program("echod").await?;
    let mut m = Message::with(tag!("map_mmio"), [NET_VA]);
    m.caps = [net_dom, net_slots().0];
    call(MEMORY, &m).await?;
    grant(net, tag!("start"), NET_VA, [only(MEMORY, rights::SEND), only(net_dom, rights::MAP | rights::GRANT)])?;
    grant(net, tag!("grant"), 0, [only(DMA, rights::GRANT), only(net_slots().1, rights::SEND)])?;
    grant(net, tag!("attach"), 0, [client(stack, 7), NO_CAP])?;
    let d = call(net, &Message::new(tag!("init"))).await?;
    let mac = d.data[0];
    // Frames that arrived before the driver's interrupt was subscribed
    // raised no interrupt: let it look once.
    grant(net, tag!("poll"), 0, [NO_CAP, NO_CAP])?;
    let mut m = Message::with(tag!("start"), [b().timebase, mac]);
    m.caps = [client(net, 8), only(TIMER, rights::SEND)];
    rt::send(stack, NO_CAP, &m)?;
    // The stack's own capability, unbadged, to mint connection
    // capabilities from; without KILL.
    let mut m = Message::new(tag!("grant"));
    m.caps[0] = only(stack, rights::SEND | rights::GRANT);
    call(stack, &m).await?;
    let mut m = Message::new(tag!("start"));
    // The echo service passes its own capability to the stack as the
    // listener, so that one keeps GRANT. Wait until it listens, so nothing
    // it prints mixes with the shell's first prompt.
    m.caps = [client(stack, 9), only(echod, rights::SEND | rights::GRANT)];
    call(echod, &m).await?;
    b().net_stack = stack;
    Ok(())
}

/// Connect the console driver and the shell, and give the shell its
/// capabilities.
fn wire(console: CapSlot, shell: CapSlot, shell_dom: CapSlot) -> Result<(), &'static str> {
    // Every client gets a badged SEND-only capability: it can neither copy
    // it, re-badge it, nor kill the actor behind it. Capabilities a
    // program passes along as arguments (domains, its own) keep GRANT.
    // The shell holds its own domain for spawning only, so it can neither
    // map memory nor raise its own budget.
    grant(console, tag!("start"), UART_VA, [only(UART_LINE, rights::SEND), client(shell, 1)]).map_err(|_| "start console")?;
    // The shell finds its capabilities by name (rt::names), so the order
    // of these grants does not matter.
    grant(shell, tag!("start"), b().timebase, [NO_CAP, NO_CAP]).map_err(|_| "start shell")?;
    named(shell, [(tag!("console"), client(console, 3)), (tag!("report"), only(REPORT, rights::SEND))])?;
    named(shell, [(tag!("timer"), only(TIMER, rights::SEND)), (tag!("spawn"), only(SPAWN, rights::SEND))])?;
    named(shell, [(tag!("domain"), only(shell_dom, rights::SPAWN | rights::GRANT)), (tag!("memory"), only(MEMORY, rights::SEND))])?;
    // `ls`, `run` and `crash <service>` go to the root actor, `trace` to
    // the trace service, `names` to the name server.
    named(shell, [(tag!("root"), client(SELF, ROOT_CONSOLE & !CLIENT)), (tag!("tracer"), only(TRACER, rights::SEND))])?;
    if let Some(n) = b().names {
        named(shell, [(tag!("names"), n.client().unwrap_or(NO_CAP)), (0, NO_CAP)])?;
    }
    if let Some(r) = unsafe { SHELL_FS } {
        // `ls` goes to the file system through the caretaker; root keeps
        // the revoke capability.
        named(shell, [(tag!("fs"), r.forward), (0, NO_CAP)])?;
    }
    if b().net {
        // `ping`, `netstat` and `netloss` go to the stack.
        named(shell, [(tag!("net"), client(b().net_stack, 5)), (0, NO_CAP)])?;
    }
    ready(shell).map_err(|_| "ready")?;
    println!("root: console driver and shell wired up");
    b().shell = shell;
    b().booted = true;
    Ok(())
}

/// `#ready(disk, network)`: the shell may show its prompt.
pub fn ready(shell: CapSlot) -> Result<u64, Error> {
    rt::send(shell, NO_CAP, &Message::with(tag!("ready"), [b().disk as u64, b().net as u64]))
}

async fn boot_task() {
    if let Err(what) = boot().await {
        return fail(what);
    }
    if b().sessions {
        crate::sessions::test().await;
    }
    if b().entropy_test {
        crate::entropy::test().await;
    }
    if b().keys_test {
        crate::keys::test().await;
    }
}

/// `#crash` from the shell: make the named child fault, and answer once
/// the supervisor has restarted it.
fn crash(d: &Delivery) {
    let refuse = |why: &[u8]| {
        let _ = rt::send_buf(d.reply, NO_CAP, &Message::new(tag!("failed")), why);
    };
    if !admin(d.badge) {
        return refuse(b"not permitted");
    }
    // SAFETY: the payload belongs to this delivery.
    let label = core::str::from_utf8(unsafe { d.payload() }).unwrap_or("");
    let Some(i) = sup().index(label).filter(|_| b().disk) else {
        return refuse(b"no such service (try blk or fs)");
    };
    if b().crash.is_some() {
        return refuse(b"busy");
    }
    let actor = sup().actor(i);
    if actor == NO_CAP || sup().gave_up() {
        return refuse(b"it is not running");
    }
    let Ok(k) = rt::keep(d.reply) else { return };
    // Through our unbadged capability: only the supervisor can do this.
    if rt::send(actor, NO_CAP, &Message::new(tag!("crash"))).is_err() {
        let _ = rt::send_buf(k, NO_CAP, &Message::new(tag!("failed")), b"it is not running");
        return;
    }
    b().crash = Some((i, k));
}

pub fn handle(d: &'static Delivery) {
    if exec().deliver(d) {
        return;
    }
    if crate::sessions::handle(d) {
        return;
    }
    let b = b();
    if d.tag == tag!("boot") && !b.started && d.is_request() {
        b.started = true;
        b.archive_len = d.data[0] as usize;
        b.timebase = d.data[1];
        b.disk = d.data[2] & 1 != 0;
        b.net = d.data[2] & 2 != 0;
        b.sessions = d.data[2] & 4 != 0;
        b.rng = d.data[2] & 8 != 0;
        b.entropy_test = d.data[2] & 16 != 0;
        b.keys_test = d.data[2] & 32 != 0;
        println!(
            "root: booting from a {} byte archive{}{}",
            b.archive_len,
            if b.disk { ", with a disk" } else { "" },
            if b.net { ", with a network card" } else { "" }
        );
        if exec().spawn(boot_task()).is_err() {
            fail("no room for the boot task");
        }
        return;
    }
    match sup().handle(d) {
        Event::Restart(i, why) => {
            println!("root: {} went down ({}), restarting it", sup().label(i), down::name(why));
            if exec().spawn(restart(i)).is_err() {
                println!("root: no room to restart {}", sup().label(i));
            }
            return;
        }
        Event::GaveUp(i, why) => {
            println!("root: {} went down ({}) too often: giving up on blk and fs", sup().label(i), down::name(why));
            if let Some((_, k)) = b.crash.take() {
                let _ = rt::send_buf(k, NO_CAP, &Message::new(tag!("failed")), b"restarted too often: the supervisor gave up");
            }
            return;
        }
        Event::None => {}
    }
    if !b.booted {
        return;
    }
    if d.tag == tag!("crash") && d.is_request() {
        return crash(d);
    }
    let fs = if b.disk { sup().actor(FS) } else { NO_CAP };
    crate::run::handle(d, MEMORY, SPAWN, b.console, fs)
}
