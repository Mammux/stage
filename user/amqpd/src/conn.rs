//! A connection actor: AMQP 0-9-1 with one client at a time.
//!
//! The main actor routes a connection's events here (`#route`) and hands
//! over its capability with `#take`, an ask this actor answers when the
//! connection is over. In between it is a plain state machine, run for
//! each delivery:
//!
//! * **Input.** Bytes from the stack go into an 8 KiB buffer, and the
//!   stack may send only as many as there is room for. Complete frames
//!   are handled in order; one that needs the broker sends it an ask and
//!   stops the parsing until the answer comes, so a client that sends
//!   faster than the broker answers is held back by TCP, not dropped.
//! * **Publishing.** `basic.publish` and its content header take the
//!   chunks for the whole message from the shared store; body frames are
//!   written straight into them, and the finished message's handle goes
//!   to the broker. If the store is full the header waits (and with it the
//!   client) until a tick finds room.
//! * **Output.** Methods and messages are written into a 16 KiB buffer
//!   and from there to the stack, never more than its 16 KiB send buffer
//!   holds unacknowledged. A delivery's frames go out whole and in order;
//!   while one is being written nothing else is, and no frame is read.
//! * **Deliveries** come from the broker as handles, at most `WINDOW`
//!   unwritten at a time (the actor tells the broker how many it has
//!   `#written`). A `no_ack` consumer's delivery is acknowledged to the
//!   broker once it is written.

use core::mem::MaybeUninit;
use core::ptr::addr_of_mut;

use amqp::store::{Handle, MessageWriter, StoreError};
use amqp::wire::{code, parse_frame, ContentHeader, Method, Table, Writer, FRAME_BODY, FRAME_HEADER, FRAME_HEARTBEAT, FRAME_METHOD, FRAME_MIN, FRAME_OVERHEAD, PROTOCOL_HEADER};
use rt::abi::{kind, tag, CapSlot, Delivery, Error, Message, NO_CAP, PAYLOAD_MAX, REPLY_NEW};
use rt::protocols::amqp::{pack, unpack, Answer, FromBroker, Request, FULL, NONE, WINDOW};
use rt::protocols::amqp::{DELETE_IF_EMPTY, DELETE_IF_UNUSED, EXCHANGE_DURABLE, EXCHANGE_PASSIVE, QUEUE_AUTO_DELETE, QUEUE_DURABLE, QUEUE_EXCLUSIVE, QUEUE_PASSIVE};

use crate::{CHUNKS, CONNS, CONN_EVENTS, FROM_BROKER, MAX_BODY, STORE};

/// Input buffer: the most the stack may send before we read.
const IN_MAX: usize = 8192;
/// Output buffer.
const OUT_MAX: usize = 16384;
/// The stack's send buffer: bytes written and not yet acknowledged.
const IN_FLIGHT: usize = 16384;
/// The stack's receive window when a connection starts.
const START_WINDOW: usize = 4096;
/// Methods waiting to go out between deliveries.
const CTL_MAX: usize = 12 * 1024;
/// Room a frame needs before it is handled (for its answer).
const CONTROL_ROOM: usize = 1024;
/// Room a delivery's method and header frames need.
const DELIVERY_ROOM: usize = FRAME_MIN + 1024;
/// Channels a connection may open.
pub const CHANNEL_MAX: u16 = 16;
/// Consumers a connection may have.
const CONSUMERS: usize = 32;
/// Deliveries (and `basic.get` answers) waiting to be written.
const PENDING: usize = WINDOW as usize + 16;
/// Heartbeat interval offered, in seconds (the client may lower it, or
/// turn heartbeats off with 0).
const HEARTBEAT: u16 = 60;
/// Route credit given back in batches of this many events.
const ROUTE_BATCH: u64 = 16;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Phase {
    /// No connection.
    Idle,
    /// Waiting for the protocol header.
    Header,
    /// `connection.start` sent.
    Start,
    /// `connection.tune` sent.
    Tune,
    /// Waiting for `connection.open`.
    Open,
    Running,
    /// We sent `connection.close`: waiting for `close-ok`.
    Closing,
    /// Done: write what is left, then close.
    Ending,
    /// Waiting for the broker's answer to `#bye`.
    Bye,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Chan {
    Closed,
    Open,
    /// We sent `channel.close`: waiting for `close-ok`.
    Closing,
}

/// A short string kept.
#[derive(Clone, Copy)]
struct Short {
    len: u8,
    b: [u8; 255],
}

const SHORT: Short = Short { len: 0, b: [0; 255] };

impl Short {
    fn set(&mut self, s: &[u8]) {
        let n = s.len().min(255);
        self.b[..n].copy_from_slice(&s[..n]);
        self.len = n as u8;
    }
    fn get(&self) -> &[u8] {
        &self.b[..self.len as usize]
    }
}

/// A message being published on a channel.
enum Pub {
    None,
    /// `basic.publish` came; its header is next.
    Method,
    /// Body frames are next, into the store.
    Body(MessageWriter<'static, CHUNKS>),
}

struct Channel {
    state: Chan,
    publish: Pub,
    exchange: Short,
    key: Short,
    mandatory: bool,
    /// `confirm.select`: each publish is acknowledged, numbered from 1.
    confirm: bool,
    seq: u64,
}

const CHANNEL: Channel = Channel { state: Chan::Closed, publish: Pub::None, exchange: SHORT, key: SHORT, mandatory: false, confirm: false, seq: 0 };

#[derive(Clone, Copy)]
struct Consumer {
    used: bool,
    channel: u16,
    /// The broker's index.
    id: u16,
    no_ack: bool,
    tag: Short,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// `basic.deliver` to a consumer.
    Deliver,
    /// `basic.get-ok`.
    Get,
    /// `basic.return` of a message no queue took (`tag` is the reply
    /// code); the store's handle is ours until it is written.
    Return,
    /// A publisher confirm, `basic.ack` of `tag` (after a return).
    Confirm,
}

/// Something to write: a delivery, a `basic.get` answer, a returned
/// message or a confirm that must come after one.
#[derive(Clone, Copy)]
struct Pend {
    kind: Kind,
    channel: u16,
    consumer: u16,
    tag: u64,
    handle: Handle,
    redelivered: bool,
    /// `get`: messages left in the queue.
    remaining: u32,
    no_ack: bool,
}

/// The ask the actor waits for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Asked {
    OpenChannel(u16),
    /// `client`: the client asked (answer `close-ok`).
    CloseChannel { ch: u16, client: bool },
    Exchange { ch: u16, declare: bool, no_wait: bool },
    DeclareQueue { ch: u16, no_wait: bool },
    Bind { ch: u16, bind: bool, no_wait: bool },
    Purge { ch: u16, no_wait: bool },
    DeleteQueue { ch: u16, no_wait: bool },
    Consume { ch: u16, no_ack: bool, no_wait: bool },
    /// The tag is in `ctx`.
    Cancel { ch: u16, no_wait: bool },
    Publish { ch: u16, handle: Handle },
    Get { ch: u16, no_ack: bool },
    Recover { ch: u16, reply: bool },
    Bye,
}

/// A delivery being written: its body from `offset` on.
#[derive(Clone, Copy)]
struct Writing {
    pend: Pend,
    offset: usize,
    len: usize,
}

struct Conn {
    phase: Phase,
    /// The connection's capability and its events' badge.
    conn: CapSlot,
    badge: u64,
    /// The `#take` to answer when the connection ends.
    take: CapSlot,
    broker: CapSlot,
    ilen: usize,
    /// Bytes the stack may still send.
    credit: usize,
    /// Route credit to give back.
    owed: u64,
    out: [u8; OUT_MAX],
    olen: usize,
    /// Methods to write once no delivery is half written.
    ctl: [u8; CTL_MAX],
    clen: usize,
    /// Written to the stack and not acknowledged.
    unacked: usize,
    tcp_full: bool,
    broker_full: bool,
    frame_max: usize,
    channel_max: u16,
    channels: [Channel; CHANNEL_MAX as usize],
    consumers: [Consumer; CONSUMERS],
    pending: [Pend; PENDING],
    phead: usize,
    plen: usize,
    writing: Option<Writing>,
    /// Pending entries other than deliveries (answers to the client's
    /// requests): no frame is read while there are any, so answers keep
    /// their order.
    sync: usize,
    /// Timer ticks per second; heartbeat interval in ticks (0: none);
    /// when bytes last came and went.
    timebase: u64,
    heartbeat: u64,
    last_in: u64,
    last_out: u64,
    /// Deliveries written or dropped, to tell the broker.
    written: u64,
    /// `no_ack` deliveries written, to acknowledge.
    acks: [(u16, u64); PENDING],
    alen: usize,
    wait: Option<(u64, Asked)>,
    /// A publish the broker had no room for, to ask again on a tick.
    retry: Option<Asked>,
    /// A content header waits for room in the store.
    stalled: bool,
    ctx: Short,
}

/// Zero bytes until each actor sets its own up ([`me`]): no space in
/// the program file.
static mut CONNS_STATE: MaybeUninit<[Conn; CONNS + 1]> = MaybeUninit::zeroed();
static mut READY: [bool; CONNS + 1] = [false; CONNS + 1];
static mut INB: [[u8; IN_MAX]; CONNS + 1] = [[0; IN_MAX]; CONNS + 1];

fn me(k: usize) -> &'static mut Conn {
    // SAFETY: connection actor `k` alone touches entry `k`, one delivery
    // at a time. Before the first use, every field whose zero bytes are
    // not a value is written in place (the rest are integers, bools and
    // arrays of them).
    unsafe {
        let c: *mut Conn = (*core::ptr::addr_of_mut!(CONNS_STATE)).as_mut_ptr().cast::<Conn>().add(k);
        let ready = &mut (*core::ptr::addr_of_mut!(READY))[k];
        if !*ready {
            *ready = true;
            addr_of_mut!((*c).phase).write(Phase::Idle);
            for i in 0..CHANNEL_MAX as usize {
                addr_of_mut!((*c).channels[i]).write(CHANNEL);
            }
            addr_of_mut!((*c).writing).write(None);
            addr_of_mut!((*c).wait).write(None);
            addr_of_mut!((*c).retry).write(None);
            (*c).conn = NO_CAP;
            (*c).take = NO_CAP;
            (*c).broker = NO_CAP;
            reset(&mut *c);
        }
        &mut *c
    }
}

