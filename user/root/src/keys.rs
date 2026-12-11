//! `demo=keys` (SSH design, step 5): the host key's keeper and the
//! cryptography, checked from the root actor after the normal boot.
//!
//! The keeper gives its public key and signs a 32-byte message; it refuses
//! other lengths, and a second `#start` through a client capability does
//! not change its key. The secrets page is wiped, the disk has
//! `authorized_keys` and no host key. Then `cryptobench` times a hybrid key
//! exchange, X25519, Ed25519 signing and checking, and the packet cipher in
//! the guest. The public key, message and signature are printed so that
//! `cargo xtask test` can check the signature on the host against the key
//! it made at build time.

use rt::abi::{rights, tag, Error, Message, NO_CAP};
use rt::println;

use crate::boot::{b, call, load_with, sup, CLIENT};

const REPORT: rt::abi::CapSlot = rt::abi::CapSlot(1);
const SPAWN: rt::abi::CapSlot = rt::abi::CapSlot(2);
const MEMORY: rt::abi::CapSlot = rt::abi::CapSlot(3);
const MSG: &[u8; 32] = b"demo=keys: a stand-in hash ....!";

fn hex(b: &[u8], out: &mut [u8]) -> usize {
    for (i, x) in b.iter().enumerate() {
        out[2 * i] = b"0123456789abcdef"[(x >> 4) as usize];
        out[2 * i + 1] = b"0123456789abcdef"[(x & 15) as usize];
    }
    2 * b.len()
}

fn show(what: &str, b: &[u8]) {
    let mut h = [0u8; 128];
    let n = hex(b, &mut h);
    println!("keys: {} {}", what, core::str::from_utf8(&h[..n]).unwrap_or("?"));
}

async fn sign(k: rt::abi::CapSlot, m: &[u8]) -> Result<[u8; 64], Error> {
    let a = rt::exec::ask_buf(k, &Message::new(tag!("sign")), m)?;
    let d = a.await;
    if d.tag != tag!("signature") {
        return Err(if d.tag == tag!("error") { Error::from_code(d.data[0] as i64).unwrap_or(Error::BadCap) } else { Error::Dead });
    }
    d.payload().try_into().map_err(|_| Error::BadAddr)
}

pub async fn test() {
    let k = b().sshkeys;
    let mut ok = 0;
    let mut failed = 0;
    let mut check = |good: bool, what: &str| {
        if good {
            ok += 1;
        } else {
            failed += 1;
        }
        println!("keys: {} {}", if good { "ok  " } else { "FAIL" }, what);
    };
    let public = match call(k, &Message::new(tag!("public"))).await {
        Ok(d) if d.payload().len() == 32 => {
            let mut p = [0u8; 32];
            p.copy_from_slice(d.payload());
            Some(p)
        }
        _ => None,
    };
    check(public.is_some(), "the keeper gives its 32-byte public key");
    let sig = sign(k, MSG).await;
    check(sig.is_ok(), "the keeper signs a 32-byte message");
    check(sign(k, &MSG[..31]).await == Err(Error::BadAddr), "the keeper refuses to sign 31 bytes");
    check(sign(k, &[0; 33]).await == Err(Error::BadAddr), "the keeper refuses to sign 33 bytes");
    // A client cannot give it another key.
    let client = rt::mint(k, CLIENT | 20, rights::SEND).unwrap_or(NO_CAP);
    let _ = rt::send_buf(client, NO_CAP, &Message::new(tag!("start")), &[0; 32]);
    let again = sign(client, MSG).await;
    check(again.is_ok() && again == sig, "a #start from a client changes nothing (same signature through it)");
    let _ = rt::drop_cap(client);
    let page = unsafe { core::slice::from_raw_parts(rt::abi::layout::SECRETS_BASE as *const u8, 4096) };
    check(page.iter().all(|&x| x == 0), "the secrets page is wiped");
    let fs = sup().actor(crate::boot::FS_CHILD);
    let open = |name: &'static [u8]| async move {
        match rt::exec::ask_buf(fs, &Message::new(tag!("open")), name) {
            Ok(a) => a.await.tag == tag!("file"),
            Err(_) => false,
        }
    };
    let files = Some(open(b"authorized_keys").await && !open(b"host_ed25519.seed").await && !open(b"ssh_host_ed25519_key").await);
    check(files == Some(true), "the disk has authorized_keys and no host key");
    if let (Some(p), Ok(s)) = (public, sig) {
        show("public", &p);
        show("message", MSG);
        show("signature", &s);
    }

    // Time the cryptography in the guest.
    match load_with("cryptobench", NO_CAP, 100).await {
        Ok((dom, bench)) => {
            // ML-KEM needs more than the default 16 KiB of stack, and a
            // whole hybrid exchange more than the default 20 ms slice.
            let mut m = Message::with(tag!("stack"), [48]);
            m.caps[0] = dom;
            check(call(MEMORY, &m).await.is_ok(), "the bench domain's stacks grow to 48 KiB");
            let _ = rt::send(bench, NO_CAP, &Message::with(tag!("start"), [b().timebase]));
            let names = ["hybrid key exchange, both sides", "curve25519 exchange, server side", "Ed25519 signature", "Ed25519 check", "32 KiB sealed and opened"];
            for (i, name) in names.iter().enumerate() {
                match call(bench, &Message::with(tag!("step"), [i as u64])).await {
                    Ok(d) => {
                        println!("keys: {}: {} us", name, d.data[0]);
                        check(d.data[1] == 1, name);
                    }
                    Err(_) => check(false, name),
                }
            }
            let mut m = Message::new(tag!("kill"));
            m.caps[0] = dom;
            let _ = call(SPAWN, &m).await;
            let _ = rt::drop_cap(dom);
            let _ = rt::drop_cap(bench);
        }
        Err(_) => check(false, "cryptobench loads"),
    }

    if failed == 0 {
        println!("keys: all {} checks passed", ok);
        let _ = rt::send_buf(b().shell, NO_CAP, &Message::new(tag!("bytes")), b"exit\r");
    } else {
        println!("keys: {} of {} checks failed", failed, ok + failed);
        let _ = rt::send(REPORT, NO_CAP, &Message::with(tag!("done"), [0, 0]));
    }
}
