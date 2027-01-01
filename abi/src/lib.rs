//! Types shared by the Stage kernel and the user-side runtime.
//!
//! Everything here is `no_std`, `repr(C)` where it crosses the user/kernel
//! boundary, and free of hardware dependencies so it can be unit-tested on
//! the host with `cargo test-host`.
#![no_std]

/// A message fits in registers on the fast path: a selector tag, five data
/// words and up to two transferred capabilities. Larger payloads go through
/// a shared buffer referenced by a capability.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Message {
    /// Selector, e.g. `tag!("read")`, `tag!("boot")`.
    pub tag: u64,
    pub data: [u64; 5],
    /// Capabilities transferred with the message.
    pub caps: [CapSlot; 2],
}

impl Message {
    /// A message with only a tag.
    pub const fn new(tag: u64) -> Self {
        Message { tag, data: [0; 5], caps: [NO_CAP; 2] }
    }

    /// A message with a tag and the first `N` data words set.
    pub fn with<const N: usize>(tag: u64, words: [u64; N]) -> Self {
        assert!(N <= 5, "a message carries at most five data words");
        let mut m = Message::new(tag);
        m.data[..N].copy_from_slice(&words);
        m
    }
}

/// Index into the sender's (on send) or receiver's (on delivery) cap table.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CapSlot(pub u32);

/// "No capability" marker for unused cap fields and the reply slot.
pub const NO_CAP: CapSlot = CapSlot(u32::MAX);

/// As the reply slot of `send`: the kernel makes a fresh badged reply
/// capability to the calling actor and returns the badge in `a1`.
pub const REPLY_NEW: CapSlot = CapSlot(u32::MAX - 1);

/// Receive-window slots: capabilities that arrived with the current message.
/// Usable as slot numbers until the handler ends; `keep` moves one into an
/// ordinary slot.
pub const WINDOW_SLOTS: u32 = 3;
pub const fn window(i: u32) -> CapSlot {
    CapSlot(u32::MAX - 16 + i)
}
pub const fn window_index(s: CapSlot) -> Option<u32> {
    if s.0 >= u32::MAX - 16 && s.0 < u32::MAX - 16 + WINDOW_SLOTS {
        Some(s.0 - (u32::MAX - 16))
    } else {
        None
    }
}

/// System call numbers (in bits 0-7 of `a7`; flags in bits 8-15).
///
/// Register map for `send` and `send_done`: `a0` target slot, `a1` reply
/// slot (`NO_CAP`, `REPLY_NEW` or a slot), `a2` tag, `a3`-`a6` and `t0` the
/// five data words, `t1` the two transferred capability slots (low and high
/// 32 bits), `t2`/`t3` an optional buffer pointer and length. Result in
/// `a0` (0 or a negative [`Error`]), second value in `a1`.
pub mod disk;
pub mod snapshot;

pub mod syscall {
    pub const SEND: usize = 0;
    pub const SEND_DONE: usize = 1;
    pub const DONE: usize = 2;
    pub const KEEP: usize = 3;
    pub const MINT: usize = 4;
    pub const DROP: usize = 5;
    pub const DEBUG: usize = 6;

    /// Flag (bits 8-15 of a7): ask for one `#writable` if the send fails with Full.
    pub const WANT_WRITABLE: usize = 1 << 8;
    /// Flag on `done` and `send_done`: end the actor with the handler, as
    /// `#stop` would (direction 12: what a runtime does on `#unreferenced`).
    pub const EXIT: usize = 1 << 9;
}

/// Capability rights.
pub mod rights {
    pub const SEND: u8 = 1 << 0;
    pub const GRANT: u8 = 1 << 1;
    pub const ONCE: u8 = 1 << 2;
    pub const KILL: u8 = 1 << 3;
    pub const ALL: u8 = SEND | GRANT | KILL;

    /// Rights of a domain capability (with `GRANT`, which lets it be passed
    /// on). `SPAWN`: create actors in the domain (spawn `#actor`). `MAP`:
    /// map memory into it (memory `#alloc`, `#load`, `#map_mmio`, `#phys`).
    /// `BANK`: change its budget or end it (spawn `#grant`, `#kill`).
    pub const SPAWN: u8 = 1 << 4;
    pub const MAP: u8 = 1 << 5;
    pub const BANK: u8 = 1 << 6;
    pub const DOMAIN_ALL: u8 = GRANT | SPAWN | MAP | BANK;

