//! Atomic TOML editing for `[bus]` mount and route policy in user `config.toml`
//! or project `.hya/config.toml`, preserving existing comments and layout.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail, ensure};
use hya_domain::domain::bus_mount::MountPoint;
use toml_edit::{Array, ArrayOfTables, DocumentMut, InlineTable, Item, Table, Value};

use super::{BusConfigFile, BusRouteAction};
use crate::app::files::lock_for;
use crate::engine::mount_table::MountPolicyOverride;

/// One bus route as the host enforces it. A list of them is in precedence
/// order: the first match decides, and a `config_limit` match can narrow it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnforcedRoute {
    pub caller: String,
    pub target: String,
    pub action: BusRouteAction,
    /// - `admin_env`: a route in `$HYA_BUS_POLICY`, or the final `* -> *` deny
    ///   that stands for everything the file does not allow.
    /// - `admin_rule`: an exact `$HYA_BUS_POLICY` rule. It covers one provider,
    ///   revision and schema, and maybe one session.
    /// - `config`: a `[bus.routes]` rule.
    /// - `config_limit`: a `[bus.routes]` rule under an active
    ///   `$HYA_BUS_POLICY`. It can only narrow what an administrator allows.
    pub source: &'static str,
}

/// The `[bus.mounts]` policies of `config`, without administrator locks.
pub(in crate::app) fn mount_overrides(
    config: &BusConfigFile,
) -> BTreeMap<String, MountPolicyOverride> {
    config
        .mounts
        .iter()
        .map(|(point, file)| {
            (
                point.clone(),
                MountPolicyOverride {
                    admin_owner: None,
                    owner: file.owner.clone(),
                    priority: file.priority.clone(),
                    order: file.order.clone(),
                    disable: file.disable.iter().cloned().collect(),
                },
            )
        })
        .collect()
}

/// Mutation targeting `[bus]` in a `config.toml` file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BusPolicyEdit {
    /// Pin an explicit active owner on an `ExclusiveStack` mount point.
    PinOwner { point: String, owner: String },
    /// Remove an explicit owner pin from a mount point.
    UnpinOwner { point: String },
    /// Set an explicit execution order for an `OrderedPipeline` mount point.
    SetOrder { point: String, order: Vec<String> },
    /// Set per-provider numeric priorities on a mount point.
    SetPriority {
        point: String,
        priority: BTreeMap<String, i32>,
    },
    /// Set disabled providers on a mount point.
    SetDisabled { point: String, disable: Vec<String> },
    /// Add or update a `[[bus.routes]]` rule (`action`: `"allow" | "deny" | "discover_only"`).
    UpsertRoute {
        caller: String,
        target: String,
        action: String,
    },
}

fn validate_point(point: &str) -> anyhow::Result<()> {
    MountPoint::parse(point).map_err(|e| anyhow::anyhow!("invalid mount point `{point}`: {e}"))?;
    Ok(())
}

fn validate_provider_id(id: &str, field: &str) -> anyhow::Result<()> {
    let trimmed = id.trim();
    ensure!(!trimmed.is_empty(), "{field} must not be empty");
    ensure!(
        !trimmed.chars().any(char::is_whitespace),
        "{field} must not contain whitespace: `{id}`"
    );
    Ok(())
}

fn ensure_table<'a>(parent: &'a mut Table, key: &str) -> anyhow::Result<&'a mut Table> {
    if !parent.contains_key(key) {
        let mut t = Table::new();
        t.set_implicit(true);
        parent.insert(key, Item::Table(t));
    }
    parent
        .get_mut(key)
        .and_then(Item::as_table_mut)
        .with_context(|| format!("expected `{key}` to be a TOML table"))
}

fn ensure_explicit_table<'a>(parent: &'a mut Table, key: &str) -> anyhow::Result<&'a mut Table> {
    if !parent.contains_key(key) {
        parent.insert(key, Item::Table(Table::new()));
    }
    if let Some(inline) = parent.get(key).and_then(Item::as_inline_table).cloned() {
        parent.insert(key, Item::Table(inline.into_table()));
    }
    parent
        .get_mut(key)
        .and_then(Item::as_table_mut)
        .with_context(|| format!("expected `{key}` to be a TOML table"))
}

fn prune_empty_mount_tables(doc: &mut DocumentMut, point: &str) {
    let remove_mounts = doc
        .get_mut("bus")
        .and_then(Item::as_table_mut)
        .and_then(|bus| bus.get_mut("mounts"))
        .and_then(Item::as_table_mut)
        .is_some_and(|mounts| {
            if mounts
                .get(point)
                .and_then(Item::as_table)
                .is_some_and(Table::is_empty)
            {
                mounts.remove(point);
            }
            mounts.is_empty()
        });
    if remove_mounts && let Some(bus) = doc.get_mut("bus").and_then(Item::as_table_mut) {
        bus.remove("mounts");
        if bus.is_empty() {
            doc.remove("bus");
        }
    }
}

