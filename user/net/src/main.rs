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
//! - `#attach` with caps [stack]: received frames go to that actor as
//!   `#frame(len)` with the Ethernet frame as payload. A frame the stack
//!   has no room for (`Full`) is dropped: the network above recovers.
//! - `#tx` with an Ethernet frame as payload: copied into a free transmit
//!   buffer and handed to the device. Dropped if all buffers are in flight.
//! - `#stats` with a continuation: `#stats(rx, tx, rx_dropped, tx_dropped)`.
//!
//! On `#notify` the driver walks both used rings, passes received frames
//! on, re-posts their buffers, frees finished transmit buffers and `#ack`s
//! the line.
#![no_std]
#![no_main]

use rt::abi::{prot, tag, CapSlot, Delivery, Error, Message, NO_CAP, PAYLOAD_MAX, REPLY_NEW};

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
const QSIZE: usize = 16;
const BUFS: usize = 8;
const BUF: usize = 2048;
const RX: usize = 0;
const TX: usize = 1;

/// DMA memory: page 0 holds both virtqueues (receive at 0, transmit at
/// 0x800, each descriptors + avail ring + used ring); pages 1-4 the receive
/// buffers, pages 5-8 the transmit buffers, two 2 KiB buffers per page.
const DMA_VA: u64 = 0x2000_0000;
const DMA_PAGES: usize = 9;
const QUEUE_OFF: [usize; 2] = [0, 0x800];
const AVAIL: usize = 0x100;
const USED: usize = 0x200;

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
    stack: CapSlot,
    phys: [u64; DMA_PAGES],
    phys_badges: [u64; DMA_PAGES],
    q: [Queue; 2],
    tx_busy: [bool; BUFS],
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
    stack: NO_CAP,
    phys: [0; DMA_PAGES],
    phys_badges: [0; DMA_PAGES],
    q: [Queue { avail_idx: 0, used_seen: 0 }, Queue { avail_idx: 0, used_seen: 0 }],
    tx_busy: [false; BUFS],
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
        4096 + (q * BUFS + i) * BUF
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

    fn kick(&self, q: usize) {
        io_fence();
        self.wr(QUEUE_NOTIFY, q as u32);
    }

    /// Next entry of queue `q`'s used ring: (descriptor, length written).
    fn next_used(&mut self, q: usize) -> Option<(usize, usize)> {
        io_fence();
        let base = QUEUE_OFF[q];
        let used = unsafe { self.mem::<u16>(base + USED + 2).read_volatile() };
        if used == self.q[q].used_seen {
            return None;
        }
        let e = base + USED + 4 + 8 * (self.q[q].used_seen as usize % QSIZE);
        let (id, len) = unsafe { (self.mem::<u32>(e).read_volatile(), self.mem::<u32>(e + 4).read_volatile()) };
        self.q[q].used_seen = self.q[q].used_seen.wrapping_add(1);
        Some((id as usize, len as usize))
    }

    fn transmit(&mut self, frame: &[u8]) {
        let Some(i) = self.tx_busy.iter().position(|b| !b) else {
            self.tx_dropped += 1;
            return;
        };
        if !self.live || frame.len() + HDR > BUF {
            self.tx_dropped += 1;
            return;
        }
        let off = Self::buf_off(TX, i);
        unsafe {
            core::ptr::write_bytes(self.mem::<u8>(off), 0, HDR);
            core::ptr::copy_nonoverlapping(frame.as_ptr(), self.mem::<u8>(off + HDR), frame.len());
        }
        self.desc(TX, i, self.pa(off), (HDR + frame.len()) as u32, 0);
        self.tx_busy[i] = true;
        self.post(TX, i);
        self.kick(TX);
        self.tx += 1;
    }

    /// Pass received frames on and free finished transmit buffers.
    fn complete(&mut self) {
        let mut reposted = false;
        while let Some((i, len)) = self.next_used(RX) {
            if i >= BUFS {
                continue;
            }
            if len > HDR {
                let frame = unsafe { core::slice::from_raw_parts(self.mem::<u8>(Self::buf_off(RX, i) + HDR), (len - HDR).min(PAYLOAD_MAX)) };
                let m = Message::with(tag!("frame"), [frame.len() as u64]);
                if self.stack == NO_CAP || rt::send_buf(self.stack, NO_CAP, &m, frame).is_err() {
                    self.rx_dropped += 1;
                } else {
                    self.rx += 1;
                }
            }
            self.post(RX, i);
            reposted = true;
        }
        if reposted {
            self.kick(RX);
        }
        while let Some((i, _)) = self.next_used(TX) {
            if i < BUFS {
                self.tx_busy[i] = false;
            }
        }
    }
}

fn net(_state: usize, d: &Delivery) {
    let n = unsafe { &mut *core::ptr::addr_of_mut!(N) };
    match d.tag {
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
            n.stack = rt::keep(d.caps[0]).expect("stack cap");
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
                    rt::println!("net: virtio-net ready, mac {:012x}, {} receive buffers", mac, BUFS);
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
        t if t == tag!("tx") => n.transmit(unsafe { d.payload() }),
        t if t == tag!("stats") => {
            let _ = rt::send(d.reply, NO_CAP, &Message::with(tag!("stats"), [n.rx, n.tx, n.rx_dropped, n.tx_dropped]));
        }
        t if t == tag!("notify") => {
            if n.live {
                let isr = n.rd(INTERRUPT_STATUS);
                n.wr(INTERRUPT_ACK, isr);
                n.complete();
            }
            let _ = rt::send(n.line, NO_CAP, &Message::new(tag!("ack")));
        }
        t if t == tag!("poll") => n.complete(),
        _ => {}
    }
}

rt::entry!(_start, net);
