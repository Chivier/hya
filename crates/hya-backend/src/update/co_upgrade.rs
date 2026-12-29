//! Upgrades of installed bundles that accompany a host release.
//!
//! One bundle that cannot be upgraded must not hold back the others or the host. The registry
//! commits a plan as a whole, so everything it would refuse is left out here, with a reason.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use futures::{StreamExt as _, stream};
use semver::Version;

use super::plan_file::{PlannedBundleEntry, SkippedBundle};
use crate::app::bundle_registry::{LoadedBundleRegistrySnapshot, validate_install_catalog};
use crate::bundle::{Bundle, PreparedRuntimeKind, TrustTier};
use crate::bundle_tooling::admin;
use crate::bundle_tooling::registry::{
    ArtifactTarget, BundleSpec, RegistryBundleManifest, RegistryClient, RegistryError,
    SelectedBundle, find_bundle, select, source_build::BuildOptions,
};
use crate::cli_args::UpdateBundlesMode;

const MANIFEST_CONCURRENCY: usize = 12;
const DOWNLOAD_CONCURRENCY: usize = 4;

pub(super) struct Request<'a> {
    pub(super) mode: UpdateBundlesMode,
    pub(super) snap: &'a LoadedBundleRegistrySnapshot,
    /// An unusable registry configuration leaves every eligible bundle as it is.
    pub(super) clients: Result<Vec<RegistryClient>>,
    /// Minimum versions the host release cannot run without.
    pub(super) minimums: &'a BTreeMap<String, Version>,
    pub(super) opts: &'a BuildOptions<'a>,
    pub(super) staging_dir: &'a Path,
    /// ABI replacements that are already part of the plan.
    pub(super) planned: &'a [PlannedBundleEntry],
}

struct Candidate {
    /// Installed version, or `None` for a prerequisite that is new to this installation.
    previous: Option<Version>,
    selected: SelectedBundle,
    requires: Vec<BundleSpec>,
    require_official: bool,
}

struct Staged {
    entry: PlannedBundleEntry,
    bundle: Bundle,
    requires: Vec<BundleSpec>,
}

/// Stages the newest compatible release of every eligible installed bundle, enabled or not:
/// all profiles share the installed files, and an upgrade keeps each profile's choice.
pub(super) async fn plan(
    req: &Request<'_>,
) -> Result<(Vec<PlannedBundleEntry>, Vec<SkippedBundle>)> {
    let mut failed = BTreeMap::new();
    let mut candidates = newer_releases(req, &mut failed).await;
    add_prerequisites(req, &mut candidates, &mut failed).await;

    let roots: BTreeSet<String> = candidates
        .iter()
        .filter(|(_, c)| c.previous.is_some())
        .map(|(id, _)| id.clone())
        .collect();
    let mut staged = BTreeMap::new();
    let downloads: Vec<_> = stream::iter(candidates.into_iter().enumerate())
        .map(|(i, (id, candidate))| async move {
            let path = req.staging_dir.join(format!("co-{i}.hyabundle"));
            let result = stage(req.opts, &id, candidate, &path).await;
            (id, result)
        })
        .buffered(DOWNLOAD_CONCURRENCY)
        .collect()
        .await;
    for (id, result) in downloads {
        match result {
            Ok(bundle) => {
                staged.insert(id, bundle);
            }
            Err(e) => {
                failed.insert(id, e);
            }
        }
    }

    let accepted = Selection::new(req, &staged, &failed)?.settle(&roots);
    let mut skipped = Vec::new();
    for l in &req.snap.bundles {
        let id = &l.record.bundle_id;
        let reason = accepted
            .rejected
            .get(id)
            .cloned()
            .or_else(|| failed.get(id).map(|e| format!("{e:#}")));
        let planned = accepted.ids.contains(id) || req.planned.iter().any(|e| e.bundle_id == *id);
        if let Some(min) = req.minimums.get(id)
            && !planned
            && l.record.version.parse::<Version>()? < *min
        {
            bail!(
                "required official bundle {id} >= {min} unavailable: {}",
                reason.as_deref().unwrap_or("no newer compatible release")
            );
        }
        if let Some(reason) = reason {
            skipped.push(SkippedBundle {
                bundle_id: id.clone(),
                reason,
            });
        }
    }
    let entries = staged
        .into_iter()
        .filter(|(id, _)| accepted.ids.contains(id))
        .map(|(_, s)| s.entry)
        .collect();
    Ok((entries, skipped))
}

