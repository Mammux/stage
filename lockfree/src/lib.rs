//! Lock-free building blocks for the Stage kernel.
//!
//! * [`mailbox::Mailbox`]: bounded multi-producer, single-consumer queue
//!   (Vyukov style). Any hart may push; only the hart running the actor pops.
//! * [`pool::Pool`]: per-hart free list of mailbox nodes with a remote free
//!   list, so nodes freed on another hart go home instead of draining senders.
//! * [`runq::LocalQueue`]: bounded FIFO run queue with steal-half.
//!
//! All are plain `no_std` Rust with no hardware dependencies, so they are
//! tested on the host (`cargo test-host`) and under loom
//! (`RUSTFLAGS="--cfg loom" cargo test --target host-tuple -p stage-lockfree --release`).
#![cfg_attr(not(any(test, loom)), no_std)]

extern crate alloc;

pub mod mailbox;
pub mod pool;
pub mod runq;
mod sync;

#[cfg(all(test, loom))]
mod protocol_model;
