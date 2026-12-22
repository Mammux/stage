//! The broker actor: one `amqp::broker::Broker`, asked by the connection
//! actors through capabilities badged with their owner number
//! (`protocols::amqp`).
//!
//! After each request it delivers what it can ([`Broker::pump`], 64
//! messages a run), and sends itself `#more` while there is more, so no
//! handler run is long. It sends an owner at most `WINDOW` deliveries
//! before the owner says it has `#written` them: credit, so a connection
//! actor that cannot write as fast as messages come is not flooded.

use amqp::broker::{Broker, Out, Owner, PublishError, MAX_OWNERS};
use amqp::store::Handle;
use rt::abi::{tag, CapSlot, Delivery, Error, Message, NO_CAP};
use rt::protocols::amqp::{pack, unpack, Answer, FromBroker, Request, FULL, NONE, WINDOW};
use rt::protocols::amqp::{DELETE_IF_EMPTY, DELETE_IF_UNUSED, QUEUE_AUTO_DELETE, QUEUE_EXCLUSIVE, QUEUE_PASSIVE};

use crate::{BROKER_MORE, CHUNKS, OWNER, STORE};

/// Free chunks that make room for any message (64 KiB and its header).
const ROOM: usize = crate::MAX_BODY / amqp::store::CHUNK + 2;

/// Deliveries per handler run.
const BUDGET: usize = 64;

/// The actors around the broker.
struct Outs {
    /// Each owner's capability (SEND, badge `FROM_BROKER`).
    owners: [CapSlot; MAX_OWNERS],
    /// Deliveries sent and not yet `#written`.
    out: [u16; MAX_OWNERS],
}

impl Out for Outs {
    fn deliver(&mut self, owner: Owner, channel: u16, consumer: u16, tag: u64, handle: Handle, redelivered: bool) -> bool {
        let o = owner as usize;
        let cap = self.owners[o];
        if cap == NO_CAP {
            // Gone: the message stays unacknowledged until `#lost`
            // gives it back.
            return true;
        }
        if self.out[o] as u64 >= WINDOW {
            return false;
        }
        let w = FromBroker::Deliver { channel: channel as u64, consumer: consumer as u64, tag, handle: handle.0 as u64, redelivered: redelivered as u64 }.encode();
        match rt::send(cap, NO_CAP, &w.message) {
            Ok(_) => {
                self.out[o] += 1;
                true
            }
            Err(Error::Full) => false,
            // Dead: as gone.
            Err(_) => true,
        }
    }

    fn free(&mut self, handle: Handle) {
        STORE.free(handle);
    }

    fn cancelled(&mut self, owner: Owner, channel: u16, consumer: u16) {
        let cap = self.owners[owner as usize];
        if cap != NO_CAP {
            let w = FromBroker::Cancelled { channel: channel as u64, consumer: consumer as u64 }.encode();
            let _ = rt::send(cap, NO_CAP, &w.message);
        }
    }
}

struct State {
    broker: &'static mut Broker<CHUNKS>,
    outs: Outs,
    ready: bool,
    me: CapSlot,
    /// A `#more` is on its way.
    more: bool,
    /// Owners waiting for room in the store (a bit each).
    stalled: u64,
}

/// All zero bytes: no space in the program file.
static mut BROKER: Broker<CHUNKS> = Broker::new();
static mut STATE: Option<State> = None;

fn st() -> &'static mut State {
    // SAFETY: only the broker actor touches them, one delivery at a time.
    let s = unsafe { &mut *core::ptr::addr_of_mut!(STATE) };
    s.get_or_insert_with(|| State {
        // SAFETY: as above; this is the only reference made to it.
        broker: unsafe { &mut *core::ptr::addr_of_mut!(BROKER) },
        outs: Outs { owners: [NO_CAP; MAX_OWNERS], out: [0; MAX_OWNERS] },
        ready: false,
        me: NO_CAP,
        more: false,
        stalled: 0,
    })
}

pub fn handle(d: &'static Delivery) {
    let s = st();
    if !s.ready {
        // A new broker starts empty.
        s.broker.init();
        s.ready = true;
    }
    if d.badge == 0 && d.is_request() {
        from_main(s, d);
    } else if d.badge == BROKER_MORE && d.tag == tag!("more") {
        s.more = false;
    } else if d.badge & OWNER == OWNER && d.badge & 0xffff != 0 {
        let owner = (d.badge & 0xffff) as Owner;
        if (owner as usize) < MAX_OWNERS {
            request(s, owner, d);
        }
    }
    if s.stalled != 0 && STORE.free_chunks() >= ROOM {
        for o in 0..MAX_OWNERS {
            if s.stalled & 1 << o != 0 && s.outs.owners[o] != NO_CAP {
                let _ = rt::send(s.outs.owners[o], NO_CAP, &FromBroker::Room {}.encode().message);
            }
        }
        s.stalled = 0;
    }
    if s.broker.pump(BUDGET, &mut s.outs) && !s.more && s.me != NO_CAP {
        s.more = rt::send(s.me, NO_CAP, &Message::new(tag!("more"))).is_ok();
    }
}

