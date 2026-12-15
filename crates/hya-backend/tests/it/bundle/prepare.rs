//! Source preparation, digesting, rehashing, markdown bundles, agent sets,
//! the removed `channels` key, manifest fields, process resources, TUI manifests, and version references.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use crate::bundle_source::bundle_source;
use hya_backend::bundle::prepare::{package_closure, prepare_package};
use hya_backend::bundle::{
    BundleCatalog, BundleError, BundleSource, HandoffPolicy, PreparedCatalog, SourceFile,
    inspect_public_package,
};
use hya_backend::version::VERSION;
use sha2::{Digest, Sha256};

use crate::bundle::support::closure_archive;

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn rehash_bundle(document: &mut serde_json::Value) -> Vec<u8> {
    let mut digest_input = document.clone();
    digest_input
        .as_object_mut()
        .expect("prepared bundle is an object")
        .remove("digest");
    let bundle_digest =
        sha256_hex(&serde_json::to_vec(&digest_input).expect("encode digest input"));
    document["digest"] = serde_json::Value::String(bundle_digest);
    serde_json::to_vec(document).expect("encode document")
}

fn agent_source(root: &str, bundle_id: &str, stable_id: &str, reverse_files: bool) -> BundleSource {
    let manifest = format!(
        "kind: Bundle\nschema_version: 2\nidentity:\n  id: {bundle_id}\n  version: 1.0.0\n  publisher: hya\nagents:\n  - id: {stable_id}\n    role: main\n    prompt: prompts/lead.md\n"
    );
    let mut files = vec![
        SourceFile::new("bundle.yaml", manifest.into_bytes()),
        SourceFile::new(
            "prompts/lead.md",
            format!("You are {stable_id}.\n").into_bytes(),
        ),
    ];
    if reverse_files {
        files.reverse();
    }
    BundleSource::new(root, files)
}

fn skill_source(resource_path: &str) -> BundleSource {
    let manifest = format!(
        "kind: Bundle\nschema_version: 2\nidentity:\n  id: hya/skills\n  version: 1.0.0\n  publisher: hya\nresources:\n  skills:\n    - id: docs\n      path: {resource_path}\nagents:\n  - id: lead\n    role: main\n"
    );
    bundle_source!("skill-source",
        "./bundle.yaml" => manifest,
        resource_path => "# Docs\n",
    )
}

/// A bundle shipping one Workflow source as an ordinary asset.
fn workflow_asset_source() -> BundleSource {
    bundle_source!("workflow-source",
        "bundle.yaml" => "kind: Bundle\nschema_version: 2\nidentity: { id: hya/workflow-demo, version: 1.0.0, publisher: hya }\nagents: [{ id: worker, role: subagent, prompt: prompts/worker.md }]\nassets: [{ id: demo, path: workflows/demo.hya.md }]\n",
        "workflows/demo.hya.md" => "---\nkind: Workflow\nname: demo\nnodes:\n  execute: { agent: worker, directive: Work. }\n---\nflowchart TD\n  execute\n",
        "prompts/worker.md" => "Execute carefully.\n",
    )
}

fn schema_bundle(schemas_block: Option<&str>) -> BundleSource {
    let manifest = format!(
        "kind: Bundle\nschema_version: 2\nidentity:\n  id: hya/schema-demo\n  version: 1.0.0\n  publisher: hya\nruntime:\n  kind: js\n  mode: managed\n  entry: extensions/runtime.js\n{}resources:\n  tools:\n    - id: query\n      path: extensions/runtime.js\nagents:\n  - id: lead\n    role: main\n    resource_view:\n      allow:\n        - query\n        - runtime\n",
        schemas_block.unwrap_or_default()
    );
    bundle_source!("schema-demo",
        "bundle.yaml" => manifest,
        "extensions/runtime.js" => "export default {}",
    )
}

fn process_bundle(runtime_block: Option<&str>) -> BundleSource {
    let runtime = runtime_block.map_or_else(String::new, |block| format!("runtime:\n{block}"));
    let manifest = format!(
        "kind: Bundle\nschema_version: 2\nidentity:\n  id: hya/process-demo\n  version: 1.0.0\n  publisher: hya\n{runtime}\nagents:\n  - id: process-lead\n    role: main\n"
    );
    bundle_source!("process-demo",
        "bundle.yaml" => manifest,
    )
}

fn mcp_bundle(mcp_list: &str, files: &[(&str, &str)]) -> BundleSource {
    let manifest = format!(
        "kind: Bundle\nschema_version: 2\nidentity:\n  id: hya/mcp-demo\n  version: 1.0.0\n  publisher: hya\nresources:\n  mcp:\n{mcp_list}\nagents:\n  - id: mcp-lead\n    role: main\n"
    );
    let mut sources = vec![SourceFile::new("bundle.yaml", manifest.into_bytes())];
    for (path, content) in files {
        sources.push(SourceFile::new(*path, content.as_bytes().to_vec()));
    }
    BundleSource::new("mcp-demo", sources)
}

fn legacy_fields_source(agent_fields: &str, process_fields: &str) -> BundleSource {
    bundle_source!("legacy-manifest",
        "bundle.yaml" => format!(
            "kind: Bundle\nschema_version: 2\nidentity: {{ id: acme/legacy, version: 1.0.0, publisher: acme }}\nagents: [{{ id: legacy, role: main{agent_fields} }}]\nruntime: {{ kind: js, mode: process, command: [bun, run, runtime.ts]{process_fields} }}\n"
        ),
    )
}

#[test]
fn prepare_determinism_markdown_and_version_refs() {
    deterministic_prepare_normalized_paths_directory_reader_and_process_digest();
    single_markdown_bundle_filename_markers_and_explicit_prompt();
    resolves_hya_and_legacy_backend_version_references_in_bundle_source();
}

#[test]
fn prepare_agents_fields_and_mixed_catalogs() {
    old_agent_bundle_kind_agentless_multi_agent_and_mixed_catalog();
    agent_set_determinism_private_flag_and_rejections();
    manifest_fields_advertise_timeout_handoff_and_legacy_bytes_parity();
}

#[test]
fn prepared_decode_integrity_and_digest_parity() {
    prepared_catalog_round_trips_rejects_tampered_bytes_and_v1_format();
    prepared_decode_rejects_forged_singular_content_noncanonical_and_unknown_fields();
    prepared_decode_revalidates_resource_and_hook_references();
    streaming_prepared_bundle_digest_and_manifest_stripping_parity();
}

#[test]
fn prepare_process_and_library_extensions() {
    manifest_extensions_process_prepare_round_trip_and_reject_invalid();
    process_resources_executables_libraries_and_support_files_round_trip();
    library_and_process_extensions_sort_by_local_id_and_admit_router_hooks();
}

