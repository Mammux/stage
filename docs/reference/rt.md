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
* `rt::trace::Tracer(cap).filter(actor, add)` adds or removes an actor
  from the per-actor trace filter (actor 0 clears it), returning the
  filter's actor count; `snapshot(first, record, buf)` copies one part of
  the trace service's `#snapshot` into `buf`, to read with
  `abi::snapshot::Reader` (the system monitor); `Gui::tracer` is the
  capability the root actor gives the monitor app for it (only
  `#snapshot` works through that badged capability).
* `rt::manifest!(workers, timer, window, shells, observe, data,
  dir("www"), service("net"), listen(7000), provide("amqp"))` declares what a disk program needs (any of them, in any
  order); the root actor grants exactly that before `#start`
  ([guide](../guide/writing-programs.md#saying-what-it-needs-the-manifest)).
  `rt::program::Caps` collects every grant with `take(d)`: `gui`,
  `workers`, `data()` (an `Fs` for its own directory) and `dir(i)` (an
  `Fs` for the i-th `dir`, read-only), `service(name)` (the client
  capability of a `service`), `net()`, `amqp()` and `listener()`.
* `rt::program::Workers` collects a program's `#workers` set-up (the
  number of harts, a spawn capability for actors only, its own domain)
  and its `#timer` (the kernel's timer actor) with `take`;
  `start(entry, state)` starts an actor in the program's domain, which
  can run on another hart at the same time (`pprimes`,
  [guide](../guide/writing-programs.md#using-several-harts)). A
  [`Team`](#teams-supervised-actors-in-a-programs-domain-rtteam) starts
  and restarts such actors for you.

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
| `notified(bits)` | waits for notification bits: a kernel `#notify`, or `Executor::notify(bits)` from the actor's own handler (work for idle tasks) |
| `within(timer, ticks, f)` | runs the future `f` for at most `ticks`: its output, or `TimedOut` (an `#after` to the timer, which a disk program with `timer` in its manifest gets as `Workers::timer`) |
| `sleep(timer, ticks)` | waits `ticks` |

An `Asked` that is dropped before its answer (inside a `within` that
timed out) stops waiting; the answer, if it still comes, goes to the
actor's handler like any other unexpected reply, as does the timer's
`#woke` when `f` finished first. Ignore replies you do not recognise.

A `Reply` gives its payload only inside `with_payload(|bytes| ..)`, whose
closure cannot `.await`, or copies it (`copy_payload`, `payload_array`,
`payload_str`), so no slice of the receive page outlives its delivery.
Copy what you need before the next ask: the receive page is overwritten
by the next delivery.

`rt::names` keeps capabilities that arrive in `#grant(name0, name1)`
messages under their names, so a program finds its capabilities by name
rather than by the order they were granted in.

## Actors as traits (`rt::actor!`)

`rt::actor!` writes a protocol as method signatures, in the spirit of
`messages!` but for a protocol between your own actors, where no wire
format exists yet. It is `macro_rules!`, like `messages!`; no proc-macro.

```rust
rt::actor! {
    /// Tests numbers for primality.
    pub actor Sieve {
        client SieveClient;
        fn block(lo: u64, hi: u64, round: u64, trouble: u64) -> (u64, u64, Bytes<PAYLOAD_MAX>);
    }
}

struct Worker;
impl Sieve for Worker {
    fn block(&mut self, lo: u64, hi: u64, round: u64, trouble: u64) -> (u64, u64, Bytes<PAYLOAD_MAX>) { /* .. */ }
}

fn handle(_state: usize, d: &'static Delivery) {
    Worker.serve(d);                       // decode, call, answer; false if not ours
}

// A client, in an rt::exec task:
let (found, next, offsets) = SieveClient(cap).block(lo, hi, round, 0).await?;
```

* **The trait** has each method with `&mut self` and a provided
  `serve(d) -> bool`: a request for one of the methods is decoded, the
  method called and the continuation (if any) answered. Anything else
  returns false, for the actor's own handler (`#down`, notifications,
  other protocols).
* **The client** wraps a capability and has one `async` method per
  method, returning `Result<value, CallError>`: `#broken` (the actor died
  or dropped the request), a failed send and `#error(code)` are errors.
  Capabilities in an answer are kept before it returns.
* **On the wire**: the tag is the method's name (`tag!("block")`); the
  arguments fill the data words, capabilities and payload in order
  ([`protocols::wire`](protocols.md#values-on-the-wire-protocolswire)).
  The answer is `#ok` with the return value packed the same way, or
  `#error(code)` when a method returns `Err(abi::Error)`. A request that
  does not decode is answered `#error(BadAddr)`. Arguments and answers
  that do not fit one message (five words, two capabilities, one payload)
  fail to build.
* Argument capabilities arrive in the receive window: `rt::keep` the ones
  to hold on to. Argument `&[u8]` and `&str` borrow the receive page,
  which is fine as a method runs to completion; answers carry bytes as
  `Bytes<N>`, copied to the client.
* A method answers when it returns, so it cannot wait for another actor.
  Keep such requests out of the trait and answer them from a task with
  `rt::respond`.

## Pure actors (`rt::pure_actor!`)

`rt::pure_actor!` is the stateless, side-effect-free shape of
`rt::actor!`: it generates the same trait, `serve` dispatch and typed
client, but the methods take `&self` and the implementing type must be
zero-sized. Arguments and answers cannot contain capabilities: a
`CapSlot` in either place fails to build. That makes the structural part
of "pure" true by construction; the rest is a contract checked by tests
and review:

* a method's answer depends only on its arguments, with no retained
  state (no `static mut`, caches or tables), and
* it has no external effects: it does not send, log, read the clock or
  random generator, spawn, schedule, or write shared memory. Answering
  the request is the only effect the framework performs.

```rust
rt::pure_actor! {
    /// A stateless checksum service.
    pub actor Checksum {
        client ChecksumClient;
        fn checksum(id: u64, message: &[u8]) -> Result<Bytes<64>, Error>;
    }
}

struct DigestCore; // zero-sized
impl Checksum for DigestCore {
    fn checksum(&self, id: u64, message: &[u8]) -> Result<Bytes<64>, Error> { /* .. */ }
}

fn handle(_state: usize, d: &'static Delivery) {
    DigestCore.serve(d); // decode, call, answer
}
```

A name like `SHA256` travels as its selector (`abi::tag_of`), because a
message has only one payload for the binary message. `user/checksum` is
the example: `run checksum SHA256 hello` starts the actor in the
program's domain, asks it, and prints the SHA-256 or SHA-512 digest. For
a stateful service, keep the mutable state,
capabilities and effects in the actor shell and put its decisions in
pure functions (the same split); the pure core can also be reached
through `rt::pure_actor!` when callers need it as an actor.

## Teams: supervised actors in a program's domain (`rt::team`)

A `Team<N>` starts actors in the program's own domain from its
`Workers`, watches them with `#monitor` and restarts one that dies, one
for one, within a restart limit; past it every member is stopped. It
needs no executor: `handle(d)` turns the spawn actor's answers and the
members' `#down`s into events.

```rust
static mut TEAM: Team<4> = Team::new();

for i in 0..4 {
    team().add(_start, i + 1, Restart::Permanent);  // entry, state
}
team().limit(3, timebase);                           // 3 restarts a second
team().start(&workers)?;
// In the handler, for every delivery:
match team().handle(d) {
    Event::Up(i) => {}                      // team().cap(i) reaches member i
    Event::Down { member, reason, restarting } => {}
    Event::GaveUp { .. } => {}              // every member stopped
    Event::None => {}                       // not the team's
}
```

| Item | What it does |
|---|---|
| `Restart::Permanent`, `Transient`, `Temporary` | restart always; only after a fault or overrun; never |
| `child(entry, state, restart)` | a `const` builder, for a team written out in a `static` |
| `cap(i)`, `is_up(i)`, `restarts(i)` | member `i`'s capability (SEND, GRANT, KILL; it changes on a restart, so look it up each time) |
| `kill(i)` | stop member `i`, which hangs, say; it is restarted per its policy |
| `stop()` | stop every member on purpose; nothing is restarted |
| `pick(most)`, `done(ticket)` | the team as a worker pool: the running member with the fewest requests out, below `most`; a restart invalidates older tickets |
| `lost(ticket)` | the member was found dead (a failed send or `#broken`): pick it no more until it is back |

`Supervisor` is the heavier tool for services with domains of their own;
the two share the restart limit (`supervisor::Limit`).

## Caretakers: revocable capabilities (`rt::caretaker`)

Revoking one capability without killing what it points to, with no kernel
code: a caretaker (`rt::caretaker`) is a forwarding actor in front of a
capability. The grantor creates it in its own domain, hands clients the
caretaker's forward capability (badge `abi::caretaker::FORWARD`, SEND
only) and keeps its revoke capability (badge `REVOKE`, SEND and GRANT,
so it can go to a supervisor). The caretaker forwards one-way requests
with one `send_done`; for an ask it keeps the client's continuation and
forwards with its own, so capability-bearing answers can be wrapped.

`#revoke` through the revoke capability makes the caretaker drop the real
capability and send `#stop` with its own KILL capability to the spawn
actor, passing the revoker's continuation on. The revoker hears `#ok` once
the caretaker is dead. From then on every copy of the forward capability
fails with `Dead`, wherever it went, because the caretaker's slot
generation moved on; nothing has to find them. A request that arrives
between the `#revoke` and the kill is refused with `#error(Dead)` or
breaks with `#broken(Undeliverable)`; it never reaches the target. A
request that is still waiting at the caretaker is refused with
`#error(Dead)` when it is revoked; one-way messages already forwarded
are the target's. The dead caretaker is reclaimed like any other actor.

A client cannot revoke: it cannot re-badge its forward capability, and a
`#revoke` sent through it is forwarded to the target. The caretaker is a
membrane: capabilities returned in an answer (up to two per message, for
example a file-system `#dir` or an actor capability) are kept behind a
new forward badge of the same caretaker, so revoking or retargeting the
caretaker revokes them too. The wrapped table has 16 entries per
caretaker and 8 asks may be in flight. A wrapped capability is forwarded
as an actor capability; other capability kinds are kept and revoked too
but cannot be used as a message target through the membrane. Display
windows, file writers, GPU framebuffers and link registry proxies stay
direct (not wrapped), because kernel `#unreferenced` observes their
lifetime when the client drops them.

```rust
// In the grantor, on an rt::exec task:
let r = rt::caretaker::caretaker(SPAWN, MY_DOMAIN, care_main as u64, &raw mut CARE, real).await?;
give(client, r.forward);
// later:
rt::caretaker::revoke(r.revoke, REPLY_NEW)?;   // answered #ok once it is dead
```

Creating a caretaker waits for it to handle its set-up (`take`), so a
forward capability is only handed out once the caretaker has its target;
a client's first request cannot arrive before the caretaker is ready.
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
`Supervisor::handle`; `Supervisor::up(i)` says whether a child is up and
monitored; a child's `#down` gives `Event::Restart(i)` and the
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
Widgets on top of these are in the toolkit, [ui.md](ui.md).

| Item | What it does |
|---|---|
| `gfx::Canvas` | draws on 32-bit pixels: `fill`, `shade`, `frame`, `line`, `text`, `disc`, `capsule`, `blit`, `view`; each returns its damage |
| `gfx::Draw` | the trait over `Canvas` and `display::Pen`: drawing code written against it draws pixels or records a draw list |
| `gfx::render`, `gfx::cmd_damage` | replay one draw-list command onto a canvas; the damage it makes, from its fields alone |
| `display::Surface`, `Display::window` | a surface (buffer of frames) and a window showing it; `Window::present(frame, damage)` |
| `Display::list_window(w, h, layers, events, queue)` | a list window: the compositor keeps its layers; works through a bridge proxy |
| `ListWindow::pen(k)`, `flush`, `present` | a `Pen` for layer `k` records commands into the `Queue` (a static, 8 KiB); `flush` sends them as `#draw` asks; `present` flushes and shows a layer |

## The network (`rt::net`)

For a disk program whose manifest lists `service("net")`
([guide](../guide/writing-programs.md#using-the-network)).
`Caps::net()` gives a `Net`: the stack through a capability that may only
`#connect` and `#ping`, and the program's own capability for its
connections' events.

| | |
|---|---|
| `Net::ping(ip)` | one ICMP echo: `Some(round trip in µs)`, or `None` after a second |
| `Net::connect(ip, port)` | a TCP connection from an ephemeral port, once the handshake is done: `Conn { cap, badge, ip, port }`; `Dead` after a reset or 31 s, `Full` past 16 connections |
| `Conn::write(bytes)`, `close()`, `release()` | queue bytes (`Full` past 16 KiB unacknowledged), send FIN, drop the capability |
| `event(d)` | a connection event (`Data`, `Sent`, `Closed`) and its connection's badge |
| `Inbox<N>`: `attach(conn)`, `take(d)`, `read(buf)`, `pending()`, `sent()`, `closed()` | keeps one connection's events for a task; `take` gives event credit back, `read` gives the stack room for more bytes (make `N` at least `WINDOW`, 4 KiB) |
| `Ip`, `parse_ip` | an address shown and parsed as `a.b.c.d` |

With `listen(PORT)` in the manifest, `Caps::listener()` gives a
`Listener`:

| | |
|---|---|
| `Listener::listen(credit)` | listen on the manifest's port, with credit for that many `#accepted` |
| `accepted(d)` | an `#accepted` as a `Conn` (in the handler) |
| `Listener::credit(n)` | credit for `n` more `#accepted` |
| `Conn::route(holder)` | send the connection's events to another actor (the stack holds them until then); `Conn::event_credit(n)` and `consumed(n)` give that actor's route and window credit |
| `event_of(d)` | a routed connection's event, whatever badge the holder's capability has |

## The AMQP broker (`rt::amqp`)

For a disk program whose manifest lists `service("amqp")`
([guide](../guide/amqp.md#using-it-from-a-program)). `Caps::amqp()` gives
an `Amqp`: a session of the running `amqpd` (one channel) and the
program's own capability for its events. Errors are `AmqpError::Refused(code)`
(an AMQP reply code), `Full` (the broker's store has no room: try again)
or `Gone`.

| | |
|---|---|
| `declare_queue(name, flags)` | `(messages, consumers)`; flags `QUEUE_PASSIVE`, `QUEUE_EXCLUSIVE`, `QUEUE_AUTO_DELETE`, `QUEUE_DURABLE` (not with exclusive or auto-delete) |
| `declare_exchange(name, kind, passive)`, `declare_exchange_durable(name, kind, passive, durable)`, `delete_exchange`, `delete_queue`, `purge`, `bind(queue, exchange, key)`, `unbind` | as in AMQP; durable exchanges, queues and bindings survive a broker restart |
| `publish(exchange, key, body, mandatory)`, `publish_persistent(exchange, key, body, mandatory)` | sends the body (up to 64 KiB, `MAX_BODY`) in 2 KiB pieces; answers `Published { queues, returned }` once the broker has it, and for a persistent message taken by a durable queue once the snapshot is committed |
| `consume(queue, prefetch, no_ack)` | a consumer number; its messages come to the `Inbox` |
| `cancel(consumer)`, `get(queue)` | `get` answers `Got { tag, length, redelivered, remaining }`, its body coming to the inbox for consumer `GET` |
| `ack(tag, multiple)`, `nack(tag, multiple, requeue)` | one-way; a change to persistent messages in durable queues starts a snapshot in the background |
| `bye()` | end the session; unacknowledged messages go back (and, if persistent in durable queues, the answer waits for the snapshot) |
| `Inbox<N>`: `attach(&amqp)`, `take(d)`, `next(buf)`, `ready()`, `cancelled()`, `ended()` | keeps whole messages for a task; `next` gives credit back for the events a message took. Make `N` `INBOX` (64 KiB and headers), which holds whatever the session may send before it waits |

## Links to other instances (`rt::bridge`)

A bridge (`user/bridge`, see [subsystems/link.md](../subsystems/link.md))
links two Stage instances. Its creator holds a control capability and
uses the client `rt::bridge::Bridge(cap)`: `init().await` waits until
the link is up and answers the peer's name, `why(&mut buf).await` waits
until it is lost and says why, `rekey().await` rekeys the live link in
band, `peer().await` gives a proxy for the
peer's registry,
on which `rt::nameserver::lookup` finds what the peer published, and
`Bridge::stats(cap).await` reads the counters of this bridge or, through
the registry, the peer's. What a lookup returns is a proxy: use it like
the real capability. Asks are answered, or break with `#broken` if the
link is lost; sends to a proxy of a lost link fail with `Dead`.

Two differences from a local capability: a raw one-way send the link's
128 KiB data queue has no room for is dropped (an ask gets
`#error(Full)`; control frames use a separate queue and are never
blocked by data backpressure), and buffer capabilities are refused.
`rt::bridge::Push::new(proxy)` is a credit-aware one-way sender:
`push.send(&msg, payload).await` sends pushes up to 512 messages or
96 KiB, then asks a reserved-tag barrier through the same proxy that the
peer bridge answers in frame order after handing earlier frames on;
`push.flush().await` sends the final barrier. A failed flush means the
link died. `rt::bridge::Proxy` and `bridge_proxy_entry!` are the proxies
themselves, used only by the bridge.
