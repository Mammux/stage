//! The Stage shell (milestone 5c), a user actor in its own domain.
//!
//! The root actor sends `#start(timebase_hz)`, then `#grant` messages that
//! name the capabilities they carry (console, report, timer, spawn, domain,
//! root, tracer, with a disk fs, and with a network card net), then `#ready(disk)`. The
//! shell keeps them in an `rt::names` table, so the order of the grants
//! does not matter. Input arrives as `#byte(b)` from the console driver;
//! output goes to it as `#write` with a payload.
//!
//! Every command that waits for an answer runs as a task on an
//! `rt::exec` executor (design review 2, change J): it `ask`s and
//! `.await`s instead of keeping a badge per request. While a command runs,
//! typed input queues; when its task ends, the prompt comes back.
//!
//! Commands: `help`, `echo <text>`, `time`, `crash [service]`, `spin`,
//! `ls`, `run <program>`, `write <file> <text>`, `cat <file>`,
//! `cp <from> <to>`, `sum <file>`, `rm <file>`, `revoke`, `names`, `trace on|off|dump`,
//! `ping [address]`, `netstat`, `netloss <n>`, `push <text>`, `mem`, `exit`.
//! `push` asks every web server worker to send `text` as an event to its
//! `/events` subscribers.
//!
//! The same program also runs as a remote session's shell (SSH design,
//! step 1), in a domain of its own, with fewer names: a command whose
//! capability it was not granted answers "not permitted". A session's
//! terminal sends typed text as `#bytes` with a payload, plays `console`
//! and `report` (so `exit` ends the session), and grants a `tty` with
//! GRANT that `run` hands to the program. `run` also passes the shell's
//! own domain, under which the program's domain is created. `crash blk` and
//! `crash fs` ask the root actor, which supervises the block driver and
//! the file system (direction 11), to make that service fault; it answers
//! once it has restarted it, and the next `ls` or `run` works without a
//! reboot. `crash ssh` has the SSH server kill its oldest logged-in
//! connection's actor domain. `names` lists what the name server has registered. `ping`, `netstat` and `netloss` ask
//! the TCP/IP stack. `ls` asks the file system actor through a caretaker
//! (direction 10, revocation); `revoke` asks the root actor to revoke that
//! capability, after which `ls` fails with `Dead`. `run` asks the root
//! actor, which reads the disk through its own capability to the file
//! system actor; a program started by `run` answers the shell
//! itself with `#exited(code)`. `trace` drives the kernel event trace;
//! `trace dump` waits until the console has written everything, so the
//! dump does not mix with shell output. `crash` spawns a helper actor in
//! the shell's own domain, monitors it and asks it to fault: the shell
//! gets `#broken(HolderDead)` and `#down(faulted)` and keeps running.
#![no_std]
#![no_main]

use core::fmt::Write;

use protocols::fs::{DecodeError, Request as FsRequest, Response as FsResponse, WriterRequest};
use rt::abi::{down, kind, tag, BrokenReason, CapSlot, Delivery, Message, NO_CAP};
use rt::exec::{ask, ask_buf, join, Executor};
use rt::names::Names;

/// What runs when the current task ends.
#[derive(Clone, Copy, PartialEq)]
enum After {
    Prompt,
    Replay,
    Nothing,
}

struct Shell {
    line: [u8; 128],
    len: usize,
    timebase: u64,
    commands: u64,
    /// All checks so far passed (crash isolated and reported, no forged
    /// connection badge).
    ok: bool,
    disk: bool,
    /// The system has a network card (`#ready` data word 1).
    network: bool,
    caps: Names<24>,
    exec: Executor<2, 64>,
    /// A task is running; typed input queues in `ahead` meanwhile.
    busy: bool,
    after: After,
    replaying: bool,
    ahead: [u8; AHEAD],
    ahead_head: usize,
    ahead_tail: usize,
}

const AHEAD: usize = 512;

static mut SH: Shell = Shell {
    line: [0; 128],
    len: 0,
    timebase: 10_000_000,
    commands: 0,
    ok: true,
    disk: false,
    network: false,
    caps: Names::new(),
    exec: Executor::new(),
    busy: false,
    after: After::Nothing,
    replaying: false,
    ahead: [0; AHEAD],
    ahead_head: 0,
    ahead_tail: 0,
};

/// The shell's state. Tasks call this afresh after every `.await` and
/// never hold the reference across one.
fn sh() -> &'static mut Shell {
    unsafe { &mut *core::ptr::addr_of_mut!(SH) }
}

fn cap(name: u64) -> CapSlot {
    sh().caps.get(name)
}

/// Console output collects here and goes out as one `#write` per handler
/// (or per full buffer), so echoing typed-ahead input cannot flood the
/// console driver's mailbox. If the mailbox is full anyway, the text waits
/// for `#writable`.
static mut OUT: [u8; rt::abi::PAYLOAD_MAX] = [0; rt::abi::PAYLOAD_MAX];
static mut OUT_LEN: usize = 0;
static mut OUT_BLOCKED: bool = false;

