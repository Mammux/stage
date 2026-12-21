//! The program side of `#start` / `#exited`.

pub use protocols::program::*;

use core::fmt;

use abi::{CapSlot, Delivery, Error, NO_CAP};

use crate::console::Console;

/// A program's `#start`: its console, the continuation to answer, the
/// timebase and a copy of its arguments, so it can be kept past the
/// handler (after [`keep`](Started::keep)) or moved into a task.
#[derive(Clone, Copy, Debug)]
pub struct Started {
    pub console: Console,
    pub reply: CapSlot,
    /// Timer ticks (`rt::time`) per second.
    pub timebase: u64,
    pub args: Args,
}

/// Command-line arguments, copied out of the receive page.
#[derive(Clone, Copy)]
pub struct Args {
    buf: [u8; ARGS_MAX],
    len: u8,
}

impl Args {
    /// No arguments.
    pub const fn empty() -> Args {
        Args { buf: [0; ARGS_MAX], len: 0 }
    }

    pub fn new(bytes: &[u8]) -> Args {
        let mut a = Args { buf: [0; ARGS_MAX], len: bytes.len().min(ARGS_MAX) as u8 };
        a.buf[..a.len as usize].copy_from_slice(&bytes[..a.len as usize]);
        a
    }

    /// The arguments as text (empty if they are not UTF-8).
    pub fn as_str(&self) -> &str {
        core::str::from_utf8(&self.buf[..self.len as usize]).unwrap_or("")
    }

    /// The arguments split at spaces.
    pub fn words(&self) -> impl Iterator<Item = &str> {
        self.as_str().split_ascii_whitespace()
    }
}

impl fmt::Debug for Args {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), f)
    }
}

impl Started {
    /// The `#start` in `d`, if it is one. Its capabilities are in the
    /// receive window: [`keep`](Started::keep) them to use them after this
    /// handler.
    pub fn from(d: &Delivery) -> Option<Started> {
        // SAFETY: the payload belongs to this delivery and is copied here.
        let payload = unsafe { d.payload() };
        let Ok(Some(i)) = decode_start(d, payload) else { return None };
        let Request::Start { console, timebase, args } = i.request;
        Some(Started { console: Console(console), reply: i.reply, timebase, args: Args::new(args) })
    }

    /// Keep the console and the continuation past this delivery (a
    /// one-way `#start` has none).
    pub fn keep(self) -> Result<Started, Error> {
        let console = Console(crate::keep(self.console.0)?);
        let reply = if self.reply == NO_CAP { NO_CAP } else { crate::keep(self.reply)? };
        Ok(Started { console, reply, ..self })
    }

    /// Answer `#exited(code)`.
    pub fn exit(self, code: u64) -> Result<u64, Error> {
        crate::respond(self.reply, Response::Exited { code })
    }
}

/// What a graphical program gets before `#start` ([`Setup`]): collect it
/// with [`take`](Gui::take) from the program's handler.
#[derive(Clone, Copy, Debug)]
pub struct Gui {
    pub display: CapSlot,
    pub memory: CapSlot,
    pub domain: CapSlot,
    pub me: CapSlot,
    pub timer: CapSlot,
    /// For asking for shells, and the domain to create them under
    /// ([`Setup::Shells`], the terminal app); `NO_CAP` if not given.
    pub shells: CapSlot,
    pub spawn_domain: CapSlot,
    /// The trace service, for `#snapshot` only ([`Setup::Observe`], the
    /// monitor app); `NO_CAP` if not given.
    pub tracer: CapSlot,
    /// Unix time in nanoseconds at timer tick 0 (0 without a real-time
    /// clock); see [`crate::calendar::now_ns`].
    pub epoch_ns: u64,
}

impl Gui {
    pub const fn new() -> Gui {
        Gui { display: NO_CAP, memory: NO_CAP, domain: NO_CAP, me: NO_CAP, timer: NO_CAP, shells: NO_CAP, spawn_domain: NO_CAP, tracer: NO_CAP, epoch_ns: 0 }
    }

