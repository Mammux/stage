//! The TCP/IP stack: one actor in its own domain, between the virtio-net
//! driver and its clients.
//!
//! One static address on QEMU's user network (10.0.2.15/24, gateway
//! 10.0.2.2). ARP with a small cache, IPv4 without fragments or options,
//! ICMP echo both ways, UDP, and TCP for many connections (`tcp.rs`):
//! passive open with SYN cookies, a hash table of up to 16,384
//! connections, a timer wheel, measured retransmission timeouts, fast
//! retransmit and a congestion window.
//!
//! Setup from the root actor: `#fring_attach` with the frame ring shared
//! with the driver, `#start(timebase_hz, mac, shard)` with caps
//! [driver, timer], then `#grant` with caps [a capability to this actor,
//! the spawn actor to watch holders], from which connection capabilities
//! are minted.
//!
//! The stack runs as one shard per hart (web server design, step 4), each
//! this program in a domain of its own with its own tables. The driver
//! steers every port-80 connection to one shard by a hash of its address
//! and port, and everything else to shard 0, which serves the message API
//! below (and so `echod`, `ping` and UDP). Every shard sees ARP and learns
//! the gateway's address itself; shard 0 answers.
//!
//! Clients:
//! - `#listen(port, credit)` with caps [listener]: TCP connections to
//!   `port` are offered to the listener as `#accepted(conn, ip, port,
//!   badge)` with caps [connection]. The connection capability is badged,
//!   so whatever the client sends through it names the connection:
//!   `#write` with a payload, `#read(n)`, `#close`. The listener gets
//!   `#data(conn, 0, badge)` with the bytes received, in order,
//!   `#sent(conn, n, badge)` when the peer has acknowledged `n` more bytes
//!   of what it wrote, and `#closed(conn, 0, badge)` when the peer has
//!   finished sending or the connection is gone. `badge` tells a reused
//!   connection number apart from its earlier owner.
//!
//!   Flow control is by credit, twice. Per connection: it starts with
//!   4 KiB, each `#data` uses some up, and `#read(n)` gives `n` back once
//!   the client has dealt with the bytes; the credit is the TCP window the
//!   stack offers. Per listener (`credit` above, 0 for no limit): each
//!   `#accepted`, `#data` and `#sent` uses one message of it and
//!   `#credit(port, n)` gives `n` back, so the listener's mailbox never
//!   fills; without credit the stack leaves the segment for the peer to
//!   send again. `#write` fails with `Full` if the connection already has
//!   16 KiB waiting; a client that writes only what it has been sent and
//!   returns credit on `#sent`, as the echo service does, never sees that.
//! - `#connect(ip, port)` with caps [holder] and a continuation: an
//!   active open (networked messages, step 1), from shard 0 only, since
//!   the driver steers every port but 80 there. The connection's events
//!   go to `holder` as for a routed connection (`#route` below), with
//!   route credit. The continuation gets `#ok(conn, ip, port, badge)`
//!   with the connection capability once the handshake is done, or
//!   `#error(Dead)` after a reset or five unanswered SYNs (31 s), or
//!   `#error(Full)` at once when 8 opens already wait. The holder is
//!   watched, so when its actor dies the connection is reset at once.
//! - `#bind(port)` with caps [listener]: UDP datagrams to `port` arrive as
//!   `#datagram(ip, src_port, dst_port)` with the data as payload;
//!   port 0 picks an ephemeral port (49152 and up) and the answer is
//!   `#ok(port)`. `#unbind(port)` releases one. `#sendto(ip, dst_port,
//!   src_port)` with a payload sends one; with a continuation it answers
//!   `#ok` or `#error`.
//! - `#resolve(ip, port)` with a host name payload: `#ok(ip)` with the
//!   first IPv4 address the DNS server at `ip:port` answers, or
//!   `#error(Dead)` when there is no answer or no A record, and
//!   `#error(Full)` with four questions already in flight.
//! - `#ping(ip)` with a continuation: an ICMP echo request; the answer is
//!   `#pong(seq, rtt_us)` or, after a second, `#timeout(seq)`.
//! - `#stats` with a continuation: `#netstats(frames_in, frames_out,
//!   icmp_echoes_answered, udp_datagrams << 32 | retransmissions,
//!   accepted << 32 | closed)`; `#tcpstats` (see `Stack::tcp_stats`);
//!   `#ringstats(rings, submissions, completions, wake-ups sent, receive
//!   chunks in use)`.
//! - `#attach_ring(port)` with caps [ring buffer, server]: see
//!   `tcp/rings.rs`.
//! - `#cache` through a ring's wake capability, with caps [a read-only
//!   buffer]: the server's file cache, for `WRITE_REF` (step 6).
//! - `#route` through a connection capability, with caps [holder]: the
//!   connection's `#data`, `#sent` and `#closed` go to `holder` from now
//!   on instead of the listener (SSH design, step 2), with 32 messages of
//!   credit of their own; the holder gives credit back with `#credit(0,
//!   n)` through the connection capability. Up to 255 routed connections
//!   at once (`Full` past that). `#routestats`: `(connections ever
//!   routed, routes in use, connections reset because their holder
//!   died)`.
//! - A client capability with the `STATS_BADGE` bit may only `#ping` and
//!   ask for statistics; anything else is refused with `BadCap`.
//! - A client capability with the `PROGRAM_BADGE` bit (what the root
//!   actor grants a program whose manifest lists `service("net")`) may
//!   `#connect`, `#ping`, `#bind`, `#unbind`, `#sendto` and `#resolve`,
//!   and have `tcp::OWNER_CONNS` connections open at once (`Full` past
//!   that; up to `tcp::MAX_OWNERS` such clients). A connection whose
//!   holder has died is reset at once (the stack watches the program's
//!   actor; an event that fails with `Dead` still catches a holder it
//!   could not watch). A program's UDP bindings belong to its badge: it
//!   may send only from its own bound port, binds ports 1024 and up (or 0
//!   for an ephemeral one), and a dead program's binding is taken over by
//!   the next `#bind` or datagram that finds it gone. With
//!   `LISTEN_BADGE` too (manifest `listen PORT`), it may also `#listen`
//!   and give `#credit` on the port in badge bits 32 to 47; the
//!   connections it accepts count against the same limit, and a dead
//!   program's listener gives the port up to the next `#listen`.
//! - `#lossy(n)`: for testing, throw away every `n`th TCP data segment
//!   this stack sends (0 turns it off), so retransmission has work to do.
#![no_std]
#![no_main]

