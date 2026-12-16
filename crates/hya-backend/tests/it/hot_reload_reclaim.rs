//! A draining Tier 2 predecessor only finishes the turns it already admitted.
//! The upgrade can rewrite the shared bundle registry for the new binary, so
//! the next prompt for a pinned session must run on the successor.

use std::collections::HashMap;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Command, Output};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::common::{Daemons, Scratch, TestResult, assert_success, run_bounded, wait_until};

type Res<T> = Result<T, Box<dyn std::error::Error>>;

fn server(scratch: &Scratch, db: &Path, args: &[&str]) -> Res<Output> {
    let mut cmd: Command = scratch.hya_with_runtime();
    cmd.arg("server").args(args).arg("--db").arg(db);
    run_bounded(&mut cmd, Duration::from_secs(60))
}

fn info(out: &Output) -> Res<(i32, String)> {
    let v: Value = serde_json::from_slice(&out.stdout)?;
    let pid = i32::try_from(v["pid"].as_i64().ok_or("missing pid")?)?;
    Ok((pid, v["url"].as_str().ok_or("missing url")?.to_owned()))
}

fn alive(pid: i32) -> bool {
    // SAFETY: signal 0 only checks process existence.
    unsafe { libc::kill(pid, 0) == 0 }
}

fn authority(url: &str) -> Res<&str> {
    Ok(url
        .strip_prefix("http://")
        .ok_or("not http")?
        .trim_end_matches('/'))
}

fn http(url: &str, method: &str, path: &str, body: Option<&Value>) -> Res<(u16, Value)> {
    let mut s = TcpStream::connect(authority(url)?)?;
    s.set_read_timeout(Some(Duration::from_secs(15)))?;
    let body = body
        .map(serde_json::to_vec)
        .transpose()?
        .unwrap_or_default();
    write!(
        s,
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )?;
    s.write_all(&body)?;
    let mut raw = Vec::new();
    s.read_to_end(&mut raw)?;
    let text = String::from_utf8_lossy(&raw);
    let (head, rest) = text.split_once("\r\n\r\n").ok_or("malformed response")?;
    let status = head
        .split_whitespace()
        .nth(1)
        .ok_or("missing status")?
        .parse()?;
    Ok((status, serde_json::from_str(rest).unwrap_or(Value::Null)))
}

fn open_sse(url: &str, path: &str) -> Res<TcpStream> {
    let mut s = TcpStream::connect(authority(url)?)?;
    s.set_read_timeout(Some(Duration::from_secs(15)))?;
    write!(
        s,
        "GET {path} HTTP/1.1\r\nHost: localhost\r\nAccept: text/event-stream\r\n\r\n"
    )?;
    let mut head = [0u8; 64];
    let n = s.read(&mut head)?;
    let head = String::from_utf8_lossy(&head[..n]);
    assert!(head.starts_with("HTTP/1.1 200"), "session SSE: {head}");
    Ok(s)
}

fn read_sse_until(stream: &mut TcpStream, needle: &str, timeout: Duration) -> Res<()> {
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
                    return Ok(());
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Err(format!("timed out waiting for `{needle}` in SSE stream; saw:\n{acc}").into())
}

/// A request is held until released when its last user message contains a
/// gate marker (each gate fires once).
struct Gate {
    hit: mpsc::Receiver<()>,
    release: mpsc::Sender<()>,
}

type Pending = HashMap<String, (mpsc::Sender<()>, mpsc::Receiver<()>)>;

