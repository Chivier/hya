//! Bundle-contributed `hya` CLI commands and offline read-only native API dispatch.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::app::bundle_registry::{
    BundleCliCacheEntry, BundleProfileOverrides, BundleRegistry, bundle_registry_path,
};
use crate::app::installed_bundle_refresh::{
    ActiveBundles, PrerequisiteFailures, UnmetPrerequisites, bundle_requirements,
    partition_prerequisites, resolve_active_bundles, retain_satisfied,
};
use crate::app::project_bundles::{
    bundle_manifests_are_local, contained_bundle_root, prepare_project_bundle_dir,
};
use crate::bundle::{
    ApiScope, Bundle, BundleCatalog, CliCommand, PreparedCatalog, PreparedRuntimeKind,
};
use crate::engine::BundleApiReply;
use crate::tool::host_runtime::{
    HostError, HostProcessKind, HostRuntimeContext, ScopeCatalogSnapshot, ports::OfflineCatalogRead,
};
use anyhow::Context as _;
use futures::future::BoxFuture;
use hya_native_v3_wire::domain::SessionId;
use serde_json::Value;
use sha2::{Digest as _, Sha256};

#[derive(Clone, Debug)]
pub(crate) struct CliContribution {
    pub bundle: String,
    pub command: CliCommand,
}
#[derive(Default)]
pub(crate) struct CliResolution {
    pub(crate) active: Vec<CliContribution>,
    pub(crate) inactive: Vec<(BundleCliCacheEntry, UnmetPrerequisites)>,
    profile_lookup: Option<ProfileLookup>,
}
struct ProfileLookup {
    registry: BundleRegistry,
    selection_override: Option<crate::bundle::BuiltinBundleSelection>,
    current: String,
    entries: Vec<BundleCliCacheEntry>,
}

impl CliResolution {
    pub(crate) async fn profile_hints(
        &self,
        parent: &[String],
        name: &str,
    ) -> anyhow::Result<Vec<(String, String)>> {
        let Some(lookup) = &self.profile_lookup else {
            return Ok(Vec::new());
        };
        let config = super::config::active_config_path();
        let matches = |entry: &BundleCliCacheEntry| {
            entry
                .cli
                .iter()
                .any(|cmd| cmd.parent == parent && cmd.name == name)
        };
        let profiles: BTreeSet<_> = lookup
            .entries
            .iter()
            .filter(|e| matches(e))
            .filter_map(|e| e.dedicated_profile.as_deref())
            .filter(|profile| {
                *profile != lookup.current
                    && super::config::profile_path(&config, profile).is_ok_and(|p| p.is_file())
            })
            .collect();
        let mut hints = Vec::new();
        for profile in profiles {
            let configured;
            let selection = match &lookup.selection_override {
                Some(selection) => selection,
                None => {
                    configured =
                        super::config::configured_builtin_bundles_for_profile(&config, profile)
                            .with_context(|| {
                                format!("load bundle selection for profile {profile}")
                            })?;
                    &configured
                }
            };
            let overrides = lookup.registry.profile_overrides(profile).await?;
            let (active, _) = resolve_cli_entries(&lookup.entries, selection, profile, &overrides);
            hints.extend(
                active
                    .into_iter()
                    .filter(|e| e.dedicated_profile.as_deref() == Some(profile) && matches(e))
                    .map(|e| (e.bundle_id.clone(), profile.to_owned())),
            );
        }
        Ok(hints)
    }
}
struct ReadOnlyCliHostRuntime {
    config_file: PathBuf,
    runtime_context: Option<HostRuntimeContext>,
    snapshot: ScopeCatalogSnapshot,
}

pub(crate) async fn cli_contributions_for(
    bare: bool,
    bundles: Option<&str>,
    pure: bool,
) -> anyhow::Result<Vec<CliContribution>> {
    Ok(cli_resolution_for(bare, bundles, pure).await?.active)
}

