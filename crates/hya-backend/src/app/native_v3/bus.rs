//! hya-bus transport boundary. No directory or business codec lives here.
mod binary;
mod policy;
mod provider;
mod waits;
pub(crate) use policy::Policy;
pub(crate) use provider::{Instance, offers, validate};
pub(crate) use waits::Waits;

use std::sync::{Arc, Weak};

use crate::engine::hya_bus::{self as bus, Error, Spec};
use crate::tool_loader::{BusContext, BusHost};
use futures::future::BoxFuture;
use hya_native_v3_wire::{
    domain::SessionId,
    ffi::*,
    rpc::CallError,
    wire::{self as w, host as h},
};

use super::{AppHostRuntime, LazyLoaded};

fn read_spec(s: w::CapabilitySpec) -> Result<Spec, Error> {
    let spec = Spec {
        namespace: s.namespace,
        operation: s.operation,
        major: s.major,
        revision: s.revision,
        schema_sha256: s.schema_sha256.try_into().map_err(|_| Error::Invalid)?,
    };
    spec.validate()?;
    Ok(spec)
}

fn write_spec(s: Spec) -> w::CapabilitySpec {
    w::CapabilitySpec {
        namespace: s.namespace,
        operation: s.operation,
        major: s.major,
        revision: s.revision,
        schema_sha256: s.schema_sha256.to_vec(),
    }
}

fn public(row: bus::Match) -> h::CapabilityMatch {
    h::CapabilityMatch {
        provider: row.provider,
        spec: Some(write_spec(row.spec)),
    }
}

fn status(error: Error) -> CallError {
    let code = match error {
        Error::Invalid => STATUS_INVALID_ARGUMENT,
        Error::Limit => STATUS_RESOURCE_EXHAUSTED,
        Error::Missing => STATUS_NOT_FOUND,
        Error::Incompatible | Error::Ambiguous => STATUS_FAILED_PRECONDITION,
        Error::Denied => STATUS_PERMISSION_DENIED,
        Error::Unavailable => STATUS_UNAVAILABLE,
        Error::Cancelled => STATUS_CANCELLED,
        Error::Deadline => STATUS_DEADLINE_EXCEEDED,
        Error::BadReply => STATUS_DATA_LOSS,
    };
    CallError {
        code,
        message: error.to_string(),
        detail: Vec::new(),
    }
}

pub(super) struct Directory {
    pub host: Arc<AppHostRuntime>,
    pub caller: Weak<LazyLoaded>,
}

impl Directory {
    fn live_caller(&self, ctx: &BusContext) -> Result<Arc<LazyLoaded>, CallError> {
        ctx.check()?;
        self.caller
            .upgrade()
            .filter(|caller| !caller.bus.closed())
            .ok_or_else(|| STATUS_UNAVAILABLE.into())
    }

    fn authorize(&self, ctx: &BusContext) -> Result<Arc<LazyLoaded>, CallError> {
        let caller = self.live_caller(ctx)?;
        if !caller.granted(crate::tool_loader::BUS_INTERFACE.1) {
            return Err(STATUS_UNAVAILABLE.into());
        }
        Ok(caller)
    }
}

impl BusHost for Directory {
    fn discover<'a>(
        &'a self,
        ctx: BusContext,
        req: h::DiscoverCapabilitiesRequest,
    ) -> BoxFuture<'a, Result<h::DiscoverCapabilitiesResponse, CallError>> {
        Box::pin(self.host.on_host(async move {
            let caller = self.authorize(&ctx)?;
            let id = &caller.description.bundle_id;
            if req.accept.len() > bus::MAX_ACCEPT {
                return Err(status(Error::Limit));
            }
            let accept = req
                .accept
                .into_iter()
                .map(read_spec)
                .collect::<Result<Vec<_>, _>>()
                .map_err(status)?;
            let engine = self.host.engine().map_err(|_| status(Error::Unavailable))?;
            let policy = self.host.bus_policy.snapshot();
            let d = engine
                .discover_bus(
                    ctx.session,
                    id,
                    caller.bus.id(),
                    &accept,
                    req.preferred_provider.as_deref(),
                    |provider, spec| policy.allows(id, provider, spec, ctx.session),
                )
                .await
                .map_err(status)?;
            self.authorize(&ctx)?;
            let live = self.host.bus_policy.snapshot();
            if d.matches
                .iter()
                .any(|row| !live.allows(id, &row.provider, &row.spec, ctx.session))
            {
                return Err(status(Error::Missing));
            }
            Ok(h::DiscoverCapabilitiesResponse {
                matches: d.matches.into_iter().map(public).collect(),
                selected_index: d.selected_index.map(|i| i as u32),
            })
        }))
    }

    fn invoke<'a>(
        &'a self,
        ctx: BusContext,
        req: h::InvokeCapabilityRequest,
    ) -> BoxFuture<'a, Result<h::InvokeCapabilityResponse, CallError>> {
        Box::pin(self.host.on_host(async move {
            let caller = self.authorize(&ctx)?;
            let id = &caller.description.bundle_id;
            let exact = read_spec(req.exact.ok_or(STATUS_INVALID_ARGUMENT)?).map_err(status)?;
            let engine = self.host.engine().map_err(|_| status(Error::Unavailable))?;
            let policy = self.host.bus_policy.snapshot();
            if policy.discover_only {
                return Err(status(Error::Denied));
            }
            let call = bus::CallContext {
                session: ctx.session,
                caller: id.clone(),
                caller_instance: caller.bus.id(),
                deadline_mono_ns: ctx.deadline_mono_ns,
                cancel: ctx.cancel.child_token(),
            };
            let cancel = call.cancel.clone();
            let invocation = engine.invoke_bus(
                call,
                &exact,
                req.preferred_provider.as_deref(),
                req.payload,
                |provider, spec| policy.allows(id, provider, spec, ctx.session),
            );
            tokio::pin!(invocation);
            let (who, payload) = tokio::select! {
                biased;
                () = caller.bus.retiring() => {
                    cancel.cancel();
                    let _ = invocation.await;
                    return Err(status(Error::Unavailable));
                }
                result = &mut invocation => result.map_err(status)?,
            };
            ctx.check()?;
            Ok(h::InvokeCapabilityResponse {
                served_by: Some(public(who)),
                payload,
            })
        }))
    }
}
