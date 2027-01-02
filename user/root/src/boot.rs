//! Booting the system (milestone 5c), and supervising its services
//! (direction 11).
//!
//! On `#boot(archive_len, timebase_hz, devices, harts)` the root actor starts one
//! `rt::exec` task that does the whole boot, one `ask` after another. For
//! each program it finds the ELF in the initial archive (mapped read-only
//! at `ARCHIVE_BASE`), asks the spawn actor for a domain, asks the memory
//! actor to `#alloc` the pages of every loadable segment and `#load` the
//! file bytes into them, waits for `#sync`, and asks the spawn actor for an
//! actor at the ELF entry (`load_program`, the user-space ELF loader).
//! Then it maps the UART into the console driver's domain, starts a name
//! server (`rt::nameserver`) in its own domain, and puts caretakers in
//! front of the console driver and the shell so their clients survive
//! restarts; both are children of a supervisor.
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
//! shards, the echo service, the traditional small services and web
//! workers, each under a supervisor:
//! map the card's registers into the driver's domain, hand it the memory
//! actor, its domain, the DMA capability, its IRQ line, wait for `#init`
//! to answer with the MAC address, then start the shards on top (each with
//! a frame ring to the driver), `echod` and `inetd` on shard 0 and a web
//! server (`httpd`, port 80) worker on every shard. Clients reach a shard
//! through a badge-preserving proxy in the root domain, so their
//! capabilities survive a shard restart. The shell gets the shards for
//! `ping` and `netstat`. Only then does the shell get `#ready`.
//!
//! After boot the root actor serves the shell: `#ls`, `#run` and `#revoke`
//! (see `run.rs`), and `#crash` with a service's name as payload, which
//! makes that child fault on purpose and answers `#restarted(restarts)`
//! once the supervisor has it back (and, for a network shard, once the
//! built-in services on it have restarted), or `#failed`.

use rt::abi::layout::ARCHIVE_BASE;
use rt::abi::fs::WRITE;
use rt::abi::{down, prot, rights, tag, ArchiveEntry, ArchiveHeader, CapSlot, Delivery, Error, Message, ARCHIVE_MAGIC, NO_CAP, PAYLOAD_MAX};
use rt::domain::{DomainOpts, Memory, MemoryRequest, Spawn, SpawnRequest};
use rt::exec::{Executor, Reply};
use rt::nameserver::{NameServer, Names};
use rt::println;
use rt::supervisor::{Child, Event, Supervisor};

// Slots the kernel fills before `#boot`.
pub const TIMER: CapSlot = CapSlot(0);
const REPORT: CapSlot = CapSlot(1);
pub const SPAWN: CapSlot = CapSlot(2);
pub(crate) const MEMORY: CapSlot = CapSlot(3);
const UART_LINE: CapSlot = CapSlot(4);
const UART_MMIO: CapSlot = CapSlot(5);
pub const SELF: CapSlot = CapSlot(6);
pub const ROOT_DOMAIN: CapSlot = CapSlot(7);
/// The kernel's trace service (milestone 8).
pub const TRACER: CapSlot = CapSlot(8);
// Only with a disk or a network card:
pub(crate) const DMA: CapSlot = CapSlot(9);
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
    pub(crate) net: bool,
    /// The capability clients use for the console: a caretaker in front of
    /// the current console driver.
    pub(crate) console: CapSlot,
    uart_mmio: CapSlot,
    blk_mmio: CapSlot,
    names: Option<Names>,
    /// Every shard of the stack (`NO_CAP` past the last), and the root's
    /// unbadged capability to the proxy in front of it that preserves
    /// client badges across shard restarts.
    net_shards: [CapSlot; MAX_SHARDS as usize],
    pub(crate) net_proxy: [CapSlot; MAX_SHARDS as usize],
    /// The web server's workers, one per shard.
    web: [CapSlot; MAX_SHARDS as usize],
    /// The shards' domains (they pay for the frame rings), how many there
    /// are, the card's register capability (it moves on each restart of
    /// the driver) and its MAC address.
    stack_dom: [CapSlot; MAX_SHARDS as usize],
    shards: u64,
    net_mmio: CapSlot,
    mac: u64,
    /// Keys the driver's flow steering. It outlives the driver, so a
    /// restarted driver sends every connection to the same shard as before.
    steer_key: u64,
    pub(crate) harts: u64,
    /// A shell's `#crash`: the supervisor (0 = blk and fs, 1 = network),
    /// the child and the shell's continuation.
    crash: Option<(usize, usize, CapSlot)>,
    /// The console shell, and whether to run the session test after boot
    /// (`demo=sessions`).
    pub shell: CapSlot,
    sessions: bool,
    /// An entropy device (SSH design, step 4), the entropy actor on top of
    /// it, and whether to test it after boot (`demo=entropy`).
    pub(crate) rng: bool,
    pub entropy: CapSlot,
    entropy_test: bool,
    /// The host key's keeper (SSH design, step 5), and whether to test it
    /// and time the cryptography after boot (`demo=keys`).
    pub sshkeys: CapSlot,
    /// The users service (local accounts, namespaces, delegations), its
    /// domain, and the namespace capability of each live user session.
    pub users: CapSlot,
    users_dom: CapSlot,
    pub(crate) session_fs: [CapSlot; MAX_USER_SESSIONS],
    /// This instance's name for links (`name=` at boot, else "stage").
    pub name: [u8; 16],
    pub name_len: usize,
    keys_test: bool,
    /// No telnet server (`telnet=off` at boot).
    telnet_off: bool,
    /// A virtio GPU and how many input devices (GUI design), and which
    /// GUI test to run after boot (`abi::boot::*_TEST` bits).
    pub gpu: bool,
    /// The keyboard layout (`keymap=`), for the compositor.
    pub keymap: u64,
    /// The screen size asked for at boot (`screen=`), or zeros: the GPU
    /// driver then takes what the display reports.
    pub screen: (u64, u64),
    pub inputs: u64,
    /// A real-time clock (the clock app), read by `wall::start`.
    pub rtc: bool,
    pub gui_test: u64,
    checkpoint_test: bool,
    /// A link to another Stage instance (`link=` at boot, `link.rs`).
    link: u64,
}

impl Boot {
    pub fn names(&self) -> Option<Names> {
        self.names
    }
}

/// Start the users service: accounts, session namespaces and delegations.
/// It gets the name-server lookup capability, the writable disk, the
/// read-only hidden view of the disk (for `/system`), the spawn actor and
/// its own domain (for namespace and caretaker actors).
async fn start_users() -> Result<(), Error> {
    let (dom, users) = load_program("users").await?;
    let up = async {
        let names = b().names.ok_or(Error::BadCap)?.client()?;
        let actor_fs = sup().actor(FS);
        let fs = rt::mint(actor_fs, CLIENT | WRITE | 22, rights::SEND)?;
        let sysfs = rt::mint(actor_fs, CLIENT | rt::abi::fs::HIDE_PRIVATE | 22, rights::SEND | rights::GRANT)?;
        let spawn = only(SPAWN, rights::SEND | rights::GRANT);
        let domain = only(dom, rights::SPAWN | rights::GRANT);
        let copied = [names, fs, sysfs, spawn, domain];
        let granted = (|| {
            named(users, [(tag!("names"), names), (tag!("fs"), fs)])?;
            named(users, [(tag!("sysfs"), sysfs), (tag!("spawn"), spawn)])?;
            named(users, [(tag!("domain"), domain), (0, NO_CAP)])
        })();
        for c in copied {
            if c != NO_CAP {
                let _ = rt::drop_cap(c);
            }
        }
        granted.map_err(|_| Error::BadCap)?;
        let d = call(users, &Message::new(tag!("start"))).await?;
        if d.tag != tag!("ok") {
            return Err(Error::BadCap);
        }
        b().users = users;
        b().users_dom = dom;
        Ok(())
    };
    match up.await {
        Ok(()) => Ok(()),
        Err(e) => Err(abandon(dom, users, e)),
    }
}

