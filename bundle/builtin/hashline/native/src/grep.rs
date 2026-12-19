//! Native hashline-aware Grep adapter.
//!
//! This module ports the observable Grep behavior of `pi-hashline-edit` 0.8.3
//! (MIT, git head `ba7db9943d0f58499b24c1f6bd64722580f772a5`) without making
//! ripgrep or another process part of hya's tool runtime. Traversal and matching
//! happen in a cancellable blocking worker; the shared hashline runtime owns
//! normalized reloads and recovery snapshots.

use std::collections::{BTreeMap, VecDeque};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};
use tokio::sync::{Semaphore, mpsc, oneshot};

use crate::closed_obj_schema;
use hya_bus::ToolSchema;
use regex::{Regex, RegexBuilder};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::assert_external_search_target;
use crate::hashline::{
    HashlineRuntime, MAX_SNAPSHOT_BYTES, MAX_SNAPSHOT_TARGETS, ReadRuntimeError,
};
use crate::read_media::{ReadFileKind, classify_file};
use hya_bundle_native_v3::ToolContext;
use hya_bundle_native_v3::path::{absolutize, display_path, normalize, resolve_file};
use hya_bus::{Action, Resource, ToolError};

const DEFAULT_LIMIT: usize = 50;
const MAX_LIMIT: usize = 200;
const MAX_CONTEXT: usize = 5;
const MAX_OUTPUT_BYTES: usize = 50 * 1024;
const MAX_DISPLAY_ROWS: usize = 4096;
const MAX_WARNING_COUNT: usize = 16;
const MAX_WARNING_BYTES: usize = 4096;
const MAX_GLOB_BYTES: usize = 4096;
const MAX_GREP_LOGICAL_LINE_BYTES: usize = 1024 * 1024;
const MAX_IGNORE_LINE_BYTES: usize = 4096;
const MAX_IGNORE_RULES: usize = 10_000;
const DISPLAY_TRUNCATION_NOTICE: &str =
    " Some matching context was omitted because it exceeded the display budget.";
/// Accepted Grep arguments. The closed Serde object intentionally has no
/// `include` compatibility field: `glob` is the only filename filter.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GrepInput {
    /// Regex or literal text to search for.
    pattern: String,
    /// File or directory to search, relative to the session workdir when not absolute.
    #[serde(default)]
    path: Option<String>,
    /// Filename/path glob filter.
    #[serde(default)]
    glob: Option<String>,
    /// Match letters without regard to case.
    #[serde(rename = "ignoreCase", default)]
    ignore_case: Option<bool>,
    /// Treat `pattern` as literal text instead of a regex.
    #[serde(default)]
    literal: Option<bool>,
    /// Number of surrounding context lines; clamped into `0..=MAX_CONTEXT`.
    #[serde(default)]
    context: Option<i64>,
    /// Maximum number of matched lines to retain.
    #[serde(default)]
    limit: Option<usize>,
}

/// Public native Grep adapter backed by the registry's shared hashline runtime.
pub struct GrepTool {
    runtime: Arc<HashlineRuntime>,
    budget: SearchBudget,
}

impl GrepTool {
    /// Construct a Grep adapter using a registry-owned shared runtime.
    ///
    /// # Parameters
    /// - `runtime`: Runtime shared by the registry's filesystem coding tools.
    ///
    /// # Returns
    /// A Grep adapter that records snapshots in `runtime` after rendering.
    #[must_use]
    pub(crate) fn with_runtime(runtime: Arc<HashlineRuntime>) -> Self {
        Self {
            runtime,
            budget: SearchBudget::DEFAULT,
        }
    }
}

impl Default for GrepTool {
    /// Construct a standalone Grep adapter with an isolated runtime.
    fn default() -> Self {
        Self {
            runtime: Arc::new(HashlineRuntime::new()),
            budget: SearchBudget::DEFAULT,
        }
    }
}

impl GrepTool {
    pub(crate) fn schema(&self) -> ToolSchema {
        closed_obj_schema(
            "grep",
            "Search file contents with a regex or literal pattern.",
            json!({
                "pattern": {
                    "type": "string",
                    "description": "Search pattern (regex unless literal is true). Uses Rust `regex` crate syntax: no look-around ((?=...), (?!...), (?<=...), (?<!...)) and no backreferences (\\1) are supported. Escape literal ( ) [ ] { } . + * ? | ^ $ with a backslash, or set literal: true to search for the exact text instead."
                },
                "path": {
                    "type": "string",
                    "description": "File or directory to search; defaults to the workdir"
                },
                "glob": {
                    "type": "string",
                    "maxLength": MAX_GLOB_BYTES,
                    "description": "File path filter, for example **/*.rs; a directory name matches files under that directory"
                },
                "ignoreCase": {
                    "type": "boolean",
                    "description": "Match without regard to letter case"
                },
                "literal": {
                    "type": "boolean",
                    "description": "Treat the pattern as literal text"
                },
                "context": {
                    "type": "integer",
                    "minimum": 0,
                    "maximum": 5,
                    "description": "Number of context lines around each match (0–5, default 0); values outside the range are clamped and the result says so"
                },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 200,
                    "description": "Maximum matched lines to return"
                }
            }),
            &["pattern"],
        )
    }

    pub(crate) async fn execute(
        &self,
        ctx: &ToolContext<'_, '_>,
        input: Value,
    ) -> Result<Value, ToolError> {
        check_cancel(ctx)?;
        reject_null_fields(&input)?;
        let input: GrepInput =
            serde_json::from_value(input).map_err(|error| ToolError::Input(error.to_string()))?;
        let (context, context_note) = clamp_context(input.context);
        let limit = validate_limit(input.limit)?;
        validate_glob_pattern(input.glob.as_deref())?;
        let ignore_case = input.ignore_case.unwrap_or(false);
        let literal = input.literal.unwrap_or(false);
        let expression = if literal {
            regex::escape(&input.pattern)
        } else {
            input.pattern.clone()
        };
        let matcher = RegexBuilder::new(&expression)
            .case_insensitive(ignore_case)
            .build()
            .map_err(|error| regex_input_error(literal, &error))?;

        let workdir = normalize(&absolutize(&ctx.workdir));
        let root = input
            .path
            .as_deref()
            .map_or_else(|| workdir.clone(), |path| resolve_file(&workdir, path));
        ctx.permission(Action::Grep, Resource::Glob(input.pattern.clone()))
            .await?;
        check_cancel(ctx)?;
        assert_external_search_target(ctx, &root).await?;
        check_cancel(ctx)?;

        let metadata = tokio::fs::metadata(&root).await.map_err(ToolError::Io)?;
        check_cancel(ctx)?;
        let is_directory = metadata.is_dir();

        let (search_root, explicit_file) = if is_directory {
            (root.clone(), None)
        } else if metadata.is_file() {
            let parent = root
                .parent()
                .map_or_else(|| PathBuf::from("/"), Path::to_path_buf);
            (parent, Some(root))
        } else {
            return Err(ToolError::Input(format!(
                "grep path is not a file or directory: {}",
                display_path(&root)
            )));
        };
        let ignore_base = if search_root.starts_with(&workdir) {
            workdir.clone()
        } else {
            search_root.clone()
        };
        let mut search = run_native_search(ctx, |authorize| SearchRequest {
            search_root: search_root.clone(),
            explicit_file,
            ignore_base,
            glob_base: search_root,
            glob: input.glob,
            matcher,
            limit,
            budget: self.budget,
            cancel: ctx.cancel.clone(),
            authorize,
        })
        .await?;
        check_cancel(ctx)?;

        // Lead the warnings so the shared count and byte caps never drop it.
        let stop_note = search
            .stopped
            .map(|stop| stop_notice(stop, search.searched_files, self.budget));
        if let Some(note) = &stop_note {
            search.warnings.insert(0, note.clone());
        }
        if let Some(note) = &context_note {
            search.warnings.insert(0, note.clone());
        }
        if search.total == 0 {
            return Ok(no_matches(
                &input.pattern,
                search.warnings,
                context_note.as_deref(),
                stop_note.as_deref(),
            ));
        }

        let mut output_parts = Vec::new();
        let mut output_bytes = 0usize;
        let mut display_bytes = 0usize;
        let mut groups = Vec::new();
        let mut rendered_files = 0usize;
        let mut rendered_matches = Vec::new();
        let mut warnings = search.warnings;
        let mut display_truncated = false;
        let mut pending_snapshots: VecDeque<(PathBuf, String)> = VecDeque::new();
        let mut pending_snapshot_bytes = 0usize;

        let matched_paths = search.matches.keys().cloned().collect::<Vec<_>>();
        let allowed = files_allowed(ctx, &matched_paths, !is_directory).await?;
        for ((path, match_lines), allowed) in search.matches.into_iter().zip(allowed) {
            check_cancel(ctx)?;
            if !allowed {
                continue;
            }
            let kind = match classify_file(&path).await {
                Ok(kind) => kind,
                Err(_) => continue,
            };
            if !matches!(kind, ReadFileKind::Text) {
                continue;
            }
            let loaded = match self
                .runtime
                .load_text_for_grep(&path, ctx.cancel.clone())
                .await
            {
                Ok(loaded) => loaded,
                Err(ReadRuntimeError::Cancelled) => return Err(ToolError::Cancelled),
                Err(ReadRuntimeError::Io(_)) => continue,
                Err(ReadRuntimeError::Hashline(error)) => {
                    return Err(ToolError::Input(error.diagnostic()));
                }
            };
            check_cancel(ctx)?;
            let valid_match_lines = match_lines
                .into_iter()
                .filter(|line| *line > 0 && *line <= loaded.total_lines)
                .collect::<Vec<_>>();
            if valid_match_lines.is_empty() {
                continue;
            }
            let ranges = merged_ranges(&valid_match_lines, context, loaded.total_lines);
            if ranges.is_empty() {
                continue;
            }
            let hashline =
                match self
                    .runtime
                    .format_hashline_ranges(&loaded.text, &ranges, &ctx.cancel)
                {
                    Ok(hashline) => hashline,
                    Err(ReadRuntimeError::Cancelled) => return Err(ToolError::Cancelled),
                    Err(ReadRuntimeError::Io(error)) => return Err(ToolError::Io(error)),
                    Err(ReadRuntimeError::Hashline(_)) => {
                        display_truncated = true;
                        push_bounded_warning(
                            &mut warnings,
                            format!(
                                "Skipping over-budget Grep display for {}",
                                display_path(&loaded.requested_path)
                            ),
                        );
                        continue;
                    }
                };
            let display = display_path_for(&loaded.requested_path, &workdir);
            let group_text = format!("{display}:\n{hashline}\n---");
            let group_separator = usize::from(!output_parts.is_empty());
            let mut summary_with_file = summary_text(
                search.total,
                rendered_files.saturating_add(1),
                search.truncated,
                limit,
            );
            summary_with_file.push_str(DISPLAY_TRUNCATION_NOTICE);
            if let Some(note) = &stop_note {
                summary_with_file.push(' ');
                summary_with_file.push_str(note);
            }
            if output_bytes
                .saturating_add(group_separator)
                .saturating_add(group_text.len())
                .saturating_add(1)
                .saturating_add(summary_with_file.len())
                > MAX_OUTPUT_BYTES
            {
                display_truncated = true;
                continue;
            }

            let (rows, rows_truncated) =
                display_rows(&loaded.text, &ranges, &valid_match_lines, &ctx.cancel)?;
            if rows_truncated {
                display_truncated = true;
            }
            let group_matches = rows
                .iter()
                .filter(|row| row["isMatch"].as_bool() == Some(true))
                .filter_map(|row| {
                    Some(json!({
                        "file": display.clone(),
                        "line": row["line"].as_u64()?,
                        "text": row["text"].as_str()?,
                    }))
                })
                .collect::<Vec<_>>();
            let group = json!({
                "path": display,
                "rows": rows,
            });
            let group_bytes = serde_json::to_vec(&group).map_err(ToolError::Json)?;
            if display_bytes.saturating_add(group_bytes.len()) > MAX_OUTPUT_BYTES {
                display_truncated = true;
                continue;
            }
            display_bytes = display_bytes.saturating_add(group_bytes.len());
            groups.push(group);
            output_bytes = output_bytes
                .saturating_add(group_separator)
                .saturating_add(group_text.len());
            output_parts.push(group_text);
            rendered_files += 1;
            rendered_matches.extend(group_matches);
            warnings.extend(loaded.warnings);
            let snapshot_bytes = loaded.text.len();
            if snapshot_bytes <= MAX_SNAPSHOT_BYTES {
                while pending_snapshots.len() >= MAX_SNAPSHOT_TARGETS
                    || pending_snapshot_bytes.saturating_add(snapshot_bytes) > MAX_SNAPSHOT_BYTES
                {
                    let Some((_, evicted)) = pending_snapshots.pop_front() else {
                        break;
                    };
                    pending_snapshot_bytes = pending_snapshot_bytes.saturating_sub(evicted.len());
                }
                pending_snapshot_bytes = pending_snapshot_bytes.saturating_add(snapshot_bytes);
                pending_snapshots.push_back((loaded.path, loaded.text));
            }
        }
        check_cancel(ctx)?;
        for (path, text) in pending_snapshots {
            self.runtime
                .remember_grep_snapshot(ctx.session, &workdir, &path, &text);
        }

        let mut summary = summary_text(search.total, rendered_files, search.truncated, limit);
        if display_truncated {
            summary.push_str(DISPLAY_TRUNCATION_NOTICE);
        }
        if let Some(note) = &stop_note {
            summary.push(' ');
            summary.push_str(note);
        }
        if let Some(note) = &context_note {
            summary.push_str(&format!(" ({note})"));
        }
        let output = if output_parts.is_empty() {
            summary
        } else {
            output_parts.push(summary);
            output_parts.join("\n")
        };
        let mut metadata = json!({
            "matches": search.total,
            "files": rendered_files,
            "truncated": search.truncated,
            "display": {
                "groups": groups,
            },
        });
        if display_truncated {
            metadata["displayTruncated"] = json!(true);
        }
        if stop_note.is_some() {
            metadata["incomplete"] = json!(true);
        }
        let warnings = bound_warnings(warnings);
        if !warnings.is_empty() {
            metadata["warnings"] = json!(warnings);
        }

        Ok(json!({
            "title": input.pattern,
            "output": output,
            "metadata": metadata,
            "matches": rendered_matches,
            "total": search.total,
        }))
    }
}

