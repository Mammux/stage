# Design review 1 (changes A to F)

The first design review ("Stage design review: strengths, weaknesses and
proposed changes", December 2026) proposed changes A to F. Magnus adopted
all of them on 2026-12-09 and they were folded into the design document.
They landed with milestones 2 to 8: see [milestones](milestones.md).

| Change | What | Landed |
|---|---|---|
| A | `send_done` and the register ABI; direct handoff only if a benchmark justified it | milestone 5b and 5d (no separate handoff path, see [the scheduler](../subsystems/scheduler.md)) |
| B | `#broken` notices for dropped reply capabilities, `#monitor` and `#down` | milestone 5b and 5c |
| C | Capabilities installed at delivery, in a receive window | milestone 5b |
| D | Interrupts and alarms as notification bits | before milestone 4 (PR 1) |
| E | `#writable` notices instead of retry loops | milestone 6 |
| F | No kernel meta layer: monitors, intentions and schedulers are proxy actors | milestone 8 |

What the README recorded when the first changes were built (verbatim,
2026-12-09):


All recommendations of the design review were adopted and the design document
was updated to match. What is already built:

* **Run queue:** a bounded FIFO ring per hart (owner pops the oldest, thieves
  steal half in one step), a one-entry LIFO slot for the most recently woken
  actor (never stolen, at most 3 picks in a row) and an overflow queue for
  when the ring is full. This replaces the original Chase–Lev deque.
* **Envelope pools:** mailbox nodes come from the sending hart's pool. A hart
  that delivers another hart's node pushes it onto that pool's remote free
  list (a lock-free stack), and the owner takes the whole list in one swap
  when its local list runs dry.
* **Notification bits (change D):** each actor has a notification word.
  Interrupts and alarms OR bits into it and queue the actor; the kernel
  delivers pending bits first as one `#notify(bits)`. Never allocates, never
  `Full`, coalesces under storms, costs no budget. An actor is runnable when
  its mailbox or its notification word is non-empty.

The rest lands with later milestones, as listed in the status table above
and in the design document: capabilities installed at delivery (C), `#broken`
and `#monitor` (B) and the register ABI with `send_done` and direct handoff
(A) in milestone 5; `#writable` (E) and kill-on-overrun in milestone 6; proxy
actors instead of a kernel meta layer (F) in milestone 8.
