//! Agent, tool and hook catalogs, scope binding, and atomic publication.
//! The engine supplies session lookup and runs turns against these immutable bindings.
use hya_bundle_catalog::bundle;
use hya_model::provider;
use hya_tool_runtime::tool;

pub mod agent_catalog;
mod builtin_agents;
pub mod bundle_apis;
pub mod catalog_scope;
pub mod chat_params;
pub mod hooks;
pub mod hya_bus;
pub mod mount_table;
pub mod permission_mode;
pub mod runtime_registry;
mod source;
mod tool_hooks;

pub use agent_catalog::{AgentCatalog, AgentDefinition, AgentOrigin};
pub use builtin_agents::{BARE_AGENT_ID, MAIN_AGENT_ID};
pub use runtime_registry::{
    AgentModelConfiguration, AgentResourcePolicy, BundleCommandTemplate, CatalogPublisher,
    IsolatedSource, RuntimeCandidate, RuntimeEffectiveManifest, RuntimeInput, RuntimeRefreshError,
    RuntimeRegistry, RuntimeSnapshot, RuntimeSource, RuntimeSourceExport, RuntimeSourceId,
    RuntimeSourceKind, RuntimeSourceManifest, ScopeOverlay, SourceSchema, ToolOffer, TurnBinding,
};
pub use source::{PushService, RuntimeSourceOwner};

#[cfg(test)]
#[path = "../../../tests/fixtures/tool_schema.rs"]
mod fixtures;
#[cfg(test)]
mod test_support;
