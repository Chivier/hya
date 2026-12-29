//! End-to-end Tier 1 (in-process) and Tier 2 (cross-binary `SCM_RIGHTS` + SQLite
//! single-writer handoff) hot-reload integration tests against real `hya` daemon processes.

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hya_backend::store::{DatabasePaths, database_paths};
use serde_json::{Value, json};

use crate::common::{
    Daemons, MOCK_CONFIG, Scratch, TestResult, assert_success, configure_mock, run_bounded,
    serve_mock_llm, wait_until,
};

fn serve(scratch: &Scratch, db: &Path, args: &[&str]) -> Command {
    let mut cmd = scratch.hya_with_runtime();
    cmd.arg("server").args(args).arg("--db").arg(db);
    cmd
}

fn daemon_paths(db: &Path) -> Result<DatabasePaths, Box<dyn std::error::Error>> {
    let db = db.to_str().ok_or("non-UTF-8 database path")?;
    database_paths(db)?.ok_or_else(|| "expected a file-backed database".into())
}

fn run(scratch: &Scratch, db: &Path, args: &[&str]) -> Result<Output, Box<dyn std::error::Error>> {
    run_bounded(&mut serve(scratch, db, args), Duration::from_secs(60))
}

fn json_out(out: &Output) -> Result<Value, Box<dyn std::error::Error>> {
    Ok(serde_json::from_slice(&out.stdout)?)
}

fn pid_of(v: &Value) -> Result<i32, Box<dyn std::error::Error>> {
    Ok(i32::try_from(v["pid"].as_i64().ok_or("missing pid")?)?)
}

fn alive(pid: i32) -> bool {
    // SAFETY: signal 0 only checks process existence.
    unsafe { libc::kill(pid, 0) == 0 }
}

fn authority(url: &str) -> Result<&str, Box<dyn std::error::Error>> {
    Ok(url
        .strip_prefix("http://")
        .ok_or("not http url")?
        .trim_end_matches('/'))
}

fn http_json(
    url: &str,
    method: &str,
    path: &str,
    body: Option<&Value>,
) -> Result<(u16, Value), Box<dyn std::error::Error>> {
    let mut s = TcpStream::connect(authority(url)?)?;
    s.set_read_timeout(Some(Duration::from_secs(15)))?;
    let payload = body.map(serde_json::to_vec).transpose()?;
    let body_bytes = payload.as_deref().unwrap_or(&[]);
    write!(
        s,
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body_bytes.len()
    )?;
    if !body_bytes.is_empty() {
        s.write_all(body_bytes)?;
    }
    let mut raw = Vec::new();
    s.read_to_end(&mut raw)?;
    let text = String::from_utf8_lossy(&raw);
    let (head, rest) = text
        .split_once("\r\n\r\n")
        .ok_or("malformed HTTP response")?;
    let status: u16 = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .ok_or("missing HTTP status")?
        .parse()?;
    let val = if rest.trim().is_empty() {
        Value::Null
    } else {
        serde_json::from_str(rest).unwrap_or_else(|_| Value::String(rest.to_owned()))
    };
    Ok((status, val))
}

fn open_sse(url: &str, session: Option<&str>) -> Result<TcpStream, Box<dyn std::error::Error>> {
    let mut s = TcpStream::connect(authority(url)?)?;
    s.set_read_timeout(Some(Duration::from_secs(10)))?;
    let path = session.map_or_else(
        || "/v2/events/stream".to_owned(),
        |id| format!("/v2/sessions/{id}/events/stream"),
    );
    write!(
        s,
        "GET {path} HTTP/1.1\r\nHost: localhost\r\nAccept: text/event-stream\r\n\r\n"
    )?;
    let mut head = [0u8; 64];
    let n = s.read(&mut head)?;
    assert!(
        String::from_utf8_lossy(&head[..n]).starts_with("HTTP/1.1 200"),
        "{}SSE did not return 200",
        if session.is_some() { "session " } else { "" }
    );
    Ok(s)
}

fn read_sse_until(
    stream: &mut TcpStream,
    needle: &str,
    timeout: Duration,
) -> Result<String, Box<dyn std::error::Error>> {
    stream.set_read_timeout(Some(Duration::from_millis(200)))?;
    let deadline = Instant::now() + timeout;
    let mut acc = String::new();
    let mut buf = [0u8; 4096];
    while Instant::now() < deadline {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                acc.push_str(&String::from_utf8_lossy(&buf[..n]));
                if acc.contains(needle) {
                    return Ok(acc);
                }
            }
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(err) => return Err(err.into()),
        }
    }
    Err(format!("timed out waiting for `{needle}` in SSE stream; saw:\n{acc}").into())
}

fn parse_u64_field(v: &Value, key: &str) -> u64 {
    v[key]
        .as_u64()
        .or_else(|| v[key].as_str().and_then(|s| s.parse().ok()))
        .unwrap_or(0)
}

struct GatedMockLlm {
    url: String,
    hit_rx: std::sync::mpsc::Receiver<()>,
    release: std::sync::mpsc::Sender<()>,
}

