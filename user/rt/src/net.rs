//! A program's client of the TCP/IP stack (`user/tcpip`), for programs
//! whose manifest lists `service("net")`.
//!
//! The root actor grants such a program a client capability to the
//! stack that may only `#connect` and `#ping` (tcpip's `PROGRAM_BADGE`),
//! and a capability to the program itself (badge
//! `protocols::program::SERVICE_EVENTS`) for its connections' events;
//! [`Caps::net`](crate::program::Caps::net) puts them together as a
//! [`Net`].
//!
//! * [`Net::ping`] asks for one ICMP echo.
//! * [`Net::connect`] opens a TCP connection from an ephemeral port and
//!   answers with a [`Conn`] once the handshake is done. Its events
//!   (`#data`, `#sent`, `#closed`, each with the connection's badge) go
//!   to the program's handler; an [`Inbox`] keeps them for a task. The
//!   stack lets a program have 16 connections open at once.
//! * [`Conn::write`] queues bytes (`Full` past 16 KiB waiting: wait for
//!   [`Inbox::sent`]), [`Conn::close`] sends FIN.
//!
//! Flow control is the stack's credit (`docs/subsystems/network.md`): the
//! stack sends a connection's bytes only while the program has room for
//! them (4 KiB, [`WINDOW`]), and [`Inbox::read`] gives the room back; it
//! sends 32 events before it waits for event credit, which
//! [`Inbox::take`] gives back for each event it keeps. So the program's
//! mailbox never fills and no byte is dropped.
//!
//! A connection the program does not close is reset when the program
//! dies: the stack's next event to it fails, and the stack sends RST.
//!
//! A program whose manifest lists `listen(PORT)` gets a [`Listener`]
//! (`Caps::listener`): [`Listener::listen`] starts listening on that port
//! with some credit, each connection arrives as an `#accepted` that
//! [`accepted`] turns into a [`Conn`], and [`Listener::credit`] gives the
//! credit back. [`Conn::route`] sends one connection's events to another
//! actor (one per connection, as `amqpd` does); [`event_of`] reads them
//! there, whatever badge that actor's capability carries.
//!
//! ```ignore
//! static mut INBOX: Inbox<{ rt::net::WINDOW }> = Inbox::new();
//! // In the handler:
//! if inbox().take(d) { exec().notify(DATA); return; }
//! // In a task:
//! let conn = net.connect(ip, port).await?;
//! inbox().attach(conn);
//! conn.write(b"hello\n").await?;
//! while !inbox().closed() || inbox().pending() > 0 {
//!     if inbox().pending() == 0 { rt::exec::notified(DATA).await; continue; }
//!     let n = inbox().read(&mut buf);
//!     ...
//! }
//! ```

use abi::{tag, CapSlot, Delivery, Error, Message, NO_CAP, PAYLOAD_MAX};

use crate::program::SERVICE_EVENTS;
use protocols::program::LISTEN_EVENTS;

/// The receive window the stack gives each connection: bytes it delivers
/// before [`Inbox::read`] makes room.
pub const WINDOW: usize = 4096;

/// An IPv4 address, shown as `a.b.c.d`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ip(pub u32);

impl core::fmt::Display for Ip {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        let b = self.0.to_be_bytes();
        write!(f, "{}.{}.{}.{}", b[0], b[1], b[2], b[3])
    }
}

/// `a.b.c.d` as an address.
pub fn parse_ip(s: &str) -> Option<u32> {
    let mut ip = 0u32;
    let mut parts = 0;
    for p in s.split('.') {
        ip = ip << 8 | p.parse::<u8>().ok()? as u32;
        parts += 1;
    }
    (parts == 4).then_some(ip)
}

/// The network, as a program gets it (manifest `service("net")`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Net {
    /// The stack, through a capability that may `#connect` and `#ping`.
    pub stack: CapSlot,
    /// The program itself (SEND and GRANT), where connections' events go.
    pub events: CapSlot,
}

impl Net {
    /// One ICMP echo to `ip`: the round trip in microseconds, or `None`
    /// if no answer came within a second. `Full` while another ping waits.
    pub async fn ping(&self, ip: u32) -> Result<Option<u64>, Error> {
        let d = crate::exec::call(self.stack, &Message::with(tag!("ping"), [ip as u64])).await?;
        Ok((d.tag == tag!("pong")).then_some(d.data[1]))
    }

