//! Native ABI v3 implementation of `hya/goal`.

use hya_bus::dispatch::bundle::{driver as driver_api, service as service_api};
use hya_bus::wire::handshake::{Concurrency, DescribeResponse, Export};
use hya_bus::{BundleAuthor, Router};
/// Goal-mode iteration driver, safety caps, contract validation, and [`NativeGoalDriver`].
pub mod driver;
/// Independent goal evaluators ([`ModelGoalEvaluator`] and [`PluginGoalEvaluator`]).
pub mod evaluator;
/// Managed service for `hya/goal`.
pub mod service;

pub use driver::{
    DEFAULT_MAX_ITERATIONS, GOAL_DRIVER_ID, GateOutcome, GoalGate, GoalRunRequest, IterationDriver,
    IterationExecutor, IterationGate, LeadTurnExecutor, NativeGoalDriver, SafetyCaps, prepare_goal,
    render_transcript, run_goal, validate_goal_condition, wrap_up_directive,
};
pub use evaluator::{
    DEFAULT_EVALUATOR_SYSTEM_PROMPT, EVALUATE_HOOK, EVALUATE_HOOK_POINT, EvaluateHookInput,
    EvaluateHookReply, GoalEvaluator, MALFORMED_VERDICT_REASON, ModelGoalEvaluator,
    PLUGIN_HOOK_ERROR_REASON, PluginGoalEvaluator, Verdict, resolve_evaluator_model,
    skill_prompt_body,
};
pub use service::{BUNDLE_ID, GOAL_SERVICE_ID, GoalDriverService};

const DRIVER_HANDLE: u64 = 1;

struct Goal {
    service: GoalDriverService,
    driver: NativeGoalDriver,
}

impl BundleAuthor for Goal {
    fn new() -> Self {
        Self {
            driver: NativeGoalDriver,
            service: GoalDriverService::new(),
        }
    }

    fn describe(&self) -> DescribeResponse {
        DescribeResponse {
            concurrency: Concurrency::Concurrent as i32,
            requires: [
                "SessionStore",
                "CatalogReader",
                "TurnRunner",
                "ModelCaller",
                "ExtensionRegistry",
            ]
            .map(|name| hya_bus::wire::handshake::InterfaceRequirement {
                interface: format!("hya.native.v3.host.{name}"),
                min_revision: 1,
                min_host_release: None,
            })
            .into(),
            // The same manifest must also load when built with the pinned SDK.
            optional: vec![hya_bus::wire::handshake::InterfaceRequirement {
                interface: "hya.native.v3.host.CapabilityDirectory".into(),
                min_revision: 1,
                min_host_release: None,
            }],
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

hya_bus::export_native_bundle_v3!(Goal, id = "hya/goal", version = "0.2.6");

#[cfg(test)]
mod tests;
