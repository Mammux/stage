//! The file-system service protocol, version 1.
//!
//! The codecs intentionally retain the original wire tags and layouts so
//! typed and low-level clients can interoperate.

use abi::{kind, tag, CapSlot, Delivery, Error, Message};

use crate::Outbound;

/// Requests understood by the file-system service.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request<'a> {
    Open { name: &'a [u8] },
    Read { file: u64, offset: u64 },
    List,
}

impl<'a> Request<'a> {
    pub fn encode(self) -> Outbound<'a> {
        match self {
            Self::Open { name } => Outbound::new(Message::new(tag!("open")), name),
            Self::Read { file, offset } => Outbound::new(Message::with(tag!("read"), [file, offset]), &[]),
            Self::List => Outbound::new(Message::new(tag!("list")), &[]),
        }
    }
}

/// A decoded request, including the reply continuation supplied by its caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Incoming<'a> {
    pub request: Request<'a>,
    pub reply: CapSlot,
}

/// Decode a file-system request. Unrecognized tags return `Ok(None)` so a
/// service can continue handling its own control messages.
pub fn decode_request(d: &Delivery) -> Result<Option<Incoming<'_>>, DecodeError> {
    let request = match d.tag {
        t if t == tag!("open") => Request::Open { name: unsafe { d.payload() } },
        t if t == tag!("read") => Request::Read { file: d.data[0], offset: d.data[1] },
        t if t == tag!("list") => Request::List,
        _ => return Ok(None),
    };
    if d.kind != kind::REQUEST {
        return Err(DecodeError::WrongKind { expected: kind::REQUEST, actual: d.kind });
    }
    Ok(Some(Incoming { request, reply: d.reply }))
}

/// A response from the file-system service.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Response<'a> {
    File { index: u64, size: u64 },
    Done { status: u64, sector: u64, data: &'a [u8] },
    Files { count: u64, free_bytes: u64, listing: &'a [u8] },
    Error(FsError),
}

impl<'a> Response<'a> {
    pub fn encode(self) -> Outbound<'a> {
        match self {
            Self::File { index, size } => Outbound::new(Message::with(tag!("file"), [index, size]), &[]),
            Self::Done { status, sector, data } => Outbound::new(Message::with(tag!("done"), [status, sector]), data),
            Self::Files { count, free_bytes, listing } => Outbound::new(Message::with(tag!("files"), [count, free_bytes]), listing),
            Self::Error(error) => Outbound::new(Message::with(tag!("error"), [error.code()]), &[]),
        }
    }

    /// Decode a response without extending the lifetime of receive-page data.
    pub fn decode(d: &'a Delivery) -> Result<Self, DecodeError> {
        if d.kind == kind::BROKEN {
            return Err(DecodeError::Broken(d.data[0]));
        }
        if d.kind != kind::REPLY {
            return Err(DecodeError::WrongKind { expected: kind::REPLY, actual: d.kind });
        }
        match d.tag {
            t if t == tag!("file") => Ok(Self::File { index: d.data[0], size: d.data[1] }),
            t if t == tag!("done") => Ok(Self::Done { status: d.data[0], sector: d.data[1], data: unsafe { d.payload() } }),
            t if t == tag!("files") => Ok(Self::Files { count: d.data[0], free_bytes: d.data[1], listing: unsafe { d.payload() } }),
            t if t == tag!("error") => Ok(Self::Error(FsError::from_code(d.data[0] as i64))),
            _ => Err(DecodeError::UnknownTag(d.tag)),
        }
    }
}

/// Error codes used by the existing `#error(code)` response.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FsError {
    BadCap,
    Dead,
    Full,
    BadAddr,
    Unknown(i64),
}

impl FsError {
    pub const fn from_code(code: i64) -> Self {
        match Error::from_code(code) {
            Some(Error::BadCap) => Self::BadCap,
            Some(Error::Dead) => Self::Dead,
            Some(Error::Full) => Self::Full,
            Some(Error::BadAddr) => Self::BadAddr,
            None => Self::Unknown(code),
        }
    }

    pub const fn code(self) -> u64 {
        let code = match self {
            Self::BadCap => Error::BadCap.code(),
            Self::Dead => Error::Dead.code(),
            Self::Full => Error::Full.code(),
            Self::BadAddr => Error::BadAddr.code(),
            Self::Unknown(code) => code,
        };
        code as u64
    }
}

/// Why an incoming message could not be decoded as a protocol response.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecodeError {
    WrongKind { expected: u32, actual: u32 },
    UnknownTag(u64),
    Broken(u64),
}

/// Whether a tag belongs to this protocol, including before decoding kind.
pub const fn is_request_tag(tag_value: u64) -> bool {
    tag_value == tag!("open") || tag_value == tag!("read") || tag_value == tag!("list")
}

#[cfg(test)]
mod tests {
    use super::*;
    use abi::{NO_CAP, PAYLOAD_MAX, PAYLOAD_OFFSET};

    #[repr(C, align(4096))]
    struct ReceivePage([u8; 4096]);

