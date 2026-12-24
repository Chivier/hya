//! Native ABI v3 agent mailbox and team contract.

/// Native HTTP/gRPC `BundleApi` read endpoints for `hya/agent-channels`.
pub mod api;
/// String contracts with `hya/multi-agent`.
pub mod contract;
/// Admission policy snapshot and headless unread-mail line.
pub mod contract_hook;
/// Native `tool.execute.after` unread-mail steer hook.
pub mod hook;
/// Mail address, channel id, preview, and history types.
pub mod mail;
/// The folded team state and the event payloads it folds.
pub mod model;
/// Declarative AgentSet channel policy evaluation and topology helpers.
pub mod policy;
mod rpc;
/// `POST /send`: the send path for other bundles.
pub mod send;
/// Mailbox and channel operations.
pub mod service;
/// Transient-state and API calls to the team supervisor.
pub mod team_contract;
/// Reducer observing `hya/multi-agent` roster facts.
pub mod team_reducer;
/// Channel templates (`channels/<id>.yaml` assets) and their validation.
pub mod template;
/// Model tools: `send` and `list_channel`.
mod tools;
/// Native channel URI handling.
pub mod uri;

pub use hook::{UnreadMailSteerHook, append_steer_notice};
pub use mail::{
    CHANNEL_RANDOM_LEN, ChannelHistoryRead, ChannelKind, ChannelPolicySnapshot, ChannelRow,
    MAIL_PREVIEW_CHARS, MAIN_HANDLE, MailEndpoint, MailKind, MemberStatusRow, SteeredMail,
    is_minted_channel_id, mail_preview, mint_channel_id,
};
pub use policy::{
    AGENT_CHANNELS_PRESET_ID, BIT_FOLLOW_UP, BIT_REPORT, BIT_RESIDENT_MAIL, BIT_SEND, BIT_STEER,
    ChannelPolicy, allows_steer_message, channel_topology, mail_recipient_handles,
    snapshot_allows_bit, snapshot_allows_steer,
};
pub use service::{
    AGENT_CHANNELS_BUNDLE_ID, AGENT_CHANNELS_SERVICE_ID, AgentChannelsService, InboxSummary,
    PreparedSteerNotice, channel_kind_template, format_steer_notice,
};
pub use template::{
    ChannelCapability, ChannelParticipant, ChannelParticipantRole, ChannelRetention, ChannelScope,
    ChannelTemplate, ChannelTemplateKind,
};
pub use uri::{ChannelUriSchemaHandler, parse_channel_uri};

use std::sync::{Arc, Mutex, OnceLock};

use hya_bundle_native_v3::error;
use hya_bus::conversion::{decode_body, json as attach_json};
use hya_bus::dispatch::bundle::{
    bundle_api, commit_observer, hook as hook_api, reducer, service as service_api, tool,
    uri_handler,
};
use hya_bus::dispatch::host::turn_runner;
use hya_bus::reducer::Reducers;
use hya_bus::status::*;
use hya_bus::tools::Tools;
use hya_bus::wire::{
    self as w, bundle as b,
    handshake::{
        Concurrency, ConduitDeclaration, DescribeResponse, Export, Registration,
        registration::Descriptor,
    },
    host as h,
    stream::HookObservation,
};
use hya_bus::{
    AttachmentData, BundleAuthor, CallContext, CallError, Event, NegotiateContext, Packet, Router,
    ServiceTask,
};

use team_reducer::ChannelsTeamReducer;

const API: u64 = 3;
const URI: u64 = 4;
const HOOK: u64 = 5;
const REDUCER: u64 = 6;
const SERVICE: u64 = 8;
const SESSION_END: &str = "mail-session-end";
type Reply<M> = Result<Packet<M, AttachmentData>, CallError>;

/// ABI v3 entry point for one loaded agent-channels generation.
pub struct AgentChannels {
    tools: Tools<tools::MailTools>,
    uri: ChannelUriSchemaHandler,
    hook: Arc<UnreadMailSteerHook>,
    reducers: Reducers<ChannelsTeamReducer>,
    conduit: OnceLock<u64>,
    observer: Mutex<Option<ServiceTask>>,
}

impl BundleAuthor for AgentChannels {
    fn new() -> Self {
        Self {
            tools: Tools::new(tools::MailTools),
            uri: ChannelUriSchemaHandler,
            hook: Arc::new(UnreadMailSteerHook::default()),
            reducers: Reducers::new(ChannelsTeamReducer),
            conduit: OnceLock::new(),
            observer: Mutex::default(),
        }
    }

