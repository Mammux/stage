//! Session actors (members 17 to 32): the broker for Stage programs
//! (manifest `service("amqp")`, `rt::amqp`, `protocols::amqp::Session`).
//!
//! Root asks the main actor for a session when it starts such a program;
//! the main actor picks a free session actor, sends it `#open` with a
//! capability to the program (for events) and hands root a SEND-only
//! capability to the session, badged for this program. A session is one
//! channel (1) of the broker under the session's own owner number.
//!
//! What it does is what a connection actor does, without AMQP frames:
//!
//! * a program's asks go to the broker and the answers back (the broker
//!   answers declare, bind and the like straight to the program);
//! * `#publish` begins a message in the store, the `#body` pieces that
//!   follow fill it, and the broker gets its handle;
//! * deliveries become `#delivery` events with the first 2 KiB and
//!   `#part` events with the rest, copied out of the store; at most
//!   `EVENT_CREDIT` events go before the program gives credit back.
//!
//! The session ends when the program says `#bye`, when it dies (the main
//! actor watches it and sends `#end`), or when an event finds it gone; it
//! then says `#bye` to the broker, which puts unacknowledged messages
//! back, and answers the main actor's `#open`.

use core::mem::MaybeUninit;
use core::ptr::addr_of_mut;

use amqp::store::{Handle, MessageWriter, StoreError};
use rt::abi::{kind, tag, CapSlot, Delivery, Error, Message, NO_CAP, PAYLOAD_MAX, REPLY_NEW};
use rt::protocols::amqp::{pack, unpack, Answer, Event, FromBroker, Request, Session, EVENT_CREDIT, FULL, GET, NONE, WINDOW};

use crate::{CHUNKS, FROM_BROKER, MAX_BODY, STORE};

/// Session actors: the most programs at once.
pub const SESSIONS: usize = 16;
/// The broker channel a session uses.
const CHANNEL: u64 = 1;
/// Deliveries waiting for event credit: the broker's window and some.
const PENDING: usize = WINDOW as usize + 16;
/// Acknowledgements waiting to go to the broker.
const ACKS: usize = 2 * PENDING;
/// Consumers a session may have.
const CONSUMERS: usize = 16;
/// `#written` goes to the broker every this many deliveries (and when
/// nothing is left to send).
const WRITTEN_BATCH: u64 = 16;
/// Events sent per handler run.
const BUDGET: usize = 64;

/// The main actor's `#open`.
const OPEN: u64 = tag!("open");
/// A consumer slot whose `consume` is in flight.
const ASKED: u64 = u64::MAX - 1;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Idle,
    Running,
    /// Saying `#bye` to the broker.
    Ending,
}

/// What a broker ask in flight was for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Asked {
    /// The broker answers the program directly: nothing to do.
    Relay,
    Consume { slot: usize },
    Cancel,
    Publish { handle: Handle, mandatory: bool },
    Get,
    Bye,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Deliver,
    Get,
    Cancelled,
}

/// An event to send.
#[derive(Clone, Copy)]
struct Pend {
    kind: Kind,
    consumer: u64,
    tag: u64,
    handle: Handle,
    redelivered: bool,
    no_ack: bool,
}

const PEND: Pend = Pend { kind: Kind::Cancelled, consumer: 0, tag: 0, handle: Handle(0), redelivered: false, no_ack: false };

/// A message whose events are being sent: the next body offset.
#[derive(Clone, Copy)]
struct Sending {
    pend: Pend,
    offset: usize,
    len: usize,
}

/// An acknowledgement on its way to the broker: `ACK_*` flags.
const ACK_MULTIPLE: u8 = 1;
const ACK_NACK: u8 = 2;
const ACK_REQUEUE: u8 = 4;

