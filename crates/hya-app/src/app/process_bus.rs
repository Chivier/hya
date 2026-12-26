//! Bidirectional `ProcessBus` v2 host integration:
//! - Outbound JS -> host `bus/discover`, `bus/invoke`, `bus/invoke_next`, and `bus/stream_open`
//! - Inbound host -> JS `bus/invoke` (`Endpoint`) and `bus/stream_open` (`StreamEndpoint`)
//! - Bidirectional `1..=16` bus status <-> `JsonRpcError` mapping and lossless payload codec

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::{
    Arc, Weak,
    atomic::{AtomicU64, Ordering},
};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use futures::future::BoxFuture;
use hya_domain::domain::{
    SessionId,
    bundle::{ApiMethod, ApiScope},
    bus_mount::{CapabilitySpecDecl, MountExportDecl, MountPoint, SystemMountKind},
    tool_error::{FailureKind, ToolFailure},
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::app::bus_bridge;
use crate::app::host_runtime::AppHostRuntime;
use crate::engine::hya_bus::{
    self as bus, CallContext, Endpoint, Error, LayerReply, MountHandler, Offer, Reply, Spec,
    StreamEndpoint, StreamHandler, StreamLimits, StreamPeer, StreamRequest, StreamTarget,
};
use crate::engine::mount_table::{
    ExecutionMode, MountNode, MountStatus, ResolvedExclusiveStack, ResolvedMount,
};
use crate::engine::{BundleApiCall, SourceApis};
use crate::plugin::messages::{
    BusDiscoverParams, BusDiscoverResult, BusInvokeNextParams, BusInvokeParams, BusInvokeReply,
    BusInvokeResult, BusMatchWire, BusSpecWire, BusStreamOpenParams, BusStreamOpenResult,
    DEFAULT_BUS_STREAM_CREDIT_WINDOW, METHOD_BUS_DISCOVER, METHOD_BUS_INVOKE,
    METHOD_BUS_INVOKE_NEXT, METHOD_BUS_STREAM_OPEN,
};
use crate::plugin::protocol::{JsonRpcError, codes};
use crate::plugin::{
    BUS_STREAM_RECORD_BYTES, BusCallLayer, BusCallScope, BusReverseHandler, PluginClient,
    PluginConn, PluginError, ProcessBusFrame, monotonic_ns,
};
use crate::tool::NextToolError;
use crate::tool::host_runtime::{BundleApiInvocation, HostError, ports::ExtensionDispatch as _};

/// Canonical hya-bus / gRPC status codes (`1..=16`).
pub(crate) const STATUS_CANCELLED: u32 = 1;
pub(crate) const STATUS_UNKNOWN: u32 = 2;
pub(crate) const STATUS_INVALID_ARGUMENT: u32 = 3;
pub(crate) const STATUS_DEADLINE_EXCEEDED: u32 = 4;
pub(crate) const STATUS_NOT_FOUND: u32 = 5;
pub(crate) const STATUS_ALREADY_EXISTS: u32 = 6;
pub(crate) const STATUS_PERMISSION_DENIED: u32 = 7;
pub(crate) const STATUS_RESOURCE_EXHAUSTED: u32 = 8;
pub(crate) const STATUS_FAILED_PRECONDITION: u32 = 9;
pub(crate) const STATUS_ABORTED: u32 = 10;
pub(crate) const STATUS_OUT_OF_RANGE: u32 = 11;
pub(crate) const STATUS_UNIMPLEMENTED: u32 = 12;
pub(crate) const STATUS_INTERNAL: u32 = 13;
pub(crate) const STATUS_UNAVAILABLE: u32 = 14;
pub(crate) const STATUS_DATA_LOSS: u32 = 15;
pub(crate) const STATUS_UNAUTHENTICATED: u32 = 16;

#[cfg(all(unix, feature = "native-v3"))]
const _: () = {
    use hya_native_v3_wire::ffi;
    assert!(STATUS_CANCELLED == ffi::STATUS_CANCELLED);
    assert!(STATUS_UNKNOWN == ffi::STATUS_UNKNOWN);
    assert!(STATUS_INVALID_ARGUMENT == ffi::STATUS_INVALID_ARGUMENT);
    assert!(STATUS_DEADLINE_EXCEEDED == ffi::STATUS_DEADLINE_EXCEEDED);
    assert!(STATUS_NOT_FOUND == ffi::STATUS_NOT_FOUND);
    assert!(STATUS_ALREADY_EXISTS == ffi::STATUS_ALREADY_EXISTS);
    assert!(STATUS_PERMISSION_DENIED == ffi::STATUS_PERMISSION_DENIED);
    assert!(STATUS_RESOURCE_EXHAUSTED == ffi::STATUS_RESOURCE_EXHAUSTED);
    assert!(STATUS_FAILED_PRECONDITION == ffi::STATUS_FAILED_PRECONDITION);
    assert!(STATUS_ABORTED == ffi::STATUS_ABORTED);
    assert!(STATUS_OUT_OF_RANGE == ffi::STATUS_OUT_OF_RANGE);
    assert!(STATUS_UNIMPLEMENTED == ffi::STATUS_UNIMPLEMENTED);
    assert!(STATUS_INTERNAL == ffi::STATUS_INTERNAL);
    assert!(STATUS_UNAVAILABLE == ffi::STATUS_UNAVAILABLE);
    assert!(STATUS_DATA_LOSS == ffi::STATUS_DATA_LOSS);
    assert!(STATUS_UNAUTHENTICATED == ffi::STATUS_UNAUTHENTICATED);
};

#[cfg(all(unix, feature = "native-v3"))]
const CONDUIT_HEADER_BYTES: u64 = size_of::<hya_native_v3_wire::ffi::ConduitRecordHeader>() as u64;
#[cfg(not(all(unix, feature = "native-v3")))]
const CONDUIT_HEADER_BYTES: u64 = 64;

const ACCEPT_TIMEOUT: Duration = Duration::from_secs(30);
const INVOKE_TIMEOUT: Duration = Duration::from_secs(30);

/// High bit separates JS process bus instance IDs from native `bus.id()` values.
static NEXT_PROCESS_BUS_INSTANCE: AtomicU64 = AtomicU64::new(1);
static NEXT_PROCESS_STREAM_ID: AtomicU64 = AtomicU64::new(1);

/// Allocate a unique non-zero bus instance ID for one JS `mode: process` bundle generation.
#[must_use]
pub(crate) fn next_process_bus_instance() -> u64 {
    (1u64 << 63) | NEXT_PROCESS_BUS_INSTANCE.fetch_add(1, Ordering::Relaxed)
}

/// Whether `instance_id` belongs to a JS `mode: process` bundle generation.
#[must_use]
pub(crate) const fn is_process_bus_instance(instance_id: u64) -> bool {
    (instance_id & (1u64 << 63)) != 0
}

fn next_stream_id() -> u64 {
    (1u64 << 63) | NEXT_PROCESS_STREAM_ID.fetch_add(1, Ordering::Relaxed)
}

#[must_use]
pub(crate) fn status_name(code: u32) -> &'static str {
    match code {
        STATUS_CANCELLED => "CANCELLED",
        STATUS_UNKNOWN => "UNKNOWN",
        STATUS_INVALID_ARGUMENT => "INVALID_ARGUMENT",
        STATUS_DEADLINE_EXCEEDED => "DEADLINE_EXCEEDED",
        STATUS_NOT_FOUND => "NOT_FOUND",
        STATUS_ALREADY_EXISTS => "ALREADY_EXISTS",
        STATUS_PERMISSION_DENIED => "PERMISSION_DENIED",
        STATUS_RESOURCE_EXHAUSTED => "RESOURCE_EXHAUSTED",
        STATUS_FAILED_PRECONDITION => "FAILED_PRECONDITION",
        STATUS_ABORTED => "ABORTED",
        STATUS_OUT_OF_RANGE => "OUT_OF_RANGE",
        STATUS_UNIMPLEMENTED => "UNIMPLEMENTED",
        STATUS_INTERNAL => "INTERNAL",
        STATUS_UNAVAILABLE => "UNAVAILABLE",
        STATUS_DATA_LOSS => "DATA_LOSS",
        STATUS_UNAUTHENTICATED => "UNAUTHENTICATED",
        _ => "UNKNOWN",
    }
}

#[must_use]
pub(crate) fn status_rpc_code(code: u32) -> i64 {
    match code {
        STATUS_CANCELLED => -32004,
        STATUS_UNKNOWN | STATUS_INTERNAL => codes::INTERNAL_ERROR,
        STATUS_INVALID_ARGUMENT => codes::INVALID_PARAMS,
        STATUS_DEADLINE_EXCEEDED => -32005,
        STATUS_NOT_FOUND => -32006,
        STATUS_ALREADY_EXISTS => -32007,
        STATUS_PERMISSION_DENIED => codes::PERMISSION_DENIED,
        STATUS_RESOURCE_EXHAUSTED => -32008,
        STATUS_FAILED_PRECONDITION => -32009,
        STATUS_ABORTED => -32010,
        STATUS_OUT_OF_RANGE => -32011,
        STATUS_UNIMPLEMENTED => codes::METHOD_NOT_FOUND,
        STATUS_UNAVAILABLE => -32014,
        STATUS_DATA_LOSS => -32015,
        STATUS_UNAUTHENTICATED => -32016,
        _ => codes::INTERNAL_ERROR,
    }
}

