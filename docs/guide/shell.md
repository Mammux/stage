# The shell

The shell is a user program in its own domain. The console shell (in
`demo=shell`) holds every capability; remote session shells run the same
program with fewer, and a command whose capability is missing answers
"not permitted" (see [remote-shells.md](remote-shells.md)). While a
command runs, typed input queues; when it ends, the prompt comes back.

## Commands

| Command | What it does | Needs |
|---|---|---|
| `help` | lists the commands | |
| `lisp` | enter the Lisp REPL; use `,quit` to return to the shell | |
| `echo <text>` | prints the text | |
| `time` | the time since boot | |
| `mem` | kernel heap, frames, buffers, actors and domains in use | memory |
| `ls [DIR]` | lists a directory (the working one by default) and the free space; `ls beta:` the linked instance beta's | file system |
| `cd [DIR]` | changes the working directory (`cd` alone: the top) | file system |
| `pwd` | prints the working directory | file system |
| `mkdir <dir>` | makes a directory | writable file system |
| `rmdir <dir>` | removes an empty directory (`rm` does too) | writable file system |
| `mv <from> <to>` | renames or moves a file or directory in one step; into `<to>` if it is a directory. A file at `<to>` is replaced | writable file system |
| `run <program> [args] [&]` | loads a program from the disk into a new domain and waits for it to exit; up to 112 bytes of arguments. With `&` the prompt comes back at once, and the shell says when the program exits (two at a time). In the terminal window, the program also gets a display, so a graphical program opens a window. `run beta:hello` reads the program from the linked instance beta's disk and runs it here | |
| `NAME:run <program> [args]` | runs the program on the linked instance `NAME`, writing to this terminal: `beta:run hello`; names in the command are `NAME`'s (`beta:run alpha:hello` has beta read alpha's `hello`) | |
| `cat <file>` | prints the first 16 KiB of a file | file system |
| `write <file> <text>` | writes a file (replaces it if it exists) | writable file system |
| `cp <from> <to>` | copies a file | writable file system |
| `sum <file>` | an FNV-1a checksum, to compare copies | file system |
| `rm [-r] <path>` | removes a file or an empty directory; with `-r`, a directory and everything in it, in one step | writable file system |
| `revoke` | revokes the shell's file system capability; `ls` then fails with `Dead` | console or admin |
| `crash` | makes a helper actor in the shell's domain fault; the shell survives | |
| `crash blk\|fs\|console\|shell\|net\|web\|web1..web3\|tcpip\|tcpip1..tcpip3\|echod\|inetd` | makes that service fault; its supervisor restarts it and the command answers once it is back. Restarting `shell` prints a fresh prompt; restarting `tcpip` or `tcpip1..3` loses that shard's connections but re-registers the built-in listeners | console or admin |
| `crash ssh` | kills the oldest logged-in SSH connection's domain | console or admin |
| `spin` | starts a helper that never returns; the kernel kills it after its slice | |
| `names` | lists the name server's entries | admin |
| `trace on\|off\|dump` | drives the event trace ([tracing.md](tracing.md)) | admin |
| `trace filter [dD.aI\|-dD.aI\|clear]` | keeps only events involving the selected actors (empty filter: all) | admin |
| `ping [address]` | ICMP echo, to the gateway 10.0.2.2 by default | network |
| `netstat` | frames, connections, retransmissions and rings, summed over the stack shards | network |
| `netloss <n>` | the stack drops every `n`th TCP data segment it sends | admin |
| `push <text>` | sends an event to every `/events` subscriber of the web server | admin |
| `links` | this instance's name and its links to other instances: up (with session number), linking, retrying or lost (and why), with counters | console or admin |
| `link connect [IP:]PORT` | links to the instance there (default IP 10.0.2.2, the host) and says with whom; an outbound link that cannot connect yet keeps retrying in the background | console or admin |
| `link close NAME` | closes the link to NAME and stops retrying it; `links` then shows it lost with "closed by this side" | console or admin |
| `link rekey NAME` | derives fresh keys for the up link to NAME in band | console or admin |
| `link revoke NAME` | removes NAME from the in-memory trust table, closes its link and refuses future handshakes | console or admin |
| `link tamper NAME` | test hook: the next frame to NAME goes out with a bit flipped, so NAME ends the link | console or admin |
| `delegate PEER` | a named local account's session grants the linked instance `PEER` access to its home directory (read-write), through a revocable caretaker | local named session |
| `undelegate PEER` | revokes that delegation; open peer sessions lose the mounted home | local named session |
| `exit` | ends the shell (and a remote session) | |

