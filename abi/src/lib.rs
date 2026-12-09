//! Types shared by the Stage kernel and the user-side runtime.
//!
//! Everything here is `no_std`, `repr(C)` where it crosses the user/kernel
//! boundary, and free of hardware dependencies so it can be unit-tested on
//! the host with `cargo test-host`.
#![no_std]

/// A message fits in registers on the fast path: a selector tag, five data
/// words and up to two transferred capabilities. Larger payloads go through
/// a shared buffer referenced by a capability.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Message {
    /// Selector, e.g. `tag!("read")`, `tag!("boot")`.
    pub tag: u64,
    pub data: [u64; 5],
    /// Capabilities transferred with the message.
    pub caps: [CapSlot; 2],
}

impl Message {
    /// A message with only a tag.
    pub const fn new(tag: u64) -> Self {
        Message { tag, data: [0; 5], caps: [NO_CAP; 2] }
    }

    /// A message with a tag and the first `N` data words set.
    pub fn with<const N: usize>(tag: u64, words: [u64; N]) -> Self {
        assert!(N <= 5, "a message carries at most five data words");
        let mut m = Message::new(tag);
        m.data[..N].copy_from_slice(&words);
        m
    }
}

/// Index into the sender's (on send) or receiver's (on delivery) cap table.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CapSlot(pub u32);

/// "No capability" marker for unused cap fields and the reply slot.
pub const NO_CAP: CapSlot = CapSlot(u32::MAX);

/// System call numbers (in `a7`).
pub mod syscall {
    pub const SEND: usize = 0;
    pub const DONE: usize = 1;
    pub const MINT: usize = 2;
    pub const DROP: usize = 3;
    pub const DEBUG: usize = 4;
}

/// Errors returned by system calls and by in-kernel sends.
/// Values are what user code sees in `a0` (negative).
#[repr(i64)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// Empty slot or missing rights.
    BadCap = -1,
    /// The target actor was destroyed (stale generation).
    Dead = -2,
    /// Receiver mailbox or sender budget exhausted.
    Full = -3,
    /// Message pointer outside the caller's domain.
    BadAddr = -4,
}

impl Error {
    pub const fn code(self) -> i64 {
        self as i64
    }

    pub const fn from_code(code: i64) -> Option<Error> {
        match code {
            -1 => Some(Error::BadCap),
            -2 => Some(Error::Dead),
            -3 => Some(Error::Full),
            -4 => Some(Error::BadAddr),
            _ => None,
        }
    }
}

/// 64-bit FNV-1a hash of a selector name, usable in `const` context.
pub const fn tag_of(name: &str) -> u64 {
    let bytes = name.as_bytes();
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut i = 0;
    while i < bytes.len() {
        hash ^= bytes[i] as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        i += 1;
    }
    hash
}

/// `tag!("read")` turns a selector name into a message tag at compile time.
#[macro_export]
macro_rules! tag {
    ($name:literal) => {{
        const T: u64 = $crate::tag_of($name);
        T
    }};
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tags_are_stable_and_distinct() {
        assert_eq!(tag!("boot"), tag_of("boot"));
        assert_ne!(tag!("read"), tag!("write"));
        // FNV-1a reference value for the empty string.
        assert_eq!(tag_of(""), 0xcbf2_9ce4_8422_2325);
    }

    #[test]
    fn message_with_sets_leading_words() {
        let m = Message::with(tag!("ok"), [7, 8]);
        assert_eq!(m.data, [7, 8, 0, 0, 0]);
        assert_eq!(m.caps, [NO_CAP; 2]);
    }

    #[test]
    fn error_codes_round_trip() {
        for e in [Error::BadCap, Error::Dead, Error::Full, Error::BadAddr] {
            assert_eq!(Error::from_code(e.code()), Some(e));
        }
        assert_eq!(Error::from_code(0), None);
    }

    #[test]
    fn message_layout_is_register_friendly() {
        // tag + 5 data words + 2 x u32 caps = 56 bytes.
        assert_eq!(core::mem::size_of::<Message>(), 56);
    }
}
