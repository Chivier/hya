//! Deterministic source SDK and conformance kit packaging for Native ABI v3.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context as _, Result, bail, ensure};
use hya_version::{ABI_VERSION, TARGET};
use toml::{Table, Value};

const PRIMARY: &str = "hya-bus";
const SDK: &str = "hya-bundle-sdk";
const V3_CRATES: &[&str] = &[
    PRIMARY,
    SDK,
    "hya-native-v3-wire",
    "hya-domain",
    "hya-proto-build",
    "hya-protojson",
];

pub(crate) fn run(args: Vec<String>) -> Result<()> {
    let [flag, out] = args.as_slice() else {
        bail!("usage: package-abi-v3-sdk --out <dir>");
    };
    ensure!(flag == "--out", "expected --out <dir>");
    package(&crate::workspace::root(), Path::new(out)).map(drop)
}

pub(crate) fn run_kit(args: Vec<String>) -> Result<()> {
    let [a, out, b, runner, c, rust] = args.as_slice() else {
        bail!("usage: package-abi-v3-kit --out <dir> --runner <path> --rust-fixture <path>");
    };
    ensure!(
        a == "--out" && b == "--runner" && c == "--rust-fixture",
        "expected --out <dir> --runner <path> --rust-fixture <path>"
    );
    let (root, scratch) = (crate::workspace::root(), tempfile::tempdir()?);
    let source = root.join("crates/hya-abi-v3-conformance/tests/fixtures/conformance.c");
    let suf = std::env::consts::DLL_SUFFIX;
    let (c_name, r_name) = (
        format!("conformance-c{suf}"),
        format!("conformance-rust{suf}"),
    );
    let c_lib = scratch.path().join(&c_name);
    let flags = [
        "-std=c11", "-Wall", "-Wextra", "-Werror", "-shared", "-fPIC", "-pthread", "-I",
    ];
    let inc = root.join("crates/hya-native-v3-wire/include");
    crate::workspace::run_cmd(
        Command::new("cc")
            .args(flags)
            .arg(&inc)
            .arg(&source)
            .arg("-o")
            .arg(&c_lib),
        "compile kit C fixture",
    )?;
    let name = format!("hya-abi-v3-kit-{ABI_VERSION}-{TARGET}.tar.gz");
    let path = crate::workspace::write_tgz(Path::new(out), &name, |tar| {
        for (src, entry, mode) in [
            (inc.join("hya_bundle.h"), "hya_bundle.h", 0o644),
            (source, "conformance.c", 0o644),
            (c_lib, c_name.as_str(), 0o644),
            (PathBuf::from(rust), r_name.as_str(), 0o644),
            (PathBuf::from(runner), "hya-abi-v3-conformance", 0o755),
        ] {
            crate::workspace::tar_file(tar, &src, entry, mode)?;
        }
        crate::workspace::tar_tree(tar, &root, Path::new("proto/hya/native/v3"))
    })?;
    println!("{}", path.display());
    Ok(())
}

