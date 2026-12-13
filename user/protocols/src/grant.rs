//! Capabilities by name (design review 2, change J; `rt::names`),
//! version 1: `#grant` hands an actor up to two capabilities, each under
//! a name (a `tag!` value; 0 for an empty slot).

pub use crate::{DecodeError, Outbound};

crate::messages! {
    pub request enum Request {
        Grant("grant") { word name0 @ 0, word name1 @ 1, cap cap0 @ 0, cap cap1 @ 1 },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use abi::{tag, CapSlot};

    #[test]
    fn keeps_v1_layout() {
        let w = Request::Grant { name0: tag!("fs"), name1: 0, cap0: CapSlot(4), cap1: abi::NO_CAP }.encode();
        assert_eq!((w.message.tag, w.message.data[0], w.message.caps), (tag!("grant"), tag!("fs"), [CapSlot(4), abi::NO_CAP]));
    }
}