    fn describe(&self) -> DescribeResponse {
        let mut endpoints = api::endpoints();
        endpoints.extend(
            [
                (
                    "channels.send",
                    "/send",
                    "Deliver mail as the scoped session.",
                ),
                (
                    "channels.send.prepare",
                    contract::SEND_PREPARE_PATH,
                    "Prepare mail for a caller's atomic batch.",
                ),
            ]
            .map(|(id, path, description)| b::Endpoint {
                id: id.into(),
                method: w::HttpMethod::Post as i32,
                scope: b::ApiScope::Session as i32,
                path: path.into(),
                description: description.into(),
            }),
        );
        let mut registrations = [
            (
                tools::SEND,
                "send",
                "Send a message to a channel, peer, or parent.",
            ),
            (
                tools::LIST,
                "list_channel",
                "List visible channels, unread mail counts, and direct-child status.",
            ),
        ]
        .map(|(handle, name, description)| Registration {
            handle,
            interface_id: tool::ID,
            descriptor: Some(Descriptor::Tool(b::ToolRegistration {
                schema: Some(w::ToolSchema {
                    name: name.into(),
                    description: description.into(),
                    ..Default::default()
                }),
                conduit_completions: true,
                ..Default::default()
            })),
        })
        .to_vec();
        registrations.extend([
            Registration {
                handle: API,
                interface_id: bundle_api::ID,
                descriptor: Some(Descriptor::Api(b::ApiRegistration { endpoints })),
            },
            Registration {
                handle: URI,
                interface_id: uri_handler::ID,
                descriptor: Some(Descriptor::Uri(b::UriRegistration {
                    scheme: "channel".into(),
                    writable: false,
                    description: "Read team mail with channel://<id>?last=N and mark it seen."
                        .into(),
                })),
            },
            Registration {
                handle: HOOK,
                interface_id: hook_api::ID,
                descriptor: Some(Descriptor::Hook(b::HookRegistration {
                    interests: vec![
                        b::HookPoint::ToolVisibility,
                        b::HookPoint::ToolExecuteAfter,
                        b::HookPoint::TurnAdmit,
                        b::HookPoint::HeadlessRun,
                    ]
                    .into_iter()
                    .map(|point| b::HookInterest {
                        point: point as i32,
                        mode: b::HookMode::Intercept as i32,
                        ..Default::default()
                    })
                    .chain([b::HookInterest {
                        point: b::HookPoint::SessionEnd as i32,
                        mode: b::HookMode::Observe as i32,
                        observe_conduit: SESSION_END.into(),
                        ..Default::default()
                    }])
                    .collect(),
                    health_service_handle: Some(SERVICE),
                    ..Default::default()
                })),
            },
            Registration {
                handle: REDUCER,
                interface_id: reducer::ID,
                descriptor: Some(Descriptor::Reducer(b::ReducerRegistration {
                    owner_bundle: AGENT_CHANNELS_BUNDLE_ID.into(),
                    schema_version: 1,
                    observed_bundles: vec![contract::MULTI_AGENT_BUNDLE_ID.into()],
                })),
            },
        ]);
        DescribeResponse {
            concurrency: Concurrency::Concurrent as i32,
            requires: [
                "SessionStore",
                "CatalogReader",
                "TurnRunner",
                "BundleStorage",
                "EventBus",
            ]
            .map(|name| hya_bus::wire::handshake::InterfaceRequirement {
                interface: format!("hya.native.v3.host.{name}"),
                min_revision: 1,
                min_host_release: None,
            })
            .into_iter()
            .chain([hya_bus::bus::requirement_v2()])
            .collect(),
            exports: vec![
                Export {
                    interface: "hya.native.v3.bundle.Service".into(),
                    interface_id: service_api::ID,
                    revision: service_api::REVISION,
                    handle: SERVICE,
                    name: AGENT_CHANNELS_SERVICE_ID.into(),
                    ..Default::default()
                },
                Export {
                    interface: "hya.native.v3.bundle.CommitObserver".into(),
                    interface_id: commit_observer::ID,
                    revision: commit_observer::REVISION,
                    handle: hook::COMMIT,
                    name: "mail-consumed".into(),
                    ..Default::default()
                },
            ],
            conduits: vec![ConduitDeclaration {
                name: SESSION_END.into(),
                direction: w::Direction::HostToBundle as i32,
                class: w::DeliveryClass::LosslessOrdered as i32,
                message_type: "hya.native.v3.stream.HookObservation".into(),
                session_byte_cap: 65536,
                ..Default::default()
            }],
            registrations,
            ..Default::default()
        }
    }

