//! The trace service's `#snapshot` (the system monitor): what the kernel
//! knows about harts, domains and recent message flows, as one payload.
//!
//! The kernel writes it and user code reads it, so the layout lives here,
//! with a writer and a reader that the host tests check against each
//! other. Every field is little-endian; the payload is at most
//! [`crate::PAYLOAD_MAX`] bytes:
//!
//! * a [`Header`] ([`HEADER`] bytes),
//! * `harts` × [`Hart`] ([`HART`] bytes each),
//! * `flows` × [`Flow`] ([`FLOW`] bytes each), only in the part whose
//!   `first` is 0,
//! * `domains` × [`Domain`] ([`DOMAIN`] bytes each): the domains from
//!   number `first` on, in the order of their ids, the kernel's own
//!   actors first as domain 0.
//!
//! Not every domain fits one payload: ask again with `first` set to the
//! next domain until `first + domains` reaches `domains_total`.

/// The badge on the capability to the trace service that the root actor
/// gives the monitor app: it may `#snapshot`, nothing else (any badge
/// does that; this one names it).
pub const OBSERVER: u64 = 1 << 63 | 0x0b5e;

/// Bytes of the header, a hart, a flow and a domain record.
pub const HEADER: usize = 32;
pub const HART: usize = 16;
pub const FLOW: usize = 12;
pub const DOMAIN: usize = 64;
/// Bytes of a domain's name (shorter names end with a zero byte).
pub const NAME: usize = 12;
/// The layout's version, in the header. Version 2 added each domain's
/// [`grant`] bits (a domain record grew from 60 to 64 bytes).
pub const VERSION: u8 = 2;
/// Flows reported at most, the busiest first.
pub const MAX_FLOWS: usize = 24;
/// The domain id the kernel's own actors are reported under.
pub const KERNEL: u32 = 0;
/// The sender of interrupts and alarms in a flow.
pub const INTERRUPTS: u32 = u32::MAX;

/// Header flags.
pub const RECORDING: u8 = 1;

/// Domain flags.
pub const SUSPENDED: u16 = 1;
pub const TRACED: u16 = 2;
pub const BANKER: u16 = 4;
pub const DEAD: u16 = 8;

/// What the root actor granted a program it ran from the disk, by its
/// manifest (`protocols::manifest`): a domain's `grants`. Root tells the
/// kernel with the spawn actor's `#granted` (which needs BANK); domains
/// it did not start that way have 0.
pub mod grant {
    /// A program root ran (`#run`): it has its console and the rest of
    /// these bits. Without it, the other bits mean nothing.
    pub const RUN: u32 = 1 << 31;
    pub const WORKERS: u32 = 1;
    pub const TIMER: u32 = 1 << 1;
    pub const WINDOW: u32 = 1 << 2;
    pub const SHELLS: u32 = 1 << 3;
    pub const OBSERVE: u32 = 1 << 4;
    pub const DATA: u32 = 1 << 5;
    /// `service net`.
    pub const NET: u32 = 1 << 6;
    /// `listen PORT`.
    pub const LISTEN: u32 = 1 << 7;
    /// `service amqp`.
    pub const AMQP: u32 = 1 << 10;
    /// `provide NAME`.
    pub const PROVIDE: u32 = 1 << 11;
    /// How many `dir` lines (0 to 3).
    pub const DIRS_SHIFT: u32 = 8;
    pub const DIRS_MASK: u32 = 3 << DIRS_SHIFT;

