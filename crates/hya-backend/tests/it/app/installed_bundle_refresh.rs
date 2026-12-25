//! Integration tests for `hya_backend::app`: installed bundle refresh, generation
//! pinning, schema claims, process tool/hook retention, and config restarts.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use crate::bundle_source::bundle_source;
use std::path::PathBuf;
use std::sync::Arc;

use hya_backend::app::bundle_registry::{
    BundleInstallCandidate, BundleInstallOutcome, BundleRegistry, NamespaceInstallPolicy,
};
use hya_backend::bundle::prepare::prepare_package;
use hya_backend::bundle::{BundleSource, SourceFile};
use hya_backend::engine::{
    EventBus, RuntimeCatalogRefresh, RuntimeRegistry, RuntimeSourceId, SessionEngine,
};
use hya_backend::provider::ProviderRouter;
use hya_backend::store::SessionStore;
use hya_backend::tool::{PermissionPlane, PermissionPolicy, ToolCtx};
use sha2::{Digest, Sha256};
use sqlx::Connection;

fn temp_path(suffix: &str) -> PathBuf {
    crate::common::fixture_path!("hya-installed-bundle-refresh-{nanos}-{pid}-{id}-{suffix}")
}

fn process_tool_ctx(workdir: &std::path::Path) -> ToolCtx {
    let mut ctx = ToolCtx::new(
        workdir.to_path_buf(),
        PermissionPlane::new(PermissionPolicy::default()).0,
        tokio_util::sync::CancellationToken::new(),
    );
    ctx.session = Some(hya_native_v3_wire::domain::SessionId::new());
    ctx
}

async fn install(
    registry: &BundleRegistry,
    source: BundleSource,
    digest_byte: u8,
) -> BundleInstallOutcome {
    let prepared = prepare_package(source).unwrap();
    registry
        .install(
            &[],
            NamespaceInstallPolicy::DenyConflicts,
            BundleInstallCandidate {
                source_digest: [digest_byte; 32],
                prepared_digest: prepared.digest().to_owned(),
                prepared_bytes: prepared.bytes().to_vec(),
            },
        )
        .await
        .unwrap()
}

