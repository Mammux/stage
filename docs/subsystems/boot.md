# Boot and the root actor

For contributors working on `kernel/src/main.rs`, `kernel/build.rs` and
`user/root`. How a user-mode system comes up, who holds which capability,
and how services are restarted. `user/root/src/boot.rs` has the details
in its module comment.

## From reset to `#boot`

1. OpenSBI starts the boot hart at `_start` (`boot.S`), which clears BSS,
   builds the boot page table and jumps to the high half (see
   [memory.md](memory.md)). The other harts are started through SBI HSM.
2. `kmain` reads the device tree into `BootInfo` (`dtb.rs`), including the
   command line (`demo=`, `slice=`, `trace=`, `telnet=`).
3. The kernel probes the virtio-mmio slots for a block device (ID 2), a
   network card (ID 1) and an entropy device (ID 4), and makes an IRQ line
   actor for each.
4. For `demo=shell` and the network and SSH demos, the kernel loads the
   root actor's flat image (built by `kernel/build.rs`), maps the initial
   archive read-only at `ARCHIVE_BASE`, maps the SSH host key's seed on a
   secrets page (`SECRETS_BASE`), gives the root actor its boot
   capabilities and sends `#boot(archive_len, timebase_hz, devices,
   harts)`. The kernel console actor is not started in this mode.

The root actor's boot capabilities are the timer, spawn and memory actors,
the tracer, the UART's register range and line, and for each device found
its registers and line, plus a DMA capability (`#phys`) when there is a
DMA-capable device. Last come the registers of the Goldfish real-time
clock (`google,goldfish-rtc` in the device tree, boot bit `RTC`), with no
line: the root actor maps them into its own domain, reads the time once
(`wall.rs`) and keeps the Unix time at timer tick 0, which it gives to
graphical programs in `#clock`.

## The root actor

On `#boot` the root actor runs one `rt::exec` task that does the whole
boot, one `ask` after another:

* **Loading programs.** For each program it finds the ELF in the initial
  archive, asks the spawn actor for a domain, asks the memory actor to
  `#alloc` the pages of every loadable segment and `#load` the file bytes
  into them, waits for `#sync`, and asks for an actor at the ELF entry
  (`load_program`, the user-space ELF loader). The root actor's own image
  is one RWX region; programs it loads get per-segment permissions.
* **Console, shell and names.** It maps the UART into the console
  driver's domain, starts a name server (`rt::nameserver`), and puts a
  caretaker in front of the console driver and another in front of the
  shell. The shell's console capability, the console's subscriber, and
  programs' console capabilities all point at those caretakers, so they
  survive restarts of either end. A supervisor holds the console driver
  and the shell (`console`, `shell`).
* **Disk.** The block driver and the file system are children of a
  one-for-one supervisor (3 restarts in 10 s). The file system finds the
  driver by name. The shell reaches the file system through a caretaker,
  which the start function points at every new file system.
* **Network.** One stack shard per hart (at most 4), the virtio-net driver,
  `echod`, `inetd` (discard, daytime, qotd, chargen, time and finger)
  and one `httpd` worker per shard. Separate supervisors hold the
  driver and web workers (`net`, `web`, `web1` to `web3`), each shard
  (`tcpip`, `tcpip1` to `tcpip3`), `echod` and `inetd`. Clients reach a shard
  through a badge-preserving proxy in the root domain, so their
  capabilities survive a shard restart; the proxy re-mints the shard
  capability with the client's badge and root points it at each new
  shard. A driver restart attaches fresh frame rings to the existing
  shards. A shard restart reattaches its ring, marks root's links lost
  and replaced, and restarts the web worker on that shard plus, for shard
  0, `echod`, `inetd`, `telnetd` and `sshd`, so they re-register their listeners.
* **Users.** With a disk, root starts `users` in a domain of its own
  before the remote shell servers. It gets a name-server lookup, the
  writable disk, a read-only `HIDE_PRIVATE` view of the disk (for
  session `/system` mounts), the spawn actor and a copyable capability to
  its domain (for namespace and delegation-caretaker actors). Root keeps
  the unbadged users capability to offer peers over links and to give the
  SSH server. Users reads `accounts`; its session namespaces and
  delegations are described in [users.md](users.md).
* **Remote shells.** The entropy driver and actor, the key keeper, and a
  third supervisor for `telnetd` and `sshd`.
* Only then does the shell get `#ready`.

Capabilities are attenuated: the root actor gives every client a badged
SEND-only capability (`client`) and services only the rights they need
(`only`). The DMA capability goes to the block and network drivers
alone, because QEMU's virt machine has no IOMMU.

## Serving the shell

After boot the root actor answers its clients, told apart by badge:

| Badge | Holder | May |
|---|---|---|
| 4 | the console shell | everything |
| 6 | an SSH admin session | everything |
| 7 | a user or guest session | `#ls`, `#run`; not `#revoke` or `#crash` |
| 8 | the telnet and SSH servers | `#load` of `shell`, `telnetd` and `sshd` only, and `#newsession`/`#endsession` for user sessions |
| `CLIENT \| 0x400 \| admin << 4 \| sid` | a user session's shell | `#run` and the usual root operations for its role; `#run` grants `data`/`dir` from that session's namespace |

* `#run` reads the program from the file system into a buffer in root's
  domain, loads it into a fresh domain (under the caller's domain when
  given one) and sends it `#start` with the console or session terminal
  and arguments; the program's continuation is the shell's, so the
  program answers the shell itself with `#exited(code)`, or the shell
  gets `#broken` if it dies. For a session-badged caller, root resolves
  the manifest's `data` and `dir` capabilities against the session's
  namespace capability (kept from `#newsession`) instead of the whole
  disk.
* `#revoke` revokes the shell's file system caretaker.
* `#crash` with a service's name makes that child fault on purpose and
  answers `#restarted(restarts)` once the supervisor has it back (and,
  for a stack shard, once the built-in services on it have restarted).

## Restarts

A child with a domain of its own gets a fresh one on each restart; the
old domain is destroyed only once the new incarnation is up, so a
restarted driver has reset its device before the old DMA pages are
freed. The memory actor's `#map_mmio` hands the register capability back
with `#ok`, so a supervisor can map the device into a restarted driver's
new domain. The console driver and the shell keep their peers connected
through caretakers that root retargets; console restarts also remap the
UART, and shell restarts start a fresh domain under root and re-grant its
capabilities. Stack shards keep clients through their proxies; a shard
restart loses the shard's connections and listener registrations, and
root restarts the built-in services that listen on it (and root's link
listener re-listens). A network disk program whose listener was on a
restarted shard keeps a working stack capability but has to listen again
itself; the same is true for its open connections.
