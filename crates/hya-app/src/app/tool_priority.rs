//! `tool-priority.toml`: the order of the providers of each tool name that has
//! several. Hya maintains the file, and the user reorders it by editing it.
//!
//! An entry that hya set follows the default order. Hya compares it with a
//! hidden record of what it wrote last, so an edit is not mistaken for a
//! default order that changed in the meantime, or the other way round.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail, ensure};
use serde::{Deserialize, Serialize};
use toml_edit::{Array, DocumentMut, Item, RawString, TableLike, Value};

use super::config::{parse_toml_err, read_opt, save_doc, set_value};
use super::files::{atomic_replace, lock_for};
use super::lock_unpoison;
use crate::bundle::installed::VerifiedRegistrySnapshot;
use crate::bundle::{BUILTIN_MOUNT_PEER, Bundle, validation::is_bundle_identity};
use crate::engine::RuntimeRegistry;
use crate::engine::mount_table::ToolPriority;
use crate::engine::runtime_registry::ToolOffer;
use hya_domain::domain::ConfigGeneration;

const HEADER: &str = "\
# Tools that several bundles, plugins or hya itself (\"builtin\") provide.
# The first provider in a list that is available serves the tool.
#
# hya keeps this file up to date. To change an order, move the names in the
# list. hya then marks the entry as set_by = \"user\" and keeps your order.
# To return a tool to hya, set set_by to \"auto\" or delete its entry.
";
const PLUGIN: &str = "plugin:";
/// An editor may empty the file before it writes the new text. Only a file
/// that is still empty after this time was emptied by the user.
pub(crate) const CONFIRM_EMPTY_AFTER: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum SetBy {
    Auto,
    User,
}

