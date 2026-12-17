//! Public permission file operations, including paths from a full configuration report.
pub use super::{layers::locations::path_for_config, permission_edits::*, permission_policy::*};
use std::path::{Path, PathBuf};

pub fn permissions_path_from_report(cfg: &Path, r: &super::EffectiveConfigReport) -> PathBuf {
    r.settings.file.permissions_path(cfg, &r.provenance)
}
