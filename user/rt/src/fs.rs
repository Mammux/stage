//! The typed file-system client: async methods on a
//! capability, returning owned results. Bytes are copied out of the
//! receive page before a method returns, so nothing borrowed from it
//! survives an `.await`.

pub use protocols::fs::*;

use abi::disk::{components, valid_path, PATH_MAX};
use abi::{CapSlot, NO_CAP};
use crate::exec::{ask_buf, Reply};


/// A file-system capability: the service itself, a caretaker in front of
/// it, or a capability confined to one directory ([`Fs::dir`]). Names are
/// paths from that directory. Copying an `Fs` copies the slot number, not
/// the capability.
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
    /// Bytes of `name size` (file) and `name/ entries` (directory) lines
    /// written to the buffer.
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

    /// `#list`: the capability's own directory; the lines go to `out`
    /// (cut if it is short).
    pub async fn list(self, out: &mut [u8]) -> Result<Listing, FsError> {
        self.list_at(b"", 0, out).await
    }

    /// `#list` of directory `path`, from its `skip`th entry on. The
    /// service sends as many whole lines as fit in one message; `count`
    /// is how many entries the directory has in all.
    pub async fn list_at(self, path: &[u8], skip: u64, out: &mut [u8]) -> Result<Listing, FsError> {
        if components(path).is_none() {
            return Err(FsError::BadName);
        }
        let d = ask(self.0, Request::List { skip, path }.encode()).await?;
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
        if !valid_path(name) {
            return Err(FsError::BadName);
        }
        let d = ask(self.0, Request::Create { name }.encode()).await?;
        let (room, handle) = answer(Op::Create, &d, |r| match r {
            Response::Writer { room, handle } => Some((room, handle)),
            _ => None,
        })?;
        // The handle is in the receive window: keep it now.
        let cap = crate::keep(handle).map_err(FsError::Unavailable)?;
        Ok(Writer { cap, room, written: 0 })
    }

    /// `#remove`: the name stops existing; open versions read on until
    /// their space is reused. A directory must be empty.
    pub async fn remove(self, name: &[u8]) -> Result<(), FsError> {
        if !valid_path(name) {
            return Err(FsError::BadName);
        }
        let d = ask(self.0, Request::Remove { recursive: 0, name }.encode()).await?;
        answer(Op::Remove, &d, |r| matches!(r, Response::Ok { .. }).then_some(()))
    }

    /// `#remove` with `recursive`: a file, or a directory and everything
    /// in it, in one step; how many entries went.
    pub async fn remove_all(self, name: &[u8]) -> Result<u64, FsError> {
        if !valid_path(name) {
            return Err(FsError::BadName);
        }
        let d = ask(self.0, Request::Remove { recursive: 1, name }.encode()).await?;
        answer(Op::Remove, &d, |r| match r {
            Response::Ok { value } => Some(value),
            _ => None,
        })
    }

    /// `#rename`: `from` becomes `to` (another name, another directory or
    /// both) in one step. A file at `to` is replaced.
    pub async fn rename(self, from: &[u8], to: &[u8]) -> Result<(), FsError> {
        if !valid_path(from) || !valid_path(to) {
            return Err(FsError::BadName);
        }
        // Sent before the first await, so the buffer is not part of the
        // future (callers' executor slots are small).
        let asked = {
            let mut paths = [0u8; 2 * PATH_MAX];
            paths[..from.len()].copy_from_slice(from);
            paths[from.len()..from.len() + to.len()].copy_from_slice(to);
            let wire = Request::Rename { split: from.len() as u64, paths: &paths[..from.len() + to.len()] }.encode();
            ask_buf(self.0, &wire.message, wire.payload).map_err(FsError::Unavailable)?
        };
        let d = asked.await;
        answer(Op::Rename, &d, |r| matches!(r, Response::Ok { .. }).then_some(()))
    }

    /// `#mkdir`: a new, empty directory. Needs a capability with
    /// `abi::fs::WRITE`.
    pub async fn mkdir(self, path: &[u8]) -> Result<(), FsError> {
        if !valid_path(path) {
            return Err(FsError::BadName);
        }
        let d = ask(self.0, Request::Mkdir { path }.encode()).await?;
        answer(Op::Mkdir, &d, |r| matches!(r, Response::Ok { .. }).then_some(()))
    }

    /// `#dir`: a capability confined to directory `path` (empty: this
    /// one), read-only if `readonly` or if this capability is. Paths through
    /// it start there and cannot leave it. The caller owns the capability:
    /// drop it with `rt::drop_cap(fs.0)` when done.
    pub async fn dir(self, path: &[u8], readonly: bool) -> Result<Fs, FsError> {
        if path.len() > PATH_MAX || components(path).is_none() {
            return Err(FsError::BadName);
        }
        let d = ask(self.0, Request::Dir { readonly: readonly as u64, path }.encode()).await?;
        let cap = answer(Op::Dir, &d, |r| match r {
            Response::Directory { dir } => Some(dir),
            _ => None,
        })?;
        // In the receive window: keep it now.
        Ok(Fs(crate::keep(cap).map_err(FsError::Unavailable)?))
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
        let _ = crate::drop_cap(cap);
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
            let _ = crate::send(self.cap, NO_CAP, &WriterRequest::Abort.encode().message);
            let _ = crate::drop_cap(self.cap);
        }
    }
}
