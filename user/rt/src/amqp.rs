//! A program's client of the AMQP broker (`user/amqpd`), for programs
//! whose manifest lists `service("amqp")`.
//!
//! When root starts such a program it asks the running `amqpd` for a
//! session; the program gets a SEND-only capability to that session and
//! a capability to itself (badge `protocols::program::SERVICE_EVENTS`)
//! that the session sends its events through.
//! [`Caps::amqp`](crate::program::Caps::amqp) puts them together as an
//! [`Amqp`]. If `amqpd` is not running, root does not start the program
//! (`root: run NAME: service amqp not running`).
//!
//! A session is one channel of the broker:
//!
//! * [`Amqp::declare_queue`], [`Amqp::declare_exchange`], [`Amqp::bind`]
//!   and the others ask the broker and answer with its result (an AMQP
//!   reply code in [`AmqpError::Refused`]);
//! * [`Amqp::publish`] sends a message of up to 64 KiB, in 2 KiB pieces,
//!   and answers once the broker has it (every publish is confirmed);
//! * [`Amqp::consume`] starts a consumer: its messages come as events,
//!   which an [`Inbox`] keeps until a task takes them with
//!   [`Inbox::next`]; [`Amqp::ack`] acknowledges them;
//! * [`Amqp::get`] takes one message from a queue; its body comes to the
//!   inbox like a delivery, for consumer [`GET`].
//!
//! Flow control: the session sends at most `EVENT_CREDIT` (32) events
//! (one per 2 KiB of a message) before the inbox gives credit back, which
//! it does as [`Inbox::next`] takes messages out. An inbox of
//! [`INBOX`] bytes holds whatever can be in flight; the broker holds the
//! rest, and each consumer's prefetch limits the unacknowledged messages.
//!
//! ```ignore
//! static mut INBOX: Inbox<{ rt::amqp::INBOX }> = Inbox::new();
//! // In the handler:
//! if inbox().take(d) { exec().notify(NEWS); return; }
//! // In a task:
//! let amqp = caps().amqp().unwrap();
//! inbox().attach(&amqp);
//! amqp.declare_queue(b"jobs", 0).await?;
//! amqp.consume(b"jobs", 16, false).await?;
//! loop {
//!     match inbox().next(&mut buf) {
//!         Some(m) => { ...; amqp.ack(m.tag, false); }
//!         None => rt::exec::notified(NEWS).await,
//!     }
//! }
//! ```

use abi::{CapSlot, Delivery, NO_CAP, PAYLOAD_MAX};

use crate::exec::{ask_buf, CallError, Reply};
use crate::program::SERVICE_EVENTS;
pub use protocols::amqp::{Event, EXCHANGE_DURABLE, EXCHANGE_PASSIVE, GET, QUEUE_AUTO_DELETE, QUEUE_DURABLE, QUEUE_EXCLUSIVE, QUEUE_PASSIVE};
use protocols::amqp::{pack, Answer, Session, EVENT_CREDIT, FULL};

/// The largest message body.
pub const MAX_BODY: usize = 64 * 1024;
/// An inbox size that holds every event the session may send before it
/// waits for credit.
pub const INBOX: usize = MAX_BODY + EVENT_CREDIT as usize * HEADER;

/// Why a request failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AmqpError {
    /// The broker refused with this AMQP reply code (404 for a queue that
    /// does not exist, ...).
    Refused(u16),
    /// The broker's store has no room now: try again later.
    Full,
    /// The session or the broker is gone (or the request could not be
    /// sent).
    Gone,
}

/// The session (manifest `service("amqp")`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Amqp {
    /// The session, through a SEND-only capability.
    pub session: CapSlot,
    /// The program itself (SEND and GRANT), where the session's events go.
    pub events: CapSlot,
}

/// What [`Amqp::publish`] did with a message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Published {
    /// Queues that took it.
    pub queues: u64,
    /// A `mandatory` message no queue took (it is gone).
    pub returned: bool,
}

/// What [`Amqp::get`] took (its body arrives in the inbox).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Got {
    pub tag: u64,
    pub length: u64,
    pub redelivered: bool,
    /// Messages left in the queue.
    pub remaining: u64,
}

fn names<'a>(buf: &'a mut [u8; 3 * 256], parts: &[&[u8]]) -> Result<&'a [u8], AmqpError> {
    let n = pack(buf, parts).ok_or(AmqpError::Refused(amqp_code::SYNTAX_ERROR))?;
    Ok(&buf[..n])
}

mod amqp_code {
    pub const SYNTAX_ERROR: u16 = 502;
}

impl Amqp {
    /// Ask the session; the answer's words (all `u64::MAX` for `Empty`).
    async fn ask(&self, r: Session<'_>) -> Result<[u64; 4], AmqpError> {
        let asked = {
            let w = r.encode();
            ask_buf(self.session, &w.message, w.payload).map_err(|_| AmqpError::Gone)?
        };
        answer(&asked.await)
    }

