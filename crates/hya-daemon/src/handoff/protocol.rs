//! Version negotiation and the messages exchanged between daemon generations.
use std::path::PathBuf;

use hya_native_v3_wire::domain::{Envelope, Event, FinishCause, SessionId};
use hya_store::store::{
    BundleClaim, BundleStateEntry, GuardedAppend, MigrationCompat, SavedPermission, StoreError,
};
use serde::{Deserialize, Serialize};

use crate::discovery::DiscoveredLaunch;

/// Wire protocol version for `<db>.server.ctl.sock` (kept at `1` for backward
/// compatibility with pre-negotiation predecessors).
pub const HANDOFF_PROTOCOL_VERSION: u32 = 1;
/// Lowest handoff control protocol version supported by this binary.
pub const HANDOFF_MIN_PROTOCOL_VERSION: u32 = 1;
/// Highest handoff control protocol version supported by this binary.
pub const HANDOFF_MAX_PROTOCOL_VERSION: u32 = 2;
/// Default TTL (seconds) for [`ControlRequest::UpdateFreeze`].
pub const DEFAULT_UPDATE_FREEZE_TTL_SECS: u64 = 60;
/// Maximum allowed TTL (seconds) for [`ControlRequest::UpdateFreeze`].
pub const MAX_UPDATE_FREEZE_TTL_SECS: u64 = 60;
/// Local HTTP/1 polls on behalf of older generations reconnect between requests.
pub const PINNED_POLL_RECONNECT: &str = "pinned_poll_reconnect";
/// Handoff capabilities advertised by this binary during negotiation.
pub const HANDOFF_CAPABILITIES: &[&str] = &[
    "update_freeze",
    "rehome_peers",
    PINNED_POLL_RECONNECT,
    "tui_web_build_id",
    "migration_compat",
    "event_codec_version",
];

const fn default_protocol_version() -> u32 {
    HANDOFF_PROTOCOL_VERSION
}

const fn default_event_codec_version() -> u32 {
    1
}

const fn default_update_freeze_ttl_secs() -> u64 {
    DEFAULT_UPDATE_FREEZE_TTL_SECS
}

/// Negotiate the highest common handoff control protocol version between a
/// peer advertising `(peer_version, peer_min, peer_max)` and this binary.
#[must_use]
pub fn negotiate_protocol_version(
    peer_version: u32,
    peer_min: Option<u32>,
    peer_max: Option<u32>,
) -> Option<u32> {
    let (peer_lo, peer_hi) = if peer_min.is_some() || peer_max.is_some() {
        let lo = peer_min.unwrap_or(peer_version).min(peer_version);
        let hi = peer_max.unwrap_or(peer_version).max(peer_version);
        (lo, hi)
    } else {
        (peer_version, peer_version)
    };
    let lo = peer_lo.max(HANDOFF_MIN_PROTOCOL_VERSION);
    let hi = peer_hi.min(HANDOFF_MAX_PROTOCOL_VERSION);
    (lo <= hi).then_some(hi)
}

/// Compute the ordered intersection of peer capabilities with [`HANDOFF_CAPABILITIES`].
#[must_use]
pub fn negotiate_capabilities(peer_caps: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for cap in peer_caps {
        if HANDOFF_CAPABILITIES.contains(&cap.as_str()) && !out.contains(cap) {
            out.push(cap.clone());
        }
    }
    out
}

/// Owned list of [`HANDOFF_CAPABILITIES`] for wire messages.
#[must_use]
pub fn advertised_capabilities() -> Vec<String> {
    HANDOFF_CAPABILITIES
        .iter()
        .map(|cap| (*cap).to_owned())
        .collect()
}
/// Serializable relay state transferred across Tier 2 binary upgrades so `hya://`
/// links and ephemeral keys survive seamlessly without rotating rooms.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RelayHandoffState {
    pub proxy_url: String,
    pub transport: String,
    pub extra_ca: Option<PathBuf>,
    pub ephemeral: bool,
    pub ephemeral_identity_json: Option<String>,
}

/// Kind of file descriptor sent alongside [`ControlResponse::HandoffAccepted`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HandoffFdKind {
    MainListener,
    GrpcListener,
    DrainPeer { instance_id: String },
}

/// Summary returned by Tier 1 control-socket reload.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ControlReloadSummary {
    pub generation: u64,
    pub instance_id: String,
    pub version: String,
    pub tui_build_id: String,
    #[serde(default)]
    pub tui_web_build_id: String,
    pub errors: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct InheritedDrainPeer {
    pub instance_id: String,
    pub drain_url: String,
    pub pinned_sessions: Vec<SessionId>,
    pub pinned_ptys: Vec<String>,
}

