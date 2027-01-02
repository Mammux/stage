# TODO

What Stage does not do yet, does in a simpler way than the design
document describes, or still has to check. This is the one list of
future work: the other docs describe what is true now and link here.

Keep it current. Remove an item when it is done (and record the change
in [docs/history/milestones.md](docs/history/milestones.md)); add one
when a change leaves something out or an idea for later comes up.

## Directions not started

* **Real hardware** (direction 14 of the design document). Only QEMU's
  `virt` machine is supported.

## Kernel

* Kernel actors are S-mode closures addressed by `ActorId`; only user
  actors go through capabilities.
* Kernel actors take interrupts only between actors; user handlers take
  them directly.
* The kernel console and IRQ line actors use device registers directly
  from S-mode.
* No resumable preemption: a handler that overruns its slice is killed,
  not suspended. Explicit `#suspend` parks actors between handlers.
* Scheduling classes are coarse (`NORMAL`, `LATENCY`, `BATCH`, `IDLE`)
  and latency gets at most four picks in a row; there is no
  period/bandwidth reservation or priority inheritance.
* Reference counting does not collect cycles: actors that hold
  capabilities to each other live until stopped.
* Home harts are per domain, so a program cannot pin its own workers to
  harts (nothing has needed it so far).
* SBI calls are a small hand-written module rather than the `sbi-rt`
  crate, and CSRs are accessed with inline assembly rather than the
  `riscv` crate.

## User space

* The root actor's flat image is one RWX region. Its ELF loader fills
  segments with `#load` payloads rather than shared buffers.
* Disk data still reaches its reader as payloads copied out of the
  driver's DMA buffers; the general shared ring (`ring`) is used by
  `demo=user` and `sockring` by the network stack, not yet by `blk`/`fs`.
* Proxies have no per-request async helper for waiting on answers of
  their own.
* Caretakers wrap capabilities returned in answers (16 per caretaker),
  but display windows, file writers, GPU framebuffers and link registry
  proxies stay direct because their lifetime is observed by
  `#unreferenced`; only actor-target capabilities can be forwarded
  through the membrane.
* Wire format v1 cannot tell a missing file from a missing write right
  on `#remove` (`FsError::NotFoundOrNotPermitted`).

## Storage

* Compaction moves one file at a time into a free run; a file larger
  than every free run cannot move, so free space can still stay
  fragmented when only such files sit between small holes.
* No appending in place.
* Domain checkpoint/restore copies mapped user pages into a root buffer
  for a domain reloaded from the same ELF (`demo=checkpoint`); capability
  tables, mailboxes, timers and link questions are not serialized, and
  live migration over links is not wired to it yet.
* At most 511 files and directories on a disk in all.
* One disk only.

## GUI

* One damage rectangle per present, one display (scanout 0), no window
  resizing, and no alpha between windows.
* Only the US and Norwegian keyboard layouts (with AltGr and dead keys).
* An app without event credit loses key events (they are counted).
* The terminal has basic CSI cursor/erase sequences, SGR colours and
  styles, the alternate screen and 200 lines of scrollback, but no wide
  characters or mouse reporting.
* After a compositor restart, windows reopen where the new compositor
  places them, not where they were, and the focus starts empty.
* The display mode is read once at boot: resizing QEMU's window later
  does not resize the screen or the terminal.
* An embedded plugin gets no input events, and an app embeds at most one.
* No time zones: the clock shows what the real-time clock holds (local
  time under `cargo xtask run --gui`, UTC under a plain `cargo xtask
  run`). The wall clock is read once at boot and then follows the timer.
* Only the terminal window's shell gives the programs it runs a display.
  A label is kept per program name: every running copy of `clock` shares
  one, so revoking it closes them all.

## Network

* Program DNS resolves IPv4 A records only, through a server named in
  the request (`10.0.2.3:53` by default); no IPv6, search domains or
  DHCP-supplied server. Listening only with `listen(PORT)` in the
  manifest, one port, from 1024, not a system service's; any program may
  ask for any such port (first come, first served).
* Active open (`#connect`) only on shard 0.
* No IP fragments or options, and no DHCP.
* No answering pings from the host (QEMU's user network does not pass
  them in).
* The small services in `user/inetd` have no access control or rate
  limits; fingerd answers from three built-in profiles only (no passwd
  file, `.plan` files or forwarding); UDP chargen's datagram length is
  deterministic; `run ping` is IPv4 only and sends its echoes back to
  back without an interval.
