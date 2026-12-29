//! Every writer respects the database lock (ADR-0022/0023): routed through a
//! live server, or direct under `<db>.runtime-owner.lock`, with exit 75 when
//! unroutable or busy.

use std::io::Read as _;
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::common::{
    ForegroundServer, Scratch, TestResult, assert_no_memory_fallback, assert_success, create_db,
    run_bounded, serve_mock_llm,
};

const EXIT_DB_IN_USE: i32 = 75;
const ECHO_WF: &str = "---\nkind: Workflow\nname: echo-input\ndescription: Echo.\ninputs:\n  v: Any value.\nnodes:\n  capture:\n    agent: hya-task\n    directive: captured={{input.v}}\n---\nflowchart TD\n  capture\n";

struct WriterScratch(Scratch);

impl WriterScratch {
    fn new(prefix: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let s = Scratch::new(prefix)?;
        std::fs::create_dir_all(s.0.join("state"))?;
        std::fs::create_dir_all(s.0.join("work/.hya/workflows"))?;
        std::fs::write(s.0.join("work/.hya/workflows/echo-input.hya.md"), ECHO_WF)?;
        Ok(Self(s))
    }
    fn db(&self) -> PathBuf {
        self.0.db()
    }
    fn lock(&self) -> PathBuf {
        self.0.0.join("state/sessions.db.runtime-owner.lock")
    }
    fn hya(&self) -> Command {
        let mut cmd = self.0.hya();
        cmd.current_dir(self.0.0.join("work"));
        cmd
    }
    fn run(&self, args: &[&str]) -> Result<Output, Box<dyn std::error::Error>> {
        Ok(self.hya().arg("--db").arg(self.db()).args(args).output()?)
    }

    fn start_server(&self) -> Result<ForegroundServer, Box<dyn std::error::Error>> {
        create_db(&self.db())?;
        let mut cmd = self.hya();
        cmd.args(["server", "run", "--bind", "127.0.0.1:0", "--db"])
            .arg(self.db());
        let disc = PathBuf::from(format!("{}.server.json", self.db().display()));
        ForegroundServer::start(cmd, "hya server listening on ", Some(&disc))
    }
}

