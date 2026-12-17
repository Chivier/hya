//! Acquire a previously selected bundle and stage replacements after validation.
use super::{
    RegistryClient, SelectedBundle, check_prereqs, find_bundle, select_for_install, source_build,
};
use crate::app::bundle_registry::{
    BundleInstallCandidate, BundleInstallProvenance, BundleRegistryRecord,
};
use crate::bundle::{PreparedRuntimeKind, TrustTier};
use anyhow::{Context as _, ensure};
use semver::Version;
use std::{collections::BTreeMap, path::Path};

impl SelectedBundle {
    pub(crate) async fn build_source(
        &self,
        opts: &source_build::BuildOptions<'_>,
    ) -> anyhow::Result<Vec<u8>> {
        let rec = self
            .version
            .source
            .as_ref()
            .context("missing registry source recipe")?;
        ensure!(
            matches!(rec.commit.len(), 40 | 64)
                && rec.commit.bytes().all(|b| b.is_ascii_hexdigit()),
            "recipe must pin full commit"
        );
        ensure!(
            rec.abi_version != 0
                && (rec.abi_version != crate::tool_loader::ABI_VERSION_V3
                    || self.manifest.schema_version == 2),
            "ABI v3 requires Registry v2"
        );
        let bytes = source_build::build(rec, std::slice::from_ref(&self.registry), opts).await?;
        let cat = crate::bundle::inspect_public_package(&bytes)?;
        let b = cat.bundle();
        let id = b.identity();
        ensure!(
            id.id == self.manifest.id
                && id.publisher == self.manifest.publisher
                && id.version == self.version.version,
            "source identity mismatch"
        );
        Ok(bytes)
    }
    pub(crate) async fn acquire(
        &self,
        opts: &source_build::BuildOptions<'_>,
        require_official: bool,
    ) -> anyhow::Result<(Vec<u8>, Option<BundleInstallProvenance>)> {
        let strict = require_official
            || self.registry.is_official()
            || self.manifest.trust_tier == "official";
        if let Some(art) = &self.artifact {
            let arch = self
                .registry
                .download(&self.manifest.id, &self.manifest.trust_tier, art, strict)
                .await?;
            Ok((arch.bytes, arch.provenance))
        } else {
            ensure!(
                !strict,
                "official artifact {} requires signed prebuilt",
                self.manifest.id
            );
            Ok((self.build_source(opts).await?, None))
        }
    }
}

/// Compatibility and provenance constraints for a replacement. No registry
/// handle or archive is needed once these inputs have been captured.
pub(crate) struct ReplacementSource<'a> {
    pub(super) bundle_id: &'a str,
    pub(super) version: &'a str,
    pub(super) publisher: &'a str,
    pub(super) prepared_bytes: &'a [u8],
    pub(super) trust_tier: TrustTier,
}

impl<'a> From<&'a BundleRegistryRecord> for ReplacementSource<'a> {
    fn from(record: &'a BundleRegistryRecord) -> Self {
        Self {
            bundle_id: &record.bundle_id,
            version: &record.version,
            publisher: &record.publisher,
            prepared_bytes: &record.prepared_bytes,
            trust_tier: record.trust_tier,
        }
    }
}

pub(crate) async fn stage_native_replacement(
    clients: &[RegistryClient],
    inst: ReplacementSource<'_>,
    opts: &source_build::BuildOptions<'_>,
    from_src: bool,
    path: &Path,
) -> anyhow::Result<(BundleInstallCandidate, Option<BundleInstallProvenance>)> {
    let inst_vers = match crate::bundle_tooling::admin::existing_registry().await? {
        Some(reg) => Some(
            reg.snapshot()
                .await?
                .bundles
                .into_iter()
                .filter_map(|r| r.version.parse::<Version>().ok().map(|v| (r.bundle_id, v)))
                .collect::<BTreeMap<_, _>>(),
        ),
        None => None,
    };
    let (registry, manifest) = find_bundle(clients, inst.bundle_id).await?;
    let (version, artifact) = select_for_install(&manifest, None, opts.target, from_src)?;
    ensure!(
        matches!(version.runtime_kind.as_str(), "native" | "js")
            && manifest.publisher == inst.publisher
            && version.version.parse::<Version>()? >= inst.version.parse()?,
        "no compatible replacement >= {} from {}",
        inst.version,
        inst.publisher
    );
    check_prereqs(
        &manifest.id,
        &version.version,
        &version.requires,
        inst_vers.as_ref(),
        inst.prepared_bytes,
    )?;
    let b = SelectedBundle {
        registry,
        manifest,
        version,
        artifact,
    };
    let req_off = inst.trust_tier == TrustTier::Official;
    let (bytes, prov) = b.acquire(opts, req_off).await?;
    let public = crate::bundle_tooling::admin::stage_and_inspect(&bytes)?;
    let prov = prov.map(|p| p.with_verified_prepared_digest(public.prepared.digest().into()));
    let repl = public.prepared.bundle();
    if b.artifact.is_some() {
        b.check_bundle_identity(repl)?;
    }
    std::fs::write(path, bytes)?;
    if repl
        .runtime()
        .is_some_and(|r| r.kind == PreparedRuntimeKind::Native)
    {
        crate::tool_loader::check_bundle_v3_compatibility(repl)?;
    }
    check_prereqs(
        &repl.identity().id,
        &repl.identity().version,
        repl.requires(),
        inst_vers.as_ref(),
        inst.prepared_bytes,
    )?;
    Ok((
        crate::bundle_tooling::admin::install_candidate(&public),
        prov,
    ))
}
