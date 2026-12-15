//! Validate, stage, and roll back replacements inside the registry's write transaction.

use super::*;

impl From<BundleRegistryRecord> for SavedRegistryRecord {
    fn from(rec: BundleRegistryRecord) -> Self {
        use base64::Engine as _;
        Self {
            bundle_id: rec.bundle_id,
            version: rec.version,
            publisher: rec.publisher,
            source_digest_hex: hex::encode(rec.source_digest),
            trust_tier: trust_tier_label(rec.trust_tier).to_owned(),
            archive_sha256_hex: rec.archive_sha256.map(hex::encode),
            sigstore_bundle_json: rec.sigstore_bundle_json,
            signed_archive_b64: rec
                .signed_archive
                .as_ref()
                .map(|b| base64::engine::general_purpose::STANDARD.encode(b)),
            prepared_digest: rec.prepared_digest,
            prepared_bytes_b64: base64::engine::general_purpose::STANDARD
                .encode(&rec.prepared_bytes),
            installed_at: rec.installed_at,
        }
    }
}

enum Replacements<'a> {
    NativeAbi(&'a mut Vec<(BundleRegistryRecord, Bundle)>),
    Update {
        allow_non_native: bool,
        previous: &'a mut Vec<SavedRegistryRecord>,
        inserted: &'a mut Vec<String>,
    },
}