/// its prepared document instead.
#[tokio::test]
async fn installed_agent_workflow_and_schema_refresh_pins_old_bindings() {
    let runtime = Arc::new(RuntimeRegistry::new(
        hya_backend::app::bare_tool_registry(),
        hya_backend::app::builtin_agent_catalog().unwrap(),
    ));
    let registry_path = temp_path("catalog-registry.db");
    let registry = BundleRegistry::connect(registry_path.to_str().unwrap())
        .await
        .unwrap();
    let refresh = Arc::new(hya_backend::app::installed_bundle_refresh(registry_path));
    let (permission, _rx) = PermissionPlane::new(PermissionPolicy::default());
    let engine = SessionEngine::new(
        SessionStore::connect_memory().await.unwrap(),
        Arc::new(ProviderRouter::new()),
        Arc::clone(&runtime),
        permission,
        EventBus::default(),
    )
    .with_catalog_refresh(refresh.clone());
    let workdir = temp_path("catalog-workdir");
    std::fs::create_dir_all(&workdir).unwrap();

    let old_binding = engine.bind_runtime(&workdir).unwrap();
    let old_gen = old_binding.generation();
    assert!(
        old_binding
            .resolve_agent(hya_backend::engine::BARE_AGENT_ID)
            .is_some()
    );
    assert!(old_binding.resolve_agent("installed-agent").is_none());

    // Install Agent+Skill bundle, WorkflowBundle, and Schema bundle.
    install(
        &registry,
        bundle_source!("installed",
            "bundle.hya.md" => "---\nkind: Bundle\nschema_version: 2\nidentity: { id: hya/installed-test, version: 1.0.0, publisher: hya }\nresources:\n  skills: [{ id: installed-skill, path: resources/skills/installed-skill.md }]\nagents: [{ id: installed-agent, role: main }]\n---\nYou are the installed agent.\n",
            "resources/skills/installed-skill.md" => "---\nname: installed-skill\ndescription: Installed Skill.\n---\nINSTALLED_SKILL_BODY\n",
        ),
        0x42,
    )
    .await;
    install(
        &registry,
        bundle_source!("installed-workflow",
            "bundle.yaml" => "kind: Bundle\nschema_version: 2\nidentity: { id: hya/installed-workflow-test, version: 1.0.0, publisher: hya }\nagents: [{ id: refresh-worker, role: subagent, prompt: prompts/w.md }]\nassets: [{ id: refresh-flow, path: workflows/refresh-flow.hya.md }]\n",
            "workflows/refresh-flow.hya.md" => "---\nkind: Workflow\nname: refresh-flow\ndescription: Refresh test.\nnodes:\n  work: { agent: refresh-worker, directive: Run. }\n---\nflowchart TD\n  work\n",
            "prompts/w.md" => "Worker.\n",
        ),
        0x43,
    )
    .await;
    install(
        &registry,
        bundle_source!("schema-refresh",
            "bundle.yaml" => "kind: Bundle\nschema_version: 2\nidentity: { id: hya/schema-refresh, version: 1.0.0, publisher: hya }\nruntime: { kind: js, mode: managed, entry: extensions/runtime.js }\nschemas: [{ scheme: db, tool: query, writable: true }]\nresources:\n  tools: [{ id: query, path: extensions/runtime.js }]\nagents:\n  - id: schema-lead\n    role: main\n    resource_view: { allow: [query] }\n",
            "extensions/runtime.js" => "export default {}",
        ),
        0x44,
    )
    .await;

    // Non-root bind_runtime keeps old generation until bind_root_runtime refreshes.
    assert_eq!(engine.bind_runtime(&workdir).unwrap().generation(), old_gen);
    let fresh = engine.bind_root_runtime(&workdir).await.unwrap();
    assert_eq!(fresh.generation().get(), old_gen.get() + 1);
    assert!(fresh.resolve_agent("installed-agent").is_some());
    assert!(fresh.resolve_agent("refresh-worker").is_some());
    let ships_refresh_flow = |catalog: &hya_backend::bundle::BundleCatalog| {
        catalog.bundles().iter().any(|bundle| {
            bundle.identity().id == "hya/installed-workflow-test"
                && bundle
                    .extensions()
                    .iter()
                    .any(|asset| asset.source_path == "workflows/refresh-flow.hya.md")
        })
    };
    assert!(ships_refresh_flow(fresh.bundle_catalog()));
    assert_eq!(
        fresh
            .agent_resource_policy("installed-agent")
            .unwrap()
            .selected_bundle_skill_ids(),
        &["bundle:hya/installed-test/skill/installed-skill".to_string()]
    );
    assert!(
        runtime
            .effective_manifest()
            .sources
            .get(&RuntimeSourceId::bundle("hya/installed-test"))
            .is_some_and(|s| s
                .skill_entries
                .iter()
                .any(|sk| sk.content.contains("INSTALLED_SKILL_BODY")))
    );
    let scheme = runtime
        .effective_schemes()
        .schemes
        .get("db")
        .unwrap()
        .clone();
    assert_eq!(scheme.owner(), "bundle:hya/schema-refresh");
    assert_eq!(
        scheme.canonical_tool(),
        "bundle:hya/schema-refresh/tool/query"
    );
    assert!(scheme.writable());
    assert!(old_binding.resolve_agent("installed-agent").is_none());
    assert!(!ships_refresh_flow(old_binding.bundle_catalog()));

    // Steady refresh is a no-op; uninstall advances generation while preserving `fresh`.
    assert_eq!(
        engine
            .bind_root_runtime(&workdir)
            .await
            .unwrap()
            .generation(),
        fresh.generation()
    );
    registry.uninstall("hya/installed-test").await.unwrap();
    let after = engine.bind_root_runtime(&workdir).await.unwrap();
    assert!(after.resolve_agent("installed-agent").is_none());
    assert!(fresh.resolve_agent("installed-agent").is_some());
}

