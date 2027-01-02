//! Running programs from the disk (milestone 7).
//!
//! The shell sends `#run` with a command line as payload (a file name and
//! the program's arguments) and a continuation.
//! The root actor runs one task for it on its executor:
//!
//! 1. opens and reads the file through the typed file-system client into
//!    its load buffer (the block driver answers each read here). A name
//!    `HOST:FILE` is on the linked instance `HOST`'s disk: root looks up
//!    `fs@HOST`, the bridge's proxy for that instance's file system
//!    (`link.rs`), and reads through it instead, over the link;
//! 2. loads the ELF into a fresh domain like the boot loader does
//!    ([`crate::boot::load_elf`]);
//! 3. sends the program `#start` ([`rt::program`]) with the console
//!    driver in caps[0], the timebase, the arguments, and the shell's
//!    continuation as its continuation, so the program answers the shell
//!    itself (`#exited`, or `#broken` if it dies first).
//!
//! `#run` may carry two capabilities (SSH design, step 1): caps[0] the
//! console to give the program instead of the serial console, caps[1] a
//! domain with SPAWN to create the program's domain under, so that the
//! program dies with its caller's domain.
//!
//! Failures answer the shell with `#failed` and a reason as payload. One
//! `#run` at a time; another while one is in progress fails with "busy".
//! A desktop shell's `#run` (badge `ROOT_DESKTOP`, the terminal
//! window's shell) also gives the program a display before `#start`
//! (`gui::setup_app`, the clock app). A peer's `#run` from its desktop
//! shell carries the peer's display in caps[1] instead of a domain; the
//! program gets it, with our memory actor, before `#start`
//! (`gui::give_display`, remote windows).
//!
//! `#revoke` (and `#crash`, in `boot.rs`) answer `#failed("not
//! permitted")` unless they come through an admin client badge.

use rt::fs::{Fs, FsError};
use rt::protocols::manifest::{self, Manifest};
use rt::domain::DomainOpts;
use rt::program::{Args, Request as Program};
use rt::abi::{tag, CapSlot, Delivery, Message, NO_CAP};
use rt::println;

/// Where programs are read to before they are loaded: 160 KiB in the root
/// domain, allocated at boot. Above the buffer region
/// (`abi::layout::BUF_BASE`): a buffer capability passing through the root
/// domain is mapped there and unmapped when it leaves.
pub const BUF_VA: u64 = 0x38_0000_0000;
pub const BUF_PAGES: u64 = 40;
const BUF_LEN: u64 = BUF_PAGES * 4096;

/// A `#run` is in progress.
static mut RUNNING: bool = false;

/// The arguments of the `#run` in progress (kept out of its task, which
/// must fit an executor slot).
static mut ARGS: Option<Args> = None;

/// The longest file name `#run` takes: `HOST:` (up to 16 bytes and the
/// colon) and the name.
const NAME_MAX: usize = 40;

/// The file name of the `#run` in progress, and its length.
static mut NAME: ([u8; NAME_MAX], usize) = ([0; NAME_MAX], 0);

/// For a peer's `#run`, its link's slot.
static mut REMOTE: Option<usize> = None;

/// The `#run` came from a desktop shell (the terminal window).
static mut DESKTOP: bool = false;

/// For a peer's `#run` from its desktop shell, the peer's display
/// (remote windows), which the program gets before `#start`.
static mut PEER_DISPLAY: CapSlot = NO_CAP;

fn failed(k: CapSlot, why: &str) {
    let _ = rt::send_buf(k, NO_CAP, &Message::new(tag!("failed")), why.as_bytes());
}

