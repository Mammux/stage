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

Numbers from `cargo xtask test --release` in a 4-core cloud container (QEMU 8.2, TCG):

| Demo | -smp 1 | -smp 4 |
|------|--------|--------|
| pingpong, 1,000,000 messages | 1.2–1.9M msg/s | 1.0–1.3M msg/s |
| fanout, 1000 rounds × 32 workers, same result every round | 1.6 s | 0.5 s (4 harts busy) |
| notify, 160,000 raises from 8 actors | 2 deliveries | ~50–120 deliveries, all bits seen |
| timer, five `#after` timeouts and an `#alarm` | in order, < 2 ms late, never early | same |
| paging, two address spaces at one VA, unmap, ASID rollover | pass | pass |
| user, root actor in U-mode checks forged slots, bad pointers, mint, keep, reply forwarding, `#broken`, a faulting server, a forged reply, a kept continuation whose holder faults | all checks pass, victims killed, root unharmed | same |
| banker, endless handlers with 20 and 60 ms slices, a domain out of CPU, a 2,000-message storm at a mailbox of 16, a 200-message flood from a domain with 64 KiB of kernel memory | ended after 20.1 and 60.1 ms; 3 `#exhausted`, 2 grants, 1 kill; every Full answered by one `#writable`; 28 sent, 172 `Full`, one `#exhausted(kmem)`, every byte back | same |
| bench, ask round trips between user actors (20,000 each) | ~6–9 µs in one domain, ~18–27 µs across domains, ~5–6 µs more through a caretaker | same |
| shell, typed `help`, `echo`, `time`, `spin`, `ls`, `run hello`, `run primes` (no N, 25, 5000), `run nothing`, `trace dump`, `crash blk`, `ls`, `run hello`, `crash fs`, `ls`, `run hello`, `names`, `revoke`, `ls`, `run hello`, `crash`, `exit` into a user-mode shell behind a user-mode console driver, event trace on | a 13 KB program read from the virtio disk runs and answers `#exited(0)`; the trace shows the causal chain of `run hello` from the UART interrupt through the disk reads to the reply; after `crash blk` and `crash fs` the supervisor restarts the service in a fresh domain and `ls` and `run hello` work without a reboot; after `revoke`, `ls` fails with `Dead` and `run hello` still works; crash isolated, `#broken` and `#down` reported | same |
| revoke, caretakers in front of two servers in one domain | 12 of 12 checks: forwarding, clients cannot revoke, `#ok` once the caretaker is dead, `#down(stopped)`, nothing reaches the server afterwards, `Dead` after, the other caretaker unaffected, a request in flight still answered | same |
| unref, workers whose last capability goes, then 100,000 workers spawned, asked once and dropped (the table has 4,096 slots) | 7 of 7 checks: queued requests are handled before the end, a copy or a capability kept by another actor keeps a worker alive, a KILL-only one does not, a worker's own pending ask keeps it alive until the answer, destroying the domain holding the last capability ends it; all 100,000 reclaimed with actor slots, frames and kernel heap flat | same |
| supervise, a one-for-one supervisor (2 restarts per second) and a name server in one domain | 10 of 10 checks: children found by name, clients cannot register, `#none` for a missing name, lookups give SEND-only capabilities, a waiting lookup answered on registration, a crashed child restarted and found again while its sibling is untouched, the limit counted per window, past it both children stopped and their names gone | same |
| proxy, monitor, intention and serializer proxies in front of user servers | 3 of 3 observed; 1 request rejected with `#violation`; 5 requests reach a slow server one at a time, answered in order | same |
| shell disk=keep, three boots on one writable copy of the disk: write, replace, write and remove a file, copy 1 MiB; reboot and read it all back, then start another 1 MiB copy and kill QEMU during it; boot again | the second boot reads the first boot's files, the copy's checksum matches the original's; after the kill the torn copy is not on the disk, the directory is the one from before and the earlier copy is intact. 1 MiB copied (read, written, committed) in ~0.35 s, ~3 MiB/s | same |
| echo, a line plus a 3,000-byte burst typed into the console | all bytes echoed, 0 trap allocations | same |
| net, host talks to the guest's echo service through a forwarded port while the stack drops every 10th TCP data segment it sends; the shell pings the gateway | a line and 64 KiB echoed over TCP (6 retransmissions), a UDP datagram echoed, ping answered in ~1 ms, the connection closed from both ends; echod routed the connection to a capability of its own (`#route`) and the route was released; a STATS capability is refused `#lossy` and answers `#stats` | same |
| sessions, two session shells with the `user` profile in domains under a server domain, beside the console shell | 17 of 17 checks: each greets and answers on its own terminal, `ls` and `run hello` work with the program's output on the session's terminal, `revoke`, `crash blk`, `names`, `trace` and `ping` refused, the file system refuses `write` and `rm`, `exit` reaches the session's report capability, killing one session's domain leaves the other, killing the server domain ends the other session and a domain two levels down, every frame comes back; the console shell still answers | same |
| entropy, the entropy actor on a virtio-rng device: 1 MiB in 2 KiB answers | 6 of 6 checks: out-of-range requests refused, chi-square of the byte frequencies ~230 for 255 degrees of freedom, no answer repeats another's start, reseeded from the device after 1 MiB; two boots begin with different bytes | same |
| ssh, the host's OpenSSH client against Stage's SSH server | `mlkem768x25519-sha256` and `curve25519-sha256` both reach user authentication, with the host key from `target/ssh/known_hosts` and `server-sig-algs`; a key not in `authorized_keys` is refused; two sessions at once, a with the user key (hybrid exchange) and b with the admin key (curve25519): a lists the disk, runs `hello`, is refused `revoke`, `names` and `write`; b gets `names` and may `write` and `revoke`; `crash ssh` on the console kills a's connection actor's domain, a's client ends, b still runs `hello`, and `exit` ends b with status 0; a connection that never logs in is closed after 30 s; as many frames are in use afterwards as before | same |
| telnet, two telnet sessions from the host while the console shell runs | session a is offered echo, lists the disk, runs `hello`, is refused `revoke`, and `exit` closes its connection; session b is dropped while `hello` runs; both sessions end with 6 caretakers revoked and 2 domains killed, and as many frames are in use afterwards as before | same |
| ssh logins, limits, the trace, numbers and 100 logins in a row | four half-open connections from one address are served and a fifth is closed at once; a login with `trace on` shows `#logged_in` and `#ended` in the dump; 100 logins in a row (user key, hybrid exchange) all reach the prompt and exit; one admin session runs `hello` ten times and `spew` (1 MiB of output); afterwards the console's `mem` shows the same frames in use, actors and domains as before. Numbers (`-smp 1`, debug kernel): login to prompt, including the `ssh` process start, mean 76 ms (61 to 108); `run hello` 19 ms; 1 MiB of output in 0.20 s, ~4.9 MiB/s. `-smp 4`: 89 ms, 19 ms, ~5.0 MiB/s | same |
| keys, the host key's keeper and the SSH cryptography in the guest | 13 of 13 checks: the keeper gives its public key and signs 32 bytes, refuses 31 and 33, ignores a `#start` from a client; the secrets page is wiped; the disk has `authorized_keys` and no host key; the bench domain's stacks grow to 48 KiB; all five crypto steps agree with themselves. `cargo xtask test` checks the key is the one in `target/ssh` and the signature on the host. Times (`-smp 1`, user code always optimised): hybrid key exchange both sides ~21 ms, X25519 server side ~0.8 ms, Ed25519 sign ~4.5 ms, check ~2.5 ms, 32 KiB sealed and opened ~7 ms | same |

