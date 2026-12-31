//! A small blocking AMQP 0-9-1 client on `stage-amqp`'s codec, for
//! `demo=net amqp`: it talks to `amqpd` through the forwarded port.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

pub use amqp::wire::{Method, Table};
use amqp::wire::{parse_frame, simple_properties, ContentHeader, Frame, Writer, FRAME_BODY, FRAME_HEADER, FRAME_HEARTBEAT, FRAME_METHOD, PROTOCOL_HEADER};

pub type Result<T> = std::result::Result<T, String>;

/// A message received: its delivery tag, routing key and body.
#[derive(Debug, Clone)]
pub struct Message {
    pub tag: u64,
    pub key: Vec<u8>,
    pub body: Vec<u8>,
    pub redelivered: bool,
}

/// What came next on a connection.
#[derive(Debug)]
pub enum Got {
    /// A method frame that is not content (decoded by the caller).
    Method(u16, Vec<u8>),
    /// `basic.deliver` and its content.
    Deliver(u16, Message),
    /// `basic.get-ok` and its content.
    GetOk(Message),
    /// `basic.return` (reply code) and its content.
    Return(u16, Message),
}

pub struct Client {
    s: TcpStream,
    buf: Vec<u8>,
    frame_max: usize,
    /// Deliveries that came while waiting for a method.
    pub held: Vec<(u16, Message)>,
    /// Heartbeat frames received.
    pub heartbeats: u64,
}

fn io(e: std::io::Error) -> String {
    e.to_string()
}

impl Client {
    /// Connect to `127.0.0.1:port` and open a connection as guest.
    /// Retries for `wait` while nobody listens (slirp accepts and closes).
    pub fn connect(port: u16, wait: Duration) -> Result<Client> {
        Self::connect_as(port, wait, "guest", "guest", 0)
    }

    /// Connect as `user` with `pass`, asking for heartbeats every
    /// `heartbeat` seconds (0: none).
    pub fn connect_as(port: u16, wait: Duration, user: &str, pass: &str, heartbeat: u16) -> Result<Client> {
        let t0 = Instant::now();
        loop {
            match Self::try_connect(port, user, pass, heartbeat) {
                Ok(c) => return Ok(c),
                Err(e) if t0.elapsed() > wait => return Err(format!("could not open an AMQP connection: {e}")),
                Err(_) => std::thread::sleep(Duration::from_millis(300)),
            }
        }
    }

    fn try_connect(port: u16, user: &str, pass: &str, beat: u16) -> Result<Client> {
        let s = TcpStream::connect(("127.0.0.1", port)).map_err(io)?;
        s.set_read_timeout(Some(Duration::from_secs(20))).map_err(io)?;
        s.set_nodelay(true).map_err(io)?;
        let mut c = Client { s, buf: Vec::new(), frame_max: 4096, held: Vec::new(), heartbeats: 0 };
        c.s.write_all(&PROTOCOL_HEADER).map_err(io)?;
        let (_, p) = c.method()?;
        match Method::decode(&p) {
            Ok(Method::ConnectionStart { mechanisms, .. }) if mechanisms == b"PLAIN" => {}
            other => return Err(format!("expected connection.start, got {other:?}")),
        }
        let response = format!("\0{user}\0{pass}");
        c.send(0, &Method::ConnectionStartOk { client_properties: Table::EMPTY, mechanism: b"PLAIN", response: response.as_bytes(), locale: b"en_US" })?;
        let (_, p) = c.method()?;
        let tune = Method::decode(&p);
        if let Ok(Method::ConnectionClose { code, .. }) = tune {
            return Err(format!("refused with {code}"));
        }
        let Ok(Method::ConnectionTune { channel_max, frame_max, heartbeat }) = tune else { return Err("expected connection.tune".into()) };
        if heartbeat != 60 {
            return Err(format!("the broker offered heartbeat {heartbeat}"));
        }
        c.frame_max = frame_max as usize;
        c.send(0, &Method::ConnectionTuneOk { channel_max, frame_max, heartbeat: beat })?;
        c.send(0, &Method::ConnectionOpen { vhost: b"/" })?;
        c.expect(0, |m| matches!(m, Method::ConnectionOpenOk))?;
        Ok(c)
    }

    pub fn send(&mut self, ch: u16, m: &Method) -> Result<()> {
        let mut b = vec![0u8; 8192];
        let mut w = Writer::new(&mut b);
        w.method(ch, m);
        let n = w.finish().ok_or("method too large")?;
        self.s.write_all(&b[..n]).map_err(io)
    }

