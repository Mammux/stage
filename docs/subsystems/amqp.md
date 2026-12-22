# The AMQP broker

For contributors working on `amqp/` (the `stage-amqp` crate) and
`user/amqpd`. How to connect a client is in
[guide/amqp.md](../guide/amqp.md); the messages are in
[reference/protocols.md](../reference/protocols.md#the-amqp-broker); the
design and its steps are in the AMQP design document
([history/design-docs.md](../history/design-docs.md)). What it leaves
out is in [TODO.md](../../TODO.md#amqp).

`amqpd` is a disk program: `run amqpd &` starts an AMQP 0-9-1 broker on
TCP port 5672, in memory only. Its manifest says what it may have:

```rust
rt::manifest!(workers, timer, data, listen(5672), provide("amqp"));
```

`listen(5672)` lets it listen on that one port (no other program may);
`provide("amqp")` makes it the program root asks for sessions when it
starts a program whose manifest says `service("amqp")`.

## Actors

One domain, 34 actors, all started by the main actor as one
`rt::team::Team` (restarted one for one, at most 5 restarts in a second):

```
                 tcpip shard 0
          #accepted |      | routed events (#data, #sent, #closed)
                    v      v
  root --#session--> main ----#take----> connection actors 1..16
                      |  \                     |  ^
                      |   \---#open---> session actors 17..32
                      |                  |  ^  |  ^
                      v                  v  |  v  |  Request / Answer,
                    broker <-----------------------  FromBroker
```

* The **main actor** (state 0) reads `data/amqpd/users`, starts the team,
  listens with credit for 16 `#accepted`, and hands each new connection
  to a free connection actor: `#take(badge, ip, port, timebase)` with the
  connection capability first, then `#route` to that actor, so the take
  is in its mailbox before any event. `#take` is answered when the
  connection ends. It ticks the connection actors every 250 ms (for
  heartbeats) and answers root's `#session` asks.
* The **broker actor** (member 0) owns every exchange, queue, binding,
  consumer and unacknowledged message: one `amqp::broker::Broker`. The
  others ask it through capabilities badged with their owner number
  (`OWNER | i`); it answers and sends them deliveries.
* **Connection actors** (members 1 to 16) each speak AMQP with one
  client: they parse frames, ask the broker one thing at a time, and
  write methods and messages back. They are plain state machines, not
  `rt::exec` tasks.
* **Session actors** (members 17 to 32) each serve one Stage program
  (below).

## Message bodies

Bodies never travel in messages. They live in one static
`amqp::store::Store` of 2,048 chunks of 2 KiB (4 MiB) that every actor of
the domain shares: a lock-free free list (a Treiber stack with
generation-tagged links, checked with loom) and a chain of chunks per
message. The first chunk holds the length, exchange, routing key and
properties; the body follows across the chain. Actors pass a `Handle`
(chunk index and generation), so a stale handle is noticed.

A connection actor takes every chunk a message needs when its content
header arrives (all or none), fills them from body frames, and hands the
handle to the broker with `#publish`. The broker counts the queues that
hold a message and frees it when the last one lets go (ack, nack without
requeue, purge, delete). A publisher whose message does not fit says
`#stalled` and stops reading; the broker sends `#room` once a whole
largest message fits again, so a full store holds publishers back
instead of dropping. The largest body is 64 KiB.

If the broker actor dies, the main actor stops the connection and session
actors; when the broker comes back, its `#init` calls `Broker::clear`
(which frees every message still in a queue or unacknowledged) and the
`#wire` messages reset the restarted connection and session actors, so
the store's chunks come back without restarting `amqpd`.

Large statics must be all zero bytes, or they land in `.data` and in the
program file: `Broker::new` and the connection and session tables are
`MaybeUninit::zeroed` and set up in place.

## Flow control

Every queue in the chain has credit, so nothing is dropped:

* **Prefetch is credit.** A consumer gets at most its prefetch count of
  unacknowledged messages (256 if it set none); the broker keeps the rest.
* **The broker's window.** It sends an owner at most 256 deliveries before
  the owner says it has `#written` them, and keeps delivering in
  `#more` runs of 64 so no handler run is long.
* **TCP.** A connection actor writes at most 16 KiB the stack has not
  acknowledged (`#sent`) and grants receive window with `#read` as it
  consumes frames; it returns route credit in batches of 16.
* **Events to programs.** A session sends at most 32 events before the
  program gives credit back.

## AMQP subset

Connection: PLAIN login against `data/amqpd/users` (`NAME PASSWORD` per
line; `guest guest` when there is no file), tune (frame max 4,096,
heartbeat 60 s offered), up to 16 channels. Exchanges: `direct`,
`fanout`, `topic` (with `*` and `#`), the default exchange and the
`amq.*` ones. Queues: exclusive, auto-delete, server-named, passive
declare, purge, delete with `if-unused`/`if-empty`. Basic: `qos`
(count only), `consume`, `cancel`, `publish` with `mandatory`
(`basic.return` 312), `get`, `ack`, `nack`, `reject`, `recover`.
`confirm.select` numbers every publish. Arguments tables are read and
ignored. Unacknowledged messages go back to their queues, in tag order,
when a channel or connection closes. Heartbeats: a connection silent for
two intervals is closed. `immediate` and a non-zero prefetch size are
refused with 540.

## Stage-native clients

A program whose manifest says `service("amqp")` gets a session:

1. Root runs `amqpd` (manifest `provide("amqp")`) and keeps a capability
   to its main actor, badged `PROVIDER`; the last program run with
   `provide amqp` wins.
2. When root starts the program, it asks that capability
   `#session(program)` with a capability to the program (badge
   `SERVICE_EVENTS`, SEND and GRANT). If no `amqpd` runs, or it has
   died, root does not start the program:
   `root: run NAME: service amqp not running`.
3. The main actor picks a free session actor, watches the program
   (spawn `#monitor`), sends the session `#open` and answers root with a
   SEND-only capability to the session, badged
   `CLIENT | number << 8 | session`. Root hands it on as
   `Setup::Service`, and the monitor's `granted` column shows `amqp`.
4. The session opens channel 1 at the broker under its own owner number
   and serves `protocols::amqp::Session`: declares and binds go to the
   broker with the program's continuation, so the broker answers the
   program itself; `#publish(length)` begins a message in the store and
   the `#body` pieces after it fill it; deliveries go out as `#delivery`
   with the first 2 KiB and `#part` with the rest, copied from the
   store. A `#get`'s body comes the same way, for consumer `GET`.
5. When the program says `#bye`, dies (the main actor's monitor fires
   and it sends the session `#end`) or an event finds it gone, the
   session says `#bye` to the broker, which puts unacknowledged messages
   back, and answers `#open`.

`rt::amqp` is the client and `user/amqpcat` the example
([reference/rt.md](../reference/rt.md#the-amqp-broker-rtamqp)).

## The network stack's part

`listen PORT` in a manifest (ports from 1024 that no system service
uses) makes root grant a stack capability badged
`PROGRAM_BADGE | LISTEN_BADGE | port << 32 | n`: it may `#listen` and
`#credit` on that port only, besides `#connect` and `#ping`. A program
listener's connections send no events until they are `#route`d; events
that arrive before are held and go out with the route. The stack also
sends a window update once less than half its window is left
unadvertised, rather than waiting for the delayed ACK; before that a
fast publisher stalled for ~100 ms at a time.

## Where the build differs from the design

* The crate is `amqp/` (package `stage-amqp`) and holds the store and
  the broker core as well as the codec.
* `listen(PORT)` allows any port from 1024 that no system service uses,
  not a list of ports.
* Connection actors are a pool of 16 started once (`Restart::Permanent`)
  and handed connections with `#take`, not one temporary actor per
  connection; they are state machines, not `rt::exec` tasks. Heartbeats
  run on the main actor's 250 ms tick.
* The stack holds a program listener's events until the connection is
  routed, and sends window updates early (above); neither was planned.
* `provide NAME` is a manifest need of its own, so root knows which
  program to ask for sessions.
* A program publishes with `#publish(length)` first and the `#body`
  pieces after it (the design had the body first), so the session can
  take the store's chunks before the bytes come; a `#get`'s body comes
  as a `#delivery` for consumer `GET`, and `#part` carries the tag.
* Prefetch is per consumer; messages go back to a queue in tag order;
  arguments tables are ignored.

## Tests

* `cargo test-host` runs the crate's tests (codec, topic matching,
  store, broker); `RUSTFLAGS="--cfg loom" cargo test --target
  host-tuple -p stage-amqp --release` checks the free list.
* `cargo xtask test --args "demo=net amqp"` runs `amqpd` and drives it
  with a host client (`xtask/src/amqp.rs`) and `amqpcat`; the checks and
  numbers are in [reference/demos.md](../reference/demos.md).
