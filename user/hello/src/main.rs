//! A program that lives on the disk image (milestone 7). The shell's
//! `run hello` has the root actor read it through the file system actor,
//! load it into a fresh domain and send it `#start` with the console
//! driver in caps[0] and the shell's continuation: the program writes to
//! the console and answers the shell with `#exited(code)`.
#![no_std]
#![no_main]

use core::fmt::Write;

use rt::abi::{tag, Delivery, Message, NO_CAP};

struct Out {
    buf: [u8; 256],
    len: usize,
}

impl Write for Out {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let n = s.len().min(self.buf.len() - self.len);
        self.buf[self.len..self.len + n].copy_from_slice(&s.as_bytes()[..n]);
        self.len += n;
        Ok(())
    }
}

fn hello(_state: usize, d: &Delivery) {
    if d.tag != tag!("start") {
        return;
    }
    rt::println!("hello: started");
    let console = d.caps[0];
    let mut o = Out { buf: [0; 256], len: 0 };
    let _ = write!(o, "hello: I was loaded from the disk image. The first primes:");
    let (mut found, mut n) = (0, 2u32);
    while found < 10 {
        if (2..n).take_while(|k| k * k <= n).all(|k| n % k != 0) {
            let _ = write!(o, " {}", n);
            found += 1;
        }
        n += 1;
    }
    let _ = o.write_str("\r\n");
    let _ = rt::send_buf(console, NO_CAP, &Message::new(tag!("write")), &o.buf[..o.len]);
    let _ = rt::send(d.reply, NO_CAP, &Message::with(tag!("exited"), [0]));
}

rt::entry!(_start, hello);
