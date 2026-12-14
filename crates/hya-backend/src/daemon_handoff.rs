//! Cross-binary Tier 2 server hot-reload IPC: Unix control socket, `SCM_RIGHTS` FD
//! handoff, delegated SQLite write transport, and zero-overhead draining peer routing.
//!
//! In steady state (when no predecessor server is draining), [`DrainingPeers`] checks a
//! single `AtomicBool::load(Ordering::Relaxed)` and returns `None` with zero lock or
//! allocation overhead.

use std::collections::{HashMap, HashSet};
use std::io::{self, ErrorKind};
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd, RawFd};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail};
use arc_swap::ArcSwap;
use futures::future::BoxFuture;
use hya_native_v3_wire::domain::{Envelope, Event, FinishCause, SessionId};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _, Interest};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Notify, mpsc, oneshot};

use crate::daemon::DiscoveredLaunch;
use crate::store::{
    BundleClaim, BundleStateEntry, DelegatedWriteTransport, GuardedAppend, MigrationCompat,
    SavedPermission, SessionStore, StoreError,
};

/// Wire protocol version for `<db>.server.ctl.sock` (kept at `1` for backward
/// compatibility with pre-negotiation predecessors).
pub(crate) const HANDOFF_PROTOCOL_VERSION: u32 = 1;
/// Lowest handoff control protocol version supported by this binary.
pub(crate) const HANDOFF_MIN_PROTOCOL_VERSION: u32 = 1;
/// Highest handoff control protocol version supported by this binary.
pub(crate) const HANDOFF_MAX_PROTOCOL_VERSION: u32 = 2;
/// Default TTL (seconds) for [`ControlRequest::UpdateFreeze`].
pub(crate) const DEFAULT_UPDATE_FREEZE_TTL_SECS: u64 = 60;
/// Maximum allowed TTL (seconds) for [`ControlRequest::UpdateFreeze`].
pub(crate) const MAX_UPDATE_FREEZE_TTL_SECS: u64 = 60;
/// Handoff capabilities advertised by this binary during negotiation.
pub(crate) const HANDOFF_CAPABILITIES: &[&str] = &[
    "update_freeze",
    "rehome_peers",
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
pub(crate) fn negotiate_protocol_version(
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
pub(crate) fn negotiate_capabilities(peer_caps: &[String]) -> Vec<String> {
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
pub(crate) fn advertised_capabilities() -> Vec<String> {
    HANDOFF_CAPABILITIES
        .iter()
        .map(|cap| (*cap).to_owned())
        .collect()
}
/// Hard cap on a single IPC JSON frame (32 MiB) to guard against corrupt peers.
const MAX_FRAME_BYTES: usize = 32 * 1024 * 1024;
/// Maximum FDs transferred in one `SCM_RIGHTS` control message.
pub(crate) const MAX_HANDOFF_FDS: usize = 32;

/// Serializable relay state transferred across Tier 2 binary upgrades so `hya://`
/// links and ephemeral keys survive seamlessly without rotating rooms.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct RelayHandoffState {
    pub(crate) proxy_url: String,
    pub(crate) transport: String,
    pub(crate) extra_ca: Option<PathBuf>,
    pub(crate) ephemeral: bool,
    pub(crate) ephemeral_identity_json: Option<String>,
}

/// Kind of file descriptor sent alongside [`ControlResponse::HandoffAccepted`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum HandoffFdKind {
    MainListener,
    GrpcListener,
    DrainPeer { instance_id: String },
}

/// Summary returned by Tier 1 control-socket reload.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct ControlReloadSummary {
    pub(crate) generation: u64,
    pub(crate) instance_id: String,
    pub(crate) version: String,
    pub(crate) tui_build_id: String,
    #[serde(default)]
    pub(crate) tui_web_build_id: String,
    pub(crate) errors: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct InheritedDrainPeer {
    pub(crate) instance_id: String,
    pub(crate) drain_url: String,
    pub(crate) pinned_sessions: Vec<SessionId>,
    pub(crate) pinned_ptys: Vec<String>,
}

/// Metadata transferred from $G_{old}$ to $G_{new}$ during Phase B handoff.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct HandoffPayload {
    pub(crate) db: String,
    pub(crate) main_url: String,
    pub(crate) grpc_url: Option<String>,
    pub(crate) old_instance_id: String,
    pub(crate) old_generation: u64,
    pub(crate) drain_url: String,
    pub(crate) allow_hosts: Vec<String>,
    pub(crate) launch: Option<DiscoveredLaunch>,
    pub(crate) relay: Option<RelayHandoffState>,
    #[serde(default)]
    pub(crate) inherited_peers: Vec<InheritedDrainPeer>,
    pub(crate) pinned_sessions: Vec<SessionId>,
    pub(crate) pinned_ptys: Vec<String>,
    #[serde(default = "default_event_codec_version")]
    pub(crate) old_event_codec_version: u32,
}

/// Request sent by CLI or successor process over `<db>.server.ctl.sock`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum ControlRequest {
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
pub(crate) enum ControlResponse {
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
pub(crate) enum IpcStoreError {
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

impl From<&StoreError> for IpcStoreError {
    fn from(err: &StoreError) -> Self {
        match err {
            StoreError::RuntimeOwnerBusy => Self::RuntimeOwnerBusy,
            StoreError::RuntimeOwnerClaimRequired => Self::RuntimeOwnerClaimRequired,
            StoreError::BundleStateConflict { bundle, scope, key } => Self::BundleStateConflict {
                bundle: bundle.clone(),
                scope: scope.clone(),
                key: key.clone(),
            },
            StoreError::BundleClaimConflict { bundle, claim_key } => Self::BundleClaimConflict {
                bundle: bundle.clone(),
                claim_key: claim_key.clone(),
            },
            StoreError::StaleBundleClaim { bundle, claim_key } => Self::StaleBundleClaim {
                bundle: bundle.clone(),
                claim_key: claim_key.clone(),
            },
            StoreError::BundleClaimUnavailable { bundle, claim_key } => {
                Self::BundleClaimUnavailable {
                    bundle: bundle.clone(),
                    claim_key: claim_key.clone(),
                }
            }
            StoreError::StaleSessionSeq {
                session,
                expected,
                actual,
            } => Self::StaleSessionSeq {
                session: *session,
                expected: *expected,
                actual: *actual,
            },
            StoreError::InvalidEvent(message) => Self::InvalidEvent {
                message: message.clone(),
            },
            StoreError::StoreDegraded { reason } => Self::StoreDegraded {
                reason: reason.clone(),
            },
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
pub(crate) enum OldToNewReq {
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
pub(crate) enum OldToNewResp {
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
pub(crate) enum NewToOldReq {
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
pub(crate) struct ReloadUnpinResult {
    pub(crate) unpinned: bool,
    pub(crate) busy: bool,
    pub(crate) unpinned_sessions: Vec<SessionId>,
}

/// Response from draining $G_{old}$ to $G_{new}$.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "res", content = "data", rename_all = "snake_case")]
pub(crate) enum NewToOldResp {
    Bool(bool),
    ReloadUnpin(ReloadUnpinResult),
    Unit,
    Err(String),
}

/// Bidirectional multiplexed frame on the persistent drain UDS.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "dir", rename_all = "snake_case")]
enum DrainFrame {
    OldReq { id: u64, req: OldToNewReq },
    OldResp { id: u64, resp: OldToNewResp },
    NewReq { id: u64, req: NewToOldReq },
    NewResp { id: u64, resp: NewToOldResp },
}

// --- Low-level Unix Socket, SO_PEERCRED & SCM_RIGHTS helpers ---

/// Verify that the connected Unix socket peer has the same effective UID as this process.
pub(crate) fn verify_peer_uid(stream: &UnixStream) -> io::Result<()> {
    let cred = stream.peer_cred()?;
    // SAFETY: geteuid has no side effects and never fails.
    let my_uid = unsafe { libc::geteuid() };
    if cred.uid() != my_uid {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            format!(
                "control socket peer uid {} does not match owner uid {my_uid}",
                cred.uid()
            ),
        ));
    }
    Ok(())
}

/// Bind a mode-`0600` Unix control socket and publish it atomically at `path`.
pub(crate) fn bind_control_socket(path: &Path) -> Result<UnixListener> {
    let parent = path
        .parent()
        .context("control socket needs a parent directory")?;
    {
        use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _};
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)
            .with_context(|| format!("create control socket dir {}", parent.display()))?;
        let meta = std::fs::symlink_metadata(parent)
            .with_context(|| format!("stat control socket dir {}", parent.display()))?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            bail!(
                "control socket dir {} must be a real directory",
                parent.display()
            );
        }
        // SAFETY: geteuid has no side effects and never fails.
        let my_uid = unsafe { libc::geteuid() };
        if meta.uid() != my_uid {
            bail!(
                "control socket dir {} is owned by uid {}, not uid {my_uid}",
                parent.display(),
                meta.uid()
            );
        }
    }
    // A valid socket address may have no room for a PID suffix. Stage a
    // shorter sibling, then publish it only after restricting permissions.
    let staged = tempfile::Builder::new()
        .prefix(".ctl-")
        .rand_bytes(12)
        .make_in(parent, |tmp| UnixListener::bind(tmp))
        .with_context(|| format!("bind control socket for {}", path.display()))?;
    std::fs::set_permissions(staged.path(), std::fs::Permissions::from_mode(0o600))
        .with_context(|| format!("chmod 0600 {}", staged.path().display()))?;
    staged
        .persist(path)
        .map_err(|e| e.error)
        .with_context(|| format!("install control socket {}", path.display()))
}

/// Send a JSON message with zero or more file descriptors via `SCM_RIGHTS`.
///
/// The 4-byte big-endian length header is sent via `sendmsg` carrying the `SCM_RIGHTS`
/// ancillary payload (guaranteed atomic on `AF_UNIX` `SOCK_STREAM` when writable),
/// followed by the JSON body.
pub(crate) async fn send_json_with_fds<T: Serialize>(
    stream: &mut UnixStream,
    msg: &T,
    fds: &[RawFd],
) -> io::Result<()> {
    let body = serde_json::to_vec(msg)
        .map_err(|err| io::Error::new(ErrorKind::InvalidData, err.to_string()))?;
    if body.len() > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            format!("frame too large ({} bytes)", body.len()),
        ));
    }
    if fds.len() > MAX_HANDOFF_FDS {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            format!("too many FDs to transfer ({})", fds.len()),
        ));
    }
    let len_bytes = u32::try_from(body.len())
        .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "frame length overflow"))?
        .to_be_bytes();
    if fds.is_empty() {
        stream.write_all(&len_bytes).await?;
        stream.write_all(&body).await?;
        return Ok(());
    }
    let mut sent = 0usize;
    let mut fds_sent = false;
    while sent < len_bytes.len() {
        stream.writable().await?;
        let slice = &len_bytes[sent..];
        let pass_fds = if fds_sent { &[][..] } else { fds };
        match stream.try_io(Interest::WRITABLE, || {
            sendmsg_bytes_and_fds(stream.as_raw_fd(), slice, pass_fds)
        }) {
            Ok(0) => return Err(io::Error::from(ErrorKind::WriteZero)),
            Ok(n) => {
                sent += n;
                fds_sent = true;
            }
            Err(err) if err.kind() == ErrorKind::WouldBlock => continue,
            Err(err) => return Err(err),
        }
    }
    stream.write_all(&body).await?;
    Ok(())
}

