//! Networked messages, step 4: a link to another Stage instance.
//!
//! With `link=listen` or `link=connect:PORT` at boot (`#boot`'s data
//! word 4), root starts a bridge (`user/bridge`) in a domain of its own
//! once the system is up, on shard 0 of the stack. Both ends also start a
//! small echo service, `lecho`, in root's domain and register it with
//! the name server; each bridge publishes `lecho` and `fs` to its peer.
//!
//! Once the link is up, both ends look the peer's `fs` up through its
//! registry and register the proxy with our name server as `fs@NAME`,
//! after the name the peer gave in its `Hello`: the shell's `NAME:` names
//! (`ls beta:`, `cat beta:FILE`, `cp beta:A B`) use it. With `demo=link` (the kernel adds `LINK_CHECKS` to the boot
//! word) the connecting end instead checks, through the bridge and the
//! peer's (see xtask):
//!
//! 1. the peer's registry, and `lecho` and `fs` found through it with
//!    `rt::nameserver::lookup`, unchanged;
//! 2. 100 asks to the peer's `lecho`, answered in order with their
//!    payloads, and the round trip;
//! 3. the peer's disk listed through `rt::fs::Fs`, unchanged;
//! 4. a capability to our own `lecho` sent to the peer, which asks it and
//!    answers with what it said (questions both ways);
//! 5. 5,000 one-way messages in windows of 200, each closed by an ask
//!    (one-way sends have no backpressure across the link, so a stream
//!    takes credit from its receiver): the peer counts them all;
//! 6. a name the peer does not publish is not found;
//! 7. once we drop our proxies, the peer's bridge holds no exports;
//! 8. after "link: freeze the peer now" (xtask stops the peer's QEMU),
//!    the keepalive gives up within seconds, the ask in flight breaks,
//!    and sends to the proxies fail with `Dead`.
//!
//! It runs on an executor of its own, with room for the clients' copy
//! buffers.

use rt::abi::{kind, rights, tag, CapSlot, Delivery, Error, Message, NO_CAP};
use rt::bridge::Bridge;
use rt::exec::{call, call_buf, send_when_ready, CallError, Executor};
use rt::fs::Fs;
use rt::println;
use rt::protocols::bridge::{addr, pack_name, Request, CONNECT, CONTROL, LISTEN};

use crate::boot::{b, client, load_program_with, only, NET_KMEM, ROOT_DOMAIN, SPAWN, TIMER};
use crate::sessions::sleep_ms;

/// In the boot word: run `demo=link`'s checks (kernel `LINK_CHECKS`).
const CHECKS: u64 = 4;
/// The bridge's TCP port on the listening end.
const PORT: u16 = 4433;
/// The host, as the guest sees it on QEMU's user network.
const HOST: u32 = 0x0a00_0202;
/// One-way messages in the flow-control check, and how many may be in
/// flight before an ask.
const TALLY: u64 = 5000;
const WINDOW: u64 = 200;

static mut LX: Executor<1, 2048> = Executor::new();

fn lx() -> &'static mut Executor<1, 2048> {
    unsafe { &mut *core::ptr::addr_of_mut!(LX) }
}

/// Answers for the link's task.
pub fn deliver(d: &'static Delivery) -> bool {
    lx().deliver(d)
}

/// Start the link the boot word asks for, if any.
pub fn start(word: u64) {
    let (mode, a) = match word & 3 {
        1 => (LISTEN, PORT as u64),
        2 => (CONNECT, addr(HOST, (word >> 8) as u16)),
        _ => return,
    };
    if lx().spawn(run(mode, a, word & CHECKS != 0)).is_err() {
        println!("link: no room for the link's task");
    }
}

async fn run(mode: u64, a: u64, checks: bool) {
    let lecho = match start_lecho().await {
        Ok(c) => c,
        Err(e) => return println!("link: could not start lecho: {:?}", e),
    };
    let (ctl, peer, n) = match start_bridge(mode, a).await {
        Ok(c) => c,
        Err(e) => return println!("link: could not start the bridge: {:?}", e),
    };
    let peer = &peer[..n];
    println!("link: up with {}", core::str::from_utf8(peer).unwrap_or("?"));
    if mode == CONNECT && checks {
        if let Err(what) = test(ctl, lecho).await {
            println!("link: check failed: {}", what);
        }
        return;
    }
    let mut label = [0u8; 3 + 16];
    match share_peer_fs(ctl, peer, &mut label).await {
        Ok(()) => println!("link: {}'s file system is {} (try ls {}: in the shell)", core::str::from_utf8(peer).unwrap_or("?"), core::str::from_utf8(&label[..3 + peer.len()]).unwrap_or("?"), core::str::from_utf8(peer).unwrap_or("?")),
        Err(what) => println!("link: no file system from {}: {}", core::str::from_utf8(peer).unwrap_or("?"), what),
    }
}

