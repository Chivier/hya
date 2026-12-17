//! Cargo 1.100-aware `target/` garbage collector (`cargo run -p xtask -- prune-target`).
//!
//! Cargo 1.100+ stores compiled unit artifacts under `target/<profile>/build/<pkg>/<hash>/`
//! (with `fingerprint/`, `out/`, and optional `run/`) instead of legacy `deps/` + `.fingerprint/`.
//! This task prunes:
//! - Orphaned packages and removed workspace targets in `build/`
//! - Older hash directories per compilation unit in `build/<pkg>/`
//! - Orphaned, stale, and (by default) test/example/fixture incremental caches in `incremental/`
//! - Legacy pre-Cargo-1.100 `deps/` and `.fingerprint/` directories
//! - Unambiguously stale or orphaned top-level and `examples/` artifacts

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result, bail, ensure};
use serde::Deserialize;

const USAGE: &str = "\
Usage: cargo run -p xtask -- prune-target [OPTIONS]

Prune stale Cargo 1.100 build artifacts, orphaned crates, superseded roots,
and incremental caches.

Options:
  --dry-run                   Print what would be freed without deleting anything
  --target-dir <PATH>         Override target directory (default: workspace target/)
  --keep-hashes <N>           Newest hash dirs to keep per build unit / incremental crate (default: 1)
  --all-profiles              Also prune release, target/<triple>/<profile>, flycheck*, etc.
  --drop-check-units          Drop check-only (`cargo check` / `clippy`) units and check incremental caches
  --drop-test-bins            Drop test/bench harness roots while keeping prod libs/bins cache-hot
  --drop-non-dev              Delete non-dev profiles (release, target/<triple>, dev-full, flycheck*)
  --compact                   Preset: --drop-check-units --drop-test-bins --drop-non-dev and trim
                              incremental/ to primary edited crates (unless overridden)
  --keep-all-incremental      Keep newest N incremental dirs for all active workspace targets
  --prune-test-incremental    Prune test/example/fixture/build-script incremental caches (default)
  --keep-incremental <CSV>    Keep newest N incremental dirs only for listed targets (comma-separated)
  --include-legacy-deps       Always prune legacy deps/ and .fingerprint/ directories
  --no-legacy-deps            Never prune deps/ or .fingerprint/ directories
  -h, --help                  Show this help message";

