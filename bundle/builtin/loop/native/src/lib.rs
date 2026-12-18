//! Native ABI v3 implementation of `hya/loop`.

use hya_bundle_iteration_driver::session_runs::SessionRuns;
use hya_bus::dispatch::bundle::{bundle_api, driver as driver_api, service as service_api};
use hya_bus::wire::bundle as b;
use hya_bus::wire::handshake::{
    Concurrency, DescribeResponse, Export, Registration, registration::Descriptor,
};
use hya_bus::{BundleAuthor, Router};
#[cfg(hya_bus)]
mod via_bus;

/// Loop driver, worker session executor, and iteration runner.
pub mod driver;
/// The verifier agent, model-backed planner, hook wrappers, and stop hooks.
pub mod evaluators;
/// Verifier + planner + predicate [`LoopGate`].
pub mod gate;
/// Deterministic `--while` / `--until` shell exit predicates.
pub mod predicate;
/// Managed lifecycle service for `hya/loop`.
pub mod service;
/// Core loop domain types, traits, budget validation, and transcript rendering.
pub mod types;

pub use driver::{
    IterationDriver, LoopRunRequest, LoopRunner, NativeLoopDriver, WorkerSessionExecutor,
    drive_loop, run_loop,
};
pub use evaluators::{
    AgentLoopVerifier, DEFAULT_LOOP_PLANNER_SYSTEM, DEFAULT_LOOP_VERIFIER_RUBRIC, HookLoopPlanner,
    HookLoopVerifier, ModelLoopPlanner, RuntimeShouldStopHook, VERIFIER_AGENT,
    VERIFIER_FAILED_REASON, VERIFIER_NO_VERDICT_REASON,
};
pub use gate::LoopGate;
pub use predicate::{
    DEFAULT_PREDICATE_TIMEOUT_SECS, LoopPredicate, LoopPredicateOutcome, LoopPredicateSpec,
    PredicateMode,
};
pub use service::{LoopLifecycle, LoopService};
pub use types::{
    DEFAULT_LOOP_BUDGET, DEFAULT_MAX_WALL_CLOCK_SECS, EvidenceQuality, GateOutcome,
    HARD_MAX_ITERATIONS, IterationExecutor, IterationGate, LOOP_BUNDLE_ID, LOOP_DRIVER_ID,
    LOOP_SERVICE_ID, LoopConfig, LoopPlanner, LoopShouldStopHook, LoopVerifier, PlannerOutput,
    SafetyCaps, VerifierVerdict, clamp_budget, render_transcript, skill_prompt_body,
    validate_budget, wrap_up_directive,
};

const DRIVER_HANDLE: u64 = 1;
const API_HANDLE: u64 = 3;

struct Loop {
    service: LoopLifecycle,
    driver: NativeLoopDriver,
}

impl BundleAuthor for Loop {
    fn new() -> Self {
        let service = std::sync::Arc::new(LoopService::new());
        Self {
            driver: NativeLoopDriver::new(service.clone()),
            service: LoopLifecycle {
                runs: std::sync::Arc::new(SessionRuns::new(LoopRunner::new(service.clone()))),
                service,
            },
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
                "EventBus",
            ]
            .map(|name| hya_bus::wire::handshake::InterfaceRequirement {
                interface: format!("hya.native.v3.host.{name}"),
                min_revision: 1,
                min_host_release: None,
            })
            .into(),
            // Keep the installed manifest and Describe identical on pre-directory SDKs.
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
                    name: LOOP_DRIVER_ID.into(),
                    ..Default::default()
                },
                Export {
                    interface: "hya.native.v3.bundle.Service".into(),
                    interface_id: service_api::ID,
                    revision: service_api::REVISION,
                    handle: 2,
                    name: "loop".into(),
                    ..Default::default()
                },
            ],
            registrations: vec![Registration {
                handle: API_HANDLE,
                interface_id: bundle_api::ID,
                descriptor: Some(Descriptor::Api(b::ApiRegistration {
                    endpoints: SessionRuns::<LoopRunner>::endpoints("loop"),
                })),
            }],
            declared_points: types::LOOP_HOOK_POINTS
                .map(|point| format!("hya/loop:{point}"))
                .into(),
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
        via_bus::register_binary(router, DRIVER_HANDLE);
        router.register(bundle_api::ID, |bundle, ctx, req, packet| {
            Box::pin(bundle_api::dispatch(
                bundle.service.runs.as_ref(),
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

hya_bus::export_native_bundle_v3!(Loop, id = "hya/loop", version = "0.2.7");

#[cfg(test)]
mod tests;