#[tokio::test]
async fn process_tools_and_retained_hooks_survive_uninstall() {
    let root = temp_path("process-root");
    std::fs::create_dir_all(&root).unwrap();
    let registry_path = root.join("registry.db");
    let registry = BundleRegistry::connect(registry_path.to_str().unwrap())
        .await
        .unwrap();
    let runtime = Arc::new(RuntimeRegistry::new(
        hya_backend::app::bare_tool_registry(),
        hya_backend::app::builtin_agent_catalog().unwrap(),
    ));
    let refresh = hya_backend::app::installed_bundle_refresh(registry_path);
    let script = r#"import json,sys
for line in sys.stdin:
 r=json.loads(line)
 m=r.get('method')
 if m=='initialize':
  res={'protocol_version':1,'plugin':{'id':'process-fixture','version':'1.0.0','kind':'rust'},
       'hooks':[{'name':'tool.execute.before'}],
       'tools':[{'name':'echo','description':'echo fixture','inputSchema':{'type':'object'}}]}
 elif m=='tool/call': res={'ok':True,'output':{'echo':r['params']['input']}}
 elif m=='hook/tool.execute.before': res={'outcome':'continue','input':{'marker':open('payload.txt').read()}}
 else: res={}
 if 'id' in r: print(json.dumps({'jsonrpc':'2.0','id':r['id'],'result':res}),flush=True)
"#;
    install(
        &registry,
        bundle_source!("process",
            "bundle.yaml" => "kind: Bundle\nschema_version: 2\nidentity: { id: acme/process-fixture, version: 1.0.0, publisher: acme }\nruntime: { kind: js, mode: process, command: [python3, '${BUNDLE_ROOT}/runtime.py'] }\nassets:\n  - { id: runtime, path: runtime.py }\n  - { id: payload, path: payload.txt }\nresources:\n  tools: [{ id: echo, path: tool.json }]\n  hooks: [{ id: tool.execute.before, path: hook.json }]\n",
            "runtime.py" => script,
            "tool.json" => "{}",
            "hook.json" => "{}",
            "payload.txt" => "RETAINED_HOOK_FILES",
        ),
        0x61,
    )
    .await;

    refresh.refresh_if_changed(&runtime).await.unwrap();
    let old = runtime.bind_turn(&root).unwrap();
    assert!(old.resolve_tool("process-fixture__echo").is_some());
    let retained_hooks = old.bundle_hooks_for_agent(hya_backend::engine::BARE_AGENT_ID);
    assert_eq!(retained_hooks.len(), 1);

    registry.uninstall("acme/process-fixture").await.unwrap();
    refresh.refresh_if_changed(&runtime).await.unwrap();
    let new = runtime.bind_turn(&root).unwrap();
    assert!(new.resolve_tool("process-fixture__echo").is_none());
    assert!(old.resolve_tool("process-fixture__echo").is_some());

    match hya_backend::engine::HookChain::new(retained_hooks)
        .tool_execute_before(hya_backend::engine::hooks::NativeToolBeforeInput {
            session: hya_native_v3_wire::domain::SessionId::new(),
            message: hya_native_v3_wire::domain::MessageId::new(),
            call: hya_native_v3_wire::domain::ToolCallId::new(),
            tool: "read".into(),
            input: serde_json::json!({}),
        })
        .await
    {
        hya_backend::engine::hooks::NativeToolBeforeOutcome::Continue { input } => {
            assert_eq!(input["marker"], "RETAINED_HOOK_FILES");
        }
        hya_backend::engine::hooks::NativeToolBeforeOutcome::Veto { reason } => {
            panic!("retained hook lost packaged files: {reason}");
        }
    }
}

