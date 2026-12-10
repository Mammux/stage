//! Per-hart node pools with remote free lists.
//!
//! A node is allocated from the pool of the hart that sends and freed by the
//! hart that delivers, which is often another hart. Each pool therefore has
//! a local free list, touched only by its owner, and a remote free list: a
//! lock-free stack that any hart pushes onto. When the local list runs dry
//! the owner takes the whole remote list in one swap. Because the remote
//! list is only ever emptied whole, never popped one node at a time, the
//! stack has no ABA problem.

use alloc::boxed::Box;
use core::ptr;
use core::sync::atomic::Ordering::*;

use crate::mailbox::Node;
use crate::sync::{AtomicPtr, AtomicUsize, UnsafeCell};

/// `home` value for nodes that belong to no pool (freed straight to the heap).
pub const HEAP: u32 = u32::MAX;

pub struct Pool<T> {
    id: u32,
    local: UnsafeCell<*mut Node<T>>,
    remote: AtomicPtr<Node<T>>,
    /// Nodes ever allocated from the heap by this pool (for tests and stats).
    created: AtomicUsize,
}

unsafe impl<T: Send> Send for Pool<T> {}
unsafe impl<T: Send> Sync for Pool<T> {}

impl<T> Pool<T> {
    pub fn new(id: u32) -> Self {
        assert_ne!(id, HEAP);
        Pool { id, local: UnsafeCell::new(ptr::null_mut()), remote: AtomicPtr::new(ptr::null_mut()), created: AtomicUsize::new(0) }
    }

    pub fn id(&self) -> u32 {
        self.id
    }

    pub fn created(&self) -> usize {
        self.created.load(Relaxed)
    }

    /// Take a node holding `value`.
    ///
    /// # Safety
    /// Only the pool's owner may call this.
    pub unsafe fn alloc(&self, value: T) -> *mut Node<T> {
        let mut n = self.local.with_mut(|l| *l);
        if n.is_null() {
            n = self.remote.swap(ptr::null_mut(), Acquire);
        }
        if n.is_null() {
            self.created.fetch_add(1, Relaxed);
            return Node::alloc(Some(value), self.id);
        }
        let rest = (*n).next.load(Relaxed);
        self.local.with_mut(|l| *l = rest);
        (*n).next.store(ptr::null_mut(), Relaxed);
        (*n).value.with_mut(|v| *v = Some(value));
        n
    }

    /// Like `alloc`, but gives the value back if a new node is needed and
    /// the heap has no room for it.
    ///
    /// # Safety
    /// Only the pool's owner may call this.
    pub unsafe fn try_alloc(&self, value: T) -> Result<*mut Node<T>, T> {
        let mut n = self.local.with_mut(|l| *l);
        if n.is_null() {
            n = self.remote.swap(ptr::null_mut(), Acquire);
        }
        if n.is_null() {
            return match Node::try_alloc(Some(value), self.id) {
                Ok(n) => {
                    self.created.fetch_add(1, Relaxed);
                    Ok(n)
                }
                Err(v) => Err(v.unwrap()),
            };
        }
        let rest = (*n).next.load(Relaxed);
        self.local.with_mut(|l| *l = rest);
        (*n).next.store(ptr::null_mut(), Relaxed);
        (*n).value.with_mut(|v| *v = Some(value));
        Ok(n)
    }

    /// # Safety
    /// Only the owner may call this; `n` must be an unused node of this pool.
    pub unsafe fn free_local(&self, n: *mut Node<T>) {
        let head = self.local.with_mut(|l| *l);
        (*n).next.store(head, Relaxed);
        self.local.with_mut(|l| *l = n);
    }

    /// Any hart. `n` must be an unused node of this pool.
    pub fn free_remote(&self, n: *mut Node<T>) {
        let mut head = self.remote.load(Relaxed);
        loop {
            unsafe { (*n).next.store(head, Relaxed) };
            match self.remote.compare_exchange_weak(head, n, Release, Relaxed) {
                Ok(_) => return,
                Err(cur) => head = cur,
            }
        }
    }
}

