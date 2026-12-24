//! hya-bus transport boundary (`CapabilityDirectory 16@2`).
//! Handles exact contract calls, mount-point routing, `InvokeNext` stack
//! delegation from a mounted capability, API or tool, `PreparedEventCapability`
//! minting, and `OpenStream` between two native bundles or to a JS process.
mod drivers;
mod process;
mod provider;
mod stream;
pub(crate) use process::streams as process_streams;
pub(crate) use provider::{Generation, offers};

use std::collections::BTreeMap;
use std::sync::{
    Arc, Weak,
    atomic::{AtomicU64, Ordering},
};

use crate::app::bus_bridge::{self, NativeSide};
use crate::app::host_runtime::bus::Dispatch;
use crate::engine::SourceApis;
use crate::engine::hya_bus::{self as bus, Access, Error, LayerReply, StreamRequest, StreamTarget};
use crate::engine::mount_table::{MountStatus, ResolvedMount};
use crate::tool::host_runtime::{BundleApiInvocation, ports::ExtensionDispatch as _};
use crate::tool_loader::{Attachment, BusCallPort, BusContext, BusFrame, BusHost, BusLayer};
use futures::future::BoxFuture;
use hya_domain::domain::{
    Event, SessionId,
    bundle::ApiMethod,
    bus_mount::{MountPoint, SystemMountKind},
};
use hya_native_v3_wire::{
    ffi::*,
    rpc::{CallError, Packet},
    wire::{self as w, host as h},
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::app::host_runtime::AppHostRuntime;
use crate::app::host_runtime::bus::RouteDecision;
use crate::app::native_rpc::LazyLoaded;

use crate::app::native_generation::bus::{read_spec, write_spec};
use stream::{conduit, conduit_ref, stream_limits};

static NEXT_BUS_STREAM_ID: AtomicU64 = AtomicU64::new(1);

/// The bundle API that serves one layer of a `hya.api/*` stack.
struct ApiLayer {
    provider: String,
    instance: u64,
    cursor: usize,
    /// The caller's session and the generation selected for it, when the
    /// request comes from the layer above.
    below: Option<(SessionId, SourceApis)>,
}

fn public(row: bus::Match) -> h::CapabilityMatch {
    h::CapabilityMatch {
        provider: row.provider,
        spec: Some(write_spec(row.spec)),
    }
}

fn mount_match(provider: String) -> h::CapabilityMatch {
    h::CapabilityMatch {
        provider,
        spec: None,
    }
}

fn status(error: Error) -> CallError {
    let code = match error {
        Error::Invalid => STATUS_INVALID_ARGUMENT,
        Error::Limit => STATUS_RESOURCE_EXHAUSTED,
        Error::Missing => STATUS_NOT_FOUND,
        Error::Incompatible | Error::Ambiguous | Error::Conflict | Error::Refused => {
            STATUS_FAILED_PRECONDITION
        }
        Error::Unsupported => STATUS_UNIMPLEMENTED,
        Error::Denied => STATUS_PERMISSION_DENIED,
        Error::Unavailable => STATUS_UNAVAILABLE,
        Error::Cancelled => STATUS_CANCELLED,
        Error::Deadline => STATUS_DEADLINE_EXCEEDED,
        Error::BadReply | Error::PureEvents => STATUS_DATA_LOSS,
        Error::Provider(code) => code,
    };
    CallError {
        code,
        message: error.to_string(),
        detail: Vec::new(),
    }
}

fn refused(code: StatusCode, message: impl Into<String>) -> CallError {
    CallError {
        code,
        message: message.into(),
        detail: Vec::new(),
    }
}

/// Answer the caller, who alone can redeem the events that `provider` offered.
fn served(
    port: &dyn BusCallPort,
    provider: String,
    spec: Option<bus::Spec>,
    reply: bus::Reply,
) -> Result<Packet<h::InvokeCapabilityResponse, Attachment>, CallError> {
    let mut packet = Packet::new(h::InvokeCapabilityResponse {
        served_by: Some(h::CapabilityMatch {
            provider: provider.clone(),
            spec: spec.map(write_spec),
        }),
        payload: reply.payload,
        prepared_events: Vec::new(),
    });
    for event in reply.events {
        let Event::Extension { bundle, .. } = &event else {
            return Err(status(Error::BadReply));
        };
        if *bundle != provider {
            return Err(status(Error::Denied));
        }
        let minted = port.mint_prepared_event(&mut packet, event)?;
        packet.message.prepared_events.push(minted);
    }
    Ok(packet)
}

fn unhandled(point: &str, provider: &str) -> CallError {
    refused(
        STATUS_UNIMPLEMENTED,
        format!("mount `{point}` provider `{provider}` has no handler for bus calls"),
    )
}

/// The engine derives the layer from the caller's own entry in the stack.
async fn next_tool(
    ctx: &BusContext,
    port: &dyn BusCallPort,
    caller: &LazyLoaded,
    payload: &[u8],
) -> Result<Packet<h::InvokeCapabilityResponse, Attachment>, CallError> {
    let input = serde_json::from_slice(payload)
        .map_err(|e| refused(STATUS_INVALID_ARGUMENT, format!("invalid tool input: {e}")))?;
    let next = tokio::select! {
        biased;
        () = ctx.cancel.cancelled() => return Err(status(Error::Cancelled)),
        next = port.call_next_tool(&caller.description.bundle_id, caller.bus.id(), input) => next?,
    };
    let output = serde_json::to_vec(&next.output).map_err(|_| status(Error::BadReply))?;
    served(port, next.provider, None, output.into())
}

#[derive(Deserialize)]
struct ApiMountRequest {
    method: String,
    path: String,
    #[serde(default)]
    session: Option<String>,
    #[serde(default)]
    query: BTreeMap<String, String>,
    #[serde(default)]
    body: Value,
}

#[derive(Deserialize)]
struct HookMountRequest {
    /// Omitted -> inherit caller's `ctx.session`; `Some(None)` -> global; `Some(Some(id))` -> target session.
    #[serde(default, deserialize_with = "deserialize_tri_session")]
    session: Option<Option<String>>,
    #[serde(default)]
    input: Value,
}

fn deserialize_tri_session<'de, D>(de: D) -> Result<Option<Option<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Some(Option::<String>::deserialize(de)?))
}

