# Remote shells

`demo=shell` runs a telnet server and an SSH server. Each session gets a
shell of its own, in a domain of its own, with only the capabilities its
profile allows. Ending the session (or the connection dropping) revokes
every one of them and destroys the session's domains.

## Telnet

```sh
telnet 127.0.0.1 5558
```

Every telnet session gets the **guest** profile: it can `ls`, `cat` and
`run` programs, but not write files, revoke, crash services, list names
or trace. At most four sessions run at once. Boot with `telnet=off` to
start no telnet server.

## SSH

The build makes keys under `target/ssh/` once: the host key, a
`known_hosts` line, test client keys, `authorized_keys` and `accounts`.
Two local accounts are in `accounts`: **alice** (the `id_test_user` key,
user profile) and **admin** (the `id_test_admin` key, admin profile). Your
own `~/.ssh/id_ed25519.pub` (or the keys in `$STAGE_SSH_KEYS`) is added as
an admin key to `authorized_keys`:

```sh
cargo xtask run --args demo=shell       # one terminal
ssh -p 5557 -o UserKnownHostsFile=target/ssh/known_hosts stage@127.0.0.1
ssh -p 5557 -o UserKnownHostsFile=target/ssh/known_hosts \
    -i target/ssh/id_test_user -o IdentitiesOnly=yes stage@127.0.0.1
ssh -p 5557 -o UserKnownHostsFile=target/ssh/known_hosts \
    -i target/ssh/id_test_user -o IdentitiesOnly=yes alice@127.0.0.1
```

A legacy `stage` login uses `authorized_keys` and its profile, with the
old read-only (user) or full-disk (admin) file system capability. A named
account (`alice`, `admin`) gets a **per-user namespace** instead:

- `/system` is the disk's programs and files, read-only; `home`, `tmp`
  and `accounts` are hidden there.
- `/home` is `home/NAME`, writable, and `/data` is `home/NAME/data`;
  programs' `data` and read-only `dir PATH` manifests resolve there.
- `/tmp` is a session scratch directory removed when the session ends.
- `/www` is the web server's directory, read-only.

`ls` at the top lists the mounts. `write home/notes ...`, `cat
home/notes`, `run notes add ...` and `run notes` work in the namespace;
`write system/nope ...` is refused.

### A remote principal over a link

With two linked instances, log in to beta as `alice@alpha`: beta asks
alpha's users service for alice's keys, verifies the SSH signature against
them, and creates a session for `alice@alpha`. Without a delegation the
remote session gets a **transient local home** on beta for the duration
of the session.

A local alice session on alpha can delegate her home to beta:

```
stage> delegate beta
delegate: granted home to beta
```

A new login on beta as `alice@alpha` then mounts alpha's home as `/home`
(reads and writes cross the link). `undelegate beta` on alpha revokes the
delegation through its caretaker: an open beta session's home mount stops
working, and a new login gets a fresh transient local home. Delegation is
per account and peer; a remote session has no `delegate` command.

| Profile | Keys | Can |
|---|---|---|
| admin | local `admin` account; `stage-profile=admin` in `authorized_keys`; your own key | everything the console shell can, including `write`, `revoke`, `names`, `trace`, `push`; a named admin's writes go through its namespace |
| user | local `alice` account; remote `name@instance`; `stage-profile=user` or no profile in `authorized_keys` | read files, `run` programs, `ping` and `netstat`; not `revoke` or `names`; a named/remote user writes only its namespace home, data and tmp |

`authorized_keys` is a file on the guest's disk, so an admin session can
change it with `write`. `accounts` is a disk file too. The server accepts
only `ssh-ed25519` keys and offers `mlkem768x25519-sha256` (OpenSSH 9.9 or
newer) and `curve25519-sha256`. Only interactive shells work: `ssh host
command`, `scp`, `sftp` and port forwarding are refused.

Limits: eight connections at once, four not-yet-logged-in connections
from one address, six failed attempts, and 30 seconds to log in.

How the servers work is in [subsystems/ssh.md](../subsystems/ssh.md) and
the users service in [subsystems/users.md](../subsystems/users.md).