#[test]
fn prepare_mcp_schemas_check_and_skills() {
    manifest_mcp_resources_prepare_round_trip_and_validate_shape();
    manifest_schemas_prepare_round_trip_and_reject_invalid();
    manifest_self_check_prepares_with_default_timeout_and_rejects_invalid();
    static_skill_round_trips_and_malformed_declarations_are_rejected();
}

#[test]
fn prepare_tui_assets_and_removed_keys() {
    tui_manifest_validation_canonicalization_and_compatibility();
    removed_channels_key_is_rejected_and_templates_are_assets();
    workflow_sources_prepare_as_plain_assets_and_the_workflow_key_is_unknown();
}

fn old_agent_bundle_kind_agentless_multi_agent_and_mixed_catalog() {
    let old = prepare_package(bundle_source!("old-agent-bundle",
        "bundle.yaml" => "kind: AgentBundle\nidentity: { id: test/old, version: 1.0.0, publisher: test }\nagent: { id: old-agent, role: main, prompt: prompt.md }\n",
    ));
    assert!(matches!(&old, Err(BundleError::WrongKind { found, .. }) if found == "AgentBundle"));

    let plugin = prepare_package(bundle_source!("plugin",
        "bundle.yaml" => "kind: Bundle\nschema_version: 2\nidentity: { id: hya/plugin-pack, version: 1.0.0, publisher: hya }\n",
    ))
    .expect("agentless bundle prepares");
    assert_eq!(plugin.bundles()[0].kind().as_str(), "Bundle");
    assert!(plugin.bundles()[0].agents().is_empty());

    let multi = prepare_package(bundle_source!("agent-set",
        "bundle.yaml" => "kind: Bundle\nschema_version: 2\nidentity: { id: hya/agent-set, version: 1.0.0, publisher: hya }\nagents:\n  - { id: alpha, role: main, prompt: prompts/alpha.md }\n  - { id: beta, role: subagent, prompt: prompts/beta.md }\n",
        "prompts/alpha.md" => "Alpha.\n",
        "prompts/beta.md" => "Beta.\n",
    ))
    .expect("multi-agent bundle prepares");
    let doc: serde_json::Value = serde_json::from_slice(multi.bytes()).expect("JSON");
    assert!(
        doc.get("kind").is_none() && doc.get("index").is_none() && doc.get("bundles").is_none()
    );
    assert_eq!(doc["agents"].as_array().expect("agents").len(), 2);

    let decoded = PreparedCatalog::decode(multi.bytes(), multi.digest()).expect("decode");
    let mixed = [plugin.bundles(), decoded.bundles()].concat();
    let catalog = BundleCatalog::from_prepared(&mixed).expect("mixed catalog");
    assert_eq!(catalog.bundles().len(), 2);
    assert_eq!(
        catalog.resolve_agent("alpha").map(|a| a.id.as_str()),
        Some("alpha")
    );
    assert_eq!(
        catalog.resolve_agent("beta").map(|a| a.id.as_str()),
        Some("beta")
    );

    // Legacy `extensions:` block (including `extensions.rust`) rejected under schema_version 2.
    let rust_ext = prepare_package(bundle_source!("plugin-rust",
        "bundle.yaml" => "kind: Bundle\nschema_version: 2\nidentity: { id: hya/plugins-rust, version: 1.0.0, publisher: hya }\nextensions:\n  rust: [{ id: runtime, path: runtime.rs }]\n",
    ));
    assert!(matches!(
        rust_ext,
        Err(BundleError::InvalidManifest { detail, .. }) if detail.contains("unknown field `extensions`")
    ));
}

fn static_skill_round_trips_and_malformed_declarations_are_rejected() {
    let prepared = prepare_package(bundle_source!("plugin-skill",
        "bundle.yaml" => "kind: Bundle\nschema_version: 2\nidentity: { id: hya/plugins-demo, version: 1.0.0, publisher: hya }\nresources:\n  skills: [{ id: guide, path: skills/guide.md }]\n",
        "skills/guide.md" => "Use the guide.\n",
    ))
    .expect("skill bundle prepares");
    let decoded = PreparedCatalog::decode(prepared.bytes(), prepared.digest()).expect("decode");
    assert_eq!(decoded.bundles()[0].skills.len(), 1);
    assert_eq!(decoded.bundles()[0].skills[0].local_id, "guide");

    for key in ["agent", "agents", "workflow", "channels"] {
        let text = format!(
            "kind: Bundle\nschema_version: 2\nidentity: {{ id: hya/plugins-demo, version: 1.0.0, publisher: hya }}\n{key}: {{}}\n"
        );
        assert!(
            prepare_package(bundle_source!("plugin-invalid",
                "bundle.yaml" => text,
            ))
            .is_err(),
            "Bundle must reject malformed `{key}: {{}}`"
        );
    }
}

fn deterministic_prepare_normalized_paths_directory_reader_and_process_digest() {
    let forward = prepare_package(agent_source("a", "hya/alpha", "alpha", false)).expect("fwd");
    let reverse = prepare_package(agent_source("a", "hya/alpha", "alpha", true)).expect("rev");
    assert_eq!(forward.bytes(), reverse.bytes());
    assert_eq!(forward.digest(), reverse.digest());
    assert_eq!(forward.index()[0].bundle_id, "hya/alpha");

    let canonical = prepare_package(skill_source("resources/skills/docs.md")).expect("canon");
    let dotted = prepare_package(skill_source("resources/./skills/docs.md")).expect("dotted");
    assert_eq!(canonical.bytes(), dotted.bytes());
    assert_eq!(canonical.digest(), dotted.digest());
    assert_eq!(
        canonical.bundles()[0].skills()[0].source_path,
        "resources/skills/docs.md"
    );

    let root =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/bundle/directory");
    let dir_prepared =
        prepare_package(BundleSource::read_directory(&root).expect("read dir")).expect("prep dir");
    assert_eq!(dir_prepared.index()[0].bundle_id, "hya/directory-fixture");
    assert_eq!(
        dir_prepared.bundles()[0].agents()[0].prompt.as_deref(),
        Some("You are the directory fixture.")
    );

    let process_cmd = |cmd: &str| {
        let manifest = format!(
            "kind: Bundle\nschema_version: 2\nidentity: {{ id: hya/workflow-demo, version: 1.0.0, publisher: hya }}\nagents: [{{ id: worker, role: subagent, prompt: prompts/worker.md }}]\nassets: [{{ id: demo, path: workflows/demo.hya.md }}]\nruntime: {{ kind: js, mode: process, command: [{cmd}] }}\n"
        );
        prepare_package(workflow_asset_source().with_file("bundle.yaml", manifest.into_bytes()))
            .expect("process bundle")
    };
    assert_ne!(
        process_cmd("provider-before").bundles()[0].digest(),
        process_cmd("provider-after").bundles()[0].digest()
    );
}