impl SetBy {
    fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::User => "user",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Entry {
    providers: Vec<String>,
    set_by: SetBy,
}
type Entries = BTreeMap<String, Entry>;
/// An entry as the user left it. One without `set_by` was added by hand.
pub(super) type Edited = BTreeMap<String, (Vec<String>, Option<SetBy>)>;
/// What hya wrote last. A tool has several versions only while a write is in
/// progress, so that an interrupted one does not look like an edit.
type Record = BTreeMap<String, Vec<Entry>>;

#[must_use]
pub fn tool_priority_path(config_file: &Path) -> PathBuf {
    config_file.with_file_name("tool-priority.toml")
}

pub fn validate_tool_priority_file(path: &Path) -> anyhow::Result<()> {
    parse(path, &read_opt(path)?.unwrap_or_default()).map(drop)
}

pub(super) fn parse(path: &Path, raw: &str) -> anyhow::Result<Edited> {
    let table: toml::Table = parse_toml_err(raw, &path.display().to_string())?;
    let entries = table.into_iter().map(|(tool, value)| {
        let entry = parse_entry(&tool, value).with_context(|| path.display().to_string())?;
        Ok((tool, entry))
    });
    entries.collect()
}

fn parse_entry(tool: &str, value: toml::Value) -> anyhow::Result<(Vec<String>, Option<SetBy>)> {
    let toml::Value::Table(table) = value else {
        bail!("{tool} must be a table");
    };
    let (mut providers, mut set_by) = (None, None);
    for (key, value) in table {
        match key.as_str() {
            "providers" => {
                let list: Vec<String> = value
                    .try_into()
                    .map_err(|_| anyhow::anyhow!("{tool}.providers must be a list of strings"))?;
                check_providers(tool, &list)?;
                providers = Some(list);
            }
            "set_by" => {
                set_by = Some(match value.as_str() {
                    Some("auto") => SetBy::Auto,
                    Some("user") => SetBy::User,
                    _ => bail!("{tool}.set_by must be \"auto\" or \"user\""),
                });
            }
            _ => bail!("{tool}.{key} is not a known key; expected providers or set_by"),
        }
    }
    let providers = providers.with_context(|| format!("{tool}.providers is missing"))?;
    Ok((providers, set_by))
}

pub(super) fn check_providers(tool: &str, list: &[String]) -> anyhow::Result<()> {
    let mut seen = BTreeSet::new();
    for id in list {
        let plugin = id.strip_prefix(PLUGIN).is_some_and(|p| !p.is_empty());
        ensure!(
            plugin || id == BUILTIN_MOUNT_PEER || is_bundle_identity(id),
            "{tool}.providers lists {id:?}; expected publisher/name, plugin:<id> or \"builtin\""
        );
        ensure!(seen.insert(id), "{tool}.providers lists {id:?} twice");
    }
    Ok(())
}

/// The entries that the file should have. `order` is the default order of
/// every tool name, including those with one provider.
fn resolve(edited: &Edited, record: Option<&Record>, order: &ToolPriority) -> Entries {
    let mut entries = Entries::new();
    for (tool, (providers, set_by)) in edited {
        let hya = *set_by == Some(SetBy::Auto)
            && record.is_none_or(|record| {
                // Hya set it, or the user returned an entry of their own.
                let returned = |e: &Entry| e.set_by == SetBy::User || e.providers == *providers;
                record.get(tool).is_some_and(|v| v.iter().any(returned))
            });
        if hya {
            continue;
        }
        let mut providers = providers.clone();
        for id in order.get(tool).into_iter().flatten() {
            if !providers.contains(id) {
                providers.push(id.clone());
            }
        }
        let set_by = SetBy::User;
        entries.insert(tool.clone(), Entry { providers, set_by });
    }
    for (tool, providers) in order.iter().filter(|(_, p)| p.len() > 1) {
        entries.entry(tool.clone()).or_insert_with(|| Entry {
            providers: providers.clone(),
            set_by: SetBy::Auto,
        });
    }
    entries
}

fn matches(edited: &Edited, entries: &Entries) -> bool {
    edited.len() == entries.len()
        && edited.iter().all(|(tool, (providers, set_by))| {
            entries
                .get(tool)
                .is_some_and(|e| e.providers == *providers && Some(e.set_by) == *set_by)
        })
}

fn recorded(entries: &Entries) -> Record {
    let versions = entries.iter().map(|(k, e)| (k.clone(), vec![e.clone()]));
    versions.collect()
}

/// `raw` with exactly `entries`, keeping the user's comments and layout.
fn render(raw: &str, entries: &Entries) -> anyhow::Result<String> {
    let mut doc: DocumentMut = raw.parse()?;
    let tools: Vec<_> = doc.iter().map(|(tool, _)| tool.to_owned()).collect();
    for tool in &tools {
        if let Some(entry) = entries.get(tool) {
            let table = doc.get_mut(tool).and_then(Item::as_table_like_mut);
            edit_entry(table.context("not a table")?, entry)?;
        } else {
            remove_entry(&mut doc, tool);
        }
    }
    let mut text = doc.to_string();
    for (tool, entry) in entries.iter().filter(|(tool, _)| !tools.contains(tool)) {
        if text.trim().is_empty() {
            text = HEADER.to_owned();
        } else if !text.ends_with('\n') {
            text.push('\n');
        }
        let providers: Array = entry.providers.iter().collect();
        text.push_str(&format!(
            "\n[{}]\nproviders = {}\nset_by = \"{}\"\n",
            toml_edit::Key::new(tool),
            Value::from(providers).to_string().trim(),
            entry.set_by.as_str(),
        ));
    }
    ensure!(
        matches(&parse(Path::new("the updated file"), &text)?, entries),
        "the updated file has other entries"
    );
    Ok(text)
}

/// The entry goes, but the header and the user's comments stay: above the next
/// entry or at the end.
pub(super) fn remove_entry(doc: &mut DocumentMut, tool: &str) {
    let next = doc.iter().map(|(name, _)| name.to_owned());
    let next = next.skip_while(|name| name != tool).nth(1);
    let Some((key, item)) = doc.remove_entry(tool) else {
        return;
    };
    let mut lines = String::new();
    comments(&mut lines, key.leaf_decor().prefix());
    item_comments(&mut lines, &item);
    if lines.is_empty() {
        return;
    }
    let next = next.and_then(|next| doc.get_mut(&next));
    match next.and_then(Item::as_table_mut) {
        Some(next) => {
            let decor = next.decor_mut();
            let prefix = decor.prefix().and_then(RawString::as_str).unwrap_or("");
            decor.set_prefix(format!("{lines}{prefix}"));
        }
        None => {
            let end = doc.trailing().as_str().unwrap_or("").to_owned();
            let gap = if doc.is_empty() { "" } else { "\n" };
            doc.set_trailing(format!("{gap}{lines}{end}"));
        }
    }
}

fn edit_entry(table: &mut dyn TableLike, entry: &Entry) -> anyhow::Result<()> {
    let list = table.get_mut("providers").and_then(Item::as_array_mut);
    let list = list.context("providers is not a list")?;
    if !list
        .iter()
        .map(Value::as_str)
        .eq(entry.providers.iter().map(|p| Some(p.as_str())))
    {
        edit_providers(list, &entry.providers);
    }
    if table.get("set_by").and_then(Item::as_str) != Some(entry.set_by.as_str()) {
        set_value(table, "set_by", entry.set_by.as_str());
    }
    Ok(())
}

pub(super) fn edit_providers(list: &mut Array, providers: &[String]) {
    let text = list.to_string();
    if !text.contains('\n') {
        // On one line there is no place for a comment.
        list.clear();
        list.extend(providers);
        list.fmt();
        return;
    }
    // A name takes its comment along. New names start a line of their own.
    let mut old: BTreeMap<String, Value> = BTreeMap::new();
    for value in list.iter() {
        old.insert(value.as_str().unwrap_or("").to_owned(), value.clone());
    }
    let prefix = |v: &Value| {
        let prefix = v.decor().prefix().and_then(RawString::as_str);
        prefix.unwrap_or("").to_owned()
    };
    let first = list.get(0).map(prefix).unwrap_or_default();
    let indent = first.rsplit('\n').next().unwrap_or("").to_owned();
    list.clear();
    for id in providers {
        let value = old.remove(id).unwrap_or_else(|| {
            let mut value = Value::from(id);
            value.decor_mut().set_prefix(format!("\n{indent}"));
            value
        });
        list.push_formatted(value);
    }
    let mut lines = String::new();
    for value in old.values() {
        comments(&mut lines, value.decor().prefix());
        comments(&mut lines, value.decor().suffix());
    }
    if !lines.is_empty() {
        let end = list.trailing().as_str().unwrap_or("").to_owned();
        list.set_trailing(format!("\n{lines}{end}"));
    }
}

/// Append the comment lines of `text` to `lines`, with the blank lines between them.
fn comments(lines: &mut String, text: Option<&RawString>) {
    let text = text.and_then(RawString::as_str).unwrap_or("");
    if text.contains('#') {
        lines.push_str(text.trim());
        lines.push('\n');
    }
}

fn item_comments(lines: &mut String, item: &Item) {
    if let Item::Table(table) = item {
        comments(lines, table.decor().prefix());
        comments(lines, table.decor().suffix());
    }
    if let Item::Value(value) = item {
        comments(lines, value.decor().suffix());
        if let Value::Array(list) = value {
            for value in list.iter() {
                comments(lines, value.decor().prefix());
                comments(lines, value.decor().suffix());
            }
            comments(lines, Some(list.trailing()));
        }
    }
    if let Some(table) = item.as_table_like() {
        for (name, item) in table.iter() {
            let key = table.key(name);
            comments(lines, key.and_then(|key| key.leaf_decor().prefix()));
            item_comments(lines, item);
        }
    }
}

/// The file that `path` leads to, which need not exist. Replacing the link
/// itself would detach the file from the place where the user keeps it.
pub(super) fn link_target(path: &Path) -> PathBuf {
    let mut target = path.to_owned();
    // A loop cannot be read, so a longer chain does not get here.
    for _ in 0..40 {
        let Ok(next) = std::fs::read_link(&target) else {
            break;
        };
        target = target.parent().unwrap_or(Path::new("")).join(next);
    }
    target
}

/// The tools of an installed bundle under the names that other providers can share.
pub fn bundle_offers(bundle: &Bundle, installed_at: i64) -> Vec<ToolOffer> {
    let offer = |tool: &String, overrides| ToolOffer {
        provider: bundle.identity().id.clone(),
        tool: tool.clone(),
        installed_at,
        overrides,
    };
    let tools = bundle.tools().iter();
    if super::bundle_runtime::is_native_runtime(bundle) {
        return tools
            .map(|t| {
                let overrides = t.overrides.as_deref().or(bundle.overrides());
                offer(&t.local_id, overrides.map(str::to_owned))
            })
            .collect();
    }
    // Only the agents of the bundle itself see its tools.
    if !bundle.agents().is_empty() {
        return Vec::new();
    }
    let aliases = tools.flat_map(|t| &t.aliases);
    aliases.map(|alias| offer(alias, None)).collect()
}

/// Whether a plugin is configured in `config.toml` or any profile. One that
/// cannot be ruled out counts as configured.
fn plugin_is_configured(config_file: &Path, id: &str) -> bool {
    let mut files = vec![config_file.to_owned()];
    match std::fs::read_dir(config_file.with_file_name("profiles")) {
        Ok(dir) => files.extend(dir.flatten().map(|e| e.path())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return true,
    }
    let mut files = files
        .iter()
        .filter(|f| f.extension().is_some_and(|x| x == "toml") || *f == config_file);
    files.any(|file| {
        let Ok(raw) = read_opt(file) else { return true };
        let table = raw.unwrap_or_default().parse::<toml::Table>();
        table.map_or(true, |t| {
            t.get("plugins").is_some_and(|p| p.get(id).is_some())
        })
    })
}

#[derive(Default)]
struct State {
    /// The inputs of the last pass. Nothing changes while they stay the same.
    seen: Option<(u64, ConfigGeneration, Option<String>)>,
    /// The default order that the file was last brought up to date with.
    order: Option<ToolPriority>,
    /// The entries in use.
    orders: BTreeMap<String, ToolOrder>,
    /// When the file was first seen empty or missing although hya wrote
    /// entries to it, until a later look confirms it.
    emptied: Option<Instant>,
    error: Option<String>,
}

/// The providers of a tool in order, including those that are not running.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolOrder {
    pub providers: Vec<String>,
    /// Set by the user, not by hya.
    pub by_user: bool,
}

/// Applies the user's order to a runtime and maintains the file.
pub struct ToolPriorityFile {
    path: PathBuf,
    config_file: PathBuf,
    /// Whether this process runs with everything that is installed. Others
    /// only read the file.
    maintain: bool,
    state: Arc<Mutex<State>>,
}

impl ToolPriorityFile {
    #[must_use]
    pub fn new(config_file: &Path) -> Self {
        Self {
            path: tool_priority_path(config_file),
            config_file: config_file.to_owned(),
            maintain: false,
            state: Arc::default(),
        }
    }
    pub(crate) fn maintained(mut self, maintain: bool) -> Self {
        self.maintain = maintain;
        self
    }
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
    /// Why the order in use is not the one in the file, if it is not.
    pub(crate) fn error(&self) -> Option<String> {
        lock_unpoison(&self.state).error.clone()
    }