pub fn handle(d: &Delivery) {
    match d.tag {
        t if t == tag!("revoke") && !crate::boot::admin(d.badge) => failed(d.reply, "not permitted"),
        t if t == tag!("revoke") => {
            // Direction 10: revoke the shell's file system capability. The
            // asker's continuation goes along, so it hears `#ok` once the
            // caretaker is dead.
            let revoker = unsafe { (*core::ptr::addr_of_mut!(crate::boot::SHELL_FS)).take() }.map(|r| r.revoke);
            match revoker {
                Some(rv) => {
                    println!("root: revoking the shell's file system capability");
                    if rt::caretaker::revoke(rv, d.reply).is_err() {
                        failed(d.reply, "caretaker gone");
                    }
                    let _ = rt::drop_cap(rv);
                }
                None => failed(d.reply, "nothing to revoke"),
            }
        }
        t if t == tag!("run") => start(d, None),
        _ => {}
    }
}

/// `#run` from a client of ours, or (`remote`, the link's slot) from a
/// linked instance's peer through the runner capability root offered
/// it (`link.rs`). A peer's program is created under that link's guest
/// domain and gets the console the peer sent (caps[0]) and nothing of
/// ours; names in its command line are resolved here, so `HOST:FILE` is
/// read through our own `fs@HOST`.
pub fn start(d: &Delivery, remote: Option<usize>) {
    let running = unsafe { &mut *core::ptr::addr_of_mut!(RUNNING) };
    if *running {
        return failed(d.reply, "busy");
    }
    // SAFETY: the payload belongs to this delivery.
    let line = unsafe { d.payload() };
    let (n, args) = match line.iter().position(|&c| c == b' ') {
        Some(i) => (&line[..i], Args::new(line[i + 1..].trim_ascii())),
        None => (line, Args::new(&[])),
    };
    if n.len() > NAME_MAX || n.is_empty() {
        return failed(d.reply, "no such file");
    }
    if remote.is_some() && d.caps[0] == NO_CAP {
        return failed(d.reply, "a program from another instance needs a console");
    }
    if remote.is_some_and(crate::relay::busy) {
        return failed(d.reply, "busy: one program at a time for each linked instance");
    }
    let Ok(cont) = rt::keep(d.reply) else { return };
    // SAFETY: only one `#run` at a time (`RUNNING`).
    unsafe {
        let name = &mut *core::ptr::addr_of_mut!(NAME);
        name.0[..n.len()].copy_from_slice(n);
        name.1 = n.len();
        *core::ptr::addr_of_mut!(ARGS) = Some(args);
        *core::ptr::addr_of_mut!(REMOTE) = remote;
        // The clock app: a desktop shell's programs get a display.
        *core::ptr::addr_of_mut!(DESKTOP) = remote.is_none() && d.badge == crate::boot::ROOT_DESKTOP;
    }
    let keep = |c: CapSlot| if c != NO_CAP { rt::keep(c).unwrap_or(NO_CAP) } else { NO_CAP };
    // A peer's domain capability would mean nothing here; from a peer,
    // caps[1] is its display instead (remote windows).
    let (given, parent) = (keep(d.caps[0]), if remote.is_some() { NO_CAP } else { keep(d.caps[1]) });
    unsafe { *core::ptr::addr_of_mut!(PEER_DISPLAY) = if remote.is_some() { keep(d.caps[1]) } else { NO_CAP } };
    *running = true;
    let fs = Fs(crate::boot::disk_fs());
    let ns = crate::users::session_fs(d.badge).map(Fs).unwrap_or(fs);
    let console = crate::boot::b().console;
    if crate::boot::exec().spawn(run(fs, ns, cont, given, parent, console)).is_err() {
        *running = false;
        failed(cont, "busy");
        let display = unsafe { core::mem::replace(&mut *core::ptr::addr_of_mut!(PEER_DISPLAY), NO_CAP) };
        for c in [given, parent, display] {
            if c != NO_CAP {
                let _ = rt::drop_cap(c);
            }
        }
    }
}

