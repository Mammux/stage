//! Device tree parsing: pull out what the kernel needs and keep it in a
//! plain struct so nothing else depends on the `fdt` crate.

use fdt::Fdt;

pub const MAX_VIRTIO: usize = 8;

#[derive(Clone, Copy, Debug)]
pub struct Region {
    pub base: usize,
    pub size: usize,
}

#[derive(Debug)]
pub struct BootInfo {
    pub model: [u8; 48],
    pub model_len: usize,
    pub ram: Region,
    pub harts: usize,
    pub timebase_hz: u64,
    pub uart: Option<Region>,
    pub uart_irq: Option<usize>,
    pub test_device: Option<Region>,
    pub plic: Option<Region>,
    /// The Goldfish real-time clock (`google,goldfish-rtc`), QEMU `virt`'s
    /// wall clock.
    pub rtc: Option<Region>,
    pub virtio: [Option<Region>; MAX_VIRTIO],
    /// PLIC source of each virtio-mmio slot.
    pub virtio_irq: [Option<usize>; MAX_VIRTIO],
    pub bootargs: [u8; 512],
    pub bootargs_len: usize,
}

impl BootInfo {
    pub fn model(&self) -> &str {
        core::str::from_utf8(&self.model[..self.model_len]).unwrap_or("?")
    }

    pub fn bootargs(&self) -> &str {
        core::str::from_utf8(&self.bootargs[..self.bootargs_len]).unwrap_or("")
    }

    /// Value of `key=value` in the kernel command line.
    pub fn arg(&self, key: &str) -> Option<&str> {
        self.bootargs().split_ascii_whitespace().find_map(|kv| {
            let (k, v) = kv.split_once('=')?;
            (k == key).then_some(v)
        })
    }
}

fn reg(node: Option<fdt::node::FdtNode>) -> Option<Region> {
    let r = node?.reg()?.next()?;
    Some(Region { base: r.starting_address as usize, size: r.size.unwrap_or(0) })
}

/// # Safety
/// `dtb` must point to a valid flattened device tree.
pub unsafe fn parse(dtb: usize) -> BootInfo {
    let fdt = Fdt::from_ptr(dtb as *const u8).expect("invalid device tree");

    let mut info = BootInfo {
        model: [0; 48],
        model_len: 0,
        ram: Region { base: 0, size: 0 },
        harts: 0,
        timebase_hz: 10_000_000,
        uart: reg(fdt.find_compatible(&["ns16550a"])),
        test_device: reg(fdt.find_compatible(&["sifive,test1", "sifive,test0"])),
        uart_irq: fdt.find_compatible(&["ns16550a"]).and_then(|n| n.interrupts()).and_then(|mut i| i.next()),
        plic: reg(fdt.find_compatible(&["riscv,plic0", "sifive,plic-1.0.0"])),
        rtc: reg(fdt.find_compatible(&["google,goldfish-rtc"])),
        virtio: [None; MAX_VIRTIO],
        virtio_irq: [None; MAX_VIRTIO],
        bootargs: [0; 512],
        bootargs_len: 0,
    };

    let model = fdt.root().model().as_bytes();
    info.model_len = model.len().min(info.model.len());
    info.model[..info.model_len].copy_from_slice(&model[..info.model_len]);

    if let Some(r) = fdt.memory().regions().next() {
        info.ram = Region { base: r.starting_address as usize, size: r.size.unwrap_or(0) };
    }

    for cpu in fdt.cpus() {
        info.harts += 1;
        info.timebase_hz = cpu.timebase_frequency() as u64;
    }

    let mut n = 0;
    for node in fdt.all_nodes() {
        if n < MAX_VIRTIO && node.compatible().is_some_and(|c| c.all().any(|s| s == "virtio,mmio")) {
            info.virtio[n] = reg(Some(node));
            info.virtio_irq[n] = node.interrupts().and_then(|mut i| i.next());
            n += 1;
        }
    }

    if let Some(args) = fdt.chosen().bootargs() {
        let b = args.as_bytes();
        info.bootargs_len = b.len().min(info.bootargs.len());
        info.bootargs[..info.bootargs_len].copy_from_slice(&b[..info.bootargs_len]);
    }
    info
}
