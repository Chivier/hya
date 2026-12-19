use std::collections::BTreeMap;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use crate::WorkspaceError;
use base64::Engine as _;
use serde::Serialize;
use serde_json::{Value, json};

type Query = BTreeMap<String, String>;

/// Default maximum bytes read when `maxBytes` is omitted or `0` (prevents OOM).
pub(super) const DEFAULT_MAX_READ_BYTES: u64 = 10 * 1024 * 1024;
/// Hard ceiling on `maxBytes` even when a caller supplies a larger value.
pub(super) const HARD_MAX_READ_BYTES: u64 = 25 * 1024 * 1024;
/// Per-file size limit for `search_text` (files larger than this are skipped).
pub(super) const MAX_SEARCH_FILE_BYTES: u64 = 2 * 1024 * 1024;

fn text<'a>(query: &'a Query, key: &str) -> &'a str {
    query.get(key).map_or("", String::as_str)
}

fn number<T: Default + FromStr>(query: &Query, key: &str) -> Result<T, WorkspaceError> {
    let value = text(query, key);
    if value.is_empty() {
        return Ok(T::default());
    }
    value.parse().map_err(|_| {
        WorkspaceError::InvalidInput(format!("invalid numeric parameter `{key}`: {value}"))
    })
}

fn limit(query: &Query, default: u32, cap: u32) -> Result<usize, WorkspaceError> {
    let n = number::<u32>(query, "limit")?;
    Ok(if n == 0 { default } else { n.min(cap) } as usize)
}

pub(super) async fn read(root: &Path, query: &Query) -> Result<Value, WorkspaceError> {
    let path = resolve_under(root, text(query, "path"))?;
    let meta = tokio::fs::metadata(&path)
        .await
        .map_err(|error| WorkspaceError::InvalidInput(error.to_string()))?;
    if !meta.is_file() {
        return Err(WorkspaceError::InvalidInput(
            "path must refer to a regular file".into(),
        ));
    }
    let cap = number::<u64>(
        query,
        if query.contains_key("maxBytes") {
            "maxBytes"
        } else {
            "max_bytes"
        },
    )?;
    let bytes = read_capped(&path, cap)
        .await
        .map_err(|error| WorkspaceError::InvalidInput(error.to_string()))?;
    Ok(json!({
        "mime": mime_guess::from_path(&path).first_or_octet_stream().to_string(),
        "text": std::str::from_utf8(&bytes).is_ok(),
        "content": base64::engine::general_purpose::STANDARD.encode(bytes),
    }))
}

pub(super) async fn list(root: &Path, query: &Query) -> Result<Value, WorkspaceError> {
    let dir = resolve_under(root, text(query, "path"))?;
    let mut entries = Vec::new();
    let mut read_dir = tokio::fs::read_dir(&dir)
        .await
        .map_err(|error| WorkspaceError::InvalidInput(error.to_string()))?;
    while let Some(entry) = read_dir
        .next_entry()
        .await
        .map_err(|error| WorkspaceError::Internal(error.to_string()))?
    {
        let metadata = tokio::fs::symlink_metadata(entry.path())
            .await
            .map_err(|error| WorkspaceError::Internal(error.to_string()))?;
        let file_type = metadata.file_type();
        let kind = if file_type.is_symlink() {
            "DIR_ENTRY_KIND_SYMLINK"
        } else if file_type.is_dir() {
            "DIR_ENTRY_KIND_DIRECTORY"
        } else {
            "DIR_ENTRY_KIND_FILE"
        };
        let millis = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |duration| duration.as_millis() as i64);
        entries.push(DirectoryEntry {
            name: entry.file_name().to_string_lossy().into_owned(),
            kind,
            size: metadata.len().to_string(),
            time_modified: pbjson_types::Timestamp {
                seconds: millis.div_euclid(1000),
                nanos: (millis.rem_euclid(1000) * 1_000_000) as i32,
            },
        });
    }
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(json!({ "entries": entries }))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DirectoryEntry {
    name: String,
    kind: &'static str,
    size: String,
    time_modified: pbjson_types::Timestamp,
}