A full `demo=all` run on 4 harts delivers over a million messages with fewer
than 300 envelope nodes ever allocated, because pools recycle them.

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

## User mode and capabilities (milestone 5b)

* A **domain** is an address space plus a cap table. Each domain maps, for
  every hart, a read-only receive page and a 16 KiB handler stack with a
  guard gap below it (`abi::layout`). User code is built for
  `riscv64imac` (no FP registers to save) by `kernel/build.rs` and loaded as a
  flat image whose `ImageHeader` lists the handler entries.
* A **user actor** is an ordinary actor whose behaviour enters U-mode. Each
  delivery calls the handler afresh with `a0` = state pointer and `a1` = the
  `Delivery` in the receive page; the handler ends with `done` or
  `send_done`. `enter_user` saves the kernel context in the hart's
  `UserFrame` and returns to the scheduler like a longjmp when the handler
  ends. `sscratch` is the frame pointer while in U-mode and 0 in S-mode,
  which is how the trap vector tells the two apart. Interrupts that arrive
  in U-mode are handled and the handler resumes (preemption comes with the
  banker in milestone 6).
* The **seven system calls** use the register map in `abi::syscall`: `send`
  and `send_done` (message in `a2`–`a6`, `t0`, caps in `t1`), `done`, `keep`,
  `mint`, `drop`, and `debug`. `done` and `send_done` with the `EXIT` flag
  also end the actor (direction 12). Every slot is checked before anything moves,
  so a failed send leaves the caller's caps as they were. Forged slots give
  `BadCap`; pointers outside the domain give `BadAddr` (the kernel reads user
  memory only through the domain's page table, never by dereferencing).
* **Caps are installed at delivery** (review C): transferred caps and the
  reply cap travel in the envelope and land in the hart's three-slot receive
  window (`abi::window(i)`); `keep` moves one into the cap table, and
  whatever is left is dropped when the handler ends.
* A **reply capability** owns a mailbox node reserved when the request is
  made (`REPLY_NEW` returns its badge), so the reply never allocates and
  never fails with `Full`. Kernel actors use the same mechanism through
  `Ctx::send(target, Some(me), msg)` and `Ctx::reply`. If a reply cap is
  dropped unused, the node is delivered as **`#broken(reason)`** with the
  cap's badge (review B): `Dropped` (dropped or not kept by `done`),
  `HolderDead` (the holder faulted while holding it), `Undeliverable` (the
  request was still queued when the receiver died). A fault kills only the
  faulting actor; its queued requests break, its domain stays.

## Typed user-space protocols

`user/protocols` (`stage-protocols`) holds the message protocols between
user actors as typed tables, following the design doc's "Typed protocols"
section. Each table row is a message: its tag and where each field travels
(a data word, an `#error` code, a capability, or the payload). The
`messages!` macro (`macro_rules!`, no proc-macro) turns a table into an
enum with `encode`, `decode` and `is_tag`:

```rust
messages! {
    pub reply enum Response<'a> {
        File("file") { word index @ 0, word size @ 1 },
        Done("done") { word status @ 0, word sector @ 1, payload data },
        Writer("writer") { word room @ 0, cap handle @ 0 },
        Error("error") { code code @ 0 },
    }
}
```

A `request enum` decodes foreign tags to `Ok(None)` and refuses a known tag
that is not a request; a `reply enum` refuses anything but a reply
(`#broken` included). The wire format is version 1, the layouts the
services already used, so typed and raw clients interoperate.

| Module | Messages | Client (feature `rt`) |
|---|---|---|
| `fs` | file system: `open`, `read`, `list`, `create`, `remove`; writer `write`, `commit`, `abort` | `Fs`, `Writer` (aborts on drop), `FsError` |
| `blk` | block driver: `read`, `write`, `flush`, `done` (also the answer to `fs` reads) | used by `fs` |
| `domain` | kernel spawn and memory actors | `Spawn`, `Memory` |
| `console` | console and session terminals: `write` (payload), `flush` | `Console` (`write!` sends one message) |
| `program` | disk programs: `start` (console in caps[0], timebase, arguments), `exited(code)` | `Started`, `Args` |

Clients are `async` methods on a capability that return owned results,
for example `Fs(cap).open(b"hello").await -> Result<File, FsError>`.
`FsError` is in the file system's terms (`NotFound`, `NotPermitted`,
`NoSpace`, `Changed`, ...), mapped from the v1 kernel codes by the request
that produced them; v1 cannot tell a missing file from a missing write
right on `#remove` (`NotFoundOrNotPermitted`). Services decode into an
`Incoming` (request, continuation, badge) and answer with
`protocols::respond(reply, response)`.

