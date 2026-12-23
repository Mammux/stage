//! `run checksum ALGORITHM [MESSAGE]`: a pure checksum actor.
//!
//! The actor is written with [`rt::pure_actor!`]: it is a zero-sized
//! value, takes only the algorithm and the message bytes, and answers
//! the digest. `SHA256` and `SHA512` are supported; an unknown identifier
//! answers `BadAddr`. The program starts the actor in its own domain,
//! asks it through the generated client and prints the digest in hex.
#![no_std]
#![no_main]

use core::fmt::{self, Write};

use rt::abi::{tag, Delivery, Error};
use rt::actor::Bytes;
use rt::exec::{CallError, Executor};
use rt::program::{Started, Workers};
use rt::team::{Event, Restart, Team};

/// Checksum identifiers, as FNV-1a selectors of their names.
const SHA256: u64 = tag!("SHA256");
const SHA512: u64 = tag!("SHA512");

rt::pure_actor! {
    /// Computes a checksum of a short message.
    pub actor Checksum {
        client ChecksumClient;
        /// `id` is the selector of `SHA256` or `SHA512`; an unknown id is
        /// `Err(BadAddr)`. `message` is at most `PAYLOAD_MAX` bytes.
        fn checksum(id: u64, message: &[u8]) -> Result<Bytes<64>, Error>;
    }
}

/// The stateless implementation of the protocol.
struct DigestCore;

impl Checksum for DigestCore {
    fn checksum(&self, id: u64, message: &[u8]) -> Result<Bytes<64>, Error> {
        match id {
            SHA256 => Ok(Bytes::from(&sshcrypto::sha256(&[message]))),
            SHA512 => {
                use sshcrypto::sha2::{Digest, Sha512};
                let mut h = Sha512::new();
                h.update(message);
                let d = h.finalize();
                Ok(Bytes::from(d.as_slice()))
            }
            _ => Err(Error::BadAddr),
        }
    }
}

fn checksum_actor(_state: usize, d: &'static Delivery) {
    DigestCore.serve(d);
}

static mut M: Main = Main { start: None, workers: Workers::new(), asked: false };
static mut TEAM: Team<1> = Team::new();
static mut EXEC: Executor<1, 512> = Executor::new();

struct Main {
    start: Option<Started>,
    workers: Workers,
    asked: bool,
}

fn m() -> &'static mut Main {
    // SAFETY: only the main actor (state 0) touches it, one delivery at a
    // time; the checksum actor never does.
    unsafe { &mut *core::ptr::addr_of_mut!(M) }
}

fn team() -> &'static mut Team<1> {
    // SAFETY: as for `m`.
    unsafe { &mut *core::ptr::addr_of_mut!(TEAM) }
}

fn exec() -> &'static mut Executor<1, 512> {
    // SAFETY: as for `m`.
    unsafe { &mut *core::ptr::addr_of_mut!(EXEC) }
}

/// Ask the checksum actor, print the digest, then stop it and exit.
async fn run() {
    let m = m();
    let Some(mut start) = m.start else { return };
    let args = start.args.as_str();
    let (name, message) = match args.split_once(' ') {
        Some((name, rest)) => (name, rest),
        None => (args, ""),
    };
    if name.is_empty() {
        let _ = write!(start.console, "usage: run checksum ALGORITHM [MESSAGE]\r\n");
        let _ = start.console.flush().await;
        end(&mut start, 1).await;
        return;
    }
    let id = rt::abi::tag_of(name);
    let result = ChecksumClient(team().cap(0)).checksum(id, message.as_bytes()).await;
    let code = match result {
        Ok(digest) => {
            let _ = write!(start.console, "checksum: {name} = ");
            let _ = write_hex(&mut start.console, &digest);
            let _ = write!(start.console, "\r\n");
            0
        }
        Err(CallError::Refused(_)) => {
            let _ = write!(start.console, "checksum: unknown algorithm {name}\r\n");
            2
        }
        Err(_) => {
            let _ = write!(start.console, "checksum: the actor failed\r\n");
            2
        }
    };
    end(&mut start, code).await;
}

async fn end(start: &mut Started, code: u64) {
    let _ = start.console.flush().await;
    team().stop();
    m().workers.drop_caps();
    let _ = start.exit(code);
}

fn write_hex(w: &mut impl Write, bytes: &[u8]) -> fmt::Result {
    for b in bytes {
        write!(w, "{b:02x}")?;
    }
    Ok(())
}

fn handle(state: usize, d: &'static Delivery) {
    if state != 0 {
        checksum_actor(state, d);
        return;
    }
    let m = m();
    if exec().deliver(d) || m.workers.take(d) {
        return;
    }
    if m.start.is_none() {
        let Some(Ok(start)) = Started::from(d).map(Started::keep) else { return };
        m.start = Some(start);
        team().add(_start, 1, Restart::Temporary);
        if team().start(&m.workers).is_err() {
            let mut console = start.console;
            let _ = write!(console, "checksum: no capability to start the actor\r\n");
            let _ = console.flush();
            let _ = start.exit(2);
        }
        return;
    }
    match team().handle(d) {
        Event::Up(_) if !m.asked => {
            m.asked = true;
            let _ = exec().spawn(run());
        }
        Event::GaveUp { .. } => {
            if let Some(mut start) = m.start {
                let _ = write!(start.console, "checksum: the actor could not start\r\n");
                let _ = start.console.flush();
                let _ = start.exit(2);
            }
        }
        _ => {}
    }
}

rt::manifest!(workers);
rt::entry!(_start, handle);