/// Reject JSON null for optional schema fields, which Serde's `Option` otherwise accepts.
fn reject_null_fields(input: &Value) -> Result<(), ToolError> {
    let Some(object) = input.as_object() else {
        return Ok(());
    };
    for field in ["path", "glob", "ignoreCase", "literal", "context", "limit"] {
        if object.get(field).is_some_and(Value::is_null) {
            return Err(ToolError::Input(format!("{field} must not be null")));
        }
    }
    Ok(())
}

/// Clamp the context argument into `0..=MAX_CONTEXT` (default 0); an
/// out-of-range request yields a note for the result instead of an error.
fn clamp_context(context: Option<i64>) -> (usize, Option<String>) {
    let requested = context.unwrap_or(0);
    let used =
        usize::try_from(requested.max(0)).map_or(MAX_CONTEXT, |value| value.min(MAX_CONTEXT));
    let in_range = usize::try_from(requested).is_ok_and(|value| value == used);
    let note = (!in_range).then(|| {
        format!("context clamped to {used}: requested {requested}, allowed 0–{MAX_CONTEXT}")
    });
    (used, note)
}

/// Validate the bounded match limit and apply the pinned default.
fn validate_limit(limit: Option<usize>) -> Result<usize, ToolError> {
    let limit = limit.unwrap_or(DEFAULT_LIMIT);
    if !(1..=MAX_LIMIT).contains(&limit) {
        return Err(ToolError::Input(format!(
            "limit must be between 1 and {MAX_LIMIT}"
        )));
    }
    Ok(limit)
}

/// Wrap a Rust `regex` compile failure with an actionable dialect hint.
///
/// The underlying `regex` crate error already names the offending construct
/// (with a `^^^` pointer); this appends the fix a model is most likely to
/// need — hya's grep does not support look-around or backreferences — and,
/// when the caller was not already using `literal`, points at that escape
/// hatch for exact-text searches.
fn regex_input_error(literal: bool, error: &regex::Error) -> ToolError {
    if literal {
        return ToolError::Input(error.to_string());
    }
    ToolError::Input(format!(
        "{error}\nhya's grep uses Rust `regex` crate syntax: look-around ((?=...), (?!...), \
(?<=...), (?<!...)) and backreferences (\\1) are not supported. Escape literal ( ) [ ] {{ }} . \
+ * ? | ^ $ with a backslash, or set \"literal\": true to search for the exact text instead."
    ))
}

/// Reject a caller-provided filename glob that exceeds the native matcher bound.
fn validate_glob_pattern(pattern: Option<&str>) -> Result<(), ToolError> {
    if pattern.is_some_and(|pattern| pattern.len() > MAX_GLOB_BYTES) {
        return Err(ToolError::Input(format!(
            "grep glob pattern exceeds {MAX_GLOB_BYTES} bytes"
        )));
    }
    Ok(())
}

/// Return the stable no-match result envelope, including bounded traversal warnings.
fn no_matches(
    pattern: &str,
    warnings: Vec<String>,
    context_note: Option<&str>,
    stop_note: Option<&str>,
) -> Value {
    let mut metadata = json!({
        "matches": 0,
        "files": 0,
        "truncated": false,
        "display": { "groups": [] },
    });
    if stop_note.is_some() {
        metadata["incomplete"] = json!(true);
    }
    let warnings = bound_warnings(warnings);
    if !warnings.is_empty() {
        metadata["warnings"] = json!(warnings);
    }
    let mut output = format!("No matches found for {pattern}.");
    if let Some(note) = stop_note {
        output.push(' ');
        output.push_str(note);
    }
    if let Some(note) = context_note {
        output.push_str(&format!(" ({note})"));
    }
    json!({
        "title": pattern,
        "output": output,
        "metadata": metadata,
        "matches": [],
        "total": 0,
    })
}

/// Build the package-compatible summary line.
fn summary_text(matches: usize, files: usize, truncated: bool, limit: usize) -> String {
    let match_word = if matches == 1 { "match" } else { "matches" };
    let file_word = if files == 1 { "file" } else { "files" };
    let suffix = if truncated {
        format!(" (truncated at {limit})")
    } else {
        String::new()
    };
    format!("{matches} {match_word} in {files} {file_word}.{suffix}")
}

