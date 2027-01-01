//! The bridge (networked messages, steps 3 and 4, `user/bridge`), version
//! 2 (instance names): what its creator sends it, what its proxies send it, and what its
//! registry answers besides name lookups. Messages between programs and
//! the services behind proxies pass through unchanged; the frames between
//! two bridges are in [`link`](crate::link).

pub use crate::{Code, DecodeError, Incoming, Outbound};

/// Badge of the creator's control capability to the bridge (bit 63, so
/// it can never pass for a reply badge).
pub const CONTROL: u64 = 1 << 63 | 1 << 48;

/// Reserved tag for a flow-control barrier: an ask with this tag through a
/// proxy is answered `#ok` by the peer's bridge in frame order, after all
/// earlier `Deliver` frames have been handed to their targets, without
/// reaching the target itself. Used by `rt::bridge::Push`.
pub const BARRIER: u64 = crate::__abi::tag!("link_barrier");

/// `Start`'s `mode`: open the TCP connection to the peer at `addr`.
pub const CONNECT: u64 = 2;
/// `Start`'s `mode`: the creator accepted the connection; `stack` is its
/// connection capability, whose events the bridge routes to itself.
pub const ACCEPT: u64 = 3;

/// `Start`'s `addr` for `CONNECT`: the peer's IPv4 address and port.
pub const fn addr(ip: u32, port: u16) -> u64 {
    (ip as u64) << 16 | port as u64
}

/// Bytes of the `Trust` payload before the entries: the CA public key.
pub const TRUST_HEADER: usize = 32;
/// Bytes of one `Trust` entry: a zero-padded name, an Ed25519 public key
/// and a 64-byte CA certificate (all zero in a legacy pin).
pub const TRUST_ENTRY: usize = 16 + 32 + 64;

/// An instance name of up to 16 bytes as two words, zero-padded.
pub fn pack_name(name: &[u8]) -> [u64; 2] {
    let mut b = [0u8; 16];
    let n = name.len().min(16);
    b[..n].copy_from_slice(&name[..n]);
    [u64::from_le_bytes(b[..8].try_into().unwrap()), u64::from_le_bytes(b[8..].try_into().unwrap())]
}

/// Two words back to a name: the bytes and how many there are.
pub fn unpack_name(w: [u64; 2]) -> ([u8; 16], usize) {
    let mut b = [0u8; 16];
    b[..8].copy_from_slice(&w[0].to_le_bytes());
    b[8..].copy_from_slice(&w[1].to_le_bytes());
    let n = b.iter().position(|&c| c == 0).unwrap_or(16);
    (b, n)
}

crate::messages! {
    /// Requests from the bridge's creator, through its control capability.
    pub request enum Request<'a> {
        /// First: the timebase, `CONNECT` to `addr` ([`addr`]) through
        /// the stack (shard 0) or `ACCEPT` with `stack` the accepted
        /// connection, the timer, and this instance's name
        /// ([`pack_name`]).
        Start("start") { word timebase @ 0, word mode @ 1, word addr @ 2, word name0 @ 3, word name1 @ 4, cap stack @ 0, cap timer @ 1 },
        /// The spawn actor, and the bridge's own domain with SPAWN, where
        /// its proxies live.
        Grant("grant") { cap spawn @ 0, cap domain @ 1 },
        /// A name server lookup capability for the registry, and the
        /// bridge's own capability with GRANT, unbadged, to mint from.
        Names("names") { cap names @ 0, cap me @ 1 },
        /// The key keeper, through a capability that may only use the
        /// link host key (`#linkpublic`, `#linksign`), and the entropy
        /// actor, for the link's X25519 secret. Before `Names`.
        Keys("keys") { cap keys @ 0, cap entropy @ 1 },
        /// The CA public key ([`TRUST_HEADER`] bytes), then entries of
        /// [`TRUST_ENTRY`] bytes: a zero-padded 16-byte name, an Ed25519
        /// public key and its 64-byte CA certificate. A peer whose name,
        /// key or certificate does not verify is refused. Sent again to
        /// replace the table when a peer is revoked. Before `Names`.
        Trust("trust") { payload peers },
        /// The peer may look up `name` (a `tag!`) through the registry.
        Publish("publish") { word name @ 0 },
        /// The peer's lookups of `name` (a `tag!`) through the registry
        /// get a SEND-only copy of `actor` (which needs GRANT, so the
        /// bridge can mint copies), kept by the bridge, and not
        /// the name server's: a capability for this link alone, such as
        /// a badged one that tells its owner which link a request came
        /// through.
        Offer("offer") { word name @ 0, cap actor @ 0 },
        /// Answered `Up` with the peer's name once the link is up,
        /// `Error(Dead)` if it could not be made.
        Init("init") {},
        /// Answered `Peer`: a proxy for the peer's registry.
        Peer("peer") {},
        /// Answered `Stats`. Also understood by the registry, for the peer.
        Stats("linkstats") {},
        /// End the link (a `Bye` to the peer); answered `Ok`.
        Close("close") {},
        /// Answered `Ok` once the link is lost or closed (at once if it
        /// already is), with why as payload.
        WaitLost("waitlost") {},
        /// Test hook: flip a bit of the next frame sent sealed, so the
        /// peer's check fails and it ends the link. Answered `Ok`.
        Tamper("tamper") {},
        /// Rekey the sealed link in band with fresh X25519 ephemerals.
        /// Answered `Ok` once the new keys are in use.
        Rekey("rekey") {},
    }
}