    /// Open a TCP connection to `ip:port`; it is ready to use when this
    /// answers. `Dead` after a reset or five unanswered SYNs (31 s),
    /// `Full` when the stack or this program has as many as it may.
    pub async fn connect(&self, ip: u32, port: u16) -> Result<Conn, Error> {
        let mut m = Message::with(tag!("connect"), [ip as u64, port as u64]);
        m.caps[0] = self.events;
        let d = crate::exec::call(self.stack, &m).await?;
        if d.tag != tag!("ok") || d.caps[0] == NO_CAP {
            return Err(Error::BadCap);
        }
        let cap = crate::keep(d.caps[0])?;
        Ok(Conn { cap, badge: d.data[3], ip: d.data[1] as u32, port: d.data[2] as u16 })
    }
}

/// The stack, as a program whose manifest lists `listen(PORT)` gets it:
/// it may listen on `port` (and connect and ping, like [`Net`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Listener {
    pub port: u16,
    /// The stack, through a capability that may listen on `port` only.
    pub stack: CapSlot,
    /// The program itself (SEND and GRANT, badge `LISTEN_EVENTS`), the
    /// listener the stack keeps.
    pub events: CapSlot,
}

impl Listener {
    /// Listen on the port. The stack sends `#accepted` and the events of
    /// connections not yet routed elsewhere, using one message of
    /// `credit` each (0: no limit), which [`credit`](Self::credit) gives
    /// back. `Full` if another program listens there.
    pub async fn listen(&self, credit: u64) -> Result<(), Error> {
        let mut m = Message::with(tag!("listen"), [self.port as u64, credit]);
        m.caps[0] = self.events;
        crate::exec::call(self.stack, &m).await?;
        Ok(())
    }

    /// Give `n` messages of credit back.
    pub fn credit(&self, n: u64) {
        let _ = crate::send(self.stack, NO_CAP, &Message::with(tag!("credit"), [self.port as u64, n]));
    }
}

/// If `d` is the stack's `#accepted` for a [`Listener`]: the new
/// connection (its capability kept), or why it could not be kept.
pub fn accepted(d: &Delivery) -> Option<Result<Conn, Error>> {
    if d.badge != LISTEN_EVENTS || d.tag != tag!("accepted") || d.caps[0] == NO_CAP {
        return None;
    }
    Some(crate::keep(d.caps[0]).map(|cap| Conn { cap, badge: d.data[3], ip: d.data[1] as u32, port: d.data[2] as u16 }))
}

/// An open connection: its capability (each request through it names the
/// connection) and the badge its events carry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Conn {
    pub cap: CapSlot,
    pub badge: u64,
    /// The peer.
    pub ip: u32,
    pub port: u16,
}

impl Conn {
    /// Queue `data` for sending, a payload at a time. `Full` if more than
    /// 16 KiB would wait to be sent or acknowledged; `Dead` once the
    /// connection is closed.
    pub async fn write(self, data: &[u8]) -> Result<(), Error> {
        for part in data.chunks(PAYLOAD_MAX) {
            crate::exec::call_buf(self.cap, &Message::new(tag!("write")), part).await?;
        }
        Ok(())
    }

    /// Send this connection's events (`#data`, `#sent`, `#closed`) to
    /// `holder` from now on, with 32 messages of credit of their own,
    /// which the holder gives back with [`event_credit`](Self::event_credit).
    pub async fn route(self, holder: CapSlot) -> Result<(), Error> {
        let mut m = Message::new(tag!("route"));
        m.caps[0] = holder;
        crate::exec::call(self.cap, &m).await?;
        Ok(())
    }

    /// Give `n` messages of event credit back (for a routed connection;
    /// [`Inbox::take`] does this itself).
    pub fn event_credit(self, n: u64) {
        let _ = crate::send(self.cap, NO_CAP, &Message::with(tag!("credit"), [0, n]));
    }

    /// The program has dealt with `n` more received bytes: the stack may
    /// send as many more ([`Inbox::read`] does this itself).
    pub fn consumed(self, n: u64) {
        let _ = crate::send(self.cap, NO_CAP, &Message::with(tag!("read"), [n]));
    }

