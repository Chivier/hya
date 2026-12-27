//! Native Code Mode runs JavaScript with access to the caller's tool view.

use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    fmt::Write as _,
    io::{BufWriter, ErrorKind, Write},
    path::{Path, PathBuf},
    rc::Rc,
    sync::mpsc as std_mpsc,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use async_trait::async_trait;
use futures::{StreamExt, future::BoxFuture, stream::FuturesUnordered};
use hya_domain::domain::{SessionId, ToolSchema};
use oxc_allocator::Allocator;
use oxc_ast::ast::*;
use oxc_ast_visit::{Visit, walk};
use oxc_parser::{ParseOptions, Parser};
use oxc_semantic::{Scoping, SemanticBuilder};
use oxc_span::{GetSpan, SourceType, Span};
use oxc_syntax::{identifier::is_white_space, operator::UnaryOperator, scope::ScopeFlags};
use rquickjs::{
    CatchResultExt, CaughtError, Context, Error, FromJs, Function as JsFn, Promise, Runtime,
    Value as JsValue, context::EvalOptions,
};
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::{sync::mpsc, task::LocalSet};
use tokio_util::sync::CancellationToken;

use crate::tool::{
    ArtifactStore, NestedAgentRunOutcome, NestedAgentRunRequest, NestedToolPlane, Tool, ToolCtx,
    ToolError, deadline::RunContext, declaration::identifier as tool_id,
};

mod contract;
pub use contract::TOOL_NAME;
use contract::{Input, parse_input};

const FILE: &str = "code-mode-script.js";
const PFX: &str = "(async function() {";
const SFX: &str = "\n})()";
const SESSION_ACTOR_IDLE_TTL: Duration = Duration::from_secs(5 * 60);
const AGENT_KEYS: &[&str] = &[
    "agent",
    "prompt",
    "description",
    "result",
    "model",
    "effort",
    "timeout_secs",
];
const AGENT_REQ: &[&str] = &["agent", "prompt"];
const JUDGE_KEYS: &[&str] = &["state", "questions"];
const SCRIPT_TOOL_METHODS: &[&str] = &["search", "call", "call_async", "get_result"];
const UNAVAIL: &[&str] = &[
    "require",
    "import",
    "process",
    "Bun",
    "fetch",
    "setTimeout",
    "setInterval",
    "setImmediate",
    "Buffer",
    "module",
    "exports",
    "__dirname",
    "__filename",
];
const CLASS_MODS: &str = "TypeScript class modifiers (`public`, `private`, `protected`, `readonly`, `override`, `abstract`, parameter properties) change emitted code and are not supported in scripts; use plain class fields";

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
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Persistence {
    #[default]
    Session,
    Stateless,
}
#[derive(Clone)]
pub struct CodeModeTool {
    pub(crate) config: CodeModeConfig,
    pub(crate) transport: Arc<dyn JudgeTransport>,
    scripts: Arc<Mutex<()>>,
    actors: Arc<Mutex<HashMap<hya_domain::domain::SessionId, ActorSlot>>>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
struct Options {
    timeout_ms: u64,
    max_output_chars: usize,
    max_concurrency: usize,
}
#[derive(Deserialize, Serialize)]
struct Metadata {
    name: String,
    description: String,
    saved_ms: u64,
    runs: u64,
    last_run_ms: u64,
    last_status: String,
    #[serde(default)]
    last_error: String,
}
#[derive(Clone, Default)]
struct RunLog {
    overloaded: bool,
    items: Vec<String>,
    logs: Vec<String>,
    entries: Vec<Entry>,
}
#[derive(Clone)]
struct Entry {
    seq: usize,
    line: usize,
    kind: Kind,
    name: String,
    started: Instant,
    json: Map<String, Value>,
    rendered: String,
    begun: bool,
    done: bool,
}
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Diagnostic {
    pub(crate) line: usize,
    pub(crate) column: Option<usize>,
    pub(crate) message: String,
}
pub(crate) struct Checked {
    pub(crate) schemas: Vec<ToolSchema>,
    pub(crate) javascript: String,
}
#[derive(Clone)]
struct Deadline {
    cancel: CancellationToken,
    expires: Instant,
    ms: u64,
    stopped: Arc<AtomicBool>,
}
struct Eraser<'t> {
    text: &'t str,
    blanks: Vec<(u32, u32, bool)>,
    refused: Vec<(u32, String)>,
}
struct Checker<'a> {
    starts: &'a [usize],
    scoping: &'a Scoping,
    tools: Vec<(String, &'a Value)>,
    agent_run: bool,
    found: Vec<Diagnostic>,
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
        }
    }
}
impl Default for Options {
    fn default() -> Self {
        Self {
            timeout_ms: 1_800_000,
            max_output_chars: 3000,
            max_concurrency: 32,
        }
    }
}

