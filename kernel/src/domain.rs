//! Protection domains (milestone 5b): an address space plus a capability
//! table. Every actor lives in exactly one domain; actors of one domain share
//! its memory and its slots.
//!
//! Each domain has, for every hart, a receive page (read-only to the user,
//! written by the kernel before each delivery) and a 16 KiB handler stack
//! with an unmapped guard page below it, at the fixed addresses in
//! `abi::layout`. A handler runs to completion on its hart, so one stack and
//! one receive page per hart suffice however many actors the domain has.

use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::mem::ManuallyDrop;
use core::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, AtomicU8, Ordering::*};

use abi::layout::{IMAGE_BASE, RECV_BASE, STACK_BASE, STACK_SIZE, STACK_STRIDE};
use abi::{Delivery, ImageHeader, IMAGE_MAGIC};
use spin::Mutex;

use crate::cap::CapTable;
use crate::mem::paging::{AddressSpace, MapError, PTE_R, PTE_U, PTE_V, PTE_W, PTE_X, USER_BOTTOM, USER_TOP};
use crate::mem::{frame, phys_to_virt, PAGE_SIZE};
use crate::actor::{self, ActorId};
use crate::cap::Cap;
use crate::sched;

pub struct Domain {
    pub id: u32,
    /// Freed through the reclaimer when the domain goes (see `Drop`).
    pub space: ManuallyDrop<AddressSpace>,
    pub caps: Mutex<CapTable>,
    /// Physical address of each hart's receive page.
    recv: Vec<usize>,
    /// Every frame mapped into the domain; freed with it.
    frames: Mutex<Vec<usize>>,

    // The banker's view (milestone 6).
    /// Actor told about `#exhausted` and `#fault`; none means unlimited.
    pub banker: Mutex<Option<actor::ActorRef>>,
    /// CPU time left in timer ticks (`i64::MAX`: unlimited) and used so far.
    pub cpu_left: AtomicI64,
    pub cpu_used: AtomicU64,
    /// Pages the memory actor may still map (`i64::MAX`: unlimited).
    pub pages_left: AtomicI64,
    /// Buffer pages charged to this domain as payer, and buffer pages
    /// currently mapped into it by any buffer capability.
    pub buf_owned: AtomicU64,
    pub buf_mapped: AtomicU64,
    /// Kernel memory the domain may still hold in flight, in bytes
    /// (`i64::MAX`: unlimited): envelopes, payloads, reservations, cap tables.
    pub kmem_left: AtomicI64,
    /// The quota `kmem_left` started from, for the system monitor
    /// (`i64::MAX`: unlimited).
    pub kmem_quota: AtomicI64,
    /// A name for the system monitor (spawn `#name`); empty by default.
    name: Mutex<[u8; abi::snapshot::NAME]>,
    /// What the root actor granted the program in it, by its manifest
    /// (spawn `#granted`, `abi::snapshot::grant` bits), for the monitor.
    grants: AtomicU32,
    /// Set once the banker has been told about the quota running out;
    /// cleared when memory comes back.
    kmem_warned: AtomicBool,
    /// Suspension bits: out of CPU budget or explicitly suspended. The
    /// domain's actors are parked instead of run while any bit is set.
    suspend: AtomicU32,
    parked: Mutex<Vec<ActorId>>,
    /// Scheduling class (`abi::sched`).
    class: AtomicU8,
    /// Actors created in the domain (for `#kill`).
    pub actors: Mutex<Vec<ActorId>>,
    /// Whether the event trace records this domain's sends (milestone 8).
    pub traced: AtomicBool,
    /// Destroyed (`#kill`): no new actors or mappings.
    pub dead: AtomicBool,
    /// How long one handler of the domain may run, in timer ticks.
    pub slice: AtomicU64,
    /// Domains created under this one (`#domain` with this domain as the
    /// parent): destroyed with it (SSH design, step 1).
    children: Mutex<Vec<Weak<Domain>>>,
    /// Bytes of each hart's handler stack that are mapped (`#stack`).
    stack: Mutex<usize>,
    /// The hart this domain's actors run on (`NO_HOME` when any): they are
    /// queued there and never stolen (web server design, step 4: one
    /// shard of the network stack per hart).
    pub home: AtomicU32,
}

pub const NO_HOME: u32 = u32::MAX;

static NEXT_ID: AtomicU32 = AtomicU32::new(1);
/// Domains that exist (made and not yet dropped), for the memory
/// actor's `#counts` (SSH design, step 8).
pub static LIVE: AtomicU64 = AtomicU64::new(0);

