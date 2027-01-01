//! The domain services, version 1: the spawn and memory actors (milestone
//! 5c), which the kernel implements and user code reaches through
//! capabilities. The kernel decodes these in `kernel/src/services.rs`; the
//! tables here are the same layouts, for clients.
//!
//! Their `#error(code)` answers are kernel errors with their kernel
//! meaning (`BadCap`: a missing capability or right; `Full`: out of
//! memory or budget; `BadAddr`: a bad address), so clients get
//! [`abi::Error`].

pub use crate::{Code, DecodeError, Outbound};

crate::messages! {
    /// Requests to the spawn actor.
    pub request enum SpawnRequest {
        /// A new domain. Budgets of 0 mean unlimited (CPU, pages), the
        /// default (kernel memory, slice) or no home hart (`home` is the
        /// hart + 1). `banker` hears `#exhausted`; destroying `parent`
        /// (with SPAWN) destroys the new domain too.
        Domain("domain") { word cpu_ms @ 0, word pages @ 1, word kmem @ 2, word slice_ms @ 3, word home @ 4, cap banker @ 0, cap parent @ 1 },
        /// A new actor in `domain` (needs SPAWN), with a mailbox bound
        /// (0 for the default).
        Actor("actor") { word entry @ 0, word state @ 1, word bound @ 2, cap domain @ 0 },
        /// More CPU time for a domain (needs BANK).
        Grant("grant") { word ms @ 0, cap domain @ 0 },
        /// Explicitly suspend a domain between handlers (needs BANK).
        Suspend("suspend") { cap domain @ 0 },
        /// Clear an explicit suspension (needs BANK).
        Resume("resume") { cap domain @ 0 },
        /// Set the scheduling class (`abi::sched`) and optionally the
        /// handler slice in milliseconds (needs BANK).
        Context("context") { word class @ 0, word slice_ms @ 1, cap domain @ 0 },
        /// Suspend and wait until no actor of the domain is running.
        Quiesce("quiesce") { cap domain @ 0 },
        /// Destroy a domain (needs BANK).
        Kill("kill") { cap domain @ 0 },
        /// Record what the program in `domain` was granted
        /// (`abi::snapshot::grant` bits), for the system monitor (needs
        /// BANK, so a program cannot change its own).
        Granted("granted") { word grants @ 0, cap domain @ 0 },
        /// Set a domain quota (needs BANK): `kind` is an `abi::bank`
        /// resource (`CAPS`), `amount` its limit (0 restores the hard
        /// limit). Answers `#ok` or `#error(BadCap)`.
        Quota("quota") { word kind @ 0, word amount @ 1, cap domain @ 0 },
        /// Stop an actor (needs KILL).
        Stop("stop") { cap actor @ 0 },
        /// Answer with `#down(reason)` when the actor dies.
        Monitor("monitor") { cap actor @ 0 },
    }
}

crate::messages! {
    /// Answers from the spawn actor.
    pub reply enum SpawnReply {
        Domain("domain") { cap domain @ 0 },
        Actor("actor") { cap actor @ 0 },
        Ok("ok") {},
        /// To `Monitor`: the actor died (`abi::down` reason).
        Down("down") { word reason @ 0 },
        Error("error") { code code @ 0 },
    }
}

crate::messages! {
    /// Naming a domain for the system monitor (a spawn actor request with
    /// a payload, kept apart from [`SpawnRequest`], which has none).
    pub request enum NameRequest<'a> {
        /// Call `domain` (needs MAP) `name`, cut to
        /// `abi::snapshot::NAME` bytes. Answers `#ok`.
        Name("name") { cap domain @ 0, payload name },
    }
}