/// Check the call cancellation token before any potentially expensive stage.
fn check_cancel(ctx: &ToolContext<'_, '_>) -> Result<(), ToolError> {
    if ctx.cancel.is_cancelled() {
        Err(ToolError::Cancelled)
    } else {
        Ok(())
    }
}

/// Wall-clock budget for one search worker; on expiry the partial result is returned.
const SEARCH_DEADLINE: Duration = Duration::from_secs(20);
/// Maximum candidate files one search examines before returning a partial result.
const MAX_SEARCHED_FILES: usize = 50_000;
/// Candidate files authorized together in one host permission round trip.
const AUTHORIZATION_BATCH: usize = 64;
/// Lines scanned between wall-clock deadline checks inside one file.
const DEADLINE_CHECK_LINES: usize = 1024;

/// Resource bounds for one search worker.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SearchBudget {
    /// Wall-clock time the worker may spend before returning partial results.
    deadline: Duration,
    /// Candidate files the worker may examine before returning partial results.
    max_files: usize,
}

impl SearchBudget {
    /// Production bounds applied to every model-initiated search.
    pub(crate) const DEFAULT: Self = Self {
        deadline: SEARCH_DEADLINE,
        max_files: MAX_SEARCHED_FILES,
    };
}

/// Paths submitted together for read authorization and the per-path decisions.
type AuthorizeRequest = (Vec<PathBuf>, oneshot::Sender<Vec<bool>>);

/// Native blocking-search request transferred to the worker thread.
struct SearchRequest {
    search_root: PathBuf,
    explicit_file: Option<PathBuf>,
    ignore_base: PathBuf,
    glob_base: PathBuf,
    glob: Option<String>,
    matcher: Regex,
    limit: usize,
    budget: SearchBudget,
    cancel: CancellationToken,
    authorize: mpsc::Sender<AuthorizeRequest>,
}

/// Search output retaining only the bounded match events and deterministic paths.
struct SearchResult {
    matches: BTreeMap<PathBuf, Vec<usize>>,
    total: usize,
    truncated: bool,
    warnings: Vec<String>,
    /// Candidate files examined, including files the host policy denied.
    searched_files: usize,
    /// Budget that ended the traversal before every candidate was examined.
    stopped: Option<SearchStop>,
}

impl SearchResult {
    /// Empty result for a new search.
    fn new() -> Self {
        Self {
            matches: BTreeMap::new(),
            total: 0,
            truncated: false,
            warnings: Vec::new(),
            searched_files: 0,
            stopped: None,
        }
    }
}

/// Budget that ended a search before it examined every candidate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SearchStop {
    /// The wall-clock deadline expired.
    Deadline,
    /// The candidate-file budget was exhausted.
    FileBudget,
}

/// Explain an early stop to the model, including how to avoid it.
fn stop_notice(stop: SearchStop, searched_files: usize, budget: SearchBudget) -> String {
    let file_word = if searched_files == 1 { "file" } else { "files" };
    let reason = match stop {
        SearchStop::Deadline => format!(
            "the {}s time limit",
            budget.deadline.as_secs_f64().ceil() as u64
        ),
        SearchStop::FileBudget => format!("the {}-file limit", budget.max_files),
    };
    format!(
        "Search stopped early at {reason} after examining {searched_files} {file_word}; \
results are incomplete and more matches may exist. Narrow `path` to a smaller directory \
or add a `glob` filter."
    )
}

/// Whether a traversal should keep visiting candidates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Flow {
    Continue,
    Stop,
}

/// Blocking worker failure that remains content-free at the Tool boundary.
enum SearchError {
    Cancelled,
    Io,
}

/// The bundle shares a limited set of blocking scan slots across calls.
static SCAN_SLOTS: LazyLock<Semaphore> = LazyLock::new(|| {
    let cpus = std::thread::available_parallelism().map_or(1, usize::from);
    Semaphore::new(cpus.min(8))
});

/// Decide whether the host's read policy allows each path.
///
/// Every path is checked as spelled and, when it resolves elsewhere, again at
/// its canonical location. Both stages are sent as one multi-effect host
/// request each; the host evaluates every effect independently, so each
/// decision equals that of a separate per-file check.
///
/// # Parameters
/// - `ctx`: Invocation whose authority evaluates the reads.
/// - `paths`: Candidate files.
/// - `explicit`: Whether the caller named this file directly, allowing a prompt.
///
/// # Returns
/// One decision per path in input order, or the first non-permission failure.
async fn files_allowed(
    ctx: &ToolContext<'_, '_>,
    paths: &[PathBuf],
    explicit: bool,
) -> Result<Vec<bool>, ToolError> {
    let mut allowed = vec![false; paths.len()];
    let first = ctx
        .check_permissions(
            Action::Read,
            paths
                .iter()
                .map(|path| Resource::Path(display_path(path)))
                .collect(),
            explicit,
        )
        .await?;
    let mut granted = Vec::new();
    for (index, decision) in first.into_iter().enumerate() {
        match decision {
            Ok(()) => granted.push(index),
            Err(ToolError::Permission(_)) => {}
            Err(error) => return Err(error),
        }
    }
    if granted.is_empty() {
        return Ok(allowed);
    }
    let lexical = granted
        .iter()
        .filter_map(|index| paths.get(*index).cloned())
        .collect::<Vec<_>>();
    let canonical = tokio::task::spawn_blocking(move || {
        lexical
            .iter()
            .map(|path| fs::canonicalize(path).ok())
            .collect::<Vec<_>>()
    })
    .await
    .map_err(|error| ToolError::Other(format!("grep permission worker failed: {error}")))?;
    let mut resolved = Vec::new();
    let mut resolved_index = Vec::new();
    for (index, canonical) in granted.into_iter().zip(canonical) {
        let Some(canonical) = canonical else {
            continue;
        };
        if paths.get(index) == Some(&canonical) {
            allowed[index] = true;
        } else {
            resolved_index.push(index);
            resolved.push(Resource::Path(display_path(&canonical)));
        }
    }
    let second = ctx
        .check_permissions(Action::Read, resolved, explicit)
        .await?;
    for (index, decision) in resolved_index.into_iter().zip(second) {
        match decision {
            Ok(()) => allowed[index] = true,
            Err(ToolError::Permission(_)) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(allowed)
}

/// A blocking scan requests permission before opening each batch of
/// candidates. The async side holds the scoped host context for the lifetime
/// of the worker.
async fn run_native_search(
    ctx: &ToolContext<'_, '_>,
    create_request: impl FnOnce(mpsc::Sender<AuthorizeRequest>) -> SearchRequest,
) -> Result<SearchResult, ToolError> {
    let permit = tokio::select! {
        _ = ctx.cancel.cancelled() => return Err(ToolError::Cancelled),
        permit = SCAN_SLOTS.acquire() => permit.map_err(|error| ToolError::Other(error.to_string()))?,
    };
    let (authorize, mut requests) = mpsc::channel(1);
    let request = create_request(authorize);
    let explicit = request.explicit_file.is_some();
    let mut worker = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        search_blocking(request)
    });
    loop {
        tokio::select! {
            _ = ctx.cancel.cancelled() => return Err(ToolError::Cancelled),
            result = &mut worker => return match result {
                Ok(Ok(result)) => Ok(result),
                Ok(Err(SearchError::Cancelled)) => Err(ToolError::Cancelled),
                Ok(Err(SearchError::Io)) => Err(ToolError::Other("grep worker failed while reading".into())),
                Err(error) => Err(ToolError::Other(format!("grep worker failed: {error}"))),
            },
            Some((paths, reply)) = requests.recv() => {
                let allowed = tokio::select! {
                    _ = ctx.cancel.cancelled() => return Err(ToolError::Cancelled),
                    allowed = files_allowed(ctx, &paths, explicit) => allowed?,
                };
                let _ = reply.send(allowed);
            }
        }
    }
}

/// Retain one matched line in the bounded lexical result set.
///
/// # Parameters
/// - `result`: Search state holding at most the caller's match limit.
/// - `path`: Candidate file path.
/// - `line`: One-based matched line number.
/// - `limit`: Positive validated match capacity.
///
/// # Returns
/// Nothing. Observing any extra match marks truncation; a lexically earlier
/// candidate replaces the current greatest retained row.
fn retain_lexical_match(result: &mut SearchResult, path: &Path, line: usize, limit: usize) {
    if result.total < limit {
        result.total = result.total.saturating_add(1);
        result
            .matches
            .entry(path.to_path_buf())
            .or_default()
            .push(line);
        return;
    }

    result.truncated = true;
    let Some((greatest_path, greatest_lines)) = result.matches.last_key_value() else {
        return;
    };
    let Some(&greatest_line) = greatest_lines.last() else {
        return;
    };
    if (path, line) >= (greatest_path.as_path(), greatest_line) {
        return;
    }
    let greatest_path = greatest_path.clone();
    let remove_path = if let Some(lines) = result.matches.get_mut(&greatest_path) {
        lines.pop();
        lines.is_empty()
    } else {
        false
    };
    if remove_path {
        result.matches.remove(&greatest_path);
    }
    result
        .matches
        .entry(path.to_path_buf())
        .or_default()
        .push(line);
}

