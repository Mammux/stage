//! AMQP 0-9-1 for Stage's broker, `amqpd`, as plain `no_std` Rust with no
//! Stage dependency, so that it is tested on the host.
//!
//! * [`wire`]: frames, field tables, and the methods `amqpd` speaks, both
//!   ways (the host test client in `xtask` uses the same code).
//! * [`topic`]: topic exchange matching.
//! * [`store`]: the message store, chunks in shared memory named by
//!   handles.
//! * [`broker`]: exchanges, queues, bindings, consumers and their credit,
//!   as one serial state machine (the broker actor's).
#![cfg_attr(not(test), no_std)]

pub mod broker;
pub mod snapshot;
pub mod store;
mod sync;
pub mod topic;
pub mod wire;
