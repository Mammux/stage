//! The users service (`user/users`): local account keys, sessions and
//! delegated home directories across linked instances.
//!
//! Principals are `NAME` (local to this instance) or `NAME@INSTANCE` (a
//! local account of a linked instance). Identity is only a name: authority
//! is carried by the capabilities the service returns.
//!
//! Badges:
//! - `0`: the trusted local caller (root or the SSH server).
//! - [`LOCAL_BADGE`] plus `tag_of(principal)`: a local session's capability
//!   to its own users service, used for `#delegate` and `#undelegate`.
//! - [`PEER_BADGE`] plus `tag_of(instance)`: the capability root offers a
//!   linked instance, used for `#keys` and `#home` only.
//!
//! A session's namespace capability speaks the file-system protocol
//! ([`crate::fs`]): its root contains the mounts `system`, `home`, `data`,
//! `tmp` and `www`.

use abi::Delivery;

/// Marks a local session badge (bit 63 set, bit 55 set).
pub const LOCAL_BADGE: u64 = 1 << 63 | 1 << 55;
/// Marks a linked instance's badge (bit 63 set, bit 55 clear).
pub const PEER_BADGE: u64 = 1 << 63;
/// The tag bits of a local or peer badge.
pub const TAG_MASK: u64 = (1 << 55) - 1;

/// The badge of a local session's capability for principal `name`.
pub fn session_badge(name: &str) -> u64 {
    LOCAL_BADGE | (abi::tag_of(name) & TAG_MASK)
}

/// The badge root offers a linked instance's `users` capability.
pub fn peer_badge(peer: &str) -> u64 {
    PEER_BADGE | (abi::tag_of(peer) & TAG_MASK)
}

/// Whether `b` is a local session badge.
pub fn is_session_badge(b: u64) -> bool {
    b & (LOCAL_BADGE) == LOCAL_BADGE
}

/// Whether `b` is a linked peer badge.
pub fn is_peer_badge(b: u64) -> bool {
    b & (1 << 63) != 0 && b & (1 << 55) == 0
}

/// The hash tag carried by a badge.
pub fn badge_tag(b: u64) -> u64 {
    b & TAG_MASK
}

/// Most keys one account may have.
pub const MAX_KEYS: usize = 4;
/// Longest principal name (including `@instance`).
pub const PRINCIPAL_MAX: usize = 40;

crate::messages! {
    /// Requests to the users service.
    pub request enum Request<'a> {
        /// `#keys(principal)`: the keys allowed to log in as `principal`
        /// (local or `NAME@INSTANCE`). `Keys` answer.
        Keys("keys") { payload principal },
        /// `#open(principal)`: create a session namespace for a verified
        /// principal (trusted local caller only). Answers `Opened` with
        /// the namespace capability in caps[0].
        Open("open") { word role @ 0, payload principal },
        /// `#end(sid)`: end session `sid` and clean up its transient files.
        End("end") { word sid @ 0 },
        /// `#delegate(peer)`: a local session grants `peer` access to its
        /// home directory. Scope 0 is read-write, 1 read-only.
        Delegate("delegate") { word scope @ 0, payload peer },
        /// `#undelegate(peer)`: revoke a local session's delegation.
        Undelegate("undelegate") { payload peer },
        /// `#home(name)`: a linked peer asks for the delegated home of the
        /// local account `name`. The badge names the peer. Answers `Home`
        /// with the home directory capability in caps[0].
        Home("home") { payload name },
    }
}

crate::messages! {
    /// Answers from the users service.
    pub reply enum Response {
        /// `role` is 0 for user and 1 for admin; the payload is `count`
        /// concatenated 32-byte Ed25519 public keys.
        Keys("keys") { word role @ 0, word count @ 1 },
        /// `sid` identifies the session; `transient` is 1 when the home
        /// directory is a local transient directory (no delegated home).
        Opened("opened") { word sid @ 0, word transient @ 1, cap ns @ 0 },
        /// A delegated home directory.
        Home("home") { cap home @ 0 },
        Ok("ok") {},
        Error("error") { code code @ 0 },
    }
}

/// Decode a `Keys` answer's keys into `out`.
pub fn decode_keys(d: &Delivery, payload: &[u8], out: &mut [[u8; 32]; MAX_KEYS]) -> Option<(u8, usize)> {
    let Ok(Response::Keys { role, count }) = Response::decode(d, payload) else { return None };
    let n = (count as usize).min(MAX_KEYS);
    if payload.len() != n * 32 {
        return None;
    }
    for i in 0..n {
        out[i].copy_from_slice(&payload[i * 32..(i + 1) * 32]);
    }
    Some((role as u8, n))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::delivery;
    use abi::{kind, tag, NO_CAP};

    #[test]
    fn keeps_layout() {
        let w = Request::Keys { principal: b"alice@alpha" }.encode();
        assert_eq!((w.message.tag, w.payload), (tag!("keys"), &b"alice@alpha"[..]));
        let w = Request::Open { role: 1, principal: b"alice" }.encode();
        assert_eq!((w.message.tag, w.message.data[0], w.payload), (tag!("open"), 1, &b"alice"[..]));
        let w = Request::Delegate { scope: 1, peer: b"beta" }.encode();
        assert_eq!((w.message.tag, w.message.data[0], w.payload), (tag!("delegate"), 1, &b"beta"[..]));
        let page = delivery(tag!("opened"), kind::REPLY, [3, 1, 0, 0, 0], &[]);
        assert_eq!(Response::decode(page.delivery(), page.payload()), Ok(Response::Opened { sid: 3, transient: 1, ns: NO_CAP }));
        assert_eq!(badge_tag(session_badge("alice")), abi::tag_of("alice") & TAG_MASK);
        assert!(is_session_badge(session_badge("alice")));
        assert!(is_peer_badge(peer_badge("beta")));
        assert!(!is_peer_badge(session_badge("alice")));
    }
}
