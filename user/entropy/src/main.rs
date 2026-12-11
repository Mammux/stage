//! The entropy actor (SSH design, step 4): random bytes for everyone who
//! needs keys, from a ChaCha20 generator seeded by the virtio-rng driver.
//!
//! Setup from the root actor: `#start(timebase_hz)` with caps [the rng
//! driver, the timer], then `#init` with a continuation. It reads 64 bytes
//! from the device, folds them into its key and answers `#ok`.
//!
//! `#random(n)` (n 1..=2048) with a continuation answers `#random(n)` with
//! n bytes as payload. Each answer runs ChaCha20 under the current key for
//! 32 + n bytes: the first 32 become the next key and the rest go out, so
//! a later look at the actor's memory cannot recover earlier output (fast
//! key erasure). Before it is seeded it answers `#error(Dead)`.
//!
//! It reseeds from the device every 1 MiB of output and every 60 s: 32 new
//! bytes are XORed into the key. `#stats` answers `#stats(bytes out,
//! reseeds)`.
//!
//! Only the device's bytes make the key unpredictable. There is no
//! fallback to timer jitter: without a device, `#init` fails and the
//! actor never answers `#random` with bytes.
#![no_std]
#![no_main]

use chacha20::cipher::{KeyIvInit, StreamCipher};
use chacha20::ChaCha20;
use rt::abi::{tag, CapSlot, Delivery, Error, Message, NO_CAP, PAYLOAD_MAX, REPLY_NEW};

const SEED: usize = 64;
const RESEED_BYTES: u64 = 1 << 20;
const RESEED_SECS: u64 = 60;

struct Entropy {
    rng: CapSlot,
    timer: CapSlot,
    timebase: u64,
    init: CapSlot,
    key: [u8; 32],
    seeded: bool,
    /// The badge of the `#read` in flight, if any.
    reading: u64,
    since_reseed: u64,
    out: u64,
    reseeds: u64,
    buf: [u8; 32 + PAYLOAD_MAX],
}

static mut E: Entropy = Entropy {
    rng: NO_CAP,
    timer: NO_CAP,
    timebase: 10_000_000,
    init: NO_CAP,
    key: [0; 32],
    seeded: false,
    reading: 0,
    since_reseed: 0,
    out: 0,
    reseeds: 0,
    buf: [0; 32 + PAYLOAD_MAX],
};

impl Entropy {
    /// 32 + n bytes of keystream into `buf`; the first 32 replace the key.
    fn generate(&mut self, n: usize) -> &[u8] {
        let out = &mut self.buf[..32 + n];
        out.fill(0);
        let mut c = ChaCha20::new(&self.key.into(), &[0u8; 12].into());
        c.apply_keystream(out);
        self.key.copy_from_slice(&out[..32]);
        out[..32].fill(0);
        self.out += n as u64;
        self.since_reseed += n as u64;
        &self.buf[32..32 + n]
    }

    /// Fold device bytes into the key.
    fn mix(&mut self, seed: &[u8]) {
        for (i, b) in seed.iter().enumerate() {
            self.key[i % 32] ^= b;
        }
        // Run the generator once so the key depends on every seed byte.
        self.generate(0);
    }

    fn reseed(&mut self, n: usize) {
        if self.reading != 0 {
            return;
        }
        self.reading = rt::send(self.rng, REPLY_NEW, &Message::with(tag!("read"), [n as u64])).unwrap_or(0);
    }

    fn timer(&self) {
        let ticks = RESEED_SECS * self.timebase;
        let _ = rt::send(self.timer, REPLY_NEW, &Message::with(tag!("after"), [ticks, tag!("reseed"), 0, 0]));
    }
}

fn reply_error(reply: CapSlot, e: Error) {
    let _ = rt::send(reply, NO_CAP, &Message::with(tag!("error"), [e.code() as u64]));
}

fn entropy(_state: usize, d: &Delivery) {
    let e = unsafe { &mut *core::ptr::addr_of_mut!(E) };
    match d.tag {
        t if t == tag!("start") && d.is_request() => {
            e.timebase = d.data[0];
            e.rng = rt::keep(d.caps[0]).expect("rng cap");
            e.timer = rt::keep(d.caps[1]).expect("timer cap");
        }
        t if t == tag!("init") && d.is_request() => {
            e.init = rt::keep(d.reply).unwrap_or(NO_CAP);
            e.reseed(SEED);
            if e.reading == 0 {
                reply_error(e.init, Error::Dead);
            }
        }
        t if t == tag!("random") && e.reading != 0 && d.is_reply(e.reading) => {
            e.reading = 0;
            // SAFETY: the payload belongs to this delivery.
            let seed = unsafe { d.payload() };
            if seed.len() < 32 {
                rt::println!("entropy: the device gave {} bytes", seed.len());
                return;
            }
            e.mix(seed);
            e.since_reseed = 0;
            e.reseeds += 1;
            if !e.seeded {
                e.seeded = true;
                e.timer();
                rt::println!("entropy: seeded from virtio-rng");
                let _ = rt::send(e.init, NO_CAP, &Message::new(tag!("ok")));
                e.init = NO_CAP;
            }
        }
        t if (t == tag!("error") || d.kind == rt::abi::kind::BROKEN) && e.reading != 0 && d.is_reply(e.reading) => {
            e.reading = 0;
            rt::println!("entropy: the rng driver failed");
            if !e.seeded && e.init != NO_CAP {
                reply_error(e.init, Error::Dead);
                e.init = NO_CAP;
            }
        }
        t if t == tag!("reseed") && !d.is_request() => {
            e.reseed(32);
            e.timer();
        }
        t if t == tag!("random") && d.is_request() => {
            let n = d.data[0] as usize;
            if !(1..=PAYLOAD_MAX).contains(&n) {
                return reply_error(d.reply, Error::BadAddr);
            }
            if !e.seeded {
                return reply_error(d.reply, Error::Dead);
            }
            let bytes = e.generate(n);
            let _ = rt::send_buf(d.reply, NO_CAP, &Message::with(tag!("random"), [n as u64]), bytes);
            e.buf.fill(0);
            if e.since_reseed >= RESEED_BYTES {
                e.reseed(32);
            }
        }
        t if t == tag!("stats") && d.is_request() => {
            let _ = rt::send(d.reply, NO_CAP, &Message::with(tag!("stats"), [e.out, e.reseeds]));
        }
        _ => {}
    }
}

rt::entry!(_start, entropy);
