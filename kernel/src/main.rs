//! Stage: an actor-model microkernel for 64-bit RISC-V.
//!
//! See README.md for the milestone this code is at.
#![no_std]
#![no_main]

extern crate alloc;

mod actor;
mod arch;
mod buf;
mod cap;
mod console;
mod demos;
mod domain;
mod dtb;
mod irq;
mod mem;
mod reclaim;
mod sbi;
mod sched;
mod services;
mod timer;
mod trace;
mod trap;
mod uart;
mod user;

use core::arch::global_asm;
use core::sync::atomic::{AtomicUsize, Ordering};

pub const KSTACK_SIZE: usize = 16 * 1024;
pub const KSTACK_GUARD: usize = 4096;
pub const KSTACK_STRIDE: usize = KSTACK_SIZE + KSTACK_GUARD;
const MAX_HARTS: usize = sched::MAX_HARTS;

global_asm!(include_str!("boot.S"), KSTACK_STRIDE = const KSTACK_STRIDE, MAX_HARTS = const MAX_HARTS);
global_asm!(include_str!("trap.S"));
global_asm!(include_str!("user.S"));

/// Kernel-implemented service actors created at boot.
pub struct Services {
    pub timer: actor::ActorId,
    /// The kernel console actor (not started when a user-mode console
    /// driver owns the UART).
    pub console: Option<actor::ActorId>,
    pub spawn: actor::ActorId,
    pub memory: actor::ActorId,
    /// The UART's IRQ line actor, and its register range.
    pub uart_line: Option<actor::ActorId>,
    pub uart: Option<dtb::Region>,
    /// The first virtio block device: its register range and IRQ line
    /// actor (milestone 7).
    pub blk: Option<(dtb::Region, actor::ActorId)>,
    /// The first virtio network device, the same way.
    pub net: Option<(dtb::Region, actor::ActorId)>,
    /// The first virtio entropy device (SSH design, step 4), the same way.
    pub rng: Option<(dtb::Region, actor::ActorId)>,
    /// The first virtio GPU (GUI design, step 1), the same way.
    pub gpu: Option<(dtb::Region, actor::ActorId)>,
    /// The first two virtio input devices (GUI design, step 3): QEMU's
    /// keyboard and tablet, in the order the device tree lists them.
    pub input: [Option<(dtb::Region, actor::ActorId)>; 2],
    /// The trace service (milestone 8).
    pub trace: Option<actor::ActorId>,
    /// The real-time clock's registers (the clock app): read, never
    /// written, so it needs no line.
    pub rtc: Option<dtb::Region>,
}

/// Find the first virtio-mmio slot with device `id` behind it (magic
/// "virt"; 1 is a network card, 2 a block device, 4 an entropy source,
/// 16 a GPU, 18 an input device). Empty slots report device ID 0.
fn find_virtio(info: &dtb::BootInfo, id: u32) -> Option<(dtb::Region, usize)> {
    find_virtio_nth(info, id, 0)
}

/// The `n`th virtio-mmio slot with device `id` behind it.
fn find_virtio_nth(info: &dtb::BootInfo, id: u32, n: usize) -> Option<(dtb::Region, usize)> {
    info.virtio
        .iter()
        .zip(info.virtio_irq.iter())
        .filter_map(|(r, irq)| {
            let (r, irq) = ((*r)?, (*irq)?);
            let regs = mem::phys_to_virt(r.base);
            (arch::read32(regs) == 0x7472_6976 && arch::read32(regs + 8) == id).then_some((r, irq))
        })
        .nth(n)
}

pub static SERVICES: spin::Once<Services> = spin::Once::new();

#[repr(C, align(4096))]
pub struct Stacks([[u8; KSTACK_STRIDE]; sched::MAX_HARTS]);

/// Per-hart kernel stacks: each has an unmapped guard page below it. The
/// guard is the first page of its stride; the stack is the pages above.
#[no_mangle]
#[link_section = ".bss.stacks"]
pub static mut KSTACKS: Stacks = Stacks([[0; KSTACK_STRIDE]; sched::MAX_HARTS]);

static BOOT_INFO: spin::Once<dtb::BootInfo> = spin::Once::new();
static ONLINE: AtomicUsize = AtomicUsize::new(0);

extern "C" {
    fn _secondary_start();
}

