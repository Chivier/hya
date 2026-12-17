//! Values and failures shared by model preference clients and the persistent controller.
use hya_api::error::Code;
use hya_domain::domain::ModelRef;
use hya_session::store::StoreError;
use thiserror::Error;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AgentModelIdentity {
    pub provider_id: String,
    pub model_id: String,
}

impl AgentModelIdentity {
    #[must_use]
    pub fn new(p: impl Into<String>, m: impl Into<String>) -> Self {
        Self {
            provider_id: p.into(),
            model_id: m.into(),
        }
    }

    pub(crate) fn model_ref(&self) -> ModelRef {
        ModelRef::new(format!("{}/{}", self.provider_id, self.model_id))
    }
}

#[derive(Debug, Error)]
pub enum AgentModelControlError {
    #[error("unknown Agent `{agent_id}`")]
    UnknownAgent { agent_id: String },
    #[error("Agent `{agent_id}` has an explicit model policy")]
    ConfiguredAgent { agent_id: String },
    #[error("model `{provider_id}/{model_id}` is unavailable in the provider catalog")]
    ModelUnavailable {
        provider_id: String,
        model_id: String,
    },
    #[error("invalid model effort preference: {0}")]
    InvalidRequest(String),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("Agent model preference task failed: {0}")]
    Task(#[from] tokio::task::JoinError),
    #[error("Agent model configuration failed: {0}")]
    Configuration(#[source] anyhow::Error),
}

super::control::err_from!(AgentModelControlError as E => {
    E::InvalidRequest(m) => return Self::invalid_argument(m),
    E::Store(s) => return Self::internal(format!("Agent model preference store failed: {s}")),
    E::UnknownAgent { .. } => Code::NotFound,
    E::ConfiguredAgent { .. } => Code::Conflict,
    E::ModelUnavailable { .. } => Code::Unavailable,
    E::Configuration(_) | E::Task(_) => Code::Internal,
});
