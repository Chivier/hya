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
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;

use crate::app::{ProjectScopeRefresh, ProviderManager, config};
use crate::cli_args::RelayFlags;
use crate::daemon::{DaemonSpec, upgrade_with_relay};
use crate::headless::RunFlags;
use crate::server::{ApiError as V2Error, AppState, ServerReloadControl};

pub(super) type McpMap = std::collections::BTreeMap<String, crate::plugin::mcp::McpServerConfig>;
#[derive(Default)]
struct Applied {
    digest: Option<[u8; 32]>,
    mcp: McpMap,
}
struct Candidate {
    applied: Applied,
    values: serde_json::Value,
    agent: Option<String>,
    update: crate::engine::RuntimeConfigUpdate,
}

/// Coordinates Tier 1 live reloads (config, providers, permissions, bundles, project scope)
/// and triggers Tier 2 cross-binary handoff upgrades when `binary == true`.
pub(crate) struct ServerReloader {
    state: AppState,
    providers: Arc<ProviderManager>,
    catalog_refresh: Arc<ProjectScopeRefresh>,
    db: String,
    flags: RunFlags,
    relay: RelayFlags,
    gate: Mutex<Applied>,
}

impl ServerReloader {
    #[must_use]
    pub(crate) fn new(
        state: AppState,
        providers: Arc<ProviderManager>,
        catalog_refresh: Arc<ProjectScopeRefresh>,
        db: String,
        flags: RunFlags,
        relay: RelayFlags,
    ) -> Arc<Self> {
        let initial = Self::validated(&flags).ok();
        if let Some(Candidate { values, .. }) = &initial
            && let Ok(mut config) = state.config.try_write()
        {
            *config = values.clone();
        }
        Arc::new(Self {
            state,
            providers,
            catalog_refresh,
            db,
            flags,
            relay,
            gate: Mutex::new(initial.map(|v| v.applied).unwrap_or_default()),
        })
    }