use rt::abi::{kind, tag, CapSlot, Delivery, Error, Message, NO_CAP, REPLY_NEW};
use rt::println;

pub(crate) const MY_IP: u32 = 0x0a00_020f; // 10.0.2.15
const GATEWAY: u32 = 0x0a00_0202; // 10.0.2.2
const NETMASK: u32 = 0xffff_ff00;

const ETH_ARP: u16 = 0x0806;
const ETH_IP: u16 = 0x0800;
const PROTO_ICMP: u8 = 1;
pub(crate) const PROTO_TCP: u8 = 6;
const PROTO_UDP: u8 = 17;

const FRAME_MAX: usize = 1514;
const LISTENERS: usize = 16;
/// The DNS server on QEMU's user network, and the local port our
/// resolver sends from (kept out of program binds).
const DNS_SERVER: u32 = 0x0a00_0203;
const DNS_LOCAL: u16 = 53053;
const DNS_PENDING: usize = 4;
const DNS_TIMEOUT_MS: u64 = 3000;

/// The badge bit of a statistics-only client capability (SSH design,
/// step 2): `#ping`, `#stats` and the other `*stats` only. Root mints it
/// as `CLIENT | STATS_BADGE | n`; never on a connection capability.
pub const STATS_BADGE: u64 = 1 << 61;

/// The badge bit of a program's client capability (capability manifests,
/// `service("net")`): `#connect` and `#ping` only, with a limit on open
/// connections per badge. Root mints it as `CLIENT | PROGRAM_BADGE | n`
/// with a number of its own for each program.
pub const PROGRAM_BADGE: u64 = 1 << 60;

/// With `PROGRAM_BADGE`, the badge bit of a program that may also listen
/// (manifest `listen PORT`): `#listen` and `#credit` on the port in badge
/// bits 32 to 47 only. Root mints it as `CLIENT | PROGRAM_BADGE |
/// LISTEN_BADGE | port << 32 | n`.
pub const LISTEN_BADGE: u64 = 1 << 59;

/// Whether a program client with badge `b` may send `d`: `#connect`,
/// `#ping`, the program's own UDP operations and `#resolve`, and with
/// `LISTEN_BADGE`, `#listen` and `#credit` on its port.
fn program_may(b: u64, d: &Delivery) -> bool {
    let port = b >> 32 & 0xffff;
    [tag!("connect"), tag!("ping"), tag!("bind"), tag!("unbind"), tag!("sendto"), tag!("resolve")].contains(&d.tag)
        || (b & LISTEN_BADGE != 0 && (d.tag == tag!("listen") || d.tag == tag!("credit")) && d.data[0] == port)
}

fn program_badge(b: u64) -> bool {
    b & (tcp::CONN_BADGE | PROGRAM_BADGE) == PROGRAM_BADGE
}

#[derive(Clone, Copy)]
struct UdpBind {
    port: u16,
    cap: CapSlot,
    /// The program client badge that owns it, or 0 for the system's own.
    owner: u64,
}

const NO_UDP_BIND: UdpBind = UdpBind { port: 0, cap: NO_CAP, owner: 0 };

#[derive(Clone, Copy)]
struct DnsQuery {
    id: u16,
    reply: CapSlot,
    server: u32,
    server_port: u16,
}

const NO_DNS_QUERY: DnsQuery = DnsQuery { id: 0, reply: NO_CAP, server: 0, server_port: 0 };

struct Pending {
    next_hop: u32,
    len: usize,
    frame: [u8; FRAME_MAX],
}

struct Ping {
    reply: CapSlot,
    seq: u16,
    sent_at: u64,
}

pub(crate) struct Stack {
    driver: CapSlot,
    pub(crate) timer: CapSlot,
    pub(crate) me: CapSlot,
    pub(crate) timebase: u64,
    /// This shard's number (web server design, step 4): the driver steers
    /// each port-80 connection to one shard; shard 0 also gets everything
    /// else and serves the message API.
    shard: u64,
    mac: [u8; 6],
    arp: [(u32, [u8; 6]); 8],
    arp_next: usize,
    pending: Pending,
    udp_bind: [UdpBind; LISTENERS],
    udp_next: u16,
    dns: [DnsQuery; DNS_PENDING],
    dns_seq: u16,
    tcp: tcp::Tcp,
    ping: Option<Ping>,
    ping_seq: u16,
    ip_id: u16,
    // Counters.
    frames_in: u64,
    frames_out: u64,
    echoes: u64,
    datagrams: u64,
    /// Frames waiting for room at the driver: start and count in `BACKLOG`.
    backlog_head: usize,
    backlog_len: usize,
    tx_dropped: u64,
    /// Frames and messages sent in this handler run, and whether a `#more`
    /// to ourselves is on its way.
    sends: u32,
    more_pending: bool,
    /// Work stopped because the backlog filled: `#more` once it drains.
    more_after_flush: bool,
    /// The frame ring shared with the driver.
    fring: fring::FrameRing,
}

/// Frames waiting for a transmit chunk of the frame ring (length, bytes).
static mut BACKLOG: [(u16, [u8; FRAME_MAX]); 512] = [(0, [0; FRAME_MAX]); 512];
/// Past this many frames in the backlog, handler runs stop taking on new
/// work (submissions, timers) until it drains, so it never overflows.
const BACKLOG_PAUSE: usize = 32;

