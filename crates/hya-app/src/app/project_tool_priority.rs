//! `.hya/tool-priority.toml`: a project's own order of the providers of a tool.
//!
//! It has the shape of the user's `tool-priority.toml`, but holds only what the
//! user set. Hya uses it in a fully trusted project and writes it on request.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail, ensure};
use toml_edit::{Array, DocumentMut, Item, Value};

use super::config::permissions_file::path_for_config;
use super::config::{read_opt, save_doc};
use super::files::lock_for;
use super::tool_priority::{check_providers, edit_providers, link_target, parse, remove_entry};
use crate::engine::catalog_scope::canonical_project_path;
use crate::engine::mount_table::ToolPriority;

const FILE: &str = "tool-priority.toml";
const HEADER: &str = "\
# The order of the providers of a tool in this project.
# The first provider in a list that is available serves the tool.
#
# hya uses this file once you fully trust the project, before your own order.
# It changes the file only when you ask it to.
";

#[must_use]
pub fn project_tool_priority_path(root: &Path) -> PathBuf {
    root.join(".hya").join(FILE)
}

/// The physical file, which need not exist. None without a `.hya` directory.
/// Links are followed inside the project only, so that a repository can neither
/// show nor change a file outside it.
fn physical(root: &Path) -> anyhow::Result<Option<PathBuf>> {
    let path = project_tool_priority_path(root);
    let hya = root.join(".hya");
    if let Err(e) = hya.canonicalize() {
        return match e.kind() {
            ErrorKind::NotFound => Ok(None),
            _ => Err(e).with_context(|| format!("open {}", hya.display())),
        };
    }
    let target = link_target(&path);
    let dir = target.parent().context("no directory")?;
    let dir = dir
        .canonicalize()
        .with_context(|| format!("open {}", path.display()))?;
    ensure!(
        dir.starts_with(root.canonicalize()?),
        "{} leads outside the project",
        path.display()
    );
    let file = dir.join(target.file_name().context("no file name")?);
    match std::fs::symlink_metadata(&file) {
        Ok(meta) => ensure!(meta.is_file(), "{} must be a regular file", path.display()),
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("open {}", path.display())),
    }
    Ok(Some(file))
}

fn read(root: &Path) -> anyhow::Result<Option<String>> {
    physical(root)?.map_or(Ok(None), |file| read_opt(&file))
}

fn parse_project(root: &Path, raw: &str) -> anyhow::Result<ToolPriority> {
    let path = project_tool_priority_path(root);
    let entries = parse(&path, raw)?.into_iter();
    let entries = entries.map(|(tool, (providers, set_by))| {
        ensure!(
            set_by.is_none(),
            "{}: {tool}.set_by does not belong in a project, where you set every entry; remove it",
            path.display()
        );
        Ok((tool, providers))
    });
    entries.collect()
}

/// The entries in the file of one project root.
pub fn read_project_priority(root: &Path) -> anyhow::Result<ToolPriority> {
    parse_project(root, &read(root)?.unwrap_or_default())
}

/// The order of a project with several roots. As with its bundles, the first
/// root that has an entry decides.
pub fn merge_project_priorities<'a>(
    files: impl IntoIterator<Item = &'a ToolPriority>,
) -> ToolPriority {
    let mut merged = ToolPriority::new();
    for (tool, providers) in files.into_iter().flatten() {
        merged
            .entry(tool.clone())
            .or_insert_with(|| providers.clone());
    }
    merged
}

/// The innermost of `roots` that contains `dir`.
pub fn containing_root(roots: &[PathBuf], dir: &Path) -> anyhow::Result<PathBuf> {
    let dir = canonical_project_path(dir)?;
    let roots = roots.iter().filter_map(|root| {
        let real = canonical_project_path(root).ok()?;
        dir.starts_with(&real)
            .then(|| (real.components().count(), root))
    });
    let root = roots.max_by_key(|(depth, _)| *depth);
    let root = root.with_context(|| {
        format!(
            "{} is in no project that hya knows; open it with `hya` once and try again",
            dir.display()
        )
    })?;
    Ok(root.1.clone())
}

pub(crate) fn untrusted(root: &Path) -> anyhow::Error {
    anyhow::anyhow!(
        "{0} is not fully trusted, so an order of its own has no effect; to trust it, run: hya trust all '{0}'",
        root.display()
    )
}

