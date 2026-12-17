//! Resolve permission files from configuration layers and edit the selected file.
use anyhow::{Context as _, ensure};
use sha2::{Digest as _, Sha256};
use std::path::{Path, PathBuf};
use toml_edit::{Array, DocumentMut, Item, TableLike};

pub use super::permission_policy::*;
use super::str_enum;
use crate::app::files::{atomic_replace, lock_for};
use crate::tool::{Action, ParsedRule};
use ProjectTrust as PT;

pub(super) const PERMS_ENV: &str = "HYA_PERMISSIONS_CONFIG";
const BUCKETS: [RuleBucket; 3] = [RuleBucket::Deny, RuleBucket::Ask, RuleBucket::Allow];
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredPermissionRule {
    pub id: String,
    pub scope: PermissionRuleScope,
    pub bucket: RuleBucket,
    pub rule: String,
    remembered_action: Option<Action>,
}

str_enum!(pub enum RuleBucket { Deny => "deny", Ask => "ask", Allow => "allow" });

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PermissionRuleScope {
    Global,
    Project(PathBuf),
}

pub fn permissions_path_from_report(cfg: &Path, r: &super::EffectiveConfigReport) -> PathBuf {
    super::user_file_path(
        cfg,
        r,
        PERMS_ENV,
        "permissions_file",
        r.settings.file.permissions_file.as_deref(),
        "permissions.toml",
    )
}
pub fn active_permissions_path() -> anyhow::Result<PathBuf> {
    path_for_config(&super::active_config_path())
}
pub fn path_for_config(cfg: &Path) -> anyhow::Result<PathBuf> {
    if let Some(p) = crate::app::files::env_path(PERMS_ENV) {
        return Ok(p);
    }
    Ok(permissions_path_from_report(
        cfg,
        &super::load_existing_layers(cfg, &[])?,
    ))
}
pub fn preflight_trust(dir: &Path, cli_trust: Option<ProjectTrust>) -> anyhow::Result<()> {
    preflight_trust_at(&super::active_config_path(), dir, cli_trust)
}

pub(crate) fn preflight_trust_at(
    config_path: &Path,
    dir: &Path,
    cli_trust: Option<ProjectTrust>,
) -> anyhow::Result<()> {
    let v = inspect_project_trust(config_path, dir)?;
    ensure!(
        v.trust != Some(ProjectTrust::None),
        "project {} is blocked by permissions.toml; run `hya trust <path> limited|all` to allow opening",
        v.canonical_path.display()
    );
    if v.trust.is_none() && cli_trust != Some(ProjectTrust::All) && !v.detected_artifacts.is_empty()
    {
        eprintln!(
            "hya: project trust is undecided; opening in limited mode (see `hya trust --help`)"
        );
    }
    Ok(())
}

pub fn inspect_project_trust(cfg: &Path, dir: &Path) -> anyhow::Result<ProjectTrustSnapshot> {
    inspect_trust_snapshot(&parse(&read(&path_for_config(cfg)?)?.1)?, dir)
}

impl StoredPermissionRule {
    pub fn remove(&self, cfg: &Path) -> anyhow::Result<bool> {
        let dir = match &self.scope {
            PermissionRuleScope::Global => None,
            PermissionRuleScope::Project(d) => Some(d.as_path()),
        };
        edit_rule(
            cfg,
            dir,
            Some(self.bucket),
            &self.rule,
            self.remembered_action.as_ref(),
            true,
        )
    }
}

fn edit(
    cfg: &Path,
    f: impl FnOnce(&mut DocumentMut) -> anyhow::Result<bool>,
) -> anyhow::Result<(PathBuf, bool)> {
    let path = path_for_config(cfg)?;
    let changed = edit_at(&path, f, |_| Ok(()))?;
    Ok((path, changed))
}

pub(super) fn edit_at(
    path: &Path,
    f: impl FnOnce(&mut DocumentMut) -> anyhow::Result<bool>,
    check: impl FnOnce(&PermissionsFile) -> anyhow::Result<()>,
) -> anyhow::Result<bool> {
    let _l = lock_for(path)?;
    let (_, raw) = read(path)?;
    validate(&parse(&raw)?)?;
    let mut doc: DocumentMut = raw
        .parse()
        .map_err(|_| anyhow::anyhow!("cannot edit {}", path.display()))?;
    let changed = f(&mut doc)?;
    if changed {
        let s = doc.to_string();
        let candidate = parse(&s)?;
        validate(&candidate)?;
        check(&candidate)?;
        atomic_replace(path, &s)?;
    }
    Ok(changed)
}

