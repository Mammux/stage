# AGENTS.md

Instructions for AI agents (Claude Code, Copilot and others) working on
Stage. Read [CONTRIBUTING.md](CONTRIBUTING.md) first; this file adds what
an agent needs to work safely without asking. Keep it short: link to the
docs rather than repeating them.

## Orientation

* Stage is an actor microkernel for RISC-V on QEMU `virt`. The kernel is
  `kernel/`; user programs are a separate workspace in `user/`, built by
  `kernel/build.rs`. Map: [docs/contributing/layout.md](docs/contributing/layout.md).
* Concepts and interfaces: [docs/reference/](docs/reference/). How each
  part works: [docs/subsystems/](docs/subsystems/).
* The design document (a Claude Doc, linked from
  [docs/history/design-docs.md](docs/history/design-docs.md)) is the
  specification. Follow it; do not redesign without agreement.

## Commands

```sh
cargo test-host                                                         # host tests
cargo test --manifest-path user/Cargo.toml -p stage-protocols --target host-tuple
RUSTFLAGS="--cfg loom" cargo test --target host-tuple -p stage-lockfree --release
cargo xtask test --args demo=NAME                                       # one QEMU demo
cargo xtask test --release                                              # the full suite
```

A fresh container needs `apt-get install qemu-system-misc opensbi` and
the targets from `rust-toolchain.toml` (`rustup target add
riscv64gc-unknown-none-elf riscv64imac-unknown-none-elf` if rustup did
not add them). `demo=ssh` needs OpenSSH 9.9+ in `$STAGE_SSH`.

After a change to user code, run the QEMU demos that use it: much of
what breaks (executor slot sizes, capability wiring, slices) only shows
at run time.

## Workflow

* Work on a branch and open a pull request; never push to `main`.
* Planned work is numbered steps, one commit per step, usually in one
  pull request. Do not combine or split steps without asking.
* Update the docs in the same pull request, following the table in
  CONTRIBUTING.md. Add a row to `docs/history/milestones.md`.
* Report numbers as ranges from several runs, with the host they came
  from.

## Invariants that are easy to break

* **Badges.** Badges you mint must set bit 63. The kernel's reply badges
  carry the hart id in bits 56 and up, so a small badge can collide with
  a reply.
* **GRANT copies.** A capability with GRANT is copied when sent, so the
  sender still holds one. Drop your own copy after wiring, or the target
  (or its domain) is never freed.
* **Receive page.** A `Delivery` and its payload live in the hart's
  receive page and are overwritten by the next delivery. Copy a `Reply`'s
  payload before the next `ask`; never keep a slice into it.
* **Answers.** Every request with a continuation must get exactly one
  answer, `#ok`, a reply or `#error`. Dropping the continuation is an
  answer too: the asker gets `#broken`.
* **Handler time.** A handler that runs past its slice (20 ms by default)
  kills the actor. Bound the work per handler run and continue with a
  message to yourself (`#more`) or a `flush().await`.
* **Executor slots.** `Executor<N, S>` panics at `spawn` if a task's
  future is larger than `S`. Typed clients hold copy buffers, so a new
  `call` can push a task over the limit.
* **Credit, not drops.** Where a producer can outrun a consumer, give it
  credit or use `WANT_WRITABLE`; do not drop and retry.
* **Shared rings.** A ring consumer peeks, copies, then advances; never
  advance before copying.
* **Protocols.** Wire format v1 is pinned by host tests; change a layout
  only together with every client and service.

## Debugging traps

* Never `kprintln!` in an interrupt path: it takes the console lock and
  can deadlock.
* QEMU 8.2's PLIC ignores enable changes and its 16550 raises no
  interrupt for early input; see
  [docs/contributing/debugging.md](docs/contributing/debugging.md).
* Races mostly show at `-smp 4` in debug builds: loop one demo
  (`cargo xtask test --args demo=shell`) to reproduce.
* A busy host can stretch handlers past their slice and make heavy demos
  time out; run them one at a time before suspecting the code.
