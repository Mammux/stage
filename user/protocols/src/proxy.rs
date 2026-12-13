//! Meta-level proxies (design review change F, `rt::proxy`), version 1:
//! what the proxies themselves send. Everything else passes through them
//! unchanged.

pub use crate::{Code, DecodeError, Outbound};

crate::messages! {
    /// From a `Monitor` proxy to its observer, one per message it passes.
    pub request enum Notice {
        Observed("observed") { word badge @ 0, word tag @ 1, word data0 @ 2, word data1 @ 3 },
    }
}

crate::messages! {
    /// To a client whose message a proxy did not pass on: an `Intention`
    /// proxy's precondition failed, or a `Scheduler` could not send or
    /// hold it.
    pub reply enum Refusal {
        Violation("violation") { word tag @ 0, word data0 @ 1 },
        Error("error") { code code @ 0 },
    }
}