fn parse_http_method(raw: &str) -> Result<ApiMethod, CallError> {
    match raw.to_ascii_uppercase().as_str() {
        "GET" => Ok(ApiMethod::Get),
        "POST" => Ok(ApiMethod::Post),
        "PUT" => Ok(ApiMethod::Put),
        "PATCH" => Ok(ApiMethod::Patch),
        "DELETE" => Ok(ApiMethod::Delete),
        _ => Err(CallError {
            code: STATUS_INVALID_ARGUMENT,
            message: format!("unsupported HTTP method `{raw}`"),
            detail: Vec::new(),
        }),
    }
}

pub(super) struct Directory {
    pub host: Arc<AppHostRuntime>,
    pub caller: Weak<LazyLoaded>,
}

impl Directory {
    fn authorize(&self, ctx: &BusContext) -> Result<Arc<LazyLoaded>, CallError> {
        ctx.check()?;
        self.caller
            .upgrade()
            .filter(|caller| {
                !caller.bus.closed() && caller.granted(crate::tool_loader::BUS_INTERFACE.1)
            })
            .ok_or_else(|| STATUS_UNAVAILABLE.into())
    }

    async fn discover_mount_point(
        &self,
        ctx: &BusContext,
        caller_id: &str,
        point: &str,
        preferred: Option<&str>,
    ) -> Result<h::DiscoverCapabilitiesResponse, CallError> {
        let parsed = MountPoint::parse(point).map_err(|_| status(Error::Invalid))?;
        let policy = self.host.bus.policy.snapshot();
        if policy.route_decision(caller_id, point, false) == RouteDecision::Deny {
            return Err(status(Error::Missing));
        }
        let engine = self.host.engine().map_err(|_| status(Error::Unavailable))?;
        let binding = match ctx.session {
            Some(session) => Some(
                engine
                    .acquire_session_catalog(session)
                    .await
                    .map_err(|_| status(Error::Unavailable))?,
            ),
            None => None,
        };
        let global_table = binding
            .is_none()
            .then(|| engine.runtime_registry().mount_table());
        let mount_table = binding
            .as_ref()
            .map(|b| b.mount_table())
            .or(global_table.as_deref())
            .ok_or_else(|| status(Error::Unavailable))?;

        match &parsed {
            MountPoint::System {
                kind: SystemMountKind::Hook,
                target,
            } => {
                let present = self
                    .host
                    .has_hook(ctx.session, target)
                    .await
                    .unwrap_or(false)
                    || engine.runtime_registry().declares_native_hook(target);
                if !present {
                    return Err(status(Error::Missing));
                }
                let provider = target
                    .split_once(':')
                    .map_or_else(|| "hya/hooks".to_owned(), |(owner, _)| owner.to_owned());
                if preferred.is_some_and(|p| p != provider) {
                    return Err(status(Error::Missing));
                }
                Ok(h::DiscoverCapabilitiesResponse {
                    matches: vec![mount_match(provider)],
                    selected_index: Some(0),
                })
            }
            MountPoint::System {
                kind: SystemMountKind::Api,
                target,
            } => {
                if let Some(stack) = mount_table.exclusive(point) {
                    if stack.status == MountStatus::Conflict {
                        return Err(status(Error::Conflict));
                    }
                    let mut matches: Vec<h::CapabilityMatch> = stack
                        .stack
                        .iter()
                        .filter(|n| preferred.is_none_or(|p| p == n.provider_id))
                        .map(|n| mount_match(n.provider_id.clone()))
                        .collect();
                    if !matches.is_empty() {
                        return Ok(h::DiscoverCapabilitiesResponse {
                            selected_index: Some(0),
                            matches: std::mem::take(&mut matches),
                        });
                    }
                }
                // Fallback to published bundle API matching logical service name or bundle ID.
                let published = match &binding {
                    Some(b) => b.published_bundle_apis(),
                    None => engine.runtime_registry().published_bundle_apis(),
                };
                let found: Vec<String> = published
                    .into_iter()
                    .map(|p| p.bundle)
                    .filter(|b| {
                        let svc = b.split_once('/').map_or(b.as_str(), |(_, n)| n);
                        (svc == target || b == target) && preferred.is_none_or(|p| p == b)
                    })
                    .collect();
                if found.is_empty() {
                    return Err(status(Error::Missing));
                }
                Ok(h::DiscoverCapabilitiesResponse {
                    selected_index: (found.len() == 1).then_some(0),
                    matches: found.into_iter().map(mount_match).collect(),
                })
            }
            _ => {
                if ctx.session.is_none() {
                    return Err(STATUS_PERMISSION_DENIED.into());
                }
                match mount_table.get(point) {
                    Some(ResolvedMount::Exclusive(stack)) => {
                        if stack.status == MountStatus::Conflict {
                            return Err(status(Error::Conflict));
                        }
                        let matches: Vec<_> = stack
                            .stack
                            .iter()
                            .filter(|n| preferred.is_none_or(|p| p == n.provider_id))
                            .map(|n| mount_match(n.provider_id.clone()))
                            .collect();
                        if matches.is_empty() {
                            return Err(status(Error::Missing));
                        }
                        Ok(h::DiscoverCapabilitiesResponse {
                            matches,
                            selected_index: Some(0),
                        })
                    }
                    Some(ResolvedMount::Pipeline(pipe)) => {
                        let matches: Vec<_> = pipe
                            .chain
                            .iter()
                            .filter(|n| preferred.is_none_or(|p| p == n.provider_id))
                            .map(|n| mount_match(n.provider_id.clone()))
                            .collect();
                        if matches.is_empty() {
                            return Err(status(Error::Missing));
                        }
                        Ok(h::DiscoverCapabilitiesResponse {
                            matches,
                            selected_index: Some(0),
                        })
                    }
                    Some(ResolvedMount::FanOut(fan)) => {
                        let matches: Vec<_> = fan
                            .providers
                            .iter()
                            .filter(|n| preferred.is_none_or(|p| p == n.provider_id))
                            .map(|n| mount_match(n.provider_id.clone()))
                            .collect();
                        if matches.is_empty() {
                            return Err(status(Error::Missing));
                        }
                        Ok(h::DiscoverCapabilitiesResponse {
                            matches,
                            selected_index: Some(0),
                        })
                    }
                    None => Err(status(Error::Missing)),
                }
            }
        }
    }

