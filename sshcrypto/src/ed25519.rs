//! `ssh-ed25519`: the host key signs the exchange hash, and users prove
//! who they are with their keys (RFC 8709, signatures per RFC 8032).

use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};

/// The public key of the private key whose seed is `seed`.
pub fn public(seed: &[u8; 32]) -> [u8; 32] {
    SigningKey::from_bytes(seed).verifying_key().to_bytes()
}

/// Sign `msg` with the private key whose seed is `seed`.
pub fn sign(seed: &[u8; 32], msg: &[u8]) -> [u8; 64] {
    SigningKey::from_bytes(seed).sign(msg).to_bytes()
}

/// Is `sig` a valid signature of `msg` by `public`? Strict: rejects
/// non-canonical encodings and small-order keys.
pub fn verify(public: &[u8], msg: &[u8], sig: &[u8]) -> bool {
    let (Ok(p), Ok(s)) = (<[u8; 32]>::try_from(public), <[u8; 64]>::try_from(sig)) else { return false };
    let Ok(k) = VerifyingKey::from_bytes(&p) else { return false };
    k.verify_strict(msg, &Signature::from_bytes(&s)).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
    }

    /// RFC 8032 section 7.1, tests 1 and 2.
    #[test]
    fn rfc8032() {
        let cases = [
            (
                "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60",
                "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a",
                "",
                "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e065224901555fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b",
            ),
            (
                "4ccd089b28ff96da9db6c346ec114e0f5b8a319f35aba624da8cf6ed4fb8a6fb",
                "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c",
                "72",
                "92a009a9f0d4cab8720e820b5f642540a2b27b5416503f8fb3762223ebdb69da085ac1e43e15996e458f3613d0f11d8c387b2eaeb4302aeeb00d291612bb0c00",
            ),
        ];
        for (seed, public_hex, msg, sig) in cases {
            let seed: [u8; 32] = hex(seed).try_into().unwrap();
            assert_eq!(public(&seed).to_vec(), hex(public_hex));
            assert_eq!(sign(&seed, &hex(msg)).to_vec(), hex(sig));
            assert!(verify(&hex(public_hex), &hex(msg), &hex(sig)));
            let mut bad = hex(sig);
            bad[0] ^= 1;
            assert!(!verify(&hex(public_hex), &hex(msg), &bad));
        }
    }
}