    /// Keep the capabilities of a [`Setup`] message; false if `d` is none.
    pub fn take(&mut self, d: &Delivery) -> bool {
        let keep = |c: CapSlot| if c == NO_CAP { NO_CAP } else { crate::keep(c).unwrap_or(NO_CAP) };
        match Setup::decode(d, &[]) {
            Ok(Some(Setup::Display { display, memory })) => (self.display, self.memory) = (keep(display), keep(memory)),
            Ok(Some(Setup::Own { domain, actor })) => (self.domain, self.me) = (keep(domain), keep(actor)),
            Ok(Some(Setup::Clock { epoch_ns, timer })) => (self.epoch_ns, self.timer) = (epoch_ns, keep(timer)),
            Ok(Some(Setup::Shells { shells, domain })) => (self.shells, self.spawn_domain) = (keep(shells), keep(domain)),
            Ok(Some(Setup::Observe { tracer })) => self.tracer = keep(tracer),
            _ => return false,
        }
        true
    }

    /// Everything a window needs is there.
    pub fn ready(&self) -> bool {
        self.display != NO_CAP && self.memory != NO_CAP && self.domain != NO_CAP && self.me != NO_CAP
    }
}

/// What a program gets for starting actors of its own ([`Setup::Workers`],
/// before `#start`): collect it with [`take`](Workers::take) in the
/// handler, then [`start`](Workers::start) actors in the program's own
/// domain. They share its memory and run on any hart, at the same time as
/// each other: give each one state of its own (`state`), not shared
/// statics, and drop their capabilities when done so that they end.
#[derive(Clone, Copy, Debug)]
pub struct Workers {
    /// How many harts there are.
    pub harts: u64,
    /// The spawn actor, for `#actor`, `#stop` and `#monitor` only.
    pub spawn: CapSlot,
    /// The program's own domain, with SPAWN and GRANT.
    pub domain: CapSlot,
    /// The kernel's timer actor, for [`exec::within`](crate::exec::within)
    /// and [`exec::sleep`](crate::exec::sleep) ([`Setup::Timer`]);
    /// `NO_CAP` until it comes.
    pub timer: CapSlot,
}

impl Workers {
    #[allow(clippy::new_without_default)]
    pub const fn new() -> Workers {
        Workers { harts: 1, spawn: NO_CAP, domain: NO_CAP, timer: NO_CAP }
    }

    /// Keep the capabilities of a [`Setup::Workers`] or [`Setup::Timer`];
    /// false if `d` is something else.
    pub fn take(&mut self, d: &Delivery) -> bool {
        let keep = |c: CapSlot| if c == NO_CAP { NO_CAP } else { crate::keep(c).unwrap_or(NO_CAP) };
        match Setup::decode(d, &[]) {
            Ok(Some(Setup::Workers { harts, spawn, domain })) => {
                (self.harts, self.spawn, self.domain) = (harts.max(1), keep(spawn), keep(domain));
            }
            Ok(Some(Setup::Timer { timer })) => self.timer = keep(timer),
            _ => return false,
        }
        true
    }

    /// Whether actors can be started.
    pub fn ready(&self) -> bool {
        self.spawn != NO_CAP && self.domain != NO_CAP
    }

    /// A new actor in the program's domain, entering at `entry` (a
    /// handler entry made with [`rt::entry!`](crate::entry)) with `state`:
    /// its capability (SEND, GRANT, KILL).
    pub async fn start(&self, entry: u64, state: u64) -> Result<CapSlot, Error> {
        crate::domain::Spawn(self.spawn).actor(self.domain, entry, state).await
    }