crate::messages! {
    /// Answers from the bridge.
    pub reply enum Response {
        Ok("ok") {},
        /// The link is up, with the peer named `name0`, `name1`
        /// ([`unpack_name`]).
        Up("up") { word name0 @ 0, word name1 @ 1 },
        /// A proxy for the peer's registry: a name server (`names`
        /// protocol) that finds only what the peer publishes.
        Peer("peer") { cap registry @ 0 },
        /// Live exports and imports; questions waiting for the peer's
        /// answer << 32 | the peer's waiting for ours; frames received
        /// << 32 | sent; requests refused because the link had no room.
        Stats("linkstats") { word exports @ 0, word imports @ 1, word questions @ 2, word frames @ 3, word refused @ 4 },
        Error("error") { code code @ 0 },
    }
}

crate::messages! {
    /// Between a proxy and its bridge (both in the bridge's domain).
    pub request enum ProxyRequest {
        /// From the bridge, first and once (unbadged): the slots of the
        /// capabilities to the bridge the proxy forwards through and
        /// reports through.
        Take("take") { word fwd @ 0, word ctl @ 1 },
        /// From the proxy through its report capability: nothing can
        /// reach it any more, and it is ending.
        Dropped("dropped") {},
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::delivery;
    use abi::{kind, tag, CapSlot};

    #[test]
    fn keeps_v2_layout() {
        let [name0, name1] = pack_name(b"alpha");
        let mut m = Request::Start { timebase: 10, mode: CONNECT, addr: addr(0x0a00_0202, 4433), name0, name1, stack: CapSlot(3), timer: CapSlot(4) }.encode().message;
        assert_eq!((m.tag, m.data.to_vec(), m.caps), (tag!("start"), [10, 2, 0x0a00_0202 << 16 | 4433, 0x61_68_70_6c_61, 0].to_vec(), [CapSlot(3), CapSlot(4)]));
        let (n, len) = unpack_name(pack_name(b"a-very-long-name"));
        assert_eq!(&n[..len], b"a-very-long-name");
        m = ProxyRequest::Take { fwd: 5, ctl: 6 }.encode().message;
        assert_eq!((m.tag, m.data[0], m.data[1]), (tag!("take"), 5, 6));
        m = Request::Offer { name: tag!("run"), actor: CapSlot(7) }.encode().message;
        assert_eq!((m.tag, m.data[0], m.caps), (tag!("offer"), tag!("run"), [CapSlot(7), abi::NO_CAP]));
        let page = delivery(tag!("linkstats"), kind::REPLY, [1, 2, 3 << 32 | 4, 5 << 32 | 6, 7], &[]);
        assert_eq!(Response::decode(page.delivery(), &[]), Ok(Response::Stats { exports: 1, imports: 2, questions: 3 << 32 | 4, frames: 5 << 32 | 6, refused: 7 }));
    }
}
