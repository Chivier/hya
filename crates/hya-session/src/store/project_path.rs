use super::StoreError;
use std::path::{Component, Path, PathBuf};

/// Normalize one Project root, or a path to resolve against roots: it must be
/// absolute; `.` components, repeated and trailing separators are dropped.
/// A `..` component is rejected rather than resolved, because resolving it
/// lexically can disagree with the filesystem when a symlink precedes it.
/// The path is not canonicalized and need not exist.
///
/// # Errors
/// [`StoreError::ProjectRootNotAbsolute`] for a relative or empty path;
/// [`StoreError::ProjectRootInvalid`] for a `..` component.
pub fn normalize_project_path(path: &str) -> Result<String, StoreError> {
    let raw = Path::new(path);
    if !raw.is_absolute() {
        return Err(StoreError::ProjectRootNotAbsolute {
            path: path.to_string(),
        });
    }
    let mut normalized = PathBuf::new();
    for component in raw.components() {
        match component {
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => {
                normalized.push(component);
            }
            Component::CurDir => {}
            Component::ParentDir => {
                return Err(StoreError::ProjectRootInvalid {
                    path: path.to_string(),
                    reason: "a `..` component is not allowed",
                });
            }
        }
    }
    normalized
        .to_str()
        .map(str::to_owned)
        .ok_or_else(|| StoreError::ProjectRootInvalid {
            path: path.to_string(),
            reason: "not valid UTF-8",
        })
}
