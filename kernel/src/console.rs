//! Kernel log. Each line is formatted into a per-call buffer, prefixed with
//! the hart id, and written out under a lock so lines from different harts
//! never interleave.

use core::fmt::{self, Write};
use spin::Mutex;

use crate::sbi;

static LOCK: Mutex<()> = Mutex::new(());

struct LineBuf {
    buf: [u8; 256],
    len: usize,
}

impl Write for LineBuf {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for &b in s.as_bytes() {
            if self.len < self.buf.len() {
                self.buf[self.len] = b;
                self.len += 1;
            }
        }
        Ok(())
    }
}

pub fn print_line(args: fmt::Arguments) {
    let mut line = LineBuf { buf: [0; 256], len: 0 };
    match crate::sched::try_hart_id() {
        Some(h) => {
            let _ = write!(line, "[h{h}] ");
        }
        None => line.write_str("[h?] ").unwrap(),
    }
    let _ = line.write_fmt(args);
    let _ = line.write_str("\n");
    let _g = LOCK.lock();
    for &b in &line.buf[..line.len] {
        sbi::console_putchar(b);
    }
}

/// Raw output without prefix or lock, for the panic path.
pub struct Raw;

impl Write for Raw {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for &b in s.as_bytes() {
            sbi::console_putchar(b);
        }
        Ok(())
    }
}

#[macro_export]
macro_rules! kprintln {
    ($($arg:tt)*) => { $crate::console::print_line(format_args!($($arg)*)) };
}
