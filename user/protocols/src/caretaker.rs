//! Caretakers (design direction 10, `rt::caretaker`), version 1. Through
//! a capability badged `abi::caretaker::FORWARD` every message is passed
//! on to the target unchanged; these are the messages through the
//! `abi::caretaker::REVOKE` capability, and the set-up message.

pub use crate::{Code, DecodeError, Incoming, Outbound};

crate::messages! {
    /// Requests to a caretaker.
    pub request enum Request {
        /// From its creator, first and once (unbadged): slots of the
        /// target, of its own KILL capability and of a spawn capability.
        Take("take") { word target @ 0, word me @ 1, word spawn @ 2 },
        /// Forward to `target` from now on (a restarted service). `Ok`.
        Retarget("retarget") { cap target @ 0 },
        /// Drop the target and stop: the spawn actor answers `Ok` once
        /// the caretaker is dead.
        Revoke("revoke") {},
    }
}

crate::messages! {
    /// Answers from a caretaker (or, for `Revoke`, the spawn actor).
    pub reply enum Response {
        Ok("ok") {},
        Error("error") { code code @ 0 },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::delivery;
    use abi::{kind, tag, CapSlot};

    #[test]
    fn keeps_v1_layout() {
        let w = Request::Take { target: 1, me: 2, spawn: 3 }.encode();
        assert_eq!((w.message.tag, &w.message.data[..3]), (tag!("take"), &[1, 2, 3][..]));
        let mut page = delivery(tag!("retarget"), kind::REQUEST, [0; 5], &[]);
        page.delivery_mut().caps[0] = CapSlot(6);
        assert_eq!(Request::decode(page.delivery(), &[]), Ok(Some(Request::Retarget { target: CapSlot(6) })));
    }
}
