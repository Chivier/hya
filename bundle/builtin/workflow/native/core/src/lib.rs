//! Native ABI v3 workflow catalog and execution.

use std::sync::Arc;

/// Native HTTP/gRPC `BundleApi` handler for `hya/workflow`.
pub mod api;
/// Workflow filesystem & bundle catalog discovery.
pub mod catalog;
/// `hya workflow` command endpoints of the BundleApi handler.
mod cli;
/// Compiler for user-authored Workflow documents.
pub mod compile;
/// Workflow DAG preflight, scheduling, and loop verification.
pub mod dag;
/// Typed workflow execution and control error definitions.
pub mod error;
/// Durable `hya/workflow` extension events.
pub mod events;
/// Workflow identities, commands, and replay projections.
pub mod model;
/// Durable `Event::Extension` projection reducer for `hya/workflow`.
pub mod reducer;
mod rpc;
/// Workflow supervisor owning workflow admission and runs.
pub mod service;
/// Native `workflow` model tool.
pub mod tool;

pub use api::WorkflowBundleApiHandler;
pub use catalog::{
    FIRST_PARTY_BUNDLE_ID, ResolvedWorkflow, WorkflowCatalog, WorkflowCatalogOwner,
    WorkflowCatalogRoots, bundle_workflow_revision, discover_workflow_files_in_root,
    load_workflow_file, workflow_dirs_for_workdir, workflow_project_dir, workflow_user_dir,
};
pub use dag::{
    PreparedWorkflowRun, StageReport, StageStatus, WorkflowRunReport, WorkflowStatus,
    prepare_workflow_run,
};
pub use error::{
    WorkflowControlError, WorkflowError, bounded_error, map_workflow_error_with_detail,
    map_workflow_preflight_error,
};
pub use events::WorkflowEvent;
pub use reducer::{
    WorkflowProjectionReducer, decode_workflow_projection, extension_event_parts, historical_run,
    workflow_event_run,
};
pub use service::{
    WORKFLOW_BUNDLE_ID, WORKFLOW_SERVICE_ID, WorkflowInvocation, WorkflowService,
    workflow_request_hash,
};
pub use tool::WorkflowTool;

/// The Workflow sources this bundle ships as `assets:` (asset id, source).
const OWN_WORKFLOWS: [(&str, &str); 1] = [(
    "plan-impl-review",
    include_str!("../../../workflows/plan-impl-review.hya.md"),
)];

/// Compile this bundle's own Workflow sources, so a broken one fails the
/// bundle's registration (a bundle load diagnostic) instead of becoming an
/// `INVALID:` catalog row.
fn validate_own_workflows() -> Result<(), String> {
    for (id, source) in OWN_WORKFLOWS {
        let path = format!("workflows/{id}.hya.md");
        let workflow = compile::compile(compile::WorkflowSource::new(&path, source))
            .map_err(|error| format!("hya/workflow `{path}`: {error}"))?;
        let name = workflow.definition().name();
        if name != id {
            return Err(format!(
                "hya/workflow `{path}`: the Workflow declares `{name}`"
            ));
        }
    }
    Ok(())
}

use hya_bus::dispatch::bundle::{
    bundle_api, hook as hook_api, reducer as reducer_api, service as service_api, tool as tool_api,
};
use hya_bus::reducer::Reducers;
use hya_bus::tools::Tools;
use hya_bus::wire::{
    self as w, bundle as b,
    handshake::{
        Concurrency, DescribeResponse, Export, InterfaceRequirement, Registration,
        registration::Descriptor,
    },
};
use hya_bus::{
    AttachmentData, BundleAuthor, CallContext, CallError, NegotiateContext, Packet, Router,
};

type Reply<M> = Result<Packet<M, AttachmentData>, CallError>;

/// ABI v3 entry point for the workflow runtime and contributed CLI endpoints.
pub struct Workflow {
    service: Arc<WorkflowService>,
    tool: Tools<WorkflowTool>,
    api: WorkflowBundleApiHandler,
    reducers: Reducers<WorkflowProjectionReducer>,
}

impl BundleAuthor for Workflow {
    fn new() -> Self {
        let service = Arc::new(WorkflowService::new());
        Self {
            tool: Tools::new(WorkflowTool::new(service.clone())),
            api: WorkflowBundleApiHandler::new(service.clone()),
            reducers: Reducers::new(WorkflowProjectionReducer),
            service,
        }
    }