fn ensure_child<'a>(
    t: &'a mut dyn TableLike,
    key: &str,
    inline: bool,
) -> anyhow::Result<&'a mut dyn TableLike> {
    if !t.contains_key(key) {
        let item = if inline {
            Item::Value(toml_edit::InlineTable::new().into())
        } else {
            let mut tbl = toml_edit::Table::new();
            tbl.set_implicit(true);
            Item::Table(tbl)
        };
        t.insert(key, item);
    }
    t.get_mut(key)
        .and_then(Item::as_table_like_mut)
        .context("expected a permissions table")
}

fn scope_table<'a>(
    doc: &'a mut DocumentMut,
    key: Option<&str>,
) -> anyhow::Result<&'a mut dyn TableLike> {
    let root = doc.as_table_mut();
    let Some(key) = key else { return Ok(root) };
    let inline = root.get("projects").is_some_and(Item::is_inline_table);
    let ps = ensure_child(root, "projects", false)?;
    // Match `parse`: prefer the exact key, then the first alias in lexical order.
    let ex = if ps.contains_key(key) {
        None
    } else {
        ps.iter()
            .map(|(sp, _)| sp)
            .filter(|sp| project_key(Path::new(sp)).is_ok_and(|c| c == key))
            .min()
            .map(str::to_owned)
    };
    ensure_child(ps, ex.as_deref().unwrap_or(key), inline)
}

fn rule_arr(item: &mut Item) -> Option<&mut Array> {
    if item.is_array_of_tables() {
        item.make_value();
    }
    item.as_array_mut()
}

fn ensure_arr<'a>(t: &'a mut dyn TableLike, key: &str) -> anyhow::Result<&'a mut Array> {
    if !t.contains_key(key) {
        t.insert(key, toml_edit::value(Array::new()));
    }
    t.get_mut(key)
        .and_then(rule_arr)
        .context("expected a rule array")
}

fn rem_match(v: &toml_edit::Value, rule: &str, act: Option<&Action>) -> bool {
    v.as_inline_table().is_some_and(|e| {
        e.get("rule").and_then(toml_edit::Value::as_str) == Some(rule)
            && act.is_none_or(|a| {
                e.get("action")
                    .and_then(toml_edit::Value::as_str)
                    .is_some_and(|n| n.eq_ignore_ascii_case(a.as_str()))
            })
    })
}

pub fn set_project_trust(cfg: &Path, dir: &Path, trust: PT) -> anyhow::Result<PathBuf> {
    let key = project_key(dir)?;
    let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true);
    Ok(edit(cfg, |doc| {
        let t = scope_table(doc, Some(&key))?;
        super::set_value(t, "trust", trust.as_str());
        super::set_value(t, "updated_at", now.as_str());
        Ok(true)
    })?
    .0)
}

pub fn add_permission_rule(
    cfg: &Path,
    dir: Option<&Path>,
    bucket: RuleBucket,
    rule: &str,
) -> anyhow::Result<bool> {
    ParsedRule::parse(rule)?;
    let key = dir.map(project_key).transpose()?;
    Ok(edit(cfg, |doc| {
        let arr = ensure_arr(scope_table(doc, key.as_deref())?, bucket.as_str())?;
        if arr.iter().any(|v| v.as_str() == Some(rule)) {
            return Ok(false);
        }
        arr.push(rule);
        Ok(true)
    })?
    .1)
}

pub(crate) fn add_remembered_rule(
    cfg: &Path,
    dir: Option<&Path>,
    action: Action,
    rule: &str,
    pat: &str,
) -> anyhow::Result<()> {
    let key = dir.map(project_key).transpose()?;
    edit(cfg, |doc| {
        let arr = ensure_arr(scope_table(doc, key.as_deref())?, "remembered")?;
        if arr.iter().any(|v| rem_match(v, rule, Some(&action))) {
            return Ok(false);
        }
        let mut e = toml_edit::InlineTable::new();
        e.insert("rule", rule.into());
        e.insert("action", action.as_str().into());
        if rem_pat(rule).is_some_and(|(_, d)| d != pat) {
            e.insert("pattern", pat.into());
        }
        arr.push(e);
        Ok(true)
    })?;
    Ok(())
}

pub fn remove_permission_rule(
    cfg: &Path,
    dir: Option<&Path>,
    bucket: Option<RuleBucket>,
    rule: &str,
) -> anyhow::Result<bool> {
    edit_rule(cfg, dir, bucket, rule, None, false)
}

