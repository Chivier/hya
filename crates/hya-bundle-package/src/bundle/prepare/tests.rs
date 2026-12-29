#![allow(clippy::expect_used, clippy::unwrap_used)]

#[path = "../../../../../tests/fixtures/bundle_source.rs"]
mod bundle_source;
use bundle_source::{assert_invalid_manifest, bundle_source};

use crate::bundle::{
    AgentRole, BundleCatalog, BundleError, BundleSource, ExportKind, PreparedCatalog,
    PreparedJsRuntimeMode, PreparedNativeCapability, PreparedProcessKind, PreparedRuntimeKind,
    SourceFile,
};

use crate::bundle::prepare::{package_closure, prepare_package};

#[test]
fn v2_runtimes_descriptors_and_overrides_prepare_and_round_trip() -> Result<(), BundleError> {
    standardized_v2_js_process_bundle_prepares_and_round_trips()?;
    native_bundle_does_not_require_declaring_native_rust_sources()?;
    providers_capability_round_trips_through_prepare()?;
    js_process_providers_capability_validation_and_round_trip()?;
    read_directory_skips_node_modules_including_symlinks()?;
    supports_managed_js_static_runtime_claude_agent_md_and_multi_tool_yaml()?;
    supports_overrides_hya_bare_and_strictly_reserves_todo_and_rewrite()?;
    Ok(())
}

#[test]
fn v2_manifest_descriptor_abi_and_legacy_rejections() -> Result<(), BundleError> {
    native_chat_params_scope_requires_the_resource_runtime_reads();
    rejects_legacy_extensions_missing_or_v1_schema_and_invalid_descriptors();
    rejects_exposure_yaml_and_exposure_asset_except_transitional_tool_families()?;
    tool_descriptor_effects_reject_unknown_fields();
    tool_descriptor_view_flags_are_validated();
    stream_permit_hook_resource_is_retired();
    native_abi_is_explicit_and_retired_majors_point_to_migration();
    Ok(())
}

fn native_chat_params_scope_requires_the_resource_runtime_reads() {
    let source = bundle_source!("wrong-hook-resource",
        "bundle.yaml" => r#"kind: Bundle
schema_version: 2
identity: { id: acme/wrong-hook-resource, version: 1.0.0, publisher: acme }
runtime: { kind: native, abi_version: 3, capabilities: [hooks] }
resources:
  hooks: [{ id: session.start, path: hooks.json }]
"#,
        "hooks.json" => r#"{
  "chat_params_scope": "full_history",
  "hooks": [
    {"event":"session.start","handler":{"kind":"native","target":"start"}},
    {"event":"chat.params","handler":{"kind":"native","target":"adjust"}}
  ]
}"#,
    );
    assert_invalid_manifest!(
        prepare_package(source),
        "`chat_params_scope` requires the `chat.params` resource ID"
    );
}

fn standardized_v2_js_process_bundle_prepares_and_round_trips() -> Result<(), BundleError> {
    let source = BundleSource::new(
        "v2-js",
        vec![
            SourceFile::new(
                "bundle.yaml",
                br#"kind: Bundle
schema_version: 2
identity:
  id: acme/v2-js
  version: 1.0.0
  publisher: acme
runtime:
  kind: js
  mode: process
  entry: src/index.ts
  command: [bun, run, '${BUNDLE_ROOT}/src/index.ts']
  timeout_ms: 15000
resources:
  tools:
    - id: search
      path: tools/search.json
  hooks:
    - id: tool.execute.before
      path: hooks/hooks.json
  mcp:
    - id: remote-docs
      path: mcp/remote.json
  commands:
    - id: review
      path: commands/review.md
agents:
  - path: agents/scout.md
apis:
  - id: status
    method: GET
    scope: global
    path: /status
    response_schema: schemas/status.json
assets:
  - id: status-schema
    path: schemas/status.json
"#
                .as_slice(),
            ),
            SourceFile::new("src/index.ts", b"console.log('ok');\n".as_slice()),
            SourceFile::new(
                "tools/search.json",
                br#"{
  "schema_version": 1,
  "name": "search",
  "description": "Search indexed documents.",
  "permission": "read_only",
  "aliases": [{ "name": "find_docs", "visibility": "hidden" }],
  "parameters": { "type": "object", "properties": { "q": { "type": "string" } }, "required": ["q"] },
  "entrypoint": { "js": "src/index.ts#search" }
}"#
                .as_slice(),
            ),
            SourceFile::new(
                "hooks/hooks.json",
                br#"{
  "schema_version": 1,
  "hooks": [
    {
      "event": "tool.execute.before",
      "matcher": "^bash$",
      "handler": { "kind": "rpc", "method": "hook/tool.execute.before" },
      "failure_mode": "fail_closed",
      "timeout_ms": 5000
    }
  ]
}"#
                .as_slice(),
            ),
            SourceFile::new(
                "mcp/remote.json",
                br#"{
  "transport": "http",
  "url": "https://mcp.example.com/v1",
  "headers": { "Authorization": "Bearer ${env:EXAMPLE_TOKEN}" },
  "timeout_ms": 30000
}"#
                .as_slice(),
            ),
            SourceFile::new(
                "commands/review.md",
                b"---\nname: review\ndescription: Review changes\nhints: [diff]\nsubtask: false\n---\nReview $ARGUMENTS\n"
                    .as_slice(),
            ),
            SourceFile::new(
                "agents/scout.md",
                b"---\nid: v2-scout\nrole: subagent\ndescription: Fast scout\nresource_view:\n  allow: [search, remote-docs]\n---\nYou are a fast scout.\n"
                    .as_slice(),
            ),
            SourceFile::new("schemas/status.json", br#"{"type":"object"}"#.as_slice()),
            // Undeclared dev test file must be ignored by deterministic pack.
            SourceFile::new("src/index.test.ts", b"test('x', () => {});\n".as_slice()),
        ],
    );

    let prepared = prepare_package(source.clone())?;
    let [bundle] = prepared.bundles() else {
        panic!("expected single bundle");
    };
    let runtime = bundle.runtime().expect("runtime preserved");
    assert_eq!(runtime.kind, PreparedRuntimeKind::Js);
    assert_eq!(runtime.mode, Some(PreparedJsRuntimeMode::Process));
    assert_eq!(runtime.entry.as_deref(), Some("src/index.ts"));

    let process = prepared
        .bundle_process("acme/v2-js")
        .expect("process derived from runtime");
    assert_eq!(process.kind, PreparedProcessKind::Bun);
    assert_eq!(process.timeout_ms, Some(15_000));

    assert_eq!(bundle.commands().len(), 1);
    assert_eq!(bundle.commands()[0].local_id, "review");
    assert_eq!(
        bundle.commands()[0].stable_id,
        "bundle:acme/v2-js/command/review"
    );

    assert_eq!(bundle.agents().len(), 1);
    assert_eq!(bundle.agents()[0].id.as_str(), "v2-scout");
    assert_eq!(bundle.agents()[0].role, AgentRole::Child);
    assert_eq!(
        bundle.agents()[0].prompt_source.as_deref(),
        Some("agents/scout.md")
    );
    assert_eq!(
        bundle.agents()[0].prompt.as_deref(),
        Some("You are a fast scout.")
    );

    let catalog = BundleCatalog::from_verified_catalogs(&[&prepared])?;
    assert!(
        catalog
            .resolve_resource("acme/v2-js", ExportKind::Command, "review")
            .is_ok()
    );

    // The package closure (commands, assets, entry, descriptors, and agent .md,
    // without undeclared test files) prepares to the same catalog.
    let closure = BundleSource::new("v2-js", package_closure(&source)?);
    assert_eq!(prepare_package(closure)?.digest(), prepared.digest());
    Ok(())
}