fn from_main(s: &mut State, d: &Delivery) {
    let keep = |c: CapSlot| if c == NO_CAP { NO_CAP } else { rt::keep(c).unwrap_or(NO_CAP) };
    match d.tag {
        t if t == tag!("init") => {
            // A (re)started broker starts empty. Give every message the
            // old one held back to the store, and let the main actor wire
            // the current connection and session actors again.
            for o in 0..MAX_OWNERS {
                if s.outs.owners[o] != NO_CAP {
                    let _ = rt::drop_cap(s.outs.owners[o]);
                }
                s.outs.owners[o] = NO_CAP;
                s.outs.out[o] = 0;
            }
            s.stalled = 0;
            s.more = false;
            s.broker.clear(&mut s.outs);
            if s.me != NO_CAP {
                let _ = rt::drop_cap(s.me);
            }
            s.me = keep(d.caps[0]);
        }
        t if t == tag!("owner") => {
            let o = d.data[0] as usize;
            if o == 0 || o >= MAX_OWNERS {
                return;
            }
            if s.outs.owners[o] != NO_CAP {
                let _ = rt::drop_cap(s.outs.owners[o]);
            }
            s.outs.owners[o] = keep(d.caps[0]);
            s.outs.out[o] = 0;
        }
        t if t == tag!("lost") => {
            let o = d.data[0] as usize;
            if o > 0 && o < MAX_OWNERS {
                s.broker.close_owner(o as Owner, &mut s.outs);
                s.outs.out[o] = 0;
            }
        }
        _ => {}
    }
}

fn answer(reply: CapSlot, a: Answer) {
    if reply != NO_CAP {
        let _ = rt::respond(reply, a);
    }
}

fn ok(reply: CapSlot, a: u64) {
    answer(reply, Answer::Ok { a, b: 0, c: 0, d: 0, name: &[] });
}

fn done(reply: CapSlot, r: Result<(), u16>) {
    match r {
        Ok(()) => ok(reply, 0),
        Err(code) => answer(reply, Answer::Refused { code: code as u64 }),
    }
}

/// A one-way request failed: the owner closes the channel.
fn channel_error(s: &State, owner: Owner, channel: u64, code: u16, method: u64) {
    let cap = s.outs.owners[owner as usize];
    if cap != NO_CAP {
        let w = FromBroker::ChannelError { channel, code: code as u64, method }.encode();
        let _ = rt::send(cap, NO_CAP, &w.message);
    }
}

