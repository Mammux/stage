# The `rt` runtime

For anyone writing user programs. `user/rt` is the runtime every user
program links: system call wrappers, handler entry, an executor for
`async` code, and the patterns that need no kernel support (caretakers,
supervisors, a name server, proxies). The typed clients built on it are
in [protocols.md](protocols.md).

## Basics

* `rt::entry!(name, f)` exports a handler entry `name` that calls
  `f(state, d)` and then `done`. It ends the actor on `#unreferenced`.
* `rt::send`, `send_buf`, `send_done`, `keep`, `mint`, `drop_cap`, `done`
  and `exit` wrap the [system calls](syscalls.md). `send_or_wait` sets
  `WANT_WRITABLE`.
* `rt::println!` writes to the kernel console through `debug`; programs
  started from the shell write to their terminal with the typed
  `Console` client instead.
* `rt::time()` reads the timebase; `rt::unreferenced(d)` tells an actor
  that wants to clean up first that it is unreachable.
* `rt::calendar::civil(unix_seconds)` breaks a time down into date, weekday
  and time of day; `now_ns(epoch_ns, timebase)` is the wall clock for a
  program given the epoch in `#clock` (`rt::program::Gui`).
* `rt::trace::Tracer(cap).snapshot(first, record, buf)` copies one part
  of the trace service's `#snapshot` into `buf`, to read with
  `abi::snapshot::Reader` (the system monitor); `Gui::tracer` is the
  capability the root actor gives the monitor app for it.
