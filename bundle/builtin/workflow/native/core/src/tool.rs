//! Native `workflow` tool registered by `hya/workflow`.

use std::collections::BTreeMap;
use std::sync::Arc;

use hya_bundle_native_v3::{arguments, check_permission, error, output, tool_error};
use hya_bus::status::*;
use hya_bus::tools::{Tool, ToolOutput, ToolRequest};
use hya_bus::wire::bundle as b;
use hya_bus::{
    Action, AttachmentData, CallContext, CallError, OperationId, Packet, Resource, ToolCallId,
};
use serde::Deserialize;
use serde_json::Value;

use crate::model::{WorkflowCommand, WorkflowDelivery, WorkflowRevision, WorkflowRunId};
use crate::service::{WorkflowInvocation, WorkflowService};

#[derive(Deserialize)]
struct WorkflowToolInput {
    /// Command name. `list` is the default.
    #[serde(default)]
    action: Option<String>,
    /// Declared Workflow name for `info`, `select`, and `run`.
    #[serde(default)]
    name: Option<String>,
    /// Optimistic compiler revision for `select` and `run`.
    #[serde(default)]
    expected_revision: Option<WorkflowRevision>,
    /// Values for the Workflow's declared inputs (`run` only).
    #[serde(default)]
    inputs: BTreeMap<String, Value>,
    /// Stable direct-call run id for idempotent `run` retries.
    #[serde(default)]
    run: Option<WorkflowRunId>,
}

/// Execute one typed Workflow command through [`WorkflowService`].
pub struct WorkflowTool {
    service: Arc<WorkflowService>,
}

impl WorkflowTool {
    /// Construct a [`WorkflowTool`] backed by `service`.
    #[must_use]
    pub fn new(service: Arc<WorkflowService>) -> Self {
        Self { service }
    }
}

impl Tool for WorkflowTool {
    async fn effects(
        &self,
        request: Packet<b::EffectsRequest, AttachmentData>,
    ) -> Result<b::EffectsResponse, CallError> {
        let footprints = request
            .message
            .arguments
            .iter()
            .map(|reference| {
                let input =
                    hya_bundle_native_v3::decode_arguments(&request.attachments, reference)?;
                let effect = match input.get("action").and_then(Value::as_str) {
                    Some("run" | "select") => b::EffectClass::SessionControl,
                    _ => b::EffectClass::ReadOnly,
                };
                Ok(b::EffectFootprint {
                    effect_class: effect as i32,
                    ..Default::default()
                })
            })
            .collect::<Result<_, CallError>>()?;
        Ok(b::EffectsResponse { footprints })
    }

    async fn execute(
        &self,
        host: &CallContext<'_>,
        _: u64,
        request: ToolRequest<'_>,
    ) -> Result<ToolOutput, CallError> {
        let input = arguments(&request)?;
        let input: WorkflowToolInput = serde_json::from_value(input)
            .map_err(|err| error(STATUS_INVALID_ARGUMENT, err.to_string()))?;
        let action = input.action.as_deref().unwrap_or("list");
        let command = match action {
            "list" => WorkflowCommand::List,
            "info" => WorkflowCommand::Info {
                name: required_name(input.name, "info")?,
            },
            "select" => WorkflowCommand::Select {
                name: required_name(input.name, "select")?,
                expected_revision: input.expected_revision,
            },
            "state" => WorkflowCommand::State,
            "run" => {
                let name = input.name.map(|name| name.trim().to_string());
                if name.as_deref().is_some_and(str::is_empty) {
                    return Err(error(
                        STATUS_INVALID_ARGUMENT,
                        "action=run `name` must not be empty".to_string(),
                    ));
                }
                check_permission(
                    host,
                    Action::Task,
                    Resource::Agent(format!(
                        "workflow:{}",
                        name.as_deref().unwrap_or("selected"),
                    )),
                    true,
                )
                .await
                .map_err(tool_error)?;
                let inputs = input
                    .inputs
                    .into_iter()
                    .map(|(key, value)| {
                        let value = match value {
                            Value::String(text) => text,
                            other => other.to_string(),
                        };
                        (key, value)
                    })
                    .collect();
                WorkflowCommand::Run {
                    name,
                    expected_revision: input.expected_revision,
                    inputs,
                    run: input.run,
                }
            }
            other => {
                return Err(error(
                    STATUS_INVALID_ARGUMENT,
                    format!(
                        "unknown workflow action `{other}` (expected list|info|select|run|state)"
                    ),
                ));
            }
        };

        if !self.service.is_started() {
            // Byte-identical to what an unstarted service returned before.
            return Err(error(
                STATUS_INTERNAL,
                "workflow tool requires a session".to_string(),
            ));
        }
        let ctx = request.message.context.ok_or(STATUS_INVALID_ARGUMENT)?;
        let session = crate::rpc::parse_session(&ctx.session)?;
        let call = request.message.call.ok_or(STATUS_INVALID_ARGUMENT)?;
        let call_id = call
            .call_id
            .parse::<ToolCallId>()
            .map_err(|err| error(STATUS_INVALID_ARGUMENT, err.to_string()))?;
        let invocation = WorkflowInvocation {
            caller: None,
            operation: Some(OperationId::from_tool_call(call_id)),
            actor_claim: ctx.fence,
            delivery: WorkflowDelivery::Finished,
        };
        let result = self
            .service
            .execute(
                host,
                session,
                invocation,
                command,
                host.cancellation().clone(),
            )
            .await
            .map_err(|err| {
                let code = match err.http_status_and_v2_code().0 {
                    400 => STATUS_INVALID_ARGUMENT,
                    403 => STATUS_PERMISSION_DENIED,
                    404 => STATUS_NOT_FOUND,
                    409 => STATUS_FAILED_PRECONDITION,
                    503 => STATUS_UNAVAILABLE,
                    _ => STATUS_INTERNAL,
                };
                error(code, format!("{}: {err}", err.code()))
            })?;
        let value = serde_json::to_value(result)
            .map_err(|err| error(STATUS_INTERNAL, format!("serialize workflow result: {err}")))?;
        output(value)
    }
}

fn required_name(name: Option<String>, action: &str) -> Result<String, CallError> {
    let name = name.unwrap_or_default().trim().to_string();
    if name.is_empty() {
        return Err(error(
            STATUS_INVALID_ARGUMENT,
            format!("action={action} requires `name`"),
        ));
    }
    Ok(name)
}
