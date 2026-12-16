//! Boot a complete offline application with an external session adapter.
#![allow(clippy::unwrap_used)]

#[path = "../../../../tests/fixtures/engine.rs"]
mod fixtures;
#[path = "../../../../tests/fixtures/memory_journal.rs"]
pub mod journal;
#[path = "../../../../tests/fixtures/offline_catalogs.rs"]
mod offline_catalogs;
#[path = "../support/private_home.rs"]
mod private_home;

use async_trait::async_trait;
use hya_app::app::{
    PreparedServer, RuntimeConfig, RuntimeFlags, offline_runtime, provider_kinds::ProviderKinds,
};
use hya_domain::domain::{AgentName, OwnerRunId, ProjectId, SessionId};
use hya_session::store::{application::*, ports::*, *};
use journal::{Journal, Step};
use std::{collections::HashSet, sync::Arc};

fn runtime() -> RuntimeConfig {
    offline_runtime(None, Arc::new(ProviderKinds::core()), Default::default()).with_flags(
        RuntimeFlags {
            pure: true,
            bare: true,
            ..Default::default()
        },
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recover_and_release_a_driver_free_application() {
    let log = Journal::default();
    let pinned = HashSet::from([SessionId::new()]);
    let start = || PreparedServer::build_with_handoff(log.clone(), runtime(), &pinned);
    log.fail_recovery();
    let err = start().await.err().unwrap();
    assert_eq!(
        err.root_cause().to_string(),
        StoreError::InvalidEvent("injected recovery failure".into()).to_string()
    );
    assert!(matches!(log.actions().as_slice(),
        [Step::Claim(first),Step::Recover(skip),Step::Release(last)] if first==last && skip==&pinned));

    let mut app = start().await.unwrap();
    let owner = app.built.owner_run_id().unwrap();
    let err = start().await.err().unwrap();
    assert!(matches!(
        err.downcast_ref::<StoreError>(),
        Some(StoreError::RuntimeOwnerBusy)
    ));
    let engine = app.built.engine();
    let dir = tempfile::tempdir().unwrap();
    let spec = fixtures::project(
        None,
        app.agent.name.clone(),
        app.agent.model.clone(),
        dir.path().to_string_lossy(),
    );
    let s = engine
        .create_with_options(None, spec, None, false, None)
        .await
        .unwrap();
    engine.admit_user_prompt(s, "one".into()).await.unwrap();
    let rows = log.replay(s).await.unwrap();
    assert!(rows.len() > 1);
    assert_eq!(
        engine.store().read_projection(s).await.unwrap(),
        hya_domain::domain::Projection::from_events(&rows)
    );
    app.built.shutdown().await.unwrap();
    assert_eq!(
        log.actions()[3..],
        [
            Step::Claim(owner),
            Step::Recover(pinned),
            Step::Drain,
            Step::Release(owner)
        ]
    );
}

#[derive(Default)]
struct Profiles {
    generation: std::sync::atomic::AtomicU64,
    reads: std::sync::atomic::AtomicUsize,
    fail_once: std::sync::atomic::AtomicBool,
    profiles: std::sync::Mutex<Vec<String>>,
}

use hya_app::app::{InstalledSource, RegistryRead, installed_source::VerifiedRegistrySnapshot};
use std::sync::atomic::Ordering::SeqCst;

#[async_trait]
impl RegistryRead for Profiles {
    async fn generation(&self) -> anyhow::Result<u64> {
        Ok(self.generation.load(SeqCst))
    }
    async fn verified_profile(&self, profile: &str) -> anyhow::Result<VerifiedRegistrySnapshot> {
        self.profiles.lock().unwrap().push(profile.to_owned());
        self.reads.fetch_add(1, SeqCst);
        if self.fail_once.swap(false, SeqCst) {
            anyhow::bail!("failed verification");
        }
        Ok(VerifiedRegistrySnapshot {
            generation: self.generation.load(SeqCst),
            bundles: vec![],
            unreadable: vec![],
            profile_overrides: Default::default(),
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_host_injects_both_log_and_installed_catalog_and_retries_failed_verification()
-> anyhow::Result<()> {
    let profiles = Arc::<Profiles>::default();
    profiles.generation.store(1, SeqCst);
    let config = offline_runtime(
        None,
        Arc::new(ProviderKinds::core()),
        InstalledSource::reader(profiles.clone()),
    );
    let mut app = PreparedServer::build(Journal::default(), config).await?;
    let runtime = app.built.engine().runtime_registry();
    let refresh = app.built.catalog_refresh();
    let installed = refresh.installed();
    assert_eq!(profiles.reads.load(SeqCst), 1);
    assert!(!installed.refresh_if_changed(&runtime).await?);
    assert_eq!(profiles.reads.load(SeqCst), 1);
    profiles.generation.store(2, SeqCst);
    profiles.fail_once.store(true, SeqCst);
    let err = installed.refresh_if_changed(&runtime).await.unwrap_err();
    assert!(err.to_string().contains("failed verification"));
    assert!(installed.refresh_if_changed(&runtime).await?);
    assert!(!installed.refresh_if_changed(&runtime).await?);
    assert_eq!(profiles.reads.load(SeqCst), 3);
    app.built.shutdown().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_applications_keep_profiles_providers_and_permissions_separate() -> anyhow::Result<()> {
    use hya_app::app::{config, resolve_runtime_at};
    use std::fs;
    use std::path::Path;

    async fn start(
        dir: &Path,
        name: &str,
    ) -> anyhow::Result<(
        PreparedServer<Journal>,
        Arc<Profiles>,
        Arc<config::PermissionsStore>,
    )> {
        fs::create_dir_all(dir.join("profiles"))?;
        let file = dir.join("config.toml");
        fs::write(&file, format!("schema_version = 3\nprofile = '{name}'\n"))?;
        fs::write(
            config::profile_path(&file, name)?,
            format!("models_file = '{name}-models.toml'\npermissions_file = '{name}-rules.toml'\n"),
        )?;
        fs::write(
            dir.join(format!("profiles/{name}-rules.toml")),
            format!(
                "schema_version = 1\n[projects.'{}']\ntrust = 'limited'\n",
                dir.display()
            ),
        )?;
        fs::write(
            dir.join(format!("profiles/{name}-models.toml")),
            format!(
                "schema_version = 1\n[catalog]\nmodels_dev = false\nlitellm = false\ndiscover_local = false\n\
             [providers.{name}]\nkind = 'openai'\nbase_url = 'https://{name}.invalid/v1'\nmodels = ['one']\n"
            ),
        )?;
        let registry = Arc::new(Profiles::default());
        registry.generation.store(1, SeqCst);
        let runtime = resolve_runtime_at(
            &file,
            None,
            RuntimeFlags::default(),
            InstalledSource::reader(registry.clone()),
        )
        .await?;
        assert_eq!(runtime.settings.active_profile(), name);
        let store = Arc::clone(runtime.settings.permissions_store().unwrap());
        let permissions = store.snapshot();
        assert!(
            permissions
                .projects
                .contains_key(&dir.to_string_lossy().into_owned())
        );
        let app = PreparedServer::build(Journal::default(), runtime).await?;
        Ok((app, registry, store))
    }

    // Trap reads of the executable's defaults without mutating the parent test process.
    let Some(root) = private_home::run(
        two_applications_keep_profiles_providers_and_permissions_separate,
        |cmd, home| {
            let invalid = home.join("unused.toml");
            fs::write(&invalid, "invalid = [")?;
            cmd.env("HYA_CONFIG", invalid)
                .env_remove("HYA_MODEL")
                .env_remove("HYA_BUILTIN_BUNDLES");
            Ok(())
        },
    )?
    else {
        return Ok(());
    };
    let (left, right) = (root.join("left"), root.join("right"));
    let ((mut a, ra, pa), (mut b, rb, pb)) =
        tokio::try_join!(start(&left, "red"), start(&right, "blue"))?;
    let (ma, mb) = (a.built.provider_manager(), b.built.provider_manager());
    assert_eq!(ma.list_settings().unwrap()[0].id, "red");
    assert_eq!(mb.list_settings().unwrap()[0].id, "blue");
    let initial = fs::read(right.join("profiles/blue-models.toml"))?;
    let meta = config::ModelEntryOverride::default();
    let (edited, unchanged) =
        tokio::join!(ma.set_model("red", "left-only", &meta), mb.reload_catalog());
    edited.unwrap();
    assert!(!unchanged.unwrap());
    assert!(fs::read_to_string(left.join("profiles/red-models.toml"))?.contains("left-only"));
    assert_eq!(fs::read(right.join("profiles/blue-models.toml"))?, initial);
    let edited_left = fs::read(left.join("profiles/red-models.toml"))?;
    mb.set_model("blue", "right-only", &meta).await.unwrap();
    assert!(fs::read_to_string(right.join("profiles/blue-models.toml"))?.contains("right-only"));
    assert_eq!(
        fs::read(left.join("profiles/red-models.toml"))?,
        edited_left
    );

    let (ca, cb) = (a.built.catalog_refresh(), b.built.catalog_refresh());
    let before = pb.snapshot();
    fs::write(left.join("profiles/red-rules.toml"), "schema_version = 1\n")?;
    let (changed, untouched) =
        tokio::try_join!(ca.refresh_permission_slots(), cb.refresh_permission_slots())?;
    assert!(changed && !untouched);
    assert!(pa.snapshot().projects.is_empty());
    assert!(Arc::ptr_eq(&before, &pb.snapshot()));
    assert!(!left.join("models.toml").exists());
    assert!(!right.join("models.toml").exists());
    for (app, registry, profile) in [(&a, ra, "red"), (&b, rb, "blue")] {
        registry.generation.store(2, SeqCst);
        let runtime = app.built.engine().runtime_registry();
        app.built
            .catalog_refresh()
            .installed()
            .refresh_if_changed(&runtime)
            .await?;
        let reads = registry.profiles.lock().unwrap();
        assert!(reads.len() >= 2);
        assert!(reads.iter().all(|p| p == profile), "{reads:?}");
    }
    tokio::try_join!(a.built.shutdown(), b.built.shutdown())?;
    Ok(())
}

// This host has no installed extensions or persisted preferences. Fail writes
// explicitly so accidental dependencies during startup surface immediately.
fn read_only<T>() -> Result<T, StoreError> {
    Err(StoreError::InvalidEvent("read-only host settings".into()))
}

#[async_trait]
impl HostIndex for Journal {
    async fn list_sessions(&self) -> Result<Vec<SessionInfo>, StoreError> {
        Ok(vec![])
    }
    async fn find_sessions_with_extension_event(
        &self,
        _: &str,
        _: &str,
    ) -> Result<Vec<SessionId>, StoreError> {
        Ok(vec![])
    }
    async fn project_file_changes(
        &self,
        _: ProjectId,
        _: i64,
        _: usize,
        _: Option<SessionId>,
    ) -> Result<Vec<hya_domain::domain::ProjectFileChange>, StoreError> {
        Ok(vec![])
    }
    async fn project_session_changes(
        &self,
        _: ProjectId,
        _: i64,
        _: usize,
        _: Option<SessionId>,
    ) -> Result<Vec<hya_domain::domain::ProjectSessionChange>, StoreError> {
        Ok(vec![])
    }
}

#[async_trait]
impl BundleLeases for Journal {
    async fn acquire_bundle_claim(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: Option<u64>,
        _: Option<&serde_json::Value>,
    ) -> Result<BundleClaim, StoreError> {
        read_only()
    }
    async fn renew_bundle_claim(
        &self,
        _: &BundleClaim,
        _: Option<u64>,
        _: Option<&serde_json::Value>,
    ) -> Result<BundleClaim, StoreError> {
        read_only()
    }
    async fn get_bundle_claim_at(
        &self,
        _: &str,
        _: &str,
        _: i64,
    ) -> Result<Option<BundleClaim>, StoreError> {
        Ok(None)
    }
    async fn list_active_bundle_claims_at(
        &self,
        _: &str,
        _: i64,
    ) -> Result<Vec<BundleClaim>, StoreError> {
        Ok(vec![])
    }
}

#[async_trait]
impl BundleState for Journal {
    async fn get_scoped_bundle_state_entry(
        &self,
        _: &str,
        _: &str,
        _: &str,
    ) -> Result<Option<BundleStateEntry>, StoreError> {
        Ok(None)
    }
    async fn put_scoped_bundle_state(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: &[u8],
        _: Option<u64>,
    ) -> Result<BundleStateEntry, StoreError> {
        read_only()
    }
}

#[async_trait]
impl ModelEffortListing for Journal {
    async fn list_model_effort_preferences(
        &self,
    ) -> Result<Vec<ModelEffortPreference>, StoreError> {
        Ok(vec![])
    }
}

#[async_trait]
impl AgentModelPreferences for Journal {
    async fn list_agent_model_preferences(&self) -> Result<Vec<AgentModelPreference>, StoreError> {
        Ok(vec![])
    }
    async fn upsert_agent_model_preference(
        &self,
        _: OwnerRunId,
        _: &AgentModelPreference,
    ) -> Result<(), StoreError> {
        read_only()
    }
    async fn remove_agent_model_preference(
        &self,
        _: OwnerRunId,
        _: &AgentName,
    ) -> Result<(), StoreError> {
        read_only()
    }
    async fn upsert_agent_effort_preference(
        &self,
        _: OwnerRunId,
        _: &str,
        _: &str,
        _: i64,
    ) -> Result<(), StoreError> {
        read_only()
    }
    async fn clear_agent_effort_preference(
        &self,
        _: OwnerRunId,
        _: &str,
    ) -> Result<(), StoreError> {
        read_only()
    }
    async fn upsert_model_effort_preference(
        &self,
        _: OwnerRunId,
        _: &str,
        _: &str,
        _: &str,
        _: i64,
    ) -> Result<(), StoreError> {
        read_only()
    }
    async fn clear_model_effort_preference(
        &self,
        _: OwnerRunId,
        _: &str,
        _: &str,
    ) -> Result<(), StoreError> {
        read_only()
    }
}