fn backlog() -> &'static mut [(u16, [u8; FRAME_MAX]); 512] {
    unsafe { &mut *core::ptr::addr_of_mut!(BACKLOG) }
}
mod fring;
mod tcp;

static mut S: Stack = Stack {
    driver: NO_CAP,
    timer: NO_CAP,
    me: NO_CAP,
    timebase: 10_000_000,
    shard: 0,
    mac: [0; 6],
    arp: [(0, [0; 6]); 8],
    arp_next: 0,
    pending: Pending { next_hop: 0, len: 0, frame: [0; FRAME_MAX] },
    udp_bind: [NO_UDP_BIND; LISTENERS],
    udp_next: 49152,
    dns: [NO_DNS_QUERY; DNS_PENDING],
    dns_seq: 1,
    tcp: tcp::Tcp::new(),
    ping: None,
    ping_seq: 0,
    ip_id: 1,
    frames_in: 0,
    frames_out: 0,
    echoes: 0,
    datagrams: 0,
    backlog_head: 0,
    backlog_len: 0,
    tx_dropped: 0,
    sends: 0,
    more_pending: false,
    more_after_flush: false,
    fring: fring::FrameRing::new(),
};

// ---- Byte helpers --------------------------------------------------------

pub(crate) fn be16(b: &[u8], o: usize) -> u16 {
    u16::from_be_bytes([b[o], b[o + 1]])
}
pub(crate) fn be32(b: &[u8], o: usize) -> u32 {
    u32::from_be_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}
pub(crate) fn put16(b: &mut [u8], o: usize, v: u16) {
    b[o..o + 2].copy_from_slice(&v.to_be_bytes());
}
pub(crate) fn put32(b: &mut [u8], o: usize, v: u32) {
    b[o..o + 4].copy_from_slice(&v.to_be_bytes());
}

/// The Internet checksum over `data`, starting from the partial sum `sum`.
pub(crate) fn checksum(data: &[u8], mut sum: u32) -> u16 {
    let mut chunks = data.chunks_exact(2);
    for c in &mut chunks {
        sum += u16::from_be_bytes([c[0], c[1]]) as u32;
    }
    if let [last] = chunks.remainder() {
        sum += (*last as u32) << 8;
    }
    while sum >> 16 != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

/// Partial sum of the TCP/UDP pseudo header.
pub(crate) fn pseudo(src: u32, dst: u32, proto: u8, len: usize) -> u32 {
    (src >> 16) + (src & 0xffff) + (dst >> 16) + (dst & 0xffff) + proto as u32 + len as u32
}

/// Sequence number comparison modulo 2^32.
pub(crate) fn seq_lt(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) < 0
}
pub(crate) fn seq_le(a: u32, b: u32) -> bool {
    !seq_lt(b, a)
}

pub struct Ip(pub u32);
impl core::fmt::Display for Ip {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        let b = self.0.to_be_bytes();
        write!(f, "{}.{}.{}.{}", b[0], b[1], b[2], b[3])
    }
}

impl Stack {
    fn ms_ticks(&self, ms: u64) -> u64 {
        self.timebase * ms / 1000
    }

    fn after(&self, ms: u64, t: u64, d0: u64, d1: u64) {
        let _ = rt::send(self.timer, REPLY_NEW, &Message::with(tag!("after"), [self.ms_ticks(ms), t, d0, d1]));
    }

    // ---- Link layer: Ethernet and ARP ----------------------------------

    /// Send a frame through the driver's frame ring. Without a free
    /// transmit chunk, frames wait in a small backlog, sent in order once
    /// the driver has taken earlier ones; past that, they are dropped and
    /// TCP sends them again.
    fn send_frame(&mut self, frame: &[u8]) {
        self.sends += 1;
        if self.backlog_len == 0 && self.fring_tx(frame) {
            self.frames_out += 1;
            return;
        }
        self.to_backlog(frame);
    }

    fn to_backlog(&mut self, frame: &[u8]) {
        let b = backlog();
        if self.backlog_len == b.len() {
            self.tx_dropped += 1;
            return;
        }
        let slot = &mut b[(self.backlog_head + self.backlog_len) % b.len()];
        slot.0 = frame.len() as u16;
        slot.1[..frame.len()].copy_from_slice(frame);
        self.backlog_len += 1;
    }

    /// This run has sent enough, or the driver is behind: what is left
    /// waits (for `#more`, or for the backlog to drain).
    pub(crate) fn over_budget(&self) -> bool {
        self.sends >= tcp::BUDGET || self.backlog_len >= BACKLOG_PAUSE
    }

    /// Come back with `#more` to finish what this run had no budget for;
    /// if the driver is behind, once its backlog has drained.
    pub(crate) fn want_more(&mut self) {
        if self.backlog_len >= BACKLOG_PAUSE {
            self.more_after_flush = true;
            return;
        }
        if !self.more_pending && rt::send(self.me, NO_CAP, &Message::new(tag!("more"))).is_ok() {
            self.more_pending = true;
        }
    }

    fn frame_input(&mut self, f: &[u8]) {
        if f.len() < 14 || (f[0..6] != self.mac && f[0..6] != [0xff; 6]) {
            return;
        }
        match be16(f, 12) {
            ETH_ARP => self.arp_input(f),
            ETH_IP => self.ip_input(f),
            _ => {}
        }
    }

