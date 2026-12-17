//! A binary driver borrows the directory attached to its native generation.
//! The consumer supplies the route, while Directory::invoke still makes
//! every policy, binding, retirement and provider decision.
use std::sync::Arc;

use super::{BusContext, Directory};
use crate::app::native_rpc::{Peer, rpc_error};
use crate::engine::hya_bus::MAX_PAYLOAD;
use crate::tool::host_runtime::{BinaryDriverReport, BinaryDriverRequest, HostError};
use hya_native_v3_wire::ffi::{STATUS_DEADLINE_EXCEEDED, STATUS_UNIMPLEMENTED};
use tokio_util::sync::CancellationToken;

impl Directory {
    pub(in crate::app::native_v3) async fn run_binary(
        self: &Arc<Self>,
        peer: &Peer,
        handle: u64,
        request: BinaryDriverRequest,
        cancel: CancellationToken,
    ) -> Result<BinaryDriverReport, HostError> {
        if request.payload.len() > MAX_PAYLOAD {
            return Err(HostError::InvalidInput(
                "binary driver input exceeds the bus limit".into(),
            ));
        }
        let mut ctx = BusContext {
            session: request.session,
            deadline_mono_ns: request.deadline_mono_ns,
            cancel,
        };
        ctx.inherit_deadline();
        // A cached descriptor cannot attest a directory grant. The live
        // client checks it after activation, before entering the transform.
        let caller = self.live_caller(&ctx).map_err(binary_error)?;
        // Keep the service START barrier, even for an already loaded plugin.
        // No native invocation exists yet, so resolution can be interrupted.
        let resolve = peer.resolve(true);
        let (client, _) = tokio::select! {
            biased;
            () = ctx.cancel.cancelled() => return Err(HostError::Cancelled),
            () = caller.bus.retiring() => return Err(HostError::Unavailable("driver retired".into())),
            result = async {
                if let Some(remaining) = ctx.remaining() {
                    tokio::time::timeout(remaining, resolve).await
                        .map_err(|_| HostError::Unavailable("binary driver deadline elapsed".into()))?
                } else {
                    resolve.await
                }
            } => result?,
        };
        let reply = client
            .run_binary_driver(
                handle,
                ctx,
                request.schema_sha256,
                request.payload,
                self.clone(),
            )
            .await
            .map_err(binary_error)?;
        let selected = reply
            .served_by
            .ok_or_else(|| HostError::Internal("missing bus identity".into()))?;
        let exact = selected
            .spec
            .ok_or_else(|| HostError::Internal("missing bus contract".into()))?;
        Ok(BinaryDriverReport {
            provider: selected.provider,
            revision: exact.revision,
            payload: reply.payload,
        })
    }
}

fn binary_error(error: hya_native_v3_wire::rpc::CallError) -> HostError {
    match error.code {
        STATUS_UNIMPLEMENTED => HostError::Unavailable("binary driver unavailable".into()),
        STATUS_DEADLINE_EXCEEDED => HostError::Unavailable("binary driver deadline elapsed".into()),
        _ => rpc_error(error),
    }
}
