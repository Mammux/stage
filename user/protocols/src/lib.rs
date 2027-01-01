//! Typed wire protocols shared by Stage user-space services and clients
//! (design doc, "Typed protocols").
//!
//! Each module holds one service's requests and responses as `messages!`
//! tables and their codecs. The crate depends only on `abi`, so the codecs
//! are tested on the host, and `rt` builds on it: its own services (name
//! server, caretakers, supervisor) use these tables, and the typed clients
//! (`rt::fs::Fs`, `rt::console::Console`, `rt::program::Started`, ...) live
//! there, next to the executor they need.
#![no_std]

#[macro_use]
mod macros;

pub mod amqp;
pub mod blk;
pub mod bridge;
pub mod caretaker;
pub mod console;
pub mod display;
pub mod domain;
pub mod drawlist;
pub mod fs;
pub mod grant;
pub mod gpu;
pub mod input;
pub mod link;
pub mod manifest;
pub mod names;
pub mod peers;
pub mod program;
pub mod proxy;
pub mod trace;
pub mod users;
pub mod wire;


use abi::{CapSlot, Delivery, Error, Message};

#[doc(hidden)]
pub use abi as __abi;

/// A decoded request, with the caller's continuation and the badge of the
/// capability it came through.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Incoming<R> {
    pub request: R,
    pub reply: CapSlot,
    pub badge: u64,
}

impl<R> Incoming<R> {
    pub fn new(d: &Delivery, request: R) -> Self {
        Incoming { request, reply: d.reply, badge: d.badge }
    }
}

/// A message and its borrowed bulk payload, ready for `rt::send_buf`.
#[derive(Clone, Copy, Debug)]
pub struct Outbound<'a> {
    pub message: Message,
    pub payload: &'a [u8],
}

impl<'a> Outbound<'a> {
    pub const fn new(message: Message, payload: &'a [u8]) -> Self {
        Self { message, payload }
    }
}

/// The code carried by an `#error(code)` answer: the kernel's error
/// numbers, which services reuse with their own meaning. Each client maps
/// them to its service's error type, by the request that produced them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Code {
    BadCap,
    Dead,
    Full,
    BadAddr,
    Unknown(i64),
}

impl Code {
    pub const fn from_code(code: i64) -> Self {
        match Error::from_code(code) {
            Some(Error::BadCap) => Self::BadCap,
            Some(Error::Dead) => Self::Dead,
            Some(Error::Full) => Self::Full,
            Some(Error::BadAddr) => Self::BadAddr,
            None => Self::Unknown(code),
        }
    }

    pub const fn from_error(e: Error) -> Self {
        Self::from_code(e.code())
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

/// Why an incoming message could not be decoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecodeError {
    WrongKind { expected: u32, actual: u32 },
    UnknownTag(u64),
    Broken(u64),
    PayloadLength { expected: usize, actual: usize },
    /// A text field that is not UTF-8.
    NotUtf8,
}

/// The payload of `d`, checked against the length the kernel recorded.
#[doc(hidden)]
pub fn checked_payload<'a>(d: &Delivery, payload: &'a [u8]) -> Result<&'a [u8], DecodeError> {
    let expected = d.buf_len as usize;
    if payload.len() != expected {
        return Err(DecodeError::PayloadLength { expected, actual: payload.len() });
    }
    Ok(payload)
}

#[cfg(test)]
pub(crate) mod test_util {
    use abi::{CapSlot, Delivery, NO_CAP, PAYLOAD_MAX, PAYLOAD_OFFSET};

    #[repr(C, align(4096))]
    pub struct ReceivePage(pub [u8; 4096]);

    impl ReceivePage {
        pub fn delivery(&self) -> &Delivery {
            unsafe { &*(self.0.as_ptr() as *const Delivery) }
        }
        pub fn delivery_mut(&mut self) -> &mut Delivery {
            unsafe { &mut *(self.0.as_mut_ptr() as *mut Delivery) }
        }
        pub fn payload(&self) -> &[u8] {
            unsafe { self.delivery().payload() }
        }
    }

    /// A receive page holding one delivery, as the kernel writes it.
    pub fn delivery(tag: u64, kind: u32, data: [u64; 5], payload: &[u8]) -> ReceivePage {
        assert!(payload.len() <= PAYLOAD_MAX);
        let mut page = ReceivePage([0; 4096]);
        let record = Delivery { tag, data, badge: 0, caps: [NO_CAP; 2], reply: CapSlot(3), buf_len: payload.len() as u32, kind, cap_addr: [0; 2], cap_pages: [0; 2] };
        unsafe {
            (page.0.as_mut_ptr() as *mut Delivery).write(record);
            core::ptr::copy_nonoverlapping(payload.as_ptr(), page.0.as_mut_ptr().add(PAYLOAD_OFFSET), payload.len());
        }
        page
    }
}
