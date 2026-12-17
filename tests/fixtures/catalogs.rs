//! Prepared bundle fixtures for host catalog and runtime tests.

#![allow(dead_code, clippy::unwrap_used)]

use std::{collections::BTreeMap, sync::OnceLock};

use hya_bundle_package::bundle::{BundleSource, PreparedCatalog, SourceFile};

macro_rules! fixture {
    ($name:literal, $($file:literal),+ $(,)?) => {{
        let id = concat!("hya/", $name);
        let source = BundleSource::new(id, vec![
            $(SourceFile::new($file, include_bytes!(concat!("catalogs/", $name, "/", $file)).as_slice())),+
        ]);
        let mut prepared = hya_bundle_package::bundle::prepare::prepare_package(source)
            .unwrap_or_else(|error| panic!("prepare {id}: {error}"));
        prepared.set_verified_trust(hya_bundle_package::bundle::TrustTier::Official);
        (id, prepared)
    }};
}

pub const IDS: &[&str] = &[
    "hya/agent-channels",
    "hya/coding-extras",
    "hya/core-agents",
    "hya/hashline",
    "hya/multi-agent",
    "hya/network",
    "hya/plan",
    "hya/workflow",
];

pub fn catalog(identity: &str) -> &'static PreparedCatalog {
    static FIXTURES: OnceLock<BTreeMap<&'static str, PreparedCatalog>> = OnceLock::new();
    &FIXTURES.get_or_init(|| {
        BTreeMap::from([
            fixture!(
                "agent-channels",
                "bundle.yaml",
                "native/Cargo.toml",
                "tools/list_channel.json",
                "tools/send.json"
            ),
            fixture!(
                "coding-extras",
                "bundle.yaml",
                "native/Cargo.toml",
                "tools/apply_patch.json",
                "tools/ask_user.json",
                "tools/find.json",
                "tools/glob.json",
                "tools/ls.json",
                "tools/lsp.json",
                "tools/project_activity.json"
            ),
            fixture!(
                "core-agents",
                "bundle.yaml",
                "prompts/hya-main.md",
                "prompts/hya-title.md"
            ),
            fixture!("goal", "bundle.yaml"),
            fixture!(
                "hashline",
                "bundle.yaml",
                "native/Cargo.toml",
                "tools/edit.json",
                "tools/grep.json",
                "tools/read.json",
                "tools/write.json"
            ),
            fixture!(
                "multi-agent",
                "agents/hya-reviewer.md",
                "agents/hya-scout.md",
                "agents/hya-task.md",
                "bundle.yaml",
                "native/Cargo.toml",
                "tools/archive.json",
                "tools/list_agents.json",
                "tools/report.json",
                "tools/search_agent.json",
                "tools/task.json",
                "tools/wait.json"
            ),
            fixture!(
                "network",
                "bundle.yaml",
                "native/Cargo.toml",
                "tools/webfetch.json",
                "tools/websearch.json"
            ),
            fixture!(
                "plan",
                "agents/hya-plan.md",
                "bundle.yaml",
                "native/Cargo.toml",
                "tools/plan_exit.json"
            ),
            fixture!(
                "workflow",
                "bundle.yaml",
                "native/Cargo.toml",
                "prompts/implementer.md",
                "prompts/planner.md",
                "prompts/reviewer.md",
                "tools/workflow.json"
            ),
        ])
    })[identity]
}
