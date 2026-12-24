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
/// Output of the layer below the calling tool in its `hya.tool/*` stack.
#[derive(Clone, Debug, PartialEq)]
pub struct NextTool {
    pub provider: String,
    pub output: Value,
}
#[derive(Debug, thiserror::Error)]
pub enum NextToolError {
    #[error("the caller is not executing a mounted tool")]
    NotMounted,
    #[error("mount `{point}` has no layer below `{provider}`")]
    Bottom { point: String, provider: String },
    #[error("mount `{point}` provider `{provider}` exports no such tool")]
    Unhandled { point: String, provider: String },
    #[error("mount `{point}` provider `{provider}` exceeds the agent's effect ceiling")]
    AboveCeiling { point: String, provider: String },
    #[error(transparent)]
    Tool(#[from] ToolError),
}
#[derive(Clone)]
pub struct NestedToolPlane {
    tools: Option<Arc<dyn NestedTools>>,
    next: Option<Arc<dyn NestedTools>>,
}

pub trait NestedTools: Send + Sync {
    fn list(&self) -> Vec<ToolSchema>;
    /// Whether the calling turn can run child agents.
    fn can_run_agent(&self) -> bool {
        false
    }
    fn namespaces(&self) -> Vec<crate::tool::ToolNamespace> {
        Vec::new()
    }
    fn call<'a>(&'a self, name: &'a str, input: Value) -> BoxFuture<'a, Result<Value, ToolError>>;
    /// Mount point of the tool this plane was handed to.
    fn mount_point(&self) -> Option<String> {
        None
    }
    /// Run the layer below `provider`'s own one in the running tool's stack.
    /// `instance` identifies the generation of the provider that is asking.
    fn call_next<'a>(
        &'a self,
        _provider: &'a str,
        _instance: u64,
        _input: Value,
    ) -> BoxFuture<'a, Result<NextTool, NextToolError>> {
        Box::pin(async { Err(NextToolError::NotMounted) })
    }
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
        Self {
            tools: None,
            next: None,
        }
    }
    pub fn new(tools: Arc<dyn NestedTools>) -> Self {
        Self {
            next: Some(Arc::clone(&tools)),
            tools: Some(tools),
        }
    }
    /// A plane for a tool that is itself nested. It can delegate to its own
    /// next layer, but calls no other tool.
    pub fn delegating(tools: Arc<dyn NestedTools>) -> Self {
        Self {
            tools: None,
            next: Some(tools),
        }
    }
    getters! {
        pub fn is_connected -> bool: |s| s.tools.is_some();
        pub fn list -> Vec<ToolSchema>: |s| s.tools.as_ref().map_or_else(Vec::new, |t| t.list());
        pub fn can_run_agent -> bool: |s| s.tools.as_ref().is_some_and(|t| t.can_run_agent());
        pub fn namespaces -> Vec<crate::tool::ToolNamespace>: |s| s.tools.as_ref().map_or_else(Vec::new, |t| t.namespaces());
        pub fn mount_point -> Option<String>: |s| s.next.as_ref().and_then(|t| t.mount_point());
    }
    fn require(&self) -> Result<&Arc<dyn NestedTools>, ToolError> {
        self.tools
            .as_ref()
            .ok_or_else(|| ToolError::Other("nested tool calls are unavailable".into()))
    }
    pub async fn call(&self, name: &str, input: Value) -> Result<Value, ToolError> {
        self.require()?.call(name, input).await
    }
    pub async fn call_next(
        &self,
        provider: &str,
        instance: u64,
        input: Value,
    ) -> Result<NextTool, NextToolError> {
        match &self.next {
            Some(tools) => tools.call_next(provider, instance, input).await,
            None => Err(NextToolError::NotMounted),
        }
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
