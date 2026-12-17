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

## Using several harts

One actor runs on one hart at a time, so a program that wants several
harts starts more actors. Before `#start`, every program gets
`Setup::Workers`: the number of harts and what it needs to start actors
in its own domain. Collect it with `rt::program::Workers::take` in the
handler and start each actor with `workers.start(entry, state)`, where
`entry` is the program's own handler entry (`_start as *const () as
u64`) and `state` tells the handler which actor it is running as.
`user/pprimes` is the example:

* The actors share the program's memory but can run at the same time on
  different harts, so a worker must not touch the main actor's statics.
  Its handler works from the message and answers it; `pprimes`'s workers
  are plain functions with no executor.
* The main actor asks each worker with `rt::send(worker, REPLY_NEW, ..)`
  and recognises the answers by their badge in its handler, so it never
  waits on one worker while others answer. It keeps two requests queued
  at each worker, so a worker has the next one while its last answer
  travels.
* Work cut into requests of a few milliseconds spreads by itself: once a
  hart's run queue holds more than one woken worker, an idle hart steals
  them. 100,000 primes take a quarter of the time with four workers on
  four harts (`demo=shell pprimes`).
* Answers come back in any order. `pprimes` keeps a bounded window of
  blocks, prints a block once every block below it is printed, and hands
  out nothing past the window, so a slow worker holds the others up
  rather than filling memory.
* The workers end once nothing refers to them: drop their capabilities,
  and the `Workers` ones (`drop_caps`), before answering `#exited`.

## Putting it on the disk

1. Make a crate under `user/` (copy `user/primes/Cargo.toml`) and add it to
   `members` in `user/Cargo.toml`.
2. In `kernel/build.rs`, add the directory to the `rerun-if-changed` list,
   the crate to `USER_CRATES` and the binary to `DISK_PROGRAMS`.
3. Build and boot: `cargo xtask run --args demo=shell`, then
   `run yourprogram`.

## A graphical program

A program run from the terminal window's shell also gets what it needs
for a window, in three messages before `#start`: collect them with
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

Programs get only their terminal. A service such as the file system is
reached through a capability the program is given; the typed clients
(`Fs`, `Spawn`, `Memory`, `Console`) are in
[reference/protocols.md](../reference/protocols.md), and the lower-level
`ask` and `call` in [reference/rt.md](../reference/rt.md).