pub(crate) async fn cli_resolution_for(
    bare: bool,
    bundles: Option<&str>,
    pure: bool,
) -> anyhow::Result<CliResolution> {
    if bare && bundles.is_some() {
        return Ok(CliResolution::default());
    }
    let selection_override = super::config::selection_override(bare, bundles)?;
    let path = bundle_registry_path();
    let configured;
    let selection = match &selection_override {
        Some(selection) => selection,
        None => {
            configured = super::config::configured_builtin_bundles()?;
            &configured
        }
    };
    if pure || selection_override.as_ref().is_some_and(|s| s.is_bare()) || !path.is_file() {
        return Ok(CliResolution::default());
    }
    let reg = BundleRegistry::connect(&path.to_string_lossy())
        .await
        .context("open bundle registry")?;
    let profile = crate::app::config::state_profile()?;
    let (overrides, all) = (
        reg.profile_overrides(&profile)
            .await
            .context("read bundle profile overrides")?,
        reg.verified_cli_entries()
            .await
            .context("read verified bundle CLI contributions")?,
    );
    let (active, inactive) = resolve_cli_entries(&all, selection, &profile, &overrides);
    Ok(CliResolution {
        active: active
            .into_iter()
            .flat_map(|e| {
                e.cli.iter().map(|c| CliContribution {
                    bundle: e.bundle_id.clone(),
                    command: c.clone(),
                })
            })
            .collect(),
        inactive: inactive
            .into_iter()
            .map(|(e, unmet)| (e.clone(), unmet))
            .collect(),
        profile_lookup: Some(ProfileLookup {
            registry: reg,
            selection_override,
            current: profile,
            entries: all,
        }),
    })
}

fn resolve_cli_entries<'a>(
    entries: &'a [BundleCliCacheEntry],
    selection: &crate::bundle::BuiltinBundleSelection,
    profile: &str,
    overrides: &BundleProfileOverrides,
) -> (
    Vec<&'a BundleCliCacheEntry>,
    Vec<(&'a BundleCliCacheEntry, UnmetPrerequisites)>,
) {
    let (enabled, off): (Vec<_>, Vec<_>) = entries.iter().partition(|e| {
        selection.is_enabled(&e.bundle_id)
            && overrides.allows(profile, &e.bundle_id, e.dedicated_profile.as_deref())
    });
    fn requirements(
        e: &BundleCliCacheEntry,
    ) -> crate::app::installed_bundle_refresh::Requirements<'_> {
        (&e.bundle_id, e.overrides.as_deref(), &e.requires)
    }
    let mut blocked = PrerequisiteFailures::default();
    blocked.add_disabled(off, requirements);
    partition_prerequisites(enabled, &blocked, requirements)
}
#[allow(clippy::too_many_arguments)]
pub(crate) async fn invoke_read_only_bundle_api_for(
    bid: &str,
    aid: &str,
    body: Value,
    cwd: PathBuf,
    roots: Vec<PathBuf>,
    bare: bool,
    bundles: Option<&str>,
    pure: bool,
) -> anyhow::Result<Option<BundleApiReply>> {
    invoke_offline(bid, aid, body, cwd, roots, bare, bundles, pure, true).await
}
pub(crate) async fn invoke_stateless_bundle_api_for(
    bid: &str,
    aid: &str,
    body: Value,
    cwd: PathBuf,
    bare: bool,
    bundles: Option<&str>,
    pure: bool,
) -> anyhow::Result<Option<BundleApiReply>> {
    invoke_offline(bid, aid, body, cwd, Vec::new(), bare, bundles, pure, false).await
}
#[allow(clippy::too_many_arguments)]
async fn invoke_offline(
    bid: &str,
    aid: &str,
    body: Value,
    cwd: PathBuf,
    roots: Vec<PathBuf>,
    bare: bool,
    bundles: Option<&str>,
    pure: bool,
    read_only: bool,
) -> anyhow::Result<Option<BundleApiReply>> {
    let sel = super::config::builtin_selection_for(bare, bundles)?;
    let active = resolve_active_bundles(&sel, pure)
        .await
        .context("resolve active bundles")?;
    let target = active
        .installed
        .iter()
        .flat_map(PreparedCatalog::bundles)
        .find(|b| b.identity().id == bid)
        .with_context(|| format!("bundle `{bid}` is not active"))?;
    let Some(rt) = target
        .runtime()
        .filter(|rt| rt.kind == PreparedRuntimeKind::Native)
    else {
        return Ok(None);
    };
    crate::bundle::require_native_abi(bid, rt.abi_version)?;
    let config_file = crate::app::config::active_config_path();
    let runtime_context = if pure {
        None
    } else {
        Some(super::runtime::resolve_host_runtime_context(
            &config_file,
            super::config::state_profile()?,
            HostProcessKind::Cli,
        )?)
    };
    let host = ReadOnlyCliHostRuntime {
        config_file,
        runtime_context,
        snapshot: build_read_only_scope_snapshot(&active, &cwd, &roots, pure || sel.is_bare())?,
    };
    #[cfg(unix)]
    {
        let loaded = crate::app::native_v3::load_read_only(target, host)?;
        invoke_and_shutdown(target, loaded, aid, body, !read_only).await
    }
    #[cfg(not(unix))]
    {
        crate::tool_loader::load_bundle_v3(target)?;
        unreachable!("the loader requires Unix")
    }
}
#[cfg(unix)]
async fn invoke_and_shutdown(
    target: &Bundle,
    loaded: crate::tool_loader::LoadedV3,
    aid: &str,
    body: Value,
    stateless: bool,
) -> anyhow::Result<Option<BundleApiReply>> {
    let reply = invoke_v3_global(target, &loaded, aid, body, stateless).await;
    loaded.shutdown().await;
    reply
}

