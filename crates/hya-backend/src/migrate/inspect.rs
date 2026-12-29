//! Read-only discovery shared by migration adapters. Keep the source next to
//! the output so every action and diagnostic retains the same attribution.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

use serde_json::{Map, Value};

use super::plan::{
    ActionScope, InteroperableNote, MigratedMcpServer, MigrationAction, MigrationContext, Scope,
    SourceDiscovery, SourceKind, UnsupportedItem, is_allowed_literal_header_name,
    is_hya_secret_ref, is_safe_relative_path, normalize_env_placeholder, sanitize_mcp_name,
    validate_migration_url,
};

/// Suggestion for an effort label [`crate::provider::ReasoningEffort`] does not know.
pub(super) const SUPPORTED_EFFORTS: &str =
    "Hya supports: none, minimal, low, medium, high, xhigh, max, ultra, persistent.";

/// Each source owns its file formats. The driver visits home before project
/// so that notes and conflicting actions retain their original order.
pub(super) trait Builtin: Send + Sync {
    const SOURCE: SourceKind;
    fn files(ctx: &MigrationContext) -> Vec<PathBuf>;
    fn inspect_home(ctx: &MigrationContext, scope: Scope, out: &mut Inspection);
    fn inspect_project(ctx: &MigrationContext, proj: &Path, out: &mut Inspection);
}

/// Read the common subset of our JSON and TOML settings without converting
/// one format into the other. Trim nonblank text fields, but preserve
/// whitespace in command arguments and environment or header values.
pub(super) trait Settings {
    fn text(&self, key: &str) -> Option<&str>;
    fn strings(&self, key: &str) -> impl Iterator<Item = &str>;
    fn pairs(&self, key: &str) -> impl Iterator<Item = (&String, &str)>;
}