/// Receive a JSON message along with any attached `SCM_RIGHTS` file descriptors.
pub(crate) async fn recv_json_with_fds<T: for<'de> Deserialize<'de>>(
    stream: &mut UnixStream,
    max_fds: usize,
) -> io::Result<(T, Vec<OwnedFd>)> {
    let mut len_bytes = [0u8; 4];
    let mut read = 0usize;
    let mut fds = Vec::new();
    while read < len_bytes.len() {
        stream.readable().await?;
        let buf = &mut len_bytes[read..];
        match stream.try_io(Interest::READABLE, || {
            recvmsg_bytes_and_fds(stream.as_raw_fd(), buf, max_fds)
        }) {
            Ok((0, _)) => return Err(io::Error::from(ErrorKind::UnexpectedEof)),
            Ok((n, mut batch)) => {
                read += n;
                fds.append(&mut batch);
            }
            Err(err) if err.kind() == ErrorKind::WouldBlock => continue,
            Err(err) => return Err(err),
        }
    }
    let len = u32::from_be_bytes(len_bytes) as usize;
    if len > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            format!("incoming frame too large ({len} bytes)"),
        ));
    }
    let mut body = vec![0u8; len];
    stream.read_exact(&mut body).await?;
    let val = serde_json::from_slice(&body)
        .map_err(|err| io::Error::new(ErrorKind::InvalidData, err.to_string()))?;
    Ok((val, fds))
}

async fn write_frame<T: Serialize>(writer: &mut OwnedWriteHalf, msg: &T) -> io::Result<()> {
    let body = serde_json::to_vec(msg)
        .map_err(|err| io::Error::new(ErrorKind::InvalidData, err.to_string()))?;
    if body.len() > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            format!("drain frame too large ({} bytes)", body.len()),
        ));
    }
    let len = u32::try_from(body.len())
        .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "frame length overflow"))?
        .to_be_bytes();
    writer.write_all(&len).await?;
    writer.write_all(&body).await?;
    Ok(())
}

async fn read_frame<T: for<'de> Deserialize<'de>>(reader: &mut OwnedReadHalf) -> io::Result<T> {
    let first = reader.read_u8().await?;
    read_frame_tail(reader, first).await
}

async fn read_frame_tail<T: for<'de> Deserialize<'de>>(
    reader: &mut OwnedReadHalf,
    first: u8,
) -> io::Result<T> {
    let mut len_bytes = [first, 0, 0, 0];
    reader.read_exact(&mut len_bytes[1..]).await?;
    let len = u32::from_be_bytes(len_bytes) as usize;
    if len > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            format!("incoming drain frame too large ({len} bytes)"),
        ));
    }
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body).await?;
    serde_json::from_slice(&body)
        .map_err(|err| io::Error::new(ErrorKind::InvalidData, err.to_string()))
}

fn sendmsg_bytes_and_fds(sock: RawFd, data: &[u8], fds: &[RawFd]) -> io::Result<usize> {
    let mut iov = libc::iovec {
        iov_base: data.as_ptr().cast_mut().cast(),
        iov_len: data.len(),
    };
    let mut cmsg_buf = vec![
        0u8;
        if fds.is_empty() {
            0
        } else {
            // SAFETY: CMSG_SPACE is a pure size calculation.
            unsafe { libc::CMSG_SPACE(std::mem::size_of_val(fds) as u32) as usize }
        }
    ];
    // SAFETY: zeroed msghdr is valid on POSIX platforms before populating fields.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &raw mut iov;
    msg.msg_iovlen = 1;
    if !fds.is_empty() {
        msg.msg_control = cmsg_buf.as_mut_ptr().cast();
        msg.msg_controllen = cmsg_buf.len() as _;
        // SAFETY: msg_control has CMSG_SPACE(fds) bytes properly allocated.
        unsafe {
            let cmsg = libc::CMSG_FIRSTHDR(&raw const msg);
            if cmsg.is_null() {
                return Err(io::Error::other("CMSG_FIRSTHDR returned null"));
            }
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = libc::CMSG_LEN(std::mem::size_of_val(fds) as u32) as _;
            std::ptr::copy_nonoverlapping(
                fds.as_ptr().cast::<u8>(),
                libc::CMSG_DATA(cmsg),
                std::mem::size_of_val(fds),
            );
        }
    }
    #[cfg(target_os = "linux")]
    let flags = libc::MSG_NOSIGNAL;
    #[cfg(not(target_os = "linux"))]
    let flags = 0;
    loop {
        // SAFETY: msg points to valid stack iov and heap cmsg_buf for the duration of sendmsg.
        let n = unsafe { libc::sendmsg(sock, &raw const msg, flags) };
        if n >= 0 {
            return Ok(n as usize);
        }
        let err = io::Error::last_os_error();
        if err.kind() == ErrorKind::Interrupted {
            continue;
        }
        return Err(err);
    }
}

fn recvmsg_bytes_and_fds(
    sock: RawFd,
    buf: &mut [u8],
    max_fds: usize,
) -> io::Result<(usize, Vec<OwnedFd>)> {
    let mut iov = libc::iovec {
        iov_base: buf.as_mut_ptr().cast(),
        iov_len: buf.len(),
    };
    let cmsg_space = if max_fds == 0 {
        0
    } else {
        // SAFETY: CMSG_SPACE is a pure size calculation.
        unsafe { libc::CMSG_SPACE((max_fds * std::mem::size_of::<RawFd>()) as u32) as usize }
    };
    let mut cmsg_buf = vec![0u8; cmsg_space];
    // SAFETY: zeroed msghdr is valid on POSIX platforms before populating fields.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &raw mut iov;
    msg.msg_iovlen = 1;
    if !cmsg_buf.is_empty() {
        msg.msg_control = cmsg_buf.as_mut_ptr().cast();
        msg.msg_controllen = cmsg_buf.len() as _;
    }
    #[cfg(target_os = "linux")]
    let flags = libc::MSG_CMSG_CLOEXEC;
    #[cfg(not(target_os = "linux"))]
    let flags = 0;

    let n = loop {
        // SAFETY: msg points to valid buf and cmsg_buf for the duration of recvmsg.
        let r = unsafe { libc::recvmsg(sock, &raw mut msg, flags) };
        if r >= 0 {
            break r as usize;
        }
        let err = io::Error::last_os_error();
        if err.kind() == ErrorKind::Interrupted {
            continue;
        }
        return Err(err);
    };

    let mut received = Vec::new();
    if !cmsg_buf.is_empty() && msg.msg_controllen > 0 {
        // SAFETY: iterate over kernel-populated control messages within cmsg_buf.
        unsafe {
            let mut cmsg = libc::CMSG_FIRSTHDR(&raw const msg);
            while !cmsg.is_null() {
                if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                    let data_ptr = libc::CMSG_DATA(cmsg);
                    let header_len = libc::CMSG_LEN(0) as usize;
                    let total_len = (*cmsg).cmsg_len as usize;
                    if total_len > header_len {
                        let fd_bytes = total_len - header_len;
                        let count = fd_bytes / std::mem::size_of::<RawFd>();
                        for i in 0..count {
                            let mut raw: RawFd = -1;
                            std::ptr::copy_nonoverlapping(
                                data_ptr.add(i * std::mem::size_of::<RawFd>()),
                                (&raw mut raw).cast::<u8>(),
                                std::mem::size_of::<RawFd>(),
                            );
                            if raw >= 0 {
                                let _ = libc::fcntl(raw, libc::F_SETFD, libc::FD_CLOEXEC);
                                received.push(OwnedFd::from_raw_fd(raw));
                            }
                        }
                    }
                }
                cmsg = libc::CMSG_NXTHDR(&raw const msg, cmsg);
            }
        }
    }
    Ok((n, received))
}