fn workflow_sources_prepare_as_plain_assets_and_the_workflow_key_is_unknown() {
    let prepared = prepare_package(workflow_asset_source()).expect("asset bundle prepares");
    let doc: serde_json::Value = serde_json::from_slice(prepared.bytes()).expect("JSON");
    assert_eq!(doc["format_version"], 5);
    assert!(doc.get("workflow").is_none());
    let [bundle] = prepared.bundles() else {
        panic!("one bundle");
    };
    let [asset] = bundle.extensions() else {
        panic!("one asset");
    };
    assert_eq!(asset.local_id, "demo");
    assert_eq!(asset.stable_id, "bundle:hya/workflow-demo/extension/demo");
    assert_eq!(asset.source_path, "workflows/demo.hya.md");
    assert!(
        asset
            .content
            .starts_with("---\nkind: Workflow\nname: demo\n")
    );
    let decoded = PreparedCatalog::decode(prepared.bytes(), prepared.digest()).expect("decode");
    assert_eq!(decoded.bundles(), prepared.bundles());

    // Core no longer compiles Workflow sources: an invalid one prepares too.
    let broken =
        workflow_asset_source().with_file("workflows/demo.hya.md", b"not a Workflow".to_vec());
    assert!(prepare_package(broken).is_ok());

    let removed_key = workflow_asset_source().with_file(
        "bundle.yaml",
        b"kind: Bundle\nschema_version: 2\nidentity: { id: hya/workflow-demo, version: 1.0.0, publisher: hya }\nworkflow: { id: demo, path: workflows/demo.hya.md }\nagents: [{ id: worker, role: subagent, prompt: prompts/worker.md }]\n".to_vec(),
    );
    let detail = prepare_package(removed_key)
        .expect_err("workflow key")
        .to_string();
    assert!(detail.contains("unknown field `workflow`"), "{detail}");
}

fn prepared_catalog_round_trips_rejects_tampered_bytes_and_v1_format() {
    let prepared =
        prepare_package(agent_source("alpha", "hya/alpha", "alpha", false)).expect("prep");
    let decoded = PreparedCatalog::decode(prepared.bytes(), prepared.digest()).expect("decode");
    assert_eq!(decoded.bytes(), prepared.bytes());
    assert_eq!(decoded.bundles(), prepared.bundles());
    assert_eq!(decoded.index(), prepared.index());

    let mut tampered = prepared.bytes().to_vec();
    let needle = b"You are alpha.";
    let offset = tampered
        .windows(needle.len())
        .position(|w| w == needle)
        .expect("needle");
    tampered[offset] = b'X';
    assert!(matches!(
        PreparedCatalog::decode(&tampered, prepared.digest()),
        Err(BundleError::PreparedDigestMismatch { .. })
    ));

    let v1 = br#"{"format_version":1,"bundles":[],"index":[]}"#;
    assert_eq!(
        PreparedCatalog::decode(v1, &sha256_hex(v1)).err(),
        Some(BundleError::UnsupportedPreparedFormat { found: 1 })
    );
}

fn prepared_decode_rejects_forged_singular_content_noncanonical_and_unknown_fields() {
    let prepared =
        prepare_package(agent_source("alpha", "hya/alpha", "alpha", false)).expect("prep");
    let base: serde_json::Value = serde_json::from_slice(prepared.bytes()).expect("JSON");

    // 1. Reintroduced singular `agent` field.
    let mut doc = base.clone();
    let agent = doc["agents"][0].clone();
    doc.as_object_mut().unwrap().insert("agent".into(), agent);
    let bytes = rehash_bundle(&mut doc);
    assert!(matches!(
        PreparedCatalog::decode(&bytes, &sha256_hex(&bytes)),
        Err(BundleError::PreparedDecode { detail }) if detail.contains("unknown field `agent`")
    ));

    // 2. Content tampering with recomputed outer digest.
    let mut doc = base.clone();
    doc["agents"][0]["prompt"] = serde_json::json!("tampered prompt");
    let bytes = rehash_bundle(&mut doc);
    assert_eq!(
        PreparedCatalog::decode(&bytes, &sha256_hex(&bytes)).err(),
        Some(BundleError::PreparedContentDigestMismatch {
            bundle_id: "hya/alpha".into(),
            source_path: "prompts/lead.md".into(),
        })
    );

    // 3. Unknown bundle collections.
    for field in ["files", "helpers", "dependencies", "imports"] {
        let mut doc = base.clone();
        doc[field] = serde_json::json!([]);
        let bytes = rehash_bundle(&mut doc);
        assert!(matches!(
            PreparedCatalog::decode(&bytes, &sha256_hex(&bytes)),
            Err(BundleError::PreparedDecode { .. })
        ));
    }

    // 4. Noncanonical provenance path and reversed can_spawn vector.
    let skill = prepare_package(skill_source("resources/skills/docs.md")).expect("skill");
    let mut sdoc: serde_json::Value = serde_json::from_slice(skill.bytes()).expect("JSON");
    sdoc["skills"][0]["source_path"] = serde_json::json!("resources/./skills/docs.md");
    let bytes = rehash_bundle(&mut sdoc);
    assert_eq!(
        PreparedCatalog::decode(&bytes, &sha256_hex(&bytes)).err(),
        Some(BundleError::NonCanonicalPreparedCatalog)
    );

    let spawn = prepare_package(bundle_source!("spawn-order",
        "bundle.yaml" => "kind: Bundle\nschema_version: 2\nidentity: { id: hya/spawn-order, version: 1.0.0, publisher: hya }\nagents: [{ id: lead, role: main, can_spawn: [beta, alpha] }]\n",
    ))
    .expect("spawn");
    let mut spdoc: serde_json::Value = serde_json::from_slice(spawn.bytes()).expect("JSON");
    spdoc["agents"][0]["can_spawn"]
        .as_array_mut()
        .unwrap()
        .reverse();
    let bytes = rehash_bundle(&mut spdoc);
    assert_eq!(
        PreparedCatalog::decode(&bytes, &sha256_hex(&bytes)).err(),
        Some(BundleError::NonCanonicalPreparedCatalog)
    );
}

