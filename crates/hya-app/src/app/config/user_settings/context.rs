//! A settings editor is bound to the paths and permission store selected at launch.
use super::super::permission_policy::PermissionsStore;
use serde_json::Value as J;
use std::{path::PathBuf, sync::Arc};

/// One of the user configuration files.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UserFile {
    /// `config.toml`.
    Config,
    /// `permissions.toml`.
    Permissions,
}

/// A user file as stored.
#[derive(Debug, Clone, PartialEq)]
pub struct FileSnapshot {
    pub path: PathBuf,
    pub exists: bool,
    /// The file's keys as JSON, secrets masked; empty when `error` is set.
    pub values: J,
    pub error: Option<String>,
}

/// A `config.toml` key set by a layer above the base file.
#[derive(Debug, Clone, PartialEq)]
pub struct Override {
    pub path: Vec<String>,
    pub source: String,
    pub value: J,
}

/// One key to set (`Some`) or remove (`None`).
pub type Edit = (Vec<String>, Option<J>);

/// The process keeps using these settings until restart, even when a PATCH
/// changes the profile or redirects the next launch to another permissions file.
pub struct SettingsContext {
    pub profile: String,
    pub overrides: Vec<Override>,
    pub(super) config: PathBuf,
    pub(super) permissions: PathBuf,
    pub(super) preset: Option<String>,
    pub(super) live: Option<Arc<PermissionsStore>>,
}

impl SettingsContext {
    /// Base `config.toml` path bound to this running process.
    #[must_use]
    pub fn config_path(&self) -> &std::path::Path {
        &self.config
    }
}
