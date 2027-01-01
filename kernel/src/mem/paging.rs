//! Sv39 page tables and ASIDs.
//!
//! The kernel runs on `BOOT_PT` (built in boot.S). Every domain gets its own
//! root table whose upper half (entries 256..511: direct map and kernel
//! image) is copied from `BOOT_PT`, so the kernel is mapped in every address
//! space and a trap never needs to switch tables. User mappings live in the
//! lower half with 4 KiB pages.
//!
//! ASIDs: the width is probed at boot by writing all ones to satp.ASID and
//! reading it back. ASIDs are handed out lazily with a generation counter;
//! when they run out, the generation is bumped, every hart flushes its TLB
//! once (the next time it switches domains), and domains get new ASIDs as
//! they next run. With no ASID bits, every domain switch flushes the TLB.

use core::arch::asm;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering::*};

use spin::Mutex;

use super::{frame, phys_to_virt, virt_to_phys, PAGE_SIZE};

pub const PTE_V: u64 = 1 << 0;
pub const PTE_R: u64 = 1 << 1;
pub const PTE_W: u64 = 1 << 2;
pub const PTE_X: u64 = 1 << 3;
pub const PTE_U: u64 = 1 << 4;
pub const PTE_A: u64 = 1 << 6;
pub const PTE_D: u64 = 1 << 7;

/// First address above user space (lower half of Sv39).
pub const USER_TOP: usize = 0x40_0000_0000;
/// Lowest user address; page 0 is never mapped.
pub const USER_BOTTOM: usize = 0x1000;

const SATP_SV39: usize = 8 << 60;

extern "C" {
    static BOOT_PT: [u64; 512];
}

pub fn kernel_root_pa() -> usize {
    virt_to_phys(unsafe { BOOT_PT.as_ptr() } as usize)
}

fn table(pa: usize) -> &'static mut [u64; 512] {
    unsafe { &mut *(phys_to_virt(pa) as *mut [u64; 512]) }
}

fn pte_pa(pte: u64) -> usize {
    ((pte >> 10) << 12) as usize
}

fn is_leaf(pte: u64) -> bool {
    pte & (PTE_R | PTE_W | PTE_X) != 0
}

#[derive(Debug, PartialEq, Eq)]
pub enum MapError {
    /// Address outside user space or not page aligned.
    BadAddr,
    AlreadyMapped,
    OutOfMemory,
}

pub struct PageTable {
    root: usize,
}

impl PageTable {
    /// A new address space with the kernel's upper half and no user mappings.
    pub fn new() -> Option<PageTable> {
        let root = frame::alloc()?;
        let (src, dst) = (unsafe { &BOOT_PT }, table(root));
        dst[256..].copy_from_slice(&src[256..]);
        Some(PageTable { root })
    }

    pub fn root_pa(&self) -> usize {
        self.root
    }

    fn check(va: usize) -> Result<(), MapError> {
        if va < USER_BOTTOM || va >= USER_TOP || va % PAGE_SIZE != 0 {
            Err(MapError::BadAddr)
        } else {
            Ok(())
        }
    }

