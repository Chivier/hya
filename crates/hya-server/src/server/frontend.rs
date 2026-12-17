//! Frontend identity from a release manifest or a deterministic asset digest.
use sha2::{Digest as _, Sha256};
use std::path::PathBuf;

fn hash_asset_files(
    base: &std::path::Path,
    rel_paths: &[&str],
    extra_dirs: &[&str],
) -> Option<String> {
    let mut files: Vec<(String, PathBuf)> = Vec::new();
    for &rel in rel_paths {
        let p = base.join(rel);
        if p.is_file() {
            files.push((rel.to_owned(), p));
        }
    }
    for &dir_rel in extra_dirs {
        let dir = base.join(dir_rel);
        if let Ok(entries) = std::fs::read_dir(&dir) {
            let mut names: Vec<_> = entries
                .flatten()
                .filter(|e| e.path().is_file())
                .map(|e| {
                    let name = e.file_name().to_string_lossy().into_owned();
                    (format!("{dir_rel}/{name}"), e.path())
                })
                .collect();
            names.sort_by(|a, b| a.0.cmp(&b.0));
            files.extend(names);
        }
    }
    if files.is_empty() {
        return None;
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    files.dedup_by(|a, b| a.0 == b.0);
    let mut hasher = Sha256::new();
    let mut hashed_any = false;
    for (label, path) in files {
        if let Ok(bytes) = std::fs::read(&path) {
            hasher.update(label.as_bytes());
            hasher.update(b"\0");
            hasher.update(&bytes);
            hasher.update(b"\0");
            hashed_any = true;
        }
    }
    if !hashed_any {
        return None;
    }
    let hex_full = hex::encode(hasher.finalize());
    Some(format!(
        "{}-{}",
        crate::version::BACKEND_VERSION,
        &hex_full[..12]
    ))
}

fn resolve_frontend_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(release_root) = crate::install_layout::self_release_root() {
        roots.push(release_root);
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Ok(canon) = exe.canonicalize()
            && let Some(prefix) = canon.parent().and_then(std::path::Path::parent)
        {
            if !roots.iter().any(|r| r == prefix) {
                roots.push(prefix.to_path_buf());
            }
            if let Some(repo) = prefix.parent()
                && !roots.iter().any(|r| r == repo)
            {
                roots.push(repo.to_path_buf());
            }
        }
        if let Some(prefix) = exe.parent().and_then(std::path::Path::parent)
            && !roots.iter().any(|r| r == prefix)
        {
            roots.push(prefix.to_path_buf());
        }
    }
    roots
}

/// Compute a deterministic content-digest build identifier for the installed TUI
/// bundle rooted at `root`, preferring `release-manifest.json` when present.
#[must_use]
pub(crate) fn compute_tui_build_id_from_root(root: &std::path::Path) -> Option<String> {
    if let Ok(Some(manifest)) = crate::install_layout::read_release_manifest(root)
        && !manifest.frontend.tui_build_id.is_empty()
    {
        return Some(manifest.frontend.tui_build_id);
    }
    for sub in ["lib/hya/tui", "packages/hya-tui"] {
        let dir = root.join(sub);
        if dir.is_dir()
            && let Some(id) = hash_asset_files(
                &dir,
                &[
                    "dist/app.js",
                    "dist/run.js",
                    "dist/grpc_client.js",
                    "src/main.ts",
                    "src/reload.ts",
                    "src/extensions/confine.ts",
                    "package.json",
                    "frontend-version.ts",
                ],
                &[],
            )
        {
            return Some(id);
        }
    }
    None
}

/// Compute a deterministic content-digest build identifier for the installed
/// `hya-tui-web` assets rooted at `root`, preferring `release-manifest.json` when present.
#[must_use]
pub(crate) fn compute_tui_web_build_id_from_root(root: &std::path::Path) -> Option<String> {
    if let Ok(Some(manifest)) = crate::install_layout::read_release_manifest(root)
        && !manifest.frontend.tui_web_build_id.is_empty()
    {
        return Some(manifest.frontend.tui_web_build_id);
    }
    for sub in ["lib/hya/tui-web", "packages/hya-tui-web"] {
        let dir = root.join(sub);
        if dir.is_dir()
            && let Some(id) = hash_asset_files(
                &dir,
                &[
                    "dist/web/index.html",
                    "src/main.ts",
                    "src/protocol.ts",
                    "package.json",
                ],
                &["dist/web"],
            )
        {
            return Some(id);
        }
    }
    None
}

