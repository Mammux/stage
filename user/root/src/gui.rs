//! The GUI (GUI design): starting the GPU driver at boot, and the checks
//! of the GUI demos that run after it.
//!
//! The GPU's registers and IRQ line follow the disk's, the network
//! card's and the entropy device's in the root actor's capability table;
//! the input devices' follow the GPU's.
//!
//! With a GPU, the compositor starts after the driver, in a domain pinned
//! to hart 0 (its actors share the scene without locks). Programs the
//! root actor starts get a display capability whose badge names a label
//! it registered with the compositor (`display_for`).
//!
//! `demo=gpu` (step 1): the root actor asks the driver for the mode and
//! the framebuffer, draws a test pattern (four coloured quadrants and a
//! black square in the middle), flushes it and prints `gpu: test pattern
//! on screen`. The host then takes a screendump through QMP and checks
//! the pixels, and types `exit`. This boot starts no compositor.
//!
//! `demo=windows` (step 2): two `winapp`s, A and B, open overlapping
//! windows. The root actor reads the framebuffer itself: each window
//! shows its colour, B (opened last) is on top and has the focused frame,
//! the labels are drawn, the desktop shows elsewhere. Then it kills B's
//! domain, and B's window must go (the kernel's `#unreferenced` closes
//! it), showing A beneath. It prints `windows: on screen` for the host's
//! screendump check.
//!
//! `demo=input` (step 3): one `winapp` opens a window and the root actor
//! prints `input: ready`. The host then clicks in the window, types `hi`
//! and Enter, and drags the window by its title bar, all through QMP, and
//! checks the screen; the app's `winapp: typed hi` and `winapp: click at`
//! lines show the events arrived.

use rt::abi::{boot, rights, tag, CapSlot, Error, Message, NO_CAP};
use rt::display::{theme, BORDER, TITLE_H};
use rt::domain::{Memory, Spawn};
use rt::gfx::{rgb, Canvas, Rect};
use rt::gpu::{Gpu, Mode};
use rt::println;

use crate::boot::{b, call, grant, load_program, load_program_on, only, DMA, MEMORY, SPAWN};

const REPORT: CapSlot = CapSlot(1);
/// Where the GPU driver sees its registers.
const GPU_VA: u64 = 0x1000_0000;

/// The GPU driver and the compositor (unbadged, all rights), once up.
static mut GPU: CapSlot = NO_CAP;
static mut COMP: CapSlot = NO_CAP;
/// Labels registered with the compositor so far.
static mut LABELS: u64 = 0;

/// Where the input drivers see their device registers.
const INPUT_VA: u64 = 0x1000_0000;
/// The compositor's badge bits for input drivers (`compositor::INPUT`).
const INPUT_BADGE: u64 = 1 << 63 | 0x100;

/// The GPU's registers and line.
fn gpu_slots() -> (CapSlot, CapSlot) {
    let first = 10 + 2 * (b().disk as u32 + b().net as u32 + b().rng as u32);
    (CapSlot(first), CapSlot(first + 1))
}

/// Input device `k`'s registers and line, after the GPU's.
fn input_slots(k: u32) -> (CapSlot, CapSlot) {
    let first = gpu_slots().0 .0 + 2 * b().gpu as u32 + 2 * k;
    (CapSlot(first), CapSlot(first + 1))
}

/// Start the virtio-gpu driver in a domain of its own.
pub async fn start() -> Result<(), Error> {
    let (dom, gpu) = load_program("gpu").await?;
    let mmio = Memory(MEMORY).map_mmio(dom, GPU_VA, gpu_slots().0).await?;
    let _ = rt::drop_cap(mmio);
    grant(gpu, tag!("start"), GPU_VA, [only(MEMORY, rights::SEND), only(dom, rights::MAP | rights::GRANT)])?;
    grant(gpu, tag!("grant"), 0, [only(DMA, rights::GRANT), only(gpu_slots().1, rights::SEND)])?;
    call(gpu, &Message::new(tag!("init"))).await?;
    unsafe { GPU = gpu };
    // The step 1 test draws on the framebuffer itself.
    if b().gui_test & boot::GPU_TEST == 0 {
        start_compositor(gpu).await?;
    }
    Ok(())
}

/// The compositor, in a domain whose actors stay on hart 0.
async fn start_compositor(gpu: CapSlot) -> Result<(), Error> {
    let home = (b().harts > 1).then_some(0);
    let (dom, comp) = load_program_on("compositor", 0, 0, home).await?;
    grant(comp, tag!("start"), 0, [only(gpu, rights::SEND), only(SPAWN, rights::SEND)])?;
    grant(comp, tag!("grant"), 0, [only(dom, rights::SPAWN | rights::GRANT), only(comp, rights::SEND)])?;
    call(comp, &Message::new(tag!("init"))).await?;
    let _ = rt::drop_cap(dom);
    unsafe { COMP = comp };
    for k in 0..b().inputs as u32 {
        start_input(comp, k).await?;
    }
    Ok(())
}

