# The network

For contributors working on `user/net`, `user/tcpip`, `sockring`,
`user/echod`, `user/inetd`, `user/httpd` and `user/ping`. How to reach the guest from the host is in
[guide/networking.md](../guide/networking.md); how this was built, step by
step, is in [history/web-server-steps.md](../history/web-server-steps.md).
The crate comments of `user/tcpip` and `user/net` go into more detail.

No kernel code is involved beyond finding the card: the driver, the stack
shards, the echo service and the web server are user actors, each in its
own domain.

```
            virtio-net
                |
        net (driver) ---- frame rings (sockring::frame) ----+
                |                                            |
   tcpip shard 0 (ARP, ICMP, UDP, ports 7, 9, 13, 17, 19, 22, 23, 37, 79)    tcpip shards 1..3
        |        |           |                   |                               |
     echod    inetd   telnetd/sshd   httpd worker 0                    httpd workers 1..3
                                  (socket ring)                       (socket rings)
```

## The driver

`user/net` negotiates `VIRTIO_F_VERSION_1` and `VIRTIO_NET_F_MAC` (no
offloads, no merged buffers), with 256 descriptors per queue and 256
buffers each way. It turns interrupts off while frames keep coming
(`#poll` to itself, like NAPI) and yields after 64 received frames or 128
ring entries.

* **Steering.** A TCP segment for port 80 goes to shard
  `hash(source address, source port) mod shards` with a keyed hash that
  root picks once (so a restarted driver steers the same way). ARP goes
  to every shard; everything else (ICMP, UDP, ports 7, 9, 13, 17, 19,
  22, 23, 37 and 79) to shard 0.
* **Frame rings.** Frames go between the driver and each shard through a
  shared-memory ring with the socket rings' layout: received frames as
  `FRAME` completions in receive chunks, which come back as `FREE`, and
  frames to send as `TX` submissions. The driver stops taking submissions
  while its transmit queue (1,024 frames) is full, and stops passing
  frames to a shard with no free receive chunk; QEMU then holds further
  frames back instead of dropping them.

## The stack

`user/tcpip` runs as one shard per hart (at most 4), each with its own
tables and a home hart (see [scheduler.md](scheduler.md)). It has one
static address on QEMU's user network, 10.0.2.15/24 with gateway
10.0.2.2, and no DHCP.

* **Below TCP:** ARP with an eight-entry cache and one packet held while
  an address resolves; IPv4 without options or fragments; ICMP echo both
  ways; UDP (`#bind`, `#unbind`, `#sendto`, `#datagram`), with ephemeral
  ports from 49152; DNS A queries (`#resolve`) sent over UDP to the
  server at `ip:port`, defaulting to QEMU's 10.0.2.3:53, with four
  questions in flight, a 3 s timeout and name-compression pointers in
  answers.
* **TCP** (`user/tcpip/src/tcp.rs`): `#listen`, and `#connect` on shard 0
  (below). Connections are
  found through an open-addressing hash table (32,768 slots) over 16,384
  records of 136 bytes. SYN cookies, so a SYN costs nothing. Send and
  receive queues in 2 KiB chunks from a pool of 8,192; at most 16 KiB
  waits to be sent or acknowledged per connection.
* **Timers:** one timer wheel (256 slots of 10 ms, 64 of 2.56 s) driven by
  one `#alarm` bit, holding retransmission, delayed ACK (100 ms) and
  TIME-WAIT (2 s). A window update goes out at once, not with the
  delayed ACK, when `#read` gives back room and less than half the window
  is left unadvertised: otherwise a peer that fills the window waits up
  to 100 ms each time (an AMQP publisher did).
* **Retransmission:** RFC 6298 with Karn's rule (minimum 1 s, doubled per
  timeout, RST after 8), fast retransmit after three duplicate ACKs, and a
  Reno-style congestion window. Go-back-N after a timeout; no SACK, no
  persist timer.
* **Bounded work.** A handler run sends at most 96 frames and messages;
  the rest waits for a `#more` it sends itself, so a thousand timers
  falling due together cannot overrun the slice.
* The stack, `echod` and `inetd` run with 4 MiB of kernel memory each, and the
  network domains with a 100 ms slice.

## Connections as capabilities

* `#listen(port, credit)` with a listener capability. When a handshake
  completes the stack mints a badged capability to itself and hands it to
  the listener in `#accepted(conn, ip, port)`. `#write`, `#read` and
  `#close` through it name the connection by its badge (which carries a
  generation, so a reused connection number is not mistaken for its
  earlier owner).
* **Credit.** The listener gets `#accepted`, `#data`, `#sent` and
  `#closed`, each costing one message of credit, returned with
  `#credit(port, n)`. Each connection's receive window is credit too:
  `#data` uses it, `#read(n)` gives it back. Data that arrives while the
  listener has no credit is kept and delivered when credit returns.
* **Routes.** `#route` through a connection capability sends that
  connection's events to another actor (the telnet and SSH connection
  actors), with 32 messages of credit of its own. Up to 255 routes.
* **Statistics-only clients.** A client capability with badge bit 61
  (`STATS_BADGE`) may only `#ping` and ask for statistics.
