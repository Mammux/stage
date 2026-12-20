//! User-mode virtio-gpu driver (GUI design, step 1), 2D only, for the
//! modern (version 2) virtio-mmio transport.
//!
//! Setup, all by messages from the root actor, as for the other drivers:
//! `#start(mmio_va)` with caps [memory actor, own domain], `#grant` with
//! caps [DMA, IRQ line], then `#init` with a continuation. `#init` runs one
//! task: it maps the queue and command pages and the cursor image, learns
//! their physical addresses with `#phys`, negotiates, sets up the control
//! queue (0) and the cursor queue (1), and asks the device for its display
//! mode. Then it allocates the framebuffer as a buffer capability (at most
//! 1,024 pages), gives the device its pages as the backing of a 2D
//! resource, shows that resource on scanout 0 and answers `#ok`.
//!
//! Requests (`stage_protocols::gpu`): `#mode` answers with the size and a
//! writable second capability to the framebuffer; `#flush(x, y, w, h)`
//! transfers that rectangle to the host and flushes it, then answers
//! `#ok` (one at a time: another `#flush` while one runs gets
//! `#error(Full)`, as does another `#mode` while one runs);
//! `#cursor(x, y, visible)` moves the cursor plane without an answer.
//! A visible cursor sends its image again at most every 100 ms while it
//! moves, so a host display that lost it shows it again.
//!
//! The control queue is answered through the interrupt: a task submits
//! its commands and waits for notification bit 0. The device handles the
//! cursor queue at once, so cursor moves are fire and forget; a move that
//! finds the last one still queued waits for the next interrupt.
#![no_std]
#![no_main]

use rt::abi::{prot, rights, tag, CapSlot, Delivery, Error, Message, NO_CAP, REPLY_NEW};
use rt::domain::Memory;
use rt::exec::{notified, Executor};
use rt::gpu::{Request, Response};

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
const DESC_F_NEXT: u16 = 1;
const DESC_F_WRITE: u16 = 2;

/// The virtio device ID of a GPU.
const ID_GPU: u32 = 16;
const QSIZE: usize = 16;

// virtio-gpu commands and answers.
const CMD_GET_DISPLAY_INFO: u32 = 0x0100;
const CMD_RESOURCE_CREATE_2D: u32 = 0x0101;
const CMD_SET_SCANOUT: u32 = 0x0103;
const CMD_RESOURCE_FLUSH: u32 = 0x0104;
const CMD_TRANSFER_TO_HOST_2D: u32 = 0x0105;
const CMD_RESOURCE_ATTACH_BACKING: u32 = 0x0106;
const CMD_UPDATE_CURSOR: u32 = 0x0300;
const CMD_MOVE_CURSOR: u32 = 0x0301;
const RESP_OK_NODATA: u32 = 0x1100;
const RESP_OK_DISPLAY_INFO: u32 = 0x1101;
const FORMAT_B8G8R8A8: u32 = 1;
const FORMAT_B8G8R8X8: u32 = 2;

/// The framebuffer's resource and the cursor's.
const FB: u32 = 1;
const CURSOR: u32 = 2;
const CURSOR_SIZE: u32 = 64;
/// How often a moving cursor sends its image again: 100 ms of `rt::time`
/// ticks (10 MHz on QEMU `virt`).
const CURSOR_RESEND: u64 = 1_000_000;

/// The mode when the device reports none.
const DEFAULT_MODE: (u32, u32) = (1280, 1024);
/// Most pages a buffer capability can hold.
const MAX_FB_PAGES: u64 = rt::abi::layout::BUF_MAX_PAGES as u64;

