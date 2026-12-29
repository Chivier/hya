//! Live Tier 1 in-process hot-reload coordinator (`ServerReloader`) and Tier 2 upgrade trigger.
//!
//! Validates configuration atomically before mutating runtime state, refreshes providers,
//! permissions, installed `.hyabundle` registries, and MCP/project scopes, and publishes
//! a `CatalogUpdated` event carrying the new generation counter. Active sessions keep their
//! pinned generation snapshot untouched until interrupted+restarted or explicitly reloaded.

use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, Mutex as StdMutex, PoisonError};
use std::time::{Duration, Instant};

use hya_api::v2 as pb;
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;

use crate::app::control::McpMap;
use crate::app::tool_priority::ToolOrder;
use crate::server::ApiError as V2Error;

use super::launch::{DaemonSpec, upgrade_with_relay};
use crate::app::RunFlags;
use crate::app::{ProjectScopeRefresh, ProviderManager, config};
use crate::cli_args::RelayFlags;
use crate::daemon_handoff::{DEFAULT_UPDATE_FREEZE_TTL_SECS, MAX_UPDATE_FREEZE_TTL_SECS};
use crate::server::{AppState, ServerReloadControl};

// Keep existing user log filters working after moving reload orchestration.
const LOG_TARGET: &str = "hya_backend::app::reload";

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
pub(super) struct ServerReloader {
    state: AppState,
    providers: Arc<ProviderManager>,
    catalog_refresh: Arc<ProjectScopeRefresh>,
    db: String,
    flags: RunFlags,
    relay: RelayFlags,
    gate: Mutex<Applied>,
    freeze_until: StdMutex<Option<Instant>>,
}

impl ServerReloader {
    #[must_use]
    pub(super) fn new(
        state: AppState,
        providers: Arc<ProviderManager>,
        catalog_refresh: Arc<ProjectScopeRefresh>,
        db: String,
        flags: RunFlags,
        relay: RelayFlags,
    ) -> Arc<Self> {
        let initial = Self::validated(&flags).ok();
        if let Some(Candidate { values, .. }) = &initial {
            state.initialize_config(values);
        }
        Arc::new(Self {
            state,
            providers,
            catalog_refresh,
            db,
            flags,
            relay,
            gate: Mutex::new(initial.map(|v| v.applied).unwrap_or_default()),
            freeze_until: StdMutex::new(None),
        })
    }

