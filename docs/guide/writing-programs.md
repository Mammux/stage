# Writing a program

A program on the disk is started by the shell's `run`, in a domain of its
own, and talks to the world only through the capabilities it is given:
its terminal, and whatever it asks for through those. This page walks
through `user/primes`, which prints the first N primes. The concepts
behind it are in [reference/concepts.md](../reference/concepts.md).

## The shape of a program

A program is an actor: the kernel calls its handler once per message, and
the handler must return. There is no `main` loop and no blocking call.
Waiting for an answer means writing `async` code on an `rt::exec`
executor, which parks the task and resumes it when the reply arrives.

```rust
#![no_std]
#![no_main]

use core::fmt::Write;
use rt::program::Started;
use rt::abi::Delivery;
use rt::exec::Executor;

async fn main(start: Started) -> u64 {
    let mut console = start.console;
    let Some(n) = start.args.words().next().and_then(|w| w.parse::<u64>().ok()) else {
        let _ = write!(console, "usage: run primes N\r\n");
        return 1;
    };
    // ... find primes, write!(console, ...) a line at a time ...
    // Every few milliseconds, wait until the terminal has shown it all:
    if console.flush().await.is_err() {
        return 2;
    }
    0
}

static mut EXEC: Executor<1, 512> = Executor::new();
fn exec() -> &'static mut Executor<1, 512> {
    unsafe { &mut *core::ptr::addr_of_mut!(EXEC) }
}

fn handle(_state: usize, d: &'static Delivery) {
    if exec().deliver(d) {
        return; // an answer for a waiting task
    }
    let Some(Ok(start)) = Started::from(d).map(Started::keep) else { return };
    let _ = exec().spawn(async move {
        let code = main(start).await;
        let _ = start.console.flush().await;
        let _ = start.exit(code);
    });
}

rt::entry!(_start, handle);
```

* `Started::from(d)` recognises the `#start` message; `keep` moves its
  capabilities out of the receive window so they outlive this handler.
  `start.args` holds what was typed after the program name, and
  `start.timebase` the timer frequency.
* `write!(console, ...)` sends one `#write` message to the terminal.
  `console.flush().await` waits until the terminal has written
  everything, which also keeps a fast program from overrunning it.
* `start.exit(code)` answers the shell with `#exited(code)`. A program
  that dies instead makes the shell see `#broken`.
* `Executor<1, 512>` holds one task of up to 512 bytes. A task that does
  not fit panics at `spawn`, at run time.

## Keep each handler short

A handler that runs longer than the domain's slice (20 ms by default) is
killed. `primes` reads the clock while it works and ends each round after
5 ms with a `flush().await`, which ends the handler; the next round runs
when the answer comes. Use the same pattern for any long computation.

## Saying what it needs: the manifest

A program gets its console and nothing else unless it asks. It asks in
its manifest, one line in `main.rs`:

```rust
rt::manifest!(data, dir("www"));
```

The macro puts the list in the ELF section `.stage.manifest`, which the
root actor reads before it loads the program and grants exactly what is
listed, in `Setup` messages before `#start` (the kernel log says what,
for example `root: run notes: grants console data dir www`). A program
with no manifest, such as `hello`, gets only its console; one that asks
for something unknown is not run.

