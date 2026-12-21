//! `run amqpcat ...`: publish and consume through the AMQP broker, to show
//! the `amqp` service of capability manifests (`rt::amqp`).
//!
//! Its manifest asks for `service("amqp")`: root asks the running `amqpd`
//! for a session and grants the program a capability to it, nothing
//! else. Without `amqpd` running, root does not start it.
//!
//! - `run amqpcat sub QUEUE N [crash]` declares `QUEUE`, consumes `N`
//!   messages from it (acknowledging each) and prints how many bytes they
//!   held and their byte sum; with `crash` it crashes after the `N`th
//!   without acknowledging any, and the broker puts them back.
//! - `run amqpcat pub QUEUE N TEXT` declares `QUEUE` and publishes `TEXT`
//!   to it `N` times; a `TEXT` of `#SIZE` is a body of `SIZE` bytes
//!   (byte `i` is `i % 251`).
//! - `run amqpcat get QUEUE` takes one message from `QUEUE` and prints it.
#![no_std]
#![no_main]

use core::fmt::Write;

use rt::abi::{Delivery, NO_CAP};
use rt::amqp::{Amqp, AmqpError, Inbox, INBOX, MAX_BODY};
use rt::console::Console;
use rt::exec::{notified, Executor};
use rt::program::{Caps, Started};

/// The notification bit the handler wakes the task with when the inbox
/// has news.
const NEWS: u64 = 1 << 62;

static mut CAPS: Caps = Caps::new();
static mut EXEC: Executor<1, 1024> = Executor::new();
static mut INBOX_: Inbox<INBOX> = Inbox::new();
static mut BODY: [u8; MAX_BODY] = [0; MAX_BODY];

fn caps() -> &'static mut Caps {
    // SAFETY: one actor, one delivery at a time.
    unsafe { &mut *core::ptr::addr_of_mut!(CAPS) }
}

fn exec() -> &'static mut Executor<1, 1024> {
    // SAFETY: as above.
    unsafe { &mut *core::ptr::addr_of_mut!(EXEC) }
}

fn inbox() -> &'static mut Inbox<INBOX> {
    // SAFETY: as above.
    unsafe { &mut *core::ptr::addr_of_mut!(INBOX_) }
}

fn body() -> &'static mut [u8; MAX_BODY] {
    // SAFETY: only the one task uses it.
    unsafe { &mut *core::ptr::addr_of_mut!(BODY) }
}

/// Consume `n` messages from `queue`.
async fn sub(console: &mut Console, amqp: Amqp, queue: &str, n: u64, crash: bool) -> Result<(), AmqpError> {
    amqp.declare_queue(queue.as_bytes(), 0).await?;
    amqp.consume(queue.as_bytes(), 32, false).await?;
    let _ = write!(console, "amqpcat: consuming from {}\r\n", queue);
    let _ = console.flush().await;
    let (mut got, mut bytes, mut sum, mut redelivered) = (0u64, 0u64, 0u64, 0u64);
    while got < n {
        let Some(m) = inbox().next(body()) else {
            if inbox().ended() {
                return Err(AmqpError::Gone);
            }
            notified(NEWS).await;
            continue;
        };
        got += 1;
        bytes += m.length as u64;
        sum += body()[..m.length.min(MAX_BODY)].iter().map(|&b| b as u64).sum::<u64>();
        redelivered += m.redelivered as u64;
        if !crash {
            amqp.ack(m.tag, false);
        }
    }
    if crash {
        let _ = write!(console, "amqpcat: {} message(s) unacknowledged, crashing\r\n", got);
        let _ = console.flush().await;
        rt::crash();
    }
    let _ = write!(console, "amqpcat: {} message(s), {} bytes, sum {}, {} redelivered\r\n", got, bytes, sum, redelivered);
    Ok(())
}

/// Publish `text` (or `#SIZE` bytes) to `queue` `n` times.
async fn publish(console: &mut Console, amqp: Amqp, queue: &str, n: u64, text: &str) -> Result<(), AmqpError> {
    amqp.declare_queue(queue.as_bytes(), 0).await?;
    let len = match text.strip_prefix('#').map(str::parse::<usize>) {
        Some(Ok(size)) => {
            let size = size.min(MAX_BODY);
            for (i, b) in body()[..size].iter_mut().enumerate() {
                *b = (i % 251) as u8;
            }
            size
        }
        _ => {
            let size = text.len().min(MAX_BODY);
            body()[..size].copy_from_slice(&text.as_bytes()[..size]);
            size
        }
    };
    let mut queues = 0;
    for _ in 0..n {
        queues += amqp.publish(b"", queue.as_bytes(), &body()[..len], false).await?.queues;
    }
    let _ = write!(console, "amqpcat: published {} message(s) of {} bytes to {} ({} queued)\r\n", n, len, queue, queues);
    Ok(())
}

/// Take one message from `queue` and print it.
async fn get(console: &mut Console, amqp: Amqp, queue: &str) -> Result<(), AmqpError> {
    let Some(g) = amqp.get(queue.as_bytes()).await? else {
        let _ = write!(console, "amqpcat: {} is empty\r\n", queue);
        return Ok(());
    };
    let m = loop {
        if let Some(m) = inbox().next(body()) {
            break m;
        }
        if inbox().ended() {
            return Err(AmqpError::Gone);
        }
        notified(NEWS).await;
    };
    amqp.ack(g.tag, false);
    let text = core::str::from_utf8(&body()[..m.length.min(64)]).unwrap_or("(binary)");
    let _ = write!(console, "amqpcat: {} bytes, {} left: {}\r\n", m.length, g.remaining, text);
    Ok(())
}

async fn main(start: Started) -> u64 {
    let mut console = start.console;
    let Some(amqp) = caps().amqp() else {
        let _ = write!(console, "amqpcat: no amqp service\r\n");
        return 2;
    };
    inbox().attach(&amqp);
    let args = start.args;
    let mut words = args.words();
    let usage = "usage: run amqpcat sub QUEUE N [crash] | pub QUEUE N TEXT | get QUEUE\r\n";
    let r = match (words.next(), words.next(), words.next()) {
        (Some("sub"), Some(q), Some(n)) => {
            let crash = words.next() == Some("crash");
            match n.parse() {
                Ok(n) => sub(&mut console, amqp, q, n, crash).await,
                Err(_) => {
                    let _ = console.write(usage.as_bytes());
                    return 2;
                }
            }
        }
        (Some("pub"), Some(q), Some(n)) => {
            // The rest of the line.
            let text = args.as_str().splitn(4, ' ').nth(3).unwrap_or("").trim();
            match n.parse() {
                Ok(n) => publish(&mut console, amqp, q, n, text).await,
                Err(_) => {
                    let _ = console.write(usage.as_bytes());
                    return 2;
                }
            }
        }
        (Some("get"), Some(q), None) => get(&mut console, amqp, q).await,
        _ => {
            let _ = console.write(usage.as_bytes());
            return 2;
        }
    };
    let _ = amqp.bye().await;
    match r {
        Ok(()) => 0,
        Err(e) => {
            let _ = write!(console, "amqpcat: {:?}\r\n", e);
            1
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

fn amqpcat(_state: usize, d: &'static Delivery) {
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

// A session of the AMQP broker, and nothing else.
rt::manifest!(service("amqp"));
rt::entry!(_start, amqpcat);