#[cfg(unix)]
async fn invoke_v3_global(
    b: &Bundle,
    loaded: &crate::tool_loader::LoadedV3,
    aid: &str,
    body: Value,
    stateless: bool,
) -> anyhow::Result<Option<BundleApiReply>> {
    let (bid, missing) = (&b.identity().id, || {
        format!(
            "bundle `{}` serves no API endpoint `{aid}`",
            b.identity().id
        )
    });
    let (apis, prov) = crate::app::native_v3::PeerSource::Eager(loaded)
        .apis(b)?
        .with_context(missing)?;
    let src = crate::engine::SourceApis::from_provider(apis, prov);
    let ep = src
        .apis()
        .iter()
        .find(|e| e.id == aid)
        .with_context(missing)?;
    if ep.scope != ApiScope::Global {
        if stateless {
            return Ok(None);
        }
        anyhow::bail!("database: read route `{bid}` `{aid}` must be Global-scoped");
    }
    let reply = src
        .invoke(crate::engine::BundleApiCall {
            bundle: bid.clone(),
            method: ep.method,
            session: None,
            path: ep.path.as_str().into(),
            query: BTreeMap::new(),
            body,
        })
        .await?;
    Ok(Some(BundleApiReply {
        status: reply.status,
        body: reply.body,
    }))
}