pub type JudgeSource = Option<Arc<dyn Fn() -> Result<Option<JudgeConfig>, String> + Send + Sync>>;
type Req = (usize, Kind, String, String);

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "lowercase")]
enum Kind {
    Tool,
    Agent,
    Classify,
    Artifact,
}
enum Upd {
    Started(usize),
    State(usize, &'static str, Option<String>),
    Done(usize, Value, Result<Value, ToolError>),
}

struct VmRun {
    result: Result<(), String>,
    log: RunLog,
}

struct Vm {
    rt: Runtime,
    ctx: Context,
}

struct ActorRun {
    checked: Checked,
    args: Value,
    tool: CodeModeTool,
    nested: NestedToolPlane,
    run: RunContext,
    dl: Deadline,
    opt: Options,
    artifact_root: PathBuf,
    reply: std_mpsc::SyncSender<VmRun>,
}

enum ActorRequest {
    Run(Box<ActorRun>),
    Reset {
        reply: std_mpsc::SyncSender<Result<(), String>>,
    },
    Stop,
}

struct SessionActor {
    tx: std_mpsc::SyncSender<ActorRequest>,
    join: Mutex<Option<JoinHandle<()>>>,
}

struct ActorSlot {
    actor: Arc<SessionActor>,
    last_used: Instant,
}

impl Drop for SessionActor {
    fn drop(&mut self) {
        let _ = self.tx.send(ActorRequest::Stop);
        if let Some(join) = self.join.lock().ok().and_then(|mut j| j.take()) {
            let _ = join.join();
        }
    }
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
struct HttpTransport(OnceLock<Result<reqwest::Client, reqwest::Error>>);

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

pub fn register(
    registry: &crate::tool::ToolRegistry,
    tool: Arc<dyn Tool>,
) -> Result<(), crate::tool::DuplicateName> {
    use crate::tool::{ResolvedTool, ToolPermission, effects::*};
    let fx = Arc::new(|_: &Value, _: &Path| {
        ToolCallEffects::new(EffectClass::ProcessExec, Exclusivity::Exclusive)
    });
    registry.register_resolved(
        ResolvedTool::new(tool, ToolPermission::Tool)
            .with_nested_execution()
            .with_effects(fx),
        &[],
        None,
    )
}

impl SessionActor {
    fn start(config: CodeModeConfig) -> Result<Arc<Self>, String> {
        let (tx, rx) = std_mpsc::sync_channel(4);
        let join = thread::Builder::new()
            .name("hya-code-mode-session".into())
            .spawn(move || {
                let mut vm = None;
                while let Ok(request) = rx.recv() {
                    match request {
                        ActorRequest::Run(request) => {
                            let ActorRun {
                                checked,
                                args,
                                tool,
                                nested,
                                run,
                                dl,
                                opt,
                                artifact_root,
                                reply,
                            } = *request;
                            let log = Rc::new(RefCell::new(RunLog::default()));
                            let result = (|| {
                                if vm.is_none() {
                                    vm = Some(Vm::new(&config)?);
                                }
                                let Some(vm) = vm.as_mut() else {
                                    return Err("Code Mode actor VM unavailable".into());
                                };
                                run_vm_on(
                                    vm,
                                    &checked,
                                    &args,
                                    &tool,
                                    &nested,
                                    run,
                                    &dl,
                                    &log,
                                    &opt,
                                    &artifact_root,
                                )
                            })();
                            if let Some(vm) = vm.as_ref() {
                                vm.rt.set_interrupt_handler(None);
                            }
                            if dl.hit() {
                                vm = None;
                            }
                            let _ = reply.send(VmRun {
                                result,
                                log: log.borrow().clone(),
                            });
                        }
                        ActorRequest::Reset { reply } => {
                            vm = None;
                            let _ = reply.send(Ok(()));
                        }
                        ActorRequest::Stop => break,
                    }
                }
            })
            .map_err(|e| format!("spawn Code Mode session actor: {e}"))?;
        Ok(Arc::new(Self {
            tx,
            join: Mutex::new(Some(join)),
        }))
    }
}

impl CodeModeTool {
    pub fn new(config: CodeModeConfig) -> Self {
        Self {
            config,
            transport: Arc::new(HttpTransport::default()),
            scripts: Arc::new(Mutex::new(())),
            actors: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn with_judge_transport(mut self, transport: Arc<dyn JudgeTransport>) -> Self {
        self.transport = transport;
        self
    }

    fn reap_idle_actors(&self) {
        self.reap_idle_actors_at(Instant::now());
    }

    fn reap_idle_actors_at(&self, now: Instant) {
        let Ok(mut actors) = self.actors.lock() else {
            return;
        };
        actors.retain(|_, slot| {
            let idle = now
                .checked_duration_since(slot.last_used)
                .is_some_and(|elapsed| elapsed >= SESSION_ACTOR_IDLE_TTL);
            !(idle && Arc::strong_count(&slot.actor) == 1)
        });
    }

    #[cfg(test)]
    fn actor_count(&self) -> usize {
        self.actors.lock().map_or(0, |actors| actors.len())
    }

    #[allow(clippy::too_many_arguments)]
    fn run_session(
        &self,
        session: Option<SessionId>,
        checked: Checked,
        args: Value,
        nested: NestedToolPlane,
        run: RunContext,
        dl: Deadline,
        opt: Options,
        artifact_root: PathBuf,
    ) -> VmRun {
        let Some(session) = session else {
            return run_vm(
                &checked,
                &args,
                self,
                &nested,
                run,
                &dl,
                &opt,
                &artifact_root,
            );
        };
        self.reap_idle_actors();
        let actor = match self.actors.lock() {
            Ok(mut actors) => {
                if let Some(slot) = actors.get_mut(&session) {
                    slot.last_used = Instant::now();
                    slot.actor.clone()
                } else {
                    let actor = match SessionActor::start(self.config.clone()) {
                        Ok(actor) => actor,
                        Err(e) => {
                            return VmRun {
                                result: Err(e),
                                log: RunLog::default(),
                            };
                        }
                    };
                    actors.insert(
                        session,
                        ActorSlot {
                            actor: actor.clone(),
                            last_used: Instant::now(),
                        },
                    );
                    actor
                }
            }
            Err(e) => {
                return VmRun {
                    result: Err(format!("Code Mode actor registry: {e}")),
                    log: RunLog::default(),
                };
            }
        };
        let (reply, recv) = std_mpsc::sync_channel(1);
        if actor
            .tx
            .send(ActorRequest::Run(Box::new(ActorRun {
                checked,
                args,
                tool: self.clone(),
                nested,
                run,
                dl,
                opt,
                artifact_root,
                reply,
            })))
            .is_err()
        {
            return VmRun {
                result: Err("Code Mode actor stopped".into()),
                log: RunLog::default(),
            };
        }
        let out = recv.recv().unwrap_or_else(|_| VmRun {
            result: Err("Code Mode actor disconnected".into()),
            log: RunLog::default(),
        });
        if let Ok(mut actors) = self.actors.lock()
            && let Some(slot) = actors.get_mut(&session)
        {
            slot.last_used = Instant::now();
        }
        drop(actor);
        self.reap_idle_actors();
        out
    }

    fn reset_session(&self, session: Option<SessionId>) -> Result<(), ToolError> {
        let Some(session) = session else {
            return Ok(());
        };
        let actor = self
            .actors
            .lock()
            .map_err(|e| ToolError::Other(format!("Code Mode actor registry: {e}")))?
            .get(&session)
            .map(|slot| slot.actor.clone());
        let Some(actor) = actor else { return Ok(()) };
        let (reply, recv) = std_mpsc::sync_channel(1);
        actor
            .tx
            .send(ActorRequest::Reset { reply })
            .map_err(|_| ToolError::Other("Code Mode actor stopped".into()))?;
        recv.recv()
            .map_err(|_| ToolError::Other("Code Mode actor disconnected".into()))?
            .map_err(ToolError::Other)
    }

    fn call(
        &self,
        ctx: ToolCtx,
        input: Input,
        cancel: CancellationToken,
        run: RunContext,
    ) -> Result<Value, ToolError> {
        let (dir, started) = (
            std::path::absolute(&self.config.config_dir)?,
            Instant::now(),
        );
        let sdir = dir.join("scripts");
        let artifact_root = ctx.handles().artifacts().root().to_path_buf();
        let agent_run = ctx.nested.can_run_agent();
        let lock = || {
            self.scripts
                .lock()
                .map_err(|e| ToolError::Other(e.to_string()))
        };
        let (script, args, stored, save_as) = match input {
            Input::Reset => {
                self.reset_session(ctx.session)?;
                return Ok(Value::String("Code Mode session state reset".into()));
            }
            Input::List => {
                let _g = lock()?;
                let rows: Vec<_> = all_meta(&sdir)?.into_iter().map(|m| {
                    let mut it = json!({"name": m.name, "description": m.description, "saved_ms": m.saved_ms, "runs": m.runs, "last_status": m.last_status});
                    if m.last_status == "failed" { it["last_error"] = json!(truncate(&m.last_error, 200)); }
                    it
                }).collect();
                return Ok(Value::String(format!(
                    "Stored scripts:\n{}",
                    serde_json::to_string(&rows)?
                )));
            }
            Input::Show(n) => {
                let _g = lock()?;
                let (s, m) = store_load(&sdir, &n)?;
                return Ok(Value::String(serde_json::to_string(
                    &json!({"script": s, "metadata": m}),
                )?));
            }
            Input::Run(n, args) => {
                let _g = lock()?;
                (store_load(&sdir, &n)?.0, args, Some(n), None)
            }
            Input::Inline(s, args, save) => (s, args, None, save),
        };
        let (opt, fail, log) = match Options::parse(&script) {
            Ok(opt) => match check_script(&script, || ctx.nested.list(), agent_run) {
                Ok(c) => {
                    let dl = Deadline::new(cancel.clone(), opt.timeout_ms);
                    let r = if self.config.persistence == Persistence::Session {
                        self.run_session(
                            ctx.session,
                            c,
                            args.clone(),
                            ctx.nested.clone(),
                            run,
                            dl,
                            opt,
                            artifact_root.clone(),
                        )
                    } else {
                        run_vm(&c, &args, self, &ctx.nested, run, &dl, &opt, &artifact_root)
                    };
                    (opt, r.result.err(), r.log)
                }
                Err(ds) => (opt, Some(render_diags(&script, &ds)), RunLog::default()),
            },
            Err(e) => (Options::default(), Some(e), RunLog::default()),
        };
        let ov = log.overloaded;
        let sess = ctx
            .session
            .map_or_else(|| "no-session".into(), |id| id.to_string());
        let call_id = component(&ctx.operation.source_tool_call_id().to_string());
        let tp = dir
            .join("traces")
            .join(component(&sess))
            .join(format!("{call_id}.jsonl"));
        let out = write_report(
            &tp,
            &script,
            &args,
            stored.as_deref(),
            save_as.as_deref(),
            opt,
            fail.as_deref(),
            started,
            log,
            &artifact_root,
        );
        if let Some(name) = stored.as_deref().or(save_as.as_deref()) {
            let _g = lock()?;
            store_record(
                &sdir,
                name,
                save_as.as_ref().map(|_| script.as_str()),
                fail.as_deref(),
            )?;
        }
        let out = out?;
        if cancel.is_cancelled() {
            Err(ToolError::Cancelled)
        } else if fail.is_some() && ov {
            Err(ToolError::Overloaded(out))
        } else if fail.is_some() {
            use hya_domain::domain::tool_error::{FailureKind, ToolFailure};
            Err(ToolFailure::new(FailureKind::Execution, "SCRIPT_FAILED", out).into())
        } else {
            Ok(Value::String(out))
        }
    }
}

impl Tool for CodeModeTool {
    fn name(&self) -> &str {
        TOOL_NAME
    }

    fn schema(&self) -> ToolSchema {
        contract::schema()
    }

    fn execute<'a>(
        &'a self,
        ctx: &'a ToolCtx,
        input: Value,
    ) -> BoxFuture<'a, Result<Value, ToolError>> {
        Box::pin(async move {
            let (input, ctx, tool, cancel) = (
                parse_input(&input)?,
                ctx.clone(),
                self.clone(),
                ctx.cancel.child_token(),
            );
            let _g = cancel.clone().drop_guard();
            // Neither the blocking worker nor the host driver inherits Tokio task locals.
            let run = crate::tool::deadline::context();
            tokio::task::spawn_blocking(move || tool.call(ctx, input, cancel, run))
                .await
                .map_err(|e| ToolError::Other(format!("Code Mode worker: {e}")))?
        })
    }
}

impl Options {
    fn parse(script: &str) -> Result<Self, String> {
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
                    "max_output_chars" => opt.max_output_chars = bint(v, 3600, k)? as usize,
                    "max_concurrency" => opt.max_concurrency = bint(v, 256, k)? as usize,
                    _ => return Err(format!("unknown @options key: {k}")),
                }
            }
        }
        Ok(opt)
    }
}

