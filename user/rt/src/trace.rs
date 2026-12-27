//! A typed client for the kernel's trace service: what the system monitor
//! uses (`#snapshot`) and the shell's `trace` command.

pub use protocols::trace::*;

use abi::snapshot::Reader;
use abi::{CapSlot, Error};

use crate::exec::ask_buf;

/// The trace service, through some capability: `#snapshot` works through
/// any; the rest needs the unbadged one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tracer(pub CapSlot);

impl Tracer {
    /// Add or remove an actor (`(domain << 32) | index`) from the trace
    /// filter; actor 0 clears it. Answers the filter's actor count.
    pub async fn filter(self, actor: u64, add: bool) -> Result<u64, Error> {
        let w = TraceRequest::Filter { actor, add: add as u64 }.encode();
        let r = crate::exec::call(self.0, &w.message).await?;
        match TraceReply::decode(&r, &[]) {
            Ok(TraceReply::Ok { events }) => Ok(events),
            _ => Err(Error::Dead),
        }
    }

    /// One part of a snapshot, copied into `buf` (at least
    /// `abi::PAYLOAD_MAX` bytes): domains from number `first` on, and
    /// the flows since the last snapshot when `first` is 0. `record`
    /// turns recording on if it is off. The number of bytes copied; read
    /// them with `abi::snapshot::Reader`.
    pub async fn snapshot(self, first: u16, record: bool, buf: &mut [u8]) -> Result<usize, Error> {
        let w = TraceRequest::Snapshot { first: first as u64, record: record as u64 }.encode();
        let r = ask_buf(self.0, &w.message, w.payload)?.await;
        match TraceReply::decode(&r, &[]) {
            Ok(TraceReply::Snapshot {}) => {
                let n = r.with_payload(|p| {
                    let n = p.len().min(buf.len());
                    buf[..n].copy_from_slice(&p[..n]);
                    n
                });
                if Reader::new(&buf[..n]).is_some() {
                    Ok(n)
                } else {
                    Err(Error::BadAddr)
                }
            }
            Ok(TraceReply::Error { .. }) => Err(Error::BadCap),
            _ => Err(Error::Dead),
        }
    }
}
