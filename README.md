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

## Design review changes

All recommendations of the design review were adopted and the design document
was updated to match. What is already built:

* **Run queue:** a bounded FIFO ring per hart (owner pops the oldest, thieves
  steal half in one step), a one-entry LIFO slot for the most recently woken
  actor (never stolen, at most 3 picks in a row) and an overflow queue for
  when the ring is full. This replaces the original Chase–Lev deque.
* **Envelope pools:** mailbox nodes come from the sending hart's pool. A hart
  that delivers another hart's node pushes it onto that pool's remote free
  list (a lock-free stack), and the owner takes the whole list in one swap
  when its local list runs dry.
* **Notification bits (change D):** each actor has a notification word.
  Interrupts and alarms OR bits into it and queue the actor; the kernel
  delivers pending bits first as one `#notify(bits)`. Never allocates, never
  `Full`, coalesces under storms, costs no budget. An actor is runnable when
  its mailbox or its notification word is non-empty.

The rest lands with later milestones, as listed in the status table above
and in the design document: capabilities installed at delivery (C), `#broken`
and `#monitor` (B) and the register ABI with `send_done` and direct handoff
(A) in milestone 5; `#writable` (E) and kill-on-overrun in milestone 6; proxy
actors instead of a kernel meta layer (F) in milestone 8.

## Design review 2 changes

The second design review ("Stage design review 2: after milestone 8")
proposed changes G to M; the recommended ones were adopted and are being
built one pull request at a time, in this order:

| Step | Change | State |
|------|--------|-------|
| 1 | I: replies marked by the kernel, rights on every capability kind, attenuated boot capabilities | done |
| 2 | H part 1: kept reply capabilities break when their holder dies | done |
| 3 | G: kernel-memory quota per domain | done |
| 4 | J: `rt` executor, `ask`, named capabilities | done |
| 5 | H parts 2–3: domain teardown and actor reclamation | done |
| 6 | K: buffer capabilities for bulk data | done |

**Step 1 (change I).**

* `Delivery::kind` says how a message arrived: `REQUEST` (an actor
  capability), `REPLY` (a reply capability, including `#down`, `#writable`
  and `#after`), `NOTIFY` or `BROKEN`. The kernel sets it, so a capability
  minted with a pending ask's badge can no longer pass for the answer.
  Programs match answers with `d.is_reply(badge)`; the user demo checks
  that a forged `#now` arrives as a request.
* GRANT is the right to copy. A capability with GRANT is copied when sent
  and can be minted; one without GRANT can still be handed over, but it
  moves, and it cannot be minted. Reply and MMIO capabilities always move.
* Domain capabilities carry rights: SPAWN (`#actor`), MAP (every memory
  request) and BANK (`#grant`, `#kill`). A banker's `#exhausted` brings a
  BANK-only capability. DMA capabilities carry GRANT or nothing.
* The root actor gives every client a badged SEND-only capability
  (`boot.rs` `client`), and kernel services and devices with only what the
  client needs (`only`). The shell holds its own domain with SPAWN only, so
  it cannot map memory or raise its budget, and checks that it cannot mint a
  TCP connection's badge from its capability to the stack.

**Step 2 (change H, part 1).** A reply capability moved into a domain's
table with `keep` remembers the actor that kept it. When that actor dies
(fault, overrun, `#stop` or `#kill`), the kernel takes every such
capability out of the table and breaks it with `#broken(HolderDead)`, even
though the domain lives on. Before this, a driver that crashed with
requests in flight (blk keeps one continuation per read) left its callers
waiting forever. The user demo checks it with a second victim that keeps
the root actor's continuation and then faults.

**Step 3 (change G).** Each domain has a kernel-memory quota in bytes
(`abi::bank::DEFAULT_KMEM`, 1 MiB, or `#domain`'s data word 2), next to its
CPU and page budgets. A send pays for its envelope node and payload, and
`REPLY_NEW` for the node it reserves; every envelope records its payer and
gives the bytes back when it is dropped, whoever drops it. Over quota,
`send` fails with `Full` and the banker gets one `#exhausted(KMEM)` until
memory comes back. Replies never fail: their payload is taken even past
the quota, as is a `#writable` waiter, of which the kernel now keeps one
per sender and target; a second `#monitor` of the same actor by the same
watcher is refused with `#error(Full)`. Node and payload allocation on the
send path is fallible, so an exhausted heap is a `Full`, not a panic. The
root domain has no limit. Part 4 of `demo=banker` floods a suspended sink
with 2 KiB payloads from a domain with 64 KiB: 28 sends succeed, the rest
get `Full`, the banker hears once, and when the sink drains all 65,536
bytes come back.

**Step 4 (change J).** `rt::exec` is a per-actor executor with no heap:
up to N tasks of a fixed size, stored type-erased in slots. An actor hands
each delivery to `Executor::deliver` first. `ask(target, msg)` sends with
`REPLY_NEW` at once and returns a future that completes with the `Reply`
(only a delivery the kernel marks as a reply or `#broken` completes it);
`join` waits for two at once; `send_when_ready` sends and, on `Full`,
waits for the one-time `#writable`; `notified(bits)` waits for
notification bits (it has no user yet). The waker carries a pointer to the
task's own wait record, so futures need no globals. `rt::names` keeps
capabilities from `#grant(name0, name1)` messages under their names. The
shell runs every waiting command as a task and finds its capabilities by
name: its 12 badge fields and `crash_seen` bookkeeping are gone (55 uses of
a badge down to 0), and its code is 410 lines instead of 431. The banker
demo's producer is a 15-line task on `send_when_ready`.

**Step 5 (change H, parts 2 and 3).** Dead actors are freed and their
slots reused, so the 4,096-slot table bounds live actors, not actors per
boot. A dead actor is unpublished from its slot once no hart runs it and
handed to `kernel/src/reclaim.rs`, which frees it after every hart has
passed a quiescent state: the top of its scheduler loop, where it holds no
actor reference, or sleep in `wfi`. The slot remembers why its last actor
died, so a late `#monitor` still gets the real `#down` reason. `#kill` now
destroys a domain: its actors die, and every capability in its table is
dropped, kept continuations breaking with `#broken(DomainDestroyed)`. When
the last reference goes, its page table and frames go back through the
same reclaimer; a hart that sees a space retired switches to the kernel's
table at the top of its loop (and before sleeping), so a freed table is
never in a `satp`. A destroyed domain refuses `#actor` (`Dead`) and memory
requests, and a full actor table makes `#actor` fail with `Full` instead
of a panic. `demo=reclaim` creates 100,000 actors in rounds of 1,000 (at
most about 1,000 live at once) with heap and slots back where they were,
then destroys 20 domains and gets every frame back.

**Step 6 (change K).** The memory actor's `#alloc_buf(pages)` (with a
MAP domain capability) takes up to 1,024 frames from the domain's page
budget and answers `#buf(address, pages)` with a buffer capability
(`WRITE`). Every buffer has one address in the buffer region
(`abi::layout::BUF_BASE`), the same in every domain, so pointers into it
need no translation. A buffer is mapped into a domain while the domain
holds a capability to it, in its table or in a handler's receive window
(writable if one has `WRITE`), and `Delivery::cap_addr`/`cap_pages` tell a
receiver where it is. Sending one moves it: the sender's mapping goes, with
a remote TLB fence, before the message leaves, and the receiver's appears
at delivery. `#share(rights)` returns the buffer with a second capability
to the same frames (with at most its rights, `0` for read-only), for a
ring between two domains; `#free` drops a capability, and when the last
one goes the frames return to the frame allocator and the page budget.
The user demo's root actor fills a two-page buffer, sends it to a peer in
the other domain (and a kernel probe confirms it is no longer mapped at
home), gets it back with the peer's sum of every byte and a write of its
own, shares it read-only, and frees it; no buffer is left alive.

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