/// The file system `name` is on, and the name without its `HOST:`: ours,
/// or a linked instance's from the name server (`fs@HOST`), which the
/// caller drops after use.
async fn locate(fs: Fs, name: &[u8]) -> Result<(Fs, &[u8], bool), &'static str> {
    let Some(i) = name.iter().position(|&c| c == b':') else { return Ok((fs, name, false)) };
    let (host, rest) = (&name[..i], &name[i + 1..]);
    if host.is_empty() || host.len() > 16 || rest.is_empty() {
        return Err("not HOST:NAME");
    }
    let names = crate::boot::b().names().ok_or("no name server")?;
    let mut label = [0u8; 19];
    let label = crate::link::fs_label(host, &mut label);
    match rt::nameserver::lookup(names.lookup, rt::abi::tag_of(label), false).await {
        Ok(c) => Ok((Fs(c), rest, true)),
        Err(_) => Err("no link to that instance"),
    }
}

/// One `#run`: read `NAME`, load it, start it with the caller's
/// continuation `cont`.
async fn run(fs: Fs, ns: Fs, cont: CapSlot, mut given: CapSlot, parent: CapSlot, _console: CapSlot) {
    let mut cont = cont;
    // SAFETY: set by `handle` for this run, which is the only one.
    let (buf, len) = unsafe { &*core::ptr::addr_of!(NAME) };
    let name = &buf[..*len];
    let label = core::str::from_utf8(name).unwrap_or("?");
    // SAFETY: as above.
    let remote = unsafe { *core::ptr::addr_of!(REMOTE) };
    if let Some(i) = remote {
        println!("root: run {} for {}, a linked instance", label, crate::link::peer_name(i));
    }
    println!("root: run {}: reading it from {}", label, if name.contains(&b':') { "a linked instance's disk" } else { "disk" });
    let r = async {
        let (from, file, linked) = locate(fs, name).await?;
        let size = read(from, file).await;
        if linked {
            let _ = rt::drop_cap(from.0);
        }
        let size = size?;
        let elf = unsafe { core::slice::from_raw_parts(BUF_VA as *const u8, size as usize) };
        // What it may have: its manifest, read before it is loaded.
        let grants = Grants::of(elf).ok_or("its manifest asks for something unknown")?;
        grants.log(label);
        let parent = match remote {
            // Under the link's guest domain, so that it ends with the link.
            Some(i) => crate::link::guest(i).await.ok_or("the link is gone")?,
            None => parent,
        };
        let mut opts = DomainOpts { parent: Some(parent), ..Default::default() };
        if let Some(i) = remote {
            // A peer's program has its peer's budgets from the `peers`
            // policy, with the link's relay as its banker (`relay.rs`).
            let banker = crate::relay::banker(i).await?;
            let (cpu_ms, pages, kmem) = crate::link::peer_budgets(i);
            opts = DomainOpts { cpu_ms, pages, kmem, banker: Some(banker), ..opts };
        }
        let (dom, actor) = crate::boot::load_elf_with(elf, label, opts).await.map_err(|_| "could not load it")?;
        // SAFETY: set by `handle` for this run, which is the only one.
        let args = unsafe { (*core::ptr::addr_of!(ARGS)).as_ref() }.copied().unwrap_or(Args::empty());
        // SAFETY: set by `handle` for this run, which is the only one.
        let display = unsafe { core::mem::replace(&mut *core::ptr::addr_of_mut!(PEER_DISPLAY), NO_CAP) };
        if display != NO_CAP && grants.window && crate::gui::give_display(actor, dom, display, grants).is_err() {
            let _ = rt::drop_cap(actor);
            let _ = rt::drop_cap(dom);
            return Err("no display for it");
        }
        if display != NO_CAP && !grants.window {
            let _ = rt::drop_cap(display);
        }
        // What it gets of the GUI part of its manifest (window, shells,
        // observe): a peer's display, or ours from a desktop shell.
        let gui = (display != NO_CAP && grants.window) || (remote.is_none() && unsafe { *core::ptr::addr_of!(DESKTOP) } && crate::gui::has_compositor());
        // For the system monitor: what it was granted.
        grants.record(dom, gui);
        // What else its manifest asks for: workers, the timer, directories.
        if let Err(why) = grants.give(actor, dom, label, ns).await {
            let _ = rt::drop_cap(actor);
            let _ = rt::drop_cap(dom);
            return Err(why);
        }
        if let Some(i) = remote {
            // The relay takes the peer's console, its continuation and the
            // domain, and starts the program (`relay.rs`).
            let peer = crate::link::peer_name(i).as_bytes();
            let r = crate::relay::begin(i, peer, actor, dom, given, cont, crate::boot::b().timebase, args);
            let _ = rt::drop_cap(actor);
            (given, cont) = (NO_CAP, NO_CAP);
            if r.is_ok() {
                println!("root: run {}: {} bytes read, started for {}", label, size, crate::link::peer_name(i));
            }
            return r.map_err(|_| "");
        }
        // The clock app: a desktop shell's programs get a display first.
        if unsafe { *core::ptr::addr_of!(DESKTOP) } {
            if crate::gui::setup_app(actor, dom, label, grants).await.is_err() {
                let _ = rt::drop_cap(actor);
                let _ = rt::drop_cap(dom);
                return Err("no display for it");
            }
        }
        // A SEND-only console capability of its own (it moves), or the
        // console the caller gave (taken over by the send). The console
        // capability is a caretaker forward, so it survives restarts.
        let console = if given != NO_CAP { given } else { crate::boot::console_client() };
        let start = Program::Start { console, timebase: crate::boot::b().timebase, args: args.as_str().as_bytes() }.encode();
        // The shell's continuation goes to the program.
        let started = rt::send_buf(actor, cont, &start.message, start.payload);
        let _ = rt::drop_cap(actor);
        let _ = rt::drop_cap(dom);
        started.map_err(|_| "start")?;
        println!("root: run {}: {} bytes read, started", label, size);
        Ok(())
    };
    if let Err(why) = r.await {
        // An empty reason: the caller has its answer already.
        if !why.is_empty() {
            println!("root: run {}: {}", label, why);
            failed(cont, why);
        }
    }
    // `parent` is the caller's; a link's guest domain stays with the link.
    // A peer's display that was not handed on goes too.
    let display = unsafe { core::mem::replace(&mut *core::ptr::addr_of_mut!(PEER_DISPLAY), NO_CAP) };
    for c in [given, parent, display] {
        if c != NO_CAP {
            let _ = rt::drop_cap(c);
        }
    }
    unsafe { *core::ptr::addr_of_mut!(RUNNING) = false };
}

