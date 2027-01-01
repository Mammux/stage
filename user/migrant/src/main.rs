//! A small stateful program for `demo=checkpoint`: it keeps a counter in
//! static memory. A fresh `#start` resets it to 0; a `#start` with the
//! argument `restored` keeps whatever was restored into memory. `#bump(n)`
//! adds n (or 1 for 0) and answers `#value(counter)`; `#report` answers the
//! current value without changing it.
#![no_std]
#![no_main]

use rt::abi::{tag, Delivery, Message, NO_CAP};
use rt::program::Started;

static mut COUNTER: u64 = 0;

fn migrant(_state: usize, d: &Delivery) {
    if let Some(start) = Started::from(d) {
        if start.args.as_str() != "restored" {
            unsafe { *core::ptr::addr_of_mut!(COUNTER) = 0 };
        }
        return;
    }
    if d.tag == tag!("bump") {
        let n = if d.data[0] == 0 { 1 } else { d.data[0] };
        let value = unsafe {
            let c = &mut *core::ptr::addr_of_mut!(COUNTER);
            *c += n;
            *c
        };
        if d.reply != NO_CAP {
            let _ = rt::send(d.reply, NO_CAP, &Message::with(tag!("value"), [value]));
        }
    } else if d.tag == tag!("report") {
        let value = unsafe { *core::ptr::addr_of!(COUNTER) };
        let _ = rt::send(d.reply, NO_CAP, &Message::with(tag!("value"), [value]));
    }
}

rt::entry!(_start, migrant);