fn write(mut bytes: &[u8]) {
    while !bytes.is_empty() {
        let (out, len) = unsafe { (&mut *core::ptr::addr_of_mut!(OUT), &mut *core::ptr::addr_of_mut!(OUT_LEN)) };
        let n = bytes.len().min(out.len() - *len);
        out[*len..*len + n].copy_from_slice(&bytes[..n]);
        *len += n;
        bytes = &bytes[n..];
        if *len == out.len() {
            send_out();
            if unsafe { OUT_BLOCKED } {
                return; // nowhere to put the rest: drop it
            }
        }
    }
}

fn send_out() {
    let (out, len) = unsafe { (&*core::ptr::addr_of!(OUT), &mut *core::ptr::addr_of_mut!(OUT_LEN)) };
    if *len == 0 || unsafe { OUT_BLOCKED } {
        return;
    }
    match rt::send_buf_or_wait(cap(tag!("console")), NO_CAP, &Message::new(tag!("write")), &out[..*len]) {
        // The console's mailbox is full: keep the text until `#writable`.
        Err(rt::abi::Error::Full) => unsafe { OUT_BLOCKED = true },
        _ => *len = 0,
    }
}

/// Formats into a buffer and writes it to the console.
struct Out {
    buf: [u8; 256],
    len: usize,
}

impl Write for Out {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let n = s.len().min(self.buf.len() - self.len);
        self.buf[self.len..self.len + n].copy_from_slice(&s.as_bytes()[..n]);
        self.len += n;
        Ok(())
    }
}

macro_rules! say {
    ($($arg:tt)*) => {{
        let mut o = Out { buf: [0; 256], len: 0 };
        let _ = write!(o, $($arg)*);
        let _ = o.write_str("\r\n");
        write(&o.buf[..o.len]);
    }};
}

/// Run `f` as the shell's current task; `after` runs when it ends.
fn start(f: impl core::future::Future<Output = ()>, after: After) {
    send_out(); // anything said before goes first
    let s = sh();
    s.busy = true;
    s.after = after;
    if s.exec.spawn(f).is_err() {
        say!("shell: busy");
        s.busy = false;
    }
}

/// Show the prompt: the last command is finished. Typed-ahead input that
/// waited for it runs once the console has written everything so far, so
/// the output of one command never mixes with what the next one causes.
fn prompt() {
    write(b"stage> ");
    let s = sh();
    if s.ahead_head != s.ahead_tail {
        start(flush(), After::Replay);
    }
}

async fn flush() {
    if let Ok(a) = ask(cap(tag!("console")), &Message::new(tag!("flush"))) {
        a.await;
    }
}

/// Run the typed-ahead input, up to the next command that has to wait.
fn replay() {
    let s = sh();
    if s.replaying {
        return; // the loop below goes on
    }
    s.replaying = true;
    while !sh().busy && sh().ahead_head != sh().ahead_tail {
        let s = sh();
        let b = s.ahead[s.ahead_head % AHEAD];
        s.ahead_head += 1;
        input(b);
    }
    sh().replaying = false;
}

/// Ask and wait; `None` if the request could not be sent.
async fn answer(target: CapSlot, m: Message) -> Option<rt::exec::Reply> {
    match ask(target, &m) {
        Ok(a) => Some(a.await),
        Err(_) => None,
    }
}

async fn trace(t: u64) {
    if let Some(d) = answer(cap(tag!("tracer")), Message::new(t)).await {
        say!("trace: done ({} events dumped)", d.data[0]);
    }
}

async fn trace_dump() {
    // Let the console catch up first.
    flush().await;
    trace(tag!("dump")).await;
}

fn ask_fs(target: CapSlot, wire: protocols::Outbound<'_>) -> Result<rt::exec::Asked, rt::abi::Error> {
    ask_buf(target, &wire.message, wire.payload)
}

/// `ls` asks the file system through the caretaker root put in front of
/// it (direction 10): after `revoke`, the send fails with `Dead`.
async fn ls() {
    let d = match ask_fs(cap(tag!("fs")), FsRequest::List.encode()) {
        Ok(a) => a.await,
        Err(e) => return say!("ls: {:?}", e),
    };
    match FsResponse::decode(&d, d.payload()) {
        Ok(FsResponse::Files { count, free_bytes, listing }) => {
            for line in listing.split(|&b| b == b'\n').filter(|l| !l.is_empty()) {
                write(b"  ");
                write(line);
                write(b"\r\n");
            }
            say!("{} file(s), {} KiB free", count, free_bytes / 1024);
        }
        Err(DecodeError::Broken(_)) => say!("ls: no answer (#broken)"),
        Err(_) if d.tag == tag!("failed") => say!("ls: {}", core::str::from_utf8(d.payload()).unwrap_or("failed")),
        _ => say!("ls: no answer (#{})", if d.tag == tag!("error") { "error" } else { "broken" }),
    }
}