    fn describe(&self) -> DescribeResponse {
        DescribeResponse {
            concurrency: Concurrency::Concurrent as i32,
            requires: [
                "SessionStore",
                "CatalogReader",
                "ModelCaller",
                "BusyLeases",
                "ToolHost",
            ]
            .map(|name| InterfaceRequirement {
                interface: format!("hya.native.v3.host.{name}"),
                min_revision: 1,
                min_host_release: None,
            })
            .into_iter()
            .chain([hya_bus::bus::requirement_v2()])
            .collect(),
            exports: vec![Export {
                interface: "hya.native.v3.bundle.Service".into(),
                interface_id: service_api::ID,
                revision: service_api::REVISION,
                handle: rpc::SERVICE_HANDLE,
                name: WORKFLOW_SERVICE_ID.into(),
                ..Default::default()
            }],
            registrations: vec![
                Registration {
                    handle: 2,
                    interface_id: tool_api::ID,
                    descriptor: Some(Descriptor::Tool(b::ToolRegistration {
                        schema: Some(w::ToolSchema {
                            name: "workflow".into(),
                            description: "List, inspect, select, and run a Workflow.".into(),
                            ..Default::default()
                        }),
                        conduit_completions: true,
                        ..Default::default()
                    })),
                },
                Registration {
                    handle: 3,
                    interface_id: bundle_api::ID,
                    descriptor: Some(Descriptor::Api(b::ApiRegistration {
                        endpoints: WorkflowBundleApiHandler::endpoints_list().to_vec(),
                    })),
                },
                Registration {
                    handle: 4,
                    interface_id: reducer_api::ID,
                    descriptor: Some(Descriptor::Reducer(b::ReducerRegistration {
                        owner_bundle: WORKFLOW_BUNDLE_ID.into(),
                        schema_version: 1,
                        observed_bundles: Vec::new(),
                    })),
                },
                Registration {
                    handle: 5,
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
            ..Default::default()
        }
    }

    fn negotiate(&self, _: &NegotiateContext) -> Result<(), CallError> {
        validate_own_workflows().map_err(|err| {
            hya_bundle_native_v3::error(hya_bus::status::STATUS_INVALID_ARGUMENT, err)
        })
    }

    fn route(router: &mut Router<Self>) {
        Tools::register(router, |bundle| &bundle.tool);
        Reducers::register(router, |bundle| &bundle.reducers);
        hya_bus::register_interface!(router, hook_api);
        hya_bus::register_interface!(router, service_api);
        router.register(bundle_api::ID, |bundle, ctx, req, packet| {
            Box::pin(bundle_api::dispatch(
                &bundle.api,
                ctx,
                bundle_api::REVISION,
                req.method,
                req.context.encoding,
                packet,
            ))
        });
    }
}

impl service_api::Handler<CallContext<'_>, AttachmentData> for Workflow {
    async fn start(
        &self,
        host: &CallContext<'_>,
        _: Packet<b::ExportRef, AttachmentData>,
    ) -> Reply<w::Empty> {
        self.service.start(host).await?;
        Ok(Packet::default())
    }

    async fn stop(
        &self,
        _: &CallContext<'_>,
        _: Packet<b::StopRequest, AttachmentData>,
    ) -> Reply<w::Empty> {
        self.service.stop().await?;
        Ok(Packet::default())
    }

    async fn health(
        &self,
        _: &CallContext<'_>,
        _: Packet<b::ExportRef, AttachmentData>,
    ) -> Reply<b::HealthResponse> {
        let healthy = self.service.is_started();
        Ok(Packet::new(b::HealthResponse {
            healthy,
            status: if healthy { "ready" } else { "stopped" }.into(),
            details: None,
        }))
    }

    async fn cancel_session(
        &self,
        _: &CallContext<'_>,
        request: Packet<b::ServiceSession, AttachmentData>,
    ) -> Reply<b::CancelSessionResponse> {
        let session = rpc::parse_session(&request.message.session)?;
        Ok(Packet::new(b::CancelSessionResponse {
            signalled: self.service.cancel_session(session),
        }))
    }

    async fn wait_session_idle(
        &self,
        _: &CallContext<'_>,
        request: Packet<b::ServiceSession, AttachmentData>,
    ) -> Reply<w::Empty> {
        let session = rpc::parse_session(&request.message.session)?;
        self.service.wait_session_idle(session).await?;
        Ok(Packet::default())
    }
}

impl hook_api::Handler<CallContext<'_>, AttachmentData> for Workflow {
    async fn intercept(
        &self,
        host: &CallContext<'_>,
        request: Packet<b::InterceptRequest, AttachmentData>,
    ) -> Reply<b::InterceptResponse> {
        let mut reply = Packet::<b::InterceptResponse, AttachmentData>::default();
        if let Some(b::intercept_request::Input::Visibility(input)) = &request.message.input
            && input.candidate_tools.iter().any(|tool| tool == "workflow")
            && !self
                .service
                .should_expose_tool(host, request.message.session.as_deref())
                .await?
        {
            reply.message.outcome = Some(b::intercept_response::Outcome::Visibility(
                b::VisibilityOutcome {
                    decision: b::VisibilityDecision::Hide as i32,
                    tools: vec!["workflow".into()],
                },
            ));
        }
        Ok(reply)
    }
}

#[cfg(test)]
mod tests;