    /// Tells whether an empty file waits for another look, which `refresh`
    /// leaves to the caller.
    pub(crate) fn unconfirmed(&self) -> impl Fn() -> bool + Send + use<> {
        let state = Arc::downgrade(&self.state);
        move || {
            let state = state.upgrade();
            state.is_some_and(|state| lock_unpoison(&state).emptied.is_some())
        }
    }
    /// Whether `raw` lacks every entry that hya wrote last.
    fn is_emptied(&self, raw: Option<&str>) -> bool {
        raw.is_none_or(|raw| raw.trim().is_empty())
            && self.record().is_some_and(|record| !record.is_empty())
    }

    /// Bring the file and the order in use up to date. `installed` belongs to
    /// `revision`; `force` also looks at inputs that have no revision. Returns
    /// whether the order in use changed.
    pub(crate) fn refresh(
        &self,
        runtime: &RuntimeRegistry,
        installed: Option<&VerifiedRegistrySnapshot>,
        revision: u64,
        force: bool,
    ) -> bool {
        let mut state = lock_unpoison(&self.state);
        let before = runtime.active_snapshot().generation();
        let raw = match read_opt(&self.path) {
            Ok(raw) => raw,
            Err(e) => {
                state.fail(&e);
                return false;
            }
        };
        let seen = (revision, before, raw);
        if !force && state.seen.as_ref() == Some(&seen) {
            return false;
        }
        let installed = installed.filter(|_| self.maintain);
        if installed.is_some() && self.is_emptied(seen.2.as_deref()) {
            let first = *state.emptied.get_or_insert_with(Instant::now);
            if first.elapsed() < CONFIRM_EMPTY_AFTER {
                return false;
            }
        }
        state.emptied = None;
        let raw = seen.2.clone();
        state.seen = Some(seen);
        let (raw, entries) = match self.update(&mut state, runtime, installed, raw) {
            Ok(done) => done,
            Err(e) => {
                state.fail(&e);
                return false;
            }
        };
        state.error = None;
        let orders = entries.iter().map(|(tool, e)| {
            let (providers, by_user) = (e.providers.clone(), e.set_by == SetBy::User);
            (tool.clone(), ToolOrder { providers, by_user })
        });
        state.orders = orders.collect();
        let user = entries.into_iter().filter(|(_, e)| e.set_by == SetBy::User);
        let user = user.map(|(tool, e)| (tool, e.providers)).collect();
        let after = match runtime.publish_tool_priority(user) {
            Ok(generation) => generation,
            Err(e) => {
                tracing::warn!(%e, "could not publish the order of tool providers");
                before
            }
        };
        state.seen = Some((revision, after, raw));
        after != before
    }

