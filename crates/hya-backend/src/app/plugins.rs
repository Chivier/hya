//! Resolve native, Bun extension, and Claude Code plugin specs for the plugin host.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use crate::plugin::config::{PluginEntry, PluginSpec};
use crate::plugin::manifest::Manifest;
use crate::plugin::messages::PluginKindWire;
use sha2::{Digest as _, Sha256};

pub(crate) fn root_plugins_dir(root: &Path) -> PathBuf {
    root.join(".hya/plugins")
}

pub(crate) fn resolve(config: BTreeMap<String, PluginEntry>) -> Vec<PluginSpec> {
    resolve_js_specs(crate::plugin::config::merge(config, Vec::new()))
}

pub(crate) struct ProjectPluginInput {
    pub(crate) path: PathBuf,
    pub(crate) digest: [u8; 32],
    pub(crate) spec: Result<Option<PluginSpec>, String>,
}

fn sorted_plugin_dirs(root: &Path) -> std::io::Result<Option<Vec<PathBuf>>> {
    let entries = match std::fs::read_dir(root_plugins_dir(root)) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut dirs: Vec<_> = entries
        .map(|e| e.map(|e| e.path()))
        .collect::<Result<_, _>>()?;
    dirs.sort_unstable();
    Ok(Some(dirs))
}

pub(crate) fn project_plugin_inputs(
    root: &Path,
    overrides_by_id: &BTreeMap<String, PluginEntry>,
) -> std::io::Result<Vec<ProjectPluginInput>> {
    let Some(dirs) = sorted_plugin_dirs(root)? else {
        return Ok(Vec::new());
    };
    let mut inputs = Vec::new();
    for dir in dirs {
        let path = dir.join("plugin.toml");
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                inputs.push(ProjectPluginInput {
                    path,
                    digest: Sha256::digest(e.to_string()).into(),
                    spec: Err(e.to_string()),
                });
                continue;
            }
        };
        let mut h = Sha256::new();
        h.update(text.as_bytes());
        let spec = Manifest::parse(&text).and_then(|manifest| {
            let id = manifest.id.clone();
            let mut overrides = BTreeMap::new();
            if let Some(e) = overrides_by_id.get(&id).filter(|e| !e.declares_process()) {
                h.update([e.enabled.map(u8::from).unwrap_or(2)]);
                h.update(serde_json::to_vec(&e.config).map_err(|e| e.to_string())?);
                overrides.insert(id.clone(), e.clone());
            }
            let specs = crate::plugin::config::merge(overrides, vec![manifest]);
            if specs.is_empty() {
                return Ok(None);
            }
            resolve_js_specs(specs)
                .into_iter()
                .next()
                .map(Some)
                .ok_or_else(|| format!("plugin {id}: adapter is unavailable"))
        });
        inputs.push(ProjectPluginInput {
            path,
            digest: h.finalize().into(),
            spec,
        });
    }
    Ok(inputs)
}

pub(crate) fn bundle_sidecar_command() -> Option<Vec<String>> {
    Some(bun_cmd(
        find_bun()?,
        adapter_dir(
            "HYA_BUN_ADAPTER_DIR",
            "bun-adapter",
            "crates/hya-plugin-bun/adapter",
        ),
    ))
}

fn bun_cmd(bun: PathBuf, dir: PathBuf) -> Vec<String> {
    vec![
        bun.to_string_lossy().into_owned(),
        "run".into(),
        dir.join("src/main.ts").to_string_lossy().into_owned(),
    ]
}

fn exe_lib_hya(exe: &Path, rel: &str) -> PathBuf {
    exe.parent()
        .unwrap_or_else(|| Path::new("."))
        .join("../lib/hya")
        .join(rel)
}

