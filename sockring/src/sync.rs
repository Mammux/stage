//! Switches between core atomics and loom's model-checked versions.

#[cfg(loom)]
pub(crate) use loom::sync::atomic::{fence, AtomicU32};

#[cfg(not(loom))]
pub(crate) use core::sync::atomic::{fence, AtomicU32};
