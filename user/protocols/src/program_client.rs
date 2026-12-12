//! The program side of `#start` / `#exited` (feature `rt`).

use abi::{CapSlot, Delivery, Error};

use crate::console::Console;
use crate::program::{decode_start, Request, Response};

/// A program's `#start`: its console and the continuation to answer.
#[derive(Clone, Copy, Debug)]
pub struct Started {
    pub console: Console,
    pub reply: CapSlot,
}

impl Started {
    /// The `#start` in `d`, if it is one. Its capabilities are in the
    /// receive window: [`keep`](Started::keep) them to use them after this
    /// handler.
    pub fn from(d: &Delivery) -> Option<Started> {
        match decode_start(d) {
            Ok(Some(i)) => {
                let Request::Start { console } = i.request;
                Some(Started { console: Console(console), reply: i.reply })
            }
            _ => None,
        }
    }

    /// Keep the console and the continuation past this delivery.
    pub fn keep(self) -> Result<Started, Error> {
        let console = rt::keep(self.console.0)?;
        let reply = rt::keep(self.reply)?;
        Ok(Started { console: Console(console), reply })
    }

    /// Answer `#exited(code)`.
    pub fn exit(self, code: u64) -> Result<u64, Error> {
        crate::respond(self.reply, Response::Exited { code })
    }
}
