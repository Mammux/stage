# Networking

The guest has one network card on QEMU's user network, with the static
address 10.0.2.15 and gateway 10.0.2.2. `cargo xtask run` forwards host
ports on 127.0.0.1 to the guest:

| Host port | Guest | Service |
|---|---|---|
| 5555 (TCP and UDP) | 7 | echo (`echod`, RFC 862) |
| 5556 | 80 | web server |
| 5557 | 22 | SSH (`cargo xtask run` only) |
| 5558 | 23 | telnet |
| 5559 | 4433 | links from other instances (with `link=listen` only) |
| 5560 | 5672 | the AMQP broker, once `run amqpd &` runs ([guide](amqp.md)) |
| 5561 | 7000 | `run nc -l` |
| 5562 (TCP and UDP) | 9 | discard (`inetd`, RFC 863) |
| 5563 (TCP and UDP) | 13 | daytime (`inetd`, RFC 867) |
| 5564 (TCP and UDP) | 17 | quote of the day (`inetd`, RFC 865) |
| 5565 (TCP and UDP) | 19 | chargen (`inetd`, RFC 864) |
| 5566 (TCP and UDP) | 37 | time (`inetd`, RFC 868) |
| 5567 | 79 | finger (`inetd`, RFC 1288) |

`STAGE_NET_PORT` moves the base port (the others follow at +1 to +12).
`cargo run` forwards all but SSH.

## Try it

With `cargo xtask run --args demo=shell` running:

```sh
nc localhost 5555                       # every line comes back
curl http://127.0.0.1:5556/             # the index page from www/
curl http://127.0.0.1:5556/stats        # web server counters
curl -N http://127.0.0.1:5556/events    # then type `push hello` in the guest
nc localhost 5563                       # daytime
printf 'root\r\n' | nc localhost 5567   # finger: root, user, admin or empty
nc localhost 5565 | head -c 512         # chargen stream
```

In the guest shell, `ping` pings the gateway, `run ping 10.0.2.2 4`
sends repeated ICMP echoes from a disk program, and `netstat` shows the
stack's counters. `run nc 10.0.2.2 PORT hello` connects out to a port
on the host (start `nc -l PORT` there first) and prints the answer. Stage cannot be pinged from the host: QEMU's user
network does not pass pings in.

The web server serves the files under `www/` in the repository (put on
the disk at build time) and a generated 1 MiB `www/large.txt`.

## Recording traffic

`STAGE_PCAP=file.pcap cargo xtask run --args demo=shell` records the
card's traffic for Wireshark or `tcpdump -r`.

## Load generators

`cargo xtask load` drives the guest through the forwarded ports with many
connections at once (Linux only):

```sh
cargo xtask run --release --args demo=net                    # one terminal
cargo xtask load --conns 8 --requests 100                    # echo, in another
cargo xtask load --port 5556 --http / --conns 2000 --requests 20
```

QEMU's user network is the limit through forwarded ports (about 16,000
requests a second). For more, `--raw` puts the card on a Unix socket and
`cargo xtask rawload` plays the whole network, answering ARP and running
thousands of minimal TCP clients:

```sh
cargo xtask run --release --raw --args demo=net
cargo xtask rawload --conns 2000 --requests 160
cargo xtask rawload --conns 10000 --events 60       # then `push hello` in the guest
```

## Linking instances

Stage instances can send each other messages through links: a bridge on
each side of one TCP connection. A capability to an actor on another
instance works like a local one, and each shell can use the other
instances' disks. Every instance has a name and an Ed25519 link host
key; a link is refused unless both sides find the other's name and key
in their `peers` file, and everything after the handshake is encrypted.

Give each instance a `name=` (1 to 16 of `a-z`, `0-9` and `-`) and its
own `STAGE_NET_PORT`. On QEMU's user network every guest is 10.0.2.15,
so instances reach each other through host ports: with `link=listen` an
instance accepts links on guest port 4433, which `cargo xtask run`
forwards from host port base+4. The others connect to that host port
(10.0.2.2 from the guest) from the shell:

```sh
cargo xtask run --args "demo=shell name=alpha link=listen"   # terminal 1: links on host port 5559
STAGE_NET_PORT=6555 cargo xtask run --args "demo=shell name=beta"   # terminal 2
STAGE_NET_PORT=7555 cargo xtask run --args "demo=shell name=gamma"  # terminal 3
```