fn opt_payload(line: &str) -> Option<&str> {
    let ws = |c| is_white_space(c) || matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}');
    let s = line
        .trim_start_matches(ws)
        .strip_prefix("//")?
        .trim_start_matches(ws);
    s.strip_prefix("@options")?
        .trim_start_matches(ws)
        .strip_prefix(':')
}

fn all_meta(dir: &Path) -> Result<Vec<Metadata>, ToolError> {
    let rd = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut ps: Vec<_> = rd
        .map(|e| Ok(e?.path()))
        .collect::<Result<_, std::io::Error>>()?;
    ps.retain(|p| p.extension().is_some_and(|e| e == "json"));
    ps.sort_unstable();
    ps.iter()
        .map(|p| Ok(serde_json::from_slice(&std::fs::read(p)?)?))
        .collect()
}

fn store_load(dir: &Path, name: &str) -> Result<(String, Metadata), ToolError> {
    let mut all = all_meta(dir)?;
    let Some(i) = all.iter().position(|m| m.name == name) else {
        let names = if all.is_empty() {
            "(none)".into()
        } else {
            all.into_iter()
                .map(|m| m.name)
                .collect::<Vec<_>>()
                .join(", ")
        };
        return Err(ToolError::Other(format!(
            "Unknown script: {name}. Stored scripts: {names}"
        )));
    };
    Ok((
        std::fs::read_to_string(dir.join(format!("{name}.js")))?,
        all.remove(i),
    ))
}

fn store_record(
    dir: &Path,
    name: &str,
    save: Option<&str>,
    fail: Option<&str>,
) -> Result<(), ToolError> {
    let wr = |f: &str, d: &[u8]| -> Result<(), ToolError> {
        let mut t = tempfile::NamedTempFile::new_in(dir)?;
        t.write_all(d)?;
        t.persist(dir.join(f)).map_err(|e| e.error)?;
        Ok(())
    };
    let (file, now) = (format!("{name}.json"), now_ms());
    let mut m = match save {
        Some(s) => {
            let f = s.split('\n').next().unwrap_or_default();
            let desc = if opt_payload(f).is_some() {
                ""
            } else {
                f.trim_start().strip_prefix("//").map_or("", str::trim)
            };
            std::fs::create_dir_all(dir)?;
            wr(&format!("{name}.js"), s.as_bytes())?;
            Metadata {
                name: name.into(),
                description: desc.into(),
                saved_ms: now,
                runs: 0,
                last_run_ms: now,
                last_status: String::new(),
                last_error: String::new(),
            }
        }
        None => serde_json::from_slice(&std::fs::read(dir.join(&file))?)?,
    };
    (m.runs, m.last_run_ms, m.last_status, m.last_error) = (
        m.runs + 1,
        now,
        status_str(fail).into(),
        fail.unwrap_or_default().into(),
    );
    let mut d = serde_json::to_vec(&m)?;
    d.push(b'\n');
    wr(&file, &d)
}

impl Deadline {
    fn new(cancel: CancellationToken, ms: u64) -> Self {
        Self {
            cancel,
            expires: Instant::now() + Duration::from_millis(ms),
            ms,
            stopped: Arc::new(AtomicBool::new(false)),
        }
    }
    fn hit(&self) -> bool {
        if self.cancel.is_cancelled() || Instant::now() >= self.expires {
            self.stopped.store(true, Ordering::Relaxed);
        }
        self.stopped.load(Ordering::Relaxed)
    }
    fn err(&self) -> String {
        if self.cancel.is_cancelled() {
            "Script cancelled".into()
        } else {
            format!("Script timed out after {} ms", self.ms)
        }
    }
    async fn wait(&self) -> String {
        tokio::select! { biased; () = self.cancel.cancelled() => {} () = tokio::time::sleep_until(self.expires.into()) => {} }
        self.stopped.store(true, Ordering::Relaxed);
        self.err()
    }
}

