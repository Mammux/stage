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
//! `ls [HOST:]`, `run <program> [&]`, `write <file> <text>`, `cat <file>`,
//! `cp <from> <to>`, `sum <file>`, `rm <file>`, `revoke`, `names`, `trace on|off|dump|filter`,
//! `ping [address]`, `netstat`, `netloss <n>`, `push <text>`, `mem`,
//! `links`, `link connect [IP:]PORT`, `link close NAME`, `exit`. `links` and `link` ask the
//! root actor, which keeps the links to other instances.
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
//! dump does not mix with shell output. A file name `HOST:NAME` is on
//! the linked instance `HOST`'s disk (`link=`): the file commands look
//! `fs@HOST` up in the name server, where root registered the bridge's
//! proxy for that instance's file system, and use it as they use `fs`;
//! `run HOST:NAME` leaves that to root. `HOST:run COMMAND` asks root to
//! have the linked instance `HOST` run the command there (`#runon`):
//! names in it are resolved on `HOST`, and the program writes to our
//! terminal.
//! `crash` spawns a helper actor in
//! the shell's own domain, monitors it and asks it to fault: the shell
//! gets `#broken(HolderDead)` and `#down(faulted)` and keeps running.
#![no_std]
#![no_main]

use core::fmt::Write;

use rt::domain::{Memory, Spawn};
use rt::fs::{Fs, FsError};
use rt::abi::{down, kind, tag, BrokenReason, CapSlot, Delivery, Message, NO_CAP, PAYLOAD_MAX};
use rt::exec::{ask, ask_buf, call, join, CallError, Executor};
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
    exec: Executor<2, 256>,
    /// Programs run in the background (`run NAME &`, the clock app): their
    /// tasks wait for `#exited` without keeping the prompt.
    bg: Executor<2, 256>,
    /// A task is running; typed input queues in `ahead` meanwhile.
    busy: bool,
    after: After,
    replaying: bool,
    lisp: bool,
    interpreter: lisp::Interpreter,
    ahead: [u8; AHEAD],
    ahead_head: usize,
    ahead_tail: usize,
    /// The working directory, a path from the file system capability's
    /// directory without a leading `/` (empty: that directory).
    cwd: [u8; 128],
    cwd_len: usize,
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
    bg: Executor::new(),
    busy: false,
    after: After::Nothing,
    replaying: false,
    lisp: false,
    interpreter: lisp::Interpreter::new(),
    ahead: [0; AHEAD],
    ahead_head: 0,
    ahead_tail: 0,
    cwd: [0; 128],
    cwd_len: 0,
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
    write(if sh().lisp { b"lisp> " } else { b"stage> " });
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

async fn trace(t: u64) {
    if let Some(d) = call(cap(tag!("tracer")), &Message::new(t)).await.ok() {
        say!("trace: done ({} events dumped)", d.data[0]);
    }
}

async fn trace_dump() {
    // Let the console catch up first.
    flush().await;
    trace(tag!("dump")).await;
}

async fn trace_filter(actor: u64, add: bool) {
    let m = Message::with(tag!("filter"), [actor, add as u64]);
    if let Some(d) = call(cap(tag!("tracer")), &m).await.ok() {
        if actor == 0 {
            say!("trace: filter cleared");
        } else if add {
            say!("trace: filtering {} actor(s)", d.data[0]);
        } else {
            say!("trace: filter has {} actor(s)", d.data[0]);
        }
    }
}

/// The file system, through the caretaker root put in front of it
/// (direction 10): after `revoke`, requests fail with `Dead`.
fn fs() -> Fs {
    Fs(cap(tag!("fs")))
}

/// The file system `name` is on, and the name without its `HOST:`. A
/// linked instance's (`HOST:` before the name) comes from the name
/// server, where root registered it as `fs@HOST`, as a capability of our
/// own to the bridge's proxy: give it back with [`release`].
async fn locate(name: &[u8]) -> Result<(Fs, &[u8]), &'static str> {
    let Some(i) = name.iter().position(|&c| c == b':') else { return Ok((fs(), name)) };
    let (host, rest) = (&name[..i], &name[i + 1..]);
    if host.is_empty() || host.len() > 16 {
        return Err("not an instance name");
    }
    if !sh().caps.has(tag!("names")) {
        return Err("not permitted");
    }
    let mut label = [0u8; 19];
    label[..3].copy_from_slice(b"fs@");
    label[3..3 + host.len()].copy_from_slice(host);
    let label = core::str::from_utf8(&label[..3 + host.len()]).map_err(|_| "not an instance name")?;
    match rt::nameserver::lookup(cap(tag!("names")), rt::abi::tag_of(label), false).await {
        Ok(c) => Ok((Fs(c), rest)),
        Err(_) => Err("no link to that instance (see links)"),
    }
}

