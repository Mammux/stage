//! `run nc HOST PORT [TEXT]`: a small netcat, to show the `net` service
//! of capability manifests.
//!
//! Its manifest asks for `service("net")`: the root actor grants a client
//! capability to the TCP/IP stack that may connect, ping, bind UDP and
//! resolve names, and a capability to the program itself for its events
//! (`rt::net`). It holds nothing else of the network: it cannot listen on
//! a TCP port, bind a privileged UDP port or change the stack.
//!
//! - `run nc HOST PORT [TEXT]` pings `HOST`, connects to `HOST:PORT`,
//!   sends `TEXT` and a newline if there is one, prints what comes back
//!   until the peer closes, then closes too. `HOST` is `a.b.c.d` or a
//!   name resolved by DNS.
//! - `run nc -u HOST PORT [TEXT]` sends one UDP datagram and prints its
//!   first reply.
//! - `run nc resolve HOST` resolves a name through the stack's DNS
//!   server; `run nc resolve SERVER PORT HOST` asks another server.
//! - `run nc check` shows that its capability may not `#listen` or
//!   `#lossy` (the stack refuses with `BadCap`).
//! - `run nc crash HOST PORT` connects, sends `crash` and a newline and
//!   crashes, without closing: the stack resets the connection when its
//!   next event finds the program gone.
//! - `run nc -l` listens on TCP port 7000 (manifest `listen(7000)`),
//!   takes one connection, sends a greeting, prints what comes back until
//!   the peer closes, then closes too.
#![no_std]
#![no_main]

use core::fmt::Write;

use rt::abi::{tag, Delivery, Error, Message, NO_CAP};
use rt::console::Console;
use rt::exec::{notified, Executor};
use rt::net::{parse_ip, Conn, Inbox, Ip, Listener, Net, UdpInbox, WINDOW};
use rt::program::{Caps, Started};

/// The notification bit the handler wakes the task with when the
/// connection's inbox has news.
const NEWS: u64 = 1 << 62;

static mut CAPS: Caps = Caps::new();
static mut EXEC: Executor<1, 512> = Executor::new();
static mut INBOX: Inbox<WINDOW> = Inbox::new();
static mut UDP_INBOX: UdpInbox<2048> = UdpInbox::new();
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

fn udp_inbox() -> &'static mut UdpInbox<2048> {
    // SAFETY: as above.
    unsafe { &mut *core::ptr::addr_of_mut!(UDP_INBOX) }
}

/// The connection the listener accepted, until the task takes it.
static mut ACCEPTED: Option<Conn> = None;

fn accepted() -> &'static mut Option<Conn> {
    // SAFETY: one actor, one delivery at a time.
    unsafe { &mut *core::ptr::addr_of_mut!(ACCEPTED) }
}

fn buf() -> &'static mut [u8; WINDOW] {
    // SAFETY: only the one task uses it.
    unsafe { &mut *core::ptr::addr_of_mut!(BUF) }
}

async fn host_ip(net: Net, host: &str) -> Result<u32, Error> {
    match parse_ip(host) {
        Some(ip) => Ok(ip),
        None => net.resolve(host).await,
    }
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
    let got = read_all(&mut console).await?;
    let _ = conn.close();
    conn.release();
    let _ = write!(console, "\r\nnc: {} byte(s) received, the peer closed\r\n", got);
    Ok(got)
}

/// Print what the inbox's connection sends until the peer closes; how
/// many bytes that was.
async fn read_all(console: &mut Console) -> Result<u64, Error> {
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
    Ok(got)
}

/// Send one UDP datagram and print its first reply.
async fn udp_talk(mut console: Console, net: Net, host: &str, port: u16, text: &str) -> Result<u64, Error> {
    let ip = host_ip(net, host).await?;
    let sock = net.udp().await?;
    udp_inbox().attach(sock);
    let _ = write!(console, "nc: udp from local port {} to {}:{}\r\n", sock.port, Ip(ip), port);
    let _ = console.flush().await;
    sock.send(ip, port, text.as_bytes()).await?;
    let got = loop {
        if let Some((from, from_port, n)) = udp_inbox().read(buf()) {
            console.write(&buf()[..n])?;
            console.write(b"\r\n")?;
            let _ = write!(console, "nc: udp {} byte(s) from {}:{}\r\n", n, Ip(from), from_port);
            break n as u64;
        }
        notified(NEWS).await;
    };
    let _ = sock.close().await;
    Ok(got)
}