fn inb(k: usize) -> &'static mut [u8; IN_MAX] {
    // SAFETY: as above.
    unsafe { &mut (*core::ptr::addr_of_mut!(INB))[k] }
}

/// What a frame's handling did with it.
enum Step {
    /// Done with it.
    Next,
    /// Keep it and stop reading (a full store or a full broker mailbox).
    Hold,
}

pub fn handle(k: usize, d: &'static Delivery) {
    let c = me(k);
    if d.badge == 0 && d.is_request() {
        from_main(k, c, d);
    } else if d.badge == CONN_EVENTS {
        event(k, c, d);
    } else if d.badge == FROM_BROKER && d.is_request() {
        from_broker(c, d);
    } else if d.kind == kind::REPLY && d.tag == tag!("writable") {
        if d.data[0] == c.broker.0 as u64 {
            c.broker_full = false;
        }
        if d.data[0] == c.conn.0 as u64 {
            c.tcp_full = false;
        }
    } else if let Some((b, asked)) = c.wait {
        if d.badge == b && (d.kind == kind::REPLY || d.kind == kind::BROKEN) {
            c.wait = None;
            answered(c, asked, d);
        }
    }
    run(k, c);
}

fn from_main(k: usize, c: &mut Conn, d: &Delivery) {
    match d.tag {
        t if t == tag!("wire") => {
            if c.phase != Phase::Idle {
                // The actor was restarted after the broker died: forget
                // the old connection and give its chunks back.
                if c.conn != NO_CAP {
                    let _ = rt::send(c.conn, NO_CAP, &Message::new(tag!("close")));
                    let _ = rt::drop_cap(c.conn);
                }
                reset(c);
            }
            if c.broker != NO_CAP {
                let _ = rt::drop_cap(c.broker);
            }
            c.broker = rt::keep(d.caps[0]).unwrap_or(NO_CAP);
        }
        t if t == tag!("take") => {
            let conn = rt::keep(d.caps[0]).unwrap_or(NO_CAP);
            let take = if d.reply == NO_CAP { NO_CAP } else { rt::keep(d.reply).unwrap_or(NO_CAP) };
            if c.phase != Phase::Idle || conn == NO_CAP {
                // Should not happen: refuse it.
                if conn != NO_CAP {
                    let _ = rt::send(conn, NO_CAP, &Message::new(tag!("close")));
                    let _ = rt::drop_cap(conn);
                }
                if take != NO_CAP {
                    let _ = rt::respond(take, Answer::Refused { code: 0 });
                }
                return;
            }
            reset(c);
            (c.phase, c.conn, c.badge, c.take, c.credit) = (Phase::Header, conn, d.data[0], take, START_WINDOW);
            c.timebase = d.data[3].max(1);
            (c.last_in, c.last_out) = (rt::time(), rt::time());
            let _ = k;
        }
        t if t == tag!("abort") => {
            if c.phase != Phase::Idle {
                // The main actor closes the connection.
                finish(c);
            }
        }
        t if t == tag!("tick") => {
            c.stalled = false;
            beat(c);
            if let Some(a) = c.retry.take() {
                if let Asked::Publish { ch, handle } = a {
                    if !ask(c, Request::Publish { channel: ch as u64, handle: handle.0 as u64 }, a) {
                        c.retry = Some(a);
                    }
                }
            }
        }
        _ => {}
    }
}

