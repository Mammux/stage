//! Per-hart run queue: a bounded FIFO ring in the style of Tokio's local
//! queue. The owner pushes at the tail and pops at the head, so actors run
//! in the order they became runnable. A thief takes half of the ring in one
//! step. Items are `u64` (the kernel stores packed actor ids) so every slot
//! can be an atomic.
//!
//! Both the owner's pop and a thief's steal claim items by a compare-and-swap
//! on `head`. A thief copies the items out before its CAS; this is safe
//! because the owner only writes slot `tail % N`, and while `head` is
//! unchanged that slot cannot alias `head..tail` (the ring is never more than
//! full). If the CAS fails the copies are discarded.
//!
//! When the ring is full the owner gets the item back and puts it on the
//! hart's overflow queue (kept by the kernel), which thieves may also drain.

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::sync::atomic::Ordering::*;

use crate::sync::{AtomicU32, AtomicU64};

pub struct LocalQueue {
    head: AtomicU32,
    tail: AtomicU32,
    buf: Box<[AtomicU64]>,
    mask: u32,
}

impl LocalQueue {
    /// `capacity` is rounded up to a power of two.
    pub fn new(capacity: usize) -> Self {
        let cap = capacity.max(2).next_power_of_two();
        assert!(cap <= 1 << 30);
        let buf: Vec<AtomicU64> = (0..cap).map(|_| AtomicU64::new(0)).collect();
        LocalQueue { head: AtomicU32::new(0), tail: AtomicU32::new(0), buf: buf.into_boxed_slice(), mask: cap as u32 - 1 }
    }

    pub fn capacity(&self) -> usize {
        self.mask as usize + 1
    }

    fn slot(&self, i: u32) -> &AtomicU64 {
        &self.buf[(i & self.mask) as usize]
    }

    /// Owner only. `Err(x)` when the ring is full.
    pub fn push(&self, x: u64) -> Result<(), u64> {
        let t = self.tail.load(Relaxed);
        let h = self.head.load(Acquire);
        if t.wrapping_sub(h) as usize >= self.capacity() {
            return Err(x);
        }
        self.slot(t).store(x, Relaxed);
        self.tail.store(t.wrapping_add(1), Release);
        Ok(())
    }

    /// Owner only. Takes the oldest item.
    pub fn pop(&self) -> Option<u64> {
        let mut h = self.head.load(Acquire);
        loop {
            let t = self.tail.load(Relaxed);
            if h == t {
                return None;
            }
            let x = self.slot(h).load(Relaxed);
            match self.head.compare_exchange(h, h.wrapping_add(1), AcqRel, Acquire) {
                Ok(_) => return Some(x),
                Err(cur) => h = cur, // a thief took some; retry
            }
        }
    }

    /// Any hart. Moves half of this queue (rounded up) into `dst`, which
    /// must be owned by the caller, and returns one of the stolen items for
    /// the caller to run now. `dst` must have room (the kernel only steals
    /// when its own ring is empty).
    pub fn steal_half_into(&self, dst: &LocalQueue) -> Option<u64> {
        let mut tmp = [0u64; 64];
        loop {
            let h = self.head.load(Acquire);
            let t = self.tail.load(Acquire);
            let n = t.wrapping_sub(h);
            if n == 0 {
                return None;
            }
            if n as usize > self.capacity() {
                continue; // head moved between the two loads; read again
            }
            let take = (n - n / 2).min(tmp.len() as u32);
            for i in 0..take {
                tmp[i as usize] = self.slot(h.wrapping_add(i)).load(Relaxed);
            }
            if self.head.compare_exchange(h, h.wrapping_add(take), AcqRel, Acquire).is_ok() {
                for &x in &tmp[1..take as usize] {
                    dst.push(x).expect("steal destination full");
                }
                return Some(tmp[0]);
            }
        }
    }

    /// Approximate; any hart.
    pub fn len(&self) -> usize {
        let t = self.tail.load(Acquire);
        let h = self.head.load(Acquire);
        (t.wrapping_sub(h) as usize).min(self.capacity())
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicU64 as StdU64, Ordering};
    use std::sync::Arc;
    use std::thread;

    #[test]
    fn fifo_for_owner() {
        let q = LocalQueue::new(8);
        for i in 1..=3 {
            q.push(i).unwrap();
        }
        assert_eq!(q.pop(), Some(1));
        assert_eq!(q.pop(), Some(2));
        assert_eq!(q.pop(), Some(3));
        assert_eq!(q.pop(), None);
    }