/// Why the file system refused, for `write`, `cat` and `rm`.
fn fs_error(d: &rt::exec::Reply) -> &'static str {
    match (d.tag, rt::abi::Error::from_code(d.data[0] as i64)) {
        (t, Some(rt::abi::Error::BadCap)) if t == tag!("error") => "not permitted, or no such file",
        (t, Some(rt::abi::Error::Full)) if t == tag!("error") => "the disk is full or busy",
        (t, Some(rt::abi::Error::Dead)) if t == tag!("error") => "the file changed meanwhile",
        (t, Some(rt::abi::Error::BadAddr)) if t == tag!("error") => "bad name, or a disk error",
        (t, _) if t == tag!("error") => "refused",
        _ => "no answer",
    }
}

/// `write <name> <text>` (direction 13): a new version of the file with
/// the text and a newline, through a handle the file system gives for it,
/// committed in one step.
async fn write_file(line: [u8; 128], len: usize) {
    let l = &line[..len];
    let (name, text) = match l.iter().position(|&b| b == b' ') {
        Some(i) => (&l[..i], &l[i + 1..]),
        None => (l, &l[len..]),
    };
    let fname = core::str::from_utf8(name).unwrap_or("?");
    let Ok(a) = ask_fs(cap(tag!("fs")), FsRequest::Create { name }.encode()) else { return say!("write: no file system") };
    let d = a.await;
    let handle = match FsResponse::decode(&d, d.payload()) {
        Ok(FsResponse::Writer { handle, .. }) => handle,
        _ => return say!("write {}: {}", fname, fs_error(&d)),
    };
    let Ok(h) = rt::keep(handle) else { return say!("write {}: no handle", fname) };
    let mut body = [0u8; 129];
    body[..text.len()].copy_from_slice(text);
    body[text.len()] = b'\n';
    let n = text.len() + 1;
    let mut res = None;
    if let Ok(a) = ask_fs(h, WriterRequest::Write { data: &body[..n] }.encode()) {
        let d = a.await;
        if matches!(FsResponse::decode(&d, d.payload()), Ok(FsResponse::Ok { .. })) {
            if let Ok(a) = ask_fs(h, WriterRequest::Commit.encode()) {
                let d = a.await;
                res = Some(match FsResponse::decode(&d, d.payload()) {
                    Ok(FsResponse::Ok { value }) => Ok(value),
                    _ => Err(fs_error(&d)),
                });
            }
        } else {
            res = Some(Err(fs_error(&d)));
            let _ = rt::send(h, NO_CAP, &WriterRequest::Abort.encode().message);
        }
    }
    let _ = rt::drop_cap(h);
    match res {
        Some(Ok(len)) => say!("write: {} now has {} byte(s)", fname, len),
        Some(Err(e)) => say!("write {}: {}", fname, e),
        None => say!("write {}: no answer", fname),
    }
}

/// `cat <name>`: the file's first 16 KiB.
async fn cat(line: [u8; 128], len: usize) {
    const MAX: u64 = 16 * 1024;
    let name = core::str::from_utf8(&line[..len]).unwrap_or("?");
    let (index, size) = match open(&line[..len]).await {
        Ok(file) => file,
        Err(e) => return say!("cat {}: {}", name, e),
    };
    let mut off = 0;
    while off < size.min(MAX) {
        let Ok(a) = ask_fs(cap(tag!("fs")), FsRequest::Read { file: index, offset: off }.encode()) else { return };
        let d = a.await;
        let p = match FsResponse::decode(&d, d.payload()) {
            Ok(FsResponse::Done { status: 0, data, .. }) if !data.is_empty() => data,
            _ => return say!("cat {}: {}", name, fs_error(&d)),
        };
        let n = (p.len() as u64).min(size.min(MAX) - off) as usize;
        for part in p[..n].split_inclusive(|&b| b == b'\n') {
            match part.split_last() {
                Some((b'\n', body)) => {
                    write(body);
                    write(b"\r\n");
                }
                _ => write(part),
            }
        }
        off += n as u64;
        // Let the console catch up before the next chunk.
        flush().await;
    }
    if size > MAX {
        say!("cat: ... {} more byte(s)", size - MAX);
    }
    say!("cat: {} byte(s)", size);
}

/// Open `name`: `(index, size)`, or why not.
async fn open(name: &[u8]) -> Result<(u64, u64), &'static str> {
    let Ok(a) = ask_fs(cap(tag!("fs")), FsRequest::Open { name }.encode()) else { return Err("no file system") };
    let d = a.await;
    match FsResponse::decode(&d, d.payload()) {
        Ok(FsResponse::File { index, size }) => Ok((index, size)),
        _ => Err(fs_error(&d)),
    }
}

/// Split `a b` into two names.
fn two(line: &[u8]) -> Option<(&[u8], &[u8])> {
    let i = line.iter().position(|&b| b == b' ')?;
    let (a, b) = (&line[..i], line[i + 1..].trim_ascii());
    (!a.is_empty() && !b.is_empty()).then_some((a, b))
}

