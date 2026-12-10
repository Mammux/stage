//! An echo service on top of the TCP/IP stack, in its own domain.
//!
//! `#start` with caps [stack, this actor] and a continuation: it asks the
//! stack for TCP and UDP port 7 and answers `#ok` once it has both. Each accepted connection arrives as a badged capability; the
//! actor writes every `#data` back through it, gives the stack the credit
//! back (`#read`) once the peer has acknowledged the echo (`#sent`), and
//! closes its side when the peer closes. Holding the credit until then
//! keeps the stack's send buffer from overflowing when the peer reads
//! slowly. Datagrams go back to where they came from.
#![no_std]
#![no_main]

use rt::abi::{tag, CapSlot, Delivery, Message, NO_CAP, REPLY_NEW};
use rt::println;

const PORT: u64 = 7;
const CONNS: usize = 8;

struct Echo {
    stack: CapSlot,
    init: CapSlot,
    oks: u32,
    conns: [CapSlot; CONNS],
    bytes: [u64; CONNS],
}

static mut E: Echo = Echo { stack: NO_CAP, init: NO_CAP, oks: 0, conns: [NO_CAP; CONNS], bytes: [0; CONNS] };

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
            for t in [tag!("listen"), tag!("bind")] {
                let mut m = Message::with(t, [PORT]);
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
            if let Ok(c) = rt::keep(d.caps[0]) {
                e.conns[conn] = c;
                e.bytes[conn] = 0;
                println!("echod: connection {} from {}:{}", conn, Ip(d.data[1]), d.data[2]);
            }
        }
        t if t == tag!("data") && conn < CONNS && e.conns[conn] != NO_CAP => {
            let data = unsafe { d.payload() };
            e.bytes[conn] += data.len() as u64;
            let _ = rt::send_buf(e.conns[conn], NO_CAP, &Message::new(tag!("write")), data);
        }
        t if t == tag!("sent") && conn < CONNS && e.conns[conn] != NO_CAP => {
            let _ = rt::send(e.conns[conn], NO_CAP, &Message::with(tag!("read"), [d.data[1]]));
        }
        t if t == tag!("closed") && conn < CONNS && e.conns[conn] != NO_CAP => {
            let _ = rt::send(e.conns[conn], NO_CAP, &Message::new(tag!("close")));
            let _ = rt::drop_cap(e.conns[conn]);
            e.conns[conn] = NO_CAP;
            println!("echod: connection {} closed after echoing {} bytes", conn, e.bytes[conn]);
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
