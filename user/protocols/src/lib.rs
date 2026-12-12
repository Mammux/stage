//! Typed wire protocols shared by Stage user-space services and clients
//! (design doc, "Typed protocols").
//!
//! Each module holds one service's requests and responses, their codecs,
//! and (with the `rt` feature, which pulls in the `rt` crate) a client type
//! whose `async` methods return owned results. Without the feature the
//! crate depends only on `abi`, so its codecs are tested on the host.
#![no_std]

#[macro_use]
mod macros;

pub mod blk;
pub mod console;
pub mod domain;
pub mod fs;
pub mod program;

#[cfg(feature = "rt")]
mod console_client;
#[cfg(feature = "rt")]
mod domain_client;
#[cfg(feature = "rt")]
mod fs_client;
#[cfg(feature = "rt")]
mod program_client;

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

/// Send `message` (any protocol message, or an [`Outbound`]) through `to`
/// with no continuation: how a service answers a request's `reply`.
#[cfg(feature = "rt")]
pub fn respond<'a>(to: CapSlot, message: impl Into<Outbound<'a>>) -> Result<u64, Error> {
    let w = message.into();
    rt::send_buf(to, abi::NO_CAP, &w.message, w.payload)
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
