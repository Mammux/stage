//! The link between two Stage instances (networked messages, step 2),
//! version 2: the frames two bridges exchange over one TCP connection.
//! Version 2 names the instances and secures the link:
//!
//! 1. Each side sends `Hello`: its name, its Ed25519 link host key and a
//!    fresh X25519 public key. A receiver refuses a name and key that are
//!    not in its `peers`.
//! 2. Both compute the X25519 secret and the transcript hash `H` of the
//!    two `Hello` frames as sent (the connecting side's first) and the
//!    secret, and each sends `Auth`: its host key's signature of `H`
//!    (`sshcrypto::link`). A receiver checks it against the key in the
//!    peer's `Hello`.
//! 3. Every frame a side sends after its `Auth` is sealed with
//!    `chacha20-poly1305@openssh.com` under its direction's key: the
//!    4-byte length is encrypted with the length key, the rest with the
//!    main key, and the 16-byte Poly1305 tag follows. Sequence numbers
//!    count sealed frames from 0 in each direction. A frame that fails its
//!    check ends the link.
//!
//! Until the peer's `Auth` checks, a side accepts only `Hello`, `Auth`,
//! `Ping`, `Pong` and `Bye`. Once up, either side may send `Rekey` with a
//! fresh X25519 ephemeral; after a short pause both sides derive new
//! directional keys and reset their sealed-frame sequence numbers.
//! See `user/bridge` for what they mean and the design document
//! "Stage networked messages: bridges and proxies".
//!
//! Every frame is a 4-byte little-endian length (of what follows), then a
//! 1-byte type and the type's fields, all little-endian. A frame is at
//! most [`FRAME_MAX`] bytes with its length, so one message with a full
//! 2 KiB payload fits. [`Frame::encode`] writes one; [`Frame::decode`]
//! reads one from the front of a byte stream that may stop anywhere,
//! answering `Ok(None)` until the whole frame is there.
//!
//! A cap descriptor is a byte of kind and a `u32`: [`CapDesc::None`],
//! [`CapDesc::Export`] (a new export of the sender, by the sender's id:
//! the receiver makes a proxy for it) or [`CapDesc::Yours`] (one of the
//! receiver's own exports coming home, reserved: version 1 never sends
//! it and refuses it).

use abi::PAYLOAD_MAX;

/// The version both ends send in `Hello`.
pub const VERSION: u16 = 2;
/// The longest instance name in `Hello`.
pub const NAME_MAX: usize = 16;
/// The longest frame, its length word included.
pub const FRAME_MAX: usize = 2200;
/// The export every link starts with: the peer's registry (a name server
/// that answers only for the names its side publishes).
pub const REGISTRY: u32 = 0;

const HELLO: u8 = 1;
const DELIVER: u8 = 2;
const ANSWER: u8 = 3;
const BROKEN: u8 = 4;
const DROP: u8 = 5;
const CREDIT: u8 = 6;
const PING: u8 = 7;
const PONG: u8 = 8;
const BYE: u8 = 9;
const AUTH: u8 = 10;
const REKEY: u8 = 11;

/// A capability inside a message on the wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CapDesc {
    None,
    /// A new export of the sender, by its export id.
    Export(u32),
    /// The receiver's own export, coming back (reserved in version 1).
    Yours(u32),
}

/// A message on the wire: what an `abi::Message` and its payload carry,
/// with capabilities as descriptors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Msg<'a> {
    pub tag: u64,
    pub data: [u64; 5],
    pub caps: [CapDesc; 2],
    pub payload: &'a [u8],
}