static mut B: Boot = Boot {
    started: false,
    booted: false,
    timebase: 0,
    archive_len: 0,
    disk: false,
    net: false,
    console: NO_CAP,
    uart_mmio: UART_MMIO,
    blk_mmio: CapSlot(10),
    names: None,
    net_shards: [NO_CAP; MAX_SHARDS as usize],
    web: [NO_CAP; MAX_SHARDS as usize],
    net_proxy: [NO_CAP; MAX_SHARDS as usize],
    stack_dom: [NO_CAP; MAX_SHARDS as usize],
    shards: 0,
    net_mmio: NO_CAP,
    mac: 0,
    steer_key: 0,
    harts: 1,
    crash: None,
    shell: NO_CAP,
    sessions: false,
    rng: false,
    entropy: NO_CAP,
    entropy_test: false,
    sshkeys: NO_CAP,
    users: NO_CAP,
    users_dom: NO_CAP,
    session_fs: [NO_CAP; MAX_USER_SESSIONS],
    name: [0; 16],
    name_len: 0,
    keys_test: false,
    telnet_off: false,
    gpu: false,
    keymap: 0,
    screen: (0, 0),
    inputs: 0,
    rtc: false,
    gui_test: 0,
    checkpoint_test: false,
    link: 0,
};

static mut EXEC: Executor<4, 192> = Executor::new();
static mut SUP: Supervisor<2> = Supervisor::new(["blk", "fs"]);
/// The console driver and the console shell.
static mut CSUP: Supervisor<2> = Supervisor::new(["console", "shell"]);
const CONSOLE: usize = 0;
const SHELL: usize = 1;
/// The network's children: the driver and up to four web server workers.
static mut NETSUP: Supervisor<5> = Supervisor::new(["net", "web", "web1", "web2", "web3"]);
/// The stack shards, each one supervised on its own.
static mut SHARDSUP: Supervisor<4> = Supervisor::new(["tcpip", "tcpip1", "tcpip2", "tcpip3"]);
/// The echo service (it re-listens when shard 0 restarts).
static mut ECHOSUP: Supervisor<1> = Supervisor::new(["echod"]);
/// The traditional small services (discard, daytime, qotd, chargen,
/// time and finger), also re-listening when shard 0 restarts.
static mut INETDSUP: Supervisor<1> = Supervisor::new(["inetd"]);
/// Live user sessions whose filesystem namespace root holds for `#run`.
pub const MAX_USER_SESSIONS: usize = 8;
/// The remote shell servers (SSH design, steps 3 and 6): telnet and SSH.
static mut SRVSUP: Supervisor<2> = Supervisor::new(["telnetd", "sshd"]);
const TELNETD: usize = 0;
const SSHD: usize = 1;
static mut NS: NameServer = NameServer::new();
rt::nameserver_entry!(nameserver_main);

/// Caretakers in front of the console driver and the shell: their clients
/// keep the same capability across restarts.
static mut CONSOLE_CARE: rt::caretaker::Caretaker = rt::caretaker::Caretaker::new();
rt::caretaker_entry!(console_caretaker_main);
static mut SHELL_CARE: rt::caretaker::Caretaker = rt::caretaker::Caretaker::new();
rt::caretaker_entry!(shell_caretaker_main);
static mut CONSOLE_REVOKE: CapSlot = NO_CAP;
static mut SHELL_REVOKE: CapSlot = NO_CAP;
static mut SHELL_FORWARD: CapSlot = NO_CAP;

/// A proxy in front of one stack shard. It forwards each message under the
/// client's own badge, re-minting the target capability from the shard's
/// unbadged actor capability, so a new shard incarnation can be pointed at
/// by `#retarget` while every existing client capability keeps working.
#[derive(Clone, Copy)]
struct ShardProxy {
    target: CapSlot,
}
static mut SHARD_PROXIES: [ShardProxy; MAX_SHARDS as usize] = [ShardProxy { target: NO_CAP }; MAX_SHARDS as usize];

fn shard_proxy(state: usize, d: &Delivery) {
    let p = unsafe { &mut *(state as *mut ShardProxy) };
    if d.badge == 0 && d.is_request() && d.tag == tag!("retarget") {
        let Ok(new) = rt::keep(d.caps[0]) else {
            if d.reply != NO_CAP {
                let _ = rt::send(d.reply, NO_CAP, &Message::with(tag!("error"), [Error::BadCap.code() as u64]));
            }
            return;
        };
        if p.target != NO_CAP {
            let _ = rt::drop_cap(p.target);
        }
        p.target = new;
        if d.reply != NO_CAP {
            let _ = rt::send(d.reply, NO_CAP, &Message::new(tag!("ok")));
        }
        return;
    }
    let refuse = |e: Error| {
        if d.reply != NO_CAP {
            let _ = rt::send(d.reply, NO_CAP, &Message::with(tag!("error"), [e.code() as u64]));
        }
    };
    if p.target == NO_CAP {
        return refuse(Error::Dead);
    }
    let Ok(cap) = rt::mint(p.target, d.badge, rights::SEND) else {
        return refuse(Error::BadCap);
    };
    // SAFETY: the payload belongs to this delivery.
    let r = rt::send_buf(cap, d.reply, &rt::proxy::message(d), unsafe { d.payload() });
    let _ = rt::drop_cap(cap);
    if let Err(e) = r {
        refuse(e);
    }
}
rt::entry!(shard_proxy_main, shard_proxy);

/// The root actor's state. Tasks call these afresh after every `.await`.
pub fn b() -> &'static mut Boot {
    unsafe { &mut *core::ptr::addr_of_mut!(B) }
}
pub fn sup() -> &'static mut Supervisor<2> {
    unsafe { &mut *core::ptr::addr_of_mut!(SUP) }
}
fn srvsup() -> &'static mut Supervisor<2> {
    unsafe { &mut *core::ptr::addr_of_mut!(SRVSUP) }
}
fn netsup() -> &'static mut Supervisor<5> {
    unsafe { &mut *core::ptr::addr_of_mut!(NETSUP) }
}
fn csup() -> &'static mut Supervisor<2> {
    unsafe { &mut *core::ptr::addr_of_mut!(CSUP) }
}
fn shardsup() -> &'static mut Supervisor<4> {
    unsafe { &mut *core::ptr::addr_of_mut!(SHARDSUP) }
}
fn ecosup() -> &'static mut Supervisor<1> {
    unsafe { &mut *core::ptr::addr_of_mut!(ECHOSUP) }
}
fn inetsup() -> &'static mut Supervisor<1> {
    unsafe { &mut *core::ptr::addr_of_mut!(INETDSUP) }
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

