//! Native ABI v3 exports and their scoped request handlers.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use tokio::sync::oneshot;

use hya_bundle_native_v3::{error, tool_error};
use hya_bus::conversion::{decode_body, decode_cause, decode_finish, json};
use hya_bus::dispatch::bundle::{
    admission, bundle_api, commit_observer, hook, reducer, service, tool,
};
use hya_bus::dispatch::host::{deadline_service, tool_host};
use hya_bus::reducer::Reducers;
use hya_bus::status::*;
use hya_bus::tools::{ToolOutput, ToolRequest, Tools};
use hya_bus::wire::{
    self as w, bundle as b,
    handshake::{
        Concurrency, ConduitDeclaration, DescribeResponse, Export, InterfaceRequirement,
        Registration, registration::Descriptor,
    },
    host as h,
};
use hya_bus::{
    AttachmentData, BundleAuthor, CallContext, CallError, NegotiateContext, Packet, Router,
};
use serde_json::Value;

use crate::api::SupervisorApiHandler;
use crate::fold::TeamReducer;
use crate::hooks::{COMMIT_HANDLE, MultiAgentHooks};
use crate::model::{BUNDLE_ID, CHANNELS_BUNDLE_ID};
use crate::runtime_rpc::{
    ADMISSION_HANDLE, Runtime, ServiceTasks, actor_claim, http_method, parse,
};
use crate::runtime_types::*;
use crate::service::{MULTI_AGENT_SERVICE_ID, SupervisorService};
use crate::supervisor::{Supervisor, lock};
use crate::tool_context::{Tool, ToolCtx};

const SERVICE: u64 = 7;
const HOOK: u64 = 8;
const API: u64 = 9;
const REDUCER: u64 = 12;
const SESSION_END: &str = "multi-agent-session-end";

type Reply<M> = Result<Packet<M, AttachmentData>, CallError>;

/// ABI v3 entry point for the multi-agent bundle.
pub struct MultiAgent {
    tools: Tools<TeamTools>,
    tool_set: Arc<[Box<dyn Tool>; 6]>,
    api: SupervisorApiHandler,
    hooks: Arc<MultiAgentHooks>,
    service: SupervisorService,
    reducers: Reducers<TeamReducer>,
    runtime: Mutex<Option<(Arc<Runtime>, ServiceTasks)>>,
    end_conduit: OnceLock<u64>,
    next_readiness: AtomicU64,
    readiness: Mutex<HashMap<u64, oneshot::Receiver<()>>>,
}

impl BundleAuthor for MultiAgent {
    fn new() -> Self {
        let supervisor = Supervisor::new();
        let tool_set: Arc<[Box<dyn Tool>; 6]> = Arc::new([
            Box::new(crate::ListAgentsTool),
            Box::new(crate::TaskTool::new(supervisor.clone())),
            Box::new(crate::SearchAgentTool::new(supervisor.clone())),
            Box::new(crate::ArchiveTool::new(supervisor.clone())),
            Box::new(crate::WaitTool::new(supervisor.clone())),
            Box::new(crate::ReportTool::new(supervisor.clone())),
        ]);
        Self {
            tools: Tools::new(TeamTools(tool_set.clone())),
            tool_set,
            api: SupervisorApiHandler::new(supervisor.clone()),
            hooks: Arc::new(MultiAgentHooks::new(supervisor.clone())),
            service: SupervisorService::new(supervisor),
            reducers: Reducers::new(TeamReducer),
            runtime: Mutex::default(),
            end_conduit: OnceLock::new(),
            next_readiness: AtomicU64::new(1),
            readiness: Mutex::default(),
        }
    }