fn release(f: Fs) {
    if f.0 != cap(tag!("fs")) {
        let _ = rt::drop_cap(f.0);
    }
}

/// `ls [DIR]`, or `ls HOST:[DIR]` for a linked instance's disk. A long
/// directory comes in several messages.
async fn ls(line: [u8; 128], len: usize) {
    let arg = core::str::from_utf8(&line[..len]).unwrap_or("?");
    let (fs, path) = match locate(&line[..len]).await {
        Ok(x) => x,
        Err(e) => return say!("ls {}: {}", arg, e),
    };
    let mut out = [0u8; PAYLOAD_MAX];
    let (mut files, mut dirs, mut skip) = (0u64, 0u64, 0u64);
    let r = loop {
        let l = match fs.list_at(path, skip, &mut out).await {
            Ok(l) => l,
            Err(e) => break Err(e),
        };
        let mut lines = 0;
        for line in out[..l.len].split(|&b| b == b'\n').filter(|l| !l.is_empty()) {
            lines += 1;
            if line.iter().position(|&b| b == b' ').is_some_and(|i| i > 0 && line[i - 1] == b'/') {
                dirs += 1;
            } else {
                files += 1;
            }
            write(b"  ");
            write(line);
            write(b"\r\n");
        }
        skip += lines;
        if lines == 0 || skip >= l.count {
            break Ok(l.free_bytes);
        }
        flush().await;
    };
    release(fs);
    match r {
        Ok(free) => say!("{} file(s), {} director(ies), {} KiB free", files, dirs, free / 1024),
        Err(e) if arg.is_empty() => say!("ls: {}", e),
        Err(e) => say!("ls {}: {}", arg, e),
    }
}

/// `rm -r <path>`: a file, or a directory and everything in it.
async fn rm_all(line: [u8; 128], len: usize) {
    let name = core::str::from_utf8(&line[..len]).unwrap_or("?");
    let (fs, fname) = match locate(&line[..len]).await {
        Ok(x) => x,
        Err(e) => return say!("rm {}: {}", name, e),
    };
    let res = fs.remove_all(fname).await;
    release(fs);
    match res {
        Ok(n) => say!("rm: removed {} ({} entr(ies))", name, n),
        Err(e) => say!("rm {}: {}", name, e),
    }
}

/// `mv <from> <to>`: rename or move, in one step. Into a directory that
/// exists, the entry keeps its name.
async fn mv(line: [u8; 128], len: usize) {
    let Some((from, to)) = two(&line[..len]) else { return say!("usage: mv <from> <to>") };
    if from.contains(&b':') || to.contains(&b':') {
        return say!("mv: only on this instance's disk");
    }
    let mut path = [0u8; 256];
    path[..to.len()].copy_from_slice(to);
    let mut n = to.len();
    if fs().list_at(to, 0, &mut []).await.is_ok() {
        let base = from.rsplit(|&c| c == b'/').next().unwrap_or(from);
        let sep = (n > 0) as usize;
        if sep == 1 {
            path[n] = b'/';
        }
        path[n + sep..n + sep + base.len()].copy_from_slice(base);
        n += sep + base.len();
    }
    let (f, t) = (core::str::from_utf8(from).unwrap_or("?"), core::str::from_utf8(&path[..n]).unwrap_or("?"));
    match fs().rename(from, &path[..n]).await {
        Ok(()) => say!("mv: {} is now {}", f, t),
        Err(e) => say!("mv {} {}: {}", f, t, e),
    }
}

/// `cd [DIR]`: the shell's working directory, checked to be one.
async fn cd(line: [u8; 128], len: usize) {
    let arg = core::str::from_utf8(&line[..len]).unwrap_or("?");
    match fs().list_at(&line[..len], 0, &mut []).await {
        Ok(_) => {
            let s = sh();
            s.cwd[..len].copy_from_slice(&line[..len]);
            s.cwd_len = len;
        }
        Err(e) => say!("cd /{}: {}", arg, e),
    }
}

/// `mkdir DIR`.
async fn mkdir(line: [u8; 128], len: usize) {
    let name = core::str::from_utf8(&line[..len]).unwrap_or("?");
    let (fs, path) = match locate(&line[..len]).await {
        Ok(x) => x,
        Err(e) => return say!("mkdir {}: {}", name, e),
    };
    let res = fs.mkdir(path).await;
    release(fs);
    match res {
        Ok(()) => say!("mkdir: made {}", name),
        Err(e) => say!("mkdir {}: {}", name, e),
    }
}

