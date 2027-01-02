# Users and per-user namespaces

`user/users` is a built-in actor started by root after the disk and before
the SSH server. It combines a local account table, a session namespace
actor for each login and revocable home delegations across linked
instances. `user/root/src/users.rs` keeps the side root needs: per-session
root capabilities and the namespace capability a session's `#run` uses.

## Accounts and principals

A principal is `NAME` on its home instance or `NAME@INSTANCE` elsewhere.
The build writes `accounts`, one line per local account:

```
alice user <64 hex digits of the Ed25519 public key>
admin admin <64 hex digits>
```

`alice` uses `id_test_user`; `admin` uses `id_test_admin`. A bare local
name uses this table. An unknown local name falls back to the legacy
`authorized_keys` login (`stage` with `stage-profile=...`), which keeps the
old SSH demos and any key in `authorized_keys` working. A name containing
`@` is resolved through the link: beta's users service asks
`users@alpha`, alpha answers `#keys(alice)`, and beta verifies the SSH
signature against those keys. A remote principal always gets the local
`user` profile; local `admin` gets the `admin` profile.

The protocol is `protocols::users` (`user/protocols/src/users.rs`):
`#keys`, `#open`, `#end`, `#delegate`, `#undelegate` and `#home`, with
`Keys`, `Opened`, `Home`, `Ok` and `Error` answers.

Capabilities to the service are distinguished by badge:

* **0** — root and the SSH server, trusted for every request.
* **`LOCAL_BADGE` + `tag_of(name)`** — a local session's users capability
  (given to its shell), allowed to delegate or undelegate only that
  account's home.
* **`PEER_BADGE` + `tag_of(instance)`** — the capability root offers a
  linked peer, allowed only `#keys` and `#home`. The peer tag is checked
  against the delegation records, so a peer cannot claim another peer's
  delegations.

## Session namespaces

`#open(principal)` creates a namespace actor in the users service domain
(up to eight live sessions at once). The actor speaks the ordinary
file-system protocol and composes mounts as capabilities:

| Mount | Source |
|---|---|
| `/system` | the disk root behind a read-only capability badged `HIDE_PRIVATE`; `home`, `tmp` and `accounts` are hidden from paths, listings, `#dir` and indexed reads |
| `/home` | local: `home/NAME`; remote: the delegated home capability; without one: a transient `tmp/sSID/home` |
| `/data` | `home/NAME/data` (or the delegated home's `data` directory), created on demand |
| `/tmp` | `tmp/sSID/tmp`, removed when the session ends |
| `/www` | `www`, read-only |

The namespace actor routes paths by their first component and forwards
requests to the mount's fs capability. It translates file indices: an
`#open` answer gets the mount id in the high 32 bits, so `#read` reaches
the right mount (and across a link for a remote home). `#dir` returns the
underlying directory capability confined to that subtree; a `#dir` from
the `HIDE_PRIVATE` system capability keeps the bit, so the filtered view
cannot be widened back to the raw disk root.

`#open` answers with the session id and the namespace capability; sshd
sends that capability to root (`#newsession`) and receives a root
capability badged for the session (`CLIENT | 0x400 | admin << 4 | sid`).
The shell gets that root capability and its namespace as `fs`. Root's
`#run` sees the session badge, looks up the stored namespace capability
for the session, and grants the program's `data` and `dir` capabilities
from it instead of the whole disk. Program files are still loaded from
root's system disk. On teardown sshd sends `#end(sid)` to users and
`#endsession(sid)` to root; users stops the namespace actor, drops its
mount capabilities and removes `tmp/sSID`.

## Delegation and revocation

A local session's `delegate PEER` command sends `#delegate` through its
badged users capability. The service creates a caretaker
(`caretaker_giving`) in front of a `home/NAME` directory capability and
records `(account, peer name, peer tag, forward, revoke)`. `undelegate
PEER` revokes that caretaker and drops the record.

A peer asks for the delegated home with `#home(NAME)` on the capability
root offered it for that link. Users checks the peer tag against the
record and returns a SEND-only copy of the caretaker's forward capability.
Because returned capabilities go through the caretaker membrane, the
`data` subdirectory capability beta derives from it is revoked with it.
The `HOME` capability is mounted as `/home` in beta's namespace; writes
through it are ordinary fs requests across the bridge to alpha's disk.
If no delegation exists (or the link is down), the remote login still
succeeds with a transient local home under `tmp/sSID/home`.

## Links

Root offers the users actor to each peer with `#offer("users", cap)`
after the link comes up, badged with the peer's tag, and looks up the
peer's offered `users` capability into the name server as `users@NAME`
(the same pattern as `fs@NAME`). Link loss unregisters both. The link
wire is unchanged: the users capability and delegated home capabilities
cross as ordinary bridge exports and proxies.

## Limitations

See [TODO.md](../../TODO.md#users).
