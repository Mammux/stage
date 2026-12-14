//! The cryptography of Stage's SSH server (SSH design, step 5), in one
//! `no_std` crate that the guest links and the host tests.
//!
//! One algorithm per slot, as the design picks them:
//!
//! - key exchange: `mlkem768x25519-sha256` ([`kex::hybrid`]) and
//!   `curve25519-sha256` ([`kex::x25519`]), server side;
//! - host key and user keys: `ssh-ed25519` ([`ed25519`]);
//! - packets: `chacha20-poly1305@openssh.com` ([`cipher::ChachaPoly`]);
//! - hashes: SHA-256 for the exchange hash and key derivation ([`sha256`]).
//!
//! The crates underneath are RustCrypto's and dalek's, pinned to exact
//! versions in Cargo.toml. Randomness comes from the caller: nothing here
//! draws any, so the guest feeds it bytes from its entropy actor and the
//! tests feed fixed ones.
#![cfg_attr(not(test), no_std)]

pub mod cipher;
pub mod ed25519;
pub mod kex;
pub mod link;
pub mod rng;

pub use sha2;

use sha2::{Digest, Sha256};

/// SHA-256 of the concatenation of `parts`.
pub fn sha256(parts: &[&[u8]]) -> [u8; 32] {
    let mut h = Sha256::new();
    for p in parts {
        h.update(p);
    }
    h.finalize().into()
}

/// Constant-time equality of two byte strings (of public lengths).
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    use subtle::ConstantTimeEq;
    a.len() == b.len() && bool::from(a.ct_eq(b))
}
