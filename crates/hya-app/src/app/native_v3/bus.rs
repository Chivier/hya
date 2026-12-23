//! hya-bus transport boundary (`CapabilityDirectory 16@2`).
//! Handles exact contract calls, system mount-point routing (`hya.api/*`,
//! `hya.hook/*`), `InvokeNext` stack delegation, `PreparedEventCapability`
//! minting, and Slab-backed `OpenStream` conduits.
mod drivers;
mod provider;
pub(crate) use provider::{Generation, offers};

use std::collections::BTreeMap;
use std::sync::{
    Arc, Weak,
    atomic::{AtomicU64, Ordering},
};

use crate::engine::hya_bus::{self as bus, Error};
use crate::engine::mount_table::{MountStatus, ResolvedMount};
use crate::tool::host_runtime::{BundleApiInvocation, ports::ExtensionDispatch as _};
use crate::tool_loader::{Attachment, BusCallPort, BusContext, BusHost};
use futures::future::BoxFuture;
use hya_domain::domain::{
    SessionId,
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

use crate::app::host_runtime::AppHostRuntime;
use crate::app::host_runtime::bus::RouteDecision;
use crate::app::native_rpc::LazyLoaded;

use crate::app::native_generation::bus::{read_spec, write_spec};

static NEXT_BUS_STREAM_ID: AtomicU64 = AtomicU64::new(1);

struct ApiMountCall<'a> {
    caller_id: &'a str,
    point: &'a str,
    service: &'a str,
    preferred: Option<&'a str>,
    stack_cursor: usize,
    payload: Vec<u8>,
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
        Error::Incompatible | Error::Ambiguous | Error::Conflict => STATUS_FAILED_PRECONDITION,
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

    async fn invoke_api_mount(
        &self,
        ctx: &BusContext,
        port: &dyn BusCallPort,
        call: ApiMountCall<'_>,
    ) -> Result<Packet<h::InvokeCapabilityResponse, Attachment>, CallError> {
        let ApiMountCall {
            caller_id,
            point,
            service,
            preferred,
            stack_cursor,
            payload,
        } = call;
        let policy = self.host.bus.policy.snapshot();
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

        let provider = if let Some(stack) = mount_table.exclusive(point) {
            if stack.status == MountStatus::Conflict {
                return Err(status(Error::Conflict));
            }
            if let Some(pref) = preferred {
                stack
                    .by_provider(pref)
                    .map(|(_, n)| n.provider_id.clone())
                    .ok_or_else(|| status(Error::Missing))?
            } else {
                stack
                    .stack
                    .get(stack_cursor)
                    .map(|n| n.provider_id.clone())
                    .ok_or_else(|| status(Error::Missing))?
            }
        } else if stack_cursor == 0 {
            let published = match &binding {
                Some(b) => b.published_bundle_apis(),
                None => engine.runtime_registry().published_bundle_apis(),
            };
            published
                .into_iter()
                .map(|p| p.bundle)
                .find(|b| {
                    let svc = b.split_once('/').map_or(b.as_str(), |(_, n)| n);
                    (svc == service || b == service) && preferred.is_none_or(|p| p == b)
                })
                .ok_or_else(|| status(Error::Missing))?
        } else {
            return Err(status(Error::Missing));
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
        let inv = BundleApiInvocation {
            bundle: provider.clone(),
            method,
            session,
            path: req_json.path,
            query: req_json.query,
            body: req_json.body,
        };
        let (res, offered) = self.host.invoke_api_with_offers(inv).await.map_err(|e| {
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
        let mut pkt = Packet::new(h::InvokeCapabilityResponse {
            served_by: Some(mount_match(provider.clone())),
            payload: reply_bytes,
            prepared_events: Vec::new(),
        });
        if (200..300).contains(&res.status) {
            for ev in offered {
                let hya_domain::domain::Event::Extension { bundle, .. } = &ev else {
                    return Err(status(Error::BadReply));
                };
                if bundle != &provider {
                    return Err(status(Error::Denied));
                }
                let minted = port.mint_prepared_event(&mut pkt, ev)?;
                pkt.message.prepared_events.push(minted);
            }
        }
        Ok(pkt)
    }

    async fn invoke_hook_mount(
        &self,
        ctx: &BusContext,
        caller_id: &str,
        point: &str,
        hook_point: &str,
        payload: Vec<u8>,
    ) -> Result<Packet<h::InvokeCapabilityResponse, Attachment>, CallError> {
        let policy = self.host.bus.policy.snapshot();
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
        let out = self
            .host
            .invoke_hook(target_session, hook_point, req_json.input)
            .await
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
            let id = &caller.description.bundle_id;
            let session = ctx.session.ok_or(STATUS_PERMISSION_DENIED)?;
            let exact = read_spec(req.exact.ok_or(STATUS_INVALID_ARGUMENT)?).map_err(status)?;
            let engine = self.host.engine().map_err(|_| status(Error::Unavailable))?;
            let policy = self.host.bus.policy.snapshot();
            if policy.discover_only {
                return Err(status(Error::Denied));
            }
            let mut call = bus::CallContext::new(
                session,
                id.clone(),
                caller.bus.id(),
                ctx.deadline_mono_ns,
                ctx.cancel.child_token(),
            );
            call.mount_point = req.mount_point;
            let cancel = call.cancel.clone();
            let invocation = engine.invoke_bus(
                call,
                &exact,
                req.preferred_provider.as_deref(),
                req.payload,
                |provider, spec| policy.allows(id, provider, spec, session),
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
            let id = &caller.description.bundle_id;
            if req.exact.is_none()
                && let Some(point) = req.mount_point.as_deref()
            {
                let parsed = MountPoint::parse(point).map_err(|_| status(Error::Invalid))?;
                return match parsed {
                    MountPoint::System {
                        kind: SystemMountKind::Api,
                        target,
                    } => {
                        self.invoke_api_mount(
                            &ctx,
                            port.as_ref(),
                            ApiMountCall {
                                caller_id: id,
                                point,
                                service: &target,
                                preferred: req.preferred_provider.as_deref(),
                                stack_cursor: 0,
                                payload: req.payload,
                            },
                        )
                        .await
                    }
                    MountPoint::System {
                        kind: SystemMountKind::Hook,
                        target,
                    } => {
                        self.invoke_hook_mount(&ctx, id, point, &target, req.payload)
                            .await
                    }
                    _ => Err(status(Error::Missing)),
                };
            }
            let reply = self.invoke(ctx, req).await?;
            Ok(Packet::new(reply))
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
            let id = &caller.description.bundle_id;
            let point = req
                .mount_point
                .or_else(|| ctx.mount_point.clone())
                .ok_or_else(|| status(Error::Invalid))?;
            let next_cursor = (ctx.stack_cursor as usize)
                .checked_add(1)
                .ok_or_else(|| status(Error::Missing))?;
            let parsed = MountPoint::parse(&point).map_err(|_| status(Error::Invalid))?;
            match parsed {
                MountPoint::System {
                    kind: SystemMountKind::Api,
                    target,
                } => {
                    self.invoke_api_mount(
                        &ctx,
                        port.as_ref(),
                        ApiMountCall {
                            caller_id: id,
                            point: &point,
                            service: &target,
                            preferred: None,
                            stack_cursor: next_cursor,
                            payload: req.payload,
                        },
                    )
                    .await
                }
                _ => Err(status(Error::Missing)),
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
            let id = &caller.description.bundle_id;
            let point = if let Some(p) = &req.mount_point {
                p.clone()
            } else if let Some(spec) = &req.exact {
                format!("{}/{}", spec.namespace, spec.operation)
            } else {
                return Err(status(Error::Invalid));
            };
            let policy = self.host.bus.policy.snapshot();
            if policy.route_decision(id, &point, false) != RouteDecision::Allow {
                return Err(status(Error::Denied));
            }
            let session = ctx.session.ok_or(STATUS_PERMISSION_DENIED)?;
            let engine = self.host.engine().map_err(|_| status(Error::Unavailable))?;
            let binding = engine
                .acquire_session_catalog(session)
                .await
                .map_err(|_| status(Error::Unavailable))?;
            let stack = binding
                .mount_table()
                .exclusive(&point)
                .ok_or_else(|| status(Error::Missing))?;
            if stack.status == MountStatus::Conflict {
                return Err(status(Error::Conflict));
            }
            let target = match req.preferred_provider.as_deref() {
                Some(p) => stack.by_provider(p).map(|(_, n)| n),
                None => stack.active(),
            }
            .ok_or_else(|| status(Error::Missing))?;
            if !target.supports_stream {
                return Err(status(Error::Incompatible));
            }

            let session_cap = req.session_byte_cap.clamp(1024, 16 * 1024 * 1024);
            let global_cap = req.global_byte_cap.max(session_cap);
            let session_recs = req.session_record_cap.clamp(16, 4096);
            let global_recs = req.global_record_cap.max(session_recs);
            let delivery_class = match req.delivery_class {
                1..=3 => req.delivery_class as u32,
                _ => DELIVERY_LOSSLESS_ORDERED,
            };
            let max_record = session_cap.saturating_sub(size_of::<ConduitRecordHeader>() as u64);

            let send_cfg = ConduitConfig {
                struct_size: size_of::<ConduitConfig>() as u32,
                direction: BUNDLE_TO_HOST,
                delivery_class,
                record_kind: CONDUIT_RECORD_DATA,
                session_byte_cap: session_cap,
                global_byte_cap: global_cap,
                session_record_cap: session_recs as usize,
                global_record_cap: global_recs as usize,
            };
            let recv_cfg = ConduitConfig {
                direction: HOST_TO_BUNDLE,
                ..send_cfg
            };
            let (send_id, _send_conduit) = port.open_bus_conduit(send_cfg)?;
            let (recv_id, _recv_conduit) = port.open_bus_conduit(recv_cfg)?;
            let stream_id = NEXT_BUS_STREAM_ID.fetch_add(1, Ordering::Relaxed);
            Ok(h::OpenBusStreamResponse {
                served_by: Some(mount_match(target.provider_id.clone())),
                send_conduit: Some(w::ConduitRef {
                    id: send_id,
                    conduit_cap: global_cap,
                    max_record_bytes: max_record,
                }),
                recv_conduit: Some(w::ConduitRef {
                    id: recv_id,
                    conduit_cap: global_cap,
                    max_record_bytes: max_record,
                }),
                stream_id,
            })
        }))
    }
}
