//! A program that lives on the disk image (milestone 7). The shell's
//! `run hello` has the root actor read it through the file system actor,
//! load it into a fresh domain and send it `#start` with the console
//! driver in caps[0] and the shell's continuation: the program writes to
//! the console and answers the shell with `#exited(code)`.
#![no_std]
#![no_main]

use core::fmt::Write;

use protocols::program::Started;
use rt::abi::Delivery;

fn hello(_state: usize, d: &Delivery) {
    let Some(start) = Started::from(d) else { return };
    rt::println!("hello: started");
    let mut console = start.console;
    let mut primes = [0u32; 10];
    let (mut found, mut n) = (0, 2u32);
    while found < primes.len() {
        if (2..n).take_while(|k| k * k <= n).all(|k| n % k != 0) {
            primes[found] = n;
            found += 1;
        }
        n += 1;
    }
    let _ = write!(
        console,
        "hello: I was loaded from the disk image. The first primes: {}\r\n",
        Spaced(&primes)
    );
    let _ = start.exit(0);
}

/// Numbers separated by spaces.
struct Spaced<'a>(&'a [u32]);

impl core::fmt::Display for Spaced<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        for (i, n) in self.0.iter().enumerate() {
            if i > 0 {
                f.write_str(" ")?;
            }
            write!(f, "{}", n)?;
        }
        Ok(())
    }
}

rt::entry!(_start, hello);
