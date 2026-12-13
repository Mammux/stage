# Links between instances

For contributors working on `user/bridge`, `rt::bridge`,
`stage-protocols::link` and `user/root/src/link.rs`. The design is the
Claude Doc "Stage networked messages: bridges and proxies" (see
[history/design-docs.md](../history/design-docs.md)); how to start a
link is in [guide/networking.md](../guide/networking.md#linking-two-instances).

A program on one Stage instance can hold a capability to an actor on
another and use it as it would a local one: send to it, ask it, pass
capabilities through it. No kernel code is involved beyond passing the
`link=` boot argument to root. Everything is user space, after CapTP in
E.

```
   instance A                                        instance B
   program --cap--> proxy --fwd badge k--> bridge ==TCP== bridge --> lecho
                    (in A's bridge domain)       frames     (export k's cap,
   program <------------- answer (reply cap) ----------      badge and all)
```

## The bridge

One bridge per link, in a domain of its own, on shard 0 of the TCP stack
(`#listen` on one end, `#connect` on the other). It keeps four tables:

| Table | Holds | Size |
|---|---|---|
| exports | capabilities this side sent the peer, by an id the peer names them with; id 0 is the registry | 256 |
| imports | the peer's exports, each stood in for by a proxy actor | 256 |
| questions | continuations of local askers waiting for the peer, by question id | 64 |
| answers | reply badges of the bridge's own asks for the peer's questions | 16 |

* **Proxies** (`rt::bridge::Proxy`) are actors in the bridge's domain,
  one per import, never shared. A proxy forwards each request with
  `send_done` through a capability to the bridge badged with its index,
  so the tag, data, capabilities, continuation and payload arrive
  unchanged. Proxies come from a pool of 8 spawned ahead, so decoding a
  frame never waits for the spawn actor; a frame that needs more waits in
  the receive buffer. A proxy refuses buffer capabilities
  (`#error(BadCap)`).
* **Lifetime.** The bridge holds only a KILL capability to each proxy,
  which does not count. When the last real capability goes, the kernel's
  `#unreferenced` makes the proxy send `#dropped` and exit; the bridge
  sends `Drop` and the peer lets go of the export.
* **The registry** (export 0) is a name server lookup that answers only
  for names the bridge's creator published (`#publish`), plus
  `#linkstats`. Root publishes `lecho` and `fs`.
* **Questions.** A request with a continuation becomes a `Deliver` with a
  question id; the peer's bridge asks the real target with its own reply
  capability and sends back `Answer` or `Broken`. A capability in an
  answer becomes a new export and a proxy on the asking side.
* **Batches.** The bridge reads at most 32 frames per handler run and
  continues with `#more`.

## The wire

Frames are defined in `user/protocols/src/link.rs` and pinned by host
tests: a 4-byte little-endian length, a type byte and the fields. At most
2,200 bytes, so a message with a full 2 KiB payload fits.

| Frame | Fields | Meaning |
|---|---|---|
| `Hello` | version, credit | first frame both ways; version 1 |
| `Deliver` | target export, question (0 = none), message | a message for one of the receiver's exports |
| `Answer` | question, message | the answer to a question |
| `Broken` | question, reason | the question will get no answer |
| `Drop` | export, count | the sender holds no proxy for the export any more |
| `Credit` | n | n more `Deliver` frames may come |
| `Ping`, `Pong` | nonce | keepalive |
| `Bye` | reason | the link ends (sent before giving up on a malformed frame) |

A capability in a message is a descriptor: none, `Export(id)` (a new
export of the sender) or `Yours(id)` (reserved; version 1 refuses it, so
a capability that comes home arrives as a proxy for a proxy).

## Flow control and backpressure

* **Between bridges.** Each side may have 32 `Deliver` frames
  unacknowledged; the receiver returns `Credit` once it has delivered
  them. A local target that answers `Full` makes the bridge wait for
  `#writable` with the frame still in its receive buffer, so it reads
  nothing more, gives no TCP window back, and the peer stops.
* **Into the bridge.** A request the link has no room for (transmit
  buffer 64 KiB, or no question slot) is answered `#error(Full)`, as a
  caretaker in front of a full actor would. One-way sends have no
  continuation, so they are dropped and counted (`refused` in
  `#linkstats`).
* **Why one-way sends can be refused.** A proxy is a forwarding hop: it
  must consume each message in its handler, so it cannot push back on a
  sender that does not wait for answers. Across a link, unlike within one
  machine, the far side's mailbox cannot refuse the send. A stream of
  one-way messages must take credit from its receiver: `demo=link` sends
  5,000 in windows of 200, each window closed by an ask.

## Link loss

A `Ping` goes out every second. The link is lost when the connection
closes, a frame does not decode, or nothing arrives for 5 s. Then every
question breaks (`#broken(Dropped)`), every proxy is killed (sends to it
fail with `Dead`), every export is dropped, and later requests to the
control capability are answered `#error(Dead)`. There is no reconnection:
make a new bridge.

## Root's side

`link=listen` or `link=connect:PORT` reaches root as `#boot` data word
4 (1 for listen, 2 | PORT << 8 for connect, plus 4 with `demo=link`).
Root starts the bridge after the rest of the system, and `lecho` (an
echo, call-back and counting service) in its own domain. With
`demo=link` the connecting end runs the link's checks
(`user/root/src/link.rs`) on an executor of its own (`Executor<1, 2048>`,
for the clients' copy buffers). Otherwise both ends look up the peer's
`fs` through its registry and register the proxy with the local name
server as `peerfs`. The shell looks `peerfs` up for each command on a
`peer:` name and drops its copy after; `rt::fs::Fs` works through the
proxy unchanged, since file data travels in payloads. The published `fs`
is the name server's, badged without WRITE, so the peer cannot write. Nothing
unregisters `peerfs` when the link goes: lookups then find a dead proxy.

## Not done

Reconnection, a capability coming home as itself (`Yours`), links
between more than two instances (three-party handoff), encryption and
authentication of the peer, buffer capabilities across a link, and
more than one link per instance from the boot argument.
