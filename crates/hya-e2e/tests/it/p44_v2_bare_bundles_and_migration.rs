//! Process coverage for the bare layout without builtin bundles.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::time::Duration;

use crate::common::{
    BackendExt as _, E2eEnvBuilder, EnvExt as _, FakeExt as _, default_backend_bin, text_step,
    tool_step, unique_temp_dir,
};
use hya_api::v2 as pb;
use serde_json::{Value, json};

struct TempCleanup(std::path::PathBuf);

impl Drop for TempCleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn offered_tool_names(req: &Value) -> Vec<String> {
    req["tools"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|t| t["function"]["name"].as_str().map(str::to_owned))
        .collect()
}

fn all_requests_json(reqs: &[Value], start: usize) -> String {
    reqs[start..]
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n")
}

/// The tool error a `read channel://…` gets when no bundle registers the scheme.
const UNKNOWN_CHANNEL_SCHEME: &str = "unknown handle scheme: channel://";

/// T2.56 — Pure `hya --bare` (`exec` and `serve`) runs cleanly from an isolated
/// `<prefix>/bin/hya` directory without bundled packages.
#[tokio::test]
async fn pure_hya_bare_exec_and_serve_without_builtin_bundles() {
    let scratch = TempCleanup(unique_temp_dir("hya-e2e-pure-bare").unwrap());
    let isolated_bin_dir = scratch.0.join("isolated-prefix/bin");
    std::fs::create_dir_all(&isolated_bin_dir).unwrap();
    let isolated_hya = isolated_bin_dir.join("hya");
    // Only the installation prefix changes. A symlink would resolve back to
    // the original prefix. Reuse the same executable when the volume permits.
    let binary = default_backend_bin().canonicalize().unwrap();
    if std::fs::hard_link(&binary, &isolated_hya).is_err() {
        std::fs::copy(&binary, &isolated_hya).unwrap();
    }
    assert!(
        !scratch.0.join("isolated-prefix/bundles").exists(),
        "isolated bare prefix must have zero bundles/"
    );

    // 1. Pure `hya --bare exec` exercising standard `write`/`read`/`edit`/`grep`/`todo`.
    let headless = E2eEnvBuilder::new()
        .binary(isolated_hya.clone())
        .scripts(vec![
            tool_step(
                "write",
                json!({"path": "bare_notes.txt", "content": "alpha\nbeta\ngamma\n"}),
            ),
            tool_step("read", json!({"path": "bare_notes.txt"})),
            tool_step(
                "edit",
                json!({"path": "bare_notes.txt", "old": "beta", "new": "BARE_EDITED"}),
            ),
            tool_step(
                "grep",
                json!({"pattern": "BARE_EDITED", "path": "bare_notes.txt"}),
            ),
            tool_step(
                "todo",
                json!({"ops": [{"op": "add", "content": "Bare kernel task"}]}),
            ),
            tool_step("read", json!({"path": "channel://main?last=5"})),
            text_step("PURE_BARE_EXEC_OK"),
        ])
        .build_headless()
        .await
        .expect("headless bare env");

    let bare_db = headless.backend.root.join("pure-bare-exec.db");
    let mut exec_cmd = headless.command();
    exec_cmd
        .args(["--bare", "--model", "fake/model", "--yolo", "--db"])
        .arg(&bare_db)
        .args(["exec", "--json", "exercise pure bare primitives"]);
    let exec_out = tokio::time::timeout(Duration::from_secs(30), exec_cmd.output())
        .await
        .expect("pure bare exec timed out")
        .expect("spawn pure bare exec");
    assert!(
        exec_out.status.success(),
        "pure bare exec failed: stderr={}",
        String::from_utf8_lossy(&exec_out.stderr)
    );
    let exec_stdout = String::from_utf8_lossy(&exec_out.stdout);
    assert!(
        exec_stdout.contains("PURE_BARE_EXEC_OK"),
        "missing final text in bare exec JSONL: {exec_stdout}"
    );
    let edited_disk =
        std::fs::read_to_string(headless.backend.project().join("bare_notes.txt")).unwrap();
    assert_eq!(edited_disk, "alpha\nBARE_EDITED\ngamma\n");

    let exec_reqs = headless.fake.requests();
    // Bare loads no `hya/session-title`, so no session is titled.
    assert!(headless.fake.title_requests().is_empty());
    assert!(!exec_reqs.is_empty());
    let exec_tools = offered_tool_names(&exec_reqs[0]);
    for core_tool in [
        "read", "write", "edit", "bash", "grep", "job", "todo", "rewrite",
    ] {
        assert!(
            exec_tools.iter().any(|t| t == core_tool),
            "pure bare exec missing core tool `{core_tool}`: {exec_tools:?}"
        );
    }
    for bundle_tool in [
        "webfetch",
        "websearch",
        "task",
        "list_agents",
        "send",
        "list_channel",
        "ls",
        "glob",
        "find",
        "workflow",
        "plan_exit",
    ] {
        assert!(
            !exec_tools.iter().any(|t| t == bundle_tool),
            "pure bare exec must not expose bundle tool `{bundle_tool}`: {exec_tools:?}"
        );
    }
    let exec_dump = all_requests_json(&exec_reqs, 1);
    assert!(
        exec_dump.contains("BARE_EDITED") && exec_dump.contains("Bare kernel task"),
        "expected bare grep and todo results in follow-up requests: {exec_dump}"
    );
    assert!(
        exec_dump.contains(UNKNOWN_CHANNEL_SCHEME),
        "bare has no `channel://` scheme: {exec_dump}"
    );

    // `hya workflow` is contributed by `hya/workflow`, so bare has no such command.
    let mut workflow_cmd = headless.command();
    workflow_cmd.args(["--bare", "workflow", "list"]);
    let workflow_out = tokio::time::timeout(Duration::from_secs(30), workflow_cmd.output())
        .await
        .expect("bare workflow list timed out")
        .expect("spawn bare workflow list");
    assert!(
        workflow_out.status.code() == Some(2)
            && String::from_utf8_lossy(&workflow_out.stderr)
                .contains("unrecognized subcommand 'workflow'"),
        "bare workflow list must be an unknown command: status={:?} stderr={}",
        workflow_out.status,
        String::from_utf8_lossy(&workflow_out.stderr)
    );

    // 2. Pure `hya --bare serve` from the core-only prefix.
    let serve_env = E2eEnvBuilder::new()
        .binary(isolated_hya)
        .bare(true)
        .agent("hya-bare")
        .project_file("serve_bare.txt", b"first\nSERVE_BARE_NEEDLE\n".to_vec())
        .scripts(vec![
            tool_step("read", json!({"path": "serve_bare.txt"})),
            tool_step("grep", json!({"pattern": "SERVE_BARE_NEEDLE"})),
            tool_step("read", json!({"path": "channel://main?last=5"})),
            text_step("PURE_BARE_SERVE_OK"),
        ])
        .build()
        .await
        .expect("pure bare serve env");

    let session = serve_env.create_session().await.unwrap();
    let turn = serve_env
        .prompt(session, "inspect serve_bare.txt in bare server")
        .await
        .unwrap();
    assert!(
        turn.error_message.is_empty(),
        "bare serve turn error: {}",
        turn.error_message
    );
    assert_eq!(turn.state, pb::TurnState::Finished as i32);

    let serve_reqs = serve_env.fake.requests();
    assert!(serve_env.fake.title_requests().is_empty());
    let serve_tools = offered_tool_names(&serve_reqs[0]);
    for core_tool in [
        "read", "write", "edit", "bash", "grep", "job", "todo", "rewrite",
    ] {
        assert!(
            serve_tools.iter().any(|t| t == core_tool),
            "pure bare serve missing core tool `{core_tool}`: {serve_tools:?}"
        );
    }
    for bundle_tool in [
        "webfetch",
        "task",
        "ls",
        "workflow",
        "send",
        "list_channel",
        "plan_exit",
    ] {
        assert!(
            !serve_tools.iter().any(|t| t == bundle_tool),
            "pure bare serve must not expose bundle tool `{bundle_tool}`: {serve_tools:?}"
        );
    }
    assert!(
        all_requests_json(&serve_reqs, 1).contains(UNKNOWN_CHANNEL_SCHEME),
        "bare serve has no `channel://` scheme"
    );
    let agents = serve_env.list_agents().await.unwrap();
    let agents_str = agents.to_string();
    assert!(
        agents_str.contains("hya-bare") && !agents_str.contains("hya-task"),
        "bare serve agents should only include hya-bare: {agents_str}"
    );
    let events = serve_env.events(session, None).await.unwrap();
    assert!(
        events.iter().any(|e| serde_json::to_string(e)
            .unwrap()
            .contains("PURE_BARE_SERVE_OK")),
        "bare serve events missing reply"
    );
}