pub(crate) fn rpc_error(bus_status: u32, message: impl Into<String>) -> JsonRpcError {
    JsonRpcError {
        code: status_rpc_code(bus_status),
        message: message.into(),
        data: Some(json!({
            "bus_status": bus_status,
            "status_name": status_name(bus_status),
        })),
    }
}

fn bus_error_status(error: &Error) -> u32 {
    match error {
        Error::Invalid => STATUS_INVALID_ARGUMENT,
        Error::Limit => STATUS_RESOURCE_EXHAUSTED,
        Error::Missing => STATUS_NOT_FOUND,
        Error::Incompatible | Error::Ambiguous | Error::Conflict | Error::Refused => {
            STATUS_FAILED_PRECONDITION
        }
        Error::Unsupported => STATUS_UNIMPLEMENTED,
        Error::Denied => STATUS_PERMISSION_DENIED,
        Error::Unavailable => STATUS_UNAVAILABLE,
        Error::Cancelled => STATUS_CANCELLED,
        Error::Deadline => STATUS_DEADLINE_EXCEEDED,
        Error::BadReply | Error::PureEvents => STATUS_DATA_LOSS,
        Error::Provider(code) => *code,
    }
}

fn bus_error_to_rpc(error: Error) -> JsonRpcError {
    rpc_error(bus_error_status(&error), error.to_string())
}

fn plugin_error_to_bus(error: PluginError, is_stream_open: bool) -> Error {
    match error {
        PluginError::Rpc { code, data, .. } => {
            if let Some(status) = data
                .as_ref()
                .and_then(|d| d.get("bus_status"))
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok())
                .filter(|&s| (STATUS_CANCELLED..=STATUS_UNAUTHENTICATED).contains(&s))
            {
                return Error::Provider(status);
            }
            match code {
                c if c == codes::METHOD_NOT_FOUND => Error::Unsupported,
                c if c == codes::INVALID_PARAMS => Error::Invalid,
                c if c == codes::PERMISSION_DENIED => Error::Denied,
                _ if is_stream_open => Error::Refused,
                c if c == codes::INTERNAL_ERROR => Error::Provider(STATUS_INTERNAL),
                _ => Error::Refused,
            }
        }
        PluginError::Timeout { .. } => Error::Deadline,
        PluginError::Json(_) => Error::BadReply,
        _ => Error::Unavailable,
    }
}

fn failure_status(failure: &ToolFailure) -> u32 {
    match failure.kind() {
        FailureKind::Cancelled => STATUS_CANCELLED,
        FailureKind::Input => STATUS_INVALID_ARGUMENT,
        FailureKind::Permission => STATUS_PERMISSION_DENIED,
        FailureKind::Overloaded => STATUS_RESOURCE_EXHAUSTED,
        FailureKind::Conflict => STATUS_FAILED_PRECONDITION,
        FailureKind::Timeout => STATUS_DEADLINE_EXCEEDED,
        _ => STATUS_INTERNAL,
    }
}

fn host_error_status(err: &HostError) -> u32 {
    match err {
        HostError::NotFound(_) => STATUS_NOT_FOUND,
        HostError::InvalidInput(_) => STATUS_INVALID_ARGUMENT,
        HostError::PermissionDenied(_) => STATUS_PERMISSION_DENIED,
        HostError::Unavailable(_) => STATUS_UNAVAILABLE,
        HostError::Cancelled => STATUS_CANCELLED,
        HostError::Conflict(_) => STATUS_ABORTED,
        HostError::StaleClaim(_) => STATUS_FAILED_PRECONDITION,
        HostError::Storage(_) | HostError::Internal(_) => STATUS_INTERNAL,
    }
}

/// Decode a JS `ProcessBus` v2 payload (`payload_base64` wins over JSON `payload`;
/// absent both produces empty bytes, explicit JSON `null` encodes as `b"null"`).
pub(crate) fn decode_payload(
    payload: &Option<Value>,
    payload_base64: Option<&str>,
) -> Result<Vec<u8>, JsonRpcError> {
    if let Some(b64) = payload_base64 {
        return base64::engine::general_purpose::STANDARD
            .decode(b64.as_bytes())
            .map_err(|e| {
                rpc_error(
                    STATUS_INVALID_ARGUMENT,
                    format!("invalid payload_base64: {e}"),
                )
            });
    }
    match payload {
        Some(value) => serde_json::to_vec(value).map_err(|e| {
            rpc_error(
                STATUS_INVALID_ARGUMENT,
                format!("invalid JSON payload: {e}"),
            )
        }),
        None => Ok(Vec::new()),
    }
}

/// Encode raw bytes for JS `ProcessBus` v2: valid UTF-8 JSON populates `payload`,
/// empty bytes omit both fields, and arbitrary binary round-trips via `payload_base64`.
#[must_use]
pub(crate) fn encode_payload(bytes: &[u8]) -> (Option<Value>, Option<String>) {
    if bytes.is_empty() {
        return (None, None);
    }
    if let Ok(value) = serde_json::from_slice::<Value>(bytes) {
        return (Some(value), None);
    }
    (
        None,
        Some(base64::engine::general_purpose::STANDARD.encode(bytes)),
    )
}

fn spec_from_wire(wire: BusSpecWire) -> Result<Spec, Error> {
    let hex_sha = wire.schema_sha256.as_deref().ok_or(Error::Invalid)?;
    let mut schema_sha256 = [0u8; 32];
    hex::decode_to_slice(hex_sha, &mut schema_sha256).map_err(|_| Error::Invalid)?;
    let spec = Spec {
        namespace: wire.namespace,
        operation: wire.operation,
        major: wire.major,
        revision: wire.revision,
        schema_sha256,
    };
    spec.validate()?;
    Ok(spec)
}

fn spec_to_wire(spec: Spec) -> BusSpecWire {
    BusSpecWire {
        namespace: spec.namespace,
        operation: spec.operation,
        major: spec.major,
        revision: spec.revision,
        schema_sha256: Some(hex::encode(spec.schema_sha256)),
    }
}

fn spec_from_decl(decl: &CapabilitySpecDecl) -> Option<Spec> {
    let mut schema_sha256 = [0u8; 32];
    hex::decode_to_slice(decl.schema_sha256.as_deref()?, &mut schema_sha256).ok()?;
    let spec = Spec {
        namespace: decl.namespace.clone(),
        operation: decl.operation.clone(),
        major: decl.major,
        revision: decl.revision?,
        schema_sha256,
    };
    spec.validate().ok()?;
    Some(spec)
}

/// Frame credit advertised to a JS `ProcessBus` v2 peer (up to 64 frames in flight).
#[must_use]
pub(crate) fn process_frame_credit(limits: &StreamLimits) -> u32 {
    limits
        .total_records
        .clamp(1, DEFAULT_BUS_STREAM_CREDIT_WINDOW as usize) as u32
}

/// Byte credit advertised to a JS `ProcessBus` v2 peer, bounding in-flight bytes.
#[must_use]
pub(crate) fn process_byte_credit(limits: &StreamLimits) -> u64 {
    limits.total_bytes
}

/// Maximum single-frame payload bytes permitted for a process stream.
#[must_use]
pub(crate) fn process_record_bytes(limits: &StreamLimits) -> usize {
    limits
        .session_bytes
        .saturating_sub(CONDUIT_HEADER_BYTES)
        .min(BUS_STREAM_RECORD_BYTES as u64) as usize
}

/// Clamp peer-advertised initial send credits on caller-initiated `bus/stream_open`
/// so an untrusted peer cannot bypass the host's 64-frame or byte-window bounds.
/// Preserves `None` for legacy frame-only peers.
#[must_use]
pub(crate) fn clamp_peer_stream_credits(
    initial_credit: u32,
    initial_byte_credit: Option<u64>,
    host_byte_window: u64,
) -> (u32, Option<u64>) {
    let frame_credit = initial_credit.clamp(1, DEFAULT_BUS_STREAM_CREDIT_WINDOW);
    let byte_credit = initial_byte_credit.map(|b| b.clamp(1, host_byte_window.max(1)));
    (frame_credit, byte_credit)
}

/// Build validated `StreamLimits` for a JS caller's `bus/stream_open` request.
#[must_use]
pub(crate) fn process_stream_limits(
    initial_byte_credit: Option<u64>,
    initial_credit: u32,
) -> StreamLimits {
    const DEFAULT_SESSION_BYTES: u64 = 1024 * 1024;
    const MAX_SESSION_BYTES: u64 = 16 * DEFAULT_SESSION_BYTES;
    const DEFAULT_SESSION_RECORDS: u32 = 256;
    const MAX_SESSION_RECORDS: u32 = 4096;

    let (session_bytes, total_bytes) = match initial_byte_credit.filter(|&b| b > 0) {
        Some(req_total) => {
            let total = req_total.clamp(2 * 1024, 4 * MAX_SESSION_BYTES);
            let session = (total / 2).clamp(1024, MAX_SESSION_BYTES);
            (session, total.max(2 * session))
        }
        None => (DEFAULT_SESSION_BYTES, 2 * DEFAULT_SESSION_BYTES),
    };
    let (session_records, total_records) = if initial_credit > 0 {
        let total = u64::from(initial_credit)
            .saturating_mul(2)
            .clamp(32, u64::from(4 * MAX_SESSION_RECORDS)) as usize;
        let session = (total / 2).clamp(16, MAX_SESSION_RECORDS as usize);
        (session, total.max(2 * session))
    } else {
        (
            DEFAULT_SESSION_RECORDS as usize,
            (2 * DEFAULT_SESSION_RECORDS) as usize,
        )
    };
    StreamLimits {
        delivery_class: 1,
        session_bytes,
        total_bytes,
        session_records,
        total_records,
    }
}