    fn describe(&self) -> DescribeResponse {
        use b::{HookMode, HookPoint};
        let mut interests = [
            HookPoint::TurnAdmit,
            HookPoint::TurnStop,
            HookPoint::MessageUserBefore,
            HookPoint::SessionClose,
            HookPoint::HeadlessRun,
            HookPoint::SessionRestore,
            HookPoint::RuntimeRestored,
            HookPoint::ToolVisibility,
            HookPoint::ToolExecuteAfter,
        ]
        .map(|point| b::HookInterest {
            point: point as i32,
            mode: HookMode::Intercept as i32,
            tool_matcher: if point == HookPoint::ToolExecuteAfter {
                "*".into()
            } else {
                String::new()
            },
            ..Default::default()
        })
        .to_vec();
        interests.push(b::HookInterest {
            point: HookPoint::SessionEnd as i32,
            mode: HookMode::Observe as i32,
            observe_conduit: SESSION_END.into(),
            ..Default::default()
        });
        let mut registrations = self
            .tool_set
            .iter()
            .enumerate()
            .map(|(index, tool)| {
                let schema = tool.schema();
                Registration {
                    handle: index as u64 + 1,
                    interface_id: tool::ID,
                    descriptor: Some(Descriptor::Tool(b::ToolRegistration {
                        schema: Some(w::ToolSchema {
                            name: tool.name().into(),
                            description: schema.description,
                            // The tool resource carries the argument schema.
                            ..Default::default()
                        }),
                        result_policy: tool.result_policy() as i32,
                        ends_turn: tool.ends_turn(),
                        conduit_completions: true,
                        ..Default::default()
                    })),
                }
            })
            .collect::<Vec<_>>();
        registrations.extend([
            Registration {
                handle: HOOK,
                interface_id: hook::ID,
                descriptor: Some(Descriptor::Hook(b::HookRegistration {
                    interests,
                    declared_points: vec![crate::contract::SPAWN_POINT.into()],
                    health_service_handle: Some(SERVICE),
                    ..Default::default()
                })),
            },
            Registration {
                handle: API,
                interface_id: bundle_api::ID,
                descriptor: Some(Descriptor::Api(b::ApiRegistration {
                    endpoints: self
                        .api
                        .endpoints()
                        .iter()
                        .map(|entry| b::Endpoint {
                            id: entry.id.clone(),
                            method: http_method(entry.method),
                            scope: match entry.scope {
                                hya_bus::bundle::ApiScope::Session => b::ApiScope::Session as i32,
                                hya_bus::bundle::ApiScope::Global => b::ApiScope::Global as i32,
                            },
                            path: entry.path.clone(),
                            description: entry.description.clone(),
                        })
                        .collect(),
                })),
            },
            Registration {
                handle: REDUCER,
                interface_id: reducer::ID,
                descriptor: Some(Descriptor::Reducer(b::ReducerRegistration {
                    owner_bundle: BUNDLE_ID.into(),
                    schema_version: 1,
                    observed_bundles: vec![CHANNELS_BUNDLE_ID.into()],
                })),
            },
        ]);
        DescribeResponse {
            concurrency: Concurrency::Concurrent as i32,
            requires: [
                ("SessionStore", 1),
                ("BundleStorage", 1),
                ("TurnRunner", 1),
                ("ModelCaller", 1),
                ("EventBus", 1),
                ("CatalogReader", 1),
                ("DeadlineService", 1),
                ("StreamGovernor", 1),
                ("ToolHost", 2),
            ]
            .map(|(name, min_revision)| InterfaceRequirement {
                interface: format!("hya.native.v3.host.{name}"),
                min_revision,
                min_host_release: None,
            })
            .into_iter()
            .chain([hya_bus::bus::requirement_v2()])
            .collect(),
            exports: [
                (
                    "Service",
                    service::ID,
                    service::REVISION,
                    SERVICE,
                    MULTI_AGENT_SERVICE_ID,
                ),
                (
                    "Admission",
                    admission::ID,
                    admission::REVISION,
                    ADMISSION_HANDLE,
                    "resident-admission",
                ),
                (
                    "CommitObserver",
                    commit_observer::ID,
                    commit_observer::REVISION,
                    COMMIT_HANDLE,
                    "wait-ack",
                ),
            ]
            .map(|(name, interface_id, revision, handle, export)| Export {
                interface: format!("hya.native.v3.bundle.{name}"),
                interface_id,
                revision,
                handle,
                name: export.into(),
                ..Default::default()
            })
            .into(),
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

    fn negotiate(&self, context: &NegotiateContext) -> Result<(), CallError> {
        let id = context
            .conduits
            .iter()
            .find(|row| row.name == SESSION_END)
            .and_then(|row| row.conduit.as_ref())
            .ok_or(STATUS_FAILED_PRECONDITION)?
            .id;
        self.end_conduit
            .set(id)
            .map_err(|_| STATUS_ALREADY_EXISTS.into())
    }

    fn route(router: &mut Router<Self>) {
        Tools::register(router, |bundle| &bundle.tools);
        Reducers::register(router, |bundle| &bundle.reducers);
        hya_bus::register_interface!(router, admission);
        hya_bus::register_interface!(router, bundle_api);
        hya_bus::register_interface!(router, commit_observer);
        hya_bus::register_interface!(router, hook);
        hya_bus::register_interface!(router, service);
    }
}

fn call_error(err: HostError) -> CallError {
    let code = match &err {
        HostError::NotFound(_) => STATUS_NOT_FOUND,
        HostError::Conflict(_) => STATUS_ABORTED,
        HostError::StaleClaim(_) => STATUS_FAILED_PRECONDITION,
        HostError::InvalidInput(_) => STATUS_INVALID_ARGUMENT,
        HostError::PermissionDenied(_) => STATUS_PERMISSION_DENIED,
        HostError::Unavailable(_) => STATUS_UNAVAILABLE,
        HostError::Cancelled => STATUS_CANCELLED,
        HostError::Storage(_) | HostError::Internal(_) => STATUS_INTERNAL,
    };
    error(code, err.to_string())
}

struct TeamTools(Arc<[Box<dyn Tool>; 6]>);

impl hya_bus::tools::Tool for TeamTools {
    async fn effects(
        &self,
        request: Packet<b::EffectsRequest, AttachmentData>,
    ) -> Result<b::EffectsResponse, CallError> {
        let effect = match request.message.handle {
            1 | 3 => b::EffectClass::ReadOnly,
            _ => b::EffectClass::SessionControl,
        };
        Ok(b::EffectsResponse {
            footprints: vec![
                b::EffectFootprint {
                    effect_class: effect as i32,
                    ..Default::default()
                };
                request.message.arguments.len()
            ],
        })
    }

    async fn execute(
        &self,
        host: &CallContext<'_>,
        handle: u64,
        request: ToolRequest<'_>,
    ) -> Result<ToolOutput, CallError> {
        let tool = self
            .0
            .get(handle.saturating_sub(1) as usize)
            .ok_or(STATUS_NOT_FOUND)?;
        let scope = host
            .host()
            .call(tool_host::READ_CONTEXT, Packet::default())
            .await?
            .message;
        let args = hya_bundle_native_v3::arguments(&request)?;
        let call = request.message.call.ok_or(STATUS_INVALID_ARGUMENT)?;
        let ctx = ToolCtx {
            host,
            session: Some(parse(&scope.session).map_err(call_error)?),
            roster: scope.roster,
            call: parse(&call.call_id).map_err(call_error)?,
            actor_claim: scope
                .fence
                .as_ref()
                .map(actor_claim)
                .transpose()
                .map_err(call_error)?,
            guidance: scope.guidance,
            cancel: host.cancellation().clone(),
        };
        let value = tool.execute(&ctx, args).await.map_err(tool_error)?;
        Ok(ToolOutput {
            bytes: serde_json::to_vec(&value)
                .map_err(|err| error(STATUS_INTERNAL, err.to_string()))?,
            opaque: false,
            notices: tool.notices(&value),
        })
    }
}

impl service::Handler<CallContext<'_>, AttachmentData> for MultiAgent {
    async fn start(
        &self,
        host: &CallContext<'_>,
        _: Packet<b::ExportRef, AttachmentData>,
    ) -> Reply<w::Empty> {
        let end = *self.end_conduit.get().ok_or(STATUS_FAILED_PRECONDITION)?;
        let (runtime, task) = Runtime::start(host, end, self.hooks.clone()).await?;
        crate::governor::configure_streams(host).await?;
        self.service
            .start(runtime.clone())
            .await
            .map_err(call_error)?;
        *lock(&self.runtime) = Some((runtime, task));
        Ok(Packet::default())
    }

    async fn stop(
        &self,
        _: &CallContext<'_>,
        _: Packet<b::StopRequest, AttachmentData>,
    ) -> Reply<w::Empty> {
        let state = lock(&self.runtime).take();
        if let Some((_, task)) = state {
            let stopped = self.service.stop().await;
            task.stop().await?;
            stopped.map_err(call_error)?;
        }
        Ok(Packet::default())
    }

    async fn health(
        &self,
        _: &CallContext<'_>,
        _: Packet<b::ExportRef, AttachmentData>,
    ) -> Reply<b::HealthResponse> {
        let healthy = self.service.is_started()
            && lock(&self.runtime)
                .as_ref()
                .is_some_and(|(_, task)| !task.is_finished());
        Ok(Packet::new(b::HealthResponse {
            healthy,
            status: if healthy { "ready" } else { "stopped" }.into(),
            details: None,
        }))
    }
}

impl admission::Handler<CallContext<'_>, AttachmentData> for MultiAgent {
    async fn admit(
        &self,
        _: &CallContext<'_>,
        req: Packet<b::AdmitRequest, AttachmentData>,
    ) -> Reply<b::AdmitResponse> {
        let runtime = lock(&self.runtime)
            .as_ref()
            .map(|(runtime, _)| runtime.clone())
            .ok_or(STATUS_FAILED_PRECONDITION)?;
        let session = parse(&req.message.session).map_err(call_error)?;
        let message_id = runtime
            .admit(session, req.message.fence.as_ref())
            .await
            .map_err(call_error)?;
        Ok(Packet::new(b::AdmitResponse {
            message_id: message_id.map(|id| id.to_string()),
        }))
    }
}