    /// Transmit chunks came back: send what waited.
    pub(crate) fn flush_backlog(&mut self) {
        let b = backlog();
        while self.backlog_len > 0 {
            let (l, ref f) = b[self.backlog_head];
            // SAFETY of the alias: the slot is not written while sent.
            let f: &[u8] = unsafe { core::slice::from_raw_parts(f.as_ptr(), l as usize) };
            if !self.fring_tx(f) {
                break;
            }
            self.frames_out += 1;
            self.backlog_head = (self.backlog_head + 1) % b.len();
            self.backlog_len -= 1;
        }
        if self.more_after_flush && self.backlog_len < BACKLOG_PAUSE {
            self.more_after_flush = false;
            self.want_more();
        }
    }

    fn arp_lookup(&self, ip: u32) -> Option<[u8; 6]> {
        self.arp.iter().find(|e| e.0 == ip && ip != 0).map(|e| e.1)
    }

    fn arp_learn(&mut self, ip: u32, mac: [u8; 6]) {
        if let Some(e) = self.arp.iter_mut().find(|e| e.0 == ip) {
            e.1 = mac;
        } else {
            self.arp[self.arp_next] = (ip, mac);
            self.arp_next = (self.arp_next + 1) % self.arp.len();
        }
        // A packet that waited for this address can go now.
        if self.pending.len > 0 && self.pending.next_hop == ip {
            let len = self.pending.len;
            self.pending.len = 0;
            self.pending.frame[0..6].copy_from_slice(&mac);
            let frame = self.pending.frame;
            self.send_frame(&frame[..len]);
        }
    }

    fn arp_send(&mut self, op: u16, target_mac: [u8; 6], target_ip: u32) {
        let mut f = [0u8; 42];
        f[0..6].copy_from_slice(if op == 1 { &[0xff; 6] } else { &target_mac });
        f[6..12].copy_from_slice(&self.mac);
        put16(&mut f, 12, ETH_ARP);
        put16(&mut f, 14, 1); // Ethernet
        put16(&mut f, 16, ETH_IP);
        f[18] = 6;
        f[19] = 4;
        put16(&mut f, 20, op);
        f[22..28].copy_from_slice(&self.mac);
        put32(&mut f, 28, MY_IP);
        f[32..38].copy_from_slice(&target_mac);
        put32(&mut f, 38, target_ip);
        self.send_frame(&f);
    }

    fn arp_input(&mut self, f: &[u8]) {
        if f.len() < 42 || be16(f, 14) != 1 || be16(f, 16) != ETH_IP {
            return;
        }
        let op = be16(f, 20);
        let sender_mac: [u8; 6] = f[22..28].try_into().unwrap();
        let (sender_ip, target_ip) = (be32(f, 28), be32(f, 38));
        if target_ip != MY_IP {
            return;
        }
        self.arp_learn(sender_ip, sender_mac);
        // Every shard sees ARP; one answers.
        if op == 1 && self.shard == 0 {
            self.arp_send(2, sender_mac, sender_ip);
        }
    }

    // ---- IPv4 -----------------------------------------------------------

    /// Send an IPv4 packet whose transport header and data are in `body`.
    pub(crate) fn ip_send(&mut self, dst: u32, proto: u8, body: &[u8]) {
        if body.len() + 34 > FRAME_MAX {
            return;
        }
        let mut f = [0u8; FRAME_MAX];
        let len = 34 + body.len();
        f[6..12].copy_from_slice(&self.mac);
        put16(&mut f, 12, ETH_IP);
        let ip = &mut f[14..34];
        ip[0] = 0x45;
        put16(ip, 2, (20 + body.len()) as u16);
        put16(ip, 4, self.ip_id);
        put16(ip, 6, 0x4000); // don't fragment
        ip[8] = 64;
        ip[9] = proto;
        put32(ip, 12, MY_IP);
        put32(ip, 16, dst);
        let sum = checksum(ip, 0);
        put16(ip, 10, sum);
        self.ip_id = self.ip_id.wrapping_add(1);
        f[34..len].copy_from_slice(body);
        let hop = if dst & NETMASK == MY_IP & NETMASK { dst } else { GATEWAY };
        match self.arp_lookup(hop) {
            Some(mac) => {
                f[0..6].copy_from_slice(&mac);
                self.send_frame(&f[..len]);
            }
            None => {
                // Keep one packet until the address is resolved.
                self.pending.next_hop = hop;
                self.pending.len = len;
                self.pending.frame = f;
                self.arp_send(1, [0; 6], hop);
            }
        }
    }

    fn ip_input(&mut self, f: &[u8]) {
        if f.len() < 34 {
            return;
        }
        let ip = &f[14..];
        let ihl = (ip[0] & 0xf) as usize * 4;
        let total = be16(ip, 2) as usize;
        if ip[0] >> 4 != 4 || ihl < 20 || total < ihl || total > ip.len() || checksum(&ip[..ihl], 0) != 0 {
            return;
        }
        if be16(ip, 6) & 0x3fff != 0 {
            return; // a fragment
        }
        let (src, dst) = (be32(ip, 12), be32(ip, 16));
        if dst != MY_IP {
            return;
        }
        // Learn the sender's address if it is on our network.
        if src & NETMASK == MY_IP & NETMASK {
            let mac: [u8; 6] = f[6..12].try_into().unwrap();
            if self.arp_lookup(src).is_none() {
                self.arp_learn(src, mac);
            }
        }
        let body = &ip[ihl..total];
        match ip[9] {
            PROTO_ICMP => self.icmp_input(src, body),
            PROTO_UDP => self.udp_input(src, body),
            PROTO_TCP => self.tcp_input(src, body),
            _ => {}
        }
    }

    // ---- ICMP -----------------------------------------------------------

