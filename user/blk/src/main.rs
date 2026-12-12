//! User-mode virtio-blk driver (milestone 7), for the modern (version 2)
//! virtio-mmio transport.
//!
//! Setup, all by messages from the root actor:
//! `#start(mmio_va)` with caps [memory actor, own domain], `#grant` with
//! caps [DMA, IRQ line], then `#init` with a continuation. The driver
//! `#alloc`s five pages for the virtqueue and its buffers, learns their
//! physical addresses with `#phys` (which needs the DMA capability),
//! negotiates features, sets up queue 0, binds its IRQ line to
//! notification bit 0 and answers `#ok(capacity in sectors)`.
//!
//! `#read(sector, count)` (count 1..=4) with a continuation: the driver
//! keeps the continuation, notes descriptor chain -> request, notifies the
//! device and returns. On `#notify` it walks the used ring, answers each
//! stored continuation with `#done(status, sector)` and the data as a
//! payload, then `#ack`s the line. Up to eight requests are in flight; a
//! ninth is answered with `#error(Full)`.
//!
//! `#write(sector)` (direction 13) with 1 to 4 sectors of data as the
//! payload and a continuation: the same, answered with `#done(status,
//! sector)` and no payload once the device has the data. `#flush` with a
//! continuation asks the device to make every finished write durable
//! (`#done(0, 0)` at once if the device has no write cache to flush). A
//! read-only device answers writes with a nonzero status.
//!
//! `#crash` through the unbadged capability (only the supervisor holds
//! one) makes the driver fault, to try out supervision (direction 11): the
//! root actor restarts it in a fresh domain, and the file system finds the
//! new driver by name.
#![no_std]
#![no_main]

use protocols::blk::{self, Done, Request, Response};
use protocols::Code;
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
const CONFIG_CAPACITY: usize = 0x100;

const S_ACK: u32 = 1;
const S_DRIVER: u32 = 2;
const S_DRIVER_OK: u32 = 4;
const S_FEATURES_OK: u32 = 8;
/// VIRTIO_F_VERSION_1 is feature bit 32: bit 0 of feature word 1.
const F_VERSION_1: u32 = 1;

const DESC_F_NEXT: u16 = 1;
const DESC_F_WRITE: u16 = 2;
const BLK_T_IN: u32 = 0;
const BLK_T_OUT: u32 = 1;
const BLK_T_FLUSH: u32 = 4;
/// Feature word 0: the device is read-only; the device has a write cache
/// that `BLK_T_FLUSH` empties.
const F_RO: u32 = 1 << 5;
const F_FLUSH: u32 = 1 << 9;

/// Queue size, and requests in flight (three descriptors each).
const QSIZE: usize = 32;
const SLOTS: usize = 8;
const SECTOR: usize = 512;
const MAX_SECTORS: u64 = (PAYLOAD_MAX / SECTOR) as u64;

/// Where the driver keeps its DMA memory: page 0 holds the queue, request
/// headers and status bytes; pages 1 to 4 the data buffers, 2 KiB per
/// slot.
const DMA_VA: u64 = 0x2000_0000;
const DMA_PAGES: usize = 5;
const AVAIL: usize = 0x200;
const USED: usize = 0x300;
const HDRS: usize = 0x500;
const STATUSES: usize = 0x600;

#[derive(Clone, Copy)]
struct Slot {
    reply: CapSlot,
    kind: u32,
    sector: u64,
    count: u64,
}

struct Blk {
    mmio: usize,
    memory: CapSlot,
    domain: CapSlot,
    dma: CapSlot,
    line: CapSlot,
    init: CapSlot,
    phys: [u64; DMA_PAGES],
    phys_badges: [u64; DMA_PAGES],
    slots: [Option<Slot>; SLOTS],
    avail_idx: u16,
    used_seen: u16,
    /// The device offered `F_FLUSH` and we accepted it.
    flush: bool,
    read_only: bool,
}

static mut B: Blk = Blk {
    mmio: 0,
    memory: NO_CAP,
    domain: NO_CAP,
    dma: NO_CAP,
    line: NO_CAP,
    init: NO_CAP,
    phys: [0; DMA_PAGES],
    phys_badges: [0; DMA_PAGES],
    slots: [None; SLOTS],
    avail_idx: 0,
    used_seen: 0,
    flush: false,
    read_only: false,
};

fn io_fence() {
    unsafe { core::arch::asm!("fence iorw, iorw", options(nostack)) };
}

impl Blk {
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
    fn data_off(slot: usize) -> usize {
        4096 + slot * PAYLOAD_MAX
    }

