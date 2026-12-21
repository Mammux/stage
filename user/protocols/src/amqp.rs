//! The AMQP broker's own protocol (`amqpd`): what its connection actors
//! (and, through session actors, Stage programs) ask of the broker actor,
//! and what the broker sends them.
//!
//! The broker knows each asker by the badge of the capability it asks
//! through (its owner number); names (exchange, queue, routing key,
//! consumer tag) travel in the payload as AMQP short strings, one after
//! the other ([`pack`], [`unpack`]). Message bodies never travel: a
//! `handle` names a message in the store that every actor of `amqpd`
//! shares (`amqp::store`).
//!
//! Requests that change something are asks, answered [`Answer::Ok`] or
//! [`Answer::Refused`] with an AMQP reply code; acknowledgements and
//! `qos`/`flow` are one-way, and an error in one comes back as a
//! [`FromBroker::ChannelError`].

pub use crate::{DecodeError, Incoming, Outbound};

crate::messages! {
    /// To the broker, through an owner's capability.
    pub request enum Request<'a> {
        /// `channel.open`.
        OpenChannel("open_channel") { word channel @ 0 },
        /// `channel.close`: its consumers end, its unacknowledged
        /// messages go back. Answered once that is done.
        CloseChannel("close_channel") { word channel @ 0 },
        /// `exchange.declare`: names exchange, type.
        DeclareExchange("declare_exchange") { word passive @ 0, payload names },
        /// `exchange.delete`: names exchange.
        DeleteExchange("delete_exchange") { word if_unused @ 0, payload names },
        /// `queue.declare`: names queue ([`QUEUE_PASSIVE`] and the other
        /// flags). Answered `Ok(messages, consumers, name)`.
        DeclareQueue("declare_queue") { word flags @ 0, payload names },
        /// `queue.bind`: names queue, exchange, key.
        Bind("bind") { payload names },
        /// `queue.unbind`: names queue, exchange, key.
        Unbind("unbind") { payload names },
        /// `queue.purge`: names queue. Answered `Ok(count)`.
        Purge("purge") { payload names },
        /// `queue.delete`: names queue. Answered `Ok(count)`.
        DeleteQueue("delete_queue") { word flags @ 0, payload names },
        /// `basic.consume`: names queue, tag (empty: the broker makes one
        /// up). Answered `Ok(consumer, name = the tag)`.
        Consume("consume") { word channel @ 0, word exclusive @ 1, payload names },
        /// `basic.cancel`: names tag. Answered `Ok(consumer)`, or
        /// `Ok(NONE)` if there was none.
        Cancel("cancel") { word channel @ 0, payload names },
        /// `basic.publish` of a stored message (exchange and key are in
        /// the store). Answered `Ok(queues)`: with 0 the broker kept
        /// nothing and the asker frees (or returns) the message.
        /// `Refused(FULL)` means try again later.
        Publish("publish") { word channel @ 0, word handle @ 1 },
        /// `basic.get`: names queue. Answered `Ok(tag, handle,
        /// redelivered, remaining)` or [`Answer::Empty`].
        Get("get") { word channel @ 0, payload names },
        /// `basic.recover`.
        Recover("recover") { word channel @ 0 },
        /// `basic.ack`. One-way.
        Ack("ack") { word channel @ 0, word tag @ 1, word multiple @ 2 },
        /// `basic.nack` and `basic.reject`. One-way.
        Nack("nack") { word channel @ 0, word tag @ 1, word multiple @ 2, word requeue @ 3 },
        /// `basic.qos`: the prefetch of consumers started from now on.
        /// One-way.
        Qos("qos") { word channel @ 0, word prefetch @ 1 },
        /// `channel.flow`. One-way.
        Flow("flow") { word channel @ 0, word active @ 1 },
        /// The owner has written (or dropped) `count` more of the
        /// deliveries sent to it: the broker may send as many more (it
        /// keeps at most [`WINDOW`] out). One-way.
        Written("written") { word count @ 0 },
        /// The owner is done (its connection ended): every channel
        /// closes and its exclusive queues go. Answered once nothing more
        /// will be sent to it.
        Bye("bye") {},
        /// The store had no room for the owner's message: send
        /// [`FromBroker::Room`] once a whole largest message fits.
        /// One-way.
        Stalled("stalled") {},
    }
}

crate::messages! {
    /// The broker's answers.
    pub reply enum Answer<'a> {
        /// Done; the words and the name depend on the request.
        Ok("ok") { word a @ 0, word b @ 1, word c @ 2, word d @ 3, payload name },
        /// Not done: an AMQP reply code (or [`FULL`]).
        Refused("refused") { word code @ 0 },
        /// `get` found the queue empty.
        Empty("empty") {},
    }
}

