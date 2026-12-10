//! Bounded MPSC mailbox (Dmitry Vyukov's non-intrusive MPSC queue) whose
//! nodes come from per-hart [`Pool`]s.
//!
//! Producers swap themselves onto `head` and then link the previous node to
//! the new one. The single consumer follows `next` pointers from `tail`, which
//! always points at a stub node whose value has already been taken. Each pop
//! releases the old stub to its home pool.
//!
//! A push is visible to the consumer once [`Mailbox::push`] returns. The
//! kernel's Idle/Queued/Running protocol relies on that: a sender only tries to
//! queue the actor after its push has completed.

use alloc::boxed::Box;
use core::ptr;
use core::sync::atomic::Ordering::*;

use crate::pool::{self, Pool, HEAP};
use crate::sync::{AtomicPtr, AtomicUsize, UnsafeCell};

pub struct Node<T> {
    pub(crate) next: AtomicPtr<Node<T>>,
    pub(crate) value: UnsafeCell<Option<T>>,
    /// Index of the pool this node returns to, or [`HEAP`].
    pub(crate) home: u32,
}

impl<T> Node<T> {
    pub(crate) fn alloc(value: Option<T>, home: u32) -> *mut Node<T> {
        Box::into_raw(Box::new(Node { next: AtomicPtr::new(ptr::null_mut()), value: UnsafeCell::new(value), home }))
    }

    /// Like `alloc`, but hands the value back instead of failing the whole
    /// system when the heap is exhausted. Freed like any node (`Box`).
    pub(crate) fn try_alloc(value: Option<T>, home: u32) -> Result<*mut Node<T>, Option<T>> {
        let layout = core::alloc::Layout::new::<Node<T>>();
        // SAFETY: a Node is never zero-sized.
        let p = unsafe { alloc::alloc::alloc(layout) } as *mut Node<T>;
        if p.is_null() {
            return Err(value);
        }
        // SAFETY: fresh memory of the right layout; Box::from_raw frees it.
        unsafe { p.write(Node { next: AtomicPtr::new(ptr::null_mut()), value: UnsafeCell::new(value), home }) };
        Ok(p)
    }

    /// Replace the value of a reserved node (one from [`Pool::alloc`] that
    /// is in no queue), returning the old one. A reply capability fills its
    /// reserved node with the actual reply this way.
    ///
    /// # Safety
    /// The caller must own `node` exclusively.
    pub unsafe fn replace(node: *mut Node<T>, value: T) -> Option<T> {
        (*node).value.with_mut(|v| (*v).replace(value))
    }

