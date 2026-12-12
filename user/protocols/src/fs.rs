//! The file-system service protocol, version 1.
//!
//! The codecs intentionally retain the original wire tags and layouts so
//! typed and low-level clients can interoperate.

use abi::{kind, tag, BrokenReason, CapSlot, Delivery, Error, Message};

use crate::checked_payload;
pub use crate::{Code, DecodeError, Outbound};

#[cfg(feature = "client")]
pub use crate::fs_client::{File, Fs, Listing, Writer};

/// Requests understood by the file-system service.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request<'a> {
    Open { name: &'a [u8] },
    Read { file: u64, offset: u64 },
    List,
    Create { name: &'a [u8] },
    Remove { name: &'a [u8] },
}

impl<'a> Request<'a> {
    pub fn encode(self) -> Outbound<'a> {
        match self {
            Self::Open { name } => Outbound::new(Message::new(tag!("open")), name),
            Self::Read { file, offset } => Outbound::new(Message::with(tag!("read"), [file, offset]), &[]),
            Self::List => Outbound::new(Message::new(tag!("list")), &[]),
            Self::Create { name } => Outbound::new(Message::new(tag!("create")), name),
            Self::Remove { name } => Outbound::new(Message::new(tag!("remove")), name),
        }
    }
}

/// Requests sent through a writer handle, not the file-system capability.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriterRequest<'a> {
    Write { data: &'a [u8] },
    Commit,
    /// One-way: no reply continuation is required.
    Abort,
}

impl<'a> WriterRequest<'a> {
    pub fn encode(self) -> Outbound<'a> {
        match self {
            Self::Write { data } => Outbound::new(Message::new(tag!("write")), data),
            Self::Commit => Outbound::new(Message::new(tag!("commit")), &[]),
            Self::Abort => Outbound::new(Message::new(tag!("abort")), &[]),
        }
    }

    pub fn decode(d: &Delivery, payload: &'a [u8]) -> Result<Option<Self>, DecodeError> {
        if d.tag != tag!("write") && d.tag != tag!("commit") && d.tag != tag!("abort") {
            return Ok(None);
        }
        if d.kind != kind::REQUEST {
            return Err(DecodeError::WrongKind { expected: kind::REQUEST, actual: d.kind });
        }
        let request = if d.tag == tag!("write") {
            Self::Write { data: checked_payload(d, payload)? }
        } else if d.tag == tag!("commit") {
            Self::Commit
        } else {
            Self::Abort
        };
        Ok(Some(request))
    }
}

/// A decoded request, including the reply continuation supplied by its caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Incoming<'a> {
    pub request: Request<'a>,
    pub reply: CapSlot,
    /// The badge of the capability the request came through.
    pub badge: u64,
}

/// Decode a file-system request using the payload from the same delivery.
/// Unrecognized tags return `Ok(None)` for service-specific control messages.
pub fn decode_request<'a>(d: &Delivery, payload: &'a [u8]) -> Result<Option<Incoming<'a>>, DecodeError> {
    if !is_request_tag(d.tag) {
        return Ok(None);
    }
    if d.kind != kind::REQUEST {
        return Err(DecodeError::WrongKind { expected: kind::REQUEST, actual: d.kind });
    }
    let request = match d.tag {
        t if t == tag!("open") => Request::Open { name: checked_payload(d, payload)? },
        t if t == tag!("read") => Request::Read { file: d.data[0], offset: d.data[1] },
        t if t == tag!("list") => Request::List,
        t if t == tag!("create") => Request::Create { name: checked_payload(d, payload)? },
        _ => Request::Remove { name: checked_payload(d, payload)? },
    };
    Ok(Some(Incoming { request, reply: d.reply, badge: d.badge }))
}