/// The slice a new domain gets unless `#domain` names one: the `slice=`
/// boot argument in milliseconds, else `abi::bank::SLICE_MS`.
pub static DEFAULT_SLICE_MS: AtomicU64 = AtomicU64::new(abi::bank::SLICE_MS);

#[derive(Debug)]
pub struct OutOfMemory;

impl Domain {
    pub fn new() -> Result<Arc<Domain>, OutOfMemory> {
        let space = AddressSpace::new().ok_or(OutOfMemory)?;
        let mut d = Domain {
            id: NEXT_ID.fetch_add(1, Relaxed),
            space: ManuallyDrop::new(space),
            caps: Mutex::new(CapTable::new()),
            recv: Vec::new(),
            frames: Mutex::new(Vec::new()),
            banker: Mutex::new(None),
            cpu_left: AtomicI64::new(i64::MAX),
            cpu_used: AtomicU64::new(0),
            pages_left: AtomicI64::new(i64::MAX),
            buf_owned: AtomicU64::new(0),
            buf_mapped: AtomicU64::new(0),
            kmem_left: AtomicI64::new(abi::bank::DEFAULT_KMEM as i64),
            kmem_quota: AtomicI64::new(abi::bank::DEFAULT_KMEM as i64),
            name: Mutex::new([0; abi::snapshot::NAME]),
            grants: AtomicU32::new(0),
            kmem_warned: AtomicBool::new(false),
            suspend: AtomicU32::new(0),
            parked: Mutex::new(Vec::new()),
            class: AtomicU8::new(abi::sched::NORMAL as u8),
            actors: Mutex::new(Vec::new()),
            traced: AtomicBool::new(true),
            dead: AtomicBool::new(false),
            slice: AtomicU64::new(crate::timer::ms_to_ticks(DEFAULT_SLICE_MS.load(Relaxed))),
            children: Mutex::new(Vec::new()),
            stack: Mutex::new(STACK_SIZE),
            home: AtomicU32::new(NO_HOME),
        };
        LIVE.fetch_add(1, Relaxed);
        let mut recv = Vec::new();
        for h in 0..sched::harts().len() {
            recv.push(d.map_new(RECV_BASE + h * PAGE_SIZE, PTE_R)?);
            let stack = STACK_BASE + h * STACK_STRIDE + STACK_STRIDE - STACK_SIZE;
            for p in 0..STACK_SIZE / PAGE_SIZE {
                d.map_new(stack + p * PAGE_SIZE, PTE_R | PTE_W)?;
            }
        }
        d.recv = recv;
        Ok(Arc::new(d))
    }

    /// Name the domain (cut to `abi::snapshot::NAME` bytes).
    pub fn set_name(&self, name: &[u8]) {
        *self.name.lock() = abi::snapshot::name_bytes(name);
    }

    /// Record what the domain's program was granted
    /// (`abi::snapshot::grant` bits).
    pub fn set_grants(&self, grants: u32) {
        self.grants.store(grants, Relaxed);
    }

    /// The domain as the system monitor sees it (`#snapshot`), without
    /// its actors' numbers.
    pub fn stats(&self) -> abi::snapshot::Domain {
        use abi::snapshot as s;
        let clamp = |v: i64| if v == i64::MAX { s::UNLIMITED32 } else { v.clamp(0, u32::MAX as i64 - 1) as u32 };
        let mut flags = 0;
        if self.is_suspended() {
            flags |= s::SUSPENDED;
        }
        if self.traced.load(Relaxed) {
            flags |= s::TRACED;
        }
        if self.banker.lock().is_some() {
            flags |= s::BANKER;
        }
        if self.dead.load(Relaxed) {
            flags |= s::DEAD;
        }
        let (left, quota) = (self.kmem_left.load(Relaxed), self.kmem_quota.load(Relaxed));
        let cpu_left = self.cpu_left.load(Relaxed);
        s::Domain {
            id: self.id,
            flags,
            cpu_used: self.cpu_used.load(Relaxed),
            cpu_left: if cpu_left == i64::MAX { s::UNLIMITED } else { cpu_left.max(0) as u64 },
            pages: self.frames.lock().len() as u32,
            pages_left: clamp(self.pages_left.load(Relaxed)),
            kmem_used: if quota == i64::MAX || left == i64::MAX { 0 } else { (quota - left).clamp(0, u32::MAX as i64) as u32 },
            kmem_quota: clamp(quota),
            name: *self.name.lock(),
            grants: self.grants.load(Relaxed),
            ..Default::default()
        }
    }

