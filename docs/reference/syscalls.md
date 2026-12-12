# System calls

For anyone writing user code without `rt`, or changing the kernel's
system call path (`kernel/src/user.rs`, `abi::syscall`). Most programs use
the wrappers in `rt` instead (`rt::send`, `rt::keep`, ...).

## Handler entry

A user handler is called with `a0` = its state pointer and `a1` = a
pointer to the `Delivery` record in the hart's receive page. The record
holds the message, its badge, its kind (`abi::kind`), the receive window
and, if any, the payload at `PAYLOAD_OFFSET` (up to `PAYLOAD_MAX` =
2,048 bytes). The handler must end with `done` or `send_done`.

## The seven calls

System calls use `ecall`. `a7` bits 0 to 7 hold the number and bits 8 to
15 the flags. The result is in `a0` (0 or a negative error), with a
second value in `a1` where noted.

| # | Call | Arguments | Result |
|---|---|---|---|
| 0 | `send` | `a0` target slot, `a1` reply slot (`NO_CAP`, `REPLY_NEW` or a slot), `a2` tag, `a3`-`a6` and `t0` the five data words, `t1` two capability slots (low and high 32 bits), `t2`/`t3` optional payload pointer and length | `a1` = the new reply badge with `REPLY_NEW` |
| 1 | `send_done` | as `send` | does not return: the handler ends |
| 2 | `done` | none | does not return |
| 3 | `keep` | `a0` a receive-window slot | `a0` = the cap-table slot it moved to |
| 4 | `mint` | `a0` slot, `a1` badge, `a2` rights | `a0` = the new slot (needs GRANT) |
| 5 | `drop` | `a0` slot | 0 |
| 6 | `debug` | `a0` pointer, `a1` length | prints the bytes on the kernel console |

Receive-window slots are named `abi::window(0)` to `window(2)` and are
valid only until the handler ends.

## Flags

| Flag | On | Meaning |
|---|---|---|
| `WANT_WRITABLE` (1 << 8) | `send`, `send_done` | if the send fails with `Full`, register for one `#writable` |
| `EXIT` (1 << 9) | `done`, `send_done` | end the actor with the handler, as `#stop` would |

## Errors

| Error | Code | When |
|---|---|---|
| `BadCap` | -1 | empty or forged slot, or a capability without the needed right |
| `Dead` | -2 | the target is gone (its slot generation moved on) |
| `Full` | -3 | the target's mailbox is full, or the sender's domain is over its kernel-memory quota |
| `BadAddr` | -4 | a pointer outside the caller's domain |

Every slot is checked before anything moves, so a failed send leaves the
caller's capabilities as they were. Capabilities with GRANT are copied
when sent; all others move.