/// What a program's manifest (`rt::manifest!`, `protocols::manifest`)
/// lets it have besides its console. Directories are named by path in
/// the load buffer, which no other run touches until this one ends.
#[derive(Clone, Copy, Default)]
pub struct Grants {
    pub workers: bool,
    pub timer: bool,
    pub window: bool,
    pub shells: bool,
    pub observe: bool,
    pub data: bool,
    dirs: [(usize, usize); rt::protocols::manifest::MAX_DIRS],
    /// `service NAME`: the services it gets, by index in
    /// `manifest::SERVICES`.
    services: [Option<usize>; rt::protocols::manifest::MAX_SERVICES],
    /// `listen PORT`.
    pub listen: Option<u16>,
    /// `provide NAME`: the service it provides, by index in
    /// `manifest::PROVIDED`.
    provide: Option<usize>,
}

impl Grants {
    /// The grants for `elf`, from its manifest; `None` if the manifest
    /// asks for something this version does not know, a service
    /// included. No manifest: the console only.
    pub fn of(elf: &[u8]) -> Option<Grants> {
        let m = Manifest::of_elf(elf).ok()?;
        let mut g = Grants { workers: m.workers, timer: m.timer, window: m.window, shells: m.shells, observe: m.observe, data: m.data, ..Default::default() };
        for (k, p) in m.dirs.iter().enumerate() {
            if let Some(p) = p {
                // Where the path lies in `elf` (the load buffer).
                g.dirs[k] = (p.as_ptr() as usize - elf.as_ptr() as usize, p.len());
            }
        }
        for (k, n) in m.services.iter().enumerate() {
            if let Some(n) = n {
                g.services[k] = Some(manifest::SERVICES.iter().position(|s| s == n)?);
            }
        }
        // A port below 1024 or one the system serves is refused like an
        // unknown need.
        g.listen = match m.listen {
            Some(p) if !manifest::listen_allowed(p) => return None,
            p => p,
        };
        if let Some(n) = m.provide {
            g.provide = Some(manifest::PROVIDED.iter().position(|s| *s == n)?);
        }
        Some(g)
    }

