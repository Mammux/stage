//! The block driver protocol, version 1 (milestone 7, writes from
//! direction 13).
//!
//! The file system forwards its callers' continuations to the driver for
//! reads, so the driver's `#done` is also the answer to the file system's
//! `#read`: [`Done`] is shared by both protocols (see `fs::Response::Done`).

use abi::{kind, tag, CapSlot, Delivery, Message};

use crate::{checked_payload, Code, DecodeError, Outbound};

/// Sectors are 512 bytes.
pub const SECTOR: u64 = 512;

/// Requests understood by the block driver (after its setup messages).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request<'a> {
    /// `count` sectors (1..=4) from `sector`.
    Read { sector: u64, count: u64 },
    /// Whole sectors of `data` (1..=4) to `sector`.
    Write { sector: u64, data: &'a [u8] },
    /// Make every finished write durable.
    Flush,
}

impl<'a> Request<'a> {
    pub fn encode(self) -> Outbound<'a> {
        match self {
            Self::Read { sector, count } => Outbound::new(Message::with(tag!("read"), [sector, count]), &[]),
            Self::Write { sector, data } => Outbound::new(Message::with(tag!("write"), [sector]), data),
            Self::Flush => Outbound::new(Message::new(tag!("flush")), &[]),
        }
    }

    /// Decode a request; `Ok(None)` for other tags (setup and control).
    pub fn decode(d: &Delivery, payload: &'a [u8]) -> Result<Option<Incoming<'a>>, DecodeError> {
        let request = match d.tag {
            t if t == tag!("read") => Self::Read { sector: d.data[0], count: d.data[1] },
            t if t == tag!("write") => Self::Write { sector: d.data[0], data: checked_payload(d, payload)? },
            t if t == tag!("flush") => Self::Flush,
            _ => return Ok(None),
        };
        if d.kind != kind::REQUEST {
            return Err(DecodeError::WrongKind { expected: kind::REQUEST, actual: d.kind });
        }
        Ok(Some(Incoming { request, reply: d.reply, badge: d.badge }))
    }
}

/// Whether a tag belongs to this protocol's requests.
pub const fn is_request_tag(t: u64) -> bool {
    t == tag!("read") || t == tag!("write") || t == tag!("flush")
}

/// A decoded request, with the caller's continuation and the badge of the
/// capability it came through.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Incoming<'a> {
    pub request: Request<'a>,
    pub reply: CapSlot,
    pub badge: u64,
}

/// `#done(status, sector)`: status 0 is success. A read carries the data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Done<'a> {
    pub status: u64,
    pub sector: u64,
    pub data: &'a [u8],
}

/// An answer from the block driver.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Response<'a> {
    Done(Done<'a>),
    Error(Code),
}

impl<'a> Response<'a> {
    pub fn encode(self) -> Outbound<'a> {
        match self {
            Self::Done(d) => Outbound::new(Message::with(tag!("done"), [d.status, d.sector]), d.data),
            Self::Error(code) => Outbound::new(Message::with(tag!("error"), [code.code()]), &[]),
        }
    }

    pub fn decode(d: &Delivery, payload: &'a [u8]) -> Result<Self, DecodeError> {
        if d.kind == kind::BROKEN {
            return Err(DecodeError::Broken(d.data[0]));
        }
        if d.kind != kind::REPLY {
            return Err(DecodeError::WrongKind { expected: kind::REPLY, actual: d.kind });
        }
        match d.tag {
            t if t == tag!("done") => Ok(Self::Done(Done { status: d.data[0], sector: d.data[1], data: checked_payload(d, payload)? })),
            t if t == tag!("error") => Ok(Self::Error(Code::from_code(d.data[0] as i64))),
            _ => Err(DecodeError::UnknownTag(d.tag)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs;
    use crate::test_util::delivery;

    #[test]
    fn requests_keep_v1_layout() {
        let r = Request::Read { sector: 9, count: 4 }.encode();
        assert_eq!((r.message.tag, r.message.data[0], r.message.data[1], r.payload), (tag!("read"), 9, 4, &[][..]));
        let w = Request::Write { sector: 7, data: &[1; 512] }.encode();
        assert_eq!((w.message.tag, w.message.data[0], w.payload.len()), (tag!("write"), 7, 512));
        assert_eq!(Request::Flush.encode().message.tag, tag!("flush"));
        let page = delivery(tag!("write"), kind::REQUEST, [7, 0, 0, 0, 0], &[1; 512]);
        let got = Request::decode(page.delivery(), page.payload()).unwrap().unwrap();
        assert_eq!(got.request, Request::Write { sector: 7, data: &[1; 512] });
        let page = delivery(tag!("read"), kind::REPLY, [7, 1, 0, 0, 0], &[]);
        assert!(Request::decode(page.delivery(), &[]).is_err());
        let page = delivery(tag!("init"), kind::REQUEST, [0; 5], &[]);
        assert_eq!(Request::decode(page.delivery(), &[]), Ok(None));
    }

    /// The driver answers the file system's callers directly: its `#done`
    /// must decode as the file-system protocol's `Done`.
    #[test]
    fn driver_done_is_the_fs_read_answer() {
        let wire = Response::Done(Done { status: 0, sector: 12, data: b"sector data" }).encode();
        let page = delivery(wire.message.tag, kind::REPLY, wire.message.data, wire.payload);
        assert_eq!(fs::Response::decode(page.delivery(), page.payload()), Ok(fs::Response::Done { status: 0, sector: 12, data: b"sector data" }));
        assert_eq!(Response::decode(page.delivery(), page.payload()), Ok(Response::Done(Done { status: 0, sector: 12, data: b"sector data" })));
        let wire = Response::Error(Code::Full).encode();
        let page = delivery(wire.message.tag, kind::REPLY, wire.message.data, wire.payload);
        assert_eq!(fs::Response::decode(page.delivery(), &[]), Ok(fs::Response::Error(Code::Full)));
    }
}