    /// Spawn a zero-polling background task that wakes whenever `FileChanges` detects
    /// a change to watched config, models, permissions, or bundle files.
    pub(super) fn spawn_watcher(self: &Arc<Self>) {
        let notify = self.catalog_refresh.subscribe_notify();
        self.catalog_refresh.watch_global();
        let reloader = Arc::clone(self);
        self.state.spawn_background_until_drained(async move {
            let mut changed = notify.notified();
            loop {
                changed.await;
                // Coalesce burst writes briefly (e.g. editor rename/save sequences).
                tokio::time::sleep(Duration::from_millis(75)).await;
                // Listen before reading, so a change during the reload starts another one.
                changed = notify.notified();
                // The change may have created a directory of a watched file.
                reloader.catalog_refresh.watch_global();
                if let Err(err) = reloader.reconcile_from_fs().await {
                    tracing::debug!(target: LOG_TARGET, error = %err.message(), "background file-watch reload skipped");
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
        crate::app::config::redact_config_json(&mut values);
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
            model_fallbacks: Some(hya_app::app::runtime::category_model_fallbacks(&cats)),
            model_categories: Some(Arc::new(cats)),
            global_reasoning: Some(settings.reasoning()),
            compact_max_context: Some(settings.compact_max_context()),
            bundle_session_idle: Some(settings.bundle_session_idle()),
            full_plane_grants: Some(settings.full_plane_grants().clone()),
            code_tool: Some(
                mode.active_tool(settings.code_repl(), flags.runtime.pure)?
                    .map(|name| (name.into(), mode == config::CodeMode::Only)),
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

    /// Pause background filesystem-watch reloads for up to `ttl` (default/capped at 60s)
    /// so `hya update` can commit `registry.sqlite3` without triggering $G_{old}$ to load
    /// next-generation bundles.
    pub(super) fn freeze_updates(&self, ttl: Duration) -> u64 {
        let secs = if ttl.is_zero() {
            DEFAULT_UPDATE_FREEZE_TTL_SECS
        } else {
            ttl.as_secs().clamp(1, MAX_UPDATE_FREEZE_TTL_SECS)
        };
        let deadline = Instant::now() + Duration::from_secs(secs);
        *self
            .freeze_until
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(deadline);
        secs
    }

    /// Resume background filesystem-watch reloads immediately.
    pub(super) fn thaw_updates(&self) {
        *self
            .freeze_until
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = None;
    }

    /// Return `true` when background filesystem-watch reloads are currently paused,
    /// automatically clearing an expired freeze deadline so a crashed updater self-heals.
    #[must_use]
    pub(super) fn is_update_frozen(&self) -> bool {
        let mut guard = self
            .freeze_until
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match *guard {
            Some(deadline) if Instant::now() < deadline => true,
            Some(_) => {
                *guard = None;
                false
            }
            None => false,
        }
    }

    async fn reconcile_from_fs(&self) -> Result<(), V2Error> {
        if self.is_update_frozen() {
            tracing::debug!(target: LOG_TARGET, "background file-watch reload suppressed during UpdateFreeze");
            return Ok(());
        }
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
            mut update,
        } = Self::validated(&self.flags).map_err(|_| {
            V2Error::invalid_argument(
                "invalid configuration: check config.toml, models.toml and permissions.toml",
            )
        })?;
        // Startup registers the script tool, so a new `tools.code.repl` needs a restart. Until then
        // the name must stay the registered one: `only` hides the other tools behind it.
        if let Some(Some((name, _))) = &mut update.code_tool {
            let offered = self.state.engine.tool_schemas();
            if let Some(running) = [true, false]
                .map(config::CodeMode::tool)
                .into_iter()
                .find(|tool| offered.iter().any(|s| s.name.as_str() == *tool))
            {
                *name = running.into();
            }
        }
        let config_changed = previous.digest != applied.digest;
        let mut errors: Vec<pb::BundleRefreshError> = Vec::new();
        let mut bundles_changed = false;
        if config_changed || !watched {
            self.state.publish_config(update, agent, values).await;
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

        // tool-priority.toml. The bundles and the MCP servers are up to date.
        let priority_changed =
            !self.flags.runtime.pure && self.catalog_refresh.refresh_tool_priority(&registry);
        if let Some(message) = self.catalog_refresh.tool_priority_error() {
            errors.push(pb::BundleRefreshError {
                bundle_id: String::new(),
                message: format!("keeping the last valid order of tool providers: {message}"),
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
            } else {
                bundles_changed |= self.state.refresh_directory_bundles(dir).await?;
            }
        }

        // Step 6: Advance generation counter, refresh TUI build ID, and broadcast catalog update.
        let changed = !watched
            || bundles_changed
            || providers_changed
            || permissions_changed
            || priority_changed
            || config_changed;
        let (next_gen, tui_build_id) =
            self.state
                .complete_reload(before_gen, changed, bundles_changed);

        Ok(pb::ReloadServerResponse {
            generation: next_gen,
            instance_id: self.state.instance_id().to_owned(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            handoff_started: false,
            next_url: String::new(),
            tui_build_id,
            errors,
        })
    }

    async fn edit_tool_order(
        &self,
        tool: &str,
        providers: Option<&[String]>,
        project: Option<&Path>,
    ) -> Result<(), V2Error> {
        let _guard = self.gate.lock().await;
        if self.flags.runtime.pure {
            return Err(V2Error::failed_precondition(
                "this daemon runs with --pure and does not use tool-priority.toml",
            ));
        }
        if self.is_update_frozen() {
            return Err(V2Error::failed_precondition(
                "an update of hya is in progress",
            ));
        }
        let before = self.state.server_generation();
        let registry = self.state.engine.runtime_registry();
        let runtime = registry.active_snapshot().generation();
        // The default order needs the bundles that are installed now.
        let bundles_changed = self
            .catalog_refresh
            .installed()
            .refresh_if_changed(&registry)
            .await?;
        let (edited, changed) = if let Some(dir) = project {
            let refresh = &self.catalog_refresh;
            let edited = refresh
                .edit_project_tool_order(&self.state.engine, dir, tool, providers)
                .await;
            let changed = edited.is_ok();
            (edited, changed)
        } else {
            let edited = self
                .catalog_refresh
                .edit_tool_order(&registry, tool, providers);
            let changed = registry.active_snapshot().generation() != runtime;
            (edited, changed)
        };
        self.state.complete_reload(before, changed, bundles_changed);
        edited.map_err(|e| V2Error::invalid_argument(format!("{e:#}")))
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
        let exe = crate::install_layout::active_bin_hya().map_err(|err| {
            V2Error::internal(format!("resolve active hya executable for upgrade: {err}"))
        })?;
        let current_url = crate::daemon::read_discovery(&paths.discovery)
            .map(|d| d.url)
            .unwrap_or_default();
        let allow_hosts = self.state.additional_hosts();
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
                tracing::warn!(target: LOG_TARGET, %err, "background binary hot-reload upgrade failed");
            }
        });
        Ok(pb::ReloadServerResponse {
            generation: self.state.server_generation(),
            instance_id: self.state.instance_id().to_owned(),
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

    fn tool_orders(&self) -> std::collections::BTreeMap<String, ToolOrder> {
        self.catalog_refresh.tool_orders()
    }

    fn set_tool_order<'a>(
        &'a self,
        tool: &'a str,
        providers: Option<&'a [String]>,
        project: Option<&'a Path>,
    ) -> Pin<Box<dyn Future<Output = Result<(), V2Error>> + Send + 'a>> {
        Box::pin(self.edit_tool_order(tool, providers, project))
    }

    fn freeze_updates(&self, ttl: Duration) -> u64 {
        Self::freeze_updates(self, ttl)
    }

    fn thaw_updates(&self) {
        Self::thaw_updates(self);
    }

    fn is_update_frozen(&self) -> bool {
        Self::is_update_frozen(self)
    }
}