/// Convert an `OwnedFd` received via `SCM_RIGHTS` into a non-blocking Tokio `TcpListener`.
pub(crate) fn owned_fd_to_tcp_listener(fd: OwnedFd) -> Result<tokio::net::TcpListener> {
    let std_lis: std::net::TcpListener = fd.into();
    std_lis
        .set_nonblocking(true)
        .context("set received TCP listener nonblocking")?;
    tokio::net::TcpListener::from_std(std_lis).context("adopt received TCP listener into tokio")
}

/// Send a single request to `<db>.server.ctl.sock` and read its response (no FDs).
pub(crate) async fn send_control_request(
    socket_path: &Path,
    req: &ControlRequest,
    timeout: Duration,
) -> Result<ControlResponse> {
    tokio::time::timeout(timeout, async {
        let mut stream = UnixStream::connect(socket_path)
            .await
            .with_context(|| format!("connect control socket {}", socket_path.display()))?;
        verify_peer_uid(&stream).context("verify control socket peer uid")?;
        send_json_with_fds(&mut stream, req, &[]).await?;
        let (resp, _fds): (ControlResponse, _) = recv_json_with_fds(&mut stream, 0).await?;
        Ok(resp)
    })
    .await
    .map_err(|_| anyhow!("control socket request timed out after {timeout:?}"))?
}

// --- DrainingPeers Registry (on $G_{new}$) ---

/// Callback executed on $G_{new}$ whenever $G_{old}$ commits delegated events so $G_{new}$'s
/// `EventBus` and SSE/gRPC subscribers receive live updates seamlessly.
pub(crate) type EnvelopePublisher = Arc<dyn Fn(&[Envelope]) + Send + Sync>;

/// Handle to one live draining predecessor server process ($G_{old}$) connected to $G_{new}$.
pub(crate) struct DrainingPeerHandle {
    pub(crate) instance_id: String,
    pub(crate) drain_url: String,
    tx: mpsc::UnboundedSender<PeerCommand>,
    cleanly_drained: AtomicBool,
    task: Mutex<Option<tokio::task::JoinHandle<Option<UnixStream>>>>,
}

fn clean_drain_fallback(req: &NewToOldReq) -> NewToOldResp {
    match req {
        NewToOldReq::CancelSession { .. } => NewToOldResp::Bool(false),
        NewToOldReq::UnpinAndReloadSession { session, .. } => {
            NewToOldResp::ReloadUnpin(ReloadUnpinResult {
                unpinned: true,
                busy: false,
                unpinned_sessions: vec![*session],
            })
        }
        NewToOldReq::Ping => NewToOldResp::Unit,
    }
}

enum PeerCommand {
    Call(NewToOldReq, oneshot::Sender<NewToOldResp>),
    Suspend,
}

pub(crate) type SuspendedPeers = Vec<(InheritedDrainPeer, UnixStream)>;

impl std::fmt::Debug for DrainingPeerHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DrainingPeerHandle")
            .field("instance_id", &self.instance_id)
            .field("drain_url", &self.drain_url)
            .finish_non_exhaustive()
    }
}

impl DrainingPeerHandle {
    async fn call(&self, req: NewToOldReq) -> Result<NewToOldResp> {
        let fallback = clean_drain_fallback(&req);
        let (tx, rx) = oneshot::channel();
        if self.tx.send(PeerCommand::Call(req, tx)).is_err() {
            if self.cleanly_drained.load(Ordering::Acquire) {
                return Ok(fallback);
            }
            bail!("draining peer {} disconnected", self.instance_id);
        }
        match rx.await {
            Ok(resp) => Ok(resp),
            Err(_) if self.cleanly_drained.load(Ordering::Acquire) => Ok(fallback),
            Err(_) => bail!("draining peer {} closed before answering", self.instance_id),
        }
    }

    pub(crate) async fn cancel_session(&self, session: SessionId) -> Result<bool> {
        match self.call(NewToOldReq::CancelSession { session }).await? {
            NewToOldResp::Bool(v) => Ok(v),
            NewToOldResp::Err(msg) => bail!("{msg}"),
            other => bail!("unexpected CancelSession response: {other:?}"),
        }
    }

    pub(crate) async fn unpin_and_reload_session(
        &self,
        session: SessionId,
        force_cancel: bool,
    ) -> Result<ReloadUnpinResult> {
        match self
            .call(NewToOldReq::UnpinAndReloadSession {
                session,
                force_cancel,
            })
            .await?
        {
            NewToOldResp::ReloadUnpin(v) => Ok(v),
            NewToOldResp::Err(msg) => bail!("{msg}"),
            other => bail!("unexpected UnpinAndReloadSession response: {other:?}"),
        }
    }
}

#[derive(Default)]
struct DrainingRoutingTable {
    sessions: HashMap<SessionId, Arc<DrainingPeerHandle>>,
    ptys: HashMap<String, Arc<DrainingPeerHandle>>,
    peers: HashMap<String, Arc<DrainingPeerHandle>>,
}

/// Zero-overhead registry of draining predecessor server processes held on $G_{new}$'s `ServerState`.
pub(crate) struct DrainingPeers {
    has_peers: AtomicBool,
    table: ArcSwap<DrainingRoutingTable>,
    mutate: Mutex<()>,
}

