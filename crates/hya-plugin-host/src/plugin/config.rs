use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use crate::plugin::manifest::Manifest;
use crate::plugin::messages::{ActivationMetadata, PluginKindWire};

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginEntry {
    #[serde(default)]
    pub kind: PluginKindWire,
    #[serde(default)]
    pub command: Vec<String>,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub config: BTreeMap<String, serde_json::Value>,
    #[serde(default)]
    pub plugin_dir: Option<PathBuf>,
}

impl PluginEntry {
    #[must_use]
    pub fn declares_process(&self) -> bool {
        !self.command.is_empty() || self.plugin_dir.is_some() || self.kind == PluginKindWire::Bun
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum ProcessLaunch {
    #[default]
    Config,
    Project(PathBuf),
    Bundle {
        root: PathBuf,
        activation: Option<ActivationMetadata>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginSpec {
    pub id: String,
    pub kind: PluginKindWire,
    pub command: Vec<String>,
    pub timeout_ms: Option<u64>,
    pub env: BTreeMap<String, String>,
    pub config: BTreeMap<String, serde_json::Value>,
    pub plugin_dir: Option<PathBuf>,
    pub launch: ProcessLaunch,
}

impl PluginSpec {
    #[must_use]
    pub fn in_project(mut self, root: PathBuf) -> Self {
        self.launch = ProcessLaunch::Project(root);
        self
    }
    #[must_use]
    pub fn in_bundle(mut self, root: PathBuf) -> Self {
        self.launch = ProcessLaunch::Bundle {
            root,
            activation: None,
        };
        self
    }
    pub fn is_activation(&self) -> bool {
        matches!(
            self.launch,
            ProcessLaunch::Bundle {
                activation: Some(_),
                ..
            }
        )
    }
    pub(crate) fn has_capabilities(&self) -> bool {
        matches!(
            self.launch,
            ProcessLaunch::Bundle {
                activation: None,
                ..
            }
        )
    }
}

#[must_use]
pub fn merge(config: BTreeMap<String, PluginEntry>, manifests: Vec<Manifest>) -> Vec<PluginSpec> {
    let (mut specs, mut seen, mut overrides) = (Vec::new(), BTreeSet::new(), BTreeMap::new());
    for (id, e) in config {
        if !e.declares_process() {
            overrides.insert(id, e);
        } else if seen.insert(id.clone()) && e.enabled != Some(false) {
            specs.push(PluginSpec {
                id,
                kind: e.kind,
                command: e.command,
                timeout_ms: e.timeout_ms,
                env: e.env,
                config: e.config,
                plugin_dir: e.plugin_dir,
                launch: ProcessLaunch::Config,
            });
        }
    }
    for m in manifests {
        let e = overrides.remove(&m.id);
        if !seen.contains(&m.id) && e.as_ref().and_then(|e| e.enabled).unwrap_or(m.enabled) {
            specs.push(PluginSpec {
                id: m.id,
                kind: m.kind,
                command: m.command,
                timeout_ms: m.timeout_ms,
                env: BTreeMap::new(),
                config: e.map(|e| e.config).unwrap_or_default(),
                plugin_dir: None,
                launch: ProcessLaunch::Config,
            });
        }
    }
    specs
}