/// Twelve pages of DMA memory: the control queue (page 0) and the cursor
/// queue (page 1), each with its descriptors at 0, available ring at
/// 0x100 and used ring at 0x200; two control commands and their answers
/// (page 2: request at 0 and 0x800, answer at 0x400 and 0xc00); the cursor
/// command (page 3); and the framebuffer's backing entries (pages 4 to
/// 11, 256 to a page: one per framebuffer page at worst).
/// Queues hold 16 descriptors (256 bytes, up to the available ring), as
/// many as an attach of eight entry pages takes with room to spare.
const DMA_VA: u64 = 0x2000_0000;
const DMA_PAGES: usize = 12;
const AVAIL: usize = 0x100;
const USED: usize = 0x200;
const CTRL_Q: usize = 0;
const CURSOR_Q: usize = 1;
const CMDS: usize = 2;
const CURSOR_CMD: usize = 3;
const ENTRIES: usize = 4;
const ENTRY_PAGES: usize = 8;
/// The cursor image, 64 × 64 × 4 bytes.
const CURSOR_VA: u64 = 0x2100_0000;
const CURSOR_PAGES: usize = 4;

struct Queue {
    /// Which DMA page holds it, and its number on the device.
    page: usize,
    index: u32,
    avail_idx: u16,
    used_seen: u16,
}

struct Gpu {
    mmio: usize,
    memory: CapSlot,
    domain: CapSlot,
    dma: CapSlot,
    line: CapSlot,
    /// Physical address of each DMA page and cursor page.
    phys: [u64; DMA_PAGES],
    cursor_phys: [u64; CURSOR_PAGES],
    ctrl: Queue,
    cursor: Queue,
    width: u32,
    height: u32,
    stride: u32,
    /// The framebuffer (kept by the driver) and where it is mapped.
    fb: CapSlot,
    fb_va: u64,
    ready: bool,
    /// A `#flush` is running (it uses the control queue's two command
    /// slots), and a `#mode` is running (its `#share` has the framebuffer
    /// capability away at the memory actor). Each excludes only its own
    /// kind: the compositor flushes while the root actor asks for `#mode`.
    flushing: bool,
    sharing: bool,
    /// The cursor resource is attached and shown.
    cursor_on: bool,
    /// A cursor move that waits for the last one: (x, y, visible).
    cursor_next: Option<(u32, u32, bool)>,
    /// When the cursor image was last sent (`rt::time` ticks).
    cursor_sent: u64,
}

static mut G: Gpu = Gpu {
    mmio: 0,
    memory: NO_CAP,
    domain: NO_CAP,
    dma: NO_CAP,
    line: NO_CAP,
    phys: [0; DMA_PAGES],
    cursor_phys: [0; CURSOR_PAGES],
    ctrl: Queue { page: CTRL_Q, index: 0, avail_idx: 0, used_seen: 0 },
    cursor: Queue { page: CURSOR_Q, index: 1, avail_idx: 0, used_seen: 0 },
    width: 0,
    height: 0,
    stride: 0,
    fb: NO_CAP,
    fb_va: 0,
    ready: false,
    flushing: false,
    sharing: false,
    cursor_on: false,
    cursor_next: None,
    cursor_sent: 0,
};

static mut EXEC: Executor<4, 64> = Executor::new();
/// The framebuffer's physical pages, while `init` attaches them.
static mut PAS: [u64; MAX_FB_PAGES as usize] = [0; MAX_FB_PAGES as usize];

fn g() -> &'static mut Gpu {
    unsafe { &mut *core::ptr::addr_of_mut!(G) }
}

fn exec() -> &'static mut Executor<4, 64> {
    unsafe { &mut *core::ptr::addr_of_mut!(EXEC) }
}

fn io_fence() {
    unsafe { core::arch::asm!("fence iorw, iorw", options(nostack)) };
}

/// A byte offset into the DMA pages: `page`, then `off` within it.
fn dma<T>(page: usize, off: usize) -> *mut T {
    (DMA_VA as usize + page * 4096 + off) as *mut T
}

fn put32(page: usize, off: usize, v: u32) {
    unsafe { dma::<u32>(page, off).write_volatile(v) }
}

fn put64(page: usize, off: usize, v: u64) {
    unsafe { dma::<u64>(page, off).write_volatile(v) }
}