macro_rules! settings {
    ($map:ty, $value:ty, $object:ident) => {
        impl Settings for $map {
            fn text(&self, key: &str) -> Option<&str> {
                let value = self.get(key)?.as_str()?.trim();
                (!value.is_empty()).then_some(value)
            }

            fn strings(&self, key: &str) -> impl Iterator<Item = &str> {
                self.get(key)
                    .and_then(<$value>::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(<$value>::as_str)
            }

            fn pairs(&self, key: &str) -> impl Iterator<Item = (&String, &str)> {
                self.get(key)
                    .and_then(<$value>::$object)
                    .into_iter()
                    .flatten()
                    .filter_map(|(k, v)| Some((k, v.as_str()?)))
            }
        }
    };
}

settings!(Map<String, Value>, Value, as_object);
settings!(toml::Table, toml::Value, as_table);

pub(super) struct Inspection {
    source: SourceKind,
    pub(super) found: SourceDiscovery,
}

impl Inspection {
    pub(super) fn new(source: SourceKind) -> Self {
        Self {
            source,
            found: SourceDiscovery::default(),
        }
    }

    pub(super) fn unsupported(
        &mut self,
        source_path: PathBuf,
        item: String,
        reason: String,
        hint: Option<String>,
    ) {
        self.found.unsupported.push(UnsupportedItem {
            source: self.source,
            source_path,
            item,
            reason,
            hint,
        });
    }

    /// Validate the definition before emitting any transport-specific notes.
    pub(super) fn mcp_server(
        &mut self,
        path: &Path,
        group: &str,
        raw_name: &str,
        fields: &impl Settings,
        invalid_name: &str,
    ) -> Option<(String, MigratedMcpServer)> {
        let Some(name) = sanitize_mcp_name(raw_name) else {
            self.unsupported(
                path.to_owned(),
                format!("{group}.{raw_name}"),
                invalid_name.into(),
                Some("Use ASCII letters, digits, `-`, and `_` (without `__`).".into()),
            );
            return None;
        };
        let url = fields.text("url");
        if let Some(url) = url
            && let Err(err) = validate_migration_url(url)
        {
            self.unsupported(
                path.to_owned(),
                format!("{group}.{raw_name}.url"),
                err,
                None,
            );
            return None;
        }
        let mut command = Vec::new();
        if let Some(cmd) = fields.text("command") {
            command.push(cmd.to_owned());
            command.extend(fields.strings("args").map(str::to_owned));
        } else if url.is_none() {
            self.unsupported(
                path.to_owned(),
                format!("{group}.{raw_name}"),
                "MCP server entry has neither `command` nor `url`".into(),
                None,
            );
            return None;
        }
        let mut env = BTreeMap::new();
        for (k, s) in fields.pairs("env") {
            env.insert(k.clone(), normalize_env_placeholder(s, false));
        }
        Some((
            name,
            MigratedMcpServer {
                command,
                env,
                url: url.map(str::to_owned),
                ..Default::default()
            },
        ))
    }

    pub(super) fn provider_url(
        &mut self,
        path: &Path,
        provider: std::fmt::Arguments<'_>,
        field: &str,
        url: Option<&str>,
        fallback: Option<&str>,
        hint: Option<&str>,
    ) -> Option<String> {
        if let Some(u) = url
            && let Err(err) = validate_migration_url(u)
        {
            self.unsupported(path.to_owned(), format!("{provider}.{field}"), err, None);
            return None;
        }
        let selected = url.or(fallback);
        if selected.is_none() {
            self.unsupported(
                path.to_owned(),
                provider.to_string(),
                format!("custom provider is missing `{field}`"),
                hint.map(str::to_owned),
            );
        }
        selected.map(str::to_owned)
    }

    pub(super) fn provider_headers<'a>(
        &mut self,
        path: &Path,
        field: std::fmt::Arguments<'_>,
        pairs: impl Iterator<Item = (&'a String, &'a str)>,
    ) -> BTreeMap<String, String> {
        let mut headers = BTreeMap::new();
        for (k, s) in pairs {
            let normalized = normalize_env_placeholder(s, false);
            if is_hya_secret_ref(&normalized) || is_allowed_literal_header_name(k) {
                headers.insert(k.clone(), normalized);
            } else {
                self.unsupported(
                    path.to_path_buf(),
                    format!("{field}.{k}"),
                    "literal header value omitted to keep potential secrets out of models.toml".into(),
                    Some("Use an `{env:VAR}` or `{file:...}` secret reference in `models.toml` instead.".into()),
                );
            }
        }
        headers
    }

    /// Headers of a remote MCP server. A reference may follow an authentication
    /// scheme, as in `Bearer ${TOKEN}`. Other literals can be secrets and are left out.
    pub(super) fn mcp_headers<'a>(
        &mut self,
        path: &Path,
        field: std::fmt::Arguments<'_>,
        pairs: impl Iterator<Item = (&'a String, &'a str)>,
    ) -> BTreeMap<String, String> {
        let mut headers = BTreeMap::new();
        for (name, raw) in pairs {
            let whole = normalize_env_placeholder(raw, false);
            // Claude also expands forms Hya has no reference for, as in `${VAR:-default}`.
            let literal = is_allowed_literal_header_name(name) && !whole.contains("${");
            let value = if is_hya_secret_ref(&whole) || literal {
                Some(whole)
            } else {
                raw.trim().split_once(' ').and_then(|(scheme, rest)| {
                    let reference = normalize_env_placeholder(rest, false);
                    (["bearer", "basic", "token"].contains(&scheme.to_ascii_lowercase().as_str())
                        && is_hya_secret_ref(&reference))
                    .then(|| format!("{scheme} {reference}"))
                })
            };
            if let Some(value) = value {
                headers.insert(name.clone(), value);
            } else {
                self.unsupported(
                    path.to_path_buf(),
                    format!("{field}.{name}"),
                    "header value omitted: it is a literal that can be a secret, or an expansion Hya does not support"
                        .into(),
                    Some(
                        "Add it to `headers` of the imported `[mcp.<name>]`, with an `{env:VAR}` or `{file:...}` reference for the secret."
                            .into(),
                    ),
                );
            }
        }
        headers
    }

    pub(super) fn report_keys(
        &mut self,
        path: &Path,
        keys: &[(&str, &str, Option<&str>)],
        present: impl Fn(&str) -> bool,
    ) {
        for &(key, reason, hint) in keys {
            if present(key) {
                self.unsupported(
                    path.to_path_buf(),
                    key.into(),
                    reason.into(),
                    hint.map(str::to_owned),
                );
            }
        }
    }

    pub(super) fn read_config(&mut self, path: &Path) -> Option<String> {
        self.found.files.push(path.to_path_buf());
        std::fs::read_to_string(path)
            .map_err(|e| {
                let item = path
                    .file_name()
                    .map_or_else(|| "file".into(), |n| n.to_string_lossy().into_owned());
                self.unsupported(
                    path.to_path_buf(),
                    item,
                    format!("failed to read file: {e}"),
                    None,
                );
            })
            .ok()
    }

    pub(super) fn json_object(&mut self, path: &Path) -> Option<Map<String, Value>> {
        self.json_config(path, None)
    }

    /// Some source formats identify parse errors by filename instead of JSON location.
    pub(super) fn json_config(
        &mut self,
        path: &Path,
        label: Option<&str>,
    ) -> Option<Map<String, Value>> {
        if !path.is_file() {
            return None;
        }
        let raw = self.read_config(path)?;
        let (item, reason) = match serde_json::from_str::<Value>(&raw) {
            Ok(Value::Object(map)) => return Some(map),
            Ok(_) => ("root", "expected a JSON object".into()),
            Err(e) => ("json", format!("invalid JSON: {e}")),
        };
        self.unsupported(
            path.to_path_buf(),
            label.unwrap_or(item).into(),
            reason,
            None,
        );
        None
    }

    /// Return true for the first existing candidate, including an unreadable
    /// or blank one. Project discovery must not then fall back to another file.
    pub(super) fn context(
        &mut self,
        scope: ActionScope,
        src: PathBuf,
        target: &Path,
        label: &str,
    ) -> bool {
        if !src.is_file() {
            return false;
        }
        self.found.files.push(src.clone());
        if let Ok(content) = std::fs::read_to_string(&src)
            && !content.trim().is_empty()
        {
            self.found
                .actions
                .push(MigrationAction::MergeContextMarkdown {
                    scope,
                    source: self.source,
                    source_path: src,
                    target_path: target.to_path_buf(),
                    source_label: label.into(),
                    content,
                });
        }
        true
    }

    pub(super) fn commands(&mut self, scope: ActionScope, directory: &Path, target: &Path) {
        for (rel, src) in collect_markdown_files(directory) {
            self.found.files.push(src.clone());
            self.found.actions.push(MigrationAction::CopyCommandFile {
                scope,
                source: self.source,
                source_path: src,
                target_path: target.join(&rel),
                name: relative_path_display(&rel),
            });
        }
    }

    pub(super) fn skills(&mut self, scope: ActionScope, directory: &Path, target: &Path) {
        for (name, src) in collect_skill_entries(directory) {
            self.found.files.push(src.clone());
            self.found.actions.push(MigrationAction::CopySkillDir {
                scope,
                source: self.source,
                source_path: src,
                target_path: target.join(&name),
                name,
            });
        }
    }

    pub(super) fn native_skills(&mut self, dir: PathBuf, display: &str) {
        let count = collect_skill_entries(&dir).len();
        if count != 0 {
            self.found.files.push(dir.clone());
            self.found.already_interoperable.push(InteroperableNote {
                source: self.source,
                source_path: dir,
                item: format!("{count} user skill(s) in {display}"),
                note: format!("Hya natively auto-discovers skills in `{display}`; no copy needed."),
            });
        }
    }
}