    /// Rights of a buffer capability (with `GRANT`, which lets it be
    /// copied): `WRITE` maps it writable. Every holder may read.
    pub const WRITE: u8 = 1 << 7;
}

/// How a message reached its receiver (`Delivery::kind`). Set by the
/// kernel, so a sender cannot pass a request off as a reply.
pub mod kind {
    /// Sent through an actor capability.
    pub const REQUEST: u32 = 0;
    /// Sent through a reply capability: the answer to an ask, or a notice
    /// that answers a registration (`#down`, `#writable`, `#after`).
    pub const REPLY: u32 = 1;
    /// Pending notification bits, as `#notify(bits)`.
    pub const NOTIFY: u32 = 2;
    /// A reply capability broke unused: `#broken(reason)`.
    pub const BROKEN: u32 = 3;
}

/// Why a reply capability broke (`#broken(reason)`), or why an actor went
/// down (`#down(badge, reason)`).
#[repr(u64)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BrokenReason {
    /// The holder dropped it, or did not keep it before `done`.
    Dropped = 1,
    /// The holder was killed, faulted or overran its slice.
    HolderDead = 2,
    DomainDestroyed = 3,
    /// It was still in a mailbox when the receiver died.
    Undeliverable = 4,
}

impl BrokenReason {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Dropped => "Dropped",
            Self::HolderDead => "HolderDead",
            Self::DomainDestroyed => "DomainDestroyed",
            Self::Undeliverable => "Undeliverable",
        }
    }

    pub const fn from_u64(v: u64) -> Option<Self> {
        match v {
            1 => Some(Self::Dropped),
            2 => Some(Self::HolderDead),
            3 => Some(Self::DomainDestroyed),
            4 => Some(Self::Undeliverable),
            _ => None,
        }
    }
}

/// Badges of the capabilities to a caretaker (`rt::caretaker`, design
/// direction 10). Bit 63, so they can never be mistaken for a reply badge,
/// which carries the hart id in bits 56 up.
pub mod caretaker {
    /// The forward capability, for clients (SEND only).
    pub const FORWARD: u64 = 1 << 63 | 0xca7e_f0;
    /// The revoke capability, for the grantor or a supervisor.
    pub const REVOKE: u64 = 1 << 63 | 0xca7e_70;
}

/// Badges of capabilities to the file system actor (direction 13). Root
/// mints client capabilities with `WRITE` for the console shell and the
/// admin profile; everyone else reads only. The file system mints
/// `HANDLE` capabilities for the files being written.
pub mod fs {
    /// May `#create` and `#remove`.
    pub const WRITE: u64 = 1 << 48;
    /// A capability to one new file version: `HANDLE | generation << 8 | slot`.
    pub const HANDLE: u64 = 1 << 63 | 1 << 47;
    /// A read-only view of the root without the private top-level names:
    /// `home`, `tmp` and `accounts` cannot be opened, listed, entered by
    /// `#dir` or read by index through a capability with this bit.
    pub const HIDE_PRIVATE: u64 = 1 << 45;
    /// A capability confined to one directory: `DIR | id << 16`, plus
    /// [`WRITE`] if it may change things there. Paths sent through it are
    /// resolved from that directory and cannot leave it. Without `DIR`, a
    /// file system capability starts at the root.
    pub const DIR: u64 = 1 << 63 | 1 << 46;
    /// Directory ids in a badge: 28 bits from bit 16.
    pub const DIR_ID_MASK: u64 = 0x0fff_ffff;

    /// The badge of a capability confined to directory `id`.
    pub const fn dir(id: u32, write: bool) -> u64 {
        DIR | (id as u64 & DIR_ID_MASK) << 16 | if write { WRITE } else { 0 }
    }

    /// The directory a badge is confined to, if it is.
    pub const fn dir_id(badge: u64) -> Option<u32> {
        if badge & DIR == DIR && badge & HANDLE != HANDLE {
            Some((badge >> 16 & DIR_ID_MASK) as u32)
        } else {
            None
        }
    }

