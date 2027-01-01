//! Typed clients for the spawn and memory actors.
//! Capabilities that arrive with an answer are kept before the method
//! returns; errors are kernel errors, `Dead` when the request broke.

pub use protocols::domain::*;

use abi::{CapSlot, Error, NO_CAP};
use crate::exec::{ask_buf, Asked, Reply};


async fn ask(target: CapSlot, wire: Outbound<'_>) -> Result<Reply, Error> {
    Ok(ask_buf(target, &wire.message, wire.payload)?.await)
}

fn code(c: Code) -> Error {
    Error::from_code(c.code() as i64).unwrap_or(Error::BadCap)
}

fn decode_err(e: DecodeError) -> Error {
    match e {
        DecodeError::Broken(_) => Error::Dead,
        _ => Error::BadCap,
    }
}

fn keep(slot: CapSlot) -> Result<CapSlot, Error> {
    if slot == NO_CAP {
        Ok(NO_CAP)
    } else {
        crate::keep(slot)
    }
}

/// Options for a new domain; the default is no budgets, no banker, no
/// parent and no home hart.
#[derive(Clone, Copy, Debug, Default)]
pub struct DomainOpts {
    pub cpu_ms: u64,
    pub pages: u64,
    pub kmem: u64,
    pub slice_ms: u64,
    pub home: Option<u64>,
    pub banker: Option<CapSlot>,
    pub parent: Option<CapSlot>,
}

/// The spawn actor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Spawn(pub CapSlot);

impl Spawn {
    async fn call(self, r: SpawnRequest) -> Result<SpawnReply, Error> {
        let d = ask(self.0, r.encode()).await?;
        match SpawnReply::decode(&d, &[]).map_err(decode_err)? {
            SpawnReply::Error { code: c } => Err(code(c)),
            r => Ok(r),
        }
    }

    /// A new domain: its capability (all rights).
    pub async fn domain(self, o: DomainOpts) -> Result<CapSlot, Error> {
        let r = SpawnRequest::Domain {
            cpu_ms: o.cpu_ms,
            pages: o.pages,
            kmem: o.kmem,
            slice_ms: o.slice_ms,
            home: o.home.map_or(0, |h| h + 1),
            banker: o.banker.unwrap_or(NO_CAP),
            parent: o.parent.unwrap_or(NO_CAP),
        };
        match self.call(r).await? {
            SpawnReply::Domain { domain } => keep(domain),
            _ => Err(Error::BadCap),
        }
    }

    /// A new actor in `domain` running `entry` with `state`: its
    /// capability (SEND, GRANT, KILL).
    pub async fn actor(self, domain: CapSlot, entry: u64, state: u64) -> Result<CapSlot, Error> {
        match self.call(SpawnRequest::Actor { entry, state, bound: 0, domain }).await? {
            SpawnReply::Actor { actor } => keep(actor),
            _ => Err(Error::BadCap),
        }
    }

    /// Name `domain` (needs MAP) for the system monitor.
    pub async fn name(self, domain: CapSlot, name: &str) -> Result<(), Error> {
        let w = NameRequest::Name { domain, name: name.as_bytes() }.encode();
        let d = ask(self.0, w).await?;
        match SpawnReply::decode(&d, &[]).map_err(decode_err)? {
            SpawnReply::Ok {} => Ok(()),
            SpawnReply::Error { code: c } => Err(code(c)),
            _ => Err(Error::BadCap),
        }
    }

    /// Set a quota on `domain` (needs BANK): `kind` is an `abi::bank`
    /// resource such as `CAPS`; `amount` 0 restores the hard limit.
    pub async fn quota(self, domain: CapSlot, kind: u64, amount: u64) -> Result<(), Error> {
        self.call(SpawnRequest::Quota { kind, amount, domain }).await.map(drop)
    }

    /// More CPU time for `domain` (needs BANK).
    pub async fn grant(self, domain: CapSlot, ms: u64) -> Result<(), Error> {
        self.call(SpawnRequest::Grant { ms, domain }).await.map(drop)
    }

    /// Suspend `domain` explicitly until `resume` (needs BANK).
    pub async fn suspend(self, domain: CapSlot) -> Result<(), Error> {
        self.call(SpawnRequest::Suspend { domain }).await.map(drop)
    }

    /// Clear an explicit suspend on `domain` (needs BANK).
    pub async fn resume(self, domain: CapSlot) -> Result<(), Error> {
        self.call(SpawnRequest::Resume { domain }).await.map(drop)
    }

    /// Set `domain`'s scheduling class (`abi::sched`), and its slice if
    /// nonzero (needs BANK).
    pub async fn context(self, domain: CapSlot, class: u64, slice_ms: u64) -> Result<(), Error> {
        self.call(SpawnRequest::Context { class, slice_ms, domain }).await.map(drop)
    }

    /// Suspend `domain` and wait until none of its actors is running.
    pub async fn quiesce(self, domain: CapSlot) -> Result<(), Error> {
        self.call(SpawnRequest::Quiesce { domain }).await.map(drop)
    }

    /// Destroy `domain` (needs BANK).
    pub async fn kill(self, domain: CapSlot) -> Result<(), Error> {
        self.call(SpawnRequest::Kill { domain }).await.map(drop)
    }

    /// Stop `actor` (needs KILL).
    pub async fn stop(self, actor: CapSlot) -> Result<(), Error> {
        self.call(SpawnRequest::Stop { actor }).await.map(drop)
    }

    /// Watch `actor`: the returned ask completes with `#down(reason)` when
    /// it dies (decode with [`SpawnReply::decode`]).
    pub fn monitor(self, actor: CapSlot) -> Result<Asked, Error> {
        let w = SpawnRequest::Monitor { actor }.encode();
        ask_buf(self.0, &w.message, w.payload)
    }
}