fn prepared_decode_revalidates_resource_and_hook_references() {
    let prepared =
        prepare_package(agent_source("alpha", "hya/alpha", "alpha", false)).expect("prep");
    let base: serde_json::Value = serde_json::from_slice(prepared.bytes()).expect("JSON");

    // Unknown resource_view allow target.
    let mut doc = base.clone();
    doc["agents"][0]["resource_view"]["allow"] =
        serde_json::json!(["bundle:hya/alpha/skill/missing"]);
    let bytes = rehash_bundle(&mut doc);
    assert_eq!(
        PreparedCatalog::decode(&bytes, &sha256_hex(&bytes)).err(),
        Some(BundleError::UnknownResourceReference {
            bundle_id: "hya/alpha".into(),
            kind: "resource".into(),
            reference: "bundle:hya/alpha/skill/missing".into(),
        })
    );

    // Harness-prefixed hook refs in hook_refs and resource_view.
    for raw_ref in [
        "harness:hook/event",
        "harness:hook/tool.execute.before",
        "harness:hook/tool.execute.after",
        "harness:hook/unknown",
        "harness:hook/",
        "harness:hook",
    ] {
        let mut doc = base.clone();
        doc["agents"][0]["hook_refs"] = serde_json::json!([raw_ref]);
        let bytes = rehash_bundle(&mut doc);
        assert_eq!(
            PreparedCatalog::decode(&bytes, &sha256_hex(&bytes)).err(),
            Some(BundleError::UnknownResourceReference {
                bundle_id: "hya/alpha".into(),
                kind: "resource".into(),
                reference: raw_ref.into(),
            })
        );
    }
    let mut doc = base;
    doc["agents"][0]["resource_view"]["allow"] = serde_json::json!(["harness:hook/event"]);
    let bytes = rehash_bundle(&mut doc);
    assert_eq!(
        PreparedCatalog::decode(&bytes, &sha256_hex(&bytes)).err(),
        Some(BundleError::UnknownResourceReference {
            bundle_id: "hya/alpha".into(),
            kind: "resource".into(),
            reference: "harness:hook/event".into(),
        })
    );

    // Unreferenced unsupported hook local_id rejected on decode.
    let hook_prep = prepare_package(bundle_source!("prepared-hook",
        "bundle.yaml" => "kind: Bundle\nschema_version: 2\nidentity: { id: hya/prepared-hook, version: 1.0.0, publisher: hya }\nruntime: { kind: js, mode: managed, entry: extensions/runtime.js }\nresources:\n  hooks: [{ id: event, path: extensions/runtime.js }]\nagents: [{ id: lead, role: main }]\n",
        "extensions/runtime.js" => "export const runtime = true;\n",
    ))
    .expect("hook prep");
    let mut hdoc: serde_json::Value = serde_json::from_slice(hook_prep.bytes()).expect("JSON");
    hdoc["hooks"][0]["local_id"] = serde_json::json!("audit");
    hdoc["hooks"][0]["stable_id"] = serde_json::json!("bundle:hya/prepared-hook/hook/audit");
    let bytes = rehash_bundle(&mut hdoc);
    assert_eq!(
        PreparedCatalog::decode(&bytes, &sha256_hex(&bytes)).err(),
        Some(BundleError::UnsupportedBundleFeature {
            bundle_id: "hya/prepared-hook".into(),
            feature: "hook:audit".into(),
        })
    );
}

fn manifest_schemas_prepare_round_trip_and_reject_invalid() {
    let prepared = prepare_package(schema_bundle(Some(
        "schemas:\n  - scheme: kv\n    tool: query\n    writable: true\n  - scheme: db\n    tool: query\n    writable: false\n",
    )))
    .expect("valid schemas");
    let rows = prepared.schemas();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0]
            .schemas
            .iter()
            .map(|s| (s.scheme.as_str(), s.tool.as_str(), s.writable))
            .collect::<Vec<_>>(),
        [("db", "query", false), ("kv", "query", true)]
    );
    assert_eq!(prepared.bundle_schemas("hya/schema-demo").len(), 2);
    assert!(prepared.bundle_schemas("hya/other").is_empty());
    assert_eq!(
        PreparedCatalog::decode(prepared.bytes(), prepared.digest())
            .expect("decode")
            .schemas(),
        rows
    );

    let plain = prepare_package(schema_bundle(None)).expect("plain");
    assert!(plain.schemas().is_empty());
    let plain_doc: serde_json::Value = serde_json::from_slice(plain.bytes()).expect("JSON");
    assert!(plain_doc["schemas"].as_array().is_some_and(Vec::is_empty));
    PreparedCatalog::decode(plain.bytes(), plain.digest()).expect("plain decodes");

    // Missing tool, invalid/internal scheme tokens, duplicate scheme.
    assert!(matches!(
        prepare_package(schema_bundle(Some("schemas:\n  - scheme: db\n    tool: nosuch\n"))),
        Err(BundleError::InvalidManifest { source_name, detail })
            if source_name == "hya/schema-demo" && detail.contains("nosuch") && detail.contains("does not declare")
    ));
    for scheme in ["local", "artifact", "d", "has__sep", "no.dot"] {
        let block = format!("schemas:\n  - scheme: {scheme}\n    tool: query\n");
        assert!(matches!(
            prepare_package(schema_bundle(Some(&block))),
            Err(BundleError::InvalidManifest { source_name, detail })
                if source_name == "hya/schema-demo" && detail.contains(scheme)
        ));
    }
    assert!(matches!(
        prepare_package(schema_bundle(Some(
            "schemas:\n  - scheme: db\n    tool: query\n  - scheme: db\n    tool: query\n    writable: true\n"
        ))),
        Err(BundleError::InvalidManifest { detail, .. }) if detail.contains("more than once")
    ));
}

fn manifest_extensions_process_prepare_round_trip_and_reject_invalid() {
    let prepared = prepare_package(process_bundle(Some(
        "  kind: js\n  mode: process\n  command: [bun, run, extensions/runtime.ts]\n",
    )))
    .expect("valid process");
    let process = prepared
        .bundle_process("hya/process-demo")
        .expect("process emitted");
    assert_eq!(process.kind.as_str(), "bun");
    assert_eq!(process.command, ["bun", "run", "extensions/runtime.ts"]);
    assert!(prepared.bundle_process("hya/other").is_none());
    let decoded = PreparedCatalog::decode(prepared.bytes(), prepared.digest()).expect("decode");
    assert_eq!(decoded.bundle_process("hya/process-demo"), Some(process));

    let plain = prepare_package(process_bundle(None)).expect("plain");
    assert!(plain.bundle_process("hya/process-demo").is_none());
    let doc: serde_json::Value = serde_json::from_slice(plain.bytes()).expect("JSON");
    assert!(doc.get("extensions_process").is_none());
    PreparedCatalog::decode(plain.bytes(), plain.digest()).expect("plain decodes");

    for command in ["[]", "[\"\"]", "[\"bun\", \"\"]"] {
        let block = format!("  kind: js\n  mode: process\n  command: {command}\n");
        assert!(matches!(
            prepare_package(process_bundle(Some(&block))),
            Err(BundleError::InvalidManifest { detail, .. }) if detail.contains("command")
        ));
    }
    assert!(matches!(
        prepare_package(process_bundle(Some(
            "  kind: python\n  command: [python3, server.py]\n"
        ))),
        Err(BundleError::InvalidManifest { .. })
    ));
}

