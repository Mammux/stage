//! The link handshake's cryptography (named links, steps 3 and 4).
//!
//! Each Stage instance has an Ed25519 link host key. Two bridges each
//! send a `Hello` with their name, host key and a fresh X25519 public key;
//! both compute the shared secret and a transcript hash `H` over the two
//! `Hello` frames (the connecting side's first) and the secret, then each
//! signs `H` with its host key, behind a context string so the signature
//! can never pass for an SSH exchange-hash signature by the same keeper.
//! From the secret and `H` come two 64-byte keys, one per direction, for
//! `chacha20-poly1305@openssh.com` ([`crate::cipher::ChachaPoly`]).

use crate::sha256;

/// What a link host key signs: this, then the 32-byte transcript hash.
pub const CONTEXT: &[u8] = b"stage link v2 auth\0";

/// The bytes a host key signs for transcript hash `h`.
pub fn to_sign(h: &[u8; 32]) -> [u8; 51] {
    let mut m = [0u8; 51];
    m[..19].copy_from_slice(CONTEXT);
    m[19..].copy_from_slice(h);
    m
}

/// Sign transcript hash `h` with the host key whose seed is `seed`.
pub fn sign(seed: &[u8; 32], h: &[u8; 32]) -> [u8; 64] {
    crate::ed25519::sign(seed, &to_sign(h))
}

/// Is `sig` the host key `public`'s signature of transcript hash `h`?
pub fn verify(public: &[u8], h: &[u8; 32], sig: &[u8]) -> bool {
    crate::ed25519::verify(public, &to_sign(h), sig)
}

/// The transcript hash: the connecting side's `Hello` frame, the
/// accepting side's, and the X25519 shared secret, each length-prefixed.
pub fn transcript(connecting: &[u8], accepting: &[u8], shared: &[u8; 32]) -> [u8; 32] {
    let (a, b) = ((connecting.len() as u32).to_be_bytes(), (accepting.len() as u32).to_be_bytes());
    sha256(&[b"stage link v2", &a, connecting, &b, accepting, shared])
}

/// The two directions' keys from the shared secret and the transcript
/// hash: (connecting to accepting, accepting to connecting).
pub fn keys(shared: &[u8; 32], h: &[u8; 32]) -> ([u8; 64], [u8; 64]) {
    let half = |label: &[u8]| sha256(&[shared, h, label]);
    let mut c2a = [0u8; 64];
    let mut a2c = [0u8; 64];
    c2a[..32].copy_from_slice(&half(b"c2a main"));
    c2a[32..].copy_from_slice(&half(b"c2a length"));
    a2c[..32].copy_from_slice(&half(b"a2c main"));
    a2c[32..].copy_from_slice(&half(b"a2c length"));
    (c2a, a2c)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cipher::{ChachaPoly, TAG_LEN};
    use crate::kex::x25519;

    #[test]
    fn handshake_agrees_and_authenticates() {
        let (sa, sb) = ([1u8; 32], [2u8; 32]);
        let (pa, _) = x25519(sa, &[9; 32]).unwrap();
        let (pb, _) = x25519(sb, &[9; 32]).unwrap();
        let (_, ka) = x25519(sa, &pb).unwrap();
        let (_, kb) = x25519(sb, &pa).unwrap();
        assert_eq!(ka, kb);
        let (ha, hb) = (transcript(b"hello a", b"hello b", &ka), transcript(b"hello a", b"hello b", &kb));
        assert_eq!(ha, hb);
        // Another order, another hash.
        assert_ne!(transcript(b"hello b", b"hello a", &ka), ha);
        let host = [7u8; 32];
        let public = crate::ed25519::public(&host);
        let sig = sign(&host, &ha);
        assert!(verify(&public, &ha, &sig));
        let mut other = ha;
        other[0] ^= 1;
        assert!(!verify(&public, &other, &sig));
        // Not a plain signature of the hash (what the SSH keeper signs).
        assert!(!crate::ed25519::verify(&public, &ha, &sig));
        // Keys differ by direction; a frame sealed one way opens the same
        // way only.
        let (c2a, a2c) = keys(&ka, &ha);
        assert_ne!(c2a, a2c);
        let mut frame = *b"\x05\0\0\0\x07abcd";
        let plain = frame;
        let tag = ChachaPoly::new(&c2a).seal(0, &mut frame);
        assert_ne!(frame, plain);
        let mut wrong = frame;
        assert!(!ChachaPoly::new(&a2c).open(0, &mut wrong, &tag));
        assert!(!ChachaPoly::new(&c2a).open(1, &mut wrong, &tag));
        let c = ChachaPoly::new(&c2a);
        assert_eq!(c.length(0, frame[..4].try_into().unwrap()), u32::from_be_bytes(plain[..4].try_into().unwrap()));
        assert!(c.open(0, &mut frame, &tag));
        assert_eq!(&frame[4..], &plain[4..]);
        assert_eq!(TAG_LEN, 16);
    }
}