/// [`rt::exec::call`] with the error as a kernel [`Error`] (`Dead` if the
/// request broke, the code of an `#error`).
pub async fn call(target: CapSlot, m: &Message) -> Result<Reply, Error> {
    Ok(rt::exec::call(target, m).await?)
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
        // One-way sends: the caller's `#sync` waits for them all.
        let w = MemoryRequest::Alloc { va: start, pages, prot: p, domain: dom }.encode();
        rt::send(MEMORY, NO_CAP, &w.message).map_err(|_| "alloc")?;
        for (k, data) in file.chunks(PAYLOAD_MAX).enumerate() {
            let w = MemoryRequest::Load { va: vaddr + (k * PAYLOAD_MAX) as u64, domain: dom, data }.encode();
            rt::send_buf(MEMORY, NO_CAP, &w.message, w.payload).map_err(|_| "load")?;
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
/// A desktop shell's badge (the clock app): the terminal window's shell.
/// Like `ROOT_USER`, and the programs it runs get a display (`#display`,
/// `#own` and `#clock` before `#start`, see `gui::setup_app`).
pub const ROOT_DESKTOP: u64 = CLIENT | 9;
/// A graphical program's capability for asking for shells (the terminal
/// app, `gui::shell_for`): ours get desktop shells; a linked instance's
/// (`ROOT_GUEST_SHELLS`) get `user` shells, under the link's guest
/// domain like the program.
pub const ROOT_SHELLS: u64 = CLIENT | 24;
pub const ROOT_GUEST_SHELLS: u64 = CLIENT | 25;
/// The remote shell servers' badge (SSH design, step 3): `#load` of a
/// session's programs under the server's domain.
pub const ROOT_SERVER: u64 = CLIENT | 8;

/// May a request with this badge `#revoke` and `#crash`?
pub fn admin(badge: u64) -> bool {
    badge == ROOT_CONSOLE || badge == ROOT_ADMIN || crate::users::session_admin(badge)
}

/// The stack's badge bit for a statistics-only client (`tcpip`'s
/// `STATS_BADGE`): `#ping` and `#stats`, `#tcpstats` and the like only.
pub const STATS_BADGE: u64 = 1 << 61;

/// The stack's badge bit for a program's client (`tcpip`'s
/// `PROGRAM_BADGE`, capability manifests' `service("net")`): `#connect`
/// and `#ping` only.
pub const PROGRAM_BADGE: u64 = 1 << 60;

/// A client capability to stack shard `k`, with `badge` on the shard side:
/// it goes through the shard's proxy, which preserves the badge across
/// restarts.
pub fn net_client(k: usize, badge: u64) -> CapSlot {
    let p = b().net_proxy[k];
    if p == NO_CAP {
        NO_CAP
    } else {
        client(p, badge)
    }
}

/// [`net_client`] with GRANT, so the receiver can send a copy on (as a
/// connection's holder or for session profiles).
pub fn net_grant(k: usize, badge: u64) -> Result<CapSlot, Error> {
    let p = b().net_proxy[k];
    if p == NO_CAP {
        Err(Error::BadCap)
    } else {
        rt::mint(p, badge, rights::SEND | rights::GRANT)
    }
}

/// A statistics-only client capability to stack shard `k`.
pub fn stats_client(k: usize, n: u64) -> CapSlot {
    net_client(k, STATS_BADGE | n)
}

/// A SEND-only capability to the console caretaker, for a client that
/// survives console restarts.
pub fn console_client() -> CapSlot {
    let c = b().console;
    if c == NO_CAP {
        NO_CAP
    } else {
        rt::mint(c, 0, rights::SEND).unwrap_or(NO_CAP)
    }
}

/// A console capability with GRANT, for exporting across a link.
pub fn console_grant() -> Result<CapSlot, Error> {
    let c = b().console;
    if c == NO_CAP {
        Err(Error::BadCap)
    } else {
        rt::mint(c, 0, rights::SEND | rights::GRANT)
    }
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
pub(crate) async fn load_program(name: &str) -> Result<(CapSlot, CapSlot), Error> {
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
    load_full(name, parent, 0, slice_ms, None).await
}

/// `load_program` with a kernel-memory quota (`kmem` bytes) and a handler
/// slice (`slice_ms`) other than the defaults (0 for the default).
pub async fn load_program_with(name: &str, kmem: u64, slice_ms: u64) -> Result<(CapSlot, CapSlot), Error> {
    load_full(name, NO_CAP, kmem, slice_ms, None).await
}

/// `load_program_with`, with the domain's actors kept on hart `home`.
pub(crate) async fn load_program_on(name: &str, kmem: u64, slice_ms: u64, home: Option<u64>) -> Result<(CapSlot, CapSlot), Error> {
    load_full(name, NO_CAP, kmem, slice_ms, home).await
}

/// All of the above: the domain under `parent` (or `NO_CAP`), with a
/// kernel-memory quota, a slice and a home hart.
async fn load_full(name: &str, parent: CapSlot, kmem: u64, slice_ms: u64, home: Option<u64>) -> Result<(CapSlot, CapSlot), Error> {
    println!("root: loading {}", name);
    let elf = find(name).ok_or(Error::BadCap)?;
    load_elf(elf, name, parent, kmem, slice_ms, home).await
}

/// Load `elf` (called `name` in messages) into a new domain as
/// [`load_full`] does: its domain and first actor.
pub async fn load_elf(elf: &[u8], name: &str, parent: CapSlot, kmem: u64, slice_ms: u64, home: Option<u64>) -> Result<(CapSlot, CapSlot), Error> {
    load_elf_with(elf, name, DomainOpts { kmem, slice_ms, home, parent: Some(parent), ..Default::default() }).await
}

/// [`load_elf`] into a domain made with `opts` (budgets, a banker).
pub async fn load_elf_with(elf: &[u8], name: &str, opts: DomainOpts) -> Result<(CapSlot, CapSlot), Error> {
    let dom = Spawn(SPAWN).domain(opts).await?;
    // Its name for the system monitor (the file name, without a `HOST:`),
    // sent one-way so that this future stays small.
    let short = name.rsplit(':').next().unwrap_or(name);
    let named = rt::domain::NameRequest::Name { domain: dom, name: short.as_bytes() }.encode();
    let _ = rt::send_buf(SPAWN, NO_CAP, &named.message, named.payload);
    let started = async {
        let entry = load(elf, dom).map_err(|e| {
            println!("root: {}: {}", name, e);
            Error::BadAddr
        })?;
        Memory(MEMORY).sync().await?;
        let actor = Spawn(SPAWN).actor(dom, entry, 0).await?;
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
        let mmio = core::mem::replace(&mut b().blk_mmio, NO_CAP);
        // The register capability comes back, for the next restart.
        b().blk_mmio = Memory(MEMORY).map_mmio(dom, BLK_VA, mmio).await?;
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
        // Direction 13: its own capability, to mint handles for the files
        // being written, and the timebase, to tell idle writers.
        let mut m = Message::with(tag!("start"), [b().timebase]);
        m.caps[0] = b().names.ok_or(Error::BadCap)?.client()?;
        m.caps[1] = only(fs, rights::SEND | rights::GRANT);
        let r = call(fs, &m).await;
        let _ = rt::drop_cap(m.caps[1]);
        r?;
        // The shell's caretaker now forwards to this file system.
        if let Some(r) = unsafe { SHELL_FS } {
            let _ = rt::caretaker::retarget(r.revoke, client(fs, 10 | WRITE), NO_CAP);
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
    let _ = rt::send(SPAWN, NO_CAP, &SpawnRequest::Kill { domain: dom }.encode().message);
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
    restarted(0, i, r, sup().label(i), sup().restarts(i));
}

async fn restart_net(i: usize) {
    let r = rt::supervisor::start(netsup, i, start_net_child).await;
    restarted(1, i, r, netsup().label(i), netsup().restarts(i));
}

fn restarted(which: usize, i: usize, r: Result<(), Error>, label: &str, n: u64) {
    match r {
        Ok(()) => println!("root: {} is back (restart {})", label, n),
        Err(e) => println!("root: {} could not be restarted: {:?}", label, e),
    }
    if let Some((w, c, k)) = b().crash {
        if (w, c) == (which, i) {
            b().crash = None;
            let m = if r.is_ok() { Message::with(tag!("restarted"), [n]) } else { Message::new(tag!("failed")) };
            let _ = rt::send_buf(k, NO_CAP, &m, if r.is_ok() { b"" } else { b"could not restart it" });
        }
    }
}

/// Start the console driver and the shell, then the services, and connect
/// the shell to them.
async fn boot() -> Result<(), &'static str> {
    crate::wall::start().await;
    let (console_dom, console) = load_program("console").await.map_err(|_| "load console")?;
    let (shell_dom, shell) = load_program("shell").await.map_err(|_| "load shell")?;
    let uart = core::mem::replace(&mut b().uart_mmio, NO_CAP);
    b().uart_mmio = Memory(MEMORY).map_mmio(console_dom, UART_VA, uart).await.map_err(|_| "map the UART")?;

    // The name server lives in the root domain.
    let names = rt::nameserver::start(SPAWN, ROOT_DOMAIN, nameserver_main as *const () as u64, core::ptr::addr_of_mut!(NS))
        .await
        .map_err(|_| "name server")?;
    b().names = Some(names);

    // Caretakers stand in front of the console driver and the shell, so
    // their clients keep working when either restarts. Their forward
    // capabilities carry GRANT so we can mint each client a SEND-only copy.
    let console_target = only(console, rights::SEND | rights::GRANT);
    if console_target == NO_CAP {
        return Err("console target");
    }
    let cc = rt::caretaker::caretaker_giving(
        SPAWN,
        ROOT_DOMAIN,
        console_caretaker_main as *const () as u64,
        core::ptr::addr_of_mut!(CONSOLE_CARE),
        console_target,
        rights::SEND | rights::GRANT,
    )
    .await
    .map_err(|_| "console caretaker")?;
    b().console = cc.forward;
    unsafe { CONSOLE_REVOKE = cc.revoke };
    let shell_target = only(shell, rights::SEND | rights::GRANT);
    if shell_target == NO_CAP {
        return Err("shell target");
    }
    let sc = rt::caretaker::caretaker_giving(
        SPAWN,
        ROOT_DOMAIN,
        shell_caretaker_main as *const () as u64,
        core::ptr::addr_of_mut!(SHELL_CARE),
        shell_target,
        rights::SEND | rights::GRANT,
    )
    .await
    .map_err(|_| "shell caretaker")?;
    unsafe { SHELL_FORWARD = sc.forward };
    unsafe { SHELL_REVOKE = sc.revoke };

    if b().disk {
        sup().configure(SPAWN, names.register, INTENSITY, PERIOD_S * b().timebase);
        rt::supervisor::start(sup, BLK, start_child).await.map_err(|_| "start blk")?;
        rt::supervisor::start(sup, FS, start_child).await.map_err(|_| "start fs")?;
        Memory(MEMORY).alloc(ROOT_DOMAIN, crate::run::BUF_VA, crate::run::BUF_PAGES, prot::R | prot::W).await.map_err(|_| "alloc load buffer")?;
        // Direction 10: the shell gets the file system through a caretaker
        // in this domain, so that it can be revoked. The caretaker owns a
        // badged SEND-only capability to the file system of its own, which
        // may write (direction 13); root keeps the real one for `run`.
        let state = core::ptr::addr_of_mut!(FS_CARE);
        let fs = client(sup().actor(FS), 10 | WRITE);
        let r = rt::caretaker::caretaker(SPAWN, ROOT_DOMAIN, fs_caretaker_main as *const () as u64, state, fs).await.map_err(|_| "caretaker")?;
        unsafe { SHELL_FS = Some(r) };
    }
    if b().net {
        start_net().await.map_err(|_| "start the network")?;
    }
    if b().rng {
        start_entropy().await.map_err(|_| "start the entropy source")?;
    }
    if b().gpu {
        crate::gui::start().await.map_err(|_| "start the GUI")?;
    }
    start_sshkeys().await.map_err(|_| "start the host key keeper")?;
    if b().disk {
        start_users().await.map_err(|_| "start the users service")?;
    }
    if b().net {
        srvsup().configure(SPAWN, NO_CAP, INTENSITY, PERIOD_S * b().timebase);
        if !b().telnet_off {
            rt::supervisor::start(srvsup, TELNETD, start_server).await.map_err(|_| "start telnetd")?;
        }
        // No SSH without a source of entropy: weak keys would be worse.
        if b().entropy != NO_CAP {
            rt::supervisor::start(srvsup, SSHD, start_server).await.map_err(|_| "start sshd")?;
        } else {
            println!("root: no entropy source, so no SSH server");
        }
    }
    wire(console, console_dom, shell, shell_dom)
}

async fn start_server(i: usize) -> Result<Child, Error> {
    match i {
        TELNETD => start_telnetd().await,
        _ => start_sshd().await,
    }
}

/// The SSH server (SSH design, step 6) in a domain of its own: like the
/// telnet server, plus the key keeper and the entropy actor (with GRANT,
/// for the caretakers it puts in front of them for each connection).
async fn start_sshd() -> Result<Child, Error> {
    let (dom, t) = load_program("sshd").await?;
    let up = async {
        let g = rights::SEND | rights::GRANT;
        let fs = if b().disk { rt::mint(sup().actor(FS), CLIENT | 13, g)? } else { NO_CAP };
        // Direction 13: the admin profile's file system capability may write.
        let fsw = if b().disk { rt::mint(sup().actor(FS), CLIENT | WRITE | 13, g)? } else { NO_CAP };
        let net = b().net;
        let mint_net = |k: usize, badge: u64| if net && b().net_proxy[k] != NO_CAP { net_grant(k, badge) } else { Ok(NO_CAP) };
        let w = b().web;
        let names = match b().names {
            Some(n) => rt::mint(n.lookup, 0, g)?,
            None => NO_CAP,
        };
        // Capabilities with GRANT are copied when sent: ours are dropped
        // after the grants. The connection actor's (keys, entropy, fs for
        // authorized_keys), then the profiles' sources (SSH design, step 7).
        let copied = [
            only(dom, rights::SPAWN | rights::GRANT),
            only(t, g),
            only(SPAWN, g),
            rt::mint(b().sshkeys, CLIENT | 17, g)?,
            rt::mint(b().entropy, CLIENT | 16, g)?,
            only(TIMER, g),
            only(MEMORY, g),
            fs,
            rt::mint(SELF, ROOT_USER, g)?,
            rt::mint(SELF, ROOT_ADMIN, g)?,
            mint_net(0, CLIENT | STATS_BADGE | 18)?,
            mint_net(0, CLIENT | 18)?,
            names,
            only(TRACER, g),
            mint_net(1, CLIENT | 18)?,
            mint_net(2, CLIENT | 18)?,
            mint_net(3, CLIENT | 18)?,
            if net && w[0] != NO_CAP { rt::mint(w[0], CLIENT | 18, g)? } else { NO_CAP },
            if net && w[1] != NO_CAP { rt::mint(w[1], CLIENT | 18, g)? } else { NO_CAP },
            if net && w[2] != NO_CAP { rt::mint(w[2], CLIENT | 18, g)? } else { NO_CAP },
            if net && w[3] != NO_CAP { rt::mint(w[3], CLIENT | 18, g)? } else { NO_CAP },
            fsw,
            if b().users != NO_CAP { rt::mint(b().users, 0, rights::SEND | rights::GRANT)? } else { NO_CAP },
        ];
        let [own, me, spawn, keys, entropy, timer, memory, fs, user, admin, stats, full, names, tracer, n1, n2, n3, w0, w1, w2, w3, fsw, users] = copied;
        let granted = (|| {
            named(t, [(tag!("stack"), net_client(0, 15)), (tag!("root"), client(SELF, ROOT_SERVER & !CLIENT))])?;
            named(t, [(tag!("domain"), own), (tag!("self"), me)])?;
            named(t, [(tag!("spawn"), spawn), (tag!("keys"), keys)])?;
            named(t, [(tag!("entropy"), entropy), (tag!("timer"), timer)])?;
            named(t, [(tag!("memory"), memory), (tag!("fs"), fs)])?;
            named(t, [(tag!("user"), user), (tag!("admin"), admin)])?;
            named(t, [(tag!("stats"), stats), (tag!("net"), full)])?;
            named(t, [(tag!("names"), names), (tag!("tracer"), tracer)])?;
            named(t, [(tag!("net1"), n1), (tag!("net2"), n2)])?;
            named(t, [(tag!("net3"), n3), (tag!("web"), w0)])?;
            named(t, [(tag!("web1"), w1), (tag!("web2"), w2)])?;
            named(t, [(tag!("web3"), w3), (tag!("fsw"), fsw)])?;
            named(t, [(tag!("users"), users), (0, NO_CAP)])
        })();
        for c in copied {
            if c != NO_CAP {
                let _ = rt::drop_cap(c);
            }
        }
        granted.map_err(|_| Error::BadCap)?;
        let devices = b().disk as u64 | (b().net as u64) << 1;
        let d = call(t, &Message::with(tag!("start"), [b().timebase, devices])).await?;
        if d.tag != tag!("ok") {
            return Err(Error::BadCap);
        }
        Ok(())
    };
    match up.await {
        Ok(()) => Ok(Child { actor: t, domain: dom, publish: NO_CAP }),
        Err(e) => Err(abandon(dom, t, e)),
    }
}

async fn restart_server(i: usize) {
    match rt::supervisor::start(srvsup, i, start_server).await {
        Ok(()) => println!("root: {} is back (restart {})", srvsup().label(i), srvsup().restarts(i)),
        Err(e) => println!("root: {} could not be restarted: {:?}", srvsup().label(i), e),
    }
}

/// The telnet server (SSH design, step 3) in a domain of its own. It
/// gets the stack (to listen), root's server badge (to have session
/// programs loaded under its domain), the spawn actor and its own domain
/// (for caretakers, monitors and kills), and the guest profile's
/// capabilities with GRANT, which it puts behind a caretaker per session.
async fn start_telnetd() -> Result<Child, Error> {
    let (dom, t) = load_program("telnetd").await?;
    let up = async {
        let fs = if b().disk { rt::mint(sup().actor(FS), CLIENT | 12, rights::SEND | rights::GRANT)? } else { NO_CAP };
        // Capabilities with GRANT are copied when sent: ours are dropped
        // after the grants.
        let copied = [
            only(dom, rights::SPAWN | rights::GRANT),
            only(t, rights::SEND | rights::GRANT),
            only(SPAWN, rights::SEND | rights::GRANT),
            only(TIMER, rights::SEND | rights::GRANT),
            only(MEMORY, rights::SEND | rights::GRANT),
            fs,
            rt::mint(SELF, ROOT_USER, rights::SEND | rights::GRANT)?,
            if b().net { net_grant(0, CLIENT | STATS_BADGE | 14)? } else { NO_CAP },
        ];
        let [own, me, spawn, timer, memory, fs, user, stats] = copied;
        let granted = (|| {
            named(t, [(tag!("stack"), net_client(0, 15)), (tag!("root"), client(SELF, ROOT_SERVER & !CLIENT))])?;
            named(t, [(tag!("domain"), own), (tag!("self"), me)])?;
            named(t, [(tag!("spawn"), spawn), (tag!("timer"), timer)])?;
            named(t, [(tag!("memory"), memory), (tag!("fs"), fs)])?;
            named(t, [(tag!("user"), user), (tag!("stats"), stats)])
        })();
        for c in copied {
            if c != NO_CAP {
                let _ = rt::drop_cap(c);
            }
        }
        granted.map_err(|_| Error::BadCap)?;
        let devices = b().disk as u64 | (b().net as u64) << 1;
        let d = call(t, &Message::with(tag!("start"), [b().timebase, devices])).await?;
        if d.tag != tag!("ok") {
            return Err(Error::BadCap);
        }
        Ok(())
    };
    match up.await {
        Ok(()) => Ok(Child { actor: t, domain: dom, publish: NO_CAP }),
        Err(e) => Err(abandon(dom, t, e)),
    }
}

/// `#load` from a server (root's server badge): `name` (a session's
/// program) into a new domain under the domain in caps[0]. Answers
/// `#loaded` with caps [domain, actor].
fn load_for(d: &Delivery) {
    // SAFETY: the payload belongs to this delivery.
    let name = core::str::from_utf8(unsafe { d.payload() }).unwrap_or("");
    let refuse = |why: &[u8]| {
        let _ = rt::send_buf(d.reply, NO_CAP, &Message::new(tag!("failed")), why);
    };
    if d.badge != ROOT_SERVER {
        return refuse(b"not permitted");
    }
    // An SSH connection actor needs more stack for ML-KEM and a longer
    // slice for a whole key exchange (SSH design, step 5).
    let (name, slice_ms, stack_kib): (&'static str, u64, u64) = match name {
        "shell" => ("shell", 0, 0),
        "telnetd" => ("telnetd", 0, 0),
        "sshd" => ("sshd", 100, 48),
        _ => return refuse(b"not a session program"),
    };
    let (Ok(parent), Ok(k)) = (rt::keep(d.caps[0]), rt::keep(d.reply)) else { return };
    let task = async move {
        let mut r = load_with(name, parent, slice_ms).await;
        let _ = rt::drop_cap(parent);
        if let (Ok((dom, _)), true) = (r, stack_kib > 0) {
            if let Err(e) = Memory(MEMORY).stack(dom, stack_kib).await {
                if let Ok((dom, actor)) = r {
                    let _ = rt::drop_cap(dom);
                    let _ = rt::drop_cap(actor);
                }
                r = Err(e);
            }
        }
        match r {
            Ok((dom, actor)) => {
                let mut m = Message::new(tag!("loaded"));
                m.caps = [dom, actor];
                let _ = rt::send(k, NO_CAP, &m);
                // Both had GRANT, so the server got copies.
                let _ = rt::drop_cap(dom);
                let _ = rt::drop_cap(actor);
            }
            Err(_) => {
                let _ = rt::send_buf(k, NO_CAP, &Message::new(tag!("failed")), b"could not load it");
            }
        }
    };
    if exec().spawn(task).is_err() {
        let _ = rt::send_buf(k, NO_CAP, &Message::new(tag!("failed")), b"busy");
        let _ = rt::drop_cap(parent);
    }
}


/// Frames the driver may have queued at the stack at once.

/// Handler slice of the driver's, the shards' and the web server's
/// domains. Their handler runs are bounded by batches, but a batch of
/// sends that wake actors on other harts can take longer than the
/// default 20 ms under TCG on a busy host.
const NET_SLICE_MS: u64 = 100;

/// Kernel-memory quota of the network stack's and services' domains.
pub const NET_KMEM: u64 = 4 << 20;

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
    use rt::abi::layout::{NAME_MAX, SECRETS_NAME};
    let page = unsafe { core::slice::from_raw_parts_mut(rt::abi::layout::SECRETS_BASE as *mut u8, SECRETS_NAME + NAME_MAX) };
    // The instance's name is no secret: keep it before the page goes.
    let name = &page[SECRETS_NAME..];
    let n = name.iter().position(|&c| c == 0).unwrap_or(NAME_MAX);
    let (mine, len) = if n == 0 { (&b"stage"[..], 5) } else { (&name[..n], n) };
    b().name[..len].copy_from_slice(mine);
    b().name_len = len;
    let (_, keys) = load_program("sshkeys").await?;
    // The SSH host key's seed, then the link host key's (zero if none).
    let sent = rt::send_buf(keys, NO_CAP, &Message::new(tag!("start")), &page[..64]);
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
    let mmio = Memory(MEMORY).map_mmio(rng_dom, RNG_VA, rng_slots().0).await?;
    let _ = rt::drop_cap(mmio);
    grant(rng, tag!("start"), RNG_VA, [only(MEMORY, rights::SEND), only(rng_dom, rights::MAP | rights::GRANT)])?;
    grant(rng, tag!("grant"), 0, [only(DMA, rights::GRANT), only(rng_slots().1, rights::SEND)])?;
    call(rng, &Message::new(tag!("init"))).await?;
    grant(entropy, tag!("start"), b().timebase, [client(rng, 13), only(TIMER, rights::SEND)])?;
    call(entropy, &Message::new(tag!("init"))).await?;
    b().entropy = entropy;
    Ok(())
}

/// Shards of the stack, and web server workers: one per hart, at most
/// this many.
const MAX_SHARDS: u64 = 4;

/// Shard `k` and its web server worker stay on hart `k`, where they share
/// caches and never wait for a busy hart to give them up; the driver
/// runs wherever there is room. With one hart there is nothing to pin.
fn home(k: usize) -> Option<u64> {
    (b().harts > 1).then_some(k as u64)
}

/// The network's supervised children (web server design, step 5): the
/// card's driver and one web server worker per shard.
const NET: usize = 0;
const WEB: usize = 1;

/// Point shard `k`'s badge-preserving proxy at a new shard actor.
fn shard_proxy_retarget(k: usize, shard: CapSlot) {
    let p = b().net_proxy[k];
    if p == NO_CAP {
        return;
    }
    let target = only(shard, rights::SEND | rights::GRANT);
    if target == NO_CAP {
        return;
    }
    let mut m = Message::new(tag!("retarget"));
    m.caps[0] = target;
    let _ = rt::send(p, NO_CAP, &m);
    let _ = rt::drop_cap(target);
}

/// Attach a fresh frame ring between driver `driver` and shard `k` in `dom`.
async fn attach_pair(driver: CapSlot, k: usize, shard: CapSlot, dom: CapSlot) -> Result<(), Error> {
    let mut m = Message::with(tag!("attach"), [0, k as u64, b().steer_key]);
    m.caps = [client(shard, 7), only(driver, rights::SEND)];
    rt::send(driver, NO_CAP, &m)?;
    let (buf, _) = Memory(MEMORY).alloc_buf(dom, sockring::PAGES as u64).await?;
    let (buf, copy) = Memory(MEMORY).share(buf, rights::WRITE).await?;
    grant(shard, tag!("fring_attach"), 0, [buf, client(driver, 8)])?;
    grant(driver, tag!("ring_attach"), k as u64, [copy, NO_CAP])?;
    Ok(())
}

/// The network card's driver, the stack's shards on top, the echo service
/// on shard 0 and a web server worker on every shard. The driver, workers,
/// shards and echo service each have a supervisor of their own.
async fn start_net() -> Result<(), Error> {
    let shards = b().harts.min(MAX_SHARDS);
    b().shards = shards;
    b().net_mmio = net_slots().0;
    let names = b().names.ok_or(Error::BadCap)?;
    // One badge-preserving proxy per shard: clients get capabilities to
    // it, and retargeting it after a shard restart keeps them working.
    for k in 0..shards as usize {
        let state = unsafe { core::ptr::addr_of_mut!(SHARD_PROXIES[k]) as u64 };
        let p = Spawn(SPAWN).actor(ROOT_DOMAIN, shard_proxy_main as *const () as u64, state).await?;
        b().net_proxy[k] = p;
    }
    netsup().configure(SPAWN, names.register, INTENSITY, PERIOD_S * b().timebase);
    shardsup().configure(SPAWN, NO_CAP, INTENSITY, PERIOD_S * b().timebase);
    ecosup().configure(SPAWN, NO_CAP, INTENSITY, PERIOD_S * b().timebase);
    inetsup().configure(SPAWN, NO_CAP, INTENSITY, PERIOD_S * b().timebase);
    rt::supervisor::start(netsup, NET, start_net_child).await?;
    // Each shard is the stack's program in a domain of its own. The stack
    // and the echo service keep up to their listener credit of messages
    // with payloads queued at each other: more than the default 1 MiB of
    // kernel memory.
    for k in 0..shards as usize {
        rt::supervisor::start(shardsup, k, start_net_shard).await?;
    }
    // The echo service passes its own capability to the stack as the
    // listener, so that one keeps GRANT. Wait until it listens, so nothing
    // it prints mixes with the shell's first prompt.
    rt::supervisor::start(ecosup, 0, start_echod_child).await?;
    // Traditional small services on shard 0: discard (9), daytime (13),
    // qotd (17), chargen (19), time (37) and finger (79).
    rt::supervisor::start(inetsup, 0, start_inetd_child).await?;
    // A statistics-only capability (SSH design, step 2), as remote
    // sessions will get: it may ask, not change.
    let stats = stats_client(0, 14);
    let refused = matches!(call(stats, &Message::with(tag!("lossy"), [0])).await, Err(Error::BadCap));
    let answers = call(stats, &Message::new(tag!("stats"))).await.is_ok_and(|d| d.tag == tag!("netstats"));
    let _ = rt::drop_cap(stats);
    println!("root: a STATS capability to the stack is refused #lossy: {}, answers #stats: {}", refused, answers);
    for k in 0..shards as usize {
        rt::supervisor::start(netsup, WEB + k, start_net_child).await?;
    }
    Ok(())
}

async fn start_net_child(i: usize) -> Result<Child, Error> {
    match i {
        NET => start_driver().await,
        _ => start_web(i - WEB).await,
    }
}

/// One stack shard in a fresh domain, attached to the running driver.
async fn start_net_shard(k: usize) -> Result<Child, Error> {
    let (dom, s) = load_program_on("tcpip", NET_KMEM, NET_SLICE_MS, home(k)).await?;
    let up = async {
        let driver = netsup().actor(NET);
        if driver == NO_CAP {
            return Err(Error::Dead);
        }
        attach_pair(driver, k, s, dom).await?;
        let mut m = Message::with(tag!("start"), [b().timebase, b().mac, k as u64]);
        m.caps = [client(driver, 8), only(TIMER, rights::SEND)];
        rt::send(s, NO_CAP, &m)?;
        // The shard's own capability, unbadged, to mint connection
        // capabilities from; without KILL. And the spawn actor, so it can
        // watch connection holders and reset their connections when they die.
        let mut m = Message::new(tag!("grant"));
        m.caps[0] = only(s, rights::SEND | rights::GRANT);
        m.caps[1] = only(SPAWN, rights::SEND);
        call(s, &m).await?;
        b().stack_dom[k] = dom;
        b().net_shards[k] = s;
        shard_proxy_retarget(k, s);
        Ok(())
    };
    match up.await {
        Ok(()) => Ok(Child { actor: s, domain: dom, publish: NO_CAP }),
        Err(e) => Err(abandon(dom, s, e)),
    }
}

/// The echo service on shard 0; root gives it a fresh stack capability each
/// start, so restarting it re-registers port 7 and UDP 7 after a shard
/// restart.
async fn start_echod_child(_: usize) -> Result<Child, Error> {
    let (dom, echod) = load_program_with("echod", NET_KMEM, 0).await?;
    let up = async {
        let mut m = Message::new(tag!("start"));
        m.caps = [net_client(0, 9), only(echod, rights::SEND | rights::GRANT)];
        call(echod, &m).await?;
        Ok(())
    };
    match up.await {
        Ok(()) => Ok(Child { actor: echod, domain: dom, publish: NO_CAP }),
        Err(e) => Err(abandon(dom, echod, e)),
    }
}

/// The traditional small services on shard 0: discard (9), daytime (13),
/// quote of the day (17), chargen (19), time (37) and finger (79). Root
/// gives it a fresh stack capability and the wall-clock epoch each start.
async fn start_inetd_child(_: usize) -> Result<Child, Error> {
    let (dom, inetd) = load_program_with("inetd", NET_KMEM, 0).await?;
    let up = async {
        let mut m = Message::with(tag!("start"), [b().timebase, crate::wall::epoch_ns()]);
        m.caps = [net_client(0, 10), only(inetd, rights::SEND | rights::GRANT)];
        call(inetd, &m).await?;
        Ok(())
    };
    match up.await {
        Ok(()) => Ok(Child { actor: inetd, domain: dom, publish: NO_CAP }),
        Err(e) => Err(abandon(dom, inetd, e)),
    }
}

/// The network card's driver in a fresh domain, with a fresh frame ring
/// to every existing shard (`sockring::frame`): a buffer the shard's domain
/// pays for, with one capability for each side. On a restart the shard
/// drops its old ring for the new one; frames in flight are lost and TCP
/// sends them again. The new driver resets the card before it uses it, so
/// the card no longer writes into the old domain's pages when they go.
async fn start_driver() -> Result<Child, Error> {
    let (dom, net) = load_program_with("net", 0, NET_SLICE_MS).await?;
    let up = async {
        let mmio = core::mem::replace(&mut b().net_mmio, NO_CAP);
        // The register capability comes back, for the next restart.
        b().net_mmio = Memory(MEMORY).map_mmio(dom, NET_VA, mmio).await?;
        grant(net, tag!("start"), NET_VA, [only(MEMORY, rights::SEND), only(dom, rights::MAP | rights::GRANT)])?;
        grant(net, tag!("grant"), 0, [only(DMA, rights::GRANT), only(net_slots().1, rights::SEND)])?;
        if b().steer_key == 0 {
            b().steer_key = rt::time() ^ 0x5bd1_e995_0000_0001;
        }
        let d = call(net, &Message::new(tag!("init"))).await?;
        b().mac = d.data[0];
        // Frames that arrived before the driver's interrupt was subscribed
        // raised no interrupt: let it look once.
        grant(net, tag!("poll"), 0, [NO_CAP, NO_CAP])?;
        for k in 0..b().shards as usize {
            let s = b().net_shards[k];
            if s != NO_CAP {
                attach_pair(net, k, s, b().stack_dom[k]).await?;
            }
        }
        Ok(NO_CAP)
    };
    match up.await {
        Ok(publish) => Ok(Child { actor: net, domain: dom, publish }),
        Err(e) => Err(abandon(dom, net, e)),
    }
}

/// Web server worker `k` (direction 9b) in a domain of its own on hart
/// `k`, talking to shard `k` through a socket ring it allocates itself, so
/// it gets the memory actor and its own domain with MAP. It reads its
/// files from the file system, found by name. Without a disk it serves
/// only `/stats`. A worker that went down left a ring behind: the shard
/// first resets that ring's connections and forgets it.
async fn start_web(k: usize) -> Result<Child, Error> {
    let s = b().net_shards[k];
    if s == NO_CAP {
        return Err(Error::Dead);
    }
    call(s, &Message::with(tag!("ring_detach"), [80])).await?;
    let (dom, httpd) = load_program_on("httpd", 0, NET_SLICE_MS, home(k)).await?;
    let up = async {
        grant(httpd, tag!("start"), 0, [only(MEMORY, rights::SEND), only(dom, rights::MAP | rights::GRANT)])?;
        grant(httpd, tag!("grant"), 0, [client(s, 12), only(httpd, rights::SEND | rights::GRANT)])?;
        let names = b().names.map(|n| n.client()).transpose()?.unwrap_or(NO_CAP);
        grant(httpd, tag!("names"), 0, [names, NO_CAP])?;
        call(httpd, &Message::new(tag!("init"))).await?;
        b().web[k] = httpd;
        // The shell's `push` finds the worker by name.
        rt::mint(httpd, CLIENT | 6, rights::SEND | rights::GRANT)
    };
    match up.await {
        Ok(publish) => Ok(Child { actor: httpd, domain: dom, publish }),
        Err(e) => Err(abandon(dom, httpd, e)),
    }
}

/// Start the console driver and give it the UART line and the subscriber
/// capability. The subscriber goes through the shell's caretaker, so the
/// same capability reaches a restarted shell.
fn start_console_driver(console: CapSlot) -> Result<(), &'static str> {
    let sub = rt::mint(unsafe { SHELL_FORWARD }, 0, rights::SEND).map_err(|_| "shell subscriber")?;
    grant(console, tag!("start"), UART_VA, [only(UART_LINE, rights::SEND), sub]).map_err(|_| "start console")
}

/// Give `shell` in `shell_dom` all its named capabilities.
fn grant_shell(shell: CapSlot, shell_dom: CapSlot) -> Result<(), &'static str> {
    // Every client gets a badged SEND-only capability: it can neither copy
    // it, re-badge it, nor kill the actor behind it. Capabilities a
    // program passes along as arguments (domains, its own) keep GRANT.
    // The shell holds its own domain for spawning only, so it can neither
    // map memory nor raise its own budget.
    // The shell finds its capabilities by name (rt::names), so the order
    // of these grants does not matter.
    grant(shell, tag!("start"), b().timebase, [NO_CAP, NO_CAP]).map_err(|_| "start shell")?;
    named(shell, [(tag!("console"), console_client()), (tag!("report"), only(REPORT, rights::SEND))])?;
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
        // `ping`, `netstat` and `netloss` go to the stack; `netstat` and
        // `netloss` to every shard.
        let c = |k: usize| if b().net_proxy[k] == NO_CAP { NO_CAP } else { net_client(k, 5) };
        named(shell, [(tag!("net"), net_client(0, 5)), (tag!("net1"), c(1))])?;
        named(shell, [(tag!("net2"), c(2)), (tag!("net3"), c(3))])?;
        // `push` goes to every web server worker.
        let w = b().web;
        let c = |k: usize| if w[k] == NO_CAP { NO_CAP } else { client(w[k], 6) };
        named(shell, [(tag!("web"), c(0)), (tag!("web1"), c(1))])?;
        named(shell, [(tag!("web2"), c(2)), (tag!("web3"), c(3))])?;
    }
    Ok(())
}

