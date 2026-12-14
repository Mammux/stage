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
//!
//! Named links, step 3: `#start` may carry 64 bytes, the second 32 the
//! seed of the instance's link host key. Capabilities badged `LINK_ONLY`
//! (root gives one to each bridge) may only ask `#linkpublic` and
//! `#linksign` (a 32-byte transcript hash, signed behind
//! `sshcrypto::link::CONTEXT`); no other capability may use the link
//! key, so neither key can sign for the other's protocol.
#![no_std]
#![no_main]

use rt::abi::{tag, Delivery, Error, Message, NO_CAP};

static mut SEED: Option<[u8; 32]> = None;
/// The link host key's seed (named links, step 3), if the instance has
/// one: the second 32 bytes of `#start`, when not all zero.
static mut LINK: Option<[u8; 32]> = None;

/// Badge bit of a capability for links: it may only `#linkpublic` and
/// `#linksign`, and other capabilities may not use the link key.
const LINK_ONLY: u64 = 1 << 40;

fn error(d: &Delivery, e: Error) {
    let _ = rt::send(d.reply, NO_CAP, &Message::with(tag!("error"), [e.code() as u64]));
}

fn keys(_state: usize, d: &Delivery) {
    if !d.is_request() {
        return;
    }
    let seed = unsafe { &mut *core::ptr::addr_of_mut!(SEED) };
    let link = unsafe { &mut *core::ptr::addr_of_mut!(LINK) };
    let for_links = d.badge & LINK_ONLY != 0;
    if for_links != (d.tag == tag!("linkpublic") || d.tag == tag!("linksign")) {
        return error(d, Error::BadCap);
    }
    // SAFETY: the payload belongs to this delivery.
    let payload = unsafe { d.payload() };
    match d.tag {
        t if t == tag!("start") && d.badge == 0 && seed.is_none() && payload.len() == 64 => {
            let (s, l) = (<[u8; 32]>::try_from(&payload[..32]).unwrap(), <[u8; 32]>::try_from(&payload[32..]).unwrap());
            *seed = Some(s);
            if l != [0; 32] {
                *link = Some(l);
            }
            rt::println!("sshkeys: holding the host key{}", if link.is_some() { " and the link key" } else { "" });
        }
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
        t if t == tag!("linkpublic") => match link {
            Some(s) => {
                let _ = rt::send_buf(d.reply, NO_CAP, &Message::new(tag!("public")), &sshcrypto::ed25519::public(s));
            }
            None => error(d, Error::Dead),
        },
        // A link transcript hash, signed behind the link context.
        t if t == tag!("linksign") => match (link, <&[u8; 32]>::try_from(payload)) {
            (Some(s), Ok(h)) => {
                let sig = sshcrypto::link::sign(s, h);
                let _ = rt::send_buf(d.reply, NO_CAP, &Message::new(tag!("signature")), &sig);
            }
            (None, _) => error(d, Error::Dead),
            _ => error(d, Error::BadAddr),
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
