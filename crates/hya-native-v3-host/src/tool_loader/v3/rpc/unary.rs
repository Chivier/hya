//! Both synchronous Driver adapters share admission, one authorized invocation
//! and its generation lease. Only argument and reply transformations differ.
mod binary;
mod json;

use super::{Outbound, Pending, bytes, lock, next_call_id, slice};
use crate::tool_loader::v3::{BusContext, BusHost};
use hya_native_v3_wire::{
    ffi::*,
    rpc::CallError,
    wire::host::{InvokeCapabilityRequest, InvokeCapabilityResponse},
};
use prost::Message;
use std::sync::Arc;

struct Lease {
    owner: Arc<Outbound>,
    id: u64,
    handle: u64,
}

impl Drop for Lease {
    fn drop(&mut self) {
        lock(&self.owner.state).active.remove(&self.id);
        self.owner.changed.notify_waiters();
    }
}

fn decode_route(route: &[u8]) -> Result<InvokeCapabilityRequest, StatusCode> {
    let req = InvokeCapabilityRequest::decode(route).map_err(|_| STATUS_DATA_LOSS)?;
    if !req.payload.is_empty() {
        return Err(STATUS_DATA_LOSS);
    }
    Ok(req)
}

impl Lease {
    fn acquire(
        owner: &Arc<Outbound>,
        handle: u64,
        ctx: &mut BusContext,
    ) -> Result<Self, CallError> {
        ctx.inherit_deadline();
        ctx.check()?;
        ctx.cancel = ctx.cancel.child_token();
        let id = next_call_id().ok_or(STATUS_RESOURCE_EXHAUSTED)?;
        let mut state = lock(&owner.state);
        if !state.accepting || !state.callable {
            return Err(STATUS_UNAVAILABLE.into());
        }
        state.active.insert(
            id,
            Pending {
                unary_cancel: Some(ctx.cancel.clone()),
                ..Default::default()
            },
        );
        Ok(Self {
            owner: Arc::clone(owner),
            id,
            handle,
        })
    }

    // Separate the provider's status (which a JSON handler may format)
    // from cancellation, bad routing, or a malformed native response.
    async fn invoke(
        self,
        ctx: &BusContext,
        req: InvokeCapabilityRequest,
        directory: Arc<dyn BusHost>,
    ) -> Result<(Self, Result<InvokeCapabilityResponse, CallError>), CallError> {
        let expected = req.exact.as_ref().ok_or(STATUS_INVALID_ARGUMENT)?.clone();
        let preferred = req.preferred_provider.clone();
        let child = ctx.clone();
        let owner = Arc::clone(&self.owner);
        let dispatch = async move {
            let reply = directory.invoke(child, req).await;
            Ok((self, reply))
        };
        let (lease, result) = ctx
            .dispatch_until_deadline(dispatch, &owner.runtime, &owner.bus_drains)
            .await?;
        if let Ok(reply) = &result {
            let served = reply.served_by.as_ref().ok_or(STATUS_DATA_LOSS)?;
            if served.provider.is_empty()
                || served.provider.len() > BINARY_MAX_ROUTE
                || preferred.as_ref().is_some_and(|p| *p != served.provider)
                || served.spec.as_ref() != Some(&expected)
            {
                return Err(STATUS_DATA_LOSS.into());
            }
            if reply.payload.len() > BINARY_MAX_PAYLOAD {
                return Err(STATUS_RESOURCE_EXHAUSTED.into());
            }
        }
        Ok((lease, result))
    }
}