const DEFAULT_PROFILES: &[&str] = &["debug", "dev-full"];
const SKIP_TARGET_SUBDIRS: &[&str] = &["tmp", "xtask", "doc", "package", "criterion", "nextest"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Options {
    pub dry_run: bool,
    pub target_dir: Option<PathBuf>,
    pub keep_hashes: usize,
    pub all_profiles: bool,
    pub drop_check_units: bool,
    pub drop_test_bins: bool,
    pub drop_non_dev: bool,
    pub compact: bool,
    pub incremental_policy: IncrementalPolicy,
    pub legacy_deps: LegacyDepsPolicy,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            dry_run: false,
            target_dir: None,
            keep_hashes: 1,
            all_profiles: false,
            drop_check_units: false,
            drop_test_bins: false,
            drop_non_dev: false,
            compact: false,
            incremental_policy: IncrementalPolicy::PrimaryOnly,
            legacy_deps: LegacyDepsPolicy::Auto,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum IncrementalPolicy {
    /// Keep newest N incremental sessions for primary workspace lib/bin crates;
    /// prune tests, examples, fixtures, build scripts, and orphans.
    PrimaryOnly,
    /// Keep newest N incremental sessions only for primary edited binary packages
    /// (their `default-run`/bin targets and own libs, e.g. `hya_backend`, `hya`, `xtask`).
    CompactPrimary,
    /// Keep newest N incremental sessions for every active workspace target.
    AllActive,
    /// Keep newest N incremental sessions only for explicitly named crate targets.
    Allowlist(BTreeSet<String>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LegacyDepsPolicy {
    /// Prune entries in `deps/` and `.fingerprint/` older than `build/` when `build/`
    /// uses the Cargo 1.100 unit-store layout.
    Auto,
    /// Always prune `deps/` and `.fingerprint/`.
    Include,
    /// Never prune `deps/` or `.fingerprint/`.
    Skip,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct CategoryStats {
    pub items: usize,
    pub bytes: u64,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct PruneReport {
    pub dry_run: bool,
    pub target_dir: PathBuf,
    pub profiles_scanned: Vec<String>,
    pub before_bytes: u64,
    pub after_bytes: u64,
    pub orphaned_crates: CategoryStats,
    pub stale_hashes: CategoryStats,
    pub incremental: CategoryStats,
    pub legacy: CategoryStats,
    pub top_level: CategoryStats,
    pub non_dev_profiles: CategoryStats,
}

impl PruneReport {
    pub fn total_freed_bytes(&self) -> u64 {
        self.orphaned_crates.bytes
            + self.stale_hashes.bytes
            + self.incremental.bytes
            + self.legacy.bytes
            + self.top_level.bytes
            + self.non_dev_profiles.bytes
    }

    pub fn total_freed_items(&self) -> usize {
        self.orphaned_crates.items
            + self.stale_hashes.items
            + self.incremental.items
            + self.legacy.items
            + self.top_level.items
            + self.non_dev_profiles.items
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct WorkspacePkg {
    pub is_fixture: bool,
    pub default_run: Option<String>,
    pub bins: BTreeSet<String>,
    pub raw_bins: BTreeSet<String>,
    pub libs: BTreeSet<String>,
    pub rlibs: BTreeSet<String>,
    pub examples: BTreeSet<String>,
    pub raw_examples: BTreeSet<String>,
    pub tests: BTreeSet<String>,
    pub benches: BTreeSet<String>,
    pub build_scripts: BTreeSet<String>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct WorkspaceMetadata {
    pub target_directory: PathBuf,
    /// Active lockfile + workspace package name -> number of active versions.
    pub package_versions: BTreeMap<String, usize>,
    /// Active workspace member packages keyed by exact Cargo package name.
    pub workspace_packages: BTreeMap<String, WorkspacePkg>,
}

impl WorkspaceMetadata {
    fn load(workspace_root: &Path) -> Result<Self> {
        let mut cmd = Command::new("cargo");
        cmd.args([
            "metadata",
            "--format-version",
            "1",
            "--all-features",
            "--manifest-path",
        ])
        .arg(workspace_root.join("Cargo.toml"));
        let stdout = crate::workspace::run_cmd(&mut cmd, "cargo metadata")?;
        Self::from_metadata_json(&stdout)
    }

    fn from_metadata_json(bytes: &[u8]) -> Result<Self> {
        #[derive(Deserialize)]
        struct RawMetadata {
            packages: Vec<RawPackage>,
            workspace_members: Vec<String>,
            target_directory: PathBuf,
        }
        #[derive(Deserialize)]
        struct RawPackage {
            id: String,
            name: String,
            manifest_path: String,
            #[serde(default)]
            default_run: Option<String>,
            targets: Vec<RawTarget>,
        }
        #[derive(Deserialize)]
        struct RawTarget {
            name: String,
            kind: Vec<String>,
        }

        let raw: RawMetadata =
            serde_json::from_slice(bytes).context("parse `cargo metadata` JSON")?;
        let ws_ids: BTreeSet<&str> = raw.workspace_members.iter().map(String::as_str).collect();
        let mut package_versions = BTreeMap::<String, usize>::new();
        let mut workspace_packages = BTreeMap::<String, WorkspacePkg>::new();

        for pkg in raw.packages {
            *package_versions.entry(pkg.name.clone()).or_insert(0) += 1;
            if ws_ids.contains(pkg.id.as_str()) {
                let mut info = WorkspacePkg {
                    is_fixture: pkg
                        .manifest_path
                        .replace('\\', "/")
                        .contains("/tests/fixtures/"),
                    default_run: pkg.default_run,
                    ..WorkspacePkg::default()
                };
                for target in pkg.targets {
                    let norm = normalize_crate(&target.name);
                    for kind in &target.kind {
                        match kind.as_str() {
                            "bin" => {
                                info.bins.insert(norm.clone());
                                info.raw_bins.insert(target.name.clone());
                            }
                            "lib" | "rlib" => {
                                info.libs.insert(norm.clone());
                                info.rlibs.insert(norm.clone());
                            }
                            "cdylib" | "dylib" | "staticlib" | "proc-macro" => {
                                info.libs.insert(norm.clone());
                            }
                            "example" => {
                                info.examples.insert(norm.clone());
                                info.raw_examples.insert(target.name.clone());
                            }
                            "test" => {
                                info.tests.insert(norm.clone());
                            }
                            "bench" => {
                                info.benches.insert(norm.clone());
                            }
                            "custom-build" => {
                                info.build_scripts.insert(norm.clone());
                            }
                            _ => {}
                        }
                    }
                }
                workspace_packages.insert(pkg.name, info);
            }
        }

        Ok(Self {
            target_directory: raw.target_directory,
            package_versions,
            workspace_packages,
        })
    }

    fn version_count(&self, pkg_name: &str) -> Option<usize> {
        self.package_versions.get(pkg_name).copied()
    }

    fn is_active_workspace_unit(&self, pkg_name: &str, unit_name: &str) -> bool {
        let Some(pkg) = self.workspace_packages.get(pkg_name) else {
            return true;
        };
        if let Some(name) = unit_name.strip_prefix("test-integration-test-") {
            return pkg.tests.contains(&normalize_crate(name));
        }
        if let Some(name) = unit_name
            .strip_prefix("test-bin-")
            .or_else(|| unit_name.strip_prefix("bin-"))
        {
            return pkg.bins.contains(&normalize_crate(name));
        }
        if let Some(name) = unit_name
            .strip_prefix("test-lib-")
            .or_else(|| unit_name.strip_prefix("lib-"))
        {
            return pkg.libs.contains(&normalize_crate(name));
        }
        if let Some(name) = unit_name
            .strip_prefix("test-example-")
            .or_else(|| unit_name.strip_prefix("example-"))
        {
            return pkg.examples.contains(&normalize_crate(name));
        }
        if let Some(name) = unit_name
            .strip_prefix("test-bench-")
            .or_else(|| unit_name.strip_prefix("bench-"))
        {
            return pkg.benches.contains(&normalize_crate(name));
        }
        if let Some(name) = unit_name
            .strip_prefix("run-build-script-")
            .or_else(|| unit_name.strip_prefix("build-script-"))
        {
            return pkg.build_scripts.contains(&normalize_crate(name));
        }
        true
    }

    fn all_workspace_target_crates(&self) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        for pkg in self.workspace_packages.values() {
            out.extend(pkg.bins.iter().cloned());
            out.extend(pkg.libs.iter().cloned());
            out.extend(pkg.examples.iter().cloned());
            out.extend(pkg.tests.iter().cloned());
            out.extend(pkg.benches.iter().cloned());
            out.extend(pkg.build_scripts.iter().cloned());
        }
        out
    }

    fn primary_incremental_crates(&self) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        for pkg in self.workspace_packages.values() {
            if pkg.is_fixture {
                continue;
            }
            out.extend(pkg.bins.iter().cloned());
            out.extend(pkg.libs.iter().cloned());
        }
        out
    }

    fn compact_incremental_crates(&self) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        for pkg in self.workspace_packages.values() {
            if pkg.is_fixture || pkg.bins.is_empty() {
                continue;
            }
            if let Some(default_run) = &pkg.default_run {
                out.insert(normalize_crate(default_run));
            } else {
                out.extend(pkg.bins.iter().cloned());
            }
            out.extend(pkg.libs.iter().cloned());
        }
        if out.is_empty() {
            return self.primary_incremental_crates();
        }
        out
    }

    fn is_compact_primary_bin(&self, pkg_name: &str, bin_name: &str) -> bool {
        let Some(pkg) = self.workspace_packages.get(pkg_name) else {
            return false;
        };
        if pkg.is_fixture {
            return false;
        }
        match &pkg.default_run {
            Some(default_run) => normalize_crate(bin_name) == normalize_crate(default_run),
            None => pkg.bins.contains(&normalize_crate(bin_name)),
        }
    }

    fn is_compact_primary_pkg(&self, pkg_name: &str) -> bool {
        self.workspace_packages
            .get(pkg_name)
            .is_some_and(|pkg| !pkg.is_fixture && !pkg.bins.is_empty())
    }

    /// True when `crate_key` is a workspace `lib`/`rlib` target that does not also share its
    /// crate name with any workspace `bin`, `example`, `bench`, or `custom-build` target.
    fn is_rlib_only_crate(&self, crate_key: &str) -> bool {
        let mut is_rlib = false;
        for pkg in self.workspace_packages.values() {
            if pkg.bins.contains(crate_key)
                || pkg.examples.contains(crate_key)
                || pkg.benches.contains(crate_key)
                || pkg.build_scripts.contains(crate_key)
            {
                return false;
            }
            if pkg.rlibs.contains(crate_key) {
                is_rlib = true;
            }
        }
        is_rlib
    }

    fn active_top_level_bins(&self) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        for pkg in self.workspace_packages.values() {
            out.extend(pkg.raw_bins.iter().cloned());
            out.extend(pkg.bins.iter().cloned());
        }
        out
    }

    fn active_top_level_libs(&self) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        for pkg in self.workspace_packages.values() {
            out.extend(pkg.libs.iter().cloned());
        }
        out
    }

    fn active_examples(&self) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        for pkg in self.workspace_packages.values() {
            out.extend(pkg.raw_examples.iter().cloned());
            out.extend(pkg.examples.iter().cloned());
        }
        out
    }
}

pub(crate) fn run(args: Vec<String>) -> Result<()> {
    let Some(opts) = parse_args(&args)? else {
        println!("{USAGE}");
        return Ok(());
    };
    let meta = WorkspaceMetadata::load(&crate::workspace::root())?;
    let report = prune_target(&meta, &opts)?;
    print_report(&report);
    Ok(())
}

/// Parse CLI arguments. Returns `Ok(None)` when `--help` / `-h` was requested.
pub(crate) fn parse_args(args: &[String]) -> Result<Option<Options>> {
    let mut opts = Options::default();
    let mut saw_inc_flag = false;
    let mut saw_legacy_flag = false;
    let mut i = 0;

    while i < args.len() {
        let arg = args[i].as_str();
        match arg {
            "-h" | "--help" => return Ok(None),
            "--dry-run" | "-n" => opts.dry_run = true,
            "--all-profiles" => opts.all_profiles = true,
            "--drop-check-units" => opts.drop_check_units = true,
            "--drop-test-bins" => opts.drop_test_bins = true,
            "--drop-non-dev" => opts.drop_non_dev = true,
            "--compact" => {
                opts.compact = true;
                opts.drop_check_units = true;
                opts.drop_test_bins = true;
                opts.drop_non_dev = true;
            }
            "--target-dir" => {
                i += 1;
                let val = args
                    .get(i)
                    .context("--target-dir requires a path argument")?;
                ensure!(!val.is_empty(), "--target-dir must not be empty");
                opts.target_dir = Some(PathBuf::from(val));
            }
            _ if arg.starts_with("--target-dir=") => {
                let val = &arg["--target-dir=".len()..];
                ensure!(!val.is_empty(), "--target-dir must not be empty");
                opts.target_dir = Some(PathBuf::from(val));
            }
            "--keep-hashes" => {
                i += 1;
                let val = args
                    .get(i)
                    .context("--keep-hashes requires a positive integer")?;
                opts.keep_hashes = parse_keep_hashes(val)?;
            }
            _ if arg.starts_with("--keep-hashes=") => {
                opts.keep_hashes = parse_keep_hashes(&arg["--keep-hashes=".len()..])?;
            }
            "--keep-all-incremental" => {
                ensure!(
                    !saw_inc_flag,
                    "cannot combine --keep-all-incremental with other incremental flags"
                );
                saw_inc_flag = true;
                opts.incremental_policy = IncrementalPolicy::AllActive;
            }
            "--prune-test-incremental" => {
                ensure!(
                    !saw_inc_flag,
                    "cannot combine --prune-test-incremental with other incremental flags"
                );
                saw_inc_flag = true;
                opts.incremental_policy = IncrementalPolicy::PrimaryOnly;
            }
            "--keep-incremental" => {
                ensure!(
                    !saw_inc_flag,
                    "cannot combine --keep-incremental with other incremental flags"
                );
                saw_inc_flag = true;
                i += 1;
                let val = args
                    .get(i)
                    .context("--keep-incremental requires a comma-separated list")?;
                opts.incremental_policy = IncrementalPolicy::Allowlist(parse_csv_crates(val));
            }
            _ if arg.starts_with("--keep-incremental=") => {
                ensure!(
                    !saw_inc_flag,
                    "cannot combine --keep-incremental with other incremental flags"
                );
                saw_inc_flag = true;
                let val = &arg["--keep-incremental=".len()..];
                opts.incremental_policy = IncrementalPolicy::Allowlist(parse_csv_crates(val));
            }
            "--include-legacy-deps" => {
                ensure!(
                    !saw_legacy_flag,
                    "cannot combine --include-legacy-deps and --no-legacy-deps"
                );
                saw_legacy_flag = true;
                opts.legacy_deps = LegacyDepsPolicy::Include;
            }
            "--no-legacy-deps" => {
                ensure!(
                    !saw_legacy_flag,
                    "cannot combine --include-legacy-deps and --no-legacy-deps"
                );
                saw_legacy_flag = true;
                opts.legacy_deps = LegacyDepsPolicy::Skip;
            }
            other => bail!("unknown argument `{other}`\n\n{USAGE}"),
        }
        i += 1;
    }

    if opts.compact && !saw_inc_flag {
        opts.incremental_policy = IncrementalPolicy::CompactPrimary;
    }

    Ok(Some(opts))
}

fn parse_keep_hashes(raw: &str) -> Result<usize> {
    let n: usize = raw
        .parse()
        .with_context(|| format!("invalid --keep-hashes value `{raw}`"))?;
    ensure!(n >= 1, "--keep-hashes must be at least 1");
    Ok(n)
}

fn parse_csv_crates(raw: &str) -> BTreeSet<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(normalize_crate)
        .collect()
}

fn normalize_crate(name: &str) -> String {
    name.replace('-', "_")
}

#[derive(Default)]
struct InodeTracker {
    seen: HashSet<(u64, u64)>,
}

impl InodeTracker {
    fn account(&mut self, meta: &fs::Metadata) -> u64 {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            if !self.seen.insert((meta.dev(), meta.ino())) {
                return 0;
            }
        }
        meta.len()
    }
}

pub(crate) fn prune_target(meta: &WorkspaceMetadata, opts: &Options) -> Result<PruneReport> {
    let target_dir = opts
        .target_dir
        .clone()
        .unwrap_or_else(|| meta.target_directory.clone());

    let mut report = PruneReport {
        dry_run: opts.dry_run,
        target_dir: target_dir.clone(),
        ..PruneReport::default()
    };

    if !target_dir.is_dir() {
        return Ok(report);
    }

    let (profile_dirs, flycheck_dirs, non_dev_dirs) =
        discover_profiles(&target_dir, opts.all_profiles, opts.drop_non_dev)?;

    // Measure starting size across the scanned directories (inode-deduplicated).
    let mut before_tracker = InodeTracker::default();
    for dir in profile_dirs
        .iter()
        .chain(flycheck_dirs.iter())
        .chain(non_dev_dirs.iter())
    {
        report.before_bytes += tree_size(dir, &mut before_tracker)?;
    }

    // Track deleted inodes so hardlinked duplicates (e.g. build/<pkg>/<hash>/out/foo
    // + top-level foo) are never double-counted in freed bytes.
    let mut freed_tracker = InodeTracker::default();

    for profile_dir in &profile_dirs {
        let rel = profile_dir
            .strip_prefix(&target_dir)
            .unwrap_or(profile_dir)
            .to_string_lossy()
            .replace('\\', "/");
        report.profiles_scanned.push(rel);

        let surviving = prune_build_dir(profile_dir, meta, opts, &mut freed_tracker, &mut report)?;
        prune_incremental_dir(profile_dir, meta, opts, &mut freed_tracker, &mut report)?;
        prune_legacy_dirs(profile_dir, opts, &mut freed_tracker, &mut report)?;
        prune_top_level_and_examples(
            profile_dir,
            meta,
            &surviving,
            opts,
            &mut freed_tracker,
            &mut report,
        )?;
    }

    for flycheck in &flycheck_dirs {
        let rel = flycheck
            .strip_prefix(&target_dir)
            .unwrap_or(flycheck)
            .to_string_lossy()
            .replace('\\', "/");
        report.profiles_scanned.push(rel);
        let bytes = remove_path(flycheck, opts.dry_run, &mut freed_tracker)?;
        report.legacy.items += 1;
        report.legacy.bytes += bytes;
    }

    for non_dev in &non_dev_dirs {
        let rel = non_dev
            .strip_prefix(&target_dir)
            .unwrap_or(non_dev)
            .to_string_lossy()
            .replace('\\', "/");
        report.profiles_scanned.push(rel);
        let bytes = remove_path(non_dev, opts.dry_run, &mut freed_tracker)?;
        report.non_dev_profiles.items += 1;
        report.non_dev_profiles.bytes += bytes;
    }

    if opts.dry_run {
        report.after_bytes = report
            .before_bytes
            .saturating_sub(report.total_freed_bytes());
    } else {
        let mut after_tracker = InodeTracker::default();
        for dir in profile_dirs
            .iter()
            .chain(flycheck_dirs.iter())
            .chain(non_dev_dirs.iter())
        {
            if dir.exists() {
                report.after_bytes += tree_size(dir, &mut after_tracker)?;
            }
        }
    }

    Ok(report)
}

fn discover_profiles(
    target_dir: &Path,
    all_profiles: bool,
    drop_non_dev: bool,
) -> Result<(Vec<PathBuf>, Vec<PathBuf>, Vec<PathBuf>)> {
    let mut profiles = Vec::new();
    let mut flychecks = Vec::new();
    let mut non_dev = Vec::new();

    if drop_non_dev {
        let debug_dir = target_dir.join("debug");
        if debug_dir.is_dir() {
            profiles.push(debug_dir);
        }
        for entry in crate::workspace::sorted_entries(target_dir)? {
            let Ok(meta) = fs::symlink_metadata(&entry) else {
                continue;
            };
            if !meta.is_dir() {
                continue;
            }
            let Some(name) = entry.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name.starts_with('.') || name == "debug" || SKIP_TARGET_SUBDIRS.contains(&name) {
                continue;
            }
            if name.starts_with("flycheck")
                || is_profile_dir(&entry)
                || has_profile_subdirs(&entry)?
            {
                non_dev.push(entry);
            }
        }
        return Ok((profiles, flychecks, non_dev));
    }

    if !all_profiles {
        for name in DEFAULT_PROFILES {
            let p = target_dir.join(name);
            if p.is_dir() {
                profiles.push(p);
            }
        }
        return Ok((profiles, flychecks, non_dev));
    }

    for entry in crate::workspace::sorted_entries(target_dir)? {
        let Ok(meta) = fs::symlink_metadata(&entry) else {
            continue;
        };
        if !meta.is_dir() {
            continue;
        }
        let Some(name) = entry.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.starts_with('.') || SKIP_TARGET_SUBDIRS.contains(&name) {
            continue;
        }
        if name.starts_with("flycheck") {
            flychecks.push(entry);
            continue;
        }
        if is_profile_dir(&entry) {
            profiles.push(entry);
            continue;
        }
        // Check for target-triple directories like `target/x86_64-unknown-linux-gnu/<profile>/`.
        let mut sub_profiles = Vec::new();
        for sub in crate::workspace::sorted_entries(&entry)? {
            if fs::symlink_metadata(&sub).is_ok_and(|m| m.is_dir()) && is_profile_dir(&sub) {
                sub_profiles.push(sub);
            }
        }
        profiles.extend(sub_profiles);
    }

    Ok((profiles, flychecks, non_dev))
}

fn has_profile_subdirs(dir: &Path) -> Result<bool> {
    for sub in crate::workspace::sorted_entries(dir)? {
        if fs::symlink_metadata(&sub).is_ok_and(|m| m.is_dir()) && is_profile_dir(&sub) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn is_profile_dir(dir: &Path) -> bool {
    dir.join("build").is_dir()
        || dir.join("incremental").is_dir()
        || dir.join("deps").is_dir()
        || dir.join(".cargo-lock").is_file()
}

#[derive(Debug)]
struct HashDirEntry {
    path: PathBuf,
    name: String,
    mtime: SystemTime,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct BuildEnv {
    rustc: u64,
    profile: u64,
    rustflags: Vec<String>,
}

#[derive(Debug)]
enum HashClassification {
    /// `fingerprint/` exists with zero `.json` files (aborted/incomplete build).
    Aborted,
    /// Valid Cargo 1.100 unit directory.
    Unit {
        unit_name: String,
        version_key: u64,
        is_check_only: bool,
        features: String,
        build_env: BuildEnv,
        self_fp_hash: Option<String>,
        dep_fp_hashes: Vec<String>,
    },
    /// Fallback when `fingerprint/` is absent (e.g. minimal fixture or unknown layout).
    Unknown,
}

struct RecordedUnit {
    pkg_name: String,
    is_workspace: bool,
    path: PathBuf,
    hash_name: String,
    mtime: SystemTime,
    unit_name: String,
    version_key: u64,
    is_check_only: bool,
    features: String,
    build_env: BuildEnv,
    dep_fp_hashes: Vec<String>,
}

#[derive(Default)]
struct SurvivingBuildInfo {
    /// `(dev, ino)` of every file inside `build/<pkg>/<hash>/out/` for surviving units.
    #[cfg(unix)]
    out_inodes: HashSet<(u64, u64)>,
    /// Surviving `build/<pkg>/<hash>` hash directory names.
    surviving_hashes: HashSet<String>,
    /// Normalized crate name -> newest mtime among surviving non-check workspace `lib-*` units.
    surviving_lib_mtimes: HashMap<String, SystemTime>,
    /// Normalized crate name -> newest mtime among surviving non-check workspace `example-*` units.
    surviving_example_mtimes: HashMap<String, SystemTime>,
    /// Normalized crate name -> newest mtime among surviving non-check workspace `bin-*` units.
    surviving_bin_mtimes: HashMap<String, SystemTime>,
    /// Normalized crate names of non-check workspace `lib-*` units that were swept.
    swept_lib_crates: HashSet<String>,
    /// Normalized crate names of non-check workspace `example-*` units that were swept.
    swept_example_crates: HashSet<String>,
    /// Normalized crate names of non-check workspace `bin-*` units that were swept.
    swept_bin_crates: HashSet<String>,
}

impl SurvivingBuildInfo {
    fn record_surviving(&mut self, unit: &RecordedUnit) {
        self.surviving_hashes.insert(unit.hash_name.clone());
        #[cfg(unix)]
        record_out_inodes(&unit.path.join("out"), &mut self.out_inodes);

        if !unit.is_workspace || unit.is_check_only {
            return;
        }
        if let Some(name) = unit.unit_name.strip_prefix("lib-") {
            record_max_mtime(
                &mut self.surviving_lib_mtimes,
                normalize_crate(name),
                unit.mtime,
            );
        } else if let Some(name) = unit.unit_name.strip_prefix("example-") {
            record_max_mtime(
                &mut self.surviving_example_mtimes,
                normalize_crate(name),
                unit.mtime,
            );
        } else if let Some(name) = unit.unit_name.strip_prefix("bin-") {
            record_max_mtime(
                &mut self.surviving_bin_mtimes,
                normalize_crate(name),
                unit.mtime,
            );
        }
    }

    fn record_swept(&mut self, unit: &RecordedUnit) {
        if !unit.is_workspace || unit.is_check_only {
            return;
        }
        if let Some(name) = unit.unit_name.strip_prefix("lib-") {
            self.swept_lib_crates.insert(normalize_crate(name));
        } else if let Some(name) = unit.unit_name.strip_prefix("example-") {
            self.swept_example_crates.insert(normalize_crate(name));
        } else if let Some(name) = unit.unit_name.strip_prefix("bin-") {
            self.swept_bin_crates.insert(normalize_crate(name));
        }
    }
}

fn record_max_mtime(map: &mut HashMap<String, SystemTime>, key: String, mtime: SystemTime) {
    map.entry(key)
        .and_modify(|cur| *cur = (*cur).max(mtime))
        .or_insert(mtime);
}

#[cfg(unix)]
fn record_out_inodes(out_dir: &Path, inodes: &mut HashSet<(u64, u64)>) {
    use std::os::unix::fs::MetadataExt as _;

    let Ok(entries) = fs::read_dir(out_dir) else {
        return;
    };
    for entry in entries.flatten() {
        if let Ok(meta) = fs::symlink_metadata(entry.path())
            && meta.is_file()
        {
            inodes.insert((meta.dev(), meta.ino()));
        }
    }
}

fn is_test_or_bench_unit(unit_name: &str) -> bool {
    unit_name.starts_with("test-") || unit_name.starts_with("bench-")
}

fn is_build_script_unit(unit_name: &str) -> bool {
    unit_name.starts_with("build-script-") || unit_name.starts_with("run-build-script-")
}

fn prune_build_dir(
    profile_dir: &Path,
    meta: &WorkspaceMetadata,
    opts: &Options,
    tracker: &mut InodeTracker,
    report: &mut PruneReport,
) -> Result<SurvivingBuildInfo> {
    let build_dir = profile_dir.join("build");
    if !build_dir.is_dir() {
        return Ok(SurvivingBuildInfo::default());
    }

    let mut units: Vec<RecordedUnit> = Vec::new();
    let mut fp_hash_to_units: HashMap<String, Vec<usize>> = HashMap::new();

    for pkg_dir in crate::workspace::sorted_entries(&build_dir)? {
        let Ok(pkg_meta) = fs::symlink_metadata(&pkg_dir) else {
            continue;
        };
        if !pkg_meta.is_dir() {
            continue;
        }
        let Some(pkg_name) = pkg_dir
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_owned)
        else {
            continue;
        };

        if meta.version_count(&pkg_name).is_none() {
            // Orphaned package (e.g. deleted workspace crate, old dep, or legacy `build/<pkg>-<hash>/`).
            let bytes = remove_path(&pkg_dir, opts.dry_run, tracker)?;
            report.orphaned_crates.items += 1;
            report.orphaned_crates.bytes += bytes;
            continue;
        }
        let is_workspace = meta.workspace_packages.contains_key(&pkg_name);

        for hash_dir in crate::workspace::sorted_entries(&pkg_dir)? {
            let Ok(h_meta) = fs::symlink_metadata(&hash_dir) else {
                continue;
            };
            if !h_meta.is_dir() {
                continue;
            }
            let Some(hash_name) = hash_dir
                .file_name()
                .and_then(|n| n.to_str())
                .map(str::to_owned)
            else {
                continue;
            };

            match classify_hash_dir(&hash_dir)? {
                HashClassification::Aborted => {
                    let bytes = remove_path(&hash_dir, opts.dry_run, tracker)?;
                    report.stale_hashes.items += 1;
                    report.stale_hashes.bytes += bytes;
                }
                HashClassification::Unit {
                    unit_name,
                    version_key,
                    is_check_only,
                    features,
                    build_env,
                    self_fp_hash,
                    dep_fp_hashes,
                } => {
                    if is_workspace && !meta.is_active_workspace_unit(&pkg_name, &unit_name) {
                        let bytes = remove_path(&hash_dir, opts.dry_run, tracker)?;
                        report.orphaned_crates.items += 1;
                        report.orphaned_crates.bytes += bytes;
                        continue;
                    }
                    let mtime = newest_mtime(&hash_dir)?;
                    let idx = units.len();
                    if let Some(fp) = self_fp_hash {
                        fp_hash_to_units.entry(fp).or_default().push(idx);
                    }
                    units.push(RecordedUnit {
                        pkg_name: pkg_name.clone(),
                        is_workspace,
                        path: hash_dir,
                        hash_name,
                        mtime,
                        unit_name,
                        version_key,
                        is_check_only,
                        features,
                        build_env,
                        dep_fp_hashes,
                    });
                }
                HashClassification::Unknown => {
                    let mtime = newest_mtime(&hash_dir)?;
                    units.push(RecordedUnit {
                        pkg_name: pkg_name.clone(),
                        is_workspace,
                        path: hash_dir,
                        hash_name,
                        mtime,
                        unit_name: String::new(),
                        version_key: 0,
                        is_check_only: false,
                        features: String::new(),
                        build_env: BuildEnv::default(),
                        dep_fp_hashes: Vec::new(),
                    });
                }
            }
        }
    }

    if units.is_empty() {
        return Ok(SurvivingBuildInfo::default());
    }

    // Build reverse-dependency edges (`dep -> parents`) for superseded-root propagation and
    // internal-dependency detection.
    let mut referrers: Vec<Vec<usize>> = vec![Vec::new(); units.len()];
    for (idx, u) in units.iter().enumerate() {
        for dep_fp in &u.dep_fp_hashes {
            if let Some(targets) = fp_hash_to_units.get(dep_fp) {
                for &target_idx in targets {
                    referrers[target_idx].push(idx);
                }
            }
        }
    }

    // Phase 0: Fixed-point superseded-root detection.
    // A workspace `lib-*` unit that is NOT among the newest `keep_hashes` builds of its
    // `(pkg, unit_name, is_check_only, features)` bucket (nor sharing the exact same non-zero
    // compiler/profile/rustflags build environment as one of those newest builds) is superseded.
    // Any workspace root transitively depending on a superseded workspace `lib-*` unit is also
    // superseded and must not keep an old dependency graph alive.
    let superseded = compute_superseded_units(
        &units,
        &referrers,
        !fp_hash_to_units.is_empty(),
        opts.keep_hashes,
    );

    // Determine whether `--compact` has any surviving primary binary roots in this profile.
    // When it does, compact mode roots only primary binary packages (e.g. `hya`, `hya-backend`
    // lib, `xtask`) and lets BFS keep their full transitive prod dependency graph. When no
    // primary binaries exist yet (e.g. test-only build or pure-lib workspace), fall back to
    // keeping non-fixture non-check non-test lib roots.
    let compact_has_primary_bins = opts.compact
        && units.iter().enumerate().any(|(idx, u)| {
            u.is_workspace
                && !superseded[idx]
                && !u.is_check_only
                && u.unit_name
                    .strip_prefix("bin-")
                    .is_some_and(|b| meta.is_compact_primary_bin(&u.pkg_name, b))
        });

    let root_excluded = |idx: usize, u: &RecordedUnit| -> bool {
        if superseded[idx] {
            return true;
        }
        if opts.drop_check_units && u.is_check_only {
            return true;
        }
        if opts.drop_test_bins && is_test_or_bench_unit(&u.unit_name) {
            return true;
        }
        if opts.compact {
            if u.unit_name.starts_with("example-") {
                return true;
            }
            if meta
                .workspace_packages
                .get(&u.pkg_name)
                .is_some_and(|p| p.is_fixture)
            {
                return true;
            }
            if let Some(bin_name) = u.unit_name.strip_prefix("bin-")
                && !meta.is_compact_primary_bin(&u.pkg_name, bin_name)
            {
                return true;
            }
            if compact_has_primary_bins
                && u.unit_name.starts_with("lib-")
                && !meta.is_compact_primary_pkg(&u.pkg_name)
            {
                return true;
            }
        }
        false
    };

    // Phase 1: Mark workspace roots (newest `keep_hashes` per `(pkg, unit_name, is_check_only)`).
    let mut keep = vec![false; units.len()];
    let mut queue = VecDeque::new();
    let mut ws_buckets: BTreeMap<(&str, &str, bool), Vec<usize>> = BTreeMap::new();

    for (idx, u) in units.iter().enumerate() {
        if !u.is_workspace || root_excluded(idx, u) {
            continue;
        }
        // Build scripts that are referenced in the fingerprint graph are internal dependencies
        // reached transitively via BFS from their owning roots; do not promote them to
        // independent roots (prevents clippy-only build scripts surviving `--drop-check-units`).
        if is_build_script_unit(&u.unit_name) && !referrers[idx].is_empty() {
            continue;
        }
        ws_buckets
            .entry((u.pkg_name.as_str(), u.unit_name.as_str(), u.is_check_only))
            .or_default()
            .push(idx);
    }

    for mut indices in ws_buckets.into_values() {
        // When `--drop-test-bins` or `--drop-check-units` is active, prefer workspace `lib-*`
        // hashes that are referenced by a non-excluded root over hashes referenced exclusively
        // by excluded roots (e.g. prefer `hya-native-v3-wire` built for `bin-hya` over a
        // separate test-only feature build).
        let prefer_non_excluded_dep = (opts.drop_test_bins || opts.drop_check_units)
            && indices
                .first()
                .is_some_and(|&i| units[i].unit_name.starts_with("lib-"));
        let only_excluded_referrers = |i: usize| -> bool {
            !referrers[i].is_empty()
                && referrers[i]
                    .iter()
                    .all(|&parent| root_excluded(parent, &units[parent]))
        };
        indices.sort_by(|&a, &b| {
            if prefer_non_excluded_dep {
                let a_excl = only_excluded_referrers(a);
                let b_excl = only_excluded_referrers(b);
                if a_excl != b_excl {
                    return a_excl.cmp(&b_excl);
                }
            }
            units[b]
                .mtime
                .cmp(&units[a].mtime)
                .then_with(|| units[b].hash_name.cmp(&units[a].hash_name))
        });
        for idx in indices.into_iter().take(opts.keep_hashes) {
            if !keep[idx] {
                keep[idx] = true;
                queue.push_back(idx);
            }
        }
    }

    // Phase 2: Mark all transitive dependencies reachable from kept workspace roots via
    // Cargo 1.100 fingerprint `deps` edges (exact mark-and-sweep GC).
    let mut traversed_edges = 0usize;
    while let Some(idx) = queue.pop_front() {
        for dep_fp in &units[idx].dep_fp_hashes {
            if let Some(targets) = fp_hash_to_units.get(dep_fp) {
                for &target_idx in targets {
                    traversed_edges += 1;
                    if !keep[target_idx] {
                        keep[target_idx] = true;
                        queue.push_back(target_idx);
                    }
                }
            }
        }
    }

    // Phase 3: Fallback bucket retention for non-workspace packages when no Cargo 1.100
    // fingerprint dependency graph was present (e.g. profiles without workspace roots or
    // synthetic test fixtures that omit fingerprint hash files / deps).
    let has_dep_graph = !fp_hash_to_units.is_empty() && traversed_edges > 0;
    if !has_dep_graph {
        let mut dep_buckets: BTreeMap<(&str, &str, bool), BTreeMap<u64, Vec<usize>>> =
            BTreeMap::new();
        for (idx, u) in units.iter().enumerate() {
            if !u.is_workspace && !(opts.drop_check_units && u.is_check_only) {
                dep_buckets
                    .entry((u.pkg_name.as_str(), u.unit_name.as_str(), u.is_check_only))
                    .or_default()
                    .entry(u.version_key)
                    .or_default()
                    .push(idx);
            }
        }
        for ((pkg_name, _, _), by_version) in dep_buckets {
            let keep_versions = meta.version_count(pkg_name).unwrap_or(1).max(1);
            let mut version_groups: Vec<(SystemTime, u64, Vec<usize>)> = by_version
                .into_iter()
                .map(|(ver_key, mut indices)| {
                    indices.sort_by(|&a, &b| {
                        units[b]
                            .mtime
                            .cmp(&units[a].mtime)
                            .then_with(|| units[b].hash_name.cmp(&units[a].hash_name))
                    });
                    let newest = indices.first().map_or(UNIX_EPOCH, |&i| units[i].mtime);
                    (newest, ver_key, indices)
                })
                .collect();
            version_groups.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));

            for (_, _, indices) in version_groups.into_iter().take(keep_versions) {
                for idx in indices.into_iter().take(opts.keep_hashes) {
                    keep[idx] = true;
                }
            }
        }
    }

    // Phase 4: Record surviving vs swept build info (works identically in dry-run and live mode)
    // and sweep unmarked hash directories.
    let mut surviving = SurvivingBuildInfo::default();
    for (idx, unit) in units.into_iter().enumerate() {
        if keep[idx] {
            surviving.record_surviving(&unit);
        } else {
            surviving.record_swept(&unit);
            let bytes = remove_path(&unit.path, opts.dry_run, tracker)?;
            report.stale_hashes.items += 1;
            report.stale_hashes.bytes += bytes;
        }
    }

    Ok(surviving)
}

fn compute_superseded_units(
    units: &[RecordedUnit],
    referrers: &[Vec<usize>],
    has_fp_graph: bool,
    keep_hashes: usize,
) -> Vec<bool> {
    let mut superseded = vec![false; units.len()];
    if !has_fp_graph {
        return superseded;
    }

    loop {
        let mut newly_superseded_libs = Vec::new();
        let mut lib_buckets: BTreeMap<(&str, &str, bool, &str), Vec<usize>> = BTreeMap::new();
        for (idx, u) in units.iter().enumerate() {
            if !superseded[idx] && u.is_workspace && u.unit_name.starts_with("lib-") {
                lib_buckets
                    .entry((
                        u.pkg_name.as_str(),
                        u.unit_name.as_str(),
                        u.is_check_only,
                        u.features.as_str(),
                    ))
                    .or_default()
                    .push(idx);
            }
        }

        for mut indices in lib_buckets.into_values() {
            if indices.len() <= keep_hashes {
                continue;
            }
            indices.sort_by(|&a, &b| {
                units[b]
                    .mtime
                    .cmp(&units[a].mtime)
                    .then_with(|| units[b].hash_name.cmp(&units[a].hash_name))
            });
            let kept_envs: Vec<&BuildEnv> = indices
                .iter()
                .take(keep_hashes)
                .map(|&i| &units[i].build_env)
                .filter(|env| env.profile != 0)
                .collect();
            for &idx in indices.iter().skip(keep_hashes) {
                // Keep sibling builds sharing the exact same non-zero compiler/profile/rustflags
                // environment (e.g. coexisting transitive-feature builds like `xtask` vs crate tests).
                let same_active_env =
                    units[idx].build_env.profile != 0 && kept_envs.contains(&&units[idx].build_env);
                if !same_active_env {
                    superseded[idx] = true;
                    newly_superseded_libs.push(idx);
                }
            }
        }

        if newly_superseded_libs.is_empty() {
            break;
        }

        let mut queue: VecDeque<usize> = newly_superseded_libs.into_iter().collect();
        let mut propagated_to_lib = false;
        while let Some(cur) = queue.pop_front() {
            for &parent in &referrers[cur] {
                if !superseded[parent] {
                    superseded[parent] = true;
                    if units[parent].is_workspace && units[parent].unit_name.starts_with("lib-") {
                        propagated_to_lib = true;
                    }
                    queue.push_back(parent);
                }
            }
        }

        if !propagated_to_lib {
            break;
        }
    }

    superseded
}

fn classify_hash_dir(hash_dir: &Path) -> Result<HashClassification> {
    let fp_dir = hash_dir.join("fingerprint");
    if !fp_dir.is_dir() {
        if dir_has_no_files(hash_dir)? {
            return Ok(HashClassification::Aborted);
        }
        return Ok(HashClassification::Unknown);
    }

    let jsons = crate::workspace::files_with_ext(&fp_dir, "json")?;
    if jsons.is_empty() {
        return Ok(HashClassification::Aborted);
    }
    if jsons.len() != 1 {
        return Ok(HashClassification::Unknown);
    }

    let json_path = &jsons[0];
    let Some(unit_name) = json_path
        .file_stem()
        .and_then(|s| s.to_str())
        .map(str::to_owned)
    else {
        return Ok(HashClassification::Unknown);
    };

    let self_fp_hash = read_self_fingerprint_hash(&fp_dir, &unit_name);
    let parsed_fp = parse_fingerprint_json(json_path, &unit_name);
    let is_check_only = detect_check_only(&hash_dir.join("out"))?;

    Ok(HashClassification::Unit {
        unit_name,
        version_key: parsed_fp.version_key,
        is_check_only,
        features: parsed_fp.features,
        build_env: parsed_fp.build_env,
        self_fp_hash,
        dep_fp_hashes: parsed_fp.dep_fp_hashes,
    })
}

fn read_self_fingerprint_hash(fp_dir: &Path, unit_name: &str) -> Option<String> {
    let raw = fs::read_to_string(fp_dir.join(unit_name)).ok()?;
    let trimmed = raw.trim();
    if trimmed.len() == 16 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(trimmed.to_ascii_lowercase())
    } else {
        None
    }
}

