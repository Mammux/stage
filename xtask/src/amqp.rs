//! A small blocking AMQP 0-9-1 client on `stage-amqp`'s codec, for
//! `demo=net amqp`: it talks to `amqpd` through the forwarded port.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

use amqp::wire::{parse_frame, simple_properties, ContentHeader, Frame, Method, Table, Writer, FRAME_BODY, FRAME_HEADER, FRAME_HEARTBEAT, FRAME_METHOD, PROTOCOL_HEADER};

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
    GetOk(u16, Message),
}

pub struct Client {
    s: TcpStream,
    buf: Vec<u8>,
    frame_max: usize,
    /// Deliveries that came while waiting for a method.
    pub held: Vec<(u16, Message)>,
}

fn io(e: std::io::Error) -> String {
    e.to_string()
}

impl Client {
    /// Connect to `127.0.0.1:port` and open a connection as guest.
    /// Retries for `wait` while nobody listens (slirp accepts and closes).
    pub fn connect(port: u16, wait: Duration) -> Result<Client> {
        let t0 = Instant::now();
        loop {
            match Self::try_connect(port) {
                Ok(c) => return Ok(c),
                Err(e) if t0.elapsed() > wait => return Err(format!("could not open an AMQP connection: {e}")),
                Err(_) => std::thread::sleep(Duration::from_millis(300)),
            }
        }
    }

    fn try_connect(port: u16) -> Result<Client> {
        let s = TcpStream::connect(("127.0.0.1", port)).map_err(io)?;
        s.set_read_timeout(Some(Duration::from_secs(20))).map_err(io)?;
        s.set_nodelay(true).map_err(io)?;
        let mut c = Client { s, buf: Vec::new(), frame_max: 4096, held: Vec::new() };
        c.s.write_all(&PROTOCOL_HEADER).map_err(io)?;
        let (_, p) = c.method()?;
        match Method::decode(&p) {
            Ok(Method::ConnectionStart { mechanisms, .. }) if mechanisms == b"PLAIN" => {}
            other => return Err(format!("expected connection.start, got {other:?}")),
        }
        c.send(0, &Method::ConnectionStartOk { client_properties: Table::EMPTY, mechanism: b"PLAIN", response: b"\0guest\0guest", locale: b"en_US" })?;
        let (_, p) = c.method()?;
        let Ok(Method::ConnectionTune { channel_max, frame_max, heartbeat }) = Method::decode(&p) else { return Err("expected connection.tune".into()) };
        c.frame_max = frame_max as usize;
        c.send(0, &Method::ConnectionTuneOk { channel_max, frame_max, heartbeat })?;
        c.send(0, &Method::ConnectionOpen { vhost: b"/" })?;
        c.expect(0, |m| matches!(m, Method::ConnectionOpenOk))?;
        Ok(c)
    }

    /// Write raw bytes (for tests of bad input).
    pub fn raw(&mut self, b: &[u8]) -> Result<()> {
        self.s.write_all(b).map_err(io)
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
        let (deliver, msg) = match Method::decode(&p) {
            Ok(Method::BasicDeliver { delivery_tag, redelivered, key, .. }) => (true, Message { tag: delivery_tag, key: key.to_vec(), body: Vec::new(), redelivered }),
            Ok(Method::BasicGetOk { delivery_tag, redelivered, key, .. }) => (false, Message { tag: delivery_tag, key: key.to_vec(), body: Vec::new(), redelivered }),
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
        Ok(if deliver { Got::Deliver(ch, msg) } else { Got::GetOk(ch, msg) })
    }

    /// The next method frame, keeping deliveries that come first.
    pub fn method(&mut self) -> Result<(u16, Vec<u8>)> {
        loop {
            match self.next()? {
                Got::Method(ch, p) => return Ok((ch, p)),
                Got::Deliver(ch, m) => self.held.push((ch, m)),
                Got::GetOk(..) => return Err("unexpected basic.get-ok".into()),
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
        self.send(ch, &Method::ExchangeDeclare { exchange: name.as_bytes(), kind: kind.as_bytes(), passive: false, durable: false, auto_delete: false, internal: false, no_wait: false, arguments: Table::EMPTY })?;
        self.expect(ch, |m| matches!(m, Method::ExchangeDeclareOk)).map(drop)
    }

    /// Declare a queue (`""`: the broker names it): its name.
    pub fn queue(&mut self, ch: u16, name: &str, exclusive: bool) -> Result<String> {
        self.send(ch, &Method::QueueDeclare { queue: name.as_bytes(), passive: false, durable: false, exclusive, auto_delete: false, no_wait: false, arguments: Table::EMPTY })?;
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
        let mut b = vec![0u8; body.len() + 1024 + body.len() / 512 * 8];
        let mut w = Writer::new(&mut b);
        w.method(ch, &Method::BasicPublish { exchange: exchange.as_bytes(), key: key.as_bytes(), mandatory: false, immediate: false });
        let mut props = [0u8; 64];
        let mut p = Writer::new(&mut props);
        simple_properties(&mut p, Some(b"text/plain"), None);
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
