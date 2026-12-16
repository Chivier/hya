//! Resolve and merge external and inline configuration for a bundle.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail};
use sha2::{Digest as _, Sha256};

pub(crate) const BUNDLE_CONFIG_FILE_NAME: &str = "config.toml";
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum BundleConfigScope<'a> {
    User,
    Project(&'a Path),
}
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub(crate) struct BundleConfigLocation {
    dir: PathBuf,
    file: PathBuf,
    base: PathBuf,
    id: String,
    #[serde(skip)]
    inline: Option<toml::Table>,
    #[serde(skip)]
    snapshot: bool,
}
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct BundleConfigResolver {
    config_file: PathBuf,
    project: BTreeMap<String, PathBuf>,
    inline: Option<BTreeMap<String, toml::Table>>,
}

impl BundleConfigLocation {
    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }
    pub(crate) fn file(&self) -> &Path {
        &self.file
    }
    pub(crate) fn env(&self) -> BTreeMap<String, String> {
        BTreeMap::from([
            (
                "HYA_BUNDLE_CONFIG_DIR".into(),
                self.dir.to_string_lossy().into_owned(),
            ),
            (
                "HYA_BUNDLE_CONFIG_FILE".into(),
                self.file.to_string_lossy().into_owned(),
            ),
        ])
    }
    fn layers(&self) -> anyhow::Result<(Option<toml::Table>, Option<toml::Table>)> {
        let ext = match std::fs::read_to_string(&self.file) {
            Ok(raw) => Some(toml::from_str(&raw).map_err(|e| {
                anyhow::anyhow!(
                    "parse {}: {}",
                    self.file.display(),
                    crate::app::config::format_toml_error(&e, &raw)
                )
            })?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e).with_context(|| format!("read {}", self.file.display())),
        };
        let inl = if self.snapshot {
            self.inline.clone()
        } else {
            crate::app::config::EngineSettings::load_existing_at(&self.base)?
                .file
                .bundles
                .inline
                .remove(&self.id)
        };
        Ok((ext, inl))
    }
    fn effective(&self) -> anyhow::Result<(Option<toml::Table>, bool)> {
        let (ext, inl) = self.layers()?;
        let Some(mut eff) = ext.or_else(|| inl.as_ref().map(|_| toml::Table::new())) else {
            return Ok((None, false));
        };
        let had = inl.is_some();
        if let Some(i) = inl {
            merge_tables(&mut eff, i);
        }
        let interp = eff.iter_mut().try_fold(false, |c, (_, v)| {
            Ok::<_, anyhow::Error>(c | interpolate(v)?)
        })?;
        Ok((Some(eff), had || interp))
    }
    pub(crate) fn materialize(&self, root: &Path) -> anyhow::Result<Self> {
        let (eff, needs) = self.effective()?;
        if let Some(eff) = eff.filter(|_| needs) {
            let file = root.join(".hya-effective-config.toml");
            crate::app::files::atomic_replace(&file, &toml::to_string(&eff)?)?;
            return Ok(Self {
                file,
                ..self.clone()
            });
        }
        Ok(self.clone())
    }
    pub(crate) fn content_digest(&self) -> Option<[u8; 32]> {
        let (e, i) = self.layers().ok()?;
        (e.is_some() || i.is_some())
            .then(|| {
                serde_json::to_vec(&(e, i))
                    .ok()
                    .map(|b| Sha256::digest(b).into())
            })
            .flatten()
    }
}

impl BundleConfigResolver {
    pub fn new(config_file: PathBuf, project: BTreeMap<String, PathBuf>) -> Self {
        Self {
            config_file,
            project,
            inline: None,
        }
    }
    pub(crate) fn with_inline(mut self, inline: BTreeMap<String, toml::Table>) -> Self {
        self.inline = Some(inline);
        self
    }
    pub(crate) fn read(&self, id: &str) -> anyhow::Result<serde_json::Value> {
        Ok(serde_json::to_value(self.location(id)?.effective()?.0)?)
    }
    pub(crate) fn location(&self, id: &str) -> anyhow::Result<BundleConfigLocation> {
        let scope = self
            .project
            .get(id)
            .map_or(BundleConfigScope::User, |d| BundleConfigScope::Project(d));
        let mut loc = bundle_config_location(&self.config_file, id, scope)?;
        if let Some(inline) = &self.inline {
            loc.snapshot = true;
            loc.inline = inline.get(id).cloned();
        }
        Ok(loc)
    }
}

