//! User-mode virtio-net driver, for the modern (version 2) virtio-mmio
//! transport. Built like the block driver (`user/blk`).
//!
//! Setup, all by messages from the root actor: `#start(mmio_va)` with caps
//! [memory actor, own domain], `#grant` with caps [DMA, IRQ line], then
//! `#init` with a continuation. The driver `#alloc`s its DMA pages, learns
//! their physical addresses with `#phys`, negotiates `VIRTIO_F_VERSION_1`
//! and `VIRTIO_NET_F_MAC`, sets up the receive queue (0) and the transmit
//! queue (1), posts every receive buffer, binds its IRQ line to
//! notification bit 0 and answers `#ok(mac)`.
//!
//! - `#attach(credit, shard)` with caps [stack shard, this actor]:
//!   received frames go to the stack's shards in batches, as `#frames(n)`
//!   with the Ethernet frames as payload, each behind a 2-byte length
//!   (little-endian), at most `credit` frames per shard (0: no
//!   limit) until the shard gives some back with `#fcredit(n, shard)`.
//!   Frames beyond that stay in the device's receive queue, where QEMU
//!   holds further ones back instead of dropping them, so a busy stack
//!   slows the network down rather than losing frames.
//!
//!   Flow steering (web server design, step 4): a TCP segment for port 80
//!   goes to shard `hash(source address, source port) mod shards`, with a
//!   keyed hash, so every segment of a connection reaches the same shard
//!   and slirp's single source address still spreads evenly. ARP goes to
//!   every shard (each needs the gateway's address); everything else
//!   (ICMP, UDP, port 7) to shard 0, which serves the message API.
//! - `#txv(shard, n)` with Ethernet frames as payload, each behind a
//!   2-byte length: each copied into a free transmit buffer and handed to
//!   the device. While all buffers are in flight a frame waits in a queue
//!   of `TXQ_LEN` frames, and the transmit queue's interrupt is on until
//!   the queue is empty. Each shard may have `TXQ_LEN / shards` frames on
//!   the way (its transmit credit, set by root); the driver gives credit
//!   back with `#tcredit(n)` as frames go to the device, so the queue
//!   never overflows. The device is notified once per run of `#txv`
//!   messages (`#kick`). Batching matters: the driver is the one actor
//!   every frame passes through, and a message costs more than the copy.
//! - `#stats` with a continuation: `#stats(rx, tx, rx_dropped, tx_dropped)`.
//!
//! On `#notify` the driver turns the receive queue's interrupts off
//! (`VRING_AVAIL_F_NO_INTERRUPT`), `#ack`s the line and handles at most
//! `BATCH` frames. While frames keep coming it sends itself `#poll` and
//! handles the next batch, without interrupts, like Linux's NAPI; only a
//! pass that finds nothing turns interrupts back on (and looks once more,
//! so a frame that arrived in between is not left waiting). Finished
//! transmit buffers are taken back when a frame is sent or the ring is
//! polled; the transmit queue never interrupts.
#![no_std]
#![no_main]

use rt::abi::{prot, tag, CapSlot, Delivery, Error, Message, NO_CAP, REPLY_NEW};
use sockring::{frame, Entry, Ring, CHUNK, RX_CHUNKS, TX_CHUNKS};

// virtio-mmio registers.
const MAGIC: usize = 0x000;
const VERSION: usize = 0x004;
const DEVICE_ID: usize = 0x008;
const DEVICE_FEATURES: usize = 0x010;
const DEVICE_FEATURES_SEL: usize = 0x014;
const DRIVER_FEATURES: usize = 0x020;
const DRIVER_FEATURES_SEL: usize = 0x024;
const QUEUE_SEL: usize = 0x030;
const QUEUE_NUM_MAX: usize = 0x034;
const QUEUE_NUM: usize = 0x038;
const QUEUE_READY: usize = 0x044;
const QUEUE_NOTIFY: usize = 0x050;
const INTERRUPT_STATUS: usize = 0x060;
const INTERRUPT_ACK: usize = 0x064;
const STATUS: usize = 0x070;
const QUEUE_DESC: usize = 0x080;
const QUEUE_DRIVER: usize = 0x090;
const QUEUE_DEVICE: usize = 0x0a0;
const CONFIG_MAC: usize = 0x100;

