//! Validate the source SDK before Cargo sees it, then verify the graph it resolved.
//! Layout versions describe a directory structure, independent of ABI revisions.
use std::fs;
use std::path::Path;

use anyhow::{Context as _, Result, bail, ensure};
use toml::Value;

use super::{V3, inside};

const BUS: &str = "hya-bus";
const SDK: &str = "hya-bundle-sdk";
const WIRE: &str = "hya-native-v3-wire";
const DOMAIN: &str = "hya-domain";
// Contiguous slices of the dependency chain, in archive validation order.
const WITH_BUS: &[&str] = &[BUS, SDK, WIRE, DOMAIN];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SdkLayout {
    Legacy,
    WithDomain,
    WithBus,
}

fn read_toml(root: &Path, path: &str) -> Result<Value> {
    Ok(toml::from_str(&fs::read_to_string(inside(root, path)?)?)?)
}

impl SdkLayout {
    fn crates(self) -> &'static [&'static str] {
        match self {
            Self::Legacy => &WITH_BUS[1..3],
            Self::WithDomain => &WITH_BUS[1..],
            Self::WithBus => WITH_BUS,
        }
    }

    pub(super) fn patch_crates(self) -> impl Iterator<Item = &'static str> {
        self.crates().iter().copied().filter(|&name| name != DOMAIN)
    }

    pub(super) fn read(root: &Path, target: &str) -> Result<Self> {
        let root = root.canonicalize()?;
        let info: serde_json::Value =
            serde_json::from_slice(&fs::read(inside(&root, "abi-manifest.json")?)?)?;
        ensure!(
            info["target"] == target && info["abi_major"] == V3,
            "SDK manifest mismatch"
        );
        let layout = match info.get("sdk_layout") {
            None => Self::Legacy,
            Some(v) if v == 1 => Self::Legacy,
            Some(v) if v == 2 => Self::WithDomain,
            Some(v) if v == 3 => Self::WithBus,
            Some(v) => bail!("unsupported SDK layout {v}"),
        };
        let workspace = read_toml(&root, "Cargo.toml")?;
        let members = workspace
            .get("workspace")
            .and_then(|ws| ws.get("members"))
            .and_then(Value::as_array)
            .context("missing SDK workspace members")?;
        let packages = read_toml(&root, "Cargo.lock.abi")?;
        let locked = packages
            .get("package")
            .and_then(Value::as_array)
            .context("missing SDK lock packages")?;
        // In dependency order, each crate refers to the next by relative path.
        let names = layout.crates();
        for &name in WITH_BUS.iter().filter(|name| !names.contains(name)) {
            ensure!(
                !locked
                    .iter()
                    .any(|p| p.get("name").and_then(Value::as_str) == Some(name)),
                "undeclared SDK lock entry {name}"
            );
        }
        let dirs = fs::read_dir(inside(&root, "crates")?)?;
        for entry in dirs {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                ensure!(
                    names.iter().any(|&name| entry.file_name() == name),
                    "unexpected SDK crate directory {}",
                    entry.path().display()
                );
            }
        }
        ensure!(
            members.len() == names.len(),
            "SDK workspace layout mismatch"
        );
        for (index, &name) in names.iter().enumerate() {
            let dir = format!("crates/{name}");
            ensure!(
                members.iter().any(|value| value.as_str() == Some(&dir)),
                "missing SDK member {name}"
            );
            let manifest = read_toml(&root, &format!("{dir}/Cargo.toml"))?;
            let package = manifest.get("package").context("missing SDK package")?;
            ensure!(
                package.get("name").and_then(Value::as_str) == Some(name),
                "invalid SDK crate {name}"
            );
            let version = package
                .get("version")
                .and_then(Value::as_str)
                .context("missing SDK version")?;
            if matches!(name, BUS | SDK) {
                ensure!(info["sdk_version"] == version, "SDK version mismatch");
            }
            let mut matching = locked
                .iter()
                .filter(|p| p.get("name").and_then(Value::as_str) == Some(name));
            let entry = matching
                .next()
                .with_context(|| format!("missing SDK lock entry {name}"))?;
            ensure!(
                matching.next().is_none()
                    && entry.get("source").is_none()
                    && entry.get("version").and_then(Value::as_str) == Some(version),
                "SDK lock mismatch for {name}"
            );
            if let Some(&next) = names.get(index + 1) {
                let path = manifest
                    .get("dependencies")
                    .and_then(|d| d.get(next))
                    .and_then(|d| d.get("path"))
                    .and_then(Value::as_str);
                ensure!(
                    path == Some(format!("../{next}").as_str()),
                    "SDK {name} must reference its sibling {next}"
                );
                ensure!(
                    entry
                        .get("dependencies")
                        .and_then(Value::as_array)
                        .is_some_and(|deps| deps.iter().any(|d| d.as_str() == Some(next))),
                    "missing SDK lock edge {name} -> {next}"
                );
            } else if layout == Self::Legacy {
                ensure!(
                    manifest
                        .get("dependencies")
                        .and_then(|d| d.get(DOMAIN))
                        .is_none()
                        && !root.join("crates").join(DOMAIN).exists(),
                    "undeclared domain crate in legacy SDK"
                );
            }
        }
        Ok(layout)
    }

    // A matching first line cannot rule out a second copy from another source.
    pub(super) fn check_tree(self, root: &Path, tree: &str) -> Result<()> {
        for &name in WITH_BUS {
            let prefix = format!("{name} v");
            let path = format!(" ({})|", root.join("crates").join(name).display());
            let mut found = false;
            for line in tree.lines().filter(|line| line.starts_with(&prefix)) {
                ensure!(
                    self.crates().contains(&name) && line.contains(&path),
                    "unexpected source for SDK crate {name}"
                );
                found = true;
            }
            ensure!(
                // Legacy source packages may still import hya-bundle-sdk directly.
                found || name == BUS || !self.crates().contains(&name),
                "must use SDK crate {name}"
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn fixture(layout: SdkLayout) -> Result<tempfile::TempDir> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let mut info = json!({"target": "native", "abi_major": 3, "sdk_version": "0.1.0"});
        match layout {
            SdkLayout::Legacy => (),
            SdkLayout::WithDomain => info["sdk_layout"] = json!(2),
            SdkLayout::WithBus => info["sdk_layout"] = json!(3),
        }
        fs::write(root.join("abi-manifest.json"), info.to_string())?;
        let names = layout.crates();
        let members: Vec<_> = names.iter().map(|n| format!("crates/{n}")).collect();
        fs::write(
            root.join("Cargo.toml"),
            format!("[workspace]\nmembers={members:?}\n"),
        )?;
        let mut lock = String::from("version=4\n");
        for (i, name) in names.iter().enumerate() {
            let path = root.join(&members[i]);
            fs::create_dir_all(&path)?;
            let package = format!("name='{name}'\nversion='0.1.0'\n");
            let mut manifest = format!("[package]\n{package}");
            lock.push_str(&format!("[[package]]\n{package}"));
            if let Some(next) = names.get(i + 1) {
                manifest.push_str(&format!("[dependencies.{next}]\npath='../{next}'\n"));
                lock.push_str(&format!("dependencies=['{next}']\n"));
            }
            fs::write(path.join("Cargo.toml"), manifest)?;
        }
        fs::write(root.join("Cargo.lock.abi"), lock)?;
        Ok(tmp)
    }

    #[test]
    fn sdk_layout_accepts_all_three_and_checks_every_resolved_source() -> Result<()> {
        for layout in [SdkLayout::Legacy, SdkLayout::WithDomain, SdkLayout::WithBus] {
            let sdk = fixture(layout)?;
            let root = sdk.path();
            assert_eq!(SdkLayout::read(root, "native")?, layout);
            assert!(SdkLayout::read(root, "wrong-target").is_err());
            let mut tree = String::new();
            for name in layout.crates() {
                assert!(layout.check_tree(root, &tree).is_err(), "missing {name}");
                tree.push_str(&format!(
                    "{name} v0.1.0 ({}/crates/{name})|default\n",
                    root.display()
                ));
            }
            layout.check_tree(root, &tree)?;
            layout.check_tree(root, &tree.repeat(2))?;
            for name in WITH_BUS {
                let other = format!("{tree}{name} v0.1.1 (/elsewhere/crates/{name})|default\n");
                assert!(layout.check_tree(root, &other).is_err());
            }
        }
        Ok(())
    }

    #[test]
    fn sdk_layout_3_allows_legacy_clients_but_checks_every_bus_source() -> Result<()> {
        let layout = SdkLayout::WithBus;
        let sdk = fixture(layout)?;
        let root = sdk.path();
        assert_eq!(layout.patch_crates().collect::<Vec<_>>(), [BUS, SDK, WIRE]);
        for old in [SdkLayout::Legacy, SdkLayout::WithDomain] {
            assert_eq!(old.patch_crates().collect::<Vec<_>>(), [SDK, WIRE]);
        }
        let mut tree = String::new();
        for name in SdkLayout::WithDomain.crates() {
            tree.push_str(&format!(
                "{name} v0.1.0 ({}/crates/{name})|default\n",
                root.display()
            ));
        }
        layout.check_tree(root, &tree)?;
        tree.push_str(&format!(
            "hya-bus v0.1.0 ({}/crates/hya-bus)|default\n",
            root.display()
        ));
        layout.check_tree(root, &tree)?;
        assert!(SdkLayout::WithDomain.check_tree(root, &tree).is_err());
        tree.push_str("hya-bus v0.1.0 (/foreign/hya-bus)|default\n");
        assert!(layout.check_tree(root, &tree).is_err());
        for (file, before, after) in [
            (
                "crates/hya-bus/Cargo.toml",
                "../hya-bundle-sdk",
                "../../elsewhere",
            ),
            (
                "crates/hya-bus/Cargo.toml",
                "version='0.1.0'",
                "version='0.2.0'",
            ),
            (
                "Cargo.lock.abi",
                "dependencies=['hya-bundle-sdk']",
                "dependencies=[]",
            ),
            ("Cargo.toml", "crates/hya-bus", "crates/other"),
        ] {
            let path = root.join(file);
            let original = fs::read_to_string(&path)?;
            assert!(original.contains(before));
            fs::write(&path, original.replace(before, after))?;
            assert!(SdkLayout::read(root, "native").is_err(), "{file}: {before}");
            fs::write(&path, original)?;
        }
        Ok(())
    }

    #[test]
    fn sdk_layout_rejects_unknown_and_inconsistent_archives() -> Result<()> {
        let tmp = fixture(SdkLayout::Legacy)?;
        let manifest = tmp.path().join("abi-manifest.json");
        let mut info: serde_json::Value = serde_json::from_slice(&fs::read(&manifest)?)?;
        for value in [
            json!(1),
            json!(2),
            json!(3),
            json!(4),
            json!(null),
            json!("1"),
        ] {
            info["sdk_layout"] = value.clone();
            fs::write(&manifest, info.to_string())?;
            assert_eq!(SdkLayout::read(tmp.path(), "native").is_ok(), value == 1);
        }
        info["sdk_layout"] = json!(1);
        info["abi_major"] = json!(2);
        fs::write(&manifest, info.to_string())?;
        assert!(SdkLayout::read(tmp.path(), "native").is_err());
        let undeclared = fixture(SdkLayout::WithDomain)?;
        info["abi_major"] = json!(3);
        info.as_object_mut()
            .context("manifest must be an object")?
            .remove("sdk_layout");
        fs::write(
            undeclared.path().join("abi-manifest.json"),
            info.to_string(),
        )?;
        assert!(SdkLayout::read(undeclared.path(), "native").is_err());
        for (file, before, after) in [
            ("Cargo.toml", "crates/hya-domain", "crates/other"),
            ("Cargo.lock.abi", "name='hya-domain'", "name='other'"),
            (
                "Cargo.lock.abi",
                "dependencies=['hya-domain']",
                "dependencies=[]",
            ),
            (
                "crates/hya-native-v3-wire/Cargo.toml",
                "../hya-domain",
                "../../other",
            ),
        ] {
            let sdk = fixture(SdkLayout::WithDomain)?;
            let path = sdk.path().join(file);
            let original = fs::read_to_string(&path)?;
            assert!(original.contains(before));
            fs::write(&path, original.replace(before, after))?;
            assert!(
                SdkLayout::read(sdk.path(), "native").is_err(),
                "{file}: {before}"
            );
        }
        let sdk = fixture(SdkLayout::WithDomain)?;
        fs::remove_dir_all(sdk.path().join("crates/hya-domain"))?;
        assert!(SdkLayout::read(sdk.path(), "native").is_err());
        Ok(())
    }
}