/// Compute a deterministic build/version identifier for the installed TUI bundle so
/// connected TUI clients can detect whether a server upgrade also updated the TUI.
///
/// Prefers `frontend.tui_build_id` from the release's `release-manifest.json` and falls
/// back to a content digest of the installed or source-tree TUI assets.
#[must_use]
pub fn compute_tui_build_id() -> String {
    if let Some(manifest) = crate::install_layout::self_release_manifest()
        && !manifest.frontend.tui_build_id.is_empty()
    {
        return manifest.frontend.tui_build_id;
    }
    for root in resolve_frontend_roots() {
        if let Some(id) = compute_tui_build_id_from_root(&root) {
            return id;
        }
    }
    crate::version::BACKEND_VERSION.to_owned()
}

/// Compute a deterministic build/version identifier for the installed `hya-tui-web`
/// static assets so browser hosts can detect static-asset refreshes on upgrade.
#[must_use]
pub fn compute_tui_web_build_id() -> String {
    if let Some(manifest) = crate::install_layout::self_release_manifest()
        && !manifest.frontend.tui_web_build_id.is_empty()
    {
        return manifest.frontend.tui_web_build_id;
    }
    for root in resolve_frontend_roots() {
        if let Some(id) = compute_tui_web_build_id_from_root(&root) {
            return id;
        }
    }
    crate::version::BACKEND_VERSION.to_owned()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn build_ids_prefer_release_manifest_and_hash_assets_deterministically() {
        let dir = tempfile::tempdir().unwrap();
        let tui_dir = dir.path().join("lib/hya/tui");
        let web_dir = dir.path().join("lib/hya/tui-web/dist/web");
        std::fs::create_dir_all(tui_dir.join("dist")).unwrap();
        std::fs::create_dir_all(&web_dir).unwrap();
        std::fs::write(tui_dir.join("dist/app.js"), b"console.log('v1');").unwrap();
        std::fs::write(web_dir.join("index.html"), b"<html>v1</html>").unwrap();

        let id_tui_1 = compute_tui_build_id_from_root(dir.path()).unwrap();
        let id_web_1 = compute_tui_web_build_id_from_root(dir.path()).unwrap();
        assert!(id_tui_1.starts_with(crate::version::BACKEND_VERSION));
        assert!(id_web_1.starts_with(crate::version::BACKEND_VERSION));

        // Changing content changes the content-digest build ID deterministically.
        std::fs::write(tui_dir.join("dist/app.js"), b"console.log('v2');").unwrap();
        std::fs::write(web_dir.join("index.html"), b"<html>v2</html>").unwrap();
        let id_tui_2 = compute_tui_build_id_from_root(dir.path()).unwrap();
        let id_web_2 = compute_tui_web_build_id_from_root(dir.path()).unwrap();
        assert_ne!(id_tui_1, id_tui_2);
        assert_ne!(id_web_1, id_web_2);

        // release-manifest.json overrides the fallback digest.
        std::fs::write(
            dir.path().join("release-manifest.json"),
            r#"{
                "schema_version": 1,
                "version": "0.65.0",
                "frontend": {
                    "tui_build_id": "0.65.0-aaaaaaaaaaaa",
                    "tui_web_build_id": "0.65.0-bbbbbbbbbbbb"
                }
            }"#,
        )
        .unwrap();
        assert_eq!(
            compute_tui_build_id_from_root(dir.path()).as_deref(),
            Some("0.65.0-aaaaaaaaaaaa")
        );
        assert_eq!(
            compute_tui_web_build_id_from_root(dir.path()).as_deref(),
            Some("0.65.0-bbbbbbbbbbbb")
        );
    }
}
