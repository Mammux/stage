//! AMQP 0-9-1 for Stage's broker, `amqpd`, as plain `no_std` Rust with no
//! Stage dependency, so that it is tested on the host.
//!
//! * [`wire`]: frames, field tables, and the methods `amqpd` speaks, both
//!   ways (the host test client in `xtask` uses the same code).
//! * [`topic`]: topic exchange matching.
#![cfg_attr(not(test), no_std)]

pub mod topic;
pub mod wire;
