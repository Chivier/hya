//! `hya acp` over stdio and MCP startup errors.

use std::io::{BufRead as _, BufReader, Write as _};
use std::process::{Child, ChildStdin, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use serde_json::{Value, json};

use crate::common::{ForegroundServer, Scratch};
use crate::plugin::mcp::{STREAMABLE_FIXTURE, spawn_fixture};

pub(super) struct Acp {
    child: Child,
    stdin: ChildStdin,
    lines: mpsc::Receiver<String>,
    next: u64,
}

impl Acp {
    pub(super) fn start(
        scratch: &Scratch,
        db: &std::path::Path,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let mut child = scratch
            .hya_with_runtime()
            .args(["acp", "--db"])
            .arg(db)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let stdin = child.stdin.take().ok_or("no stdin")?;
        let stdout = child.stdout.take().ok_or("no stdout")?;
        let (tx, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let mut acp = Self {
            child,
            stdin,
            lines,
            next: 0,
        };
        acp.call(
            "initialize",
            json!({"protocolVersion": 1, "clientCapabilities": {}, "clientInfo": {"name": "it", "version": "0"}}),
        )?;
        Ok(acp)
    }

    pub(super) fn call(
        &mut self,
        method: &str,
        params: Value,
    ) -> Result<Value, Box<dyn std::error::Error>> {
        self.call_observing(method, params, |_| {})
    }

    pub(super) fn call_observing(
        &mut self,
        method: &str,
        params: Value,
        mut observe: impl FnMut(&Value),
    ) -> Result<Value, Box<dyn std::error::Error>> {
        self.next += 1;
        let id = self.next;
        let req = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        writeln!(self.stdin, "{req}")?;
        self.stdin.flush()?;
        loop {
            let line = self.lines.recv_timeout(Duration::from_secs(60))?;
            let msg: Value = serde_json::from_str(&line)?;
            if msg["id"] == id && msg.get("method").is_none() {
                return Ok(msg);
            }
            observe(&msg);
        }
    }

    fn new_session(
        &mut self,
        cwd: &str,
        servers: Value,
    ) -> Result<Value, Box<dyn std::error::Error>> {
        self.call("session/new", json!({"cwd": cwd, "mcpServers": servers}))
    }
}

impl Drop for Acp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn acp_session_new_reports_mcp_startup_failures() -> crate::common::TestResult {
    let scratch = Scratch::new("hya-acp-mcp-startup")?;
    let work = scratch.0.join("work");
    std::fs::create_dir_all(&work)?;
    let cwd = work.to_str().ok_or("utf-8 workdir")?;
    let db = scratch.0.join("acp.sqlite");
    // Keep the server owned by the test, even on assertion failure.
    let mut cmd = scratch.hya_with_runtime();
    cmd.args(["server", "run", "--bind", "127.0.0.1:0", "--db"])
        .arg(&db);
    let _server = ForegroundServer::start(
        cmd,
        "hya server listening on ",
        Some(&scratch.0.join("acp.sqlite.server.json")),
    )?;
    let mut acp = Acp::start(&scratch, &db)?;

    let ok = acp.new_session(cwd, json!([]))?;
    assert!(ok["result"]["sessionId"].is_string(), "{ok}");

    let http = acp.new_session(
        cwd,
        json!([{
            "type": "http",
            "name": "dead-http",
            "url": "http://user:url-pass@127.0.0.1:1/mcp?token=url-token",
            "headers": [{"name": "Authorization", "value": "Bearer header-secret"}],
        }]),
    )?;
    let err = &http["error"];
    assert_eq!(err["code"], -32012, "{http}");
    let msg = err["message"].as_str().unwrap_or_default();
    assert!(
        msg.starts_with("MCP server `dead-http` failed during initialize:"),
        "{http}"
    );
    let raw = http.to_string();
    for secret in ["url-pass", "url-token", "header-secret"] {
        assert!(!raw.contains(secret), "{secret} leaked: {raw}");
    }

    let stdio = acp.new_session(
        cwd,
        json!([{"name": "exits", "command": "/usr/bin/true", "args": [], "env": []}]),
    )?;
    assert_eq!(stdio["error"]["code"], -32012, "{stdio}");
    assert!(
        stdio["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .starts_with("MCP server `exits` failed during initialize:"),
        "{stdio}"
    );

    let relative = acp.new_session(
        cwd,
        json!([{"name": "relative", "command": "true", "args": [], "env": []}]),
    )?;
    assert_eq!(relative["error"]["code"], -32602, "{relative}");

    let (port, _fixture) = spawn_fixture(STREAMABLE_FIXTURE, &[]);
    let peer = json!({"type": "http", "name": "healthy", "url": format!("http://127.0.0.1:{port}/mcp"), "headers": []});
    let duplicate = acp.new_session(cwd, json!([peer, peer]))?;
    assert_eq!(duplicate["error"]["code"], -32602, "{duplicate}");
    assert_eq!(
        duplicate["error"]["data"],
        "MCP names must be distinct namespace segments"
    );

    let healthy = acp.new_session(cwd, json!([peer]))?;
    assert!(healthy["result"]["sessionId"].is_string(), "{healthy}");
    Ok(())
}

/// An OpenAI-compatible mock whose reply depends on the last message: a
/// prompt naming a job starts it in the background, the tool result gets a
/// "started" reply, and the job's completion notice gets the final answer.
#[cfg(unix)]
fn background_job_model() -> Result<String, Box<dyn std::error::Error>> {
    macro_rules! sse {
        ($delta:expr, $finish:literal) => {
            concat!(
                "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":",
                $delta,
                ",\"finish_reason\":null}]}\n\n",
                "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"",
                $finish,
                "\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":3,\"total_tokens\":13}}\n\n",
                "data: [DONE]\n\n"
            )
        };
    }
    macro_rules! job {
        ($cmd:literal) => {
            sse!(
                concat!(
                    "{\"role\":\"assistant\",\"tool_calls\":[{\"index\":0,\"id\":\"call_job\",\"type\":\"function\",\"function\":{\"name\":\"bash\",\"arguments\":\"{\\\"command\\\":\\\"",
                    $cmd,
                    "\\\",\\\"background\\\":true}\"}}]}"
                ),
                "tool_calls"
            )
        };
    }
    let lis = std::net::TcpListener::bind("127.0.0.1:0")?;
    let url = format!("http://{}/v1", lis.local_addr()?);
    crate::hot_reload_server::serve_mock_llm(lis, |body| {
        let req: Value = serde_json::from_str(&body).unwrap_or_default();
        let msgs = req["messages"].as_array().cloned().unwrap_or_default();
        let text = |m: &Value| match &m["content"] {
            Value::String(s) => s.clone(),
            v => v.to_string(),
        };
        let system = msgs
            .iter()
            .filter(|m| m["role"] == "system" || m["role"] == "developer")
            .map(text)
            .collect::<String>();
        let last = msgs.last().cloned().unwrap_or_default();
        if system.contains("title generator") {
            sse!("{\"role\":\"assistant\",\"content\":\"Job test\"}", "stop")
        } else if text(&last).contains("BACKGROUND JOB") {
            sse!(
                "{\"role\":\"assistant\",\"content\":\"FINAL: the job printed JOB-OUTPUT-42.\"}",
                "stop"
            )
        } else if last["role"] == "tool" {
            sse!(
                "{\"role\":\"assistant\",\"content\":\"Started the background job.\"}",
                "stop"
            )
        } else if text(&last).contains("hold the job") {
            job!("sleep 60; echo JOB-OUTPUT-42")
        } else if text(&last).contains("run the job") {
            job!("sleep 1; echo JOB-OUTPUT-42")
        } else {
            sse!("{\"role\":\"assistant\",\"content\":\"ok\"}", "stop")
        }
    });
    Ok(url)
}

#[cfg(unix)]
struct Reply {
    response: Value,
    text: String,
    /// Agent text sent after the `session/cancel`, if one was sent.
    after_cancel: Option<(std::time::Instant, String)>,
}

#[cfg(unix)]
impl Acp {
    fn send(&mut self, msg: &Value) -> std::io::Result<()> {
        writeln!(self.stdin, "{msg}")?;
        self.stdin.flush()
    }

    /// Send `session/prompt`, allow permission requests, and collect the
    /// agent's text. Once the text contains `cancel_at`, send `session/cancel`.
    fn prompt(
        &mut self,
        session: &str,
        text: &str,
        cancel_at: Option<&str>,
    ) -> Result<Reply, Box<dyn std::error::Error>> {
        self.next += 1;
        let id = self.next;
        self.send(
            &json!({"jsonrpc": "2.0", "id": id, "method": "session/prompt",
            "params": {"sessionId": session, "prompt": [{"type": "text", "text": text}]}}),
        )?;
        let (mut out, mut after_cancel) = (String::new(), None::<(std::time::Instant, String)>);
        loop {
            let msg: Value =
                serde_json::from_str(&self.lines.recv_timeout(Duration::from_secs(60))?)?;
            if msg["id"] == id && msg.get("method").is_none() {
                return Ok(Reply {
                    response: msg,
                    text: out,
                    after_cancel,
                });
            }
            if msg["method"] == "session/request_permission" {
                let option = msg["params"]["options"]
                    .as_array()
                    .and_then(|o| {
                        o.iter()
                            .find(|o| o["kind"].as_str().is_some_and(|k| k.starts_with("allow")))
                    })
                    .map(|o| o["optionId"].clone())
                    .ok_or("no allow option")?;
                self.send(&json!({"jsonrpc": "2.0", "id": msg["id"],
                    "result": {"outcome": {"outcome": "selected", "optionId": option}}}))?;
                continue;
            }
            let update = &msg["params"]["update"];
            if update["sessionUpdate"] != "agent_message_chunk" {
                continue;
            }
            let chunk = update["content"]["text"].as_str().unwrap_or_default();
            out.push_str(chunk);
            if let Some((_, text)) = after_cancel.as_mut() {
                text.push_str(chunk);
            } else if cancel_at.is_some_and(|c| out.contains(c)) {
                self.send(&json!({"jsonrpc": "2.0", "method": "session/cancel",
                    "params": {"sessionId": session}}))?;
                after_cancel = Some((std::time::Instant::now(), String::new()));
            }
        }
    }
}

/// `session/prompt` ends only after the background job the turn started has
/// finished and hya's wake-up turn has reported it, and that report reaches
/// the editor before `end_turn`. A cancel while it waits ends the prompt at
/// once and stops the job.
#[cfg(unix)]
#[test]
fn acp_prompt_reports_background_work_before_end_turn() -> crate::common::TestResult {
    let scratch = Scratch::new("hya-acp-background")?;
    let work = scratch.0.join("work");
    std::fs::create_dir_all(&work)?;
    let cfg = crate::hot_reload_server::configure_mock(&scratch, &background_job_model()?)?;
    std::fs::write(
        cfg.join("permissions.toml"),
        format!(
            "schema_version = 1\ndefault_mode = 'bypass'\n[projects.{work:?}]\ntrust = 'all'\n"
        ),
    )?;
    let db = scratch.0.join("acp.sqlite");
    let mut cmd = scratch.hya_with_runtime();
    cmd.args(["server", "run", "--bind", "127.0.0.1:0", "--db"])
        .arg(&db);
    let _server = ForegroundServer::start(
        cmd,
        "hya server listening on ",
        Some(&scratch.0.join("acp.sqlite.server.json")),
    )?;
    let mut acp = Acp::start(&scratch, &db)?;
    let cwd = work.to_str().ok_or("utf-8 workdir")?;
    let new = acp.new_session(cwd, json!([]))?;
    let session = new["result"]["sessionId"]
        .as_str()
        .ok_or("no session")?
        .to_owned();

    let done = acp.prompt(&session, "run the job", None)?;
    assert_eq!(
        done.response["result"]["stopReason"], "end_turn",
        "{}",
        done.response
    );
    let started = done.text.find("Started the background job.");
    let fin = done.text.find("FINAL: the job printed JOB-OUTPUT-42.");
    assert!(started.is_some() && fin > started, "{}", done.text);

    let held = acp.prompt(
        &session,
        "hold the job",
        Some("Started the background job."),
    )?;
    let (at, late) = held
        .after_cancel
        .ok_or("the prompt ended before its reply")?;
    assert!(
        at.elapsed() < Duration::from_secs(10),
        "cancel took {:?}",
        at.elapsed()
    );
    assert_eq!(
        held.response["result"]["stopReason"], "cancelled",
        "{}",
        held.response
    );
    assert!(!late.contains("FINAL"), "{late}");

    // The stopped job wakes nothing: the next prompt answers at once.
    let next = acp.prompt(&session, "hello", None)?;
    assert_eq!(
        next.response["result"]["stopReason"], "end_turn",
        "{}",
        next.response
    );
    assert_eq!(next.text, "ok");
    Ok(())
}

/// `hya exec` routed through a running server ends only after the background
/// job its turn started has finished and the wake-up turn has reported it, as
/// it does in process, and prints that report.
#[cfg(unix)]
#[test]
fn routed_exec_prints_the_background_job_report() -> crate::common::TestResult {
    let scratch = Scratch::new("hya-exec-background")?;
    let work = scratch.0.join("work");
    std::fs::create_dir_all(&work)?;
    let cfg = crate::hot_reload_server::configure_mock(&scratch, &background_job_model()?)?;
    std::fs::write(
        cfg.join("permissions.toml"),
        format!(
            "schema_version = 1\ndefault_mode = 'bypass'\n[projects.{work:?}]\ntrust = 'all'\n"
        ),
    )?;
    let db = scratch.0.join("exec.sqlite");
    let mut cmd = scratch.hya_with_runtime();
    cmd.args(["server", "run", "--bind", "127.0.0.1:0", "--db"])
        .arg(&db);
    let _server = ForegroundServer::start(
        cmd,
        "hya server listening on ",
        Some(&scratch.0.join("exec.sqlite.server.json")),
    )?;
    for json in [false, true] {
        let mut exec = scratch.hya_with_runtime();
        exec.current_dir(&work).arg("--db").arg(&db).arg("exec");
        if json {
            exec.arg("--json");
        }
        let out = crate::common::run_bounded(exec.arg("run the job"), Duration::from_secs(60))?;
        let stdout = String::from_utf8(out.stdout)?;
        assert!(
            out.status.success(),
            "{stdout}{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let started = stdout.find("Started the background job.");
        let fin = stdout.find("FINAL: the job printed JOB-OUTPUT-42.");
        assert!(started.is_some() && fin > started, "{stdout}");
    }
    Ok(())
}