```
stage> link connect 5559        (or IP:PORT; prints "link: up with alpha: its files are alpha:NAME")
stage> links                    (this instance, and each link: up, linking, retrying or lost, and why)
stage> link close alpha         (close the link and stop retrying it)
stage> link rekey alpha         (rekey the sealed link in band)
stage> link revoke alpha        (remove alpha from peers and close its link)
stage> ls alpha:
stage> cat alpha:readme
stage> cp alpha:readme mine
stage> run alpha:hello          (reads hello from alpha, runs it here)
stage> alpha:run hello          (runs hello on alpha, writing here)
```

Graphical programs run across links too. With `cargo xtask run --gui
--args "name=alpha"` and alpha linked to beta, type `beta:run clock &`
in alpha's terminal window: the clock runs on beta and its window,
labelled `beta:clock`, shows on alpha's screen, where its close box
ends it. `beta:run monitor &` shows beta's system monitor the same way:
beta's harts and domains, in a window here. Only the terminal window's
shell gives a display; from the console shell the clock says it has none. `beta:run term &`
opens a terminal window here with a shell on beta.

Any number of instances can link to one that listens, and an instance
can link to several (up to 8 links). Two links to the same name, or a
link to an instance's own name, are refused. The other instances' file
systems are read-only from here, so `write alpha:x` and `rm alpha:x`
answer "not permitted". When a link goes (end the other QEMU with
Ctrl-A x), `links` shows it lost and why, and `alpha:` names fail. An
outbound link (`link connect`, or `link=connect:PORT` at boot) then
retries by itself from the first failure and reconnects after loss with
backoff; `links` shows it `retrying` and, when the peer is back, up as a
new session (`session 2`, ...), after which `alpha:` names work again.
`link close alpha` stops the retries and closes the link. Capabilities
kept from the old session stay dead, and programs run for the peer end
with the old link. An instance started with `link=listen` waits for the
peer to reconnect. A program an
instance runs for another one (`alpha:run`) has only a console and a
budget, and ends with the link ([shell.md](shell.md)). Named instances
boot from the build's disk image without keeping writes, so several can
run at once.

**Keys and policy.** The build makes a link key for alpha, beta, gamma
and delta in `target/link/NAME.seed`; `cargo xtask run` with another
`name=` has the build make one for it too. The disk's `peers` file starts with the
build's CA public key and lists every name in `target/link/` with its
public key, CA certificate (`sig=`) and policy:

```
ca <64 hex digits>
alpha <64 hex digits> sig=<128 hex digits> run cpu_ms=10000 pages=1024 kmem=262144
delta <64 hex digits> sig=<128 hex digits> no-run
```

`run`/`no-run` says whether that peer may run programs here; `cpu_ms`,
`pages` (4 KiB) and `kmem` (bytes) are the budgets for its programs.
Omitted tokens default to `run`, 10 s, 1,024 pages and 256 KiB, so old
`NAME HEX` lines keep working as exact-key pins. A peer whose certificate
does not verify against the CA key is refused. The file is read when the
first link starts; `link revoke NAME` removes a peer at runtime and
closes its link (without rewriting the file); `link rekey NAME` derives
fresh session keys in band. A peer without `run` gets "the peer may not
run programs here" from `HOST:run`, and a program over its budget is
stopped with the configured limit in the error. xtask passes an instance
its seed as `linkkey=HEX` at boot; the kernel keeps it out of its log and
only the key keeper holds it after boot. An instance without a key (no
`name=`, or not started through xtask) cannot link. Anyone with your
build's `target/link/` (including `ca/ca.seed`) can sign peer keys and
be any of its names: keep it private, as you would `target/ssh/`.

Each side also offers its users service as `users` (registered as
`users@NAME`), so a remote SSH login `alice@alpha` on beta verifies
alice's keys through alpha, and `delegate beta` on alpha lets beta mount
alice's home across the link. The delegated home stops working if the
link is lost; without a delegation a remote login gets a transient local
home.

`cargo xtask test --args demo=link` runs four instances: gamma links to
beta from its shell, an impostor with gamma's name and another key is
refused, beta lists its links, reads gamma's disk and tampers with a
frame (`link tamper gamma`, a test hook) so the link ends; then alpha
connects at boot and runs root's checks of the link (`link:` lines)
while beta's shell reads alpha's disk, and the test freezes beta's QEMU
to see the link break. Each side publishes `lecho` (a small echo
service) and its read-only file system `fs` to the other; nothing else
can be looked up. How it works is in
[subsystems/link.md](../subsystems/link.md).

How the stack works inside is in
[subsystems/network.md](../subsystems/network.md).
