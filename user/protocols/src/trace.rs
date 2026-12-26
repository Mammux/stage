//! The kernel's trace service (milestone 8, and the system monitor).
//!
//! `#start`, `#stop` and `#dump` need the unbadged capability the root
//! actor holds (the admin shell gets a copy). `#snapshot` is open to any
//! capability: the root actor gives the monitor app a badged one, so it
//! can watch the system but not stop, dump or clear the trace. The
//! snapshot's payload layout is `abi::snapshot`'s.

crate::messages! {
    /// Requests to the trace service.
    pub request enum TraceRequest {
        /// Empty the rings and record.
        Start("start") {},
        Stop("stop") {},
        /// Print the rings over the UART and empty them.
        Dump("dump") {},
        /// Add (`add` 1) or remove (`add` 0) an actor (`(domain << 32) |
        /// actor index`, as in a dump) from the trace filter; actor 0
        /// clears the filter. Answers `#ok(count)` with the filter size.
        Filter("filter") { word actor @ 0, word add @ 1 },
        /// Harts, domains from number `first` on, and (when `first` is 0)
        /// the flows between domains since the last snapshot. `record` (1)
        /// turns recording on if it is off; it never turns it off.
        Snapshot("snapshot") { word first @ 0, word record @ 1 },
    }
}

crate::messages! {
    /// Answers from the trace service.
    pub reply enum TraceReply {
        /// `#dump`: the events printed; `#filter`: the filter size (0
        /// for `#start` and `#stop`).
        Ok("ok") { word events @ 0 },
        /// `#snapshot`: an `abi::snapshot` payload.
        Snapshot("snapshot") {},
        /// A control request through a badged capability.
        Error("error") { code code @ 0 },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use abi::tag;

    /// The layouts `kernel/src/trace.rs` decodes.
    #[test]
    fn requests_keep_the_kernel_layouts() {
        let w = TraceRequest::Snapshot { first: 26, record: 1 }.encode();
        assert_eq!((w.message.tag, &w.message.data[..2]), (tag!("snapshot"), &[26, 1][..]));
        let w = TraceRequest::Filter { actor: (3 << 32) | 7, add: 1 }.encode();
        assert_eq!((w.message.tag, &w.message.data[..2]), (tag!("filter"), &[(3 << 32) | 7, 1][..]));
        assert_eq!(TraceRequest::Dump.encode().message.tag, tag!("dump"));
    }
}