/// Resolves `../lib/hya/<rel>` starting from the canonicalized executable path first so a
/// draining daemon stays pinned to its own immutable release directory (`releases/<old>/lib/hya`)
/// rather than following `<prefix>/bin/hya` or `<prefix>/lib/hya/current` after an upgrade.
fn resolve_exe_lib_hya(exe: &Path, rel: &str, check: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    if let Ok(canon) = exe.canonicalize() {
        let pinned = exe_lib_hya(&canon, rel);
        if check(&pinned) {
            return Some(pinned);
        }
    }
    let fallback = exe_lib_hya(exe, rel);
    check(&fallback).then_some(fallback)
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

#[cfg(windows)]
const BUN_NAMES: &[&str] = &["bun.exe", "bun.cmd", "bun.bat", "bun"];
#[cfg(not(windows))]
const BUN_NAMES: &[&str] = &["bun"];

pub(crate) fn find_bun() -> Option<PathBuf> {
    explicit_bun()
        .ok()?
        .or_else(|| find_bun_on_path(&std::env::var_os("PATH")?))
}

pub(crate) fn bun_program() -> std::io::Result<PathBuf> {
    // Use native PATH lookup when spawning the child.
    Ok(explicit_bun()?.unwrap_or_else(|| PathBuf::from("bun")))
}

fn explicit_bun() -> std::io::Result<Option<PathBuf>> {
    if let Some(bun) = env_path("BUN") {
        if bun.is_relative() && bun.parent().is_some_and(|p| !p.as_os_str().is_empty()) {
            return Ok(Some(std::env::current_dir()?.join(bun)));
        }
        return Ok(Some(bun));
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(b) = resolve_exe_lib_hya(&exe, &format!("bin/{}", BUN_NAMES[0]), Path::is_file)
    {
        return Ok(Some(b));
    }
    Ok(None)
}

fn find_bun_on_path(path: &OsStr) -> Option<PathBuf> {
    std::env::split_paths(path)
        .flat_map(|d| BUN_NAMES.iter().map(move |n| d.join(n)))
        .find(|candidate| {
            if !candidate.is_file() {
                return false;
            }
            #[cfg(unix)]
            {
                use std::ffi::CString;
                use std::os::unix::ffi::OsStrExt as _;

                let Ok(path) = CString::new(candidate.as_os_str().as_bytes()) else {
                    return false;
                };
                // SAFETY: path points to a valid NUL-terminated string for the call.
                let result = unsafe {
                    libc::faccessat(libc::AT_FDCWD, path.as_ptr(), libc::X_OK, libc::AT_EACCESS)
                };
                result == 0
            }
            #[cfg(not(unix))]
            {
                true
            }
        })
}

pub(crate) fn claude_adapter_dir() -> PathBuf {
    adapter_dir(
        "HYA_CLAUDE_ADAPTER_DIR",
        "claude-adapter",
        "crates/hya-plugin-claude/adapter",
    )
}

fn adapter_dir(env_name: &str, lib_name: &str, workspace_rel: &str) -> PathBuf {
    if let Some(dir) = env_path(env_name) {
        return dir;
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(installed) =
            resolve_exe_lib_hya(&exe, lib_name, |dir| dir.join("src/main.ts").is_file())
    {
        return installed;
    }
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .unwrap_or_else(|| Path::new("."))
        .join(workspace_rel)
}

fn resolve_js_specs(specs: Vec<PluginSpec>) -> Vec<PluginSpec> {
    specs
        .into_iter()
        .filter_map(|mut spec| {
            if !spec.command.is_empty() {
                return Some(spec);
            }
            spec.command = match spec.kind {
                PluginKindWire::Bun => bundle_sidecar_command().or_else(|| {
                    eprintln!(
                        "hya: skipping optional bun plugin '{}' — Bun not found in PATH",
                        spec.id
                    );
                    None
                })?,
                PluginKindWire::Claude => {
                    let Some(dir) = spec.plugin_dir.clone() else {
                        eprintln!(
                            "hya: skipping claude plugin '{}' — no `plugin_dir` configured",
                            spec.id
                        );
                        return None;
                    };
                    let Some(bun) = find_bun() else {
                        eprintln!(
                            "hya: skipping optional claude plugin '{}' — Bun not found in PATH",
                            spec.id
                        );
                        return None;
                    };
                    let mut cmd = bun_cmd(bun, claude_adapter_dir());
                    cmd.extend([
                        "--plugin-dir".into(),
                        dir.to_string_lossy().into_owned(),
                        "--plugin-id".into(),
                        spec.id.clone(),
                    ]);
                    cmd
                }
                _ => return Some(spec),
            };
            Some(spec)
        })
        .collect()
}

pub(crate) fn project_plugins_digest(root: &Path, hasher: &mut Sha256) -> bool {
    let dirs = match sorted_plugin_dirs(root) {
        Ok(Some(d)) => d,
        Ok(None) => {
            hasher.update(b"no-plugins\0");
            return false;
        }
        Err(e) => {
            hasher.update(e.to_string());
            return true;
        }
    };
    let mut any = false;
    for dir in dirs {
        hasher.update(b"plugin-entry\0");
        hasher.update(dir.as_os_str().as_encoded_bytes());
        match std::fs::read(dir.join("plugin.toml")) {
            Ok(b) => {
                any = true;
                hasher.update(b"manifest\0");
                hasher.update(Sha256::digest(b));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => hasher.update(b"no-manifest\0"),
            Err(e) => {
                any = true;
                hasher.update(e.to_string());
            }
        }
    }
    any
}

#[cfg(all(test, unix))]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::find_bun_on_path;
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;

    #[test]
    fn find_bun_on_path_skips_non_executable_files() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let first_bun = first.path().join("bun");
        let second_bun = second.path().join("bun");
        for (bun, mode) in [(&first_bun, 0o644), (&second_bun, 0o755)] {
            fs::write(bun, "#!/bin/sh\nexit 0\n").unwrap();
            fs::set_permissions(bun, fs::Permissions::from_mode(mode)).unwrap();
        }
        let path = std::env::join_paths([first.path(), second.path()]).unwrap();
        assert_eq!(find_bun_on_path(&path).as_ref(), Some(&second_bun));

        fs::set_permissions(&second_bun, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(find_bun_on_path(&path), None);

        // Root can execute a file with any execute bit set.
        // SAFETY: geteuid has no arguments or preconditions.
        if unsafe { libc::geteuid() } != 0 {
            fs::set_permissions(&first_bun, fs::Permissions::from_mode(0o655)).unwrap();
            fs::set_permissions(&second_bun, fs::Permissions::from_mode(0o755)).unwrap();
            assert_eq!(find_bun_on_path(&path), Some(second_bun));
            let path = std::env::join_paths([first.path()]).unwrap();
            assert_eq!(find_bun_on_path(&path), None);
        }
    }

    #[test]
    fn resolve_exe_lib_hya_prefers_canonical_release_dir_over_prefix_symlink() {
        use super::resolve_exe_lib_hya;
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let prefix = dir.path().canonicalize().unwrap();
        let rel_old = prefix.join("lib/hya/releases/0.64.0-aaa");
        fs::create_dir_all(rel_old.join("bin")).unwrap();
        fs::create_dir_all(rel_old.join("lib/hya/bin")).unwrap();
        fs::create_dir_all(rel_old.join("lib/hya/bun-adapter/src")).unwrap();
        fs::create_dir_all(rel_old.join("lib/hya/claude-adapter/src")).unwrap();
        fs::write(rel_old.join("bin/hya"), "old-bin").unwrap();
        fs::write(rel_old.join("lib/hya/bin/bun"), "old-bun").unwrap();
        fs::write(rel_old.join("lib/hya/bun-adapter/src/main.ts"), "old-ba").unwrap();
        fs::write(rel_old.join("lib/hya/claude-adapter/src/main.ts"), "old-ca").unwrap();

        // Simulate a legacy flat asset sitting in <prefix>/lib/hya too.
        fs::create_dir_all(prefix.join("bin")).unwrap();
        fs::create_dir_all(prefix.join("lib/hya/bin")).unwrap();
        fs::create_dir_all(prefix.join("lib/hya/bun-adapter/src")).unwrap();
        fs::write(prefix.join("lib/hya/bin/bun"), "flat-bun").unwrap();
        fs::write(prefix.join("lib/hya/bun-adapter/src/main.ts"), "flat-ba").unwrap();

        // Point <prefix>/bin/hya symlink to the old release binary.
        symlink(rel_old.join("bin/hya"), prefix.join("bin/hya")).unwrap();

        let bun = resolve_exe_lib_hya(&prefix.join("bin/hya"), "bin/bun", std::path::Path::is_file)
            .unwrap();
        assert_eq!(
            bun.canonicalize().unwrap(),
            rel_old.join("lib/hya/bin/bun").canonicalize().unwrap()
        );
        let ba = resolve_exe_lib_hya(&prefix.join("bin/hya"), "bun-adapter", |d| {
            d.join("src/main.ts").is_file()
        })
        .unwrap();
        assert_eq!(
            ba.canonicalize().unwrap(),
            rel_old.join("lib/hya/bun-adapter").canonicalize().unwrap()
        );
        let ca = resolve_exe_lib_hya(&prefix.join("bin/hya"), "claude-adapter", |d| {
            d.join("src/main.ts").is_file()
        })
        .unwrap();
        assert_eq!(
            ca.canonicalize().unwrap(),
            rel_old
                .join("lib/hya/claude-adapter")
                .canonicalize()
                .unwrap()
        );
    }
}