    /// Describe a call that borrows `ctx`. Its cancellation never reaches siblings.
    fn call_context(
        ctx: &BusContext,
        caller: &LazyLoaded,
        session: SessionId,
        access: Access,
    ) -> bus::CallContext {
        let mut call = bus::CallContext::new(
            session,
            caller.description.bundle_id.clone(),
            caller.bus.id(),
            ctx.deadline_mono_ns,
            ctx.cancel.child_token(),
        );
        call.call_chain = ctx.call_chain.clone();
        call.access = access;
        call
    }

    /// Run a dispatch until it ends, or cancel it when the caller retires.
    async fn until_retired<T>(
        caller: &LazyLoaded,
        cancel: &CancellationToken,
        dispatch: impl Future<Output = Result<T, Error>>,
    ) -> Result<T, CallError> {
        tokio::pin!(dispatch);
        tokio::select! {
            biased;
            () = caller.bus.retiring() => {
                cancel.cancel();
                let _ = dispatch.await;
                Err(status(Error::Unavailable))
            }
            result = &mut dispatch => result.map_err(status),
        }
    }

    /// Run an adapter's call until it ends, the request is cancelled or the
    /// caller retires. Dropping `work` cancels the native call it waits for.
    async fn bounded<T>(
        ctx: &BusContext,
        caller: &LazyLoaded,
        work: impl Future<Output = T>,
    ) -> Result<T, CallError> {
        tokio::select! {
            biased;
            () = ctx.cancel.cancelled() => Err(status(Error::Cancelled)),
            () = caller.bus.retiring() => Err(status(Error::Unavailable)),
            result = work => Ok(result),
        }
    }

