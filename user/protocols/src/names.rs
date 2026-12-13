//! The name server (design direction 11, `rt::nameserver`), version 1.
//! Its capabilities are badged `abi::names::REGISTER` (supervisors) or
//! `abi::names::LOOKUP` (clients); names are `tag!` values.

pub use crate::{Code, DecodeError, Incoming, Outbound};

crate::messages! {
    /// Requests to a name server.
    pub request enum Request<'a> {
        /// From its creator, first and once (unbadged): the spawn
        /// capability slot it monitors registered actors with.
        Take("take") { word spawn @ 0 },
        /// Publish `actor` (with GRANT, copied) under `name`; `label` (up
        /// to 16 bytes) is what `List` shows. Answered `Ok`.
        Register("register") { word name @ 0, cap actor @ 0, payload label },
        /// Withdraw `name`. Answered `Ok`.
        Unregister("unregister") { word name @ 0 },
        /// Answered `Found`, or `None`; with `wait` set a missing name
        /// waits for its registration instead.
        Lookup("lookup") { word name @ 0, word wait @ 1 },
        /// Answered `Names`.
        List("list") {},
    }
}

crate::messages! {
    /// Answers from a name server.
    pub reply enum Response<'a> {
        Ok("ok") {},
        /// A SEND-only copy of the registered capability.
        Found("found") { word name @ 0, cap actor @ 0 },
        None("none") { word name @ 0 },
        /// One label per line.
        Names("names") { word count @ 0, payload labels },
        Error("error") { code code @ 0 },
    }
}

/// Decode a request to a name server; `Ok(None)` for other messages.
pub fn decode_request<'a>(d: &abi::Delivery, payload: &'a [u8]) -> Result<Option<Incoming<Request<'a>>>, DecodeError> {
    Ok(Request::decode(d, payload)?.map(|r| Incoming::new(d, r)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::delivery;
    use abi::{kind, tag, CapSlot};

    #[test]
    fn keeps_v1_layout() {
        let w = Request::Lookup { name: tag!("fs"), wait: 1 }.encode();
        assert_eq!((w.message.tag, w.message.data[0], w.message.data[1]), (tag!("lookup"), tag!("fs"), 1));
        let w = Request::Register { name: tag!("fs"), actor: CapSlot(4), label: b"fs" }.encode();
        assert_eq!((w.message.caps[0], w.payload), (CapSlot(4), &b"fs"[..]));
        let mut page = delivery(tag!("found"), kind::REPLY, [tag!("fs"), 0, 0, 0, 0], &[]);
        page.delivery_mut().caps[0] = CapSlot(9);
        assert_eq!(Response::decode(page.delivery(), &[]), Ok(Response::Found { name: tag!("fs"), actor: CapSlot(9) }));
        let page = delivery(tag!("names"), kind::REPLY, [2, 0, 0, 0, 0], b"fs\nblk\n");
        assert_eq!(Response::decode(page.delivery(), page.payload()), Ok(Response::Names { count: 2, labels: b"fs\nblk\n" }));
    }
}
