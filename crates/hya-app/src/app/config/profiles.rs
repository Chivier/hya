//! Resolve the selected profile and its inheritance chain before interpreting engine settings.
use super::{
    launch::{active_config_path, cli_profile},
    toml_input::read_table,
    toml_structs,
};
use anyhow::{Context as _, ensure};
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    num::NonZeroUsize,
    path::{Path, PathBuf},
};
use toml::Value as TV;

#[derive(Debug)]
pub struct ProfileSummary {
    pub name: String,
    pub path: PathBuf,
    pub description: Option<String>,
    pub extends: Option<String>,
}
#[derive(Debug)]
pub struct ProfileDetail {
    pub summary: ProfileSummary,
    pub chain: Vec<String>,
    pub effective: toml::Table,
}

toml_structs! {
    pub struct ProfileConfig {
        pub description: Option<String>, pub extends: Option<String>, pub models_file: Option<String>,
        pub default_model: Option<String>, pub default_agent: Option<String>, pub reasoning: Option<String>,
        pub roles: Option<toml::Table>, pub agents: Option<toml::Table>, pub bundles: Option<toml::Table>,
        pub plugins: Option<toml::Table>, pub mcp: Option<toml::Table>, pub permissions_file: Option<String>,
        pub permission_preset: Option<String>, pub tools: Option<toml::Table>, pub context: Option<toml::Table>,
        pub provider_retry: Option<toml::Table>, pub projection_cache_budget_bytes: Option<NonZeroUsize>,
        pub catalog_scopes: Option<toml::Table>,
        pub bus: Option<toml::Table>,
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ConfigSource {
    Default,
    ExternalBundle(PathBuf),
    BaseConfig(PathBuf),
    Profile { name: String, path: PathBuf },
    ProjectShared(PathBuf),
    ProjectLocal(PathBuf),
    Env(String),
    Cli(String),
    Policy(PathBuf),
}
use ConfigSource as CS;
pub(crate) type LayerProvenance = BTreeMap<Vec<String>, Vec<CS>>;

pub fn profile_path(cfg: &Path, name: &str) -> anyhow::Result<PathBuf> {
    ensure!(
        crate::bundle::valid_profile_name(name),
        "invalid profile name {name:?}; use ASCII letters, digits, dots, underscores or hyphens"
    );
    Ok(cfg.with_file_name("profiles").join(format!("{name}.toml")))
}

pub fn profile_names(cfg: &Path) -> anyhow::Result<Vec<String>> {
    let dir = cfg.with_file_name("profiles");
    let es = match std::fs::read_dir(&dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("list {}", dir.display())),
    };
    let mut out = Vec::new();
    for e in es {
        let p = e?.path();
        if let Some(n) = p.file_stem().and_then(|s| s.to_str())
            && p.extension().is_some_and(|x| x == "toml")
            && profile_path(cfg, n).is_ok()
            && p.is_file()
        {
            out.push(n.into());
        }
    }
    out.sort_unstable();
    Ok(out)
}

fn read_profile(
    path: &Path,
    name: &str,
    mut t: toml::Table,
) -> anyhow::Result<(ProfileSummary, toml::Table)> {
    let p: ProfileConfig = TV::Table(t.clone())
        .try_into()
        .with_context(|| format!("parse profile {}", path.display()))?;
    t.remove("description");
    t.remove("extends");
    Ok((
        ProfileSummary {
            name: name.into(),
            path: path.into(),
            description: p.description,
            extends: p.extends,
        },
        t,
    ))
}

pub fn list_profiles(cfg: &Path) -> anyhow::Result<Vec<ProfileSummary>> {
    profile_names(cfg)?
        .into_iter()
        .map(|n| {
            let p = profile_path(cfg, &n)?;
            let t = read_table(&p)?.with_context(|| format!("missing profile {}", p.display()))?;
            read_profile(&p, &n, t).map(|(s, _)| s)
        })
        .collect()
}

fn missing_profile(cfg: &Path, name: &str, path: &Path) -> anyhow::Error {
    let avail = match profile_names(cfg) {
        Ok(ns) if !ns.is_empty() => ns.join(", "),
        Ok(_) => "(none)".into(),
        Err(e) => return e,
    };
    anyhow::anyhow!(
        "profile {name:?} was not found at {}; available profiles: {avail}; create it with `hya profile create {name}`",
        path.display()
    )
}

/// The profile whose state directory holds the default database and server: `--profile`,
/// then `HYA_PROFILE`, then the base config's `profile`. Project layers choose only a config
/// overlay; the state directory cannot depend on them because they are found through the db.
/// The profile a launch without `--profile` or `HYA_PROFILE` uses: `profile` in config.toml,
/// else `default`.
pub fn base_profile() -> anyhow::Result<String> {
    let cfg = active_config_path();
    match read_table(&cfg)
        .context("parse hya config.toml")?
        .as_ref()
        .and_then(|t| t.get("profile"))
    {
        Some(v) => Ok(v
            .as_str()
            .with_context(|| format!("profile must be a string in {}", cfg.display()))?
            .to_owned()),
        None => Ok("default".to_owned()),
    }
}

pub fn env_profile() -> Option<String> {
    std::env::var("HYA_PROFILE").ok().filter(|p| !p.is_empty())
}

pub fn state_profile() -> anyhow::Result<String> {
    let cfg = active_config_path();
    let name = match cli_profile().or_else(env_profile) {
        Some(n) => n,
        None => base_profile()?,
    };
    let path = profile_path(&cfg, &name)?;
    if name != "default" && !path.is_file() {
        return Err(missing_profile(&cfg, &name, &path));
    }
    Ok(name)
}

pub(super) fn profile_chain(
    cfg: &Path,
    name: &str,
    opt_default: bool,
) -> anyhow::Result<Vec<(ProfileSummary, toml::Table)>> {
    let (mut chain, mut cur): (Vec<(ProfileSummary, toml::Table)>, String) =
        (Vec::new(), name.into());
    loop {
        let path = profile_path(cfg, &cur)?;
        if let Some(i) = chain.iter().position(|(s, _)| s.name == cur) {
            let cyc: Vec<_> = chain[i..]
                .iter()
                .map(|(s, _)| s.name.as_str())
                .chain([cur.as_str()])
                .collect();
            anyhow::bail!("profile inheritance cycle: {}", cyc.join(" -> "));
        }
        ensure!(
            chain.len() < 8,
            "profile inheritance exceeds depth 8 at {cur:?}"
        );
        let Some(t) = read_table(&path)? else {
            if opt_default && chain.is_empty() && cur == "default" {
                break;
            }
            return Err(missing_profile(cfg, &cur, &path));
        };
        let (sum, t) = read_profile(&path, &cur, t)?;
        let next = sum.extends.clone();
        chain.push((sum, t));
        let Some(next) = next else { break };
        cur = next;
    }
    chain.reverse();
    Ok(chain)
}

pub fn show_profile(cfg: &Path, name: &str) -> anyhow::Result<ProfileDetail> {
    let (mut eff, mut prov, mut chain, mut sum) =
        (toml::Table::new(), LayerProvenance::new(), Vec::new(), None);
    for (p, t) in profile_chain(cfg, name, false)? {
        merge_layer(
            &mut eff,
            t,
            &mut prov,
            &CS::Profile {
                name: p.name.clone(),
                path: p.path.clone(),
            },
        );
        chain.push(p.name.clone());
        sum = Some(p);
    }
    Ok(ProfileDetail {
        summary: sum.context("missing profile")?,
        chain,
        effective: eff,
    })
}

pub(super) fn merge_layer(
    table: &mut toml::Table,
    higher: toml::Table,
    prov: &mut LayerProvenance,
    src: &CS,
) {
    fn walk(
        t: &mut toml::Table,
        h: toml::Table,
        prov: &mut LayerProvenance,
        src: &CS,
        path: &mut Vec<String>,
    ) {
        for (k, v) in h {
            path.push(k.clone());
            match (t.get_mut(&k), v) {
                (ex, TV::Table(ht)) if !ht.is_empty() => {
                    if !matches!(ex, Some(TV::Table(_))) {
                        prov.retain(|p, _| !p.starts_with(path));
                    }
                    let slot = t.entry(k).or_insert_with(|| TV::Table(toml::Table::new()));
                    if !slot.is_table() {
                        *slot = TV::Table(toml::Table::new());
                    }
                    if let Some(b) = slot.as_table_mut() {
                        prov.remove(path);
                        walk(b, ht, prov, src, path);
                    }
                }
                (Some(TV::Table(_)), TV::Table(_)) => {}
                (_, v) => {
                    prov.retain(|p, _| !p.starts_with(path));
                    prov.insert(path.clone(), vec![src.clone()]);
                    t.insert(k, v);
                }
            }
            path.pop();
        }
    }
    walk(table, higher, prov, src, &mut Vec::new());
}

pub(super) fn set_path(
    t: &mut toml::Table,
    prov: &mut LayerProvenance,
    keys: &[&str],
    val: TV,
    src: CS,
) {
    let nested = keys.iter().rev().fold(val, |acc, &k| {
        TV::Table(toml::Table::from_iter([(k.into(), acc)]))
    });
    if let TV::Table(tbl) = nested {
        merge_layer(t, tbl, prov, &src);
    }
}

pub(super) fn profile_override(profile: Option<&str>) -> Option<(String, CS)> {
    profile
        .map(str::to_owned)
        .or_else(cli_profile)
        .map(|n| (n, CS::Cli("--profile".into())))
        .or_else(|| env_profile().map(|n| (n, CS::Env("HYA_PROFILE".into()))))
}

// A pending edit must resolve relative paths and profiles against the real config path.
