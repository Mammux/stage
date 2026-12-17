//! Values that travel in a message, for protocols written as Rust
//! function signatures (`rt::actor!`) rather than as `messages!` tables.
//!
//! A [`Wire`] type says how many data words, capabilities and payloads it
//! takes, and how to put itself into a message and get itself back. The
//! fields of a message are filled in order: the first word-sized value
//! goes to data word 0, the next to word 1, the first capability to
//! capability 0, and so on; at most one value may use the payload.
//!
//! | type                                   | on the wire                    |
//! |----------------------------------------|--------------------------------|
//! | `u64`, `u32`, `u16`, `u8`, `usize`, `i64`, `i32`, `bool` | one data word  |
//! | `()`                                   | nothing                        |
//! | `CapSlot`                              | one capability                 |
//! | `&[u8]`, `&str`                        | the payload, borrowed          |
//! | [`Bytes<N>`]                           | the payload, copied (owned)    |
//! | tuples of up to five of these          | each in turn                   |
//!
//! A borrowed payload can only be decoded while its delivery is current,
//! so answers that carry bytes use [`Bytes`]. [`fits`] checks at compile
//! time that a set of values fits in one message.

use abi::{CapSlot, Delivery, Message, PAYLOAD_MAX};

use crate::{checked_payload, DecodeError, Outbound};

/// A message being filled, field by field.
#[derive(Clone, Copy, Debug)]
pub struct Packer<'a> {
    pub message: Message,
    pub payload: &'a [u8],
    words: usize,
    caps: usize,
}

impl<'a> Packer<'a> {
    pub const fn new(tag: u64) -> Self {
        Packer { message: Message::new(tag), payload: &[], words: 0, caps: 0 }
    }

    /// Put `v` in the next fields.
    pub fn put<T: Wire<'a> + ?Sized>(mut self, v: &'a T) -> Self {
        v.put(&mut self);
        self
    }

    pub fn word(&mut self, w: u64) {
        self.message.data[self.words] = w;
        self.words += 1;
    }

    pub fn cap(&mut self, c: CapSlot) {
        self.message.caps[self.caps] = c;
        self.caps += 1;
    }

    pub fn bytes(&mut self, b: &'a [u8]) {
        self.payload = b;
    }

    pub fn finish(self) -> Outbound<'a> {
        Outbound::new(self.message, self.payload)
    }
}

/// A delivery being read, field by field, in the order it was packed.
#[derive(Clone, Copy, Debug)]
pub struct Unpacker<'a> {
    d: &'a Delivery,
    payload: &'a [u8],
    words: usize,
    caps: usize,
    keep: Option<fn(CapSlot) -> CapSlot>,
}

impl<'a> Unpacker<'a> {
    /// Read `d`, whose payload (from the same delivery) is `payload`.
    pub fn new(d: &'a Delivery, payload: &'a [u8]) -> Self {
        Unpacker { d, payload, words: 0, caps: 0, keep: None }
    }

    /// Pass every capability other than `NO_CAP` through `keep` as it is
    /// read (a client keeps what an answer brings: `rt::keep`).
    pub fn keeping(mut self, keep: fn(CapSlot) -> CapSlot) -> Self {
        self.keep = Some(keep);
        self
    }

    /// Get the next value.
    pub fn get<T: Wire<'a>>(&mut self) -> Result<T, DecodeError> {
        T::get(self)
    }

    pub fn word(&mut self) -> u64 {
        let w = self.d.data[self.words];
        self.words += 1;
        w
    }

    pub fn cap(&mut self) -> CapSlot {
        let c = self.d.caps[self.caps];
        self.caps += 1;
        match self.keep {
            Some(keep) if c != abi::NO_CAP => keep(c),
            _ => c,
        }
    }

    pub fn bytes(&mut self) -> Result<&'a [u8], DecodeError> {
        checked_payload(self.d, self.payload)
    }
}

/// A value that travels in a message's fields; see the module docs.
pub trait Wire<'a>: Sized {
    /// Data words it takes.
    const WORDS: usize;
    /// Capabilities it takes.
    const CAPS: usize;
    /// Payloads it takes (0 or 1).
    const PAYLOADS: usize;
    fn put(&'a self, p: &mut Packer<'a>);
    fn get(u: &mut Unpacker<'a>) -> Result<Self, DecodeError>;
}

/// Whether values taking `words` data words, `caps` capabilities and
/// `payloads` payloads fit in one message. Use in a `const` assertion.
pub const fn fits(words: usize, caps: usize, payloads: usize) -> bool {
    words <= 5 && caps <= 2 && payloads <= 1
}

macro_rules! word {
    ($($t:ty),*) => {$(
        impl<'a> Wire<'a> for $t {
            const WORDS: usize = 1;
            const CAPS: usize = 0;
            const PAYLOADS: usize = 0;
            fn put(&'a self, p: &mut Packer<'a>) {
                p.word(*self as u64);
            }
            fn get(u: &mut Unpacker<'a>) -> Result<Self, DecodeError> {
                Ok(u.word() as $t)
            }
        }
    )*};
}

