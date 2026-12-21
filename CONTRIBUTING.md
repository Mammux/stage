# Contributing to Stage

Stage is a small actor microkernel for 64-bit RISC-V. This page is for
anyone who wants to change it: how to set up, what to run, and how work
is organised. If you only want to run Stage, start with
[docs/guide/getting-started.md](docs/guide/getting-started.md).

## Set up

1. Install Rust with `rustup` (1.88 or newer); `rust-toolchain.toml`
   brings the two RISC-V targets.
2. Install QEMU and OpenSBI: `apt install qemu-system-misc opensbi`
   (optionally `gdb-multiarch`).
3. `cargo run` should boot every kernel demo and exit cleanly.

## Build and test

```sh
cargo xtask run --args demo=shell     # boot the interactive system
cargo test-host                       # host unit tests
cargo xtask test --args demo=NAME     # one demo in QEMU at -smp 1 and -smp 4
cargo xtask test --release            # everything CI runs in QEMU
```

[docs/contributing/testing.md](docs/contributing/testing.md) has the full
list, CI, and how to deal with slow or flaky runs;
[debugging.md](docs/contributing/debugging.md) covers GDB, logs and QEMU
quirks; [layout.md](docs/contributing/layout.md) says where everything
lives.

## How work is organised

* **The design document is the specification.** It lives outside the
  repository ([history/design-docs.md](docs/history/design-docs.md)). A
  change to how Stage is meant to work is agreed in the design document
  first, then built. A change that departs from it says so in its pull
  request and in [history/milestones.md](docs/history/milestones.md).
* **One pull request per piece of work, one commit per step.** Larger
  work is planned as numbered steps; each step is one commit that builds
  and passes its tests. Commit subjects start with the area:
  `fs: ...`, `protocols: ...`, `Docs step 2: ...`.
* **Every pull request is checked by CI**: host tests, protocol tests,
  loom, the whole QEMU suite, and a Windows build.

## Keeping the documentation current

Every change that someone could notice updates the docs in the same pull
request:

| If you change | Update |
|---|---|
| a command, boot argument, port or anything a user types | the page in [docs/guide](docs/guide/) |
| a message, system call, right, or `rt` / `protocols` API | the page in [docs/reference](docs/reference/) |
| how a subsystem works inside | its page in [docs/subsystems](docs/subsystems/) |
| a crate or kernel source file (added, removed, renamed) | [docs/contributing/layout.md](docs/contributing/layout.md) |
| a demo or its numbers | [docs/reference/demos.md](docs/reference/demos.md) |
| a limitation lifted or added, or an idea for later | [TODO.md](TODO.md); other docs link to it rather than keeping lists of their own |
| anything that merges | one row in [docs/history/milestones.md](docs/history/milestones.md), and the README's status table for a milestone or direction |

Write docs for the reader of that folder: the guide for users, the
reference for programmers, subsystems for contributors. Describe what is
true now; the order things were built in belongs in `docs/history/`,
which is append-only.

## Writing style

Plain English, short sentences, concrete numbers with units. Code
comments say why, not what. Message tags are written `#name` in prose
and `tag!("name")` in code.

## AI contributors

Instructions for AI coding agents are in [AGENTS.md](AGENTS.md); they
apply to human contributors too.