/// Start a minimal local OpenAI-compatible mock server that blocks the first chat/responses
/// request on a barrier so tests can trigger a Tier 2 upgrade deterministically mid-turn.
fn start_gated_mock_llm() -> Result<GatedMockLlm, Box<dyn std::error::Error>> {
    let lis = TcpListener::bind("127.0.0.1:0")?;
    let addr = lis.local_addr()?;
    let (hit_tx, hit_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let release_rx = Arc::new(Mutex::new(Some(release_rx)));

    serve_mock_llm(lis, move |body_text| {
        // Gate only the actual user turn request (not background title-generation side calls).
        if body_text.contains("hello mid-turn") || body_text.contains("hold open for cancel") {
            let gate = release_rx.lock().ok().and_then(|mut g| g.take());
            if let Some(rx) = gate {
                let _ = hit_tx.send(());
                // Failsafe only: tests release (or cancel) explicitly. Sized to keep a
                // turn pinned across a chained multi-generation upgrade on a slow host.
                let _ = rx.recv_timeout(Duration::from_secs(60));
            }
        }

        concat!(
            "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"hello from gated mock\"},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":4,\"total_tokens\":9}}\n\n",
            "data: [DONE]\n\n"
        )
    });

    Ok(GatedMockLlm {
        url: format!("http://{addr}/v1"),
        hit_rx,
        release: release_tx,
    })
}

#[test]
fn tier1_validates_all_files_and_watches_live_settings() -> TestResult {
    let scratch = Scratch::new("hya-hr-settings")?;
    let mut daemons = Daemons(Vec::new());
    let db = scratch.db();
    let dir = scratch.0.join("config/hya");
    std::fs::create_dir_all(&dir)?;
    let started = run(&scratch, &db, &["start", "--json"])?;
    assert_success("server start", &started);
    let info = json_out(&started)?;
    daemons.0.push(pid_of(&info)?);
    let url = info["url"].as_str().ok_or("no url")?;
    let generation = || -> Result<u64, Box<dyn std::error::Error>> {
        Ok(parse_u64_field(
            &http_json(url, "GET", "/v2/health", None)?.1,
            "generation",
        ))
    };
    let mut sse = open_sse(url, None)?;
    for (name, content) in [
        (
            "config.toml",
            "schema_version = 3\ndefault_agent = 'plan'\nreasoning = 'high'\n[context]\ncompact_max_context = 42000\n[bundles]\nsession_idle_secs = 57\n",
        ),
        ("permissions.toml", "schema_version = 1\n"),
        (
            "models.toml",
            "schema_version = 1\n[providers.mock]\nkind = 'openai'\nbase_url = 'http://127.0.0.1:1'\nmodels = ['test-model']\n",
        ),
    ] {
        let before = generation()?;
        std::fs::write(dir.join(name), content)?;
        read_sse_until(&mut sse, "catalogUpdated", Duration::from_secs(5))?;
        assert!(generation()? > before, "no generation advance for {name}");
    }
    let reload = || http_json(url, "POST", "/v2/server:reload", Some(&json!({})));
    assert_eq!(reload()?.0, 200);
    let (status, live) = http_json(url, "GET", "/v2/config", None)?;
    assert_eq!(status, 200);
    let values = &live["values"];
    assert_eq!(values["default_agent"], "plan");
    assert_eq!(values["reasoning"], "high");
    assert_eq!(values["context"]["compact_max_context"], 42000.0);
    assert_eq!(values["bundles"]["session_idle_secs"], 57.0);
    for name in ["models.toml", "permissions.toml"] {
        let path = dir.join(name);
        let saved = std::fs::read(&path)?;
        let before = generation()?;
        std::fs::write(&path, "invalid = [toml\n")?;
        let (status, error) = reload()?;
        assert_eq!(status, 400);
        assert!(error.to_string().contains("invalid_argument"));
        std::thread::sleep(Duration::from_millis(250));
        assert_eq!(generation()?, before);
        assert_eq!(http_json(url, "GET", "/v2/config", None)?.1, live);
        std::fs::write(path, saved)?;
    }
    Ok(())
}

#[test]
fn tier1_live_reload_bumps_generation_preserves_listener_and_validates_config() -> TestResult {
    let scratch = Scratch::new("hya-hr-t1")?;
    let mut daemons = Daemons(Vec::new());
    let db = scratch.db();

    let started = run(&scratch, &db, &["start", "--json"])?;
    assert_success("server start", &started);
    let info = json_out(&started)?;
    let pid = pid_of(&info)?;
    daemons.0.push(pid);
    let url = info["url"].as_str().ok_or("no url")?.to_owned();

    // 1. Verify initial /v2/health & /v2/location generation metadata.
    let (st, health) = http_json(&url, "GET", "/v2/health", None)?;
    assert_eq!(st, 200);
    assert_eq!(health["ok"], Value::Bool(true));
    assert_eq!(parse_u64_field(&health, "generation"), 1);
    let inst1 = health["instanceId"]
        .as_str()
        .ok_or("no instanceId")?
        .to_owned();
    assert!(!inst1.is_empty());

    let (st, loc) = http_json(&url, "GET", "/v2/location", None)?;
    assert_eq!(st, 200);
    assert_eq!(parse_u64_field(&loc, "generation"), 1);
    assert_eq!(loc["instanceId"].as_str(), Some(inst1.as_str()));
    assert!(!loc["tuiBuildId"].as_str().unwrap_or_default().is_empty());

    // 2. Open SSE stream, trigger `hya server reload --json`, verify generation bumps with same PID.
    let mut sse = open_sse(&url, None)?;
    let reloaded = run(&scratch, &db, &["reload", "--json"])?;
    assert_success("server reload", &reloaded);
    let rinfo = json_out(&reloaded)?;
    assert_eq!(parse_u64_field(&rinfo, "generation"), 2);
    assert_eq!(rinfo["instanceId"].as_str(), Some(inst1.as_str()));
    assert!(alive(pid));
    let seen = read_sse_until(&mut sse, "catalogUpdated", Duration::from_secs(5))?;
    assert!(
        seen.contains("\"generation\":\"2\"") || seen.contains("\"generation\":2"),
        "{seen}"
    );

    // 3. Trigger HTTP POST /v2/server:reload -> generation 3.
    let (st, http_rel) = http_json(&url, "POST", "/v2/server:reload", Some(&json!({})))?;
    assert_eq!(st, 200, "POST /v2/server:reload: {http_rel}");
    assert_eq!(parse_u64_field(&http_rel, "generation"), 3);

    // 4. Trigger SIGUSR1 -> generation 4 without killing server!
    // SAFETY: sending SIGUSR1 to our own child daemon pid.
    unsafe { libc::kill(pid, libc::SIGUSR1) };
    wait_until(
        "SIGUSR1 bumps generation to 4",
        Duration::from_secs(5),
        || {
            http_json(&url, "GET", "/v2/health", None)
                .ok()
                .is_some_and(|(_, h)| parse_u64_field(&h, "generation") >= 4)
        },
    )?;
    assert!(alive(pid));

    // 5. Corrupt config.toml -> POST /v2/server:reload fails atomically (400) without bumping gen.
    let cfg_path = scratch.0.join("config/hya/config.toml");
    std::fs::create_dir_all(cfg_path.parent().ok_or("cfg parent")?)?;
    std::fs::write(&cfg_path, "this is = [not valid toml\n")?;
    let (st, err_body) = http_json(&url, "POST", "/v2/server:reload", Some(&json!({})))?;
    assert_eq!(st, 400, "invalid config must fail atomically: {err_body}");
    let (_, health_after) = http_json(&url, "GET", "/v2/health", None)?;
    assert_eq!(parse_u64_field(&health_after, "generation"), 4);

    assert_success("server stop", &run(&scratch, &db, &["stop"])?);
    Ok(())
}

#[test]
fn tier2_online_binary_upgrade_transfers_fd_keeps_same_url_and_exits_idle_predecessor() -> TestResult
{
    let scratch = Scratch::new("hya-hr-t2-idle")?;
    let mut daemons = Daemons(Vec::new());
    let db = scratch.db();

    let started = run(&scratch, &db, &["start", "--json"])?;
    assert_success("server start", &started);
    let info1 = json_out(&started)?;
    let pid1 = pid_of(&info1)?;
    daemons.0.push(pid1);
    let url1 = info1["url"].as_str().ok_or("no url")?.to_owned();

    let (_, h1) = http_json(&url1, "GET", "/v2/health", None)?;
    let inst1 = h1["instanceId"].as_str().ok_or("no inst1")?.to_owned();

    // Create a session before upgrade.
    let (st, s1) = http_json(
        &url1,
        "POST",
        "/v2/sessions",
        Some(&json!({ "workdir": scratch.0.to_string_lossy() })),
    )?;
    assert_eq!(st, 200, "create session 1: {s1}");
    let s1_id = s1["session"]["id"]
        .as_str()
        .or_else(|| s1["id"].as_str())
        .ok_or("no s1 id")?
        .to_owned();

    // Open SSE stream before upgrade to verify ServerGenerationAvailable notice.
    let mut sse = open_sse(&url1, None)?;

    // Run Tier 2 online upgrade (`hya server upgrade --json`).
    let upgraded = run(&scratch, &db, &["upgrade", "--json"])?;
    assert_success("server upgrade", &upgraded);
    let info2 = json_out(&upgraded)?;
    let pid2 = pid_of(&info2)?;
    daemons.0.push(pid2);
    let url2 = info2["url"].as_str().ok_or("no url2")?.to_owned();

    // Core Tier 2 invariants: new PID, EXACT SAME URL/port via SCM_RIGHTS, new instanceId!
    assert_ne!(pid2, pid1, "upgrade must spawn a new server process");
    assert_eq!(
        url2, url1,
        "SCM_RIGHTS handoff must preserve the exact listening URL"
    );
    assert_eq!(info2["upgraded"], Value::Bool(true));

    let (st, h2) = http_json(&url1, "GET", "/v2/health", None)?;
    assert_eq!(st, 200);
    let inst2 = h2["instanceId"].as_str().ok_or("no inst2")?.to_owned();
    assert_ne!(inst2, inst1);
    assert!(parse_u64_field(&h2, "generation") >= 2);
    assert_ne!(h2["draining"], Value::Bool(true));

    // Pre-upgrade SSE stream received ServerGenerationAvailable.
    let seen = read_sse_until(
        &mut sse,
        "serverGenerationAvailable",
        Duration::from_secs(5),
    )?;
    assert!(
        seen.contains(&inst2),
        "SSE did not name new instance {inst2}: {seen}"
    );

    // With 0 active turns, predecessor exits cleanly and leaves successor's files intact.
    wait_until("idle predecessor exits", Duration::from_secs(10), || {
        !alive(pid1)
    })?;
    let paths = daemon_paths(&db)?;
    assert!(paths.discovery.exists());
    assert!(
        paths.control_socket.exists(),
        "missing {}",
        paths.control_socket.display()
    );

    // Successor serves existing session S1 and creates brand-new session S2 natively.
    let (st, s2) = http_json(
        &url1,
        "POST",
        "/v2/sessions",
        Some(&json!({ "workdir": scratch.0.to_string_lossy() })),
    )?;
    assert_eq!(st, 200, "create session 2: {s2}");
    let s2_id = s2["session"]["id"]
        .as_str()
        .or_else(|| s2["id"].as_str())
        .ok_or("no s2 id")?
        .to_owned();
    let (st, list) = http_json(&url1, "GET", "/v2/sessions", None)?;
    assert_eq!(st, 200);
    let body_str = list.to_string();
    assert!(body_str.contains(&s1_id) && body_str.contains(&s2_id));

    assert_success("server stop", &run(&scratch, &db, &["stop"])?);
    Ok(())
}

#[test]
fn tier2_upgrade_with_long_database_and_temporary_paths() -> TestResult {
    let scratch = Scratch::new("hya-hr-long-tmp")?;
    let mut daemons = Daemons(Vec::new());
    // Neither the database directory nor TMPDIR can fit in a Unix socket address.
    let tmp = scratch.0.join("long-tmp-path-".repeat(10));
    std::fs::create_dir_all(&tmp)?;
    let db = tmp.join("sessions.db");
    let invoke = |args: &[&str]| {
        let mut cmd = serve(&scratch, &db, args);
        cmd.env_remove("XDG_RUNTIME_DIR").env("TMPDIR", &tmp);
        run_bounded(&mut cmd, Duration::from_secs(60))
    };

    let started = invoke(&["start", "--json"])?;
    assert_success("server start", &started);
    let before = json_out(&started)?;
    let old_pid = pid_of(&before)?;
    daemons.0.push(old_pid);
    let url = before["url"].as_str().ok_or("missing server URL")?;

    let upgraded = invoke(&["upgrade", "--json"])?;
    assert_success("server upgrade", &upgraded);
    let after = json_out(&upgraded)?;
    let new_pid = pid_of(&after)?;
    daemons.0.push(new_pid);
    assert_eq!(after["upgraded"], true, "{after}");
    assert_ne!(new_pid, old_pid);
    assert_eq!(after["url"], url);
    let (status, health) = http_json(url, "GET", "/v2/health", None)?;
    assert_eq!(status, 200, "{health}");
    assert!(parse_u64_field(&health, "generation") >= 2);

    assert_success("server stop", &invoke(&["stop"])?);
    Ok(())
}

#[test]
fn tier2_upgrade_pins_mid_turn_session_delegates_writes_and_exits_after_reload() -> TestResult {
    let scratch = Scratch::new("hya-hr-t2-pin")?;
    let mut daemons = Daemons(Vec::new());
    let db = scratch.db();

    let mock = start_gated_mock_llm()?;

    // Configure provider pointing at our gated mock OpenAI server.
    configure_mock(&scratch, &mock.url)?;

    let started = run(&scratch, &db, &["start", "--json"])?;
    assert_success("server start", &started);
    let info1 = json_out(&started)?;
    let pid1 = pid_of(&info1)?;
    daemons.0.push(pid1);
    let url1 = info1["url"].as_str().ok_or("no url1")?.to_owned();
    let (_, h1) = http_json(&url1, "GET", "/v2/health", None)?;
    let inst1 = h1["instanceId"].as_str().ok_or("no inst1")?.to_owned();

    // Create session R and start a turn that blocks inside our gated mock LLM.
    let (st, s_r) = http_json(
        &url1,
        "POST",
        "/v2/sessions",
        Some(&json!({ "workdir": scratch.0.to_string_lossy() })),
    )?;
    assert_eq!(st, 200, "create session R: {s_r}");
    let r_id = s_r["session"]["id"]
        .as_str()
        .or_else(|| s_r["id"].as_str())
        .ok_or("no R id")?
        .to_owned();

    let (st, turn_resp) = http_json(
        &url1,
        "POST",
        &format!("/v2/sessions/{r_id}/turns"),
        Some(&json!({ "prompt": { "text": "hello mid-turn" } })),
    )?;
    assert_eq!(st, 200, "start turn R: {turn_resp}");

    // Wait until the mock LLM receives R's request (guaranteed mid-turn!).
    mock.hit_rx
        .recv_timeout(Duration::from_secs(15))
        .map_err(|_| "mock LLM never received turn R request")?;

    // Perform Tier 2 online upgrade WHILE session R is mid-turn!
    let upgraded = run(&scratch, &db, &["upgrade", "--json"])?;
    assert_success("server upgrade mid-turn", &upgraded);
    let info2 = json_out(&upgraded)?;
    let pid2 = pid_of(&info2)?;
    daemons.0.push(pid2);
    let url2 = info2["url"].as_str().ok_or("no url2")?.to_owned();
    assert_ne!(pid2, pid1);
    assert_eq!(url2, url1);

    let (_, h2) = http_json(&url1, "GET", "/v2/health", None)?;
    let inst2 = h2["instanceId"].as_str().ok_or("no inst2")?.to_owned();
    assert_ne!(inst2, inst1);

    // Predecessor G1 MUST still be alive draining session R!
    assert!(
        alive(pid1),
        "predecessor exited while pinned session R was mid-turn!"
    );

    // G2 reports R as pinned to G1 with reloadPending=true & serverUpdateAvailable=true.
    let (st, r_info) = http_json(&url1, "GET", &format!("/v2/sessions/{r_id}"), None)?;
    assert_eq!(st, 200);
    assert_eq!(r_info["reloadPending"], Value::Bool(true), "{r_info}");
    assert_eq!(
        r_info["serverUpdateAvailable"],
        Value::Bool(true),
        "{r_info}"
    );
    assert_eq!(
        r_info["pinnedServerInstance"].as_str(),
        Some(inst1.as_str())
    );

    // Only G1 has a completion receiver. G2 must not infer completion from
    // the finished user message or return ADMITTED while G1 is running.
    let turns = format!("/v2/sessions/{r_id}/turns");
    let turn_id = turn_resp["turn"]["id"].as_str().ok_or("no turn id")?;
    let turn = format!("{turns}/{turn_id}");
    let (status, current) = http_json(&url2, "GET", &turn, None)?;
    assert_eq!(status, 200, "{current}");
    assert_eq!(current["state"], "TURN_STATE_RUNNING", "{current}");
    let (status, waiting) = http_json(&url2, "POST", &format!("{turn}/wait?timeoutMs=25"), None)?;
    assert_eq!(status, 200, "{waiting}");
    assert_eq!(waiting, current);
    assert_eq!(r_info["busy"], true, "{r_info}");

    // A queued ACP prompt relies on the original v2 error to retry admission.
    let (status, busy) = http_json(
        &url2,
        "POST",
        &turns,
        Some(&json!({"prompt": {"text": "must not run"}})),
    )?;
    assert_eq!(status, 409, "{busy}");
    assert_eq!(busy["error"]["code"], "session_busy", "{busy}");

    // A brand-new session N created on url1 lands natively on G2 with reloadPending=false!
    let (st, s_n) = http_json(
        &url1,
        "POST",
        "/v2/sessions",
        Some(&json!({ "workdir": scratch.0.to_string_lossy() })),
    )?;
    assert_eq!(st, 200, "create session N on G2: {s_n}");
    let s_n_info = if s_n["session"].is_object() {
        &s_n["session"]
    } else {
        &s_n
    };
    assert_ne!(s_n_info["reloadPending"], Value::Bool(true));
    assert_eq!(
        s_n_info["pinnedServerInstance"].as_str(),
        Some(inst2.as_str())
    );

    // Release mock LLM barrier so R's turn finishes inside G1 and commits via DelegatedWriteTransport!
    let _ = mock.release.send(());

    let (status, finished) = http_json(&url2, "POST", &format!("{turn}/wait"), None)?;
    assert_eq!(status, 200, "{finished}");
    assert_eq!(finished["state"], "TURN_STATE_FINISHED", "{finished}");
    assert_eq!(finished["id"], turn_id);

    // Wait for G2 to see R's completed assistant message from SQLite AND for R's turn to settle!
    wait_until(
        "G2 observes delegated completion of R",
        Duration::from_secs(15),
        || {
            let msgs_done = http_json(&url1, "GET", &format!("/v2/sessions/{r_id}/messages"), None)
                .ok()
                .is_some_and(|(code, body)| {
                    let s = body.to_string();
                    code == 200
                        && s.contains("hello from gated mock")
                        && s.contains("FINISH_REASON")
                });
            if !msgs_done {
                return false;
            }
            // Also verify reload succeeds once the RunGuard settles in G1 (no race between
            // MessageFinished write and RunGuard drop).
            true
        },
    )?;

    // An editor can reconnect through the unchanged URL while G1 still
    // owns R. The reply must be delivered exactly once before end_turn.
    let mut acp = crate::acp_cli::Acp::start(&scratch, &db)?;
    let load = acp.call(
        "session/load",
        json!({"sessionId": r_id, "cwd": scratch.0, "mcpServers": []}),
    )?;
    assert!(load["result"].is_object(), "{load}");
    let mut reply = String::new();
    let result = acp.call_observing(
        "session/prompt",
        json!({"sessionId": r_id, "prompt": [{"type": "text", "text": "after upgrade"}]}),
        |frame| {
            let update = &frame["params"]["update"];
            if update["sessionUpdate"] == "agent_message_chunk" {
                reply.push_str(update["content"]["text"].as_str().unwrap_or_default());
            }
        },
    )?;
    assert_eq!(result["result"]["stopReason"], "end_turn", "{result}");
    assert_eq!(reply, "hello from gated mock");
    drop(acp);

    // Explicitly reload session R via POST /v2/sessions/{R}/reload on G2 -> unpins R from G1!
    let mut rel_r = Value::Null;
    wait_until(
        "reload session R settles",
        Duration::from_secs(5),
        || match http_json(
            &url1,
            "POST",
            &format!("/v2/sessions/{r_id}/reload"),
            Some(&json!({})),
        ) {
            Ok((200, body)) => {
                rel_r = body;
                true
            }
            _ => false,
        },
    )?;
    assert_ne!(rel_r["session"]["reloadPending"], Value::Bool(true));
    assert_eq!(
        rel_r["session"]["pinnedServerInstance"].as_str(),
        Some(inst2.as_str())
    );

    // Now that P = ∅, draining predecessor G1 MUST exit cleanly!
    wait_until(
        "draining predecessor exits once last pinned session unpins",
        Duration::from_secs(10),
        || !alive(pid1),
    )?;
    assert!(alive(pid2), "successor G2 must remain running");

    assert_success("server stop", &run(&scratch, &db, &["stop"])?);
    Ok(())
}

#[test]
fn tier2_upgrade_interrupt_unpins_and_corrupt_config_aborts_cleanly() -> TestResult {
    let scratch = Scratch::new("hya-hr-t2-int")?;
    let mut daemons = Daemons(Vec::new());
    let db = scratch.db();

    let mock = start_gated_mock_llm()?;
    let cfg_dir = configure_mock(&scratch, &mock.url)?;

    let started = run(&scratch, &db, &["start", "--json"])?;
    assert_success("server start", &started);
    let info1 = json_out(&started)?;
    let pid1 = pid_of(&info1)?;
    daemons.0.push(pid1);
    let url1 = info1["url"].as_str().ok_or("no url1")?.to_owned();
    let (_, h1) = http_json(&url1, "GET", "/v2/health", None)?;
    let inst1 = h1["instanceId"].as_str().ok_or("no inst1")?.to_owned();

    // 1. Pre-commit abort: corrupt config.toml causes `server upgrade` to fail in Phase A
    //    while G1 stays alive and healthy on the exact same PID and instanceId!
    std::fs::write(cfg_dir.join("config.toml"), "broken = [toml\n")?;
    let bad_upgrade = run(&scratch, &db, &["upgrade", "--json"])?;
    assert!(
        !bad_upgrade.status.success(),
        "upgrade with invalid config must fail"
    );
    assert!(alive(pid1), "G1 must survive aborted upgrade");
    let (st, h_after_abort) = http_json(&url1, "GET", "/v2/health", None)?;
    assert_eq!(st, 200);
    assert_eq!(h_after_abort["instanceId"].as_str(), Some(inst1.as_str()));

    // Restore valid config.toml.
    std::fs::write(cfg_dir.join("config.toml"), MOCK_CONFIG)?;

    // 2. Start mid-turn session R, upgrade to G2, then cancel R's turn via G2 ->
    //    G2 forwards CancelSession to G1, cancels & unpins R, and G1 exits cleanly!
    let (st, s_r) = http_json(
        &url1,
        "POST",
        "/v2/sessions",
        Some(&json!({ "workdir": scratch.0.to_string_lossy() })),
    )?;
    assert_eq!(st, 200);
    let r_id = s_r["session"]["id"].as_str().ok_or("no R id")?.to_owned();

    let (st, turn_resp) = http_json(
        &url1,
        "POST",
        &format!("/v2/sessions/{r_id}/turns"),
        Some(&json!({ "prompt": { "text": "hold open for cancel" } })),
    )?;
    assert_eq!(st, 200);
    let turn_id = turn_resp["turn"]["id"]
        .as_str()
        .ok_or("no turn id")?
        .to_owned();

    mock.hit_rx
        .recv_timeout(Duration::from_secs(15))
        .map_err(|_| "mock LLM never received turn R request")?;

    let upgraded = run(&scratch, &db, &["upgrade", "--json"])?;
    assert_success("server upgrade", &upgraded);
    let info2 = json_out(&upgraded)?;
    let pid2 = pid_of(&info2)?;
    daemons.0.push(pid2);
    let (_, h2) = http_json(&url1, "GET", "/v2/health", None)?;
    let inst2 = h2["instanceId"].as_str().ok_or("no inst2")?.to_owned();
    assert!(alive(pid1), "G1 must stay alive while R is pinned");

    // ACP cleans up using onlyIfCurrent. A stale request must not interrupt
    // the current turn or unpin the session on a draining predecessor.
    let turns = format!("/v2/sessions/{r_id}/turns");
    let (status, stale) = http_json(
        &url1,
        "POST",
        &format!("{turns}/00000000-0000-0000-0000-000000000001/cancel"),
        Some(&json!({"onlyIfCurrent": true})),
    )?;
    assert_eq!(status, 200, "{stale}");
    assert_ne!(stale["state"], "TURN_STATE_CANCELLED", "{stale}");
    let (_, current) = http_json(&url1, "GET", &format!("{turns}/{turn_id}"), None)?;
    assert_eq!(current["state"], "TURN_STATE_RUNNING", "{current}");

    // Cancel R via G2's main URL -> forwards to G1, cancels, and unpins R!
    let (st, cancel_resp) = http_json(
        &url1,
        "POST",
        &format!("/v2/sessions/{r_id}/turns/{turn_id}/cancel"),
        Some(&json!({})),
    )?;
    assert_eq!(st, 200, "cancel pinned turn via G2: {cancel_resp}");

    // G1 now has 0 pinned sessions and must exit cleanly; R now belongs to G2!
    wait_until(
        "G1 exits after pinned turn cancel",
        Duration::from_secs(10),
        || !alive(pid1),
    )?;
    let (st, r_after) = http_json(&url1, "GET", &format!("/v2/sessions/{r_id}"), None)?;
    assert_eq!(st, 200);
    assert_ne!(r_after["reloadPending"], Value::Bool(true));
    assert_eq!(
        r_after["pinnedServerInstance"].as_str(),
        Some(inst2.as_str())
    );

    assert_success("server stop", &run(&scratch, &db, &["stop"])?);
    Ok(())
}

#[test]
fn tier1_reload_session_refreshes_initial_context_when_requested() -> TestResult {
    let scratch = Scratch::new("hya-hr-t1-ctx")?;
    let mut daemons = Daemons(Vec::new());
    let db = scratch.db();

    let captured = Arc::new(Mutex::new(Vec::<String>::new()));
    let cap = Arc::clone(&captured);
    let lis = TcpListener::bind("127.0.0.1:0")?;
    let addr = lis.local_addr()?;
    serve_mock_llm(lis, move |body_text| {
        if body_text.contains("turn-one") || body_text.contains("turn-two") {
            cap.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(body_text);
        }
        concat!(
            "data: {\"id\":\"chatcmpl-ctx\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"ack\"},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"chatcmpl-ctx\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n"
        )
    });

    configure_mock(&scratch, &format!("http://{addr}/v1"))?;
    std::fs::write(scratch.0.join("AGENTS.md"), "CONTEXT_MARKER_V1\n")?;

    let started = run(&scratch, &db, &["start", "--json"])?;
    assert_success("server start", &started);
    let info = json_out(&started)?;
    let pid = pid_of(&info)?;
    daemons.0.push(pid);
    let url = info["url"].as_str().ok_or("no url")?.to_owned();

    let (st, sess) = http_json(
        &url,
        "POST",
        "/v2/sessions",
        Some(&json!({ "workdir": scratch.0.to_string_lossy() })),
    )?;
    assert_eq!(st, 200);
    let sid = sess["session"]["id"].as_str().ok_or("no sid")?.to_owned();

    let (st, _) = http_json(
        &url,
        "POST",
        &format!("/v2/sessions/{sid}/turns"),
        Some(&json!({ "prompt": { "text": "turn-one" } })),
    )?;
    assert_eq!(st, 200);
    wait_until("turn 1 finishes", Duration::from_secs(10), || {
        captured
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .any(|b| b.contains("turn-one"))
            && http_json(&url, "GET", &format!("/v2/sessions/{sid}/messages"), None)
                .ok()
                .is_some_and(|(_, m)| m.to_string().contains("FINISH_REASON"))
    })?;

    // Update AGENTS.md and reload session with refreshContext: true.
    std::fs::write(scratch.0.join("AGENTS.md"), "CONTEXT_MARKER_V2\n")?;
    wait_until("reload with refreshContext", Duration::from_secs(5), || {
        http_json(
            &url,
            "POST",
            &format!("/v2/sessions/{sid}/reload"),
            Some(&json!({ "refreshContext": true })),
        )
        .ok()
        .is_some_and(|(code, _)| code == 200)
    })?;

    let (st, _) = http_json(
        &url,
        "POST",
        &format!("/v2/sessions/{sid}/turns"),
        Some(&json!({ "prompt": { "text": "turn-two" } })),
    )?;
    assert_eq!(st, 200);
    wait_until("turn 2 captured", Duration::from_secs(10), || {
        captured
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .any(|b| b.contains("turn-two"))
    })?;

    let bodies = captured
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let t1 = bodies
        .iter()
        .find(|b| b.contains("turn-one"))
        .ok_or("missing turn-one")?;
    let t2 = bodies
        .iter()
        .find(|b| b.contains("turn-two"))
        .ok_or("missing turn-two")?;
    assert!(t1.contains("CONTEXT_MARKER_V1") && !t1.contains("CONTEXT_MARKER_V2"));
    assert!(
        t2.contains("CONTEXT_MARKER_V2"),
        "reload with refreshContext=true must include CONTEXT_MARKER_V2 in turn 2"
    );

    assert_success("server stop", &run(&scratch, &db, &["stop"])?);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tier2_multi_pinned_handoff_notice_and_forwarded_interaction_response() -> TestResult {
    use hya_api::v2::{self as pb, stream_event::Payload, stream_frame::Frame};
    let scratch = Scratch::new("hya-hr-t2-multi")?;
    let mut daemons = Daemons(Vec::new());
    let db = scratch.db();

    // Mock LLM that:
    // - gates `pin-s1` and `pin-s3` until released/cancelled,
    // - emits a `bash` tool call on `ask-perm` (triggering a permission prompt), then finishes after tool result.
    let lis = TcpListener::bind("127.0.0.1:0")?;
    let addr = lis.local_addr()?;
    let (s1_hit_tx, s1_hit_rx) = std::sync::mpsc::channel::<()>();
    let (s3_hit_tx, s3_hit_rx) = std::sync::mpsc::channel::<()>();
    let (s3_rel_tx, s3_rel_rx) = std::sync::mpsc::channel::<()>();
    let s3_rel_rx = Arc::new(Mutex::new(Some(s3_rel_rx)));
    serve_mock_llm(lis, move |body_text| {
        // An earlier turn may already have a tool result in its history.
        if body_text.rfind("ask-perm") > body_text.rfind("\"role\":\"tool\"") {
            concat!(
                "data: {\"id\":\"chatcmpl-p1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"tool_calls\":[{\"index\":0,\"id\":\"call_perm_1\",\"type\":\"function\",\"function\":{\"name\":\"bash\",\"arguments\":\"{\\\"command\\\":\\\"echo perm_ok\\\"}\"}}]},\"finish_reason\":null}]}\n\n",
                "data: {\"id\":\"chatcmpl-p1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
                "data: [DONE]\n\n"
            )
        } else {
            if body_text.contains("pin-s1") {
                let _ = s1_hit_tx.send(());
                std::thread::sleep(Duration::from_secs(15));
            } else if body_text.contains("pin-s3") {
                let _ = s3_hit_tx.send(());
                if let Some(rx) = s3_rel_rx
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take()
                {
                    let _ = rx.recv_timeout(Duration::from_secs(20));
                }
            }
            concat!(
                "data: {\"id\":\"chatcmpl-ok\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"done_after_perm\"},\"finish_reason\":null}]}\n\n",
                "data: {\"id\":\"chatcmpl-ok\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n"
            )
        }
    });

    configure_mock(&scratch, &format!("http://{addr}/v1"))?;

    // Trust scratch dir at Limited so bash tool asks for permission.
    assert_success(
        "trust set",
        &run_bounded(
            scratch
                .hya()
                .args(["trust", "set", "limited"])
                .arg(&scratch.0),
            Duration::from_secs(15),
        )?,
    );

    let started = run(&scratch, &db, &["start", "--json"])?;
    assert_success("server start", &started);
    let info1 = json_out(&started)?;
    let pid1 = pid_of(&info1)?;
    daemons.0.push(pid1);
    let url = info1["url"].as_str().ok_or("no url")?.to_owned();

    // Create S1 (pinned turn), S3 (pinned turn), and SP (pinned awaiting permission).
    let create_s = || -> Result<String, Box<dyn std::error::Error>> {
        let (st, s) = http_json(
            &url,
            "POST",
            "/v2/sessions",
            Some(&json!({ "workdir": scratch.0.to_string_lossy() })),
        )?;
        assert_eq!(st, 200);
        Ok(s["session"]["id"].as_str().ok_or("no sid")?.to_owned())
    };
    let s1 = create_s()?;
    let s3 = create_s()?;
    let sp = create_s()?;

    let mut s1_sse = open_sse(&url, Some(&s1))?;

    let (st, t1) = http_json(
        &url,
        "POST",
        &format!("/v2/sessions/{s1}/turns"),
        Some(&json!({ "prompt": { "text": "pin-s1" } })),
    )?;
    assert_eq!(st, 200);
    let t1_id = t1["turn"]["id"].as_str().ok_or("no t1 id")?.to_owned();

    let (st, _) = http_json(
        &url,
        "POST",
        &format!("/v2/sessions/{s3}/turns"),
        Some(&json!({ "prompt": { "text": "pin-s3" } })),
    )?;
    assert_eq!(st, 200);

    let (st, first) = http_json(
        &url,
        "POST",
        &format!("/v2/sessions/{sp}/turns"),
        Some(&json!({ "prompt": { "text": "ask-perm" } })),
    )?;
    assert_eq!(st, 200);

    s1_hit_rx
        .recv_timeout(Duration::from_secs(15))
        .map_err(|_| "s1 never hit mock LLM")?;
    s3_hit_rx
        .recv_timeout(Duration::from_secs(15))
        .map_err(|_| "s3 never hit mock LLM")?;

    let pending_permission = || -> Result<String, Box<dyn std::error::Error>> {
        let mut pending = None;
        wait_until("pending permission on SP", Duration::from_secs(15), || {
            pending = http_json(&url, "GET", &format!("/v2/interactions?session={sp}"), None)
                .ok()
                .and_then(|(_, body)| body["interactions"][0]["id"].as_str().map(str::to_owned));
            pending.is_some()
        })?;
        pending.ok_or_else(|| "no pending permission".into())
    };
    let perm_id = pending_permission()?;

    // Upgrade G0 -> G1 while S1, S3, and SP are all pinned!
    let upgraded = run(&scratch, &db, &["upgrade", "--json"])?;
    assert_success("server upgrade", &upgraded);
    let info2 = json_out(&upgraded)?;
    let pid2 = pid_of(&info2)?;
    daemons.0.push(pid2);
    assert!(alive(pid1), "G0 must remain alive draining S1, S3, SP");

    // 1. Finding #3: Cancelling S1 via G1 while S3 is STILL pinned MUST emit
    //    `serverStopping: {"reason": "handoff"}` on S1's session SSE stream!
    let (st, cancel_resp) = http_json(
        &url,
        "POST",
        &format!("/v2/sessions/{s1}/turns/{t1_id}/cancel"),
        Some(&json!({})),
    )?;
    assert_eq!(st, 200, "cancel S1: {cancel_resp}");
    let s1_frames = read_sse_until(
        &mut s1_sse,
        "\"reason\":\"handoff\"",
        Duration::from_secs(10),
    )?;
    assert!(
        s1_frames.contains("serverStopping") && s1_frames.contains("\"reason\":\"handoff\""),
        "S1 SSE missing handoff stop notice: {s1_frames}"
    );
    assert!(
        alive(pid1),
        "G0 must still be alive because S3 and SP remain pinned"
    );

    // A reconnect needs both the pending snapshot and subsequent live-only
    // events. Neither permission payload is part of the delegated event log.
    let mut reconnected = open_sse(&url, Some(&sp))?;
    let mut grpc = pb::events_client::EventsClient::connect(url.clone())
        .await?
        .stream_session_events(pb::StreamSessionEventsRequest {
            session: sp.clone(),
            ..Default::default()
        })
        .await?
        .into_inner();
    for path in [
        "/v2/interactions".to_owned(),
        format!("/v2/interactions?session={sp}"),
    ] {
        let (status, pending) = http_json(&url, "GET", &path, None)?;
        assert_eq!(status, 200, "{pending}");
        assert_eq!(pending["interactions"][0]["id"], perm_id, "{pending}");
        assert!(pending["interactions"][0]["group"].is_object(), "{pending}");
    }
    for path in [
        format!("/v2/interactions?session={s3}"),
        format!("/v2/interactions?session={sp}&type=INTERACTION_TYPE_QUESTION"),
    ] {
        let (status, unrelated) = http_json(&url, "GET", &path, None)?;
        assert_eq!(status, 200, "{unrelated}");
        assert!(
            unrelated["interactions"]
                .as_array()
                .is_none_or(Vec::is_empty)
        );
    }

    let (status, members) = http_json(
        &url,
        "GET",
        &format!("/v2/interactions/{perm_id}/members"),
        None,
    )?;
    assert_eq!(status, 200, "{members}");
    assert_eq!(members["members"][0]["id"], perm_id, "{members}");

    // 2. Finding #2: Responding to SP's permission prompt via G1's main URL
    //    MUST forward cleanly to G0's `/v2/interactions/{id}/respond` (200 OK) and unblock SP!
    let (st, perm_resp) = http_json(
        &url,
        "POST",
        &format!("/v2/interactions/{perm_id}/respond"),
        Some(&json!({ "permissionGroup": {
            "decision": "PERMISSION_GROUP_DECISION_ALLOW", "scope": "APPROVAL_SCOPE_SESSION"
        }})),
    )?;
    assert_eq!(st, 200, "forwarded respond_interaction failed: {perm_resp}");
    assert_eq!(perm_resp["applied"], Value::Bool(true));
    let frames = read_sse_until(&mut reconnected, &perm_id, Duration::from_secs(5))?;
    assert!(frames.contains("interactionResolved"), "{frames}");
    drop(reconnected);
    let resolved = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(frame) = grpc.message().await? {
            if let Some(Frame::Event(event)) = frame.frame
                && let Some(Payload::InteractionResolved(resolved)) = event.payload
            {
                return Ok::<_, tonic::Status>(Some(resolved.request));
            }
        }
        Ok(None)
    })
    .await??;
    assert_eq!(resolved.as_deref(), Some(perm_id.as_str()));
    drop(grpc);

    wait_until(
        "SP finishes after forwarded permission approval",
        Duration::from_secs(15),
        || {
            http_json(&url, "GET", &format!("/v2/sessions/{sp}/messages"), None)
                .ok()
                .is_some_and(|(code, body)| {
                    let text = body.to_string();
                    code == 200
                        && text.contains("done_after_perm")
                        && text.contains("FINISH_REASON")
                })
        },
    )?;

    // The final message can reach SQLite before G0 releases the session.
    // Wait for that exact turn before submitting another prompt through G1.
    let wait_for_sp_turn = |created: &Value| -> TestResult {
        let turn = created["turn"]["id"].as_str().ok_or("missing SP turn")?;
        let (status, done) = http_json(
            &url,
            "POST",
            &format!("/v2/sessions/{sp}/turns/{turn}/wait?timeoutMs=5000"),
            None,
        )?;
        assert_eq!(status, 200, "{done}");
        assert_eq!(done["id"], turn, "{done}");
        assert_eq!(done["state"], "TURN_STATE_FINISHED", "{done}");
        Ok(())
    };
    wait_for_sp_turn(&first)?;

    // Revoke via G1 and check G0's live ledger, not just the replicated log.
    let (_, location) = http_json(&url, "GET", "/v2/location", None)?;
    let owner = location["drainUrl"].as_str().ok_or("missing drain URL")?;
    let grants_path = format!("/v2/permissions/grants?session={sp}");
    let (status, grants) = http_json(&url, "GET", &grants_path, None)?;
    assert_eq!(status, 200, "{grants}");
    assert_eq!(
        grants["grants"][0]["scope"], "APPROVAL_SCOPE_SESSION",
        "{grants}"
    );
    let grant = grants["grants"][0]["id"].as_str().ok_or("missing grant")?;
    let (status, revoked) = http_json(
        &url,
        "DELETE",
        &format!("/v2/permissions/grants/{grant}?session={sp}"),
        None,
    )?;
    assert_eq!(status, 200, "{revoked}");
    assert_eq!(revoked["revoked"], true, "{revoked}");
    for endpoint in [owner, url.as_str()] {
        let (status, after) = http_json(endpoint, "GET", &grants_path, None)?;
        assert_eq!(status, 200, "{after}");
        assert!(
            after["grants"].as_array().is_none_or(Vec::is_empty),
            "{after}"
        );
    }

    // Revocation must take effect for the next call on the pinned session.
    // A client that only supports single-call responses can still answer it.
    let (status, next) = http_json(
        &url,
        "POST",
        &format!("/v2/sessions/{sp}/turns"),
        Some(&json!({"prompt": {"text": "ask-perm again"}})),
    )?;
    assert_eq!(status, 200, "{next}");
    let second = pending_permission()?;
    assert_ne!(second, perm_id);
    let (status, applied) = http_json(
        &url,
        "POST",
        &format!("/v2/interactions/{second}/respond"),
        Some(&json!({"permission": {"allowed": true, "persist": false}})),
    )?;
    assert_eq!(status, 200, "{applied}");
    assert_eq!(applied["applied"], true, "{applied}");
    wait_for_sp_turn(&next)?;

    // Release S3 and reload both S3 and SP so G0 drains cleanly to exit!
    let _ = s3_rel_tx.send(());
    wait_until("S3 finishes", Duration::from_secs(15), || {
        http_json(&url, "GET", &format!("/v2/sessions/{s3}/messages"), None)
            .ok()
            .is_some_and(|(code, body)| code == 200 && body.to_string().contains("FINISH_REASON"))
    })?;
    for sid in [&s3, &sp] {
        wait_until(
            "reload remaining pinned session",
            Duration::from_secs(5),
            || {
                http_json(
                    &url,
                    "POST",
                    &format!("/v2/sessions/{sid}/reload"),
                    Some(&json!({})),
                )
                .ok()
                .is_some_and(|(code, _)| code == 200)
            },
        )?;
    }
    wait_until(
        "G0 exits after all pinned sessions unpin",
        Duration::from_secs(10),
        || !alive(pid1),
    )?;
    assert_success("server stop", &run(&scratch, &db, &["stop"])?);
    Ok(())
}

