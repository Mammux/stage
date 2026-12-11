//! An echo service on top of the TCP/IP stack, in its own domain.
//!
//! `#start` with caps [stack, this actor] and a continuation: it asks the
//! stack for TCP and UDP port 7 and answers `#ok` once it has both. Each accepted connection arrives as a badged capability; the
//! actor writes every `#data` back through it, gives the stack the credit
//! back (`#read`) once the peer has acknowledged the echo (`#sent`), and
//! closes its side when the peer closes. Holding the credit until then
//! keeps the stack's send buffer from overflowing when the peer reads
//! slowly. Datagrams go back to where they came from.
//!
//! It listens with listener credit (`CREDIT` messages) and gives credit
//! back in batches with `#credit(port, n)`, so however many connections
//! talk at once, the stack never fills its mailbox. It logs the first few
//! connections and then every thousandth.
#![no_std]
#![no_main]

use rt::abi::{tag, CapSlot, Delivery, Message, NO_CAP, REPLY_NEW};
use rt::println;

const PORT: u64 = 7;
/// Connection numbers the stack hands out (its table size).
const CONNS: usize = 16384;
/// Messages the stack may send us before we give credit back, and how
/// many we give back at a time. Our writes queue at the stack next to the
/// driver's frames (at most 256): together they stay under its mailbox's
/// 1,024.
const CREDIT: u64 = 512;
const BATCH: u64 = 32;
/// Log only these first connections (and every thousandth).
const LOGGED: u64 = 8;

struct Echo {
    stack: CapSlot,
    init: CapSlot,
    oks: u32,
    handled: u64,
    accepted: u64,
    conns: [CapSlot; CONNS],
    bytes: [u32; CONNS],
}

static mut E: Echo = Echo { stack: NO_CAP, init: NO_CAP, oks: 0, handled: 0, accepted: 0, conns: [NO_CAP; CONNS], bytes: [0; CONNS] };

/// One message from the stack dealt with; give credit back in batches.
fn handled(e: &mut Echo) {
    e.handled += 1;
    if e.handled.is_multiple_of(BATCH) {
        let _ = rt::send(e.stack, NO_CAP, &Message::with(tag!("credit"), [PORT, BATCH]));
    }
}

struct Ip(u64);
impl core::fmt::Display for Ip {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        let b = (self.0 as u32).to_be_bytes();
        write!(f, "{}.{}.{}.{}", b[0], b[1], b[2], b[3])
    }
}

fn echod(_state: usize, d: &Delivery) {
    let e = unsafe { &mut *core::ptr::addr_of_mut!(E) };
    let conn = d.data[0] as usize;
    match d.tag {
        t if t == tag!("start") => {
            e.stack = rt::keep(d.caps[0]).expect("stack cap");
            let me = rt::keep(d.caps[1]).expect("own cap");
            e.init = rt::keep(d.reply).unwrap_or(NO_CAP);
            for (t, credit) in [(tag!("listen"), CREDIT), (tag!("bind"), 0)] {
                let mut m = Message::with(t, [PORT, credit]);
                m.caps[0] = me;
                let _ = rt::send(e.stack, REPLY_NEW, &m);
            }
        }
        t if (t == tag!("ok") || t == tag!("error")) && e.init != NO_CAP => {
            if t == tag!("error") {
                println!("echod: the stack refused port {}", PORT);
            }
            e.oks += 1;
            if e.oks == 2 {
                let _ = rt::send(e.init, NO_CAP, &Message::new(tag!("ok")));
                e.init = NO_CAP;
            }
        }
        t if t == tag!("accepted") && conn < CONNS => {
            handled(e);
            if let Ok(c) = rt::keep(d.caps[0]) {
                if e.conns[conn] != NO_CAP {
                    let _ = rt::drop_cap(e.conns[conn]);
                }
                e.conns[conn] = c;
                e.bytes[conn] = 0;
                e.accepted += 1;
                if e.accepted <= LOGGED || e.accepted.is_multiple_of(1000) {
                    println!("echod: connection {} from {}:{} ({} so far)", conn, Ip(d.data[1]), d.data[2], e.accepted);
                }
            }
        }
        t if t == tag!("data") && conn < CONNS => {
            handled(e);
            if e.conns[conn] != NO_CAP {
                let data = unsafe { d.payload() };
                e.bytes[conn] += data.len() as u32;
                let _ = rt::send_buf(e.conns[conn], NO_CAP, &Message::new(tag!("write")), data);
            }
        }
        t if t == tag!("sent") && conn < CONNS => {
            handled(e);
            if e.conns[conn] != NO_CAP {
                let _ = rt::send(e.conns[conn], NO_CAP, &Message::with(tag!("read"), [d.data[1]]));
            }
        }
        t if t == tag!("closed") && conn < CONNS => {
            handled(e);
            if e.conns[conn] != NO_CAP {
                let _ = rt::send(e.conns[conn], NO_CAP, &Message::new(tag!("close")));
                let _ = rt::drop_cap(e.conns[conn]);
                e.conns[conn] = NO_CAP;
                if e.accepted <= LOGGED {
                    println!("echod: connection {} closed after echoing {} bytes", conn, e.bytes[conn]);
                }
            }
        }
        t if t == tag!("datagram") => {
            let data = unsafe { d.payload() };
            // Back to the sender: swap the ports.
            let m = Message::with(tag!("sendto"), [d.data[0], d.data[1], d.data[2]]);
            let _ = rt::send_buf(e.stack, NO_CAP, &m, data);
            println!("echod: echoed a {} byte datagram from {}:{}", data.len(), Ip(d.data[0]), d.data[1]);
        }
        _ => {}
    }
}

rt::entry!(_start, echod);