fn get32(page: usize, off: usize) -> u32 {
    unsafe { dma::<u32>(page, off).read_volatile() }
}

/// Where control command `k` (0 or 1) and its answer live.
const fn req_off(k: usize) -> usize {
    k * 0x800
}
const fn resp_off(k: usize) -> usize {
    k * 0x800 + 0x400
}

impl Gpu {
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

    fn pa(&self, page: usize, off: usize) -> u64 {
        self.phys[page] + off as u64
    }

    /// Reset and negotiate, set up both queues, go live.
    fn setup(&mut self) -> Result<(), &'static str> {
        if self.rd(MAGIC) != 0x7472_6976 || self.rd(DEVICE_ID) != ID_GPU {
            return Err("no virtio GPU");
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
        // No 3D, no EDID: 2D resources only.
        self.wr(DRIVER_FEATURES_SEL, 0);
        self.wr(DRIVER_FEATURES, 0);
        self.wr(DRIVER_FEATURES_SEL, 1);
        self.wr(DRIVER_FEATURES, F_VERSION_1);
        self.wr(STATUS, S_ACK | S_DRIVER | S_FEATURES_OK);
        if self.rd(STATUS) & S_FEATURES_OK == 0 {
            return Err("features rejected");
        }
        for q in [CTRL_Q, CURSOR_Q] {
            self.wr(QUEUE_SEL, q as u32);
            if self.rd(QUEUE_READY) != 0 || (self.rd(QUEUE_NUM_MAX) as usize) < QSIZE {
                return Err("queue unusable");
            }
            self.wr(QUEUE_NUM, QSIZE as u32);
            self.wr64(QUEUE_DESC, self.pa(q, 0));
            self.wr64(QUEUE_DRIVER, self.pa(q, AVAIL));
            self.wr64(QUEUE_DEVICE, self.pa(q, USED));
            self.wr(QUEUE_READY, 1);
        }
        self.wr(STATUS, S_ACK | S_DRIVER | S_FEATURES_OK | S_DRIVER_OK);
        Ok(())
    }

    /// Put chains of (physical address, length, device writes) on queue
    /// `q`, descriptors from `first` on, and tell the device.
    fn submit(&mut self, cursor: bool, chains: &[&[(u64, u32, bool)]]) {
        let q = if cursor { &mut self.cursor } else { &mut self.ctrl };
        let page = q.page;
        let mut d = 0usize;
        for chain in chains {
            let head = d;
            for (k, &(addr, len, write)) in chain.iter().enumerate() {
                let last = k + 1 == chain.len();
                let off = d * 16;
                put64(page, off, addr);
                put32(page, off + 8, len);
                let flags = if write { DESC_F_WRITE } else { 0 } | if last { 0 } else { DESC_F_NEXT };
                put32(page, off + 12, flags as u32 | ((d as u32 + 1) << 16));
                d += 1;
            }
            let i = q.avail_idx;
            unsafe { dma::<u16>(page, AVAIL + 4 + 2 * (i as usize % QSIZE)).write_volatile(head as u16) };
            q.avail_idx = i.wrapping_add(1);
        }
        io_fence();
        unsafe { dma::<u16>(page, AVAIL + 2).write_volatile(q.avail_idx) };
        io_fence();
        let index = q.index;
        self.wr(QUEUE_NOTIFY, index);
    }

    /// Whether the device has used everything put on a queue, and if so,
    /// remember that.
    fn drained(&mut self, cursor: bool) -> bool {
        io_fence();
        let q = if cursor { &mut self.cursor } else { &mut self.ctrl };
        let used = unsafe { dma::<u16>(q.page, USED + 2).read_volatile() };
        q.used_seen = used;
        used == q.avail_idx
    }