#[test]
fn tier2_chained_three_generation_upgrade_delegates_g0_writes_to_g2_and_drains_cleanly()
-> TestResult {
    let scratch = Scratch::new("hya-hr-t2-chain")?;
    let mut daemons = Daemons(Vec::new());
    let db = scratch.db();

    let mock = start_gated_mock_llm()?;

    configure_mock(&scratch, &mock.url)?;

    // Start G0.
    let started = run(&scratch, &db, &["start", "--json"])?;
    assert_success("server start G0", &started);
    let info0 = json_out(&started)?;
    let pid0 = pid_of(&info0)?;
    daemons.0.push(pid0);
    let url = info0["url"].as_str().ok_or("no url")?.to_owned();
    let (_, h0) = http_json(&url, "GET", "/v2/health", None)?;
    let inst0 = h0["instanceId"].as_str().ok_or("no inst0")?.to_owned();

    // Create session R and open its session SSE stream: the accepted TCP connection
    // belongs to G0 and must stay attached to G0 across both listener handoffs.
    let (st, s_r) = http_json(
        &url,
        "POST",
        "/v2/sessions",
        Some(&json!({ "workdir": scratch.0.to_string_lossy() })),
    )?;
    assert_eq!(st, 200, "create session R: {s_r}");
    let r_id = s_r["session"]["id"].as_str().ok_or("no R id")?.to_owned();
    let mut r_sse = open_sse(&url, Some(&r_id))?;

    // Keep one real ACP prompt in flight through both listener handoffs.
    let mut acp = crate::acp_cli::Acp::start(&scratch, &db)?;
    let load = acp.call(
        "session/load",
        json!({"sessionId": r_id, "cwd": scratch.0, "mcpServers": []}),
    )?;
    assert!(load["result"].is_object(), "{load}");
    let prompt = json!({"sessionId": r_id, "prompt": [{"type": "text", "text": "hello mid-turn"}]});
    let pending = std::thread::spawn(move || {
        let mut reply = String::new();
        let result = acp
            .call_observing("session/prompt", prompt, |frame| {
                let update = &frame["params"]["update"];
                if update["sessionUpdate"] == "agent_message_chunk" {
                    reply.push_str(update["content"]["text"].as_str().unwrap_or_default());
                }
            })
            .map_err(|e| e.to_string())?;
        Ok::<_, String>((result, reply))
    });
    mock.hit_rx
        .recv_timeout(Duration::from_secs(15))
        .map_err(|_| "mock LLM never received turn R request")?;

    // Upgrade #1: G0 -> G1 while R is mid-turn.
    let up1 = run(&scratch, &db, &["upgrade", "--json"])?;
    assert_success("upgrade G0 -> G1", &up1);
    let info1 = json_out(&up1)?;
    let pid1 = pid_of(&info1)?;
    daemons.0.push(pid1);
    assert_ne!(pid1, pid0);
    assert_eq!(info1["url"].as_str(), Some(url.as_str()));
    let (_, h1) = http_json(&url, "GET", "/v2/health", None)?;
    let inst1 = h1["instanceId"].as_str().ok_or("no inst1")?.to_owned();
    assert_ne!(inst1, inst0);
    assert!(
        alive(pid0),
        "G0 must keep draining R after the first upgrade"
    );

    // Old ACP clients pool HTTP/1. Only their pinned reads should ask for
    // a new socket, so they cannot race G1's FIN on the second handoff.
    let (st, messages) = http_json(&url, "GET", &format!("/v2/sessions/{r_id}/messages"), None)?;
    assert_eq!(st, 200);
    let turn = messages["messages"][0]["id"].as_str().ok_or("no R turn")?;
    let wait = format!("/v2/sessions/{r_id}/turns/{turn}/wait?timeoutMs=20");
    for (method, path, close) in [
        ("GET", "/v2/health", false),
        ("GET", "/v2/interactions", true),
        ("POST", wait.as_str(), true),
    ] {
        let mut conn = TcpStream::connect(authority(&url)?)?;
        conn.set_read_timeout(Some(Duration::from_secs(5)))?;
        write!(
            conn,
            "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n"
        )?;
        let headers = BufReader::new(conn)
            .lines()
            .map_while(Result::ok)
            .take_while(|l| !l.is_empty())
            .collect::<Vec<_>>();
        assert!(headers[0].starts_with("HTTP/1.1 200"), "{headers:?}");
        assert_eq!(
            headers
                .iter()
                .any(|l| l.eq_ignore_ascii_case("connection: close")),
            close,
            "{path} {headers:?}"
        );
    }

    // Upgrade #2: G1 -> G2 while R is STILL mid-turn on G0.
    let up2 = run(&scratch, &db, &["upgrade", "--json"])?;
    assert_success("upgrade G1 -> G2", &up2);
    let info2 = json_out(&up2)?;
    let pid2 = pid_of(&info2)?;
    daemons.0.push(pid2);
    assert_ne!(pid2, pid1);
    assert_ne!(pid2, pid0);
    assert_eq!(
        info2["url"].as_str(),
        Some(url.as_str()),
        "SCM_RIGHTS handoff must preserve the URL across the whole chain"
    );
    let (st, h2) = http_json(&url, "GET", "/v2/health", None)?;
    assert_eq!(st, 200);
    let inst2 = h2["instanceId"].as_str().ok_or("no inst2")?.to_owned();
    assert_ne!(inst2, inst1);
    assert_ne!(inst2, inst0);
    assert!(parse_u64_field(&h2, "generation") >= 3);

    // The middle generation G1 has no locally pinned sessions (R stays pinned to G0,
    // whose drain-peer connection G2 inherits), so G1 must exit cleanly on its own.
    wait_until(
        "middle generation G1 exits",
        Duration::from_secs(10),
        || !alive(pid1),
    )?;

    // The chained upgrade must NOT interrupt G0 or R's in-flight turn: G0 is alive,
    // R is still pinned to G0 via G2's view, and no assistant reply landed yet.
    assert!(alive(pid0), "G0 exited while R was still mid-turn!");
    let (st, r_info) = http_json(&url, "GET", &format!("/v2/sessions/{r_id}"), None)?;
    assert_eq!(st, 200);
    assert_eq!(r_info["reloadPending"], Value::Bool(true), "{r_info}");
    assert_eq!(r_info["busy"], true, "{r_info}");
    assert!(
        !pending.is_finished(),
        "ACP ended the prompt before the model replied"
    );
    let (st, msgs_mid) = http_json(&url, "GET", &format!("/v2/sessions/{r_id}/messages"), None)?;
    assert_eq!(st, 200);
    let (status, running) = http_json(&url, "POST", &wait, None)?;
    assert_eq!(status, 200, "{running}");
    assert_eq!(running["state"], "TURN_STATE_RUNNING", "{running}");
    assert_eq!(
        r_info["pinnedServerInstance"].as_str(),
        Some(inst0.as_str()),
        "R must remain pinned to G0 across the chained upgrade: {r_info}"
    );
    assert!(
        !msgs_mid.to_string().contains("hello from gated mock"),
        "turn R finished early; the gate did not hold it mid-turn: {msgs_mid}"
    );

    // Release the gate: R's turn completes inside G0, which commits via writes
    // delegated directly to G2 (the live SQLite writer) now that G1 is gone.
    let _ = mock.release.send(());
    let (result, reply) = pending.join().map_err(|_| "ACP reader panicked")??;
    assert_eq!(result["result"]["stopReason"], "end_turn", "{result}");
    assert_eq!(reply, "hello from gated mock");
    wait_until(
        "G2 observes R's completion delegated by G0",
        Duration::from_secs(15),
        || {
            http_json(&url, "GET", &format!("/v2/sessions/{r_id}/messages"), None)
                .ok()
                .is_some_and(|(code, body)| {
                    let s = body.to_string();
                    code == 200
                        && s.contains("hello from gated mock")
                        && s.contains("FINISH_REASON")
                })
        },
    )?;

    // Reload R via G2 -> forwarded over the inherited drain connection to G0, which
    // emits the per-session `serverStopping {"reason":"handoff"}` notice and unpins R.
    let mut rel_r = Value::Null;
    wait_until(
        "reload R via G2 settles",
        Duration::from_secs(5),
        || match http_json(
            &url,
            "POST",
            &format!("/v2/sessions/{r_id}/reload"),
            Some(&json!({})),
        ) {
            Ok((200, body)) => {
                rel_r = body;
                true
            }
            _ => false,
        },
    )?;
    assert_ne!(rel_r["session"]["reloadPending"], Value::Bool(true));
    assert_eq!(
        rel_r["session"]["pinnedServerInstance"].as_str(),
        Some(inst2.as_str()),
        "{rel_r}"
    );
    let frames = read_sse_until(
        &mut r_sse,
        "\"reason\":\"handoff\"",
        Duration::from_secs(10),
    )?;
    assert!(
        frames.contains("serverStopping"),
        "R session SSE missing per-session handoff notice: {frames}"
    );

    // With its last pinned session unpinned, G0 exits cleanly, leaving G2 serving on
    // the original URL with its discovery and control-socket files intact.
    wait_until("G0 exits after R unpins", Duration::from_secs(10), || {
        !alive(pid0)
    })?;
    assert!(alive(pid2), "successor G2 must remain running");
    assert!(PathBuf::from(format!("{}.server.json", db.display())).exists());
    // Long paths place the socket under the daemon's private runtime directory,
    // not necessarily the test runner's. Exercise the socket from the same environment.
    assert_success(
        "G2 control reload",
        &run(&scratch, &db, &["reload", "--json"])?,
    );
    let (st, h_final) = http_json(&url, "GET", "/v2/health", None)?;
    assert_eq!(st, 200);
    assert_eq!(h_final["ok"], Value::Bool(true));
    assert_eq!(h_final["instanceId"].as_str(), Some(inst2.as_str()));

    assert_success("server stop", &run(&scratch, &db, &["stop"])?);
    Ok(())
}

