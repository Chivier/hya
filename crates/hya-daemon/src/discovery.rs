//! On-disk discovery records read by clients and successive daemon versions.

use std::path::{Path, PathBuf};

use hya_install_layout::database::{DatabasePaths, database_paths};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProfileLaunchSource {
    #[default]
    Base,
    Env,
    Cli,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveredLaunch {
    #[serde(default)]
    pub profile_source: ProfileLaunchSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub explicit_profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Discovery {
    pub url: String,
    pub pid: u32,
    pub version: String,
    pub started_at: u64,
    #[serde(default)]
    pub generation: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay: Option<DiscoveredRelay>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allow_hosts: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch: Option<DiscoveredLaunch>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveredRelay {
    pub proxy_url: String,
    #[serde(default = "auto_t")]
    pub transport: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca: Option<PathBuf>,
    #[serde(default)]
    pub ephemeral: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heartbeat_secs: Option<u64>,
}
fn auto_t() -> String {
    "auto".into()
}

pub fn paths(db: &str) -> Option<DatabasePaths> {
    database_paths(db).ok().flatten()
}
pub fn log_path(db: &str) -> Option<PathBuf> {
    paths(db).map(|p| p.log)
}
pub fn read_discovery(p: &Path) -> Option<Discovery> {
    serde_json::from_slice(&std::fs::read(p).ok()?).ok()
}