/// Input driver `k` (keyboard or tablet) in a domain of its own, wired to
/// the compositor both ways: events one way, credit the other.
async fn start_input(comp: CapSlot, k: u32) -> Result<(), Error> {
    let (dom, input) = load_program("input").await?;
    let mmio = Memory(MEMORY).map_mmio(dom, INPUT_VA, input_slots(k).0).await?;
    let _ = rt::drop_cap(mmio);
    grant(input, tag!("start"), INPUT_VA, [only(MEMORY, rights::SEND), only(dom, rights::MAP | rights::GRANT)])?;
    grant(input, tag!("grant"), 0, [only(DMA, rights::GRANT), only(input_slots(k).1, rights::SEND)])?;
    call(input, &Message::new(tag!("init"))).await?;
    grant(comp, tag!("input"), k as u64, [only(input, rights::SEND), NO_CAP])?;
    grant(input, tag!("sink"), 0, [rt::mint(comp, INPUT_BADGE | k as u64, rights::SEND)?, NO_CAP])?;
    let _ = (rt::drop_cap(dom), rt::drop_cap(input));
    Ok(())
}

/// A display capability for a program the root actor starts: SEND only,
/// badged with a new label that the compositor shows as `name` on every
/// window opened through it.
pub fn display_for(name: &str) -> Result<CapSlot, Error> {
    let comp = unsafe { COMP };
    if comp == NO_CAP {
        return Err(Error::Dead);
    }
    let id = unsafe {
        LABELS += 1;
        LABELS
    };
    rt::send_buf(comp, NO_CAP, &Message::with(tag!("label"), [id]), name.as_bytes())?;
    rt::mint(comp, 1 << 63 | id, rights::SEND)
}

/// The GUI test the boot asked for.
pub async fn test() {
    let t = b().gui_test;
    let ok = if t & boot::GPU_TEST != 0 {
        gpu_test().await
    } else if t & boot::WINDOWS_TEST != 0 {
        windows_test().await
    } else if t & boot::INPUT_TEST != 0 {
        input_test().await
    } else {
        Ok(())
    };
    if let Err(what) = ok {
        println!("gui: test failed: {}", what);
        let _ = rt::send(REPORT, NO_CAP, &Message::with(tag!("done"), [0, 0]));
    }
}

/// The colours of the test pattern's quadrants, left to right, top to
/// bottom (`cargo xtask test` checks the same ones).
const QUADRANTS: [u32; 4] = [rgb(255, 0, 0), rgb(0, 255, 0), rgb(0, 0, 255), rgb(255, 255, 255)];

async fn gpu_test() -> Result<(), &'static str> {
    let gpu = unsafe { GPU };
    if gpu == NO_CAP {
        return Err("no GPU driver (is there a virtio-gpu device?)");
    }
    let gpu = Gpu(gpu);
    let m = gpu.mode().await.map_err(|_| "#mode")?;
    // SAFETY: the driver's answer maps the framebuffer here while we hold it.
    let mut c = unsafe { Canvas::new(m.addr, m.width, m.height, m.stride) };
    let (w, h) = (c.width / 2, c.height / 2);
    for (k, &colour) in QUADRANTS.iter().enumerate() {
        c.fill(Rect::new((k as i32 % 2) * w, (k as i32 / 2) * h, w, h), colour);
    }
    c.fill(Rect::new(w - 32, h - 32, 64, 64), 0);
    gpu.flush(c.bounds()).await.map_err(|_| "#flush")?;
    let _ = rt::drop_cap(m.framebuffer);
    println!("gpu: test pattern on screen ({}x{})", m.width, m.height);
    Ok(())
}

/// A `winapp` the root actor started, and its window.
struct App {
    domain: CapSlot,
    x: i32,
    y: i32,
}

/// Start a `winapp` labelled `name` with a `w` × `h` window of `colour`;
/// returns once its first frame is on screen.
async fn start_app(name: &str, colour: u32, w: u32, h: u32) -> Result<App, &'static str> {
    let (dom, app) = load_program("winapp").await.map_err(|_| "load winapp")?;
    let mut m = Message::with(tag!("start"), [colour as u64, w as u64, h as u64]);
    m.caps = [display_for(name).map_err(|_| "display capability")?, only(MEMORY, rights::SEND)];
    rt::send(app, NO_CAP, &m).map_err(|_| "start winapp")?;
    grant(app, tag!("grant"), 0, [only(dom, rights::MAP | rights::GRANT), only(app, rights::SEND | rights::GRANT)]).map_err(|_| "grant")?;
    let r = call(app, &Message::new(tag!("open"))).await.map_err(|_| "winapp could not open its window")?;
    let _ = rt::drop_cap(app);
    Ok(App { domain: dom, x: r.data[1] as i32, y: r.data[2] as i32 })
}

