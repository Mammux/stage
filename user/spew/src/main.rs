//! A disk program for the SSH benchmark (SSH design, step 8): writes
//! 1 MiB to its console, 2 KiB at a time, waiting for `#flush` every
//! 16 KiB so a terminal that buffers (an SSH session) is never
//! overrun; then `spew: done` and `#exited(0)`.
//!
//! `run spew ansi` instead writes a short ANSI escape, SGR, alternate
//! screen and scrollback exercise for `demo=term`: clear and cursor
//! position, erase line, 30 numbered lines (more than the terminal's 24
//! rows), an alternate screen that must leave the main screen alone,
//! coloured and styled cells, then a marker on row 2 with the cursor
//! visible and left at the bottom for the shell's prompt.
#![no_std]
#![no_main]

use core::fmt::Write as _;

use rt::program::Started;
use rt::abi::{Delivery, PAYLOAD_MAX};
use rt::console::Console;
use rt::exec::Executor;

const TOTAL: usize = 1 << 20;
const FLUSH_EVERY: usize = 16 * 1024;

static mut EXEC: Executor<1, 256> = Executor::new();

fn exec() -> &'static mut Executor<1, 256> {
    unsafe { &mut *core::ptr::addr_of_mut!(EXEC) }
}

async fn spew(start: Started) {
    let console = start.console;
    // Lines of 64 bytes: "spew NNNNNN " and letters, then CR LF.
    let mut buf = [b'x'; PAYLOAD_MAX];
    let mut sent = 0;
    let mut line = 0u32;
    while sent < TOTAL {
        for l in buf.chunks_mut(64) {
            l[..5].copy_from_slice(b"spew ");
            let mut n = line;
            for k in (5..11).rev() {
                l[k] = b'0' + (n % 10) as u8;
                n /= 10;
            }
            l[11] = b' ';
            l[62] = b'\r';
            l[63] = b'\n';
            line += 1;
        }
        if console.write(&buf).is_err() {
            break;
        }
        sent += buf.len();
        if sent % FLUSH_EVERY == 0 && console.flush().await.is_err() {
            break;
        }
    }
    let _ = console.write(b"spew: done\r\n");
    let _ = console.flush().await;
    let _ = start.exit(0);
}

async fn spew_ansi(mut console: Console, start: Started) {
    // Clear the screen and hide the cursor, if the terminal knows how.
    let _ = console.write(b"\x1b[2J\x1b[H\x1b[?25l");
    let _ = console.write(b"\x1b[3;5Hansi: positioned\x1b[4;5Hansi: erased\x1b[2K\x1b[1;1Hansi: escapes ok\x1b[K\r\n");
    for i in 0..30u32 {
        let _ = write!(console, "ansi line {i}\r\n");
    }
    // The alternate screen shows its own text and is cleared on entry;
    // leaving it restores the main screen untouched.
    let _ = console.write(b"\x1b[?1049h\x1b[2J\x1b[Hansi: alternate screen");
    let _ = console.write(b"\x1b[?1049l");
    // SGR: a red background block, bold green text, an underlined blue
    // line, and reversed text (the demo reads their pixels).
    let _ = console.write(b"\x1b[4;1H\x1b[41m        \x1b[0m");
    let _ = console.write(b"\x1b[5;1H\x1b[1;32mansi: green\x1b[0m");
    let _ = console.write(b"\x1b[6;1H\x1b[4;34mansi: underlined\x1b[0m");
    let _ = console.write(b"\x1b[7;1H\x1b[7mansi: reverse\x1b[0m");
    let _ = console.write(b"\x1b[2;1Hansi: escapes ok\x1b[K\x1b[999;1H\x1b[?25h");
    let _ = console.flush().await;
    let _ = start.exit(0);
}

fn handle(_state: usize, d: &'static Delivery) {
    if exec().deliver(d) {
        return;
    }
    let Some(Ok(start)) = Started::from(d).map(Started::keep) else { return };
    if start.args.words().any(|w| w == "ansi") {
        let _ = exec().spawn(spew_ansi(start.console, start));
    } else {
        let _ = exec().spawn(spew(start));
    }
}

rt::entry!(_start, handle);
