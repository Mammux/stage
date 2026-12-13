//! User-mode virtio-input driver (GUI design, step 3), for QEMU's
//! keyboard and tablet on the modern (version 2) virtio-mmio transport.
//!
//! Setup, all by messages from the root actor, as for the other drivers:
//! `#start(mmio_va)` with caps [memory actor, own domain], `#grant` with
//! caps [DMA, IRQ line], `#init` with a continuation, then `#sink` with
//! caps [the compositor's input capability]. `#init` maps one DMA page,
//! negotiates, reads the device's name and, for a pointer, the range of
//! its absolute axes from the configuration space, fills the event queue
//! with 64 eight-byte buffers and answers `#ok(kind)` (1 keyboard,
//! 2 pointer).
//!
//! Events (`stage_protocols::input`): each evdev `EV_KEY` that is not a
//! mouse button goes out as `#key(code, down)`. `EV_ABS` and the button
//! keys update the pointer, which goes out as one `#pointer(x, y,
//! buttons)` at `EV_SYN`, its axes scaled to 0..65536. The driver may
//! have 64 events unacknowledged (`#ack(n)` returns credit). Out of
//! credit it leaves key events in the device's queue, so none is lost
//! unless the device's queue overflows too, and folds pointer motion
//! into the next `#pointer`.
#![no_std]
#![no_main]

use rt::abi::{prot, tag, CapSlot, Delivery, Error, Message, NO_CAP, REPLY_NEW};
use rt::domain::Memory;
use rt::exec::Executor;
use rt::protocols::input::{Request, BUTTON_LEFT, BUTTON_MIDDLE, BUTTON_RIGHT, CREDIT, POINTER_RANGE};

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
const CONFIG: usize = 0x100;

const S_ACK: u32 = 1;
const S_DRIVER: u32 = 2;
const S_DRIVER_OK: u32 = 4;
const S_FEATURES_OK: u32 = 8;
const F_VERSION_1: u32 = 1;
const DESC_F_WRITE: u16 = 2;

/// The virtio device ID of an input device.
const ID_INPUT: u32 = 18;
const QSIZE: usize = 64;

// The configuration space: `select` and `subsel` choose what the union at
// 8 holds; `size` says how many bytes of it are valid.
const CFG_ID_NAME: u8 = 0x01;
const CFG_EV_BITS: u8 = 0x11;
const CFG_ABS_INFO: u8 = 0x12;

// evdev.
const EV_SYN: u16 = 0;
const EV_KEY: u16 = 1;
const EV_ABS: u16 = 3;
const ABS_X: u16 = 0;
const ABS_Y: u16 = 1;
const BTN_LEFT: u16 = 0x110;
const BTN_RIGHT: u16 = 0x111;
const BTN_MIDDLE: u16 = 0x112;

/// One page of DMA memory: descriptors at 0, the available ring at 0x400,
/// the used ring at 0x500, the 64 event buffers at 0x800.
const DMA_VA: u64 = 0x2000_0000;
const AVAIL: usize = 0x400;
const USED: usize = 0x500;
const EVENTS: usize = 0x800;

/// What `#init` answers in `#ok`'s first word.
const KEYBOARD: u64 = 1;
const POINTER: u64 = 2;

struct Input {
    mmio: usize,
    memory: CapSlot,
    domain: CapSlot,
    dma: CapSlot,
    line: CapSlot,
    sink: CapSlot,
    phys: u64,
    avail_idx: u16,
    used_seen: u16,
    pointer: bool,
    /// Range of the absolute axes.
    max: [u32; 2],
    /// The pointer as the device last reported it, and whether it changed
    /// since the last `#pointer`.
    abs: [u32; 2],
    buttons: u64,
    moved: bool,
    credit: u64,
    sent: u64,
}

static mut I: Input = Input {
    mmio: 0,
    memory: NO_CAP,
    domain: NO_CAP,
    dma: NO_CAP,
    line: NO_CAP,
    sink: NO_CAP,
    phys: 0,
    avail_idx: 0,
    used_seen: 0,
    pointer: false,
    max: [0x7fff; 2],
    abs: [0; 2],
    buttons: 0,
    moved: false,
    credit: CREDIT,
    sent: 0,
};

static mut EXEC: Executor<2, 32> = Executor::new();

fn io_fence() {
    unsafe { core::arch::asm!("fence iorw, iorw", options(nostack)) };
}

fn mem<T>(off: usize) -> *mut T {
    (DMA_VA as usize + off) as *mut T
}

