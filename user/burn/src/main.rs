//! `run burn [SECONDS]`: uses the CPU, for budget tests (remote run,
//! step 5). It works in rounds of `ROUND_MS`, each ending with a dot and
//! a console `#flush`, so no handler nears its slice and the console's
//! pace leaves the hart to others now and then; with SECONDS it stops
//! after that much time and exits 0, without it runs until its domain is
//! killed. `run burn SECONDS quiet` writes nothing, only waits for the
//! console's `#flush` after each round (`demo=monitor`, which runs it from
//! the console shell, where dots would split the log lines it checks).
#![no_std]
#![no_main]

use core::fmt::Write;

use rt::program::Started;
use rt::abi::Delivery;
use rt::exec::Executor;

const ROUND_MS: u64 = 5;

async fn main(start: Started) -> u64 {
    let mut console = start.console;
    let secs = start.args.words().next().and_then(|w| w.parse::<u64>().ok());
    let quiet = start.args.words().any(|w| w == "quiet");
    if !quiet {
        let _ = write!(console, "burn: using the CPU{}\r\n", if secs.is_some() { " for a while" } else { " until stopped" });
    }
    let round = (start.timebase * ROUND_MS / 1000).max(1);
    let began = rt::time();
    let mut x: u64 = 1;
    let mut dots = 0u64;
    loop {
        if secs.is_some_and(|s| rt::time() - began > s * start.timebase) {
            if !quiet {
                let _ = write!(console, "burn: done ({})\r\n", x & 0xff);
            }
            return 0;
        }
        let r = rt::time();
        while rt::time() - r < round {
            x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        }
        dots += 1;
        let end = if dots % 64 == 0 { ".\r\n" } else { "." };
        if (!quiet && console.write(end.as_bytes()).is_err()) || console.flush().await.is_err() {
            return 2;
        }
    }
}

static mut EXEC: Executor<1, 256> = Executor::new();

fn exec() -> &'static mut Executor<1, 256> {
    unsafe { &mut *core::ptr::addr_of_mut!(EXEC) }
}

fn handle(_state: usize, d: &'static Delivery) {
    if exec().deliver(d) {
        return;
    }
    let Some(Ok(start)) = Started::from(d).map(Started::keep) else { return };
    let _ = exec().spawn(async move {
        let code = main(start).await;
        let _ = start.console.flush().await;
        let _ = start.exit(code);
    });
}

rt::entry!(_start, handle);