    /// Acknowledge an interrupt: at the device and at the IRQ line.
    fn ack_irq(&mut self) {
        let isr = self.rd(INTERRUPT_STATUS);
        self.wr(INTERRUPT_ACK, isr);
        let _ = rt::send(self.line, NO_CAP, &Message::new(tag!("ack")));
        self.cursor_pending();
    }

    /// Send a cursor move that waited, if the queue is free now.
    fn cursor_pending(&mut self) {
        if let Some((x, y, v)) = self.cursor_next {
            if self.drained(true) {
                self.cursor_next = None;
                self.cursor_cmd(x, y, v);
            }
        }
    }

    /// Show, move or hide the cursor.
    fn cursor_cmd(&mut self, x: u32, y: u32, visible: bool) {
        if !self.drained(true) {
            self.cursor_next = Some((x, y, visible));
            return;
        }
        // The image goes again with a move now and then: a host display
        // can drop it (QEMU's GTK window shows no pointer after a grab and
        // release or a change of console), and the device has no way to
        // ask for it again.
        let now = rt::time();
        let update = visible != self.cursor_on || (visible && now.wrapping_sub(self.cursor_sent) >= CURSOR_RESEND);
        if update {
            self.cursor_sent = now;
        }
        self.cursor_on = visible;
        let c = CURSOR_CMD;
        for off in (0..56).step_by(4) {
            put32(c, off, 0);
        }
        put32(c, 0, if update { CMD_UPDATE_CURSOR } else { CMD_MOVE_CURSOR });
        put32(c, 28, x.min(self.width.saturating_sub(1)));
        put32(c, 32, y.min(self.height.saturating_sub(1)));
        put32(c, 40, if visible { CURSOR } else { 0 });
        let pa = self.pa(c, 0);
        self.submit(true, &[&[(pa, 56, false)]]);
    }
}

/// Clear control command `k`'s request and answer and write its header.
fn header(k: usize, cmd: u32) {
    for off in (0..0x800).step_by(8) {
        put64(CMDS, req_off(k) + off, 0);
    }
    put32(CMDS, req_off(k), cmd);
}

/// Run the control commands already written into slots 0..n, each with a
/// request of `len[k]` bytes and an answer of `resp[k]` bytes, and wait
/// for the device to answer them all. The answers' types.
async fn control(chains: &[&[(u64, u32, bool)]]) -> [u32; 2] {
    let g = g();
    g.submit(false, chains);
    loop {
        if g.drained(false) {
            break;
        }
        notified(1).await;
        g.ack_irq();
    }
    [get32(CMDS, resp_off(0)), get32(CMDS, resp_off(1))]
}

/// One control command in slot 0 with a `len`-byte request and an answer
/// of `resp` bytes; its answer's type.
async fn command(len: u32, resp: u32) -> u32 {
    let g = g();
    let (rq, rs) = (g.pa(CMDS, req_off(0)), g.pa(CMDS, resp_off(0)));
    control(&[&[(rq, len, false), (rs, resp, true)]]).await[0]
}

fn check(got: u32, want: u32, what: &'static str) -> Result<(), &'static str> {
    if got == want {
        Ok(())
    } else {
        rt::println!("gpu: {} answered {:#x}", what, got);
        Err(what)
    }
}

/// Create 2D resource `id` and attach the backing pages listed in the
/// entry pages (`entries` of them).
async fn resource(id: u32, format: u32, w: u32, h: u32, entries: usize) -> Result<(), &'static str> {
    header(0, CMD_RESOURCE_CREATE_2D);
    put32(CMDS, 24, id);
    put32(CMDS, 28, format);
    put32(CMDS, 32, w);
    put32(CMDS, 36, h);
    check(command(40, 24).await, RESP_OK_NODATA, "RESOURCE_CREATE_2D")?;
    header(0, CMD_RESOURCE_ATTACH_BACKING);
    put32(CMDS, 24, id);
    put32(CMDS, 28, entries as u32);
    let g = g();
    let mut chain = [(0u64, 0u32, false); ENTRY_PAGES + 2];
    chain[0] = (g.pa(CMDS, 0), 32, false);
    let pages = (entries * 16).div_ceil(4096);
    for p in 0..pages {
        let bytes = (entries * 16 - p * 4096).min(4096);
        chain[1 + p] = (g.pa(ENTRIES + p, 0), bytes as u32, false);
    }
    chain[1 + pages] = (g.pa(CMDS, resp_off(0)), 24, true);
    let t = control(&[&chain[..pages + 2]]).await[0];
    check(t, RESP_OK_NODATA, "RESOURCE_ATTACH_BACKING")
}

