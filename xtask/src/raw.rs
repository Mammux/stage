//! `cargo xtask rawload`: a load generator that speaks Ethernet frames
//! straight to the guest's network card, without slirp.
//!
//! QEMU runs the card on a `-netdev stream` Unix socket (`--raw`), which
//! carries each frame behind a 4-byte big-endian length. This program
//! connects to it and plays the rest of the network: it answers ARP for
//! every address but the guest's, and runs many small TCP clients, each
//! from an address of its own in 10.1.0.0/16 (behind the gateway, so the
//! guest's ARP table needs one entry). Each client opens a connection,
//! sends keep-alive `GET`s one after another and checks every answer's
//! status and length (and body, if one is given), then closes.
//!
//! The clients are as simple as the job allows: every data segment is
//! acknowledged at once, only in-order data is taken, and a client that
//! hears nothing for a second sends its last segment again. With
//! `barrier`, every connection finishes its first exchange before any
//! goes on (so all are open at once), as in `load.rs`; the timed part is
//! the rest.
//!
//! slirp runs in QEMU's main thread, and at a few thousand requests a
//! second that thread is the bottleneck whatever the guest does; with
//! frames, the guest is.

use crate::load::Report;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

const GUEST_IP: u32 = 0x0a00_020f; // 10.0.2.15
const GATEWAY_IP: u32 = 0x0a00_0202; // 10.0.2.2
const CLIENT_NET: u32 = 0x0a01_0000; // 10.1.0.0/16
const MY_MAC: [u8; 6] = [0x52, 0x55, 0x0a, 0x00, 0x02, 0x02];
const SYN: u8 = 0x02;
const FIN: u8 = 0x01;
const RST: u8 = 0x04;
const PSH: u8 = 0x08;
const ACK: u8 = 0x10;
const WINDOW: u16 = 65535;
const RESEND: Duration = Duration::from_secs(1);

pub struct Spec {
    pub socket: PathBuf,
    pub port: u16,
    pub conns: usize,
    pub requests: usize,
    pub path: String,
    pub body: Option<Vec<u8>>,
    /// Handshakes in flight at once.
    pub parallel: usize,
    pub barrier: bool,
    pub stall: Duration,
    pub deadline: Duration,
    /// Subscribe to `/events` instead of sending requests: once every
    /// connection has the stream's header, hold them all for `hold`, call
    /// the trigger (which makes the guest push `text`), and wait until
    /// every connection has the event.
    pub events: Option<Events>,
    /// Call the trigger once this many timed exchanges are done (to crash
    /// something under load).
    pub trigger_after: Option<usize>,
    /// Clients are numbered from this one (addresses and ports), so that a
    /// second run does not reuse the first one's connections.
    pub first: usize,
}

pub struct Events {
    pub hold: Duration,
    pub text: String,
}

impl Spec {
    pub fn http(socket: PathBuf, conns: usize, requests: usize, path: &str, body: Option<Vec<u8>>) -> Spec {
        Spec {
            socket,
            port: 80,
            conns,
            requests,
            path: path.into(),
            body,
            parallel: 256,
            barrier: true,
            stall: Duration::from_secs(10),
            deadline: Duration::from_secs(120),
            events: None,
            trigger_after: None,
            first: 0,
        }
    }