/// A response from the file-system service.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Response<'a> {
    File { index: u64, size: u64 },
    Done { status: u64, sector: u64, data: &'a [u8] },
    Files { count: u64, free_bytes: u64, listing: &'a [u8] },
    /// `handle` is a receive-window capability; keep it before the handler ends.
    Writer { room: u64, handle: CapSlot },
    Ok { value: u64 },
    Error(Code),
}

impl<'a> Response<'a> {
    pub fn encode(self) -> Outbound<'a> {
        match self {
            Self::File { index, size } => Outbound::new(Message::with(tag!("file"), [index, size]), &[]),
            Self::Done { status, sector, data } => Outbound::new(Message::with(tag!("done"), [status, sector]), data),
            Self::Files { count, free_bytes, listing } => Outbound::new(Message::with(tag!("files"), [count, free_bytes]), listing),
            Self::Writer { room, handle } => {
                let mut message = Message::with(tag!("writer"), [room]);
                message.caps[0] = handle;
                Outbound::new(message, &[])
            }
            Self::Ok { value } => Outbound::new(Message::with(tag!("ok"), [value]), &[]),
            Self::Error(error) => Outbound::new(Message::with(tag!("error"), [error.code()]), &[]),
        }
    }

    /// Decode using the payload from the same response. For executor replies,
    /// pass `reply.payload()` rather than calling `Delivery::payload` on the
    /// executor's copied header. Do not retain receive-page data across awaits.
    pub fn decode(d: &Delivery, payload: &'a [u8]) -> Result<Self, DecodeError> {
        if d.kind == kind::BROKEN {
            return Err(DecodeError::Broken(d.data[0]));
        }
        if d.kind != kind::REPLY {
            return Err(DecodeError::WrongKind { expected: kind::REPLY, actual: d.kind });
        }
        match d.tag {
            t if t == tag!("file") => Ok(Self::File { index: d.data[0], size: d.data[1] }),
            t if t == tag!("done") => Ok(Self::Done { status: d.data[0], sector: d.data[1], data: checked_payload(d, payload)? }),
            t if t == tag!("files") => Ok(Self::Files { count: d.data[0], free_bytes: d.data[1], listing: checked_payload(d, payload)? }),
            t if t == tag!("writer") => Ok(Self::Writer { room: d.data[0], handle: d.caps[0] }),
            t if t == tag!("ok") => Ok(Self::Ok { value: d.data[0] }),
            t if t == tag!("error") => Ok(Self::Error(Code::from_code(d.data[0] as i64))),
            _ => Err(DecodeError::UnknownTag(d.tag)),
        }
    }
}

/// What went wrong with a file-system request, in the file system's own
/// terms. Version 1 of the wire carries kernel error codes, so a client
/// maps them by the request that produced them ([`FsError::from_code`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FsError {
    /// `#open`: no file of that name.
    NotFound,
    /// `#create` through a capability without `abi::fs::WRITE`.
    NotPermitted,
    /// `#remove`: v1 answers both a missing file and a missing write right
    /// with the same code.
    NotFoundOrNotPermitted,
    /// The new version does not fit, or the directory is full.
    NoSpace,
    /// Too many files are being written, or too many reads wait for a
    /// restarting block driver.
    Busy,
    /// `#read`: the file was replaced or removed since it was opened.
    Changed,
    /// A writer handle that expired (idle for 30 s, or already finished).
    Expired,
    /// Not a valid file name (checked before sending).
    BadName,
    /// `#read`: the offset is not a multiple of 512 or is past the end.
    BadOffset,
    /// The disk failed.
    Io,
    /// The request could not be sent: the capability is dead (revoked,
    /// or the service is gone) or the mailbox is full.
    Unavailable(Error),
    /// The service dropped the request or died with it.
    Broken(BrokenReason),
    /// An answer that is not part of the protocol.
    Unexpected(u64),
}

/// The request an `#error(code)` answered, which decides what it means.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    Open,
    Read,
    List,
    Create,
    Remove,
    Write,
    Commit,
}

impl FsError {
    /// The meaning of `#error(code)` in answer to `op`.
    pub const fn from_code(op: Op, code: Code) -> Self {
        match (op, code) {
            (Op::Open, Code::BadCap) => Self::NotFound,
            (Op::Read, Code::Dead) => Self::Changed,
            (Op::Read, Code::BadAddr) => Self::BadOffset,
            (Op::Create, Code::BadCap) => Self::NotPermitted,
            (Op::Remove, Code::BadCap) => Self::NotFoundOrNotPermitted,
            (Op::Write | Op::Commit, Code::Dead) => Self::Expired,
            (Op::Write | Op::Commit, Code::Full) => Self::NoSpace,
            (_, Code::Full) => Self::Busy,
            // Names are checked before sending, so a v1 BadAddr from
            // #create, #remove, #write or #commit is a disk failure.
            (_, Code::BadAddr) => Self::Io,
            (_, c) => Self::Unexpected(c.code()),
        }
    }