/// One frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Frame<'a> {
    /// First frame each way: the version, how many `Deliver` frames the
    /// sender may have outstanding (not yet acknowledged by `Credit`), and
    /// the sender's name (a length byte, then up to `NAME_MAX` bytes),
    /// its link host key and its X25519 public key for this link.
    Hello { version: u16, credit: u16, name: &'a [u8], key: [u8; 32], eph: [u8; 32] },
    /// The sender's host key's signature of the transcript hash.
    Auth { sig: [u8; 64] },
    /// A message for the receiver's export `target`. A `question` other
    /// than 0 asks for an `Answer` or a `Broken` under that id.
    Deliver { target: u32, question: u32, msg: Msg<'a> },
    /// The answer to the receiver's question, delivered as a reply.
    Answer { question: u32, msg: Msg<'a> },
    /// The receiver's question broke on the far side (`abi::BrokenReason`).
    Broken { question: u32, reason: u8 },
    /// The sender's proxies for the receiver's export `export` are gone,
    /// `count` of them.
    Drop { export: u32, count: u32 },
    /// The sender has delivered `n` more of the receiver's `Deliver`
    /// frames.
    Credit { n: u16 },
    Ping { nonce: u64 },
    Pong { nonce: u64 },
    /// A fresh X25519 ephemeral for an in-band rekey.
    Rekey { eph: [u8; 32] },
    /// The sender is closing the link.
    Bye { reason: u8 },
}

/// Why a stream cannot be read as frames. Any of them ends the link.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkError {
    /// The length word says more than `FRAME_MAX`, or less than a type.
    BadLength(u32),
    UnknownType(u8),
    /// The fields do not fill the frame exactly.
    BadFields(u8),
    /// A cap descriptor of an unknown kind.
    BadCap(u8),
    /// A payload longer than `abi::PAYLOAD_MAX`.
    PayloadTooLong(usize),
}

/// Bytes of a message on the wire without its payload: tag, data, two
/// descriptors, payload length.
const MSG_FIXED: usize = 8 + 40 + 2 * 5 + 2;

/// Writes fields into a slice, little-endian.
struct Put<'b> {
    out: &'b mut [u8],
    at: usize,
}

impl Put<'_> {
    fn bytes(&mut self, b: &[u8]) {
        self.out[self.at..self.at + b.len()].copy_from_slice(b);
        self.at += b.len();
    }
    fn u8(&mut self, v: u8) {
        self.bytes(&[v]);
    }
    fn u16(&mut self, v: u16) {
        self.bytes(&v.to_le_bytes());
    }
    fn u32(&mut self, v: u32) {
        self.bytes(&v.to_le_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.bytes(&v.to_le_bytes());
    }
    fn msg(&mut self, m: &Msg) {
        self.u64(m.tag);
        for w in m.data {
            self.u64(w);
        }
        for c in m.caps {
            let (k, v) = match c {
                CapDesc::None => (0, 0),
                CapDesc::Export(e) => (1, e),
                CapDesc::Yours(e) => (2, e),
            };
            self.u8(k);
            self.u32(v);
        }
        self.u16(m.payload.len() as u16);
        self.bytes(m.payload);
    }
}

/// Reads fields from a slice, little-endian; `None` past its end.
struct Get<'a> {
    b: &'a [u8],
    at: usize,
}

impl<'a> Get<'a> {
    fn bytes(&mut self, n: usize) -> Option<&'a [u8]> {
        let s = self.b.get(self.at..self.at.checked_add(n)?)?;
        self.at += n;
        Some(s)
    }
    fn u8(&mut self) -> Option<u8> {
        Some(self.bytes(1)?[0])
    }
    fn u16(&mut self) -> Option<u16> {
        Some(u16::from_le_bytes(self.bytes(2)?.try_into().ok()?))
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.bytes(4)?.try_into().ok()?))
    }
    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.bytes(8)?.try_into().ok()?))
    }
}

impl<'a> Frame<'a> {
    /// The frame's length on the wire, its length word included.
    pub fn len(&self) -> usize {
        4 + 1
            + match self {
                Frame::Hello { name, .. } => 5 + name.len() + 64,
                Frame::Auth { .. } => 64,
                Frame::Deliver { msg, .. } => 8 + MSG_FIXED + msg.payload.len(),
                Frame::Answer { msg, .. } => 4 + MSG_FIXED + msg.payload.len(),
                Frame::Broken { .. } => 5,
                Frame::Drop { .. } => 8,
                Frame::Credit { .. } => 2,
                Frame::Ping { .. } | Frame::Pong { .. } => 8,
                Frame::Rekey { .. } => 32,
                Frame::Bye { .. } => 1,
            }
    }

    /// Never empty: every frame has a length word and a type.
    pub fn is_empty(&self) -> bool {
        false
    }