impl Input {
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
    fn cfg8(&self, off: usize) -> u8 {
        unsafe { ((self.mmio + CONFIG + off) as *const u8).read_volatile() }
    }
    fn cfg_select(&self, select: u8, subsel: u8) -> usize {
        unsafe {
            ((self.mmio + CONFIG) as *mut u8).write_volatile(select);
            ((self.mmio + CONFIG + 1) as *mut u8).write_volatile(subsel);
        }
        self.cfg8(2) as usize
    }
    fn cfg32(&self, off: usize) -> u32 {
        u32::from_le_bytes([self.cfg8(8 + off), self.cfg8(9 + off), self.cfg8(10 + off), self.cfg8(11 + off)])
    }

    /// Reset and negotiate, read the configuration, set up the event
    /// queue full of buffers, go live.
    fn setup(&mut self) -> Result<(), &'static str> {
        if self.rd(MAGIC) != 0x7472_6976 || self.rd(DEVICE_ID) != ID_INPUT {
            return Err("no virtio input device");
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
        // A pointer has absolute axes; their range scales its position.
        self.pointer = self.cfg_select(CFG_EV_BITS, EV_ABS as u8) > 0;
        if self.pointer {
            for (k, axis) in [ABS_X, ABS_Y].into_iter().enumerate() {
                if self.cfg_select(CFG_ABS_INFO, axis as u8) >= 8 {
                    self.max[k] = self.cfg32(4).max(1);
                }
            }
        }
        self.wr(QUEUE_SEL, 0);
        if self.rd(QUEUE_READY) != 0 || (self.rd(QUEUE_NUM_MAX) as usize) < QSIZE {
            return Err("event queue unusable");
        }
        self.wr(QUEUE_NUM, QSIZE as u32);
        self.wr64(QUEUE_DESC, self.phys);
        self.wr64(QUEUE_DRIVER, self.phys + AVAIL as u64);
        self.wr64(QUEUE_DEVICE, self.phys + USED as u64);
        for i in 0..QSIZE {
            let d = mem::<u8>(16 * i);
            unsafe {
                (d as *mut u64).write_volatile(self.phys + (EVENTS + 8 * i) as u64);
                (d.add(8) as *mut u32).write_volatile(8);
                (d.add(12) as *mut u16).write_volatile(DESC_F_WRITE);
                (d.add(14) as *mut u16).write_volatile(0);
            }
            self.give(i as u16);
        }
        self.wr(QUEUE_READY, 1);
        self.wr(STATUS, S_ACK | S_DRIVER | S_FEATURES_OK | S_DRIVER_OK);
        self.notify();
        Ok(())
    }

    /// The device's name, for the log.
    fn name(&self, out: &mut [u8; 32]) -> usize {
        let n = self.cfg_select(CFG_ID_NAME, 0).min(out.len());
        for (k, b) in out[..n].iter_mut().enumerate() {
            *b = self.cfg8(8 + k);
        }
        n
    }

    /// Put buffer `i` back on the available ring (seen at the next
    /// `notify`).
    fn give(&mut self, i: u16) {
        let k = self.avail_idx;
        unsafe { mem::<u16>(AVAIL + 4 + 2 * (k as usize % QSIZE)).write_volatile(i) };
        self.avail_idx = k.wrapping_add(1);
    }

    fn notify(&mut self) {
        io_fence();
        unsafe { mem::<u16>(AVAIL + 2).write_volatile(self.avail_idx) };
        io_fence();
        self.wr(QUEUE_NOTIFY, 0);
    }

    fn send(&mut self, r: Request) {
        if self.sink == NO_CAP {
            return;
        }
        if rt::send(self.sink, NO_CAP, &r.encode().message).is_ok() {
            self.credit -= 1;
            self.sent += 1;
        }
    }

    /// The pointer, scaled, if it changed and there is credit.
    fn send_pointer(&mut self) {
        if self.moved && self.credit > 0 {
            self.moved = false;
            let scale = |v: u32, max: u32| (v.min(max) as u64 * POINTER_RANGE) / (max as u64 + 1);
            let (x, y) = (scale(self.abs[0], self.max[0]), scale(self.abs[1], self.max[1]));
            self.send(Request::Pointer { x, y, buttons: self.buttons });
        }
    }

