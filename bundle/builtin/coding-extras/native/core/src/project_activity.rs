//! Read-only activity query for sessions sharing a Project.
use std::collections::{HashMap, HashSet};

use hya_bundle_native_v3::ToolContext;
use hya_bundle_native_v3::obj_schema;
use hya_bus::ToolError;
use hya_bus::ToolSchema;
use hya_bus::dispatch::host::{session_store, turn_runner};
use hya_bus::wire::{self as w, host as h};
use hya_bus::{CallContext, CallError, Packet, now_millis};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// How far back the query looks without `since_ms`.
const DEFAULT_WINDOW_MS: i64 = 2 * 60 * 60 * 1000;
/// Parent links followed to find a session's lineage root.
const MAX_LINEAGE_DEPTH: usize = 64;

/// Read-only activity query tool for sessions sharing a Project.
pub(crate) struct ProjectActivityTool;

#[derive(Deserialize, Default)]
struct Input {
    since_ms: Option<i64>,
    limit: Option<usize>,
    #[serde(default)]
    include_self: bool,
}

#[derive(Serialize)]
struct ActivitySession {
    id: String,
    agent: String,
    title: String,
    status: &'static str,
    last_activity_ms: i64,
    workdir: String,
    parent: Option<String>,
    lineage_root: String,
    relation: &'static str,
}

#[derive(Serialize)]
struct ActivityFile {
    path: String,
    session: String,
    last_changed_ms: i64,
    change_kind: &'static str,
}

impl ProjectActivityTool {
    pub(crate) fn schema(&self) -> ToolSchema {
        obj_schema(
            "project_activity",
            "Show recent sessions and changed files in the caller's Project. Busy/idle is daemon-local live state.",
            json!({
                "since_ms": {"type":"integer", "description":"Unix epoch milliseconds; defaults to the last two hours"},
                "limit": {"type":"integer", "minimum":1, "maximum":200, "default":50},
                "include_self": {"type":"boolean", "default":false}
            }),
            &[],
        )
    }

    pub(crate) async fn execute(
        &self,
        ctx: &ToolContext<'_, '_>,
        input: Value,
    ) -> Result<Value, ToolError> {
        let input: Input =
            serde_json::from_value(input).map_err(|e| ToolError::Input(e.to_string()))?;
        let caller = ctx
            .session
            .ok_or_else(|| ToolError::Other("project activity needs a session".into()))?;
        activity(ctx.host, &caller.to_string(), input)
            .await
            .map_err(|error| ToolError::Other(error.to_string()))
    }
}

