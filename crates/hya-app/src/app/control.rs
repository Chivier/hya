//! Control interfaces shared by the runtime and its callers. HTTP response
//! formatting and gRPC status conversion stay in the server adapters.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use futures::future::BoxFuture;
use hya_api::error::Code;
use hya_api::v2::{self as pb, RulePermission};
use hya_domain::domain::{MessageId, ProjectId, SessionId};
use serde_json::{Value, json};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::broadcast;

use crate::plugin::mcp::{McpServerConfig, McpStatus};
use crate::tool::{Action, ProjectTrust, ProjectTrustStatus};

pub fn lock_unpoison<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Application failure with a stable v2 error code.
#[derive(Debug)]
pub struct ApiError {
    pub(crate) code: Code,
    pub message: String,
}

impl ApiError {
    pub fn new(code: Code, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
    pub fn invalid_argument(m: impl Into<String>) -> Self {
        Self::new(Code::InvalidArgument, m)
    }
    pub fn failed_precondition(m: impl Into<String>) -> Self {
        Self::new(Code::FailedPrecondition, m)
    }
    pub fn code(&self) -> Code {
        self.code
    }
    pub fn into_parts(self) -> (Code, String) {
        (self.code, self.message)
    }
    pub fn session_not_found(s: &str) -> Self {
        Self::new(Code::SessionNotFound, format!("session not found: {s}"))
    }
    pub fn session_busy() -> Self {
        Self::new(Code::SessionBusy, "session busy")
    }
    pub fn unavailable(m: impl Into<String>) -> Self {
        Self::new(Code::Unavailable, m)
    }
    pub(crate) fn not_found(m: impl Into<String>) -> Self {
        Self::new(Code::NotFound, m)
    }
    pub fn internal(m: impl Into<String>) -> Self {
        Self::new(Code::Internal, m)
    }
}

pub fn parse_session(id: &str) -> Result<SessionId, ApiError> {
    id.parse()
        .map_err(|_| ApiError::invalid_argument(format!("invalid session id: {id}")))
}
pub fn parse_project(id: &str) -> Result<ProjectId, ApiError> {
    id.parse()
        .map_err(|_| ApiError::invalid_argument(format!("invalid project id: {id}")))
}
pub fn parse_msg(id: &str) -> Result<MessageId, ApiError> {
    id.parse()
        .map_err(|_| ApiError::invalid_argument(format!("invalid message id: {id}")))
}

/// Optional host updater. A running operation owns only its progress sender.
#[async_trait::async_trait]
pub trait UpdateControl: Send + Sync {
    async fn check(
        &self,
        request: pb::CheckUpdateRequest,
    ) -> Result<pb::CheckUpdateResponse, ApiError>;
    fn apply(
        &self,
        request: pb::ApplyUpdateRequest,
        progress: broadcast::Sender<pb::UpdateProgress>,
    ) -> Result<pb::ApplyUpdateResponse, ApiError>;
    fn rollback(
        &self,
        request: pb::RollbackUpdateRequest,
        progress: broadcast::Sender<pb::UpdateProgress>,
    ) -> Result<pb::RollbackUpdateResponse, ApiError>;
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

pub type McpMap = BTreeMap<String, McpServerConfig>;

pub trait McpControl: Send + Sync {
    fn status(&self) -> BoxFuture<'_, BTreeMap<String, McpStatus>>;
    fn upsert(&self, name: String, config: McpServerConfig) -> BoxFuture<'_, Result<(), String>>;
    fn set_enabled(&self, name: String, enabled: bool) -> BoxFuture<'_, Result<bool, String>>;
    fn resources(&self) -> BoxFuture<'_, BTreeMap<String, Value>>;
    fn tools(&self) -> BoxFuture<'_, BTreeMap<String, Vec<String>>> {
        Box::pin(async { BTreeMap::new() })
    }
}

pub struct EmptyMcpControl;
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

// Map domain errors before the HTTP and gRPC adapters serialize them.
// Return early for a nested error or a message that differs from Display.
macro_rules! err_from {
    ($ty:ty as $E:ident => { $($arms:tt)* }) => {
        impl From<$ty> for $crate::app::control::ApiError {
            fn from(err: $ty) -> Self {
                use $ty as $E;
                let code = match err { $($arms)* };
                Self::new(code, err.to_string())
            }
        }
    };
}
pub(crate) use err_from;

err_from!(crate::core_kernel::CoreError as E => {
    E::Store(e) => return e.into(),
    E::TurnAlreadyActive { .. } => Code::SessionBusy,
    E::Invalid(_) => Code::InvalidArgument,
    E::ProjectUntrusted(_) => Code::ProjectUntrusted,
    E::Cancelled => Code::Unavailable,
    E::Tool(ref e) if matches!(&**e, crate::tool::ToolError::Overloaded(_)) => Code::Overloaded,
    _ => Code::Internal,
});
err_from!(crate::store::StoreError as E => {
    E::ProjectNameEmpty | E::ProjectRootsEmpty | E::ProjectRootNotAbsolute { .. } | E::ProjectRootInvalid { .. } => Code::InvalidArgument,
    E::ProjectNotFound { .. } => Code::NotFound,
    E::ProjectInUse { .. } => Code::FailedPrecondition,
    _ => Code::Internal,
});
err_from!(crate::engine::BundleApiError as E => {
    E::SessionNotFound(_) => Code::SessionNotFound,
    E::NotFound { .. } => Code::BundleApiNotFound,
    E::MethodNotAllowed { .. } => Code::BundleApiMethodNotAllowed,
    E::BadRequest(_) => Code::BundleApiBadRequest,
    E::Failed { .. } => Code::BundleApiFailed,
    E::Core(_) => Code::Internal,
});

impl From<hya_api::cursor::InvalidCursor> for ApiError {
    fn from(_: hya_api::cursor::InvalidCursor) -> Self {
        Self::invalid_argument("invalid pagination cursor")
    }
}

#[derive(Clone)]
pub struct CatalogUpdates {
    notices: broadcast::Sender<Value>,
    epoch: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

impl Default for CatalogUpdates {
    fn default() -> Self {
        Self {
            notices: broadcast::channel(64).0,
            epoch: Default::default(),
        }
    }
}

impl CatalogUpdates {
    pub fn epoch(&self) -> u64 {
        self.epoch.load(std::sync::atomic::Ordering::Acquire)
    }
    pub fn invalidate(&self) {
        self.epoch.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    }
    pub fn subscribe(&self) -> broadcast::Receiver<Value> {
        self.notices.subscribe()
    }
    pub fn publish(&self, project: Option<ProjectId>, generation: u64, bundles_changed: bool) {
        self.invalidate();
        let sender = &self.notices;
        let mut props =
            project.map_or_else(|| json!({}), |p| json!({ "projectId": p.to_string() }));
        if let Some(obj) = props.as_object_mut() {
            obj.insert("generation".into(), json!(generation));
            obj.insert("bundlesChanged".into(), json!(bundles_changed));
        }
        let ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis());
        let _ = sender.send(
        json!({ "id": format!("catalog-{ms}"), "type": "catalog.updated", "properties": props }),
    );
    }
}