/// Write the backing entries for these pages, merging physically
/// contiguous runs; how many entries.
fn entries(pages: impl Iterator<Item = u64>) -> usize {
    let mut n = 0usize;
    let mut run: Option<(u64, u32)> = None;
    let emit = |n: &mut usize, (addr, len): (u64, u32)| {
        let (page, off) = (ENTRIES + *n * 16 / 4096, *n * 16 % 4096);
        put64(page, off, addr);
        put32(page, off + 8, len);
        put32(page, off + 12, 0);
        *n += 1;
    };
    for pa in pages {
        run = match run {
            Some((a, l)) if a + l as u64 == pa => Some((a, l + 4096)),
            Some(r) => {
                emit(&mut n, r);
                Some((pa, 4096))
            }
            None => Some((pa, 4096)),
        };
    }
    if let Some(r) = run {
        emit(&mut n, r);
    }
    n
}

/// Transfer `x, y, w, h` of resource `id` (rows `stride` bytes) to the
/// host into command slot `k`.
fn transfer(k: usize, id: u32, stride: u32, x: u32, y: u32, w: u32, h: u32) {
    header(k, CMD_TRANSFER_TO_HOST_2D);
    let o = req_off(k);
    put32(CMDS, o + 24, x);
    put32(CMDS, o + 28, y);
    put32(CMDS, o + 32, w);
    put32(CMDS, o + 36, h);
    put64(CMDS, o + 40, y as u64 * stride as u64 + x as u64 * 4);
    put32(CMDS, o + 48, id);
}

/// Transfer and flush a rectangle of the framebuffer.
async fn flush(x: u32, y: u32, w: u32, h: u32) -> Result<(), &'static str> {
    let g = g();
    let (x, y) = (x.min(g.width), y.min(g.height));
    let (w, h) = (w.min(g.width - x), h.min(g.height - y));
    if w == 0 || h == 0 {
        return Ok(());
    }
    transfer(0, FB, g.stride, x, y, w, h);
    header(1, CMD_RESOURCE_FLUSH);
    let o = req_off(1);
    put32(CMDS, o + 24, x);
    put32(CMDS, o + 28, y);
    put32(CMDS, o + 32, w);
    put32(CMDS, o + 36, h);
    put32(CMDS, o + 40, FB);
    let c0 = [(g.pa(CMDS, req_off(0)), 56, false), (g.pa(CMDS, resp_off(0)), 24, true)];
    let c1 = [(g.pa(CMDS, req_off(1)), 48, false), (g.pa(CMDS, resp_off(1)), 24, true)];
    let [a, b] = control(&[&c0, &c1]).await;
    check(a, RESP_OK_NODATA, "TRANSFER_TO_HOST_2D")?;
    check(b, RESP_OK_NODATA, "RESOURCE_FLUSH")
}

/// The cursor image: an arrow, black outline, white inside, in
/// `B8G8R8A8` (0xAARRGGBB).
fn draw_cursor() {
    const ARROW: [&[u8]; 19] = [
        b"X", b"XX", b"X.X", b"X..X", b"X...X", b"X....X", b"X.....X", b"X......X", b"X.......X", b"X........X",
        b"X.........X", b"X..........X", b"X......XXXXX", b"X...X..X", b"X..XX..X", b"X.X  X..X", b"XX   X..X", b"X     X..X",
        b"      XXX",
    ];
    let px = CURSOR_VA as *mut u32;
    for (y, row) in ARROW.iter().enumerate() {
        for (x, &c) in row.iter().enumerate() {
            let v = match c {
                b'X' => 0xff00_0000,
                b'.' => 0xffff_ffff,
                _ => 0,
            };
            unsafe { px.add(y * CURSOR_SIZE as usize + x).write_volatile(v) };
        }
    }
}

