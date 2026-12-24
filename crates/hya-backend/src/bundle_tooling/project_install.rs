//! Project-scope bundle installs under `.hya/bundles`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::app::bundle_config::{BUNDLE_CONFIG_FILE_NAME, is_bundle_config_entry};
use crate::app::bundle_registry::{
    BundleInstallAction, BundleRegistryError, InstallScope, NamespaceInstallPolicy,
    check_reserved_agents, plan_install, validate_install_catalog,
};
use crate::app::project_bundles::{
    INSTALL_TIMES_FILE, ProjectBundleError, directory_source, install_times,
    list_project_bundle_dirs,
};
use crate::bundle::prepare::prepare_package;
use crate::bundle::{Bundle, BundleError, BundleSource, PreparedCatalog, SourceFile};

/// Installing may conflict with the registry or an occupied target. Reading
/// a local bundle directory does not require either of these operations.
#[derive(Debug, thiserror::Error)]
pub enum ProjectInstallError {
    #[error(transparent)]
    Registry(#[from] BundleRegistryError),
    #[error(transparent)]
    Source(#[from] ProjectBundleError),
    #[error(
        "PROJECT_BUNDLE_DIRECTORY_OCCUPIED: {path} exists and is not a project bundle for {bundle_id}; move or remove it first"
    )]
    DirectoryOccupied { path: PathBuf, bundle_id: String },
}

impl From<BundleError> for ProjectInstallError {
    fn from(error: BundleError) -> Self {
        Self::Source(error.into())
    }
}

#[derive(Clone, Debug)]
pub struct ProjectBundle {
    dir: PathBuf,
    prepared: Arc<PreparedCatalog>,
    bundle: Bundle,
}
#[derive(Debug)]
pub struct UnreadableProjectBundle {
    pub dir: PathBuf,
    pub error: ProjectBundleError,
}
#[derive(Clone, Debug)]
pub struct ProjectInstallPlan {
    pub incoming: ProjectBundle,
    pub target: PathBuf,
    pub action: BundleInstallAction,
    pub displaced: Vec<ProjectBundle>,
    pub cleanup_warnings: Vec<String>,
}

impl ProjectBundle {
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }
    pub(crate) fn prepared(&self) -> &PreparedCatalog {
        &self.prepared
    }
    pub(crate) fn bundle(&self) -> &Bundle {
        &self.bundle
    }
    #[must_use]
    pub fn bundle_id(&self) -> &str {
        &self.bundle.identity().id
    }
    pub(crate) fn version(&self) -> &str {
        &self.bundle.identity().version
    }
}

fn pio<T>(p: &Path, r: std::io::Result<T>) -> Result<T, ProjectBundleError> {
    r.map_err(|e| ProjectBundleError::io(p, &e))
}
fn prepare_one(dir: PathBuf, src: BundleSource) -> Result<ProjectBundle, ProjectBundleError> {
    let prepared = prepare_package(src)?;
    let b = prepared.bundle();
    Ok(ProjectBundle {
        dir,
        bundle: b.clone(),
        prepared: Arc::new(prepared),
    })
}
pub(crate) fn try_project_bundles(
    dir: &Path,
) -> Result<Vec<Result<ProjectBundle, UnreadableProjectBundle>>, ProjectBundleError> {
    let mut out: Vec<_> = list_project_bundle_dirs(dir)?
        .into_iter()
        .filter_map(|p| match directory_source(&p) {
            Ok(Some(s)) => Some(
                prepare_one(p.clone(), s)
                    .map_err(|error| UnreadableProjectBundle { dir: p, error }),
            ),
            Ok(None) => None,
            Err(error) => Some(Err(UnreadableProjectBundle { dir: p, error })),
        })
        .collect();
    out.sort_by(|a, b| match (a, b) {
        (Ok(l), Ok(r)) => (l.bundle_id(), l.dir()).cmp(&(r.bundle_id(), r.dir())),
        (Err(l), Err(r)) => l.dir.cmp(&r.dir),
        (Err(_), Ok(_)) => std::cmp::Ordering::Less,
        (Ok(_), Err(_)) => std::cmp::Ordering::Greater,
    });
    Ok(out)
}
#[must_use]
pub fn project_bundles(dir: &Path) -> Vec<Result<ProjectBundle, UnreadableProjectBundle>> {
    try_project_bundles(dir).unwrap_or_else(|error| {
        vec![Err(UnreadableProjectBundle {
            dir: dir.into(),
            error,
        })]
    })
}
fn without_config(files: &[SourceFile]) -> Vec<SourceFile> {
    files
        .iter()
        .filter(|f| !is_bundle_config_entry(f.path()))
        .cloned()
        .collect()
}
pub fn plan_project_install(
    dir: &Path,
    files: &[SourceFile],
    reserved: &[&str],
    policy: NamespaceInstallPolicy,
) -> Result<ProjectInstallPlan, ProjectInstallError> {
    let mut plans = plan_project_batch(dir, &[files], reserved, policy)?;
    Ok(plans.remove(0))
}

