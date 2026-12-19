use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::git::{is_inside_work_tree_async, run_async};
use crate::{ApiRequest, WorkspaceError};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct WriteRequest {
    directory: String,
    name: String,
    // These fields were accepted by the original API; the path identifies
    // the worktree, and create always branches from HEAD.
    #[serde(rename = "branch")]
    _branch: String,
    #[serde(rename = "worktree")]
    _worktree: String,
}

pub(super) fn parse_request(
    request: &ApiRequest,
) -> Result<(WriteRequest, Option<String>), WorkspaceError> {
    let body = if request.body.is_null() {
        WriteRequest::default()
    } else {
        serde_json::from_value(request.body.clone())
            .map_err(|error| WorkspaceError::InvalidInput(error.to_string()))?
    };
    let body_dir = (!body.directory.trim().is_empty()).then(|| body.directory.clone());
    let query_dir = request
        .query
        .get("directory")
        .filter(|value| !value.trim().is_empty())
        .cloned();
    let directory = match request.api.as_str() {
        "create-worktree" | "reset-worktree" | "delete-worktree" => body_dir.or(query_dir),
        _ => query_dir.or(body_dir),
    };
    Ok((body, directory))
}

pub(super) async fn call(
    request: &ApiRequest,
    source: &Path,
    body: WriteRequest,
) -> Result<Value, WorkspaceError> {
    let value = match request.api.as_str() {
        "list-worktrees" => {
            let worktrees = infos(source).await?;
            json!({ "worktrees": worktrees })
        }
        "create-worktree" => {
            let name = (!body.name.is_empty()).then_some(body.name.as_str());
            create(source, name).await?
        }
        "delete-worktree" => {
            let id = request
                .path_params
                .get("worktree")
                .map(String::as_str)
                .unwrap_or_default();
            remove(source, id).await?;
            json!({})
        }
        "reset-worktree" => {
            let id = request
                .path_params
                .get("worktree")
                .map(String::as_str)
                .unwrap_or_default();
            reset(source, id).await?
        }
        _ => unreachable!("the BundleApi router selects a declared worktree endpoint"),
    };
    Ok(value)
}

fn worktree(path: &str, branch: Option<&str>, head: Option<&str>) -> Value {
    json!({
        "id": path,
        "path": path,
        "branch": branch.unwrap_or_default(),
        "head": head.unwrap_or_default(),
    })
}

struct Entry {
    path: String,
    head: Option<String>,
    branch: Option<String>,
}

async fn infos(source: &Path) -> Result<Vec<Value>, WorkspaceError> {
    if !is_inside_work_tree_async(source).await {
        return Ok(Vec::new());
    }
    let primary = canonical_text(source);
    Ok(entries(source)
        .await?
        .into_iter()
        .filter(|entry| {
            let path = PathBuf::from(&entry.path);
            canonical_text(&path) != primary
        })
        .map(|entry| {
            let branch = entry.branch.as_deref().and_then(branch_name);
            worktree(&entry.path, branch.as_deref(), entry.head.as_deref())
        })
        .collect())
}

async fn create(source: &Path, requested: Option<&str>) -> Result<Value, WorkspaceError> {
    ensure_git_source(source).await?;
    let slug = requested.map_or_else(fallback_name, |name| {
        let slug = slugify(name);
        if slug.is_empty() {
            fallback_name()
        } else {
            slug
        }
    });
    let directory = worktree_root(source).join(&slug);
    if directory.exists() {
        return Err(WorkspaceError::InvalidInput(format!(
            "Worktree destination already exists: {}",
            directory.to_string_lossy()
        )));
    }
    if let Some(parent) = directory.parent() {
        std::fs::create_dir_all(parent).map_err(|e| {
            WorkspaceError::Internal(format!(
                "Worktree directory unavailable: {} ({e})",
                parent.to_string_lossy()
            ))
        })?;
    }
    let branch = format!("compat/{slug}");
    let directory_text = directory.to_string_lossy().into_owned();
    run_git(
        source,
        &[
            "worktree",
            "add",
            "-b",
            &branch,
            "--",
            &directory_text,
            "HEAD",
        ],
    )
    .await?;
    let head = run_git(Path::new(&directory_text), &["rev-parse", "HEAD"])
        .await
        .ok()
        .map(|s| s.trim().to_string());
    Ok(worktree(&directory_text, Some(&branch), head.as_deref()))
}

