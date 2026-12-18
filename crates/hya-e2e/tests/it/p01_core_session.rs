//! T0.1, T1.2–T1.5, T1.9, T1.11–T1.15, T1.24 — core session journey:
//! - backend boot, AGENTS.md guidance, background session titling (once),
//! - multi-round tool loop (`write`, `read`, `edit`, `bash`, `todo`, `webfetch`, `skill`),
//! - multi-session listing/resume, `/v2/sessions/{id}/messages`, `CompactSession` (`/compact`),
//! - daemon `serve stop`/`serve start` interrupted-turn & permission-cancel restore + DB URI rejection,
//! - `hya exec --bare` todo, stdin `-`, `--json` JSONL stream, and `tail-session` parity,
//! - a direct shell turn (`ShellTurn`) runs `bash` without asking and records its tool append,
//! - T2.62: the `!` command is `hya/direct-shell`'s: refused when it is disabled or under
//!   `--bare`, run by a bare profile that enables only it.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::Path;
use std::process::Output;
use std::time::Duration;

use crate::common::{
    BackendExt as _, E2eEnvBuilder, EnvExt as _, FakeExt as _, HeadlessEnv, default_backend_bin,
    fake_requests_from, load_raw_events, text_step, tool_step, unique_temp_dir, wait_until,
};
use hya_api::v2 as pb;
use hya_native_v3_wire::domain::{Envelope, Event, FinishCause, Role};
use serde_json::{Value, json};

const AGENTS_MARKER: &str = "E2E_AGENTS_CONTEXT_MARKER_use_spaces";
const SKILL_MD: &str = r#"---
name: e2e-skill
description: Process E2E skill fixture
---
E2E_SKILL_BODY_MARKER for agent suite.
"#;

fn collect_text(events: &[Envelope]) -> String {
    let mut text = String::new();
    for env_evt in events {
        match &env_evt.event {
            Event::TextDelta { delta, .. } => text.push_str(delta),
            Event::TextReplace { text: t, .. } => text.push_str(t),
            _ => {}
        }
    }
    text
}

/// T0.1, T1.2–T1.5, T1.9, T1.11–T1.15, T2.62 — core session, bare exec, and shell-turn refusal.
#[tokio::test]
async fn core_session_tools_skills_context_and_bare_exec() {
    core_session_tools_skills_and_context().await;
    bare_exec_todo_stdin_json_and_tail_session().await;
    core_refuses_shell_turns_without_a_bundle().await;
}

#[tokio::test]
async fn compaction_progress_reaches_ancestor_without_entering_list_events() {
    let env = E2eEnvBuilder::new().build().await.unwrap();
    let parent = env.create_session().await.unwrap();
    let child = env.create_child_session(parent, "hya-bare").await.unwrap();
    env.fake.push_scripts([text_step("short reply")]);
    env.prompt(child, "short prompt").await.unwrap();

    let client = reqwest::Client::new();
    let root = format!("{}/v2/sessions", env.backend.url);
    let (direct, ancestor) = tokio::try_join!(
        client.get(format!("{root}/{child}/events/stream")).send(),
        client
            .get(format!(
                "{root}/{parent}/events/stream?includeDescendants=true"
            ))
            .send(),
    )
    .unwrap();
    let request = client
        .post(format!("{root}/{child}/compact"))
        .json(&json!({}));
    let (direct, ancestor, result) = tokio::time::timeout(Duration::from_secs(15), async {
        tokio::join!(
            manual_progress(direct),
            manual_progress(ancestor),
            request.send()
        )
    })
    .await
    .expect("compaction and both streams");
    let result = result.unwrap();
    assert!(
        result.status().is_success(),
        "manual compaction: {}",
        result.status()
    );
    let expected = [(child.to_string(), true), (child.to_string(), false)];
    assert_eq!(direct, expected);
    assert_eq!(ancestor, expected);

    let history = env
        .get_json(&format!("/v2/sessions/{child}/events"))
        .await
        .unwrap();
    let events = history["events"].as_array().unwrap();
    assert!(!events.is_empty());
    assert!(
        events
            .iter()
            .all(|event| event.get("compactionProgress").is_none())
    );
    let removed = client
        .post(format!("{root}/{child}/summarize"))
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(removed.status(), reqwest::StatusCode::NOT_FOUND);
}

