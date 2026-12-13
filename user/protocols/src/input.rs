//! The input driver protocol (GUI design, step 3): what `user/input`
//! sends the compositor, with credit.
//!
//! The driver may have `CREDIT` events unacknowledged; the compositor
//! returns credit with `#ack(n)`. Out of credit, the driver keeps key
//! events in the device's queue and folds pointer motion into one.

use abi::Delivery;

pub use crate::{Code, DecodeError, Outbound};

/// Events the driver may send before an `#ack`.
pub const CREDIT: u64 = 64;
/// Pointer coordinates are scaled to 0..`POINTER_RANGE`.
pub const POINTER_RANGE: u64 = 1 << 16;

/// Bits of `Pointer::buttons`.
pub const BUTTON_LEFT: u64 = 1;
pub const BUTTON_RIGHT: u64 = 2;
pub const BUTTON_MIDDLE: u64 = 4;

crate::messages! {
    pub request enum Request {
        /// Driver to compositor: a key (Linux evdev code) went down (1),
        /// up (0) or repeats (2).
        Key("key") { word code @ 0, word down @ 1 },
        /// Driver to compositor: the pointer's position, each axis in
        /// 0..`POINTER_RANGE`, and the buttons held.
        Pointer("pointer") { word x @ 0, word y @ 1, word buttons @ 2 },
        /// Compositor to driver: `n` events consumed.
        Ack("ack") { word n @ 0 },
    }
}

/// Decode an input message; `Ok(None)` for other tags.
pub fn decode(d: &Delivery) -> Result<Option<Request>, DecodeError> {
    Request::decode(d, &[])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::delivery;
    use abi::{kind, tag};

    #[test]
    fn layouts() {
        let k = Request::Key { code: 30, down: 1 }.encode().message;
        assert_eq!((k.tag, k.data[0], k.data[1]), (tag!("key"), 30, 1));
        let page = delivery(tag!("pointer"), kind::REQUEST, [100, 200, BUTTON_LEFT, 0, 0], &[]);
        assert_eq!(decode(page.delivery()), Ok(Some(Request::Pointer { x: 100, y: 200, buttons: BUTTON_LEFT })));
        let page = delivery(tag!("present"), kind::REQUEST, [0; 5], &[]);
        assert_eq!(decode(page.delivery()), Ok(None));
    }
}
