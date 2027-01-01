# Milestones and pull requests

Stage was built in the order of the design document's milestones, then
the directions from its "Beyond milestone 8" section. Each row is one
step of that history, newest last. Dates are merge dates. Milestones 1 to
3 went straight onto `main`, before the repository used pull requests.

This file is append-only: when a piece of work lands, add a row (and a
build log next to this file if the work had steps worth recording).

## The eight milestones

| # | Milestone | PR | Merged |
|---|-----------|----|--------|
| 1 | Hello, hart: boot under OpenSBI, device tree summary, clean exit | on main | 2026-12-09 |
| 2 | Kernel actors on one hart: mailbox, envelope pools, run queue, ping-pong of 1,000,000 messages | on main | 2026-12-09 |
| 3 | All harts: HSM start, steal-half work stealing, IPI wakeups, remote free lists | on main | 2026-12-09 |
| - | Design review 1 adopted for milestones 2 and 3: FIFO ring with steal-half, envelope pools, notification bits | #1 | 2026-12-09 |
| 4 | Traps, timer and notifications: trap vector, PLIC, `#alarm` and `#after`, console actor | #2 | 2026-12-09 |
| 5a | Sv39 paging, high-half kernel, per-domain tables and ASIDs | #3 | 2026-12-09 |
| 5b | User mode, domains, the seven system calls, reply capabilities and `#broken` | #4 | 2026-12-09 |
| 5c | Spawn and memory actors, ELF loader, user-mode console and shell | #5 | 2026-12-10 |
| 5d | Round-trip benchmark; `send_done` stays send-then-done (no handoff path) | #6 | 2026-12-10 |
| 6 | Banker, overrun and `#writable` | #7 | 2026-12-10 |
| 7 | virtio-blk driver and a read-only file system | #8 | 2026-12-10 |
| 8 | Event trace, `cargo xtask trace` and the `rt` proxies | #9 | 2026-12-10 |

## After milestone 8

