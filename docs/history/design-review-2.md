# Design review 2 (changes G to M)

The record below was moved from the README unchanged. For how these
mechanisms work today, see the [reference](../reference/) and
[subsystem](../subsystems/) pages.


The second design review ("Stage design review 2: after milestone 8")
proposed changes G to M; the recommended ones were adopted and are being
built one pull request at a time, in this order:

| Step | Change | State |
|------|--------|-------|
| 1 | I: replies marked by the kernel, rights on every capability kind, attenuated boot capabilities | done |
| 2 | H part 1: kept reply capabilities break when their holder dies | done |
| 3 | G: kernel-memory quota per domain | done |
| 4 | J: `rt` executor, `ask`, named capabilities | done |
| 5 | H parts 2–3: domain teardown and actor reclamation | done |
| 6 | K: buffer capabilities for bulk data | done |

**Step 1 (change I).**

* `Delivery::kind` says how a message arrived: `REQUEST` (an actor
  capability), `REPLY` (a reply capability, including `#down`, `#writable`
  and `#after`), `NOTIFY` or `BROKEN`. The kernel sets it, so a capability
  minted with a pending ask's badge can no longer pass for the answer.
  Programs match answers with `d.is_reply(badge)`; the user demo checks
  that a forged `#now` arrives as a request.
* GRANT is the right to copy. A capability with GRANT is copied when sent
  and can be minted; one without GRANT can still be handed over, but it
  moves, and it cannot be minted. Reply and MMIO capabilities always move.
* Domain capabilities carry rights: SPAWN (`#actor`), MAP (every memory
  request) and BANK (`#grant`, `#kill`). A banker's `#exhausted` brings a
  BANK-only capability. DMA capabilities carry GRANT or nothing.
* The root actor gives every client a badged SEND-only capability
  (`boot.rs` `client`), and kernel services and devices with only what the
  client needs (`only`). The shell holds its own domain with SPAWN only, so
  it cannot map memory or raise its budget, and checks that it cannot mint a
  TCP connection's badge from its capability to the stack.

**Step 2 (change H, part 1).** A reply capability moved into a domain's
table with `keep` remembers the actor that kept it. When that actor dies
(fault, overrun, `#stop` or `#kill`), the kernel takes every such
capability out of the table and breaks it with `#broken(HolderDead)`, even
though the domain lives on. Before this, a driver that crashed with
requests in flight (blk keeps one continuation per read) left its callers
waiting forever. The user demo checks it with a second victim that keeps
the root actor's continuation and then faults.

**Step 3 (change G).** Each domain has a kernel-memory quota in bytes
(`abi::bank::DEFAULT_KMEM`, 1 MiB, or `#domain`'s data word 2), next to its
CPU and page budgets. A send pays for its envelope node and payload, and
`REPLY_NEW` for the node it reserves; every envelope records its payer and
gives the bytes back when it is dropped, whoever drops it. Over quota,
`send` fails with `Full` and the banker gets one `#exhausted(KMEM)` until
memory comes back. Replies never fail: their payload is taken even past
the quota, as is a `#writable` waiter, of which the kernel now keeps one
per sender and target; a second `#monitor` of the same actor by the same
watcher is refused with `#error(Full)`. Node and payload allocation on the
send path is fallible, so an exhausted heap is a `Full`, not a panic. The
root domain has no limit. Part 4 of `demo=banker` floods a suspended sink
with 2 KiB payloads from a domain with 64 KiB: 28 sends succeed, the rest
get `Full`, the banker hears once, and when the sink drains all 65,536
bytes come back.

**Step 4 (change J).** `rt::exec` is a per-actor executor with no heap:
up to N tasks of a fixed size, stored type-erased in slots. An actor hands
each delivery to `Executor::deliver` first. `ask(target, msg)` sends with
`REPLY_NEW` at once and returns a future that completes with the `Reply`
(only a delivery the kernel marks as a reply or `#broken` completes it);
`join` waits for two at once; `send_when_ready` sends and, on `Full`,
waits for the one-time `#writable`; `notified(bits)` waits for
notification bits (it has no user yet). The waker carries a pointer to the
task's own wait record, so futures need no globals. `rt::names` keeps
capabilities from `#grant(name0, name1)` messages under their names. The
shell runs every waiting command as a task and finds its capabilities by
name: its 12 badge fields and `crash_seen` bookkeeping are gone (55 uses of
a badge down to 0), and its code is 410 lines instead of 431. The banker
demo's producer is a 15-line task on `send_when_ready`.

**Step 5 (change H, parts 2 and 3).** Dead actors are freed and their
slots reused, so the 4,096-slot table bounds live actors, not actors per
boot. A dead actor is unpublished from its slot once no hart runs it and
handed to `kernel/src/reclaim.rs`, which frees it after every hart has
passed a quiescent state: the top of its scheduler loop, where it holds no
actor reference, or sleep in `wfi`. The slot remembers why its last actor
died, so a late `#monitor` still gets the real `#down` reason. `#kill` now
destroys a domain: its actors die, and every capability in its table is
dropped, kept continuations breaking with `#broken(DomainDestroyed)`. When
the last reference goes, its page table and frames go back through the
same reclaimer; a hart that sees a space retired switches to the kernel's
table at the top of its loop (and before sleeping), so a freed table is
never in a `satp`. A destroyed domain refuses `#actor` (`Dead`) and memory
requests, and a full actor table makes `#actor` fail with `Full` instead
of a panic. `demo=reclaim` creates 100,000 actors in rounds of 1,000 (at
most about 1,000 live at once) with heap and slots back where they were,
then destroys 20 domains and gets every frame back.

**Step 6 (change K).** The memory actor's `#alloc_buf(pages)` (with a
MAP domain capability) takes up to 1,024 frames from the domain's page
budget and answers `#buf(address, pages)` with a buffer capability
(`WRITE`). Every buffer has one address in the buffer region
(`abi::layout::BUF_BASE`), the same in every domain, so pointers into it
need no translation. A buffer is mapped into a domain while the domain
holds a capability to it, in its table or in a handler's receive window
(writable if one has `WRITE`), and `Delivery::cap_addr`/`cap_pages` tell a
receiver where it is. Sending one moves it: the sender's mapping goes, with
a remote TLB fence, before the message leaves, and the receiver's appears
at delivery. `#share(rights)` returns the buffer with a second capability
to the same frames (with at most its rights, `0` for read-only), for a
ring between two domains; `#free` drops a capability, and when the last
one goes the frames return to the frame allocator and the page budget.
The user demo's root actor fills a two-page buffer, sends it to a peer in
the other domain (and a kernel probe confirms it is no longer mapped at
home), gets it back with the peer's sum of every byte and a write of its
own, shares it read-only, and frees it; no buffer is left alive.
