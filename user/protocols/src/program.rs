//! How a program from the disk is started and how it says it is done
//! (milestone 7): root sends it `#start` with a console in caps[0], the
//! timebase (timer ticks per second) in data[0], its command-line
//! arguments as payload (`run primes 100` gives `100`) and the caller's
//! continuation; the program answers that continuation with
//! `#exited(code)`, or the caller gets `#broken` if it dies first.

use abi::Delivery;

pub use crate::{DecodeError, Incoming, Outbound};

/// The longest argument string a program gets.
pub const ARGS_MAX: usize = 112;

crate::messages! {
    /// To a program.
    pub request enum Request<'a> {
        Start("start") { cap console @ 0, word timebase @ 0, payload args },
    }
}

crate::messages! {
    /// From a program, to the continuation that came with `Start`.
    pub reply enum Response {
        Exited("exited") { word code @ 0 },
    }
}

crate::messages! {
    /// To a program, before `#start`: what its manifest
    /// ([`crate::manifest`]) asks for besides a console. `Display`, `Own`
    /// and `Clock` (manifest `window`) come only when a desktop shell (the
    /// terminal's) runs it.
    pub request enum Setup {
        /// A display capability, labelled with the program's name, and the
        /// memory actor, for its surface.
        Display("display") { cap display @ 0, cap memory @ 1 },
        /// Its own domain (MAP and GRANT, to map its surface) and itself
        /// (SEND and GRANT, to mint its event capability).
        Own("own") { cap domain @ 0, cap actor @ 1 },
        /// The timer, and the Unix time in nanoseconds at timer tick 0 (0
        /// without a real-time clock).
        Clock("clock") { word epoch_ns @ 0, cap timer @ 0 },
        /// A capability for asking for shells ([`Shells`], the terminal
        /// app), and its own domain with SPAWN and GRANT, to create them
        /// under.
        Shells("shells") { cap shells @ 0, cap domain @ 1 },
        /// The trace service, through a capability that may only
        /// `#snapshot` (badge `abi::snapshot::OBSERVER`): for a program
        /// whose manifest lists `observe` (the monitor app).
        Observe("observe") { cap tracer @ 0 },
        /// For starting actors of its own (worker actors, `pprimes`): the
        /// spawn actor through a capability that may only start, stop and
        /// watch actors (badge `abi::spawn::ACTORS`), its own domain with
        /// SPAWN and GRANT, and how many harts there are. For a program whose
        /// manifest lists `workers` (see [`crate::manifest`]).
        Workers("workers") { word harts @ 0, cap spawn @ 0, cap domain @ 1 },
        /// The kernel's timer actor (SEND only), for `#after`: time-outs
        /// and sleeps (manifest `timer`).
        Timer("timer") { cap timer @ 0 },
        /// The program's own read-write directory, `data/NAME` on the
        /// disk (manifest `data`).
        Data("data") { cap dir @ 0 },
        /// A read-only view of directory `dir` number `index` of its
        /// manifest (`dir PATH`).
        Dir("dir") { word index @ 0, cap dir @ 0 },
        /// A client capability for the system service `name`
        /// (`abi::tag_of` of its name, manifest `service NAME`), and, for a
        /// service that answers through capabilities the program hands
        /// it (`net`: a connection's events go to a holder), `events`, a
        /// capability to the program itself (SEND and GRANT, badge
        /// [`SERVICE_EVENTS`]); `NO_CAP` otherwise.
        Service("service") { word name @ 0, cap service @ 0, cap events @ 1 },
        /// For a program whose manifest lists `listen PORT`: a client
        /// capability to the stack that may `#listen` on TCP port `port`
        /// and give that listener credit (and `#connect` and `#ping`), and
        /// a capability to the program itself (SEND and GRANT, badge
        /// [`LISTEN_EVENTS`]) to listen with, so `#accepted` comes with
        /// that badge.
        Listen("listen") { word port @ 0, cap stack @ 0, cap events @ 1 },
    }
}

crate::messages! {
    /// To the capability of [`Setup::Shells`] (the root actor): load a
    /// shell under `domain` (SPAWN), whose console, tty and report are
    /// `terminal` (an unbadged capability with GRANT, minted with the
    /// terminal's badges `TTY` and `BYE`). Answered with the shell.
    pub request enum Shells {
        Shell("shell") { cap terminal @ 0, cap domain @ 1 },
    }
}

crate::messages! {
    /// The answer to [`Shells::Shell`]: the shell, for typed `#bytes`.
    pub reply enum Shelled {
        Shell("shell") { cap shell @ 0 },
    }
}

/// The badge on the capability to itself that a program gets with
/// [`Setup::Service`]: what the service sends through it carries this.
pub const SERVICE_EVENTS: u64 = 1 << 63 | 0x5e7;

/// The badge on the capability to itself that a program gets with
/// [`Setup::Listen`]: the stack's `#accepted` (and the events of a
/// connection not yet routed elsewhere) carry it.
pub const LISTEN_EVENTS: u64 = 1 << 63 | 0x5e8;
/// The badge of the capability root keeps to a program whose manifest
/// says `provide NAME`, to ask it for sessions (`protocols::amqp::Factory`).
pub const PROVIDER: u64 = 1 << 63 | 0x5e9;