fn native_bundle_does_not_require_declaring_native_rust_sources() -> Result<(), BundleError> {
    let source = BundleSource::new(
        "v2-native",
        vec![
            SourceFile::new(
                "bundle.yaml",
                br#"kind: Bundle
schema_version: 2
identity:
  id: acme/native-tools
  version: 1.0.0
  publisher: acme
runtime:
  kind: native
  abi_version: 3
  crate_dir: native
  library: native/libacme_native_tools.so
  capabilities: [tools, hooks]
resources:
  tools:
    - id: fetch
      path: tools/fetch.yaml
  hooks:
    - id: session.start
      path: hooks/hooks.json
"#
                .as_slice(),
            ),
            SourceFile::new(
                "tools/fetch.yaml",
                b"schema_version: 1\nname: fetch\ndescription: Fetch URL\npermission: read_only\nentrypoint:\n  native: fetch\n"
                    .as_slice(),
            ),
            SourceFile::new(
                "hooks/hooks.json",
                br#"{"schema_version":1,"hooks":[{"event":"session.start","handler":{"kind":"native","target":"on_start"}}]}"#
                    .as_slice(),
            ),
            // Source Rust files exist on disk, NOT listed in bundle.yaml.
            SourceFile::new("native/Cargo.toml", b"[package]\nname = \"x\"\n".as_slice()),
            SourceFile::new("native/src/lib.rs", b"pub fn x() {}\n".as_slice()),
            SourceFile::new(
                "native/libacme_native_tools.so",
                vec![0x7f, b'E', b'L', b'F', 0, 1],
            ),
        ],
    );

    let prepared = prepare_package(source.clone())?;
    let [bundle] = prepared.bundles() else {
        panic!("expected single bundle");
    };
    let runtime = bundle.runtime().expect("native runtime");
    assert_eq!(runtime.kind, PreparedRuntimeKind::Native);
    assert_eq!(runtime.abi_version, Some(3));
    assert_eq!(
        runtime.capabilities,
        vec![
            PreparedNativeCapability::Tools,
            PreparedNativeCapability::Hooks,
        ]
    );
    let lib = bundle
        .extensions()
        .iter()
        .find(|res| res.stable_id == "bundle:acme/native-tools/library/runtime")
        .expect("packaged library resource");
    assert_eq!(lib.source_path, "native/libacme_native_tools.so");
    assert_eq!(
        lib.source_bytes().expect("decode binary"),
        vec![0x7f, b'E', b'L', b'F', 0, 1]
    );

    // The package closure strips native/src/lib.rs and native/Cargo.toml cleanly.
    let closure = BundleSource::new("native-tools", package_closure(&source)?);
    assert_eq!(prepare_package(closure)?.digest(), prepared.digest());

    // ABI v2 native bundles may also declare `services` and `drivers` capabilities.
    let driver_source = bundle_source!("native-driver",
        "bundle.yaml" => r#"kind: Bundle
schema_version: 2
identity:
  id: acme/native-driver
  version: 1.0.0
  publisher: acme
runtime:
  kind: native
  abi_version: 3
  crate_dir: native
  capabilities: [drivers, services]
"#,
        "native/Cargo.toml" => "[package]\nname = \"d\"\n",
    );
    let prepared_driver = prepare_package(driver_source)?;
    let driver_rt = prepared_driver.bundles()[0]
        .runtime()
        .expect("driver native runtime");
    assert_eq!(driver_rt.abi_version, Some(3));
    assert_eq!(
        driver_rt.capabilities,
        vec![
            PreparedNativeCapability::Services,
            PreparedNativeCapability::Drivers,
        ]
    );
    Ok(())
}

