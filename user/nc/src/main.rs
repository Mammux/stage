//! `run nc HOST PORT [TEXT]`: a small netcat, to show the `net` service
//! of capability manifests.
//!
//! Its manifest asks for `service("net")`: the root actor grants a client
//! capability to the TCP/IP stack that may only `#connect` and `#ping`,
//! and a capability to the program itself for its connection's events
//! (`rt::net`). It holds nothing else of the network: it cannot listen on
//! a port, bind UDP or change the stack.
//!
//! - `run nc HOST PORT [TEXT]` pings `HOST`, connects to `HOST:PORT`,
//!   sends `TEXT` and a newline if there is one, prints what comes back
//!   until the peer closes, then closes too.
//! - `run nc check` shows that its capability may not `#listen` or
//!   `#lossy` (the stack refuses with `BadCap`).
//! - `run nc crash HOST PORT` connects, sends `crash` and a newline and
//!   crashes, without closing: the stack resets the connection when its
//!   next event finds the program gone.
#![no_std]
#![no_main]

use core::fmt::Write;

use rt::abi::{tag, Delivery, Error, Message, NO_CAP};
use rt::console::Console;
use rt::exec::{notified, Executor};
use rt::net::{parse_ip, Inbox, Ip, Net, WINDOW};
use rt::program::{Caps, Started};

/// The notification bit the handler wakes the task with when the
/// connection's inbox has news.
const NEWS: u64 = 1 << 62;

static mut CAPS: Caps = Caps::new();
static mut EXEC: Executor<1, 512> = Executor::new();
static mut INBOX: Inbox<WINDOW> = Inbox::new();
static mut BUF: [u8; WINDOW] = [0; WINDOW];

fn caps() -> &'static mut Caps {
    // SAFETY: one actor, one delivery at a time.
    unsafe { &mut *core::ptr::addr_of_mut!(CAPS) }
}

fn exec() -> &'static mut Executor<1, 512> {
    // SAFETY: as above.
    unsafe { &mut *core::ptr::addr_of_mut!(EXEC) }
}

fn inbox() -> &'static mut Inbox<WINDOW> {
    // SAFETY: as above.
    unsafe { &mut *core::ptr::addr_of_mut!(INBOX) }
}

fn buf() -> &'static mut [u8; WINDOW] {
    // SAFETY: only the one task uses it.
    unsafe { &mut *core::ptr::addr_of_mut!(BUF) }
}

/// Ping, connect, send, print until the peer closes.
async fn talk(mut console: Console, net: Net, ip: u32, port: u16, text: &str, crash: bool) -> Result<u64, Error> {
    match net.ping(ip).await {
        Ok(Some(us)) => {
            let _ = write!(console, "nc: ping {}: {}.{:03} ms\r\n", Ip(ip), us / 1000, us % 1000);
        }
        Ok(None) => {
            let _ = write!(console, "nc: ping {}: no reply\r\n", Ip(ip));
        }
        Err(e) => {
            let _ = write!(console, "nc: ping {}: {:?}\r\n", Ip(ip), e);
        }
    }
    let conn = net.connect(ip, port).await?;
    inbox().attach(conn);
    let _ = write!(console, "nc: connected to {}:{}\r\n", Ip(conn.ip), conn.port);
    if !text.is_empty() {
        conn.write(text.as_bytes()).await?;
        conn.write(b"\n").await?;
    }
    if crash {
        let _ = write!(console, "nc: crashing with the connection open\r\n");
        let _ = console.flush().await;
        rt::crash();
    }
    let mut got = 0u64;
    loop {
        let n = inbox().read(buf());
        if n > 0 {
            got += n as u64;
            console.write(&buf()[..n])?;
            continue;
        }
        if inbox().closed() {
            break;
        }
        // Nothing can arrive between the checks above and this wait: the
        // handler runs only while the task is suspended.
        notified(NEWS).await;
    }
    let _ = conn.close();
    conn.release();
    let _ = write!(console, "\r\nnc: {} byte(s) received, the peer closed\r\n", got);
    Ok(got)
}

/// Requests a program's stack capability may not make.
async fn check(mut console: Console, net: Net) {
    let refused = |r: Result<rt::exec::Reply, rt::exec::CallError>| matches!(r, Err(rt::exec::CallError::Refused(c)) if c == Error::BadCap.code());
    let mut listen = Message::with(tag!("listen"), [8080, 0]);
    listen.caps[0] = net.events;
    let l = refused(rt::exec::call(net.stack, &listen).await);
    let lossy = refused(rt::exec::call(net.stack, &Message::with(tag!("lossy"), [2])).await);
    let _ = write!(console, "nc: the stack refused #listen: {}, #lossy: {}\r\n", l, lossy);
}

async fn main(start: Started) -> u64 {
    let mut console = start.console;
    let Some(net) = caps().net() else {
        let _ = write!(console, "nc: no network (the manifest asks for it; is there a card?)\r\n");
        return 2;
    };
    let args = start.args;
    let mut words = args.words();
    match (words.next(), words.next()) {
        (Some("check"), None) => {
            check(console, net).await;
            0
        }
        (Some(first), Some(second)) => {
            let crash = first == "crash";
            let (host, port) = if crash { (second, words.next().unwrap_or("")) } else { (first, second) };
            let (Some(ip), Ok(port)) = (parse_ip(host), port.parse::<u16>()) else {
                let _ = write!(console, "usage: run nc HOST PORT [TEXT] (HOST as a.b.c.d)\r\n");
                return 2;
            };
            // The rest of the line.
            let text = if crash { "crash" } else { args.as_str().splitn(3, ' ').nth(2).unwrap_or("").trim() };
            match talk(console, net, ip, port, text, crash).await {
                Ok(_) => 0,
                Err(e) => {
                    let _ = write!(console, "nc: {}:{}: {:?}\r\n", Ip(ip), port, e);
                    1
                }
            }
        }
        _ => {
            let _ = write!(console, "usage: run nc HOST PORT [TEXT] | run nc check | run nc crash HOST PORT\r\n");
            2
        }
    }
}

/// Drop every capability the program holds (they belong to the domain).
fn drop_caps() {
    let c = caps();
    for s in c.services.iter().map(|s| s.1).chain([c.events]) {
        if s != NO_CAP {
            let _ = rt::drop_cap(s);
        }
    }
}

fn nc(_state: usize, d: &'static Delivery) {
    if exec().deliver(d) {
        return;
    }
    if inbox().take(d) {
        exec().notify(NEWS);
        return;
    }
    if caps().take(d) {
        return;
    }
    let Some(Ok(start)) = Started::from(d).map(Started::keep) else { return };
    let _ = exec().spawn(async move {
        let code = main(start).await;
        let _ = start.console.flush().await;
        drop_caps();
        let _ = start.exit(code);
    });
}

// A client of the TCP/IP stack: connections out and pings, nothing else.
rt::manifest!(service("net"));
rt::entry!(_start, nc);
