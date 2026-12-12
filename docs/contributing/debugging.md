# Debugging

## GDB

`cargo xtask gdb [--smp N]` starts QEMU halted with a GDB stub (`-s -S`)
and attaches `gdb-multiarch` or `riscv64-unknown-elf-gdb` to the kernel.
User programs are separate ELF files under the build directory; load
their symbols with `add-symbol-file` when stepping into one.

## Logs

* `kprintln!` in the kernel writes one line per call, prefixed with the
  hart id. Never call it in an interrupt path: it takes the console lock
  and can deadlock.
* `rt::println!` in user code goes through the `debug` system call; the
  kernel prints it as `[dD.aI] text` (domain D, actor I, up to 160 bytes).
  By convention the text starts with the program's name, which
  `cargo xtask trace` uses to name actors.
* A kernel panic prints the trace rings, so turning the trace on
  (`trace=on`) before reproducing a panic shows what led up to it.

## The trace

For "who sent this and why", the event trace is usually faster than
logs: see [guide/tracing.md](../guide/tracing.md).

## QEMU quirks

These cost time once; the code works around them.

* QEMU 8.2's PLIC does not re-evaluate when an enable bit changes; the
  kernel rewrites the threshold after enabling a source.
* QEMU's 16550 raises no interrupt for input that arrived before IER was
  enabled, so console drivers poll once at start, and `xtask` types input
  only after the kernel prints a ready marker.
* User `println!` during boot can split the `stage> ` ready marker, so
  boot waits for its services before wiring the shell.
* QEMU flushes its software TLB on every `satp` write, so cross-domain
  costs are higher than on hardware.
* QEMU 8.2 crashes if a `-netdev stream` socket closes while it holds
  frames for it; the raw-frame generator drains before it lets go.