## The Lisp REPL

Type `lisp` at the shell prompt, then enter one expression per line.
The evaluator supports integer arithmetic (`+`, `-`, `*`, `/`), numeric
comparisons, `if`, `define`, quoted lists, `list`, `cons`, `car`, `cdr`,
`null?` and `not`. `t` is true and `nil` is false or the empty list.
Bindings persist until the shell exits.

```lisp
(define x 40)
(+ x 2)
'(hello stage)
(if (> x 10) 'large 'small)
```

The REPL prints one result or a concise error for each input. Enter
`,help` for a summary of forms and `,quit` to return to the shell. This
is a deliberately small, bounded interpreter: integers are signed 64-bit,
symbols are at most 16 ASCII bytes, and each expression has at most 32
nested forms.

With links to other instances (see
[networking.md](networking.md#linking-instances)), a file name
`NAME:FILE` is on the instance `NAME`'s disk: `ls beta:`,
`cat beta:readme`, `sum beta:hello`, and `cp beta:readme mine` to copy a
file here. Other instances publish their read-only file system, so
`write`, `rm` and `cp` to a `NAME:` file answer "not permitted". These
need the `names` capability (the console shell has it).

`run beta:hello` reads `hello` from beta and runs it here, with what any
`run` gives a program: this terminal and its own domain under the
shell's. `beta:run hello` has beta load `hello` from its own disk and
run it there, writing to this terminal, and waits for it as `run` does.
A program run for another instance gets only a console (nothing else of
that instance's), that peer's budgets from its `peers` entry (by default
10 s of CPU, 4 MiB of pages and 256 KiB of kernel memory), and ends if
the link goes; the shell then says why (`run: it used its CPU budget
(10 s)`, or `run: no answer (#broken)`). A peer marked `no-run` refuses
the run with `run: the peer may not run programs here`.
Each instance runs one program at a time for each linked instance.

## Programs on the disk

| Program | What it does |
|---|---|
| `hello` | prints a greeting and the first primes |
| `checksum ALGORITHM [MESSAGE]` | prints the hex digest of MESSAGE (the bytes after ALGORITHM, empty by default) from the pure checksum actor; ALGORITHM is `SHA256` or `SHA512` |
| `primes N` | prints the first N primes, in short rounds so it never nears the slice |
| `pprimes N [WORKERS] [quiet] [crash\|hang]` | the same primes found by WORKERS worker actors (1 to 8, one per hart by default) that run on several harts at once; `quiet` prints only the Nth prime and the time it took; `crash` and `hang` make one worker fault or never answer, to show it restarted with nothing lost |
| `notes [add TEXT \| www]` | keeps notes in a directory of its own, `data/notes` (its manifest asks for `data` and a read-only `www`): `notes` prints them, `notes add TEXT` adds one, `notes www` lists `www` and shows that writing there is refused |
| `nc HOST PORT [TEXT]` | a small netcat (its manifest asks for `service("net")`): pings HOST (an address or a DNS name), connects to HOST:PORT, sends TEXT and a newline, prints what comes back until the peer closes. `nc -u HOST PORT [TEXT]` sends one UDP datagram and prints its reply; `nc resolve [SERVER PORT] HOST` resolves an IPv4 address (default server 10.0.2.3); `nc check` shows that the stack refuses `#listen` and `#lossy` through its capability; `nc crash HOST PORT` dies with the connection open, which the stack then resets. The host is 10.0.2.2 |
| `nc -l` | listens on TCP port 7000 (its manifest also asks for `listen(7000)`), greets the one connection it takes and prints what comes back. From the host: `nc localhost 5561` |
| `ping [HOST] [COUNT]` | sends COUNT (default 4, at most 100) ICMP echo requests to HOST (default 10.0.2.2, an address or DNS name) and prints each round trip and a summary; its manifest asks for `service("net")` |
| `amqpd` | the AMQP 0-9-1 broker on port 5672 (manifest `listen(5672)` and `provide("amqp")`); start it with `run amqpd &` ([guide](amqp.md)) |
| `amqpcat sub\|pub\|get ...` | a client of `amqpd` (its manifest asks for `service("amqp")`): `sub QUEUE N [crash]` consumes N messages, `pub QUEUE N TEXT` publishes TEXT N times (`#SIZE`: SIZE bytes), `get QUEUE` takes one. Not run without `amqpd` |
| `spew` | writes 1 MiB to its terminal (for throughput) |
| `burn [SECONDS]` | uses the CPU, a dot every 5 ms round, for SECONDS or until stopped (for budgets) |
| `clock` | an analog clock in a window, with the date as its title; run it from the terminal window with `run clock &`, close it with its close box. Elsewhere it has no display, says so and exits with code 1 |
| `monitor` | the system monitor: harts, the busiest domains (actors, mailboxes, CPU, budgets, pages, what each program was granted) and the messages between them, once a second; run it from the terminal window with `run monitor &` (`beta:run monitor &` watches a linked instance), close it with its close box. Elsewhere it has no display, says so and exits with code 1 |
| `editor FILE` | edit a UTF-8 file in `data/editor`; run `run editor FILE &` from a terminal window |
| `term [COLS ROWS]` | a terminal window running a shell of its own; `run term &` from the terminal window, or `beta:run term &` for a shell on the linked instance `beta` in a window here. PageUp/PageDown scroll back through 200 lines of history; basic ANSI cursor and erase sequences, SGR colours and styles, the alternate screen and cursor visibility work. The close box types `exit`, and once the shell has exited it closes the window |

`ls` shows everything else on the disk: the web server's directory
`www`, `authorized_keys`, and whatever you have written. A named account's
SSH session gets a per-user namespace instead of the raw disk (`ls` at
the top lists `system`, `home`, `data`, `tmp` and `www`; see
[remote-shells.md](remote-shells.md)). The network itself also serves
echo (7), discard (9), daytime (13), qotd (17), chargen (19), time (37)
and finger (79); from the host their forwarded ports are listed in
[networking.md](networking.md).

## The editor

`run editor note &` opens `data/editor/note`, or starts an empty file if
it does not exist. Paths are relative to `data/editor`; parent directories
must already exist. The editor cannot access files outside that directory.
Files must be UTF-8 and at most 8192 bytes. A file that is too large or
not UTF-8 is refused, not truncated. Concurrent editors do not coordinate
writes to the same file.

| Keys | Action |
|---|---|
| `C-b`, `C-f`, `C-p`, `C-n` | Move left, right, up, down (arrow keys also work) |
| `C-a`, `C-e` | Start or end of line (Home and End also work) |
| `C-h`, Backspace; `C-d`, Delete | Delete the previous or next character |
| `C-k`, `C-y` | Kill to the end of the line, then yank; at the end, `C-k` kills the newline |
| `C-x C-s` | Save |
| `C-x C-c` | Quit; repeat to discard unsaved changes |
| `C-g` | Cancel a quit warning |

The close box also warns about unsaved changes; click it again to discard
them. The status line marks modified text with `*` and reports save
errors. Text scrolls to follow the cursor. Tabs occupy one display cell.

## Files

The disk is 16 MiB with up to 511 files and directories. A name is 1 to
32 bytes with no spaces or `/`; a path is names separated by `/`, from
the working directory, or from the top if it starts with `/`. The shell
works out `.` and `..` itself. `ls` shows a directory as `name/` with
how many entries it has. A write becomes visible only when it is complete: a crash or
a killed QEMU leaves the old file intact. A file is one contiguous run
while it is written, but when no other file is being written the file
system compacts live files toward the start of the disk before reserving
space, so free space merges and a file may be larger than any run that
was free before. A file larger than every free run cannot move, so in
that case free space can stay fragmented. See
[subsystems/storage.md](../subsystems/storage.md).