fn apply_upd(log: &Rc<RefCell<RunLog>>, u: Upd) -> Option<(usize, Result<Value, Value>, bool)> {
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
            let res = res.map_err(|e| e.failure().value(&l.entries[idx].name));
            l.entries[idx].complete(&inp, &res);
            Some((idx, res, ov))
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_vm(
    checked: &Checked,
    args: &Value,
    tool: &CodeModeTool,
    nested: &NestedToolPlane,
    run: RunContext,
    dl: &Deadline,
    opt: &Options,
    artifact_root: &Path,
) -> VmRun {
    let log = Rc::new(RefCell::new(RunLog::default()));
    let result = (|| {
        let mut vm = Vm::new(&tool.config)?;
        run_vm_on(
            &mut vm,
            checked,
            args,
            tool,
            nested,
            run,
            dl,
            &log,
            opt,
            artifact_root,
        )
    })();
    VmRun {
        result,
        log: log.borrow().clone(),
    }
}

impl Vm {
    fn new(config: &CodeModeConfig) -> Result<Self, String> {
        let rt = Runtime::new().map_err(|e| e.to_string())?;
        rt.set_memory_limit(config.memory_limit_bytes);
        rt.set_max_stack_size(config.max_stack_bytes);
        let ctx = Context::full(&rt).map_err(|e| e.to_string())?;
        Ok(Self { rt, ctx })
    }
}

#[allow(clippy::too_many_arguments)]
fn run_vm_on(
    vm: &mut Vm,
    checked: &Checked,
    args: &Value,
    tool: &CodeModeTool,
    nested: &NestedToolPlane,
    run: RunContext,
    dl: &Deadline,
    log: &Rc<RefCell<RunLog>>,
    opt: &Options,
    artifact_root: &Path,
) -> Result<(), String> {
    if dl.hit() {
        return Err(dl.err());
    }
    let d2 = dl.clone();
    vm.rt
        .set_interrupt_handler(Some(Box::new(move || d2.hit())));
    let local_rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    // The bridge bounds the calls a script can leave unfinished.
    let (fin, (req_tx, req_rx), (upd_tx, mut upd_rx), mut seen) = (
        CancellationToken::new(),
        mpsc::unbounded_channel(),
        mpsc::unbounded_channel(),
        HashSet::new(),
    );
    let driver = local_rt.spawn(run.scope(drive_host(
        tool.clone(),
        nested.clone(),
        dl.clone(),
        fin.clone(),
        artifact_root.to_path_buf(),
        req_rx,
        upd_tx,
        opt.max_concurrency,
    )));
    let Checked {
        javascript: script,
        schemas,
    } = checked;
    let names: Vec<_> = schemas
        .iter()
        .map(|s| {
            let n = tool_id(s.name.as_str());
            seen.insert(n.clone())
                .then_some(n.clone())
                .ok_or_else(|| format!("tool identifier collision: {n}"))
        })
        .collect::<Result<_, _>>()?;
    let cat: Vec<_> = schemas.iter().map(|s| json!({"name": s.name, "description": s.description, "input_schema": s.input_schema, "declaration": crate::tool::declaration::signature(s)})).collect();
    let ns_json = json!(nested.namespaces()).to_string();
    let res = vm.ctx.with(|ctx| {
        LocalSet::new().block_on(&local_rt, async {
            let (l1, l2) = (Rc::clone(log), Rc::clone(log));
            let setup = || -> rquickjs::Result<JsFn<'_>> {
                let enq = JsFn::new(ctx.clone(), move |k: String, n: String, line: usize, raw: String| {
                    let kind = match k.as_str() { "tool" => Kind::Tool, "agent" => Kind::Agent, "artifact" => Kind::Artifact, _ => Kind::Classify };
                    let mut l = l1.borrow_mut();
                    let idx = l.entries.len();
                    l.entries.push(Entry::new(idx + 1, line, kind, n.clone(), &raw));
                    let _ = req_tx.send((idx, kind, n, raw));
                    idx + 1
                })?;
                let emit = JsFn::new(ctx.clone(), move |is_log: bool, v: String| {
                    let mut l = l2.borrow_mut();
                    if is_log { l.logs.push(v); } else { l.items.push(v); }
                })?;
                let (a, c, ns) = (ctx.json_parse(args.to_string())?, ctx.json_parse(json!(cat).to_string())?, ctx.json_parse(ns_json)?);
                ctx.eval::<JsFn, _>(include_str!("bridge.js"))?.call((enq, emit, a, c, names, ns, nested.can_run_agent()))
            };
            let (settle, mut opt, mut ovs) = (setup().catch(&ctx).map_err(located)?, EvalOptions::default(), Vec::new());
            (opt.filename, opt.strict) = (Some(FILE.into()), false);
            let exec: Promise = ctx.eval_with_options(format!("{PFX}{script}{SFX}"), opt).catch(&ctx).map_err(located)?;
            loop {
                match exec.finish::<JsValue>() {
                    Err(Error::WouldBlock) => {}
                    done => {
                        let val = done.catch(&ctx).map_err(|e| {
                            let r = match &e { CaughtError::Exception(x) => Some(x.as_value()), CaughtError::Value(v) => Some(v), CaughtError::Error(_) => None };
                            log.borrow_mut().overloaded = r.is_some_and(|v| ovs.contains(v));
                            located(e)
                        })?;
                        if !val.is_undefined() {
                            let s = match val.as_string() {
                                Some(s) => s.to_string(),
                                None => ctx.json_stringify(val).and_then(|v| v.map_or_else(|| Ok("undefined".into()), |s| s.to_string())),
                            };
                            log.borrow_mut().items.push(s.catch(&ctx).map_err(located)?);
                        }
                        return Ok(());
                    }
                }
                let u = tokio::select! { biased; f = dl.wait() => return Err(f), u = upd_rx.recv() => u.ok_or("Code Mode host disconnected")? };
                let Some((i, res, ov)) = apply_upd(log, u) else { continue };
                let ok = res.is_ok();
                let v = ctx.json_parse(res.unwrap_or_else(|e| e).to_string()).catch(&ctx).map_err(located)?;
                let rej = settle.call::<_, JsValue>((i + 1, ok, v)).catch(&ctx).map_err(located)?;
                if ov { ovs.push(rej); }
            }
        })
    });
    let hit = dl.hit();
    fin.cancel();
    vm.rt.set_interrupt_handler(None);
    local_rt
        .block_on(driver)
        .map_err(|e| format!("Code Mode host: {e}"))?;
    while let Ok(u) = upd_rx.try_recv() {
        apply_upd(log, u);
    }
    if hit { Err(dl.err()) } else { res }
}

