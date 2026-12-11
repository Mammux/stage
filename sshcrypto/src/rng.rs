//! A per-connection random generator: ChaCha20 with fast key erasure,
//! seeded once from the entropy actor (SSH design: each connection actor
//! asks for a 32-byte seed and makes its own randomness after that).
//!
//! Every `fill` runs ChaCha20 for 32 bytes more than asked: the first 32
//! become the next key, so the bytes handed out cannot be recomputed from
//! the generator's state afterwards.

use chacha20::cipher::{KeyIvInit, StreamCipher};
use chacha20::ChaCha20;
use zeroize::Zeroize;

pub struct Rng {
    key: [u8; 32],
}

impl Rng {
    pub fn new(seed: [u8; 32]) -> Rng {
        Rng { key: seed }
    }

    /// Fill `out` with random bytes.
    pub fn fill(&mut self, out: &mut [u8]) {
        let mut c = ChaCha20::new(&self.key.into(), &[0u8; 12].into());
        let mut next = [0u8; 32];
        c.apply_keystream(&mut next);
        out.fill(0);
        c.apply_keystream(out);
        self.key = next;
        next.zeroize();
    }

    pub fn bytes<const N: usize>(&mut self) -> [u8; N] {
        let mut b = [0u8; N];
        self.fill(&mut b);
        b
    }
}

impl Drop for Rng {
    fn drop(&mut self) {
        self.key.zeroize();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn differs_each_time_and_by_seed() {
        let mut a = Rng::new([1; 32]);
        let mut b = Rng::new([2; 32]);
        let (x, y): ([u8; 32], [u8; 32]) = (a.bytes(), a.bytes());
        assert_ne!(x, y);
        assert_ne!(x, b.bytes::<32>());
        // Same seed, same stream.
        assert_eq!(Rng::new([1; 32]).bytes::<32>(), x);
    }
}
