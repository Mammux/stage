//! How a program from the disk is started and how it says it is done
//! (milestone 7): root sends it `#start` with a console in caps[0] and the
//! caller's continuation, and the program answers that continuation with
//! `#exited(code)`, or the caller gets `#broken` if it dies first.

use abi::Delivery;

pub use crate::{DecodeError, Incoming, Outbound};

#[cfg(feature = "rt")]
pub use crate::program_client::Started;

crate::messages! {
    /// To a program.
    pub request enum Request {
        Start("start") { cap console @ 0 },
    }
}

crate::messages! {
    /// From a program, to the continuation that came with `Start`.
    pub reply enum Response {
        Exited("exited") { word code @ 0 },
    }
}

/// Decode `#start`; `Ok(None)` for any other message.
pub fn decode_start(d: &Delivery) -> Result<Option<Incoming<Request>>, DecodeError> {
    Ok(Request::decode(d, &[])?.map(|r| Incoming::new(d, r)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::delivery;
    use abi::{kind, tag, CapSlot};

    #[test]
    fn keeps_v1_layout() {
        let w = Request::Start { console: CapSlot(5) }.encode();
        assert_eq!((w.message.tag, w.message.caps[0]), (tag!("start"), CapSlot(5)));
        let w = Response::Exited { code: 3 }.encode();
        assert_eq!((w.message.tag, w.message.data[0]), (tag!("exited"), 3));
        let mut page = delivery(tag!("start"), kind::REQUEST, [0; 5], &[]);
        page.delivery_mut().caps[0] = CapSlot(7);
        let s = decode_start(page.delivery()).unwrap().unwrap();
        assert_eq!((s.request, s.reply), (Request::Start { console: CapSlot(7) }, CapSlot(3)));
    }
}