/// Retain the lexical first `limit` matches, stopping as soon as they are final.
///
/// Directory entries are visited depth first in byte order of their names,
/// which is exactly `Path` ordering, and lines within a file in ascending
/// order. Matches therefore arrive in the same `(path, line)` order the result
/// set keeps, so the first match past `limit` proves truncation and nothing
/// later can displace a retained row. A wall-clock deadline and a candidate
/// file budget bound the walk; reaching either returns the matches found so far
/// with `stopped` set.
fn search_blocking(request: SearchRequest) -> Result<SearchResult, SearchError> {
    if request.cancel.is_cancelled() {
        return Err(SearchError::Cancelled);
    }
    let start = Instant::now();
    let mut walk = Walk {
        request: &request,
        result: SearchResult::new(),
        deadline: start.checked_add(request.budget.deadline),
    };
    let mut rules = IgnoreRules::from_ancestor(
        &request.ignore_base,
        &request.search_root,
        &request.cancel,
        &mut walk.result.warnings,
    )?;
    if let Some(path) = request.explicit_file.as_ref() {
        rules.load_directory(
            &request.search_root,
            &request.cancel,
            &mut walk.result.warnings,
        )?;
        if !(rules.matches_with_cancel(path, false, &request.cancel)?)
            && glob_allows(request.glob.as_deref(), path, &request.glob_base)
        {
            let mut pending = vec![path.clone()];
            walk.flush(&mut pending)?;
        }
    } else {
        walk.visit_directory(&request.search_root, &mut rules)?;
    }
    Ok(walk.result)
}

/// Mutable state of one blocking traversal.
struct Walk<'a> {
    request: &'a SearchRequest,
    result: SearchResult,
    /// `None` when the configured duration overflows the clock, i.e. no deadline.
    deadline: Option<Instant>,
}

