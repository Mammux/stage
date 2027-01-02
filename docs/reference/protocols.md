# Typed protocols

For anyone writing a program or a service in user space. The messages
between user actors are written down as typed tables in `user/protocols`
(the `stage-protocols` crate), following the design doc's "Typed
protocols" section. The crate holds only the tables and depends on `abi`
alone, so its codecs are tested on the host. `rt` depends on it: rt's own
services (name server, caretakers, supervisor, proxies) speak through its
tables, and the typed clients live in `rt` next to the executor they need
(`rt::fs`, `rt::console`, `rt::program`, `rt::domain`, each re-exporting
its tables). `rt::protocols` re-exports the crate, so a program depends on
`rt` alone. Kernel service messages are listed in
[kernel-services.md](kernel-services.md); the executor that clients run
on is in [rt.md](rt.md).

## Message tables

Each table row is a message: its tag and where each field travels
(a data word, an `#error` code, a capability, or the payload). The
`messages!` macro (`macro_rules!`, no proc-macro) turns a table into an
enum with `encode`, `decode` and `is_tag`:

```rust
messages! {
    pub reply enum Response<'a> {
        File("file") { word index @ 0, word size @ 1 },
        Done("done") { word status @ 0, word sector @ 1, payload data },
        Writer("writer") { word room @ 0, cap handle @ 0 },
        Error("error") { code code @ 0 },
    }
}
```

A `request enum` decodes foreign tags to `Ok(None)` and refuses a known tag
that is not a request; a `reply enum` refuses anything but a reply
(`#broken` included). The wire format is version 1, the layouts the
services already used, so typed and raw clients interoperate.

## Values on the wire (`protocols::wire`)

For protocols written as Rust signatures (`rt::actor!`) rather than
tables: a `Wire` type says how many data words, capabilities and
payloads it takes, and fields are filled in order.

| Type | On the wire |
|---|---|
| `u64`, `u32`, `u16`, `u8`, `usize`, `i64`, `i32`, `bool` | one data word |
| `()` | nothing |
| `CapSlot` | one capability |
| `&[u8]`, `&str` | the payload, borrowed from the receive page |
| `Bytes<N>` | the payload, copied (at most `PAYLOAD_MAX`) |
| tuples of up to five | each in turn |

`Packer` and `Unpacker` fill and read a message field by field (an
`Unpacker` can keep each capability it reads); `fits(words, caps,
payloads)` checks a set of values at compile time; `Answer` is a
method's result, a value or `Result<value, abi::Error>`. Host tests pin
the layout.

## Modules