pub(super) enum Directory {
    Markdown(&'static str),
    Skills(&'static str),
}

/// Keep the adapter's discovery order. Only direct file probes follow symlinks.
pub(super) fn probe(files: &mut Vec<PathBuf>, root: &Path, names: &[&str], dirs: &[Directory]) {
    files.extend(
        names
            .iter()
            .map(|name| root.join(name))
            .filter(|path| path.is_file()),
    );
    for dir in dirs {
        let path = root.join(match dir {
            Directory::Markdown(name) | Directory::Skills(name) => name,
        });
        if has_entry(&path, dir) {
            files.push(path);
        }
    }
}

fn markdown(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
}

/// Count every visible or hidden directory entry against the per-directory
/// budget, including links. Only the first level requires visible UTF-8 names.
fn shallow(dir: &Path) -> impl Iterator<Item = (std::fs::FileType, std::fs::DirEntry)> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .take(128)
        .filter_map(|e| Some((e.file_type().ok()?, e)))
        .filter(|(kind, _)| !kind.is_symlink())
}

fn has_entry(root: &Path, dir: &Directory) -> bool {
    std::fs::symlink_metadata(root).is_ok_and(|m| m.is_dir())
        && shallow(root).any(|(kind, entry)| {
            let name = entry.file_name();
            if name.to_str().is_none_or(|n| n.starts_with('.')) {
                return false;
            }
            if kind.is_dir() {
                matches!(dir, Directory::Skills(_))
                    || shallow(&entry.path()).any(|(t, sub)| t.is_file() && markdown(&sub.path()))
            } else {
                kind.is_file() && markdown(Path::new(&name))
            }
        })
}

/// Collect validated native relative paths of `.md` files beneath `root`, staying strictly
/// within `root`, skipping directory symlinks, and guarding against directory cycles.
fn collect_markdown_files(root: &Path) -> Vec<(PathBuf, PathBuf)> {
    let mut out = Vec::new();
    let Ok(canon_root) = root.canonicalize() else {
        return out;
    };
    let mut visited = BTreeSet::new();
    visited.insert(canon_root.clone());
    collect_markdown_inner(
        &canon_root,
        &canon_root,
        Path::new(""),
        &mut visited,
        &mut out,
    );
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

fn collect_markdown_inner(
    boundary: &Path,
    dir: &Path,
    rel: &Path,
    visited: &mut BTreeSet<PathBuf>,
    out: &mut Vec<(PathBuf, PathBuf)>,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        let name = entry.file_name();
        let next_rel = rel.join(&name);
        if !is_safe_relative_path(&next_rel) {
            continue;
        }
        if ft.is_symlink() {
            // Never follow directory symlinks during discovery (prevents cycles and escapes).
            if path.canonicalize().is_ok_and(|c| c.is_dir()) {
                continue;
            }
        }
        let Ok(canon) = path.canonicalize() else {
            continue;
        };
        if !canon.starts_with(boundary) {
            continue;
        }
        if canon.is_dir() {
            if visited.insert(canon.clone()) {
                collect_markdown_inner(boundary, &canon, &next_rel, visited, out);
            }
        } else if canon.is_file() && markdown(&canon) {
            out.push((next_rel, path));
        }
    }
}

/// Collect direct skill entries (subdirectories or `.md` files) under `root`.
fn collect_skill_entries(root: &Path) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    let Ok(canon_root) = root.canonicalize() else {
        return out;
    };
    let Ok(entries) = std::fs::read_dir(&canon_root) else {
        return out;
    };
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if name.starts_with('.') || !is_safe_relative_path(Path::new(&name)) {
            continue;
        }
        let path = entry.path();
        if ft.is_symlink() && path.canonicalize().is_ok_and(|c| c.is_dir()) {
            continue;
        }
        let Ok(canon) = path.canonicalize() else {
            continue;
        };
        if !canon.starts_with(&canon_root) {
            continue;
        }
        if canon.is_dir() || (canon.is_file() && markdown(&canon)) {
            out.push((name, path));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// Display name for a validated relative command path (uses `/` separator).
#[must_use]
fn relative_path_display(rel: &Path) -> String {
    rel.components()
        .filter_map(|c| match c {
            Component::Normal(s) => s.to_str(),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}