async fn manual_progress(mut response: reqwest::Response) -> Vec<(String, bool)> {
    assert!(response.status().is_success());
    let mut data = Vec::new();
    let mut frames = Vec::new();
    while frames.len() < 2 {
        let chunk = response
            .chunk()
            .await
            .unwrap()
            .expect("compaction progress frame");
        data.extend_from_slice(&chunk);
        while let Some(end) = data.windows(2).position(|bytes| bytes == b"\n\n") {
            let frame: Vec<_> = data.drain(..end + 2).collect();
            let Some(json) = frame.strip_prefix(b"data: ") else {
                continue;
            };
            let frame: pb::StreamFrame = serde_json::from_slice(json).unwrap();
            let Some(pb::stream_frame::Frame::Event(event)) = frame.frame else {
                continue;
            };
            if let Some(pb::stream_event::Payload::CompactionProgress(progress)) = event.payload {
                assert_eq!(event.seq, 0);
                assert!(progress.manual);
                frames.push((event.session, progress.active));
            }
        }
    }
    frames
}

async fn core_session_tools_skills_and_context() {
    let env = E2eEnvBuilder::new()
        .project_file(
            "AGENTS.md",
            format!("# Project agents\n\n{AGENTS_MARKER}\n").into_bytes(),
        )
        .project_file("edit-me.txt", b"hello OLD_TOKEN world\n".to_vec())
        .skill_file(".hya/skills/e2e-skill/SKILL.md", SKILL_MD)
        .build()
        .await
        .expect("e2e env");
    // T0.1: backend URL responds.
    let health = reqwest::get(format!("{}/v2/health", env.backend.url))
        .await
        .expect("health request");
    assert!(
        health.status().is_success(),
        "server should respond on {}",
        env.backend.url
    );

    // T1.2 + T1.13 + T1.11 (background titling once).
    env.fake.push_scripts([text_step("E2E_HELLO")]);
    let session_a = env.create_session().await.expect("session a");
    let turn1 = env
        .prompt(session_a, "say hello about ALPHA_TOPIC")
        .await
        .expect("turn 1");
    assert_eq!(turn1.state, pb::TurnState::Finished as i32);

    let events_a1 = env.events(session_a, None).await.expect("events a1");
    assert!(
        collect_text(&events_a1).contains("E2E_HELLO"),
        "assistant text E2E_HELLO missing; {}",
        env.diagnostics()
    );
    let req0 = env.fake.requests()[0].to_string();
    assert!(
        req0.contains(AGENTS_MARKER)
            && (req0.contains("Project context") || req0.contains("AGENTS.md")),
        "model request must include AGENTS.md guidance: {req0}"
    );

    // T1.9: /v2/skills lists the project skill before the tool call.
    let skills = env
        .get_json(&format!(
            "/v2/skills?directory={}",
            env.backend.workdir_str()
        ))
        .await
        .expect("skill list");
    assert!(
        skills["skills"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(|s| s["name"] == "e2e-skill")),
        "project skill must appear in /v2/skills: {skills}"
    );

    // T1.3–T1.5, T1.9, T1.15, T1.24: single multi-round tool loop on session A.
    let before_tools = env.fake.request_count();
    let expected_read_input = json!({
        "path": "e2e-note.txt",
        "offset": 1,
        "limit": 2000
    });
    env.fake.push_scripts([
        tool_step(
            "write",
            json!({ "path": "e2e-note.txt", "content": "hya-e2e-fs" }),
        ),
        tool_step("read", expected_read_input.clone()),
        tool_step(
            "edit",
            json!({
                "path": "edit-me.txt",
                "old": "OLD_TOKEN", "new": "NEW_TOKEN"
            }),
        ),
        tool_step(
            "bash",
            json!({ "command": "printf shell-ok > e2e-shell.txt" }),
        ),
        tool_step(
            "todo",
            json!({
                "ops": [
                    { "op": "add", "content": "E2E_TODO_ITEM" },
                    { "op": "add", "content": "E2E_SECOND_ITEM" }
                ]
            }),
        ),
        tool_step(
            "todo",
            json!({ "ops": [{ "op": "status", "id": "1", "status": "in_progress" }] }),
        ),
        tool_step("skill", json!({ "name": "e2e-skill" })),
        text_step("TOOLS_AND_SKILL_DONE"),
    ]);
    let tool_turn = env
        .prompt(session_a, "run write/read/edit/bash/todo/skill")
        .await;
    tool_turn.expect("tool loop turn");

    // Disk side-effect oracles (T1.4, T1.5, T1.15).
    assert_eq!(env.read_project_file("e2e-note.txt").unwrap(), "hya-e2e-fs");
    assert_eq!(env.read_project_file("e2e-shell.txt").unwrap(), "shell-ok");
    let edited = env.read_project_file("edit-me.txt").unwrap();
    assert!(
        edited.contains("NEW_TOKEN") && !edited.contains("OLD_TOKEN"),
        "edit must replace token: {edited:?}"
    );

    // Correlated tool events (T1.3 read, T1.24 webfetch) and final text.
    let events_a = env.events(session_a, None).await.expect("events a");
    let has_read_result = events_a.iter().any(|res| {
        let Event::ToolResult { call: rc, .. } = &res.event else {
            return false;
        };
        events_a.iter().any(|req| {
            matches!(
                &req.event,
                Event::ToolCallRequested { call, name, input, .. }
                    if call == rc && name.as_str() == "read" && input == &expected_read_input
            )
        })
    });
    assert!(has_read_result, "correlated read ToolResult missing");
    assert!(collect_text(&events_a).contains("TOOLS_AND_SKILL_DONE"));

    // T1.9: skill body reached the follow-up FakeLlm request (not just args).
    let requests = env.fake.requests();
    let follow_up = fake_requests_from(&requests, before_tools + 1);
    assert!(
        follow_up.contains("E2E_SKILL_BODY_MARKER"),
        "skill body missing from follow-up: {follow_up}"
    );

    // T1.15: session todo projection.
    let todos = env.session_todos(&session_a).await.expect("todos");
    let todos_blob = todos.to_string();
    assert!(
        todos_blob.contains("E2E_TODO_ITEM")
            && todos_blob.contains("E2E_SECOND_ITEM")
            && (todos_blob.contains("IN_PROGRESS") || todos_blob.contains("in_progress"))
            && (todos_blob.contains("\"id\":\"1\"") || todos_blob.contains("\"id\": \"1\"")),
        "todo route missing expected items/status/id: {todos}"
    );

    // T1.11 + T1.12: second session + list_sessions + /v2/sessions/{id}/messages projection.
    let session_b = env.create_session().await.expect("session b");
    assert_ne!(session_a, session_b);
    env.fake
        .push_scripts([text_step("SESSION_B_ONE"), text_step("SESSION_B_TWO")]);
    env.prompt(session_b, "summarize detail A")
        .await
        .expect("b1");
    env.prompt(session_b, "summarize detail B")
        .await
        .expect("b2");

    let listed = env.list_sessions().await.expect("list sessions");
    assert!(
        listed
            .sessions
            .iter()
            .any(|r| r.id == session_a.to_string())
            && listed
                .sessions
                .iter()
                .any(|r| r.id == session_b.to_string()),
        "both sessions must appear in list: {listed:?}"
    );

    let ctx_a = env.session_context(&session_a).await.expect("context a");
    let ctx_blob = ctx_a.to_string();
    assert!(
        ctx_blob.contains("ALPHA_TOPIC")
            && ctx_blob.contains("E2E_HELLO")
            && ctx_blob.contains("TOOLS_AND_SKILL_DONE")
            && ctx_blob.contains("ROLE_USER")
            && ctx_blob.contains("ROLE_ASSISTANT"),
        "context projection incomplete: {ctx_a}"
    );
}

