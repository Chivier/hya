//! Two bounded native transformations around exactly one authorized directory
//! request. The plugin never borrows a Rust object or an asynchronous callback.

use std::ffi::c_void;
use std::pin::Pin;
use std::ptr;
use std::sync::Arc;
use std::task::{Context, Poll};

use futures::future::BoxFuture;
use tokio_util::sync::CancellationToken;

use hya_native_v3_wire::{
    ffi::*,
    panic::contain,
    rpc::CallError,
    wire::host::{InvokeCapabilityRequest, InvokeCapabilityResponse},
};
use prost::Message;

use super::{Outbound, Pending, bytes, lock, next_call_id, slice};
use crate::tool_loader::v3::{BusContext, BusHost};

/// Keep the generation callable through both steps, including across the
/// provider await. Closing the generation cancels the child, never the caller.
struct Lease {
    owner: Arc<Outbound>,
    id: u64,
    step: BinaryDriverFn,
    handle: u64,
    schema: [u8; 32],
}

impl Drop for Lease {
    fn drop(&mut self) {
        lock(&self.owner.state).active.remove(&self.id);
        self.owner.changed.notify_waiters();
    }
}

impl Outbound {
    pub(in crate::tool_loader::v3) async fn run_binary_driver(
        self: &Arc<Self>,
        handle: u64,
        mut ctx: BusContext,
        schema: [u8; 32],
        payload: Vec<u8>,
        directory: Arc<dyn BusHost>,
    ) -> Result<InvokeCapabilityResponse, CallError> {
        if payload.len() > BINARY_MAX_PAYLOAD {
            return Err(STATUS_RESOURCE_EXHAUSTED.into());
        }
        ctx.inherit_deadline();
        ctx.check()?;
        ctx.cancel = ctx.cancel.child_token();
        let id = next_call_id().ok_or(STATUS_RESOURCE_EXHAUSTED)?;
        let lease = {
            let mut state = lock(&self.state);
            if !state.accepting || !state.callable {
                return Err(STATUS_UNAVAILABLE.into());
            }
            let step = self.table.binary_driver.ok_or(STATUS_UNIMPLEMENTED)?;
            state.active.insert(
                id,
                Pending {
                    binary_cancel: Some(ctx.cancel.clone()),
                    ..Default::default()
                },
            );
            Lease {
                owner: Arc::clone(self),
                id,
                step,
                handle,
                schema,
            }
        };
        let _lifetime = ctx.cancel.clone().drop_guard();
        let (route, payload) = lease.transform(&ctx, None, payload)?;
        let mut req = route.ok_or(STATUS_DATA_LOSS)?;
        let spec = req.exact.as_ref().ok_or(STATUS_INVALID_ARGUMENT)?;
        if spec.schema_sha256 != schema {
            return Err(STATUS_INVALID_ARGUMENT.into());
        }
        let expected = spec.clone();
        let preferred = req.preferred_provider.clone();
        req.payload = payload;
        ctx.check()?;
        let child = ctx.clone();
        let dispatch = Dispatch {
            job: Some(Box::pin(async move {
                let reply = directory.invoke(child, req).await?;
                Ok((lease, reply))
            })),
            runtime: &self.runtime,
            cancel: &ctx.cancel,
            run: super::control::current_run(),
        };
        let (lease, mut reply) = ctx.dispatch_until_deadline(dispatch).await?;
        let served = reply.served_by.as_ref().ok_or(STATUS_DATA_LOSS)?;
        if served.provider.is_empty()
            || served.provider.len() > BINARY_MAX_ROUTE
            || preferred.as_ref().is_some_and(|p| *p != served.provider)
            || served.spec.as_ref() != Some(&expected)
        {
            return Err(STATUS_DATA_LOSS.into());
        }
        reply.payload = lease
            .transform(&ctx, Some(&served.provider), reply.payload)?
            .1;
        Ok(reply)
    }
}

type Terminal = Result<(Lease, InvokeCapabilityResponse), CallError>;

