//! Bounded MPSC mailbox (Dmitry Vyukov's non-intrusive MPSC queue).
//!
//! Producers swap themselves onto `head` and then link the previous node to
//! the new one. The single consumer follows `next` pointers from `tail`, which
//! always points at a stub node whose value has already been taken.
//!
//! A push is visible to the consumer once [`Mailbox::push`] returns. The
//! kernel's Idle/Queued/Running protocol relies on that: a sender only tries to
//! queue the actor after its push has completed.

use alloc::boxed::Box;
use core::ptr;
use core::sync::atomic::Ordering::*;

use crate::sync::{AtomicPtr, AtomicUsize, UnsafeCell};

struct Node<T> {
    next: AtomicPtr<Node<T>>,
    value: UnsafeCell<Option<T>>,
}

impl<T> Node<T> {
    fn alloc(value: Option<T>) -> *mut Node<T> {
        Box::into_raw(Box::new(Node { next: AtomicPtr::new(ptr::null_mut()), value: UnsafeCell::new(value) }))
    }
}

/// Returned by [`Mailbox::push`] when the mailbox is at capacity.
/// Gives the value back to the caller.
#[derive(Debug, PartialEq, Eq)]
pub struct Full<T>(pub T);

pub struct Mailbox<T> {
    /// Most recently pushed node (producers).
    head: AtomicPtr<Node<T>>,
    /// Stub node; its successor is the oldest message (consumer only).
    tail: AtomicPtr<Node<T>>,
    len: AtomicUsize,
    capacity: usize,
}

unsafe impl<T: Send> Send for Mailbox<T> {}
unsafe impl<T: Send> Sync for Mailbox<T> {}

impl<T> Mailbox<T> {
    pub fn new(capacity: usize) -> Self {
        let stub = Node::alloc(None);
        Mailbox { head: AtomicPtr::new(stub), tail: AtomicPtr::new(stub), len: AtomicUsize::new(0), capacity }
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Number of messages pushed and not yet popped (approximate under races).
    pub fn len(&self) -> usize {
        self.len.load(Relaxed)
    }

    /// Enqueue a value. Safe to call from any number of threads at once.
    pub fn push(&self, value: T) -> Result<(), Full<T>> {
        // Reserve space first so the bound holds under concurrent pushes.
        let mut n = self.len.load(Relaxed);
        loop {
            if n >= self.capacity {
                return Err(Full(value));
            }
            match self.len.compare_exchange_weak(n, n + 1, Relaxed, Relaxed) {
                Ok(_) => break,
                Err(cur) => n = cur,
            }
        }
        let node = Node::alloc(Some(value));
        let prev = self.head.swap(node, AcqRel);
        // SAFETY: `prev` stays alive until the consumer has moved past it,
        // which it cannot do before this link is published.
        unsafe { (*prev).next.store(node, SeqCst) };
        Ok(())
    }

    /// Dequeue the oldest value.
    ///
    /// # Safety
    /// Only one thread may call `pop` (or `is_empty`) at a time: the caller
    /// must be the mailbox's single consumer.
    pub unsafe fn pop(&self) -> Option<T> {
        let tail = self.tail.load(Relaxed);
        let next = (*tail).next.load(SeqCst);
        if next.is_null() {
            return None;
        }
        // `next` becomes the new stub; take its value and free the old stub.
        let value = (*next).value.with_mut(|v| (*v).take());
        self.tail.store(next, Relaxed);
        drop(Box::from_raw(tail));
        self.len.fetch_sub(1, Relaxed);
        value
    }

    /// True if no completed push is waiting. Consumer side only, like `pop`.
    pub fn is_empty(&self) -> bool {
        let tail = self.tail.load(Relaxed);
        unsafe { (*tail).next.load(SeqCst).is_null() }
    }
}

impl<T> Drop for Mailbox<T> {
    fn drop(&mut self) {
        unsafe {
            while self.pop().is_some() {}
            drop(Box::from_raw(self.tail.load(Relaxed)));
        }
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::thread;

    #[test]
    fn fifo_single_thread() {
        let mb = Mailbox::new(8);
        assert!(mb.is_empty());
        for i in 0..5 {
            mb.push(i).unwrap();
        }
        assert_eq!(mb.len(), 5);
        for i in 0..5 {
            assert_eq!(unsafe { mb.pop() }, Some(i));
        }
        assert_eq!(unsafe { mb.pop() }, None);
        assert!(mb.is_empty());
    }

    #[test]
    fn bounded() {
        let mb = Mailbox::new(2);
        mb.push(1).unwrap();
        mb.push(2).unwrap();
        assert_eq!(mb.push(3), Err(Full(3)));
        unsafe { mb.pop() };
        mb.push(3).unwrap();
    }

    #[test]
    fn drops_pending_values() {
        let v = Arc::new(());
        {
            let mb = Mailbox::new(4);
            mb.push(v.clone()).unwrap();
            mb.push(v.clone()).unwrap();
        }
        assert_eq!(Arc::strong_count(&v), 1);
    }

    #[test]
    fn many_producers_fifo_per_producer() {
        const P: u64 = 4;
        const N: u64 = 20_000;
        let mb = Arc::new(Mailbox::new(usize::MAX));
        let handles: Vec<_> = (0..P)
            .map(|p| {
                let mb = mb.clone();
                thread::spawn(move || {
                    for i in 0..N {
                        mb.push((p, i)).unwrap();
                    }
                })
            })
            .collect();
        let mut next = [0u64; P as usize];
        let mut got = 0;
        while got < P * N {
            if let Some((p, i)) = unsafe { mb.pop() } {
                assert_eq!(next[p as usize], i, "per-sender FIFO violated");
                next[p as usize] += 1;
                got += 1;
            }
        }
        for h in handles {
            h.join().unwrap();
        }
        assert!(mb.is_empty());
    }
}

#[cfg(all(test, loom))]
mod loom_tests {
    use super::*;
    use loom::sync::Arc;
    use loom::thread;

    #[test]
    fn two_producers_one_consumer() {
        loom::model(|| {
            let mb = Arc::new(Mailbox::new(4));
            let ps: Vec<_> = (0..2)
                .map(|p| {
                    let mb = mb.clone();
                    thread::spawn(move || mb.push(p).unwrap())
                })
                .collect();
            let mut seen = 0;
            let mut sum = 0;
            while seen < 2 {
                if let Some(v) = unsafe { mb.pop() } {
                    sum += v;
                    seen += 1;
                } else {
                    thread::yield_now();
                }
            }
            for p in ps {
                p.join().unwrap();
            }
            assert_eq!(sum, 1);
            assert!(mb.is_empty());
        });
    }
}