    /// Declare queue `name` (`QUEUE_*` flags): its messages and consumers.
    pub async fn declare_queue(&self, name: &[u8], flags: u64) -> Result<(u64, u64), AmqpError> {
        let mut b = [0u8; 3 * 256];
        let r = self.ask(Session::DeclareQueue { flags, names: names(&mut b, &[name])? }).await?;
        Ok((r[0], r[1]))
    }

    /// Declare exchange `name` of `kind` (`direct`, `fanout`, `topic`).
    pub async fn declare_exchange(&self, name: &[u8], kind: &[u8], passive: bool) -> Result<(), AmqpError> {
        self.declare_exchange_durable(name, kind, passive, false).await
    }

    /// [`declare_exchange`](Self::declare_exchange), durable or not:
    /// a durable exchange survives a broker restart.
    pub async fn declare_exchange_durable(&self, name: &[u8], kind: &[u8], passive: bool, durable: bool) -> Result<(), AmqpError> {
        let mut b = [0u8; 3 * 256];
        let flags = if passive { EXCHANGE_PASSIVE } else { 0 } | if durable { EXCHANGE_DURABLE } else { 0 };
        self.ask(Session::DeclareExchange { passive: flags, names: names(&mut b, &[name, kind])? }).await.map(drop)
    }

    pub async fn delete_exchange(&self, name: &[u8], if_unused: bool) -> Result<(), AmqpError> {
        let mut b = [0u8; 3 * 256];
        self.ask(Session::DeleteExchange { if_unused: if_unused as u64, names: names(&mut b, &[name])? }).await.map(drop)
    }

    /// Delete queue `name`: how many messages went with it.
    pub async fn delete_queue(&self, name: &[u8]) -> Result<u64, AmqpError> {
        let mut b = [0u8; 3 * 256];
        self.ask(Session::DeleteQueue { flags: 0, names: names(&mut b, &[name])? }).await.map(|r| r[0])
    }

    /// Empty queue `name`: how many messages went.
    pub async fn purge(&self, name: &[u8]) -> Result<u64, AmqpError> {
        let mut b = [0u8; 3 * 256];
        self.ask(Session::Purge { names: names(&mut b, &[name])? }).await.map(|r| r[0])
    }

    pub async fn bind(&self, queue: &[u8], exchange: &[u8], key: &[u8]) -> Result<(), AmqpError> {
        let mut b = [0u8; 3 * 256];
        self.ask(Session::Bind { names: names(&mut b, &[queue, exchange, key])? }).await.map(drop)
    }

    pub async fn unbind(&self, queue: &[u8], exchange: &[u8], key: &[u8]) -> Result<(), AmqpError> {
        let mut b = [0u8; 3 * 256];
        self.ask(Session::Unbind { names: names(&mut b, &[queue, exchange, key])? }).await.map(drop)
    }

    /// Publish `body` (at most [`MAX_BODY`] bytes) to `exchange` (empty:
    /// the default exchange, where `key` names the queue) with routing
    /// key `key`. Answers once the broker has it.
    pub async fn publish(&self, exchange: &[u8], key: &[u8], body: &[u8], mandatory: bool) -> Result<Published, AmqpError> {
        self.publish_mode(exchange, key, body, mandatory, false).await
    }

    /// [`publish`](Self::publish), with `persistent` (delivery mode 2):
    /// a persistent message in a durable queue survives a broker restart
    /// (and its answer waits until it is committed).
    pub async fn publish_persistent(&self, exchange: &[u8], key: &[u8], body: &[u8], mandatory: bool) -> Result<Published, AmqpError> {
        self.publish_mode(exchange, key, body, mandatory, true).await
    }

    async fn publish_mode(&self, exchange: &[u8], key: &[u8], body: &[u8], mandatory: bool, persistent: bool) -> Result<Published, AmqpError> {
        let asked = {
            let mut b = [0u8; 3 * 256];
            let flags = mandatory as u64 | (persistent as u64) << 1;
            let w = Session::Publish { length: body.len() as u64, mandatory: flags, names: names(&mut b, &[exchange, key])? }.encode();
            let asked = ask_buf(self.session, &w.message, w.payload).map_err(|_| AmqpError::Gone)?;
            // The body follows, in order, behind the ask.
            for piece in body.chunks(PAYLOAD_MAX) {
                let w = Session::Body { data: piece }.encode();
                // The session reads as fast as we send; if its mailbox is
                // full, the kernel says when it has room.
                crate::exec::send_when_ready(self.session, NO_CAP, &w.message, w.payload).await.map_err(|_| AmqpError::Gone)?;
            }
            asked
        };
        match answer(&asked.await)? {
            [u64::MAX, ..] => Err(AmqpError::Gone),
            [a, b, ..] => Ok(Published { queues: a, returned: b != 0 }),
        }
    }