fn call_budget(deadline_mono_ns: u64, default_timeout: Duration) -> Result<Duration, Error> {
    if deadline_mono_ns == 0 {
        return Ok(default_timeout);
    }
    let now = monotonic_ns();
    if now >= deadline_mono_ns {
        return Err(Error::Deadline);
    }
    Ok(Duration::from_nanos(deadline_mono_ns - now).min(default_timeout))
}

/// Whether a mount point is a callable exclusive system mount (excluding tools,
/// hooks, and static declarative resource domains).
fn is_callable_system_mount(point: &str) -> bool {
    matches!(
        MountPoint::parse(point),
        Ok(MountPoint::System {
            kind: SystemMountKind::Api
                | SystemMountKind::Driver
                | SystemMountKind::Uri
                | SystemMountKind::Provider
                | SystemMountKind::OAuth
                | SystemMountKind::Reducer,
            ..
        })
    )
}

fn is_tool(point: &str) -> bool {
    matches!(
        MountPoint::parse(point),
        Ok(MountPoint::System {
            kind: SystemMountKind::Tool,
            ..
        })
    )
}

/// Registered bus endpoints for one JS `mode: process` bundle.
#[derive(Default)]
pub(crate) struct ProcessOffers {
    pub(crate) contracts: Vec<Offer>,
    pub(crate) mounts: Vec<MountHandler>,
    pub(crate) streams: Vec<StreamHandler>,
}

struct ProcessEndpoint {
    conn: Weak<PluginConn>,
    mode: ExecutionMode,
}

/// Build `Offer`, `MountHandler`, and `StreamHandler` registrations for a JS
/// `mode: process` connection from its declared and runtime mount nodes.
pub(crate) fn process_endpoints(
    conn: &Arc<PluginConn>,
    declared: &[MountExportDecl],
    nodes: &[MountNode],
) -> ProcessOffers {
    let mut out = ProcessOffers::default();
    let mut seen_contracts = std::collections::HashSet::new();
    let mut seen_mounts = std::collections::HashSet::new();
    let mut seen_streams = std::collections::HashSet::new();

    for node in nodes {
        let endpoint = Arc::new(ProcessEndpoint {
            conn: Arc::downgrade(conn),
            mode: node.mode,
        });
        let spec = conn
            .contributions()
            .mounts
            .iter()
            .find(|m| m.point.canonical() == node.point)
            .and_then(|m| m.contract.as_ref())
            .or_else(|| {
                declared
                    .iter()
                    .find(|d| d.point.canonical() == node.point)?
                    .contract
                    .as_ref()
            })
            .and_then(spec_from_decl);

        if matches!(
            MountPoint::parse(&node.point),
            Ok(MountPoint::Contract { .. })
        ) && let Some(spec_val) = spec.clone()
            && seen_contracts.insert((
                spec_val.namespace.clone(),
                spec_val.operation.clone(),
                spec_val.major,
                spec_val.revision,
            ))
        {
            out.contracts.push(Offer {
                spec: spec_val,
                endpoint: endpoint.clone(),
            });
        }

        if is_callable_system_mount(&node.point) && seen_mounts.insert(node.point.clone()) {
            out.mounts.push(MountHandler {
                point: node.point.clone(),
                endpoint: endpoint.clone(),
            });
        }

        if node.supports_stream && !is_tool(&node.point) && seen_streams.insert(node.point.clone())
        {
            out.streams.push(StreamHandler {
                point: node.point.clone(),
                spec,
                endpoint,
            });
        }
    }
    out
}

impl ProcessEndpoint {
    fn build_scope(&self, ctx: &CallContext, spec: Option<&Spec>) -> BusCallScope {
        match self.mode {
            ExecutionMode::Pure => BusCallScope {
                session: None,
                call_chain: ctx.call_chain.clone(),
                layer: None,
                deadline_mono_ns: ctx.deadline_mono_ns,
                cancel: ctx.cancel.child_token(),
            },
            ExecutionMode::Scoped => BusCallScope {
                session: Some(ctx.session),
                call_chain: ctx.call_chain.clone(),
                layer: ctx.mount_point.clone().map(|point| BusCallLayer::Mount {
                    point,
                    cursor: ctx.stack_cursor as u32,
                    exact: spec.cloned().map(spec_to_wire),
                }),
                deadline_mono_ns: ctx.deadline_mono_ns,
                cancel: ctx.cancel.child_token(),
            },
        }
    }
}

impl Endpoint for ProcessEndpoint {
    fn execute<'a>(
        &'a self,
        ctx: CallContext,
        spec: Option<&'a Spec>,
        payload: Vec<u8>,
    ) -> BoxFuture<'a, Result<Reply, Error>> {
        Box::pin(async move {
            if payload.len() > bus::MAX_PAYLOAD {
                return Err(Error::Limit);
            }
            if ctx.cancel.is_cancelled() {
                return Err(Error::Cancelled);
            }
            let conn = self.conn.upgrade().ok_or(Error::Unavailable)?;
            let budget = call_budget(ctx.deadline_mono_ns, INVOKE_TIMEOUT)?;
            let (json_payload, payload_base64) = encode_payload(&payload);
            let mount_point = ctx
                .mount_point
                .as_deref()
                .map(MountPoint::parse)
                .transpose()
                .map_err(|_| Error::Invalid)?;
            let scope = self.build_scope(&ctx, spec);
            let params = BusInvokeParams {
                mount_point,
                exact: spec.cloned().map(spec_to_wire),
                preferred_provider: None,
                payload: json_payload,
                payload_base64,
                session: (self.mode == ExecutionMode::Scoped).then_some(ctx.session),
                stack_cursor: (self.mode == ExecutionMode::Scoped)
                    .then_some(ctx.stack_cursor as u32),
                call_chain_id: Some(ctx.call_chain.id),
                host_capability: None,
            };
            let invoking = tokio::time::timeout(budget, conn.bus_invoke(params, scope, budget));
            let raw = tokio::select! {
                biased;
                () = ctx.cancel.cancelled() => return Err(Error::Cancelled),
                res = invoking => res
                    .map_err(|_| Error::Deadline)?
                    .map_err(|e| plugin_error_to_bus(e, false))?,
            };
            let reply: BusInvokeReply = serde_json::from_value(raw).map_err(|_| Error::BadReply)?;
            let bytes = decode_payload(&reply.payload, reply.payload_base64.as_deref())
                .map_err(|_| Error::BadReply)?;
            if bytes.len() > bus::MAX_PAYLOAD {
                return Err(Error::Limit);
            }
            Ok(Reply {
                payload: bytes,
                events: Vec::new(),
            })
        })
    }
}

impl StreamEndpoint for ProcessEndpoint {
    fn open_stream<'a>(
        &'a self,
        ctx: CallContext,
        spec: Option<&'a Spec>,
        request: StreamRequest,
    ) -> BoxFuture<'a, Result<StreamPeer, Error>> {
        Box::pin(async move {
            if ctx.cancel.is_cancelled() {
                return Err(Error::Cancelled);
            }
            let conn = self.conn.upgrade().ok_or(Error::Unavailable)?;
            let metadata = if request.metadata.is_empty() {
                Value::Null
            } else {
                serde_json::from_slice(&request.metadata).map_err(|_| Error::Invalid)?
            };
            let frame_credit = process_frame_credit(&request.limits);
            let byte_credit = process_byte_credit(&request.limits);
            let record_bytes = process_record_bytes(&request.limits);
            let scope = self.build_scope(&ctx, spec);
            let params = BusStreamOpenParams {
                stream_id: Some(format!("host-stream:{}", request.stream_id)),
                mount_point: ctx
                    .mount_point
                    .as_deref()
                    .map(MountPoint::parse)
                    .transpose()
                    .map_err(|_| Error::Invalid)?,
                exact: spec.cloned().map(spec_to_wire),
                preferred_provider: None,
                initial_credit: frame_credit,
                initial_byte_credit: Some(byte_credit),
                metadata,
                session: (self.mode == ExecutionMode::Scoped).then_some(ctx.session),
                host_capability: None,
            };
            let budget = call_budget(ctx.deadline_mono_ns, ACCEPT_TIMEOUT)?;
            let opening = tokio::time::timeout(
                budget,
                conn.open_bus_stream_scoped(
                    params,
                    Some(scope),
                    record_bytes,
                    Some(byte_credit),
                    budget,
                ),
            );
            let stream = tokio::select! {
                biased;
                () = ctx.cancel.cancelled() => return Err(Error::Cancelled),
                opened = opening => opened
                    .map_err(|_| Error::Deadline)?
                    .map_err(|e| plugin_error_to_bus(e, true))?,
            };
            Ok(Box::new(bus_bridge::Provider::Process(stream)) as StreamPeer)
        })
    }
}

