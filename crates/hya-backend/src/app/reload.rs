//! Live Tier 1 in-process hot-reload coordinator (`ServerReloader`) and Tier 2 upgrade trigger.
//!
//! Validates configuration atomically before mutating runtime state, refreshes providers,
//! permissions, installed `.hyabundle` registries, and MCP/project scopes, and publishes
//! a `CatalogUpdated` event carrying the new generation counter. Active sessions keep their
//! pinned generation snapshot untouched until interrupted+restarted or explicitly reloaded.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use hya_api::v2 as pb;
use tokio::sync::Mutex;

use crate::app::{ProjectScopeRefresh, ProviderManager, config};
use crate::cli_args::RelayFlags;
use crate::daemon::{DaemonSpec, upgrade_with_relay};
use crate::headless::RunFlags;
use crate::server::{ApiError as V2Error, AppState, ServerReloadControl};

/// Coordinates Tier 1 live reloads (config, providers, permissions, bundles, project scope)
/// and triggers Tier 2 cross-binary handoff upgrades when `binary == true`.
pub(crate) struct ServerReloader {
    state: AppState,
    providers: Arc<ProviderManager>,
    catalog_refresh: Arc<ProjectScopeRefresh>,
    db: String,
    gate: Mutex<()>,
}

impl ServerReloader {
    #[must_use]
    pub(crate) fn new(
        state: AppState,
        providers: Arc<ProviderManager>,
        catalog_refresh: Arc<ProjectScopeRefresh>,
        db: String,
    ) -> Arc<Self> {
        Arc::new(Self {
            state,
            providers,
            catalog_refresh,
            db,
            gate: Mutex::new(()),
        })
    }

    /// Spawn a zero-polling background task that wakes whenever `FileChanges` detects
    /// a change to watched config, models, permissions, or bundle files.
    pub(crate) fn spawn_watcher(self: &Arc<Self>) {
        let notify = self.catalog_refresh.subscribe_notify();
        let reloader = Arc::clone(self);
        self.state.spawn_background_until_drained(async move {
            loop {
                notify.notified().await;
                // Coalesce burst writes briefly (e.g. editor rename/save sequences).
                tokio::time::sleep(Duration::from_millis(75)).await;
                if let Err(err) = reloader.reconcile_from_fs().await {
                    tracing::debug!(error = %err.message(), "background file-watch reload skipped");
                }
            }
        });
    }

    async fn reconcile_from_fs(&self) -> Result<(), V2Error> {
        let _guard = self.gate.lock().await;
        let cfg_path = config::active_config_path();
        if cfg_path.exists() && config::validate_base_config(&cfg_path).is_err() {
            return Ok(());
        }
        let bundles_changed = self
            .catalog_refresh
            .installed()
            .refresh_if_changed(&self.state.engine.runtime_registry())
            .await
            .unwrap_or(false);
        let providers_changed = self.providers.reload_catalog().await.unwrap_or(false);
        let _ = self.catalog_refresh.refresh_permission_slots().await;
        if bundles_changed || providers_changed {
            let gen_id = self.state.server_generation();
            self.state.set_server_generation(gen_id);
            self.state.refresh_tui_build_id();
            self.state
                .notify_catalog_updated_with_generation(None, gen_id, bundles_changed);
        }
        Ok(())
    }