/// A path for the file system: `arg` from the working directory (or the
/// root, if it starts with `/`), with `.` and `..` worked out here, since
/// the file system has neither. A `HOST:` path is left as it is. `None`
/// if it does not fit.
fn resolve(arg: &[u8], out: &mut [u8; 128]) -> Option<usize> {
    if arg.contains(&b':') {
        let n = arg.len().min(out.len());
        out[..n].copy_from_slice(&arg[..n]);
        return Some(n);
    }
    let s = sh();
    let mut len = 0;
    if !arg.starts_with(b"/") {
        out[..s.cwd_len].copy_from_slice(&s.cwd[..s.cwd_len]);
        len = s.cwd_len;
    }
    for part in arg.split(|&c| c == b'/').filter(|p| !p.is_empty() && *p != b".") {
        if part == b".." {
            len = out[..len].iter().rposition(|&c| c == b'/').unwrap_or(0);
            continue;
        }
        let sep = (len > 0) as usize;
        if len + sep + part.len() > out.len() {
            return None;
        }
        if sep == 1 {
            out[len] = b'/';
        }
        out[len + sep..len + sep + part.len()].copy_from_slice(part);
        len += sep + part.len();
    }
    Some(len)
}

/// `write <name> <text>` (direction 13): a new version of the file with
/// the text and a newline, through a writer, committed in one step.
async fn write_file(line: [u8; 128], len: usize) {
    let l = &line[..len];
    let (name, text) = match l.iter().position(|&b| b == b' ') {
        Some(i) => (&l[..i], &l[i + 1..]),
        None => (l, &l[len..]),
    };
    let fname = core::str::from_utf8(name).unwrap_or("?");
    let mut body = [0u8; 129];
    body[..text.len()].copy_from_slice(text);
    body[text.len()] = b'\n';
    let (fs, name) = match locate(name).await {
        Ok(x) => x,
        Err(e) => return say!("write {}: {}", fname, e),
    };
    let res = async {
        let mut w = fs.create(name).await?;
        w.write(&body[..text.len() + 1]).await?;
        w.commit().await
    };
    let res = res.await;
    release(fs);
    match res {
        Ok(len) => say!("write: {} now has {} byte(s)", fname, len),
        Err(e) => say!("write {}: {}", fname, e),
    }
}