/// `#stats` from the memory actor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stats {
    pub heap: u64,
    pub frames_used: u64,
    pub frames: u64,
    pub buffers: u64,
    pub pooled: u64,
}

/// The memory actor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Memory(pub CapSlot);

impl Memory {
    async fn call(self, r: MemoryRequest<'_>) -> Result<MemoryReply, Error> {
        let d = ask(self.0, r.encode()).await?;
        match MemoryReply::decode(&d, &[]).map_err(decode_err)? {
            MemoryReply::Error { code: c } => Err(code(c)),
            r => Ok(r),
        }
    }

    /// Everything sent to the memory actor before has been done.
    pub async fn sync(self) -> Result<(), Error> {
        self.call(MemoryRequest::Sync).await.map(drop)
    }

    /// Map `pages` zeroed pages at `va` in `domain`.
    pub async fn alloc(self, domain: CapSlot, va: u64, pages: u64, prot: u64) -> Result<(), Error> {
        self.call(MemoryRequest::Alloc { va, pages, prot, domain }).await.map(drop)
    }

    /// Map the registers of `mmio` at `va` in `domain`: the MMIO
    /// capability comes back, to map them again later.
    pub async fn map_mmio(self, domain: CapSlot, va: u64, mmio: CapSlot) -> Result<CapSlot, Error> {
        match self.call(MemoryRequest::MapMmio { va, domain, mmio }).await? {
            MemoryReply::Ok { cap } => keep(cap),
            _ => Err(Error::BadCap),
        }
    }

    /// The physical address behind `va` in `domain`, for a driver that holds
    /// the DMA capability `dma`.
    pub async fn phys(self, domain: CapSlot, va: u64, dma: CapSlot) -> Result<u64, Error> {
        match self.call(MemoryRequest::Phys { va, domain, dma }).await? {
            MemoryReply::Phys { pa } => Ok(pa),
            _ => Err(Error::BadCap),
        }
    }

    /// Grow `domain`'s handler stacks to `kib` KiB.
    pub async fn stack(self, domain: CapSlot, kib: u64) -> Result<(), Error> {
        self.call(MemoryRequest::Stack { kib, domain }).await.map(drop)
    }

    /// A buffer of `pages` pages in `domain`: (capability, address).
    pub async fn alloc_buf(self, domain: CapSlot, pages: u64) -> Result<(CapSlot, u64), Error> {
        match self.call(MemoryRequest::AllocBuf { pages, domain }).await? {
            MemoryReply::Buf { va, buf, .. } => Ok((keep(buf)?, va)),
            _ => Err(Error::BadCap),
        }
    }

    /// A second capability to `buf`'s frames with at most `rights`:
    /// (`buf` back, the copy).
    pub async fn share(self, buf: CapSlot, rights: u8) -> Result<(CapSlot, CapSlot), Error> {
        match self.call(MemoryRequest::Share { rights: rights as u64, buf }).await? {
            MemoryReply::Buf { buf, copy, .. } => {
                let buf = keep(buf)?;
                Ok((buf, keep(copy)?))
            }
            _ => Err(Error::BadCap),
        }
    }

    /// Drop a buffer capability (`#free`).
    pub async fn free(self, buf: CapSlot) -> Result<(), Error> {
        self.call(MemoryRequest::Free { buf }).await.map(drop)
    }

    /// Buffer pages owned by and mapped into `domain`.
    pub async fn bufstats(self, domain: CapSlot) -> Result<(u64, u64), Error> {
        match self.call(MemoryRequest::BufStats { domain }).await? {
            MemoryReply::BufStats { owned, mapped } => Ok((owned, mapped)),
            _ => Err(Error::BadCap),
        }
    }

    /// Copy the payload to `va` in `domain` (the loader's way in).
    pub async fn load(self, domain: CapSlot, va: u64, data: &[u8]) -> Result<(), Error> {
        self.call(MemoryRequest::Load { va, domain, data }).await.map(drop)
    }

    /// The first mapped user page above `after`: (va, flags).
    pub async fn next_page(self, domain: CapSlot, after: u64) -> Result<Option<(u64, u64)>, Error> {
        match self.call(MemoryRequest::Pages { after, domain }).await? {
            MemoryReply::Page { va, flags } => Ok(Some((va, flags))),
            MemoryReply::Empty {} => Ok(None),
            _ => Err(Error::BadCap),
        }
    }

    /// Read up to 2 KiB at `va` in `domain` into `out`; returns its length.
    pub async fn read(self, domain: CapSlot, va: u64, out: &mut [u8]) -> Result<usize, Error> {
        let len = out.len().min(abi::PAYLOAD_MAX) as u64;
        let d = ask(self.0, MemoryRequest::Read { va, len, domain }.encode()).await?;
        match MemoryReply::decode(&d, &[]).map_err(decode_err)? {
            MemoryReply::Data {} => Ok(d.copy_payload(out)),
            MemoryReply::Error { code: c } => Err(code(c)),
            _ => Err(Error::BadCap),
        }
    }

    pub async fn stats(self) -> Result<Stats, Error> {
        match self.call(MemoryRequest::Stats).await? {
            MemoryReply::Stats { heap, frames_used, frames, buffers, pooled } => Ok(Stats { heap, frames_used, frames, buffers, pooled }),
            _ => Err(Error::BadCap),
        }
    }

    /// Live actors and domains.
    pub async fn counts(self) -> Result<(u64, u64), Error> {
        match self.call(MemoryRequest::Counts).await? {
            MemoryReply::Counts { actors, domains } => Ok((actors, domains)),
            _ => Err(Error::BadCap),
        }
    }
}
