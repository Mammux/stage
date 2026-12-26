# The event trace

For contributors working on `kernel/src/trace.rs` and `xtask/src/trace.rs`.
How to use the trace is in [guide/tracing.md](../guide/tracing.md).

## What is recorded

Every send is recorded as the paper's event
`[seq, cause, sender, target, reply, tag]`, plus the request a reply
answers and the first data word, in a log of 4,096-event chunks per hart
that only that hart writes. When a chunk fills, another is allocated, so
a long run keeps every event instead of overwriting the oldest.

* `seq` is the envelope's `(hart << 56) | counter`, so there is no global
  clock.
* `cause` is the message whose handler made the send, which gives the
  paper's "precedes" relation.
* A continuation remembers the last send it travelled with, so a reply
  (or `#broken`) names the request it answers, even when it comes back
  after a device interrupt.
* Interrupts and alarms show up as `#notify` events from "interrupt",
  which start new chains.

## When it records

Recording is off until the trace service's `#start` or the boot argument
`trace=on`, and then covers domains whose `traced` flag is set (all, by
default). A filter selects actors: `#filter(actor, add)` adds or removes
an actor encoded as `(domain << 32) | actor index`, `actor` 0 clears the
filter, and an event is kept when its sender, target or reply target is
a selected actor. An empty filter keeps every actor; the filter persists
across `#start` and `#stop`. When off, a send pays one branch: the
round-trip benchmark is within noise of a kernel without the trace.
`#dump` prints the logs over the UART, and a kernel panic does too.
`#start` and `#dump` empty the logs but keep their chunks for reuse.

## Turning a dump into graphs

`xtask/src/trace.rs` parses the dump. It names user actors from their
`[dD.aI] name:` log lines and recovers tag names by hashing every
`tag!("...")` in the sources, then writes Graphviz (a cluster per hart,
`cause` edges solid, `answers` edges dashed, the chain in red) and
Perfetto JSON.

## Snapshots for the system monitor

`#snapshot(first, record)` (`trace::snapshot`) answers with one payload
of at most 2,048 bytes in the layout of `abi::snapshot`, which has a
writer and a reader tested against each other on the host:

* **Harts.** For each, the ticks spent in user handlers since boot
  (`Hart::busy`, added where `user.rs` charges a handler's domain) and
  the messages delivered.
* **Domains.** One record per domain with a live actor, by id, found by
  walking the actor table (`actor::each`); the kernel's own actors are
  domain 0, `kernel`. A record holds the name (spawn `#name`, which the
  root actor's loader sends for every program it loads), the actors, the
  messages waiting in their mailboxes in all and in the fullest, the CPU
  used and left (`cpu_used`, `cpu_left`), pages mapped and the page
  budget left, and kernel memory in flight and its quota
  (`Domain::kmem_quota`, set with the quota), and what the root actor
  granted the program in it (`grants`, `abi::snapshot::grant` bits: run
  by root, then workers, timer, window, shells, observe, data, net and
  the number of `dir`s), which root sets with spawn `#granted` (BANK, so
  a program cannot change its own) as it runs a program from the disk.
  Layout version 2 (records of 64 bytes); a reader refuses another
  version. 25 records fit with the flows and 8 harts; the reader asks again from `first + domains` until
  it has `domains_total`.
* **Flows.** In the part whose `first` is 0: messages from one domain to
  another (interrupts as `u32::MAX`) among the events recorded since the
  last snapshot, the busiest 24. The trace service keeps a cursor per
  log; a log emptied by `#start` or `#dump` starts again from 0. The
  logs are read while their harts write, so an event being written can
  be miscounted; the dump's rules are unchanged.

Through a badged capability (the monitor app's) only `#snapshot` is
served. `record` turns recording on, never off: the monitor shows no
flows otherwise, and `trace off` in the admin shell still stops it.

## Limits

A log grows by one 256 KiB chunk per 4,096 events on a hart while
recording is on and is not reclaimed until the kernel restarts, so a
long trace with a filter that matches everything can use a lot of kernel
heap. The filter matches actor IDs only; it does not follow causal chains
across actors.