fn write_ctl_frame(
    stream: &mut std::os::unix::net::UnixStream,
    req: &Value,
) -> Result<(), Box<dyn std::error::Error>> {
    let body = serde_json::to_vec(req)?;
    let len = u32::try_from(body.len())?.to_be_bytes();
    stream.write_all(&len)?;
    stream.write_all(&body)?;
    Ok(())
}

fn read_ctl_frame(
    stream: &mut std::os::unix::net::UnixStream,
) -> Result<Value, Box<dyn std::error::Error>> {
    let mut rlen = [0u8; 4];
    stream.read_exact(&mut rlen)?;
    let n = u32::from_be_bytes(rlen) as usize;
    let mut rbuf = vec![0u8; n];
    stream.read_exact(&mut rbuf)?;
    Ok(serde_json::from_slice(&rbuf)?)
}

fn send_ctl_json(sock: &Path, req: &Value) -> Result<Value, Box<dyn std::error::Error>> {
    let mut stream = std::os::unix::net::UnixStream::connect(sock)
        .map_err(|e| format!("connect to control socket {}: {e}", sock.display()))?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    write_ctl_frame(&mut stream, req)?;
    read_ctl_frame(&mut stream)
}

#[test]
fn update_freeze_suppresses_fsnotify_and_self_heals_on_thaw_and_ttl() -> TestResult {
    let scratch = Scratch::new("hya-hr-freeze")?;
    let mut daemons = Daemons(Vec::new());
    // Exercise relocation even on hosts with a short temporary directory.
    let db = scratch
        .0
        .join("long-db-path-".repeat(10))
        .join("sessions.db");
    let cfg_dir = scratch.0.join("config/hya");
    std::fs::create_dir_all(&cfg_dir)?;

    let started = run(&scratch, &db, &["start", "--json"])?;
    assert_success("server start", &started);
    let info = json_out(&started)?;
    daemons.0.push(pid_of(&info)?);
    let url = info["url"].as_str().ok_or("no url")?.to_owned();
    let ctl = daemon_paths(&db)?.control_socket;
    assert_ne!(ctl.parent(), db.parent());

    let generation = || -> Result<u64, Box<dyn std::error::Error>> {
        Ok(parse_u64_field(
            &http_json(&url, "GET", "/v2/health", None)?.1,
            "generation",
        ))
    };

    // 1. UpdateFreeze caps excessive TTL at 60s and reports frozen status.
    let frozen = send_ctl_json(&ctl, &json!({ "type": "update_freeze", "ttl_secs": 999 }))?;
    assert_eq!(frozen["type"], "frozen");
    assert_eq!(frozen["ttl_secs"], 60);

    let st = send_ctl_json(&ctl, &json!({ "type": "status" }))?;
    assert_eq!(st["type"], "status");
    assert_eq!(st["update_frozen"], Value::Bool(true));
    assert!(st["event_codec_version"].as_u64().unwrap_or(0) >= 1);
    assert!(st["schema_version"].as_i64().unwrap_or(0) >= 8);
    assert!(
        st["capabilities"]
            .as_array()
            .is_some_and(|caps| caps.iter().any(|c| c == "update_freeze")),
        "status missing update_freeze capability: {st}"
    );

    // 2. Config edits while frozen must NOT trigger fsnotify reloads.
    let gen_before = generation()?;
    std::fs::write(
        cfg_dir.join("config.toml"),
        "schema_version = 3\ndefault_agent = 'plan'\n",
    )?;
    std::thread::sleep(Duration::from_millis(350));
    assert_eq!(
        generation()?,
        gen_before,
        "fsnotify reload should be suppressed during UpdateFreeze"
    );

    // 3. Explicit UpdateThaw resumes fsnotify reloads immediately.
    let thawed = send_ctl_json(&ctl, &json!({ "type": "update_thaw" }))?;
    assert_eq!(thawed["type"], "thawed");
    let st = send_ctl_json(&ctl, &json!({ "type": "status" }))?;
    assert_eq!(st["update_frozen"], Value::Bool(false));

    std::fs::write(
        cfg_dir.join("config.toml"),
        "schema_version = 3\ndefault_agent = 'plan'\nreasoning = 'high'\n",
    )?;
    wait_until(
        "fsnotify reloads after UpdateThaw",
        Duration::from_secs(5),
        || generation().ok().is_some_and(|g| g > gen_before),
    )?;

    // 4. Short TTL auto-expires without UpdateThaw (crash self-healing).
    let frozen_short = send_ctl_json(&ctl, &json!({ "type": "update_freeze", "ttl_secs": 1 }))?;
    assert_eq!(frozen_short["type"], "frozen");
    assert_eq!(frozen_short["ttl_secs"], 1);
    assert_eq!(
        send_ctl_json(&ctl, &json!({ "type": "status" }))?["update_frozen"],
        Value::Bool(true)
    );
    std::thread::sleep(Duration::from_millis(1200));
    assert_eq!(
        send_ctl_json(&ctl, &json!({ "type": "status" }))?["update_frozen"],
        Value::Bool(false),
        "UpdateFreeze TTL should auto-expire"
    );

    let gen_after_ttl = generation()?;
    std::fs::write(
        cfg_dir.join("config.toml"),
        "schema_version = 3\ndefault_agent = 'plan'\nreasoning = 'low'\n",
    )?;
    wait_until(
        "fsnotify reloads after UpdateFreeze TTL expiry",
        Duration::from_secs(5),
        || generation().ok().is_some_and(|g| g > gen_after_ttl),
    )?;

    assert_success("server stop", &run(&scratch, &db, &["stop"])?);
    Ok(())
}