#[derive(Default)]
struct ParsedFingerprint {
    version_key: u64,
    features: String,
    build_env: BuildEnv,
    dep_fp_hashes: Vec<String>,
}

fn parse_fingerprint_json(json_path: &Path, unit_name: &str) -> ParsedFingerprint {
    #[derive(Deserialize)]
    struct FingerprintJson {
        #[serde(default)]
        path: u64,
        #[serde(default)]
        rustc: u64,
        #[serde(default)]
        profile: u64,
        #[serde(default)]
        features: String,
        #[serde(default)]
        rustflags: Vec<String>,
        #[serde(default)]
        deps: Vec<serde_json::Value>,
    }

    let Ok(bytes) = fs::read(json_path) else {
        return ParsedFingerprint::default();
    };
    let Ok(parsed) = serde_json::from_slice::<FingerprintJson>(&bytes) else {
        return ParsedFingerprint::default();
    };

    let mut version_key = parsed.path;
    if version_key == 0
        && unit_name.starts_with("run-build-script-")
        && let Some(dep_id) = parsed
            .deps
            .first()
            .and_then(|v| v.as_array())
            .and_then(|a| a.first())
            .and_then(serde_json::Value::as_u64)
    {
        version_key = dep_id;
    }

    // Cargo writes each `deps` entry as `[unit_id, name, is_public, dep_fingerprint_u64]`,
    // while `fingerprint/<unit>` stores `dep_fingerprint_u64.to_le_bytes()` hex-encoded.
    let mut dep_fp_hashes = Vec::new();
    for dep in &parsed.deps {
        if let Some(fp_u64) = dep
            .as_array()
            .and_then(|arr| arr.get(3))
            .and_then(serde_json::Value::as_u64)
        {
            dep_fp_hashes.push(encode_u64_le_hex(fp_u64));
        }
    }

    ParsedFingerprint {
        version_key,
        features: parsed.features,
        build_env: BuildEnv {
            rustc: parsed.rustc,
            profile: parsed.profile,
            rustflags: parsed.rustflags,
        },
        dep_fp_hashes,
    }
}

