//! The Stage shell (milestone 5c), a user actor in its own domain.
//!
//! The root actor sends `#start(timebase_hz)` and `#grant` messages whose
//! capabilities the shell keeps in arrival order (console, reporter, timer,
//! spawn, its own domain, the root actor and the trace service), then
//! `#ready(disk)`. Input arrives as `#byte(b)` from the console driver;
//! output goes to it as `#write` with a payload.
//!
//! Commands: `help`, `echo <text>`, `time`, `crash`, `spin`, `ls`,
//! `run <program>`, `trace on|off|dump`, `ping [address]`, `netstat`,
//! `netloss <n>`, `exit`. With a network card the root actor sends `#net`
//! with the TCP/IP stack, which `ping`, `netstat` and `netloss` ask.
//! `ls` and `run` ask the root actor, which reads
//! the disk through the file system actor; a program started by `run`
//! answers the shell itself with `#exited(code)`. `trace` drives the
//! kernel event trace; `trace dump` waits until the console has written
//! everything, so the dump does not mix with shell output. `crash` spawns
//! a helper actor in the shell's own domain, monitors it and asks it to
//! fault: the shell gets `#broken(HolderDead)` and `#down(faulted)` and
//! keeps running.
#![no_std]
#![no_main]

use core::fmt::Write;

use rt::abi::{down, tag, BrokenReason, CapSlot, Delivery, Message, NO_CAP, REPLY_NEW};

const CONSOLE: CapSlot = CapSlot(0);
const REPORT: CapSlot = CapSlot(1);
const TIMER: CapSlot = CapSlot(2);
const SPAWN: CapSlot = CapSlot(3);
const DOMAIN: CapSlot = CapSlot(4);
const ROOT: CapSlot = CapSlot(5);
const TRACER: CapSlot = CapSlot(6);

