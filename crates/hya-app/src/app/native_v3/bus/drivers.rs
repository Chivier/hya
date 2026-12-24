//! A single-call driver borrows the directory attached to its native generation.
//! The consumer supplies the route, while Directory::invoke still makes
//! every policy, binding, retirement and provider decision.
use std::sync::Arc;

use super::{BusContext, Directory};
use crate::app::native_rpc::{Peer, envelope_overflow_error, rpc_error};
use crate::engine::hya_bus::MAX_PAYLOAD;
use crate::tool::call_chain::CallChain;
use crate::tool::host_runtime::{
    BinaryDriverReport, BinaryDriverRequest, DriverReport, DriverRequest, HostError,
};
use crate::tool_loader::{HOST_MESSAGE_BYTES, V3Client};
use hya_native_v3_wire::ffi::{STATUS_DEADLINE_EXCEEDED, STATUS_UNIMPLEMENTED};
use hya_native_v3_wire::{
    dispatch::bundle::driver, ffi::ENCODING_PROTOBUF, rpc::Packet, wire::bundle::RunResponse,
};
use tokio_util::sync::CancellationToken;

impl Directory {
    /// `None` means the calling generation is retired. A pinned binding may
    /// still use its ordinary Run, but no new bus route may start.
    async fn activate_driver(
        &self,
        peer: &Peer,
        ctx: &mut BusContext,
    ) -> Result<Option<(V3Client, u32)>, HostError> {
        ctx.inherit_deadline();
        ctx.check().map_err(driver_error)?;
        // A cached descriptor cannot attest a directory grant. The live
        // client checks it after activation, before entering the transform.
        let Some(caller) = self.caller.upgrade().filter(|c| !c.bus.closed()) else {
            return Ok(None);
        };
        // Keep the service START barrier, even for an already loaded plugin.
        // No native invocation exists yet, so resolution can be interrupted.
        let resolve = peer.resolve(true);
        tokio::select! {
            biased;
            () = ctx.cancel.cancelled() => Err(HostError::Cancelled),
            () = caller.bus.retiring() => Ok(None),
            result = async {
                if let Some(remaining) = ctx.remaining() {
                    tokio::time::timeout(remaining, resolve).await
                        .map_err(|_| HostError::Unavailable("driver activation deadline elapsed".into()))?
                } else {
                    resolve.await
                }
            } => result.map(Some),
        }
    }

    pub(in crate::app::native_v3) async fn try_json(
        self: &Arc<Self>,
        peer: &Peer,
        handle: u64,
        request: &mut DriverRequest,
        cancel: &CancellationToken,
    ) -> Result<Option<DriverReport>, HostError> {
        let mut ctx = BusContext {
            session: Some(request.session),
            deadline_mono_ns: 0,
            cancel: cancel.clone(),
            layer: None,
            call_chain: CallChain::new(),
        };
        // The projection is optional, so a retired caller falls back to Run.
        let Some((client, encoding)) = self.activate_driver(peer, &mut ctx).await? else {
            return Ok(None);
        };
        let Some(stdout) = client
            .try_json_driver(handle, ctx, &mut request.args, self.clone())
            .await
            .map_err(driver_error)?
        else {
            return Ok(None);
        };
        // Keep RunResponse's encoded control limit even when the native peer
        // supplies stdout directly. Only encode near the worst-case boundary.
        let safe = if encoding == ENCODING_PROTOBUF {
            HOST_MESSAGE_BYTES - 8
        } else {
            (HOST_MESSAGE_BYTES - 32) / 6
        };
        if stdout.len() > safe {
            let packet = Packet::<_, ()>::new(RunResponse {
                stdout: stdout.clone(),
                ..Default::default()
            });
            let len = packet.encode(encoding).map_err(rpc_error)?.message.len();
            if len > HOST_MESSAGE_BYTES {
                return Err(rpc_error(envelope_overflow_error(
                    "reply",
                    driver::RUN.id.interface,
                    driver::RUN.id.method,
                    Some(driver::RUN.name()),
                    len,
                    HOST_MESSAGE_BYTES,
                )));
            }
        }
        Ok(Some(DriverReport {
            stdout,
            stderr: String::new(),
            exit_code: 0,
        }))
    }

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
            session: Some(request.session),
            deadline_mono_ns: request.deadline_mono_ns,
            cancel,
            layer: None,
            call_chain: CallChain::new(),
        };
        let (client, _) = self
            .activate_driver(peer, &mut ctx)
            .await?
            .ok_or_else(|| HostError::Unavailable("driver retired".into()))?;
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

fn driver_error(error: hya_native_v3_wire::rpc::CallError) -> HostError {
    match error.code {
        STATUS_DEADLINE_EXCEEDED => HostError::Unavailable("driver deadline elapsed".into()),
        _ => rpc_error(error),
    }
}
