//! Running programs from the disk (milestone 7).
//!
//! The shell sends `#run` with a file name as payload and a continuation,
//! or `#ls` with a continuation. `#ls` goes straight on to the file system
//! actor with the shell's continuation. For `#run` the root actor:
//!
//! 1. asks the file system to `#open` the file;
//! 2. reads it 2 KiB at a time with `#read(index, offset)`; the file system
//!    passes each request on to the block driver, which answers here with
//!    `#done` and the data, and copies it into its load buffer;
//! 3. loads the ELF into a fresh domain like the boot loader does
//!    (`#domain`, `#alloc` + `#load`, `#sync`, `#actor`);
//! 4. sends the program `#start` with the console driver in caps[0] and
//!    the shell's continuation as its continuation, so the program answers
//!    the shell itself (`#exited`, or `#broken` if it dies first).
//!
//! `#run` may carry two capabilities (SSH design, step 1): caps[0] the
//! console to give the program instead of the serial console, caps[1] a
//! domain with SPAWN to create the program's domain under, so that the
//! program dies with its caller's domain.
//!
//! Failures answer the shell with `#failed` and a reason as payload. One
//! `#run` at a time; another while one is in progress fails with "busy".
//! `#revoke` (and `#crash`, in `boot.rs`) answer `#failed("not
//! permitted")` unless they come through an admin client badge.

use protocols::fs::{Request as FsRequest, Response as FsResponse};
use rt::abi::{kind, tag, CapSlot, Delivery, Message, NO_CAP, REPLY_NEW};
use rt::println;

/// Where programs are read to before they are loaded: 128 KiB in the root
/// domain, allocated at boot. Above the buffer region
/// (`abi::layout::BUF_BASE`): a buffer capability passing through the root
/// domain is mapped there and unmapped when it leaves.
pub const BUF_VA: u64 = 0x38_0000_0000;
pub const BUF_PAGES: u64 = 32;
const BUF_LEN: u64 = BUF_PAGES * 4096;

#[derive(Clone, Copy, PartialEq)]
enum Phase {
    Idle,
    Open,
    Read,
    Domain,
    Synced,
    Actor,
}

struct Run {
    phase: Phase,
    expect: u64,
    cont: CapSlot,
    index: u64,
    size: u64,
    offset: u64,
    domain: CapSlot,
    entry: u64,
    name: [u8; 16],
    name_len: usize,
    /// From `#run`'s caps (SSH design, step 1): the console the program
    /// gets instead of the serial console, and the domain its own domain
    /// is created under. `NO_CAP` when not given.
    console: CapSlot,
    parent: CapSlot,
}

static mut R: Run =
    Run { phase: Phase::Idle, expect: 0, cont: NO_CAP, index: 0, size: 0, offset: 0, domain: NO_CAP, entry: 0, name: [0; 16], name_len: 0, console: NO_CAP, parent: NO_CAP };

fn name(r: &Run) -> &str {
    core::str::from_utf8(&r.name[..r.name_len]).unwrap_or("?")
}

/// Answer the shell with `#failed(reason)` and forget the request.
fn fail(r: &mut Run, why: &str) {
    println!("root: run {}: {}", name(r), why);
    let _ = rt::send_buf(r.cont, NO_CAP, &Message::new(tag!("failed")), why.as_bytes());
    if r.domain != NO_CAP {
        let _ = rt::drop_cap(r.domain);
        r.domain = NO_CAP;
    }
    finish(r);
}

/// Forget the request's capabilities and take the next `#run`.
fn finish(r: &mut Run) {
    for c in [&mut r.console, &mut r.parent] {
        if *c != NO_CAP {
            let _ = rt::drop_cap(*c);
            *c = NO_CAP;
        }
    }
    r.phase = Phase::Idle;
}

fn ask(r: &mut Run, target: CapSlot, m: &Message, payload: &[u8], next: Phase) {
    match rt::send_buf(target, REPLY_NEW, m, payload) {
        Ok(badge) => {
            r.expect = badge;
            r.phase = next;
        }
        Err(_) => fail(r, "a service is unreachable"),
    }
}

fn read_next(r: &mut Run, fs: CapSlot) {
    ask_fs(r, fs, FsRequest::Read { file: r.index, offset: r.offset }, Phase::Read);
}

fn ask_fs(r: &mut Run, fs: CapSlot, request: FsRequest<'_>, next: Phase) {
    let wire = request.encode();
    ask(r, fs, &wire.message, wire.payload, next);
}

