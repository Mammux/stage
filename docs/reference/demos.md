# Demos and tests

Every demo is selected with the kernel command line (`demo=NAME`), for
example `cargo xtask run --args demo=fanout`. `cargo xtask test` boots
each one at `-smp 1` and `-smp 4` and checks its output; `cargo xtask
test --args demo=NAME` runs one. `demo=all`, the default for `cargo run`,
runs every demo that needs no typing or network in one boot.

## The demos

| Demo | What it shows |
|---|---|
| `hello` | boot, device tree summary, clean exit |
| `pingpong` | 1,000,000 messages between two kernel actors |
| `fanout` | 1000 rounds over 32 workers, spread over every hart |
| `notify` | 160,000 notification raises from 8 actors |
| `timer` | `#after` timeouts and an `#alarm`, in order |
| `paging` | two address spaces at one address, unmap, ASID rollover |
| `user` | the root actor in U-mode checks forged slots, bad pointers, mint, keep, reply forwarding, `#broken`, buffers |
| `bench` | ask round trips between user actors |
| `banker` | slices, budgets, `#exhausted`, `Full` and `#writable`, the kernel-memory quota |
| `proxy` | monitor, intention and scheduler proxies |
| `revoke` | caretakers and revocation |
| `supervise` | a supervisor and a name server |
| `reclaim` | 100,000 actors created and freed, 20 domains destroyed |
| `unref` | reference counts and `#unreferenced` |
| `shell` | the interactive system: user-mode console, shell, disk, network, remote shells (waits for typing) |
| `net` | the same system; the test talks to it over the network (`load=echo`, `http`, `raw`, `raw-events`, `raw-crash`, `raw-large` add load) |
| `sessions` | two session shells under a server domain |
| `telnet` | telnet sessions from the host |
| `ssh` | the host's OpenSSH against Stage's SSH server (`demo=ssh logins` adds 100 logins) |
| `keys` | the SSH key keeper and the cryptography |
| `entropy` | the entropy actor on virtio-rng |
| `gpu` | the virtio-gpu driver shows a test pattern; the host checks it in a screendump |
| `input` | the keyboard and tablet drivers: the host clicks, types and drags a window through QMP |
| `term` | a terminal window, loaded from the disk, running a shell on a 640 × 480 screen; the host types commands through QMP, opens a second terminal with `run term 40 12 &` and a third with `run term &` (which shrinks to fit), and reads the screen |
| `embed` | an app embeds a plugin from another domain; the plugin dies and a placeholder takes its place |
| `winrestart` | the compositor faults; its supervisor restarts it and the apps open their windows again |
| `winrevoke` | the root actor revokes one app's display; its windows close and it can open no more |
| `clock` | the analog clock, started with `run clock &` in a terminal window; the host reads the time and the hands off the screen and clicks its close box |
| `drawlist` | an app draws one scene in a surface window and in a list window; the root actor compares them pixel by pixel |
| `rwindow` | two instances: alpha's terminal runs `beta:run clock &` and `beta:run term &`, and beta's clock and terminal show in windows on alpha's screen, drawn from draw lists over the link; their close boxes, and link loss (`cargo xtask test` only) |
| `windows` | the compositor: two apps' windows, stacking, focus, labels, and a window that closes when its app's domain dies |
| `link` | four named instances: links from the shell and at boot, an impostor refused, a tampered frame ending a link, shells reading each other's disks through `NAME:` names, programs run across links (`run alpha:hello`, `gamma:run hello`, budgets, link loss), root's checks through a link, and a frozen peer (`cargo xtask test` only) |
| `echo` | the kernel console echoing typed input (waits for typing; `q` ends it) |

