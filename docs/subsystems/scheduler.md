# The scheduler and the multi-hart core

For contributors working on `kernel/src/sched.rs`, `kernel/src/actor.rs`
and the `lockfree` crate. It explains how messages reach actors and how
harts share work. The message and capability rules are in
[reference/concepts.md](../reference/concepts.md).

## Mailboxes and envelopes

* Every actor has a bounded mailbox (`lockfree`, a Vyukov MPSC queue).
  `send` enqueues an envelope on the target's mailbox and never runs the
  receiver. A full mailbox makes `send` fail with `Full`.
* **Envelope pools.** Mailbox nodes come from the sending hart's pool. A
  hart that delivers another hart's node pushes it onto that pool's
  remote free list (a lock-free stack), and the owner takes the whole
  list in one swap when its local list runs dry. A full `demo=all` run on
  4 harts delivers over a million messages with fewer than 300 envelope
  nodes ever allocated.
* **Notification bits.** Each actor also has a notification word.
  Interrupts, alarms and `#unreferenced` OR bits into it and queue the
  actor; the kernel delivers pending bits first, as one `#notify(bits)`.
  This never allocates, is never `Full`, coalesces under storms and costs
  no budget. An actor is runnable when its mailbox or its notification
  word is non-empty.

The mailbox, pools and run queue live in their own crate (rather than
`kernel/src/mailbox.rs` as the design sketches) so they can be tested on
the host and under loom.

## Actor status and run queues

* An actor's status is `Idle`, `Queued` or `Running`. Only the sender that
  moves the actor `Idle -> Queued` puts it on a run queue, so an actor is
  on at most one queue.
* A hart runs an actor only after winning `Queued -> Running`, so an actor
  never runs on two harts at once. After a batch of up to 16 messages it
  sets `Idle` and re-checks the mailbox, which catches a sender that saw
  `Running`.
* **Run queue per hart:** a bounded FIFO ring (the owner pops the oldest,
  thieves steal half in one step), a one-entry LIFO slot for the most
  recently woken actor (never stolen, at most 3 picks in a row) and an
  overflow queue for when the ring is full. A newly woken actor goes into
  the sending hart's LIFO slot, pushing any previous occupant to the back
  of the ring. An actor that used up its batch also goes to the back.
* **Scheduling classes.** Spawn `#context(class, slice_ms)` sets a
  domain's class (`abi::sched`): `NORMAL` is the queue above,
  `LATENCY` actors go to a per-hart high queue picked before normal work
  (at most 4 picks in a row, so normal/timer work cannot starve),
  `BATCH` runs at most 4 messages per pick instead of 16, and `IDLE` runs
  one. One-shot messages overrun as before: there is no resumable
  preemption. `#suspend`/`#resume` set an explicit suspension bit next to
  CPU exhaustion; both park actors through the same parked list.
* **Home harts.** `#domain` data word 4 is a home hart + 1 (0 for none).
  An actor of a domain with a home hart is queued on that hart's pinned
  queue, which no other hart steals from, and a wake-up from another hart
  sends an IPI if the home hart is idle. The scheduler alternates between
  the pinned queue and the run queue on the picks it makes from them, not
  on LIFO picks: when it flipped on every pick, a program and the console
  it flushes after each round (`burn`) took the LIFO slot three times and
  then the queues once, always on the same turn, and the compositor,
  pinned to hart 0, waited until the program ended (found with the system
  monitor). The network stack shards and the compositor use home harts
  (see [network.md](network.md)).

## Waking and stealing

* A hart sends an IPI to one idle hart only when its ring holds work (the
  LIFO slot is not stealable), so a ping-pong pair stays on one hart while
  fan-out work spreads. `pprimes` relies on this with no home harts: its
  main actor keeps two requests queued at each of four workers, and the
  system monitor shows its domain at 394% of a hart with every hart
  98–99% busy; 100,000 primes take 63–74 ms against 244–261 ms with one
  worker. Home harts are per domain, so a program cannot pin its own
  workers.
* Idle harts set a flag, re-check their own queues and try to steal, then
  `wfi`. A SeqCst fence on both sides guarantees that either the sender
  sees the flag or the idle hart sees the work.
* The same fence pattern sits between "push work" and "try
  Idle -> Queued" in `send`/`notify`, and between "store Idle" and
  "re-check for work" in `run_actor`. The loom model in
  `lockfree/src/protocol_model.rs` checks that no message or bit is left
  on an unqueued actor. (Loom treats SeqCst loads and stores as
  acquire/release, so it finds a lost wakeup without the fences.)

## Round trips and `send_done`

`send_done` is `send` followed by `done`; there is no separate direct
handoff path. A handoff variant was measured and was within the noise of
the normal path, because the LIFO slot already runs the woken actor next
on the same hart (see [history](../history/milestones.md)).

`demo=bench` measures an ask round trip between user actors: the client
sends `#ping` with `REPLY_NEW` in a `send_done`, and the server answers
with `send_done` on the reply capability, so two user handlers, two
system calls and two deliveries per round trip. On QEMU (TCG) that is
about 6 to 9 µs within one domain, 18 to 27 µs across two, and 5 to 6 µs
more through a caretaker. Kernel actors in `pingpong` take about 2 to
4 µs.

The cross-domain gap comes from switching `satp`. QEMU flushes its
software TLB whenever `satp` changes, even with ASIDs, so the gap should
be smaller on hardware. Switching between actors of one domain does not
touch `satp` or the global ASID lock: `AddressSpace::activate` returns
early when the hart already runs that table with a current ASID.