/// The badges a terminal's capabilities to itself carry for its shell:
/// its console and tty (`#write`, `#flush`) and its report (`#done`).
pub const TERMINAL_TTY: u64 = 1 << 63 | 1;
pub const TERMINAL_BYE: u64 = 1 << 63 | 2;

/// Decode `#start`; `Ok(None)` for any other message.
pub fn decode_start<'a>(d: &Delivery, payload: &'a [u8]) -> Result<Option<Incoming<Request<'a>>>, DecodeError> {
    Ok(Request::decode(d, payload)?.map(|r| Incoming::new(d, r)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::delivery;
    use abi::{kind, tag, CapSlot};

    #[test]
    fn keeps_v1_layout() {
        let w = Request::Start { console: CapSlot(5), timebase: 10_000_000, args: b"100" }.encode();
        assert_eq!((w.message.tag, w.message.caps[0], w.message.data[0], w.payload), (tag!("start"), CapSlot(5), 10_000_000, &b"100"[..]));
        let w = Response::Exited { code: 3 }.encode();
        assert_eq!((w.message.tag, w.message.data[0]), (tag!("exited"), 3));
        let mut page = delivery(tag!("start"), kind::REQUEST, [42, 0, 0, 0, 0], b"7 8");
        page.delivery_mut().caps[0] = CapSlot(7);
        let s = decode_start(page.delivery(), page.payload()).unwrap().unwrap();
        assert_eq!((s.request, s.reply), (Request::Start { console: CapSlot(7), timebase: 42, args: b"7 8" }, CapSlot(3)));
    }

    #[test]
    fn keeps_setup_layout() {
        let m = Setup::Display { display: CapSlot(4), memory: CapSlot(5) }.encode().message;
        assert_eq!((m.tag, m.caps), (tag!("display"), [CapSlot(4), CapSlot(5)]));
        let m = Setup::Observe { tracer: CapSlot(3) }.encode().message;
        assert_eq!((m.tag, m.caps[0]), (tag!("observe"), CapSlot(3)));
        let m = Setup::Own { domain: CapSlot(6), actor: CapSlot(7) }.encode().message;
        assert_eq!((m.tag, m.caps), (tag!("own"), [CapSlot(6), CapSlot(7)]));
        let m = Setup::Clock { epoch_ns: 1_765_000_000_000_000_000, timer: CapSlot(8) }.encode().message;
        assert_eq!((m.tag, m.data[0], m.caps[0]), (tag!("clock"), 1_765_000_000_000_000_000, CapSlot(8)));
        let mut page = delivery(tag!("clock"), kind::REQUEST, [99, 0, 0, 0, 0], b"");
        page.delivery_mut().caps[0] = CapSlot(9);
        assert_eq!(Setup::decode(page.delivery(), page.payload()).unwrap(), Some(Setup::Clock { epoch_ns: 99, timer: CapSlot(9) }));
        let m = Setup::Workers { harts: 4, spawn: CapSlot(12), domain: CapSlot(13) }.encode().message;
        assert_eq!((m.tag, m.data[0], m.caps[0], m.caps[1]), (tag!("workers"), 4, CapSlot(12), CapSlot(13)));
        let m = Setup::Timer { timer: CapSlot(5) }.encode().message;
        assert_eq!((m.tag, m.caps[0]), (tag!("timer"), CapSlot(5)));
        let m = Setup::Data { dir: CapSlot(6) }.encode().message;
        assert_eq!((m.tag, m.caps[0]), (tag!("data"), CapSlot(6)));
        let m = Setup::Dir { index: 1, dir: CapSlot(7) }.encode().message;
        assert_eq!((m.tag, m.data[0], m.caps[0]), (tag!("dir"), 1, CapSlot(7)));
        let m = Setup::Service { name: abi::tag_of("net"), service: CapSlot(8), events: CapSlot(9) }.encode().message;
        assert_eq!((m.tag, m.data[0], m.caps), (tag!("service"), tag!("net"), [CapSlot(8), CapSlot(9)]));
        let m = Setup::Listen { port: 5672, stack: CapSlot(3), events: CapSlot(4) }.encode().message;
        assert_eq!((m.tag, m.data[0], m.caps), (tag!("listen"), 5672, [CapSlot(3), CapSlot(4)]));
        let m = Setup::Shells { shells: CapSlot(10), domain: CapSlot(11) }.encode().message;
        assert_eq!((m.tag, m.caps), (tag!("shells"), [CapSlot(10), CapSlot(11)]));
        let m = Shells::Shell { terminal: CapSlot(12), domain: CapSlot(13) }.encode().message;
        assert_eq!((m.tag, m.caps), (tag!("shell"), [CapSlot(12), CapSlot(13)]));
        let m = Shelled::Shell { shell: CapSlot(14) }.encode().message;
        assert_eq!((m.tag, m.caps[0]), (tag!("shell"), CapSlot(14)));
        let page = delivery(tag!("start"), kind::REQUEST, [0; 5], b"");
        assert_eq!(Setup::decode(page.delivery(), page.payload()).unwrap(), None);
    }
}