#[no_mangle]
extern "C" fn kmain(hartid: usize, dtb_addr: usize) -> ! {
    arch::interrupts_off();
    // Running in the high half on BOOT_PT; physical memory is reached
    // through the direct map.
    let info = BOOT_INFO.call_once(|| unsafe { dtb::parse(mem::phys_to_virt(dtb_addr)) });
    if let Some(t) = info.test_device {
        sbi::set_test_device(mem::phys_to_virt(t.base));
    }
    let (heap, frames) = mem::init(info.ram, dtb_addr);
    sched::init(info.harts);
    trace::init(sched::harts().len(), info.arg("trace") == Some("on"));
    user::init(info.harts);
    actor::init();
    timer::set_timebase(info.timebase_hz);
    let hart = sched::enter(hartid);

    let (ks, ke) = mem::kernel_range();
    kprintln!("Stage actor kernel {} booting on hart {hartid}", env!("CARGO_PKG_VERSION"));
    kprintln!("machine: {}, {} hart(s), timebase {} Hz", info.model(), info.harts, info.timebase_hz);
    kprintln!("ram:    {:#x}..{:#x} ({} MiB)", info.ram.base, info.ram.base + info.ram.size, info.ram.size >> 20);
    kprintln!("kernel: {ks:#x}..{ke:#x}, heap {} MiB, {} free frames", heap.size >> 20, frames.size / mem::PAGE_SIZE);
    let asid_bits = mem::paging::init();
    kprintln!("paging: Sv39, high-half kernel, {asid_bits} ASID bits");
    if let Some(u) = info.uart {
        kprintln!("uart:   ns16550a @ {:#x}", u.base);
    }
    if let Some(p) = info.plic {
        kprintln!("plic:   @ {:#x}", p.base);
    }
    let virtio = info.virtio.iter().flatten().count();
    // The link key's seed stays out of the log.
    struct Args<'a>(&'a str);
    impl core::fmt::Display for Args<'_> {
        fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
            for (i, w) in self.0.split_ascii_whitespace().enumerate() {
                let w = if w.starts_with("linkkey=") { "linkkey=..." } else { w };
                write!(f, "{}{}", if i > 0 { " " } else { "" }, w)?;
            }
            Ok(())
        }
    }
    kprintln!("virtio: {virtio} mmio slot(s); bootargs: \"{}\"", Args(info.bootargs()));
    if let Some(ms) = info.arg("slice").and_then(|v| v.parse::<u64>().ok()) {
        let ms = ms.clamp(abi::bank::SLICE_MIN_MS, abi::bank::SLICE_MAX_MS);
        domain::DEFAULT_SLICE_MS.store(ms, core::sync::atomic::Ordering::Relaxed);
    }
    kprintln!("slice:  {} ms per user handler", domain::DEFAULT_SLICE_MS.load(core::sync::atomic::Ordering::Relaxed));

    // Self-check of the frame allocator before anything depends on it.
    let a = mem::frame::alloc().expect("no frames");
    let b = mem::frame::alloc().expect("no frames");
    assert_ne!(a, b);
    mem::frame::free(a);
    mem::frame::free(b);
    assert_eq!(mem::frame::stats().0, 0);

    // Hardware actors. Interrupts are routed to the boot hart.
    let timer_actor = actor::spawn(timer::behaviour());
    let demo = info.arg("demo").unwrap_or("all");
    demos::TELNET_OFF.store(info.arg("telnet") == Some("off"), core::sync::atomic::Ordering::Relaxed);
    let link = demos::link_arg(info.arg("link"));
    let link = if link != 0 && demo == "link" { link | demos::LINK_CHECKS } else { link };
    demos::LINK.store(link, core::sync::atomic::Ordering::Relaxed);
    match (info.arg("name"), demos::name_arg(info.arg("name"))) {
        (_, Some(n)) => {
            demos::NAME.call_once(|| n);
        }
        (Some(bad), None) => kprintln!("name={}: a name is 1 to 16 of a-z, 0-9 and -; ignored", bad),
        _ => {}
    }
    match (info.arg("keymap"), demos::keymap_arg(info.arg("keymap"))) {
        (_, Some(k)) => demos::KEYMAP.store(k, core::sync::atomic::Ordering::Relaxed),
        (Some(bad), None) => kprintln!("keymap={}: not a layout (us or no); ignored", bad),
        _ => {}
    }
    match (info.arg("screen"), demos::screen_arg(info.arg("screen"))) {
        (_, Some(s)) => demos::SCREEN.store(s, core::sync::atomic::Ordering::Relaxed),
        (Some(bad), None) => kprintln!("screen={}: not a size like 1280x1024; ignored", bad),
        _ => {}
    }
    match demos::key_arg(info.arg("linkkey")) {
        Some(k) => {
            demos::LINK_KEY.call_once(|| k);
        }
        None if info.arg("linkkey").is_some() => kprintln!("linkkey=: not 64 hex digits; ignored"),
        None => {}
    }
    // demo=shell runs the console driver in user mode instead.
    let kernel_console = !matches!(demo, "shell" | "net" | "sessions" | "entropy" | "keys" | "telnet" | "ssh" | "link" | "gpu" | "windows" | "input" | "term" | "winrevoke" | "winrestart" | "embed" | "clock" | "drawlist" | "rwindow" | "monitor" | "ui");
    let mut console = None;
    let mut uart_line = None;
    if let (Some(plic), Some(uart), Some(uirq)) = (info.plic, info.uart, info.uart_irq) {
        irq::init(mem::phys_to_virt(plic.base), hartid);
        let line = actor::spawn(irq::line(uirq));
        uart_line = Some(line);
        if kernel_console {
            let c = actor::spawn(uart::behaviour(mem::phys_to_virt(uart.base)));
            actor::post(hart, c, abi::Message::with(abi::tag!("start"), [line.pack(), timer_actor.pack()])).unwrap();
            console = Some(c);
            kprintln!("console: uart irq {uirq} -> notification bit 0");
        }
    }
    let mut blk = None;
    if let (Some(_), Some((r, irq))) = (info.plic, find_virtio(info, 2)) {
        kprintln!("virtio: block device @ {:#x}, irq {irq}", r.base);
        blk = Some((r, actor::spawn(irq::line(irq))));
    }
    let mut net = None;
    if let (Some(_), Some((r, irq))) = (info.plic, find_virtio(info, 1)) {
        kprintln!("virtio: network device @ {:#x}, irq {irq}", r.base);
        net = Some((r, actor::spawn(irq::line(irq))));
    }
    let mut rng = None;
    if let (Some(_), Some((r, irq))) = (info.plic, find_virtio(info, 4)) {
        kprintln!("virtio: entropy device @ {:#x}, irq {irq}", r.base);
        rng = Some((r, actor::spawn(irq::line(irq))));
    }
    let mut gpu = None;
    if let (Some(_), Some((r, irq))) = (info.plic, find_virtio(info, 16)) {
        kprintln!("virtio: GPU @ {:#x}, irq {irq}", r.base);
        gpu = Some((r, actor::spawn(irq::line(irq))));
    }
    let mut input = [None; 2];
    for (k, slot) in input.iter_mut().enumerate() {
        if let (Some(_), Some((r, irq))) = (info.plic, find_virtio_nth(info, 18, k)) {
            kprintln!("virtio: input device @ {:#x}, irq {irq}", r.base);
            *slot = Some((r, actor::spawn(irq::line(irq))));
        }
    }
    if let Some(r) = info.rtc {
        kprintln!("rtc: goldfish real-time clock @ {:#x}", r.base);
    }
    let tracer = actor::spawn(trace::behaviour());
    let spawn = actor::spawn(services::spawn_behaviour());
    let memory = actor::spawn(services::memory_behaviour());
    SERVICES.call_once(|| Services { timer: timer_actor, console, spawn, memory, uart_line, uart: info.uart, blk, net, rng, gpu, input, trace: Some(tracer), rtc: info.rtc });

    demos::start(hart, demo, info.timebase_hz);

    // Start the other harts; they go straight into their scheduler loops.
    ONLINE.store(1, Ordering::SeqCst);
    for h in sched::harts().iter().filter(|h| h.id != hartid) {
        let top = core::ptr::addr_of!(KSTACKS) as usize + (h.id + 1) * KSTACK_STRIDE;
        // Secondaries start with the MMU off, so they need the physical entry.
        let entry = mem::virt_to_phys(_secondary_start as *const () as usize);
        if let Err(e) = sbi::hart_start(h.id, entry, top) {
            kprintln!("hart {} failed to start: SBI error {e}", h.id);
        }
    }
    sched::run(hart)
}

#[no_mangle]
extern "C" fn secondary_main(hartid: usize) -> ! {
    arch::interrupts_off();
    let hart = sched::enter(hartid);
    ONLINE.fetch_add(1, Ordering::SeqCst);
    sched::run(hart)
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    use core::fmt::Write;
    let h = sched::try_hart_id().map_or(-1, |h| h as isize);
    let _ = writeln!(console::Raw, "\n[h{h}] kernel panic: {info}");
    // The event trace shows what led here (once: a panic inside the dump
    // must not recurse).
    static DUMPED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
    if trace::ENABLED.load(Ordering::Relaxed) && !DUMPED.swap(true, Ordering::SeqCst) {
        trace::dump();
    }
    sbi::shutdown(false)
}
