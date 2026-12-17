//! Bounded JSON Driver transforms. The host owns the decoded arguments and
//! the invocation. No Rust value or future crosses the native boundary.
use super::*;

struct Lookup {
    get: JsonGetFn,
    user: *mut c_void,
}

/// Read-only top-level object members borrowed during the current BEGIN step.
pub struct JsonArgs<'a>(&'a Lookup);

impl<'a> JsonArgs<'a> {
    fn member(&self, key: &str) -> (u32, Bytes) {
        let mut text = EMPTY;
        if key.len() > BINARY_MAX_ROUTE {
            return (JSON_MISSING, text);
        }
        // SAFETY: Lookup only exists during BEGIN. The host reads key and
        // writes text synchronously, lending any returned string until return.
        let kind = unsafe { (self.0.get)(self.0.user, bytes(key.as_bytes()), &mut text) };
        (kind, text)
    }

    /// Whether a member is present, including an explicit null.
    pub fn contains_key(&self, key: &str) -> bool {
        self.member(key).0 != JSON_MISSING
    }

    /// Borrow a UTF-8 string, or return None for missing or non-text members.
    pub fn text(&self, key: &str) -> Option<&'a str> {
        let (JSON_TEXT, text) = self.member(key) else {
            return None;
        };
        // SAFETY: The host keeps the returned bytes immutable until BEGIN
        // returns. This lifetime is bounded by the local Lookup.
        crate::codec::utf8(unsafe { slice(text.ptr, text.len) }?).ok()
    }

    /// Read a boolean, or return None for missing or non-boolean members.
    pub fn boolean(&self, key: &str) -> Option<bool> {
        match self.member(key).0 {
            JSON_TRUE => Some(true),
            JSON_FALSE => Some(false),
            _ => None,
        }
    }
}

/// Synchronous, bounded, side-effect-free steps around one directory call.
/// No step may retain host borrows, block, schedule work or re-enter the host.
pub trait JsonDriver: Send + Sync {
    /// Select an exact route and business payload. Return Ok(None) only to
    /// decline before dispatch, allowing the host to use ordinary Run.
    fn begin<'a>(
        &'a self,
        handle: Handle,
        args: JsonArgs<'a>,
    ) -> Result<Option<BinaryStep<'a>>, CallError>;

    /// Format the selected provider and payload, or the directory error,
    /// as stdout. This step may be omitted on cancellation.
    fn finish(
        &self,
        handle: Handle,
        reply: Result<(&str, &[u8]), StatusCode>,
    ) -> Result<String, CallError>;
}

pub(super) unsafe extern "C" fn step(
    ctx: *mut c_void,
    handle: Handle,
    phase: u32,
    status: StatusCode,
    provider: Bytes,
    payload: Bytes,
    get: Option<JsonGetFn>,
    emit: BinaryEmitFn,
    user: *mut c_void,
) -> StatusCode {
    // SAFETY: The host holds this generation live for the synchronous step.
    let b = unsafe { &*ctx.cast::<Bundle>() };
    let result = contain(b.host.bundle_id, || -> Result<StatusCode, CallError> {
        let driver = b.json.as_ref().ok_or(STATUS_FAILED_PRECONDITION)?;
        if handle == 0 {
            return Err(STATUS_INVALID_ARGUMENT.into());
        }
        match (phase, get) {
            (JSON_BEGIN, Some(get))
                if status == STATUS_OK && provider.len == 0 && payload.len == 0 =>
            {
                let lookup = Lookup { get, user };
                let Some((route, input)) = driver.begin(handle, JsonArgs(&lookup))? else {
                    return Ok(STATUS_UNIMPLEMENTED);
                };
                if route.is_empty() {
                    return Err(STATUS_INTERNAL.into());
                }
                if route.len() > BINARY_MAX_ROUTE || input.len() > BINARY_MAX_PAYLOAD {
                    return Err(STATUS_RESOURCE_EXHAUSTED.into());
                }
                // SAFETY: The host consumes the borrowed slices immediately.
                unsafe { emit(user, bytes(route), bytes(&input)) };
            }
            (JSON_FINISH, None) => {
                if provider.len > BINARY_MAX_ROUTE || payload.len > BINARY_MAX_PAYLOAD {
                    return Err(STATUS_RESOURCE_EXHAUSTED.into());
                }
                let reply = match (status, provider.len, payload.len) {
                    (STATUS_OK, 1.., _) => {
                        // SAFETY: Both input slices are borrowed for this step only.
                        let read = |v: Bytes| {
                            unsafe { slice(v.ptr, v.len) }.ok_or(STATUS_INVALID_ARGUMENT)
                        };
                        let name = std::str::from_utf8(read(provider)?)
                            .map_err(|_| STATUS_INVALID_ARGUMENT)?;
                        Ok((name, read(payload)?))
                    }
                    (code, 0, 0) if code != STATUS_OK => Err(code),
                    _ => return Err(STATUS_INVALID_ARGUMENT.into()),
                };
                let output = driver.finish(handle, reply)?;
                if output.len() > JSON_MAX_STDOUT {
                    return Err(STATUS_RESOURCE_EXHAUSTED.into());
                }
                // SAFETY: The host consumes stdout during this callback.
                unsafe { emit(user, EMPTY, bytes(output.as_bytes())) };
            }
            _ => return Err(STATUS_INVALID_ARGUMENT.into()),
        }
        Ok(STATUS_OK)
    });
    match result {
        Ok(Ok(status)) => status,
        // Only an explicit pre-dispatch decline may trigger fallback.
        Ok(Err(e)) if e.code != STATUS_OK && e.code != STATUS_UNIMPLEMENTED => e.code,
        Ok(Err(_)) => STATUS_INTERNAL,
        Err(message) => {
            b.host.log_panic(&message, b.log);
            STATUS_INTERNAL
        }
    }
}
