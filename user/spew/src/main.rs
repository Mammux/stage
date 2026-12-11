//! A disk program for the SSH benchmark (SSH design, step 8): writes
//! 1 MiB to its console, 2 KiB at a time, waiting for `#flush` every
//! 16 KiB so a terminal that buffers (an SSH session) is never
//! overrun; then `spew: done` and `#exited(0)`.
#![no_std]
#![no_main]

use rt::abi::{tag, CapSlot, Delivery, Message, NO_CAP, PAYLOAD_MAX};
use rt::exec::{ask, Executor};

const TOTAL: usize = 1 << 20;
const FLUSH_EVERY: usize = 16 * 1024;

static mut EXEC: Executor<1, 256> = Executor::new();

fn exec() -> &'static mut Executor<1, 256> {
    unsafe { &mut *core::ptr::addr_of_mut!(EXEC) }
}

async fn spew(console: CapSlot, reply: CapSlot) {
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
        if rt::send_buf(console, NO_CAP, &Message::new(tag!("write")), &buf).is_err() {
            break;
        }
        sent += buf.len();
        if sent % FLUSH_EVERY == 0 {
            match ask(console, &Message::new(tag!("flush"))) {
                Ok(a) => {
                    a.await;
                }
                Err(_) => break,
            }
        }
    }
    let msg = b"spew: done\r\n";
    let _ = rt::send_buf(console, NO_CAP, &Message::new(tag!("write")), msg);
    if let Ok(a) = ask(console, &Message::new(tag!("flush"))) {
        a.await;
    }
    let _ = rt::send(reply, NO_CAP, &Message::with(tag!("exited"), [0]));
}

fn handle(_state: usize, d: &'static Delivery) {
    if exec().deliver(d) {
        return;
    }
    if d.tag != tag!("start") {
        return;
    }
    let (Ok(console), Ok(reply)) = (rt::keep(d.caps[0]), rt::keep(d.reply)) else { return };
    let _ = exec().spawn(spew(console, reply));
}

rt::entry!(_start, handle);
