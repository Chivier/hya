//! The plan that `update-preflight --plan` writes and `--commit` applies.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct PlannedBundleEntry {
    pub(super) bundle_id: String,
    pub(super) version: String,
    #[serde(default)]
    pub(super) previous_version: Option<String>,
    pub(super) archive_path: PathBuf,
    pub(super) sigstore_bundle_json: Option<String>,
    pub(super) native_abi_required: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct UpdatePreflightPlan {
    pub(super) expected_generation: u64,
    pub(super) bundles_mode: String,
    pub(super) entries: Vec<PlannedBundleEntry>,
    /// Bundles that stay on their installed version although this update covers them.
    #[serde(default)]
    pub(super) skipped: Vec<SkippedBundle>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct SkippedBundle {
    pub(super) bundle_id: String,
    pub(super) reason: String,
}

impl UpdatePreflightPlan {
    /// Prints what the committed plan did to the installed bundles and returns it as one line
    /// for `--json-progress`.
    pub(super) fn report(&self, json_progress: bool) -> String {
        if !json_progress {
            for e in &self.entries {
                match &e.previous_version {
                    Some(old) if *old != e.version => {
                        println!("Updated {} {old} -> {}", e.bundle_id, e.version);
                    }
                    Some(_) => println!("Updated {} {}", e.bundle_id, e.version),
                    None => println!("Installed {} {}", e.bundle_id, e.version),
                }
            }
            if !self.skipped.is_empty() {
                eprintln!("warning: these bundles were not updated:");
                for s in &self.skipped {
                    eprintln!("  {}: {}", s.bundle_id, s.reason);
                }
                eprintln!("Run `hya update` again to retry.");
            }
        }
        let mut detail = String::new();
        if !self.entries.is_empty() {
            detail.push_str(&format!("; {} bundle(s) updated", self.entries.len()));
        }
        if !self.skipped.is_empty() {
            let ids: Vec<_> = self.skipped.iter().map(|s| s.bundle_id.as_str()).collect();
            detail.push_str(&format!("; not updated: {}", ids.join(", ")));
        }
        detail
    }
}

pub(super) fn read_plan(path: &Path) -> Result<UpdatePreflightPlan> {
    let raw = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    serde_json::from_slice(&raw).with_context(|| format!("parse {}", path.display()))
}
