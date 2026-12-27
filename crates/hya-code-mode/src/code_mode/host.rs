//! Runs the calls of a script on the host and records them.
use std::{
    cell::RefCell,
    io::Read as _,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use async_trait::async_trait;
use futures::{StreamExt, stream::FuturesUnordered};
use oxc_syntax::identifier::is_white_space;
use secrecy::{ExposeSecret, SecretString};
use serde::Serialize;
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::tool::{
    ArtifactStore, NestedAgentRunOutcome, NestedAgentRunRequest, NestedToolPlane, ToolError,
    declaration::identifier as tool_id,
};

/// The longest command output that a script receives whole.
pub(super) const MAX_TEXT_BYTES: u64 = 16 << 20;

/// Images of one script that the model gets to see.
const MAX_IMAGES: usize = 16;
const MAX_IMAGE_BYTES: usize = 8 << 20;

pub(super) const IDLE_TTL: Duration = Duration::from_secs(30 * 60);

#[derive(Clone, Debug)]
pub struct JudgeConfig {
    pub endpoint: String,
    pub model: String,
    pub api_key: SecretString,
    pub timeout_ms: u64,
}

#[derive(Clone)]
pub struct CodeModeConfig {
    pub config_dir: PathBuf,
    pub judge: JudgeSource,
    pub memory_limit_bytes: usize,
    pub max_stack_bytes: usize,
    pub persistence: Persistence,
    /// A session's REPL is dropped after this time without a script.
    pub idle_ttl: Duration,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Persistence {
    /// Top-level bindings stay available to later scripts of the session.
    #[default]
    Session,
    /// Every script starts in a new VM.
    Stateless,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub(super) struct Options {
    pub(super) timeout_ms: u64,
    pub(super) max_output_chars: usize,
    pub(super) max_concurrency: usize,
}

#[derive(Clone, Default)]
pub(super) struct RunLog {
    pub(super) overloaded: bool,
    pub(super) items: Vec<String>,
    pub(super) logs: Vec<String>,
    pub(super) images: Vec<Value>,
    pub(super) entries: Vec<Entry>,
}

#[derive(Clone)]
pub(super) struct Entry {
    pub(super) seq: usize,
    pub(super) line: usize,
    pub(super) kind: Kind,
    pub(super) name: String,
    pub(super) started: Instant,
    pub(super) json: Map<String, Value>,
    pub(super) rendered: String,
    pub(super) begun: bool,
    pub(super) done: bool,
}

#[derive(Clone)]
pub(super) struct Deadline {
    pub(super) cancel: CancellationToken,
    pub(super) expires: Instant,
    pub(super) ms: u64,
    pub(super) stopped: Arc<AtomicBool>,
}

impl JudgeConfig {
    pub const DEFAULT_ENDPOINT: &'static str = "https://api.typesafe.ai/v1/systemone";
    pub const DEFAULT_MODEL: &'static str = "jev-1.14.0";
    pub const DEFAULT_TIMEOUT_MS: u64 = 20_000;
}

impl Default for CodeModeConfig {
    fn default() -> Self {
        Self {
            config_dir: ".".into(),
            judge: None,
            memory_limit_bytes: 128 << 20,
            max_stack_bytes: 1 << 20,
            persistence: Persistence::Session,
            idle_ttl: IDLE_TTL,
        }
    }
}

impl Default for Options {
    fn default() -> Self {
        Self {
            timeout_ms: 1_800_000,
            max_output_chars: 8000,
            max_concurrency: 32,
        }
    }
}

pub type JudgeSource = Option<Arc<dyn Fn() -> Result<Option<JudgeConfig>, String> + Send + Sync>>;

pub(super) type Req = (usize, Kind, String, String);

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Kind {
    Tool,
    Agent,
    Classify,
    Artifact,
}

pub(super) enum Upd {
    Started(usize),
    State(usize, &'static str, Option<String>),
    Done(usize, Value, Result<Value, ToolError>),
}

#[async_trait]
pub trait JudgeTransport: Send + Sync {
    async fn post(
        &self,
        config: &JudgeConfig,
        body: Value,
        cancel: CancellationToken,
    ) -> Result<(u16, String), String>;
}

#[derive(Default)]
pub(super) struct HttpTransport(OnceLock<Result<reqwest::Client, reqwest::Error>>);

#[async_trait]
impl JudgeTransport for HttpTransport {
    async fn post(
        &self,
        cfg: &JudgeConfig,
        body: Value,
        _: CancellationToken,
    ) -> Result<(u16, String), String> {
        let cli = self
            .0
            .get_or_init(|| reqwest::Client::builder().build())
            .as_ref()
            .map_err(|e| e.to_string())?;
        let r = cli
            .post(&cfg.endpoint)
            .bearer_auth(cfg.api_key.expose_secret())
            .json(&body)
            .send()
            .await
            .map_err(|e| e.without_url().to_string())?;
        let st = r.status();
        let txt = if st.is_success() {
            r.text().await.map_err(|e| e.without_url().to_string())?
        } else {
            String::new()
        };
        Ok((st.as_u16(), txt))
    }
}

impl Options {
    pub(super) fn parse(script: &str) -> Result<Self, String> {
        let (mut ls, mut opt) = (script.split('\n'), Self::default());
        let first = ls.next().and_then(opt_payload);
        if ls.any(|l| opt_payload(l).is_some()) {
            return Err("@options must appear only on the first line".into());
        }
        if let Some(raw) = first {
            let bint = |v: &Value, max: u64, f: &str| {
                v.as_f64()
                    .filter(|n| n.fract() == 0.0 && *n >= 1.0 && *n <= max as f64)
                    .map(|n| n as u64)
                    .ok_or_else(|| format!("{f} must be an integer in 1..={max}"))
            };
            let map = serde_json::from_slice::<Value>(raw.as_bytes()).map_err(|e| e.to_string())?;
            for (k, v) in map.as_object().ok_or("@options must be a JSON object")? {
                match k.as_str() {
                    "timeout_ms" => opt.timeout_ms = bint(v, 3_000_000, k)?,
                    "max_output_chars" => opt.max_output_chars = bint(v, 8000, k)? as usize,
                    "max_concurrency" => opt.max_concurrency = bint(v, 256, k)? as usize,
                    _ => return Err(format!("unknown @options key: {k}")),
                }
            }
        }
        Ok(opt)
    }
}

pub(super) fn opt_payload(line: &str) -> Option<&str> {
    let ws = |c| is_white_space(c) || matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}');
    let s = line
        .trim_start_matches(ws)
        .strip_prefix("//")?
        .trim_start_matches(ws);
    s.strip_prefix("@options")?
        .trim_start_matches(ws)
        .strip_prefix(':')
}

impl Deadline {
    pub(super) fn new(cancel: CancellationToken, ms: u64) -> Self {
        Self {
            cancel,
            expires: Instant::now() + Duration::from_millis(ms),
            ms,
            stopped: Arc::new(AtomicBool::new(false)),
        }
    }
    pub(super) fn hit(&self) -> bool {
        if self.cancel.is_cancelled() || Instant::now() >= self.expires {
            self.stopped.store(true, Ordering::Relaxed);
        }
        self.stopped.load(Ordering::Relaxed)
    }
    pub(super) fn err(&self) -> String {
        if self.cancel.is_cancelled() {
            "Script cancelled".into()
        } else {
            format!("Script timed out after {} ms", self.ms)
        }
    }
    pub(super) async fn wait(&self) -> String {
        tokio::select! { biased; () = self.cancel.cancelled() => {} () = tokio::time::sleep_until(self.expires.into()) => {} }
        self.stopped.store(true, Ordering::Relaxed);
        self.err()
    }
}

pub(super) fn apply_upd(
    log: &Rc<RefCell<RunLog>>,
    u: Upd,
) -> Option<(usize, Result<Value, Value>, bool)> {
    let mut l = log.borrow_mut();
    match u {
        Upd::State(i, k, Some(v)) => {
            l.entries[i].json.insert(k.into(), json!(v));
            None
        }
        Upd::State(..) => None,
        Upd::Started(idx) => {
            l.entries[idx].begun = true;
            None
        }
        Upd::Done(idx, inp, res) => {
            let ov = matches!(&res, Err(ToolError::Overloaded(_)));
            let res = res.map(|out| take_images(out, &mut l.images));
            let res = res.map_err(|e| e.failure().value(&l.entries[idx].name));
            l.entries[idx].complete(&inp, &res);
            Some((idx, res, ov))
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn drive_host(
    judge: JudgeSource,
    transport: Arc<dyn JudgeTransport>,
    nested: NestedToolPlane,
    dl: Deadline,
    fin: CancellationToken,
    artifact_root: PathBuf,
    mut reqs: mpsc::UnboundedReceiver<Req>,
    upds: mpsc::UnboundedSender<Upd>,
    max_concurrency: usize,
) {
    let send = |u: Upd| {
        if !fin.is_cancelled() && !dl.hit() {
            let _ = upds.send(u);
        }
    };
    let mut pend = FuturesUnordered::new();
    loop {
        // A script's end drops its running calls and leaves its queued ones unstarted.
        tokio::select! {
            biased;
            _ = dl.wait() => return,
            () = fin.cancelled() => return,
            Some(()) = pend.next() => {}
            req = reqs.recv(), if pend.len() < max_concurrency => {
                let Some((idx, kind, name, raw)) = req else { return };
                let _ = upds.send(Upd::Started(idx));
                let (judge, transport, nested, dl, send) =
                    (&judge, &transport, &nested, &dl, &send);
                let artifact_root = artifact_root.clone();
                let mut fut = Box::pin(async move {
                    let (inp, res) = match serde_json::from_slice::<Value>(raw.as_bytes()) {
                        Ok(inp) => (inp.clone(), match kind {
                            Kind::Tool if !inp.is_object() => Err(ToolError::Input(format!("tools.{name} expects an argument object"))),
                            Kind::Tool => nested.call(&name, inp).await.map(|out| with_text(out, &artifact_root)),
                            Kind::Artifact => {
                                match inp["body"].as_str() {
                                    None => Err(ToolError::Input("artifact body must be a string".into())),
                                    Some(body) if body.len() > crate::tool::MAX_CODING_ATTACHMENT_BYTES => {
                                        Err(ToolError::Input(format!(
                                            "artifact body exceeds {} bytes",
                                            crate::tool::MAX_CODING_ATTACHMENT_BYTES
                                        )))
                                    }
                                    Some(body) => {
                                        let media_type = inp["media_type"].as_str().unwrap_or("text/plain");
                                        ArtifactStore::new(&artifact_root)
                                            .store("code-mode", media_type, body.as_bytes())
                                            .map(|meta| json!({"uri": meta.handle(), "media_type": meta.media_type, "bytes": meta.bytes}))
                                            .map_err(|e| ToolError::Other(e.to_string()))
                                    }
                                }
                            }
                            Kind::Classify => classify(judge, transport.as_ref(), &inp, &dl.cancel).await.map_err(ToolError::Other),
                            Kind::Agent => async {
                                send(Upd::State(idx, "state_before", nested.workspace_state().await?));
                                let out = nested.run_agent(agent_prepare(&inp).map_err(ToolError::Other)?).await?;
                                send(Upd::State(idx, "state_after", nested.workspace_state().await?));
                                Ok(agent_output(out, &inp))
                            }.await,
                        }),
                        Err(e) => (Value::Null, Err(e.into())),
                    };
                    send(Upd::Done(idx, inp, res));
                });
                if futures::poll!(&mut fut).is_pending() { pend.push(fut); }
            }
        }
    }
}

/// Move the images of a result to the result of the script. A script cannot look at them, and
/// their encoded bytes would only fill its memory.
fn take_images(mut out: Value, images: &mut Vec<Value>) -> Value {
    let size = |v: &Value| v["url"].as_str().map_or(0, str::len);
    let Some(found) = out.get_mut("attachments").and_then(Value::as_array_mut) else {
        return out;
    };
    let is_image = |v: &Value| v["mime"].as_str().is_some_and(|m| m.starts_with("image/"));
    let (mut shown, mut dropped) = (0, 0);
    for mut item in std::mem::take(found) {
        if !is_image(&item) {
            found.push(item);
            continue;
        }
        let used: usize = images.iter().map(size).sum();
        if images.len() < MAX_IMAGES && used + size(&item) <= MAX_IMAGE_BYTES {
            images.push(item.clone());
            shown += 1;
        } else {
            dropped += 1;
        }
        if let Some(fields) = item.as_object_mut() {
            fields.remove("url");
        }
        found.push(item);
    }
    if let Some(Value::String(text)) = out.get_mut("output") {
        if shown > 0 {
            text.push_str(" You see the image with the result of this script.");
        }
        if dropped > 0 {
            text.push_str(
                " The image is not shown: this script has read too many. Read it in a later script.",
            );
        }
    }
    out
}

/// Add the complete output of a command as `text`. The model reads `output`, which is cut to
/// spare its context; a script keeps the text in a variable. A cut output is read back from the
/// file that the shell tool stored in the host's own directory.
pub(super) fn with_text(mut out: Value, artifact_root: &Path) -> Value {
    let meta = &out["metadata"];
    let (Some(shown), true) = (out["output"].as_str(), out.get("exit_code").is_some()) else {
        return out;
    };
    let text = match meta["outputPath"].as_str() {
        Some(path) => stored_text(Path::new(path), artifact_root),
        None => {
            let status = format!("[exit code: {}]", meta["exit"]);
            let end = shown.rfind(&status).unwrap_or(shown.len());
            Some(shown[..end].to_owned())
        }
    };
    if let Some(text) = text {
        out["text"] = Value::String(text);
    }
    out
}

pub(super) fn stored_text(path: &Path, artifact_root: &Path) -> Option<String> {
    let real = path.canonicalize().ok()?;
    if real.parent()? != artifact_root.canonicalize().ok()? {
        return None;
    }
    let file = std::fs::File::open(&real).ok()?;
    let len = file
        .metadata()
        .ok()
        .filter(std::fs::Metadata::is_file)?
        .len();
    if len > MAX_TEXT_BYTES {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_TEXT_BYTES).read_to_end(&mut bytes).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

impl Entry {
    pub(super) fn new(seq: usize, line: usize, kind: Kind, name: String, input: &str) -> Self {
        let mut json = serde_json::from_value::<Map<String, Value>>(json!({
            "seq": seq, "line": line, "kind": kind, "name": name,
            "input": truncate(input, 4000), "ok": false, "started_ms": now_ms(), "ms": 0,
        }))
        .unwrap_or_default();
        if matches!(kind, Kind::Agent) {
            for k in ["result", "state_before", "state_after"] {
                json.insert(k.into(), Value::Null);
            }
        }
        Self {
            seq,
            line,
            kind,
            name,
            started: Instant::now(),
            json,
            rendered: String::new(),
            begun: false,
            done: false,
        }
    }
    pub(super) fn call_name(&self) -> String {
        match self.kind {
            Kind::Tool => format!("tools.{}", tool_id(&self.name)),
            Kind::Artifact => "artifact".into(),
            _ => self.name.clone(),
        }
    }
    pub(super) fn render(&mut self, call: &str, sum: &str, secs: f64) {
        let site = if self.line == 0 {
            "earlier script".into()
        } else {
            format!("L{}", self.line)
        };
        self.rendered =
            format!("#{} {site} {call} -> {sum}, {secs:.1} s", self.seq).replace('\n', " ");
    }
    pub(super) fn complete(&mut self, input: &Value, res: &Result<Value, Value>) {
        let (el, mut call) = (self.started.elapsed(), self.call_name());
        let disp = |v: &Value| v.as_str().map_or_else(|| v.to_string(), str::to_owned);
        self.done = true;
        self.json.insert("ms".into(), json!(el.as_millis() as u64));
        let sum = match res {
            Ok(out) => {
                let raw = out.to_string();
                self.json.extend([
                    ("ok".into(), json!(true)),
                    ("output".into(), json!(truncate(&raw, 4000))),
                ]);
                match self.kind {
                    Kind::Tool => format!("ok, {} chars", u16_len(&raw)),
                    Kind::Agent => {
                        for k in ["handle", "session"] {
                            if out[k].is_string() {
                                self.json.insert(k.into(), out[k].clone());
                            }
                        }
                        self.json.insert("result".into(), out["result"].clone());
                        format!("{}, {}", disp(&out["status"]), disp(&out["handle"]))
                    }
                    Kind::Classify => out["answers"].as_object().map_or_else(String::new, |ans| {
                        ans.iter()
                            .map(|(id, a)| {
                                let lbl = if ans.len() == 1 {
                                    call.push_str(&format!(" {id}"));
                                    String::new()
                                } else {
                                    format!("{id} -> ")
                                };
                                match a["type"].as_str() {
                                    Some("choice") => format!(
                                        "{lbl}{} (p={})",
                                        disp(&a["choice"]),
                                        a["confidence"]
                                    ),
                                    Some("bool") => format!("{lbl}{}", a["probability"]),
                                    _ => format!("{lbl}{} (p={})", a["score"], a["confidence"]),
                                }
                            })
                            .collect::<Vec<_>>()
                            .join(", ")
                    }),
                    Kind::Artifact => {
                        format!("{} bytes", out["bytes"].as_u64().unwrap_or_default())
                    }
                }
            }
            Err(e) => {
                let message = e["error"]["message"].as_str().unwrap_or_default();
                self.json.insert("error".into(), json!(message));
                format!("error: {message}")
            }
        };
        match self.kind {
            Kind::Tool => call.push_str(&format!(" {}", truncate(&input.to_string(), 180))),
            Kind::Agent => call.push_str(&if input.is_object() {
                let ag = input.get("agent").map_or("undefined".into(), disp);
                let dp = input
                    .get("description")
                    .filter(|v| !v.is_null())
                    .or(input.get("prompt"))
                    .map_or("undefined".into(), Value::to_string);
                format!(" {ag} {dp}")
            } else {
                format!(" {input}")
            }),
            Kind::Classify => {}
            Kind::Artifact => call.push_str(&format!(" {}", truncate(&input.to_string(), 180))),
        }
        self.render(&call, &sum, el.as_secs_f64());
    }
}

pub(super) fn nonempty<'a>(v: &'a Value, f: &str) -> Result<&'a str, String> {
    v.as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| format!("{f} must be a non-empty string"))
}

pub(super) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

pub(super) fn u16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

pub(super) fn head(s: &str, mut rem: usize) -> &str {
    for (i, c) in s.char_indices() {
        let Some(n) = rem.checked_sub(c.len_utf16()) else {
            return &s[..i];
        };
        rem = n;
    }
    s
}

pub(super) fn truncate(s: &str, max: usize) -> String {
    if u16_len(s) <= max {
        return s.into();
    }
    let (m, ml) = ("\n… [truncated] …\n", u16_len("\n… [truncated] …\n"));
    if max <= ml {
        return head(m, max).into();
    }
    let (avail, mut start, mut rem) = (max - ml, s.len(), (max - ml) / 2);
    for (i, c) in s.char_indices().rev() {
        let Some(n) = rem.checked_sub(c.len_utf16()) else {
            break;
        };
        (start, rem) = (i, n);
    }
    format!("{}{m}{}", head(s, avail - avail / 2), &s[start..])
}

pub(super) fn agent_prepare(input: &Value) -> Result<NestedAgentRunRequest, String> {
    let obj = input
        .as_object()
        .ok_or("agents.run requires an argument object")?;
    let (orig, agent) = (
        nonempty(&input["prompt"], "agents.run prompt")?,
        nonempty(&input["agent"], "agents.run agent")?.into(),
    );
    let mut prompt = orig.to_owned();
    if let Some(res) = obj.get("result") {
        let fs = res
            .as_object()
            .ok_or("agents.run result must map field names to descriptions")?;
        prompt.push_str("\n\nEnd your report with one final line of the form RESULT: {...} — a single-line JSON object with exactly these fields:");
        for (k, d) in fs {
            prompt.push_str(&format!(
                "\n- {k}: {}",
                nonempty(d, "agents.run result description")?
            ));
        }
    }
    let timeout = match obj.get("timeout_secs") {
        None => 600,
        Some(v) => v
            .as_f64()
            .filter(|n| (0.0..=1800.0).contains(n))
            .map(|n| n.ceil() as u64)
            .ok_or("agents.run timeout_secs must be in 0..=1800")?,
    };
    let opt = |k: &str| match obj.get(k) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(format!("agents.run {k} must be a string")),
    };
    let desc = opt("description")?.unwrap_or_else(|| head(orig, 80).into());
    Ok(NestedAgentRunRequest {
        agent,
        prompt,
        description: Some(desc),
        model: opt("model")?,
        effort: opt("effort")?,
        timeout_secs: Some(timeout),
    })
}

pub(super) fn agent_output(o: NestedAgentRunOutcome, input: &Value) -> Value {
    let st = if matches!(
        o.status.as_str(),
        "done" | "failed" | "cancelled" | "timeout"
    ) {
        o.status.as_str()
    } else {
        "failed"
    };
    let req = input["result"].as_object();
    let parsed = o
        .report
        .rsplit('\n')
        .find_map(|l| {
            l.strip_prefix('[')
                .and_then(|s| {
                    s.split_once(']')
                        .filter(|(t, _)| !t.is_empty())
                        .map(|(_, r)| r.trim_start())
                })
                .unwrap_or(l)
                .strip_prefix("RESULT:")
        })
        .and_then(|l| serde_json::from_slice::<Value>(l.trim().as_bytes()).ok())
        .filter(|v| {
            v.as_object()
                .is_some_and(|fs| req.is_none_or(|r| r.keys().all(|k| fs.contains_key(k))))
        });
    json!({"handle": o.handle, "session": o.session, "status": st, "report": o.report, "result": parsed})
}

pub(super) async fn classify(
    src: &JudgeSource,
    tx: &dyn JudgeTransport,
    input: &Value,
    cancel: &CancellationToken,
) -> Result<Value, String> {
    let cfg = src.as_ref().map_or(Ok(None), |f| f()).map_err(|e| format!("Invalid judge config: {e}"))?
        .ok_or("No judge configured; set api_key or api_key_file under [tools.code.judge] in config.toml")?;
    let err = "models.classify requires state and a non-empty questions mapping";
    let (state, qs, mut wire) = (
        input.get("state").ok_or(err)?,
        input["questions"]
            .as_object()
            .filter(|q| !q.is_empty())
            .ok_or(err)?,
        Map::new(),
    );
    for (id, q) in qs {
        let obj = q
            .as_object()
            .ok_or_else(|| format!("question {id} must be an object"))?;
        nonempty(&q["instructions"], &format!("question {id}.instructions"))?;
        let (crit, mut enc) = (&q["criteria"], q.clone());
        match q["type"].as_str() {
            Some("bool") => {
                if obj.contains_key("criteria") {
                    if !crit.is_object() {
                        return Err(format!(
                            "question {id}.criteria must map true and false to descriptions"
                        ));
                    }
                    for l in ["true", "false"] {
                        nonempty(&crit[l], &format!("question {id}.criteria.{l}"))?;
                    }
                }
                enc["type"] = json!("noul");
            }
            Some("choice") => {
                for v in crit
                    .as_object()
                    .filter(|c| !c.is_empty())
                    .ok_or_else(|| format!("question {id}.criteria must be a label mapping"))?
                    .values()
                {
                    nonempty(v, &format!("question {id}.criteria"))?;
                }
            }
            Some("score") => {
                for v in crit
                    .as_array()
                    .filter(|c| !c.is_empty())
                    .ok_or_else(|| format!("question {id}.criteria must be a non-empty array"))?
                {
                    nonempty(v, &format!("question {id}.criteria"))?;
                }
            }
            k => {
                let t = k.map_or_else(
                    || obj.get("type").map_or("undefined".into(), Value::to_string),
                    str::to_owned,
                );
                return Err(format!("question {id}: unknown type {t}"));
            }
        }
        wire.insert(id.clone(), enc);
    }
    let rc = cancel.child_token();
    let _g = rc.clone().drop_guard();
    let body = json!({"model": &cfg.model, "state": state, "questions": wire});
    let (st, raw) = tokio::time::timeout(
        Duration::from_millis(cfg.timeout_ms),
        tx.post(&cfg, body, rc),
    )
    .await
    .map_err(|_| format!("Jev request timed out after {} ms", cfg.timeout_ms))??;
    if !(200..300).contains(&st) {
        return Err(format!("Jev request failed: HTTP {st}"));
    }
    let resp: Value = serde_json::from_slice(raw.as_bytes()).map_err(|e| e.to_string())?;
    let sup = resp["answers"]
        .as_object()
        .ok_or("Jev response has no answers mapping")?;
    let mut out = Map::new();
    for (id, q) in qs {
        let a = sup
            .get(id)
            .filter(|v| v.is_object())
            .ok_or_else(|| format!("Jev response has no answer for {id}"))?;
        let prob = |v: &Value, f: &str| {
            v.as_f64()
                .filter(|n| (0.0..=1.0).contains(n))
                .ok_or_else(|| format!("invalid Jev {id}.{f}"))
        };
        let v = match q["type"].as_str() {
            Some("bool") => {
                if a["type"] != "noul" {
                    return Err(format!("Jev answer {id} must be noul"));
                }
                prob(&a["noul"], "noul")?;
                json!({"type": "bool", "probability": a["noul"]})
            }
            Some("choice") => {
                let e = || format!("invalid Jev choice answer {id}");
                if a["type"] != "choice"
                    || !a["choice"]
                        .as_str()
                        .is_some_and(|n| q["criteria"].get(n).is_some())
                {
                    return Err(e());
                }
                for v in a["probabilities"].as_object().ok_or_else(e)?.values() {
                    prob(v, "probabilities")?;
                }
                prob(&a["confidence"], "confidence")?;
                json!({"type": "choice", "choice": a["choice"], "probabilities": a["probabilities"], "confidence": a["confidence"]})
            }
            _ => {
                let max = q["criteria"]
                    .as_array()
                    .map_or(0, |c| c.len().saturating_sub(1));
                if a["type"] != "score"
                    || !a["score"]
                        .as_f64()
                        .is_some_and(|n| (0.0..=max as f64).contains(&n))
                {
                    return Err(format!("invalid Jev score answer {id}"));
                }
                prob(&a["confidence"], "confidence")?;
                json!({"type": "score", "score": a["score"], "confidence": a["confidence"]})
            }
        };
        out.insert(id.clone(), v);
    }
    Ok(json!({"answers": out}))
}