impl Walk<'_> {
    /// Fail on cancellation and report whether a budget has ended the walk.
    fn checkpoint(&mut self) -> Result<Flow, SearchError> {
        if self.request.cancel.is_cancelled() {
            return Err(SearchError::Cancelled);
        }
        if self.result.stopped.is_some() || self.result.truncated {
            return Ok(Flow::Stop);
        }
        if self
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            self.result.stopped = Some(SearchStop::Deadline);
            return Ok(Flow::Stop);
        }
        Ok(Flow::Continue)
    }

    /// Recursively visit one directory's entries in lexical order.
    fn visit_directory(
        &mut self,
        directory: &Path,
        rules: &mut IgnoreRules,
    ) -> Result<Flow, SearchError> {
        if self.checkpoint()? == Flow::Stop {
            return Ok(Flow::Stop);
        }
        let request = self.request;
        let inherited_rule_count = rules.rules.len();
        rules.load_directory(directory, &request.cancel, &mut self.result.warnings)?;
        let Ok(read) = fs::read_dir(directory) else {
            rules.rules.truncate(inherited_rule_count);
            return Ok(Flow::Continue);
        };
        let mut entries = Vec::new();
        for entry in read {
            if self.checkpoint()? == Flow::Stop {
                rules.rules.truncate(inherited_rule_count);
                return Ok(Flow::Stop);
            }
            let Ok(entry) = entry else {
                continue;
            };
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            let name = entry.file_name();
            if name.to_string_lossy().starts_with('.') || file_type.is_symlink() {
                continue;
            }
            if file_type.is_dir() || file_type.is_file() {
                entries.push((name, file_type.is_dir()));
            }
        }
        entries.sort_unstable_by(|left, right| left.0.cmp(&right.0));

        let mut pending = Vec::new();
        let mut flow = Flow::Continue;
        for (name, is_directory) in entries {
            if self.checkpoint()? == Flow::Stop {
                flow = Flow::Stop;
                break;
            }
            let path = directory.join(name);
            if is_directory {
                // Earlier sibling files sort before everything under this directory.
                if self.flush(&mut pending)? == Flow::Stop {
                    flow = Flow::Stop;
                    break;
                }
                if rules.matches_with_cancel(&path, true, &request.cancel)? {
                    continue;
                }
                if self.visit_directory(&path, rules)? == Flow::Stop {
                    flow = Flow::Stop;
                    break;
                }
            } else if !(rules.matches_with_cancel(&path, false, &request.cancel)?)
                && glob_allows(request.glob.as_deref(), &path, &request.glob_base)
            {
                pending.push(path);
                if pending.len() >= AUTHORIZATION_BATCH && self.flush(&mut pending)? == Flow::Stop {
                    flow = Flow::Stop;
                    break;
                }
            }
        }
        if flow == Flow::Continue {
            flow = self.flush(&mut pending)?;
        }
        rules.rules.truncate(inherited_rule_count);
        Ok(flow)
    }

    /// Authorize and scan queued candidates in order within the file budget.
    fn flush(&mut self, pending: &mut Vec<PathBuf>) -> Result<Flow, SearchError> {
        if pending.is_empty() {
            return Ok(Flow::Continue);
        }
        if self.checkpoint()? == Flow::Stop {
            pending.clear();
            return Ok(Flow::Stop);
        }
        let remaining = self
            .request
            .budget
            .max_files
            .saturating_sub(self.result.searched_files);
        let over_budget = pending.len() > remaining;
        pending.truncate(remaining);
        let batch = std::mem::take(pending);
        let allowed = if batch.is_empty() {
            Vec::new()
        } else {
            self.authorize(batch.clone())?
        };
        for (path, allowed) in batch.iter().zip(allowed) {
            if self.checkpoint()? == Flow::Stop {
                return Ok(Flow::Stop);
            }
            self.result.searched_files = self.result.searched_files.saturating_add(1);
            if allowed {
                self.scan_file(path)?;
            }
        }
        if over_budget {
            self.result.stopped = Some(SearchStop::FileBudget);
            return Ok(Flow::Stop);
        }
        self.checkpoint()
    }

    /// Ask the async side for the host's read decision on each path.
    fn authorize(&self, paths: Vec<PathBuf>) -> Result<Vec<bool>, SearchError> {
        let (reply, decision) = oneshot::channel();
        if self
            .request
            .authorize
            .blocking_send((paths, reply))
            .is_err()
        {
            return Err(SearchError::Cancelled);
        }
        decision.blocking_recv().map_err(|_| SearchError::Cancelled)
    }

    /// Scan one authorized file using a reusable line buffer and bounded sample.
    fn scan_file(&mut self, path: &Path) -> Result<(), SearchError> {
        let request = self.request;
        if request.cancel.is_cancelled() {
            return Err(SearchError::Cancelled);
        }
        let mut sample_file = match File::open(path) {
            Ok(file) => file,
            Err(_) => return Ok(()),
        };
        let mut sample = [0_u8; 4096];
        let sample_len = match sample_file.read(&mut sample) {
            Ok(length) => length,
            Err(_) => return Ok(()),
        };
        if request.cancel.is_cancelled() {
            return Err(SearchError::Cancelled);
        }
        if is_binary(path, &sample[..sample_len]) {
            return Ok(());
        }
        let file = match File::open(path) {
            Ok(file) => file,
            Err(_) => return Ok(()),
        };
        let mut reader = BufReader::new(file);
        let mut line = Vec::new();
        let mut line_number = 0usize;
        let mut oversized_warning_emitted = false;
        loop {
            if line_number % DEADLINE_CHECK_LINES == DEADLINE_CHECK_LINES - 1
                && self.checkpoint()? == Flow::Stop
            {
                return Ok(());
            }
            let line_kind = match read_bounded_line(
                &mut reader,
                &mut line,
                MAX_GREP_LOGICAL_LINE_BYTES,
                &request.cancel,
            ) {
                Ok(line) => line,
                Err(SearchError::Cancelled) => return Err(SearchError::Cancelled),
                Err(SearchError::Io) => return Ok(()),
            };
            match line_kind {
                StreamLine::Eof => break,
                StreamLine::Oversized => {
                    line_number = line_number.saturating_add(1);
                    if !oversized_warning_emitted {
                        push_bounded_warning(
                            &mut self.result.warnings,
                            format!(
                                "Skipping oversized logical line in {} (limit {} bytes)",
                                display_path(path),
                                MAX_GREP_LOGICAL_LINE_BYTES
                            ),
                        );
                        oversized_warning_emitted = true;
                    }
                }
                StreamLine::Retained => {
                    line_number = line_number.saturating_add(1);
                    let text = String::from_utf8_lossy(&line);
                    let matched = request.matcher.is_match(&text);
                    if request.cancel.is_cancelled() {
                        return Err(SearchError::Cancelled);
                    }
                    if matched {
                        retain_lexical_match(&mut self.result, path, line_number, request.limit);
                        if self.result.truncated {
                            // Every later line and file sorts after the retained rows.
                            return Ok(());
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

/// One logical line returned by the bounded streaming reader.
enum StreamLine {
    /// No bytes remain in the input stream.
    Eof,
    /// A line whose content fits within the retained-byte budget.
    Retained,
    /// A line that was discarded through its delimiter after exceeding the budget.
    Oversized,
}

/// Read one CR/LF-delimited logical line without retaining over-budget bytes.
///
/// # Parameters
/// - `reader`: Buffered source to consume.
/// - `retained`: Reusable storage for the current line's content.
/// - `max_bytes`: Maximum content bytes retained for one line.
/// - `cancel`: Cooperative cancellation token checked for every buffer.
///
/// # Returns
/// The next line classification, or a cancellation/I/O worker error.
fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    retained: &mut Vec<u8>,
    max_bytes: usize,
    cancel: &CancellationToken,
) -> Result<StreamLine, SearchError> {
    retained.clear();
    let mut saw_bytes = false;
    let mut oversized = false;
    loop {
        if cancel.is_cancelled() {
            return Err(SearchError::Cancelled);
        }
        let buffer = reader.fill_buf().map_err(|_| SearchError::Io)?;
        if buffer.is_empty() {
            if !saw_bytes {
                return Ok(StreamLine::Eof);
            }
            return Ok(if oversized {
                StreamLine::Oversized
            } else {
                StreamLine::Retained
            });
        }

        let delimiter = buffer
            .iter()
            .position(|byte| matches!(*byte, b'\n' | b'\r'));
        let content_end = delimiter.unwrap_or(buffer.len());
        if delimiter.is_some() || content_end > 0 {
            saw_bytes = true;
        }
        if !oversized {
            if retained.len().saturating_add(content_end) <= max_bytes {
                retained.extend_from_slice(&buffer[..content_end]);
            } else {
                // Do not reserve or copy any bytes after the retained budget is crossed.
                oversized = true;
                retained.clear();
            }
        }

        let Some(delimiter) = delimiter else {
            let consumed = buffer.len();
            reader.consume(consumed);
            continue;
        };
        let delimiter_is_cr = buffer[delimiter] == b'\r';
        reader.consume(delimiter + 1);
        if delimiter_is_cr {
            if cancel.is_cancelled() {
                return Err(SearchError::Cancelled);
            }
            let next = reader.fill_buf().map_err(|_| SearchError::Io)?;
            if next.first() == Some(&b'\n') {
                reader.consume(1);
            }
        }
        return Ok(if oversized {
            StreamLine::Oversized
        } else {
            StreamLine::Retained
        });
    }
}
/// Return whether a sampled file should be excluded as binary data.
fn is_binary(path: &Path, bytes: &[u8]) -> bool {
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if matches!(
        extension.as_str(),
        "zip"
            | "tar"
            | "gz"
            | "exe"
            | "dll"
            | "so"
            | "class"
            | "jar"
            | "war"
            | "7z"
            | "doc"
            | "docx"
            | "xls"
            | "xlsx"
            | "ppt"
            | "pptx"
            | "odt"
            | "ods"
            | "odp"
            | "bin"
            | "dat"
            | "obj"
            | "o"
            | "a"
            | "lib"
            | "wasm"
            | "pyc"
            | "pyo"
    ) {
        return true;
    }
    if bytes.is_empty() || bytes.contains(&0) {
        return !bytes.is_empty() && bytes.contains(&0);
    }
    let non_printable = bytes
        .iter()
        .filter(|byte| **byte < 9 || (**byte > 13 && **byte < 32))
        .count();
    non_printable.saturating_mul(10) > bytes.len().saturating_mul(3)
}

/// Return whether a candidate passes an optional ripgrep-style glob filter.
fn glob_allows(pattern: Option<&str>, path: &Path, base: &Path) -> bool {
    let Some(pattern) = pattern else {
        return true;
    };
    let pattern = pattern.replace('\\', "/");
    let excluded = pattern.strip_prefix('!');
    let pattern = excluded.unwrap_or(&pattern);
    let relative = path
        .strip_prefix(base)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/");
    let directory_pattern = pattern.trim_end_matches('/');
    let directory_literal = !directory_pattern.is_empty()
        && !directory_pattern
            .chars()
            .any(|character| matches!(character, '*' | '?' | '['))
        && base.join(directory_pattern).is_dir();
    let pattern = if directory_literal {
        format!("{directory_pattern}/**")
    } else {
        pattern.to_string()
    };
    let candidate = if pattern.contains('/') {
        relative.as_str()
    } else {
        relative.rsplit('/').next().unwrap_or(relative.as_str())
    };
    let matched = wildcard_match(&pattern, candidate);
    if excluded.is_some() {
        !matched
    } else {
        matched
    }
}

/// Convert a loaded normalized file into merged context ranges.
fn merged_ranges(lines: &[usize], context: usize, total_lines: usize) -> Vec<(usize, usize)> {
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for &line in lines {
        let start = line.saturating_sub(context).max(1);
        let end = line.saturating_add(context).min(total_lines);
        if let Some(last) = ranges.last_mut()
            && start <= last.1.saturating_add(1)
        {
            last.1 = last.1.max(end);
        } else {
            ranges.push((start, end));
        }
    }
    ranges
}

/// Build bounded display rows while retaining match identity separately.
///
/// The source is scanned once and no all-lines pointer index is retained.
fn display_rows(
    text: &str,
    ranges: &[(usize, usize)],
    matches: &[usize],
    cancel: &CancellationToken,
) -> Result<(Vec<Value>, bool), ToolError> {
    let mut rows = Vec::new();
    let mut range_index = 0usize;
    for (index, text) in text.split('\n').enumerate() {
        if cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let line_number = index.saturating_add(1);
        while range_index < ranges.len() && line_number > ranges[range_index].1 {
            range_index += 1;
        }
        if range_index >= ranges.len() {
            break;
        }
        let (start, end) = ranges[range_index];
        if line_number < start || line_number > end {
            continue;
        }
        if rows.len() >= MAX_DISPLAY_ROWS {
            return Ok((rows, true));
        }
        rows.push(json!({
            "line": line_number,
            "text": text,
            "isMatch": matches.binary_search(&line_number).is_ok(),
        }));
    }
    Ok((rows, false))
}

/// Produce a slash-normalized path relative to the session workdir.
fn display_path_for(path: &Path, workdir: &Path) -> String {
    path.strip_prefix(workdir)
        .map_or_else(|_| display_path(path), display_path)
}

/// Bound warning count and bytes without changing warning order.
fn bound_warnings(warnings: Vec<String>) -> Vec<String> {
    let mut bounded = Vec::new();
    let mut bytes = 0usize;
    for warning in warnings {
        if bounded.len() >= MAX_WARNING_COUNT {
            break;
        }
        let remaining = MAX_WARNING_BYTES.saturating_sub(bytes);
        if remaining == 0 {
            break;
        }
        let warning = truncate_utf8(&warning, remaining);
        bytes = bytes.saturating_add(warning.len());
        bounded.push(warning);
    }
    bounded
}

/// Append one warning while enforcing the shared count and byte budgets.
fn push_bounded_warning(warnings: &mut Vec<String>, warning: String) {
    if warnings.len() >= MAX_WARNING_COUNT {
        return;
    }
    let used = warnings.iter().map(String::len).sum::<usize>();
    let remaining = MAX_WARNING_BYTES.saturating_sub(used);
    if remaining > 0 {
        warnings.push(truncate_utf8(&warning, remaining));
    }
}

/// Truncate text at a valid UTF-8 boundary.
fn truncate_utf8(text: &str, max_bytes: usize) -> String {
    let mut end = max_bytes.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

/// One parsed ignore rule with the directory that owns its pattern.
#[derive(Clone)]
struct IgnoreRule {
    base: PathBuf,
    pattern: String,
    directory: bool,
    negated: bool,
    anchored: bool,
}

/// Ordered gitignore and .ignore rules inherited by one traversal branch.
#[derive(Clone, Default)]
struct IgnoreRules {
    rules: Vec<IgnoreRule>,
}

impl IgnoreRules {
    /// Load ignore files from an ancestor through the parent of a search root.
    fn from_ancestor(
        ancestor: &Path,
        target: &Path,
        cancel: &CancellationToken,
        warnings: &mut Vec<String>,
    ) -> Result<Self, SearchError> {
        let mut rules = Self::default();
        if target.starts_with(ancestor) {
            let relative = target.strip_prefix(ancestor).unwrap_or(target);
            let mut components = relative.components().peekable();
            if components.peek().is_some() {
                rules.load_directory(ancestor, cancel, warnings)?;
                let mut directory = ancestor.to_path_buf();
                while let Some(component) = components.next() {
                    if cancel.is_cancelled() {
                        return Err(SearchError::Cancelled);
                    }
                    directory.push(component.as_os_str());
                    if components.peek().is_some() {
                        rules.load_directory(&directory, cancel, warnings)?;
                    }
                }
            }
        }
        Ok(rules)
    }

    /// Load the two native ignore filenames from one directory with bounded state.
    fn load_directory(
        &mut self,
        directory: &Path,
        cancel: &CancellationToken,
        warnings: &mut Vec<String>,
    ) -> Result<(), SearchError> {
        for name in [".gitignore", ".ignore"] {
            if cancel.is_cancelled() {
                return Err(SearchError::Cancelled);
            }
            let path = directory.join(name);
            let Ok(file) = File::open(&path) else {
                continue;
            };
            let mut reader = BufReader::new(file);
            let mut line_bytes = Vec::new();
            let mut parsed = Vec::new();
            let mut skip_source = false;
            loop {
                if cancel.is_cancelled() {
                    return Err(SearchError::Cancelled);
                }
                let line_kind = match read_bounded_line(
                    &mut reader,
                    &mut line_bytes,
                    MAX_IGNORE_LINE_BYTES,
                    cancel,
                ) {
                    Ok(line) => line,
                    Err(SearchError::Cancelled) => return Err(SearchError::Cancelled),
                    Err(SearchError::Io) => {
                        skip_source = true;
                        break;
                    }
                };
                match line_kind {
                    StreamLine::Eof => break,
                    StreamLine::Oversized => {
                        push_bounded_warning(
                            warnings,
                            format!(
                                "Skipping oversized ignore file {} (limit {} bytes per rule)",
                                display_path(&path),
                                MAX_IGNORE_LINE_BYTES
                            ),
                        );
                        skip_source = true;
                        break;
                    }
                    StreamLine::Retained => {
                        let Ok(line) = std::str::from_utf8(&line_bytes) else {
                            skip_source = true;
                            break;
                        };
                        if let Some(rule) = parse_ignore_rule(line, directory) {
                            if parsed.len() >= MAX_IGNORE_RULES {
                                push_bounded_warning(
                                    warnings,
                                    format!(
                                        "Skipping oversized ignore file {} (more than {} rules)",
                                        display_path(&path),
                                        MAX_IGNORE_RULES
                                    ),
                                );
                                skip_source = true;
                                break;
                            }
                            parsed.push(rule);
                        }
                    }
                }
            }
            if !skip_source {
                if self.rules.len().saturating_add(parsed.len()) > MAX_IGNORE_RULES {
                    push_bounded_warning(
                        warnings,
                        format!(
                            "Skipping oversized ignore file {} (more than {} inherited rules)",
                            display_path(&path),
                            MAX_IGNORE_RULES
                        ),
                    );
                } else {
                    self.rules.extend(parsed);
                }
            }
        }
        Ok(())
    }

    #[cfg(test)]
    /// Evaluate ordered ignore rules using last-match-wins negation.
    fn matches(&self, path: &Path, is_directory: bool) -> bool {
        let mut ignored = false;
        for rule in &self.rules {
            if rule.matches(path, is_directory) {
                ignored = !rule.negated;
            }
        }
        ignored
    }

    /// Evaluate inherited rules while checking cancellation between rules.
    fn matches_with_cancel(
        &self,
        path: &Path,
        is_directory: bool,
        cancel: &CancellationToken,
    ) -> Result<bool, SearchError> {
        let mut ignored = false;
        for rule in &self.rules {
            if cancel.is_cancelled() {
                return Err(SearchError::Cancelled);
            }
            if rule.matches(path, is_directory) {
                ignored = !rule.negated;
            }
        }
        Ok(ignored)
    }
}

impl IgnoreRule {
    /// Match one candidate path against this rule's relative scope.
    fn matches(&self, path: &Path, is_directory: bool) -> bool {
        let Ok(relative) = path.strip_prefix(&self.base) else {
            return false;
        };
        let relative = relative.to_string_lossy().replace('\\', "/");
        if relative.is_empty() {
            return false;
        }
        let pattern = self.pattern.trim_end_matches('/');
        if self.directory {
            let components = relative.split('/').collect::<Vec<_>>();
            if self.anchored || pattern.contains('/') {
                let end = if is_directory {
                    components.len()
                } else {
                    components.len().saturating_sub(1)
                };
                return (1..=end)
                    .any(|index| wildcard_match(pattern, &components[..index].join("/")));
            }
            let end = if is_directory {
                components.len()
            } else {
                components.len().saturating_sub(1)
            };
            return components[..end]
                .iter()
                .any(|component| wildcard_match(pattern, component));
        }
        if self.anchored || pattern.contains('/') {
            wildcard_match(pattern, &relative)
        } else {
            relative
                .rsplit('/')
                .next()
                .is_some_and(|name| wildcard_match(pattern, name))
        }
    }
}

/// Parse one gitignore rule while retaining significant escaped spaces.
fn parse_ignore_rule(line: &str, base: &Path) -> Option<IgnoreRule> {
    let line = trim_ignore_whitespace(line);
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let (negated, line) = if let Some(stripped) = line.strip_prefix('!') {
        (true, stripped)
    } else {
        (false, line)
    };
    if line.is_empty() {
        return None;
    }
    let anchored = line.starts_with('/');
    let directory = line.ends_with('/');
    let pattern = line
        .trim_start_matches('/')
        .trim_end_matches('/')
        .to_string();
    (!pattern.is_empty()).then_some(IgnoreRule {
        base: base.to_path_buf(),
        pattern,
        directory,
        negated,
        anchored,
    })
}

/// Remove only unescaped trailing spaces and tabs from an ignore rule.
fn trim_ignore_whitespace(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut end = bytes.len();
    while end > 0 && matches!(bytes[end - 1], b' ' | b'\t') {
        let mut backslashes = 0usize;
        let mut index = end - 1;
        while index > 0 && bytes[index - 1] == b'\\' {
            backslashes += 1;
            index -= 1;
        }
        if backslashes % 2 == 1 {
            break;
        }
        end -= 1;
    }
    &line[..end]
}

/// Match a slash-aware glob using the same `*`, `?`, class, and `**` rules for
/// user filename filters and ignore patterns.
pub(crate) fn wildcard_match(pattern: &str, value: &str) -> bool {
    let pattern = pattern.as_bytes();
    let value = value.as_bytes();
    let mut states = vec![false; value.len().saturating_add(1)];
    let mut next = vec![false; value.len().saturating_add(1)];
    states[0] = true;
    let mut pattern_index = 0usize;

    while pattern_index < pattern.len() {
        next.fill(false);
        if pattern.get(pattern_index..pattern_index.saturating_add(3)) == Some(b"**/") {
            let mut reachable = false;
            for value_index in 0..=value.len() {
                reachable |= states[value_index];
                next[value_index] |= states[value_index];
                if reachable && value.get(value_index) == Some(&b'/') {
                    next[value_index + 1] = true;
                }
            }
            pattern_index = pattern_index.saturating_add(3);
        } else if pattern.get(pattern_index..pattern_index.saturating_add(2)) == Some(b"**") {
            let mut reachable = false;
            for value_index in 0..=value.len() {
                reachable |= states[value_index];
                next[value_index] = reachable;
            }
            pattern_index = pattern_index.saturating_add(2);
        } else if pattern[pattern_index] == b'*' {
            let mut reachable = false;
            for value_index in 0..=value.len() {
                reachable |= states[value_index];
                next[value_index] = reachable;
                if value.get(value_index) == Some(&b'/') {
                    reachable = false;
                }
            }
            pattern_index = pattern_index.saturating_add(1);
        } else if let Some(literal) = escaped_literal(pattern, pattern_index) {
            for value_index in 0..value.len() {
                if states[value_index] && value[value_index] == literal {
                    next[value_index + 1] = true;
                }
            }
            pattern_index = pattern_index.saturating_add(2);
        } else if pattern[pattern_index] == b'?' {
            for value_index in 0..value.len() {
                if states[value_index] && value[value_index] != b'/' {
                    next[value_index + 1] = true;
                }
            }
            pattern_index = pattern_index.saturating_add(1);
        } else if let Some((_, next_pattern_index)) =
            bracket_class_matches(pattern, pattern_index, 0)
        {
            for value_index in 0..value.len() {
                if !states[value_index] || value[value_index] == b'/' {
                    continue;
                }
                if bracket_class_matches(pattern, pattern_index, value[value_index])
                    .is_some_and(|(matched, _)| matched)
                {
                    next[value_index + 1] = true;
                }
            }
            pattern_index = next_pattern_index;
        } else {
            let literal = pattern[pattern_index];
            for value_index in 0..value.len() {
                if states[value_index] && value[value_index] == literal {
                    next[value_index + 1] = true;
                }
            }
            pattern_index = pattern_index.saturating_add(1);
        }
        std::mem::swap(&mut states, &mut next);
    }

    states[value.len()]
}

/// Return one escaped literal byte from a glob pattern.
fn escaped_literal(pattern: &[u8], start: usize) -> Option<u8> {
    (pattern.get(start) == Some(&b'\\')).then(|| pattern.get(start + 1).copied())?
}

/// Parse one simple bracket class, including `!` and `^` negation.
fn bracket_class_matches(pattern: &[u8], start: usize, value: u8) -> Option<(bool, usize)> {
    if pattern.get(start) != Some(&b'[') || pattern.get(start + 1) == Some(&b']') {
        return None;
    }
    let mut index = start + 1;
    let negated = matches!(pattern.get(index), Some(b'!' | b'^'));
    if negated {
        index += 1;
    }
    let mut matched = false;
    while index < pattern.len() {
        if pattern[index] == b']' {
            return Some((if negated { !matched } else { matched }, index + 1));
        }
        if index + 2 < pattern.len() && pattern[index + 1] == b'-' && pattern[index + 2] != b']' {
            let (lower, upper) = if pattern[index] <= pattern[index + 2] {
                (pattern[index], pattern[index + 2])
            } else {
                (pattern[index + 2], pattern[index])
            };
            matched |= lower <= value && value <= upper;
            index += 3;
        } else {
            matched |= pattern[index] == value;
            index += 1;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lookaround_regex_error_names_construct_and_suggests_literal() {
        let pattern = r"foo(?!bar)";
        let Err(compile_error) = RegexBuilder::new(pattern).build() else {
            panic!("expected pattern with lookahead to fail to compile");
        };
        let message = regex_input_error(false, &compile_error).to_string();
        assert!(message.contains("look-around"), "{message}");
        assert!(message.contains("literal"), "{message}");
    }

    #[test]
    fn literal_mode_regex_error_omits_dialect_hint() {
        // The base `regex` crate diagnostic itself already names "look-around"
        // for this construct; what literal mode must omit is hya's own added
        // dialect guidance and its "set literal: true" suggestion (redundant
        // when the caller already used literal: true).
        let pattern = r"foo(?!bar)";
        let Err(compile_error) = RegexBuilder::new(pattern).build() else {
            panic!("expected pattern with lookahead to fail to compile");
        };
        let message = regex_input_error(true, &compile_error).to_string();
        assert!(!message.contains("hya's grep"), "{message}");
        assert!(!message.contains("backreferences"), "{message}");
    }

    #[test]
    fn literal_directory_glob_matches_descendants_and_file_literal_still_matches()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!(
            "hya-grep-glob-{}-{}",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        ));
        let directory = root.join("src");
        let nested_dir = directory.join("nested");
        let nested_file = nested_dir.join("main.rs");
        let literal_file = root.join("README.md");
        fs::create_dir_all(&nested_dir)?;
        fs::write(&nested_file, "match")?;
        fs::write(&literal_file, "match")?;

        assert!(glob_allows(Some("src"), &nested_file, &root));
        assert!(glob_allows(Some("README.md"), &literal_file, &root));

        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn globstar_matches_root_and_nested_files() {
        assert!(wildcard_match("**/*.rs", "main.rs"));
        assert!(wildcard_match("**/*.rs", "src/deep/main.rs"));
        assert!(!wildcard_match("**/*.rs", "src/main.txt"));
    }

    #[test]
    fn wildcard_tokens_keep_slash_escape_range_and_empty_semantics() {
        for (pattern, value, expected) in [
            ("", "", true),
            ("", "value", false),
            ("*", "", true),
            ("*", "a/b", false),
            ("a?c", "abc", true),
            ("a?c", "a/c", false),
            ("file-[0-9].txt", "file-7.txt", true),
            ("file-[!0-9].txt", "file-a.txt", true),
            ("file-[^0-9].txt", "file-7.txt", false),
            (r"literal\*name", "literal*name", true),
            ("**", "any/depth", true),
            ("root/**/file", "root/file", true),
            ("root/**/file", "root/a/b/file", true),
            ("a[b", "a[b", true),
        ] {
            assert_eq!(
                wildcard_match(pattern, value),
                expected,
                "pattern {pattern:?} against {value:?}"
            );
        }
    }

    #[test]
    fn match_retention_is_lexical_and_exact_limit_is_not_truncated() {
        let mut exact = SearchResult::new();
        retain_lexical_match(&mut exact, Path::new("b.txt"), 1, 2);
        retain_lexical_match(&mut exact, Path::new("a.txt"), 1, 2);
        assert_eq!(exact.total, 2);
        assert!(!exact.truncated);

        retain_lexical_match(&mut exact, Path::new("z.txt"), 1, 2);
        retain_lexical_match(&mut exact, Path::new("0.txt"), 1, 2);
        assert!(exact.truncated);
        assert_eq!(
            exact.matches.keys().cloned().collect::<Vec<_>>(),
            vec![PathBuf::from("0.txt"), PathBuf::from("a.txt")]
        );
    }

    #[test]
    fn ignore_rule_negation_is_last_match_wins() {
        let root = PathBuf::from("/tmp/root");
        let mut rules = IgnoreRules::default();
        rules.rules.push(IgnoreRule {
            base: root.clone(),
            pattern: "*.log".to_string(),
            directory: false,
            negated: false,
            anchored: false,
        });
        rules.rules.push(IgnoreRule {
            base: root.clone(),
            pattern: "important.log".to_string(),
            directory: false,
            negated: true,
            anchored: false,
        });
        assert!(rules.matches(&root.join("debug.log"), false));
        assert!(!rules.matches(&root.join("important.log"), false));
    }

    /// Synthetic tree root under the external-disk temp directory.
    fn tree(tag: &str) -> Result<(tempfile::TempDir, PathBuf), Box<dyn std::error::Error>> {
        let dir = tempfile::Builder::new()
            .prefix(&format!("hya-grep-{tag}-"))
            .tempdir()?;
        let root = fs::canonicalize(dir.path())?;
        Ok((dir, root))
    }

    /// Outcome of one blocking worker run with a scripted permission responder.
    struct WorkerRun {
        result: Result<SearchResult, SearchError>,
        authorized: Vec<PathBuf>,
        batches: usize,
    }

    /// Run the blocking worker against `root`, answering authorization batches
    /// from a responder thread that denies paths for which `deny` holds.
    fn run_worker(
        root: &Path,
        pattern: &str,
        limit: usize,
        budget: SearchBudget,
        cancel: CancellationToken,
        deny: impl Fn(&Path) -> bool + Send + 'static,
        cancel_on_first_batch: bool,
    ) -> WorkerRun {
        let (authorize, mut requests) = mpsc::channel::<AuthorizeRequest>(1);
        let responder_cancel = cancel.clone();
        let responder = std::thread::spawn(move || {
            let mut authorized = Vec::new();
            let mut batches = 0usize;
            while let Some((paths, reply)) = requests.blocking_recv() {
                batches += 1;
                if cancel_on_first_batch {
                    responder_cancel.cancel();
                }
                let decisions = paths.iter().map(|path| !deny(path)).collect();
                authorized.extend(paths);
                let _ = reply.send(decisions);
            }
            (authorized, batches)
        });
        let result = search_blocking(SearchRequest {
            search_root: root.to_path_buf(),
            explicit_file: None,
            ignore_base: root.to_path_buf(),
            glob_base: root.to_path_buf(),
            glob: None,
            matcher: Regex::new(pattern).unwrap_or_else(|error| panic!("{error}")),
            limit,
            budget,
            cancel,
            authorize,
        });
        let (authorized, batches) = responder
            .join()
            .unwrap_or_else(|_| panic!("responder thread panicked"));
        WorkerRun {
            result,
            authorized,
            batches,
        }
    }

    fn flatten(result: &SearchResult) -> Vec<(PathBuf, usize)> {
        result
            .matches
            .iter()
            .flat_map(|(path, lines)| lines.iter().map(move |line| (path.clone(), *line)))
            .collect()
    }

    fn ok(run: WorkerRun) -> (SearchResult, Vec<PathBuf>, usize) {
        match run.result {
            Ok(result) => (result, run.authorized, run.batches),
            Err(SearchError::Cancelled) => panic!("search cancelled"),
            Err(SearchError::Io) => panic!("search failed"),
        }
    }

    const UNLIMITED: SearchBudget = SearchBudget {
        deadline: Duration::from_secs(3600),
        max_files: usize::MAX,
    };

    /// 40 directories of 50 files, each file holding two matches, created in
    /// reverse order so directory iteration order is unlikely to be lexical.
    fn large_tree(root: &Path) -> Result<usize, Box<dyn std::error::Error>> {
        let mut files = 0;
        for directory in (0..40).rev() {
            let directory = root.join(format!("d{directory:02}"));
            fs::create_dir_all(&directory)?;
            for file in (0..50).rev() {
                fs::write(
                    directory.join(format!("f{file:02}.txt")),
                    "x\nneedle one\ny\nneedle two\n",
                )?;
                files += 1;
            }
        }
        Ok(files)
    }

    #[test]
    fn sorted_walk_stops_after_first_match_past_limit() -> Result<(), Box<dyn std::error::Error>> {
        let (_dir, root) = tree("early")?;
        let files = large_tree(&root)?;
        let (result, authorized, batches) = ok(run_worker(
            &root,
            "needle",
            10,
            UNLIMITED,
            CancellationToken::new(),
            |_| false,
            false,
        ));
        assert_eq!(result.total, 10);
        assert!(result.truncated);
        assert_eq!(result.stopped, None);
        // Ten matches fill five files; the sixth proves truncation.
        assert_eq!(result.searched_files, 6);
        assert_eq!(batches, 1, "only the first directory's batch is authorized");
        assert!(authorized.len() <= AUTHORIZATION_BATCH && authorized.len() < files);
        let expected = (0..5)
            .flat_map(|file| {
                let path = root.join("d00").join(format!("f{file:02}.txt"));
                [(path.clone(), 2), (path, 4)]
            })
            .collect::<Vec<_>>();
        assert_eq!(flatten(&result), expected);
        Ok(())
    }

    #[test]
    fn early_stop_keeps_the_exhaustive_lexical_prefix() -> Result<(), Box<dyn std::error::Error>> {
        let (_dir, root) = tree("lexical")?;
        // Names whose byte order differs from whole-path string order.
        for directory in ["a", "a-b", "a.d", "B", "b", "a0"] {
            fs::create_dir_all(root.join(directory).join("z"))?;
            fs::write(root.join(directory).join("m.txt"), "hit\nhit\n")?;
            fs::write(root.join(directory).join("z").join("n.txt"), "hit\n")?;
        }
        for file in ["a.txt", "a-b.txt", "a", "A.txt", "_x.txt", "~x.txt"] {
            if !root.join(file).exists() {
                fs::write(root.join(file), "hit\n")?;
            }
        }
        let (all, _, _) = ok(run_worker(
            &root,
            "hit",
            MAX_LIMIT,
            UNLIMITED,
            CancellationToken::new(),
            |_| false,
            false,
        ));
        assert!(!all.truncated);
        let exhaustive = flatten(&all);
        assert!(exhaustive.len() > 12);
        for limit in 1..exhaustive.len() {
            let (bounded, _, _) = ok(run_worker(
                &root,
                "hit",
                limit,
                UNLIMITED,
                CancellationToken::new(),
                |_| false,
                false,
            ));
            assert!(bounded.truncated, "limit {limit}");
            assert_eq!(bounded.total, limit);
            assert_eq!(flatten(&bounded), exhaustive[..limit], "limit {limit}");
        }
        Ok(())
    }

    #[test]
    fn file_budget_returns_the_lexical_prefix_and_marks_the_stop()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_dir, root) = tree("budget")?;
        large_tree(&root)?;
        let budget = SearchBudget {
            deadline: Duration::from_secs(3600),
            max_files: 75,
        };
        let (result, authorized, _) = ok(run_worker(
            &root,
            "needle one",
            MAX_LIMIT,
            budget,
            CancellationToken::new(),
            |_| false,
            false,
        ));
        assert_eq!(result.stopped, Some(SearchStop::FileBudget));
        assert_eq!(result.searched_files, 75);
        assert_eq!(
            authorized.len(),
            75,
            "no file past the budget is authorized"
        );
        assert_eq!(result.total, 75);
        assert!(!result.truncated);
        let last = result.matches.keys().last().cloned();
        assert_eq!(last, Some(root.join("d01").join("f24.txt")));

        // An exact fit is a complete search, not a budget stop.
        let (small, _) = tree("budget-exact")?;
        let small_root = fs::canonicalize(small.path())?;
        for file in 0..3 {
            fs::write(small_root.join(format!("{file}.txt")), "needle\n")?;
        }
        let exact = SearchBudget {
            deadline: Duration::from_secs(3600),
            max_files: 3,
        };
        let (complete, _, _) = ok(run_worker(
            &small_root,
            "needle",
            MAX_LIMIT,
            exact,
            CancellationToken::new(),
            |_| false,
            false,
        ));
        assert_eq!(complete.stopped, None);
        assert_eq!(complete.total, 3);
        Ok(())
    }

    #[test]
    fn expired_deadline_returns_partial_results_instead_of_an_error()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_dir, root) = tree("deadline")?;
        large_tree(&root)?;
        let (result, authorized, _) = ok(run_worker(
            &root,
            "needle",
            MAX_LIMIT,
            SearchBudget {
                deadline: Duration::ZERO,
                max_files: usize::MAX,
            },
            CancellationToken::new(),
            |_| false,
            false,
        ));
        assert_eq!(result.stopped, Some(SearchStop::Deadline));
        assert_eq!(result.total, 0);
        assert!(authorized.is_empty());
        Ok(())
    }

    #[test]
    fn denied_files_are_never_scanned_and_do_not_consume_the_limit()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_dir, root) = tree("deny")?;
        for file in 0..300 {
            let name = if file % 3 == 0 {
                format!("f{file:03}-secret.txt")
            } else {
                format!("f{file:03}.txt")
            };
            fs::write(root.join(name), "needle\n")?;
        }
        let (result, authorized, batches) = ok(run_worker(
            &root,
            "needle",
            20,
            UNLIMITED,
            CancellationToken::new(),
            |path| path.to_string_lossy().contains("secret"),
            false,
        ));
        assert!(result.truncated);
        assert_eq!(result.total, 20);
        assert!(
            result
                .matches
                .keys()
                .all(|path| !path.to_string_lossy().contains("secret"))
        );
        let expected = (0..300)
            .filter(|file| file % 3 != 0)
            .take(20)
            .map(|file| (root.join(format!("f{file:03}.txt")), 1))
            .collect::<Vec<_>>();
        assert_eq!(flatten(&result), expected);
        assert_eq!(batches, 1);
        assert_eq!(authorized.len(), AUTHORIZATION_BATCH);
        Ok(())
    }

    #[test]
    fn nested_repository_ignore_files_skip_their_build_directories()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_dir, root) = tree("nested-ignore")?;
        for repo in ["repo-a", "copies/repo-b"] {
            let repo = root.join(repo);
            fs::create_dir_all(repo.join("src"))?;
            fs::create_dir_all(repo.join("target").join("debug"))?;
            fs::create_dir_all(repo.join("web").join("node_modules").join("pkg"))?;
            fs::write(repo.join(".gitignore"), "/target\nnode_modules/\n")?;
            fs::write(repo.join("src").join("lib.rs"), "needle\n")?;
            fs::write(repo.join("target").join("debug").join("out.rs"), "needle\n")?;
            fs::write(
                repo.join("web")
                    .join("node_modules")
                    .join("pkg")
                    .join("i.js"),
                "needle\n",
            )?;
        }
        let (result, authorized, _) = ok(run_worker(
            &root,
            "needle",
            MAX_LIMIT,
            UNLIMITED,
            CancellationToken::new(),
            |_| false,
            false,
        ));
        assert_eq!(
            result.matches.keys().cloned().collect::<Vec<_>>(),
            vec![
                root.join("copies/repo-b/src/lib.rs"),
                root.join("repo-a/src/lib.rs"),
            ]
        );
        assert_eq!(authorized.len(), 2, "ignored files are never authorized");
        Ok(())
    }

    #[test]
    fn cancellation_during_authorization_ends_the_walk() -> Result<(), Box<dyn std::error::Error>> {
        let (_dir, root) = tree("cancel")?;
        large_tree(&root)?;
        let run = run_worker(
            &root,
            "nomatch",
            MAX_LIMIT,
            UNLIMITED,
            CancellationToken::new(),
            |_| false,
            true,
        );
        assert!(matches!(run.result, Err(SearchError::Cancelled)));
        assert_eq!(run.batches, 1);
        Ok(())
    }

    /// Run the Grep tool with a test budget against a permissive policy.
    async fn execute_with_budget(
        root: &Path,
        budget: SearchBudget,
        input: Value,
    ) -> Result<Value, ToolError> {
        use hya_bundle_native_v3::testing::{Rule, TestToolContext};
        let fixture = TestToolContext::new(
            "hya/hashline",
            root.to_path_buf(),
            vec![
                Rule::allow(Action::Grep, "*"),
                Rule::allow(Action::Read, "*"),
            ],
        );
        let host = fixture.host.context();
        let ctx = fixture.bind(&host);
        let tool = GrepTool {
            runtime: Arc::new(HashlineRuntime::new()),
            budget,
        };
        tool.execute(&ctx, input).await
    }

    #[tokio::test]
    async fn budget_stop_warns_first_even_when_warnings_are_saturated()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_dir, root) = tree("warn")?;
        // Each oversized ignore rule adds a traversal warning before any file is searched.
        let oversized_rule = "x".repeat(MAX_IGNORE_LINE_BYTES + 1);
        for directory in 0..(MAX_WARNING_COUNT + 4) {
            let directory = root.join(format!("d{directory:02}"));
            fs::create_dir_all(&directory)?;
            fs::write(directory.join(".gitignore"), &oversized_rule)?;
            fs::write(directory.join("a.txt"), "needle\n")?;
            fs::write(directory.join("b.txt"), "needle\n")?;
        }
        let budget = SearchBudget {
            deadline: Duration::from_secs(3600),
            max_files: 30,
        };
        let result = execute_with_budget(&root, budget, json!({ "pattern": "needle" })).await?;
        assert_eq!(result["total"], 30);
        assert_eq!(result["metadata"]["incomplete"], true);
        assert_eq!(result["metadata"]["truncated"], false);
        let warnings = result["metadata"]["warnings"]
            .as_array()
            .unwrap_or_else(|| panic!("missing warnings: {result}"));
        assert_eq!(warnings.len(), MAX_WARNING_COUNT);
        let first = warnings[0].as_str().unwrap_or_default();
        assert!(
            first.starts_with("Search stopped early at the 30-file limit"),
            "{first}"
        );
        assert!(first.contains("Narrow `path`"), "{first}");
        let output = result["output"].as_str().unwrap_or_default();
        assert!(output.contains("30 matches in 30 files."), "{output}");
        assert!(output.contains("results are incomplete"), "{output}");

        let none = execute_with_budget(
            &root,
            SearchBudget {
                deadline: Duration::ZERO,
                max_files: usize::MAX,
            },
            json!({ "pattern": "needle", "context": 9 }),
        )
        .await?;
        assert_eq!(none["total"], 0);
        assert_eq!(none["metadata"]["incomplete"], true);
        let output = none["output"].as_str().unwrap_or_default();
        assert!(
            output.starts_with(
                "No matches found for needle. Search stopped early at the 0s time limit"
            ),
            "{output}"
        );
        assert!(
            output.ends_with("(context clamped to 5: requested 9, allowed 0–5)"),
            "{output}"
        );
        Ok(())
    }
}