    /// `conns` connections subscribed to `/events` for `hold`, then one
    /// push of `text`.
    pub fn events(socket: PathBuf, conns: usize, hold: Duration, text: &str) -> Spec {
        Spec {
            requests: 1,
            barrier: false,
            deadline: hold + Duration::from_secs(180),
            events: Some(Events { hold, text: text.into() }),
            ..Spec::http(socket, conns, 1, "/events", None)
        }
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum St {
    Idle,
    SynSent,
    /// Waiting for an answer (request sent).
    Waiting,
    /// First answer in, waiting for the barrier to lift.
    Held,
    /// Has the `/events` header; waits for the push.
    Subscribed,
    /// Our FIN sent, waiting for it to be acknowledged and the guest's.
    Closing,
    Done,
    Failed,
}

struct Conn {
    st: St,
    ip: u32,
    sport: u16,
    snd_nxt: u32,
    /// The last segment we sent with something in it: (seq, flags, data).
    last: (u32, u8, Vec<u8>),
    rcv_nxt: u32,
    fin_acked: bool,
    peer_fin: bool,
    /// The answer so far: header bytes until the blank line, then the
    /// body's length and how much of it has come.
    head: Vec<u8>,
    body_len: Option<usize>,
    body_got: usize,
    body_ok: bool,
    done: usize,
    sent_at: Instant,
    heard: Instant,
    got_event: bool,
}

struct Gen<'a> {
    spec: &'a Spec,
    sock: UnixStream,
    out: Vec<u8>,
    inbuf: Vec<u8>,
    guest_mac: [u8; 6],
    conns: Vec<Conn>,
    report: Report,
    request: Vec<u8>,
    opening: usize,
    next_open: usize,
    answered: usize,
    open_now: usize,
    timed_from: Option<Instant>,
    /// `STAGE_RAW_DEBUG`: print every frame.
    debug: bool,
    /// `STAGE_RAW_RATE`: print progress ten times a second.
    debug_rate: bool,
    kinds: [u64; 3],
    ack_states: [u64; 8],
    subscribed: usize,
    got_event: usize,
    /// The event's bytes as they arrive.
    event: Vec<u8>,
}

fn sum16(b: &[u8], mut s: u32) -> u32 {
    let mut i = 0;
    while i + 1 < b.len() {
        s += u16::from_be_bytes([b[i], b[i + 1]]) as u32;
        i += 2;
    }
    if i < b.len() {
        s += (b[i] as u32) << 8;
    }
    s
}

fn fold(mut s: u32) -> u16 {
    while s >> 16 != 0 {
        s = (s & 0xffff) + (s >> 16);
    }
    !(s as u16)
}

impl Gen<'_> {
    fn frame(&mut self, f: &[u8]) {
        if self.debug {
            eprintln!("out {} bytes: {:02x?}", f.len(), &f[..f.len().min(60)]);
        }
        self.out.extend_from_slice(&(f.len() as u32).to_be_bytes());
        self.out.extend_from_slice(f);
    }

    fn arp_reply(&mut self, req: &[u8]) {
        let (sha, spa, tpa) = (&req[22..28], &req[28..32], &req[38..42]);
        let mut f = vec![0u8; 42];
        f[0..6].copy_from_slice(sha);
        f[6..12].copy_from_slice(&MY_MAC);
        f[12..14].copy_from_slice(&0x0806u16.to_be_bytes());
        f[14..22].copy_from_slice(&[0, 1, 8, 0, 6, 4, 0, 2]);
        f[22..28].copy_from_slice(&MY_MAC);
        f[28..32].copy_from_slice(tpa);
        f[32..38].copy_from_slice(sha);
        f[38..42].copy_from_slice(spa);
        self.frame(&f);
    }

