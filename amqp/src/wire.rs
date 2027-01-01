//! The AMQP 0-9-1 wire format: frames, field tables, content headers and
//! the methods `amqpd` speaks, encoded and decoded without allocation.
//!
//! A frame is `type (1) channel (2) size (4) payload (size) 0xCE`. A
//! message is a `basic.publish` (or `basic.deliver`, `basic.get-ok`,
//! `basic.return`) method frame, a content header frame with the body's
//! size and its properties, and body frames until the size is reached.
//!
//! Everything a peer sends is checked: a truncated argument list, a bad
//! frame end or a frame over the agreed size is an [`Error`], never a
//! panic, since the connection actor parses bytes from the network.

/// What a client sends first: `AMQP` 0 0 9 1.
pub const PROTOCOL_HEADER: [u8; 8] = *b"AMQP\x00\x00\x09\x01";

pub const FRAME_METHOD: u8 = 1;
pub const FRAME_HEADER: u8 = 2;
pub const FRAME_BODY: u8 = 3;
pub const FRAME_HEARTBEAT: u8 = 8;
pub const FRAME_END: u8 = 0xCE;

/// Type, channel and size before the payload, and the end byte after it.
pub const FRAME_OVERHEAD: usize = 8;

/// The smallest frame-max a peer may agree to, and the one `amqpd` uses.
pub const FRAME_MIN: usize = 4096;

/// The class of `basic`, which content headers name.
pub const CLASS_BASIC: u16 = 60;

/// Reply codes (the specification's constants).
pub mod code {
    pub const REPLY_SUCCESS: u16 = 200;
    pub const CONTENT_TOO_LARGE: u16 = 311;
    pub const NO_ROUTE: u16 = 312;
    pub const NO_CONSUMERS: u16 = 313;
    pub const CONNECTION_FORCED: u16 = 320;
    pub const INVALID_PATH: u16 = 402;
    pub const ACCESS_REFUSED: u16 = 403;
    pub const NOT_FOUND: u16 = 404;
    pub const RESOURCE_LOCKED: u16 = 405;
    pub const PRECONDITION_FAILED: u16 = 406;
    pub const FRAME_ERROR: u16 = 501;
    pub const SYNTAX_ERROR: u16 = 502;
    pub const COMMAND_INVALID: u16 = 503;
    pub const CHANNEL_ERROR: u16 = 504;
    pub const UNEXPECTED_FRAME: u16 = 505;
    pub const RESOURCE_ERROR: u16 = 506;
    pub const NOT_ALLOWED: u16 = 530;
    pub const NOT_IMPLEMENTED: u16 = 540;
    pub const INTERNAL_ERROR: u16 = 541;

    /// Whether `c` closes the whole connection (a "hard" error) rather
    /// than one channel.
    pub fn is_hard(c: u16) -> bool {
        matches!(c, CONNECTION_FORCED | INVALID_PATH | FRAME_ERROR | SYNTAX_ERROR | COMMAND_INVALID | CHANNEL_ERROR | UNEXPECTED_FRAME | RESOURCE_ERROR | NOT_ALLOWED | NOT_IMPLEMENTED | INTERNAL_ERROR)
    }
}

/// Why bytes could not be decoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// A frame larger than the agreed frame-max.
    FrameTooLarge,
    /// The byte after a frame's payload is not 0xCE.
    BadFrameEnd,
    /// Arguments end before the method or header does.
    Truncated,
    /// A value no peer may send (an unknown field type, a header for
    /// another class).
    BadValue,
}

impl Error {
    /// The reply code to close the connection with.
    pub fn code(self) -> u16 {
        match self {
            Error::FrameTooLarge | Error::BadFrameEnd => code::FRAME_ERROR,
            Error::Truncated | Error::BadValue => code::SYNTAX_ERROR,
        }
    }
}

/// One frame, borrowing its payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Frame<'a> {
    pub kind: u8,
    pub channel: u16,
    pub payload: &'a [u8],
}

/// The first frame in `buf`, and how many bytes it takes; `Ok(None)` if
/// `buf` holds only part of one. `frame_max` counts the whole frame.
pub fn parse_frame(buf: &[u8], frame_max: usize) -> Result<Option<(Frame<'_>, usize)>, Error> {
    if buf.len() < 7 {
        return Ok(None);
    }
    let size = u32::from_be_bytes([buf[3], buf[4], buf[5], buf[6]]) as usize;
    if size > frame_max.saturating_sub(FRAME_OVERHEAD) {
        return Err(Error::FrameTooLarge);
    }
    let len = size + FRAME_OVERHEAD;
    if buf.len() < len {
        return Ok(None);
    }
    if buf[len - 1] != FRAME_END {
        return Err(Error::BadFrameEnd);
    }
    let f = Frame { kind: buf[0], channel: u16::from_be_bytes([buf[1], buf[2]]), payload: &buf[7..len - 1] };
    Ok(Some((f, len)))
}

// ---- Reading ---------------------------------------------------------------

/// Reads arguments in order, failing with [`Error::Truncated`] past the
/// end.
#[derive(Clone, Copy, Debug)]
pub struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    pub fn new(buf: &'a [u8]) -> Reader<'a> {
        Reader { buf, pos: 0 }
    }

    pub fn rest(&self) -> &'a [u8] {
        &self.buf[self.pos..]
    }

    pub fn bytes(&mut self, n: usize) -> Result<&'a [u8], Error> {
        let end = self.pos.checked_add(n).ok_or(Error::Truncated)?;
        let b = self.buf.get(self.pos..end).ok_or(Error::Truncated)?;
        self.pos = end;
        Ok(b)
    }

    pub fn u8(&mut self) -> Result<u8, Error> {
        Ok(self.bytes(1)?[0])
    }

    pub fn u16(&mut self) -> Result<u16, Error> {
        Ok(u16::from_be_bytes(self.bytes(2)?.try_into().unwrap()))
    }

    pub fn u32(&mut self) -> Result<u32, Error> {
        Ok(u32::from_be_bytes(self.bytes(4)?.try_into().unwrap()))
    }

    pub fn u64(&mut self) -> Result<u64, Error> {
        Ok(u64::from_be_bytes(self.bytes(8)?.try_into().unwrap()))
    }

    pub fn shortstr(&mut self) -> Result<&'a [u8], Error> {
        let n = self.u8()? as usize;
        self.bytes(n)
    }

    pub fn longstr(&mut self) -> Result<&'a [u8], Error> {
        let n = self.u32()? as usize;
        self.bytes(n)
    }

    /// A field table, checked to be well formed.
    pub fn table(&mut self) -> Result<Table<'a>, Error> {
        let t = Table(self.longstr()?);
        for e in t.iter() {
            e?;
        }
        Ok(t)
    }

    /// One octet of packed bits, least significant first.
    pub fn bits<const N: usize>(&mut self) -> Result<[bool; N], Error> {
        let b = self.u8()?;
        Ok(core::array::from_fn(|i| b >> i & 1 != 0))
    }
}