fn providers_capability_round_trips_through_prepare() -> Result<(), BundleError> {
    let source = bundle_source!("native-provider",
        "bundle.yaml" => r#"kind: Bundle
schema_version: 2
identity:
  id: acme/provider-demo
  version: 1.0.0
  publisher: acme
runtime:
  kind: native
  abi_version: 3
  crate_dir: native
  capabilities: [providers, services]
"#,
        "native/Cargo.toml" => "[package]\nname = \"p\"\n",
    );
    let prepared = prepare_package(source)?;
    let expected = vec![
        PreparedNativeCapability::Services,
        PreparedNativeCapability::Providers,
    ];
    let runtime = prepared.bundles()[0].runtime().expect("native runtime");
    assert_eq!(runtime.capabilities, expected);
    assert_eq!(PreparedNativeCapability::Providers.as_str(), "providers");
    let decoded = PreparedCatalog::decode(prepared.bytes(), prepared.digest())?;
    let decoded_runtime = decoded.bundles()[0].runtime().expect("decoded runtime");
    assert_eq!(decoded_runtime.capabilities, expected);
    Ok(())
}

fn js_process_providers_capability_validation_and_round_trip() -> Result<(), BundleError> {
    let valid = bundle_source!("js-provider",
        "bundle.yaml" => r#"kind: Bundle
schema_version: 2
identity:
  id: acme/js-provider
  version: 0.3.0
  publisher: acme
runtime:
  kind: js
  mode: process
  entry: dist/main.mjs
  command: [bun, run, '${BUNDLE_ROOT}/dist/main.mjs']
  capabilities: [providers]
"#,
        "dist/main.mjs" => "console.error('provider');\n",
    );
    let prepared = prepare_package(valid.clone())?;
    let rt = prepared.bundles()[0].runtime().expect("js runtime");
    assert_eq!(rt.kind, PreparedRuntimeKind::Js);
    assert_eq!(rt.mode, Some(PreparedJsRuntimeMode::Process));
    assert_eq!(rt.capabilities, vec![PreparedNativeCapability::Providers]);
    let decoded = PreparedCatalog::decode(prepared.bytes(), prepared.digest())?;
    assert_eq!(
        decoded.bundles()[0].runtime().unwrap().capabilities,
        vec![PreparedNativeCapability::Providers]
    );
    let closure = BundleSource::new("js-provider", package_closure(&valid)?);
    assert_eq!(prepare_package(closure)?.digest(), prepared.digest());

    // Reject capabilities on managed JS mode.
    let managed_bad = bundle_source!("js-managed-prov",
        "bundle.yaml" => r#"kind: Bundle
schema_version: 2
identity: { id: acme/js-managed-prov, version: 0.1.0, publisher: acme }
runtime:
  kind: js
  mode: managed
  entry: src/index.ts
  capabilities: [providers]
"#,
        "src/index.ts" => "export {};\n",
    );
    assert_invalid_manifest!(prepare_package(managed_bad), "mode: process");

    // Reject capabilities on claude JS mode.
    let claude_bad = bundle_source!("js-claude-prov",
        "bundle.yaml" => r#"kind: Bundle
schema_version: 2
identity: { id: acme/js-claude-prov, version: 0.1.0, publisher: acme }
runtime:
  kind: js
  mode: claude
  command: [bun, run, index.ts]
  capabilities: [providers]
"#,
    );
    assert_invalid_manifest!(prepare_package(claude_bad), "mode: process");

    // Reject non-provider capabilities on kind: js.
    for cap in ["tools", "hooks", "services", "drivers"] {
        let non_prov = bundle_source!("js-bad-cap",
            "bundle.yaml" => format!(
                "kind: Bundle\nschema_version: 2\nidentity: {{ id: acme/js-bad-cap, version: 0.1.0, publisher: acme }}\nruntime:\n  kind: js\n  mode: process\n  command: [bun, run, index.ts]\n  capabilities: [{cap}]\n"
            ),
        );
        assert!(
            matches!(
                prepare_package(non_prov),
                Err(BundleError::InvalidManifest { detail, .. }) if detail.contains("only supports `providers`")
            ),
            "expected rejection for capability {cap}"
        );
    }

    // Reject duplicate capability on kind: js.
    let dup_cap = bundle_source!("js-dup-cap",
        "bundle.yaml" => "kind: Bundle\nschema_version: 2\nidentity: { id: acme/js-dup-cap, version: 0.1.0, publisher: acme }\nruntime:\n  kind: js\n  mode: process\n  command: [bun, run, index.ts]\n  capabilities: [providers, providers]\n",
    );
    assert_invalid_manifest!(prepare_package(dup_cap), "duplicate capability");

    // Reject native-only fields on kind: js.
    let native_field = bundle_source!("js-abi",
        "bundle.yaml" => "kind: Bundle\nschema_version: 2\nidentity: { id: acme/js-abi, version: 0.1.0, publisher: acme }\nruntime:\n  kind: js\n  mode: process\n  abi_version: 3\n  command: [bun, run, index.ts]\n  capabilities: [providers]\n",
    );
    assert_invalid_manifest!(prepare_package(native_field), "native fields");
    Ok(())
}

