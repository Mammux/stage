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
//! Setup from the root actor: `#start(timebase_hz, mac, shard, tx_credit)` with caps
//! [driver, timer], then `#grant` with caps [a capability to this actor],
//! from which connection capabilities are minted.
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
//! - `#bind(port)` with caps [listener]: UDP datagrams to `port` arrive as
//!   `#datagram(ip, src_port, dst_port)` with the data as payload.
//!   `#sendto(ip, dst_port, src_port)` with a payload sends one.
//! - `#ping(ip)` with a continuation: an ICMP echo request; the answer is
//!   `#pong(seq, rtt_us)` or, after a second, `#timeout(seq)`.
//! - `#stats` with a continuation: `#netstats(frames_in, frames_out,
//!   icmp_echoes_answered, udp_datagrams << 32 | retransmissions,
//!   accepted << 32 | closed)`; `#tcpstats` (see `Stack::tcp_stats`);
//!   `#ringstats(rings, submissions, completions, wake-ups sent, receive
//!   chunks in use)`.
//! - `#attach_ring(port)` with caps [ring buffer, server]: see
//!   `tcp/rings.rs`.
//! - `#lossy(n)`: for testing, throw away every `n`th TCP data segment
//!   this stack sends (0 turns it off), so retransmission has work to do.
#![no_std]
#![no_main]

use rt::abi::{kind, tag, CapSlot, Delivery, Error, Message, NO_CAP, PAYLOAD_MAX, REPLY_NEW};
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
const LISTENERS: usize = 4;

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
    udp_bind: [(u16, CapSlot); LISTENERS],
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
    /// Frames handled since credit was last given back to the driver.
    frames_unacked: u64,
    /// Frames and messages sent in this handler run, and whether a `#more`
    /// to ourselves is on its way.
    sends: u32,
    more_pending: bool,
    /// Work stopped because the backlog filled: `#more` once it drains.
    more_after_flush: bool,
    /// Frames we may still send to the driver before it gives credit back.
    tx_credit: u64,
    /// Frames batched for the driver (`TXB`): bytes and count.
    txb_len: usize,
    txb_n: u64,
}

/// Frames waiting for the driver's mailbox (length, bytes).
static mut BACKLOG: [(u16, [u8; FRAME_MAX]); 512] = [(0, [0; FRAME_MAX]); 512];
/// Past this many frames in the backlog, handler runs stop taking on new
/// work (submissions, timers) until it drains, so it never overflows.
const BACKLOG_PAUSE: usize = 32;
/// The batch of frames on its way to the driver.
static mut TXB: [u8; PAYLOAD_MAX] = [0; PAYLOAD_MAX];
fn txb() -> &'static mut [u8; PAYLOAD_MAX] {
    unsafe { &mut *core::ptr::addr_of_mut!(TXB) }
}