/// A field table, kept as its bytes (without the length).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Table<'a>(pub &'a [u8]);

/// A field value; kinds `amqpd` never looks inside are `Other`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Value<'a> {
    Bool(bool),
    Int(i64),
    Str(&'a [u8]),
    Table(Table<'a>),
    Other,
}

impl<'a> Table<'a> {
    pub const EMPTY: Table<'static> = Table(&[]);

    /// The entries, in order; an `Err` for a malformed one ends the walk.
    pub fn iter(&self) -> impl Iterator<Item = Result<(&'a [u8], Value<'a>), Error>> + 'a {
        let mut r = Reader::new(self.0);
        let mut failed = false;
        core::iter::from_fn(move || {
            if failed || r.rest().is_empty() {
                return None;
            }
            let e = (|| {
                let k = r.shortstr()?;
                Ok((k, value(&mut r)?))
            })();
            failed = e.is_err();
            Some(e)
        })
    }

    /// The value under `key`, if the table has it.
    pub fn get(&self, key: &[u8]) -> Option<Value<'a>> {
        self.iter().map_while(Result::ok).find(|(k, _)| *k == key).map(|(_, v)| v)
    }
}

fn value<'a>(r: &mut Reader<'a>) -> Result<Value<'a>, Error> {
    Ok(match r.u8()? {
        b't' => Value::Bool(r.u8()? != 0),
        b'b' => Value::Int(r.u8()? as i8 as i64),
        b'B' => Value::Int(r.u8()? as i64),
        b's' | b'U' => Value::Int(r.u16()? as i16 as i64),
        b'u' => Value::Int(r.u16()? as i64),
        b'I' => Value::Int(r.u32()? as i32 as i64),
        b'i' => Value::Int(r.u32()? as i64),
        b'l' | b'L' => Value::Int(r.u64()? as i64),
        b'T' => Value::Int(r.u64()? as i64),
        b'f' => {
            r.bytes(4)?;
            Value::Other
        }
        b'd' => {
            r.bytes(8)?;
            Value::Other
        }
        b'D' => {
            r.bytes(5)?;
            Value::Other
        }
        b'S' => Value::Str(r.longstr()?),
        b'x' => {
            r.longstr()?;
            Value::Other
        }
        b'F' => Value::Table(r.table()?),
        b'A' => {
            let mut a = Reader::new(r.longstr()?);
            while !a.rest().is_empty() {
                value(&mut a)?;
            }
            Value::Other
        }
        b'V' => Value::Other,
        _ => return Err(Error::BadValue),
    })
}

// ---- Writing ---------------------------------------------------------------

/// Writes into a fixed buffer. Running out of room sets a flag instead
/// of panicking; [`Writer::finish`] reports it.
pub struct Writer<'a> {
    buf: &'a mut [u8],
    pos: usize,
    overflow: bool,
}

impl<'a> Writer<'a> {
    pub fn new(buf: &'a mut [u8]) -> Writer<'a> {
        Writer { buf, pos: 0, overflow: false }
    }

    /// Bytes written so far.
    pub fn len(&self) -> usize {
        self.pos
    }

    pub fn is_empty(&self) -> bool {
        self.pos == 0
    }

    /// The length written, or `None` if something did not fit.
    pub fn finish(&self) -> Option<usize> {
        (!self.overflow).then_some(self.pos)
    }

    pub fn written(&self) -> &[u8] {
        &self.buf[..self.pos]
    }

    pub fn put(&mut self, b: &[u8]) {
        match self.buf.get_mut(self.pos..self.pos + b.len()) {
            Some(d) if !self.overflow => {
                d.copy_from_slice(b);
                self.pos += b.len();
            }
            _ => self.overflow = true,
        }
    }

    pub fn u8(&mut self, v: u8) {
        self.put(&[v]);
    }

    pub fn u16(&mut self, v: u16) {
        self.put(&v.to_be_bytes());
    }

    pub fn u32(&mut self, v: u32) {
        self.put(&v.to_be_bytes());
    }

    pub fn u64(&mut self, v: u64) {
        self.put(&v.to_be_bytes());
    }

    /// A short string; one over 255 bytes is an overflow.
    pub fn shortstr(&mut self, s: &[u8]) {
        if s.len() > 255 {
            self.overflow = true;
            return;
        }
        self.u8(s.len() as u8);
        self.put(s);
    }

    pub fn longstr(&mut self, s: &[u8]) {
        self.u32(s.len() as u32);
        self.put(s);
    }

    pub fn bits(&mut self, bits: &[bool]) {
        self.u8(bits.iter().enumerate().fold(0, |b, (i, &on)| b | (on as u8) << i));
    }

    /// Patch a big-endian u32 at `at` (a length written afterwards).
    fn patch_u32(&mut self, at: usize, v: u32) {
        if !self.overflow {
            self.buf[at..at + 4].copy_from_slice(&v.to_be_bytes());
        }
    }

    /// A field table whose entries `f` writes with the `field_*` methods.
    pub fn table(&mut self, f: impl FnOnce(&mut Writer)) {
        let at = self.pos;
        self.u32(0);
        f(self);
        let n = self.pos.saturating_sub(at + 4);
        self.patch_u32(at, n as u32);
    }

    /// A table kept as bytes (one that was read).
    pub fn raw_table(&mut self, t: Table) {
        self.longstr(t.0);
    }

    pub fn field_str(&mut self, key: &[u8], v: &[u8]) {
        self.shortstr(key);
        self.u8(b'S');
        self.longstr(v);
    }

    pub fn field_bool(&mut self, key: &[u8], v: bool) {
        self.shortstr(key);
        self.u8(b't');
        self.u8(v as u8);
    }

    pub fn field_int(&mut self, key: &[u8], v: i64) {
        self.shortstr(key);
        self.u8(b'l');
        self.u64(v as u64);
    }

    pub fn field_table(&mut self, key: &[u8], f: impl FnOnce(&mut Writer)) {
        self.shortstr(key);
        self.u8(b'F');
        self.table(f);
    }

    /// A frame whose payload `f` writes.
    pub fn frame(&mut self, kind: u8, channel: u16, f: impl FnOnce(&mut Writer)) {
        self.u8(kind);
        self.u16(channel);
        let at = self.pos;
        self.u32(0);
        f(self);
        let n = self.pos.saturating_sub(at + 4);
        self.patch_u32(at, n as u32);
        self.u8(FRAME_END);
    }

    /// A method frame.
    pub fn method(&mut self, channel: u16, m: &Method) {
        self.frame(FRAME_METHOD, channel, |w| m.encode(w));
    }

    /// A content header frame for a `basic` message of `body_size` bytes
    /// with `properties` (flags and fields, as [`ContentHeader`] keeps
    /// them).
    pub fn header(&mut self, channel: u16, body_size: u64, properties: &[u8]) {
        self.frame(FRAME_HEADER, channel, |w| {
            w.u16(CLASS_BASIC);
            w.u16(0);
            w.u64(body_size);
            w.put(properties);
        });
    }

    /// A body frame.
    pub fn body(&mut self, channel: u16, bytes: &[u8]) {
        self.frame(FRAME_BODY, channel, |w| w.put(bytes));
    }

    pub fn heartbeat(&mut self) {
        self.frame(FRAME_HEARTBEAT, 0, |_| {});
    }
}

// ---- Content headers -------------------------------------------------------

/// A content header: the body's size and the message's properties, kept
/// as their bytes (flags and fields) so the broker passes them on as
/// they came.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContentHeader<'a> {
    pub class: u16,
    pub body_size: u64,
    pub properties: &'a [u8],
}