/// Connect the console driver and the shell, give the shell its
/// capabilities, and put both under their supervisor.
fn wire(console: CapSlot, console_dom: CapSlot, shell: CapSlot, shell_dom: CapSlot) -> Result<(), &'static str> {
    grant_shell(shell, shell_dom)?;
    start_console_driver(console)?;
    b().shell = shell;
    csup().configure(SPAWN, NO_CAP, INTENSITY, PERIOD_S * b().timebase);
    csup().adopt(CONSOLE, Child { actor: console, domain: console_dom, publish: NO_CAP }).map_err(|_| "adopt console")?;
    csup().adopt(SHELL, Child { actor: shell, domain: shell_dom, publish: NO_CAP }).map_err(|_| "adopt shell")?;
    println!("root: console driver and shell wired up");
    // Last, so the log lines above do not mix with the shell's first prompt.
    ready(shell).map_err(|_| "ready")?;
    b().booted = true;
    Ok(())
}

async fn start_console_child(_: usize) -> Result<Child, Error> {
    let (dom, console) = load_program("console").await?;
    let up = async {
        let mmio = core::mem::replace(&mut b().uart_mmio, NO_CAP);
        // The register capability comes back, for the next restart.
        b().uart_mmio = Memory(MEMORY).map_mmio(dom, UART_VA, mmio).await?;
        let target = only(console, rights::SEND | rights::GRANT);
        if target == NO_CAP {
            return Err(Error::BadCap);
        }
        rt::caretaker::retarget(unsafe { CONSOLE_REVOKE }, target, NO_CAP)?;
        let _ = rt::drop_cap(target);
        start_console_driver(console).map_err(|_| Error::BadCap)?;
        Ok(())
    };
    match up.await {
        Ok(()) => Ok(Child { actor: console, domain: dom, publish: NO_CAP }),
        Err(e) => Err(abandon(dom, console, e)),
    }
}