const S_ACK: u32 = 1;
const S_DRIVER: u32 = 2;
const S_DRIVER_OK: u32 = 4;
const S_FEATURES_OK: u32 = 8;
/// VIRTIO_NET_F_MAC is feature bit 5 of word 0.
const F_MAC: u32 = 1 << 5;
/// VIRTIO_F_VERSION_1 is feature bit 32: bit 0 of feature word 1.
const F_VERSION_1: u32 = 1;

const DESC_F_WRITE: u16 = 2;

/// `struct virtio_net_hdr` as virtio 1.0 lays it out (with `num_buffers`).
const HDR: usize = 12;
/// Descriptors per queue, and buffers per queue (one descriptor each).
const QSIZE: usize = 256;
const BUFS: usize = 256;
/// Frames waiting for a transmit buffer. While it is full the driver
/// takes no more `TX` entries from the rings.
const TXQ_LEN: usize = 1024;
/// Ring entries taken per handler run before the driver yields with
/// `#poll`.
const SQ_BATCH: usize = 128;
/// Frames handled per handler run before the driver yields with `#poll`.
const BATCH: usize = 64;
/// `VRING_AVAIL_F_NO_INTERRUPT`.
const NO_INTERRUPT: u16 = 1;
const BUF: usize = 2048;
/// Largest Ethernet frame the stack sends.
const FRAME_MAX: usize = 1514;
/// Frames waiting for a transmit buffer.
/// Free receive chunks of each shard's frame ring, and which are out.
static mut RX_FREE: [[u16; RX_CHUNKS as usize]; MAX_SHARDS] = [[0; RX_CHUNKS as usize]; MAX_SHARDS];
static mut RX_OUT: [[bool; RX_CHUNKS as usize]; MAX_SHARDS] = [[false; RX_CHUNKS as usize]; MAX_SHARDS];
fn rx_free() -> &'static mut [[u16; RX_CHUNKS as usize]; MAX_SHARDS] {
    unsafe { &mut *core::ptr::addr_of_mut!(RX_FREE) }
}
fn rx_out() -> &'static mut [[bool; RX_CHUNKS as usize]; MAX_SHARDS] {
    unsafe { &mut *core::ptr::addr_of_mut!(RX_OUT) }
}
static mut TXQ: [(u16, [u8; FRAME_MAX]); TXQ_LEN] = [(0, [0; FRAME_MAX]); TXQ_LEN];
fn txq() -> &'static mut [(u16, [u8; FRAME_MAX]); TXQ_LEN] {
    unsafe { &mut *core::ptr::addr_of_mut!(TXQ) }
}
const MAX_SHARDS: usize = 8;
/// The port whose connections are spread over the shards.
const STEERED_PORT: u16 = 80;
const RX: usize = 0;
const TX: usize = 1;

/// DMA memory: pages 0-1 hold the receive queue (descriptors on page 0,
/// the avail ring at the start of page 1 and the used ring at 0x400 in it),
/// pages 2-3 the transmit queue, then 128 pages of receive buffers and 128
/// of transmit buffers, two 2 KiB buffers per page. No structure crosses a
/// page, so the pages need not be contiguous.
const DMA_VA: u64 = 0x2000_0000;
const DMA_PAGES: usize = 4 + 2 * BUFS * BUF / 4096;
const QUEUE_OFF: [usize; 2] = [0, 0x2000];
const AVAIL: usize = 0x1000;
const USED: usize = 0x1400;

struct Queue {
    avail_idx: u16,
    used_seen: u16,
}