    fn negotiate(&self, ctx: &NegotiateContext) -> Result<(), CallError> {
        let id = ctx
            .conduits
            .iter()
            .find(|row| row.name == SESSION_END)
            .and_then(|row| row.conduit.as_ref())
            .ok_or(STATUS_FAILED_PRECONDITION)?
            .id;
        self.conduit
            .set(id)
            .map_err(|_| STATUS_FAILED_PRECONDITION)?;
        template::own_templates().map_err(|err| error(STATUS_INVALID_ARGUMENT, err))?;
        Ok(())
    }

    fn route(router: &mut Router<Self>) {
        Tools::register(router, |bundle| &bundle.tools);
        Reducers::register(router, |bundle| &bundle.reducers);
        hya_bus::register_interface!(router, bundle_api);
        hya_bus::register_interface!(router, hook_api);
        hya_bus::register_interface!(router, service_api);
        router.register(uri_handler::ID, |bundle, ctx, req, packet| {
            Box::pin(uri_handler::dispatch(
                &bundle.uri,
                ctx,
                uri_handler::REVISION,
                req.method,
                req.context.encoding,
                packet,
            ))
        });
        router.register(commit_observer::ID, |bundle, ctx, req, packet| {
            Box::pin(commit_observer::dispatch(
                bundle.hook.as_ref(),
                ctx,
                commit_observer::REVISION,
                req.method,
                req.context.encoding,
                packet,
            ))
        });
    }
}

impl hook_api::Handler<CallContext<'_>, AttachmentData> for AgentChannels {
    async fn intercept(
        &self,
        host: &CallContext<'_>,
        req: Packet<b::InterceptRequest, AttachmentData>,
    ) -> Reply<b::InterceptResponse> {
        use b::intercept_request::Input;
        if let Some(Input::Visibility(input)) = req.message.input.as_ref() {
            let mut reply = Packet::<b::InterceptResponse, _>::default();
            let tools: Vec<String> = ["send", "list_channel"]
                .into_iter()
                .filter(|name| {
                    input
                        .candidate_tools
                        .iter()
                        .any(|candidate| candidate == name)
                })
                .map(str::to_owned)
                .collect();
            if tools.is_empty() {
                return Ok(reply);
            }
            let active = match req.message.session.as_deref().filter(|s| !s.is_empty()) {
                Some(raw) => {
                    let session = rpc::parse_session(raw)?;
                    AgentChannelsService::has_active_channels(host, session).await?
                }
                None => false,
            };
            if !active {
                reply.message.outcome = Some(b::intercept_response::Outcome::Visibility(
                    b::VisibilityOutcome {
                        decision: b::VisibilityDecision::Hide as i32,
                        tools,
                    },
                ));
            }
            return Ok(reply);
        }
        let session = rpc::parse_session(
            req.message
                .session
                .as_deref()
                .ok_or(STATUS_INVALID_ARGUMENT)?,
        )?;
        let mut reply = Packet::<b::InterceptResponse, _>::default();
        match req.message.input.as_ref() {
            Some(Input::ToolAfter(input)) => {
                return self.hook.after(host, session, &req, input).await;
            }
            Some(Input::TurnAdmit(input)) => {
                if let Some(agent) = &input.agent {
                    team_contract::publish_policy(host, session, agent).await?;
                }
                reply.message.outcome = Some(b::intercept_response::Outcome::TurnAdmit(
                    b::TurnAdmitOutcome {
                        decision: Some(b::turn_admit_outcome::Decision::Admit(w::Empty {})),
                    },
                ));
            }
            Some(Input::Headless(input)) if input.phase() == b::HeadlessPhase::TurnEnded => {
                let root = AgentChannelsService::team_root(host, session).await?;
                if root == session {
                    let projected = rpc::read_team(host, root).await?;
                    reply.message.outcome = contract_hook::unread_mail_line(
                        contract_hook::unread_root_mail(&projected)?,
                    )
                    .map(b::intercept_response::Outcome::PendingLine);
                }
            }
            _ => {}
        }
        Ok(reply)
    }
}

