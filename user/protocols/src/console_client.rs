//! The console client (feature `rt`).

use core::fmt;

use abi::{CapSlot, Error, PAYLOAD_MAX};

use crate::console::Request;

/// A console capability. `write!(console, ...)` formats the whole text
/// first and sends it as one `#write` (more if it is over 2 KiB).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Console(pub CapSlot);

impl Console {
    /// `#write` `bytes`, 2 KiB per message. One-way: returns at once.
    pub fn write(self, bytes: &[u8]) -> Result<(), Error> {
        for data in bytes.chunks(PAYLOAD_MAX) {
            let w = Request::Write { data }.encode();
            rt::send_buf(self.0, abi::NO_CAP, &w.message, w.payload)?;
        }
        Ok(())
    }

    /// Wait until everything written before is out.
    pub async fn flush(self) -> Result<(), Error> {
        rt::exec::call(self.0, &Request::Flush.encode().message).await?;
        Ok(())
    }
}

/// Collects formatted text, up to one payload.
struct Text {
    buf: [u8; PAYLOAD_MAX],
    len: usize,
    to: Console,
    err: Option<Error>,
}

impl Text {
    fn send(&mut self) {
        if self.len > 0 && self.err.is_none() {
            self.err = self.to.write(&self.buf[..self.len]).err();
        }
        self.len = 0;
    }
}

impl fmt::Write for Text {
    fn write_str(&mut self, mut s: &str) -> fmt::Result {
        while !s.is_empty() {
            if self.len == self.buf.len() {
                self.send();
            }
            let n = s.len().min(self.buf.len() - self.len);
            self.buf[self.len..self.len + n].copy_from_slice(&s.as_bytes()[..n]);
            self.len += n;
            s = &s[n..];
        }
        Ok(())
    }
}

impl fmt::Write for Console {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.write(s.as_bytes()).map_err(|_| fmt::Error)
    }

    /// The whole of `write!`'s text in one message, not one per piece.
    fn write_fmt(&mut self, args: fmt::Arguments) -> fmt::Result {
        let mut t = Text { buf: [0; PAYLOAD_MAX], len: 0, to: *self, err: None };
        fmt::write(&mut t, args)?;
        t.send();
        t.err.map_or(Ok(()), |_| Err(fmt::Error))
    }
}
