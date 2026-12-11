//! `chacha20-poly1305@openssh.com`, as OpenSSH's PROTOCOL.chacha20poly1305
//! defines it.
//!
//! Each direction derives 64 bytes of key: K_2, the first 32, encrypts the
//! packet body and keys Poly1305; K_1, the second 32, encrypts only the
//! 4-byte packet length, so the reader can learn how much to wait for
//! before the tag can be checked. The nonce is the packet sequence number
//! as a 64-bit big-endian value, with the original ("djb") ChaCha20 and its
//! 64-bit nonce:
//!
//! - length: ChaCha20(K_1, seq) from block 0;
//! - Poly1305 key: the first 32 bytes of ChaCha20(K_2, seq) block 0;
//! - body: ChaCha20(K_2, seq) from block 1;
//! - tag: Poly1305 over the encrypted length and the encrypted body.

use chacha20::cipher::{KeyIvInit, StreamCipher, StreamCipherSeek};
use chacha20::ChaCha20Legacy;
use poly1305::universal_hash::KeyInit;
use poly1305::Poly1305;
use zeroize::{Zeroize, ZeroizeOnDrop};

pub const TAG_LEN: usize = 16;

/// The keys of one direction.
#[derive(Zeroize, ZeroizeOnDrop)]
pub struct ChachaPoly {
    main: [u8; 32],
    header: [u8; 32],
}

fn stream(key: &[u8; 32], seq: u32) -> ChaCha20Legacy {
    ChaCha20Legacy::new(key.into(), &(seq as u64).to_be_bytes().into())
}

impl ChachaPoly {
    /// From the 64 bytes of key material the key exchange derived.
    pub fn new(key: &[u8; 64]) -> Self {
        let mut c = ChachaPoly { main: [0; 32], header: [0; 32] };
        c.main.copy_from_slice(&key[..32]);
        c.header.copy_from_slice(&key[32..]);
        c
    }

    fn tag(&self, seq: u32, packet: &[u8]) -> [u8; TAG_LEN] {
        let mut poly_key = [0u8; 32];
        stream(&self.main, seq).apply_keystream(&mut poly_key);
        let tag = Poly1305::new(&poly_key.into()).compute_unpadded(packet);
        poly_key.zeroize();
        tag.into()
    }

    /// Encrypt `packet` (the 4-byte length, then padding length, payload
    /// and padding) in place for sequence number `seq`; returns the tag
    /// that follows it on the wire.
    pub fn seal(&self, seq: u32, packet: &mut [u8]) -> [u8; TAG_LEN] {
        let (len, body) = packet.split_at_mut(4);
        stream(&self.header, seq).apply_keystream(len);
        let mut s = stream(&self.main, seq);
        s.seek(64u64);
        s.apply_keystream(body);
        self.tag(seq, packet)
    }

    /// The packet length from the first 4 bytes on the wire.
    pub fn length(&self, seq: u32, mut enc: [u8; 4]) -> u32 {
        stream(&self.header, seq).apply_keystream(&mut enc);
        u32::from_be_bytes(enc)
    }

    /// Check `tag` over `packet` as received (encrypted length and body);
    /// if it is right, decrypt the body in place and return true. On a
    /// wrong tag the packet is left as it was.
    pub fn open(&self, seq: u32, packet: &mut [u8], tag: &[u8]) -> bool {
        if packet.len() < 4 || !crate::ct_eq(&self.tag(seq, packet), tag) {
            return false;
        }
        let mut s = stream(&self.main, seq);
        s.seek(64u64);
        s.apply_keystream(&mut packet[4..]);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chacha20::ChaCha20;

    fn key() -> [u8; 64] {
        core::array::from_fn(|i| i as u8)
    }

    /// The same construction written out from the protocol text with the
    /// IETF ChaCha20 (counter 32 bits, nonce 96 bits): with the top half
    /// of the djb counter zero, nonce 0x00000000 || seq is the same stream.
    #[test]
    fn matches_the_protocol_text() {
        let k = key();
        let seq = 7u32;
        let body = b"\x04hello, stage\x00\x00\x00\x00".to_vec();
        let mut packet = (body.len() as u32).to_be_bytes().to_vec();
        packet.extend_from_slice(&body);

        let mut nonce = [0u8; 12];
        nonce[4..].copy_from_slice(&(seq as u64).to_be_bytes());
        let mut want = packet.clone();
        ChaCha20::new((&k[32..].try_into().unwrap() as &[u8; 32]).into(), &nonce.into()).apply_keystream(&mut want[..4]);
        let mut main = ChaCha20::new((&k[..32].try_into().unwrap() as &[u8; 32]).into(), &nonce.into());
        let mut poly_key = [0u8; 64];
        main.apply_keystream(&mut poly_key);
        main.apply_keystream(&mut want[4..]);
        let want_tag: [u8; 16] = Poly1305::new((&poly_key[..32].try_into().unwrap() as &[u8; 32]).into()).compute_unpadded(&want).into();

        let c = ChachaPoly::new(&k);
        let tag = c.seal(seq, &mut packet);
        assert_eq!(packet, want);
        assert_eq!(tag, want_tag);
    }

    #[test]
    fn round_trip_and_tamper() {
        let c = ChachaPoly::new(&key());
        let plain = b"\x00\x00\x00\x10\x06abcdefghi\x00\x00\x00\x00\x00\x00".to_vec();
        let mut p = plain.clone();
        let tag = c.seal(3, &mut p);
        assert_ne!(p, plain);
        assert_eq!(c.length(3, p[..4].try_into().unwrap()), 16);
        // Wrong sequence number, flipped bit, wrong tag: refused, untouched.
        let mut q = p.clone();
        assert!(!c.open(4, &mut q, &tag));
        q[10] ^= 1;
        assert!(!c.open(3, &mut q, &tag));
        assert_eq!(q[10], p[10] ^ 1);
        let mut q = p.clone();
        assert!(c.open(3, &mut q, &tag));
        assert_eq!(&q[4..], &plain[4..]);
    }
}