/// `fs@NAME` into `out`: the name server's name for the file system of
/// the linked instance `NAME`, which the shell's `NAME:` names use.
pub fn fs_label<'a>(name: &[u8], out: &'a mut [u8; 19]) -> &'a str {
    out[..3].copy_from_slice(b"fs@");
    let n = name.len().min(16);
    out[3..3 + n].copy_from_slice(&name[..n]);
    core::str::from_utf8(&out[..3 + n]).unwrap_or("fs@")
}

/// The peer's `fs`, found through its registry, registered with our name
/// server as `fs@NAME`. The name server keeps a copy; the registry proxy
/// stays with us for the link's life.
async fn share_peer_fs(ctl: CapSlot, peer: &[u8], label: &mut [u8; 19]) -> Result<(), &'static str> {
    let registry = Bridge(ctl).peer().await.map_err(|_| "no registry proxy")?;
    let fs = rt::nameserver::lookup(registry, tag!("fs"), false).await.map_err(|_| "the peer publishes no fs")?;
    let names = b().names().ok_or("no name server")?;
    let r = rt::nameserver::register(names.register, fs_label(peer, label), fs, NO_CAP).map_err(|_| "could not register it");
    // With GRANT, so copied: ours goes.
    let _ = rt::drop_cap(fs);
    r.map(|_| ())
}

/// The bridge in a domain of its own, set up and with the link up: its
/// control capability and the peer's name.
async fn start_bridge(mode: u64, a: u64) -> Result<(CapSlot, [u8; 16], usize), Error> {
    let (dom, br) = load_program_with("bridge", NET_KMEM, 0).await?;
    let ctl = rt::mint(br, CONTROL, rights::SEND)?;
    let names = b().names().ok_or(Error::BadCap)?;
    let send = |m: Message| rt::send(ctl, NO_CAP, &m).map(|_| ());
    let [name0, name1] = pack_name(&b().name[..b().name_len]);
    send(Request::Start { timebase: b().timebase, mode, addr: a, name0, name1, stack: client(b().net_stack(), 16), timer: only(TIMER, rights::SEND) }.encode().message)?;
    // With GRANT, so copied: ours go after.
    let (spawn, own) = (only(SPAWN, rights::SEND), only(dom, rights::SPAWN | rights::GRANT));
    send(Request::Grant { spawn, domain: own }.encode().message)?;
    let me = only(br, rights::SEND | rights::GRANT);
    send(Request::Names { names: names.client()?, me }.encode().message)?;
    let _ = rt::drop_cap(own);
    let _ = rt::drop_cap(me);
    for name in [tag!("lecho"), tag!("fs")] {
        send(Request::Publish { name }.encode().message)?;
    }
    let (peer, n) = Bridge(ctl).init().await?;
    Ok((ctl, peer, n))
}

// ---- lecho --------------------------------------------------------------

/// `lecho`: `#echo(x)` answers `#echo(x)` with the same payload;
/// `#call_back(x)` with caps [cb] asks `cb` `#echo(x + 1)` and answers
/// with what came back.
struct Lecho {
    /// (reply badge of our ask, the caller's continuation, cb).
    waiting: [(u64, CapSlot, CapSlot); 4],
    /// `#tally` messages seen (one-way); `#count` answers with it.
    tally: u64,
}

static mut LECHO: Lecho = Lecho { waiting: [(0, NO_CAP, NO_CAP); 4], tally: 0 };
rt::entry!(lecho_main, lecho);