    fn dir(&self, k: usize) -> Option<&'static [u8]> {
        let (at, len) = self.dirs[k];
        // SAFETY: the path is in the load buffer, which holds the ELF this
        // came from until the run ends.
        (len > 0).then(|| unsafe { core::slice::from_raw_parts((BUF_VA as usize + at) as *const u8, len) })
    }

    /// The grants as `abi::snapshot::grant` bits; `gui` says whether the
    /// program gets the GUI part (window, shells, observe), which needs a
    /// desktop shell or a peer's display.
    pub fn bits(&self, gui: bool) -> u32 {
        use rt::abi::snapshot::grant as g;
        let mut b = g::RUN;
        for (on, bit) in [(self.workers, g::WORKERS), (self.timer, g::TIMER), (self.data, g::DATA)] {
            if on {
                b |= bit;
            }
        }
        if gui {
            for (on, bit) in [(self.window, g::WINDOW), (self.shells, g::SHELLS), (self.observe, g::OBSERVE)] {
                if on {
                    b |= bit;
                }
            }
        }
        for (name, bit) in [("net", g::NET), ("amqp", g::AMQP)] {
            if self.services.iter().flatten().any(|&s| manifest::SERVICES[s] == name) {
                b |= bit;
            }
        }
        if self.provide.is_some() {
            b |= g::PROVIDE;
        }
        if self.listen.is_some() {
            b |= g::LISTEN;
        }
        let dirs = self.dirs.iter().filter(|d| d.1 > 0).count() as u32;
        b | dirs.min(3) << g::DIRS_SHIFT
    }

    /// Tell the kernel what the program in `dom` was granted (spawn
    /// `#granted`, one-way), for the system monitor.
    pub fn record(&self, dom: CapSlot, gui: bool) {
        let m = rt::domain::SpawnRequest::Granted { grants: self.bits(gui) as u64, domain: dom }.encode();
        let _ = rt::send(crate::boot::SPAWN, NO_CAP, &m.message);
    }

    /// The kernel log line that says what `label` gets.
    pub fn log(&self, label: &str) {
        let mut l = rt::Line::new();
        use core::fmt::Write;
        let _ = write!(l, "root: run {}: grants console", label);
        for (on, name) in [(self.workers, "workers"), (self.timer, "timer"), (self.window, "window"), (self.shells, "shells"), (self.observe, "observe"), (self.data, "data")] {
            if on {
                let _ = write!(l, " {}", name);
            }
        }
        for k in 0..self.dirs.len() {
            if let Some(p) = self.dir(k) {
                let _ = write!(l, " dir {}", core::str::from_utf8(p).unwrap_or("?"));
            }
        }
        for s in self.services.iter().flatten() {
            let _ = write!(l, " service {}", manifest::SERVICES[*s]);
        }
        if let Some(p) = self.listen {
            let _ = write!(l, " listen {}", p);
        }
        if let Some(s) = self.provide {
            let _ = write!(l, " provide {}", manifest::PROVIDED[s]);
        }
        l.flush();
    }

    /// Send `actor` what these grants hold besides the GUI set-up
    /// (`gui::setup`): `Setup::Workers` (the spawn actor through a
    /// capability that may only start, stop and watch actors, its own
    /// domain with SPAWN and GRANT, the number of harts; its actors are
    /// charged to its domain like the program itself), `Setup::Timer`,
    /// its services (`Setup::Service`) and its directories from our disk.
    async fn give(self, actor: CapSlot, dom: CapSlot, label: &str, disk: Fs) -> Result<(), &'static str> {
        use crate::boot::{only, SPAWN};
        use rt::abi::rights;
        use rt::program::Setup;
        if self.workers {
            let spawn = rt::mint(SPAWN, rt::abi::spawn::ACTORS, rights::SEND).map_err(|_| "could not start it")?;
            let domain = only(dom, rights::SPAWN | rights::GRANT);
            let m = Setup::Workers { harts: crate::boot::b().harts, spawn, domain }.encode();
            let sent = rt::send(actor, NO_CAP, &m.message);
            // The domain capability has GRANT, so the program got a copy:
            // drop ours. The spawn capability moved, unless the send failed.
            let _ = rt::drop_cap(domain);
            if sent.is_err() {
                let _ = rt::drop_cap(spawn);
                return Err("could not start it");
            }
        }
        if self.timer {
            // SEND only: it moves.
            let timer = only(crate::boot::TIMER, rights::SEND);
            give_cap(actor, timer, Setup::Timer { timer }.encode().message)?;
        }
        for s in self.services.iter().flatten() {
            give_service(actor, *s).await?;
        }
        if let Some(port) = self.listen {
            give_listen(actor, port)?;
        }
        if let Some(s) = self.provide {
            provide(actor, s);
        }
        if !self.data && self.dirs.iter().all(|d| d.1 == 0) {
            return Ok(());
        }
        if disk.0 == NO_CAP {
            return Err("no disk for its directories");
        }
        if self.data {
            // `data/NAME`, made on its first run.
            let short = label.rsplit(':').next().unwrap_or(label).as_bytes();
            let mut path = [0u8; 5 + NAME_MAX];
            path[..5].copy_from_slice(b"data/");
            let n = short.len().min(NAME_MAX);
            path[5..5 + n].copy_from_slice(&short[..n]);
            let path = &path[..5 + n];
            for p in [&path[..4], path] {
                match disk.mkdir(p).await {
                    Ok(()) | Err(FsError::Exists) => {}
                    Err(_) => return Err("could not make its data directory"),
                }
            }
            let dir = disk.dir(path, false).await.map_err(|_| "could not open its data directory")?;
            give_cap(actor, dir.0, Setup::Data { dir: dir.0 }.encode().message)?;
        }
        for k in 0..self.dirs.len() {
            let Some(p) = self.dir(k) else { continue };
            let dir = disk.dir(p, true).await.map_err(|_| "a directory it needs is missing")?;
            give_cap(actor, dir.0, Setup::Dir { index: k as u64, dir: dir.0 }.encode().message)?;
        }
        Ok(())
    }
}

