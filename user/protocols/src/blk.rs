//! The block driver protocol, version 1 (milestone 7, writes from
//! direction 13).
//!
//! The file system forwards its callers' continuations to the driver for
//! reads, so the driver's `#done` is also the answer to the file system's
//! `#read`: [`Done`] is shared by both protocols (see `fs::Response::Done`).

use abi::Delivery;

pub use crate::{Code, DecodeError, Outbound};

/// Sectors are 512 bytes.
pub const SECTOR: u64 = 512;

crate::messages! {
    /// Requests understood by the block driver (after its setup messages).
    pub request enum Request<'a> {
        /// `count` sectors (1..=4) from `sector`.
        Read("read") { word sector @ 0, word count @ 1 },
        /// Whole sectors of `data` (1..=4) to `sector`.
        Write("write") { word sector @ 0, payload data },
        /// Make every finished write durable.
        Flush("flush") {},
    }
}

crate::messages! {
    /// An answer from the block driver. `Done`: status 0 is success; a
    /// read carries the data. It is also the file-system protocol's answer
    /// to `fs::Request::Read`, whose continuation the file system forwards.
    pub reply enum Response<'a> {
        Done("done") { word status @ 0, word sector @ 1, payload data },
        Error("error") { code code @ 0 },
    }
}

/// A decoded block request, with its continuation and badge.
pub type Incoming<'a> = crate::Incoming<Request<'a>>;

/// Decode a block request; `Ok(None)` for other tags (setup and control).
pub fn decode_request<'a>(d: &Delivery, payload: &'a [u8]) -> Result<Option<Incoming<'a>>, DecodeError> {
    Ok(Request::decode(d, payload)?.map(|r| crate::Incoming::new(d, r)))
}

/// Whether a tag belongs to this protocol's requests.
pub const fn is_request_tag(t: u64) -> bool {
    Request::is_tag(t)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs;
    use abi::{kind, tag};
    use crate::test_util::delivery;

    #[test]
    fn requests_keep_v1_layout() {
        let r = Request::Read { sector: 9, count: 4 }.encode();
        assert_eq!((r.message.tag, r.message.data[0], r.message.data[1], r.payload), (tag!("read"), 9, 4, &[][..]));
        let w = Request::Write { sector: 7, data: &[1; 512] }.encode();
        assert_eq!((w.message.tag, w.message.data[0], w.payload.len()), (tag!("write"), 7, 512));
        assert_eq!(Request::Flush.encode().message.tag, tag!("flush"));
        let page = delivery(tag!("write"), kind::REQUEST, [7, 0, 0, 0, 0], &[1; 512]);
        let got = decode_request(page.delivery(), page.payload()).unwrap().unwrap();
        assert_eq!(got.request, Request::Write { sector: 7, data: &[1; 512] });
        let page = delivery(tag!("read"), kind::REPLY, [7, 1, 0, 0, 0], &[]);
        assert!(decode_request(page.delivery(), &[]).is_err());
        let page = delivery(tag!("init"), kind::REQUEST, [0; 5], &[]);
        assert_eq!(decode_request(page.delivery(), &[]), Ok(None));
    }

    /// The driver answers the file system's callers directly: its `#done`
    /// must decode as the file-system protocol's `Done`.
    #[test]
    fn driver_done_is_the_fs_read_answer() {
        let wire = Response::Done { status: 0, sector: 12, data: b"sector data" }.encode();
        let page = delivery(wire.message.tag, kind::REPLY, wire.message.data, wire.payload);
        assert_eq!(fs::Response::decode(page.delivery(), page.payload()), Ok(fs::Response::Done { status: 0, sector: 12, data: b"sector data" }));
        assert_eq!(Response::decode(page.delivery(), page.payload()), Ok(Response::Done { status: 0, sector: 12, data: b"sector data" }));
        let wire = Response::Error { code: Code::Full }.encode();
        let page = delivery(wire.message.tag, kind::REPLY, wire.message.data, wire.payload);
        assert_eq!(fs::Response::decode(page.delivery(), &[]), Ok(fs::Response::Error { code: Code::Full }));
    }
}