/// `cp <from> <to>` (direction 13): read one file and write a new version
/// of the other, 2 KiB at a time, then commit.
async fn cp(line: [u8; 128], len: usize) {
    let Some((from, to)) = two(&line[..len]) else { return say!("usage: cp <from> <to>") };
    let (f, t) = (core::str::from_utf8(from).unwrap_or("?"), core::str::from_utf8(to).unwrap_or("?"));
    let (index, size) = match open(from).await {
        Ok(x) => x,
        Err(e) => return say!("cp {}: {}", f, e),
    };
    let Ok(a) = ask_fs(cap(tag!("fs")), FsRequest::Create { name: to }.encode()) else { return };
    let d = a.await;
    let (room, handle) = match FsResponse::decode(&d, d.payload()) {
        Ok(FsResponse::Writer { room, handle }) => (room, handle),
        _ => return say!("cp {}: {}", t, fs_error(&d)),
    };
    let Ok(h) = rt::keep(handle) else { return };
    if room < size {
        let _ = rt::send(h, NO_CAP, &WriterRequest::Abort.encode().message);
        let _ = rt::drop_cap(h);
        return say!("cp {}: no free run of {} bytes ({} at most)", t, size, room);
    }
    say!("cp: copying {} byte(s) from {} to {}", size, f, t);
    flush().await;
    let t0 = rt::time();
    let mut off = 0;
    let mut fail = None;
    while off < size {
        let Ok(a) = ask_fs(cap(tag!("fs")), FsRequest::Read { file: index, offset: off }.encode()) else { break };
        let d = a.await;
        let p = match FsResponse::decode(&d, d.payload()) {
            Ok(FsResponse::Done { status: 0, data, .. }) if !data.is_empty() => data,
            _ => {
                fail = Some(fs_error(&d));
                break;
            }
        };
        let n = (p.len() as u64).min(size - off) as usize;
        let Ok(a) = ask_fs(h, WriterRequest::Write { data: &p[..n] }.encode()) else { break };
        let d = a.await;
        if !matches!(FsResponse::decode(&d, d.payload()), Ok(FsResponse::Ok { .. })) {
            fail = Some(fs_error(&d));
            break;
        }
        off += n as u64;
    }
    let res = if off < size {
        let _ = rt::send(h, NO_CAP, &WriterRequest::Abort.encode().message);
        Err(fail.unwrap_or("no answer"))
    } else {
        match ask_fs(h, WriterRequest::Commit.encode()) {
            Ok(a) => {
                let d = a.await;
                match FsResponse::decode(&d, d.payload()) {
                    Ok(FsResponse::Ok { value }) => Ok(value),
                    _ => Err(fs_error(&d)),
                }
            }
            Err(_) => Err("no answer"),
        }
    };
    let _ = rt::drop_cap(h);
    let us = (rt::time() - t0) * 1_000_000 / sh().timebase.max(1);
    match res {
        Ok(n) => say!("cp: {} byte(s) to {} in {}.{:03} s", n, t, us / 1_000_000, us / 1000 % 1000),
        Err(e) => say!("cp {}: {}", t, e),
    }
}

/// `sum <name>`: FNV-1a over the file's bytes, to compare copies.
async fn sum(line: [u8; 128], len: usize) {
    let name = core::str::from_utf8(&line[..len]).unwrap_or("?");
    let (index, size) = match open(&line[..len]).await {
        Ok(x) => x,
        Err(e) => return say!("sum {}: {}", name, e),
    };
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut off = 0;
    while off < size {
        let Ok(a) = ask_fs(cap(tag!("fs")), FsRequest::Read { file: index, offset: off }.encode()) else { return };
        let d = a.await;
        let p = match FsResponse::decode(&d, d.payload()) {
            Ok(FsResponse::Done { status: 0, data, .. }) if !data.is_empty() => data,
            _ => return say!("sum {}: {}", name, fs_error(&d)),
        };
        let n = (p.len() as u64).min(size - off) as usize;
        for &b in &p[..n] {
            h = (h ^ b as u64).wrapping_mul(0x0100_0000_01b3);
        }
        off += n as u64;
    }
    say!("sum: {} {:016x} {} byte(s)", name, h, size);
}

/// `rm <name>`.
async fn rm(line: [u8; 128], len: usize) {
    let name = core::str::from_utf8(&line[..len]).unwrap_or("?");
    let Ok(a) = ask_fs(cap(tag!("fs")), FsRequest::Remove { name: &line[..len] }.encode()) else { return say!("rm: no file system") };
    let d = a.await;
    if matches!(FsResponse::decode(&d, d.payload()), Ok(FsResponse::Ok { .. })) {
        say!("rm: removed {}", name);
    } else {
        say!("rm {}: {}", name, fs_error(&d));
    }
}