crate::messages! {
    /// Requests to the memory actor. Those that name a domain need MAP.
    pub request enum MemoryRequest<'a> {
        /// Map `pages` zeroed pages at `va` with `prot` (`abi::prot`).
        Alloc("alloc") { word va @ 0, word pages @ 1, word prot @ 2, cap domain @ 0 },
        /// Copy the payload to `va` (the ELF loader's way in).
        Load("load") { word va @ 0, cap domain @ 0, payload data },
        /// Map the registers of `mmio` at `va`; the capability comes back.
        MapMmio("map_mmio") { word va @ 0, cap domain @ 0, cap mmio @ 1 },
        /// The physical address behind `va` (needs a DMA capability).
        Phys("phys") { word va @ 0, cap domain @ 0, cap dma @ 1 },
        /// Grow every hart's handler stack to `kib` KiB.
        Stack("stack") { word kib @ 0, cap domain @ 0 },
        /// A buffer of `pages` pages (design review 2, change K).
        AllocBuf("alloc_buf") { word pages @ 0, cap domain @ 0 },
        /// A second capability to `buf`'s frames, with at most `rights`.
        Share("share") { word rights @ 0, cap buf @ 0 },
        /// Drop a buffer capability.
        Free("free") { cap buf @ 0 },
        /// Buffer pages owned (charged to) and mapped into `domain`.
        BufStats("bufstats") { cap domain @ 0 },
        /// The first mapped user page above `after`, or `#empty`.
        Pages("pages") { word after @ 0, cap domain @ 0 },
        /// Up to 2 KiB of `domain`'s memory at `va`; answered `#data`.
        Read("read") { word va @ 0, word len @ 1, cap domain @ 0 },
        /// Answers once everything sent before is done.
        Sync("sync") {},
        Stats("stats") {},
        Counts("counts") {},
    }
}