#[derive(Deserialize)]
struct ApiMountRequest {
    method: String,
    path: String,
    #[serde(default, deserialize_with = "deserialize_tri_session")]
    session: Option<Option<String>>,
    #[serde(default)]
    query: BTreeMap<String, String>,
    #[serde(default)]
    body: Value,
}

#[derive(Deserialize)]
struct HookMountRequest {
    #[serde(default, deserialize_with = "deserialize_tri_session")]
    session: Option<Option<String>>,
    #[serde(default)]
    input: Value,
}

fn deserialize_tri_session<'de, D>(de: D) -> Result<Option<Option<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Some(Option::<String>::deserialize(de)?))
}

fn parse_http_method(raw: &str) -> Result<ApiMethod, JsonRpcError> {
    match raw.to_ascii_uppercase().as_str() {
        "GET" => Ok(ApiMethod::Get),
        "POST" => Ok(ApiMethod::Post),
        "PUT" => Ok(ApiMethod::Put),
        "PATCH" => Ok(ApiMethod::Patch),
        "DELETE" => Ok(ApiMethod::Delete),
        _ => Err(rpc_error(
            STATUS_INVALID_ARGUMENT,
            format!("unsupported HTTP method `{raw}`"),
        )),
    }
}

struct ApiLayer {
    provider: String,
    instance: u64,
    cursor: usize,
    below: Option<(SessionId, SourceApis)>,
}

/// Scope both `ProcessBusFrame` and (when `native-v3` is enabled) native `BusFrame`
/// around an adapter call (`api/request` or `hook/*`) so both JS and Native callees
/// inherit the exact call chain, stack layer, session, and deadline.
async fn scope_both_frames<F: Future>(
    process_frame: ProcessBusFrame,
    #[cfg(all(unix, feature = "native-v3"))] native_layer: Option<(String, String, u32)>,
    fut: F,
) -> F::Output {
    #[cfg(all(unix, feature = "native-v3"))]
    {
        let native_frame = crate::tool_loader::BusFrame {
            call_chain: process_frame.call_chain.clone(),
            api_layer: native_layer.map(|(provider, point, cursor)| {
                (
                    provider,
                    crate::tool_loader::BusLayer {
                        point,
                        cursor,
                        exact: None,
                    },
                )
            }),
            session: process_frame.session,
            deadline_mono_ns: process_frame.deadline_mono_ns,
        };
        process_frame.scope(native_frame.scope(fut)).await
    }
    #[cfg(not(all(unix, feature = "native-v3")))]
    {
        process_frame.scope(fut).await
    }
}

fn discover_stack(
    stack: &ResolvedExclusiveStack,
    point: &MountPoint,
    preferred: Option<&str>,
) -> Result<Option<BusDiscoverResult>, JsonRpcError> {
    if stack.status == MountStatus::Conflict {
        return Err(bus_error_to_rpc(Error::Conflict));
    }
    let (selected, providers) = match preferred {
        Some(id) => (
            0,
            stack.by_provider(id).map(|(_, n)| n).into_iter().collect(),
        ),
        None => {
            let first = stack.candidates().next();
            let providers: Vec<_> = stack.stack.iter().collect();
            (first.map_or(0, |(cursor, _)| cursor), providers)
        }
    };
    let matches: Vec<BusMatchWire> = providers
        .iter()
        .map(|n| BusMatchWire {
            provider: n.provider_id.clone(),
            mount_point: Some(point.clone()),
            spec: None,
        })
        .collect();
    Ok((!matches.is_empty()).then(|| BusDiscoverResult {
        matches,
        selected_index: u32::try_from(selected).ok(),
    }))
}

/// Outbound `BusReverseHandler` attached to every JS `mode: process` bundle.
pub(crate) struct ProcessBusReverseHandler {
    host: Arc<AppHostRuntime>,
    provider_id: String,
    bus_instance: u64,
}

impl ProcessBusReverseHandler {
    pub(crate) fn new(host: Arc<AppHostRuntime>, provider_id: String, bus_instance: u64) -> Self {
        Self {
            host,
            provider_id,
            bus_instance,
        }
    }

    fn check_scope(scope: Option<&BusCallScope>) -> Result<(), JsonRpcError> {
        let Some(scope) = scope else {
            return Ok(());
        };
        if scope.deadline_mono_ns != 0 && monotonic_ns() >= scope.deadline_mono_ns {
            return Err(rpc_error(
                STATUS_DEADLINE_EXCEEDED,
                "bus call deadline exceeded",
            ));
        }
        if scope.cancel.is_cancelled() {
            return Err(rpc_error(STATUS_CANCELLED, "bus call cancelled"));
        }
        Ok(())
    }

    fn resolve_session(
        scope: Option<&BusCallScope>,
        requested: Option<SessionId>,
    ) -> Result<Option<SessionId>, JsonRpcError> {
        match scope.and_then(|s| s.session) {
            Some(bound) => {
                if requested.is_some_and(|other| other != bound) {
                    return Err(rpc_error(
                        STATUS_PERMISSION_DENIED,
                        "cannot invoke bus in a different session than the scoped token",
                    ));
                }
                Ok(Some(bound))
            }
            None => {
                if requested.is_some() {
                    return Err(rpc_error(
                        STATUS_PERMISSION_DENIED,
                        "session-bound bus call requires a session-scoped host_capability token",
                    ));
                }
                Ok(None)
            }
        }
    }

    fn call_context(&self, scope: Option<&BusCallScope>, session: SessionId) -> bus::CallContext {
        let cancel = scope.map(|s| s.cancel.child_token()).unwrap_or_default();
        let deadline_mono_ns = scope.map_or(0, |s| s.deadline_mono_ns);
        let mut call = bus::CallContext::new(
            session,
            self.provider_id.clone(),
            self.bus_instance,
            deadline_mono_ns,
            cancel,
        );
        if let Some(s) = scope {
            call.call_chain = s.call_chain.clone();
        }
        call
    }

    async fn bounded<T>(
        scope: Option<&BusCallScope>,
        client: &PluginClient,
        work: impl Future<Output = T>,
    ) -> Result<T, JsonRpcError> {
        let cancel = scope.map(|s| s.cancel.clone()).unwrap_or_default();
        let closed = client.closed_token();
        let remaining = scope.and_then(BusCallScope::remaining);
        let fut = async {
            tokio::select! {
                biased;
                () = cancel.cancelled() => Err(rpc_error(STATUS_CANCELLED, "bus call cancelled")),
                () = closed.cancelled() => Err(rpc_error(STATUS_UNAVAILABLE, "plugin connection closed")),
                res = work => Ok(res),
            }
        };
        match remaining {
            Some(Duration::ZERO) => Err(rpc_error(
                STATUS_DEADLINE_EXCEEDED,
                "bus call deadline exceeded",
            )),
            Some(budget) => tokio::time::timeout(budget, fut).await.unwrap_or_else(|_| {
                Err(rpc_error(
                    STATUS_DEADLINE_EXCEEDED,
                    "bus call deadline exceeded",
                ))
            }),
            None => fut.await,
        }
    }

