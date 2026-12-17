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
use rt::domain::DomainOpts;
use rt::program::{Args, Request as Program};
use rt::abi::{tag, CapSlot, Delivery, Message, NO_CAP};
use rt::println;

/// Where programs are read to before they are loaded: 128 KiB in the root
/// domain, allocated at boot. Above the buffer region
/// (`abi::layout::BUF_BASE`): a buffer capability passing through the root
/// domain is mapped there and unmapped when it leaves.
pub const BUF_VA: u64 = 0x38_0000_0000;
pub const BUF_PAGES: u64 = 32;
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
    let (fs, console) = (Fs(crate::boot::disk_fs()), crate::boot::b().console);
    if crate::boot::exec().spawn(run(fs, cont, given, parent, console)).is_err() {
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
async fn run(fs: Fs, cont: CapSlot, mut given: CapSlot, parent: CapSlot, console: CapSlot) {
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
        let parent = match remote {
            // Under the link's guest domain, so that it ends with the link.
            Some(i) => crate::link::guest(i).await.ok_or("the link is gone")?,
            None => parent,
        };
        let mut opts = DomainOpts { parent: Some(parent), ..Default::default() };
        if let Some(i) = remote {
            // A peer's program has budgets, with the link's relay as its
            // banker (`relay.rs`).
            let banker = crate::relay::banker(i).await?;
            opts = DomainOpts { cpu_ms: crate::relay::CPU_MS, pages: crate::relay::PAGES, kmem: crate::relay::KMEM, banker: Some(banker), ..opts };
        }
        let (dom, actor) = crate::boot::load_elf_with(elf, label, opts).await.map_err(|_| "could not load it")?;
        // SAFETY: set by `handle` for this run, which is the only one.
        let args = unsafe { (*core::ptr::addr_of!(ARGS)).as_ref() }.copied().unwrap_or(Args::empty());
        // SAFETY: set by `handle` for this run, which is the only one.
        let display = unsafe { core::mem::replace(&mut *core::ptr::addr_of_mut!(PEER_DISPLAY), NO_CAP) };
        if display != NO_CAP && crate::gui::give_display(actor, dom, display, label).is_err() {
            let _ = rt::drop_cap(actor);
            let _ = rt::drop_cap(dom);
            return Err("no display for it");
        }
        // Every program may start actors of its own in its domain.
        if give_workers(actor, dom).is_err() {
            let _ = rt::drop_cap(actor);
            let _ = rt::drop_cap(dom);
            return Err("could not start it");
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
            if crate::gui::setup_app(actor, dom, label).await.is_err() {
                let _ = rt::drop_cap(actor);
                let _ = rt::drop_cap(dom);
                return Err("no display for it");
            }
        }
        // A SEND-only console capability of its own (it moves), or the
        // console the caller gave (taken over by the send).
        let console = if given != NO_CAP { given } else { crate::boot::client(console, 10) };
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

/// [`Setup::Workers`](rt::program::Setup::Workers) for a program in
/// `dom`: the spawn actor through a capability that may only start, stop
/// and watch actors, its own domain with SPAWN (and GRANT, to name it in
/// each `#actor`) and the number of harts, then [`Setup::Timer`] with the
/// kernel's timer. Its actors are charged to its domain like the program
/// itself.
fn give_workers(actor: CapSlot, dom: CapSlot) -> Result<(), rt::abi::Error> {
    use crate::boot::{only, SPAWN};
    use rt::abi::rights;
    let spawn = rt::mint(SPAWN, rt::abi::spawn::ACTORS, rights::SEND)?;
    let domain = only(dom, rights::SPAWN | rights::GRANT);
    let m = rt::program::Setup::Workers { harts: crate::boot::b().harts, spawn, domain }.encode();
    let sent = rt::send(actor, NO_CAP, &m.message);
    // The domain capability has GRANT, so the program got a copy: drop
    // ours. The spawn capability moved, unless the send failed.
    let _ = rt::drop_cap(domain);
    if sent.is_err() {
        let _ = rt::drop_cap(spawn);
    }
    sent?;
    // The timer, SEND only (it moves), for time-outs.
    let timer = only(crate::boot::TIMER, rights::SEND);
    let m = rt::program::Setup::Timer { timer }.encode();
    rt::send(actor, NO_CAP, &m.message).inspect_err(|_| {
        let _ = rt::drop_cap(timer);
    })?;
    Ok(())
}

/// Load the program `name` from our disk into a fresh domain, as `#run`
/// does, without starting it: its domain and actor (the terminal at
/// boot, `gui::start_terminal`). Fails with "busy" during a `#run`.
pub async fn load_file(name: &[u8]) -> Result<(CapSlot, CapSlot), &'static str> {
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
        crate::boot::load_elf_with(elf, label, DomainOpts::default()).await.map_err(|_| "could not load it")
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