pub(super) async fn find(root: PathBuf, query: &Query) -> Result<Value, WorkspaceError> {
    let limit = limit(query, 500, 2000)?;
    let matcher = GlobMatcher::new(text(query, "pattern"))?;
    let paths = tokio::task::spawn_blocking(move || -> Result<Vec<String>, WorkspaceError> {
        let canonical_root = canonical_dir(&root)?;
        let mut paths = Vec::new();
        walk(&canonical_root, &mut |path, _is_file| {
            if paths.len() >= limit {
                return WalkControl::Stop;
            }
            let Ok(canonical) = path.canonicalize() else {
                return WalkControl::Continue;
            };
            if !canonical.starts_with(&canonical_root) {
                return WalkControl::Continue;
            }
            let relative = path.strip_prefix(&canonical_root).unwrap_or(path);
            let rel_str = relative.to_string_lossy();
            if matcher.matches(&rel_str) {
                paths.push(rel_str.into_owned());
            }
            WalkControl::Continue
        });
        paths.sort();
        Ok(paths)
    })
    .await
    .map_err(|error| WorkspaceError::Internal(format!("find task failed: {error}")))??;
    Ok(json!({ "paths": paths }))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TextMatch {
    path: String,
    line_number: u32,
    text: String,
}

pub(super) async fn search_text(root: PathBuf, query: &Query) -> Result<Value, WorkspaceError> {
    let limit = limit(query, 200, 1000)?;
    let glob = text(query, "glob");
    let glob = (!glob.is_empty())
        .then(|| GlobMatcher::new(glob))
        .transpose()?;
    let needle = text(query, "query").to_owned();
    let matches = tokio::task::spawn_blocking(move || -> Result<Vec<TextMatch>, WorkspaceError> {
        let canonical_root = canonical_dir(&root)?;
        let mut matches = Vec::new();
        walk(&canonical_root, &mut |path, is_file| {
            if matches.len() >= limit {
                return WalkControl::Stop;
            }
            if !is_file {
                return WalkControl::Continue;
            }
            let relative = path.strip_prefix(&canonical_root).unwrap_or(path);
            let relative = relative.to_string_lossy().into_owned();
            if let Some(glob) = &glob
                && !glob.matches(&relative)
            {
                return WalkControl::Continue;
            }
            let Ok(canonical) = path.canonicalize() else {
                return WalkControl::Continue;
            };
            if !canonical.starts_with(&canonical_root) {
                return WalkControl::Continue;
            }
            let Ok(meta) = std::fs::symlink_metadata(&canonical) else {
                return WalkControl::Continue;
            };
            if !meta.is_file() || meta.len() > MAX_SEARCH_FILE_BYTES {
                return WalkControl::Continue;
            }
            if let Some(content) = read_utf8_bounded(&canonical, MAX_SEARCH_FILE_BYTES) {
                for (index, line) in content.lines().enumerate() {
                    if line.contains(&needle) {
                        matches.push(TextMatch {
                            path: relative.clone(),
                            line_number: (index + 1) as u32,
                            text: line.chars().take(400).collect(),
                        });
                        if matches.len() >= limit {
                            break;
                        }
                    }
                }
            }
            WalkControl::Continue
        });
        matches.sort_by(|a, b| a.path.cmp(&b.path).then(a.line_number.cmp(&b.line_number)));
        Ok(matches)
    })
    .await
    .map_err(|error| WorkspaceError::Internal(format!("search task failed: {error}")))??;
    Ok(json!({ "matches": matches }))
}

fn read_utf8_bounded(path: &Path, max_bytes: u64) -> Option<String> {
    let file = std::fs::File::open(path).ok()?;
    let mut buf = Vec::new();
    file.take(max_bytes).read_to_end(&mut buf).ok()?;
    String::from_utf8(buf).ok()
}

fn canonical_dir(root: &Path) -> Result<PathBuf, WorkspaceError> {
    let canonical = root
        .canonicalize()
        .map_err(|error| WorkspaceError::InvalidInput(format!("directory not found: {error}")))?;
    if !canonical.is_dir() {
        return Err(WorkspaceError::InvalidInput(format!(
            "directory scope is not a directory: {}",
            root.display()
        )));
    }
    Ok(canonical)
}

/// Resolve `path` under `root`, rejecting traversal outside it.
fn resolve_under(root: &Path, path: &str) -> Result<PathBuf, WorkspaceError> {
    let joined = if path.is_empty() {
        root.to_path_buf()
    } else {
        root.join(path)
    };
    let canonical = joined
        .canonicalize()
        .map_err(|_| WorkspaceError::InvalidInput(format!("path not found: {path}")))?;
    let root = canonical_dir(root)?;
    if canonical.starts_with(&root) {
        Ok(canonical)
    } else {
        Err(WorkspaceError::InvalidInput(
            "path escapes the directory scope".into(),
        ))
    }
}

/// The file's bytes, capped at `max_bytes` (defaulting to [`DEFAULT_MAX_READ_BYTES`]
/// when `0` and always bounded by [`HARD_MAX_READ_BYTES`]).
async fn read_capped(path: &Path, max_bytes: u64) -> std::io::Result<Vec<u8>> {
    use tokio::io::AsyncReadExt as _;
    let effective = if max_bytes == 0 {
        DEFAULT_MAX_READ_BYTES
    } else {
        max_bytes.min(HARD_MAX_READ_BYTES)
    };
    let file = tokio::fs::File::open(path).await?;
    let mut bytes = Vec::new();
    file.take(effective).read_to_end(&mut bytes).await?;
    Ok(bytes)
}

enum WalkControl {
    Continue,
    Stop,
}

/// Bounded recursive walk skipping symlinks and VCS/build directories.
fn walk(root: &Path, visit: &mut dyn FnMut(&Path, bool) -> WalkControl) {
    fn recurse(
        dir: &Path,
        depth: usize,
        visit: &mut dyn FnMut(&Path, bool) -> WalkControl,
    ) -> bool {
        if depth > 12 {
            return true;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return true;
        };
        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            // Never follow symlinks during recursive walks.
            if file_type.is_symlink() {
                continue;
            }
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            let is_dir = file_type.is_dir();
            if is_dir && matches!(name.as_str(), ".git" | "target" | "node_modules" | ".cache") {
                continue;
            }
            if matches!(visit(&path, file_type.is_file()), WalkControl::Stop) {
                return false;
            }
            if is_dir && !recurse(&path, depth + 1, visit) {
                return false;
            }
        }
        true
    }
    recurse(root, 0, visit);
}