fn event(k: usize, c: &mut Conn, d: &Delivery) {
    let Some((badge, e)) = rt::net::event_of(d) else { return };
    if c.phase == Phase::Idle || badge != c.badge {
        // A connection that ended: its last events.
        return;
    }
    c.owed += 1;
    if c.owed >= ROUTE_BATCH {
        let _ = rt::send(c.conn, NO_CAP, &Message::with(tag!("credit"), [0, c.owed]));
        c.owed = 0;
    }
    match e {
        rt::net::Event::Data(b) => {
            c.last_in = rt::time();
            let buf = inb(k);
            let n = b.len().min(IN_MAX - c.ilen);
            buf[c.ilen..c.ilen + n].copy_from_slice(&b[..n]);
            c.ilen += n;
            c.credit = c.credit.saturating_sub(b.len());
        }
        rt::net::Event::Sent(n) => c.unacked = c.unacked.saturating_sub(n as usize),
        rt::net::Event::Closed => {
            if !matches!(c.phase, Phase::Bye) {
                // The client went: nothing more to write.
                (c.olen, c.clen) = (0, 0);
                abandon(c);
                c.phase = Phase::Ending;
            }
        }
    }
}

fn from_broker(c: &mut Conn, d: &Delivery) {
    let Ok(Some(m)) = FromBroker::decode(d, &[]) else { return };
    match m {
        FromBroker::Deliver { channel, consumer, tag, handle, redelivered } => {
            if c.phase == Phase::Idle || c.phase == Phase::Bye {
                return;
            }
            let no_ack = c.consumers.iter().any(|x| x.used && x.id == consumer as u16 && x.no_ack);
            push(c, Pend { kind: Kind::Deliver, channel: channel as u16, consumer: consumer as u16, tag, handle: Handle(handle as u32), redelivered: redelivered != 0, remaining: 0, no_ack });
        }
        FromBroker::Cancelled { channel, consumer } => {
            if !matches!(c.phase, Phase::Running) {
                return;
            }
            if let Some(i) = c.consumers.iter().position(|x| x.used && x.channel == channel as u16 && x.id == consumer as u16) {
                let t = c.consumers[i].tag;
                c.consumers[i].used = false;
                if open(c, channel as u16) {
                    method(c, channel as u16, &Method::BasicCancel { tag: t.get(), no_wait: true });
                }
            }
        }
        FromBroker::Room {} => c.stalled = false,
        FromBroker::ChannelError { channel, code, method: m } => {
            if matches!(c.phase, Phase::Running) && open(c, channel as u16) {
                channel_error(c, channel as u16, code as u16, (m >> 16) as u16, m as u16);
            }
        }
    }
}

fn push(c: &mut Conn, p: Pend) {
    if c.plen == PENDING {
        // Cannot happen while the broker keeps to the window (and a
        // connection has one synchronous answer out at a time).
        dropped(c, p);
        return;
    }
    if p.kind != Kind::Deliver {
        c.sync += 1;
    }
    c.pending[(c.phead + c.plen) % PENDING] = p;
    c.plen += 1;
}

fn open(c: &Conn, ch: u16) -> bool {
    ch >= 1 && ch <= c.channel_max && c.channels[ch as usize - 1].state == Chan::Open
}

/// Everything that can happen now.
fn run(k: usize, c: &mut Conn) {
    if c.phase == Phase::Idle {
        return;
    }
    loop {
        let before = (c.ilen, c.olen, c.clen, c.plen, c.unacked);
        input(k, c);
        fill(c);
        flush(c);
        if (c.ilen, c.olen, c.clen, c.plen, c.unacked) == before {
            break;
        }
    }
    // Room for more input.
    let room = IN_MAX - c.ilen;
    if room > c.credit && !matches!(c.phase, Phase::Ending | Phase::Bye | Phase::Idle) {
        let _ = rt::send(c.conn, NO_CAP, &Message::with(tag!("read"), [(room - c.credit) as u64]));
        c.credit = room;
    }
    tell_broker(c);
    if c.phase == Phase::Ending && c.olen == 0 && c.clen == 0 && c.writing.is_none() && c.wait.is_none() {
        let _ = rt::send(c.conn, NO_CAP, &Message::new(tag!("close")));
        for ch in c.channels.iter_mut() {
            *ch = CHANNEL;
        }
        // The broker forgets us, and answers once it will send nothing
        // more; whatever it sent before is in our mailbox ahead of that.
        let w = Request::Bye {}.encode();
        match rt::send_buf(c.broker, REPLY_NEW, &w.message, w.payload) {
            Ok(b) => {
                c.wait = Some((b, Asked::Bye));
                c.phase = Phase::Bye;
            }
            // No broker to tell, or no room: the main actor tells it
            // (`#lost`) when we answer.
            Err(_) => finish(c),
        }
    }
}

/// `#written` and the `no_ack` acknowledgements.
fn tell_broker(c: &mut Conn) {
    if c.broker == NO_CAP || c.broker_full {
        return;
    }
    while c.alen > 0 {
        let (ch, tag) = c.acks[c.alen - 1];
        if !one_way(c, Request::Ack { channel: ch as u64, tag, multiple: 0 }) {
            return;
        }
        c.alen -= 1;
    }
    if c.written > 0 && one_way(c, Request::Written { count: c.written }) {
        c.written = 0;
    }
}

/// The connection is over: answer `#take`, forget it.
fn finish(c: &mut Conn) {
    if c.conn != NO_CAP {
        let _ = rt::drop_cap(c.conn);
    }
    if c.take != NO_CAP {
        // `Ok(1)`: the broker has forgotten us; `Ok(0)`: tell it.
        let told = matches!(c.phase, Phase::Bye) as u64;
        let _ = rt::respond(c.take, Answer::Ok { a: told, b: 0, c: 0, d: 0, name: &[] });
    }
    reset(c);
}

/// Stop writing the delivery being written (the connection is gone).
fn abandon(c: &mut Conn) {
    if let Some(w) = c.writing.take() {
        if w.pend.kind == Kind::Return {
            STORE.free(w.pend.handle);
        }
    }
}

/// No connection (field by field: the whole is too big for the stack).
fn reset(c: &mut Conn) {
    if let Some(Asked::Publish { handle, .. }) = c.retry {
        STORE.free(handle);
    }
    if let Some((_, Asked::Publish { handle, .. })) = c.wait {
        STORE.free(handle);
    }
    c.phase = Phase::Idle;
    (c.conn, c.badge, c.take) = (NO_CAP, 0, NO_CAP);
    (c.ilen, c.credit, c.owed) = (0, 0, 0);
    (c.olen, c.clen, c.unacked, c.tcp_full, c.broker_full) = (0, 0, 0, false, false);
    (c.frame_max, c.channel_max) = (FRAME_MIN, CHANNEL_MAX);
    for ch in c.channels.iter_mut() {
        *ch = CHANNEL;
    }
    for x in c.consumers.iter_mut() {
        x.used = false;
    }
    // Returned messages not yet written are still ours.
    for i in 0..c.plen {
        let p = c.pending[(c.phead + i) % PENDING];
        if p.kind == Kind::Return {
            STORE.free(p.handle);
        }
    }
    abandon(c);
    (c.phead, c.plen, c.sync, c.written, c.alen) = (0, 0, 0, 0, 0);
    (c.heartbeat, c.last_in, c.last_out) = (0, 0, 0);
    (c.wait, c.retry, c.stalled) = (None, None, false);
}

