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
use amqp::snapshot;
use amqp::store::Handle;
use rt::abi::{tag, CapSlot, Delivery, Error, Message, NO_CAP, PAYLOAD_MAX};
use rt::exec::Executor;
use rt::fs::{Fs, FsError};
use rt::protocols::amqp::{pack, unpack, Answer, FromBroker, Request, EXCHANGE_DURABLE, EXCHANGE_PASSIVE, FULL, NONE, WINDOW};
use rt::protocols::amqp::{DELETE_IF_EMPTY, DELETE_IF_UNUSED, QUEUE_AUTO_DELETE, QUEUE_DURABLE, QUEUE_EXCLUSIVE, QUEUE_PASSIVE};

use crate::{BROKER_MORE, CHUNKS, OWNER, STORE};

/// Free chunks that make room for any message (64 KiB and its header).
const ROOM: usize = crate::MAX_BODY / amqp::store::CHUNK + 2;

/// Deliveries per handler run.
const BUDGET: usize = 64;

/// Largest snapshot written to `data/amqpd/state`: the message store's
/// 4 MiB plus room for metadata and entries.
const SNAP_MAX: usize = 5 * 1024 * 1024;
/// Replies waiting for a durable snapshot to commit (one ask per owner).
const REPLIES: usize = 64;

static mut SNAP: [u8; SNAP_MAX] = [0; SNAP_MAX];
static mut SCRATCH: [Handle; CHUNKS] = [Handle(0); CHUNKS];

fn snap() -> &'static mut [u8; SNAP_MAX] {
    // SAFETY: only the broker actor and its one task touch it.
    unsafe { &mut *core::ptr::addr_of_mut!(SNAP) }
}

fn scratch() -> &'static mut [Handle; CHUNKS] {
    // SAFETY: as above.
    unsafe { &mut *core::ptr::addr_of_mut!(SCRATCH) }
}

/// The persistence state of the broker actor.
struct Persist {
    data: Fs,
    loaded: bool,
    init_reply: CapSlot,
    dirty_gen: u64,
    tried_gen: u64,
    writing: bool,
}

static mut PERSIST: Persist = Persist { data: Fs(NO_CAP), loaded: false, init_reply: NO_CAP, dirty_gen: 0, tried_gen: 0, writing: false };

fn p() -> &'static mut Persist {
    // SAFETY: only the broker actor and its one task touch it.
    unsafe { &mut *core::ptr::addr_of_mut!(PERSIST) }
}

/// An answer kept until the snapshot that includes its operation commits.
#[derive(Clone, Copy)]
struct SavedAnswer {
    kind: u8,
    a: u64,
    b: u64,
    c: u64,
    d: u64,
    nlen: u16,
    name: [u8; 256],
}

impl SavedAnswer {
    const EMPTY: SavedAnswer = SavedAnswer { kind: 0, a: 0, b: 0, c: 0, d: 0, nlen: 0, name: [0; 256] };

    fn of(a: Answer) -> SavedAnswer {
        let mut s = SavedAnswer::EMPTY;
        match a {
            Answer::Ok { a: x, b: y, c: z, d: w, name } => {
                s.kind = 1;
                (s.a, s.b, s.c, s.d) = (x, y, z, w);
                let n = name.len().min(s.name.len());
                s.name[..n].copy_from_slice(&name[..n]);
                s.nlen = n as u16;
            }
            Answer::Refused { code } => {
                s.kind = 2;
                s.a = code;
            }
            Answer::Empty {} => s.kind = 3,
        }
        s
    }

    fn send(&self, reply: CapSlot) {
        let _ = match self.kind {
            1 => rt::respond(reply, Answer::Ok { a: self.a, b: self.b, c: self.c, d: self.d, name: &self.name[..self.nlen as usize] }),
            2 => rt::respond(reply, Answer::Refused { code: self.a }),
            3 => rt::respond(reply, Answer::Empty {}),
            _ => Ok(0),
        };
    }
}

#[derive(Clone, Copy)]
struct Waiting {
    reply: CapSlot,
    gen: u64,
    answer: SavedAnswer,
}

static mut WAITS: [Waiting; REPLIES] = unsafe { core::mem::MaybeUninit::zeroed().assume_init() };

fn waits() -> &'static mut [Waiting; REPLIES] {
    // SAFETY: only the broker actor and its one task touch it.
    unsafe { &mut *core::ptr::addr_of_mut!(WAITS) }
}

fn clear_waits() {
    for w in waits().iter_mut() {
        w.answer.kind = 0;
    }
}

