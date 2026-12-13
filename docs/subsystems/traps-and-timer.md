# Traps, interrupts and the timer

For contributors working on `kernel/src/trap.S`, `trap.rs`, `irq.rs`,
`timer.rs` and `uart.rs`. The messages these actors answer are listed in
[reference/kernel-services.md](../reference/kernel-services.md).

## Trap paths

* Kernel actors are S-mode closures that run with interrupts off. The
  scheduler opens a one-instruction interrupt window between actors and
  sleeps in `wfi`, so a trap never lands inside a kernel actor's handler
  or a kernel lock.
* User handlers take interrupts directly. `sscratch` is the frame pointer
  while in U-mode and 0 in S-mode, which is how the trap vector tells the
  two apart; U-mode traps go to `user.S`. An interrupt taken in U-mode is
  handled and the handler resumes, unless its slice has run out (see
  [banker.md](banker.md)).
* The kernel heap counts allocations made inside the trap handler. The
  count is zero in every demo, and `cargo xtask test` fails a run where
  it is not.

## External interrupts

* External interrupts go to the boot hart. The trap handler claims the
  source, completes it, disables it and sets the subscriber's
  notification bit. The driver sends `#ack` to the IRQ line actor once
  the device is serviced, which enables the source again.
* PLIC enable bits are kept in a shadow word, so line actors on different
  harts do not lose each other's updates.
* After enabling a source the kernel rewrites the PLIC threshold, because
  QEMU 8.2's PLIC does not re-evaluate when an enable bit changes, and a
  device that finished before its driver subscribed would never
  interrupt.

## Timers

* Each hart has its own timer queue (a binary heap, not a hashed wheel)
  with a 10 ms kernel tick.
* `#alarm(ticks, bit)` sets a notification bit when it fires.
* `#after(ticks, tag, d0, d1)` reserves its envelope and mailbox node when
  it is requested and is pushed with `Mailbox::push_reserved` when it
  fires, so a timeout never fails. For kernel actors the envelope's
  continuation names who gets the alarm or timeout.
* While a user handler runs, the hart's timer is programmed for whichever
  comes first, the next timer queue entry or the end of the handler's
  slice.

## Consoles

* With `demo=shell` and the network demos, the console is a user-mode
  driver (`user/console`) that maps the UART through `#map_mmio`. It
  polls the UART once at start, because QEMU's 16550 raises no interrupt
  for input that arrived before IER was enabled.
* The kernel console actor (`uart.rs`), used by the kernel-only demos,
  reads the UART in rounds of 64 bytes. While its own mailbox or a
  subscriber's is a quarter full, it stops reading and retries on a 1 ms
  alarm, so the UART FIFO and QEMU hold input back instead of dropping
  it.
* The console and IRQ line actors in the kernel use device registers
  directly from S-mode.
