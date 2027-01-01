# Repository layout

Two Cargo workspaces: the top level (host crates and the kernel) and
`user/` (user programs, built for `riscv64imac` by `kernel/build.rs`).
Update this page when you add, remove or rename a crate or a kernel
source file. Most files start with a `//!` comment that says what they
are; `cargo doc` renders them.

## Top-level workspace

```
abi/          no_std types shared with user space: Message, CapSlot, syscall numbers
              and register map, rights, Delivery and kinds, errors, user address
              layout, image and archive headers, the disk format (disk.rs), the
              trace service's #snapshot layout (snapshot.rs), tag!()
lockfree/     no_std lock-free Mailbox (Vyukov MPSC, bounded), per-hart node Pool
              with remote free lists, FIFO run queue with steal-half (runq.rs),
              and a loom model of the actor status protocol (protocol_model.rs)
sockring/     shared-memory socket and frame rings between the network stack,
              the driver and httpd; host and loom tests
ring/         small single-producer/single-consumer shared-memory ring over
              a buffer capability (9 pages, 32 slots); host tests
sshcrypto/    no_std wrappers over pinned RustCrypto and dalek crates: X25519,
              ML-KEM hybrid, Ed25519, chacha20-poly1305@openssh.com, ChaCha20 RNG
amqp/         stage-amqp, no_std: the AMQP 0-9-1 codec (wire.rs), topic matching,
              the shared message store of 2 KiB chunks (store.rs, loom-checked
              free list), the broker core (broker.rs) and the durable snapshot
              format (snapshot.rs); host tests
kernel/       the S-mode kernel binary
  build.rs        builds ../user: the root actor as a flat image, the other
                  programs as ELF files in the initial archive, target/disk.img
  build_keys.rs   SSH keys made once in target/ssh/
  linker.ld       kernel link script
  src/boot.S      _start, BSS clear, boot page table, per-hart stacks, secondary entry
  src/main.rs     kmain, secondary_main, device probing, panic handler
  src/arch.rs     CSR helpers
  src/sbi.rs      the SBI calls the kernel uses
  src/console.rs  kernel log (kprintln), one line at a time per hart
  src/dtb.rs      device tree -> BootInfo, boot arguments
  src/mem/        heap, bitmap frame allocator (frame.rs), Sv39 tables and ASIDs (paging.rs)
  src/actor.rs    Actor, actor table, send, kill and drain, reference counts, Ctx
  src/cap.rs      capabilities, reply capabilities with reserved nodes, cap tables
  src/domain.rs   domains: address space, cap table, receive pages, handler stacks, budgets
  src/user.rs     user actors, U-mode entry, the seven system calls
  src/user.S      enter_user and the U-mode trap path
  src/services.rs the spawn and memory actors
  src/buf.rs      buffer capabilities
  src/sched.rs    per-hart run queues, pinned queues, stealing, idle and wake
  src/reclaim.rs  deferred freeing of dead actors and address spaces
  src/trap.S      S-mode trap vector
  src/trap.rs     trap dispatch: IPI, timer, external interrupt
  src/timer.rs    per-hart timer queues, kernel tick, slices, timer actor
  src/irq.rs      PLIC, IRQ line actors
  src/trace.rs    per-hart event rings, the trace service
  src/uart.rs     the kernel console actor for the NS16550A
  src/demos.rs    the kernel side of every demo= and the RESULT lines tests check
xtask/        host helper: build, run QEMU, tests, GDB, trace graphs (trace.rs),
              load generators (load.rs, raw.rs), font.rs (writes rt's font.rs
              from Cozette's BDF file), a blocking AMQP client for demo=net amqp
              (amqp.rs)
www/          files the web server serves (copied onto the disk)
```

## User workspace (`user/`)