/// `cat <name>`: the file's first 16 KiB.
async fn cat(line: [u8; 128], len: usize) {
    const MAX: u64 = 16 * 1024;
    let name = core::str::from_utf8(&line[..len]).unwrap_or("?");
    let (fs, fname) = match locate(&line[..len]).await {
        Ok(x) => x,
        Err(e) => return say!("cat {}: {}", name, e),
    };
    let res = async {
        let file = fs.open(fname).await?;
        let mut buf = [0u8; PAYLOAD_MAX];
        let mut off = 0;
        while off < file.size.min(MAX) {
            let n = fs.read(file, off, &mut buf).await?.min((MAX - off) as usize);
            for part in buf[..n].split_inclusive(|&b| b == b'\n') {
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
        Ok::<u64, FsError>(file.size)
    };
    let res = res.await;
    release(fs);
    match res {
        Ok(size) => {
            if size > MAX {
                say!("cat: ... {} more byte(s)", size - MAX);
            }
            say!("cat: {} byte(s)", size);
        }
        Err(e) => say!("cat {}: {}", name, e),
    }
}

/// Split `a b` into two names.
fn two(line: &[u8]) -> Option<(&[u8], &[u8])> {
    let i = line.iter().position(|&b| b == b' ')?;
    let (a, b) = (&line[..i], line[i + 1..].trim_ascii());
    (!a.is_empty() && !b.is_empty()).then_some((a, b))
}

/// `cp <from> <to>` (direction 13): read one file and write a new version
/// of the other, 2 KiB at a time, then commit. Either may be on a linked instance (`HOST:`).
async fn cp(line: [u8; 128], len: usize) {
    let Some((from, to)) = two(&line[..len]) else { return say!("usage: cp <from> <to>") };
    let (f, t) = (core::str::from_utf8(from).unwrap_or("?"), core::str::from_utf8(to).unwrap_or("?"));
    let (src, from) = match locate(from).await {
        Ok(x) => x,
        Err(e) => return say!("cp {}: {}", f, e),
    };
    let (dst, to) = match locate(to).await {
        Ok(x) => x,
        Err(e) => {
            release(src);
            return say!("cp {}: {}", t, e);
        }
    };
    copy(src, from, f, dst, to, t).await;
    release(src);
    release(dst);
}

async fn copy(src: Fs, from: &[u8], f: &str, dst: Fs, to: &[u8], t: &str) {
    let file = match src.open(from).await {
        Ok(x) => x,
        Err(e) => return say!("cp {}: {}", f, e),
    };
    let mut w = match dst.create(to).await {
        Ok(w) if w.room < file.size => return say!("cp {}: no free run of {} bytes ({} at most)", t, file.size, w.room),
        Ok(w) => w,
        Err(e) => return say!("cp {}: {}", t, e),
    };
    say!("cp: copying {} byte(s) from {} to {}", file.size, f, t);
    flush().await;
    let t0 = rt::time();
    let mut buf = [0u8; PAYLOAD_MAX];
    let res = async {
        let mut off = 0;
        while off < file.size {
            let n = src.read(file, off, &mut buf).await?;
            w.write(&buf[..n]).await?;
            off += n as u64;
        }
        w.commit().await
    };
    let res = res.await;
    let us = (rt::time() - t0) * 1_000_000 / sh().timebase.max(1);
    match res {
        Ok(n) => say!("cp: {} byte(s) to {} in {}.{:03} s", n, t, us / 1_000_000, us / 1000 % 1000),
        Err(e) => say!("cp {}: {}", t, e),
    }
}

/// `sum <name>`: FNV-1a over the file's bytes, to compare copies.
async fn sum(line: [u8; 128], len: usize) {
    let name = core::str::from_utf8(&line[..len]).unwrap_or("?");
    let (fs, fname) = match locate(&line[..len]).await {
        Ok(x) => x,
        Err(e) => return say!("sum {}: {}", name, e),
    };
    let res = async {
        let file = fs.open(fname).await?;
        let mut buf = [0u8; PAYLOAD_MAX];
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        let mut off = 0;
        while off < file.size {
            let n = fs.read(file, off, &mut buf).await?;
            for &b in &buf[..n] {
                h = (h ^ b as u64).wrapping_mul(0x0100_0000_01b3);
            }
            off += n as u64;
        }
        Ok::<_, FsError>((h, file.size))
    };
    let res = res.await;
    release(fs);
    match res {
        Ok((h, size)) => say!("sum: {} {:016x} {} byte(s)", name, h, size),
        Err(e) => say!("sum {}: {}", name, e),
    }
}

/// `rm <name>`.
async fn rm(line: [u8; 128], len: usize) {
    let name = core::str::from_utf8(&line[..len]).unwrap_or("?");
    let (fs, fname) = match locate(&line[..len]).await {
        Ok(x) => x,
        Err(e) => return say!("rm {}: {}", name, e),
    };
    let res = fs.remove(fname).await;
    release(fs);
    match res {
        Ok(()) => say!("rm: removed {}", name),
        Err(e) => say!("rm {}: {}", name, e),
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
        t if t == tag!("failed") => say!("crash {}: {}", service, d.payload_str(&mut [0; 128], "failed")),
        t if t == tag!("killed") => say!("crash {}: connection {}'s actor domain killed", service, d.data[0]),
        _ => say!("crash {}: no answer", service),
    }
}

/// `names`: what the name server has registered.
async fn names() {
    let Some(d) = call(cap(tag!("names")), &Message::new(tag!("list"))).await.ok() else {
        return say!("names: no name server");
    };
    if d.tag != tag!("names") {
        return say!("names: no answer");
    }
    let mut o = Out { buf: [0; 256], len: 0 };
    let _ = write!(o, "names: {} registered:", d.data[0]);
    d.with_payload(|p| {
        for n in p.split(|&b| b == b'\n').filter(|l| !l.is_empty()) {
            let _ = write!(o, " {}", core::str::from_utf8(n).unwrap_or("?"));
        }
    });
    let _ = o.write_str("\r\n");
    write(&o.buf[..o.len]);
}

/// `links`: root's table of links to other instances.
async fn links() {
    match call(cap(tag!("root")), &Message::new(tag!("links"))).await {
        Ok(d) => d.with_payload(|p| {
            for line in p.split(|&b| b == b'\n').filter(|l| !l.is_empty()) {
                write(b"links: ");
                write(line);
                write(b"\r\n");
            }
        }),
        Err(_) => say!("links: no answer"),
    }
}

/// `link connect [IP:]PORT`: root links to the instance there (by
/// default on the host, 10.0.2.2, which QEMU forwards on).
async fn link_to(ip: u32, port: u16) {
    match call(cap(tag!("root")), &Message::with(tag!("linkto"), [ip as u64, port as u64])).await {
        Ok(d) => say!("link: {}", d.payload_str(&mut [0; 128], "no answer")),
        Err(_) => say!("link: no answer"),
    }
}

/// `link tamper NAME` (a test hook): the link to NAME sends its next
/// frame with a bit flipped, and the other side must end the link.
async fn link_tamper(name: [u8; 128], len: usize) {
    match ask_buf(cap(tag!("root")), &Message::new(tag!("linktamper")), &name[..len]) {
        Ok(a) => {
            let d = a.await;
            say!("link: {}", d.payload_str(&mut [0; 128], "no answer"))
        }
        Err(_) => say!("link: no answer"),
    }
}

/// `link close NAME`: close the link to NAME and stop retrying it.
async fn link_close(name: [u8; 128], len: usize) {
    match ask_buf(cap(tag!("root")), &Message::new(tag!("linkclose")), &name[..len]) {
        Ok(a) => {
            let d = a.await;
            say!("link: {}", d.payload_str(&mut [0; 128], "no answer"))
        }
        Err(_) => say!("link: no answer"),
    }
}

/// `link rekey NAME`: rekey the up link to NAME in band.
async fn link_rekey(name: [u8; 128], len: usize) {
    match ask_buf(cap(tag!("root")), &Message::new(tag!("linkrekey")), &name[..len]) {
        Ok(a) => {
            let d = a.await;
            if d.tag == tag!("ok") {
                say!("link: rekeyed the link to {}", core::str::from_utf8(&name[..len]).unwrap_or("?"));
            } else if d.tag == tag!("failed") || d.tag == tag!("error") {
                say!("link: {}", d.payload_str(&mut [0; 128], "could not rekey the link"));
            } else {
                say!("link: no answer");
            }
        }
        Err(_) => say!("link: no answer"),
    }
}

/// `link revoke NAME`: remove NAME from the trust table and close its link.
async fn link_revoke(name: [u8; 128], len: usize) {
    match ask_buf(cap(tag!("root")), &Message::new(tag!("linkrevoke")), &name[..len]) {
        Ok(a) => {
            let d = a.await;
            if d.tag == tag!("ok") {
                say!("link: revoked {}", core::str::from_utf8(&name[..len]).unwrap_or("?"));
            } else {
                say!("link: {}", d.payload_str(&mut [0; 128], "not revoked"));
            }
        }
        Err(_) => say!("link: no answer"),
    }
}

/// `delegate PEER` / `undelegate PEER`: grant or revoke a linked peer's
/// access to this local account's home directory.
async fn delegate(peer: [u8; 128], len: usize, add: bool) {
    use rt::protocols::users::Request as UsersRequest;
    let name = core::str::from_utf8(&peer[..len]).unwrap_or("?");
    let req = if add { UsersRequest::Delegate { scope: 0, peer: &peer[..len] } } else { UsersRequest::Undelegate { peer: &peer[..len] } };
    let wire = req.encode();
    let what = if add { "delegate" } else { "undelegate" };
    let Ok(a) = ask_buf(cap(tag!("users")), &wire.message, wire.payload) else {
        say!("{}: no answer", what);
        return;
    };
    let d = a.await;
    if d.tag == tag!("ok") {
        say!("{}: {} {}", what, if add { "granted home to" } else { "revoked home from" }, name);
    } else if d.tag == tag!("error") {
        say!("{} {}: failed (#{})", what, name, d.data[0]);
    } else {
        say!("{} {}: no answer", what, name);
    }
}

async fn revoke() {
    match call(cap(tag!("root")), &Message::new(tag!("revoke"))).await {
        Ok(d) if d.tag == tag!("ok") => say!("revoke: the root actor revoked our file system capability"),
        Ok(d) if d.tag == tag!("failed") => say!("revoke: {}", d.payload_str(&mut [0; 128], "failed")),
        Ok(_) | Err(CallError::Send(_)) => {}
        Err(e) => say!("revoke: no answer (#{})", if matches!(e, CallError::Refused(_)) { "error" } else { "broken" }),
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
    report_run(&a.await, &name[..len]);
}

/// `HOST:run COMMAND`: root sends the command to the linked instance
/// `HOST`'s runner, which loads the program there from its own disk
/// (names in the command are resolved there) and starts it with only a
/// console: our `tty`, or root's console for the console shell.
async fn run_on(line: [u8; 128], len: usize) {
    let mut m = Message::new(tag!("runon"));
    m.caps[0] = cap(tag!("tty"));
    let Ok(a) = ask_buf(cap(tag!("root")), &m, &line[..len]) else { return };
    // "HOST COMMAND": the program is the command's first word.
    let cmd = line[..len].splitn(2, |&c| c == b' ').nth(1).unwrap_or(&[]);
    report_run(&a.await, cmd);
}

/// What became of a `#run` or `#runon` of the command `line`.
fn report_run(d: &rt::exec::Reply, line: &[u8]) {
    if let Ok(rt::program::Response::Exited { code }) = rt::program::Response::decode(d, &[]) {
        let line = core::str::from_utf8(line).unwrap_or("");
        return say!("run: {} exited with code {}", line.split(' ').next().unwrap_or("the program"), code);
    }
    match d.tag {
        t if t == tag!("failed") => say!("run: {}", d.payload_str(&mut [0; 128], "failed")),
        t => say!("run: no answer (#{})", if t == tag!("error") { "error" } else { "broken" }),
    }
}

async fn ping(ip: u32) {
    let Some(d) = call(cap(tag!("net")), &Message::with(tag!("ping"), [ip as u64])).await.ok() else { return };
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
        let d = call(cap(name), &Message::new(tag)).await.ok()?;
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
            say!("netstat: {} connection(s) routed to a holder of their own, {} route(s) in use, {} reset because their holder died", x[0], x[1], x[2]);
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
    let memory = Memory(cap(tag!("memory")));
    let Ok(x) = memory.stats().await else { return };
    say!("mem: kernel heap {} bytes in use outside envelope pools ({} in them); {} of {} frames in use; {} buffer(s)", x.heap - x.pooled, x.pooled, x.frames_used, x.frames, x.buffers);
    let Ok((actors, domains)) = memory.counts().await else { return };
    say!("mem: {} actor(s), {} domain(s)", actors, domains);
}

async fn time() {
    if let Some(d) = call(cap(tag!("timer")), &Message::new(tag!("now"))).await.ok() {
        say!("time: {} ms since boot", d.data[0] * 1000 / sh().timebase.max(1));
    }
}

/// Spawn a helper in the shell's own domain running `entry`.
async fn spawn_helper(entry: u64) -> Option<CapSlot> {
    Spawn(cap(tag!("spawn"))).actor(cap(tag!("domain")), entry, 0).await.ok()
}

fn monitor(helper: CapSlot) -> Option<rt::exec::Asked> {
    Spawn(cap(tag!("spawn"))).monitor(helper).ok()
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
        "ls" | "write" | "cat" | "rm" | "cp" | "sum" | "cd" | "pwd" | "mkdir" | "rmdir" | "mv" => tag!("fs"),
        "run" | "revoke" | "links" | "link" => tag!("root"),
        "delegate" | "undelegate" => tag!("users"),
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
        "ls" | "run" | "revoke" | "write" | "cat" | "rm" | "cp" | "sum" | "cd" | "pwd" | "mkdir" | "rmdir" | "mv" => !s.disk,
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
    if let Some(host) = word.strip_suffix(":run").filter(|h| !h.is_empty()) {
        if !s.caps.has(tag!("root")) {
            say!("{}: not permitted", word);
            return prompt();
        }
        if rest.trim().is_empty() {
            say!("usage: {}:run <program> [args]", host);
            return prompt();
        }
        // "HOST COMMAND" for root.
        let mut buf = [0u8; 128];
        let mut o = Out { buf: [0; 256], len: 0 };
        let _ = write!(o, "{} {}", host, rest.trim());
        let n = o.len.min(buf.len());
        buf[..n].copy_from_slice(&o.buf[..n]);
        return start(run_on(buf, n), After::Prompt);
    }
    match word {
        "help" => {
            say!("commands: help, echo <text>, time, lisp, crash [blk|fs|console|shell|net|web|web1..3|tcpip|tcpip1..3|echod|inetd|ssh], spin, ls, run <program> [&], revoke, names, trace on|off|dump|filter, ping [address], netstat, netloss <n>, push <text>, mem, exit");
            say!("files: ls [dir], write <file> <text>, cat <file>, cp <from> <to>, mv <from> <to>, sum <file>, rm [-r] <path>, mkdir <dir>, rmdir <dir>, cd [dir], pwd");
            say!("links: links, link connect [IP:]PORT, link close NAME, delegate PEER, undelegate PEER; linked instances' disks: HOST:<file>, e.g. ls beta:, cat beta:readme, cp beta:readme mine, run beta:hello");
            say!("running on a linked instance: HOST:run <program> [args], e.g. beta:run hello, beta:run alpha:hello");
        }
        "ls" | "run" | "revoke" | "write" | "cat" | "rm" | "cp" | "sum" | "cd" | "pwd" | "mkdir" | "rmdir" | "mv" if !s.disk => say!("{}: no disk", word),
        "pwd" => say!("/{}", core::str::from_utf8(&s.cwd[..s.cwd_len]).unwrap_or("?")),
        "trace" if rest.trim() == "on" => return start(trace(tag!("start")), After::Prompt),
        "trace" if rest.trim() == "off" => return start(trace(tag!("stop")), After::Prompt),
        "trace" if matches!(rest.trim(), "" | "dump") => return start(trace_dump(), After::Prompt),
        "trace" if rest.trim() == "filter" || rest.trim().starts_with("filter ") => {
            let arg = rest.trim().strip_prefix("filter").unwrap_or("").trim();
            if arg == "clear" {
                return start(trace_filter(0, false), After::Prompt);
            }
            let (add, spec) = match arg.strip_prefix('-') {
                Some(s) => (false, s),
                None => (true, arg),
            };
            let Some(actor) = parse_actor(spec) else {
                say!("usage: trace filter dD.aI | -dD.aI | clear");
                return prompt();
            };
            return start(trace_filter(actor, add), After::Prompt);
        }
        "trace" => say!("usage: trace on|off|dump|filter [dD.aI|-dD.aI|clear]"),
        "write" | "cat" | "rm" | "cp" | "sum" | "mkdir" | "rmdir" | "mv" if rest.trim().is_empty() => {
            say!("usage: write <file> <text>, cat <file>, cp <from> <to>, mv <from> <to>, sum <file>, rm [-r] <path>, mkdir <dir>, rmdir <dir>")
        }
        "ls" | "write" | "cat" | "rm" | "cp" | "sum" | "cd" | "mkdir" | "rmdir" | "mv" => {
            // Paths from the working directory: the first word (both for
            // cp and mv), and the rest as it is.
            let mut arg = rest.trim().as_bytes();
            let recursive = word == "rm" && (arg.starts_with(b"-r ") || arg.starts_with(b"-rf "));
            if recursive {
                arg = arg[arg.iter().position(|&b| b == b' ').unwrap_or(0)..].trim_ascii();
            }
            let (first, tail) = match arg.iter().position(|&b| b == b' ') {
                Some(i) => (&arg[..i], &arg[i..]),
                None => (arg, &arg[arg.len()..]),
            };
            let mut buf = [0u8; 128];
            let resolved = if word == "cd" && first.is_empty() { Some(0) } else { resolve(first, &mut buf) };
            let Some(mut n) = resolved else {
                say!("{}: the path is too long", word);
                return prompt();
            };
            if word == "cp" || word == "mv" {
                let mut to = [0u8; 128];
                match resolve(tail.trim_ascii(), &mut to) {
                    Some(m) if n + 1 + m <= buf.len() && !tail.trim_ascii().is_empty() => {
                        buf[n] = b' ';
                        buf[n + 1..n + 1 + m].copy_from_slice(&to[..m]);
                        n += 1 + m;
                    }
                    Some(_) if tail.trim_ascii().is_empty() => {}
                    _ => {
                        say!("{}: the path is too long", word);
                        return prompt();
                    }
                }
            } else {
                let m = tail.len().min(buf.len() - n);
                buf[n..n + m].copy_from_slice(&tail[..m]);
                n += m;
            }
            if word == "cd" && buf[..n].contains(&b':') {
                say!("cd: only on this instance's disk");
                return prompt();
            }
            return match word {
                "ls" => start(ls(buf, n), After::Prompt),
                "cd" => start(cd(buf, n), After::Prompt),
                "mkdir" => start(mkdir(buf, n), After::Prompt),
                "write" => start(write_file(buf, n), After::Prompt),
                "cat" => start(cat(buf, n), After::Prompt),
                "cp" => start(cp(buf, n), After::Prompt),
                "sum" => start(sum(buf, n), After::Prompt),
                "mv" => start(mv(buf, n), After::Prompt),
                _ if recursive => start(rm_all(buf, n), After::Prompt),
                _ => start(rm(buf, n), After::Prompt),
            };
        }
        "delegate" | "undelegate" => {
            let peer = rest.trim().as_bytes();
            if peer.is_empty() {
                say!("usage: {} <peer>", word);
                return prompt();
            }
            let mut buf = [0u8; 128];
            let n = peer.len().min(buf.len());
            buf[..n].copy_from_slice(&peer[..n]);
            return start(delegate(buf, n, word == "delegate"), After::Prompt);
        }
        "revoke" => return start(revoke(), After::Prompt),
        "links" => return start(links(), After::Prompt),
        "link" if rest.trim().starts_with("tamper ") => {
            let name = rest.trim()["tamper ".len()..].trim().as_bytes();
            let mut buf = [0u8; 128];
            let n = name.len().min(16);
            buf[..n].copy_from_slice(&name[..n]);
            return start(link_tamper(buf, n), After::Prompt);
        }
        "link" if rest.trim().starts_with("close ") => {
            let name = rest.trim()["close ".len()..].trim().as_bytes();
            let mut buf = [0u8; 128];
            let n = name.len().min(16);
            buf[..n].copy_from_slice(&name[..n]);
            return start(link_close(buf, n), After::Prompt);
        }
        "link" if rest.trim().starts_with("rekey ") => {
            let name = rest.trim()["rekey ".len()..].trim().as_bytes();
            let mut buf = [0u8; 128];
            let n = name.len().min(16);
            buf[..n].copy_from_slice(&name[..n]);
            return start(link_rekey(buf, n), After::Prompt);
        }
        "link" if rest.trim().starts_with("revoke ") => {
            let name = rest.trim()["revoke ".len()..].trim().as_bytes();
            let mut buf = [0u8; 128];
            let n = name.len().min(16);
            buf[..n].copy_from_slice(&name[..n]);
            return start(link_revoke(buf, n), After::Prompt);
        }
        "link" => {
            let arg = rest.trim().strip_prefix("connect").map(str::trim).unwrap_or("");
            let (ip, port) = match arg.rsplit_once(':') {
                Some((ip, port)) => (parse_ip(ip), port.parse::<u16>().ok()),
                None => (Some(0x0a00_0202), arg.parse::<u16>().ok()),
            };
            match (ip, port) {
                (Some(ip), Some(port)) if port != 0 => {
                    say!("link: connecting to {}:{}", Ip(ip), port);
                    return start(link_to(ip, port), After::Prompt);
                }
                _ => say!("usage: link connect [IP:]PORT (the host, 10.0.2.2, by default)"),
            }
        }
        "run" => {
            // `run NAME &`: the prompt comes back at once, and the shell
            // says when the program exits (a window, such as the clock).
            let rest = rest.trim();
            let (line, bg) = match rest.strip_suffix('&') {
                Some(l) => (l.trim_end(), true),
                None => (rest, false),
            };
            let name = line.as_bytes();
            let mut buf = [0u8; 128];
            let n = name.len().min(buf.len());
            buf[..n].copy_from_slice(&name[..n]);
            if !bg {
                return start(run_program(buf, n), After::Prompt);
            }
            if s.bg.spawn(run_program(buf, n)).is_err() {
                say!("run: already two programs in the background");
            }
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
        "lisp" if rest.trim().is_empty() => {
            sh().lisp = true;
            say!("Stage Lisp: integers, quote, lists, arithmetic, if, define; ,help for details, ,quit to leave");
        }
        "lisp" => say!("usage: lisp"),
        "time" => return start(time(), After::Prompt),
        "crash" if rest.trim().is_empty() => {
            say!("crash: spawning a helper in this domain and asking it to fault");
            return start(crash(), After::Prompt);
        }
        "crash" if !s.disk && !s.network => say!("crash: no supervised services without a disk or network"),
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
    if sh().lisp {
        lisp_input(b);
        return;
    }
    let s = sh();
    match b {
        b'\r' | b'\n' => {
            write(b"\r\n");
            let n = s.len;
            s.len = 0;
            let mut copy = [0u8; 128];
            copy[..n].copy_from_slice(&s.line[..n]);
            // A line cut off mid-character runs up to it.
            let line = match core::str::from_utf8(&copy[..n]) {
                Ok(l) => l,
                Err(e) => core::str::from_utf8(&copy[..e.valid_up_to()]).unwrap_or(""),
            };
            run(line);
        }
        0x7f | 0x08 => {
            if s.len > 0 {
                // A whole character: UTF-8 continuation bytes too.
                s.len -= 1;
                while s.len > 0 && s.line[s.len] & 0xc0 == 0x80 {
                    s.len -= 1;
                }
                write(b"\x08 \x08");
            }
        }
        // Printable ASCII and UTF-8 bytes (the terminal window sends
        // characters beyond ASCII so).
        b if (b >= 0x20 && b != 0x7f) && s.len < s.line.len() => {
            s.line[s.len] = b;
            s.len += 1;
            write(&[b]);
        }
        _ => {}
    }
}

fn lisp_input(b: u8) {
    match b {
        b'\r' | b'\n' => {
            write(b"\r\n");
            let s = sh();
            let n = s.len;
            s.len = 0;
            let mut line = [0u8; 128];
            line[..n].copy_from_slice(&s.line[..n]);
            let line = core::str::from_utf8(&line[..n]).unwrap_or("");
            match line.trim() {
                ",quit" => {
                    sh().lisp = false;
                    say!("Leaving Lisp.");
                    prompt();
                }
                ",help" => {
                    say!("forms: (+ 1 2), (- 7 3), (* 2 4), (/ 8 2), (if test yes no), (define name value)");
                    say!("lists: '(a b), (list 1 2), (cons a b), (car list), (cdr list), (null? value), (not value)");
                    say!("comparisons: (= a b), (< a b), (> a b), (<= a b), (>= a b); true is t and false is nil");
                    prompt();
                }
                "" => prompt(),
                expression => {
                    let mut out = [0; 256];
                    match sh().interpreter.eval(expression, &mut out) {
                        Ok(n) => {
                            write(&out[..n]);
                            write(b"\r\n");
                        }
                        Err(e) => say!("error: {}", e.message()),
                    }
                    prompt();
                }
            }
        }
        0x7f | 0x08 => {
            let s = sh();
            if s.len > 0 {
                s.len -= 1;
                while s.len > 0 && s.line[s.len] & 0xc0 == 0x80 {
                    s.len -= 1;
                }
                write(b"\x08 \x08");
            }
        }
        b if b >= 0x20 && b != 0x7f && sh().len < sh().line.len() => {
            let s = sh();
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
    if d.badge == 0 && d.is_request() && d.tag == tag!("crash") {
        rt::println!("shell: crashing on request");
        rt::crash();
    }
    let s = sh();
    if s.exec.deliver(d) || s.bg.deliver(d) {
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

/// `dD.aI`, the actor notation in trace dumps, as `(D << 32) | I`.
fn parse_actor(s: &str) -> Option<u64> {
    let rest = s.strip_prefix('d')?;
    let (d, a) = rest.split_once(".a")?;
    let d = d.parse::<u64>().ok()?;
    let a = a.parse::<u64>().ok()?;
    (d < 1 << 32 && a < 1 << 32).then_some((d << 32) | a)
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