struct Sess {
    phase: Phase,
    /// The badge of the program's capability to us (its requests).
    badge: u64,
    /// The program's capability to itself, for events (SEND, GRANT).
    events: CapSlot,
    /// The main actor's `#open`, answered when the session ends.
    open: CapSlot,
    broker: CapSlot,
    /// The program's ask being answered, and our broker ask in flight.
    client: CapSlot,
    wait: Option<(u64, Asked)>,
    /// The badge of the `open_channel` ask: the program's requests go to
    /// the broker behind it, so they need not wait.
    opening: u64,
    /// A broker ask its full mailbox refused, sent again on `#writable`.
    held: Option<(Message, [u8; 3 * 256], usize, Asked)>,
    broker_full: bool,
    events_full: bool,
    /// The message being published, and body bytes to skip (of one the
    /// store had no room for).
    writer: Option<MessageWriter<'static, CHUNKS>>,
    mandatory: bool,
    skip: usize,
    /// The answer to a publish refused: sent once its body is skipped (the
    /// program sends it all before it waits for the answer).
    refusal: u64,
    /// Each consumer (`NONE`: a free slot, `ASKED`: being asked for) and
    /// whether it acknowledges itself (`no_ack`). Slot `i` has tag
    /// `stage-i`.
    consumers: [(u64, bool); CONSUMERS],
    pend: [Pend; PENDING],
    head: usize,
    len: usize,
    sending: Option<Sending>,
    /// Events the program has room for.
    credit: u64,
    /// Deliveries sent (or dropped) not yet told to the broker.
    written: u64,
    acks: [(u64, u8); ACKS],
    alen: usize,
}

static mut STATE: MaybeUninit<[Sess; SESSIONS]> = MaybeUninit::zeroed();
static mut READY: [bool; SESSIONS] = [false; SESSIONS];

fn me(k: usize) -> &'static mut Sess {
    // SAFETY: session actor `k` alone touches entry `k`, one delivery at a
    // time. Before the first use, every field whose zero bytes are not a
    // value is written in place (the rest are integers, bools and arrays
    // of them).
    unsafe {
        let s: *mut Sess = (*addr_of_mut!(STATE)).as_mut_ptr().cast::<Sess>().add(k);
        let ready = &mut (*addr_of_mut!(READY))[k];
        if !*ready {
            *ready = true;
            addr_of_mut!((*s).phase).write(Phase::Idle);
            addr_of_mut!((*s).wait).write(None);
            addr_of_mut!((*s).held).write(None);
            addr_of_mut!((*s).writer).write(None);
            addr_of_mut!((*s).sending).write(None);
            addr_of_mut!((*s).pend).write([PEND; PENDING]);
            (*s).events = NO_CAP;
            (*s).open = NO_CAP;
            (*s).broker = NO_CAP;
            (*s).client = NO_CAP;
        }
        &mut *s
    }
}

/// Forget the session (the actor waits for the next `#open`).
fn reset(s: &mut Sess) {
    for c in [s.events, s.open, s.client] {
        if c != NO_CAP {
            let _ = rt::drop_cap(c);
        }
    }
    (s.events, s.open, s.client) = (NO_CAP, NO_CAP, NO_CAP);
    forget(s);
}

/// Give back the session's chunks and clear its protocol state, without
/// touching capability slots (for a restart where a broken `#open` gone).
fn forget(s: &mut Sess) {
    // An unfinished message gives its chunks back.
    s.writer = None;
    if let Some((_, _, _, Asked::Publish { handle, .. })) = s.held.take() {
        STORE.free(handle);
    }
    if let Some((_, Asked::Publish { handle, .. })) = s.wait.take() {
        STORE.free(handle);
    }
    s.sending = None;
    (s.phase, s.badge, s.broker_full, s.events_full, s.mandatory, s.skip) = (Phase::Idle, 0, false, false, false, 0);
    (s.refusal, s.opening) = (0, 0);
    s.consumers = [(NONE, false); CONSUMERS];
    (s.head, s.len, s.credit, s.written, s.alen) = (0, 0, 0, 0, 0);
}

/// Member `k` of the sessions (owner number `crate::CONNS + 1 + k`).
pub fn handle(k: usize, d: &'static Delivery) {
    let s = me(k);
    if d.badge == 0 && d.is_request() {
        from_main(s, d);
    } else if d.badge == FROM_BROKER && d.is_request() {
        from_broker(s, d);
    } else if d.kind == kind::REPLY && d.tag == tag!("writable") {
        if d.data[0] == s.broker.0 as u64 {
            s.broker_full = false;
            if let Some((m, buf, n, what)) = s.held.take() {
                ask_raw(s, &m, &buf[..n], what);
            }
            bye(s);
        }
        if d.data[0] == s.events.0 as u64 {
            s.events_full = false;
        }
    } else if s.opening != 0 && d.badge == s.opening {
        s.opening = 0;
        if d.kind != kind::REPLY || d.tag != tag!("ok") {
            // No channel: the broker is gone or full of owners.
            end(s);
        }
    } else if let Some((_, asked)) = s.wait.filter(|w| w.0 == d.badge && (d.kind == kind::REPLY || d.kind == kind::BROKEN)) {
        s.wait = None;
        answered(s, asked, d);
        bye(s);
    } else if s.phase == Phase::Running && d.badge == s.badge && d.badge != 0 {
        from_program(s, d);
    } else if d.reply != NO_CAP && d.is_request() {
        // A program whose session ended (or an old badge).
        let _ = rt::respond(d.reply, Answer::Refused { code: amqp::wire::code::CHANNEL_ERROR as u64 });
    }
    run(s);
}

