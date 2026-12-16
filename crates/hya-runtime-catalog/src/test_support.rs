use crate::bundle::Bundle;
#[allow(dead_code)]
#[path = "../../../tests/fixtures/stand_ins.rs"]
mod stand_ins;
pub(crate) use stand_ins::standard_with_stand_ins;

/// Tool ids every first-party manifest declares, as `hya-backend` hands them to
/// `RuntimeRegistry::set_known_bundle_tools`.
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
    .flat_map(|id| stand_ins::fixture_catalog(id).bundles())
    .flat_map(Bundle::tools)
    .map(|tool| tool.local_id.clone())
    .collect()
}
