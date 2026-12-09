# Stage

Stage is a small multi-core microkernel in Rust for 64-bit RISC-V. Its only
computational primitive is sending a message to an actor, after Hewitt, Bishop
and Steiger (1973). The reference target is QEMU's `virt` machine with 4 harts.

The design lives in the project's design document ("Actor OS on RISC-V — Rust
design document"). This repository follows its eight milestones in order.

## Status

| # | Milestone | State |
|---|-----------|-------|
| 1 | Hello, hart: boot under OpenSBI, device tree summary, clean exit | done |
| 2 | Kernel actors on one hart: mailbox, run queue, ping-pong of 1,000,000 messages | done |
| 3 | All harts: HSM start, per-hart Chase–Lev run queues, stealing, IPI wakeups | done |
| 4 | Traps and the timer: trap vector, timer actor, PLIC interrupts as messages | next |
| 5 | User mode and capabilities: Sv39 domains, five syscalls, cap tables, root actor | |
| 6 | Banker and preemption | |
| 7 | virtio-blk and a read-only file system | |
| 8 | Meta-actors and tracing | |

Numbers from `cargo xtask test --release` in a 4-core cloud container (QEMU 8.2, TCG):

| Demo | -smp 1 | -smp 4 |
|------|--------|--------|
| pingpong, 1,000,000 messages | ~820k msg/s | ~650k msg/s |
| fanout, 1000 rounds × 32 workers, same result every round | 1.6 s | 0.5 s (4 harts busy) |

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
  src/demos.rs    milestone demos (hello, pingpong, fanout)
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
`demo=fanout`, a comma-separated list, or `demo=all` (the default).

## How the multi-hart core works

* `send` enqueues an envelope on the target's bounded mailbox and never runs
  the receiver. Only the sender that moves the actor `Idle -> Queued` puts it
  on a run queue, so an actor is on at most one queue.
* A hart runs an actor only after winning `Queued -> Running`, so an actor
  never runs on two harts at once. After a batch of up to 16 messages it sets
  `Idle` and re-checks the mailbox, which catches a sender that saw `Running`.
* A newly queued actor goes on the sending hart's queue. That hart sends an IPI
  to one idle hart only when it has more than one actor queued, so a ping-pong
  pair stays on one hart while fan-out work spreads.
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