    /// Mutable access to a reserved node's value.
    ///
    /// # Safety
    /// As for [`Node::replace`].
    pub unsafe fn with_value<R>(node: *mut Node<T>, f: impl FnOnce(&mut Option<T>) -> R) -> R {
        (*node).value.with_mut(|v| f(&mut *v))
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
        let stub = Node::alloc(None, HEAP);
        Mailbox { head: AtomicPtr::new(stub), tail: AtomicPtr::new(stub), len: AtomicUsize::new(0), capacity }
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Number of messages pushed (or being pushed) and not yet popped.
    pub fn len(&self) -> usize {
        self.len.load(SeqCst)
    }

    /// Enqueue a value, taking the node from `pool`. Safe to call from any
    /// number of harts at once, each with its own pool.
    ///
    /// # Safety
    /// `pool` must be owned by the calling hart.
    pub unsafe fn push(&self, value: T, pool: &Pool<T>) -> Result<(), Full<T>> {
        // Reserve space first so the bound holds under concurrent pushes.
        let mut n = self.len.load(Relaxed);
        loop {
            if n >= self.capacity {
                return Err(Full(value));
            }
            match self.len.compare_exchange_weak(n, n + 1, SeqCst, Relaxed) {
                Ok(_) => break,
                Err(cur) => n = cur,
            }
        }
        let node = match pool.try_alloc(value) {
            Ok(n) => n,
            Err(value) => {
                // Out of kernel memory: as good as full.
                self.len.fetch_sub(1, SeqCst);
                return Err(Full(value));
            }
        };
        let prev = self.head.swap(node, AcqRel);
        // `prev` stays alive until the consumer has moved past it, which it
        // cannot do before this link is published.
        (*prev).next.store(node, SeqCst);
        Ok(())
    }

    /// Enqueue a node reserved earlier with [`Pool::alloc`], ignoring the
    /// bound. Used for kernel-originated messages (timeouts, replies,
    /// notices) whose envelope was set aside when the request was made, so
    /// delivering them can neither allocate nor fail.
    ///
    /// # Safety
    /// `node` must come from `Pool::alloc` and not be in any queue.
    pub unsafe fn push_reserved(&self, node: *mut Node<T>) {
        self.len.fetch_add(1, SeqCst);
        let prev = self.head.swap(node, AcqRel);
        (*prev).next.store(node, SeqCst);
    }

    /// Dequeue the oldest value, releasing the old stub node to its pool.
    ///
    /// # Safety
    /// Only one thread may call `pop` (or `is_empty`) at a time: the caller
    /// must be the mailbox's single consumer, and `me` its own pool index.
    pub unsafe fn pop(&self, pools: &[Pool<T>], me: usize) -> Option<T> {
        let tail = self.tail.load(Relaxed);
        let next = (*tail).next.load(SeqCst);
        if next.is_null() {
            return None;
        }
        // `next` becomes the new stub; take its value and free the old stub.
        let value = (*next).value.with_mut(|v| (*v).take());
        self.tail.store(next, Relaxed);
        (*tail).next.store(ptr::null_mut(), Relaxed);
        pool::release(tail, pools, me);
        self.len.fetch_sub(1, SeqCst);
        value
    }

    /// True if no completed push is waiting. Consumer side only, like `pop`.
    pub unsafe fn is_empty(&self) -> bool {
        let tail = self.tail.load(Relaxed);
        (*tail).next.load(SeqCst).is_null()
    }
}

impl<T> Drop for Mailbox<T> {
    fn drop(&mut self) {
        // Nodes are individually boxed, so they can go straight to the heap.
        let mut n = self.tail.load(Relaxed);
        while !n.is_null() {
            let next = unsafe { (*n).next.load(Relaxed) };
            drop(unsafe { Box::from_raw(n) });
            n = next;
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
        let pools = [Pool::new(0)];
        let mb = Mailbox::new(8);
        unsafe {
            assert!(mb.is_empty());
            for i in 0..5 {
                mb.push(i, &pools[0]).unwrap();
            }
            assert_eq!(mb.len(), 5);
            for i in 0..5 {
                assert_eq!(mb.pop(&pools, 0), Some(i));
            }
            assert_eq!(mb.pop(&pools, 0), None);
            assert!(mb.is_empty());
        }
    }

    #[test]
    fn bounded() {
        let pools = [Pool::new(0)];
        let mb = Mailbox::new(2);
        unsafe {
            mb.push(1, &pools[0]).unwrap();
            mb.push(2, &pools[0]).unwrap();
            assert_eq!(mb.push(3, &pools[0]), Err(Full(3)));
            mb.pop(&pools, 0);
            mb.push(3, &pools[0]).unwrap();
        }
    }

    #[test]
    fn reserved_push_ignores_bound() {
        let pools = [Pool::new(0)];
        let mb = Mailbox::new(1);
        unsafe {
            mb.push(1, &pools[0]).unwrap();
            let n = pools[0].alloc(2);
            mb.push_reserved(n);
            assert_eq!(mb.len(), 2);
            assert_eq!(mb.pop(&pools, 0), Some(1));
            assert_eq!(mb.pop(&pools, 0), Some(2));
        }
    }

    #[test]
    fn drops_pending_values() {
        let v = Arc::new(());
        {
            let pools = [Pool::new(0)];
            let mb = Mailbox::new(4);
            unsafe {
                mb.push(v.clone(), &pools[0]).unwrap();
                mb.push(v.clone(), &pools[0]).unwrap();
            }
        }
        assert_eq!(Arc::strong_count(&v), 1);
    }

    #[test]
    fn many_producers_fifo_per_producer() {
        const P: usize = 4;
        const N: u64 = 20_000;
        let pools: Arc<Vec<Pool<(usize, u64)>>> = Arc::new((0..=P as u32).map(Pool::new).collect());
        let mb = Arc::new(Mailbox::new(usize::MAX));
        let handles: Vec<_> = (0..P)
            .map(|p| {
                let (mb, pools) = (mb.clone(), pools.clone());
                thread::spawn(move || {
                    for i in 0..N {
                        unsafe { mb.push((p, i), &pools[p]).unwrap() };
                    }
                })
            })
            .collect();
        let mut next = [0u64; P];
        let mut got = 0;
        while got < P as u64 * N {
            if let Some((p, i)) = unsafe { mb.pop(&pools, P) } {
                assert_eq!(next[p], i, "per-sender FIFO violated");
                next[p] += 1;
                got += 1;
            }
        }
        for h in handles {
            h.join().unwrap();
        }
        assert!(unsafe { mb.is_empty() });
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
            let pools = Arc::new([Pool::new(0), Pool::new(1), Pool::new(2)]);
            let mb = Arc::new(Mailbox::new(4));
            let ps: Vec<_> = (0..2)
                .map(|p| {
                    let (mb, pools) = (mb.clone(), pools.clone());
                    thread::spawn(move || unsafe { mb.push(p, &pools[p]).unwrap() })
                })
                .collect();
            let mut seen = 0;
            let mut sum = 0;
            while seen < 2 {
                if let Some(v) = unsafe { mb.pop(&*pools, 2) } {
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
            assert!(unsafe { mb.is_empty() });
        });
    }
}