A disk program needs only the last two, as in `user/hello`:

```rust
fn hello(_state: usize, d: &Delivery) {
    let Some(start) = Started::from(d) else { return };
    let mut console = start.console;
    let _ = write!(console, "hello from the disk image\r\n");
    let _ = start.exit(0);
}
```

`rt::exec` underneath: `call`/`call_buf` ask and turn `#broken` and
`#error(code)` into a `CallError` (convertible to a kernel `Error` with
`?`). A `Reply` gives its payload only inside `with_payload(|bytes| ..)`,
whose closure cannot `.await`, or copies it (`copy_payload`,
`payload_array`, `payload_str`), so no slice of the receive page outlives
its delivery. The fs, shell, root (program loader, driver start-up,
sessions, key checks), sshd and httpd use the typed clients; root's `run`
loader is one async task. The name server, supervisor and caretakers live
in `rt`, which `stage-protocols` depends on, so they keep their own
codecs. The codec tests run on the host:
`cargo test --manifest-path user/Cargo.toml -p stage-protocols --target host-tuple`.

## Interposition and tracing (milestone 8)

**Event trace.** Every send is recorded as the paper's event
`[seq, cause, sender, target, reply, tag]`, plus the request a reply
answers and the first data word, in a ring of 4,096 events per hart that
only that hart writes. `seq` is the envelope's `(hart << 56) | counter`, so
there is no global clock. `cause` is the message whose handler made the
send, which gives the paper's "precedes" relation. A continuation remembers
the last send it travelled with, so a reply (or `#broken`) names the request
it answers, even when it comes back after a device interrupt. Interrupts
and alarms show up as `#notify` events from "interrupt", which start new
chains.