    /// Error codes for what only directories can go wrong with, after the
    /// kernel's (`#error(code)`; wire v1 answers older cases with kernel
    /// codes, which keep their meaning).
    /// A directory on the path does not exist.
    pub const NOT_FOUND: i64 = -32;
    /// A name on the path, or the name a request needs a directory for,
    /// is a file.
    pub const NOT_DIR: i64 = -33;
    /// The name is a directory, and the request needs a file.
    pub const IS_DIR: i64 = -34;
    /// `#remove` of a directory that is not empty.
    pub const NOT_EMPTY: i64 = -35;
    /// `#mkdir` of a name that exists, or `#rename` onto a directory.
    pub const EXISTS: i64 = -36;
    /// `#rename` of a directory into itself or a directory inside it.
    pub const INTO_ITSELF: i64 = -37;
}

/// Badges of the capabilities to a name server (`rt::nameserver`, design
/// direction 11). Bit 63, like every badge `rt` mints.
pub mod names {
    /// For a supervisor: `#register`, `#unregister`, `#lookup`, `#list`.
    pub const REGISTER: u64 = 1 << 63 | 0x4a3e_5e;
    /// For clients: `#lookup` and `#list` only.
    pub const LOOKUP: u64 = 1 << 63 | 0x4a3e_10;
}

/// Bits of the `devices` word in the kernel's `#boot` to the root actor
/// that the GUI design added (bits 0 to 6 are older: disk, network card,
/// session test, entropy device, entropy test, key test, no telnet).
pub mod boot {
    /// A virtio GPU is there (GUI design, step 1).
    pub const GPU: u64 = 1 << 7;
    /// How many virtio input devices there are (0 to 2), at this bit.
    pub const INPUT_SHIFT: u64 = 8;
    /// `demo=gpu`: show a test pattern after boot for the host to check.
    pub const GPU_TEST: u64 = 1 << 10;
    /// `demo=windows`: two client windows on the compositor (step 2).
    pub const WINDOWS_TEST: u64 = 1 << 11;
    /// `demo=input`: keys and clicks from the host reach a window (step 3).
    pub const INPUT_TEST: u64 = 1 << 12;
    /// `demo=term`: the shell in a terminal window (step 4).
    pub const TERM_TEST: u64 = 1 << 13;
    /// `demo=winrevoke`: an app's display revoked (step 5).
    pub const WINREVOKE_TEST: u64 = 1 << 14;
    /// `demo=winrestart`: the compositor restarted under apps (step 5).
    pub const WINRESTART_TEST: u64 = 1 << 15;
    /// `demo=embed`: a plugin's sub-surface in another app (step 5).
    pub const EMBED_TEST: u64 = 1 << 16;
    /// `demo=clock`: the analog clock, started from a terminal (the clock
    /// app).
    pub const CLOCK_TEST: u64 = 1 << 17;
    /// `demo=drawlist`: a list window shows what a surface window shows
    /// (remote windows, step 2).
    pub const DRAWLIST_TEST: u64 = 1 << 19;
    /// `demo=rwindow`: a linked instance's clock in a window here
    /// (remote windows, step 5).
    pub const RWINDOW_TEST: u64 = 1 << 20;
    /// `demo=monitor`: the system monitor, started from a terminal.
    pub const MONITOR_TEST: u64 = 1 << 21;
    /// `demo=ui`: the GUI toolkit's widget gallery, started from a
    /// terminal.
    pub const UI_TEST: u64 = 1 << 24;
    /// `demo=checkpoint`: domain checkpoint/restore.
    pub const CHECKPOINT_TEST: u64 = 1 << 25;
    /// Every GUI test bit.
    pub const GUI_TESTS: u64 = GPU_TEST | WINDOWS_TEST | INPUT_TEST | TERM_TEST | WINREVOKE_TEST | WINRESTART_TEST | EMBED_TEST | CLOCK_TEST | DRAWLIST_TEST | RWINDOW_TEST | MONITOR_TEST | UI_TEST;
    /// A real-time clock is there: its registers follow the input
    /// devices' in the root actor's capability table.
    pub const RTC: u64 = 1 << 18;
    /// The keyboard layout (`keymap=`: 0 US, 1 Norwegian, as
    /// `rt::keymap::Layout`), in 2 bits at this bit.
    pub const KEYMAP_SHIFT: u64 = 22;
    /// The screen size asked for at boot (`screen=WIDTHxHEIGHT`), for the
    /// GPU driver: the width in 12 bits at this bit, the height in the
    /// 12 bits above it; 0 if the boot named none.
    pub const SCREEN_SHIFT: u64 = 32;
    /// The largest width or height `screen=` takes.
    pub const SCREEN_MAX: u64 = 4095;
    /// What the host types into the terminal on a Norwegian layout in
    /// `demo=term keymap=no` (after `echo `), for the root actor to find
    /// echoed in the window: letters, AltGr symbols and dead keys.
    pub const NORWEGIAN_TEXT: &str = "Blåbær på Ærø: @£$€{[]}|§\\<>~^`´¨ é è ü ê ñ µ ¤";
}