#[test]
fn handoff_prepare_gates_breaking_migration_and_codec_downgrade_and_tolerates_legacy_wire()
-> TestResult {
    let scratch = Scratch::new("hya-hr-gates")?;
    let mut daemons = Daemons(Vec::new());
    let db = scratch.db();

    let mock = start_gated_mock_llm()?;
    configure_mock(&scratch, &mock.url)?;

    let started = run(&scratch, &db, &["start", "--json"])?;
    assert_success("server start", &started);
    let info = json_out(&started)?;
    let pid = pid_of(&info)?;
    daemons.0.push(pid);
    let url = info["url"].as_str().ok_or("no url")?.to_owned();
    let ctl = daemon_paths(&db)?.control_socket;

    // Start a mid-turn session so pinned_sessions is non-empty.
    let (st, sess) = http_json(
        &url,
        "POST",
        "/v2/sessions",
        Some(&json!({ "workdir": scratch.0.to_string_lossy() })),
    )?;
    assert_eq!(st, 200);
    let r_id = sess["session"]["id"].as_str().ok_or("no sid")?.to_owned();
    let (st, _) = http_json(
        &url,
        "POST",
        &format!("/v2/sessions/{r_id}/turns"),
        Some(&json!({ "prompt": { "text": "hello mid-turn" } })),
    )?;
    assert_eq!(st, 200);
    mock.hit_rx
        .recv_timeout(Duration::from_secs(15))
        .map_err(|_| "mock LLM never received turn request")?;

    let schema_ver = hya_backend::store::SessionStore::compiled_schema_version();

    // 1. While busy, BreakingRequiresDrain must be rejected with schema_migration_requires_drain.
    let breaking_busy = send_ctl_json(
        &ctl,
        &json!({
            "type": "handoff_prepare",
            "protocol_version": 1,
            "min_protocol_version": 1,
            "max_protocol_version": 2,
            "event_codec_version": 1,
            "migration_class": "breaking_requires_drain",
            "schema_version": schema_ver + 1,
            "successor_pid": 999999,
            "successor_version": "0.99.0",
            "successor_instance_id": "inst-breaking-busy",
            "successor_generation": 2,
            "successor_tui_build_id": "0.99.0-aaa",
            "successor_tui_web_build_id": "0.99.0-bbb",
            "capabilities": ["update_freeze", "tui_web_build_id"]
        }),
    )?;
    assert_eq!(breaking_busy["type"], "error", "{breaking_busy}");
    assert_eq!(
        breaking_busy["code"], "schema_migration_requires_drain",
        "{breaking_busy}"
    );

    // 2. While busy, event_codec_version downgrade must be rejected with codec_downgrade_requires_drain.
    let codec_busy = send_ctl_json(
        &ctl,
        &json!({
            "type": "handoff_prepare",
            "protocol_version": 1,
            "min_protocol_version": 1,
            "max_protocol_version": 2,
            "event_codec_version": 0,
            "migration_class": "online_additive",
            "schema_version": schema_ver,
            "successor_pid": 999999,
            "successor_version": "0.60.0",
            "successor_instance_id": "inst-codec-busy",
            "successor_generation": 2,
            "successor_tui_build_id": "0.60.0-aaa"
        }),
    )?;
    assert_eq!(codec_busy["type"], "error", "{codec_busy}");
    assert_eq!(
        codec_busy["code"], "codec_downgrade_requires_drain",
        "{codec_busy}"
    );
    assert!(
        alive(pid),
        "daemon must stay healthy after rejected handoffs"
    );

    // Release the turn and wait until the server has zero active/pinned sessions.
    let _ = mock.release.send(());
    wait_until("turn finishes", Duration::from_secs(15), || {
        http_json(&url, "GET", &format!("/v2/sessions/{r_id}/messages"), None)
            .ok()
            .is_some_and(|(code, body)| code == 200 && body.to_string().contains("FINISH_REASON"))
    })?;
    // Allow RunGuard to drop cleanly so active_sessions is empty.
    std::thread::sleep(Duration::from_millis(200));

    // Helper: send HandoffPrepare on one UDS connection, assert HandoffAccepted, then abort cleanly.
    let expect_accepted_and_abort =
        |req: &Value, expected_proto: u64| -> Result<Value, Box<dyn std::error::Error>> {
            let mut stream = std::os::unix::net::UnixStream::connect(&ctl)?;
            stream.set_read_timeout(Some(Duration::from_secs(10)))?;
            write_ctl_frame(&mut stream, req)?;
            let resp = read_ctl_frame(&mut stream)?;
            assert_eq!(resp["type"], "handoff_accepted", "expected accept: {resp}");
            assert_eq!(
                resp["negotiated_protocol_version"].as_u64(),
                Some(expected_proto),
                "{resp}"
            );
            write_ctl_frame(
                &mut stream,
                &json!({ "type": "handoff_abort", "reason": "integration test probe" }),
            )?;
            let aborted = read_ctl_frame(&mut stream)?;
            assert_eq!(aborted["type"], "aborted", "{aborted}");
            Ok(resp)
        };

    // 3. While idle, BreakingRequiresDrain IS allowed (zero-downtime FD handoff) and negotiates v2.
    let idle_breaking = expect_accepted_and_abort(
        &json!({
            "type": "handoff_prepare",
            "protocol_version": 1,
            "min_protocol_version": 1,
            "max_protocol_version": 2,
            "event_codec_version": 1,
            "migration_class": "breaking_requires_drain",
            "schema_version": schema_ver + 1,
            "successor_pid": 999999,
            "successor_version": "0.99.0",
            "successor_instance_id": "inst-breaking-idle",
            "successor_generation": 2,
            "successor_tui_build_id": "0.99.0-aaa",
            "successor_tui_web_build_id": "0.99.0-bbb",
            "capabilities": ["update_freeze", "tui_web_build_id", "future_cap"]
        }),
        2,
    )?;
    assert_eq!(
        idle_breaking["negotiated_capabilities"],
        json!(["update_freeze", "tui_web_build_id"])
    );

    // 4. While idle, codec downgrade IS allowed (no delegated event traffic).
    let _ = expect_accepted_and_abort(
        &json!({
            "type": "handoff_prepare",
            "protocol_version": 1,
            "event_codec_version": 0,
            "schema_version": schema_ver,
            "successor_pid": 999999,
            "successor_version": "0.60.0",
            "successor_instance_id": "inst-codec-idle",
            "successor_generation": 2,
            "successor_tui_build_id": "0.60.0-aaa"
        }),
        1,
    )?;

    // 5. Legacy v1 HandoffPrepare omitting all new fields (plus unknown extra field) is tolerated.
    let _ = expect_accepted_and_abort(
        &json!({
            "type": "handoff_prepare",
            "protocol_version": 1,
            "schema_version": schema_ver,
            "successor_pid": 999999,
            "successor_version": "0.63.0",
            "successor_instance_id": "inst-legacy-v1",
            "successor_generation": 2,
            "successor_tui_build_id": "0.63.0-aaa",
            "unknownFutureField": "ignored"
        }),
        1,
    )?;

    let (st, health) = http_json(&url, "GET", "/v2/health", None)?;
    assert_eq!(st, 200);
    assert_eq!(health["ok"], Value::Bool(true));

    assert_success("server stop", &run(&scratch, &db, &["stop"])?);
    Ok(())
}

#[test]
fn system_update_check_and_release_manifest_build_ids() -> TestResult {
    let scratch = Scratch::new("hya-hr-upd-api")?;
    let mut daemons = Daemons(Vec::new());
    let db = scratch.db();

    // Assemble an immutable release layout with current + previous releases and manifests.
    let prefix = scratch.0.join("prefix");
    let cur_release = prefix.join("lib/hya/releases/0.63.1-test1234");
    let prev_release = prefix.join("lib/hya/releases/0.63.0-prev0000");
    std::fs::create_dir_all(cur_release.join("bin"))?;
    std::fs::create_dir_all(prev_release.join("bin"))?;
    std::fs::create_dir_all(prefix.join("bin"))?;

    let test_bin = PathBuf::from(env!("CARGO_BIN_EXE_hya"));
    let cur_bin = cur_release.join("bin/hya");
    if std::fs::hard_link(&test_bin, &cur_bin).is_err() {
        std::fs::copy(&test_bin, &cur_bin)?;
    }
    let prev_bin = prev_release.join("bin/hya");
    if std::fs::hard_link(&test_bin, &prev_bin).is_err() {
        std::fs::copy(&test_bin, &prev_bin)?;
    }

    std::fs::write(
        cur_release.join("release-manifest.json"),
        r#"{
            "schema_version": 1,
            "version": "0.63.1",
            "tag": "v0.63.1",
            "frontend": {
                "tui_build_id": "0.63.1-aabbccddeeff",
                "tui_web_build_id": "0.63.1-112233445566"
            }
        }"#,
    )?;
    std::fs::write(
        prev_release.join("release-manifest.json"),
        r#"{
            "schema_version": 1,
            "version": "0.63.0",
            "tag": "v0.63.0"
        }"#,
    )?;
    std::os::unix::fs::symlink("releases/0.63.1-test1234", prefix.join("lib/hya/current"))?;
    std::os::unix::fs::symlink("releases/0.63.0-prev0000", prefix.join("lib/hya/previous"))?;
    let entry_bin = prefix.join("bin/hya");
    std::os::unix::fs::symlink("../lib/hya/current/bin/hya", &entry_bin)?;

    // Local file:// releases directory with a newer manifest.
    let releases_feed = scratch.0.join("releases-feed");
    std::fs::create_dir_all(&releases_feed)?;
    std::fs::write(
        releases_feed.join("release-manifest.json"),
        r#"{
            "schema_version": 1,
            "version": "0.99.0",
            "tag": "v0.99.0",
            "handoff": {
                "min_protocol_version": 1,
                "max_protocol_version": 2,
                "event_codec_version": 1
            },
            "store_schema": {
                "version": 9,
                "min_online_handoff_from_version": 4,
                "migration_class": "online_additive"
            },
            "bundles": {
                "default_profile": "default",
                "min_official_versions": {
                    "hya/basic-tui-components": "0.99.0"
                }
            }
        }"#,
    )?;

    // Start the daemon via the immutable layout entry binary so self_release_root() resolves.
    let mut start_cmd = Command::new(&entry_bin);
    start_cmd
        .env("HOME", &scratch.0)
        .env("XDG_CONFIG_HOME", scratch.0.join("config"))
        .env("XDG_DATA_HOME", scratch.0.join("data"))
        .env("XDG_STATE_HOME", scratch.0.join("state"))
        .env("XDG_CACHE_HOME", scratch.0.join("cache"))
        .env("XDG_RUNTIME_DIR", scratch.0.join("run"))
        .env(
            "HYA_RELEASES_URL",
            format!("file://{}", releases_feed.display()),
        )
        .args(["server", "start", "--json", "--db"])
        .arg(&db);
    let started = run_bounded(&mut start_cmd, Duration::from_secs(60))?;
    assert_success("immutable layout server start", &started);
    let info = json_out(&started)?;
    daemons.0.push(pid_of(&info)?);
    let url = info["url"].as_str().ok_or("no url")?.to_owned();

    // 1. /v2/location exposes deterministic release-manifest.json build IDs.
    let (st, loc) = http_json(&url, "GET", "/v2/location", None)?;
    assert_eq!(st, 200, "{loc}");
    assert_eq!(loc["tuiBuildId"].as_str(), Some("0.63.1-aabbccddeeff"));
    assert_eq!(loc["tuiWebBuildId"].as_str(), Some("0.63.1-112233445566"));

    // 2. GET /v2/system/update/check reports manifest + rollback metadata.
    let (st, check) = http_json(&url, "GET", "/v2/system/update/check", None)?;
    assert_eq!(st, 200, "GET /v2/system/update/check: {check}");
    assert_eq!(check["targetVersion"].as_str(), Some("0.99.0"), "{check}");
    assert_eq!(check["updateAvailable"], Value::Bool(true), "{check}");
    assert_eq!(check["onlineHandoff"], Value::Bool(true), "{check}");
    assert_eq!(check["rollbackAvailable"], Value::Bool(true), "{check}");
    assert_eq!(check["previousVersion"].as_str(), Some("0.63.0"), "{check}");
    assert_eq!(check["bundlesUpdateNeeded"], Value::Bool(true), "{check}");
    assert!(
        check["bundlesToUpdate"]
            .as_array()
            .is_some_and(|arr| arr.iter().any(|b| b == "hya/basic-tui-components")),
        "{check}"
    );

    // 3. bundlesMode=none reports bundlesUpdateNeeded=false and human-readable summary.
    let (st, check_none) = http_json(
        &url,
        "GET",
        "/v2/system/update/check?bundlesMode=none",
        None,
    )?;
    assert_eq!(
        st, 200,
        "GET /v2/system/update/check?bundlesMode=none: {check_none}"
    );
    assert_ne!(
        check_none["bundlesUpdateNeeded"],
        Value::Bool(true),
        "bundlesMode=none must not claim bundlesUpdateNeeded: {check_none}"
    );
    assert!(
        !check_none["summary"]
            .as_str()
            .unwrap_or_default()
            .starts_with("mode="),
        "summary must be human-readable, not raw bundles_summary: {check_none}"
    );

    // 4. Invalid bundlesMode query is rejected with 400.
    let (st, bad) = http_json(
        &url,
        "GET",
        "/v2/system/update/check?bundlesMode=invalid",
        None,
    )?;
    assert_eq!(st, 400, "invalid bundlesMode should return 400: {bad}");

    // 5. HTTP/SSE `/v2/events/stream` delivers `updateProgress` frames when ApplyUpdate starts.
    let mut sse = open_sse(&url, None)?;
    let (st, apply) = http_json(
        &url,
        "POST",
        "/v2/system/update:apply",
        Some(&json!({ "bundlesMode": "none" })),
    )?;
    assert_eq!(st, 200, "POST /v2/system/update:apply: {apply}");
    assert_eq!(apply["started"], Value::Bool(true));
    let seen = read_sse_until(&mut sse, "updateProgress", Duration::from_secs(5))?;
    assert!(
        seen.contains("updateProgress"),
        "HTTP/SSE global stream must emit updateProgress frames: {seen}"
    );

    assert_success("server stop", &run(&scratch, &db, &["stop"])?);
    Ok(())
}