fn from_main(s: &mut Sess, d: &Delivery) {
    match d.tag {
        t if t == tag!("wire") => {
            if s.phase != Phase::Idle {
                // The actor was restarted after the broker died: drop the
                // program's caps and forget the session (its `#open` reply
                // was broken by the kernel when the actor died).
                for c in [s.events, s.client] {
                    if c != NO_CAP {
                        let _ = rt::drop_cap(c);
                    }
                }
                (s.events, s.open, s.client) = (NO_CAP, NO_CAP, NO_CAP);
                forget(s);
            }
            if s.broker != NO_CAP {
                let _ = rt::drop_cap(s.broker);
            }
            s.broker = rt::keep(d.caps[0]).unwrap_or(NO_CAP);
        }
        OPEN => {
            let events = rt::keep(d.caps[0]).unwrap_or(NO_CAP);
            let open = if d.reply == NO_CAP { NO_CAP } else { rt::keep(d.reply).unwrap_or(NO_CAP) };
            if s.phase != Phase::Idle || events == NO_CAP || s.broker == NO_CAP {
                for c in [events, open] {
                    if c != NO_CAP {
                        if c == open {
                            let _ = rt::respond(c, Answer::Refused { code: 0 });
                        }
                        let _ = rt::drop_cap(c);
                    }
                }
                return;
            }
            reset(s);
            (s.phase, s.events, s.open, s.badge, s.credit) = (Phase::Running, events, open, d.data[0], EVENT_CREDIT);
            let w = Request::OpenChannel { channel: CHANNEL }.encode();
            match rt::send_or_wait(s.broker, REPLY_NEW, &w.message) {
                Ok(b) => s.opening = b,
                Err(_) => end(s),
            }
        }
        t if t == tag!("end") => {
            if s.phase == Phase::Running && d.data[0] == s.badge {
                end(s);
            }
        }
        _ => {}
    }
}

fn from_broker(s: &mut Sess, d: &Delivery) {
    let Ok(Some(m)) = FromBroker::decode(d, &[]) else { return };
    if s.phase != Phase::Running {
        return;
    }
    match m {
        FromBroker::Deliver { consumer, tag, handle, redelivered, .. } => {
            let no_ack = s.consumers.iter().any(|c| c.0 == consumer && c.1);
            push(s, Pend { kind: Kind::Deliver, consumer, tag, handle: Handle(handle as u32), redelivered: redelivered != 0, no_ack });
        }
        FromBroker::Cancelled { consumer, .. } => {
            if let Some(c) = s.consumers.iter_mut().find(|c| c.0 == consumer) {
                c.0 = NONE;
            }
            push(s, Pend { kind: Kind::Cancelled, consumer, ..PEND });
        }
        // An acknowledgement the broker did not know: as AMQP closes the
        // channel, the session ends.
        FromBroker::ChannelError { code, .. } => {
            let w = Event::Ended { code }.encode();
            let _ = rt::send(s.events, NO_CAP, &w.message);
            end(s);
        }
        FromBroker::Room {} => {}
    }
}

fn push(s: &mut Sess, p: Pend) {
    if s.len == PENDING {
        // More than the broker's window: should not happen. A delivery is
        // as good as dropped (the broker gets it back when we end).
        if p.kind == Kind::Deliver {
            s.written += 1;
        }
        return;
    }
    s.pend[(s.head + s.len) % PENDING] = p;
    s.len += 1;
}

fn push_front(s: &mut Sess, p: Pend) {
    if s.len == PENDING {
        return;
    }
    s.head = (s.head + PENDING - 1) % PENDING;
    s.pend[s.head] = p;
    s.len += 1;
}

