# Scaling the network: the build log (direction 9b)

How the web server design was built, step by step (PR 17, merged
2026-12-11). Moved from the README unchanged, so it records the state at
each step; the table's last two rows were never updated there, and all six
steps are built. For how the network works today, see
[subsystems/network.md](../subsystems/network.md).


The design document "Stage web server for thousands of connections"
(adopted 2026-12-10) takes the network from 8 connections to 2,000 active
and 10,000 idle ones under QEMU: a sharded stack with one shard per hart,
shared-memory socket rings on buffer capabilities, and an HTTP server on
port 80 next to `echod` on port 7. It is built in six steps:

| Step | What | State |
|------|------|-------|
| 1 | Host load generator (`cargo xtask load`) and a baseline test | done |
| 2 | Stack internals on one shard: hash table, SYN cookies, timer wheel, RTO estimation, fast retransmit | done |
| 3 | Socket rings and `httpd`: 2,000 active connections | done |
| 4 | Shards, flow steering, push endpoint: 10,000 idle connections, 2.5x at `-smp 4` | part 1 (shards) done |
| 5 | Faults under load: supervision, revocation, reclamation | |
| 6 | Raw-frame load generator and zero-copy files | |

**Step 1.** `cargo xtask load` opens many connections at once through the
forwarded port, with one `epoll` loop on the host, and runs request/answer
exchanges on each: echo (`--size B`, every connection and exchange with
different bytes) or HTTP (`--http PATH`). By default every connection
finishes its first exchange before any goes on, so they are all open at the
same moment; a connection with no progress for 10 s fails, with the reason.
It raises its open-file limit (QEMU inherits it), because every forwarded
connection is a socket in both. Through slirp a host `connect` succeeds
before the guest has seen anything, so a connection counts only once its
first answer has arrived.

```sh
cargo xtask run --release --args demo=net      # in one terminal
cargo xtask load --conns 8 --requests 100      # in another
```

Step 1's test recorded the limit as it stood: of 9 connections opened at
once, 8 were answered and the 9th never was (`CONNS = 8`). Measured before
the work started (release, `-smp 4`): a 64-byte round trip took about
0.6 ms, one connection echoed about 3.4 MiB/s, and 288 connections a second
could be opened, used and closed one after another.

slirp listens on the forwarded port with a backlog of 1. A burst of
connects overflows the host's accept queue, and the host's SYN-ACK backoff
(1 s, 2 s, 4 s) then makes connections look stuck, so the load generator
keeps at most 2 connections waiting for their first answer (`--parallel`).

**Step 2.** The stack's TCP moved to `user/tcpip/src/tcp.rs`:

* **Lookup** through an open-addressing hash table (32,768 slots, keyed
  hash, backward-shift deletion) over 16,384 connection records of 136
  bytes with no buffers inside. Records, the hash table and the chunk pool
  are zero-initialised statics, so they cost the program file nothing.
* **SYN cookies.** A SYN gets a SYN-ACK whose sequence number holds a
  5-bit 64-second counter, the peer's MSS (2 bits) and a 25-bit keyed hash;
  nothing is kept. The handshake's ACK makes the connection if the cookie
  checks out and the listener has credit; otherwise it is ignored and the
  peer's next segment tries again.
* **Send and receive queues** in 2 KiB chunks from a pool of 8,192, linked
  per connection; small writes are packed into the last chunk. At most
  16 KiB may wait to be sent or acknowledged per connection, as before.
* **Timer wheel**: 256 slots of 10 ms and 64 of 2.56 s, links inside the
  records, driven by one `#alarm` notification bit that is armed only
  while the wheel holds something. Retransmission and TIME-WAIT (2 s, only
  when we closed first) are entries in it; the kernel holds one timer for
  the stack however many connections are busy. (The design has a separate
  24-byte TIME-WAIT table; a record in `TimeWait` is simpler and the
  numbers are small.)
* **Retransmission** from measured round trips (RFC 6298 with Karn's
  rule; initial and minimum 1 s, doubled per timeout, RST after 8),
  fast retransmit after three duplicate ACKs, and a Reno-style congestion
  window (initial 10 segments, halved on loss, one segment after a
  timeout). Still go-back-N after a timeout, no SACK, no persist timer.
* **Listener credit** (design review 2, change L): `#listen(port, credit)`
  grants that many messages; `#accepted`, `#data` and `#sent` use one each
  and `#credit(port, n)` returns them. Data that arrives while the listener
  has none is acknowledged and kept in the connection's receive queue (it
  is inside the window we offered) and delivered in order when credit
  returns, followed by any `#closed`. `echod` listens with 512 and gives
  credit back 32 at a time. Event messages now carry the connection's
  badge, so a reused connection number cannot be mistaken for its earlier
  owner, and the badge carries a generation for the same reason.