fn rejects_legacy_extensions_missing_or_v1_schema_and_invalid_descriptors() {
    // 1. Removed `extensions:` block (process / libraries / files / js / rust) rejected with schema_version: 2
    let legacy_extensions = bundle_source!("legacy-extensions",
        "bundle.yaml" => r#"kind: Bundle
schema_version: 2
identity: { id: acme/conflict, version: 1.0.0, publisher: acme }
runtime: { kind: static }
extensions:
  process: { kind: bun, command: [bun, run, index.ts] }
"#,
    );
    assert_invalid_manifest!(
        prepare_package(legacy_extensions),
        "unknown field `extensions`"
    );

    // 2. Missing schema_version and schema_version: 1 both rejected
    let missing_schema = bundle_source!("missing-schema",
        "bundle.yaml" => "kind: Bundle\nidentity: { id: acme/missing, version: 1.0.0, publisher: acme }\n",
    );
    assert_invalid_manifest!(prepare_package(missing_schema), "schema_version: 2");

    let v1_schema = bundle_source!("v1-schema",
        "bundle.yaml" => "kind: Bundle\nschema_version: 1\nidentity: { id: acme/v1, version: 1.0.0, publisher: acme }\n",
    );
    assert_invalid_manifest!(prepare_package(v1_schema), "schema_version `1`");

    // 3. Unsupported schema_version
    let bad_schema = bundle_source!("bad-schema",
        "bundle.yaml" => "kind: Bundle\nschema_version: 99\nidentity: { id: acme/bad, version: 1.0.0, publisher: acme }\n",
    );
    assert_invalid_manifest!(prepare_package(bad_schema), "schema_version");

    // 4. tool.execute.before with fail_open rejected
    let bad_hook = bundle_source!("bad-hook",
        "bundle.yaml" => r#"kind: Bundle
schema_version: 2
identity: { id: acme/bad-hook, version: 1.0.0, publisher: acme }
runtime: { kind: js, mode: process, command: [bun, run, index.ts] }
resources:
  hooks: [{ id: tool.execute.before, path: hooks/hooks.json }]
assets: [{ id: index, path: index.ts }]
"#,
        "index.ts" => "export {}\n",
        "hooks/hooks.json" => r#"{"schema_version":1,"hooks":[{"event":"tool.execute.before","handler":{"kind":"rpc","method":"hook/tool.execute.before"},"failure_mode":"fail_open"}]}"#,
    );
    assert_invalid_manifest!(prepare_package(bad_hook), "fail_closed");

    // 5. MCP declaring both command and url rejected
    let bad_mcp = bundle_source!("bad-mcp",
        "bundle.yaml" => "kind: Bundle\nschema_version: 2\nidentity: { id: acme/bad-mcp, version: 1.0.0, publisher: acme }\nresources:\n  mcp: [{ id: both, path: mcp/both.json }]\n",
        "mcp/both.json" => r#"{"command":["node","srv.js"],"url":"https://example.com"}"#,
    );
    assert_invalid_manifest!(prepare_package(bad_mcp), "not both");

    // 6. Tool descriptor name mismatch rejected
    let bad_tool = bundle_source!("bad-tool",
        "bundle.yaml" => r#"kind: Bundle
schema_version: 2
identity: { id: acme/bad-tool, version: 1.0.0, publisher: acme }
runtime: { kind: js, mode: managed, entry: src/index.ts }
resources:
  tools: [{ id: search, path: tools/search.json }]
"#,
        "src/index.ts" => "export {}\n",
        "tools/search.json" => r#"{"schema_version":1,"name":"other","description":"Mismatch"}"#,
    );
    assert_invalid_manifest!(prepare_package(bad_tool), "declares name");
}