    fn segment(&mut self, i: usize, seq: u32, flags: u8, data: &[u8]) {
        let c = &self.conns[i];
        let hl = if flags & SYN != 0 { 24 } else { 20 };
        let tlen = hl + data.len();
        let mut f = vec![0u8; 34 + tlen];
        f[0..6].copy_from_slice(&self.guest_mac);
        f[6..12].copy_from_slice(&MY_MAC);
        f[12..14].copy_from_slice(&0x0800u16.to_be_bytes());
        let ip = &mut f[14..34];
        ip[0] = 0x45;
        ip[2..4].copy_from_slice(&((20 + tlen) as u16).to_be_bytes());
        ip[8] = 64;
        ip[9] = 6;
        ip[12..16].copy_from_slice(&c.ip.to_be_bytes());
        ip[16..20].copy_from_slice(&GUEST_IP.to_be_bytes());
        let s = fold(sum16(ip, 0));
        ip[10..12].copy_from_slice(&s.to_be_bytes());
        let t = &mut f[34..];
        t[0..2].copy_from_slice(&c.sport.to_be_bytes());
        t[2..4].copy_from_slice(&self.spec.port.to_be_bytes());
        t[4..8].copy_from_slice(&seq.to_be_bytes());
        let ack = if flags & SYN != 0 { 0 } else { c.rcv_nxt };
        t[8..12].copy_from_slice(&ack.to_be_bytes());
        t[12] = ((hl / 4) as u8) << 4;
        t[13] = flags | if flags & SYN != 0 { 0 } else { ACK };
        t[14..16].copy_from_slice(&WINDOW.to_be_bytes());
        if flags & SYN != 0 {
            t[20..24].copy_from_slice(&[2, 4, 0x05, 0xb4]); // MSS 1460
        }
        t[hl..].copy_from_slice(data);
        let pseudo = sum16(&c.ip.to_be_bytes(), 0) + sum16(&GUEST_IP.to_be_bytes(), 0) + 6 + tlen as u32;
        let s = fold(sum16(t, pseudo));
        t[16..18].copy_from_slice(&s.to_be_bytes());
        self.frame(&f);
    }

    /// Send a segment that carries something (SYN, data or FIN) and keep
    /// it for resending.
    fn send(&mut self, i: usize, flags: u8, data: &[u8]) {
        let seq = self.conns[i].snd_nxt;
        let len = data.len() as u32 + (flags & (SYN | FIN) != 0) as u32;
        self.conns[i].snd_nxt = seq.wrapping_add(len);
        self.conns[i].last = (seq, flags, data.to_vec());
        self.segment(i, seq, flags, data);
    }

    fn open(&mut self, i: usize) {
        let now = Instant::now();
        let c = &mut self.conns[i];
        c.st = St::SynSent;
        c.snd_nxt = (i as u32).wrapping_mul(0x9e37_79b9) ^ 0x1234_5678;
        c.sent_at = now;
        c.heard = now;
        self.opening += 1;
        self.send(i, SYN, &[]);
    }

    fn request(&mut self, i: usize) {
        let c = &mut self.conns[i];
        c.st = St::Waiting;
        c.head.clear();
        c.body_len = None;
        c.body_got = 0;
        c.body_ok = true;
        c.sent_at = Instant::now();
        let r = std::mem::take(&mut self.request);
        self.send(i, PSH, &r);
        self.request = r;
    }

    fn fail(&mut self, i: usize, why: &str) {
        let c = &mut self.conns[i];
        if matches!(c.st, St::Done | St::Failed) {
            return;
        }
        if c.done > 0 {
            self.open_now -= 1;
        }
        if c.st == St::SynSent {
            self.opening -= 1;
        }
        c.st = St::Failed;
        *self.report.failures.entry(why.into()).or_default() += 1;
    }

    /// A frame from the guest.
    fn input(&mut self, f: &[u8]) {
        if self.debug {
            eprintln!("in {} bytes: {:02x?}", f.len(), &f[..f.len().min(60)]);
        }
        if f.len() < 14 {
            return;
        }
        match u16::from_be_bytes([f[12], f[13]]) {
            0x0806 if f.len() >= 42 => {
                if u32::from_be_bytes([f[28], f[29], f[30], f[31]]) == GUEST_IP {
                    self.guest_mac.copy_from_slice(&f[22..28]);
                }
                if f[21] == 1 && u32::from_be_bytes([f[38], f[39], f[40], f[41]]) != GUEST_IP {
                    self.arp_reply(f);
                }
            }
            0x0800 if f.len() >= 54 && f[23] == 6 => self.tcp_input(&f[14..]),
            _ => {}
        }
    }

