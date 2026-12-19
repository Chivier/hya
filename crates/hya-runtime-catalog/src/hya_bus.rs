//! Session-bound, single-provider capabilities. A match describes a contract,
//! never a transferable reference to the selected implementation.
use std::sync::Arc;

use futures::future::BoxFuture;
use hya_domain::domain::SessionId;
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
    /// Host-local identity of the calling instance for wait-cycle detection.
    pub caller_instance: u64,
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