    /// Send FIN once everything written is sent. The peer's bytes still
    /// arrive until it closes too.
    pub fn close(self) -> Result<(), Error> {
        crate::send(self.cap, NO_CAP, &Message::new(tag!("close"))).map(drop)
    }

    /// Let go of the capability, after [`close`](Self::close). (The
    /// events still come to the program until the connection ends.)
    pub fn release(self) {
        let _ = crate::drop_cap(self.cap);
    }
}

/// One connection's event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event<'a> {
    /// Bytes received, in order.
    Data(&'a [u8]),
    /// The peer acknowledged this many more of the bytes written.
    Sent(u64),
    /// The peer finished sending, or the connection is gone.
    Closed,
}

/// The connection event `d` is, with the badge of its connection; `None`
/// for any other delivery.
pub fn event(d: &Delivery) -> Option<(u64, Event<'_>)> {
    if d.badge != SERVICE_EVENTS {
        return None;
    }
    event_of(d)
}

/// The connection event `d` is, whatever its badge (for an actor that a
/// connection was routed to, which knows its own badges), with the badge
/// of its connection.
pub fn event_of(d: &Delivery) -> Option<(u64, Event<'_>)> {
    let e = match d.tag {
        // SAFETY: the payload belongs to this delivery.
        t if t == tag!("data") => Event::Data(unsafe { d.payload() }),
        t if t == tag!("sent") => Event::Sent(d.data[1]),
        t if t == tag!("closed") => Event::Closed,
        _ => return None,
    };
    Some((d.data[2], e))
}

/// Where one connection's events wait for a task: up to `N` bytes
/// received (make it at least [`WINDOW`]), bytes acknowledged, and
/// whether the peer has closed.
pub struct Inbox<const N: usize> {
    conn: Option<Conn>,
    buf: [u8; N],
    len: usize,
    sent: u64,
    closed: bool,
    /// Bytes that did not fit (none while `N >= WINDOW`).
    pub lost: u64,
}

impl<const N: usize> Inbox<N> {
    #[allow(clippy::new_without_default)]
    pub const fn new() -> Inbox<N> {
        Inbox { conn: None, buf: [0; N], len: 0, sent: 0, closed: false, lost: 0 }
    }

    /// Take the events of `conn` from now on (and forget any earlier
    /// connection's).
    pub fn attach(&mut self, conn: Conn) {
        *self = Inbox { conn: Some(conn), ..Inbox::new() };
    }

    /// In the handler: keep `d` if it is an event of this inbox's
    /// connection, and give its event credit back. True if it was one
    /// (wake the task that reads the inbox then).
    pub fn take(&mut self, d: &Delivery) -> bool {
        let Some(c) = self.conn else { return false };
        let Some((badge, e)) = event(d) else { return false };
        if badge != c.badge {
            return false;
        }
        match e {
            Event::Data(b) => {
                let n = b.len().min(N - self.len);
                self.buf[self.len..self.len + n].copy_from_slice(&b[..n]);
                self.len += n;
                self.lost += (b.len() - n) as u64;
            }
            Event::Sent(n) => self.sent += n,
            Event::Closed => self.closed = true,
        }
        // One message of event credit back.
        let _ = crate::send(c.cap, NO_CAP, &Message::with(tag!("credit"), [0, 1]));
        true
    }

    /// Bytes waiting to be read.
    pub fn pending(&self) -> usize {
        self.len
    }

    /// Copy waiting bytes into `out` and give the stack room for as many
    /// more; how many were copied.
    pub fn read(&mut self, out: &mut [u8]) -> usize {
        let n = out.len().min(self.len);
        out[..n].copy_from_slice(&self.buf[..n]);
        self.buf.copy_within(n..self.len, 0);
        self.len -= n;
        if let (Some(c), true) = (self.conn, n > 0) {
            let _ = crate::send(c.cap, NO_CAP, &Message::with(tag!("read"), [n as u64]));
        }
        n
    }

    /// Bytes acknowledged since the last call.
    pub fn sent(&mut self) -> u64 {
        core::mem::take(&mut self.sent)
    }

    /// Whether the peer has closed (bytes may still wait to be read).
    pub fn closed(&self) -> bool {
        self.closed
    }
}
