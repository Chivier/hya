//! `report`, `archive`, and `wait` over the supervisor (ADR-0015).

use std::sync::Arc;

use crate::runtime_types::HostError;
use crate::tool_context::obj_schema;
use crate::tool_context::{Notices, Tool, ToolCtx, ToolResultPolicy};
use async_trait::async_trait;
use hya_bus::ToolError;
use hya_bus::ToolSchema;
use serde_json::{Value, json};

use crate::model::ReportOutcome;
use crate::supervisor::Supervisor;
use crate::wait::{WaitSpec, wait_tool_schema};

fn tool_error(error: HostError) -> ToolError {
    match error {
        HostError::InvalidInput(message) | HostError::NotFound(message) => {
            ToolError::Input(message)
        }
        HostError::Cancelled => ToolError::Cancelled,
        other => ToolError::Other(other.to_string()),
    }
}

fn session(ctx: &ToolCtx<'_>, tool: &str) -> Result<hya_bus::SessionId, ToolError> {
    ctx.session
        .ok_or_else(|| ToolError::Other(format!("{tool} requires a session")))
}

/// `report`: submit the member's terminal report; ends the turn.
pub struct ReportTool {
    supervisor: Arc<Supervisor>,
}

impl ReportTool {
    /// The tool over `supervisor`.
    #[must_use]
    pub fn new(supervisor: Arc<Supervisor>) -> Self {
        Self { supervisor }
    }
}

#[async_trait]
impl Tool for ReportTool {
    fn name(&self) -> &str {
        "report"
    }

    fn schema(&self) -> ToolSchema {
        obj_schema(
            "report",
            "Submit your terminal report; it takes effect when this turn ends. The engine checks you have no unread mail and no live children (answer or archive them first). Submission ends your turn right after this tool round (no further model call). The engine then rechecks the gate, writes your state handoff, delivers the report to your parent, and archives you. If new mail, a live subagent, or a changed episode prevents archive, you receive a harness notice and must report again after handling it. Call it once per turn. Ending your turn with a final answer and no `report` submits that answer the same way with outcome `done`. Mail from your parent can wake you after archive for a new episode with that handoff context.",
            json!({
                "result": {
                    "type": "string",
                    "description": "The result summary your parent receives"
                },
                "outcome": {
                    "type": "string",
                    "enum": ["done", "failed"],
                    "description": "Whether the task succeeded (default done)"
                }
            }),
            &["result"],
        )
    }

    fn ends_turn(&self) -> bool {
        true
    }

    async fn execute(&self, ctx: &ToolCtx<'_>, input: Value) -> Result<Value, ToolError> {
        let result = input
            .get("result")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .filter(|text| !text.trim().is_empty())
            .ok_or_else(|| ToolError::Input("report requires a non-empty result".to_owned()))?;
        let outcome = match input.get("outcome").and_then(Value::as_str) {
            Some("failed") => ReportOutcome::Failed,
            _ => ReportOutcome::Done,
        };
        self.supervisor
            .submit_report(session(ctx, "report")?, outcome, result)
            .await
            .map_err(tool_error)?;
        Ok(json!({
            "title": "Report submitted",
            "output": "Report submitted; it takes effect when this turn ends. If new mail or a live subagent prevents it, you will receive a harness notice and must report again. After archive, mail from your parent can wake you for a new episode with your state handoff.",
        }))
    }
}

/// `archive`: stop and archive one of the caller's subagents.
pub struct ArchiveTool {
    supervisor: Arc<Supervisor>,
}

impl ArchiveTool {
    /// The tool over `supervisor`.
    #[must_use]
    pub fn new(supervisor: Arc<Supervisor>) -> Self {
        Self { supervisor }
    }
}

#[async_trait]
impl Tool for ArchiveTool {
    fn name(&self) -> &str {
        "archive"
    }

    fn schema(&self) -> ToolSchema {
        obj_schema(
            "archive",
            "Stop one of your subagents and archive it: its in-flight turn is cancelled, a state handoff is written, and it leaves your live roster (its own subagents are archived first). Use it for a subagent that is stuck, no longer needed, or blocking your own report. An archived subagent stays readable (session log, channel history) and is NOT gone: sending mail to its handle wakes it again with the same handle and session. The team lead (`main`) can never be archived.",
            json!({
                "target": {
                    "type": "string",
                    "description": "The subagent to archive: its handle as returned by `task` (e.g. `main/hya-task-exusiai`, or just the leaf `hya-task-exusiai` for your own subagent) or its session id (`hysec_...`)."
                },
                "reason": {
                    "type": "string",
                    "description": "Short reason, recorded on its member row (optional)."
                }
            }),
            &["target"],
        )
    }

    async fn execute(&self, ctx: &ToolCtx<'_>, input: Value) -> Result<Value, ToolError> {
        let target = input
            .get("target")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .ok_or_else(|| {
                ToolError::Input(
                    "archive requires `target`: the subagent's handle (e.g. `main/hya-task-exusiai`) or session id from the `task` result".to_owned(),
                )
            })?;
        let reason = input
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let receipt = self
            .supervisor
            .archive_member(session(ctx, "archive")?, target, reason)
            .await
            .map_err(tool_error)?;
        let mut output = format!(
            "Archived `{}` (session {}).",
            receipt.handle, receipt.session
        );
        if receipt.cancelled_turn {
            output.push_str(" Its in-flight turn was cancelled.");
        }
        if !receipt.descendants.is_empty() {
            output.push_str(&format!(
                " Its subagents were archived first: {}.",
                receipt.descendants.join(", ")
            ));
        }
        output.push_str(&format!(
            " Send mail to `{}` to wake it again with its handoff.",
            receipt.handle
        ));
        Ok(json!({
            "title": format!("Archived {}", receipt.handle),
            "output": output,
            "metadata": receipt,
        }))
    }
}

/// `wait`: block until subagents finish, or (with `hya/agent-channels`)
/// until mail arrives. The returned mail is acknowledged with the result.
pub struct WaitTool {
    supervisor: Arc<Supervisor>,
}

impl WaitTool {
    /// The tool over `supervisor`.
    #[must_use]
    pub fn new(supervisor: Arc<Supervisor>) -> Self {
        Self { supervisor }
    }
}

#[async_trait]
impl Tool for WaitTool {
    fn name(&self) -> &str {
        "wait"
    }

    fn schema(&self) -> ToolSchema {
        wait_tool_schema(self.supervisor.channels())
    }

    fn result_policy(&self) -> ToolResultPolicy {
        ToolResultPolicy::SelfBudgeted
    }

    /// The result shows the mail it acknowledges; a page that leaves mail
    /// for the next `wait` keeps the round's other results from showing it.
    fn notices(&self, output: &Value) -> Notices {
        if output["metadata"]["more_mail"] == true {
            Notices::NotInRound
        } else {
            Notices::NotInResult
        }
    }

    async fn execute(&self, ctx: &ToolCtx<'_>, input: Value) -> Result<Value, ToolError> {
        let mut spec = WaitSpec::parse(&input, self.supervisor.channels())?;
        spec.timeout = crate::tool_context::cap_wait_timeout(ctx.host, spec.timeout)?;
        let caller = session(ctx, "wait")?;
        let (outcome, ack) = tokio::select! {
            biased;
            () = ctx.cancel.cancelled() => return Err(ToolError::Cancelled),
            result = self.supervisor.wait_for_members(caller, spec) => result.map_err(tool_error)?,
        };
        if let Some(ack) = ack {
            self.supervisor.stage_wait_ack(caller, ctx.call, ack);
        }
        Ok(outcome.to_tool_result())
    }
}
