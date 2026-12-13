//! The GPU driver protocol (GUI design, step 1): what the compositor asks
//! of `user/gpu`.
//!
//! The driver owns the scanout framebuffer, a buffer capability. `#mode`
//! answers with its size and a writable second capability to it; the
//! client draws into it and asks for `#flush` of the rectangles it
//! changed, which the driver transfers to the host and shows. `#cursor`
//! moves the cursor plane, which costs no drawing at all.

use abi::Delivery;

pub use crate::{Code, DecodeError, Outbound};

/// Bytes per pixel: every surface is 32-bit `B8G8R8X8` (a `u32` of
/// `0x00RRGGBB` in memory).
pub const BYTES_PER_PIXEL: u64 = 4;

crate::messages! {
    /// Requests understood by the GPU driver (after its setup messages).
    pub request enum Request {
        /// The display mode and the framebuffer.
        Mode("mode") {},
        /// Show the rectangle `x, y, w, h` (in pixels) of the framebuffer.
        Flush("flush") { word x @ 0, word y @ 1, word w @ 2, word h @ 3 },
        /// Put the cursor's hot spot at `x, y`; `visible` 0 hides it.
        Cursor("cursor") { word x @ 0, word y @ 1, word visible @ 2 },
    }
}

crate::messages! {
    /// An answer from the GPU driver.
    pub reply enum Response {
        /// The mode: `width` and `height` in pixels, `stride` in bytes, and
        /// a writable capability to the framebuffer.
        Mode("mode") { word width @ 0, word height @ 1, word stride @ 2, cap framebuffer @ 0 },
        Ok("ok") {},
        Error("error") { code code @ 0 },
    }
}

/// A decoded GPU request, with its continuation and badge.
pub type Incoming = crate::Incoming<Request>;

/// Decode a GPU request; `Ok(None)` for other tags (setup and control).
pub fn decode_request(d: &Delivery) -> Result<Option<Incoming>, DecodeError> {
    Ok(Request::decode(d, &[])?.map(|r| crate::Incoming::new(d, r)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::delivery;
    use abi::{kind, tag, CapSlot};

    #[test]
    fn layouts() {
        let f = Request::Flush { x: 1, y: 2, w: 3, h: 4 }.encode().message;
        assert_eq!((f.tag, [f.data[0], f.data[1], f.data[2], f.data[3]]), (tag!("flush"), [1, 2, 3, 4]));
        let c = Request::Cursor { x: 10, y: 20, visible: 1 }.encode().message;
        assert_eq!((c.tag, c.data[0], c.data[1], c.data[2]), (tag!("cursor"), 10, 20, 1));
        let page = delivery(tag!("mode"), kind::REQUEST, [0; 5], &[]);
        assert_eq!(decode_request(page.delivery()).unwrap().unwrap().request, Request::Mode);
        let m = Response::Mode { width: 1024, height: 768, stride: 4096, framebuffer: CapSlot(7) }.encode().message;
        assert_eq!((m.data[0], m.data[1], m.data[2], m.caps[0]), (1024, 768, 4096, CapSlot(7)));
        let page = delivery(tag!("init"), kind::REQUEST, [0; 5], &[]);
        assert_eq!(decode_request(page.delivery()), Ok(None));
    }
}
