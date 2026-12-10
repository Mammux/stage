//! A rudimentary TCP/IP stack: one actor in its own domain, between the
//! virtio-net driver and its clients.
//!
//! One static address on QEMU's user network (10.0.2.15/24, gateway
//! 10.0.2.2). ARP with a small cache, IPv4 without fragments or options,
//! ICMP echo both ways, UDP, and a minimal TCP: passive open only, a fixed
//! window, go-back-N retransmission on `#after` timeouts, no congestion
//! control, no TIME-WAIT.
//!
//! Setup from the root actor: `#start(timebase_hz, mac)` with caps [driver,
//! timer], then `#grant` with caps [a capability to this actor], from which
//! connection capabilities are minted.
//!
//! Clients:
//! - `#listen(port)` with caps [listener]: TCP connections to `port` are
//!   offered to the listener as `#accepted(conn, ip, port)` with caps
//!   [connection]. The connection capability is badged, so whatever the
//!   client sends through it names the connection: `#write` with a payload,
//!   `#read(n)`, `#close`. The listener gets `#data(conn)` with the bytes
//!   received, in order, `#sent(conn, n)` when the peer has acknowledged
//!   `n` more bytes of what it wrote, and `#closed(conn)` when the peer has
//!   finished sending or the connection is gone.
//!
//!   Flow control is by credit: a connection starts with 4 KiB, each
//!   `#data` uses some up, and `#read(n)` gives `n` back once the client
//!   has dealt with the bytes. The credit is the TCP window the stack
//!   offers, so a slow client slows the peer down and nothing is dropped.
//!   (A `#data` the listener's mailbox has no room for, `Full`, is not
//!   acknowledged, and the peer sends it again.) `#write` fails with
//!   `Full` if the 16 KiB send buffer has no room; a client that writes
//!   only what it has been sent and returns credit on `#sent`, as the echo
//!   service does, never sees that.
//! - `#bind(port)` with caps [listener]: UDP datagrams to `port` arrive as
//!   `#datagram(ip, src_port, dst_port)` with the data as payload.
//!   `#sendto(ip, dst_port, src_port)` with a payload sends one.
//! - `#ping(ip)` with a continuation: an ICMP echo request; the answer is
//!   `#pong(seq, rtt_us)` or, after a second, `#timeout(seq)`.
//! - `#stats` with a continuation: `#netstats(frames_in, frames_out,
//!   icmp_echoes_answered, udp_datagrams << 32 | retransmissions,
//!   accepted << 32 | closed)`.
//! - `#lossy(n)`: for testing, throw away every `n`th TCP data segment
//!   this stack sends (0 turns it off), so retransmission has work to do.
#![no_std]
#![no_main]

use rt::abi::{rights, tag, CapSlot, Delivery, Error, Message, NO_CAP, REPLY_NEW};
use rt::println;

const MY_IP: u32 = 0x0a00_020f; // 10.0.2.15
const GATEWAY: u32 = 0x0a00_0202; // 10.0.2.2
const NETMASK: u32 = 0xffff_ff00;

const ETH_ARP: u16 = 0x0806;
const ETH_IP: u16 = 0x0800;
const PROTO_ICMP: u8 = 1;
const PROTO_TCP: u8 = 6;
const PROTO_UDP: u8 = 17;

const FRAME_MAX: usize = 1514;
const MSS: usize = 1460;
const WINDOW: u16 = 4096;
const CONNS: usize = 8;
const SENDBUF: usize = 16384;
const LISTENERS: usize = 4;
const RTO_MS: u64 = 200;
const MAX_RETRIES: u32 = 8;
/// Badges of connection capabilities: `CONN_BADGE | index`. Reply badges
/// are a hart number above bit 56 and a sequence number, so they never
/// have the top bit set.
const CONN_BADGE: u64 = 1 << 63;

// TCP flags.
const FIN: u8 = 1;
const SYN: u8 = 2;
const RST: u8 = 4;
const PSH: u8 = 8;
const ACK: u8 = 16;

#[derive(Clone, Copy, PartialEq)]
enum State {
    Free,
    SynRcvd,
    Established,
    /// The peer has sent FIN; we may still send.
    CloseWait,
    /// We have sent (or will send) FIN.
    Closing,
}

