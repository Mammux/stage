//! `demo=sessions` (SSH design, step 1): shells for remote sessions.
//!
//! After the normal boot, the root actor plays the part the SSH and
//! telnet servers will play later. It makes a server domain, two session
//! domains under it, and loads the shell into each session domain with a
//! `user` profile: a terminal (this actor, told apart by badge), its own
//! domain with SPAWN, the timer, spawn and memory actors, the file system
//! and the root actor's user badge. No tracer, no name server, no stack.
//!
//! Then it types into both sessions and checks what they write back: one
//! lists files and runs a program from disk (whose output reaches that
//! session's terminal, not the serial console), and is refused what its
//! profile lacks; the other exits, which ends it. Killing one session's
//! domain leaves the other running. Killing the server domain ends the
//! remaining session and a domain two levels down, and the frames all of
//! that used come back. Finally the console shell, which was never touched,
//! is asked to answer and exit.

use rt::console;
use rt::domain::{DomainOpts, Memory, Spawn};
use rt::abi::{down, kind, rights, tag, CapSlot, Delivery, Message, NO_CAP};
use rt::exec::{ask, join};
use rt::println;

use crate::boot::{b, client, grant, load_under, named, only, ready, sup, CLIENT, ROOT_USER};

const TIMER: CapSlot = CapSlot(0);
const REPORT: CapSlot = CapSlot(1);
const SPAWN: CapSlot = CapSlot(2);
const MEMORY: CapSlot = CapSlot(3);
const SELF: CapSlot = CapSlot(6);

/// Badges of the capabilities each session's shell gets to this actor:
/// its terminal (`console` and `tty`) and its `report` (`#done` on exit).
const TTY: u64 = CLIENT | 0x100;
const BYE: u64 = CLIENT | 0x200;
const SESSIONS: usize = 2;
const OUT_MAX: usize = 4096;

struct Term {
    out: [u8; OUT_MAX],
    len: usize,
    done: bool,
}

static mut TERMS: [Term; SESSIONS] = [const { Term { out: [0; OUT_MAX], len: 0, done: false } }; SESSIONS];

fn term(i: usize) -> &'static mut Term {
    unsafe { &mut (*core::ptr::addr_of_mut!(TERMS))[i] }
}

/// A session terminal's traffic: `#write` text, `#flush`, and the
/// shell's `#done` when it exits. True if it was one.
pub fn handle(d: &Delivery) -> bool {
    if !d.is_request() {
        return false;
    }
    let i = (d.badge & 0xff) as usize;
    if i >= SESSIONS {
        return false;
    }
    match (d.badge & !0xff, d.tag) {
        // SAFETY: the payload belongs to this delivery.
        (TTY, _) => match console::Request::decode(d, unsafe { d.payload() }) {
            Ok(Some(console::Request::Write { data })) => {
                let t = term(i);
                let n = data.len().min(OUT_MAX - t.len);
                t.out[t.len..t.len + n].copy_from_slice(&data[..n]);
                t.len += n;
            }
            Ok(Some(console::Request::Flush)) => {
                let _ = rt::respond(d.reply, console::Response::Ok);
            }
            _ => {}
        },
        (BYE, t) if t == tag!("done") => term(i).done = true,
        (BYE, _) => {}
        _ => return false,
    }
    true
}

fn seen(i: usize, text: &str) -> bool {
    let t = term(i);
    t.out[..t.len].windows(text.len()).any(|w| w == text.as_bytes())
}

pub async fn sleep_ms(ms: u64) {
    let ticks = ms * b().timebase / 1000;
    if let Ok(a) = ask(TIMER, &Message::with(tag!("after"), [ticks, tag!("woke"), 0, 0])) {
        a.await;
    }
}

/// Wait up to 10 s for session `i` to write `text`.
async fn wait_for(i: usize, text: &str) -> bool {
    for _ in 0..200 {
        if seen(i, text) {
            return true;
        }
        sleep_ms(50).await;
    }
    false
}

fn typed(shell: CapSlot, text: &str) -> bool {
    rt::send_buf(shell, NO_CAP, &Message::new(tag!("bytes")), text.as_bytes()).is_ok()
}