    /// Hand over the events the device has written, as far as credit goes.
    fn drain(&mut self) {
        io_fence();
        let used = unsafe { mem::<u16>(USED + 2).read_volatile() };
        let mut gave = false;
        while self.used_seen != used {
            let e = USED + 4 + 8 * (self.used_seen as usize % QSIZE);
            let id = unsafe { mem::<u32>(e).read_volatile() } as usize % QSIZE;
            let ev = mem::<u8>(EVENTS + 8 * id);
            let (ty, code, value) = unsafe { ((ev as *const u16).read_volatile(), (ev.add(2) as *const u16).read_volatile(), (ev.add(4) as *const u32).read_volatile()) };
            let button = match code {
                BTN_LEFT => BUTTON_LEFT,
                BTN_RIGHT => BUTTON_RIGHT,
                BTN_MIDDLE => BUTTON_MIDDLE,
                _ => 0,
            };
            match ty {
                EV_KEY if button != 0 => {
                    if value != 0 {
                        self.buttons |= button;
                    } else {
                        self.buttons &= !button;
                    }
                    self.moved = true;
                }
                EV_KEY => {
                    // Out of credit: leave it, and the rest, in the queue.
                    if self.credit == 0 {
                        break;
                    }
                    self.send(Request::Key { code: code as u64, down: value as u64 });
                }
                EV_ABS if code == ABS_X || code == ABS_Y => {
                    self.abs[code as usize] = value;
                    self.moved = true;
                }
                EV_SYN => self.send_pointer(),
                _ => {}
            }
            self.used_seen = self.used_seen.wrapping_add(1);
            self.give(id as u16);
            gave = true;
        }
        if gave {
            self.notify();
        }
    }
}

fn i() -> &'static mut Input {
    unsafe { &mut *core::ptr::addr_of_mut!(I) }
}

fn exec() -> &'static mut Executor<2, 32> {
    unsafe { &mut *core::ptr::addr_of_mut!(EXEC) }
}

async fn init() -> Result<u64, &'static str> {
    let s = i();
    let m = Memory(s.memory);
    m.alloc(s.domain, DMA_VA, 1, prot::R | prot::W).await.map_err(|_| "alloc DMA page")?;
    s.phys = m.phys(s.domain, DMA_VA, s.dma).await.map_err(|_| "#phys")?;
    s.setup()?;
    let _ = rt::send(s.line, REPLY_NEW, &Message::with(tag!("subscribe"), [0]));
    let mut name = [0u8; 32];
    let n = s.name(&mut name);
    let name = core::str::from_utf8(&name[..n]).unwrap_or("?");
    if s.pointer {
        rt::println!("input: {} ready, a pointer with axes 0..{} and 0..{}", name, s.max[0], s.max[1]);
        Ok(POINTER)
    } else {
        rt::println!("input: {} ready, a keyboard", name);
        Ok(KEYBOARD)
    }
}

fn input(_state: usize, d: &'static Delivery) {
    if exec().deliver(d) {
        return;
    }
    let s = i();
    match d.tag {
        t if t == tag!("start") => {
            s.mmio = d.data[0] as usize;
            s.memory = rt::keep(d.caps[0]).expect("memory cap");
            s.domain = rt::keep(d.caps[1]).expect("domain cap");
        }
        t if t == tag!("grant") => {
            s.dma = rt::keep(d.caps[0]).expect("dma cap");
            s.line = rt::keep(d.caps[1]).expect("line cap");
        }
        t if t == tag!("sink") => {
            if let Ok(k) = rt::keep(d.caps[0]) {
                // A new compositor (step 5): the old one's credit died
                // with it.
                if s.sink != NO_CAP {
                    let _ = rt::drop_cap(s.sink);
                }
                s.sink = k;
                s.credit = CREDIT;
                s.drain();
            }
        }
        t if t == tag!("init") && d.is_request() => {
            let Ok(k) = rt::keep(d.reply) else { return };
            let task = async move {
                let m = match init().await {
                    Ok(kind) => Message::with(tag!("ok"), [kind]),
                    Err(e) => {
                        rt::println!("input: {}", e);
                        Message::with(tag!("error"), [Error::BadAddr.code() as u64])
                    }
                };
                let _ = rt::send(k, NO_CAP, &m);
            };
            if exec().spawn(task).is_err() {
                let _ = rt::send(k, NO_CAP, &Message::with(tag!("error"), [Error::Full.code() as u64]));
            }
        }
        t if t == tag!("notify") => {
            let isr = s.rd(INTERRUPT_STATUS);
            s.wr(INTERRUPT_ACK, isr);
            s.drain();
            let _ = rt::send(s.line, NO_CAP, &Message::new(tag!("ack")));
        }
        t if t == tag!("ack") => {
            s.credit = (s.credit + d.data[0]).min(CREDIT);
            s.send_pointer();
            s.drain();
        }
        _ => {}
    }
}

rt::entry!(_start, input);
