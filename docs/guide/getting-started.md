# Getting started

For anyone who wants to boot Stage and look around. Stage runs on QEMU's
`virt` machine (64-bit RISC-V, 4 harts by default); there is no real
hardware support yet.

## What you need

* A stable Rust toolchain, 1.88 or newer. `rust-toolchain.toml` pins the
  components and targets; with `rustup`, they are installed on first
  build. Otherwise add `riscv64gc-unknown-none-elf` (the kernel) and
  `riscv64imac-unknown-none-elf` (user programs).
* `qemu-system-riscv64` with its bundled OpenSBI. On Ubuntu:
  `apt install qemu-system-misc opensbi`. QEMU 8.2 (Ubuntu 24.04) is
  what Stage is tested on.
* Optionally `gdb-multiarch` or `riscv64-unknown-elf-gdb` for
  `cargo xtask gdb`, and OpenSSH 9.9 or newer to log in with the hybrid
  post-quantum key exchange (older clients use `curve25519-sha256`).

Building on Windows works for the kernel and `xtask`; running QEMU and
the load generators needs Linux or another Unix.

## Boot it

```sh
cargo run                                   # every non-interactive demo on 4 harts, then exit
cargo xtask run --args demo=shell           # the interactive system
cargo xtask run --smp 2 --args demo=fanout  # one demo on 2 harts
cargo xtask run --release --args demo=shell # optimised kernel
```

`cargo run` uses the runner in `.cargo/config.toml` and boots with a
throwaway copy of the disk. `cargo xtask run` keeps what the guest writes
in `target/disk-rw.img`, made afresh when the build's disk image
changes. Quit QEMU with `Ctrl-A X`.

## The interactive system

`demo=shell` boots the whole user-mode system: a console driver, the
shell, the disk and file system, the network stack with an echo service
and the traditional small services (discard, daytime, qotd, chargen,
time and finger), the users service with named accounts and per-session
namespaces, a web server, and telnet and SSH servers. When `stage>`
appears, try:

```
stage> help
stage> ls
stage> run hello
stage> run primes 25
stage> write notes.txt hello from Stage
stage> cat notes.txt
stage> ping
stage> run ping 10.0.2.2 2
stage> mem
```

[shell.md](shell.md) lists every command. From another terminal you can
reach the guest over the network ([networking.md](networking.md)) and log
in remotely ([remote-shells.md](remote-shells.md)).

## The screen

`cargo xtask run --gui` boots the interactive system with a virtio GPU,
keyboard and tablet and shows the screen in QEMU's window (the console
stays in the terminal). A terminal window on the screen runs a second
shell, with the `user` profile of a remote session; click in it to type.
Type `run clock &` there for an analog clock in a window of its own
(QEMU's real-time clock starts at the host's local time), or `run
monitor &` for the system monitor. The screen is 1280×1024; for another
size, add `--args "screen=1024x768"`. The window is GTK's without
zoom-to-fit where QEMU has GTK. `STAGE_DISPLAY` picks another display,
for example `STAGE_DISPLAY=vnc=:0` in a container, then connect a VNC
viewer to port 5900. On a Norwegian keyboard, add
`--keymap no` (or set `STAGE_KEYMAP=no`) for æøå, AltGr and dead keys
in the windows. See
[subsystems/gui.md](../subsystems/gui.md).

Run `run editor note &` in the terminal window to edit a UTF-8 file in
`data/editor`. Save with `C-x C-s` and quit with `C-x C-c`; the editor
shows a warning before discarding unsaved changes. See
[the shell guide](shell.md#the-editor) for its commands and limits.

## Other demos

Every demo is a `demo=NAME` boot argument; [the demo
list](../reference/demos.md) says what each one shows. Other boot
arguments:

| Argument | Effect |
|---|---|
| `slice=N` | default handler slice in milliseconds (20 by default) |
| `trace=on` | record the event trace from boot ([tracing.md](tracing.md)) |
| `telnet=off` | start no telnet server |
| `gui=on` | add the GPU and input devices and a window (`cargo xtask run`'s `--gui` sets it) |
| `screen=1280x1024` | the screen size the GPU driver sets, over the size QEMU's window reports (`cargo xtask run --gui` sets 1280x1024 unless you name one; at most 2,048 pages of framebuffer) |
| `keymap=no` | the keyboard layout for windows: `us` (the default) or `no`, Norwegian (`cargo xtask run`'s `--keymap` sets it) |

## Where to go next

* [Concepts](../reference/concepts.md): actors, capabilities and domains.
* [Writing a program](writing-programs.md) that runs from the disk.
* [CONTRIBUTING.md](../../CONTRIBUTING.md) to change Stage itself.
