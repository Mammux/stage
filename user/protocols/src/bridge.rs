//! The bridge (networked messages, steps 3 and 4, `user/bridge`), version
//! 1: what its creator sends it, what its proxies send it, and what its
//! registry answers besides name lookups. Messages between programs and
//! the services behind proxies pass through unchanged; the frames between
//! two bridges are in [`link`](crate::link).

pub use crate::{Code, DecodeError, Incoming, Outbound};

/// Badge of the creator's control capability to the bridge (bit 63, so
/// it can never pass for a reply badge).
pub const CONTROL: u64 = 1 << 63 | 1 << 48;

/// `Start`'s `mode`: wait for the peer on a TCP port.
pub const LISTEN: u64 = 1;
/// `Start`'s `mode`: open the TCP connection to the peer.
pub const CONNECT: u64 = 2;

/// `Start`'s `addr` for `CONNECT`: the peer's IPv4 address and port.
pub const fn addr(ip: u32, port: u16) -> u64 {
    (ip as u64) << 16 | port as u64
}

crate::messages! {
    /// Requests from the bridge's creator, through its control capability.
    pub request enum Request {
        /// First: the timebase, `LISTEN` on port `addr` or `CONNECT` to
        /// `addr` ([`addr`]), the stack (shard 0) and the timer.
        Start("start") { word timebase @ 0, word mode @ 1, word addr @ 2, cap stack @ 0, cap timer @ 1 },
        /// The spawn actor, and the bridge's own domain with SPAWN, where
        /// its proxies live.
        Grant("grant") { cap spawn @ 0, cap domain @ 1 },
        /// A name server lookup capability for the registry, and the
        /// bridge's own capability with GRANT, unbadged, to mint from.
        Names("names") { cap names @ 0, cap me @ 1 },
        /// The peer may look up `name` (a `tag!`) through the registry.
        Publish("publish") { word name @ 0 },
        /// Answered `Ok` once the link is up, `Error(Dead)` if it could not
        /// be made.
        Init("init") {},
        /// Answered `Peer`: a proxy for the peer's registry.
        Peer("peer") {},
        /// Answered `Stats`. Also understood by the registry, for the peer.
        Stats("linkstats") {},
    }
}

crate::messages! {
    /// Answers from the bridge.
    pub reply enum Response {
        Ok("ok") {},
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
    fn keeps_v1_layout() {
        let mut m = Request::Start { timebase: 10, mode: CONNECT, addr: addr(0x0a00_0202, 4433), stack: CapSlot(3), timer: CapSlot(4) }.encode().message;
        assert_eq!((m.tag, m.data[..3].to_vec(), m.caps), (tag!("start"), [10, 2, 0x0a00_0202 << 16 | 4433].to_vec(), [CapSlot(3), CapSlot(4)]));
        m = ProxyRequest::Take { fwd: 5, ctl: 6 }.encode().message;
        assert_eq!((m.tag, m.data[0], m.data[1]), (tag!("take"), 5, 6));
        let page = delivery(tag!("linkstats"), kind::REPLY, [1, 2, 3 << 32 | 4, 5 << 32 | 6, 7], &[]);
        assert_eq!(Response::decode(page.delivery(), &[]), Ok(Response::Stats { exports: 1, imports: 2, questions: 3 << 32 | 4, frames: 5 << 32 | 6, refused: 7 }));
    }
}