async fn activity(host: &CallContext<'_>, caller: &str, input: Input) -> Result<Value, CallError> {
    let caller_meta = session_metadata(host, caller).await?;
    let caller_parent = caller_meta.as_ref().and_then(|meta| meta.parent.clone());
    let Some(project) = caller_meta.as_ref().and_then(|meta| meta.project.clone()) else {
        return Ok(output(
            &[],
            &[],
            "This session has no Project; activity is empty.",
        ));
    };
    let mut meta_cache: HashMap<String, Option<h::SessionSummary>> = HashMap::new();
    meta_cache.insert(caller.to_owned(), caller_meta);
    let mut root_cache: HashMap<String, String> = HashMap::new();

    let since = input
        .since_ms
        .unwrap_or_else(|| now_millis().saturating_sub(DEFAULT_WINDOW_MS));
    let limit = input.limit.unwrap_or(50).clamp(1, 200);
    let exclude = (!input.include_self).then_some(caller);
    let mut query = h::ProjectChangesRequest {
        project,
        since_millis: since,
        limit: limit as u32,
        exclude_session: exclude.map(str::to_owned),
        page: None,
    };
    let mut changes = h::ProjectChangesResponse::default();
    loop {
        let page = host
            .host()
            .call(session_store::PROJECT_CHANGES, Packet::new(query.clone()))
            .await?
            .message;
        changes.sessions.extend(page.sessions);
        changes.files.extend(page.files);
        if page.next_cursor.is_empty() {
            break;
        }
        query.page = Some(w::Page {
            cursor: page.next_cursor,
            limit: limit as u32,
        });
    }
    let mut sessions = Vec::with_capacity(changes.sessions.len());
    for row in changes.sessions {
        let meta = cached_meta(host, &row.session, &mut meta_cache).await?;
        let parent = meta.as_ref().and_then(|meta| meta.parent.clone());
        let agent = meta
            .as_ref()
            .and_then(|meta| meta.agent.as_ref())
            .map_or_else(|| "unknown".to_string(), ToString::to_string);
        let title = meta
            .as_ref()
            .and_then(|meta| meta.title.clone())
            .unwrap_or_default();
        let workdir = meta
            .as_ref()
            .and_then(|meta| meta.workdir.as_deref())
            .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
            .unwrap_or_default();
        let relation = if row.session == caller {
            "self"
        } else if caller_parent.as_deref() == Some(row.session.as_str()) {
            "parent"
        } else if parent.as_deref() == Some(caller) {
            "child"
        } else if parent.is_some() && parent == caller_parent {
            "sibling"
        } else {
            "unrelated"
        };
        let busy = host
            .host()
            .call(
                turn_runner::TURN_STATUS,
                Packet::new(w::SessionRef {
                    session: row.session.clone(),
                }),
            )
            .await?
            .message
            .state()
            == h::TurnState::Running;
        let root = lineage_root(
            host,
            &row.session,
            parent.clone(),
            &mut meta_cache,
            &mut root_cache,
        )
        .await?
        .to_string();
        sessions.push(ActivitySession {
            id: row.session.to_string(),
            agent,
            title,
            status: if busy { "busy" } else { "idle" },
            last_activity_ms: row.updated_millis,
            workdir,
            parent,
            lineage_root: root,
            relation,
        });
    }
    let files: Vec<ActivityFile> = changes
        .files
        .into_iter()
        .map(|file| ActivityFile {
            path: String::from_utf8_lossy(&file.path).into_owned(),
            session: file.session.to_string(),
            last_changed_ms: file.changed_millis,
            change_kind: if file.created { "created" } else { "changed" },
        })
        .collect();
    Ok(output(
        &sessions,
        &files,
        "busy/idle reflects this daemon's live turn state.",
    ))
}

async fn cached_meta<'a>(
    host: &CallContext<'_>,
    session: &str,
    cache: &'a mut HashMap<String, Option<h::SessionSummary>>,
) -> Result<&'a Option<h::SessionSummary>, CallError> {
    if let std::collections::hash_map::Entry::Vacant(entry) = cache.entry(session.to_owned()) {
        let loaded = session_metadata(host, session).await?;
        entry.insert(loaded);
    }
    Ok(cache.get(session).unwrap_or(&None))
}

fn output(sessions: &[ActivitySession], files: &[ActivityFile], note: &str) -> Value {
    json!({
        "title": "Project activity",
        "sessions": sessions,
        "files": files,
        "note": note,
    })
}

/// The session `MAX_LINEAGE_DEPTH` parent links up from `session` at most,
/// stopping at the first one without a parent, memoizing visited sessions so
/// shared ancestors are read at most once.
async fn lineage_root(
    host: &CallContext<'_>,
    session: &str,
    initial_parent: Option<String>,
    meta_cache: &mut HashMap<String, Option<h::SessionSummary>>,
    root_cache: &mut HashMap<String, String>,
) -> Result<String, CallError> {
    if let Some(root) = root_cache.get(session) {
        return Ok(root.clone());
    }
    let mut current = session.to_owned();
    let mut parent = initial_parent;
    let mut visited_order = vec![current.clone()];
    let mut seen = HashSet::from([current.clone()]);
    let mut resolved_exact = false;

    for _ in 0..MAX_LINEAGE_DEPTH {
        let Some(next) = parent else {
            resolved_exact = true;
            break;
        };
        if let Some(known_root) = root_cache.get(&next) {
            current = known_root.clone();
            resolved_exact = true;
            break;
        }
        if !seen.insert(next.clone()) {
            break;
        }
        current = next;
        visited_order.push(current.clone());
        parent = cached_meta(host, &current, meta_cache)
            .await?
            .as_ref()
            .and_then(|meta| meta.parent.clone());
    }

    if resolved_exact {
        for node in visited_order {
            root_cache.insert(node, current.clone());
        }
    }
    Ok(current)
}

async fn session_metadata(
    host: &CallContext<'_>,
    session: &str,
) -> Result<Option<h::SessionSummary>, CallError> {
    Ok(host
        .host()
        .call(
            session_store::SESSION_METADATA,
            Packet::new(w::SessionRef {
                session: session.into(),
            }),
        )
        .await?
        .message
        .metadata)
}
