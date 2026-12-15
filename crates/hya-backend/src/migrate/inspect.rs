//! Read-only discovery shared by migration adapters. Keep the source next to
//! the output so every action and diagnostic retains the same attribution.

use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use super::plan::{
    ActionScope, InteroperableNote, MigrationAction, SourceDiscovery, SourceKind, UnsupportedItem,
    collect_markdown_files, collect_skill_entries, relative_path_display,
};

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

    pub(super) fn json_object(&mut self, path: &Path) -> Option<Map<String, Value>> {
        if !path.is_file() {
            return None;
        }
        self.found.files.push(path.to_path_buf());
        let raw = match std::fs::read_to_string(path) {
            Ok(s) => s,
            Err(e) => {
                let item = path
                    .file_name()
                    .map_or_else(|| "file".into(), |n| n.to_string_lossy().into_owned());
                self.unsupported(
                    path.to_path_buf(),
                    item,
                    format!("failed to read file: {e}"),
                    None,
                );
                return None;
            }
        };
        let (item, reason) = match serde_json::from_str::<Value>(&raw) {
            Ok(Value::Object(map)) => return Some(map),
            Ok(_) => ("root", "expected a JSON object".into()),
            Err(e) => ("json", format!("invalid JSON: {e}")),
        };
        self.unsupported(path.to_path_buf(), item.into(), reason, None);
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