    /// A short description, for messages to people.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotFound => "no such file",
            Self::NotPermitted => "not permitted",
            Self::NotFoundOrNotPermitted => "not permitted, or no such file",
            Self::NoSpace => "the disk is full",
            Self::Busy => "the file system is busy",
            Self::Changed => "the file changed meanwhile",
            Self::Expired => "the writer expired",
            Self::BadName => "bad name",
            Self::BadOffset => "bad offset",
            Self::Io => "a disk error",
            Self::Unavailable(Error::Dead) => "Dead",
            Self::Unavailable(Error::Full) => "Full",
            Self::Unavailable(Error::BadCap) => "BadCap",
            Self::Unavailable(Error::BadAddr) => "BadAddr",
            Self::Broken(_) => "no answer (#broken)",
            Self::Unexpected(_) => "unexpected answer",
        }
    }
}

impl core::fmt::Display for FsError {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Whether a tag belongs to this protocol, including before decoding kind.
pub const fn is_request_tag(tag_value: u64) -> bool {
    tag_value == tag!("open") || tag_value == tag!("read") || tag_value == tag!("list") || tag_value == tag!("create") || tag_value == tag!("remove")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::delivery;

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
        assert_eq!(decode_request(d, b"hello"), Ok(Some(Incoming { request: Request::Open { name: b"hello" }, reply: CapSlot(3), badge: 0 })));

        let page = delivery(tag!("read"), kind::REQUEST, [7, 1024, 0, 0, 0], &[]);
        let d = unsafe { &*(page.0.as_ptr() as *const Delivery) };
        assert_eq!(decode_request(d, &[]), Ok(Some(Incoming { request: Request::Read { file: 7, offset: 1024 }, reply: CapSlot(3), badge: 0 })));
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

        let error = Response::Error(Code::Unknown(-99)).encode();
        assert_eq!(error.message.tag, tag!("error"));
        assert_eq!(error.message.data[0] as i64, -99);
        assert_eq!(Code::from_code(-3), Code::Full);
        assert_eq!(Code::from_code(-99), Code::Unknown(-99));
    }

    #[test]
    fn response_payload_borrows_the_delivery_page() {
        let page = delivery(tag!("files"), kind::REPLY, [2, 4096, 0, 0, 0], b"a 1\nb 2\n");
        let d = unsafe { &*(page.0.as_ptr() as *const Delivery) };
        assert_eq!(Response::decode(d, unsafe { d.payload() }), Ok(Response::Files { count: 2, free_bytes: 4096, listing: b"a 1\nb 2\n" }));

        let page = delivery(tag!("error"), kind::REPLY, [Error::Full.code() as u64, 0, 0, 0, 0], &[]);
        let d = unsafe { &*(page.0.as_ptr() as *const Delivery) };
        assert_eq!(Response::decode(d, &[]), Ok(Response::Error(Code::Full)));
    }

    #[test]
    fn rejects_wrong_kinds_unknown_tags_and_broken_replies() {
        let page = delivery(tag!("list"), kind::NOTIFY, [0; 5], &[]);
        let d = unsafe { &*(page.0.as_ptr() as *const Delivery) };
        assert_eq!(decode_request(d, &[]), Err(DecodeError::WrongKind { expected: kind::REQUEST, actual: kind::NOTIFY }));

        let page = delivery(tag!("unexpected"), kind::REPLY, [0; 5], &[]);
        let d = unsafe { &*(page.0.as_ptr() as *const Delivery) };
        assert_eq!(Response::decode(d, &[]), Err(DecodeError::UnknownTag(tag!("unexpected"))));

        let page = delivery(tag!("broken"), kind::BROKEN, [2, 0, 0, 0, 0], &[]);
        let d = unsafe { &*(page.0.as_ptr() as *const Delivery) };
        assert_eq!(Response::decode(d, &[]), Err(DecodeError::Broken(2)));
    }