    /// Spawn a zero-polling background task that wakes whenever `FileChanges` detects
    /// a change to watched config, models, permissions, or bundle files.
    pub(crate) fn spawn_watcher(self: &Arc<Self>) {
        let notify = self.catalog_refresh.subscribe_notify();
        self.catalog_refresh.watch_global();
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

    fn validated(flags: &RunFlags) -> anyhow::Result<Candidate> {
        let path = config::active_config_path();
        config::validate_base_config(&path)?;
        let mut report = config::load_existing_layers(&path, &[])?;
        // As in config validate, open an independent PermissionsStore and compile
        // its policy before touching the live permission slots or generation.
        report.validate(&path)?;
        let models = config::models_path_from_report(&path, &report);
        config::validate_models_file(&models)?;
        let permissions = config::permissions_file::path_for_config(&path)?;
        let mut hash = Sha256::new();
        for file in [&path, &models, &permissions] {
            hash.update(Sha256::digest(config::read_opt(file)?.unwrap_or_default()));
        }
        report.apply_cli(
            flags.model.clone(),
            flags.runtime.bare,
            flags.runtime.bundles.as_deref(),
            flags.yolo,
        )?;
        let mut values = serde_json::to_value(report.table)?;
        // The generic redactor treats every `session_*` key as sensitive.
        let idle = values
            .pointer("/bundles/session_idle_secs")
            .and_then(serde_json::Value::as_u64);
        crate::admin::redact_config_json(&mut values);
        if let Some(seconds) = idle {
            values["bundles"]["session_idle_secs"] = seconds.into();
        }
        let agent = values
            .get("default_agent")
            .and_then(|a| a.as_str())
            .filter(|_| !flags.runtime.pure)
            .map(str::to_owned);
        let settings = report.settings;
        let cats = settings.categories()?;
        let mode = settings.code_mode();
        let update = crate::engine::RuntimeConfigUpdate {
            base_hooks: None,
            model_fallbacks: Some(super::runtime::category_model_fallbacks(&cats)),
            model_categories: Some(Arc::new(cats)),
            global_reasoning: Some(settings.reasoning()),
            compact_max_context: Some(settings.compact_max_context()),
            bundle_session_idle: Some(settings.bundle_session_idle()),
            code_tool: Some(
                (!flags.runtime.pure && mode != config::CodeMode::Normal).then(|| {
                    (
                        config::CodeMode::TOOL.into(),
                        mode == config::CodeMode::Only,
                    )
                }),
            ),
        };
        Ok(Candidate {
            applied: Applied {
                digest: Some(hash.finalize().into()),
                mcp: settings.mcp_servers(),
            },
            values,
            agent,
            update,
        })
    }

    async fn reconcile_from_fs(&self) -> Result<(), V2Error> {
        self.reload(None, true).await.map(|_| ())
    }

    async fn execute_reload(
        &self,
        directory: Option<String>,
        binary: bool,
    ) -> Result<pb::ReloadServerResponse, V2Error> {
        if binary {
            let _guard = self.gate.lock().await;
            return self.trigger_binary_upgrade().await;
        }
        self.reload(directory, false).await
    }

    async fn reload(
        &self,
        directory: Option<String>,
        watched: bool,
    ) -> Result<pb::ReloadServerResponse, V2Error> {
        let mut previous = self.gate.lock().await;
        let before_gen = self.state.server_generation();
        let Candidate {
            applied,
            values,
            agent,
            update,
        } = Self::validated(&self.flags).map_err(|_| {
            V2Error::invalid_argument(
                "invalid configuration: check config.toml, models.toml and permissions.toml",
            )
        })?;
        let config_changed = previous.digest != applied.digest;
        let mut errors: Vec<pb::BundleRefreshError> = Vec::new();
        let mut bundles_changed = false;
        if config_changed || !watched {
            self.state.engine.publish_config_update(update);
            self.state.set_default_agent(agent);
            *self.state.config.write().await = values;
            if !self.flags.runtime.pure
                && previous.mcp != applied.mcp
                && self
                    .catalog_refresh
                    .refresh_config_mcp(&previous.mcp, &applied.mcp)
                    .await
                    .is_err()
            {
                errors.push(pb::BundleRefreshError {
                    bundle_id: String::new(),
                    message: "MCP refresh failed".into(),
                });
            } else {
                *previous = applied;
            }
            if config_changed {
                self.catalog_refresh.watch_global();
            }
        }

        // Step 2: Refresh installed `.hyabundle` registry and bundle configs.
        let installed = self.catalog_refresh.installed();
        let registry = self.state.engine.runtime_registry();
        match if watched {
            installed.refresh_if_changed(&registry).await
        } else {
            installed.refresh_watched(&registry).await
        } {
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
        let providers_changed = self.providers.reload_catalog().await.unwrap_or_else(|err| {
            errors.push(pb::BundleRefreshError {
                bundle_id: String::new(),
                message: format!("provider catalog reload failed: {err:?}"),
            });
            false
        });

        // Step 4: Refresh global & project permission slots (permissions.toml).
        let permissions_changed = self
            .catalog_refresh
            .refresh_permission_slots()
            .await
            .unwrap_or_else(|err| {
                errors.push(pb::BundleRefreshError {
                    bundle_id: String::new(),
                    message: format!("permissions reload failed: {err:#}"),
                });
                false
            });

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
            } else {
                let place = crate::server::catalog_scope(&self.state, dir).await?;
                let result = place.refresh_bundles(&self.state).await?;
                bundles_changed |= result.changed;
            }
        }

        // Step 6: Advance generation counter, refresh TUI build ID, and broadcast catalog update.
        let engine_gen = self.state.engine.current_generation_id();
        let changed = !watched
            || bundles_changed
            || providers_changed
            || permissions_changed
            || config_changed;
        let next_gen = engine_gen.max(before_gen.saturating_add(u64::from(changed)));
        if changed {
            self.state.set_server_generation(next_gen);

            self.state
                .notify_catalog_updated_with_generation(None, next_gen, bundles_changed);
        }
        let tui_build_id = self.state.refresh_tui_build_id();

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
            flags: self.flags.clone(),
            allow_hosts,
            exe,
        };
        // Spawn the successor handoff asynchronously so this RPC returns immediately
        // before the main listener pauses to transfer its FD via SCM_RIGHTS.
        let relay = self.relay.clone();
        tokio::spawn(async move {
            if let Err(err) = upgrade_with_relay(&spec, &relay, Duration::from_secs(45)).await {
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
