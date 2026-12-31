//! The disk's `peers` file: pinned link instances and what each may do.
//!
//! A `ca HEX` line gives the Ed25519 public key of the CA that signs the
//! peer certificates. A peer line is `NAME HEX` (the Ed25519 public key),
//! optionally followed by `sig=HEX` (the CA's 64-byte certificate over the
//! name and key) and policy tokens separated by whitespace:
//!
//! * `run` or `no-run` (also `norun`): whether the peer may run programs
//!   here. Without a token it may (old files keep their meaning).
//! * `cpu_ms=N`, `pages=N`, `kmem=N`: the budgets of a program a peer
//!   runs here, in milliseconds of CPU, 4 KiB pages and bytes of kernel
//!   memory. Omitted values use the defaults in [`PeerPolicy::new`].
//!
//! Lines starting with `#` and blank lines are skipped. Old peer lines
//! without `sig=` stay parseable as exact-key pins.

use crate::bridge::TRUST_ENTRY;

/// Default CPU budget of a peer's program: 10 s.
pub const DEFAULT_CPU_MS: u64 = 10_000;
/// Default page budget of a peer's program: 4 MiB.
pub const DEFAULT_PAGES: u64 = 1024;
/// Default kernel-memory quota of a peer's program: 256 KiB.
pub const DEFAULT_KMEM: u64 = 256 << 10;

/// What one trusted peer may do here, and the budgets of its programs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PeerPolicy {
    /// May the peer run programs here through the runner capability?
    pub run: bool,
    pub cpu_ms: u64,
    pub pages: u64,
    pub kmem: u64,
}

impl PeerPolicy {
    pub const fn new() -> Self {
        PeerPolicy { run: true, cpu_ms: DEFAULT_CPU_MS, pages: DEFAULT_PAGES, kmem: DEFAULT_KMEM }
    }
}

/// One parsed `peers` line: the entry for the bridge's trust table and the
/// runner policy root keeps for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Peer {
    pub trust: [u8; TRUST_ENTRY],
    /// The CA's certificate for this name and key; zero for a legacy pin.
    pub cert: [u8; 64],
    pub policy: PeerPolicy,
}

fn hex(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

fn hex_key(s: &[u8]) -> Option<[u8; 32]> {
    if s.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, pair) in s.chunks_exact(2).enumerate() {
        out[i] = hex(pair[0])? << 4 | hex(pair[1])?;
    }
    Some(out)
}

/// Parse a `ca HEX` line: the CA public key.
pub fn parse_ca(line: &[u8]) -> Option<[u8; 32]> {
    let mut words = line.split(|&c| c.is_ascii_whitespace()).filter(|w| !w.is_empty());
    (words.next()? == b"ca").then_some(())?;
    let key = hex_key(words.next()?)?;
    words.next().is_none().then_some(key)
}

fn number(t: &[u8]) -> Option<u64> {
    if t.is_empty() {
        return None;
    }
    let mut n = 0u64;
    for &c in t {
        if !c.is_ascii_digit() {
            return None;
        }
        n = n.checked_mul(10)?.checked_add((c - b'0') as u64)?;
    }
    (n > 0).then_some(n)
}

/// Parse one line. `None` for a blank/comment line or a malformed entry.
pub fn parse_line(line: &[u8]) -> Option<Peer> {
    let mut words = line.split(|&c| c.is_ascii_whitespace()).filter(|w| !w.is_empty());
    let name = words.next()?;
    if name.starts_with(b"#") {
        return None;
    }
    if name == b"ca" {
        return None;
    }
    let key = words.next()?;
    if name.len() > 16 || key.len() != 64 {
        return None;
    }
    let mut trust = [0u8; TRUST_ENTRY];
    trust[..name.len()].copy_from_slice(name);
    let mut cert = [0u8; 64];
    for (i, pair) in key.chunks_exact(2).enumerate() {
        trust[16 + i] = hex(pair[0])? << 4 | hex(pair[1])?;
    }
    let mut policy = PeerPolicy::new();
    for w in words {
        match w {
            b"run" => policy.run = true,
            b"no-run" | b"norun" => policy.run = false,
            _ => {
                let eq = w.iter().position(|&c| c == b'=')?;
                let (k, v) = (&w[..eq], &w[eq + 1..]);
                if k == b"sig" {
                    if v.len() != 128 {
                        return None;
                    }
                    for (i, pair) in v.chunks_exact(2).enumerate() {
                        cert[i] = hex(pair[0])? << 4 | hex(pair[1])?;
                    }
                    trust[48..].copy_from_slice(&cert);
                    continue;
                }
                let v = number(v)?;
                match k {
                    b"cpu_ms" => policy.cpu_ms = v,
                    b"pages" => policy.pages = v,
                    b"kmem" => policy.kmem = v,
                    _ => return None,
                }
            }
        }
    }
    Some(Peer { trust, cert, policy })
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::format;

    const KEY: &str = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";

    #[test]
    fn old_lines_get_the_default_policy() {
        let p = parse_line(format!("beta {KEY}\n").as_bytes()).unwrap();
        assert_eq!(&p.trust[..16], b"beta\0\0\0\0\0\0\0\0\0\0\0\0");
        assert_eq!(&p.trust[16..48], &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31]);
        assert_eq!(p.cert, [0; 64]);
        assert_eq!(p.policy, PeerPolicy::new());
        assert!(p.policy.run);
    }

    #[test]
    fn ca_and_certificates_are_parsed() {
        let ca = parse_line(format!("ca {KEY}\n").as_bytes());
        assert!(ca.is_none());
        assert_eq!(parse_ca(format!("ca {KEY}\n").as_bytes()), Some([0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31]));
        assert!(parse_ca(b"ca 00").is_none());
        let sig = "ab".repeat(64);
        let p = parse_line(format!("gamma {KEY} sig={sig} no-run").as_bytes()).unwrap();
        assert_eq!(&p.trust[48..], &[0xab; 64]);
        assert_eq!(&p.cert, &[0xab; 64]);
        assert!(!p.policy.run);
        assert!(parse_line(format!("gamma {KEY} sig=00").as_bytes()).is_none());
    }

    #[test]
    fn policy_tokens_are_parsed() {
        let p = parse_line(format!("alpha {KEY} no-run cpu_ms=2500 pages=17 kmem=4096\r\n").as_bytes()).unwrap();
        assert_eq!(p.policy, PeerPolicy { run: false, cpu_ms: 2500, pages: 17, kmem: 4096 });
        let p = parse_line(format!("gamma {KEY} run").as_bytes()).unwrap();
        assert!(p.policy.run);
    }

    #[test]
    fn bad_lines_are_refused() {
        assert!(parse_line(b"").is_none());
        assert!(parse_line(b"# comment").is_none());
        assert!(parse_line(format!("beta {}0", &KEY[..62]).as_bytes()).is_none());
        assert!(parse_line(format!("beta {}g0", &KEY[..62]).as_bytes()).is_none());
        assert!(parse_line(format!("beta {KEY} cpu_ms=0").as_bytes()).is_none());
        assert!(parse_line(format!("beta {KEY} pages=abc").as_bytes()).is_none());
        assert!(parse_line(format!("beta {KEY} mystery=1").as_bytes()).is_none());
        assert!(parse_line(format!("{}-long-name {KEY}", "x".repeat(17)).as_bytes()).is_none());
    }
}