fn lecho(_state: usize, d: &Delivery) {
    let l = unsafe { &mut *core::ptr::addr_of_mut!(LECHO) };
    if d.kind == kind::REPLY || d.kind == kind::BROKEN {
        let Some(w) = l.waiting.iter_mut().find(|w| w.0 == d.badge && w.0 != 0) else { return };
        let (_, k, cb) = core::mem::replace(w, (0, NO_CAP, NO_CAP));
        let m = if d.kind == kind::REPLY && d.tag == tag!("echo") { Message::with(tag!("echo"), [d.data[0]]) } else { Message::with(tag!("error"), [Error::Dead.code() as u64]) };
        let _ = rt::send(k, NO_CAP, &m);
        let _ = rt::drop_cap(cb);
        return;
    }
    if !d.is_request() {
        return;
    }
    match d.tag {
        t if t == tag!("echo") => {
            // SAFETY: the payload belongs to this delivery.
            let _ = rt::send_buf(d.reply, NO_CAP, &Message { tag: tag!("echo"), data: d.data, caps: [NO_CAP; 2] }, unsafe { d.payload() });
        }
        t if t == tag!("tally") => l.tally += 1,
        t if t == tag!("count") => {
            let _ = rt::send(d.reply, NO_CAP, &Message::with(tag!("count"), [l.tally]));
        }
        t if t == tag!("call_back") => {
            let (Ok(cb), Some(slot)) = (rt::keep(d.caps[0]), l.waiting.iter().position(|w| w.0 == 0)) else {
                let _ = rt::send(d.reply, NO_CAP, &Message::with(tag!("error"), [Error::Full.code() as u64]));
                return;
            };
            let Ok(k) = rt::keep(d.reply) else { return };
            match rt::send(cb, rt::abi::REPLY_NEW, &Message::with(tag!("echo"), [d.data[0] + 1])) {
                Ok(badge) => l.waiting[slot] = (badge, k, cb),
                Err(e) => {
                    let _ = rt::send(k, NO_CAP, &Message::with(tag!("error"), [e.code() as u64]));
                    let _ = rt::drop_cap(cb);
                }
            }
        }
        _ => {}
    }
}

/// Start `lecho` in root's domain and register it: our own capability to
/// it (SEND and GRANT).
async fn start_lecho() -> Result<CapSlot, Error> {
    let actor = rt::domain::Spawn(SPAWN).actor(ROOT_DOMAIN, lecho_main as *const () as u64, 0).await?;
    let names = b().names().ok_or(Error::BadCap)?;
    let c = rt::mint(actor, crate::boot::CLIENT | 17, rights::SEND | rights::GRANT)?;
    rt::nameserver::register(names.register, "lecho", c, NO_CAP)?;
    Ok(c)
}

// ---- The checks -------------------------------------------------------------

fn ms() -> u64 {
    rt::time() * 1000 / b().timebase.max(1)
}