Recording is off until the trace service's `#start` or the boot argument
`trace=on`, and then covers domains whose `traced` flag is set (all, by
default). When off, a send pays one branch: the round-trip benchmark is
within noise of milestone 7. `#dump` prints the rings over the UART, and a
kernel panic does too. In the shell, `trace on`, `trace off` and `trace dump`
drive it; `dump` waits until the console has written everything first.

`cargo xtask trace` boots the shell with tracing on, types `run hello` (or
`--input "..."`), dumps the trace and writes `target/trace.dot` (Graphviz,
with a cluster per hart, `cause` edges solid, `answers` edges dashed and the
chain in red), `target/trace-chain.dot` (just that chain) and
`target/trace.json` (Perfetto). It names user actors from
their `[dD.aI] name:` log lines and recovers tag names by hashing every
`tag!("...")` in the sources. It prints the chain that ends at the last
reply:

```
interrupt -> console (d2.a9) #notify(bits 0x1)
console (d2.a9) -> shell (d3.a10) #byte('\r')
shell (d3.a10) -> root (d1.a7) #run(0), reply to shell (d3.a10)
root (d1.a7) -> fs (d5.a12) #open(0), reply to root (d1.a7)
fs (d5.a12) -> root (d1.a7) #file(0)
root (d1.a7) -> fs (d5.a12) #read(0), reply to root (d1.a7)
fs (d5.a12) -> blk (d4.a11) #read(1), reply to root (d1.a7)
blk (d4.a11) -> root (d1.a7) #done(0)
...                                 (six more 2 KiB reads)
root (d1.a7) -> spawn #domain(0), reply to root (d1.a7)
spawn -> root (d1.a7) #domain(0)
root (d1.a7) -> memory #sync(0), reply to root (d1.a7)
memory -> root (d1.a7) #ok(0)
root (d1.a7) -> spawn #actor(1048576), reply to root (d1.a7)
spawn -> root (d1.a7) #actor(0)
root (d1.a7) -> hello (d6.a13) #start(0), reply to shell (d3.a10)
hello (d6.a13) -> shell (d3.a10) #exited(0)
```

`cargo xtask test` checks this chain in the shell demo: it must start at the
UART interrupt delivered to the console driver, pass through a `#read` to
the block driver and end at the shell.

**Proxies** (`rt::proxy`). A proxy stands between clients and a target;
clients hold a capability to the proxy and cannot tell. Forwarding passes
the receive-window slots straight into the proxy's own send, so transferred
capabilities and the client's continuation go along and the target answers
the client directly. `rt::proxy_entry!` makes a handler that runs a proxy
struct whose address is the actor's state.

* `Monitor` forwards everything and sends its observer
  `#observed(badge, tag, data0, data1)`, without the capabilities.
* `Intention` checks a precondition (`fn(&Delivery) -> bool`) and forwards,
  or answers the client with `#violation(tag, data0)` and logs it.
* `Scheduler<N>` lets at most `limit` requests be open at the target, with
  its own continuations, and holds the rest (capabilities kept, payloads up
  to 256 bytes copied) in arrival order. Answers go back to each client's
  continuation. `limit = 1` is a serializer.

`demo=proxy` puts each in front of a server in one domain: the observer sees
all three requests, `#add(500, 1)` is rejected, and five requests sent at
once to a slow server (it keeps each continuation and answers later) reach
it one at a time and are answered in order.

* Not done: per-actor trace filters, a trace that survives ring wrap-around
  (the oldest events are overwritten), and an async `ask` helper for
  proxies that need to wait on answers.

## Revocation through caretakers (direction 10)

Revoking one capability without killing what it points to, with no kernel
code: a caretaker (`rt::caretaker`) is a forwarding actor in front of a
capability. The grantor creates it in its own domain, hands clients the
caretaker's forward capability (badge `abi::caretaker::FORWARD`, SEND
only) and keeps its revoke capability (badge `REVOKE`, SEND and GRANT,
so it can go to a supervisor). The caretaker forwards every request with
one `send_done`, passing the receive window along, so transferred
capabilities and the client's continuation reach the target and the
target answers the client directly.

