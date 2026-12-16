//! Per-Project plugin tier: `<root>/.hya/plugins/<name>/plugin.toml`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use crate::app::plugin_adapter::prepared_plugin_host;
use crate::engine::{RuntimeSource, RuntimeSourceId};
use crate::plugin::{HostInfo, PluginHost};

#[derive(Clone, Debug)]
pub(crate) struct ProjectPluginSettings {
    enabled: bool,
    configured: BTreeSet<String>,
    host: HostInfo,
}

impl Default for ProjectPluginSettings {
    fn default() -> Self {
        Self::new(crate::app::host_info())
    }
}

impl ProjectPluginSettings {
    #[must_use]
    pub fn new(host: HostInfo) -> Self {
        Self {
            enabled: true,
            configured: BTreeSet::new(),
            host,
        }
    }
    #[must_use]
    pub(crate) fn disabled() -> Self {
        Self {
            enabled: false,
            ..Self::default()
        }
    }
    #[must_use]
    pub(crate) fn with_configured_ids(mut self, ids: impl IntoIterator<Item = String>) -> Self {
        self.configured.extend(ids);
        self
    }
    #[must_use]
    pub(crate) fn enabled(&self) -> bool {
        self.enabled
    }
}

#[derive(Default)]
pub(crate) struct ProjectPlugins {
    records: BTreeMap<PathBuf, PluginRecord>,
}

#[derive(Default)]
struct PluginRecord {
    digest: Option<[u8; 32]>,
    source: Option<RuntimeSourceId>,
    error: Option<String>,
}

impl ProjectPlugins {
    pub(crate) async fn refresh(
        &mut self,
        roots: &[PathBuf],
        settings: &ProjectPluginSettings,
        entries: BTreeMap<String, crate::plugin::config::PluginEntry>,
        retained: &[RuntimeSource],
        explicit: bool,
    ) -> (Vec<RuntimeSource>, Vec<String>, bool) {
        if !settings.enabled {
            self.records.clear();
            return (Vec::new(), Vec::new(), false);
        }
        let mut changed = false;
        let mut seen = settings.configured.clone();
        seen.extend(
            entries
                .iter()
                .filter_map(|(id, e)| e.declares_process().then_some(id.clone())),
        );
        let (mut present, mut sources, mut errors) = (BTreeSet::new(), Vec::new(), Vec::new());
        for root in roots {
            let inputs = match crate::app::plugins::project_plugin_inputs(root, &entries) {
                Ok(i) => i,
                Err(e) => {
                    errors.push(format!("project plugins {}: {e}", root.display()));
                    for (path, rec) in &self.records {
                        if path.starts_with(crate::app::plugins::root_plugins_dir(root)) {
                            present.insert(path.clone());
                            if let Some(id) = &rec.source
                                && let Some(s) = retained.iter().find(|s| s.id() == id)
                            {
                                seen.insert(id.configured_id().to_string());
                                sources.push(s.clone());
                            }
                        }
                    }
                    continue;
                }
            };
            for crate::app::plugins::ProjectPluginInput { path, digest, spec } in inputs {
                present.insert(path.clone());
                let prev = self.records.entry(path.clone()).or_default();
                let mut source = prev
                    .source
                    .as_ref()
                    .and_then(|id| retained.iter().find(|s| s.id() == id))
                    .cloned();
                let id = match &spec {
                    Ok(Some(s)) => Some(s.id.as_str()),
                    Err(_) => prev.source.as_ref().map(|s| s.configured_id()),
                    Ok(None) => None,
                };
                if let Some(id) = id
                    && !seen.insert(id.to_string())
                {
                    changed |= prev.source.is_some();
                    *prev = PluginRecord::default();
                    continue;
                }
                if prev.digest != Some(digest) || (explicit && prev.error.is_some()) {
                    prev.digest = Some(digest);
                    let prep = match spec {
                        Err(e) => Err(e),
                        Ok(None) => Ok(None),
                        Ok(Some(spec)) => {
                            let id = spec.id.clone();
                            let (host, fails) = PluginHost::connect_all_observed(
                                vec![spec.in_project(root.clone())],
                                settings.host.clone(),
                            )
                            .await;
                            match fails.get(&id) {
                                Some(e) => Err(e.to_string()),
                                None => prepared_plugin_host(host)
                                    .map(Some)
                                    .map_err(|e| e.to_string()),
                            }
                        }
                    };
                    match prep {
                        Ok(p) => {
                            changed |= p.is_some() || prev.source.is_some();
                            prev.source = p.as_ref().map(|s| s.id().clone());
                            source = p;
                            prev.error = None;
                        }
                        Err(e) => prev.error = Some(e),
                    }
                }
                if let Some(e) = &prev.error {
                    errors.push(format!("{}: {e}", path.display()));
                }
                if let Some(s) = source {
                    sources.push(s);
                }
            }
        }
        self.records.retain(|p, r| {
            let keep = present.contains(p);
            changed |= !keep && r.source.is_some();
            keep
        });
        (sources, errors, changed)
    }
}
