//! The GUI (GUI design): starting the GPU driver at boot, and the checks
//! of the GUI demos that run after it.
//!
//! The GPU's registers and IRQ line follow the disk's, the network
//! card's and the entropy device's in the root actor's capability table;
//! the input devices' follow the GPU's.
//!
//! `demo=gpu` (step 1): the root actor asks the driver for the mode and
//! the framebuffer, draws a test pattern (four coloured quadrants and a
//! black square in the middle), flushes it and prints `gpu: test pattern
//! on screen`. The host then takes a screendump through QMP and checks
//! the pixels, and types `exit`.

use rt::abi::{boot, rights, tag, CapSlot, Error, Message, NO_CAP};
use rt::domain::Memory;
use rt::gfx::{rgb, Canvas, Rect};
use rt::gpu::Gpu;
use rt::println;

use crate::boot::{b, call, grant, load_program, only, DMA, MEMORY};

const REPORT: CapSlot = CapSlot(1);
/// Where the GPU driver sees its registers.
const GPU_VA: u64 = 0x1000_0000;

/// The GPU driver (unbadged, all rights), once it is up.
static mut GPU: CapSlot = NO_CAP;

/// The GPU's registers and line.
fn gpu_slots() -> (CapSlot, CapSlot) {
    let first = 10 + 2 * (b().disk as u32 + b().net as u32 + b().rng as u32);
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
    Ok(())
}

/// The GUI test the boot asked for.
pub async fn test() {
    let t = b().gui_test;
    let ok = if t & boot::GPU_TEST != 0 { gpu_test().await } else { Ok(()) };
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