    /// Consume from queue `name` with at most `prefetch` messages
    /// unacknowledged (0: the broker's default, 256); `no_ack`: the
    /// session acknowledges each message once it has sent it. The
    /// consumer's number, as [`Message::consumer`] carries it.
    pub async fn consume(&self, queue: &[u8], prefetch: u64, no_ack: bool) -> Result<u64, AmqpError> {
        let mut b = [0u8; 3 * 256];
        self.ask(Session::Consume { prefetch, no_ack: no_ack as u64, names: names(&mut b, &[queue])? }).await.map(|r| r[0])
    }

    /// Stop consumer `consumer`; true if there was one.
    pub async fn cancel(&self, consumer: u64) -> Result<bool, AmqpError> {
        self.ask(Session::Cancel { consumer }).await.map(|r| r[0] != u64::MAX)
    }

    /// Take one message from queue `name`, or `None` if it is empty. Its
    /// body arrives in the inbox as a message for consumer [`GET`] with
    /// this tag; acknowledge it like a delivery.
    pub async fn get(&self, queue: &[u8]) -> Result<Option<Got>, AmqpError> {
        let mut b = [0u8; 3 * 256];
        let r = self.ask(Session::Get { names: names(&mut b, &[queue])? }).await?;
        if r == [u64::MAX; 4] {
            return Ok(None);
        }
        Ok(Some(Got { tag: r[0], length: r[1], redelivered: r[2] != 0, remaining: r[3] }))
    }

    /// Acknowledge message `tag` (and every earlier one if `multiple`).
    pub fn ack(&self, tag: u64, multiple: bool) {
        let w = Session::Ack { tag, multiple: multiple as u64 }.encode();
        let _ = crate::send(self.session, NO_CAP, &w.message);
    }

    /// Refuse message `tag`: back to its queue if `requeue`, else gone.
    pub fn nack(&self, tag: u64, multiple: bool, requeue: bool) {
        let w = Session::Nack { tag, multiple: multiple as u64, requeue: requeue as u64 }.encode();
        let _ = crate::send(self.session, NO_CAP, &w.message);
    }

    /// End the session: unacknowledged messages go back to their queues.
    pub async fn bye(&self) -> Result<(), AmqpError> {
        self.ask(Session::Bye {}).await.map(drop)
    }
}

/// The session's answer: its words (all `u64::MAX` for `Empty`).
fn answer(d: &Reply) -> Result<[u64; 4], AmqpError> {
    if d.broken().is_some() {
        return Err(AmqpError::Gone);
    }
    d.with_payload(|p| match Answer::decode(d, p) {
        Ok(Answer::Ok { a, b, c, d, .. }) => Ok([a, b, c, d]),
        Ok(Answer::Refused { code }) if code == FULL => Err(AmqpError::Full),
        Ok(Answer::Refused { code }) => Err(AmqpError::Refused(code as u16)),
        Ok(Answer::Empty {}) => Ok([u64::MAX; 4]),
        Err(_) => Err(AmqpError::Gone),
    })
}

impl From<CallError> for AmqpError {
    fn from(_: CallError) -> AmqpError {
        AmqpError::Gone
    }
}

/// A message an [`Inbox`] holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Msg {
    /// The consumer it came for, or [`GET`].
    pub consumer: u64,
    /// Its delivery tag, for [`Amqp::ack`].
    pub tag: u64,
    pub length: usize,
    pub redelivered: bool,
}

/// Bytes an inbox keeps besides each message's body.
const HEADER: usize = 32;

/// Where a session's events wait for a task: whole messages, up to `N`
/// bytes of them and their headers (make it [`INBOX`]).
pub struct Inbox<const N: usize> {
    session: CapSlot,
    buf: [u8; N],
    /// Bytes used, and where the message being filled begins.
    len: usize,
    filling: Option<usize>,
    /// Events taken whose credit is not given back yet.
    owed: u64,
    /// A consumer the broker cancelled, or `u64::MAX`.
    cancelled: u64,
    ended: bool,
    /// Bytes that did not fit (none while `N >= INBOX`).
    pub lost: u64,
}

impl<const N: usize> Inbox<N> {
    #[allow(clippy::new_without_default)]
    pub const fn new() -> Inbox<N> {
        Inbox { session: NO_CAP, buf: [0; N], len: 0, filling: None, owed: 0, cancelled: u64::MAX, ended: false, lost: 0 }
    }

    /// Take the events of `amqp`'s session from now on.
    pub fn attach(&mut self, amqp: &Amqp) {
        self.session = amqp.session;
    }