fn from_program(s: &mut Sess, d: &Delivery) {
    // SAFETY: the payload belongs to this delivery; it is used before the
    // next one.
    let payload = unsafe { d.payload() };
    let Ok(Some(r)) = Session::decode(d, payload) else {
        refuse(d.reply, amqp::wire::code::SYNTAX_ERROR as u64);
        return;
    };
    // One-way requests first.
    match r {
        Session::Body { data } => return body(s, data),
        Session::Ack { tag, multiple } => return ack(s, tag, if multiple != 0 { ACK_MULTIPLE } else { 0 }),
        Session::Nack { tag, multiple, requeue } => {
            let f = ACK_NACK | if multiple != 0 { ACK_MULTIPLE } else { 0 } | if requeue != 0 { ACK_REQUEUE } else { 0 };
            return ack(s, tag, f);
        }
        Session::Credit { n } => {
            s.credit = (s.credit + n).min(EVENT_CREDIT);
            return;
        }
        _ => {}
    }
    if d.reply == NO_CAP {
        return;
    }
    if s.client != NO_CAP || s.wait.is_some() || s.held.is_some() {
        // One ask at a time.
        refuse(d.reply, amqp::wire::code::COMMAND_INVALID as u64);
        return;
    }
    let Ok(client) = rt::keep(d.reply) else { return };
    s.client = client;
    // The broker answers these to the program itself.
    let relay = |s: &mut Sess, r: Request| {
        let w = r.encode();
        ask_raw(s, &w.message, w.payload, Asked::Relay);
    };
    match r {
        Session::DeclareExchange { passive, names } => relay(s, Request::DeclareExchange { passive, names }),
        Session::DeleteExchange { if_unused, names } => relay(s, Request::DeleteExchange { if_unused, names }),
        Session::DeclareQueue { flags, names } => relay(s, Request::DeclareQueue { flags, names }),
        Session::Bind { names } => relay(s, Request::Bind { names }),
        Session::Unbind { names } => relay(s, Request::Unbind { names }),
        Session::Purge { names } => relay(s, Request::Purge { names }),
        Session::DeleteQueue { flags, names } => relay(s, Request::DeleteQueue { flags, names }),
        Session::Publish { length, mandatory, names } => {
            let Some([exchange, key]) = unpack::<2>(names) else {
                return answer(s, Answer::Refused { code: amqp::wire::code::SYNTAX_ERROR as u64 });
            };
            if length as usize > MAX_BODY {
                return refuse_publish(s, length as usize, amqp::wire::code::CONTENT_TOO_LARGE as u64);
            }
            let persistent = mandatory & 2 != 0;
            s.mandatory = mandatory & 1 != 0;
            let props: &[u8] = if persistent { &[0x10, 0, 2] } else { &[0, 0] };
            match STORE.begin(exchange, key, props, length as usize) {
                Ok(w) => {
                    if length == 0 {
                        publish(s, w);
                    } else {
                        s.writer = Some(w);
                    }
                }
                Err(e) => {
                    let code = if e == StoreError::Full { FULL } else { amqp::wire::code::CONTENT_TOO_LARGE as u64 };
                    refuse_publish(s, length as usize, code);
                }
            }
        }
        Session::Consume { prefetch, no_ack, names } => {
            let Some([queue]) = unpack::<1>(names) else {
                return answer(s, Answer::Refused { code: amqp::wire::code::SYNTAX_ERROR as u64 });
            };
            let Some(slot) = s.consumers.iter().position(|c| c.0 == NONE) else {
                return answer(s, Answer::Refused { code: amqp::wire::code::RESOURCE_ERROR as u64 });
            };
            s.consumers[slot] = (ASKED, no_ack != 0);
            // The prefetch of consumers from now on (the session's
            // default when 0), then the consumer.
            one_way(s, Request::Qos { channel: CHANNEL, prefetch });
            let mut t = [0u8; 32];
            let tag = tag_of(&mut t, slot);
            let mut buf = [0u8; 3 * 256];
            let n = pack(&mut buf, &[queue, tag]).unwrap_or(0);
            ask(s, Request::Consume { channel: CHANNEL, exclusive: 0, names: &buf[..n] }, Asked::Consume { slot });
        }
        Session::Cancel { consumer } => {
            let Some(slot) = s.consumers.iter().position(|c| c.0 == consumer && consumer != NONE && consumer != ASKED) else {
                return answer(s, Answer::Ok { a: NONE, b: 0, c: 0, d: 0, name: &[] });
            };
            s.consumers[slot].0 = NONE;
            let mut t = [0u8; 32];
            let tag = tag_of(&mut t, slot);
            let mut buf = [0u8; 64];
            let n = pack(&mut buf, &[tag]).unwrap_or(0);
            ask(s, Request::Cancel { channel: CHANNEL, names: &buf[..n] }, Asked::Cancel);
        }
        Session::Get { names } => {
            let Some([_]) = unpack::<1>(names) else {
                return answer(s, Answer::Refused { code: amqp::wire::code::SYNTAX_ERROR as u64 });
            };
            ask(s, Request::Get { channel: CHANNEL, names }, Asked::Get);
        }
        Session::Bye {} => end(s),
        Session::Body { .. } | Session::Ack { .. } | Session::Nack { .. } | Session::Credit { .. } => {}
    }
}