/// Metadata transferred from $G_{old}$ to $G_{new}$ during Phase B handoff.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct HandoffPayload {
    pub db: String,
    pub main_url: String,
    pub grpc_url: Option<String>,
    pub old_instance_id: String,
    pub old_generation: u64,
    pub drain_url: String,
    pub allow_hosts: Vec<String>,
    pub launch: Option<DiscoveredLaunch>,
    pub relay: Option<RelayHandoffState>,
    #[serde(default)]
    pub inherited_peers: Vec<InheritedDrainPeer>,
    pub pinned_sessions: Vec<SessionId>,
    pub pinned_ptys: Vec<String>,
    #[serde(default = "default_event_codec_version")]
    pub old_event_codec_version: u32,
}

/// Request sent by CLI or successor process over `<db>.server.ctl.sock`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ControlRequest {
    Reload {
        directory: Option<String>,
        binary: bool,
    },
    UpdateFreeze {
        #[serde(default = "default_update_freeze_ttl_secs")]
        ttl_secs: u64,
    },
    UpdateThaw,
    HandoffPrepare {
        protocol_version: u32,
        schema_version: i64,
        successor_pid: u32,
        successor_version: String,
        successor_instance_id: String,
        successor_generation: u64,
        successor_tui_build_id: String,
        #[serde(default)]
        min_protocol_version: Option<u32>,
        #[serde(default)]
        max_protocol_version: Option<u32>,
        #[serde(default = "default_event_codec_version")]
        event_codec_version: u32,
        #[serde(default)]
        migration_class: MigrationCompat,
        #[serde(default)]
        successor_tui_web_build_id: String,
        #[serde(default)]
        capabilities: Vec<String>,
    },
    HandoffCommit {
        replacement_url: String,
    },
    HandoffAbort {
        reason: String,
    },
    Status,
}

/// Response returned on `<db>.server.ctl.sock`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ControlResponse {
    Reloaded(ControlReloadSummary),
    Frozen {
        #[serde(default)]
        ttl_secs: u64,
    },
    Thawed,
    HandoffAccepted {
        fd_kinds: Vec<HandoffFdKind>,
        payload: Box<HandoffPayload>,
        #[serde(default = "default_protocol_version")]
        negotiated_protocol_version: u32,
        #[serde(default)]
        negotiated_capabilities: Vec<String>,
    },
    Committed,
    Aborted,
    Status {
        pid: u32,
        instance_id: String,
        version: String,
        generation: u64,
        draining: bool,
        pinned_sessions: usize,
        #[serde(default)]
        update_frozen: bool,
        #[serde(default = "default_event_codec_version")]
        event_codec_version: u32,
        #[serde(default)]
        schema_version: i64,
        #[serde(default)]
        tui_web_build_id: String,
        #[serde(default)]
        capabilities: Vec<String>,
    },
    Error {
        code: String,
        message: String,
    },
}

/// Serializable error mirror for [`StoreError`] over the drain UDS.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum IpcStoreError {
    RuntimeOwnerBusy,
    RuntimeOwnerClaimRequired,
    BundleStateConflict {
        bundle: String,
        scope: String,
        key: String,
    },
    BundleClaimConflict {
        bundle: String,
        claim_key: String,
    },
    StaleBundleClaim {
        bundle: String,
        claim_key: String,
    },
    BundleClaimUnavailable {
        bundle: String,
        claim_key: String,
    },
    StaleSessionSeq {
        session: SessionId,
        expected: u64,
        actual: u64,
    },
    InvalidEvent {
        message: String,
    },
    StoreDegraded {
        reason: String,
    },
    Other {
        message: String,
    },
}

impl From<StoreError> for IpcStoreError {
    fn from(err: StoreError) -> Self {
        match err {
            StoreError::RuntimeOwnerBusy => Self::RuntimeOwnerBusy,
            StoreError::RuntimeOwnerClaimRequired => Self::RuntimeOwnerClaimRequired,
            StoreError::BundleStateConflict { bundle, scope, key } => {
                Self::BundleStateConflict { bundle, scope, key }
            }
            StoreError::BundleClaimConflict { bundle, claim_key } => {
                Self::BundleClaimConflict { bundle, claim_key }
            }
            StoreError::StaleBundleClaim { bundle, claim_key } => {
                Self::StaleBundleClaim { bundle, claim_key }
            }
            StoreError::BundleClaimUnavailable { bundle, claim_key } => {
                Self::BundleClaimUnavailable { bundle, claim_key }
            }
            StoreError::StaleSessionSeq {
                session,
                expected,
                actual,
            } => Self::StaleSessionSeq {
                session,
                expected,
                actual,
            },
            StoreError::InvalidEvent(message) => Self::InvalidEvent { message },
            StoreError::StoreDegraded { reason } => Self::StoreDegraded { reason },
            other => Self::Other {
                message: other.to_string(),
            },
        }
    }
}