impl service_api::Handler<CallContext<'_>, AttachmentData> for AgentChannels {
    async fn start(
        &self,
        host: &CallContext<'_>,
        _: Packet<b::ExportRef, AttachmentData>,
    ) -> Reply<w::Empty> {
        let id = *self.conduit.get().ok_or(STATUS_FAILED_PRECONDITION)?;
        let hook = self.hook.clone();
        let task = host.spawn_service(move |host| {
            Box::pin(async move {
                let conduit = host.conduit(id)?;
                loop {
                    let records = tokio::select! {
                        () = host.cancellation().cancelled() => return Ok(()),
                        records = conduit.read(0, 32) => records?,
                    };
                    for record in records {
                        let observation = hya_bus_transport::decode_message::<HookObservation>(
                            &record.payload,
                            host.encoding() as u32,
                        )?;
                        let Some(session) = observation.session else {
                            continue;
                        };
                        let session = rpc::parse_session(&session)?;
                        let status = host
                            .host()
                            .call(
                                turn_runner::TURN_STATUS,
                                Packet::new(w::SessionRef {
                                    session: session.to_string(),
                                }),
                            )
                            .await;
                        if !status.is_ok_and(|reply| reply.message.state() == h::TurnState::Running)
                        {
                            hook.clear(session);
                            team_contract::clear_policy(host, session).await;
                        }
                    }
                }
            })
        })?;
        *self
            .observer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(task);
        Ok(Packet::default())
    }

    async fn stop(
        &self,
        _: &CallContext<'_>,
        _: Packet<b::StopRequest, AttachmentData>,
    ) -> Reply<w::Empty> {
        let task = self
            .observer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(task) = task {
            task.stop().await?;
        }
        Ok(Packet::default())
    }

    async fn health(
        &self,
        _: &CallContext<'_>,
        _: Packet<b::ExportRef, AttachmentData>,
    ) -> Reply<b::HealthResponse> {
        let healthy = self
            .observer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .is_some_and(|task| !task.is_finished());
        Ok(Packet::new(b::HealthResponse {
            healthy,
            status: if healthy { "ready" } else { "stopped" }.into(),
            details: None,
        }))
    }
}

impl bundle_api::Handler<CallContext<'_>, AttachmentData> for AgentChannels {
    async fn handle(
        &self,
        host: &CallContext<'_>,
        req: Packet<b::HandleRequest, AttachmentData>,
    ) -> Reply<w::BundleApiResult> {
        let mut offers = Vec::new();
        let response = if matches!(
            req.message.api.as_str(),
            "channels.send" | "channels.send.prepare"
        ) {
            let session = rpc::parse_session(
                req.message
                    .session
                    .as_deref()
                    .ok_or(STATUS_INVALID_ARGUMENT)?,
            )?;
            let result = if req.message.api == "channels.send.prepare" {
                let input = decode_body(&req, &req.message.body)?.ok_or(STATUS_INVALID_ARGUMENT)?;
                match send::prepare(host, session, input).await {
                    Ok(body) => {
                        // v2 callers use the JSON body. v3 callers receive grants for these same facts.
                        offers = serde_json::from_value::<Vec<Event>>(body["events"].clone())
                            .map_err(|err| error(STATUS_INTERNAL, err.to_string()))?;
                        Ok(body)
                    }
                    err => err,
                }
            } else {
                let input = decode_body(&req, &req.message.body)?.ok_or(STATUS_INVALID_ARGUMENT)?;
                send::send(host, session, input).await
            };
            match result {
                Ok(body) => api::NativeBundleApiReply { status: 200, body },
                Err(err) => {
                    let (status, code) = match err.code {
                        STATUS_INVALID_ARGUMENT | STATUS_PERMISSION_DENIED => {
                            (400, "invalid_argument")
                        }
                        STATUS_NOT_FOUND => (404, "not_found"),
                        STATUS_ABORTED | STATUS_FAILED_PRECONDITION => (409, "failed_precondition"),
                        STATUS_UNAVAILABLE => (503, "unavailable"),
                        _ => (500, "internal"),
                    };
                    api::NativeBundleApiReply {
                        status,
                        body: serde_json::json!({ "error": { "code": code, "message": err.message }}),
                    }
                }
            }
        } else {
            api::read(host, &req.message).await?
        };
        let mut reply = Packet::new(w::BundleApiResult {
            status: response.status,
            ..Default::default()
        });
        reply.message.body = Some(attach_json(&mut reply, &response.body)?);
        for event in offers {
            let Event::Extension {
                session,
                kind,
                payload,
                ..
            } = event
            else {
                return Err(STATUS_INTERNAL.into());
            };
            let payload = Some(attach_json(&mut reply, &payload)?);
            reply
                .message
                .prepared_event_offers
                .push(w::PreparedEventOffer {
                    session: session.to_string(),
                    kind,
                    payload,
                });
        }
        Ok(reply)
    }
}

#[cfg(test)]
mod tests;