    /// The text of the file and its entries, after writing it if need be. The
    /// only errors are those in the file itself.
    fn update(
        &self,
        state: &mut State,
        runtime: &RuntimeRegistry,
        installed: Option<&VerifiedRegistrySnapshot>,
        raw: Option<String>,
    ) -> anyhow::Result<(Option<String>, Entries)> {
        let edited = parse(&self.path, raw.as_deref().unwrap_or(""))?;
        let record = self.record();
        let Some(installed) = installed else {
            let entries = resolve(&edited, record.as_ref(), &ToolPriority::new());
            return Ok((raw, entries));
        };
        let order = self.default_order(runtime, installed, &edited);
        let entries = resolve(&edited, record.as_ref(), &order);
        let done = matches(&edited, &entries)
            && record
                .as_ref()
                .map_or(entries.is_empty(), |r| *r == recorded(&entries));
        // Another hya that sees other providers wrote it. Rewriting it would
        // only make the two take turns.
        let other = || {
            let written = record.as_ref().is_some_and(|record| {
                let versions = record
                    .iter()
                    .map(|(tool, v)| (tool.clone(), v.last().cloned()));
                let last = versions.filter_map(|(tool, e)| Some((tool, e?))).collect();
                matches(&edited, &last)
            });
            written && state.order.as_ref() == Some(&order)
        };
        if done || other() {
            state.order = Some(order);
            return Ok((raw, entries));
        }
        match self.write(runtime, installed, raw.as_deref()) {
            Ok((text, entries, order)) => {
                state.order = Some(order);
                Ok((Some(text), entries))
            }
            Err(e) => {
                tracing::warn!("could not update {}: {e:#}", self.path.display());
                Ok((raw, entries))
            }
        }
    }