* `rt::program::Workers` collects a program's `#workers` set-up (the
  number of harts, a spawn capability for actors only, its own domain)
  with `take`; `start(entry, state)` starts an actor in the program's
  domain, which can run on another hart at the same time (`pprimes`,
  [guide](../guide/writing-programs.md#using-several-harts)).

## The executor (`rt::exec`)

A per-actor executor with no heap: `Executor<N, S>` holds up to `N` tasks
of at most `S` bytes, stored type-erased in slots. An actor hands each
delivery to `Executor::deliver` first; `spawn` starts a task (and panics
if the future is larger than `S`).

| Function | What it does |
|---|---|
| `ask(target, msg)` / `ask_buf` | sends with `REPLY_NEW` at once and returns a future that completes with the `Reply` (only a delivery the kernel marks as a reply or `#broken`) |
| `call(target, msg)` / `call_buf` | `ask`, turning `#broken` and `#error(code)` into a `CallError` (convertible to a kernel `Error` with `?`) |
| `join(a, b)` | waits for two futures at once |
| `send_when_ready(target, reply, msg, buf)` | sends and, on `Full`, waits for the one-time `#writable` |
| `notified(bits)` | waits for notification bits |

A `Reply` gives its payload only inside `with_payload(|bytes| ..)`, whose
closure cannot `.await`, or copies it (`copy_payload`, `payload_array`,
`payload_str`), so no slice of the receive page outlives its delivery.
Copy what you need before the next ask: the receive page is overwritten
by the next delivery.

`rt::names` keeps capabilities that arrive in `#grant(name0, name1)`
messages under their names, so a program finds its capabilities by name
rather than by the order they were granted in.

## Caretakers: revocable capabilities (`rt::caretaker`)

Revoking one capability without killing what it points to, with no kernel
code: a caretaker (`rt::caretaker`) is a forwarding actor in front of a
capability. The grantor creates it in its own domain, hands clients the
caretaker's forward capability (badge `abi::caretaker::FORWARD`, SEND
only) and keeps its revoke capability (badge `REVOKE`, SEND and GRANT,
so it can go to a supervisor). The caretaker forwards every request with
one `send_done`, passing the receive window along, so transferred
capabilities and the client's continuation reach the target and the
target answers the client directly.

`#revoke` through the revoke capability makes the caretaker drop the real
capability and send `#stop` with its own KILL capability to the spawn
actor, passing the revoker's continuation on. The revoker hears `#ok` once
the caretaker is dead. From then on every copy of the forward capability
fails with `Dead`, wherever it went, because the caretaker's slot
generation moved on; nothing has to find them. A request that arrives
between the `#revoke` and the kill is refused with `#error(Dead)` or
breaks with `#broken(Undeliverable)`; it never reaches the target. A
request forwarded before the revocation is the target's and is answered
as usual. The dead caretaker is reclaimed like any other actor.

A client cannot revoke: it cannot re-badge its forward capability, and a
`#revoke` sent through it is forwarded to the target. Not transitive yet:
capabilities that come back through a caretaker are not wrapped (a
membrane can come later).

```rust
// In the grantor, on an rt::exec task:
let r = rt::caretaker::caretaker(SPAWN, MY_DOMAIN, care_main as u64, &raw mut CARE, real).await?;
give(client, r.forward);
// later:
rt::caretaker::revoke(r.revoke, REPLY_NEW)?;   // answered #ok once it is dead
```

A grantor that hands the same caretaker to many clients asks for a
forward capability with GRANT (`caretaker_giving(..., SEND | GRANT)`),
keeps it, and gives each client `mint(forward, 0, SEND)`: the copies keep
the `FORWARD` badge, which `mint` cannot change.

In `demo=shell` the root actor puts a caretaker in front of the file
system and gives the shell only its forward capability; `ls` goes through
it. `revoke` asks the root actor to revoke it; the next `ls` fails with
`Dead`, while `run hello`, which reads the disk through the root actor's
own capability, still works. `demo=revoke` checks the edge cases (see
[demos.md](demos.md)), and `demo=bench` measures the extra hop: about 5–6 µs on top
of a 23 µs cross-domain round trip, one more delivery and handler, in the
server's domain, so no extra `satp` switch.

## Supervision and the name server

Restarting crashed services, with no new kernel mechanism: an
Erlang-style supervisor (`rt::supervisor`) and a name server
(`rt::nameserver`), both in `rt`, both built on `#monitor`/`#down`,
domain teardown and the `rt::exec` executor.

**Name server.** An actor in its creator's domain, with two
capabilities told apart by badge: `abi::names::REGISTER` (for
supervisors: `#register(name)` with an actor capability that has GRANT,
`#unregister`) and `LOOKUP` (`#lookup(name, wait)`, `#list`; clients get
SEND-only copies). A lookup answers `#found` with a SEND-only copy of the
capability, so a client can neither copy nor re-badge it, or `#none`;
with `wait` it is answered at the next registration of that name. The
server monitors every actor it registers and forgets the entry on
`#down`. A client whose send fails with `Dead` looks the name up again.

**Supervisor.** Bookkeeping that an actor keeps next to its executor,
with the actor's own `async` start function per child (starting a
program is a conversation: a domain, its pages, an actor, setup
messages). `rt::supervisor::start` runs it and adopts the child: it
monitors the child's actor and publishes the child's client capability
under its label in the name server. Every delivery goes to
`Supervisor::handle`; a child's `#down` gives `Event::Restart(i)` and the
actor runs `start` for that child only (one for one). More than
`intensity` restarts within `period` gives `Event::GaveUp`: every name is
withdrawn and every child stopped. A child with a domain of its own gets
a fresh one on each restart; the old domain is destroyed (`#kill`) only
once the new incarnation is up, so a restarted driver has reset its
device before the old DMA pages are freed.

```rust
static mut SUP: Supervisor<2> = Supervisor::new(["blk", "fs"]);
sup().configure(SPAWN, names.register, 3, 10 * timebase);  // 3 restarts in 10 s
rt::supervisor::start(sup, BLK, start_child).await?;       // start, monitor, publish
// in the handler, after exec.deliver(d):
match sup().handle(d) {
    Event::Restart(i, _) => { exec().spawn(restart(i)); }   // start(sup, i, start_child) again
    Event::GaveUp(..) => { /* report, or end and let our supervisor see it */ }
    Event::None => {}
}
```

