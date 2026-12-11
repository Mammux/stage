//! `cargo xtask load`: a host load generator for the guest's TCP services.
//!
//! Opens many connections at once through QEMU's forwarded port and runs
//! request/response exchanges on each, with one `epoll` loop and no
//! threads. Two kinds of exchange:
//!
//! * echo: send `size` bytes, expect the same bytes back (port 7, `echod`);
//! * http: `GET path`, expect `200` and a body of `Content-Length` bytes,
//!   optionally equal to a given file (port 80, `httpd`).
//!
//! With `barrier`, every connection finishes its first exchange before any
//! goes on to the second, so all of them are open at the same moment: that
//! is what "N concurrent connections" means in the tests. A connection that
//! makes no progress for `stall` counts as failed, with the reason.
//!
//! Through slirp a host `connect` succeeds as soon as QEMU accepts it, even
//! if the guest never answers the SYN slirp forwards, so a connection only
//! counts once its first answer has arrived.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{SocketAddrV4, TcpStream};
use std::time::Duration;

#[derive(Clone)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub enum Exchange {
    Echo { size: usize },
    Http { path: String, body: Option<Vec<u8>> },
}

#[derive(Clone)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub struct Spec {
    pub addr: SocketAddrV4,
    pub conns: usize,
    pub requests: usize,
    pub exchange: Exchange,
    /// How many connections may be waiting for their first answer at once.
    /// slirp listens on the forwarded port with a backlog of 1, so a burst
    /// of connects overflows the host's accept queue and the host's
    /// retransmission backoff (1 s, 2 s, ...) then dominates; a few at a
    /// time is faster.
    pub parallel: usize,
    /// All connections finish their first exchange before any goes on.
    pub barrier: bool,
    /// A connection with no progress for this long has failed.
    pub stall: Duration,
    /// Give up on everything after this long.
    pub deadline: Duration,
}

impl Spec {
    pub fn echo(port: u16, conns: usize, requests: usize, size: usize) -> Spec {
        Spec {
            addr: SocketAddrV4::new([127, 0, 0, 1].into(), port),
            conns,
            requests,
            exchange: Exchange::Echo { size },
            parallel: 2,
            barrier: true,
            stall: Duration::from_secs(10),
            deadline: Duration::from_secs(120),
        }
    }

    /// `requests` keep-alive GETs of `path` on each of `conns`
    /// connections; every body must be `body`.
    pub fn http(port: u16, conns: usize, requests: usize, path: &str, body: Vec<u8>) -> Spec {
        Spec { exchange: Exchange::Http { path: path.into(), body: Some(body) }, ..Spec::echo(port, conns, requests, 0) }
    }
}

/// One GET on a connection of its own: the whole answer, or why not.
pub fn get(port: u16, path: &str) -> Result<String, String> {
    let mut s = TcpStream::connect(("127.0.0.1", port)).map_err(|e| e.to_string())?;
    s.set_read_timeout(Some(Duration::from_secs(10))).map_err(|e| e.to_string())?;
    write!(s, "GET {path} HTTP/1.1\r\nHost: stage\r\nConnection: close\r\n\r\n").map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    s.read_to_end(&mut out).map_err(|e| e.to_string())?;
    Ok(String::from_utf8_lossy(&out).into_owned())
}

#[derive(Default)]
pub struct Report {
    pub conns: usize,
    /// Connections whose first exchange completed.
    pub answered: usize,
    /// Connections that completed every exchange and closed cleanly.
    pub completed: usize,
    /// Most connections open with an answer at one moment.
    pub peak_open: usize,
    pub exchanges: usize,
    pub failures: BTreeMap<String, usize>,
    pub latencies_us: Vec<u64>,
    pub elapsed: Duration,
    /// Further `host: ` lines.
    pub notes: Vec<String>,
}

impl Report {
    fn percentile(&self, p: f64) -> u64 {
        if self.latencies_us.is_empty() {
            return 0;
        }
        let i = ((self.latencies_us.len() - 1) as f64 * p).round() as usize;
        self.latencies_us[i]
    }

    /// One line per fact, each starting with `host: load`, for the test
    /// output.
    pub fn lines(&self) -> String {
        let secs = self.elapsed.as_secs_f64().max(1e-6);
        let mut s = format!(
            "host: load {} connection(s): {} answered, {} completed, peak {} open at once\n\
             host: load {} exchange(s) in {:.1} s, {:.0}/s, latency p50 {} us, p99 {} us, max {} us\n",
            self.conns,
            self.answered,
            self.completed,
            self.peak_open,
            self.exchanges,
            secs,
            self.exchanges as f64 / secs,
            self.percentile(0.5),
            self.percentile(0.99),
            self.latencies_us.last().copied().unwrap_or(0),
        );
        for (why, n) in &self.failures {
            s.push_str(&format!("host: load {n} failed: {why}\n"));
        }
        for n in &self.notes {
            s.push_str(&format!("host: {n}\n"));
        }
        s
    }
}

// The generator runs one `epoll` loop, so it needs Linux. Elsewhere the
// rest of xtask still builds, and a load run reports why it cannot run.
#[cfg(target_os = "linux")]
mod epoll;
#[cfg(target_os = "linux")]
pub use epoll::{raise_fd_limit, run};

#[cfg(not(target_os = "linux"))]
pub fn raise_fd_limit() {}

#[cfg(not(target_os = "linux"))]
pub fn run(spec: &Spec) -> Report {
    let mut report = Report { conns: spec.conns, ..Default::default() };
    report.failures.insert("the load generator needs Linux (epoll)".into(), spec.conns);
    report
}

/// `cargo xtask load [--port P] [--conns N] [--requests M] [--size B]
/// [--http PATH] [--parallel K] [--no-barrier] [--stall S]` against a
/// running guest (`cargo xtask run --args demo=net` in another terminal).
pub fn main(args: impl Iterator<Item = String>) -> i32 {
    raise_fd_limit();
    let mut spec = Spec::echo(crate::net_port(), 100, 10, 64);
    let mut it = args;
    while let Some(a) = it.next() {
        let mut val = || it.next().unwrap_or_else(|| panic!("{a} needs a value"));
        match a.as_str() {
            "--port" => spec.addr.set_port(val().parse().expect("--port P")),
            "--conns" => spec.conns = val().parse().expect("--conns N"),
            "--requests" => spec.requests = val().parse().expect("--requests M"),
            "--size" => spec.exchange = Exchange::Echo { size: val().parse().expect("--size B") },
            "--http" => spec.exchange = Exchange::Http { path: val(), body: None },
            "--parallel" => spec.parallel = val().parse().expect("--parallel K"),
            "--stall" => spec.stall = Duration::from_secs(val().parse().expect("--stall S")),
            "--no-barrier" => spec.barrier = false,
            other => {
                eprintln!("unknown option {other}");
                return 2;
            }
        }
    }
    let r = run(&spec);
    print!("{}", r.lines());
    if r.completed == spec.conns {
        0
    } else {
        1
    }
}
