//! One immutable metadata view per command. Keep the v2 resolver and package checks.
use super::{
    Catalog, METADATA_LIMIT, OfficialPolicy, RegistryClient, atomic_json, cached_bundle_verifier,
    check_ver, decode, qualified_id, segment, sigstore_sidecar,
};
use anyhow::{Context as _, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, fs};

#[derive(Deserialize, Serialize)]
struct SnapshotState {
    revision: u64,
    digest: [u8; 32],
}

impl RegistryClient {
    pub(super) fn is_snapshot(&self) -> bool {
        self.root().path().ends_with("/registry.json")
    }

    pub(super) async fn catalog(&self) -> Result<&Catalog> {
        self.snapshot
            .get_or_try_init(|| async {
                let url = self.root();
                let bytes = self
                    .bytes(url, METADATA_LIMIT)
                    .await?
                    .context("bundle catalog missing")?;
                let digest = Sha256::digest(&bytes).into();
                let mut catalog: Catalog = decode(url, &bytes)?;
                // Explicit file and loopback URLs get a generated registry name.
                // Only a local preview can omit the release signature.
                let signed = self.is_official()
                    || self.is_https()
                    || catalog.release.is_some()
                    || catalog
                        .index
                        .bundles
                        .iter()
                        .any(|e| e.trust_tier == "official");
                let mut signed_ref = None;
                if signed {
                    let proof = self
                        .bytes(&sigstore_sidecar(url), METADATA_LIMIT)
                        .await?
                        .context("bundle catalog signature missing")?;
                    let (verifier, _) = cached_bundle_verifier()?;
                    let proof = verifier.verify_artifact_bundle(
                        digest,
                        std::str::from_utf8(&proof)?,
                        &OfficialPolicy::hya_bundle_release(),
                    )?;
                    signed_ref = proof.extensions.source_repository_ref;
                }
                check_ver(catalog.schema_version, 1)?;
                check_ver(catalog.index.schema_version, 2)?;
                if signed {
                    let tag = catalog
                        .release
                        .as_ref()
                        .context("missing catalog release")?
                        .tag
                        .as_str();
                    ensure!(
                        signed_ref.as_deref() == Some(format!("refs/tags/{tag}").as_str()),
                        "catalog signer tag mismatch"
                    );
                }
                let mut ids = BTreeSet::new();
                for entry in &catalog.index.bundles {
                    let manifest = catalog
                        .bundles
                        .get(&entry.id)
                        .context("missing indexed manifest")?;
                    ensure!(
                        ids.insert(&entry.id)
                            && entry.trust_tier == manifest.trust_tier
                            && (!signed || entry.trust_tier == "official")
                            && manifest
                                .versions
                                .first()
                                .is_some_and(|v| v.version == entry.latest_version
                                    && v.runtime_kind == entry.runtime_kind),
                        "inconsistent catalog entry {}",
                        entry.id
                    );
                }
                ensure!(
                    !ids.is_empty() && ids.len() == catalog.bundles.len(),
                    "incomplete bundle index"
                );
                let names: BTreeSet<_> = catalog.index.profiles.iter().collect();
                ensure!(
                    names.len() == catalog.index.profiles.len()
                        && names == catalog.profiles.keys().collect(),
                    "inconsistent profile index"
                );
                for (id, manifest) in &mut catalog.bundles {
                    let (publisher, _) = qualified_id(id)?;
                    check_ver(manifest.schema_version, 2)?;
                    ensure!(
                        manifest.id == *id && manifest.publisher == publisher,
                        "manifest identity mismatch for {id}"
                    );
                    for version in &mut manifest.versions {
                        if let Some(source) = &mut version.source
                            && let Some(urls) = version.extra.get("sdk_urls")
                        {
                            source.compatible_abi_sdk = urls
                                .get(crate::version::TARGET)
                                .and_then(serde_json::Value::as_str)
                                .map(str::to_owned);
                        }
                    }
                }
                for (name, profile) in &catalog.profiles {
                    segment(name)?;
                    check_ver(profile.schema_version, 2)?;
                    ensure!(
                        profile.name == *name,
                        "profile identity mismatch for {name}"
                    );
                }
                if signed {
                    ensure!(
                        catalog.advisories_url.as_deref() == Some("advisories.json"),
                        "signed catalog requires advisories_url"
                    );
                    self.record_snapshot(SnapshotState {
                        revision: catalog.revision,
                        digest,
                    })?;
                }
                Ok(catalog)
            })
            .await
    }

    fn record_snapshot(&self, next: SnapshotState) -> Result<()> {
        let dir = self.cache_dir()?;
        fs::create_dir_all(&dir)?;
        let lock = fs::File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join("catalog.lock"))?;
        lock.lock()?;
        let path = dir.join("catalog-state.json");
        match fs::read(&path) {
            Ok(bytes) => {
                let prev: SnapshotState = serde_json::from_slice(&bytes)?;
                ensure!(next.revision >= prev.revision, "bundle catalog rollback");
                if next.revision == prev.revision {
                    ensure!(
                        next.digest == prev.digest,
                        "bundle catalog revision changed"
                    );
                    return Ok(());
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        atomic_json(&path, &next)
    }
}