async fn start_shell_child(_: usize) -> Result<Child, Error> {
    let (dom, shell) = load_program("shell").await?;
    let up = async {
        grant_shell(shell, dom).map_err(|_| Error::BadCap)?;
        let target = only(shell, rights::SEND | rights::GRANT);
        if target == NO_CAP {
            return Err(Error::BadCap);
        }
        rt::caretaker::retarget(unsafe { SHELL_REVOKE }, target, NO_CAP)?;
        let _ = rt::drop_cap(target);
        b().shell = shell;
        ready(shell)?;
        Ok(())
    };
    match up.await {
        Ok(()) => Ok(Child { actor: shell, domain: dom, publish: NO_CAP }),
        Err(e) => Err(abandon(dom, shell, e)),
    }
}

async fn start_cs_child(i: usize) -> Result<Child, Error> {
    if i == CONSOLE {
        start_console_child(i).await
    } else {
        start_shell_child(i).await
    }
}

async fn restart_cs(i: usize) {
    let r = rt::supervisor::start(csup, i, start_cs_child).await;
    restarted(2, i, r, csup().label(i), csup().restarts(i));
}

/// Make a running supervised child fault and wait until its supervisor has
/// brought a replacement up.
async fn restart_running<const N: usize>(sup: fn() -> &'static mut Supervisor<N>, i: usize) {
    let before = sup().restarts(i);
    let actor = sup().actor(i);
    if actor == NO_CAP || sup().gave_up() {
        return;
    }
    if rt::send(actor, NO_CAP, &Message::new(tag!("crash"))).is_err() {
        return;
    }
    for _ in 0..500 {
        if sup().restarts(i) > before && sup().up(i) {
            return;
        }
        crate::sessions::sleep_ms(20).await;
    }
}