    fn write(
        &self,
        runtime: &RuntimeRegistry,
        installed: &VerifiedRegistrySnapshot,
        first: Option<&str>,
    ) -> anyhow::Result<(String, Entries, ToolPriority)> {
        let _lock = lock_for(&self.path)?;
        // Another process may have written since the first look.
        let raw = read_opt(&self.path)?;
        ensure!(
            self.is_emptied(first) || !self.is_emptied(raw.as_deref()),
            "it was just emptied"
        );
        let edited = parse(&self.path, raw.as_deref().unwrap_or(""))?;
        let order = self.default_order(runtime, installed, &edited);
        let record = self.record();
        let entries = resolve(&edited, record.as_ref(), &order);
        let text = render(raw.as_deref().unwrap_or(""), &entries)?;
        if Some(&text) != raw.as_ref() {
            // Until the file is replaced, both of its versions are hya's.
            let mut record = record.unwrap_or_default();
            for (tool, entry) in entries.iter().filter(|(_, e)| e.set_by == SetBy::Auto) {
                let old = edited.get(tool).map(|(providers, _)| Entry {
                    providers: providers.clone(),
                    set_by: SetBy::Auto,
                });
                let versions = record.entry(tool.clone()).or_default();
                versions.extend(old.into_iter().chain([entry.clone()]));
            }
            self.write_record(&record)?;
            save_doc(&link_target(&self.path), &text)?;
        }
        self.write_record(&recorded(&entries))?;
        Ok((text, entries, order))
    }

