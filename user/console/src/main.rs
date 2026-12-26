//! User-mode console driver for the NS16550A UART (milestone 5c).
//!
//! `#start(uart_va)` with caps [IRQ line, subscriber]: the root actor has
//! already mapped the UART's registers at `uart_va` with `#map_mmio`. The
//! driver binds the line to notification bit 0, enables the receive
//! interrupt and drains whatever is already waiting.
//! `#notify`: drain the receive FIFO into `#byte(b)` messages to the
//! subscriber, then `#ack` the line. Everything else is the typed console
//! protocol (`rt::console`): `#write` + payload transmits it, and `#flush`
//! is answered with `#ok` once every earlier `#write` is out.
#![no_std]
#![no_main]

use rt::abi::{tag, CapSlot, Delivery, Message, NO_CAP, REPLY_NEW};
use rt::console::{Request, Response};

const RBR_THR: usize = 0;
const IER: usize = 1;
const LSR: usize = 5;
const LSR_DATA_READY: u8 = 1;
const LSR_THR_EMPTY: u8 = 1 << 5;

static mut UART: usize = 0;
static mut LINE: CapSlot = NO_CAP;
static mut SUB: CapSlot = NO_CAP;

fn reg(off: usize) -> *mut u8 {
    unsafe { (UART + off) as *mut u8 }
}

fn drain() {
    unsafe {
        while reg(LSR).read_volatile() & LSR_DATA_READY != 0 {
            let b = reg(RBR_THR).read_volatile();
            let _ = rt::send(SUB, NO_CAP, &Message::with(tag!("byte"), [b as u64]));
        }
    }
}

fn console(_state: usize, d: &Delivery) {
    if d.badge == 0 && d.is_request() && d.tag == tag!("crash") {
        rt::println!("console: crashing on request");
        rt::crash();
    }
    unsafe {
        match d.tag {
            t if t == tag!("start") => {
                UART = d.data[0] as usize;
                rt::println!("console: driver started");
                LINE = rt::keep(d.caps[0]).expect("line cap");
                SUB = rt::keep(d.caps[1]).expect("subscriber cap");
                rt::send(LINE, REPLY_NEW, &Message::with(tag!("subscribe"), [0])).expect("subscribe");
                reg(IER).write_volatile(1);
                drain();
            }
            t if t == tag!("notify") => {
                drain();
                let _ = rt::send(LINE, NO_CAP, &Message::new(tag!("ack")));
            }
            _ => match Request::decode(d, d.payload()) {
                // Everything sent before has been written: answer.
                Ok(Some(Request::Flush)) => {
                    let _ = rt::respond(d.reply, Response::Ok);
                }
                Ok(Some(Request::Write { data })) => {
                    for &b in data {
                        while reg(LSR).read_volatile() & LSR_THR_EMPTY == 0 {}
                        reg(RBR_THR).write_volatile(b);
                    }
                }
                _ => {}
            },
        }
    }
}

rt::entry!(_start, console);
