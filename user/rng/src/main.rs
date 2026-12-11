//! User-mode virtio-rng driver (SSH design, step 4), for the modern
//! (version 2) virtio-mmio transport.
//!
//! Setup, all by messages from the root actor, as for the block driver:
//! `#start(mmio_va)` with caps [memory actor, own domain], `#grant` with
//! caps [DMA, IRQ line], then `#init` with a continuation. The driver
//! `#alloc`s one page for the virtqueue and its buffer, learns its physical
//! address with `#phys`, negotiates features, sets up queue 0, binds its
//! IRQ line to notification bit 0 and answers `#ok`.
//!
//! `#read(n)` (n 1..=256) with a continuation: the device fills the buffer
//! and the driver answers `#random(n)` with the bytes as payload. One
//! request at a time; another while one is in flight gets `#error(Full)`.
//! Its only client is the `entropy` actor.
#![no_std]
#![no_main]

use rt::abi::{prot, tag, CapSlot, Delivery, Error, Message, NO_CAP, REPLY_NEW};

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

const S_ACK: u32 = 1;
const S_DRIVER: u32 = 2;
const S_DRIVER_OK: u32 = 4;
const S_FEATURES_OK: u32 = 8;
const F_VERSION_1: u32 = 1;
const DESC_F_WRITE: u16 = 2;

/// The virtio device ID of an entropy source.
const ID_RNG: u32 = 4;
const QSIZE: usize = 4;
/// Most bytes one `#read` returns.
const MAX: usize = 256;

/// One page of DMA memory: descriptors at 0, the available ring at 0x100,
/// the used ring at 0x200, the buffer at 0x400.
const DMA_VA: u64 = 0x2000_0000;
const AVAIL: usize = 0x100;
const USED: usize = 0x200;
const BUF: usize = 0x400;

struct Rng {
    mmio: usize,
    memory: CapSlot,
    domain: CapSlot,
    dma: CapSlot,
    line: CapSlot,
    init: CapSlot,
    phys: u64,
    phys_badge: u64,
    /// The continuation of the request in flight.
    waiting: CapSlot,
    avail_idx: u16,
    used_seen: u16,
}

static mut R: Rng = Rng {
    mmio: 0,
    memory: NO_CAP,
    domain: NO_CAP,
    dma: NO_CAP,
    line: NO_CAP,
    init: NO_CAP,
    phys: 0,
    phys_badge: 0,
    waiting: NO_CAP,
    avail_idx: 0,
    used_seen: 0,
};

fn io_fence() {
    unsafe { core::arch::asm!("fence iorw, iorw", options(nostack)) };
}

impl Rng {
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
    fn mem<T>(&self, off: usize) -> *mut T {
        (DMA_VA as usize + off) as *mut T
    }

    /// Reset and negotiate, set up queue 0, go live.
    fn setup(&mut self) -> Result<(), &'static str> {
        if self.rd(MAGIC) != 0x7472_6976 || self.rd(DEVICE_ID) != ID_RNG {
            return Err("no virtio entropy device");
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
        self.wr(DRIVER_FEATURES_SEL, 0);
        self.wr(DRIVER_FEATURES, 0);
        self.wr(DRIVER_FEATURES_SEL, 1);
        self.wr(DRIVER_FEATURES, F_VERSION_1);
        self.wr(STATUS, S_ACK | S_DRIVER | S_FEATURES_OK);
        if self.rd(STATUS) & S_FEATURES_OK == 0 {
            return Err("features rejected");
        }
        self.wr(QUEUE_SEL, 0);
        if self.rd(QUEUE_READY) != 0 || (self.rd(QUEUE_NUM_MAX) as usize) < QSIZE {
            return Err("queue 0 unusable");
        }
        self.wr(QUEUE_NUM, QSIZE as u32);
        self.wr64(QUEUE_DESC, self.phys);
        self.wr64(QUEUE_DRIVER, self.phys + AVAIL as u64);
        self.wr64(QUEUE_DEVICE, self.phys + USED as u64);
        self.wr(QUEUE_READY, 1);
        self.wr(STATUS, S_ACK | S_DRIVER | S_FEATURES_OK | S_DRIVER_OK);
        Ok(())
    }

