//! Access decisions and dependency tracking belong to a single host.
//! A policy reload preserves the wait graph of calls already in flight.
mod policy;
mod waits;

pub(in crate::app) use policy::Policy;
use waits::Waits;

pub(in crate::app) struct Access {
    pub(in crate::app) policy: Policy,
    pub(in crate::app) waits: Waits,
}

impl Access {
    pub(super) fn new(policy: Policy) -> Self {
        Self {
            policy,
            waits: Waits::default(),
        }
    }
}