    fn icmp_input(&mut self, src: u32, b: &[u8]) {
        if b.len() < 8 || checksum(b, 0) != 0 {
            return;
        }
        match b[0] {
            8 => {
                // Echo request: answer with the same identifier, sequence and data.
                let mut r = [0u8; 1480];
                let n = b.len().min(r.len());
                r[..n].copy_from_slice(&b[..n]);
                r[0] = 0;
                r[2] = 0;
                r[3] = 0;
                let sum = checksum(&r[..n], 0);
                put16(&mut r, 2, sum);
                self.echoes += 1;
                self.ip_send(src, PROTO_ICMP, &r[..n]);
            }
            0 => {
                let seq = be16(b, 6);
                if let Some(p) = self.ping.take_if(|p| p.seq == seq && be16(b, 4) == 0x5354) {
                    let us = (rt::time() - p.sent_at) * 1_000_000 / self.timebase.max(1);
                    let _ = rt::send(p.reply, NO_CAP, &Message::with(tag!("pong"), [seq as u64, us, src as u64]));
                }
            }
            _ => {}
        }
    }

    fn ping(&mut self, dst: u32, reply: CapSlot) {
        if self.ping.is_some() {
            let _ = rt::send(reply, NO_CAP, &Message::with(tag!("error"), [Error::Full.code() as u64]));
            return;
        }
        let Ok(reply) = rt::keep(reply) else { return };
        self.ping_seq = self.ping_seq.wrapping_add(1);
        let seq = self.ping_seq;
        let mut b = [0u8; 40];
        b[0] = 8;
        put16(&mut b, 4, 0x5354); // identifier "ST"
        put16(&mut b, 6, seq);
        for (i, x) in b[8..].iter_mut().enumerate() {
            *x = b'a' + i as u8;
        }
        let sum = checksum(&b, 0);
        put16(&mut b, 2, sum);
        self.ping = Some(Ping { reply, seq, sent_at: rt::time() });
        self.ip_send(dst, PROTO_ICMP, &b);
        self.after(1000, tag!("pingto"), seq as u64, 0);
    }

    fn ping_timeout(&mut self, seq: u64) {
        if let Some(p) = self.ping.take_if(|p| p.seq as u64 == seq) {
            let _ = rt::send(p.reply, NO_CAP, &Message::with(tag!("timeout"), [seq]));
        }
    }

    // ---- UDP ------------------------------------------------------------

    fn udp_input(&mut self, src: u32, b: &[u8]) {
        if b.len() < 8 || (be16(b, 4) as usize) < 8 || be16(b, 4) as usize > b.len() {
            return;
        }
        let b = &b[..be16(b, 4) as usize];
        if be16(b, 6) != 0 && checksum(b, pseudo(src, MY_IP, PROTO_UDP, b.len())) != 0 {
            return;
        }
        let (sport, dport) = (be16(b, 0), be16(b, 2));
        if dport == DNS_LOCAL {
            self.dns_input(src, sport, &b[8..]);
            return;
        }
        let Some(i) = self.udp_bind.iter().position(|l| l.port == dport && l.cap != NO_CAP) else {
            return;
        };
        self.datagrams += 1;
        let listener = self.udp_bind[i].cap;
        let m = Message::with(tag!("datagram"), [src as u64, sport as u64, dport as u64]);
        if rt::send_buf(listener, NO_CAP, &m, &b[8..]) == Err(Error::Dead) && self.udp_bind[i].owner != 0 {
            let old = core::mem::replace(&mut self.udp_bind[i], NO_UDP_BIND);
            let _ = rt::drop_cap(old.cap);
        }
    }

    fn udp_send(&mut self, dst: u32, dport: u16, sport: u16, data: &[u8]) {
        let mut b = [0u8; 1480];
        let n = 8 + data.len().min(b.len() - 8);
        put16(&mut b, 0, sport);
        put16(&mut b, 2, dport);
        put16(&mut b, 4, n as u16);
        b[8..n].copy_from_slice(&data[..n - 8]);
        let sum = match checksum(&b[..n], pseudo(MY_IP, dst, PROTO_UDP, n)) {
            0 => 0xffff,
            s => s,
        };
        put16(&mut b, 6, sum);
        self.datagrams += 1;
        self.ip_send(dst, PROTO_UDP, &b[..n]);
    }

    /// Forget program bindings whose program has died.
    fn reap_udp(&mut self) {
        for i in 0..self.udp_bind.len() {
            let b = self.udp_bind[i];
            if b.cap != NO_CAP && b.owner != 0 {
                let m = Message::with(tag!("udp_listener"), [b.port as u64]);
                if rt::send(b.cap, NO_CAP, &m) == Err(Error::Dead) {
                    let old = core::mem::replace(&mut self.udp_bind[i], NO_UDP_BIND);
                    let _ = rt::drop_cap(old.cap);
                }
            }
        }
    }

    fn udp_bind(&mut self, port: u16, cap: CapSlot, owner: u64) -> Result<u16, Error> {
        if cap == NO_CAP {
            return Err(Error::BadCap);
        }
        if owner != 0 && (port == DNS_LOCAL || (port != 0 && port < 1024)) {
            return Err(Error::BadCap);
        }
        if owner != 0 {
            self.reap_udp();
        }
        let port = if port == 0 {
            let start = if self.udp_next >= 49152 { self.udp_next } else { 49152 };
            let mut p = start;
            loop {
                if p != DNS_LOCAL && !self.udp_bind.iter().any(|b| b.cap != NO_CAP && b.port == p) {
                    self.udp_next = if p == u16::MAX { 49152 } else { p + 1 };
                    break p;
                }
                p = if p == u16::MAX { 49152 } else { p + 1 };
                if p == start {
                    return Err(Error::Full);
                }
            }
        } else {
            port
        };
        if let Some(i) = self.udp_bind.iter().position(|b| b.cap != NO_CAP && b.port == port) {
            let old = self.udp_bind[i];
            let notice = Message::with(tag!("udp_listener"), [port as u64]);
            // A dead owner of the port (a restarted built-in service, or a
            // dead program) gives it up; a live one keeps it.
            if rt::send(old.cap, NO_CAP, &notice) != Err(Error::Dead) {
                return Err(Error::Full);
            }
            let old = core::mem::replace(&mut self.udp_bind[i], NO_UDP_BIND);
            let _ = rt::drop_cap(old.cap);
        }
        let Some(slot) = self.udp_bind.iter_mut().find(|b| b.cap == NO_CAP) else {
            return Err(Error::Full);
        };
        *slot = UdpBind { port, cap: rt::keep(cap)?, owner };
        Ok(port)
    }

