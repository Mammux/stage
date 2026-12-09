//! Kernel memory: a heap for kernel objects and a bitmap frame allocator over
//! the rest of RAM. (Sv39 page tables arrive with user mode in milestone 5.)

pub mod frame;

use linked_list_allocator::LockedHeap;

use crate::dtb::Region;

pub const PAGE_SIZE: usize = 4096;
pub const HEAP_SIZE: usize = 32 << 20;

#[global_allocator]
static HEAP: LockedHeap = LockedHeap::empty();

extern "C" {
    static __kernel_start: u8;
    static __kernel_end: u8;
}

pub fn kernel_range() -> (usize, usize) {
    unsafe { (&__kernel_start as *const u8 as usize, &__kernel_end as *const u8 as usize) }
}

/// Set up the heap right after the kernel image, and hand everything after
/// it to the frame allocator. Returns (heap, frames) for the boot log.
pub fn init(ram: Region, dtb: usize) -> (Region, Region) {
    let (_, kend) = kernel_range();
    let heap = Region { base: align_up(kend, PAGE_SIZE), size: HEAP_SIZE };
    unsafe { HEAP.lock().init(heap.base as *mut u8, heap.size) };

    let mut free_start = heap.base + heap.size;
    // QEMU places the device tree near the top of RAM; keep it out of the pool.
    let ram_end = ram.base + ram.size;
    let free_end = if dtb > free_start && dtb < ram_end { align_down(dtb, PAGE_SIZE) } else { ram_end };
    free_start = align_up(free_start, PAGE_SIZE);
    let frames = Region { base: free_start, size: free_end - free_start };
    frame::init(frames);
    (heap, frames)
}

pub const fn align_up(x: usize, a: usize) -> usize {
    (x + a - 1) & !(a - 1)
}

pub const fn align_down(x: usize, a: usize) -> usize {
    x & !(a - 1)
}