    #[test]
    fn writable_requests_and_responses_preserve_wire_layout() {
        for (request, tag, payload) in [
            (Request::Create { name: b"new" }, tag!("create"), &b"new"[..]),
            (Request::Remove { name: b"old" }, tag!("remove"), &b"old"[..]),
        ] {
            let wire = request.encode();
            assert_eq!((wire.message.tag, wire.payload), (tag, payload));
            let page = delivery(tag, kind::REQUEST, [0; 5], payload);
            let d = unsafe { &*(page.0.as_ptr() as *const Delivery) };
            assert_eq!(decode_request(d, unsafe { d.payload() }).unwrap().unwrap().request, request);
        }
        for (request, tag, payload) in [
            (WriterRequest::Write { data: b"data" }, tag!("write"), &b"data"[..]),
            (WriterRequest::Commit, tag!("commit"), &[][..]),
            (WriterRequest::Abort, tag!("abort"), &[][..]),
        ] {
            let wire = request.encode();
            assert_eq!((wire.message.tag, wire.payload), (tag, payload));
            let page = delivery(tag, kind::REQUEST, [0; 5], payload);
            let d = unsafe { &*(page.0.as_ptr() as *const Delivery) };
            assert_eq!(WriterRequest::decode(d, unsafe { d.payload() }), Ok(Some(request)));
        }
        let page = delivery(tag!("write"), kind::REPLY, [0; 5], b"data");
        let d = unsafe { &*(page.0.as_ptr() as *const Delivery) };
        assert_eq!(WriterRequest::decode(d, b"data"), Err(DecodeError::WrongKind { expected: kind::REQUEST, actual: kind::REPLY }));
        let page = delivery(tag!("write"), kind::REQUEST, [0; 5], b"data");
        let d = unsafe { &*(page.0.as_ptr() as *const Delivery) };
        assert_eq!(WriterRequest::decode(d, &[]), Err(DecodeError::PayloadLength { expected: 4, actual: 0 }));
        let wire = Response::Writer { room: 8192, handle: CapSlot(7) }.encode();
        assert_eq!((wire.message.tag, wire.message.data[0], wire.message.caps[0]), (tag!("writer"), 8192, CapSlot(7)));
        let mut page = delivery(tag!("writer"), kind::REPLY, [8192, 0, 0, 0, 0], &[]);
        let d = unsafe { &mut *(page.0.as_mut_ptr() as *mut Delivery) };
        d.caps[0] = CapSlot(9);
        assert_eq!(Response::decode(d, &[]), Ok(Response::Writer { room: 8192, handle: CapSlot(9) }));
        let wire = Response::Ok { value: 42 }.encode();
        assert_eq!((wire.message.tag, wire.message.data[0]), (tag!("ok"), 42));
        let page = delivery(tag!("ok"), kind::REPLY, [42, 0, 0, 0, 0], &[]);
        let d = unsafe { &*(page.0.as_ptr() as *const Delivery) };
        assert_eq!(Response::decode(d, &[]), Ok(Response::Ok { value: 42 }));
    }

    #[test]
    fn copied_header_uses_explicit_payload() {
        let page = delivery(tag!("files"), kind::REPLY, [1, 123, 0, 0, 0], b"actual listing");
        let header = unsafe { *(page.0.as_ptr() as *const Delivery) };
        let bytes = b"other listing!";
        assert_eq!(Response::decode(&header, bytes), Ok(Response::Files { count: 1, free_bytes: 123, listing: bytes }));
        assert_eq!(Response::decode(&header, &[]), Err(DecodeError::PayloadLength { expected: 14, actual: 0 }));
    }

    #[test]
    fn v1_error_codes_mean_what_the_request_makes_them_mean() {
        assert_eq!(FsError::from_code(Op::Open, Code::BadCap), FsError::NotFound);
        assert_eq!(FsError::from_code(Op::Create, Code::BadCap), FsError::NotPermitted);
        assert_eq!(FsError::from_code(Op::Remove, Code::BadCap), FsError::NotFoundOrNotPermitted);
        assert_eq!(FsError::from_code(Op::Read, Code::Dead), FsError::Changed);
        assert_eq!(FsError::from_code(Op::Read, Code::BadAddr), FsError::BadOffset);
        assert_eq!(FsError::from_code(Op::Read, Code::Full), FsError::Busy);
        assert_eq!(FsError::from_code(Op::Write, Code::Full), FsError::NoSpace);
        assert_eq!(FsError::from_code(Op::Commit, Code::Dead), FsError::Expired);
        assert_eq!(FsError::from_code(Op::Commit, Code::BadAddr), FsError::Io);
        assert_eq!(FsError::from_code(Op::List, Code::Unknown(-9)), FsError::Unexpected(-9i64 as u64));
    }
}