    fn tcp_input(&mut self, ip: &[u8]) {
        let ihl = (ip[0] & 0xf) as usize * 4;
        let total = (u16::from_be_bytes([ip[2], ip[3]]) as usize).min(ip.len());
        let dst = u32::from_be_bytes([ip[16], ip[17], ip[18], ip[19]]);
        let t = &ip[ihl..total];
        let i = (dst.wrapping_sub(CLIENT_NET) as usize).wrapping_sub(self.spec.first);
        if t.len() < 20 || i == 0 || i > self.conns.len() {
            return;
        }
        let i = i - 1;
        let dport = u16::from_be_bytes([t[2], t[3]]);
        if dport != self.conns[i].sport {
            return;
        }
        let seq = u32::from_be_bytes([t[4], t[5], t[6], t[7]]);
        let ack = u32::from_be_bytes([t[8], t[9], t[10], t[11]]);
        let flags = t[13];
        let data = &t[((t[12] >> 4) as usize * 4).min(t.len())..];
        if self.debug_rate {
            let k = if !data.is_empty() { 0 } else if flags & (SYN | FIN | RST) != 0 { 1 } else { 2 };
            self.kinds[k] += 1;
            if k == 2 { let st = self.conns[i].st as usize; self.ack_states[st.min(7)] += 1; }
        }
        let now = Instant::now();
        self.conns[i].heard = now;
        if flags & RST != 0 {
            return self.fail(i, "reset by the guest");
        }
        match self.conns[i].st {
            St::SynSent => {
                if flags & (SYN | ACK) == SYN | ACK && ack == self.conns[i].snd_nxt {
                    self.conns[i].rcv_nxt = seq.wrapping_add(1);
                    self.opening -= 1;
                    // The handshake's ACK rides on the first request.
                    self.request(i);
                }
                return;
            }
            St::Idle | St::Done | St::Failed => {
                if flags & FIN != 0 && self.conns[i].st == St::Done {
                    let n = self.conns[i].snd_nxt;
                    self.segment(i, n, 0, &[]);
                }
                return;
            }
            _ => {}
        }
        if flags & SYN != 0 {
            // Our ACK was lost: say it again.
            let n = self.conns[i].snd_nxt;
            return self.segment(i, n, 0, &[]);
        }
        let c = &mut self.conns[i];
        if flags & ACK != 0 && ack == c.snd_nxt && c.st == St::Closing {
            c.fin_acked = true;
        }
        let mut need_ack = false;
        if !data.is_empty() || flags & FIN != 0 {
            need_ack = true;
            if seq != c.rcv_nxt {
                // Out of order or a repeat: just acknowledge what we have.
                let n = c.snd_nxt;
                return self.segment(i, n, 0, &[]);
            }
            c.rcv_nxt = c.rcv_nxt.wrapping_add(data.len() as u32);
            if flags & FIN != 0 {
                c.rcv_nxt = c.rcv_nxt.wrapping_add(1);
                c.peer_fin = true;
            }
        }
        if c.st == St::Subscribed && !data.is_empty() {
            c.head.extend_from_slice(data);
            if !c.got_event && c.head.windows(self.event.len()).any(|w| w == self.event.as_slice()) {
                c.got_event = true;
                self.got_event += 1;
            }
            if c.head.len() > 65536 {
                c.head.clear();
            }
        } else if c.st == St::Waiting && !data.is_empty() && self.spec.events.is_some() {
            c.head.extend_from_slice(data);
            let Some(end) = c.head.windows(4).position(|w| w == b"\r\n\r\n") else {
                if c.head.len() > 4096 {
                    return self.fail(i, "answer header too long");
                }
                return self.ack(i);
            };
            let head = String::from_utf8_lossy(&c.head[..end]).into_owned();
            if !head.starts_with("HTTP/1.1 200") || !head.contains("Content-Type: text/event-stream") {
                let first = head.lines().next().unwrap_or("").to_string();
                return self.fail(i, &format!("answer {first:?} is no event stream"));
            }
            let rest = c.head.split_off(end + 4);
            c.head = rest;
            c.st = St::Subscribed;
            c.done = 1;
            self.subscribed += 1;
            self.answered += 1;
            self.open_now += 1;
            self.report.peak_open = self.report.peak_open.max(self.open_now);
        } else if c.st == St::Waiting && !data.is_empty() {
            let mut d = data;
            if c.body_len.is_none() {
                c.head.extend_from_slice(d);
                let Some(end) = c.head.windows(4).position(|w| w == b"\r\n\r\n") else {
                    if c.head.len() > 4096 {
                        return self.fail(i, "answer header too long");
                    }
                    return self.ack(i);
                };
                let head = String::from_utf8_lossy(&c.head[..end]).into_owned();
                if !head.starts_with("HTTP/1.1 200") {
                    let first = head.lines().next().unwrap_or("").to_string();
                    return self.fail(i, &format!("answer {first:?}"));
                }
                let Some(len) = head.lines().find_map(|l| l.strip_prefix("Content-Length: ")).and_then(|v| v.trim().parse().ok()) else {
                    return self.fail(i, "no Content-Length");
                };
                c.body_len = Some(len);
                let rest = c.head.split_off(end + 4);
                c.head.clear();
                c.body_got = 0;
                d = &[];
                if let Some(b) = &self.spec.body {
                    c.body_ok &= b.get(..rest.len()) == Some(&rest[..]) && b.len() == len;
                }
                c.body_got = rest.len();
            }
            if !d.is_empty() {
                if let Some(b) = &self.spec.body {
                    c.body_ok &= b.get(c.body_got..c.body_got + d.len()) == Some(d);
                }
                c.body_got += d.len();
            }
            if Some(c.body_got) == c.body_len {
                if !c.body_ok {
                    return self.fail(i, "body differs from the file");
                }
                return self.answered(i, now);
            }
            if c.body_len.is_some_and(|l| c.body_got > l) {
                return self.fail(i, "body longer than Content-Length");
            }
        } else if c.st == St::Waiting && c.peer_fin {
            return self.fail(i, "closed by the guest before answering");
        }
        let c = &mut self.conns[i];
        if c.st == St::Closing && c.fin_acked && c.peer_fin {
            c.st = St::Done;
            self.open_now -= 1;
            self.report.completed += 1;
        }
        if need_ack {
            self.ack(i);
        }
    }

