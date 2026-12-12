//! The typed file-system client (feature `client`): async methods on a
//! capability, returning owned results. Bytes are copied out of the
//! receive page before a method returns, so nothing borrowed from it
//! survives an `.await`.

use abi::disk::valid_name;
use abi::{CapSlot, Error, NO_CAP};
use rt::exec::{ask_buf, Reply};

use crate::fs::{FsError, Op, Request, Response, WriterRequest};
use crate::{DecodeError, Outbound};

/// A file-system capability: the service itself, or a caretaker in front
/// of it. Copying an `Fs` copies the slot number, not the capability.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fs(pub CapSlot);

/// An open version of a file. Reads fail with [`FsError::Changed`] once
/// the file is replaced or removed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct File {
    pub index: u64,
    pub size: u64,
}

/// A directory listing, copied into the caller's buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Listing {
    pub count: u64,
    pub free_bytes: u64,
    /// Bytes of `name size` lines written to the buffer.
    pub len: usize,
}

/// Send `wire` and await the answer.
async fn ask(target: CapSlot, wire: Outbound<'_>) -> Result<Reply, FsError> {
    let asked = ask_buf(target, &wire.message, wire.payload).map_err(FsError::Unavailable)?;
    Ok(asked.await)
}

/// Decode `d` as an answer to `op` and pass the response to `f` while the
/// payload is still in the receive page.
fn answer<R>(op: Op, d: &Reply, f: impl FnOnce(Response<'_>) -> Option<R>) -> Result<R, FsError> {
    d.with_payload(|p| match Response::decode(d, p) {
        Ok(Response::Error { code }) => Err(FsError::from_code(op, code)),
        Ok(r) => f(r).ok_or(FsError::Unexpected(d.tag)),
        Err(DecodeError::Broken(why)) => Err(FsError::Broken(abi::BrokenReason::from_u64(why).unwrap_or(abi::BrokenReason::Dropped))),
        Err(_) => Err(FsError::Unexpected(d.tag)),
    })
}

impl Fs {
    /// `#open`: the current version of `name`.
    pub async fn open(self, name: &[u8]) -> Result<File, FsError> {
        let d = ask(self.0, Request::Open { name }.encode()).await?;
        answer(Op::Open, &d, |r| match r {
            Response::File { index, size } => Some(File { index, size }),
            _ => None,
        })
    }

    /// `#read`: up to 2 KiB of `file` from `offset` (a multiple of 512)
    /// into `out`; how many bytes were copied. The block driver pads the
    /// last chunk to a whole sector; this counts only bytes of the file.
    pub async fn read(self, file: File, offset: u64, out: &mut [u8]) -> Result<usize, FsError> {
        let d = ask(self.0, Request::Read { file: file.index, offset }.encode()).await?;
        answer(Op::Read, &d, |r| match r {
            Response::Done { status, data, .. } if status != 0 || data.is_empty() => Some(Err(FsError::Io)),
            Response::Done { data, .. } => {
                let n = data.len().min(out.len()).min(file.size.saturating_sub(offset) as usize);
                out[..n].copy_from_slice(&data[..n]);
                Some(Ok(n))
            }
            _ => None,
        })?
    }

    /// `#list`: the `name size` lines go to `out` (cut if it is short).
    pub async fn list(self, out: &mut [u8]) -> Result<Listing, FsError> {
        let d = ask(self.0, Request::List.encode()).await?;
        answer(Op::List, &d, |r| match r {
            Response::Files { count, free_bytes, listing } => {
                let len = listing.len().min(out.len());
                out[..len].copy_from_slice(&listing[..len]);
                Some(Listing { count, free_bytes, len })
            }
            _ => None,
        })
    }

    /// `#create`: a writer for a new version of `name`. Needs a capability
    /// with `abi::fs::WRITE`.
    pub async fn create(self, name: &[u8]) -> Result<Writer, FsError> {
        if !valid_name(name) {
            return Err(FsError::BadName);
        }
        let d = ask(self.0, Request::Create { name }.encode()).await?;
        let (room, handle) = answer(Op::Create, &d, |r| match r {
            Response::Writer { room, handle } => Some((room, handle)),
            _ => None,
        })?;
        // The handle is in the receive window: keep it now.
        let cap = rt::keep(handle).map_err(FsError::Unavailable)?;
        Ok(Writer { cap, room, written: 0 })
    }

    /// `#remove`: the name stops existing; open versions read on until
    /// their space is reused.
    pub async fn remove(self, name: &[u8]) -> Result<(), FsError> {
        if !valid_name(name) {
            return Err(FsError::BadName);
        }
        let d = ask(self.0, Request::Remove { name }.encode()).await?;
        answer(Op::Remove, &d, |r| matches!(r, Response::Ok { .. }).then_some(()))
    }
}

/// A new version of a file, being written. Nothing is visible until
/// [`commit`](Writer::commit); dropping the writer aborts it.
#[derive(Debug)]
pub struct Writer {
    cap: CapSlot,
    /// The most bytes this version can hold (the largest free run).
    pub room: u64,
    /// Bytes accepted so far.
    pub written: u64,
}

impl Writer {
    /// `#write`: up to 2 KiB more. Wait for it before the next one.
    pub async fn write(&mut self, data: &[u8]) -> Result<(), FsError> {
        let d = ask(self.cap, WriterRequest::Write { data }.encode()).await?;
        self.written = answer(Op::Write, &d, |r| match r {
            Response::Ok { value } => Some(value),
            _ => None,
        })?;
        Ok(())
    }

    /// `#commit`: write the rest and the new directory; the file's length.
    pub async fn commit(mut self) -> Result<u64, FsError> {
        let cap = core::mem::replace(&mut self.cap, NO_CAP);
        let asked = ask_buf(cap, &WriterRequest::Commit.encode().message, &[]);
        let _ = rt::drop_cap(cap);
        let d = asked.map_err(FsError::Unavailable)?.await;
        answer(Op::Commit, &d, |r| match r {
            Response::Ok { value } => Some(value),
            _ => None,
        })
    }

    /// `#abort`: drop the new version (also what dropping does).
    pub fn abort(self) {}
}

impl Drop for Writer {
    fn drop(&mut self) {
        if self.cap != NO_CAP {
            let _ = rt::send(self.cap, NO_CAP, &WriterRequest::Abort.encode().message);
            let _ = rt::drop_cap(self.cap);
        }
    }
}

/// `Unavailable(Dead)` and friends print as the kernel error, so `ls` after
/// `revoke` still says `ls: Dead`.
impl From<Error> for FsError {
    fn from(e: Error) -> Self {
        FsError::Unavailable(e)
    }
}