Other boot arguments: `slice=N` (default handler slice in ms; the tests
use 100), `trace=on`, `telnet=off`, `gui=on` (set by `cargo xtask run --gui`), `name=NAME` (the instance's name for links; xtask adds `linkkey=HEX`, its link key's seed), `link=listen` or `link=connect:PORT`
(accept links, or link at boot; see [the guide](../guide/networking.md#linking-instances)), and for `demo=shell` the test
`disk=keep`, which boots three times on one writable disk.

## Latest numbers

From `cargo xtask test --release` in a 4-core cloud container (QEMU 8.2,
TCG), December 2026. Container speed varied by about 40% over a day, so
treat single figures as rough.

| Demo | -smp 1 | -smp 4 |
|------|--------|--------|
| pingpong, 1,000,000 messages | 1.2–1.9M msg/s | 1.0–1.3M msg/s |
| fanout, 1000 rounds × 32 workers, same result every round | 1.6 s | 0.5 s (4 harts busy) |
| notify, 160,000 raises from 8 actors | 2 deliveries | ~50–120 deliveries, all bits seen |
| timer, five `#after` timeouts and an `#alarm` | in order, < 2 ms late, never early | same |
| paging, two address spaces at one VA, unmap, ASID rollover | pass | pass |
| user, root actor in U-mode checks forged slots, bad pointers, mint, keep, reply forwarding, `#broken`, a faulting server, a forged reply, a kept continuation whose holder faults | all checks pass, victims killed, root unharmed | same |
| banker, endless handlers with 20 and 60 ms slices, a domain out of CPU, a 2,000-message storm at a mailbox of 16, a 200-message flood from a domain with 64 KiB of kernel memory | ended after 20.1 and 60.1 ms; 3 `#exhausted`, 2 grants, 1 kill; every Full answered by one `#writable`; 28 sent, 172 `Full`, one `#exhausted(kmem)`, every byte back | same |
| bench, ask round trips between user actors (20,000 each) | ~6–9 µs in one domain, ~18–27 µs across domains, ~5–6 µs more through a caretaker | same |
| shell, typed `help`, `echo`, `time`, `spin`, `ls`, `run hello`, `run primes` (no N, 25, 5000), `run nothing`, `trace dump`, `crash blk`, `ls`, `run hello`, `crash fs`, `ls`, `run hello`, `names`, `revoke`, `ls`, `run hello`, `crash`, `exit` into a user-mode shell behind a user-mode console driver, event trace on | a 13 KB program read from the virtio disk runs and answers `#exited(0)`; the trace shows the causal chain of `run hello` from the UART interrupt through the disk reads to the reply; after `crash blk` and `crash fs` the supervisor restarts the service in a fresh domain and `ls` and `run hello` work without a reboot; after `revoke`, `ls` fails with `Dead` and `run hello` still works; crash isolated, `#broken` and `#down` reported | same |
| revoke, caretakers in front of two servers in one domain | 12 of 12 checks: forwarding, clients cannot revoke, `#ok` once the caretaker is dead, `#down(stopped)`, nothing reaches the server afterwards, `Dead` after, the other caretaker unaffected, a request in flight still answered | same |
| unref, workers whose last capability goes, then 100,000 workers spawned, asked once and dropped (the table has 4,096 slots) | 7 of 7 checks: queued requests are handled before the end, a copy or a capability kept by another actor keeps a worker alive, a KILL-only one does not, a worker's own pending ask keeps it alive until the answer, destroying the domain holding the last capability ends it; all 100,000 reclaimed with actor slots, frames and kernel heap flat | same |
| supervise, a one-for-one supervisor (2 restarts per second) and a name server in one domain | 10 of 10 checks: children found by name, clients cannot register, `#none` for a missing name, lookups give SEND-only capabilities, a waiting lookup answered on registration, a crashed child restarted and found again while its sibling is untouched, the limit counted per window, past it both children stopped and their names gone | same |
| proxy, monitor, intention and serializer proxies in front of user servers | 3 of 3 observed; 1 request rejected with `#violation`; 5 requests reach a slow server one at a time, answered in order | same |
| shell disk=keep, three boots on one writable copy of the disk: write, replace, write and remove a file, copy 1 MiB; reboot and read it all back, then start another 1 MiB copy and kill QEMU during it; boot again; directories: make two, write and copy into them through `cd` and relative paths, try an existing name, a full directory, a directory as a file and a file as a directory; read them back on the third boot, move a file into a directory, rename a directory, try to move one into itself, move a file out and rename it, then remove the trees with `rm -r` | the second boot reads the first boot's files, the copy's checksum matches the original's; after the kill the torn copy is not on the disk, the table is the one from before and the earlier copy is intact; `pwd` follows `cd`, listings show files and directories, each failure answers its error, the third boot reads the files in directories, moved and renamed entries read back, and after `rm -r` and `rmdir` no directories are left. 1 MiB copied (read, written, committed) in ~0.35 s, ~3 MiB/s | same |
| link, four named instances on QEMU's user network, each link a bridge pair over TCP through a forwarded host port, authenticated with Ed25519 host keys and sealed with ChaCha20-Poly1305 (three runs each, debug kernel, the container above) | gamma links from its shell; an impostor with gamma's name and another key is refused; beta lists its links, reads gamma's disk, runs `hello` and `beta:hello` on gamma (both writing to beta's console), and has `burn` on gamma killed by its 10 s CPU budget; gamma's `beta:run burn` ends when a tampered frame ends the link on both sides; then alpha's checks: the peer's `lecho` and `fs` found through its registry, 100 asks answered in order with their payloads in 1.9–2.5 ms each, `ls` of the peer's disk through `rt::fs`, a capability sent to the peer and asked back, 5,000 one-way sends in windows of 200 counted in 515–554 ms, an unpublished name not found, the peer's exports back to 0 after our proxies go, the peer's runner refusing a missing program and running `hello` and `primes 2000` for us through its console relay with no output lost; with the peer frozen, the ask in flight breaks after 5.0–5.1 s and sends to the proxies fail with `Dead`; meanwhile beta's shell lists, reads and copies alpha's files, is refused a write, and runs `alpha:hello` read over the link | asks 1.7–2.8 ms, 5,000 sends in 609–844 ms, `#broken` after 5.7–6.0 s |
| echo, a line plus a 3,000-byte burst typed into the console | all bytes echoed, 0 trap allocations | same |
| net, host talks to the guest's echo service through a forwarded port while the stack drops every 10th TCP data segment it sends; the shell pings the gateway | a line and 64 KiB echoed over TCP (6 retransmissions), a UDP datagram echoed, ping answered in ~1 ms, the connection closed from both ends; echod routed the connection to a capability of its own (`#route`) and the route was released; a STATS capability is refused `#lossy` and answers `#stats` | same |
| sessions, two session shells with the `user` profile in domains under a server domain, beside the console shell | 17 of 17 checks: each greets and answers on its own terminal, `ls` and `run hello` work with the program's output on the session's terminal, `revoke`, `crash blk`, `names`, `trace` and `ping` refused, the file system refuses `write` and `rm`, `exit` reaches the session's report capability, killing one session's domain leaves the other, killing the server domain ends the other session and a domain two levels down, every frame comes back; the console shell still answers | same |
| entropy, the entropy actor on a virtio-rng device: 1 MiB in 2 KiB answers | 6 of 6 checks: out-of-range requests refused, chi-square of the byte frequencies ~230 for 255 degrees of freedom, no answer repeats another's start, reseeded from the device after 1 MiB; two boots begin with different bytes | same |
| ssh, the host's OpenSSH client against Stage's SSH server | `mlkem768x25519-sha256` and `curve25519-sha256` both reach user authentication, with the host key from `target/ssh/known_hosts` and `server-sig-algs`; a key not in `authorized_keys` is refused; two sessions at once, a with the user key (hybrid exchange) and b with the admin key (curve25519): a lists the disk, runs `hello`, is refused `revoke`, `names` and `write`; b gets `names` and may `write` and `revoke`; `crash ssh` on the console kills a's connection actor's domain, a's client ends, b still runs `hello`, and `exit` ends b with status 0; a connection that never logs in is closed after 30 s; as many frames are in use afterwards as before | same |
| telnet, two telnet sessions from the host while the console shell runs | session a is offered echo, lists the disk, runs `hello`, is refused `revoke`, and `exit` closes its connection; session b is dropped while `hello` runs; both sessions end with 6 caretakers revoked and 2 domains killed, and as many frames are in use afterwards as before | same |
| ssh logins, limits, the trace, numbers and 100 logins in a row | four half-open connections from one address are served and a fifth is closed at once; a login with `trace on` shows `#logged_in` and `#ended` in the dump; 100 logins in a row (user key, hybrid exchange) all reach the prompt and exit; one admin session runs `hello` ten times and `spew` (1 MiB of output); afterwards the console's `mem` shows the same frames in use, actors and domains as before. Numbers (`-smp 1`, debug kernel): login to prompt, including the `ssh` process start, mean 76 ms (61 to 108); `run hello` 19 ms; 1 MiB of output in 0.20 s, ~4.9 MiB/s. `-smp 4`: 89 ms, 19 ms, ~5.0 MiB/s | same |
| gpu, the virtio-gpu driver and a test pattern drawn by the root actor | the screendump is 1024 × 768 and the four quadrants and the centre have the colours drawn | same |
| windows, two apps open overlapping 320 × 200 windows on the compositor | 10 of 10 checks in the guest: each surface shows, the second is on top with the focused title bar, both labels drawn, border and desktop; killing the second app's domain closes its window and shows the first beneath; the host's screendump agrees | same |
| input, one app's window; the host clicks in it, types `hi` and Enter, and drags it 200 pixels by its title bar | the app reports the click at 100,100 and the typed line; the screendump shows the window moved, focused, with the mark and the text, and the desktop where it was | same |
| embed, an app with a plugin in a 160 × 100 rectangle; the plugin's domain is killed | 6 of 6 checks: the plugin's pixels fill exactly its rectangle; after the kill a placeholder does, the rest of the window is untouched and stays open | same |
| winrestart, two apps; the compositor faults | 8 of 8 checks: restarted once, both windows back (in either order) with their labels, both input drivers wired, a display can still be revoked | same |
| winrevoke, two apps; the root actor revokes the second one's display | 7 of 7 checks: the window goes, the app still answers but cannot open another, the compositor refuses the label, the first app keeps its window and the focus | same |
| term, a terminal window from the disk and its shell, on a 640 × 480 screen; the host types `ls`, `run hello`, `run term 40 12 &` and `run term &` (then `exit` and the close box in each new terminal) and `exit` | 10 host checks: `file(s)`, `exited with code 0`, each new terminal's prompt and `[shell exited]`, `run: term exited with code 0` (twice) and `[shell exited]` read off the screen; the root actor's 6 checks of the grid pass | same |
| clock, a terminal window, the real-time clock started at 10:08:00; the host types `run clock &`, checks two screendumps and clicks the close box (three runs each with release and debug kernels, a 4-core container) | 12 host checks: the readout shows the RTC's time, the hour, minute and second hands point where it says, the rim is drawn, the hands' edges are antialiased, the readout and second hand move a second later, the close box ends the app and the terminal shows `run: clock exited with code 0`, a second `run clock &` opens it again and its close box ends it; the root actor's 6 checks: a second window opens and closes, twice, the exit line is in the grid, the epoch comes from the RTC; the console shell's `run clock` says there is no display. A frame (dial copied, three hands, readout) is drawn in 0.9–2.5 ms (six release runs, `-smp 1` and `-smp 4` together) | same |
| drawlist, one `winapp` with a 320 × 200 surface window and a list window beside it (a 4-core container, debug kernel) | 7 checks: the scene (fills, shading, an outline, lines past the edges, an antialiased disc and capsule drawn in bands, text with and without a background, blits from a second frame or layer, a clipped view) is the same in both windows, all 64,000 pixels; a malformed list, a `#draw` to a surface window and a third list window for one label are refused. The scene is 415 bytes of commands | same |
| rwindow, two instances linked through a forwarded host port, alpha with the display (three runs each, debug kernel, the container above) | 13 host checks: beta's clock opens a window on alpha labelled `beta:clock`, with its readout, rim and hands drawn by alpha's compositor, and its time moves; its close box ends the clock on beta and alpha's shell says `exited with code 0`; beta's terminal opens labelled `beta:term` with beta's prompt, lists beta's disk and ends its shell, and its close box ends it; a second clock's window closes when beta's QEMU is killed; alpha's root sees the windows open and close. Beta's terminal sends 2,821 bytes of commands in 13 presents for that session. The dial and first frame take 2,761 bytes of commands and a tick 180 (a full frame of pixels is 218 KB); ticks 2 to 5 take 6.3–12.3 ms to draw and show at `-smp 1`, 8.1–10.6 ms at `-smp 4`, link and compositing included | same |
| keys, the host key's keeper and the SSH cryptography in the guest | 13 of 13 checks: the keeper gives its public key and signs 32 bytes, refuses 31 and 33, ignores a `#start` from a client; the secrets page is wiped; the disk has `authorized_keys` and no host key; the bench domain's stacks grow to 48 KiB; all five crypto steps agree with themselves. `cargo xtask test` checks the key is the one in `target/ssh` and the signature on the host. Times (`-smp 1`, user code always optimised): hybrid key exchange both sides ~21 ms, X25519 server side ~0.8 ms, Ed25519 sign ~4.5 ms, check ~2.5 ms, 32 KiB sealed and opened ~7 ms | same |

A full `demo=all` run on 4 harts delivers over a million messages with
fewer than 300 envelope nodes ever allocated, because pools recycle them.
