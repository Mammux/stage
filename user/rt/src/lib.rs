//! Stage user runtime: the seven system calls, handler entry and printing.
//!
//! A user actor is a handler function. Each delivery calls it afresh on the
//! hart's handler stack with `a0` = the actor's state pointer and `a1` = the
//! [`Delivery`] in the hart's receive page; it ends with [`done`] (the
//! [`entry!`] wrapper does that) or [`send_done`]. Registers follow the
//! register map in `abi::syscall`.
#![no_std]

pub use abi;
/// The message tables (`messages!`), for protocols that have no client here.
pub use protocols;

pub mod actor;
pub mod amqp;
pub mod bridge;
pub mod calendar;
pub mod caretaker;
pub mod console;
pub mod display;
pub mod domain;
pub mod exec;
pub mod font;
pub mod fs;
pub mod gfx;
pub mod gpu;
pub mod keymap;
pub mod nameserver;
pub mod net;
pub mod names;
pub mod program;
pub mod proxy;
pub mod supervisor;
pub mod team;
pub mod trace;
pub mod utf8;

use abi::{syscall, CapSlot, Error, Message};
use core::arch::asm;
use core::fmt::{self, Write};

/// Send `message` (any protocol message, or an `Outbound`) through `to`
/// with no continuation: how a service answers a request's `reply`.
pub fn respond<'a>(to: CapSlot, message: impl Into<protocols::Outbound<'a>>) -> Result<u64, Error> {
    let w = message.into();
    send_buf(to, abi::NO_CAP, &w.message, w.payload)
}

fn result(a0: i64) -> Result<u64, Error> {
    if a0 < 0 {
        Err(Error::from_code(a0).unwrap_or(Error::BadCap))
    } else {
        Ok(a0 as u64)
    }
}

fn caps_word(m: &Message) -> u64 {
    (m.caps[0].0 as u64) | ((m.caps[1].0 as u64) << 32)
}

#[inline(always)]
fn send_call(nr: usize, target: CapSlot, reply: CapSlot, m: &Message, buf: &[u8]) -> (i64, u64) {
    let (a0, a1): (i64, u64);
    unsafe {
        asm!("ecall",
            inlateout("a0") target.0 as u64 => a0,
            inlateout("a1") reply.0 as u64 => a1,
            in("a2") m.tag, in("a3") m.data[0], in("a4") m.data[1], in("a5") m.data[2], in("a6") m.data[3],
            in("t0") m.data[4], in("t1") caps_word(m), in("t2") buf.as_ptr(), in("t3") buf.len(),
            in("a7") nr, options(nostack));
    }
    (a0, a1)
}

/// Send `m` through the capability in `target`. `reply` is `NO_CAP`,
/// `REPLY_NEW` (a fresh reply capability to this actor; its badge is
/// returned), or a slot holding a reply capability to pass on.
pub fn send(target: CapSlot, reply: CapSlot, m: &Message) -> Result<u64, Error> {
    let (a0, a1) = send_call(syscall::SEND, target, reply, m, &[]);
    result(a0).map(|_| a1)
}

/// `send` asking for a one-time `#writable(target slot)` if it fails with
/// `Full`. The notice arrives when the receiver's mailbox is half empty
/// again, so the sender waits for it instead of retrying.
pub fn send_or_wait(target: CapSlot, reply: CapSlot, m: &Message) -> Result<u64, Error> {
    let (a0, a1) = send_call(syscall::SEND | syscall::WANT_WRITABLE, target, reply, m, &[]);
    result(a0).map(|_| a1)
}

/// `send_or_wait` with a payload.
pub fn send_buf_or_wait(target: CapSlot, reply: CapSlot, m: &Message, buf: &[u8]) -> Result<u64, Error> {
    let (a0, a1) = send_call(syscall::SEND | syscall::WANT_WRITABLE, target, reply, m, buf);
    result(a0).map(|_| a1)
}

/// The `time` CSR (timer ticks since boot).
pub fn time() -> u64 {
    let t: u64;
    unsafe { asm!("rdtime {}", out(reg) t, options(nomem, nostack)) };
    t
}

/// Busy-wait for `ticks` timer ticks.
pub fn spin(ticks: u64) {
    let end = time() + ticks;
    while time() < end {}
}

/// `send` with a payload of up to `abi::PAYLOAD_MAX` bytes, copied by the
/// kernel and handed to the receiver in its receive page.
pub fn send_buf(target: CapSlot, reply: CapSlot, m: &Message, buf: &[u8]) -> Result<u64, Error> {
    let (a0, a1) = send_call(syscall::SEND, target, reply, m, buf);
    result(a0).map(|_| a1)
}

/// Send and end the handler in one call. Returns only if the send failed;
/// the handler then continues.
pub fn send_done(target: CapSlot, reply: CapSlot, m: &Message) -> Error {
    let (a0, _) = send_call(syscall::SEND_DONE, target, reply, m, &[]);
    Error::from_code(a0).unwrap_or(Error::BadCap)
}

