# Remote shells: telnet and SSH

For contributors working on `user/telnetd`, `user/sshd`, `user/sshkeys`,
`user/users`, `user/rng`, `user/entropy` and `sshcrypto`. How to log in is in
[guide/remote-shells.md](../guide/remote-shells.md); the step-by-step
build log is in [history/ssh-steps.md](../history/ssh-steps.md).

Each session is a shell of its own, in a domain of its own, with only the
capabilities its login profile allows. Nothing here is kernel code apart
from child domains (see [lifecycle.md](lifecycle.md)).

## Session shells

The shell program runs again as a session shell, in a new domain under
the server's, with fewer names. A command whose capability it lacks
answers "not permitted". A terminal sends typed text as `#bytes` with a
payload; the connection actor plays the shell's `console`, `tty` and
`report`, so `exit` ends the session. `run` passes the `tty` and the
shell's own domain, so a program writes to the session and dies with it.

## The servers

`telnetd` and `sshd` are each one program in two roles, each role in a
domain of its own, and both are supervised by root.

* **The server** listens on shard 0 (port 23, at most four sessions;
  port 22, at most eight connections and four not-yet-logged-in ones per
  source address). For each connection it asks root (badge 8) to `#load`
  the program again as the connection actor, then the shell.
* **Routing in order.** The client may speak first, so the server keeps
  what the stack sent before the connection actor existed, routes the
  connection to the actor (`#route`), waits for the stack's answer, then
  hands over the early bytes and `#routed`. The actor holds routed bytes
  until then. The server never sees session bytes afterwards.
* **Teardown**, whatever ended the session (exit, the peer, a `#down`):
  revoke the session's caretakers, kill the domains, close the
  connection. If the server dies, the kernel destroys the session domains
  with its domain and root restarts it.
* Login and teardown are messages of their own (`#logged_in(profile)`,
  `#ended`), so they show up in the trace.

## Profiles

The server puts a caretaker in front of every capability it gives a
session, and revokes them all at the end.

| Profile | Who | Capabilities |
|---|---|---|
| guest | every telnet session | timer, spawn, memory, read-only file system, root badge 7, the stack's STATS badge |
| user | a local `alice` account, a remote `name@instance` principal, or SSH keys marked `stage-profile=user` (the default) | the same as guest; named/remote principals get a namespace as `fs` and a session root badge instead of the raw disk and badge 7 |
| admin | local `admin` or SSH keys marked `stage-profile=admin` | what the console shell has: also the writable file system, root badge 6, names, tracer, every stack shard and the web workers; a named admin gets its namespace as `fs` and a session root badge with the admin bit |

The SSH server also gets an unbadged users capability from root. A
connection actor asks it for `#keys(principal)` during public-key login
(early packet handling waits while the lookup is in flight). Local
accounts and remote `name@instance` principals come from `user/users`
(the latter through `users@instance` across a link); an unknown bare name
falls back to the server's legacy `authorized_keys` table. After login
(`#logged_in(profile, mode)` with the principal name as payload), a named
or remote session asks users `#open(principal)` for its namespace and
root `#newsession` for a session-badged root capability, which replaces
the `fs` and `root` profile entries. Teardown kills the session domains,
tells users `#end(sid)` and root `#endsession(sid)`, and drops the
namespace capability. See [users.md](users.md).

## Entropy and keys

* **`user/rng`** drives virtio-rng: `#read(n)` up to 256 bytes.
* **`user/entropy`** is the driver's only client. It seeds a ChaCha20 key
  with 64 device bytes and answers `#random(n)` (up to 2 KiB) with fast
  key erasure; it reseeds every 1 MiB and every 60 s. Without a device it
  never answers, and there is no SSH server.
* **`sshcrypto`** (a top-level `no_std` crate shared by the guest, the
  build script and `xtask`) wraps pinned RustCrypto and dalek crates:
  X25519, the `mlkem768x25519-sha256` hybrid, Ed25519 and
  `chacha20-poly1305@openssh.com`. It writes no cryptography of its own.
* **Keys at build time.** `kernel/build.rs` makes `target/ssh/` once: the
  host key, a `known_hosts` line, two test client keys and
  `authorized_keys`. `authorized_keys` goes on the disk; the host key's
  seed does not: the kernel maps it on a secrets page in the root domain.
* **The keeper** (`user/sshkeys`) gets the seed from root once, after
  which root wipes the page. It answers `#public` and signs exactly 32
  bytes (`#sign`); the private key never leaves it.

## The SSH connection actor

* Runs with a 48 KiB stack and a 100 ms slice, because ML-KEM needs more
  than 16 KiB of stack and a hybrid key exchange takes about 21 ms.
* **Transport** (RFC 4253 with OpenSSH's extensions): `mlkem768x25519-sha256`
  (preferred) or `curve25519-sha256`, `ssh-ed25519` host key,
  `chacha20-poly1305@openssh.com`, strict key exchange, `EXT_INFO` with
  `server-sig-algs`, rekeying after 1 GiB.
* **Login** (RFC 4252): `publickey` with `ssh-ed25519` only. The users
  service (or, for a legacy bare name, `authorized_keys` read once
  through a file system caretaker) supplies the permitted keys; keys are
  compared in constant time. Six failures, or 30 s without login, end the
  connection. After login the entropy, file system and users caretakers
  are revoked; the key keeper's stays, for rekeying.
* **Channels** (RFC 4254): one `session` channel with `pty-req`, `shell`
  and `window-change`. `exec`, `subsystem`, `env` and forwarding are
  refused. The client gets a 64 KiB window, topped up as the shell takes
  bytes.
* Session output beyond 32 KiB that the client has not taken is dropped
  and counted, so programs that write a lot wait for `#flush`.