/// The number in the next program's client badge for a service, so the
/// service can tell programs apart (the stack limits connections per
/// program).
static mut PROGRAMS: u64 = 0;

/// The programs that provide a service (`provide NAME`), by index in
/// `manifest::PROVIDED`: a SEND capability to each one's main actor,
/// badged `PROVIDER`. The last one run wins.
static mut PROVIDERS: [CapSlot; rt::protocols::manifest::PROVIDED.len()] = [NO_CAP; rt::protocols::manifest::PROVIDED.len()];

/// Remember `actor` as the provider of `PROVIDED[s]`.
fn provide(actor: CapSlot, s: usize) {
    use rt::protocols::program::PROVIDER;
    let Ok(cap) = rt::mint(actor, PROVIDER, rt::abi::rights::SEND) else { return };
    // SAFETY: root's handlers and tasks run on one hart at a time.
    let old = unsafe { core::mem::replace(&mut (*core::ptr::addr_of_mut!(PROVIDERS))[s], cap) };
    if old != NO_CAP {
        let _ = rt::drop_cap(old);
    }
}

/// A session of provided service `name` for program number `program`:
/// ask its provider (`protocols::amqp::Factory`), with a copy of
/// `events`.
async fn session(name: &str, program: u64, events: CapSlot) -> Result<CapSlot, &'static str> {
    use rt::protocols::amqp::{Factory, FactoryReply};
    let not_running = "service amqp not running";
    let s = manifest::PROVIDED.iter().position(|p| *p == name).ok_or("could not start it")?;
    // SAFETY: root's handlers and tasks run on one hart at a time.
    let factory = unsafe { (*core::ptr::addr_of!(PROVIDERS))[s] };
    if factory == NO_CAP {
        return Err(not_running);
    }
    let m = Factory::Session { program, events }.encode();
    match rt::exec::call(factory, &m.message).await {
        Ok(r) => match FactoryReply::decode(&r, &[]) {
            Ok(FactoryReply::Session { session }) if session != NO_CAP => Ok(session),
            _ => Err("could not start it"),
        },
        Err(rt::exec::CallError::Refused(_)) => Err("could not start it"),
        // Dead or broken: the provider has ended.
        Err(_) => {
            // SAFETY: as above.
            let old = unsafe { core::mem::replace(&mut (*core::ptr::addr_of_mut!(PROVIDERS))[s], NO_CAP) };
            if old != NO_CAP {
                let _ = rt::drop_cap(old);
            }
            Err(not_running)
        }
    }
}

