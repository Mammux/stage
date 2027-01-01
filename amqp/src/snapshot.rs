//! A broker snapshot for durable state: durable exchanges, queues and
//! bindings, persistent messages and their queue entries (including
//! unacknowledged deliveries, requeued on recovery).
//!
//! The format is little-endian: a magic/version word, the serial, four
//! counts (exchanges, queues, bindings, messages), then exchanges, queues,
//! bindings, messages (each with its exchange, key, properties and body),
//! and finally one entry list per durable queue. Ids are the original
//! store chunk index plus one; the receiver remaps them to the handles it
//! allocates.

use crate::broker::{Binding, Broker, Exchange, Kind, Out, Queue, MAX_BINDINGS, MAX_EXCHANGES, MAX_QUEUES, NIL, QUEUE};
use crate::store::{Handle, Store, StoreError};
use crate::wire;

const MAGIC: &[u8; 8] = b"STAMQP\x00\x01";
const INVALID: Handle = Handle(u32::MAX);

/// Why a snapshot could not be made or read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SnapshotError {
    /// The output buffer is too small.
    TooBig,
    /// The input is damaged or inconsistent.
    Malformed,
    /// The store could not allocate a recovered message.
    Store(StoreError),
}

struct Enc<'a> {
    buf: &'a mut [u8],
    pos: usize,
}

impl Enc<'_> {
    fn put(&mut self, b: &[u8]) -> Result<(), SnapshotError> {
        let end = self.pos.checked_add(b.len()).ok_or(SnapshotError::TooBig)?;
        if end > self.buf.len() {
            return Err(SnapshotError::TooBig);
        }
        self.buf[self.pos..end].copy_from_slice(b);
        self.pos = end;
        Ok(())
    }
    fn u8(&mut self, v: u8) -> Result<(), SnapshotError> {
        self.put(&[v])
    }
    fn u16(&mut self, v: u16) -> Result<(), SnapshotError> {
        self.put(&v.to_le_bytes())
    }
    fn u32(&mut self, v: u32) -> Result<(), SnapshotError> {
        self.put(&v.to_le_bytes())
    }
    fn u64(&mut self, v: u64) -> Result<(), SnapshotError> {
        self.put(&v.to_le_bytes())
    }
    fn bytes(&mut self, b: &[u8]) -> Result<(), SnapshotError> {
        if b.len() > u16::MAX as usize {
            return Err(SnapshotError::TooBig);
        }
        self.u16(b.len() as u16)?;
        self.put(b)
    }
}

struct Dec<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Dec<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], SnapshotError> {
        let end = self.pos.checked_add(n).ok_or(SnapshotError::Malformed)?;
        if end > self.buf.len() {
            return Err(SnapshotError::Malformed);
        }
        let s = &self.buf[self.pos..end];
        self.pos = end;
        Ok(s)
    }
    fn u8(&mut self) -> Result<u8, SnapshotError> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<u16, SnapshotError> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().unwrap()))
    }
    fn u32(&mut self) -> Result<u32, SnapshotError> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn u64(&mut self) -> Result<u64, SnapshotError> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    fn bytes(&mut self) -> Result<&'a [u8], SnapshotError> {
        let n = self.u16()? as usize;
        self.take(n)
    }
}

fn mark(map: &mut [Handle], h: Handle, count: &mut u32) {
    let c = h.chunk();
    if c < map.len() && map[c] == INVALID {
        map[c] = h;
        *count += 1;
    }
}

fn kind_code(k: Kind) -> u8 {
    match k {
        Kind::Direct => 1,
        Kind::Fanout => 2,
        Kind::Topic => 3,
    }
}

fn kind_from(c: u8) -> Option<Kind> {
    match c {
        1 => Some(Kind::Direct),
        2 => Some(Kind::Fanout),
        3 => Some(Kind::Topic),
        _ => None,
    }
}