## Reclaiming unreferenced actors (direction 12)

An actor that nothing can reach any more ends by itself. Hardening step 5
already frees dead actors; this is the part that notices an actor is
unreachable. It is the one direction that adds kernel code (about 170
lines in `actor.rs`, `cap.rs` and `user.rs`).

**What counts.** Each actor has a reference count. It counts actor
capabilities with SEND (`cap::ActorCap` adds one when made or copied and
takes it back when dropped, wherever it is: a domain's table, a receive
window, an envelope in flight), reply capabilities (`ReplyCap`, from
`REPLY_NEW` until used or broken), and what the kernel keeps to message
an actor later (`actor::ActorRef`): a domain's banker, an interrupt
line's or the console's subscriber, a pending `#alarm` or `#after`, a
`#writable` waiter. A KILL-only capability cannot reach the actor and
does not count. Domain destruction drops a whole table, and with it its
counts. Actors the kernel starts itself (the root actor, demo actors) get
a reference that is never dropped, since the kernel may message them by
id.

**The notice.** When a user actor's count drops to zero, the kernel sets
a flag and wakes it. Once its mailbox is empty, so after everything sent
through the last capability, the actor gets `#unreferenced` (kind
`NOTIFY`), unless a reference has been made since. Like notification
bits it never allocates and is never `Full`. Since every reply, alarm
and timeout the actor could still be waiting for holds a reference, an
actor that gets the notice can never receive anything again.

**In `rt`.** `rt::entry!` (and the caretaker, proxy and name server
entries) ends the actor on `#unreferenced` with `rt::exit()`, which is
`done` with the `EXIT` flag: the kernel stops the actor as `#stop`
would, monitors get `#down(stopped)`, and the reclaimer frees it. An
actor that wants to clean up first writes its own entry, checks
`rt::unreferenced(d)` and calls `rt::exit()` when done. Cycles are not
collected: an actor that holds a capability to itself, or two that hold
each other's, live until stopped (supervisors and `#stop` cover them).

`demo=unref` checks the rules with workers in one domain and a second
domain the demo destroys, then spawns 100,000 workers one after another,
asks each once and drops it: actor slots, frames and kernel heap are the
same before and after, and 100,000 notices were raised. The ask round
trip in `demo=bench` costs the same as before within the noise of a
cloud container (two more atomic operations per ask).

## Networking (rudimentary)

The first step of direction 9 in the design document, after milestone 8.
No kernel code beyond finding the card: the driver, the stack and the echo
service are user actors, each in its own domain.

```
stage> ping
ping: echo request to 10.0.2.2
ping: reply from 10.0.2.2, seq 1, time 0.813 ms
stage> netstat
netstat: 92 frames in, 132 out; 0 pings answered; 2 udp datagrams
netstat: 1 tcp connection(s) accepted, 1 closed, 6 retransmission(s)
```

* **Driver** (`user/net`): built like the block driver. It `#alloc`s nine
  pages (both virtqueues, eight 2 KiB receive buffers and eight transmit
  buffers), learns their physical addresses with `#phys`, negotiates
  `VIRTIO_F_VERSION_1` and `VIRTIO_NET_F_MAC` (no offloads, no merged
  buffers), posts every receive buffer and binds its IRQ line to bit 0.
  Each received frame goes to the stack as `#frame` with the frame as
  payload; `#tx` with a payload sends one. A frame nobody has room for is
  dropped, as a card would.
* **Stack** (`user/tcpip`): one static address on QEMU's user network
  (10.0.2.15/24, gateway 10.0.2.2), no DHCP. ARP with an eight-entry cache
  and one packet held while an address resolves; IPv4 without options or
  fragments; ICMP echo both ways (`#ping` from the shell); UDP (`#bind`,
  `#sendto`, `#datagram`); and a minimal TCP: passive open only, MSS 1460,
  go-back-N retransmission on `#after` timeouts (200 ms, at most 8 tries,
  then RST), no congestion control, no TIME-WAIT, out-of-order segments
  dropped.
* **Connections are capabilities**: `#listen(port)` with a listener cap. When
  a handshake completes the stack mints a badged capability to itself and
  hands it to the listener in `#accepted(conn, ip, port)`. Whatever comes
  through it (`#write`, `#read`, `#close`) names the connection by its badge.
  The listener gets `#data`, `#sent(n)` (bytes the peer acknowledged) and
  `#closed`.
* **Flow control by credit**: each connection starts with 4 KiB of credit,
  which is the TCP window the stack offers. `#data` uses it up and
  `#read(n)` gives it back. The echo service returns credit only when the
  peer has acknowledged the echo, so the stack's 16 KiB send buffer never
  overflows however slowly the peer reads, and a slow client slows the peer
  down instead of losing data.
* **Testing**: `netloss <n>` in the shell makes the stack throw away every
  `n`th TCP data segment it sends. The `demo=net` test turns that on, then
  sends a line and 64 KiB through the forwarded port and checks that every
  byte comes back, sends a UDP datagram, pings the gateway from the shell
  and checks that the connection was closed from both ends.
* Not done: answering pings from the host (QEMU's user network does not
  pass them in; the stack answers echo requests, but only the gateway could
  send one), active open (`connect`), IP fragments and options,
  retransmission backoff, DHCP, and charging the stack's buffers to its
  clients' bankers.

## Scaling the network (direction 9b)

The design document "Stage web server for thousands of connections"
(adopted 2026-12-10) takes the network from 8 connections to 2,000 active
and 10,000 idle ones under QEMU: a sharded stack with one shard per hart,
shared-memory socket rings on buffer capabilities, and an HTTP server on
port 80 next to `echod` on port 7. It is built in six steps:

| Step | What | State |
|------|------|-------|
| 1 | Host load generator (`cargo xtask load`) and a baseline test | done |
| 2 | Stack internals on one shard: hash table, SYN cookies, timer wheel, RTO estimation, fast retransmit | done |
| 3 | Socket rings and `httpd`: 2,000 active connections | done |
| 4 | Shards, flow steering, push endpoint: 10,000 idle connections, 2.5x at `-smp 4` | part 1 (shards) done |
| 5 | Faults under load: supervision, revocation, reclamation | |
| 6 | Raw-frame load generator and zero-copy files | |

**Step 1.** `cargo xtask load` opens many connections at once through the
forwarded port, with one `epoll` loop on the host, and runs request/answer
exchanges on each: echo (`--size B`, every connection and exchange with
different bytes) or HTTP (`--http PATH`). By default every connection
finishes its first exchange before any goes on, so they are all open at the
same moment; a connection with no progress for 10 s fails, with the reason.
It raises its open-file limit (QEMU inherits it), because every forwarded
connection is a socket in both. Through slirp a host `connect` succeeds
before the guest has seen anything, so a connection counts only once its
first answer has arrived.

```sh
cargo xtask run --release --args demo=net      # in one terminal
cargo xtask load --conns 8 --requests 100      # in another
```

Step 1's test recorded the limit as it stood: of 9 connections opened at
once, 8 were answered and the 9th never was (`CONNS = 8`). Measured before
the work started (release, `-smp 4`): a 64-byte round trip took about
0.6 ms, one connection echoed about 3.4 MiB/s, and 288 connections a second
could be opened, used and closed one after another.

slirp listens on the forwarded port with a backlog of 1. A burst of
connects overflows the host's accept queue, and the host's SYN-ACK backoff
(1 s, 2 s, 4 s) then makes connections look stuck, so the load generator
keeps at most 2 connections waiting for their first answer (`--parallel`).