/// Give `actor` service `SERVICES[s]` (`Setup::Service`): for `net`, a
/// client capability to the stack's first shard that may only `#connect`
/// and `#ping` (tcpip's `PROGRAM_BADGE`); for `amqp`, a session from the
/// program that provides it (`amqpd`). Either way with a capability to
/// the program itself for the service's events.
async fn give_service(actor: CapSlot, s: usize) -> Result<(), &'static str> {
    use rt::abi::rights;
    use rt::program::{Setup, SERVICE_EVENTS};
    let name = manifest::SERVICES[s];
    // SEND and GRANT, so that sending it on (as a connection's holder)
    // copies it.
    let Ok(events) = rt::mint(actor, SERVICE_EVENTS, rights::SEND | rights::GRANT) else {
        return Err("could not start it");
    };
    let service = match name {
        "net" => {
            if crate::boot::b().net_proxy[0] == NO_CAP {
                let _ = rt::drop_cap(events);
                return Err("no network for it");
            }
            // SAFETY: root's handlers and tasks run on one hart at a time.
            let n = unsafe {
                let p = &mut *core::ptr::addr_of_mut!(PROGRAMS);
                *p = (*p + 1) & 0xffff_ffff;
                *p
            };
            crate::boot::net_client(0, crate::boot::PROGRAM_BADGE | n)
        }
        "amqp" => {
            // SAFETY: root's handlers and tasks run on one hart at a time.
            let n = unsafe {
                let p = &mut *core::ptr::addr_of_mut!(PROGRAMS);
                *p = (*p + 1) & 0xffff_ffff;
                *p
            };
            match session(name, n, events).await {
                Ok(c) => c,
                Err(why) => {
                    let _ = rt::drop_cap(events);
                    return Err(why);
                }
            }
        }
        _ => NO_CAP,
    };
    if service == NO_CAP {
        let _ = rt::drop_cap(events);
        return Err("could not start it");
    }
    let m = Setup::Service { name: rt::abi::tag_of(name), service, events }.encode();
    let sent = rt::send(actor, NO_CAP, &m.message);
    // The client capability is SEND only: it moved, unless the send
    // failed. The events capability has GRANT: the program got a copy.
    let _ = rt::drop_cap(events);
    if sent.is_err() {
        let _ = rt::drop_cap(service);
        return Err("could not start it");
    }
    Ok(())
}

/// The stack's badge bit for a program that may also listen (`tcpip`'s
/// `LISTEN_BADGE`), with the port in bits 32 to 47.
const LISTEN_BADGE: u64 = 1 << 59;