/// Set up the device and the framebuffer. `asked` is the size asked for
/// at boot (`screen=`), or zeros: then the display's own size (a QEMU
/// window reports its own), else [`DEFAULT_MODE`].
async fn init(asked: (u32, u32)) -> Result<(), &'static str> {
    let g = g();
    let mem = Memory(g.memory);
    mem.alloc(g.domain, DMA_VA, DMA_PAGES as u64, prot::R | prot::W).await.map_err(|_| "alloc DMA pages")?;
    mem.alloc(g.domain, CURSOR_VA, CURSOR_PAGES as u64, prot::R | prot::W).await.map_err(|_| "alloc cursor pages")?;
    for p in 0..DMA_PAGES {
        g.phys[p] = mem.phys(g.domain, DMA_VA + p as u64 * 4096, g.dma).await.map_err(|_| "#phys")?;
    }
    for p in 0..CURSOR_PAGES {
        g.cursor_phys[p] = mem.phys(g.domain, CURSOR_VA + p as u64 * 4096, g.dma).await.map_err(|_| "#phys")?;
    }
    g.setup()?;
    let _ = rt::send(g.line, REPLY_NEW, &Message::with(tag!("subscribe"), [0]));

    header(0, CMD_GET_DISPLAY_INFO);
    check(command(24, 24 + 16 * 24).await, RESP_OK_DISPLAY_INFO, "GET_DISPLAY_INFO")?;
    let (w, h, on) = (get32(CMDS, resp_off(0) + 32), get32(CMDS, resp_off(0) + 36), get32(CMDS, resp_off(0) + 40));
    (g.width, g.height) = if asked.0 > 0 && asked.1 > 0 {
        asked
    } else if on != 0 && w > 0 && h > 0 {
        (w, h)
    } else {
        DEFAULT_MODE
    };
    g.stride = g.width * 4;
    let pages = (g.stride as u64 * g.height as u64).div_ceil(4096);
    if pages > MAX_FB_PAGES {
        rt::println!("gpu: a {}x{} framebuffer needs {} pages, more than a buffer holds", g.width, g.height, pages);
        return Err("mode too large");
    }
    let (fb, va) = mem.alloc_buf(g.domain, pages).await.map_err(|_| "alloc framebuffer")?;
    (g.fb, g.fb_va) = (fb, va);
    // The backing pages in order, merged where they are contiguous. The
    // entries go in eight pages: up to 2,048 of them.
    let pas = unsafe { &mut *core::ptr::addr_of_mut!(PAS) };
    for p in 0..pages as usize {
        pas[p] = mem.phys(g.domain, va + p as u64 * 4096, g.dma).await.map_err(|_| "#phys of the framebuffer")?;
    }
    let n = entries(pas[..pages as usize].iter().copied());
    resource(FB, FORMAT_B8G8R8X8, g.width, g.height, n).await?;

    header(0, CMD_SET_SCANOUT);
    put32(CMDS, 32, g.width);
    put32(CMDS, 36, g.height);
    put32(CMDS, 40, 0);
    put32(CMDS, 44, FB);
    check(command(48, 24).await, RESP_OK_NODATA, "SET_SCANOUT")?;
    flush(0, 0, g.width, g.height).await?;

    draw_cursor();
    let cp = g.cursor_phys;
    let n = entries(cp.iter().copied());
    resource(CURSOR, FORMAT_B8G8R8A8, CURSOR_SIZE, CURSOR_SIZE, n).await?;
    transfer(0, CURSOR, CURSOR_SIZE * 4, 0, 0, CURSOR_SIZE, CURSOR_SIZE);
    let (rq, rs) = (g.pa(CMDS, req_off(0)), g.pa(CMDS, resp_off(0)));
    check(control(&[&[(rq, 56, false), (rs, 24, true)]]).await[0], RESP_OK_NODATA, "cursor TRANSFER_TO_HOST_2D")?;
    g.ready = true;
    rt::println!("gpu: virtio-gpu ready, {}x{} on scanout 0, framebuffer of {} pages in {} run(s)", g.width, g.height, pages, entries(pas[..pages as usize].iter().copied()));
    Ok(())
}

