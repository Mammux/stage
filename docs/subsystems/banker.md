# The banker: CPU, slices, budgets and flow control

For contributors working on CPU accounting in `kernel/src/user.rs`,
`sched.rs` and `timer.rs`, and on the spawn actor's banker messages.

## CPU charging and overrun

* **Exact charging.** Each user handler is charged the `time` CSR
  difference between its start and its end. System calls and the
  interrupts taken while it ran are included, so finishing just before a
  tick avoids nothing.
* **Slices.** A handler has a slice, 20 ms by default
  (`abi::bank::SLICE_MS`). The boot argument `slice=N` changes the
  default for every domain, and `#domain` sets one domain's slice in data
  word 3 (0 means the default; clamped to 1 to 1000 ms).
* While a handler runs, the hart's timer is programmed for whichever comes
  first, the next timer queue entry or the end of the slice, so the timer
  interrupt arrives on time even in U-mode. Usually the kernel tick is due
  first and arms the slice when it fires, so starting a handler rarely
  costs an SBI call.
* **Overrun.** Past the deadline the handler is ended and the actor
  killed. Monitors get `#down(overrun)`, the banker gets
  `#fault(overrun, actor, ran_us)`, and reply capabilities the actor held
  break. An endless loop costs its hart its slice and a fraction of a
  millisecond more (20.1 ms measured). There is no resumable preemption.

## Choosing a slice

The slice bounds how long one stuck handler holds a hart, and so how late
everything queued behind it on that hart can be. Shorten it for a domain
sharing harts with latency-sensitive actors; lengthen it for one that
does long computations in one handler, or when the hart itself is slow or
stolen from (QEMU under load stretched handlers to 40 ms). `cargo xtask
test` boots with `slice=100` for that reason. The network domains get
100 ms and the SSH connection domains 100 ms. Long-running programs such
as `primes` instead work in rounds of a few milliseconds.

## Budgets and the banker

* A domain can have a CPU budget, a page budget (charged by the memory
  actor's `#alloc`), a kernel-memory quota (see [memory.md](memory.md))
  and a banker actor, through spawn `#domain(cpu_ms, pages)` with the
  banker capability.
* When the CPU budget runs out, the domain is suspended: the scheduler
  parks its actors (they stay `Queued`, so no sender requeues them). The
  banker gets `#exhausted(kind, used)` with a BANK-only domain capability
  and answers through the spawn actor with `#grant(ms)`, which resumes the
  parked actors, or `#kill`, which destroys the domain.
* Faults go to the banker as `#fault(kind, actor, addr)`. The banker in
  the demo is a user actor, so policy lives in user space.
* Explicit suspension is separate from CPU exhaustion: spawn
  `#suspend(domain)` parks the domain's actors between handlers and
  `#resume(domain)` clears that bit; a domain still out of CPU budget
  stays parked until `#grant`, and a domain granted more CPU stays parked
  while explicitly suspended. Both need a domain capability with BANK.
  Sends into a suspended domain queue in its mailboxes (bounded as
  usual). `demo=schedule` checks suspend, resume and the latency class.

## `#writable`

A send with `WANT_WRITABLE` that fails with `Full` registers a one-time
waiter on the target, with a reserved envelope. When the target's mailbox
drops to half its bound, the waiter gets `#writable(slot)`.
`rt::send_or_wait` sets the flag, and `rt::exec`'s `send_when_ready`
waits for it. Spawn `#actor(entry, state, bound)` gives an actor a
smaller mailbox bound.