#[derive(Clone, Copy)]
struct Conn {
    state: State,
    gen: u64,
    ip: u32,
    rport: u16,
    lport: u16,
    listener: CapSlot,
    /// Sequence number of the first unacknowledged byte (or SYN/FIN).
    snd_una: u32,
    snd_nxt: u32,
    /// The highest sequence number sent so far: after going back to
    /// `snd_una` the peer may acknowledge up to here.
    snd_max: u32,
    rcv_nxt: u32,
    peer_wnd: u16,
    /// The window we last offered.
    adv_wnd: u16,
    /// How many more bytes the client is ready for: the window we offer.
    credit: usize,
    /// Unacknowledged and unsent data, starting at `snd_una` (after the SYN).
    buf: [u8; SENDBUF],
    len: usize,
    /// How many bytes of `buf` have been sent.
    sent: usize,
    want_fin: bool,
    fin_sent: bool,
    fin_acked: bool,
    peer_fin: bool,
    rto_armed: bool,
    progress: bool,
    retries: u32,
}

const FREE_CONN: Conn = Conn {
    state: State::Free,
    gen: 0,
    ip: 0,
    rport: 0,
    lport: 0,
    listener: NO_CAP,
    snd_una: 0,
    snd_nxt: 0,
    snd_max: 0,
    rcv_nxt: 0,
    peer_wnd: 0,
    adv_wnd: 0,
    credit: 0,
    buf: [0; SENDBUF],
    len: 0,
    sent: 0,
    want_fin: false,
    fin_sent: false,
    fin_acked: false,
    peer_fin: false,
    rto_armed: false,
    progress: false,
    retries: 0,
};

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

struct Stack {
    driver: CapSlot,
    timer: CapSlot,
    me: CapSlot,
    timebase: u64,
    mac: [u8; 6],
    arp: [(u32, [u8; 6]); 8],
    arp_next: usize,
    pending: Pending,
    tcp_listen: [(u16, CapSlot); LISTENERS],
    udp_bind: [(u16, CapSlot); LISTENERS],
    conns: [Conn; CONNS],
    ping: Option<Ping>,
    ping_seq: u16,
    ip_id: u16,
    // Counters.
    frames_in: u64,
    frames_out: u64,
    echoes: u64,
    datagrams: u64,
    accepted: u64,
    closed: u64,
    retransmits: u64,
    lossy: u64,
    data_segments: u64,
}

static mut S: Stack = Stack {
    driver: NO_CAP,
    timer: NO_CAP,
    me: NO_CAP,
    timebase: 10_000_000,
    mac: [0; 6],
    arp: [(0, [0; 6]); 8],
    arp_next: 0,
    pending: Pending { next_hop: 0, len: 0, frame: [0; FRAME_MAX] },
    tcp_listen: [(0, NO_CAP); LISTENERS],
    udp_bind: [(0, NO_CAP); LISTENERS],
    conns: [FREE_CONN; CONNS],
    ping: None,
    ping_seq: 0,
    ip_id: 1,
    frames_in: 0,
    frames_out: 0,
    echoes: 0,
    datagrams: 0,
    accepted: 0,
    closed: 0,
    retransmits: 0,
    lossy: 0,
    data_segments: 0,
};

// ---- Byte helpers --------------------------------------------------------

fn be16(b: &[u8], o: usize) -> u16 {
    u16::from_be_bytes([b[o], b[o + 1]])
}
fn be32(b: &[u8], o: usize) -> u32 {
    u32::from_be_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}
fn put16(b: &mut [u8], o: usize, v: u16) {
    b[o..o + 2].copy_from_slice(&v.to_be_bytes());
}
fn put32(b: &mut [u8], o: usize, v: u32) {
    b[o..o + 4].copy_from_slice(&v.to_be_bytes());
}

