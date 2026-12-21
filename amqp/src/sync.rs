//! Atomics from `core`, or from loom under `--cfg loom` (the store's
//! free list is model-checked like `stage-lockfree`).

#[cfg(loom)]
pub use loom::sync::atomic::{AtomicU32, AtomicU64, Ordering};

#[cfg(not(loom))]
pub use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
