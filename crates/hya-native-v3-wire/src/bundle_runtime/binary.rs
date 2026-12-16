//! Synchronous leaf transforms only. All invocation and cancellation stay on
//! the host. A step cannot suspend with either side's borrowed memory.
use std::borrow::Cow;

use super::*;

/// An encoded, payload-free route (empty on finish) and the business bytes.
pub type BinaryStep<'a> = (&'a [u8], Cow<'a, [u8]>);

/// Optional typed Driver dispatch for managed generations.
pub trait BinaryDriver: Send + Sync {
    /// None requests a route. Some identifies the provider whose output is
    /// being transformed. Never block, spawn work or call back into the host.
    fn transform<'a>(
        &'a self,
        handle: Handle,
        schema: &[u8; 32],
        provider: Option<&str>,
        payload: &'a [u8],
    ) -> Result<BinaryStep<'a>, CallError>;
}

pub(super) unsafe extern "C" fn step(
    ctx: *mut c_void,
    handle: Handle,
    phase: u32,
    schema: Bytes,
    provider: Bytes,
    payload: Bytes,
    emit: BinaryEmitFn,
    user: *mut c_void,
) -> StatusCode {
    // SAFETY: The host keeps the generation and each input alive for the
    // synchronous call. Check sizes before forming potentially large slices.
    let b = unsafe { &*ctx.cast::<Bundle>() };
    let result = contain(b.host.bundle_id, || -> Result<(), CallError> {
        let driver = b.binary.as_ref().ok_or(STATUS_UNIMPLEMENTED)?;
        if handle == 0 || schema.len != 32 {
            return Err(STATUS_INVALID_ARGUMENT.into());
        }
        if provider.len > BINARY_MAX_ROUTE || payload.len > BINARY_MAX_PAYLOAD {
            return Err(STATUS_RESOURCE_EXHAUSTED.into());
        }
        let read = |v: Bytes| unsafe { slice(v.ptr, v.len) }.ok_or(STATUS_INVALID_ARGUMENT);
        let schema = read(schema)?
            .try_into()
            .map_err(|_| STATUS_INVALID_ARGUMENT)?;
        let provider = match (phase, provider.len) {
            (BINARY_BEGIN, 0) => None,
            (BINARY_FINISH, 1..) => {
                Some(std::str::from_utf8(read(provider)?).map_err(|_| STATUS_INVALID_ARGUMENT)?)
            }
            _ => return Err(STATUS_INVALID_ARGUMENT.into()),
        };
        let (route, output) = driver.transform(handle, schema, provider, read(payload)?)?;
        if route.len() > BINARY_MAX_ROUTE || output.len() > BINARY_MAX_PAYLOAD {
            return Err(STATUS_RESOURCE_EXHAUSTED.into());
        }
        if route.is_empty() != provider.is_some() {
            return Err(STATUS_INTERNAL.into());
        }
        // SAFETY: user and emit belong to this call. The host consumes both
        // borrowed slices before returning and cannot retain them.
        unsafe { emit(user, bytes(route), bytes(&output)) };
        Ok(())
    });
    match result {
        Ok(Ok(())) => STATUS_OK,
        Ok(Err(e)) if e.code != STATUS_OK => e.code,
        Ok(Err(_)) => STATUS_INTERNAL,
        Err(message) => {
            b.host.log_panic(&message, b.log);
            STATUS_INTERNAL
        }
    }
}
