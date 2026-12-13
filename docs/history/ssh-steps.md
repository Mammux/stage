# Remote shells: the build log (telnet and SSH)

How the SSH server design was built, one commit per step in PR 19
(merged 2026-12-11). Moved from the README unchanged. For how the remote
shells work today, see [subsystems/ssh.md](../subsystems/ssh.md) and
[guide/remote-shells.md](../guide/remote-shells.md).


The plan is in the design document "Stage SSH server design": a telnet
server first, then SSH, each session a shell of its own in a domain of
its own with only the capabilities its login profile allows. All of it
comes in one PR, one commit per step.

Step 1, session shells:

* **Child domains.** The spawn actor's `#domain` takes a parent domain
  (with SPAWN) in caps[1]. Destroying a domain destroys the domains
  created under it first, depth first, so a server that dies takes its
  sessions with it, and a program run from a session dies with the session.
* **The shell as a session shell.** The same program, started again in a
  new domain with fewer names. A command whose capability it lacks answers
  "not permitted"; missing hardware still says "no disk" or "no network".
  A terminal sends typed text as `#bytes` with a payload. `run` passes the
  shell's `tty` (a session's terminal, with GRANT) and its own domain, so
  the program writes to the session and lives under it. `mem` shows the
  memory actor's `#stats`.
* **Root badges.** The console shell's root capability has badge 4; badge 6
  (admin session) and 7 (user session) are new. `#revoke` and `#crash`
  answer "not permitted" except to badges 4 and 6.
* **demo=sessions.** The root actor plays the server: it makes two user
  sessions under a server domain, types into them through `#bytes`, and
  checks what their terminals receive.

Lesson: a capability with GRANT is copied when sent, so the sender still
holds one. Root drops its copies of a session's domain and terminal after
wiring the shell, or the session's domain is never freed.

Step 2, stack routes and statistics-only clients (on main after PR 17):

* **`#route`.** Through a connection capability, with caps [holder]: shard
  0 sends that connection's `#data`, `#sent` and `#closed` to the holder
  instead of the listener, with 32 messages of credit of its own that the
  holder gives back with `#credit(0, n)` through the connection
  capability. A session's bytes then go straight to its connection actor,
  and one session cannot use up the listener's credit. Up to 255 routes
  at once; the holder is dropped when the connection is freed. The record
  stays 136 bytes (the route index uses padding). `#routestats` and the
  shell's `netstat` count them.
* **`STATS_BADGE`.** A client capability with badge bit 61 may only
  `#ping` and ask for statistics; anything else answers `BadCap`. Remote
  sessions will get the stack this way. UDP listeners go from 4 to 8.
* **The check.** `echod` routes each new connection to a capability of
  itself badged with the connection's number (at most four at once, which
  keeps the stack's mailbox bounded under load), and `demo=net` checks the
  echo still works that way and the route is released. Root checks at boot
  that a STATS capability is refused `#lossy` and answers `#stats`.

Step 3, the telnet server:

* **`user/telnetd`**, one program in two roles, each in a domain of its
  own. The server, supervised by root (one-for-one, like blk and fs),
  listens on port 23 of shard 0. For each connection it asks root to load
  two programs under its own domain (`#load`, root's new server badge 8,
  which loads only `shell` and `telnetd`): `telnetd` again as the
  connection actor, and the shell. At most four sessions; a fifth is told
  so and closed.
* **The guest profile.** The server puts a caretaker in front of each of
  timer, spawn, memory, file system, root's user badge (7) and the stack's
  STATS badge, and gives the shell the forward capabilities, plus its own
  domain (SPAWN) and the connection actor as `console`, `tty` and
  `report`. No name server, tracer, other shards or web workers.
* **The connection actor.** The server routes the connection to it
  (`#route`), so the server never sees session bytes. It offers WILL ECHO and WILL SGA,
  drops IAC sequences, turns CR LF, CR NUL and bare LF into CR, doubles
  0xFF on output, keeps at most 16 KiB unacknowledged at the stack, and
  tells the server `#ended` when the peer closes or the shell exits.
* **Teardown**, whatever ended the session (exit, the peer, a `#down` from
  either actor): revoke the session's caretakers, kill both domains, close
  the connection. If the server dies, the kernel destroys the session
  domains with its domain (step 1) and root restarts it.
