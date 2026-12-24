//! Streams to the mounts of a JS `ProcessBus` v2 child.
use super::stream::{accept_budget, conduit_ref};
use crate::app::bus_bridge;
use crate::app::host_runtime::AppHostRuntime;
use crate::app::host_runtime::bus::{Access, Dispatch};
use crate::engine::hya_bus::{
    CallContext, Error, Spec, StreamEndpoint, StreamHandler, StreamPeer, StreamRequest,
};
use crate::engine::mount_table::MountNode;
use crate::plugin::messages::{BusSpecWire, BusStreamOpenParams, DEFAULT_BUS_STREAM_CREDIT_WINDOW};
use crate::plugin::{PluginConn, PluginError, protocol::codes};
use futures::future::BoxFuture;
use hya_domain::domain::bus_mount::{
    CapabilitySpecDecl, MountExportDecl, MountPoint, SystemMountKind,
};
use serde_json::Value;
use std::sync::{Arc, Weak};

struct Process {
    conn: Weak<PluginConn>,
    access: Arc<Access>,
    provider: String,
}

/// The contract that a declaration identifies completely.
fn contract(decl: &CapabilitySpecDecl) -> Option<Spec> {
    let mut schema_sha256 = [0; 32];
    hex::decode_to_slice(decl.schema_sha256.as_deref()?, &mut schema_sha256).ok()?;
    Some(Spec {
        namespace: decl.namespace.clone(),
        operation: decl.operation.clone(),
        major: decl.major,
        revision: decl.revision?,
        schema_sha256,
    })
}

/// Handlers for the mounts in `nodes` that accept streams.
pub(crate) fn streams(
    provider: &str,
    conn: &Arc<PluginConn>,
    declared: &[MountExportDecl],
    nodes: &[MountNode],
    host: &AppHostRuntime,
) -> Vec<StreamHandler> {
    let endpoint = Arc::new(Process {
        conn: Arc::downgrade(conn),
        access: host.bus.clone(),
        provider: provider.to_owned(),
    });
    nodes
        .iter()
        .filter(|node| node.supports_stream && !is_tool(&node.point))
        .map(|node| StreamHandler {
            point: node.point.clone(),
            spec: conn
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
                .and_then(contract),
            endpoint: endpoint.clone(),
        })
        .collect()
}

/// A tool runs through its own export, never through the bus.
pub(super) fn is_tool(point: &str) -> bool {
    matches!(
        MountPoint::parse(point),
        Ok(MountPoint::System {
            kind: SystemMountKind::Tool,
            ..
        })
    )
}

fn error(error: PluginError) -> Error {
    match error {
        PluginError::Rpc { code, .. } if code == codes::METHOD_NOT_FOUND => Error::Unsupported,
        PluginError::Rpc { .. } => Error::Refused,
        PluginError::Timeout { .. } => Error::Deadline,
        PluginError::Json(_) => Error::BadReply,
        _ => Error::Unavailable,
    }
}

impl StreamEndpoint for Process {
    fn open_stream<'a>(
        &'a self,
        ctx: CallContext,
        spec: Option<&'a Spec>,
        request: StreamRequest,
    ) -> BoxFuture<'a, Result<StreamPeer, Error>> {
        Box::pin(async move {
            let conn = self.conn.upgrade().ok_or(Error::Unavailable)?;
            let target = Dispatch {
                access: ctx.access,
                caller: &ctx.caller,
                provider: &self.provider,
                point: ctx.mount_point.as_deref(),
                session: ctx.session,
            };
            if !self.access.policy.snapshot().permits(target, spec) {
                return Err(Error::Denied);
            }
            let metadata = if request.metadata.is_empty() {
                Value::Null
            } else {
                serde_json::from_slice(&request.metadata).map_err(|_| Error::Invalid)?
            };
            let params = BusStreamOpenParams {
                // The child names the streams it opens itself.
                stream_id: Some(format!("host-stream:{}", request.stream_id)),
                mount_point: ctx
                    .mount_point
                    .as_deref()
                    .map(MountPoint::parse)
                    .transpose()
                    .map_err(|_| Error::Invalid)?,
                exact: spec.map(|s| BusSpecWire {
                    namespace: s.namespace.clone(),
                    operation: s.operation.clone(),
                    major: s.major,
                    revision: s.revision,
                    schema_sha256: Some(hex::encode(s.schema_sha256)),
                }),
                preferred_provider: None,
                initial_credit: DEFAULT_BUS_STREAM_CREDIT_WINDOW,
                metadata,
                session: Some(ctx.session),
                host_capability: None,
            };
            let budget = accept_budget(&ctx)?;
            let record_bytes = conduit_ref(&request.limits).max_record_bytes as usize;
            // The child may have to restart before it can answer.
            let opening = conn.open_bus_stream(params, record_bytes, budget);
            let opening = tokio::time::timeout(budget, opening);
            let stream = tokio::select! {
                biased;
                () = ctx.cancel.cancelled() => return Err(Error::Cancelled),
                opened = opening => opened.map_err(|_| Error::Deadline)?.map_err(error)?,
            };
            Ok(Box::new(bus_bridge::Provider::Process(stream)) as StreamPeer)
        })
    }
}
