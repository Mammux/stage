//! `cargo xtask rawload`: a load generator that speaks Ethernet frames
//! straight to the guest's network card, without slirp.
//!
//! QEMU runs the card on a `-netdev stream` Unix socket (`--raw`), which
//! carries each frame behind a 4-byte big-endian length. This program
//! connects to it and plays the rest of the network: it answers ARP for
//! every address but the guest's, and runs many small TCP clients, each
//! from an address of its own in 10.1.0.0/16 (behind the gateway, so the
//! guest's ARP table needs one entry). Each client opens a connection,
//! sends keep-alive `GET`s one after another and checks every answer's
//! status and length (and body, if one is given), then closes.
//!
//! The clients are as simple as the job allows: every data segment is
//! acknowledged at once, only in-order data is taken, and a client that
//! hears nothing for a second sends its last segment again. With
//! `barrier`, every connection finishes its first exchange before any
//! goes on (so all are open at once), as in `load.rs`; the timed part is
//! the rest.
//!
//! slirp runs in QEMU's main thread, and at a few thousand requests a
//! second that thread is the bottleneck whatever the guest does; with
//! frames, the guest is.

use crate::load::Report;
use std::path::PathBuf;
use std::time::Duration;

#[cfg_attr(not(unix), allow(dead_code))]
pub struct Spec {
    pub socket: PathBuf,
    pub port: u16,
    pub conns: usize,
    pub requests: usize,
    pub path: String,
    pub body: Option<Vec<u8>>,
    /// Handshakes in flight at once.
    pub parallel: usize,
    pub barrier: bool,
    pub stall: Duration,
    pub deadline: Duration,
    /// Subscribe to `/events` instead of sending requests: once every
    /// connection has the stream's header, hold them all for `hold`, call
    /// the trigger (which makes the guest push `text`), and wait until
    /// every connection has the event.
    pub events: Option<Events>,
    /// Call the trigger once this many timed exchanges are done (to crash
    /// something under load).
    pub trigger_after: Option<usize>,
    /// Clients are numbered from this one (addresses and ports), so that a
    /// second run does not reuse the first one's connections.
    pub first: usize,
}

#[cfg_attr(not(unix), allow(dead_code))]
pub struct Events {
    pub hold: Duration,
    pub text: String,
}

impl Spec {
    pub fn http(socket: PathBuf, conns: usize, requests: usize, path: &str, body: Option<Vec<u8>>) -> Spec {
        Spec {
            socket,
            port: 80,
            conns,
            requests,
            path: path.into(),
            body,
            parallel: 256,
            barrier: true,
            stall: Duration::from_secs(10),
            deadline: Duration::from_secs(120),
            events: None,
            trigger_after: None,
            first: 0,
        }
    }

    /// `conns` connections subscribed to `/events` for `hold`, then one
    /// push of `text`.
    pub fn events(socket: PathBuf, conns: usize, hold: Duration, text: &str) -> Spec {
        Spec {
            requests: 1,
            barrier: false,
            deadline: hold + Duration::from_secs(180),
            events: Some(Events { hold, text: text.into() }),
            ..Spec::http(socket, conns, 1, "/events", None)
        }
    }
}

// QEMU's frames come over a Unix socket, so this needs a Unix host.
// Elsewhere the rest of xtask still builds, and a run reports why it
// cannot run.
#[cfg(unix)]
mod frames;
#[cfg(unix)]
pub use frames::{forget, run};

#[cfg(not(unix))]
pub fn forget(_socket: &std::path::Path) {}

#[cfg(not(unix))]
pub fn run(spec: &Spec, _trigger: &mut dyn FnMut()) -> Report {
    let mut report = Report { conns: spec.conns, ..Default::default() };
    report.failures.insert("raw frames need a Unix host (QEMU's stream netdev on a Unix socket)".into(), spec.conns);
    report
}
/// `cargo xtask rawload [--socket PATH] [--conns N] [--requests M]
/// [--http PATH] [--parallel K] [--no-barrier]` against a guest started
/// with `cargo xtask run --raw PATH --args demo=net`.
pub fn main(args: impl Iterator<Item = String>) -> i32 {
    let mut spec = Spec::http(crate::raw_socket(), 2000, 20, "/", None);
    let mut it = args;
    while let Some(a) = it.next() {
        let mut val = || it.next().unwrap_or_else(|| panic!("{a} needs a value"));
        match a.as_str() {
            "--socket" => spec.socket = val().into(),
            "--conns" => spec.conns = val().parse().expect("--conns N"),
            "--requests" => spec.requests = val().parse().expect("--requests M"),
            "--http" => spec.path = val(),
            "--parallel" => spec.parallel = val().parse().expect("--parallel K"),
            "--no-barrier" => spec.barrier = false,
            // Subscribe to /events and hold for SECS; the push is up to
            // you (type `push hello` in the guest's shell).
            "--events" => {
                let hold = Duration::from_secs(val().parse().expect("--events SECS"));
                spec = Spec::events(spec.socket.clone(), spec.conns, hold, "hello");
            }
            other => {
                eprintln!("unknown option {other}");
                return 2;
            }
        }
    }
    let r = run(&spec, &mut || {});
    print!("{}", r.lines());
    if r.completed == spec.conns {
        0
    } else {
        1
    }
}