    fn header(&self, at: usize) -> (Msg, usize, usize) {
        let w = |i: usize| u64::from_le_bytes(self.buf[at + i * 8..at + i * 8 + 8].try_into().unwrap());
        let (consumer, tag, len, x) = (w(0), w(1), w(2), w(3));
        // `x`: received bytes, events, redelivered.
        let got = (x & 0xffff_ffff) as usize;
        let events = (x >> 32 & 0xffff) as usize;
        (Msg { consumer, tag, length: len as usize, redelivered: x >> 48 != 0 }, got, events)
    }

    fn set_header(&mut self, at: usize, m: &Msg, got: usize, events: usize) {
        let x = got as u64 | (events as u64) << 32 | (m.redelivered as u64) << 48;
        for (i, v) in [m.consumer, m.tag, m.length as u64, x].into_iter().enumerate() {
            self.buf[at + i * 8..at + i * 8 + 8].copy_from_slice(&v.to_le_bytes());
        }
    }

    /// Add `body` to the message at `at`.
    fn fill(&mut self, at: usize, body: &[u8]) {
        let (m, got, events) = self.header(at);
        let n = body.len().min(m.length - got);
        let end = at + HEADER + got;
        if end + n <= N {
            self.buf[end..end + n].copy_from_slice(&body[..n]);
        } else {
            self.lost += n as u64;
        }
        self.set_header(at, &m, got + n, events + 1);
        if got + n >= m.length {
            self.filling = None;
        }
    }

    /// In the handler: keep `d` if it is an event of the session. True if
    /// it was one (wake the task that reads the inbox then).
    pub fn take(&mut self, d: &Delivery) -> bool {
        if d.badge != SERVICE_EVENTS || self.session == NO_CAP {
            return false;
        }
        // SAFETY: the payload belongs to this delivery; it is copied now.
        let payload = unsafe { d.payload() };
        let Ok(Some(e)) = Event::decode(d, payload) else { return false };
        match e {
            Event::Delivery { consumer, tag, length, redelivered, body } => {
                let length = length as usize;
                if self.len + HEADER + length > N {
                    // Should not happen with `N >= INBOX`.
                    self.lost += length as u64;
                    self.credit(1);
                    return true;
                }
                let at = self.len;
                let m = Msg { consumer, tag, length, redelivered: redelivered != 0 };
                self.set_header(at, &m, 0, 0);
                self.len += HEADER + length;
                self.filling = Some(at);
                self.fill(at, body);
            }
            Event::Part { tag, body } => match self.filling {
                Some(at) if self.header(at).0.tag == tag => self.fill(at, body),
                _ => {
                    self.lost += body.len() as u64;
                    self.credit(1);
                }
            },
            Event::Cancelled { consumer } => {
                self.cancelled = consumer;
                self.credit(1);
            }
            Event::Ended { .. } => {
                self.ended = true;
            }
        }
        true
    }

    fn credit(&mut self, n: u64) {
        self.owed += n;
        // In batches, and all of it once no whole message waits (the one
        // being filled may need it all).
        if self.owed >= EVENT_CREDIT / 4 || (!self.ready() && self.owed > 0) {
            let w = Session::Credit { n: self.owed }.encode();
            let _ = crate::send(self.session, NO_CAP, &w.message);
            self.owed = 0;
        }
    }

    /// Whether a whole message waits.
    pub fn ready(&self) -> bool {
        self.len > 0 && self.filling != Some(0)
    }

    /// Take the oldest whole message: its first `out.len()` bytes go to
    /// `out` (the rest are dropped).
    pub fn next(&mut self, out: &mut [u8]) -> Option<Msg> {
        if !self.ready() {
            return None;
        }
        let (m, _, events) = self.header(0);
        let n = m.length.min(out.len()).min(N - HEADER);
        out[..n].copy_from_slice(&self.buf[HEADER..HEADER + n]);
        let size = (HEADER + m.length).min(self.len);
        self.buf.copy_within(size..self.len, 0);
        self.len -= size;
        if let Some(at) = self.filling {
            self.filling = Some(at - size);
        }
        self.credit(events as u64);
        Some(m)
    }

    /// The consumer the broker cancelled (its queue was deleted), once.
    pub fn cancelled(&mut self) -> Option<u64> {
        let c = core::mem::replace(&mut self.cancelled, u64::MAX);
        (c != u64::MAX).then_some(c)
    }

    /// Whether the session ended (the broker went away).
    pub fn ended(&self) -> bool {
        self.ended
    }
}

/// An `Amqp` from the service capability and the events one.
pub(crate) fn of(session: CapSlot, events: CapSlot) -> Option<Amqp> {
    (session != NO_CAP && events != NO_CAP).then_some(Amqp { session, events })
}
