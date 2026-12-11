//! Server side of the two key exchanges.
//!
//! `curve25519-sha256` (RFC 8731): the client sends its X25519 public key
//! Q_C, the server answers with Q_S, and the shared secret K is X25519 of
//! the two, encoded as an mpint in the exchange hash.
//!
//! `mlkem768x25519-sha256` (draft-ietf-sshm-mlkem-hybrid-kex, OpenSSH's
//! default since 10.0): the client sends C_INIT = its ML-KEM-768
//! encapsulation key (1,184 bytes) followed by its X25519 public key; the
//! server answers S_REPLY = the ML-KEM ciphertext (1,088 bytes) followed by
//! its X25519 public key; K = SHA-256(K_PQ || K_CL), encoded as a string.

use ml_kem::array::Array;
use ml_kem::{EncapsulationKey768, Key};
use x25519_dalek::{PublicKey, StaticSecret};
use zeroize::Zeroize;

pub const X25519_LEN: usize = 32;
pub const MLKEM768_EK_LEN: usize = 1184;
pub const MLKEM768_CT_LEN: usize = 1088;
pub const HYBRID_INIT_LEN: usize = MLKEM768_EK_LEN + X25519_LEN;
pub const HYBRID_REPLY_LEN: usize = MLKEM768_CT_LEN + X25519_LEN;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KexError {
    /// The client's value has the wrong length.
    BadLength,
    /// The ML-KEM encapsulation key does not decode.
    BadKey,
    /// X25519 gave the all-zero value (a low-order point): RFC 8731 says
    /// to abort.
    LowOrder,
}

/// X25519 with our secret `secret` and the client's public key `peer`:
/// our public key and the shared secret.
pub fn x25519(secret: [u8; 32], peer: &[u8]) -> Result<([u8; 32], [u8; 32]), KexError> {
    let peer: [u8; 32] = peer.try_into().map_err(|_| KexError::BadLength)?;
    let s = StaticSecret::from(secret);
    let ours = PublicKey::from(&s).to_bytes();
    let mut shared = s.diffie_hellman(&PublicKey::from(peer)).to_bytes();
    if shared == [0; 32] {
        return Err(KexError::LowOrder);
    }
    let out = (ours, shared);
    shared.zeroize();
    Ok(out)
}

/// The hybrid exchange: `init` is the client's C_INIT, `m` 32 random bytes
/// for ML-KEM encapsulation and `secret` 32 random bytes for X25519.
/// Returns S_REPLY and K.
pub fn hybrid(init: &[u8], m: [u8; 32], secret: [u8; 32]) -> Result<([u8; HYBRID_REPLY_LEN], [u8; 32]), KexError> {
    if init.len() != HYBRID_INIT_LEN {
        return Err(KexError::BadLength);
    }
    let (ek, q_c) = init.split_at(MLKEM768_EK_LEN);
    let ek = <&Key<EncapsulationKey768>>::try_from(ek).map_err(|_| KexError::BadLength)?;
    let ek = EncapsulationKey768::new(ek).map_err(|_| KexError::BadKey)?;
    let (ct, mut k_pq) = ek.encapsulate_deterministic(&Array::from(m));
    let (q_s, mut k_cl) = x25519(secret, q_c)?;
    let k = crate::sha256(&[k_pq.as_slice(), &k_cl]);
    k_pq.zeroize();
    k_cl.zeroize();
    let mut reply = [0u8; HYBRID_REPLY_LEN];
    reply[..MLKEM768_CT_LEN].copy_from_slice(ct.as_slice());
    reply[MLKEM768_CT_LEN..].copy_from_slice(&q_s);
    Ok((reply, k))
}

/// The client side, for tests and the in-guest benchmark: the server
/// never needs it.
pub mod client {
    use super::*;
    use ml_kem::{Decapsulate, DecapsulationKey768, KeyExport, Seed};

