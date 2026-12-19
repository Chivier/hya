use std::sync::Arc;

use crate::bundle::{AgentRole, Bundle, BundleCatalog, PreparedAgent};
use crate::tool::ToolRegistry;
use hya_domain::domain::AgentName;

use crate::engine::RuntimeRegistry;
use crate::engine::agent_catalog::AgentCatalog;

#[path = "../../../../tests/fixtures/engine_agents.rs"]
pub(super) mod agents;
#[path = "../../../../tests/fixtures/stand_ins.rs"]
mod stand_ins;
pub(crate) use stand_ins::stand_in_registry;

pub(crate) fn runtime(tools: ToolRegistry) -> Arc<RuntimeRegistry> {
    // `hya-main`, `hya-title`, and the multi-agent workers come from their
    // first-party bundles, so the fixture only has to add the ids these unit
    // tests spawn. `resident` starts `reviewer` children through nested tools.
    let bundles = [
        ("resident", vec![AgentName::new("reviewer")]),
        ("reviewer", Vec::new()),
    ]
    .into_iter()
    .map(|(stable_id, can_spawn)| {
        agents::agent_bundle(
            format!("hya/core-unit-tests-{stable_id}"),
            "0.0.0",
            format!("test-only-{stable_id}"),
            PreparedAgent {
                can_spawn,
                ..agents::prepared_agent(stable_id, AgentRole::Main)
            },
        )
    })
    .collect::<Vec<_>>();
    let mut bundles = bundles.into_iter().collect::<Vec<_>>();
    bundles.extend(first_party(&["hya/multi-agent", "hya/core-agents"]));
    let catalog = BundleCatalog::from_prepared(&bundles);
    let Ok(catalog) = catalog else {
        panic!("unit-test catalog must be valid: {catalog:?}");
    };
    let catalog = AgentCatalog::new(Arc::new(catalog));
    let Ok(catalog) = catalog else {
        panic!("unit-test agent catalog must be valid: {catalog:?}");
    };
    Arc::new(RuntimeRegistry::new(tools, Arc::new(catalog)))
}

/// The prepared bundles of first-party packages (`hya/core-agents` gives the
/// `hya-main` roster).
pub(crate) fn first_party(ids: &[&str]) -> Vec<Bundle> {
    ids.iter()
        .flat_map(|id| first_party_catalog(id).bundles().to_vec())
        .collect()
}

/// The prepared catalog of the first-party package `id`.
pub(crate) fn first_party_catalog(id: &str) -> &'static crate::bundle::PreparedCatalog {
    stand_ins::fixture_catalog(id)
}