fn release_waits(gen: u64, ok: bool) {
    for w in waits().iter_mut() {
        if w.answer.kind == 0 || w.gen > gen {
            continue;
        }
        let (reply, saved) = (w.reply, w.answer);
        w.answer.kind = 0;
        if ok {
            saved.send(reply);
        } else {
            let _ = rt::respond(reply, Answer::Refused { code: amqp::wire::code::INTERNAL_ERROR as u64 });
        }
        let _ = rt::drop_cap(reply);
    }
}

static mut EXEC: Executor<1, 128> = Executor::new();

fn exec() -> &'static mut Executor<1, 128> {
    // SAFETY: only the broker actor uses it.
    unsafe { &mut *core::ptr::addr_of_mut!(EXEC) }
}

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

/// Used when loading a damaged snapshot: free the store handles it made.
struct Frees;

impl Out for Frees {
    fn deliver(&mut self, _: Owner, _: u16, _: u16, _: u64, _: Handle, _: bool) -> bool {
        false
    }
    fn free(&mut self, handle: Handle) {
        STORE.free(handle);
    }
    fn cancelled(&mut self, _: Owner, _: u16, _: u16) {}
}

/// Read `state` (if any) into the broker, then tell the main actor it can
/// wire the owners and listen.
async fn load_state() {
    let fs = p().data;
    let mut len = 0usize;
    let mut read_ok = true;
    match fs.open(b"state").await {
        Ok(file) => {
            if file.size > SNAP_MAX as u64 {
                rt::println!("amqpd: state file is too large ({} bytes); starting empty", file.size);
                read_ok = false;
            } else {
                let buf = snap();
                let size = file.size as usize;
                while len < size {
                    match fs.read(file, len as u64, &mut buf[len..size]).await {
                        Ok(n) if n > 0 => len += n,
                        _ => {
                            read_ok = false;
                            break;
                        }
                    }
                }
            }
        }
        Err(FsError::NotFound) => {}
        Err(e) => {
            rt::println!("amqpd: could not read state: {:?}", e);
            read_ok = false;
        }
    }
    if read_ok && len > 0 {
        let s = st();
        match snapshot::load(s.broker, &STORE, &snap()[..len], scratch(), &mut Frees) {
            Ok(()) => {
                rt::println!("amqpd: recovered {} durable queue(s), {} message(s)", s.broker.queue_count(), s.broker.messages());
            }
            Err(e) => rt::println!("amqpd: state file is damaged ({:?}); starting empty", e),
        }
    }
    let q = p();
    q.loaded = true;
    let reply = core::mem::replace(&mut q.init_reply, NO_CAP);
    if reply != NO_CAP {
        let _ = rt::send(reply, NO_CAP, &Message::new(tag!("ok")));
        let _ = rt::drop_cap(reply);
    }
}

/// Write the snapshot in `SNAP[..len]` to `state` and release the replies
/// waiting for its generation.
async fn save_state(gen: u64, len: usize) {
    let fs = p().data;
    let ok = async {
        let mut w = fs.create(b"state").await.map_err(|_| ())?;
        let data: &'static [u8] = unsafe { core::slice::from_raw_parts(core::ptr::addr_of!(SNAP) as *const u8, len) };
        let mut at = 0usize;
        while at < len {
            let n = (len - at).min(PAYLOAD_MAX);
            w.write(&data[at..at + n]).await.map_err(|_| ())?;
            at += n;
        }
        w.commit().await.map(|_| ()).map_err(|_| ())
    }
    .await
    .is_ok();
    {
        let q = p();
        q.writing = false;
        if !ok {
            rt::println!("amqpd: could not write the state file ({} bytes)", len);
        }
        release_waits(gen, ok);
    }
    // Changes made while the snapshot was being written need another one.
    let q = p();
    if q.dirty_gen > q.tried_gen {
        let me = st().me;
        if me != NO_CAP {
            let _ = rt::send(me, NO_CAP, &Message::new(tag!("snap")));
        }
    }
}

/// Start a snapshot of the current durable state, if one is needed.
fn maybe_snapshot(s: &mut State) {
    let q = p();
    if !q.loaded || q.writing || q.dirty_gen <= q.tried_gen {
        return;
    }
    let gen = q.dirty_gen;
    q.tried_gen = gen;
    let len = match snapshot::save(s.broker, &STORE, snap(), scratch()) {
        Ok(n) => n,
        Err(e) => {
            rt::println!("amqpd: could not make a state snapshot: {:?}", e);
            release_waits(gen, false);
            return;
        }
    };
    let q = p();
    q.writing = true;
    if exec().spawn(save_state(gen, len)).is_err() {
        let q = p();
        q.writing = false;
        release_waits(gen, false);
    }
}