    /// Drop the capabilities.
    pub fn drop_caps(&mut self) {
        for c in [self.spawn, self.domain, self.timer] {
            if c != NO_CAP {
                let _ = crate::drop_cap(c);
            }
        }
        (self.spawn, self.domain, self.timer) = (NO_CAP, NO_CAP, NO_CAP);
    }
}

/// Everything a program was granted before `#start`, by its manifest
/// ([`manifest!`](crate::manifest!)): collect it with
/// [`take`](Caps::take) in the handler. What the manifest did not list
/// stays `NO_CAP`.
#[derive(Clone, Copy, Debug)]
pub struct Caps {
    /// `window`, `shells`, `observe` (and the clock that comes with a
    /// window).
    pub gui: Gui,
    /// `workers` and `timer`.
    pub workers: Workers,
    /// `data`: its own read-write directory.
    pub data: CapSlot,
    /// `dir PATH`, in the manifest's order: read-only directories.
    pub dirs: [CapSlot; protocols::manifest::MAX_DIRS],
    /// `service NAME`: each service's name (`abi::tag_of`) and client
    /// capability.
    pub services: [(u64, CapSlot); protocols::manifest::MAX_SERVICES],
    /// A capability to the program itself (badge
    /// `protocols::program::SERVICE_EVENTS`) that came with a service, for
    /// the service's events (`rt::net`'s connections).
    pub events: CapSlot,
    /// `listen PORT`: the stack, for listening on that port, with the
    /// program's capability to itself for `#accepted`.
    pub listen: Option<crate::net::Listener>,
}

impl Caps {
    #[allow(clippy::new_without_default)]
    pub const fn new() -> Caps {
        Caps { gui: Gui::new(), workers: Workers::new(), data: NO_CAP, dirs: [NO_CAP; protocols::manifest::MAX_DIRS], services: [(0, NO_CAP); protocols::manifest::MAX_SERVICES], events: NO_CAP, listen: None }
    }

    /// Keep the capabilities of any `Setup` message; false if `d` is
    /// none.
    pub fn take(&mut self, d: &Delivery) -> bool {
        // A service's events (`rt::net`'s `#data` looks like `#data` here).
        if d.badge == SERVICE_EVENTS || d.badge == protocols::program::LISTEN_EVENTS {
            return false;
        }
        if self.gui.take(d) || self.workers.take(d) {
            return true;
        }
        let keep = |c: CapSlot| if c == NO_CAP { NO_CAP } else { crate::keep(c).unwrap_or(NO_CAP) };
        match Setup::decode(d, &[]) {
            Ok(Some(Setup::Data { dir })) => self.data = keep(dir),
            Ok(Some(Setup::Dir { index, dir })) => match self.dirs.get_mut(index as usize) {
                Some(slot) => *slot = keep(dir),
                None => return false,
            },
            Ok(Some(Setup::Service { name, service, events })) => {
                let Some(slot) = self.services.iter_mut().find(|s| s.1 == NO_CAP) else { return false };
                *slot = (name, keep(service));
                if events != NO_CAP {
                    // Every service's is the same: keep one.
                    if self.events == NO_CAP {
                        self.events = keep(events);
                    }
                }
            }
            Ok(Some(Setup::Listen { port, stack, events })) => {
                self.listen = Some(crate::net::Listener { port: port as u16, stack: keep(stack), events: keep(events) });
            }
            _ => return false,
        }
        true
    }

    /// The stack, for listening on the port of the manifest's `listen
    /// PORT`.
    pub fn listener(&self) -> Option<crate::net::Listener> {
        self.listen.filter(|l| l.stack != NO_CAP && l.events != NO_CAP)
    }

    /// Its own read-write directory (manifest `data`).
    pub fn data(&self) -> Option<crate::fs::Fs> {
        (self.data != NO_CAP).then_some(crate::fs::Fs(self.data))
    }

    /// Read-only directory `i` (the manifest's `i`th `dir`).
    pub fn dir(&self, i: usize) -> Option<crate::fs::Fs> {
        self.dirs.get(i).copied().filter(|&c| c != NO_CAP).map(crate::fs::Fs)
    }