fn encode_u64_le_hex(value: u64) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(16);
    for byte in value.to_le_bytes() {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

fn detect_check_only(out_dir: &Path) -> Result<bool> {
    if !out_dir.is_dir() {
        return Ok(false);
    }
    let mut has_rmeta = false;
    let mut has_codegen = false;
    for entry in fs::read_dir(out_dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            has_codegen = true;
            continue;
        };
        if name.ends_with(".rmeta") {
            has_rmeta = true;
        } else if !name.ends_with(".d") {
            has_codegen = true;
        }
    }
    Ok(has_rmeta && !has_codegen)
}

fn dir_has_no_files(root: &Path) -> Result<bool> {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let meta = fs::symlink_metadata(entry.path())?;
            if meta.is_dir() && !meta.file_type().is_symlink() {
                stack.push(entry.path());
            } else {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum IncrementalKind {
    /// Codegen build of a `lib` / `bin` / `cdylib` target (not `--test`, not check-only).
    CodegenBuild,
    /// Codegen `--test` harness build (`test-lib-*`, `test-bin-*`, `test-integration-test-*`).
    CodegenTest,
    /// Check-only (`cargo check` / `cargo clippy`) incremental session (`work-products.bin` with 0 `.o`/`.obj`).
    CheckOnly,
}

fn prune_incremental_dir(
    profile_dir: &Path,
    meta: &WorkspaceMetadata,
    opts: &Options,
    tracker: &mut InodeTracker,
    report: &mut PruneReport,
) -> Result<()> {
    let inc_dir = profile_dir.join("incremental");
    if !inc_dir.is_dir() {
        return Ok(());
    }

    let all_active = meta.all_workspace_target_crates();
    let keep_set = match &opts.incremental_policy {
        IncrementalPolicy::PrimaryOnly => meta.primary_incremental_crates(),
        IncrementalPolicy::CompactPrimary => meta.compact_incremental_crates(),
        IncrementalPolicy::AllActive => all_active.clone(),
        IncrementalPolicy::Allowlist(allow) => allow.clone(),
    };

    // Bucket by `(crate_key, kind)` so `cargo clippy` or `cargo test` incremental sessions never
    // evict a crate's primary `lib`/`bin` codegen incremental cache, while `--drop-check-units`
    // and `--drop-test-bins` drop check-only and `--test` harness incremental caches cleanly.
    let mut kept_by_crate: BTreeMap<(String, IncrementalKind), Vec<HashDirEntry>> = BTreeMap::new();

    for entry in crate::workspace::sorted_entries(&inc_dir)? {
        let Ok(e_meta) = fs::symlink_metadata(&entry) else {
            continue;
        };
        if !e_meta.is_dir() {
            continue;
        }
        let Some(dir_name) = entry
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_owned)
        else {
            continue;
        };
        let Some((prefix, hash)) = dir_name.rsplit_once('-') else {
            continue;
        };
        if prefix.is_empty() || hash.is_empty() || !hash.bytes().all(|b| b.is_ascii_alphanumeric())
        {
            continue;
        }

        let crate_key = normalize_crate(prefix);
        if !all_active.contains(&crate_key) || !keep_set.contains(&crate_key) {
            let bytes = remove_path(&entry, opts.dry_run, tracker)?;
            report.incremental.items += 1;
            report.incremental.bytes += bytes;
            continue;
        }

        let kind = classify_incremental_dir(&entry, &crate_key, meta)?;
        if (opts.drop_check_units && kind == IncrementalKind::CheckOnly)
            || (opts.drop_test_bins && kind == IncrementalKind::CodegenTest)
        {
            let bytes = remove_path(&entry, opts.dry_run, tracker)?;
            report.incremental.items += 1;
            report.incremental.bytes += bytes;
            continue;
        }

        let mtime = newest_mtime(&entry)?;
        kept_by_crate
            .entry((crate_key, kind))
            .or_default()
            .push(HashDirEntry {
                path: entry,
                name: dir_name,
                mtime,
            });
    }

    for mut entries in kept_by_crate.into_values() {
        entries.sort_by(|a, b| b.mtime.cmp(&a.mtime).then_with(|| b.name.cmp(&a.name)));
        for stale in entries.into_iter().skip(opts.keep_hashes) {
            let bytes = remove_path(&stale.path, opts.dry_run, tracker)?;
            report.incremental.items += 1;
            report.incremental.bytes += bytes;
        }
    }

    Ok(())
}

/// Classify a rustc `incremental/<crate>-<hash>/` directory into codegen build, codegen `--test`
/// harness, or check-only (`cargo check` / `cargo clippy`).
///
/// Real rustc incremental session subdirectories (`s-*`) always contain `work-products.bin`:
/// - Check-only (`--emit=metadata`): `work-products.bin` with zero `.o`/`.obj` object files.
/// - Codegen `lib`/`rlib`: `work-products.bin`, object files, AND `metadata.rmeta`.
/// - Codegen `--test` harness: `work-products.bin` and object files, NEVER `metadata.rmeta`, and
///   its object files reference `test_main_env_args` / `test_main_static` from `libtest`.
fn classify_incremental_dir(
    inc_crate_dir: &Path,
    crate_key: &str,
    meta: &WorkspaceMetadata,
) -> Result<IncrementalKind> {
    let mut saw_work_products = false;
    let mut has_metadata_rmeta = false;
    let mut o_files: Vec<PathBuf> = Vec::new();

    for entry in fs::read_dir(inc_crate_dir)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !name.starts_with("s-") {
            continue;
        }
        for file in fs::read_dir(entry.path())? {
            let file = file?;
            let fname = file.file_name();
            let Some(fname) = fname.to_str() else {
                continue;
            };
            if fname == "work-products.bin" {
                saw_work_products = true;
            } else if fname == "metadata.rmeta" {
                has_metadata_rmeta = true;
            } else if fname.ends_with(".o") || fname.ends_with(".obj") {
                o_files.push(file.path());
            }
        }
    }

    if !saw_work_products {
        return Ok(IncrementalKind::CodegenBuild);
    }
    if o_files.is_empty() {
        return Ok(IncrementalKind::CheckOnly);
    }
    if has_metadata_rmeta {
        return Ok(IncrementalKind::CodegenBuild);
    }
    // A pure `lib`/`rlib` crate compiled with codegen always emits `metadata.rmeta`; a codegen
    // session for that crate name without `metadata.rmeta` is its `--test` harness binary.
    if meta.is_rlib_only_crate(crate_key) {
        return Ok(IncrementalKind::CodegenTest);
    }
    // For binary (or shared-name lib+bin) crates, check object files for `libtest`'s test-runner
    // entry point (`test_main_env_args` in rustc 1.100+, `test_main_static` in older rustc).
    if has_test_harness_symbol(&o_files) {
        return Ok(IncrementalKind::CodegenTest);
    }
    Ok(IncrementalKind::CodegenBuild)
}

fn has_test_harness_symbol(o_files: &[PathBuf]) -> bool {
    let finder_env_args = memchr::memmem::Finder::new(b"test_main_env_args");
    let finder_static = memchr::memmem::Finder::new(b"test_main_static");
    for path in o_files {
        let Ok(bytes) = fs::read(path) else {
            continue;
        };
        if finder_env_args.find(&bytes).is_some() || finder_static.find(&bytes).is_some() {
            return true;
        }
    }
    false
}