/// Poll on the calling task normally. If its waiter disappears, hand the
/// same pinned provider future and the driver's lease to the generation
/// runtime. A drop may happen outside Tokio or on a different runtime.
struct Dispatch<'a> {
    job: Option<BoxFuture<'static, Terminal>>,
    runtime: &'a tokio::runtime::Handle,
    cancel: &'a CancellationToken,
    run: Option<&'static crate::tool::deadline::RunDeadline>,
}

impl Future for Dispatch<'_> {
    type Output = Terminal;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Terminal> {
        // Take first so a panic or a terminal result can never be repolled.
        let Some(mut job) = self.job.take() else {
            unreachable!("binary dispatch polled after completion")
        };
        let result = job.as_mut().poll(cx);
        if result.is_pending() {
            self.job = Some(job);
        }
        result
    }
}

impl Drop for Dispatch<'_> {
    fn drop(&mut self) {
        if let Some(job) = self.job.take() {
            self.cancel.cancel();
            self.runtime.spawn(super::control::RUN.scope(self.run, job));
        }
    }
}

impl Lease {
    fn transform(
        &self,
        ctx: &BusContext,
        provider: Option<&str>,
        payload: Vec<u8>,
    ) -> Result<(Option<InvokeCapabilityRequest>, Vec<u8>), CallError> {
        ctx.check()?;
        if payload.len() > BINARY_MAX_PAYLOAD {
            return Err(STATUS_RESOURCE_EXHAUSTED.into());
        }
        let phase = if provider.is_some() {
            BINARY_FINISH
        } else {
            BINARY_BEGIN
        };
        let mut output = Emission {
            phase,
            input: &payload,
            result: None,
        };
        // SAFETY: the live lease prevents finish. This synchronous ABI lends
        // inputs and a stack slot exclusively until this function returns.
        let status = unsafe {
            (self.step)(
                self.owner.table.ctx,
                self.handle,
                phase,
                bytes(&self.schema),
                bytes(provider.unwrap_or_default().as_bytes()),
                bytes(&payload),
                emit,
                ptr::from_mut(&mut output).cast(),
            )
        };
        ctx.check()?;
        if status != STATUS_OK {
            return Err(status.into());
        }
        let out = output.result.ok_or(STATUS_DATA_LOSS)??;
        Ok((out.route, out.replacement.unwrap_or(payload)))
    }
}

struct Output {
    route: Option<InvokeCapabilityRequest>,
    replacement: Option<Vec<u8>>,
}

struct Emission<'a> {
    phase: u32,
    input: &'a [u8],
    result: Option<Result<Output, StatusCode>>,
}

unsafe extern "C" fn emit(user: *mut c_void, route: Bytes, payload: Bytes) {
    // SAFETY: the ABI requires synchronous, non-overlapping callbacks using
    // the exact user pointer and descriptors live until this callback returns.
    let output = unsafe { &mut *user.cast::<Emission<'_>>() };
    let result = contain("binary driver emit", || {
        if output.result.is_some() {
            return Err(STATUS_DATA_LOSS);
        }
        if route.len > BINARY_MAX_ROUTE || payload.len > BINARY_MAX_PAYLOAD {
            return Err(STATUS_RESOURCE_EXHAUSTED);
        }
        let route = unsafe { slice(route.ptr, route.len) }.ok_or(STATUS_DATA_LOSS)?;
        let payload = unsafe { slice(payload.ptr, payload.len) }.ok_or(STATUS_DATA_LOSS)?;
        let route = match (output.phase, route.is_empty()) {
            (BINARY_BEGIN, false) => {
                let req = InvokeCapabilityRequest::decode(route).map_err(|_| STATUS_DATA_LOSS)?;
                if !req.payload.is_empty() {
                    return Err(STATUS_DATA_LOSS);
                }
                Some(req)
            }
            (BINARY_FINISH, true) => None,
            _ => return Err(STATUS_DATA_LOSS),
        };
        // The input is already owned by the host. Only preserve a new buffer
        // if the transform emitted something other than this exact slice.
        let replacement = (!ptr::eq(output.input, payload)).then(|| payload.to_vec());
        Ok(Output { route, replacement })
    });
    output.result = Some(result.unwrap_or(Err(STATUS_INTERNAL)));
}