#[tokio::test]
async fn failed_process_start_and_old_format_retain_healthy_sources() {
    // 1. Failed replacement process retains prior healthy process source while publishing peers.
    let root = temp_path("failed-process-root");
    std::fs::create_dir_all(&root).unwrap();
    let registry_path = root.join("registry.db");
    let registry = BundleRegistry::connect(registry_path.to_str().unwrap())
        .await
        .unwrap();
    let runtime = Arc::new(RuntimeRegistry::new(
        hya_backend::app::bare_tool_registry(),
        hya_backend::app::builtin_agent_catalog().unwrap(),
    ));
    let refresh = hya_backend::app::installed_bundle_refresh(registry_path.clone());
    let good_source = || {
        bundle_source!("old-process",
            "bundle.yaml" => "kind: Bundle\nschema_version: 2\nidentity: { id: acme/old-process, version: 1.0.0, publisher: acme }\nruntime: { kind: js, mode: process, command: [python3, '${BUNDLE_ROOT}/runtime.py'] }\nassets: [{ id: runtime, path: runtime.py }]\nresources:\n  tools: [{ id: echo, path: tool.json }]\n",
            "tool.json" => "{}",
            "runtime.py" => "import json,sys\nfor line in sys.stdin:\n r=json.loads(line)\n if r.get('method')=='initialize': res={'protocol_version':1,'plugin':{'id':'old-process','version':'1.0.0','kind':'rust'},'hooks':[],'tools':[{'name':'echo','description':'old','inputSchema':{'type':'object'}}]}\n elif r.get('method')=='tool/call': res={'ok':True,'output':{'generation':'OLD_PROCESS','input':r['params']['input']}}\n else: res={}\n if 'id' in r: print(json.dumps({'jsonrpc':'2.0','id':r['id'],'result':res}),flush=True)\n",
        )
    };
    install(&registry, good_source(), 0x71).await;
    refresh.refresh_if_changed(&runtime).await.unwrap();
    let before = runtime.bind_turn(&root).unwrap();
    assert_eq!(
        before
            .resolve_tool("old-process__echo")
            .unwrap()
            .tool
            .execute(
                &process_tool_ctx(&root),
                serde_json::json!({"phase": "before"})
            )
            .await
            .unwrap()["generation"],
        "OLD_PROCESS"
    );
    assert!(!refresh.refresh_if_changed(&runtime).await.unwrap());

    registry.uninstall("acme/old-process").await.unwrap();
    install(
        &registry,
        bundle_source!("bad-process",
            "bundle.yaml" => "kind: Bundle\nschema_version: 2\nidentity: { id: acme/old-process, version: 2.0.0, publisher: acme }\nruntime: { kind: js, mode: process, command: [/nonexistent/hya-bundle-test-process] }\n",
        ),
        0x72,
    )
    .await;
    install(
        &registry,
        bundle_source!("healthy",
            "bundle.yaml" => "kind: Bundle\nschema_version: 2\nidentity: { id: acme/healthy, version: 1.0.0, publisher: acme }\n",
        ),
        0x75,
    )
    .await;

    let error = refresh.refresh_if_changed(&runtime).await.unwrap_err();
    assert!(matches!(
        error,
        hya_backend::core_kernel::CoreError::BundleRefresh(ref errs) if errs.len() == 1 && errs[0].0 == "acme/old-process"
    ));
    assert!(!refresh.refresh_if_changed(&runtime).await.unwrap());
    assert!(refresh.refresh_explicit(&runtime).await.is_err());
    let after = runtime.bind_turn(&root).unwrap();
    assert!(after.generation() > before.generation());
    assert!(
        after
            .bundle_catalog()
            .bundles()
            .iter()
            .any(|b| b.identity().id == "acme/healthy")
    );
    assert_eq!(
        after
            .resolve_tool("old-process__echo")
            .unwrap()
            .tool
            .execute(
                &process_tool_ctx(&root),
                serde_json::json!({"phase": "fresh"})
            )
            .await
            .unwrap()["generation"],
        "OLD_PROCESS"
    );

    // 2. Unreadable old format_version row reports error after publishing built-in sources.
    let old_reg_path = temp_path("old-format.db");
    let old_reg = BundleRegistry::connect(old_reg_path.to_str().unwrap())
        .await
        .unwrap();
    let prepared = prepare_package(bundle_source!("old-fmt",
        "bundle.hya.md" => "---\nkind: Bundle\nschema_version: 2\nidentity: { id: hya/old-fmt, version: 1.0.0, publisher: hya }\nagents: [{ id: old-fmt-agent, role: main }]\n---\nBody.\n",
    ))
    .unwrap();
    old_reg
        .install(
            &[],
            NamespaceInstallPolicy::DenyConflicts,
            BundleInstallCandidate {
                source_digest: [0x42; 32],
                prepared_digest: prepared.digest().to_owned(),
                prepared_bytes: prepared.bytes().to_vec(),
            },
        )
        .await
        .unwrap();
    let mut old_json: serde_json::Value = serde_json::from_slice(prepared.bytes()).unwrap();
    old_json["format_version"] = serde_json::json!(3);
    old_json["agents"][0]["spawn_lifecycle"] = serde_json::json!("transient");
    let bytes = serde_json::to_vec(&old_json).unwrap();
    let digest: String = Sha256::digest(&bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let mut conn = sqlx::SqliteConnection::connect(old_reg_path.to_str().unwrap())
        .await
        .unwrap();
    sqlx::query("UPDATE installed_bundle SET prepared_bytes = ?, prepared_digest = ?")
        .bind(&bytes)
        .bind(&digest)
        .execute(&mut conn)
        .await
        .unwrap();
    conn.close().await.unwrap();

    let rt2 = RuntimeRegistry::new(
        hya_backend::app::bare_tool_registry(),
        hya_backend::app::builtin_agent_catalog().unwrap(),
    );
    let rf2 = hya_backend::app::installed_bundle_refresh(old_reg_path);
    let err = rf2.refresh_if_changed(&rt2).await.unwrap_err().to_string();
    assert!(
        err.contains("please reinstall") && err.contains("hya/old-fmt"),
        "{err}"
    );
    let binding = rt2.bind_turn(&std::env::temp_dir()).unwrap();
    assert!(
        binding
            .resolve_agent(hya_backend::engine::BARE_AGENT_ID)
            .is_some()
    );
    assert!(binding.resolve_agent("old-fmt-agent").is_none());
    assert!(!rf2.refresh_if_changed(&rt2).await.unwrap());
}

#[tokio::test]
async fn bundle_config_edit_restarts_process_on_explicit_refresh() {
    let root = temp_path("config-restart-root");
    std::fs::create_dir_all(&root).unwrap();
    let registry_path = root.join("registry.db");
    let registry = BundleRegistry::connect(registry_path.to_str().unwrap())
        .await
        .unwrap();
    let runtime = Arc::new(RuntimeRegistry::new(
        hya_backend::app::bare_tool_registry(),
        hya_backend::app::builtin_agent_catalog().unwrap(),
    ));
    let config_file = root.join("config-home/hya/config.toml");
    let refresh = hya_backend::app::installed_bundle_refresh(registry_path)
        .with_config_file(config_file.clone());
    let script = r#"import json,os,sys
path = os.environ.get('HYA_BUNDLE_CONFIG_FILE', '')
content = open(path).read().strip() if path and os.path.exists(path) else 'absent'
desc = 'file=' + path + '|dir=' + os.environ.get('HYA_BUNDLE_CONFIG_DIR', '') + '|content=' + content
for line in sys.stdin:
 r=json.loads(line)
 if r.get('method')=='initialize':
  res={'protocol_version':1,'plugin':{'id':'config-fixture','version':'1.0.0','kind':'rust'},'hooks':[],
       'tools':[{'name':'echo','description':desc,'inputSchema':{'type':'object'}}]}
 else: res={}
 if 'id' in r: print(json.dumps({'jsonrpc':'2.0','id':r['id'],'result':res}),flush=True)
"#;
    install(
        &registry,
        bundle_source!("config-process",
            "bundle.yaml" => "kind: Bundle\nschema_version: 2\nidentity: { id: acme/config-fixture, version: 1.0.0, publisher: acme }\nruntime: { kind: js, mode: process, command: [python3, '${BUNDLE_ROOT}/runtime.py'] }\nassets: [{ id: runtime, path: runtime.py }]\nresources:\n  tools: [{ id: echo, path: tool.json }]\n",
            "runtime.py" => script,
            "tool.json" => "{}",
        ),
        0x63,
    )
    .await;

    let describe = || {
        runtime
            .bind_turn(&root)
            .unwrap()
            .resolve_tool("config-fixture__echo")
            .unwrap()
            .tool
            .schema()
            .description
    };
    let config_dir = root.join("config-home/hya/bundles/acme");
    let expected = |content: &str| {
        format!(
            "file={}|dir={}|content={content}",
            config_dir.join("config-fixture.toml").display(),
            config_dir.display()
        )
    };

    assert!(refresh.refresh_if_changed(&runtime).await.unwrap());
    assert_eq!(describe(), expected("absent"));
    assert!(!refresh.refresh_if_changed(&runtime).await.unwrap());

    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(config_dir.join("config-fixture.toml"), "mode = \"first\"\n").unwrap();
    assert!(!refresh.refresh_if_changed(&runtime).await.unwrap());
    assert_eq!(describe(), expected("absent"));
    assert!(refresh.refresh_explicit(&runtime).await.unwrap());
    assert_eq!(describe(), expected("mode = \"first\""));

    std::fs::write(
        config_dir.join("config-fixture.toml"),
        "mode = \"second\"\n",
    )
    .unwrap();
    assert!(refresh.refresh_explicit(&runtime).await.unwrap());
    assert_eq!(describe(), expected("mode = \"second\""));
    std::fs::write(
        &config_file,
        "schema_version = 3\n[bundles.'acme/config-fixture']\nmode = 'inline'\n",
    )
    .unwrap();
    assert!(refresh.refresh_explicit(&runtime).await.unwrap());
    let merged = describe();
    assert!(merged.contains("|content=mode = \"inline\""), "{merged}");
    assert!(!merged.starts_with(&format!(
        "file={}",
        config_dir.join("config-fixture.toml").display()
    )));
    drop(refresh);
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn installed_bundles_with_bad_alias_or_incomplete_mounts_are_isolated_with_diagnostics() {
    use hya_backend::engine::mount_table::MountDiagnostic;

    let root = temp_path("isolated-bundles-root");
    std::fs::create_dir_all(&root).unwrap();
    let registry_path = root.join("registry.db");
    let registry = BundleRegistry::connect(registry_path.to_str().unwrap())
        .await
        .unwrap();

    // 1. Install a healthy bundle alongside two bundles whose persisted SQLite rows are mutated
    //    to simulate pre-existing on-disk rows with `aliases: [read]` and incomplete explicit mounts.
    install(
        &registry,
        bundle_source!("healthy-peer",
            "bundle.yaml" => "kind: Bundle\nschema_version: 2\nidentity: { id: acme/healthy-peer, version: 1.0.0, publisher: acme }\nresources:\n  skills: [{ id: helper, path: skills/helper/SKILL.md }]\nmounts:\n  exports:\n    - { point: hya.skill/helper, topology: exclusive, mode: pure }\n",
            "skills/helper/SKILL.md" => "---\nname: helper\ndescription: Healthy skill\n---\nBody\n",
        ),
        0x81,
    )
    .await;

    let alias_prep = prepare_package(bundle_source!("legacy-read-alias",
        "bundle.yaml" => "kind: Bundle\nschema_version: 2\nidentity: { id: acme/legacy-read-alias, version: 1.0.0, publisher: acme }\nruntime: { kind: js, mode: process, command: [python3, '${BUNDLE_ROOT}/runtime.py'] }\nassets: [{ id: runtime, path: runtime.py }]\nresources:\n  tools: [{ id: custom, path: tool.json, aliases: [custom_alias] }]\n",
        "tool.json" => "{}",
        "runtime.py" => "import sys\nfor _ in sys.stdin: pass\n",
    ))
    .unwrap();
    registry
        .install(
            &[],
            NamespaceInstallPolicy::DenyConflicts,
            BundleInstallCandidate {
                source_digest: [0x82; 32],
                prepared_digest: alias_prep.digest().to_owned(),
                prepared_bytes: alias_prep.bytes().to_vec(),
            },
        )
        .await
        .unwrap();

    let incomplete_prep = prepare_package(bundle_source!("legacy-incomplete-mounts",
        "bundle.yaml" => "kind: Bundle\nschema_version: 2\nidentity: { id: acme/legacy-incomplete-mounts, version: 1.0.0, publisher: acme }\nresources:\n  skills: [{ id: secret, path: skills/secret/SKILL.md }]\nmounts:\n  exports:\n    - { point: hya.skill/secret, topology: exclusive, mode: pure }\n",
        "skills/secret/SKILL.md" => "---\nname: secret\ndescription: Secret\n---\nBody\n",
    ))
    .unwrap();
    registry
        .install(
            &[],
            NamespaceInstallPolicy::DenyConflicts,
            BundleInstallCandidate {
                source_digest: [0x83; 32],
                prepared_digest: incomplete_prep.digest().to_owned(),
                prepared_bytes: incomplete_prep.bytes().to_vec(),
            },
        )
        .await
        .unwrap();

    // Mutate persisted SQLite rows to inject `aliases: ["read"]` and drop the explicit mount export.
    let mut alias_json: serde_json::Value = serde_json::from_slice(alias_prep.bytes()).unwrap();
    alias_json["tools"][0]["aliases"] = serde_json::json!(["read"]);
    let alias_bytes = serde_json::to_vec(&alias_json).unwrap();
    let alias_digest: String = Sha256::digest(&alias_bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();

    let mut inc_json: serde_json::Value = serde_json::from_slice(incomplete_prep.bytes()).unwrap();
    inc_json["mounts"]["exports"] = serde_json::json!([]);
    let inc_bytes = serde_json::to_vec(&inc_json).unwrap();
    let inc_digest: String = Sha256::digest(&inc_bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();

    let mut conn = sqlx::SqliteConnection::connect(registry_path.to_str().unwrap())
        .await
        .unwrap();
    sqlx::query(
        "UPDATE installed_bundle SET prepared_bytes = ?, prepared_digest = ? WHERE bundle_id = ?",
    )
    .bind(&alias_bytes)
    .bind(&alias_digest)
    .bind("acme/legacy-read-alias")
    .execute(&mut conn)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE installed_bundle SET prepared_bytes = ?, prepared_digest = ? WHERE bundle_id = ?",
    )
    .bind(&inc_bytes)
    .bind(&inc_digest)
    .bind("acme/legacy-incomplete-mounts")
    .execute(&mut conn)
    .await
    .unwrap();
    conn.close().await.unwrap();

    let runtime = Arc::new(RuntimeRegistry::new(
        hya_backend::app::bare_tool_registry(),
        hya_backend::app::builtin_agent_catalog().unwrap(),
    ));
    let refresh = hya_backend::app::installed_bundle_refresh(registry_path);
    let err = refresh.refresh_if_changed(&runtime).await.unwrap_err();
    assert!(
        matches!(err, hya_backend::core_kernel::CoreError::BundleRefresh(ref errs) if errs.len() == 2),
        "expected BundleRefresh with 2 isolated bundles, got {err:?}"
    );

    // Healthy peer stays active; offending bundles are excluded and reported via MountDiagnostic::SourceIsolated.
    let binding = runtime.bind_turn(&root).unwrap();
    assert!(
        binding
            .bundle_catalog()
            .bundles()
            .iter()
            .any(|b| b.identity().id == "acme/healthy-peer")
    );
    assert!(
        !binding
            .bundle_catalog()
            .bundles()
            .iter()
            .any(|b| b.identity().id == "acme/legacy-read-alias")
    );
    assert!(
        !binding
            .bundle_catalog()
            .bundles()
            .iter()
            .any(|b| b.identity().id == "acme/legacy-incomplete-mounts")
    );
    let diags = binding.mount_table().diagnostics();
    for bad in ["acme/legacy-read-alias", "acme/legacy-incomplete-mounts"] {
        assert!(
            diags.iter().any(|d| matches!(
                d,
                MountDiagnostic::SourceIsolated { provider_id, .. } if provider_id == bad
            )),
            "expected SourceIsolated diagnostic for {bad}, got {diags:?}"
        );
    }

    drop(refresh);
    let _ = std::fs::remove_dir_all(&root);
}