    fn udp_unbind(&mut self, port: u16, owner: u64) -> Result<(), Error> {
        let Some(i) = self.udp_bind.iter().position(|b| b.cap != NO_CAP && b.port == port) else {
            return Err(Error::BadCap);
        };
        if self.udp_bind[i].owner != owner {
            return Err(Error::BadCap);
        }
        let old = core::mem::replace(&mut self.udp_bind[i], NO_UDP_BIND);
        let _ = rt::drop_cap(old.cap);
        Ok(())
    }

    fn udp_send_from(&mut self, owner: u64, dst: u32, dport: u16, sport: u16, data: &[u8]) -> Result<(), Error> {
        if owner != 0 && !self.udp_bind.iter().any(|b| b.cap != NO_CAP && b.owner == owner && b.port == sport) {
            return Err(Error::BadCap);
        }
        self.udp_send(dst, dport, sport, data);
        Ok(())
    }

    // ---- DNS ------------------------------------------------------------

    fn dns_resolve(&mut self, mut server: u32, mut server_port: u16, name: &[u8], reply: CapSlot) {
        if server == 0 {
            server = DNS_SERVER;
        }
        if server_port == 0 {
            server_port = 53;
        }
        if reply == NO_CAP || name.is_empty() || name.len() > 253 {
            if reply != NO_CAP {
                answer(reply, Err(Error::BadAddr));
            }
            return;
        }
        let mut query = [0u8; 300];
        let Some(slot) = self.dns.iter().position(|q| q.reply == NO_CAP) else {
            answer(reply, Err(Error::Full));
            return;
        };
        let mut id = self.dns_seq;
        while id == 0 || self.dns.iter().any(|q| q.reply != NO_CAP && q.id == id) {
            id = id.wrapping_add(1);
        }
        self.dns_seq = id.wrapping_add(1);
        let Some(n) = dns_query(id, name, &mut query) else {
            answer(reply, Err(Error::BadAddr));
            return;
        };
        let Ok(reply) = rt::keep(reply) else { return };
        self.dns[slot] = DnsQuery { id, reply, server, server_port };
        self.udp_send(server, server_port, DNS_LOCAL, &query[..n]);
        self.after(DNS_TIMEOUT_MS, tag!("dnsto"), id as u64, 0);
    }

    fn dns_input(&mut self, src: u32, sport: u16, data: &[u8]) {
        let Some(id) = dns_response_id(data) else { return };
        let Some(i) = self.dns.iter().position(|q| q.reply != NO_CAP && q.id == id && q.server == src && q.server_port == sport) else {
            return;
        };
        let q = core::mem::replace(&mut self.dns[i], NO_DNS_QUERY);
        let m = match dns_answer(data) {
            Some(ip) => Message::with(tag!("ok"), [ip as u64]),
            None => Message::with(tag!("error"), [Error::Dead.code() as u64]),
        };
        let _ = rt::send(q.reply, NO_CAP, &m);
    }

    fn dns_timeout(&mut self, id: u64) {
        let Some(i) = self.dns.iter().position(|q| q.reply != NO_CAP && q.id as u64 == id) else { return };
        let q = core::mem::replace(&mut self.dns[i], NO_DNS_QUERY);
        let _ = rt::send(q.reply, NO_CAP, &Message::with(tag!("error"), [Error::Dead.code() as u64]));
    }

        fn stats(&self) -> Message {
        let t = &self.tcp;
        Message::with(tag!("netstats"), [self.frames_in, self.frames_out, self.echoes, self.datagrams << 32 | t.retransmits, t.accepted << 32 | t.closed])
    }

    /// `#tcpstats`: `#tcpstats(open << 32 | peak open, fast retransmits,
    /// cookies sent << 32 | bad cookies, times without listener credit <<
    /// 32 | sends to a listener that failed, send chunks in use)`.
    fn tcp_stats(&self) -> Message {
        let t = &self.tcp;
        Message::with(
            tag!("tcpstats"),
            [(t.open as u64) << 32 | t.peak_open as u64, t.fast_retransmits, t.cookies_sent << 32 | t.cookies_bad, t.no_credit << 32 | t.send_failures, self.chunks_used() as u64],
        )
    }
}

/// Build a recursive DNS query for an IPv4 address from `name`.
fn dns_query(id: u16, name: &[u8], out: &mut [u8]) -> Option<usize> {
    if out.len() < 16 || name.is_empty() {
        return None;
    }
    let name = name.strip_suffix(b".").unwrap_or(name);
    if name.is_empty() {
        return None;
    }
    out[..12].fill(0);
    put16(out, 0, id);
    put16(out, 2, 0x0100);
    put16(out, 4, 1);
    let mut at = 12usize;
    for label in name.split(|&b| b == b'.') {
        if label.is_empty()
            || label.len() > 63
            || !label.iter().all(|&b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return None;
        }
        if at + 1 + label.len() > 267 || at + 1 + label.len() + 5 > out.len() {
            return None;
        }
        out[at] = label.len() as u8;
        at += 1;
        out[at..at + label.len()].copy_from_slice(label);
        at += label.len();
    }
    out[at] = 0;
    at += 1;
    put16(out, at, 1); // A
    put16(out, at + 2, 1); // IN
    Some(at + 4)
}

fn dns_response_id(b: &[u8]) -> Option<u16> {
    (b.len() >= 12 && b[2] & 0x80 != 0).then(|| be16(b, 0))
}