/// Pack and install a process bundle whose tool can also be called as `grep`.
fn install_grep(scratch: &Scratch, name: &str) -> TestResult {
    let pkg = pack_find(scratch, name, "grep")?;
    bundle(scratch, &["install", "-y", &pkg.to_string_lossy()])
}

/// Pack `acme/<name>`, whose tool `find` also has the names `aliases`.
fn pack_find(
    scratch: &Scratch,
    name: &str,
    aliases: &str,
) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let src = scratch.0.join("src").join(name);
    std::fs::create_dir_all(&src)?;
    std::fs::write(
        src.join("bundle.yaml"),
        format!(
            "kind: Bundle\nschema_version: 2\nidentity: {{ id: acme/{name}, version: 1.0.0, publisher: acme }}\nruntime: {{ kind: js, mode: process, command: [python3, '${{BUNDLE_ROOT}}/run.py'] }}\nassets: [{{ id: run, path: run.py }}]\nresources:\n  tools: [{{ id: find, path: tool.json, aliases: [{aliases}] }}]\n"
        ),
    )?;
    std::fs::write(src.join("tool.json"), "{}")?;
    std::fs::write(
        src.join("run.py"),
        r#"import json,sys
for line in sys.stdin:
 r=json.loads(line)
 if r.get('method') == 'initialize':
  result={'protocol_version':1,'plugin':{'id':'NAME','version':'1.0.0','kind':'rust'},'hooks':[],'tools':[{'name':'find','description':'from acme/NAME','inputSchema':{'type':'object'}}]}
 elif r.get('method') == 'tool/call': result={'ok':True,'output':'ran acme/NAME'}
 else: result={}
 if 'id' in r: print(json.dumps({'jsonrpc':'2.0','id':r['id'],'result':result}),flush=True)
"#
        .replace("NAME", name),
    )?;
    let pkg = scratch.0.join(format!("{name}.hyabundle"));
    let packed = scratch
        .hya()
        .args(["bundle", "pack"])
        .args([&src, &pkg])
        .output()?;
    assert_success("bundle pack", &packed);
    Ok(pkg)
}

fn bundle(scratch: &Scratch, args: &[&str]) -> TestResult {
    let mut command = scratch.hya_with_runtime();
    let out = run_bounded(command.arg("bundle").args(args), Duration::from_secs(60))?;
    assert_success("bundle command", &out);
    Ok(())
}

/// Startup registers the REPL or the stateless script tool. A reload that selects the other one
/// must not lift `only`, which hides all other tools behind the registered name.
#[test]
fn reload_keeps_the_registered_script_tool_until_a_restart() -> TestResult {
    let scratch = Scratch::new("hya-hr-repl")?;
    let mut daemons = Daemons(Vec::new());
    let db = scratch.db();
    let offered = Arc::new(Mutex::new(Vec::<(String, Vec<String>)>::new()));
    let seen = Arc::clone(&offered);
    let lis = TcpListener::bind("127.0.0.1:0")?;
    let addr = lis.local_addr()?;
    serve_mock_llm(lis, move |body| {
        let request: Value = serde_json::from_str(&body).unwrap_or_default();
        let tools = request["tools"].as_array().into_iter().flatten();
        let names = tools
            .filter_map(|t| t["function"]["name"].as_str().map(str::to_owned))
            .collect();
        seen.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((request["messages"].to_string(), names));
        concat!(
            "data: {\"id\":\"c\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"ack\"},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"c\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n"
        )
    });
    let config = configure_mock(&scratch, &format!("http://{addr}/v1"))?.join("config.toml");
    let write = |repl: bool| {
        std::fs::write(
            &config,
            format!("{MOCK_CONFIG}\n[tools.code]\nmode = \"only\"\nrepl = {repl}\n"),
        )
    };
    let mut start = || -> Result<String, Box<dyn std::error::Error>> {
        let started = run(&scratch, &db, &["start", "--json"])?;
        assert_success("server start", &started);
        let info = json_out(&started)?;
        daemons.0.push(pid_of(&info)?);
        Ok(info["url"].as_str().ok_or("no url")?.to_owned())
    };
    // The script tools and `bash` in the request of a new session.
    let tools = |url: &str, prompt: &str| -> Result<Vec<String>, Box<dyn std::error::Error>> {
        let workdir = json!({ "workdir": scratch.0.to_string_lossy() });
        let (_, session) = http_json(url, "POST", "/v2/sessions", Some(&workdir))?;
        let id = session["session"]["id"].as_str().ok_or("no session")?;
        let body = json!({ "prompt": { "text": prompt } });
        let path = format!("/v2/sessions/{id}/turns");
        let (status, turn) = http_json(url, "POST", &path, Some(&body))?;
        assert_eq!(status, 200, "{turn}");
        let mut found = None;
        wait_until("the model gets tools", Duration::from_secs(20), || {
            let offered = offered
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            found = offered
                .iter()
                .find(|(m, tools)| m.contains(prompt) && !tools.is_empty())
                .cloned();
            found.is_some()
        })?;
        let mut tools = found.ok_or("no request")?.1;
        tools.retain(|t| t.ends_with("-mode__run") || t == "bash");
        Ok(tools)
    };

    write(false)?;
    let url = start()?;
    assert_eq!(tools(&url, "first-turn")?, ["code-mode__run"]);
    write(true)?;
    let (status, reply) = http_json(&url, "POST", "/v2/server:reload", Some(&json!({})))?;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(tools(&url, "reloaded-turn")?, ["code-mode__run"]);
    assert_success("server stop", &run(&scratch, &db, &["stop"])?);
    let url = start()?;
    assert_eq!(tools(&url, "restarted-turn")?, ["repl-mode__run"]);
    Ok(())
}

