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
`known_hosts` line, two test client keys and `authorized_keys`. Your own
`~/.ssh/id_ed25519.pub` (or the keys in `$STAGE_SSH_KEYS`) is added as an
admin key. Log in as any user name:

```sh
cargo xtask run --args demo=shell       # one terminal
ssh -p 5557 -o UserKnownHostsFile=target/ssh/known_hosts stage@127.0.0.1
ssh -p 5557 -o UserKnownHostsFile=target/ssh/known_hosts \
    -i target/ssh/id_test_user -o IdentitiesOnly=yes stage@127.0.0.1
```

| Profile | Keys | Can |
|---|---|---|
| admin | `stage-profile=admin` in `authorized_keys`; your own key | everything the console shell can, including `write`, `revoke`, `names`, `trace`, `push` |
| user | `stage-profile=user`, or no profile | read files, `run` programs, `ping` and `netstat`; not `write`, `revoke` or `names` |

`authorized_keys` is a file on the guest's disk, so an admin session can
change it with `write`. The server accepts only `ssh-ed25519` keys and
offers `mlkem768x25519-sha256` (OpenSSH 9.9 or newer) and
`curve25519-sha256`. Only interactive shells work: `ssh host command`,
`scp`, `sftp` and port forwarding are refused.

Limits: eight connections at once, four not-yet-logged-in connections
from one address, six failed attempts, and 30 seconds to log in.

How the servers work is in [subsystems/ssh.md](../subsystems/ssh.md).