    /// Hand the device the buffer to fill with `n` bytes.
    fn submit(&mut self, n: usize) {
        let d = self.mem::<u8>(0);
        unsafe {
            (d as *mut u64).write_volatile(self.phys + BUF as u64);
            (d.add(8) as *mut u32).write_volatile(n as u32);
            (d.add(12) as *mut u16).write_volatile(DESC_F_WRITE);
            (d.add(14) as *mut u16).write_volatile(0);
        }
        let i = self.avail_idx;
        unsafe { self.mem::<u16>(AVAIL + 4 + 2 * (i as usize % QSIZE)).write_volatile(0) };
        io_fence();
        self.avail_idx = i.wrapping_add(1);
        unsafe { self.mem::<u16>(AVAIL + 2).write_volatile(self.avail_idx) };
        io_fence();
        self.wr(QUEUE_NOTIFY, 0);
    }

    /// Answer the request if the device has filled the buffer.
    fn complete(&mut self) {
        io_fence();
        let used = unsafe { self.mem::<u16>(USED + 2).read_volatile() };
        if used == self.used_seen {
            return;
        }
        let e = USED + 4 + 8 * (self.used_seen as usize % QSIZE);
        let len = (unsafe { self.mem::<u32>(e + 4).read_volatile() } as usize).min(MAX);
        self.used_seen = used;
        let k = core::mem::replace(&mut self.waiting, NO_CAP);
        if k == NO_CAP {
            return;
        }
        let data = unsafe { core::slice::from_raw_parts(self.mem::<u8>(BUF), len) };
        let _ = rt::send_buf(k, NO_CAP, &Message::with(tag!("random"), [len as u64]), data);
        // The bytes are given away: do not leave a copy behind.
        unsafe { core::ptr::write_bytes(self.mem::<u8>(BUF), 0, MAX) };
    }
}

fn reply_error(reply: CapSlot, e: Error) {
    let _ = rt::send(reply, NO_CAP, &Message::with(tag!("error"), [e.code() as u64]));
}

fn rng(_state: usize, d: &Delivery) {
    let r = unsafe { &mut *core::ptr::addr_of_mut!(R) };
    match d.tag {
        t if t == tag!("start") => {
            r.mmio = d.data[0] as usize;
            r.memory = rt::keep(d.caps[0]).expect("memory cap");
            r.domain = rt::keep(d.caps[1]).expect("domain cap");
        }
        t if t == tag!("grant") => {
            r.dma = rt::keep(d.caps[0]).expect("dma cap");
            r.line = rt::keep(d.caps[1]).expect("line cap");
        }
        t if t == tag!("init") => {
            r.init = rt::keep(d.reply).expect("init continuation");
            let mut m = Message::with(tag!("alloc"), [DMA_VA, 1, prot::R | prot::W]);
            m.caps[0] = r.domain;
            let _ = rt::send(r.memory, NO_CAP, &m);
            let mut m = Message::with(tag!("phys"), [DMA_VA]);
            m.caps = [r.domain, r.dma];
            r.phys_badge = rt::send(r.memory, REPLY_NEW, &m).unwrap_or(0);
        }
        t if t == tag!("phys") && r.phys_badge != 0 && d.is_reply(r.phys_badge) => {
            r.phys = d.data[0];
            r.phys_badge = 0;
            let reply = match r.setup() {
                Ok(()) => {
                    let _ = rt::send(r.line, REPLY_NEW, &Message::with(tag!("subscribe"), [0]));
                    rt::println!("rng: virtio-rng ready, queue in DMA page {:#x}", r.phys);
                    Message::new(tag!("ok"))
                }
                Err(e) => {
                    rt::println!("rng: {}", e);
                    Message::with(tag!("error"), [Error::BadAddr.code() as u64])
                }
            };
            let _ = rt::send(r.init, NO_CAP, &reply);
        }
        t if t == tag!("error") && r.phys_badge != 0 && d.is_reply(r.phys_badge) => {
            rt::println!("rng: #phys failed");
            let _ = rt::send(r.init, NO_CAP, &Message::with(tag!("error"), d.data));
        }
        t if t == tag!("read") && d.is_request() => {
            let n = d.data[0] as usize;
            if !(1..=MAX).contains(&n) || r.phys == 0 {
                return reply_error(d.reply, Error::BadAddr);
            }
            if r.waiting != NO_CAP {
                return reply_error(d.reply, Error::Full);
            }
            let Ok(k) = rt::keep(d.reply) else { return };
            r.waiting = k;
            r.submit(n);
        }
        t if t == tag!("notify") => {
            let isr = r.rd(INTERRUPT_STATUS);
            r.wr(INTERRUPT_ACK, isr);
            r.complete();
            let _ = rt::send(r.line, NO_CAP, &Message::new(tag!("ack")));
        }
        _ => {}
    }
}

rt::entry!(_start, rng);