crate::messages! {
    /// From the broker to an owner, one-way.
    pub request enum FromBroker {
        /// A message for `consumer` (as `Consume` answered it).
        Deliver("deliver") { word channel @ 0, word consumer @ 1, word tag @ 2, word handle @ 3, word redelivered @ 4 },
        /// The consumer's queue was deleted.
        Cancelled("cancelled") { word channel @ 0, word consumer @ 1 },
        /// A one-way request failed: close the channel with `code`
        /// (`method` is class << 16 | method of the request).
        ChannelError("channel_error") { word channel @ 0, word code @ 1, word method @ 2 },
        /// After `Stalled`: the store has room again.
        Room("room") {},
    }
}

/// `DeclareQueue` flags.
pub const QUEUE_PASSIVE: u64 = 1;
pub const QUEUE_EXCLUSIVE: u64 = 2;
pub const QUEUE_AUTO_DELETE: u64 = 4;
/// `DeleteQueue` flags.
pub const DELETE_IF_UNUSED: u64 = 1;
pub const DELETE_IF_EMPTY: u64 = 2;

/// Deliveries the broker sends an owner before it hears `Written`.
pub const WINDOW: u64 = 256;

/// `Refused` code for "no room now, try again" (not an AMQP code).
pub const FULL: u64 = 1;
/// `Cancel`'s answer when the channel had no such consumer.
pub const NONE: u64 = u64::MAX;

/// Write `names` as short strings into `out`: the length used, or `None`
/// if a name is over 255 bytes or they do not fit.
pub fn pack(out: &mut [u8], names: &[&[u8]]) -> Option<usize> {
    let mut at = 0;
    for n in names {
        if n.len() > 255 || at + 1 + n.len() > out.len() {
            return None;
        }
        out[at] = n.len() as u8;
        out[at + 1..at + 1 + n.len()].copy_from_slice(n);
        at += 1 + n.len();
    }
    Some(at)
}

/// The `N` short strings in `p`, if it holds exactly that many.
pub fn unpack<const N: usize>(p: &[u8]) -> Option<[&[u8]; N]> {
    let mut out = [&p[..0]; N];
    let mut at = 0;
    for slot in out.iter_mut() {
        let n = *p.get(at)? as usize;
        *slot = p.get(at + 1..at + 1 + n)?;
        at += 1 + n;
    }
    (at == p.len()).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::delivery;
    use abi::{kind, tag};

    #[test]
    fn names_pack_and_unpack() {
        let mut b = [0u8; 600];
        let n = pack(&mut b, &[b"amq.topic", b"", b"a.b.c"]).unwrap();
        assert_eq!(unpack::<3>(&b[..n]), Some([&b"amq.topic"[..], b"", b"a.b.c"]));
        assert_eq!(unpack::<2>(&b[..n]), None);
        assert_eq!(unpack::<4>(&b[..n]), None);
        assert_eq!(unpack::<3>(&b[..n - 1]), None);
        assert_eq!(pack(&mut b, &[&[0u8; 256]]), None);
        assert_eq!(pack(&mut b[..3], &[b"abc"]), None);
    }

    #[test]
    fn keeps_v1_layout() {
        let w = Request::Publish { channel: 3, handle: 0x0001_0002 }.encode();
        assert_eq!((w.message.tag, w.message.data[0], w.message.data[1]), (tag!("publish"), 3, 0x0001_0002));
        let w = Request::Nack { channel: 1, tag: 9, multiple: 1, requeue: 0 }.encode();
        assert_eq!((w.message.tag, w.message.data[..4].to_vec()), (tag!("nack"), [1, 9, 1, 0].to_vec()));
        let w = Request::DeclareQueue { flags: QUEUE_EXCLUSIVE, names: b"\x01q" }.encode();
        assert_eq!((w.message.tag, w.message.data[0], w.payload), (tag!("declare_queue"), 2, &b"\x01q"[..]));
        let w = FromBroker::Deliver { channel: 2, consumer: 5, tag: 77, handle: 4, redelivered: 1 }.encode();
        assert_eq!((w.message.tag, w.message.data), (tag!("deliver"), [2, 5, 77, 4, 1]));
        let page = delivery(tag!("refused"), kind::REPLY, [404, 0, 0, 0, 0], &[]);
        assert_eq!(Answer::decode(page.delivery(), &[]), Ok(Answer::Refused { code: 404 }));
        let page = delivery(tag!("ok"), kind::REPLY, [1, 2, 3, 4, 0], b"\x01x");
        assert_eq!(Answer::decode(page.delivery(), page.payload()), Ok(Answer::Ok { a: 1, b: 2, c: 3, d: 4, name: b"\x01x" }));
        let page = delivery(tag!("ack"), kind::REQUEST, [1, 5, 0, 0, 0], &[]);
        assert_eq!(Request::decode(page.delivery(), &[]), Ok(Some(Request::Ack { channel: 1, tag: 5, multiple: 0 })));
    }
}