impl From<IpcStoreError> for StoreError {
    fn from(err: IpcStoreError) -> Self {
        match err {
            IpcStoreError::RuntimeOwnerBusy => Self::RuntimeOwnerBusy,
            IpcStoreError::RuntimeOwnerClaimRequired => Self::RuntimeOwnerClaimRequired,
            IpcStoreError::BundleStateConflict { bundle, scope, key } => {
                Self::BundleStateConflict { bundle, scope, key }
            }
            IpcStoreError::BundleClaimConflict { bundle, claim_key } => {
                Self::BundleClaimConflict { bundle, claim_key }
            }
            IpcStoreError::StaleBundleClaim { bundle, claim_key } => {
                Self::StaleBundleClaim { bundle, claim_key }
            }
            IpcStoreError::BundleClaimUnavailable { bundle, claim_key } => {
                Self::BundleClaimUnavailable { bundle, claim_key }
            }
            IpcStoreError::StaleSessionSeq {
                session,
                expected,
                actual,
            } => Self::StaleSessionSeq {
                session,
                expected,
                actual,
            },
            IpcStoreError::InvalidEvent { message } => Self::InvalidEvent(message),
            IpcStoreError::StoreDegraded { reason } => Self::StoreDegraded { reason },
            IpcStoreError::Other { message } => Self::StoreDegraded { reason: message },
        }
    }
}

/// Request from draining $G_{old}$ to sole-writer $G_{new}$ over the persistent drain UDS.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub(super) enum OldToNewReq {
    AppendEvents {
        blobs: Vec<(SessionId, String, Vec<u8>)>,
        events: Vec<(SessionId, Event)>,
        interactive: bool,
    },
    AppendGuarded {
        batch: GuardedAppend,
    },
    PutBundleState {
        bundle: String,
        scope: String,
        key: String,
        value: Vec<u8>,
        expected_version: Option<u64>,
    },
    DeleteBundleState {
        bundle: String,
        scope: String,
        key: String,
    },
    AcquireBundleClaim {
        bundle: String,
        claim_key: String,
        owner: String,
        ttl_ms: Option<u64>,
        metadata: Option<serde_json::Value>,
        now_ms: i64,
    },
    RenewBundleClaim {
        claim: BundleClaim,
        ttl_ms: Option<u64>,
        metadata: Option<serde_json::Value>,
        now_ms: i64,
    },
    ReleaseBundleClaim {
        claim: BundleClaim,
        now_ms: i64,
    },
    SavePermission {
        entry: SavedPermission,
    },
    RemoveSavedPermission {
        id: String,
    },
    CloseOpenTurns {
        session: SessionId,
        cause: FinishCause,
        reason: String,
    },
    PinSessions {
        sessions: Vec<SessionId>,
    },
    UnpinSessions {
        sessions: Vec<SessionId>,
    },
    UnpinPty {
        pty_id: String,
    },
    DrainComplete,
}

/// Response from $G_{new}$ to $G_{old}$ over the drain UDS.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "res", content = "data", rename_all = "snake_case")]
pub(super) enum OldToNewResp {
    Envelopes(Vec<Envelope>),
    Guarded {
        envelopes: Vec<Envelope>,
        claims: Vec<BundleClaim>,
    },
    BundleState(BundleStateEntry),
    Deleted(bool),
    BundleClaim(BundleClaim),
    Unit,
    StoreErr(IpcStoreError),
}

/// Control request from $G_{new}$ to draining $G_{old}$ over the drain UDS.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub(super) enum NewToOldReq {
    CancelSession {
        session: SessionId,
    },
    UnpinAndReloadSession {
        session: SessionId,
        force_cancel: bool,
    },
    Ping,
}

/// Result of asking draining $G_{old}$ to unpin a session for reload.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReloadUnpinResult {
    pub unpinned: bool,
    pub busy: bool,
    pub unpinned_sessions: Vec<SessionId>,
}

/// Response from draining $G_{old}$ to $G_{new}$.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "res", content = "data", rename_all = "snake_case")]
pub(super) enum NewToOldResp {
    Bool(bool),
    ReloadUnpin(ReloadUnpinResult),
    Unit,
    Err(String),
}

/// Bidirectional multiplexed frame on the persistent drain UDS.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "dir", rename_all = "snake_case")]
pub(super) enum DrainFrame {
    OldReq { id: u64, req: OldToNewReq },
    OldResp { id: u64, resp: OldToNewResp },
    NewReq { id: u64, req: NewToOldReq },
    NewResp { id: u64, resp: NewToOldResp },
}
