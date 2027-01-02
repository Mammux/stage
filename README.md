# Stage

Stage is a small multi-core microkernel in Rust for 64-bit RISC-V. Its only
computational primitive is sending a message to an actor, after Hewitt, Bishop
and Steiger (1973). Everything above the kernel, from device drivers to a
TCP/IP stack, a copy-on-write file system and an SSH server, is user-mode
actors that hold only the capabilities they were given. The reference target
is QEMU's `virt` machine with 4 harts.

<p align="center">
  <img src="docs/images/gallery.png" alt="Stage's terminal shell and widget gallery" width="80%">
</p>
<p align="center"><em>Stage's compositor: a terminal shell beside the widget gallery, all user-mode actors.</em></p>

<p align="center">
  <img src="docs/images/clock.png" alt="Stage's terminal and clock app" width="48%">
  <img src="docs/images/monitor.png" alt="Stage's system monitor showing harts, domains and message flows" width="48%">
</p>
<p align="center"><em>Left: the terminal and clock app. Right: the system monitor with live hart, domain and message-flow data.</em></p>

## Quick start

Needs Rust 1.88 or newer (via `rustup`) and `qemu-system-riscv64` with
OpenSBI (`apt install qemu-system-misc opensbi` on Ubuntu).

```sh
cargo run                                  # every non-interactive demo on 4 harts, then exit
cargo xtask run --args demo=shell          # the interactive system
cargo xtask run --gui                      # the graphical desktop (terminal, clock, monitor, gallery)
```

At the `stage>` prompt, try `help`, `ls`, `run primes 25` and `ping`. In the
graphical desktop's terminal window, try `run clock &`, `run monitor &` and
`run gallery &`. From another terminal, `nc localhost 5555` reaches the
echo service, `curl http://127.0.0.1:5556/` the web server, `nc localhost
5563` the daytime service, and `ssh -p 5557 stage@127.0.0.1` the SSH
server. More in [getting started](docs/guide/getting-started.md).

## Status

All eight milestones of the design document are built, and so are these
directions from its "Beyond milestone 8" section:

| # | Milestone or direction | State |
|---|-----------|-------|
| 1-4 | Boot, kernel actors, all harts with work stealing, traps, timer and notification bits | done |
| 5 | User mode and capabilities: Sv39 domains, seven system calls, reply capabilities and `#broken`, spawn and memory actors, ELF loader, shell | done |
| 6 | Banker and overrun: CPU charging, slices, budgets, `#writable` | done |
| 7 | virtio-blk and a file system | done |
| 8 | Interposition and tracing: proxies in `rt`, per-hart trace rings, `cargo xtask trace` | done |
| 9 | Networking: virtio-net and a TCP/IP stack | done (rudimentary) |
| 9b | A web server for thousands of connections: sharded stack, socket rings, `httpd` | done; the 2.5x speed-up at `-smp 4` is not shown on a 4-core host |
| 10 | Revocation through caretakers | done |
| 11 | Supervision and a name server | done |
| 12 | Reclaiming unreferenced actors | done |
| 13 | Writable storage: copy-on-write file system with directories, write rights and directory capabilities | done |
| SSH | Remote shells over telnet and SSH, with login profiles | done |
| Users | Named local accounts and `name@instance` principals across links, per-session filesystem namespaces, revocable delegated homes and transient local homes | done |
| Link | Messages between instances: a bridge per TCP link, proxies for the peer's capabilities; named instances, links authenticated with host keys and encrypted, other instances' disks from the shell, programs run across links, and their windows (the clock, the terminal) drawn from draw lists | done, up to 8 links per instance, no reconnection |
| AMQP | A small AMQP 0-9-1 broker, `amqpd`, for clients on the host and for Stage programs (manifest `service("amqp")`) | done, in memory only |
| Typed | Typed protocols: `messages!` tables (`stage-protocols`, depends on `abi` only) and async clients in `rt` | done for fs, blk, domain, console, program and `rt`'s own name server, caretakers, supervisor, proxies and `#grant` |
| 14 | Real hardware | not started |

Every pull request is listed in [docs/history/milestones.md](docs/history/milestones.md),
and what is not done yet, simplified or still to check in [TODO.md](TODO.md).

## Documentation

| For | Start at |
|---|---|
| Running and using Stage | [docs/guide](docs/guide/): [getting started](docs/guide/getting-started.md), [the shell](docs/guide/shell.md), [networking](docs/guide/networking.md), [remote shells](docs/guide/remote-shells.md), [the AMQP broker](docs/guide/amqp.md), [tracing](docs/guide/tracing.md), [writing a program](docs/guide/writing-programs.md) |
| The concepts and interfaces as built | [docs/reference](docs/reference/): [concepts](docs/reference/concepts.md), [system calls](docs/reference/syscalls.md), [kernel services](docs/reference/kernel-services.md), [typed protocols](docs/reference/protocols.md), [the `rt` runtime](docs/reference/rt.md), [the GUI toolkit](docs/reference/ui.md), [demos and numbers](docs/reference/demos.md) |
| Changing Stage | [CONTRIBUTING.md](CONTRIBUTING.md), [layout](docs/contributing/layout.md), [testing](docs/contributing/testing.md), [debugging](docs/contributing/debugging.md); AI agents also read [AGENTS.md](AGENTS.md) |
| How each part works inside | [docs/subsystems](docs/subsystems/): [scheduler](docs/subsystems/scheduler.md), [traps and timer](docs/subsystems/traps-and-timer.md), [memory](docs/subsystems/memory.md), [user mode](docs/subsystems/user-mode.md), [lifecycle](docs/subsystems/lifecycle.md), [banker](docs/subsystems/banker.md), [boot](docs/subsystems/boot.md), [trace](docs/subsystems/trace.md), [storage](docs/subsystems/storage.md), [network](docs/subsystems/network.md), [links between instances](docs/subsystems/link.md), [remote shells](docs/subsystems/ssh.md), [users and namespaces](docs/subsystems/users.md), [the AMQP broker](docs/subsystems/amqp.md), [GUI](docs/subsystems/gui.md) |
| What is not done yet | [TODO.md](TODO.md): limitations, simplifications and future work, by area |
| How Stage got here | [docs/history](docs/history/): [milestones and PRs](docs/history/milestones.md), [design documents](docs/history/design-docs.md), [design review 1](docs/history/design-review-1.md), [design review 2](docs/history/design-review-2.md), [web server build log](docs/history/web-server-steps.md), [SSH build log](docs/history/ssh-steps.md) |

The design itself lives in the design document ("Actor OS on RISC-V — Rust
design document"), which this repository follows; see
[docs/history/design-docs.md](docs/history/design-docs.md).