    async fn handle_discover(
        &self,
        params: Value,
        scope: Option<BusCallScope>,
    ) -> Result<Value, JsonRpcError> {
        Self::check_scope(scope.as_ref())?;
        let req: BusDiscoverParams = serde_json::from_value(params).map_err(|e| {
            rpc_error(
                STATUS_INVALID_ARGUMENT,
                format!("invalid bus/discover params: {e}"),
            )
        })?;
        let session = Self::resolve_session(scope.as_ref(), req.session)?;
        let engine = self
            .host
            .engine()
            .map_err(|_| bus_error_to_rpc(Error::Unavailable))?;

        let result = if let Some(point) = req.mount_point.as_ref()
            && req.accept.is_empty()
        {
            let point_str = point.canonical();
            let preferred = req.preferred_provider.as_deref();
            let binding = match session {
                Some(s) => Some(
                    engine
                        .acquire_session_catalog(s)
                        .await
                        .map_err(|_| bus_error_to_rpc(Error::Unavailable))?,
                ),
                None => None,
            };
            let global_table = binding
                .is_none()
                .then(|| engine.runtime_registry().mount_table());
            let mount_table = binding
                .as_ref()
                .map(|b| b.mount_table())
                .or(global_table.as_deref())
                .ok_or_else(|| bus_error_to_rpc(Error::Unavailable))?;

            match point {
                MountPoint::System {
                    kind: SystemMountKind::Hook,
                    target,
                } => {
                    let present = self.host.has_hook(session, target).await.unwrap_or(false)
                        || engine.runtime_registry().declares_native_hook(target);
                    if !present {
                        return Err(bus_error_to_rpc(Error::Missing));
                    }
                    let provider = target
                        .split_once(':')
                        .map_or_else(|| "hya/hooks".to_owned(), |(owner, _)| owner.to_owned());
                    if preferred.is_some_and(|p| p != provider) {
                        return Err(bus_error_to_rpc(Error::Missing));
                    }
                    BusDiscoverResult {
                        matches: vec![BusMatchWire {
                            provider,
                            mount_point: Some(point.clone()),
                            spec: None,
                        }],
                        selected_index: Some(0),
                    }
                }
                MountPoint::System {
                    kind: SystemMountKind::Api,
                    target,
                } => {
                    if let Some(stack) = mount_table.exclusive(&point_str)
                        && let Some(found) = discover_stack(stack, point, preferred)?
                    {
                        found
                    } else {
                        let published = match &binding {
                            Some(b) => b.published_bundle_apis(),
                            None => engine.runtime_registry().published_bundle_apis(),
                        };
                        let found: Vec<String> = published
                            .into_iter()
                            .map(|p| p.bundle)
                            .filter(|b| {
                                let svc = b.split_once('/').map_or(b.as_str(), |(_, n)| n);
                                (svc == target || b == target) && preferred.is_none_or(|p| p == b)
                            })
                            .collect();
                        if found.is_empty() {
                            return Err(bus_error_to_rpc(Error::Missing));
                        }
                        BusDiscoverResult {
                            selected_index: (found.len() == 1).then_some(0),
                            matches: found
                                .into_iter()
                                .map(|provider| BusMatchWire {
                                    provider,
                                    mount_point: Some(point.clone()),
                                    spec: None,
                                })
                                .collect(),
                        }
                    }
                }
                _ => {
                    if session.is_none() {
                        return Err(rpc_error(
                            STATUS_PERMISSION_DENIED,
                            "discovering non-API/hook mount points requires a session-scoped token",
                        ));
                    }
                    match mount_table.get(&point_str) {
                        Some(ResolvedMount::Exclusive(stack)) => {
                            discover_stack(stack, point, preferred)?
                                .ok_or_else(|| bus_error_to_rpc(Error::Missing))?
                        }
                        Some(ResolvedMount::Pipeline(pipe)) => {
                            let matches: Vec<_> = pipe
                                .chain
                                .iter()
                                .filter(|n| preferred.is_none_or(|p| p == n.provider_id))
                                .map(|n| BusMatchWire {
                                    provider: n.provider_id.clone(),
                                    mount_point: Some(point.clone()),
                                    spec: None,
                                })
                                .collect();
                            if matches.is_empty() {
                                return Err(bus_error_to_rpc(Error::Missing));
                            }
                            BusDiscoverResult {
                                matches,
                                selected_index: Some(0),
                            }
                        }
                        Some(ResolvedMount::FanOut(fan)) => {
                            let matches: Vec<_> = fan
                                .providers
                                .iter()
                                .filter(|n| preferred.is_none_or(|p| p == n.provider_id))
                                .map(|n| BusMatchWire {
                                    provider: n.provider_id.clone(),
                                    mount_point: Some(point.clone()),
                                    spec: None,
                                })
                                .collect();
                            if matches.is_empty() {
                                return Err(bus_error_to_rpc(Error::Missing));
                            }
                            BusDiscoverResult {
                                matches,
                                selected_index: Some(0),
                            }
                        }
                        None => return Err(bus_error_to_rpc(Error::Missing)),
                    }
                }
            }
        } else {
            let session = session.ok_or_else(|| {
                rpc_error(
                    STATUS_PERMISSION_DENIED,
                    "contract discovery requires a session-scoped host_capability token",
                )
            })?;
            if req.accept.len() > bus::MAX_ACCEPT {
                return Err(bus_error_to_rpc(Error::Limit));
            }
            let accept = req
                .accept
                .into_iter()
                .map(spec_from_wire)
                .collect::<Result<Vec<_>, _>>()
                .map_err(bus_error_to_rpc)?;
            let d = engine
                .discover_bus(
                    session,
                    &self.provider_id,
                    self.bus_instance,
                    &accept,
                    req.preferred_provider.as_deref(),
                )
                .await
                .map_err(bus_error_to_rpc)?;
            BusDiscoverResult {
                matches: d
                    .matches
                    .into_iter()
                    .map(|row| BusMatchWire {
                        provider: row.provider,
                        mount_point: MountPoint::parse(&format!(
                            "{}/{}",
                            row.spec.namespace, row.spec.operation
                        ))
                        .ok(),
                        spec: Some(spec_to_wire(row.spec)),
                    })
                    .collect(),
                selected_index: d.selected_index.and_then(|i| u32::try_from(i).ok()),
            }
        };

        serde_json::to_value(result)
            .map_err(|e| rpc_error(STATUS_INTERNAL, format!("encode discover result: {e}")))
    }

    fn finish_invoke_result(
        provider: String,
        mount_point: Option<MountPoint>,
        spec: Option<Spec>,
        reply: Reply,
    ) -> Result<Value, JsonRpcError> {
        if !reply.events.is_empty() {
            return Err(rpc_error(
                STATUS_FAILED_PRECONDITION,
                "this caller cannot receive prepared events",
            ));
        }
        let (payload, payload_base64) = encode_payload(&reply.payload);
        serde_json::to_value(BusInvokeResult {
            served_by: BusMatchWire {
                provider,
                mount_point,
                spec: spec.map(spec_to_wire),
            },
            payload,
            payload_base64,
        })
        .map_err(|e| rpc_error(STATUS_INTERNAL, format!("encode invoke result: {e}")))
    }

    async fn invoke_point(
        &self,
        scope: Option<&BusCallScope>,
        client: &PluginClient,
        session: SessionId,
        point: &MountPoint,
        preferred: Option<&str>,
        payload: Vec<u8>,
    ) -> Result<Value, JsonRpcError> {
        let point_str = point.canonical();
        let engine = self
            .host
            .engine()
            .map_err(|_| bus_error_to_rpc(Error::Unavailable))?;
        let call = self.call_context(scope, session);
        let cancel = call.cancel.clone();
        let work = engine.invoke_bus_point(call, &point_str, preferred, payload);
        let res = Self::bounded(scope, client, work).await;
        if res.is_err() {
            cancel.cancel();
        }
        let reply = res?.map_err(bus_error_to_rpc)?;
        Self::check_scope(scope)?;
        match reply {
            LayerReply::Served {
                provider,
                spec,
                reply,
            } => Self::finish_invoke_result(provider, Some(point.clone()), spec, reply),
            LayerReply::Unhandled { provider, .. } => Err(rpc_error(
                STATUS_UNIMPLEMENTED,
                format!("mount `{point_str}` provider `{provider}` has no handler for bus calls"),
            )),
        }
    }

    async fn call_api(
        &self,
        scope: Option<&BusCallScope>,
        client: &PluginClient,
        bound_session: Option<SessionId>,
        point: &MountPoint,
        layer: ApiLayer,
        payload: Vec<u8>,
    ) -> Result<Value, JsonRpcError> {
        let point_str = point.canonical();
        let ApiLayer {
            provider,
            instance,
            cursor,
            below,
        } = layer;
        let chain = scope
            .map(|s| s.call_chain.clone())
            .unwrap_or_default()
            .enter_hop(instance, &point_str)
            .map_err(|e| bus_error_to_rpc(e.into()))?;
        let deadline_mono_ns = scope.map_or(0, |s| s.deadline_mono_ns);
        let process_frame = ProcessBusFrame {
            call_chain: chain,
            api_layer: Some((
                provider.clone(),
                BusCallLayer::Mount {
                    point: point_str.clone(),
                    cursor: cursor as u32,
                    exact: None,
                },
            )),
            session: below.as_ref().map(|(s, _)| *s),
            deadline_mono_ns,
        };
        let req_json: ApiMountRequest = serde_json::from_slice(&payload).map_err(|e| {
            rpc_error(
                STATUS_INVALID_ARGUMENT,
                format!("invalid hya.api request JSON: {e}"),
            )
        })?;
        let method = parse_http_method(&req_json.method)?;
        let session = match req_json.session {
            Some(Some(raw)) if !raw.is_empty() => {
                let named = raw
                    .parse::<SessionId>()
                    .map_err(|_| bus_error_to_rpc(Error::Invalid))?;
                if bound_session != Some(named) {
                    return Err(rpc_error(
                        STATUS_PERMISSION_DENIED,
                        "cannot invoke hya.api in a different session than the scoped token",
                    ));
                }
                Some(named)
            }
            Some(None) | Some(Some(_)) => None,
            None => match bound_session {
                None => None,
                Some(own) => {
                    let target_apis = match &below {
                        Some((_, apis)) => Some(apis.clone()),
                        None => {
                            let engine = self
                                .host
                                .engine()
                                .map_err(|_| bus_error_to_rpc(Error::Unavailable))?;
                            let binding = engine
                                .acquire_session_catalog(own)
                                .await
                                .map_err(|_| bus_error_to_rpc(Error::Unavailable))?;
                            binding.bundle_apis(&provider)
                        }
                    };
                    let probe = BundleApiCall {
                        bundle: provider.clone(),
                        method,
                        session: None,
                        path: req_json.path.clone(),
                        query: req_json.query.clone(),
                        body: Value::Null,
                    };
                    let global_only = target_apis.as_ref().is_some_and(|apis| {
                        !apis.serves(&probe, ApiScope::Session)
                            && apis.serves(&probe, ApiScope::Global)
                    });
                    if global_only { None } else { Some(own) }
                }
            },
        };
        if let (Some((own, _)), Some(named)) = (&below, session)
            && *own != named
        {
            return Err(rpc_error(
                STATUS_PERMISSION_DENIED,
                "a layer delegates only in its own session",
            ));
        }
        let inv = BundleApiInvocation {
            bundle: provider.clone(),
            method,
            session,
            path: req_json.path,
            query: req_json.query,
            body: req_json.body,
        };
        let work = scope_both_frames(
            process_frame,
            #[cfg(all(unix, feature = "native-v3"))]
            Some((provider.clone(), point_str, cursor as u32)),
            self.host.invoke_selected_api(inv, below),
        );
        let (res, offered) = Self::bounded(scope, client, work)
            .await?
            .map_err(|e| rpc_error(host_error_status(&e), e.to_string()))?;
        let events = if (200..300).contains(&res.status) {
            offered
        } else {
            Vec::new()
        };
        if !events.is_empty() {
            return Err(rpc_error(
                STATUS_FAILED_PRECONDITION,
                "this caller cannot receive prepared events",
            ));
        }
        serde_json::to_value(BusInvokeResult {
            served_by: BusMatchWire {
                provider,
                mount_point: Some(point.clone()),
                spec: None,
            },
            payload: Some(json!({
                "status": res.status,
                "body": res.body,
            })),
            payload_base64: None,
        })
        .map_err(|e| rpc_error(STATUS_INTERNAL, format!("encode api invoke result: {e}")))
    }