async fn remove(source: &Path, directory: &str) -> Result<(), WorkspaceError> {
    ensure_git_source(source).await?;
    if canonical_text(Path::new(directory)) == canonical_text(source) {
        return Err(WorkspaceError::InvalidInput(
            "Cannot remove the primary workspace".to_string(),
        ));
    }
    let Some(entry) = locate(source, directory).await? else {
        return Ok(());
    };
    run_git(
        source,
        &["worktree", "remove", "--force", "--", &entry.path],
    )
    .await?;
    if let Some(branch) = entry.branch.and_then(|branch| branch_name(&branch)) {
        run_git(source, &["branch", "-D", "--", &branch]).await?;
    }
    Ok(())
}

async fn reset(source: &Path, directory: &str) -> Result<Value, WorkspaceError> {
    ensure_git_source(source).await?;
    if canonical_text(Path::new(directory)) == canonical_text(source) {
        return Err(WorkspaceError::InvalidInput(
            "Cannot reset the primary workspace".to_string(),
        ));
    }
    let entry = locate(source, directory)
        .await?
        .ok_or_else(|| WorkspaceError::NotFound("Worktree not found".to_string()))?;
    let head = run_git(source, &["rev-parse", "HEAD"]).await?;
    let head = head.trim();
    run_git(Path::new(&entry.path), &["reset", "--hard", head]).await?;
    run_git(Path::new(&entry.path), &["clean", "-ffdx"]).await?;
    let branch = entry.branch.as_deref().and_then(branch_name);
    Ok(worktree(&entry.path, branch.as_deref(), Some(head)))
}

async fn ensure_git_source(source: &Path) -> Result<(), WorkspaceError> {
    if !is_inside_work_tree_async(source).await {
        return Err(WorkspaceError::InvalidInput(
            "Worktrees are only supported for git projects".to_string(),
        ));
    }
    Ok(())
}

async fn entries(source: &Path) -> Result<Vec<Entry>, WorkspaceError> {
    let text = run_git(source, &["worktree", "list", "--porcelain"]).await?;
    Ok(parse_entries(&text))
}

async fn locate(source: &Path, directory: &str) -> Result<Option<Entry>, WorkspaceError> {
    let requested = canonical_text(Path::new(directory));
    Ok(entries(source)
        .await?
        .into_iter()
        .find(|entry| canonical_text(Path::new(&entry.path)) == requested))
}

fn parse_entries(text: &str) -> Vec<Entry> {
    let mut out = Vec::new();
    for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
        if let Some(path) = line.strip_prefix("worktree ") {
            out.push(Entry {
                path: path.trim().to_string(),
                head: None,
                branch: None,
            });
        } else if let Some(head) = line.strip_prefix("HEAD ")
            && let Some(entry) = out.last_mut()
        {
            entry.head = Some(head.trim().to_string());
        } else if let Some(branch) = line.strip_prefix("branch ")
            && let Some(entry) = out.last_mut()
        {
            entry.branch = Some(branch.trim().to_string());
        }
    }
    out
}

async fn run_git(cwd: &Path, args: &[&str]) -> Result<String, WorkspaceError> {
    run_async(cwd, args).await.map_err(WorkspaceError::Internal)
}

fn worktree_root(source: &Path) -> PathBuf {
    let project = source
        .file_name()
        .and_then(|value| value.to_str())
        .map_or_else(|| "project".to_string(), slugify);
    source
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(".hya-worktrees")
        .join(project)
}

fn branch_name(ref_name: &str) -> Option<String> {
    ref_name
        .strip_prefix("refs/heads/")
        .map(ToString::to_string)
        .or_else(|| (!ref_name.is_empty()).then(|| ref_name.to_string()))
}

fn canonical_text(path: &Path) -> String {
    std::fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

fn slugify(input: &str) -> String {
    let mut out = String::new();
    let mut last_dash = false;
    for ch in input.trim().chars().flat_map(char::to_lowercase) {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
            last_dash = false;
        } else if !last_dash && !out.is_empty() {
            out.push('-');
            last_dash = true;
        }
    }
    if out.ends_with('-') {
        out.pop();
    }
    out
}

