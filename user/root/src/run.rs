//! Running programs from the disk (milestone 7).
//!
//! The shell sends `#run` with a command line as payload (a file name and
//! the program's arguments) and a continuation.
//! The root actor runs one task for it on its executor:
//!
//! 1. opens and reads the file through the typed file-system client into
//!    its load buffer (the block driver answers each read here);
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
//! (`gui::setup_app`, the clock app).
//!
//! `#revoke` (and `#crash`, in `boot.rs`) answer `#failed("not
//! permitted")` unless they come through an admin client badge.

use rt::fs::{Fs, FsError};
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

fn failed(k: CapSlot, why: &str) {
    let _ = rt::send_buf(k, NO_CAP, &Message::new(tag!("failed")), why.as_bytes());
}

pub fn handle(d: &Delivery, console: CapSlot, fs: CapSlot) {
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
        t if t == tag!("run") => {
            let running = unsafe { &mut *core::ptr::addr_of_mut!(RUNNING) };
            if *running {
                return failed(d.reply, "busy");
            }
            let Ok(cont) = rt::keep(d.reply) else { return };
            // SAFETY: the payload belongs to this delivery.
            let line = unsafe { d.payload() };
            let (n, args) = match line.iter().position(|&c| c == b' ') {
                Some(i) => (&line[..i], Args::new(line[i + 1..].trim_ascii())),
                None => (line, Args::new(&[])),
            };
            let mut name = [0u8; 16];
            let len = n.len().min(16);
            name[..len].copy_from_slice(&n[..len]);
            let keep = |c: CapSlot| if c != NO_CAP { rt::keep(c).unwrap_or(NO_CAP) } else { NO_CAP };
            let (given, parent) = (keep(d.caps[0]), keep(d.caps[1]));
            *running = true;
            unsafe { *core::ptr::addr_of_mut!(ARGS) = Some(args) };
            let desktop = d.badge == crate::boot::ROOT_DESKTOP;
            if crate::boot::exec().spawn(run(Fs(fs), name, len, cont, given, parent, console, desktop)).is_err() {
                *running = false;
                failed(cont, "busy");
            }
        }
        _ => {}
    }
}

/// One `#run`: read `name`, load it, start it with the caller's
/// continuation `cont`.
async fn run(fs: Fs, name: [u8; 16], len: usize, cont: CapSlot, given: CapSlot, parent: CapSlot, console: CapSlot, desktop: bool) {
    let label = core::str::from_utf8(&name[..len]).unwrap_or("?");
    println!("root: run {}: reading it from disk", label);
    let r = async {
        let size = read(fs, &name[..len]).await?;
        let elf = unsafe { core::slice::from_raw_parts(BUF_VA as *const u8, size as usize) };
        let (dom, actor) = crate::boot::load_elf(elf, label, parent, 0, 0, None).await.map_err(|_| "could not load it")?;
        // The clock app: a desktop shell's programs get a display first.
        if desktop {
            crate::gui::setup_app(actor, dom, label).await.map_err(|_| "no display for it")?;
        }
        // A SEND-only console capability of its own (it moves), or the
        // console the caller gave (taken over by the send).
        let console = if given != NO_CAP { given } else { crate::boot::client(console, 10) };
        // SAFETY: set by `handle` for this run, which is the only one.
        let args = unsafe { (*core::ptr::addr_of!(ARGS)).as_ref() }.map_or("", Args::as_str);
        let start = Program::Start { console, timebase: crate::boot::b().timebase, args: args.as_bytes() }.encode();
        // The shell's continuation goes to the program.
        let started = rt::send_buf(actor, cont, &start.message, start.payload);
        let _ = rt::drop_cap(actor);
        let _ = rt::drop_cap(dom);
        started.map_err(|_| "start")?;
        println!("root: run {}: {} bytes from disk, started", label, size);
        Ok(())
    };
    if let Err(why) = r.await {
        println!("root: run {}: {}", label, why);
        failed(cont, why);
    }
    for c in [given, parent] {
        if c != NO_CAP {
            let _ = rt::drop_cap(c);
        }
    }
    unsafe { *core::ptr::addr_of_mut!(RUNNING) = false };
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
            Err(FsError::Broken(_)) => return Err("a service died with the request"),
            _ => return Err("disk read failed"),
        }
    }
    Ok(file.size)
}