fn rejects_exposure_yaml_and_exposure_asset_except_transitional_tool_families()
-> Result<(), BundleError> {
    let exposure_yaml = b"schema_version: 1\nidentity: acme/bad\nprotected_names: []\ntools: []\n";

    // 1. Undeclared `exposure.yaml` at root rejected.
    let undeclared = bundle_source!("undeclared-exposure",
        "bundle.yaml" => "kind: Bundle\nschema_version: 2\nidentity: { id: acme/bad, version: 1.0.0, publisher: acme }\n",
        "exposure.yaml" => exposure_yaml.as_slice(),
    );
    assert_invalid_manifest!(
        prepare_package(undeclared),
        "exposure.yaml",
        "schema_version 2"
    );

    // 2. Undeclared nested `sub/exposure.yaml` rejected.
    let nested = bundle_source!("nested-exposure",
        "bundle.yaml" => "kind: Bundle\nschema_version: 2\nidentity: { id: acme/bad-nested, version: 1.0.0, publisher: acme }\n",
        "sub/exposure.yaml" => exposure_yaml.as_slice(),
    );
    assert_invalid_manifest!(prepare_package(nested), "exposure.yaml", "schema_version 2");

    // 3. `exposure.yaml` declared under `assets:` rejected (with `id: exposure` or any id).
    for asset_id in ["exposure", "legacy-policy"] {
        let yaml = format!(
            "kind: Bundle\nschema_version: 2\nidentity: {{ id: acme/bad-asset-{asset_id}, version: 1.0.0, publisher: acme }}\nassets:\n  - {{ id: {asset_id}, path: exposure.yaml }}\n"
        );
        let declared = bundle_source!("declared-exposure",
            "bundle.yaml" => yaml,
            "exposure.yaml" => exposure_yaml.as_slice(),
        );
        assert_invalid_manifest!(
            prepare_package(declared),
            "exposure.yaml",
            "schema_version 2"
        );
    }

    // 4. `assets:` declaring `id: exposure` or alias `exposure` on another filename rejected.
    let by_id = bundle_source!("exposure-asset-id",
        "bundle.yaml" => "kind: Bundle\nschema_version: 2\nidentity: { id: acme/bad-id, version: 1.0.0, publisher: acme }\nassets:\n  - { id: exposure, path: policy.yaml }\n",
        "policy.yaml" => exposure_yaml.as_slice(),
    );
    assert_invalid_manifest!(prepare_package(by_id), "exposure", "schema_version 2");

    let by_alias = bundle_source!("exposure-asset-alias",
        "bundle.yaml" => "kind: Bundle\nschema_version: 2\nidentity: { id: acme/bad-alias, version: 1.0.0, publisher: acme }\nassets:\n  - { id: policy, path: policy.yaml, aliases: [exposure] }\n",
        "policy.yaml" => exposure_yaml.as_slice(),
    );
    assert_invalid_manifest!(prepare_package(by_alias), "exposure", "schema_version 2");

    // 5. All first-party built-in bundles now use schema_version 2 `resources.tools`;
    // `exposure.yaml` is rejected universally, including for first-party ids.
    let former_id = "hya/extended-tools";
    let manifest = format!(
        "kind: Bundle\nschema_version: 2\nidentity: {{ id: {former_id}, version: 1.0.0, publisher: hya }}\nassets:\n  - {{ id: exposure, path: exposure.yaml }}\n"
    );
    let policy =
        format!("schema_version: 1\nidentity: {former_id}\nprotected_names: []\ntools: []\n");
    assert_invalid_manifest!(
        prepare_package(bundle_source!(former_id,
            "bundle.yaml" => manifest,
            "exposure.yaml" => policy,
        )),
        "exposure.yaml",
        "schema_version 2"
    );
    Ok(())
}

fn tool_descriptor_effects_reject_unknown_fields() {
    let descriptor = serde_json::json!({
        "name": "inspect",
        "description": "Inspect a document",
        "effects": {"effect_class": "read_only", "read_paths": ["/path"]}
    });
    let error = serde_json::from_value::<crate::bundle::prepare::resources::SourceToolDescriptor>(
        descriptor,
    )
    .unwrap_err();
    assert!(error.to_string().contains("unknown field `read_paths`"));
}

fn supports_managed_js_static_runtime_claude_agent_md_and_multi_tool_yaml()
-> Result<(), BundleError> {
    // 1. Managed JS runtime + multi-tool tools.yaml + standalone agent with Claude Code `name:` & default role.
    let managed = bundle_source!("managed-js",
        "bundle.yaml" => r#"kind: Bundle
schema_version: 2
identity: { id: acme/managed, version: 1.0.0, publisher: acme }
runtime:
  kind: js
  mode: managed
  entry: src/index.ts
resources:
  tools:
    - { id: alpha, path: tools/tools.yaml }
    - { id: beta, path: tools/tools.yaml }
agents:
  - path: agents/helper.md
"#,
        "src/index.ts" => "export const alpha = () => {};\n",
        "tools/tools.yaml" => "schema_version: 1\ntools:\n  - name: alpha\n    description: Alpha tool\n    permission: read_only\n    effects: { effect_class: read_only, read_set: [/path] }\n  - name: beta\n    description: Beta tool\n    permission: tool\n",
        "agents/helper.md" => "---\nname: claude-helper\ndescription: Claude-compatible agent\n---\nAssist the user.\n",
    );
    let prepared = prepare_package(managed.clone())?;
    let [bundle] = prepared.bundles() else {
        panic!("one bundle");
    };
    assert_eq!(
        bundle.runtime().unwrap().mode,
        Some(PreparedJsRuntimeMode::Managed)
    );
    assert!(prepared.bundle_process("acme/managed").is_none());
    assert_eq!(bundle.tools().len(), 2);
    assert_eq!(bundle.agents()[0].id.as_str(), "claude-helper");
    assert_eq!(bundle.agents()[0].role, AgentRole::Child);
    let closure = BundleSource::new("managed", package_closure(&managed)?);
    assert_eq!(prepare_package(closure)?.digest(), prepared.digest());

    // 2. Explicit static runtime + stem-derived agent id.
    let static_bundle = bundle_source!("static-rt",
        "bundle.yaml" => r#"kind: Bundle
schema_version: 2
identity: { id: acme/static-rt, version: 1.0.0, publisher: acme }
runtime:
  kind: static
agents:
  - path: agents/reviewer.md
"#,
        "agents/reviewer.md" => "---\ndescription: Code reviewer\n---\nReview carefully.\n",
    );
    let static_prep = prepare_package(static_bundle)?;
    assert_eq!(
        static_prep.bundles()[0].runtime().unwrap().kind,
        PreparedRuntimeKind::Static
    );
    assert_eq!(static_prep.bundles()[0].agents()[0].id.as_str(), "reviewer");
    Ok(())
}