fn fallback_name() -> String {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis());
    format!("worktree-{millis}-{}", std::process::id())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::tests::ApiTest;

    async fn init_repo(source: &Path) -> Result<(), Box<dyn std::error::Error>> {
        std::fs::create_dir_all(source)?;
        run_git(source, &["init"]).await?;
        run_git(
            source,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "--allow-empty",
                "-m",
                "initial",
            ],
        )
        .await?;
        Ok(())
    }

    #[tokio::test]
    async fn creates_lists_resets_and_removes_a_linked_worktree()
    -> Result<(), Box<dyn std::error::Error>> {
        let scratch = tempfile::tempdir()?;
        let source = scratch.path().join("repo");
        init_repo(&source).await?;

        let created = create(&source, Some("My feature")).await?;
        let path = created["path"].as_str().ok_or("missing worktree path")?;
        assert_eq!(created["id"], path);
        assert_eq!(created["branch"], "compat/my-feature");
        assert!(created["head"].as_str().is_some_and(|h| h.len() >= 7));
        assert_eq!(infos(&source).await?, vec![created.clone()]);

        let untracked = Path::new(path).join("untracked");
        std::fs::write(&untracked, "discard me")?;
        let reset_reply = reset(&source, path).await?;
        assert!(!untracked.exists());
        assert_eq!(reset_reply["id"], path);
        assert_eq!(reset_reply["path"], path);
        assert_eq!(reset_reply["branch"], "compat/my-feature");
        assert_eq!(reset_reply["head"], created["head"]);

        // Primary workspace removal and reset are rejected with 400 InvalidInput.
        assert!(matches!(
            remove(&source, &source.to_string_lossy()).await,
            Err(WorkspaceError::InvalidInput(msg)) if msg.contains("primary workspace")
        ));
        assert!(matches!(
            reset(&source, &source.to_string_lossy()).await,
            Err(WorkspaceError::InvalidInput(msg)) if msg.contains("primary workspace")
        ));

        // Missing worktree returns 404 NotFound.
        assert!(matches!(
            reset(&source, "/nonexistent/worktree").await,
            Err(WorkspaceError::NotFound(msg)) if msg.contains("Worktree not found")
        ));

        remove(&source, path).await?;
        assert!(!Path::new(path).exists());
        assert!(infos(&source).await?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn reset_worktree_accepts_query_directory_fallback_and_returns_typed_http_codes()
    -> Result<(), Box<dyn std::error::Error>> {
        let scratch = tempfile::tempdir()?;
        let source = scratch.path().join("repo");
        let non_git = scratch.path().join("plain");
        init_repo(&source).await?;
        std::fs::create_dir_all(&non_git)?;

        let created = create(&source, Some("Feature")).await?;
        let wt_path = created["path"].as_str().unwrap().to_string();

        let api = ApiTest::new(&[source.clone(), non_git.clone()]);

        // Reset with directory in query and null body succeeds and includes branch + head.
        let reset_ok = api
            .handle(ApiRequest {
                api: "reset-worktree".into(),
                path_params: BTreeMap::from([("worktree".into(), wt_path.clone())]),
                query: BTreeMap::from([(
                    "directory".into(),
                    source.to_string_lossy().into_owned(),
                )]),
                body: Value::Null,
            })
            .await?;
        assert_eq!(reset_ok.status, 200);
        assert_eq!(reset_ok.body["id"], wt_path);
        assert_eq!(reset_ok.body["branch"], "compat/feature");
        assert!(
            reset_ok.body["head"]
                .as_str()
                .is_some_and(|h| !h.is_empty())
        );

        // Reset missing worktree -> 404 not_found (not 500!).
        let not_found = api
            .handle(ApiRequest {
                api: "reset-worktree".into(),
                path_params: BTreeMap::from([("worktree".into(), "/missing".into())]),
                query: BTreeMap::from([(
                    "directory".into(),
                    source.to_string_lossy().into_owned(),
                )]),
                body: Value::Null,
            })
            .await?;
        assert_eq!(not_found.status, 404);
        assert_eq!(not_found.body["error"]["code"], "not_found");

        // Create worktree on non-git project -> 400 invalid_argument (not 500!).
        let non_git_reply = api
            .handle(ApiRequest {
                api: "create-worktree".into(),
                path_params: BTreeMap::new(),
                query: BTreeMap::new(),
                body: json!({ "directory": non_git.to_string_lossy() }),
            })
            .await?;
        assert_eq!(non_git_reply.status, 400);
        assert_eq!(non_git_reply.body["error"]["code"], "invalid_argument");

        // Delete primary workspace -> 400 invalid_argument.
        let del_primary = api
            .handle(ApiRequest {
                api: "delete-worktree".into(),
                path_params: BTreeMap::from([(
                    "worktree".into(),
                    source.to_string_lossy().into_owned(),
                )]),
                query: BTreeMap::from([(
                    "directory".into(),
                    source.to_string_lossy().into_owned(),
                )]),
                body: Value::Null,
            })
            .await?;
        assert_eq!(del_primary.status, 400);
        assert_eq!(del_primary.body["error"]["code"], "invalid_argument");

        // Clean up linked worktree via body directory fallback.
        let del_wt = api
            .handle(ApiRequest {
                api: "delete-worktree".into(),
                path_params: BTreeMap::from([("worktree".into(), wt_path)]),
                query: BTreeMap::new(),
                body: json!({ "directory": source.to_string_lossy() }),
            })
            .await?;
        assert_eq!(del_wt.status, 200);
        Ok(())
    }
}