**Step 2.** The stack's TCP moved to `user/tcpip/src/tcp.rs`:

* **Lookup** through an open-addressing hash table (32,768 slots, keyed
  hash, backward-shift deletion) over 16,384 connection records of 136
  bytes with no buffers inside. Records, the hash table and the chunk pool
  are zero-initialised statics, so they cost the program file nothing.
* **SYN cookies.** A SYN gets a SYN-ACK whose sequence number holds a
  5-bit 64-second counter, the peer's MSS (2 bits) and a 25-bit keyed hash;
  nothing is kept. The handshake's ACK makes the connection if the cookie
  checks out and the listener has credit; otherwise it is ignored and the
  peer's next segment tries again.
* **Send and receive queues** in 2 KiB chunks from a pool of 8,192, linked
  per connection; small writes are packed into the last chunk. At most
  16 KiB may wait to be sent or acknowledged per connection, as before.
* **Timer wheel**: 256 slots of 10 ms and 64 of 2.56 s, links inside the
  records, driven by one `#alarm` notification bit that is armed only
  while the wheel holds something. Retransmission and TIME-WAIT (2 s, only
  when we closed first) are entries in it; the kernel holds one timer for
  the stack however many connections are busy. (The design has a separate
  24-byte TIME-WAIT table; a record in `TimeWait` is simpler and the
  numbers are small.)
* **Retransmission** from measured round trips (RFC 6298 with Karn's
  rule; initial and minimum 1 s, doubled per timeout, RST after 8),
  fast retransmit after three duplicate ACKs, and a Reno-style congestion
  window (initial 10 segments, halved on loss, one segment after a
  timeout). Still go-back-N after a timeout, no SACK, no persist timer.
* **Listener credit** (design review 2, change L): `#listen(port, credit)`
  grants that many messages; `#accepted`, `#data` and `#sent` use one each
  and `#credit(port, n)` returns them. Data that arrives while the listener
  has none is acknowledged and kept in the connection's receive queue (it
  is inside the window we offered) and delivered in order when credit
  returns, followed by any `#closed`. `echod` listens with 512 and gives
  credit back 32 at a time. Event messages now carry the connection's
  badge, so a reused connection number cannot be mistaken for its earlier
  owner, and the badge carries a generation for the same reason.
* **Driver to stack**: 256 descriptors per queue and 256 buffers each way;
  interrupts off while frames keep coming (`#poll` to itself, 64 frames per
  handler run, like NAPI); frame credit (`#attach(256)`, `#fcredit(n)`
  from the stack every 32 frames). Without credit, frames stay in the
  device's queue and QEMU holds the rest back instead of dropping them.
  The stack sends with `WANT_WRITABLE` and keeps up to 128 frames in a
  backlog while the driver's mailbox is full.
* The stack and `echod` run with 4 MiB of kernel memory each instead of
  1 MiB, for the messages with payloads they keep queued at each other.
* **Bounded work per handler run.** A handler run of the stack sends at
  most 96 frames and messages; due timers and deliveries that waited for
  credit beyond that are left for a `#more` it sends itself. Without this,
  a thousand retransmission timers falling due together kept one run
  sending until the kernel killed the stack for overrunning its slice.

Without the two kinds of credit, a burst of a thousand connections filled
the stack's and `echod`'s mailboxes, frames and writes were lost, and
connections stalled behind peer retransmission backoff. With them, the
test `demo=net load=echo` opens 1,000 connections at once, each echoes 10
exchanges of 64 bytes (about 4,000 to 5,000 exchanges a second at `-smp 1`
and `-smp 4`, with no retransmission), then 8 connections echo 20
exchanges of 4 KiB; the shell's `netstat` then shows no connection open
and no send chunk in use. By hand, 3,000 connections at once complete too.

**Step 3.** A web server on a socket ring.

* **`sockring`** (a crate next to `lockfree`, used by the stack and the
  server, tested on the host with `cargo test-host` and under loom): one
  buffer capability of 993 pages holds a header, a submission queue and a
  completion queue of 2,048 entries of 32 bytes, and receive and transmit
  arenas of 960 chunks of 2 KiB. The server submits `WRITE` (a transmit
  chunk), `CONSUMED` (a piece of a receive chunk is dealt with) and
  `CLOSE`; the stack completes `ACCEPTED`, `DATA` (a piece of a receive
  chunk), `SENT` (bytes acknowledged) and `CLOSED`. A consumer that finds
  its queue empty arms it; a producer that finds it armed disarms it and
  sends one `#ring` message, so each direction has at most one wake-up in
  flight however busy it is. The loom model checks that no entry is left
  behind while its consumer sleeps and that wake-ups never pile up. (loom
  0.7 lets a swap read a value from before a plain store of the same
  thread, so arming is a swap.) Two more flags let either side wait for
  the other to make room.
* **The stack's end** (`user/tcpip/src/tcp/rings.rs`): `#attach_ring(port)`
  with the shared buffer and the server's capability; the answer carries
  a badged capability the server wakes the stack through. A ring replaces
  listener credit and messages for its port; a full completion queue makes
  events wait exactly as missing credit does, and `CLOSED` events have a
  list of their own so none is lost. Small pieces of several connections
  share a receive chunk, each counted until it is consumed; consuming a
  piece opens its connection's window again. Every entry the server wrote
  is copied out once and checked against the arenas and the ring's own
  connections. A handshake is taken only while 64 receive chunks are free.
* **`httpd`** (`user/httpd`): one worker, a 24-byte record per connection
  (reading, sending, closing), `GET` and `HEAD`, HTTP/1.0 and 1.1,
  keep-alive, 400/404/405/431/505, `/stats`, and files from the disk's
  `www/` directory (the kernel build puts the repository's `www/` there)
  read into a file-cache buffer at start. Requests are parsed in place; one
  split over pieces is put together in one of 128 scratch buffers of 4 KiB.
  A response goes out in transmit chunks while its connection has under
  16 KiB unacknowledged, and resumes on `SENT`.
* The root actor starts `httpd` after `echod`; host port `STAGE_NET_PORT
  + 1` (5556 by default) is forwarded to port 80. The memory actor answers
  `#stats` (kernel heap, frames, buffers) and the shell has `mem`;
  `netstat` shows the rings.
* The minimum retransmission timeout is now 1 s (RFC 6298) instead of
  200 ms: with 2,000 connections a round trip grows from about a
  millisecond to a few hundred within one exchange, faster than the
  estimate follows, and a 200 ms floor made a spurious retransmission per
  connection.

The test `demo=net load=http` opens 2,000 connections at once, each sends
20 keep-alive requests for the index page, and every body is checked
(about 4,500 to 5,000 requests a second at `-smp 1` and at `-smp 4`, no
retransmissions, no waits for room); then 8 connections fetch a 20 KB
file. Afterwards `netstat` shows no connection open and no receive chunk
in use, and the kernel heap outside the envelope pools (which keep their
nodes for reuse) is where it was before the load.

```sh
cargo xtask run --release --args demo=net               # in one terminal
curl http://127.0.0.1:5556/stats                         # in another
cargo xtask load --port 5556 --http / --conns 2000 --requests 20
```

**Step 4, part 1.** One stack shard per hart.

* **Shards.** Root learns the number of harts from `#boot` and loads that
  many `tcpip` programs (at most 4), each in its own domain with its own
  tables, and one `httpd` worker per shard on a ring of its own. The driver
  steers a TCP segment for port 80 to shard `hash(source address, source
  port) mod shards` with a keyed hash, sends ARP to every shard and
  everything else (ICMP, UDP, port 7) to shard 0, which also answers the
  shell's `ping`. The shell gets a capability to every shard (`net`,
  `net1`..`net3`); `netstat` sums them and `netloss` goes to all.