struct Net {
    mmio: usize,
    memory: CapSlot,
    domain: CapSlot,
    dma: CapSlot,
    line: CapSlot,
    init: CapSlot,
    /// The stack's shards, and the frame ring shared with each (its
    /// address; 0 before `#ring_attach`) with its capability.
    shards: [CapSlot; MAX_SHARDS],
    rings: [usize; MAX_SHARDS],
    ring_bufs: [CapSlot; MAX_SHARDS],
    /// Free receive chunks of each ring (`RX_FREE`).
    rx_nfree: [usize; MAX_SHARDS],
    /// Completions pushed in this handler run (the shard may need a
    /// wake-up).
    cq_pushed: [bool; MAX_SHARDS],
    /// Ring entries taken in this handler run.
    taken: usize,
    nshards: usize,
    me: CapSlot,
    /// Keys the steering hash.
    key: u64,
    /// A `#poll` to ourselves is on its way.
    polling: bool,
    /// The next frame waits for a free receive chunk of its shard's ring.
    blocked: bool,
    /// A `#kick` to ourselves is on its way.
    kick_pending: bool,
    /// Frames in `TXQ`: first and count.
    txq_head: usize,
    txq_len: usize,
    phys: [u64; DMA_PAGES],
    phys_badges: [u64; DMA_PAGES],
    q: [Queue; 2],
    tx_busy: [bool; BUFS],
    /// Free transmit buffers (a stack of them), so no frame scans
    /// `tx_busy`.
    tx_free: [u16; BUFS],
    tx_nfree: usize,
    live: bool,
    rx: u64,
    tx: u64,
    rx_dropped: u64,
    tx_dropped: u64,
}

static mut N: Net = Net {
    mmio: 0,
    memory: NO_CAP,
    domain: NO_CAP,
    dma: NO_CAP,
    line: NO_CAP,
    init: NO_CAP,
    shards: [NO_CAP; MAX_SHARDS],
    rings: [0; MAX_SHARDS],
    ring_bufs: [NO_CAP; MAX_SHARDS],
    rx_nfree: [0; MAX_SHARDS],
    cq_pushed: [false; MAX_SHARDS],
    taken: 0,
    nshards: 0,
    me: NO_CAP,
    key: 0,
    polling: false,
    blocked: false,
    kick_pending: false,
    txq_head: 0,
    txq_len: 0,
    phys: [0; DMA_PAGES],
    phys_badges: [0; DMA_PAGES],
    q: [Queue { avail_idx: 0, used_seen: 0 }, Queue { avail_idx: 0, used_seen: 0 }],
    tx_busy: [false; BUFS],
    tx_free: [0; BUFS],
    tx_nfree: 0,
    live: false,
    rx: 0,
    tx: 0,
    rx_dropped: 0,
    tx_dropped: 0,
};

fn io_fence() {
    unsafe { core::arch::asm!("fence iorw, iorw", options(nostack)) };
}

impl Net {
    fn rd(&self, off: usize) -> u32 {
        unsafe { ((self.mmio + off) as *const u32).read_volatile() }
    }
    fn wr(&self, off: usize, v: u32) {
        unsafe { ((self.mmio + off) as *mut u32).write_volatile(v) }
    }
    fn wr64(&self, off: usize, v: u64) {
        self.wr(off, v as u32);
        self.wr(off + 4, (v >> 32) as u32);
    }
    /// Physical address of the DMA memory at byte offset `off`.
    fn pa(&self, off: usize) -> u64 {
        self.phys[off / 4096] + (off % 4096) as u64
    }
    fn mem<T>(&self, off: usize) -> *mut T {
        (DMA_VA as usize + off) as *mut T
    }
    /// Offset of buffer `i` of queue `q`.
    fn buf_off(q: usize, i: usize) -> usize {
        4 * 4096 + (q * BUFS + i) * BUF
    }

