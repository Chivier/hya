//! Manifest validation: aliases, `can_spawn`, executable/hook rules, removed keys, and namespaces.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use crate::bundle_source::bundle_source;
use hya_backend::bundle::prepare::prepare_package;
use hya_backend::bundle::{
    BundleCatalog, BundleError, BundleSource, ExportKind, PreparedCatalog, SourceFile, TrustTier,
};
use serde_json::json;
use sha2::{Digest, Sha256};

fn agent_source(root: &str, bundle_id: &str, stable_id: &str, can_spawn: &[&str]) -> BundleSource {
    let can_spawn = if can_spawn.is_empty() {
        "      []".to_string()
    } else {
        can_spawn
            .iter()
            .map(|t| format!("      - {t}"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let manifest = format!(
        "kind: Bundle\nschema_version: 2\nidentity:\n  id: {bundle_id}\n  version: 1.0.0\n  publisher: hya\nagents:\n  - id: {stable_id}\n    role: main\n    can_spawn:\n{can_spawn}\n"
    );
    bundle_source!(root,
        "bundle.yaml" => manifest,
    )
}

fn minimal_manifest(extra: &str) -> Vec<u8> {
    let extra = extra
        .lines()
        .map(|line| format!("  {line}\n"))
        .collect::<String>();
    format!(
        "kind: Bundle\nschema_version: 2\nidentity:\n  id: hya/minimal\n  version: 1.0.0\n  publisher: hya\nagents:\n  - id: minimal-lead\n    role: main\n{extra}"
    )
    .into_bytes()
}

fn namespace_source(namespace: Option<&str>, id: &str) -> BundleSource {
    let ns_line = namespace
        .map(|v| format!("namespace: {v}\n"))
        .unwrap_or_default();
    let manifest = format!(
        "kind: Bundle\nschema_version: 2\nidentity:\n  id: {id}\n  version: 1.0.0\n  publisher: hya\n{ns_line}agents:\n  - id: lead\n    role: main\n    prompt: prompts/lead.md\n"
    );
    bundle_source!("ns-test",
        "bundle.yaml" => manifest,
        "prompts/lead.md" => "You are the lead.\n",
    )
}

#[test]
fn resource_views_can_spawn_and_unsupported_features() {
    resource_view_aliases_cross_bundle_rejection_and_canonicalization();
    can_spawn_verbatim_sorting_catalog_id_shadowing_and_duplicates();
    unsupported_features_unknown_fields_and_missing_references_fail_typed();
}

#[test]
fn executable_js_resources_and_hook_ref_validation() {
    executable_resource_extension_join_ambiguity_and_reachability();
    js_bundle_resources_prepare_decode_and_resolve_canonically();
    hook_local_ids_limit_protocol_names_even_when_unreferenced();
    hook_refs_canonicalization_cross_kind_ambiguity_and_duplicates();
    hook_refs_reject_unknown_wrong_kind_and_harness_prefixed();
}

#[test]
fn namespaces_trust_tiers_and_removed_v2_keys() {
    spawn_lifecycle_removed_and_old_v3_catalog_requires_reinstall();
    namespace_defaults_explicit_empty_and_declared_namespace();
    namespace_rejects_invalid_reserved_and_invalid_default_tokens();
    v2_bundles_reject_exposure_yaml_undeclared_and_under_assets();
    only_official_tier_allows_full_tools();
}

fn resource_view_aliases_cross_bundle_rejection_and_canonicalization() {
    // Alias cannot collide with a bundle-local short name.
    let collision = prepare_package(bundle_source!("alias-conflict",
        "bundle.yaml" => "kind: Bundle\nschema_version: 2\nidentity: { id: hya/test, version: 1.0.0, publisher: hya }\nresources:\n  skills: [{ id: local-docs, path: resources/skills/local-docs.md }]\nagents:\n  - id: lead\n    role: main\n    resource_view:\n      aliases:\n        local-docs: bundle:hya/test/skill/local-docs\n",
        "resources/skills/local-docs.md" => "# Local\n",
    ));
    assert_eq!(
        collision.err(),
        Some(BundleError::AliasCollision {
            bundle_id: "hya/test".into(),
            name: "local-docs".into(),
        })
    );

    // Cross-bundle resource reference rejected.
    let cross = prepare_package(bundle_source!("alpha",
        "bundle.yaml" => "kind: Bundle\nschema_version: 2\nidentity: { id: hya/alpha, version: 1.0.0, publisher: hya }\nagents:\n  - id: alpha-lead\n    role: main\n    resource_view:\n      aliases:\n        beta-docs: bundle:hya/beta/skill/docs\n",
    ));
    assert_eq!(
        cross.err(),
        Some(BundleError::UnknownResourceReference {
            bundle_id: "hya/alpha".into(),
            kind: "resource".into(),
            reference: "bundle:hya/beta/skill/docs".into(),
        })
    );

    // Local & qualified allow/deny entries canonicalize & deduplicate.
    let canon = prepare_package(bundle_source!("canonical-view",
        "bundle.yaml" => "kind: Bundle\nschema_version: 2\nidentity: { id: hya/canonical-view, version: 1.0.0, publisher: hya }\nresources:\n  skills: [{ id: docs, path: resources/skills/docs.md }]\nagents:\n  - id: canonical-lead\n    role: main\n    resource_view:\n      allow: [docs, bundle:hya/canonical-view/skill/docs]\n      deny: [docs]\n",
        "resources/skills/docs.md" => "# Docs\n",
    ))
    .expect("canonical view");
    let view = &canon.bundles()[0].agents()[0].resource_view;
    assert_eq!(view.allow, ["bundle:hya/canonical-view/skill/docs"]);
    assert_eq!(view.deny, ["bundle:hya/canonical-view/skill/docs"]);
}

fn can_spawn_verbatim_sorting_catalog_id_shadowing_and_duplicates() {
    let prepared = prepare_package(agent_source(
        "alpha",
        "hya/alpha",
        "alpha-lead",
        &["missing-agent", "beta-worker", "missing-agent"],
    ))
    .expect("unresolved can_spawn prepares");
    assert_eq!(
        prepared.bundles()[0].agents()[0]
            .can_spawn
            .iter()
            .map(|a| a.as_str())
            .collect::<Vec<_>>(),
        ["beta-worker", "missing-agent"]
    );

    // Stable agent id cannot shadow another bundle's qualified catalog id.
    let intruder = prepare_package(agent_source(
        "alpha",
        "hya/alpha",
        "bundle:hya/beta/agent/beta-worker",
        &[],
    ))
    .expect("intruder prepares alone");
    let beta = prepare_package(agent_source("beta", "hya/beta", "beta-worker", &[])).expect("beta");
    assert_eq!(
        BundleCatalog::from_prepared(&[intruder.bundles(), beta.bundles()].concat()).err(),
        Some(BundleError::NamespaceCollision {
            bundle_id: "hya/beta".into(),
            name: "bundle:hya/beta/agent/beta-worker".into(),
        })
    );

    // Duplicate stable agent id across bundles, wrong kind, and parent source path.
    let a = prepare_package(agent_source("a", "hya/a", "same", &[])).expect("a");
    let b = prepare_package(agent_source("b", "hya/b", "same", &[])).expect("b");
    assert_eq!(
        BundleCatalog::from_prepared(&[a.bundles(), b.bundles()].concat()).err(),
        Some(BundleError::DuplicateStableAgentId {
            stable_id: "same".into()
        })
    );
    let wrong_kind = String::from_utf8(minimal_manifest(""))
        .unwrap()
        .replace("kind: Bundle", "kind: UnsupportedBundle");
    assert!(matches!(
        prepare_package(bundle_source!("wrong-kind",
            "bundle.yaml" => wrong_kind,
        )),
        Err(BundleError::WrongKind { .. })
    ));
    assert!(matches!(
        prepare_package(bundle_source!("parent-path",
            "../bundle.yaml" => minimal_manifest(""),
        )),
        Err(BundleError::InvalidSourcePath { .. })
    ));
}

fn unsupported_features_unknown_fields_and_missing_references_fail_typed() {
    // Unsupported resource_profile.
    assert_eq!(
        prepare_package(bundle_source!("resource-profile",
            "bundle.yaml" => "kind: Bundle\nschema_version: 2\nidentity: { id: hya/profile, version: 1.0.0, publisher: hya }\nagents:\n  - id: lead\n    role: main\n    resource_profile: { max_depth: 2, per_team_turn_budget: 8 }\n",
        ))
        .err(),
        Some(BundleError::UnsupportedBundleFeature {
            bundle_id: "hya/profile".into(),
            feature: "agent.resource_profile".into(),
        })
    );

    // Unknown/removed agent and source-schema fields.
    for fragment in [
        "  hidden: true\n",
        "  temperature: 0.2\n",
        "  top_p: 0.8\n",
        "  steps: 3\n",
        "  options: {}\n",
        "  request: {}\n",
        "  permission_overlay: {}\n",
        "  permissions: []\n",
        "  permission: {}\n",
        "  tools: {}\n",
        "  readonly: true\n",
        "resources:\n  files: []\n",
        "resources:\n  helpers: []\n",
        "resources:\n  dependencies: []\n",
        "helpers: []\n",
        "dependencies: []\n",
        "imports: []\n",
    ] {
        assert!(
            matches!(
                prepare_package(bundle_source!("unknown-field",
                    "bundle.yaml" => minimal_manifest(fragment),
                )),
                Err(BundleError::InvalidManifest { .. })
            ),
            "field silently accepted: {fragment:?}"
        );
    }

    // Missing prompt reference.
    assert_eq!(
        prepare_package(bundle_source!("missing-prompt",
            "bundle.yaml" => minimal_manifest("  prompt: prompts/missing.md\n"),
        ))
        .err(),
        Some(BundleError::MissingReference {
            bundle_id: "hya/minimal".into(),
            path: "prompts/missing.md".into(),
        })
    );

    // Legacy `extensions:` block (e.g. `extensions.rust`) rejected under schema_version 2.
    let manifest = String::from_utf8(minimal_manifest("")).unwrap().replace(
        "agents:\n",
        "extensions:\n  rust:\n    - id: runtime\n      path: extensions/runtime\nagents:\n",
    );
    assert!(matches!(
        prepare_package(bundle_source!("extensions.rust",
            "bundle.yaml" => manifest,
        )),
        Err(BundleError::InvalidManifest { detail, .. }) if detail.contains("unknown field `extensions`")
    ));
}

fn executable_resource_extension_join_ambiguity_and_reachability() {
    let manifest = |tool_path: &str, runtime_entry: &str| {
        format!(
            "kind: Bundle\nschema_version: 2\nidentity: {{ id: hya/executable, version: 1.0.0, publisher: hya }}\nruntime: {{ kind: js, mode: managed, entry: {runtime_entry} }}\nresources:\n  tools: [{{ id: echo, path: {tool_path} }}]\nagents:\n  - id: lead\n    role: main\n    resource_view:\n      allow: [echo]\n"
        )
    };
    let js = b"export const runtime = true;\n".as_slice();

    // Positive exact-path join with runtime.entry.
    let ok = prepare_package(bundle_source!("join-ok",
        "bundle.yaml" => manifest("extensions/runtime.js", "extensions/runtime.js"),
        "extensions/runtime.js" => js,
    ))
    .expect("exact-path join");
    assert_eq!(
        ok.bundles()[0].tools()[0].digest,
        ok.bundles()[0].extensions()[0].digest
    );

    // Mismatched non-descriptor path rejected.
    let mismatch = prepare_package(bundle_source!("join-mismatch",
        "bundle.yaml" => manifest("tools/echo.js", "extensions/runtime.js"),
        "tools/echo.js" => js,
        "extensions/runtime.js" => js,
    ));
    assert!(matches!(
        mismatch,
        Err(BundleError::UnsupportedBundleFeature { bundle_id, .. }) if bundle_id == "hya/executable"
    ));

    // Unreachable/duplicate asset collision with runtime entry rejected or unreachable.
    let unmatched = prepare_package(bundle_source!("unmatched-tool",
        "bundle.yaml" => "kind: Bundle\nschema_version: 2\nidentity: { id: hya/executable, version: 1.0.0, publisher: hya }\nresources:\n  tools: [{ id: echo, path: tools/echo.js }]\nagents: [{ id: lead, role: main }]\n",
        "tools/echo.js" => js,
    ));
    assert_eq!(
        unmatched.err(),
        Some(BundleError::UnsupportedBundleFeature {
            bundle_id: "hya/executable".into(),
            feature: "unmatched executable resource:bundle:hya/executable/tool/echo".into(),
        })
    );
}

fn js_bundle_resources_prepare_decode_and_resolve_canonically() {
    let prepared = prepare_package(bundle_source!("js-resources",
        "bundle.yaml" => "kind: Bundle\nschema_version: 2\nidentity: { id: hya/executable, version: 1.0.0, publisher: hya }\nruntime: { kind: js, mode: managed, entry: extensions/runtime.js }\nresources:\n  tools: [{ id: echo, path: extensions/runtime.js, aliases: [say] }]\n  hooks: [{ id: event, path: extensions/runtime.js }]\nagents:\n  - id: lead\n    role: main\n    resource_view:\n      allow: [echo]\n    hook_refs: [bundle:hya/executable/hook/event]\n",
        "extensions/runtime.js" => "export const runtime = true;\n",
    ))
    .expect("JS resources prepare");
    let bundle = &prepared.bundles()[0];
    let tool = &bundle.tools()[0];
    let hook = &bundle.hooks()[0];
    let ext = &bundle.extensions()[0];
    assert_eq!(tool.stable_id, "bundle:hya/executable/tool/echo");
    assert_eq!(tool.aliases, ["say"]);
    assert_eq!(hook.stable_id, "bundle:hya/executable/hook/event");
    assert_eq!(ext.stable_id, "bundle:hya/executable/extension/runtime");
    assert_eq!(tool.digest, hook.digest);
    assert_eq!(tool.digest, ext.digest);
    assert_eq!(
        bundle.agents()[0].resource_view.allow,
        ["bundle:hya/executable/tool/echo"]
    );
    assert_eq!(
        bundle.agents()[0].hook_refs,
        ["bundle:hya/executable/hook/event"]
    );

    let decoded = PreparedCatalog::decode(prepared.bytes(), prepared.digest()).expect("decode");
    assert_eq!(decoded.bundles(), prepared.bundles());
    let catalog = BundleCatalog::from_prepared(prepared.bundles()).expect("catalog");
    assert_eq!(
        catalog.resolve_resource("hya/executable", ExportKind::Tool, "say"),
        Ok(tool)
    );
    assert_eq!(
        catalog.resolve_resource(
            "hya/executable",
            ExportKind::Hook,
            "bundle:hya/executable/hook/event"
        ),
        Ok(hook)
    );
    assert_eq!(
        catalog.resolve_resource("hya/executable", ExportKind::Extension, "runtime"),
        Ok(ext)
    );
}

fn hook_local_ids_limit_protocol_names_even_when_unreferenced() {
    let prep = |local_id: &str, referenced: bool| {
        let refs = if referenced {
            format!("    hook_refs: [{local_id}]\n")
        } else {
            String::new()
        };
        let manifest = format!(
            "kind: Bundle\nschema_version: 2\nidentity: {{ id: hya/executable, version: 1.0.0, publisher: hya }}\nruntime: {{ kind: js, mode: managed, entry: extensions/runtime.js }}\nresources:\n  hooks: [{{ id: {local_id}, path: extensions/runtime.js }}]\nagents:\n  - id: lead\n    role: main\n{refs}"
        );
        prepare_package(bundle_source!(format!("hook-{local_id}"),
            "bundle.yaml" => manifest,
            "extensions/runtime.js" => "export default {};\n",
        ))
    };
    for local_id in ["event", "tool.execute.before", "tool.execute.after"] {
        let prepared = prep(local_id, true).expect("supported hook");
        assert_eq!(
            prepared.bundles()[0].agents()[0].hook_refs,
            [format!("bundle:hya/executable/hook/{local_id}")]
        );
    }
    for referenced in [true, false] {
        assert_eq!(
            prep("audit", referenced).err(),
            Some(BundleError::UnsupportedBundleFeature {
                bundle_id: "hya/executable".into(),
                feature: "hook:audit".into(),
            })
        );
    }
}

fn hook_refs_canonicalization_cross_kind_ambiguity_and_duplicates() {
    // Local, alias, and stable spellings all canonicalize to the stable id.
    for hook_ref in ["event", "notify", "bundle:hya/executable/hook/event"] {
        let manifest = format!(
            "kind: Bundle\nschema_version: 2\nidentity: {{ id: hya/executable, version: 1.0.0, publisher: hya }}\nruntime: {{ kind: js, mode: managed, entry: extensions/runtime.js }}\nresources:\n  hooks: [{{ id: event, path: extensions/runtime.js, aliases: [notify] }}]\nagents:\n  - id: lead\n    role: main\n    hook_refs: [{hook_ref}]\n"
        );
        let prepared = prepare_package(bundle_source!("hook-ref",
            "bundle.yaml" => manifest,
            "extensions/runtime.js" => "export const event = true;\n",
        ))
        .expect("hook ref");
        assert_eq!(
            prepared.bundles()[0].agents()[0].hook_refs,
            ["bundle:hya/executable/hook/event"]
        );
    }

    // Duplicate hook_refs rejected after canonicalization.
    for [first, second] in [
        ["event", "event"],
        ["event", "notify"],
        ["notify", "bundle:hya/executable/hook/event"],
    ] {
        let manifest = format!(
            "kind: Bundle\nschema_version: 2\nidentity: {{ id: hya/executable, version: 1.0.0, publisher: hya }}\nruntime: {{ kind: js, mode: managed, entry: extensions/runtime.js }}\nresources:\n  hooks: [{{ id: event, path: extensions/runtime.js, aliases: [notify] }}]\nagents:\n  - id: lead\n    role: main\n    hook_refs: [{first}, {second}]\n"
        );
        assert_eq!(
            prepare_package(bundle_source!("dup-hook",
                "bundle.yaml" => manifest,
                "extensions/runtime.js" => "export const event = true;\n",
            ))
            .err(),
            Some(BundleError::AliasCollision {
                bundle_id: "hya/executable".into(),
                name: "bundle:hya/executable/hook/event".into(),
            })
        );
    }

    // Cross-kind ambiguous short name rejected as AliasCollision.
    assert_eq!(
        prepare_package(bundle_source!("ambiguous-hook",
            "bundle.yaml" => "kind: Bundle\nschema_version: 2\nidentity: { id: hya/executable, version: 1.0.0, publisher: hya }\nruntime: { kind: js, mode: managed, entry: extensions/runtime.js }\nresources:\n  tools: [{ id: shared, path: extensions/runtime.js }]\n  hooks: [{ id: event, path: extensions/runtime.js, aliases: [shared] }]\nagents: [{ id: lead, role: main, hook_refs: [shared] }]\n",
            "extensions/runtime.js" => "export const shared = true;\n",
        ))
        .err(),
        Some(BundleError::AliasCollision {
            bundle_id: "hya/executable".into(),
            name: "shared".into(),
        })
    );
}

fn hook_refs_reject_unknown_wrong_kind_and_harness_prefixed() {
    let err_unknown = prepare_package(bundle_source!("unknown-hook",
        "bundle.yaml" => "kind: Bundle\nschema_version: 2\nidentity: { id: hya/executable, version: 1.0.0, publisher: hya }\nruntime: { kind: js, mode: managed, entry: extensions/runtime.js }\nresources:\n  hooks: [{ id: event, path: extensions/runtime.js }]\nagents: [{ id: lead, role: main, hook_refs: [missing] }]\n",
        "extensions/runtime.js" => "export default {};\n",
    ));
    assert_eq!(
        err_unknown.err(),
        Some(BundleError::UnknownResourceReference {
            bundle_id: "hya/executable".into(),
            kind: "hook".into(),
            reference: "missing".into(),
        })
    );

    let err_kind = prepare_package(bundle_source!("wrong-kind-hook",
        "bundle.yaml" => "kind: Bundle\nschema_version: 2\nidentity: { id: hya/executable, version: 1.0.0, publisher: hya }\nruntime: { kind: js, mode: managed, entry: extensions/runtime.js }\nresources:\n  tools: [{ id: echo, path: extensions/runtime.js }]\nagents: [{ id: lead, role: main, hook_refs: [bundle:hya/executable/tool/echo] }]\n",
        "extensions/runtime.js" => "export default {};\n",
    ));
    assert_eq!(
        err_kind.err(),
        Some(BundleError::UnknownResourceReference {
            bundle_id: "hya/executable".into(),
            kind: "hook".into(),
            reference: "bundle:hya/executable/tool/echo".into(),
        })
    );

    for raw_ref in [
        "harness:hook/event",
        "harness:hook/tool.execute.before",
        "harness:hook/tool.execute.after",
        "harness:hook/unknown",
        "harness:hook/",
        "harness:hook",
    ] {
        let manifest = format!(
            "kind: Bundle\nschema_version: 2\nidentity: {{ id: hya/executable, version: 1.0.0, publisher: hya }}\nagents: [{{ id: lead, role: main, hook_refs: [\"{raw_ref}\"] }}]\n"
        );
        assert_eq!(
            prepare_package(bundle_source!("harness-hook",
                "bundle.yaml" => manifest,
            ))
            .err(),
            Some(BundleError::UnknownResourceReference {
                bundle_id: "hya/executable".into(),
                kind: "hook".into(),
                reference: raw_ref.into(),
            })
        );
    }

    assert_eq!(
        prepare_package(bundle_source!("harness-rv",
            "bundle.yaml" => minimal_manifest("  resource_view:\n    allow:\n      - harness:hook/event\n"),
        ))
        .err(),
        Some(BundleError::UnknownResourceReference {
            bundle_id: "hya/minimal".into(),
            kind: "resource".into(),
            reference: "harness:hook/event".into(),
        })
    );
}

fn spawn_lifecycle_removed_and_old_v3_catalog_requires_reinstall() {
    let flow = "---\nkind: Workflow\nname: flow\ndescription: One stage.\nnodes:\n  work:\n    agent: flow-worker\n    directive: Work.\n---\nflowchart TD\n  work\n";
    for (name, manifest) in [
        (
            "agent",
            "kind: Bundle\nschema_version: 2\nidentity: { id: acme/solo, version: 1.0.0, publisher: acme }\nagents: [{ id: solo, role: subagent, spawn_lifecycle: transient }]\n",
        ),
        (
            "agent-set",
            "kind: Bundle\nschema_version: 2\nidentity: { id: acme/set, version: 1.0.0, publisher: acme }\nagents: [{ id: worker, role: subagent, spawn_lifecycle: resident }]\n",
        ),
        (
            "workflow",
            "kind: Bundle\nschema_version: 2\nidentity: { id: acme/flow, version: 1.0.0, publisher: acme }\nagents: [{ id: flow-worker, role: subagent, spawn_lifecycle: transient }]\nassets: [{ id: flow, path: workflows/flow.hya.md }]\n",
        ),
    ] {
        let mut files = vec![SourceFile::new("bundle.yaml", manifest.as_bytes().to_vec())];
        if name == "workflow" {
            files.push(SourceFile::new(
                "workflows/flow.hya.md",
                flow.as_bytes().to_vec(),
            ));
        }
        let err =
            prepare_package(BundleSource::new(name, files)).expect_err("spawn_lifecycle rejected");
        assert!(
            matches!(&err, BundleError::RemovedManifestKey { key, .. } if key == "spawn_lifecycle")
        );
        let text = err.to_string();
        assert!(
            text.contains("spawn_lifecycle") && text.contains("resident"),
            "{name}: {text}"
        );
    }

    let prepared = prepare_package(agent_source("old", "acme/old", "old-lead", &[])).expect("prep");
    let mut doc: serde_json::Value = serde_json::from_slice(prepared.bytes()).expect("JSON");
    doc["format_version"] = serde_json::json!(3);
    doc["agents"][0]["spawn_lifecycle"] = serde_json::json!("transient");
    let bytes = serde_json::to_vec(&doc).expect("encode");
    let digest = format!("{:x}", Sha256::digest(&bytes));
    let err = PreparedCatalog::decode(&bytes, &digest).expect_err("v3 rejected");
    assert_eq!(err, BundleError::UnsupportedPreparedFormat { found: 3 });
    assert!(err.to_string().contains("please reinstall"));
}

fn namespace_defaults_explicit_empty_and_declared_namespace() {
    for (ns, expected) in [
        (None, "acme-tools"),
        (Some("acme"), "acme"),
        (Some(""), "acme-tools"),
    ] {
        let cat = prepare_package(namespace_source(ns, "hya/acme-tools")).expect("prepare");
        assert_eq!(cat.bundles()[0].namespace.as_deref(), Some(expected));
    }

    let wf = prepare_package(bundle_source!("ns-flow",
        "bundle.yaml" => "kind: Bundle\nschema_version: 2\nidentity: { id: hya/flow-pack, version: 1.0.0, publisher: hya }\nnamespace: flow\nagents: [{ id: worker, role: subagent, prompt: prompts/worker.md }]\nassets: [{ id: demo, path: workflows/demo.hya.md }]\n",
        "workflows/demo.hya.md" => "---\nkind: Workflow\nname: demo\ndescription: demo\nnodes:\n  execute:\n    agent: worker\n    directive: Work.\n---\nflowchart TD\n  execute\n",
        "prompts/worker.md" => "Work.\n",
    ))
    .expect("declared namespace");
    assert_eq!(wf.bundles()[0].namespace.as_deref(), Some("flow"));
}

fn namespace_rejects_invalid_reserved_and_invalid_default_tokens() {
    for bad in ["bad__ns", "has.dot", "has/slash", "has space", "__lead"] {
        assert!(matches!(
            prepare_package(namespace_source(Some(bad), "hya/acme-tools")),
            Err(BundleError::InvalidNamespace { namespace, .. }) if namespace == bad
        ));
    }
    for reserved in ["mcp", "harness", "builtin", "plugin"] {
        assert!(matches!(
            prepare_package(namespace_source(Some(reserved), "hya/acme-tools")),
            Err(BundleError::InvalidNamespace { .. })
        ));
    }
    assert!(matches!(
        prepare_package(namespace_source(None, "hya/my.tool")),
        Err(BundleError::InvalidNamespace { .. })
    ));
}

fn v2_bundles_reject_exposure_yaml_undeclared_and_under_assets() {
    let exposure = b"schema_version: 1\nidentity: acme/demo\nprotected_names: []\ntools: []\n";
    let undeclared = prepare_package(bundle_source!("it-undeclared-exposure",
        "bundle.yaml" => "kind: Bundle\nschema_version: 2\nidentity: { id: acme/demo, version: 1.0.0, publisher: acme }\n",
        "exposure.yaml" => exposure.as_slice(),
    ));
    assert!(matches!(
        undeclared,
        Err(BundleError::InvalidManifest { detail, .. })
            if detail.contains("exposure.yaml") && detail.contains("removed")
    ));

    let under_assets = prepare_package(bundle_source!("it-asset-exposure",
        "bundle.yaml" => "kind: Bundle\nschema_version: 2\nidentity: { id: acme/demo, version: 1.0.0, publisher: acme }\nassets:\n  - { id: exposure, path: exposure.yaml }\n",
        "exposure.yaml" => exposure.as_slice(),
    ));
    assert!(matches!(
        under_assets,
        Err(BundleError::InvalidManifest { detail, .. })
            if detail.contains("exposure.yaml") && detail.contains("removed")
    ));
}

fn only_official_tier_allows_full_tools() {
    for (tier, value, full) in [
        (TrustTier::Official, "official", true),
        (TrustTier::Verified, "verified", false),
        (TrustTier::Local, "local", false),
    ] {
        assert_eq!(serde_json::to_value(tier).unwrap(), json!(value));
        assert_eq!(
            serde_json::from_value::<TrustTier>(json!(value)).unwrap(),
            tier
        );
        assert_eq!(tier.allows_full_tool_plane(), full);
    }
}
