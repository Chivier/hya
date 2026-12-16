use std::{error::Error as StdError, sync::Arc};

use crate::{provider::ProviderError, store::StoreError, tool::ToolError};
use hya_domain::domain::SessionId;
use thiserror::Error;

type DynErr = Arc<dyn StdError + Send + Sync>;

#[derive(Clone, Error, Debug)]
pub enum CoreError {
    #[error(transparent)]
    Bundle(DynErr),
    #[error(transparent)]
    Provider(Arc<ProviderError>),
    #[error(transparent)]
    Tool(Arc<ToolError>),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    RuntimeRefresh(DynErr),
    #[error("cancelled")]
    Cancelled,
    #[error("AGENT_DEFINITION_MISSING: `{agent_id}`")]
    AgentDefinitionMissing { agent_id: String },
    #[error("invalid: {0}")]
    Invalid(String),
    #[error("{0}")]
    ProjectUntrusted(String),
    #[error("bundle `{bundle_id}`: {source}")]
    BundleRuntime {
        bundle_id: String,
        source: Box<CoreError>,
    },
    #[error("bundle refresh failed: {}", .0.iter().map(|(i, e)| format!("{i}: {e}")).collect::<Vec<_>>().join("; "))]
    BundleRefresh(Vec<(String, String)>),
    #[error("TURN_ALREADY_ACTIVE: session `{session}` already has an active turn")]
    TurnAlreadyActive { session: SessionId },
}

impl CoreError {
    pub fn bundle(e: impl StdError + Send + Sync + 'static) -> Self {
        Self::Bundle(Arc::new(e))
    }
    pub fn runtime_refresh(e: impl StdError + Send + Sync + 'static) -> Self {
        Self::RuntimeRefresh(Arc::new(e))
    }
}

macro_rules! from_arc {
    ($($t:ty => $v:ident),+ $(,)?) => {
        $(impl From<$t> for CoreError {
            fn from(e: $t) -> Self { Self::$v(Arc::new(e)) }
        })+
    };
}
from_arc!(ProviderError => Provider, ToolError => Tool);