`#revoke` through the revoke capability makes the caretaker drop the real
capability and send `#stop` with its own KILL capability to the spawn
actor, passing the revoker's continuation on. The revoker hears `#ok` once
the caretaker is dead. From then on every copy of the forward capability
fails with `Dead`, wherever it went, because the caretaker's slot
generation moved on; nothing has to find them. A request that arrives
between the `#revoke` and the kill is refused with `#error(Dead)` or
breaks with `#broken(Undeliverable)`; it never reaches the target. A
request forwarded before the revocation is the target's and is answered
as usual. The dead caretaker is reclaimed like any other actor.

A client cannot revoke: it cannot re-badge its forward capability, and a
`#revoke` sent through it is forwarded to the target. Not transitive yet:
capabilities that come back through a caretaker are not wrapped (a
membrane can come later).

```rust
// In the grantor, on an rt::exec task:
let r = rt::caretaker::caretaker(SPAWN, MY_DOMAIN, care_main as u64, &raw mut CARE, real).await?;
give(client, r.forward);
// later:
rt::caretaker::revoke(r.revoke, REPLY_NEW)?;   // answered #ok once it is dead
```

In `demo=shell` the root actor puts a caretaker in front of the file
system and gives the shell only its forward capability; `ls` goes through
it. `revoke` asks the root actor to revoke it; the next `ls` fails with
`Dead`, while `run hello`, which reads the disk through the root actor's
own capability, still works. `demo=revoke` checks the edge cases (see the
table above), and `demo=bench` measures the extra hop: about 5–6 µs on top
of a 23 µs cross-domain round trip, one more delivery and handler, in the
server's domain, so no extra `satp` switch.

## Supervision and the name server (direction 11)

Restarting crashed services, with no new kernel mechanism: an
Erlang-style supervisor (`rt::supervisor`) and a name server
(`rt::nameserver`), both in `rt`, both built on `#monitor`/`#down`,
domain teardown and the `rt::exec` executor.

**Name server.** An actor in its creator's domain, with two
capabilities told apart by badge: `abi::names::REGISTER` (for
supervisors: `#register(name)` with an actor capability that has GRANT,
`#unregister`) and `LOOKUP` (`#lookup(name, wait)`, `#list`; clients get
SEND-only copies). A lookup answers `#found` with a SEND-only copy of the
capability, so a client can neither copy nor re-badge it, or `#none`;
with `wait` it is answered at the next registration of that name. The
server monitors every actor it registers and forgets the entry on
`#down`. A client whose send fails with `Dead` looks the name up again.

**Supervisor.** Bookkeeping that an actor keeps next to its executor,
with the actor's own `async` start function per child (starting a
program is a conversation: a domain, its pages, an actor, setup
messages). `rt::supervisor::start` runs it and adopts the child: it
monitors the child's actor and publishes the child's client capability
under its label in the name server. Every delivery goes to
`Supervisor::handle`; a child's `#down` gives `Event::Restart(i)` and the
actor runs `start` for that child only (one for one). More than
`intensity` restarts within `period` gives `Event::GaveUp`: every name is
withdrawn and every child stopped. A child with a domain of its own gets
a fresh one on each restart; the old domain is destroyed (`#kill`) only
once the new incarnation is up, so a restarted driver has reset its
device before the old DMA pages are freed.

```rust
static mut SUP: Supervisor<2> = Supervisor::new(["blk", "fs"]);
sup().configure(SPAWN, names.register, 3, 10 * timebase);  // 3 restarts in 10 s
rt::supervisor::start(sup, BLK, start_child).await?;       // start, monitor, publish
// in the handler, after exec.deliver(d):
match sup().handle(d) {
    Event::Restart(i, _) => { exec().spawn(restart(i)); }   // start(sup, i, start_child) again
    Event::GaveUp(..) => { /* report, or end and let our supervisor see it */ }
    Event::None => {}
}
```

In `demo=shell` the root actor supervises the block driver and the file
system (3 restarts in 10 s). The file system gets a name server lookup
capability instead of a block driver capability and finds `blk` by name;
when a read fails with `Dead` it keeps the request, looks `blk` up again
with `wait` and sends it to the new driver. The shell keeps reaching the
file system through its caretaker (direction 10): the start function
points the caretaker at each new file system with `#retarget`. `crash
blk` and `crash fs` in the shell ask the root actor to make the service
fault (through the unbadged capability only the supervisor holds); it
answers once the service is back, and the next `ls` and `run hello` work
without a reboot. `names` lists the name server's entries.

The only kernel change: the memory actor's `#map_mmio` now hands the
register capability back with `#ok`, so a supervisor can map the device
into a restarted driver's new domain. The console driver, the shell and
the network services are not supervised yet: their peers hold their
capabilities from boot, and restarting one of the network trio needs
rest-for-one restarts.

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