    /// Reset and negotiate, set up queue 0, go live. Returns the capacity.
    fn setup(&mut self) -> Result<u64, &'static str> {
        if self.rd(MAGIC) != 0x7472_6976 || self.rd(DEVICE_ID) != 2 {
            return Err("no virtio block device");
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
        // Accept VERSION_1 and, if offered, FLUSH (direction 13).
        self.wr(DEVICE_FEATURES_SEL, 0);
        let f0 = self.rd(DEVICE_FEATURES);
        self.flush = f0 & F_FLUSH != 0;
        self.read_only = f0 & F_RO != 0;
        self.wr(DRIVER_FEATURES_SEL, 0);
        self.wr(DRIVER_FEATURES, f0 & F_FLUSH);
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
        // The pages come zeroed from #alloc: empty rings.
        self.wr(QUEUE_NUM, QSIZE as u32);
        self.wr64(QUEUE_DESC, self.pa(0));
        self.wr64(QUEUE_DRIVER, self.pa(AVAIL));
        self.wr64(QUEUE_DEVICE, self.pa(USED));
        self.wr(QUEUE_READY, 1);
        self.wr(STATUS, S_ACK | S_DRIVER | S_FEATURES_OK | S_DRIVER_OK);
        Ok(self.rd(CONFIG_CAPACITY) as u64 | (self.rd(CONFIG_CAPACITY + 4) as u64) << 32)
    }

    fn desc(&self, i: usize, addr: u64, len: u32, flags: u16, next: u16) {
        let d = self.mem::<u8>(i * 16);
        unsafe {
            (d as *mut u64).write_volatile(addr);
            (d.add(8) as *mut u32).write_volatile(len);
            (d.add(12) as *mut u16).write_volatile(flags);
            (d.add(14) as *mut u16).write_volatile(next);
        }
    }

    /// Queue a request of `kind` for slot `s`: a read of `count` sectors
    /// into its buffer, a write of them from it, or a flush.
    fn submit(&mut self, s: usize, kind: u32, sector: u64, count: u64) {
        let hdr = HDRS + s * 16;
        unsafe {
            self.mem::<u32>(hdr).write_volatile(kind);
            self.mem::<u32>(hdr + 4).write_volatile(0);
            self.mem::<u64>(hdr + 8).write_volatile(sector);
            self.mem::<u8>(STATUSES + s).write_volatile(0xff);
        }
        let d = 3 * s;
        if kind == BLK_T_FLUSH {
            self.desc(d, self.pa(hdr), 16, DESC_F_NEXT, (d + 2) as u16);
        } else {
            // The device writes into the buffer for a read, reads it for a write.
            let dir = if kind == BLK_T_IN { DESC_F_WRITE } else { 0 };
            self.desc(d, self.pa(hdr), 16, DESC_F_NEXT, (d + 1) as u16);
            self.desc(d + 1, self.pa(Self::data_off(s)), (count as usize * SECTOR) as u32, DESC_F_NEXT | dir, (d + 2) as u16);
        }
        self.desc(d + 2, self.pa(STATUSES + s), 1, DESC_F_WRITE, 0);
        let i = self.avail_idx;
        unsafe { self.mem::<u16>(AVAIL + 4 + 2 * (i as usize % QSIZE)).write_volatile(d as u16) };
        io_fence();
        self.avail_idx = i.wrapping_add(1);
        unsafe { self.mem::<u16>(AVAIL + 2).write_volatile(self.avail_idx) };
        io_fence();
        self.wr(QUEUE_NOTIFY, 0);
    }

    /// Answer every request the device has finished.
    fn complete(&mut self) {
        loop {
            io_fence();
            let used = unsafe { self.mem::<u16>(USED + 2).read_volatile() };
            if used == self.used_seen {
                break;
            }
            let head = unsafe { self.mem::<u32>(USED + 4 + 8 * (self.used_seen as usize % QSIZE)).read_volatile() } as usize;
            self.used_seen = self.used_seen.wrapping_add(1);
            let s = head / 3;
            let Some(req) = self.slots.get_mut(s).and_then(|x| x.take()) else {
                continue;
            };
            let status = unsafe { self.mem::<u8>(STATUSES + s).read_volatile() } as u64;
            let data = unsafe { core::slice::from_raw_parts(self.mem::<u8>(Self::data_off(s)), req.count as usize * SECTOR) };
            let data = if status == 0 && req.kind == BLK_T_IN { data } else { &[] };
            respond(req.reply, Response::Done(Done { status, sector: req.sector, data }));
        }
    }
}

fn respond(reply: CapSlot, r: Response) {
    let wire = r.encode();
    let _ = rt::send_buf(reply, NO_CAP, &wire.message, wire.payload);
}

fn reply_error(reply: CapSlot, e: Error) {
    respond(reply, Response::Error(Code::from_error(e)));
}

