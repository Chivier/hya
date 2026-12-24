use std::sync::Arc;

use futures::future::BoxFuture;
use hya_domain::domain::{ToolSchema, tool_error::ToolError};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NestedAgentRunRequest {
    pub agent: String,
    pub prompt: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NestedAgentRunOutcome {
    pub handle: String,
    pub session: String,
    pub status: String,
    pub report: String,
}
#[derive(Clone)]
pub struct NestedToolPlane {
    tools: Option<Arc<dyn NestedTools>>,
}

pub trait NestedTools: Send + Sync {
    fn list(&self) -> Vec<ToolSchema>;
    /// Whether child-agent execution is available in this caller's view.
    ///
    /// This is deliberately a capability query on the live nested plane. The
    /// Code Mode tool itself is registered once for the runtime, while the
    /// effective agent view is selected per turn.
    fn can_run_agent(&self) -> bool {
        false
    }
    fn namespaces(&self) -> Vec<crate::tool::ToolNamespace> {
        Vec::new()
    }
    fn call<'a>(&'a self, name: &'a str, input: Value) -> BoxFuture<'a, Result<Value, ToolError>>;
    fn workspace_state<'a>(&'a self) -> BoxFuture<'a, Result<Option<String>, ToolError>>;
    fn run_agent<'a>(
        &'a self,
        _: NestedAgentRunRequest,
    ) -> BoxFuture<'a, Result<NestedAgentRunOutcome, ToolError>> {
        Box::pin(async {
            Err(ToolError::Other(
                "child agent execution is unavailable".into(),
            ))
        })
    }
}

impl NestedToolPlane {
    pub fn disconnected() -> Self {
        Self { tools: None }
    }
    pub fn new(tools: Arc<dyn NestedTools>) -> Self {
        Self { tools: Some(tools) }
    }
    getters! {
        pub fn is_connected -> bool: |s| s.tools.is_some();
        pub fn list -> Vec<ToolSchema>: |s| s.tools.as_ref().map_or_else(Vec::new, |t| t.list());
        pub fn can_run_agent -> bool: |s| s.tools.as_ref().is_some_and(|t| t.can_run_agent());
        pub fn namespaces -> Vec<crate::tool::ToolNamespace>: |s| s.tools.as_ref().map_or_else(Vec::new, |t| t.namespaces());
    }
    fn require(&self) -> Result<&Arc<dyn NestedTools>, ToolError> {
        self.tools
            .as_ref()
            .ok_or_else(|| ToolError::Other("nested tool calls are unavailable".into()))
    }
    pub async fn call(&self, name: &str, input: Value) -> Result<Value, ToolError> {
        self.require()?.call(name, input).await
    }
    pub async fn workspace_state(&self) -> Result<Option<String>, ToolError> {
        match &self.tools {
            Some(t) => t.workspace_state().await,
            None => Ok(None),
        }
    }
    pub async fn run_agent(
        &self,
        req: NestedAgentRunRequest,
    ) -> Result<NestedAgentRunOutcome, ToolError> {
        self.require()?.run_agent(req).await
    }
}
