//! The file-system service protocol, version 1.
//!
//! The codecs keep the original wire tags and layouts, so typed and
//! low-level clients interoperate. Every message is one row of the tables
//! below; `messages!` writes the enums, encoders and decoders.

use abi::{BrokenReason, Delivery, Error};

pub use crate::{Code, DecodeError, Outbound};

crate::messages! {
    /// Requests understood by the file-system service. `create`,
    /// `remove` and `mkdir` need a capability with `abi::fs::WRITE` (or
    /// root's own). Names are paths (`abi::disk::walk`), resolved from the
    /// capability's directory: the root, or the one a `dir` capability is
    /// confined to.
    pub request enum Request<'a> {
        Open("open") { payload name },
        /// `offset` is a multiple of 512. The block driver answers.
        Read("read") { word file @ 0, word offset @ 1 },
        /// The directory `path` (empty: the capability's own), from its
        /// `skip`th entry on. v1's `#list` is `skip` 0 and no path.
        List("list") { word skip @ 0, payload path },
        Create("create") { payload name },
        /// A file, or an empty directory; with `recursive` not 0, a
        /// directory and everything in it, in one step. v1's `#remove` is
        /// `recursive` 0.
        Remove("remove") { word recursive @ 0, payload name },
        /// Move or rename: `paths[..split]` becomes `paths[split..]`, in
        /// one step. An existing file there is replaced; a directory there
        /// is not.
        Rename("rename") { word split @ 0, payload paths },
        Mkdir("mkdir") { payload path },
        /// A capability confined to the directory `path`; read-only if
        /// `readonly` is not 0 or this capability is.
        Dir("dir") { word readonly @ 0, payload path },
    }
}

crate::messages! {
    /// Requests sent through a writer handle, not the file-system capability.
    pub request enum WriterRequest<'a> {
        Write("write") { payload data },
        Commit("commit") {},
        /// One-way: no reply continuation is required.
        Abort("abort") {},
    }
}

crate::messages! {
    /// A response from the file-system service (or, for `Read`, from the
    /// block driver: see `blk::Response::Done`).
    pub reply enum Response<'a> {
        File("file") { word index @ 0, word size @ 1 },
        Done("done") { word status @ 0, word sector @ 1, payload data },
        Files("files") { word count @ 0, word free_bytes @ 1, payload listing },
        /// `handle` is a receive-window capability; keep it before the
        /// handler ends.
        Writer("writer") { word room @ 0, cap handle @ 0 },
        /// `dir` is a receive-window capability; keep it before the
        /// handler ends.
        Directory("directory") { cap dir @ 0 },
        Ok("ok") { word value @ 0 },
        Error("error") { code code @ 0 },
    }
}

/// A decoded file-system request, with its continuation and badge.
pub type Incoming<'a> = crate::Incoming<Request<'a>>;

/// Decode a file-system request using the payload from the same delivery.
/// Unrecognized tags return `Ok(None)` for service-specific control messages.
pub fn decode_request<'a>(d: &Delivery, payload: &'a [u8]) -> Result<Option<Incoming<'a>>, DecodeError> {
    Ok(Request::decode(d, payload)?.map(|r| crate::Incoming::new(d, r)))
}

/// Whether a tag belongs to this protocol's requests, before decoding.
pub const fn is_request_tag(t: u64) -> bool {
    Request::is_tag(t)
}

/// What went wrong with a file-system request, in the file system's own
/// terms. Version 1 of the wire carries kernel error codes, so a client
/// maps them by the request that produced them ([`FsError::from_code`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FsError {
    /// `#open`: no file of that name; or a directory on the path does
    /// not exist.
    NotFound,
    /// A name on the path, or the one a directory was asked for, is a file.
    NotADirectory,
    /// The name is a directory, and the request needs a file.
    IsADirectory,
    /// `#remove` of a directory that is not empty.
    NotEmpty,
    /// `#mkdir` of a name that exists.
    Exists,
    /// The directory the capability is confined to was removed.
    Gone,
    /// `#rename` of a directory into itself or a directory inside it.
    IntoItself,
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
    /// Not a valid path (checked before sending).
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
    Mkdir,
    Dir,
    Rename,
}

