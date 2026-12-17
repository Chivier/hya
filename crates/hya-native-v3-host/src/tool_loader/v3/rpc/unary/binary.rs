//! Two bounded native transformations around exactly one authorized directory
//! request. The plugin never borrows a Rust object or an asynchronous callback.

use std::ffi::c_void;
use std::ptr;
use std::sync::Arc;

use hya_native_v3_wire::{
    ffi::*,
    panic::contain,
    rpc::CallError,
    wire::host::{InvokeCapabilityRequest, InvokeCapabilityResponse},
};

use super::{Lease, Outbound, bytes, decode_route, slice};
use crate::tool_loader::v3::{BusContext, BusHost};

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
        let step = self.table.binary_driver.ok_or(STATUS_UNIMPLEMENTED)?;
        let lease = Lease::acquire(self, handle, &mut ctx)?;
        let _lifetime = ctx.cancel.clone().drop_guard();
        let (route, payload) = lease.transform(step, &schema, &ctx, None, payload)?;
        let mut req = route.ok_or(STATUS_DATA_LOSS)?;
        if req
            .exact
            .as_ref()
            .is_none_or(|spec| spec.schema_sha256 != schema)
        {
            return Err(STATUS_INVALID_ARGUMENT.into());
        }
        req.payload = payload;
        let (lease, reply) = lease.invoke(&ctx, req, directory).await?;
        let mut reply = reply?;
        let served = reply.served_by.as_ref().ok_or(STATUS_DATA_LOSS)?;
        reply.payload = lease
            .transform(step, &schema, &ctx, Some(&served.provider), reply.payload)?
            .1;
        Ok(reply)
    }
}

impl Lease {
    fn transform(
        &self,
        step: BinaryDriverFn,
        schema: &[u8; 32],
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
            step(
                self.owner.table.ctx,
                self.handle,
                phase,
                bytes(schema),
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
            (BINARY_BEGIN, false) => Some(decode_route(route)?),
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
