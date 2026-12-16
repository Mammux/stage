# Known limitations

What Stage does not do yet, or does in a simpler way than the design
document describes. Unlike the rest of `history/`, this page is kept
current: remove an item when it is lifted, and add one when a change
leaves something out.

## Kernel

* Kernel actors are S-mode closures addressed by `ActorId`; only user
  actors go through capabilities.
* Kernel actors take interrupts only between actors; user handlers take
  them directly.
* The kernel console and IRQ line actors use device registers directly
  from S-mode.
* The kernel and direct map use 1 GiB pages from the boot table, so the
  per-hart kernel stacks have no guard pages.
* There is no resumable preemption: a handler that overruns its slice is
  killed, not suspended. The banker cannot `#suspend` a domain.
* Cap-table growth is not charged to a domain.
* Reference counting does not collect cycles: actors that hold
  capabilities to each other live until stopped.
* SBI calls are a small hand-written module rather than the `sbi-rt`
  crate, and CSRs are accessed with inline assembly rather than the
  `riscv` crate.
* Only QEMU's `virt` machine is supported (direction 14, real hardware,
  is not started).

## User space

* The root actor's flat image is one RWX region. Its ELF loader fills
  segments with `#load` payloads rather than shared buffers, and disk
  data reaches its reader as payloads copied out of the driver's DMA
  buffers.
* Caretakers are not transitive: capabilities that come back through a
  caretaker are not wrapped (no membrane).
* The console driver, the shell and the network stack shards are not
  supervised; their peers hold their capabilities from boot.
* Proxies have no per-request async helper for waiting on answers of
  their own.
* The console driver and the telnet and SSH terminal handlers
  still match tags by hand. Wire format v1 cannot tell a missing file
  from a missing write right on `#remove`.

## Trace

* No per-actor trace filters, and the oldest events are overwritten when
  a ring wraps.

## Storage

* No compaction (free space can fragment), no files larger than the
  largest free run, no appending in place, and one disk only.
* Directories: 511 files and directories on a disk in all, no rename or
  move, and a capability from `#dir` is not behind a caretaker, so
  `revoke` does not reach it.

## GUI

* One damage rectangle per present, one display (scanout 0), no window
  resizing, no alpha between windows, and no keyboard layouts besides US
  ASCII.
* An app without event credit loses key events (they are counted).
* The terminal knows no escape sequences (they are skipped) and has no
  scrollback.
* After a compositor restart, windows reopen where the new compositor
  places them, not where they were, and the focus starts empty.
* The display mode is read once at boot: resizing QEMU's window later
  does not resize the screen or the terminal.
* An embedded plugin gets no input events, and an app embeds at most one.
* No time zones: the clock shows what the real-time clock holds (local
  time under `cargo xtask run --gui`, UTC under a plain `cargo xtask
  run`). The wall clock is read once at boot and then follows the timer.
* Over a link, only programs that draw through `rt::gfx::Draw` (the
  clock and the terminal) work: `winapp`'s plugin and anything that
  writes pixels itself need a surface, which cannot cross. A remote
  terminal's shell gets no display, so `run clock &` in it says there
  is none. A label has at most
  two list windows. Events to a remote window are one-way sends inside
  the 32-event credit, so a bridge with a full transmit buffer could
  drop one.
* Only the terminal window's shell gives the programs it runs a display.
  A label is kept per program name: every running copy of `clock` shares
  one, so revoking it closes them all.

## Network

* No IP fragments or options, DHCP, or answering pings from the host.
  Active open (`#connect`) only on shard 0.
* Stack shards are not restarted, and the stack's buffers are not charged
  to its clients' bankers.
* The design's 2.5x speed-up at `-smp 4` is not shown on a 4-core host
  (1.9 to 2.4x); it is to be checked on 8 or more cores.

## Links between instances

* One-way sends have no backpressure across a link: a send the bridge
  has no room for is dropped and counted. Streams must take credit from
  their receiver.
* No reconnection, no three-party handoff (a capability passed on goes
  through every instance on its way), no buffer capabilities across a
  link, and a capability that comes home arrives as a proxy for a proxy.
* Trust is a `peers` file made at build time: every instance of a build
  trusts every name in its `target/link/`, and anyone holding that
  directory can be any of those names. No signing key (CA), no key
  revocation short of a new build, and no rekeying of a long link.
* At most 8 links per instance, and one listener (port 4433).
* Running programs across links: a program from a pinned peer is
  trusted as a local file is (no signed binaries); every pinned peer may
  run programs here, with the same fixed budgets (10 s of CPU, 4 MiB of
  pages, 256 KiB of kernel memory) and only a console; one program at a
  time for each link, and one load at a time in all. A program for a
  peer may write 16 KiB between flushes; more is lost (and reported).