    /// The next frame.
    fn frame(&mut self) -> Result<(u8, u16, Vec<u8>)> {
        loop {
            match parse_frame(&self.buf, 1 << 20) {
                Ok(Some((Frame { kind, channel, payload }, n))) => {
                    let p = payload.to_vec();
                    self.buf.drain(..n);
                    if kind == FRAME_HEARTBEAT {
                        self.heartbeats += 1;
                        continue;
                    }
                    return Ok((kind, channel, p));
                }
                Ok(None) => {}
                Err(e) => return Err(format!("bad frame from the broker: {e:?}")),
            }
            let mut b = [0u8; 16384];
            let n = self.s.read(&mut b).map_err(|e| format!("reading: {e}"))?;
            if n == 0 {
                return Err("the broker closed the connection".into());
            }
            self.buf.extend_from_slice(&b[..n]);
        }
    }

    /// The next thing the broker sends: a method, or a whole message.
    pub fn next(&mut self) -> Result<Got> {
        let (kind, ch, p) = self.frame()?;
        if kind != FRAME_METHOD {
            return Err(format!("expected a method frame, got kind {kind}"));
        }
        // 0: deliver, 1: get-ok, else a return's code.
        let (what, msg) = match Method::decode(&p) {
            Ok(Method::BasicDeliver { delivery_tag, redelivered, key, .. }) => (0, Message { tag: delivery_tag, key: key.to_vec(), body: Vec::new(), redelivered }),
            Ok(Method::BasicGetOk { delivery_tag, redelivered, key, .. }) => (1, Message { tag: delivery_tag, key: key.to_vec(), body: Vec::new(), redelivered }),
            Ok(Method::BasicReturn { code, key, .. }) => (code, Message { tag: 0, key: key.to_vec(), body: Vec::new(), redelivered: false }),
            Ok(_) => return Ok(Got::Method(ch, p)),
            Err(e) => return Err(format!("bad method: {e:?}")),
        };
        let mut msg = msg;
        let (kind, _, h) = self.frame()?;
        if kind != FRAME_HEADER {
            return Err("expected a content header".into());
        }
        let size = ContentHeader::decode(&h).map_err(|e| format!("bad header: {e:?}"))?.body_size as usize;
        while msg.body.len() < size {
            let (kind, _, b) = self.frame()?;
            if kind != FRAME_BODY {
                return Err("expected a body frame".into());
            }
            msg.body.extend_from_slice(&b);
        }
        Ok(match what {
            0 => Got::Deliver(ch, msg),
            1 => Got::GetOk(msg),
            code => Got::Return(code, msg),
        })
    }

    /// The next method frame, keeping deliveries that come first.
    pub fn method(&mut self) -> Result<(u16, Vec<u8>)> {
        loop {
            match self.next()? {
                Got::Method(ch, p) => return Ok((ch, p)),
                Got::Deliver(ch, m) => self.held.push((ch, m)),
                other => return Err(format!("unexpected {other:?}")),
            }
        }
    }

    /// The next method, which must pass `ok` (on channel `ch`).
    pub fn expect(&mut self, ch: u16, ok: impl Fn(&Method) -> bool) -> Result<Vec<u8>> {
        let (c, p) = self.method()?;
        let m = Method::decode(&p).map_err(|e| format!("{e:?}"))?;
        if c != ch || !ok(&m) {
            return Err(format!("unexpected {m:?} on channel {c}"));
        }
        Ok(p)
    }

    pub fn open(&mut self, ch: u16) -> Result<()> {
        self.send(ch, &Method::ChannelOpen)?;
        self.expect(ch, |m| matches!(m, Method::ChannelOpenOk)).map(drop)
    }

    pub fn exchange(&mut self, ch: u16, name: &str, kind: &str) -> Result<()> {
        self.exchange_with(ch, name, kind, false)
    }

    pub fn exchange_with(&mut self, ch: u16, name: &str, kind: &str, durable: bool) -> Result<()> {
        self.send(ch, &Method::ExchangeDeclare { exchange: name.as_bytes(), kind: kind.as_bytes(), passive: false, durable, auto_delete: false, internal: false, no_wait: false, arguments: Table::EMPTY })?;
        self.expect(ch, |m| matches!(m, Method::ExchangeDeclareOk)).map(drop)
    }

    /// Declare a queue (`""`: the broker names it): its name.
    pub fn queue(&mut self, ch: u16, name: &str, exclusive: bool) -> Result<String> {
        self.queue_flags(ch, name, false, exclusive, false)
    }

