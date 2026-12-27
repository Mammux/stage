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
//! Each accepted connection is routed (`#route`, SSH design step 2) to a
//! capability of this actor badged with the connection's number, so its
//! events come through that capability rather than the listener's, with
//! credit of their own that goes back through the connection capability.
//! At most four at once (see `MAX_ROUTED`); the rest, and any the stack
//! has no route for, stay on the listener.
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
/// The badge bit of the capabilities connections are routed to, and how
/// many routed messages to deal with before giving credit back.
const ROUTED: u64 = 1 << 63 | 1 << 40;
const ROUTE_BATCH: u8 = 8;
/// Route at most this many connections at once: each route may send us
/// 32 messages beyond the listener's credit, and every one of them makes
/// us send the stack one, so this keeps the stack's mailbox from filling
/// under load.
const MAX_ROUTED: u32 = 4;
/// Log only these first connections (and every thousandth).
const LOGGED: u64 = 8;

struct Echo {
    stack: CapSlot,
    init: CapSlot,
    oks: u32,
    handled: u64,
    accepted: u64,
    me: CapSlot,
    routed: u64,
    routed_now: u32,
    is_routed: [bool; CONNS],
    conns: [CapSlot; CONNS],
    bytes: [u32; CONNS],
    /// Routed messages since credit last went back, per connection.
    owed: [u8; CONNS],
}

static mut E: Echo = Echo { stack: NO_CAP, init: NO_CAP, oks: 0, handled: 0, accepted: 0, me: NO_CAP, routed: 0, routed_now: 0, is_routed: [false; CONNS], conns: [NO_CAP; CONNS], bytes: [0; CONNS], owed: [0; CONNS] };

/// One message from the stack dealt with; give credit back in batches,
/// to the connection's route if it came that way.
fn handled(e: &mut Echo, d: &Delivery) {
    if d.badge & ROUTED == ROUTED {
        let conn = (d.badge & 0xffff) as usize;
        if conn < CONNS && e.conns[conn] != NO_CAP {
            e.owed[conn] += 1;
            if e.owed[conn] >= ROUTE_BATCH {
                let _ = rt::send(e.conns[conn], NO_CAP, &Message::with(tag!("credit"), [0, e.owed[conn] as u64]));
                e.owed[conn] = 0;
            }
        }
        return;
    }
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
    if d.badge == 0 && d.is_request() && d.tag == tag!("crash") {
        println!("echod: crashing on request");
        rt::crash();
    }
    let e = unsafe { &mut *core::ptr::addr_of_mut!(E) };
    let conn = d.data[0] as usize;
    match d.tag {
        t if t == tag!("start") => {
            e.stack = rt::keep(d.caps[0]).expect("stack cap");
            let me = rt::keep(d.caps[1]).expect("own cap");
            e.me = me;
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
            handled(e, d);
            if let Ok(c) = rt::keep(d.caps[0]) {
                if e.conns[conn] != NO_CAP {
                    let _ = rt::drop_cap(e.conns[conn]);
                }
                e.conns[conn] = c;
                e.bytes[conn] = 0;
                e.owed[conn] = 0;
                // Its events to a capability of its own from now on.
                e.is_routed[conn] = false;
                if e.routed_now < MAX_ROUTED {
                    if let Ok(to) = rt::mint(e.me, ROUTED | conn as u64, rt::abi::rights::SEND) {
                        let mut m = Message::new(tag!("route"));
                        m.caps[0] = to;
                        if rt::send(c, NO_CAP, &m).is_ok() {
                            e.routed += 1;
                            e.routed_now += 1;
                            e.is_routed[conn] = true;
                        }
                        let _ = rt::drop_cap(to);
                    }
                }
                e.accepted += 1;
                if e.accepted <= LOGGED || e.accepted.is_multiple_of(1000) {
                    println!("echod: connection {} from {}:{} ({} so far)", conn, Ip(d.data[1]), d.data[2], e.accepted);
                }
            }
        }
        t if t == tag!("data") && conn < CONNS => {
            handled(e, d);
            if e.conns[conn] != NO_CAP {
                let data = unsafe { d.payload() };
                e.bytes[conn] += data.len() as u32;
                let _ = rt::send_buf(e.conns[conn], NO_CAP, &Message::new(tag!("write")), data);
            }
        }
        t if t == tag!("sent") && conn < CONNS => {
            handled(e, d);
            if e.conns[conn] != NO_CAP {
                let _ = rt::send(e.conns[conn], NO_CAP, &Message::with(tag!("read"), [d.data[1]]));
            }
        }
        t if t == tag!("closed") && conn < CONNS => {
            handled(e, d);
            if e.conns[conn] != NO_CAP {
                let _ = rt::send(e.conns[conn], NO_CAP, &Message::new(tag!("close")));
                let _ = rt::drop_cap(e.conns[conn]);
                e.conns[conn] = NO_CAP;
                if e.is_routed[conn] {
                    e.is_routed[conn] = false;
                    e.routed_now -= 1;
                }
                if e.accepted <= LOGGED {
                    let how = if d.badge & ROUTED == ROUTED { "routed to its own capability" } else { "through the listener" };
                    println!("echod: connection {} closed after echoing {} bytes, {}", conn, e.bytes[conn], how);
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