/// The root actor's own view of the framebuffer.
async fn screen() -> Result<(Mode, Canvas), &'static str> {
    let m = Gpu(unsafe { GPU }).mode().await.map_err(|_| "#mode")?;
    // SAFETY: mapped while we hold `m.framebuffer`.
    Ok((m, unsafe { Canvas::new(m.addr, m.width, m.height, m.stride) }))
}

/// Pixels of colour `c` in `r`.
fn count(fb: &Canvas, r: Rect, c: u32) -> usize {
    let mut n = 0;
    for y in r.y..r.bottom() {
        for x in r.x..r.right() {
            n += (fb.get(x, y) == c) as usize;
        }
    }
    n
}

/// Wait up to `ms` for `f` to hold.
async fn until(ms: u64, f: impl Fn() -> bool) -> bool {
    for _ in 0..ms / 20 {
        if f() {
            return true;
        }
        crate::sessions::sleep_ms(20).await;
    }
    f()
}

pub const COLOUR_A: u32 = rgb(40, 120, 220);
pub const COLOUR_B: u32 = rgb(230, 140, 40);

async fn windows_test() -> Result<(), &'static str> {
    if unsafe { COMP } == NO_CAP {
        return Err("no compositor (is there a virtio-gpu device?)");
    }
    let a = start_app("app A", COLOUR_A, 320, 200).await?;
    let bb = start_app("app B", COLOUR_B, 320, 200).await?;
    let (m, fb) = screen().await?;
    let mut ok = 0;
    let mut failed = 0;
    let mut check = |good: bool, what: &str| {
        if good {
            ok += 1;
        } else {
            failed += 1;
        }
        println!("windows: {} {}", if good { "ok  " } else { "FAIL" }, what);
    };
    // B opens below and to the right of A, overlapping it.
    check(bb.x > a.x && bb.y > a.y && bb.x < a.x + 320 && bb.y < a.y + 200, "the second window opens overlapping the first");
    check(fb.get(a.x + 10, a.y + 50) == COLOUR_A, "app A's surface is on screen");
    check(fb.get(bb.x + 10, bb.y + 50) == COLOUR_B, "app B's surface is on top where they overlap");
    check(fb.get(bb.x + 30, bb.y - TITLE_H + 1) == theme::FRAME_FOCUSED, "app B, opened last, has the focused title bar");
    check(fb.get(a.x + 30, a.y - TITLE_H + 1) == theme::FRAME, "app A's title bar is unfocused");
    let bar = |x: i32, y: i32| Rect::new(x, y - TITLE_H, 120, TITLE_H);
    check(count(&fb, bar(bb.x, bb.y), theme::LABEL_TEXT) > 20 && count(&fb, bar(a.x, a.y), theme::LABEL_TEXT) > 20, "both title bars show their label");
    check(fb.get(a.x - BORDER, a.y + 100) == theme::FRAME, "app A has a border");
    check(fb.get(m.width as i32 - 10, m.height as i32 - 10) == theme::DESKTOP, "the desktop shows elsewhere");
    // Killing B's domain drops its window capability: the window closes.
    let _ = Spawn(SPAWN).kill(bb.domain).await;
    let gone = until(3000, || fb.get(bb.x + 10, bb.y + 50) == COLOUR_A).await;
    check(gone, "killing app B's domain closes its window and shows app A beneath");
    let stats = call(unsafe { COMP }, &Message::new(tag!("stats"))).await.map_err(|_| "#stats")?;
    check(stats.data[1] == 1, "the compositor has one window left");
    let _ = rt::drop_cap(m.framebuffer);
    let _ = a.domain;
    if failed > 0 {
        println!("windows: {} of {} checks failed", failed, ok + failed);
        return Err("windows");
    }
    println!("windows: all {} checks passed after {} compositions", ok, stats.data[0]);
    println!("windows: on screen, A at {},{}, B was at {},{}", a.x, a.y, bb.x, bb.y);
    Ok(())
}

async fn input_test() -> Result<(), &'static str> {
    if unsafe { COMP } == NO_CAP {
        return Err("no compositor (is there a virtio-gpu device?)");
    }
    if b().inputs < 2 {
        return Err("needs a virtio keyboard and a virtio tablet");
    }
    let a = start_app("app A", COLOUR_A, 320, 200).await?;
    println!("input: ready, window at {},{}", a.x, a.y);
    Ok(())
}
