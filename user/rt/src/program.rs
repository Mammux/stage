//! The program side of `#start` / `#exited`.

pub use protocols::program::*;

use core::fmt;

use abi::{CapSlot, Delivery, Error};

use crate::console::Console;

/// A program's `#start`: its console, the continuation to answer, the
/// timebase and a copy of its arguments, so it can be kept past the
/// handler (after [`keep`](Started::keep)) or moved into a task.
#[derive(Clone, Copy, Debug)]
pub struct Started {
    pub console: Console,
    pub reply: CapSlot,
    /// Timer ticks (`rt::time`) per second.
    pub timebase: u64,
    pub args: Args,
}

/// Command-line arguments, copied out of the receive page.
#[derive(Clone, Copy)]
pub struct Args {
    buf: [u8; ARGS_MAX],
    len: u8,
}

impl Args {
    /// No arguments.
    pub const fn empty() -> Args {
        Args { buf: [0; ARGS_MAX], len: 0 }
    }

    pub fn new(bytes: &[u8]) -> Args {
        let mut a = Args { buf: [0; ARGS_MAX], len: bytes.len().min(ARGS_MAX) as u8 };
        a.buf[..a.len as usize].copy_from_slice(&bytes[..a.len as usize]);
        a
    }

    /// The arguments as text (empty if they are not UTF-8).
    pub fn as_str(&self) -> &str {
        core::str::from_utf8(&self.buf[..self.len as usize]).unwrap_or("")
    }

    /// The arguments split at spaces.
    pub fn words(&self) -> impl Iterator<Item = &str> {
        self.as_str().split_ascii_whitespace()
    }
}

impl fmt::Debug for Args {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), f)
    }
}

impl Started {
    /// The `#start` in `d`, if it is one. Its capabilities are in the
    /// receive window: [`keep`](Started::keep) them to use them after this
    /// handler.
    pub fn from(d: &Delivery) -> Option<Started> {
        // SAFETY: the payload belongs to this delivery and is copied here.
        let payload = unsafe { d.payload() };
        let Ok(Some(i)) = decode_start(d, payload) else { return None };
        let Request::Start { console, timebase, args } = i.request;
        Some(Started { console: Console(console), reply: i.reply, timebase, args: Args::new(args) })
    }

    /// Keep the console and the continuation past this delivery.
    pub fn keep(self) -> Result<Started, Error> {
        let console = Console(crate::keep(self.console.0)?);
        let reply = crate::keep(self.reply)?;
        Ok(Started { console, reply, ..self })
    }

    /// Answer `#exited(code)`.
    pub fn exit(self, code: u64) -> Result<u64, Error> {
        crate::respond(self.reply, Response::Exited { code })
    }
}