impl commit_observer::Handler<CallContext<'_>, AttachmentData> for MultiAgent {
    async fn committed(
        &self,
        _: &CallContext<'_>,
        req: Packet<b::CommitNotice, AttachmentData>,
    ) -> Reply<w::Empty> {
        self.hooks.committed(req.message.staging_token);
        Ok(Packet::default())
    }
}

impl bundle_api::Handler<CallContext<'_>, AttachmentData> for MultiAgent {
    async fn handle(
        &self,
        _: &CallContext<'_>,
        req: Packet<b::HandleRequest, AttachmentData>,
    ) -> Reply<w::BundleApiResult> {
        use hya_bus::bundle::{ApiMethod, ApiScope};
        let body: Value = decode_body(&req, &req.message.body)?.unwrap_or(Value::Null);
        let request = req.message;
        let method = match request.method() {
            w::HttpMethod::Get => ApiMethod::Get,
            w::HttpMethod::Post => ApiMethod::Post,
            w::HttpMethod::Put => ApiMethod::Put,
            w::HttpMethod::Patch => ApiMethod::Patch,
            w::HttpMethod::Delete => ApiMethod::Delete,
            _ => return Err(STATUS_INVALID_ARGUMENT.into()),
        };
        let scope = match request.scope() {
            b::ApiScope::Session => ApiScope::Session,
            b::ApiScope::Global => ApiScope::Global,
            _ => return Err(STATUS_INVALID_ARGUMENT.into()),
        };
        let result = self
            .api
            .handle(NativeBundleApiRequest {
                api: request.api,
                method,
                scope,
                path: request.path,
                path_params: request.path_params.into_iter().collect(),
                query: request.query.into_iter().collect(),
                body,
                session: request
                    .session
                    .as_deref()
                    .map(parse)
                    .transpose()
                    .map_err(call_error)?,
            })
            .await
            .map_err(call_error)?;
        let mut packet = Packet::new(w::BundleApiResult {
            status: u32::from(result.status),
            ..Default::default()
        });
        packet.message.body = Some(json(&mut packet, &result.body)?);
        Ok(packet)
    }
}

