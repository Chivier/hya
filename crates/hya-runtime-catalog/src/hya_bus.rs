//! Session-bound, single-provider capabilities. A match describes a contract,
//! never a transferable reference to the selected implementation.
use std::sync::Arc;

use futures::future::BoxFuture;
use hya_domain::domain::SessionId;
pub use hya_domain::domain::bus_mount::{CallChainId, MAX_BUS_HOPS};
use tokio_util::sync::CancellationToken;

pub const MAX_OFFERS: usize = 64;
pub const MAX_ACCEPT: usize = 8;
pub const MAX_MATCHES: usize = 32;
/// Per-direction resource budget, independent of native control frame size.
pub const MAX_PAYLOAD: usize = 16 * 1024 * 1024;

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
    /// `instance_id != 0`) and chains exceeding [`MAX_BUS_HOPS`] with
    /// [`Error::Unavailable`].
    pub fn enter_hop(
        &self,
        instance_id: u64,
        mount_point: impl Into<String>,
    ) -> Result<Self, Error> {
        if self.hops.len() >= usize::from(MAX_BUS_HOPS) {
            return Err(Error::Unavailable);
        }
        let mount_point = mount_point.into();
        if instance_id != 0
            && self
                .hops
                .iter()
                .any(|h| h.instance_id == instance_id && h.mount_point == mount_point)
        {
            return Err(Error::Unavailable);
        }
        let mut next = self.clone();
        next.hops.push(CallChainHop {
            instance_id,
            mount_point,
        });
        Ok(next)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("invalid capability request")]
    Invalid,
    #[error("capability limit exceeded")]
    Limit,
    #[error("capability not found")]
    Missing,
    #[error("incompatible capability contract")]
    Incompatible,
    #[error("ambiguous capability provider")]
    Ambiguous,
    #[error("unresolved mount conflict")]
    Conflict,
    #[error("capability access denied")]
    Denied,
    #[error("capability unavailable")]
    Unavailable,
    #[error("capability call cancelled")]
    Cancelled,
    #[error("capability call deadline exceeded")]
    Deadline,
    #[error("invalid capability reply")]
    BadReply,
}

/// A complete, exact business contract. Transport revisions are independent.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Spec {
    pub namespace: String,
    pub operation: String,
    pub major: u32,
    pub revision: u32,
    pub schema_sha256: [u8; 32],
}

impl Spec {
    pub fn validate(&self) -> Result<(), Error> {
        let name = |s: &str| {
            s.len() <= 64
                && s.split('/').all(|p| !matches!(p, "" | "." | ".."))
                && s.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-_./".contains(&b))
        };
        if self.major == 0
            || self.revision == 0
            || !name(&self.namespace)
            || !name(&self.operation)
            // Reserve the host's namespace roots, not similarly named bundles.
            || matches!(self.namespace.split('/').next(), Some("hya" | "host"))
        {
            return Err(Error::Invalid);
        }
        Ok(())
    }
}

#[derive(Clone)]
pub struct CallContext {
    pub session: SessionId,
    pub cancel: CancellationToken,
    pub deadline_mono_ns: u64,
    pub caller: String,
    /// Host-local identity of the calling instance for call-chain cycle detection.
    pub caller_instance: u64,
    /// Active call chain carrying visited `(instance_id, mount_point)` hops and hop count.
    pub call_chain: CallChain,
    /// Current cursor inside an `ExclusiveStack` for `bus::invoke_next`.
    pub stack_cursor: usize,
    /// Logical mount point being invoked, when dispatched via mount-point addressing.
    pub mount_point: Option<String>,
}

impl CallContext {
    /// Construct a root call context with a fresh [`CallChain`].
    #[must_use]
    pub fn new(
        session: SessionId,
        caller: impl Into<String>,
        caller_instance: u64,
        deadline_mono_ns: u64,
        cancel: CancellationToken,
    ) -> Self {
        Self {
            session,
            cancel,
            deadline_mono_ns,
            caller: caller.into(),
            caller_instance,
            call_chain: CallChain::new(),
            stack_cursor: 0,
            mount_point: None,
        }
    }
}

/// An adapter owns activation, authorization at the dispatch boundary and
/// validation of the provider response. It must not rebind by logical name.
pub trait Endpoint: Send + Sync {
    fn execute<'a>(
        &'a self,
        ctx: CallContext,
        spec: &'a Spec,
        payload: Vec<u8>,
    ) -> BoxFuture<'a, Result<Vec<u8>, Error>>;
}

#[derive(Clone)]
pub struct Offer {
    pub spec: Spec,
    pub endpoint: Arc<dyn Endpoint>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Match {
    pub provider: String,
    pub spec: Spec,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Discovery {
    pub matches: Vec<Match>,
    /// No selection when more than one endpoint offers the best revision.
    pub selected_index: Option<usize>,
}