async fn test(ctl: CapSlot, mine: CapSlot) -> Result<(), &'static str> {
    // 1. The peer's registry, and what it publishes.
    let registry = Bridge(ctl).peer().await.map_err(|_| "no registry proxy")?;
    let lecho = rt::nameserver::lookup(registry, tag!("lecho"), false).await.map_err(|_| "lecho not found")?;
    let fs = rt::nameserver::lookup(registry, tag!("fs"), false).await.map_err(|_| "fs not found")?;
    println!("link: found the peer's lecho and fs through its registry");

    // 2. Asks in order, with payloads.
    let t0 = rt::time();
    let mut ok = 0;
    for i in 0..100u64 {
        let mut text = [0u8; 32];
        let n = fmt(&mut text, i);
        let d = call_buf(lecho, &Message::with(tag!("echo"), [i]), &text[..n]).await.map_err(|_| "an echo failed")?;
        let mut back = [0u8; 32];
        let m = d.copy_payload(&mut back);
        if d.tag == tag!("echo") && d.data[0] == i && back[..m] == text[..n] {
            ok += 1;
        }
    }
    let us = (rt::time() - t0) * 1_000_000 / b().timebase.max(1) / 100;
    println!("link: {} of 100 asks to the peer's lecho answered in order with their payloads, {} us per round trip", ok, us);

    // 3. The peer's disk, through the typed client, unchanged.
    let mut listing = [0u8; 1024];
    let l = Fs(fs).list(&mut listing).await.map_err(|_| "ls failed")?;
    let text = core::str::from_utf8(&listing[..l.len]).unwrap_or("");
    let hello = text.lines().any(|line| line.trim_start().starts_with("hello "));
    println!("link: ls on the peer's disk through rt::fs: {} file(s), hello among them: {}", l.count, hello);

    // 4. A capability of ours, used by the peer to ask us.
    let mut m = Message::with(tag!("call_back"), [41]);
    m.caps[0] = mine;
    let d = call(lecho, &m).await.map_err(|_| "call_back failed")?;
    println!("link: the peer asked our lecho through a capability we sent it, and answered {}", if d.tag == tag!("echo") { d.data[0] } else { 0 });

    // 4b. One-way messages, many times the link's credit, with an ask
    // after every `WINDOW` as the receiver's credit: none is lost.
    let t0 = rt::time();
    let mut tallied = 0;
    for i in 0..TALLY {
        send_when_ready(lecho, NO_CAP, &Message::with(tag!("tally"), [i]), &[0; 64]).await.map_err(|_| "a tally send failed")?;
        if (i + 1) % WINDOW == 0 {
            tallied = call(lecho, &Message::new(tag!("count"))).await.map_err(|_| "count failed")?.data[0];
        }
    }
    let ms_taken = (rt::time() - t0) * 1000 / b().timebase.max(1);
    println!("link: {} one-way messages in windows of {}, the peer counted {} ({} ms)", TALLY, WINDOW, tallied, ms_taken);

    // 5. What the peer does not publish.
    let hidden = rt::nameserver::lookup(registry, tag!("blk"), false).await;
    println!("link: a name the peer does not publish is not found: {}", hidden.is_err());

    // 6. Our proxies go; so do the peer's exports.
    let _ = rt::drop_cap(lecho);
    let _ = rt::drop_cap(fs);
    let mut exports = u64::MAX;
    let mut checks = 0;
    while exports != 0 && checks < 50 {
        sleep_ms(100).await;
        checks += 1;
        exports = Bridge::stats(registry).await.map(|s| s.exports).unwrap_or(u64::MAX);
    }
    println!("link: after we dropped our proxies the peer holds {} export(s)", exports);
    let st = Bridge::stats(ctl).await.map_err(|_| "no stats")?;
    println!("link: our bridge: {} import(s), {} question(s) waiting, {} frames in, {} out, {} refused", st.imports, st.asked, st.frames_in, st.frames_out, st.refused);

    // 7. The peer stops answering (xtask freezes its QEMU): the keepalive
    // notices, and the ask in flight breaks.
    let lecho = rt::nameserver::lookup(registry, tag!("lecho"), false).await.map_err(|_| "lecho not found again")?;
    println!("link: freeze the peer now");
    let t0 = ms();
    let mut broke = None;
    while ms() - t0 < 15_000 {
        let r = call(lecho, &Message::with(tag!("echo"), [0])).await;
        if let Err(e) = r {
            broke = Some((ms() - t0, matches!(e, CallError::Broken(_))));
            break;
        }
        sleep_ms(100).await;
    }
    let Some((after, broken)) = broke else { return Err("asks still answered 15 s after the freeze") };
    println!("link: after the freeze an ask in flight ended {} after {} ms", if broken { "with #broken" } else { "without an answer" }, after);
    let mut dead = false;
    for _ in 0..20 {
        if let Err(Error::Dead) = rt::send(lecho, NO_CAP, &Message::with(tag!("echo"), [0])) {
            dead = true;
            break;
        }
        sleep_ms(50).await;
    }
    println!("link: sends to the dead link's proxies fail with Dead: {}", dead);
    if ok == 100 && hello && exports == 0 && broken && dead && d.tag == tag!("echo") && d.data[0] == 42 && hidden.is_err() && tallied == TALLY {
        println!("link: all checks passed");
    }
    Ok(())
}

/// "ping N" into `out`; its length.
fn fmt(out: &mut [u8], i: u64) -> usize {
    let mut w = Cursor { buf: out, len: 0 };
    let _ = core::fmt::Write::write_fmt(&mut w, format_args!("ping {}", i));
    w.len
}

struct Cursor<'a> {
    buf: &'a mut [u8],
    len: usize,
}

impl core::fmt::Write for Cursor<'_> {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let n = s.len().min(self.buf.len() - self.len);
        self.buf[self.len..self.len + n].copy_from_slice(&s.as_bytes()[..n]);
        self.len += n;
        Ok(())
    }
}
