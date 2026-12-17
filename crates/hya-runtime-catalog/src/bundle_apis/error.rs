//! Public failure values shared by callers and request dispatchers.
use hya_domain::domain::{
    SessionId,
    bundle::{ApiMethod, ApiScope},
};

#[derive(Debug, thiserror::Error)]
pub enum BundleApiError {
    #[error("session not found: {0}")]
    SessionNotFound(SessionId),
    #[error("bundle `{bundle}` serves no {scope} API endpoint at `{path}`")]
    NotFound {
        bundle: String,
        scope: ApiScope,
        path: String,
    },
    #[error("bundle `{bundle}` endpoint `{path}` does not allow {method} (allowed: {})", allow.iter().map(|m| m.as_str()).collect::<Vec<_>>().join(", "))]
    MethodNotAllowed {
        bundle: String,
        path: String,
        method: ApiMethod,
        allow: Vec<ApiMethod>,
    },
    #[error("bad bundle API request: {0}")]
    BadRequest(String),
    #[error("API endpoint `{api}` of bundle `{bundle}` failed: {detail}")]
    Failed {
        bundle: String,
        api: String,
        detail: String,
    },
    #[error(transparent)]
    Core(Box<dyn std::error::Error + Send + Sync>),
}