    async fn invoke_api_mount(
        &self,
        scope: Option<&BusCallScope>,
        client: &PluginClient,
        session: Option<SessionId>,
        point: &MountPoint,
        preferred: Option<&str>,
        payload: Vec<u8>,
    ) -> Result<Value, JsonRpcError> {
        let point_str = point.canonical();
        let engine = self
            .host
            .engine()
            .map_err(|_| bus_error_to_rpc(Error::Unavailable))?;
        let binding = match session {
            Some(s) => Some(
                engine
                    .acquire_session_catalog(s)
                    .await
                    .map_err(|_| bus_error_to_rpc(Error::Unavailable))?,
            ),
            None => None,
        };
        let global_table = binding
            .is_none()
            .then(|| engine.runtime_registry().mount_table());
        let mount_table = binding
            .as_ref()
            .map(|b| b.mount_table())
            .or(global_table.as_deref())
            .ok_or_else(|| bus_error_to_rpc(Error::Unavailable))?;

        let layer = if let Some(stack) = mount_table.exclusive(&point_str) {
            if stack.status == MountStatus::Conflict {
                return Err(bus_error_to_rpc(Error::Conflict));
            }
            let (cursor, node) = match preferred {
                Some(provider) => stack.by_provider(provider),
                None => stack.active().map(|node| (0, node)),
            }
            .ok_or_else(|| bus_error_to_rpc(Error::Missing))?;
            ApiLayer {
                provider: node.provider_id.clone(),
                instance: node.instance_id,
                cursor,
                below: None,
            }
        } else {
            let service = point_str.trim_start_matches("hya.api/");
            let published = match &binding {
                Some(b) => b.published_bundle_apis(),
                None => engine.runtime_registry().published_bundle_apis(),
            };
            let provider = published
                .into_iter()
                .map(|p| p.bundle)
                .find(|b| {
                    let svc = b.split_once('/').map_or(b.as_str(), |(_, n)| n);
                    (svc == service || b == service) && preferred.is_none_or(|p| p == b)
                })
                .ok_or_else(|| bus_error_to_rpc(Error::Missing))?;
            ApiLayer {
                instance: binding.as_ref().map_or(0, |b| b.bus_instance(&provider)),
                provider,
                cursor: 0,
                below: None,
            }
        };

        match (&binding, session) {
            (Some(b), Some(s)) if b.mount_handler(&layer.provider, &point_str).is_some() => {
                let fallback_js_api = is_process_bus_instance(layer.instance)
                    && b.bundle_apis(&layer.provider).is_some();
                match self
                    .invoke_point(
                        scope,
                        client,
                        s,
                        point,
                        Some(layer.provider.as_str()),
                        payload.clone(),
                    )
                    .await
                {
                    Ok(v) => Ok(v),
                    Err(e) if fallback_js_api && e.code == codes::METHOD_NOT_FOUND => {
                        self.call_api(scope, client, session, point, layer, payload)
                            .await
                    }
                    Err(e) => Err(e),
                }
            }
            (None, None)
                if engine
                    .runtime_registry()
                    .handles_mount(&layer.provider, &point_str)
                    && !(is_process_bus_instance(layer.instance)
                        && engine
                            .runtime_registry()
                            .published_bundle_apis()
                            .iter()
                            .any(|p| p.bundle == layer.provider)) =>
            {
                Err(rpc_error(
                    STATUS_FAILED_PRECONDITION,
                    format!(
                        "mount `{point_str}` provider `{}` needs a session",
                        layer.provider
                    ),
                ))
            }
            _ => {
                self.call_api(scope, client, session, point, layer, payload)
                    .await
            }
        }
    }

    async fn invoke_hook_mount(
        &self,
        scope: Option<&BusCallScope>,
        client: &PluginClient,
        session: Option<SessionId>,
        point: &MountPoint,
        hook_point: &str,
        payload: Vec<u8>,
    ) -> Result<Value, JsonRpcError> {
        let point_str = point.canonical();
        let req_json: HookMountRequest = if payload.is_empty() {
            HookMountRequest {
                session: None,
                input: Value::Null,
            }
        } else {
            serde_json::from_slice(&payload).map_err(|e| {
                rpc_error(
                    STATUS_INVALID_ARGUMENT,
                    format!("invalid hya.hook request JSON: {e}"),
                )
            })?
        };
        let target_session = match req_json.session {
            None => session,
            Some(None) => None,
            Some(Some(raw)) => {
                let named = raw
                    .parse::<SessionId>()
                    .map_err(|_| bus_error_to_rpc(Error::Invalid))?;
                if session != Some(named) {
                    return Err(rpc_error(
                        STATUS_PERMISSION_DENIED,
                        "cannot invoke hya.hook in a different session than the scoped token",
                    ));
                }
                Some(named)
            }
        };
        let chain = scope
            .map(|s| s.call_chain.clone())
            .unwrap_or_default()
            .enter_hop(0, &point_str)
            .map_err(|e| bus_error_to_rpc(e.into()))?;
        let deadline_mono_ns = scope.map_or(0, |s| s.deadline_mono_ns);
        let process_frame = ProcessBusFrame {
            call_chain: chain,
            api_layer: None,
            session: target_session,
            deadline_mono_ns,
        };
        let work = scope_both_frames(
            process_frame,
            #[cfg(all(unix, feature = "native-v3"))]
            None,
            self.host
                .invoke_hook(target_session, hook_point, req_json.input),
        );
        let out = Self::bounded(scope, client, work)
            .await?
            .map_err(|e| rpc_error(STATUS_NOT_FOUND, e.to_string()))?;
        let provider = hook_point
            .split_once(':')
            .map_or_else(|| "hya/hooks".to_owned(), |(owner, _)| owner.to_owned());
        serde_json::to_value(BusInvokeResult {
            served_by: BusMatchWire {
                provider,
                mount_point: Some(point.clone()),
                spec: None,
            },
            payload: Some(json!({ "output": out })),
            payload_base64: None,
        })
        .map_err(|e| rpc_error(STATUS_INTERNAL, format!("encode hook invoke result: {e}")))
    }

    async fn handle_invoke(
        &self,
        params: Value,
        scope: Option<BusCallScope>,
        client: &PluginClient,
    ) -> Result<Value, JsonRpcError> {
        Self::check_scope(scope.as_ref())?;
        let req: BusInvokeParams = serde_json::from_value(params).map_err(|e| {
            rpc_error(
                STATUS_INVALID_ARGUMENT,
                format!("invalid bus/invoke params: {e}"),
            )
        })?;
        let session = Self::resolve_session(scope.as_ref(), req.session)?;
        let payload = decode_payload(&req.payload, req.payload_base64.as_deref())?;
        let preferred = req.preferred_provider.as_deref();

        if req.exact.is_none()
            && let Some(point) = req.mount_point.as_ref()
        {
            return match point {
                MountPoint::System {
                    kind: SystemMountKind::Api,
                    ..
                } => {
                    self.invoke_api_mount(
                        scope.as_ref(),
                        client,
                        session,
                        point,
                        preferred,
                        payload,
                    )
                    .await
                }
                MountPoint::System {
                    kind: SystemMountKind::Hook,
                    target,
                } => {
                    self.invoke_hook_mount(scope.as_ref(), client, session, point, target, payload)
                        .await
                }
                _ => {
                    let s = session.ok_or_else(|| {
                        rpc_error(
                            STATUS_PERMISSION_DENIED,
                            "invoking non-API/hook mounts requires a session-scoped host_capability token",
                        )
                    })?;
                    self.invoke_point(scope.as_ref(), client, s, point, preferred, payload)
                        .await
                }
            };
        }

        let session = session.ok_or_else(|| {
            rpc_error(
                STATUS_PERMISSION_DENIED,
                "exact contract invocation requires a session-scoped host_capability token",
            )
        })?;
        let exact = spec_from_wire(req.exact.ok_or_else(|| {
            rpc_error(
                STATUS_INVALID_ARGUMENT,
                "missing exact contract or mount_point",
            )
        })?)
        .map_err(bus_error_to_rpc)?;
        let expected_point = format!("{}/{}", exact.namespace, exact.operation);
        if req
            .mount_point
            .as_ref()
            .is_some_and(|p| p.canonical() != expected_point)
        {
            return Err(rpc_error(
                STATUS_INVALID_ARGUMENT,
                "mount point does not name the requested contract",
            ));
        }
        let engine = self
            .host
            .engine()
            .map_err(|_| bus_error_to_rpc(Error::Unavailable))?;
        let call = self.call_context(scope.as_ref(), session);
        let cancel = call.cancel.clone();
        let invocation = engine.invoke_bus(call, &exact, preferred, payload);
        let res = Self::bounded(scope.as_ref(), client, invocation).await;
        if res.is_err() {
            cancel.cancel();
        }
        let (who, reply) = res?.map_err(bus_error_to_rpc)?;
        Self::check_scope(scope.as_ref())?;
        Self::finish_invoke_result(
            who.provider,
            MountPoint::parse(&expected_point).ok(),
            Some(who.spec),
            reply,
        )
    }