/// `crash <service>` (direction 11): the root actor, which supervises the
/// driver and service domains, makes the service fault and answers once
/// it has restarted it.
async fn crash_service(name: [u8; 128], len: usize) {
    let service = core::str::from_utf8(&name[..len]).unwrap_or("?");
    let Ok(a) = ask_buf(cap(tag!("root")), &Message::new(tag!("crash")), &name[..len]) else { return };
    let d = a.await;
    match d.tag {
        t if t == tag!("restarted") => say!("crash {}: the supervisor restarted {} (restart {})", service, service, d.data[0]),
        t if t == tag!("failed") => say!("crash {}: {}", service, core::str::from_utf8(d.payload()).unwrap_or("failed")),
        t if t == tag!("killed") => say!("crash {}: connection {}'s actor domain killed", service, d.data[0]),
        _ => say!("crash {}: no answer", service),
    }
}

/// `names`: what the name server has registered.
async fn names() {
    let Some(d) = answer(cap(tag!("names")), Message::new(tag!("list"))).await else {
        return say!("names: no name server");
    };
    if d.tag != tag!("names") {
        return say!("names: no answer");
    }
    let mut o = Out { buf: [0; 256], len: 0 };
    let _ = write!(o, "names: {} registered:", d.data[0]);
    for n in d.payload().split(|&b| b == b'\n').filter(|l| !l.is_empty()) {
        let _ = write!(o, " {}", core::str::from_utf8(n).unwrap_or("?"));
    }
    let _ = o.write_str("\r\n");
    write(&o.buf[..o.len]);
}

async fn revoke() {
    let Some(d) = answer(cap(tag!("root")), Message::new(tag!("revoke"))).await else { return };
    match d.tag {
        t if t == tag!("ok") => say!("revoke: the root actor revoked our file system capability"),
        t if t == tag!("failed") => say!("revoke: {}", core::str::from_utf8(d.payload()).unwrap_or("failed")),
        t => say!("revoke: no answer (#{})", if t == tag!("error") { "error" } else { "broken" }),
    }
}

async fn run_program(name: [u8; 128], len: usize) {
    // The program's domain is created under ours, so it dies with this
    // shell's domain. A session shell also has a `tty` with GRANT: the
    // program writes there instead of the serial console. Both capabilities
    // carry GRANT, so they are copied, not moved.
    let mut m = Message::new(tag!("run"));
    m.caps = [cap(tag!("tty")), cap(tag!("domain"))];
    let Ok(a) = ask_buf(cap(tag!("root")), &m, &name[..len]) else { return };
    let d = a.await;
    match d.tag {
        t if t == tag!("exited") => say!("run: the program exited with code {}", d.data[0]),
        t if t == tag!("failed") => say!("run: {}", core::str::from_utf8(d.payload()).unwrap_or("failed")),
        t => say!("run: no answer (#{})", if t == tag!("error") { "error" } else { "broken" }),
    }
}

async fn ping(ip: u32) {
    let Some(d) = answer(cap(tag!("net")), Message::with(tag!("ping"), [ip as u64])).await else { return };
    if d.tag == tag!("pong") {
        let us = d.data[1];
        say!("ping: reply from {}, seq {}, time {}.{:03} ms", Ip(d.data[2] as u32), d.data[0], us / 1000, us % 1000);
    } else {
        say!("ping: no reply");
    }
}

/// The web server's workers we have capabilities to.
const WORKERS: [u64; 4] = [tag!("web"), tag!("web1"), tag!("web2"), tag!("web3")];

/// `push <text>`: every worker sends `text` as one event to each of its
/// `/events` subscribers.
async fn push(text: [u8; 128], len: usize) {
    let (mut subs, mut n) = (0, 0);
    for name in WORKERS {
        if !sh().caps.has(name) {
            continue;
        }
        // A worker restarted since boot is found by name; the capability
        // from boot points at the old one.
        let mut target = cap(name);
        let mut looked_up = NO_CAP;
        let mut a = ask_buf(target, &Message::new(tag!("push")), &text[..len]);
        if a.is_err() && sh().caps.has(tag!("names")) {
            if let Ok(c) = rt::nameserver::lookup(cap(tag!("names")), name, false).await {
                looked_up = c;
                target = c;
                a = ask_buf(target, &Message::new(tag!("push")), &text[..len]);
            }
        }
        let Ok(a) = a else { continue };
        let d = a.await;
        if looked_up != NO_CAP {
            let _ = rt::drop_cap(looked_up);
        }
        if d.tag == tag!("ok") {
            subs += d.data[0];
            n += 1;
        }
    }
    say!("push: sent to {} subscriber(s) of {} worker(s)", subs, n);
}

/// The stack's shards we have capabilities to.
const SHARDS: [u64; 4] = [tag!("net"), tag!("net1"), tag!("net2"), tag!("net3")];

/// Each shard's answer to `tag`, words summed; packed pairs of 32-bit
/// counters sum without carrying into each other (none comes near 2^32).
async fn shard_sum(tag: u64) -> Option<([u64; 5], u64)> {
    let mut sum = [0u64; 5];
    let mut n = 0;
    for name in SHARDS {
        if !sh().caps.has(name) {
            continue;
        }
        let d = answer(cap(name), Message::new(tag)).await?;
        for (s, x) in sum.iter_mut().zip(d.data) {
            *s += x;
        }
        n += 1;
    }
    Some((sum, n))
}