    fn permits(
        &self,
        call: &bus::CallContext,
        point: &str,
        provider: &str,
        spec: Option<&bus::Spec>,
    ) -> bool {
        let target = Dispatch {
            access: call.access,
            caller: &call.caller,
            provider,
            point: Some(point),
            session: call.session,
        };
        self.host.bus.policy.snapshot().permits(target, spec)
    }

    /// Resolution hides providers that the caller may not call. Say so when
    /// the caller may still discover them. A provider's own status is its answer.
    fn refusal(&self, caller: &str, exact: &bus::Spec, error: Error) -> Error {
        let point = format!("{}/{}", exact.namespace, exact.operation);
        let policy = self.host.bus.policy.snapshot();
        if matches!(error, Error::Missing)
            && policy.route_decision(caller, &point, false) == RouteDecision::DiscoverOnly
        {
            return Error::Denied;
        }
        error
    }

    /// Call the active or preferred layer of a stack by its mount point.
    async fn invoke_point(
        &self,
        ctx: &BusContext,
        port: &dyn BusCallPort,
        caller: &LazyLoaded,
        point: &str,
        preferred: Option<&str>,
        payload: Vec<u8>,
    ) -> Result<Packet<h::InvokeCapabilityResponse, Attachment>, CallError> {
        let session = ctx.session.ok_or(STATUS_PERMISSION_DENIED)?;
        let engine = self.host.engine().map_err(|_| status(Error::Unavailable))?;
        let call = Self::call_context(ctx, caller, session, Access::Point);
        let (cancel, authority) = (call.cancel.clone(), call.clone());
        let work = engine.invoke_bus_point(call, point, preferred, payload, |provider, spec| {
            self.permits(&authority, point, provider, spec)
        });
        let reply = Self::until_retired(caller, &cancel, work).await?;
        ctx.check()?;
        match reply {
            LayerReply::Served {
                provider,
                spec,
                reply,
            } => served(port, provider, spec, reply),
            LayerReply::Unhandled { provider, .. } => Err(unhandled(point, &provider)),
        }
    }

    /// Call one exact contract.
    async fn invoke_contract(
        &self,
        ctx: &BusContext,
        caller: &LazyLoaded,
        req: h::InvokeCapabilityRequest,
    ) -> Result<(bus::Match, bus::Reply), CallError> {
        let id = &caller.description.bundle_id;
        let session = ctx.session.ok_or(STATUS_PERMISSION_DENIED)?;
        let exact = read_spec(req.exact.ok_or(STATUS_INVALID_ARGUMENT)?).map_err(status)?;
        if req
            .mount_point
            .is_some_and(|point| point != format!("{}/{}", exact.namespace, exact.operation))
        {
            return Err(refused(
                STATUS_INVALID_ARGUMENT,
                "mount point does not name the requested contract",
            ));
        }
        let engine = self.host.engine().map_err(|_| status(Error::Unavailable))?;
        if self.host.bus.policy.snapshot().discover_only {
            return Err(status(Error::Denied));
        }
        let call = Self::call_context(ctx, caller, session, Access::Contract);
        let (cancel, authority) = (call.cancel.clone(), call.clone());
        let invocation = engine.invoke_bus(
            call,
            &exact,
            req.preferred_provider.as_deref(),
            req.payload,
            |provider, spec| self.permits(&authority, "", provider, Some(spec)),
        );
        let invocation = async {
            invocation
                .await
                .map_err(|error| self.refusal(id, &exact, error))
        };
        let reply = Self::until_retired(caller, &cancel, invocation).await?;
        ctx.check()?;
        Ok(reply)
    }

