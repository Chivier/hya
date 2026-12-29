//! Native Code Mode runs JavaScript with access to the caller's tool view.

use std::{
    io::{BufWriter, ErrorKind, Write},
    path::Path,
    sync::{Arc, Mutex},
    time::Instant,
};

use futures::future::BoxFuture;
use hya_domain::domain::ToolSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::tool::{ArtifactStore, Tool, ToolCtx, ToolError, deadline::RunContext};

mod bindings;
mod check;
mod contract;
mod host;
mod repl;
use check::{check_script, render_diags};
use contract::{Input, parse_input};
pub use contract::{REPL_TOOL_NAME, TOOL_NAME, tool_name};
pub use host::{CodeModeConfig, JudgeConfig, JudgeSource, JudgeTransport, Persistence};
use host::{Deadline, HttpTransport, Options, RunLog, now_ms, opt_payload, truncate, u16_len};

/// The longest result, with the header and the trace.
const MAX_REPORT_CHARS: usize = 9800;

#[derive(Clone)]
pub struct CodeModeTool {
    pub(crate) config: CodeModeConfig,
    pub(crate) transport: Arc<dyn JudgeTransport>,
    scripts: Arc<Mutex<()>>,
    sessions: repl::Sessions,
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

/// Add the REPL or the stateless tool. A registry takes only one of the two.
pub fn register(
    registry: &crate::tool::ToolRegistry,
    tool: Arc<dyn Tool>,
) -> Result<(), crate::tool::DuplicateName> {
    use crate::tool::{ResolvedTool, ToolPermission, effects::*};
    let fx = Arc::new(|_: &Value, _: &Path| {
        ToolCallEffects::new(EffectClass::ProcessExec, Exclusivity::Exclusive)
    });
    if let Some(name) = [REPL_TOOL_NAME, TOOL_NAME]
        .into_iter()
        .find(|name| registry.resolve(name).is_some())
    {
        return Err(crate::tool::DuplicateName { name: name.into() });
    }
    registry.register_resolved(
        ResolvedTool::new(tool, ToolPermission::Tool)
            .with_nested_execution()
            .with_effects(fx),
        &[],
        // Without an identity the runtime has no fingerprint, and bundles cannot resolve it.
        Some(*b"hya.builtin.code-mode.run.v1.001"),
    )
}

impl CodeModeTool {
    pub fn new(config: CodeModeConfig) -> Self {
        Self {
            config,
            transport: Arc::new(HttpTransport::default()),
            scripts: Arc::new(Mutex::new(())),
            sessions: repl::Sessions::default(),
        }
    }

    pub fn with_judge_transport(mut self, transport: Arc<dyn JudgeTransport>) -> Self {
        self.transport = transport;
        self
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
                if let Some(session) = ctx.session {
                    self.sessions.reset(session);
                }
                return Ok(Value::String(
                    "REPL cleared. The next script starts empty.".into(),
                ));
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
        let early = |fail: String| repl::VmRun {
            result: Some(fail),
            ..Default::default()
        };
        let (opt, out) = match Options::parse(&script) {
            Ok(opt) => match check_script(&script, || ctx.nested.list(), agent_run) {
                Ok(checked) => {
                    let job = repl::Job {
                        host: tokio::runtime::Handle::current(),
                        checked,
                        args: args.clone(),
                        config: self.config.clone(),
                        transport: Arc::clone(&self.transport),
                        nested: ctx.nested.clone(),
                        run,
                        dl: Deadline::new(cancel.clone(), opt.timeout_ms),
                        opt,
                        artifact_root: artifact_root.clone(),
                    };
                    let out = match ctx.session {
                        Some(session) if self.config.persistence == Persistence::Session => {
                            self.sessions.run(session, job)
                        }
                        _ => repl::run_once(&job),
                    };
                    (opt, out)
                }
                Err(ds) => (opt, early(render_diags(&script, &ds))),
            },
            Err(e) => (Options::default(), early(e)),
        };
        let repl::VmRun {
            result: fail,
            mut log,
            notes,
        } = out;
        let images = std::mem::take(&mut log.images);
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
            &notes,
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
            Ok(if images.is_empty() {
                Value::String(out)
            } else {
                json!({"title": "", "output": out, "metadata": {"truncated": false}, "attachments": images})
            })
        }
    }
}

impl Tool for CodeModeTool {
    fn name(&self) -> &str {
        contract::tool_name(self.config.persistence == Persistence::Session)
    }

    fn schema(&self) -> ToolSchema {
        contract::schema(self.config.persistence == Persistence::Session)
    }

    // `write_report` bounds the text and `take_images` the images.
    fn result_policy(&self) -> crate::tool::ToolResultPolicy {
        crate::tool::ToolResultPolicy::SelfBudgeted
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
                .map_err(|e| ToolError::Other(format!("script worker: {e}")))?
        })
    }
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

fn status_str(f: Option<&str>) -> &'static str {
    if f.is_some() { "failed" } else { "completed" }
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
    notes: &[String],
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
    let notes: String = notes.iter().map(|n| format!("\n{n}")).collect();
    let hdr = format!(
        "Script{st_name} {} in {:.1} s{saved}{notes}",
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
    // The footer names the complete output, or says why there is none.
    let stored_output = if u16_len(&body) <= opt.max_output_chars {
        String::new()
    } else if body.len() > crate::tool::MAX_CODING_ATTACHMENT_BYTES {
        format!(
            "\noutput not stored: {} bytes, the limit is {}",
            body.len(),
            crate::tool::MAX_CODING_ATTACHMENT_BYTES
        )
    } else {
        match ArtifactStore::new(artifact_root).store("script", "text/plain", body.as_bytes()) {
            Ok(m) => format!("\noutput artifact: {}", m.handle()),
            Err(e) => format!("\noutput not stored: {}", truncate(&e.to_string(), 200)),
        }
    };
    let ftr = format!("\n</trace>\ntrace file: {}{stored_output}", path.display());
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
        MAX_REPORT_CHARS.saturating_sub(u16_len(&ftr) + 400),
    );
    let avail = MAX_REPORT_CHARS.saturating_sub(u16_len(&pfx) + u16_len(&ftr));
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

#[cfg(test)]
mod tests;
