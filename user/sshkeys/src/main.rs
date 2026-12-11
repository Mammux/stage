//! The host key's keeper (SSH design, step 5): the only actor that holds
//! the SSH host key, in a domain of its own. Everything else can ask it to
//! sign an exchange hash, but never sees the key, and it never sees a
//! network byte.
//!
//! - `#start` with the key's 32-byte seed as payload, from the root actor
//!   (through its unbadged capability, once).
//! - `#public` with a continuation: `#public` with the 32-byte public key
//!   as payload.
//! - `#sign` with exactly 32 bytes as payload (an exchange hash) and a
//!   continuation: `#signature` with the 64-byte Ed25519 signature. Any
//!   other length is refused with `#error(BadAddr)`, so it cannot be used
//!   to sign arbitrary SSH messages.
//!
//! Root grants its capability to the SSH server only, and never registers
//! it with the name server (a lookup hands out copies to anyone).
#![no_std]
#![no_main]

use rt::abi::{tag, Delivery, Error, Message, NO_CAP};

static mut SEED: Option<[u8; 32]> = None;

fn error(d: &Delivery, e: Error) {
    let _ = rt::send(d.reply, NO_CAP, &Message::with(tag!("error"), [e.code() as u64]));
}

fn keys(_state: usize, d: &Delivery) {
    if !d.is_request() {
        return;
    }
    let seed = unsafe { &mut *core::ptr::addr_of_mut!(SEED) };
    // SAFETY: the payload belongs to this delivery.
    let payload = unsafe { d.payload() };
    match d.tag {
        t if t == tag!("start") && d.badge == 0 && seed.is_none() => match <[u8; 32]>::try_from(payload) {
            Ok(s) => {
                *seed = Some(s);
                rt::println!("sshkeys: holding the host key");
            }
            Err(_) => rt::println!("sshkeys: #start without a 32-byte seed"),
        },
        t if t == tag!("public") => match seed {
            Some(s) => {
                let _ = rt::send_buf(d.reply, NO_CAP, &Message::new(tag!("public")), &sshcrypto::ed25519::public(s));
            }
            None => error(d, Error::Dead),
        },
        t if t == tag!("sign") => match (seed, payload.len()) {
            (Some(s), 32) => {
                let sig = sshcrypto::ed25519::sign(s, payload);
                let _ = rt::send_buf(d.reply, NO_CAP, &Message::new(tag!("signature")), &sig);
            }
            (None, _) => error(d, Error::Dead),
            _ => error(d, Error::BadAddr),
        },
        _ => {}
    }
}

rt::entry!(_start, keys);