/// A change of one entry in the file of `root`.
pub struct ProjectPriorityEdit<'a> {
    /// All roots of the project, in order.
    pub roots: &'a [PathBuf],
    pub root: &'a Path,
    pub tool: &'a str,
    /// Whether anything that is installed provides the tool.
    pub known: bool,
    /// The new entry. None removes it.
    pub providers: Option<&'a [String]>,
}

impl ProjectPriorityEdit<'_> {
    /// Write the change if the project is fully trusted. `trusted` gives the
    /// roots with full trust. The trust cannot be edited between that check and
    /// the write, since both hold the lock of `permissions.toml`.
    pub fn apply(
        &self,
        config_file: &Path,
        trusted: impl FnOnce() -> anyhow::Result<Vec<PathBuf>>,
    ) -> anyhow::Result<()> {
        let (root, tool) = (self.root, self.tool);
        let permissions = path_for_config(config_file)?;
        let _trust =
            lock_for(&permissions).with_context(|| format!("lock {}", permissions.display()))?;
        let trusted = trusted()?;
        if !trusted.iter().any(|r| r == root) {
            return Err(untrusted(root));
        }
        let raw = read(root)?;
        let entries = parse_project(root, raw.as_deref().unwrap_or(""))?;
        ensure!(
            self.known || entries.contains_key(tool),
            "unknown tool {tool:?}: neither hya nor a bundle or plugin of this project provides it"
        );
        if let Some(providers) = self.providers {
            ensure!(!providers.is_empty(), "no providers for {tool}");
            check_providers(tool, providers)?;
        }
        // An invalid file of another root also keeps this one from being used.
        let mut first = true;
        for other in self.roots.iter().filter(|r| trusted.contains(r)) {
            if other == root {
                first = false;
                continue;
            }
            let entries = read_project_priority(other)?;
            ensure!(
                !first || self.providers.is_none() || !entries.contains_key(tool),
                "{} of the same project already sets the order of {tool} and comes first",
                project_tool_priority_path(other).display()
            );
        }
        let text = edited(raw.as_deref().unwrap_or(""), tool, self.providers)?;
        if raw == text {
            return Ok(());
        }
        let path = project_tool_priority_path(root);
        let mut file = physical(root)?;
        if file.is_none() {
            let hya = root.join(".hya");
            std::fs::create_dir(&hya).with_context(|| format!("create {}", hya.display()))?;
            file = physical(root)?;
        }
        let file = file.context("the .hya directory is gone")?;
        if text.is_none() && !path.is_symlink() {
            return std::fs::remove_file(file)
                .with_context(|| format!("remove {}", path.display()));
        }
        // The rename replaces the file that a link leads to, not the link.
        save_doc(&file, &text.unwrap_or_default())
            .with_context(|| format!("write {}", path.display()))
    }
}

/// `raw` with a new entry for `tool`, or without one. None if nothing is left.
fn edited(raw: &str, tool: &str, providers: Option<&[String]>) -> anyhow::Result<Option<String>> {
    let mut doc: DocumentMut = raw.parse()?;
    let Some(providers) = providers else {
        remove_entry(&mut doc, tool);
        let text = doc.to_string();
        let empty = doc.is_empty() && text.replacen(HEADER, "", 1).trim().is_empty();
        return Ok((!empty).then_some(text));
    };
    if let Some(entry) = doc.get_mut(tool) {
        let list = entry.get_mut("providers").and_then(Item::as_array_mut);
        let list = list.context("providers is not a list")?;
        let old = list.iter().map(Value::as_str);
        if !old.eq(providers.iter().map(|p| Some(p.as_str()))) {
            edit_providers(list, providers);
        }
        return Ok(Some(doc.to_string()));
    }
    let mut text = raw.to_owned();
    if text.trim().is_empty() {
        text = HEADER.to_owned();
    } else if !text.ends_with('\n') {
        text.push('\n');
    }
    let list: Array = providers.iter().collect();
    text.push_str(&format!(
        "\n[{}]\nproviders = {}\n",
        toml_edit::Key::new(tool),
        Value::from(list).to_string().trim()
    ));
    if text.parse::<DocumentMut>().is_err() {
        bail!("could not add {tool} to the file");
    }
    Ok(Some(text))
}

#[cfg(test)]
#[path = "project_tool_priority_tests.rs"]
mod tests;