async fn find(req: &Request<'_>, id: &str) -> Result<(RegistryClient, RegistryBundleManifest)> {
    match &req.clients {
        Ok(clients) => find_bundle(clients, id).await,
        Err(e) => bail!("{e:#}"),
    }
}

async fn newer_releases(
    req: &Request<'_>,
    failed: &mut BTreeMap<String, anyhow::Error>,
) -> BTreeMap<String, Candidate> {
    let eligible = req.snap.bundles.iter().filter(|l| {
        let id = &l.record.bundle_id;
        !req.planned.iter().any(|e| e.bundle_id == *id)
            && !crate::bundle::installed::is_retired(id)
            && (req.mode == UpdateBundlesMode::All
                || l.trust_tier == TrustTier::Official
                || req.minimums.contains_key(id))
    });
    let found: Vec<_> = stream::iter(eligible)
        .map(|l| async move { (l, find(req, &l.record.bundle_id).await) })
        .buffered(MANIFEST_CONCURRENCY)
        .collect()
        .await;
    let mut out = BTreeMap::new();
    for (l, found) in found {
        let id = &l.record.bundle_id;
        // Built locally or retired. The retirement check reports the latter.
        if let Err(e) = &found
            && matches!(e.downcast_ref(), Some(RegistryError::BundleNotFound(_)))
        {
            continue;
        }
        let candidate = found.and_then(|(registry, manifest)| {
            ensure!(
                manifest.publisher == l.record.publisher,
                "the registry lists it under publisher {}, not {}",
                manifest.publisher,
                l.record.publisher
            );
            let current = l.record.version.parse::<Version>()?;
            let candidate = candidate(
                registry,
                manifest,
                None,
                req.opts.target,
                l.trust_tier == TrustTier::Official,
            )?;
            let newer = candidate.selected.version.version.parse::<Version>()? > current;
            Ok(newer.then_some(Candidate {
                previous: Some(current),
                ..candidate
            }))
        });
        match candidate {
            Ok(Some(c)) => {
                out.insert(id.clone(), c);
            }
            Ok(None) => {}
            Err(e) => {
                failed.insert(id.clone(), e);
            }
        }
    }
    out
}

/// Adds the prerequisites that a newer release introduces.
async fn add_prerequisites(
    req: &Request<'_>,
    candidates: &mut BTreeMap<String, Candidate>,
    failed: &mut BTreeMap<String, anyhow::Error>,
) {
    let mut queue: Vec<(BundleSpec, bool)> = Vec::new();
    let enqueue = |queue: &mut Vec<_>, c: &Candidate| {
        queue.extend(c.requires.iter().map(|r| (r.clone(), c.require_official)));
    };
    for c in candidates.values() {
        enqueue(&mut queue, c);
    }
    while let Some((spec, require_official)) = queue.pop() {
        if candidates.contains_key(&spec.id)
            || failed.contains_key(&spec.id)
            || req
                .snap
                .bundles
                .iter()
                .any(|l| l.record.bundle_id == spec.id)
        {
            continue;
        }
        let found = find(req, &spec.id).await.and_then(|(registry, manifest)| {
            candidate(
                registry,
                manifest,
                spec.version.as_ref(),
                req.opts.target,
                require_official,
            )
        });
        match found {
            Ok(c) => {
                enqueue(&mut queue, &c);
                candidates.insert(spec.id, c);
            }
            Err(e) => {
                failed.insert(spec.id, e);
            }
        }
    }
}

fn candidate(
    registry: RegistryClient,
    manifest: RegistryBundleManifest,
    pin: Option<&Version>,
    target: &ArtifactTarget,
    require_official: bool,
) -> Result<Candidate> {
    let (version, artifact) = select(&manifest, pin, target)?;
    let requires = version
        .requires
        .iter()
        .map(|raw| raw.parse())
        .collect::<Result<_>>()?;
    Ok(Candidate {
        previous: None,
        selected: SelectedBundle {
            registry,
            manifest,
            version,
            artifact: Some(artifact),
        },
        requires,
        require_official,
    })
}

