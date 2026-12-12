# Actor and domain lifecycle

For contributors working on `kernel/src/reclaim.rs`, `actor.rs`, `cap.rs`
and `domain.rs`: how actors and domains end and how their memory comes
back.

## How an actor ends

An actor ends when it faults, overruns its slice, is sent `#stop`
through a KILL capability, ends itself with the `EXIT` flag on `done` or
`send_done`, or when its domain is destroyed. Monitors get
`#down(stopped|faulted|overrun|killed)`, and reply capabilities it held
break with `#broken(HolderDead)`.

## Freeing dead actors

Dead actors are freed and their slots reused, so the 4,096-slot actor
table bounds live actors, not actors per boot.

* A dead actor is unpublished from its slot once no hart runs it and
  handed to `kernel/src/reclaim.rs`, which frees it after every hart has
  passed a quiescent state: the top of its scheduler loop, where it holds
  no actor reference, or sleep in `wfi`.
* The slot remembers why its last actor died, so a late `#monitor` still
  gets the real `#down` reason.
* A full actor table makes `#actor` fail with `Full` instead of a panic.

## Destroying domains

* `#kill` destroys a domain: its actors die, and every capability in its
  table is dropped, kept continuations breaking with
  `#broken(DomainDestroyed)`.
* A destroyed domain refuses `#actor` (`Dead`) and memory requests.
* When the last reference goes, its page table and frames go back through
  the same reclaimer. A hart that sees a space retired switches to the
  kernel's table at the top of its loop (and before sleeping), so a freed
  table is never in a `satp`.
* **Child domains.** The spawn actor's `#domain` takes a parent domain
  (with SPAWN) in caps[1]. Destroying a domain destroys the domains
  created under it first, depth first, so a server that dies takes its
  sessions with it, and a program run from a session dies with the
  session.

## Reclaiming unreferenced actors

An actor that nothing can reach any more ends by itself. This is about
170 lines of kernel code in `actor.rs`, `cap.rs` and `user.rs`.

* **What counts.** Each actor has a reference count. It counts actor
  capabilities with SEND (`cap::ActorCap` adds one when made or copied and
  takes it back when dropped, wherever it is: a domain's table, a receive
  window, an envelope in flight), reply capabilities (`ReplyCap`, from
  `REPLY_NEW` until used or broken), and what the kernel keeps to message
  an actor later (`actor::ActorRef`): a domain's banker, an interrupt
  line's or the console's subscriber, a pending `#alarm` or `#after`, a
  `#writable` waiter. A KILL-only capability cannot reach the actor and
  does not count. Actors the kernel starts itself (the root actor, demo
  actors) get a reference that is never dropped, since the kernel may
  message them by id.
* **The notice.** When a user actor's count drops to zero, the kernel sets
  a flag and wakes it. Once its mailbox is empty, so after everything sent
  through the last capability, the actor gets `#unreferenced` (kind
  `NOTIFY`), unless a reference has been made since. Like notification
  bits it never allocates and is never `Full`. Since every reply, alarm
  and timeout the actor could still be waiting for holds a reference, an
  actor that gets the notice can never receive anything again.
* **In `rt`.** `rt::entry!` (and the caretaker, proxy and name server
  entries) ends the actor on `#unreferenced` with `rt::exit()`. An actor
  that wants to clean up first writes its own entry, checks
  `rt::unreferenced(d)` and calls `rt::exit()` when done.
* Cycles are not collected: an actor that holds a capability to itself,
  or two that hold each other's, live until stopped.

`demo=reclaim` creates 100,000 actors in rounds of 1,000 with heap and
slots back where they were, then destroys 20 domains and gets every frame
back. `demo=unref` checks the counting rules and churns 100,000 workers.