* `telnet=off` at boot starts no server. Host port echo + 3 (5558 by
  default) is forwarded to guest port 23: `telnet 127.0.0.1 5558`.

Step 4, entropy:

* **virtio-rng.** QEMU gets `-device virtio-rng-device`. The kernel finds it
  (virtio device ID 4) and gives root its registers and line after the
  disk's and the network card's. `user/rng` is the driver, in a domain of
  its own: `#read(n)` (up to 256 bytes) answers `#random` with the bytes.
* **The entropy actor.** `user/entropy`, also in a domain of its own, is the
  driver's only client. It seeds a ChaCha20 key (the RustCrypto `chacha20`
  crate, pinned) with 64 device bytes, and answers `#random(n)` (up to
  2 KiB) by running ChaCha20 for 32 + n bytes: the first 32 replace the key,
  so earlier output cannot be recovered from its memory later. It reseeds
  with 32 device bytes every 1 MiB and every 60 s. Without a device it
  never answers with bytes; there is no fallback to timer jitter.
* **demo=entropy** draws 1 MiB and checks it, and `cargo xtask test` checks
  that two boots begin with different bytes.

Step 5, crypto and keys:

* **`sshcrypto`.** A `no_std` crate at the top level, shared by the guest,
  the build script and `xtask`: X25519, the `mlkem768x25519-sha256` hybrid
  (server side, plus a client side for tests), Ed25519 and
  `chacha20-poly1305@openssh.com`. It wraps pinned RustCrypto and dalek
  crates and writes no cryptography of its own. Host tests check RFC 7748,
  RFC 8032 and the packet cipher against its definition.
* **Keys at build time.** `kernel/build.rs` makes `target/ssh/` once: the
  host key (`ssh_host_ed25519_key.pub`, a `known_hosts` line for
  `[127.0.0.1]:*`), two test client keys (`id_test_admin`, `id_test_user`,
  OpenSSH format) and `authorized_keys`, which lists them with
  `stage-profile=admin` and `stage-profile=user` plus `$STAGE_SSH_KEYS` or
  `~/.ssh/id_ed25519.pub` as admin. `authorized_keys` goes on the disk. The
  host key's seed does not: the kernel maps it into the root domain on a
  secrets page (`SECRETS_BASE`).
* **The keeper.** `user/sshkeys`, in a domain of its own, gets the seed from
  root once (`#start`, badge 0 only), after which root wipes the page. It
  answers `#public` and signs exactly 32 bytes (`#sign`, an exchange hash);
  the private key never leaves it.
* **Bigger stacks, longer slices.** The memory actor's new `#stack(kib)`
  grows each hart's handler stack of a domain, up to 48 KiB, charged to its
  page budget: ML-KEM needs more than 16 KiB. A whole hybrid exchange takes
  longer than the default 20 ms slice, so the SSH connection domain will get
  a longer one, as the bench does (`load_with`, slice 100 ms).
* **demo=keys** checks the keeper and runs `user/cryptobench`.
* **Code size** (`.text`, riscv64imac, optimised): `sshkeys` 29 KiB,
  `cryptobench` (all of `sshcrypto`) 73 KiB, `entropy` 7 KiB, `rng` 6 KiB.

Step 6, the SSH transport:

* **`user/sshd`**, one program in two roles like `telnetd`. The server,
  supervised by root next to `telnetd`, listens on port 22 of shard 0 (at
  most eight connections) and asks root to `#load` `sshd` again as the
  connection actor, with a 48 KiB stack and a 100 ms slice. It gives the
  connection actor its connection and caretakers in front of the key
  keeper and the entropy actor. `ssh=off` is not needed: without entropy
  there is no server.
* **Routing in order.** The server keeps what the stack sent before the
  connection actor existed (the client speaks first), routes the
  connection to the actor and waits for the stack's answer, then hands
  over the early bytes and `#routed`. The actor holds routed bytes until
  then. `telnetd` now does the same.
