//! Buffer capabilities (design review 2, change K): bulk data moves
//! between domains by moving page mappings instead of copying bytes.
//!
//! The memory actor's `#alloc_buf(pages)` takes frames from a domain's
//! page budget and returns a capability to them. Every buffer has one
//! virtual address, the same in every domain (a range of the buffer region
//! `abi::layout::BUF_BASE`), so pointers into it mean the same thing on
//! both sides. A buffer is mapped into a domain while that domain holds a
//! capability to it, in its table or in a handler's receive window:
//! writable if one of them has `WRITE`. Sending a buffer capability that
//! moves (any without `GRANT`) unmaps it from the sender, with a remote
//! TLB fence, before the message leaves; it is mapped into the receiver's
//! domain when the message is delivered. `#share(buf, rights)` makes a
//! second capability, for a long-lived ring between two domains, and
//! `#free(buf)` drops one. When the last capability goes, the frames go
//! back to the frame allocator and the allocating domain's page budget.

use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering::*};

use abi::layout::{BUF_BASE, BUF_SIZE};
use abi::rights;
use spin::Mutex;

use crate::domain::Domain;
use crate::mem::paging::{PTE_R, PTE_W};
use crate::mem::{frame, phys_to_virt, PAGE_SIZE};

/// Largest buffer, in pages (8 MiB).
pub const MAX_PAGES: usize = abi::layout::BUF_MAX_PAGES;

pub struct Buffer {
    pub va: usize,
    frames: Vec<usize>,
    /// The domain whose page budget paid for the frames.
    payer: Weak<Domain>,
    /// Domains the buffer is mapped into, with how many capabilities to
    /// it each holds and how many of those have WRITE.
    homes: Mutex<Vec<Home>>,
}

struct Home {
    id: u32,
    dom: Weak<Domain>,
    caps: u32,
    writers: u32,
}

/// Free ranges of the buffer region, (start, pages), sorted by start.
static REGION: Mutex<Vec<(usize, usize)>> = Mutex::new(Vec::new());
static REGION_INIT: spin::Once<()> = spin::Once::new();
/// Buffers alive now (for the demo).
pub static LIVE: AtomicU64 = AtomicU64::new(0);
/// Unmaps done because a buffer moved away from or left a domain.
pub static UNMAPS: AtomicU64 = AtomicU64::new(0);

fn take_range(pages: usize) -> Option<usize> {
    REGION_INIT.call_once(|| REGION.lock().push((BUF_BASE, BUF_SIZE / PAGE_SIZE)));
    let mut r = REGION.lock();
    let i = r.iter().position(|&(_, n)| n >= pages)?;
    let (start, n) = r[i];
    if n == pages {
        r.remove(i);
    } else {
        r[i] = (start + pages * PAGE_SIZE, n - pages);
    }
    Some(start)
}

fn give_range(start: usize, pages: usize) {
    let mut r = REGION.lock();
    let i = r.partition_point(|&(s, _)| s < start);
    r.insert(i, (start, pages));
    // Merge with the neighbours.
    if i + 1 < r.len() && r[i].0 + r[i].1 * PAGE_SIZE == r[i + 1].0 {
        r[i].1 += r[i + 1].1;
        r.remove(i + 1);
    }
    if i > 0 && r[i - 1].0 + r[i - 1].1 * PAGE_SIZE == r[i].0 {
        r[i - 1].1 += r[i].1;
        r.remove(i);
    }
}

impl Buffer {
    /// Fresh zeroed frames charged to `payer`'s page budget; None if the
    /// budget, the frames or the region ran out.
    pub fn new(payer: &Arc<Domain>, pages: usize) -> Option<Arc<Buffer>> {
        if pages == 0 || pages > MAX_PAGES || !payer.charge_pages(pages as u64) {
            return None;
        }
        let Some(va) = take_range(pages) else {
            payer.credit_pages(pages as u64);
            return None;
        };
        let mut frames = Vec::with_capacity(pages);
        for _ in 0..pages {
            match frame::alloc() {
                Some(pa) => frames.push(pa),
                None => {
                    frames.into_iter().for_each(frame::free);
                    give_range(va, pages);
                    payer.credit_pages(pages as u64);
                    return None;
                }
            }
        }
        payer.buf_owned.fetch_add(pages as u64, Relaxed);
        LIVE.fetch_add(1, Relaxed);
        Some(Arc::new(Buffer { va, frames, payer: Arc::downgrade(payer), homes: Mutex::new(Vec::new()) }))
    }

