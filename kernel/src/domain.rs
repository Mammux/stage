//! Protection domains (milestone 5b): an address space plus a capability
//! table. Every actor lives in exactly one domain; actors of one domain share
//! its memory and its slots.
//!
//! Each domain has, for every hart, a receive page (read-only to the user,
//! written by the kernel before each delivery) and a 16 KiB handler stack
//! with an unmapped guard page below it, at the fixed addresses in
//! `abi::layout`. A handler runs to completion on its hart, so one stack and
//! one receive page per hart suffice however many actors the domain has.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering::*};

use abi::layout::{IMAGE_BASE, RECV_BASE, STACK_BASE, STACK_SIZE, STACK_STRIDE};
use abi::{Delivery, ImageHeader, IMAGE_MAGIC};
use spin::Mutex;

use crate::cap::CapTable;
use crate::mem::paging::{AddressSpace, PTE_R, PTE_U, PTE_V, PTE_W, PTE_X, USER_BOTTOM, USER_TOP};
use crate::mem::{frame, phys_to_virt, PAGE_SIZE};
use crate::sched;

pub struct Domain {
    pub id: u32,
    pub space: AddressSpace,
    pub caps: Mutex<CapTable>,
    /// Physical address of each hart's receive page.
    recv: Vec<usize>,
    /// Every frame mapped into the domain; freed with it.
    frames: Mutex<Vec<usize>>,
}

static NEXT_ID: AtomicU32 = AtomicU32::new(1);

#[derive(Debug)]
pub struct OutOfMemory;

impl Domain {
    pub fn new() -> Result<Arc<Domain>, OutOfMemory> {
        let space = AddressSpace::new().ok_or(OutOfMemory)?;
        let mut d = Domain {
            id: NEXT_ID.fetch_add(1, Relaxed),
            space,
            caps: Mutex::new(CapTable::new()),
            recv: Vec::new(),
            frames: Mutex::new(Vec::new()),
        };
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
        unsafe { core::arch::asm!("fence.i") };
        Ok(h)
    }

    pub fn recv_addr(hart: usize) -> usize {
        RECV_BASE + hart * PAGE_SIZE
    }

    pub fn stack_top(hart: usize) -> usize {
        STACK_BASE + (hart + 1) * STACK_STRIDE
    }

    /// Write the delivery record into this hart's receive page.
    pub fn write_delivery(&self, hart: usize, d: &Delivery) {
        // SAFETY: the domain owns the frame; only this hart writes it, and
        // only between handlers.
        unsafe { (phys_to_virt(self.recv[hart]) as *mut Delivery).write(*d) };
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

impl Drop for Domain {
    fn drop(&mut self) {
        // The page-table pages go with `space`; the mapped frames are ours.
        for &pa in self.frames.lock().iter() {
            frame::free(pa);
        }
    }
}