    /// The size of each hart's handler stack.
    pub fn stack_size(&self) -> usize {
        *self.stack.lock()
    }

    /// Grow each hart's handler stack downwards to `size` bytes (at most
    /// `STACK_MAX`); smaller sizes change nothing.
    pub fn grow_stack(&self, size: usize) -> Result<(), MapError> {
        let mut now = self.stack.lock();
        for h in 0..sched::harts().len() {
            let top = Self::stack_top(h);
            let mut va = top - size;
            while va < top - *now {
                self.alloc_page(va, PTE_R | PTE_W)?;
                va += PAGE_SIZE;
            }
        }
        *now = (*now).max(size);
        Ok(())
    }

    /// Map a fresh zeroed frame at `va`; returns its physical address.
    fn map_new(&self, va: usize, flags: u64) -> Result<usize, OutOfMemory> {
        let pa = frame::alloc().ok_or(OutOfMemory)?;
        if self.space.table.lock().map(va, pa, flags).is_err() {
            frame::free(pa);
            return Err(OutOfMemory);
        }
        self.frames.lock().push(pa);
        Ok(pa)
    }

    /// Copy a flat image (see kernel/build.rs) to IMAGE_BASE and zero its
    /// bss. One RWX region for now; per-segment permissions come with the
    /// user-space ELF loader.
    pub fn load_image(&self, image: &[u8]) -> Result<ImageHeader, &'static str> {
        if image.len() < core::mem::size_of::<ImageHeader>() {
            return Err("image too small");
        }
        // SAFETY: length checked; read_unaligned copes with any alignment.
        let h: ImageHeader = unsafe { core::ptr::read_unaligned(image.as_ptr() as *const ImageHeader) };
        if h.magic != IMAGE_MAGIC {
            return Err("bad image magic");
        }
        let end = (h.end as usize).max(IMAGE_BASE + image.len());
        if end > STACK_BASE {
            return Err("image too large");
        }
        let mut va = IMAGE_BASE;
        while va < end {
            let pa = self.map_new(va, PTE_R | PTE_W | PTE_X).map_err(|_| "out of memory")?;
            let off = va - IMAGE_BASE;
            if off < image.len() {
                let n = (image.len() - off).min(PAGE_SIZE);
                // SAFETY: a fresh frame, reached through the direct map.
                unsafe { core::ptr::copy_nonoverlapping(image[off..].as_ptr(), phys_to_virt(pa) as *mut u8, n) };
            }
            va += PAGE_SIZE;
        }
        // Instruction fetches must see the bytes just written.
        crate::user::CODE_GEN.fetch_add(1, Release);
        Ok(h)
    }

    pub fn recv_addr(hart: usize) -> usize {
        RECV_BASE + hart * PAGE_SIZE
    }

    pub fn stack_top(hart: usize) -> usize {
        STACK_BASE + (hart + 1) * STACK_STRIDE
    }

    /// Write the delivery record into this hart's receive page.
    pub fn write_delivery(&self, hart: usize, d: &Delivery, payload: Option<&[u8]>) {
        let page = phys_to_virt(self.recv[hart]);
        // SAFETY: the domain owns the frame; only this hart writes it, and
        // only between handlers. Payloads are at most PAYLOAD_MAX bytes.
        unsafe {
            (page as *mut Delivery).write(*d);
            if let Some(p) = payload {
                let dst = (page + abi::PAYLOAD_OFFSET) as *mut u8;
                core::ptr::copy_nonoverlapping(p.as_ptr(), dst, p.len());
            }
        }
    }

    /// Map a fresh zeroed page at `va` (memory actor `#alloc`).
    pub fn alloc_page(&self, va: usize, flags: u64) -> Result<(), MapError> {
        let pa = frame::alloc().ok_or(MapError::OutOfMemory)?;
        if let Err(e) = self.space.table.lock().map(va, pa, flags) {
            frame::free(pa);
            return Err(e);
        }
        self.frames.lock().push(pa);
        Ok(())
    }

    /// Map physical pages the domain does not own (device registers, the
    /// initial archive). They are not freed with the domain.
    pub fn map_phys(&self, va: usize, pa: usize, flags: u64) -> Result<(), MapError> {
        self.space.table.lock().map(va, pa, flags)
    }

    /// Copy bytes into this domain's memory at `va`. Every page must be a
    /// mapped user page; it need not be user-writable, so a loader can fill
    /// read-only and code pages (memory actor `#load`).
    pub fn write_user(&self, va: usize, data: &[u8]) -> Result<(), abi::Error> {
        let end = va.checked_add(data.len()).ok_or(abi::Error::BadAddr)?;
        if va < USER_BOTTOM || end > USER_TOP {
            return Err(abi::Error::BadAddr);
        }
        let mut t = self.space.table.lock();
        let mut done = 0;
        while done < data.len() {
            let a = va + done;
            let (pa, flags) = t.translate(a).ok_or(abi::Error::BadAddr)?;
            let need = PTE_V | PTE_U;
            if flags & need != need {
                return Err(abi::Error::BadAddr);
            }
            let n = (PAGE_SIZE - a % PAGE_SIZE).min(data.len() - done);
            // SAFETY: a frame mapped in this domain, through the direct map.
            unsafe { core::ptr::copy_nonoverlapping(data[done..].as_ptr(), phys_to_virt(pa) as *mut u8, n) };
            done += n;
        }
        // The bytes may be code: every hart syncs its instruction cache
        // before its next user handler.
        crate::user::CODE_GEN.fetch_add(1, Release);
        Ok(())
    }

    /// Copy user memory at `va` into `out`, checking that every page is a
    /// mapped, user-readable page of this domain. The kernel never
    /// dereferences a user pointer directly.
    pub fn read_user(&self, va: usize, out: &mut [u8]) -> Result<(), abi::Error> {
        let end = va.checked_add(out.len()).ok_or(abi::Error::BadAddr)?;
        if va < USER_BOTTOM || end > USER_TOP {
            return Err(abi::Error::BadAddr);
        }
        let mut t = self.space.table.lock();
        let mut done = 0;
        while done < out.len() {
            let a = va + done;
            let (pa, flags) = t.translate(a).ok_or(abi::Error::BadAddr)?;
            let need = PTE_V | PTE_U | PTE_R;
            if flags & need != need {
                return Err(abi::Error::BadAddr);
            }
            let n = (PAGE_SIZE - a % PAGE_SIZE).min(out.len() - done);
            // SAFETY: a frame mapped in this domain, through the direct map.
            unsafe { core::ptr::copy_nonoverlapping(phys_to_virt(pa) as *const u8, out[done..].as_mut_ptr(), n) };
            done += n;
        }
        Ok(())
    }
}