impl<'a> ContentHeader<'a> {
    pub fn decode(payload: &'a [u8]) -> Result<ContentHeader<'a>, Error> {
        let mut r = Reader::new(payload);
        let class = r.u16()?;
        let _weight = r.u16()?;
        let body_size = r.u64()?;
        let properties = r.rest();
        if class != CLASS_BASIC {
            return Err(Error::BadValue);
        }
        check_properties(properties)?;
        Ok(ContentHeader { class, body_size, properties })
    }
}

/// Property flag bits, most significant first, as in `basic`.
pub mod prop {
    pub const CONTENT_TYPE: u16 = 1 << 15;
    pub const CONTENT_ENCODING: u16 = 1 << 14;
    pub const HEADERS: u16 = 1 << 13;
    pub const DELIVERY_MODE: u16 = 1 << 12;
    pub const PRIORITY: u16 = 1 << 11;
    pub const CORRELATION_ID: u16 = 1 << 10;
    pub const REPLY_TO: u16 = 1 << 9;
    pub const EXPIRATION: u16 = 1 << 8;
    pub const MESSAGE_ID: u16 = 1 << 7;
    pub const TIMESTAMP: u16 = 1 << 6;
    pub const TYPE: u16 = 1 << 5;
    pub const USER_ID: u16 = 1 << 4;
    pub const APP_ID: u16 = 1 << 3;
    pub const CLUSTER_ID: u16 = 1 << 2;
}

/// Check that `p` is well-formed `basic` properties (one flag word, no
/// continuation, each field present as its flag says, nothing after).
pub fn check_properties(p: &[u8]) -> Result<(), Error> {
    let mut r = Reader::new(p);
    let flags = r.u16()?;
    if flags & 0x3 != 0 {
        // A continuation word or a reserved bit: basic has 14 properties.
        return Err(Error::BadValue);
    }
    for bit in (2..16).rev() {
        if flags & 1 << bit == 0 {
            continue;
        }
        match 1u16 << bit {
            prop::HEADERS => {
                r.table()?;
            }
            prop::DELIVERY_MODE | prop::PRIORITY => {
                r.u8()?;
            }
            prop::TIMESTAMP => {
                r.u64()?;
            }
            _ => {
                r.shortstr()?;
            }
        }
    }
    if r.rest().is_empty() {
        Ok(())
    } else {
        Err(Error::BadValue)
    }
}

/// A message's `delivery_mode` property (2: persistent), if it has one.
pub fn delivery_mode(p: &[u8]) -> Option<u8> {
    let mut r = Reader::new(p);
    let flags = r.u16().ok()?;
    for bit in (2..16).rev() {
        if flags & 1 << bit == 0 {
            continue;
        }
        match 1u16 << bit {
            prop::HEADERS => {
                r.table().ok()?;
            }
            prop::DELIVERY_MODE => return r.u8().ok(),
            prop::PRIORITY => {
                r.u8().ok()?;
            }
            prop::TIMESTAMP => {
                r.u64().ok()?;
            }
            _ => {
                r.shortstr().ok()?;
            }
        }
    }
    None
}

/// Properties with only a content type and a delivery mode (for clients
/// and tests); `out` gets flags and fields.
pub fn simple_properties(w: &mut Writer, content_type: Option<&[u8]>, delivery_mode: Option<u8>) {
    let mut flags = 0;
    if content_type.is_some() {
        flags |= prop::CONTENT_TYPE;
    }
    if delivery_mode.is_some() {
        flags |= prop::DELIVERY_MODE;
    }
    w.u16(flags);
    if let Some(t) = content_type {
        w.shortstr(t);
    }
    if let Some(m) = delivery_mode {
        w.u8(m);
    }
}

// ---- Methods ---------------------------------------------------------------

/// The methods `amqpd` and its test client use, both ways. Anything else
/// decodes as [`Method::Other`] with its class and method ids, so the
/// server can refuse it by name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method<'a> {
    ConnectionStart { server_properties: Table<'a>, mechanisms: &'a [u8], locales: &'a [u8] },
    ConnectionStartOk { client_properties: Table<'a>, mechanism: &'a [u8], response: &'a [u8], locale: &'a [u8] },
    ConnectionTune { channel_max: u16, frame_max: u32, heartbeat: u16 },
    ConnectionTuneOk { channel_max: u16, frame_max: u32, heartbeat: u16 },
    ConnectionOpen { vhost: &'a [u8] },
    ConnectionOpenOk,
    ConnectionClose { code: u16, text: &'a [u8], class: u16, method: u16 },
    ConnectionCloseOk,
    ConnectionBlocked { reason: &'a [u8] },
    ConnectionUnblocked,
    ChannelOpen,
    ChannelOpenOk,
    ChannelFlow { active: bool },
    ChannelFlowOk { active: bool },
    ChannelClose { code: u16, text: &'a [u8], class: u16, method: u16 },
    ChannelCloseOk,
    ExchangeDeclare { exchange: &'a [u8], kind: &'a [u8], passive: bool, durable: bool, auto_delete: bool, internal: bool, no_wait: bool, arguments: Table<'a> },
    ExchangeDeclareOk,
    ExchangeDelete { exchange: &'a [u8], if_unused: bool, no_wait: bool },
    ExchangeDeleteOk,
    QueueDeclare { queue: &'a [u8], passive: bool, durable: bool, exclusive: bool, auto_delete: bool, no_wait: bool, arguments: Table<'a> },
    QueueDeclareOk { queue: &'a [u8], message_count: u32, consumer_count: u32 },
    QueueBind { queue: &'a [u8], exchange: &'a [u8], key: &'a [u8], no_wait: bool, arguments: Table<'a> },
    QueueBindOk,
    QueuePurge { queue: &'a [u8], no_wait: bool },
    QueuePurgeOk { message_count: u32 },
    QueueDelete { queue: &'a [u8], if_unused: bool, if_empty: bool, no_wait: bool },
    QueueDeleteOk { message_count: u32 },
    QueueUnbind { queue: &'a [u8], exchange: &'a [u8], key: &'a [u8], arguments: Table<'a> },
    QueueUnbindOk,
    BasicQos { prefetch_size: u32, prefetch_count: u16, global: bool },
    BasicQosOk,
    BasicConsume { queue: &'a [u8], tag: &'a [u8], no_local: bool, no_ack: bool, exclusive: bool, no_wait: bool, arguments: Table<'a> },
    BasicConsumeOk { tag: &'a [u8] },
    BasicCancel { tag: &'a [u8], no_wait: bool },
    BasicCancelOk { tag: &'a [u8] },
    BasicPublish { exchange: &'a [u8], key: &'a [u8], mandatory: bool, immediate: bool },
    BasicReturn { code: u16, text: &'a [u8], exchange: &'a [u8], key: &'a [u8] },
    BasicDeliver { tag: &'a [u8], delivery_tag: u64, redelivered: bool, exchange: &'a [u8], key: &'a [u8] },
    BasicGet { queue: &'a [u8], no_ack: bool },
    BasicGetOk { delivery_tag: u64, redelivered: bool, exchange: &'a [u8], key: &'a [u8], message_count: u32 },
    BasicGetEmpty,
    BasicAck { delivery_tag: u64, multiple: bool },
    BasicReject { delivery_tag: u64, requeue: bool },
    BasicRecoverAsync { requeue: bool },
    BasicRecover { requeue: bool },
    BasicRecoverOk,
    BasicNack { delivery_tag: u64, multiple: bool, requeue: bool },
    ConfirmSelect { no_wait: bool },
    ConfirmSelectOk,
    /// A method this code does not decode (`tx.*`, `access.*`, ...).
    Other { class: u16, method: u16 },
}

impl<'a> Method<'a> {
    /// The method in a method frame's payload.
    pub fn decode(payload: &'a [u8]) -> Result<Method<'a>, Error> {
        use Method::*;
        let mut r = Reader::new(payload);
        let (class, method) = (r.u16()?, r.u16()?);
        let r = &mut r;
        Ok(match (class, method) {
            (10, 10) => {
                let (_major, _minor) = (r.u8()?, r.u8()?);
                ConnectionStart { server_properties: r.table()?, mechanisms: r.longstr()?, locales: r.longstr()? }
            }
            (10, 11) => ConnectionStartOk { client_properties: r.table()?, mechanism: r.shortstr()?, response: r.longstr()?, locale: r.shortstr()? },
            (10, 30) => ConnectionTune { channel_max: r.u16()?, frame_max: r.u32()?, heartbeat: r.u16()? },
            (10, 31) => ConnectionTuneOk { channel_max: r.u16()?, frame_max: r.u32()?, heartbeat: r.u16()? },
            (10, 40) => {
                let vhost = r.shortstr()?;
                let _capabilities = r.shortstr()?;
                let _insist = r.u8()?;
                ConnectionOpen { vhost }
            }
            (10, 41) => {
                r.shortstr()?;
                ConnectionOpenOk
            }
            (10, 50) => ConnectionClose { code: r.u16()?, text: r.shortstr()?, class: r.u16()?, method: r.u16()? },
            (10, 51) => ConnectionCloseOk,
            (10, 60) => ConnectionBlocked { reason: r.shortstr()? },
            (10, 61) => ConnectionUnblocked,
            (20, 10) => {
                r.shortstr()?;
                ChannelOpen
            }
            (20, 11) => {
                r.longstr()?;
                ChannelOpenOk
            }
            (20, 20) => ChannelFlow { active: r.bits::<1>()?[0] },
            (20, 21) => ChannelFlowOk { active: r.bits::<1>()?[0] },
            (20, 40) => ChannelClose { code: r.u16()?, text: r.shortstr()?, class: r.u16()?, method: r.u16()? },
            (20, 41) => ChannelCloseOk,
            (40, 10) => {
                r.u16()?;
                let (exchange, kind) = (r.shortstr()?, r.shortstr()?);
                let [passive, durable, auto_delete, internal, no_wait] = r.bits()?;
                ExchangeDeclare { exchange, kind, passive, durable, auto_delete, internal, no_wait, arguments: r.table()? }
            }
            (40, 11) => ExchangeDeclareOk,
            (40, 20) => {
                r.u16()?;
                let exchange = r.shortstr()?;
                let [if_unused, no_wait] = r.bits()?;
                ExchangeDelete { exchange, if_unused, no_wait }
            }
            (40, 21) => ExchangeDeleteOk,
            (50, 10) => {
                r.u16()?;
                let queue = r.shortstr()?;
                let [passive, durable, exclusive, auto_delete, no_wait] = r.bits()?;
                QueueDeclare { queue, passive, durable, exclusive, auto_delete, no_wait, arguments: r.table()? }
            }
            (50, 11) => QueueDeclareOk { queue: r.shortstr()?, message_count: r.u32()?, consumer_count: r.u32()? },
            (50, 20) => {
                r.u16()?;
                let (queue, exchange, key) = (r.shortstr()?, r.shortstr()?, r.shortstr()?);
                let [no_wait] = r.bits()?;
                QueueBind { queue, exchange, key, no_wait, arguments: r.table()? }
            }
            (50, 21) => QueueBindOk,
            (50, 30) => {
                r.u16()?;
                let queue = r.shortstr()?;
                let [no_wait] = r.bits()?;
                QueuePurge { queue, no_wait }
            }
            (50, 31) => QueuePurgeOk { message_count: r.u32()? },
            (50, 40) => {
                r.u16()?;
                let queue = r.shortstr()?;
                let [if_unused, if_empty, no_wait] = r.bits()?;
                QueueDelete { queue, if_unused, if_empty, no_wait }
            }
            (50, 41) => QueueDeleteOk { message_count: r.u32()? },
            (50, 50) => {
                r.u16()?;
                let (queue, exchange, key) = (r.shortstr()?, r.shortstr()?, r.shortstr()?);
                QueueUnbind { queue, exchange, key, arguments: r.table()? }
            }
            (50, 51) => QueueUnbindOk,
            (60, 10) => {
                let (prefetch_size, prefetch_count) = (r.u32()?, r.u16()?);
                BasicQos { prefetch_size, prefetch_count, global: r.bits::<1>()?[0] }
            }
            (60, 11) => BasicQosOk,
            (60, 20) => {
                r.u16()?;
                let (queue, tag) = (r.shortstr()?, r.shortstr()?);
                let [no_local, no_ack, exclusive, no_wait] = r.bits()?;
                BasicConsume { queue, tag, no_local, no_ack, exclusive, no_wait, arguments: r.table()? }
            }
            (60, 21) => BasicConsumeOk { tag: r.shortstr()? },
            (60, 30) => BasicCancel { tag: r.shortstr()?, no_wait: r.bits::<1>()?[0] },
            (60, 31) => BasicCancelOk { tag: r.shortstr()? },
            (60, 40) => {
                r.u16()?;
                let (exchange, key) = (r.shortstr()?, r.shortstr()?);
                let [mandatory, immediate] = r.bits()?;
                BasicPublish { exchange, key, mandatory, immediate }
            }
            (60, 50) => BasicReturn { code: r.u16()?, text: r.shortstr()?, exchange: r.shortstr()?, key: r.shortstr()? },
            (60, 60) => {
                let (tag, delivery_tag) = (r.shortstr()?, r.u64()?);
                let [redelivered] = r.bits()?;
                BasicDeliver { tag, delivery_tag, redelivered, exchange: r.shortstr()?, key: r.shortstr()? }
            }
            (60, 70) => {
                r.u16()?;
                let queue = r.shortstr()?;
                BasicGet { queue, no_ack: r.bits::<1>()?[0] }
            }
            (60, 71) => {
                let delivery_tag = r.u64()?;
                let [redelivered] = r.bits()?;
                BasicGetOk { delivery_tag, redelivered, exchange: r.shortstr()?, key: r.shortstr()?, message_count: r.u32()? }
            }
            (60, 72) => {
                r.shortstr()?;
                BasicGetEmpty
            }
            (60, 80) => BasicAck { delivery_tag: r.u64()?, multiple: r.bits::<1>()?[0] },
            (60, 90) => BasicReject { delivery_tag: r.u64()?, requeue: r.bits::<1>()?[0] },
            (60, 100) => BasicRecoverAsync { requeue: r.bits::<1>()?[0] },
            (60, 110) => BasicRecover { requeue: r.bits::<1>()?[0] },
            (60, 111) => BasicRecoverOk,
            (60, 120) => {
                let delivery_tag = r.u64()?;
                let [multiple, requeue] = r.bits()?;
                BasicNack { delivery_tag, multiple, requeue }
            }
            (85, 10) => ConfirmSelect { no_wait: r.bits::<1>()?[0] },
            (85, 11) => ConfirmSelectOk,
            (class, method) => return Ok(Other { class, method }),
        })
    }

    /// Class and method ids.
    pub fn id(&self) -> (u16, u16) {
        use Method::*;
        match *self {
            ConnectionStart { .. } => (10, 10),
            ConnectionStartOk { .. } => (10, 11),
            ConnectionTune { .. } => (10, 30),
            ConnectionTuneOk { .. } => (10, 31),
            ConnectionOpen { .. } => (10, 40),
            ConnectionOpenOk => (10, 41),
            ConnectionClose { .. } => (10, 50),
            ConnectionCloseOk => (10, 51),
            ConnectionBlocked { .. } => (10, 60),
            ConnectionUnblocked => (10, 61),
            ChannelOpen => (20, 10),
            ChannelOpenOk => (20, 11),
            ChannelFlow { .. } => (20, 20),
            ChannelFlowOk { .. } => (20, 21),
            ChannelClose { .. } => (20, 40),
            ChannelCloseOk => (20, 41),
            ExchangeDeclare { .. } => (40, 10),
            ExchangeDeclareOk => (40, 11),
            ExchangeDelete { .. } => (40, 20),
            ExchangeDeleteOk => (40, 21),
            QueueDeclare { .. } => (50, 10),
            QueueDeclareOk { .. } => (50, 11),
            QueueBind { .. } => (50, 20),
            QueueBindOk => (50, 21),
            QueuePurge { .. } => (50, 30),
            QueuePurgeOk { .. } => (50, 31),
            QueueDelete { .. } => (50, 40),
            QueueDeleteOk { .. } => (50, 41),
            QueueUnbind { .. } => (50, 50),
            QueueUnbindOk => (50, 51),
            BasicQos { .. } => (60, 10),
            BasicQosOk => (60, 11),
            BasicConsume { .. } => (60, 20),
            BasicConsumeOk { .. } => (60, 21),
            BasicCancel { .. } => (60, 30),
            BasicCancelOk { .. } => (60, 31),
            BasicPublish { .. } => (60, 40),
            BasicReturn { .. } => (60, 50),
            BasicDeliver { .. } => (60, 60),
            BasicGet { .. } => (60, 70),
            BasicGetOk { .. } => (60, 71),
            BasicGetEmpty => (60, 72),
            BasicAck { .. } => (60, 80),
            BasicReject { .. } => (60, 90),
            BasicRecoverAsync { .. } => (60, 100),
            BasicRecover { .. } => (60, 110),
            BasicRecoverOk => (60, 111),
            BasicNack { .. } => (60, 120),
            ConfirmSelect { .. } => (85, 10),
            ConfirmSelectOk => (85, 11),
            Other { class, method } => (class, method),
        }
    }

    /// Whether this method carries content (header and body frames
    /// follow it).
    pub fn has_content(&self) -> bool {
        matches!(self, Method::BasicPublish { .. } | Method::BasicReturn { .. } | Method::BasicDeliver { .. } | Method::BasicGetOk { .. })
    }

    /// The method frame's payload.
    pub fn encode(&self, w: &mut Writer) {
        use Method::*;
        let (class, method) = self.id();
        w.u16(class);
        w.u16(method);
        match *self {
            ConnectionStart { server_properties, mechanisms, locales } => {
                w.u8(0);
                w.u8(9);
                w.raw_table(server_properties);
                w.longstr(mechanisms);
                w.longstr(locales);
            }
            ConnectionStartOk { client_properties, mechanism, response, locale } => {
                w.raw_table(client_properties);
                w.shortstr(mechanism);
                w.longstr(response);
                w.shortstr(locale);
            }
            ConnectionTune { channel_max, frame_max, heartbeat } | ConnectionTuneOk { channel_max, frame_max, heartbeat } => {
                w.u16(channel_max);
                w.u32(frame_max);
                w.u16(heartbeat);
            }
            ConnectionOpen { vhost } => {
                w.shortstr(vhost);
                w.shortstr(b"");
                w.u8(0);
            }
            ConnectionOpenOk | BasicGetEmpty => w.shortstr(b""),
            ConnectionClose { code, text, class, method } | ChannelClose { code, text, class, method } => {
                w.u16(code);
                w.shortstr(text);
                w.u16(class);
                w.u16(method);
            }
            ConnectionBlocked { reason } => w.shortstr(reason),
            ChannelOpen => w.shortstr(b""),
            ChannelOpenOk => w.longstr(b""),
            ChannelFlow { active } | ChannelFlowOk { active } => w.bits(&[active]),
            ExchangeDeclare { exchange, kind, passive, durable, auto_delete, internal, no_wait, arguments } => {
                w.u16(0);
                w.shortstr(exchange);
                w.shortstr(kind);
                w.bits(&[passive, durable, auto_delete, internal, no_wait]);
                w.raw_table(arguments);
            }
            ExchangeDelete { exchange, if_unused, no_wait } => {
                w.u16(0);
                w.shortstr(exchange);
                w.bits(&[if_unused, no_wait]);
            }
            QueueDeclare { queue, passive, durable, exclusive, auto_delete, no_wait, arguments } => {
                w.u16(0);
                w.shortstr(queue);
                w.bits(&[passive, durable, exclusive, auto_delete, no_wait]);
                w.raw_table(arguments);
            }
            QueueDeclareOk { queue, message_count, consumer_count } => {
                w.shortstr(queue);
                w.u32(message_count);
                w.u32(consumer_count);
            }
            QueueBind { queue, exchange, key, no_wait, arguments } => {
                w.u16(0);
                w.shortstr(queue);
                w.shortstr(exchange);
                w.shortstr(key);
                w.bits(&[no_wait]);
                w.raw_table(arguments);
            }
            QueuePurge { queue, no_wait } => {
                w.u16(0);
                w.shortstr(queue);
                w.bits(&[no_wait]);
            }
            QueuePurgeOk { message_count } | QueueDeleteOk { message_count } => w.u32(message_count),
            QueueDelete { queue, if_unused, if_empty, no_wait } => {
                w.u16(0);
                w.shortstr(queue);
                w.bits(&[if_unused, if_empty, no_wait]);
            }
            QueueUnbind { queue, exchange, key, arguments } => {
                w.u16(0);
                w.shortstr(queue);
                w.shortstr(exchange);
                w.shortstr(key);
                w.raw_table(arguments);
            }
            BasicQos { prefetch_size, prefetch_count, global } => {
                w.u32(prefetch_size);
                w.u16(prefetch_count);
                w.bits(&[global]);
            }
            BasicConsume { queue, tag, no_local, no_ack, exclusive, no_wait, arguments } => {
                w.u16(0);
                w.shortstr(queue);
                w.shortstr(tag);
                w.bits(&[no_local, no_ack, exclusive, no_wait]);
                w.raw_table(arguments);
            }
            BasicConsumeOk { tag } | BasicCancelOk { tag } => w.shortstr(tag),
            BasicCancel { tag, no_wait } => {
                w.shortstr(tag);
                w.bits(&[no_wait]);
            }
            BasicPublish { exchange, key, mandatory, immediate } => {
                w.u16(0);
                w.shortstr(exchange);
                w.shortstr(key);
                w.bits(&[mandatory, immediate]);
            }
            BasicReturn { code, text, exchange, key } => {
                w.u16(code);
                w.shortstr(text);
                w.shortstr(exchange);
                w.shortstr(key);
            }
            BasicDeliver { tag, delivery_tag, redelivered, exchange, key } => {
                w.shortstr(tag);
                w.u64(delivery_tag);
                w.bits(&[redelivered]);
                w.shortstr(exchange);
                w.shortstr(key);
            }
            BasicGet { queue, no_ack } => {
                w.u16(0);
                w.shortstr(queue);
                w.bits(&[no_ack]);
            }
            BasicGetOk { delivery_tag, redelivered, exchange, key, message_count } => {
                w.u64(delivery_tag);
                w.bits(&[redelivered]);
                w.shortstr(exchange);
                w.shortstr(key);
                w.u32(message_count);
            }
            BasicAck { delivery_tag, multiple } => {
                w.u64(delivery_tag);
                w.bits(&[multiple]);
            }
            BasicReject { delivery_tag, requeue } => {
                w.u64(delivery_tag);
                w.bits(&[requeue]);
            }
            BasicRecoverAsync { requeue } | BasicRecover { requeue } => w.bits(&[requeue]),
            BasicNack { delivery_tag, multiple, requeue } => {
                w.u64(delivery_tag);
                w.bits(&[multiple, requeue]);
            }
            ConfirmSelect { no_wait } => w.bits(&[no_wait]),
            ConnectionCloseOk | ConnectionUnblocked | ChannelCloseOk | ExchangeDeclareOk | ExchangeDeleteOk | QueueBindOk | QueueUnbindOk | BasicQosOk | BasicRecoverOk | ConfirmSelectOk | Other { .. } => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip(m: Method) {
        let mut buf = [0u8; 1024];
        let mut w = Writer::new(&mut buf);
        w.method(7, &m);
        let n = w.finish().expect("fits");
        let (f, used) = parse_frame(&buf[..n], FRAME_MIN).unwrap().unwrap();
        assert_eq!((f.kind, f.channel, used), (FRAME_METHOD, 7, n));
        assert_eq!(Method::decode(f.payload).unwrap(), m);
        // Every shorter argument list is refused, never a panic.
        for cut in 0..f.payload.len() {
            if let Ok(d) = Method::decode(&f.payload[..cut]) {
                // Only methods with no arguments can decode from a prefix.
                assert_eq!(cut, 4, "{m:?} decoded from {cut} bytes as {d:?}");
            }
        }
    }

    fn props(buf: &mut [u8]) -> Table<'_> {
        let mut w = Writer::new(buf);
        w.field_str(b"product", b"Stage amqpd");
        w.field_bool(b"publisher_confirms", true);
        w.field_int(b"answer", 42);
        w.field_table(b"capabilities", |w| w.field_bool(b"connection.blocked", true));
        let n = w.finish().unwrap();
        Table(&buf[..n])
    }

    #[test]
    fn every_method_round_trips() {
        let mut tb = [0u8; 256];
        let t = props(&mut tb);
        use Method::*;
        let all = [
            ConnectionStart { server_properties: t, mechanisms: b"PLAIN", locales: b"en_US" },
            ConnectionStartOk { client_properties: t, mechanism: b"PLAIN", response: b"\0guest\0guest", locale: b"en_US" },
            ConnectionTune { channel_max: 16, frame_max: 4096, heartbeat: 60 },
            ConnectionTuneOk { channel_max: 16, frame_max: 4096, heartbeat: 30 },
            ConnectionOpen { vhost: b"/" },
            ConnectionOpenOk,
            ConnectionClose { code: 320, text: b"bye", class: 0, method: 0 },
            ConnectionCloseOk,
            ConnectionBlocked { reason: b"store full" },
            ConnectionUnblocked,
            ChannelOpen,
            ChannelOpenOk,
            ChannelFlow { active: false },
            ChannelFlowOk { active: true },
            ChannelClose { code: 404, text: b"no queue 'x'", class: 50, method: 10 },
            ChannelCloseOk,
            ExchangeDeclare { exchange: b"logs", kind: b"fanout", passive: false, durable: true, auto_delete: false, internal: false, no_wait: true, arguments: Table::EMPTY },
            ExchangeDeclareOk,
            ExchangeDelete { exchange: b"logs", if_unused: true, no_wait: false },
            ExchangeDeleteOk,
            QueueDeclare { queue: b"work", passive: false, durable: false, exclusive: true, auto_delete: true, no_wait: false, arguments: t },
            QueueDeclareOk { queue: b"amq.gen-1", message_count: 3, consumer_count: 1 },
            QueueBind { queue: b"q", exchange: b"amq.topic", key: b"a.*.#", no_wait: false, arguments: Table::EMPTY },
            QueueBindOk,
            QueuePurge { queue: b"q", no_wait: true },
            QueuePurgeOk { message_count: 9 },
            QueueDelete { queue: b"q", if_unused: false, if_empty: true, no_wait: false },
            QueueDeleteOk { message_count: 2 },
            QueueUnbind { queue: b"q", exchange: b"x", key: b"k", arguments: Table::EMPTY },
            QueueUnbindOk,
            BasicQos { prefetch_size: 0, prefetch_count: 10, global: false },
            BasicQosOk,
            BasicConsume { queue: b"q", tag: b"ctag", no_local: false, no_ack: true, exclusive: false, no_wait: false, arguments: Table::EMPTY },
            BasicConsumeOk { tag: b"amq.ctag-1" },
            BasicCancel { tag: b"ctag", no_wait: false },
            BasicCancelOk { tag: b"ctag" },
            BasicPublish { exchange: b"", key: b"work", mandatory: true, immediate: false },
            BasicReturn { code: 312, text: b"NO_ROUTE", exchange: b"x", key: b"k" },
            BasicDeliver { tag: b"ctag", delivery_tag: 1 << 40, redelivered: true, exchange: b"", key: b"work" },
            BasicGet { queue: b"q", no_ack: false },
            BasicGetOk { delivery_tag: 5, redelivered: false, exchange: b"x", key: b"k", message_count: 7 },
            BasicGetEmpty,
            BasicAck { delivery_tag: 12, multiple: true },
            BasicReject { delivery_tag: 13, requeue: false },
            BasicRecoverAsync { requeue: true },
            BasicRecover { requeue: true },
            BasicRecoverOk,
            BasicNack { delivery_tag: 14, multiple: false, requeue: true },
            ConfirmSelect { no_wait: false },
            ConfirmSelectOk,
            Other { class: 90, method: 10 },
        ];
        for m in all {
            roundtrip(m);
        }
    }

    #[test]
    fn tables_read_back() {
        let mut tb = [0u8; 256];
        let t = props(&mut tb);
        assert_eq!(t.get(b"product"), Some(Value::Str(b"Stage amqpd")));
        assert_eq!(t.get(b"publisher_confirms"), Some(Value::Bool(true)));
        assert_eq!(t.get(b"answer"), Some(Value::Int(42)));
        let Some(Value::Table(c)) = t.get(b"capabilities") else { panic!("no capabilities") };
        assert_eq!(c.get(b"connection.blocked"), Some(Value::Bool(true)));
        assert_eq!(t.get(b"missing"), None);
        // Every other field type the specification and RabbitMQ define.
        let raw: &[u8] = &[
            1, b'a', b'b', 0xff, // i8 -1
            1, b'b', b'B', 0xff, // u8 255
            1, b'c', b's', 0xff, 0xfe, // i16
            1, b'd', b'u', 0, 9, // u16
            1, b'e', b'I', 0xff, 0xff, 0xff, 0xff, // i32 -1
            1, b'f', b'i', 0, 0, 0, 7, // u32
            1, b'g', b'f', 0, 0, 0, 0, // f32
            1, b'h', b'd', 0, 0, 0, 0, 0, 0, 0, 0, // f64
            1, b'i', b'D', 2, 0, 0, 0, 5, // decimal
            1, b'j', b'T', 0, 0, 0, 0, 0, 0, 0, 1, // timestamp
            1, b'k', b'x', 0, 0, 0, 2, 1, 2, // bytes
            1, b'l', b'A', 0, 0, 0, 4, b't', 1, b'V', b'V', // array
            1, b'm', b'V', // void
        ];
        let t = Table(raw);
        assert!(t.iter().all(|e| e.is_ok()));
        assert_eq!(t.get(b"a"), Some(Value::Int(-1)));
        assert_eq!(t.get(b"e"), Some(Value::Int(-1)));
        assert_eq!(t.get(b"f"), Some(Value::Int(7)));
        assert_eq!(t.iter().count(), 13);
        // An unknown type, and a cut-off value, are errors.
        assert!(Reader::new(&[0, 0, 0, 3, 1, b'z', b'?']).table().is_err());
        for cut in 1..raw.len() {
            let mut b = [0u8; 256];
            b[..4].copy_from_slice(&(cut as u32).to_be_bytes());
            b[4..4 + cut].copy_from_slice(&raw[..cut]);
            let r = Reader::new(&b[..4 + cut]).table();
            // A cut on an entry boundary is a well-formed shorter table.
            let boundary = [4, 8, 13, 18, 25, 32, 39, 50, 58, 69, 78, 89, 92];
            assert_eq!(r.is_ok(), boundary.contains(&cut), "cut at {cut}");
        }
    }

    #[test]
    fn frames_split_anywhere() {
        let mut buf = [0u8; 4096];
        let mut w = Writer::new(&mut buf);
        w.method(1, &Method::BasicPublish { exchange: b"", key: b"q", mandatory: false, immediate: false });
        let mut pb = [0u8; 64];
        let mut p = Writer::new(&mut pb);
        simple_properties(&mut p, Some(b"text/plain"), Some(2));
        let pn = p.finish().unwrap();
        w.header(1, 11, &pb[..pn]);
        w.body(1, b"hello ");
        w.body(1, b"world");
        w.heartbeat();
        let n = w.finish().unwrap();
        let stream = &buf[..n];
        // Feed the stream in every pair of pieces: the frames come out the
        // same whatever the split.
        for split in 0..=n {
            let mut got = std::vec::Vec::new();
            let mut pending = std::vec::Vec::new();
            for piece in [&stream[..split], &stream[split..]] {
                pending.extend_from_slice(piece);
                while let Some((f, used)) = parse_frame(&pending, FRAME_MIN).unwrap() {
                    got.push((f.kind, f.channel, f.payload.to_vec()));
                    pending.drain(..used);
                }
            }
            assert!(pending.is_empty());
            assert_eq!(got.iter().map(|g| g.0).collect::<std::vec::Vec<_>>(), [FRAME_METHOD, FRAME_HEADER, FRAME_BODY, FRAME_BODY, FRAME_HEARTBEAT]);
            let h = ContentHeader::decode(&got[1].2).unwrap();
            assert_eq!((h.body_size, h.properties), (11, &pb[..pn]));
            assert_eq!(got[2].2, b"hello ");
            assert_eq!(got[4].1, 0);
        }
    }

    #[test]
    fn bad_frames_are_refused() {
        // Too large for the agreed size.
        let mut f = [1u8, 0, 1, 0, 0, 0x10, 0, 0, 0];
        assert_eq!(parse_frame(&f, FRAME_MIN), Err(Error::FrameTooLarge));
        // Exactly frame-max is fine.
        let size = (FRAME_MIN - FRAME_OVERHEAD) as u32;
        let mut big = std::vec![0u8; FRAME_MIN];
        big[0] = FRAME_BODY;
        big[3..7].copy_from_slice(&size.to_be_bytes());
        big[FRAME_MIN - 1] = FRAME_END;
        assert_eq!(parse_frame(&big, FRAME_MIN).unwrap().unwrap().1, FRAME_MIN);
        // A wrong end byte.
        f = [3, 0, 1, 0, 0, 0, 1, b'x', 0xCD];
        assert_eq!(parse_frame(&f, FRAME_MIN), Err(Error::BadFrameEnd));
        assert_eq!(parse_frame(&f[..8], FRAME_MIN), Ok(None));
        assert_eq!(Error::BadFrameEnd.code(), code::FRAME_ERROR);
    }

    #[test]
    fn content_headers_are_checked() {
        let mut pb = [0u8; 600];
        let mut w = Writer::new(&mut pb);
        w.u16(prop::CONTENT_TYPE | prop::HEADERS | prop::DELIVERY_MODE | prop::TIMESTAMP | prop::APP_ID);
        w.shortstr(b"application/json");
        w.table(|w| w.field_str(b"x", b"y"));
        w.u8(2);
        w.u64(1_700_000_000);
        w.shortstr(b"stage");
        let n = w.finish().unwrap();
        assert_eq!(check_properties(&pb[..n]), Ok(()));
        for cut in 0..n {
            assert!(check_properties(&pb[..cut]).is_err(), "cut at {cut}");
        }
        // A trailing byte, a continuation flag, another class.
        let mut extra = pb[..n].to_vec();
        extra.push(0);
        assert!(check_properties(&extra).is_err());
        assert!(check_properties(&[0, 1]).is_err());
        let mut h = [0u8; 14];
        h[..2].copy_from_slice(&50u16.to_be_bytes());
        assert_eq!(ContentHeader::decode(&h), Err(Error::BadValue));
        h[..2].copy_from_slice(&60u16.to_be_bytes());
        h[4..12].copy_from_slice(&5u64.to_be_bytes());
        assert_eq!(ContentHeader::decode(&h).unwrap().body_size, 5);
    }

    #[test]
    fn writer_overflow_is_reported() {
        let mut b = [0u8; 10];
        let mut w = Writer::new(&mut b);
        w.method(0, &Method::ConnectionOpen { vhost: b"/a/long/vhost/name" });
        assert_eq!(w.finish(), None);
        let mut b = [0u8; 512];
        let mut w = Writer::new(&mut b);
        w.shortstr(&[b'x'; 256]);
        assert_eq!(w.finish(), None);
    }

    #[test]
    fn hard_errors() {
        assert!(code::is_hard(code::FRAME_ERROR));
        assert!(code::is_hard(code::NOT_IMPLEMENTED));
        assert!(!code::is_hard(code::NOT_FOUND));
        assert!(!code::is_hard(code::PRECONDITION_FAILED));
    }
}