    async fn invoke_api_mount(
        &self,
        ctx: &BusContext,
        port: &dyn BusCallPort,
        caller: &LazyLoaded,
        point: &str,
        preferred: Option<&str>,
        payload: Vec<u8>,
    ) -> Result<Packet<h::InvokeCapabilityResponse, Attachment>, CallError> {
        let policy = self.host.bus.policy.snapshot();
        let caller_id = &caller.description.bundle_id;
        if policy.route_decision(caller_id, point, false) != RouteDecision::Allow {
            return Err(status(Error::Denied));
        }
        let engine = self.host.engine().map_err(|_| status(Error::Unavailable))?;
        let binding = match ctx.session {
            Some(session) => Some(
                engine
                    .acquire_session_catalog(session)
                    .await
                    .map_err(|_| status(Error::Unavailable))?,
            ),
            None => None,
        };
        let global_table = binding
            .is_none()
            .then(|| engine.runtime_registry().mount_table());
        let mount_table = binding
            .as_ref()
            .map(|b| b.mount_table())
            .or(global_table.as_deref())
            .ok_or_else(|| status(Error::Unavailable))?;

        let layer = if let Some(stack) = mount_table.exclusive(point) {
            if stack.status == MountStatus::Conflict {
                return Err(status(Error::Conflict));
            }
            let (cursor, node) = match preferred {
                Some(provider) => stack.by_provider(provider),
                None => stack.active().map(|node| (0, node)),
            }
            .ok_or_else(|| status(Error::Missing))?;
            ApiLayer {
                provider: node.provider_id.clone(),
                instance: node.instance_id,
                cursor,
                below: None,
            }
        } else {
            let service = point.trim_start_matches("hya.api/");
            let published = match &binding {
                Some(b) => b.published_bundle_apis(),
                None => engine.runtime_registry().published_bundle_apis(),
            };
            let provider = published
                .into_iter()
                .map(|p| p.bundle)
                .find(|b| {
                    let svc = b.split_once('/').map_or(b.as_str(), |(_, n)| n);
                    (svc == service || b == service) && preferred.is_none_or(|p| p == b)
                })
                .ok_or_else(|| status(Error::Missing))?;
            ApiLayer {
                instance: binding.as_ref().map_or(0, |b| b.bus_instance(&provider)),
                provider,
                cursor: 0,
                below: None,
            }
        };
        match &binding {
            Some(b) if b.mount_handler(&layer.provider, point).is_some() => {
                let provider = Some(layer.provider.as_str());
                self.invoke_point(ctx, port, caller, point, provider, payload)
                    .await
            }
            None if engine
                .runtime_registry()
                .handles_mount(&layer.provider, point) =>
            {
                Err(refused(
                    STATUS_FAILED_PRECONDITION,
                    format!(
                        "mount `{point}` provider `{}` needs a session",
                        layer.provider
                    ),
                ))
            }
            _ => {
                self.call_api(ctx, port, caller, point, layer, payload)
                    .await
            }
        }
    }

    async fn call_api(
        &self,
        ctx: &BusContext,
        port: &dyn BusCallPort,
        caller: &LazyLoaded,
        point: &str,
        layer: ApiLayer,
        payload: Vec<u8>,
    ) -> Result<Packet<h::InvokeCapabilityResponse, Attachment>, CallError> {
        let ApiLayer {
            provider,
            instance,
            cursor,
            below,
        } = layer;
        let frame = BusFrame {
            call_chain: ctx
                .call_chain
                .enter_hop(instance, point)
                .map_err(|e| status(e.into()))?,
            api_layer: Some((
                provider.clone(),
                BusLayer {
                    point: point.to_owned(),
                    cursor: cursor as u32,
                    exact: None,
                },
            )),
            session: below.as_ref().map(|(session, _)| *session),
            deadline_mono_ns: ctx.deadline_mono_ns,
        };
        let req_json: ApiMountRequest =
            serde_json::from_slice(&payload).map_err(|e| CallError {
                code: STATUS_INVALID_ARGUMENT,
                message: format!("invalid hya.api request JSON: {e}"),
                detail: Vec::new(),
            })?;
        let method = parse_http_method(&req_json.method)?;
        let session = match req_json.session.as_deref() {
            Some(raw) if !raw.is_empty() => Some(
                raw.parse::<SessionId>()
                    .map_err(|_| status(Error::Invalid))?,
            ),
            _ => None,
        };
        if let (Some((own, _)), Some(named)) = (&below, session)
            && *own != named
        {
            return Err(refused(
                STATUS_PERMISSION_DENIED,
                "a layer delegates only in its own session",
            ));
        }
        let inv = BundleApiInvocation {
            bundle: provider.clone(),
            method,
            session,
            path: req_json.path,
            query: req_json.query,
            body: req_json.body,
        };
        let work = frame.scope(self.host.invoke_selected_api(inv, below));
        let (res, offered) = Self::bounded(ctx, caller, work).await?.map_err(|e| {
            use crate::tool::host_runtime::HostError;
            let code = match e {
                HostError::NotFound(_) => STATUS_NOT_FOUND,
                HostError::InvalidInput(_) => STATUS_INVALID_ARGUMENT,
                HostError::PermissionDenied(_) => STATUS_PERMISSION_DENIED,
                HostError::Unavailable(_) => STATUS_UNAVAILABLE,
                HostError::Cancelled => STATUS_CANCELLED,
                HostError::Conflict(_) => STATUS_ABORTED,
                HostError::StaleClaim(_) => STATUS_FAILED_PRECONDITION,
                HostError::Storage(_) | HostError::Internal(_) => STATUS_INTERNAL,
            };
            CallError {
                code,
                message: e.to_string(),
                detail: Vec::new(),
            }
        })?;
        let reply_bytes = serde_json::to_vec(&json!({
            "status": res.status,
            "body": res.body,
        }))
        .map_err(|_| status(Error::BadReply))?;
        let events = if (200..300).contains(&res.status) {
            offered
        } else {
            Vec::new()
        };
        let reply = bus::Reply {
            payload: reply_bytes,
            events,
        };
        served(port, provider, None, reply)
    }