* **Driver to stack**: 256 descriptors per queue and 256 buffers each way;
  interrupts off while frames keep coming (`#poll` to itself, 64 frames per
  handler run, like NAPI); frame credit (`#attach(256)`, `#fcredit(n)`
  from the stack every 32 frames). Without credit, frames stay in the
  device's queue and QEMU holds the rest back instead of dropping them.
  The stack sends with `WANT_WRITABLE` and keeps up to 128 frames in a
  backlog while the driver's mailbox is full.
* The stack and `echod` run with 4 MiB of kernel memory each instead of
  1 MiB, for the messages with payloads they keep queued at each other.
* **Bounded work per handler run.** A handler run of the stack sends at
  most 96 frames and messages; due timers and deliveries that waited for
  credit beyond that are left for a `#more` it sends itself. Without this,
  a thousand retransmission timers falling due together kept one run
  sending until the kernel killed the stack for overrunning its slice.

Without the two kinds of credit, a burst of a thousand connections filled
the stack's and `echod`'s mailboxes, frames and writes were lost, and
connections stalled behind peer retransmission backoff. With them, the
test `demo=net load=echo` opens 1,000 connections at once, each echoes 10
exchanges of 64 bytes (about 4,000 to 5,000 exchanges a second at `-smp 1`
and `-smp 4`, with no retransmission), then 8 connections echo 20
exchanges of 4 KiB; the shell's `netstat` then shows no connection open
and no send chunk in use. By hand, 3,000 connections at once complete too.

**Step 3.** A web server on a socket ring.

* **`sockring`** (a crate next to `lockfree`, used by the stack and the
  server, tested on the host with `cargo test-host` and under loom): one
  buffer capability of 993 pages holds a header, a submission queue and a
  completion queue of 2,048 entries of 32 bytes, and receive and transmit
  arenas of 960 chunks of 2 KiB. The server submits `WRITE` (a transmit
  chunk), `CONSUMED` (a piece of a receive chunk is dealt with) and
  `CLOSE`; the stack completes `ACCEPTED`, `DATA` (a piece of a receive
  chunk), `SENT` (bytes acknowledged) and `CLOSED`. A consumer that finds
  its queue empty arms it; a producer that finds it armed disarms it and
  sends one `#ring` message, so each direction has at most one wake-up in
  flight however busy it is. The loom model checks that no entry is left
  behind while its consumer sleeps and that wake-ups never pile up. (loom
  0.7 lets a swap read a value from before a plain store of the same
  thread, so arming is a swap.) Two more flags let either side wait for
  the other to make room.
* **The stack's end** (`user/tcpip/src/tcp/rings.rs`): `#attach_ring(port)`
  with the shared buffer and the server's capability; the answer carries
  a badged capability the server wakes the stack through. A ring replaces
  listener credit and messages for its port; a full completion queue makes
  events wait exactly as missing credit does, and `CLOSED` events have a
  list of their own so none is lost. Small pieces of several connections
  share a receive chunk, each counted until it is consumed; consuming a
  piece opens its connection's window again. Every entry the server wrote
  is copied out once and checked against the arenas and the ring's own
  connections. A handshake is taken only while 64 receive chunks are free.
* **`httpd`** (`user/httpd`): one worker, a 24-byte record per connection
  (reading, sending, closing), `GET` and `HEAD`, HTTP/1.0 and 1.1,
  keep-alive, 400/404/405/431/505, `/stats`, and files from the disk's
  `www/` directory (the kernel build puts the repository's `www/` there)
  read into a file-cache buffer at start. Requests are parsed in place; one
  split over pieces is put together in one of 128 scratch buffers of 4 KiB.
  A response goes out in transmit chunks while its connection has under
  16 KiB unacknowledged, and resumes on `SENT`.
* The root actor starts `httpd` after `echod`; host port `STAGE_NET_PORT
  + 1` (5556 by default) is forwarded to port 80. The memory actor answers
  `#stats` (kernel heap, frames, buffers) and the shell has `mem`;
  `netstat` shows the rings.
* The minimum retransmission timeout is now 1 s (RFC 6298) instead of
  200 ms: with 2,000 connections a round trip grows from about a
  millisecond to a few hundred within one exchange, faster than the
  estimate follows, and a 200 ms floor made a spurious retransmission per
  connection.

The test `demo=net load=http` opens 2,000 connections at once, each sends
20 keep-alive requests for the index page, and every body is checked
(about 4,500 to 5,000 requests a second at `-smp 1` and at `-smp 4`, no
retransmissions, no waits for room); then 8 connections fetch a 20 KB
file. Afterwards `netstat` shows no connection open and no receive chunk
in use, and the kernel heap outside the envelope pools (which keep their
nodes for reuse) is where it was before the load.

```sh
cargo xtask run --release --args demo=net               # in one terminal
curl http://127.0.0.1:5556/stats                         # in another
cargo xtask load --port 5556 --http / --conns 2000 --requests 20
```

**Step 4, part 1.** One stack shard per hart.

* **Shards.** Root learns the number of harts from `#boot` and loads that
  many `tcpip` programs (at most 4), each in its own domain with its own
  tables, and one `httpd` worker per shard on a ring of its own. The driver
  steers a TCP segment for port 80 to shard `hash(source address, source
  port) mod shards` with a keyed hash, sends ARP to every shard and
  everything else (ICMP, UDP, port 7) to shard 0, which also answers the
  shell's `ping`. The shell gets a capability to every shard (`net`,
  `net1`..`net3`); `netstat` sums them and `netloss` goes to all.