/// The banker side of a domain (milestone 6).
impl Domain {
    /// Debit `ticks` of CPU time. When the budget runs out, the domain is
    /// suspended and its banker gets `#exhausted(CPU, used_ticks)`.
    pub fn charge_cpu(self: &Arc<Self>, ticks: u64) {
        let used = self.cpu_used.fetch_add(ticks, Relaxed) + ticks;
        if self.cpu_left.load(Relaxed) == i64::MAX {
            return;
        }
        let left = self.cpu_left.fetch_sub(ticks as i64, SeqCst) - ticks as i64;
        const CPU_BIT: u32 = 1;
        if left <= 0 && self.suspend.fetch_or(CPU_BIT, SeqCst) & CPU_BIT == 0 {
            self.tell_banker(abi::tag!("exhausted"), [abi::bank::CPU, used, 0], true);
        }
    }

    /// Take `n` pages from the page budget; false (and `#exhausted(PAGES)`)
    /// if there are not enough.
    pub fn charge_pages(self: &Arc<Self>, n: u64) -> bool {
        if self.pages_left.load(Relaxed) == i64::MAX {
            return true;
        }
        if self.pages_left.fetch_sub(n as i64, SeqCst) - (n as i64) < 0 {
            self.pages_left.fetch_add(n as i64, SeqCst);
            self.tell_banker(abi::tag!("exhausted"), [abi::bank::PAGES, n, 0], true);
            return false;
        }
        true
    }

    /// Give `n` pages back to the page budget (a freed buffer).
    pub fn credit_pages(&self, n: u64) {
        if self.pages_left.load(Relaxed) != i64::MAX {
            self.pages_left.fetch_add(n as i64, SeqCst);
        }
    }