fn string_array(values: &[String]) -> Item {
    let mut arr = Array::new();
    for v in values {
        arr.push(v.as_str());
    }
    Item::Value(Value::Array(arr))
}

/// Apply one `[bus]` policy edit to `path`, creating the file if missing.
///
/// It takes the lock that every other editor of `path` takes, and keeps the
/// permissions of the file.
pub fn apply_bus_policy_edit(
    path: &Path,
    is_project: bool,
    edit: &BusPolicyEdit,
) -> anyhow::Result<PathBuf> {
    let _lock = lock_for(path)?;
    let raw = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if is_project {
                String::new()
            } else {
                "schema_version = 3\n".to_owned()
            }
        }
        Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
    };
    let mut doc: DocumentMut = raw
        .parse()
        .with_context(|| format!("parse TOML in {}", path.display()))?;
    if !is_project && !doc.contains_key("schema_version") {
        doc["schema_version"] = toml_edit::value(3);
    }

    match edit {
        BusPolicyEdit::PinOwner { point, owner } => {
            validate_point(point)?;
            validate_provider_id(owner, "owner")?;
            let bus = ensure_table(doc.as_table_mut(), "bus")?;
            let mounts = ensure_table(bus, "mounts")?;
            let entry = ensure_explicit_table(mounts, point)?;
            entry.insert("owner", toml_edit::value(owner.trim()));
        }
        BusPolicyEdit::UnpinOwner { point } => {
            validate_point(point)?;
            if let Some(entry) = doc
                .get_mut("bus")
                .and_then(Item::as_table_mut)
                .and_then(|bus| bus.get_mut("mounts"))
                .and_then(Item::as_table_mut)
                .and_then(|mounts| mounts.get_mut(point))
                .and_then(Item::as_table_mut)
            {
                entry.remove("owner");
            }
            prune_empty_mount_tables(&mut doc, point);
        }
        BusPolicyEdit::SetOrder { point, order } => {
            validate_point(point)?;
            for id in order {
                validate_provider_id(id, "order entry")?;
            }
            if order.is_empty() {
                if let Some(entry) = doc
                    .get_mut("bus")
                    .and_then(Item::as_table_mut)
                    .and_then(|bus| bus.get_mut("mounts"))
                    .and_then(Item::as_table_mut)
                    .and_then(|mounts| mounts.get_mut(point))
                    .and_then(Item::as_table_mut)
                {
                    entry.remove("order");
                }
                prune_empty_mount_tables(&mut doc, point);
            } else {
                let bus = ensure_table(doc.as_table_mut(), "bus")?;
                let mounts = ensure_table(bus, "mounts")?;
                let entry = ensure_explicit_table(mounts, point)?;
                entry.insert("order", string_array(order));
            }
        }
        BusPolicyEdit::SetPriority { point, priority } => {
            validate_point(point)?;
            for id in priority.keys() {
                validate_provider_id(id, "priority provider")?;
            }
            if priority.is_empty() {
                if let Some(entry) = doc
                    .get_mut("bus")
                    .and_then(Item::as_table_mut)
                    .and_then(|bus| bus.get_mut("mounts"))
                    .and_then(Item::as_table_mut)
                    .and_then(|mounts| mounts.get_mut(point))
                    .and_then(Item::as_table_mut)
                {
                    entry.remove("priority");
                }
                prune_empty_mount_tables(&mut doc, point);
            } else {
                let bus = ensure_table(doc.as_table_mut(), "bus")?;
                let mounts = ensure_table(bus, "mounts")?;
                let entry = ensure_explicit_table(mounts, point)?;
                let mut inline = InlineTable::new();
                for (k, &v) in priority {
                    inline.insert(k, Value::from(i64::from(v)));
                }
                entry.insert("priority", Item::Value(Value::InlineTable(inline)));
            }
        }
        BusPolicyEdit::SetDisabled { point, disable } => {
            validate_point(point)?;
            for id in disable {
                validate_provider_id(id, "disabled provider")?;
            }
            if disable.is_empty() {
                if let Some(entry) = doc
                    .get_mut("bus")
                    .and_then(Item::as_table_mut)
                    .and_then(|bus| bus.get_mut("mounts"))
                    .and_then(Item::as_table_mut)
                    .and_then(|mounts| mounts.get_mut(point))
                    .and_then(Item::as_table_mut)
                {
                    entry.remove("disable");
                }
                prune_empty_mount_tables(&mut doc, point);
            } else {
                let bus = ensure_table(doc.as_table_mut(), "bus")?;
                let mounts = ensure_table(bus, "mounts")?;
                let entry = ensure_explicit_table(mounts, point)?;
                entry.insert("disable", string_array(disable));
            }
        }
        BusPolicyEdit::UpsertRoute {
            caller,
            target,
            action,
        } => {
            let caller = caller.trim();
            let target = target.trim();
            ensure!(!caller.is_empty(), "route caller must not be empty");
            ensure!(!target.is_empty(), "route target must not be empty");
            if !matches!(action.as_str(), "allow" | "deny" | "discover_only") {
                bail!("invalid route action `{action}` (expected allow, deny, or discover_only)");
            }
            let bus = ensure_table(doc.as_table_mut(), "bus")?;
            if !bus.contains_key("routes") {
                bus.insert("routes", Item::ArrayOfTables(ArrayOfTables::new()));
            }
            let routes = bus
                .get_mut("routes")
                .and_then(Item::as_array_of_tables_mut)
                .context("expected `bus.routes` to be an array of tables")?;
            let mut updated = false;
            for row in routes.iter_mut() {
                let same_caller = row.get("caller").and_then(Item::as_str) == Some(caller);
                let same_target = row.get("target").and_then(Item::as_str) == Some(target);
                if same_caller && same_target {
                    row.insert("action", toml_edit::value(action.as_str()));
                    updated = true;
                    break;
                }
            }
            if !updated {
                let mut row = Table::new();
                row.insert("caller", toml_edit::value(caller));
                row.insert("target", toml_edit::value(target));
                row.insert("action", toml_edit::value(action.as_str()));
                routes.push(row);
            }
        }
    }

    let rendered = if is_project {
        let rendered = doc.to_string();
        let _: toml::Table = toml::from_str(&rendered)
            .with_context(|| format!("validate updated TOML for {}", path.display()))?;
        rendered
    } else {
        super::validate_user_config_document(&doc)
            .with_context(|| format!("validate {}", path.display()))?
    };
    super::save_doc(path, &rendered).with_context(|| format!("write {}", path.display()))?;
    Ok(path.to_path_buf())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn bus_policy_edit_roundtrips_pin_unpin_order_and_route() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("config.toml");

        apply_bus_policy_edit(
            &cfg,
            false,
            &BusPolicyEdit::PinOwner {
                point: "hya.tool/read".into(),
                owner: "acme/semantic-read".into(),
            },
        )
        .unwrap();
        let text = std::fs::read_to_string(&cfg).unwrap();
        assert!(text.contains("schema_version = 3"));
        assert!(text.contains("acme/semantic-read"));

        apply_bus_policy_edit(
            &cfg,
            false,
            &BusPolicyEdit::SetOrder {
                point: "hya.hook/tool.execute.before".into(),
                order: vec!["hya/direct-shell".into(), "acme/guard".into()],
            },
        )
        .unwrap();
        apply_bus_policy_edit(
            &cfg,
            false,
            &BusPolicyEdit::UpsertRoute {
                caller: "acme/inspector".into(),
                target: "hya.api/workspace-files".into(),
                action: "allow".into(),
            },
        )
        .unwrap();
        apply_bus_policy_edit(
            &cfg,
            false,
            &BusPolicyEdit::UnpinOwner {
                point: "hya.tool/read".into(),
            },
        )
        .unwrap();

        let parsed: toml::Table = toml::from_str(&std::fs::read_to_string(&cfg).unwrap()).unwrap();
        let bus = parsed.get("bus").unwrap().as_table().unwrap();
        assert!(
            bus.get("mounts")
                .unwrap()
                .as_table()
                .unwrap()
                .get("hya.tool/read")
                .is_none()
        );
        assert_eq!(bus.get("routes").unwrap().as_array().unwrap().len(), 1);
    }

    fn route(n: usize) -> BusPolicyEdit {
        BusPolicyEdit::UpsertRoute {
            caller: format!("acme/caller-{n}"),
            target: "hya.api/files".into(),
            action: "allow".into(),
        }
    }

    #[test]
    fn concurrent_edits_all_reach_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("config.toml");
        std::thread::scope(|scope| {
            for n in 0..16 {
                let cfg = &cfg;
                scope.spawn(move || apply_bus_policy_edit(cfg, false, &route(n)).unwrap());
            }
        });
        let doc: toml::Table = toml::from_str(&std::fs::read_to_string(&cfg).unwrap()).unwrap();
        assert_eq!(doc["bus"]["routes"].as_array().unwrap().len(), 16);
    }

    #[test]
    fn a_user_edit_that_does_not_load_is_not_written() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("config.toml");
        let broken = "schema_version = 3\nno_such_key = 1\n";
        std::fs::write(&cfg, broken).unwrap();
        assert!(apply_bus_policy_edit(&cfg, false, &route(0)).is_err());
        assert_eq!(std::fs::read_to_string(&cfg).unwrap(), broken);
    }

    #[cfg(unix)]
    #[test]
    fn an_edit_keeps_the_file_private() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let cfg = dir.path().join("config.toml");
        apply_bus_policy_edit(&cfg, false, &route(0)).unwrap();
        assert_eq!(mode(&cfg), 0o600);
        for kept in [0o600, 0o640] {
            std::fs::set_permissions(&cfg, std::fs::Permissions::from_mode(kept)).unwrap();
            apply_bus_policy_edit(&cfg, false, &route(1)).unwrap();
            assert_eq!(mode(&cfg), kept);
        }
    }
}
