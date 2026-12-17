//! Translate the source workspace into a build tree and a public bundle.
use super::{BundleSource, checked};
use anyhow::{Context as _, Result};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Use the same SDK for workspace path dependencies and Cargo patches. The
/// checkout is private. Never merge into an existing directory or follow a
/// checkout-supplied link, and never modify a cached or user-provided SDK.
pub(super) fn workspace_sdk(root: &Path, sdk: &Path, lock: &[u8]) -> Result<PathBuf> {
    let dest = root.join(".abi-sdk-v3");
    fs::create_dir(&dest).context("checkout must leave .abi-sdk-v3 for the selected SDK")?;
    checked(
        Command::new("cp").arg("-R").arg(sdk.join(".")).arg(&dest),
        "stage SDK",
    )?;
    let path = dest.join("Cargo.lock");
    if path.symlink_metadata().is_ok() {
        fs::remove_file(&path)?;
    }
    fs::write(path, lock)?;
    Ok(dest.canonicalize()?)
}

/// Source recipes can omit the platform-dependent library name. Old recipes
/// with a declared destination keep both their path and original manifest.
pub(super) fn attach_library(
    source: BundleSource,
    declared: Option<String>,
    built: &Path,
) -> Result<BundleSource> {
    let bytes = fs::read(built)?;
    if let Some(path) = declared {
        return Ok(source.with_file(path, bytes));
    }
    let file = built
        .file_name()
        .and_then(|n| n.to_str())
        .context("UTF-8 library name")?;
    let path = format!("native/{file}");
    let manifest = source
        .files()
        .iter()
        .find(|f| f.path() == "bundle.yaml")
        .context("missing bundle.yaml")?;
    let mut value: serde_json::Value = serde_norway::from_slice(manifest.bytes())?;
    value["runtime"]["library"] = path.clone().into();
    Ok(source
        .with_file("bundle.yaml", serde_norway::to_string(&value)?)
        .with_file(path, bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn source_and_predeclared_destinations() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let library = tmp.path().join("libexample.so");
        fs::write(&library, b"demo")?;
        for declared in [None, Some("custom/location.so".to_owned())] {
            let mut yaml = String::from("runtime:\n  kind: native\n");
            if let Some(path) = &declared {
                yaml.push_str(&format!("  library: {path}\n"));
            }
            let source =
                BundleSource::new("fixture", vec![]).with_file("bundle.yaml", yaml.clone());
            let out = attach_library(source, declared.clone(), &library)?;
            let path = declared.as_deref().unwrap_or("native/libexample.so");
            let file = |name| {
                out.files()
                    .iter()
                    .find(|f| f.path() == name)
                    .unwrap()
                    .bytes()
            };
            let value: serde_json::Value = serde_norway::from_slice(file("bundle.yaml"))?;
            assert_eq!(value["runtime"]["library"], path);
            assert_eq!(file(path), b"demo");
            if declared.is_some() {
                assert_eq!(file("bundle.yaml"), yaml.as_bytes());
            }
        }
        Ok(())
    }

    #[test]
    fn staging_refuses_a_checkout_supplied_sdk() -> Result<()> {
        let checkout = tempfile::tempdir()?;
        let original = tempfile::tempdir()?;
        fs::write(original.path().join("Cargo.lock"), b"original")?;
        let path = workspace_sdk(checkout.path(), original.path(), b"abi")?;
        assert_eq!(fs::read(path.join("Cargo.lock"))?, b"abi");
        assert_eq!(fs::read(original.path().join("Cargo.lock"))?, b"original");
        assert!(workspace_sdk(checkout.path(), original.path(), b"new").is_err());
        Ok(())
    }
}