In `demo=shell` the root actor supervises the block driver and the file
system (3 restarts in 10 s). The file system gets a name server lookup
capability instead of a block driver capability and finds `blk` by name;
when a read fails with `Dead` it keeps the request, looks `blk` up again
with `wait` and sends it to the new driver. The shell keeps reaching the
file system through its caretaker (direction 10): the start function
points the caretaker at each new file system with `#retarget`. `crash
blk` and `crash fs` in the shell ask the root actor to make the service
fault (through the unbadged capability only the supervisor holds); it
answers once the service is back, and the next `ls` and `run hello` work
without a reboot. `names` lists the name server's entries.

## Proxies (`rt::proxy`)

A proxy stands between clients and a target;
clients hold a capability to the proxy and cannot tell. Forwarding passes
the receive-window slots straight into the proxy's own send, so transferred
capabilities and the client's continuation go along and the target answers
the client directly. `rt::proxy_entry!` makes a handler that runs a proxy
struct whose address is the actor's state.

* `Monitor` forwards everything and sends its observer
  `#observed(badge, tag, data0, data1)`, without the capabilities.
* `Intention` checks a precondition (`fn(&Delivery) -> bool`) and forwards,
  or answers the client with `#violation(tag, data0)` and logs it.
* `Scheduler<N>` lets at most `limit` requests be open at the target, with
  its own continuations, and holds the rest (capabilities kept, payloads up
  to 256 bytes copied) in arrival order. Answers go back to each client's
  continuation. `limit = 1` is a serializer.

`demo=proxy` puts each in front of a server in one domain: the observer sees
all three requests, `#add(500, 1)` is rejected, and five requests sent at
once to a slow server (it keeps each continuation and answers later) reach
it one at a time and are answered in order.

## Drawing and windows (`rt::gfx`, `rt::display`)

How the GUI works is in [subsystems/gui.md](../subsystems/gui.md).

| Item | What it does |
|---|---|
| `gfx::Canvas` | draws on 32-bit pixels: `fill`, `shade`, `frame`, `line`, `text`, `disc`, `capsule`, `blit`, `view`; each returns its damage |
| `gfx::Draw` | the trait over `Canvas` and `display::Pen`: drawing code written against it draws pixels or records a draw list |
| `gfx::render`, `gfx::cmd_damage` | replay one draw-list command onto a canvas; the damage it makes, from its fields alone |
| `display::Surface`, `Display::window` | a surface (buffer of frames) and a window showing it; `Window::present(frame, damage)` |
| `Display::list_window(w, h, layers, events, queue)` | a list window: the compositor keeps its layers; works through a bridge proxy |
| `ListWindow::pen(k)`, `flush`, `present` | a `Pen` for layer `k` records commands into the `Queue` (a static, 8 KiB); `flush` sends them as `#draw` asks; `present` flushes and shows a layer |

## Links to other instances (`rt::bridge`)

A bridge (`user/bridge`, see [subsystems/link.md](../subsystems/link.md))
links two Stage instances. Its creator holds a control capability and
uses the client `rt::bridge::Bridge(cap)`: `init().await` waits until
the link is up and answers the peer's name, `why(&mut buf).await` waits
until it is lost and says why, `peer().await` gives a proxy for the
peer's registry,
on which `rt::nameserver::lookup` finds what the peer published, and
`Bridge::stats(cap).await` reads the counters of this bridge or, through
the registry, the peer's. What a lookup returns is a proxy: use it like
the real capability. Asks are answered, or break with `#broken` if the
link is lost; sends to a proxy of a lost link fail with `Dead`.

Two differences from a local capability: a one-way send the link has no
room for is dropped (an ask gets `#error(Full)`), so a stream should
close every window of sends with an ask; and buffer capabilities are
refused. `rt::bridge::Proxy` and `bridge_proxy_entry!` are the proxies
themselves, used only by the bridge.