async fn netstat() {
    let Some((x, n)) = shard_sum(tag!("stats")).await else { return };
    if n > 1 {
        say!("netstat: {} shards, numbers summed over them", n);
    }
    say!("netstat: {} frames in, {} out; {} pings answered; {} udp datagrams", x[0], x[1], x[2], x[3] >> 32);
    say!("netstat: {} tcp connection(s) accepted, {} closed, {} retransmission(s)", x[4] >> 32, x[4] & 0xffff_ffff, x[3] & 0xffff_ffff);
    let Some((x, _)) = shard_sum(tag!("tcpstats")).await else { return };
    say!(
        "netstat: {} open, at most {} at once; {} fast retransmit(s); {} syn cookie(s), {} bad; {} wait(s) for listener credit, {} failed send(s); {} send chunk(s) in use",
        x[0] >> 32,
        x[0] & 0xffff_ffff,
        x[1],
        x[2] >> 32,
        x[2] & 0xffff_ffff,
        x[3] >> 32,
        x[3] & 0xffff_ffff,
        x[4]
    );
    if let Some((x, _)) = shard_sum(tag!("routestats")).await {
        if x[0] > 0 {
            say!("netstat: {} connection(s) routed to a holder of their own, {} route(s) in use", x[0], x[1]);
        }
    }
    let Some((x, _)) = shard_sum(tag!("ringstats")).await else { return };
    if x[0] > 0 {
        say!("netstat: {} socket ring(s): {} submission(s), {} completion(s), {} wake-up(s) sent; {} receive chunk(s) in use", x[0], x[1], x[2], x[3], x[4]);
        if let Some((x, _)) = shard_sum(tag!("refstats")).await {
            say!("netstat: {} write(s) by file-cache reference ({} bytes); {} bytes copied from transmit chunks", x[0], x[1], x[2]);
        }
    }
}

async fn mem() {
    let Some(d) = answer(cap(tag!("memory")), Message::new(tag!("stats"))).await else { return };
    let x = d.data;
    say!("mem: kernel heap {} bytes in use outside envelope pools ({} in them); {} of {} frames in use; {} buffer(s)", x[0] - x[4], x[4], x[1], x[2], x[3]);
    let Some(d) = answer(cap(tag!("memory")), Message::new(tag!("counts"))).await else { return };
    say!("mem: {} actor(s), {} domain(s)", d.data[0], d.data[1]);
}

async fn time() {
    if let Some(d) = answer(cap(tag!("timer")), Message::new(tag!("now"))).await {
        say!("time: {} ms since boot", d.data[0] * 1000 / sh().timebase.max(1));
    }
}

/// Spawn a helper in the shell's own domain running `entry`.
async fn spawn_helper(entry: u64) -> Option<CapSlot> {
    let mut m = Message::with(tag!("actor"), [entry, 0]);
    m.caps[0] = cap(tag!("domain"));
    let d = answer(cap(tag!("spawn")), m).await?;
    if d.tag != tag!("actor") {
        return None;
    }
    rt::keep(d.caps[0]).ok()
}

fn monitor(helper: CapSlot) -> Option<rt::exec::Asked> {
    let mut m = Message::new(tag!("monitor"));
    m.caps[0] = helper;
    ask(cap(tag!("spawn")), &m).ok()
}

async fn spin() {
    let Some(h) = spawn_helper(spinner_main as *const () as usize as u64).await else { return };
    let Some(watch) = monitor(h) else { return };
    let _ = rt::send(h, NO_CAP, &Message::new(tag!("spin")));
    let _ = rt::drop_cap(h);
    let d = watch.await;
    let overrun = d.data[0] == down::OVERRUN;
    say!("spin: the kernel ended the helper after its time slice: #down({})", if overrun { "overrun" } else { "?" });
}

async fn crash() {
    let Some(h) = spawn_helper(helper_main as *const () as usize as u64).await else {
        sh().ok = false;
        return;
    };
    // Watch the helper and ask it to fault; wait for both answers.
    let (Some(watch), Ok(req)) = (monitor(h), ask(h, &Message::new(tag!("crash")))) else {
        sh().ok = false;
        return;
    };
    let _ = rt::drop_cap(h);
    let (broken, down) = join(req, watch).await;
    let holder_dead = broken.kind == kind::BROKEN && broken.data[0] == BrokenReason::HolderDead as u64;
    say!("crash: our request came back as #broken({})", BrokenReason::from_u64(broken.data[0]).map_or("?", |r| r.name()));
    let faulted = down.data[0] == down::FAULTED;
    say!("crash: monitor got #down({})", if faulted { "faulted" } else { "stopped" });
    sh().ok &= holder_dead && faulted;
    say!("crash: the shell is still here");
}

async fn exit() {
    say!("bye ({} commands)", sh().commands);
    // Report once the console has written everything.
    flush().await;
    let s = sh();
    let _ = rt::send(cap(tag!("report")), NO_CAP, &Message::with(tag!("done"), [s.ok as u64, s.commands]));
}

