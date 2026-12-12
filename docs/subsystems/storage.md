# Storage: the block driver and the file system

For contributors working on `user/blk`, `user/fs`, `abi::disk` and the
disk image built by `kernel/build.rs`. The file system's messages are in
[reference/protocols.md](../reference/protocols.md); the shell commands
are in [guide/shell.md](../guide/shell.md).

## The disk

* The kernel build formats a 16 MiB image, `target/disk.img`, with every
  program from `user/` that lives on the disk, the repository's `www/`
  directory, a generated 1 MiB `www/large.txt` and the SSH
  `authorized_keys`. The kernel finds the device by probing the
  virtio-mmio slots for device ID 2 (a modern, virtio 1.0 device).
* **Format** (`abi::disk`, shared by the file system and the build): a
  superblock, two directory slots of 4 KiB (up to 127 files each), then
  data. Each file is one contiguous run of 512-byte sectors.
* **Never overwrite.** New data goes to free sectors, and a change becomes
  visible when a new directory is written to the slot that is *not*
  current, with the next sequence number and a checksum. Mounting takes
  the valid slot with the higher sequence number, so a crash at any point
  leaves the old or the new directory, and the files it names, intact.
  The design document proposed a log-structured file system; this
  copy-on-write layout has the same property and needs no cleaner, at the
  price of fragmentation (a file needs one free run as long as itself).

## The block driver

`user/blk`, in its own domain.

* It `#alloc`s pages for the queue, request headers and data buffers,
  learns their physical addresses with `#phys` (the DMA capability),
  negotiates `VIRTIO_F_VERSION_1` (and `VIRTIO_BLK_F_FLUSH` when offered),
  sets up queue 0 and binds its IRQ line to notification bit 0.
* `#read(sector, count)` keeps the caller's continuation, notes the
  descriptor chain to request, notifies the device and returns. On
  `#notify` it walks the used ring and answers each continuation with
  `#done(status, sector)` and up to 2 KiB of data as payload, then `#ack`s
  the line.
* `#write(sector)` takes up to 2 KiB as payload; `#flush` flushes. Eight
  requests can be in flight.
* A driver that dies breaks every kept continuation with
  `#broken(HolderDead)`; root's supervisor restarts it in a fresh domain.

## The file system

`user/fs`, in its own domain. It finds the block driver through the name
server and, when a read fails with `Dead`, keeps the request, looks `blk`
up again with `wait` and sends it to the new driver.

* **Reading.** `#open(name)` answers `#file(index, size)`; an index names
  one version of a file, and reads with it fail with `Dead` once that file
  is replaced or removed. `#read(index, offset)` is turned into a block
  read and the caller's continuation is passed along, so the driver
  answers the caller directly and the file system keeps no state per
  read. `#list` answers a listing and the free bytes.
* **Writing.** `#create(name)` answers `#writer(room)` with a *handle*
  capability for a new version of the file, which reserves the largest
  free run. Through the handle: `#write` (up to 2 KiB, wait for `#ok`
  before the next), `#commit` (write the rest, flush, write the
  directory, flush; the name now means the new version) or `#abort`.
  `#remove(name)` deletes. Commits and removes run one at a time, in
  order; four files can be written at once, and a writer idle for 30 s
  can lose its place.
* **Write rights are a capability.** Only a file system capability whose
  badge has `abi::fs::WRITE` may `#create` or `#remove`. Root gives one to
  the console shell (through its caretaker, so `revoke` takes writing away
  too) and to the SSH admin profile. Everyone else, including the web
  server, gets a read-only capability. A handle already handed out is not
  behind the caretaker: revoking does not stop a write in progress.

## Not done

Compaction (free space can fragment), files larger than the largest free
run, directories (names may contain `/`, as `www/` does), appending in
place, and more than one disk. Disk data reaches readers as message
payloads copied out of the driver's DMA buffers, not through shared
buffers.
