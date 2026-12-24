//! Session-bound, single-provider capabilities. A match describes a contract,
//! never a transferable reference to the selected implementation.
use std::sync::Arc;

use crate::bundle_apis::SourceApis;
use futures::future::BoxFuture;
use hya_domain::domain::{Event, SessionId};
use hya_tool_runtime::tool::call_chain::{CallChain, ChainRefused};
use tokio_util::sync::CancellationToken;

pub const MAX_OFFERS: usize = 64;
pub const MAX_ACCEPT: usize = 8;
pub const MAX_MATCHES: usize = 32;
/// Per-direction resource budget, independent of native control frame size.
pub const MAX_PAYLOAD: usize = 16 * 1024 * 1024;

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
    #[error("the provider does not accept streams on this mount")]
    Unsupported,
    #[error("the provider refused the stream")]
    Refused,
    /// The provider's own status, which the caller sees unchanged.
    #[error("the capability provider failed with status {0}")]
    Provider(u32),
    #[error("a pure capability provider cannot offer prepared events")]
    PureEvents,
}

impl From<ChainRefused> for Error {
    fn from(_: ChainRefused) -> Self {
        Self::Unavailable
    }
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
    /// Position of the called layer in the stack at `mount_point`.
    pub stack_cursor: usize,
    /// Mount point whose layer is called. `None` for a provider that is
    /// callable by contract but has no layer in the stack.
    pub mount_point: Option<String>,
    /// Why this caller may reach the layer.
    pub access: Access,
}

/// How a call was addressed. Each way needs a different authorization.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    /// By exact contract, chosen among all visible providers.
    Contract,
    /// By mount point.
    Point,
    /// From the layer directly above, which the caller owns.
    Next,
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
            access: Access::Contract,
        }
    }
}

/// What a provider answered.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Reply {
    pub payload: Vec<u8>,
    /// Extension events that the provider offers its caller to commit. A caller
    /// that cannot take them must refuse the reply.
    pub events: Vec<Event>,
}

impl From<Vec<u8>> for Reply {
    fn from(payload: Vec<u8>) -> Self {
        Self {
            payload,
            events: Vec::new(),
        }
    }
}

/// An adapter owns activation, authorization at the dispatch boundary and
/// validation of the provider response. It must not rebind by logical name.
/// A system mount is called without a contract.
pub trait Endpoint: Send + Sync {
    fn execute<'a>(
        &'a self,
        ctx: CallContext,
        spec: Option<&'a Spec>,
        payload: Vec<u8>,
    ) -> BoxFuture<'a, Result<Reply, Error>>;
}

#[derive(Clone)]
pub struct Offer {
    pub spec: Spec,
    pub endpoint: Arc<dyn Endpoint>,
}

/// Handler of one system mount point (`hya.<kind>/<target>`).
#[derive(Clone)]
pub struct MountHandler {
    pub point: String,
    pub endpoint: Arc<dyn Endpoint>,
}

/// How a caller names the target of a stream.
#[derive(Clone, Copy, Debug)]
pub enum StreamTarget<'a> {
    Contract(&'a Spec),
    Point(&'a str),
}

/// Per-direction limits of a stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamLimits {
    pub delivery_class: u32,
    pub session_bytes: u64,
    pub total_bytes: u64,
    pub session_records: usize,
    pub total_records: usize,
}

#[derive(Clone, Debug)]
pub struct StreamRequest {
    pub stream_id: u64,
    pub limits: StreamLimits,
    pub metadata: Vec<u8>,
}

/// The provider's side of an accepted stream. Its type belongs to the
/// adapters, which join it to the caller's side. Dropping it ends the stream.
pub type StreamPeer = Box<dyn std::any::Any + Send>;

/// Opens streams on one mount of one provider instance. Like [`Endpoint`], it
/// owns activation and authorization at the dispatch boundary. It returns only
/// after the provider has accepted.
pub trait StreamEndpoint: Send + Sync {
    fn open_stream<'a>(
        &'a self,
        ctx: CallContext,
        spec: Option<&'a Spec>,
        request: StreamRequest,
    ) -> BoxFuture<'a, Result<StreamPeer, Error>>;
}

/// Stream support of one mount point, at one contract revision if it has any.
#[derive(Clone)]
pub struct StreamHandler {
    pub point: String,
    pub spec: Option<Spec>,
    pub endpoint: Arc<dyn StreamEndpoint>,
}

/// Outcome of calling one layer of an exclusive stack.
#[derive(Debug, Clone, PartialEq)]
pub enum LayerReply {
    Served {
        provider: String,
        /// The contract served, or `None` for a system mount.
        spec: Option<Spec>,
        reply: Reply,
    },
    /// The layer was selected but exports no capability handler for the
    /// point. Nothing ran.
    Unhandled {
        provider: String,
        instance: u64,
        cursor: usize,
        /// The bundle API of the selected generation, which can still serve a
        /// `hya.api/*` point.
        apis: Option<SourceApis>,
        payload: Vec<u8>,
    },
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