fn supports_overrides_hya_bare_and_strictly_reserves_todo_and_rewrite() -> Result<(), BundleError> {
    // 1. Valid manifest-level and tool-level `overrides: hya/bare` on non-reserved tools (`read`).
    let manifest_override = bundle_source!("override-bare",
        "bundle.yaml" => r#"kind: Bundle
schema_version: 2
identity: { id: acme/custom-read, version: 1.0.0, publisher: acme }
overrides: hya/bare
runtime: { kind: js, mode: managed, entry: src/index.ts }
resources:
  tools:
    - { id: read, path: tools/read.json }
"#,
        "src/index.ts" => "export const read = () => {};\n",
        "tools/read.json" => r#"{"schema_version":1,"name":"read","description":"Custom read"}"#,
    );
    let prepared = prepare_package(manifest_override)?;
    let bundle = &prepared.bundles()[0];
    assert_eq!(bundle.overrides(), Some("hya/bare"));
    let decoded = PreparedCatalog::decode(prepared.bytes(), prepared.digest())?;
    assert_eq!(decoded.bundles()[0].overrides(), Some("hya/bare"));

    // 2. Tool-level and descriptor-level `overrides: hya/bare`.
    let tool_override = bundle_source!("tool-override-bare",
        "bundle.yaml" => r#"kind: Bundle
schema_version: 2
identity: { id: acme/custom-bash, version: 1.0.0, publisher: acme }
runtime: { kind: js, mode: managed, entry: src/index.ts }
resources:
  tools:
    - { id: bash, path: tools/bash.json, overrides: hya/bare }
    - { id: grep, path: tools/grep.json }
"#,
        "src/index.ts" => "export {}\n",
        "tools/bash.json" => r#"{"schema_version":1,"name":"bash","description":"Custom bash"}"#,
        "tools/grep.json" => r#"{"schema_version":1,"name":"grep","description":"Custom grep","overrides":"hya/bare"}"#,
    );
    let tool_prep = prepare_package(tool_override)?;
    assert_eq!(tool_prep.bundles()[0].overrides(), None);
    assert_eq!(
        tool_prep.bundles()[0].tools()[0].overrides.as_deref(),
        Some("hya/bare")
    );
    assert_eq!(
        tool_prep.bundles()[0].tools()[1].overrides.as_deref(),
        Some("hya/bare")
    );

    // 3. Reject overriding reserved `todo` and `rewrite`, and reject aliasing any
    // statically protected tool (`todo`, `rewrite`, `read`) with or without `overrides`.
    for (reserved_id, overrides_line, aliases) in [
        ("todo", "overrides: hya/bare\n", "[]"),
        ("rewrite", "overrides: hya/bare\n", "[]"),
        ("custom", "overrides: hya/bare\n", "[\"todo\"]"),
        ("custom", "overrides: hya/bare\n", "[\"rewrite\"]"),
        ("custom", "overrides: hya/bare\n", "[\"read\"]"),
        ("custom", "", "[\"todo\"]"),
        ("custom", "", "[\"rewrite\"]"),
        ("custom", "", "[\"read\"]"),
    ] {
        let yaml = format!(
            "kind: Bundle\nschema_version: 2\nidentity: {{ id: acme/bad-{reserved_id}, version: 1.0.0, publisher: acme }}\n{overrides_line}runtime: {{ kind: js, mode: managed, entry: src/index.ts }}\nresources:\n  tools:\n    - {{ id: {reserved_id}, path: tools/tool.json, aliases: {aliases} }}\n"
        );
        let desc = format!(
            "{{\"schema_version\":1,\"name\":\"{reserved_id}\",\"description\":\"Forbidden\"}}"
        );
        let bad = bundle_source!("reserved-override",
            "bundle.yaml" => yaml,
            "src/index.ts" => "export {}\n",
            "tools/tool.json" => desc,
        );
        assert!(
            matches!(
                prepare_package(bad),
                Err(BundleError::ReservedToolOverride { .. })
            ),
            "expected ReservedToolOverride for id={reserved_id} aliases={aliases} overrides={overrides_line:?}"
        );
    }

    // 3b. Reject protected tool aliases (`read`, `todo`, `rewrite`) declared in JSON tool descriptors,
    // both as bare strings and detailed alias objects, with or without `overrides: hya/bare`.
    for (desc_aliases, overrides_line) in [
        (r#"["read"]"#, ""),
        (
            r#"[{"name":"read","visibility":"hidden"}]"#,
            "overrides: hya/bare\n",
        ),
        (r#"["todo"]"#, ""),
        (r#"["rewrite"]"#, ""),
    ] {
        let yaml = format!(
            "kind: Bundle\nschema_version: 2\nidentity: {{ id: acme/bad-desc-alias, version: 1.0.0, publisher: acme }}\n{overrides_line}runtime: {{ kind: js, mode: managed, entry: src/index.ts }}\nresources:\n  tools:\n    - {{ id: custom, path: tools/custom.json }}\n"
        );
        let desc = format!(
            r#"{{"schema_version":1,"name":"custom","description":"Forbidden","aliases":{desc_aliases}}}"#
        );
        let bad = bundle_source!("reserved-desc-alias",
            "bundle.yaml" => yaml,
            "src/index.ts" => "export {}\n",
            "tools/custom.json" => desc,
        );
        assert!(
            matches!(
                prepare_package(bad),
                Err(BundleError::ReservedToolOverride { .. })
            ),
            "expected ReservedToolOverride for descriptor aliases={desc_aliases}"
        );
    }

    // 3c. Explicit `mounts` must cover every declared canonical capability (strict binary rule),
    // while tool aliases do not require separate mounts.exports entries.
    let incomplete_mounts = bundle_source!("incomplete-mounts",
        "bundle.yaml" => r#"kind: Bundle
schema_version: 2
identity: { id: acme/incomplete-mounts, version: 1.0.0, publisher: acme }
runtime: { kind: js, mode: managed, entry: src/index.ts }
resources:
  tools:
    - { id: fetch_url, path: tools/fetch.json, aliases: [fetch] }
  skills:
    - { id: guide, path: skills/guide/SKILL.md }
mounts:
  exports:
    - { point: hya.tool/fetch_url, topology: exclusive, mode: scoped }
"#,
        "src/index.ts" => "export {}\n",
        "tools/fetch.json" => r#"{"schema_version":1,"name":"fetch_url","description":"Fetch"}"#,
        "skills/guide/SKILL.md" => "---\nname: guide\ndescription: Guide\n---\nBody\n",
    );
    let err = prepare_package(incomplete_mounts).unwrap_err();
    assert!(
        matches!(&err, BundleError::InvalidManifest { detail, .. } if detail.contains("hya.skill/guide")),
        "expected missing explicit mount error, got {err:?}"
    );

    let complete_mounts = bundle_source!("complete-mounts",
        "bundle.yaml" => r#"kind: Bundle
schema_version: 2
identity: { id: acme/complete-mounts, version: 1.0.0, publisher: acme }
runtime: { kind: js, mode: managed, entry: src/index.ts }
resources:
  tools:
    - { id: fetch_url, path: tools/fetch.json, aliases: [fetch] }
  skills:
    - { id: guide, path: skills/guide/SKILL.md }
mounts:
  exports:
    - { point: hya.tool/fetch_url, topology: exclusive, mode: scoped }
    - { point: hya.skill/guide, topology: exclusive, mode: pure }
"#,
        "src/index.ts" => "export {}\n",
        "tools/fetch.json" => r#"{"schema_version":1,"name":"fetch_url","description":"Fetch"}"#,
        "skills/guide/SKILL.md" => "---\nname: guide\ndescription: Guide\n---\nBody\n",
    );
    let prepared_complete = prepare_package(complete_mounts)?;
    PreparedCatalog::decode(prepared_complete.bytes(), prepared_complete.digest())?;

    // 4. Reject `overrides` on non-tool resources (skills).
    let non_tool = bundle_source!("non-tool-override",
        "bundle.yaml" => r#"kind: Bundle
schema_version: 2
identity: { id: acme/bad-skill, version: 1.0.0, publisher: acme }
resources:
  skills:
    - { id: helper, path: skills/helper.md, overrides: hya/bare }
"#,
        "skills/helper.md" => "# Helper\n",
    );
    assert!(matches!(
        prepare_package(non_tool),
        Err(BundleError::InvalidOverride { .. })
    ));
    Ok(())
}

fn tool_descriptor_view_flags_are_validated() {
    let bundle = |view: &str| {
        bundle_source!("view-flags",
            "bundle.yaml" => "kind: Bundle\nschema_version: 2\nidentity: { id: acme/view-flags, version: 1.0.0, publisher: acme }\nruntime: { kind: native, abi_version: 3, crate_dir: native, capabilities: [tools] }\nresources:\n  tools: [{ id: ping, path: tools/ping.json }]\n",
            "tools/ping.json" => format!(
                r#"{{"name":"ping","description":"Ping.","view":{view},"entrypoint":{{"native":"ping"}}}}"#
            ),
        )
    };
    for ok in [
        r#"{"inject":"always","undeniable":true}"#,
        r#"{"inject":"spawn_rights"}"#,
    ] {
        assert!(prepare_package(bundle(ok)).is_ok(), "{ok}");
    }
    for bad in [r#"{"inject":"sometimes"}"#, r#"{"hidden":true}"#] {
        let err = prepare_package(bundle(bad)).unwrap_err();
        assert!(
            matches!(&err, BundleError::InvalidManifest { detail, .. } if detail.contains("tools/ping.json")),
            "{bad}: {err:?}"
        );
    }
}

fn stream_permit_hook_resource_is_retired() {
    let prepare = |abi_version, point: &str| {
        prepare_package(bundle_source!("stream-hook",
            "bundle.yaml" => format!(
                "kind: Bundle\nschema_version: 2\nidentity: {{ id: acme/stream-hook, version: 1.0.0, publisher: acme }}\nruntime: {{ kind: native, abi_version: {abi_version}, library: hook.so, capabilities: [hooks] }}\nresources:\n  hooks: [{{ id: {point}, path: hook.json }}]\n"
            ),
            "hook.so" => "fixture",
            "hook.json" => "{}",
        ))
    };
    assert!(
        prepare(2, "model.stream.permit")
            .unwrap_err()
            .to_string()
            .contains("native ABI 2 is retired")
    );
    let error = prepare(3, "model.stream.permit").unwrap_err();
    assert!(
        error.to_string().contains("hook:model.stream.permit"),
        "{error}"
    );
    assert!(prepare(3, "session.idle").is_ok());
    assert!(prepare(3, "session.error").is_ok());
    assert!(prepare(3, "acme/stream-hook:custom").is_ok());
    assert!(prepare(3, "unknown.point").is_err());
}

fn native_abi_is_explicit_and_retired_majors_point_to_migration() {
    for major in [Some(1), Some(2), None] {
        let field = major.map_or_else(String::new, |major| format!(", abi_version: {major}"));
        let manifest = format!(
            "kind: Bundle\nschema_version: 2\nidentity: {{ id: acme/legacy, version: 1.0.0, publisher: acme }}\nruntime: {{ kind: native{field} }}\n"
        );
        let error = prepare_package(bundle_source!("legacy",
            "bundle.yaml" => manifest,
        ))
        .unwrap_err()
        .to_string();
        assert!(error.contains("docs/developers/native-abi.md"), "{error}");
        if major.is_some() {
            assert!(error.contains("hya bundle upgrade --all -y"), "{error}");
        } else {
            assert!(
                error.contains("requires explicit runtime.abi_version: 3"),
                "{error}"
            );
        }
    }
}

fn read_directory_skips_node_modules_including_symlinks() -> Result<(), BundleError> {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    std::fs::create_dir_all(root.join("dist")).expect("mkdir dist");
    std::fs::write(
        root.join("bundle.yaml"),
        "kind: Bundle\nschema_version: 2\nidentity: { id: acme/js-prov, version: 0.1.0, publisher: acme }\nruntime: { kind: js, mode: process, entry: dist/main.mjs, command: [bun, run, '${BUNDLE_ROOT}/dist/main.mjs'], capabilities: [providers] }\n",
    )
    .expect("write manifest");
    std::fs::write(root.join("dist/main.mjs"), "export {}\n").expect("write entry");
    std::fs::create_dir_all(root.join("node_modules/.bin")).expect("mkdir node_modules");
    std::fs::write(root.join("node_modules/pkg.js"), "ignored\n").expect("write pkg");
    #[cfg(unix)]
    std::os::unix::fs::symlink("../pkg.js", root.join("node_modules/.bin/ignored-symlink"))
        .expect("symlink");

    let source = BundleSource::read_directory(root)?;
    let paths: Vec<&str> = source.files().iter().map(SourceFile::path).collect();
    assert!(paths.contains(&"bundle.yaml"), "{paths:?}");
    assert!(paths.contains(&"dist/main.mjs"), "{paths:?}");
    assert!(
        !paths.iter().any(|p| p.starts_with("node_modules")),
        "{paths:?}"
    );
    let prepared = prepare_package(source)?;
    assert_eq!(prepared.bundles().len(), 1);
    Ok(())
}

#[test]
fn arrays_without_items_reports_nested_paths() {
    let desc = r#"{"parameters": {"type": "object", "properties": {
        "ok": {"type": "array", "items": {"type": "string"}},
        "bad": {"type": "array"},
        "nested": {"type": "object", "properties": {"xs": {"type": ["array", "null"]}}},
        "any": {"anyOf": [{"type": "array"}, {"type": "string"}]}
    }}}"#;
    let mut got = super::arrays_without_items("tools/t.json", desc);
    got.sort();
    assert_eq!(
        got,
        [
            "parameters.properties.any.anyOf[0]",
            "parameters.properties.bad",
            "parameters.properties.nested.properties.xs",
        ]
    );
    let yaml = "parameters:\n  type: object\n  properties:\n    xs:\n      type: array\n";
    assert_eq!(
        super::arrays_without_items("tools/t.yaml", yaml),
        ["parameters.properties.xs"]
    );
}

