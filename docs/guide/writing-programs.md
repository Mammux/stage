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