impl Default for DrainingPeers {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for DrainingPeers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DrainingPeers")
            .field("has_peers", &self.has_peers.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl DrainingPeers {
    #[must_use]
    pub(crate) fn new() -> Self {
        Self {
            has_peers: AtomicBool::new(false),
            table: ArcSwap::from_pointee(DrainingRoutingTable::default()),
            mutate: Mutex::new(()),
        }
    }

    /// Fast-path lookup: single `AtomicBool::load(Relaxed)` when no predecessor is draining.
    #[inline]
    pub(crate) fn peer_for_session(&self, session: SessionId) -> Option<Arc<DrainingPeerHandle>> {
        if !self.has_peers.load(Ordering::Relaxed) {
            return None;
        }
        self.table.load().sessions.get(&session).cloned()
    }

    /// Fast-path lookup for a PTY owned by a draining predecessor.
    #[allow(dead_code)]
    #[inline]
    pub(crate) fn peer_for_pty(&self, pty_id: &str) -> Option<Arc<DrainingPeerHandle>> {
        if !self.has_peers.load(Ordering::Relaxed) {
            return None;
        }
        self.table.load().ptys.get(pty_id).cloned()
    }

    /// Return the first active draining peer's `drain_url`, if any.
    #[must_use]
    pub(crate) fn any_drain_url(&self) -> Option<String> {
        if !self.has_peers.load(Ordering::Relaxed) {
            return None;
        }
        self.table
            .load()
            .peers
            .values()
            .next()
            .map(|p| p.drain_url.clone())
    }

    /// Return all active draining peers' `drain_url`s (empty with one atomic load in steady state).
    #[must_use]
    pub(crate) fn all_drain_urls(&self) -> Vec<String> {
        if !self.has_peers.load(Ordering::Relaxed) {
            return Vec::new();
        }
        self.table
            .load()
            .peers
            .values()
            .map(|p| p.drain_url.clone())
            .collect()
    }

    /// Snapshot all currently pinned session IDs across all draining peers.
    #[allow(dead_code)]
    #[must_use]
    pub(crate) fn all_pinned_sessions(&self) -> HashSet<SessionId> {
        if !self.has_peers.load(Ordering::Relaxed) {
            return HashSet::new();
        }
        self.table.load().sessions.keys().copied().collect()
    }

    fn update_table(&self, f: impl FnOnce(&mut DrainingRoutingTable)) {
        let _guard = self.mutate.lock().unwrap_or_else(PoisonError::into_inner);
        let cur = self.table.load();
        let mut next = DrainingRoutingTable {
            sessions: cur.sessions.clone(),
            ptys: cur.ptys.clone(),
            peers: cur.peers.clone(),
        };
        f(&mut next);
        let empty = next.peers.is_empty();
        self.table.store(Arc::new(next));
        self.has_peers.store(!empty, Ordering::Release);
    }

    fn register_peer(
        &self,
        peer: Arc<DrainingPeerHandle>,
        sessions: &[SessionId],
        ptys: &[String],
    ) {
        self.update_table(|t| {
            t.peers.insert(peer.instance_id.clone(), Arc::clone(&peer));
            for &sid in sessions {
                t.sessions.insert(sid, Arc::clone(&peer));
            }
            for pty in ptys {
                t.ptys.insert(pty.clone(), Arc::clone(&peer));
            }
        });
    }

    fn pin_sessions(&self, peer: &Arc<DrainingPeerHandle>, sessions: &[SessionId]) {
        self.update_table(|t| {
            for &sid in sessions {
                t.sessions.insert(sid, Arc::clone(peer));
            }
        });
    }

    fn unpin_sessions(&self, instance_id: &str, sessions: &[SessionId]) {
        self.update_table(|t| {
            for sid in sessions {
                if t.sessions
                    .get(sid)
                    .is_some_and(|p| p.instance_id == instance_id)
                {
                    t.sessions.remove(sid);
                }
            }
        });
    }

    fn unpin_pty(&self, instance_id: &str, pty_id: &str) {
        self.update_table(|t| {
            if t.ptys
                .get(pty_id)
                .is_some_and(|p| p.instance_id == instance_id)
            {
                t.ptys.remove(pty_id);
            }
        });
    }

    /// Remove a peer and return all session IDs that were still pinned to it (for crash cleanup).
    fn remove_peer(&self, instance_id: &str) -> Vec<SessionId> {
        let mut orphaned = Vec::new();
        self.update_table(|t| {
            t.peers.remove(instance_id);
            t.sessions.retain(|sid, p| {
                if p.instance_id == instance_id {
                    orphaned.push(*sid);
                    false
                } else {
                    true
                }
            });
            t.ptys.retain(|_, p| p.instance_id != instance_id);
        });
        orphaned
    }

    pub(crate) async fn suspend_for_handoff(&self) -> SuspendedPeers {
        let peers = self.table.load_full();
        let mut suspended = Vec::new();
        for peer in peers.peers.values() {
            let _ = peer.tx.send(PeerCommand::Suspend);
            let task = peer
                .task
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            if let Some(task) = task
                && let Ok(Some(stream)) = task.await
            {
                // Snapshot only after the final pin/unpin dispatch has returned.
                let table = self.table.load();
                suspended.push((
                    InheritedDrainPeer {
                        instance_id: peer.instance_id.clone(),
                        drain_url: peer.drain_url.clone(),
                        pinned_sessions: table
                            .sessions
                            .iter()
                            .filter_map(|(id, p)| Arc::ptr_eq(p, peer).then_some(*id))
                            .collect(),
                        pinned_ptys: table
                            .ptys
                            .iter()
                            .filter(|(_, p)| Arc::ptr_eq(p, peer))
                            .map(|(id, _)| id.clone())
                            .collect(),
                    },
                    stream,
                ));
            }
        }
        suspended
    }

    pub(crate) fn attach_inherited(
        self: &Arc<Self>,
        peers: SuspendedPeers,
        store: &SessionStore,
        publish: &EnvelopePublisher,
    ) {
        for (meta, stream) in peers {
            self.attach_peer(
                stream,
                meta.instance_id,
                meta.drain_url,
                meta.pinned_sessions,
                meta.pinned_ptys,
                store.clone(),
                Arc::clone(publish),
            );
        }
    }

    pub(crate) fn commit_handoff_drop(&self, peers: SuspendedPeers) {
        for (meta, _) in peers {
            self.remove_peer(&meta.instance_id);
        }
    }

    pub(crate) async fn shutdown(&self) {
        let peers = self.table.load_full();
        for peer in peers.peers.values() {
            let task = peer
                .task
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            if let Some(task) = task {
                task.abort();
                let _ = task.await;
            }
            self.remove_peer(&peer.instance_id);
        }
    }

    /// Attach a committed handoff UDS stream on $G_{new}$ and spawn its background
    /// delegated-write & crash-recovery service tasks.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn attach_peer(
        self: &Arc<Self>,
        stream: UnixStream,
        instance_id: String,
        drain_url: String,
        initial_sessions: Vec<SessionId>,
        initial_ptys: Vec<String>,
        store: SessionStore,
        publish_envelopes: EnvelopePublisher,
    ) -> Arc<DrainingPeerHandle> {
        let (mut reader, mut writer) = stream.into_split();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let handle = Arc::new(DrainingPeerHandle {
            instance_id: instance_id.clone(),
            drain_url,
            tx,
            cleanly_drained: AtomicBool::new(false),
            task: Mutex::new(None),
        });
        self.register_peer(Arc::clone(&handle), &initial_sessions, &initial_ptys);
        let registry = Arc::clone(self);
        let peer = Arc::clone(&handle);
        // One ordered pump owns both halves. A suspend is a FIFO barrier: finish
        // dispatches and writes inline, and keep reading until prior control RPCs
        // have replied (they may themselves require delegated writes).
        let task = tokio::spawn(async move {
            let mut pending: HashMap<u64, (NewToOldReq, oneshot::Sender<NewToOldResp>)> =
                HashMap::new();
            let mut next_id = 1;
            let mut suspending = false;
            let mut clean_complete = false;
            loop {
                if suspending && pending.is_empty() {
                    return reader.reunite(writer).ok();
                }
                // Only the first byte is cancellation safe; never select away
                // from a partially consumed length prefix or frame body.
                let first = tokio::select! {
                    cmd = rx.recv(), if !suspending => match cmd {
                        Some(PeerCommand::Call(req, reply)) => {
                            let id = next_id;
                            next_id += 1;
                            pending.insert(id, (req.clone(), reply));
                            if write_frame(&mut writer, &DrainFrame::NewReq { id, req }).await.is_err() { break; }
                            continue;
                        }
                        Some(PeerCommand::Suspend) | None => {
                            rx.close();
                            suspending = true;
                            continue;
                        }
                    },
                    byte = reader.read_u8() => match byte { Ok(b) => b, Err(_) => break },
                };
                let Ok(frame) = read_frame_tail(&mut reader, first).await else {
                    break;
                };
                match frame {
                    DrainFrame::OldReq { id, req } => {
                        clean_complete = matches!(req, OldToNewReq::DrainComplete);
                        if clean_complete {
                            peer.cleanly_drained.store(true, Ordering::Release);
                        }
                        let resp = if clean_complete {
                            OldToNewResp::Unit
                        } else {
                            dispatch_old_to_new(&registry, &peer, &store, &publish_envelopes, req)
                                .await
                        };
                        if write_frame(&mut writer, &DrainFrame::OldResp { id, resp })
                            .await
                            .is_err()
                            || clean_complete
                        {
                            break;
                        }
                    }
                    DrainFrame::NewResp { id, resp } => {
                        if let Some((_, waiter)) = pending.remove(&id) {
                            let _ = waiter.send(resp);
                        }
                    }
                    DrainFrame::OldResp { .. } | DrainFrame::NewReq { .. } => {
                        tracing::warn!(instance = %instance_id, "unexpected drain frame direction on server");
                    }
                }
            }
            if clean_complete {
                peer.cleanly_drained.store(true, Ordering::Release);
                for (_, (req, waiter)) in pending.drain() {
                    let _ = waiter.send(clean_drain_fallback(&req));
                }
                rx.close();
                while let Ok(cmd) = rx.try_recv() {
                    if let PeerCommand::Call(req, waiter) = cmd {
                        let _ = waiter.send(clean_drain_fallback(&req));
                    }
                }
            }
            drop(pending);
            drop(rx);
            drop(writer);
            if clean_complete {
                store.try_checkpoint_wal().await;
                schedule_post_drain_release_gc();
            }
            let orphaned: Vec<_> = registry
                .table
                .load()
                .sessions
                .iter()
                .filter_map(|(id, p)| Arc::ptr_eq(p, &peer).then_some(*id))
                .collect();
            if !clean_complete && !orphaned.is_empty() {
                tracing::warn!(
                    instance = %instance_id,
                    orphaned = orphaned.len(),
                    "draining predecessor exited before DrainComplete; closing open turns"
                );
                for sid in orphaned {
                    match store
                        .close_open_turns(
                            sid,
                            FinishCause::Interrupted,
                            "draining predecessor server exited unexpectedly",
                        )
                        .await
                    {
                        Ok(envs) if !envs.is_empty() => publish_envelopes(&envs),
                        Ok(_) => {}
                        Err(err) => {
                            tracing::warn!(%sid, %err, "failed to close orphaned turn after drain peer crash");
                        }
                    }
                }
            }
            registry.remove_peer(&instance_id);
            None
        });
        *handle.task.lock().unwrap_or_else(PoisonError::into_inner) = Some(task);
        handle
    }
}

/// Delay before running lease-gated release GC after a predecessor reports `DrainComplete`.
const POST_DRAIN_GC_DELAY: Duration = Duration::from_secs(5);

/// Schedule a background lease-gated release GC 5 seconds after `OldToNewReq::DrainComplete`
/// so the retiring predecessor process has exited and released its `.lease` `flock`.
fn schedule_post_drain_release_gc() {
    let Ok(exe) = std::env::current_exe().and_then(|p| p.canonicalize()) else {
        return;
    };
    let Ok(prefix) = crate::install_layout::resolve_install_prefix(&exe) else {
        return;
    };
    if !crate::install_layout::releases_dir(&prefix).is_dir() {
        return;
    }
    tokio::spawn(async move {
        tokio::time::sleep(POST_DRAIN_GC_DELAY).await;
        match tokio::task::spawn_blocking(move || crate::install_layout::gc_releases(&prefix)).await
        {
            Ok(Ok(report)) => {
                if !report.removed_releases.is_empty() || !report.removed_runtimes.is_empty() {
                    tracing::info!(
                        removed_releases = ?report.removed_releases,
                        removed_runtimes = ?report.removed_runtimes,
                        "post-drain release GC completed"
                    );
                }
            }
            Ok(Err(err)) => {
                tracing::debug!(%err, "post-drain release GC skipped");
            }
            Err(err) => {
                tracing::debug!(%err, "post-drain release GC join failed");
            }
        }
    });
}

async fn dispatch_old_to_new(
    registry: &DrainingPeers,
    peer: &Arc<DrainingPeerHandle>,
    store: &SessionStore,
    publish_envelopes: &EnvelopePublisher,
    req: OldToNewReq,
) -> OldToNewResp {
    match req {
        OldToNewReq::AppendEvents {
            blobs,
            events,
            interactive,
        } => {
            let res = if interactive && blobs.is_empty() && events.len() == 1 {
                match events.into_iter().next() {
                    Some((sid, ev)) => store.append_interactive_event(sid, ev).await,
                    None => Ok(Vec::new()),
                }
            } else {
                store.append_batch_with_blobs(blobs, events).await
            };
            match res {
                Ok(envs) => {
                    publish_envelopes(&envs);
                    OldToNewResp::Envelopes(envs)
                }
                Err(err) => OldToNewResp::StoreErr(IpcStoreError::from(&err)),
            }
        }
        OldToNewReq::AppendGuarded { batch } => match store.append_guarded(batch).await {
            Ok((envelopes, claims)) => {
                publish_envelopes(&envelopes);
                OldToNewResp::Guarded { envelopes, claims }
            }
            Err(err) => OldToNewResp::StoreErr(IpcStoreError::from(&err)),
        },
        OldToNewReq::PutBundleState {
            bundle,
            scope,
            key,
            value,
            expected_version,
        } => match store
            .put_scoped_bundle_state(&bundle, &scope, &key, &value, expected_version)
            .await
        {
            Ok(entry) => OldToNewResp::BundleState(entry),
            Err(err) => OldToNewResp::StoreErr(IpcStoreError::from(&err)),
        },
        OldToNewReq::DeleteBundleState { bundle, scope, key } => {
            match store
                .delete_scoped_bundle_state(&bundle, &scope, &key)
                .await
            {
                Ok(deleted) => OldToNewResp::Deleted(deleted),
                Err(err) => OldToNewResp::StoreErr(IpcStoreError::from(&err)),
            }
        }
        OldToNewReq::AcquireBundleClaim {
            bundle,
            claim_key,
            owner,
            ttl_ms,
            metadata,
            now_ms,
        } => match store
            .acquire_bundle_claim_at(
                &bundle,
                &claim_key,
                &owner,
                ttl_ms,
                metadata.as_ref(),
                now_ms,
            )
            .await
        {
            Ok(claim) => OldToNewResp::BundleClaim(claim),
            Err(err) => OldToNewResp::StoreErr(IpcStoreError::from(&err)),
        },
        OldToNewReq::RenewBundleClaim {
            claim,
            ttl_ms,
            metadata,
            now_ms,
        } => match store
            .renew_bundle_claim_at(&claim, ttl_ms, metadata.as_ref(), now_ms)
            .await
        {
            Ok(updated) => OldToNewResp::BundleClaim(updated),
            Err(err) => OldToNewResp::StoreErr(IpcStoreError::from(&err)),
        },
        OldToNewReq::ReleaseBundleClaim { claim, now_ms } => {
            match store.release_bundle_claim_at(&claim, now_ms).await {
                Ok(()) => OldToNewResp::Unit,
                Err(err) => OldToNewResp::StoreErr(IpcStoreError::from(&err)),
            }
        }
        OldToNewReq::SavePermission { entry } => match store.save_permission(&entry).await {
            Ok(()) => OldToNewResp::Unit,
            Err(err) => OldToNewResp::StoreErr(IpcStoreError::from(&err)),
        },
        OldToNewReq::RemoveSavedPermission { id } => {
            match store.remove_saved_permission(&id).await {
                Ok(()) => OldToNewResp::Unit,
                Err(err) => OldToNewResp::StoreErr(IpcStoreError::from(&err)),
            }
        }
        OldToNewReq::CloseOpenTurns {
            session,
            cause,
            reason,
        } => match store.close_open_turns(session, cause, &reason).await {
            Ok(envs) => {
                publish_envelopes(&envs);
                OldToNewResp::Envelopes(envs)
            }
            Err(err) => OldToNewResp::StoreErr(IpcStoreError::from(&err)),
        },
        OldToNewReq::PinSessions { sessions } => {
            registry.pin_sessions(peer, &sessions);
            OldToNewResp::Unit
        }
        OldToNewReq::UnpinSessions { sessions } => {
            registry.unpin_sessions(&peer.instance_id, &sessions);
            OldToNewResp::Unit
        }
        OldToNewReq::UnpinPty { pty_id } => {
            registry.unpin_pty(&peer.instance_id, &pty_id);
            OldToNewResp::Unit
        }
        OldToNewReq::DrainComplete => OldToNewResp::Unit,
    }
}

// --- DrainClient (on draining $G_{old}$) ---

/// Handler on draining $G_{old}$ answering control RPCs sent by $G_{new}$.
pub(crate) trait DrainControlHandler: Send + Sync {
    fn cancel_session(&self, session: SessionId) -> BoxFuture<'_, bool>;
    fn unpin_and_reload_session(
        &self,
        session: SessionId,
        force_cancel: bool,
    ) -> BoxFuture<'_, ReloadUnpinResult>;
}

struct DrainPinState {
    sessions: HashSet<SessionId>,
    ptys: HashSet<String>,
}

/// Client side of the drain UDS held by a draining predecessor server ($G_{old}$).
///
/// Implements [`DelegatedWriteTransport`] so $G_{old}$'s `SessionStore` forwards all
/// durable mutations through $G_{new}$'s sole SQLite writer.
pub(crate) struct DrainClient {
    tx: mpsc::UnboundedSender<DrainFrame>,
    next_id: AtomicU64,
    pending_old_reqs: Mutex<HashMap<u64, oneshot::Sender<OldToNewResp>>>,
    pins: Mutex<DrainPinState>,
    drained: Notify,
    in_flight_new_reqs: AtomicUsize,
    completed: AtomicBool,
    disconnected: AtomicBool,
}

struct InFlightControlRpcGuard(Arc<DrainClient>);

impl Drop for InFlightControlRpcGuard {
    fn drop(&mut self) {
        if self.0.in_flight_new_reqs.fetch_sub(1, Ordering::SeqCst) == 1
            && self.0.completed.load(Ordering::SeqCst)
        {
            self.0.drained.notify_waiters();
        }
    }
}

impl DrainClient {
    /// Start the drain client over the committed handoff UDS stream.
    pub(crate) fn start(
        stream: UnixStream,
        initial_sessions: HashSet<SessionId>,
        initial_ptys: HashSet<String>,
        handler: Arc<dyn DrainControlHandler>,
    ) -> Arc<Self> {
        let (mut reader, mut writer) = stream.into_split();
        let (tx, mut rx) = mpsc::unbounded_channel::<DrainFrame>();
        let already_empty = initial_sessions.is_empty() && initial_ptys.is_empty();
        let client = Arc::new(Self {
            tx: tx.clone(),
            next_id: AtomicU64::new(1),
            pending_old_reqs: Mutex::new(HashMap::new()),
            pins: Mutex::new(DrainPinState {
                sessions: initial_sessions,
                ptys: initial_ptys,
            }),
            drained: Notify::new(),
            in_flight_new_reqs: AtomicUsize::new(0),
            disconnected: AtomicBool::new(false),
            completed: AtomicBool::new(already_empty),
        });

        tokio::spawn(async move {
            while let Some(frame) = rx.recv().await {
                if let Err(err) = write_frame(&mut writer, &frame).await {
                    tracing::debug!(%err, "drain client writer closed");
                    break;
                }
            }
        });

        let weak_client = Arc::downgrade(&client);
        tokio::spawn(async move {
            loop {
                let frame: DrainFrame = match read_frame(&mut reader).await {
                    Ok(f) => f,
                    Err(err) => {
                        tracing::debug!(%err, "drain client reader closed");
                        break;
                    }
                };
                let Some(c) = weak_client.upgrade() else {
                    break;
                };
                match frame {
                    DrainFrame::OldResp { id, resp } => {
                        let waiter = c
                            .pending_old_reqs
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .remove(&id);
                        if let Some(waiter) = waiter {
                            let _ = waiter.send(resp);
                        }
                    }
                    DrainFrame::NewReq { id, req } => {
                        c.in_flight_new_reqs.fetch_add(1, Ordering::SeqCst);
                        let guard = InFlightControlRpcGuard(Arc::clone(&c));
                        let h = Arc::clone(&handler);
                        let tx_resp = c.tx.clone();
                        tokio::spawn(async move {
                            let resp = match req {
                                NewToOldReq::CancelSession { session } => {
                                    NewToOldResp::Bool(h.cancel_session(session).await)
                                }
                                NewToOldReq::UnpinAndReloadSession {
                                    session,
                                    force_cancel,
                                } => NewToOldResp::ReloadUnpin(
                                    h.unpin_and_reload_session(session, force_cancel).await,
                                ),
                                NewToOldReq::Ping => NewToOldResp::Unit,
                            };
                            let _ = tx_resp.send(DrainFrame::NewResp { id, resp });
                            drop(guard);
                        });
                    }
                    DrainFrame::OldReq { .. } | DrainFrame::NewResp { .. } => {
                        tracing::warn!("unexpected drain frame direction on client");
                    }
                }
            }
            // Peer closed; fail all pending waiters.
            if let Some(c) = weak_client.upgrade() {
                c.disconnected.store(true, Ordering::Release);
                c.drained.notify_waiters();
                let pending = std::mem::take(
                    &mut *c
                        .pending_old_reqs
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner),
                );
                drop(pending);
            }
        });

