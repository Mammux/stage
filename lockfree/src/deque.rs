//! Fixed-capacity Chase–Lev work-stealing deque, following
//! Lê, Pop, Cohen and Zappa Nardelli, "Correct and Efficient Work-Stealing
//! for Weak Memory Models" (PPoPP 2013).
//!
//! The owner pushes and pops at the bottom; thieves steal from the top.
//! Items are `u64` so that every slot can be an atomic and no item is ever
//! read while it is being written. The kernel stores packed actor ids.
//!
//! The deque does not grow. The kernel sizes it to the maximum number of
//! actors: an actor is on at most one run queue at a time (it must be in the
//! `Queued` state), so a run queue can never overflow.

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::sync::atomic::Ordering::*;

use crate::sync::{fence, AtomicIsize, AtomicU64};

#[derive(Debug, PartialEq, Eq)]
pub enum Steal {
    Empty,
    /// Lost a race with the owner or another thief; try again.
    Retry,
    Success(u64),
}

pub struct Deque {
    top: AtomicIsize,
    bottom: AtomicIsize,
    buf: Box<[AtomicU64]>,
    mask: usize,
}

impl Deque {
    /// `capacity` is rounded up to a power of two.
    pub fn new(capacity: usize) -> Self {
        let cap = capacity.max(2).next_power_of_two();
        let buf: Vec<AtomicU64> = (0..cap).map(|_| AtomicU64::new(0)).collect();
        Deque { top: AtomicIsize::new(0), bottom: AtomicIsize::new(0), buf: buf.into_boxed_slice(), mask: cap - 1 }
    }

    pub fn capacity(&self) -> usize {
        self.mask + 1
    }

    fn slot(&self, i: isize) -> &AtomicU64 {
        &self.buf[i as usize & self.mask]
    }

    /// Owner only. Returns `Err(x)` if the deque is full.
    pub fn push(&self, x: u64) -> Result<(), u64> {
        let b = self.bottom.load(Relaxed);
        let t = self.top.load(Acquire);
        if b - t >= self.capacity() as isize {
            return Err(x);
        }
        self.slot(b).store(x, Relaxed);
        fence(Release);
        self.bottom.store(b + 1, Relaxed);
        Ok(())
    }

    /// Owner only. Takes the most recently pushed item.
    pub fn pop(&self) -> Option<u64> {
        let b = self.bottom.load(Relaxed) - 1;
        self.bottom.store(b, Relaxed);
        fence(SeqCst);
        let t = self.top.load(Relaxed);
        if t > b {
            // Empty.
            self.bottom.store(b + 1, Relaxed);
            return None;
        }
        let x = self.slot(b).load(Relaxed);
        if t == b {
            // Last item: race thieves for it.
            let won = self.top.compare_exchange(t, t + 1, SeqCst, Relaxed).is_ok();
            self.bottom.store(b + 1, Relaxed);
            return if won { Some(x) } else { None };
        }
        Some(x)
    }

    /// Any thread. Takes the oldest item.
    pub fn steal(&self) -> Steal {
        let t = self.top.load(Acquire);
        fence(SeqCst);
        let b = self.bottom.load(Acquire);
        if t >= b {
            return Steal::Empty;
        }
        let x = self.slot(t).load(Relaxed);
        match self.top.compare_exchange(t, t + 1, SeqCst, Relaxed) {
            Ok(_) => Steal::Success(x),
            Err(_) => Steal::Retry,
        }
    }

    /// Approximate; any thread.
    pub fn len(&self) -> usize {
        let b = self.bottom.load(Relaxed);
        let t = self.top.load(Relaxed);
        (b - t).max(0) as usize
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
    fn lifo_for_owner_fifo_for_thief() {
        let d = Deque::new(8);
        for i in 1..=3 {
            d.push(i).unwrap();
        }
        assert_eq!(d.steal(), Steal::Success(1));
        assert_eq!(d.pop(), Some(3));
        assert_eq!(d.pop(), Some(2));
        assert_eq!(d.pop(), None);
        assert_eq!(d.steal(), Steal::Empty);
    }

    #[test]
    fn full() {
        let d = Deque::new(4);
        for i in 0..4 {
            d.push(i).unwrap();
        }
        assert_eq!(d.push(9), Err(9));
        d.pop();
        d.push(9).unwrap();
    }

    #[test]
    fn every_item_taken_exactly_once() {
        const N: u64 = 200_000;
        let d = Arc::new(Deque::new(1024));
        let done = Arc::new(AtomicBool::new(false));
        let sum = Arc::new(StdU64::new(0));
        let count = Arc::new(StdU64::new(0));
        let thieves: Vec<_> = (0..3)
            .map(|_| {
                let (d, done, sum, count) = (d.clone(), done.clone(), sum.clone(), count.clone());
                thread::spawn(move || loop {
                    match d.steal() {
                        Steal::Success(x) => {
                            sum.fetch_add(x, Ordering::Relaxed);
                            count.fetch_add(1, Ordering::Relaxed);
                        }
                        Steal::Retry => {}
                        Steal::Empty if done.load(Ordering::Acquire) => break,
                        Steal::Empty => thread::yield_now(),
                    }
                })
            })
            .collect();
        let mut i = 1;
        while i <= N {
            if d.push(i).is_ok() {
                i += 1;
            }
            if i % 3 == 0 {
                if let Some(x) = d.pop() {
                    sum.fetch_add(x, Ordering::Relaxed);
                    count.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        while let Some(x) = d.pop() {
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
    fn owner_and_thief_race_for_last_item() {
        loom::model(|| {
            let d = Arc::new(Deque::new(2));
            d.push(7).unwrap();
            let thief = {
                let d = d.clone();
                thread::spawn(move || match d.steal() {
                    Steal::Success(x) => Some(x),
                    _ => None,
                })
            };
            let mine = d.pop();
            let theirs = thief.join().unwrap();
            // Exactly one side gets the item.
            assert!(mine.is_some() != theirs.is_some());
        });
    }
}