/// The capability name a command needs, if any.
fn needs(word: &str, rest: &str) -> Option<u64> {
    Some(match word {
        "ls" | "write" | "cat" | "rm" | "cp" | "sum" => tag!("fs"),
        "run" | "revoke" => tag!("root"),
        "crash" if !rest.trim().is_empty() => tag!("root"),
        "crash" | "spin" => tag!("spawn"),
        "trace" => tag!("tracer"),
        "ping" | "netstat" | "netloss" => tag!("net"),
        "names" => tag!("names"),
        "mem" => tag!("memory"),
        "time" => tag!("timer"),
        _ => return None,
    })
}

/// A session shell (SSH design, step 1) is granted fewer names than the
/// console shell: a command whose name it lacks is not permitted. Missing
/// hardware still answers "no disk" or "no network".
fn denied(word: &str, rest: &str) -> bool {
    let s = sh();
    let Some(name) = needs(word, rest) else { return false };
    let absent = match word {
        "ls" | "run" | "revoke" | "write" | "cat" | "rm" | "cp" | "sum" => !s.disk,
        "ping" | "netstat" | "netloss" => !s.network,
        _ => false,
    };
    !absent && !s.caps.has(name)
}

/// Run a command line. Commands that wait start a task; the prompt comes
/// back when it ends.
fn run(cmd: &str) {
    let cmd = cmd.trim();
    let (word, rest) = cmd.split_once(' ').unwrap_or((cmd, ""));
    if word.is_empty() {
        return prompt();
    }
    let s = sh();
    s.commands += 1;
    let net = s.network;
    if denied(word, rest) {
        say!("{}: not permitted", word);
        return prompt();
    }
    match word {
        "help" => {
            say!("commands: help, echo <text>, time, crash [blk|fs|net|web|web1..3|ssh], spin, ls, run <program>, revoke, names, trace on|off|dump, ping [address], netstat, netloss <n>, push <text>, mem, exit");
            say!("files: ls, write <file> <text>, cat <file>, cp <from> <to>, sum <file>, rm <file>");
        }
        "ls" | "run" | "revoke" | "write" | "cat" | "rm" | "cp" | "sum" if !s.disk => say!("{}: no disk", word),
        "trace" => match rest.trim() {
            "on" => return start(trace(tag!("start")), After::Prompt),
            "off" => return start(trace(tag!("stop")), After::Prompt),
            "" | "dump" => return start(trace_dump(), After::Prompt),
            _ => say!("usage: trace on|off|dump"),
        },
        "ls" => return start(ls(), After::Prompt),
        "write" | "cat" | "rm" | "cp" | "sum" if rest.trim().is_empty() => {
            say!("usage: write <file> <text>, cat <file>, cp <from> <to>, sum <file>, rm <file>")
        }
        "write" | "cat" | "rm" | "cp" | "sum" => {
            let arg = rest.trim().as_bytes();
            let mut buf = [0u8; 128];
            let n = arg.len().min(buf.len());
            buf[..n].copy_from_slice(&arg[..n]);
            return match word {
                "write" => start(write_file(buf, n), After::Prompt),
                "cat" => start(cat(buf, n), After::Prompt),
                "cp" => start(cp(buf, n), After::Prompt),
                "sum" => start(sum(buf, n), After::Prompt),
                _ => start(rm(buf, n), After::Prompt),
            };
        }
        "revoke" => return start(revoke(), After::Prompt),
        "run" => {
            let name = rest.trim().as_bytes();
            let mut buf = [0u8; 128];
            let n = name.len().min(buf.len());
            buf[..n].copy_from_slice(&name[..n]);
            return start(run_program(buf, n), After::Prompt);
        }
        "ping" | "netstat" | "netloss" if !net => say!("{}: no network", word),
        "ping" => {
            let addr = if rest.trim().is_empty() { "10.0.2.2" } else { rest.trim() };
            match parse_ip(addr) {
                Some(ip) => {
                    say!("ping: echo request to {}", addr);
                    return start(ping(ip), After::Prompt);
                }
                None => say!("ping: not an IPv4 address: {}", addr),
            }
        }
        "netloss" => {
            let n = rest.trim().parse::<u64>().unwrap_or(0);
            for name in SHARDS {
                if sh().caps.has(name) {
                    let _ = rt::send(cap(name), NO_CAP, &Message::with(tag!("lossy"), [n]));
                }
            }
            if n == 0 {
                say!("netloss: off");
            } else {
                say!("netloss: dropping every {}th tcp data segment the stack sends", n);
            }
        }
        "netstat" => return start(netstat(), After::Prompt),
        "mem" => return start(mem(), After::Prompt),
        "push" if !net => say!("push: no network"),
        "push" => {
            let t = rest.trim().as_bytes();
            let mut buf = [0u8; 128];
            let n = t.len().min(buf.len());
            buf[..n].copy_from_slice(&t[..n]);
            return start(push(buf, n), After::Prompt);
        }
        "spin" => {
            say!("spin: starting a helper that never returns from its handler");
            return start(spin(), After::Prompt);
        }
        "echo" => say!("{}", rest),
        "time" => return start(time(), After::Prompt),
        "crash" if rest.trim().is_empty() => {
            say!("crash: spawning a helper in this domain and asking it to fault");
            return start(crash(), After::Prompt);
        }
        "crash" if !s.disk => say!("crash: no supervised services without a disk"),
        "crash" => {
            let name = rest.trim().as_bytes();
            let mut buf = [0u8; 128];
            let n = name.len().min(buf.len());
            buf[..n].copy_from_slice(&name[..n]);
            say!("crash {}: asking the supervisor to make it fault", rest.trim());
            return start(crash_service(buf, n), After::Prompt);
        }
        "names" => return start(names(), After::Prompt),
        "exit" => return start(exit(), After::Nothing),
        _ => say!("unknown command: {}", word),
    }
    prompt()
}

