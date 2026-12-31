//! Proxies for capabilities on another Stage instance (networked
//! messages, step 3), and a client for the bridge that makes them.
//!
//! A bridge (`user/bridge`) owns one TCP link to a peer. Each capability
//! the peer sends it appears here as a proxy: a small forwarding actor in
//! the bridge's domain, like a [`caretaker`](crate::caretaker). A program
//! holds a capability to the proxy and uses it as it would the real
//! thing. The proxy forwards every request with `send_done` through a
//! capability to the bridge badged with its import, so the tag, the data
//! words, the transferred capabilities, the continuation and the payload
//! reach the bridge unchanged; the bridge sends them to the peer, and the
//! peer's answer comes back to the program's continuation.
//!
//! A proxy is made for each capability that arrives and is never shared.
//! When the last capability to it goes, the kernel's `#unreferenced`
//! makes it tell the bridge (`#dropped`, through its report capability)
//! and end; the bridge then tells the peer, which drops the real
//! capability. The bridge holds only a KILL capability to each proxy,
//! which does not count as a reference. When the link is lost it kills
//! every proxy, so sends to them fail with `Dead`.
//!
//! A proxy refuses buffer capabilities (`#error(BadCap)`): shared memory
//! cannot cross a network.

use abi::{kind, tag, CapSlot, Delivery, Error, Message, NO_CAP};
use protocols::bridge::{ProxyRequest, Request, Response, BARRIER};
use protocols::Code;

use crate::exec::call;

/// Badge of the capabilities programs get to a proxy.
pub const CLIENT: u64 = 1 << 63 | 1 << 40;

/// A proxy's state: the actor's state pointer points at one of these, in
/// the bridge's memory. Only the proxy writes it.
pub struct Proxy {
    /// To the bridge, badged with this proxy's import: messages to pass on.
    fwd: CapSlot,
    /// To the bridge, badged for reports: `#dropped`.
    ctl: CapSlot,
    set_up: bool,
}

impl Proxy {
    #[allow(clippy::new_without_default)]
    pub const fn new() -> Self {
        Proxy { fwd: NO_CAP, ctl: NO_CAP, set_up: false }
    }

    /// Handle one delivery: the proxy's whole behaviour.
    pub fn handle(&mut self, d: &Delivery) {
        if crate::unreferenced(d) {
            if self.set_up {
                let _ = crate::send(self.ctl, NO_CAP, &ProxyRequest::Dropped.encode().message);
            }
            crate::exit();
        }
        if d.kind != kind::REQUEST {
            return;
        }
        if d.badge == 0 && !self.set_up {
            if let Ok(Some(ProxyRequest::Take { fwd, ctl })) = ProxyRequest::decode(d, &[]) {
                self.fwd = CapSlot(fwd as u32);
                self.ctl = CapSlot(ctl as u32);
                self.set_up = true;
            }
            return;
        }
        if !self.set_up {
            return refuse(d, Error::Dead);
        }
        if d.cap_pages[0] != 0 || d.cap_pages[1] != 0 {
            return refuse(d, Error::BadCap);
        }
        // SAFETY: the payload belongs to this delivery.
        let e = crate::send_buf_done(self.fwd, d.reply, &crate::proxy::message(d), unsafe { d.payload() });
        // Only a failed send returns: the bridge is gone or full.
        refuse(d, e);
    }
}

/// Answer `d`'s continuation, if any, with `#error(e)`.
fn refuse(d: &Delivery, e: Error) {
    let _ = crate::respond(d.reply, Response::Error { code: Code::from_error(e) });
}

/// Define the handler entry of a proxy whose [`Proxy`] is the actor's
/// state. It does not end on `#unreferenced` before the proxy has told
/// its bridge.
#[macro_export]
macro_rules! bridge_proxy_entry {
    ($name:ident) => {
        #[no_mangle]
        pub extern "C" fn $name(state: usize, d: &'static $crate::abi::Delivery) -> ! {
            // SAFETY: the bridge passed the address of a `Proxy` that only
            // this actor uses.
            let p = unsafe { &mut *(state as *mut $crate::bridge::Proxy) };
            p.handle(d);
            $crate::done()
        }
    };
}

/// A bridge, through its control capability.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bridge(pub CapSlot);

impl Bridge {
    /// Wait until the link is up: the peer's name and its length.
    /// `Err(Dead)` if the link could not be made.
    pub async fn init(self) -> Result<([u8; 16], usize), Error> {
        let d = call(self.0, &Request::Init.encode().message).await?;
        match Response::decode(&d, &[]) {
            Ok(Response::Up { name0, name1 }) => Ok(crate::protocols::bridge::unpack_name([name0, name1])),
            _ => Err(Error::Dead),
        }
    }