pub fn handle(d: &'static Delivery) {
    if exec().deliver(d) {
        return;
    }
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
    } else if d.badge == BROKER_MORE && d.tag == tag!("snap") {
        // A finished snapshot asked for the next one.
    } else if d.badge & OWNER == OWNER && d.badge & 0xffff != 0 {
        let owner = (d.badge & 0xffff) as Owner;
        if (owner as usize) < MAX_OWNERS {
            if p().loaded {
                request(s, owner, d);
            } else if d.reply != NO_CAP {
                let _ = rt::respond(d.reply, Answer::Refused { code: amqp::wire::code::INTERNAL_ERROR as u64 });
            }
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
    if p().loaded {
        if s.broker.take_durable_dirty() {
            p().dirty_gen += 1;
        }
        if s.broker.pump(BUDGET, &mut s.outs) && !s.more && s.me != NO_CAP {
            s.more = rt::send(s.me, NO_CAP, &Message::new(tag!("more"))).is_ok();
        }
        if s.broker.take_durable_dirty() {
            p().dirty_gen += 1;
        }
        maybe_snapshot(s);
    }
}

fn from_main(s: &mut State, d: &Delivery) {
    let keep = |c: CapSlot| if c == NO_CAP { NO_CAP } else { rt::keep(c).unwrap_or(NO_CAP) };
    match d.tag {
        t if t == tag!("init") => {
            // A (re)started broker starts from the durable snapshot (if
            // any). Give every message the old one held back to the store,
            // and let the main actor wire the owners and listen once the
            // load has finished.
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
            let q = p();
            clear_waits();
            q.dirty_gen = 0;
            q.tried_gen = 0;
            q.writing = false;
            q.loaded = false;
            let data = keep(d.caps[1]);
            q.data = Fs(data);
            q.init_reply = if d.reply == NO_CAP { NO_CAP } else { rt::keep(d.reply).unwrap_or(NO_CAP) };
            if data == NO_CAP || exec().spawn(load_state()).is_err() {
                q.loaded = true;
                let reply = core::mem::replace(&mut q.init_reply, NO_CAP);
                if reply != NO_CAP {
                    let _ = rt::send(reply, NO_CAP, &Message::new(tag!("ok")));
                    let _ = rt::drop_cap(reply);
                }
            }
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

fn answer(b: &mut Broker<CHUNKS>, reply: CapSlot, a: Answer) {
    if reply == NO_CAP {
        return;
    }
    if b.take_durable_dirty() {
        let gen = {
            let q = p();
            q.dirty_gen += 1;
            q.dirty_gen
        };
        let Ok(k) = rt::keep(reply) else { return };
        let Some(w) = waits().iter_mut().find(|w| w.answer.kind == 0) else {
            let _ = rt::respond(k, Answer::Refused { code: amqp::wire::code::INTERNAL_ERROR as u64 });
            let _ = rt::drop_cap(k);
            return;
        };
        *w = Waiting { reply: k, gen, answer: SavedAnswer::of(a) };
        return;
    }
    let _ = rt::respond(reply, a);
}

fn ok(b: &mut Broker<CHUNKS>, reply: CapSlot, a: u64) {
    answer(b, reply, Answer::Ok { a, b: 0, c: 0, d: 0, name: &[] });
}

fn done(b: &mut Broker<CHUNKS>, reply: CapSlot, r: Result<(), u16>) {
    match r {
        Ok(()) => ok(b, reply, 0),
        Err(code) => answer(b, reply, Answer::Refused { code: code as u64 }),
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
        let b = &mut *s.broker;
        answer(b, d.reply, Answer::Refused { code: amqp::wire::code::SYNTAX_ERROR as u64 });
        return;
    };
    let reply = d.reply;
    let b = &mut *s.broker;
    let refused = |code: u16| Answer::Refused { code: code as u64 };
    let syntax = refused(amqp::wire::code::SYNTAX_ERROR);
    let ch = |c: u64| c as u16;
    match r {
        Request::OpenChannel { channel } => {
            let r = b.open_channel(owner, ch(channel));
            done(b, reply, r);
        }
        Request::CloseChannel { channel } => {
            b.close_channel(owner, ch(channel), &mut s.outs);
            ok(b, reply, 0);
        }
        Request::DeclareExchange { passive, names } => match unpack::<2>(names) {
            Some([name, kind]) => {
                let r = b.declare_exchange_with(name, kind, passive & EXCHANGE_PASSIVE != 0, passive & EXCHANGE_DURABLE != 0);
                done(b, reply, r);
            }
            None => answer(b, reply, syntax),
        },
        Request::DeleteExchange { if_unused, names } => match unpack::<1>(names) {
            Some([name]) => {
                let r = b.delete_exchange(name, if_unused != 0);
                done(b, reply, r);
            }
            None => answer(b, reply, syntax),
        },
        Request::DeclareQueue { flags, names } => match unpack::<1>(names) {
            Some([name]) => {
                let r = b.declare_queue_with(owner, name, flags & QUEUE_PASSIVE != 0, flags & QUEUE_DURABLE != 0, flags & QUEUE_EXCLUSIVE != 0, flags & QUEUE_AUTO_DELETE != 0);
                match r {
                    Ok((n, messages, consumers)) => {
                        let mut buf = [0u8; 256];
                        let len = pack(&mut buf, &[n.as_bytes()]).unwrap_or(0);
                        answer(b, reply, Answer::Ok { a: messages as u64, b: consumers as u64, c: 0, d: 0, name: &buf[..len] });
                    }
                    Err(code) => answer(b, reply, refused(code)),
                }
            }
            None => answer(b, reply, syntax),
        },
        Request::Bind { names } => match unpack::<3>(names) {
            Some([q, e, k]) => {
                let r = b.bind(owner, q, e, k);
                done(b, reply, r);
            }
            None => answer(b, reply, syntax),
        },
        Request::Unbind { names } => match unpack::<3>(names) {
            Some([q, e, k]) => {
                let r = b.unbind(owner, q, e, k);
                done(b, reply, r);
            }
            None => answer(b, reply, syntax),
        },
        Request::Purge { names } => match unpack::<1>(names) {
            Some([q]) => match b.purge(owner, q, &mut s.outs) {
                Ok(n) => ok(b, reply, n as u64),
                Err(code) => answer(b, reply, refused(code)),
            },
            None => answer(b, reply, syntax),
        },
        Request::DeleteQueue { flags, names } => match unpack::<1>(names) {
            Some([q]) => match b.delete_queue(owner, q, flags & DELETE_IF_UNUSED != 0, flags & DELETE_IF_EMPTY != 0, &mut s.outs) {
                Ok(n) => ok(b, reply, n as u64),
                Err(code) => answer(b, reply, refused(code)),
            },
            None => answer(b, reply, syntax),
        },
        Request::Consume { channel, exclusive, names } => match unpack::<2>(names) {
            Some([q, t]) => match b.consume(owner, ch(channel), q, t, exclusive != 0) {
                Ok((id, tag)) => {
                    let mut buf = [0u8; 256];
                    let len = pack(&mut buf, &[tag.as_bytes()]).unwrap_or(0);
                    answer(b, reply, Answer::Ok { a: id as u64, b: 0, c: 0, d: 0, name: &buf[..len] });
                }
                Err(code) => answer(b, reply, refused(code)),
            },
            None => answer(b, reply, syntax),
        },
        Request::Cancel { channel, names } => match unpack::<1>(names) {
            Some([t]) => {
                let id = b.cancel(owner, ch(channel), t, &mut s.outs).map_or(NONE, |i| i as u64);
                ok(b, reply, id);
            }
            None => answer(b, reply, syntax),
        },
        Request::Publish { channel, handle } => {
            let h = Handle(handle as u32);
            let Some(meta) = STORE.meta(h) else { return answer(b, reply, syntax) };
            let persistent = amqp::wire::delivery_mode(meta.properties) == Some(2);
            let _ = channel;
            match b.publish_with(meta.exchange, meta.key, h, persistent) {
                Ok((n, _)) => ok(b, reply, n as u64),
                Err(PublishError::Full) => answer(b, reply, Answer::Refused { code: FULL }),
                Err(PublishError::Code(code)) => answer(b, reply, refused(code)),
            }
        }
        Request::Get { channel, names } => match unpack::<1>(names) {
            Some([q]) => match b.get(owner, ch(channel), q) {
                Ok(Some(g)) => answer(b, reply, Answer::Ok { a: g.tag, b: g.handle.0 as u64, c: g.redelivered as u64, d: g.remaining as u64, name: &[] }),
                Ok(None) => answer(b, reply, Answer::Empty {}),
                Err(code) => answer(b, reply, refused(code)),
            },
            None => answer(b, reply, syntax),
        },
        Request::Recover { channel } => {
            let r = b.recover(owner, ch(channel), &mut s.outs);
            done(b, reply, r);
        }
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
            ok(b, reply, 0);
        }
    }
}