pub(crate) fn plan_project_batch(
    dir: &Path,
    packages: &[&[SourceFile]],
    reserved: &[&str],
    policy: NamespaceInstallPolicy,
) -> Result<Vec<ProjectInstallPlan>, ProjectInstallError> {
    let mut installed: Vec<_> = try_project_bundles(dir)?
        .into_iter()
        .filter_map(Result::ok)
        .collect();
    let mut plans = Vec::with_capacity(packages.len());
    let mut requested = BTreeSet::new();
    for files in packages {
        for f in *files {
            let p = f.path();
            if p.is_empty()
                || p.starts_with('/')
                || p.contains('\\')
                || p.split('/').any(|s| matches!(s, "" | "." | ".."))
            {
                return Err(BundleError::InvalidSourcePath {
                    source_name: "project-install".into(),
                    path: p.into(),
                }
                .into());
            }
        }
        let mut incoming = prepare_one(
            PathBuf::new(),
            BundleSource::new("project-install", without_config(files)),
        )?;
        let id = incoming.bundle_id().to_string();
        if !requested.insert(id.clone()) {
            return Err(BundleRegistryError::BundleRegistryData(format!(
                "batch installs {id} more than once"
            ))
            .into());
        }
        check_reserved_agents(incoming.bundle(), reserved)?;
        let plan = plan_install(
            installed
                .iter()
                .map(|b| (b.bundle(), b.prepared().digest())),
            incoming.bundle(),
            incoming.prepared().digest(),
            policy,
            InstallScope::Project,
        )?;
        if let Some(displaced) = plan.displaced.iter().find(|id| requested.contains(*id)) {
            return Err(BundleRegistryError::BundleRegistryData(format!(
                "bundle {id} would displace requested bundle {displaced}"
            ))
            .into());
        }
        let target = match installed.iter().find(|b| b.bundle_id() == id) {
            Some(b) => b.dir().to_path_buf(),
            None => {
                let path = dir.join(id.replace('/', "__"));
                if fs::symlink_metadata(&path).is_ok() || installed.iter().any(|b| b.dir() == path)
                {
                    return Err(ProjectInstallError::DirectoryOccupied {
                        path,
                        bundle_id: id,
                    });
                }
                path
            }
        };
        let displaced = installed
            .iter()
            .filter(|b| plan.displaced.iter().any(|d| d == b.bundle_id()))
            .cloned()
            .collect();
        incoming.dir.clone_from(&target);
        installed
            .retain(|b| b.bundle_id() != id && !plan.displaced.iter().any(|d| d == b.bundle_id()));
        installed.push(incoming.clone());
        plans.push(ProjectInstallPlan {
            incoming,
            target,
            action: plan.action,
            displaced,
            cleanup_warnings: Vec::new(),
        });
    }
    validate_install_catalog(installed.iter().map(ProjectBundle::bundle), None, &[], None)?;
    Ok(plans)
}

fn lock_installs(dir: &Path) -> Result<File, ProjectBundleError> {
    let path = dir.join(".bundle-install.lock");
    let lock = pio(
        &path,
        OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path),
    )?;
    pio(&path, lock.lock())?;
    Ok(lock)
}

pub fn install_project_bundle(
    dir: &Path,
    files: Vec<SourceFile>,
    reserved: &[&str],
    policy: NamespaceInstallPolicy,
) -> Result<ProjectInstallPlan, ProjectInstallError> {
    let mut plans = install_project_batch(dir, &[&files], reserved, policy)?;
    Ok(plans.remove(0))
}

