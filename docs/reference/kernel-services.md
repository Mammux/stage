# Kernel services

The actors the kernel implements. User code reaches them through
capabilities the root actor hands out, usually attenuated. Every request
with a continuation gets `#ok`, the reply named here, or
`#error(code)`. The same layouts are typed in
`user/protocols/src/domain.rs` (see [protocols.md](protocols.md));
change both together.

## Spawn actor

| Request | Needs | Reply |
|---|---|---|
| `#domain(cpu_ms, pages, kmem_bytes, slice_ms, home_hart+1)` | caps[0] optional banker, caps[1] optional parent domain with SPAWN | `#domain` + a domain capability |
| `#actor(entry, state, bound)` | a domain capability with SPAWN | `#actor` + an actor capability (SEND, GRANT, KILL) |
| `#stop` | an actor capability with KILL | `#ok` |
| `#monitor` | an actor capability | later `#down(reason)` on the continuation, at once if already dead |
| `#grant(ms)` | a domain capability with BANK | adds CPU time and resumes a budget-exhausted domain (unless explicitly suspended) |
| `#suspend` / `#resume` | a domain capability with BANK | explicit suspension between handlers; `#resume` clears only the explicit bit |
| `#context(class, slice_ms)` | a domain capability with BANK | sets the scheduling class (`abi::sched::NORMAL`, `LATENCY`, `BATCH`, `IDLE`) and slice if nonzero |
| `#quiesce` | a domain capability with BANK | suspends the domain and waits until none of its actors is running |
| `#quota(kind, amount)` | a domain capability with BANK | sets a domain quota: `abi::bank::CAPS` limits live capability slots (0 restores the hard limit); `#ok` or `#error(BadCap)` |
| `#kill` | a domain capability with BANK | destroys the domain and its children |
| `#trace(on)` | a domain capability | sets whether the domain's sends are traced |
| `#name` | a domain capability with MAP, the name as payload | `#ok`; what the system monitor calls the domain (12 bytes kept) |
| `#granted(bits)` | a domain capability with BANK | `#ok`; what the root actor granted the program in the domain (`abi::snapshot::grant` bits), for the system monitor |

A badged spawn capability (badge `abi::spawn::ACTORS`, which the root
actor gives every program whose manifest asks for `workers`) may only send `#actor`, `#stop` and
`#monitor`; anything else gets `#error(BadCap)`, so a program can start
actors in its own domain but not make domains or grant CPU.

All `#domain` data words are optional: 0 means the default (no CPU or
page budget, 1 MiB of kernel memory, the boot slice, no home hart).

## Memory actor

Requests name a domain in caps[0] and need MAP on it.

| Request | Extra | Reply |
|---|---|---|
| `#alloc(va, pages, prot)` | | maps zeroed pages (`abi::prot`), charged to the page budget |
| `#load(va)` | payload | copies the payload to `va` (the ELF loader's way of filling segments) |
| `#map_mmio(va)` | caps[1] an MMIO capability | maps the register range and hands the capability back with `#ok` |
| `#phys(va)` | caps[1] the DMA capability | `#phys(address)`: the physical address behind `va` |
| `#alloc_buf(pages)` | | `#buf(address, pages)` + a buffer capability, up to 2,048 pages (8 MiB) |
| `#bufstats` | caps[0] a domain | `#bufstats(owned_pages, mapped_pages)` for that domain |
| `#pages(after)` | caps[0] a domain | `#page(va, flags)` for the next mapped user page above `after`, or `#empty` |
| `#read(va, len)` | caps[0] a domain | `#data` with up to 2 KiB of its memory |
| `#stack(kib)` | | grows each hart's handler stack, up to 48 KiB |
| `#sync` | | replies once everything sent before has been done |
| `#stats` | | `#stats(heap bytes, frames in use, frames, live buffers, pooled envelope bytes)` |
| `#counts` | | actor slots and domains in use |

Through a buffer capability: `#share(rights)` returns a second capability
to the same frames, and `#free` drops one.

## Timer actor

| Request | Effect |
|---|---|
| `#alarm(ticks, bit)` | sets notification `bit` on the requester when it expires |
| `#after(ticks, tag, d0, d1)` | sends `{tag, d0, d1}` to the continuation later; reserved now, so it cannot fail |
| `#now` | replies `#now(time)` |

Ticks are units of the timebase, which the root actor passes on to every
program (`#start`'s data word 0).

## IRQ line actors

One per device interrupt. `#subscribe(bit)` (the continuation names the
subscriber) routes the interrupt to that notification bit. The source is
disabled when it fires and enabled again by `#ack`; `#mask` and
`#unmask` do the same by hand.

## Trace service

`#start`, `#stop` and `#dump` (print every log over the UART),
`#filter(actor, add)` (add or remove an actor in the per-actor filter;
actor 0 clears it; answered `#ok(count)`), and `#snapshot(first, record)`
for the system monitor: answered `#snapshot` with a payload in the
`abi::snapshot` layout (harts, domains from number `first` on, and in
the first part the messages between domains since the last snapshot);
`record` (1) turns recording on if it is off. Only `#snapshot` works
through a badged capability: the others answer `#error(BadCap)` there,
so the root actor can give the monitor app a capability (badge
`abi::snapshot::OBSERVER`) that watches without stopping, dumping,
filtering or clearing the trace. See
[subsystems/trace.md](../subsystems/trace.md).

## Notices from the kernel

| Message | Kind | To | When |
|---|---|---|---|
| `#notify(bits)` | NOTIFY | the actor | notification bits were set |
| `#broken(reason)` | BROKEN | the asker | a reply capability was dropped (`abi::BrokenReason`) |
| `#down(reason)` | REPLY | a monitor | the actor died (`abi::down`: stopped, faulted, overrun, killed) |
| `#writable(slot)` | REPLY | a sender | the target's mailbox drained after a `WANT_WRITABLE` `Full` |
| `#unreferenced` | NOTIFY | the actor | nothing can reach it any more |
| `#exhausted(kind, used)` | | the banker | a budget ran out (`abi::bank`: CPU, PAGES, KMEM) |
| `#fault(kind, actor, addr)` | | the banker | an actor faulted or overran its slice |