pub(crate) fn bundle_config_location(
    cfg: &Path,
    id: &str,
    scope: BundleConfigScope<'_>,
) -> anyhow::Result<BundleConfigLocation> {
    let (ns, name) = split_bundle_id(id)?;
    let (dir, fname) = match scope {
        BundleConfigScope::User => (
            user_bundle_config_root(cfg).join(ns),
            format!("{name}.toml"),
        ),
        BundleConfigScope::Project(d) => (d.to_owned(), BUNDLE_CONFIG_FILE_NAME.to_owned()),
    };
    let dir = std::path::absolute(&dir)
        .with_context(|| format!("resolve bundle config dir {}", dir.display()))?;
    Ok(BundleConfigLocation {
        file: dir.join(fname),
        dir,
        base: cfg.to_owned(),
        id: id.to_owned(),
        inline: None,
        snapshot: false,
    })
}
pub(crate) fn user_bundle_config_root(cfg: &Path) -> PathBuf {
    cfg.parent()
        .unwrap_or_else(|| Path::new(""))
        .join("bundles")
}
pub(crate) fn is_bundle_config_entry(rel: &str) -> bool {
    rel == BUNDLE_CONFIG_FILE_NAME
        || rel
            .strip_prefix('.')
            .and_then(|r| r.strip_prefix(BUNDLE_CONFIG_FILE_NAME))
            .is_some_and(|r| r.starts_with('.'))
}
pub(crate) fn split_bundle_id(id: &str) -> anyhow::Result<(&str, &str)> {
    if crate::bundle::validation::is_bundle_identity(id)
        && let Some((ns, n)) = id.split_once('/')
        && !matches!(ns, "." | "..")
        && !matches!(n, "." | "..")
    {
        return Ok((ns, n));
    }
    bail!("invalid bundle identity `{id}`; expected ASCII <namespace>/<name>")
}
pub(crate) fn expand_vars(v: &str, root: &Path, cfg_file: &Path, cfg_dir: &Path) -> String {
    let r = root.to_string_lossy();
    v.replace("${BUNDLE_ROOT}", &r)
        .replace("${CLAUDE_PLUGIN_ROOT}", &r)
        .replace("${BUNDLE_CONFIG_DIR}", &cfg_dir.to_string_lossy())
        .replace("${BUNDLE_CONFIG_FILE}", &cfg_file.to_string_lossy())
}
pub(crate) fn argv_vars(
    cmd: &[String],
    root: &Path,
    cfg_file: &Path,
    cfg_dir: &Path,
) -> Vec<String> {
    cmd.iter()
        .map(|a| {
            let exp = expand_vars(a, root, cfg_file, cfg_dir);
            let p = Path::new(&exp);
            if p.is_relative() && root.join(p).is_file() {
                root.join(p).to_string_lossy().into_owned()
            } else {
                exp
            }
        })
        .collect()
}
pub(crate) fn resolve_process_command(
    namespace: &str,
    proc: &crate::bundle::PreparedProcessExtension,
    root: &Path,
    cfg_file: &Path,
    cfg_dir: &Path,
) -> Result<(Vec<String>, crate::plugin::messages::PluginKindWire), crate::core_kernel::CoreError> {
    use crate::bundle::PreparedProcessKind;
    use crate::plugin::messages::PluginKindWire;
    let mut cmd = argv_vars(&proc.command, root, cfg_file, cfg_dir);
    let kind = match proc.kind {
        PreparedProcessKind::Rust => PluginKindWire::Rust,
        PreparedProcessKind::Bun => {
            if cmd.first().is_some_and(|p| p == "bun")
                && let Some(bun) = crate::app::plugins::find_bun()
            {
                cmd[0] = bun.to_string_lossy().into_owned();
            }
            PluginKindWire::Bun
        }
        PreparedProcessKind::Claude => {
            let bun = crate::app::plugins::find_bun().ok_or_else(|| {
                crate::core_kernel::CoreError::Invalid("Claude bundle requires Bun".into())
            })?;
            let adapter = crate::app::plugins::claude_adapter_dir().join("src/main.ts");
            let mut runner = vec![
                bun.to_string_lossy().into_owned(),
                "run".into(),
                adapter.to_string_lossy().into_owned(),
                "--plugin-id".into(),
                namespace.into(),
            ];
            runner.append(&mut cmd);
            cmd = runner;
            PluginKindWire::Claude
        }
    };
    Ok((cmd, kind))
}
fn merge_tables(base: &mut toml::Table, higher: toml::Table) {
    for (k, v) in higher {
        match (base.get_mut(&k), v) {
            (Some(toml::Value::Table(b)), toml::Value::Table(h)) => merge_tables(b, h),
            (_, v) => {
                base.insert(k, v);
            }
        }
    }
}
fn interpolate(v: &mut toml::Value) -> anyhow::Result<bool> {
    match v {
        toml::Value::String(raw) => {
            let exp = crate::app::config::resolve_secret(raw)?;
            let c = exp != *raw;
            *raw = exp;
            Ok(c)
        }
        toml::Value::Table(t) => t
            .iter_mut()
            .try_fold(false, |c, (_, x)| Ok(c | interpolate(x)?)),
        toml::Value::Array(a) => a.iter_mut().try_fold(false, |c, x| Ok(c | interpolate(x)?)),
        _ => Ok(false),
    }
}
