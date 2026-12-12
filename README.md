# Stage

Stage is a small multi-core microkernel in Rust for 64-bit RISC-V. Its only
computational primitive is sending a message to an actor, after Hewitt, Bishop
and Steiger (1973). The reference target is QEMU's `virt` machine with 4 harts.

The design lives in the project's design document ("Actor OS on RISC-V — Rust
design document"), amended by the design review ("Stage design review:
strengths, weaknesses and proposed changes"), all of whose recommendations
were adopted. This repository follows the milestones in order.

## Status

| # | Milestone | State |
|---|-----------|-------|
| 1 | Hello, hart: boot under OpenSBI, device tree summary, clean exit | done |
| 2 | Kernel actors on one hart: mailbox, envelope pools, FIFO run queue with LIFO slot, ping-pong of 1,000,000 messages | done |
| 3 | All harts: HSM start, steal-half work stealing, IPI wakeups, remote envelope free lists, Idle/Queued/Running protocol | done |
| 4 | Traps, timer and notifications: trap vector, PLIC claim with disable and `#ack`, `#alarm` and `#after`, console actor | done |
| 5 | User mode and capabilities (5a paging, 5b user mode and capabilities, 5c spawn/memory actors, ELF loader and shell, 5d round-trip benchmark): Sv39 domains, ASID probing and recycling, seven syscalls with messages in registers, receive windows and `keep`, reply caps with reserved envelopes, `#broken` and `#monitor`, `send_done` with direct handoff, MMIO mapping, flat-binary root actor | done |
| 6 | Banker and overrun: exact CPU charging, `#exhausted`, killing overrunning handlers, `WANT_WRITABLE` / `#writable` | done |
| 7 | virtio-blk and a read-only file system: user-mode block driver with DMA via `#phys`, file system actor over a flat archive on disk, `ls` and `run` in the shell | done |
| 8 | Interposition and tracing: monitor, intention and scheduler proxies in `rt`, per-hart trace rings, `cargo xtask trace` | done |

Beyond the milestones, from the design document's "Beyond milestone 8":