/// Write the durable state of `b`, with message bodies from `store`, into
/// `out`; `map` is scratch of `M` entries.
pub fn save<const M: usize>(b: &Broker<M>, store: &Store<M>, out: &mut [u8], map: &mut [Handle]) -> Result<usize, SnapshotError> {
    if map.len() < M {
        return Err(SnapshotError::Malformed);
    }
    let map = &mut map[..M];
    map.fill(INVALID);
    let mut nm = 0u32;
    // Collect every persistent message referenced by a durable queue or
    // an unacknowledged delivery from one.
    for q in 0..MAX_QUEUES {
        let qu = b.queues[q];
        if !qu.used || !qu.durable {
            continue;
        }
        let mut e = qu.head;
        while e != NIL {
            let en = b.entries[e as usize];
            if en.persistent && store.meta(en.handle).is_some() {
                mark(map, en.handle, &mut nm);
            }
            e = en.next;
        }
    }
    for o in 0..crate::broker::MAX_OWNERS {
        for c in 0..crate::broker::MAX_CHANNELS {
            let mut u = b.chans[o][c].head;
            while u != NIL {
                let un = b.unacked[u as usize];
                let q = un.queue as usize;
                if un.persistent
                    && q < MAX_QUEUES
                    && b.queues[q].used
                    && b.queues[q].durable
                    && b.queues[q].gen == un.queue_gen
                    && store.meta(un.handle).is_some()
                {
                    mark(map, un.handle, &mut nm);
                }
                u = un.next;
            }
        }
    }
    let ne = b.exchanges.iter().filter(|e| e.used && !e.builtin && e.durable).count() as u32;
    let nq = b.queues.iter().filter(|q| q.used && q.durable).count() as u32;
    let nb = b
        .bindings
        .iter()
        .filter(|x| {
            x.used
                && (x.exchange as usize) < MAX_EXCHANGES
                && (x.queue as usize) < MAX_QUEUES
                && b.exchanges[x.exchange as usize].durable
                && b.queues[x.queue as usize].durable
        })
        .count() as u32;
    let mut e = Enc { buf: out, pos: 0 };
    e.put(MAGIC)?;
    e.u64(b.serial)?;
    e.u32(ne)?;
    e.u32(nq)?;
    e.u32(nb)?;
    e.u32(nm)?;
    for x in b.exchanges.iter().filter(|e| e.used && !e.builtin && e.durable) {
        e.u8(kind_code(x.kind))?;
        e.bytes(x.name.as_bytes())?;
    }
    for q in b.queues.iter().filter(|q| q.used && q.durable) {
        e.bytes(q.name.as_bytes())?;
    }
    for x in b.bindings.iter().filter(|x| {
        x.used
            && (x.exchange as usize) < MAX_EXCHANGES
            && (x.queue as usize) < MAX_QUEUES
            && b.exchanges[x.exchange as usize].durable
            && b.queues[x.queue as usize].durable
    }) {
        e.bytes(b.queues[x.queue as usize].name.as_bytes())?;
        e.bytes(b.exchanges[x.exchange as usize].name.as_bytes())?;
        e.bytes(x.key.as_bytes())?;
    }
    for (chunk, &h) in map.iter().enumerate() {
        if h == INVALID {
            continue;
        }
        let meta = store.meta(h).ok_or(SnapshotError::Malformed)?;
        e.u32(chunk as u32 + 1)?;
        e.bytes(meta.exchange)?;
        e.bytes(meta.key)?;
        e.bytes(meta.properties)?;
        e.u32(meta.body_len as u32)?;
        let before = e.pos;
        for piece in store.body(h) {
            e.put(piece)?;
        }
        if e.pos - before != meta.body_len {
            return Err(SnapshotError::Malformed);
        }
    }
    for q in 0..MAX_QUEUES {
        let qu = b.queues[q];
        if !qu.used || !qu.durable {
            continue;
        }
        let mut n = 0u32;
        let mut en = qu.head;
        while en != NIL {
            let x = b.entries[en as usize];
            if x.persistent && x.handle.chunk() < M && map[x.handle.chunk()] != INVALID {
                n += 1;
            }
            en = x.next;
        }
        for o in 0..crate::broker::MAX_OWNERS {
            for c in 0..crate::broker::MAX_CHANNELS {
                let mut u = b.chans[o][c].head;
                while u != NIL {
                    let un = b.unacked[u as usize];
                    if un.persistent && un.queue as usize == q && un.queue_gen == qu.gen && un.handle.chunk() < M && map[un.handle.chunk()] != INVALID {
                        n += 1;
                    }
                    u = un.next;
                }
            }
        }
        e.u32(n)?;
        let mut en = qu.head;
        while en != NIL {
            let x = b.entries[en as usize];
            if x.persistent && x.handle.chunk() < M && map[x.handle.chunk()] != INVALID {
                e.u32(x.handle.chunk() as u32 + 1)?;
                e.u8(x.redelivered as u8)?;
            }
            en = x.next;
        }
        for o in 0..crate::broker::MAX_OWNERS {
            for c in 0..crate::broker::MAX_CHANNELS {
                let mut u = b.chans[o][c].head;
                while u != NIL {
                    let un = b.unacked[u as usize];
                    if un.persistent && un.queue as usize == q && un.queue_gen == qu.gen && un.handle.chunk() < M && map[un.handle.chunk()] != INVALID {
                        e.u32(un.handle.chunk() as u32 + 1)?;
                        e.u8(1)?;
                    }
                    u = un.next;
                }
            }
        }
    }
    Ok(e.pos)
}