    fn ack(&mut self, i: usize) {
        let n = self.conns[i].snd_nxt;
        self.segment(i, n, 0, &[]);
    }

    /// Connection `i` has a whole answer.
    fn answered(&mut self, i: usize, now: Instant) {
        let c = &mut self.conns[i];
        c.done += 1;
        if c.done == 1 {
            self.answered += 1;
            self.open_now += 1;
            self.report.peak_open = self.report.peak_open.max(self.open_now);
        } else if self.timed_from.is_some() {
            self.report.exchanges += 1;
            self.report.latencies_us.push(now.duration_since(c.sent_at).as_micros() as u64);
            if self.debug_rate && now.duration_since(c.sent_at) > Duration::from_millis(500) {
                eprintln!("slow answer conn {} ip {:x}:{} took {:?} (done {}) rcv_nxt {} snd_nxt {}", i, c.ip, c.sport, now.duration_since(c.sent_at), c.done, c.rcv_nxt, c.snd_nxt);
            }
        }
        if c.done == 1 && self.spec.barrier {
            c.st = St::Held;
            // Acknowledge now; the next request comes once all are in.
            self.ack(i);
            if self.answered == self.conns.len() {
                self.lift();
            }
            return;
        }
        self.next(i);
    }

    /// Everyone has an answer: go on, timed.
    fn lift(&mut self) {
        self.timed_from = Some(Instant::now());
        for i in 0..self.conns.len() {
            if self.conns[i].st == St::Held {
                self.next(i);
            }
        }
    }

