//! The console protocol, version 1: what the serial console driver and the
//! telnet and SSH session terminals (`tty`) understand. Programs get one in
//! `#start`'s caps[0].

pub use crate::{DecodeError, Outbound};

#[cfg(feature = "rt")]
pub use crate::console_client::Console;

crate::messages! {
    /// Requests to a console.
    pub request enum Request<'a> {
        /// Bytes to show (up to `abi::PAYLOAD_MAX`). One-way.
        Write("write") { payload data },
        /// Answered with `#ok` once everything written before is out.
        Flush("flush") {},
    }
}

crate::messages! {
    /// Answers from a console.
    pub reply enum Response {
        Ok("ok") {},
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::delivery;
    use abi::{kind, tag};

    #[test]
    fn keeps_v1_layout() {
        let w = Request::Write { data: b"hi\r\n" }.encode();
        assert_eq!((w.message.tag, w.payload), (tag!("write"), &b"hi\r\n"[..]));
        let page = delivery(tag!("flush"), kind::REQUEST, [0; 5], &[]);
        assert_eq!(Request::decode(page.delivery(), &[]), Ok(Some(Request::Flush)));
        let page = delivery(tag!("ok"), kind::REPLY, [0; 5], &[]);
        assert_eq!(Response::decode(page.delivery(), &[]), Ok(Response::Ok));
    }
}
