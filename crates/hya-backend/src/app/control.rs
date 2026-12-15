//! Control interfaces shared by the runtime and its callers. HTTP response
//! formatting and gRPC status conversion stay in the server adapters.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use futures::future::BoxFuture;
use hya_api::error::Code;
use hya_api::v2::RulePermission;
use serde_json::Value;

use crate::plugin::mcp::{McpServerConfig, McpStatus};
use crate::tool::{Action, ProjectTrust, ProjectTrustStatus};

/// Shared HTTP and gRPC error using the stable v2 code table.
#[derive(Debug)]
pub struct ApiError {
    pub(crate) code: Code,
    pub(crate) message: String,
}

impl ApiError {
    pub fn new(code: Code, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
    pub(crate) fn invalid_argument(m: impl Into<String>) -> Self {
        Self::new(Code::InvalidArgument, m)
    }
    pub(crate) fn failed_precondition(m: impl Into<String>) -> Self {
        Self::new(Code::FailedPrecondition, m)
    }
    pub(crate) fn message(&self) -> &str {
        &self.message
    }
    pub(crate) fn session_not_found(s: &str) -> Self {
        Self::new(Code::SessionNotFound, format!("session not found: {s}"))
    }
    pub(crate) fn session_busy() -> Self {
        Self::new(Code::SessionBusy, "session busy")
    }
    pub(crate) fn unavailable(m: impl Into<String>) -> Self {
        Self::new(Code::Unavailable, m)
    }
    pub(crate) fn not_found(m: impl Into<String>) -> Self {
        Self::new(Code::NotFound, m)
    }
    pub(crate) fn internal(m: impl Into<String>) -> Self {
        Self::new(Code::Internal, m)
    }
}

pub struct ProjectTrustView {
    pub canonical_path: PathBuf,
    pub trust: ProjectTrustStatus,
    pub detected_artifacts: Vec<String>,
}

pub struct StoredRuleView {
    pub id: String,
    pub project_path: Option<PathBuf>,
    pub permission: RulePermission,
    pub rule: String,
}

pub trait McpControl: Send + Sync {
    fn status(&self) -> BoxFuture<'_, BTreeMap<String, McpStatus>>;
    fn upsert(&self, name: String, config: McpServerConfig) -> BoxFuture<'_, Result<(), String>>;
    fn set_enabled(&self, name: String, enabled: bool) -> BoxFuture<'_, Result<bool, String>>;
    fn resources(&self) -> BoxFuture<'_, BTreeMap<String, Value>>;
    fn tools(&self) -> BoxFuture<'_, BTreeMap<String, Vec<String>>> {
        Box::pin(async { BTreeMap::new() })
    }
}

pub(crate) struct EmptyMcpControl;
impl McpControl for EmptyMcpControl {
    fn status(&self) -> BoxFuture<'_, BTreeMap<String, McpStatus>> {
        Box::pin(async { BTreeMap::new() })
    }
    fn upsert(&self, _: String, _: McpServerConfig) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async { Err("MCP reconciliation is unavailable".into()) })
    }
    fn set_enabled(&self, _: String, _: bool) -> BoxFuture<'_, Result<bool, String>> {
        Box::pin(async { Ok(false) })
    }
    fn resources(&self) -> BoxFuture<'_, BTreeMap<String, Value>> {
        Box::pin(async { BTreeMap::new() })
    }
}

pub trait PermissionsControl: Send + Sync {
    fn get_project_trust(&self, path: &Path) -> Result<ProjectTrustView, String>;
    fn set_project_trust<'a>(
        &'a self,
        path: &'a Path,
        trust: ProjectTrust,
    ) -> BoxFuture<'a, Result<PathBuf, String>>;
    fn list_rules(&self) -> Result<Vec<StoredRuleView>, String>;
    fn add_grant<'a>(
        &'a self,
        project_root: Option<&'a Path>,
        action: Action,
        pattern: &'a str,
    ) -> BoxFuture<'a, Result<(), String>>;
    fn add_remembered_grant<'a>(
        &'a self,
        project_root: Option<&'a Path>,
        action: Action,
        rule: &'a str,
        pattern: &'a str,
    ) -> BoxFuture<'a, Result<(), String>>;
    fn delete_rule<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<bool, String>>;
}