pub fn handle(d: &Delivery, memory: CapSlot, spawn: CapSlot, console: CapSlot, fs: CapSlot) {
    let r = unsafe { &mut *core::ptr::addr_of_mut!(R) };
    match d.tag {
        t if t == tag!("ls") => {
            let request = FsRequest::List.encode();
            if rt::send_buf(fs, d.reply, &request.message, request.payload).is_err() {
                let _ = rt::send_buf(d.reply, NO_CAP, &Message::new(tag!("failed")), b"the file system is restarting");
            }
            return;
        }
        t if t == tag!("revoke") && !crate::boot::admin(d.badge) => {
            let _ = rt::send_buf(d.reply, NO_CAP, &Message::new(tag!("failed")), b"not permitted");
            return;
        }
        t if t == tag!("revoke") => {
            // Direction 10: revoke the shell's file system capability. The
            // asker's continuation goes along, so it hears `#ok` once the
            // caretaker is dead.
            let revoker = unsafe { (*core::ptr::addr_of_mut!(crate::boot::SHELL_FS)).take() }.map(|r| r.revoke);
            match revoker {
                Some(rv) => {
                    println!("root: revoking the shell's file system capability");
                    if rt::caretaker::revoke(rv, d.reply).is_err() {
                        let _ = rt::send_buf(d.reply, NO_CAP, &Message::new(tag!("failed")), b"caretaker gone");
                    }
                    let _ = rt::drop_cap(rv);
                }
                None => {
                    let _ = rt::send_buf(d.reply, NO_CAP, &Message::new(tag!("failed")), b"nothing to revoke");
                }
            }
            return;
        }
        t if t == tag!("run") => {
            if r.phase != Phase::Idle {
                let _ = rt::send_buf(d.reply, NO_CAP, &Message::new(tag!("failed")), b"busy");
                return;
            }
            let Ok(cont) = rt::keep(d.reply) else { return };
            let n = unsafe { d.payload() };
            r.name_len = n.len().min(16);
            r.name[..r.name_len].copy_from_slice(&n[..r.name_len]);
            r.cont = cont;
            r.domain = NO_CAP;
            r.console = if d.caps[0] != NO_CAP { rt::keep(d.caps[0]).unwrap_or(NO_CAP) } else { NO_CAP };
            r.parent = if d.caps[1] != NO_CAP { rt::keep(d.caps[1]).unwrap_or(NO_CAP) } else { NO_CAP };
            println!("root: run {}: reading it from disk", name(r));
            let (name, len) = (r.name, r.name_len);
            ask_fs(r, fs, FsRequest::Open { name: &name[..len] }, Phase::Open);
            return;
        }
        _ => {}
    }
    if r.phase == Phase::Idle || !d.is_reply(r.expect) {
        return;
    }
    if d.kind == kind::BROKEN {
        // The file system or the block driver died with our request
        // (direction 11: its supervisor restarts it; try again).
        return fail(r, "a service died with the request");
    }
    if matches!(r.phase, Phase::Open | Phase::Read) {
        let response = match FsResponse::decode(d, unsafe { d.payload() }) {
            Ok(response) => response,
            Err(_) => return fail(r, "unexpected file system response"),
        };
        match (r.phase, response) {
            (Phase::Open, FsResponse::File { index, size }) => {
                (r.index, r.size, r.offset) = (index, size, 0);
                if r.size > BUF_LEN {
                    return fail(r, "too big");
                }
                if r.size == 0 {
                    return fail(r, "empty file");
                }
                return read_next(r, fs);
            }
            (Phase::Open, FsResponse::Error(_)) => return fail(r, "no such file"),
            (Phase::Read, FsResponse::Done { status, data, .. }) => {
                if status != 0 || data.is_empty() {
                    return fail(r, "disk read failed");
                }
                let n = (data.len() as u64).min(r.size - r.offset) as usize;
                let buf = unsafe { core::slice::from_raw_parts_mut((BUF_VA + r.offset) as *mut u8, n) };
                buf.copy_from_slice(&data[..n]);
                r.offset += n as u64;
                if r.offset < r.size {
                    return read_next(r, fs);
                }
                let mut m = Message::new(tag!("domain"));
                m.caps[1] = r.parent;
                return ask(r, spawn, &m, &[], Phase::Domain);
            }
            (Phase::Read, FsResponse::Error(_)) => return fail(r, "disk read failed"),
            _ => return fail(r, "unexpected file system response"),
        }
    }
    if d.tag == tag!("error") {
        return fail(r, "a service returned #error");
    }
    match (r.phase, d.tag) {
        (Phase::Domain, t) if t == tag!("domain") => {
            let Ok(dom) = rt::keep(d.caps[0]) else {
                return fail(r, "keep domain");
            };
            r.domain = dom;
            let elf = unsafe { core::slice::from_raw_parts(BUF_VA as *const u8, r.size as usize) };
            match crate::boot::load(elf, dom) {
                Ok(entry) => r.entry = entry,
                Err(e) => return fail(r, e),
            }
            ask(r, memory, &Message::new(tag!("sync")), &[], Phase::Synced);
        }
        (Phase::Synced, t) if t == tag!("ok") => {
            let mut m = Message::with(tag!("actor"), [r.entry, 0]);
            m.caps[0] = r.domain;
            ask(r, spawn, &m, &[], Phase::Actor);
        }
        (Phase::Actor, t) if t == tag!("actor") => {
            let Ok(actor) = rt::keep(d.caps[0]) else {
                return fail(r, "keep actor");
            };
            println!("root: run {}: {} bytes from disk, started at entry {:#x}", name(r), r.size, r.entry);
            let mut m = Message::new(tag!("start"));
            // A SEND-only console capability of its own (it moves), or
            // the console the caller gave.
            m.caps[0] = if r.console != NO_CAP { r.console } else { crate::boot::client(console, 10) };
            // The shell's continuation goes to the program.
            if rt::send(actor, r.cont, &m).is_err() {
                fail(r, "start");
            }
            let _ = rt::drop_cap(actor);
            let _ = rt::drop_cap(r.domain);
            r.domain = NO_CAP;
            finish(r);
        }
        _ => {}
    }
}
