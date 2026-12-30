//! Executable local tools and the default host registry.

mod arguments;
use arguments::{
    args, assert_external_directory, cap, check_cancel, ensure, map_handle_error, relative_title,
    resolve,
};
mod bash;
use crate::tool::blocking_mutation;
mod capture;
#[cfg(target_os = "macos")]
mod darwin;
mod grep;
mod job;
#[cfg(unix)]
mod oom;
#[cfg(unix)]
pub mod process_group;
#[cfg(unix)]
mod process_identity;
mod pty;
mod read;
#[cfg(unix)]
pub mod tool_owner;

pub use crate::tool::execution::with_grep_policy;
use crate::tool::is_reserved_kernel_tool as is_reserved;
use crate::tool::standard::{BASH, JOB, SKILL, StandardTool};
pub use bash::with_bash_max_capture;

use crate::tool::effects::{EffectClass, EffectsFn, Exclusivity, ToolCallEffects, WriteTracking};
use crate::tool::handle::{HandleError, HandleRef, SchemeRegistry, WriteHandleOutcome};
use crate::tool::output_cap::cap_tool_output_with_policy;
use crate::tool::path::display_path;

use crate::tool::tool_host::FileWrite;
use crate::tool::{
    Action, AliasVisibility, ResolvedTool, Resource, SkillCatalogOrigin, Tool, ToolCtx, ToolError,
    ToolPermission, ToolRegistry, ToolResultPolicy,
};
use futures::future::BoxFuture;
use hya_domain::domain::ToolSchema;
use hya_domain::domain::tool_error::{FailureKind, ToolFailure};
use serde::Deserialize;
use serde_json::{Value, json};
use std::fs::{self, OpenOptions};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Clone, Copy)]
struct Registered(StandardTool);
impl Tool for Registered {
    fn write_tracking(&self, effects: &ToolCallEffects) -> WriteTracking {
        use crate::tool::effects::ResourceKey;
        match self.0 {
            StandardTool::Write
                if effects
                    .write_set
                    .iter()
                    .any(|key| matches!(key, ResourceKey::Path(path) if path.exists())) =>
            {
                WriteTracking::Opened
            }
            StandardTool::Edit | StandardTool::Write => WriteTracking::Changed,
            _ => WriteTracking::Untracked,
        }
    }

    fn name(&self) -> &str {
        self.0.name()
    }
    fn schema(&self) -> ToolSchema {
        self.0.schema()
    }
    fn result_policy(&self) -> ToolResultPolicy {
        self.0.result_policy()
    }
    fn execute<'a>(
        &'a self,
        ctx: &'a ToolCtx,
        input: Value,
    ) -> BoxFuture<'a, Result<Value, ToolError>> {
        let this = self.0;
        Box::pin(async move {
            match this {
                StandardTool::Read => read::exec(ctx, input).await,
                StandardTool::Write => exec_write(ctx, input).await,
                StandardTool::Edit => exec_edit(ctx, input).await,
                StandardTool::Bash => bash::exec(ctx, input).await,
                StandardTool::Grep => grep::exec(ctx, input).await,
                StandardTool::Job => job::exec(ctx, input).await,
                StandardTool::Skill => exec_skill(ctx, input).await,
                StandardTool::Todo | StandardTool::Rewrite => Err(ToolError::Other(format!(
                    "{} runs only inside the kernel loop",
                    this.name()
                ))),
            }
        })
    }
}

#[must_use]
pub fn builtin() -> Vec<Arc<dyn Tool>> {
    use StandardTool::*;
    [Read, Write, Edit, Bash, Grep, Job, Todo, Rewrite]
        .into_iter()
        .map(|t| Arc::new(Registered(t)) as Arc<dyn Tool>)
        .collect()
}
#[must_use]
pub fn bash_tool() -> Arc<dyn Tool> {
    Arc::new(Registered(StandardTool::Bash))
}
#[must_use]
pub fn job_tool() -> Arc<dyn Tool> {
    Arc::new(Registered(StandardTool::Job))
}
#[must_use]
pub fn skill_tool() -> Arc<dyn Tool> {
    Arc::new(Registered(StandardTool::Skill))
}
/// Metadata describing a host built-in tool mounted at `ScopeTier::Builtin`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuiltinToolMount {
    /// Logical mount point (`hya.tool/<name>`).
    pub point: &'static str,
    /// Canonical tool name.
    pub tool_name: &'static str,
    /// Static maximum effect class for `EffectCeilingGuard`.
    pub effect_class: EffectClass,
}

/// Core built-in tools registered as `ScopeTier::Builtin` base nodes.
///
/// Reserved kernel tools (`todo` and `rewrite`) are intentionally excluded
/// because they remain unoverridable kernel-owned operations.
#[must_use]
pub fn builtin_tool_mounts() -> Vec<BuiltinToolMount> {
    use StandardTool::*;
    [Read, Write, Edit, Bash, Grep, Job, Skill]
        .into_iter()
        .filter(|t| !is_reserved(t.name()))
        .map(|t| {
            let (point, tool_name, effect_class) = match t {
                Read => ("hya.tool/read", "read", EffectClass::ReadOnly),
                Grep => ("hya.tool/grep", "grep", EffectClass::ReadOnly),
                Skill => ("hya.tool/skill", "skill", EffectClass::ReadOnly),
                Write => ("hya.tool/write", "write", EffectClass::WorkspaceWrite),
                Edit => ("hya.tool/edit", "edit", EffectClass::WorkspaceWrite),
                Bash => ("hya.tool/bash", "bash", EffectClass::ProcessExec),
                Job => ("hya.tool/job", "job", EffectClass::SessionControl),
                Todo | Rewrite => unreachable!("reserved kernel tools filtered above"),
            };
            BuiltinToolMount {
                point,
                tool_name,
                effect_class,
            }
        })
        .collect()
}