fn reply_error(reply: CapSlot, e: Error) {
    let _ = rt::send(reply, NO_CAP, &Message::with(tag!("error"), [e.code() as u64]));
}

fn gpu(_state: usize, d: &'static Delivery) {
    if exec().deliver(d) {
        return;
    }
    let g = g();
    match d.tag {
        t if t == tag!("start") => {
            g.mmio = d.data[0] as usize;
            g.memory = rt::keep(d.caps[0]).expect("memory cap");
            g.domain = rt::keep(d.caps[1]).expect("domain cap");
            return;
        }
        t if t == tag!("grant") => {
            g.dma = rt::keep(d.caps[0]).expect("dma cap");
            g.line = rt::keep(d.caps[1]).expect("line cap");
            return;
        }
        t if t == tag!("init") && d.is_request() => {
            let Ok(k) = rt::keep(d.reply) else { return };
            let asked = (d.data[0] as u32, d.data[1] as u32);
            let task = async move {
                let m = match init(asked).await {
                    Ok(()) => Message::new(tag!("ok")),
                    Err(e) => {
                        rt::println!("gpu: {}", e);
                        Message::with(tag!("error"), [Error::BadAddr.code() as u64])
                    }
                };
                let _ = rt::send(k, NO_CAP, &m);
            };
            if exec().spawn(task).is_err() {
                reply_error(k, Error::Full);
            }
            return;
        }
        t if t == tag!("notify") => {
            g.ack_irq();
            return;
        }
        _ => {}
    }
    let Ok(Some(r)) = rt::gpu::decode_request(d) else { return };
    if !g.ready {
        return reply_error(r.reply, Error::Dead);
    }
    match r.request {
        Request::Cursor { x, y, visible } => g.cursor_cmd(x as u32, y as u32, visible != 0),
        Request::Mode if g.sharing => reply_error(r.reply, Error::Full),
        Request::Flush { .. } if g.flushing => reply_error(r.reply, Error::Full),
        Request::Mode => {
            let Ok(k) = rt::keep(r.reply) else { return };
            g.sharing = true;
            let task = async move {
                let g = crate::g();
                let m = Memory(g.memory);
                let out = match m.share(g.fb, rights::WRITE).await {
                    Ok((fb, copy)) => {
                        g.fb = fb;
                        Response::Mode { width: g.width as u64, height: g.height as u64, stride: g.stride as u64, framebuffer: copy }
                    }
                    Err(e) => Response::Error { code: rt::protocols::Code::from_error(e) },
                };
                g.sharing = false;
                let _ = rt::respond(k, out);
            };
            if exec().spawn(task).is_err() {
                g.sharing = false;
                reply_error(k, Error::Full);
            }
        }
        Request::Flush { x, y, w, h } => {
            let Ok(k) = rt::keep(r.reply) else { return };
            g.flushing = true;
            let task = async move {
                let out = match flush(x as u32, y as u32, w as u32, h as u32).await {
                    Ok(()) => Response::Ok,
                    Err(_) => Response::Error { code: rt::protocols::Code::BadAddr },
                };
                crate::g().flushing = false;
                let _ = rt::respond(k, out);
            };
            if exec().spawn(task).is_err() {
                g.flushing = false;
                reply_error(k, Error::Full);
            }
        }
    }
}

rt::entry!(_start, gpu);