pub(crate) fn package(root: &Path, out: &Path) -> Result<PathBuf> {
    let staging = tempfile::tempdir()?;
    let (sdk, mut deps, mut sdk_ver) = (staging.path(), BTreeSet::new(), String::new());
    let mut fields = BTreeSet::new();
    for &name in V3_CRATES {
        let (src, dst) = (
            root.join("crates").join(name),
            sdk.join("crates").join(name),
        );
        let mut t: Table = toml::from_str(&fs::read_to_string(src.join("Cargo.toml"))?)?;
        // Repository-only integration tests and their dependencies are not
        // shipped. Leaving their explicit targets breaks standalone checks.
        t.remove("test");
        t.remove("dev-dependencies");
        if matches!(name, PRIMARY | SDK) {
            let version = t["package"]["version"]
                .as_str()
                .context("missing SDK version")?;
            ensure!(
                sdk_ver.is_empty() || sdk_ver == version,
                "hya-bus and hya-bundle-sdk versions must match"
            );
            sdk_ver = version.to_owned();
        }
        // Sibling crates use relative paths. Only inherited entries need
        // declarations in the smaller SDK workspace.
        for sec in ["package", "dependencies", "build-dependencies"] {
            let Some(section) = t.get(sec).and_then(Value::as_table) else {
                continue;
            };
            let inherited = if sec == "package" {
                &mut fields
            } else {
                &mut deps
            };
            for (key, spec) in section {
                if spec.get("workspace").and_then(Value::as_bool) == Some(true) {
                    inherited.insert(key.clone());
                }
            }
        }
        crate::workspace::write_file(&dst.join("Cargo.toml"), toml::to_string(&t)?)?;
        for d in ["src", "examples", "include"] {
            if src.join(d).is_dir() {
                crate::workspace::copy_tree(&src.join(d), &dst.join(d), false)?;
            }
        }
        if src.join("build.rs").is_file() {
            crate::workspace::copy_file(&src.join("build.rs"), &dst.join("build.rs"))?;
        }
    }
    let mut m: Table = toml::from_str(&fs::read_to_string(root.join("Cargo.toml"))?)?;
    m.retain(|k, _| k == "workspace");
    let ws = m
        .get_mut("workspace")
        .and_then(Value::as_table_mut)
        .context("missing workspace")?;
    let members = V3_CRATES
        .iter()
        .map(|n| Value::String(format!("crates/{n}")))
        .collect();
    ws.insert("members".into(), Value::Array(members));
    ws.remove("exclude");
    ws.insert(
        "default-members".into(),
        Value::Array(
            [PRIMARY, SDK]
                .map(|name| Value::String(format!("crates/{name}")))
                .into(),
        ),
    );
    for (key, keep) in [("package", fields), ("dependencies", deps)] {
        ws.get_mut(key)
            .and_then(Value::as_table_mut)
            .with_context(|| format!("missing workspace.{key}"))?
            .retain(|name, _| keep.contains(name));
    }
    crate::workspace::write_file(&sdk.join("Cargo.toml"), toml::to_string(&m)?)?;
    for f in ["rust-toolchain.toml", "Cargo.lock"] {
        crate::workspace::copy_file(&root.join(f), &sdk.join(f))?;
    }
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let tree_args = [
        "tree",
        "--color",
        "never",
        "--offline",
        "--target",
        TARGET,
        "-p",
        PRIMARY,
    ];
    crate::workspace::run_cmd(
        Command::new(cargo)
            .env("CARGO_TERM_COLOR", "never")
            .args(tree_args)
            .current_dir(sdk),
        "resolve ABI SDK lockfile",
    )?;
    fs::rename(sdk.join("Cargo.lock"), sdk.join("Cargo.lock.abi"))?;
    let info = serde_json::json!({
        "abi_major": 3,
        "sdk_layout": 4,
        "sdk_features": [
            "binary_driver",
            "json_driver",
            "bus_attachments",
            "unified_mounts",
            "invoke_next",
            "bus_streams",
            "scoped_bus",
        ],
        "sdk_version": sdk_ver,
        "target": TARGET,
    });
    let mut json = serde_json::to_vec_pretty(&info)?;
    json.push(b'\n');
    crate::workspace::write_file(&sdk.join("abi-manifest.json"), &json)?;
    let name = format!("hya-abi-v3-sdk-{sdk_ver}-{TARGET}.tar.gz");
    crate::workspace::write_tgz(out, &name, |tar| {
        crate::workspace::tar_tree(tar, sdk, Path::new(""))
    })
}

#[cfg(test)]
use crate::workspace::sorted_entries;
#[cfg(test)]
use std::fs::File;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v3_sdk_contains_only_the_declared_layout() -> Result<()> {
        let scratch = tempfile::tempdir()?;
        let archive = package(&crate::workspace::root(), scratch.path())?;
        let sdk = tempfile::tempdir()?;
        tar::Archive::new(flate2::read::GzDecoder::new(File::open(archive)?)).unpack(sdk.path())?;
        let info: serde_json::Value =
            serde_json::from_slice(&fs::read(sdk.path().join("abi-manifest.json"))?)?;
        assert_eq!(info["abi_major"], 3);
        assert_eq!(info["sdk_layout"], 4);
        assert_eq!(
            info["sdk_features"],
            serde_json::json!([
                "binary_driver",
                "json_driver",
                "bus_attachments",
                "unified_mounts",
                "invoke_next",
                "bus_streams",
                "scoped_bus",
            ])
        );
        assert_eq!(info["target"], TARGET);
        assert_eq!(
            sorted_entries(&sdk.path().join("crates"))?.len(),
            V3_CRATES.len()
        );
        let workspace: Table = toml::from_str(&fs::read_to_string(sdk.path().join("Cargo.toml"))?)?;
        let deps = &workspace["workspace"]["dependencies"];
        assert!(deps.get("hya-domain").is_none());
        assert!(deps.get("hya-native-v3-wire").is_none());
        assert!(workspace["workspace"]["package"].get("version").is_none());
        for &name in V3_CRATES {
            let path = sdk.path().join("crates").join(name).join("Cargo.toml");
            let package: Table = toml::from_str(&fs::read_to_string(path)?)?;
            assert!(
                package.get("test").is_none(),
                "{name} exports missing test sources"
            );
            assert!(package.get("dev-dependencies").is_none());
        }
        let lock: Table = toml::from_str(&fs::read_to_string(sdk.path().join("Cargo.lock.abi"))?)?;
        let packages = lock["package"]
            .as_array()
            .context("missing SDK lock packages")?;
        for &name in V3_CRATES {
            let entries = packages
                .iter()
                .filter(|p| p["name"].as_str() == Some(name))
                .count();
            assert_eq!(entries, 1, "expected exactly one locked {name}");
        }
        Ok(())
    }

    /// The bundle workflow must run on a pull request that changes the SDK.
    #[test]
    fn bundle_workflow_runs_for_every_sdk_crate() -> Result<()> {
        let workflow = fs::read_to_string(
            crate::workspace::root().join(".github/workflows/release-bundle.yml"),
        )?;
        for name in V3_CRATES.iter().chain(&["xtask"]) {
            let path = format!("- 'crates/{name}/**'");
            assert!(workflow.contains(&path), "release-bundle.yml lacks {path}");
        }
        Ok(())
    }
}