    fn delivery(tag: u64, kind: u32, data: [u64; 5], payload: &[u8]) -> ReceivePage {
        assert!(payload.len() <= PAYLOAD_MAX);
        let mut page = ReceivePage([0; 4096]);
        let record = Delivery { tag, data, badge: 0, caps: [NO_CAP; 2], reply: CapSlot(3), buf_len: payload.len() as u32, kind, cap_addr: [0; 2], cap_pages: [0; 2] };
        unsafe {
            (page.0.as_mut_ptr() as *mut Delivery).write(record);
            core::ptr::copy_nonoverlapping(payload.as_ptr(), page.0.as_mut_ptr().add(PAYLOAD_OFFSET), payload.len());
        }
        page
    }

    #[test]
    fn request_codecs_keep_v1_tags_and_layout() {
        let open = Request::Open { name: b"hello" }.encode();
        assert_eq!(open.message.tag, tag!("open"));
        assert_eq!(open.message.data, [0; 5]);
        assert_eq!(open.payload, b"hello");

        let read = Request::Read { file: 7, offset: 1024 }.encode();
        assert_eq!(read.message.tag, tag!("read"));
        assert_eq!(&read.message.data[..2], &[7, 1024]);
        assert!(read.payload.is_empty());

        let list = Request::List.encode();
        assert_eq!(list.message.tag, tag!("list"));
        assert!(list.payload.is_empty());
    }

    #[test]
    fn decodes_requests_with_borrowed_name_and_reply_slot() {
        let page = delivery(tag!("open"), kind::REQUEST, [0; 5], b"hello");
        let d = unsafe { &*(page.0.as_ptr() as *const Delivery) };
        assert_eq!(decode_request(d), Ok(Some(Incoming { request: Request::Open { name: b"hello" }, reply: CapSlot(3) })));

        let page = delivery(tag!("read"), kind::REQUEST, [7, 1024, 0, 0, 0], &[]);
        let d = unsafe { &*(page.0.as_ptr() as *const Delivery) };
        assert_eq!(decode_request(d), Ok(Some(Incoming { request: Request::Read { file: 7, offset: 1024 }, reply: CapSlot(3) })));
    }

    #[test]
    fn response_codecs_preserve_words_payload_and_error_values() {
        let listing = b"hello 42\n";
        let encoded = Response::Files { count: 1, free_bytes: 4096, listing }.encode();
        assert_eq!(encoded.message.tag, tag!("files"));
        assert_eq!(&encoded.message.data[..2], &[1, 4096]);
        assert_eq!(encoded.payload, listing);

        let file = Response::File { index: 4, size: 8192 }.encode();
        assert_eq!(file.message.tag, tag!("file"));
        assert_eq!(&file.message.data[..2], &[4, 8192]);
        assert!(file.payload.is_empty());

        let done = Response::Done { status: 0, sector: 12, data: b"chunk" }.encode();
        assert_eq!(done.message.tag, tag!("done"));
        assert_eq!(&done.message.data[..2], &[0, 12]);
        assert_eq!(done.payload, b"chunk");

        let error = Response::Error(FsError::Unknown(-99)).encode();
        assert_eq!(error.message.tag, tag!("error"));
        assert_eq!(error.message.data[0] as i64, -99);
        assert_eq!(FsError::from_code(-3), FsError::Full);
        assert_eq!(FsError::from_code(-99), FsError::Unknown(-99));
    }

    #[test]
    fn response_payload_borrows_the_delivery_page() {
        let page = delivery(tag!("files"), kind::REPLY, [2, 4096, 0, 0, 0], b"a 1\nb 2\n");
        let d = unsafe { &*(page.0.as_ptr() as *const Delivery) };
        assert_eq!(Response::decode(d), Ok(Response::Files { count: 2, free_bytes: 4096, listing: b"a 1\nb 2\n" }));

        let page = delivery(tag!("error"), kind::REPLY, [Error::Full.code() as u64, 0, 0, 0, 0], &[]);
        let d = unsafe { &*(page.0.as_ptr() as *const Delivery) };
        assert_eq!(Response::decode(d), Ok(Response::Error(FsError::Full)));
    }

    #[test]
    fn rejects_wrong_kinds_unknown_tags_and_broken_replies() {
        let page = delivery(tag!("list"), kind::NOTIFY, [0; 5], &[]);
        let d = unsafe { &*(page.0.as_ptr() as *const Delivery) };
        assert_eq!(decode_request(d), Err(DecodeError::WrongKind { expected: kind::REQUEST, actual: kind::NOTIFY }));

        let page = delivery(tag!("unexpected"), kind::REPLY, [0; 5], &[]);
        let d = unsafe { &*(page.0.as_ptr() as *const Delivery) };
        assert_eq!(Response::decode(d), Err(DecodeError::UnknownTag(tag!("unexpected"))));

        let page = delivery(tag!("broken"), kind::BROKEN, [2, 0, 0, 0, 0], &[]);
        let d = unsafe { &*(page.0.as_ptr() as *const Delivery) };
        assert_eq!(Response::decode(d), Err(DecodeError::Broken(2)));
    }
}