    /// The ML-KEM-768 encapsulation key of the key pair made from `seed`.
    pub fn encapsulation_key(seed: &[u8; 64]) -> [u8; MLKEM768_EK_LEN] {
        let dk = DecapsulationKey768::from_seed(Seed::from(*seed));
        let mut ek = [0u8; MLKEM768_EK_LEN];
        ek.copy_from_slice(dk.encapsulation_key().to_bytes().as_slice());
        ek
    }

    pub fn x25519_public(secret: &[u8; 32]) -> [u8; 32] {
        PublicKey::from(&StaticSecret::from(*secret)).to_bytes()
    }

    /// K from the server's S_REPLY, for the key pair made from `seed` and
    /// the X25519 secret `secret`.
    pub fn hybrid_k(seed: &[u8; 64], secret: [u8; 32], reply: &[u8]) -> Result<[u8; 32], KexError> {
        if reply.len() != HYBRID_REPLY_LEN {
            return Err(KexError::BadLength);
        }
        let dk = DecapsulationKey768::from_seed(Seed::from(*seed));
        let ct = <&ml_kem::Ciphertext<ml_kem::MlKem768>>::try_from(&reply[..MLKEM768_CT_LEN]).map_err(|_| KexError::BadLength)?;
        let k_pq = dk.decapsulate(ct);
        let (_, k_cl) = x25519(secret, &reply[MLKEM768_CT_LEN..])?;
        Ok(crate::sha256(&[k_pq.as_slice(), &k_cl]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ml_kem::{Decapsulate, DecapsulationKey768, KeyExport, Seed};

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
    }

    /// RFC 7748 section 6.1: Alice and Bob.
    #[test]
    fn x25519_rfc7748() {
        let a: [u8; 32] = hex("77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a").try_into().unwrap();
        let b_pub = hex("de9edb7d7b7dc1b4d35b61c2ece435373f8343c85b78674dadfc7e146f882b4f");
        let (a_pub, k) = x25519(a, &b_pub).unwrap();
        assert_eq!(a_pub.to_vec(), hex("8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a"));
        assert_eq!(k.to_vec(), hex("4a5d9d5ba4ce2de1728e3bf480350f25e07e21c947d19e3376f09b3c1e161742"));
    }

    #[test]
    fn x25519_rejects_low_order_and_bad_length() {
        assert_eq!(x25519([7; 32], &[0; 32]), Err(KexError::LowOrder));
        assert_eq!(x25519([7; 32], &[1; 31]), Err(KexError::BadLength));
    }

    /// A client made with the same crates gets the same K back.
    #[test]
    fn hybrid_round_trip() {
        let dk = DecapsulationKey768::from_seed(Seed::from([3u8; 64]));
        let c_secret = [5u8; 32];
        let q_c = PublicKey::from(&StaticSecret::from(c_secret)).to_bytes();
        let mut init = dk.encapsulation_key().to_bytes().to_vec();
        init.extend_from_slice(&q_c);
        let (reply, k) = hybrid(&init, [9; 32], [11; 32]).unwrap();

        let ct = <&ml_kem::Ciphertext<ml_kem::MlKem768>>::try_from(&reply[..MLKEM768_CT_LEN]).unwrap();
        let k_pq = dk.decapsulate(ct);
        let (_, k_cl) = x25519(c_secret, &reply[MLKEM768_CT_LEN..]).unwrap();
        assert_eq!(k, crate::sha256(&[k_pq.as_slice(), &k_cl]));
        // The client module gets the same.
        assert_eq!(client::hybrid_k(&[3; 64], c_secret, &reply), Ok(k));
        assert_eq!(client::encapsulation_key(&[3; 64]).to_vec(), dk.encapsulation_key().to_bytes().to_vec());
        // Different randomness, different K.
        let (_, k2) = hybrid(&init, [10; 32], [11; 32]).unwrap();
        assert_ne!(k, k2);
    }

    #[test]
    fn hybrid_rejects_bad_input() {
        assert_eq!(hybrid(&[0; 10], [0; 32], [1; 32]).unwrap_err(), KexError::BadLength);
    }
}