fn input(b: u8) {
    let s = sh();
    match b {
        b'\r' | b'\n' => {
            write(b"\r\n");
            let n = s.len;
            s.len = 0;
            let mut copy = [0u8; 128];
            copy[..n].copy_from_slice(&s.line[..n]);
            run(core::str::from_utf8(&copy[..n]).unwrap_or(""));
        }
        0x7f | 0x08 => {
            if s.len > 0 {
                s.len -= 1;
                write(b"\x08 \x08");
            }
        }
        b if (0x20..0x7f).contains(&b) && s.len < s.line.len() => {
            s.line[s.len] = b;
            s.len += 1;
            write(&[b]);
        }
        _ => {}
    }
}

fn shell(state: usize, d: &'static Delivery) {
    handle(state, d);
    // A task that just ended hands over to what comes after it. That can
    // start another task which ends at once (an `ls` whose send fails), so
    // look again until one is still waiting.
    while sh().busy && sh().exec.idle() {
        let s = sh();
        s.busy = false;
        match core::mem::replace(&mut s.after, After::Nothing) {
            After::Prompt => prompt(),
            After::Replay => replay(),
            After::Nothing => {}
        }
    }
    send_out();
}

fn handle(_state: usize, d: &'static Delivery) {
    let s = sh();
    if s.exec.deliver(d) {
        return;
    }
    if s.caps.grant(d) {
        if d.data.contains(&tag!("net")) {
            // Our capability to the stack is badged and SEND-only: we
            // cannot mint a connection's badge (bit 63) from it, so we
            // cannot write to or close anyone else's connection.
            let forged = rt::mint(cap(tag!("net")), 1 << 63, rt::abi::rights::SEND);
            s.ok &= forged.is_err();
            if forged.is_ok() {
                say!("shell: FAIL minted a connection badge from the stack capability");
            }
        }
        return;
    }
    match d.tag {
        t if t == tag!("start") => {
            rt::println!("shell: started");
            s.timebase = d.data[0];
        }
        t if t == tag!("ready") => {
            s.disk = d.data[0] != 0;
            s.network = d.data[1] != 0;
            say!("Stage shell, running in its own domain. Type help.");
            prompt();
        }
        t if t == tag!("byte") => typed(d.data[0] as u8),
        // A session's terminal sends what was typed as one payload.
        t if t == tag!("bytes") => {
            for &b in unsafe { d.payload() } {
                typed(b);
            }
        }
        t if t == tag!("writable") => unsafe { OUT_BLOCKED = false },
        _ => {}
    }
}

/// One typed byte: run it now, or keep it while a command is running.
fn typed(b: u8) {
    let s = sh();
    if s.busy || s.ahead_head != s.ahead_tail {
        // A command is still running: keep the input for later.
        if s.ahead_tail - s.ahead_head < AHEAD {
            s.ahead[s.ahead_tail % AHEAD] = b;
            s.ahead_tail += 1;
        }
    } else {
        input(b);
    }
}

fn parse_ip(s: &str) -> Option<u32> {
    let mut ip = 0u32;
    let mut parts = 0;
    for p in s.split('.') {
        ip = ip << 8 | p.parse::<u8>().ok()? as u32;
        parts += 1;
    }
    (parts == 4).then_some(ip)
}

struct Ip(u32);
impl core::fmt::Display for Ip {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        let b = self.0.to_be_bytes();
        write!(f, "{}.{}.{}.{}", b[0], b[1], b[2], b[3])
    }
}

/// The helper spawned by `crash`, in the shell's own domain.
fn helper(_state: usize, d: &Delivery) {
    if d.tag == tag!("crash") {
        rt::crash();
    }
}

rt::entry!(_start, shell);
rt::entry!(helper_main, helper);

/// The helper spawned by `spin`: never returns.
fn spinner(_state: usize, d: &Delivery) {
    if d.tag == tag!("spin") {
        loop {
            core::hint::spin_loop();
        }
    }
}

rt::entry!(spinner_main, spinner);
