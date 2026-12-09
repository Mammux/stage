//! Bitmap physical frame allocator. One bit per 4 KiB frame; a set bit means
//! the frame is in use. A per-hart cache of free frames is planned for when
//! domains start allocating heavily (milestone 5).

use alloc::vec;
use alloc::vec::Vec;
use spin::Mutex;

use super::PAGE_SIZE;
use crate::dtb::Region;

struct Bitmap {
    base: usize,
    frames: usize,
    bits: Vec<u64>,
    /// Search hint: no free frame below this index.
    hint: usize,
    used: usize,
}

static FRAMES: Mutex<Option<Bitmap>> = Mutex::new(None);

pub fn init(r: Region) {
    let frames = r.size / PAGE_SIZE;
    let mut bits = vec![0u64; frames.div_ceil(64)];
    // Mark the tail of the last word as used so it is never handed out.
    for i in frames..bits.len() * 64 {
        bits[i / 64] |= 1 << (i % 64);
    }
    *FRAMES.lock() = Some(Bitmap { base: r.base, frames, bits, hint: 0, used: 0 });
}

/// Allocate one zeroed physical frame; returns its physical address.
pub fn alloc() -> Option<usize> {
    let mut g = FRAMES.lock();
    let bm = g.as_mut()?;
    let start = bm.hint / 64;
    for w in start..bm.bits.len() {
        if bm.bits[w] != u64::MAX {
            let bit = (!bm.bits[w]).trailing_zeros() as usize;
            bm.bits[w] |= 1 << bit;
            bm.hint = w * 64;
            bm.used += 1;
            let pa = bm.base + (w * 64 + bit) * PAGE_SIZE;
            drop(g);
            unsafe { core::ptr::write_bytes(super::phys_to_virt(pa) as *mut u8, 0, PAGE_SIZE) };
            return Some(pa);
        }
    }
    None
}

pub fn free(pa: usize) {
    let mut g = FRAMES.lock();
    let bm = g.as_mut().expect("frame allocator not initialised");
    let i = (pa - bm.base) / PAGE_SIZE;
    assert!(i < bm.frames && pa % PAGE_SIZE == 0, "bad frame {pa:#x}");
    assert!(bm.bits[i / 64] & (1 << (i % 64)) != 0, "double free of frame {pa:#x}");
    bm.bits[i / 64] &= !(1 << (i % 64));
    bm.hint = bm.hint.min(i);
    bm.used -= 1;
}

/// (used, total) frames.
pub fn stats() -> (usize, usize) {
    let g = FRAMES.lock();
    g.as_ref().map_or((0, 0), |b| (b.used, b.frames))
}