async fn stage(
    opts: &BuildOptions<'_>,
    id: &str,
    candidate: Candidate,
    path: &Path,
) -> Result<Staged> {
    let (bytes, provenance) = candidate
        .selected
        .acquire(opts, candidate.require_official)
        .await?;
    let public = admin::stage_and_inspect(&bytes)?;
    let bundle = public.prepared.bundle();
    candidate.selected.check_bundle_identity(bundle)?;
    if bundle
        .runtime()
        .is_some_and(|r| r.kind == PreparedRuntimeKind::Native)
    {
        crate::tool_loader::check_bundle_v3_compatibility(bundle)?;
    }
    fs::write(path, &bytes).with_context(|| format!("write {}", path.display()))?;
    Ok(Staged {
        entry: PlannedBundleEntry {
            bundle_id: id.to_owned(),
            version: bundle.identity().version.clone(),
            previous_version: candidate.previous.map(|v| v.to_string()),
            archive_path: path.to_owned(),
            sigstore_bundle_json: provenance.map(|p| p.sigstore_bundle_json().to_owned()),
            native_abi_required: false,
        },
        bundle: bundle.clone(),
        requires: candidate.requires,
    })
}

struct Settled {
    ids: BTreeSet<String>,
    rejected: BTreeMap<String, String>,
}

/// Chooses the staged releases that form a valid catalog with what stays installed.
struct Selection<'a> {
    /// The catalog without any of the staged releases, ABI replacements included.
    base: BTreeMap<String, Bundle>,
    staged: &'a BTreeMap<String, Staged>,
    failed: &'a BTreeMap<String, anyhow::Error>,
}

impl<'a> Selection<'a> {
    fn new(
        req: &Request<'_>,
        staged: &'a BTreeMap<String, Staged>,
        failed: &'a BTreeMap<String, anyhow::Error>,
    ) -> Result<Self> {
        let mut base: BTreeMap<_, _> = req
            .snap
            .bundles
            .iter()
            .map(|l| (l.record.bundle_id.clone(), l.prepared.bundle().clone()))
            .collect();
        for entry in req.planned {
            let public = admin::stage_and_inspect(&fs::read(&entry.archive_path)?)?;
            base.insert(entry.bundle_id.clone(), public.prepared.bundle().clone());
        }
        Ok(Self {
            base,
            staged,
            failed,
        })
    }

    fn settle(&self, roots: &BTreeSet<String>) -> Settled {
        let mut remaining: BTreeSet<&String> = roots
            .iter()
            .filter(|id| self.staged.contains_key(*id))
            .collect();
        let mut ids = BTreeSet::new();
        for id in &remaining {
            self.add(id, &mut ids);
        }
        if self.check(&ids).is_ok() {
            return Settled {
                ids,
                rejected: BTreeMap::new(),
            };
        }
        // Accept what works on its own. An accepted release can make room for another one.
        ids.clear();
        loop {
            let mut rejected = BTreeMap::new();
            let before = remaining.len();
            remaining.retain(|id| {
                let mut trial = ids.clone();
                self.add(id, &mut trial);
                match self.check(&trial) {
                    Ok(()) => {
                        ids = trial;
                        false
                    }
                    Err(e) => {
                        rejected.insert((*id).clone(), format!("{e:#}"));
                        true
                    }
                }
            });
            if remaining.len() == before || remaining.is_empty() {
                rejected.retain(|id, _| !ids.contains(id));
                return Settled { ids, rejected };
            }
        }
    }

    /// Adds `id` and the staged releases it requires.
    fn add(&self, id: &str, ids: &mut BTreeSet<String>) {
        if let Some(staged) = self.staged.get(id)
            && ids.insert(id.to_owned())
        {
            for dep in &staged.requires {
                self.add(&dep.id, ids);
            }
        }
    }

    fn check(&self, ids: &BTreeSet<String>) -> Result<()> {
        let mut catalog: BTreeMap<&str, &Bundle> =
            self.base.iter().map(|(id, b)| (id.as_str(), b)).collect();
        for id in ids {
            catalog.insert(id, &self.staged[id].bundle);
        }
        for id in ids {
            for dep in &self.staged[id].requires {
                let Some(found) = catalog.get(dep.id.as_str()) else {
                    return Err(match self.failed.get(&dep.id) {
                        Some(e) => anyhow!("{id} requires {}: {e:#}", dep.id),
                        None => anyhow!("{id} requires {}, which is not installed", dep.id),
                    });
                };
                let version = &found.identity().version;
                if let Some(pin) = &dep.version {
                    ensure!(
                        version.parse::<Version>()? == *pin,
                        "{id} requires {}@{pin}, but {version} is installed",
                        dep.id
                    );
                }
            }
        }
        validate_install_catalog(catalog.into_values(), None, &[], None)?;
        Ok(())
    }
}
