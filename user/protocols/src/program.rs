//! How a program from the disk is started and how it says it is done
//! (milestone 7): root sends it `#start` with a console in caps[0], the
//! timebase (timer ticks per second) in data[0], its command-line
//! arguments as payload (`run primes 100` gives `100`) and the caller's
//! continuation; the program answers that continuation with
//! `#exited(code)`, or the caller gets `#broken` if it dies first.

use abi::Delivery;

pub use crate::{DecodeError, Incoming, Outbound};

#[cfg(feature = "rt")]
pub use crate::program_client::{Args, Started};

/// The longest argument string a program gets.
pub const ARGS_MAX: usize = 112;

crate::messages! {
    /// To a program.
    pub request enum Request<'a> {
        Start("start") { cap console @ 0, word timebase @ 0, payload args },
    }
}

crate::messages! {
    /// From a program, to the continuation that came with `Start`.
    pub reply enum Response {
        Exited("exited") { word code @ 0 },
    }
}

/// Decode `#start`; `Ok(None)` for any other message.
pub fn decode_start<'a>(d: &Delivery, payload: &'a [u8]) -> Result<Option<Incoming<Request<'a>>>, DecodeError> {
    Ok(Request::decode(d, payload)?.map(|r| Incoming::new(d, r)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::delivery;
    use abi::{kind, tag, CapSlot};

    #[test]
    fn keeps_v1_layout() {
        let w = Request::Start { console: CapSlot(5), timebase: 10_000_000, args: b"100" }.encode();
        assert_eq!((w.message.tag, w.message.caps[0], w.message.data[0], w.payload), (tag!("start"), CapSlot(5), 10_000_000, &b"100"[..]));
        let w = Response::Exited { code: 3 }.encode();
        assert_eq!((w.message.tag, w.message.data[0]), (tag!("exited"), 3));
        let mut page = delivery(tag!("start"), kind::REQUEST, [42, 0, 0, 0, 0], b"7 8");
        page.delivery_mut().caps[0] = CapSlot(7);
        let s = decode_start(page.delivery(), page.payload()).unwrap().unwrap();
        assert_eq!((s.request, s.reply), (Request::Start { console: CapSlot(7), timebase: 42, args: b"7 8" }, CapSlot(3)));
    }
}
