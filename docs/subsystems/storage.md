# Storage: the block driver and the file system

For contributors working on `user/blk`, `user/fs`, `abi::disk` and the
disk image built by `kernel/build.rs`. The file system's messages are in
[reference/protocols.md](../reference/protocols.md); the shell commands
are in [guide/shell.md](../guide/shell.md).

## The disk

* The kernel build formats a 16 MiB image, `target/disk.img`, with every
  program from `user/` that lives on the disk, the repository's `www/`
  directory, a generated 1 MiB `www/large.txt`, the SSH
  `authorized_keys` and the `accounts` file (`NAME ROLE key-hex`). The
  kernel finds the device by probing the
  virtio-mmio slots for device ID 2 (a modern, virtio 1.0 device).
* **Format** (`abi::disk`, version 2, shared by the file system and the
  build): a superblock, two table slots of 32 KiB, then data. A table
  holds up to 511 entries, files and directories alike, each with a name
  of up to 32 bytes, its parent directory's id, its own id, and for a file
  where its data is and how long it is. The root directory is id 0 and
  has no entry. Each file is one contiguous run of 512-byte sectors.
  The build makes the directories that the paths it is given need (`www`).
* **Never overwrite.** New data goes to free sectors, and a change becomes
  visible when a new table is written to the slot that is *not* current,
  with the next sequence number and a checksum. Only the header and the
  entries in use are written and checksummed. Mounting takes the valid
  slot with the higher sequence number, so a crash at any point leaves
  the old or the new table, and the files it names, intact. Because the
  whole tree is one table, making or removing a directory is as atomic as
  writing a file.
  The design document proposed a log-structured file system; this
  copy-on-write layout has the same property and does not need a cleaner.
* **Compaction.** Each file is still one contiguous run, so removing or
  replacing files can fragment free space. When no other writer is live,
  `#create` compacts before it reserves the largest free run: live files
  are walked in offset order, and each file that has a gap before it is
  moved into a free run below it (or, when the gap is smaller than the
  file, into another free run such as the tail, so its old run merges
  with the gap). Each move copies the file in 2 KiB pieces, flushes, and
  writes the alternate table slot; its destination is disjoint from every
  live file, so the table in force always names intact data and a crash
  during compaction leaves an earlier layout with the same contents. Only
  the entry's offset changes, not its slot or generation, so open files
  read on. A file larger than every free run cannot move; the walk skips
  it and packs what follows.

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

* **Paths and directory capabilities.** Names in requests are paths,
  `/`-separated, resolved from the directory of the capability they come
  through: the root for root's capabilities and the ones it hands out,
  or the directory a capability from `#dir(path)` is confined to (its
  badge is `abi::fs::DIR` and the directory's id). There is no `..`, so
  such a capability reaches only its subtree, and `#read` checks that the
  file an index names is inside it, since an index can be guessed. A
  directory capability is writable only if the one it came from was and
  `readonly` was 0. The web server reads `www` through a read-only one.
  Once its directory is removed, requests through it answer `Dead`.
* **Reading.** `#open(name)` answers `#file(index, size)`; an index names
  one version of a file, and reads with it fail with `Dead` once that file
  is replaced or removed. `#read(index, offset)` is turned into a block
  read and the caller's continuation is passed along, so the driver
  answers the caller directly and the file system keeps no state per
  read. `#list(skip)` with a path answers that directory's entry count,
  the free bytes, and from the `skip`th entry on as many `name size`
  (file) and `name/ entries` (directory) lines as fit in one message.
* **Writing.** `#create(name)` queues behind table changes; when there
  are no other live writers it compacts first, then answers
  `#writer(room)` with a *handle* capability for a new version of the
  file, reserving the largest free run. Through the handle: `#write` (up
  to 2 KiB, wait for `#ok` before the next), `#commit` (write the rest,
  flush, write the directory, flush; the name now means the new version)
  or `#abort`.
  `#remove(name)` deletes a file or an empty directory, or with
  `recursive` a directory and everything under it in one commit.
  `#rename(split)` moves `paths[..split]` to `paths[split..]` in one
  commit: a file there is replaced, a directory there is not, and a
  directory cannot move into itself; open files read on, since the entry
  keeps its slot. `#mkdir(path)` makes a directory. Creates, commits,
  removes, renames and new directories run one at a time, in order; four
  files can be written at once, and a writer idle for 30 s can lose its
  place.
* **Hidden disk views are a capability.** A root capability whose badge
  has `abi::fs::HIDE_PRIVATE` cannot open, list, enter by `#dir` or read
  by index the top-level names `home`, `tmp` and `accounts`; a `#dir`
  from it keeps the bit. Root gives the users service a read-only one
  without `WRITE` for session `/system` mounts.
* **Write rights are a capability.** Only a file system capability whose
  badge has `abi::fs::WRITE` may `#create`, `#remove`, `#rename` or `#mkdir`. Root gives one to
  the console shell (through its caretaker, so `revoke` takes writing away
  too) and to the SSH admin profile. Everyone else, including the web
  server, gets a read-only capability. A directory capability from `#dir`
  obtained through a caretaker is another forward badge of that caretaker,
  so revoking it takes the directory capability away too. A writer handle
  already handed out is still not behind the caretaker: revoking does not
  stop a write in progress.

## Not done

See [TODO.md](../../TODO.md#storage).
