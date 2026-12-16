use std::sync::Arc;

use crate::bundle::{AgentRole, Bundle, BundleCatalog};
use crate::tool::ToolRegistry;

use crate::engine::RuntimeRegistry;
use crate::engine::agent_catalog::AgentCatalog;

#[path = "../../../../tests/fixtures/stand_ins.rs"]
mod stand_ins;
pub(crate) use stand_ins::{stand_in_registry, standard_with_stand_ins};

pub(crate) fn runtime(tools: ToolRegistry) -> Arc<RuntimeRegistry> {
    // `hya-main`, `hya-title`, and the multi-agent workers come from their
    // first-party bundles, so the fixture only has to add the ids these unit
    // tests spawn.
    let bundles = ["resident", "reviewer"]
        .into_iter()
        .map(|stable_id| {
            crate::fixtures::agent_bundle(
                format!("hya/core-unit-tests-{stable_id}"),
                "0.0.0",
                format!("test-only-{stable_id}"),
                crate::fixtures::prepared_agent(stable_id, AgentRole::Main),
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

/// Tool ids every first-party manifest declares, as `hya-backend` hands them to
/// [`RuntimeRegistry::set_known_bundle_tools`].
pub(crate) fn first_party_declared_tools() -> std::collections::BTreeSet<String> {
    [
        "hya/hashline",
        "hya/coding-extras",
        "hya/multi-agent",
        "hya/agent-channels",
        "hya/network",
        "hya/plan",
        "hya/workflow",
    ]
    .iter()
    .flat_map(|id| first_party_catalog(id).bundles())
    .flat_map(Bundle::tools)
    .map(|tool| tool.local_id.clone())
    .collect()
}