fn edit_rule(
    cfg: &Path,
    dir: Option<&Path>,
    bucket: Option<RuleBucket>,
    rule: &str,
    rem_act: Option<&Action>,
    by_id: bool,
) -> anyhow::Result<bool> {
    let key = if by_id {
        dir.map(|d| {
            d.to_str()
                .map(str::to_owned)
                .context("non-UTF-8 Project key")
        })
        .transpose()?
    } else {
        dir.map(project_key).transpose()?
    };
    let retain = |arr: &mut Array, keep: &mut dyn FnMut(&toml_edit::Value) -> bool| {
        let n = arr.len();
        arr.retain(keep);
        arr.len() != n
    };
    Ok(edit(cfg, |doc| {
        let (t, mut ch) = (scope_table(doc, key.as_deref())?, false);
        for c in BUCKETS {
            if rem_act.is_none()
                && bucket.is_none_or(|b| b == c)
                && let Some(arr) = t.get_mut(c.as_str()).and_then(Item::as_array_mut)
            {
                ch |= retain(arr, &mut |v| v.as_str() != Some(rule));
            }
        }
        if (!by_id || rem_act.is_some())
            && bucket.is_none_or(|b| b == RuleBucket::Allow)
            && let Some(arr) = t.get_mut("remembered").and_then(rule_arr)
        {
            ch |= retain(arr, &mut |v| !rem_match(v, rule, rem_act));
        }
        Ok(ch)
    })?
    .1)
}

pub fn list_permission_rules(cfg: &Path) -> anyhow::Result<Vec<StoredPermissionRule>> {
    let (f, mut out) = (parse(&read(&path_for_config(cfg)?)?.1)?, Vec::new());
    let mut push = |key: Option<&str>, lists: [Vec<String>; 3], rem: Vec<RememberedRule>| {
        let reg = BUCKETS
            .into_iter()
            .zip(lists)
            .flat_map(|(b, l)| l.into_iter().map(move |r| (b, r, None)));
        let all = reg.chain(
            rem.into_iter()
                .map(|e| (RuleBucket::Allow, e.rule, Some(e.action))),
        );
        for (bucket, rule, rem_act) in all {
            let mut h = Sha256::new();
            for s in [key.unwrap_or_default(), "\0", bucket.as_str(), "\0", &rule] {
                h.update(s);
            }
            if let Some(a) = &rem_act {
                h.update(b"\0remembered\0");
                h.update(a.as_str());
            }
            out.push(StoredPermissionRule {
                id: format!("{:x}", h.finalize()),
                scope: key.map_or(PermissionRuleScope::Global, |k| {
                    PermissionRuleScope::Project(k.into())
                }),
                bucket,
                rule,
                remembered_action: rem_act,
            });
        }
    };
    push(None, [f.deny, f.ask, f.allow], f.remembered);
    for (k, e) in f.projects {
        push(Some(&k), [e.deny, e.ask, e.allow], e.remembered);
    }
    Ok(out)
}

pub fn list_project_trusts(cfg: &Path) -> anyhow::Result<Vec<(PathBuf, PT)>> {
    Ok(parse(&read(&path_for_config(cfg)?)?.1)?
        .projects
        .into_iter()
        .filter_map(|(k, e)| Some((k.into(), e.trust?)))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    #[test]
    fn unresolvable_or_colliding_project_keys_keep_the_file_loadable() -> anyhow::Result<()> {
        let Some(tmp) = crate::app::test_env::isolated_home(
            unresolvable_or_colliding_project_keys_keep_the_file_loadable,
        )?
        else {
            return Ok(());
        };
        let root = tmp.canonicalize()?;
        fs::write(root.join("file"), "")?;
        std::os::unix::fs::symlink(root.join("loop"), root.join("loop"))?;
        let healthy = root.join("healthy");
        fs::create_dir(&healthy)?;
        std::os::unix::fs::symlink(&healthy, root.join("alias"))?;
        let perms = root.join("permissions.toml");
        for (stale, trust) in [
            (root.join("file/sub"), "all"),
            (root.join("loop/sub"), "all"),
            (root.join("alias"), "none"),
        ] {
            fs::write(
                &perms,
                format!(
                    "schema_version = 1\n[projects.\"{}\"]\ntrust = 'all'\n[projects.\"{}\"]\ntrust = '{trust}'\n",
                    healthy.display(),
                    stale.display()
                ),
            )?;
            let f = PermissionsStore::open(perms.clone())?.snapshot();
            assert_eq!(inspect_trust_snapshot(&f, &healthy)?.trust, Some(PT::All));
            assert!(f.projects.contains_key(stale.to_str().unwrap_or_default()));

            set_project_trust(&root.join("config.toml"), &healthy, PT::Limited)?;
            let f = PermissionsStore::open(perms.clone())?.snapshot();
            assert_eq!(
                inspect_trust_snapshot(&f, &healthy)?.trust,
                Some(PT::Limited)
            );
        }
        Ok(())
    }
}