    /// The entries that hya uses, as of the last refresh.
    pub(crate) fn orders_in_use(&self) -> BTreeMap<String, ToolOrder> {
        lock_unpoison(&self.state).orders.clone()
    }
    /// The entries that the file has now.
    pub fn read(&self) -> anyhow::Result<BTreeMap<String, ToolOrder>> {
        let raw = read_opt(&self.path)?.unwrap_or_default();
        let edited = parse(&self.path, &raw)?;
        let user = resolve(&edited, self.record().as_ref(), &ToolPriority::new());
        let orders = edited.into_iter().map(|(tool, (providers, _))| {
            let by_user = user.contains_key(&tool);
            (tool, ToolOrder { providers, by_user })
        });
        Ok(orders.collect())
    }

    /// Give `tool` the user's order. Providers that are not in `providers`
    /// follow in the default order.
    pub fn set_order(
        &self,
        runtime: &RuntimeRegistry,
        installed: &VerifiedRegistrySnapshot,
        tool: &str,
        providers: &[String],
    ) -> anyhow::Result<()> {
        ensure!(!providers.is_empty(), "no providers for {tool}");
        check_providers(tool, providers)?;
        self.edit(runtime, installed, tool, |order| {
            let rest = order.iter().filter(|id| !providers.contains(id));
            Some(Entry {
                providers: providers.iter().chain(rest).cloned().collect(),
                set_by: SetBy::User,
            })
        })
    }
    /// Return `tool` to hya, which keeps it in the default order.
    pub fn reset_order(
        &self,
        runtime: &RuntimeRegistry,
        installed: &VerifiedRegistrySnapshot,
        tool: &str,
    ) -> anyhow::Result<()> {
        self.edit(runtime, installed, tool, |order| {
            (order.len() > 1).then(|| Entry {
                providers: order.to_vec(),
                set_by: SetBy::Auto,
            })
        })
    }
    /// Replace the entry of `tool` with what `entry` makes of its default
    /// order. The other entries stay as they are.
    fn edit(
        &self,
        runtime: &RuntimeRegistry,
        installed: &VerifiedRegistrySnapshot,
        tool: &str,
        entry: impl FnOnce(&[String]) -> Option<Entry>,
    ) -> anyhow::Result<()> {
        let _lock = lock_for(&self.path)?;
        let raw = read_opt(&self.path)?.unwrap_or_default();
        let edited = parse(&self.path, &raw)?;
        let order = self.default_order(runtime, installed, &edited);
        let order = order.get(tool);
        ensure!(
            order.is_some() || edited.contains_key(tool),
            "unknown tool {tool:?}: neither hya nor an installed bundle or a running plugin provides it"
        );
        let entry = entry(order.map_or(&[], Vec::as_slice));
        let mut entries: Entries = edited
            .into_iter()
            .map(|(tool, (providers, set_by))| {
                let set_by = set_by.unwrap_or(SetBy::User);
                (tool, Entry { providers, set_by })
            })
            .collect();
        entries.remove(tool);
        entries.extend(entry.clone().map(|e| (tool.to_owned(), e)));
        let text = render(&raw, &entries)?;
        // As in `write`. Without a record, hya takes every `auto` entry for its own.
        let mut record = self.record();
        if let (Some(record), Some(entry)) = (&mut record, &entry) {
            let versions = record.entry(tool.to_owned()).or_default();
            versions.push(entry.clone());
            self.write_record(record)?;
        }
        if text != raw {
            save_doc(&link_target(&self.path), &text)?;
        }
        if let Some(mut record) = record {
            record.remove(tool);
            record.extend(entry.map(|e| (tool.to_owned(), vec![e])));
            self.write_record(&record)?;
        }
        Ok(())
    }

