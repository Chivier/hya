//! Access decisions for a single host.
//! Per-call-chain cycle detection (`CallChainId` + 16-hop cap) runs in
//! `hya-engine`, so unrelated sessions never block one another.
mod policy;

#[allow(unused_imports)]
pub(in crate::app) use policy::{Dispatch, Policy, RouteDecision};

pub(in crate::app) struct Access {
    pub(in crate::app) policy: Policy,
}

impl Access {
    pub(super) fn new(policy: Policy) -> Self {
        Self { policy }
    }
}