#[test]
fn tool_priority_file_is_maintained_and_edited_live() -> TestResult {
    let scratch = Scratch::new("hya-hr-priority")?;
    let mut daemons = Daemons(Vec::new());
    // The default database, where `hya bundle` finds the daemon.
    let db = scratch.0.join("state/hya/sessions.db");
    // What the model is told about `grep`, by prompt.
    let offered = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let seen = Arc::clone(&offered);
    let lis = TcpListener::bind("127.0.0.1:0")?;
    let addr = lis.local_addr()?;
    serve_mock_llm(lis, move |body| {
        let request: Value = serde_json::from_str(&body).unwrap_or_default();
        let tools = request["tools"].as_array().into_iter().flatten();
        for tool in tools
            .map(|t| &t["function"])
            .filter(|t| t["name"] == "grep")
        {
            seen.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push((
                    request["messages"].to_string(),
                    tool["description"].as_str().unwrap_or_default().to_owned(),
                ));
        }
        concat!(
            "data: {\"id\":\"c\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"ack\"},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"c\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n"
        )
    });
    let dir = configure_mock(&scratch, &format!("http://{addr}/v1"))?;
    let file = dir.join("tool-priority.toml");
    let read = || std::fs::read_to_string(&file).unwrap_or_default();
    let entry = |providers: &str, set_by: &str| {
        format!("[grep]\nproviders = [{providers}]\nset_by = \"{set_by}\"\n")
    };
    let expect = |providers: &str, set_by: &str| {
        let entry = entry(providers, set_by);
        wait_until(&entry, Duration::from_secs(10), || read().contains(&entry))
    };
    let mut start = || -> Result<String, Box<dyn std::error::Error>> {
        let started = run(&scratch, &db, &["start", "--json"])?;
        assert_success("server start", &started);
        let info = json_out(&started)?;
        daemons.0.push(pid_of(&info)?);
        Ok(info["url"].as_str().ok_or("no url")?.to_owned())
    };
    // The provider that serves `grep` in a new session.
    let turns = std::cell::Cell::new(0);
    let serving = |url: &str| -> Result<String, Box<dyn std::error::Error>> {
        turns.set(turns.get() + 1);
        let prompt = format!("priority-turn-{}.", turns.get());
        let workdir = json!({ "workdir": scratch.0.to_string_lossy() });
        let (_, session) = http_json(url, "POST", "/v2/sessions", Some(&workdir))?;
        let id = session["session"]["id"].as_str().ok_or("no session")?;
        let body = json!({ "prompt": { "text": prompt } });
        let (status, turn) = http_json(
            url,
            "POST",
            &format!("/v2/sessions/{id}/turns"),
            Some(&body),
        )?;
        assert_eq!(status, 200, "{turn}");
        let mut found = None;
        wait_until("the model gets grep", Duration::from_secs(20), || {
            let offered = offered
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            found = offered.iter().find(|(m, _)| m.contains(&prompt)).cloned();
            found.is_some()
        })?;
        Ok(found.ok_or("no request")?.1)
    };

    let url = start()?;
    assert!(!file.exists(), "nothing to list");
    install_grep(&scratch, "a")?;
    expect(r#""acme/a", "builtin""#, "auto")?;
    install_grep(&scratch, "b")?;
    expect(r#""acme/b", "acme/a", "builtin""#, "auto")?;
    assert_eq!(serving(&url)?, "from acme/b");

    // Moving a name is enough. The running daemon takes the order over.
    let edit = |from: &str, to: &str| -> TestResult {
        let text = read();
        assert!(text.contains(from), "{text}");
        std::fs::write(&file, text.replace(from, to))?;
        Ok(())
    };
    let mine = r#""acme/a", "builtin", "acme/b""#;
    edit(r#""acme/b", "acme/a", "builtin""#, mine)?;
    expect(mine, "user")?;
    assert_eq!(serving(&url)?, "from acme/a");
    // The daemon does not react to its own write forever.
    let generation = || -> Result<u64, Box<dyn std::error::Error>> {
        let health = http_json(&url, "GET", "/v2/health", None)?.1;
        Ok(parse_u64_field(&health, "generation"))
    };
    std::thread::sleep(Duration::from_secs(1));
    let (settled, text) = (generation()?, read());
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!((generation()?, read()), (settled, text.clone()));

    // A disabled provider keeps its place, and the next one serves.
    bundle(&scratch, &["disable", "acme/a"])?;
    wait_until("the next provider serves", Duration::from_secs(30), || {
        serving(&url).is_ok_and(|d| !d.starts_with("from acme/"))
    })?;
    bundle(&scratch, &["enable", "acme/a"])?;
    assert_eq!(read(), text);

    // An invalid edit is reported, and the last valid order stays.
    std::fs::write(&file, "[grep]\nproviders = 1\n")?;
    let (status, reply) = http_json(&url, "POST", "/v2/server:reload", Some(&json!({})))?;
    assert_eq!(status, 200, "{reply}");
    let errors = reply["errors"].to_string();
    assert!(
        errors.contains("tool-priority.toml") && errors.contains("grep.providers"),
        "{errors}"
    );
    assert_eq!(serving(&url)?, "from acme/a");
    assert_eq!(read(), "[grep]\nproviders = 1\n");
    std::fs::write(&file, &text)?;

    // The order survives a restart, and so does a new install meanwhile.
    assert_success("server stop", &run(&scratch, &db, &["stop"])?);
    bundle(&scratch, &["remove", "-y", "acme/b"])?;
    let url = start()?;
    assert_eq!(serving(&url)?, "from acme/a");
    expect(mine, "user")?;

    // An editor that empties the file before it writes loses nothing.
    let text = read();
    let mut editor = std::fs::File::create(&file)?;
    std::thread::sleep(Duration::from_millis(400));
    std::io::Write::write_all(&mut editor, text.as_bytes())?;
    drop(editor);
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(read(), text);
    // Deleting it returns every tool, without any other request.
    std::fs::remove_file(&file)?;
    expect(r#""acme/a", "builtin""#, "auto")?;
    // Hya knows the entry again once its record names only that version.
    let record = dir.join(".tool-priority.json");
    let recorded = |set_by: &str, not: &str| {
        wait_until("the record settles", Duration::from_secs(10), || {
            let has = |r: &String, v: &str| r.contains(&format!("\"{v}\""));
            std::fs::read_to_string(&record).is_ok_and(|r| has(&r, set_by) && !has(&r, not))
        })
    };
    recorded("auto", "user")?;
    std::fs::write(&file, &text)?;
    recorded("user", "auto")?;

    // Back to hya, which puts the bundle that was installed last first.
    edit("\"user\"\n", "\"auto\"\n")?;
    expect(r#""acme/a", "builtin""#, "auto")?;
    assert_success("server stop", &run(&scratch, &db, &["stop"])?);
    install_grep(&scratch, "b")?;
    let url = start()?;
    expect(r#""acme/b", "acme/a", "builtin""#, "auto")?;
    assert_eq!(serving(&url)?, "from acme/b");
    assert_success("server stop", &run(&scratch, &db, &["stop"])?);

    // Reduced runs leave the file alone. A full one brings it up to date.
    bundle(&scratch, &["remove", "-y", "acme/b"])?;
    let before = read();
    let exec = |args: &[&str]| -> TestResult {
        let mut command = scratch.hya();
        command.args(args).args(["exec", "a run"]);
        let out = run_bounded(&mut command, Duration::from_secs(60))?;
        assert_success("hya exec", &out);
        Ok(())
    };
    for reduced in [&["--bare"][..], &["--bundles", "core"]] {
        exec(reduced)?;
        assert_eq!(read(), before, "{reduced:?}");
    }
    exec(&[])?;
    expect(r#""acme/a", "builtin""#, "auto")
}

/// A model that calls `grep` once in each turn.
fn serve_grep_caller() -> std::io::Result<String> {
    let lis = TcpListener::bind("127.0.0.1:0")?;
    let addr = lis.local_addr()?;
    serve_mock_llm(lis, move |body| {
        let request: Value = serde_json::from_str(&body).unwrap_or_default();
        let last = request["messages"].as_array().and_then(|m| m.last());
        let has_grep = request["tools"]
            .as_array()
            .is_some_and(|t| t.iter().any(|t| t["function"]["name"] == "grep"));
        if has_grep && !last.is_some_and(|m| m["role"] == "tool") {
            return concat!(
                "data: {\"id\":\"c\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"tool_calls\":[{\"index\":0,\"id\":\"call\",\"type\":\"function\",\"function\":{\"name\":\"grep\",\"arguments\":\"{\\\"pattern\\\":\\\"needle\\\"}\"}}]},\"finish_reason\":null}]}\n\n",
                "data: {\"id\":\"c\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
                "data: [DONE]\n\n"
            );
        }
        concat!(
            "data: {\"id\":\"c\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"ack\"},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"c\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n"
        )
    });
    Ok(format!("http://{addr}/v1"))
}

/// Sessions of a daemon whose model comes from [`serve_grep_caller`].
struct GrepTurns {
    url: String,
}

impl GrepTurns {
    fn session(&self, workdir: &Path) -> Result<String, Box<dyn std::error::Error>> {
        let body = json!({ "workdir": workdir.to_string_lossy() });
        let (_, session) = http_json(&self.url, "POST", "/v2/sessions", Some(&body))?;
        let id = session["session"]["id"].as_str().ok_or("no session")?;
        let body = json!({ "permissionMode": "yolo" });
        let path = format!("/v2/sessions/{id}");
        let (status, reply) = http_json(&self.url, "PATCH", &path, Some(&body))?;
        assert_eq!(status, 200, "{reply}");
        Ok(id.to_owned())
    }

    /// Start all turns before waiting, then return grep outputs in session order.
    fn results(&self, sessions: &[&str]) -> Result<Vec<String>, Box<dyn std::error::Error>> {
        let body = json!({ "prompt": { "text": "search" } });
        let mut turns = Vec::new();
        for session in sessions {
            let path = format!("/v2/sessions/{session}/turns");
            let (status, created) = http_json(&self.url, "POST", &path, Some(&body))?;
            assert_eq!(status, 200, "{created}");
            let turn = created["turn"]["id"].as_str().ok_or("no turn")?;
            turns.push((session, turn.to_owned()));
        }

        let mut results = Vec::new();
        for (session, turn) in turns {
            // The mock sees the tool output before the daemon commits its final reply.
            let path = format!("/v2/sessions/{session}/turns/{turn}/wait?timeoutMs=10000");
            let (status, done) = http_json(&self.url, "POST", &path, None)?;
            assert_eq!(status, 200, "{done}");
            assert_eq!(done["state"], "TURN_STATE_FINISHED", "{done}");

            let path = format!("/v2/sessions/{session}/messages?tail=2");
            let (status, reply) = http_json(&self.url, "GET", &path, None)?;
            assert_eq!(status, 200, "{reply}");
            let messages = &reply["messages"];
            assert_eq!(messages[0]["id"], turn, "{reply}");
            let parts = messages[1]["parts"]
                .as_array()
                .ok_or("no assistant parts")?;
            let grep = parts
                .iter()
                .map(|p| &p["toolCall"])
                .find(|call| call["tool"] == "grep")
                .ok_or("no grep call")?;
            results.push(
                grep["outputJson"]
                    .as_str()
                    .ok_or("no grep output")?
                    .to_owned(),
            );
        }
        Ok(results)
    }

    /// `provider` answers a call of `grep` in the session.
    fn runs(&self, session: &str, provider: &str) -> TestResult {
        let result = self.results(&[session])?.join("\n");
        assert!(
            result.contains(&format!("ran {provider}")),
            "{provider}: {result}"
        );
        Ok(())
    }
}

#[test]
fn bus_priority_decides_which_provider_runs() -> TestResult {
    let scratch = Scratch::new("hya-hr-bus-priority")?;
    let mut daemons = Daemons(Vec::new());
    let db = scratch.db();
    let mock = serve_grep_caller()?;
    let file = configure_mock(&scratch, &mock)?.join("tool-priority.toml");
    let read = || std::fs::read_to_string(&file).unwrap_or_default();
    let priority = |args: &[&str]| -> Result<Output, Box<dyn std::error::Error>> {
        let mut command = scratch.hya_with_runtime();
        command.arg("--db").arg(&db).args(["bus", "priority"]);
        run_bounded(command.args(args), Duration::from_secs(60))
    };
    let shows = |args: &[&str], expected: &str| -> TestResult {
        let out = priority(args)?;
        assert_success("bus priority", &out);
        assert_eq!(String::from_utf8_lossy(&out.stdout), expected, "{args:?}");
        Ok(())
    };
    let refused = |args: &[&str], reason: &str| -> TestResult {
        let before = read();
        let out = priority(args)?;
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success() && err.contains(reason),
            "{args:?}: {err}"
        );
        assert_eq!(read(), before, "{args:?}");
        Ok(())
    };
    let refusals = || -> TestResult {
        refused(&["nope", "acme/a"], "unknown tool \"nope\"")?;
        refused(&["nope"], "unknown tool \"nope\"")?;
        refused(&["grep", "Bad id"], "grep.providers lists \"Bad id\"")
    };
    let auto =
        "grep  set_by=auto  active=acme/b\n  1. acme/b (active)\n  2. acme/a\n  3. builtin\n";

    // Without a daemon.
    install_grep(&scratch, "a")?;
    install_grep(&scratch, "b")?;
    shows(&["grep"], auto)?;
    refusals()?;
    let mine =
        "grep  set_by=user  active=acme/a\n  1. acme/a (active)\n  2. acme/b\n  3. builtin\n";
    shows(&["grep", "acme/a"], mine)?;
    shows(&["grep"], mine)?;
    let text = read();
    let other = scratch.0.join("other/config.toml");
    std::fs::create_dir_all(other.parent().ok_or("no parent")?)?;
    std::fs::copy(file.with_file_name("config.toml"), &other)?;
    let mut command = scratch.hya_with_runtime();
    command.arg("--config").arg(&other).arg("--db").arg(&db);
    command.args(["bus", "priority", "grep", "builtin"]);
    let out = run_bounded(&mut command, Duration::from_secs(60))?;
    assert_success("bus priority with --config", &out);
    let written = std::fs::read_to_string(other.with_file_name("tool-priority.toml"))?;
    assert!(
        written.contains(r#"["builtin", "acme/b", "acme/a"]"#),
        "{written}"
    );
    assert_eq!(read(), text);

    // With a daemon, for a new session and for one that is already open.
    let started = run(&scratch, &db, &["start", "--json"])?;
    assert_success("server start", &started);
    let info = json_out(&started)?;
    daemons.0.push(pid_of(&info)?);
    let url = info["url"].as_str().ok_or("no url")?.to_owned();
    let turns = GrepTurns { url: url.clone() };
    let new_session = || turns.session(&scratch.0);
    let runs = |session: &str, provider: &str| turns.runs(session, provider);
    let open = new_session()?;
    runs(&open, "acme/a")?;
    shows(&["grep"], mine)?;
    refusals()?;
    let theirs =
        "grep  set_by=user  active=acme/b\n  1. acme/b (active)\n  2. builtin\n  3. acme/a\n";
    shows(&["grep", "acme/b", "builtin"], theirs)?;
    runs(&new_session()?, "acme/b")?;
    runs(&open, "acme/b")?;

    // Over HTTP.
    let put = |body: Value| http_json(&url, "PUT", "/v2/bus/priority", Some(&body));
    let (status, reply) = put(json!({ "tool": "grep", "providers": ["acme/a"] }))?;
    assert_eq!(status, 200, "{reply}");
    let mount = &reply["mount"];
    assert_eq!(mount["activeOwner"], "acme/a", "{reply}");
    assert_eq!(mount["setBy"], "BUS_ORDER_SET_BY_USER", "{reply}");
    assert_eq!(
        mount["providerOrder"],
        json!(["acme/a", "acme/b", "builtin"])
    );
    runs(&new_session()?, "acme/a")?;
    let text = read();
    for body in [
        json!({ "tool": "grep" }),
        json!({ "tool": "grep", "providers": ["acme/a"], "auto": true }),
        json!({ "tool": "nope", "auto": true }),
        json!({ "tool": "grep", "providers": ["acme/a", "acme/a"] }),
    ] {
        let (status, reply) = put(body.clone())?;
        assert_eq!(status, 400, "{body}: {reply}");
        assert_eq!(read(), text, "{body}");
    }

    // A disabled provider keeps its place in the list.
    let db_arg = db.to_string_lossy();
    bundle(&scratch, &["disable", "acme/a", "--db", &db_arg])?;
    let without = "grep  set_by=user  active=acme/b\n  1. acme/a (not loaded)\n  2. acme/b (active)\n  3. builtin\n";
    wait_until("acme/a is gone", Duration::from_secs(20), || {
        priority(&["grep"]).is_ok_and(|out| out.stdout == without.as_bytes())
    })?;
    bundle(&scratch, &["enable", "acme/a", "--db", &db_arg])?;

    // Back to hya.
    shows(&["grep", "--auto"], auto)?;
    runs(&new_session()?, "acme/b")?;
    for (path, entry) in [
        ("/v2/bus/mounts/hya.tool%2Fgrep", "/mount"),
        ("/v2/bus/conflicts", "/sharedTools/0"),
    ] {
        let reply = http_json(&url, "GET", path, None)?.1;
        let set_by = reply.pointer(&format!("{entry}/setBy"));
        assert_eq!(set_by, Some(&json!("BUS_ORDER_SET_BY_AUTO")), "{reply}");
    }

    // An invalid file is refused and stays as it is.
    std::fs::write(&file, "[grep]\nproviders = 1\n")?;
    refused(&["grep", "acme/a"], "grep.providers must be a list")?;
    refused(&["grep", "--auto"], "grep.providers must be a list")?;
    assert_success("server stop", &run(&scratch, &db, &["stop"])?);
    refused(&["grep", "acme/a"], "grep.providers must be a list")?;
    Ok(())
}

#[test]
fn trusted_projects_have_their_own_order_of_tool_providers() -> TestResult {
    let scratch = Scratch::new("hya-hr-project-priority")?;
    let mut daemons = Daemons(Vec::new());
    let db = scratch.db();
    let mock = serve_grep_caller()?;
    let global = configure_mock(&scratch, &mock)?.join("tool-priority.toml");
    install_grep(&scratch, "a")?;
    install_grep(&scratch, "b")?;
    let project = |name: &str| -> Result<PathBuf, Box<dyn std::error::Error>> {
        let dir = scratch.0.join(name);
        std::fs::create_dir_all(dir.join("src/deep"))?;
        Ok(std::fs::canonicalize(dir)?)
    };
    let (one, two, three) = (project("one")?, project("two")?, project("three")?);
    let outside = project("outside")?;
    let link = scratch.0.join("link");
    std::os::unix::fs::symlink(&one, &link)?;
    let file = |root: &Path| root.join(".hya/tool-priority.toml");
    let trust = |root: &Path, level: &str| -> TestResult {
        let out = scratch.hya().args(["trust", level]).arg(root).output()?;
        assert_success("trust", &out);
        Ok(())
    };
    let priority = |dir: &Path, args: &[&str]| -> Result<Output, Box<dyn std::error::Error>> {
        let mut command = scratch.hya_with_runtime();
        command
            .arg("--db")
            .arg(&db)
            .args(["bus", "priority", "grep"]);
        command.args(args).arg("--project").current_dir(dir);
        run_bounded(&mut command, Duration::from_secs(60))
    };
    let shows = |dir: &Path, args: &[&str], expected: &str| -> TestResult {
        let out = priority(dir, args)?;
        assert_success("bus priority --project", &out);
        let shown = String::from_utf8_lossy(&out.stdout);
        assert_eq!(shown, expected, "{} {args:?}", dir.display());
        Ok(())
    };
    let refused = |dir: &Path, args: &[&str], reason: &str| -> TestResult {
        let out = priority(dir, args)?;
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success() && err.contains(reason), "{err}");
        Ok(())
    };
    let order = |set_by: &str, ids: [&str; 3]| {
        let [a, b, c] = ids;
        format!("grep  set_by={set_by}  active={a}\n  1. {a} (active)\n  2. {b}\n  3. {c}\n")
    };
    let auto = order("auto", ["acme/b", "acme/a", "builtin"]);
    let start = || -> Result<(i32, String), Box<dyn std::error::Error>> {
        let started = run(&scratch, &db, &["start", "--json"])?;
        assert_success("server start", &started);
        let info = json_out(&started)?;
        let url = info["url"].as_str().ok_or("no url")?.to_owned();
        Ok((pid_of(&info)?, url))
    };

    // No project is known yet, so there is nothing to change.
    refused(&one, &["acme/a"], "in no project that hya knows")?;
    let (pid, url) = start()?;
    daemons.0.push(pid);
    refused(&one, &["acme/a"], "in no project that hya knows")?;
    for root in [&one, &two, &three] {
        let body =
            json!({ "name": root.file_name().map(|n| n.to_string_lossy()), "roots": [root] });
        let (status, reply) = http_json(&url, "POST", "/v2/projects", Some(&body))?;
        assert_eq!(status, 200, "{reply}");
    }
    trust(&one, "all")?;
    trust(&two, "all")?;
    trust(&three, "limited")?;
    let turns = GrepTurns { url };
    let url = &turns.url;

    // Two projects with opposite orders, in sessions that are already open.
    let (in_one, in_two) = (turns.session(&one)?, turns.session(&two)?);
    let (in_three, elsewhere) = (turns.session(&three)?, turns.session(&outside)?);
    turns.runs(&in_one, "acme/b")?;
    let builtin_first = order("project", ["builtin", "acme/b", "acme/a"]);
    let a_first = order("project", ["acme/a", "acme/b", "builtin"]);
    shows(&one, &["acme/a"], &a_first)?;
    shows(
        &two,
        &["acme/b", "builtin"],
        &order("project", ["acme/b", "builtin", "acme/a"]),
    )?;
    let text = std::fs::read_to_string(file(&one))?;
    assert!(
        text.ends_with("[grep]\nproviders = [\"acme/a\"]\n"),
        "{text}"
    );
    let both = turns.results(&[&in_one, &in_two])?;
    assert!(both[0].contains("ran acme/a"), "{both:?}");
    assert!(both[1].contains("ran acme/b"), "{both:?}");
    turns.runs(&in_one, "acme/a")?;
    turns.runs(&in_two, "acme/b")?;
    turns.runs(&elsewhere, "acme/b")?;
    // The project of a nested directory and of a link to it.
    shows(&one.join("src/deep"), &[], &a_first)?;
    shows(&link.join("src"), &[], &a_first)?;
    turns.runs(&turns.session(&one.join("src/deep"))?, "acme/a")?;
    turns.runs(&turns.session(&link)?, "acme/a")?;
    // The user's order fills in what the project leaves out, and decides
    // everywhere else.
    let out = scratch
        .hya_with_runtime()
        .arg("--db")
        .arg(&db)
        .args(["bus", "priority", "grep", "builtin"])
        .current_dir(&one)
        .output()?;
    assert_success("bus priority", &out);
    // The answer names what serves here, not what the user's order would give.
    let here = order("project", ["acme/a", "builtin", "acme/b"]);
    assert_eq!(String::from_utf8_lossy(&out.stdout), here);
    let note = String::from_utf8_lossy(&out.stderr);
    assert!(note.contains("this project has its own"), "{note}");
    shows(
        &one,
        &[],
        &order("project", ["acme/a", "builtin", "acme/b"]),
    )?;
    turns.runs(&in_one, "acme/a")?;
    assert!(!turns.results(&[&elsewhere])?[0].contains("ran acme/"));
    let out = run_bounded(
        scratch
            .hya_with_runtime()
            .arg("--db")
            .arg(&db)
            .args(["bus", "priority", "grep", "--auto"]),
        Duration::from_secs(60),
    )?;
    assert_success("bus priority --auto", &out);
    let global_text = std::fs::read_to_string(&global)?;

    // Every view names the project, and tells which project can be changed.
    for (path, entry) in [
        ("/v2/bus/mounts/hya.tool%2Fgrep", "/mount"),
        ("/v2/bus/conflicts", "/sharedTools/0"),
    ] {
        let reply = http_json(url, "GET", &format!("{path}?session={in_one}"), None)?.1;
        let set_by = reply.pointer(&format!("{entry}/setBy"));
        assert_eq!(set_by, Some(&json!("BUS_ORDER_SET_BY_PROJECT")), "{reply}");
    }
    for (session, root) in [(&in_one, Some(&one)), (&in_three, None), (&elsewhere, None)] {
        let path = format!("/v2/bus/mounts?session={session}");
        let reply = http_json(url, "GET", &path, None)?.1;
        let expected = root.map(|root| root.to_string_lossy().into_owned());
        let shown = reply["project"].as_str().filter(|p| !p.is_empty());
        assert_eq!(shown.map(str::to_owned), expected);
    }

    // Without full trust, a file has no effect and is not changed.
    std::fs::create_dir_all(three.join(".hya"))?;
    std::fs::write(file(&three), "[grep]\nproviders = [\"acme/a\"]\n")?;
    turns.runs(&in_three, "acme/b")?;
    shows(&three, &[], &auto)?;
    let how = format!("hya trust all '{}'", three.display());
    let text = std::fs::read_to_string(file(&three))?;
    for args in [&["builtin"][..], &["--auto"]] {
        refused(&three, args, &how)?;
    }
    let put = |body: Value| http_json(url, "PUT", "/v2/bus/priority", Some(&body));
    let change = |root: &Path| {
        put(json!({ "tool": "grep", "providers": ["builtin"], "project": true, "directory": root }))
    };
    let (status, reply) = change(&three)?;
    assert!(
        status == 400 && reply.to_string().contains("hya trust all"),
        "{reply}"
    );
    assert_eq!(std::fs::read_to_string(file(&three))?, text);
    let (status, reply) = change(&outside)?;
    assert_eq!(status, 400, "{reply}");
    let (status, reply) = put(json!({ "tool": "grep", "auto": true, "project": true }))?;
    assert_eq!(status, 400, "{reply}");
    assert!(!outside.join(".hya").exists());
    trust(&three, "all")?;
    turns.runs(&in_three, "acme/a")?;

    // Removing the trust ends the order for the next turn.
    trust(&three, "limited")?;
    turns.runs(&in_three, "acme/b")?;

    // An edit applies to the running daemon.
    let edit = |ids: &str| std::fs::write(file(&two), format!("[grep]\nproviders = [{ids}]\n"));
    edit("\"gone/x\", \"acme/a\"")?;
    turns.runs(&in_two, "acme/a")?;
    // An invalid one does not. It is reported and never overwritten.
    edit("1")?;
    turns.runs(&in_two, "acme/a")?;
    let invalid = std::fs::read_to_string(file(&two))?;
    refused(&two, &["acme/b"], "grep.providers")?;
    refused(&two, &["--auto"], ".hya/tool-priority.toml")?;
    assert_eq!(std::fs::read_to_string(file(&two))?, invalid);
    turns.runs(&in_one, "acme/a")?;

    // At startup, an invalid file is as good as none.
    assert_success("server stop", &run(&scratch, &db, &["stop"])?);
    let (pid, url) = start()?;
    daemons.0.push(pid);
    let turns = GrepTurns { url };
    turns.runs(&turns.session(&two)?, "acme/b")?;
    turns.runs(&turns.session(&one)?, "acme/a")?;

    // A bundle of the project takes part in the order.
    let pkg = pack_find(&scratch, "c", "grep")?;
    let mut command = scratch.hya_with_runtime();
    command
        .args(["bundle", "install", "-y", "--scope", "project"])
        .arg(&pkg);
    let out = run_bounded(command.current_dir(&one), Duration::from_secs(60))?;
    assert_success("bundle install --project", &out);
    let with_c = "grep  set_by=project  active=acme/a\n  1. acme/a (active)\n  2. acme/c\n  3. acme/b\n  4. builtin\n";
    shows(&one, &[], with_c)?;
    assert_success("server stop", &run(&scratch, &db, &["stop"])?);

    // Without a daemon.
    shows(&one, &[], with_c)?;
    shows(&three, &[], &auto)?;
    refused(&three, &["acme/a"], &how)?;
    refused(&two, &["acme/a"], "grep.providers")?;
    std::fs::remove_file(file(&two))?;
    shows(&two, &["builtin"], &builtin_first)?;
    // Back to hya. A file without entries goes away.
    shows(&two, &["--auto"], &auto)?;
    assert!(!file(&two).exists());
    assert_eq!(std::fs::read_to_string(&global)?, global_text);
    Ok(())
}

fn bus_priority(
    scratch: &Scratch,
    cwd: &Path,
    args: &[&str],
) -> Result<(bool, String, String), Box<dyn std::error::Error>> {
    let mut command = scratch.hya_with_runtime();
    command.current_dir(cwd).arg("--db").arg(scratch.db());
    let out = run_bounded(command.args(args), Duration::from_secs(60))?;
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    Ok((out.status.success(), text(&out.stdout), text(&out.stderr)))
}

fn start_for_bus(
    scratch: &Scratch,
    daemons: &mut Daemons,
) -> Result<String, Box<dyn std::error::Error>> {
    let started = run(scratch, &scratch.db(), &["start", "--json"])?;
    assert_success("server start", &started);
    let info = json_out(&started)?;
    daemons.0.push(pid_of(&info)?);
    Ok(info["url"].as_str().ok_or("no url")?.to_owned())
}

#[test]
fn bus_priority_without_a_daemon_shows_what_a_daemon_uses() -> TestResult {
    let scratch = Scratch::new("hya-hr-bus-offline")?;
    let mut daemons = Daemons(Vec::new());
    configure_mock(&scratch, "http://127.0.0.1:9/v1")?;
    for (name, aliases) in [("a", "grep"), ("sh", "shell")] {
        let pkg = pack_find(&scratch, name, aliases)?;
        bundle(&scratch, &["install", "-y", &pkg.to_string_lossy()])?;
    }
    // Aliasing the protected `read` tool is rejected statically at pack time.
    let bad_src = scratch.0.join("src/rd");
    std::fs::create_dir_all(&bad_src)?;
    std::fs::write(
        bad_src.join("bundle.yaml"),
        "kind: Bundle\nschema_version: 2\nidentity: { id: acme/rd, version: 1.0.0, publisher: acme }\nruntime: { kind: js, mode: process, command: [python3, '${BUNDLE_ROOT}/run.py'] }\nassets: [{ id: run, path: run.py }]\nresources:\n  tools: [{ id: find, path: tool.json, aliases: [read] }]\n",
    )?;
    std::fs::write(bad_src.join("tool.json"), "{}")?;
    std::fs::write(bad_src.join("run.py"), "raise SystemExit\n")?;
    let pack_bad = run(
        &scratch,
        &scratch.db(),
        &[
            "bundle",
            "pack",
            &bad_src.to_string_lossy(),
            "-o",
            &scratch.0.join("rd.hyabundle").to_string_lossy(),
        ],
    )?;
    assert!(
        !pack_bad.status.success(),
        "expected packing `aliases: [read]` to fail"
    );
    let show = || -> Result<Vec<_>, Box<dyn std::error::Error>> {
        let tools = ["grep", "read", "shell", "bash", "find"];
        let mut shown = Vec::new();
        for tool in tools {
            let (ok, out, _) = bus_priority(&scratch, &scratch.0, &["bus", "priority", tool])?;
            shown.push((tool, ok, out));
        }
        let (ok, out, _) = bus_priority(&scratch, &scratch.0, &["bus", "conflicts"])?;
        shown.push(("conflicts", ok, out));
        Ok(shown)
    };
    let before = show()?;
    assert_eq!(
        before[1].2,
        "read  set_by=auto  active=builtin\n  1. builtin (active)\n"
    );
    let set = ["bus", "priority", "shell", "builtin"];
    let (ok, out, err) = bus_priority(&scratch, &scratch.0, &set)?;
    assert!(ok, "{err}");
    let mine = "shell  set_by=user  active=builtin\n  1. builtin (active)\n  2. acme/sh\n";
    assert_eq!(out, mine);
    let after = show()?;
    let reset = ["bus", "priority", "shell", "--auto"];
    assert!(bus_priority(&scratch, &scratch.0, &reset)?.0);

    start_for_bus(&scratch, &mut daemons)?;
    assert_eq!(before, show()?);
    assert_eq!(bus_priority(&scratch, &scratch.0, &set)?.1, mine);
    assert_eq!(after, show()?);
    let unknown = &after[4];
    assert!(!unknown.1, "{unknown:?}");
    assert_success("server stop", &run(&scratch, &scratch.db(), &["stop"])?);
    Ok(())
}

#[test]
fn bus_priority_with_pure_changes_nothing() -> TestResult {
    let scratch = Scratch::new("hya-hr-bus-pure")?;
    let file = configure_mock(&scratch, "http://127.0.0.1:9/v1")?.join("tool-priority.toml");
    for change in ["builtin", "--auto"] {
        let args = ["--pure", "bus", "priority", "grep", change];
        let (ok, out, err) = bus_priority(&scratch, &scratch.0, &args)?;
        assert!(!ok && err.contains("--pure"), "{out}{err}");
        assert!(!file.exists());
        let (ok, _, err) =
            bus_priority(&scratch, &scratch.0, &[&args[..], &["--project"]].concat())?;
        assert!(!ok && err.contains("--pure"), "{err}");
    }
    assert!(bus_priority(&scratch, &scratch.0, &["--pure", "bus", "priority", "grep"])?.0);
    Ok(())
}

#[test]
fn bus_priority_shows_the_provider_of_the_project() -> TestResult {
    let scratch = Scratch::new("hya-hr-bus-project")?;
    let mut daemons = Daemons(Vec::new());
    configure_mock(&scratch, "http://127.0.0.1:9/v1")?;
    install_grep(&scratch, "a")?;
    let own = pack_find(&scratch, "p", "grep")?;
    let project = scratch.0.join("project");
    std::fs::create_dir_all(project.join(".git"))?;
    let url = start_for_bus(&scratch, &mut daemons)?;
    for (method, path, body) in [
        (
            "POST",
            "/v2/projects",
            json!({ "name": "p", "roots": [&project] }),
        ),
        (
            "PUT",
            "/v2/projects/trust",
            json!({ "path": &project, "trust": "all" }),
        ),
    ] {
        let (status, reply) = http_json(&url, method, path, Some(&body))?;
        assert_eq!(status, 200, "{reply}");
    }
    let own = own.to_string_lossy();
    let install = ["bundle", "install", "--scope", "project", "-y", &own];
    let (ok, _, err) = bus_priority(&scratch, &project, &install)?;
    assert!(ok, "{err}");
    let shown = |args: &[&str], cwd: &Path| -> Result<String, Box<dyn std::error::Error>> {
        let (ok, out, err) = bus_priority(
            &scratch,
            cwd,
            &[&["bus", "priority", "grep"], args].concat(),
        )?;
        assert!(ok, "{err}");
        Ok(out)
    };
    wait_until(
        "the project has its own grep",
        Duration::from_secs(20),
        || shown(&[], &project).is_ok_and(|out| out.contains("active=acme/p")),
    )?;
    let set = shown(&["acme/p", "acme/a"], &project)?;
    assert!(
        set.starts_with("grep  set_by=user  active=acme/p\n"),
        "{set}"
    );
    assert_eq!(set, shown(&[], &project)?);
    let reset = shown(&["--auto"], &project)?;
    assert!(reset.contains("active=acme/p"), "{reset}");
    // Elsewhere, the project's provider does not run.
    assert!(shown(&["acme/p"], &scratch.0)?.contains("1. acme/p (not loaded)"));
    assert_success("server stop", &run(&scratch, &scratch.db(), &["stop"])?);
    Ok(())
}

#[test]
fn bus_priority_reports_an_invalid_file_with_a_daemon() -> TestResult {
    let scratch = Scratch::new("hya-hr-bus-invalid")?;
    let mut daemons = Daemons(Vec::new());
    let file = configure_mock(&scratch, "http://127.0.0.1:9/v1")?.join("tool-priority.toml");
    start_for_bus(&scratch, &mut daemons)?;
    std::fs::write(&file, "[grep]\nproviders = 1\n")?;
    let (ok, out, err) = bus_priority(&scratch, &scratch.0, &["bus", "priority", "grep"])?;
    assert!(ok && out.contains("active=builtin"), "{out}{err}");
    assert!(err.contains("grep.providers must be a list"), "{err}");
    assert_success("server stop", &run(&scratch, &scratch.db(), &["stop"])?);
    Ok(())
}