/// A fresh domain under `parent`.
async fn domain(parent: CapSlot) -> Option<CapSlot> {
    Spawn(SPAWN).domain(DomainOpts { parent: Some(parent), ..Default::default() }).await.ok()
}

async fn kill(dom: CapSlot) -> bool {
    Spawn(SPAWN).kill(dom).await.is_ok()
}

/// Frames in use, from the memory actor.
async fn frames() -> u64 {
    Memory(MEMORY).stats().await.map_or(u64::MAX, |s| s.frames_used)
}

/// Load the shell into a new domain under `server` and wire it as session
/// `i` with the `user` profile. Returns the shell's domain and actor.
async fn session(server: CapSlot, i: usize) -> Option<(CapSlot, CapSlot)> {
    let (dom, shell) = load_under("shell", server).await.ok()?;
    let mint = |badge: u64, r: u8| rt::mint(SELF, badge | i as u64, r).unwrap_or(NO_CAP);
    let tty = [mint(TTY, rights::SEND), mint(TTY, rights::SEND | rights::GRANT), mint(BYE, rights::SEND)];
    if let Err(e) = user_shell(shell, dom, tty) {
        println!("sessions: wiring session {} failed: {}", i, e);
        return None;
    }
    Some((dom, shell))
}

/// Wire a shell loaded into domain `dom` with the `user` profile: its
/// terminal is `tty` (console, tty with GRANT for the programs it runs,
/// report), then the timer, spawn and memory actors, its own domain, the
/// root actor's user badge and the file system. Takes the `tty`
/// capabilities; tells the shell it is ready.
pub fn user_shell(shell: CapSlot, dom: CapSlot, tty: [CapSlot; 3]) -> Result<(), &'static str> {
    profile_shell(shell, dom, tty, ROOT_USER)
}

/// [`user_shell`] with another root badge: `ROOT_DESKTOP` for the
/// terminal window's shell, whose programs get a display.
pub fn profile_shell(shell: CapSlot, dom: CapSlot, tty: [CapSlot; 3], root_badge: u64) -> Result<(), &'static str> {
    // Capabilities with GRANT are copied when sent, not moved: drop ours
    // afterwards, or the session's domain could never be freed.
    let own = only(dom, rights::SPAWN | rights::GRANT);
    let wired = (|| {
        grant(shell, tag!("start"), b().timebase, [NO_CAP, NO_CAP]).map_err(|_| "start")?;
        named(shell, [(tag!("console"), tty[0]), (tag!("tty"), tty[1])])?;
        named(shell, [(tag!("report"), tty[2]), (tag!("timer"), only(TIMER, rights::SEND))])?;
        named(shell, [(tag!("spawn"), only(SPAWN, rights::SEND)), (tag!("domain"), own)])?;
        named(shell, [(tag!("memory"), only(MEMORY, rights::SEND)), (tag!("root"), client(SELF, root_badge & !CLIENT))])?;
        if b().disk {
            named(shell, [(tag!("fs"), client(sup().actor(crate::boot::FS_CHILD), 12)), (0, NO_CAP)])?;
        }
        ready(shell).map_err(|_| "ready")
    })();
    let _ = rt::drop_cap(tty[1]);
    let _ = rt::drop_cap(own);
    wired.map(|_| ())
}

struct Checks {
    n: u32,
    failed: u32,
}

impl Checks {
    fn check(&mut self, ok: bool, what: &str) {
        self.n += 1;
        if !ok {
            self.failed += 1;
        }
        println!("sessions: {} {}", if ok { "ok  " } else { "FAIL" }, what);
    }
}