    fn default_order(
        &self,
        runtime: &RuntimeRegistry,
        installed: &VerifiedRegistrySnapshot,
        edited: &Edited,
    ) -> ToolPriority {
        let time = |id: &str| installed.installed_at.get(id).copied().unwrap_or_default();
        let bundles = installed.bundles.iter();
        let mut offers: Vec<_> = bundles
            .flat_map(|c| bundle_offers(c.bundle(), time(&c.bundle().identity().id)))
            .collect();
        // Only a running plugin and a readable bundle tell their tools. Others
        // that are still there keep what they have.
        let running = runtime.effective_manifest().sources;
        let running: BTreeSet<_> = running.keys().map(ToString::to_string).collect();
        let mut configured = BTreeMap::new();
        for (tool, (providers, _)) in edited {
            for provider in providers {
                let keeps = match provider.strip_prefix(PLUGIN) {
                    Some(id) => {
                        !running.contains(provider)
                            && *configured
                                .entry(id)
                                .or_insert_with(|| plugin_is_configured(&self.config_file, id))
                    }
                    None => installed
                        .unreadable
                        .iter()
                        .any(|r| r.bundle_id == *provider),
                };
                if keeps {
                    offers.push(ToolOffer {
                        provider: provider.clone(),
                        tool: tool.clone(),
                        installed_at: time(provider),
                        overrides: None,
                    });
                }
            }
        }
        runtime.active_snapshot().default_tool_order(offers)
    }

    fn record_path(&self) -> PathBuf {
        self.path.with_file_name(".tool-priority.json")
    }
    fn record(&self) -> Option<Record> {
        let raw = read_opt(&self.record_path()).ok()??;
        serde_json::from_str(&raw).ok()
    }
    fn write_record(&self, record: &Record) -> anyhow::Result<()> {
        atomic_replace(&self.record_path(), &serde_json::to_string(record)?)
    }
}

impl State {
    fn fail(&mut self, error: &anyhow::Error) {
        let error = format!("{error:#}");
        if self.error.as_ref() != Some(&error) {
            tracing::warn!("keeping the last valid order of tool providers: {error}");
            self.error = Some(error);
        }
    }
}

#[cfg(test)]
#[path = "tool_priority_tests.rs"]
mod tests;