    /// Why the link is lost, into `out`; waits until it is. Its length.
    pub async fn why(self, out: &mut [u8]) -> usize {
        match call(self.0, &Request::WaitLost.encode().message).await {
            Ok(d) => d.copy_payload(out),
            Err(_) => 0,
        }
    }

    /// A proxy for the peer's registry: a name server
    /// ([`nameserver::lookup`](crate::nameserver::lookup) works on it)
    /// that finds only what the peer publishes.
    pub async fn peer(self) -> Result<CapSlot, Error> {
        let d = call(self.0, &Request::Peer.encode().message).await?;
        match Response::decode(&d, &[]) {
            Ok(Response::Peer { registry }) => crate::keep(registry),
            _ => Err(Error::Dead),
        }
    }

    /// Rekey the live link in band; completes once fresh keys are in use.
    pub async fn rekey(self) -> Result<(), Error> {
        let d = call(self.0, &Request::Rekey.encode().message).await?;
        match Response::decode(&d, &[]) {
            Ok(Response::Ok {}) => Ok(()),
            _ => Err(Error::Dead),
        }
    }

    /// The link's counters, from this bridge or, through a registry
    /// proxy, from the peer's.
    pub async fn stats(target: CapSlot) -> Result<Stats, Error> {
        let d = call(target, &Request::Stats.encode().message).await?;
        match Response::decode(&d, &[]) {
            Ok(Response::Stats { exports, imports, questions, frames, refused }) => Ok(Stats {
                exports,
                imports,
                asked: questions >> 32,
                owed: questions & 0xffff_ffff,
                frames_in: frames >> 32,
                frames_out: frames & 0xffff_ffff,
                refused,
            }),
            _ => Err(Error::Dead),
        }
    }
}

/// Window of [`Push`]: flush after this many messages or about this many
/// bytes of `Deliver` frames (96 KiB, under the bridge's 128 KiB data
/// queue).
const PUSH_MESSAGES: usize = 512;
const PUSH_BYTES: usize = 96 * 1024;
/// Worst-case `Deliver` frame overhead over its payload.
const PUSH_OVERHEAD: usize = 80;

/// A credit-aware one-way sender for a capability across a link. Call
/// [`Push::send`] for each push; it sends a flow-control barrier through
/// the same proxy before the bridge's data queue could fill, so pushes are
/// not dropped by a full link. [`Push::flush`] sends a final barrier: all
/// earlier pushes have then been handed to the remote actor's mailbox (or
/// the link is gone). Works through a proxy (not a local capability).
pub struct Push {
    target: CapSlot,
    messages: usize,
    bytes: usize,
}

impl Push {
    pub const fn new(target: CapSlot) -> Self {
        Push { target, messages: 0, bytes: 0 }
    }

    /// Send `m` (with `payload`) as a one-way message, waiting first for
    /// local mailbox room and for an earlier window to reach the peer when
    /// needed.
    pub async fn send(&mut self, m: &Message, payload: &[u8]) -> Result<(), Error> {
        let bytes = payload.len() + PUSH_OVERHEAD;
        if self.messages > 0 && (self.messages >= PUSH_MESSAGES || self.bytes + bytes > PUSH_BYTES) {
            self.flush().await?;
        }
        crate::exec::send_when_ready(self.target, NO_CAP, m, payload).await?;
        self.messages += 1;
        self.bytes += bytes;
        Ok(())
    }

    /// Wait until every earlier push has reached the peer's bridge and
    /// been handed on, by asking the peer a barrier in the same stream.
    pub async fn flush(&mut self) -> Result<(), Error> {
        if self.messages == 0 {
            return Ok(());
        }
        let d = call(self.target, &Message::new(BARRIER)).await.map_err(|e| e.error())?;
        if d.tag != tag!("ok") {
            return Err(Error::BadCap);
        }
        self.messages = 0;
        self.bytes = 0;
        Ok(())
    }
}

/// A bridge's counters (`#linkstats`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stats {
    pub exports: u64,
    pub imports: u64,
    pub asked: u64,
    pub owed: u64,
    pub frames_in: u64,
    pub frames_out: u64,
    /// Requests refused because the link had no room (`#error(Full)`, or
    /// dropped if they had no continuation).
    pub refused: u64,
}