fn dns_skip_name(b: &[u8], mut at: usize) -> Option<usize> {
    for _ in 0..128 {
        let len = *b.get(at)? as usize;
        if len == 0 {
            return Some(at + 1);
        }
        if len & 0xc0 == 0xc0 {
            return (at + 2 <= b.len()).then_some(at + 2);
        }
        if len & 0xc0 != 0 || len > 63 {
            return None;
        }
        at += 1 + len;
        if at > b.len() {
            return None;
        }
    }
    None
}

/// The first IPv4 address in a DNS answer, if it succeeded.
fn dns_answer(b: &[u8]) -> Option<u32> {
    if b.len() < 12 || b[2] & 0x80 == 0 || b[3] & 0x0f != 0 {
        return None;
    }
    let qd = be16(b, 4) as usize;
    let an = be16(b, 6) as usize;
    let mut at = 12;
    for _ in 0..qd {
        at = dns_skip_name(b, at)?;
        at = at.checked_add(4)?;
        if at > b.len() {
            return None;
        }
    }
    for _ in 0..an {
        at = dns_skip_name(b, at)?;
        if at + 10 > b.len() {
            return None;
        }
        let typ = be16(b, at);
        let class = be16(b, at + 2);
        let len = be16(b, at + 8) as usize;
        at += 10;
        if at + len > b.len() {
            return None;
        }
        if typ == 1 && class == 1 && len == 4 {
            return Some(be32(b, at));
        }
        at += len;
    }
    None
}

fn answer(reply: CapSlot, r: Result<(), Error>) {
    let m = match r {
        Ok(()) => Message::new(tag!("ok")),
        Err(e) => Message::with(tag!("error"), [e.code() as u64]),
    };
    let _ = rt::send(reply, NO_CAP, &m);
}

fn stack(state: usize, d: &Delivery) {
    if d.badge == 0 && d.is_request() && d.tag == tag!("crash") {
        println!("tcpip: crashing on request");
        rt::crash();
    }
    handle(state, d);
    // Servers whose rings got completions in this run get a wake-up.
    let s = unsafe { &mut *core::ptr::addr_of_mut!(S) };
    s.ring_wakes();
    s.fring_wake();
    s.reap();
}

