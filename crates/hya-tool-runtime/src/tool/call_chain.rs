//! Hops of one hya-bus call tree, shared by the adapters a call passes through.
use hya_domain::domain::bus_mount::{CallChainId, MAX_BUS_HOPS};

/// The next hop repeats a visited layer or exceeds [`MAX_BUS_HOPS`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("bus call chain repeats a layer or is too deep")]
pub struct ChainRefused;

/// One active hop recorded on a [`CallChain`] for per-chain cycle detection.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct CallChainHop {
    /// Physical runtime instance identity of the node (`0` for builtin/static).
    pub instance_id: u64,
    /// Mount point or contract operation entered at this hop.
    pub mount_point: String,
}

/// Per-call-chain cycle detector and hop counter (`MAX_BUS_HOPS = 16`).
///
/// Unlike a host-global physical-instance wait graph, independent call chains
/// (including opposite-direction concurrent calls across sessions) never block
/// one another.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallChain {
    /// Root chain identity.
    pub id: CallChainId,
    /// Visited `(instance_id, mount_point)` frames on this call chain.
    pub hops: Vec<CallChainHop>,
}

impl Default for CallChain {
    fn default() -> Self {
        Self::new()
    }
}

impl CallChain {
    /// Start a new root call chain.
    #[must_use]
    pub fn new() -> Self {
        Self {
            id: CallChainId::new(),
            hops: Vec::new(),
        }
    }

    /// Number of hops currently active on this chain.
    #[must_use]
    pub fn depth(&self) -> usize {
        self.hops.len()
    }

    /// Validate and append a new hop onto this chain.
    ///
    /// Rejects cycles (`(instance_id, mount_point)` already visited when
    /// `instance_id != 0`) and chains exceeding [`MAX_BUS_HOPS`].
    pub fn enter_hop(
        &self,
        instance_id: u64,
        mount_point: impl Into<String>,
    ) -> Result<Self, ChainRefused> {
        if self.hops.len() >= usize::from(MAX_BUS_HOPS) {
            return Err(ChainRefused);
        }
        let mount_point = mount_point.into();
        if instance_id != 0
            && self
                .hops
                .iter()
                .any(|h| h.instance_id == instance_id && h.mount_point == mount_point)
        {
            return Err(ChainRefused);
        }
        let mut next = self.clone();
        next.hops.push(CallChainHop {
            instance_id,
            mount_point,
        });
        Ok(next)
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn independent_chains_allow_opposite_concurrent_calls_while_same_chain_rejects_cycles() {
        // Chain 1: A (instance 1) -> B (instance 2)
        let chain1 = CallChain::new()
            .enter_hop(1, "acme/op")
            .expect("hop 1")
            .enter_hop(2, "acme/op")
            .expect("hop 2");
        // Chain 2 (unrelated session / root call): B (instance 2) -> A (instance 1)
        let chain2 = CallChain::new()
            .enter_hop(2, "acme/op")
            .expect("hop 1")
            .enter_hop(1, "acme/op")
            .expect("hop 2");
        assert_ne!(chain1.id, chain2.id);
        // Same-chain cycle back to instance 1 on acme/op is rejected.
        assert_eq!(chain1.enter_hop(1, "acme/op"), Err(ChainRefused));
        assert_eq!(chain2.enter_hop(2, "acme/op"), Err(ChainRefused));
    }

    #[test]
    fn call_chain_enforces_16_hop_cap() {
        let mut chain = CallChain::new();
        for hop in 1..=u64::from(MAX_BUS_HOPS) {
            chain = chain
                .enter_hop(hop, format!("acme/op{hop}"))
                .expect("within hop limit");
        }
        assert_eq!(chain.depth(), usize::from(MAX_BUS_HOPS));
        assert_eq!(chain.enter_hop(99, "acme/overflow"), Err(ChainRefused));
    }
}