```
ui/           the GUI toolkit (stage-ui): tree.rs (widgets, layout, input), paint.rs
              (drawing through rt::gfx::Draw, theme), host.rs (App, the window, app!)
rt/           the runtime: system calls, entry!, println!, respond, exec.rs
              (executor, ask, call, Reply, within), actor.rs (actor! and
              pure_actor!), team.rs
              (supervised actors in a program's domain), names.rs, caretaker.rs, supervisor.rs,
              nameserver.rs, proxy.rs, gfx.rs (drawing, antialiased discs and
              capsules) and font.rs (generated), utf8.rs, keymap.rs (keyboard
              layouts), calendar.rs (dates from Unix time), and the
              typed clients fs.rs, console.rs, program.rs (Started, Caps, manifest!), domain.rs, gpu.rs,
              display.rs, net.rs (the stack for programs), amqp.rs (the AMQP
              broker for programs), and bridge.rs (link proxies, the bridge client)
protocols/    stage-protocols (depends on abi only): messages! (macros.rs), wire.rs
              (values for actor! protocols), manifest.rs (what a program asks
              the root actor for) and the
              fs, blk, domain, console, program, names, caretaker, proxy,
              grant, gpu, display and input tables, drawlist.rs (the commands of a
              list window's #draw), bridge.rs, link.rs (the frames between bridges),
              users.rs (the users service's keys, sessions and delegations),
              and amqp.rs (amqpd's actors and its sessions for programs)
root/         the root actor: boot.rs (ELF loader, supervision tree), run.rs (run,
              load, also for linked instances), relay.rs (console relay and
              banker for linked instances' programs), keys.rs, and the user-mode demos (main.rs = demo=user,
              proxies.rs, revoke.rs, supervise.rs, unref.rs, sessions.rs, entropy.rs,
              link.rs = the table of links, runners, #runon, the demo=link checks and lecho), gui.rs (the GPU driver at
              boot, the GUI demos' checks, setup_app for programs a desktop shell runs),
              users.rs (#newsession/#endsession and per-session root badges),
              wall.rs (the real-time clock, read once at boot)
console/      user-mode NS16550A console driver
shell/        the shell (also the session shell)
lisp/         no_std Lisp expression evaluator used by the shell REPL
blk/          virtio-blk driver
fs/           the copy-on-write file system
net/          virtio-net driver and flow steering
tcpip/        the TCP/IP stack shard: tcp.rs, tcp/rings.rs (socket rings), fring.rs
echod/        echo service on TCP and UDP port 7
inetd/        discard, daytime, qotd, chargen, time and finger (ports 9, 13, 17, 19, 37, 79)
httpd/        the web server on port 80
rng/          virtio-rng driver
gpu/          virtio-gpu driver (2D): framebuffer, flushes, cursor plane
input/        virtio-input driver (keyboard or tablet), events with credit
compositor/   the compositor: display actor, window actors, composition
winapp/       a small windowed app for the GUI demos
term/         disk program: a terminal window running a shell (started at boot)
plugin/       a plugin an app embeds in its window (GUI step 5)
clock/        disk program: an analog clock in a window (run clock & in the terminal)
monitor/      disk program: the system monitor (run monitor & in the terminal)
gallery/      disk program: every widget of the toolkit (run gallery & in the terminal)
editor/       disk program: GUI text editor, confined to data/editor
entropy/      the entropy actor (ChaCha20, fast key erasure)
sshkeys/      the SSH host key keeper
telnetd/      the telnet server and connection actor
sshd/         the SSH server and connection actor
users/        local accounts, per-session namespaces and home delegations across links
bridge/       a link between two instances: one TCP connection, exports, imports, questions
cryptobench/  checks and times sshcrypto in the guest (demo=keys)
hello/        disk program: a greeting
primes/       disk program: the first N primes
pprimes/      disk program: the first N primes, found by a supervised team of worker actors on several harts
notes/        disk program: notes in a directory of its own (the capability manifest example)
nc/           disk program: a small netcat (the manifest's service("net") and listen(7000), rt::net example)
ping/         disk program: traditional ICMP ping (manifest service("net"), rt::net::Net::ping)
amqpd/        disk program: the AMQP 0-9-1 broker (main, broker, connection and session actors)
amqpcat/      disk program: a client of amqpd (the manifest's service("amqp") and rt::amqp example)
spew/         disk program: 1 MiB of output
burn/         disk program: uses the CPU until stopped (budget tests)
prog.ld       link script for programs the loader starts
```

Programs in `PROGRAMS` in `kernel/build.rs` go into the initial archive
(started by root at boot); those in `DISK_PROGRAMS` go onto the disk
(started with `run`).