crate::messages! {
    /// Answers from the memory actor.
    pub reply enum MemoryReply {
        /// `cap` is the MMIO capability for `MapMmio`, else none.
        Ok("ok") { cap cap @ 0 },
        Phys("phys") { word pa @ 0 },
        /// `AllocBuf`: the buffer at `va`. `Share`: the buffer back and the
        /// copy (`copy`).
        Buf("buf") { word va @ 0, word pages @ 1, cap buf @ 0, cap copy @ 1 },
        /// Buffer pages owned and currently mapped in a domain.
        BufStats("bufstats") { word owned @ 0, word mapped @ 1 },
        /// Next mapped user page and its low PTE flags.
        Page("page") { word va @ 0, word flags @ 1 },
        /// No more mapped pages.
        Empty("empty") {},
        /// `#read` succeeded; payload holds the bytes.
        Data("data") {},
        /// Kernel heap bytes in use, frames in use, frames, live buffers,
        /// bytes of pooled envelope nodes.
        Stats("stats") { word heap @ 0, word frames_used @ 1, word frames @ 2, word buffers @ 3, word pooled @ 4 },
        Counts("counts") { word actors @ 0, word domains @ 1 },
        Error("error") { code code @ 0 },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::delivery;
    use abi::{kind, tag, CapSlot, NO_CAP};

    /// The layouts `kernel/src/services.rs` decodes.
    #[test]
    fn requests_keep_the_kernel_layouts() {
        let w = SpawnRequest::Domain { cpu_ms: 1, pages: 2, kmem: 3, slice_ms: 4, home: 5, banker: NO_CAP, parent: CapSlot(9) }.encode();
        assert_eq!((w.message.tag, w.message.data, w.message.caps), (tag!("domain"), [1, 2, 3, 4, 5], [NO_CAP, CapSlot(9)]));
        let w = SpawnRequest::Actor { entry: 0x1000, state: 7, bound: 0, domain: CapSlot(4) }.encode();
        assert_eq!((w.message.tag, &w.message.data[..3], w.message.caps[0]), (tag!("actor"), &[0x1000, 7, 0][..], CapSlot(4)));
        let w = MemoryRequest::MapMmio { va: 0x4000, domain: CapSlot(4), mmio: CapSlot(10) }.encode();
        assert_eq!((w.message.tag, w.message.data[0], w.message.caps), (tag!("map_mmio"), 0x4000, [CapSlot(4), CapSlot(10)]));
        let w = MemoryRequest::Load { va: 0x2000, domain: CapSlot(4), data: b"elf" }.encode();
        assert_eq!((w.message.tag, w.message.data[0], w.payload), (tag!("load"), 0x2000, &b"elf"[..]));
        assert_eq!(MemoryRequest::Sync.encode().message.tag, tag!("sync"));
        let w = SpawnRequest::Granted { grants: 0x8000_0021, domain: CapSlot(4) }.encode();
        assert_eq!((w.message.tag, w.message.data[0], w.message.caps[0]), (tag!("granted"), 0x8000_0021, CapSlot(4)));
        let w = SpawnRequest::Quota { kind: abi::bank::CAPS, amount: 24, domain: CapSlot(4) }.encode();
        assert_eq!((w.message.tag, w.message.data, w.message.caps[0]), (tag!("quota"), [abi::bank::CAPS, 24, 0, 0, 0], CapSlot(4)));
        let w = SpawnRequest::Suspend { domain: CapSlot(4) }.encode();
        assert_eq!((w.message.tag, w.message.caps[0]), (tag!("suspend"), CapSlot(4)));
        let w = SpawnRequest::Resume { domain: CapSlot(4) }.encode();
        assert_eq!((w.message.tag, w.message.caps[0]), (tag!("resume"), CapSlot(4)));
        let w = SpawnRequest::Context { class: abi::sched::LATENCY, slice_ms: 5, domain: CapSlot(4) }.encode();
        assert_eq!((w.message.tag, w.message.data[0], w.message.data[1], w.message.caps[0]), (tag!("context"), abi::sched::LATENCY, 5, CapSlot(4)));
        let w = MemoryRequest::BufStats { domain: CapSlot(5) }.encode();
        assert_eq!((w.message.tag, w.message.caps[0]), (tag!("bufstats"), CapSlot(5)));
        let w = MemoryRequest::Pages { after: 0x1000, domain: CapSlot(5) }.encode();
        assert_eq!((w.message.tag, w.message.data[0], w.message.caps[0]), (tag!("pages"), 0x1000, CapSlot(5)));
        let w = MemoryRequest::Read { va: 0x2000, len: 2048, domain: CapSlot(5) }.encode();
        assert_eq!((w.message.tag, w.message.data[0], w.message.data[1], w.message.caps[0]), (tag!("read"), 0x2000, 2048, CapSlot(5)));
        let w = NameRequest::Name { domain: CapSlot(4), name: b"clock" }.encode();
        assert_eq!((w.message.tag, w.message.caps[0], w.payload), (tag!("name"), CapSlot(4), &b"clock"[..]));
    }

    #[test]
    fn replies_decode_with_their_capabilities() {
        let mut page = delivery(tag!("buf"), kind::REPLY, [0x5000, 4, 0, 0, 0], &[]);
        page.delivery_mut().caps = [CapSlot(20), CapSlot(21)];
        assert_eq!(MemoryReply::decode(page.delivery(), &[]), Ok(MemoryReply::Buf { va: 0x5000, pages: 4, buf: CapSlot(20), copy: CapSlot(21) }));
        let page = delivery(tag!("down"), kind::REPLY, [abi::down::OVERRUN, 0, 0, 0, 0], &[]);
        assert_eq!(SpawnReply::decode(page.delivery(), &[]), Ok(SpawnReply::Down { reason: abi::down::OVERRUN }));
        let page = delivery(tag!("error"), kind::REPLY, [abi::Error::Full.code() as u64, 0, 0, 0, 0], &[]);
        assert_eq!(SpawnReply::decode(page.delivery(), &[]), Ok(SpawnReply::Error { code: Code::Full }));
        let page = delivery(tag!("bufstats"), kind::REPLY, [9, 18, 0, 0, 0], &[]);
        assert_eq!(MemoryReply::decode(page.delivery(), &[]), Ok(MemoryReply::BufStats { owned: 9, mapped: 18 }));
        let page = delivery(tag!("kill"), kind::REQUEST, [0; 5], &[]);
        assert_eq!(SpawnRequest::decode(page.delivery(), &[]), Ok(Some(SpawnRequest::Kill { domain: NO_CAP })));
    }
}
