//! Actors written as Rust traits: [`actor!`](crate::actor!) turns a list
//! of method signatures into a protocol, its dispatch and a typed client.
//!
//! ```ignore
//! rt::actor! {
//!     /// A counter.
//!     pub actor Counter {
//!         client CounterClient;
//!         /// Add `n`; the new total.
//!         fn add(n: u64) -> u64;
//!         fn get() -> u64;
//!         /// Refused with `Full` past `limit`.
//!         fn add_checked(n: u64, limit: u64) -> Result<u64, Error>;
//!         fn reset();
//!     }
//! }
//!
//! struct Mine { total: u64 }
//!
//! impl Counter for Mine {
//!     fn add(&mut self, n: u64) -> u64 { self.total += n; self.total }
//!     // ...
//! }
//!
//! // The handler: one line per actor.
//! fn handle(_state: usize, d: &'static Delivery) {
//!     if !mine().serve(d) { /* not a Counter request: something else */ }
//! }
//!
//! // A client, in an rt::exec task:
//! let total = CounterClient(cap).add(5).await?;
//! ```
//!
//! What it makes:
//!
//! - **The trait** `Counter`, with each method taking `&mut self` and the
//!   arguments, and a provided `serve(&mut self, d) -> bool`: if `d` is a
//!   request for one of the methods, it decodes the arguments, calls the
//!   method and answers the request's continuation (if it has one), and
//!   returns true; for anything else it returns false and the actor's own
//!   handler goes on (`#down`, notifications, other protocols).
//! - **The client** `CounterClient(pub CapSlot)`, with one `async` method
//!   per method returning `Result<value, CallError>`: `#broken` (the actor
//!   died or dropped the request) and `#error(code)` are errors. Use it in
//!   an [`exec`](crate::exec) task.
//!
//! **On the wire** (version 1 of every such protocol): a request's tag is
//! the method's name (`tag!("add")`), its arguments fill the data words,
//! capabilities and payload in order ([`protocols::wire`] lists the
//! types); the answer is `#ok` with the return value packed the same way,
//! or `#error(code)` for an `Err`. Arguments and results are checked at
//! compile time to fit one message: five words, two capabilities, one
//! payload of up to `PAYLOAD_MAX` bytes. A request that does not decode
//! (a short payload, text that is not UTF-8) is answered `#error(BadAddr)`
//! without calling the method.
//!
//! **Capabilities.** Ones that arrive as arguments are in the receive
//! window, as usual: `rt::keep` those the actor wants to hold on to. Ones
//! in an answer are kept by the client before it returns them.
//!
//! **Payloads.** An argument `&[u8]` or `&str` borrows the receive page,
//! which is fine because a method runs to completion inside its handler.
//! Answers carry bytes as `Bytes<N>`, which the client gets as a copy.
//!
//! Methods answer before they return, so a method cannot wait for another
//! actor; an actor that must, keeps such requests out of its trait and
//! answers them from a task with [`respond`](crate::respond).
//!
//! [`pure_actor!`](crate::pure_actor!) defines the same protocol and client
//! for stateless, side-effect-free actors: methods take `&self` on a
//! zero-sized type, and arguments and answers cannot carry capabilities.
//! The contract that the method makes no external calls is not checked by
//! the compiler; tests and review do that.

pub use protocols::wire::{Answer, Bytes, Packer, Unpacker, Wire};

use abi::{tag, CapSlot, Delivery, Error, NO_CAP};

use crate::exec::{CallError, Reply};

/// The tag of an answer that carries a method's value.
pub const OK: u64 = tag!("ok");

/// Answer request `d` with what its method returned (a no-op if the
/// request has no continuation).
#[doc(hidden)]
pub fn answer<A: Answer>(d: &Delivery, a: &A) {
    if d.reply == NO_CAP {
        return;
    }
    let _ = match a.split() {
        Ok(v) => {
            let w = Packer::new(OK).put(v).finish();
            crate::send_buf(d.reply, NO_CAP, &w.message, w.payload)
        }
        Err(e) => refuse(d.reply, e),
    };
}