/// Return an unused node to where it came from.
///
/// # Safety
/// `me` must be the index of the calling hart's pool in `pools`, and `n`
/// must not be referenced anywhere else.
pub unsafe fn release<T>(n: *mut Node<T>, pools: &[Pool<T>], me: usize) {
    match (*n).home {
        HEAP => drop(Box::from_raw(n)),
        h if h as usize == me => pools[me].free_local(n),
        h => pools[h as usize].free_remote(n),
    }
}

/// Drop the value in a reserved node that will not be delivered, and
/// return the node to its pool.
///
/// # Safety
/// As for [`release`]; `n` must come from [`Pool::alloc`] and not be queued.
pub unsafe fn discard<T>(n: *mut Node<T>, pools: &[Pool<T>], me: usize) {
    (*n).value.with_mut(|v| drop((*v).take()));
    release(n, pools, me);
}

fn free_list<T>(mut n: *mut Node<T>) {
    while !n.is_null() {
        let next = unsafe { (*n).next.load(Relaxed) };
        drop(unsafe { Box::from_raw(n) });
        n = next;
    }
}

impl<T> Drop for Pool<T> {
    fn drop(&mut self) {
        free_list(self.local.with_mut(|l| unsafe { *l }));
        free_list(self.remote.swap(ptr::null_mut(), Acquire));
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;
    use crate::mailbox::Mailbox;
    use std::sync::Arc;
    use std::thread;

    #[test]
    fn nodes_are_reused_locally() {
        let pools = [Pool::new(0)];
        let mb = Mailbox::new(16);
        for round in 0..100 {
            for i in 0..8 {
                unsafe { mb.push(round * 8 + i, &pools[0]).unwrap() };
            }
            for i in 0..8 {
                assert_eq!(unsafe { mb.pop(&pools, 0) }, Some(round * 8 + i));
            }
        }
        // 8 in flight at most, plus the stub that rotates through.
        assert!(pools[0].created() <= 9, "created {}", pools[0].created());
    }

    #[test]
    fn remote_frees_go_home() {
        // Hart 0 sends, hart 1 delivers: nodes must flow back to pool 0.
        const N: u64 = 50_000;
        let pools = Arc::new([Pool::<u64>::new(0), Pool::new(1)]);
        let mb = Arc::new(Mailbox::new(64));
        let consumer = {
            let (pools, mb) = (pools.clone(), mb.clone());
            thread::spawn(move || {
                let mut expect = 0;
                while expect < N {
                    if let Some(v) = unsafe { mb.pop(&*pools, 1) } {
                        assert_eq!(v, expect);
                        expect += 1;
                    }
                }
            })
        };
        let mut i = 0;
        while i < N {
            if unsafe { mb.push(i, &pools[0]) }.is_ok() {
                i += 1;
            }
        }
        consumer.join().unwrap();
        // Bounded by the mailbox capacity, not by N.
        assert!(pools[0].created() < 1000, "pool 0 created {} nodes", pools[0].created());
        assert_eq!(pools[1].created(), 0);
    }
}

#[cfg(all(test, loom))]
mod loom_tests {
    use super::*;
    use loom::sync::Arc;
    use loom::thread;

    #[test]
    fn remote_free_races_owner_alloc() {
        loom::model(|| {
            let pool = Arc::new(Pool::<u32>::new(0));
            let a = unsafe { pool.alloc(1) };
            let b = unsafe { pool.alloc(2) };
            unsafe {
                (*a).value.with_mut(|v| *v = None);
                (*b).value.with_mut(|v| *v = None);
            }
            let (pa, pb) = (a as usize, b as usize);
            let t = {
                let pool = pool.clone();
                thread::spawn(move || {
                    pool.free_remote(pa as *mut Node<u32>);
                    pool.free_remote(pb as *mut Node<u32>);
                })
            };
            // The owner allocates while the remote frees happen.
            let c = unsafe { pool.alloc(3) };
            t.join().unwrap();
            let d = unsafe { pool.alloc(4) };
            let e = unsafe { pool.alloc(5) };
            // No node handed out twice.
            assert!(c != d && d != e && c != e);
            for n in [c, d, e] {
                unsafe { pool.free_local(n) };
            }
        });
    }
}