fn load_inner<const M: usize>(b: &mut Broker<M>, store: &Store<M>, data: &[u8], map: &mut [Handle]) -> Result<(), SnapshotError> {
    let mut d = Dec { buf: data, pos: 0 };
    if d.take(8)? != MAGIC {
        return Err(SnapshotError::Malformed);
    }
    b.init();
    b.serial = d.u64()?;
    let (ne, nq, nb, nm) = (d.u32()? as usize, d.u32()? as usize, d.u32()? as usize, d.u32()? as usize);
    if ne > MAX_EXCHANGES || nq > MAX_QUEUES || nb > MAX_BINDINGS || nm > M {
        return Err(SnapshotError::Malformed);
    }
    for _ in 0..ne {
        let kind = kind_from(d.u8()?).ok_or(SnapshotError::Malformed)?;
        let name = d.bytes()?;
        let name = crate::broker::Name::new(name).ok_or(SnapshotError::Malformed)?;
        if b.exchanges.iter().any(|x| x.used && x.name == name) {
            return Err(SnapshotError::Malformed);
        }
        let slot = b.exchanges.iter().position(|x| !x.used).ok_or(SnapshotError::Malformed)?;
        b.exchanges[slot] = Exchange { used: true, builtin: false, durable: true, kind, name };
    }
    let mut qslots = [0u16; MAX_QUEUES];
    for k in 0..nq {
        let name = d.bytes()?;
        let name = crate::broker::Name::new(name).ok_or(SnapshotError::Malformed)?;
        if b.queues.iter().any(|x| x.used && x.name == name) {
            return Err(SnapshotError::Malformed);
        }
        let slot = b.queues.iter().position(|x| !x.used).ok_or(SnapshotError::Malformed)?;
        b.queues[slot] = Queue { used: true, gen: (slot + 1) as u16, durable: true, name, ..QUEUE };
        qslots[k] = slot as u16;
    }
    for _ in 0..nb {
        let qname = d.bytes()?;
        let ename = d.bytes()?;
        let key = d.bytes()?;
        let q = b.queues.iter().position(|x| x.used && x.name.as_bytes() == qname).ok_or(SnapshotError::Malformed)?;
        let ex = b.exchanges.iter().position(|x| x.used && x.name.as_bytes() == ename).ok_or(SnapshotError::Malformed)?;
        let key = crate::broker::Name::new(key).ok_or(SnapshotError::Malformed)?;
        if b.bindings.iter().any(|x| x.used && x.exchange as usize == ex && x.queue as usize == q && x.key == key) {
            continue;
        }
        let slot = b.bindings.iter().position(|x| !x.used).ok_or(SnapshotError::Malformed)?;
        b.bindings[slot] = Binding { used: true, exchange: ex as u16, queue: q as u16, key };
    }
    for _ in 0..nm {
        let id = d.u32()? as usize;
        if id == 0 || id > M || map[id - 1] != INVALID {
            return Err(SnapshotError::Malformed);
        }
        let exchange = d.bytes()?;
        let key = d.bytes()?;
        let properties = d.bytes()?;
        let body_len = d.u32()? as usize;
        let body = d.take(body_len)?;
        if wire::delivery_mode(properties) != Some(2) {
            return Err(SnapshotError::Malformed);
        }
        let mut w = store.begin(exchange, key, properties, body_len).map_err(SnapshotError::Store)?;
        if w.write(body) != body_len {
            return Err(SnapshotError::Malformed);
        }
        let h = w.finish().ok_or(SnapshotError::Malformed)?;
        map[id - 1] = h;
    }
    for k in 0..nq {
        let q = qslots[k] as usize;
        let n = d.u32()? as usize;
        if b.entries_used as usize + n > crate::broker::ENTRIES {
            return Err(SnapshotError::Malformed);
        }
        for _ in 0..n {
            let id = d.u32()? as usize;
            let redelivered = d.u8()? != 0;
            if id == 0 || id > M || map[id - 1] == INVALID {
                return Err(SnapshotError::Malformed);
            }
            let h = map[id - 1];
            b.push_entry(q, h, redelivered, true);
            let c = h.chunk();
            b.refs[c] = b.refs[c].saturating_add(1);
        }
    }
    if d.pos != data.len() {
        return Err(SnapshotError::Malformed);
    }
    b.durable_dirty = false;
    Ok(())
}