    fn next(&mut self, i: usize) {
        if self.timed_from.is_none() && !self.spec.barrier {
            self.timed_from = Some(Instant::now());
        }
        if self.conns[i].done < self.spec.requests {
            self.request(i);
        } else {
            self.conns[i].st = St::Closing;
            self.send(i, FIN, &[]);
        }
    }

    /// Resend for connections that heard nothing for a while; fail those
    /// that made no progress for `stall`.
    fn tick(&mut self, now: Instant) {
        for i in 0..self.conns.len() {
            let c = &self.conns[i];
            if !matches!(c.st, St::SynSent | St::Waiting | St::Closing) {
                continue;
            }
            if now.duration_since(c.heard) > self.spec.stall {
                let why = format!("no progress for {:?} ({:?})", self.spec.stall, c.st);
                self.fail(i, &why);
                continue;
            }
            if now.duration_since(c.heard) > RESEND && now.duration_since(c.sent_at) > RESEND {
                let (seq, flags, data) = c.last.clone();
                if self.debug_rate {
                    eprintln!("resend conn {} state {:?} after {:?} silence, done {}", i, c.st, now.duration_since(c.heard), c.done);
                }
                self.conns[i].sent_at = now;
                self.segment(i, seq, flags, &data);
            }
        }
    }