fn build_read_only_scope_snapshot(
    active: &ActiveBundles,
    cwd: &Path,
    roots: &[PathBuf],
    pure: bool,
) -> anyhow::Result<ScopeCatalogSnapshot> {
    let mut diags: Vec<String> = active
        .unreadable
        .iter()
        .map(|(id, e)| format!("installed bundle {id}: {e}"))
        .collect();
    diags.extend(
        active
            .unsatisfied
            .iter()
            .map(|(_, warning)| warning.clone()),
    );
    let perms =
        crate::app::config::PermissionsStore::open(crate::app::config::active_permissions_path()?)?
            .snapshot();
    let trust = crate::app::config::permissions_file::runtime_roots_trust(&perms, roots);
    anyhow::ensure!(
        !trust.has_blocked && !crate::app::config::permissions_file::path_is_blocked(&perms, cwd)?,
        "project trust is set to none in permissions.toml; run `hya trust <path> limited|all` to allow opening"
    );
    let workdir =
        crate::engine::catalog_scope::trusted_workdir(cwd, roots, &trust.trusted_all_roots)
            .then_some(cwd);
    let trusted_dirs =
        crate::engine::catalog_scope::inert_catalog_dirs(workdir, &trust.trusted_all_roots);
    let mut pcats = Vec::new();
    let mut blocked = active.prerequisite_failures.clone();
    if !pure {
        let profile = super::config::state_profile()?;
        let (mut sids, mut sns) = (BTreeSet::new(), BTreeSet::new());
        for root in &trust.trusted_all_roots {
            let Ok(Some(dir)) = contained_bundle_root(root).map_err(|e| {
                diags.push(format!("project bundle root {}: {e}", root.display()));
                e
            }) else {
                continue;
            };
            let mut dirs = Vec::new();
            match std::fs::read_dir(&dir) {
                Ok(es) => {
                    for e in es {
                        match e {
                            Ok(e) if e.file_type().is_ok_and(|t| t.is_dir()) => dirs.push(e.path()),
                            Ok(_) => {}
                            Err(e) => diags
                                .push(format!("project bundle {}: read entry: {e}", dir.display())),
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => {
                    diags.push(format!(
                        "project bundle {}: read directory: {e}",
                        dir.display()
                    ));
                    continue;
                }
            }
            dirs.sort_unstable();
            for d in dirs {
                let disabled = bundle_manifests_are_local(&d)
                    && crate::bundle::prepare::read_bundle_identity(&d)
                        .ok()
                        .is_some_and(|(id, _)| active.profile_overrides.disabled.contains(&id));
                match prepare_project_bundle_dir(&d) {
                    Ok(c) => {
                        let (id, ns) = (
                            c.bundle().identity().id.clone(),
                            c.bundle().namespace().to_string(),
                        );
                        if !active.profile_overrides.allows_bundle(&profile, c.bundle()) {
                            blocked.add_disabled([&c], |c| bundle_requirements(c.bundle()));
                        } else if !sids.contains(&id) && !sns.contains(&ns) {
                            sids.insert(id);
                            sns.insert(ns);
                            pcats.push(c);
                        }
                    }
                    Err(e) if !disabled => {
                        diags.push(format!("project bundle {}: {e}", d.display()))
                    }
                    Err(_) => {}
                }
            }
        }
    }
    let pb: Vec<_> = pcats.iter().map(|c| c.bundle()).collect();
    let (refs, unsat) = retain_satisfied(
        active
            .installed
            .iter()
            .filter(|c| {
                let b = c.bundle();
                !pb.iter()
                    .any(|p| p.identity().id == b.identity().id || p.namespace() == b.namespace())
            })
            .chain(pcats.iter())
            .collect(),
        &mut blocked,
    );
    diags.extend(unsat.into_iter().map(|(_, w)| w));
    let bcat = BundleCatalog::from_verified_catalogs(&refs)
        .context("build read-only scope bundle catalog")?;
    let mut h = Sha256::new();
    h.update(b"hya.read-only-cli-scope/v1\0");
    for r in &trusted_dirs {
        h.update(r.as_os_str().as_encoded_bytes());
        h.update(b"\0");
    }
    let bundles: Vec<Bundle> = bcat
        .bundles()
        .iter()
        .map(|b| {
            h.update(b.identity().id.as_bytes());
            h.update(b"=");
            h.update(b.digest().as_bytes());
            h.update(b"\0");
            (**b).clone()
        })
        .collect();
    Ok(ScopeCatalogSnapshot {
        workdir: cwd.to_path_buf(),
        project_roots: trusted_dirs.into_iter().map(Path::to_path_buf).collect(),
        bundles,
        runtime_fingerprint: hex::encode(h.finalize()),
        diagnostics: diags,
    })
}

impl OfflineCatalogRead for ReadOnlyCliHostRuntime {
    fn get_bundle<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<Option<Bundle>, HostError>> {
        Box::pin(async move {
            Ok(self
                .snapshot
                .bundles
                .iter()
                .find(|b| b.identity().id == id)
                .cloned())
        })
    }
    fn bundle_config<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<Value, HostError>> {
        Box::pin(async move {
            crate::app::bundle_config::BundleConfigResolver::new(
                self.config_file.clone(),
                Default::default(),
            )
            .read(id)
            .map_err(|e| HostError::InvalidInput(format!("{e:#}")))
        })
    }
    fn runtime_context(&self) -> BoxFuture<'_, Result<Option<HostRuntimeContext>, HostError>> {
        Box::pin(async move { Ok(self.runtime_context.clone()) })
    }
    fn resolve_scope_catalog<'a>(
        &'a self,
        _: Option<SessionId>,
        _: Option<&'a Path>,
    ) -> BoxFuture<'a, Result<ScopeCatalogSnapshot, HostError>> {
        Box::pin(async move { Ok(self.snapshot.clone()) })
    }
}