fn prune_legacy_dirs(
    profile_dir: &Path,
    opts: &Options,
    tracker: &mut InodeTracker,
    report: &mut PruneReport,
) -> Result<()> {
    if opts.legacy_deps == LegacyDepsPolicy::Skip {
        return Ok(());
    }

    let cutoff = match opts.legacy_deps {
        LegacyDepsPolicy::Include => None,
        LegacyDepsPolicy::Skip => return Ok(()),
        LegacyDepsPolicy::Auto => {
            if !has_cargo_1100_build_layout(profile_dir)? {
                return Ok(());
            }
            Some(newest_mtime(&profile_dir.join("build"))?)
        }
    };

    for legacy_name in ["deps", ".fingerprint"] {
        let dir = profile_dir.join(legacy_name);
        if !dir.is_dir() {
            continue;
        }
        let Some(cutoff_time) = cutoff else {
            let bytes = remove_path(&dir, opts.dry_run, tracker)?;
            report.legacy.items += 1;
            report.legacy.bytes += bytes;
            continue;
        };

        let mut kept_any = false;
        let mut removed_any = false;
        for entry in crate::workspace::sorted_entries(&dir)? {
            let mtime = newest_mtime(&entry)?;
            if mtime < cutoff_time {
                let bytes = remove_path(&entry, opts.dry_run, tracker)?;
                report.legacy.items += 1;
                report.legacy.bytes += bytes;
                removed_any = true;
            } else {
                kept_any = true;
            }
        }
        if removed_any && !kept_any && !opts.dry_run {
            let _ = fs::remove_dir(&dir);
        }
    }

    Ok(())
}

fn has_cargo_1100_build_layout(profile_dir: &Path) -> Result<bool> {
    let build_dir = profile_dir.join("build");
    if !build_dir.is_dir() {
        return Ok(false);
    }
    for pkg in fs::read_dir(&build_dir)? {
        let pkg = pkg?;
        if !pkg.file_type()?.is_dir() {
            continue;
        }
        for hash in fs::read_dir(pkg.path())? {
            let hash = hash?;
            if !hash.file_type()?.is_dir() {
                continue;
            }
            let hp = hash.path();
            if hp.join("fingerprint").is_dir() || hp.join("out").is_dir() {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn prune_top_level_and_examples(
    profile_dir: &Path,
    meta: &WorkspaceMetadata,
    surviving: &SurvivingBuildInfo,
    opts: &Options,
    tracker: &mut InodeTracker,
    report: &mut PruneReport,
) -> Result<()> {
    prune_artifact_dir(
        profile_dir,
        &meta.active_top_level_bins(),
        &meta.active_top_level_libs(),
        surviving,
        &surviving.surviving_bin_mtimes,
        &surviving.swept_bin_crates,
        &surviving.surviving_lib_mtimes,
        &surviving.swept_lib_crates,
        opts.dry_run,
        tracker,
        report,
    )?;

    let examples_dir = profile_dir.join("examples");
    if examples_dir.is_dir() {
        let active_examples = meta.active_examples();
        prune_artifact_dir(
            &examples_dir,
            &active_examples,
            &active_examples,
            surviving,
            &surviving.surviving_example_mtimes,
            &surviving.swept_example_crates,
            &surviving.surviving_example_mtimes,
            &surviving.swept_example_crates,
            opts.dry_run,
            tracker,
            report,
        )?;
    }

    Ok(())
}

#[expect(clippy::too_many_arguments)]
fn prune_artifact_dir(
    dir: &Path,
    active_bins: &BTreeSet<String>,
    active_libs: &BTreeSet<String>,
    surviving: &SurvivingBuildInfo,
    surviving_bin_mtimes: &HashMap<String, SystemTime>,
    swept_bin_crates: &HashSet<String>,
    surviving_lib_mtimes: &HashMap<String, SystemTime>,
    swept_lib_crates: &HashSet<String>,
    dry_run: bool,
    tracker: &mut InodeTracker,
    report: &mut PruneReport,
) -> Result<()> {
    let entries = crate::workspace::sorted_entries(dir)?;
    let mut depinfo_stems = BTreeSet::new();
    for path in &entries {
        if fs::symlink_metadata(path).is_ok_and(|m| m.is_file())
            && let Some(name) = path.file_name().and_then(|n| n.to_str())
            && let Some(stem) = name.strip_suffix(".d")
        {
            depinfo_stems.insert(stem.to_owned());
        }
    }

    for path in entries {
        let Ok(e_meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !e_meta.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }

        // On Unix, Cargo 1.100 hardlinks active top-level/example outputs directly from
        // `build/<pkg>/<hash>/out/`. Never delete any file hardlinked to a surviving output.
        let hardlinked_to_surviving = {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt as _;
                surviving.out_inodes.contains(&(e_meta.dev(), e_meta.ino()))
            }
            #[cfg(not(unix))]
            {
                false
            }
        };
        if hardlinked_to_surviving {
            continue;
        }

        let file_mtime = e_meta.modified().unwrap_or(UNIX_EPOCH);

        let stale = if let Some(hash) = extract_artifact_hash(name) {
            if name.ends_with(".rcgu.dwo") {
                !surviving.surviving_hashes.contains(hash)
            } else {
                true
            }
        } else if let Some(lib_crate) = parse_lib_artifact_crate(name) {
            let norm = normalize_crate(lib_crate);
            if !active_libs.contains(&norm) {
                true
            } else if let Some(&active_mtime) = surviving_lib_mtimes.get(&norm) {
                file_mtime < active_mtime
            } else {
                swept_lib_crates.contains(&norm)
            }
        } else if let Some(stem) = name.strip_suffix(".d") {
            let norm = normalize_crate(stem);
            if !active_bins.contains(stem) && !active_bins.contains(&norm) {
                true
            } else {
                !surviving_bin_mtimes.contains_key(&norm) && swept_bin_crates.contains(&norm)
            }
        } else {
            let stem = name.strip_suffix(".exe").unwrap_or(name);
            let norm = normalize_crate(stem);
            if depinfo_stems.contains(stem)
                && !active_bins.contains(stem)
                && !active_bins.contains(&norm)
            {
                true
            } else {
                !surviving_bin_mtimes.contains_key(&norm) && swept_bin_crates.contains(&norm)
            }
        };

        if stale {
            let bytes = remove_path(&path, dry_run, tracker)?;
            report.top_level.items += 1;
            report.top_level.bytes += bytes;
        }
    }

    Ok(())
}

fn extract_artifact_hash(file_name: &str) -> Option<&str> {
    let stem = if let Some(prefix) = file_name.strip_suffix(".rcgu.dwo") {
        prefix.split('.').next().unwrap_or(prefix)
    } else {
        strip_artifact_extension(file_name)
    };
    let (prefix, suffix) = stem.rsplit_once('-')?;
    if !prefix.is_empty()
        && suffix.len() == 16
        && suffix
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        Some(suffix)
    } else {
        None
    }
}

fn strip_artifact_extension(file_name: &str) -> &str {
    for ext in [
        ".dll.lib", ".dll.exp", ".rlib", ".rmeta", ".dylib", ".so", ".dll", ".dwo", ".pdb", ".exe",
        ".a", ".d",
    ] {
        if let Some(stem) = file_name.strip_suffix(ext) {
            return stem;
        }
    }
    file_name
}

fn parse_lib_artifact_crate(file_name: &str) -> Option<&str> {
    let rest = file_name.strip_prefix("lib")?;
    for ext in [
        ".dll.lib", ".dll.exp", ".rlib", ".rmeta", ".dylib", ".so", ".dll", ".pdb", ".a", ".d",
    ] {
        if let Some(crate_name) = rest.strip_suffix(ext)
            && !crate_name.is_empty()
        {
            return Some(crate_name);
        }
    }
    None
}

fn tree_size(path: &Path, tracker: &mut InodeTracker) -> Result<u64> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return Ok(0);
    }
    if meta.is_file() {
        return Ok(tracker.account(&meta));
    }
    if !meta.is_dir() {
        return Ok(0);
    }

    let mut total = 0u64;
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let p = entry.path();
            let m = fs::symlink_metadata(&p)?;
            if m.file_type().is_symlink() {
                continue;
            }
            if m.is_dir() {
                stack.push(p);
            } else if m.is_file() {
                total += tracker.account(&m);
            }
        }
    }
    Ok(total)
}

fn newest_mtime(path: &Path) -> Result<SystemTime> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return Ok(meta.modified().unwrap_or(UNIX_EPOCH));
    }

    let dir_mtime = meta.modified().unwrap_or(UNIX_EPOCH);
    let mut newest_file: Option<SystemTime> = None;
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let p = entry.path();
            let m = fs::symlink_metadata(&p)?;
            if m.file_type().is_symlink() {
                continue;
            }
            if m.is_dir() {
                stack.push(p);
            } else if m.is_file()
                && let Ok(t) = m.modified()
            {
                newest_file = Some(newest_file.map_or(t, |cur| cur.max(t)));
            }
        }
    }
    Ok(newest_file.unwrap_or(dir_mtime))
}

fn remove_path(path: &Path, dry_run: bool, tracker: &mut InodeTracker) -> Result<u64> {
    let bytes = tree_size(path, tracker)?;
    if !dry_run {
        let meta = fs::symlink_metadata(path)?;
        if meta.is_dir() {
            fs::remove_dir_all(path).with_context(|| format!("remove dir {}", path.display()))?;
        } else {
            fs::remove_file(path).with_context(|| format!("remove file {}", path.display()))?;
        }
    }
    Ok(bytes)
}

fn print_report(report: &PruneReport) {
    let mode = if report.dry_run { "dry-run" } else { "pruned" };
    let verb = if report.dry_run {
        "Would free:"
    } else {
        "Freed:"
    };
    let profiles = if report.profiles_scanned.is_empty() {
        "(none)".to_owned()
    } else {
        report.profiles_scanned.join(", ")
    };

    println!(
        "prune-target ({mode}): {} [profiles: {profiles}]",
        report.target_dir.display()
    );
    println!("  Before:          {}", format_bytes(report.before_bytes));
    println!(
        "  Orphaned crates: {} ({} items)",
        format_bytes(report.orphaned_crates.bytes),
        report.orphaned_crates.items
    );
    println!(
        "  Stale hashes:    {} ({} items)",
        format_bytes(report.stale_hashes.bytes),
        report.stale_hashes.items
    );
    println!(
        "  Incremental:     {} ({} items)",
        format_bytes(report.incremental.bytes),
        report.incremental.items
    );
    println!(
        "  Legacy:          {} ({} items)",
        format_bytes(report.legacy.bytes),
        report.legacy.items
    );
    println!(
        "  Top-level/ex:    {} ({} items)",
        format_bytes(report.top_level.bytes),
        report.top_level.items
    );
    println!(
        "  Non-dev profs:   {} ({} items)",
        format_bytes(report.non_dev_profiles.bytes),
        report.non_dev_profiles.items
    );
    println!(
        "  {verb:15}  {} ({} items)",
        format_bytes(report.total_freed_bytes()),
        report.total_freed_items()
    );
    println!("  After:           {}", format_bytes(report.after_bytes));
}

fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;

    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB ({bytes} B)", b / GIB)
    } else if b >= MIB {
        format!("{:.2} MiB ({bytes} B)", b / MIB)
    } else if b >= KIB {
        format!("{:.2} KiB ({bytes} B)", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::time::Duration;

    fn sample_metadata(target_dir: &Path) -> WorkspaceMetadata {
        let mut package_versions = BTreeMap::new();
        package_versions.insert("hya-backend".into(), 1);
        package_versions.insert("hya-api".into(), 1);
        package_versions.insert("hya-cli-driver-example".into(), 1);
        package_versions.insert("xtask".into(), 1);
        package_versions.insert("syn".into(), 2);
        package_versions.insert("serde_json".into(), 1);

        let mut workspace_packages = BTreeMap::new();
        workspace_packages.insert(
            "hya-backend".into(),
            WorkspacePkg {
                is_fixture: false,
                default_run: Some("hya".into()),
                bins: ["hya".into(), "hya_abi_v3_conformance".into()].into(),
                raw_bins: ["hya".into(), "hya-abi-v3-conformance".into()].into(),
                libs: ["hya_backend".into()].into(),
                rlibs: ["hya_backend".into()].into(),
                examples: ["conformance_v3".into()].into(),
                raw_examples: ["conformance_v3".into()].into(),
                tests: ["it".into()].into(),
                benches: BTreeSet::new(),
                build_scripts: ["build_script_build".into()].into(),
            },
        );
        workspace_packages.insert(
            "hya-api".into(),
            WorkspacePkg {
                is_fixture: false,
                libs: ["hya_api".into()].into(),
                rlibs: ["hya_api".into()].into(),
                tests: ["it".into()].into(),
                ..WorkspacePkg::default()
            },
        );
        workspace_packages.insert(
            "hya-cli-driver-example".into(),
            WorkspacePkg {
                is_fixture: true,
                libs: ["hya_cli_driver_example".into()].into(),
                ..WorkspacePkg::default()
            },
        );
        workspace_packages.insert(
            "xtask".into(),
            WorkspacePkg {
                is_fixture: false,
                bins: ["xtask".into()].into(),
                raw_bins: ["xtask".into()].into(),
                build_scripts: ["build_script_build".into()].into(),
                ..WorkspacePkg::default()
            },
        );

        WorkspaceMetadata {
            target_directory: target_dir.to_path_buf(),
            package_versions,
            workspace_packages,
        }
    }

    fn write_sized(path: &Path, len: usize, age_secs: u64) -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, vec![b'x'; len])?;
        set_age(path, age_secs)?;
        Ok(())
    }

    fn set_age(path: &Path, age_secs: u64) -> Result<()> {
        let ts = SystemTime::now()
            .checked_sub(Duration::from_secs(age_secs))
            .unwrap_or(UNIX_EPOCH);
        let file = File::options().write(true).open(path)?;
        file.set_modified(ts)?;
        Ok(())
    }

    enum Fingerprint<'a> {
        SourcePath(u64),
        // Unit hash, dependency hashes, enabled features, profile hash.
        Linked(u64, &'a [u64], &'a str, u64),
    }
    use Fingerprint::{Linked, SourcePath};

    // Package, target name in the fingerprint, and output file.
    struct Artifact(&'static str, &'static str, &'static str);
    const HYA: Artifact = Artifact("hya-backend", "bin-hya", "hya");
    const BACKEND: Artifact = Artifact("hya-backend", "lib-hya_backend", "libhya_backend.rlib");
    const XTASK: Artifact = Artifact("xtask", "bin-xtask", "xtask");
    const BUILD_SCRIPT: Artifact = Artifact(
        "hya-backend",
        "run-build-script-build-script-build",
        "out.rs",
    );
    const SYN: Artifact = Artifact("syn", "lib-syn", "libsyn.rlib");
    const SERDE: Artifact = Artifact("serde_json", "lib-serde_json", "libserde_json.rlib");
    const API: Artifact = Artifact("hya-api", "lib-hya_api", "libhya_api.rlib");
    const ORPHAN: Artifact = Artifact("hya-old-crate", "lib-hya_old_crate", "lib.rlib");
    const BACKEND_IT: Artifact = Artifact("hya-backend", "test-integration-test-it", "it");

    struct Unit<'a>(Artifact, Fingerprint<'a>);
    impl Artifact {
        fn source(self, path_hash: u64) -> Unit<'static> {
            Unit(self, SourcePath(path_hash))
        }

        fn linked<'a>(self, id: u64, deps: &'a [u64], features: &'a str, profile: u64) -> Unit<'a> {
            Unit(self, Linked(id, deps, features, profile))
        }
    }

    impl Unit<'_> {
        fn write(self, dir: &Path, hash: &str, bytes: usize, age_secs: u64) -> Result<PathBuf> {
            let Unit(Artifact(pkg, target, output), fingerprint) = self;
            write_unit(
                dir,
                pkg,
                hash,
                target,
                fingerprint,
                &[(output, bytes)],
                age_secs,
            )
        }
    }

    fn write_unit(
        profile: &Path,
        pkg: &str,
        hash: &str,
        unit_name: &str,
        fingerprint: Fingerprint<'_>,
        out_files: &[(&str, usize)],
        age_secs: u64,
    ) -> Result<PathBuf> {
        let unit_dir = profile.join("build").join(pkg).join(hash);
        let fp_dir = unit_dir.join("fingerprint");
        fs::create_dir_all(&fp_dir)?;
        let json = match fingerprint {
            SourcePath(path_hash) => format!(r#"{{"path":{path_hash},"deps":[]}}"#),
            Linked(id, deps, features, profile_hash) => {
                let fp_hash_file = fp_dir.join(unit_name);
                fs::write(&fp_hash_file, encode_u64_le_hex(id))?;
                set_age(&fp_hash_file, age_secs)?;
                let deps_json: Vec<_> = deps
                    .iter()
                    .map(|fp| format!(r#"[1,"dep",false,{fp}]"#))
                    .collect();
                let feat_escaped = serde_json::to_string(features)?;
                format!(
                    r#"{{"rustc":42,"profile":{profile_hash},"features":{feat_escaped},"path":1,"deps":[{}]}}"#,
                    deps_json.join(",")
                )
            }
        };
        let fp_json = fp_dir.join(format!("{unit_name}.json"));
        fs::write(&fp_json, json)?;
        set_age(&fp_json, age_secs)?;

        let out_dir = unit_dir.join("out");
        fs::create_dir_all(&out_dir)?;
        for (name, len) in out_files {
            write_sized(&out_dir.join(name), *len, age_secs)?;
        }
        Ok(unit_dir)
    }

    #[test]
    fn parses_cli_flags_and_rejects_conflicts() -> Result<()> {
        let default = parse_args(&[])?.context("expected options")?;
        assert_eq!(default, Options::default());

        let parsed = parse_args(&[
            "--dry-run".into(),
            "--target-dir".into(),
            "/tmp/t".into(),
            "--keep-hashes=2".into(),
            "--all-profiles".into(),
            "--keep-all-incremental".into(),
            "--include-legacy-deps".into(),
        ])?
        .context("expected options")?;
        assert!(parsed.dry_run);
        assert_eq!(parsed.target_dir, Some(PathBuf::from("/tmp/t")));
        assert_eq!(parsed.keep_hashes, 2);
        assert!(parsed.all_profiles);
        assert_eq!(parsed.incremental_policy, IncrementalPolicy::AllActive);
        assert_eq!(parsed.legacy_deps, LegacyDepsPolicy::Include);

        let csv = parse_args(&["--keep-incremental".into(), "hya-backend, xtask".into()])?
            .context("expected options")?;
        assert_eq!(
            csv.incremental_policy,
            IncrementalPolicy::Allowlist(["hya_backend".into(), "xtask".into()].into())
        );

        assert!(parse_args(&["--help".into()])?.is_none());
        assert!(parse_args(&["--keep-hashes".into(), "0".into()]).is_err());
        assert!(
            parse_args(&[
                "--keep-all-incremental".into(),
                "--prune-test-incremental".into()
            ])
            .is_err()
        );
        assert!(parse_args(&["--include-legacy-deps".into(), "--no-legacy-deps".into()]).is_err());

        // Composable GC flags + `--compact` preset & overrides.
        let composable = parse_args(&[
            "--drop-check-units".into(),
            "--drop-test-bins".into(),
            "--drop-non-dev".into(),
        ])?
        .context("expected options")?;
        assert!(composable.drop_check_units);
        assert!(composable.drop_test_bins);
        assert!(composable.drop_non_dev);
        assert!(!composable.compact);
        assert_eq!(
            composable.incremental_policy,
            IncrementalPolicy::PrimaryOnly
        );

        let compact = parse_args(&["--compact".into()])?.context("expected options")?;
        assert!(compact.compact);
        assert!(compact.drop_check_units);
        assert!(compact.drop_test_bins);
        assert!(compact.drop_non_dev);
        assert_eq!(
            compact.incremental_policy,
            IncrementalPolicy::CompactPrimary
        );

        // `--compact` respects `--keep-all-incremental` in either order.
        let compact_keep_all = parse_args(&["--compact".into(), "--keep-all-incremental".into()])?
            .context("expected options")?;
        assert!(compact_keep_all.compact);
        assert_eq!(
            compact_keep_all.incremental_policy,
            IncrementalPolicy::AllActive
        );
        let keep_all_compact = parse_args(&["--keep-all-incremental".into(), "--compact".into()])?
            .context("expected options")?;
        assert!(keep_all_compact.compact);
        assert_eq!(
            keep_all_compact.incremental_policy,
            IncrementalPolicy::AllActive
        );
        Ok(())
    }

    #[test]
    fn prunes_orphans_stale_hashes_preserves_active_units_and_check_builds() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let target = temp.path().join("target");
        let debug = target.join("debug");
        let meta = sample_metadata(&target);

        // Orphaned crate deleted in PR #143 + legacy build/<pkg>-<hash>/ dir.
        let orphan_pkg = Artifact("hya-engine", "lib-hya_engine", "libhya_engine.rlib")
            .source(10)
            .write(&debug, "aaaa1111bbbb2222", 4096, 100)?;
        let legacy_build_script = debug.join("build/rquickjs-sys-61eb813b6260fb00/out/gen.rs");
        write_sized(&legacy_build_script, 1024, 200)?;

        // Orphaned integration test inside active workspace crate (`counters`).
        let orphan_test = Artifact("hya-backend", "test-integration-test-counters", "counters")
            .source(100)
            .write(&debug, "cccc1111dddd2222", 2048, 50)?;

        // Active `hya-backend` with 3 `bin-hya` hashes (newest, mid, oldest) + 1 `lib-hya_backend`
        // + 1 `run-build-script` + 1 aborted dir.
        let hya_old = HYA
            .source(100)
            .write(&debug, "1111111111111111", 5000, 300)?;
        let hya_mid = HYA
            .source(100)
            .write(&debug, "2222222222222222", 5000, 200)?;
        let hya_new = HYA
            .source(100)
            .write(&debug, "3333333333333333", 5000, 10)?;
        let lib_active = write_unit(
            &debug,
            "hya-backend",
            "4444444444444444",
            "lib-hya_backend",
            SourcePath(100),
            &[("libhya_backend.rlib", 3000), ("libhya_backend.rmeta", 500)],
            120,
        )?;
        let bs_active = BUILD_SCRIPT
            .source(0)
            .write(&debug, "5555555555555555", 100, 120)?;
        let aborted = debug.join("build/hya-backend/6666666666666666");
        fs::create_dir_all(aborted.join("fingerprint"))?;
        write_sized(&aborted.join("out/partial.o"), 512, 150)?;

        // `serde_json`: full build (older) vs clippy/check rmeta-only (newer) — BOTH must survive!
        let serde_build = write_unit(
            &debug,
            "serde_json",
            "aaaa000000000001",
            "lib-serde_json",
            SourcePath(200),
            &[
                ("libserde_json-aaaa000000000001.rlib", 4000),
                ("libserde_json-aaaa000000000001.rmeta", 1000),
            ],
            60,
        )?;
        let serde_check = write_unit(
            &debug,
            "serde_json",
            "aaaa000000000002",
            "lib-serde_json",
            SourcePath(200),
            &[
                ("libserde_json-aaaa000000000002.rmeta", 1000),
                ("serde_json-aaaa000000000002.d", 100),
            ],
            5,
        )?;

        // Multi-version crate `syn` (2 active versions + 1 dead older version).
        let syn_dead_v1 = SYN
            .source(111)
            .write(&debug, "0000000000000001", 1500, 500)?;
        let syn_v2 = SYN
            .source(222)
            .write(&debug, "0000000000000002", 1500, 40)?;
        let syn_v3 = SYN
            .source(333)
            .write(&debug, "0000000000000003", 1500, 20)?;

        // Dry run first: nothing deleted, exact bytes reported.
        let dry_opts = Options {
            dry_run: true,
            target_dir: Some(target.clone()),
            keep_hashes: 1,
            ..Options::default()
        };
        let dry = prune_target(&meta, &dry_opts)?;
        assert!(orphan_pkg.exists());
        assert!(hya_old.exists());
        assert!(dry.orphaned_crates.items == 3); // hya-engine, rquickjs-sys-*, counters
        assert!(dry.stale_hashes.items == 4); // hya_old, hya_mid, aborted, syn_dead_v1
        assert_eq!(dry.after_bytes, dry.before_bytes - dry.total_freed_bytes());

        // Real run with keep_hashes = 2 first -> keeps hya_new + hya_mid, deletes hya_old.
        let keep2_opts = Options {
            dry_run: false,
            target_dir: Some(target.clone()),
            keep_hashes: 2,
            ..Options::default()
        };
        prune_target(&meta, &keep2_opts)?;
        assert!(!orphan_pkg.exists());
        assert!(!legacy_build_script.exists());
        assert!(!orphan_test.exists());
        assert!(!aborted.exists());
        assert!(!syn_dead_v1.exists());
        assert!(!hya_old.exists());
        assert!(hya_mid.exists());
        assert!(hya_new.exists());
        assert!(lib_active.exists());
        assert!(bs_active.exists());
        assert!(serde_build.exists());
        assert!(serde_check.exists());
        assert!(syn_v2.exists());
        assert!(syn_v3.exists());

        // Now keep_hashes = 1 deletes hya_mid and keeps hya_new.
        let keep1_opts = Options {
            dry_run: false,
            target_dir: Some(target),
            keep_hashes: 1,
            ..Options::default()
        };
        prune_target(&meta, &keep1_opts)?;
        assert!(!hya_mid.exists());
        assert!(hya_new.exists());
        Ok(())
    }

    #[test]
    fn incremental_policies_and_top_level_and_legacy_deps() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let target = temp.path().join("target");
        let debug = target.join("debug");
        let meta = sample_metadata(&target);

        // Make `build/` look like Cargo 1.100 with fresh mtime (age 10s).
        XTASK
            .source(1)
            .write(&debug, "eeeeeeeeeeeeeeee", 1000, 10)?;

        // Legacy `deps/` older than `build/` (age 500s) + `.fingerprint/` older than `build/`.
        let legacy_dep = debug.join("deps/libfoo-1234567890abcdef.rlib");
        write_sized(&legacy_dep, 2048, 500)?;
        let legacy_fp = debug.join(".fingerprint/foo-1234567890abcdef/lib-foo.json");
        write_sized(&legacy_fp, 128, 500)?;

        // Incremental dirs:
        // - orphaned (`hya_engine-...`)
        // - active primary (`hya_backend-...` x2)
        // - active test (`it-...`)
        // - active fixture (`hya_cli_driver_example-...`)
        let inc_orphan = debug.join("incremental/hya_engine-1aaa/s-1/dep-graph.bin");
        let inc_primary_old = debug.join("incremental/hya_backend-1old/s-1/dep-graph.bin");
        let inc_primary_new = debug.join("incremental/hya_backend-2new/s-1/dep-graph.bin");
        let inc_test = debug.join("incremental/it-3tst/s-1/dep-graph.bin");
        let inc_fixture = debug.join("incremental/hya_cli_driver_example-4fix/s-1/dep-graph.bin");
        write_sized(&inc_orphan, 1000, 100)?;
        write_sized(&inc_primary_old, 1000, 200)?;
        write_sized(&inc_primary_new, 1000, 10)?;
        write_sized(&inc_test, 1000, 10)?;
        write_sized(&inc_fixture, 1000, 10)?;

        // Top-level active vs orphaned files.
        let active_bin = debug.join("hya");
        let active_bin_d = debug.join("hya.d");
        let active_fixture_so = debug.join("libhya_cli_driver_example.so");
        let lockfile = debug.join(".cargo-lock");
        let orphan_bin = debug.join("hya-migration");
        let orphan_bin_d = debug.join("hya-migration.d");
        let orphan_lib = debug.join("libhya_engine.so");
        let active_example = debug.join("examples/libconformance_v3.so");
        let stale_hashed_example = debug.join("examples/libconformance_v3-ef667d212cc7414b.so");
        let orphan_example = debug.join("examples/libreplacement_tools.so");
        for p in [
            &active_bin,
            &active_bin_d,
            &active_fixture_so,
            &lockfile,
            &orphan_bin,
            &orphan_bin_d,
            &orphan_lib,
            &active_example,
            &stale_hashed_example,
            &orphan_example,
        ] {
            write_sized(p, 512, 20)?;
        }

        // First check `--keep-all-incremental` in dry-run: keeps `it` and fixture, prunes orphan + old primary.
        let keep_all_dry = prune_target(
            &meta,
            &Options {
                dry_run: true,
                target_dir: Some(target.clone()),
                incremental_policy: IncrementalPolicy::AllActive,
                ..Options::default()
            },
        )?;
        assert_eq!(keep_all_dry.incremental.items, 2); // hya_engine + hya_backend-1old

        // Run default policy live: prunes orphan, old primary, test (`it`), and fixture incremental;
        // prunes legacy deps/.fingerprint; prunes orphaned/hashed top-level & examples; preserves active artifacts.
        let report = prune_target(
            &meta,
            &Options {
                dry_run: false,
                target_dir: Some(target),
                ..Options::default()
            },
        )?;
        assert_eq!(report.incremental.items, 4);
        assert!(!inc_orphan.exists());
        assert!(!inc_primary_old.exists());
        assert!(inc_primary_new.exists());
        assert!(!inc_test.exists());
        assert!(!inc_fixture.exists());

        assert!(!legacy_dep.exists());
        assert!(!legacy_fp.exists());
        assert!(!debug.join("deps").exists());
        assert!(!debug.join(".fingerprint").exists());

        assert!(active_bin.exists());
        assert!(active_bin_d.exists());
        assert!(active_fixture_so.exists());
        assert!(lockfile.exists());
        assert!(active_example.exists());

        assert!(!orphan_bin.exists());
        assert!(!orphan_bin_d.exists());
        assert!(!orphan_lib.exists());
        assert!(!stale_hashed_example.exists());
        assert!(!orphan_example.exists());
        Ok(())
    }

    #[test]
    fn all_profiles_prunes_release_target_triple_and_flycheck() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let target = temp.path().join("target");
        let meta = sample_metadata(&target);

        let release_orphan =
            ORPHAN
                .source(1)
                .write(&target.join("release"), "1111222233334444", 1024, 50)?;
        let triple_orphan = ORPHAN.source(1).write(
            &target.join("x86_64-unknown-linux-gnu/debug"),
            "5555666677778888",
            2048,
            50,
        )?;
        let flycheck_file = target.join("flycheck0/stdout");
        write_sized(&flycheck_file, 512, 50)?;
        let xtask_scratch = target.join("xtask/hya-v2-descriptor.bin");
        write_sized(&xtask_scratch, 256, 50)?;

        // Default run (debug + dev-full only) leaves release, triple, and flycheck untouched.
        prune_target(
            &meta,
            &Options {
                dry_run: false,
                target_dir: Some(target.clone()),
                all_profiles: false,
                ..Options::default()
            },
        )?;
        assert!(release_orphan.exists());
        assert!(triple_orphan.exists());
        assert!(flycheck_file.exists());
        assert!(xtask_scratch.exists());

        // `--all-profiles` prunes them while leaving `target/xtask/` untouched.
        let report = prune_target(
            &meta,
            &Options {
                dry_run: false,
                target_dir: Some(target),
                all_profiles: true,
                ..Options::default()
            },
        )?;
        assert!(!release_orphan.exists());
        assert!(!triple_orphan.exists());
        assert!(!flycheck_file.exists());
        assert!(xtask_scratch.exists());
        assert_eq!(report.orphaned_crates.items, 2);
        assert_eq!(report.legacy.items, 1);
        Ok(())
    }

    #[test]
    fn legacy_deps_auto_preserves_newer_files_and_non_1100_layout() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let target = temp.path().join("target");
        let debug = target.join("debug");
        let meta = sample_metadata(&target);

        // Case 1: Pre-Cargo-1.100 layout (no build/<pkg>/<hash>/{fingerprint,out}) -> auto skips deps/.
        let dep_file = debug.join("deps/libserde-0123456789abcdef.rlib");
        write_sized(&dep_file, 2048, 500)?;
        prune_target(
            &meta,
            &Options {
                dry_run: false,
                target_dir: Some(target.clone()),
                ..Options::default()
            },
        )?;
        assert!(
            dep_file.exists(),
            "auto must not prune deps/ without Cargo 1.100 layout"
        );

        // Case 2: Cargo 1.100 layout present (age 100s), deps/ has one stale file (age 500s)
        // and one fresh file (age 5s) -> auto deletes only stale file and keeps fresh file.
        XTASK
            .source(1)
            .write(&debug, "1111222233334444", 1000, 100)?;
        let fresh_dep = debug.join("deps/libfresh-fedcba9876543210.rlib");
        write_sized(&fresh_dep, 1024, 5)?;

        let report = prune_target(
            &meta,
            &Options {
                dry_run: false,
                target_dir: Some(target.clone()),
                ..Options::default()
            },
        )?;
        assert!(!dep_file.exists());
        assert!(fresh_dep.exists());
        assert_eq!(report.legacy.items, 1);
        assert_eq!(report.legacy.bytes, 2048);

        // Case 3: `--keep-incremental` allowlist keeps only named crate.
        let inc_backend = debug.join("incremental/hya_backend-aaa1/s-1/f");
        let inc_xtask = debug.join("incremental/xtask-bbb2/s-1/f");
        write_sized(&inc_backend, 500, 10)?;
        write_sized(&inc_xtask, 500, 10)?;
        prune_target(
            &meta,
            &Options {
                dry_run: false,
                target_dir: Some(target),
                incremental_policy: IncrementalPolicy::Allowlist(["hya_backend".into()].into()),
                ..Options::default()
            },
        )?;
        assert!(inc_backend.exists());
        assert!(!inc_xtask.exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn hardlinked_orphans_are_not_double_counted() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let target = temp.path().join("target");
        let debug = target.join("debug");
        let meta = sample_metadata(&target);

        let unit = Artifact("hya-removed", "lib-hya_removed", "libhya_removed.so")
            .source(1)
            .write(&debug, "abcdef0123456789", 4096, 100)?;
        let out_so = unit.join("out/libhya_removed.so");
        let top_so = debug.join("libhya_removed.so");
        fs::hard_link(&out_so, &top_so)?;

        let dry = prune_target(
            &meta,
            &Options {
                dry_run: true,
                target_dir: Some(target.clone()),
                ..Options::default()
            },
        )?;
        let live = prune_target(
            &meta,
            &Options {
                dry_run: false,
                target_dir: Some(target),
                ..Options::default()
            },
        )?;
        assert_eq!(dry.before_bytes, live.before_bytes);
        assert_eq!(dry.total_freed_bytes(), live.total_freed_bytes());
        assert_eq!(live.after_bytes, 0);
        assert_eq!(live.before_bytes, live.total_freed_bytes());
        Ok(())
    }

    #[test]
    fn stale_root_detection_sweeps_superseded_graph_and_preserves_current_and_multifeature()
    -> Result<()> {
        let temp = tempfile::tempdir()?;
        let target = temp.path().join("target");
        let debug = target.join("debug");
        let meta = sample_metadata(&target);

        // Old `debug=0` dep graph (`profile = 111`):
        // stale `hya-api:test-integration-test-it` -> old `lib-hya_backend` -> old `serde_json`
        let old_serde =
            SERDE
                .linked(10, &[], "[]", 111)
                .write(&debug, "0000000000000001", 4096, 500)?;
        let old_backend_lib =
            BACKEND
                .linked(11, &[10], "[]", 111)
                .write(&debug, "0000000000000002", 8192, 500)?;
        let stale_api_it = Artifact("hya-api", "test-integration-test-it", "it")
            .linked(12, &[11], r#"["client"]"#, 112)
            .write(&debug, "0000000000000003", 2048, 490)?;

        // Current `line-tables-only` dep graph (`profile = 222`):
        // - `bin-hya` -> current `lib-hya_backend` -> current `lib-hya_api` (`["client"]`) + current `serde_json`
        // - `hya-backend:test-integration-test-it` -> current `lib-hya_backend`
        // - Coexisting feature build of `lib-hya_api` (`[]`) for `hya-api:test-lib-hya_api`
        let new_serde =
            SERDE
                .linked(20, &[], "[]", 222)
                .write(&debug, "1111111111111111", 4096, 20)?;
        let new_api_client = API.linked(21, &[20], r#"["client"]"#, 222).write(
            &debug,
            "1111111111111112",
            2048,
            25,
        )?;
        let new_api_default =
            API.linked(22, &[20], "[]", 222)
                .write(&debug, "1111111111111113", 2048, 15)?;
        let new_backend_lib =
            BACKEND
                .linked(23, &[20, 21], "[]", 222)
                .write(&debug, "1111111111111114", 8192, 20)?;
        let new_bin_hya =
            HYA.linked(24, &[21, 23], "[]", 222)
                .write(&debug, "1111111111111115", 4096, 15)?;
        let new_backend_it = BACKEND_IT.linked(25, &[21, 23], "[]", 223).write(
            &debug,
            "1111111111111116",
            2048,
            10,
        )?;
        let new_api_unit_test = Artifact("hya-api", "test-lib-hya_api", "hya_api")
            .linked(26, &[22], "[]", 223)
            .write(&debug, "1111111111111117", 1024, 10)?;

        let report = prune_target(
            &meta,
            &Options {
                dry_run: false,
                target_dir: Some(target),
                ..Options::default()
            },
        )?;

        // Entire superseded graph swept in default mode!
        assert!(!stale_api_it.exists());
        assert!(!old_backend_lib.exists());
        assert!(!old_serde.exists());
        assert_eq!(report.stale_hashes.items, 3);

        // Current graph AND coexisting feature build both survive!
        assert!(new_serde.exists());
        assert!(new_api_client.exists());
        assert!(new_api_default.exists());
        assert!(new_backend_lib.exists());
        assert!(new_bin_hya.exists());
        assert!(new_backend_it.exists());
        assert!(new_api_unit_test.exists());
        Ok(())
    }

    #[test]
    fn drop_check_units_and_drop_test_bins_keep_prod_cache_hot() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let target = temp.path().join("target");
        let debug = target.join("debug");
        let meta = sample_metadata(&target);

        // Prod build graph: bin-hya + lib-hya_backend + run-build-script + serde_json
        let serde_build =
            SERDE
                .linked(100, &[], "[]", 200)
                .write(&debug, "aaaa000000000001", 4096, 30)?;
        let bs_build =
            BUILD_SCRIPT
                .linked(101, &[], "", 0)
                .write(&debug, "aaaa000000000002", 128, 30)?;
        let backend_lib = BACKEND.linked(102, &[100, 101], "[]", 200).write(
            &debug,
            "aaaa000000000003",
            8192,
            25,
        )?;
        let bin_hya =
            HYA.linked(103, &[101, 102], "[]", 200)
                .write(&debug, "aaaa000000000004", 4096, 20)?;
        let test_it = BACKEND_IT.linked(104, &[101, 102], "[]", 201).write(
            &debug,
            "aaaa000000000005",
            4096,
            15,
        )?;

        // Check/clippy graph (newer mtime!): separate `.rmeta`-only units + clippy-only build-script.
        let serde_check = write_unit(
            &debug,
            "serde_json",
            "bbbb000000000001",
            "lib-serde_json",
            Linked(200, &[], "[]", 300),
            &[("libserde_json.rmeta", 1024), ("serde_json.d", 64)],
            5,
        )?;
        let bs_check =
            BUILD_SCRIPT
                .linked(201, &[], "", 0)
                .write(&debug, "bbbb000000000002", 128, 5)?;
        let backend_lib_check = Artifact("hya-backend", "lib-hya_backend", "libhya_backend.rmeta")
            .linked(202, &[200, 201], "[]", 300)
            .write(&debug, "bbbb000000000003", 1024, 5)?;

        // Incremental dirs for `hya_backend`: older codegen lib session (with `.o` + `metadata.rmeta`)
        // vs newer clippy session (no `.o`).
        let inc_codegen_o = debug.join("incremental/hya_backend-code1/s-1/cgu.o");
        let inc_codegen_rmeta = debug.join("incremental/hya_backend-code1/s-1/metadata.rmeta");
        let inc_codegen_wp = debug.join("incremental/hya_backend-code1/s-1/work-products.bin");
        let inc_check_dg = debug.join("incremental/hya_backend-clip2/s-1/dep-graph.bin");
        let inc_check_wp = debug.join("incremental/hya_backend-clip2/s-1/work-products.bin");
        write_sized(&inc_codegen_o, 2048, 30)?;
        write_sized(&inc_codegen_rmeta, 512, 30)?;
        write_sized(&inc_codegen_wp, 256, 30)?;
        write_sized(&inc_check_dg, 4096, 5)?;
        write_sized(&inc_check_wp, 51, 5)?;

        // Default run preserves BOTH build/test AND check/clippy units AND BOTH incremental modes.
        prune_target(
            &meta,
            &Options {
                dry_run: false,
                target_dir: Some(target.clone()),
                ..Options::default()
            },
        )?;
        assert!(serde_build.exists());
        assert!(serde_check.exists());
        assert!(bs_build.exists());
        assert!(bs_check.exists());
        assert!(test_it.exists());
        assert!(inc_codegen_o.exists());
        assert!(inc_check_dg.exists());

        // `--drop-check-units` drops check units, clippy-only build-script, and check incremental dir,
        // while keeping build, test, and codegen incremental 100% warm.
        prune_target(
            &meta,
            &Options {
                dry_run: false,
                target_dir: Some(target.clone()),
                drop_check_units: true,
                ..Options::default()
            },
        )?;
        assert!(!serde_check.exists());
        assert!(!bs_check.exists());
        assert!(!backend_lib_check.exists());
        assert!(!inc_check_dg.exists());
        assert!(serde_build.exists());
        assert!(bs_build.exists());
        assert!(backend_lib.exists());
        assert!(bin_hya.exists());
        assert!(test_it.exists());
        assert!(inc_codegen_o.exists());

        // `--drop-test-bins` drops test harness roots while keeping `lib-hya_backend`, `bin-hya`, and prod deps.
        prune_target(
            &meta,
            &Options {
                dry_run: false,
                target_dir: Some(target),
                drop_test_bins: true,
                ..Options::default()
            },
        )?;
        assert!(!test_it.exists());
        assert!(bin_hya.exists());
        assert!(backend_lib.exists());
        assert!(serde_build.exists());
        assert!(bs_build.exists());
        Ok(())
    }

    #[test]
    fn drop_non_dev_and_compact_reclaim_profiles_and_trim_incremental() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let target = temp.path().join("target");
        let debug = target.join("debug");
        let meta = sample_metadata(&target);

        // Non-dev profiles + flycheck + protected `target/xtask/`.
        HYA.source(1)
            .write(&target.join("release"), "1111111111111111", 4096, 50)?;
        HYA.source(1)
            .write(&target.join("dev-full"), "2222222222222222", 4096, 50)?;
        HYA.source(1).write(
            &target.join("x86_64-unknown-linux-gnu/release"),
            "3333333333333333",
            4096,
            50,
        )?;
        write_sized(&target.join("flycheck0/stdout"), 512, 50)?;
        let xtask_scratch = target.join("xtask/descriptor.bin");
        write_sized(&xtask_scratch, 256, 50)?;

        // Dev build units: primary `bin-hya` + `lib-hya_backend` + `lib-hya_api` + `bin-xtask`,
        // plus secondary `bin-hya-abi-v3-conformance`, `example-conformance_v3`, `test-integration-test-it`,
        // and fixture `hya-cli-driver-example`.
        let api_lib = API.linked(10, &[], r#"["client"]"#, 200).write(
            &debug,
            "aaaa000000000001",
            2048,
            20,
        )?;
        let backend_lib =
            BACKEND
                .linked(11, &[10], "[]", 200)
                .write(&debug, "aaaa000000000002", 8192, 20)?;
        let bin_hya =
            HYA.linked(12, &[10, 11], "[]", 200)
                .write(&debug, "aaaa000000000003", 4096, 15)?;
        let bin_conformance = Artifact(
            "hya-backend",
            "bin-hya-abi-v3-conformance",
            "hya-abi-v3-conformance",
        )
        .linked(13, &[10, 11], "[]", 200)
        .write(&debug, "aaaa000000000004", 2048, 15)?;
        let example_v3 = Artifact(
            "hya-backend",
            "example-conformance_v3",
            "libconformance_v3.so",
        )
        .linked(14, &[11], "[]", 200)
        .write(&debug, "aaaa000000000005", 2048, 15)?;
        let fixture_lib = Artifact(
            "hya-cli-driver-example",
            "lib-hya_cli_driver_example",
            "libhya_cli_driver_example.so",
        )
        .linked(15, &[], "[]", 200)
        .write(&debug, "aaaa000000000006", 2048, 15)?;
        let bin_xtask =
            XTASK
                .linked(16, &[], "[]", 200)
                .write(&debug, "aaaa000000000007", 2048, 15)?;

        // Incremental caches for `hya_backend`, `hya`, `xtask`, and `hya_api`.
        let inc_hb = debug.join("incremental/hya_backend-1111/s-1/cgu.o");
        let inc_hya = debug.join("incremental/hya-2222/s-1/cgu.o");
        let inc_xtask = debug.join("incremental/xtask-3333/s-1/cgu.o");
        let inc_api = debug.join("incremental/hya_api-4444/s-1/cgu.o");
        for p in [&inc_hb, &inc_hya, &inc_xtask, &inc_api] {
            write_sized(p, 1024, 10)?;
        }

        let compact_opts = parse_args(&[
            "--compact".into(),
            "--target-dir".into(),
            target.to_string_lossy().into_owned(),
        ])?
        .context("expected options")?;
        let report = prune_target(&meta, &compact_opts)?;

        // All non-dev profiles deleted completely; `target/xtask/` and `target/debug/` preserved.
        assert!(!target.join("release").exists());
        assert!(!target.join("dev-full").exists());
        assert!(!target.join("x86_64-unknown-linux-gnu").exists());
        assert!(!target.join("flycheck0").exists());
        assert_eq!(report.non_dev_profiles.items, 4);
        assert!(xtask_scratch.exists());
        assert!(debug.exists());

        // Primary core build roots + transitive deps survive; secondary/example/fixture swept.
        assert!(bin_hya.exists());
        assert!(backend_lib.exists());
        assert!(api_lib.exists());
        assert!(bin_xtask.exists());
        assert!(!bin_conformance.exists());
        assert!(!example_v3.exists());
        assert!(!fixture_lib.exists());

        // Incremental trimmed down to primary edited crates (`hya_backend`, `hya`, `xtask`).
        assert!(inc_hb.exists());
        assert!(inc_hya.exists());
        assert!(inc_xtask.exists());
        assert!(!inc_api.exists());
        Ok(())
    }

    #[test]
    fn prunes_stale_top_level_rlib_and_dwo_without_harming_active_bins() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let target = temp.path().join("target");
        let debug = target.join("debug");
        let meta = sample_metadata(&target);

        let backend_lib = Artifact(
            "hya-backend",
            "lib-hya_backend",
            "libhya_backend-1111111111111111.rlib",
        )
        .source(1)
        .write(&debug, "1111111111111111", 4096, 10)?;
        let bin_hya_unit = HYA.source(1).write(&debug, "2222222222222222", 4096, 10)?;
        let bin_xtask_unit = XTASK
            .source(1)
            .write(&debug, "3333333333333333", 2048, 10)?;

        // Active `hya` hardlinked on Unix, `xtask` non-hardlinked copy (older mtime!) — BOTH must survive!
        let top_hya = debug.join("hya");
        #[cfg(unix)]
        fs::hard_link(bin_hya_unit.join("out/hya"), &top_hya)?;
        #[cfg(not(unix))]
        write_sized(&top_hya, 4096, 10)?;
        let top_xtask = debug.join("xtask");
        write_sized(&top_xtask, 2048, 200)?;

        // Stale un-hardlinked top-level `libhya_backend.rlib` + `.d` older than active `build/` unit.
        let stale_rlib = debug.join("libhya_backend.rlib");
        let stale_rlib_d = debug.join("libhya_backend.d");
        write_sized(&stale_rlib, 8192, 500)?;
        write_sized(&stale_rlib_d, 128, 500)?;

        // Stale split-debuginfo `.rcgu.dwo` under `examples/` referencing a gone build hash.
        let stale_dwo =
            debug.join("examples/native_v3-ef667d212cc7414b.014q327xng4h.19xp2oz.rcgu.dwo");
        write_sized(&stale_dwo, 512, 500)?;

        // Keep `backend_lib` / `bin_xtask_unit` referenced so warnings don't trigger.
        assert!(backend_lib.exists() && bin_hya_unit.exists() && bin_xtask_unit.exists());

        prune_target(
            &meta,
            &Options {
                dry_run: false,
                target_dir: Some(target),
                ..Options::default()
            },
        )?;

        assert!(top_hya.exists(), "active hardlinked hya must survive");
        assert!(
            top_xtask.exists(),
            "active non-hardlinked xtask must survive"
        );
        assert!(
            !stale_rlib.exists(),
            "stale top-level libhya_backend.rlib should be pruned"
        );
        assert!(
            !stale_rlib_d.exists(),
            "stale top-level libhya_backend.d should be pruned"
        );
        assert!(
            !stale_dwo.exists(),
            "stale .rcgu.dwo in examples/ should be pruned"
        );
        Ok(())
    }

    #[test]
    fn drop_test_bins_distinguishes_lib_and_bin_vs_test_incremental_dirs() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let target = temp.path().join("target");
        let debug = target.join("debug");
        let meta = sample_metadata(&target);

        // Active build unit + an empty aborted build dir (`out/` with zero files, no `fingerprint/`).
        let active_lib = BACKEND
            .source(1)
            .write(&debug, "628a78485805259a", 4096, 20)?;
        let empty_build_dir = debug.join("build/hya-backend/c378b8d5ceed56fd");
        fs::create_dir_all(empty_build_dir.join("out"))?;

        // `hya_backend` (pure lib):
        // - older codegen lib incremental dir (`metadata.rmeta` + `.o` + `work-products.bin`, age 60s)
        // - newer unit-test incremental dir (`.o` + `work-products.bin`, NO `metadata.rmeta`, age 5s)
        let lib_inc_o = debug.join("incremental/hya_backend-lib01/s-1/cgu.o");
        let lib_inc_rmeta = debug.join("incremental/hya_backend-lib01/s-1/metadata.rmeta");
        let lib_inc_wp = debug.join("incremental/hya_backend-lib01/s-1/work-products.bin");
        write_sized(&lib_inc_o, 2048, 60)?;
        write_sized(&lib_inc_rmeta, 512, 60)?;
        write_sized(&lib_inc_wp, 256, 60)?;

        let test_lib_inc_o = debug.join("incremental/hya_backend-tst02/s-1/cgu.o");
        let test_lib_inc_wp = debug.join("incremental/hya_backend-tst02/s-1/work-products.bin");
        write_sized(&test_lib_inc_o, 4096, 5)?;
        write_sized(&test_lib_inc_wp, 256, 5)?;

        // `xtask` (bin):
        // - older codegen bin incremental dir (`.o` without test harness symbol, age 60s)
        // - newer unit-test bin incremental dir (`.o` referencing `test_main_env_args`, age 5s)
        let bin_inc_o = debug.join("incremental/xtask-bin01/s-1/cgu.o");
        let bin_inc_wp = debug.join("incremental/xtask-bin01/s-1/work-products.bin");
        write_sized(&bin_inc_o, 1024, 60)?;
        write_sized(&bin_inc_wp, 256, 60)?;

        let test_bin_inc_o = debug.join("incremental/xtask-tst02/s-1/cgu.o");
        let test_bin_inc_wp = debug.join("incremental/xtask-tst02/s-1/work-products.bin");
        if let Some(parent) = test_bin_inc_o.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(
            &test_bin_inc_o,
            b"\x7fELF..._RNvCsfwulM1hmVM9_4test18test_main_env_args...",
        )?;
        set_age(&test_bin_inc_o, 5)?;
        write_sized(&test_bin_inc_wp, 256, 5)?;

        // Default run: sweeps empty aborted dir, keeps BOTH lib/bin AND unit-test incremental dirs
        // (newer unit-test incremental dir must NOT evict older lib/bin incremental dir!).
        prune_target(
            &meta,
            &Options {
                dry_run: false,
                target_dir: Some(target.clone()),
                ..Options::default()
            },
        )?;
        assert!(active_lib.exists());
        assert!(
            !empty_build_dir.exists(),
            "empty build/<pkg>/<hash>/out/ without fingerprint/ must be pruned"
        );
        assert!(lib_inc_o.exists());
        assert!(test_lib_inc_o.exists());
        assert!(bin_inc_o.exists());
        assert!(test_bin_inc_o.exists());

        // `--drop-test-bins` (and `--compact`): drops unit-test incremental dirs for BOTH `lib` and
        // `bin` crates while preserving the primary `lib`/`bin` codegen incremental dirs!
        prune_target(
            &meta,
            &Options {
                dry_run: false,
                target_dir: Some(target),
                drop_test_bins: true,
                ..Options::default()
            },
        )?;
        assert!(
            lib_inc_o.exists(),
            "lib-hya_backend incremental must survive"
        );
        assert!(
            !test_lib_inc_o.exists(),
            "test-lib-hya_backend incremental must be pruned under --drop-test-bins"
        );
        assert!(bin_inc_o.exists(), "bin-xtask incremental must survive");
        assert!(
            !test_bin_inc_o.exists(),
            "test-bin-xtask incremental must be pruned under --drop-test-bins"
        );
        Ok(())
    }
}
