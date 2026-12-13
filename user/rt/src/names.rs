//! Capabilities by name (design review 2, change J), instead of slot
//! numbers that depend on the order in which grants arrived.
//!
//! A `#grant(name0, name1)` message carries up to two capabilities; data
//! words 0 and 1 name them (names are `tag!` values, 0 for an empty slot).
//! [`Names::grant`] keeps each one under its name; [`Names::get`] finds it.

use abi::{CapSlot, Delivery, NO_CAP};
use protocols::grant::Request;

pub struct Names<const N: usize> {
    entries: [(u64, CapSlot); N],
}

impl<const N: usize> Names<N> {
    #[allow(clippy::new_without_default)]
    pub const fn new() -> Self {
        Names { entries: [(0, NO_CAP); N] }
    }

    /// Keep the capabilities of a `#grant` under their names. False if `d`
    /// is not a `#grant`.
    pub fn grant(&mut self, d: &Delivery) -> bool {
        let Ok(Some(Request::Grant { name0, name1, cap0, cap1 })) = Request::decode(d, &[]) else {
            return false;
        };
        for (name, cap) in [(name0, cap0), (name1, cap1)] {
            if name == 0 || cap == NO_CAP {
                continue;
            }
            if let Ok(slot) = crate::keep(cap) {
                self.put(name, slot);
            }
        }
        true
    }

    /// Store `slot` under `name`, replacing an older entry of that name.
    pub fn put(&mut self, name: u64, slot: CapSlot) {
        if let Some(e) = self.entries.iter_mut().find(|e| e.0 == name || e.0 == 0) {
            *e = (name, slot);
        }
    }

    /// The capability kept under `name`, or `NO_CAP`.
    pub fn get(&self, name: u64) -> CapSlot {
        self.entries.iter().find(|e| e.0 == name).map_or(NO_CAP, |e| e.1)
    }

    /// True if a capability is kept under `name`.
    pub fn has(&self, name: u64) -> bool {
        self.get(name) != NO_CAP
    }
}

/// Send `to` a `#grant` naming up to two capabilities (`(name, slot)`).
pub fn grant(to: CapSlot, caps: [(u64, CapSlot); 2]) -> Result<u64, abi::Error> {
    let [(name0, cap0), (name1, cap1)] = caps;
    crate::send(to, NO_CAP, &Request::Grant { name0, name1, cap0, cap1 }.encode().message)
}
