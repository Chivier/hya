//! `hya acp` over stdio and MCP startup errors.

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::process::{Child, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use serde_json::{Value, json};

use crate::common::{ForegroundServer, Scratch};
use crate::plugin::mcp::{STREAMABLE_FIXTURE, spawn_fixture};

#[cfg(unix)]
mod steer_fixture;

pub(super) struct Acp {
    child: Child,
    lines: mpsc::Receiver<String>,
    next: u64,
    init: Value,
}

impl Acp {
    pub(super) fn start(
        scratch: &Scratch,
        db: &std::path::Path,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        Self::start_with_capabilities(scratch, db, json!({}))
    }

    pub(super) fn start_with_capabilities(
        scratch: &Scratch,
        db: &std::path::Path,
        capabilities: Value,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let mut child = scratch
            .hya_with_runtime()
            .args(["acp", "--db"])
            .arg(db)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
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
            lines,
            next: 0,
            init: Value::Null,
        };
        acp.init = acp.call(
            "initialize",
            json!({"protocolVersion": 1, "clientCapabilities": capabilities, "clientInfo": {"name": "it", "version": "0"}}),
        )?;
        Ok(acp)
    }

    pub(super) fn initialize_result(&self) -> &Value {
        &self.init["result"]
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
        self.send(&req)?;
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

    // A server the user has not signed in to must not block the session, alone
    // or beside a healthy one, when it is created or loaded.
    for status in ["401 Unauthorized", "403 Forbidden"] {
        let url = refuse_every_request(status)?;
        let locked = json!({"type": "http", "name": "locked", "url": url, "headers": []});
        for servers in [json!([locked]), json!([locked, peer])] {
            let opened = acp.new_session(cwd, servers.clone())?;
            let session = &opened["result"]["sessionId"];
            assert!(session.is_string(), "{status}: {opened}");
            let loaded = acp.call(
                "session/load",
                json!({"sessionId": session, "cwd": cwd, "mcpServers": servers}),
            )?;
            assert!(loaded.get("error").is_none(), "{status}: {loaded}");
        }
        // Servers after the skipped one are still started.
        let dead =
            json!({"type": "http", "name": "dead", "url": "http://127.0.0.1:1/mcp", "headers": []});
        let refused = acp.new_session(cwd, json!([locked, dead]))?;
        assert_eq!(refused["error"]["code"], -32012, "{status}: {refused}");
    }
    Ok(())
}

/// An HTTP MCP endpoint that answers every request with `status`.
fn refuse_every_request(status: &'static str) -> std::io::Result<String> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let url = format!("http://{}/mcp", listener.local_addr()?);
    std::thread::spawn(move || {
        for mut stream in listener.incoming().map_while(Result::ok) {
            let mut reader = BufReader::new(&stream);
            let (mut line, mut length) = (String::new(), 0);
            while reader.read_line(&mut line).is_ok_and(|n| n > 2) {
                if let Some((name, value)) = line.split_once(':')
                    && name.eq_ignore_ascii_case("content-length")
                {
                    length = value.trim().parse().unwrap_or(0);
                }
                line.clear();
            }
            let _ = std::io::copy(&mut reader.take(length), &mut std::io::sink());
            let _ = write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
        }
    });
    Ok(url)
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
    crate::common::serve_mock_llm(lis, |body| {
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
        let stdin = self
            .child
            .stdin
            .as_mut()
            .ok_or(std::io::ErrorKind::BrokenPipe)?;
        writeln!(stdin, "{msg}")?;
        stdin.flush()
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
    let cfg = crate::common::configure_mock(&scratch, &background_job_model()?)?;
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
    let cfg = crate::common::configure_mock(&scratch, &background_job_model()?)?;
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

#[cfg(unix)]
mod steering_tests {
    use super::*;
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::time::Instant;

    use serde_json::json;

    use crate::acp_cli::steer_fixture::{
        Gate, McpFixture, ModelRequest, ModelServer, box_err, http_json, message_text,
        read_text_or_empty, session_events, session_messages, wait_file, wait_user_message_id,
    };

    type ConvResult<T> = Result<T, Box<dyn std::error::Error>>;

    struct Conversation {
        acp: Acp,
        frames: Vec<Value>,
        responses: HashMap<u64, Value>,
        sent: Vec<Value>,
    }

    impl Conversation {
        fn start(scratch: &Scratch, db: &Path) -> ConvResult<Self> {
            let acp = Acp::start(scratch, db)?;
            Ok(Self {
                acp,
                frames: Vec::new(),
                responses: HashMap::new(),
                sent: Vec::new(),
            })
        }

        fn request(&mut self, method: &str, params: Value) -> ConvResult<u64> {
            self.acp.next += 1;
            let id = self.acp.next;
            let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
            self.sent.push(message.clone());
            self.acp.send(&message)?;
            Ok(id)
        }

        fn notify(&mut self, method: &str, params: Value) -> ConvResult<()> {
            let message = json!({"jsonrpc": "2.0", "method": method, "params": params});
            self.sent.push(message.clone());
            self.acp.send(&message)?;
            Ok(())
        }

        fn process(&mut self, message: Value) -> ConvResult<()> {
            if message.get("method").and_then(Value::as_str) == Some("session/request_permission") {
                let option = message["params"]["options"]
                    .as_array()
                    .and_then(|options| {
                        options
                            .iter()
                            .find(|option| {
                                option["kind"]
                                    .as_str()
                                    .is_some_and(|kind| kind.starts_with("allow"))
                            })
                            .map(|option| option["optionId"].clone())
                    })
                    .ok_or_else(|| box_err(format!("no allow option in {}", message)))?;
                self.acp.send(&json!({
                    "jsonrpc": "2.0",
                    "id": message["id"],
                    "result": {"outcome": {"outcome": "selected", "optionId": option}}
                }))?;
            }
            if message.get("method").is_none()
                && let Some(id) = message["id"].as_u64()
            {
                self.responses.insert(id, message.clone());
            }
            self.frames.push(message);
            Ok(())
        }

        fn wait_response(&mut self, id: u64, timeout: Duration) -> ConvResult<Value> {
            let deadline = Instant::now() + timeout;
            loop {
                if let Some(response) = self.responses.get(&id) {
                    return Ok(response.clone());
                }
                let remaining = deadline
                    .checked_duration_since(Instant::now())
                    .ok_or_else(|| box_err(format!("timed out waiting for response id {id}")))?;
                let line =
                    self.acp.lines.recv_timeout(remaining).map_err(|error| {
                        box_err(format!("waiting for response id {id}: {error}"))
                    })?;
                let message: Value = serde_json::from_str(&line)?;
                self.process(message)?;
            }
        }

        fn wait_frame<F>(&mut self, what: &str, timeout: Duration, pred: F) -> ConvResult<Value>
        where
            F: Fn(&Value) -> bool,
        {
            let deadline = Instant::now() + timeout;
            loop {
                if let Some(found) = self.frames.iter().find(|frame| pred(frame)) {
                    return Ok(found.clone());
                }
                let remaining = deadline
                    .checked_duration_since(Instant::now())
                    .ok_or_else(|| box_err(format!("timed out waiting for frame: {what}")))?;
                let line = self
                    .acp
                    .lines
                    .recv_timeout(remaining)
                    .map_err(|error| box_err(format!("waiting for frame `{what}`: {error}")))?;
                let message: Value = serde_json::from_str(&line)?;
                self.process(message)?;
            }
        }

        fn drain_for(&mut self, duration: Duration) -> ConvResult<()> {
            let deadline = Instant::now() + duration;
            while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
                if remaining.is_zero() {
                    break;
                }
                match self.acp.lines.recv_timeout(remaining) {
                    Ok(line) => {
                        let message: Value = serde_json::from_str(&line)?;
                        self.process(message)?;
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => break,
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        return Err(box_err("hya acp stdout closed"));
                    }
                }
            }
            Ok(())
        }

        fn new_session(
            &mut self,
            cwd: &str,
            servers: Value,
            timeout: Duration,
        ) -> ConvResult<String> {
            let id = self.request("session/new", json!({"cwd": cwd, "mcpServers": servers}))?;
            let response = self.wait_response(id, timeout)?;
            response["result"]["sessionId"]
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| box_err(format!("session/new returned no sessionId: {response}")))
        }
    }

    struct Env {
        conv: Conversation,
        _server: ForegroundServer,
        _model: ModelServer,
        _scratch: Scratch,
        work: PathBuf,
        url: String,
    }

    impl Env {
        fn start(name: &str, model: ModelServer, config_extra: Option<&str>) -> ConvResult<Self> {
            let scratch = Scratch::new(name)?;
            let work = scratch.0.join("work");
            std::fs::create_dir_all(&work)?;
            let cfg = crate::common::configure_mock(&scratch, &model.url)?;
            if let Some(extra) = config_extra {
                std::fs::write(
                    cfg.join("config.toml"),
                    format!("schema_version = 3\ndefault_model = \"mock/test-model\"\n{extra}"),
                )?;
            }
            std::fs::write(
                cfg.join("permissions.toml"),
                format!(
                    "schema_version = 1\ndefault_mode = 'bypass'\n[projects.{work:?}]\ntrust = 'all'\n"
                ),
            )?;
            let db = scratch.0.join("acp.sqlite");
            crate::common::create_db(&db)?;
            let mut cmd = scratch.hya_with_runtime();
            cmd.args(["server", "run", "--bind", "127.0.0.1:0", "--db"])
                .arg(&db);
            let server = ForegroundServer::start(
                cmd,
                "hya server listening on ",
                Some(&scratch.0.join("acp.sqlite.server.json")),
            )?;
            let url = server.url.clone();
            let conv = Conversation::start(&scratch, &db)?;
            let acp = &conv.acp;
            assert_eq!(
                acp.initialize_result()["_meta"]["steering"]["supported"],
                json!(true),
                "initialize must advertise native steer for a steering daemon: {}",
                acp.initialize_result()
            );
            Ok(Self {
                conv,
                _server: server,
                _model: model,
                _scratch: scratch,
                work,
                url,
            })
        }

        fn session(&mut self, mcp: Value) -> ConvResult<String> {
            let cwd = self
                .work
                .to_str()
                .ok_or_else(|| box_err("workdir is not UTF-8"))?
                .to_owned();
            self.conv.new_session(&cwd, mcp, Duration::from_secs(60))
        }
    }

    fn prompt_after_kill(
        env: &mut Env,
        session: &str,
        capabilities: Value,
    ) -> ConvResult<(Conversation, u64)> {
        // SIGKILL the editor process only. The foreground daemon still owns the turn.
        env.conv.acp.child.kill()?;
        env.conv.acp.child.wait()?;
        let db = env._scratch.0.join("acp.sqlite");
        let mut second = Conversation {
            acp: Acp::start_with_capabilities(&env._scratch, &db, capabilities)?,
            frames: Vec::new(),
            responses: HashMap::new(),
            sent: Vec::new(),
        };
        let load = second.request(
            "session/load",
            json!({"sessionId": session, "cwd": env.work, "mcpServers": []}),
        )?;
        let loaded = second.wait_response(load, Duration::from_secs(30))?;
        assert!(loaded.get("result").is_some(), "{loaded}");
        let prompt = second.request(
            "session/prompt",
            json!({"sessionId": session, "prompt": text_blocks("BUSY-VISIBILITY-SECOND")}),
        )?;
        Ok((second, prompt))
    }

    #[test]
    fn acp_busy_visibility_after_kill_tracks_the_replayed_tool_before_admission()
    -> crate::common::TestResult {
        let finish = Gate::new();
        let held = finish.clone();
        let model = ModelServer::start(move |request, responder| {
            if request.is_title() {
                responder.text("Busy visibility test", None);
            } else if request.has_user_text("BUSY-VISIBILITY-SECOND") {
                responder.text("NEW-REPLY", None);
            } else if request.tool_results("call_busy").is_empty() {
                responder.tool_call(
                    "call_busy",
                    "bash",
                    &json!({"command": gate_command("busy", "OLD-TOOL-DONE"), "background": false}),
                    None,
                );
            } else {
                let _ = held.wait(Duration::from_secs(30));
                responder.text("OLD-REPLY", None);
            }
        })?;
        let mut env = Env::start("hya-acp-busy-visibility", model, None)?;
        let session = env.session(json!([]))?;
        env.conv.request(
            "session/prompt",
            json!({"sessionId": session, "prompt": text_blocks("FIRST")}),
        )?;
        wait_file(&env.work.join("busy.starts"), Duration::from_secs(30))?;
        let (mut second, prompt) =
            prompt_after_kill(&mut env, &session, json!({"session": {"notices": {}}}))?;
        let replay = std::mem::take(&mut second.frames);
        let call = replay
            .iter()
            .map(|f| &f["params"]["update"])
            .find(|u| u["sessionUpdate"] == "tool_call" && u["status"] == "in_progress")
            .ok_or("load did not replay the running tool")?;
        let notice = |f: &Value| f["params"]["update"]["sessionUpdate"] == "notice";
        let wait = second.wait_frame("waiting notice", Duration::from_secs(5), notice)?;
        assert_eq!(
            wait["params"]["update"]["title"],
            "Waiting for the previous turn to finish"
        );
        std::fs::write(env.work.join("busy.release"), "open")?;
        let completed = |f: &Value| {
            let u = &f["params"]["update"];
            u["sessionUpdate"] == "tool_call_update"
                && u["toolCallId"] == call["toolCallId"]
                && u["status"] == "completed"
        };
        // The first model reply is gated until the second editor sees completion.
        second.wait_frame("previous tool completed", Duration::from_secs(5), completed)?;
        assert!(!second.responses.contains_key(&prompt));
        finish.open();
        let response = second.wait_response(prompt, Duration::from_secs(30))?;
        assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");
        assert_eq!(response_count(&second.frames, prompt), 1);
        assert_eq!(second.frames.iter().filter(|f| notice(f)).count(), 1);
        assert_eq!(second.frames.iter().filter(|f| completed(f)).count(), 1);
        assert_eq!(agent_text(&second.frames, &session), "NEW-REPLY");
        assert!(!json!(second.frames).to_string().contains("OLD-"));
        Ok(())
    }

    #[test]
    fn acp_busy_visibility_without_notices_keeps_previous_permissions_private()
    -> crate::common::TestResult {
        let release = Gate::new();
        let held = release.clone();
        let model = ModelServer::start(move |request, responder| {
            if request.is_title() {
                responder.text("Busy permission test", None);
            } else if request.tool_results("call_private").is_empty() {
                let _ = held.wait(Duration::from_secs(30));
                responder.tool_call(
                    "call_private",
                    "bash",
                    &json!({"command": "echo PRIVATE-COMMAND"}),
                    None,
                );
            } else {
                responder.text("UNEXPECTED-REPLY", None);
            }
        })?;
        let mut env = Env::start("hya-acp-busy-permission", model, None)?;
        let session = env.session(json!([]))?;
        let mode = env.conv.acp.call(
            "session/set_mode",
            json!({"sessionId": session, "modeId": "default"}),
        )?;
        assert!(mode.get("result").is_some(), "{mode}");
        env.conv.request(
            "session/prompt",
            json!({"sessionId": session, "prompt": text_blocks("FIRST")}),
        )?;
        env._model
            .log
            .wait_scenario("first model request", Duration::from_secs(30), |r| {
                r.has_user_text("FIRST")
            })?;
        let (mut second, prompt) = prompt_after_kill(&mut env, &session, json!({}))?;
        second.frames.clear();
        let waiting = |f: &Value| f["params"]["update"]["sessionUpdate"] == "agent_thought_chunk";
        let wait = second.wait_frame("waiting status", Duration::from_secs(5), waiting)?;
        assert!(
            wait.to_string()
                .contains("Waiting for the previous turn to finish")
        );
        release.open();
        let response = second.wait_response(prompt, Duration::from_secs(15))?;
        assert_eq!(response["error"]["code"], -32010, "{response}");
        assert_eq!(second.frames.iter().filter(|f| waiting(f)).count(), 1);
        assert!(agent_text(&second.frames, &session).is_empty());
        assert!(!json!(second.frames).to_string().contains("PRIVATE-COMMAND"));
        assert!(
            second
                .frames
                .iter()
                .all(|f| f["params"]["update"]["sessionUpdate"] != "notice"
                    && f["method"] != "session/request_permission"
                    && f["method"] != "elicitation/create")
        );
        Ok(())
    }

    fn text_blocks(text: &str) -> Vec<Value> {
        vec![json!({"type": "text", "text": text})]
    }

    #[test]
    fn interrupted_prompt_recovers_two_permissions_only_for_its_editor() -> ConvResult<()> {
        let timeout = Duration::from_secs(20);
        let gate = Gate::new();
        let held = gate.clone();
        let partial = Gate::new();
        let written = partial.clone();
        let model = ModelServer::start(move |req, reply| {
            if req.is_title() {
                reply.text("Recovery", None);
            } else if req.tool_result("first").is_some() {
                reply.text("RECOVERED", None);
            } else if req.has_user_text("interrupted by a restart") {
                let calls: Vec<_> = ["first", "second"].into_iter().enumerate().map(|(i, id)| {
                    json!({"index":i, "id":id, "type":"function", "function":{"name":"bash",
                        "arguments":json!({"command":format!("echo {id} >> {id}.ran")}).to_string()}})
                }).collect();
                let _ = reply.delta(json!({"role":"assistant", "tool_calls":calls}), None, None);
                let _ = reply.delta(json!({}), Some("tool_calls"), None);
            } else {
                let _ = reply.delta(
                    json!({"role":"assistant", "content":"Starting partial write"}),
                    None,
                    None,
                );
                let _ = reply.delta(
                    json!({"tool_calls":[{"index":0,
                    "id":"partial", "type":"function", "function":{"name":"write",
                    "arguments":r#"{"path":"unfinished"#}}]}),
                    None,
                    None,
                );
                written.open();
                held.wait(Duration::from_secs(40));
            }
        })?;
        let scratch = Scratch::new("hya-acp-recover")?;
        let work = scratch.0.join("work");
        std::fs::create_dir_all(&work)?;
        let cfg = crate::common::configure_mock(&scratch, &model.url)?;
        std::fs::write(
            cfg.join("permissions.toml"),
            format!(
                "schema_version = 1\ndefault_mode = 'default'\n[projects.{work:?}]\ntrust = 'all'\n"
            ),
        )?;
        let db = scratch.0.join("acp.sqlite");
        crate::common::create_db(&db)?;
        let start = || {
            let mut cmd = scratch.hya_with_runtime();
            cmd.args(["server", "run", "--bind", "127.0.0.1:0", "--db"])
                .arg(&db);
            ForegroundServer::start(
                cmd,
                "hya server listening on ",
                Some(&scratch.0.join("acp.sqlite.server.json")),
            )
        };
        let mut server = start()?;
        let mut a = Conversation::start(&scratch, &db)?;
        let cwd = work.to_str().ok_or("utf-8 workdir")?;
        let session = a.new_session(cwd, json!([]), timeout)?;
        let load = json!({"sessionId":session, "cwd":work, "mcpServers":[]});
        let mut b = Acp::start(&scratch, &db)?;
        assert!(b.call("session/load", load.clone())?["result"].is_object());
        let prompt = |text| json!({"sessionId":session,"prompt":text_blocks(text)});
        let original = a.request("session/prompt", prompt("original task"))?;
        assert!(partial.wait(timeout), "no streamed tool input");
        assert!(b.call("session/close", json!({"sessionId":session}))?["result"].is_object());
        drop(b.child.stdin.take());
        crate::common::wait_until("observer exits", timeout, || {
            b.child.try_wait().is_ok_and(|status| status.is_some())
        })?;
        assert!(b.child.wait()?.success());
        assert_eq!(
            http_json(&server.url, "GET", &format!("/v2/sessions/{session}"), None)?.1["busy"],
            true
        );
        assert!(server.terminate()?.success());
        gate.open();
        let failure = a.wait_response(original, timeout)?;
        let server = start()?;
        let pending = || -> ConvResult<usize> {
            let (status, list) = http_json(
                &server.url,
                "GET",
                &format!("/v2/interactions?session={session}"),
                None,
            )?;
            assert_eq!(status, 200, "{list}");
            Ok(list["interactions"].as_array().map_or(0, Vec::len))
        };
        crate::common::wait_until("both restored approvals", timeout, || {
            pending().is_ok_and(|count| count == 2)
        })?;
        let mut other = Conversation::start(&scratch, &db)?;
        let loaded = other.request("session/load", load)?;
        assert!(other.wait_response(loaded, timeout)?["result"].is_object());
        let competing = other.request("session/prompt", prompt("competing"))?;
        assert_eq!(
            other.wait_response(competing, timeout)?["error"]["code"],
            -32010
        );
        assert_eq!(pending()?, 2);
        let retry = a.request("session/prompt", prompt("do not submit"))?;
        let result = a.wait_response(retry, timeout)?;
        assert_eq!(
            result["result"]["stopReason"], "end_turn",
            "{result}, prior response {failure}"
        );
        assert_eq!(
            failure["error"]["data"]["code"], "turn_interrupted",
            "{failure}"
        );
        assert_eq!(
            a.frames
                .iter()
                .filter(|f| f["method"] == "session/request_permission")
                .count(),
            2
        );
        assert_eq!(pending()?, 0);
        for id in ["first", "second"] {
            assert_eq!(
                std::fs::read_to_string(work.join(format!("{id}.ran")))?,
                format!("{id}\n")
            );
        }
        assert!(!work.join("unfinished").exists());
        let transcript = session_messages(&server.url, &session)?.to_string();
        assert!(!transcript.contains("do not submit"));
        assert_eq!(transcript.matches("original task").count(), 1);
        assert_eq!(transcript.matches("RECOVERED").count(), 1);
        Ok(())
    }

    /// A daemon that can restart on the same database, with one editor.
    struct Rig {
        scratch: Scratch,
        work: PathBuf,
        db: PathBuf,
        _model: ModelServer,
    }

    const RECOVER: Duration = Duration::from_secs(25);

    impl Rig {
        fn new(name: &str, model: ModelServer, mode: &str) -> ConvResult<Self> {
            let scratch = Scratch::new(name)?;
            let work = scratch.0.join("work");
            std::fs::create_dir_all(&work)?;
            let cfg = crate::common::configure_mock(&scratch, &model.url)?;
            std::fs::write(
                cfg.join("permissions.toml"),
                format!(
                    "schema_version = 1\ndefault_mode = '{mode}'\n[projects.{work:?}]\ntrust = 'all'\n"
                ),
            )?;
            let db = scratch.0.join("acp.sqlite");
            crate::common::create_db(&db)?;
            Ok(Self {
                scratch,
                work,
                db,
                _model: model,
            })
        }

        fn discovery(&self) -> PathBuf {
            self.scratch.0.join("acp.sqlite.server.json")
        }

        fn serve(&self) -> ConvResult<ForegroundServer> {
            let mut cmd = self.scratch.hya_with_runtime();
            cmd.args(["server", "run", "--bind", "127.0.0.1:0", "--db"])
                .arg(&self.db);
            ForegroundServer::start(cmd, "hya server listening on ", Some(&self.discovery()))
        }

        fn open(&self) -> ConvResult<(Conversation, String)> {
            let mut conv = Conversation::start(&self.scratch, &self.db)?;
            let cwd = self.work.to_str().ok_or("utf-8 workdir")?;
            let session = conv.new_session(cwd, json!([]), RECOVER)?;
            Ok((conv, session))
        }
    }

    fn prompt(conv: &mut Conversation, session: &str, text: &str) -> ConvResult<u64> {
        conv.request(
            "session/prompt",
            json!({"sessionId": session, "prompt": text_blocks(text)}),
        )
    }

    fn wait_chunk(conv: &mut Conversation, text: &str) -> ConvResult<()> {
        conv.wait_frame(text, RECOVER, |f| f.to_string().contains(text))?;
        Ok(())
    }

    fn permission_requests(conv: &Conversation) -> usize {
        conv.frames
            .iter()
            .filter(|f| f["method"] == "session/request_permission")
            .count()
    }

    fn assert_interrupted(response: &Value) {
        assert_eq!(
            response["error"]["data"]["code"], "turn_interrupted",
            "{response}"
        );
    }

    /// Forward each connection to `upstream`, but answer the next turn wait
    /// with HTTP 500 when `fail` is set.
    fn failing_proxy(
        upstream: &str,
        fail: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> ConvResult<String> {
        use std::net::{Shutdown, TcpListener, TcpStream};
        use std::sync::atomic::Ordering::SeqCst;
        let upstream = upstream
            .trim_start_matches("http://")
            .trim_end_matches('/')
            .to_owned();
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let url = format!("http://{}", listener.local_addr()?);
        let forward = move |mut client: TcpStream| -> std::io::Result<()> {
            let (mut head, mut byte) = (Vec::new(), [0; 1]);
            while !head.ends_with(b"\r\n\r\n") {
                client.read_exact(&mut byte)?;
                head.push(byte[0]);
            }
            let head = String::from_utf8_lossy(&head).into_owned();
            let (line, rest) = head.split_once("\r\n").unwrap_or_default();
            if line.contains("/wait") && fail.swap(false, SeqCst) {
                return client.write_all(
                    b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
            let mut server = TcpStream::connect(&upstream)?;
            write!(server, "{line}\r\nConnection: close\r\n{rest}")?;
            let (mut from, mut to) = (client.try_clone()?, server.try_clone()?);
            std::thread::spawn(move || std::io::copy(&mut from, &mut to));
            let _ = std::io::copy(&mut server, &mut client);
            client.shutdown(Shutdown::Both)
        };
        std::thread::spawn(move || {
            for client in listener.incoming().map_while(Result::ok) {
                let forward = forward.clone();
                std::thread::spawn(move || forward(client));
            }
        });
        Ok(url)
    }

    #[test]
    fn a_failed_request_to_a_live_daemon_does_not_drop_the_next_prompt() -> ConvResult<()> {
        use std::sync::{Arc, atomic::AtomicBool, atomic::Ordering::SeqCst};
        let gate = Gate::new();
        let held = gate.clone();
        let model = ModelServer::start(move |req, reply| {
            if req.is_title() {
                reply.text("Recovery", None);
            } else if req.has_user_text("second prompt") {
                reply.text("SECOND-RAN", None);
            } else {
                let _ = reply.delta(json!({"role":"assistant", "content":"WORKING"}), None, None);
                held.wait(Duration::from_secs(40));
            }
        })?;
        let rig = Rig::new("hya-acp-live-error", model, "bypass")?;
        let server = rig.serve()?;
        let fail = Arc::new(AtomicBool::new(false));
        let mut discovery: Value = serde_json::from_slice(&std::fs::read(rig.discovery())?)?;
        discovery["url"] = json!(failing_proxy(&server.url, fail.clone())?);
        std::fs::write(rig.discovery(), serde_json::to_vec(&discovery)?)?;
        let (mut conv, session) = rig.open()?;
        let first = prompt(&mut conv, &session, "first prompt")?;
        wait_chunk(&mut conv, "WORKING")?;
        fail.store(true, SeqCst);
        let first = conv.wait_response(first, RECOVER)?;
        assert_eq!(first["error"]["code"], -32603, "{first}");
        gate.open();
        let second = prompt(&mut conv, &session, "second prompt")?;
        let second = conv.wait_response(second, RECOVER)?;
        assert_eq!(second["result"]["stopReason"], "end_turn", "{second}");
        assert!(
            session_messages(&server.url, &session)?
                .to_string()
                .contains("SECOND-RAN")
        );
        Ok(())
    }

    #[test]
    fn a_steered_turn_is_recovered_after_a_restart() -> ConvResult<()> {
        let (gate, reached, restored) = (Gate::new(), Gate::new(), Gate::new());
        let (held, mark, release) = (gate.clone(), reached.clone(), restored.clone());
        let model = ModelServer::start(move |req, reply| {
            if req.is_title() {
                reply.text("Recovery", None);
            } else if req.has_user_text("interrupted by a restart") {
                release.wait(Duration::from_secs(40));
                reply.text("RECOVERED", None);
            } else if req.has_user_text("STEER-ME") {
                let _ = reply.delta(json!({"role":"assistant", "content":"STEERED"}), None, None);
                mark.open();
                held.wait(Duration::from_secs(40));
            } else {
                let args = json!({"command": gate_command("steer", "X"), "background": false});
                reply.tool_call("call_gate", "bash", &args, None);
            }
        })?;
        let rig = Rig::new("hya-acp-steer-restart", model, "bypass")?;
        let mut server = rig.serve()?;
        let (mut conv, session) = rig.open()?;
        let first = prompt(&mut conv, &session, "original task")?;
        wait_file(&rig.work.join("steer.starts"), RECOVER)?;
        let turn = wait_user_message_id(&server.url, &session, RECOVER)?;
        let steer = conv.request(
            "_session/steering",
            steer_text_params(&session, "STEER-ME", None, Some(&turn), None),
        )?;
        assert_injected(&conv.wait_response(steer, RECOVER)?, &turn)?;
        assert!(reached.wait(RECOVER), "no request after the steer");
        wait_chunk(&mut conv, "STEERED")?;
        assert!(server.terminate()?.success());
        gate.open();
        assert_interrupted(&conv.wait_response(first, RECOVER)?);
        let _server = rig.serve()?;
        let retry = prompt(&mut conv, &session, "do not submit")?;
        wait_chunk(&mut conv, "Reconnected to the restored turn")?;
        restored.open();
        let retry = conv.wait_response(retry, RECOVER)?;
        assert_eq!(retry["result"]["stopReason"], "end_turn", "{retry}");
        std::fs::write(rig.work.join("steer.release"), "")?;
        Ok(())
    }

    #[test]
    fn a_wake_up_turn_of_the_prompt_is_recovered_after_a_restart() -> ConvResult<()> {
        let (gate, restored) = (Gate::new(), Gate::new());
        let (held, release) = (gate.clone(), restored.clone());
        let model = ModelServer::start(move |req, reply| {
            if req.is_title() {
                reply.text("Recovery", None);
            } else if req.has_user_text("interrupted by a restart") {
                release.wait(Duration::from_secs(40));
                reply.text("RECOVERED", None);
            } else if has_runtime_notice(req) {
                let _ = reply.delta(json!({"role":"assistant", "content":"WOKEN"}), None, None);
                held.wait(Duration::from_secs(40));
            } else if req.tool_result("call_job").is_some() {
                reply.text("STARTED", None);
            } else {
                let args = json!({"command": "sleep 2; echo job", "background": true});
                reply.tool_call("call_job", "bash", &args, None);
            }
        })?;
        let rig = Rig::new("hya-acp-wake-restart", model, "bypass")?;
        let mut server = rig.serve()?;
        let (mut conv, session) = rig.open()?;
        let first = prompt(&mut conv, &session, "original task")?;
        wait_chunk(&mut conv, "WOKEN")?;
        assert!(server.terminate()?.success());
        gate.open();
        assert_interrupted(&conv.wait_response(first, RECOVER)?);
        let _server = rig.serve()?;
        let retry = prompt(&mut conv, &session, "do not submit")?;
        wait_chunk(&mut conv, "Reconnected to the restored turn")?;
        restored.open();
        let retry = conv.wait_response(retry, RECOVER)?;
        assert_eq!(retry["result"]["stopReason"], "end_turn", "{retry}");
        Ok(())
    }

    #[test]
    fn a_prompt_after_the_restored_turn_ended_is_submitted() -> ConvResult<()> {
        let gate = Gate::new();
        let held = gate.clone();
        let model = ModelServer::start(move |req, reply| {
            if req.is_title() {
                reply.text("Recovery", None);
            } else if req.has_user_text("new work") {
                reply.text("NEW-DONE", None);
            } else if req.has_user_text("interrupted by a restart") {
                reply.text("RECOVERED", None);
            } else {
                let _ = reply.delta(json!({"role":"assistant", "content":"WORKING"}), None, None);
                held.wait(Duration::from_secs(40));
            }
        })?;
        let rig = Rig::new("hya-acp-restore-ended", model, "bypass")?;
        let mut server = rig.serve()?;
        let (mut conv, session) = rig.open()?;
        let first = prompt(&mut conv, &session, "original task")?;
        wait_chunk(&mut conv, "WORKING")?;
        assert!(server.terminate()?.success());
        gate.open();
        assert_interrupted(&conv.wait_response(first, RECOVER)?);
        let server = rig.serve()?;
        crate::common::wait_until("the restored turn ends", RECOVER, || {
            session_messages(&server.url, &session)
                .is_ok_and(|m| m.to_string().contains("RECOVERED"))
                && http_json(&server.url, "GET", &format!("/v2/sessions/{session}"), None)
                    .is_ok_and(|(_, info)| info["busy"] != true)
        })?;
        let next = prompt(&mut conv, &session, "new work")?;
        let next = conv.wait_response(next, RECOVER)?;
        assert_eq!(next["result"]["stopReason"], "end_turn", "{next}");
        let chunk = |text: &str| {
            conv.frames.iter().position(|f| {
                f["params"]["update"]["sessionUpdate"] == "agent_message_chunk"
                    && f.to_string().contains(text)
            })
        };
        let (restored, answer) = (chunk("RECOVERED"), chunk("NEW-DONE"));
        assert!(restored.is_some() && restored < answer, "{:?}", conv.frames);
        assert!(chunk("Reconnected").is_none());
        let transcript = session_messages(&server.url, &session)?.to_string();
        assert_eq!(transcript.matches("new work").count(), 1);
        Ok(())
    }

    #[test]
    fn recovery_follows_a_second_restart_and_reports_usage() -> ConvResult<()> {
        let gate = Gate::new();
        let held = gate.clone();
        let model = ModelServer::start(move |req, reply| {
            if req.is_title() {
                reply.text("Recovery", None);
            } else if req.tool_result("call_last").is_some() {
                reply.text("DONE", Some((40, 6)));
            } else if req.has_user_text("interrupted by a restart") {
                let restores = req.raw.matches("interrupted by a restart").count();
                let id = if restores == 1 {
                    "call_first"
                } else {
                    "call_last"
                };
                let args = json!({"command": format!("echo {id} >> ran")});
                reply.tool_call(id, "bash", &args, Some((31, 5)));
            } else {
                let _ = reply.delta(json!({"role":"assistant", "content":"WORKING"}), None, None);
                held.wait(Duration::from_secs(60));
            }
        })?;
        let rig = Rig::new("hya-acp-restart-twice", model, "default")?;
        let mut server = rig.serve()?;
        let (mut conv, session) = rig.open()?;
        let first = prompt(&mut conv, &session, "original task")?;
        wait_chunk(&mut conv, "WORKING")?;
        assert!(server.terminate()?.success());
        gate.open();
        assert_interrupted(&conv.wait_response(first, RECOVER)?);

        let mut server = rig.serve()?;
        let reattached = prompt(&mut conv, &session, "do not submit")?;
        // Read the approval without answering it, then lose the daemon again.
        while !conv
            .acp
            .lines
            .recv_timeout(RECOVER)?
            .contains("session/request_permission")
        {}
        assert!(server.terminate()?.success());
        assert_interrupted(&conv.wait_response(reattached, RECOVER)?);

        // Prompt at once: the editor has not streamed the second restore yet.
        let _server = rig.serve()?;
        let last = prompt(&mut conv, &session, "do not submit")?;
        let last = conv.wait_response(last, RECOVER)?;
        assert_eq!(last["result"]["stopReason"], "end_turn", "{last}");
        assert_eq!(last["result"]["usage"]["totalTokens"], 82, "{last}");
        assert_eq!(permission_requests(&conv), 1);
        assert!(
            conv.frames.iter().any(|f| f["method"] == "session/update"
                && f["params"]["update"]["status"] == "in_progress"
                && f.to_string().contains("call_last")),
            "the restored turn's running tool call never reached the editor"
        );
        assert_eq!(
            std::fs::read_to_string(rig.work.join("ran"))?,
            "call_last\n"
        );
        Ok(())
    }

    #[test]
    fn a_recovered_prompt_shows_the_approvals_of_its_subagents() -> ConvResult<()> {
        let (gate, restored) = (Gate::new(), Gate::new());
        let (held, release) = (gate.clone(), restored.clone());
        let model = ModelServer::start(move |req, reply| {
            if req.is_title() {
                reply.text("Recovery", None);
            } else if req.tool_result("call_child").is_some() {
                reply.text("CHILD-DONE", None);
            } else if req.has_user_text("child task") {
                let args = json!({"command": "echo child >> child.ran"});
                reply.tool_call("call_child", "bash", &args, None);
            } else if req.has_user_text("interrupted by a restart") {
                let _ = reply.delta(
                    json!({"role":"assistant", "content":"RESTORED"}),
                    None,
                    None,
                );
                release.wait(Duration::from_secs(40));
                reply.text(" END", None);
            } else {
                let _ = reply.delta(json!({"role":"assistant", "content":"WORKING"}), None, None);
                held.wait(Duration::from_secs(40));
            }
        })?;
        let rig = Rig::new("hya-acp-child-approval", model, "default")?;
        let mut server = rig.serve()?;
        let (mut conv, session) = rig.open()?;
        let first = prompt(&mut conv, &session, "original task")?;
        wait_chunk(&mut conv, "WORKING")?;
        assert!(server.terminate()?.success());
        gate.open();
        assert_interrupted(&conv.wait_response(first, RECOVER)?);

        let server = rig.serve()?;
        let (status, child) = http_json(
            &server.url,
            "POST",
            "/v2/sessions",
            Some(&json!({"parent": session, "workdir": rig.work})),
        )?;
        assert!((200..300).contains(&status), "{child}");
        let child = child["session"]["id"]
            .as_str()
            .ok_or("no child session")?
            .to_owned();
        let (status, turn) = http_json(
            &server.url,
            "POST",
            &format!("/v2/sessions/{child}/turns"),
            Some(&json!({"prompt": {"text": "child task"}})),
        )?;
        assert!((200..300).contains(&status), "{turn}");
        let retry = prompt(&mut conv, &session, "do not submit")?;
        conv.wait_frame("the child's approval", RECOVER, |f| {
            f["method"] == "session/request_permission"
        })?;
        wait_file(&rig.work.join("child.ran"), RECOVER)?;
        restored.open();
        let retry = conv.wait_response(retry, RECOVER)?;
        assert_eq!(retry["result"]["stopReason"], "end_turn", "{retry}");
        Ok(())
    }

    fn steer_params(
        session: &str,
        blocks: Vec<Value>,
        idle: Option<&str>,
        expected_turn: Option<&str>,
        client_message_id: Option<&str>,
    ) -> Value {
        let mut meta = serde_json::Map::new();
        if let Some(idle) = idle {
            meta.insert("steering".into(), json!({"idleBehavior": idle}));
        }
        let mut hya = serde_json::Map::new();
        if let Some(turn) = expected_turn {
            hya.insert("expectedTurnId".into(), json!(turn));
        }
        if let Some(client) = client_message_id {
            hya.insert("clientMessageId".into(), json!(client));
        }
        if !hya.is_empty() {
            meta.insert("hya".into(), Value::Object(hya));
        }
        let mut params = json!({"sessionId": session, "prompt": blocks});
        if !meta.is_empty() {
            params["_meta"] = Value::Object(meta);
        }
        params
    }

    fn steer_text_params(
        session: &str,
        text: &str,
        idle: Option<&str>,
        expected_turn: Option<&str>,
        client_message_id: Option<&str>,
    ) -> Value {
        steer_params(
            session,
            text_blocks(text),
            idle,
            expected_turn,
            client_message_id,
        )
    }

    fn steer_outcome(response: &Value) -> &str {
        response["result"]["outcome"].as_str().unwrap_or("")
    }

    fn steer_field(response: &Value, camel: &str, snake: &str) -> Option<String> {
        let result = &response["result"];
        for key in [camel, snake] {
            if let Some(value) = result
                .get(key)
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
            {
                return Some(value.to_owned());
            }
            if let Some(value) = result["_meta"]["hya"]
                .get(key)
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
            {
                return Some(value.to_owned());
            }
        }
        None
    }

    fn steer_reason(response: &Value) -> Option<String> {
        let result = &response["result"];
        result["reason"]
            .as_str()
            .or_else(|| result["_meta"]["hya"]["reason"].as_str())
            .or_else(|| result["_meta"]["reason"].as_str())
            .filter(|reason| !reason.is_empty())
            .map(str::to_owned)
    }

    fn assert_injected(response: &Value, expected_turn: &str) -> ConvResult<String> {
        assert!(
            response.get("error").is_none(),
            "expected injected result, got error: {response}"
        );
        assert_eq!(
            steer_outcome(response),
            "injected",
            "expected injected outcome: {response}"
        );
        let turn = steer_field(response, "turnId", "turn_id")
            .ok_or_else(|| box_err(format!("injected receipt has no turnId: {response}")))?;
        assert_eq!(turn, expected_turn, "receipt turn mismatch: {response}");
        steer_field(response, "messageId", "message_id")
            .ok_or_else(|| box_err(format!("injected receipt has no messageId: {response}")))
    }

    fn response_count(frames: &[Value], id: u64) -> usize {
        frames
            .iter()
            .filter(|frame| frame.get("method").is_none() && frame["id"] == id)
            .count()
    }

    fn agent_text(frames: &[Value], session: &str) -> String {
        frames
            .iter()
            .filter_map(|frame| {
                if frame["method"] != "session/update" || frame["params"]["sessionId"] != session {
                    return None;
                }
                let update = &frame["params"]["update"];
                (update["sessionUpdate"] == "agent_message_chunk")
                    .then(|| update["content"]["text"].as_str())
                    .flatten()
            })
            .collect::<String>()
    }

    fn is_agent_text(frame: &Value, session: &str, needle: &str) -> bool {
        frame["method"] == "session/update"
            && frame["params"]["sessionId"] == session
            && frame["params"]["update"]["sessionUpdate"] == "agent_message_chunk"
            && frame["params"]["update"]["content"]["text"]
                .as_str()
                .is_some_and(|text| text.contains(needle))
    }

    fn ensure_no_cancel(conv: &Conversation) {
        assert!(
            !conv
                .sent
                .iter()
                .any(|message| message["method"] == "session/cancel"),
            "test must not send session/cancel for a steer"
        );
    }

    fn gate_command(prefix: &str, payload: &str) -> String {
        format!(
            "echo started >> {prefix}.starts; while [ ! -f {prefix}.release ]; do sleep 0.02; done; echo done > {prefix}.done; printf '{payload}\\n'"
        )
    }

    fn notification_count(request: &ModelRequest) -> usize {
        request
            .runtime_texts()
            .iter()
            .filter(|text| text.contains("artifact://"))
            .count()
    }

    fn has_runtime_notice(request: &ModelRequest) -> bool {
        request.runtime_texts().iter().any(|text| {
            text.contains("[Execution updates]")
                || (text.contains("[BACKGROUND JOB") && text.contains("FINISHED"))
                || text.contains("artifact://")
        })
    }

    fn usage(response: &Value, key: &str) -> Option<u64> {
        response["result"]["usage"][key].as_u64()
    }

    fn run_bash_gate_artifact(
        name: &str,
        prompt_text: &'static str,
        steer_text: &'static str,
        payload: &'static str,
        prefix: &str,
    ) -> ConvResult<()> {
        let command = gate_command(prefix, payload);
        let cmd = command.clone();
        let model = ModelServer::start(move |request, responder| {
            if request.is_title() {
                responder.text("Steer test", None);
                return;
            }
            let cmd = cmd.clone();
            if let Some(result) = request.tool_result("call_read") {
                if result.contains(payload) {
                    responder.text("FINAL-ARTIFACT-OK", Some((40, 6)));
                } else {
                    responder.text("FINAL-ARTIFACT-BAD", Some((40, 6)));
                }
            } else if let Some(uri) = request.artifact_uri() {
                responder.tool_call("call_read", "read", &json!({"path": uri}), Some((31, 5)));
            } else if request.has_user_text(steer_text) {
                responder.text("ACK STEER", Some((30, 4)));
            } else if request.has_user_text(prompt_text)
                && request.tool_results("call_gate").is_empty()
            {
                responder.tool_call(
                    "call_gate",
                    "bash",
                    &json!({"command": cmd, "background": false}),
                    Some((20, 5)),
                );
            } else {
                responder.text("UNEXPECTED-MODEL-REQUEST", None);
            }
        })?;
        let log = model.log.clone();
        let mut env = Env::start(name, model, None)?;
        let session = env.session(json!([]))?;
        let prompt_id = env.conv.request(
            "session/prompt",
            json!({
                "sessionId": session,
                "prompt": text_blocks(prompt_text)
            }),
        )?;
        wait_file(
            &env.work.join(format!("{prefix}.starts")),
            Duration::from_secs(30),
        )?;
        let turn = wait_user_message_id(&env.url, &session, Duration::from_secs(20))?;
        assert_eq!(
            read_text_or_empty(&env.work.join(format!("{prefix}.starts")))
                .lines()
                .count(),
            1
        );
        assert!(!env.work.join(format!("{prefix}.cancelled")).exists());

        let steer_id = env.conv.request(
            "_session/steering",
            steer_text_params(
                &session,
                steer_text,
                Some("promptRequired"),
                Some(&turn),
                Some("C2"),
            ),
        )?;
        let steer_response = env.conv.wait_response(steer_id, Duration::from_secs(20))?;
        let message_id = assert_injected(&steer_response, &turn)?;

        let second = log.wait_scenario(
            "model request with U2 and the running receipt while the gate is closed",
            Duration::from_secs(30),
            |request| request.has_user_text(steer_text) && request.has_running_receipt("call_gate"),
        )?;
        assert_eq!(
            second.tool_results("call_gate").len(),
            1,
            "exactly one running receipt: {}",
            second.raw
        );
        let messages = second.messages();
        let u1_pos = messages
            .iter()
            .position(|message| {
                message["role"] == "user" && message_text(message).contains(prompt_text)
            })
            .ok_or_else(|| box_err("second request lost U1"))?;
        let call_pos = messages
            .iter()
            .position(|message| {
                message["role"] == "assistant"
                    && message["tool_calls"]
                        .as_array()
                        .is_some_and(|calls| calls.iter().any(|call| call["id"] == "call_gate"))
            })
            .ok_or_else(|| box_err("second request lost A1 tool call"))?;
        let result_pos = messages
            .iter()
            .position(|message| message["role"] == "tool" && message["tool_call_id"] == "call_gate")
            .ok_or_else(|| box_err("second request lost the running receipt"))?;
        let u2_pos = messages
            .iter()
            .position(|message| {
                message["role"] == "user" && message_text(message).contains(steer_text)
            })
            .ok_or_else(|| box_err("second request lost U2"))?;
        assert!(
            u1_pos < call_pos && call_pos < result_pos && result_pos < u2_pos,
            "U1 -> A1 -> running receipt -> U2 order violated: {messages:?}"
        );
        assert!(
            second.running_execution_id("call_gate").is_some(),
            "running receipt must name its executionId: {}",
            second.raw
        );
        assert!(
            !env.work.join(format!("{prefix}.release")).exists(),
            "the second model request must arrive before the gate is released"
        );
        assert_eq!(
            read_text_or_empty(&env.work.join(format!("{prefix}.starts")))
                .lines()
                .count(),
            1
        );
        assert!(!env.work.join(format!("{prefix}.cancelled")).exists());
        let _ = env.conv.drain_for(Duration::from_millis(100));
        assert!(
            !env.conv.responses.contains_key(&prompt_id),
            "original prompt ended while the detached execution was still running"
        );

        std::fs::write(env.work.join(format!("{prefix}.release")), "open")?;
        let prompt_response = env.conv.wait_response(prompt_id, Duration::from_secs(40))?;
        assert_eq!(
            prompt_response["result"]["stopReason"], "end_turn",
            "{prompt_response}"
        );
        let _ = env.conv.drain_for(Duration::from_millis(300));
        let frames = env.conv.frames.clone();
        assert_eq!(
            response_count(&frames, prompt_id),
            1,
            "the original prompt must produce exactly one terminal response"
        );
        let text = agent_text(&frames, &session);
        assert!(text.contains("ACK STEER"), "{text}");
        assert!(text.contains("FINAL-ARTIFACT-OK"), "{text}");
        assert!(!text.contains("FINAL-ARTIFACT-BAD"), "{text}");
        assert_eq!(
            read_text_or_empty(&env.work.join(format!("{prefix}.done"))).trim(),
            "done"
        );
        assert_eq!(
            read_text_or_empty(&env.work.join(format!("{prefix}.starts")))
                .lines()
                .count(),
            1
        );
        assert!(!env.work.join(format!("{prefix}.cancelled")).exists());
        ensure_no_cancel(&env.conv);
        let requests = log.scenario_requests();
        let last = requests
            .last()
            .ok_or_else(|| box_err("no final model request"))?;
        assert_eq!(
            notification_count(last),
            1,
            "exactly one completion notification in {}",
            last.raw
        );
        assert_eq!(
            last.tool_results("call_gate").len(),
            1,
            "the original call keeps one protocol result (running receipt): {}",
            last.raw
        );
        let _ = message_id;
        Ok(())
    }

    #[test]
    fn acp_steer_injects_while_bash_gate_is_closed_and_delivers_artifact()
    -> crate::common::TestResult {
        run_bash_gate_artifact(
            "hya-acp-steer-e2e",
            "PROMPT-U1 run gated work",
            "STEER-TEXT change course",
            "ARTIFACT-PAYLOAD-7f3a",
            "gate",
        )
    }

    #[test]
    fn acp_steer_can_stop_a_detached_call_without_stopping_the_prompt() -> crate::common::TestResult
    {
        let model = ModelServer::start(|req, reply| {
            if req.is_title() {
                reply.text("Steer test", None);
            } else if req.tool_result("call_stop").is_some() {
                reply.text("CANCEL-REPORTED", None);
            } else if let Some(id) = req.running_execution_id("call_hold") {
                reply.tool_call("call_stop", "job", &json!({"op":"stop", "ids":[id]}), None);
            } else {
                reply.tool_call(
                    "call_hold",
                    "bash",
                    &json!({"command":gate_command("hold", "late"),"timeout":60}),
                    None,
                );
            }
        })?;
        let log = model.log.clone();
        let mut env = Env::start("hya-steer-job-stop", model, None)?;
        let session = env.session(json!([]))?;
        let prompt = env.conv.request(
            "session/prompt",
            json!({"sessionId":session, "prompt": text_blocks("start held command")}),
        )?;
        wait_file(&env.work.join("hold.starts"), Duration::from_secs(20))?;
        let steer = env.conv.request(
            "_session/steering",
            steer_text_params(
                &session,
                "stop only the held command",
                Some("promptRequired"),
                None,
                Some("stop-one"),
            ),
        )?;
        assert_eq!(
            steer_outcome(&env.conv.wait_response(steer, Duration::from_secs(10))?),
            "injected"
        );
        let result = env.conv.wait_response(prompt, Duration::from_secs(15))?;
        assert_eq!(result["result"]["stopReason"], "end_turn");
        let requests = log.scenario_requests();
        let last = requests
            .last()
            .ok_or_else(|| box_err("no cancellation report"))?;
        assert!(
            last.runtime_texts()
                .iter()
                .any(|text| text.contains("cancelled") && text.contains("artifact://")),
            "{}",
            last.raw
        );
        assert_eq!(last.tool_results("call_hold").len(), 1);
        assert_eq!(last.tool_results("call_stop").len(), 1);
        assert!(!env.work.join("hold.done").exists());
        ensure_no_cancel(&env.conv);
        Ok(())
    }

    #[test]
    fn acp_steer_t02_reports_outcomes_errors_and_attachments() -> crate::common::TestResult {
        let command = gate_command("t02", "T02-TOOL-RESULT");
        let model = ModelServer::start(move |request, responder| {
            if request.is_title() {
                responder.text("T02", None);
                return;
            }
            if request.artifact_uri().is_some() {
                responder.text("T02-DONE", Some((9, 4)));
            } else if request.has_user_text("IDLE-NEW") {
                responder.text("IDLE-OK", Some((5, 3)));
            } else if request.has_user_text("ATTACH-STEER") {
                responder.text("ATTACH-ACK", Some((7, 3)));
            } else if request.has_user_text("T02-GATE")
                && request.tool_results("call_t02").is_empty()
            {
                responder.tool_call(
                    "call_t02",
                    "bash",
                    &json!({"command": command.clone(), "background": false}),
                    Some((8, 4)),
                );
            } else if request.has_user_text("T02-GATE") {
                responder.text("T02-DONE", Some((9, 4)));
            } else {
                responder.text("T02-OK", None);
            }
        })?;
        let log = model.log.clone();
        let mut env = Env::start("hya-acp-steer-t02", model, None)?;

        // Idle + promptRequired: no turn, no model request, nothing consumed.
        let idle = env.session(json!([]))?;
        let before = log.scenario_requests().len();
        let id = env.conv.request(
            "_session/steering",
            steer_text_params(
                &idle,
                "IDLE-NOOP",
                Some("promptRequired"),
                None,
                Some("idle-1"),
            ),
        )?;
        let response = env.conv.wait_response(id, Duration::from_secs(20))?;
        assert_eq!(steer_outcome(&response), "promptRequired", "{response}");
        assert_eq!(
            steer_reason(&response).as_deref(),
            Some("noRunningTurn"),
            "{response}"
        );
        let _ = env.conv.drain_for(Duration::from_millis(200));
        assert_eq!(
            log.scenario_requests().len(),
            before,
            "idle promptRequired must not call the model"
        );
        assert!(
            !session_events(&env.url, &idle)?
                .iter()
                .any(|event| event["messageStarted"]["role"] == "ROLE_USER"),
            "idle promptRequired must not record a user message"
        );

        // Unknown idleBehavior is invalid params.
        let id = env.conv.request(
            "_session/steering",
            steer_text_params(&idle, "BOGUS-IDLE", Some("bogus"), None, None),
        )?;
        let response = env.conv.wait_response(id, Duration::from_secs(20))?;
        assert_eq!(response["error"]["code"], -32602, "{response}");
        let _ = env.conv.drain_for(Duration::from_millis(100));
        assert_eq!(log.scenario_requests().len(), before);

        // Idle without idleBehavior starts exactly one ordinary turn.
        let started = env.session(json!([]))?;
        let id = env.conv.request(
            "_session/steering",
            steer_text_params(&started, "IDLE-NEW", None, None, None),
        )?;
        let response = env.conv.wait_response(id, Duration::from_secs(20))?;
        assert_eq!(steer_outcome(&response), "startedNewTurn", "{response}");
        let request = log.wait_scenario(
            "startedNewTurn model request",
            Duration::from_secs(20),
            |request| request.has_user_text("IDLE-NEW"),
        )?;
        assert!(request.messages().iter().any(|message| {
            message["role"] == "user" && message_text(message).contains("IDLE-NEW")
        }));
        let _ = env.conv.wait_frame(
            "startedNewTurn agent output",
            Duration::from_secs(20),
            |frame| is_agent_text(frame, &started, "IDLE-OK"),
        )?;

        // Idle with a stale explicit target fails without creating a turn.
        let stale = env.session(json!([]))?;
        let before = log.scenario_requests().len();
        let id = env.conv.request(
            "_session/steering",
            steer_text_params(
                &stale,
                "STALE-TARGET-TEXT",
                None,
                Some(&hya_domain::domain::MessageId::new().to_string()),
                Some("stale-1"),
            ),
        )?;
        let response = env.conv.wait_response(id, Duration::from_secs(20))?;
        assert_eq!(steer_outcome(&response), "failed", "{response}");
        let reason = steer_reason(&response)
            .ok_or_else(|| box_err(format!("failed outcome needs a reason: {response}")))?;
        assert!(
            !reason.is_empty() && reason != "noRunningTurn",
            "{response}"
        );
        let _ = env.conv.drain_for(Duration::from_millis(200));
        assert_eq!(log.scenario_requests().len(), before);

        // Active busy session.
        let active = env.session(json!([]))?;
        let prompt_id = env.conv.request(
            "session/prompt",
            json!({
                "sessionId": active,
                "prompt": text_blocks("T02-GATE run gated work")
            }),
        )?;
        wait_file(&env.work.join("t02.starts"), Duration::from_secs(30))?;
        let turn = wait_user_message_id(&env.url, &active, Duration::from_secs(20))?;

        // Ordinary concurrent prompts keep the existing busy rejection.
        let busy_id = env.conv.request(
            "session/prompt",
            json!({
                "sessionId": active,
                "prompt": text_blocks("BUSY-SECOND")
            }),
        )?;
        let busy = env.conv.wait_response(busy_id, Duration::from_secs(20))?;
        assert_eq!(busy["error"]["code"], -32010, "{busy}");

        // Stale target while busy: failed, distinguishable reason, nothing consumed.
        let id = env.conv.request(
            "_session/steering",
            steer_text_params(
                &active,
                "STALE-ACTIVE-TEXT",
                Some("promptRequired"),
                Some(&hya_domain::domain::MessageId::new().to_string()),
                Some("stale-active"),
            ),
        )?;
        let response = env.conv.wait_response(id, Duration::from_secs(20))?;
        assert_eq!(steer_outcome(&response), "failed", "{response}");
        let reason = steer_reason(&response)
            .ok_or_else(|| box_err(format!("failed outcome needs a reason: {response}")))?;
        assert!(
            !reason.is_empty() && reason != "noRunningTurn",
            "{response}"
        );

        // Invalid attachment data is protocol invalid params, consumed nothing.
        let blocks = vec![
            json!({"type": "text", "text": "BAD-IMAGE-STEER"}),
            json!({"type": "image", "data": "not-base64!!!", "mimeType": "image/png"}),
        ];
        let id = env.conv.request(
            "_session/steering",
            steer_params(
                &active,
                blocks,
                Some("promptRequired"),
                Some(&turn),
                Some("bad-image"),
            ),
        )?;
        let response = env.conv.wait_response(id, Duration::from_secs(20))?;
        assert_eq!(response["error"]["code"], -32602, "{response}");

        // Valid attachment joins the active turn.
        const PNG_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAABAAAAAQCAIAAACQkWg2AAAAF0lEQVR4nGP4z8BAEiJN9aiGUQ1DSgMAkPn/Afnh+ngAAAAASUVORK5CYII=";
        let blocks = vec![
            json!({"type": "text", "text": "ATTACH-STEER"}),
            json!({
                "type": "image",
                "data": PNG_B64,
                "mimeType": "image/png",
                "uri": "file:///steer.png"
            }),
        ];
        let id = env.conv.request(
            "_session/steering",
            steer_params(
                &active,
                blocks,
                Some("promptRequired"),
                Some(&turn),
                Some("C-attach"),
            ),
        )?;
        let response = env.conv.wait_response(id, Duration::from_secs(20))?;
        let message_id = assert_injected(&response, &turn)?;
        let steer_request = log.wait_scenario(
            "steer request with attachment and running receipt",
            Duration::from_secs(30),
            |request| {
                request.has_user_text("ATTACH-STEER") && request.has_running_receipt("call_t02")
            },
        )?;
        assert_eq!(steer_request.tool_results("call_t02").len(), 1);
        assert!(
            !steer_request.raw.contains("STALE-ACTIVE-TEXT"),
            "{}",
            steer_request.raw
        );
        assert!(
            !steer_request.raw.contains("BAD-IMAGE-STEER"),
            "{}",
            steer_request.raw
        );
        let _ = env
            .conv
            .wait_frame("attachment steer ack", Duration::from_secs(20), |frame| {
                is_agent_text(frame, &active, "ATTACH-ACK")
            })?;
        let _ = env.conv.drain_for(Duration::from_millis(100));
        assert!(!env.conv.responses.contains_key(&prompt_id));

        std::fs::write(env.work.join("t02.release"), "open")?;
        let prompt_response = env.conv.wait_response(prompt_id, Duration::from_secs(40))?;
        assert_eq!(
            prompt_response["result"]["stopReason"], "end_turn",
            "{prompt_response}"
        );
        let _ = env.conv.drain_for(Duration::from_millis(300));
        let frames = env.conv.frames.clone();
        assert_eq!(response_count(&frames, prompt_id), 1);
        let text = agent_text(&frames, &active);
        assert!(text.contains("ATTACH-ACK"), "{text}");
        assert!(text.contains("T02-DONE"), "{text}");
        assert_eq!(
            read_text_or_empty(&env.work.join("t02.starts"))
                .lines()
                .count(),
            1
        );
        assert!(!env.work.join("t02.cancelled").exists());
        ensure_no_cancel(&env.conv);
        let messages = session_messages(&env.url, &active)?;
        let wire = serde_json::to_string(&messages)?;
        assert!(
            wire.contains("steer.png"),
            "accepted attachment not persisted: {wire}"
        );
        assert!(
            wire.contains("image/png"),
            "attachment MIME missing: {wire}"
        );
        let _ = message_id;
        Ok(())
    }

    #[test]
    fn acp_steer_t05_preempts_sampling_before_first_token() -> crate::common::TestResult {
        let gate = Gate::new();
        let held = gate.clone();
        let model = ModelServer::start(move |request, responder| {
            if request.is_title() {
                responder.text("Steer test", None);
                return;
            }
            if request.has_user_text("STEER-TEXT") {
                responder.text("FINAL-FROM-STEER", Some((11, 7)));
            } else if request.has_user_text("PROMPT-PRETOKEN") {
                let _ = held.wait(Duration::from_secs(30));
                responder.text("STALE-OLD-NEVER-SEEN", Some((99, 99)));
            } else {
                responder.text("ok", None);
            }
        })?;
        let log = model.log.clone();
        let mut env = Env::start("hya-acp-steer-t05-pre", model, None)?;
        let session = env.session(json!([]))?;
        let prompt_id = env.conv.request(
            "session/prompt",
            json!({
                "sessionId": session,
                "prompt": text_blocks("PROMPT-PRETOKEN")
            }),
        )?;
        let first =
            log.wait_scenario("first model request", Duration::from_secs(30), |request| {
                request.has_user_text("PROMPT-PRETOKEN")
            })?;
        assert!(!first.has_user_text("STEER-TEXT"));
        let turn = wait_user_message_id(&env.url, &session, Duration::from_secs(20))?;
        let steer_id = env.conv.request(
            "_session/steering",
            steer_text_params(
                &session,
                "STEER-TEXT",
                Some("promptRequired"),
                Some(&turn),
                Some("C2"),
            ),
        )?;
        let response = env.conv.wait_response(steer_id, Duration::from_secs(20))?;
        let _ = assert_injected(&response, &turn)?;
        let second = log.wait_scenario(
            "steer request while the first response is still blocked",
            Duration::from_secs(30),
            |request| request.has_user_text("STEER-TEXT"),
        )?;
        assert!(
            !gate.is_open(),
            "the old sampling request must not have completed naturally"
        );
        assert!(second.tool_results("call_gate").is_empty());
        let prompt_response = env.conv.wait_response(prompt_id, Duration::from_secs(30))?;
        assert_eq!(
            prompt_response["result"]["stopReason"], "end_turn",
            "{prompt_response}"
        );
        assert_eq!(
            usage(&prompt_response, "totalTokens"),
            Some(18),
            "{prompt_response}"
        );
        assert_eq!(
            usage(&prompt_response, "inputTokens"),
            Some(11),
            "{prompt_response}"
        );
        assert_eq!(
            usage(&prompt_response, "outputTokens"),
            Some(7),
            "{prompt_response}"
        );
        let text = agent_text(&env.conv.frames, &session);
        assert!(text.contains("FINAL-FROM-STEER"), "{text}");
        assert!(!text.contains("STALE-OLD-NEVER-SEEN"), "{text}");
        gate.open();
        let _ = env.conv.drain_for(Duration::from_millis(500));
        assert_eq!(response_count(&env.conv.frames, prompt_id), 1);
        assert!(!agent_text(&env.conv.frames, &session).contains("STALE-OLD-NEVER-SEEN"));
        ensure_no_cancel(&env.conv);
        assert_eq!(
            log.scenario_requests().len(),
            2,
            "no retry or third model request"
        );
        Ok(())
    }

    #[test]
    fn acp_steer_t05_preempts_midstream_thinking_and_text() -> crate::common::TestResult {
        let gate = Gate::new();
        let held = gate.clone();
        let model = ModelServer::start(move |request, responder| {
            if request.is_title() {
                responder.text("Steer test", None);
                return;
            }
            if request.has_user_text("STEER-TEXT") {
                responder.text("FINAL-MIDSTEER", Some((13, 5)));
            } else if request.has_user_text("PROMPT-MIDSTREAM") {
                let _ = responder.delta(
                    json!({"role": "assistant", "reasoning": "THINK-OLD-MARK"}),
                    None,
                    None,
                );
                let _ = responder.delta(json!({"content": "HALF-OLD-MARK"}), None, None);
                let _ = held.wait(Duration::from_secs(30));
                let _ = responder.delta(json!({"content": "STALE-FINAL-MARK"}), None, None);
                let _ = responder.delta(json!({}), Some("stop"), Some((77, 77)));
                let _ = responder.end();
            } else {
                responder.text("ok", None);
            }
        })?;
        let log = model.log.clone();
        let mut env = Env::start("hya-acp-steer-t05-mid", model, None)?;
        let session = env.session(json!([]))?;
        let prompt_id = env.conv.request(
            "session/prompt",
            json!({
                "sessionId": session,
                "prompt": text_blocks("PROMPT-MIDSTREAM")
            }),
        )?;
        let _ = env.conv.wait_frame(
            "streamed old partial text",
            Duration::from_secs(20),
            |frame| is_agent_text(frame, &session, "HALF-OLD-MARK"),
        )?;
        let turn = wait_user_message_id(&env.url, &session, Duration::from_secs(20))?;
        let steer_id = env.conv.request(
            "_session/steering",
            steer_text_params(
                &session,
                "STEER-TEXT",
                Some("promptRequired"),
                Some(&turn),
                Some("C2"),
            ),
        )?;
        let response = env.conv.wait_response(steer_id, Duration::from_secs(20))?;
        let _ = assert_injected(&response, &turn)?;
        let _ = log.wait_scenario(
            "steer request while the old stream is blocked mid-text",
            Duration::from_secs(30),
            |request| request.has_user_text("STEER-TEXT"),
        )?;
        assert!(!gate.is_open());
        let prompt_response = env.conv.wait_response(prompt_id, Duration::from_secs(30))?;
        assert_eq!(
            prompt_response["result"]["stopReason"], "end_turn",
            "{prompt_response}"
        );
        assert_eq!(
            usage(&prompt_response, "totalTokens"),
            Some(18),
            "{prompt_response}"
        );
        let text = agent_text(&env.conv.frames, &session);
        assert!(text.contains("FINAL-MIDSTEER"), "{text}");
        assert!(!text.contains("STALE-FINAL-MARK"), "{text}");
        gate.open();
        let _ = env.conv.drain_for(Duration::from_millis(500));
        assert_eq!(response_count(&env.conv.frames, prompt_id), 1);
        assert!(!agent_text(&env.conv.frames, &session).contains("STALE-FINAL-MARK"));
        ensure_no_cancel(&env.conv);
        assert_eq!(log.scenario_requests().len(), 2);
        Ok(())
    }

    #[test]
    fn acp_steer_t05_discards_half_tool_arguments_without_cancelled_turn()
    -> crate::common::TestResult {
        let gate = Gate::new();
        let held = gate.clone();
        let partial = Gate::new();
        let partial_written = partial.clone();
        let model = ModelServer::start(move |request, responder| {
            if request.is_title() {
                responder.text("Steer test", None);
                return;
            }
            if request.has_user_text("STEER-TEXT") {
                responder.text("FINAL-HALF-STEER", Some((9, 4)));
            } else if request.has_user_text("PROMPT-HALF") {
                let _ = responder.delta(
                    json!({"role": "assistant", "reasoning": "THINK-HALF-MARK"}),
                    None,
                    None,
                );
                let _ = responder.delta(
                    json!({
                        "tool_calls": [{
                            "index": 0,
                            "id": "call_half",
                            "type": "function",
                            "function": {
                                "name": "bash",
                                "arguments": "{\"command\":\"echo HALFARGS7391 > half.executed"
                            }
                        }]
                    }),
                    None,
                    None,
                );
                partial_written.open();
                let _ = held.wait(Duration::from_secs(30));
                let _ = responder.delta(
                    json!({"tool_calls": [{"index": 0, "function": {"arguments": "\"}"}}]}),
                    None,
                    None,
                );
                let _ = responder.delta(json!({}), Some("tool_calls"), Some((55, 11)));
                let _ = responder.end();
            } else {
                responder.text("ok", None);
            }
        })?;
        let log = model.log.clone();
        let mut env = Env::start("hya-acp-steer-t05-half", model, None)?;
        let session = env.session(json!([]))?;
        let prompt_id = env.conv.request(
            "session/prompt",
            json!({
                "sessionId": session,
                "prompt": text_blocks("PROMPT-HALF")
            }),
        )?;
        assert!(
            partial.wait(Duration::from_secs(20)),
            "mock model did not write the half tool arguments"
        );
        let _ = env.conv.drain_for(Duration::from_millis(150));
        let turn = wait_user_message_id(&env.url, &session, Duration::from_secs(20))?;
        let steer_id = env.conv.request(
            "_session/steering",
            steer_text_params(
                &session,
                "STEER-TEXT",
                Some("promptRequired"),
                Some(&turn),
                Some("C2"),
            ),
        )?;
        let response = env.conv.wait_response(steer_id, Duration::from_secs(20))?;
        let _ = assert_injected(&response, &turn)?;
        let second = log.wait_scenario(
            "steer request while half tool arguments are blocked",
            Duration::from_secs(30),
            |request| request.has_user_text("STEER-TEXT"),
        )?;
        assert!(!gate.is_open());
        assert!(
            !second.raw.contains("HALFARGS7391"),
            "incomplete tool call leaked into the resampled request: {}",
            second.raw
        );
        assert!(second.tool_results("call_half").is_empty());
        let prompt_response = env.conv.wait_response(prompt_id, Duration::from_secs(30))?;
        assert_eq!(
            prompt_response["result"]["stopReason"], "end_turn",
            "{prompt_response}"
        );
        assert_eq!(
            usage(&prompt_response, "totalTokens"),
            Some(13),
            "{prompt_response}"
        );
        let text = agent_text(&env.conv.frames, &session);
        assert!(text.contains("FINAL-HALF-STEER"), "{text}");
        gate.open();
        let _ = env.conv.drain_for(Duration::from_millis(500));
        assert!(
            !env.work.join("half.executed").exists(),
            "a preempted half tool call must never execute"
        );
        assert_eq!(response_count(&env.conv.frames, prompt_id), 1);
        ensure_no_cancel(&env.conv);
        assert_eq!(log.scenario_requests().len(), 2);
        Ok(())
    }

    #[test]
    fn acp_steer_t07_detaches_delayed_mcp_and_delivers_artifact() -> crate::common::TestResult {
        let model = ModelServer::start(move |request, responder| {
            if request.is_title() {
                responder.text("Steer test", None);
                return;
            }
            if let Some(result) = request.tool_result("call_read") {
                if result.contains("MCP-GATED-RESULT-9b2c") {
                    responder.text("FINAL-MCP-OK", Some((40, 6)));
                } else {
                    responder.text("FINAL-MCP-BAD", Some((40, 6)));
                }
            } else if let Some(uri) = request.artifact_uri() {
                responder.tool_call("call_read", "read", &json!({"path": uri}), Some((31, 5)));
            } else if request.has_user_text("STEER-MCP") {
                responder.text("ACK-MCP", Some((6, 3)));
            } else if request.has_user_text("PROMPT-MCP")
                && request.tool_results("call_mcp").is_empty()
            {
                responder.tool_call("call_mcp", "mcp__gate__gated", &json!({}), Some((12, 4)));
            } else {
                responder.text("UNEXPECTED-MCP", None);
            }
        })?;
        let log = model.log.clone();
        let mut env = Env::start("hya-acp-steer-t07-mcp", model, None)?;
        let mcp = McpFixture::start(&env.work)?;
        let session = env.session(json!([{
            "type": "http",
            "name": "gate",
            "url": mcp.url(),
            "headers": []
        }]))?;
        let prompt_id = env.conv.request(
            "session/prompt",
            json!({
                "sessionId": session,
                "prompt": text_blocks("PROMPT-MCP call gated tool")
            }),
        )?;
        wait_file(&env.work.join("mcp.starts"), Duration::from_secs(30))?;
        let turn = wait_user_message_id(&env.url, &session, Duration::from_secs(20))?;
        assert_eq!(
            read_text_or_empty(&env.work.join("mcp.starts"))
                .lines()
                .count(),
            1
        );
        let steer_id = env.conv.request(
            "_session/steering",
            steer_text_params(
                &session,
                "STEER-MCP change focus",
                Some("promptRequired"),
                Some(&turn),
                Some("C2"),
            ),
        )?;
        let response = env.conv.wait_response(steer_id, Duration::from_secs(20))?;
        let _ = assert_injected(&response, &turn)?;
        let second = log.wait_scenario(
            "model request with U2 while the MCP call is blocked",
            Duration::from_secs(30),
            |request| request.has_user_text("STEER-MCP") && request.has_running_receipt("call_mcp"),
        )?;
        assert_eq!(second.tool_results("call_mcp").len(), 1);
        assert!(!env.work.join("mcp.release").exists());
        assert_eq!(
            read_text_or_empty(&env.work.join("mcp.starts"))
                .lines()
                .count(),
            1
        );
        std::fs::write(env.work.join("mcp.release"), "open")?;
        let prompt_response = env.conv.wait_response(prompt_id, Duration::from_secs(40))?;
        assert_eq!(
            prompt_response["result"]["stopReason"], "end_turn",
            "{prompt_response}"
        );
        let _ = env.conv.drain_for(Duration::from_millis(300));
        let text = agent_text(&env.conv.frames, &session);
        assert!(text.contains("ACK-MCP"), "{text}");
        assert!(text.contains("FINAL-MCP-OK"), "{text}");
        assert_eq!(response_count(&env.conv.frames, prompt_id), 1);
        assert_eq!(
            read_text_or_empty(&env.work.join("mcp.starts"))
                .lines()
                .count(),
            1
        );
        ensure_no_cancel(&env.conv);
        let requests = log.scenario_requests();
        let last = requests
            .last()
            .ok_or_else(|| box_err("no final MCP model request"))?;
        assert_eq!(notification_count(last), 1, "{}", last.raw);
        assert_eq!(last.tool_results("call_mcp").len(), 1);
        Ok(())
    }

    #[test]
    fn acp_steer_t07_detaches_code_mode_nested_calls_and_keeps_locals() -> crate::common::TestResult
    {
        let script = r#"
const local = "LOCAL-VALUE-7731";
const [a, b] = await Promise.all([
  tools.bash({command: "echo started >> cm.starts; while [ ! -f cm.release ]; do sleep 0.02; done; echo CMCHILD-DONE >> cm.done"}),
  tools.read({path: "seed.txt"})
]);
await tools.write({path: "cm.marker", content: local + ":" + local});
return { local, localAgain: local, a, b };
"#;
        let script = script.to_owned();
        let model = ModelServer::start(move |request, responder| {
            if request.is_title() {
                responder.text("Steer test", None);
                return;
            }
            let script = script.clone();
            if let Some(result) = request.tool_result("call_read") {
                if result.contains("LOCAL-VALUE-7731") {
                    responder.text("FINAL-CODEMODE-OK", Some((40, 6)));
                } else {
                    responder.text("FINAL-CODEMODE-BAD", Some((40, 6)));
                }
            } else if let Some(uri) = request.artifact_uri() {
                responder.tool_call("call_read", "read", &json!({"path": uri}), Some((31, 5)));
            } else if request.has_user_text("STEER-CM") {
                responder.text("ACK-CM", Some((7, 3)));
            } else if request.has_user_text("PROMPT-CM")
                && request.tool_results("call_cm").is_empty()
            {
                responder.tool_call(
                    "call_cm",
                    "repl-mode__run",
                    &json!({"script": script}),
                    Some((15, 5)),
                );
            } else {
                responder.text("UNEXPECTED-CM", None);
            }
        })?;
        let log = model.log.clone();
        let mut env = Env::start(
            "hya-acp-steer-t07-code",
            model,
            Some("[tools.code]\nmode = \"with_tools\"\n"),
        )?;
        std::fs::write(env.work.join("seed.txt"), "SEED-READ-OK")?;
        let session = env.session(json!([]))?;
        let prompt_id = env.conv.request(
            "session/prompt",
            json!({
                "sessionId": session,
                "prompt": text_blocks("PROMPT-CM run nested calls")
            }),
        )?;
        wait_file(&env.work.join("cm.starts"), Duration::from_secs(30))?;
        let turn = wait_user_message_id(&env.url, &session, Duration::from_secs(20))?;
        assert_eq!(
            read_text_or_empty(&env.work.join("cm.starts"))
                .lines()
                .count(),
            1
        );
        let steer_id = env.conv.request(
            "_session/steering",
            steer_text_params(
                &session,
                "STEER-CM change focus",
                Some("promptRequired"),
                Some(&turn),
                Some("C2"),
            ),
        )?;
        let response = env.conv.wait_response(steer_id, Duration::from_secs(20))?;
        let _ = assert_injected(&response, &turn)?;
        let second = log.wait_scenario(
            "model request with U2 while nested Code Mode calls are blocked",
            Duration::from_secs(30),
            |request| request.has_user_text("STEER-CM") && request.has_running_receipt("call_cm"),
        )?;
        assert_eq!(second.tool_results("call_cm").len(), 1);
        assert!(!env.work.join("cm.release").exists());
        std::fs::write(env.work.join("cm.release"), "open")?;
        let prompt_response = env.conv.wait_response(prompt_id, Duration::from_secs(40))?;
        assert_eq!(
            prompt_response["result"]["stopReason"], "end_turn",
            "{prompt_response}"
        );
        let _ = env.conv.drain_for(Duration::from_millis(300));
        let text = agent_text(&env.conv.frames, &session);
        assert!(text.contains("ACK-CM"), "{text}");
        assert!(text.contains("FINAL-CODEMODE-OK"), "{text}");
        assert_eq!(response_count(&env.conv.frames, prompt_id), 1);
        assert_eq!(
            read_text_or_empty(&env.work.join("cm.marker")),
            "LOCAL-VALUE-7731:LOCAL-VALUE-7731",
            "script locals must survive detachment"
        );
        assert_eq!(
            read_text_or_empty(&env.work.join("cm.starts"))
                .lines()
                .count(),
            1
        );
        assert!(read_text_or_empty(&env.work.join("cm.done")).contains("CMCHILD-DONE"));
        ensure_no_cancel(&env.conv);
        let requests = log.scenario_requests();
        let last = requests
            .last()
            .ok_or_else(|| box_err("no final Code Mode model request"))?;
        assert_eq!(
            notification_count(last),
            1,
            "only the top-level Code Mode execution notifies: {}",
            last.raw
        );
        assert_eq!(last.tool_results("call_cm").len(), 1);
        Ok(())
    }

    #[test]
    fn acp_steer_unknown_tool_does_not_create_a_ghost_execution() -> crate::common::TestResult {
        let gate = Gate::new();
        let held = gate.clone();
        let model = ModelServer::start(move |request, responder| {
            if request.is_title() {
                responder.text("Steer test", None);
                return;
            }
            if request.has_user_text("STEER-UNKNOWN") {
                let result = request.tool_result("call_unknown").unwrap_or_default();
                if result.contains("unknown") || result.contains("not found") {
                    responder.text("FINAL-UNKNOWN-STEER", Some((10, 4)));
                } else {
                    responder.text("FINAL-UNKNOWN-BAD", Some((10, 4)));
                }
            } else if request.has_user_text("PROMPT-UNKNOWN")
                && request.tool_results("call_unknown").is_empty()
            {
                responder.tool_call(
                    "call_unknown",
                    "no_such_bundle__tool",
                    &json!({}),
                    Some((8, 3)),
                );
            } else if request.has_user_text("PROMPT-UNKNOWN") {
                let _ = held.wait(Duration::from_secs(30));
                responder.text("STALE-UNKNOWN", Some((9, 2)));
            } else {
                responder.text("ok", None);
            }
        })?;
        let log = model.log.clone();
        let mut env = Env::start("hya-acp-steer-unknown", model, None)?;
        let session = env.session(json!([]))?;
        let prompt_id = env.conv.request(
            "session/prompt",
            json!({
                "sessionId": session,
                "prompt": text_blocks("PROMPT-UNKNOWN call unknown tool")
            }),
        )?;
        let _ = log.wait_scenario(
            "model request carrying the unknown-tool error",
            Duration::from_secs(30),
            |request| !request.tool_results("call_unknown").is_empty(),
        )?;
        let turn = wait_user_message_id(&env.url, &session, Duration::from_secs(20))?;
        let steer_id = env.conv.request(
            "_session/steering",
            steer_text_params(
                &session,
                "STEER-UNKNOWN",
                Some("promptRequired"),
                Some(&turn),
                Some("C2"),
            ),
        )?;
        let response = env.conv.wait_response(steer_id, Duration::from_secs(20))?;
        let _ = assert_injected(&response, &turn)?;
        let third = log.wait_scenario(
            "resampled request with U2 and the unknown-tool error",
            Duration::from_secs(30),
            |request| {
                request.has_user_text("STEER-UNKNOWN")
                    && !request.tool_results("call_unknown").is_empty()
            },
        )?;
        assert!(!gate.is_open());
        assert_eq!(third.tool_results("call_unknown").len(), 1);
        assert!(
            third.artifact_uri().is_none(),
            "unknown tool must not produce an artifact"
        );
        let prompt_response = env.conv.wait_response(prompt_id, Duration::from_secs(30))?;
        assert_eq!(
            prompt_response["result"]["stopReason"], "end_turn",
            "{prompt_response}"
        );
        let text = agent_text(&env.conv.frames, &session);
        assert!(text.contains("FINAL-UNKNOWN-STEER"), "{text}");
        assert!(!text.contains("STALE-UNKNOWN"), "{text}");
        gate.open();
        let _ = env.conv.drain_for(Duration::from_millis(400));
        assert_eq!(response_count(&env.conv.frames, prompt_id), 1);
        ensure_no_cancel(&env.conv);
        let requests = log.scenario_requests();
        assert_eq!(
            requests.len(),
            3,
            "no ghost execution or extra wake-up request"
        );
        assert!(
            requests
                .iter()
                .all(|request| request.artifact_uri().is_none())
        );
        Ok(())
    }

    #[test]
    fn acp_steer_t13_accepts_corrections_during_background_settlement_then_stops()
    -> crate::common::TestResult {
        let command = gate_command("bg", "BG-RESULT-5512");
        let model = ModelServer::start(move |request, responder| {
            if request.is_title() {
                responder.text("Steer test", None);
                return;
            }
            if request.has_user_text("CORRECTION-TWO") {
                responder.text("ACK-TWO", Some((14, 4)));
            } else if request.has_user_text("CORRECTION-ONE") {
                responder.text("ACK-ONE", Some((13, 4)));
            } else if request.has_user_text("PROMPT-BG")
                && request.tool_results("call_bg").is_empty()
            {
                responder.tool_call(
                    "call_bg",
                    "bash",
                    &json!({"command": command.clone(), "background": true}),
                    Some((20, 5)),
                );
            } else if request.has_user_text("PROMPT-BG") {
                responder.text("Started background job.", Some((21, 4)));
            } else {
                responder.text("UNEXPECTED-BG", None);
            }
        })?;
        let log = model.log.clone();
        let mut env = Env::start("hya-acp-steer-t13-stop", model, None)?;
        let session = env.session(json!([]))?;
        let prompt_id = env.conv.request(
            "session/prompt",
            json!({
                "sessionId": session,
                "prompt": text_blocks("PROMPT-BG start the gated job")
            }),
        )?;
        wait_file(&env.work.join("bg.starts"), Duration::from_secs(30))?;
        let turn = wait_user_message_id(&env.url, &session, Duration::from_secs(20))?;
        let _ = env.conv.wait_frame(
            "background job started reply",
            Duration::from_secs(20),
            |frame| is_agent_text(frame, &session, "Started background job."),
        )?;
        assert!(!env.conv.responses.contains_key(&prompt_id));
        assert!(!env.work.join("bg.release").exists());

        let first_id = env.conv.request(
            "_session/steering",
            steer_text_params(
                &session,
                "CORRECTION-ONE first correction",
                Some("promptRequired"),
                Some(&turn),
                Some("C2"),
            ),
        )?;
        let first = env.conv.wait_response(first_id, Duration::from_secs(20))?;
        let first_message = assert_injected(&first, &turn)?;
        let _ = log.wait_scenario(
            "model request for first settlement correction",
            Duration::from_secs(30),
            |request| request.has_user_text("CORRECTION-ONE"),
        )?;
        let _ = env
            .conv
            .wait_frame("first correction ack", Duration::from_secs(20), |frame| {
                is_agent_text(frame, &session, "ACK-ONE")
            })?;
        let _ = env.conv.drain_for(Duration::from_millis(100));
        assert!(
            !env.conv.responses.contains_key(&prompt_id),
            "background settlement must keep the original prompt open"
        );

        let second_id = env.conv.request(
            "_session/steering",
            steer_text_params(
                &session,
                "CORRECTION-TWO second correction",
                Some("promptRequired"),
                Some(&turn),
                Some("C3"),
            ),
        )?;
        let second = env.conv.wait_response(second_id, Duration::from_secs(20))?;
        let second_message = assert_injected(&second, &turn)?;
        assert_ne!(
            first_message, second_message,
            "each correction has its own message id"
        );
        let latest = log.wait_scenario(
            "model request for second settlement correction",
            Duration::from_secs(30),
            |request| request.has_user_text("CORRECTION-TWO"),
        )?;
        let users = latest.user_texts();
        let p1 = users
            .iter()
            .position(|text| text.contains("CORRECTION-ONE"))
            .ok_or_else(|| box_err("first correction missing from history"))?;
        let p2 = users
            .iter()
            .position(|text| text.contains("CORRECTION-TWO"))
            .ok_or_else(|| box_err("second correction missing from history"))?;
        assert!(p1 < p2, "corrections must keep FIFO order: {users:?}");
        let _ = env
            .conv
            .wait_frame("second correction ack", Duration::from_secs(20), |frame| {
                is_agent_text(frame, &session, "ACK-TWO")
            })?;
        let _ = env.conv.drain_for(Duration::from_millis(100));
        assert!(!env.conv.responses.contains_key(&prompt_id));

        let requests_before_stop = log.scenario_requests().len();
        env.conv
            .notify("session/cancel", json!({"sessionId": session}))?;
        let prompt_response = env.conv.wait_response(prompt_id, Duration::from_secs(15))?;
        assert_eq!(
            prompt_response["result"]["stopReason"], "cancelled",
            "{prompt_response}"
        );
        let _ = env.conv.drain_for(Duration::from_millis(300));
        assert_eq!(response_count(&env.conv.frames, prompt_id), 1);
        // If the explicit background job survived Stop, releasing its gate
        // would finish it and wake another model request. It must not.
        std::fs::write(env.work.join("bg.release"), "open")?;
        let _ = env.conv.drain_for(Duration::from_millis(600));
        assert!(
            !env.work.join("bg.done").exists(),
            "cancelled background job must be stopped"
        );
        assert_eq!(
            log.scenario_requests().len(),
            requests_before_stop,
            "stopped background job must not wake the model"
        );
        assert_eq!(response_count(&env.conv.frames, prompt_id), 1);
        Ok(())
    }

    #[test]
    fn acp_steer_t13_settlement_corrections_naturally_end_once() -> crate::common::TestResult {
        let command = gate_command("bg", "BG-RESULT-5512");
        let model = ModelServer::start(move |request, responder| {
            if request.is_title() {
                responder.text("Steer test", None);
                return;
            }
            if has_runtime_notice(request) {
                responder.text("NATURAL-FINAL", Some((30, 6)));
            } else if request.has_user_text("CORRECTION-TWO") {
                responder.text("ACK-TWO", Some((14, 4)));
            } else if request.has_user_text("CORRECTION-ONE") {
                responder.text("ACK-ONE", Some((13, 4)));
            } else if request.has_user_text("PROMPT-BG")
                && request.tool_results("call_bg").is_empty()
            {
                responder.tool_call(
                    "call_bg",
                    "bash",
                    &json!({"command": command.clone(), "background": true}),
                    Some((20, 5)),
                );
            } else if request.has_user_text("PROMPT-BG") {
                responder.text("Started background job.", Some((21, 4)));
            } else {
                responder.text("UNEXPECTED-BG", None);
            }
        })?;
        let log = model.log.clone();
        let mut env = Env::start("hya-acp-steer-t13-natural", model, None)?;
        let session = env.session(json!([]))?;
        let prompt_id = env.conv.request(
            "session/prompt",
            json!({
                "sessionId": session,
                "prompt": text_blocks("PROMPT-BG start the gated job")
            }),
        )?;
        wait_file(&env.work.join("bg.starts"), Duration::from_secs(30))?;
        let turn = wait_user_message_id(&env.url, &session, Duration::from_secs(20))?;
        let _ = env.conv.wait_frame(
            "background job started reply",
            Duration::from_secs(20),
            |frame| is_agent_text(frame, &session, "Started background job."),
        )?;

        for (text, client, ack) in [
            ("CORRECTION-ONE first correction", "C2", "ACK-ONE"),
            ("CORRECTION-TWO second correction", "C3", "ACK-TWO"),
        ] {
            let id = env.conv.request(
                "_session/steering",
                steer_text_params(
                    &session,
                    text,
                    Some("promptRequired"),
                    Some(&turn),
                    Some(client),
                ),
            )?;
            let response = env.conv.wait_response(id, Duration::from_secs(20))?;
            let _ = assert_injected(&response, &turn)?;
            let _ = log.wait_scenario(
                &format!("model request for {client}"),
                Duration::from_secs(30),
                |request| request.has_user_text(text),
            )?;
            let _ = env.conv.wait_frame(
                &format!("agent ack for {client}"),
                Duration::from_secs(20),
                |frame| is_agent_text(frame, &session, ack),
            )?;
            let _ = env.conv.drain_for(Duration::from_millis(80));
            assert!(!env.conv.responses.contains_key(&prompt_id));
        }

        std::fs::write(env.work.join("bg.release"), "open")?;
        let final_request = log.wait_scenario(
            "wake-up request after background completion",
            Duration::from_secs(30),
            has_runtime_notice,
        )?;
        let users = final_request.user_texts();
        let p1 = users
            .iter()
            .position(|text| text.contains("CORRECTION-ONE"))
            .ok_or_else(|| box_err("first correction missing from final history"))?;
        let p2 = users
            .iter()
            .position(|text| text.contains("CORRECTION-TWO"))
            .ok_or_else(|| box_err("second correction missing from final history"))?;
        assert!(
            p1 < p2,
            "final history must keep correction order: {users:?}"
        );
        let prompt_response = env.conv.wait_response(prompt_id, Duration::from_secs(40))?;
        assert_eq!(
            prompt_response["result"]["stopReason"], "end_turn",
            "{prompt_response}"
        );
        let _ = env.conv.drain_for(Duration::from_millis(300));
        assert_eq!(response_count(&env.conv.frames, prompt_id), 1);
        let text = agent_text(&env.conv.frames, &session);
        assert!(text.contains("Started background job."), "{text}");
        assert!(text.contains("ACK-ONE"), "{text}");
        assert!(text.contains("ACK-TWO"), "{text}");
        assert!(text.contains("NATURAL-FINAL"), "{text}");
        assert!(env.work.join("bg.done").exists());
        assert_eq!(
            read_text_or_empty(&env.work.join("bg.starts"))
                .lines()
                .count(),
            1
        );
        ensure_no_cancel(&env.conv);
        let _ = session_messages(&env.url, &session)?;
        Ok(())
    }

    #[test]
    fn settlement_steer_after_a_refusal_does_not_resume_the_turn() -> crate::common::TestResult {
        let command = gate_command("bg", "BG-RESULT-5512");
        let model = ModelServer::start(move |request, responder| {
            if request.is_title() {
                responder.text("Steer test", None);
                return;
            }
            if has_runtime_notice(request) {
                responder.text("NATURAL-FINAL", None);
            } else if request.has_user_text("CORRECTION-ONE") {
                responder.text("ACK-ONE", None);
            } else if request.has_user_text("PROMPT-BG")
                && request.tool_results("call_bg").is_empty()
            {
                responder.tool_call(
                    "call_bg",
                    "bash",
                    &json!({"command": command.clone(), "background": true}),
                    None,
                );
            } else if request.has_user_text("PROMPT-BG") {
                let refusal = json!({"role": "assistant", "refusal": "I can't help with that."});
                let _ = responder.delta(refusal, None, None);
                let _ = responder.delta(json!({}), Some("content_filter"), None);
                let _ = responder.end();
            } else {
                responder.text("UNEXPECTED-BG", None);
            }
        })?;
        let log = model.log.clone();
        let mut env = Env::start("hya-acp-steer-refused-settlement", model, None)?;
        let session = env.session(json!([]))?;
        let prompt_id = env.conv.request(
            "session/prompt",
            json!({
                "sessionId": session,
                "prompt": text_blocks("PROMPT-BG start the gated job")
            }),
        )?;
        wait_file(&env.work.join("bg.starts"), Duration::from_secs(30))?;
        let turn = wait_user_message_id(&env.url, &session, Duration::from_secs(20))?;
        let _ = log.wait_scenario("refused request", Duration::from_secs(30), |request| {
            !request.tool_results("call_bg").is_empty()
        })?;
        // The refusal ends the run; background work keeps the prompt settling.
        let _ = env.conv.drain_for(Duration::from_millis(800));
        assert!(!env.conv.responses.contains_key(&prompt_id));
        let id = env.conv.request(
            "_session/steering",
            steer_text_params(
                &session,
                "CORRECTION-ONE fix",
                Some("promptRequired"),
                Some(&turn),
                Some("C2"),
            ),
        )?;
        let response = env.conv.wait_response(id, Duration::from_secs(20))?;
        assert_ne!(steer_outcome(&response), "injected", "{response}");
        std::fs::write(env.work.join("bg.release"), "open")?;
        let _ = env.conv.wait_response(prompt_id, Duration::from_secs(40))?;
        assert!(
            !log.requests()
                .iter()
                .any(|request| request.has_user_text("CORRECTION-ONE")),
            "a refused turn must not resume with the steer"
        );
        ensure_no_cancel(&env.conv);
        Ok(())
    }

    /// A refusal closes the settlement queue, but a retried key still answers
    /// its original receipt and delivers nothing again.
    #[test]
    fn keyed_steer_retry_after_a_refused_resume_replays_its_receipt() -> crate::common::TestResult {
        let command = gate_command("bg", "BG-RESULT-5512");
        let model = ModelServer::start(move |request, responder| {
            if request.is_title() {
                responder.text("Steer test", None);
            } else if has_runtime_notice(request) {
                responder.text("NATURAL-FINAL", None);
            } else if request.has_user_text("CORRECTION-ONE") {
                let refusal = json!({"role": "assistant", "refusal": "I can't help with that."});
                let _ = responder.delta(refusal, None, None);
                let _ = responder.delta(json!({}), Some("content_filter"), None);
                let _ = responder.end();
            } else if request.tool_results("call_bg").is_empty() {
                responder.tool_call(
                    "call_bg",
                    "bash",
                    &json!({"command": command.clone(), "background": true}),
                    None,
                );
            } else {
                responder.text("Started background job.", None);
            }
        })?;
        let log = model.log.clone();
        let mut env = Env::start("hya-acp-steer-refused-retry", model, None)?;
        let session = env.session(json!([]))?;
        let prompt_id = env.conv.request(
            "session/prompt",
            json!({"sessionId": session, "prompt": text_blocks("PROMPT-BG start the gated job")}),
        )?;
        wait_file(&env.work.join("bg.starts"), Duration::from_secs(30))?;
        let turn = wait_user_message_id(&env.url, &session, Duration::from_secs(20))?;
        let _ = env.conv.wait_frame(
            "background job started reply",
            Duration::from_secs(20),
            |frame| is_agent_text(frame, &session, "Started background job."),
        )?;
        let params = steer_text_params(&session, "CORRECTION-ONE fix", None, None, Some("C2"));
        let id = env.conv.request("_session/steering", params.clone())?;
        let first = env.conv.wait_response(id, Duration::from_secs(20))?;
        let message = assert_injected(&first, &turn)?;
        let _ = log.wait_scenario("refused resume", Duration::from_secs(30), |request| {
            request.has_user_text("CORRECTION-ONE")
        })?;
        let _ = env.conv.drain_for(Duration::from_millis(800));
        assert!(!env.conv.responses.contains_key(&prompt_id));
        let id = env.conv.request("_session/steering", params.clone())?;
        let settling = env.conv.wait_response(id, Duration::from_secs(20))?;
        assert_eq!(assert_injected(&settling, &turn)?, message, "{settling}");
        std::fs::write(env.work.join("bg.release"), "open")?;
        let _ = env.conv.wait_response(prompt_id, Duration::from_secs(40))?;
        let id = env.conv.request("_session/steering", params)?;
        let ended = env.conv.wait_response(id, Duration::from_secs(20))?;
        assert_eq!(assert_injected(&ended, &turn)?, message, "{ended}");
        let deliveries = log
            .requests()
            .iter()
            .filter(|request| request.has_user_text("CORRECTION-ONE"))
            .count();
        assert_eq!(deliveries, 1);
        ensure_no_cancel(&env.conv);
        Ok(())
    }

    #[test]
    fn settlement_steers_reach_the_model_in_accepted_order() -> crate::common::TestResult {
        let command = gate_command("bg", "BG-RESULT-5512");
        let (wake_gate, resume_gate) = (Gate::new(), Gate::new());
        let (wake_held, resume_held) = (wake_gate.clone(), resume_gate.clone());
        let model = ModelServer::start(move |request, responder| {
            if request.is_title() {
                responder.text("Steer test", None);
            } else if request.has_user_text("FIX-C") {
                responder.text("ACK-C", Some((14, 4)));
            } else if request.has_user_text("FIX-A") {
                let _ = resume_held.wait(Duration::from_secs(30));
                responder.text("ACK-A", Some((13, 4)));
            } else if has_runtime_notice(request) {
                let _ = wake_held.wait(Duration::from_secs(30));
                responder.text("WAKE-REPLY", Some((12, 4)));
            } else if request.tool_results("call_bg").is_empty() {
                responder.tool_call(
                    "call_bg",
                    "bash",
                    &json!({"command": command.clone(), "background": true}),
                    Some((20, 5)),
                );
            } else {
                responder.text("Started background job.", Some((21, 4)));
            }
        })?;
        let log = model.log.clone();
        let mut env = Env::start("hya-acp-steer-settlement-fifo", model, None)?;
        let session = env.session(json!([]))?;
        let prompt_id = env.conv.request(
            "session/prompt",
            json!({"sessionId": session, "prompt": text_blocks("PROMPT-BG start the gated job")}),
        )?;
        wait_file(&env.work.join("bg.starts"), Duration::from_secs(30))?;
        let turn = wait_user_message_id(&env.url, &session, Duration::from_secs(20))?;
        let _ = env.conv.wait_frame(
            "background job started reply",
            Duration::from_secs(20),
            |frame| is_agent_text(frame, &session, "Started background job."),
        )?;
        // A wake-up turn holds the session, so FIX-A and FIX-B queue for the
        // settlement loop in that order.
        std::fs::write(env.work.join("bg.release"), "open")?;
        let _ = log.wait_scenario("wake-up request", Duration::from_secs(30), |r| {
            has_runtime_notice(r) && !r.has_user_text("FIX-A")
        })?;
        let steer = |text: &'static str| {
            let (url, path) = (
                env.url.clone(),
                format!("/v2/sessions/{session}/turns/{turn}/steer"),
            );
            std::thread::spawn(move || {
                http_json(
                    &url,
                    "POST",
                    &path,
                    Some(&json!({"prompt": {"text": text}})),
                )
                .map_err(|e| e.to_string())
            })
        };
        let a = steer("FIX-A first correction");
        std::thread::sleep(Duration::from_millis(300));
        let b = steer("FIX-B second correction");
        std::thread::sleep(Duration::from_millis(300));
        wake_gate.open();
        // The resumed segment's request is held while a later correction arrives.
        let _ = log.wait_scenario("resumed request", Duration::from_secs(30), |r| {
            r.has_user_text("FIX-A")
        })?;
        let c = steer("FIX-C third correction");
        let with_c = log.wait_scenario("request with FIX-C", Duration::from_secs(30), |r| {
            r.has_user_text("FIX-C")
        })?;
        resume_gate.open();
        let users = with_c.user_texts();
        let order: Vec<_> = ["FIX-A", "FIX-B", "FIX-C"]
            .map(|needle| users.iter().position(|text| text.contains(needle)))
            .into();
        assert!(
            order.iter().all(Option::is_some) && order.is_sorted(),
            "corrections must reach the model in accepted order: {users:?}"
        );
        for handle in [a, b, c] {
            let (status, body) = handle
                .join()
                .map_err(|_| box_err("steer thread panicked"))??;
            assert_eq!(
                (status, &body["outcome"]),
                (200, &json!("injected")),
                "{body}"
            );
        }
        let prompt_response = env.conv.wait_response(prompt_id, Duration::from_secs(40))?;
        assert_eq!(
            prompt_response["result"]["stopReason"], "end_turn",
            "{prompt_response}"
        );
        Ok(())
    }

    /// What HTTP `SteerTurn` answers while the ACP follow prompt P settles,
    /// while a background-job wake-up turn W holds the session, and after P
    /// ends. X is an earlier prompt recorded under key `k1`, Z an id the
    /// session never had.
    const E2E_STEER_ROWS: &[(&str, &str, Option<&str>, &str)] = &[
        ("settling", "X", None, "turnMismatch"),
        ("settling", "Z", None, "turnMismatch"),
        ("settling", "X", Some("k1"), "replayed"),
        ("wake-up", "W", None, "notSteerable"),
        ("wake-up", "X", None, "turnMismatch"),
        ("wake-up", "Z", None, "turnMismatch"),
        ("wake-up", "X", Some("k1"), "replayed"),
        ("ended", "P", None, "noActiveTurn"),
        ("ended", "X", None, "noActiveTurn"),
        ("ended", "X", Some("k1"), "replayed"),
    ];

    #[test]
    fn a_steer_is_answered_by_the_running_turn_and_its_target() -> crate::common::TestResult {
        let command = gate_command("bg", "BG-RESULT-5512");
        let wake_gate = Gate::new();
        let wake_held = wake_gate.clone();
        let model = ModelServer::start(move |request, responder| {
            if request.is_title() {
                responder.text("Steer test", None);
            } else if has_runtime_notice(request) {
                let _ = wake_held.wait(Duration::from_secs(30));
                responder.text("WAKE-REPLY", None);
            } else if !request.has_user_text("PROMPT-BG") {
                responder.text("EARLIER-REPLY", None);
            } else if request.tool_results("call_bg").is_empty() {
                responder.tool_call(
                    "call_bg",
                    "bash",
                    &json!({"command": command.clone(), "background": true}),
                    None,
                );
            } else {
                responder.text("Started background job.", None);
            }
        })?;
        let log = model.log.clone();
        let mut env = Env::start("hya-acp-steer-answer-table", model, None)?;
        let session = env.session(json!([]))?;
        let base = format!("/v2/sessions/{session}/turns");
        let body = json!({"prompt": {"text": "EARLIER-X"}, "clientMessageId": "k1"});
        let (status, created) = http_json(&env.url, "POST", &base, Some(&body))?;
        assert_eq!(status, 200, "{created}");
        let x = created["turn"]["id"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let wait = format!("{base}/{x}/wait?timeoutMs=20000");
        let (status, done) = http_json(&env.url, "POST", &wait, None)?;
        assert_eq!(status, 200, "{done}");
        let users = || -> ConvResult<Vec<String>> {
            Ok(session_events(&env.url, &session)?
                .iter()
                .filter(|e| e["messageStarted"]["role"] == "ROLE_USER")
                .filter_map(|e| e["messageStarted"]["message"].as_str().map(str::to_owned))
                .collect())
        };
        let mut failed = Vec::new();
        let mut check = |state: &str, turn: &str| -> ConvResult<()> {
            for &(_, target, key, want) in E2E_STEER_ROWS.iter().filter(|r| r.0 == state) {
                let id = match target {
                    "X" => x.clone(),
                    "Z" => "msg_00000000000000000000000000000000".to_owned(),
                    _ => turn.to_owned(),
                };
                let text = if key.is_some() {
                    "EARLIER-X"
                } else {
                    "REDIRECT"
                };
                let mut body = json!({"prompt": {"text": text}});
                if let Some(key) = key {
                    body["clientMessageId"] = json!(key);
                }
                let path = format!("{base}/{id}/steer");
                let (status, reply) = http_json(&env.url, "POST", &path, Some(&body))?;
                let got = match reply["outcome"].as_str().unwrap_or_default() {
                    "injected" if reply["messageId"] == json!(x) => "replayed",
                    other => other,
                };
                if (status, got) != (200, want) {
                    failed.push(format!(
                        "{state} {target} {key:?}: {status} {reply}, want {want}"
                    ));
                }
            }
            Ok(())
        };
        let prompt_id = env.conv.request(
            "session/prompt",
            json!({"sessionId": session, "prompt": text_blocks("PROMPT-BG start the gated job")}),
        )?;
        wait_file(&env.work.join("bg.starts"), Duration::from_secs(30))?;
        let _ = env.conv.wait_frame(
            "background job started reply",
            Duration::from_secs(20),
            |frame| is_agent_text(frame, &session, "Started background job."),
        )?;
        // The prompt's own run has ended; background work keeps it settling.
        let _ = env.conv.drain_for(Duration::from_millis(800));
        let p = users()?.last().cloned().unwrap_or_default();
        check("settling", &p)?;
        std::fs::write(env.work.join("bg.release"), "open")?;
        let _ = log.wait_scenario(
            "wake-up request",
            Duration::from_secs(30),
            has_runtime_notice,
        )?;
        let w = users()?.last().cloned().unwrap_or_default();
        assert!(w != p && w != x, "the wake-up turn has its own prompt");
        check("wake-up", &w)?;
        wake_gate.open();
        let response = env.conv.wait_response(prompt_id, Duration::from_secs(40))?;
        assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");
        check("ended", &p)?;
        assert!(failed.is_empty(), "failing cells:\n{}", failed.join("\n"));
        ensure_no_cancel(&env.conv);
        Ok(())
    }

    fn recovery_session(background: bool) -> ConvResult<(Env, String, u64, String)> {
        let model = ModelServer::start(move |request, responder| {
            if request.is_title() {
                responder.text("Recovery", None);
            } else if request.has_user_text("RETRY") {
                responder.text("Continued", None);
            } else if request.has_user_text("SUCCESSOR") && request.tool_results("next").is_empty()
            {
                responder.tool_call(
                    "next",
                    "bash",
                    &json!({"command": gate_command("next", "NEXT")}),
                    None,
                );
            } else if request.tool_results("first").is_empty() {
                responder.tool_call(
                    "first",
                    "bash",
                    &json!({
                        "command": gate_command("first", "FIRST"), "background": background
                    }),
                    None,
                );
            } else {
                responder.text("Gate started", None);
            }
        })?;
        let mut env = Env::start("hya-acp-recovery", model, None)?;
        let session = env.session(json!([]))?;
        let prompt = env.conv.request(
            "session/prompt",
            json!({"sessionId": session, "prompt": text_blocks("FIRST")}),
        )?;
        wait_file(&env.work.join("first.starts"), Duration::from_secs(30))?;
        let turn = wait_user_message_id(&env.url, &session, Duration::from_secs(10))?;
        Ok((env, session, prompt, turn))
    }

    fn cancel_wait(env: &Env, session: &str, turn: &str) -> ConvResult<Conversation> {
        let mut other = Conversation::start(&env._scratch, &env._scratch.0.join("acp.sqlite"))?;
        let loaded = other.request(
            "session/load",
            json!({"sessionId": session, "cwd": env.work, "mcpServers": []}),
        )?;
        let response = other.wait_response(loaded, Duration::from_secs(20))?;
        assert!(response.get("result").is_some(), "{response}");
        // Replay exposes the ID, but loading a session alone grants no stop action.
        let command = format!("/hya-stop-turn {turn}");
        let early = other.acp.prompt(session, &command, None)?;
        assert_eq!(
            early.response["error"]["code"], -32602,
            "{}",
            early.response
        );
        let prompt = other.request(
            "session/prompt",
            json!({"sessionId": session, "prompt": text_blocks("WAITING")}),
        )?;
        other.drain_for(Duration::from_millis(500))?;
        assert!(!other.responses.contains_key(&prompt));
        let start = other.frames.len();
        other.notify("session/cancel", json!({"sessionId": session}))?;
        let response = other.wait_response(prompt, Duration::from_secs(5))?;
        assert_eq!(response["result"]["stopReason"], "cancelled", "{response}");
        let text = agent_text(&other.frames[start..], session);
        assert!(
            text.contains("not submitted")
                && text.contains("still running")
                && text.contains(&format!("/hya-stop-turn {turn}")),
            "{text}"
        );
        assert_eq!(response_count(&other.frames, prompt), 1);
        Ok(other)
    }

    #[test]
    fn acp_recovery_stops_only_the_offered_turn_after_process_loss() -> crate::common::TestResult {
        let (mut env, session, _, turn) = recovery_session(false)?;
        env.conv.acp.child.kill()?;
        env.conv.acp.child.wait()?;
        let mut other = cancel_wait(&env, &session, &turn)?;
        let command = format!("/hya-stop-turn {turn}");
        other.notify("session/cancel", json!({"sessionId": session}))?;
        for invalid in ["/hya-stop-turn", "/hya-stop-turn wrong"] {
            let reply = other.acp.prompt(&session, invalid, None)?;
            assert_eq!(
                reply.response["error"]["code"], -32602,
                "{}",
                reply.response
            );
        }
        let steer = other.request(
            "_session/steering",
            steer_text_params(&session, &command, None, None, None),
        )?;
        let response = other.wait_response(steer, Duration::from_secs(5))?;
        assert_eq!(steer_reason(&response).as_deref(), Some("notSteerable"));
        let (_, info) = http_json(&env.url, "GET", &format!("/v2/sessions/{session}"), None)?;
        assert_eq!(info["busy"], true, "{info}");
        let stopped = other.acp.prompt(&session, &command, None)?;
        assert_eq!(stopped.response["result"]["stopReason"], "end_turn");
        assert!(
            stopped.text.contains("Cancellation requested"),
            "{}",
            stopped.text
        );
        let retry = other.request(
            "session/prompt",
            json!({"sessionId": session, "prompt": text_blocks("RETRY")}),
        )?;
        let response = other.wait_response(retry, Duration::from_secs(10))?;
        assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");
        assert!(agent_text(&other.frames, &session).contains("Continued"));
        let events = session_events(&env.url, &session)?;
        assert_eq!(
            events
                .iter()
                .filter(|e| e["messageStarted"]["role"] == "ROLE_USER")
                .count(),
            2,
            "{events:?}"
        );
        assert!(
            events
                .iter()
                .any(|e| e["messageFinished"]["finish"] == "FINISH_REASON_CANCELLED"),
            "{events:?}"
        );
        Ok(())
    }

    #[test]
    fn acp_recovery_wait_cancel_spares_live_background_work_and_stale_stop_spares_successor()
    -> crate::common::TestResult {
        let (mut env, session, prompt, turn) = recovery_session(true)?;
        let timeout = Duration::from_secs(20);
        env.conv.wait_frame("background reply", timeout, |f| {
            is_agent_text(f, &session, "Gate started")
        })?;
        let mut other = cancel_wait(&env, &session, &turn)?;
        std::fs::write(env.work.join("first.release"), "open")?;
        let finished = env.conv.wait_response(prompt, timeout)?;
        assert_eq!(finished["result"]["stopReason"], "end_turn", "{finished}");
        assert!(env.work.join("first.done").exists());

        let next = env.conv.request(
            "session/prompt",
            json!({"sessionId": session, "prompt": text_blocks("SUCCESSOR")}),
        )?;
        wait_file(&env.work.join("next.starts"), timeout)?;
        let command = format!("/hya-stop-turn {turn}");
        let stale = other.acp.prompt(&session, &command, None)?;
        assert!(stale.text.contains("no longer current"), "{}", stale.text);
        let duplicate = other.acp.prompt(&session, &command, None)?;
        assert_eq!(duplicate.response["error"]["code"], -32602);
        std::fs::write(env.work.join("next.release"), "open")?;
        let finished = env.conv.wait_response(next, timeout)?;
        assert_eq!(finished["result"]["stopReason"], "end_turn", "{finished}");
        assert!(env.work.join("next.done").exists());
        Ok(())
    }

    fn cancel_wait_with(
        env: &Env,
        session: &str,
        turn: &str,
        open_method: &str,
        via_cancel_request: bool,
    ) -> ConvResult<Conversation> {
        let mut other = Conversation::start(&env._scratch, &env._scratch.0.join("acp.sqlite"))?;
        let opened = other.request(
            open_method,
            json!({"sessionId": session, "cwd": env.work, "mcpServers": []}),
        )?;
        let response = other.wait_response(opened, Duration::from_secs(20))?;
        assert!(response.get("result").is_some(), "{response}");
        let prompt = other.request(
            "session/prompt",
            json!({"sessionId": session, "prompt": text_blocks("WAITING")}),
        )?;
        other.drain_for(Duration::from_millis(500))?;
        assert!(!other.responses.contains_key(&prompt));
        let start = other.frames.len();
        if via_cancel_request {
            other.notify("$/cancel_request", json!({"requestId": prompt}))?;
        } else {
            other.notify("session/cancel", json!({"sessionId": session}))?;
        }
        let response = other.wait_response(prompt, Duration::from_secs(5))?;
        assert_eq!(response["result"]["stopReason"], "cancelled", "{response}");
        let text = agent_text(&other.frames[start..], session);
        assert!(
            text.contains("not submitted")
                && text.contains("still running")
                && text.contains(&format!("/hya-stop-turn {turn}")),
            "{text}"
        );
        assert_eq!(response_count(&other.frames, prompt), 1);
        Ok(other)
    }

    #[test]
    fn acp_recovery_cancel_request_offers_and_stops_running_turn() -> crate::common::TestResult {
        let (mut env, session, _, turn) = recovery_session(false)?;
        env.conv.acp.child.kill()?;
        env.conv.acp.child.wait()?;
        let mut other = cancel_wait_with(&env, &session, &turn, "session/load", true)?;
        let command = format!("/hya-stop-turn {turn}");
        let stopped = other.acp.prompt(&session, &command, None)?;
        assert_eq!(stopped.response["result"]["stopReason"], "end_turn");
        assert!(
            stopped.text.contains("Cancellation requested"),
            "{}",
            stopped.text
        );
        let retry = other.request(
            "session/prompt",
            json!({"sessionId": session, "prompt": text_blocks("RETRY")}),
        )?;
        let response = other.wait_response(retry, Duration::from_secs(10))?;
        assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");
        assert!(agent_text(&other.frames, &session).contains("Continued"));
        Ok(())
    }

    #[test]
    fn acp_recovery_resumed_busy_session_stops_running_turn() -> crate::common::TestResult {
        let (mut env, session, _, turn) = recovery_session(false)?;
        env.conv.acp.child.kill()?;
        env.conv.acp.child.wait()?;
        let mut other = cancel_wait_with(&env, &session, &turn, "session/resume", false)?;
        let command = format!("/hya-stop-turn {turn}");
        let stopped = other.acp.prompt(&session, &command, None)?;
        assert_eq!(stopped.response["result"]["stopReason"], "end_turn");
        assert!(
            stopped.text.contains("Cancellation requested"),
            "{}",
            stopped.text
        );
        let retry = other.request(
            "session/prompt",
            json!({"sessionId": session, "prompt": text_blocks("RETRY")}),
        )?;
        let response = other.wait_response(retry, Duration::from_secs(10))?;
        assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");
        assert!(agent_text(&other.frames, &session).contains("Continued"));
        Ok(())
    }

    #[test]
    fn acp_recovery_stop_preserves_target_across_transient_failure_until_daemon_replies()
    -> crate::common::TestResult {
        let (mut env, session, _, turn) = recovery_session(false)?;
        env.conv.acp.child.kill()?;
        env.conv.acp.child.wait()?;
        let mut other = cancel_wait_with(&env, &session, &turn, "session/resume", true)?;
        let command = format!("/hya-stop-turn {turn}");

        // Kill the daemon so s.rebind(false, false) fails transiently.
        let _ = env._server.child.kill();
        let _ = env._server.child.wait();
        let failed = other.acp.prompt(&session, &command, None)?;
        assert!(
            failed.response.get("error").is_some(),
            "expected error while daemon is down: {}",
            failed.response
        );
        assert_ne!(
            failed.response["error"]["code"], -32602,
            "transient failure must not reject with invalid params: {}",
            failed.response
        );

        // Restart the daemon on the same DB; retrying /hya-stop-turn must still have
        // s.stop_target intact, succeed against the rebound daemon, and then clear it.
        let mut cmd = env._scratch.hya_with_runtime();
        cmd.args(["server", "run", "--bind", "127.0.0.1:0", "--db"])
            .arg(env._scratch.0.join("acp.sqlite"));
        env._server = ForegroundServer::start(
            cmd,
            "hya server listening on ",
            Some(&env._scratch.0.join("acp.sqlite.server.json")),
        )?;
        let retried = other.acp.prompt(&session, &command, None)?;
        assert_eq!(
            retried.response["result"]["stopReason"], "end_turn",
            "{}",
            retried.response
        );
        let duplicate = other.acp.prompt(&session, &command, None)?;
        assert_eq!(
            duplicate.response["error"]["code"], -32602,
            "duplicate stop after successful daemon reply must fail with -32602: {}",
            duplicate.response
        );
        Ok(())
    }

    #[test]
    fn acp_steer_new_turn_reattaches_editor_mcp_after_daemon_restart() -> crate::common::TestResult
    {
        let model = ModelServer::start(|request, responder| {
            if request.is_title() {
                responder.text("Steer test", None);
            } else {
                responder.text("OK", None);
            }
        })?;
        let log = model.log.clone();
        let mut env = Env::start("hya-acp-steer-mcp-restart", model, None)?;
        let mcp = McpFixture::start(&env.work)?;
        let session = env.session(json!([{
            "type": "http",
            "name": "gate",
            "url": mcp.url(),
            "headers": []
        }]))?;
        // The editor MCP lease ends with the daemon that served it.
        let _ = env._server.child.kill();
        let _ = env._server.child.wait();
        let mut cmd = env._scratch.hya_with_runtime();
        cmd.args(["server", "run", "--bind", "127.0.0.1:0", "--db"])
            .arg(env._scratch.0.join("acp.sqlite"));
        env._server = ForegroundServer::start(
            cmd,
            "hya server listening on ",
            Some(&env._scratch.0.join("acp.sqlite.server.json")),
        )?;
        std::thread::sleep(Duration::from_secs(2));
        let id = env.conv.request(
            "_session/steering",
            steer_text_params(&session, "AFTER-RESTART", None, None, None),
        )?;
        let response = env.conv.wait_response(id, Duration::from_secs(30))?;
        assert_eq!(steer_outcome(&response), "startedNewTurn", "{response}");
        let request = log.wait_scenario(
            "model request of the steer-started turn",
            Duration::from_secs(30),
            |request| request.has_user_text("AFTER-RESTART"),
        )?;
        assert!(
            request.raw.contains("mcp__gate__"),
            "the steer-started turn lacks the editor MCP tools"
        );
        Ok(())
    }

    #[test]
    fn acp_steer_retry_with_the_same_key_never_delivers_twice() -> crate::common::TestResult {
        let command = gate_command("dup", "DUP-DONE");
        let model = ModelServer::start(move |request, responder| {
            if request.is_title() {
                responder.text("Steer test", None);
            } else if request.tool_results("call_gate").is_empty() {
                responder.tool_call(
                    "call_gate",
                    "bash",
                    &json!({"command": command.clone(), "background": false}),
                    None,
                );
            } else {
                responder.text("DUP-FINAL", None);
            }
        })?;
        let mut env = Env::start("hya-acp-steer-retry-key", model, None)?;
        let session = env.session(json!([]))?;
        let steer = |env: &mut Env| -> ConvResult<Value> {
            let id = env.conv.request(
                "_session/steering",
                steer_text_params(&session, "DUP-X", None, None, Some("C2")),
            )?;
            env.conv.wait_response(id, Duration::from_secs(30))
        };
        let first = steer(&mut env)?;
        assert_eq!(steer_outcome(&first), "startedNewTurn", "{first}");
        wait_file(&env.work.join("dup.starts"), Duration::from_secs(30))?;
        let during = steer(&mut env)?;
        assert_eq!(steer_outcome(&during), "startedNewTurn", "{during}");
        std::fs::write(env.work.join("dup.release"), "open")?;
        env.conv
            .wait_frame("final reply", Duration::from_secs(30), |frame| {
                is_agent_text(frame, &session, "DUP-FINAL")
            })?;
        env.conv.drain_for(Duration::from_millis(500))?;
        let after = steer(&mut env)?;
        assert_eq!(steer_outcome(&after), "startedNewTurn", "{after}");
        let users = session_events(&env.url, &session)?
            .iter()
            .filter(|event| event["messageStarted"]["role"] == "ROLE_USER")
            .count();
        assert_eq!(users, 1, "a retried key must not deliver its input again");
        Ok(())
    }

    #[test]
    fn acp_steer_started_new_turn_delivers_permission_prompt() -> crate::common::TestResult {
        let model = ModelServer::start(move |request, responder| {
            if request.is_title() {
                responder.text("Steer perm", None);
            } else if request.tool_results("call_perm").is_empty() {
                responder.tool_call(
                    "call_perm",
                    "bash",
                    &json!({"command": "echo STEER-PERM-RAN > perm.ran"}),
                    None,
                );
            } else {
                responder.text("STEER-PERM-DONE", None);
            }
        })?;
        let rig = Rig::new("hya-acp-steer-perm", model, "default")?;
        let _server = rig.serve()?;
        let (mut conv, session) = rig.open()?;
        let id = conv.request(
            "_session/steering",
            steer_text_params(&session, "run the gated command", None, None, None),
        )?;
        let response = conv.wait_response(id, Duration::from_secs(20))?;
        assert_eq!(steer_outcome(&response), "startedNewTurn", "{response}");
        // `Conversation::process` auto-approves `session/request_permission` frames;
        // waiting for the final assistant text proves the permission prompt arrived,
        // resolved, and the turn completed with full output instead of deadlocking.
        let _ = conv.wait_frame(
            "final reply after permission",
            Duration::from_secs(20),
            |frame| is_agent_text(frame, &session, "STEER-PERM-DONE"),
        )?;
        assert!(
            conv.frames
                .iter()
                .any(|frame| frame["method"] == "session/request_permission"),
            "steering-started turn must deliver session/request_permission to the editor"
        );
        wait_file(&rig.work.join("perm.ran"), Duration::from_secs(10))?;
        Ok(())
    }

    fn get_session_json(url: &str, session: &str) -> ConvResult<Value> {
        let (status, value) = http_json(url, "GET", &format!("/v2/sessions/{session}"), None)?;
        if status != 200 {
            return Err(box_err(format!("GET session failed ({status}): {value}")));
        }
        Ok(value)
    }

    fn mcp_tool_model() -> ConvResult<ModelServer> {
        ModelServer::start(|request, responder| {
            if request.is_title() {
                responder.text("MCP lease test", None);
            } else {
                let messages = request.messages();
                let prompt_tag = messages
                    .iter()
                    .rev()
                    .find(|m| m["role"] == "user")
                    .and_then(|m| m["content"].as_str())
                    .unwrap_or("mcp");
                let call_id = format!("call_mcp_{prompt_tag}");
                if request.tool_results(&call_id).is_empty() {
                    responder.tool_call(&call_id, "mcp__gate__gated", &json!({}), None);
                } else {
                    responder.text("MCP-TOOL-OK", None);
                }
            }
        })
    }

    fn assert_live_mcp_prompt(
        env: &mut Env,
        log: &crate::acp_cli::steer_fixture::ModelLog,
        session: &str,
        tag: &str,
    ) -> ConvResult<()> {
        let prompt_id = env.conv.request(
            "session/prompt",
            json!({"sessionId": session, "prompt": text_blocks(tag)}),
        )?;
        let resp = env.conv.wait_response(prompt_id, Duration::from_secs(30))?;
        assert_eq!(resp["result"]["stopReason"], "end_turn", "{tag}: {resp}");
        let req = log.wait_scenario(
            &format!("model request for {tag}"),
            Duration::from_secs(10),
            |r| r.has_user_text(tag),
        )?;
        assert!(
            req.raw.contains("mcp__gate__gated"),
            "{tag}: live MCP tool missing from model request"
        );
        Ok(())
    }

    #[test]
    fn acp_failed_load_and_resume_keep_live_mcp_tools() -> crate::common::TestResult {
        let model = mcp_tool_model()?;
        let log = model.log.clone();
        let mut env = Env::start("hya-acp-failed-load-mcp", model, None)?;
        std::fs::write(env.work.join("mcp.release"), "open")?;
        let mcp = McpFixture::start(&env.work)?;
        let peer = json!({
            "type": "http",
            "name": "gate",
            "url": mcp.url(),
            "headers": []
        });
        let session = env.session(json!([peer.clone()]))?;
        let cwd = env.work.to_str().ok_or("utf-8 workdir")?.to_owned();
        let missing_root = env._scratch.0.join("does-not-exist");

        for (i, (method, servers)) in [
            ("session/load", json!([peer.clone()])),
            ("session/resume", json!([peer.clone()])),
            ("session/load", json!([])),
            ("session/resume", json!([])),
        ]
        .into_iter()
        .enumerate()
        {
            let id = env.conv.request(
                method,
                json!({
                    "sessionId": session,
                    "cwd": cwd,
                    "additionalDirectories": [missing_root],
                    "mcpServers": servers,
                }),
            )?;
            let resp = env.conv.wait_response(id, Duration::from_secs(30))?;
            assert_eq!(
                resp["error"]["code"], -32602,
                "{method} #{i} should fail on invalid additionalDirectories: {resp}"
            );
            assert_live_mcp_prompt(&mut env, &log, &session, &format!("CHECK-MCP-{i}"))?;
        }
        Ok(())
    }

    #[test]
    fn acp_failed_mcp_prevalidation_leaves_session_state_and_tools_intact()
    -> crate::common::TestResult {
        let model = mcp_tool_model()?;
        let log = model.log.clone();
        let mut env = Env::start("hya-acp-mcp-preval", model, None)?;
        std::fs::write(env.work.join("mcp.release"), "open")?;
        let extra1 = env._scratch.0.join("extra1");
        let extra2 = env._scratch.0.join("extra2");
        std::fs::create_dir_all(&extra1)?;
        std::fs::create_dir_all(&extra2)?;
        let extra1_canon = std::fs::canonicalize(&extra1)?;
        let extra2_canon = std::fs::canonicalize(&extra2)?;
        let cfg_dir = env._scratch.0.join("config/hya");
        std::fs::write(
            cfg_dir.join("permissions.toml"),
            format!(
                "schema_version = 1\ndefault_mode = 'bypass'\n\
                 [projects.{:?}]\ntrust = 'all'\n\
                 [projects.{:?}]\ntrust = 'all'\n\
                 [projects.{:?}]\ntrust = 'all'\n",
                env.work, extra1_canon, extra2_canon
            ),
        )?;
        let mcp = McpFixture::start(&env.work)?;
        let peer = json!({
            "type": "http",
            "name": "gate",
            "url": mcp.url(),
            "headers": []
        });
        let cwd = env.work.to_str().ok_or("utf-8 workdir")?.to_owned();
        let new_id = env.conv.request(
            "session/new",
            json!({
                "cwd": cwd,
                "additionalDirectories": [extra1_canon],
                "mcpServers": [peer],
                "systemPrompt": {"mode": "append", "content": [{"type": "text", "text": "ORIGINAL-INSTRUCTIONS"}]},
            }),
        )?;
        let new_resp = env.conv.wait_response(new_id, Duration::from_secs(60))?;
        let session = new_resp["result"]["sessionId"]
            .as_str()
            .ok_or("no sessionId")?
            .to_owned();
        let before = get_session_json(&env.url, &session)?;

        for (i, method) in ["session/load", "session/resume"].into_iter().enumerate() {
            let before_events = session_events(&env.url, &session)?.len();
            let id = env.conv.request(
                method,
                json!({
                    "sessionId": session,
                    "cwd": cwd,
                    "additionalDirectories": [extra2_canon],
                    "configOptions": [{"configId": "mode", "value": "plan"}],
                    "systemPrompt": {"mode": "append", "content": [{"type": "text", "text": "MUTATED-INSTRUCTIONS"}]},
                    "mcpServers": [{"name": "relative", "command": "true", "args": [], "env": []}],
                }),
            )?;
            let resp = env.conv.wait_response(id, Duration::from_secs(30))?;
            assert_eq!(resp["error"]["code"], -32602, "{method}: {resp}");

            let after = get_session_json(&env.url, &session)?;
            assert_eq!(
                after["additionalRoots"], before["additionalRoots"],
                "{method}"
            );
            assert_eq!(
                after["permissionMode"], before["permissionMode"],
                "{method}"
            );
            assert_eq!(after["model"], before["model"], "{method}");
            assert_eq!(after["instructions"], before["instructions"], "{method}");
            let after_events = session_events(&env.url, &session)?.len();
            assert_eq!(
                after_events, before_events,
                "{method}: pre-validation failure must not emit session update events"
            );
            assert_live_mcp_prompt(&mut env, &log, &session, &format!("PREVAL-{i}"))?;
        }
        Ok(())
    }

    #[test]
    fn acp_failed_mcp_startup_rolls_back_session_updates_and_keeps_live_tools()
    -> crate::common::TestResult {
        let model = mcp_tool_model()?;
        let log = model.log.clone();
        let mut env = Env::start("hya-acp-mcp-rollback", model, None)?;
        std::fs::write(env.work.join("mcp.release"), "open")?;
        let extra1 = env._scratch.0.join("extra1");
        let extra2 = env._scratch.0.join("extra2");
        std::fs::create_dir_all(&extra1)?;
        std::fs::create_dir_all(&extra2)?;
        let extra1_canon = std::fs::canonicalize(&extra1)?;
        let extra2_canon = std::fs::canonicalize(&extra2)?;
        let cfg_dir = env._scratch.0.join("config/hya");
        std::fs::write(
            cfg_dir.join("permissions.toml"),
            format!(
                "schema_version = 1\ndefault_mode = 'bypass'\n\
                 [projects.{:?}]\ntrust = 'all'\n\
                 [projects.{:?}]\ntrust = 'all'\n\
                 [projects.{:?}]\ntrust = 'all'\n",
                env.work, extra1_canon, extra2_canon
            ),
        )?;
        let mcp = McpFixture::start(&env.work)?;
        let peer = json!({
            "type": "http",
            "name": "gate",
            "url": mcp.url(),
            "headers": []
        });
        let dead = json!({
            "type": "http",
            "name": "dead",
            "url": "http://127.0.0.1:1/mcp",
            "headers": []
        });
        let cwd = env.work.to_str().ok_or("utf-8 workdir")?.to_owned();

        // Case 1: session starts with non-empty instructions, roots, and bypass mode.
        let new_id = env.conv.request(
            "session/new",
            json!({
                "cwd": cwd,
                "additionalDirectories": [extra1_canon],
                "mcpServers": [peer.clone()],
                "systemPrompt": {"mode": "append", "content": [{"type": "text", "text": "ORIGINAL-INSTRUCTIONS"}]},
            }),
        )?;
        let new_resp = env.conv.wait_response(new_id, Duration::from_secs(60))?;
        let session = new_resp["result"]["sessionId"]
            .as_str()
            .ok_or("no sessionId")?
            .to_owned();
        let before = get_session_json(&env.url, &session)?;

        for (i, method) in ["session/load", "session/resume"].into_iter().enumerate() {
            let id = env.conv.request(
                method,
                json!({
                    "sessionId": session,
                    "cwd": cwd,
                    "additionalDirectories": [extra2_canon],
                    "configOptions": [{"configId": "mode", "value": "plan"}],
                    "systemPrompt": {"mode": "append", "content": [{"type": "text", "text": "MUTATED-INSTRUCTIONS"}]},
                    "mcpServers": [dead.clone()],
                }),
            )?;
            let resp = env.conv.wait_response(id, Duration::from_secs(30))?;
            assert_eq!(resp["error"]["code"], -32012, "{method}: {resp}");

            let after = get_session_json(&env.url, &session)?;
            assert_eq!(
                after["additionalRoots"], before["additionalRoots"],
                "{method}"
            );
            assert_eq!(
                after["permissionMode"], before["permissionMode"],
                "{method}"
            );
            assert_eq!(after["instructions"], before["instructions"], "{method}");
            assert_live_mcp_prompt(&mut env, &log, &session, &format!("ROLLBACK-{i}"))?;
        }

        // Case 2: session starts without instructions; failed MCP startup clears them back to unset.
        let session_no_instr = env.session(json!([peer]))?;
        let before_no_instr = get_session_json(&env.url, &session_no_instr)?;
        assert!(
            before_no_instr["instructions"].is_null(),
            "{before_no_instr}"
        );
        let id = env.conv.request(
            "session/resume",
            json!({
                "sessionId": session_no_instr,
                "cwd": cwd,
                "additionalDirectories": [extra2_canon],
                "configOptions": [{"configId": "mode", "value": "plan"}],
                "systemPrompt": {"mode": "append", "content": [{"type": "text", "text": "SHOULD-CLEAR"}]},
                "mcpServers": [dead],
            }),
        )?;
        let resp = env.conv.wait_response(id, Duration::from_secs(30))?;
        assert_eq!(resp["error"]["code"], -32012, "{resp}");
        let after_no_instr = get_session_json(&env.url, &session_no_instr)?;
        assert_eq!(
            after_no_instr["additionalRoots"],
            before_no_instr["additionalRoots"]
        );
        assert_eq!(
            after_no_instr["permissionMode"],
            before_no_instr["permissionMode"]
        );
        assert!(
            after_no_instr["instructions"].is_null(),
            "instructions should be cleared on rollback: {after_no_instr}"
        );
        assert_eq!(after_no_instr["model"], before_no_instr["model"]);
        assert_live_mcp_prompt(&mut env, &log, &session_no_instr, "ROLLBACK-CLEAR")?;
        Ok(())
    }
}