fn request(s: &mut State, owner: Owner, d: &Delivery) {
    // SAFETY: the payload belongs to this delivery.
    let payload = unsafe { d.payload() };
    let Ok(Some(r)) = Request::decode(d, payload) else {
        answer(d.reply, Answer::Refused { code: amqp::wire::code::SYNTAX_ERROR as u64 });
        return;
    };
    let reply = d.reply;
    let b = &mut *s.broker;
    let refused = |code: u16| Answer::Refused { code: code as u64 };
    let syntax = refused(amqp::wire::code::SYNTAX_ERROR);
    let ch = |c: u64| c as u16;
    match r {
        Request::OpenChannel { channel } => done(reply, b.open_channel(owner, ch(channel))),
        Request::CloseChannel { channel } => {
            b.close_channel(owner, ch(channel), &mut s.outs);
            ok(reply, 0);
        }
        Request::DeclareExchange { passive, names } => match unpack::<2>(names) {
            Some([name, kind]) => done(reply, b.declare_exchange(name, kind, passive != 0)),
            None => answer(reply, syntax),
        },
        Request::DeleteExchange { if_unused, names } => match unpack::<1>(names) {
            Some([name]) => done(reply, b.delete_exchange(name, if_unused != 0)),
            None => answer(reply, syntax),
        },
        Request::DeclareQueue { flags, names } => match unpack::<1>(names) {
            Some([name]) => match b.declare_queue(owner, name, flags & QUEUE_PASSIVE != 0, flags & QUEUE_EXCLUSIVE != 0, flags & QUEUE_AUTO_DELETE != 0) {
                Ok((n, messages, consumers)) => {
                    let mut buf = [0u8; 256];
                    let len = pack(&mut buf, &[n.as_bytes()]).unwrap_or(0);
                    answer(reply, Answer::Ok { a: messages as u64, b: consumers as u64, c: 0, d: 0, name: &buf[..len] });
                }
                Err(code) => answer(reply, refused(code)),
            },
            None => answer(reply, syntax),
        },
        Request::Bind { names } => match unpack::<3>(names) {
            Some([q, e, k]) => done(reply, b.bind(owner, q, e, k)),
            None => answer(reply, syntax),
        },
        Request::Unbind { names } => match unpack::<3>(names) {
            Some([q, e, k]) => done(reply, b.unbind(owner, q, e, k)),
            None => answer(reply, syntax),
        },
        Request::Purge { names } => match unpack::<1>(names) {
            Some([q]) => match b.purge(owner, q, &mut s.outs) {
                Ok(n) => ok(reply, n as u64),
                Err(code) => answer(reply, refused(code)),
            },
            None => answer(reply, syntax),
        },
        Request::DeleteQueue { flags, names } => match unpack::<1>(names) {
            Some([q]) => match b.delete_queue(owner, q, flags & DELETE_IF_UNUSED != 0, flags & DELETE_IF_EMPTY != 0, &mut s.outs) {
                Ok(n) => ok(reply, n as u64),
                Err(code) => answer(reply, refused(code)),
            },
            None => answer(reply, syntax),
        },
        Request::Consume { channel, exclusive, names } => match unpack::<2>(names) {
            Some([q, t]) => match b.consume(owner, ch(channel), q, t, exclusive != 0) {
                Ok((id, tag)) => {
                    let mut buf = [0u8; 256];
                    let len = pack(&mut buf, &[tag.as_bytes()]).unwrap_or(0);
                    answer(reply, Answer::Ok { a: id as u64, b: 0, c: 0, d: 0, name: &buf[..len] });
                }
                Err(code) => answer(reply, refused(code)),
            },
            None => answer(reply, syntax),
        },
        Request::Cancel { channel, names } => match unpack::<1>(names) {
            Some([t]) => ok(reply, b.cancel(owner, ch(channel), t, &mut s.outs).map_or(NONE, |i| i as u64)),
            None => answer(reply, syntax),
        },
        Request::Publish { channel, handle } => {
            let h = Handle(handle as u32);
            let Some(meta) = STORE.meta(h) else { return answer(reply, syntax) };
            let _ = channel;
            match b.publish(meta.exchange, meta.key, h) {
                Ok(n) => ok(reply, n as u64),
                Err(PublishError::Full) => answer(reply, Answer::Refused { code: FULL }),
                Err(PublishError::Code(code)) => answer(reply, refused(code)),
            }
        }
        Request::Get { channel, names } => match unpack::<1>(names) {
            Some([q]) => match b.get(owner, ch(channel), q) {
                Ok(Some(g)) => answer(reply, Answer::Ok { a: g.tag, b: g.handle.0 as u64, c: g.redelivered as u64, d: g.remaining as u64, name: &[] }),
                Ok(None) => answer(reply, Answer::Empty {}),
                Err(code) => answer(reply, refused(code)),
            },
            None => answer(reply, syntax),
        },
        Request::Recover { channel } => done(reply, b.recover(owner, ch(channel), &mut s.outs)),
        Request::Ack { channel, tag, multiple } => {
            if let Err(code) = b.ack(owner, ch(channel), tag, multiple != 0, &mut s.outs) {
                channel_error(s, owner, channel, code, 60 << 16 | 80);
            }
        }
        Request::Nack { channel, tag, multiple, requeue } => {
            if let Err(code) = b.nack(owner, ch(channel), tag, multiple != 0, requeue != 0, &mut s.outs) {
                channel_error(s, owner, channel, code, 60 << 16 | 120);
            }
        }
        Request::Qos { channel, prefetch } => {
            let _ = b.qos(owner, ch(channel), prefetch.min(u16::MAX as u64) as u16);
        }
        Request::Flow { channel, active } => {
            let _ = b.flow(owner, ch(channel), active != 0, &mut s.outs);
        }
        Request::Written { count } => {
            let o = &mut s.outs.out[owner as usize];
            *o = o.saturating_sub(count.min(u16::MAX as u64) as u16);
        }
        Request::Stalled {} => s.stalled |= 1 << owner,
        Request::Bye {} => {
            b.close_owner(owner, &mut s.outs);
            s.outs.out[owner as usize] = 0;
            ok(reply, 0);
        }
    }
}