fn manifest_mcp_resources_prepare_round_trip_and_validate_shape() {
    let prepared = prepare_package(mcp_bundle(
        "    - id: vecdb\n      path: mcp/vecdb.json\n    - id: remote\n      path: mcp/remote.json\n",
        &[
            ("mcp/vecdb.json", r#"{"command": ["python3", "vecdb.py"]}"#),
            ("mcp/remote.json", r#"{"url": "https://mcp.example/sse", "timeout_ms": 250}"#),
        ],
    ))
    .expect("valid mcp");
    let bundle = &prepared.bundles()[0];
    let rows: Vec<_> = bundle
        .mcp()
        .iter()
        .map(|r| {
            (
                r.local_id.as_str(),
                r.stable_id.as_str(),
                r.source_path.as_str(),
            )
        })
        .collect();
    assert_eq!(
        rows,
        [
            (
                "remote",
                "bundle:hya/mcp-demo/mcp/remote",
                "mcp/remote.json"
            ),
            ("vecdb", "bundle:hya/mcp-demo/mcp/vecdb", "mcp/vecdb.json"),
        ]
    );
    assert_eq!(
        bundle.mcp()[1].content,
        r#"{"command": ["python3", "vecdb.py"]}"#
    );
    assert_eq!(
        PreparedCatalog::decode(prepared.bytes(), prepared.digest())
            .expect("decode")
            .bundles()[0]
            .mcp(),
        bundle.mcp()
    );

    assert_eq!(
        prepare_package(mcp_bundle(
            "    - id: vecdb\n      path: mcp/vecdb.json\n",
            &[]
        ))
        .err(),
        Some(BundleError::MissingReference {
            bundle_id: "hya/mcp-demo".into(),
            path: "mcp/vecdb.json".into(),
        })
    );
    for content in [
        "command: python3",
        r#"{"env": {}}"#,
        r#"{"command": []}"#,
        r#"{"command": ["python3", ""]}"#,
        r#"{"command": ["x"], "args": [1]}"#,
        r#"{"command": "python3"}"#,
    ] {
        assert!(matches!(
            prepare_package(mcp_bundle(
                "    - id: vecdb\n      path: mcp/vecdb.json\n",
                &[("mcp/vecdb.json", content)],
            )),
            Err(BundleError::InvalidManifest { detail, .. }) if detail.contains("mcp/vecdb.json")
        ));
    }
}

fn manifest_self_check_prepares_with_default_timeout_and_rejects_invalid() {
    let prepared = prepare_package(bundle_source!("self-check",
        "bundle.yaml" => "kind: Bundle\nschema_version: 2\nidentity: { id: acme/check, version: 1.0.0, publisher: acme }\ncheck: { command: [echo, ok] }\n",
    ))
    .expect("valid self-check");
    let check = prepared.bundles()[0].check().expect("check present");
    assert_eq!(check.command, ["echo", "ok"]);
    assert_eq!(check.timeout_secs, 120);

    for check in ["{ command: [] }", "{ command: [echo], timeout_secs: 601 }"] {
        let src = bundle_source!("invalid-check",
            "bundle.yaml" => format!(
                "kind: Bundle\nschema_version: 2\nidentity: {{ id: acme/check, version: 1.0.0, publisher: acme }}\ncheck: {check}\n"
            ),
        );
        assert!(matches!(
            prepare_package(src),
            Err(BundleError::InvalidManifest { detail, .. }) if detail.contains("check.")
        ));
    }
}

fn single_markdown_bundle_filename_markers_and_explicit_prompt() {
    let markers = "kind: Bundle\nschema_version: 2\nidentity:\n  id: hya/markdown\n  version: 1.0.0\n  publisher: hya\nagents:\n  - id: markdown-lead\n    role: main";
    let md = |fm: &str, name: &str| {
        prepare_package(bundle_source!("markdown",
            name => format!("---\n{fm}\n---\nYou are the Markdown lead.\n"),
        ))
    };

    let valid = md(markers, "bundle.hya.md").expect("valid markdown");
    assert_eq!(
        valid.bundles()[0].agents()[0].prompt.as_deref(),
        Some("You are the Markdown lead.")
    );
    assert!(matches!(
        md(markers, "agent.md"),
        Err(BundleError::UnsupportedSource { .. })
    ));
    assert!(matches!(
        md(&format!("api_version: hya.agent-bundle/v1\n{markers}"), "bundle.hya.md"),
        Err(BundleError::InvalidManifest { detail, .. }) if detail.contains("api_version")
    ));
    assert!(matches!(
        md(
            &markers.replace("kind: Bundle\nschema_version: 2\n", ""),
            "bundle.hya.md"
        ),
        Err(BundleError::InvalidManifest { .. })
    ));

    // Empty body alongside explicit `prompt:` file uses the named file.
    let explicit = prepare_package(bundle_source!("markdown-explicit",
        "bundle.hya.md" => "---\nkind: Bundle\nschema_version: 2\nidentity: { id: hya/markdown-explicit-prompt, version: 1.0.0, publisher: hya }\nagents: [{ id: markdown-alpha, role: main, prompt: prompts/alpha.md }]\n---\n\n",
        "prompts/alpha.md" => "Alpha prompt.",
    ))
    .expect("explicit prompt");
    let agent = &explicit.bundles()[0].agents()[0];
    assert_eq!(agent.id.as_str(), "markdown-alpha");
    assert_eq!(agent.prompt.as_deref(), Some("Alpha prompt."));
    assert_eq!(agent.prompt_source.as_deref(), Some("prompts/alpha.md"));
}

fn agent_set_determinism_private_flag_and_rejections() {
    let src = |agents: &str, extra: &str| {
        bundle_source!("agent-set",
            "bundle.yaml" => format!(
                "kind: Bundle\nschema_version: 2\nidentity: {{ id: acme/team, version: 1.0.0, publisher: acme }}\nagents: {agents}\n{extra}\n"
            ),
        )
    };

    let first = src(
        "[{id: beta, role: subagent}, {id: alpha, role: main, can_spawn: [beta, external, beta]}]",
        "",
    );
    let second = src(
        "[{id: alpha, role: main, can_spawn: [external, beta]}, {id: beta, role: subagent}]",
        "",
    );
    let prepared = prepare_package(first.clone()).expect("first");
    assert_eq!(
        prepared.bytes(),
        prepare_package(second).expect("second").bytes()
    );
    let pkg = closure_archive(&first);
    assert_eq!(pkg, closure_archive(&first));
    let inspected = inspect_public_package(&pkg).expect("inspect");
    assert_eq!(prepared.bytes(), inspected.bytes());
    let decoded = PreparedCatalog::decode(inspected.bytes(), inspected.digest()).expect("decode");
    let catalog = BundleCatalog::from_verified_catalogs(&[&decoded]).expect("catalog");
    for id in ["alpha", "beta"] {
        assert_eq!(
            catalog.resolve_agent(id),
            catalog.resolve_agent(&format!("bundle:acme/team/agent/{id}"))
        );
    }
    assert!(catalog.semantic_identity_v1().is_some());

    // Private flag defaults to public and round-trips through packages.
    let pub_prep = prepare_package(src("[{id: worker, role: subagent}]", "")).expect("pub");
    assert!(!pub_prep.bundles()[0].agents()[0].private);
    assert_eq!(
        pub_prep.bytes(),
        prepare_package(src("[{id: worker, role: subagent, private: false}]", ""))
            .expect("pub2")
            .bytes()
    );
    let priv_src = src("[{id: worker, role: subagent, private: true}]", "");
    let priv_prep = prepare_package(priv_src.clone()).expect("priv");
    assert_ne!(pub_prep.digest(), priv_prep.digest());
    let priv_ins = inspect_public_package(&closure_archive(&priv_src)).expect("ins");
    assert!(
        PreparedCatalog::decode(priv_ins.bytes(), priv_ins.digest())
            .expect("dec")
            .bundles()[0]
            .agents()[0]
            .private
    );

    for (agents, extra) in [
        ("[{id: same, role: main}, {id: same, role: subagent}]", ""),
        (
            "[{id: member, role: main}]",
            "workflow: {id: demo, path: demo.md}",
        ),
        ("[{id: member, role: main, harness_access: full}]", ""),
        ("[{id: member, role: main, prompt: missing.md}]", ""),
        ("[{id: worker, role: subagent, private: wrong}]", ""),
    ] {
        assert!(
            prepare_package(src(agents, extra)).is_err(),
            "{agents} / {extra}"
        );
    }
}

/// A top-level `channels:` is rejected by name, in a source and in a
/// prepared document an older build wrote; templates are plain
/// `channels/<id>.yaml` assets.
fn removed_channels_key_is_rejected_and_templates_are_assets() {
    let manifest = "kind: Bundle\nschema_version: 2\nidentity: { id: acme/team, version: 1.0.0, publisher: acme }\nchannels:\n  - { id: unit, kind: unit, participants: [{ kind: role, role: unit_leader }], capabilities: [send], scope: unit, retention: team_session }\n";
    let removed = prepare_package(bundle_source!("channels",
        "bundle.yaml" => manifest.as_bytes().to_vec(),
    ))
    .unwrap_err();
    assert!(
        matches!(&removed, BundleError::RemovedManifestKey { key, .. } if key == "channels"),
        "{removed:?}"
    );
    assert!(
        removed.to_string().contains("channels/<id>.yaml"),
        "{removed}"
    );

    let assets = prepare_package(bundle_source!("channels",
        "bundle.yaml" => "kind: Bundle\nschema_version: 2\nidentity: { id: acme/team, version: 1.0.0, publisher: acme }\nassets: [{ id: unit, path: channels/unit.yaml }]\n",
        "channels/unit.yaml" => "id: unit\nkind: unit\n",
    ))
    .expect("a template is an ordinary asset");
    let mut doc: serde_json::Value = serde_json::from_slice(assets.bytes()).expect("JSON");
    assert_eq!(doc["extensions"][0]["source_path"], "channels/unit.yaml");
    assert!(doc.get("channels").is_none());

    // A prepared document written before the move carries `channels`.
    doc["channels"] = serde_json::json!([{ "id": "unit", "kind": "unit" }]);
    let old = rehash_bundle(&mut doc);
    let stale = PreparedCatalog::decode(&old, &sha256_hex(&old)).unwrap_err();
    assert!(
        matches!(&stale, BundleError::RemovedManifestKey { key, source_name, .. }
            if key == "channels" && source_name == "acme/team"),
        "{stale:?}"
    );
    assert!(stale.to_string().contains("reinstall"), "{stale}");
}

fn manifest_fields_advertise_timeout_handoff_and_legacy_bytes_parity() {
    // Existing prepared catalog bytes & digest decode compatibly.
    let legacy_bytes = include_bytes!("../../fixtures/bundle/legacy_manifest.json");
    let legacy_dec = PreparedCatalog::decode(
        legacy_bytes,
        "41c28edcba6fd369c85908753a8c88ef73fa1b241e6b356b1df6d760044b1bda",
    )
    .expect("legacy prepared catalog decodes");
    assert_eq!(legacy_dec.bundles()[0].identity().id, "acme/legacy");

    // Default `advertise: []` and `handoff: model` normalize to identical prepared bytes.
    let baseline = prepare_package(legacy_fields_source("", "")).expect("v2 process");
    let dec = PreparedCatalog::decode(baseline.bytes(), baseline.digest()).expect("v2 dec");
    assert!(dec.bundles()[0].agents()[0].advertise.is_empty());
    assert_eq!(
        dec.bundle_process("acme/legacy").expect("proc").timeout_ms,
        None
    );
    assert_eq!(dec.bundles()[0].agents()[0].handoff, HandoffPolicy::Model);
    assert_eq!(
        baseline.bytes(),
        prepare_package(legacy_fields_source(", advertise: []", ""))
            .expect("empty adv")
            .bytes()
    );
    assert_eq!(
        baseline.bytes(),
        prepare_package(legacy_fields_source(", handoff: model", ""))
            .expect("model handoff")
            .bytes()
    );

    // Valid advertise, timeout_ms bounds, and deterministic handoff round-trip.
    for timeout in [1000, 3_600_000] {
        let prep = prepare_package(legacy_fields_source(
            ", advertise: [read, bash, read], handoff: deterministic",
            &format!(", timeout_ms: {timeout}"),
        ))
        .expect("valid fields");
        let dec = PreparedCatalog::decode(prep.bytes(), prep.digest()).expect("decode");
        assert_eq!(dec.bundles()[0].agents()[0].advertise, ["bash", "read"]);
        assert_eq!(
            dec.bundles()[0].agents()[0].handoff,
            HandoffPolicy::Deterministic
        );
        assert_eq!(
            dec.bundle_process("acme/legacy").expect("proc").timeout_ms,
            Some(timeout)
        );
        assert_eq!(dec.bytes(), prep.bytes());
    }

    // Rejections for invalid timeout_ms, advertise, and handoff.
    for val in ["0", "999", "3600001", "-1", "1.5", "'1000'", "[]"] {
        let err = prepare_package(legacy_fields_source("", &format!(", timeout_ms: {val}")))
            .expect_err("bad timeout");
        assert!(
            matches!(err, BundleError::InvalidManifest { .. })
                && err.to_string().contains("timeout_ms")
        );
    }
    for val in ["bash", "{}", "[{}]", "[[]]", "[1]", "[true]"] {
        let err = prepare_package(legacy_fields_source(&format!(", advertise: {val}"), ""))
            .expect_err("bad advertise");
        assert!(
            matches!(err, BundleError::InvalidManifest { .. })
                && err.to_string().contains("advertise")
        );
    }
    for val in ["summarizer", "Deterministic", "''", "[]", "1"] {
        let err = prepare_package(legacy_fields_source(&format!(", handoff: {val}"), ""))
            .expect_err("bad handoff");
        assert!(
            matches!(err, BundleError::InvalidManifest { .. })
                && err.to_string().contains("handoff")
        );
    }
}

fn process_resources_executables_libraries_and_support_files_round_trip() {
    // 1. Process hooks + declared support assets.
    let proc_src = bundle_source!("process",
        "bundle.yaml" => "kind: Bundle\nschema_version: 2\nidentity: { id: acme/process, version: 1.0.0, publisher: acme }\nruntime: { kind: js, mode: process, command: [python3, '${BUNDLE_ROOT}/runtime.py'] }\nassets: [{ id: runtime, path: runtime.py }]\nresources:\n  tools: [{ id: echo, path: declarations.json }]\n  hooks:\n    - { id: 'hya/goal:evaluate', path: declarations.json }\n    - { id: message.user.before, path: declarations.json }\n",
        "runtime.py" => "print('fixture')\n",
        "declarations.json" => "{}",
    );
    let prep = prepare_package(proc_src.clone()).expect("process closure");
    assert_eq!(prep.bundles()[0].extensions().len(), 1);
    assert_eq!(prep.bundles()[0].hooks().len(), 2);
    PreparedCatalog::decode(prep.bytes(), prep.digest()).expect("decode");
    package_closure(&proc_src).expect("package");
    // The legacy core goal and loop hook names are gone; their bundles
    // declare `hya/goal:evaluate` and `hya/loop:*` points instead.
    for (hooks, accepted) in [
        (
            "hooks: [{ id: message.user.before, path: declarations.json }]",
            true,
        ),
        (
            "hooks: [{ id: goal.evaluate, path: declarations.json }]",
            false,
        ),
        (
            "hooks: [{ id: loop.verifier, path: declarations.json }]",
            false,
        ),
        (
            "hooks: [{ id: loop.planner, path: declarations.json }]",
            false,
        ),
        (
            "hooks: [{ id: loop.should_stop, path: declarations.json }]",
            false,
        ),
    ] {
        let manifest = format!(
            "kind: Bundle\nschema_version: 2\nidentity: {{ id: acme/process, version: 1.0.0, publisher: acme }}\nruntime: {{ kind: js, mode: process, command: [python3, runtime.py] }}\nassets: [{{ id: runtime, path: runtime.py }}]\nresources:\n  {hooks}\n"
        );
        let prepared = prepare_package(bundle_source!("legacy-hook",
            "bundle.yaml" => manifest,
            "runtime.py" => "print('fixture')\n",
            "declarations.json" => "{}",
        ));
        assert_eq!(prepared.is_ok(), accepted, "{hooks}: {:?}", prepared.err());
    }

    // 2. Inert static support assets without process.
    let orphan = prepare_package(bundle_source!("orphan",
        "bundle.yaml" => "kind: Bundle\nschema_version: 2\nidentity: { id: acme/orphan, version: 1.0.0, publisher: acme }\nassets: [{ id: orphan, path: orphan.py }]\n",
        "orphan.py" => "print('unused')\n",
    ))
    .expect("inert support file");
    assert!(orphan.process_extensions().is_empty() && orphan.bundles()[0].tools().is_empty());
    assert_eq!(orphan.bundles()[0].extensions()[0].source_path, "orphan.py");

    // 3. Standalone native library via `runtime: { kind: native, library: ... }` round-trip.
    let dylib = vec![0xcf, 0xfa, 0xed, 0xfe, 0, 0xff, 0x80];
    let lib_src = bundle_source!("native-lib",
        "bundle.yaml" => "kind: Bundle\nschema_version: 2\nidentity: { id: hya/network-tools, version: 1.0.0, publisher: hya }\nruntime: { kind: native, abi_version: 3, library: native/libhya_network_tools.dylib }\n",
        "native/libhya_network_tools.dylib" => dylib.clone(),
    );
    let lib_prep = prepare_package(lib_src.clone()).expect("native lib");
    assert!(lib_prep.process_extensions().is_empty());
    assert!(
        lib_prep.bundles()[0].extensions()[0]
            .stable_id
            .contains("/library/runtime")
    );
    assert_eq!(
        lib_prep.bundles()[0].extensions()[0]
            .source_bytes()
            .expect("bytes"),
        dylib
    );
    assert_eq!(
        inspect_public_package(&closure_archive(&lib_src))
            .expect("ins")
            .bytes(),
        lib_prep.bytes()
    );
}

fn library_and_process_extensions_sort_by_local_id_and_admit_router_hooks() {
    let src = bundle_source!("lib-order",
        "bundle.yaml" => "kind: Bundle\nschema_version: 2\nidentity: { id: hya/network-tools, version: 1.0.0, publisher: hya }\nruntime: { kind: native, abi_version: 3, library: native/libhya_network_tools.so }\nassets: [{ id: types, path: types.bin }]\n",
        "types.bin" => "{}",
        "native/libhya_network_tools.so" => vec![0, 0xff, 0x80],
    );
    let prep = prepare_package(src.clone()).expect("prep lib+ext");
    assert_eq!(
        prep.bundles()[0]
            .extensions()
            .iter()
            .map(|r| r.local_id.as_str())
            .collect::<Vec<_>>(),
        ["runtime", "types"],
    );
    assert_eq!(
        inspect_public_package(&closure_archive(&src))
            .expect("ins")
            .bytes(),
        prep.bytes()
    );

    // Process-backed plugins may declare chat.params and model.fallback; bare static bundles reject them.
    let router_src = |runtime: &str| {
        bundle_source!("router",
            "bundle.yaml" => format!(
                "kind: Bundle\nschema_version: 2\nidentity: {{ id: acme/router, version: 1.0.0, publisher: acme }}\n{runtime}resources:\n  hooks:\n    - {{ id: chat.params, path: runtime.js }}\n    - {{ id: model.fallback, path: runtime.js }}\n"
            ),
            "runtime.js" => "export default {}\n",
        )
    };
    let ok = prepare_package(router_src(
        "runtime: { kind: js, mode: process, entry: runtime.js, command: [bun, '${BUNDLE_ROOT}/runtime.js'] }\n",
    ))
    .expect("process router");
    assert_eq!(
        ok.bundles()[0]
            .hooks()
            .iter()
            .map(|h| h.local_id.as_str())
            .collect::<Vec<_>>(),
        ["chat.params", "model.fallback"]
    );
    assert!(prepare_package(router_src("")).is_err());
}

fn tui_manifest_validation_canonicalization_and_compatibility() {
    let tui_src = |tui: &str, entry_path: &str| {
        let runtime_line = if entry_path.ends_with(".ts") || entry_path.ends_with(".js") {
            format!(
                "runtime: {{ kind: js, mode: process, entry: {entry_path}, command: [bun, run, '{entry_path}'] }}\n"
            )
        } else {
            format!(
                "runtime: {{ kind: js, mode: process, command: [bun, run, '{entry_path}'] }}\nassets: [{{ id: entry, path: {entry_path} }}]\n"
            )
        };
        let manifest = format!(
            "kind: Bundle\nschema_version: 2\nidentity: {{ id: hya/tui-test, version: 1.0.0, publisher: hya }}\nagents: [{{ id: tui-test, role: main, prompt: prompts/lead.md }}]\n{runtime_line}tui:\n{tui}"
        );
        bundle_source!("tui-test",
            "bundle.yaml" => manifest,
            "prompts/lead.md" => "TUI agent\n",
            entry_path => "export default {};",
        )
    };
    let block = |entry: &str, sdk: &str, perms: &str| {
        format!("  api_version: 2\n  entry: {entry}\n  sdk: {sdk}\n  permissions: {perms}\n")
    };

    // Absent tui section remains compatible.
    assert!(
        prepare_package(tui_src("", "entry.ts"))
            .expect("no tui")
            .bundles()[0]
            .tui()
            .is_none()
    );

    // Supported SDK v2 versions + canonicalization of entry path & sorted v2 permissions.
    for sdk in ["2.0", "2.0.0", "2.1.3"] {
        let prep = prepare_package(tui_src(
            &block(
                "./entry.ts",
                sdk,
                "[tui.transcript.embed, tui.render, tui.panel, tui.bundle_api, tui.extension_state.read]",
            ),
            "entry.ts",
        ))
        .expect("valid tui");
        let tui = prep.bundles()[0].tui().expect("tui present");
        assert_eq!(tui.api_version, 2);
        assert_eq!(tui.entry, "entry.ts");
        assert_eq!(
            tui.permissions,
            [
                "tui.bundle_api",
                "tui.extension_state.read",
                "tui.panel",
                "tui.render",
                "tui.transcript.embed",
            ]
        );
    }

    // Hybrid native + TUI v2 bundle prepares cleanly with both native runtime and TUI assets.
    let hybrid = prepare_package(bundle_source!("hybrid-native-tui",
        "bundle.yaml" => concat!(
            "kind: Bundle\n",
            "schema_version: 2\n",
            "identity: { id: hya/hybrid-tui, version: 1.0.0, publisher: hya }\n",
            "runtime:\n",
            "  kind: native\n",
            "  abi_version: 3\n",
            "  capabilities: [tools, apis]\n",
            "assets:\n",
            "  - { id: tui-main, path: tui/main.ts }\n",
            "tui:\n",
            "  api_version: 2\n",
            "  entry: tui/main.ts\n",
            "  sdk: \"2.0.0\"\n",
            "  permissions: [tui.panel, tui.bundle_api, tui.extension_state.read, tui.transcript.embed]\n",
        )
        .as_bytes(),
        "tui/main.ts" => "export default {};",
    ))
    .expect("hybrid native + tui bundle prepares");
    let hybrid_bundle = &hybrid.bundles()[0];
    assert!(hybrid_bundle.tui().is_some());
    assert_eq!(hybrid_bundle.tui().unwrap().api_version, 2);
    assert!(
        hybrid_bundle
            .extensions()
            .iter()
            .any(|res| res.source_path == "tui/main.ts" && res.binary_base64.is_none())
    );

    // Invalid api_version, sdk, entry, and permissions.
    for (tui, file, needle) in [
        (
            block("entry.ts", "2.0.0", "[]").replacen("api_version: 2", "api_version: 1", 1),
            "entry.ts",
            "tui.",
        ),
        (block("entry.ts", "1.0", "[]"), "entry.ts", "tui."),
        (block("missing.ts", "2.0", "[]"), "entry.ts", "tui.entry"),
        (block("entry.txt", "2.0", "[]"), "entry.txt", "tui.entry"),
        (block("entry.ts", "2.0", "[]"), "other.ts", "tui.entry"),
        (
            block("entry.ts", "2.0", "[tui.unknown]"),
            "entry.ts",
            "tui.permissions",
        ),
        (
            block("entry.ts", "2.0", "[tui.panel, tui.panel]"),
            "entry.ts",
            "tui.permissions",
        ),
    ] {
        assert!(matches!(
            prepare_package(tui_src(&tui, file)),
            Err(BundleError::InvalidManifest { detail, .. }) if detail.contains(needle)
        ));
    }
}

fn resolves_hya_and_legacy_backend_version_references_in_bundle_source() {
    for reference in ["hya", "backend"] {
        let prepared = prepare_package(bundle_source!("version-reference",
            "bundle.yaml" => format!(
                "kind: Bundle\nschema_version: 2\nversion_ref: {reference}\nidentity:\n  id: hya/version-reference\n  version: 0.0.0\n  publisher: hya\n"
            ),
        ))
        .expect("version reference resolves");
        assert_eq!(prepared.bundles()[0].identity().version, VERSION);
    }
}

fn streaming_prepared_bundle_digest_and_manifest_stripping_parity() {
    fn reference_bundle_digest(bundle: &hya_backend::bundle::Bundle) -> String {
        let mut value = serde_json::to_value(bundle).expect("to_value");
        value.as_object_mut().expect("object").remove("digest");
        let bytes = serde_json::to_vec(&value).expect("to_vec");
        hya_backend::bundle::validation::digest_bytes(&bytes)
    }

    let plain = prepare_package(bundle_source!("plain",
        "bundle.yaml" => "kind: Bundle\nschema_version: 2\nidentity: { id: test/plain, version: 1.0.0, publisher: test }\n",
    ))
    .expect("prepare plain");
    assert_eq!(
        plain.bundles()[0].digest(),
        reference_bundle_digest(&plain.bundles()[0])
    );

    let with_cli = prepare_package(bundle_source!("with-cli",
        "bundle.yaml" => "kind: Bundle\nschema_version: 2\nidentity: { id: test/cli, version: 1.0.0, publisher: test }\nruntime:\n  kind: native\n  abi_version: 3\n  library: native/libdemo.so\n  capabilities: [apis]\ncli:\n  - name: demo-cmd\n    about: Demo command.\n    api: status\n",
        "native/libdemo.so" => "\x7fELFdemo-bytes",
    ))
    .expect("prepare with cli");
    assert_eq!(
        with_cli.bundles()[0].digest(),
        reference_bundle_digest(&with_cli.bundles()[0])
    );

    let stripped = hya_backend::bundle::without_native_library_payload(&with_cli.bundles()[0]);
    assert_eq!(
        hya_backend::bundle::native_library_identity(&stripped),
        Some((
            "native/libdemo.so",
            with_cli.bundles()[0].extensions()[0].digest.as_str()
        ))
    );
    assert!(stripped.extensions()[0].binary_base64.is_none());
    let catalog = PreparedCatalog::from_verified_manifest_bundle(
        stripped,
        with_cli.digest().to_owned(),
        hya_backend::bundle::TrustTier::Official,
    )
    .expect("manifest-only catalog");
    assert_eq!(catalog.digest(), with_cli.digest());
    assert!(catalog.bytes().is_empty());
}