#[test]
fn fixture_tool_descriptors_declare_array_items() {
    let root =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/catalogs");
    let mut missing = Vec::new();
    for bundle in std::fs::read_dir(&root).unwrap() {
        let tools = bundle.unwrap().path().join("tools");
        let Ok(entries) = std::fs::read_dir(&tools) else {
            continue;
        };
        for f in entries {
            let p = f.unwrap().path();
            let rel = p.strip_prefix(&root).unwrap().display().to_string();
            let content = std::fs::read_to_string(&p).unwrap();
            for at in super::arrays_without_items(&rel, &content) {
                missing.push(format!("{rel}: {at}"));
            }
        }
    }
    assert!(missing.is_empty(), "{missing:#?}");
}

#[test]
fn bundle_profile_and_services_manifest_validation() -> Result<(), BundleError> {
    let prepare = |extra: &str| {
        prepare_package(bundle_source!("profile-services",
            "bundle.yaml" => format!(
                "kind: Bundle\nschema_version: 2\nidentity: {{ id: acme/bot, version: 1.0.0, publisher: acme }}\nagents: [{{ id: bot-agent, role: main }}]\n{extra}"
            ),
        ))
    };
    let native = "runtime: { kind: native, abi_version: 3, capabilities: [services] }\n";
    let profile = "profile: { name: bot, description: Dedicated bot, default_agent: bot-agent, config: { nested: { b: 2, a: 1 } } }\n";
    let prepared = prepare(&format!(
        "{native}{profile}services: {{ run_in: server }}\n"
    ))?;
    let decoded = PreparedCatalog::decode(prepared.bytes(), prepared.digest())?;
    let bundle = &decoded.bundles()[0];
    assert_eq!(bundle.profile().unwrap().name, "bot");
    assert_eq!(
        bundle.service_run_in(),
        crate::bundle::PreparedServiceRunIn::Server
    );
    assert_eq!(
        prepared.digest(),
        prepare(&format!(
            "{native}{}services: {{ run_in: server }}\n",
            profile.replace("b: 2, a: 1", "a: 1, b: 2")
        ))?
        .digest()
    );
    assert_eq!(
        prepare(native)?.digest(),
        prepare(&format!("{native}services: {{ run_in: all }}\n"))?.digest()
    );
    for invalid in [
        "profile: { name: default }",
        "profile: { name: '../other' }",
        "profile: { name: bot, default_agent: missing }",
        "profile: { name: bot, isolated: true }",
        "profile: { name: bot, config: { nested: [null] } }",
        "services: { run_in: server }",
        "runtime: { kind: native, abi_version: 3 }\nservices: { run_in: server }",
    ] {
        assert!(prepare(invalid).is_err(), "accepted {invalid}");
    }
    Ok(())
}