    async fn invoke_hook_mount(
        &self,
        ctx: &BusContext,
        caller: &LazyLoaded,
        point: &str,
        hook_point: &str,
        payload: Vec<u8>,
    ) -> Result<Packet<h::InvokeCapabilityResponse, Attachment>, CallError> {
        let policy = self.host.bus.policy.snapshot();
        let caller_id = &caller.description.bundle_id;
        if policy.route_decision(caller_id, point, false) != RouteDecision::Allow {
            return Err(status(Error::Denied));
        }
        let req_json: HookMountRequest = if payload.is_empty() {
            HookMountRequest {
                session: None,
                input: Value::Null,
            }
        } else {
            serde_json::from_slice(&payload).map_err(|e| CallError {
                code: STATUS_INVALID_ARGUMENT,
                message: format!("invalid hya.hook request JSON: {e}"),
                detail: Vec::new(),
            })?
        };
        let target_session = match req_json.session {
            None => ctx.session,
            Some(None) => None,
            Some(Some(raw)) => Some(
                raw.parse::<SessionId>()
                    .map_err(|_| status(Error::Invalid))?,
            ),
        };
        // A hook owns no exclusive layer, but its bus calls stay on this chain.
        let frame = BusFrame {
            call_chain: ctx
                .call_chain
                .enter_hop(0, point)
                .map_err(|e| status(e.into()))?,
            api_layer: None,
            session: None,
            deadline_mono_ns: ctx.deadline_mono_ns,
        };
        let work = frame.scope(
            self.host
                .invoke_hook(target_session, hook_point, req_json.input),
        );
        let out = Self::bounded(ctx, caller, work)
            .await?
            .map_err(|e| CallError {
                code: STATUS_NOT_FOUND,
                message: e.to_string(),
                detail: Vec::new(),
            })?;
        let reply_bytes =
            serde_json::to_vec(&json!({ "output": out })).map_err(|_| status(Error::BadReply))?;
        let provider = hook_point
            .split_once(':')
            .map_or_else(|| "hya/hooks".to_owned(), |(owner, _)| owner.to_owned());
        Ok(Packet::new(h::InvokeCapabilityResponse {
            served_by: Some(mount_match(provider)),
            payload: reply_bytes,
            prepared_events: Vec::new(),
        }))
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
            if let Some(point) = req.mount_point.as_deref()
                && req.accept.is_empty()
            {
                return self
                    .discover_mount_point(&ctx, id, point, req.preferred_provider.as_deref())
                    .await;
            }
            if req.accept.len() > bus::MAX_ACCEPT {
                return Err(status(Error::Limit));
            }
            let accept = req
                .accept
                .into_iter()
                .map(read_spec)
                .collect::<Result<Vec<_>, _>>()
                .map_err(status)?;
            let session = ctx.session.ok_or(STATUS_PERMISSION_DENIED)?;
            let engine = self.host.engine().map_err(|_| status(Error::Unavailable))?;
            let policy = self.host.bus.policy.snapshot();
            let d = engine
                .discover_bus(
                    session,
                    id,
                    caller.bus.id(),
                    &accept,
                    req.preferred_provider.as_deref(),
                    |provider, spec| policy.allows(id, provider, spec, session),
                )
                .await
                .map_err(status)?;
            self.authorize(&ctx)?;
            let live = self.host.bus.policy.snapshot();
            if d.matches
                .iter()
                .any(|row| !live.allows(id, &row.provider, &row.spec, session))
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
            let (who, reply) = self.invoke_contract(&ctx, &caller, req).await?;
            // Without a port there is no way to grant them.
            if !reply.events.is_empty() {
                return Err(refused(
                    STATUS_FAILED_PRECONDITION,
                    "this caller cannot receive prepared events",
                ));
            }
            Ok(h::InvokeCapabilityResponse {
                served_by: Some(public(who)),
                payload: reply.payload,
                prepared_events: Vec::new(),
            })
        }))
    }

    fn invoke_packet<'a>(
        &'a self,
        ctx: BusContext,
        port: Arc<dyn BusCallPort>,
        req: h::InvokeCapabilityRequest,
    ) -> BoxFuture<'a, Result<Packet<h::InvokeCapabilityResponse, Attachment>, CallError>> {
        Box::pin(self.host.on_host(async move {
            let caller = self.authorize(&ctx)?;
            if req.exact.is_none()
                && let Some(point) = req.mount_point.as_deref()
            {
                let parsed = MountPoint::parse(point).map_err(|_| status(Error::Invalid))?;
                let preferred = req.preferred_provider.as_deref();
                return match parsed {
                    MountPoint::System {
                        kind: SystemMountKind::Api,
                        ..
                    } => {
                        self.invoke_api_mount(
                            &ctx,
                            port.as_ref(),
                            &caller,
                            point,
                            preferred,
                            req.payload,
                        )
                        .await
                    }
                    MountPoint::System {
                        kind: SystemMountKind::Hook,
                        target,
                    } => {
                        self.invoke_hook_mount(&ctx, &caller, point, &target, req.payload)
                            .await
                    }
                    _ => {
                        self.invoke_point(
                            &ctx,
                            port.as_ref(),
                            &caller,
                            point,
                            preferred,
                            req.payload,
                        )
                        .await
                    }
                };
            }
            let (who, reply) = self.invoke_contract(&ctx, &caller, req).await?;
            served(port.as_ref(), who.provider, Some(who.spec), reply)
        }))
    }

    fn invoke_next<'a>(
        &'a self,
        ctx: BusContext,
        port: Arc<dyn BusCallPort>,
        req: h::InvokeNextRequest,
    ) -> BoxFuture<'a, Result<Packet<h::InvokeCapabilityResponse, Attachment>, CallError>> {
        Box::pin(self.host.on_host(async move {
            let caller = self.authorize(&ctx)?;
            let session = ctx.session.ok_or(STATUS_PERMISSION_DENIED)?;
            // Only the layer that is running may delegate, on its own point.
            let Some(point) = ctx
                .layer
                .as_ref()
                .map(|layer| layer.point.clone())
                .or_else(|| port.tool_point())
            else {
                return Err(refused(
                    STATUS_FAILED_PRECONDITION,
                    "the caller is not serving a mount point",
                ));
            };
            if let Some(other) = req.mount_point.filter(|requested| *requested != point) {
                return Err(refused(
                    STATUS_PERMISSION_DENIED,
                    format!("cannot delegate on `{other}` while serving `{point}`"),
                ));
            }
            let mut call = Self::call_context(&ctx, &caller, session, Access::Next);
            let Some(layer) = &ctx.layer else {
                if !self.permits(&call, &point, "", None) {
                    return Err(status(Error::Denied));
                }
                return next_tool(&ctx, port.as_ref(), &caller, &req.payload).await;
            };
            let exact = layer
                .exact
                .clone()
                .map(read_spec)
                .transpose()
                .map_err(status)?;
            call.stack_cursor = layer.cursor as usize;
            let engine = self.host.engine().map_err(|_| status(Error::Unavailable))?;
            let (cancel, authority) = (call.cancel.clone(), call.clone());
            let work = engine.invoke_bus_next(
                call,
                &point,
                exact.as_ref(),
                req.payload,
                |provider, spec| self.permits(&authority, &point, provider, spec),
            );
            let reply = Self::until_retired(&caller, &cancel, work).await?;
            ctx.check()?;
            match reply {
                LayerReply::Served {
                    provider,
                    spec,
                    reply,
                } => served(port.as_ref(), provider, spec, reply),
                LayerReply::Unhandled {
                    provider,
                    instance,
                    cursor,
                    apis: Some(apis),
                    payload,
                } => {
                    let layer = ApiLayer {
                        provider,
                        instance,
                        cursor,
                        below: Some((session, apis)),
                    };
                    self.call_api(&ctx, port.as_ref(), &caller, &point, layer, payload)
                        .await
                }
                LayerReply::Unhandled { provider, .. } => Err(unhandled(&point, &provider)),
            }
        }))
    }

    fn open_stream<'a>(
        &'a self,
        ctx: BusContext,
        port: Arc<dyn BusCallPort>,
        req: h::OpenBusStreamRequest,
    ) -> BoxFuture<'a, Result<h::OpenBusStreamResponse, CallError>> {
        Box::pin(self.host.on_host(async move {
            let caller = self.authorize(&ctx)?;
            let session = ctx.session.ok_or(STATUS_PERMISSION_DENIED)?;
            let limits = stream_limits(&req);
            let exact = req.exact.map(read_spec).transpose().map_err(status)?;
            let target = match (&exact, req.mount_point.as_deref()) {
                (Some(exact), Some(point))
                    if point != format!("{}/{}", exact.namespace, exact.operation) =>
                {
                    return Err(refused(
                        STATUS_INVALID_ARGUMENT,
                        "mount point does not name the requested contract",
                    ));
                }
                (Some(exact), _) => StreamTarget::Contract(exact),
                (None, Some(point)) => {
                    MountPoint::parse(point).map_err(|_| status(Error::Invalid))?;
                    StreamTarget::Point(point)
                }
                (None, None) => return Err(status(Error::Invalid)),
            };
            if self.host.bus.policy.snapshot().discover_only {
                return Err(status(Error::Denied));
            }
            let lifetime = port.call_lifetime().ok_or(STATUS_CANCELLED)?;
            // They close if anything below fails.
            let (recv, to_bundle) = port.open_bus_conduit(conduit(&limits, HOST_TO_BUNDLE))?;
            let (send, from_bundle) = port.open_bus_conduit(conduit(&limits, BUNDLE_TO_HOST))?;
            let request = StreamRequest {
                stream_id: NEXT_BUS_STREAM_ID.fetch_add(1, Ordering::Relaxed),
                limits,
                metadata: req.metadata,
            };
            let stream_id = request.stream_id;
            let access = match target {
                StreamTarget::Contract(_) => Access::Contract,
                StreamTarget::Point(_) => Access::Point,
            };
            let call = Self::call_context(&ctx, &caller, session, access);
            let (cancel, authority) = (call.cancel.clone(), call.clone());
            let engine = self.host.engine().map_err(|_| status(Error::Unavailable))?;
            let open = engine.open_bus_stream(
                call,
                target,
                req.preferred_provider.as_deref(),
                request,
                |provider, spec| {
                    let point = match target {
                        StreamTarget::Contract(_) => "",
                        StreamTarget::Point(point) => point,
                    };
                    self.permits(&authority, point, provider, spec)
                },
            );
            let open = async {
                open.await.map_err(|error| match target {
                    StreamTarget::Contract(exact) => {
                        self.refusal(&caller.description.bundle_id, exact, error)
                    }
                    StreamTarget::Point(_) => error,
                })
            };
            let opened = Self::until_retired(&caller, &cancel, open).await?;
            ctx.check()?;
            let provider = opened
                .peer
                .downcast::<bus_bridge::Provider>()
                .map_err(|_| status(Error::BadReply))?;
            let (caller_retired, provider_retired) = (caller.bus.retirement(), provider.retired());
            let mut work = opened.work;
            let (cancelled, ended) = (work.cancellation().clone(), lifetime.clone());
            let revoked = async move {
                let release = async {
                    ended.cancelled().await;
                    // Records may still drain, but the session is free again.
                    work.release();
                    std::future::pending::<()>().await
                };
                tokio::select! {
                    () = caller_retired.cancelled() => "the caller retired",
                    () = provider_retired.cancelled() => "the provider retired",
                    () = cancelled.cancelled() => "the session's work was cancelled",
                    () = release => unreachable!("it never resolves"),
                }
            };
            let caller_side = NativeSide {
                to_bundle,
                from_bundle,
            };
            tokio::spawn(bus_bridge::run(
                stream_id,
                caller_side,
                *provider,
                lifetime,
                revoked,
            ));
            let conduit = |id| {
                Some(w::ConduitRef {
                    id,
                    ..conduit_ref(&limits)
                })
            };
            Ok(h::OpenBusStreamResponse {
                served_by: Some(h::CapabilityMatch {
                    provider: opened.provider,
                    spec: opened.spec.map(write_spec),
                }),
                send_conduit: conduit(send),
                recv_conduit: conduit(recv),
                stream_id,
            })
        }))
    }
}