/// Why a monitored actor went down (`#down(reason)`, badge of the monitor).
pub mod down {
    /// Stopped with `#stop`, or by the kernel.
    pub const STOPPED: u64 = 1;
    /// Faulted (bad address, illegal instruction, ...).
    pub const FAULTED: u64 = 2;
    /// Its handler ran past the time slice and was ended.
    pub const OVERRUN: u64 = 3;
    /// Its domain was killed by its banker.
    pub const KILLED: u64 = 4;

    /// The reason's name, for messages.
    pub const fn name(reason: u64) -> &'static str {
        match reason {
            STOPPED => "stopped",
            FAULTED => "faulted",
            OVERRUN => "overrun",
            KILLED => "killed",
            _ => "?",
        }
    }
}

/// What a domain's banker hears about (milestone 6).
///
/// `#exhausted(kind, used)` with the domain capability in the receive
/// window: the domain's actors are not scheduled until the banker sends the
/// spawn actor `#grant(amount)` or `#kill` with that capability.
/// `#fault(kind, actor, addr)`: an actor of the domain was ended.
pub mod bank {
    /// `#exhausted` kinds.
    pub const CPU: u64 = 1;
    pub const PAGES: u64 = 2;
    /// Kernel memory: envelopes, payloads, reservations and cap tables
    /// (design review 2, change G).
    pub const KMEM: u64 = 3;
    /// Live capability slots in a domain; set with spawn `#quota(CAPS, n)`
    /// (0 means the hard limit). This is a quota of slots, besides the
    /// kernel-memory charge for growing the table.
    pub const CAPS: u64 = 4;
    /// A new domain's kernel-memory quota in bytes, unless `#domain` names
    /// another (data word 2).
    pub const DEFAULT_KMEM: u64 = 1 << 20;
    /// `#fault` kinds.
    pub const FAULT: u64 = 1;
    pub const OVERRUN: u64 = 2;
    /// The time slice of one handler, unless the `slice=` boot argument or
    /// `#domain` (data word 3) names another. An overrun's `#fault` carries
    /// how long the handler ran, in microseconds, as its third word.
    pub const SLICE_MS: u64 = 20;
    /// The range a slice is clamped to.
    pub const SLICE_MIN_MS: u64 = 1;
    pub const SLICE_MAX_MS: u64 = 1000;
}

/// Scheduling classes set with spawn `#context`.
pub mod sched {
    /// Normal round-robin work (the default).
    pub const NORMAL: u64 = 0;
    /// Wake-to-run priority: its actors are picked before normal ones.
    pub const LATENCY: u64 = 1;
    /// Background work: at most 4 messages per pick instead of 16.
    pub const BATCH: u64 = 2;
    /// Idle work: one message per pick.
    pub const IDLE: u64 = 3;
}

/// The spawn actor.
pub mod spawn {
    /// The badge on a spawn capability that may only start actors in a
    /// domain the holder has SPAWN on, and `#stop` and `#monitor` them
    /// (any badge does that; this one names it). The root actor gives it
    /// to the programs it runs, so that they cannot make domains.
    pub const ACTORS: u64 = 1 << 63 | 0xac7;
}