#[cfg(all(test, unix))]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use hya_native_v3_wire::domain::bundle::AgentRole;

    #[tokio::test]
    async fn offline_non_global_and_missing_routes_finish_the_peer() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = &crate::app::native_v3::test_host_catalog().bundles()[0];
        for (endpoint, stateless, expected_error) in [
            ("offer", true, None),
            ("offer", false, Some("must be Global-scoped")),
            ("missing", true, Some("serves no API endpoint")),
        ] {
            let host = ReadOnlyCliHostRuntime {
                config_file: dir.path().join("config.toml"),
                runtime_context: None,
                snapshot: ScopeCatalogSnapshot {
                    workdir: dir.path().into(),
                    project_roots: vec![],
                    bundles: vec![bundle.clone()],
                    runtime_fingerprint: "offline".into(),
                    diagnostics: vec![],
                },
            };
            let loaded = crate::app::native_v3::load_read_only(bundle, host).unwrap();
            let report = loaded.shutdown_result();
            let result =
                invoke_and_shutdown(bundle, loaded, endpoint, Value::Null, stateless).await;
            if let Some(error) = expected_error {
                let message = result.err().unwrap().to_string();
                assert!(message.contains(error), "{message}");
            } else {
                assert!(result.unwrap().is_none());
            }
            let report = report.borrow().clone().unwrap();
            assert!(report.service_errors.is_empty());
            assert_eq!((report.leaked_handles, report.leaked_slabs), (0, 0));
        }
    }

    #[tokio::test]
    async fn offline_snapshot_does_not_grant_extension_dispatch() {
        let dir = tempfile::tempdir().unwrap();
        let id = "test/cli";
        let bundle = crate::fixtures::agent_bundle(
            id.into(),
            "1.0.0",
            "digest".into(),
            crate::fixtures::prepared_agent("main", AgentRole::Main),
        );
        let snapshot = ScopeCatalogSnapshot {
            workdir: dir.path().into(),
            project_roots: Vec::new(),
            bundles: vec![bundle.clone()],
            runtime_fingerprint: "snapshot".into(),
            diagnostics: Vec::new(),
        };
        let host = ReadOnlyCliHostRuntime {
            config_file: dir.path().join("config.toml"),
            runtime_context: None,
            snapshot: snapshot.clone(),
        };
        assert_eq!(host.get_bundle(id).await.unwrap(), Some(bundle));
        assert_eq!(host.get_bundle("missing").await.unwrap(), None);
        assert!(host.runtime_context().await.unwrap().is_none());
        assert_eq!(
            host.resolve_scope_catalog(Some(SessionId::new()), Some(Path::new("/other")))
                .await
                .unwrap(),
            snapshot
        );
        let host = crate::app::native_v3::offline_ports(host);
        assert!(host.catalog.get_bundle(id).await.unwrap().is_some());
        assert!(!host.extensions.has_bundle(id).await.unwrap());
        assert!(matches!(
            host.sessions.read_projection(SessionId::new()).await,
            Err(HostError::Unavailable(_))
        ));
    }
}
