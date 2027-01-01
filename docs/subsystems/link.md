# Links between instances

For contributors working on `user/bridge`, `rt::bridge`,
`stage-protocols::link`, `sshcrypto::link`, `user/root/src/link.rs` and
`user/root/src/relay.rs`.
The design is the Claude Doc "Stage networked messages: bridges and
proxies" (see [history/design-docs.md](../history/design-docs.md)), with
named, authenticated links added after it (PR 34); how to start a link
is in [guide/networking.md](../guide/networking.md#linking-instances).

A program on one Stage instance can hold a capability to an actor on
another and use it as it would a local one: send to it, ask it, pass
capabilities through it. No kernel code is involved beyond passing the
`link=`, `name=` and `linkkey=` boot arguments to root. Everything is
user space, after CapTP in E.

```
   instance A                                        instance B
   program --cap--> proxy --fwd badge k--> bridge ==TCP== bridge --> lecho
                    (in A's bridge domain)       frames     (export k's cap,
   program <------------- answer (reply cap) ----------      badge and all)
```

## The bridge

One bridge per link, in a domain of its own, on shard 0 of the TCP stack:
it `#connect`s (`CONNECT`), or root hands it a connection root accepted
(`ACCEPT`) and it routes the connection's events to itself. It keeps
four tables:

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
  sends `Drop` and the peer lets go of the export. A proxy slot used
  again starts from a fresh `Proxy`, so the new proxy takes its `Take`.
* **The registry** (export 0) is a name server lookup that answers only
  for names the bridge's creator published (`#publish`), plus
  `#linkstats`. Root publishes `lecho` and `fs`. A name can also be
  offered with a capability for this link alone (`#offer(name)` with a
  GRANT capability): lookups of it get a SEND-only copy of that, not the
  name server's. Root offers `run` this way (below), and after a link is
  up it offers `users` badged with the peer's tag so delegation requests
  identify the real peer ([users.md](users.md)).
* **Questions.** A request with a continuation becomes a `Deliver` with a
  question id; the peer's bridge asks the real target with its own reply
  capability and sends back `Answer` or `Broken`. A capability in an
  answer becomes a new export and a proxy on the asking side.
* **Batches.** The bridge reads at most 32 frames per handler run and
  continues with `#more`.

## The handshake

Version 2 of the wire authenticates both ends and seals the link
(`sshcrypto::link`, after SSH):

1. Both send `Hello`: version, credit, name, Ed25519 link host key and a
   fresh X25519 public key (32 random bytes from the entropy actor). A
   receiver refuses a name and key that are not in its `Trust` list, or
   whose CA certificate (`sig=`) does not verify under the trust list's CA
   key (`Bye(2)`; the other side reports "refused by the peer"). Legacy
   entries without a certificate are exact-key pins.
2. Both compute the X25519 secret and `H`, SHA-256 over the two `Hello`
   frames as sent (connecting side first) and the secret. Each asks the
   key keeper to sign `H` (`#linksign`, which signs
   `"stage link v2 auth\0" || H`, so a link signature can never pass for
   an SSH exchange-hash signature) and sends `Auth`. Each checks the
   other's signature against the key from its `Hello`.
3. After its `Auth`, a side seals every frame with
   `chacha20-poly1305@openssh.com` under its direction's 64-byte key
   (SHA-256 of the secret, `H` and a label): the length word with the
   length key, the rest with the main key, a 16-byte tag after. Frames
   are sealed in `pump` as they become sendable, so sequence numbers
   follow the wire; the receiver opens each in place in its receive
   buffer before decoding. A frame that fails its check ends the link.

Until the peer's `Auth` checks, a bridge accepts only `Hello`, `Auth`,
`Ping`, `Pong` and `Bye`, and the link is not up: `Init` and `Peer` wait.

### In-band rekeying

Once up, `link rekey NAME` (bridge `Request::Rekey`) starts a rekey. Each
side gets 32 fresh bytes from the entropy actor, derives an X25519
ephemeral and sends `Rekey` under the old keys. The initiator pauses
sending after its `Rekey`; the responder sends its `Rekey` after earlier
queued frames and switches when that frame leaves. Both derive new keys
from the new X25519 shared secret, the old transcript hash and both
ephemerals in connecting/accepting order (`sshcrypto::link::rekey_keys`),
reset sealed-frame sequence numbers to 0 and continue. The control reply
`Ok` is sent once the new keys are in use; a weak ephemeral ends the
link. If the peer was revoked in the meantime, the control `Trust` update
closes the link (`Bye(2)`).

## The wire

Frames are defined in `user/protocols/src/link.rs` and pinned by host
tests: a 4-byte little-endian length, a type byte and the fields. At most
2,200 bytes (2,216 sealed), so a message with a full 2 KiB payload fits.

| Frame | Fields | Meaning |
|---|---|---|
| `Hello` | version, credit, name, host key, X25519 key | first frame both ways; version 2 |
| `Auth` | signature | the sender's host key's signature of `H` |
| `Deliver` | target export, question (0 = none), message | a message for one of the receiver's exports |
| `Answer` | question, message | the answer to a question |
| `Broken` | question, reason | the question will get no answer |
| `Drop` | export, count | the sender holds no proxy for the export any more |
| `Credit` | n | n more `Deliver` frames may come |
| `Ping`, `Pong` | nonce | keepalive |
| `Rekey` | X25519 ephemeral (32 bytes) | fresh key exchange under the old keys |
| `Bye` | reason | the link ends (1: a malformed frame, 2: refused) |

A capability in a message is a descriptor: none, `Export(id)` (a new
export of the sender) or `Yours(id)` (reserved; version 2 refuses it, so
a capability that comes home arrives as a proxy for a proxy).

## Flow control and backpressure

* **Between bridges.** Each side may have 32 `Deliver` frames
  unacknowledged; the receiver returns `Credit` once it has delivered
  them. A local target that answers `Full` makes the bridge wait for
  `#writable` with the frame still in its receive buffer, so it reads
  nothing more, gives no TCP window back, and the peer stops.
* **Separate queues.** The bridge fills two transmit queues: a 64 KiB
  control queue for everything except `Deliver` (`Credit`, `Answer`,
  `Broken`, `Drop`, `Ping`, `Pong`, `Bye`) and a 128 KiB data queue for
  `Deliver` frames. Controls have priority and are never blocked by data
  waiting for peer credit, so neither side can deadlock under
  bidirectional one-way load. Frames are sealed one at a time in wire
  order just before they are handed to the stack.
* **Into the bridge.** A request the data queue has no room for, or a
  request with no question slot, is answered `#error(Full)`, as a
  caretaker in front of a full actor would; the fit check uses the
  frame's exact length. One-way sends have no continuation, so they are
  dropped and counted (`refused` in `#linkstats`).
* **Why one-way sends can be refused.** A proxy is a forwarding hop: it
  must consume each message in its handler, so it cannot push back on a
  sender that does not wait for answers. Across a link, unlike within one
  machine, the far side's mailbox cannot refuse the send. A stream of
  one-way messages can use `rt::bridge::Push`: it sends up to 512
  messages or 96 KiB, then sends a barrier ask (reserved tag
  `link_barrier`) through the same proxy. The peer's bridge answers the
  barrier in frame order, after every earlier `Deliver` has been handed
  to its target, without delivering the barrier itself; when the answer
  returns, `Push` starts the next window. `demo=link` sends 5,000
  messages through `Push`, all counted. Raw one-way sends that outrun
  the 128 KiB data queue are still refused and counted.

## Link loss and reconnection

A `Ping` goes out every second. The link is lost when the connection
closes, a frame does not decode or fails its seal, or nothing arrives for
5 s. Then every question breaks (`#broken(Dropped)`), every proxy is
killed (sends to it fail with `Dead`), every export is dropped, and later
requests to the control capability are answered `#error(Dead)`.

An outbound link (`link=connect` or `link connect`) is retried by root
from its first failed attempt, and reconnected after loss once it was
up. Root keeps the link's row and address, shows it as `retrying` in
`links` with the reason and seconds until the next attempt, and tries in
the background with backoff of 1, 2, 4, 8, 16, then 30 s. The first
command still answers with the initial failure (e.g. "could not
connect"); root logs that it will retry and does so in the background.
Each attempt starts a fresh bridge and handshake, with fresh ephemeral
X25519 keys, fresh export and import ids, and fresh proxies; the old
session's proxies stay dead and the peer's programs under the old link
stay ended. When the new session comes up its number is the old one plus
one (`session N` in `links`), and root re-registers the peer's `fs`
under `fs@NAME` (and its runner); `NAME:` names work again, while
capabilities held from the old session do not. `link close NAME` closes
an up link (`Bye`) or forgets a retrying/lost one, stops retrying it,
and leaves the row `lost` with "closed by this side". An inbound link
(`ACCEPT`) has no address to dial, so it stays `lost` until the peer
reconnects; when a new inbound link comes up with the name of an older
lost or retrying row, root takes over that row's session number and
removes the old row. Inbound links and `demo=link`'s one-shot checks are
not retried.

## Keys

* **Seeds and CA.** `kernel/build_keys.rs` makes `target/link/NAME.seed`
  for alpha, beta, gamma, delta and the names in `STAGE_LINK_NAMES`
  (xtask sets it for `run --args name=X`), `target/link/ca/ca.seed` for
  the build's certificate authority, and `untrusted/mallory.seed` for the
  tests. It writes the disk's `peers`: a `ca HEX` line with the CA public
  key, then for every top-level seed `NAME HEX sig=HEX` (the CA's Ed25519
  certificate over the name and key, context `"stage link cert\0"`) plus
  the default policy (`run cpu_ms=10000 pages=1024 kmem=262144`). xtask
  adds `linkkey=HEX` to the boot arguments of a named instance; the
  kernel puts it in the secrets page (bytes 32..64, the name at 64..80)
  and prints `linkkey=...` in its log.
* **The keeper.** Root sends `sshkeys` 64 bytes at `#start`: the SSH
  seed, then the link seed. A capability badged `LINK_ONLY` (bit 40) may
  only `#linkpublic` and `#linksign`; no other may use the link key.
  Each bridge gets one, and a capability to the entropy actor.
* **Trust and policy.** Root reads `peers` once and passes the CA key
  (32 bytes) plus pinned entries (112 bytes each: 16-byte name, public
  key, 64-byte certificate) to each bridge (`Trust`) before `Names` starts
  the link. Root keeps each entry's policy (`run`/`no-run`, `cpu_ms=N`,
  `pages=N`, `kmem=N`, defaulting to `run`, 10 s, 1,024 pages and 256 KiB
  for old `NAME HEX` lines) and applies it when the peer's name is known.
  The generated file writes the defaults explicitly. `link revoke NAME`
  removes an entry at runtime, resends the trust table to every bridge
  and closes the link to that name; bridges verify the peer again when
  the table changes. The file itself is not rewritten, so a restart of
  the instance restores the build-time trust list.

## Root's side

Root keeps a table of up to 8 links (`user/root/src/link.rs`):

* `link=listen`: root `#listen`s on port 4433 with one message of
  credit, so the stack holds a new connection's bytes back. For each
  `#accepted` it starts a bridge with `ACCEPT`, waits until the bridge
  has taken everything (its `linkstats` answer), and gives the credit
  back. `link=connect:PORT` or the shell's `#linkto(ip, port)` start a
  bridge with `CONNECT`.
* When `Init` answers `Up` with the peer's name, root refuses a second
  link to that name or one to its own (`Close`), registers the peer's
  `fs` as `fs@NAME` and its offered `users` as `users@NAME` with the name
  server, and asks `WaitLost`. When that answers, root unregisters both
  names and kills the bridge's domain. A link that never came up is ended
  the same way, with the bridge's reason (`WaitLost`'s payload).