* **Delayed ACK** (RFC 1122): data is acknowledged by the next segment
  we send, or after 100 ms; a second unacknowledged segment, a FIN or a
  connection not yet established is acknowledged at once. A keep-alive
  request then costs two frames instead of three. (Each queued delayed
  ACK records the `rcv_nxt` it acknowledges; without that, an entry whose
  ACK had already gone out with a segment fired early for the
  connection's next request, and half of all requests got a pure ACK.)
* **Frame rings.** Frames go between the driver and each shard through a
  shared-memory ring with the socket rings' layout (`sockring::frame`):
  received frames as `FRAME` completions in receive chunks, which come
  back as `FREE`, and frames to send as `TX` submissions in transmit
  chunks. Root allocates each ring in the shard's domain and gives each
  side a capability. As with the socket rings, a side sends a wake-up only
  when the other found its queue empty and armed it, so under load the
  driver and the shards exchange no messages. The driver stops taking
  submissions while its transmit queue (1,024 frames, behind 256 transmit
  buffers) is full, and stops passing frames to a shard with no free
  receive chunk; QEMU then holds further frames back. A consumer that
  copies a chunk takes the entry only afterwards (`Consumer::peek`, then
  `advance`): otherwise the producer may reuse the chunk mid-copy.
* **Home harts.** `#domain` data word 4 is a home hart + 1 (0 for none).
  An actor of a domain with a home hart is queued on that hart's pinned
  queue, which no other hart steals from, and a wake-up from another hart
  sends an IPI if the home hart is idle; the scheduler alternates between
  the pinned queue and the run queue. Root gives shard `k` and its
  `httpd` worker home hart `k` (with more than one hart); the driver has
  none and runs wherever there is room. Before this, a shard woken by the
  driver waited in the driver's hart's LIFO slot, which cannot be stolen,
  while other harts slept.
* The driver keeps its free transmit buffers in a stack (it scanned all
  256 flags twice for every frame), and yields after 64 received frames
  or 128 ring entries, so the shards are woken sooner.
* The network domains (driver, shards, `httpd`) get a 100 ms handler
  slice (`#domain` word 3), and QEMU 256 MiB of memory.

**Raw frames.** `cargo xtask run --raw` puts the network card on a
`-netdev stream` Unix socket instead of slirp, and `cargo xtask rawload`
(`xtask/src/raw.rs`, step 6's generator, moved ahead) plays the rest of
the network: it answers ARP and runs thousands of minimal TCP clients,
each from an address of its own, sending keep-alive `GET`s and checking
every answer. The test `demo=net load=raw` runs 2,000 connections with 20
requests each; its `-smp 4` run reports the speed-up over the `-smp 1`
run. (QEMU 8.2 crashes if a stream socket closes while it holds frames
for it, so the generator reads until the guest is quiet and keeps the
socket open.)

```sh
cargo xtask run --release --raw --args demo=net        # in one terminal
cargo xtask rawload --conns 2000 --requests 160         # in another
```

| 2,000 connections, release build | `-smp 1` | `-smp 4` |
|---|---|---|
| through slirp (`load=http`) | about 16,000/s | about 16,000/s |
| raw frames (`load=raw`) | 28,000 to 58,000/s | 64,000 to 110,000/s |

Through slirp, QEMU's main thread (slirp and the device emulation) is the
limit at both hart counts. With raw frames, 4 harts give 1.9 to 2.4 times
the requests of one, short of the design's 2.5x. The range is wide
because the 4-core container these were measured on varied by 40% over a
day, and a pair of runs of the same build by up to 0.5x in the ratio. At
`-smp 4` QEMU needs six busy host threads (four harts, its main thread
for the device, and the generator) on four cores, the harts are still
about 45% idle, and every frame passes through the one driver actor. An
earlier version of this step had 1 to 3 s stalls: the driver dropped
frames when its transmit queue overflowed. The 2.5x is to be checked on a
host with 8 or more cores.

**Server push and idle connections.** `GET /events` answers `200` with
`Content-Type: text/event-stream` and keeps the connection open with
nothing more to do. The shell's `push <text>` sends `#push(text)` to every
`httpd` worker; a worker writes `data: text` once into one transmit chunk
and submits `WRITE_SHARED` (a new socket-ring operation) for each
subscriber, in batches as the submission queue has room. The stack copies
the chunk once per run of `WRITE_SHARED` entries into a pool chunk shared
by every subscriber's send queue (a queue may start with one shared chunk,
which counts its holders); a connection that already has bytes queued gets
a copy instead. So 10,000 subscribers cost one pool chunk per push, not
10,000. A subscriber that has 16 KiB unacknowledged misses the event.
`/stats` counts subscribers, pushes, events written and dropped.

The test `demo=net load=raw-events` opens 10,000 raw-frame connections to
`/events`, holds them for 60 s, types `push hello-from-stage` into the
shell and checks that every connection gets the event, then closes them
all: the push reached all 10,000 in 0.17 s at `-smp 1` and 0.08 s at
`-smp 4`. By hand: `cargo xtask rawload --conns 10000 --events 60`, then
type `push hello` in the guest.

**Step 5: faults under load.** Root supervises the network the way it
supervises the disk: a second supervisor holds the driver (`net`) and
the four `httpd` workers (`web`, `web1` to `web3`), one-for-one, 3
restarts in 10 s. The stack shards are not restarted; they hold the
connections.

- A worker that dies takes only its own connections with it. Before root
  starts a new worker it asks that worker's shard for `#ring_detach(80)`:
  the shard resets every connection on that ring, gives back the chunks
  and the shared prefixes, and clears the listener. The new worker
  attaches a fresh ring. The other shards and their workers never notice.
- A driver that dies loses no connection. Root starts a fresh driver
  domain, maps the card again, attaches new frame rings to the same shards
  (`#fring_attach` replaces the old ring), and the virtio queues start
  over. Frames in flight are lost and TCP sends them again. Root picks the
  steering key once and hands it to each driver, so every connection still
  reaches the shard that owns it.
- The shell's `crash net|web|web1..web3` asks root to make that service
  fault (`#crash`), and `push` looks a restarted worker up by name.

The test `demo=net load=raw-crash` runs three phases on one raw-frame
connection to the guest: 2,000 connections with 20 requests each, typing
`crash web` after 10,000 answers; then 500 new connections; then 2,000
more, typing `crash net` after 10,000 answers. The checks: in phase 1
the only failures are resets by the guest (about a quarter at `-smp 4`,
all of them at `-smp 1`, where one worker serves everything), phases 2
and 3 have no failures at all, and no connection, receive chunk or send
chunk is left over at the end. At `-smp 4`, `crash web` reset 475 of
2,000 connections and `crash net` none; the driver restart shows as a
1 s retransmission in the latency tail.

**Step 6: zero-copy files.** Each `httpd` worker shares its file cache
read-only with its shard (`#cache` through the ring's wake capability).
A body of 4 KiB or more then goes as one `WRITE_REF` submission (socket
ring op 5: offset and length in the cache) after the header's `WRITE`.
The shard puts the reference at the end of the connection's send queue
and reads the cache whenever it builds a segment, the first time or on a
retransmission, so the body is never copied into the transmit arena or
the stack's pool. Nothing may follow a reference until it is
acknowledged; the worker waits for `SENT` before it takes the next
request on that connection. `netstat` counts writes by reference and the
bytes copied out of transmit chunks.

The disk gets a generated 1 MiB `www/large.txt` (kernel/build.rs). The
test `demo=net load=raw-large` has 500 raw-frame connections fetch it and
checks every byte, then 100 more while the stack drops every 200th data
segment it sends. It checks for 600 writes by reference (600 MiB), only
78,000 bytes (the headers) copied from transmit chunks, and some
retransmissions. 500 MiB took 7 to 8 s at `-smp 1` (61 to 72 MiB/s) and
4 to 5 s at `-smp 4` (106 to 131 MiB/s). With bodies copied through
transmit chunks as before, it took 10.9 s (46 MiB/s) and 5.8 to 6 s (83
to 86 MiB/s).

## Writable storage (direction 13)

The shell can write files, and they survive a reboot:

```
stage> write notes.txt hello from Stage
write: notes.txt now has 17 byte(s)
stage> cat notes.txt
hello from Stage
cat: 17 byte(s)
stage> cp www/large.txt big
cp: copying 1048576 byte(s) from www/large.txt to big
cp: 1048576 byte(s) to big in 0.339 s
stage> sum big
sum: big e27b595015df97d1 1048576 byte(s)
stage> rm big
rm: removed big
stage> ls
  ...
8 file(s), 15295 KiB free
```

* **Disk format** (`abi::disk`, shared by the file system and the kernel
  build, which formats the 16 MiB image): a superblock, two directory slots
  of 4 KiB (up to 127 files each), then data. Each file is one contiguous
  run of sectors. Nothing live is ever overwritten: new data goes to free
  sectors, and a change becomes visible when a new directory is written to
  the slot that is *not* current, with the next sequence number and a
  checksum. Mounting takes the valid slot with the higher sequence number,
  so a crash at any point leaves the old or the new directory, and the
  files it names, intact. The design document proposed a log-structured
  file system; this copy-on-write layout has the same never-overwrite
  property and needs no cleaner, at the price of fragmentation (a file
  needs one free run as long as itself).
* **Block driver**: `#write(sector)` with up to 2 KiB of data as payload,
  and `#flush` (`VIRTIO_BLK_F_FLUSH`, when the device offers it). Eight
  requests can be in flight (was four).
* **File system protocol**: reading is unchanged (`#open`, `#read`,
  `#list`), so `run`, the SSH server and the web server did not change; an
  index from `#open` names one version of a file, and reads with it fail
  with `Dead` once that file is replaced or removed. `#list` also answers
  the free bytes. `#create(name)` answers `#writer(room)` with a *handle*
  capability for a new version of the file, which reserves the largest
  free run. Through the handle: `#write` (up to 2 KiB, wait for `#ok`
  before the next), `#commit` (write the rest, flush, write the directory,
  flush; the name now means the new version) or `#abort`. `#remove(name)`
  deletes. Commits and removes run one at a time, in order; four files can
  be written at once, and a writer idle for 30 s can lose its place.
* **Write rights are a capability**: only a file system capability whose
  badge has `abi::fs::WRITE` may `#create` or `#remove`. Root gives one to
  the console shell (through its caretaker, so `revoke` takes writing away
  too) and to the SSH server's admin profile (`fsw`). The SSH user profile,
  telnet's guest profile, the web server and the session shells in
  `demo=sessions` keep read-only capabilities, and `write` there answers
  "not permitted". A handle already handed out is not behind the
  caretaker: revoking does not stop a write in progress.
* **Shell**: `write <file> <text>`, `cat <file>` (the first 16 KiB), `cp
  <from> <to>`, `sum <file>` (FNV-1a, to compare copies), `rm <file>`.
* **Disks in xtask**: tests boot with the build's image and `snapshot=on`
  (QEMU throws the writes away), so every test starts from the same disk;
  so does `cargo run`. `cargo xtask run` and `cargo xtask gdb` use
  `target/disk-rw.img`, a copy that keeps what the guest writes; it is made
  afresh when the build's image has different contents. The test
  `demo=shell disk=keep` boots three times on one copy and kills QEMU
  during the second boot's copy (see the numbers above).
* Not done: compaction (free space can fragment), files larger than the
  largest free run, directories (names may contain `/`, as `www/` does),
  appending to a file in place, more than one disk.

## Disk and file system (milestone 7)

The shell can list the disk and start a program from it:

```
stage> ls
  hello 13512
  readme 66
2 file(s)
stage> run hello
hello: I was loaded from the disk image. The first primes: 2 3 5 7 11 13 17 19 23 29
run: the program exited with code 0
stage> run primes 25
2 3 5 7 11 13 17 19 23 29
31 37 41 43 47 53 59 61 67 71
73 79 83 89 97
run: the program exited with code 0
```

* **Arguments**: `run NAME ARGS` passes ARGS (up to 112 bytes) to the
  program as `#start`'s payload, with the timebase in data[0]
  (`protocols::program::Started`).
* **`primes N`** prints the first N primes. It works in rounds of 5 ms
  and waits for the console's `#flush` between rounds, so no handler gets
  near the 20 ms slice however large N is (200,000 primes run at the
  default slice; a debug build runs 100,000 under `slice=8`).
* **Disk image**: the kernel build writes `target/disk.img`, a `STAGEARC`
  archive (the initial archive's format) with every file on a 512-byte
  sector (since direction 13, the writable format below). `cargo xtask`
  and `cargo run` attach it read-only (now writable) as a modern
  (virtio 1.0) virtio-mmio block device. The kernel finds the device by
  probing the virtio-mmio slots for device ID 2 and spawns an IRQ line actor
  for its interrupt.
* **DMA**: a new `Dma` capability lets its holder ask the memory actor for
  `#phys(va)`, the physical address behind a page of a domain. Only the root
  actor gets it and it hands it to the block driver alone: QEMU's virt
  machine has no IOMMU, so a DMA-capable driver can reach any memory.
* **Block driver** (`user/blk`, its own domain): `#alloc`s three pages
  (queue, request headers, data buffers), learns their physical addresses
  with `#phys`, negotiates `VIRTIO_F_VERSION_1`, sets up queue 0 and binds its
  IRQ line to notification bit 0. `#read(sector, count)` keeps the caller's
  continuation, notes descriptor chain to request, notifies the device and
  returns. On `#notify` it walks the used ring and answers each continuation
  with `#done(status, sector)` and up to 2 KiB of data as payload, then
  `#ack`s the line. Four requests can be in flight.
* **File system** (`user/fs`, its own domain): reads the archive directory
  at start; `#open(name)` answers `#file(index, size)`, `#list` a listing.
  `#read(index, offset)` is turned into a block read and the caller's
  continuation is passed along, so the driver answers the caller directly:
  the file system keeps no state per read.
* **Running a program**: the shell sends the root actor `#run` with the
  name. The root actor reads the file 2 KiB at a time into a buffer in its
  own domain, loads the ELF into a fresh domain with the same code that boots
  the console and shell, and sends the program `#start` with the console
  driver and, as its continuation, the shell's. The program answers the
  shell itself with `#exited(code)`, or the shell gets `#broken` if it dies.
* Fixes found on the way: a page fault on a page another hart has just
  mapped (a buffer `#alloc`ed into a running domain) is retried after
  flushing that address; PLIC enable bits are kept in a shadow word, so line
  actors on different harts no longer lose each other's updates; and after
  enabling a source the kernel rewrites the PLIC threshold, because QEMU's
  PLIC does not notice an enable change and a device that finished before
  its driver subscribed would never interrupt. The shell now queues typed-
  ahead input until the running command finishes and sends its output as one
  `#write` per handler, waiting for `#writable` if the console is full.
* Not done: writing to the disk (done in direction 13, below), `#share`d
  buffers (data is copied through payloads), and more than one disk.

## Banker, overrun and flow control (milestone 6)

* **Exact CPU charging**: each user handler is charged the `time` CSR
  difference between its start and its end. Syscalls and the interrupts
  taken while it ran are included, so finishing just before a tick avoids
  nothing.
* **Overrun**: a handler has a slice, 20 ms by default
  (`abi::bank::SLICE_MS`). The boot argument `slice=N` changes the default
  for every domain, and `#domain` sets one domain's slice in data word 3
  (0 means the default; clamped to 1–1000 ms). While a handler runs, the
  hart's timer is programmed for whichever comes first, the next timer
  queue entry or the end of the slice, so the timer interrupt arrives on
  time even in U-mode; usually the kernel tick is due first and arms the
  slice when it fires, so starting a handler rarely costs an SBI call.
  Past the deadline the handler is ended and the actor killed. Monitors get
  `#down(overrun)`, the banker gets `#fault(overrun, actor, ran_us)` with
  how long it ran, and reply capabilities the actor held break. An endless
  loop costs its hart its slice and a fraction of a millisecond more
  (20.1 ms measured).
* **Choosing a slice**: the slice bounds how long one stuck handler holds a
  hart, and so how late everything queued behind it on that hart can be.
  Shorten it for a domain sharing harts with latency-sensitive actors;
  lengthen it for one that does long computations in one handler, or when
  the hart itself is slow or stolen from (QEMU under load stretched
  handlers to 40 ms). `cargo xtask test` boots with `slice=100` for that
  reason; `demo=banker` sets 20 ms and 60 ms on its spinners' domains
  explicitly and checks both end on time.
* **Budgets and the banker**: a domain can have a CPU budget, a page
  budget (charged by the memory actor's `#alloc`) and a banker actor,
  through spawn `#domain(cpu_ms, pages)` with the banker cap. When the CPU
  budget runs out, the domain is suspended: the scheduler parks its actors
  (they stay `Queued`, so no sender requeues them). The banker gets
  `#exhausted(kind, used)` with the domain cap and answers through the
  spawn actor with `#grant(ms)`, which resumes the parked actors, or
  `#kill`, which kills every actor in the domain with `#down(killed)`.
  Faults go to the banker as `#fault(kind, actor, addr)`. The banker in the
  demo is a user actor, so policy lives in user space.
* **`#writable`** (review E): a send with `WANT_WRITABLE` that fails with
  `Full` registers a one-time waiter on the target, with a reserved
  envelope. When the target's mailbox drops to half its bound, the waiter
  gets `#writable(slot)`. `rt::send_or_wait` sets the flag. Spawn
  `#actor(entry, state, bound)` gives an actor a smaller mailbox bound.
* Not done: charging envelopes in flight and cap-table growth to the
  sender's domain (only CPU and pages are budgeted), `#suspend` from the
  banker, and resumable preemption.

## Round trips and direct handoff (milestone 5d)

`demo=bench` measures an ask round trip between user actors: the client
sends `#ping` with `REPLY_NEW` in a `send_done`, and the server answers with
`send_done` on the reply capability. That is two user handlers, two
syscalls and two deliveries per round trip. On QEMU (TCG) the results are
about 6–9 µs within one domain and 18–27 µs across two, and about 5–6 µs
more through a caretaker (direction 10) in the server's domain. For comparison,
kernel actors in `pingpong` take about 2–4 µs.

The design review asked for direct handoff on `send_done` only if a
benchmark justified it. A handoff variant ran the actor woken by the tail
send straight away, skipping the scheduler loop, the interrupt window and
the queue. Across five runs each at `-smp 1` and `-smp 4` it was within
the noise of the normal path, because the LIFO slot already runs the woken
actor next on the same hart. So `send_done` stays send-then-done, and there
is no separate handoff path.

The cross-domain gap comes from switching `satp`. QEMU flushes its software
TLB whenever `satp` changes, even with ASIDs, so the gap should be smaller
on hardware. Switching between actors of one domain no longer touches
`satp` or the global ASID lock: `AddressSpace::activate` returns early when
the hart already runs that table with a current ASID.

## Booting a user-mode system (milestone 5c)

* **Payloads**: `send` with `t2`/`t3` copies up to 2 KiB into the envelope;
  the receiver finds it at `PAYLOAD_OFFSET` in its receive page
  (`Delivery::payload`).
* **The spawn actor**: `#domain` (replies with a domain capability),
  `#actor(entry, state)` with a domain cap (replies with an actor cap with
  SEND, GRANT and KILL), `#stop` (needs KILL), and `#monitor`: the
  continuation gets `#down(stopped|faulted)` when the actor dies, at once if
  it already has.
* **The memory actor**: `#alloc(va, pages, prot)`, `#load(va)` + payload,
  `#map_mmio(va)` with a domain cap and an MMIO region cap, and `#sync`.
* **Boot** (`demo=shell`): the kernel loads the root actor's flat image, maps
  the initial archive read-only at `ARCHIVE_BASE`, gives the root actor
  capabilities to the timer, spawn and memory actors, the UART's IRQ line
  and register range, and sends `#boot`. The root actor's ELF loader
  (`user/root/src/boot.rs`) creates a domain per program, `#alloc`s and
  `#load`s its segments, and spawns it; then it maps the UART into the
  console driver's domain and wires driver and shell together. The kernel
  console actor is not started in this mode.
* **The shell** reads `#byte`s from the user-mode console driver and writes
  through it. `spin` starts a helper that never returns; the kernel ends it after its slice and the shell keeps answering. `crash` spawns a helper in the shell's domain, monitors it and
  asks it to fault: the shell gets `#broken(HolderDead)` and
  `#down(faulted)` and keeps running.

## Paging (milestone 5a)

* `boot.S` builds `BOOT_PT` before any Rust runs: an identity map of
  0x8000_0000 (for the jump), a direct map of physical 0..4 GiB at
  `0xFFFF_FFC0_0000_0000`, and the kernel image at `0xFFFF_FFFF_8000_0000`,
  all as 1 GiB pages. It turns on Sv39 and jumps to the high half; secondary
  harts do the same from their physical entry point.
* Each domain's root table copies the upper half of `BOOT_PT`, so the kernel is
  mapped everywhere and the identity entry never is. User pages are 4 KiB.
* The ASID width is probed at boot (16 bits on QEMU). ASIDs are assigned
  lazily per generation; when they run out the generation is bumped and each
  hart flushes its TLB once on its next switch. With 0 bits, every switch
  flushes. Unmaps are fenced on all harts with SBI `remote_sfence_vma_asid`.

## Interrupts and the timer (milestone 4)

* Until user mode, actors are S-mode closures that run with interrupts off.
  The scheduler opens a one-instruction interrupt window between actors and
  sleeps in `wfi`, so a trap never lands inside a handler or a kernel lock.
* External interrupts go to the boot hart. The trap handler claims the source,
  completes it, disables it and sets the subscriber's notification bit. The
  driver sends `#ack` to the IRQ line actor once the device is serviced.
* Each hart has its own timer queue (a binary heap, not a hashed wheel) with a
  10 ms kernel tick. `#alarm(ticks, bit)` sets a notification bit;
  `#after(ticks, tag, d0, d1)` reserves its envelope and mailbox node when it is
  requested and is pushed with `Mailbox::push_reserved` when it fires. For
  kernel actors the envelope's continuation names who gets the alarm or timeout.
* The console actor reads the UART in rounds of 64 bytes. While its own
  mailbox or a subscriber's is a quarter full, it stops reading and retries on a
  1 ms alarm, so the UART FIFO and QEMU hold input back instead of dropping it.
  Milestone 6 replaces the retry with `#writable`. At start it also reads any
  input that arrived before its receive interrupt was enabled: QEMU raises no
  interrupt for it.
* The kernel heap counts allocations made inside the trap handler. The count is
  zero in every demo.

## How the multi-hart core works

* `send` enqueues an envelope on the target's bounded mailbox and never runs
  the receiver. Only the sender that moves the actor `Idle -> Queued` puts it
  on a run queue, so an actor is on at most one queue.
* A hart runs an actor only after winning `Queued -> Running`, so an actor
  never runs on two harts at once. After a batch of up to 16 messages it sets
  `Idle` and re-checks the mailbox, which catches a sender that saw `Running`.
* A newly woken actor goes into the sending hart's LIFO slot, pushing any
  previous occupant to the back of the FIFO ring. An actor that used up its
  batch also goes to the back.
* The hart sends an IPI to one idle hart only when its ring holds work (the
  LIFO slot is not stealable), so a ping-pong pair stays on one hart while
  fan-out work spreads.
* Idle harts set a flag, re-check their own queues and try to steal, then
  `wfi`. A SeqCst fence on both sides guarantees that either the sender sees
  the flag or the idle hart sees the work.
* The same fence pattern sits between "push work" and "try Idle -> Queued" in
  `send`/`notify`, and between "store Idle" and "re-check for work" in
  `run_actor`. The loom model in `lockfree/src/protocol_model.rs` checks that
  no message or bit is left on an unqueued actor. (Loom treats SeqCst loads
  and stores as acquire/release, so it finds a lost wakeup without the fences.)

## Simplifications so far (to be lifted by later milestones)

* Kernel actors are closures in S-mode, addressed by `ActorId`; only user
  actors go through capabilities.
* The root actor's flat image is one RWX region; programs it loads get
  per-segment permissions. The loader fills segments with `#load` payloads
  rather than shared buffer capabilities, and disk data reaches its reader
  as message payloads copied out of the driver's DMA buffers.
* The kernel keeps the page table of the last user handler loaded, and
  domains are never destroyed.
* `send_done` is `send` followed by `done` (see the 5d benchmark).
* The kernel and direct map use 1 GiB pages from the boot table, so the per-hart
  kernel stacks have no guard pages yet.
* Kernel actors take interrupts only between actors (see above); user
  handlers take them directly.
* The console and IRQ line actors use device registers directly from S-mode;
  `#map_mmio` and user-mode drivers arrive in milestone 5.
* SBI calls are a small hand-written module rather than the `sbi-rt` crate, and
  CSRs are accessed with inline assembly rather than the `riscv` crate.

## Remote shells (SSH design)

The plan is in the design document "Stage SSH server design": a telnet
server first, then SSH, each session a shell of its own in a domain of
its own with only the capabilities its login profile allows. All of it
comes in one PR, one commit per step.

Step 1, session shells:

* **Child domains.** The spawn actor's `#domain` takes a parent domain
  (with SPAWN) in caps[1]. Destroying a domain destroys the domains
  created under it first, depth first, so a server that dies takes its
  sessions with it, and a program run from a session dies with the session.
* **The shell as a session shell.** The same program, started again in a
  new domain with fewer names. A command whose capability it lacks answers
  "not permitted"; missing hardware still says "no disk" or "no network".
  A terminal sends typed text as `#bytes` with a payload. `run` passes the
  shell's `tty` (a session's terminal, with GRANT) and its own domain, so
  the program writes to the session and lives under it. `mem` shows the
  memory actor's `#stats`.
* **Root badges.** The console shell's root capability has badge 4; badge 6
  (admin session) and 7 (user session) are new. `#revoke` and `#crash`
  answer "not permitted" except to badges 4 and 6.
* **demo=sessions.** The root actor plays the server: it makes two user
  sessions under a server domain, types into them through `#bytes`, and
  checks what their terminals receive.

Lesson: a capability with GRANT is copied when sent, so the sender still
holds one. Root drops its copies of a session's domain and terminal after
wiring the shell, or the session's domain is never freed.

Step 2, stack routes and statistics-only clients (on main after PR 17):

* **`#route`.** Through a connection capability, with caps [holder]: shard
  0 sends that connection's `#data`, `#sent` and `#closed` to the holder
  instead of the listener, with 32 messages of credit of its own that the
  holder gives back with `#credit(0, n)` through the connection
  capability. A session's bytes then go straight to its connection actor,
  and one session cannot use up the listener's credit. Up to 255 routes
  at once; the holder is dropped when the connection is freed. The record
  stays 136 bytes (the route index uses padding). `#routestats` and the
  shell's `netstat` count them.
* **`STATS_BADGE`.** A client capability with badge bit 61 may only
  `#ping` and ask for statistics; anything else answers `BadCap`. Remote
  sessions will get the stack this way. UDP listeners go from 4 to 8.
* **The check.** `echod` routes each new connection to a capability of
  itself badged with the connection's number (at most four at once, which
  keeps the stack's mailbox bounded under load), and `demo=net` checks the
  echo still works that way and the route is released. Root checks at boot
  that a STATS capability is refused `#lossy` and answers `#stats`.

Step 3, the telnet server:

* **`user/telnetd`**, one program in two roles, each in a domain of its
  own. The server, supervised by root (one-for-one, like blk and fs),
  listens on port 23 of shard 0. For each connection it asks root to load
  two programs under its own domain (`#load`, root's new server badge 8,
  which loads only `shell` and `telnetd`): `telnetd` again as the
  connection actor, and the shell. At most four sessions; a fifth is told
  so and closed.
* **The guest profile.** The server puts a caretaker in front of each of
  timer, spawn, memory, file system, root's user badge (7) and the stack's
  STATS badge, and gives the shell the forward capabilities, plus its own
  domain (SPAWN) and the connection actor as `console`, `tty` and
  `report`. No name server, tracer, other shards or web workers.
* **The connection actor.** The server routes the connection to it
  (`#route`), so the server never sees session bytes. It offers WILL ECHO and WILL SGA,
  drops IAC sequences, turns CR LF, CR NUL and bare LF into CR, doubles
  0xFF on output, keeps at most 16 KiB unacknowledged at the stack, and
  tells the server `#ended` when the peer closes or the shell exits.
* **Teardown**, whatever ended the session (exit, the peer, a `#down` from
  either actor): revoke the session's caretakers, kill both domains, close
  the connection. If the server dies, the kernel destroys the session
  domains with its domain (step 1) and root restarts it.
* `telnet=off` at boot starts no server. Host port echo + 3 (5558 by
  default) is forwarded to guest port 23: `telnet 127.0.0.1 5558`.

Step 4, entropy:

* **virtio-rng.** QEMU gets `-device virtio-rng-device`. The kernel finds it
  (virtio device ID 4) and gives root its registers and line after the
  disk's and the network card's. `user/rng` is the driver, in a domain of
  its own: `#read(n)` (up to 256 bytes) answers `#random` with the bytes.
* **The entropy actor.** `user/entropy`, also in a domain of its own, is the
  driver's only client. It seeds a ChaCha20 key (the RustCrypto `chacha20`
  crate, pinned) with 64 device bytes, and answers `#random(n)` (up to
  2 KiB) by running ChaCha20 for 32 + n bytes: the first 32 replace the key,
  so earlier output cannot be recovered from its memory later. It reseeds
  with 32 device bytes every 1 MiB and every 60 s. Without a device it
  never answers with bytes; there is no fallback to timer jitter.
* **demo=entropy** draws 1 MiB and checks it, and `cargo xtask test` checks
  that two boots begin with different bytes.

Step 5, crypto and keys:

* **`sshcrypto`.** A `no_std` crate at the top level, shared by the guest,
  the build script and `xtask`: X25519, the `mlkem768x25519-sha256` hybrid
  (server side, plus a client side for tests), Ed25519 and
  `chacha20-poly1305@openssh.com`. It wraps pinned RustCrypto and dalek
  crates and writes no cryptography of its own. Host tests check RFC 7748,
  RFC 8032 and the packet cipher against its definition.
* **Keys at build time.** `kernel/build.rs` makes `target/ssh/` once: the
  host key (`ssh_host_ed25519_key.pub`, a `known_hosts` line for
  `[127.0.0.1]:*`), two test client keys (`id_test_admin`, `id_test_user`,
  OpenSSH format) and `authorized_keys`, which lists them with
  `stage-profile=admin` and `stage-profile=user` plus `$STAGE_SSH_KEYS` or
  `~/.ssh/id_ed25519.pub` as admin. `authorized_keys` goes on the disk. The
  host key's seed does not: the kernel maps it into the root domain on a
  secrets page (`SECRETS_BASE`).
* **The keeper.** `user/sshkeys`, in a domain of its own, gets the seed from
  root once (`#start`, badge 0 only), after which root wipes the page. It
  answers `#public` and signs exactly 32 bytes (`#sign`, an exchange hash);
  the private key never leaves it.
* **Bigger stacks, longer slices.** The memory actor's new `#stack(kib)`
  grows each hart's handler stack of a domain, up to 48 KiB, charged to its
  page budget: ML-KEM needs more than 16 KiB. A whole hybrid exchange takes
  longer than the default 20 ms slice, so the SSH connection domain will get
  a longer one, as the bench does (`load_with`, slice 100 ms).
* **demo=keys** checks the keeper and runs `user/cryptobench`.
* **Code size** (`.text`, riscv64imac, optimised): `sshkeys` 29 KiB,
  `cryptobench` (all of `sshcrypto`) 73 KiB, `entropy` 7 KiB, `rng` 6 KiB.

Step 6, the SSH transport:

* **`user/sshd`**, one program in two roles like `telnetd`. The server,
  supervised by root next to `telnetd`, listens on port 22 of shard 0 (at
  most eight connections) and asks root to `#load` `sshd` again as the
  connection actor, with a 48 KiB stack and a 100 ms slice. It gives the
  connection actor its connection and caretakers in front of the key
  keeper and the entropy actor. `ssh=off` is not needed: without entropy
  there is no server.
* **Routing in order.** The server keeps what the stack sent before the
  connection actor existed (the client speaks first), routes the
  connection to the actor and waits for the stack's answer, then hands
  over the early bytes and `#routed`. The actor holds routed bytes until
  then. `telnetd` now does the same.
* **The transport** (RFC 4253 with OpenSSH's extensions): version lines,
  `KEXINIT`, `mlkem768x25519-sha256` (preferred) or `curve25519-sha256`,
  the exchange hash signed by the keeper (`ssh-ed25519`), `NEWKEYS`,
  `chacha20-poly1305@openssh.com` both ways, strict key exchange
  (`kex-strict-s-v00@openssh.com`: `KEXINIT` first, sequence numbers reset
  at every `NEWKEYS`) and `EXT_INFO` with `server-sig-algs`. It rekeys
  after 1 GiB either way. `ssh-userauth` is accepted, and every
  authentication request answers failure with `publickey` (login is step
  7). The actor takes at most 40 KiB of input ahead (credit) and keeps at
  most 16 KiB unacknowledged at the stack.
* **`sshcrypto::rng`.** The connection actor draws 32 bytes from the
  entropy actor once and runs its own ChaCha20 with fast key erasure for
  cookies and ephemeral keys.
* **demo=ssh.** `cargo xtask test` runs the host's `ssh -v` against host
  port echo + 2 (5557 by default) twice, with `mlkem768x25519-sha256` and
  with `curve25519-sha256`. It checks the host key against
  `target/ssh/known_hosts`, `server-sig-algs`, and that user authentication
  is reached; then that the connection domain is killed and its
  caretakers revoked, and as many frames are in use as before. It needs
  OpenSSH 9.9 or newer: `$STAGE_SSH` names the `ssh` to run (CI builds
  9.9p1).

Step 7, SSH login and channels:

* **Login.** `publickey` with `ssh-ed25519` only (RFC 4252). The
  connection actor reads `authorized_keys` once, through a file system
  caretaker, before the key exchange. A query without a signature gets
  `PK_OK` only for a listed key; a signed request is checked over the
  session identifier. Keys are compared in constant time, every entry
  every time. The line's `stage-profile=admin|user` (default user) fixes
  the profile; your own key (`$STAGE_SSH_KEYS` or
  `~/.ssh/id_ed25519.pub`) is listed as admin. Six failures end the
  connection, and one that has not logged in 30 s after accept is closed.
  After login the server revokes the actor's entropy and file system
  caretakers; the key keeper's stays, for rekeying.
* **The session channel** (RFC 4254): one `session` channel with
  `pty-req`, `shell` and `window-change` (size recorded); `env`, `exec`,
  `subsystem`, forwarding and other channels are refused. `shell` makes
  the server have root load a shell under its domain and wire it like
  telnetd does, with the profile's capabilities behind caretakers and the
  connection actor as its terminal and report.
* **Profiles.** Admin: everything the console shell has (timer, spawn,
  memory, file system, root badge 6, names, tracer, every stack shard as
  a full client, the web workers), 15 caretakers. User: timer, spawn,
  memory, file system, root badge 7 and the stack's STATS badge, 6
  caretakers. Root grants the SSH server each source with GRANT.
* **Flow control.** The client gets a 64 KiB window, topped up as the
  shell takes the bytes (the shell's mailbox, through `#writable`).
  Shell output goes out as channel data within the client's window, and
  a shell's `#flush` is answered once its output has gone. When the
  shell exits: `exit-status` 0, EOF, CLOSE.
* **`crash ssh`** (console and admin shells) has root ask the SSH server
  to kill the actor domain of its oldest logged-in connection, the way a
  parser fault would; the server sees `#down` and tears that session
  down.

Step 8, hardening and numbers:

* **Per-source limit.** At most four connections from one address that
  have not logged in; a fifth is closed at accept (on top of the eight
  connections in all and the 30 s grace time).
* **Trace events.** Login and teardown are messages of their own
  (`#logged_in(profile)` and `#ended` from the connection actor to the
  server, then the caretakers' `#revoke` and the spawn actor's `#kill`),
  so `trace on` and `cargo xtask trace` show them in the causal graph.
* **Counts.** The memory actor's new `#counts` answers the actor slots
  and domains in use; the shell's `mem` prints them on a second line.
* **`spew`**, a disk program that writes 1 MiB to its terminal, waiting
  for `#flush` every 16 KiB, for the throughput number. A program that
  writes without ever flushing can outrun the session's 32 KiB output
  buffer; what does not fit is dropped and counted, as in telnetd.
* **demo=ssh logins** checks the limit, the trace and 100 logins in a
  row, and measures login time and throughput (see the test table).
  `-smp 1`, debug kernel: login to prompt about 76 ms including starting
  `ssh` on the host, 1 MiB of output in about 0.2 s.

Deviation from the design: the connection actor keeps its caretaker to
the key keeper until the session ends, because rekeying (after 1 GiB, or
when the client asks) needs a new signature. The entropy and file system
caretakers are revoked at login as planned.