    /// Write the frame to the front of `out`; returns its length, or
    /// `None` if `out` is too short or a payload is longer than
    /// `abi::PAYLOAD_MAX`.
    pub fn encode(&self, out: &mut [u8]) -> Option<usize> {
        let n = self.len();
        if out.len() < n || n > FRAME_MAX {
            return None;
        }
        if let Frame::Hello { name, .. } = self {
            if name.len() > NAME_MAX {
                return None;
            }
        }
        if let Frame::Deliver { msg, .. } | Frame::Answer { msg, .. } = self {
            if msg.payload.len() > PAYLOAD_MAX {
                return None;
            }
        }
        let mut p = Put { out, at: 0 };
        p.u32(n as u32 - 4);
        match *self {
            Frame::Hello { version, credit, name, key, eph } => {
                p.u8(HELLO);
                p.u16(version);
                p.u16(credit);
                p.u8(name.len() as u8);
                p.bytes(name);
                p.bytes(&key);
                p.bytes(&eph);
            }
            Frame::Auth { sig } => {
                p.u8(AUTH);
                p.bytes(&sig);
            }
            Frame::Deliver { target, question, ref msg } => {
                p.u8(DELIVER);
                p.u32(target);
                p.u32(question);
                p.msg(msg);
            }
            Frame::Answer { question, ref msg } => {
                p.u8(ANSWER);
                p.u32(question);
                p.msg(msg);
            }
            Frame::Broken { question, reason } => {
                p.u8(BROKEN);
                p.u32(question);
                p.u8(reason);
            }
            Frame::Drop { export, count } => {
                p.u8(DROP);
                p.u32(export);
                p.u32(count);
            }
            Frame::Credit { n } => {
                p.u8(CREDIT);
                p.u16(n);
            }
            Frame::Ping { nonce } => {
                p.u8(PING);
                p.u64(nonce);
            }
            Frame::Pong { nonce } => {
                p.u8(PONG);
                p.u64(nonce);
            }
            Frame::Rekey { eph } => {
                p.u8(REKEY);
                p.bytes(&eph);
            }
            Frame::Bye { reason } => {
                p.u8(BYE);
                p.u8(reason);
            }
        }
        debug_assert_eq!(p.at, n);
        Some(n)
    }

    /// Read one frame from the front of `stream`: the frame and the bytes
    /// it took, `Ok(None)` if the stream does not hold a whole frame yet,
    /// or the reason the stream is not a link. The frame borrows its
    /// payload from `stream`.
    pub fn decode(stream: &'a [u8]) -> Result<Option<(Frame<'a>, usize)>, LinkError> {
        let Some(len) = stream.get(..4) else { return Ok(None) };
        let len = u32::from_le_bytes(len.try_into().unwrap());
        if len == 0 || len as usize + 4 > FRAME_MAX {
            return Err(LinkError::BadLength(len));
        }
        let total = 4 + len as usize;
        let Some(body) = stream.get(4..total) else { return Ok(None) };
        let ty = body[0];
        let mut g = Get { b: &body[1..], at: 0 };
        let bad = LinkError::BadFields(ty);
        let f = match ty {
            HELLO => {
                let (version, credit) = (g.u16().ok_or(bad)?, g.u16().ok_or(bad)?);
                let n = g.u8().ok_or(bad)? as usize;
                if n > NAME_MAX {
                    return Err(bad);
                }
                let name = g.bytes(n).ok_or(bad)?;
                let key = g.bytes(32).ok_or(bad)?.try_into().unwrap();
                Frame::Hello { version, credit, name, key, eph: g.bytes(32).ok_or(bad)?.try_into().unwrap() }
            }
            AUTH => Frame::Auth { sig: g.bytes(64).ok_or(bad)?.try_into().unwrap() },
            DELIVER => {
                let target = g.u32().ok_or(bad)?;
                let question = g.u32().ok_or(bad)?;
                Frame::Deliver { target, question, msg: read_msg(&mut g, ty)? }
            }
            ANSWER => {
                let question = g.u32().ok_or(bad)?;
                Frame::Answer { question, msg: read_msg(&mut g, ty)? }
            }
            BROKEN => Frame::Broken { question: g.u32().ok_or(bad)?, reason: g.u8().ok_or(bad)? },
            DROP => Frame::Drop { export: g.u32().ok_or(bad)?, count: g.u32().ok_or(bad)? },
            CREDIT => Frame::Credit { n: g.u16().ok_or(bad)? },
            PING => Frame::Ping { nonce: g.u64().ok_or(bad)? },
            PONG => Frame::Pong { nonce: g.u64().ok_or(bad)? },
            REKEY => Frame::Rekey { eph: g.bytes(32).ok_or(bad)?.try_into().unwrap() },
            BYE => Frame::Bye { reason: g.u8().ok_or(bad)? },
            t => return Err(LinkError::UnknownType(t)),
        };
        if g.at != len as usize - 1 {
            return Err(bad);
        }
        Ok(Some((f, total)))
    }
}