    fn pump(&mut self) -> io::Result<bool> {
        let mut progress = false;
        let mut buf = [0u8; 65536];
        loop {
            match self.sock.read(&mut buf) {
                Ok(0) => return Err(io::Error::other("QEMU closed the socket")),
                Ok(n) => {
                    self.inbuf.extend_from_slice(&buf[..n]);
                    progress = true;
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(e),
            }
        }
        let mut at = 0;
        while self.inbuf.len() - at >= 4 {
            let len = u32::from_be_bytes(self.inbuf[at..at + 4].try_into().unwrap()) as usize;
            if self.inbuf.len() - at - 4 < len {
                break;
            }
            let f = self.inbuf[at + 4..at + 4 + len].to_vec();
            at += 4 + len;
            self.input(&f);
        }
        self.inbuf.drain(..at);
        while !self.out.is_empty() {
            match self.sock.write(&self.out) {
                Ok(n) => {
                    self.out.drain(..n);
                    progress = true;
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(e),
            }
        }
        Ok(progress)
    }

    fn wait(&self) {
        let mut p = libc::pollfd { fd: std::os::fd::AsRawFd::as_raw_fd(&self.sock), events: libc::POLLIN, revents: 0 };
        if !self.out.is_empty() {
            p.events |= libc::POLLOUT;
        }
        unsafe { libc::poll(&mut p, 1, 10) };
    }
}

/// Connections to the guest, kept open for as long as this process runs:
/// QEMU 8.2 crashes if the socket closes while it holds frames for us.
static SOCKETS: std::sync::Mutex<std::collections::BTreeMap<PathBuf, UnixStream>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

/// Drop the connection to a guest that has exited (QEMU is gone, so
/// closing it is safe).
pub fn forget(socket: &std::path::Path) {
    SOCKETS.lock().unwrap().remove(socket);
}

pub fn run(spec: &Spec, trigger: &mut dyn FnMut()) -> Report {
    let mut report = Report { conns: spec.conns, ..Default::default() };
    let start = Instant::now();
    // QEMU's stream netdev takes one client for its whole life, so every
    // run against the same socket shares one connection.
    let cached = SOCKETS.lock().unwrap().get(&spec.socket).map(|s| s.try_clone().expect("clone socket"));
    let sock = if let Some(s) = cached { s } else { loop {
        match UnixStream::connect(&spec.socket) {
            Ok(s) => break s,
            Err(e) if start.elapsed() > Duration::from_secs(10) => {
                report.failures.insert(format!("cannot connect to {}: {e}", spec.socket.display()), spec.conns);
                return report;
            }
            Err(_) => std::thread::sleep(Duration::from_millis(50)),
        }
    } };
    sock.set_nonblocking(true).expect("nonblocking");
    let now = Instant::now();
    let conns = (0..spec.conns)
        .map(|i| Conn {
            st: St::Idle,
            ip: CLIENT_NET + (spec.first + i) as u32 + 1,
            sport: 10_000 + ((spec.first + i) % 50_000) as u16,
            snd_nxt: 0,
            last: (0, 0, Vec::new()),
            rcv_nxt: 0,
            fin_acked: false,
            peer_fin: false,
            head: Vec::new(),
            body_len: None,
            body_got: 0,
            body_ok: true,
            done: 0,
            sent_at: now,
            heard: now,
            got_event: false,
        })
        .collect();
    let request = format!("GET {} HTTP/1.1\r\nHost: stage\r\n\r\n", spec.path).into_bytes();
    let mut g = Gen {
        spec,
        sock,
        out: Vec::new(),
        inbuf: Vec::new(),
        guest_mac: [0xff; 6],
        conns,
        report,
        request,
        opening: 0,
        next_open: 0,
        answered: 0,
        open_now: 0,
        timed_from: None,
        debug: std::env::var("STAGE_RAW_DEBUG").is_ok(),
        debug_rate: std::env::var("STAGE_RAW_RATE").is_ok(),
        kinds: [0; 3],
        ack_states: [0; 8],
        subscribed: 0,
        got_event: 0,
        event: spec.events.as_ref().map_or(Vec::new(), |e| format!("data: {}\n\n", e.text).into_bytes()),
    };
    // Tell the guest where the gateway is (and learn its address from the
    // answer) before the first SYN.
    let mut arp = vec![0u8; 42];
    arp[0..6].copy_from_slice(&[0xff; 6]);
    arp[6..12].copy_from_slice(&MY_MAC);
    arp[12..14].copy_from_slice(&0x0806u16.to_be_bytes());
    arp[14..22].copy_from_slice(&[0, 1, 8, 0, 6, 4, 0, 1]);
    arp[22..28].copy_from_slice(&MY_MAC);
    arp[28..32].copy_from_slice(&GATEWAY_IP.to_be_bytes());
    arp[38..42].copy_from_slice(&GUEST_IP.to_be_bytes());
    let mut last_tick = Instant::now();
    let mut last_arp: Option<Instant> = None;
    let (mut all_in, mut pushed, mut closing): (Option<Instant>, Option<Instant>, bool) = (None, None, false);
    loop {
        let now = Instant::now();
        if g.guest_mac == [0xff; 6] {
            if last_arp.is_none_or(|t| now.duration_since(t) > Duration::from_millis(200)) {
                g.frame(&arp.clone());
                last_arp = Some(now);
            }
        } else {
            while g.next_open < g.conns.len() && g.opening < spec.parallel {
                let i = g.next_open;
                g.next_open += 1;
                g.open(i);
            }
        }
        let progress = match g.pump() {
            Ok(p) => p,
            Err(e) => {
                *g.report.failures.entry(format!("socket: {e}")).or_default() += 1;
                break;
            }
        };
        if now.duration_since(last_tick) > Duration::from_millis(100) {
            if g.debug_rate {
                eprintln!("{:.1} s: {} exchanges", start.elapsed().as_secs_f64(), g.report.exchanges);
            }
            g.tick(now);
            last_tick = now;
        }
        if let (Some(n), None) = (spec.trigger_after, pushed) {
            if g.report.exchanges >= n {
                trigger();
                pushed = Some(now);
            }
        }
        if let Some(ev) = &spec.events {
            let settled = g.subscribed + g.conns.iter().filter(|c| c.st == St::Failed).count() == g.conns.len();
            if settled && all_in.is_none() {
                all_in = Some(now);
                g.timed_from = Some(now);
            }
            if let (Some(t), None) = (all_in, pushed) {
                if now.duration_since(t) >= ev.hold {
                    trigger();
                    pushed = Some(now);
                }
            }
            if let (Some(t), false) = (pushed, closing) {
                if g.got_event == g.subscribed || now.duration_since(t) > Duration::from_secs(30) {
                    g.report.notes.push(format!(
                        "events: {} subscribed, held {:.0} s, the push reached {} in {:.2} s",
                        g.subscribed,
                        ev.hold.as_secs_f64(),
                        g.got_event,
                        now.duration_since(t).as_secs_f64()
                    ));
                    closing = true;
                    for i in 0..g.conns.len() {
                        if g.conns[i].st == St::Subscribed {
                            if !g.conns[i].got_event {
                                g.fail(i, "no event");
                                continue;
                            }
                            g.conns[i].st = St::Closing;
                            g.conns[i].sent_at = now;
                            g.conns[i].heard = now;
                            g.send(i, FIN, &[]);
                        }
                    }
                }
            }
        }
        if g.conns.iter().all(|c| matches!(c.st, St::Done | St::Failed)) {
            break;
        }
        if start.elapsed() > spec.deadline {
            for i in 0..g.conns.len() {
                g.fail(i, "deadline");
            }
            break;
        }
        if !progress {
            g.wait();
        }
    }
    g.report.elapsed = g.timed_from.map_or(Duration::ZERO, |t| t.elapsed());
    // Let the last acknowledgements go out, and read until the guest is
    // quiet: QEMU 8.2 crashes if the socket closes while it holds frames
    // for us (qemu_net_queue_flush on the closed channel). The socket
    // stays open for as long as this process runs, for the same reason.
    let mut quiet = Instant::now();
    while quiet.elapsed() < Duration::from_millis(500) {
        match g.pump() {
            Ok(true) => quiet = Instant::now(),
            Ok(false) => g.wait(),
            Err(_) => break,
        }
    }
    if g.debug_rate {
        eprintln!("frames from the guest: data {}, syn/fin/rst {}, pure ack {} (by state Idle,SynSent,Waiting,Held,Closing,Done,Failed: {:?})", g.kinds[0], g.kinds[1], g.kinds[2], g.ack_states);
    }
    g.report.answered = g.answered;
    g.report.latencies_us.sort_unstable();
    SOCKETS.lock().unwrap().entry(spec.socket.clone()).or_insert(g.sock);
    g.report
}

/// `cargo xtask rawload [--socket PATH] [--conns N] [--requests M]
/// [--http PATH] [--parallel K] [--no-barrier]` against a guest started
/// with `cargo xtask run --raw PATH --args demo=net`.
pub fn main(args: impl Iterator<Item = String>) -> i32 {
    let mut spec = Spec::http(crate::raw_socket(), 2000, 20, "/", None);
    let mut it = args;
    while let Some(a) = it.next() {
        let mut val = || it.next().unwrap_or_else(|| panic!("{a} needs a value"));
        match a.as_str() {
            "--socket" => spec.socket = val().into(),
            "--conns" => spec.conns = val().parse().expect("--conns N"),
            "--requests" => spec.requests = val().parse().expect("--requests M"),
            "--http" => spec.path = val(),
            "--parallel" => spec.parallel = val().parse().expect("--parallel K"),
            "--no-barrier" => spec.barrier = false,
            // Subscribe to /events and hold for SECS; the push is up to
            // you (type `push hello` in the guest's shell).
            "--events" => {
                let hold = Duration::from_secs(val().parse().expect("--events SECS"));
                spec = Spec::events(spec.socket.clone(), spec.conns, hold, "hello");
            }
            other => {
                eprintln!("unknown option {other}");
                return 2;
            }
        }
    }
    let r = run(&spec, &mut || {});
    print!("{}", r.lines());
    if r.completed == spec.conns {
        0
    } else {
        1
    }
}