pub async fn test() {
    let mut c = Checks { n: 0, failed: 0 };
    let before = frames().await;
    let Some(server) = domain(NO_CAP).await else { return fail("server domain") };
    let (Some((dom_a, sh_a)), Some((dom_b, sh_b))) = (session(server, 0).await, session(server, 1).await) else {
        return fail("sessions");
    };
    let watch = |a: CapSlot| Spawn(SPAWN).monitor(a).ok();
    let (Some(down_a), Some(down_b)) = (watch(sh_a), watch(sh_b)) else { return fail("monitor") };

    c.check(wait_for(0, "Type help.").await && wait_for(1, "Type help.").await, "both session shells greet their own terminal");
    typed(sh_b, "echo hello from b\r");
    c.check(wait_for(1, "hello from b").await && !seen(0, "hello from b"), "session b answers on its terminal only");

    // Session a, user profile: what it may do, and what it may not.
    typed(sh_a, "ls\rrun hello\rrevoke\rcrash blk\rnames\rtrace on\rping\rtime\rwrite mine no\rrm readme\recho end of a\r");
    let finished = wait_for(0, "end of a").await;
    c.check(finished && seen(0, "file(s)"), "ls lists the disk");
    c.check(seen(0, "first primes") && seen(0, "exited with code 0"), "run hello writes to the session's terminal and exits");
    c.check(seen(0, "revoke: not permitted") && seen(0, "crash blk: not permitted"), "root refuses revoke and crash to the user badge");
    c.check(
        seen(0, "names: not permitted") && seen(0, "trace: not permitted") && seen(0, "ping: not permitted"),
        "names, trace and ping are not permitted without their capabilities",
    );
    c.check(seen(0, "time: "), "time works");
    // Direction 13: the user profile's file system capability reads only.
    c.check(seen(0, "write mine: not permitted") && seen(0, "rm readme: not permitted"), "the file system refuses write and rm to the user profile");

    // Session b exits: its report capability hears `#done`. Then its
    // domain is killed, as a server would after the session ended.
    typed(sh_b, "exit\r");
    for _ in 0..200 {
        if term(1).done {
            break;
        }
        sleep_ms(50).await;
    }
    c.check(term(1).done && seen(1, "bye"), "exit in session b reaches its terminal's report capability");
    // Wait for the kill and the `#down` together: an answer is only
    // taken while the task waits for it.
    let (killed, d) = join(kill(dom_b), down_b).await;
    c.check(killed, "session b's domain killed");
    c.check(d.kind == kind::REPLY && d.data[0] == down::KILLED, "session b's shell went down (killed)");
    typed(sh_a, "echo a still here\r");
    c.check(wait_for(0, "a still here").await, "session a still answers after b is gone");

    // A domain two levels down: under session a, with a program loaded
    // (the shell again, never started).
    let nested = load_under("shell", dom_a).await;
    let down_n = nested.ok().and_then(|(_, a)| watch(a));
    c.check(down_n.is_some(), "a domain created under session a's domain");

    // The server goes: everything under it goes too.
    let Some(down_n) = down_n else { return fail("monitor nested") };
    let (killed, (d, n)) = join(kill(server), join(down_a, down_n)).await;
    c.check(killed, "server domain killed");
    c.check(d.kind == kind::REPLY && d.data[0] == down::KILLED, "session a's shell went down with the server domain");
    c.check(n.kind == kind::REPLY && n.data[0] == down::KILLED, "the actor two levels down went down too");
    // Drop every capability to what is gone, then wait for the frames.
    for cap in [server, dom_a, dom_b, sh_a, sh_b] {
        let _ = rt::drop_cap(cap);
    }
    if let Ok((d, a)) = nested {
        let _ = rt::drop_cap(d);
        let _ = rt::drop_cap(a);
    }
    let mut after = frames().await;
    for _ in 0..100 {
        if after <= before {
            break;
        }
        sleep_ms(50).await;
        after = frames().await;
    }
    c.check(after <= before, "every frame the sessions used came back");
    println!("sessions: frames in use before {}, after {}", before, after);

    if c.failed == 0 {
        println!("sessions: all {} checks passed", c.n);
        // The console shell was never touched: it answers and exits.
        typed(b().shell, "echo console shell still answers\rexit\r");
    } else {
        println!("sessions: {} of {} checks failed", c.failed, c.n);
        let _ = rt::send(REPORT, NO_CAP, &Message::with(tag!("done"), [0, 0]));
    }
}

fn fail(what: &str) {
    crate::boot::fail(what);
}