async fn server_sessions(url: &str) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    let body: Value = reqwest::Client::new()
        .get(format!("{url}/v2/sessions?includeArchived=true"))
        .send()
        .await?
        .json()
        .await?;
    Ok(body["sessions"]
        .as_array()
        .map(|rows| {
            rows.iter()
                .filter(|r| r["parent"].as_str().is_none_or(str::is_empty))
                .filter_map(|r| r["id"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default())
}

#[tokio::test]
async fn routed_exec_unroutable_exit_75_and_readonly_commands_against_live_server() -> TestResult {
    let s = WriterScratch::new("hya-writers-exec")?;
    let server = s.start_server()?;

    for (args, needle) in [
        (&["--pure", "exec", "pure"][..], "hya server stop"),
        (
            &["exec", "--time-budget", "30", "clock"][..],
            "--time-budget cannot apply to a running server",
        ),
        (
            &["exec", "--json", "--include-subagents", "tree"][..],
            "--include-subagents",
        ),
    ] {
        let out = s.run(args)?;
        let err = String::from_utf8(out.stderr)?;
        assert_eq!(out.status.code(), Some(EXIT_DB_IN_USE), "{err}");
        assert!(err.contains(&server.url) && err.contains(needle), "{err}");
    }
    assert!(server_sessions(&server.url).await?.is_empty());

    let plain = s.run(&["exec", "hello routed exec"])?;
    assert!(
        plain.status.success() && String::from_utf8(plain.stdout)?.contains("hello routed exec")
    );
    let first = server_sessions(&server.url).await?;
    assert_eq!(first.len(), 1);
    for args in [
        &["--yolo", "exec", "-c", "yolo continued"][..],
        &["exec", "--permission-mode", "bypass", "-c", "continued"][..],
        &[
            "exec",
            "--permission-mode",
            "danger",
            "--session",
            &first[0],
            "targeted",
        ][..],
        &["--yolo", "exec", "--session", &first[0], "yolo targeted"][..],
    ] {
        let out = s.run(args)?;
        let err = String::from_utf8(out.stderr)?;
        assert_eq!(out.status.code(), Some(EXIT_DB_IN_USE), "{err}");
        assert!(
            err.contains("--yolo cannot apply to an existing session"),
            "{err}"
        );
    }
    let info: Value = reqwest::Client::new()
        .get(format!("{}/v2/sessions/{}", server.url, first[0]))
        .send()
        .await?
        .json()
        .await?;
    assert_ne!(info["permissionMode"], "yolo", "{info}");
    assert_ne!(info["permissionMode"], "bypass", "{info}");

    let json_out = s.run(&["exec", "--json", "hello routed json"])?;
    assert_success("routed json", &json_out);
    let sessions = server_sessions(&server.url).await?;
    assert_eq!(sessions.len(), 2);
    let second = sessions
        .iter()
        .find(|id| !first.contains(id))
        .ok_or("no second")?;
    let lines: Vec<Value> = String::from_utf8(json_out.stdout)?
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?;
    assert!(lines.iter().all(|l| l["seq"] != 0));
    assert!(
        lines.iter().any(|l| l.to_string().contains(second))
            && lines
                .iter()
                .any(|l| l.to_string().contains("hello routed json"))
    );

    let tail = s.run(&["session", "events", &first[0]])?;
    assert!(tail.status.success() && String::from_utf8(tail.stdout)?.contains("hello routed exec"));
    let mem = s
        .hya()
        .args(["exec", "--ephemeral", "in memory"])
        .output()?;
    assert!(mem.status.success() && String::from_utf8(mem.stdout)?.contains("in memory"));
    assert!(s.run(&["session", "list"])?.status.success());
    assert!(s.hya().args(["agent", "list"]).output()?.status.success());
    assert_eq!(server_sessions(&server.url).await?.len(), 2);
    assert_eq!(
        std::fs::read_to_string(s.lock())?.trim(),
        server.child.id().to_string()
    );
    Ok(())
}

#[tokio::test]
async fn routed_exec_continues_latest_matching_root_across_pages() -> TestResult {
    let s = WriterScratch::new("hya-writers-continue")?;
    let server = s.start_server()?;
    let client = reqwest::Client::new();
    let work = s.0.0.join("work");
    let other = work.join("other");
    std::fs::create_dir(&other)?;

    // Put matching roots on the first and third pages, with no match on the second.
    let mut latest = Value::Null;
    for i in 0..=100 {
        let dir = if i == 0 || i == 100 { &work } else { &other };
        let body: Value = client
            .post(format!("{}/v2/sessions", server.url))
            .json(&serde_json::json!({"workdir": dir, "title": i.to_string()}))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        latest = body["session"]["id"].clone();
    }

    let out = s.run(&["exec", "-c", "--json", "continue-latest"])?;
    assert_success("routed continue", &out);
    for line in String::from_utf8(out.stdout)?.lines() {
        let row: Value = serde_json::from_str(line)?;
        let event = &row["event"];
        if event["type"] == "text_delta" && event["delta"] == "continue-latest" {
            assert_eq!(event["session"], latest);
            return Ok(());
        }
    }
    Err("missing continued prompt".into())
}

/// A server that never reports a terminal state for the turn (Admitted, not busy)
/// must not make routed exec exit 0.
#[tokio::test]
async fn routed_exec_fails_when_the_turn_never_finishes() -> TestResult {
    let s = WriterScratch::new("hya-writers-stuck")?;
    create_db(&s.db())?;
    let app = axum::Router::new().fallback(|uri: axum::http::Uri| async move {
        let p = uri.path();
        axum::Json(if p == "/v2/interactions" {
            serde_json::json!({ "interactions": [] })
        } else if p.ends_with("/turns") {
            serde_json::json!({ "turn": { "id": "t1", "state": "TURN_STATE_ADMITTED" } })
        } else if p.ends_with("/wait") {
            serde_json::json!({ "id": "t1", "state": "TURN_STATE_ADMITTED" })
        } else if p.ends_with("/events") {
            serde_json::json!({ "rawEnvelopes": [] })
        } else {
            serde_json::json!({ "id": p.rsplit('/').next(), "busy": false })
        })
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    tokio::spawn(async move { axum::serve(listener, app).await });
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(s.lock())?;
    lock.lock()?;
    std::io::Write::write_all(&mut &lock, std::process::id().to_string().as_bytes())?;
    std::fs::write(
        format!("{}.server.json", s.db().display()),
        serde_json::json!({ "url": url, "pid": std::process::id(), "version": "0", "startedAt": 0 })
            .to_string(),
    )?;
    let sid = hya_native_v3_wire::domain::SessionId::new().to_string();
    let mut cmd = s.hya();
    cmd.arg("--db")
        .arg(s.db())
        .args(["exec", "--session", &sid, "stuck turn"]);
    let out = tokio::task::spawn_blocking(move || {
        run_bounded(&mut cmd, Duration::from_secs(30)).map_err(|e| e.to_string())
    })
    .await??;
    let err = String::from_utf8(out.stderr)?;
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(err.contains("did not finish"), "{err}");
    Ok(())
}

/// Text-mode `exec` prints each effort downgrade to stderr, in process and
/// through a running server, whether the catalog or the provider causes it.
#[test]
fn exec_prints_effort_downgrades() -> TestResult {
    let s = WriterScratch::new("hya-writers-effort")?;
    create_db(&s.db())?;
    let lis = TcpListener::bind("127.0.0.1:0")?;
    let url = format!("http://{}/v1", lis.local_addr()?);
    serve_mock_llm(lis, |body| {
        let refused = ["max", "xhigh", "ultra"]
            .iter()
            .any(|e| body.contains(&format!("\"reasoning_effort\":\"{e}\"")));
        if refused {
            "data: {\"error\":{\"message\":\"Invalid value for reasoning_effort. Supported values are: 'low', 'medium', and 'high'.\",\"code\":\"invalid_value\"}}\n\n"
        } else {
            "data: {\"choices\":[{\"delta\":{\"content\":\"stub reply\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"
        }
    });
    std::fs::create_dir_all(s.0.0.join("config/hya"))?;
    std::fs::write(
        s.0.0.join("config/hya/config.toml"),
        "schema_version = 3\ndefault_model = \"stub/listed\"\n",
    )?;
    std::fs::write(
        s.0.0.join("config/hya/models.toml"),
        format!(
            "schema_version = 1\n\n[providers.stub]\nkind = \"openai-completion\"\nbase_url = \"{url}\"\napi_key = \"test\"\nmodels = [\n  {{ id = \"listed\", reasoning = {{ variants = [\"low\", \"high\"] }} }},\n  {{ id = \"remote\", reasoning = {{ variants = [\"low\", \"medium\", \"high\", \"xhigh\", \"max\"] }} }},\n]\n"
        ),
    )?;
    let check = |mode: &str| -> TestResult {
        for (model, asked) in [("stub/listed", "ultra"), ("stub/remote", "max")] {
            let reference = format!("{model}#{asked}");
            let out = s.run(&["--model", &reference, "exec", "hi"])?;
            assert_success(&format!("{mode} {reference}"), &out);
            let err = String::from_utf8(out.stderr)?;
            let line = format!(
                "hya: Thinking effort \"{asked}\" is not supported by {model}; downgraded to \"high\""
            );
            assert_eq!(err.matches(&line).count(), 1, "{mode} {reference}: {err}");
            assert!(String::from_utf8(out.stdout)?.contains("stub reply"));
        }
        Ok(())
    };
    check("direct")?;
    let _server = s.start_server()?;
    check("routed")
}

/// The only turn of a run already offers the tools of an MCP server that is slow to start.
#[test]
fn exec_offers_mcp_tools_in_its_first_request() -> TestResult {
    const SLOW_MCP: &str = r#"
import json, sys, time
for line in sys.stdin:
    call = json.loads(line)
    if "id" not in call:
        continue
    if call["method"] == "initialize":
        time.sleep(1)
        result = {"protocolVersion": call["params"]["protocolVersion"], "capabilities": {"tools": {}}, "serverInfo": {"name": "slow", "version": "1"}}
    elif call["method"] == "tools/list":
        result = {"tools": [{"name": "echo", "description": "Echo", "inputSchema": {"type": "object"}}]}
    else:
        result = {"resources": []}
    print(json.dumps({"jsonrpc": "2.0", "id": call["id"], "result": result}), flush=True)
"#;
    let s = WriterScratch::new("hya-writers-mcp")?;
    create_db(&s.db())?;
    let script = s.0.0.join("slow_mcp.py");
    std::fs::write(&script, SLOW_MCP)?;
    let lis = TcpListener::bind("127.0.0.1:0")?;
    let url = format!("http://{}/v1", lis.local_addr()?);
    let (tx, rx) = mpsc::channel();
    serve_mock_llm(lis, move |body| {
        let _ = tx.send(body.contains("mcp__slow__echo"));
        "data: {\"choices\":[{\"delta\":{\"content\":\"stub reply\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"
    });
    std::fs::create_dir_all(s.0.0.join("config/hya"))?;
    std::fs::write(
        s.0.0.join("config/hya/config.toml"),
        format!(
            "schema_version = 3\ndefault_model = \"stub/m\"\n\n[mcp.slow]\ncommand = [\"python3\", {script:?}]\nexposure = \"direct\"\n"
        ),
    )?;
    std::fs::write(
        s.0.0.join("config/hya/models.toml"),
        format!(
            "schema_version = 1\n\n[providers.stub]\nkind = \"openai-completion\"\nbase_url = \"{url}\"\napi_key = \"test\"\nmodels = [\"m\"]\n"
        ),
    )?;
    let out = s.run(&["exec", "hi"])?;
    assert_success("exec with a slow MCP server", &out);
    assert!(rx.try_recv()?, "the first request has no MCP tool");
    Ok(())
}

#[test]
fn direct_writers_clear_metadata_after_run_and_hold_lock_while_active() -> TestResult {
    let s = WriterScratch::new("hya-writers-direct")?;
    create_db(&s.db())?;
    let direct = s.run(&["exec", "direct"])?;
    assert_success("exec direct", &direct);
    assert_no_memory_fallback("exec direct", &direct);
    assert!(std::fs::read_to_string(s.lock())?.trim().is_empty());

    let listener = TcpListener::bind("127.0.0.1:0")?;
    let provider = format!("http://{}/v1", listener.local_addr()?);
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for mut stream in listener.incoming().map_while(Result::ok) {
            let _ = stream.read(&mut [0u8; 4096]);
            let _ = tx.send(());
            held.push(stream);
        }
    });
    std::fs::create_dir_all(s.0.0.join("config/hya"))?;
    std::fs::write(
        s.0.0.join("config/hya/config.toml"),
        "schema_version = 3\ndefault_model = \"stall/m\"\n",
    )?;
    std::fs::write(
        s.0.0.join("config/hya/models.toml"),
        format!(
            "schema_version = 1\n\n[providers.stall]\nkind = \"openai-completion\"\nbase_url = \"{provider}\"\napi_key = \"test\"\nmodels = [\"m\"]\n"
        ),
    )?;
    let mut exec = s
        .hya()
        .arg("--db")
        .arg(s.db())
        .args(["exec", "never answered"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let result = (|| -> TestResult {
        rx.recv_timeout(Duration::from_secs(15))
            .map_err(|_| "exec never reached provider")?;
        let pid = exec.id().to_string();
        let srv = s
            .hya()
            .args(["server", "run", "--bind", "127.0.0.1:0", "--db"])
            .arg(s.db())
            .output()?;
        assert_eq!(srv.status.code(), Some(EXIT_DB_IN_USE));
        assert!(String::from_utf8(srv.stderr)?.contains(&pid));
        let sid = hya_native_v3_wire::domain::SessionId::new().to_string();
        for args in [&["exec", "second"][..], &["session", "archive", &sid][..]] {
            let out = s.run(args)?;
            let err = String::from_utf8(out.stderr)?;
            assert!(
                out.status.code() == Some(EXIT_DB_IN_USE)
                    && err.contains("does not serve HTTP yet")
                    && err.contains(&pid),
                "{err}"
            );
        }
        Ok(())
    })();
    let _ = Command::new("kill")
        .args(["-INT", &exec.id().to_string()])
        .status();
    let deadline = Instant::now() + Duration::from_secs(10);
    while exec.try_wait()?.is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    let _ = exec.kill();
    let _ = exec.wait();
    result
}