    /// Take `n` bytes of the kernel-memory quota (design review 2, change
    /// G). False if they are not there: the send fails with `Full`, and
    /// the banker hears `#exhausted(KMEM)` once until memory comes back.
    pub fn charge_kmem(self: &Arc<Self>, n: u64) -> bool {
        if self.kmem_left.load(Relaxed) == i64::MAX {
            return true;
        }
        if self.kmem_left.fetch_sub(n as i64, SeqCst) - (n as i64) < 0 {
            self.kmem_left.fetch_add(n as i64, SeqCst);
            if !self.kmem_warned.swap(true, SeqCst) {
                self.tell_banker(abi::tag!("exhausted"), [abi::bank::KMEM, n, 0], true);
            }
            return false;
        }
        true
    }

    /// Take `n` bytes even past the quota, for things that must not fail
    /// (a reply's payload, a `#writable` waiter, of which there is one per
    /// sender and target).
    pub fn force_kmem(&self, n: u64) {
        if self.kmem_left.load(Relaxed) != i64::MAX {
            self.kmem_left.fetch_sub(n as i64, SeqCst);
        }
    }

    /// Give back `n` bytes when what they paid for is delivered or dropped.
    pub fn credit_kmem(&self, n: u64) {
        if self.kmem_left.load(Relaxed) != i64::MAX && self.kmem_left.fetch_add(n as i64, SeqCst) + n as i64 > 0 {
            self.kmem_warned.store(false, Relaxed);
        }
    }

    /// The hart this domain's actors are kept on, if any.
    pub fn home(&self) -> Option<usize> {
        let h = self.home.load(Relaxed);
        (h != NO_HOME).then_some(h as usize)
    }

    /// An actor of this domain was ended: `#fault(kind, actor, addr)`.
    /// Set the handler slice to `ms` milliseconds, within
    /// `abi::bank::SLICE_MIN_MS..=SLICE_MAX_MS`.
    pub fn set_slice(&self, ms: u64) {
        let ms = ms.clamp(abi::bank::SLICE_MIN_MS, abi::bank::SLICE_MAX_MS);
        self.slice.store(crate::timer::ms_to_ticks(ms), Relaxed);
    }

    /// Set the live-capability limit (`spawn #quota(CAPS, amount)`).
    pub fn set_cap_limit(&self, limit: usize) {
        self.caps.lock().set_limit(limit);
    }

    /// The domain's scheduling class (`abi::sched`).
    pub fn class(&self) -> u8 {
        self.class.load(Relaxed)
    }

    /// Set the scheduling class; values outside `abi::sched` clamp to NORMAL.
    pub fn set_class(&self, class: u64) {
        let c = match class {
            x if x == abi::sched::LATENCY => abi::sched::LATENCY,
            x if x == abi::sched::BATCH => abi::sched::BATCH,
            x if x == abi::sched::IDLE => abi::sched::IDLE,
            _ => abi::sched::NORMAL,
        };
        self.class.store(c as u8, Relaxed);
    }

    pub fn is_suspended(&self) -> bool {
        self.suspend.load(SeqCst) != 0
    }

    /// Explicit suspension (`#suspend`), separate from CPU exhaustion.
    pub fn suspend_explicit(&self) {
        self.suspend.fetch_or(2, SeqCst);
    }

    /// Suspend and wait until none of the domain's actors is running, so
    /// its memory and mailbox state can be read.
    pub fn quiesce(&self) {
        self.suspend_explicit();
        let ids = self.actors.lock().clone();
        for id in ids {
            loop {
                let running = actor::get(id).is_ok_and(|a| a.status() == actor::Status::Running);
                if !running {
                    break;
                }
                crate::arch::interrupt_window();
                core::hint::spin_loop();
            }
        }
    }

    /// Clear an explicit `#suspend` (a CPU-exhausted domain stays parked).
    pub fn resume_explicit(&self) {
        let parked = {
            let mut p = self.parked.lock();
            let bits = self.suspend.fetch_and(!2, SeqCst) & !2;
            if bits == 0 { core::mem::take(&mut *p) } else { Vec::new() }
        };
        let hart = sched::current();
        for id in parked {
            sched::enqueue(hart, id, sched::Place::Back, self.home(), self.class());
        }
    }

    pub fn fault(self: &Arc<Self>, kind: u64, actor: ActorId, addr: u64) {
        self.tell_banker(abi::tag!("fault"), [kind, actor.index as u64, addr], false);
    }