word!(u64, u32, u16, u8, usize, i64, i32);

impl<'a> Wire<'a> for bool {
    const WORDS: usize = 1;
    const CAPS: usize = 0;
    const PAYLOADS: usize = 0;
    fn put(&'a self, p: &mut Packer<'a>) {
        p.word(*self as u64);
    }
    fn get(u: &mut Unpacker<'a>) -> Result<Self, DecodeError> {
        Ok(u.word() != 0)
    }
}

impl<'a> Wire<'a> for () {
    const WORDS: usize = 0;
    const CAPS: usize = 0;
    const PAYLOADS: usize = 0;
    fn put(&'a self, _: &mut Packer<'a>) {}
    fn get(_: &mut Unpacker<'a>) -> Result<Self, DecodeError> {
        Ok(())
    }
}

impl<'a> Wire<'a> for CapSlot {
    const WORDS: usize = 0;
    const CAPS: usize = 1;
    const PAYLOADS: usize = 0;
    fn put(&'a self, p: &mut Packer<'a>) {
        p.cap(*self);
    }
    fn get(u: &mut Unpacker<'a>) -> Result<Self, DecodeError> {
        Ok(u.cap())
    }
}

impl<'a> Wire<'a> for &'a [u8] {
    const WORDS: usize = 0;
    const CAPS: usize = 0;
    const PAYLOADS: usize = 1;
    fn put(&'a self, p: &mut Packer<'a>) {
        p.bytes(self);
    }
    fn get(u: &mut Unpacker<'a>) -> Result<Self, DecodeError> {
        u.bytes()
    }
}

impl<'a> Wire<'a> for &'a str {
    const WORDS: usize = 0;
    const CAPS: usize = 0;
    const PAYLOADS: usize = 1;
    fn put(&'a self, p: &mut Packer<'a>) {
        p.bytes(self.as_bytes());
    }
    fn get(u: &mut Unpacker<'a>) -> Result<Self, DecodeError> {
        core::str::from_utf8(u.bytes()?).map_err(|_| DecodeError::NotUtf8)
    }
}

/// Up to `N` bytes, owned: a payload that outlives its delivery.
#[derive(Clone, Copy)]
pub struct Bytes<const N: usize> {
    len: usize,
    buf: [u8; N],
}

impl<const N: usize> Bytes<N> {
    const FITS: () = assert!(N <= PAYLOAD_MAX, "a payload is at most abi::PAYLOAD_MAX bytes");

    pub const fn new() -> Self {
        #[allow(clippy::let_unit_value)]
        let () = Self::FITS;
        Bytes { len: 0, buf: [0; N] }
    }

    /// The first `N` bytes of `b`.
    pub fn from(b: &[u8]) -> Self {
        let mut s = Self::new();
        s.extend(b);
        s
    }

    /// Append as much of `b` as fits; how many bytes were taken.
    pub fn extend(&mut self, b: &[u8]) -> usize {
        let n = b.len().min(N - self.len);
        self.buf[self.len..self.len + n].copy_from_slice(&b[..n]);
        self.len += n;
        n
    }

    /// Append one byte; false if full.
    pub fn push(&mut self, b: u8) -> bool {
        self.extend(&[b]) == 1
    }

    pub fn as_slice(&self) -> &[u8] {
        &self.buf[..self.len]
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl<const N: usize> Default for Bytes<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> core::ops::Deref for Bytes<N> {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl<const N: usize> core::fmt::Debug for Bytes<N> {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        core::fmt::Debug::fmt(self.as_slice(), f)
    }
}

impl<const N: usize> PartialEq for Bytes<N> {
    fn eq(&self, o: &Self) -> bool {
        self.as_slice() == o.as_slice()
    }
}

impl<const N: usize> Eq for Bytes<N> {}

impl<'a, const N: usize> Wire<'a> for Bytes<N> {
    const WORDS: usize = 0;
    const CAPS: usize = 0;
    const PAYLOADS: usize = 1;
    fn put(&'a self, p: &mut Packer<'a>) {
        p.bytes(self.as_slice());
    }
    fn get(u: &mut Unpacker<'a>) -> Result<Self, DecodeError> {
        let b = u.bytes()?;
        if b.len() > N {
            return Err(DecodeError::PayloadLength { expected: N, actual: b.len() });
        }
        Ok(Self::from(b))
    }
}

macro_rules! tuple {
    ($($t:ident $v:ident),+) => {
        impl<'a, $($t: Wire<'a>),+> Wire<'a> for ($($t,)+) {
            const WORDS: usize = 0 $(+ $t::WORDS)+;
            const CAPS: usize = 0 $(+ $t::CAPS)+;
            const PAYLOADS: usize = 0 $(+ $t::PAYLOADS)+;
            fn put(&'a self, p: &mut Packer<'a>) {
                let ($($v,)+) = self;
                $( $v.put(p); )+
            }
            fn get(u: &mut Unpacker<'a>) -> Result<Self, DecodeError> {
                Ok(($( $t::get(u)?, )+))
            }
        }
    };
}