    pub fn queue_durable(&mut self, ch: u16, name: &str) -> Result<String> {
        self.queue_flags(ch, name, true, false, false)
    }

    fn queue_flags(&mut self, ch: u16, name: &str, durable: bool, exclusive: bool, auto_delete: bool) -> Result<String> {
        self.send(ch, &Method::QueueDeclare { queue: name.as_bytes(), passive: false, durable, exclusive, auto_delete, no_wait: false, arguments: Table::EMPTY })?;
        let p = self.expect(ch, |m| matches!(m, Method::QueueDeclareOk { .. }))?;
        let Ok(Method::QueueDeclareOk { queue, .. }) = Method::decode(&p) else { unreachable!() };
        Ok(String::from_utf8_lossy(queue).into_owned())
    }

    /// `queue.declare` with `passive`: the reply code if the channel was
    /// closed instead.
    pub fn passive(&mut self, ch: u16, name: &str) -> Result<Option<u16>> {
        self.send(ch, &Method::QueueDeclare { queue: name.as_bytes(), passive: true, durable: false, exclusive: false, auto_delete: false, no_wait: false, arguments: Table::EMPTY })?;
        let (_, p) = self.method()?;
        match Method::decode(&p) {
            Ok(Method::QueueDeclareOk { .. }) => Ok(None),
            Ok(Method::ChannelClose { code, .. }) => {
                self.send(ch, &Method::ChannelCloseOk)?;
                Ok(Some(code))
            }
            other => Err(format!("unexpected {other:?}")),
        }
    }

    /// A queue's messages ready and consumers (a passive declare).
    pub fn counts(&mut self, ch: u16, name: &str) -> Result<(u32, u32)> {
        self.send(ch, &Method::QueueDeclare { queue: name.as_bytes(), passive: true, durable: false, exclusive: false, auto_delete: false, no_wait: false, arguments: Table::EMPTY })?;
        let p = self.expect(ch, |m| matches!(m, Method::QueueDeclareOk { .. }))?;
        let Ok(Method::QueueDeclareOk { message_count, consumer_count, .. }) = Method::decode(&p) else { unreachable!() };
        Ok((message_count, consumer_count))
    }

    pub fn bind(&mut self, ch: u16, queue: &str, exchange: &str, key: &str) -> Result<()> {
        self.send(ch, &Method::QueueBind { queue: queue.as_bytes(), exchange: exchange.as_bytes(), key: key.as_bytes(), no_wait: false, arguments: Table::EMPTY })?;
        self.expect(ch, |m| matches!(m, Method::QueueBindOk)).map(drop)
    }

    pub fn qos(&mut self, ch: u16, prefetch: u16) -> Result<()> {
        self.send(ch, &Method::BasicQos { prefetch_size: 0, prefetch_count: prefetch, global: false })?;
        self.expect(ch, |m| matches!(m, Method::BasicQosOk)).map(drop)
    }

    /// Start consuming: the consumer tag.
    pub fn consume(&mut self, ch: u16, queue: &str, no_ack: bool) -> Result<String> {
        self.send(ch, &Method::BasicConsume { queue: queue.as_bytes(), tag: b"", no_local: false, no_ack, exclusive: false, no_wait: false, arguments: Table::EMPTY })?;
        let p = self.expect(ch, |m| matches!(m, Method::BasicConsumeOk { .. }))?;
        let Ok(Method::BasicConsumeOk { tag }) = Method::decode(&p) else { unreachable!() };
        Ok(String::from_utf8_lossy(tag).into_owned())
    }

    pub fn publish(&mut self, ch: u16, exchange: &str, key: &str, body: &[u8]) -> Result<()> {
        self.publish_with(ch, exchange, key, body, false)
    }

    pub fn publish_with(&mut self, ch: u16, exchange: &str, key: &str, body: &[u8], mandatory: bool) -> Result<()> {
        self.publish_mode(ch, exchange, key, body, mandatory, None)
    }

    /// A persistent message (`delivery-mode` 2).
    pub fn publish_persistent(&mut self, ch: u16, exchange: &str, key: &str, body: &[u8], mandatory: bool) -> Result<()> {
        self.publish_mode(ch, exchange, key, body, mandatory, Some(2))
    }