    /// Reset and negotiate, set up both queues, go live. Returns the MAC.
    fn setup(&mut self) -> Result<u64, &'static str> {
        if self.rd(MAGIC) != 0x7472_6976 || self.rd(DEVICE_ID) != 1 {
            return Err("no virtio network device");
        }
        if self.rd(VERSION) != 2 {
            return Err("legacy virtio-mmio (QEMU needs -global virtio-mmio.force-legacy=false)");
        }
        self.wr(STATUS, 0);
        self.wr(STATUS, S_ACK);
        self.wr(STATUS, S_ACK | S_DRIVER);
        self.wr(DEVICE_FEATURES_SEL, 1);
        if self.rd(DEVICE_FEATURES) & F_VERSION_1 == 0 {
            return Err("device lacks VIRTIO_F_VERSION_1");
        }
        self.wr(DEVICE_FEATURES_SEL, 0);
        let mac_feature = self.rd(DEVICE_FEATURES) & F_MAC;
        // VERSION_1 and MAC, nothing else: no offloads, no merged buffers,
        // no control queue.
        self.wr(DRIVER_FEATURES_SEL, 0);
        self.wr(DRIVER_FEATURES, mac_feature);
        self.wr(DRIVER_FEATURES_SEL, 1);
        self.wr(DRIVER_FEATURES, F_VERSION_1);
        self.wr(STATUS, S_ACK | S_DRIVER | S_FEATURES_OK);
        if self.rd(STATUS) & S_FEATURES_OK == 0 {
            return Err("features rejected");
        }
        for q in [RX, TX] {
            self.wr(QUEUE_SEL, q as u32);
            if self.rd(QUEUE_READY) != 0 || (self.rd(QUEUE_NUM_MAX) as usize) < QSIZE {
                rt::println!("net: queue {} offers {} descriptors, {} needed", q, self.rd(QUEUE_NUM_MAX), QSIZE);
                return Err("virtqueue unusable");
            }
            // The pages come zeroed from #alloc: empty rings.
            let base = QUEUE_OFF[q];
            self.wr(QUEUE_NUM, QSIZE as u32);
            self.wr64(QUEUE_DESC, self.pa(base));
            self.wr64(QUEUE_DRIVER, self.pa(base + AVAIL));
            self.wr64(QUEUE_DEVICE, self.pa(base + USED));
            self.wr(QUEUE_READY, 1);
        }
        self.wr(STATUS, S_ACK | S_DRIVER | S_FEATURES_OK | S_DRIVER_OK);
        // Finished transmissions are collected without interrupts.
        self.set_flags(TX, NO_INTERRUPT);
        for i in 0..BUFS {
            self.tx_free[i] = (BUFS - 1 - i) as u16;
        }
        self.tx_nfree = BUFS;
        // Every receive buffer goes to the device; descriptor i is buffer i.
        for i in 0..BUFS {
            self.desc(RX, i, self.pa(Self::buf_off(RX, i)), BUF as u32, DESC_F_WRITE);
            self.post(RX, i);
        }
        self.kick(RX);
        let mut mac = 0u64;
        for i in 0..6 {
            mac = mac << 8 | unsafe { ((self.mmio + CONFIG_MAC + i) as *const u8).read_volatile() } as u64;
        }
        self.live = true;
        Ok(mac)
    }

    fn desc(&self, q: usize, i: usize, addr: u64, len: u32, flags: u16) {
        let d = self.mem::<u8>(QUEUE_OFF[q] + i * 16);
        unsafe {
            (d as *mut u64).write_volatile(addr);
            (d.add(8) as *mut u32).write_volatile(len);
            (d.add(12) as *mut u16).write_volatile(flags);
            (d.add(14) as *mut u16).write_volatile(0);
        }
    }

    /// Put descriptor `i` on queue `q`'s available ring.
    fn post(&mut self, q: usize, i: usize) {
        let base = QUEUE_OFF[q];
        let idx = self.q[q].avail_idx;
        unsafe { self.mem::<u16>(base + AVAIL + 4 + 2 * (idx as usize % QSIZE)).write_volatile(i as u16) };
        io_fence();
        self.q[q].avail_idx = idx.wrapping_add(1);
        unsafe { self.mem::<u16>(base + AVAIL + 2).write_volatile(self.q[q].avail_idx) };
    }

    fn set_flags(&self, q: usize, flags: u16) {
        unsafe { self.mem::<u16>(QUEUE_OFF[q] + AVAIL).write_volatile(flags) };
        io_fence();
    }

    /// Something waits in queue `q`'s used ring.
    fn pending(&self, q: usize) -> bool {
        io_fence();
        let used = unsafe { self.mem::<u16>(QUEUE_OFF[q] + USED + 2).read_volatile() };
        used != self.q[q].used_seen
    }

    /// Tell the device about new buffers, unless it said it does not need
    /// telling (`VRING_USED_F_NO_NOTIFY`: it is still working through the
    /// queue and will see them). Each notification is an exit into QEMU.
    fn kick(&self, q: usize) {
        io_fence();
        let flags = unsafe { self.mem::<u16>(QUEUE_OFF[q] + USED).read_volatile() };
        if flags & 1 == 0 {
            self.wr(QUEUE_NOTIFY, q as u32);
        }
    }

    /// Next entry of queue `q`'s used ring: (descriptor, length written).
    fn next_used(&mut self, q: usize) -> Option<(usize, usize)> {
        let e = self.peek_used(q)?;
        self.q[q].used_seen = self.q[q].used_seen.wrapping_add(1);
        Some(e)
    }

    /// The next used entry, left in place.
    fn peek_used(&self, q: usize) -> Option<(usize, usize)> {
        io_fence();
        let base = QUEUE_OFF[q];
        let used = unsafe { self.mem::<u16>(base + USED + 2).read_volatile() };
        if used == self.q[q].used_seen {
            return None;
        }
        let e = base + USED + 4 + 8 * (self.q[q].used_seen as usize % QSIZE);
        let (id, len) = unsafe { (self.mem::<u32>(e).read_volatile(), self.mem::<u32>(e + 4).read_volatile()) };
        Some((id as usize, len as usize))
    }

    fn reclaim_tx(&mut self) {
        while let Some((i, _)) = self.next_used(TX) {
            if i < BUFS && self.tx_busy[i] {
                self.tx_busy[i] = false;
                self.tx_free[self.tx_nfree] = i as u16;
                self.tx_nfree += 1;
            }
        }
    }

    /// `#tx`: hand the frame to the device, or queue it while every
    /// transmit buffer is in flight (QEMU's main thread may be busy for a
    /// while); with frames queued, the transmit queue interrupts when the
    /// device has finished some.
    fn transmit(&mut self, frame: &[u8]) {
        if !self.live || frame.len() > FRAME_MAX {
            self.tx_dropped += 1;
            return;
        }
        if self.txq_len > 0 || !self.tx_room() {
            let q = txq();
            if self.txq_len == q.len() {
                // Not while `tx_full` holds the rings back.
                self.tx_dropped += 1;
                return;
            }
            let slot = &mut q[(self.txq_head + self.txq_len) % q.len()];
            slot.0 = frame.len() as u16;
            slot.1[..frame.len()].copy_from_slice(frame);
            self.txq_len += 1;
            self.set_flags(TX, 0);
            // A buffer may have come free before interrupts were on.
            self.drain_txq();
            return;
        }
        self.put_tx(frame);
    }

    /// No room for another frame: neither a transmit buffer nor a place in
    /// the queue.
    fn tx_full(&mut self) -> bool {
        self.txq_len == TXQ_LEN || (self.txq_len > 0 && !self.tx_room())
    }

    fn tx_room(&mut self) -> bool {
        if self.tx_nfree == 0 {
            self.reclaim_tx();
        }
        self.tx_nfree > 0
    }

    /// Queued frames into the buffers that came free.
    fn drain_txq(&mut self) {
        while self.txq_len > 0 && self.tx_room() {
            let q = txq();
            let (len, f) = &q[self.txq_head];
            let f = &f[..*len as usize];
            // SAFETY of the copy: the frame stays in the queue's slot.
            let frame: &[u8] = unsafe { core::slice::from_raw_parts(f.as_ptr(), f.len()) };
            self.put_tx(frame);
            self.txq_head = (self.txq_head + 1) % q.len();
            self.txq_len -= 1;
        }
        if self.txq_len == 0 {
            self.set_flags(TX, NO_INTERRUPT);
        }
    }

    fn put_tx(&mut self, frame: &[u8]) {
        if self.tx_nfree == 0 {
            self.tx_dropped += 1;
            return;
        }
        self.tx_nfree -= 1;
        let i = self.tx_free[self.tx_nfree] as usize;
        let off = Self::buf_off(TX, i);
        unsafe {
            core::ptr::write_bytes(self.mem::<u8>(off), 0, HDR);
            core::ptr::copy_nonoverlapping(frame.as_ptr(), self.mem::<u8>(off + HDR), frame.len());
        }
        self.desc(TX, i, self.pa(off), (HDR + frame.len()) as u32, 0);
        self.tx_busy[i] = true;
        self.post(TX, i);
        // One notification for every frame queued behind this one: a
        // `#kick` to ourselves comes after the `#tx` messages already in
        // our mailbox. Each notification is an exit into QEMU, which
        // waits for QEMU's main thread.
        if !self.kick_pending {
            if self.me != NO_CAP && rt::send(self.me, NO_CAP, &Message::new(tag!("kick"))).is_ok() {
                self.kick_pending = true;
            } else {
                self.kick(TX);
            }
        }
        self.tx += 1;
    }

    /// The shards a frame goes to: one, or all (`None`).
    fn steer(&self, f: &[u8]) -> Option<usize> {
        let n = self.nshards.max(1);
        if f.len() < 14 {
            return Some(0);
        }
        match u16::from_be_bytes([f[12], f[13]]) {
            0x0806 => None,
            0x0800 if f.len() >= 34 && f[23] == 6 => {
                let ihl = (f[14] & 0xf) as usize * 4;
                if f.len() < 14 + ihl + 4 {
                    return Some(0);
                }
                let t = &f[14 + ihl..];
                let (sport, dport) = (u16::from_be_bytes([t[0], t[1]]), u16::from_be_bytes([t[2], t[3]]));
                if dport != STEERED_PORT {
                    return Some(0);
                }
                let ip = u32::from_be_bytes([f[26], f[27], f[28], f[29]]) as u64;
                Some((mix(self.key ^ ip << 32 ^ (sport as u64) << 16 ^ dport as u64) % n as u64) as usize)
            }
            _ => Some(0),
        }
    }

    fn ring(&self, k: usize) -> Ring {
        // SAFETY: mapped while we hold `ring_bufs[k]`.
        unsafe { Ring::at(self.rings[k]) }
    }

    /// Room in shard `k`'s ring for a received frame (or in every ring).
    fn has_room(&self, to: Option<usize>) -> bool {
        match to {
            Some(k) => self.rx_nfree[k] > 0,
            None => (0..self.nshards.max(1)).all(|k| self.rx_nfree[k] > 0),
        }
    }

    /// Copy a frame into a free receive chunk of shard `k`'s ring and
    /// complete `FRAME`.
    fn deliver(&mut self, k: usize, f: &[u8]) {
        if self.rings[k] == 0 || self.rx_nfree[k] == 0 {
            self.rx_dropped += 1;
            return;
        }
        self.rx_nfree[k] -= 1;
        let c = rx_free()[k][self.rx_nfree[k]];
        rx_out()[k][c as usize] = true;
        let r = self.ring(k);
        let len = f.len().min(CHUNK);
        unsafe { core::ptr::copy_nonoverlapping(f.as_ptr(), r.rx(c as u32), len) };
        let (_, mut p) = r.stack();
        // Never full: at most RX_CHUNKS completions are outstanding.
        if p.push(Entry { op: frame::FRAME, chunk: c as u32, len: len as u32, ..Default::default() }) {
            self.cq_pushed[k] = true;
            self.rx += 1;
        }
    }

    /// Take shard `k`'s submissions: frames to send and receive chunks
    /// back. Stops while no frame could be placed, and after `SQ_BATCH`
    /// entries in this handler run.
    fn take_ring(&mut self, k: usize) {
        if self.rings[k] == 0 {
            return;
        }
        let r = self.ring(k);
        let (mut c, _) = r.stack();
        let mut took = false;
        loop {
            while self.taken < SQ_BATCH && !self.tx_full() {
                // Taken (and the chunk the shard's again) only once the
                // frame has been copied.
                let Some(e) = c.peek() else { break };
                took = true;
                self.taken += 1;
                match e.op {
                    frame::TX if e.chunk < TX_CHUNKS && (e.len as usize) <= FRAME_MAX.min(CHUNK) => {
                        let f = unsafe { core::slice::from_raw_parts(r.tx(e.chunk), e.len as usize) };
                        self.transmit(f);
                    }
                    frame::FREE if e.chunk < RX_CHUNKS && rx_out()[k][e.chunk as usize] => {
                        rx_out()[k][e.chunk as usize] = false;
                        rx_free()[k][self.rx_nfree[k]] = e.chunk as u16;
                        self.rx_nfree[k] += 1;
                    }
                    _ => {}
                }
                c.advance();
            }
            if self.taken >= SQ_BATCH || self.tx_full() || !c.is_empty() {
                // Come back for the rest (on `#poll`, or when the
                // transmit queue drains).
                break;
            }
            match c.arm() {
                sockring::Armed::Go => continue,
                _ => break,
            }
        }
        if took && r.sq_room_wake_needed() {
            self.wake(k);
        }
    }

    fn take_rings(&mut self) {
        for k in 0..self.nshards {
            self.take_ring(k);
        }
    }

    /// Shards whose completion queue got entries and that wait for them
    /// get a `#fring`.
    fn wake_shards(&mut self) {
        for k in 0..self.nshards {
            if self.cq_pushed[k] {
                self.cq_pushed[k] = false;
                let (_, p) = self.ring(k).stack();
                if p.wake_needed() {
                    self.wake(k);
                }
            }
        }
    }

    fn wake(&self, k: usize) {
        let _ = rt::send(self.shards[k], NO_CAP, &Message::new(tag!("fring")));
    }

    /// Everything that may have become possible: take the rings'
    /// submissions, pass received frames on, and come back with `#poll`
    /// if the batch limit stopped either.
    fn service(&mut self) {
        self.take_rings();
        if !self.polling {
            self.poll();
            // Receive chunks may have come back, transmit buffers free.
            self.take_rings();
        }
        let left = self.taken >= SQ_BATCH;
        if left && !self.polling && self.me != NO_CAP && rt::send(self.me, NO_CAP, &Message::new(tag!("poll"))).is_ok() {
            self.polling = true;
        }
    }

    /// Pass at most `BATCH` received frames on and free finished transmit
    /// buffers. True if more frames are waiting; `blocked` if the next
    /// frame's shard has no credit (it waits for `#fcredit`).
    fn complete(&mut self) -> bool {
        let mut reposted = false;
        let mut n = 0;
        self.blocked = false;
        while n < BATCH {
            let Some((i, len)) = self.peek_used(RX) else { break };
            let frame = if i < BUFS && len > HDR {
                unsafe { core::slice::from_raw_parts(self.mem::<u8>(Self::buf_off(RX, i) + HDR), (len - HDR).min(CHUNK)) }
            } else {
                &[][..]
            };
            let to = self.steer(frame);
            if !frame.is_empty() && !self.has_room(to) {
                self.blocked = true;
                break;
            }
            let _ = self.next_used(RX);
            n += 1;
            if i >= BUFS {
                continue;
            }
            if !frame.is_empty() {
                match to {
                    Some(k) => self.deliver(k, frame),
                    None => {
                        for k in 0..self.nshards.max(1) {
                            self.deliver(k, frame);
                        }
                    }
                }
            }
            self.post(RX, i);
            reposted = true;
        }
        if reposted {
            self.kick(RX);
        }
        self.reclaim_tx();
        self.drain_txq();
        !self.blocked && self.pending(RX)
    }

    /// One pass of interrupt-free polling: handle a batch, and either come
    /// back for the next with `#poll` or turn interrupts on again.
    fn poll(&mut self) {
        if !self.live {
            return;
        }
        let mut more = self.complete();
        if self.blocked {
            // Interrupts stay off; the shard's `#fring` with chunks back
            // brings us back.
            return;
        }
        if !more {
            self.set_flags(RX, 0);
            // A frame may have come in before interrupts were back on.
            more = self.pending(RX);
            if more {
                self.set_flags(RX, NO_INTERRUPT);
            }
        }
        if more && self.me != NO_CAP && rt::send(self.me, NO_CAP, &Message::new(tag!("poll"))).is_ok() {
            self.polling = true;
        } else if more {
            // No way to come back: keep going here.
            while self.complete() {}
            self.set_flags(RX, 0);
        }
    }
}