* Restarting a stack shard loses its connections, routed sessions, open
  listeners and listeners' registrations; built-in services re-register,
  but a running disk program must re-listen or reconnect itself (its
  capability to the shard survives through the shard's proxy).
* The stack's buffers are not charged to its clients' bankers.
* Check the design's 2.5x speed-up at `-smp 4` on a host with 8 or more
  cores: a 4-core host shows 1.9 to 2.4x.

## AMQP

* Durability is one snapshot file, `data/amqpd/state`, rewritten in full
  after every durable change; there is no journal, so a burst of durable
  changes rewrites the snapshot once per settled generation. Only
  durable exchanges, queues and bindings and persistent messages in
  durable queues are saved; durable declarations of an existing object
  do not change its stored flags.
* No virtual hosts besides `/`, no transactions (`tx.*`), no `headers`
  exchange, no exchange-to-exchange bindings, no TLS, and PLAIN login
  only, with passwords in clear in `data/amqpd/users`.
* Arguments tables are read and ignored: no message TTL, dead-lettering,
  queue length limits or priorities.
* `basic.qos` counts messages per consumer: `global` and a prefetch size
  are not supported. Frame max is 4,096 bytes; bodies up to 64 KiB.
* At most 16 AMQP connections and 16 program sessions at once, 256
  queues, 64 exchanges, 1,024 bindings, 8,192 queued messages and 4 MiB
  of bodies.
* A program's session is one channel, and `amqpcat` publishes one
  message at a time (every publish waits for its confirm).
* One program provides a service (`provide NAME`), the last one root
  ran; no name server lookup, and only `amqp` is known.

## Users

* Accounts are a flat `accounts` file with one key each and only the
  `user` and `admin` profiles; no editing command, password login, key
  rotation UI or account-lock command yet (deleting the file line and
  rebooting disables an account).
* No certificate-based offline login: `name@instance` requires the live
  link to the home instance for `#keys`, and undelegated remote logins
  get a transient local home instead of the home instance's files.
* A delegated home is a link proxy: if the link drops, reads and writes
  through an already open session's `/home` fail (`Gone`/`Dead`) and are
  not remounted automatically when the link returns.
* There is one delegation record per account and peer (read-write or
  read-only) and no per-subdirectory delegation; a remote session cannot
  itself delegate its transient home onward.
* Namespace mounts are fixed (`system`, `home`, `data`, `tmp`, `www`),
  at most eight namespaces live at once, and there is no per-user disk
  quota beyond the shared disk.
* Namespace file indices use the high 32 bits for the mount id; a
  program that crafts raw fs requests could hold a stale index after a
  session ends (the namespace actor is stopped then).

## Links between instances

* Raw one-way sends have no backpressure across a link: the bridge's
  separate data queue holds 128 KiB of `Deliver` frames and controls are
  not blocked by data backpressure, but a raw one-way send beyond that is
  still dropped and counted. Credit-aware streams use `rt::bridge::Push`,
  whose barrier asks wait in frame order; raw sends must not outrun that
  window.
* Inbound links have no address to dial, so an inbound link waits for
  the peer to reconnect; outbound links retry from the first attempt
  until `link close NAME`.
* A capability that comes home arrives as a proxy for a proxy, not as
  itself (`Yours`).
* No three-party handoff: a capability from B that A passes to C still
  goes through A.
* No buffer capabilities across a link.
* At most 8 links per instance, and one listener (port 4433).

### Trust and keys

* Trust is a `peers` file made at build time from a build-local CA
  (`target/link/ca/ca.seed`): every instance trusts that CA and its
  peers, and anyone holding the directory can sign peer keys. `link
  revoke NAME` removes a peer at runtime but does not rewrite the file,
  and certificates have no expiry, serial or external chain.
* Links rekey in band (`link rekey`), but there is no automatic periodic
  rekey or certificate renewal.

### Running programs across links

* No signed binaries: a program from a pinned peer is trusted as a local
  file is (capabilities bound what it can do).
* The `peers` policy (`run`/`no-run`, `cpu_ms=`, `pages=`, `kmem=`) is
  read once when the first link starts, so changing a peer's budgets
  needs a restart; a peer's program still gets only a console.
* One program at a time for each link, and one load at a time in all.
* A program for a peer may write 16 KiB between flushes; more is lost
  (and reported).

### Windows over a link

* Only programs that draw through `rt::gfx::Draw` (the clock, the
  terminal, the toolkit's apps) work: `winapp`'s plugin and anything
  that writes pixels itself need a surface, which cannot cross.
* A remote terminal's shell gets no display, so `run clock &` in it says
  there is none.
* A label has at most two list windows.
* Events to a remote window go through `rt::bridge::Push` inside the
  32-event credit and are flushed with a barrier at each burst; a link
  with other one-way traffic filling its data queue can still refuse a
  raw send elsewhere, but window events are not dropped by their own
  stream.