impl BundleRegistry {
    // Both callers hold the archive lock. The caller owns generation advancement
    // and the commit point, which differ between ABI staging and live updates.
    async fn stage_replacements(
        &self,
        exp_gen: u64,
        resv: &[&str],
        reps: Vec<(BundleInstallCandidate, Option<BundleInstallProvenance>)>,
        mut mode: Replacements<'_>,
    ) -> Result<Transaction<'static, Sqlite>, BundleRegistryError> {
        let mut tx = begin_immediate(&self.pool).await?;
        let snap = Self::snapshot_from_transaction(&mut tx).await?;
        if snap.generation != exp_gen {
            return refuse(
                tx,
                data_err("installed bundles changed during update; retry hya update"),
            )
            .await;
        }
        let mut cat: BTreeMap<_, _> = snap
            .bundles
            .iter()
            .map(|l| (l.record.bundle_id.clone(), l.prepared.bundles()[0].clone()))
            .collect();
        let mut recs: BTreeMap<_, _> = snap
            .bundles
            .into_iter()
            .map(|l| (l.record.bundle_id.clone(), l.record))
            .collect();
        let allow_non_native = matches!(
            mode,
            Replacements::Update {
                allow_non_native: true,
                ..
            }
        );
        let mut staged = Vec::with_capacity(reps.len());
        for (cand, prov) in reps {
            validate_provenance(&cand, prov.as_ref())?;
            let inc = decode_candidate(resv, &cand)?;
            let id = inc.identity();
            if let Some(old) = cat.get(&id.id) {
                let native = || {
                    inc.runtime().is_some_and(|rt| {
                        matches!(
                            rt.kind,
                            PreparedRuntimeKind::Native | PreparedRuntimeKind::Js
                        )
                    }) && is_native(old)
                };
                let valid = (allow_non_native || native())
                    && old.identity().publisher == id.publisher
                    && !is_downgrade(&id.version, &old.identity().version);
                let rec = recs.remove(&id.id).filter(|r| {
                    valid
                        && (r.trust_tier != TrustTier::Official
                            || prov
                                .as_ref()
                                .is_some_and(|p| p.trust_tier() == TrustTier::Official))
                });
                let Some(rec) = rec else {
                    let action = match mode {
                        Replacements::NativeAbi(_) => "native ABI",
                        Replacements::Update { .. } => "bundle update",
                    };
                    return refuse(
                        tx,
                        data_err(format!("invalid {action} replacement for {}", id.id)),
                    )
                    .await;
                };
                match &mut mode {
                    Replacements::NativeAbi(previous) => previous.push((rec, old.clone())),
                    Replacements::Update { previous, .. } => previous.push(rec.into()),
                }
            } else if let Replacements::Update {
                allow_non_native: true,
                inserted,
                ..
            } = &mut mode
            {
                inserted.push(id.id.clone());
            } else {
                return refuse(
                    tx,
                    data_err(format!("invalid native ABI replacement for {}", id.id)),
                )
                .await;
            }
            cat.insert(id.id.clone(), inc.clone());
            staged.push((inc, cand, prov));
        }
        validate_install_catalog(cat.values(), None, &[], None)?;
        for (inc, cand, prov) in staged {
            let _ = extract_native_library(&self.native_cache_dir, &inc);
            let record = match BundleRegistryRecord::from_candidate(
                &inc,
                cand,
                prov,
                self.archive_cache_dir(),
            ) {
                Ok(record) => record,
                Err(e) => return refuse(tx, e).await,
            };
            write_registry_record(&mut tx, record, &inc).await?;
        }
        Ok(tx)
    }

    pub(crate) async fn stage_native_for_abi(
        &self,
        exp_gen: u64,
        resv: &[&str],
        reps: Vec<(BundleInstallCandidate, Option<BundleInstallProvenance>)>,
    ) -> Result<StagedNativeAbi, BundleRegistryError> {
        let archive_lock = self.lock_archives(false).await?;
        let mut previous = Vec::new();
        let mut tx = self
            .stage_replacements(exp_gen, resv, reps, Replacements::NativeAbi(&mut previous))
            .await?;
        let generation = advance_generation(&mut tx, exp_gen).await?;
        Ok(StagedNativeAbi {
            pool: self.pool.clone(),
            transaction: tx,
            rollback: NativeAbiRollback {
                generation,
                previous,
                _archive_lock: archive_lock,
            },
        })
    }

    /// Commits planned bundle replacements (ABI v3 native replacements and optional official
    /// profile/bundle co-upgrades) in a single short `BEGIN IMMEDIATE` transaction with CAS on
    /// `exp_gen`. Returns a serializable rollback snapshot for `update-preflight --rollback`.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) async fn commit_update_replacements(
        &self,
        exp_gen: u64,
        resv: &[&str],
        reps: Vec<(BundleInstallCandidate, Option<BundleInstallProvenance>)>,
        allow_non_native: bool,
        defer_archive_gc: bool,
    ) -> Result<UpdateRegistryRollback, BundleRegistryError> {
        match self
            .commit_update_replacements_with_hook(
                exp_gen,
                resv,
                reps,
                allow_non_native,
                defer_archive_gc,
                |_| Ok::<(), std::convert::Infallible>(()),
                || {},
            )
            .await?
        {
            Ok(rb) => Ok(rb),
            Err(never) => match never {},
        }
    }

    /// Variant of [`Self::commit_update_replacements`] that runs `before_commit` with the
    /// complete [`UpdateRegistryRollback`] snapshot while the `BEGIN IMMEDIATE` SQLite
    /// transaction is still open. If `before_commit` returns `Err(e)`, the transaction is rolled
    /// back without advancing generation and `Ok(Err(e))` is returned. If `tx.commit()` fails
    /// after `before_commit` succeeded, `on_commit_failed` is invoked before returning the error.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn commit_update_replacements_with_hook<E>(
        &self,
        exp_gen: u64,
        resv: &[&str],
        reps: Vec<(BundleInstallCandidate, Option<BundleInstallProvenance>)>,
        allow_non_native: bool,
        defer_archive_gc: bool,
        before_commit: impl FnOnce(&UpdateRegistryRollback) -> Result<(), E>,
        on_commit_failed: impl FnOnce(),
    ) -> Result<Result<UpdateRegistryRollback, E>, BundleRegistryError> {
        let _archive_lock = self.lock_archives(false).await?;
        let (mut previous, mut inserted_ids) = (Vec::new(), Vec::new());
        let mut tx = self
            .stage_replacements(
                exp_gen,
                resv,
                reps,
                Replacements::Update {
                    allow_non_native,
                    previous: &mut previous,
                    inserted: &mut inserted_ids,
                },
            )
            .await?;
        let previous_commit_id = read_registry_identity_in(&mut tx)
            .await?
            .map(|(_, c)| c)
            .filter(|c| !c.is_empty());
        let (committed_generation, registry_id, commit_id) =
            advance_generation_with_identity(&mut tx, exp_gen).await?;
        let rollback = UpdateRegistryRollback {
            committed_generation,
            previous,
            inserted_ids,
            registry_id: Some(registry_id),
            commit_id: Some(commit_id),
            previous_commit_id,
            active_release_target: None,
            previous_release_target: None,
        };
        if let Err(err) = before_commit(&rollback) {
            let _ = tx.rollback().await;
            return Ok(Err(err));
        }
        if let Err(err) = tx.commit().await {
            on_commit_failed();
            return Err(err.into());
        }
        checkpoint_wal_truncate(&self.pool).await;
        drop(_archive_lock);
        if !defer_archive_gc {
            self.reclaim_after_commit().await;
        }
        Ok(Ok(rollback))
    }

    /// Restores a serializable [`UpdateRegistryRollback`] snapshot using a short CAS transaction
    /// and returns the inverse snapshot needed to compensate if a subsequent step fails.
    pub(crate) async fn rollback_update_plan(
        &self,
        rollback: &UpdateRegistryRollback,
    ) -> Result<UpdateRegistryRollback, BundleRegistryError> {
        match self.rollback_update_plan_checked(rollback).await? {
            RollbackApplyOutcome::Restored(inv) => Ok(inv),
            RollbackApplyOutcome::RegistryIdentityMismatch { expected, actual } => {
                Err(data_err(format!(
                    "rollback snapshot belongs to bundle registry {expected}, not active registry {actual}"
                )))
            }
            RollbackApplyOutcome::CommitIdentityMismatch {
                expected,
                actual,
                expected_generation,
                actual_generation,
                history_commit,
            } => {
                if actual_generation > expected_generation {
                    Err(data_err(format!(
                        "rollback snapshot commit {expected} (gen {expected_generation}) is not an ancestor of active registry commit {actual} (gen {actual_generation}); history at gen {expected_generation}: {}",
                        history_commit.as_deref().unwrap_or("none")
                    )))
                } else {
                    Err(data_err(format!(
                        "rollback snapshot commit {expected} (gen {expected_generation}) does not match active registry commit {actual} (gen {actual_generation})"
                    )))
                }
            }
            RollbackApplyOutcome::GenerationMismatch { .. } => Err(data_err(
                "installed bundles changed after update commit; refusing to overwrite concurrent changes",
            )),
        }
    }

    /// Restores a serializable [`UpdateRegistryRollback`] snapshot using a short CAS transaction,
    /// explicitly distinguishing a CAS generation mismatch from decode/SQLite/I/O errors.
    pub(crate) async fn rollback_update_plan_checked(
        &self,
        rollback: &UpdateRegistryRollback,
    ) -> Result<RollbackApplyOutcome, BundleRegistryError> {
        use base64::Engine as _;

        let mut decoded = Vec::with_capacity(rollback.previous.len());
        for saved in &rollback.previous {
            let source_vec = hex::decode(&saved.source_digest_hex)
                .map_err(|e| data_err(format!("invalid source_digest in rollback: {e}")))?;
            let source_digest: [u8; 32] = source_vec
                .try_into()
                .map_err(|_| data_err("invalid source_digest length in rollback"))?;
            let archive_sha256 = match &saved.archive_sha256_hex {
                Some(h) => {
                    let v = hex::decode(h).map_err(|e| {
                        data_err(format!("invalid archive_sha256 in rollback: {e}"))
                    })?;
                    Some(
                        v.try_into()
                            .map_err(|_| data_err("invalid archive_sha256 length in rollback"))?,
                    )
                }
                None => None,
            };
            let signed_archive = match &saved.signed_archive_b64 {
                Some(b64) => Some(
                    base64::engine::general_purpose::STANDARD
                        .decode(b64)
                        .map_err(|e| {
                            data_err(format!("invalid signed_archive in rollback: {e}"))
                        })?,
                ),
                None => None,
            };
            let prepared_bytes = base64::engine::general_purpose::STANDARD
                .decode(&saved.prepared_bytes_b64)
                .map_err(|e| data_err(format!("invalid prepared_bytes in rollback: {e}")))?;
            let trust_tier = match saved.trust_tier.as_str() {
                "official" => TrustTier::Official,
                "verified" => TrustTier::Verified,
                _ => TrustTier::Local,
            };
            let prepared = PreparedCatalog::decode(&prepared_bytes, &saved.prepared_digest)
                .map_err(|e| {
                    data_err(format!("decode rollback bundle {}: {e}", saved.bundle_id))
                })?;
            let [bundle] = prepared.bundles() else {
                return Err(data_err(format!(
                    "rollback bundle {} did not contain one bundle",
                    saved.bundle_id
                )));
            };
            let bundle = bundle.clone();
            let rec = BundleRegistryRecord {
                bundle_id: saved.bundle_id.clone(),
                version: saved.version.clone(),
                publisher: saved.publisher.clone(),
                source_digest,
                trust_tier,
                archive_sha256,
                sigstore_bundle_json: saved.sigstore_bundle_json.clone(),
                signed_archive,
                prepared_digest: saved.prepared_digest.clone(),
                prepared_bytes,
                installed_at: saved.installed_at,
            };
            decoded.push((rec, bundle));
        }

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut tx = loop {
            match begin_immediate(&self.pool).await {
                Err(BundleRegistryError::BundleRegistryBusy) if Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(10)).await
                }
                res => break res?,
            }
        };
        let actual_identity = read_registry_identity_in(&mut tx).await?;
        if let Some(expected_id) = rollback.registry_id.as_deref() {
            let actual_id = actual_identity
                .as_ref()
                .map(|(id, _)| id.as_str())
                .unwrap_or("uninitialized");
            if actual_id != expected_id {
                let _ = tx.rollback().await;
                return Ok(RollbackApplyOutcome::RegistryIdentityMismatch {
                    expected: expected_id.to_owned(),
                    actual: actual_id.to_owned(),
                });
            }
        }
        let actual_generation = Self::generation_in(&mut tx).await?;
        if let Some(expected_commit) = rollback.commit_id.as_deref() {
            let actual_commit = actual_identity
                .as_ref()
                .map(|(_, c)| c.as_str())
                .unwrap_or("");
            if actual_generation > rollback.committed_generation {
                let hist_commit =
                    commit_id_at_generation_conn(&mut tx, rollback.committed_generation).await?;
                let _ = tx.rollback().await;
                if hist_commit.as_deref() == Some(expected_commit) {
                    return Ok(RollbackApplyOutcome::GenerationMismatch {
                        expected: rollback.committed_generation,
                        actual: actual_generation,
                    });
                }
                return Ok(RollbackApplyOutcome::CommitIdentityMismatch {
                    expected: expected_commit.to_owned(),
                    actual: if actual_commit.is_empty() {
                        "uninitialized".to_owned()
                    } else {
                        actual_commit.to_owned()
                    },
                    expected_generation: rollback.committed_generation,
                    actual_generation,
                    history_commit: hist_commit.filter(|c| !c.is_empty()),
                });
            }
            if actual_generation < rollback.committed_generation || actual_commit != expected_commit
            {
                let _ = tx.rollback().await;
                return Ok(RollbackApplyOutcome::CommitIdentityMismatch {
                    expected: expected_commit.to_owned(),
                    actual: if actual_commit.is_empty() {
                        "uninitialized".to_owned()
                    } else {
                        actual_commit.to_owned()
                    },
                    expected_generation: rollback.committed_generation,
                    actual_generation,
                    history_commit: None,
                });
            }
        } else if actual_generation != rollback.committed_generation {
            let _ = tx.rollback().await;
            return Ok(RollbackApplyOutcome::GenerationMismatch {
                expected: rollback.committed_generation,
                actual: actual_generation,
            });
        }
        let cur_snap = Self::snapshot_from_transaction(&mut tx).await?;
        let mut cur_recs: BTreeMap<_, _> = cur_snap
            .bundles
            .into_iter()
            .map(|l| (l.record.bundle_id.clone(), l.record))
            .collect();
        let mut inverse_previous = Vec::new();
        let mut inverse_inserted_ids = Vec::new();
        for id in &rollback.inserted_ids {
            if let Some(rec) = cur_recs.remove(id) {
                inverse_previous.push(SavedRegistryRecord::from(rec));
            }
            let _ = delete_bundle_rows(&mut tx, id).await?;
        }
        for (rec, bundle) in decoded {
            if let Some(existing) = cur_recs.remove(&rec.bundle_id) {
                inverse_previous.push(SavedRegistryRecord::from(existing));
            } else {
                inverse_inserted_ids.push(rec.bundle_id.clone());
            }
            write_registry_record(&mut tx, rec, &bundle).await?;
        }
        let previous_commit_id = actual_identity
            .as_ref()
            .map(|(_, c)| c.clone())
            .filter(|c| !c.is_empty());
        let (committed_generation, actual_registry_id, commit_id) =
            advance_generation_with_identity(&mut tx, rollback.committed_generation).await?;
        tx.commit().await?;
        checkpoint_wal_truncate(&self.pool).await;
        Ok(RollbackApplyOutcome::Restored(UpdateRegistryRollback {
            committed_generation,
            previous: inverse_previous,
            inserted_ids: inverse_inserted_ids,
            registry_id: Some(actual_registry_id),
            commit_id: Some(commit_id),
            previous_commit_id,
            active_release_target: None,
            previous_release_target: None,
        }))
    }
}