* **Program clients.** A client capability with badge bit 60
  (`PROGRAM_BADGE`), which root grants a disk program whose manifest
  lists `service("net")`, may `#connect`, `#ping`, `#bind`, `#unbind`,
  `#sendto` and `#resolve`. Each such badge may have 16 connections open
  at once (32 programs at once); past that `#connect` answers `Full`. A
  program's UDP bindings belong to its badge: it may bind ports 1024 and
  up (or 0 for an ephemeral one), send only from its own bound port, and
  a dead program's binding is taken over by the next bind or datagram
  that finds it gone. With `LISTEN_BADGE` (bit 59) and a port in bits 32
  to 47 as well (manifest `listen(PORT)`), it may also `#listen` and
  `#credit` on that port. Such a program listener's connections send no
  events until they are `#route`d (the stack holds them, and takes no
  window credit for them), so the program can hand each to an actor of
  its own (`amqpd`).
* **Dead holders.** The stack watches a program's actor (through the
  spawn actor) when it opens connections or listens, and watches the
  holder of an active open; when a `#down` arrives it resets the
  connection at once. A holder it could not watch, or a routed holder,
  is still caught if an event to it fails with `Dead`: the connection is
  reset at the end of that handler run. `#routestats` counts these as its
  third word.

* **Active open.** `#connect(ip, port)` to shard 0, with a holder
  capability and a continuation, opens a connection from an ephemeral
  port (49152 and up). Its events go to the holder as for a routed
  connection, with route credit; the continuation gets
  `#ok(conn, ip, port, badge)` once the handshake is done, `#error(Dead)`
  after a reset or five unanswered SYNs (31 s), or `#error(Full)` when 8
  opens already wait. The link bridge
  ([link.md](link.md)) uses it.

## Traditional small services

`user/echod` serves echo on TCP and UDP port 7 (RFC 862), with routed
connections and the load-tested routing path described below.
`user/inetd` is a second built-in actor on shard 0, supervised and
restarted with the shard like `echod`; root starts it with a stack
capability and the wall-clock epoch:

| Port | Service | RFC | TCP | UDP |
|---|---|---|---|---|
| 9 | discard | 863 | drains and closes | drops datagrams |
| 13 | daytime | 867 | `Www Mmm dd hh:mm:ss yyyy\r\n`, then closes | the same line |
| 17 | quote of the day | 865 | one quote, then closes | one quote |
| 19 | chargen | 864 | printable 72-column lines until the peer closes | one printable datagram of 80 to 511 bytes |
| 37 | time | 868 | seconds since 1900 as four big-endian bytes | the same four bytes |
| 79 | finger | 1288 | answers one query line and closes | |

Each TCP listener and UDP socket is registered through a capability to
`inetd` with a badge naming its port, so its events identify their
service. Connections live in a 16-slot table; read-window credit is
returned as data is consumed, and chargen sends its next chunk only as
`#sent` acknowledges earlier bytes. `inetd` logs the first few
connections and every thousandth. `crash inetd` faults it and root's
supervisor starts a fresh one; a `tcpip` shard restart also restarts it
so it re-registers all its ports.

Finger has no passwd database or `.plan` files on Stage: it answers
with the three built-in profiles (`root`, `user` and `admin`), lists them
for an empty query, and answers "no such user" for anything else; a
query containing `@` reports that remote forwarding is not supported.

`user/ping` is a disk program whose manifest asks for `service("net")`.
`run ping [HOST] [COUNT]` resolves `HOST` (default 10.0.2.2, the
gateway) and sends `COUNT` (default 4, at most 100) ICMP echo requests
back to back through `rt::net::Net::ping`, printing each round trip and
a summary. The stack itself still answers incoming ICMP echo requests.

## Socket rings and the web server

`sockring` is a crate of its own, tested on the host and under loom. One
buffer capability of 993 pages holds a header, a submission and a
completion queue of 2,048 entries, and receive and transmit arenas of
960 chunks of 2 KiB.

* The server submits `WRITE`, `WRITE_SHARED`, `WRITE_REF`, `CONSUMED` and
  `CLOSE`; the stack completes `ACCEPTED`, `DATA`, `SENT` and `CLOSED`.
* A consumer that finds its queue empty arms it; a producer that finds it
  armed disarms it and sends one `#ring` message, so each direction has at
  most one wake-up in flight however busy it is. A consumer that copies a
  chunk advances only afterwards (`peek`, then `advance`).
* **`httpd`** has one worker per shard, a 24-byte record per connection,
  `GET` and `HEAD`, HTTP/1.0 and 1.1 with keep-alive, `/stats`, `/events`
  (server push to every subscriber, one shared pool chunk per push) and
  files from the disk's `www/` directory, read into a file cache at
  start. Bodies of 4 KiB or more go as `WRITE_REF` into the cache, which
  the worker shares read-only with its shard, so they are never copied.
* **Faults.** A worker that dies takes only its own connections: root
  asks its shard for `#ring_detach(80)` before starting a new worker. A
  driver that dies loses no connection: the new driver attaches new
  frame rings to the same shards and TCP resends what was in flight.
* **Shard restarts.** Each shard is supervised in a fresh domain and
  keeps its own tables, so a shard restart loses that shard's connections,
  routed sessions and listener registrations. Root retargets the shard's
  badge-preserving proxy, so existing client capabilities (shell,
  programs, the link bridge) reach the new shard with their original
  badges. Root restarts the built-in services bound to that shard: its
  web worker, and for shard 0 `echod`, `inetd`, `telnetd`, `sshd` and the
  instance's link listener (existing links are marked lost; outbound ones
  reconnect).

## Not done

See [TODO.md](../../TODO.md#network).