tuple!(A a);
tuple!(A a, B b);
tuple!(A a, B b, C c);
tuple!(A a, B b, C c, D d);
tuple!(A a, B b, C c, D d, E e);

/// What a method of an `rt::actor!` protocol returns: a value, answered
/// `#ok` with the value's fields, or `Result<value, abi::Error>`, whose
/// error is answered `#error(code)`. A client gets the value, or the error
/// as `CallError::Refused`.
pub trait Answer {
    /// What the client gets back; owned, so it outlives the answer.
    type Ok: for<'x> Wire<'x>;
    fn split(&self) -> Result<&Self::Ok, abi::Error>;
}

impl<T: for<'x> Wire<'x>> Answer for T {
    type Ok = T;
    fn split(&self) -> Result<&T, abi::Error> {
        Ok(self)
    }
}

impl<T: for<'x> Wire<'x>> Answer for Result<T, abi::Error> {
    type Ok = T;
    fn split(&self) -> Result<&T, abi::Error> {
        self.as_ref().map_err(|e| *e)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::delivery;
    use abi::{kind, tag};

    fn round_trip<T: for<'a> Wire<'a> + PartialEq + core::fmt::Debug>(v: T) {
        let w = Packer::new(tag!("t")).put(&v).finish();
        let mut page = delivery(w.message.tag, kind::REQUEST, w.message.data, w.payload);
        page.delivery_mut().caps = w.message.caps;
        let mut u = Unpacker::new(page.delivery(), page.payload());
        assert_eq!(u.get::<T>().unwrap(), v);
    }

    #[test]
    fn fields_fill_in_order() {
        let caps = CapSlot(7);
        let v = (3u64, true, caps, -2i64, &b"hi"[..]);
        let w = Packer::new(tag!("add")).put(&v).finish();
        assert_eq!(w.message.tag, tag!("add"));
        assert_eq!(&w.message.data[..3], &[3, 1, (-2i64) as u64]);
        assert_eq!(w.message.caps[0], CapSlot(7));
        assert_eq!(w.payload, b"hi");
        type T<'x> = (u64, bool, CapSlot, i64, &'x [u8]);
        assert_eq!((T::WORDS, T::CAPS, T::PAYLOADS), (3, 1, 1));
        assert!(fits(T::WORDS, T::CAPS, T::PAYLOADS));
        assert!(!fits(6, 0, 0) && !fits(0, 3, 0) && !fits(0, 0, 2));
    }

    #[test]
    fn values_round_trip() {
        round_trip(42u64);
        round_trip(u32::MAX);
        round_trip(-5i32);
        round_trip(false);
        round_trip(());
        round_trip(CapSlot(3));
        round_trip((1u8, 2u16, 3usize, 4i64, true));
        round_trip(Bytes::<16>::from(b"sixteen bytes!!!"));
        round_trip((9u64, Bytes::<8>::from(b"abc")));
    }

    #[test]
    fn borrowed_payloads_decode_in_place() {
        let page = delivery(tag!("t"), kind::REQUEST, [0; 5], b"name");
        let mut u = Unpacker::new(page.delivery(), page.payload());
        assert_eq!(u.get::<&str>().unwrap(), "name");
        let page = delivery(tag!("t"), kind::REQUEST, [0; 5], &[0xff]);
        let mut u = Unpacker::new(page.delivery(), page.payload());
        assert_eq!(u.get::<&str>(), Err(DecodeError::NotUtf8));
    }

    #[test]
    fn owned_payloads_are_bounded() {
        let page = delivery(tag!("t"), kind::REPLY, [0; 5], b"too long");
        let mut u = Unpacker::new(page.delivery(), page.payload());
        assert_eq!(u.get::<Bytes<4>>(), Err(DecodeError::PayloadLength { expected: 4, actual: 8 }));
        let mut b = Bytes::<3>::new();
        assert_eq!(b.extend(b"abcd"), 3);
        assert!(!b.push(b'e'));
        assert_eq!(&*b, b"abc");
    }

    #[test]
    fn answers_split_values_from_errors() {
        assert_eq!(7u64.split(), Ok(&7));
        let r: Result<u64, abi::Error> = Err(abi::Error::Full);
        assert_eq!(r.split(), Err(abi::Error::Full));
        let mut page = delivery(tag!("ok"), kind::REPLY, [0; 5], b"");
        page.delivery_mut().caps = [CapSlot(4), abi::NO_CAP];
        let mut u = Unpacker::new(page.delivery(), page.payload()).keeping(|c| CapSlot(c.0 + 100));
        assert_eq!(u.get::<(CapSlot, CapSlot)>().unwrap(), (CapSlot(104), abi::NO_CAP));
    }
}