| Module | Messages | Client in `rt` |
|---|---|---|
| `fs` | file system: `open`, `read`, `list` (a directory, from an entry on), `create`, `remove` (a file, an empty directory, or with `recursive` a whole tree), `rename` (move or rename in one step), `mkdir`, `dir` (answered `directory` with a capability confined to that directory); writer `write`, `commit`, `abort`. Names are `/`-separated paths from the capability's directory | `Fs` (`list_at`, `mkdir`, `dir`, `rename`, `remove_all`), `Writer` (aborts on drop), `FsError` |
| `blk` | block driver: `read`, `write`, `flush`, `done` (also the answer to `fs` reads) | used by `fs` |
| `domain` | kernel spawn and memory actors (`SpawnRequest::Quota` sets `abi::bank::CAPS`, `#suspend`/`#resume`, `#context` sets `abi::sched` class and slice, `#quiesce` waits; `MemoryRequest::BufStats` reports owned/mapped buffer pages, `#pages`/`#read` expose mapped user memory); `NameRequest::Name` (spawn `#name`, a payload) | `Spawn` (`name`, `quota`, `grant`, `suspend`, `resume`, `context`, `quiesce`), `Memory` (`free`, `bufstats`, `load`, `next_page`, `read`) |
| `trace` | kernel trace service: `start`, `stop`, `dump`, `filter(actor, add)` answered `ok(count)`, `snapshot(first, record)` answered `snapshot` with an `abi::snapshot` payload | `rt::trace::Tracer` (`filter`, `snapshot`) |
| `console` | console and session terminals: `write` (payload), `flush` | `Console` (`write!` sends one message); served by the console driver, telnetd and sshd sessions, root's session terminals and relays, and the terminal app |
| `program` | disk programs: `start` (console in caps[0], timebase, arguments), `exited(code)`; before `start`, for graphical programs (`Setup`): `display` (display, memory), `own` (domain, actor), `clock` (timer, Unix nanoseconds at tick 0), `shells` (a capability for `Shells`, own domain with SPAWN), `observe` (the trace service, `#snapshot` only: the monitor app), `workers` (the number of harts, the spawn actor for `#actor`, `#stop` and `#monitor` only, own domain with SPAWN), `timer` (the kernel's timer actor, SEND only), `data` (a read-write `fs` capability for the program's own directory), `dir(index)` (a read-only `fs` capability), `service(name)` (a client capability for the service `name`, and a capability to the program itself with badge `SERVICE_EVENTS` for the service's events), `listen(port)` (the stack, for `#listen` and `#credit` on that port, and a capability to the program itself with badge `LISTEN_EVENTS`), each sent only if the program's manifest asks for it; `Shells`: `shell(terminal, domain)` answered `shell` with the shell (the terminal app) | `Started`, `Args`, `Gui`, `Workers`, `Caps` |
| `manifest` | not messages: the text a program's `rt::manifest!` puts in its ELF section `.stage.manifest`, one need a line (`workers`, `timer`, `window`, `shells`, `observe`, `data`, `dir PATH`, `service NAME`, `listen PORT`, `provide NAME`; `SERVICES` lists the names root grants, `PROVIDED` the services a program may provide, `listen_allowed` the ports); `Manifest::of_elf` finds and parses it (no section: only the console) | (root's loader) |
| `names` | name server: `take`, `register`, `unregister`, `lookup`, `list`; `ok`, `found`, `none`, `names` | `rt::nameserver` (`register`, `lookup`) |
| `caretaker` | caretaker set-up and revoke capability: `take`, `retarget`, `revoke` | `rt::caretaker` (`retarget`, `revoke`) |
| `users` | users service: `keys` (principal -> `keys(role, count)` with concatenated 32-byte Ed25519 keys), `open` (principal -> `opened(sid, transient)` with the namespace capability), `end(sid)`, `delegate(scope, peer)`, `undelegate(peer)`, `home(name)` -> `home` capability; badge helpers `session_badge`, `peer_badge` ([subsystems/users.md](../subsystems/users.md)) | sessions use it through `rt::protocols::users` |
| `proxy` | what proxies send: `observed` notices, `violation` and `error` refusals | `rt::proxy` |
| `grant` | `#grant` with two named capabilities | `rt::names` |
| `gpu` | GPU driver: `mode`, `flush`, `cursor` | `rt::gpu::Gpu` |
| `input` | input driver to compositor: `key`, `pointer`; `ack` back | none (driver and compositor only) |
| `display` | compositor: `window`, `listwindow` (no buffer: works over a link), `size` (the screen's, for a window that fits); windows `present`, `move`, `raise`, `title`, `ack`, `watch`, and `draw` (a draw list) for list windows; embedding `plugin`, `damage`; events `key`, `pointer`, `focus`, `close` | `rt::display` (`Display`, `Window`, `Surface`) |
| `drawlist` | not messages: the commands in a `#draw` payload (`Target`, `Fill`, `Shade`, `Frame`, `Line`, `Text`, `Disc`, `Capsule`, `Blit`), `Cmd::encode`, `decode`, `Reader` | `rt::display::Pen`, `rt::gfx::render` |
| `bridge` | a link bridge's control capability (version 2): `start`, `grant`, `keys`, `trust` (CA key plus cert entries), `names`, `publish`, `offer` (a name answered with a capability for this link alone), `init` (answered `up` with the peer's name), `peer`, `linkstats`, `close`, `waitlost`, `tamper`, `rekey`; proxies' `take` and `dropped`; reserved message tag `link_barrier` (answered `ok` by the peer bridge without reaching the target) | `rt::bridge::Bridge` (`init`, `why`, `rekey`, `peer`, `stats`), `rt::bridge::Push` |
| `peers` | not messages: the disk's `peers` lines (`ca HEX`, and `NAME HEX` plus optional `sig=HEX`, `run`/`no-run`, `cpu_ms=N`, `pages=N`, `kmem=N`) parsed into trust entries and peer policy (`PeerPolicy`, `parse_line`, `parse_ca`) | root's link reader and runner policy |
| `link` | not messages: the frames between two bridges (`Frame::encode`, `decode`), version 2 with `Hello` names and keys and `Auth`, pinned by host tests | used by `user/bridge` |
| `amqp` | the AMQP broker (`amqpd`), below: `Request`, `Answer` and `FromBroker` inside it; `Factory` (root to `amqpd`); `Session` and `Event` (programs) | `rt::amqp` (`Amqp`, `Inbox`) |

Clients are `async` methods on a capability that return owned results,
for example `rt::fs::Fs(cap).open(b"hello").await -> Result<File, FsError>`.
`FsError` is in the file system's terms (`NotFound`, `NotPermitted`,
`NoSpace`, `Changed`, ...), mapped from the v1 kernel codes by the request
that produced them; v1 cannot tell a missing file from a missing write
right on `#remove` (`NotFoundOrNotPermitted`). What only directories can
go wrong with has codes of its own in `abi::fs` (`NOT_FOUND`, `NOT_DIR`,
`IS_DIR`, `NOT_EMPTY`, `EXISTS`, `INTO_ITSELF`), which `FsError` maps to
`NotFound`, `NotADirectory`, `IsADirectory`, `NotEmpty`, `Exists` and
`IntoItself`; a request through
a directory capability whose directory was removed is `Gone`. Services decode into an
`Incoming` (request, continuation, badge) and answer with
`rt::respond(reply, response)`.

## The AMQP broker

`protocols::amqp` holds two protocols ([subsystems/amqp.md](../subsystems/amqp.md)).
Names (exchange, queue, routing key, consumer tag) travel in the payload
as AMQP short strings one after the other (`pack`, `unpack`). Host tests
pin the layouts.

