//! Native ABI v3 implementation of `hya/goal`.

use std::sync::Arc;

use hya_bundle_iteration_driver::session_runs::SessionRuns;
use hya_bus::dispatch::bundle::{
    bundle_api, driver as driver_api, hook as hook_api, service as service_api, tool as tool_api,
};
use hya_bus::tools::Tools;
use hya_bus::wire::handshake::{
    Concurrency, DescribeResponse, Export, Registration, registration::Descriptor,
};
use hya_bus::wire::{self as w, bundle as b};
use hya_bus::{AttachmentData, BundleAuthor, CallContext, CallError, Packet, Router};
/// Goal-mode iteration driver, safety caps, contract validation, and [`NativeGoalDriver`].
pub mod driver;
/// Independent goal evaluators ([`ModelGoalEvaluator`] and [`PluginGoalEvaluator`]).
pub mod evaluator;
/// The worker's completion report and the independent review it starts.
pub mod review;
/// Managed service for `hya/goal`.
pub mod service;

pub use driver::{
    DEFAULT_MAX_ITERATIONS, GOAL_DRIVER_ID, GateOutcome, GoalGate, GoalRunRequest, GoalRunner,
    IterationDriver, IterationExecutor, IterationGate, LeadTurnExecutor, NativeGoalDriver,
    SafetyCaps, prepare_goal, render_transcript, run_goal, validate_goal_condition,
    wrap_up_directive,
};
pub use evaluator::{
    DEFAULT_EVALUATOR_SYSTEM_PROMPT, EVALUATE_HOOK, EVALUATE_HOOK_POINT, EvaluateHookInput,
    EvaluateHookReply, GoalEvaluator, MALFORMED_VERDICT_REASON, ModelGoalEvaluator,
    PLUGIN_HOOK_ERROR_REASON, PluginGoalEvaluator, Verdict, resolve_evaluator_model,
    skill_prompt_body,
};
pub use review::{ActiveGoals, GoalComplete, REVIEWER_AGENT};
pub use service::{BUNDLE_ID, GOAL_SERVICE_ID, GoalDriverService};

const DRIVER_HANDLE: u64 = 1;
const TOOL_HANDLE: u64 = 3;
const API_HANDLE: u64 = 4;
const HOOK_HANDLE: u64 = 5;

struct Goal {
    service: GoalDriverService,
    driver: NativeGoalDriver,
    tools: Tools<GoalComplete>,
    /// Goals started by `/goal` in an open session.
    runs: Arc<SessionRuns<GoalRunner>>,
}

impl BundleAuthor for Goal {
    fn new() -> Self {
        let goals = Arc::new(ActiveGoals::default());
        let runs = Arc::new(SessionRuns::new(GoalRunner {
            goals: Arc::clone(&goals),
        }));
        Self {
            tools: Tools::new(GoalComplete(Arc::clone(&goals))),
            driver: NativeGoalDriver { goals },
            service: GoalDriverService::with_runs(Arc::clone(&runs)),
            runs,
        }
    }

    fn describe(&self) -> DescribeResponse {
        DescribeResponse {
            concurrency: Concurrency::Concurrent as i32,
            requires: ["SessionStore", "CatalogReader", "TurnRunner", "ModelCaller"]
                .map(|name| hya_bus::wire::handshake::InterfaceRequirement {
                    interface: format!("hya.native.v3.host.{name}"),
                    min_revision: 1,
                    min_host_release: None,
                })
                .into(),
            optional: vec![hya_bus::bus::requirement_v2()],
            exports: vec![
                Export {
                    interface: "hya.native.v3.bundle.Driver".into(),
                    interface_id: driver_api::ID,
                    revision: driver_api::REVISION,
                    handle: DRIVER_HANDLE,
                    name: driver::GOAL_DRIVER_ID.into(),
                    ..Default::default()
                },
                Export {
                    interface: "hya.native.v3.bundle.Service".into(),
                    interface_id: service_api::ID,
                    revision: service_api::REVISION,
                    handle: 2,
                    name: "goal".into(),
                    ..Default::default()
                },
            ],
            registrations: vec![
                Registration {
                    handle: API_HANDLE,
                    interface_id: bundle_api::ID,
                    descriptor: Some(Descriptor::Api(b::ApiRegistration {
                        endpoints: SessionRuns::<GoalRunner>::endpoints("goal"),
                    })),
                },
                Registration {
                    handle: TOOL_HANDLE,
                    interface_id: tool_api::ID,
                    descriptor: Some(Descriptor::Tool(b::ToolRegistration {
                        schema: Some(w::ToolSchema {
                            name: review::TOOL.into(),
                            description: "Report that the active goal is complete and have an \
                                      independent reviewer verify it."
                                .into(),
                            ..Default::default()
                        }),
                        conduit_completions: true,
                        ..Default::default()
                    })),
                },
                Registration {
                    handle: HOOK_HANDLE,
                    interface_id: hook_api::ID,
                    descriptor: Some(Descriptor::Hook(b::HookRegistration {
                        interests: vec![b::HookInterest {
                            point: b::HookPoint::ToolVisibility as i32,
                            mode: b::HookMode::Intercept as i32,
                            ..Default::default()
                        }],
                        ..Default::default()
                    })),
                },
            ],
            declared_points: vec![EVALUATE_HOOK.into()],
            ..Default::default()
        }
    }

    fn route(router: &mut Router<Self>) {
        router.register(driver_api::ID, |bundle, ctx, req, packet| {
            Box::pin(driver_api::dispatch(
                &bundle.driver,
                ctx,
                driver_api::REVISION,
                req.method,
                req.context.encoding,
                packet,
            ))
        });
        #[cfg(hya_binary_driver)]
        evaluator::register_binary(router, DRIVER_HANDLE);
        Tools::register(router, |bundle| &bundle.tools);
        hya_bus::register_interface!(router, hook_api);
        router.register(bundle_api::ID, |bundle, ctx, req, packet| {
            Box::pin(bundle_api::dispatch(
                bundle.runs.as_ref(),
                ctx,
                bundle_api::REVISION,
                req.method,
                req.context.encoding,
                packet,
            ))
        });
        router.register(service_api::ID, |bundle, ctx, req, packet| {
            Box::pin(service_api::dispatch(
                &bundle.service,
                ctx,
                service_api::REVISION,
                req.method,
                req.context.encoding,
                packet,
            ))
        });
    }
}

impl hook_api::Handler<CallContext<'_>, AttachmentData> for Goal {
    async fn intercept(
        &self,
        _: &CallContext<'_>,
        request: Packet<b::InterceptRequest, AttachmentData>,
    ) -> Result<Packet<b::InterceptResponse, AttachmentData>, CallError> {
        let mut reply = Packet::<b::InterceptResponse, AttachmentData>::default();
        if let Some(b::intercept_request::Input::Visibility(input)) = &request.message.input
            && input
                .candidate_tools
                .iter()
                .any(|tool| tool == review::TOOL)
        {
            let active = request
                .message
                .session
                .as_deref()
                .is_some_and(|session| self.driver.goals.is_active(session));
            if !active {
                reply.message.outcome = Some(b::intercept_response::Outcome::Visibility(
                    b::VisibilityOutcome {
                        decision: b::VisibilityDecision::Hide as i32,
                        tools: vec![review::TOOL.into()],
                    },
                ));
            }
        }
        Ok(reply)
    }
}

hya_bus::export_native_bundle_v3!(Goal, id = "hya/goal", version = "0.2.9");

#[cfg(test)]
mod tests;