    pub fn publish_mode(&mut self, ch: u16, exchange: &str, key: &str, body: &[u8], mandatory: bool, delivery_mode: Option<u8>) -> Result<()> {
        let mut b = vec![0u8; body.len() + 1024 + body.len() / 512 * 8];
        let mut w = Writer::new(&mut b);
        w.method(ch, &Method::BasicPublish { exchange: exchange.as_bytes(), key: key.as_bytes(), mandatory, immediate: false });
        let mut props = [0u8; 64];
        let mut p = Writer::new(&mut props);
        simple_properties(&mut p, Some(b"text/plain"), delivery_mode);
        let pn = p.finish().unwrap();
        w.header(ch, body.len() as u64, &props[..pn]);
        for part in body.chunks(self.frame_max - 8) {
            w.body(ch, part);
        }
        let n = w.finish().ok_or("message too large")?;
        self.s.write_all(&b[..n]).map_err(io)
    }

    /// The next delivery (or one held while waiting for a method).
    pub fn delivery(&mut self) -> Result<(u16, Message)> {
        if !self.held.is_empty() {
            return Ok(self.held.remove(0));
        }
        match self.next()? {
            Got::Deliver(ch, m) => Ok((ch, m)),
            other => Err(format!("expected a delivery, got {other:?}")),
        }
    }

    /// `basic.get`: the message, or `None` for get-empty.
    pub fn get(&mut self, ch: u16, queue: &str, no_ack: bool) -> Result<Option<Message>> {
        self.send(ch, &Method::BasicGet { queue: queue.as_bytes(), no_ack })?;
        loop {
            match self.next()? {
                Got::GetOk(m) => return Ok(Some(m)),
                Got::Method(_, p) if matches!(Method::decode(&p), Ok(Method::BasicGetEmpty)) => return Ok(None),
                Got::Deliver(c, m) => self.held.push((c, m)),
                other => return Err(format!("unexpected {other:?}")),
            }
        }
    }

    /// The next `basic.return` (code and message).
    pub fn returned(&mut self) -> Result<(u16, Message)> {
        match self.next()? {
            Got::Return(code, m) => Ok((code, m)),
            other => Err(format!("expected basic.return, got {other:?}")),
        }
    }

    pub fn reject(&mut self, ch: u16, tag: u64, requeue: bool) -> Result<()> {
        self.send(ch, &Method::BasicReject { delivery_tag: tag, requeue })
    }

    pub fn nack(&mut self, ch: u16, tag: u64, multiple: bool, requeue: bool) -> Result<()> {
        self.send(ch, &Method::BasicNack { delivery_tag: tag, multiple, requeue })
    }

    pub fn recover(&mut self, ch: u16) -> Result<()> {
        self.send(ch, &Method::BasicRecover { requeue: true })?;
        self.expect(ch, |m| matches!(m, Method::BasicRecoverOk)).map(drop)
    }

    pub fn cancel(&mut self, ch: u16, tag: &str) -> Result<()> {
        self.send(ch, &Method::BasicCancel { tag: tag.as_bytes(), no_wait: false })?;
        self.expect(ch, |m| matches!(m, Method::BasicCancelOk { .. })).map(drop)
    }

    pub fn confirm(&mut self, ch: u16) -> Result<()> {
        self.send(ch, &Method::ConfirmSelect { no_wait: false })?;
        self.expect(ch, |m| matches!(m, Method::ConfirmSelectOk)).map(drop)
    }

    /// Declare a queue with flags: its name.
    pub fn queue_with(&mut self, ch: u16, name: &str, exclusive: bool, auto_delete: bool) -> Result<String> {
        self.queue_flags(ch, name, false, exclusive, auto_delete)
    }

    /// The reply code the broker closes channel `ch` with next (answering
    /// `close-ok`).
    pub fn channel_closed(&mut self, ch: u16) -> Result<u16> {
        loop {
            let (c, p) = self.method()?;
            if let (true, Ok(Method::ChannelClose { code, .. })) = (c == ch, Method::decode(&p)) {
                self.send(ch, &Method::ChannelCloseOk)?;
                return Ok(code);
            }
        }
    }

    /// Read until the broker closes the socket; whether it did within
    /// `wait`.
    pub fn until_closed(&mut self, wait: Duration) -> bool {
        let t0 = Instant::now();
        while t0.elapsed() < wait {
            match self.frame() {
                Err(e) if e.contains("closed") || e.contains("reset") => return true,
                Err(_) => return false,
                Ok(_) => {}
            }
        }
        false
    }

    pub fn ack(&mut self, ch: u16, tag: u64) -> Result<()> {
        self.send(ch, &Method::BasicAck { delivery_tag: tag, multiple: false })
    }

