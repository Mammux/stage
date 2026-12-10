//! The Stage shell (milestone 5c), a user actor in its own domain.
//!
//! The root actor sends `#start(timebase_hz)` and `#grant` messages whose
//! capabilities the shell keeps in arrival order (console, reporter, timer,
//! spawn, its own domain), then `#ready`. Input arrives as `#byte(b)` from
//! the console driver; output goes to it as `#write` with a payload.
//!
//! Commands: `help`, `echo <text>`, `time`, `crash`, `exit`. `crash` spawns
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
}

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
};

fn write(bytes: &[u8]) {
    for chunk in bytes.chunks(rt::abi::PAYLOAD_MAX) {
        let _ = rt::send_buf(CONSOLE, NO_CAP, &Message::new(tag!("write")), chunk);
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

fn prompt() {
    write(b"stage> ");
}

fn ask(target: CapSlot, m: &Message) -> u64 {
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
        "help" => say!("commands: help, echo <text>, time, crash, spin, exit"),
        "spin" => {
            let mut m = Message::with(tag!("actor"), [spinner_main as *const () as usize as u64, 0]);
            m.caps[0] = DOMAIN;
            sh.spin_badge = ask(SPAWN, &m);
            say!("spin: starting a helper that never returns from its handler");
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
    let ok = sh.crash_ok && sh.crash_seen == 3;
    let _ = rt::send(REPORT, NO_CAP, &Message::with(tag!("done"), [ok as u64, sh.commands]));
}

fn crash_progress(sh: &mut Shell, bit: u8) {
    sh.crash_seen |= bit;
    if sh.crash_seen == 3 {
        say!("crash: the shell is still here");
        if sh.exit_pending {
            exit(sh);
        } else {
            prompt();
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
                prompt();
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

fn shell(_state: usize, d: &Delivery) {
    let sh = unsafe { &mut *core::ptr::addr_of_mut!(SH) };
    match d.tag {
        t if t == tag!("start") || t == tag!("grant") => {
            if t == tag!("start") {
                sh.timebase = d.data[0];
            }
            for c in d.caps {
                if c != NO_CAP {
                    rt::keep(c).expect("keep");
                }
            }
        }
        t if t == tag!("ready") => {
            say!("Stage shell, running in its own domain. Type help.");
            prompt();
        }
        t if t == tag!("byte") => input(sh, d.data[0] as u8),
        t if t == tag!("now") && d.badge == sh.time_badge => {
            say!("time: {} ms since boot", d.data[0] * 1000 / sh.timebase.max(1));
            prompt();
        }
        t if t == tag!("actor") && d.badge == sh.spawn_badge => {
            let helper = rt::keep(d.caps[0]).expect("helper cap");
            let mut m = Message::new(tag!("monitor"));
            m.caps[0] = helper;
            sh.monitor_badge = ask(SPAWN, &m);
            sh.crash_badge = ask(helper, &Message::new(tag!("crash")));
            let _ = rt::drop_cap(helper);
        }
        t if t == tag!("actor") && d.badge == sh.spin_badge => {
            let helper = rt::keep(d.caps[0]).expect("helper cap");
            let mut m = Message::new(tag!("monitor"));
            m.caps[0] = helper;
            sh.spin_monitor = ask(SPAWN, &m);
            let _ = rt::send(helper, NO_CAP, &Message::new(tag!("spin")));
            let _ = rt::drop_cap(helper);
        }
        t if t == tag!("down") && d.badge == sh.spin_monitor => {
            let overrun = d.data[0] == down::OVERRUN;
            say!("spin: the kernel ended the helper after its time slice: #down({})", if overrun { "overrun" } else { "?" });
        }
        t if t == tag!("broken") && d.badge == sh.crash_badge => {
            let holder_dead = d.data[0] == BrokenReason::HolderDead as u64;
            sh.crash_ok &= holder_dead;
            say!("crash: our request came back as #broken({})", BrokenReason::from_u64(d.data[0]).map_or("?", |r| r.name()));
            crash_progress(sh, 1);
        }
        t if t == tag!("down") && d.badge == sh.monitor_badge => {
            let faulted = d.data[0] == down::FAULTED;
            sh.crash_ok &= faulted;
            say!("crash: monitor got #down({})", if faulted { "faulted" } else { "stopped" });
            crash_progress(sh, 2);
        }
        _ => {}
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
