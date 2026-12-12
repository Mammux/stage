# The event trace

For contributors working on `kernel/src/trace.rs` and `xtask/src/trace.rs`.
How to use the trace is in [guide/tracing.md](../guide/tracing.md).

## What is recorded

Every send is recorded as the paper's event
`[seq, cause, sender, target, reply, tag]`, plus the request a reply
answers and the first data word, in a ring of 4,096 events per hart that
only that hart writes.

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
default). When off, a send pays one branch: the round-trip benchmark is
within noise of a kernel without the trace. `#dump` prints the rings over
the UART, and a kernel panic does too.

## Turning a dump into graphs

`xtask/src/trace.rs` parses the dump. It names user actors from their
`[dD.aI] name:` log lines and recovers tag names by hashing every
`tag!("...")` in the sources, then writes Graphviz (a cluster per hart,
`cause` edges solid, `answers` edges dashed, the chain in red) and
Perfetto JSON.

## Limits

No per-actor trace filters; the oldest events are overwritten when a ring
wraps, so a long run keeps only its tail.