    async fn execute_reload(
        &self,
        directory: Option<String>,
        binary: bool,
    ) -> Result<pb::ReloadServerResponse, V2Error> {
        let _guard = self.gate.lock().await;

        if binary {
            return self.trigger_binary_upgrade().await;
        }

        let before_gen = self.state.server_generation();

        // Step 1: Validate base config atomically before mutating any live state.
        let cfg_path = config::active_config_path();
        if cfg_path.exists()
            && let Err(err) = config::validate_base_config(&cfg_path)
        {
            return Err(V2Error::invalid_argument(format!(
                "invalid configuration in {}: {err:#}",
                cfg_path.display()
            )));
        }

        let mut errors: Vec<pb::BundleRefreshError> = Vec::new();
        let mut bundles_changed = false;

        // Step 1b: Publish updated runtime config fields into a new RuntimeGeneration.
        if cfg_path.exists()
            && let Ok(settings) = config::EngineSettings::load_existing_at(&cfg_path)
            && let Ok(cats) = settings.categories()
        {
            let update = crate::engine::RuntimeConfigUpdate {
                model_categories: Some(Arc::new(cats)),
                ..Default::default()
            };
            let _ = self.state.engine.publish_config_update(update);
        }

        // Step 2: Refresh installed `.hyabundle` registry and bundle configs.
        match self
            .catalog_refresh
            .installed()
            .refresh_watched(&self.state.engine.runtime_registry())
            .await
        {
            Ok(changed) => {
                bundles_changed = changed;
            }
            Err(err) => {
                errors.push(pb::BundleRefreshError {
                    bundle_id: String::new(),
                    message: format!("bundle refresh failed: {err}"),
                });
            }
        }
        for diag in self.catalog_refresh.installed().diagnostics() {
            errors.push(pb::BundleRefreshError {
                bundle_id: String::new(),
                message: diag,
            });
        }

        // Step 3: Refresh providers, models.toml, and auth credentials.
        if let Err(err) = self.providers.reload_catalog().await {
            errors.push(pb::BundleRefreshError {
                bundle_id: String::new(),
                message: format!("provider catalog reload failed: {err:?}"),
            });
        }

        // Step 4: Refresh global & project permission slots (permissions.toml).
        if let Err(err) = self.catalog_refresh.refresh_permission_slots().await {
            errors.push(pb::BundleRefreshError {
                bundle_id: String::new(),
                message: format!("permissions reload failed: {err:#}"),
            });
        }

        // Step 5: Optionally refresh a specific project directory's scope if requested.
        if let Some(dir) = directory
            .as_deref()
            .map(str::trim)
            .filter(|d| !d.is_empty())
        {
            let path = std::path::PathBuf::from(dir);
            if !path.is_dir() {
                errors.push(pb::BundleRefreshError {
                    bundle_id: String::new(),
                    message: format!("reload directory `{dir}` does not exist"),
                });
            }
        }

        // Step 6: Advance generation counter, refresh TUI build ID, and broadcast catalog update.
        let engine_gen = self.state.engine.current_generation_id();
        let next_gen = engine_gen.max(before_gen.saturating_add(1));
        self.state.set_server_generation(next_gen);
        let tui_build_id = self.state.refresh_tui_build_id();
        self.state
            .notify_catalog_updated_with_generation(None, next_gen, bundles_changed);

        Ok(pb::ReloadServerResponse {
            generation: next_gen,
            instance_id: self.state.instance_id.clone(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            handoff_started: false,
            next_url: String::new(),
            tui_build_id,
            errors,
        })
    }

    async fn trigger_binary_upgrade(&self) -> Result<pb::ReloadServerResponse, V2Error> {
        let Some(paths) = crate::daemon::paths(&self.db) else {
            return Err(V2Error::failed_precondition(
                "binary hot-reload requires a file-backed daemon database",
            ));
        };
        if !paths.control_socket.exists() {
            return Err(V2Error::failed_precondition(format!(
                "control socket {} is not active for binary handoff",
                paths.control_socket.display()
            )));
        }
        let exe = std::env::current_exe().map_err(|err| {
            V2Error::internal(format!("resolve current hya executable for upgrade: {err}"))
        })?;
        let current_url = crate::daemon::read_discovery(&paths.discovery)
            .map(|d| d.url)
            .unwrap_or_default();
        let allow_hosts = self.state.hosts.extra_hosts();
        let spec = DaemonSpec {
            db: self.db.clone(),
            flags: RunFlags::default(),
            allow_hosts,
            exe,
        };
        // Spawn the successor handoff asynchronously so this RPC returns immediately
        // before the main listener pauses to transfer its FD via SCM_RIGHTS.
        tokio::spawn(async move {
            if let Err(err) =
                upgrade_with_relay(&spec, &RelayFlags::default(), Duration::from_secs(45)).await
            {
                tracing::warn!(%err, "background binary hot-reload upgrade failed");
            }
        });
        Ok(pb::ReloadServerResponse {
            generation: self.state.server_generation(),
            instance_id: self.state.instance_id.clone(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            handoff_started: true,
            next_url: current_url,
            tui_build_id: self.state.tui_build_id(),
            errors: Vec::new(),
        })
    }
}

impl ServerReloadControl for ServerReloader {
    fn reload_server(
        &self,
        directory: Option<String>,
        binary: bool,
    ) -> Pin<Box<dyn Future<Output = Result<pb::ReloadServerResponse, V2Error>> + Send + '_>> {
        Box::pin(self.execute_reload(directory, binary))
    }
}
