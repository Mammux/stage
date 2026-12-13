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

How the stack works inside is in
[subsystems/network.md](../subsystems/network.md).
