# User mode, delivery and reply capabilities

For contributors working on `kernel/src/user.rs`, `user.S`, `cap.rs` and
`domain.rs`. The system call table is in
[reference/syscalls.md](../reference/syscalls.md); the concepts are in
[reference/concepts.md](../reference/concepts.md).

## Entering a handler

* A **user actor** is an ordinary actor whose behaviour enters U-mode.
  Each delivery calls the handler afresh with `a0` = state pointer and
  `a1` = the `Delivery` in the receive page; the handler ends with `done`
  or `send_done`.
* `enter_user` saves the kernel context in the hart's `UserFrame` and
  returns to the scheduler like a longjmp when the handler ends.
* User code is built for `riscv64imac` (no FP registers to save) by
  `kernel/build.rs`. The root actor is loaded as a flat image whose
  `ImageHeader` lists the handler entries; every other program is an ELF
  file loaded by the root actor (see [boot.md](boot.md)).
* The kernel keeps the page table of the last user handler loaded, so
  consecutive handlers of one domain cost no `satp` switch.

## Delivery

* The kernel writes a `Delivery` record into the receive page: the
  message, its badge, the receive window and a `kind` that the kernel
  sets: `REQUEST` (sent through an actor capability), `REPLY` (through a
  reply capability, including `#down`, `#writable` and `#after`), `NOTIFY`
  or `BROKEN`. A capability minted with a pending ask's badge therefore
  cannot pass for the answer; programs match answers with
  `d.is_reply(badge)`.
* **Payloads.** `send` with `t2`/`t3` copies up to 2 KiB into the
  envelope; the receiver finds it at `PAYLOAD_OFFSET` in its receive page
  (`Delivery::payload`).
* **Capabilities are installed at delivery.** Transferred capabilities and
  the reply capability travel in the envelope and land in the hart's
  three-slot receive window (`abi::window(i)`). `keep` moves one into the
  cap table, and whatever is left is dropped when the handler ends.
* Every slot is checked before anything moves, so a failed send leaves
  the caller's capabilities as they were.

## Reply capabilities and `#broken`

* A reply capability owns a mailbox node reserved when the request is
  made (`REPLY_NEW` returns its badge), so the reply never allocates and
  never fails with `Full`. Kernel actors use the same mechanism through
  `Ctx::send(target, Some(me), msg)` and `Ctx::reply`.
* If a reply capability is dropped unused, the node is delivered as
  `#broken(reason)` with the capability's badge: `Dropped` (dropped, or
  not kept by `done`), `HolderDead` (the holder died while holding it),
  `DomainDestroyed`, or `Undeliverable` (the request was still queued
  when the receiver died).
* A reply capability moved into a domain's table with `keep` remembers
  the actor that kept it. When that actor dies (fault, overrun, `#stop`
  or `#kill`), the kernel takes every such capability out of the table and
  breaks it with `#broken(HolderDead)`, even though the domain lives on.
  So a driver that crashes with requests in flight does not leave its
  callers waiting.
* A fault kills only the faulting actor; its queued requests break, its
  domain stays.

## Rights

* GRANT is the right to copy. A capability with GRANT is copied when sent
  and can be minted; one without GRANT can still be handed over, but it
  moves, and it cannot be minted. Reply and MMIO capabilities always
  move.
* Domain capabilities carry SPAWN (`#actor`), MAP (every memory request)
  and BANK (`#grant`, `#kill`). DMA capabilities carry GRANT or nothing.
* The root actor gives every client a badged SEND-only capability
  (`boot.rs` `client`), and kernel services and devices with only what
  the client needs (`only`).
