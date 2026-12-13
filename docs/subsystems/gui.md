# The GUI: GPU, compositor and windows

For contributors working on `user/gpu`, the compositor and the GUI parts
of `rt` (`rt::gpu`, `rt::gfx`). The design, with the choices behind it,
is the GUI design document (see
[history/design-docs.md](../history/design-docs.md)). How to see the
screen is in [guide/getting-started.md](../guide/getting-started.md).

No kernel code is involved beyond finding the devices: the kernel looks
for a virtio GPU (device ID 16) and up to two virtio input devices
(ID 18) and hands their registers and IRQ lines to the root actor, after
the disk's, the network card's and the entropy device's. The `#boot`
message's `devices` word says which are there (`abi::boot`).

## The GPU driver (`user/gpu`)

A user-mode virtio-gpu driver for 2D resources only, set up by the root
actor like the other drivers (`#start`, `#grant`, `#init`).

* **Memory.** Eight DMA pages hold the control queue and the cursor
  queue, two command slots with their answers, the cursor command and up
  to 1,024 backing entries. Four more hold the 64 × 64 cursor image. The
  framebuffer is a buffer capability (`#alloc_buf`), so it is at most
  1,024 pages: 1024 × 768 at 32 bits needs 768.
* **Set-up.** `#phys` gives the physical address of every page. The
  driver asks the device for the display mode (`GET_DISPLAY_INFO`;
  1024 × 768 if it reports none), creates resource 1 in `B8G8R8X8`,
  attaches the framebuffer's pages as its backing (physically contiguous
  runs merged into one entry), sets it as scanout 0 and flushes it.
  Resource 2 is the cursor, an arrow drawn by the driver.
* **Requests** (`stage_protocols::gpu`, client `rt::gpu::Gpu`). `#mode`
  answers with the size, the stride and a writable second capability to
  the framebuffer (`#share(WRITE)`). `#flush(x, y, w, h)` puts two
  commands on the control queue, `TRANSFER_TO_HOST_2D` and
  `RESOURCE_FLUSH`, waits for the interrupt and answers `#ok`; a second
  `#flush` while one runs gets `#error(Full)`. `#cursor(x, y, visible)`
  goes on the cursor queue with no answer: `UPDATE_CURSOR` when the
  cursor appears or disappears, `MOVE_CURSOR` otherwise.
* **Tasks.** `#init`, `#mode` and `#flush` each run as an `rt::exec`
  task; a task waiting for the device waits for notification bit 0.

## Drawing (`rt::gfx`)

A `Canvas` is a pointer, a size and a stride over 32-bit pixels
(`0x00RRGGBB`). It fills, outlines and shades rectangles, draws lines,
blits from another canvas and makes sub-canvases (`view`). Every call
clips and returns the rectangle it changed, which is what a client
flushes or presents.

## Testing

`cargo xtask test` gives the GUI demos a virtio-gpu (1024 × 768), a
virtio keyboard and a virtio tablet, no window, and a QMP socket
(`target/qmp-<port>.sock`). The host side of each check (`xtask/src/gui.rs`)
takes screendumps through QMP and compares pixels. A screendump does not
show the cursor plane.

* `demo=gpu`: the root actor draws four coloured quadrants and a black
  square into the framebuffer and flushes it; the host checks five
  pixels.