    /// The level-0 PTE for `va`, creating intermediate tables if asked.
    fn walk(&mut self, va: usize, create: bool) -> Result<Option<&'static mut u64>, MapError> {
        let mut t = table(self.root);
        for level in [2, 1] {
            let idx = (va >> (12 + 9 * level)) & 0x1ff;
            let pte = t[idx];
            if pte & PTE_V == 0 {
                if !create {
                    return Ok(None);
                }
                let next = frame::alloc().ok_or(MapError::OutOfMemory)?;
                t[idx] = ((next as u64 >> 12) << 10) | PTE_V;
            } else if is_leaf(pte) {
                return Err(MapError::AlreadyMapped); // a superpage; never made for users
            }
            t = table(pte_pa(t[idx]));
        }
        Ok(Some(&mut t[(va >> 12) & 0x1ff]))
    }

    /// Map one user page. `flags` is a combination of R/W/X; U, V, A and D
    /// are added here.
    pub fn map(&mut self, va: usize, pa: usize, flags: u64) -> Result<(), MapError> {
        Self::check(va)?;
        let pte = self.walk(va, true)?.unwrap();
        if *pte & PTE_V != 0 {
            return Err(MapError::AlreadyMapped);
        }
        *pte = ((pa as u64 >> 12) << 10) | flags | PTE_U | PTE_V | PTE_A | PTE_D;
        Ok(())
    }

    /// Remove a user mapping and return the frame it pointed at. The caller
    /// must fence the TLBs (`fence_asid`) of harts that ran this domain.
    pub fn unmap(&mut self, va: usize) -> Option<usize> {
        Self::check(va).ok()?;
        let pte = self.walk(va, false).ok()??;
        if *pte & PTE_V == 0 {
            return None;
        }
        let pa = pte_pa(*pte);
        *pte = 0;
        Some(pa)
    }

    /// (physical address, flags) of a mapped user page.
    pub fn translate(&mut self, va: usize) -> Option<(usize, u64)> {
        let off = va % PAGE_SIZE;
        let pte = self.walk(va - off, false).ok()??;
        (*pte & PTE_V != 0).then(|| (pte_pa(*pte) + off, *pte & 0x3ff))
    }

    /// The first mapped user page at or above `after + 1`: (va, flags).
    pub fn next_user_page(&self, after: usize) -> Option<(usize, u64)> {
        fn descend(t: &[u64; 512], level: usize, base: usize, after: usize) -> Option<(usize, u64)> {
            for i in 0..512 {
                let span = 1usize << (12 + 9 * level);
                let va = base + i * span;
                if va + span <= after {
                    continue;
                }
                let pte = t[i];
                if pte & PTE_V == 0 {
                    continue;
                }
                if level == 0 {
                    if is_leaf(pte) && va > after {
                        return Some((va, pte & 0x3ff));
                    }
                } else if !is_leaf(pte) {
                    if let Some(found) = descend(table(pte_pa(pte)), level - 1, va, after) {
                        return Some(found);
                    }
                }
            }
            None
        }
        let root = table(self.root);
        for i in 0..256 {
            let va = i << 30;
            if va + (1 << 30) <= after {
                continue;
            }
            let pte = root[i];
            if pte & PTE_V == 0 || is_leaf(pte) {
                continue;
            }
            if let Some(found) = descend(table(pte_pa(pte)), 1, va, after) {
                return Some(found);
            }
        }
        None
    }
}

impl Drop for PageTable {
    /// Frees the page-table pages of the lower half. Mapped frames belong to
    /// whoever mapped them (the memory actor) and are not freed here.
    fn drop(&mut self) {
        fn free_level(pa: usize, level: usize) {
            if level > 0 {
                for &pte in table(pa).iter() {
                    if pte & PTE_V != 0 && !is_leaf(pte) {
                        free_level(pte_pa(pte), level - 1);
                    }
                }
            }
            frame::free(pa);
        }
        let root = table(self.root);
        for &pte in &root[..256] {
            if pte & PTE_V != 0 && !is_leaf(pte) {
                free_level(pte_pa(pte), 1);
            }
        }
        frame::free(self.root);
    }
}

/// ASID allocation with generations. Pure logic, so it can be exercised with
/// a small width.
pub struct AsidAllocator {
    max: u64,
    next: u64,
    pub generation: u64,
}

impl AsidAllocator {
    /// ASID 0 is the kernel's.
    pub const fn new(bits: u32) -> Self {
        AsidAllocator { max: (1u64 << bits) - 1, next: 1, generation: 1 }
    }

    /// Given a domain's packed `(generation << 16) | asid` (0 = none), return
    /// a valid one for the current generation, starting a new generation if
    /// the ASIDs have run out.
    pub fn assign(&mut self, slot: u64) -> u64 {
        if self.max == 0 {
            return self.generation << 16; // no ASIDs: always 0
        }
        if slot >> 16 == self.generation {
            return slot;
        }
        if self.next > self.max {
            self.generation += 1;
            self.next = 1;
        }
        let asid = self.next;
        self.next += 1;
        (self.generation << 16) | asid
    }
}