/// A server that inherits a stale `HYA_READY_FD` (one a parent `hya server`
/// leaked into its commands) keeps its own files open and drops the
/// variable before running commands. Before the fix, it closed whatever
/// descriptor the number named (its WAL) and aborted on the next close.
#[tokio::test]
async fn stale_ready_fd_neither_closes_server_files_nor_reaches_commands() {
    let env = E2eEnvBuilder::new()
        .bare(true)
        .agent("hya-bare")
        .backend_env("HYA_READY_FD", "11")
        .scripts(vec![
            tool_step(
                "bash",
                json!({"command": "echo \"ready_fd=${HYA_READY_FD-unset}\""}),
            ),
            text_step("STALE_READY_FD_OK"),
        ])
        .build()
        .await
        .expect("bare serve env with a stale HYA_READY_FD");
    let session = env.create_session().await.unwrap();
    let turn = env.prompt(session, "print the ready fd").await.unwrap();
    assert!(turn.error_message.is_empty(), "{}", turn.error_message);
    assert_eq!(turn.state, pb::TurnState::Finished as i32);
    let events = serde_json::to_string(&env.events(session, None).await.unwrap()).unwrap();
    assert!(events.contains("ready_fd=unset"), "{events}");
    assert!(events.contains("STALE_READY_FD_OK"), "{events}");
}
