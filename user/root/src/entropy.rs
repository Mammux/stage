//! `demo=entropy` (SSH design, step 4): the entropy actor, checked from
//! the root actor after the normal boot.
//!
//! It draws 1 MiB in 2 KiB answers and checks that the byte frequencies
//! fit a uniform distribution (a chi-square test, far from the limit for
//! good output), that no two answers start alike, that no answer is all
//! zeroes, that out-of-range requests are refused, and that the actor
//! reseeded from the device after the first MiB. It prints the first 16
//! bytes it got, so `cargo xtask test` can check two boots differ.

use rt::abi::{tag, Message, NO_CAP, PAYLOAD_MAX};
use rt::println;

use crate::boot::{b, call};

const REPORT: rt::abi::CapSlot = rt::abi::CapSlot(1);
const DRAWS: usize = 512;
const PREFIX: usize = 16;

static mut PREFIXES: [[u8; PREFIX]; DRAWS] = [[0; PREFIX]; DRAWS];

pub async fn test() {
    let e = b().entropy;
    let mut ok = 0;
    let mut failed = 0;
    let mut check = |good: bool, what: &str| {
        if good {
            ok += 1;
        } else {
            failed += 1;
        }
        println!("entropy: {} {}", if good { "ok  " } else { "FAIL" }, what);
    };
    if e == NO_CAP {
        check(false, "the entropy actor is running (is there a virtio-rng device?)");
        return finish(ok, failed);
    }
    let refused = |r: Result<rt::exec::Reply, rt::abi::Error>| matches!(r, Err(rt::abi::Error::BadAddr));
    check(refused(call(e, &Message::with(tag!("random"), [0])).await), "#random(0) is refused");
    check(refused(call(e, &Message::with(tag!("random"), [PAYLOAD_MAX as u64 + 1])).await), "#random(2049) is refused");

    let prefixes = unsafe { &mut *core::ptr::addr_of_mut!(PREFIXES) };
    let mut counts = [0u64; 256];
    let mut zero = false;
    let mut short = false;
    for p in prefixes.iter_mut() {
        let Ok(d) = call(e, &Message::with(tag!("random"), [PAYLOAD_MAX as u64])).await else {
            short = true;
            break;
        };
        let full = d.with_payload(|bytes| {
            if bytes.len() != PAYLOAD_MAX {
                return false;
            }
            zero |= bytes.iter().all(|&x| x == 0);
            for &x in bytes {
                counts[x as usize] += 1;
            }
            p.copy_from_slice(&bytes[..PREFIX]);
            true
        });
        if !full {
            short = true;
            break;
        }
    }
    check(!short, "1 MiB drawn in 512 answers of 2 KiB");
    let expected = (DRAWS * PAYLOAD_MAX / 256) as u64;
    let chi2: u64 = counts.iter().map(|&c| (c.abs_diff(expected)).pow(2)).sum::<u64>() / expected;
    // 255 degrees of freedom: mean 255, standard deviation about 23.
    check(chi2 < 400, "byte frequencies fit a uniform distribution");
    println!("entropy: chi-square {} (255 degrees of freedom)", chi2);
    let mut repeat = false;
    for i in 0..DRAWS {
        for j in i + 1..DRAWS {
            repeat |= prefixes[i] == prefixes[j];
        }
    }
    check(!repeat && !zero, "no answer repeats the start of another, none is all zeroes");
    // The reseed after the first MiB is under way: give it up to a second.
    let mut seeds = (0, 0);
    for _ in 0..20 {
        if let Ok(s) = call(e, &Message::new(tag!("stats"))).await {
            seeds = (s.data[0], s.data[1]);
        }
        if seeds.1 >= 2 {
            break;
        }
        crate::sessions::sleep_ms(50).await;
    }
    println!("entropy: {} bytes out, {} seeding(s) from the device", seeds.0, seeds.1);
    check(seeds.1 >= 2, "reseeded from the device after 1 MiB");
    let mut hex = [0u8; 2 * PREFIX];
    for (i, x) in prefixes[0].iter().enumerate() {
        hex[2 * i] = b"0123456789abcdef"[(x >> 4) as usize];
        hex[2 * i + 1] = b"0123456789abcdef"[(x & 15) as usize];
    }
    println!("entropy: first bytes {}", core::str::from_utf8(&hex).unwrap_or("?"));
    finish(ok, failed)
}

fn finish(ok: u32, failed: u32) {
    if failed == 0 {
        println!("entropy: all {} checks passed", ok);
        let _ = rt::send_buf(b().shell, NO_CAP, &Message::new(tag!("bytes")), b"exit\r");
    } else {
        println!("entropy: {} of {} checks failed", failed, ok + failed);
        let _ = rt::send(REPORT, NO_CAP, &Message::with(tag!("done"), [0, 0]));
    }
}