/// `send_done` with a payload.
pub fn send_buf_done(target: CapSlot, reply: CapSlot, m: &Message, buf: &[u8]) -> Error {
    let (a0, _) = send_call(syscall::SEND_DONE, target, reply, m, buf);
    Error::from_code(a0).unwrap_or(Error::BadCap)
}

/// End the handler. Capabilities still in the receive window are dropped;
/// an unused reply capability breaks with `#broken(Dropped)`.
pub fn done() -> ! {
    unsafe { asm!("ecall", in("a7") syscall::DONE, options(noreturn, nostack)) }
}

/// End the handler and the actor with it, as `#stop` would: monitors get
/// `#down(stopped)`, and the kernel frees the actor once no hart can still
/// be using it.
pub fn exit() -> ! {
    unsafe { asm!("ecall", in("a7") syscall::DONE | syscall::EXIT, options(noreturn, nostack)) }
}

/// The kernel's `#unreferenced` notice (direction 12): the last capability
/// that could reach this actor is gone, everything sent through it has
/// been delivered, and no ask, alarm or timeout of the actor's own is
/// pending. Nothing can ever arrive again, so the actor may as well end.
pub fn unreferenced(d: &abi::Delivery) -> bool {
    d.kind == abi::kind::NOTIFY && d.tag == abi::tag!("unreferenced")
}

/// What every entry macro does first: end the actor on `#unreferenced`.
/// An actor that wants to clean up first writes its own entry, checks
/// [`unreferenced`] and calls [`exit`] when done.
#[inline(always)]
pub fn reclaim(d: &abi::Delivery) {
    if unreferenced(d) {
        exit()
    }
}

#[inline(always)]
fn call3(nr: usize, x: u64, y: u64, z: u64) -> i64 {
    let a0: i64;
    unsafe { asm!("ecall", inlateout("a0") x as i64 => a0, in("a1") y, in("a2") z, in("a7") nr, options(nostack)) };
    a0
}

/// Move a receive-window capability into an ordinary slot.
pub fn keep(window_slot: CapSlot) -> Result<CapSlot, Error> {
    result(call3(syscall::KEEP, window_slot.0 as u64, 0, 0)).map(|s| CapSlot(s as u32))
}

/// Derive a capability with fewer rights and, if it has none yet, a badge.
pub fn mint(slot: CapSlot, badge: u64, rights: u8) -> Result<CapSlot, Error> {
    result(call3(syscall::MINT, slot.0 as u64, badge, rights as u64)).map(|s| CapSlot(s as u32))
}

/// Delete a capability. Dropping a reply capability breaks it.
pub fn drop_cap(slot: CapSlot) -> Result<(), Error> {
    result(call3(syscall::DROP, slot.0 as u64, 0, 0)).map(|_| ())
}

/// Print raw bytes on the kernel console (debugging aid).
pub fn debug_raw(ptr: usize, len: usize) -> Result<(), Error> {
    result(call3(syscall::DEBUG, ptr as u64, len as u64, 0)).map(|_| ())
}

pub fn debug(s: &str) {
    let _ = debug_raw(s.as_ptr() as usize, s.len());
}

/// Fixed-size line buffer for `println!`.
pub struct Line {
    buf: [u8; 160],
    len: usize,
}

impl Line {
    pub const fn new() -> Self {
        Line { buf: [0; 160], len: 0 }
    }
    pub fn flush(&self) {
        let _ = debug_raw(self.buf.as_ptr() as usize, self.len);
    }
}

impl Write for Line {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let n = s.len().min(self.buf.len() - self.len);
        self.buf[self.len..self.len + n].copy_from_slice(&s.as_bytes()[..n]);
        self.len += n;
        Ok(())
    }
}

#[macro_export]
macro_rules! println {
    ($($arg:tt)*) => {{
        let mut l = $crate::Line::new();
        let _ = core::fmt::Write::write_fmt(&mut l, format_args!($($arg)*));
        l.flush();
    }};
}

/// Define an exported handler entry `$name` that calls `$f(state, delivery)`
/// and then ends the handler.
#[macro_export]
macro_rules! entry {
    ($name:ident, $f:path) => {
        #[no_mangle]
        pub extern "C" fn $name(state: usize, d: &'static $crate::abi::Delivery) -> ! {
            $crate::reclaim(d);
            $f(state, d);
            $crate::done()
        }
    };
}

/// Fault on purpose: the kernel kills the actor and breaks the reply
/// capabilities it held.
pub fn crash() -> ! {
    unsafe { asm!("ld t0, 8(zero)", "1: j 1b", options(noreturn, nostack)) }
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    println!("user panic: {}", info.message());
    crash()
}