    pub fn pages(&self) -> usize {
        self.frames.len()
    }

    /// A kernel view of the bytes (for kernel actors that receive one).
    #[allow(dead_code)]
    pub fn page(&self, i: usize) -> *mut u8 {
        phys_to_virt(self.frames[i]) as *mut u8
    }

    fn map(&self, dom: &Domain, writable: bool) {
        let flags = if writable { PTE_R | PTE_W } else { PTE_R };
        let mut t = dom.space.table.lock();
        for (i, &pa) in self.frames.iter().enumerate() {
            let va = self.va + i * PAGE_SIZE;
            t.unmap(va);
            let _ = t.map(va, pa, flags);
        }
    }

    fn unmap(&self, dom: &Domain) {
        {
            let mut t = dom.space.table.lock();
            for i in 0..self.frames.len() {
                t.unmap(self.va + i * PAGE_SIZE);
            }
        }
        dom.space.fence_range(self.va, self.frames.len() * PAGE_SIZE);
        UNMAPS.fetch_add(1, Relaxed);
    }

    /// A capability to the buffer has entered `dom`.
    fn attach(&self, dom: &Arc<Domain>, write: bool) {
        let mut homes = self.homes.lock();
        let i = match homes.iter().position(|h| h.id == dom.id && h.dom.upgrade().is_some()) {
            Some(i) => i,
            None => {
                homes.push(Home { id: dom.id, dom: Arc::downgrade(dom), caps: 0, writers: 0 });
                homes.len() - 1
            }
        };
        let h = &mut homes[i];
        let first = h.caps == 0;
        let remap = first || (write && h.writers == 0);
        h.caps += 1;
        h.writers += write as u32;
        if remap {
            self.map(dom, h.writers > 0);
            if first {
                dom.buf_mapped.fetch_add(self.frames.len() as u64, Relaxed);
            }
        }
    }

    /// A capability to the buffer has left `dom`.
    fn detach(&self, id: u32, write: bool) {
        let mut homes = self.homes.lock();
        let Some(i) = homes.iter().position(|h| h.id == id) else { return };
        let h = &mut homes[i];
        h.caps -= 1;
        h.writers -= write as u32;
        let Some(dom) = h.dom.upgrade() else {
            if h.caps == 0 {
                homes.swap_remove(i);
            }
            return;
        };
        if h.caps == 0 {
            homes.swap_remove(i);
            self.unmap(&dom);
            dom.buf_mapped.fetch_sub(self.frames.len() as u64, Relaxed);
        } else if write && h.writers == 0 {
            // Down to read-only: the old writable entries must go first.
            self.unmap(&dom);
            self.map(&dom, false);
        }
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        // Every capability is gone, so it is mapped nowhere (each detach
        // fenced): the frames can be reused.
        for &pa in &self.frames {
            frame::free(pa);
        }
        give_range(self.va, self.frames.len());
        if let Some(d) = self.payer.upgrade() {
            d.credit_pages(self.frames.len() as u64);
            d.buf_owned.fetch_sub(self.frames.len() as u64, Relaxed);
        }
        LIVE.fetch_sub(1, Relaxed);
    }
}

/// A capability to a buffer. Rights: `WRITE`, and `GRANT` to be copied.
/// `home` is the domain it sits in, if any (none while in a message or
/// held by a kernel actor); dropping it detaches it from there.
pub struct BufCap {
    pub buf: Arc<Buffer>,
    pub rights: u8,
    home: Option<u32>,
}

impl BufCap {
    pub fn new(buf: Arc<Buffer>, rights: u8) -> BufCap {
        BufCap { buf, rights, home: None }
    }

    fn write(&self) -> bool {
        self.rights & rights::WRITE != 0
    }

    /// The capability now sits in `dom`: map the buffer there.
    pub fn enter(&mut self, dom: &Arc<Domain>) {
        self.leave();
        self.buf.attach(dom, self.write());
        self.home = Some(dom.id);
    }

    /// The capability leaves its domain: unmap the buffer there if this
    /// was the domain's last capability to it.
    pub fn leave(&mut self) {
        if let Some(id) = self.home.take() {
            self.buf.detach(id, self.write());
        }
    }

    /// Another capability to the same buffer, with a subset of the rights.
    pub fn copy(&self, want: u8) -> Option<BufCap> {
        (want & !self.rights == 0).then(|| BufCap::new(self.buf.clone(), want))
    }
}

impl Drop for BufCap {
    fn drop(&mut self) {
        self.leave();
    }
}