pub(crate) fn install_project_batch(
    dir: &Path,
    packages: &[&[SourceFile]],
    reserved: &[&str],
    policy: NamespaceInstallPolicy,
) -> Result<Vec<ProjectInstallPlan>, ProjectInstallError> {
    pio(dir, fs::create_dir_all(dir))?;
    let _lock = lock_installs(dir)?;
    let mut plans = plan_project_batch(dir, packages, reserved, policy)?;
    let parent = dir.parent().unwrap_or(dir);
    let staging = pio(
        parent,
        tempfile::Builder::new()
            .prefix(".bundle-install-")
            .tempdir_in(parent),
    )?;
    let mut staged = Vec::new();
    let mut paths_to_move = Vec::new();
    for (i, (plan, files)) in plans.iter().zip(packages).enumerate() {
        if plan.action == BundleInstallAction::Unchanged {
            continue;
        }
        let source = staging.path().join(format!("incoming-{i}"));
        for f in without_config(files) {
            let path = source.join(f.path());
            if let Some(parent) = path.parent() {
                pio(parent, fs::create_dir_all(parent))?;
            }
            pio(&path, fs::write(&path, f.bytes()))?;
        }
        let cfg = plan.target.join(BUNDLE_CONFIG_FILE_NAME);
        if cfg.is_file() {
            pio(&cfg, fs::copy(&cfg, source.join(BUNDLE_CONFIG_FILE_NAME)))?;
        }
        paths_to_move.extend(plan.displaced.iter().map(ProjectBundle::dir));
        if plan.target.exists() {
            paths_to_move.push(&plan.target);
        }
        staged.push((source, &plan.target));
    }

    let times_file = dir.join(INSTALL_TIMES_FILE);
    let mut times = install_times(dir)?;
    let recorded = times.clone();
    // Also after the clock went back, the last install is the newest.
    let next = times.values().max().map_or(0, |t| t.saturating_add(1));
    let mut now = hya_domain::domain::now_millis().max(next);
    for plan in &plans {
        for displaced in &plan.displaced {
            times.remove(displaced.bundle_id());
        }
        // An update keeps its time, and with it its place among other providers.
        if plan.action == BundleInstallAction::Install {
            times.insert(plan.incoming.bundle_id().to_owned(), now);
            now = now.saturating_add(1);
        }
    }
    if times != recorded {
        let source = staging.path().join(INSTALL_TIMES_FILE);
        pio(&source, write_install_times(&source, &times))?;
        if times_file.exists() {
            paths_to_move.push(&times_file);
        }
        staged.push((source, &times_file));
    }

    // All files are staged before moving anything. Roll back each successful rename
    // in reverse order if publishing any member fails.
    let mut moves = Vec::new();
    let result = (|| {
        for (i, original) in paths_to_move.into_iter().enumerate() {
            let backup = staging.path().join(format!("backup-{i}"));
            pio(original, fs::rename(original, &backup))?;
            moves.push((original.to_path_buf(), backup));
        }
        for (source, target) in staged {
            pio(target, fs::rename(&source, target))?;
            moves.push((source, target.clone()));
        }
        Ok::<_, ProjectBundleError>(())
    })();
    if let Err(error) = result {
        let failed: Vec<_> = moves
            .iter()
            .rev()
            .filter_map(|(from, to)| {
                fs::rename(to, from)
                    .err()
                    .map(|e| format!("restore {}: {e}", from.display()))
            })
            .collect();
        if failed.is_empty() {
            return Err(error.into());
        }
        let path = staging.keep();
        return Err(ProjectBundleError::Io {
            detail: format!("{error}; rollback failed: {}", failed.join("; ")),
            path,
        }
        .into());
    }
    let path = staging.path().to_path_buf();
    if let Err(error) = staging.close() {
        plans[0]
            .cleanup_warnings
            .push(format!("remove {}: {error}", path.display()));
    }
    Ok(plans)
}
fn write_install_times(path: &Path, times: &BTreeMap<String, i64>) -> std::io::Result<()> {
    let mut text = serde_json::to_string_pretty(times)?;
    text.push('\n');
    fs::write(path, text)
}

pub(crate) fn find_project_bundle(
    dir: &Path,
    id: &str,
) -> Result<ProjectBundle, ProjectInstallError> {
    try_project_bundles(dir)?
        .into_iter()
        .filter_map(Result::ok)
        .find(|b| b.bundle_id() == id)
        .ok_or_else(|| {
            BundleRegistryError::BundleNotFound {
                bundle_id: id.into(),
            }
            .into()
        })
}
pub fn remove_project_bundle(dir: &Path, id: &str) -> Result<ProjectBundle, ProjectInstallError> {
    let _lock = dir.is_dir().then(|| lock_installs(dir)).transpose()?;
    let b = find_project_bundle(dir, id)?;
    let mut times = install_times(dir)?;
    pio(b.dir(), fs::remove_dir_all(b.dir()))?;
    if times.remove(id).is_some() {
        let path = dir.join(INSTALL_TIMES_FILE);
        pio(&path, write_install_times(&path, &times))?;
    }
    Ok(b)
}