        if already_empty {
            client.drained.notify_waiters();
        }
        client
    }

    async fn call_old_to_new(&self, req: OldToNewReq) -> Result<OldToNewResp, StoreError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending_old_reqs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id, tx);
        if self.disconnected.load(Ordering::Acquire)
            || self.tx.send(DrainFrame::OldReq { id, req }).is_err()
        {
            self.pending_old_reqs
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&id);
            return Err(StoreError::StoreDegraded {
                reason: "drain successor write transport disconnected".into(),
            });
        }
        rx.await.map_err(|_| StoreError::StoreDegraded {
            reason: "drain successor write transport closed before reply".into(),
        })
    }

    /// Pin newly spawned subagent session(s) to this draining predecessor and notify $G_{new}$.
    pub(crate) async fn pin_sessions(&self, sessions: Vec<SessionId>) {
        if sessions.is_empty() {
            return;
        }
        {
            let mut pins = self.pins.lock().unwrap_or_else(PoisonError::into_inner);
            for &sid in &sessions {
                pins.sessions.insert(sid);
            }
            self.completed.store(false, Ordering::Release);
        }
        let _ = self
            .call_old_to_new(OldToNewReq::PinSessions { sessions })
            .await;
    }

    /// Unpin finished/reloaded session(s) and wake [`Self::wait_until_drained`] if empty.
    pub(crate) async fn unpin_sessions(&self, sessions: Vec<SessionId>) {
        if sessions.is_empty() {
            return;
        }
        {
            let mut pins = self.pins.lock().unwrap_or_else(PoisonError::into_inner);
            for sid in &sessions {
                pins.sessions.remove(sid);
            }
        }
        let _ = self
            .call_old_to_new(OldToNewReq::UnpinSessions { sessions })
            .await;
        let pins = self.pins.lock().unwrap_or_else(PoisonError::into_inner);
        if pins.sessions.is_empty() && pins.ptys.is_empty() {
            self.completed.store(true, Ordering::SeqCst);
            self.drained.notify_waiters();
        }
    }

    /// Unpin a closed PTY and wake [`Self::wait_until_drained`] if empty.
    pub(crate) async fn unpin_pty(&self, pty_id: String) {
        {
            let mut pins = self.pins.lock().unwrap_or_else(PoisonError::into_inner);
            pins.ptys.remove(&pty_id);
        }
        let _ = self.call_old_to_new(OldToNewReq::UnpinPty { pty_id }).await;
        let pins = self.pins.lock().unwrap_or_else(PoisonError::into_inner);
        if pins.sessions.is_empty() && pins.ptys.is_empty() {
            self.completed.store(true, Ordering::SeqCst);
            self.drained.notify_waiters();
        }
    }

    /// Whether `session` is currently pinned to this draining predecessor.
    #[allow(dead_code)]
    #[must_use]
    pub(crate) fn is_session_pinned(&self, session: SessionId) -> bool {
        self.pins
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .sessions
            .contains(&session)
    }

    /// Current count of pinned sessions + PTYs keeping this predecessor alive.
    #[must_use]
    pub(crate) fn pinned_count(&self) -> usize {
        let pins = self.pins.lock().unwrap_or_else(PoisonError::into_inner);
        pins.sessions.len() + pins.ptys.len()
    }

    /// Snapshot currently pinned session IDs.
    #[allow(dead_code)]
    #[must_use]
    pub(crate) fn pinned_sessions(&self) -> Vec<SessionId> {
        self.pins
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .sessions
            .iter()
            .copied()
            .collect()
    }

    /// Wait until all pinned sessions and PTYs have unpinned and any in-flight
    /// successor control RPC replies have been queued, then send `DrainComplete`.
    pub(crate) async fn wait_until_drained(&self) {
        loop {
            let notified = self.drained.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.disconnected.load(Ordering::Acquire) {
                return;
            }
            if self.completed.load(Ordering::SeqCst)
                && self.in_flight_new_reqs.load(Ordering::SeqCst) == 0
            {
                break;
            }
            notified.await;
        }
        let _ = self.call_old_to_new(OldToNewReq::DrainComplete).await;
    }
}