impl FsError {
    /// The meaning of `#error(code)` in answer to `op`.
    pub const fn from_code(op: Op, code: Code) -> Self {
        match (op, code) {
            (_, Code::Unknown(c)) if c == abi::fs::NOT_FOUND => Self::NotFound,
            (_, Code::Unknown(c)) if c == abi::fs::NOT_DIR => Self::NotADirectory,
            (_, Code::Unknown(c)) if c == abi::fs::IS_DIR => Self::IsADirectory,
            (_, Code::Unknown(c)) if c == abi::fs::NOT_EMPTY => Self::NotEmpty,
            (_, Code::Unknown(c)) if c == abi::fs::EXISTS => Self::Exists,
            (_, Code::Unknown(c)) if c == abi::fs::INTO_ITSELF => Self::IntoItself,
            (Op::Open, Code::BadCap) => Self::NotFound,
            (Op::Mkdir | Op::Dir | Op::Rename, Code::BadCap) => Self::NotPermitted,
            (Op::Open | Op::List | Op::Create | Op::Remove | Op::Mkdir | Op::Dir | Op::Rename, Code::Dead) => Self::Gone,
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
            Self::NotADirectory => "not a directory",
            Self::IsADirectory => "is a directory",
            Self::NotEmpty => "the directory is not empty",
            Self::Exists => "it exists",
            Self::Gone => "the directory was removed",
            Self::IntoItself => "a directory cannot move into itself",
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

/// `Unavailable(Dead)` and friends print as the kernel error, so `ls` after
/// `revoke` still says `ls: Dead`.
impl From<abi::Error> for FsError {
    fn from(e: abi::Error) -> Self {
        FsError::Unavailable(e)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::delivery;
    use abi::{kind, tag, CapSlot, Delivery};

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

        // v1's #list: no words, no payload, which is skip 0 and the
        // capability's own directory.
        let list = Request::List { skip: 0, path: b"" }.encode();
        assert_eq!(list.message.tag, tag!("list"));
        assert_eq!(list.message.data, [0; 5]);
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

        let error = Response::Error { code: Code::Unknown(-99) }.encode();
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
        assert_eq!(Response::decode(d, &[]), Ok(Response::Error { code: Code::Full }));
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
            (Request::Remove { recursive: 0, name: b"old" }, tag!("remove"), &b"old"[..]),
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
    fn directory_requests_and_responses() {
        for (request, tag, word, payload) in [
            (Request::List { skip: 3, path: b"www" }, tag!("list"), 3, &b"www"[..]),
            (Request::Mkdir { path: b"a/b" }, tag!("mkdir"), 0, &b"a/b"[..]),
            (Request::Dir { readonly: 1, path: b"www" }, tag!("dir"), 1, &b"www"[..]),
            (Request::Remove { recursive: 1, name: b"docs" }, tag!("remove"), 1, &b"docs"[..]),
            (Request::Rename { split: 1, paths: b"ab/c" }, tag!("rename"), 1, &b"ab/c"[..]),
        ] {
            let wire = request.encode();
            assert_eq!((wire.message.tag, wire.message.data[0], wire.payload), (tag, word, payload));
            let page = delivery(tag, kind::REQUEST, [word, 0, 0, 0, 0], payload);
            let d = unsafe { &*(page.0.as_ptr() as *const Delivery) };
            assert_eq!(decode_request(d, unsafe { d.payload() }).unwrap().unwrap().request, request);
        }
        let wire = Response::Directory { dir: CapSlot(5) }.encode();
        assert_eq!((wire.message.tag, wire.message.caps[0]), (tag!("directory"), CapSlot(5)));
        let mut page = delivery(tag!("directory"), kind::REPLY, [0; 5], &[]);
        let d = unsafe { &mut *(page.0.as_mut_ptr() as *mut Delivery) };
        d.caps[0] = CapSlot(9);
        assert_eq!(Response::decode(d, &[]), Ok(Response::Directory { dir: CapSlot(9) }));
    }

    #[test]
    fn directory_error_codes() {
        let c = |c| Code::from_code(c);
        assert_eq!(FsError::from_code(Op::Create, c(abi::fs::NOT_FOUND)), FsError::NotFound);
        assert_eq!(FsError::from_code(Op::List, c(abi::fs::NOT_DIR)), FsError::NotADirectory);
        assert_eq!(FsError::from_code(Op::Open, c(abi::fs::IS_DIR)), FsError::IsADirectory);
        assert_eq!(FsError::from_code(Op::Remove, c(abi::fs::NOT_EMPTY)), FsError::NotEmpty);
        assert_eq!(FsError::from_code(Op::Mkdir, c(abi::fs::EXISTS)), FsError::Exists);
        assert_eq!(FsError::from_code(Op::Mkdir, Code::BadCap), FsError::NotPermitted);
        assert_eq!(FsError::from_code(Op::List, Code::Dead), FsError::Gone);
        assert_eq!(FsError::from_code(Op::Rename, c(abi::fs::INTO_ITSELF)), FsError::IntoItself);
        assert_eq!(FsError::from_code(Op::Rename, Code::BadCap), FsError::NotPermitted);
        // Badges: a directory capability is not a writer handle, and its id
        // comes back.
        let b = abi::fs::dir(77, true);
        assert_eq!((abi::fs::dir_id(b), b & abi::fs::WRITE != 0), (Some(77), true));
        assert_ne!(b & abi::fs::HANDLE, abi::fs::HANDLE);
        assert_eq!(abi::fs::dir_id(abi::fs::HANDLE | 5 << 8), None);
        assert_eq!(abi::fs::dir_id(abi::fs::WRITE | 1 << 62 | 10), None);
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