| Need | What the program gets |
|---|---|
| `workers` | the number of harts and what it needs to start actors in its own domain (`Setup::Workers`) |
| `timer` | the kernel's timer actor, for `#after` and `exec::within` (`Setup::Timer`) |
| `window` | a display capability, its own domain and actor, the timer and the wall clock, from the terminal window's shell (`Setup::Display`, `Own`, `Clock`) |
| `shells` | a capability to ask the root actor for shells (the terminal app) |
| `observe` | the trace service, `#snapshot` only (the monitor app) |
| `data` | a read-write directory of its own, `data/NAME`, made on first run (`Setup::Data`) |
| `dir("PATH")` | a read-only view of an existing directory (`Setup::Dir`; at most two) |
| `service("NAME")` | a client capability for a system service (`Setup::Service`; at most two), with a capability to the program itself for the service's events. Root knows two: `net`, the TCP/IP stack for `#connect` and `#ping` only ([Using the network](#using-the-network)), and `amqp`, a session of the running AMQP broker ([guide](amqp.md#using-it-from-a-program)); without `amqpd` running, a program that asks for `amqp` is not started |
| `listen(PORT)` | the TCP/IP stack, for listening on PORT only (`Setup::Listen`): a port from 1024 that no system service uses (not 7, 9, 13, 17, 19, 22, 23, 37, 79, 80 or 4433); any other port means the program is not run ([Using the network](#using-the-network)) |
| `provide("NAME")` | nothing granted: root asks this program for the sessions of service NAME (only `amqp`, which `amqpd` provides) |

`rt::program::Caps` collects all of it: call `caps.take(d)` in the
handler before `Started::from`, then `caps.data()` and `caps.dir(0)` give
`rt::fs::Fs` clients confined to those directories, `caps.workers` the
`Workers`, `caps.gui` the `Gui` and `caps.service("net")` a service's
capability. `user/notes` is the example: it
keeps its notes in `data/notes/notes.txt`, can list `www` but not write
there (`NotPermitted`), and holds no capability to anything else on the
disk. `Workers::take` and `Gui::take` still work for a program that
needs only those.

## Using several harts

One actor runs on one hart at a time, so a program that wants several
harts starts more actors. With `workers` and `timer` in its manifest,
a program gets `Setup::Workers`, the number of harts and what it needs
to start actors in its own domain, and `Setup::Timer`, the kernel's
timer. Collect both with `rt::program::Workers::take` in the handler.
`user/pprimes` (`rt::manifest!(workers, timer)`) is the example:

* **Say what the workers do as a trait.** `rt::actor!` turns
  `fn block(lo: u64, hi: u64, round: u64, trouble: u64) -> (u64, u64,
  Bytes<PAYLOAD_MAX>)` into a `Sieve` trait, which a worker implements,
  and a `SieveClient` the main actor asks with
  `SieveClient(cap).block(..).await`. A worker's handler is one line,
  `Worker.serve(d)`; no tags or data words by hand.
* **Let a team start and restart them.** An `rt::team::Team` starts each
  worker from an entry (the program's own `_start`) and a state word
  that tells the handler which actor it runs as, watches them, and
  restarts one that dies: `team.add(_start, i + 1, Restart::Permanent)`,
  `team.start(&workers)`, and `team.handle(d)` in the handler.
* The actors share the program's memory but can run at the same time on
  different harts, so a worker must not touch the main actor's statics.
* **Long-lived askers.** The main actor runs two `rt::exec` tasks per
  worker, so a worker has the next request while its last answer
  travels. Each asks its worker for a block, files the answer and asks
  for the next, so it never waits on one worker while others answer, and
  holds one ask, well inside the four an `exec` task can wait for. With
  nothing to ask it waits in `exec::notified(WAKE)`; the handler wakes
  it with `exec().notify(WAKE)` when there is work again. A task per
  request also works, but each spawn is work for the main actor, the
  serial part: with four workers that made 100,000 primes about 15%
  slower.
* **A watchdog, not a timer per request.** One `#after` at a time: every
  half second the main actor stops (`team.kill(i)`) a worker that has
  kept a request for over a second, and the team restarts it. For a
  single request, `rt::exec::within(timer, ticks, ..)` is simpler. A
  request whose worker died breaks with `#broken` and is asked again,
  so `run pprimes 5000 4 crash` and `hang` print exactly what `primes`
  does.
* Work cut into requests of a few milliseconds spreads by itself: once a
  hart's run queue holds more than one woken worker, an idle hart steals
  them. 100,000 primes take about a third of the time with four workers
  on four harts (`demo=shell pprimes`).
* Answers come back in any order. `pprimes` keeps a bounded window of
  blocks, prints a block once every block below it is printed, and hands
  out nothing past the window, so a slow worker holds the others up
  rather than filling memory.
* Before answering `#exited`, `team.stop()` the workers and drop the
  `Workers` capabilities (`drop_caps`).

## Using the network

With `service("net")` in its manifest, a program gets a client of the
TCP/IP stack that may open connections out, ping, bind UDP sockets and
resolve DNS names: it cannot listen on a TCP port (unless it also has
`listen(PORT)`), bind a UDP port below 1024 or change the stack.
`caps.net()` gives an `rt::net::Net`:

* `net.ping(ip).await` is the round trip in microseconds, or `None`
  after a second.
* `net.connect(ip, port).await` opens a TCP connection and answers a
  `Conn` once the handshake is done. `conn.write(bytes).await` queues
  bytes (`Full` past 16 KiB waiting), `conn.close()` sends FIN.
* The connection's `#data`, `#sent` and `#closed` come to the program's
  handler. An `rt::net::Inbox` keeps them for a task: call
  `inbox.take(d)` in the handler (before `caps.take(d)`, which would
  take a `#data` for `Setup::Data`) and wake the task with
  `Executor::notify`; the task reads with `inbox.read(buf)`, which gives
  the stack room for more. The stack never sends more than the inbox has
  room for, so nothing is dropped.
* `net.udp().await` binds a UDP socket to an ephemeral port (49152 and
  up), `net.udp_on(port).await` to one the program chooses (1024 and up);
  `udp.port` is the bound port, `udp.send(ip, port, bytes).await` sends
  one datagram (at most 1472 bytes), and `udp.close().await` releases
  the port. Datagrams arrive in the handler as `#datagram`:
  `rt::net::datagram(d)` borrows one, or `UdpInbox::take(d)` keeps the
  latest for a task (as an `Inbox` does for a connection). A program's
  UDP bindings belong to its stack capability; it may send only from
  its own bound port.
* `net.resolve(name).await` resolves an IPv4 address through the stack's
  DNS server (10.0.2.3 on QEMU's user network); `net.resolve_at(server,
  port, name).await` asks another server. It returns the address, or
  `Dead` after 3 s or when there is no A record.

A program may have 16 connections open at once. One it leaves open when
it ends is reset by the stack. `user/nc` (`run nc HOST PORT [TEXT]`,
`run nc -u HOST PORT [TEXT]`, `run nc resolve [SERVER PORT] HOST`,
`rt::manifest!(service("net"), listen(7000))`) is the example; from the
guest the host is 10.0.2.2.

With `listen(PORT)`, `caps.listener()` gives an `rt::net::Listener`:
`listener.listen(credit).await` starts listening on that port, each
connection arrives in the handler as an `#accepted` that
`rt::net::accepted(d)` turns into a `Conn`, and `listener.credit(n)`
gives credit for more. `conn.route(cap).await` sends a connection's
events to another actor of the program (`amqpd` gives each to an actor
of its own); until then the stack holds them. `run nc -l` takes one
connection on port 7000.

## Putting it on the disk

1. Make a crate under `user/` (copy `user/primes/Cargo.toml`) and add it to
   `members` in `user/Cargo.toml`.
2. In `kernel/build.rs`, add the directory to the `rerun-if-changed` list,
   the crate to `USER_CRATES` and the binary to `DISK_PROGRAMS`.
3. Build and boot: `cargo xtask run --args demo=shell`, then
   `run yourprogram`.

## A graphical program

The short way is the toolkit, `user/ui`: implement `ui::App` (make
widgets in `build`, react to `Action`s in `action`) and name the program
with `ui::app!`, which writes the handler, the statics and the manifest.
The host opens a window the size of the widget tree, draws only what
changed, opens the window again after a compositor restart, falls back
to a list window where the display refuses a surface (so the program
also shows on another instance), and exits cleanly on the close box.
[reference/ui.md](../reference/ui.md) has a complete example and the
widgets; `user/gallery` uses every one.

By hand: a program with `window` in its manifest, run from the terminal window's
shell, gets what it needs for a window, in three messages before
`#start`: collect them with
`rt::program::Gui::take` in the handler, as `user/clock` does.
`gui.display` is a display capability labelled with the program's name,
`gui.memory` and `gui.domain` make its `rt::display::Surface`, `gui.me`
mints its event capability (`rt::display::events_cap`), and `gui.timer`
with `gui.epoch_ns` give it the wall-clock time
(`rt::calendar::now_ns`). Draw with `rt::gfx`, present with
`Window::present`, and keep each handler short: the clock draws its dial
a band of rows at a time. When the window's close box sends `#close`,
close the window, drop the capabilities (they belong to the domain, not
the actor, so `rt::exit` alone leaves them, and the window, open), answer
`#exited` and exit. [subsystems/gui.md](../subsystems/gui.md) has the
details.

## Talking to services

Programs get only their terminal and what their manifest asks for. A
service such as the file system is reached through a capability the
program is given (`data` and `dir` in the manifest are file system
capabilities); the typed clients
(`Fs`, `Spawn`, `Memory`, `Console`) are in
[reference/protocols.md](../reference/protocols.md), and the lower-level
`ask` and `call` in [reference/rt.md](../reference/rt.md).