    async fn handle_invoke_next(
        &self,
        params: Value,
        scope: Option<BusCallScope>,
        client: &PluginClient,
    ) -> Result<Value, JsonRpcError> {
        Self::check_scope(scope.as_ref())?;
        let req: BusInvokeNextParams = serde_json::from_value(params).map_err(|e| {
            rpc_error(
                STATUS_INVALID_ARGUMENT,
                format!("invalid bus/invoke_next params: {e}"),
            )
        })?;
        let session = Self::resolve_session(scope.as_ref(), req.session)?.ok_or_else(|| {
            rpc_error(
                STATUS_PERMISSION_DENIED,
                "bus/invoke_next requires a session-scoped host_capability token",
            )
        })?;
        let scope = scope.ok_or_else(|| {
            rpc_error(
                STATUS_PERMISSION_DENIED,
                "bus/invoke_next requires a scoped host_capability token",
            )
        })?;
        let layer = scope.layer.as_ref().ok_or_else(|| {
            rpc_error(
                STATUS_FAILED_PRECONDITION,
                "the caller is not serving a mount point",
            )
        })?;
        let payload = decode_payload(&req.payload, req.payload_base64.as_deref())?;

        match layer {
            BusCallLayer::Tool { nested } => {
                let point = nested.mount_point().ok_or_else(|| {
                    rpc_error(
                        STATUS_FAILED_PRECONDITION,
                        "the caller is not serving a mounted tool",
                    )
                })?;
                if let Some(other) = req
                    .mount_point
                    .as_ref()
                    .map(MountPoint::canonical)
                    .filter(|requested| *requested != point)
                {
                    return Err(rpc_error(
                        STATUS_PERMISSION_DENIED,
                        format!("cannot delegate on `{other}` while serving `{point}`"),
                    ));
                }
                let input: Value = serde_json::from_slice(&payload).map_err(|e| {
                    rpc_error(STATUS_INVALID_ARGUMENT, format!("invalid tool input: {e}"))
                })?;
                let next = Self::bounded(
                    Some(&scope),
                    client,
                    nested.call_next(&self.provider_id, self.bus_instance, input),
                )
                .await?
                .map_err(|e| {
                    let code = match &e {
                        NextToolError::NotMounted => STATUS_FAILED_PRECONDITION,
                        NextToolError::Bottom { .. } => STATUS_NOT_FOUND,
                        NextToolError::Unhandled { .. } => STATUS_UNIMPLEMENTED,
                        NextToolError::AboveCeiling { .. } => STATUS_PERMISSION_DENIED,
                        NextToolError::Tool(err) => failure_status(&err.failure()),
                    };
                    rpc_error(code, e.to_string())
                })?;
                serde_json::to_value(BusInvokeResult {
                    served_by: BusMatchWire {
                        provider: next.provider,
                        mount_point: MountPoint::parse(&point).ok(),
                        spec: None,
                    },
                    payload: Some(next.output),
                    payload_base64: None,
                })
                .map_err(|e| rpc_error(STATUS_INTERNAL, format!("encode next tool result: {e}")))
            }
            BusCallLayer::Mount {
                point,
                cursor,
                exact,
            } => {
                if let Some(other) = req
                    .mount_point
                    .as_ref()
                    .map(MountPoint::canonical)
                    .filter(|requested| requested != point)
                {
                    return Err(rpc_error(
                        STATUS_PERMISSION_DENIED,
                        format!("cannot delegate on `{other}` while serving `{point}`"),
                    ));
                }
                let exact_spec = exact
                    .clone()
                    .map(spec_from_wire)
                    .transpose()
                    .map_err(bus_error_to_rpc)?;
                let engine = self
                    .host
                    .engine()
                    .map_err(|_| bus_error_to_rpc(Error::Unavailable))?;
                let mut call = self.call_context(Some(&scope), session);
                call.stack_cursor = *cursor as usize;
                let cancel = call.cancel.clone();
                let work =
                    engine.invoke_bus_next(call, point, exact_spec.as_ref(), payload.clone());
                let res = Self::bounded(Some(&scope), client, work).await;
                if res.is_err() {
                    cancel.cancel();
                }
                let parsed_point =
                    MountPoint::parse(point).map_err(|_| bus_error_to_rpc(Error::Invalid))?;
                match res? {
                    Ok(LayerReply::Served {
                        provider,
                        spec,
                        reply,
                    }) => Self::finish_invoke_result(provider, Some(parsed_point), spec, reply),
                    Ok(LayerReply::Unhandled {
                        provider,
                        instance,
                        cursor,
                        apis: Some(apis),
                        payload,
                    }) => {
                        let api_layer = ApiLayer {
                            provider,
                            instance,
                            cursor,
                            below: Some((session, apis)),
                        };
                        self.call_api(
                            Some(&scope),
                            client,
                            Some(session),
                            &parsed_point,
                            api_layer,
                            payload,
                        )
                        .await
                    }
                    Ok(LayerReply::Unhandled { provider, .. }) => Err(rpc_error(
                        STATUS_UNIMPLEMENTED,
                        format!(
                            "mount `{point}` provider `{provider}` has no handler for bus calls"
                        ),
                    )),
                    Err(Error::Unsupported) if point.starts_with("hya.api/") => {
                        // A JS `hya.api/*` lower layer with `apis` and no `bus/invoke`
                        // handler returns `-32601` (`Unsupported`); fall back to `api/request`.
                        let binding = engine
                            .acquire_session_catalog(session)
                            .await
                            .map_err(|_| bus_error_to_rpc(Error::Unavailable))?;
                        let (next_cursor, node) = binding
                            .resolve_mount_next(
                                &self.provider_id,
                                self.bus_instance,
                                point,
                                *cursor as usize,
                            )
                            .map_err(bus_error_to_rpc)?;
                        if !is_process_bus_instance(node.instance_id) {
                            return Err(bus_error_to_rpc(Error::Unsupported));
                        }
                        let Some(apis) = binding.bundle_apis(&node.provider_id) else {
                            return Err(bus_error_to_rpc(Error::Unsupported));
                        };
                        let api_layer = ApiLayer {
                            provider: node.provider_id.clone(),
                            instance: node.instance_id,
                            cursor: next_cursor,
                            below: Some((session, apis)),
                        };
                        self.call_api(
                            Some(&scope),
                            client,
                            Some(session),
                            &parsed_point,
                            api_layer,
                            payload,
                        )
                        .await
                    }
                    Err(err) => Err(bus_error_to_rpc(err)),
                }
            }
        }
    }

    async fn handle_stream_open(
        &self,
        params: Value,
        scope: Option<BusCallScope>,
        client: &PluginClient,
    ) -> Result<Value, JsonRpcError> {
        Self::check_scope(scope.as_ref())?;
        let req: BusStreamOpenParams = serde_json::from_value(params).map_err(|e| {
            rpc_error(
                STATUS_INVALID_ARGUMENT,
                format!("invalid bus/stream_open params: {e}"),
            )
        })?;
        let session = Self::resolve_session(scope.as_ref(), req.session)?.ok_or_else(|| {
            rpc_error(
                STATUS_PERMISSION_DENIED,
                "bus/stream_open requires a session-scoped host_capability token",
            )
        })?;
        let stream_id = req
            .stream_id
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("bus-stream:{}", next_stream_id()));
        if client.has_bus_stream(&stream_id) {
            return Err(rpc_error(
                STATUS_INVALID_ARGUMENT,
                format!("duplicate bus stream_id `{stream_id}`"),
            ));
        }
        let exact = req
            .exact
            .map(spec_from_wire)
            .transpose()
            .map_err(bus_error_to_rpc)?;
        let point_str = req.mount_point.as_ref().map(MountPoint::canonical);
        let target = match (&exact, point_str.as_deref()) {
            (Some(exact), Some(point))
                if point != format!("{}/{}", exact.namespace, exact.operation) =>
            {
                return Err(rpc_error(
                    STATUS_INVALID_ARGUMENT,
                    "mount point does not name the requested contract",
                ));
            }
            (Some(exact), _) => StreamTarget::Contract(exact),
            (None, Some(point)) => StreamTarget::Point(point),
            (None, None) => {
                return Err(rpc_error(
                    STATUS_INVALID_ARGUMENT,
                    "bus/stream_open requires mount_point or exact contract",
                ));
            }
        };
        let metadata = if req.metadata.is_null() {
            Vec::new()
        } else {
            serde_json::to_vec(&req.metadata).map_err(|e| {
                rpc_error(
                    STATUS_INVALID_ARGUMENT,
                    format!("invalid stream metadata JSON: {e}"),
                )
            })?
        };
        let limits = process_stream_limits(req.initial_byte_credit, req.initial_credit);
        let numeric_id = next_stream_id();
        let request = StreamRequest {
            stream_id: numeric_id,
            limits,
            metadata,
        };
        let engine = self
            .host
            .engine()
            .map_err(|_| bus_error_to_rpc(Error::Unavailable))?;
        let call = self.call_context(scope.as_ref(), session);
        let cancel = call.cancel.clone();
        let open = engine.open_bus_stream(call, target, req.preferred_provider.as_deref(), request);
        let res = Self::bounded(scope.as_ref(), client, open).await;
        if res.is_err() {
            cancel.cancel();
        }
        let opened = res?.map_err(bus_error_to_rpc)?;
        Self::check_scope(scope.as_ref())?;
        let provider = opened
            .peer
            .downcast::<bus_bridge::Provider>()
            .map_err(|_| bus_error_to_rpc(Error::BadReply))?;

