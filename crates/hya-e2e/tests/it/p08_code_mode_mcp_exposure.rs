//! T2.64 — MCP exposure tiers under each Code Mode setting: `code` tools are called
//! from scripts and listed by namespace where Code Mode is offered, and offered
//! directly where it is not; `hidden` tools are never registered.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::time::Duration;

use crate::common::{
    BackendExt as _, E2eEnv, E2eEnvBuilder, EnvExt as _, FakeExt as _, ScriptStep,
    fake_requests_from, text_step, tool_step,
};
use serde_json::{Value, json};

const TOOL: &str = "repl-mode__run";
const TIMEOUT: Duration = Duration::from_secs(20);
const NAMESPACE_LINE: &str = "\n- `mcp__echo`: Echo fixture";

/// Names of the tools a request offers and the Code Mode tool's description.
fn offered(request: &Value) -> (Vec<String>, Option<String>) {
    let tools = request["tools"].as_array().cloned().unwrap_or_default();
    let names = tools
        .iter()
        .map(|tool| tool["function"]["name"].as_str().unwrap().to_owned())
        .collect();
    let description = tools
        .iter()
        .find(|tool| tool["function"]["name"] == TOOL)
        .map(|tool| tool["function"]["description"].as_str().unwrap().to_owned());
    (names, description)
}

/// Rewrite `config.toml` with `edit`.
fn edit_config(env: &E2eEnv, edit: impl FnOnce(String) -> String) {
    let path = env.backend.xdg_config_home().join("hya/config.toml");
    let config = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, edit(config)).unwrap();
}

/// Rewrite the config with `edit`, restart, and wait for the echo server.
async fn reconfigure(env: &mut E2eEnv, edit: impl FnOnce(String) -> String) {
    edit_config(env, edit);
    env.reopen().expect("reopen");
    env.wait_mcp_connected("echo", TIMEOUT)
        .await
        .expect("echo connected");
}

/// The first request and the later ones of a prompt answered by `steps`.
async fn prompt(env: &E2eEnv, steps: Vec<ScriptStep>) -> (Value, String) {
    let before = env.fake.request_count();
    env.fake.push_scripts(steps);
    let session = env.create_session().await.unwrap();
    let outcome = env.prompt(session, "use the echo server").await.unwrap();
    assert!(
        outcome.error_message.is_empty(),
        "{}",
        outcome.error_message
    );
    let requests = env.fake.requests();
    (
        requests[before].clone(),
        fake_requests_from(&requests, before + 1),
    )
}

#[tokio::test]
async fn mcp_exposure_tiers_follow_code_mode() {
    let mut env = E2eEnvBuilder::new()
        .code_mode("with_tools")
        .with_mcp_echo()
        .build_headless()
        .await
        .expect("e2e env");
    edit_config(&env, |config| {
        config.replace(
            "[mcp.echo]\n",
            "[mcp.echo]\ndescription = \"Echo fixture\"\ntool_exposure = { slow = \"hidden\" }\n",
        )
    });
    env.reopen().expect("initial boot");
    env.wait_mcp_connected("echo", TIMEOUT)
        .await
        .expect("echo connected");

    // `with_tools`: the echo tools are behind Code Mode, listed by namespace.
    let script = r#"const echoed = await tools.mcp__echo__ping({ msg: "VIA_SCRIPT" });
return { echoed, namespace: describeNamespace("echo"), found: searchTools("ping echo").map((tool) => tool.name) };"#;
    let (first, later) = prompt(
        &env,
        vec![
            tool_step(TOOL, json!({ "script": script })),
            tool_step("mcp__echo__ping", json!({ "msg": "DIRECT" })),
            text_step("WITH_TOOLS_DONE"),
        ],
    )
    .await;
    let (names, description) = offered(&first);
    assert!(names.iter().any(|name| name == "read"), "{names:?}");
    assert!(
        !names.iter().any(|name| name.starts_with("mcp__")),
        "{names:?}"
    );
    let description = description.unwrap();
    assert!(description.contains(NAMESPACE_LINE), "{description}");
    assert!(
        !description.contains("mcp__echo__ping(args"),
        "{description}"
    );
    for needle in [
        "echo:VIA_SCRIPT",
        "Echo back what you send.",
        r#"\"found\":[\"mcp__echo__ping\"]"#,
        "`mcp__echo__ping` is not offered here: call it from a `repl-mode__run` program",
    ] {
        assert!(later.contains(needle), "missing {needle} in {later}");
    }
    assert!(!later.contains("echo:DIRECT") && !later.contains("mcp__echo__slow"));

    // `normal`: without Code Mode the `code` tier is offered directly while `hidden` stays absent.
    reconfigure(&mut env, |config| {
        config.replace("mode = \"with_tools\"\n", "mode = \"normal\"\n")
    })
    .await;
    let (first, later) = prompt(
        &env,
        vec![
            tool_step("mcp__echo__ping", json!({ "msg": "DIRECT" })),
            text_step("NORMAL_DONE"),
        ],
    )
    .await;
    let (names, description) = offered(&first);
    assert!(
        names.iter().any(|name| name == "mcp__echo__ping"),
        "{names:?}"
    );
    assert!(
        !names.iter().any(|name| name == "mcp__echo__slow"),
        "{names:?}"
    );
    assert_eq!(description, None);
    assert!(later.contains("echo:DIRECT"), "{later}");
}

#[tokio::test]
async fn parallel_nested_edits_keep_both_changes() {
    let env = E2eEnvBuilder::new()
        .code_mode("with_tools")
        .project_file("nested.txt", format!("AAA\n{}\nBBB\n", "x".repeat(400_000)))
        .build()
        .await
        .unwrap();
    let script = r#"
await Promise.all([
  tools.edit({ path: 'nested.txt', old: 'AAA', new: 'aaa' }),
  tools.edit({ path: 'nested.txt', old: 'BBB', new: 'bbb' }),
]);
return 'nested edits completed';
"#;
    let (_, requests) = prompt(
        &env,
        vec![
            tool_step(TOOL, json!({"script": script})),
            text_step("done"),
        ],
    )
    .await;
    assert!(requests.contains("nested edits completed"), "{requests}");
    let text = env.read_project_file("nested.txt").unwrap();
    assert!(
        text.starts_with("aaa\n") && text.ends_with("\nbbb\n"),
        "both edits must survive: head={:?}, tail={:?}",
        text.lines().next(),
        text.lines().last()
    );
}
