# Testing

Everything CI runs (`.github/workflows/ci.yml`) can run locally. Run the
part that covers your change while you work, and the whole QEMU suite
before you open a pull request.

## The suites

| Command | What it covers |
|---|---|
| `cargo test-host` | host unit tests for `abi`, `lockfree`, `sockring`, `ring`, `amqp`, `sshcrypto` and `xtask` |
| `cargo test --manifest-path user/Cargo.toml -p stage-protocols --target host-tuple` | protocol codecs and pinned wire layouts |
| `RUSTFLAGS="--cfg loom" cargo test --target host-tuple -p stage-lockfree --release` | loom models of the mailbox, pools and actor status protocol |
| `cargo xtask test --release` | every demo in QEMU at `-smp 1` and `-smp 4` |
| `cargo xtask test --args demo=NAME` | one demo, both hart counts |

`cargo xtask test` checks that each boot exits through SBI system reset
with success and prints its `PASS` or `RESULT` line, that the trap
handler never allocated, and for some demos more (the trace chain of
`run hello`, the SSH host key, that two boots draw different entropy).
It boots with `slice=100`, and every test starts from the build's disk
image with `snapshot=on`.

CI also builds `xtask` and the kernel on Windows, without running QEMU.

## Setting up

* `rustup` installs the targets from `rust-toolchain.toml`.
* `apt install qemu-system-misc opensbi gdb-multiarch` (Ubuntu 24.04
  gives QEMU 8.2).
* `demo=ssh` needs an OpenSSH client 9.9 or newer for
  `mlkem768x25519-sha256`; point `STAGE_SSH` at it. CI builds 9.9p1 from
  source and caches it.

## Flaky and slow runs

* **Races show up at `-smp 4` in debug builds.** To shake one out, run a
  single demo in a loop: `for i in $(seq 20); do cargo xtask test --args
  demo=shell || break; done`.
* **Loaded hosts stretch handlers.** QEMU on a busy 4-core machine has
  stretched user handlers past 20 ms even at `-smp 1`, which is why tests
  boot with `slice=100`. Keep heavy demos one at a time, and make demo
  reporters `#monitor` the actors they wait on, so a death fails fast
  instead of timing out.
* **Measuring performance.** Host speed varied by about 40% over a day in
  the cloud containers the numbers came from, and the `-smp 4` / `-smp 1`
  ratio by up to 0.5 between runs. Compare builds in alternating pairs
  rather than single runs, and give numbers as ranges.

## Adding a test

A demo is a `demo=NAME` arm in `kernel/src/demos.rs` (and usually a user
part in `user/root`) that prints a result line, plus a `Test` entry in
the table in `xtask/src/main.rs` with the line to expect, a timeout and
optional console input or a host-side check. Add the demo to
[reference/demos.md](../reference/demos.md).