// ---- To the broker ---------------------------------------------------------

/// Ask the broker; false if its mailbox is full (wait for `#writable`).
fn ask(c: &mut Conn, r: Request, what: Asked) -> bool {
    let w = r.encode();
    match rt::send_buf_or_wait(c.broker, REPLY_NEW, &w.message, w.payload) {
        Ok(b) => {
            c.wait = Some((b, what));
            true
        }
        Err(Error::Full) => {
            c.broker_full = true;
            false
        }
        Err(_) => {
            connection_error(c, code::INTERNAL_ERROR, 0, 0);
            true
        }
    }
}

fn one_way(c: &mut Conn, r: Request) -> bool {
    let w = r.encode();
    match rt::send_buf_or_wait(c.broker, NO_CAP, &w.message, w.payload) {
        Ok(_) => true,
        Err(Error::Full) => {
            c.broker_full = true;
            false
        }
        Err(_) => true,
    }
}

/// Ask with names packed into the payload.
fn ask_names(c: &mut Conn, names: &[&[u8]], what: Asked, f: impl FnOnce(&[u8]) -> Request) -> Step {
    let mut buf = [0u8; 3 * 256];
    let Some(n) = pack(&mut buf, names) else {
        connection_error(c, code::SYNTAX_ERROR, 0, 0);
        return Step::Next;
    };
    if ask(c, f(&buf[..n]), what) {
        Step::Next
    } else {
        Step::Hold
    }
}

// ---- Output ----------------------------------------------------------------

fn room(c: &Conn) -> usize {
    OUT_MAX - c.olen
}

/// Queue a method; it goes out once no delivery is half written.
fn method(c: &mut Conn, ch: u16, m: &Method) {
    let mut w = Writer::new(&mut c.ctl[c.clen..]);
    w.method(ch, m);
    if let Some(n) = w.finish() {
        c.clen += n;
    }
}

/// Hand the stack what it has room for.
fn flush(c: &mut Conn) {
    if matches!(c.phase, Phase::Idle | Phase::Bye) {
        return;
    }
    let mut sent = 0;
    while sent < c.olen && !c.tcp_full && c.unacked < IN_FLIGHT {
        let n = (c.olen - sent).min(IN_FLIGHT - c.unacked).min(PAYLOAD_MAX);
        match rt::send_buf_or_wait(c.conn, NO_CAP, &Message::new(tag!("write")), &c.out[sent..sent + n]) {
            Ok(_) => {
                sent += n;
                c.unacked += n;
                c.last_out = rt::time();
            }
            Err(Error::Full) => c.tcp_full = true,
            Err(_) => {
                // The connection is gone: its #closed follows.
                sent = c.olen;
            }
        }
    }
    c.out.copy_within(sent..c.olen, 0);
    c.olen -= sent;
}

/// Write deliveries while there is room.
fn fill(c: &mut Conn) {
    if !matches!(c.phase, Phase::Start | Phase::Tune | Phase::Open | Phase::Running | Phase::Closing | Phase::Ending) {
        return;
    }
    loop {
        if let Some(mut wr) = c.writing {
            while wr.offset < wr.len && room(c) >= c.frame_max {
                let n = (wr.len - wr.offset).min(c.frame_max - FRAME_OVERHEAD);
                let at = c.olen;
                // Header (7), body, end: written in place.
                let got = STORE.read_body(wr.pend.handle, wr.offset, &mut c.out[at + 7..at + 7 + n]);
                let mut w = Writer::new(&mut c.out[at..at + 7]);
                w.u8(FRAME_BODY);
                w.u16(wr.pend.channel);
                w.u32(got as u32);
                c.out[at + 7 + got] = amqp::wire::FRAME_END;
                c.olen += 8 + got;
                wr.offset += n;
                if got < n {
                    // A stale handle: should not happen; end it here.
                    wr.offset = wr.len;
                }
            }
            if wr.offset < wr.len {
                c.writing = Some(wr);
                return;
            }
            c.writing = None;
            delivered(c, wr.pend);
            continue;
        }
        if c.clen > 0 {
            if room(c) < c.clen {
                return;
            }
            c.out[c.olen..c.olen + c.clen].copy_from_slice(&c.ctl[..c.clen]);
            c.olen += c.clen;
            c.clen = 0;
        }
        if c.phase != Phase::Running || c.plen == 0 || room(c) < DELIVERY_ROOM {
            return;
        }
        let p = c.pending[c.phead];
        c.phead = (c.phead + 1) % PENDING;
        c.plen -= 1;
        if p.kind != Kind::Deliver {
            c.sync -= 1;
        }
        if !open(c, p.channel) {
            // Its channel closed: the broker took deliveries back.
            dropped(c, p);
            continue;
        }
        if let Kind::Confirm = p.kind {
            method(c, p.channel, &Method::BasicAck { delivery_tag: p.tag, multiple: false });
            continue;
        }
        let Some(meta) = STORE.meta(p.handle) else {
            dropped(c, p);
            continue;
        };
        let consumer = match p.kind {
            Kind::Deliver => match c.consumers.iter().find(|x| x.used && x.id == p.consumer && x.channel == p.channel) {
                Some(x) => Some(x.tag),
                None => {
                    // Cancelled meanwhile: give it back.
                    c.written += 1;
                    let _ = one_way(c, Request::Nack { channel: p.channel as u64, tag: p.tag, multiple: 0, requeue: 1 });
                    continue;
                }
            },
            _ => None,
        };
        let m = match (p.kind, &consumer) {
            (Kind::Deliver, Some(t)) => Method::BasicDeliver { tag: t.get(), delivery_tag: p.tag, redelivered: p.redelivered, exchange: meta.exchange, key: meta.key },
            (Kind::Return, _) => Method::BasicReturn { code: p.tag as u16, text: text(p.tag as u16), exchange: meta.exchange, key: meta.key },
            _ => Method::BasicGetOk { delivery_tag: p.tag, redelivered: p.redelivered, exchange: meta.exchange, key: meta.key, message_count: p.remaining },
        };
        let mut w = Writer::new(&mut c.out[c.olen..]);
        w.method(p.channel, &m);
        w.header(p.channel, meta.body_len as u64, meta.properties);
        if let Some(n) = w.finish() {
            c.olen += n;
        }
        c.writing = Some(Writing { pend: p, offset: 0, len: meta.body_len });
    }
}