* **The transport** (RFC 4253 with OpenSSH's extensions): version lines,
  `KEXINIT`, `mlkem768x25519-sha256` (preferred) or `curve25519-sha256`,
  the exchange hash signed by the keeper (`ssh-ed25519`), `NEWKEYS`,
  `chacha20-poly1305@openssh.com` both ways, strict key exchange
  (`kex-strict-s-v00@openssh.com`: `KEXINIT` first, sequence numbers reset
  at every `NEWKEYS`) and `EXT_INFO` with `server-sig-algs`. It rekeys
  after 1 GiB either way. `ssh-userauth` is accepted, and every
  authentication request answers failure with `publickey` (login is step
  7). The actor takes at most 40 KiB of input ahead (credit) and keeps at
  most 16 KiB unacknowledged at the stack.
* **`sshcrypto::rng`.** The connection actor draws 32 bytes from the
  entropy actor once and runs its own ChaCha20 with fast key erasure for
  cookies and ephemeral keys.
* **demo=ssh.** `cargo xtask test` runs the host's `ssh -v` against host
  port echo + 2 (5557 by default) twice, with `mlkem768x25519-sha256` and
  with `curve25519-sha256`. It checks the host key against
  `target/ssh/known_hosts`, `server-sig-algs`, and that user authentication
  is reached; then that the connection domain is killed and its
  caretakers revoked, and as many frames are in use as before. It needs
  OpenSSH 9.9 or newer: `$STAGE_SSH` names the `ssh` to run (CI builds
  9.9p1).

Step 7, SSH login and channels:

* **Login.** `publickey` with `ssh-ed25519` only (RFC 4252). The
  connection actor reads `authorized_keys` once, through a file system
  caretaker, before the key exchange. A query without a signature gets
  `PK_OK` only for a listed key; a signed request is checked over the
  session identifier. Keys are compared in constant time, every entry
  every time. The line's `stage-profile=admin|user` (default user) fixes
  the profile; your own key (`$STAGE_SSH_KEYS` or
  `~/.ssh/id_ed25519.pub`) is listed as admin. Six failures end the
  connection, and one that has not logged in 30 s after accept is closed.
  After login the server revokes the actor's entropy and file system
  caretakers; the key keeper's stays, for rekeying.
* **The session channel** (RFC 4254): one `session` channel with
  `pty-req`, `shell` and `window-change` (size recorded); `env`, `exec`,
  `subsystem`, forwarding and other channels are refused. `shell` makes
  the server have root load a shell under its domain and wire it like
  telnetd does, with the profile's capabilities behind caretakers and the
  connection actor as its terminal and report.
* **Profiles.** Admin: everything the console shell has (timer, spawn,
  memory, file system, root badge 6, names, tracer, every stack shard as
  a full client, the web workers), 15 caretakers. User: timer, spawn,
  memory, file system, root badge 7 and the stack's STATS badge, 6
  caretakers. Root grants the SSH server each source with GRANT.
* **Flow control.** The client gets a 64 KiB window, topped up as the
  shell takes the bytes (the shell's mailbox, through `#writable`).
  Shell output goes out as channel data within the client's window, and
  a shell's `#flush` is answered once its output has gone. When the
  shell exits: `exit-status` 0, EOF, CLOSE.
* **`crash ssh`** (console and admin shells) has root ask the SSH server
  to kill the actor domain of its oldest logged-in connection, the way a
  parser fault would; the server sees `#down` and tears that session
  down.

Step 8, hardening and numbers:

* **Per-source limit.** At most four connections from one address that
  have not logged in; a fifth is closed at accept (on top of the eight
  connections in all and the 30 s grace time).
* **Trace events.** Login and teardown are messages of their own
  (`#logged_in(profile)` and `#ended` from the connection actor to the
  server, then the caretakers' `#revoke` and the spawn actor's `#kill`),
  so `trace on` and `cargo xtask trace` show them in the causal graph.
* **Counts.** The memory actor's new `#counts` answers the actor slots
  and domains in use; the shell's `mem` prints them on a second line.
* **`spew`**, a disk program that writes 1 MiB to its terminal, waiting
  for `#flush` every 16 KiB, for the throughput number. A program that
  writes without ever flushing can outrun the session's 32 KiB output
  buffer; what does not fit is dropped and counted, as in telnetd.
* **demo=ssh logins** checks the limit, the trace and 100 logins in a
  row, and measures login time and throughput (see the test table).
  `-smp 1`, debug kernel: login to prompt about 76 ms including starting
  `ssh` on the host, 1 MiB of output in about 0.2 s.

Deviation from the design: the connection actor keeps its caretaker to
the key keeper until the session ends, because rekeying (after 1 GiB, or
when the client asks) needs a new signature. The entropy and file system
caretakers are revoked at login as planned.
