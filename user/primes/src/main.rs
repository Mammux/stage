//! `run primes N`: the first N primes, ten to a line.
//!
//! N can be large, so the work is cut into rounds: a round tests numbers
//! for `ROUND_MS`, then waits for the console's `#flush`. Waiting ends the
//! handler, so no handler runs much longer than a round (well inside the
//! 20 ms slice), and the console is never sent more than it can show.
#![no_std]
#![no_main]

use core::fmt::{self, Write};

use protocols::program::Started;
use rt::abi::Delivery;
use rt::exec::Executor;

const PER_LINE: usize = 10;
const ROUND_MS: u64 = 5;

/// Whether `n` is a prime, by trial division.
fn is_prime(n: u64) -> bool {
    n >= 2 && (2..).take_while(|k| k * k <= n).all(|k| n % k != 0)
}

async fn main(start: Started) -> u64 {
    let mut console = start.console;
    let Some(n) = start.args.words().next().and_then(|w| w.parse::<u64>().ok()) else {
        let _ = write!(console, "usage: run primes N\r\n");
        return 1;
    };
    let round = (start.timebase * ROUND_MS / 1000).max(1);
    let mut line = [0; PER_LINE];
    let (mut found, mut len) = (0, 0);
    let mut k = 1;
    while found < n {
        // One round. The clock is read for every candidate, so even when
        // primes get far apart no round overshoots by more than one test.
        let began = rt::time();
        while found < n && rt::time() - began < round {
            k += 1;
            if !is_prime(k) {
                continue;
            }
            line[len] = k;
            len += 1;
            found += 1;
            if len == PER_LINE || found == n {
                if write!(console, "{}\r\n", Spaced(&line[..len])).is_err() {
                    return 2;
                }
                len = 0;
            }
        }
        if console.flush().await.is_err() {
            return 2;
        }
    }
    0
}

/// Numbers separated by spaces.
struct Spaced<'a>(&'a [u64]);

impl fmt::Display for Spaced<'_> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let mut sep = "";
        for n in self.0 {
            write!(f, "{sep}{n}")?;
            sep = " ";
        }
        Ok(())
    }
}

static mut EXEC: Executor<1, 512> = Executor::new();

fn exec() -> &'static mut Executor<1, 512> {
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