    #[test]
    fn full_and_wraparound() {
        let q = LocalQueue::new(4);
        for round in 0..10u64 {
            for i in 0..4 {
                q.push(round * 10 + i).unwrap();
            }
            assert_eq!(q.push(99), Err(99));
            for i in 0..4 {
                assert_eq!(q.pop(), Some(round * 10 + i));
            }
        }
    }

    #[test]
    fn steal_half_moves_oldest_half() {
        let a = LocalQueue::new(16);
        let b = LocalQueue::new(16);
        for i in 0..7 {
            a.push(i).unwrap();
        }
        // 7 items: thief takes 4 (0..4), runs 0 now, keeps 1,2,3.
        assert_eq!(a.steal_half_into(&b), Some(0));
        assert_eq!(b.len(), 3);
        assert_eq!(a.len(), 3);
        assert_eq!(b.pop(), Some(1));
        assert_eq!(a.pop(), Some(4));
        let empty = LocalQueue::new(4);
        assert_eq!(empty.steal_half_into(&b), None);
    }

    #[test]
    fn every_item_taken_exactly_once() {
        const N: u64 = 200_000;
        let q = Arc::new(LocalQueue::new(256));
        let done = Arc::new(AtomicBool::new(false));
        let sum = Arc::new(StdU64::new(0));
        let count = Arc::new(StdU64::new(0));
        let thieves: Vec<_> = (0..3)
            .map(|_| {
                let (q, done, sum, count) = (q.clone(), done.clone(), sum.clone(), count.clone());
                thread::spawn(move || {
                    let mine = LocalQueue::new(256);
                    loop {
                        match q.steal_half_into(&mine) {
                            Some(x) => {
                                let mut s = x;
                                let mut c = 1;
                                while let Some(y) = mine.pop() {
                                    s += y;
                                    c += 1;
                                }
                                sum.fetch_add(s, Ordering::Relaxed);
                                count.fetch_add(c, Ordering::Relaxed);
                            }
                            None if done.load(Ordering::Acquire) => break,
                            None => thread::yield_now(),
                        }
                    }
                })
            })
            .collect();
        let mut i = 1;
        while i <= N {
            if q.push(i).is_ok() {
                i += 1;
            }
            if i % 3 == 0 {
                if let Some(x) = q.pop() {
                    sum.fetch_add(x, Ordering::Relaxed);
                    count.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        while let Some(x) = q.pop() {
            sum.fetch_add(x, Ordering::Relaxed);
            count.fetch_add(1, Ordering::Relaxed);
        }
        done.store(true, Ordering::Release);
        for t in thieves {
            t.join().unwrap();
        }
        assert_eq!(count.load(Ordering::Relaxed), N);
        assert_eq!(sum.load(Ordering::Relaxed), N * (N + 1) / 2);
    }
}

#[cfg(all(test, loom))]
mod loom_tests {
    use super::*;
    use loom::sync::Arc;
    use loom::thread;

    #[test]
    fn owner_pop_races_steal_half() {
        loom::model(|| {
            let q = Arc::new(LocalQueue::new(4));
            q.push(1).unwrap();
            q.push(2).unwrap();
            let thief = {
                let q = q.clone();
                thread::spawn(move || {
                    let mine = LocalQueue::new(4);
                    let mut got = 0;
                    if let Some(x) = q.steal_half_into(&mine) {
                        got += x;
                        while let Some(y) = mine.pop() {
                            got += y;
                        }
                    }
                    got
                })
            };
            let mut mine = 0;
            while let Some(x) = q.pop() {
                mine += x;
            }
            let theirs = thief.join().unwrap();
            assert_eq!(mine + theirs, 3, "every item taken exactly once");
        });
    }

    #[test]
    fn push_during_steal() {
        loom::model(|| {
            let q = Arc::new(LocalQueue::new(2));
            q.push(1).unwrap();
            let thief = {
                let q = q.clone();
                thread::spawn(move || {
                    let mine = LocalQueue::new(2);
                    q.steal_half_into(&mine).unwrap_or(0) + mine.pop().unwrap_or(0)
                })
            };
            let pushed = q.push(2).is_ok();
            let mut mine = 0;
            while let Some(x) = q.pop() {
                mine += x;
            }
            let theirs = thief.join().unwrap();
            assert_eq!(mine + theirs, if pushed { 3 } else { 1 });
        });
    }
}
