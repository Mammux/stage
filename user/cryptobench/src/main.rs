//! Times the SSH server's cryptography in the guest (SSH design, step 5),
//! for `demo=keys`. The root actor sends `#step(i)` with a continuation for
//! i = 0..5, one at a time, so no handler comes near its time slice; each
//! answers `#took(microseconds, ok)`:
//!
//! 0. both sides of a hybrid key exchange (the client's ML-KEM key pair is
//!    made here too), and the client gets the same K as the server;
//! 1. the server side of a curve25519-sha256 exchange (one X25519);
//! 2. an Ed25519 signature; 3. its check;
//! 4. sealing and opening 32 KiB in packets of 2 KiB.
//!
//! `#start(timebase_hz)` comes first.
#![no_std]
#![no_main]

use rt::abi::{tag, Delivery, Message, NO_CAP};
use sshcrypto::kex;

static mut TIMEBASE: u64 = 10_000_000;
static mut SIG: [u8; 64] = [0; 64];

fn now() -> u64 {
    let t: u64;
    unsafe { core::arch::asm!("rdtime {}", out(reg) t) };
    t
}

fn run(step: u64) -> bool {
    match step {
        0 => {
            let (dk_seed, c_secret) = ([0x33u8; 64], [0x55u8; 32]);
            let mut init = [0u8; kex::HYBRID_INIT_LEN];
            init[..kex::MLKEM768_EK_LEN].copy_from_slice(&kex::client::encapsulation_key(&dk_seed));
            init[kex::MLKEM768_EK_LEN..].copy_from_slice(&kex::client::x25519_public(&c_secret));
            match kex::hybrid(&init, [0x42; 32], [0x24; 32]) {
                Ok((reply, k)) => kex::client::hybrid_k(&dk_seed, c_secret, &reply) == Ok(k),
                Err(_) => false,
            }
        }
        1 => kex::x25519([0x24; 32], &[9; 32]).is_ok(),
        2 => {
            unsafe { SIG = sshcrypto::ed25519::sign(&[1; 32], &[2; 32]) };
            true
        }
        3 => sshcrypto::ed25519::verify(&sshcrypto::ed25519::public(&[1; 32]), &[2; 32], unsafe { &*core::ptr::addr_of!(SIG) }),
        _ => {
            let c = sshcrypto::cipher::ChachaPoly::new(&[7; 64]);
            let mut p = [0u8; 2048];
            let mut ok = true;
            for seq in 0..16 {
                p[..4].copy_from_slice(&2044u32.to_be_bytes());
                let tag = c.seal(seq, &mut p);
                ok &= c.length(seq, p[..4].try_into().unwrap()) == 2044 && c.open(seq, &mut p, &tag);
            }
            ok
        }
    }
}

fn bench(_state: usize, d: &Delivery) {
    if !d.is_request() {
        return;
    }
    match d.tag {
        t if t == tag!("start") => unsafe { TIMEBASE = d.data[0].max(1) },
        t if t == tag!("step") => {
            let t0 = now();
            let ok = run(d.data[0]);
            let us = (now() - t0) * 1_000_000 / unsafe { TIMEBASE };
            let _ = rt::send(d.reply, NO_CAP, &Message::with(tag!("took"), [us, ok as u64]));
        }
        _ => {}
    }
}

rt::entry!(_start, bench);
