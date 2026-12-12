# Concepts

For anyone writing programs for Stage or reading its code. This page
defines the terms the rest of the documentation uses, as they are built
today. The design document explains why they are this way (see
[history/design-docs.md](../history/design-docs.md)).

## Actors and messages

Stage's only computational primitive is sending a message to an actor,
after Hewitt, Bishop and Steiger (1973).

* An **actor** has a mailbox, a handler and a state pointer. Each message
  runs the handler once, to completion; the handler ends with `done` (or
  `send_done`). There are no threads and no blocking calls: waiting means
  ending the handler and being called again when the answer arrives.
* A **message** (`abi::Message`) is a tag, five 64-bit data words and up
  to two capabilities, all passed in registers. A message may also carry
  a payload of up to 2 KiB, copied into the envelope. Tags are written
  `#name` in these docs and `tag!("name")` in code (a hash of the name).
* A **mailbox** is bounded. A send to a full mailbox fails with `Full`
  rather than blocking; see flow control below.
* **Kernel actors** (spawn, memory, timer, IRQ lines, trace, the kernel
  console) are implemented in the kernel but addressed like any other
  actor. **User actors** run in U-mode inside a domain.

## Capabilities

* A **capability** is an unforgeable reference held in a slot of a
  domain's cap table, named by its slot number (`CapSlot`). A program can
  only send to actors it holds a capability for.
* A **badge** is a 64-bit word stamped on a capability when it is minted;
  the receiver sees it with every message sent through that capability.
  Servers use badges to tell clients apart. Badges you mint must set bit
  63; the kernel's reply badges carry the hart id in bits 56 and up.
* **Rights** (`abi::rights`): SEND, GRANT (the right to copy: a capability
  with GRANT is copied when sent and can be minted; without it, it moves),
  KILL, and for domain capabilities SPAWN, MAP and BANK. Buffer
  capabilities have WRITE.
* Capabilities sent with a message arrive in the receiver's three-slot
  **receive window**; `keep` moves one into the cap table, and the rest
  are dropped when the handler ends.
* Kinds of capability: actors, reply capabilities, domains, buffers, MMIO
  register ranges, IRQ lines, DMA.

## Asking and answering

* A **reply capability** (continuation) lets its holder answer one
  request, once. A sender asks for one with `REPLY_NEW`; the kernel
  reserves the answer's envelope then, so a reply never fails.
* Each delivery has a **kind** set by the kernel: `REQUEST`, `REPLY`,
  `NOTIFY` or `BROKEN`. Only a delivery through a reply capability is a
  reply, so an answer cannot be forged.
* **`#broken(reason)`** arrives instead of the answer if the reply
  capability is dropped (`Dropped`), its holder dies (`HolderDead`), its
  domain is destroyed (`DomainDestroyed`) or the request never reached a
  live receiver (`Undeliverable`). A request therefore always gets
  exactly one answer.
* **`#monitor`** an actor through the spawn actor to get `#down(reason)`
  when it dies: `stopped`, `faulted`, `overrun` or `killed`.

## Domains

* A **domain** is an address space plus a cap table. Every user actor
  lives in one; several actors may share a domain. A fault kills only the
  faulting actor.
* Domains have **budgets**: CPU time, pages, kernel memory, and a handler
  **slice** (20 ms by default) after which a running handler is killed. A
  **banker** actor hears when a budget runs out and decides whether to
  grant more or kill the domain.
* A domain may be created under a parent domain; destroying the parent
  destroys its children first.

## Notifications and flow control

* **Notification bits.** Interrupts and alarms set bits in an actor's
  notification word instead of sending messages; the actor gets one
  `#notify(bits)`. This never allocates and never fails.
* **`#writable`.** A send flagged `WANT_WRITABLE` that fails with `Full`
  gets one `#writable` when the target's mailbox has drained to half.
* **Credit.** Services that stream (the TCP/IP stack, the SSH server) give
  each client a number of messages it may have outstanding and take them
  back as it consumes them.
* **`#unreferenced`.** An actor that nothing can reach any more is told so
  once its mailbox is empty, and `rt` ends it.

## Patterns built in user space

These need no kernel support and live in the `rt` crate
([rt.md](rt.md)):

* **Caretaker**: a forwarding actor in front of a capability, so the
  grantor can revoke it later.
* **Supervisor** and **name server**: restart crashed services and find
  them by name.
* **Proxies**: monitor, intention (precondition check) and scheduler
  (serializer) actors that sit between a client and a server unseen.

## Glossary

| Term | Meaning |
|---|---|
| ask | Send a request with `REPLY_NEW` and wait for its reply |
| continuation | A reply capability |
| envelope | A queued message in a mailbox node |
| hart | A RISC-V hardware thread (a core, on QEMU `virt`) |
| root actor | The first user actor; it boots the system and holds the device capabilities |
| shard | One instance of the TCP/IP stack, one per hart |
| slice | The longest a single handler run may take |
| `rt` | The user-space runtime crate (`user/rt`) |