**Inside `amqpd`**, between its actors and the broker actor, through
capabilities badged with an owner number:

| Message | Words | Answer |
|---|---|---|
| `open_channel`, `close_channel` | channel | `ok` |
| `declare_exchange` (names exchange, type), `delete_exchange` (names exchange) | `EXCHANGE_PASSIVE`/`EXCHANGE_DURABLE` / if-unused | `ok` or `refused(code)` |
| `declare_queue` (names queue), `delete_queue`, `purge` | `QUEUE_*` / `DELETE_*` flags | `ok(messages, consumers, name)`, `ok(count)` |
| `bind`, `unbind` (names queue, exchange, key) | | `ok` |
| `consume` (names queue, tag), `cancel` (names tag) | channel, exclusive | `ok(consumer, name = tag)`, `ok(consumer or NONE)` |
| `publish` | channel, handle (a message in the shared store) | `ok(queues)` (0: the asker frees or returns it), `refused(FULL)` |
| `get` (names queue) | channel | `ok(tag, handle, redelivered, remaining)` or `empty` |
| `recover` | channel | `ok` |
| `ack`, `nack`, `qos`, `flow`, `written(count)`, `stalled`, one-way | | errors come back as `channel_error` |
| `bye` | | `ok` once nothing more will be sent |

From the broker, one-way: `deliver(channel, consumer, tag, handle,
redelivered)` (at most `WINDOW`, 256, before `written`),
`cancelled(channel, consumer)`, `channel_error(channel, code, method)`,
`room`.

`QUEUE_DURABLE` (8) and `EXCHANGE_DURABLE` (2) mark durable objects. The
broker keeps the answer to a request that changes durable state until the
snapshot containing it is committed; `ack` and `nack` are one-way and
dirty the state for a background snapshot. A failed snapshot refuses
those waiting answers with `refused(541)`. `init` carries the broker's
self capability (caps[0]) and its data directory (caps[1]) and is
answered `ok` only after `data/amqpd/state` is loaded.

**For programs** (manifest `service("amqp")`): root asks the provider
`session(program)` with caps[0] the program's events capability
(`Factory`), answered `session` with a SEND-only capability to the
session (`FactoryReply`). Through it the program asks `Session`:

| Message | Words | Answer |
|---|---|---|
| `declare_exchange`, `delete_exchange`, `declare_queue`, `bind`, `unbind`, `purge`, `delete_queue` | as inside | as inside |
| `publish` (names exchange, key) then `body` pieces of up to 2 KiB, one-way | length, mandatory (bit 0) and persistent (bit 1) | once the body is in (and committed for a persistent message in a durable queue): `ok(queues, returned)`, `refused(FULL)` (no room in the store), `refused(311)` (over 64 KiB) |
| `consume` (names queue) | prefetch (0: 256), no_ack | `ok(consumer)` |
| `cancel` | consumer | `ok(consumer or NONE)` |
| `get` (names queue) | | `ok(tag, length, redelivered, remaining)`, the body following as a `delivery` for consumer `GET`; or `empty` |
| `ack`, `nack`, one-way | tag, multiple (, requeue) | |
| `credit`, one-way | n more events | |
| `bye` | | `ok`; unacknowledged messages go back |

Events to the program (badge `SERVICE_EVENTS`), at most `EVENT_CREDIT`
(32) before it gives credit back: `delivery(consumer, tag, length,
redelivered)` with the first 2 KiB, `part(tag)` with each next 2 KiB,
`cancelled(consumer)`, `session_ended(code)`.

## A disk program

A disk program needs only the last two, as in `user/hello`:

```rust
fn hello(_state: usize, d: &Delivery) {
    let Some(start) = Started::from(d) else { return };
    let mut console = start.console;
    let _ = write!(console, "hello from the disk image\r\n");
    let _ = start.exit(0);
}
```

## Underneath: `rt::exec::call`

`rt::exec` underneath: `call`/`call_buf` ask and turn `#broken` and
`#error(code)` into a `CallError` (convertible to a kernel `Error` with
`?`). A `Reply` gives its payload only inside `with_payload(|bytes| ..)`,
whose closure cannot `.await`, or copies it (`copy_payload`,
`payload_array`, `payload_str`), so no slice of the receive page outlives
its delivery. The fs, shell, root (program loader, driver start-up,
sessions, key checks), sshd and httpd use the typed clients; root's `run`
loader is one async task. The supervisor talks to the spawn actor through
the `domain` tables. The codec tests run on the host:
`cargo test --manifest-path user/Cargo.toml -p stage-protocols --target host-tuple`.

## Changing a protocol

Keep the wire format (version 1) unless every client and service moves
together; the codec tests pin the layouts. Run them on the host:

```sh
cargo test --manifest-path user/Cargo.toml -p stage-protocols --target host-tuple
```

Client futures hold copy buffers, so a bigger client future may need a
bigger `rt::exec::Executor` slot. An oversized task panics at `spawn`, at
run time, so run the QEMU suite after changing a client.