/// Page rights for the memory actor's `#alloc` (data word 2).
pub mod prot {
    pub const R: u64 = 1;
    pub const W: u64 = 2;
    pub const X: u64 = 4;
}

/// Largest payload copied with a message (`t2` pointer, `t3` length).
pub const PAYLOAD_MAX: usize = 2048;
/// Where the payload starts in the receive page.
pub const PAYLOAD_OFFSET: usize = 128;

/// What a handler finds in its receive page when it starts (pointer in `a1`).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct Delivery {
    pub tag: u64,
    pub data: [u64; 5],
    /// Badge of the capability the sender used.
    pub badge: u64,
    /// Receive-window slots of the transferred capabilities, or `NO_CAP`.
    pub caps: [CapSlot; 2],
    /// Receive-window slot of the reply capability, or `NO_CAP`.
    pub reply: CapSlot,
    /// Length of the copied payload at `PAYLOAD_OFFSET` in the receive page (0 if none).
    pub buf_len: u32,
    /// How the message arrived (a `kind` constant), set by the kernel.
    pub kind: u32,
    /// For a buffer capability in `caps[i]`: its address and its length
    /// in pages (both 0 for any other capability).
    pub cap_addr: [u64; 2],
    pub cap_pages: [u32; 2],
}

impl Delivery {
    /// True if this is the answer (or the `#broken` notice) for the ask
    /// whose reply badge is `badge`. Only the kernel marks a delivery as a
    /// reply, so a badge minted by a client cannot pass for one.
    pub fn is_reply(&self, badge: u64) -> bool {
        (self.kind == kind::REPLY || self.kind == kind::BROKEN) && self.badge == badge
    }

    /// True for a request sent through an actor capability.
    pub fn is_request(&self) -> bool {
        self.kind == kind::REQUEST
    }

    /// The payload copied with the message.
    ///
    /// # Safety
    /// `self` must be the delivery in a receive page, as passed to a handler.
    pub unsafe fn payload(&self) -> &[u8] {
        let p = (self as *const Delivery as *const u8).add(PAYLOAD_OFFSET);
        core::slice::from_raw_parts(p, self.buf_len as usize)
    }
}

/// Fixed user-space addresses every domain has.
pub mod layout {
    /// Where the root actor's flat image is loaded.
    pub const IMAGE_BASE: usize = 0x1_0000;
    /// Per-hart receive pages: `RECV_BASE + hart * 4 KiB`.
    pub const RECV_BASE: usize = 0x3F_0000_0000;
    /// Per-hart handler stacks: `STACK_BASE + hart * STACK_STRIDE`, growing
    /// down from the top of each; an unmapped guard page sits below each.
    pub const STACK_BASE: usize = 0x3E_0000_0000;
    pub const STACK_SIZE: usize = 16 * 1024;
    pub const STACK_STRIDE: usize = 64 * 1024;
    /// The most a domain may grow its stacks to with the memory actor's
    /// `#stack`, which leaves a guard of at least 16 KiB below each.
    pub const STACK_MAX: usize = 48 * 1024;
    /// The initial archive, mapped read-only into the root domain.
    pub const ARCHIVE_BASE: usize = 0x20_0000_0000;
    /// One page of secrets in the root domain (SSH design, step 5): the
    /// host key's 32-byte seed. The root actor passes it on and wipes it.
    pub const SECRETS_BASE: usize = 0x28_0000_0000;
    /// In the secrets page: the 32-byte seed of the instance's link host
    /// key (`linkkey=HEX` at boot), all zero if none was given.
    pub const SECRETS_LINK_KEY: usize = 32;
    /// In the secrets page: the instance's name for links (`name=` at
    /// boot), up to `NAME_MAX` bytes, zero-padded; zero if none was given.
    pub const SECRETS_NAME: usize = 64;
    pub const NAME_MAX: usize = 16;
    /// Buffers (memory `#alloc_buf`): each has one address here, the same
    /// in every domain it is mapped into.
    pub const BUF_BASE: usize = 0x30_0000_0000;
    pub const BUF_SIZE: usize = 0x8_0000_0000;
    /// The largest buffer capability, in pages (8 MiB: a 1280 × 1024
    /// framebuffer of 32-bit pixels needs 1,280).
    pub const BUF_MAX_PAGES: usize = 2048;
}