/// Give `actor` manifest `listen PORT` (`Setup::Listen`): a client
/// capability to the stack's first shard that may listen on `port` (and
/// connect and ping), and a capability to the program itself (badge
/// `LISTEN_EVENTS`) to listen with.
fn give_listen(actor: CapSlot, port: u16) -> Result<(), &'static str> {
    use rt::abi::rights;
    use rt::program::Setup;
    use rt::protocols::program::LISTEN_EVENTS;
    if crate::boot::b().net_proxy[0] == NO_CAP {
        return Err("no network for it");
    }
    // SAFETY: root's handlers and tasks run on one hart at a time.
    let n = unsafe {
        let p = &mut *core::ptr::addr_of_mut!(PROGRAMS);
        *p = (*p + 1) & 0xffff_ffff;
        *p
    };
    let stack = crate::boot::net_client(0, crate::boot::PROGRAM_BADGE | LISTEN_BADGE | (port as u64) << 32 | n);
    if stack == NO_CAP {
        return Err("could not start it");
    }
    let Ok(events) = rt::mint(actor, LISTEN_EVENTS, rights::SEND | rights::GRANT) else {
        let _ = rt::drop_cap(stack);
        return Err("could not start it");
    };
    let m = Setup::Listen { port: port as u64, stack, events }.encode();
    let sent = rt::send(actor, NO_CAP, &m.message);
    // As for a service: the stack capability moved, the events one was
    // copied.
    let _ = rt::drop_cap(events);
    if sent.is_err() {
        let _ = rt::drop_cap(stack);
        return Err("could not start it");
    }
    Ok(())
}

/// Send `m`, which carries `cap`, and let go of our copy either way.
fn give_cap(actor: CapSlot, cap: CapSlot, m: Message) -> Result<(), &'static str> {
    let sent = rt::send(actor, NO_CAP, &m);
    let _ = rt::drop_cap(cap);
    sent.map(drop).map_err(|_| "could not start it")
}

/// Load the program `name` from our disk into a fresh domain, as `#run`
/// does, without starting it: its domain and actor (the terminal at
/// boot, `gui::start_terminal`), and what its manifest grants it. Fails
/// with "busy" during a `#run`.
pub async fn load_file(name: &[u8]) -> Result<(CapSlot, CapSlot, Grants), &'static str> {
    let running = unsafe { &mut *core::ptr::addr_of_mut!(RUNNING) };
    if *running {
        return Err("busy");
    }
    if crate::boot::disk_fs() == NO_CAP {
        return Err("no disk");
    }
    *running = true;
    let label = core::str::from_utf8(name).unwrap_or("?");
    let r = async {
        let size = read(Fs(crate::boot::disk_fs()), name).await?;
        let elf = unsafe { core::slice::from_raw_parts(BUF_VA as *const u8, size as usize) };
        let grants = Grants::of(elf).ok_or("its manifest asks for something unknown")?;
        grants.log(label);
        let (dom, actor) = crate::boot::load_elf_with(elf, label, DomainOpts::default()).await.map_err(|_| "could not load it")?;
        // Loaded for the GUI at boot (the terminal), which gets it all.
        grants.record(dom, true);
        Ok((dom, actor, grants))
    }
    .await;
    unsafe { *core::ptr::addr_of_mut!(RUNNING) = false };
    r
}

/// Read file `name` into the load buffer; its size.
async fn read(fs: Fs, name: &[u8]) -> Result<u64, &'static str> {
    let file = match fs.open(name).await {
        Ok(f) => f,
        Err(FsError::NotFound) => return Err("no such file"),
        Err(FsError::Broken(_)) => return Err("a service died with the request"),
        Err(_) => return Err("the file system is unreachable"),
    };
    if file.size > BUF_LEN {
        return Err("too big");
    }
    if file.size == 0 {
        return Err("empty file");
    }
    // SAFETY: the load buffer, used by one #run at a time.
    let buf = unsafe { core::slice::from_raw_parts_mut(BUF_VA as *mut u8, file.size as usize) };
    let mut off = 0;
    while off < buf.len() {
        match fs.read(file, off as u64, &mut buf[off..]).await {
            Ok(n) if n > 0 => off += n,
            // The file system or the block driver died with our request
            // (direction 11: its supervisor restarts it; try again).
            Err(FsError::Broken(_)) => return Err("a service died with the request (or the link was lost)"),
            _ => return Err("disk read failed"),
        }
    }
    Ok(file.size)
}