fn located(err: CaughtError<'_>) -> String {
    let (msg, stack) = match err {
        CaughtError::Exception(e) => (
            e.get::<_, String>("message")
                .unwrap_or_else(|_| e.to_string()),
            e.stack(),
        ),
        CaughtError::Value(v) => {
            let o = v.as_object().filter(|_| !v.is_array());
            let m = o
                .and_then(|o| o.get::<_, String>("message").ok())
                .unwrap_or_else(|| {
                    rquickjs::Coerced::<String>::from_js(v.ctx(), v.clone())
                        .map_or_else(|_| format!("{v:?}"), |s| s.0)
                });
            (m, o.and_then(|o| o.get::<_, String>("stack").ok()))
        }
        CaughtError::Error(e) => return e.to_string(),
    };
    let line = stack.and_then(|s| {
        let r = s.split_once(FILE)?.1.strip_prefix(':')?;
        r[..r.find(|c: char| !c.is_ascii_digit()).unwrap_or(r.len())]
            .parse::<usize>()
            .ok()
    });
    line.map_or(msg.clone(), |l| format!("{msg} (line {l})"))
}

#[allow(clippy::too_many_arguments)]
async fn drive_host(
    tool: CodeModeTool,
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
                let (tool, nested, dl, send) = (&tool, &nested, &dl, &send);
                let artifact_root = artifact_root.clone();
                let mut fut = Box::pin(async move {
                    let (inp, res) = match serde_json::from_slice::<Value>(raw.as_bytes()) {
                        Ok(inp) => (inp.clone(), match kind {
                            Kind::Tool if !inp.is_object() => Err(ToolError::Input(format!("tools.{name} expects an argument object"))),
                            Kind::Tool => nested.call(&name, inp).await,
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
                            Kind::Classify => classify(&tool.config.judge, tool.transport.as_ref(), &inp, &dl.cancel).await.map_err(ToolError::Other),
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

impl Entry {
    fn new(seq: usize, line: usize, kind: Kind, name: String, input: &str) -> Self {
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
    fn call_name(&self) -> String {
        match self.kind {
            Kind::Tool => format!("tools.{}", tool_id(&self.name)),
            Kind::Artifact => "artifact".into(),
            _ => self.name.clone(),
        }
    }
    fn render(&mut self, call: &str, sum: &str, secs: f64) {
        self.rendered =
            format!("#{} L{} {call} -> {sum}, {secs:.1} s", self.seq, self.line).replace('\n', " ");
    }
    fn complete(&mut self, input: &Value, res: &Result<Value, Value>) {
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

fn nonempty<'a>(v: &'a Value, f: &str) -> Result<&'a str, String> {
    v.as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| format!("{f} must be a non-empty string"))
}
fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}
fn status_str(f: Option<&str>) -> &'static str {
    if f.is_some() { "failed" } else { "completed" }
}
fn u16_len(s: &str) -> usize {
    s.encode_utf16().count()
}
fn head(s: &str, mut rem: usize) -> &str {
    for (i, c) in s.char_indices() {
        let Some(n) = rem.checked_sub(c.len_utf16()) else {
            return &s[..i];
        };
        rem = n;
    }
    s
}

pub(crate) fn truncate(s: &str, max: usize) -> String {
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

pub(crate) fn component(v: &str) -> String {
    v.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-_!~*'()".contains(&b) {
                char::from(b).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

fn agent_prepare(input: &Value) -> Result<NestedAgentRunRequest, String> {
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

fn agent_output(o: NestedAgentRunOutcome, input: &Value) -> Value {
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

async fn classify(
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

#[allow(clippy::too_many_arguments)]
fn write_report(
    path: &Path,
    script: &str,
    args: &Value,
    stored: Option<&str>,
    save_as: Option<&str>,
    opt: Options,
    fail: Option<&str>,
    started: Instant,
    mut log: RunLog,
    artifact_root: &Path,
) -> Result<String, ToolError> {
    for e in &mut log.entries {
        if !e.done {
            let (el, cn) = (e.started.elapsed(), e.call_name());
            let (key, error, sum) = if e.begun {
                ("abandoned", "Abandoned when the script ended", "abandoned")
            } else {
                (
                    "not_started",
                    "Never started: the script ended first",
                    "not started",
                )
            };
            e.json.extend([
                (key.into(), json!(true)),
                ("error".into(), json!(error)),
                ("ms".into(), json!(el.as_millis() as u64)),
            ]);
            e.render(&cn, sum, el.as_secs_f64());
        }
    }
    let st_name = stored.map_or_else(String::new, |n| format!(" {n}"));
    let saved = save_as.map_or_else(String::new, |n| format!("\nsaved as {n}"));
    let hdr = format!(
        "Script{st_name} {} in {:.1} s{saved}",
        status_str(fail),
        started.elapsed().as_secs_f64()
    );
    if !log.logs.is_empty() {
        log.items.push(format!(
            "<console_output>\n{}\n</console_output>",
            log.logs.join("\n")
        ));
    }
    let (body, err) = (
        log.items.join("\n"),
        fail.map_or_else(String::new, |e| format!("\nScript error: {e}")),
    );
    let artifact = (body.len() > opt.max_output_chars
        && body.len() <= crate::tool::MAX_CODING_ATTACHMENT_BYTES)
        .then(|| {
            ArtifactStore::new(artifact_root)
                .store("code-mode", "text/plain", body.as_bytes())
                .ok()
        })
        .flatten();
    let ftr = format!(
        "\n</trace>\ntrace file: {}{}",
        path.display(),
        artifact.as_ref().map_or_else(String::new, |m| format!(
            "\noutput artifact: {}",
            m.handle()
        ))
    );
    let lines: Vec<_> = log.entries.iter().map(|e| e.rendered.as_str()).collect();
    let full = lines.join("\n");
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    let mut f = BufWriter::new(std::fs::File::create(path)?);
    let head_rec =
        json!({"script": script, "args": args, "stored": stored.or(save_as), "options": opt});
    let tail_rec = json!({"status": status_str(fail), "output": format!("{hdr}\n{body}{err}\n<trace>\n{full}{ftr}")});
    for r in [head_rec]
        .into_iter()
        .chain(log.entries.iter().map(|e| Value::Object(e.json.clone())))
        .chain([tail_rec])
    {
        serde_json::to_writer(&mut f, &r)?;
        f.write_all(b"\n")?;
    }
    f.flush()?;
    let pfx = truncate(
        &format!(
            "{hdr}\n{}{}\n<trace>\n",
            truncate(&body, opt.max_output_chars),
            truncate(&err, 1600)
        ),
        4799usize.saturating_sub(u16_len(&ftr) + 400),
    );
    let avail = 4799usize.saturating_sub(u16_len(&pfx) + u16_len(&ftr));
    let trace = if u16_len(&full) <= avail {
        full
    } else if let [first, .., last] = lines.as_slice() {
        let omit = if lines.len() > 2 {
            format!("\n… {} trace lines omitted …\n", lines.len() - 2)
        } else {
            "\n…\n".into()
        };
        if u16_len(&omit) > avail {
            truncate(&full, avail)
        } else {
            let h = (avail - u16_len(&omit)) / 2;
            format!("{}{omit}{}", truncate(first, h), truncate(last, h))
        }
    } else {
        truncate(&full, avail)
    };
    Ok(format!("{pfx}{trace}{ftr}"))
}

fn line_starts(s: &str) -> Vec<usize> {
    let (mut v, mut it) = (vec![0], s.char_indices().peekable());
    while let Some((i, c)) = it.next() {
        if matches!(c, '\r' | '\n' | '\u{2028}' | '\u{2029}')
            && !(c == '\r' && it.peek().is_some_and(|(_, n)| *n == '\n'))
        {
            v.push(i + c.len_utf8());
        }
    }
    v
}

fn diag_at(starts: &[usize], off: Option<usize>, message: String) -> Diagnostic {
    let Some(o) = off else {
        return Diagnostic {
            line: 1,
            column: None,
            message,
        };
    };
    let o = o.saturating_sub(PFX.len());
    let line = starts.partition_point(|s| *s <= o);
    Diagnostic {
        line,
        column: Some(o - starts[line - 1]),
        message,
    }
}

pub(crate) fn render_diags(script: &str, ds: &[Diagnostic]) -> String {
    let starts = line_starts(script);
    let mut out = String::from(
        "the script was checked before running and made no call; fix it and send it again:",
    );
    for d in ds.iter().take(5) {
        let end = starts.get(d.line).copied().unwrap_or(script.len());
        let l = starts.get(d.line - 1).map_or("", |&s| {
            script[s..end].trim_end_matches(['\n', '\r', '\u{2028}', '\u{2029}'])
        });
        match d.column {
            Some(c) => {
                let _ = write!(
                    out,
                    "\nL{}:{}: {}\n  {l}\n  {}^",
                    d.line,
                    c + 1,
                    d.message,
                    " ".repeat(c)
                );
            }
            None => {
                let _ = write!(out, "\nL{}: {}\n  {l}", d.line, d.message);
            }
        }
    }
    if ds.len() > 5 {
        let _ = write!(out, "\n… {} more", ds.len() - 5);
    }
    out
}

fn distance(a: &str, b: &str) -> usize {
    let b: Vec<_> = b.encode_utf16().collect();
    let mut row: Vec<_> = (0..=b.len()).collect();
    for (i, a) in a.encode_utf16().enumerate() {
        let mut d = row[0];
        row[0] = i + 1;
        for (j, &b) in b.iter().enumerate() {
            let u = row[j + 1];
            row[j + 1] = (u + 1).min(row[j] + 1).min(d + usize::from(a != b));
            d = u;
        }
    }
    row[b.len()]
}

pub(crate) fn check_script(
    script: &str,
    load: impl FnOnce() -> Vec<ToolSchema>,
    agent_run: bool,
) -> Result<Checked, Vec<Diagnostic>> {
    let (wrapped, starts, alloc) = (
        format!("{PFX}{script}{SFX}"),
        line_starts(script),
        Allocator::default(),
    );
    let parsed = Parser::new(&alloc, &wrapped, SourceType::ts().with_script(true))
        .with_options(ParseOptions {
            parse_regular_expression: true,
            ..Default::default()
        })
        .parse();
    let prog = parsed.program;
    let sem = SemanticBuilder::new()
        .with_check_syntax_error(true)
        .build(&prog);
    let errs = if parsed.errors.is_empty() {
        sem.errors
    } else {
        parsed.errors
    };
    if !errs.is_empty() {
        let mut ds: Vec<_> = errs
            .into_iter()
            .map(|e| {
                diag_at(
                    &starts,
                    e.labels
                        .as_ref()
                        .and_then(|l| l.first())
                        .map(|l| l.offset()),
                    e.to_string(),
                )
            })
            .collect();
        ds.dedup();
        return Err(ds);
    }
    let ok = matches!(
        prog.body.as_slice(),
        [Statement::ExpressionStatement(st)]
            if matches!(&st.expression, Expression::CallExpression(c) if c.arguments.is_empty()
                && matches!(c.callee.without_parentheses(), Expression::FunctionExpression(f)
                    if f.body.as_ref().is_some_and(|b| b.span.end as usize == wrapped.len() - 3)))
    );
    if !ok || !prog.directives.is_empty() {
        return Err(vec![diag_at(
            &starts,
            None,
            "Expected an async function body".into(),
        )]);
    }
    let mut er = Eraser {
        text: &wrapped,
        blanks: Vec::new(),
        refused: Vec::new(),
    };
    er.visit_program(&prog);
    if !er.refused.is_empty() {
        return Err(er
            .refused
            .into_iter()
            .map(|(o, m)| diag_at(&starts, Some(o as usize), m))
            .collect());
    }
    let (mut blank, mut semis, mut erased) = (
        vec![false; wrapped.len()],
        HashSet::new(),
        String::with_capacity(wrapped.len()),
    );
    for &(s, e, st) in &er.blanks {
        blank[s as usize..e as usize].fill(true);
        if st {
            semis.insert(s as usize);
        }
    }
    for (o, ch) in wrapped.char_indices() {
        if semis.contains(&o) {
            erased.push(';');
            erased.extend(std::iter::repeat_n(' ', ch.len_utf8() - 1));
        } else if blank[o] && !matches!(ch, '\n' | '\r' | '\u{2028}' | '\u{2029}') {
            erased.extend(std::iter::repeat_n(' ', ch.len_utf8()));
        } else {
            erased.push(ch);
        }
    }
    let schemas = load();
    let tools = schemas
        .iter()
        .flat_map(|s| {
            let id = tool_id(s.name.as_str());
            let mut entries = vec![(id.clone(), &s.input_schema)];
            if id != s.name.as_str() {
                entries.push((s.name.as_str().to_owned(), &s.input_schema));
            }
            entries
        })
        .collect();
    let mut v = Checker {
        starts: &starts,
        scoping: sem.semantic.scoping(),
        tools,
        agent_run,
        found: Vec::new(),
    };
    v.visit_program(&prog);
    if v.found.is_empty() {
        Ok(Checked {
            schemas,
            javascript: erased[PFX.len()..erased.len() - SFX.len()].to_owned(),
        })
    } else {
        v.found.sort_by_key(|d| (d.line, d.column));
        Err(v.found)
    }
}

impl Eraser<'_> {
    fn put(&mut self, sp: Span, stmt: bool) {
        self.blanks.push((sp.start, sp.end, stmt));
    }
    fn refuse(&mut self, sp: Span, m: &str) {
        self.refused.push((sp.start, m.into()));
    }
    fn marker(&mut self, after: u32) {
        let r = &self.text[after as usize..];
        let sk = r.len() - r.trim_start_matches([' ', '\t', ']']).len();
        if r[sk..].starts_with(['?', '!']) {
            let at = after + sk as u32;
            self.blanks.push((at, at + 1, false));
        }
    }
}

macro_rules! erase_rules {
    ($($fn:ident($ty:ty) => $act:ident $(($msg:expr))?;)*) => {
        $(fn $fn(&mut self, it: &$ty) { erase_rules!(@$act self, it $(, $msg)?); })*
    };
    (@blank $s:ident, $it:ident) => { $s.put($it.span, false); };
    (@stmt $s:ident, $it:ident) => { $s.put($it.span, true); };
    (@refuse $s:ident, $it:ident, $m:expr) => { $s.refuse($it.span, $m); };
    (@noop $s:ident, $it:ident) => { let _ = $it; };
    (@decl_or $s:ident, $it:ident, $m:expr) => { if $it.declare { $s.put($it.span, true); } else { $s.refuse($it.span, $m); } };
    (@tail $s:ident, $it:ident) => { $s.put(Span::new($it.expression.span().end, $it.span.end), false); $s.visit_expression(&$it.expression); };
}

impl<'a> Visit<'a> for Eraser<'_> {
    erase_rules! {
        visit_ts_type_parameter_declaration(TSTypeParameterDeclaration<'a>) => blank;
        visit_ts_type_parameter_instantiation(TSTypeParameterInstantiation<'a>) => blank;
        visit_ts_interface_declaration(TSInterfaceDeclaration<'a>) => stmt;
        visit_ts_type_alias_declaration(TSTypeAliasDeclaration<'a>) => stmt;
        visit_ts_global_declaration(TSGlobalDeclaration<'a>) => stmt;
        visit_ts_index_signature(TSIndexSignature<'a>) => stmt;
        visit_ts_class_implements(TSClassImplements<'a>) => noop;
        visit_ts_module_declaration(TSModuleDeclaration<'a>) => decl_or("`namespace` creates a runtime object and is not supported in scripts; use a plain object");
        visit_ts_enum_declaration(TSEnumDeclaration<'a>) => decl_or("`enum` creates a runtime object and is not supported in scripts; use a plain object or a union of string literals");
        visit_ts_import_equals_declaration(TSImportEqualsDeclaration<'a>) => refuse("`import =` is not supported in scripts");
        visit_ts_export_assignment(TSExportAssignment<'a>) => refuse("`export =` is not supported in scripts");
        visit_ts_namespace_export_declaration(TSNamespaceExportDeclaration<'a>) => refuse("`export as namespace` is not supported in scripts");
        visit_decorator(Decorator<'a>) => refuse("decorators are not supported in scripts");
        visit_accessor_property(AccessorProperty<'a>) => refuse("`accessor` fields are not supported in scripts");
        visit_ts_as_expression(TSAsExpression<'a>) => tail;
        visit_ts_satisfies_expression(TSSatisfiesExpression<'a>) => tail;
    }
    fn visit_ts_type_annotation(&mut self, it: &TSTypeAnnotation<'a>) {
        let b = self.text[..it.span.start as usize].trim_end();
        let s = if b.ends_with(['?', '!']) {
            b.len() - 1
        } else {
            it.span.start as usize
        };
        self.blanks.push((s as u32, it.span.end, false));
    }
    fn visit_ts_type_assertion(&mut self, it: &TSTypeAssertion<'a>) {
        self.put(Span::new(it.span.start, it.expression.span().start), false);
        self.visit_expression(&it.expression);
    }
    fn visit_ts_non_null_expression(&mut self, it: &TSNonNullExpression<'a>) {
        self.put(Span::new(it.span.end - 1, it.span.end), false);
        self.visit_expression(&it.expression);
    }
    fn visit_ts_this_parameter(&mut self, it: &TSThisParameter<'a>) {
        let r = &self.text[it.span.end as usize..];
        let t = r.trim_start();
        let extra = if t.starts_with(',') {
            (r.len() - t.len()) as u32 + 1
        } else {
            0
        };
        self.put(Span::new(it.span.start, it.span.end + extra), false);
    }
    fn visit_variable_declaration(&mut self, it: &VariableDeclaration<'a>) {
        if it.declare {
            self.put(it.span, true);
        } else {
            walk::walk_variable_declaration(self, it);
        }
    }
    fn visit_formal_parameter(&mut self, it: &FormalParameter<'a>) {
        if it.accessibility.is_some() || it.readonly || it.r#override {
            return self.refuse(it.span, CLASS_MODS);
        }
        if it.optional && it.type_annotation.is_none() {
            self.marker(it.pattern.span().end);
        }
        walk::walk_formal_parameter(self, it);
    }
    fn visit_function(&mut self, it: &Function<'a>, fl: ScopeFlags) {
        if it.declare || it.r#type == FunctionType::TSDeclareFunction {
            self.put(it.span, true);
        } else {
            walk::walk_function(self, it, fl);
        }
    }
    fn visit_class(&mut self, it: &Class<'a>) {
        if it.declare {
            return self.put(it.span, true);
        }
        if it.r#abstract {
            return self.refuse(it.span, CLASS_MODS);
        }
        if let (Some(f), Some(l)) = (it.implements.first(), it.implements.last())
            && let Some(kw) = self.text[..f.span.start as usize].rfind("implements")
        {
            self.put(Span::new(kw as u32, l.span.end), false);
        }
        walk::walk_class(self, it);
    }
    fn visit_method_definition(&mut self, it: &MethodDefinition<'a>) {
        if it.r#type == MethodDefinitionType::TSAbstractMethodDefinition
            || it.accessibility.is_some()
            || it.r#override
        {
            return self.refuse(it.span, CLASS_MODS);
        }
        if it.value.body.is_none() {
            return self.put(it.span, true);
        }
        if it.optional {
            self.marker(it.key.span().end);
        }
        walk::walk_method_definition(self, it);
    }
    fn visit_property_definition(&mut self, it: &PropertyDefinition<'a>) {
        if it.declare {
            return self.put(it.span, true);
        }
        if it.r#type == PropertyDefinitionType::TSAbstractPropertyDefinition
            || it.accessibility.is_some()
            || it.readonly
            || it.r#override
        {
            return self.refuse(it.span, CLASS_MODS);
        }
        if (it.optional || it.definite) && it.type_annotation.is_none() {
            self.marker(it.key.span().end);
        }
        walk::walk_property_definition(self, it);
    }
}

impl Checker<'_> {
    fn unbound(&self, id: &IdentifierReference<'_>) -> bool {
        id.reference_id
            .get()
            .is_none_or(|r| self.scoping.get_reference(r).symbol_id().is_none())
    }
    fn global(&self, e: &Expression<'_>, n: &str) -> bool {
        matches!(e.without_parentheses(), Expression::Identifier(id) if id.name == n && self.unbound(id))
    }
    fn diag(&mut self, sp: Span, m: String) {
        self.found
            .push(diag_at(self.starts, Some(sp.start as usize), m));
    }
    fn unavail(&mut self, n: &str, sp: Span) {
        let r = if self.agent_run {
            "tools.*, agents.run and models.classify"
        } else {
            "tools.* and models.classify"
        };
        self.diag(sp, format!("`{n}` is not available: a script has no modules, process, network or timers, and reaches the outside only through {r}"));
    }
    fn check_args(
        &mut self,
        call: &str,
        sp: Span,
        lit: &ObjectExpression<'_>,
        keys: &[String],
        req: &[String],
        closed: bool,
    ) {
        let (mut given, mut open) = (Vec::new(), false);
        for p in &lit.properties {
            if let ObjectPropertyKind::ObjectProperty(p) = p
                && !p.computed
            {
                if let Some(n) = p.key.static_name() {
                    given.push(n.into_owned());
                }
            } else {
                open = true;
            }
        }
        let unk: Vec<_> = given
            .iter()
            .filter(|k| !keys.contains(*k))
            .map(String::as_str)
            .collect();
        if closed {
            let args = if keys.is_empty() {
                "no arguments".into()
            } else {
                keys.join(", ")
            };
            for k in &unk {
                self.diag(
                    sp,
                    format!("{call}: unknown argument `{k}`; it takes {args}"),
                );
            }
        }
        if !open {
            let g = if !closed && !unk.is_empty() {
                format!(" (given: {})", unk.join(", "))
            } else {
                String::new()
            };
            for k in req.iter().filter(|k| !given.contains(*k)) {
                self.diag(sp, format!("{call}: missing required argument `{k}`{g}"));
            }
        }
    }

    /// Check the statically knowable portion of `tools.call(name, args)` and
    /// `tools.call_async(name, args)`. A name or arguments known only at
    /// runtime are left to the call itself.
    fn check_dynamic_tool_call(&mut self, c: &CallExpression<'_>, method: &str, sp: Span) {
        if c.arguments.iter().take(2).any(Argument::is_spread) {
            return;
        }
        if c.arguments.len() < 2 {
            self.diag(
                sp,
                format!("tools.{method} expects a tool name and an argument object"),
            );
            return;
        }
        let name = c
            .arguments
            .first()
            .and_then(Argument::as_expression)
            .map(Expression::without_parentheses)
            .and_then(|e| match e {
                Expression::StringLiteral(s) => Some(s.value.as_str()),
                _ => None,
            });
        let Some(name) = name else {
            return;
        };
        let Some((_, schema)) = self.tools.iter().find(|(id, _)| id == name) else {
            self.diag(sp, format!("tools.{method}: unknown tool `{name}`"));
            return;
        };
        let keys: Vec<_> = schema["properties"]
            .as_object()
            .into_iter()
            .flat_map(|p| p.keys().cloned())
            .collect();
        let required: Vec<_> = schema["required"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect();
        if let Some(Expression::ObjectExpression(lit)) = c
            .arguments
            .get(1)
            .and_then(Argument::as_expression)
            .map(Expression::without_parentheses)
        {
            self.check_args(
                &format!("tools.{method}"),
                sp,
                lit,
                &keys,
                &required,
                schema["additionalProperties"] == false,
            );
        }
    }
}

impl<'a> Visit<'a> for Checker<'_> {
    fn visit_ts_type(&mut self, _: &TSType<'a>) {}
    fn visit_unary_expression(&mut self, e: &UnaryExpression<'a>) {
        if e.operator != UnaryOperator::Typeof
            || !matches!(e.argument.without_parentheses(), Expression::Identifier(_))
        {
            walk::walk_unary_expression(self, e);
        }
    }
    fn visit_identifier_reference(&mut self, id: &IdentifierReference<'a>) {
        let n = id.name.as_str();
        if self.unbound(id) {
            if UNAVAIL.contains(&n) {
                self.unavail(n, id.span);
            } else if !self.agent_run && matches!(n, "agent" | "agents") {
                self.diag(
                    id.span,
                    format!("`{n}` is not available: child agent execution is not enabled"),
                );
            }
        }
    }
    fn visit_module_declaration(&mut self, d: &ModuleDeclaration<'a>) {
        self.unavail(if d.is_import() { "import" } else { "export" }, d.span());
    }
    fn visit_import_expression(&mut self, e: &ImportExpression<'a>) {
        self.unavail("import", e.span);
        walk::walk_import_expression(self, e);
    }
    fn visit_static_member_expression(&mut self, m: &StaticMemberExpression<'a>) {
        let name = m.property.name.as_str();
        if self.global(&m.object, "tools")
            && !SCRIPT_TOOL_METHODS.contains(&name)
            && !self.tools.iter().any(|(c, _)| c == name)
        {
            let mut sp: Vec<_> = self
                .tools
                .iter()
                .map(|(c, _)| (distance(name, c), c.as_str()))
                .collect();
            sp.sort_by_key(|(d, _)| *d);
            let s = sp
                .into_iter()
                .take(3)
                .map(|(_, c)| format!("tools.{c}"))
                .collect::<Vec<_>>()
                .join(", ");
            let nearest = if s.is_empty() { "(none)" } else { &s };
            self.diag(
                m.property.span,
                format!("tools.{name} does not exist; nearest callable tools: {nearest}"),
            );
        }
        walk::walk_static_member_expression(self, m);
    }
    fn visit_call_expression(&mut self, c: &CallExpression<'a>) {
        if let Expression::StaticMemberExpression(m) = c.callee.without_parentheses()
            && self.global(&m.object, "tools")
            && matches!(m.property.name.as_str(), "call" | "call_async")
            && !self
                .tools
                .iter()
                .any(|(k, _)| k == m.property.name.as_str())
        {
            self.check_dynamic_tool_call(c, m.property.name.as_str(), m.property.span);
        }
        if let Some(Expression::ObjectExpression(lit)) = c
            .arguments
            .first()
            .and_then(Argument::as_expression)
            .map(Expression::without_parentheses)
        {
            let sv = |xs: &[&str]| xs.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
            match c.callee.without_parentheses() {
                Expression::Identifier(id)
                    if self.agent_run && id.name == "agent" && self.unbound(id) =>
                {
                    self.check_args("agent", id.span, lit, &sv(AGENT_KEYS), &sv(AGENT_REQ), true);
                }
                Expression::StaticMemberExpression(m) => {
                    let (n, sp) = (m.property.name.as_str(), m.property.span);
                    if self.global(&m.object, "tools")
                        && let Some((_, s)) = self.tools.iter().find(|(k, _)| k == n)
                    {
                        let ks: Vec<_> = s["properties"]
                            .as_object()
                            .into_iter()
                            .flat_map(|p| p.keys().cloned())
                            .collect();
                        let rq: Vec<_> = s["required"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|v| v.as_str().map(str::to_owned))
                            .collect();
                        self.check_args(
                            &format!("tools.{n}"),
                            sp,
                            lit,
                            &ks,
                            &rq,
                            s["additionalProperties"] == false,
                        );
                    } else if self.agent_run && n == "run" && self.global(&m.object, "agents") {
                        self.check_args(
                            "agents.run",
                            sp,
                            lit,
                            &sv(AGENT_KEYS),
                            &sv(AGENT_REQ),
                            true,
                        );
                    } else if n == "classify" && self.global(&m.object, "models") {
                        self.check_args(
                            "models.classify",
                            sp,
                            lit,
                            &sv(JUDGE_KEYS),
                            &sv(JUDGE_KEYS),
                            true,
                        );
                    }
                }
                _ => {}
            }
        }
        walk::walk_call_expression(self, c);
    }
}

#[cfg(test)]
mod check {
    pub(crate) use super::{Diagnostic, check_script as check, render_diags as render};
}
#[cfg(test)]
mod host {
    pub(crate) use super::{component, truncate};
}
#[cfg(test)]
mod tests;