    /// The client capability for service `name` (manifest `service
    /// NAME`).
    pub fn service(&self, name: &str) -> Option<CapSlot> {
        let t = crate::abi::tag_of(name);
        self.services.iter().find(|s| s.0 == t && s.1 != NO_CAP).map(|s| s.1)
    }

    /// The AMQP broker (manifest `service("amqp")`): a session of the
    /// running `amqpd`, with the program's capability to itself for the
    /// session's events.
    pub fn amqp(&self) -> Option<crate::amqp::Amqp> {
        crate::amqp::of(self.service("amqp")?, self.events)
    }

    /// The network (manifest `service("net")`): a client of the TCP/IP
    /// stack that may open connections and ping, with the program's
    /// capability to itself for the connections' events.
    pub fn net(&self) -> Option<crate::net::Net> {
        let stack = self.service("net")?;
        (self.events != NO_CAP).then_some(crate::net::Net { stack, events: self.events })
    }
}

/// The bytes of `s` as an array (for [`manifest!`](crate::manifest!)).
#[doc(hidden)]
pub const fn manifest_bytes<const N: usize>(s: &str) -> [u8; N] {
    let b = s.as_bytes();
    let mut out = [0; N];
    let mut i = 0;
    while i < N {
        out[i] = b[i];
        i += 1;
    }
    out
}

/// Declare what the program needs; the root actor grants exactly that
/// before `#start` (see `protocols::manifest`), and [`Caps::take`]
/// collects it. Each need is a word: `workers`, `timer`, `window`,
/// `shells`, `observe`, `data`, `dir("PATH")`, `service("NAME")` (the
/// services are in `protocols::manifest`'s table: `net`) or
/// `listen(PORT)`. A program with
/// no manifest gets its console and nothing else.
///
/// ```ignore
/// rt::manifest!(workers, timer, data, dir("www"), service("net"));
/// ```
#[macro_export]
macro_rules! manifest {
    (@acc [$($acc:expr),*]) => {
        const _: () = {
            const TEXT: &str = concat!($($acc),*);
            #[used]
            #[link_section = ".stage.manifest"]
            static MANIFEST: [u8; TEXT.len()] = $crate::program::manifest_bytes(TEXT);
        };
    };
    (@acc [$($acc:expr),*] dir($p:literal) $(, $($rest:tt)*)?) => {
        $crate::manifest!(@acc [$($acc,)* "dir ", $p, "\n"] $($($rest)*)?);
    };
    (@acc [$($acc:expr),*] listen($p:literal) $(, $($rest:tt)*)?) => {
        $crate::manifest!(@acc [$($acc,)* "listen ", $p, "\n"] $($($rest)*)?);
    };
    (@acc [$($acc:expr),*] provide($n:literal) $(, $($rest:tt)*)?) => {
        $crate::manifest!(@acc [$($acc,)* "provide ", $n, "\n"] $($($rest)*)?);
    };
    (@acc [$($acc:expr),*] service($n:literal) $(, $($rest:tt)*)?) => {
        $crate::manifest!(@acc [$($acc,)* "service ", $n, "\n"] $($($rest)*)?);
    };
    (@acc [$($acc:expr),*] $need:ident $(, $($rest:tt)*)?) => {
        $crate::manifest!(@acc [$($acc,)* $crate::__manifest_word!($need), "\n"] $($($rest)*)?);
    };
    ($($t:tt)*) => {
        $crate::manifest!(@acc [] $($t)*);
    };
}

/// A need's word, checked: an unknown word does not build.
#[doc(hidden)]
#[macro_export]
macro_rules! __manifest_word {
    (workers) => { "workers" };
    (timer) => { "timer" };
    (window) => { "window" };
    (shells) => { "shells" };
    (observe) => { "observe" };
    (data) => { "data" };
}
