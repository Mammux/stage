# Memory: paging, kernel memory and buffers

For contributors working on `kernel/src/mem/`, `kernel/src/domain.rs`,
`kernel/src/buf.rs` and the memory actor in `kernel/src/services.rs`. The
memory actor's messages are listed in
[reference/kernel-services.md](../reference/kernel-services.md).

## Address spaces

* `boot.S` builds `BOOT_PT` before any Rust runs: an identity map of
  0x8000_0000 (for the jump), a direct map of physical 0..4 GiB at
  `0xFFFF_FFC0_0000_0000`, and the kernel image at
  `0xFFFF_FFFF_8000_0000`, as 1 GiB or 2 MiB pages; the 2 MiB region
  holding the per-hart kernel stacks uses 4 KiB pages so the guard page
  below each stack is unmapped. It turns on Sv39 and jumps to the high
  half; secondary harts do the same from their physical entry point.
* Each domain's root table copies the upper half of `BOOT_PT`, so the
  kernel is mapped everywhere and the identity entry never is. User pages
  are 4 KiB. The user address layout is in `abi::layout`.
* The kernel reads user memory only through the domain's page table,
  never by dereferencing a user pointer. A pointer outside the domain
  gives `BadAddr`.
* A page fault on a page another hart has just mapped (a buffer
  `#alloc`ed into a running domain) is retried after flushing that
  address.

## ASIDs

The ASID width is probed at boot (16 bits on QEMU). ASIDs are assigned
lazily per generation; when they run out the generation is bumped and
each hart flushes its TLB once on its next switch. With 0 bits, every
switch flushes. Unmaps are fenced on all harts with SBI
`remote_sfence_vma_asid`.

## Handler stacks and receive pages

Each domain maps, for every hart, a read-only receive page and a 16 KiB
handler stack with a guard gap below it. The memory actor's
`#stack(kib)` grows a domain's handler stacks up to 48 KiB, charged to
its page budget (ML-KEM in the SSH server needs more than 16 KiB).

## Capability-slot quota

Besides the hard limit of 4,096 slots and the kernel-memory charge for
growing the table, a domain has a live-capability quota set with spawn
`#quota(abi::bank::CAPS, n)` (needs BANK; 0 restores 4,096). Existing
capabilities stay; a new one fails with `Full` once `n` are live. The
kernel tracks the live count in `CapTable`, crediting tickets when a slot
is taken or dropped. `demo=revoke` fills a domain to its limit with mints
and checks the reset.

## Kernel-memory quota

Each domain has a kernel-memory quota in bytes (`abi::bank::DEFAULT_KMEM`,
1 MiB, or `#domain`'s data word 2), next to its CPU and page budgets.

* A send pays for its envelope node and payload, and `REPLY_NEW` for the
  node it reserves. Every envelope records its payer and gives the bytes
  back when it is dropped, whoever drops it.
* Growing a domain's cap table pays for the new slot storage from its
  quota. A reused slot costs nothing, and the storage stays charged until
  the domain goes.
* Over quota, `send`, `keep` and `mint` fail with `Full` and the banker
  gets one `#exhausted(KMEM)` until memory comes back.
* Replies never fail: their payload is taken even past the quota, as is a
  `#writable` waiter, of which the kernel keeps one per sender and
  target. A second `#monitor` of the same actor by the same watcher is
  refused with `#error(Full)`.
* Node and payload allocation on the send path is fallible, so an
  exhausted heap is a `Full`, not a panic. The root domain has no limit.

## Buffer capabilities

Buffers carry bulk data between domains without copying.

* The memory actor's `#alloc_buf(pages)` (with a MAP domain capability)
  takes up to 2,048 frames from the domain's page budget and answers
  `#buf(address, pages)` with a buffer capability (`WRITE`).
* Every buffer has one address in the buffer region
  (`abi::layout::BUF_BASE`), the same in every domain, so pointers into
  it need no translation.
* A buffer is mapped into a domain while the domain holds a capability to
  it, in its table or in a handler's receive window (writable if one has
  `WRITE`). `Delivery::cap_addr` and `cap_pages` tell a receiver where it
  is.
* Sending one moves it: the sender's mapping goes, with a remote TLB
  fence, before the message leaves, and the receiver's appears at
  delivery.
* `#share(rights)` returns the buffer with a second capability to the
  same frames (with at most its rights, `0` for read-only), for a ring
  between two domains. `#free` drops a capability; when the last one goes
  the frames return to the frame allocator and the page budget.
* Each domain tracks buffer pages it paid for (`buf_owned`) and buffer
  pages currently mapped into it (`buf_mapped`); memory `#bufstats` with
  a MAP domain capability answers `(owned, mapped)`.
* The `ring` crate is a small general SPSC ring over a shared buffer: one
  header page and eight data pages, 32 slots of up to 1 KiB, with atomic
  head/tail/close words. The producer copies each message once into a
  slot; the consumer peeks, reads the slot in place and advances the head.
  `ring::PAGES` is 9, so a domain allocates and shares a 9-page buffer for
  one ring. `demo=user` runs a ring between the root and victim domains
  and checks `#bufstats`; the network stack's socket and frame rings
  (`sockring`) are separate and larger, tuned for TCP shards
  ([network.md](network.md)).

## Checkpoint and restore

Spawn `#quiesce(domain)` sets the explicit suspension bit and waits until
no actor of the domain is `Running`. Memory `#pages(after)` walks mapped
user pages in ascending address order, `#read(va, len)` returns up to
2 KiB of a page, and `#load(va)` writes it back. `demo=checkpoint` uses
these to freeze a `migrant` domain, copy its mapped pages (below the
handler stacks) into a buffer, kill the domain, load the same ELF into a
fresh domain, write the pages back before `#start`, and continue the
program's state. The mechanism is page-level and assumes the restored
domain has the same ELF mapping; capability tables, mailboxes, timers and
link questions are not serialized, and migration over a link is not yet
wired to it.