fn backlog() -> &'static mut [(u16, [u8; FRAME_MAX]); 512] {
    unsafe { &mut *core::ptr::addr_of_mut!(BACKLOG) }
}
/// Give the driver frame credit back in batches of this many.
const FRAME_BATCH: u64 = 32;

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
    udp_bind: [(0, NO_CAP); LISTENERS],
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
    frames_unacked: 0,
    sends: 0,
    more_pending: false,
    more_after_flush: false,
    tx_credit: 0,
    txb_len: 0,
    txb_n: 0,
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

    /// Send a frame through the driver. Frames collect in a batch that
    /// goes out as one `#txv` message when full and at the end of the
    /// handler run (each frame behind a 2-byte length). Without transmit
    /// credit, or if the driver's mailbox is full, frames wait in a small
    /// backlog, sent in order once `#tcredit` or the driver's `#writable`
    /// comes; past that, they are dropped and TCP sends them again.
    fn send_frame(&mut self, frame: &[u8]) {
        self.sends += 1;
        if self.backlog_len == 0 && self.tx_credit > 0 {
            if self.txb_len + 2 + frame.len() > PAYLOAD_MAX {
                self.flush_txb();
            }
            if self.backlog_len == 0 {
                let b = txb();
                b[self.txb_len..self.txb_len + 2].copy_from_slice(&(frame.len() as u16).to_le_bytes());
                b[self.txb_len + 2..self.txb_len + 2 + frame.len()].copy_from_slice(frame);
                self.txb_len += 2 + frame.len();
                self.txb_n += 1;
                self.tx_credit -= 1;
                return;
            }
        }
        // The batch is older than anything in the backlog.
        self.flush_txb();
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

    /// Send the batch. If the driver's mailbox is full, its frames move to
    /// the (then empty) backlog and get their credit back.
    pub(crate) fn flush_txb(&mut self) {
        if self.txb_n == 0 {
            return;
        }
        let (len, n) = (self.txb_len, self.txb_n);
        self.txb_len = 0;
        self.txb_n = 0;
        let m = Message::with(tag!("txv"), [self.shard, n]);
        match rt::send_buf_or_wait(self.driver, NO_CAP, &m, &txb()[..len]) {
            Ok(_) => self.frames_out += n,
            Err(e) => {
                self.tx_credit += n;
                if matches!(e, Error::Full) {
                    let mut at = 0;
                    while at < len {
                        let l = u16::from_le_bytes([txb()[at], txb()[at + 1]]) as usize;
                        let f: &[u8] = unsafe { core::slice::from_raw_parts(txb().as_ptr().add(at + 2), l) };
                        self.to_backlog(f);
                        at += 2 + l;
                    }
                }
            }
        }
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

    /// Give the driver credit for the frames handled, in batches. Not while
    /// the backlog is long: what comes in makes us send, so the driver
    /// holds further frames back until it has drained.
    fn give_fcredit(&mut self) {
        if self.frames_unacked >= FRAME_BATCH && self.backlog_len < BACKLOG_PAUSE {
            let m = Message::with(tag!("fcredit"), [self.frames_unacked, self.shard]);
            if rt::send(self.driver, NO_CAP, &m).is_ok() {
                self.frames_unacked = 0;
            }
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

    /// The driver has room again: send what waited, in batches.
    fn flush_backlog(&mut self) {
        let b = backlog();
        while self.backlog_len > 0 && self.tx_credit > 0 {
            // As many frames from the front as fit and have credit.
            let (mut len, mut n) = (0, 0);
            while n < self.backlog_len && (n as u64) < self.tx_credit {
                let (l, ref f) = b[(self.backlog_head + n) % b.len()];
                let l = l as usize;
                if len + 2 + l > PAYLOAD_MAX {
                    break;
                }
                txb()[len..len + 2].copy_from_slice(&(l as u16).to_le_bytes());
                txb()[len + 2..len + 2 + l].copy_from_slice(&f[..l]);
                len += 2 + l;
                n += 1;
            }
            let m = Message::with(tag!("txv"), [self.shard, n as u64]);
            match rt::send_buf_or_wait(self.driver, NO_CAP, &m, &txb()[..len]) {
                Ok(_) => {
                    self.frames_out += n as u64;
                    self.tx_credit -= n as u64;
                }
                Err(Error::Full) => return,
                Err(_) => {}
            }
            self.backlog_head = (self.backlog_head + n) % b.len();
            self.backlog_len -= n;
        }
        self.give_fcredit();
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
        let Some(&(_, listener)) = self.udp_bind.iter().find(|l| l.0 == dport && l.1 != NO_CAP) else {
            return;
        };
        self.datagrams += 1;
        let m = Message::with(tag!("datagram"), [src as u64, sport as u64, dport as u64]);
        let _ = rt::send_buf(listener, NO_CAP, &m, &b[8..]);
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

fn keep_listener(table: &mut [(u16, CapSlot); LISTENERS], port: u16, cap: CapSlot) -> Result<(), Error> {
    let slot = table.iter_mut().find(|l| l.1 == NO_CAP).ok_or(Error::Full)?;
    *slot = (port, rt::keep(cap)?);
    Ok(())
}

fn answer(reply: CapSlot, r: Result<(), Error>) {
    let m = match r {
        Ok(()) => Message::new(tag!("ok")),
        Err(e) => Message::with(tag!("error"), [e.code() as u64]),
    };
    let _ = rt::send(reply, NO_CAP, &m);
}

fn stack(state: usize, d: &Delivery) {
    handle(state, d);
    // Servers whose rings got completions in this run get a wake-up.
    let s = unsafe { &mut *core::ptr::addr_of_mut!(S) };
    s.ring_wakes();
    s.flush_txb();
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
    if d.is_request() && d.badge & tcp::CONN_BADGE != 0 && [tag!("write"), tag!("read"), tag!("close")].contains(&d.tag) {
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
    match d.tag {
        t if t == tag!("frames") => {
            // Frames behind 2-byte lengths.
            let p = unsafe { d.payload() };
            let n = d.data[0];
            s.frames_in += n;
            s.frames_unacked += n;
            s.give_fcredit();
            let mut at = 0;
            while at + 2 <= p.len() {
                let l = u16::from_le_bytes([p[at], p[at + 1]]) as usize;
                let Some(f) = p.get(at + 2..at + 2 + l) else { break };
                at += 2 + l;
                s.frame_input(f);
            }
        }
        t if t == tag!("notify") && d.kind == kind::NOTIFY => {
            if d.data[0] & tcp::ALARM_BIT != 0 {
                s.tcp_tick();
            }
        }
        t if t == tag!("writable") && d.kind == kind::REPLY => s.flush_backlog(),
        t if t == tag!("tcredit") => {
            s.tx_credit += d.data[0];
            s.flush_backlog();
        }
        t if t == tag!("more") && d.is_request() && d.badge == 0 => {
            s.more_pending = false;
            s.run_due();
            for r in 0..tcp::rings::MAX_RINGS {
                s.ring_poll(r);
            }
            s.flush_pending();
        }
        t if t == tag!("credit") => s.tcp_credit(d.data[0] as u16, d.data[1]),
        t if t == tag!("pingto") => s.ping_timeout(d.data[0]),
        t if t == tag!("start") => {
            s.timebase = d.data[0];
            s.shard = d.data[2];
            s.tx_credit = d.data[3];
            s.mac.copy_from_slice(&d.data[1].to_be_bytes()[2..]);
            s.driver = rt::keep(d.caps[0]).expect("driver cap");
            s.timer = rt::keep(d.caps[1]).expect("timer cap");
            s.tcp_init();
        }
        t if t == tag!("grant") => {
            s.me = rt::keep(d.caps[0]).expect("own cap");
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
            let r = s.tcp_listen(d.data[0] as u16, d.caps[0], d.data[1]);
            if r.is_ok() {
                println!("tcpip: tcp port {} has a listener", d.data[0]);
            }
            answer(d.reply, r);
        }
        t if t == tag!("bind") => {
            let r = keep_listener(&mut s.udp_bind, d.data[0] as u16, d.caps[0]);
            if r.is_ok() {
                println!("tcpip: udp port {} has a listener", d.data[0]);
            }
            answer(d.reply, r);
        }
        t if t == tag!("sendto") => {
            s.udp_send(d.data[0] as u32, d.data[1] as u16, d.data[2] as u16, unsafe { d.payload() });
        }
        t if t == tag!("lossy") => s.tcp.lossy = d.data[0],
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
        _ => {}
    }
}

rt::entry!(_start, stack);