* **Delayed ACK** (RFC 1122): data is acknowledged by the next segment
  we send, or after 100 ms; a second unacknowledged segment, a FIN or a
  connection not yet established is acknowledged at once. A keep-alive
  request then costs two frames instead of three. (Each queued delayed
  ACK records the `rcv_nxt` it acknowledges; without that, an entry whose
  ACK had already gone out with a segment fired early for the
  connection's next request, and half of all requests got a pure ACK.)
* **Frame rings.** Frames go between the driver and each shard through a
  shared-memory ring with the socket rings' layout (`sockring::frame`):
  received frames as `FRAME` completions in receive chunks, which come
  back as `FREE`, and frames to send as `TX` submissions in transmit
  chunks. Root allocates each ring in the shard's domain and gives each
  side a capability. As with the socket rings, a side sends a wake-up only
  when the other found its queue empty and armed it, so under load the
  driver and the shards exchange no messages. The driver stops taking
  submissions while its transmit queue (1,024 frames, behind 256 transmit
  buffers) is full, and stops passing frames to a shard with no free
  receive chunk; QEMU then holds further frames back. A consumer that
  copies a chunk takes the entry only afterwards (`Consumer::peek`, then
  `advance`): otherwise the producer may reuse the chunk mid-copy.
* **Home harts.** `#domain` data word 4 is a home hart + 1 (0 for none).
  An actor of a domain with a home hart is queued on that hart's pinned
  queue, which no other hart steals from, and a wake-up from another hart
  sends an IPI if the home hart is idle; the scheduler alternates between
  the pinned queue and the run queue. Root gives shard `k` and its
  `httpd` worker home hart `k` (with more than one hart); the driver has
  none and runs wherever there is room. Before this, a shard woken by the
  driver waited in the driver's hart's LIFO slot, which cannot be stolen,
  while other harts slept.
* The driver keeps its free transmit buffers in a stack (it scanned all
  256 flags twice for every frame), and yields after 64 received frames
  or 128 ring entries, so the shards are woken sooner.
* The network domains (driver, shards, `httpd`) get a 100 ms handler
  slice (`#domain` word 3), and QEMU 256 MiB of memory.

**Raw frames.** `cargo xtask run --raw` puts the network card on a
`-netdev stream` Unix socket instead of slirp, and `cargo xtask rawload`
(`xtask/src/raw.rs`, step 6's generator, moved ahead) plays the rest of
the network: it answers ARP and runs thousands of minimal TCP clients,
each from an address of its own, sending keep-alive `GET`s and checking
every answer. The test `demo=net load=raw` runs 2,000 connections with 20
requests each; its `-smp 4` run reports the speed-up over the `-smp 1`
run. (QEMU 8.2 crashes if a stream socket closes while it holds frames
for it, so the generator reads until the guest is quiet and keeps the
socket open.)

```sh
cargo xtask run --release --raw --args demo=net        # in one terminal
cargo xtask rawload --conns 2000 --requests 160         # in another
```

| 2,000 connections, release build | `-smp 1` | `-smp 4` |
|---|---|---|
| through slirp (`load=http`) | about 16,000/s | about 16,000/s |
| raw frames (`load=raw`) | 28,000 to 58,000/s | 64,000 to 110,000/s |

Through slirp, QEMU's main thread (slirp and the device emulation) is the
limit at both hart counts. With raw frames, 4 harts give 1.9 to 2.4 times
the requests of one, short of the design's 2.5x. The range is wide
because the 4-core container these were measured on varied by 40% over a
day, and a pair of runs of the same build by up to 0.5x in the ratio. At
`-smp 4` QEMU needs six busy host threads (four harts, its main thread
for the device, and the generator) on four cores, the harts are still
about 45% idle, and every frame passes through the one driver actor. An
earlier version of this step had 1 to 3 s stalls: the driver dropped
frames when its transmit queue overflowed. The 2.5x is to be checked on a
host with 8 or more cores.

**Server push and idle connections.** `GET /events` answers `200` with
`Content-Type: text/event-stream` and keeps the connection open with
nothing more to do. The shell's `push <text>` sends `#push(text)` to every
`httpd` worker; a worker writes `data: text` once into one transmit chunk
and submits `WRITE_SHARED` (a new socket-ring operation) for each
subscriber, in batches as the submission queue has room. The stack copies
the chunk once per run of `WRITE_SHARED` entries into a pool chunk shared
by every subscriber's send queue (a queue may start with one shared chunk,
which counts its holders); a connection that already has bytes queued gets
a copy instead. So 10,000 subscribers cost one pool chunk per push, not
10,000. A subscriber that has 16 KiB unacknowledged misses the event.
`/stats` counts subscribers, pushes, events written and dropped.

The test `demo=net load=raw-events` opens 10,000 raw-frame connections to
`/events`, holds them for 60 s, types `push hello-from-stage` into the
shell and checks that every connection gets the event, then closes them
all: the push reached all 10,000 in 0.17 s at `-smp 1` and 0.08 s at
`-smp 4`. By hand: `cargo xtask rawload --conns 10000 --events 60`, then
type `push hello` in the guest.

**Step 5: faults under load.** Root supervises the network the way it
supervises the disk: a second supervisor holds the driver (`net`) and
the four `httpd` workers (`web`, `web1` to `web3`), one-for-one, 3
restarts in 10 s. The stack shards are not restarted; they hold the
connections.

- A worker that dies takes only its own connections with it. Before root
  starts a new worker it asks that worker's shard for `#ring_detach(80)`:
  the shard resets every connection on that ring, gives back the chunks
  and the shared prefixes, and clears the listener. The new worker
  attaches a fresh ring. The other shards and their workers never notice.
- A driver that dies loses no connection. Root starts a fresh driver
  domain, maps the card again, attaches new frame rings to the same shards
  (`#fring_attach` replaces the old ring), and the virtio queues start
  over. Frames in flight are lost and TCP sends them again. Root picks the
  steering key once and hands it to each driver, so every connection still
  reaches the shard that owns it.
- The shell's `crash net|web|web1..web3` asks root to make that service
  fault (`#crash`), and `push` looks a restarted worker up by name.

The test `demo=net load=raw-crash` runs three phases on one raw-frame
connection to the guest: 2,000 connections with 20 requests each, typing
`crash web` after 10,000 answers; then 500 new connections; then 2,000
more, typing `crash net` after 10,000 answers. The checks: in phase 1
the only failures are resets by the guest (about a quarter at `-smp 4`,
all of them at `-smp 1`, where one worker serves everything), phases 2
and 3 have no failures at all, and no connection, receive chunk or send
chunk is left over at the end. At `-smp 4`, `crash web` reset 475 of
2,000 connections and `crash net` none; the driver restart shows as a
1 s retransmission in the latency tail.

**Step 6: zero-copy files.** Each `httpd` worker shares its file cache
read-only with its shard (`#cache` through the ring's wake capability).
A body of 4 KiB or more then goes as one `WRITE_REF` submission (socket
ring op 5: offset and length in the cache) after the header's `WRITE`.
The shard puts the reference at the end of the connection's send queue
and reads the cache whenever it builds a segment, the first time or on a
retransmission, so the body is never copied into the transmit arena or
the stack's pool. Nothing may follow a reference until it is
acknowledged; the worker waits for `SENT` before it takes the next
request on that connection. `netstat` counts writes by reference and the
bytes copied out of transmit chunks.

The disk gets a generated 1 MiB `www/large.txt` (kernel/build.rs). The
test `demo=net load=raw-large` has 500 raw-frame connections fetch it and
checks every byte, then 100 more while the stack drops every 200th data
segment it sends. It checks for 600 writes by reference (600 MiB), only
78,000 bytes (the headers) copied from transmit chunks, and some
retransmissions. 500 MiB took 7 to 8 s at `-smp 1` (61 to 72 MiB/s) and
4 to 5 s at `-smp 4` (106 to 131 MiB/s). With bodies copied through
transmit chunks as before, it took 10.9 s (46 MiB/s) and 5.8 to 6 s (83
to 86 MiB/s).