static ASIDS: Mutex<AsidAllocator> = Mutex::new(AsidAllocator::new(0));
static ASID_BITS: AtomicUsize = AtomicUsize::new(0);
/// Mirror of the allocator's generation, for `activate`'s lock-free fast path.
static GENERATION: AtomicU64 = AtomicU64::new(1);

/// Probe the ASID width. Boot hart, before any domain exists.
pub fn init() -> u32 {
    let root = kernel_root_pa() >> 12;
    let probe = SATP_SV39 | (0xffff << 44) | root;
    let back: usize;
    unsafe {
        asm!("csrw satp, {0}", "csrr {1}, satp", "csrw satp, {2}", "sfence.vma",
             in(reg) probe, out(reg) back, in(reg) SATP_SV39 | root);
    }
    let bits = ((back >> 44) & 0xffff).count_ones();
    ASID_BITS.store(bits as usize, Relaxed);
    *ASIDS.lock() = AsidAllocator::new(bits);
    bits
}

pub fn asid_bits() -> u32 {
    ASID_BITS.load(Relaxed) as u32
}

/// Per-domain address space: page table plus its current ASID.
pub struct AddressSpace {
    pub table: Mutex<PageTable>,
    root: usize,
    asid: AtomicU64,
}

impl AddressSpace {
    pub fn new() -> Option<Self> {
        let t = PageTable::new()?;
        let root = t.root_pa();
        Some(AddressSpace { table: Mutex::new(t), root, asid: AtomicU64::new(0) })
    }

    pub fn asid(&self) -> u16 {
        self.asid.load(Relaxed) as u16
    }

    /// Switch this hart to the address space. `hart_gen` is the hart's
    /// record of the last ASID generation it flushed for.
    pub fn activate(&self, hart_gen: &AtomicU64) {
        // Fast path: this hart already runs on this table with a current
        // ASID (the common case for actors of one domain talking).
        let slot = self.asid.load(Relaxed);
        let gen = GENERATION.load(Relaxed);
        if ASID_BITS.load(Relaxed) != 0 && slot >> 16 == gen && hart_gen.load(Relaxed) == gen {
            let want = SATP_SV39 | (((slot & 0xffff) as usize) << 44) | (self.root >> 12);
            let now: usize;
            unsafe { asm!("csrr {}, satp", out(reg) now) };
            if now == want {
                return;
            }
        }
        let (slot, gen, flush_all) = {
            let mut a = ASIDS.lock();
            let slot = a.assign(self.asid.load(Relaxed));
            self.asid.store(slot, Relaxed);
            GENERATION.store(a.generation, Relaxed);
            (slot, a.generation, a.max == 0)
        };
        let asid = (slot & 0xffff) as usize;
        unsafe { asm!("csrw satp, {}", in(reg) SATP_SV39 | (asid << 44) | (self.root >> 12)) };
        if flush_all || hart_gen.swap(gen, Relaxed) != gen {
            unsafe { asm!("sfence.vma") };
        }
    }

    /// Fence every hart's TLB entries for a range of this address space.
    pub fn fence_range(&self, va: usize, len: usize) {
        let asid = self.asid() as usize;
        crate::sbi::remote_sfence_vma_asid(usize::MAX, va, len, asid);
    }

    /// Fence other harts' TLB entries for one page of this address space
    /// after an unmap (this hart included).
    pub fn fence_page(&self, va: usize) {
        let asid = self.asid() as usize;
        crate::sbi::remote_sfence_vma_asid(usize::MAX, va, PAGE_SIZE, asid);
    }
}

/// Back to the kernel's own table (ASID 0).
pub fn activate_kernel() {
    unsafe { asm!("csrw satp, {}", in(reg) SATP_SV39 | (kernel_root_pa() >> 12)) };
}