/// A delivery is written.
fn delivered(c: &mut Conn, p: Pend) {
    match p.kind {
        Kind::Deliver => c.written += 1,
        // Returned messages are ours until written.
        Kind::Return => {
            STORE.free(p.handle);
        }
        _ => {}
    }
    if p.no_ack && c.alen < PENDING {
        c.acks[c.alen] = (p.channel, p.tag);
        c.alen += 1;
    }
}

/// Something to write that will not be written.
fn dropped(c: &mut Conn, p: Pend) {
    match p.kind {
        Kind::Deliver => c.written += 1,
        Kind::Return => {
            STORE.free(p.handle);
        }
        _ => {}
    }
}

// ---- Input -----------------------------------------------------------------

fn input(k: usize, c: &mut Conn) {
    loop {
        if c.phase == Phase::Header {
            if c.ilen < 8 {
                return;
            }
            if inb(k)[..8] != PROTOCOL_HEADER {
                // Not AMQP 0-9-1: say what we speak and close.
                c.ctl[..8].copy_from_slice(&PROTOCOL_HEADER);
                c.clen = 8;
                c.phase = Phase::Ending;
                return;
            }
            consume(k, c, 8);
            start(c);
            c.phase = Phase::Start;
            continue;
        }
        if !matches!(c.phase, Phase::Start | Phase::Tune | Phase::Open | Phase::Running | Phase::Closing) {
            return;
        }
        if c.wait.is_some() || c.retry.is_some() || c.sync > 0 || c.broker_full || c.stalled || CTL_MAX - c.clen < CONTROL_ROOM {
            return;
        }
        // SAFETY: the buffer is not written while this frame is handled.
        let buf: &'static [u8] = unsafe { &(&(*core::ptr::addr_of!(INB)))[k][..c.ilen] };
        let (f, n) = match parse_frame(buf, c.frame_max) {
            Ok(Some(x)) => x,
            Ok(None) => return,
            Err(e) => {
                c.ilen = 0;
                connection_error(c, e.code(), 0, 0);
                return;
            }
        };
        match frame(c, f.kind, f.channel, f.payload) {
            Step::Next => consume(k, c, n),
            Step::Hold => return,
        }
    }
}

fn consume(k: usize, c: &mut Conn, n: usize) {
    inb(k).copy_within(n..c.ilen, 0);
    c.ilen -= n;
}

fn start(c: &mut Conn) {
    let mut props = [0u8; 512];
    let mut w = Writer::new(&mut props);
    w.table(|w| {
        w.field_str(b"product", b"Stage amqpd");
        w.field_str(b"version", b"0.1");
        w.field_str(b"platform", b"Stage (RISC-V)");
        w.field_table(b"capabilities", |w| {
            w.field_bool(b"basic.nack", true);
            w.field_bool(b"consumer_cancel_notify", true);
            w.field_bool(b"per_consumer_qos", true);
        });
    });
    let n = w.finish().unwrap_or(4);
    method(c, 0, &Method::ConnectionStart { server_properties: Table(&props[4..n]), mechanisms: b"PLAIN", locales: b"en_US" });
}

/// Is `response` (PLAIN: `\0user\0password`) a known user?
fn login(response: &[u8]) -> bool {
    let mut parts = response.split(|&b| b == 0);
    let (_authz, user, pass) = (parts.next(), parts.next(), parts.next());
    let (Some(user), Some(pass), None) = (user, pass, parts.next()) else { return false };
    crate::users::check(user, pass)
}

fn frame(c: &mut Conn, kind: u8, ch: u16, payload: &[u8]) -> Step {
    if kind == FRAME_HEARTBEAT {
        return Step::Next;
    }
    if c.phase == Phase::Closing {
        // Only the answer to our close counts now.
        if kind == FRAME_METHOD && ch == 0 {
            match Method::decode(payload) {
                Ok(Method::ConnectionCloseOk) => c.phase = Phase::Ending,
                Ok(Method::ConnectionClose { .. }) => {
                    method(c, 0, &Method::ConnectionCloseOk);
                    c.phase = Phase::Ending;
                }
                _ => {}
            }
        }
        return Step::Next;
    }
    if kind == FRAME_METHOD {
        let m = match Method::decode(payload) {
            Ok(m) => m,
            Err(e) => {
                connection_error(c, e.code(), 0, 0);
                return Step::Next;
            }
        };
        if ch == 0 {
            return connection_method(c, m);
        }
        if c.phase != Phase::Running {
            connection_error(c, code::COMMAND_INVALID, 0, 0);
            return Step::Next;
        }
        return channel_method(c, ch, m);
    }
    if c.phase != Phase::Running || ch == 0 || ch > c.channel_max {
        connection_error(c, code::UNEXPECTED_FRAME, 0, 0);
        return Step::Next;
    }
    match c.channels[ch as usize - 1].state {
        // Content for a channel we are closing: drop it.
        Chan::Closing => return Step::Next,
        Chan::Closed => {
            connection_error(c, code::CHANNEL_ERROR, 0, 0);
            return Step::Next;
        }
        Chan::Open => {}
    }
    match kind {
        FRAME_HEADER => header(c, ch, payload),
        FRAME_BODY => body(c, ch, payload),
        _ => {
            connection_error(c, code::FRAME_ERROR, 0, 0);
            Step::Next
        }
    }
}

fn connection_method(c: &mut Conn, m: Method) -> Step {
    let (class, id) = m.id();
    match (c.phase, m) {
        (Phase::Start, Method::ConnectionStartOk { mechanism, response, .. }) => {
            if mechanism != b"PLAIN" || !login(response) {
                connection_error(c, code::ACCESS_REFUSED, class, id);
                return Step::Next;
            }
            method(c, 0, &Method::ConnectionTune { channel_max: CHANNEL_MAX, frame_max: FRAME_MIN as u32, heartbeat: HEARTBEAT });
            c.phase = Phase::Tune;
        }
        (Phase::Tune, Method::ConnectionTuneOk { channel_max, frame_max, heartbeat }) => {
            c.heartbeat = heartbeat.min(HEARTBEAT) as u64 * c.timebase;
            let fm = if frame_max == 0 { FRAME_MIN } else { frame_max as usize };
            if fm != FRAME_MIN {
                // We offered 4096, the smallest any peer must take.
                connection_error(c, code::NOT_ALLOWED, class, id);
                return Step::Next;
            }
            c.channel_max = if channel_max == 0 { CHANNEL_MAX } else { channel_max.min(CHANNEL_MAX) };
            c.phase = Phase::Open;
        }
        (Phase::Open, Method::ConnectionOpen { vhost }) => {
            if vhost != b"/" {
                connection_error(c, code::INVALID_PATH, class, id);
                return Step::Next;
            }
            method(c, 0, &Method::ConnectionOpenOk);
            c.phase = Phase::Running;
        }
        (_, Method::ConnectionClose { .. }) => {
            method(c, 0, &Method::ConnectionCloseOk);
            c.phase = Phase::Ending;
        }
        _ => connection_error(c, code::COMMAND_INVALID, class, id),
    }
    Step::Next
}