/// The initial archive of programs: a header, `count` entries, then the
/// files. Offsets are from the start of the archive.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct ArchiveHeader {
    pub magic: u64,
    pub count: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct ArchiveEntry {
    /// NUL-padded file name.
    pub name: [u8; 16],
    pub offset: u64,
    pub len: u64,
}

pub const ARCHIVE_MAGIC: u64 = u64::from_le_bytes(*b"STAGEARC");

/// Header at the start of a flat actor image (the root actor's).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct ImageHeader {
    pub magic: u64,
    /// Handler entry points, by role (0 = unused).
    pub entries: [u64; 32],
    /// State pointers for those actors.
    pub states: [u64; 32],
    /// End of the image's memory (bss included), as an address.
    pub end: u64,
}

pub const IMAGE_MAGIC: u64 = u64::from_le_bytes(*b"STAGEIMG");

/// Errors returned by system calls and by in-kernel sends.
/// Values are what user code sees in `a0` (negative).
#[repr(i64)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// Empty slot or missing rights.
    BadCap = -1,
    /// The target actor was destroyed (stale generation).
    Dead = -2,
    /// Receiver mailbox or sender budget exhausted.
    Full = -3,
    /// Message pointer outside the caller's domain.
    BadAddr = -4,
}

impl Error {
    pub const fn code(self) -> i64 {
        self as i64
    }

    pub const fn from_code(code: i64) -> Option<Error> {
        match code {
            -1 => Some(Error::BadCap),
            -2 => Some(Error::Dead),
            -3 => Some(Error::Full),
            -4 => Some(Error::BadAddr),
            _ => None,
        }
    }
}

/// 64-bit FNV-1a hash of a selector name, usable in `const` context.
pub const fn tag_of(name: &str) -> u64 {
    let bytes = name.as_bytes();
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut i = 0;
    while i < bytes.len() {
        hash ^= bytes[i] as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        i += 1;
    }
    hash
}

/// `tag!("read")` turns a selector name into a message tag at compile time.
#[macro_export]
macro_rules! tag {
    ($name:literal) => {{
        const T: u64 = $crate::tag_of($name);
        T
    }};
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tags_are_stable_and_distinct() {
        assert_eq!(tag!("boot"), tag_of("boot"));
        assert_ne!(tag!("read"), tag!("write"));
        // FNV-1a reference value for the empty string.
        assert_eq!(tag_of(""), 0xcbf2_9ce4_8422_2325);
    }

    #[test]
    fn message_with_sets_leading_words() {
        let m = Message::with(tag!("ok"), [7, 8]);
        assert_eq!(m.data, [7, 8, 0, 0, 0]);
        assert_eq!(m.caps, [NO_CAP; 2]);
    }

    #[test]
    fn error_codes_round_trip() {
        for e in [Error::BadCap, Error::Dead, Error::Full, Error::BadAddr] {
            assert_eq!(Error::from_code(e.code()), Some(e));
        }
        assert_eq!(Error::from_code(0), None);
    }

    #[test]
    fn window_slots() {
        for i in 0..WINDOW_SLOTS {
            assert_eq!(window_index(window(i)), Some(i));
        }
        assert_eq!(window_index(NO_CAP), None);
        assert_eq!(window_index(REPLY_NEW), None);
        assert_eq!(window_index(CapSlot(5)), None);
        assert_ne!(window(0), REPLY_NEW);
    }

    #[test]
    fn message_layout_is_register_friendly() {
        // tag + 5 data words + 2 x u32 caps = 56 bytes.
        assert_eq!(core::mem::size_of::<Message>(), 56);
    }

    #[test]
    fn delivery_fits_before_payload() {
        assert!(core::mem::size_of::<Delivery>() <= PAYLOAD_OFFSET);
        assert!(PAYLOAD_OFFSET + PAYLOAD_MAX <= 4096);
        assert_eq!(core::mem::size_of::<ArchiveEntry>(), 32);
    }
}