fn handle(_state: usize, d: &Delivery) {
    let s = unsafe { &mut *core::ptr::addr_of_mut!(S) };
    s.sends = 0;
    if d.is_request() && d.tag == tag!("ring") && d.badge & tcp::rings::RING_BADGE == tcp::rings::RING_BADGE {
        let r = (d.badge & 0xffff) as usize;
        if r < tcp::rings::MAX_RINGS {
            s.ring_poll(r);
        }
        return;
    }
    if d.is_request() && d.tag == tag!("cache") && d.badge & tcp::rings::RING_BADGE == tcp::rings::RING_BADGE {
        let r = (d.badge & 0xffff) as usize;
        let res = if r < tcp::rings::MAX_RINGS { s.ring_cache(r, d.caps[0], d.cap_addr[0], d.cap_pages[0]) } else { Err(Error::BadCap) };
        answer(d.reply, res);
        return;
    }
    if d.is_request() && d.badge & tcp::CONN_BADGE != 0 && [tag!("write"), tag!("read"), tag!("close"), tag!("route"), tag!("credit")].contains(&d.tag) {
        let Some(i) = Stack::conn_of(d.badge) else {
            if d.reply != NO_CAP {
                answer(d.reply, Err(Error::Dead));
            }
            return;
        };
        let r = match d.tag {
            t if t == tag!("write") => s.tcp_write(i, unsafe { d.payload() }),
            t if t == tag!("close") => {
                s.tcp_close(i);
                Ok(())
            }
            t if t == tag!("route") => s.tcp_route(i, d.caps[0]),
            t if t == tag!("credit") => {
                s.route_credit(i, d.data[1]);
                Ok(())
            }
            _ => {
                s.tcp_read(i, d.data[0]);
                Ok(())
            }
        };
        if d.reply != NO_CAP {
            answer(d.reply, r);
        }
        return;
    }
    // A statistics-only client (SSH design, step 2) may ask, not change.
    if d.badge & (tcp::CONN_BADGE | STATS_BADGE) == STATS_BADGE
        && ![tag!("ping"), tag!("stats"), tag!("tcpstats"), tag!("ringstats"), tag!("refstats"), tag!("routestats")].contains(&d.tag)
    {
        if d.reply != NO_CAP {
            answer(d.reply, Err(Error::BadCap));
        }
        return;
    }
    // A program may open connections and ping, nothing else.
    if d.badge & (tcp::CONN_BADGE | PROGRAM_BADGE) == PROGRAM_BADGE && !program_may(d.badge, d) {
        if d.reply != NO_CAP {
            answer(d.reply, Err(Error::BadCap));
        }
        return;
    }
    match d.tag {
        // The driver completed frames or took submissions.
        t if t == tag!("fring") => s.fring_poll(),
        t if t == tag!("notify") && d.kind == kind::NOTIFY => {
            if d.data[0] & tcp::ALARM_BIT != 0 {
                s.tcp_tick();
            }
        }
        t if t == tag!("more") && d.is_request() && d.badge == 0 => {
            s.more_pending = false;
            s.fring_poll();
            s.run_due();
            for r in 0..tcp::rings::MAX_RINGS {
                s.ring_poll(r);
            }
            s.flush_pending();
        }
        t if t == tag!("credit") => s.tcp_credit(d.data[0] as u16, d.data[1]),
        t if t == tag!("pingto") => s.ping_timeout(d.data[0]),
        t if t == tag!("dnsto") => s.dns_timeout(d.data[0]),
        t if t == tag!("fring_attach") => {
            // A (re)started driver: its capability comes along.
            if d.caps[1] != NO_CAP {
                if let Ok(c) = rt::keep(d.caps[1]) {
                    if s.driver != NO_CAP {
                        let _ = rt::drop_cap(s.driver);
                    }
                    s.driver = c;
                }
            }
            s.fring_attach(d.caps[0], d.cap_addr[0] as usize, d.cap_pages[0] as usize);
        }
        // The worker of the ring for a port went down (its supervisor
        // says so): reset that ring's connections and forget it.
        t if t == tag!("ring_detach") => {
            s.ring_detach(d.data[0] as u16);
            if d.reply != NO_CAP {
                answer(d.reply, Ok(()));
            }
        }
        t if t == tag!("start") => {
            s.timebase = d.data[0];
            s.shard = d.data[2];
            s.mac.copy_from_slice(&d.data[1].to_be_bytes()[2..]);
            if s.driver == NO_CAP {
                s.driver = rt::keep(d.caps[0]).expect("driver cap");
            }
            s.timer = rt::keep(d.caps[1]).expect("timer cap");
            s.tcp_init();
        }
        t if t == tag!("grant") => {
            s.me = rt::keep(d.caps[0]).expect("own cap");
            if d.caps[1] != NO_CAP {
                s.tcp.set_spawn(rt::keep(d.caps[1]).expect("spawn cap"));
            }
            let mac = s.mac.iter().fold(0u64, |a, &b| a << 8 | b as u64);
            if s.shard == 0 {
                println!("tcpip: {} up, gateway {}, mac {:012x}, room for {} connections per shard", Ip(MY_IP), Ip(GATEWAY), mac, tcp::MAX_CONNS);
            }
            // Announce ourselves, which also fills the gateway's ARP entry.
            s.arp_send(1, [0; 6], GATEWAY);
            if d.reply != NO_CAP {
                answer(d.reply, Ok(()));
            }
        }
        t if t == tag!("attach_ring") => {
            let r = s.attach_ring(d.data[0] as u16, d.caps[0], d.cap_addr[0], d.cap_pages[0], d.caps[1]);
            if d.reply != NO_CAP {
                match r {
                    Ok(wake) => {
                        let mut m = Message::new(tag!("ok"));
                        m.caps[0] = wake;
                        let _ = rt::send(d.reply, NO_CAP, &m);
                        let _ = rt::drop_cap(wake);
                    }
                    Err(e) => answer(d.reply, Err(e)),
                }
            }
        }
        t if t == tag!("listen") => {
            let owner = if d.badge & (tcp::CONN_BADGE | PROGRAM_BADGE) == PROGRAM_BADGE { d.badge } else { 0 };
            let r = s.tcp_listen(d.data[0] as u16, d.caps[0], d.data[1], owner);
            if r.is_ok() {
                println!("tcpip: tcp port {} has a listener", d.data[0]);
            }
            answer(d.reply, r);
        }
        t if t == tag!("connect") => {
            // Active open (networked messages, step 1). On success the
            // stack keeps the continuation and answers after the handshake.
            let owner = (d.badge & (tcp::CONN_BADGE | PROGRAM_BADGE) == PROGRAM_BADGE).then_some(d.badge);
            if let Err(e) = s.tcp_connect(d.data[0] as u32, d.data[1] as u16, d.caps[0], d.reply, owner) {
                answer(d.reply, Err(e));
            }
        }
        t if t == tag!("bind") => {
            let owner = program_badge(d.badge).then_some(d.badge).unwrap_or(0);
            match s.udp_bind(d.data[0] as u16, d.caps[0], owner) {
                Ok(port) => {
                    println!("tcpip: udp port {} has a listener", port);
                    if d.reply != NO_CAP {
                        let _ = rt::send(d.reply, NO_CAP, &Message::with(tag!("ok"), [port as u64]));
                    }
                }
                Err(e) => answer(d.reply, Err(e)),
            }
        }
        t if t == tag!("unbind") => {
            let owner = program_badge(d.badge).then_some(d.badge).unwrap_or(0);
            let r = s.udp_unbind(d.data[0] as u16, owner);
            if d.reply != NO_CAP {
                answer(d.reply, r);
            }
        }
        t if t == tag!("sendto") => {
            let owner = program_badge(d.badge).then_some(d.badge).unwrap_or(0);
            let r = s.udp_send_from(owner, d.data[0] as u32, d.data[1] as u16, d.data[2] as u16, unsafe { d.payload() });
            if d.reply != NO_CAP {
                answer(d.reply, r);
            }
        }
        t if t == tag!("resolve") => {
            s.dns_resolve(d.data[0] as u32, d.data[1] as u16, unsafe { d.payload() }, d.reply);
        }
        t if t == tag!("lossy") => {
            s.tcp.lossy = d.data[0];
            if d.reply != NO_CAP {
                answer(d.reply, Ok(()));
            }
        }
        t if t == tag!("ping") => s.ping(d.data[0] as u32, d.reply),
        t if t == tag!("stats") => {
            let _ = rt::send(d.reply, NO_CAP, &s.stats());
        }
        t if t == tag!("tcpstats") => {
            let _ = rt::send(d.reply, NO_CAP, &s.tcp_stats());
        }
        t if t == tag!("ringstats") => {
            let (n, sub, comp, wakes, rx) = s.ring_stats();
            let _ = rt::send(d.reply, NO_CAP, &Message::with(tag!("ringstats"), [n, sub, comp, wakes, rx]));
        }
        t if t == tag!("routestats") => {
            let _ = rt::send(d.reply, NO_CAP, &Message::with(tag!("routestats"), [s.tcp.routed, s.routes_used(), s.tcp.orphans]));
        }
        t if t == tag!("refstats") => {
            let (n, bytes, copied) = s.ref_stats();
            let _ = rt::send(d.reply, NO_CAP, &Message::with(tag!("refstats"), [n, bytes, copied]));
        }
        t if t == tag!("down") => s.holder_down(d.badge),
        _ => {}
    }
}

rt::entry!(_start, stack);