| Work | What | PR | Merged |
|------|------|----|--------|
| Direction 9 | Rudimentary TCP/IP: virtio-net driver, stack actor, echo service | #10 | 2026-12-10 |
| Review 2, step 1 | Change I: kernel-marked replies, rights on every capability kind, attenuated boot capabilities | #11 | 2026-12-10 |
| Review 2, steps 2-6 | Changes H, G, J, K: holder death, kernel-memory quota, `rt` executor, reclamation, buffer capabilities | #12 | 2026-12-10 |
| Direction 10 | Revocation through caretakers | #13 | 2026-12-10 |
| Direction 11 | Supervision and a name server | #14 | 2026-12-10 |
| Direction 12 | Reclaiming unreferenced actors (reference counts and `#unreferenced`) | #15 | 2026-12-10 |
| Slices | Configurable handler slice: per domain, boot default, deadline timer | #16 | 2026-12-10 |
| Direction 9b | A web server for thousands of connections, six steps ([build log](web-server-steps.md)) | #17 | 2026-12-11 |
| SSH | Remote shells over telnet and SSH, eight steps ([build log](ssh-steps.md)) | #19 | 2026-12-11 |
| Windows | Build keys without `/dev/urandom`; build xtask and the kernel on Windows | #20, #21, #22 | 2026-12-11 |
| Direction 13 | Writable storage: copy-on-write file system, write rights as a capability | #23 | 2026-12-11 |
| Typed | Typed file-system protocol codecs (by Copilot) | #18, #24 | 2026-12-12 |
| Typed | Typed protocols: `messages!`, async clients, `rt::exec::call` (seven steps) | #25 | 2026-12-12 |
| Typed | Typed console writes and program exit; `primes N` | #26 | 2026-12-12 |
| Docs | Documentation split into guide, reference, subsystems, contributing and history | #27 | 2026-12-13 |
| Typed | `stage-protocols` depends on `abi` only; clients move into `rt`; rt's name server, caretakers, supervisor, proxies and `#grant` use tables | #28 | 2026-12-13 |
| Link | Messages between instances: TCP `#connect`, the link wire format, bridge and proxies, `link=` at boot, `demo=link` (six steps) | #29 | |
| GUI | virtio-gpu driver, compositor with windows as capabilities, keyboard and tablet, terminal window (four steps) | #30 | 2026-12-13 |
| GUI step 5 | Capability features: revoking a display, restarting the compositor, embedding a plugin | #31 | |
| Link | The shell uses the linked instance's disk through `peer:` names (`ls peer:`, `cat peer:FILE`, `cp peer:A B`); root registers the peer's `fs` as `peerfs` (three steps) | #33 | 2026-12-14 |
| Link | Named, authenticated links: `name=`, many links, `link connect` and `links`, link host keys and `peers`, an X25519 and Ed25519 handshake with ChaCha20-Poly1305 frames (link wire v2), `NAME:` files in the shell (six steps) | #34 | |
| Clock | The first graphical app: wall-clock time from the Goldfish RTC, programs run from the terminal window get a display (`run clock &`), an antialiased analog clock, `demo=clock` (four steps) | #35 | |
| Link | Running programs across instances: `run beta:hello` reads the program over the link; `beta:run hello` runs it there through a runner each link offers, with a console relay, budgets, and an end with the link (six steps) | #36 | |
| Clock | Fix: running the clock a second time (a label's forward capability kept with GRANT, `caretaker_giving`); `demo=clock` runs it twice | #37 | |
| GUI | Remote windows: list windows drawn by the compositor from draw lists (`#listwindow`, `#draw`), the `Draw` trait, the clock on either kind of window, a display passed with `beta:run` from the terminal window; the terminal as a disk program that asks root for its shell and draws on either kind of window, so `beta:run term &` works; `demo=drawlist`, `demo=rwindow` (eight steps) | #38 | |
| Storage | Directories: disk format v2 (one table of 511 files and directories with parents), paths, `#mkdir`, `#dir` capabilities confined to a directory, the web server reading `www` through one, `#rename` and recursive `#remove`, the shell's `cd`, `pwd`, `mkdir`, `rmdir`, `mv`, `rm -r` (seven steps) | | |
| Monitor | The system monitor: the trace service's `#snapshot` (harts, domains with mailboxes, CPU, budgets and pages, flows between domains from the trace rings; `abi::snapshot`), open to a badged capability that cannot stop, dump or clear the trace; spawn `#name` for domains; `user/monitor`, given that capability by the root actor, on surface or list windows (so `beta:run monitor &` works); `burn quiet`; `demo=monitor`, and the monitor in `demo=rwindow`; a scheduler fix it found (the pinned queue starved behind LIFO-slot pairs) (four steps) | #40 | |
| GUI | Fix: `run term` from the terminal window failed with "could not open a window (BadAddr)" on QEMU's 640 × 480 window, where 80 × 24 cells of the 8 × 16 font did not fit; the display answers `#size` and the terminal fits its grid to the screen. `demo=term` runs on a 480 × 360 screen (too small for 80 × 24 cells of 6 × 13) with a bare `run term &`; `cargo xtask test` waits for a host check's report before judging a test; the clock checks allow for the second hand's antialiased edge where it crosses another hand | | |
| GUI | Fix: `demo=drawlist` failed now and then at -smp 4 with `#mode`: the GPU driver refused a `#mode` while the compositor's `#flush` ran; now each excludes only its own kind. The test also read the framebuffer while the compositor was still redrawing where the second list window closed; it waits for the compositor's new `#sync`. `demo=link`'s host check no longer looks for a root log line that the shell's echo can cut in two | | |
| GUI | Font: Cozette's ASCII glyphs in 6 × 13 cells replace the doubled 8 × 8 font (`rt::font`, `CHAR_W`/`CHAR_H`); the terminal keeps 80 × 24 cells in a smaller window; the clock, title bars, root's terminal size and xtask's screen OCR follow the cell (two steps) | | |
| GUI | UTF-8 text and a Norwegian keyboard: 423 more Cozette glyphs (`cargo xtask font`), UTF-8 in `rt::gfx`, draw lists, titles, the terminal and the shell's line editor (`rt::utf8`); keyboard layouts with AltGr and dead keys (`rt::keymap`, `keymap=no`, `--keymap`), sent by the root actor to the compositor as `#keymap`; `demo=term keymap=no` (two steps) | | |
| Shell | A bounded Lisp evaluator with persistent definitions, lists, arithmetic and a `lisp` / `,quit` REPL | | |
| Harts | `pprimes N [WORKERS] [quiet]`: the first N primes from worker actors on several harts, printed in order; every program gets `Setup::Workers` (hart count, a spawn capability for actors only, its own domain with SPAWN); `demo=shell pprimes` (three steps) | | |
| Actors | `rt::actor!` (a protocol from method signatures: a trait with `serve`, a typed client; `protocols::wire` values), `rt::team` (actors in a program's domain restarted one for one, a worker pool), `rt::exec::within` (time-outs; `Setup::Timer`), `Executor::notify`; `pprimes` ported, with `crash` and `hang`, as fast as before (seven steps) | | |
| Manifests | `rt::manifest!` (an ELF section listing what a program needs: `workers`, `timer`, `window`, `shells`, `observe`, `data`, `dir("PATH")`); the root actor grants exactly that, and a program with none gets its console only; `rt::program::Caps`; `data/NAME` directories of a program's own; `notes` and `demo=shell notes` (steps 8 to 10 of the actors PR) | | |
| GUI | A UTF-8 text editor with Emacs-style commands, a confined writable directory and unsaved-change protection; `demo=term` checks editing and save/reopen | | |
| GUI | The screen is 1280 × 1024 (`cargo xtask run --gui` and the GUI demos; the GPU driver's default): buffer capabilities hold up to 2,048 pages (`abi::layout::BUF_MAX_PAGES`), the driver has eight pages of backing entries and 16-descriptor queues; xtask's pointer rounds up so clicks land on the pixel | | |
| Net grant | Manifest `service("net")`: root grants a stack capability that may only `#connect` and `#ping` (tcpip's `PROGRAM_BADGE`, 16 connections a program) and the program's own capability for events; the stack resets connections whose holder died; `rt::net` (`Net`, `Conn`, `Inbox`); `nc` and `demo=net nc`. The monitor shows each program's grants: snapshot layout 2 (`abi::snapshot::grant`, spawn `#granted`), a `granted` column (six steps) | | |
| GUI | `cargo xtask run --gui` really starts at 1280 × 1024: the `screen=WxH` boot argument (root's `#init` to the GPU driver) wins over the 640 × 480 that QEMU's window reports, and xtask opens GTK with `zoom-to-fit=off`; the monitor says when the screen is too small for its window | | |
| GUI | The GUI toolkit, `user/ui`: a widget tree per app with no heap (columns, rows, labels, buttons, check boxes, text fields, sliders, progress bars, lists, app-drawn areas, spacers, separators), layout with grow weights, focus and Tab, editing in UTF-8 with the keyboard layout, damage drawn through `rt::gfx::Draw` (so list windows and remote windows work); `ui::App` and `ui::app!`, a host that opens, draws, reopens after a compositor restart and exits; the widget gallery (`run gallery &`) and `demo=ui` (four steps) | | |
| GUI | The mouse cursor comes back after QEMU's window drops it (a grab and release, a change of console): the GPU driver sends the cursor image again at most every 100 ms while the pointer moves | | |
| Docs | `TODO.md`: future work gathered in one list, from `docs/history/limitations.md` (removed) and the subsystems' "Not done" sections, which now link to it | | |
| Protocols | The console servers decode `#write` and `#flush` with `rt::console` and answer with `rt::respond` instead of matching tags: the console driver (its `#start` and `#notify` stay raw), the telnetd and sshd session terminals, root's session terminals and relays, and the terminal app | | |
| AMQP | `amqpd`, an AMQP 0-9-1 broker in memory (`run amqpd &`, port 5672): the `stage-amqp` crate (codec, topic matching, a shared store of 2 KiB chunks with a loom-checked free list, the broker core), a domain of a main actor, a broker actor and 16 connection actors; direct, fanout and topic exchanges, prefetch as credit, acknowledgements, `mandatory`, confirms, heartbeats, PLAIN users from `data/amqpd/users`. Manifest `listen(PORT)` (tcpip `LISTEN_BADGE`, unrouted events held) and `provide NAME`; Stage-native clients through `service("amqp")`: 16 session actors, `rt::amqp`, `amqpcat`; tcpip sends window updates without waiting for the delayed ACK; `demo=net amqp` (seven steps) | | |
| Docs | TODO and history hygiene: the keyboard layout note now says US and Norwegian, and rows that followed "Decisions worth remembering" are back in the milestone table | | |
| Kernel | Cap-table growth charged to the domain's kernel-memory quota: growth reserves the slots and free list, a failed charge gives `Full`, and `demo=banker` part 5 checks filling a table under a 512-byte quota, one `#exhausted(kmem)` and reusing a freed slot without another charge | | |
| Storage | Compaction: `#create` runs through the table-change queue and, when no other writer is live, packs live files toward the start of the disk one file per copy-on-write table commit, allowing a file larger than the largest free run; `demo=shell disk=keep` now starts from a fragmented disk and copies 1 MiB into it | | |
| Net | Program UDP and DNS: `service("net")` programs may bind, unbind and send UDP with owned ports and receive datagrams (`rt::net::Udp`, `UdpInbox`, `datagram`); `#resolve` asks a DNS server for an IPv4 A record with a 3 s timeout (`Net::resolve`, `resolve_at`); `nc -u` and `nc resolve`; `demo=net` checks a program's UDP datagram and a host DNS answer | | |
| Link | Reconnection: an outbound link that was up retries after loss with 1/2/4/8/16/30 s backoff as a new bridge and handshake session, showing `retrying` and then `session N`; old proxies stay dead and peer programs end with the old session; inbound links take over the old session number when the peer returns; `demo=link` checks a tampered link reconnects as session 2 | | |
| GUI | Terminal scrollback and basic ANSI escapes: 200-line history with PageUp/PageDown, Up/Down and Ctrl+Home/End; CSI cursor movement, positioning, erase (`J`/`K`) and save/restore (`s`/`u`); `spew ansi` and `demo=term` check the marker and scrollback | | |
| Trace | Per-actor trace filters (`#filter` and shell `trace filter dD.aI|-dD.aI|clear`) and chunked per-hart logs that keep events when a ring fills instead of overwriting the oldest | | |
| Services | Supervision of the console driver, shell, network stack shards, echo service and link listener: caretakers connect console and shell across restarts, each stack shard has a badge-preserving proxy that root retargets, and a shard restart reattaches its ring and restarts the built-in services that listen on it; `crash console`, `crash shell`, `crash tcpip`, `crash tcpip1..3` and `crash echod` | | |
| Link | Per-peer policy in `peers` (`run`/`no-run`, `cpu_ms=`, `pages=`, `kmem=`), enforced by root's runner and relay with the actual limit in budget errors; separate control/data bridge transmit queues with exact frame-size admission, so `Credit`/answers are never blocked by `Deliver` data, and `demo=link` bursts 5,000 one-way sends in windows of 500 without loss | | |
| Net | Dead network holders are watched eagerly: the stack monitors a program's actor for `#connect` and `#listen` and the holder of a system active open, and resets the connection on `#down`; `nc crash`'s connection ends as soon as `nc` dies, without waiting for the host | | |
| AMQP | Broker restart frees the store chunks the old broker held (`Broker::clear`), resets connection and session actors on `#wire`, and frees in-flight publishes on the broken teardown path; host test `clear_frees_every_message` | | |
| Storage | `#dir` through a caretaker returns another forward badge of the same caretaker, so revoking the caretaker revokes the directory capability with it; `demo=revoke` checks it | | |
| Kernel | Per-hart kernel stack guard pages: `KSTACKS` is placed in its own 2 MiB-aligned `.bss.stacks` section, the boot table splits the kernel image at 2 MiB (4 KiB pages around the stacks), and the guard page below each hart's stack is unmapped | | |
| Link | Link control polish: outbound connections retry from the first failed attempt, `link close NAME` stops retries and closes an up link by `Bye`; `rt::bridge::Push` sends reliable one-way streams using a reserved `link_barrier` ask answered in frame order by the peer bridge; `demo=link` uses it for 5,000 sends | | |
| GUI | Terminal SGR and modes: per-cell colours and styles (16/256/24-bit foreground and background, bold, dim, underline, reverse), the alternate screen (`?1049h`/`?1049l`, `?47`, `?1047`) and cursor visibility (`?25h`/`?25l`); `spew ansi` exercises them and `demo=term` checks the coloured pixels and that the alternate screen left the main screen intact | | |
| GUI | Remote-window events use `rt::bridge::Push`: remote display labels are marked by `#label(id, remote)`, the compositor queues window events inside the 32-event credit and a drain task sends each burst with a barrier; `demo=rwindow` checks close boxes and typing over the link | | |
| Checkpoint | Domain checkpoint/restore primitives: spawn `#quiesce`, memory `#pages`/`#read` and `Memory::load`; `demo=checkpoint` freezes the stateful `migrant` program, copies its mapped pages, reloads its ELF into a fresh domain, restores memory and continues state | | |
| Scheduler | Scheduling contexts and explicit suspension: split CPU-exhaustion and explicit `#suspend` bits with `#resume`; spawn `#context(class, slice_ms)` sets `abi::sched` classes (`NORMAL`, `LATENCY` per-hart high queue with a 4-pick anti-starvation limit, `BATCH` 4 messages per pick, `IDLE` 1); `rt::domain::Spawn` helpers; `demo=schedule` checks context, latency priority, suspend and resume | | |
| Buffers | Shared-ring foundation: `ring` crate (9 pages: header + 32 slots of 1 KiB, atomic head/tail/close) over a buffer capability; per-domain `buf_owned`/`buf_mapped` accounting exposed through memory `#bufstats`; `Memory::free`; `demo=user` runs a ring between two domains and checks owned/mapped pages (17 steps) | | |
| Link | Link security lifecycle: build-local Ed25519 CA certificates in `peers` (`ca` line and `sig=` per peer) verified by bridges, in-band `Rekey` frames deriving fresh X25519 keys with sequence reset (`link rekey NAME`, `rt::bridge::Bridge::rekey`), runtime `link revoke NAME` removing a peer from the trust table and closing its link, host tests for certificates and rekey keys, and `demo=link` checks of rekey and revocation | | |
| Capabilities | Transitive caretaker membrane: `rt::caretaker` keeps ask continuations, receives target answers and wraps up to two returned capabilities behind new forward badges of the same caretaker (16 wrapped caps, 8 pending asks), so revoking/retargeting also revokes returned capabilities; per-domain live capability-slot quota (`abi::bank::CAPS`, spawn `#quota`), checked by `demo=revoke` (18 checks) | | |
| Pure actors | `rt::pure_actor!` (stateless `&self` methods on a zero-sized type, no capabilities in arguments or answers, same client and `serve` as `actor!`) and the `checksum` disk program, a pure actor that answers SHA-256 and SHA-512 digests of a short message | | |
| AMQP | Durability: durable exchanges, queues and bindings and persistent messages in durable queues survive an `amqpd` restart in one atomic snapshot, `data/amqpd/state` (`amqp/src/snapshot.rs`); unacknowledged persistent messages come back redelivered, durable requests wait for the snapshot commit and one-way acks snapshot in the background; durable flags in existing protocol words, `EXCHANGE_DURABLE`/`QUEUE_DURABLE`, persistent program publishes, `rt::amqp` helpers, root's program load buffer raised to 160 KiB for the release ELF, and `demo=shell amqpdurable` (two boots on one disk) | | |
| Net | Traditional internet services: `user/inetd`, a supervised shard-0 actor serving echo's siblings discard (9), daytime (13), quote of the day (17), chargen (19), time (37) and finger (79) over TCP and, except finger, UDP; the `ping` disk program over `service("net")`; host forwards and `demo=net services`; stack listener tables widened for the extra ports; `crash inetd` and restart with shard 0 | | |
| Caretakers | `rt::caretaker` waits for the caretaker to handle its set-up (`#take`) before returning the forward capability, so a client's first request cannot race the set-up on another hart | | |
| Users | `user/users`: local accounts from `accounts`, remote principals `name@instance` verified through `users@instance` over a link, per-session namespace actors with `/system`, `/home`, `/data`, `/tmp` and `/www` mounts, a read-only `HIDE_PRIVATE` disk view for `/system`, manifest `data`/`dir` resolved in the session namespace, revocable `delegate`/`undelegate` home sharing through caretakers, transient local homes for remote sessions without a delegation, root session-badged `#run`, and `demo=users` | | |

## Decisions worth remembering

* **No direct handoff (5d).** Design review 1 asked for direct handoff on
  `send_done` only if a benchmark justified it. A handoff variant was
  within the noise of the normal path at `-smp 1` and `-smp 4`, because
  the LIFO slot already runs the woken actor next on the same hart, so
  there is no separate handoff path.
* **Copy-on-write instead of a log (13).** The design document proposed a
  log-structured file system; the copy-on-write layout has the same
  never-overwrite property and needs no cleaner, at the price of
  fragmentation.
* **2.5x at `-smp 4` not shown (9b).** On a 4-core host, raw-frame load
  gives 1.9 to 2.4 times the requests of one hart. Magnus chose on
  2026-12-11 to move on and check 2.5x later on a host with 8 or more
  cores.
* **The SSH key keeper's caretaker is kept (SSH).** A deviation from the
  SSH design: the connection actor keeps its caretaker to the key keeper
  until the session ends, because rekeying needs a new signature.
* **Typed protocols keep wire format v1.** Typed and raw clients
  interoperate.
* **Users are capability namespaces, not uids** (2027-01-02, Magnus's
  direction). A principal is `name` or `name@instance`; identity is
  established by keys through the home instance and authority is only
  the per-session namespace mounts and role capabilities. No uid/gid or
  file owner field exists. Remote homes are delegated with a caretaker
  and cross links as ordinary capabilities; a remote session without a
  delegation gets a transient local home rather than failing.
* **Tables below `rt`, clients in `rt`** (2026-12-13, Magnus's choice).
  Cargo refuses a cycle even through an optional feature, so
  `stage-protocols` holds only the tables (depends on `abi`), `rt` depends
  on it for its own services, and the async clients moved into `rt`
  (`rt::fs`, `rt::console`, `rt::program`, `rt::domain`).
* **One-way sends across a link can be refused** (link, 2026-12-13). A
  proxy is a forwarding hop that must consume each message, so a sender
  that never waits cannot be slowed down end to end. The bridge answers
  an ask it has no room for with `#error(Full)` and drops a raw one-way
  send (counted as `refused`); streams take credit from their receiver,
  and `rt::bridge::Push` supplies barrier windows through a reserved
  `link_barrier` ask. The design doc's "backpressure end to end, never
  drops" goal was revised to this.
* **Running programs across links** (2026-12-15, Magnus's choices). A
  binary from a pinned peer is trusted as a local file is: capabilities,
  not where a binary came from, bound what a program can do. A peer in
  `peers` may run programs here (the default; `no-run` refuses), with
  only a console, budgets from its `peers` entry (default 10 s of CPU,
  4 MiB, 256 KiB of kernel memory) and an end when the link goes. Unlike the design doc's first draft, the peer's runner is not
  registered as `run@NAME`: root keeps the proxy and the shell asks root
  (`#runon`), which also lets the console shell's program get a console
  with GRANT to pass across.
* **Display lists, not pixels, for remote windows** (2026-12-16,
  Magnus's choice). Forwarding damaged pixels would have let every app
  run over a link unchanged; draw lists keep a clock tick at 180 bytes
  instead of kilobytes, as the GUI design planned, at the price of apps
  drawing through `rt::gfx::Draw`.
* **Directories in one table, confined by capabilities** (2026-12-16,
  Magnus's choice). The whole tree stays one copy-on-write table, so a
  change is still one atomic table write; a tree of directory blocks
  rewritten up to the root would scale past 511 entries at about twice
  the work. A directory is handed out as a capability (`#dir`) that
  paths cannot leave, rather than paths alone with every capability
  seeing the whole disk. The disk format is version 2; version 1 disks
  are not read (the build makes a new image).