/// Core internal URI schemes registered as `ScopeTier::Builtin` base nodes.
#[must_use]
pub fn builtin_uri_mounts() -> Vec<(&'static str, &'static str)> {
    vec![("hya.uri/artifact", "artifact"), ("hya.uri/local", "local")]
}

#[must_use]
pub fn standard_registry() -> ToolRegistry {
    let reg = ToolRegistry::default();
    for t in builtin().into_iter().chain([skill_tool()]) {
        if !is_reserved(t.name()) {
            register_standard_tool(&reg, t);
        }
    }
    reg
}
pub fn register_standard_tool(registry: &ToolRegistry, tool: Arc<dyn Tool>) {
    fn p(i: &Value) -> Option<&str> {
        i.get("path").and_then(Value::as_str)
    }
    let (perm, eff): (ToolPermission, EffectsFn) = match tool.name() {
        "read" => (
            ToolPermission::ReadOnly,
            Arc::new(|i, w| ToolCallEffects::read_only().with_path(w, p(i), true, false)),
        ),
        "grep" => (
            ToolPermission::ReadOnly,
            Arc::new(crate::tool::effects::grep_effects),
        ),
        SKILL => (
            ToolPermission::ReadOnly,
            Arc::new(|_, _| ToolCallEffects::read_only()),
        ),
        "write" | "edit" => {
            let ex = tool.name() == "edit";
            (
                ToolPermission::Tool,
                Arc::new(move |i, w| {
                    ToolCallEffects::new(EffectClass::WorkspaceWrite, Exclusivity::Concurrent)
                        .with_path(w, p(i), ex, true)
                }),
            )
        }
        BASH => (
            ToolPermission::Command,
            Arc::new(crate::tool::effects::bash_effects),
        ),
        JOB => (
            ToolPermission::ReadOnly,
            Arc::new(|i, _| {
                let op = i.get("op").and_then(Value::as_str);
                if op == Some("input") {
                    ToolCallEffects::new(EffectClass::ProcessExec, Exclusivity::Exclusive)
                } else if op == Some("stop") {
                    ToolCallEffects::new(EffectClass::SessionControl, Exclusivity::Concurrent)
                } else {
                    ToolCallEffects::read_only()
                }
            }),
        ),
        n => unreachable!("no effects declaration for standard tool {n}"),
    };
    let alias = (tool.name() == BASH).then_some(("shell", AliasVisibility::Hidden));
    let control = tool.name() == JOB;
    let resolved = ResolvedTool::new(tool, perm).with_effects(eff);
    registry.register_resolved_builtin(
        if control {
            resolved.with_execution_control()
        } else {
            resolved
        },
        alias,
        "hya/bare",
        None,
    );
}
async fn resolve_mut_target(ctx: &ToolCtx, path: &str) -> Result<(PathBuf, bool), ToolError> {
    let (file, is_handle) = match path.split_once("://") {
        None => (resolve(&ctx.workdir, path), false),
        Some((s, _)) if SchemeRegistry::is_internal_scheme(s) => {
            let hr = path.parse::<HandleRef>().map_err(map_handle_error)?;
            (
                ctx.handles().write_target(&hr).map_err(map_handle_error)?,
                true,
            )
        }
        Some((s, _)) if ctx.handles().has_uri_handler(s) => {
            return Err(ToolError::Input(format!(
                "{s}:// does not support in-place `edit`; use `write` instead"
            )));
        }
        Some((s, _)) => return Err(map_handle_error(HandleError::UnknownScheme(s.into()))),
    };
    if !is_handle {
        assert_external_directory(ctx, &file, false).await?;
    }
    check_cancel(ctx)?;
    ctx.permission
        .assert(Action::Edit, Resource::Path(display_path(&file)))
        .await?;
    check_cancel(ctx)?;
    Ok((file, is_handle))
}