        let host_frame_window = process_frame_credit(&limits);
        let host_byte_window = process_byte_credit(&limits);
        let record_bytes = process_record_bytes(&limits);
        let (peer_frame_credit, peer_byte_credit) = clamp_peer_stream_credits(
            req.initial_credit,
            req.initial_byte_credit,
            host_byte_window,
        );
        let caller_stream = client
            .accept_incoming_bus_stream(
                stream_id.clone(),
                host_frame_window,
                Some(host_byte_window),
                peer_frame_credit,
                peer_byte_credit,
                record_bytes,
            )
            .map_err(|e| match e {
                PluginError::Json(msg) => rpc_error(STATUS_INVALID_ARGUMENT, msg),
                other => rpc_error(STATUS_UNAVAILABLE, other.to_string()),
            })?;

        let call_lifetime = scope.as_ref().map(|s| s.cancel.clone()).unwrap_or_default();
        let caller_closed = client.closed_token();
        let provider_retired = provider.retired();
        let mut work = opened.work;
        let work_cancelled = work.cancellation().clone();
        let ended_for_release = call_lifetime.clone();
        let revoked = async move {
            let release = async {
                ended_for_release.cancelled().await;
                work.release();
                std::future::pending::<()>().await
            };
            tokio::select! {
                () = caller_closed.cancelled() => "the caller disconnected",
                () = provider_retired.cancelled() => "the provider retired",
                () = work_cancelled.cancelled() => "the session's work was cancelled",
                () = release => unreachable!("it never resolves"),
            }
        };
        tokio::spawn(bus_bridge::run_process_caller(
            numeric_id,
            caller_stream,
            *provider,
            call_lifetime,
            revoked,
        ));

        let served_point = req.mount_point.or_else(|| {
            opened
                .spec
                .as_ref()
                .and_then(|s| MountPoint::parse(&format!("{}/{}", s.namespace, s.operation)).ok())
        });
        serde_json::to_value(BusStreamOpenResult {
            stream_id,
            served_by: Some(BusMatchWire {
                provider: opened.provider,
                mount_point: served_point,
                spec: opened.spec.map(spec_to_wire),
            }),
            initial_credit: host_frame_window,
            initial_byte_credit: Some(host_byte_window),
        })
        .map_err(|e| rpc_error(STATUS_INTERNAL, format!("encode stream_open result: {e}")))
    }
}

#[async_trait]
impl BusReverseHandler for ProcessBusReverseHandler {
    async fn handle_bus(
        &self,
        method: &str,
        params: Value,
        scope: Option<BusCallScope>,
        client: &PluginClient,
    ) -> Result<Value, JsonRpcError> {
        let host = Arc::clone(&self.host);
        host.on_host(async move {
            match method {
                METHOD_BUS_DISCOVER => self.handle_discover(params, scope).await,
                METHOD_BUS_INVOKE => self.handle_invoke(params, scope, client).await,
                METHOD_BUS_INVOKE_NEXT => self.handle_invoke_next(params, scope, client).await,
                METHOD_BUS_STREAM_OPEN => self.handle_stream_open(params, scope, client).await,
                _ => Err(rpc_error(
                    STATUS_UNIMPLEMENTED,
                    format!("unsupported bus method `{method}`"),
                )),
            }
        })
        .await
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::plugin::BusStreamFrame;
    use tokio::io::{AsyncBufReadExt, BufReader, duplex};

    #[test]
    fn clamp_peer_stream_credits_bounds_oversized_and_zero_values() {
        let host_bytes = 64 * 1024;
        assert_eq!(
            clamp_peer_stream_credits(u32::MAX, Some(u64::MAX), host_bytes),
            (DEFAULT_BUS_STREAM_CREDIT_WINDOW, Some(host_bytes))
        );
        assert_eq!(
            clamp_peer_stream_credits(0, Some(0), host_bytes),
            (1, Some(1))
        );
        assert_eq!(clamp_peer_stream_credits(16, None, host_bytes), (16, None));
        assert_eq!(
            clamp_peer_stream_credits(u32::MAX, None, host_bytes),
            (DEFAULT_BUS_STREAM_CREDIT_WINDOW, None)
        );
    }

    #[tokio::test]
    async fn accept_incoming_bus_stream_with_clamped_credits_caps_host_sends() {
        let (client_io, server_io) = duplex(512 * 1024);
        let (read, write) = tokio::io::split(client_io);
        let client = PluginClient::new(read, write);
        let (peer_read, _peer_write) = tokio::io::split(server_io);
        let drain = tokio::spawn(async move {
            let mut lines = BufReader::new(peer_read).lines();
            while let Ok(Some(_)) = lines.next_line().await {}
        });

        // 1) Oversized frame & byte credits must clamp to 64 frames and host_byte_window (2048 B).
        let host_byte_window = 2048u64;
        let (peer_frame_credit, peer_byte_credit) =
            clamp_peer_stream_credits(u32::MAX, Some(u64::MAX), host_byte_window);
        let frame_stream = client
            .accept_incoming_bus_stream(
                "clamp-frames".into(),
                DEFAULT_BUS_STREAM_CREDIT_WINDOW,
                Some(host_byte_window),
                peer_frame_credit,
                peer_byte_credit,
                1024,
            )
            .unwrap();
        let small = |seq| BusStreamFrame {
            seq,
            flags: 0,
            payload: vec![b'x'; 8],
        };
        for seq in 1..=u64::from(DEFAULT_BUS_STREAM_CREDIT_WINDOW) {
            frame_stream.send(&small(seq)).await.unwrap();
        }
        let blocked_frame = tokio::time::timeout(
            Duration::from_millis(60),
            frame_stream.send(&small(u64::from(DEFAULT_BUS_STREAM_CREDIT_WINDOW) + 1)),
        )
        .await;
        assert!(
            blocked_frame.is_err(),
            "65th frame must block when peer initial_credit was u32::MAX"
        );
        frame_stream.close(0, None);

        // 2) Oversized byte credit clamps to host_byte_window even when frame permits remain.
        let byte_stream = client
            .accept_incoming_bus_stream(
                "clamp-bytes".into(),
                DEFAULT_BUS_STREAM_CREDIT_WINDOW,
                Some(host_byte_window),
                peer_frame_credit,
                peer_byte_credit,
                1024,
            )
            .unwrap();
        let large = |seq| BusStreamFrame {
            seq,
            flags: 0,
            payload: vec![b'y'; 1024],
        };
        byte_stream.send(&large(1)).await.unwrap();
        byte_stream.send(&large(2)).await.unwrap();
        let blocked_bytes =
            tokio::time::timeout(Duration::from_millis(60), byte_stream.send(&large(3))).await;
        assert!(
            blocked_bytes.is_err(),
            "3rd 1024-byte frame must block when peer initial_byte_credit was u64::MAX"
        );
        byte_stream.close(0, None);

        // 3) Legacy frame-only peer (initial_byte_credit: None) stays frame-only while clamping frames.
        let (legacy_frames, legacy_bytes) =
            clamp_peer_stream_credits(u32::MAX, None, host_byte_window);
        assert_eq!(legacy_frames, DEFAULT_BUS_STREAM_CREDIT_WINDOW);
        assert_eq!(legacy_bytes, None);
        let legacy_stream = client
            .accept_incoming_bus_stream(
                "clamp-legacy".into(),
                DEFAULT_BUS_STREAM_CREDIT_WINDOW,
                Some(host_byte_window),
                legacy_frames,
                legacy_bytes,
                1024,
            )
            .unwrap();
        legacy_stream.send(&large(1)).await.unwrap();
        legacy_stream.send(&large(2)).await.unwrap();
        legacy_stream.send(&large(3)).await.unwrap();
        legacy_stream.close(0, None);

        client.shutdown().await;
        drain.abort();
    }
}