    /// The names of the bits in `g`, in order (`dir` once per directory),
    /// without `console`, which every program has.
    pub fn each(g: u32, mut f: impl FnMut(&'static str)) {
        for (bit, name) in [(WORKERS, "workers"), (TIMER, "timer"), (WINDOW, "window"), (SHELLS, "shells"), (OBSERVE, "observe"), (DATA, "data"), (NET, "net"), (LISTEN, "listen"), (AMQP, "amqp"), (PROVIDE, "provide")] {
            if g & bit != 0 {
                f(name);
            }
        }
        for _ in 0..(g & DIRS_MASK) >> DIRS_SHIFT {
            f("dir");
        }
    }
}

/// `cpu_left`, `pages_left` and `kmem_left` of a domain with no budget.
pub const UNLIMITED: u64 = u64::MAX;
pub const UNLIMITED32: u32 = u32::MAX;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Header {
    pub version: u8,
    pub flags: u8,
    pub harts: u8,
    pub flows: u8,
    /// Domains there are, the kernel's included.
    pub domains_total: u16,
    /// The first domain in this part and how many it holds.
    pub first: u16,
    pub domains: u16,
    /// Actor slots in use.
    pub actors: u16,
    /// Timer ticks now, and per second.
    pub now: u64,
    pub timebase: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Hart {
    /// Ticks spent in user handlers since boot.
    pub busy: u64,
    /// Messages delivered since boot.
    pub delivered: u64,
}

/// Messages from one domain to another seen in the trace rings since the
/// last snapshot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Flow {
    pub from: u32,
    pub to: u32,
    pub count: u32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Domain {
    pub id: u32,
    pub actors: u16,
    pub flags: u16,
    /// Messages waiting in all its actors' mailboxes, and in the fullest.
    pub queued: u32,
    pub deepest: u32,
    /// CPU ticks used since it was made, and left in its budget
    /// ([`UNLIMITED`] for none).
    pub cpu_used: u64,
    pub cpu_left: u64,
    /// Pages mapped, and pages its budget still allows.
    pub pages: u32,
    pub pages_left: u32,
    /// Bytes of kernel memory in flight, and its quota.
    pub kmem_used: u32,
    pub kmem_quota: u32,
    pub name: [u8; NAME],
    /// What root granted it ([`grant`] bits; 0 for a service it started
    /// itself, or any other domain).
    pub grants: u32,
}

impl Domain {
    /// The name, up to its first zero byte (empty if none was given or it
    /// is not UTF-8).
    pub fn name(&self) -> &str {
        let n = self.name.iter().position(|&b| b == 0).unwrap_or(NAME);
        core::str::from_utf8(&self.name[..n]).unwrap_or("")
    }
}

/// A name cut to [`NAME`] bytes.
pub fn name_bytes(s: &[u8]) -> [u8; NAME] {
    let mut n = [0; NAME];
    let len = s.len().min(NAME);
    n[..len].copy_from_slice(&s[..len]);
    n
}

/// Domains that fit a part with `harts` harts and `flows` flows.
pub const fn room(harts: usize, flows: usize) -> usize {
    (crate::PAYLOAD_MAX - HEADER - harts * HART - flows * FLOW) / DOMAIN
}

/// Writes a snapshot into a buffer, in order: header, harts, flows,
/// domains.
pub struct Writer<'a> {
    buf: &'a mut [u8],
    at: usize,
}

impl<'a> Writer<'a> {
    pub fn new(buf: &'a mut [u8], h: &Header) -> Writer<'a> {
        let mut w = Writer { buf, at: 0 };
        w.u8(h.version);
        w.u8(h.flags);
        w.u8(h.harts);
        w.u8(h.flows);
        w.u16(h.domains_total);
        w.u16(h.first);
        w.u16(h.domains);
        w.u16(h.actors);
        w.u32(0);
        w.u64(h.now);
        w.u64(h.timebase);
        w
    }

    fn put(&mut self, b: &[u8]) {
        self.buf[self.at..self.at + b.len()].copy_from_slice(b);
        self.at += b.len();
    }
    fn u8(&mut self, v: u8) {
        self.put(&[v]);
    }
    fn u16(&mut self, v: u16) {
        self.put(&v.to_le_bytes());
    }
    fn u32(&mut self, v: u32) {
        self.put(&v.to_le_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.put(&v.to_le_bytes());
    }

    pub fn hart(&mut self, h: &Hart) {
        self.u64(h.busy);
        self.u64(h.delivered);
    }

    pub fn flow(&mut self, f: &Flow) {
        self.u32(f.from);
        self.u32(f.to);
        self.u32(f.count);
    }

    pub fn domain(&mut self, d: &Domain) {
        self.u32(d.id);
        self.u16(d.actors);
        self.u16(d.flags);
        self.u32(d.queued);
        self.u32(d.deepest);
        self.u64(d.cpu_used);
        self.u64(d.cpu_left);
        self.u32(d.pages);
        self.u32(d.pages_left);
        self.u32(d.kmem_used);
        self.u32(d.kmem_quota);
        self.put(&d.name);
        self.u32(d.grants);
    }

    /// Bytes written.
    pub fn len(&self) -> usize {
        self.at
    }

    pub fn is_empty(&self) -> bool {
        self.at == 0
    }
}

/// A snapshot read back from its payload.
#[derive(Clone, Copy, Debug)]
pub struct Reader<'a> {
    pub header: Header,
    buf: &'a [u8],
}

fn u16_at(b: &[u8], i: usize) -> u16 {
    u16::from_le_bytes([b[i], b[i + 1]])
}
fn u32_at(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]])
}
fn u64_at(b: &[u8], i: usize) -> u64 {
    u64::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3], b[i + 4], b[i + 5], b[i + 6], b[i + 7]])
}