/// Answer `#error(e)` through `reply`.
pub fn refuse(reply: CapSlot, e: Error) -> Result<u64, Error> {
    crate::send(reply, NO_CAP, &abi::Message::with(tag!("error"), [e.code() as u64]))
}

/// Answer a request that did not decode.
#[doc(hidden)]
pub fn malformed(d: &Delivery) {
    if d.reply != NO_CAP {
        let _ = refuse(d.reply, Error::BadAddr);
    }
}

fn keep(c: CapSlot) -> CapSlot {
    crate::keep(c).unwrap_or(NO_CAP)
}

/// The value in an answer, its capabilities kept.
#[doc(hidden)]
pub fn value<T: for<'x> Wire<'x>>(r: &Reply) -> Result<T, CallError> {
    if r.tag != OK {
        return Err(CallError::Refused(Error::BadCap.code()));
    }
    r.with_payload(|p| Unpacker::new(r, p).keeping(keep).get::<T>()).map_err(|_| CallError::Refused(Error::BadAddr.code()))
}

/// Fails to build if `T` does not fit one message.
#[doc(hidden)]
pub fn fits_request<'a, T: Wire<'a>>(_: &'a T) {
    const { assert!(protocols::wire::fits(T::WORDS, T::CAPS, T::PAYLOADS), "the arguments do not fit in one message") }
}