    fn tell_banker(self: &Arc<Self>, tag: u64, data: [u64; 3], with_domain: bool) {
        let Some(b) = self.banker.lock().as_ref().map(|b| b.id()) else { return };
        let hart = sched::current();
        let mut env = actor::envelope(hart, abi::Message::with(tag, data), None);
        if with_domain {
            env.caps[0] = Some(Cap::Domain(self.clone(), abi::rights::BANK));
        }
        // A banker whose mailbox is full misses the notice; the domain stays
        // suspended until it acts.
        let _ = actor::send(hart, b, env);
    }

    /// `#grant(ticks)` from the banker: add CPU time; if the budget is
    /// positive again, resume the parked actors.
    pub fn grant(&self, ticks: u64) {
        if self.cpu_left.load(Relaxed) != i64::MAX {
            self.cpu_left.fetch_add(ticks as i64, SeqCst);
        }
        if self.cpu_left.load(SeqCst) > 0 {
            let parked = {
                let mut p = self.parked.lock();
                let bits = self.suspend.fetch_and(!1, SeqCst) & !1;
                if bits == 0 { core::mem::take(&mut *p) } else { Vec::new() }
            };
            let hart = sched::current();
            for id in parked {
                sched::enqueue(hart, id, sched::Place::Back, self.home(), self.class());
            }
        }
    }

    /// Called by the scheduler for an actor of this domain that it holds in
    /// Running. If the domain is suspended, the actor is parked (it stays
    /// Queued, so senders do not queue it again) and true is returned.
    pub fn park(&self, a: &actor::Actor) -> bool {
        if !self.is_suspended() {
            return false;
        }
        let mut p = self.parked.lock();
        if !self.is_suspended() {
            return false;
        }
        a.status.store(actor::Status::Queued as u8, SeqCst);
        p.push(a.id);
        true
    }

    /// Break the reply capabilities that the dead actor `a` kept in this
    /// domain's table: their askers get `#broken(HolderDead)` instead of
    /// waiting forever (design review 2, change H).
    pub fn break_kept(&self, a: ActorId) {
        let kept = self.caps.lock().take_where(|c| matches!(c, Cap::Reply(r) if r.holder() == Some(a)));
        for c in kept {
            if let Cap::Reply(r) = c {
                r.break_with(abi::BrokenReason::HolderDead);
            }
        }
    }

    /// `#kill` from the banker: destroy the domain (design review 2,
    /// change H). Its actors die, and every capability in its table is
    /// dropped, kept continuations breaking with `DomainDestroyed`. That
    /// also drops any capability the domain held to itself, so once its
    /// actors are freed and nobody else holds a domain capability to it,
    /// its memory and page table go back too (`Drop`).
    ///
    /// Domains created under this one are destroyed first, depth first, so
    /// a server that dies takes the sessions it made with it.
    pub fn destroy(&self) {
        self.dead.store(true, SeqCst);
        let children = core::mem::take(&mut *self.children.lock());
        for c in children {
            if let Some(c) = c.upgrade() {
                c.destroy();
            }
        }
        self.kill_all();
        let caps = self.caps.lock().take_where(|_| true);
        for c in caps {
            if let Cap::Reply(r) = c {
                r.break_with(abi::BrokenReason::DomainDestroyed);
            }
        }
    }

    /// Record `child` as created under this domain. Fails once this domain
    /// is destroyed: the check and the push happen under the lock that
    /// `destroy` takes after marking the domain dead.
    pub fn adopt(&self, child: &Arc<Domain>) -> Result<(), abi::Error> {
        let mut c = self.children.lock();
        if self.dead.load(SeqCst) {
            return Err(abi::Error::Dead);
        }
        // Forget children that are gone already.
        c.retain(|w| w.strong_count() != 0);
        c.push(Arc::downgrade(child));
        Ok(())
    }

    /// End every actor of the domain.
    pub fn kill_all(&self) {
        let ids = core::mem::take(&mut *self.actors.lock());
        for id in ids {
            actor::kill(id, abi::down::KILLED);
        }
        // Parked actors are dead now; drop them from the list.
        self.parked.lock().clear();
    }
}

impl Drop for Domain {
    fn drop(&mut self) {
        LIVE.fetch_sub(1, Relaxed);
        // Another hart may still have the page table in its satp, so the
        // table and the frames the domain owns are freed only after every
        // hart has passed a quiescent state (see `reclaim`).
        // SAFETY: `space` is not used again.
        let space = unsafe { ManuallyDrop::take(&mut self.space) };
        let frames = core::mem::take(&mut *self.frames.lock());
        crate::reclaim::retire(crate::reclaim::Garbage::Space(space, frames));
    }
}