impl<'a> Reader<'a> {
    /// The header, if the payload is a snapshot of this version and as
    /// long as the header says.
    pub fn new(buf: &'a [u8]) -> Option<Reader<'a>> {
        if buf.len() < HEADER || buf[0] != VERSION {
            return None;
        }
        let header = Header {
            version: buf[0],
            flags: buf[1],
            harts: buf[2],
            flows: buf[3],
            domains_total: u16_at(buf, 4),
            first: u16_at(buf, 6),
            domains: u16_at(buf, 8),
            actors: u16_at(buf, 10),
            now: u64_at(buf, 16),
            timebase: u64_at(buf, 24),
        };
        let len = HEADER + header.harts as usize * HART + header.flows as usize * FLOW + header.domains as usize * DOMAIN;
        (buf.len() >= len).then_some(Reader { header, buf })
    }

    pub fn hart(&self, i: usize) -> Hart {
        let at = HEADER + i * HART;
        Hart { busy: u64_at(self.buf, at), delivered: u64_at(self.buf, at + 8) }
    }

    pub fn flow(&self, i: usize) -> Flow {
        let at = HEADER + self.header.harts as usize * HART + i * FLOW;
        Flow { from: u32_at(self.buf, at), to: u32_at(self.buf, at + 4), count: u32_at(self.buf, at + 8) }
    }

    pub fn domain(&self, i: usize) -> Domain {
        let b = self.buf;
        let at = HEADER + self.header.harts as usize * HART + self.header.flows as usize * FLOW + i * DOMAIN;
        let mut name = [0; NAME];
        name.copy_from_slice(&b[at + 48..at + 48 + NAME]);
        Domain {
            id: u32_at(b, at),
            actors: u16_at(b, at + 4),
            flags: u16_at(b, at + 6),
            queued: u32_at(b, at + 8),
            deepest: u32_at(b, at + 12),
            cpu_used: u64_at(b, at + 16),
            cpu_left: u64_at(b, at + 24),
            pages: u32_at(b, at + 32),
            pages_left: u32_at(b, at + 36),
            kmem_used: u32_at(b, at + 40),
            kmem_quota: u32_at(b, at + 44),
            name,
            grants: u32_at(b, at + 60),
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;

    #[test]
    fn a_snapshot_reads_back_as_written() {
        let mut buf = [0u8; crate::PAYLOAD_MAX];
        let h = Header { version: VERSION, flags: RECORDING, harts: 2, flows: 1, domains_total: 40, first: 0, domains: 2, actors: 77, now: 123_456, timebase: 10_000_000 };
        let mut w = Writer::new(&mut buf, &h);
        w.hart(&Hart { busy: 5, delivered: 6 });
        w.hart(&Hart { busy: 7, delivered: 8 });
        w.flow(&Flow { from: INTERRUPTS, to: 3, count: 9 });
        let k = Domain { id: KERNEL, actors: 9, name: name_bytes(b"kernel"), cpu_left: UNLIMITED, pages_left: UNLIMITED32, kmem_quota: UNLIMITED32, ..Default::default() };
        let d = Domain { id: 12, actors: 2, flags: SUSPENDED | BANKER, queued: 3, deepest: 2, cpu_used: 1 << 40, cpu_left: 99, pages: 40, pages_left: 10, kmem_used: 4096, kmem_quota: 1 << 20, name: name_bytes(b"a-long-domain-name"), grants: grant::RUN | grant::DATA | 2 << grant::DIRS_SHIFT };
        w.domain(&k);
        w.domain(&d);
        let len = w.len();
        assert_eq!(len, HEADER + 2 * HART + FLOW + 2 * DOMAIN);
        let r = Reader::new(&buf[..len]).unwrap();
        assert_eq!(r.header, h);
        assert_eq!(r.hart(1), Hart { busy: 7, delivered: 8 });
        assert_eq!(r.flow(0), Flow { from: INTERRUPTS, to: 3, count: 9 });
        assert_eq!(r.domain(0), k);
        assert_eq!(r.domain(1), d);
        assert_eq!(r.domain(0).name(), "kernel");
        assert_eq!(r.domain(1).name(), "a-long-domai");
        assert!(Reader::new(&buf[..len - 1]).is_none(), "a short payload is refused");
        let mut names = std::vec::Vec::new();
        grant::each(r.domain(1).grants, |n| names.push(n));
        assert_eq!(names, ["data", "dir", "dir"]);
        buf[0] = 1;
        assert!(Reader::new(&buf[..len]).is_none(), "an older version is refused");
    }

    #[test]
    fn a_part_fits_a_payload() {
        assert!(HEADER + 8 * HART + MAX_FLOWS * FLOW + room(8, MAX_FLOWS) * DOMAIN <= crate::PAYLOAD_MAX);
        assert!(room(8, MAX_FLOWS) >= 20, "{}", room(8, MAX_FLOWS));
    }
}