    /// Close the connection politely.
    pub fn close(mut self) -> Result<()> {
        self.send(0, &Method::ConnectionClose { code: 200, text: b"bye", class: 0, method: 0 })?;
        loop {
            let (ch, p) = self.method()?;
            if ch == 0 && matches!(Method::decode(&p), Ok(Method::ConnectionCloseOk)) {
                return Ok(());
            }
        }
    }
}

fn expect_ack(c: &mut Client, ch: u16) -> Result<()> {
    c.expect(ch, |m| matches!(m, Method::BasicAck { .. })).map(drop)
}

/// First boot of the durability test: durable exchange/queue/binding and
/// persistent messages, one acknowledged, one left unacknowledged, one
/// non-persistent and one in a non-durable queue.
pub fn durable_setup(port: u16) -> Result<String> {
    let mut c = Client::connect(port, Duration::from_secs(30))?;
    c.open(1)?;
    c.confirm(1)?;
    c.exchange_with(1, "dex", "topic", true)?;
    c.exchange(1, "vex", "direct")?;
    c.queue_durable(1, "dq")?;
    c.queue(1, "tq", false)?;
    c.bind(1, "dq", "dex", "a.#")?;
    c.bind(1, "dq", "vex", "k")?;
    c.publish_persistent(1, "dex", "a.b", b"one", false)?;
    expect_ack(&mut c, 1)?;
    c.publish_persistent(1, "", "dq", b"two", false)?;
    expect_ack(&mut c, 1)?;
    c.publish_mode(1, "", "dq", b"volatile", false, None)?;
    expect_ack(&mut c, 1)?;
    c.publish_persistent(1, "", "tq", b"temp", false)?;
    expect_ack(&mut c, 1)?;
    // Acknowledge "one", then publish "three" with a confirm: the
    // confirm waits for a snapshot that includes the ack.
    let m = c.get(1, "dq", false)?.ok_or("the first persistent message is missing")?;
    if m.body != b"one" {
        return Err(format!("expected one, got {:?}", m.body));
    }
    c.ack(1, m.tag)?;
    c.publish_persistent(1, "", "dq", b"three", false)?;
    expect_ack(&mut c, 1)?;
    // Take "two" without acknowledging it, then close.
    let m = c.get(1, "dq", false)?.ok_or("the second persistent message is missing")?;
    if m.body != b"two" {
        return Err(format!("expected two, got {:?}", m.body));
    }
    c.close()?;
    std::thread::sleep(Duration::from_millis(800));
    Ok("host: amqp durable: setup ok\n".into())
}

/// Second boot: only the durable exchange, queue, binding and persistent
/// messages survived; the unacknowledged message is back, redelivered.
pub fn durable_verify(port: u16) -> Result<String> {
    let mut c = Client::connect(port, Duration::from_secs(30))?;
    c.open(1)?;
    if c.passive(1, "dq")?.is_some() {
        return Err("the durable queue did not survive".into());
    }
    let (count, _) = c.counts(1, "dq")?;
    if count != 2 {
        return Err(format!("durable queue held {count} messages, not 2"));
    }
    let mut out = String::from("host: amqp durable: durable queue held 2 messages\n");
    let mut other = Client::connect(port, Duration::from_secs(10))?;
    other.open(1)?;
    if other.passive(1, "tq")? != Some(404) {
        return Err("the non-durable queue survived".into());
    }
    out.push_str("host: amqp durable: non-durable queue gone\n");
    let m = c.get(1, "dq", false)?.ok_or("missing the redelivered message")?;
    if m.body != b"two" || !m.redelivered {
        return Err(format!("expected two redelivered, got {:?} redelivered={}", m.body, m.redelivered));
    }
    c.ack(1, m.tag)?;
    let m = c.get(1, "dq", false)?.ok_or("missing the acknowledged message")?;
    if m.body != b"three" || m.redelivered {
        return Err(format!("expected three, got {:?} redelivered={}", m.body, m.redelivered));
    }
    c.ack(1, m.tag)?;
    if c.get(1, "dq", false)?.is_some() {
        return Err("a message was not expected after three".into());
    }
    out.push_str("host: amqp durable: two redelivered and three kept\n");
    out.push_str("host: amqp durable: acknowledged message gone\n");
    c.confirm(1)?;
    c.publish_persistent(1, "dex", "a.c", b"four", false)?;
    expect_ack(&mut c, 1)?;
    let m = c.get(1, "dq", false)?.ok_or("missing four through the durable binding")?;
    if m.body != b"four" {
        return Err(format!("expected four, got {:?}", m.body));
    }
    c.ack(1, m.tag)?;
    out.push_str("host: amqp durable: binding survived with four\n");
    c.close()?;
    Ok(out)
}