| # | Direction | State |
|---|-----------|-------|
| 9 | Networking: a rudimentary TCP/IP stack, see [Networking](#networking-rudimentary) | done (rudimentary) |
| 9b | A web server for thousands of connections (design: "Stage web server for thousands of connections"), see [Scaling the network](#scaling-the-network-direction-9b) | all 6 steps built (2.5x not shown on a 4-core host) |
| 10 | Revocation through caretakers in `rt`, see [Revocation](#revocation-through-caretakers-direction-10) | done |
| 11 | Supervision and a name server in `rt`, see [Supervision](#supervision-and-the-name-server-direction-11) | done |
| 12 | Reclamation through kernel reference counts and `#unreferenced`, see [Reclamation](#reclaiming-unreferenced-actors-direction-12) | done |
| 13 | Writable storage: a copy-on-write file system on the virtio disk, write rights as a capability, see [Writable storage](#writable-storage-direction-13) | done |
| SSH | Remote shells over telnet and SSH (design: "Stage SSH server design"), see [Remote shells](#remote-shells-ssh-design) | all 8 steps (session shells, stack routes, telnet, entropy, crypto and keys, SSH transport, login and channels, hardening and numbers); SSH on host port echo + 2 (5557), telnet on echo + 3 (5558) |
| Typed | Typed protocols (design doc "Typed protocols"): `messages!` tables for the file system, block driver and domain services, async clients, `rt::exec::call` and a reply payload that cannot outlive its delivery, see [Typed user-space protocols](#typed-user-space-protocols) | fs, blk, spawn, memory, console and program done; name server, supervisor and caretakers keep their `rt` codecs |

What each demo checks, and the latest numbers, are in
[docs/reference/demos.md](docs/reference/demos.md).

## Design reviews

Both design reviews were adopted. Their logs are in
[docs/history/design-review-1.md](docs/history/design-review-1.md) and
[docs/history/design-review-2.md](docs/history/design-review-2.md); every
pull request is listed in [docs/history/milestones.md](docs/history/milestones.md).

## Layout

```
abi/        no_std types shared with user space: Message, CapSlot, syscall numbers and
            register map, rights, Delivery, user layout, image header, tag!()
lockfree/   no_std lock-free Mailbox (Vyukov MPSC, bounded), per-hart node Pool with
            remote free lists, FIFO LocalQueue with steal-half, and a loom model
            of the actor status protocol
kernel/     the S-mode kernel binary
  src/boot.S      _start, BSS clear, per-hart stacks, secondary entry
  src/main.rs     kmain, secondary_main, panic handler
  src/dtb.rs      device tree -> BootInfo
  src/mem/        high-half layout, kernel heap, bitmap frame allocator,
                  Sv39 page tables and ASIDs (paging.rs)
  src/actor.rs    Actor, actor table, send, kill and drain, Ctx
  src/cap.rs      capabilities, reply capabilities with reserved nodes, cap tables
  src/domain.rs   domains: address space, cap table, receive pages, handler stacks, image loading
  src/user.rs     user actors, U-mode entry, the seven system calls
  src/user.S      enter_user and the U-mode trap path
  src/services.rs the spawn and memory actors
  src/buf.rs      buffer capabilities: one address per buffer, mapped while held, moved by unmapping
  src/sched.rs    per-hart run queues, stealing, idle/wake
  src/reclaim.rs  deferred freeing of dead actors and address spaces after quiescent states
  src/trap.S      trap vector (S-mode traps; U-mode traps go to user.S)
  src/trap.rs     trap dispatch: IPI, timer, external interrupt
  src/timer.rs    per-hart timer queues, kernel tick, timer actor (#alarm, #after, #now)
  src/irq.rs      PLIC claim/complete/disable, IRQ line actors (#subscribe, #ack, #mask, #unmask)
  src/trace.rs    the event trace: per-hart rings, the trace service (#start, #stop, #dump)
  src/uart.rs     console driver actor for the NS16550A
  src/demos.rs    milestone demos (hello, pingpong, fanout, notify, timer, paging, user, echo)
  build.rs        builds ../user: the root actor as a flat image, the other programs
                  as ELF files in the initial archive, and target/disk.img
user/       user-mode crates, a separate workspace built for riscv64imac
  rt/             system calls, handler entry!, println!, proxy.rs (monitor,
                  intention and scheduler proxies), exec.rs (tasks, ask,
                  send_when_ready), names.rs (capabilities by name),
                  caretaker.rs (revocable capabilities), supervisor.rs
                  (one-for-one restarts), nameserver.rs (the name server)
  root/           the root actor (5b checks; boot.rs: the ELF loader and the supervisor
                  of blk and fs), echo server, victim, proxies.rs, revoke.rs and
                  supervise.rs (the proxy, revoke and supervise demos)
  console/        user-mode NS16550A console driver
  shell/          the shell
  blk/            user-mode virtio-blk driver (milestone 7)
  fs/             file system actor: copy-on-write, writable (direction 13)
  hello/          a program that lives on the disk image
  net/            user-mode virtio-net driver
  tcpip/          the TCP/IP stack actor: ARP, IPv4, ICMP echo, UDP, minimal TCP
  echod/          echo service on TCP and UDP port 7
  prog.ld         link script for programs the loader starts
xtask/      host helper: build, run QEMU, run demos as tests, attach GDB, turn
            a trace dump into Graphviz and Perfetto files (trace.rs)
```

The mailbox, pools and run queue live in their own crate (rather than
`kernel/src/mailbox.rs` as the design sketches) so they can be tested on the
host and under loom.

## Build and run

Needs a stable Rust toolchain (1.88 or newer), `qemu-system-riscv64` with its
bundled OpenSBI, and optionally `gdb-multiarch` or `riscv64-unknown-elf-gdb`.
On Ubuntu: `apt install qemu-system-misc opensbi gdb-multiarch`.

```sh
cargo run                         # boot all demos on 4 harts (the runner is QEMU)
cargo xtask run --smp 2 --args "demo=fanout"
cargo xtask run --args demo=shell   # the shell; files written go to target/disk-rw.img and stay
cargo xtask test --release        # every demo at -smp 1 and -smp 4, checks PASS and exit code (boots with slice=100)
cargo xtask test --args demo=shell   # just one of them
cargo xtask gdb                   # QEMU halted with -s -S, GDB attached
cargo xtask trace                 # trace `run hello` in the shell: target/trace*.dot, target/trace.json
cargo test-host                   # host unit tests for abi and lockfree
cargo test --manifest-path user/Cargo.toml -p stage-protocols --target host-tuple   # protocol codecs
RUSTFLAGS="--cfg loom" cargo test --target host-tuple -p stage-lockfree --release   # loom
```

The kernel command line (`-append`) selects demos: `demo=hello`, `demo=pingpong`,
`demo=fanout`, `demo=notify`, `demo=timer`, `demo=paging`, `demo=user`, `demo=bench`, `demo=banker`, `demo=proxy`, `demo=revoke`, `demo=reclaim`, `demo=unref`, `demo=shell` (with `ls`, `run hello`, `write`, `cat`, `revoke` and `trace`), `demo=net`
(the same system; its test talks to it over the network), `demo=echo`,
a comma-separated list, or `demo=all` (the default; everything except `shell`, `net` and `echo`,
which wait for typing). Try `cargo xtask run --args demo=shell`.

QEMU gets a virtio-net card on its user network, with host port 5555
(`STAGE_NET_PORT` changes it) forwarded to the guest's echo service on TCP and
UDP port 7. With `cargo xtask run --args demo=shell` running, `nc localhost 5555`
in another terminal gets every line back, and `ping` and `netstat` work in the
shell. `STAGE_PCAP=file.pcap` records the card's traffic.
Try `cargo xtask run --args demo=echo` and type; `q` ends it.

`cargo xtask test` types into the console for `demo=echo` once the kernel prints
that it is ready, and every run fails if the trap handler ever allocated.

## Reference

The concepts and interfaces as built are in [docs/reference](docs/reference/):
[concepts](docs/reference/concepts.md),
[system calls](docs/reference/syscalls.md),
[kernel services](docs/reference/kernel-services.md),
[typed protocols](docs/reference/protocols.md),
[the `rt` runtime](docs/reference/rt.md) and
[demos and numbers](docs/reference/demos.md).

## How it works inside

Each subsystem has a page of its own in [docs/subsystems](docs/subsystems/):
[scheduler](docs/subsystems/scheduler.md),
[traps and timer](docs/subsystems/traps-and-timer.md),
[memory](docs/subsystems/memory.md),
[user mode](docs/subsystems/user-mode.md),
[lifecycle](docs/subsystems/lifecycle.md),
[banker](docs/subsystems/banker.md),
[boot](docs/subsystems/boot.md),
[trace](docs/subsystems/trace.md),
[storage](docs/subsystems/storage.md),
[network](docs/subsystems/network.md) and
[remote shells](docs/subsystems/ssh.md).

## Known limitations

What is simplified or not done yet is in
[docs/history/limitations.md](docs/history/limitations.md).