impl DelegatedWriteTransport for DrainClient {
    fn append_events(
        &self,
        blobs: Vec<(SessionId, String, Vec<u8>)>,
        events: Vec<(SessionId, Event)>,
        interactive: bool,
    ) -> BoxFuture<'_, Result<Vec<Envelope>, StoreError>> {
        Box::pin(async move {
            match self
                .call_old_to_new(OldToNewReq::AppendEvents {
                    blobs,
                    events,
                    interactive,
                })
                .await?
            {
                OldToNewResp::Envelopes(envs) => Ok(envs),
                OldToNewResp::StoreErr(err) => Err(err.into()),
                other => Err(StoreError::StoreDegraded {
                    reason: format!("unexpected AppendEvents reply: {other:?}"),
                }),
            }
        })
    }

    fn append_guarded(
        &self,
        batch: GuardedAppend,
    ) -> BoxFuture<'_, Result<(Vec<Envelope>, Vec<BundleClaim>), StoreError>> {
        Box::pin(async move {
            match self
                .call_old_to_new(OldToNewReq::AppendGuarded { batch })
                .await?
            {
                OldToNewResp::Guarded { envelopes, claims } => Ok((envelopes, claims)),
                OldToNewResp::StoreErr(err) => Err(err.into()),
                other => Err(StoreError::StoreDegraded {
                    reason: format!("unexpected AppendGuarded reply: {other:?}"),
                }),
            }
        })
    }

    fn put_scoped_bundle_state(
        &self,
        bundle: String,
        scope: String,
        key: String,
        value: Vec<u8>,
        expected_version: Option<u64>,
    ) -> BoxFuture<'_, Result<BundleStateEntry, StoreError>> {
        Box::pin(async move {
            match self
                .call_old_to_new(OldToNewReq::PutBundleState {
                    bundle,
                    scope,
                    key,
                    value,
                    expected_version,
                })
                .await?
            {
                OldToNewResp::BundleState(entry) => Ok(entry),
                OldToNewResp::StoreErr(err) => Err(err.into()),
                other => Err(StoreError::StoreDegraded {
                    reason: format!("unexpected PutBundleState reply: {other:?}"),
                }),
            }
        })
    }

    fn delete_scoped_bundle_state(
        &self,
        bundle: String,
        scope: String,
        key: String,
    ) -> BoxFuture<'_, Result<bool, StoreError>> {
        Box::pin(async move {
            match self
                .call_old_to_new(OldToNewReq::DeleteBundleState { bundle, scope, key })
                .await?
            {
                OldToNewResp::Deleted(v) => Ok(v),
                OldToNewResp::StoreErr(err) => Err(err.into()),
                other => Err(StoreError::StoreDegraded {
                    reason: format!("unexpected DeleteBundleState reply: {other:?}"),
                }),
            }
        })
    }

    fn acquire_bundle_claim_at(
        &self,
        bundle: String,
        claim_key: String,
        owner: String,
        ttl_ms: Option<u64>,
        metadata: Option<serde_json::Value>,
        now_ms: i64,
    ) -> BoxFuture<'_, Result<BundleClaim, StoreError>> {
        Box::pin(async move {
            match self
                .call_old_to_new(OldToNewReq::AcquireBundleClaim {
                    bundle,
                    claim_key,
                    owner,
                    ttl_ms,
                    metadata,
                    now_ms,
                })
                .await?
            {
                OldToNewResp::BundleClaim(c) => Ok(c),
                OldToNewResp::StoreErr(err) => Err(err.into()),
                other => Err(StoreError::StoreDegraded {
                    reason: format!("unexpected AcquireBundleClaim reply: {other:?}"),
                }),
            }
        })
    }

    fn renew_bundle_claim_at(
        &self,
        claim: BundleClaim,
        ttl_ms: Option<u64>,
        metadata: Option<serde_json::Value>,
        now_ms: i64,
    ) -> BoxFuture<'_, Result<BundleClaim, StoreError>> {
        Box::pin(async move {
            match self
                .call_old_to_new(OldToNewReq::RenewBundleClaim {
                    claim,
                    ttl_ms,
                    metadata,
                    now_ms,
                })
                .await?
            {
                OldToNewResp::BundleClaim(c) => Ok(c),
                OldToNewResp::StoreErr(err) => Err(err.into()),
                other => Err(StoreError::StoreDegraded {
                    reason: format!("unexpected RenewBundleClaim reply: {other:?}"),
                }),
            }
        })
    }

    fn release_bundle_claim_at(
        &self,
        claim: BundleClaim,
        now_ms: i64,
    ) -> BoxFuture<'_, Result<(), StoreError>> {
        Box::pin(async move {
            match self
                .call_old_to_new(OldToNewReq::ReleaseBundleClaim { claim, now_ms })
                .await?
            {
                OldToNewResp::Unit => Ok(()),
                OldToNewResp::StoreErr(err) => Err(err.into()),
                other => Err(StoreError::StoreDegraded {
                    reason: format!("unexpected ReleaseBundleClaim reply: {other:?}"),
                }),
            }
        })
    }

    fn save_permission(&self, entry: SavedPermission) -> BoxFuture<'_, Result<(), StoreError>> {
        Box::pin(async move {
            match self
                .call_old_to_new(OldToNewReq::SavePermission { entry })
                .await?
            {
                OldToNewResp::Unit => Ok(()),
                OldToNewResp::StoreErr(err) => Err(err.into()),
                other => Err(StoreError::StoreDegraded {
                    reason: format!("unexpected SavePermission reply: {other:?}"),
                }),
            }
        })
    }

    fn remove_saved_permission(&self, id: String) -> BoxFuture<'_, Result<(), StoreError>> {
        Box::pin(async move {
            match self
                .call_old_to_new(OldToNewReq::RemoveSavedPermission { id })
                .await?
            {
                OldToNewResp::Unit => Ok(()),
                OldToNewResp::StoreErr(err) => Err(err.into()),
                other => Err(StoreError::StoreDegraded {
                    reason: format!("unexpected RemoveSavedPermission reply: {other:?}"),
                }),
            }
        })
    }

    fn close_open_turns(
        &self,
        session: SessionId,
        cause: FinishCause,
        reason: String,
    ) -> BoxFuture<'_, Result<Vec<Envelope>, StoreError>> {
        Box::pin(async move {
            match self
                .call_old_to_new(OldToNewReq::CloseOpenTurns {
                    session,
                    cause,
                    reason,
                })
                .await?
            {
                OldToNewResp::Envelopes(envs) => Ok(envs),
                OldToNewResp::StoreErr(err) => Err(err.into()),
                other => Err(StoreError::StoreDegraded {
                    reason: format!("unexpected CloseOpenTurns reply: {other:?}"),
                }),
            }
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use hya_native_v3_wire::domain::{MessageId, OwnerRunId, Role, SessionKind};
    use tokio::net::{TcpListener, TcpStream};

    use super::*;

    struct TestHandler {
        cancelled: Arc<AtomicUsize>,
    }

    impl DrainControlHandler for TestHandler {
        fn cancel_session(&self, _session: SessionId) -> BoxFuture<'_, bool> {
            self.cancelled.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { true })
        }

        fn unpin_and_reload_session(
            &self,
            session: SessionId,
            _force_cancel: bool,
        ) -> BoxFuture<'_, ReloadUnpinResult> {
            Box::pin(async move {
                ReloadUnpinResult {
                    unpinned: true,
                    busy: false,
                    unpinned_sessions: vec![session],
                }
            })
        }
    }

    #[tokio::test]
    async fn control_socket_binds_at_the_unix_address_limit() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        // Exercise the longest legal hashed address on this platform. A
        // temporary name made by appending a suffix would fail to bind.
        let path = (1..)
            .map(|n| dir.path().join("x".repeat(n)).join("0123456789abcdef.sock"))
            .take_while(|p| std::os::unix::net::SocketAddr::from_pathname(p).is_ok())
            .last()
            .unwrap();
        let _listener = bind_control_socket(&path).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let _client = UnixStream::connect(&path).await.unwrap();
    }

    #[tokio::test]
    async fn scm_rights_transfers_live_tcp_listener_fd() {
        let dir = tempfile::tempdir().unwrap();
        let sock_path = dir.path().join("ctl.sock");
        let ctl = bind_control_socket(&sock_path).unwrap();

        let tcp_lis = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = tcp_lis.local_addr().unwrap();

        let server_task = tokio::spawn(async move {
            let (mut s, _) = ctl.accept().await.unwrap();
            verify_peer_uid(&s).unwrap();
            let (req, fds): (ControlRequest, _) = recv_json_with_fds(&mut s, 0).await.unwrap();
            assert!(matches!(req, ControlRequest::Status));
            assert!(fds.is_empty());
            let resp = ControlResponse::Committed;
            send_json_with_fds(&mut s, &resp, &[tcp_lis.as_raw_fd()])
                .await
                .unwrap();
            // As in HandoffCommit, retain the sender's listener until the receiver
            // owns its copy. Closing it in transit can cause early EOF on macOS.
            tcp_lis
        });

        let mut client = UnixStream::connect(&sock_path).await.unwrap();
        send_json_with_fds(&mut client, &ControlRequest::Status, &[])
            .await
            .unwrap();
        let (resp, mut fds): (ControlResponse, _) =
            recv_json_with_fds(&mut client, 4).await.unwrap();
        assert!(matches!(resp, ControlResponse::Committed));
        assert_eq!(fds.len(), 1);

        // Drop the original after adoption, before any client connects.
        let adopted = owned_fd_to_tcp_listener(fds.pop().unwrap()).unwrap();
        drop(server_task.await.unwrap());
        assert_eq!(adopted.local_addr().unwrap(), addr);

        let connect_task = tokio::spawn(async move {
            let mut conn = TcpStream::connect(addr).await.unwrap();
            conn.write_all(b"ping").await.unwrap();
        });
        let (mut accepted, _) = adopted.accept().await.unwrap();
        let mut buf = [0u8; 4];
        accepted.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"ping");
        connect_task.await.unwrap();
    }

    #[tokio::test]
    async fn drain_client_wakes_on_successor_eof_with_pins() {
        let (server, stream) = UnixStream::pair().unwrap();
        let client = DrainClient::start(
            stream,
            HashSet::from([SessionId::new()]),
            HashSet::new(),
            Arc::new(TestHandler {
                cancelled: Arc::default(),
            }),
        );
        drop(server);
        tokio::time::timeout(Duration::from_secs(2), client.wait_until_drained())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn drain_ipc_delegates_writes_routes_control_and_recovers_on_crash() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("drain.db");
        let db_str = db.to_str().unwrap();

        let old_owner = OwnerRunId::new();
        let old_store = SessionStore::connect_runtime(db_str).await.unwrap();
        old_store.claim_runtime_owner(old_owner).unwrap();

        let pinned = SessionId::new();
        let orphan = SessionId::new();
        for sid in [pinned, orphan] {
            old_store
                .append_events(
                    sid,
                    vec![
                        Event::SessionCreated {
                            session: sid,
                            parent: None,
                            project: None,
                            kind: SessionKind::Project,
                            agent: "build".into(),
                            model: "fake".into(),
                            workdir: "/tmp".into(),
                        },
                        Event::MessageStarted {
                            session: sid,
                            message: MessageId::new(),
                            role: Role::Assistant,
                            agent: None,
                            model: None,
                        },
                    ],
                )
                .await
                .unwrap();
        }

        // Quiesce old writer and hand off to new_store.
        let guard = old_store.quiesce_for_handoff(old_owner).await.unwrap();
        let new_owner = OwnerRunId::new();
        let new_store = SessionStore::connect_runtime_handoff(db_str).await.unwrap();
        new_store.claim_runtime_owner(new_owner).unwrap();

        let (s_new, s_old) = UnixStream::pair().unwrap();
        let published = Arc::new(AtomicUsize::new(0));
        let pub_clone = Arc::clone(&published);
        let publisher: EnvelopePublisher = Arc::new(move |envs| {
            pub_clone.fetch_add(envs.len(), Ordering::SeqCst);
        });

        let peers = Arc::new(DrainingPeers::new());
        assert!(peers.peer_for_session(pinned).is_none());
        peers.attach_peer(
            s_new,
            "inst-old".into(),
            "http://127.0.0.1:45555".into(),
            vec![pinned, orphan],
            Vec::new(),
            new_store.clone(),
            Arc::clone(&publisher),
        );

        let cancelled = Arc::new(AtomicUsize::new(0));
        let drain_client = DrainClient::start(
            s_old,
            HashSet::from([pinned, orphan]),
            HashSet::new(),
            Arc::new(TestHandler {
                cancelled: Arc::clone(&cancelled),
            }),
        );
        guard
            .commit(Arc::clone(&drain_client) as Arc<dyn DelegatedWriteTransport>)
            .await;

        // Abort while a delegated request is buffered on the suspended socket.
        let suspended = peers.suspend_for_handoff().await;
        assert_eq!(suspended.len(), 1);
        let rollback = new_store.quiesce_for_handoff(new_owner).await.unwrap();
        {
            let title = Event::SessionTitled {
                session: pinned,
                title: "during abort".into(),
            };
            let write = old_store.append_event(pinned, &title);
            tokio::pin!(write);
            assert!(
                tokio::time::timeout(Duration::from_millis(20), &mut write)
                    .await
                    .is_err()
            );
            rollback.abort().unwrap();

            peers.attach_inherited(suspended, &new_store, &publisher);
            tokio::time::timeout(Duration::from_secs(2), write)
                .await
                .unwrap()
                .unwrap();
        }
        let handle = peers.peer_for_session(pinned).unwrap();

        // Delegated write from old_store commits in new_store and publishes to EventBus hook.
        let (seq, _) = old_store
            .append_event(
                pinned,
                &Event::SessionTitled {
                    session: pinned,
                    title: "delegated over uds".into(),
                },
            )
            .await
            .unwrap();
        assert!(seq.0 > 0);
        assert!(published.load(Ordering::SeqCst) >= 1);

        // Control RPC from new -> old works.
        assert!(handle.cancel_session(pinned).await.unwrap());
        assert_eq!(cancelled.load(Ordering::SeqCst), 1);

        // Subagent pin propagation works.
        let child = SessionId::new();
        drain_client.pin_sessions(vec![child]).await;
        assert!(peers.peer_for_session(child).is_some());

        // Unpin pinned & child, then drop drain_client WITHOUT DrainComplete to simulate crash of old!
        drain_client.unpin_sessions(vec![pinned, child]).await;
        assert!(peers.peer_for_session(pinned).is_none());
        assert!(peers.peer_for_session(orphan).is_some());

        drop(old_store);
        drop(drain_client);

        // Wait briefly for new's drain reader to detect EOF and close open turn on `orphan`.
        for _ in 0..50 {
            if peers.peer_for_session(orphan).is_none() {
                let proj = new_store.read_projection(orphan).await.unwrap();
                if proj.session.messages.iter().all(|m| m.finish.is_some()) {
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(peers.peer_for_session(orphan).is_none());
        let orphan_proj = new_store.read_projection(orphan).await.unwrap();
        assert!(
            orphan_proj
                .session
                .messages
                .iter()
                .all(|m| m.finish.is_some())
        );
    }

    #[test]
    fn protocol_and_capability_negotiation_matrix() {
        // Legacy v1 peer (no min/max) negotiates v1.
        assert_eq!(negotiate_protocol_version(1, None, None), Some(1));
        // Modern v1..=2 peer negotiates highest common (2).
        assert_eq!(negotiate_protocol_version(1, Some(1), Some(2)), Some(2));
        // Future v2..=5 peer still overlaps at 2.
        assert_eq!(negotiate_protocol_version(2, Some(2), Some(5)), Some(2));
        // Future v3..=4 peer has no overlap -> None.
        assert_eq!(negotiate_protocol_version(3, Some(3), Some(4)), None);
        // Legacy v0 peer has no overlap -> None.
        assert_eq!(negotiate_protocol_version(0, None, None), None);

        let caps = negotiate_capabilities(&[
            "update_freeze".into(),
            "future_unknown_cap".into(),
            "tui_web_build_id".into(),
            "update_freeze".into(),
        ]);
        assert_eq!(caps, vec!["update_freeze", "tui_web_build_id"]);
    }

    #[test]
    fn wire_types_tolerate_legacy_and_future_fields() {
        // Legacy v1 HandoffPrepare without new negotiation/migration/web-build fields.
        let legacy_prepare = r#"{
            "type": "handoff_prepare",
            "protocol_version": 1,
            "schema_version": 8,
            "successor_pid": 42,
            "successor_version": "0.64.0",
            "successor_instance_id": "inst-legacy",
            "successor_generation": 2,
            "successor_tui_build_id": "0.64.0-123"
        }"#;
        let parsed: ControlRequest = serde_json::from_str(legacy_prepare).unwrap();
        match parsed {
            ControlRequest::HandoffPrepare {
                protocol_version,
                min_protocol_version,
                max_protocol_version,
                event_codec_version,
                migration_class,
                successor_tui_web_build_id,
                capabilities,
                ..
            } => {
                assert_eq!(protocol_version, 1);
                assert_eq!(min_protocol_version, None);
                assert_eq!(max_protocol_version, None);
                assert_eq!(event_codec_version, 1);
                assert_eq!(migration_class, MigrationCompat::OnlineAdditive);
                assert!(successor_tui_web_build_id.is_empty());
                assert!(capabilities.is_empty());
            }
            other => panic!("unexpected parsed request: {other:?}"),
        }

        // Future peer sending extra unknown fields on HandoffPayload, InheritedDrainPeer,
        // RelayHandoffState, and ControlResponse::Status / HandoffAccepted.
        let future_accepted = r#"{
            "type": "handoff_accepted",
            "fd_kinds": [{"kind": "main_listener"}],
            "payload": {
                "db": "/tmp/a.db",
                "mainUrl": "http://127.0.0.1:1234",
                "oldInstanceId": "inst-1",
                "oldGeneration": 1,
                "drainUrl": "http://127.0.0.1:5678",
                "allowHosts": [],
                "pinnedSessions": [],
                "pinnedPtys": [],
                "relay": {
                    "proxyUrl": "https://relay.example",
                    "transport": "ws",
                    "ephemeral": true,
                    "futureRelayField": 123
                },
                "inheritedPeers": [{
                    "instanceId": "inst-0",
                    "drainUrl": "http://127.0.0.1:5000",
                    "futurePeerField": "ok"
                }],
                "futurePayloadField": true
            },
            "futureAcceptedField": "ignored"
        }"#;
        let accepted: ControlResponse = serde_json::from_str(future_accepted).unwrap();
        match accepted {
            ControlResponse::HandoffAccepted {
                negotiated_protocol_version,
                negotiated_capabilities,
                payload,
                ..
            } => {
                assert_eq!(negotiated_protocol_version, 1);
                assert!(negotiated_capabilities.is_empty());
                assert_eq!(payload.old_event_codec_version, 1);
                assert_eq!(payload.inherited_peers.len(), 1);
                assert!(payload.relay.as_ref().is_some_and(|r| r.ephemeral));
            }
            other => panic!("unexpected response: {other:?}"),
        }

        let legacy_status = r#"{
            "type": "status",
            "pid": 100,
            "instance_id": "inst-s",
            "version": "0.64.0",
            "generation": 3,
            "draining": false,
            "pinned_sessions": 0
        }"#;
        let status: ControlResponse = serde_json::from_str(legacy_status).unwrap();
        match status {
            ControlResponse::Status {
                update_frozen,
                event_codec_version,
                schema_version,
                tui_web_build_id,
                capabilities,
                ..
            } => {
                assert!(!update_frozen);
                assert_eq!(event_codec_version, 1);
                assert_eq!(schema_version, 0);
                assert!(tui_web_build_id.is_empty());
                assert!(capabilities.is_empty());
            }
            other => panic!("unexpected status: {other:?}"),
        }

        // UpdateFreeze default TTL.
        let freeze: ControlRequest = serde_json::from_str(r#"{"type":"update_freeze"}"#).unwrap();
        assert!(matches!(
            freeze,
            ControlRequest::UpdateFreeze {
                ttl_secs: DEFAULT_UPDATE_FREEZE_TTL_SECS
            }
        ));
    }

    struct UnpinningCancelHandler {
        client: std::sync::OnceLock<Arc<DrainClient>>,
    }

    impl DrainControlHandler for UnpinningCancelHandler {
        fn cancel_session(&self, session: SessionId) -> BoxFuture<'_, bool> {
            Box::pin(async move {
                if let Some(c) = self.client.get() {
                    c.unpin_sessions(vec![session]).await;
                }
                // Deliberately yield/sleep AFTER unpinning the last session so `wait_until_drained`
                // would race ahead and send `DrainComplete` if in-flight control RPCs weren't gated.
                tokio::time::sleep(Duration::from_millis(25)).await;
                true
            })
        }

        fn unpin_and_reload_session(
            &self,
            session: SessionId,
            _force_cancel: bool,
        ) -> BoxFuture<'_, ReloadUnpinResult> {
            Box::pin(async move {
                if let Some(c) = self.client.get() {
                    c.unpin_sessions(vec![session]).await;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
                ReloadUnpinResult {
                    unpinned: true,
                    busy: false,
                    unpinned_sessions: vec![session],
                }
            })
        }
    }

    #[tokio::test]
    async fn drain_client_flushes_in_flight_cancel_before_drain_complete_and_clean_drain_falls_back()
     {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("drain-race.db");
        let store = SessionStore::connect_runtime(db.to_str().unwrap())
            .await
            .unwrap();
        let publisher: EnvelopePublisher = Arc::new(|_| {});

        // Case 1: cancel_session unpins the last pinned session and pauses before returning.
        // Predecessor MUST flush NewToOldResp(Bool(true)) BEFORE sending DrainComplete.
        let sid = SessionId::new();
        let (s_new, s_old) = UnixStream::pair().unwrap();
        let peers = Arc::new(DrainingPeers::new());
        let handle = peers.attach_peer(
            s_new,
            "inst-race-1".into(),
            "http://127.0.0.1:45556".into(),
            vec![sid],
            Vec::new(),
            store.clone(),
            Arc::clone(&publisher),
        );
        let handler = Arc::new(UnpinningCancelHandler {
            client: std::sync::OnceLock::new(),
        });
        let drain_client = DrainClient::start(
            s_old,
            HashSet::from([sid]),
            HashSet::new(),
            Arc::clone(&handler) as Arc<dyn DrainControlHandler>,
        );
        let _ = handler.client.set(Arc::clone(&drain_client));

        let drain_task = {
            let c = Arc::clone(&drain_client);
            tokio::spawn(async move { c.wait_until_drained().await })
        };

        let cancelled = handle.cancel_session(sid).await.unwrap();
        assert!(
            cancelled,
            "in-flight CancelSession must receive true before DrainComplete"
        );
        tokio::time::timeout(Duration::from_secs(2), drain_task)
            .await
            .unwrap()
            .unwrap();

        // Case 2: Once a peer has cleanly drained, a racing late cancel/reload call on the handle
        // resolves cleanly (Ok(false) / Ok(unpinned=true)) instead of returning an unavailable error.
        let late_cancel = handle.cancel_session(sid).await.unwrap();
        assert!(!late_cancel);
        let late_reload = handle.unpin_and_reload_session(sid, false).await.unwrap();
        assert!(late_reload.unpinned && !late_reload.busy);
    }
}