fn blk(_state: usize, d: &Delivery) {
    let b = unsafe { &mut *core::ptr::addr_of_mut!(B) };
    match d.tag {
        t if t == tag!("start") => {
            b.mmio = d.data[0] as usize;
            b.memory = rt::keep(d.caps[0]).expect("memory cap");
            b.domain = rt::keep(d.caps[1]).expect("domain cap");
        }
        t if t == tag!("grant") => {
            b.dma = rt::keep(d.caps[0]).expect("dma cap");
            b.line = rt::keep(d.caps[1]).expect("line cap");
        }
        t if t == tag!("init") => {
            b.init = rt::keep(d.reply).expect("init continuation");
            let mut m = Message::with(tag!("alloc"), [DMA_VA, DMA_PAGES as u64, prot::R | prot::W]);
            m.caps[0] = b.domain;
            let _ = rt::send(b.memory, NO_CAP, &m);
            for i in 0..DMA_PAGES {
                let mut m = Message::with(tag!("phys"), [DMA_VA + 4096 * i as u64]);
                m.caps = [b.domain, b.dma];
                b.phys_badges[i] = rt::send(b.memory, REPLY_NEW, &m).unwrap_or(0);
            }
        }
        t if t == tag!("phys") => {
            let Some(i) = b.phys_badges.iter().position(|&x| d.is_reply(x) && x != 0) else {
                return;
            };
            b.phys[i] = d.data[0];
            b.phys_badges[i] = 0;
            if b.phys.iter().any(|&p| p == 0) {
                return;
            }
            let reply = match b.setup() {
                Ok(capacity) => {
                    let _ = rt::send(b.line, REPLY_NEW, &Message::with(tag!("subscribe"), [0]));
                    let mode = match (b.read_only, b.flush) {
                        (true, _) => "read-only",
                        (false, true) => "writable, with a write cache",
                        (false, false) => "writable",
                    };
                    rt::println!("blk: virtio-blk ready, {} sectors, {}, queue in DMA pages at {:#x}", capacity, mode, b.phys[0]);
                    Message::with(tag!("ok"), [capacity])
                }
                Err(e) => {
                    rt::println!("blk: {}", e);
                    Message::with(tag!("error"), [Error::BadAddr.code() as u64])
                }
            };
            let _ = rt::send(b.init, NO_CAP, &reply);
        }
        t if t == tag!("error") && b.phys_badges.iter().any(|&x| d.is_reply(x)) => {
            rt::println!("blk: #phys failed");
            let _ = rt::send(b.init, NO_CAP, &Message::with(tag!("error"), d.data));
        }
        _ if blk::is_request_tag(d.tag) => {
            let Ok(Some(incoming)) = Request::decode(d, unsafe { d.payload() }) else {
                if d.is_request() {
                    reply_error(d.reply, Error::BadAddr);
                }
                return;
            };
            let (kind, sector, count, data) = match incoming.request {
                Request::Read { sector, count } => (BLK_T_IN, sector, count, &[][..]),
                Request::Write { sector, data } => (BLK_T_OUT, sector, if data.len() % SECTOR == 0 { (data.len() / SECTOR) as u64 } else { 0 }, data),
                Request::Flush if !b.flush => return respond(incoming.reply, Response::Done(Done { status: 0, sector: 0, data: &[] })),
                Request::Flush => (BLK_T_FLUSH, 0, 1, &[][..]),
            };
            if !(1..=MAX_SECTORS).contains(&count) {
                return reply_error(incoming.reply, Error::BadAddr);
            }
            let Some(s) = b.slots.iter().position(|x| x.is_none()) else {
                return reply_error(incoming.reply, Error::Full);
            };
            let Ok(reply) = rt::keep(incoming.reply) else { return };
            if kind == BLK_T_OUT {
                unsafe { core::ptr::copy_nonoverlapping(data.as_ptr(), b.mem::<u8>(Blk::data_off(s)), data.len()) };
            }
            b.slots[s] = Some(Slot { reply, kind, sector, count });
            b.submit(s, kind, sector, count);
        }
        // Fault injection for supervision (direction 11): only through the
        // unbadged capability its supervisor holds.
        t if t == tag!("crash") && d.badge == 0 && d.is_request() => {
            rt::println!("blk: crashing on request");
            rt::crash();
        }
        t if t == tag!("notify") => {
            let isr = b.rd(INTERRUPT_STATUS);
            b.wr(INTERRUPT_ACK, isr);
            b.complete();
            let _ = rt::send(b.line, NO_CAP, &Message::new(tag!("ack")));
        }
        _ => {}
    }
}

rt::entry!(_start, blk);