/// A 64-bit mixer (splitmix64's finaliser).
fn mix(mut x: u64) -> u64 {
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ x >> 31
}

fn net(_state: usize, d: &Delivery) {
    let n = unsafe { &mut *core::ptr::addr_of_mut!(N) };
    match d.tag {
        // From the supervisor (the only holder of our unbadged
        // capability): fault on purpose, to try out a restart.
        t if t == tag!("crash") && d.badge == 0 && d.is_request() => {
            rt::println!("net: crashing on request");
            rt::crash();
        }
        t if t == tag!("start") => {
            n.mmio = d.data[0] as usize;
            n.memory = rt::keep(d.caps[0]).expect("memory cap");
            n.domain = rt::keep(d.caps[1]).expect("domain cap");
        }
        t if t == tag!("grant") => {
            n.dma = rt::keep(d.caps[0]).expect("dma cap");
            n.line = rt::keep(d.caps[1]).expect("line cap");
        }
        t if t == tag!("attach") => {
            let k = d.data[1] as usize;
            if k < MAX_SHARDS {
                if n.shards[k] != NO_CAP {
                    let _ = rt::drop_cap(n.shards[k]);
                }
                n.shards[k] = rt::keep(d.caps[0]).expect("stack cap");
                n.nshards = n.nshards.max(k + 1);
            }
            if n.me == NO_CAP {
                n.me = rt::keep(d.caps[1]).unwrap_or(NO_CAP);
                // Root picks the key once, so it survives our restarts.
                n.key = mix(d.data[2]);
            }
        }
        t if t == tag!("ring_attach") => {
            let k = d.data[0] as usize;
            if k < MAX_SHARDS && d.cap_pages[0] as usize >= sockring::PAGES {
                if n.ring_bufs[k] != NO_CAP {
                    let _ = rt::drop_cap(n.ring_bufs[k]);
                }
                n.ring_bufs[k] = rt::keep(d.caps[0]).expect("ring cap");
                n.rings[k] = d.cap_addr[0] as usize;
                for c in 0..RX_CHUNKS as usize {
                    rx_free()[k][c] = (RX_CHUNKS as usize - 1 - c) as u16;
                }
                n.rx_nfree[k] = RX_CHUNKS as usize;
                // Take (or arm for) the shard's first submissions.
                n.take_ring(k);
            }
        }
        t if t == tag!("init") => {
            n.init = rt::keep(d.reply).expect("init continuation");
            let mut m = Message::with(tag!("alloc"), [DMA_VA, DMA_PAGES as u64, prot::R | prot::W]);
            m.caps[0] = n.domain;
            let _ = rt::send(n.memory, NO_CAP, &m);
            for i in 0..DMA_PAGES {
                let mut m = Message::with(tag!("phys"), [DMA_VA + 4096 * i as u64]);
                m.caps = [n.domain, n.dma];
                n.phys_badges[i] = rt::send(n.memory, REPLY_NEW, &m).unwrap_or(0);
            }
        }
        t if t == tag!("phys") => {
            let Some(i) = n.phys_badges.iter().position(|&x| d.is_reply(x) && x != 0) else {
                return;
            };
            n.phys[i] = d.data[0];
            n.phys_badges[i] = 0;
            if n.phys.contains(&0) {
                return;
            }
            let reply = match n.setup() {
                Ok(mac) => {
                    let _ = rt::send(n.line, REPLY_NEW, &Message::with(tag!("subscribe"), [0]));
                    rt::println!("net: virtio-net ready, mac {:012x}, {} receive and {} transmit buffers", mac, BUFS, BUFS);
                    Message::with(tag!("ok"), [mac])
                }
                Err(e) => {
                    rt::println!("net: {}", e);
                    Message::with(tag!("error"), [Error::BadAddr.code() as u64])
                }
            };
            let _ = rt::send(n.init, NO_CAP, &reply);
        }
        t if t == tag!("error") && n.phys_badges.iter().any(|&x| d.is_reply(x)) => {
            rt::println!("net: #phys failed");
            let _ = rt::send(n.init, NO_CAP, &Message::with(tag!("error"), d.data));
        }
        t if t == tag!("stats") => {
            let _ = rt::send(d.reply, NO_CAP, &Message::with(tag!("stats"), [n.rx, n.tx, n.rx_dropped, n.tx_dropped]));
        }
        t if t == tag!("notify") => {
            if n.live {
                let isr = n.rd(INTERRUPT_STATUS);
                n.wr(INTERRUPT_ACK, isr);
                n.set_flags(RX, NO_INTERRUPT);
            }
            let _ = rt::send(n.line, NO_CAP, &Message::new(tag!("ack")));
            if n.txq_len > 0 {
                n.drain_txq();
            }
            n.service();
        }
        // A shard submitted frames or gave chunks back.
        t if t == tag!("fring") => n.service(),
        t if t == tag!("kick") => {
            n.kick_pending = false;
            n.kick(TX);
        }
        t if t == tag!("poll") => {
            n.polling = false;
            n.service();
        }
        _ => {}
    }
    n.taken = 0;
    n.wake_shards();
}

rt::entry!(_start, net);