/// The tag of consumer slot `n`: `stage-N`.
fn tag_of(buf: &mut [u8; 32], n: usize) -> &[u8] {
    let p = b"stage-";
    buf[..p.len()].copy_from_slice(p);
    let mut digits = [0u8; 20];
    let mut k = 0;
    let mut v = n as u64;
    loop {
        digits[k] = b'0' + (v % 10) as u8;
        k += 1;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    for i in 0..k {
        buf[p.len() + i] = digits[k - 1 - i];
    }
    &buf[..p.len() + k]
}

fn refuse(reply: CapSlot, code: u64) {
    if reply != NO_CAP {
        let _ = rt::respond(reply, Answer::Refused { code });
    }
}

/// Answer the program's ask.
fn answer(s: &mut Sess, a: Answer) {
    let c = core::mem::replace(&mut s.client, NO_CAP);
    if c != NO_CAP {
        let _ = rt::respond(c, a);
        let _ = rt::drop_cap(c);
    }
}

/// Refuse a publish of `length` bytes once its body has come.
fn refuse_publish(s: &mut Sess, length: usize, code: u64) {
    if length == 0 {
        return answer(s, Answer::Refused { code });
    }
    (s.skip, s.refusal) = (length, code);
}

fn body(s: &mut Sess, data: &[u8]) {
    if s.skip > 0 {
        s.skip = s.skip.saturating_sub(data.len());
        if s.skip == 0 {
            let code = core::mem::take(&mut s.refusal);
            answer(s, Answer::Refused { code });
        }
        return;
    }
    let Some(w) = s.writer.as_mut() else { return };
    let n = data.len().min(w.left());
    w.write(&data[..n]);
    if w.left() == 0 {
        let w = s.writer.take().unwrap();
        publish(s, w);
    }
}

/// The whole body is in: give the message to the broker.
fn publish(s: &mut Sess, w: MessageWriter<'static, CHUNKS>) {
    let Some(handle) = w.finish() else {
        return answer(s, Answer::Refused { code: amqp::wire::code::INTERNAL_ERROR as u64 });
    };
    ask(s, Request::Publish { channel: CHANNEL, handle: handle.0 as u64 }, Asked::Publish { handle, mandatory: s.mandatory });
}

fn ack(s: &mut Sess, tag: u64, flags: u8) {
    if s.alen < ACKS {
        s.acks[s.alen] = (tag, flags);
        s.alen += 1;
    }
}

/// End the session: `#bye` to the broker, then answer `#open`.
fn end(s: &mut Sess) {
    if s.phase != Phase::Running {
        return;
    }
    s.phase = Phase::Ending;
    s.writer = None;
    (s.len, s.sending, s.alen) = (0, None, 0);
    bye(s);
}

/// Ending: `#bye` to the broker once no other ask is in flight.
fn bye(s: &mut Sess) {
    if s.phase == Phase::Ending && s.wait.is_none() && s.held.is_none() {
        ask(s, Request::Bye {}, Asked::Bye);
    }
}

fn ask(s: &mut Sess, r: Request, what: Asked) {
    let w = r.encode();
    ask_raw(s, &w.message, w.payload, what);
}

fn hold(s: &mut Sess, m: &Message, payload: &[u8], what: Asked) {
    let mut buf = [0u8; 3 * 256];
    let n = payload.len().min(buf.len());
    buf[..n].copy_from_slice(&payload[..n]);
    s.held = Some((*m, buf, n, what));
}

fn ask_raw(s: &mut Sess, m: &Message, payload: &[u8], what: Asked) {
    if what == Asked::Relay {
        // Sent on `#writable` with the program's reply capability.
        let reply = core::mem::replace(&mut s.client, NO_CAP);
        match rt::send_buf_or_wait(s.broker, reply, m, payload) {
            Ok(_) => {}
            Err(Error::Full) => {
                s.client = reply;
                s.broker_full = true;
                hold(s, m, payload, what);
            }
            Err(_) => {
                let _ = rt::respond(reply, Answer::Refused { code: amqp::wire::code::INTERNAL_ERROR as u64 });
                let _ = rt::drop_cap(reply);
            }
        }
        return;
    }
    match rt::send_buf_or_wait(s.broker, REPLY_NEW, m, payload) {
        Ok(b) => s.wait = Some((b, what)),
        Err(Error::Full) => {
            s.broker_full = true;
            hold(s, m, payload, what);
        }
        Err(_) => {
            // The broker is gone: the main actor restarts it and ends us.
            answer(s, Answer::Refused { code: amqp::wire::code::INTERNAL_ERROR as u64 });
            if what == Asked::Bye || s.phase == Phase::Ending {
                finish(s);
            }
        }
    }
}

fn one_way(s: &mut Sess, r: Request) -> bool {
    let w = r.encode();
    match rt::send_buf_or_wait(s.broker, NO_CAP, &w.message, w.payload) {
        Ok(_) => true,
        Err(Error::Full) => {
            s.broker_full = true;
            false
        }
        Err(_) => true,
    }
}

fn answered(s: &mut Sess, asked: Asked, d: &Delivery) {
    if asked == Asked::Bye {
        return finish(s);
    }
    // SAFETY: the payload belongs to this delivery; it is used before the
    // next one.
    let payload = unsafe { d.payload() };
    let a = if d.kind == kind::BROKEN { None } else { Answer::decode(d, payload).ok() };
    let Some(a) = a else {
        if let Asked::Publish { handle, .. } = asked {
            STORE.free(handle);
        }
        answer(s, Answer::Refused { code: amqp::wire::code::INTERNAL_ERROR as u64 });
        // The broker died: the main actor ends us.
        return;
    };
    match asked {
        Asked::Relay => {}
        Asked::Consume { slot } => {
            if let Answer::Ok { a: id, .. } = a {
                s.consumers[slot].0 = id;
                answer(s, Answer::Ok { a: id, b: 0, c: 0, d: 0, name: &[] });
            } else {
                s.consumers[slot].0 = NONE;
                answer(s, a);
            }
        }
        Asked::Cancel => answer(s, a),
        Asked::Publish { handle, mandatory } => match a {
            Answer::Ok { a: 0, .. } => {
                // No queue took it: it is ours to free.
                STORE.free(handle);
                answer(s, Answer::Ok { a: 0, b: mandatory as u64, c: 0, d: 0, name: &[] });
            }
            Answer::Ok { a: n, .. } => answer(s, Answer::Ok { a: n, b: 0, c: 0, d: 0, name: &[] }),
            other => {
                STORE.free(handle);
                answer(s, other);
            }
        },
        Asked::Get => match a {
            Answer::Ok { a: tag, b: handle, c: redelivered, d: remaining, .. } => {
                let handle = Handle(handle as u32);
                let len = STORE.meta(handle).map_or(0, |m| m.body_len);
                answer(s, Answer::Ok { a: tag, b: len as u64, c: redelivered, d: remaining, name: &[] });
                // Its body, before any other delivery that is not begun.
                push_front(s, Pend { kind: Kind::Get, consumer: GET, tag, handle, redelivered: redelivered != 0, no_ack: false });
            }
            other => answer(s, other),
        },
        Asked::Bye => {}
    }
}

/// The broker has let us go: answer the program's `#bye` if it asked,
/// and `#open` (`Ok(1)`: no `#lost` needed).
fn finish(s: &mut Sess) {
    answer(s, Answer::Ok { a: 0, b: 0, c: 0, d: 0, name: &[] });
    if s.open != NO_CAP {
        let _ = rt::respond(s.open, Answer::Ok { a: 1, b: 0, c: 0, d: 0, name: &[] });
    }
    reset(s);
}

/// Send what can be sent: events while there is credit, then
/// acknowledgements and `#written` to the broker.
fn run(s: &mut Sess) {
    if s.phase != Phase::Running {
        return;
    }
    let mut budget = BUDGET;
    while budget > 0 && s.credit > 0 && !s.events_full && s.phase == Phase::Running {
        if s.sending.is_none() {
            if s.len == 0 {
                break;
            }
            let p = s.pend[s.head];
            s.head = (s.head + 1) % PENDING;
            s.len -= 1;
            if !begin(s, p) {
                continue;
            }
        }
        budget -= 1;
        if !step(s) {
            break;
        }
    }
    if s.phase != Phase::Running || s.broker_full || s.held.is_some() {
        return;
    }
    while s.alen > 0 {
        let (tag, f) = s.acks[0];
        let r = if f & ACK_NACK != 0 {
            Request::Nack { channel: CHANNEL, tag, multiple: (f & ACK_MULTIPLE != 0) as u64, requeue: (f & ACK_REQUEUE != 0) as u64 }
        } else {
            Request::Ack { channel: CHANNEL, tag, multiple: (f & ACK_MULTIPLE != 0) as u64 }
        };
        if !one_way(s, r) {
            return;
        }
        s.acks.copy_within(1..s.alen, 0);
        s.alen -= 1;
    }
    if s.written >= WRITTEN_BATCH || (s.written > 0 && s.len == 0 && s.sending.is_none()) {
        let n = s.written;
        if one_way(s, Request::Written { count: n }) {
            s.written = 0;
        }
    }
}

/// Start sending `p`; false if there is nothing to send for it.
fn begin(s: &mut Sess, p: Pend) -> bool {
    if p.kind == Kind::Cancelled {
        let w = Event::Cancelled { consumer: p.consumer }.encode();
        if send_event(s, &w.message, w.payload) {
            s.credit -= 1;
            return false;
        }
        // Not sent: again later.
        push_front(s, p);
        return false;
    }
    let Some(meta) = STORE.meta(p.handle) else {
        if p.kind == Kind::Deliver {
            s.written += 1;
        }
        return false;
    };
    if p.kind == Kind::Deliver && !s.consumers.iter().any(|c| c.0 == p.consumer) {
        // Cancelled meanwhile: give it back.
        s.written += 1;
        ack(s, p.tag, ACK_NACK | ACK_REQUEUE);
        return false;
    }
    s.sending = Some(Sending { pend: p, offset: 0, len: meta.body_len });
    true
}

/// Send the next event of the message being sent; false if it could not
/// go now.
fn step(s: &mut Sess) -> bool {
    let Some(mut w) = s.sending else { return true };
    let mut buf = [0u8; PAYLOAD_MAX];
    let n = (w.len - w.offset).min(PAYLOAD_MAX);
    let got = STORE.read_body(w.pend.handle, w.offset, &mut buf[..n]);
    let m = if w.offset == 0 {
        let p = w.pend;
        Event::Delivery { consumer: p.consumer, tag: p.tag, length: w.len as u64, redelivered: p.redelivered as u64, body: &buf[..got] }.encode()
    } else {
        Event::Part { tag: w.pend.tag, body: &buf[..got] }.encode()
    };
    if !send_event(s, &m.message, m.payload) {
        return false;
    }
    s.credit -= 1;
    w.offset += n;
    if w.offset >= w.len {
        s.sending = None;
        if w.pend.kind == Kind::Deliver {
            s.written += 1;
        }
        if w.pend.no_ack {
            ack(s, w.pend.tag, 0);
        }
    } else {
        s.sending = Some(w);
    }
    true
}

/// Send an event to the program; false if its mailbox is full (we wait
/// for `#writable`). A program that is gone ends the session.
fn send_event(s: &mut Sess, m: &Message, payload: &[u8]) -> bool {
    match rt::send_buf_or_wait(s.events, NO_CAP, m, payload) {
        Ok(_) => true,
        Err(Error::Full) => {
            s.events_full = true;
            false
        }
        Err(_) => {
            end(s);
            false
        }
    }
}
