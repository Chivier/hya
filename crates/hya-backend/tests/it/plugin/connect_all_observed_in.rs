//! Project launch descriptors retain their directory and inherited environment.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::PathBuf;
use std::time::SystemTime;

use hya_backend::plugin::PluginHost;
use hya_backend::tool::{InteractionPlane, PermissionPlane, PermissionPolicy, ToolCtx};
use hya_native_v3_wire::domain::SessionId;
use serde_json::json;
use tokio_util::sync::CancellationToken;

const FIXTURE: &str = r#"
import json, os, sys
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    if method == "initialize":
        result = {
            "protocol_version": 1,
            "plugin": {"id": "cwd-fixture", "version": "0.1.0", "kind": "rust"},
            "hooks": [],
            "tools": [{
                "name": "where",
                "description": "Report cwd and env",
                "inputSchema": {"type": "object"},
            }],
        }
        print(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": result}), flush=True)
    elif method == "tool/call":
        if (msg.get("params") or {}).get("input", {}).get("exit"):
            sys.exit(0)
        result = {
            "ok": True,
            "output": {"cwd": os.getcwd(), "home": os.environ.get("HOME")},
            "time_ms": 1,
        }
        print(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": result}), flush=True)
    elif "id" in msg:
        print(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": {}}), flush=True)
"#;

fn ctx_with(session: SessionId) -> ToolCtx {
    let (permission, _rx) = PermissionPlane::new(PermissionPolicy::default());
    let (interaction, _irx) = InteractionPlane::new();
    let mut ctx = ToolCtx::new(
        PathBuf::from("."),
        permission.for_session(session),
        CancellationToken::new(),
    );
    ctx.interaction = interaction.for_session(session);
    ctx.session = Some(session);
    ctx
}

async fn connect_fixture(mode: &str) -> (PathBuf, PathBuf, PluginHost) {
    let plugin_dir = std::env::temp_dir().join(format!(
        "hya-plugin-{mode}-in-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    // Mirror a real layout: the plugin script lives under `<project root>/.hya/plugins/x/`.
    let script_dir = plugin_dir.join(".hya/plugins/x");
    std::fs::create_dir_all(&script_dir).unwrap();
    std::fs::write(script_dir.join("script.py"), FIXTURE).unwrap();

    let spec = crate::plugin::spec(
        "cwd-fixture",
        // The relative command only resolves when the child's cwd is `script_dir`.
        vec!["python3".to_string(), "script.py".to_string()],
        3000,
    );

    let (host, failures) = PluginHost::connect_all_observed(
        vec![spec.in_project(script_dir.clone())],
        crate::plugin::host("hya", "0.0.0"),
    )
    .await;
    assert!(failures.is_empty(), "connect failures: {failures:?}");
    (plugin_dir, script_dir, host)
}

async fn project_descriptor_spawns_relative_command_with_inherited_env() {
    let (plugin_dir, script_dir, host) = connect_fixture("connect").await;
    assert_eq!(host.len(), 1, "fixture must connect from its own directory");

    let tools = host.tools();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name(), "where");

    let session = SessionId::new();
    let out = tools[0]
        .execute(&ctx_with(session), json!({}))
        .await
        .unwrap();

    let expected_cwd = std::fs::canonicalize(&script_dir).unwrap();
    assert_eq!(
        out["cwd"].as_str(),
        Some(expected_cwd.to_string_lossy().as_ref()),
        "child process cwd must be the given directory"
    );
    let expected_home = std::env::var("HOME").ok();
    assert_eq!(
        out["home"].as_str().map(str::to_string),
        expected_home,
        "the standard environment (HOME) must be inherited, not cleared"
    );

    let _ = std::fs::remove_dir_all(plugin_dir);
}

/// A crashed plugin respawns in the same directory it was first spawned in,
/// so a relative command keeps resolving after a restart.
async fn a_respawned_plugin_keeps_its_given_cwd() {
    let (plugin_dir, script_dir, host) = connect_fixture("respawn").await;
    let tool = host.tools().remove(0);
    let ctx = ctx_with(SessionId::new());

    assert!(
        tool.execute(&ctx, json!({"exit": true})).await.is_err(),
        "the child exits without replying"
    );
    let out = tool
        .execute(&ctx, json!({}))
        .await
        .expect("the next call respawns the plugin");
    let expected_cwd = std::fs::canonicalize(&script_dir).unwrap();
    assert_eq!(
        out["cwd"].as_str(),
        Some(expected_cwd.to_string_lossy().as_ref()),
        "the respawned child runs in the given directory"
    );

    let _ = std::fs::remove_dir_all(plugin_dir);
}

#[tokio::test]
async fn project_descriptor_cwd_env_and_respawn() {
    project_descriptor_spawns_relative_command_with_inherited_env().await;
    a_respawned_plugin_keeps_its_given_cwd().await;
}