fn read_msg<'a>(g: &mut Get<'a>, ty: u8) -> Result<Msg<'a>, LinkError> {
    let bad = LinkError::BadFields(ty);
    let tag = g.u64().ok_or(bad)?;
    let mut data = [0u64; 5];
    for w in &mut data {
        *w = g.u64().ok_or(bad)?;
    }
    let mut caps = [CapDesc::None; 2];
    for c in &mut caps {
        let k = g.u8().ok_or(bad)?;
        let v = g.u32().ok_or(bad)?;
        *c = match k {
            0 => CapDesc::None,
            1 => CapDesc::Export(v),
            2 => CapDesc::Yours(v),
            k => return Err(LinkError::BadCap(k)),
        };
    }
    let n = g.u16().ok_or(bad)? as usize;
    if n > PAYLOAD_MAX {
        return Err(LinkError::PayloadTooLong(n));
    }
    let payload = g.bytes(n).ok_or(bad)?;
    Ok(Msg { tag, data, caps, payload })
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::vec::Vec;

    fn sample(payload: &[u8]) -> Msg<'_> {
        Msg { tag: 0x1122_3344_5566_7788, data: [1, 2, 3, 4, u64::MAX], caps: [CapDesc::Export(7), CapDesc::None], payload }
    }

    fn all(payload: &[u8]) -> Vec<Frame<'_>> {
        std::vec![
            Frame::Hello { version: VERSION, credit: 64, name: b"alpha", key: [0x5a; 32], eph: [0xa5; 32] },
            Frame::Auth { sig: [0x3c; 64] },
            Frame::Deliver { target: 3, question: 9, msg: sample(payload) },
            Frame::Answer { question: 9, msg: sample(payload) },
            Frame::Broken { question: 9, reason: 2 },
            Frame::Drop { export: 7, count: 1 },
            Frame::Credit { n: 5 },
            Frame::Ping { nonce: 42 },
            Frame::Pong { nonce: 42 },
            Frame::Rekey { eph: [0x69; 32] },
            Frame::Bye { reason: 0 },
        ]
    }

    #[test]
    fn round_trip() {
        let big = [0xa5u8; PAYLOAD_MAX];
        for p in [&b""[..], b"hello", &big[..]] {
            for f in all(p) {
                let mut buf = [0u8; FRAME_MAX];
                let n = f.encode(&mut buf).unwrap();
                assert_eq!(n, f.len());
                assert_eq!(Frame::decode(&buf[..n]), Ok(Some((f, n))));
            }
        }
    }

    #[test]
    fn keeps_v2_layout() {
        let mut buf = [0u8; 128];
        let n = Frame::Hello { version: 2, credit: 64, name: b"ab", key: [7; 32], eph: [8; 32] }.encode(&mut buf).unwrap();
        assert_eq!(&buf[..12], &[72, 0, 0, 0, 1, 2, 0, 64, 0, 2, b'a', b'b']);
        assert_eq!((&buf[12..44], &buf[44..n]), (&[7; 32][..], &[8; 32][..]));
        assert_eq!(Frame::Hello { version: 2, credit: 64, name: &[b'x'; NAME_MAX + 1], key: [0; 32], eph: [0; 32] }.encode(&mut buf), None);
        let n = Frame::Auth { sig: [9; 64] }.encode(&mut buf).unwrap();
        assert_eq!((&buf[..5], &buf[5..n]), (&[65, 0, 0, 0, 10][..], &[9; 64][..]));
        let n = Frame::Drop { export: 0x0102_0304, count: 1 }.encode(&mut buf).unwrap();
        assert_eq!(&buf[..n], &[9, 0, 0, 0, 5, 4, 3, 2, 1, 1, 0, 0, 0]);
        let n = Frame::Rekey { eph: [0x11; 32] }.encode(&mut buf).unwrap();
        assert_eq!((n, &buf[..6], &buf[6..n]), (37, &[33, 0, 0, 0, 11, 0x11][..], &[0x11; 31][..]));
        let m = Msg { tag: 1, data: [2, 0, 0, 0, 0], caps: [CapDesc::Export(3), CapDesc::Yours(4)], payload: b"ab" };
        let n = Frame::Deliver { target: 5, question: 6, msg: m }.encode(&mut buf[..]).unwrap();
        assert_eq!(n, 4 + 1 + 8 + 8 + 40 + 10 + 2 + 2);
        assert_eq!(&buf[..5], &[(n - 4) as u8, 0, 0, 0, 2]);
        assert_eq!(&buf[5..13], &[5, 0, 0, 0, 6, 0, 0, 0]);
        assert_eq!(&buf[13..21], &1u64.to_le_bytes());
        assert_eq!(&buf[61..71], &[1, 3, 0, 0, 0, 2, 4, 0, 0, 0]);
        assert_eq!(&buf[71..75], &[2, 0, b'a', b'b']);
        // The largest message fits a frame.
        assert!(Frame::Deliver { target: 0, question: 0, msg: sample(&[0; PAYLOAD_MAX]) }.len() <= FRAME_MAX);
    }

    #[test]
    fn decodes_a_stream_in_any_split() {
        let mut stream = Vec::new();
        let frames = all(b"payload bytes");
        for f in &frames {
            let mut buf = [0u8; FRAME_MAX];
            let n = f.encode(&mut buf).unwrap();
            stream.extend_from_slice(&buf[..n]);
        }
        // Feed the stream in pieces of every size from 1 to 97 bytes, as
        // TCP may split it, and decode whatever is complete.
        for step in 1..98 {
            let mut have = Vec::new();
            let mut got = Vec::new();
            for chunk in stream.chunks(step) {
                have.extend_from_slice(chunk);
                while let Some((f, n)) = Frame::decode(&have).unwrap() {
                    got.push(std::format!("{f:?}"));
                    have.drain(..n);
                }
            }
            assert!(have.is_empty());
            assert_eq!(got, frames.iter().map(|f| std::format!("{f:?}")).collect::<Vec<_>>());
        }
    }

    #[test]
    fn refuses_garbage() {
        // A length past the largest frame, or none at all.
        assert_eq!(Frame::decode(&[0xff, 0xff, 0, 0, 1]), Err(LinkError::BadLength(0xffff)));
        assert_eq!(Frame::decode(&[0, 0, 0, 0]), Err(LinkError::BadLength(0)));
        // An unknown type.
        assert_eq!(Frame::decode(&[1, 0, 0, 0, 99]), Err(LinkError::UnknownType(99)));
        // A frame whose fields are short of, or past, its length.
        assert_eq!(Frame::decode(&[3, 0, 0, 0, HELLO, 1, 0]), Err(LinkError::BadFields(HELLO)));
        assert_eq!(Frame::decode(&[7, 0, 0, 0, HELLO, 2, 0, 64, 0, 0, 0]), Err(LinkError::BadFields(HELLO)));
        // A name longer than it says, or longer than NAME_MAX.
        assert_eq!(Frame::decode(&[7, 0, 0, 0, HELLO, 2, 0, 64, 0, 2, b'a']), Err(LinkError::BadFields(HELLO)));
        assert_eq!(Frame::decode(&[6, 0, 0, 0, HELLO, 2, 0, 64, 0, 17]), Err(LinkError::BadFields(HELLO)));
        // A bad cap descriptor kind, and a payload length past the limit.
        let mut buf = [0u8; FRAME_MAX];
        let n = Frame::Answer { question: 1, msg: sample(b"x") }.encode(&mut buf).unwrap();
        let caps_at = 4 + 1 + 4 + 8 + 40;
        let mut bad = buf;
        bad[caps_at] = 7;
        assert_eq!(Frame::decode(&bad[..n]), Err(LinkError::BadCap(7)));
        let mut bad = buf;
        bad[caps_at + 10..caps_at + 12].copy_from_slice(&(PAYLOAD_MAX as u16 + 1).to_le_bytes());
        assert_eq!(Frame::decode(&bad[..n]), Err(LinkError::PayloadTooLong(PAYLOAD_MAX + 1)));
        // A truncated frame waits for more.
        assert_eq!(Frame::decode(&buf[..n - 1]), Ok(None));
        assert_eq!(Frame::decode(&buf[..3]), Ok(None));
        // Every prefix of random bytes either waits, fails or decodes;
        // nothing panics.
        let mut x = 0x2545_f491_4f6c_dd1du64;
        for _ in 0..2000 {
            let mut junk = [0u8; 96];
            for b in &mut junk {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                *b = x as u8;
            }
            junk[1] = 0;
            junk[2] = 0;
            junk[3] = 0;
            junk[4] %= 12;
            for end in 0..junk.len() {
                let _ = Frame::decode(&junk[..end]);
            }
        }
    }

    #[test]
    fn encode_refuses_what_does_not_fit() {
        let mut small = [0u8; 8];
        assert_eq!(Frame::Ping { nonce: 1 }.encode(&mut small), None);
        let mut buf = [0u8; 4096];
        let big = [0u8; PAYLOAD_MAX + 1];
        assert_eq!(Frame::Answer { question: 1, msg: sample(&big) }.encode(&mut buf), None);
    }
}
