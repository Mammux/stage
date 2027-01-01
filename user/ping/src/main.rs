//! `run ping [HOST] [COUNT]`: traditional ICMP echo requests.
//!
//! Its manifest asks for `service("net")`: the root actor grants the
//! stack capability that may `#ping` (and resolve DNS names), plus the
//! program's own event capability. `HOST` is an IPv4 address or a name
//! resolved through the stack's DNS server; it defaults to the gateway
//! 10.0.2.2. `COUNT` defaults to 4 and is at most 100. Each echo is one
//! `Net::ping` round trip; `ping` prints the round trip and a summary.
#![no_std]
#![no_main]

use core::fmt::Write;

use rt::abi::{Delivery, NO_CAP};
use rt::console::Console;
use rt::exec::Executor;
use rt::net::{parse_ip, Ip, Net};
use rt::program::{Caps, Started};

static mut CAPS: Caps = Caps::new();
static mut EXEC: Executor<1, 256> = Executor::new();

fn caps() -> &'static mut Caps {
    // SAFETY: one actor, one delivery at a time.
    unsafe { &mut *core::ptr::addr_of_mut!(CAPS) }
}

fn exec() -> &'static mut Executor<1, 256> {
    // SAFETY: as above.
    unsafe { &mut *core::ptr::addr_of_mut!(EXEC) }
}

fn usage(mut console: Console) -> u64 {
    let _ = write!(console, "usage: run ping [HOST] [COUNT]\r\n");
    2
}

async fn run(mut console: Console, net: Net, start: Started) -> u64 {
    let args = start.args;
    let mut words = args.words();
    let host = words.next().unwrap_or("10.0.2.2");
    let count = match words.next() {
        Some(w) => match w.parse::<u64>() {
            Ok(n) if (1..=100).contains(&n) => n,
            _ => return usage(console),
        },
        None => 4,
    };
    if words.next().is_some() {
        return usage(console);
    }
    let ip = match parse_ip(host) {
        Some(ip) => ip,
        None => match net.resolve(host).await {
            Ok(ip) => ip,
            Err(e) => {
                let _ = write!(console, "ping: {}: {:?}\r\n", host, e);
                return 1;
            }
        },
    };
    let _ = write!(console, "ping: PING {} ({}): 40 data bytes, {} packet(s)\r\n", host, Ip(ip), count);
    let (mut received, mut min, mut max, mut sum) = (0u64, u64::MAX, 0u64, 0u64);
    for seq in 1..=count {
        match net.ping(ip).await {
            Ok(Some(us)) => {
                received += 1;
                sum += us;
                min = min.min(us);
                max = max.max(us);
                let _ = write!(
                    console,
                    "ping: 40 bytes from {}: icmp_seq={} time={}.{:03} ms\r\n",
                    Ip(ip),
                    seq,
                    us / 1000,
                    us % 1000
                );
            }
            Ok(None) => {
                let _ = write!(console, "ping: timeout from {} for icmp_seq={}\r\n", Ip(ip), seq);
            }
            Err(e) => {
                let _ = write!(console, "ping: {}: {:?}\r\n", Ip(ip), e);
                break;
            }
        }
    }
    let lost = (count - received) * 100 / count;
    if received > 0 {
        let (lo, avg, hi) = (min, sum / received, max);
        let _ = write!(
            console,
            "ping: {} packets transmitted, {} received, {}% packet loss, min/avg/max = {}.{:03}/{}.{:03}/{}.{:03} ms\r\n",
            count,
            received,
            lost,
            lo / 1000,
            lo % 1000,
            avg / 1000,
            avg % 1000,
            hi / 1000,
            hi % 1000
        );
    } else {
        let _ = write!(console, "ping: {} packets transmitted, 0 received, {}% packet loss\r\n", count, lost);
    }
    if received == count {
        0
    } else {
        1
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

fn ping(_state: usize, d: &'static Delivery) {
    if exec().deliver(d) {
        return;
    }
    if caps().take(d) {
        return;
    }
    let Some(Ok(start)) = Started::from(d).map(Started::keep) else { return };
    let _ = exec().spawn(async move {
        let code = if let Some(net) = caps().net() {
            run(start.console, net, start).await
        } else {
            let mut console = start.console;
            let _ = write!(console, "ping: no network (the manifest asks for service net)\r\n");
            2
        };
        let _ = start.console.flush().await;
        drop_caps();
        let _ = start.exit(code);
    });
}

rt::manifest!(service("net"));
rt::entry!(_start, ping);