/// Replace `b` with the state in `data` (`b` must have been cleared with
/// `out` first). On a malformed snapshot, `b` is left empty and any store
/// handles it allocated are freed.
pub fn load<const M: usize>(b: &mut Broker<M>, store: &Store<M>, data: &[u8], map: &mut [Handle], out: &mut impl Out) -> Result<(), SnapshotError> {
    if map.len() < M {
        return Err(SnapshotError::Malformed);
    }
    let map = &mut map[..M];
    map.fill(INVALID);
    match load_inner(b, store, data, map) {
        Ok(()) => Ok(()),
        Err(e) => {
            b.init();
            for &h in map.iter() {
                if h != INVALID {
                    out.free(h);
                }
            }
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::broker::Owner;
    use std::boxed::Box;
    use std::vec::Vec;

    #[derive(Default)]
    struct Rec {
        delivered: Vec<(Owner, u16, u16, u64, Handle, bool)>,
        freed: Vec<Handle>,
    }

    impl Out for Rec {
        fn deliver(&mut self, owner: Owner, channel: u16, consumer: u16, tag: u64, handle: Handle, redelivered: bool) -> bool {
            self.delivered.push((owner, channel, consumer, tag, handle, redelivered));
            true
        }
        fn free(&mut self, handle: Handle) {
            self.freed.push(handle);
        }
        fn cancelled(&mut self, _: Owner, _: u16, _: u16) {}
    }

    fn broker<const N: usize>() -> Box<Broker<N>> {
        let mut b: Box<Broker<N>> = unsafe {
            let layout = std::alloc::Layout::new::<Broker<N>>();
            let p = std::alloc::alloc_zeroed(layout) as *mut Broker<N>;
            Box::from_raw(p)
        };
        b.init();
        b
    }

    fn store<const N: usize>() -> Box<Store<N>> {
        let s = Box::new(Store::new());
        s.init();
        s
    }

    fn message(store: &Store<64>, text: &[u8], persistent: bool) -> Handle {
        // Properties: delivery mode flag 0x10, then mode 2 (persistent) or
        // no property flags for non-persistent.
        let props: &[u8] = if persistent { &[0x10, 0, 2] } else { &[0, 0] };
        let mut w = store.begin(b"", b"q", props, text.len()).unwrap();
        w.write(text);
        w.finish().unwrap()
    }

    #[test]
    fn durable_state_round_trips() {
        let s = store::<64>();
        let mut b = broker::<64>();
        b.declare_exchange_with(b"ex", b"topic", false, true).unwrap();
        b.declare_exchange(b"volatile", b"direct", false).unwrap();
        b.declare_queue_with(0, b"q", false, true, false, false).unwrap();
        b.declare_queue(0, b"temp", false, false, false).unwrap();
        b.bind(0, b"q", b"ex", b"a.#").unwrap();
        b.bind(0, b"q", b"volatile", b"k").unwrap();
        let one = message(&s, b"one", true);
        let two = message(&s, b"two", true);
        let loose = message(&s, b"loose", false);
        assert_eq!(b.publish_with(b"ex", b"a.b", one, true), Ok((1, true)));
        assert_eq!(b.publish_with(b"", b"q", two, true), Ok((1, true)));
        assert_eq!(b.publish_with(b"", b"q", loose, false), Ok((1, false)));
        // Deliver one persistent message without acknowledging it.
        b.open_channel(1, 1).unwrap();
        b.consume(1, 1, b"q", b"c", false).unwrap();
        let mut out = Rec::default();
        b.pump(1, &mut out);
        assert_eq!(out.delivered.len(), 1);
        let mut buf = [0u8; 2048];
        let mut map = [INVALID; 64];
        let n = save(&b, &s, &mut buf, &mut map).unwrap();
        let saved = buf[..n].to_vec();
        let mut old = Rec::default();
        b.clear(&mut old);
        let mut restored = [INVALID; 64];
        let mut rec = Rec::default();
        load(&mut b, &s, &saved, &mut restored, &mut rec).unwrap();
        assert_eq!(b.queue_count(), 1);
        // The durable exchange and binding survived; the volatile ones did not.
        assert_eq!(b.publish_with(b"ex", b"a.c", message(&s, b"three", true), true), Ok((1, true)));
        assert_eq!(b.bind(0, b"q", b"volatile", b"k"), Err(crate::wire::code::NOT_FOUND));
        let (q, messages, _) = b.declare_queue(0, b"q", true, false, false).unwrap();
        assert_eq!((q.as_bytes(), messages), (&b"q"[..], 3));
        assert_eq!(b.declare_queue(0, b"temp", true, false, false).err(), Some(crate::wire::code::NOT_FOUND));
        // Unacked persistent came back, non-persistent did not, bodies intact.
        b.open_channel(1, 1).unwrap();
        let mut got = Vec::new();
        while let Some(g) = b.get(1, 1, b"q").unwrap() {
            let meta = s.meta(g.handle).unwrap();
            let body: Vec<u8> = s.body(g.handle).flatten().copied().collect();
            got.push((g.redelivered, meta.body_len, body));
        }
        assert_eq!(got.len(), 3);
        assert!(got.iter().any(|(_, _, b)| b == b"one"));
        assert!(got.iter().any(|(_, _, b)| b == b"two"));
        assert!(got.iter().any(|(_, _, b)| b == b"three"));
        assert!(got.iter().all(|(_, _, b)| b != b"loose"));
        assert_eq!(got.iter().filter(|(redelivered, _, _)| *redelivered).count(), 1);
    }
}