struct Shell {
    line: [u8; 128],
    len: usize,
    timebase: u64,
    commands: u64,
    time_badge: u64,
    spawn_badge: u64,
    monitor_badge: u64,
    crash_badge: u64,
    /// Bit 0: #broken seen, bit 1: #down seen.
    crash_seen: u8,
    crash_ok: bool,
    exit_pending: bool,
    spin_badge: u64,
    spin_monitor: u64,
    disk: bool,
    trace_badge: u64,
    dump_flush: u64,
    ls_badge: u64,
    run_badge: u64,
    net: CapSlot,
    ping_badge: u64,
    stats_badge: u64,
    flush_badge: u64,
    prompt_badge: u64,
    /// Set while a command waits for an answer; input typed meanwhile
    /// queues in `ahead`.
    busy: bool,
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
    time_badge: 0,
    spawn_badge: 0,
    monitor_badge: 0,
    crash_badge: 0,
    crash_seen: 0,
    crash_ok: true,
    exit_pending: false,
    spin_badge: 0,
    spin_monitor: 0,
    disk: false,
    trace_badge: 0,
    dump_flush: 0,
    ls_badge: 0,
    run_badge: 0,
    net: NO_CAP,
    ping_badge: 0,
    stats_badge: 0,
    flush_badge: 0,
    prompt_badge: 0,
    busy: false,
    replaying: false,
    ahead: [0; AHEAD],
    ahead_head: 0,
    ahead_tail: 0,
};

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
    match rt::send_buf_or_wait(CONSOLE, NO_CAP, &Message::new(tag!("write")), &out[..*len]) {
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

/// Show the prompt: the last command is finished. Typed-ahead input that
/// waited for it runs once the console has written everything so far, so
/// the output of one command never mixes with what the next one causes.
fn prompt(sh: &mut Shell) {
    write(b"stage> ");
    if sh.ahead_head != sh.ahead_tail {
        sh.busy = true;
        sh.prompt_badge = ask(CONSOLE, &Message::new(tag!("flush")));
        return;
    }
    sh.busy = false;
}

/// Run the typed-ahead input, up to the next command that has to wait.
fn replay(sh: &mut Shell) {
    sh.busy = false;
    if sh.replaying {
        return; // the loop below goes on
    }
    sh.replaying = true;
    while !sh.busy && sh.ahead_head != sh.ahead_tail {
        let b = sh.ahead[sh.ahead_head % AHEAD];
        sh.ahead_head += 1;
        input(sh, b);
    }
    sh.replaying = false;
}

fn ask(target: CapSlot, m: &Message) -> u64 {
    send_out(); // anything said before goes first
    rt::send(target, REPLY_NEW, m).unwrap_or(0)
}

/// Run a command line; true if the prompt can be shown now (otherwise it
/// comes with the answer the command waits for).
fn run(sh: &mut Shell, cmd: &str) -> bool {
    let cmd = cmd.trim();
    let (word, rest) = cmd.split_once(' ').unwrap_or((cmd, ""));
    if word.is_empty() {
        return true;
    }
    sh.commands += 1;
    match word {
        "help" => say!("commands: help, echo <text>, time, crash, spin, ls, run <program>, trace on|off|dump, ping [address], netstat, netloss <n>, exit"),
        "ls" | "run" if !sh.disk => say!("{}: no disk", word),
        "trace" => match rest.trim() {
            "on" | "off" => {
                let t = if rest.trim() == "on" { tag!("start") } else { tag!("stop") };
                sh.trace_badge = ask(TRACER, &Message::new(t));
                return false;
            }
            "" | "dump" => {
                // Let the console catch up first.
                sh.dump_flush = ask(CONSOLE, &Message::new(tag!("flush")));
                return false;
            }
            _ => say!("usage: trace on|off|dump"),
        },
        "ls" => {
            sh.ls_badge = ask(ROOT, &Message::new(tag!("ls")));
            return false;
        }
        "run" => {
            let name = rest.trim();
            sh.run_badge = rt::send_buf(ROOT, REPLY_NEW, &Message::new(tag!("run")), name.as_bytes()).unwrap_or(0);
            return false;
        }
        "ping" | "netstat" | "netloss" if sh.net == NO_CAP => say!("{}: no network", word),
        "ping" => {
            let addr = if rest.trim().is_empty() { "10.0.2.2" } else { rest.trim() };
            let Some(ip) = parse_ip(addr) else {
                say!("ping: not an IPv4 address: {}", addr);
                return true;
            };
            say!("ping: echo request to {}", addr);
            sh.ping_badge = ask(sh.net, &Message::with(tag!("ping"), [ip as u64]));
            return false;
        }
        "netloss" => {
            let n = rest.trim().parse::<u64>().unwrap_or(0);
            let _ = rt::send(sh.net, NO_CAP, &Message::with(tag!("lossy"), [n]));
            if n == 0 {
                say!("netloss: off");
            } else {
                say!("netloss: dropping every {}th tcp data segment the stack sends", n);
            }
        }
        "netstat" => {
            sh.stats_badge = ask(sh.net, &Message::new(tag!("stats")));
            return false;
        }
        "spin" => {
            let mut m = Message::with(tag!("actor"), [spinner_main as *const () as usize as u64, 0]);
            m.caps[0] = DOMAIN;
            sh.spin_badge = ask(SPAWN, &m);
            say!("spin: starting a helper that never returns from its handler");
            return false;
        }
        "echo" => say!("{}", rest),
        "time" => {
            sh.time_badge = ask(TIMER, &Message::new(tag!("now")));
            return false;
        }
        "crash" => {
            let mut m = Message::with(tag!("actor"), [helper_main as *const () as usize as u64, 0]);
            m.caps[0] = DOMAIN;
            sh.crash_seen = 0;
            sh.spawn_badge = ask(SPAWN, &m);
            say!("crash: spawning a helper in this domain and asking it to fault");
            return false;
        }
        "exit" => {
            if sh.spawn_badge != 0 && sh.crash_seen != 3 {
                sh.exit_pending = true; // finish the crash report first
            } else {
                exit(sh);
            }
            return false;
        }
        _ => say!("unknown command: {}", word),
    }
    true
}

fn exit(sh: &mut Shell) {
    say!("bye ({} commands)", sh.commands);
    // Report once the console has written everything.
    sh.flush_badge = ask(CONSOLE, &Message::new(tag!("flush")));
}

fn crash_progress(sh: &mut Shell, bit: u8) {
    sh.crash_seen |= bit;
    if sh.crash_seen == 3 {
        say!("crash: the shell is still here");
        if sh.exit_pending {
            exit(sh);
        } else {
            prompt(sh);
        }
    }
}

fn input(sh: &mut Shell, b: u8) {
    match b {
        b'\r' | b'\n' => {
            write(b"\r\n");
            let n = sh.len;
            sh.len = 0;
            let mut copy = [0u8; 128];
            copy[..n].copy_from_slice(&sh.line[..n]);
            if run(sh, core::str::from_utf8(&copy[..n]).unwrap_or("")) {
                prompt(sh);
            } else {
                sh.busy = true;
            }
        }
        0x7f | 0x08 => {
            if sh.len > 0 {
                sh.len -= 1;
                write(b"\x08 \x08");
            }
        }
        b if (0x20..0x7f).contains(&b) && sh.len < sh.line.len() => {
            sh.line[sh.len] = b;
            sh.len += 1;
            write(&[b]);
        }
        _ => {}
    }
}

fn shell(state: usize, d: &Delivery) {
    handle(state, d);
    send_out();
}

fn handle(_state: usize, d: &Delivery) {
    let sh = unsafe { &mut *core::ptr::addr_of_mut!(SH) };
    match d.tag {
        t if t == tag!("start") || t == tag!("grant") => {
            if t == tag!("start") {
                rt::println!("shell: started");
                sh.timebase = d.data[0];
            }
            for c in d.caps {
                if c != NO_CAP {
                    rt::keep(c).expect("keep");
                }
            }
        }
        t if t == tag!("net") => {
            sh.net = rt::keep(d.caps[0]).unwrap_or(NO_CAP);
            // Our capability to the stack is badged and SEND-only: we
            // cannot mint a connection's badge (bit 63) from it, so we
            // cannot write to or close anyone else's connection.
            let forged = rt::mint(sh.net, 1 << 63, rt::abi::rights::SEND);
            sh.crash_ok &= forged.is_err();
            if forged.is_ok() {
                say!("shell: FAIL minted a connection badge from the stack capability");
            }
        }
        t if t == tag!("pong") && d.is_reply(sh.ping_badge) => {
            let us = d.data[1];
            say!("ping: reply from {}, seq {}, time {}.{:03} ms", Ip(d.data[2] as u32), d.data[0], us / 1000, us % 1000);
            prompt(sh);
        }
        t if (t == tag!("timeout") || t == tag!("error") || t == tag!("broken")) && d.is_reply(sh.ping_badge) => {
            say!("ping: no reply");
            prompt(sh);
        }
        t if t == tag!("netstats") && d.is_reply(sh.stats_badge) => {
            let x = d.data;
            say!("netstat: {} frames in, {} out; {} pings answered; {} udp datagrams", x[0], x[1], x[2], x[3] >> 32);
            say!("netstat: {} tcp connection(s) accepted, {} closed, {} retransmission(s)", x[4] >> 32, x[4] & 0xffff_ffff, x[3] & 0xffff_ffff);
            prompt(sh);
        }
        t if t == tag!("ok") && d.is_reply(sh.dump_flush) => {
            sh.trace_badge = ask(TRACER, &Message::new(tag!("dump")));
        }
        t if t == tag!("ok") && d.is_reply(sh.trace_badge) => {
            say!("trace: done ({} events dumped)", d.data[0]);
            prompt(sh);
        }
        t if t == tag!("ready") => {
            sh.disk = d.data[0] != 0;
            say!("Stage shell, running in its own domain. Type help.");
            prompt(sh);
        }
        t if t == tag!("byte") => {
            if sh.busy || sh.ahead_head != sh.ahead_tail {
                // A command is still running: keep the input for later.
                if sh.ahead_tail - sh.ahead_head < AHEAD {
                    sh.ahead[sh.ahead_tail % AHEAD] = d.data[0] as u8;
                    sh.ahead_tail += 1;
                }
            } else {
                input(sh, d.data[0] as u8);
            }
        }
        t if t == tag!("now") && d.is_reply(sh.time_badge) => {
            say!("time: {} ms since boot", d.data[0] * 1000 / sh.timebase.max(1));
            prompt(sh);
        }
        t if t == tag!("actor") && d.is_reply(sh.spawn_badge) => {
            let helper = rt::keep(d.caps[0]).expect("helper cap");
            let mut m = Message::new(tag!("monitor"));
            m.caps[0] = helper;
            sh.monitor_badge = ask(SPAWN, &m);
            sh.crash_badge = ask(helper, &Message::new(tag!("crash")));
            let _ = rt::drop_cap(helper);
        }
        t if t == tag!("actor") && d.is_reply(sh.spin_badge) => {
            let helper = rt::keep(d.caps[0]).expect("helper cap");
            let mut m = Message::new(tag!("monitor"));
            m.caps[0] = helper;
            sh.spin_monitor = ask(SPAWN, &m);
            let _ = rt::send(helper, NO_CAP, &Message::new(tag!("spin")));
            let _ = rt::drop_cap(helper);
        }
        t if t == tag!("writable") => unsafe { OUT_BLOCKED = false },
        t if t == tag!("ok") && d.is_reply(sh.flush_badge) => {
            // `crash`, if it ran, must have been isolated and reported.
            let ok = sh.crash_ok && (sh.spawn_badge == 0 || sh.crash_seen == 3);
            let _ = rt::send(REPORT, NO_CAP, &Message::with(tag!("done"), [ok as u64, sh.commands]));
        }
        t if t == tag!("ok") && d.is_reply(sh.prompt_badge) => replay(sh),
        t if t == tag!("files") && d.is_reply(sh.ls_badge) => {
            let list = unsafe { d.payload() };
            for line in list.split(|&b| b == b'\n').filter(|l| !l.is_empty()) {
                write(b"  ");
                write(line);
                write(b"\r\n");
            }
            say!("{} file(s)", d.data[0]);
            prompt(sh);
        }
        t if t == tag!("exited") && d.is_reply(sh.run_badge) => {
            say!("run: the program exited with code {}", d.data[0]);
            prompt(sh);
        }
        t if t == tag!("failed") && d.is_reply(sh.run_badge) => {
            say!("run: {}", core::str::from_utf8(unsafe { d.payload() }).unwrap_or("failed"));
            prompt(sh);
        }
        t if (t == tag!("broken") || t == tag!("error")) && (d.is_reply(sh.run_badge) || d.is_reply(sh.ls_badge)) => {
            say!("{}: no answer (#{})", if d.is_reply(sh.ls_badge) { "ls" } else { "run" }, if t == tag!("error") { "error" } else { "broken" });
            prompt(sh);
        }
        t if t == tag!("down") && d.is_reply(sh.spin_monitor) => {
            let overrun = d.data[0] == down::OVERRUN;
            say!("spin: the kernel ended the helper after its time slice: #down({})", if overrun { "overrun" } else { "?" });
            prompt(sh);
        }
        t if t == tag!("broken") && d.is_reply(sh.crash_badge) => {
            let holder_dead = d.data[0] == BrokenReason::HolderDead as u64;
            sh.crash_ok &= holder_dead;
            say!("crash: our request came back as #broken({})", BrokenReason::from_u64(d.data[0]).map_or("?", |r| r.name()));
            crash_progress(sh, 1);
        }
        t if t == tag!("down") && d.is_reply(sh.monitor_badge) => {
            let faulted = d.data[0] == down::FAULTED;
            sh.crash_ok &= faulted;
            say!("crash: monitor got #down({})", if faulted { "faulted" } else { "stopped" });
            crash_progress(sh, 2);
        }
        _ => {}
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