/// The Internet checksum over `data`, starting from the partial sum `sum`.
fn checksum(data: &[u8], mut sum: u32) -> u16 {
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
fn pseudo(src: u32, dst: u32, proto: u8, len: usize) -> u32 {
    (src >> 16) + (src & 0xffff) + (dst >> 16) + (dst & 0xffff) + proto as u32 + len as u32
}

/// Sequence number comparison modulo 2^32.
fn seq_lt(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) < 0
}
fn seq_le(a: u32, b: u32) -> bool {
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

    fn send_frame(&mut self, frame: &[u8]) {
        if rt::send_buf(self.driver, NO_CAP, &Message::new(tag!("tx")), frame).is_ok() {
            self.frames_out += 1;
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
        if op == 1 {
            self.arp_send(2, sender_mac, sender_ip);
        }
    }

    // ---- IPv4 -----------------------------------------------------------

    /// Send an IPv4 packet whose transport header and data are in `body`.
    fn ip_send(&mut self, dst: u32, proto: u8, body: &[u8]) {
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

    // ---- TCP ------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    fn tcp_segment(&mut self, dst: u32, sport: u16, dport: u16, seq: u32, ack: u32, flags: u8, wnd: u16, data: &[u8]) {
        let mut b = [0u8; 20 + MSS];
        let mut hl = 20;
        if flags & SYN != 0 {
            // Maximum segment size option.
            b[20] = 2;
            b[21] = 4;
            put16(&mut b, 22, MSS as u16);
            hl = 24;
        }
        let n = hl + data.len().min(MSS);
        put16(&mut b, 0, sport);
        put16(&mut b, 2, dport);
        put32(&mut b, 4, seq);
        put32(&mut b, 8, ack);
        b[12] = ((hl / 4) as u8) << 4;
        b[13] = flags;
        put16(&mut b, 14, wnd);
        b[hl..n].copy_from_slice(&data[..n - hl]);
        let sum = checksum(&b[..n], pseudo(MY_IP, dst, PROTO_TCP, n));
        put16(&mut b, 16, sum);
        self.ip_send(dst, PROTO_TCP, &b[..n]);
    }

    #[allow(clippy::too_many_arguments)]
    fn reset(&mut self, dst: u32, sport: u16, dport: u16, seg_seq: u32, seg_ack: u32, flags: u8, seg_len: u32) {
        if flags & ACK != 0 {
            self.tcp_segment(dst, sport, dport, seg_ack, 0, RST, 0, &[]);
        } else {
            self.tcp_segment(dst, sport, dport, 0, seg_seq.wrapping_add(seg_len), RST | ACK, 0, &[]);
        }
    }

    /// The window we offer is the client's credit.
    fn rcv_wnd(c: &Conn) -> u16 {
        c.credit.min(u16::MAX as usize) as u16
    }

    /// Send a segment of connection `i` with the current acknowledgement
    /// and window.
    fn conn_segment(&mut self, i: usize, seq: u32, flags: u8, data: &[u8]) {
        let c = &mut self.conns[i];
        let wnd = Self::rcv_wnd(c);
        c.adv_wnd = wnd;
        let (ip, l, r, rcv) = (c.ip, c.lport, c.rport, c.rcv_nxt);
        self.tcp_segment(ip, l, r, seq, rcv, flags, wnd, data);
    }

    fn ack_now(&mut self, i: usize) {
        let nxt = self.conns[i].snd_nxt;
        self.conn_segment(i, nxt, ACK, &[]);
    }

    /// Send what can be sent: the SYN-ACK in SYN-RECEIVED, otherwise data
    /// not yet sent and then the FIN.
    fn output(&mut self, i: usize) {
        let c = &mut self.conns[i];
        if c.state == State::SynRcvd {
            let una = c.snd_una;
            self.conn_segment(i, una, SYN | ACK, &[]);
            return self.arm(i);
        }
        loop {
            let c = &mut self.conns[i];
            let in_flight = c.sent;
            let room = (c.peer_wnd as usize).saturating_sub(in_flight);
            let n = (c.len - c.sent).min(MSS).min(room);
            if n == 0 {
                break;
            }
            let mut data = [0u8; MSS];
            data[..n].copy_from_slice(&c.buf[c.sent..c.sent + n]);
            let seq = c.snd_nxt;
            c.sent += n;
            c.snd_nxt = c.snd_nxt.wrapping_add(n as u32);
            if seq_lt(c.snd_max, c.snd_nxt) {
                c.snd_max = c.snd_nxt;
            }
            self.data_segments += 1;
            if self.lossy != 0 && self.data_segments.is_multiple_of(self.lossy) {
                continue; // "lost" on the way, for testing
            }
            self.conn_segment(i, seq, ACK | PSH, &data[..n]);
        }
        let c = &mut self.conns[i];
        if c.want_fin && !c.fin_sent && !c.fin_acked && c.sent == c.len {
            c.fin_sent = true;
            let seq = c.snd_nxt;
            c.snd_nxt = c.snd_nxt.wrapping_add(1);
            if seq_lt(c.snd_max, c.snd_nxt) {
                c.snd_max = c.snd_nxt;
            }
            self.conn_segment(i, seq, FIN | ACK, &[]);
        }
        self.arm(i);
    }

    fn outstanding(c: &Conn) -> bool {
        c.state != State::Free && c.snd_una != c.snd_max
    }

    /// Start the retransmission timer if something is unacknowledged.
    fn arm(&mut self, i: usize) {
        let c = &mut self.conns[i];
        if Self::outstanding(c) && !c.rto_armed {
            c.rto_armed = true;
            c.progress = false;
            let gen = c.gen;
            self.after(RTO_MS, tag!("rto"), i as u64, gen);
        }
    }

    /// `#rto(conn, gen)`: if nothing was acknowledged for a whole period,
    /// go back to the first unacknowledged byte and send again.
    fn timeout(&mut self, i: usize, gen: u64) {
        let Some(c) = self.conns.get_mut(i) else { return };
        if c.gen != gen || c.state == State::Free {
            return;
        }
        c.rto_armed = false;
        if !Self::outstanding(c) {
            return;
        }
        if c.progress {
            return self.arm(i);
        }
        c.retries += 1;
        if c.retries > MAX_RETRIES {
            let (ip, l, r, nxt) = (c.ip, c.lport, c.rport, c.snd_nxt);
            self.tcp_segment(ip, l, r, nxt, 0, RST, 0, &[]);
            return self.free(i, true);
        }
        self.retransmits += 1;
        if c.state != State::SynRcvd {
            c.snd_nxt = c.snd_una;
            c.sent = 0;
            c.fin_sent = false;
        }
        self.output(i);
    }

    fn free(&mut self, i: usize, tell: bool) {
        let c = &mut self.conns[i];
        let was_open = c.state != State::SynRcvd && c.state != State::Free;
        let listener = c.listener;
        c.state = State::Free;
        c.gen += 1;
        if was_open {
            self.closed += 1;
            if tell {
                let _ = rt::send(listener, NO_CAP, &Message::with(tag!("closed"), [i as u64]));
            }
        }
    }

    fn tcp_input(&mut self, src: u32, b: &[u8]) {
        if b.len() < 20 || checksum(b, pseudo(src, MY_IP, PROTO_TCP, b.len())) != 0 {
            return;
        }
        let (sport, dport) = (be16(b, 0), be16(b, 2));
        let (seq, ack) = (be32(b, 4), be32(b, 8));
        let off = (b[12] >> 4) as usize * 4;
        let flags = b[13];
        if off < 20 || off > b.len() {
            return;
        }
        let data = &b[off..];
        let seg_len = data.len() as u32 + (flags & SYN != 0) as u32 + (flags & FIN != 0) as u32;
        let Some(i) = self.conns.iter().position(|c| c.state != State::Free && c.ip == src && c.rport == sport && c.lport == dport) else {
            if flags & RST != 0 {
                return;
            }
            if flags & SYN != 0 && flags & ACK == 0 {
                return self.tcp_open(src, sport, dport, seq, be16(b, 14));
            }
            return self.reset(src, dport, sport, seq, ack, flags, seg_len);
        };
        if flags & RST != 0 {
            return self.free(i, true);
        }
        let c = &mut self.conns[i];
        c.peer_wnd = be16(b, 14);
        if flags & SYN != 0 {
            // The peer did not see our SYN-ACK: send it (or an ACK) again.
            if c.state == State::SynRcvd {
                return self.output(i);
            }
            return self.ack_now(i);
        }
        if flags & ACK == 0 {
            return;
        }
        // Acknowledgement.
        if seq_lt(c.snd_una, ack) && seq_le(ack, c.snd_max) {
            let mut n = ack.wrapping_sub(c.snd_una) as usize;
            c.snd_una = ack;
            c.progress = true;
            c.retries = 0;
            if c.state == State::SynRcvd {
                n -= 1;
                c.state = State::Established;
                self.established(i);
            }
            let c = &mut self.conns[i];
            // Our FIN is the last sequence number, once it has been sent.
            if c.want_fin && n > c.len {
                c.fin_acked = true;
                n -= 1;
            }
            let data_acked = n.min(c.len);
            c.buf.copy_within(data_acked..c.len, 0);
            c.len -= data_acked;
            c.sent = c.sent.saturating_sub(data_acked);
            // After going back, the peer may have had the later segments.
            if seq_lt(c.snd_nxt, ack) {
                c.snd_nxt = ack;
            }
            if c.fin_acked && c.peer_fin {
                return self.free(i, false);
            }
            if data_acked > 0 {
                let m = Message::with(tag!("sent"), [i as u64, data_acked as u64]);
                let _ = rt::send(c.listener, NO_CAP, &m);
            }
        } else if c.state == State::SynRcvd {
            return;
        }
        // Data, in order only.
        let c = &mut self.conns[i];
        let mut ack_needed = false;
        if !data.is_empty() {
            ack_needed = true;
            // In order and within the window we offered; anything else is
            // answered with an ACK of what we have and sent again later.
            if seq == c.rcv_nxt && !c.peer_fin && data.len() <= c.credit {
                let m = Message::with(tag!("data"), [i as u64]);
                if rt::send_buf(c.listener, NO_CAP, &m, data).is_ok() {
                    c.rcv_nxt = c.rcv_nxt.wrapping_add(data.len() as u32);
                    c.credit -= data.len();
                }
            }
        }
        let c = &mut self.conns[i];
        if flags & FIN != 0 && seq.wrapping_add(data.len() as u32) == c.rcv_nxt && !c.peer_fin {
            c.rcv_nxt = c.rcv_nxt.wrapping_add(1);
            c.peer_fin = true;
            ack_needed = true;
            if c.state == State::Established {
                c.state = State::CloseWait;
            }
            let _ = rt::send(c.listener, NO_CAP, &Message::with(tag!("closed"), [i as u64]));
        }
        if ack_needed {
            self.ack_now(i);
        }
        let c = &self.conns[i];
        if c.fin_acked && c.peer_fin {
            return self.free(i, false);
        }
        self.output(i);
    }

    /// A SYN for a port with a listener: SYN-RECEIVED, send SYN-ACK.
    fn tcp_open(&mut self, src: u32, sport: u16, dport: u16, seq: u32, wnd: u16) {
        let Some(&(_, listener)) = self.tcp_listen.iter().find(|l| l.0 == dport && l.1 != NO_CAP) else {
            return self.reset(src, dport, sport, seq, 0, SYN, 1);
        };
        let Some(i) = self.conns.iter().position(|c| c.state == State::Free) else {
            return; // no room: the peer will try again
        };
        let iss = rt::time() as u32;
        let c = &mut self.conns[i];
        // Field by field: the whole struct would not fit on the handler stack.
        c.len = 0;
        c.sent = 0;
        c.want_fin = false;
        c.fin_sent = false;
        c.fin_acked = false;
        c.peer_fin = false;
        c.rto_armed = false;
        c.progress = false;
        c.retries = 0;
        c.state = State::SynRcvd;
        c.ip = src;
        c.rport = sport;
        c.lport = dport;
        c.listener = listener;
        c.snd_una = iss;
        c.snd_nxt = iss.wrapping_add(1);
        c.snd_max = c.snd_nxt;
        c.rcv_nxt = seq.wrapping_add(1);
        c.peer_wnd = wnd;
        c.credit = WINDOW as usize;
        self.output(i);
    }

    /// The handshake is complete: hand the listener a capability for the
    /// connection.
    fn established(&mut self, i: usize) {
        self.accepted += 1;
        let c = &self.conns[i];
        let Ok(cap) = rt::mint(self.me, CONN_BADGE | i as u64, rights::SEND | rights::GRANT) else {
            return;
        };
        let mut m = Message::with(tag!("accepted"), [i as u64, c.ip as u64, c.rport as u64]);
        m.caps[0] = cap;
        let _ = rt::send(c.listener, NO_CAP, &m);
        let _ = rt::drop_cap(cap);
    }

    /// `#write` through a connection capability.
    fn write(&mut self, i: usize, data: &[u8]) -> Result<(), Error> {
        let c = &mut self.conns[i];
        if !matches!(c.state, State::Established | State::CloseWait) || c.want_fin {
            return Err(Error::Dead);
        }
        if c.len + data.len() > SENDBUF {
            return Err(Error::Full);
        }
        c.buf[c.len..c.len + data.len()].copy_from_slice(data);
        c.len += data.len();
        self.output(i);
        Ok(())
    }

    /// `#read(n)`: the client has dealt with `n` more bytes.
    fn read(&mut self, i: usize, n: u64) {
        let c = &mut self.conns[i];
        c.credit = (c.credit + n as usize).min(u16::MAX as usize);
        // Tell a peer we had slowed down that it may go on.
        if c.adv_wnd < WINDOW / 2 && c.credit >= WINDOW as usize / 2 && c.state != State::Free {
            self.ack_now(i);
        }
    }

    fn close(&mut self, i: usize) {
        let c = &mut self.conns[i];
        if matches!(c.state, State::Established | State::CloseWait) {
            c.want_fin = true;
            c.state = State::Closing;
            self.output(i);
        }
    }

    fn stats(&self) -> Message {
        Message::with(tag!("netstats"), [self.frames_in, self.frames_out, self.echoes, self.datagrams << 32 | self.retransmits, self.accepted << 32 | self.closed])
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

fn stack(_state: usize, d: &Delivery) {
    let s = unsafe { &mut *core::ptr::addr_of_mut!(S) };
    if d.is_request() && d.badge & CONN_BADGE != 0 && [tag!("write"), tag!("read"), tag!("close")].contains(&d.tag) {
        let i = (d.badge & !CONN_BADGE) as usize;
        if i >= CONNS {
            return;
        }
        let r = match d.tag {
            t if t == tag!("write") => s.write(i, unsafe { d.payload() }),
            t if t == tag!("close") => {
                s.close(i);
                Ok(())
            }
            t if t == tag!("read") => {
                s.read(i, d.data[0]);
                Ok(())
            }
            _ => Err(Error::BadCap),
        };
        if d.reply != NO_CAP {
            answer(d.reply, r);
        }
        return;
    }
    match d.tag {
        t if t == tag!("frame") => {
            s.frames_in += 1;
            let f = unsafe { d.payload() };
            if f.len() < 14 || (f[0..6] != s.mac && f[0..6] != [0xff; 6]) {
                return;
            }
            match be16(f, 12) {
                ETH_ARP => s.arp_input(f),
                ETH_IP => s.ip_input(f),
                _ => {}
            }
        }
        t if t == tag!("rto") => s.timeout(d.data[0] as usize, d.data[1]),
        t if t == tag!("pingto") => s.ping_timeout(d.data[0]),
        t if t == tag!("start") => {
            s.timebase = d.data[0];
            s.mac.copy_from_slice(&d.data[1].to_be_bytes()[2..]);
            s.driver = rt::keep(d.caps[0]).expect("driver cap");
            s.timer = rt::keep(d.caps[1]).expect("timer cap");
        }
        t if t == tag!("grant") => {
            s.me = rt::keep(d.caps[0]).expect("own cap");
            let mac = s.mac.iter().fold(0u64, |a, &b| a << 8 | b as u64);
            println!("tcpip: {} up, gateway {}, mac {:012x}", Ip(MY_IP), Ip(GATEWAY), mac);
            // Announce ourselves, which also fills the gateway's ARP entry.
            s.arp_send(1, [0; 6], GATEWAY);
            if d.reply != NO_CAP {
                answer(d.reply, Ok(()));
            }
        }
        t if t == tag!("listen") => {
            let r = keep_listener(&mut s.tcp_listen, d.data[0] as u16, d.caps[0]);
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
        t if t == tag!("lossy") => s.lossy = d.data[0],
        t if t == tag!("ping") => s.ping(d.data[0] as u32, d.reply),
        t if t == tag!("stats") => {
            let _ = rt::send(d.reply, NO_CAP, &s.stats());
        }
        _ => {}
    }
}

rt::entry!(_start, stack);
