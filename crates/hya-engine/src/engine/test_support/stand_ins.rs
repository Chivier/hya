//! Inert stand-ins for first-party bundle tools. A test that needs a tool by
//! name, with the permission, aliases, view flags, and prompt line its bundle
//! declares, registers one of these instead of loading the bundle's library.
//! Shared by the unit tests (`crate::engine::test_support`) and `tests/it/support`.

#![allow(clippy::expect_used, clippy::panic)]

#[path = "../../../../../tests/fixtures/catalogs.rs"]
mod fixture_catalogs;

use std::sync::Arc;

use futures::future::BoxFuture;
use hya_domain::domain::{ToolName, ToolSchema};
use hya_tools::tool::{
    AliasVisibility, Tool, ToolCtx, ToolError, ToolPermission, ToolRegistry, ToolViewFlags,
};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize)]
struct Descriptor {
    name: String,
    description: String,
    permission: ToolPermission,
    #[serde(default)]
    aliases: Vec<Alias>,
    #[serde(default)]
    view: ToolViewFlags,
    #[serde(default)]
    prompt_hint: Option<String>,
    #[serde(default)]
    parameters: Option<Value>,
}

#[derive(Deserialize)]
struct Alias {
    name: String,
    visibility: AliasVisibility,
}

/// The first-party tools whose implementation ends the turn (a behaviour,
/// not a descriptor field).
const TURN_ENDING_TOOLS: [&str; 1] = ["report"];

/// A tool that answers every call with `{"stand_in": <name>}`.
struct StandIn(ToolSchema);

impl Tool for StandIn {
    fn name(&self) -> &str {
        self.0.name.as_str()
    }

    fn schema(&self) -> ToolSchema {
        self.0.clone()
    }

    fn ends_turn(&self) -> bool {
        TURN_ENDING_TOOLS.contains(&self.name())
    }

    fn execute<'a>(
        &'a self,
        _ctx: &'a ToolCtx,
        _input: Value,
    ) -> BoxFuture<'a, Result<Value, ToolError>> {
        Box::pin(async move { Ok(json!({ "stand_in": self.0.name.as_str() })) })
    }
}

/// The standard registry plus a stand-in for every tool the first-party
/// bundles `ids` declare that it does not already hold.
pub fn standard_with_stand_ins(ids: &[&'static str]) -> ToolRegistry {
    let registry = hya_engine::core_kernel::kernel::tools::standard_registry();
    for id in ids.iter().filter(|id| fixture_catalogs::IDS.contains(id)) {
        let catalog = fixture_catalogs::catalog(id);
        for resource in catalog.bundles().iter().flat_map(|bundle| bundle.tools()) {
            let descriptor: Descriptor = serde_json::from_str(&resource.content)
                .unwrap_or_else(|error| panic!("{id} tool {}: {error}", resource.local_id));
            if registry.resolve(&descriptor.name).is_some() {
                continue;
            }
            let schema = ToolSchema {
                name: ToolName::new(descriptor.name.clone()),
                description: descriptor.description,
                input_schema: descriptor
                    .parameters
                    .unwrap_or_else(|| json!({ "type": "object" })),
                output_schema: None,
            };
            registry.register_builtin(
                Arc::new(StandIn(schema)),
                descriptor.permission,
                descriptor
                    .aliases
                    .iter()
                    .map(|alias| (alias.name.as_str(), alias.visibility)),
                id,
                descriptor.prompt_hint.as_deref(),
            );
            registry.set_view_flags(&descriptor.name, descriptor.view);
        }
    }
    registry
}

/// [`standard_with_stand_ins`] over every first-party bundle.
pub fn stand_in_registry() -> ToolRegistry {
    standard_with_stand_ins(fixture_catalogs::IDS)
}

pub fn fixture_catalog(id: &str) -> &'static hya_store::bundle::PreparedCatalog {
    fixture_catalogs::catalog(id)
}