fn channel_method(c: &mut Conn, ch: u16, m: Method) -> Step {
    let (class, id) = m.id();
    if ch > c.channel_max {
        connection_error(c, code::CHANNEL_ERROR, class, id);
        return Step::Next;
    }
    let chan = &c.channels[ch as usize - 1];
    match chan.state {
        Chan::Closed => {
            if matches!(m, Method::ChannelOpen) {
                return if ask(c, Request::OpenChannel { channel: ch as u64 }, Asked::OpenChannel(ch)) { Step::Next } else { Step::Hold };
            }
            connection_error(c, code::CHANNEL_ERROR, class, id);
            return Step::Next;
        }
        Chan::Closing => {
            return match m {
                Method::ChannelCloseOk => close_channel(c, ch, false),
                Method::ChannelClose { .. } => close_channel(c, ch, true),
                _ => Step::Next,
            };
        }
        Chan::Open => {}
    }
    if !matches!(chan.publish, Pub::None) {
        // A method in the middle of a message's content.
        connection_error(c, code::UNEXPECTED_FRAME, class, id);
        return Step::Next;
    }
    let chw = ch as u64;
    match m {
        Method::ChannelOpen => {
            connection_error(c, code::CHANNEL_ERROR, class, id);
            Step::Next
        }
        Method::ChannelClose { .. } => close_channel(c, ch, true),
        Method::ChannelFlow { active } => {
            if !one_way(c, Request::Flow { channel: chw, active: active as u64 }) {
                return Step::Hold;
            }
            method(c, ch, &Method::ChannelFlowOk { active });
            Step::Next
        }
        Method::ExchangeDeclare { exchange, kind, passive, durable, no_wait, .. } => {
            let flags = flag(passive, EXCHANGE_PASSIVE) | flag(durable, EXCHANGE_DURABLE);
            ask_names(c, &[exchange, kind], Asked::Exchange { ch, declare: true, no_wait }, |names| Request::DeclareExchange { passive: flags, names })
        }
        Method::ExchangeDelete { exchange, if_unused, no_wait } => {
            ask_names(c, &[exchange], Asked::Exchange { ch, declare: false, no_wait }, |names| Request::DeleteExchange { if_unused: if_unused as u64, names })
        }
        Method::QueueDeclare { queue, passive, durable, exclusive, auto_delete, no_wait, .. } => {
            let flags = flag(passive, QUEUE_PASSIVE) | flag(durable, QUEUE_DURABLE) | flag(exclusive, QUEUE_EXCLUSIVE) | flag(auto_delete, QUEUE_AUTO_DELETE);
            ask_names(c, &[queue], Asked::DeclareQueue { ch, no_wait }, |names| Request::DeclareQueue { flags, names })
        }
        Method::QueueBind { queue, exchange, key, no_wait, .. } => ask_names(c, &[queue, exchange, key], Asked::Bind { ch, bind: true, no_wait }, |names| Request::Bind { names }),
        Method::QueueUnbind { queue, exchange, key, .. } => ask_names(c, &[queue, exchange, key], Asked::Bind { ch, bind: false, no_wait: false }, |names| Request::Unbind { names }),
        Method::QueuePurge { queue, no_wait } => ask_names(c, &[queue], Asked::Purge { ch, no_wait }, |names| Request::Purge { names }),
        Method::QueueDelete { queue, if_unused, if_empty, no_wait } => {
            let flags = flag(if_unused, DELETE_IF_UNUSED) | flag(if_empty, DELETE_IF_EMPTY);
            ask_names(c, &[queue], Asked::DeleteQueue { ch, no_wait }, |names| Request::DeleteQueue { flags, names })
        }
        Method::BasicQos { prefetch_size: 1.., .. } => {
            connection_error(c, code::NOT_IMPLEMENTED, class, id);
            Step::Next
        }
        Method::BasicQos { prefetch_count, .. } => {
            if !one_way(c, Request::Qos { channel: chw, prefetch: prefetch_count as u64 }) {
                return Step::Hold;
            }
            method(c, ch, &Method::BasicQosOk);
            Step::Next
        }
        Method::BasicConsume { queue, tag, no_ack, exclusive, no_wait, .. } => {
            if c.consumers.iter().all(|x| x.used) {
                channel_error(c, ch, code::RESOURCE_ERROR, class, id);
                return Step::Next;
            }
            ask_names(c, &[queue, tag], Asked::Consume { ch, no_ack, no_wait }, |names| Request::Consume { channel: chw, exclusive: exclusive as u64, names })
        }
        Method::BasicCancel { tag, no_wait } => {
            c.ctx.set(tag);
            ask_names(c, &[tag], Asked::Cancel { ch, no_wait }, |names| Request::Cancel { channel: chw, names })
        }
        Method::BasicPublish { immediate: true, .. } => {
            // As RabbitMQ.
            connection_error(c, code::NOT_IMPLEMENTED, class, id);
            Step::Next
        }
        Method::ConfirmSelect { no_wait } => {
            c.channels[ch as usize - 1].confirm = true;
            if !no_wait {
                method(c, ch, &Method::ConfirmSelectOk);
            }
            Step::Next
        }
        Method::BasicPublish { exchange, key, mandatory, .. } => {
            let chan = &mut c.channels[ch as usize - 1];
            chan.exchange.set(exchange);
            chan.key.set(key);
            chan.mandatory = mandatory;
            chan.publish = Pub::Method;
            Step::Next
        }
        Method::BasicGet { queue, no_ack } => ask_names(c, &[queue], Asked::Get { ch, no_ack }, |names| Request::Get { channel: chw, names }),
        Method::BasicAck { delivery_tag, multiple } => {
            if one_way(c, Request::Ack { channel: chw, tag: delivery_tag, multiple: multiple as u64 }) {
                Step::Next
            } else {
                Step::Hold
            }
        }
        Method::BasicReject { delivery_tag, requeue } => {
            if one_way(c, Request::Nack { channel: chw, tag: delivery_tag, multiple: 0, requeue: requeue as u64 }) {
                Step::Next
            } else {
                Step::Hold
            }
        }
        Method::BasicNack { delivery_tag, multiple, requeue } => {
            if one_way(c, Request::Nack { channel: chw, tag: delivery_tag, multiple: multiple as u64, requeue: requeue as u64 }) {
                Step::Next
            } else {
                Step::Hold
            }
        }
        Method::BasicRecover { .. } => {
            if ask(c, Request::Recover { channel: chw }, Asked::Recover { ch, reply: true }) {
                Step::Next
            } else {
                Step::Hold
            }
        }
        Method::BasicRecoverAsync { .. } => {
            if ask(c, Request::Recover { channel: chw }, Asked::Recover { ch, reply: false }) {
                Step::Next
            } else {
                Step::Hold
            }
        }
        _ => {
            connection_error(c, code::NOT_IMPLEMENTED, class, id);
            Step::Next
        }
    }
}