async fn post_write_norm(
    ctx: &ToolCtx,
    file: &Path,
    is_handle: bool,
    out: &mut String,
    meta: &mut Value,
) -> Result<(Option<Vec<u8>>, bool), ToolError> {
    let Some(p) = (!is_handle)
        .then_some(ctx.post_write.as_ref())
        .flatten()
        .filter(|p| !p.is_empty())
    else {
        return Ok((None, false));
    };
    let job_running = ctx
        .session
        .is_some_and(|s| ctx.job_hub.has_live_processes(s));
    let res = crate::tool::tool_host::with_post_write_cancel(
        &ctx.cancel,
        p.normalize(&ctx.workdir, file),
    )
    .await;
    if job_running && res.modified {
        write_recorder()(file.to_owned(), FileWrite::NormalizedDuringJob);
    }
    check_cancel(ctx)?;
    meta["postWriteNormalized"] = json!(true);
    if !res.warnings.is_empty() {
        for w in &res.warnings {
            out.push_str(&format!("\n\nWarning: {w}"));
        }
        meta["warnings"] = json!(res.warnings);
    }
    Ok((tokio::fs::read(file).await.ok(), res.modified))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteArgs {
    path: String,
    content: String,
}

// Truncation already changes a file, even when a later write fails.
fn write_recorder() -> impl FnOnce(PathBuf, FileWrite) {
    let written = crate::tool::tool_host::CONTEXT
        .try_with(|m| m.written.clone())
        .ok();
    move |path, state| {
        if let Some(files) = written {
            files
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(path, state);
        }
    }
}

async fn exec_write(ctx: &ToolCtx, input: Value) -> Result<Value, ToolError> {
    check_cancel(ctx)?;
    let WriteArgs { path, content } = args(input)?;
    ensure!(!path.is_empty(), "write requires a non-empty `path` string");
    if let Some((s, _)) = path.split_once("://")
        && !SchemeRegistry::is_internal_scheme(s)
    {
        let r = ctx.handles();
        let h = r
            .uri_handler(s)
            .ok_or_else(|| map_handle_error(HandleError::UnknownScheme(s.into())))?;
        if !h.writable() {
            return Err(map_handle_error(HandleError::SchemeNotWritable(s.into())));
        }
        ctx.permission
            .assert(Action::Edit, Resource::Path(path.clone()))
            .await?;
        check_cancel(ctx)?;
        let WriteHandleOutcome::Handled(reply) = r
            .write_uri(ctx.session, &path, &content)
            .await
            .map_err(map_handle_error)?
        else {
            unreachable!()
        };
        let n = content.len();
        let out = reply
            .get("output")
            .and_then(Value::as_str)
            .map_or_else(|| format!("Wrote {n} bytes to {path}."), str::to_owned);
        return cap(
            json!({"title": path, "output": out, "ok": true, "bytes": n, "metadata": {"path": path, "bytes": n}}),
        );
    }
    let (file, is_handle) = resolve_mut_target(ctx, &path).await?;
    let job_running = ctx
        .session
        .is_some_and(|s| ctx.job_hub.has_live_processes(s));
    let (ef, text) = (file.clone(), content);
    let record_write = write_recorder();
    let (existed, content) = blocking_mutation::spawn(move || {
        match OpenOptions::new().write(true).truncate(true).open(&ef) {
            Ok(mut f) => {
                record_write(ef, FileWrite::Opened);
                f.write_all(text.as_bytes())?;
                Ok((true, text))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if let Some(p) = ef.parent() {
                    fs::create_dir_all(p)?;
                }
                let mut f = fs::File::create(&ef)?;
                record_write(ef, FileWrite::Opened);
                f.write_all(text.as_bytes())?;
                Ok((false, text))
            }
            Err(e) => Err(ToolError::Io(e)),
        }
    })
    .await
    .map_err(io::Error::other)??;
    let title = if is_handle {
        path
    } else {
        relative_title(&file, &ctx.workdir)
    };
    let mut meta = json!({"path": display_path(&file), "bytes": content.len(), "existed": existed, "created": !existed});
    if is_handle {
        meta["handle"] = json!(title);
    }
    let mut warn_out = String::new();
    let (raw, modified) = post_write_norm(ctx, &file, is_handle, &mut warn_out, &mut meta).await?;
    let bytes = raw.as_ref().map_or(content.len(), Vec::len);
    meta["bytes"] = json!(bytes);
    let mut out = format!("Wrote {bytes} bytes to {title}.");
    if let Some(t) = raw
        .and_then(|b| String::from_utf8(b).ok())
        .filter(|t| t != &content)
    {
        out.push_str(&format!(
            "\n\nThe file on disk differs from the content you sent:\n<content>\n{t}\n</content>"
        ));
    }
    if job_running && existed && !modified {
        write_recorder()(file, FileWrite::Overwritten(content));
    }
    out.push_str(&warn_out);
    cap(
        json!({"title": title, "output": out, "ok": true, "bytes": bytes, "created": !existed, "metadata": meta}),
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EditArgs {
    path: String,
    old: String,
    new: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Replacement {
    old: String,
    new: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BatchEditArgs {
    path: String,
    edits: Vec<Replacement>,
}

fn edit_args(input: Value) -> Result<BatchEditArgs, ToolError> {
    // Select by presence so null cannot silently switch a call to the other form.
    ensure!(input.is_object(), "edit requires an object");
    let batch = if let Some(edits) = input.get("edits") {
        ensure!(
            edits
                .as_array()
                .is_some_and(|items| !items.is_empty() && items.iter().all(Value::is_object)),
            "`edits` must be a non-empty array of objects"
        );
        args(input)?
    } else {
        let EditArgs { path, old, new } = args(input)?;
        BatchEditArgs {
            path,
            edits: vec![Replacement { old, new }],
        }
    };
    ensure!(
        !batch.path.is_empty(),
        "edit requires a non-empty `path` string"
    );
    for edit in &batch.edits {
        ensure!(
            edit.old != edit.new,
            "`old` and `new` are identical. The file was not changed"
        );
        ensure!(!edit.old.is_empty(), "`old` must be non-empty");
    }
    Ok(batch)
}

fn locate_edit(
    text: &str,
    path: &str,
    old: &str,
    index: Option<usize>,
) -> Result<usize, ToolError> {
    let conflict = |code, why: &str, hint: &str, mut details: Value| {
        let field = if let Some(i) = index {
            details["editIndex"] = json!(i);
            format!("`edits[{i}].old`")
        } else {
            "`old`".into()
        };
        ToolFailure::new(
            FailureKind::Conflict,
            code,
            format!("{field} {why} in {path}; it must occur exactly once"),
        )
        .hint(hint)
        .retryable(false)
        .details(details)
    };
    let first = text.find(old).ok_or_else(|| {
        conflict(
            "EDIT_NO_MATCH",
            "occurs 0 times",
            "Read the current file and copy the exact text to replace.",
            json!({"matches": 0}),
        )
    })?;
    // Start one character later, since str::matches skips overlapping occurrences.
    if text[text.ceil_char_boundary(first + 1)..].contains(old) {
        let n = text.matches(old).count();
        let (why, details) = if n == 1 {
            (
                "has overlapping matches".into(),
                json!({"overlapping": true}),
            )
        } else {
            (format!("occurs {n} times"), json!({"matches": n}))
        };
        return Err(conflict(
            "EDIT_MULTIPLE_MATCHES",
            &why,
            "Include more surrounding context in `old` and `new` to identify one match.",
            details,
        )
        .into());
    }
    Ok(first)
}

#[derive(Default)]
struct EditDiff {
    patch: String,
    unchanged: usize,
    additions: usize,
    deletions: usize,
}

impl EditDiff {
    // Each chunk starts on a common line boundary. Trim shared whole lines,
    // retaining terminators so that CRLF and changes at EOF round-trip.
    fn push(&mut self, before: &str, after: &str) {
        let mut old = before.split_inclusive('\n').peekable();
        let mut new = after.split_inclusive('\n').peekable();
        while old.peek().is_some() && old.peek() == new.peek() {
            old.next();
            new.next();
            self.unchanged += 1;
        }
        let mut removed: Vec<_> = old.collect();
        let mut added: Vec<_> = new.collect();
        let old_start = self.unchanged + self.deletions;
        let new_start = self.unchanged + self.additions;
        while !removed.is_empty() && removed.last() == added.last() {
            removed.pop();
            added.pop();
            self.unchanged += 1;
        }
        if removed.is_empty() && added.is_empty() {
            return;
        }
        let (del, add) = (removed.len(), added.len());
        self.deletions += del;
        self.additions += add;
        // An empty range points to the line just before it.
        self.patch.push_str(&format!(
            "@@ -{},{del} +{},{add} @@\n",
            old_start + usize::from(del != 0),
            new_start + usize::from(add != 0)
        ));
        for (prefix, lines) in [('-', removed), ('+', added)] {
            for line in lines {
                self.patch.push(prefix);
                self.patch.push_str(line);
                if !line.ends_with('\n') {
                    self.patch.push_str("\n\\ No newline at end of file\n");
                }
            }
        }
    }
}

fn apply_edits(
    text: &str,
    path: &str,
    edits: &[Replacement],
) -> Result<(String, EditDiff), ToolError> {
    let mut matches = Vec::with_capacity(edits.len());
    for (i, edit) in edits.iter().enumerate() {
        let start = locate_edit(text, path, &edit.old, (edits.len() > 1).then_some(i))?;
        matches.push((start..start + edit.old.len(), i, &edit.new));
    }
    matches.sort_by_key(|(range, ..)| range.start);
    for pair in matches.windows(2) {
        let (prev, i, _) = &pair[0];
        let (next, j, _) = &pair[1];
        if prev.end > next.start {
            return Err(ToolFailure::new(
                FailureKind::Conflict,
                "EDIT_OVERLAP",
                format!("edits[{i}] and edits[{j}] overlap in {path}"),
            )
            .hint("Combine the overlapping replacements into one edit of the original text.")
            .retryable(false)
            .details(json!({"editIndices": [i, j]}))
            .into());
        }
    }

    let mut updated = String::with_capacity(text.len());
    let mut diff = EditDiff::default();
    let (mut cursor, mut old_base, mut new_base) = (0, 0, 0);
    for (range, _, new) in matches {
        let gap = &text[cursor..range.start];
        updated.push_str(gap);
        // Only split at a copied newline. Replacements on the same line (or
        // joined by deleting a newline) must share a single pair of full lines.
        if let Some(lf) = gap.find('\n') {
            let old_end = cursor + lf + 1;
            let new_end = updated.len() - (range.start - old_end);
            diff.push(&text[old_base..old_end], &updated[new_base..new_end]);
            (old_base, new_base) = (old_end, new_end);
        }
        updated.push_str(new);
        cursor = range.end;
    }
    updated.push_str(&text[cursor..]);
    // WriteTracking::Changed promises the scheduler and undo that an open
    // implies a change, even when adjacent replacements cancel each other.
    ensure!(updated != text, "The edits leave the file unchanged");
    diff.push(&text[old_base..], &updated[new_base..]);
    Ok((updated, diff))
}

async fn exec_edit(ctx: &ToolCtx, input: Value) -> Result<Value, ToolError> {
    check_cancel(ctx)?;
    let BatchEditArgs { path, edits } = edit_args(input)?;
    let (file, is_handle) = resolve_mut_target(ctx, &path).await?;
    let (ef, ep, cancel) = (file.clone(), path.clone(), ctx.cancel.clone());
    let record_write = write_recorder();
    let replaced = edits.len();
    let (mut bytes, diff) = blocking_mutation::spawn(move || {
        let text = fs::read_to_string(&ef)?;
        let (updated, diff) = apply_edits(&text, &ep, &edits)?;
        if cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let mut f = fs::File::create(&ef)?;
        record_write(ef, FileWrite::Opened);
        f.write_all(updated.as_bytes())?;
        Ok((updated.len(), diff))
    })
    .await
    .map_err(io::Error::other)??;
    let title = if is_handle {
        path
    } else {
        relative_title(&file, &ctx.workdir)
    };
    let patch = format!("--- a/{title}\n+++ b/{title}\n{}", diff.patch);
    let noun = if replaced == 1 {
        "occurrence"
    } else {
        "occurrences"
    };
    let mut out = format!("Replaced {replaced} {noun} in {title}.");
    let disp = display_path(&file);
    let mut meta = json!({"path": disp, "bytes": bytes, "diff": patch, "filediff": {"file": disp, "patch": patch, "additions": diff.additions, "deletions": diff.deletions}});
    if is_handle {
        meta["handle"] = json!(title);
    }
    if let (Some(b), _) = post_write_norm(ctx, &file, is_handle, &mut out, &mut meta).await? {
        bytes = b.len();
        meta["bytes"] = json!(bytes);
    }
    Ok(cap_tool_output_with_policy(
        json!({"title": title, "output": out, "replaced": replaced, "created": false, "metadata": meta}),
        ToolResultPolicy::CodingWithDiff,
    ))
}

#[derive(Deserialize)]
struct SkillInput {
    name: String,
}

async fn exec_skill(ctx: &ToolCtx, input: Value) -> Result<Value, ToolError> {
    let SkillInput { name } = args(input)?;
    ctx.permission
        .assert(Action::Skill, Resource::Skill(name.clone()))
        .await?;
    let info = ctx
        .skills
        .require(&ctx.workdir, &name)
        .map_err(|e| ToolError::Other(e.to_string()))?;
    let (base, files) = match info.origin {
        SkillCatalogOrigin::Embedded => (
            "This skill is embedded in hya; it has no filesystem base directory or sampled files."
                .into(),
            String::new(),
        ),
        SkillCatalogOrigin::Filesystem | SkillCatalogOrigin::Virtual => {
            let dir = info.dir.as_deref().unwrap_or(Path::new(""));
            let mut sampled = Vec::new();
            collect_skill_files(dir, 10, &mut sampled);
            let list = sampled
                .iter()
                .map(|f| format!("<file>{}</file>", f.to_string_lossy()))
                .collect::<Vec<_>>()
                .join("\n");
            let b = format!(
                "Base directory for this skill: file://{}\nRelative paths in this skill (e.g., scripts/, reference/) are relative to this base directory.\nNote: file list is sampled.",
                dir.to_string_lossy()
            );
            (b, format!("\n\n<skill_files>\n{list}\n</skill_files>"))
        }
    };
    let origin = match info.origin {
        SkillCatalogOrigin::Filesystem => "filesystem",
        SkillCatalogOrigin::Embedded => "embedded",
        SkillCatalogOrigin::Virtual => "virtual",
    };
    let out = format!(
        "<skill_content name=\"{}\">\n# Skill: {}\n\n{}\n\n{}{}\n</skill_content>",
        info.name,
        info.name,
        info.content.trim(),
        base,
        files
    );
    Ok(
        json!({"title": format!("Loaded skill: {}", info.name), "output": out, "metadata": {"name": info.name, "origin": origin, "dir": info.dir}}),
    )
}

fn collect_skill_files(dir: &Path, limit: usize, out: &mut Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    let mut ps: Vec<_> = rd.flatten().map(|e| e.path()).collect();
    ps.sort_unstable();
    for p in ps {
        if out.len() >= limit {
            return;
        }
        if p.is_dir() {
            collect_skill_files(&p, limit, out);
        } else if p.file_name().and_then(|n| n.to_str()) != Some("SKILL.md") {
            out.push(fs::canonicalize(&p).unwrap_or(p));
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::tool::{PermissionModel, PermissionPlane, PermissionPolicy};
    use tokio_util::sync::CancellationToken;

    #[test]
    fn standard_registry_installs_executors_and_leaves_reserved_calls_to_the_kernel() {
        let registry = standard_registry().snapshot();
        for name in ["read", "write", "edit", "grep", "bash", "job", "skill"] {
            assert!(registry.resolve(name).is_some(), "missing {name}");
        }
        for name in ["todo", "rewrite"] {
            assert!(registry.resolve(name).is_none(), "unexpected {name}");
        }
    }

    #[test]
    fn shell_can_overlap_file_creation_but_not_an_ambiguous_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let wd = dir.path();
        let tools = standard_registry();
        let command = crate::tool::effects::bash_effects(&json!({"command":"true"}), wd);
        let write = tools.resolve("write").unwrap();
        let input = json!({"path":"a.txt", "content":"original"});
        for exists in [false, true] {
            if exists {
                fs::write(wd.join("a.txt"), "original").unwrap();
            }
            let effect = write.call_effects(&input, wd);
            for (a, b) in [(&command, &effect), (&effect, &command)] {
                assert_eq!(ToolCallEffects::waits_for_earlier(Some(a), Some(b)), exists);
            }
        }
    }

    #[tokio::test]
    async fn ranked_bash_boundaries_and_storage_failure_preserve_the_result() {
        use crate::tool::output_cap::BASH_PREVIEW;
        use crate::tool::preview::Preview;
        let dir = tempfile::tempdir().unwrap();
        let plane = PermissionPlane::new(PermissionPolicy::with_mode(PermissionModel::Bypass)).0;
        let ctx = ToolCtx::new(dir.path().to_owned(), plane, CancellationToken::new());
        for (size, blocked) in [(8400, false), (9000, false), (9000, true)] {
            let body = "x".repeat(size);
            fs::write(dir.path().join("log"), &body).unwrap();
            if blocked {
                fs::rename(dir.path().join(".hya"), dir.path().join("old")).unwrap();
                fs::write(dir.path().join(".hya"), "not a directory").unwrap();
            }
            let out = BASH_PREVIEW
                .scope(
                    Preview::new(1000, String::new()),
                    Registered(StandardTool::Bash).execute(&ctx, json!({"command":"cat log"})),
                )
                .await
                .unwrap();
            if size == 8400 || blocked {
                assert_eq!(out["output"], format!("{body}\n[exit code: 0]"));
                assert!(out["metadata"].get("artifact").is_none());
            } else {
                assert_eq!(out["metadata"]["originalBytes"], 9000);
                assert_eq!(out["metadata"]["compressionStrategy"], "head_tail");
            }
        }
    }

    #[tokio::test]
    async fn shortened_output_with_a_stray_byte_can_be_read_back() {
        use crate::tool::output_cap::BASH_PREVIEW;
        use crate::tool::preview::Preview;
        let dir = tempfile::tempdir().unwrap();
        let plane = PermissionPlane::new(PermissionPolicy::with_mode(PermissionModel::Bypass)).0;
        let ctx = ToolCtx::new(dir.path().to_owned(), plane, CancellationToken::new());
        let mut log = "line\n".repeat(1500).into_bytes();
        log.extend(b"caf\xe9 NEEDLE\n");
        log.extend("line\n".repeat(1500).into_bytes());
        fs::write(dir.path().join("log"), log).unwrap();
        let out = BASH_PREVIEW
            .scope(
                Preview::new(1000, String::new()),
                Registered(StandardTool::Bash).execute(&ctx, json!({"command":"cat log"})),
            )
            .await
            .unwrap();
        assert!(!out["output"].as_str().unwrap().contains("NEEDLE"));
        let uri = out["metadata"]["artifact"].as_str().unwrap();
        for input in [
            json!({"path": uri, "offset": 1501, "limit": 1}),
            json!({"path": format!("{uri}?search=NEEDLE")}),
        ] {
            let read = Registered(StandardTool::Read).execute(&ctx, input).await;
            let read = read.unwrap().to_string();
            assert!(read.contains("caf\u{fffd} NEEDLE"), "{read}");
        }
    }

    #[tokio::test]
    async fn artifact_search_authorizes_every_source_before_loading_any() {
        use crate::tool::PermissionRuleSpec;
        let dir = tempfile::tempdir().unwrap();
        let policy = PermissionPolicy::compile(PermissionRuleSpec {
            deny: vec!["Read(*secret)".into()],
            ..PermissionRuleSpec::default()
        })
        .unwrap();
        let ctx = ToolCtx::new(
            dir.path().to_owned(),
            PermissionPlane::new(policy).0,
            CancellationToken::new(),
        );
        let err = Registered(StandardTool::Read)
            .execute(
                &ctx,
                json!({"path":"artifact://absent,secret?search=needle"}),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::Permission(_)), "{err}");
        for path in [
            "artifact://a,b,c,d,e?search=error",
            "artifact://recent?search=error",
            "artifact://foo.txt?search=error",
            "artifact://tool_1_2_3.txt.meta.json?search=error",
            "artifact://../a?search=error",
            "artifact://id?search=   ",
            "local://id?search=foo",
        ] {
            assert!(
                Registered(StandardTool::Read)
                    .execute(&ctx, json!({"path":path}))
                    .await
                    .is_err(),
                "{path}"
            );
        }
    }

    #[tokio::test]
    async fn ranked_bash_keeps_raw_bytes_and_supports_explicit_cross_artifact_search() {
        use crate::tool::output_cap::BASH_PREVIEW;
        use crate::tool::preview::Preview;
        let dir = tempfile::tempdir().unwrap();
        let plane = PermissionPlane::new(PermissionPolicy::with_mode(PermissionModel::Bypass)).0;
        let ctx = ToolCtx::new(dir.path().to_owned(), plane, CancellationToken::new());
        let mut ids = Vec::new();
        for n in [400, 3000] {
            let body = (0..n)
                .map(|i| {
                    if i == n / 2 {
                        format!("ERROR job={i} payment timeout\n")
                    } else {
                        format!("INFO job={i} payment completed\n")
                    }
                })
                .collect::<String>();
            fs::write(dir.path().join("log"), &body).unwrap();
            let input = json!({"command": "cat log; exit 3"});
            let plain = Registered(StandardTool::Bash)
                .execute(&ctx, input.clone())
                .await
                .unwrap();
            assert!(plain["metadata"].get("artifact").is_none());
            let out = BASH_PREVIEW
                .scope(
                    Preview::new(1024, "payment".into()),
                    Registered(StandardTool::Bash).execute(&ctx, input),
                )
                .await
                .unwrap();
            let text = out["output"].as_str().unwrap();
            assert!(
                text.starts_with("INFO job=0 payment completed\n")
                    && text.contains(&format!("INFO job={} payment completed\n", n - 1))
                    && text.ends_with("[exit code: 3]"),
                "{text}"
            );
            assert!(text.len() < 9000);
            assert_eq!(out["exit_code"], 3);
            assert_eq!(out["metadata"]["compressionStrategy"], "head_tail");
            let uri = out["metadata"]["artifact"].as_str().unwrap();
            ids.push(uri.strip_prefix("artifact://").unwrap().to_owned());
            let path = out["metadata"]["outputPath"].as_str().unwrap();
            assert_eq!(fs::read_to_string(path).unwrap(), body);
            let read = Registered(StandardTool::Read)
                .execute(&ctx, json!({"path":uri, "offset":n/2+1,"limit":1}))
                .await
                .unwrap();
            assert!(read["output"].as_str().unwrap().contains("payment timeout"));
            let query = Registered(StandardTool::Read)
                .execute(&ctx, json!({"path":format!("{uri}?search=timeout")}))
                .await
                .unwrap();
            assert!(
                query["output"]
                    .as_str()
                    .unwrap()
                    .contains("payment timeout")
            );
        }
        let query = Registered(StandardTool::Read)
            .execute(
                &ctx,
                json!({"path":format!("artifact://{}?search=timeout",ids.join(","))}),
            )
            .await
            .unwrap();
        let text = query["output"].as_str().unwrap();
        assert_eq!(text.matches("payment timeout").count(), 2);
        for id in ids {
            assert!(text.contains(&id));
        }
    }

    #[tokio::test]
    async fn batch_edit_uses_original_offsets_and_reports_complete_lines() {
        let dir = tempfile::tempdir().unwrap();
        let plane = PermissionPlane::new(PermissionPolicy::with_mode(PermissionModel::Bypass)).0;
        let ctx = ToolCtx::new(dir.path().to_owned(), plane, CancellationToken::new());
        let file = dir.path().join("a.txt");
        fs::write(
            &file,
            "top\r\n  🦀abc = y;\r\nunchanged\r\nobsolete\r\ngap\r\nπ end",
        )
        .unwrap();
        let result = exec_edit(
            &ctx,
            json!({"path":"a.txt", "edits":[
                {"old":"π", "new":"Ω"}, {"old":"obsolete\r\n", "new":""},
                {"old":"abc", "new":"λ"}, {"old":"🦀", "new":"🦀\r\n  rust"},
                {"old":"y;", "new":"yes;"}
            ]}),
        )
        .await
        .unwrap();
        let expected = "top\r\n  🦀\r\n  rustλ = yes;\r\nunchanged\r\ngap\r\nΩ end";
        assert_eq!(fs::read(&file).unwrap(), expected.as_bytes());
        assert_eq!(result["replaced"], 5);
        assert_eq!(result["output"], "Replaced 5 occurrences in a.txt.");
        assert_eq!(result["metadata"]["bytes"], expected.len());
        let patch = concat!(
            "--- a/a.txt\n+++ b/a.txt\n",
            "@@ -2,1 +2,2 @@\n-  🦀abc = y;\r\n+  🦀\r\n+  rustλ = yes;\r\n",
            "@@ -4,1 +4,0 @@\n-obsolete\r\n",
            "@@ -6,1 +6,1 @@\n-π end\n\\ No newline at end of file\n+Ω end\n\\ No newline at end of file\n"
        );
        let metadata = &result["metadata"];
        assert_eq!(metadata["diff"], patch);
        assert_eq!(metadata["filediff"]["patch"], patch);
        assert_eq!(metadata["filediff"]["additions"], 3);
        assert_eq!(metadata["filediff"]["deletions"], 3);
    }

    #[tokio::test]
    async fn edit_checks_every_pair_before_opening_for_write() {
        let dir = tempfile::tempdir().unwrap();
        let plane = PermissionPlane::new(PermissionPolicy::with_mode(PermissionModel::Bypass)).0;
        let ctx = ToolCtx::new(dir.path().to_owned(), plane, CancellationToken::new());
        let file = dir.path().join("f");
        let original = "abc xx 猫猫猫";
        fs::write(&file, original).unwrap();
        // Rewriting identical bytes would still reset this timestamp.
        OpenOptions::new()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(std::time::SystemTime::UNIX_EPOCH)
            .unwrap();
        let modified = fs::metadata(&file).unwrap().modified().unwrap();
        let pair = json!({"old":"a", "new":"q"});
        for input in [
            json!({"path":"f"}),
            json!({"path":"f", "old":"a"}),
            json!({"path":"f", "new":"b"}),
            json!({"path":"f", "old":null,"new":"n"}),
            json!({"path":"f", "old":"a", "new":null}),
            json!({"path":"f", "old":"a", "new":"b", "edits":null}),
            json!({"path":"f", "old":null, "edits":[pair]}),
            json!({"path":"f", "new":null, "edits":[pair]}),
            json!({"path":"f", "old":"b", "new":"r", "edits":[pair]}),
            json!({"path":"f", "edits":[]}),
            json!({"path":"f", "edits":[null]}),
            json!({"path":"f", "edits":[["a","b"]]}),
            json!({"path":"f", "edits":[pair, {"new":"r"}]}),
            json!({"path":"f", "edits":[pair, {"old":"b"}]}),
            json!({"path":"f", "edits":[pair, {"old":null, "new":""}]}),
            json!({"path":"f", "edits":[pair, {"old":"b", "new":null}]}),
            json!({"path":"f", "edits":[pair, {"old":"b", "new":"r", "path":"g"}]}),
            json!({"path":"f", "edits":[pair, {"old":"", "new":"b"}]}),
            json!({"path":"f", "edits":[pair, {"old":"b", "new":"b"}]}),
            json!({"path":"f", "edits":[{"old":"a", "new":"ab"}, {"old":"b", "new":""}]}),
        ] {
            let err = exec_edit(&ctx, input.clone()).await.unwrap_err();
            assert_eq!(err.failure().code(), "INVALID_ARGUMENT", "{input}: {err}");
            assert_eq!(fs::read_to_string(&file).unwrap(), original);
            assert_eq!(fs::metadata(&file).unwrap().modified().unwrap(), modified);
        }
        for (old, code, details) in [
            ("q", "EDIT_NO_MATCH", json!({"matches":0, "editIndex":1})),
            (
                "x",
                "EDIT_MULTIPLE_MATCHES",
                json!({"matches":2, "editIndex":1}),
            ),
            (
                "猫猫",
                "EDIT_MULTIPLE_MATCHES",
                json!({"overlapping":true, "editIndex":1}),
            ),
            ("ab", "EDIT_OVERLAP", json!({"editIndices":[0,1]})),
        ] {
            let input = json!({"path":"f", "edits":[pair, {"old":old, "new":"z"}]});
            let failure = exec_edit(&ctx, input).await.unwrap_err().failure();
            let error = &failure.value("edit")["error"];
            assert_eq!(error["type"], "conflict");
            assert_eq!(error["code"], code);
            assert_eq!(error["details"], details);
            assert_eq!(error["retryable"], false);
            assert!(error["hint"].is_string());
            assert_eq!(fs::read_to_string(&file).unwrap(), original);
            assert_eq!(fs::metadata(&file).unwrap().modified().unwrap(), modified);
        }
    }

    #[tokio::test]
    async fn read_write_edit_and_bash_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let plane = PermissionPlane::new(PermissionPolicy::with_mode(PermissionModel::Bypass)).0;
        let ctx = ToolCtx::new(root.to_path_buf(), plane, CancellationToken::new());
        let w = Registered(StandardTool::Write)
            .execute(
                &ctx,
                json!({"path": "sub/a.txt", "content": "one\ntwo\nthree\n"}),
            )
            .await
            .unwrap();
        assert_eq!(w["created"], true);
        let e = Registered(StandardTool::Edit)
            .execute(
                &ctx,
                json!({"path": "sub/a.txt", "old": "two", "new": "TWO"}),
            )
            .await
            .unwrap();
        assert_eq!(e["replaced"], 1);
        assert!(e["metadata"]["diff"].as_str().unwrap().contains("+TWO"));
        let r = Registered(StandardTool::Read)
            .execute(&ctx, json!({"path": "sub/a.txt", "offset": 2, "limit": 1}))
            .await
            .unwrap();
        assert!(r["output"].as_str().unwrap().contains("TWO"));
        let b = Registered(StandardTool::Bash)
            .execute(&ctx, json!({"command": "echo ok"}))
            .await
            .unwrap();
        assert_eq!(b["exit_code"], 0);
        assert!(b["output"].as_str().unwrap().contains("ok"));
    }

    /// Processes a job's shell leaves behind stay under job control: `job`
    /// op `stop`, `timeout`, a subagent's turn end and shutdown end them, and
    /// `notify` keeps matching their output.
    #[tokio::test]
    async fn processes_left_by_the_shell_stay_under_job_control() {
        use hya_domain::domain::SessionId;
        use std::time::Duration;

        let dir = tempfile::tempdir().unwrap();
        let ctx = |child: bool| {
            let policy = PermissionPolicy::with_mode(PermissionModel::Bypass);
            let mut c = ToolCtx::new(
                dir.path().to_owned(),
                PermissionPlane::new(policy).0,
                CancellationToken::new(),
            );
            c.session = Some(SessionId::new());
            c.parent_session = child.then(SessionId::new);
            c
        };
        let start = async |c: &ToolCtx, input: Value| {
            let out = Registered(StandardTool::Bash)
                .execute(c, input)
                .await
                .unwrap();
            let id = out["job_id"].as_str().unwrap().to_owned();
            (id, out["metadata"]["pgid"].as_i64().unwrap() as i32)
        };
        // A group of only zombies counts as gone (`EPERM` on macOS).
        let alive = |pgid: i32| unsafe { libc::killpg(pgid, 0) } == 0;
        let finished = async |c: &ToolCtx, id: &str| {
            let ids = [id.to_owned()];
            let (notices, ..) = c
                .job_hub
                .wait(
                    c.session.unwrap(),
                    Some(&ids),
                    Duration::from_secs(10),
                    &c.cancel,
                )
                .await;
            assert!(notices[0].contains("FINISHED · exited 0"), "{notices:?}");
        };
        let service = json!({"command": "sleep 30 & echo up", "background": true, "service": true});

        let stop = async {
            let c = ctx(false);
            let (id, pgid) = start(&c, service.clone()).await;
            finished(&c, &id).await;
            assert!(alive(pgid));
            let out = Registered(StandardTool::Job)
                .execute(&c, json!({"op": "stop", "ids": [id]}))
                .await
                .unwrap();
            let text = out["output"].as_str().unwrap();
            assert!(text.starts_with(&format!("stopped {id}")), "{text}");
            assert!(!text.contains("residual"), "{text}");
            assert!(!alive(pgid));
        };
        let timeout = async {
            let c = ctx(false);
            let command = "(sleep 1; echo READY; sleep 30) & echo up";
            let (id, pgid) = start(
                &c,
                json!({"command": command, "background": true, "timeout": 2, "notify": "READY"}),
            )
            .await;
            finished(&c, &id).await;
            let ids = [id];
            let session = c.session.unwrap();
            let wait = || {
                let limit = Duration::from_secs(10);
                c.job_hub.wait(session, Some(&ids), limit, &c.cancel)
            };
            let (notices, ..) = wait().await;
            assert!(notices[0].contains("OUTPUT MATCHED"), "{notices:?}");
            assert!(notices[0].ends_with("READY"), "{notices:?}");
            let (notices, ..) = wait().await;
            assert!(notices.is_empty(), "announced twice: {notices:?}");
            assert!(!alive(pgid));
        };
        let turn_end = async {
            let c = ctx(true);
            let input = json!({"command": "sleep 30 & echo up", "background": true});
            let (id, pgid) = start(&c, input).await;
            finished(&c, &id).await;
            c.job_hub.turn_ended(c.session.unwrap()).await;
            assert!(!alive(pgid));
        };
        let shutdown = async {
            let c = ctx(false);
            let (id, pgid) = start(&c, service.clone()).await;
            finished(&c, &id).await;
            c.job_hub.shutdown().await;
            assert!(!alive(pgid));
        };
        tokio::join!(stop, timeout, turn_end, shutdown);
    }
}
