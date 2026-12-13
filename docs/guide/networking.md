# Networking

The guest has one network card on QEMU's user network, with the static
address 10.0.2.15 and gateway 10.0.2.2. `cargo xtask run` forwards host
ports on 127.0.0.1 to the guest:

| Host port | Guest | Service |
|---|---|---|
| 5555 (TCP and UDP) | 7 | echo |
| 5556 | 80 | web server |
| 5557 | 22 | SSH (`cargo xtask run` only) |
| 5558 | 23 | telnet |
| 5559 | 4433 | link bridge (with `link=listen` only) |

`STAGE_NET_PORT` moves the base port (the others follow at +1, +2, +3).
`cargo run` forwards all but SSH.

## Try it

With `cargo xtask run --args demo=shell` running:

```sh
nc localhost 5555                       # every line comes back
curl http://127.0.0.1:5556/             # the index page from www/
curl http://127.0.0.1:5556/stats        # web server counters
curl -N http://127.0.0.1:5556/events    # then type `push hello` in the guest
```

In the guest shell, `ping` pings the gateway and `netstat` shows the
stack's counters. Stage cannot be pinged from the host: QEMU's user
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

## Linking two instances

Two Stage instances can send each other messages through a link: a
bridge on each side, one TCP connection between them. A capability to an
actor on the other instance works like a local one. Start one instance
with `link=listen` (its bridge listens on guest port 4433) and the other
with `link=connect:PORT`, which connects to the host's port `PORT`
(10.0.2.2 from the guest). On QEMU's user network both guests are
10.0.2.15, so `cargo xtask run` forwards host port base+4 (5559) to a
listening instance's 4433. The second instance needs other host ports:

```sh
cargo xtask run --args "demo=shell link=listen"                          # terminal 1
STAGE_NET_PORT=6555 cargo xtask run --args "demo=shell link=connect:5559" # terminal 2
```

Once both print "link: the peer's file system is peerfs", each shell
can use the other instance's disk through `peer:` names:

```
stage> ls peer:
stage> cat peer:readme
stage> cp peer:readme mine
```

The peer's file system is read-only from here, so `write peer:x` and
`rm peer:x` answer "not permitted". When the link goes (end the other
QEMU with Ctrl-A x), `peer:` names fail with `Dead` or `#broken`; reboot
both to link again. A linked instance boots from the build's disk image
without keeping writes, so two can run at once.

`cargo xtask test --args demo=link` does this with two QEMUs: the
connecting instance runs root's checks of the link and prints `link:`
lines, the listening one's shell lists, reads and copies the other's
files, and at "link: freeze the peer now" the test freezes the listening
QEMU to see the link break. Each side publishes `lecho` (a small echo
service) and its read-only file system `fs` to the other; nothing else
can be looked up. The link
has no encryption or authentication, so use it only between instances
you trust, on a network you trust. How it works is in
[subsystems/link.md](../subsystems/link.md).

How the stack works inside is in
[subsystems/network.md](../subsystems/network.md).