/// After shard `k` is back: restart the built-in peers that lost their
/// state with the old shard. A web worker is bound to its shard's socket
/// ring; the echo service and remote shell servers listen on shard 0, and
/// root's links re-listen and mark their existing links lost.
async fn after_shard_restart(k: usize) {
    restart_running(netsup, WEB + k).await;
    if k == 0 {
        restart_running(ecosup, 0).await;
        restart_running(inetsup, 0).await;
        restart_running(srvsup, TELNETD).await;
        restart_running(srvsup, SSHD).await;
        crate::link::shard_restarted();
    }
}

async fn restart_shard(i: usize) {
    let r = rt::supervisor::start(shardsup, i, start_net_shard).await;
    if r.is_ok() {
        after_shard_restart(i).await;
    }
    restarted(3, i, r, shardsup().label(i), shardsup().restarts(i));
}

async fn restart_echo(i: usize) {
    let r = rt::supervisor::start(ecosup, i, start_echod_child).await;
    restarted(4, i, r, ecosup().label(i), ecosup().restarts(i));
}

async fn restart_inetd(i: usize) {
    let r = rt::supervisor::start(inetsup, i, start_inetd_child).await;
    restarted(5, i, r, inetsup().label(i), inetsup().restarts(i));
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
    // Before the GUI test, which may wait on the link (`demo=rwindow`).
    if b().link != 0 && b().net {
        crate::link::start(b().link);
    }
    if b().gpu {
        // A GUI demo's test, or the terminal when the screen is shown.
        crate::gui::test().await;
    }
    if b().checkpoint_test {
        crate::checkpoint::test().await;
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
    if label == "ssh" {
        // SSH design, step 7: kill the domain of the oldest SSH
        // connection's actor (a parser fault, as far as sshd can tell).
        // sshd answers the asker: `#killed(connection)` or `#failed`.
        let actor = srvsup().actor(SSHD);
        if actor == NO_CAP || rt::send(actor, d.reply, &Message::new(tag!("kill_conn"))).is_err() {
            refuse(b"sshd is not running");
        }
        return;
    }
    let found = match sup().index(label).filter(|_| b().disk) {
        Some(i) => Some((0, i)),
        None => netsup().index(label).filter(|_| b().net).map(|i| (1, i)),
    }
    .or_else(|| csup().index(label).map(|i| (2, i)))
    .or_else(|| shardsup().index(label).filter(|_| b().net).map(|i| (3, i)))
    .or_else(|| ecosup().index(label).filter(|_| b().net).map(|i| (4, i)))
    .or_else(|| inetsup().index(label).filter(|_| b().net).map(|i| (5, i)));
    let Some((which, i)) = found else {
        return refuse(b"no such service (try blk, fs, console, shell, net, web, web1..web3, tcpip, tcpip1..tcpip3, echod, inetd, ssh)");
    };
    if b().crash.is_some() {
        return refuse(b"busy");
    }
    let (actor, gave_up) = match which {
        0 => (sup().actor(i), sup().gave_up()),
        1 => (netsup().actor(i), netsup().gave_up()),
        2 => (csup().actor(i), csup().gave_up()),
        3 => (shardsup().actor(i), shardsup().gave_up()),
        4 => (ecosup().actor(i), ecosup().gave_up()),
        _ => (inetsup().actor(i), inetsup().gave_up()),
    };
    if actor == NO_CAP || gave_up {
        return refuse(b"it is not running");
    }
    let Ok(k) = rt::keep(d.reply) else { return };
    // Through our unbadged capability: only the supervisor can do this.
    if rt::send(actor, NO_CAP, &Message::new(tag!("crash"))).is_err() {
        let _ = rt::send_buf(k, NO_CAP, &Message::new(tag!("failed")), b"it is not running");
        return;
    }
    b().crash = Some((which, i, k));
}

pub fn handle(d: &'static Delivery) {
    if exec().deliver(d) || crate::link::deliver(d) {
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
        b.telnet_off = d.data[2] & 64 != 0;
        b.gpu = d.data[2] & rt::abi::boot::GPU != 0;
        b.inputs = (d.data[2] >> rt::abi::boot::INPUT_SHIFT) & 3;
        b.gui_test = d.data[2] & rt::abi::boot::GUI_TESTS;
        b.checkpoint_test = d.data[2] & rt::abi::boot::CHECKPOINT_TEST != 0;
        b.rtc = d.data[2] & rt::abi::boot::RTC != 0;
        b.keymap = (d.data[2] >> rt::abi::boot::KEYMAP_SHIFT) & 3;
        let s = d.data[2] >> rt::abi::boot::SCREEN_SHIFT;
        b.screen = (s & 0xfff, s >> 12 & 0xfff);
        b.harts = d.data[3].max(1);
        b.link = d.data[4];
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
            if let Some((_, _, k)) = b.crash.take() {
                let _ = rt::send_buf(k, NO_CAP, &Message::new(tag!("failed")), b"restarted too often: the supervisor gave up");
            }
            return;
        }
        Event::None => {}
    }
    if crate::gui::handle_sup(d) {
        return;
    }
    match csup().handle(d) {
        Event::Restart(i, why) => {
            println!("root: {} went down ({}), restarting it", csup().label(i), down::name(why));
            if exec().spawn(restart_cs(i)).is_err() {
                println!("root: no room to restart {}", csup().label(i));
            }
            return;
        }
        Event::GaveUp(i, why) => {
            println!("root: {} went down ({}) too often: giving up on it", csup().label(i), down::name(why));
            return;
        }
        Event::None => {}
    }
    match shardsup().handle(d) {
        Event::Restart(i, why) => {
            println!("root: {} went down ({}), restarting it", shardsup().label(i), down::name(why));
            if exec().spawn(restart_shard(i)).is_err() {
                println!("root: no room to restart {}", shardsup().label(i));
            }
            return;
        }
        Event::GaveUp(i, why) => {
            println!("root: {} went down ({}) too often: giving up on it", shardsup().label(i), down::name(why));
            if let Some((_, _, k)) = b.crash.take() {
                let _ = rt::send_buf(k, NO_CAP, &Message::new(tag!("failed")), b"restarted too often: the supervisor gave up");
            }
            return;
        }
        Event::None => {}
    }
    match ecosup().handle(d) {
        Event::Restart(i, why) => {
            println!("root: {} went down ({}), restarting it", ecosup().label(i), down::name(why));
            if exec().spawn(restart_echo(i)).is_err() {
                println!("root: no room to restart {}", ecosup().label(i));
            }
            return;
        }
        Event::GaveUp(i, why) => {
            println!("root: {} went down ({}) too often: giving up on it", ecosup().label(i), down::name(why));
            if let Some((_, _, k)) = b.crash.take() {
                let _ = rt::send_buf(k, NO_CAP, &Message::new(tag!("failed")), b"restarted too often: the supervisor gave up");
            }
            return;
        }
        Event::None => {}
    }
    match inetsup().handle(d) {
        Event::Restart(i, why) => {
            println!("root: {} went down ({}), restarting it", inetsup().label(i), down::name(why));
            if exec().spawn(restart_inetd(i)).is_err() {
                println!("root: no room to restart {}", inetsup().label(i));
            }
            return;
        }
        Event::GaveUp(i, why) => {
            println!("root: {} went down ({}) too often: giving up on it", inetsup().label(i), down::name(why));
            if let Some((_, _, k)) = b.crash.take() {
                let _ = rt::send_buf(k, NO_CAP, &Message::new(tag!("failed")), b"restarted too often: the supervisor gave up");
            }
            return;
        }
        Event::None => {}
    }
    match netsup().handle(d) {
        Event::Restart(i, why) => {
            println!("root: {} went down ({}), restarting it", netsup().label(i), down::name(why));
            if exec().spawn(restart_net(i)).is_err() {
                println!("root: no room to restart {}", netsup().label(i));
            }
            return;
        }
        Event::GaveUp(i, why) => {
            println!("root: {} went down ({}) too often: giving up on the network", netsup().label(i), down::name(why));
            if let Some((_, _, k)) = b.crash.take() {
                let _ = rt::send_buf(k, NO_CAP, &Message::new(tag!("failed")), b"restarted too often: the supervisor gave up");
            }
            return;
        }
        Event::None => {}
    }
    match srvsup().handle(d) {
        Event::Restart(i, why) => {
            println!("root: {} went down ({}), restarting it", srvsup().label(i), down::name(why));
            if exec().spawn(restart_server(i)).is_err() {
                println!("root: no room to restart {}", srvsup().label(i));
            }
            return;
        }
        Event::GaveUp(i, why) => {
            println!("root: {} went down ({}) too often: giving up on it", srvsup().label(i), down::name(why));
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
    if d.tag == tag!("load") && d.is_request() {
        return load_for(d);
    }
    if d.tag == tag!("shell") && d.is_request() && (d.badge == ROOT_SHELLS || d.badge == ROOT_GUEST_SHELLS) {
        return crate::gui::shell_for(d);
    }
    if crate::users::deliver(d) {
        return;
    }
    crate::run::handle(d)
}

/// Root's own capability to the file system, if there is a disk.
pub fn disk_fs() -> CapSlot {
    if b().disk {
        sup().actor(FS)
    } else {
        NO_CAP
    }
}
