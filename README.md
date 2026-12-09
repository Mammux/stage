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
| 2 | Kernel actors on one hart: mailbox, run queue, ping-pong of 1,000,000 messages | done |
| 3 | All harts: HSM start, per-hart Chase–Lev run queues, stealing, IPI wakeups | done |
| 4 | Traps and the timer: trap vector, timer wheel, PLIC interrupts delivered as notification bits | next |
| 5 | User mode and capabilities: Sv39 domains, syscalls, cap tables, root actor | |
| 6 | Banker and kill-on-overrun | |
| 7 | virtio-blk and a read-only file system | |
| 8 | Proxy meta-actors and tracing | |

Numbers from `cargo xtask test --release` in a 4-core cloud container (QEMU 8.2, TCG):

| Demo | -smp 1 | -smp 4 |
|------|--------|--------|
| pingpong, 1,000,000 messages | ~830k msg/s | ~630k msg/s |
| fanout, 1000 rounds × 32 workers, same result every round | 1.5 s | 0.6 s (4 harts busy) |
| notify, 160,000 raises from 8 actors | 3 deliveries | ~50 deliveries, all bits seen |

## Design review changes and where they land

| Change | What | When | State |
|--------|------|------|-------|
| Run queue order | FIFO local queue plus a one-entry LIFO slot (at most 3 picks in a row) instead of Chase–Lev LIFO | now | done |
| D | Interrupts and timer expiries OR a bit into the actor's notification word; delivered as `#irq(bits)` / `#timeout`, never allocate, never `Full`, coalesce in storms, charged to no banker | before M4 | done (kernel side, `demo=notify`) |
| C | Envelopes hold kernel references to transferred capabilities; the kernel installs them into a fixed 3-slot receive window when the handler starts; `keep` moves one out, the rest are dropped at `done` | before M5 | planned |
| B | An unused ONCE (reply) capability that is destroyed sends `#broken(reason)` to the actor it names; `send` reserves one envelope from the sender's budget for the reply or the notice, so a reply never fails with `Full`; spawn actor gets `#monitor(cap)` → `#down` | before M5 | planned |
| A | `send_done(target, reply, msg)` fused syscall, small messages in registers `a0`–`a7`, a `send` flag that makes the kernel mint the reply cap with a fresh badge (no `mint` per `ask`). Direct handoff to an idle target is decided by an in-domain vs cross-domain `ask` benchmark, with a chain limit and inherited time slice | ABI in M5, handoff after benchmark | planned |
| E | A `send` flag asks for one `#writable` when a full target drains below half; Pony-style muting deferred | M6 | planned |
| Preemption | Kill a handler that overruns its slice by a wide margin and send `#fault` to the banker; no saved stacks | M6 | planned |
| F | No kernel `Meta`, no `META` right, no slow send path: schedulers, intentions and monitors are proxy actors handed out instead of the target; the kernel keeps only the event trace | M8 | adopted (nothing to remove yet) |
| Smaller | ELF loading in a user-space loader actor; ASID recycling with generations and a full-flush fallback; per-hart envelope pools with a remote free list; payloads under a page copied, shared buffers only for large data; same-domain actors documented as running in parallel | M5–M7 | planned |

## Layout

```
abi/        no_std types shared with user space: Message, CapSlot, syscall numbers, tag!()
lockfree/   no_std lock-free Mailbox (Vyukov MPSC, bounded) and Chase–Lev deque
kernel/     the S-mode kernel binary
  src/boot.S      _start, BSS clear, per-hart stacks, secondary entry
  src/main.rs     kmain, secondary_main, panic handler
  src/dtb.rs      device tree -> BootInfo
  src/mem/        kernel heap and bitmap frame allocator
  src/actor.rs    Actor, actor table, send, Ctx
  src/sched.rs    per-hart run queues, stealing, idle/wake
  src/demos.rs    milestone demos (hello, pingpong, fanout, notify)
xtask/      host helper: build, run QEMU, run demos as tests, attach GDB
```

The mailbox and deque live in their own crate (rather than `kernel/src/mailbox.rs`
as the design sketches) so they can be tested on the host and under loom.

## Build and run

Needs a stable Rust toolchain (1.88 or newer), `qemu-system-riscv64` with its
bundled OpenSBI, and optionally `gdb-multiarch` or `riscv64-unknown-elf-gdb`.
On Ubuntu: `apt install qemu-system-misc opensbi gdb-multiarch`.

```sh
cargo run                         # boot all demos on 4 harts (the runner is QEMU)
cargo xtask run --smp 2 --args "demo=fanout"
cargo xtask test --release        # every demo at -smp 1 and -smp 4, checks PASS and exit code
cargo xtask gdb                   # QEMU halted with -s -S, GDB attached
cargo test-host                   # host unit tests for abi and lockfree
RUSTFLAGS="--cfg loom" cargo test --target host-tuple -p stage-lockfree --release   # loom
```

The kernel command line (`-append`) selects demos: `demo=hello`, `demo=pingpong`,
`demo=fanout`, `demo=notify`, a comma-separated list, or `demo=all` (the default).

## How the multi-hart core works

* `send` enqueues an envelope on the target's bounded mailbox and never runs
  the receiver. Only the sender that moves the actor `Idle -> Queued` puts it
  on a run queue, so an actor is on at most one queue.
* A hart runs an actor only after winning `Queued -> Running`, so an actor
  never runs on two harts at once. After a batch of up to 16 messages it sets
  `Idle` and re-checks the mailbox, which catches a sender that saw `Running`.
* A newly woken actor goes into the sending hart's LIFO slot, pushing any
  previous occupant to the back of its FIFO queue. The hart runs the LIFO slot
  at most 3 times in a row before taking the oldest queued actor, so nothing
  starves. An actor that used up its batch goes to the back of the queue.
* The hart sends an IPI to one idle hart only when its FIFO queue holds work
  (the LIFO slot is not stealable), so a ping-pong pair stays on one hart while
  fan-out work spreads.
* Notification bits are checked before the mailbox on every delivery, and the
  post-batch re-check covers both.
* Idle harts set a flag, re-check every queue, then `wfi`. A fence on both
  sides guarantees that either the sender sees the flag or the idle hart sees
  the work.

## Simplifications so far (to be lifted by later milestones)

* Actors are kernel closures in S-mode, addressed by `ActorId`; capabilities,
  domains and user mode arrive in milestone 5.
* No paging yet: the kernel runs at its physical load address and the per-hart
  stacks have no guard pages. Sv39 and the high-half kernel come with milestone 5.
* Supervisor interrupts are globally off; `wfi` still wakes on IPIs because
  `sie.SSIE` is set. The trap vector comes with milestone 4.
* SBI calls are a small hand-written module rather than the `sbi-rt` crate, and
  CSRs are accessed with inline assembly rather than the `riscv` crate.
* Actor memory is never freed (the design leaves reclamation out of the first version).
* Mailbox nodes come from the kernel heap rather than a per-hart pool.