struct RestartDaemon<'a>(&'a hya_e2e::BackendProcess);

impl Drop for RestartDaemon<'_> {
    fn drop(&mut self) {
        let db = self.0.db();
        let _ = self.0.cli(&[
            "server",
            "stop",
            "--force",
            "--timeout",
            "5",
            "--db",
            db.to_str().unwrap(),
        ]);
    }
}

/// T1.11 — `serve stop` / `serve start` restores both an in-flight tool turn and
/// an unanswered permission ask cleanly, plus rejects URI-form `--db` arguments.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn daemon_stop_start_restore_and_db_uri_rejection() {
    let mut env = E2eEnvBuilder::new()
        .yolo(false)
        .permission_model("default")
        .build()
        .await
        .unwrap();

    // Session A (yolo): starts an in-flight bash tool that creates restart-started.txt.
    let session_a = env.create_session().await.unwrap();
    env.patch_json(
        &format!("/v2/sessions/{session_a}"),
        &json!({ "permissionMode": "yolo" }),
    )
    .await
    .unwrap();
    env.fake
        .push_scripts([tool_step(
            "bash",
            json!({"command": "printf started > restart-started.txt; sleep 600; printf finished > restart-finished.txt"}),
        )]);
    env.client
        .create_turn_request(&pb::CreateTurnRequest {
            session: session_a.to_string(),
            kind: Some(pb::create_turn_request::Kind::Prompt(pb::PromptTurn {
                text: "run long bash".into(),
                ..Default::default()
            })),
            await_background_work: false,
            client_message_id: None,
        })
        .await
        .unwrap();
    wait_until("tool starts", Duration::from_secs(30), || async {
        Ok(env.project_path("restart-started.txt").exists())
    })
    .await
    .unwrap();

    // Session B (manual): blocks on an unanswered bash permission ask.
    let session_b = env.create_session().await.unwrap();
    env.fake.push_scripts([tool_step(
        "bash",
        json!({"command": "printf leaked > restart-perm-started.txt; sleep 600"}),
    )]);
    env.client
        .create_turn_request(&pb::CreateTurnRequest {
            session: session_b.to_string(),
            kind: Some(pb::create_turn_request::Kind::Prompt(pb::PromptTurn {
                text: "ask bash permission".into(),
                ..Default::default()
            })),
            await_background_work: false,
            client_message_id: None,
        })
        .await
        .unwrap();
    let permission = env
        .wait_permission_id(Duration::from_secs(30))
        .await
        .unwrap();

    // Queue restore completions for both sessions, stop foreground serve, start daemon.
    env.fake.push_scripts([
        text_step("RESTORE_COMPLETED"),
        text_step("RESTORE_COMPLETED"),
    ]);
    let db = env.backend.db().to_str().unwrap().to_string();
    let stopped = env.backend.cli(&["server", "stop", "--db", &db]).unwrap();
    crate::common::assert_success(&stopped);
    assert!(env.backend.shutdown().unwrap().success());

    let _daemon = RestartDaemon(&env.backend);
    let args = [
        "server",
        "start",
        "--db",
        &db,
        "--model",
        "fake/model",
        "--json",
    ];
    let started = env.backend.cli(&args).unwrap();
    crate::common::assert_success(&started);
    let ready: Value = serde_json::from_slice(&started.stdout).unwrap();
    let url = ready["url"].as_str().unwrap();
    let client = hya_api::sdk::Client::new(url);

    for (label, session) in [
        ("in-flight tool", session_a),
        ("unanswered permission", session_b),
    ] {
        wait_until(
            &format!("{label} restored turn completes"),
            Duration::from_secs(30),
            || async {
                Ok(load_raw_events(&client, session, None)
                    .await
                    .unwrap()
                    .iter()
                    .any(|e| {
                        matches!(
                            &e.event,
                            Event::TextDelta { delta, .. } | Event::TextReplace { text: delta, .. }
                                if delta.contains("RESTORE_COMPLETED")
                        )
                    }))
            },
        )
        .await
        .unwrap_or_else(|error| {
            panic!(
                "{label}: {error}; daemon log={}",
                std::fs::read_to_string(format!("{db}.server.log")).unwrap_or_default()
            )
        });

        let events = load_raw_events(&client, session, None).await.unwrap();
        assert!(events.iter().any(|e| matches!(
            e.event,
            Event::MessageFinished {
                role: Role::Assistant,
                cause: Some(FinishCause::Shutdown),
                ..
            }
        )));
        assert!(
            !events
                .iter()
                .any(|e| matches!(e.event, Event::ToolResult { .. }))
        );
        let restores: Vec<_> = events
            .iter()
            .filter_map(|e| match &e.event {
                Event::TextDelta { delta, .. }
                    if delta.contains("Your previous turn was interrupted by a restart.") =>
                {
                    Some(delta)
                }
                _ => None,
            })
            .collect();
        assert_eq!(restores.len(), 1, "{label}");
        assert!(restores[0].contains("bash (call "), "{label}");
        assert!(env.fake.requests().iter().any(|request| {
            request["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|message| {
                    message["role"] == "user"
                        && message["content"].as_str() == Some(restores[0].as_str())
                })
        }));
    }

    assert!(!env.project_path("restart-finished.txt").exists());
    assert!(!env.project_path("restart-perm-started.txt").exists());
    assert!(client.list_interactions(None).await.unwrap().is_empty());
    for kind in [
        pb::InteractionType::Permission,
        pb::InteractionType::Question,
    ] {
        assert!(
            client
                .list_interactions(Some(kind))
                .await
                .unwrap()
                .is_empty()
        );
    }
    let late = env
        .http
        .post(format!("{url}/v2/interactions/{permission}/respond"))
        .json(&json!({"permission": {"allowed": true}}))
        .send()
        .await
        .unwrap();
    assert_eq!(late.status(), reqwest::StatusCode::NOT_FOUND);

    // Starting an already running daemon must not inject a second restore.
    let again = env.backend.cli(&args).unwrap();
    assert!(again.status.success());
    assert_eq!(
        load_raw_events(&client, session_a, None)
            .await
            .unwrap()
            .iter()
            .filter(|e| matches!(
                &e.event,
                Event::TextDelta { delta, .. }
                    if delta.contains("Your previous turn was interrupted by a restart.")
            ))
            .count(),
        1
    );

    // Invalid URI-form `--db` values are rejected before creating any files.
    let dir = unique_temp_dir("hya-db-arguments").unwrap();
    let output = std::process::Command::new(default_backend_bin())
        .args(["--db", "sqlite::memory:", "exec", "hello"])
        .current_dir(&dir)
        .env("HOME", &dir)
        .env("XDG_CONFIG_HOME", &dir)
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success() && error.contains("plain filesystem path"),
        "{:?} {error}",
        output.status.code()
    );
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
    let _ = std::fs::remove_dir_all(&dir);
}

