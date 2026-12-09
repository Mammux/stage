//! Lock-free building blocks for the Stage kernel.
//!
//! * [`mailbox::Mailbox`]: bounded multi-producer, single-consumer queue
//!   (Vyukov style). Any hart may push; only the hart running the actor pops.
//! * [`deque::Deque`]: fixed-capacity Chase–Lev work-stealing deque used as a
//!   per-hart run queue.
//!
//! Both are plain `no_std` Rust with no hardware dependencies, so they are
//! tested on the host (`cargo test-host`) and under loom
//! (`RUSTFLAGS="--cfg loom" cargo test --target host-tuple -p stage-lockfree --release`).
#![cfg_attr(not(any(test, loom)), no_std)]

extern crate alloc;

pub mod deque;
pub mod mailbox;
mod sync;
