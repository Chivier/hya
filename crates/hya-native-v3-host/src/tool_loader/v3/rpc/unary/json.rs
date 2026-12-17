//! Synchronous projections for ordinary JSON Driver.Run. Arguments stay
//! in the host. Only the selected business payload crosses the await.
use std::{ffi::c_void, ptr, sync::Arc};

use hya_native_v3_wire::{
    ffi::*, panic::contain, rpc::CallError, wire::host::InvokeCapabilityRequest,
};
use serde_json::Value;

use super::{Lease, Outbound, bytes, decode_route, slice};
use crate::tool_loader::v3::{BusContext, BusHost};

impl Outbound {
    pub(in crate::tool_loader::v3) async fn try_json_driver(
        self: &Arc<Self>,
        handle: u64,
        mut ctx: BusContext,
        args: &mut Value,
        directory: Arc<dyn BusHost>,
    ) -> Result<Option<String>, CallError> {
        let Some(step) = self.table.json_driver else {
            return Ok(None);
        };
        let lease = Lease::acquire(self, handle, &mut ctx)?;
        let _lifetime = ctx.cancel.clone().drop_guard();
        let mut input = Input {
            args,
            request: None,
            last_text: None,
            reuse: None,
        };
        // SAFETY: the lease pins ctx. The stack and argument borrows are
        // valid for the entire synchronous step, with no concurrent callbacks.
        let status = unsafe {
            step(
                self.table.ctx,
                handle,
                JSON_BEGIN,
                STATUS_OK,
                bytes(&[]),
                bytes(&[]),
                Some(get),
                begin,
                ptr::from_mut(&mut input).cast(),
            )
        };
        ctx.check()?;
        if status == STATUS_UNIMPLEMENTED && input.request.is_none() {
            return Ok(None);
        }
        if status != STATUS_OK {
            return Err(status.into());
        }
        let mut request = input.request.ok_or(STATUS_DATA_LOSS)??;
        if let Some(key) = input.reuse {
            // No native code can still borrow the string after BEGIN.
            // Do not take it on decline or while emit is on the stack.
            let Some(Value::String(s)) = args.get_mut(&key) else {
                return Err(STATUS_INTERNAL.into());
            };
            request.payload = std::mem::take(s).into_bytes();
        }
        let (lease, reply) = lease.invoke(&ctx, request, directory).await?;
        let (code, provider, payload) = match &reply {
            Ok(r) => (
                STATUS_OK,
                r.served_by
                    .as_ref()
                    .ok_or(STATUS_DATA_LOSS)?
                    .provider
                    .as_bytes(),
                r.payload.as_slice(),
            ),
            Err(e) if e.code != STATUS_OK => (e.code, &[][..], &[][..]),
            Err(_) => return Err(STATUS_DATA_LOSS.into()),
        };
        let mut output: Output = None;
        // SAFETY: reply and output outlive the call. No argument lookup
        // is exported during FINISH, including for a failed invocation.
        let status = unsafe {
            step(
                lease.owner.table.ctx,
                handle,
                JSON_FINISH,
                code,
                bytes(provider),
                bytes(payload),
                None,
                finish,
                ptr::from_mut(&mut output).cast(),
            )
        };
        ctx.check()?;
        if status != STATUS_OK {
            return Err(status.into());
        }
        Ok(Some(output.ok_or(STATUS_DATA_LOSS)??))
    }
}

struct Input<'a> {
    args: &'a Value,
    last_text: Option<(&'a str, &'a str)>,
    reuse: Option<String>,
    request: Option<Result<InvokeCapabilityRequest, StatusCode>>,
}

unsafe extern "C" fn get(user: *mut c_void, key: Bytes, out: *mut Bytes) -> u32 {
    if key.len > BINARY_MAX_ROUTE || out.is_null() {
        return JSON_OTHER;
    }
    // SAFETY: only BEGIN receives get. The key is borrowed for this call,
    // and a string points into the original, immutable argument object.
    let input = unsafe { &mut *user.cast::<Input<'_>>() };
    let Some(key) = (unsafe { slice(key.ptr, key.len) }).and_then(|s| std::str::from_utf8(s).ok())
    else {
        return JSON_OTHER;
    };
    match input
        .args
        .as_object()
        .and_then(|map| map.get_key_value(key))
    {
        Some((name, Value::String(text))) => {
            input.last_text = Some((name, text));
            unsafe { out.write(bytes(text.as_bytes())) };
            JSON_TEXT
        }
        Some((_, Value::Bool(true))) => JSON_TRUE,
        Some((_, Value::Bool(false))) => JSON_FALSE,
        None => JSON_MISSING,
        _ => JSON_OTHER,
    }
}

unsafe extern "C" fn begin(user: *mut c_void, route: Bytes, payload: Bytes) {
    // SAFETY: BEGIN lends the descriptors and exclusive access to the slot.
    let input = unsafe { &mut *user.cast::<Input<'_>>() };
    let result = contain("JSON driver begin", || {
        if input.request.is_some() || route.len == 0 {
            return Err(STATUS_DATA_LOSS);
        }
        if route.len > BINARY_MAX_ROUTE || payload.len > BINARY_MAX_PAYLOAD {
            return Err(STATUS_RESOURCE_EXHAUSTED);
        }
        let mut req =
            decode_route(unsafe { slice(route.ptr, route.len) }.ok_or(STATUS_DATA_LOSS)?)?;
        let payload = unsafe { slice(payload.ptr, payload.len) }.ok_or(STATUS_DATA_LOSS)?;
        // The plugin may return an owned transform, a sub-slice, or any
        // earlier field. Reuse only an exact alias of the last string loan.
        if let Some((name, text)) = input.last_text
            && payload.len() >= 256
            && ptr::eq(payload, text.as_bytes())
        {
            input.reuse = Some(name.to_owned());
        } else {
            req.payload = payload.to_vec();
        }
        Ok(req)
    });
    input.request = Some(result.unwrap_or(Err(STATUS_INTERNAL)));
}

type Output = Option<Result<String, StatusCode>>;

unsafe extern "C" fn finish(user: *mut c_void, route: Bytes, stdout: Bytes) {
    // SAFETY: FINISH lends stdout and the exclusive slot until we return.
    let output = unsafe { &mut *user.cast::<Output>() };
    let result = contain("JSON driver finish", || {
        if output.is_some() || route.len != 0 {
            return Err(STATUS_DATA_LOSS);
        }
        if stdout.len > JSON_MAX_STDOUT {
            return Err(STATUS_RESOURCE_EXHAUSTED);
        }
        let data = unsafe { slice(stdout.ptr, stdout.len) }.ok_or(STATUS_DATA_LOSS)?;
        hya_native_v3_wire::codec::utf8(data)
            .map(str::to_owned)
            .map_err(|_| STATUS_DATA_LOSS)
    });
    *output = Some(result.unwrap_or(Err(STATUS_INTERNAL)));
}
