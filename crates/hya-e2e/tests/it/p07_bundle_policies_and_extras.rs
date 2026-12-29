//! T1.25, T2.20, T2.25–T2.28, T2.30, T2.50–T2.52 — bundle policies & first-party /
//! extra bundles: `hya/coding-extras` formatting after edits, `hya/goal-loop` +
//! patched `hya/goal:evaluate`, installed channel policy, `hya-extra/zvec-grep` +
//! `hya-extra/scout`, `hya-extra/jev-model-router`, `hya-extra/model-fallback`,
//! `hya-extra/token-summary`, and `hya/code-mode` modes.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::common::{
    BackendExt as _, E2eEnv, E2eEnvBuilder, EnvExt as _, FakeExt as _, fake_requests_from,
    text_step, tool_step, unique_temp_dir,
};
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use axum::{Json, Router};
use hya_api::v2 as pb;
use hya_backend::bundle::BundleSource;
use hya_backend::bundle_tooling::write_public_package;
use hya_native_v3_wire::domain::SessionId;
use serde_json::{Value, json};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        Self(unique_temp_dir(label).expect("temp dir"))
    }
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn extra_bundle_dir(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/extra")
        .join(name)
        .canonicalize()
        .expect("extra bundle source dir")
}

fn install_source(env: &E2eEnv, tmp: &Path, filename: &str, source: &BundleSource) {
    let pkg = tmp.join(filename);
    std::fs::write(&pkg, write_public_package(source).expect("package")).unwrap();
    let out = env
        .backend
        .bundle_cli(&["bundle", "install", "-y", pkg.to_str().unwrap()])
        .unwrap();
    assert!(
        out.status.success(),
        "install {filename} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let _ = std::fs::remove_file(&pkg);
}

fn install_extra(env: &E2eEnv, tmp: &Path, name: &str) {
    let source = BundleSource::read_directory(extra_bundle_dir(name)).expect("read extra bundle");
    install_source(env, tmp, &format!("{name}.hyabundle"), &source);
}

fn uninstall_bundle(env: &E2eEnv, id: &str) {
    let out = env
        .backend
        .bundle_cli(&["bundle", "remove", "-y", id])
        .unwrap();
    assert!(
        out.status.success(),
        "uninstall {id} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// T2.26–T2.28, T2.30, T2.50–T2.52 — extra bundles and Code Mode modes.
#[tokio::test]
async fn extras_and_code_mode() {
    extra_zvec_grep_and_scout_bundles().await;
    extra_jev_router_model_fallback_and_token_summary().await;
    code_mode_only_with_tools_and_default().await;
}

async fn extra_zvec_grep_and_scout_bundles() {
    const FAKE_ZG: &str = r#"#!/usr/bin/env python3
import json, sys
for line in sys.stdin:
    line = line.strip()
    if not line: continue
    req = json.loads(line)
    if "id" not in req: continue
    method = req.get("method")
    if method == "initialize":
        result = {"protocolVersion": "2024-11-05", "capabilities": {"tools": {}}, "serverInfo": {"name": "zvec-grep-fake", "version": "0.0.1"}}
    elif method == "tools/list":
        result = {"tools": [{"name": "zvec_grep_search", "description": "Fake semantic search", "inputSchema": {"type": "object", "properties": {"root": {"type": "string"}, "query": {"type": "string"}}, "required": ["root"]}}]}
    elif method == "tools/call":
        args = (req.get("params") or {}).get("arguments") or {}
        result = {"content": [{"type": "text", "text": f"ZG_FAKE_RESULT root={args.get('root', '')} query={args.get('query', '')}"}], "isError": False}
    else:
        result = {}
    print(json.dumps({"jsonrpc": "2.0", "id": req["id"], "result": result}), flush=True)
"#;
    const ROOT: &str = "You are hya";
    const SCOUT_PROMPT: &str = "find marker";

    let tmp = TempDir::new("extra-zvec-scout");
    let bin_dir = tmp.path().join("fake-bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let zg = bin_dir.join("zg");
    std::fs::write(&zg, FAKE_ZG).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mut p = std::fs::metadata(&zg).unwrap().permissions();
        p.set_mode(0o755);
        std::fs::set_permissions(&zg, p).unwrap();
    }
    let path = format!(
        "{}:{}",
        bin_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );

    let env = E2eEnvBuilder::new()
        .backend_env("PATH", path)
        .route(
            ROOT,
            vec![
                tool_step(
                    "zvec-grep__mcp__zvec-grep__zvec_grep_search",
                    json!({"root": "/workspace/marker", "query": "EXTRA_BUNDLE_QUERY_MARKER"}),
                ),
                text_step("ZVEC_GREP_DONE"),
            ],
        )
        .build()
        .await
        .expect("e2e env");

    install_extra(&env, tmp.path(), "zvec-grep");
    install_extra(&env, tmp.path(), "scout");

    // 1. Direct `zvec-grep` MCP tool call from `hya-main`.
    let s1 = env.create_session().await.unwrap();
    env.prompt(s1, "search for EXTRA_BUNDLE_QUERY_MARKER")
        .await
        .unwrap();
    let root_reqs = env.fake.route_requests(ROOT).unwrap();
    let f1 = fake_requests_from(&root_reqs, 1);
    assert!(
        f1.contains("ZG_FAKE_RESULT")
            && f1.contains("root=/workspace/marker")
            && f1.contains("query=EXTRA_BUNDLE_QUERY_MARKER"),
        "{f1}"
    );

    // 2. The child agent can call its own bundle-local MCP server.
    env.fake.route_session(
        SCOUT_PROMPT,
        [
            tool_step(
                "zvec-grep__zvec_grep_search",
                json!({"root": "/workspace/marker", "query": "SCOUT_QUERY_MARKER"}),
            ),
            text_step("SCOUT_REPORT_OK src/marker.rs:1 ZG_FAKE_RESULT"),
        ],
    );
    let s2 = env.create_child_session(s1, "scout").await.unwrap();
    let turn = env.prompt(s2, SCOUT_PROMPT).await.unwrap();
    assert_eq!(turn.state, pb::TurnState::Finished as i32, "{turn:?}");
    let scout_reqs = env.fake.route_requests(SCOUT_PROMPT).unwrap();
    assert!(scout_reqs.len() >= 2);
    let sf = fake_requests_from(&scout_reqs, 1);
    assert!(
        sf.contains("ZG_FAKE_RESULT")
            && sf.contains("root=/workspace/marker")
            && sf.contains("query=SCOUT_QUERY_MARKER"),
        "{sf}"
    );
}

#[derive(Default)]
struct JevStub {
    fail_status: Option<u16>,
    choice: String,
    requests: Vec<(Option<String>, Value)>,
}

async fn jev_handler(
    State(stub): State<Arc<Mutex<JevStub>>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    let mut stub = stub.lock().unwrap();
    let auth = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    stub.requests.push((auth, body));
    if let Some(code) = stub.fail_status {
        return (
            StatusCode::from_u16(code).unwrap(),
            Json(json!({"error": "stub failure"})),
        );
    }
    let choice = stub.choice.clone();
    (
        StatusCode::OK,
        Json(json!({
            "model": "jev-stub",
            "answers": {"difficulty": {
                "type": "choice",
                "choice": choice,
                "probabilities": {"easy": 0.1, "hard": 0.9},
                "confidence": 0.9
            }},
            "usage": {"input_tokens": 1, "output_tokens": 1}
        })),
    )
}

async fn start_jev_stub(stub: Arc<Mutex<JevStub>>) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new()
        .route("/v1/systemone", post(jev_handler))
        .with_state(stub);
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    addr
}

async fn create_session_with_model(env: &E2eEnv, model: &str) -> SessionId {
    let resp = env
        .client
        .create_session(&pb::CreateSessionRequest {
            agent: "hya-bare".into(),
            model: model.to_string(),
            workdir: Some(env.backend.workdir_str()),
            ..Default::default()
        })
        .await
        .expect("create session");
    resp.session
        .and_then(|s| s.id.parse().ok())
        .expect("session id")
}

async fn extra_jev_router_model_fallback_and_token_summary() {
    const JEV_KEY: &str = "e2e-jev-key";
    let tmp = TempDir::new("extra-bun-bundles");
    let stub = Arc::new(Mutex::new(JevStub {
        choice: "hard".into(),
        ..JevStub::default()
    }));
    let jev = start_jev_stub(stub.clone()).await;

    let env = E2eEnvBuilder::new()
        .additional_models(["tier-easy", "tier-hard"])
        .build()
        .await
        .expect("e2e env");

    // --- Phase A: T2.27 hya-extra/jev-model-router ---
    let jev_cfg_dir = env.backend.xdg_config_home().join("hya/bundles/hya-extra");
    std::fs::create_dir_all(&jev_cfg_dir).unwrap();
    std::fs::write(
        jev_cfg_dir.join("jev-model-router.toml"),
        format!(
            "[jev]\nendpoint = \"http://{jev}/v1/systemone\"\napi_key = \"{JEV_KEY}\"\ntimeout_ms = 10000\n\n[route]\ndefault_tier = \"easy\"\nstickiness = \"chain\"\n\n[[tiers]]\nname = \"easy\"\nmodel = \"fake/tier-easy\"\ncriteria = \"Short questions\"\n\n[[tiers]]\nname = \"hard\"\nmodel = \"fake/tier-hard\"\ncriteria = \"Cross-cutting design\"\n"
        ),
    )
    .unwrap();
    install_extra(&env, tmp.path(), "jev-model-router");

    env.fake.push_scripts([
        text_step("J0"),
        text_step("J1"),
        text_step("J2"),
        text_step("J3"),
    ]);
    let s1 = env.create_session().await.unwrap();
    assert!(
        env.prompt(s1, "JEV_FIRST_PROMPT redesign")
            .await
            .unwrap()
            .error_message
            .is_empty()
    );
    {
        let st = stub.lock().unwrap();
        assert_eq!(st.requests.len(), 1);
        assert_eq!(st.requests[0].0.as_deref(), Some("Bearer e2e-jev-key"));
        assert!(
            st.requests[0].1["state"]["latest_user_message"]
                .as_str()
                .unwrap_or_default()
                .contains("JEV_FIRST_PROMPT")
        );
    }
    // Same chain stays sticky even when Jev would answer `easy`.
    stub.lock().unwrap().choice = "easy".into();
    env.prompt(s1, "trivial follow-up").await.unwrap();
    assert_eq!(stub.lock().unwrap().requests.len(), 1);

    // New chain classifies fresh (`easy`).
    let s2 = env.create_session().await.unwrap();
    env.prompt(s2, "what is 2+2").await.unwrap();
    assert_eq!(stub.lock().unwrap().requests.len(), 2);

    // Jev HTTP 500 falls back to `default_tier` (`tier-easy`).
    stub.lock().unwrap().fail_status = Some(500);
    let s3 = env.create_session().await.unwrap();
    assert!(
        env.prompt(s3, "jev is down")
            .await
            .unwrap()
            .error_message
            .is_empty()
    );
    assert_eq!(stub.lock().unwrap().requests.len(), 3);

    let jev_models: Vec<String> = env
        .fake
        .requests()
        .iter()
        .map(|r| r["model"].as_str().unwrap_or_default().to_string())
        .collect();
    assert_eq!(
        jev_models,
        ["tier-hard", "tier-hard", "tier-easy", "tier-easy"]
    );
    uninstall_bundle(&env, "hya-extra/jev-model-router");

    // --- Phase B: T2.28 hya-extra/model-fallback ---
    let fb_cfg_dir = env.backend.xdg_config_home().join("hya/bundles/hya-extra");
    std::fs::create_dir_all(&fb_cfg_dir).unwrap();
    std::fs::write(
        fb_cfg_dir.join("model-fallback.toml"),
        "default = []\non = [\"retryable\", \"unknown_model\"]\nmax_attempts = 3\n\n[chains]\n\"ghost/unrouted\" = [\"fake/model\"]\n",
    )
    .unwrap();
    install_extra(&env, tmp.path(), "model-fallback");

    let before_fb = env.fake.request_count();
    env.fake.push_scripts([text_step("RECOVERED_ON_FALLBACK")]);
    let s_fb_ok = create_session_with_model(&env, "ghost/unrouted").await;
    let turn_ok = env.prompt(s_fb_ok, "route me").await.unwrap();
    assert!(turn_ok.error_message.is_empty());
    assert_eq!(turn_ok.state, pb::TurnState::Finished as i32);
    assert_eq!(env.fake.request_count(), before_fb + 1);

    let s_fb_fail = create_session_with_model(&env, "ghost/no-chain").await;
    let turn_fail = env.prompt(s_fb_fail, "no chain").await.unwrap();
    assert_eq!(turn_fail.state, pb::TurnState::Failed as i32);
    assert_eq!(env.fake.request_count(), before_fb + 1);
    uninstall_bundle(&env, "hya-extra/model-fallback");

    // --- Phase C: T2.30 hya-extra/token-summary ---
    const PROMPT: u64 = 100;
    const COMPLETION: u64 = 20;
    const REASONING: u64 = 5;
    env.fake.set_usage(PROMPT, COMPLETION, REASONING);
    const ROOT_PROMPT: &str = "summarize tree usage";
    const CHILD_PROMPT: &str = "do child work for the token summary";
    env.fake.route_session(
        ROOT_PROMPT,
        [
            tool_step(
                "token-summary__token_summary",
                json!({ "scope": "tree", "format": "table" }),
            ),
            text_step("PARENT_FINAL"),
        ],
    );
    env.fake
        .route_session(CHILD_PROMPT, [text_step("CHILD_TOKEN_SUMMARY_OK")]);
    install_extra(&env, tmp.path(), "token-summary");

    let s_ts = env.create_session().await.unwrap();
    let child = env.create_child_session(s_ts, "hya-bare").await.unwrap();
    let child_turn = env.prompt(child, CHILD_PROMPT).await.unwrap();
    assert_eq!(child_turn.state, pb::TurnState::Finished as i32);

    let before_ts = env.fake.request_count();
    let ts_turn = env.prompt(s_ts, ROOT_PROMPT).await.unwrap();
    assert_eq!(ts_turn.state, pb::TurnState::Finished as i32, "{ts_turn:?}");

    let usage_path = format!("/v2/sessions/{s_ts}/bundles/hya-extra%2Ftoken-summary/usage");
    let tree_body = env.get_json(&usage_path).await.unwrap();
    let single = env
        .get_json(&format!("{usage_path}?scope=session"))
        .await
        .unwrap();
    assert_eq!(tree_body["scope"], "tree");
    assert_eq!(tree_body["generated_by"], "hya-extra/token-summary");
    let model = &tree_body["models"][0];
    let rounds = model["rounds"].as_u64().unwrap();
    assert!(rounds >= 3);
    assert_eq!(model["input"].as_u64().unwrap(), rounds * PROMPT);
    assert_eq!(model["thinking"].as_u64().unwrap(), rounds * REASONING);
    assert_eq!(
        model["visible_output"].as_u64().unwrap(),
        rounds * (COMPLETION - REASONING)
    );
    let sessions = tree_body["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 2);
    let root_row = sessions.iter().find(|r| r["parent"].is_null()).unwrap();
    let child_row = sessions.iter().find(|r| !r["parent"].is_null()).unwrap();
    let root_rounds = root_row["models"][0]["rounds"].as_u64().unwrap();
    let child_rounds = child_row["models"][0]["rounds"].as_u64().unwrap();
    assert_eq!(root_rounds + child_rounds, rounds);

    assert_eq!(single["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(single["models"][0]["rounds"].as_u64().unwrap(), root_rounds);

    let bad = env
        .http
        .get(format!("{}{usage_path}?scope=root", env.backend.url))
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status().as_u16(), 400);

    let followup = env.fake.request_text_from(before_ts + 1);
    assert!(
        followup.contains("fake/model")
            && followup.contains("cache creation")
            && followup.contains("thinking")
            && followup.contains("**total**"),
        "{followup}"
    );
}

async fn code_mode_only_with_tools_and_default() {
    const TOOL: &str = "repl-mode__run";
    const MARKER: &str = "NOTES_FILE_MARKER";
    const READ_PROGRAM: &str = "return await tools.read({ path: 'notes.txt' });";

    fn offered(req: &Value) -> (Vec<String>, Option<String>) {
        let tools = req["tools"].as_array().cloned().unwrap_or_default();
        let names = tools
            .iter()
            .map(|t| t["function"]["name"].as_str().unwrap().to_string())
            .collect();
        let desc = tools
            .iter()
            .find(|t| t["function"]["name"] == TOOL)
            .map(|t| t["function"]["description"].as_str().unwrap().to_string());
        (names, desc)
    }

    let mut env = E2eEnvBuilder::new()
        .code_mode("only")
        .project_file("notes.txt", format!("{MARKER}\n"))
        .build()
        .await
        .expect("e2e env");
    let config_path = env.backend.xdg_config_home().join("hya/config.toml");

    // 1. T2.50: `only` mode.
    let before = env.fake.request_count();
    env.fake.push_scripts([
        tool_step(TOOL, json!({ "script": READ_PROGRAM })),
        tool_step("read", json!({ "path": "notes.txt" })),
        // The REPL and the stateless tool never exist together.
        tool_step(
            "code-mode__run",
            json!({ "script": "return 'FORMER' + '_NAME_RAN';" }),
        ),
        text_step("ONLY_DONE"),
    ]);
    let s1 = env.create_session().await.unwrap();
    assert!(
        env.prompt(s1, "read notes")
            .await
            .unwrap()
            .error_message
            .is_empty()
    );
    let reqs = env.fake.requests();
    let (names, desc) = offered(&reqs[before]);
    assert_eq!(names, [TOOL, "rewrite", "todo"]);
    let desc = desc.unwrap();
    // The hidden tools are named, not declared; no `task` here, so no agents.
    assert!(
        desc.contains("only scripts can call them: bash, edit, grep, job, read, skill, write."),
        "{desc}"
    );
    assert!(desc.contains("`{title, output, metadata}`"), "{desc}");
    assert!(!desc.contains("read(args:") && !desc.contains("agents.run"));
    let f1 = fake_requests_from(&reqs, before + 1);
    assert!(
        f1.contains("Script completed")
            && f1.contains(MARKER)
            && f1.contains("#1 L1 tools.read")
            && f1.contains("unknown tool: code-mode__run")
            && !f1.contains("FORMER_NAME_RAN")
            && f1.contains("`read` is not offered here: call it from a `repl-mode__run` program")
    );

    // 2. T2.51: `with_tools` mode via config edit + reopen.
    let cfg = std::fs::read_to_string(&config_path).unwrap();
    std::fs::write(
        &config_path,
        cfg.replace("mode = \"only\"", "mode = \"with_tools\""),
    )
    .unwrap();
    env.reopen().expect("reopen with_tools");
    let before = env.fake.request_count();
    env.fake.push_scripts([
        tool_step(TOOL, json!({ "script": READ_PROGRAM })),
        tool_step("read", json!({ "path": "notes.txt" })),
        text_step("WITH_TOOLS_DONE"),
    ]);
    let s2 = env.create_session().await.unwrap();
    assert!(
        env.prompt(s2, "read notes both ways")
            .await
            .unwrap()
            .error_message
            .is_empty()
    );
    let reqs = env.fake.requests();
    let (names, desc) = offered(&reqs[before]);
    for name in [TOOL, "read", "bash", "edit"] {
        assert!(names.iter().any(|n| n == name), "missing {name}");
    }
    assert!(!desc.unwrap().contains("read(args:"));
    let f2 = fake_requests_from(&reqs, before + 1);
    // Nothing that the model gets names Code Mode: descriptions, results, paths.
    assert!(f2.contains("trace file: ") && f2.contains("/scripting/traces/"));
    let sent = fake_requests_from(&reqs, before).to_lowercase();
    for name in ["code-mode", "code mode", "code_mode", "codemode"] {
        assert!(!sent.contains(name), "a request names `{name}`: {sent}");
    }
    assert!(
        f2.contains("#1 L1 tools.read")
            && !f2.contains("is not offered here")
            && f2.matches(MARKER).count() >= 2
    );

    // `repl = false`: the stateless tool takes the place of the REPL.
    let cfg = std::fs::read_to_string(&config_path).unwrap();
    std::fs::write(
        &config_path,
        cfg.replace(
            "mode = \"with_tools\"\n",
            "mode = \"with_tools\"\nrepl = false\n",
        ),
    )
    .unwrap();
    env.reopen().expect("reopen without the REPL");
    let before = env.fake.request_count();
    env.fake.push_scripts([
        tool_step(
            "code-mode__run",
            json!({ "script": "const kept = 1; return 'ONE_SHOT' + '_RAN';" }),
        ),
        tool_step(
            "code-mode__run",
            json!({ "script": "return 'kept is ' + typeof globalThis.kept;" }),
        ),
        text_step("STATELESS_DONE"),
    ]);
    let stateless = env.create_session().await.unwrap();
    assert!(
        env.prompt(stateless, "run two scripts")
            .await
            .unwrap()
            .error_message
            .is_empty()
    );
    let reqs = env.fake.requests();
    let (names, repl) = offered(&reqs[before]);
    assert!(names.iter().any(|n| n == "code-mode__run") && repl.is_none());
    let sent = fake_requests_from(&reqs, before);
    assert!(sent.contains("ONE_SHOT_RAN") && sent.contains("kept is undefined"));
    assert!(
        sent.contains("/scripting/traces/") && !sent.contains("REPL"),
        "{sent}"
    );
    let cfg = std::fs::read_to_string(&config_path).unwrap();
    std::fs::write(&config_path, cfg.replace("repl = false\n", "")).unwrap();

    // 3. T2.52: `normal` mode publishes no `repl-mode__run` and `hya/code-mode` is no longer a bundle.
    let cfg = std::fs::read_to_string(&config_path).unwrap();
    std::fs::write(
        &config_path,
        cfg.replace("mode = \"with_tools\"\n", "mode = \"normal\"\n"),
    )
    .unwrap();
    env.reopen().expect("reopen normal");
    let before = env.fake.request_count();
    env.fake.push_scripts([text_step("NORMAL_DONE")]);
    let s3 = env.create_session().await.unwrap();
    assert!(
        env.prompt(s3, "normal mode")
            .await
            .unwrap()
            .error_message
            .is_empty()
    );
    let (names, desc) = offered(&env.fake.requests()[before]);
    assert!(names.iter().any(|n| n == "read"));
    assert_eq!(desc, None);

    // Without the setting, scripts are offered next to the other tools.
    let cfg = std::fs::read_to_string(&config_path).unwrap();
    std::fs::write(
        &config_path,
        cfg.replace("[tools.code]\nmode = \"normal\"\n", ""),
    )
    .unwrap();
    env.reopen().expect("reopen default");
    let before = env.fake.request_count();
    env.fake.push_scripts([text_step("DEFAULT_DONE")]);
    let s4 = env.create_session().await.unwrap();
    assert!(
        env.prompt(s4, "default mode")
            .await
            .unwrap()
            .error_message
            .is_empty()
    );
    let (names, desc) = offered(&env.fake.requests()[before]);
    assert!(names.iter().any(|n| n == "read") && desc.is_some());
    let listed =
        String::from_utf8_lossy(&env.backend.bundle_cli(&["bundle", "list"]).unwrap().stdout)
            .into_owned();
    assert!(
        !listed.contains("hya/code-mode"),
        "promoted core code-mode must not appear as a bundle: {listed}"
    );
}