/// Small glob matcher translating `*`, `?`, and `**` to regex alternation.
struct GlobMatcher {
    regex: regex::Regex,
}

impl GlobMatcher {
    fn new(pattern: &str) -> Result<Self, WorkspaceError> {
        let mut escaped = String::from("^");
        let mut chars = pattern.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                '*' => {
                    if chars.peek() == Some(&'*') {
                        chars.next();
                        if chars.peek() == Some(&'/') {
                            chars.next();
                            escaped.push_str("(.*/)?");
                        } else {
                            escaped.push_str(".*");
                        }
                    } else {
                        escaped.push_str("[^/]*");
                    }
                }
                '?' => escaped.push_str("[^/]"),
                other => {
                    let quoted = regex::escape(&other.to_string());
                    if quoted.len() > 1 {
                        escaped.push_str(&quoted);
                    } else {
                        escaped.push(other);
                    }
                }
            }
        }
        escaped.push('$');
        let regex = regex::Regex::new(&escaped)
            .map_err(|error| WorkspaceError::InvalidInput(format!("invalid glob: {error}")))?;
        Ok(Self { regex })
    }

    fn matches(&self, path: &str) -> bool {
        self.regex.is_match(path)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn scoped_file_operations_keep_caps_paths_and_wire_values()
    -> Result<(), Box<dyn std::error::Error>> {
        let scratch = tempfile::tempdir()?;
        let root = scratch.path().join("scope");
        std::fs::create_dir_all(root.join("src"))?;
        std::fs::write(root.join("src/a.rs"), "first\nneedle\n")?;
        std::fs::write(root.join("binary.png"), [0xff, 0x00, 0x01, 0x02])?;
        std::fs::write(scratch.path().join("outside"), "outside the scope")?;

        let query = |params: &[(&str, &str)]| -> Query {
            params
                .iter()
                .map(|(k, v)| ((*k).into(), (*v).into()))
                .collect()
        };
        let file = read(&root, &query(&[("path", "binary.png"), ("maxBytes", "2")])).await?;
        assert_eq!(
            file,
            json!({ "content": "/wA=", "text": false, "mime": "image/png" })
        );
        assert!(matches!(
            read(&root, &query(&[("path", "../outside")])).await,
            Err(WorkspaceError::InvalidInput(message)) if message.contains("escapes the directory scope")
        ));
        let entries = list(&root, &query(&[])).await?;
        assert_eq!(entries["entries"][0]["name"], "binary.png");
        assert_eq!(entries["entries"][0]["size"], "4");
        assert_eq!(entries["entries"][1]["kind"], "DIR_ENTRY_KIND_DIRECTORY");
        assert_eq!(
            find(root.clone(), &query(&[("pattern", "**/*.rs")])).await?,
            json!({ "paths": ["src/a.rs"] })
        );
        assert_eq!(
            search_text(
                root.clone(),
                &query(&[("query", "needle"), ("glob", "**/*.rs")])
            )
            .await?,
            json!({ "matches": [{ "path": "src/a.rs", "lineNumber": 2, "text": "needle" }] })
        );
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn find_and_search_text_do_not_follow_symlinks_outside_root()
    -> Result<(), Box<dyn std::error::Error>> {
        let scratch = tempfile::tempdir()?;
        let root = scratch.path().join("scope");
        let outside = scratch.path().join("outside");
        std::fs::create_dir_all(&root)?;
        std::fs::create_dir_all(&outside)?;
        std::fs::write(root.join("inside.txt"), "inside_marker\n")?;
        std::fs::write(outside.join("secret.txt"), "secret_marker\n")?;
        std::os::unix::fs::symlink(&outside, root.join("link-dir"))?;
        std::os::unix::fs::symlink(outside.join("secret.txt"), root.join("link-file.txt"))?;

        let found = find(
            root.clone(),
            &BTreeMap::from([("pattern".into(), "**/*".into())]),
        )
        .await?;
        assert_eq!(found, json!({ "paths": ["inside.txt"] }));

        let searched = search_text(
            root.clone(),
            &BTreeMap::from([("query".into(), "secret_marker".into())]),
        )
        .await?;
        assert_eq!(searched, json!({ "matches": [] }));

        // list reports symlinks without crashing or misclassifying.
        let listed = list(&root, &BTreeMap::new()).await?;
        let entries = listed["entries"].as_array().unwrap();
        assert!(
            entries
                .iter()
                .any(|e| e["name"] == "link-dir" && e["kind"] == "DIR_ENTRY_KIND_SYMLINK")
        );
        Ok(())
    }

    #[tokio::test]
    async fn read_capped_caps_zero_max_bytes_and_search_skips_oversized_files()
    -> Result<(), Box<dyn std::error::Error>> {
        let scratch = tempfile::tempdir()?;
        let root = scratch.path().join("scope");
        std::fs::create_dir_all(&root)?;

        let huge_path = root.join("huge.bin");
        let huge = vec![b'a'; (DEFAULT_MAX_READ_BYTES as usize) + 64];
        std::fs::write(&huge_path, &huge)?;
        let bytes = read_capped(&huge_path, 0).await?;
        assert_eq!(bytes.len(), DEFAULT_MAX_READ_BYTES as usize);

        let large_text = root.join("large.txt");
        let mut content = vec![b'x'; (MAX_SEARCH_FILE_BYTES as usize) + 16];
        content.extend_from_slice(b"needle_in_huge\n");
        std::fs::write(&large_text, &content)?;
        let searched = search_text(
            root.clone(),
            &BTreeMap::from([("query".into(), "needle_in_huge".into())]),
        )
        .await?;
        assert_eq!(searched, json!({ "matches": [] }));
        Ok(())
    }

    #[test]
    fn glob_matcher_double_star_preserves_following_non_slash_char() {
        let matcher = GlobMatcher::new("**a").unwrap();
        assert!(matcher.matches("a"));
        assert!(matcher.matches("src/a"));
        assert!(matcher.matches("foo/bar/ba"));
        assert!(!matcher.matches("foo/b"));
        assert!(!matcher.matches("src/a.rs"));

        let slash = GlobMatcher::new("**/*.rs").unwrap();
        assert!(slash.matches("a.rs"));
        assert!(slash.matches("src/a.rs"));
        assert!(slash.matches("src/sub/a.rs"));
        assert!(!slash.matches("src/a.ts"));

        let trailing = GlobMatcher::new("src/**").unwrap();
        assert!(trailing.matches("src/a.rs"));
        assert!(trailing.matches("src/sub/b.rs"));
        assert!(!trailing.matches("other/a.rs"));
    }
}