async fn run_bare(
    env: &HeadlessEnv,
    db: Option<&Path>,
    json: bool,
    extra: &[&str],
    prompt: &str,
) -> Output {
    let mut cmd = env.command();
    cmd.args(["--model", "fake/model", "--yolo"]);
    if let Some(db) = db {
        cmd.arg("--db").arg(db);
    }
    cmd.args(["exec", "--bare"]);
    if json {
        cmd.arg("--json");
    }
    cmd.args(extra);
    cmd.arg(prompt);
    let output = tokio::time::timeout(Duration::from_secs(20), cmd.output())
        .await
        .expect("bare finished")
        .expect("spawn bare");
    crate::common::assert_success(&output);
    output
}

async fn bare_exec_todo_stdin_json_and_tail_session() {
    let env = E2eEnvBuilder::new()
        .build_headless()
        .await
        .expect("headless env");

    // 1. Persisted `--bare --json` + todo + completion check + `tail-session` parity.
    env.fake.push_scripts([
        tool_step(
            "todo",
            json!({"ops": [{"op": "add", "content": "Verify the bare run"}]}),
        ),
        text_step("draft"),
        text_step("BARE_TODO_WRITTEN"),
    ]);
    let db = env.backend.project().join("bare.db");
    let output = run_bare(
        &env,
        Some(&db),
        true,
        &["--time-budget", "300"],
        "track a completion criterion",
    )
    .await;
    let stdout = std::str::from_utf8(&output.stdout).unwrap();
    assert!(stdout.ends_with('\n'));
    let envelopes: Vec<Envelope> = stdout
        .lines()
        .map(|line| serde_json::from_str(line).expect("JSONL envelope"))
        .collect();
    let Event::SessionCreated { session, .. } = envelopes.first().unwrap().event else {
        panic!("first event must create the session");
    };
    for (index, envelope) in envelopes.iter().enumerate() {
        assert_eq!(envelope.seq.0, index as u64 + 1);
        assert_eq!(envelope.event.session(), Some(session));
    }
    let todo_call = envelopes
        .iter()
        .find_map(|e| match &e.event {
            Event::ToolCallRequested { call, name, .. } if name.as_str() == "todo" => Some(*call),
            _ => None,
        })
        .expect("todo call recorded");
    assert!(envelopes.iter().any(|e| matches!(
        &e.event,
        Event::ToolResult { call, output, .. }
            if *call == todo_call
                && output == "Current todos:\n- #1 [pending] Verify the bare run"
    )));
    assert!(envelopes.iter().any(|e| matches!(
        &e.event,
        Event::TextReplace { text, .. } if text == "BARE_TODO_WRITTEN"
    )));
    assert_eq!(
        envelopes.iter().rev().find_map(|e| match e.event {
            Event::MessageFinished { role, .. } => Some(role),
            _ => None,
        }),
        Some(Role::Assistant)
    );

    let requests = env.fake.requests();
    assert_eq!(requests.len(), 3);
    assert!(
        requests[1]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|msg| {
                msg["role"] == "tool"
                    && msg["content"] == "Current todos:\n- #1 [pending] Verify the bare run"
            })
    );
    assert!(
        requests[2]["messages"].as_array().unwrap().last().unwrap()["content"]
            .as_str()
            .is_some_and(|text| text.starts_with("[hya] Completion check"))
    );

    // `session events` matches `--json` byte-for-byte.
    let mut tail = env.command();
    tail.arg("--db")
        .arg(&db)
        .args(["session", "events"])
        .arg(session.to_string());
    let replay = tokio::time::timeout(Duration::from_secs(20), tail.output())
        .await
        .expect("tail finished")
        .expect("spawn tail");
    assert!(replay.status.success());
    assert_eq!(output.stdout, replay.stdout);

    // 2. In-memory `--bare --json` (no `--db`).
    env.fake.push_scripts([
        text_step("IN_MEMORY_BARE_OK"),
        text_step("IN_MEMORY_BARE_OK"),
    ]);
    let mem_out = run_bare(&env, None, true, &[], "in memory bare").await;
    let mem_str = std::str::from_utf8(&mem_out.stdout).unwrap();
    assert!(mem_str.contains("IN_MEMORY_BARE_OK"));

    // 3. Stdin `-` preserves UTF-8 and whitespace verbatim.
    let reqs_before = env.fake.request_count();
    env.fake.push_scripts([
        text_step("STDIN_PROMPT_RECEIVED"),
        text_step("STDIN_PROMPT_RECEIVED"),
    ]);
    let prompt = "  Summarize café notes.\nKeep the original spacing.\n";
    let input = env.backend.root.join("prompt.txt");
    std::fs::write(&input, format!("{prompt}\n")).unwrap();
    let mut stdin_cmd = env.command();
    stdin_cmd
        .args(["--model", "fake/model", "--yolo", "--db"])
        .arg(env.backend.root.join("stdin.db"))
        .args(["exec", "--bare", "-"])
        .stdin(std::fs::File::open(&input).unwrap());
    let stdin_out = tokio::time::timeout(Duration::from_secs(20), stdin_cmd.output())
        .await
        .expect("stdin bare finished")
        .expect("spawn stdin bare");
    crate::common::assert_success(&stdin_out);
    let stdin_stdout = String::from_utf8_lossy(&stdin_out.stdout);
    assert!(
        stdin_stdout.contains("STDIN_PROMPT_RECEIVED"),
        "{stdin_stdout}"
    );
    let stdin_req = &env.fake.requests()[reqs_before];
    let user_msg = stdin_req["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|msg| msg["role"] == "user")
        .expect("user message");
    assert_eq!(user_msg["content"], prompt);

    // 4. Under `--time-budget`, the deliverable gate keeps the run going while a path the
    //    request names, absent at the start, is still missing.
    let reqs_before = env.fake.request_count();
    let out = env.backend.root.join("gate-out.txt");
    env.fake.push_scripts([
        text_step("done early"),
        tool_step(
            "bash",
            json!({ "command": format!("printf ok > '{}'", out.display()) }),
        ),
        text_step("WROTE"),
        text_step("GATE_DONE"),
    ]);
    let gate_prompt = format!("Write ok to `{}`.", out.display());
    run_bare(&env, None, false, &["--time-budget", "300"], &gate_prompt).await;
    assert_eq!(std::fs::read_to_string(&out).unwrap(), "ok");
    let requests = &env.fake.requests()[reqs_before..];
    let last = |i: usize| {
        requests[i]["messages"].as_array().unwrap().last().unwrap()["content"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    assert_eq!(requests.len(), 4);
    let gate = last(1);
    assert!(
        gate.contains("did not exist when the run started")
            && gate.contains(&out.display().to_string()),
        "{gate}"
    );
    assert!(last(3).starts_with("[hya] Completion check"));
}

async fn core_refuses_shell_turns_without_a_bundle() {
    let env = E2eEnvBuilder::new()
        .bare(true)
        .agent("hya-bare")
        .build()
        .await
        .unwrap();
    let session = env.create_session().await.unwrap();
    let response = reqwest::Client::new()
        .post(format!("{}/v2/sessions/{session}/turns", env.backend.url))
        .json(&json!({ "shell": { "command": "printf bad > shell.txt" } }))
        .send()
        .await
        .unwrap();
    assert!(!response.status().is_success());
    assert!(response.text().await.unwrap().contains("hya/direct-shell"));
    assert!(!env.backend.project().join("shell.txt").exists());
    assert!(env.fake.requests().is_empty());
}