/// Fails to build if `T` does not fit one message.
#[doc(hidden)]
pub fn fits_answer<T: for<'x> Wire<'x>>() {
    const { assert!(protocols::wire::fits(<T as Wire<'static>>::WORDS, <T as Wire<'static>>::CAPS, <T as Wire<'static>>::PAYLOADS), "the answer does not fit in one message") }
}

/// Fails to build if a pure actor's arguments take capabilities or do not
/// fit one message.
#[doc(hidden)]
pub fn fits_pure_request<'a, T: Wire<'a>>(v: &'a T) {
    fits_request(v);
    const { assert!(T::CAPS == 0, "a pure actor method cannot take capabilities") }
}

/// Fails to build if a pure actor's answer takes capabilities or does not
/// fit one message.
#[doc(hidden)]
pub fn fits_pure_answer<T: for<'x> Wire<'x>>() {
    fits_answer::<T>();
    const { assert!(<T as Wire<'static>>::CAPS == 0, "a pure actor method cannot answer with capabilities") }
}

/// Define an actor protocol: see the [module docs](crate::actor).
#[macro_export]
macro_rules! actor {
    (
        $(#[$meta:meta])*
        $vis:vis actor $name:ident {
            $(#[$cmeta:meta])*
            client $client:ident;
            $(
                $(#[$fmeta:meta])*
                fn $f:ident ( $( $a:ident : $t:ty ),* $(,)? ) $( -> $r:ty )? ;
            )*
        }
    ) => {
        $(#[$meta])*
        $vis trait $name {
            $(
                $(#[$fmeta])*
                fn $f(&mut self $(, $a: $t)*) -> $crate::__actor_ret!($($r)?);
            )*

            /// Run the method `d` asks for and answer it; false if `d` is
            /// not a request of this protocol.
            fn serve(&mut self, d: &'static $crate::abi::Delivery) -> bool {
                if d.kind != $crate::abi::kind::REQUEST {
                    return false;
                }
                $(
                    if d.tag == const { $crate::abi::tag_of(stringify!($f)) } {
                        // SAFETY: this delivery's payload, read during its handler.
                        let payload = unsafe { d.payload() };
                        let mut u = $crate::actor::Unpacker::new(d, payload);
                        let args: ($($t,)*) = match u.get() {
                            Ok(v) => v,
                            Err(_) => {
                                $crate::actor::malformed(d);
                                return true;
                            }
                        };
                        $crate::actor::fits_request(&args);
                        $crate::actor::fits_answer::<<$crate::__actor_ret!($($r)?) as $crate::actor::Answer>::Ok>();
                        let ($($a,)*) = args;
                        let r = self.$f($($a),*);
                        $crate::actor::answer(d, &r);
                        return true;
                    }
                )*
                false
            }
        }

        $(#[$cmeta])*
        #[doc = concat!("A client of [`", stringify!($name), "`] actors.")]
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        $vis struct $client(pub $crate::abi::CapSlot);

        impl $client {
            $(
                $(#[$fmeta])*
                #[allow(clippy::unused_unit)]
                pub async fn $f(self $(, $a: $t)*) -> Result<
                    <$crate::__actor_ret!($($r)?) as $crate::actor::Answer>::Ok,
                    $crate::exec::CallError,
                > {
                    let args = ($($a,)*);
                    $crate::actor::fits_request(&args);
                    $crate::actor::fits_answer::<<$crate::__actor_ret!($($r)?) as $crate::actor::Answer>::Ok>();
                    let w = $crate::actor::Packer::new(const { $crate::abi::tag_of(stringify!($f)) }).put(&args).finish();
                    let r = $crate::exec::call_buf(self.0, &w.message, w.payload).await?;
                    $crate::actor::value(&r)
                }
            )*
        }
    };
}

/// Define a stateless, side-effect-free actor protocol: see the
/// [`pure_actor!`](crate::pure_actor) docs. The method shape and generated
/// client are the same as [`actor!`](crate::actor), but methods take
/// `&self` on a zero-sized type and cannot take or answer capabilities.
#[macro_export]
macro_rules! pure_actor {
    (
        $(#[$meta:meta])*
        $vis:vis actor $name:ident {
            $(#[$cmeta:meta])*
            client $client:ident;
            $(
                $(#[$fmeta:meta])*
                fn $f:ident ( $( $a:ident : $t:ty ),* $(,)? ) $( -> $r:ty )? ;
            )*
        }
    ) => {
        $(#[$meta])*
        $vis trait $name: Sized {
            $(
                $(#[$fmeta])*
                fn $f(&self $(, $a: $t)*) -> $crate::__actor_ret!($($r)?);
            )*

            /// Run the method `d` asks for and answer it; false if `d` is
            /// not a request of this protocol.
            fn serve(&self, d: &'static $crate::abi::Delivery) -> bool {
                const { assert!(::core::mem::size_of::<Self>() == 0, "a pure actor must be zero-sized") }
                if d.kind != $crate::abi::kind::REQUEST {
                    return false;
                }
                $(
                    if d.tag == const { $crate::abi::tag_of(stringify!($f)) } {
                        // SAFETY: this delivery's payload, read during its handler.
                        let payload = unsafe { d.payload() };
                        let mut u = $crate::actor::Unpacker::new(d, payload);
                        let args: ($($t,)*) = match u.get() {
                            Ok(v) => v,
                            Err(_) => {
                                $crate::actor::malformed(d);
                                return true;
                            }
                        };
                        $crate::actor::fits_pure_request(&args);
                        $crate::actor::fits_pure_answer::<<$crate::__actor_ret!($($r)?) as $crate::actor::Answer>::Ok>();
                        let ($($a,)*) = args;
                        let r = self.$f($($a),*);
                        $crate::actor::answer(d, &r);
                        return true;
                    }
                )*
                false
            }
        }

        $(#[$cmeta])*
        #[doc = concat!("A client of [`", stringify!($name), "`] actors.")]
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        $vis struct $client(pub $crate::abi::CapSlot);

        impl $client {
            $(
                $(#[$fmeta])*
                #[allow(clippy::unused_unit)]
                pub async fn $f(self $(, $a: $t)*) -> Result<
                    <$crate::__actor_ret!($($r)?) as $crate::actor::Answer>::Ok,
                    $crate::exec::CallError,
                > {
                    let args = ($($a,)*);
                    $crate::actor::fits_pure_request(&args);
                    $crate::actor::fits_pure_answer::<<$crate::__actor_ret!($($r)?) as $crate::actor::Answer>::Ok>();
                    let w = $crate::actor::Packer::new(const { $crate::abi::tag_of(stringify!($f)) }).put(&args).finish();
                    let r = $crate::exec::call_buf(self.0, &w.message, w.payload).await?;
                    $crate::actor::value(&r)
                }
            )*
        }
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __actor_ret {
    () => { () };
    ($r:ty) => { $r };
}