fn last_user_text(body: &[u8]) -> String {
    let Ok(v) = serde_json::from_slice::<Value>(body) else {
        return String::new();
    };
    let Some(m) = v["messages"]
        .as_array()
        .and_then(|ms| ms.iter().rev().find(|m| m["role"] == "user"))
    else {
        return String::new();
    };
    match &m["content"] {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|p| p["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// OpenAI-compatible mock. It replies `reply to <marker>` for the first
/// `replies` marker in the last user message, else a fixed text.
fn gated_mock(gates: &[&str], replies: &[&str]) -> Res<(String, HashMap<String, Gate>)> {
    let lis = TcpListener::bind("127.0.0.1:0")?;
    let url = format!("http://{}/v1", lis.local_addr()?);
    let (mut out, mut pending) = (HashMap::new(), Pending::new());
    for g in gates {
        let (hit_tx, hit) = mpsc::channel();
        let (release, release_rx) = mpsc::channel();
        pending.insert((*g).to_owned(), (hit_tx, release_rx));
        out.insert((*g).to_owned(), Gate { hit, release });
    }
    let pending = Arc::new(Mutex::new(pending));
    let replies: Arc<[String]> = replies.iter().map(|r| (*r).to_owned()).collect();
    std::thread::spawn(move || {
        while let Ok((mut stream, _)) = lis.accept() {
            let (pending, replies) = (pending.clone(), replies.clone());
            std::thread::spawn(move || {
                let Ok(clone) = stream.try_clone() else {
                    return;
                };
                let mut reader = BufReader::new(clone);
                let mut len = 0usize;
                let mut line = String::new();
                while reader.read_line(&mut line).is_ok_and(|n| n > 0) && line != "\r\n" {
                    if let Some((k, v)) = line.split_once(':')
                        && k.eq_ignore_ascii_case("content-length")
                    {
                        len = v.trim().parse().unwrap_or(0);
                    }
                    line.clear();
                }
                let mut body = vec![0; len];
                let _ = reader.read_exact(&mut body);
                let ask = last_user_text(&body);
                let gate = pending.lock().ok().and_then(|mut p| {
                    let key = p.keys().find(|k| ask.contains(k.as_str()))?.clone();
                    p.remove(&key)
                });
                if let Some((hit, release)) = gate {
                    let _ = hit.send(());
                    let _ = release.recv_timeout(Duration::from_secs(60));
                }
                let text = replies
                    .iter()
                    .find(|r| ask.contains(r.as_str()))
                    .map_or_else(
                        || "hello from gated mock".to_owned(),
                        |r| format!("reply to {r}"),
                    );
                let chunk = |delta: Value, finish: Value| json!({"id":"c1","object":"chat.completion.chunk","choices":[{"index":0,"delta":delta,"finish_reason":finish}]});
                let mut last = chunk(json!({}), json!("stop"));
                last["usage"] = json!({"prompt_tokens":5,"completion_tokens":4,"total_tokens":9});
                let sse = format!(
                    "data: {}\n\ndata: {last}\n\ndata: [DONE]\n\n",
                    chunk(json!({"role":"assistant","content":text}), Value::Null)
                );
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                    sse.len()
                );
            });
        }
    });
    Ok((url, out))
}

fn configure(scratch: &Scratch, mock_url: &str) -> std::io::Result<()> {
    let dir = scratch.0.join("config/hya");
    std::fs::create_dir_all(dir.join("auth"))?;
    std::fs::write(
        dir.join("config.toml"),
        "schema_version = 3\ndefault_model = \"mock/test-model\"\n",
    )?;
    std::fs::write(
        dir.join("models.toml"),
        format!(
            "schema_version = 1\n\n[providers.mock]\nkind = \"openai\"\nbase_url = \"{mock_url}\"\nmodels = [\"test-model\"]\n"
        ),
    )?;
    std::fs::write(dir.join("auth/mock.key"), "sk-test\n")
}

fn create_session(scratch: &Scratch, url: &str) -> Res<String> {
    let (status, created) = http(
        url,
        "POST",
        "/v2/sessions",
        Some(&json!({ "workdir": scratch.0.to_string_lossy() })),
    )?;
    assert_eq!(status, 200, "{created}");
    Ok(created["session"]["id"]
        .as_str()
        .or_else(|| created["id"].as_str())
        .ok_or("no session id")?
        .to_owned())
}

fn prompt(url: &str, sid: &str, text: &str) -> Res<(u16, Value)> {
    http(
        url,
        "POST",
        &format!("/v2/sessions/{sid}/turns"),
        Some(&json!({"prompt": {"text": text}})),
    )
}

fn turn_id(turn: &Value) -> Res<String> {
    Ok(turn["turn"]["id"]
        .as_str()
        .ok_or_else(|| format!("no turn id: {turn}"))?
        .to_owned())
}

fn wait_turn(url: &str, sid: &str, turn: &str) -> Res<Value> {
    let (status, done) = http(
        url,
        "POST",
        &format!("/v2/sessions/{sid}/turns/{turn}/wait"),
        None,
    )?;
    assert_eq!(status, 200, "{done}");
    Ok(done)
}

fn hold(gate: &Gate, what: &str) -> Res<()> {
    gate.hit
        .recv_timeout(Duration::from_secs(15))
        .map_err(|_| format!("mock never received {what}").into())
}

fn instance(url: &str) -> Res<String> {
    let (_, health) = http(url, "GET", "/v2/health", None)?;
    Ok(health["instanceId"]
        .as_str()
        .ok_or("no instance")?
        .to_owned())
}

fn pinned_instance(url: &str, sid: &str) -> Res<Value> {
    let (_, s) = http(url, "GET", &format!("/v2/sessions/{sid}"), None)?;
    Ok(s["pinnedServerInstance"].clone())
}

#[test]
fn tier2_next_prompt_reclaims_idle_session_from_draining_predecessor() -> TestResult {
    let scratch = Scratch::new("hya-hr-reclaim")?;
    let mut daemons = Daemons(Vec::new());
    let db = scratch.db();
    let (mock_url, gates) = gated_mock(&["hello mid-turn"], &[])?;
    configure(&scratch, &mock_url)?;

    let started = server(&scratch, &db, &["start", "--json"])?;
    assert_success("server start", &started);
    let (pid1, url) = info(&started)?;
    daemons.0.push(pid1);

    let sid = create_session(&scratch, &url)?;
    let (status, first) = prompt(&url, &sid, "hello mid-turn")?;
    assert_eq!(status, 200, "{first}");
    let gate = &gates["hello mid-turn"];
    hold(gate, "the first turn")?;

    let upgraded = server(&scratch, &db, &["upgrade", "--json"])?;
    assert_success("server upgrade mid-turn", &upgraded);
    let (pid2, url2) = info(&upgraded)?;
    daemons.0.push(pid2);
    assert_eq!(url2, url);
    let inst2 = instance(&url)?;
    assert!(alive(pid1), "the predecessor must keep the in-flight turn");
    assert_ne!(pinned_instance(&url, &sid)?, json!(inst2));

    let _ = gate.release.send(());
    let done = wait_turn(&url, &sid, &turn_id(&first)?)?;
    assert_eq!(done["state"], "TURN_STATE_FINISHED", "{done}");

    // The predecessor may still be releasing its run guard; that is a 409.
    let mut second = Value::Null;
    wait_until(
        "next prompt is admitted",
        Duration::from_secs(10),
        || match prompt(&url, &sid, "after upgrade") {
            Ok((200, body)) => {
                second = body;
                true
            }
            Ok((409, _)) => false,
            other => panic!("unexpected create turn reply: {other:?}"),
        },
    )?;
    let (_, owner) = http(&url, "GET", &format!("/v2/sessions/{sid}"), None)?;
    assert_eq!(owner["pinnedServerInstance"], json!(inst2), "{owner}");
    assert_ne!(owner["reloadPending"], Value::Bool(true), "{owner}");

    let done = wait_turn(&url, &sid, &turn_id(&second)?)?;
    assert_eq!(done["state"], "TURN_STATE_FINISHED", "{done}");
    assert_eq!(done["finish"], "FINISH_REASON_STOP", "{done}");

    wait_until(
        "the predecessor exits once its last session is reclaimed",
        Duration::from_secs(10),
        || !alive(pid1),
    )?;
    assert!(alive(pid2));
    assert_success("server stop", &server(&scratch, &db, &["stop"])?);
    Ok(())
}

/// A TUI keeps sending a busy session's requests to the predecessor's drain
/// URL until it switches over. The predecessor refuses a competing turn,
/// hands an idle session to its successor, and then routes that session's
/// turn reads, cancellation, and live events to the successor.
#[test]
fn tier2_predecessor_hands_off_turn_and_forwards_reads_of_released_session() -> TestResult {
    let scratch = Scratch::new("hya-hr-handoff")?;
    let mut daemons = Daemons(Vec::new());
    let db = scratch.db();
    let (mock_url, gates) = gated_mock(
        &["hold a", "hold b", "hold c"],
        &["after upgrade", "third ask"],
    )?;
    configure(&scratch, &mock_url)?;

    let started = server(&scratch, &db, &["start", "--json"])?;
    assert_success("server start", &started);
    let (pid1, url) = info(&started)?;
    daemons.0.push(pid1);
    let inst1 = instance(&url)?;

    // B keeps the predecessor alive after A is handed off.
    let (a, b) = (
        create_session(&scratch, &url)?,
        create_session(&scratch, &url)?,
    );
    let (status, first) = prompt(&url, &a, "hold a")?;
    assert_eq!(status, 200, "{first}");
    hold(&gates["hold a"], "session A's turn")?;
    let (status, b_turn) = prompt(&url, &b, "hold b")?;
    assert_eq!(status, 200, "{b_turn}");
    hold(&gates["hold b"], "session B's turn")?;

    let upgraded = server(&scratch, &db, &["upgrade", "--json"])?;
    assert_success("server upgrade mid-turn", &upgraded);
    let (pid2, _) = info(&upgraded)?;
    daemons.0.push(pid2);
    let inst2 = instance(&url)?;
    let (_, loc) = http(&url, "GET", "/v2/location", None)?;
    let drain = loc["drainUrl"]
        .as_str()
        .filter(|u| !u.is_empty())
        .ok_or_else(|| format!("no drain URL: {loc}"))?
        .to_owned();
    assert_eq!(instance(&drain)?, inst1);

    // Busy tree: the predecessor refuses a competing turn.
    let (status, busy) = prompt(&drain, &a, "too early")?;
    assert_eq!(status, 409, "{busy}");
    assert_eq!(busy["error"]["code"], "session_busy", "{busy}");
    assert_eq!(pinned_instance(&url, &a)?, json!(inst1));

    let _ = gates["hold a"].release.send(());
    let done = wait_turn(&drain, &a, &turn_id(&first)?)?;
    assert_eq!(done["state"], "TURN_STATE_FINISHED", "{done}");

    // Idle tree: the predecessor releases it and the successor runs the turn.
    let mut second = Value::Null;
    wait_until(
        "the predecessor hands the next prompt off",
        Duration::from_secs(10),
        || match prompt(&drain, &a, "after upgrade") {
            Ok((200, body)) => {
                second = body;
                true
            }
            Ok((409, _)) => false,
            other => panic!("unexpected create turn reply: {other:?}"),
        },
    )?;
    let second = turn_id(&second)?;
    assert_eq!(pinned_instance(&url, &a)?, json!(inst2));
    assert!(alive(pid1), "session B still runs on the predecessor");

    // Stale polls on the predecessor read the successor's turn.
    let done = wait_turn(&drain, &a, &second)?;
    assert_eq!(done["state"], "TURN_STATE_FINISHED", "{done}");
    assert_eq!(done["finish"], "FINISH_REASON_STOP", "{done}");
    let (status, got) = http(
        &drain,
        "GET",
        &format!("/v2/sessions/{a}/turns/{second}"),
        None,
    )?;
    assert_eq!(status, 200, "{got}");
    assert_eq!(got["state"], "TURN_STATE_FINISHED", "{got}");

    // Live events committed by the successor reach a predecessor stream.
    let mut sse = open_sse(&drain, &format!("/v2/sessions/{a}/events/stream"))?;
    let (status, third) = prompt(&url, &a, "third ask")?;
    assert_eq!(status, 200, "{third}");
    read_sse_until(&mut sse, "reply to third ask", Duration::from_secs(15))?;
    let done = wait_turn(&drain, &a, &turn_id(&third)?)?;
    assert_eq!(done["state"], "TURN_STATE_FINISHED", "{done}");

    // Cancelling through the predecessor stops the successor's run.
    let (status, fourth) = prompt(&url, &a, "hold c")?;
    assert_eq!(status, 200, "{fourth}");
    hold(&gates["hold c"], "session A's fourth turn")?;
    let fourth = turn_id(&fourth)?;
    let (status, cancelled) = http(
        &drain,
        "POST",
        &format!("/v2/sessions/{a}/turns/{fourth}/cancel"),
        Some(&json!({})),
    )?;
    assert_eq!(status, 200, "{cancelled}");
    let done = wait_turn(&url, &a, &fourth)?;
    assert_eq!(done["state"], "TURN_STATE_CANCELLED", "{done}");
    let _ = gates["hold c"].release.send(());

    let _ = gates["hold b"].release.send(());
    let done = wait_turn(&url, &b, &turn_id(&b_turn)?)?;
    assert_eq!(done["state"], "TURN_STATE_FINISHED", "{done}");
    wait_until(
        "session B is reclaimed",
        Duration::from_secs(10),
        || match prompt(&url, &b, "after upgrade") {
            Ok((200, _)) => true,
            Ok((409, _)) => false,
            other => panic!("unexpected create turn reply: {other:?}"),
        },
    )?;
    wait_until(
        "the predecessor exits once its last session is released",
        Duration::from_secs(15),
        || !alive(pid1),
    )?;
    assert_success("server stop", &server(&scratch, &db, &["stop"])?);
    Ok(())
}