fn flag(on: bool, f: u64) -> u64 {
    if on {
        f
    } else {
        0
    }
}

fn close_channel(c: &mut Conn, ch: u16, client: bool) -> Step {
    c.channels[ch as usize - 1].publish = Pub::None;
    if ask(c, Request::CloseChannel { channel: ch as u64 }, Asked::CloseChannel { ch, client }) {
        Step::Next
    } else {
        Step::Hold
    }
}

fn header(c: &mut Conn, ch: u16, payload: &[u8]) -> Step {
    if !matches!(c.channels[ch as usize - 1].publish, Pub::Method) {
        connection_error(c, code::UNEXPECTED_FRAME, 0, 0);
        return Step::Next;
    }
    let h = match ContentHeader::decode(payload) {
        Ok(h) => h,
        Err(e) => {
            connection_error(c, e.code(), 0, 0);
            return Step::Next;
        }
    };
    if h.body_size > MAX_BODY as u64 {
        channel_error(c, ch, code::CONTENT_TOO_LARGE, 60, 40);
        return Step::Next;
    }
    let chan = &c.channels[ch as usize - 1];
    match STORE.begin(chan.exchange.get(), chan.key.get(), h.properties, h.body_size as usize) {
        Ok(w) => {
            if h.body_size == 0 {
                c.channels[ch as usize - 1].publish = Pub::None;
                publish(c, ch, w)
            } else {
                c.channels[ch as usize - 1].publish = Pub::Body(w);
                Step::Next
            }
        }
        Err(StoreError::Full) => {
            // Wait for room: the broker says when there is (a tick looks
            // again too).
            if !one_way(c, Request::Stalled {}) {
                return Step::Hold;
            }
            c.stalled = true;
            Step::Hold
        }
        Err(StoreError::TooLarge) => {
            channel_error(c, ch, code::CONTENT_TOO_LARGE, 60, 40);
            Step::Next
        }
    }
}

fn body(c: &mut Conn, ch: u16, payload: &[u8]) -> Step {
    let chan = &mut c.channels[ch as usize - 1];
    let Pub::Body(w) = &mut chan.publish else {
        connection_error(c, code::UNEXPECTED_FRAME, 0, 0);
        return Step::Next;
    };
    if payload.len() > w.left() {
        connection_error(c, code::FRAME_ERROR, 0, 0);
        return Step::Next;
    }
    w.write(payload);
    if w.left() > 0 {
        return Step::Next;
    }
    let Pub::Body(w) = core::mem::replace(&mut chan.publish, Pub::None) else { unreachable!() };
    publish(c, ch, w)
}

/// A whole message is in the store: give it to the broker.
fn publish(c: &mut Conn, ch: u16, w: MessageWriter<'static, CHUNKS>) -> Step {
    let Some(handle) = w.finish() else {
        connection_error(c, code::INTERNAL_ERROR, 0, 0);
        return Step::Next;
    };
    let a = Asked::Publish { ch, handle };
    if !ask(c, Request::Publish { channel: ch as u64, handle: handle.0 as u64 }, a) {
        // Asked again once the broker's mailbox has room.
        c.retry = Some(a);
    }
    Step::Next
}

// ---- Answers ---------------------------------------------------------------

fn answered(c: &mut Conn, asked: Asked, d: &Delivery) {
    if asked == Asked::Bye {
        return finish(c);
    }
    if d.kind == kind::BROKEN {
        // The broker died; the main actor ends this connection too.
        if let Asked::Publish { handle, .. } = asked {
            STORE.free(handle);
        }
        return connection_error(c, code::INTERNAL_ERROR, 0, 0);
    }
    // SAFETY: the payload belongs to this delivery; it is used before the
    // next one.
    let payload = unsafe { d.payload() };
    let a = match Answer::decode(d, payload) {
        Ok(a) => a,
        Err(_) => return connection_error(c, code::INTERNAL_ERROR, 0, 0),
    };
    if !matches!(c.phase, Phase::Running) {
        // Closing: a publish that went through still needs its handle let
        // go if no queue took it.
        if let (Asked::Publish { handle, .. }, Answer::Ok { a: 0, .. } | Answer::Refused { .. }) = (asked, a) {
            STORE.free(handle);
        }
        return;
    }
    let refused = match a {
        Answer::Refused { code } => Some(code as u16),
        _ => None,
    };
    match asked {
        Asked::OpenChannel(ch) => match refused {
            None => {
                c.channels[ch as usize - 1].state = Chan::Open;
                method(c, ch, &Method::ChannelOpenOk);
            }
            Some(code) => connection_error(c, code, 20, 10),
        },
        Asked::CloseChannel { ch, client } => {
            c.channels[ch as usize - 1] = CHANNEL;
            // Deliveries still waiting for it went back to their queues.
            drop_pending(c, ch);
            for x in c.consumers.iter_mut().filter(|x| x.used && x.channel == ch) {
                x.used = false;
            }
            if client {
                method(c, ch, &Method::ChannelCloseOk);
            }
        }
        Asked::Exchange { ch, declare, no_wait } => match refused {
            None if no_wait => {}
            None if declare => method(c, ch, &Method::ExchangeDeclareOk),
            None => method(c, ch, &Method::ExchangeDeleteOk),
            Some(code) => channel_error(c, ch, code, 40, if declare { 10 } else { 20 }),
        },
        Asked::DeclareQueue { ch, no_wait } => match a {
            Answer::Ok { a: messages, b: consumers, name, .. } => {
                if !no_wait {
                    let q = unpack::<1>(name).map_or(&[][..], |[q]| q);
                    method(c, ch, &Method::QueueDeclareOk { queue: q, message_count: messages as u32, consumer_count: consumers as u32 });
                }
            }
            _ => channel_error(c, ch, refused.unwrap_or(code::INTERNAL_ERROR), 50, 10),
        },
        Asked::Bind { ch, bind, no_wait } => match refused {
            None if no_wait => {}
            None if bind => method(c, ch, &Method::QueueBindOk),
            None => method(c, ch, &Method::QueueUnbindOk),
            Some(code) => channel_error(c, ch, code, 50, if bind { 20 } else { 50 }),
        },
        Asked::Purge { ch, no_wait } => match a {
            Answer::Ok { a: n, .. } if !no_wait => method(c, ch, &Method::QueuePurgeOk { message_count: n as u32 }),
            Answer::Ok { .. } => {}
            _ => channel_error(c, ch, refused.unwrap_or(code::INTERNAL_ERROR), 50, 30),
        },
        Asked::DeleteQueue { ch, no_wait } => match a {
            Answer::Ok { a: n, .. } if !no_wait => method(c, ch, &Method::QueueDeleteOk { message_count: n as u32 }),
            Answer::Ok { .. } => {}
            _ => channel_error(c, ch, refused.unwrap_or(code::INTERNAL_ERROR), 50, 40),
        },
        Asked::Consume { ch, no_ack, no_wait } => match a {
            Answer::Ok { a: id, name, .. } => {
                let t = unpack::<1>(name).map_or(&[][..], |[t]| t);
                if let Some(x) = c.consumers.iter_mut().find(|x| !x.used) {
                    let mut tag = SHORT;
                    tag.set(t);
                    *x = Consumer { used: true, channel: ch, id: id as u16, no_ack, tag };
                }
                if !no_wait {
                    method(c, ch, &Method::BasicConsumeOk { tag: t });
                }
            }
            _ => channel_error(c, ch, refused.unwrap_or(code::INTERNAL_ERROR), 60, 20),
        },
        Asked::Cancel { ch, no_wait } => {
            if let Answer::Ok { a: id, .. } = a {
                if id != NONE {
                    cancelled(c, ch, id as u16);
                }
            }
            if !no_wait {
                let t = c.ctx;
                method(c, ch, &Method::BasicCancelOk { tag: t.get() });
            }
        }
        Asked::Publish { ch, handle } => match a {
            Answer::Ok { a: queues, .. } => {
                let chan = &mut c.channels[ch as usize - 1];
                let returned = queues == 0 && chan.mandatory;
                let seq = chan.confirm.then(|| {
                    chan.seq += 1;
                    chan.seq
                });
                if returned {
                    push(c, Pend { kind: Kind::Return, channel: ch, consumer: 0, tag: code::NO_ROUTE as u64, handle, redelivered: false, remaining: 0, no_ack: false });
                } else if queues == 0 {
                    // No queue took it, and nobody wants it back.
                    STORE.free(handle);
                }
                match seq {
                    // The confirm comes after the return.
                    Some(seq) if returned => push(c, Pend { kind: Kind::Confirm, channel: ch, consumer: 0, tag: seq, handle, redelivered: false, remaining: 0, no_ack: false }),
                    Some(seq) => method(c, ch, &Method::BasicAck { delivery_tag: seq, multiple: false }),
                    None => {}
                }
            }
            Answer::Refused { code } if code == FULL => c.retry = Some(asked),
            _ => {
                STORE.free(handle);
                channel_error(c, ch, refused.unwrap_or(code::INTERNAL_ERROR), 60, 40);
            }
        },
        Asked::Get { ch, no_ack } => match a {
            Answer::Ok { a: tag, b: handle, c: redelivered, d: remaining, .. } => {
                push(c, Pend { kind: Kind::Get, channel: ch, consumer: 0, tag, handle: Handle(handle as u32), redelivered: redelivered != 0, remaining: remaining as u32, no_ack });
            }
            Answer::Empty {} => method(c, ch, &Method::BasicGetEmpty),
            _ => channel_error(c, ch, refused.unwrap_or(code::INTERNAL_ERROR), 60, 70),
        },
        Asked::Recover { ch, reply } => match refused {
            None if reply => method(c, ch, &Method::BasicRecoverOk),
            None => {}
            Some(code) => channel_error(c, ch, code, 60, 110),
        },
        Asked::Bye => {}
    }
}