impl hook::Handler<CallContext<'_>, AttachmentData> for MultiAgent {
    async fn intercept(
        &self,
        host: &CallContext<'_>,
        req: Packet<b::InterceptRequest, AttachmentData>,
    ) -> Reply<b::InterceptResponse> {
        use b::intercept_request::Input;
        use b::intercept_response::Outcome;

        let session = || {
            req.message
                .session
                .as_deref()
                .ok_or(STATUS_INVALID_ARGUMENT.into())
                .and_then(|id| parse(id).map_err(call_error))
        };
        let input = req.message.input.as_ref().ok_or(STATUS_INVALID_ARGUMENT)?;
        let outcome = match input {
            Input::TurnAdmit(input) => {
                use b::turn_admit_outcome::Decision;
                let outcome = self
                    .hooks
                    .turn_admit(NativeTurnAdmitInput {
                        session: session()?,
                        root: parse(&input.root_session).map_err(call_error)?,
                        agent: input.agent.clone().map(Into::into),
                        actor_claim: input
                            .actor_claim
                            .as_ref()
                            .map(actor_claim)
                            .transpose()
                            .map_err(call_error)?,
                    })
                    .await
                    .map_err(call_error)?;
                let decision = match outcome {
                    NativeTurnAdmitOutcome::Admit => Decision::Admit(w::Empty {}),
                    NativeTurnAdmitOutcome::Refuse { reason } => Decision::RefuseReason(reason),
                    NativeTurnAdmitOutcome::Steer { message } => Decision::SteerText(message),
                    NativeTurnAdmitOutcome::Defer { until } => {
                        let handle = self.next_readiness.fetch_add(1, Ordering::Relaxed);
                        lock(&self.readiness).insert(handle, until);
                        Decision::ReadinessHandle(handle)
                    }
                };
                Some(Outcome::TurnAdmit(b::TurnAdmitOutcome {
                    decision: Some(decision),
                }))
            }
            Input::TurnStop(cause) => Some(Outcome::HeldWork(
                self.hooks
                    .turn_stop(NativeTurnStopInput {
                        session: session()?,
                        cause: decode_cause(*cause)?,
                    })
                    .await
                    .map_err(call_error)?,
            )),
            Input::UserText(text) => Some(Outcome::UserText(
                self.hooks
                    .message_user_before(NativeMessageUserBeforeInput {
                        session: session()?,
                        text: text.clone(),
                    })
                    .await
                    .map_err(call_error)?,
            )),
            Input::SessionClose(_) => {
                self.hooks
                    .session_close(NativeSessionCloseInput {
                        session: session()?,
                    })
                    .await
                    .map_err(call_error)?;
                None
            }
            Input::Headless(input) => {
                let phase = match input.phase() {
                    b::HeadlessPhase::Start => HeadlessRunPhase::Start,
                    b::HeadlessPhase::TurnEnded => HeadlessRunPhase::TurnEnded {
                        finish: decode_finish(input.finish_reason)?,
                    },
                    b::HeadlessPhase::End => HeadlessRunPhase::End,
                    b::HeadlessPhase::Unspecified => return Err(STATUS_INVALID_ARGUMENT.into()),
                };
                let late = if host.deadline_mono_ns() != 0 && host.budget_ns() != 0 {
                    let stage = host
                        .host()
                        .call(deadline_service::GET_WATERMARKS, Packet::default())
                        .await?
                        .message
                        .stage();
                    matches!(
                        stage,
                        h::DeadlineStage::WrapUp | h::DeadlineStage::Final | h::DeadlineStage::Over
                    )
                } else {
                    false
                };
                let input = NativeHeadlessRunInput {
                    session: session()?,
                    phase,
                };
                tokio::select! {
                    () = host.cancellation().cancelled() => return Err(STATUS_CANCELLED.into()),
                    result = self.hooks.headless_run(input, late) => result.map_err(call_error)?.map(Outcome::PendingLine),
                }
            }
            Input::SessionRestore(_) => self
                .hooks
                .session_restore(NativeSessionRestoreInput {
                    session: session()?,
                })
                .await
                .map_err(call_error)?
                .map(Outcome::RestoreText),
            Input::RuntimeRestored(_) => {
                self.hooks.runtime_restored().await.map_err(call_error)?;
                None
            }
            Input::Visibility(input) => {
                let outcome = self
                    .hooks
                    .tool_visibility(ToolVisibilityInput {
                        session: session()?,
                        agent: input.agent.clone().map(Into::into),
                        candidate_tools: input.candidate_tools.clone(),
                        interactive: input.interactive,
                        depth: input.depth,
                    })
                    .await
                    .map_err(call_error)?;
                let (decision, tools) = match outcome {
                    ToolVisibilityOutcome::Preserve => {
                        (b::VisibilityDecision::Preserve, Vec::new())
                    }
                    ToolVisibilityOutcome::Hide { tools } => (b::VisibilityDecision::Hide, tools),
                    ToolVisibilityOutcome::AllowOnly { tools } => {
                        (b::VisibilityDecision::AllowOnly, tools)
                    }
                };
                Some(Outcome::Visibility(b::VisibilityOutcome {
                    decision: decision as i32,
                    tools,
                }))
            }
            Input::ToolAfter(input) => {
                let call = input.call.as_ref().ok_or(STATUS_INVALID_ARGUMENT)?;
                let success = input.result.as_ref().is_some_and(|result| {
                    matches!(result.outcome, Some(w::tool_result::Outcome::Output(_)))
                });
                self.hooks
                    .stage_wait_ack(
                        host,
                        session()?,
                        parse(&call.call_id).map_err(call_error)?,
                        input.staging_token,
                        success,
                    )
                    .await?;
                None
            }
            _ => return Err(STATUS_UNIMPLEMENTED.into()),
        };
        Ok(Packet::new(b::InterceptResponse {
            outcome,
            ..Default::default()
        }))
    }

    async fn await_readiness(
        &self,
        host: &CallContext<'_>,
        request: Packet<b::AwaitReadinessRequest, AttachmentData>,
    ) -> Reply<w::Empty> {
        let ready = lock(&self.readiness)
            .remove(&request.message.readiness_handle)
            .ok_or(STATUS_NOT_FOUND)?;
        tokio::select! {
            () = host.cancellation().cancelled() => Err(STATUS_CANCELLED.into()),
            result = ready => {
                result.map_err(|_| STATUS_FAILED_PRECONDITION)?;
                Ok(Packet::default())
            }
        }
    }

    async fn invoke_declared(
        &self,
        _: &CallContext<'_>,
        _: Packet<b::InvokeDeclaredRequest, AttachmentData>,
    ) -> Reply<b::InvokeDeclaredResponse> {
        Ok(Packet::default())
    }
}