/// `nc -l`: listen, take one connection, greet it, print what it sends.
async fn listen(mut console: Console, l: Listener, net: Net) -> Result<u64, Error> {
    l.listen(1).await?;
    let _ = write!(console, "nc: listening on tcp port {}\r\n", l.port);
    let _ = console.flush().await;
    let conn = loop {
        if let Some(c) = accepted().take() {
            break c;
        }
        notified(NEWS).await;
    };
    // Its events to the same place as a connection we open.
    conn.route(net.events).await?;
    inbox().attach(conn);
    let _ = write!(console, "nc: accepted {}:{}\r\n", Ip(conn.ip), conn.port);
    conn.write(b"hello from the listener\n").await?;
    let got = read_all(&mut console).await?;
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
    // The listen capability may listen on its own port only.
    if let Some(lc) = caps().listener() {
        let mut other = Message::with(tag!("listen"), [lc.port as u64 + 1, 0]);
        other.caps[0] = lc.events;
        let o = refused(rt::exec::call(lc.stack, &other).await);
        let _ = write!(console, "nc: the stack refused #listen on port {}: {}\r\n", lc.port + 1, o);
    }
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
        (Some("-l"), None) => {
            let Some(l) = caps().listener() else {
                let _ = write!(console, "nc: no listener (the manifest asks for one)\r\n");
                return 2;
            };
            match listen(console, l, net).await {
                Ok(_) => 0,
                Err(e) => {
                    let _ = write!(console, "nc: listen: {:?}\r\n", e);
                    1
                }
            }
        }
        (Some("-u"), Some(host)) => {
            let Some(port) = words.next().and_then(|p| p.parse::<u16>().ok()) else {
                let _ = write!(console, "usage: run nc -u HOST PORT [TEXT]\r\n");
                return 2;
            };
            let text = args.as_str().splitn(4, ' ').nth(3).unwrap_or("").trim();
            match udp_talk(console, net, host, port, text).await {
                Ok(_) => 0,
                Err(e) => {
                    let _ = write!(console, "nc: udp {}:{}: {:?}\r\n", host, port, e);
                    1
                }
            }
        }
        (Some("resolve"), Some(host)) => {
            let (server, sport, name) = match (words.next(), words.next(), parse_ip(host)) {
                (Some(port), Some(name), Some(server)) => match port.parse::<u16>() {
                    Ok(sport) => (server, sport, name),
                    Err(_) => {
                        let _ = write!(console, "usage: run nc resolve [SERVER PORT] HOST\r\n");
                        return 2;
                    }
                },
                (None, None, _) => (0, 0, host),
                _ => {
                    let _ = write!(console, "usage: run nc resolve [SERVER PORT] HOST\r\n");
                    return 2;
                }
            };
            match net.resolve_at(server, sport, name).await {
                Ok(ip) => {
                    let _ = write!(console, "nc: {} is {}\r\n", name, Ip(ip));
                    0
                }
                Err(e) => {
                    let _ = write!(console, "nc: resolve {}: {:?}\r\n", name, e);
                    1
                }
            }
        }
        (Some(first), Some(second)) => {
            let crash = first == "crash";
            let (host, port) = if crash { (second, words.next().unwrap_or("")) } else { (first, second) };
            let Ok(port) = port.parse::<u16>() else {
                let _ = write!(console, "usage: run nc HOST PORT [TEXT] (HOST as a.b.c.d or a name)\r\n");
                return 2;
            };
            let ip = match host_ip(net, host).await {
                Ok(ip) => ip,
                Err(e) => {
                    let _ = write!(console, "nc: {}: {:?}\r\n", host, e);
                    return 1;
                }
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
            let _ = write!(console, "usage: run nc HOST PORT [TEXT] | run nc -u HOST PORT [TEXT] | run nc resolve [SERVER PORT] HOST | run nc -l | run nc check | run nc crash HOST PORT\r\n");
            2
        }
    }
}

/// Drop every capability the program holds (they belong to the domain).
fn drop_caps() {
    let c = caps();
    let l = c.listen.map(|l| [l.stack, l.events]).unwrap_or([NO_CAP; 2]);
    for s in c.services.iter().map(|s| s.1).chain([c.events]).chain(l) {
        if s != NO_CAP {
            let _ = rt::drop_cap(s);
        }
    }
}

fn nc(_state: usize, d: &'static Delivery) {
    if exec().deliver(d) {
        return;
    }
    if inbox().take(d) || udp_inbox().take(d) {
        exec().notify(NEWS);
        return;
    }
    if let Some(c) = rt::net::accepted(d) {
        match c {
            Ok(c) if accepted().is_none() => *accepted() = Some(c),
            // Only one: close any other.
            Ok(c) => {
                let _ = c.close();
                c.release();
            }
            Err(_) => {}
        }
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

// A client of the TCP/IP stack: connections out and pings, and listening
// on port 7000.
rt::manifest!(service("net"), listen(7000));
rt::entry!(_start, nc);
