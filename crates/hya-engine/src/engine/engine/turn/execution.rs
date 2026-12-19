//! Engine-owned tool execution identity, resource arbitration and detached
//! result handoff. Nothing here captures a borrowing caller future: a worker
//! owns the step context and survives when the observing turn moves on.
use super::super::executions::{ExecutionStatus, ExecutionSupervisor};
use hya_domain::domain::{SessionId, ToolSchema};
use serde_json::Value;
use std::ops::Deref;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

use super::invocation::TurnContext;
use crate::core_kernel::output_cap::ModelResults;
use crate::tool::handle::{ArtifactId, ArtifactStore};
use crate::tool::{ToolError, preview::Preview};

/// Owned snapshot of the model preview used by a batch worker.
#[derive(Clone)]
pub(super) struct OwnedPreview {
    pub(super) preview: Preview,
    pub(super) recent: Vec<ArtifactId>,
}

impl OwnedPreview {
    fn from_model(m: &ModelResults) -> Self {
        Self {
            preview: m.preview.clone(),
            recent: m.recent.clone(),
        }
    }
}

/// Owned equivalent of the borrowing `GateCtx` used to start a tool batch.
#[derive(Clone)]
pub(super) struct StepCtx {
    pub(super) tc: Arc<TurnContext>,
    pub(super) parent_session: Option<SessionId>,
    pub(super) offered: Arc<[ToolSchema]>,
    pub(super) own_call: bool,
    pub(super) preview: Option<OwnedPreview>,
    /// Input generation token for observation/dispatch only. Never used to
    /// cancel an execution that has already been dispatched.
    pub(super) preempt: Option<CancellationToken>,
}

impl StepCtx {
    pub(super) fn new(
        tc: Arc<TurnContext>,
        parent_session: Option<SessionId>,
        offered: &[ToolSchema],
        own_call: bool,
        preview: Option<&ModelResults>,
    ) -> Self {
        let preempt = tc.steering.as_ref().map(|s| s.preempt());
        Self {
            tc,
            parent_session,
            offered: Arc::from(offered),
            own_call,
            preview: preview.map(OwnedPreview::from_model),
            preempt,
        }
    }
}

impl Deref for StepCtx {
    type Target = TurnContext;
    fn deref(&self) -> &TurnContext {
        &self.tc
    }
}

/// Readable result committed to the artifact store before completion is
/// announced. A missing artifact is explicit, never a fabricated link.
pub(super) struct ArtifactDelivery {
    pub(super) status: ExecutionStatus,
    pub(super) media_type: String,
    pub(super) bytes: u64,
    pub(super) handle: Option<String>,
    pub(super) unavailable: Option<String>,
    pub(super) error_summary: Option<String>,
}

impl ArtifactDelivery {
    pub(super) fn notice(&self, id: &str, tool: &str, duration_ms: u64) -> String {
        let mut line = format!(
            "execution {id} {tool}: {} in {duration_ms}ms; {}, {} bytes",
            self.status.as_str(),
            self.media_type,
            self.bytes
        );
        match &self.handle {
            Some(h) => {
                line.push_str("; ");
                line.push_str(h);
            }
            None => {
                line.push_str("; artifact_unavailable: ");
                line.push_str(self.unavailable.as_deref().unwrap_or("unknown"));
            }
        }
        if let Some(e) = &self.error_summary {
            line.push_str("; error: ");
            line.push_str(e);
        }
        line
    }
}

fn media_and_body(result: &Result<Value, ToolError>) -> (String, Vec<u8>) {
    match result {
        Ok(Value::String(s)) => ("text/plain".into(), s.as_bytes().to_vec()),
        Ok(other) => (
            "application/json".into(),
            serde_json::to_vec_pretty(other).unwrap_or_else(|_| other.to_string().into_bytes()),
        ),
        Err(e) => ("text/plain".into(), e.to_string().into_bytes()),
    }
}

fn short_error(e: &ToolError) -> String {
    let text = e.to_string().replace(char::is_whitespace, " ");
    let text = text.trim();
    if text.chars().count() <= 200 {
        text.to_owned()
    } else {
        format!("{}…", text.chars().take(199).collect::<String>())
    }
}

pub(super) fn execution_status(result: &Result<Value, ToolError>) -> ExecutionStatus {
    match result {
        Ok(_) => ExecutionStatus::Succeeded,
        Err(ToolError::Cancelled) => ExecutionStatus::Cancelled,
        Err(_) => ExecutionStatus::Failed,
    }
}

/// Store the filtered result body (structured values stay JSON, strings keep
/// their bytes) before any display truncation, and report failures explicitly.
pub(super) async fn store_artifact(
    store: ArtifactStore,
    tool: String,
    result: &Result<Value, ToolError>,
) -> ArtifactDelivery {
    let status = execution_status(result);
    let (media_type, bytes) = media_and_body(result);
    let error_summary = match result {
        Ok(_) => None,
        Err(ToolError::Cancelled) => None,
        Err(e) => Some(short_error(e)),
    };
    let size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    let mime = media_type.clone();
    let stored =
        tokio::task::spawn_blocking(move || store.store(tool.as_str(), &mime, &bytes)).await;
    let (handle, unavailable) = match stored {
        Ok(Ok(meta)) => (Some(meta.handle()), None),
        Ok(Err(e)) => (None, Some(e.to_string())),
        Err(e) => (None, Some(format!("artifact task failed: {e}"))),
    };
    ArtifactDelivery {
        status,
        media_type,
        bytes: size,
        handle,
        unavailable,
        error_summary,
    }
}

impl super::super::SessionEngine {
    pub(super) fn executions(&self) -> &Arc<ExecutionSupervisor> {
        &self.executions
    }
}