* `#links` answers with the table as text, `#linktamper(name)` sends the
  bridge `Tamper` (a test hook), and `#linkclose(name)` handles
  `link close NAME`; all of these, and `#linkto`, are for the console and
  admin badges only.
* `lecho` (an echo, call-back and counting service) starts with the
  first link. With `demo=link` (the kernel adds `LINK_CHECKS` to the
  boot word), the connecting end runs the checks
  (`user/root/src/link.rs`) on an executor of its own
  (`Executor<1, 2048>`); the links' own tasks run on `Executor<4, 128>`,
  with their larger buffers in statics, since a task is built on the
  stack before it is spawned.

## Running programs across links

The design is the Claude Doc "Stage: running programs across linked
instances" (see [history/design-docs.md](../history/design-docs.md)).
There are two mechanisms, and neither needs a kernel change:

* **Remote load** (`run beta:hello`). Root's `#run` (`run.rs`) splits
  `HOST:FILE`, looks up `fs@HOST` in its name server and reads the file
  through that proxy into its 160 KiB load buffer (80 asks of 2 KiB at
  most). Loading and `#start` are as for a local file: the program gets
  the caller's console or `tty` and a domain under the caller's.
* **Remote run** (`beta:run hello`). Root offers each link's peer a
  runner: a capability to root badged `RUNNER | generation << 8 | slot`
  (`link.rs`), so a request through it names the link, and one for a
  lost link never reaches the link that took its slot. `#run` through it
  takes the command line as payload and the peer's console in caps[0].
  Root loads the program from its own disk (or its own `fs@HOST`), in a
  domain under the link's guest domain, made at the first `#run`. The
  shell's `HOST:run` sends root `#runon("HOST COMMAND")` with its `tty`
  (the console shell's root gives a GRANT copy of its console instead);
  root forwards it to its proxy for that peer's runner with the shell's
  continuation.

A peer's program gets nothing of ours but its console, and that is not
the peer's console proxy: a console's `#write` is one-way, and a full
bridge drops one-way sends. Each link has a **console relay** (an actor
in root's domain, state = the link's slot) that the program writes to:

* `#write` is copied into a 16 KiB buffer (more between two flushes is
  counted and reported as lost);
* the relay forwards 2 KiB at a time, each `#write` followed by a
  `#flush` ask to the peer's console, and sends the next only when that
  is answered, so output takes credit from the far end;
* it answers the program's `#flush` once the buffer is out, and sends
  `#start` itself, keeping the continuation, so the peer hears `#exited`
  after the output;
* if a forward fails, the peer's console is gone: it kills the program.

The relay is also the **banker** of its link's programs (the kernel's
`#exhausted` carries no badge, so the actor it reaches tells the link):
each program's domain gets its peer's budgets from `peers` (by default
10 s of CPU, 1,024 pages / 4 MiB and 256 KiB of kernel memory), and on
`#exhausted` the relay kills it and answers the peer `#failed` with the
actual limit (`"it used its CPU budget (10 s)"`, or the configured value
such as `(500 ms)`). The `run` right is checked on every runner request:
a peer marked `no-run` gets `#failed("the peer may not run programs
here")` and no program is loaded. When the link is lost, root tells the
relay and kills the guest domain, so the peer's programs end with the
link. One program runs at a time for each link.

**Graphical programs.** A `#runon` from the terminal window's shell
(`ROOT_DESKTOP`) also carries a display labelled `HOST:PROGRAM` in the
`#run`'s caps[1] (it would be the caller's domain for a local `#run`,
which means nothing to a peer). The peer's root gives it to the program
in `#display`, with its own memory actor, `#own` and `#clock`, before the
relay's `#start`; without it a graphical program has no display, as
from the console shell. The program draws through list windows, whose
commands and presents are ordinary proxied asks
([gui.md](gui.md#list-windows-and-remote-windows)); the compositor marks
their display labels remote and delivers their events with
`rt::bridge::Push`, a barrier per burst. A bridge proxy refuses the
surface buffer a surface window would need. The terminal
(`beta:run term &`) also asks the peer's root for a shell, which gets
the `user` profile under the link's guest domain.

## Not done

See [TODO.md](../../TODO.md#links-between-instances).