/// A tick: send a heartbeat if we have been quiet for half the interval;
/// a client quiet for two intervals is gone.
fn beat(c: &mut Conn) {
    if c.heartbeat == 0 || !matches!(c.phase, Phase::Open | Phase::Running | Phase::Closing) {
        return;
    }
    let now = rt::time();
    if now.saturating_sub(c.last_in) > 2 * c.heartbeat {
        (c.olen, c.clen) = (0, 0);
        abandon(c);
        c.phase = Phase::Ending;
        return;
    }
    if now.saturating_sub(c.last_out) >= c.heartbeat / 2 && c.clen + 8 <= CTL_MAX {
        c.ctl[c.clen..c.clen + 8].copy_from_slice(&[FRAME_HEARTBEAT, 0, 0, 0, 0, 0, 0, amqp::wire::FRAME_END]);
        c.clen += 8;
        // Counted as sent once it is handed to the stack.
        c.last_out = now;
    }
}

/// Forget the waiting deliveries of channel `ch`.
fn drop_pending(c: &mut Conn, ch: u16) {
    let mut kept = 0;
    for i in 0..c.plen {
        let p = c.pending[(c.phead + i) % PENDING];
        if p.channel == ch {
            if p.kind != Kind::Deliver {
                c.sync -= 1;
            }
            dropped(c, p);
        } else {
            c.pending[(c.phead + kept) % PENDING] = p;
            kept += 1;
        }
    }
    c.plen = kept;
}

/// Consumer `id` is gone: deliveries for it still waiting go back.
fn cancelled(c: &mut Conn, ch: u16, id: u16) {
    for x in c.consumers.iter_mut().filter(|x| x.used && x.channel == ch && x.id == id) {
        x.used = false;
    }
    // `fill` gives back what is still pending for it as it comes.
}

// ---- Errors ----------------------------------------------------------------

fn text(code: u16) -> &'static [u8] {
    match code {
        code::CONTENT_TOO_LARGE => b"CONTENT_TOO_LARGE",
        code::NO_ROUTE => b"NO_ROUTE",
        code::INVALID_PATH => b"INVALID_PATH",
        code::ACCESS_REFUSED => b"ACCESS_REFUSED",
        code::NOT_FOUND => b"NOT_FOUND",
        code::RESOURCE_LOCKED => b"RESOURCE_LOCKED",
        code::PRECONDITION_FAILED => b"PRECONDITION_FAILED",
        code::FRAME_ERROR => b"FRAME_ERROR",
        code::SYNTAX_ERROR => b"SYNTAX_ERROR",
        code::COMMAND_INVALID => b"COMMAND_INVALID",
        code::CHANNEL_ERROR => b"CHANNEL_ERROR",
        code::UNEXPECTED_FRAME => b"UNEXPECTED_FRAME",
        code::RESOURCE_ERROR => b"RESOURCE_ERROR",
        code::NOT_ALLOWED => b"NOT_ALLOWED",
        code::NOT_IMPLEMENTED => b"NOT_IMPLEMENTED",
        _ => b"INTERNAL_ERROR",
    }
}

/// A soft error: close the channel.
fn channel_error(c: &mut Conn, ch: u16, code: u16, class: u16, id: u16) {
    if code::is_hard(code) {
        return connection_error(c, code, class, id);
    }
    let chan = &mut c.channels[ch as usize - 1];
    chan.publish = Pub::None;
    chan.state = Chan::Closing;
    method(c, ch, &Method::ChannelClose { code, text: text(code), class, method: id });
}

/// A hard error: close the connection.
fn connection_error(c: &mut Conn, code: u16, class: u16, id: u16) {
    if matches!(c.phase, Phase::Closing | Phase::Ending | Phase::Bye | Phase::Idle) {
        return;
    }
    for ch in c.channels.iter_mut() {
        ch.publish = Pub::None;
    }
    method(c, 0, &Method::ConnectionClose { code, text: text(code), class, method: id });
    c.phase = Phase::Closing;
}
