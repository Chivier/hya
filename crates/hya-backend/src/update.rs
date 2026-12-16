//! `hya update`, `hya update --rollback`, `hya update --check`, `hya update-preflight`,
//! and detached restart helper: immutable release staging, Sigstore verification, lock-free
//! bundle preflight, `UpdateFreeze`/`UpdateThaw`, staged canary Tier 2 handoff, and
//! zero-downtime reverse rollback.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{ErrorKind, Write as _};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command as StdCommand, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail, ensure};
use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use sigstore_types::{Bundle, SignatureContent};
use tempfile::NamedTempFile;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{UnixListener, UnixStream};
use tokio::process::Command;

use crate::app::bundle_registry::{
    BundleInstallCandidate, BundleInstallProvenance, BundleRegistry, LoadedBundleRegistrySnapshot,
    RollbackApplyOutcome, StagedNativeAbi, UpdateRegistryRollback,
};
use crate::bundle::{PreparedRuntimeKind, TrustTier};
use crate::bundle_tooling::admin;
use crate::bundle_tooling::registry::{
    ArtifactTarget, RegistryConfig, SelectedBundle, find_bundle, select as select_bundle,
    source_build::BuildOptions, stage_native_replacement,
};
use crate::bundle_trust::{BundleVerifier, OfficialPolicy};
use crate::cli_args::{
    DetachedRestartArgs, ReleaseInstallArgs, UpdateBundlesMode, UpdatePreflightArgs,
};
use crate::install_layout::{
    self, COMPLETE_MARKER, LEASE_FILE, RELEASE_MANIFEST_FILE, ReleaseManifest, STAGING_PREFIX,
};

const INSTALLER: &str = include_str!("../../../scripts/hya-install.sh");
const PROCEED: u8 = 1;
const STAGE_PREFIX: &str = ".hya-update-stage.";
const SWAP_LIST: &str = "swap.list";
const REPO: &str = "https://github.com/chrono-foundry/hya";
const LAST_ROLLBACK_FILE: &str = "lib/hya/.last-registry-rollback.json";
const UPDATE_FREEZE_TTL_SECS: u64 = 60;
const CONTROL_FRAME_MAX_BYTES: usize = 4 * 1024 * 1024;
const HYA_TOOL_OWNER_ENV: &str = "HYA_TOOL_OWNER";

// ---------------------------------------------------------------------------
// Progress & Check Output
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct UpdateProgressLine<'a> {
    phase: &'a str,
    percent: u32,
    version: &'a str,
    detail: &'a str,
    done: bool,
    error: Option<&'a str>,
}

struct ProgressEmitter {
    json_progress: bool,
    version: String,
}

impl ProgressEmitter {
    fn new(json_progress: bool, version: impl Into<String>) -> Self {
        Self {
            json_progress,
            version: version.into(),
        }
    }

    fn set_version(&mut self, version: impl Into<String>) {
        self.version = version.into();
    }

    fn emit(&self, phase: &str, percent: u32, detail: &str, done: bool, error: Option<&str>) {
        if !self.json_progress {
            return;
        }
        let line = UpdateProgressLine {
            phase,
            percent: percent.min(100),
            version: &self.version,
            detail,
            done,
            error,
        };
        if let Ok(text) = serde_json::to_string(&line) {
            println!("{text}");
            let _ = std::io::stdout().flush();
        }
    }
}

#[derive(Serialize)]
struct CheckUpdateReport {
    current_version: String,
    target_version: String,
    update_available: bool,
    online_handoff: bool,
    rollback_available: bool,
    previous_version: Option<String>,
    bundles_summary: String,
    manifest: Option<ReleaseManifest>,
}

// ---------------------------------------------------------------------------
// Legacy Interrupted-Swap Recovery (Pre-Immutable Installs)
// ---------------------------------------------------------------------------

#[cfg(test)]
fn exists_kind(p: &Path, dir: bool) -> Result<bool> {
    match fs::symlink_metadata(p) {
        Ok(m) if m.is_dir() == dir => Ok(true),
        Ok(_) => bail!(
            "expected a {} at {}",
            if dir { "directory" } else { "file" },
            p.display()
        ),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

fn resolve_install_prefix(exe: &Path) -> Result<PathBuf> {
    install_layout::resolve_install_prefix(exe)
}

struct ReleaseSwap {
    prefix: PathBuf,
    dir: PathBuf,
    _lock: File,
    swaps: Vec<(PathBuf, bool, bool)>,
    clean_up: bool,
}

impl Drop for ReleaseSwap {
    fn drop(&mut self) {
        if let Err(e) = self.restore() {
            eprintln!("hya update: {e:#}");
        }
        if self.clean_up
            && let Err(e) = fs::remove_dir_all(&self.dir)
        {
            eprintln!("hya update: remove {}: {e}", self.dir.display());
        }
    }
}

impl ReleaseSwap {
    fn clean_up(&mut self) -> Result<()> {
        self.clean_up = false;
        Ok(fs::remove_dir_all(&self.dir)?)
    }
    #[cfg(test)]
    fn swap_one(&mut self, rel: PathBuf, has: bool) -> Result<()> {
        let (live, inc, bak) = (
            self.prefix.join(&rel),
            self.dir.join(&rel),
            self.dir.join("previous").join(&rel),
        );
        if let Some(p) = bak.parent() {
            fs::create_dir_all(p)?;
        }
        if has {
            if rel.starts_with("bin") {
                fs::hard_link(&live, &bak)?;
            } else {
                fs::rename(&live, &bak)?;
            }
        }
        let i = self.swaps.len();
        self.swaps.push((rel, has, false));
        fs::rename(&inc, &live)?;
        self.swaps[i].2 = true;
        Ok(())
    }
    #[cfg(test)]
    fn swap(&mut self) -> Result<()> {
        let (prefix, stage) = (self.prefix.clone(), self.dir.clone());
        if !exists_kind(&prefix.join("bin"), true)? {
            fs::create_dir_all(prefix.join("bin"))?;
        }
        let mut names = Vec::new();
        for ent in fs::read_dir(stage.join("bin"))? {
            let ent = ent?;
            ensure!(
                !fs::symlink_metadata(ent.path())?.is_dir(),
                "unexpected directory in staged bin"
            );
            names.push(ent.file_name());
        }
        names.sort_unstable();
        let mut rels = Vec::new();
        for name in names {
            let rel = PathBuf::from("bin").join(name);
            let has = exists_kind(&prefix.join(&rel), false)?;
            rels.push((rel, has));
        }
        for tree in ["lib/hya", "bundles"] {
            let (live, inc) = (prefix.join(tree), stage.join(tree));
            let has = exists_kind(&live, true)?;
            if tree == "bundles" && !has && !inc.is_dir() {
                continue;
            }
            fs::create_dir_all(&inc)?;
            if has {
                for ent in fs::read_dir(&live)? {
                    let ent = ent?;
                    let n = ent.file_name();
                    if tree == "bundles"
                        && n.to_str()
                            .is_some_and(|s| s.starts_with("hya-") && s.ends_with(".hyabundle"))
                    {
                        continue;
                    }
                    let dst = inc.join(n);
                    if fs::symlink_metadata(&dst).is_ok() {
                        continue;
                    }
                    let st = StdCommand::new("cp")
                        .arg("-a")
                        .arg(ent.path())
                        .arg(&dst)
                        .status()?;
                    ensure!(
                        st.success(),
                        "copy {}: cp failed ({st})",
                        ent.path().display()
                    );
                }
            }
            if tree == "lib/hya" {
                fs::create_dir_all(prefix.join("lib"))?;
            }
            rels.push((PathBuf::from(tree), has));
        }
        let mut list = Vec::new();
        for (rel, _) in &rels {
            list.extend_from_slice(rel.as_os_str().as_bytes());
            list.push(b'\n');
        }
        let mut f = File::create(stage.join(SWAP_LIST))?;
        f.write_all(&list)?;
        f.sync_all()?;
        for (rel, has) in rels {
            self.swap_one(rel, has)?;
        }
        Ok(())
    }
    fn restore(&mut self) -> Result<()> {
        let mut errs = Vec::new();
        for (rel, bak, act) in self.swaps.drain(..).rev() {
            let live = self.prefix.join(&rel);
            let inc = self.dir.join(&rel);
            if act {
                let restage = if bak && rel.starts_with("bin") {
                    fs::hard_link(&live, &inc)
                } else {
                    fs::rename(&live, &inc)
                };
                if let Err(e) = restage {
                    errs.push(e.to_string());
                    continue;
                }
            }
            if bak && let Err(e) = fs::rename(self.dir.join("previous").join(&rel), &live) {
                errs.push(e.to_string());
            }
        }
        if errs.is_empty() {
            return Ok(());
        }
        self.clean_up = false;
        bail!(
            "{}; backup retained at {}",
            errs.join("; "),
            self.dir.display()
        );
    }
    fn rollback(mut self) -> Result<()> {
        self.restore()?;
        self.clean_up()
    }
}

/// Settle a legacy `.hya-update-stage.*` directory left by a pre-immutable updater crash.
fn recover(prefix: &Path, dir: PathBuf, lock: &File) -> Result<()> {
    let list = match fs::read(dir.join(SWAP_LIST)) {
        Ok(l) => l,
        Err(e) if e.kind() == ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e.into()),
    };
    let present = |p: PathBuf| match fs::symlink_metadata(p) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    };
    let mut swaps = Vec::new();
    for rel in list.split(|&b| b == b'\n').filter(|r| !r.is_empty()) {
        let rel = PathBuf::from(OsString::from_vec(rel.to_vec()));
        let act = !present(dir.join(&rel))?;
        let bak = present(dir.join("previous").join(&rel))?;
        swaps.push((rel, bak, act));
    }
    if swaps.iter().all(|s| s.2) {
        swaps.clear();
    }
    ReleaseSwap {
        prefix: prefix.to_path_buf(),
        dir,
        _lock: lock.try_clone()?,
        swaps,
        clean_up: true,
    }
    .rollback()
}

// ---------------------------------------------------------------------------
// Release Origin, SHA256SUMS & release-manifest.json Verification
// ---------------------------------------------------------------------------

fn opentui_lib_rel(target: &str) -> Option<&'static str> {
    match target {
        "x86_64-unknown-linux-gnu" => {
            Some("lib/hya/tui/node_modules/@opentui/core-linux-x64/libopentui.so")
        }
        "aarch64-unknown-linux-gnu" => {
            Some("lib/hya/tui/node_modules/@opentui/core-linux-arm64/libopentui.so")
        }
        "aarch64-apple-darwin" => {
            Some("lib/hya/tui/node_modules/@opentui/core-darwin-arm64/libopentui.dylib")
        }
        _ => None,
    }
}

fn opentui_pkg_info(target: &str) -> Option<(&'static str, &'static str)> {
    match target {
        "x86_64-unknown-linux-gnu" => Some(("core-linux-x64", "libopentui.so")),
        "aarch64-unknown-linux-gnu" => Some(("core-linux-arm64", "libopentui.so")),
        "aarch64-apple-darwin" => Some(("core-darwin-arm64", "libopentui.dylib")),
        _ => None,
    }
}

struct VerifiedRelease {
    version: String,
    sums: NamedTempFile,
    manifest: Option<ReleaseManifest>,
}

fn releases_origin() -> String {
    let var = |k| std::env::var(k).ok().filter(|v| !v.is_empty());
    var("HYA_RELEASES_URL")
        .unwrap_or_else(|| {
            let repo = var("HYA_REPO");
            format!(
                "https://github.com/{}/releases",
                repo.as_deref().unwrap_or("chrono-foundry/hya")
            )
        })
        .trim_end_matches('/')
        .to_owned()
}

/// Fetches and verifies `SHA256SUMS` (plus optional `release-manifest.json`) from the official
/// origin using keyless Sigstore Rekor v2 bundles under `OfficialPolicy`. Returns `Ok(None)` when
/// a custom mirror (`HYA_RELEASES_URL` / `HYA_REPO`) is configured.
async fn official_sums(version: &OsStr) -> Result<Option<VerifiedRelease>> {
    let releases = releases_origin();
    if releases != format!("{REPO}/releases") {
        return Ok(None);
    }
    let version = version
        .to_str()
        .context("HYA_VERSION must be valid UTF-8 for official releases")?;
    let version = version.strip_prefix('v').unwrap_or(version);
    let version = (!version.is_empty()).then_some(version);
    let base_url = match version {
        Some(v) => format!("{REPO}/releases/download/v{v}"),
        None => format!("{REPO}/releases/latest/download"),
    };
    let url = format!("{base_url}/SHA256SUMS");
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .build()?;
    let sums = http
        .get(&url)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .with_context(|| format!("fetch {url}"))?
        .bytes()
        .await?;
    let res = http.get(format!("{url}.sigstore.json")).send().await?;
    if res.status() == reqwest::StatusCode::NOT_FOUND {
        bail!(
            "{url} has no Sigstore signature; hya update installs only signed releases. \
             Install this release with: curl -fsSL https://get.hyagent.ai/install.sh | sh{}",
            version
                .map(|v| format!(" -s -- --version {v}"))
                .unwrap_or_default()
        );
    }
    let bundle = res.error_for_status()?.text().await?;
    let (verifier, _) = crate::app::bundle_registry::cached_bundle_verifier()?;
    let tag = verify_sums(&verifier, Sha256::digest(&sums).into(), &bundle, version)
        .with_context(|| format!("verify {url}"))?;

    // Optionally fetch and verify `release-manifest.json` for this exact signed tag.
    let manifest_url = format!("{REPO}/releases/download/{tag}/{RELEASE_MANIFEST_FILE}");
    let manifest = match http.get(&manifest_url).send().await {
        Ok(resp) if resp.status() == reqwest::StatusCode::NOT_FOUND => None,
        Ok(resp) => {
            let bytes = resp
                .error_for_status()
                .with_context(|| format!("fetch {manifest_url}"))?
                .bytes()
                .await?;
            let sig_url = format!("{manifest_url}.sigstore.json");
            let sig_res = http.get(&sig_url).send().await?;
            ensure!(
                sig_res.status() != reqwest::StatusCode::NOT_FOUND,
                "{manifest_url} has no Sigstore signature ({sig_url})"
            );
            let sig_bundle = sig_res.error_for_status()?.text().await?;
            let ver_no_v = tag.strip_prefix('v').unwrap_or(&tag);
            verify_manifest_blob(
                &verifier,
                Sha256::digest(&bytes).into(),
                &sig_bundle,
                Some(ver_no_v),
            )
            .with_context(|| format!("verify {manifest_url}"))?;
            let parsed: ReleaseManifest =
                serde_json::from_slice(&bytes).with_context(|| format!("parse {manifest_url}"))?;
            Some(parsed)
        }
        Err(_) => None,
    };

    let mut f = NamedTempFile::new()?;
    f.write_all(&sums)?;
    Ok(Some(VerifiedRelease {
        version: tag,
        sums: f,
        manifest,
    }))
}

fn verify_signed_release_blob(
    verifier: &BundleVerifier,
    label: &str,
    sha: [u8; 32],
    bundle: &str,
    version: Option<&str>,
) -> Result<String> {
    let bundle =
        Bundle::from_json(bundle).with_context(|| format!("parse {label} Sigstore bundle"))?;
    ensure!(
        matches!(bundle.content, SignatureContent::MessageSignature(_)),
        "{label} requires a cosign sign-blob messageSignature; DSSE attestations are rejected"
    );
    let policy = OfficialPolicy::new([REPO], format!("{REPO}/.github/workflows/release.yml"));
    let signed = verifier.verify_bundle(sha, &bundle, &policy)?;
    let tag = signed
        .extensions
        .source_repository_ref
        .as_deref()
        .and_then(|r| r.strip_prefix("refs/tags/"))
        .with_context(|| format!("{label} signature is missing a release tag"))?;
    if let Some(v) = version {
        ensure!(
            tag.strip_prefix('v') == Some(v),
            "{label} is signed for refs/tags/{tag}, not refs/tags/v{v}"
        );
    } else {
        let version = tag
            .strip_prefix('v')
            .with_context(|| format!("invalid signed release tag {tag}: expected v<version>"))?;
        let signed_version = Version::parse(version)
            .with_context(|| format!("invalid semantic version in signed release tag {tag}"))?;
        let current = Version::parse(env!("CARGO_PKG_VERSION"))?;
        ensure!(
            !signed_version.cmp_precedence(&current).is_lt(),
            "signed release {signed_version} is older than running hya {current}; \
             pass --version {signed_version} to downgrade intentionally"
        );
    }
    Ok(tag.to_owned())
}

fn verify_sums(
    verifier: &BundleVerifier,
    sha: [u8; 32],
    bundle: &str,
    version: Option<&str>,
) -> Result<String> {
    verify_signed_release_blob(verifier, "SHA256SUMS", sha, bundle, version)
}

fn verify_manifest_blob(
    verifier: &BundleVerifier,
    sha: [u8; 32],
    bundle: &str,
    version: Option<&str>,
) -> Result<String> {
    verify_signed_release_blob(verifier, RELEASE_MANIFEST_FILE, sha, bundle, version)
}

/// Parses `SHA256SUMS` lines to extract the archive version for `target` and optional manifest hash.
fn parse_sums_release_version(sums_text: &str, target: &str) -> Option<(String, Option<String>)> {
    let mut xz_ver = None;
    let mut gz_ver = None;
    let mut manifest_sha = None;
    for line in sums_text.lines() {
        let mut parts = line.split_whitespace();
        let (Some(sum), Some(raw_name)) = (parts.next(), parts.next()) else {
            continue;
        };
        let name = raw_name.trim_start_matches('*').trim_start_matches("./");
        if name == RELEASE_MANIFEST_FILE {
            manifest_sha = Some(sum.to_owned());
        } else if let Some(rest) = name.strip_prefix("hya-") {
            if let Some(ver) = rest.strip_suffix(&format!("-{target}.tar.xz")) {
                xz_ver = Some(ver.to_owned());
            } else if let Some(ver) = rest.strip_suffix(&format!("-{target}.tar.gz")) {
                gz_ver = Some(ver.to_owned());
            }
        }
    }
    xz_ver.or(gz_ver).map(|v| (v, manifest_sha))
}

async fn fetch_mirror_sums_and_manifest(
    version: &OsStr,
    target: &str,
) -> Result<(String, Option<ReleaseManifest>)> {
    let releases = releases_origin();
    let req_ver = version.to_string_lossy();
    let req_ver = req_ver.strip_prefix('v').unwrap_or(&req_ver);
    let base = if req_ver.is_empty() {
        format!("{releases}/latest/download")
    } else {
        format!("{releases}/download/v{req_ver}")
    };
    let sums_url = format!("{base}/SHA256SUMS");
    let sums_bytes = fetch_url_bytes(&sums_url).await?;
    let sums_text = String::from_utf8_lossy(&sums_bytes).into_owned();
    let (resolved_ver, expected_manifest_sha) = parse_sums_release_version(&sums_text, target)
        .with_context(|| format!("SHA256SUMS at {sums_url} has no archive for {target}"))?;
    let manifest_url = format!("{releases}/download/v{resolved_ver}/{RELEASE_MANIFEST_FILE}");
    let manifest = match fetch_url_bytes(&manifest_url).await {
        Ok(bytes) => {
            if let Some(exp) = expected_manifest_sha {
                let got = hex::encode(Sha256::digest(&bytes));
                ensure!(
                    got == exp,
                    "checksum mismatch for {RELEASE_MANIFEST_FILE}: expected {exp}, got {got}"
                );
            }
            serde_json::from_slice::<ReleaseManifest>(&bytes).ok()
        }
        Err(_) => None,
    };
    Ok((resolved_ver, manifest))
}

async fn fetch_url_bytes(url: &str) -> Result<Vec<u8>> {
    if let Some(path) = url.strip_prefix("file://") {
        return fs::read(path).with_context(|| format!("read {path}"));
    }
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .build()?;
    let bytes = http
        .get(url)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .with_context(|| format!("fetch {url}"))?
        .bytes()
        .await?;
    Ok(bytes.to_vec())
}

// ---------------------------------------------------------------------------
// Prefix Preparation & Immutable Release Staging
// ---------------------------------------------------------------------------

struct PreparedPrefix {
    prefix: PathBuf,
    _lock: File,
    _legacy_lock: Option<File>,
}

fn prepare_release_prefix(prefix: Option<&Path>) -> Result<PreparedPrefix> {
    let (prefix, inferred) = match prefix {
        Some(p) => (p.to_path_buf(), None),
        None => {
            let exe = std::env::current_exe()?.canonicalize()?;
            let prefix = resolve_install_prefix(&exe)?;
            let before = fs::metadata(&exe)?;
            (prefix, Some((exe, before)))
        }
    };
    fs::create_dir_all(&prefix)?;
    let prefix = prefix.canonicalize()?;

    // Acquire legacy `<prefix>/.hya-update.lock` FIRST and recover any interrupted pre-immutable
    // `.hya-update-stage.*` directory BEFORE creating `<prefix>/lib/hya/.hya-update.lock` (so
    // restoring a moved-aside `<prefix>/lib/hya` never hits ENOTEMPTY).
    let legacy_lock_path = prefix.join(install_layout::LEGACY_UPDATE_LOCK_NAME);
    let legacy_lock = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&legacy_lock_path)
        .context("open legacy .hya-update.lock")?;
    legacy_lock
        .try_lock()
        .context("lock legacy .hya-update.lock")?;

    for ent in fs::read_dir(&prefix)? {
        let dir = ent?.path();
        if dir
            .file_name()
            .is_some_and(|n| n.as_bytes().starts_with(STAGE_PREFIX.as_bytes()))
        {
            recover(&prefix, dir.clone(), &legacy_lock)
                .with_context(|| format!("recover interrupted update in {}", dir.display()))?;
        }
    }

    if let Some((exe, before)) = inferred {
        let runtime = prefix.join("lib/hya");
        ensure!(
            runtime.is_dir(),
            "{} is missing the installed runtime at {}; \
             pass --prefix to install a release, or rebuild a source checkout",
            exe.display(),
            runtime.display()
        );
        if let Ok(after) = fs::metadata(&exe)
            && (before.dev(), before.ino()) != (after.dev(), after.ino())
        {
            drop(legacy_lock);
            return Err(StdCommand::new(&exe)
                .args(std::env::args_os().skip(1))
                .exec())
            .with_context(|| format!("retry update with restored hya at {}", exe.display()));
        }
    }

    let lock = install_layout::open_update_lock(&prefix)?;

    Ok(PreparedPrefix {
        prefix,
        _lock: lock,
        _legacy_lock: Some(legacy_lock),
    })
}

/// Guard owning a newly staged immutable release directory until `current` is flipped.
struct StagedImmutableRelease {
    prefix: PathBuf,
    release_id: String,
    release_dir: PathBuf,
    version: String,
    committed: bool,
}

impl Drop for StagedImmutableRelease {
    fn drop(&mut self) {
        if self.committed || !self.release_dir.exists() {
            return;
        }
        // Never remove a release directory that is currently targeted by `current` or `previous`.
        let expected_rel = PathBuf::from("releases").join(&self.release_id);
        let canonical_self = self.release_dir.canonicalize().ok();
        for link in [
            install_layout::current_link(&self.prefix),
            install_layout::previous_link(&self.prefix),
        ] {
            if fs::read_link(&link).ok().as_deref() == Some(expected_rel.as_path()) {
                return;
            }
            if let (Some(self_canon), Ok(link_canon)) = (&canonical_self, link.canonicalize())
                && self_canon == &link_canon
            {
                return;
            }
        }
        // Never remove a release directory while any process holds a shared `.lease` flock.
        // Defer cleanup to lease-gated GC (`install_layout::gc_releases`) once the holder exits.
        if let Err(e) = install_layout::remove_if_unleased(&self.release_dir) {
            eprintln!(
                "hya update: remove uncommitted release {}: {e}",
                self.release_dir.display()
            );
        }
    }
}

fn sha256_file_hex(path: &Path) -> Result<String> {
    let bytes = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    Ok(hex::encode(Sha256::digest(&bytes)))
}

fn parse_pin_version(release_dir: &Path, key: &str) -> Option<String> {
    let pins = fs::read_to_string(release_dir.join("lib/hya/runtime-pins.sh")).ok()?;
    let prefix = format!("{key}=");
    pins.lines()
        .find_map(|l| l.trim().strip_prefix(&prefix))
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

fn find_reusable_bun(prefix: &Path) -> Option<PathBuf> {
    for cand in [
        prefix.join("lib/hya/current/lib/hya/bin/bun"),
        prefix.join("lib/hya/bin/bun"),
    ] {
        if cand.is_file() {
            return Some(cand);
        }
    }
    let rt_bun = install_layout::runtimes_dir(prefix).join("bun");
    if let Ok(entries) = fs::read_dir(&rt_bun) {
        for ent in entries.flatten() {
            let b = ent.path().join("bin/bun");
            if b.is_file() {
                return Some(b);
            }
        }
    }
    None
}

fn find_reusable_opentui(prefix: &Path, target: &str) -> Option<PathBuf> {
    let rel = opentui_lib_rel(target)?;
    for cand in [prefix.join("lib/hya/current").join(rel), prefix.join(rel)] {
        if cand.is_file() {
            return Some(cand);
        }
    }
    let (_, lib_name) = opentui_pkg_info(target)?;
    let rt_ot = install_layout::runtimes_dir(prefix).join("opentui");
    if let Ok(entries) = fs::read_dir(&rt_ot) {
        for ent in entries.flatten() {
            let l = ent.path().join(lib_name);
            if l.is_file() {
                return Some(l);
            }
        }
    }
    None
}

/// Replace damaged pool files without truncating an inode in use by a running TUI.
fn pool_opentui_file(src: &Path, dir: &Path, digest: &str) -> Result<()> {
    let dst = dir.join(src.file_name().context("missing OpenTUI file name")?);
    if dst.is_file() && sha256_file_hex(&dst).is_ok_and(|actual| actual == digest) {
        return Ok(());
    }
    let tmp = NamedTempFile::new_in(dir)?;
    fs::copy(src, tmp.path())?;
    ensure!(
        sha256_file_hex(tmp.path())? == digest,
        "OpenTUI file changed while pooling {}",
        src.display()
    );
    tmp.persist(&dst)?;
    Ok(())
}

/// Deduplicates `lib/hya/bin/bun` and `lib/hya/tui/node_modules/@opentui/<pkg>` inside a staged
/// release into `<prefix>/lib/hya/runtimes/{bun,opentui}/...` with `.lease` files and relative
/// symlinks.
fn deduplicate_staged_runtimes(prefix: &Path, staged_dir: &Path, target: &str) -> Result<()> {
    let rt_root = install_layout::runtimes_dir(prefix);

    // 1. Bun runtime pool.
    let bun_path = staged_dir.join("lib/hya/bin/bun");
    if let Ok(meta) = fs::symlink_metadata(&bun_path)
        && !meta.file_type().is_symlink()
        && meta.is_file()
    {
        let bun_ver =
            parse_pin_version(staged_dir, "bun_version").unwrap_or_else(|| "1.4.2".to_owned());
        let sha16 = &sha256_file_hex(&bun_path)?[..16];
        let rt_id = format!("{bun_ver}-{sha16}");
        let rt_dir = rt_root.join("bun").join(&rt_id);
        let rt_bin = rt_dir.join("bin/bun");
        if !rt_bin.is_file() {
            fs::create_dir_all(rt_dir.join("bin"))?;
            let tmp = rt_dir.join(format!("bin/.bun.tmp.{}", std::process::id()));
            fs::copy(&bun_path, &tmp)?;
            fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755))?;
            fs::rename(&tmp, &rt_bin)?;
        }
        let _ = File::options()
            .create(true)
            .write(true)
            .truncate(false)
            .open(rt_dir.join(LEASE_FILE));
        let _ = fs::remove_file(&bun_path);
        std::os::unix::fs::symlink(
            format!("../../../../../runtimes/bun/{rt_id}/bin/bun"),
            &bun_path,
        )?;
    }

    // 2. OpenTUI runtime pool.
    if let Some((pkg_name, lib_name)) = opentui_pkg_info(target) {
        let ot_dir = staged_dir
            .join("lib/hya/tui/node_modules/@opentui")
            .join(pkg_name);
        let ot_lib = ot_dir.join(lib_name);
        if let Ok(meta) = fs::symlink_metadata(&ot_dir)
            && !meta.file_type().is_symlink()
            && ot_lib.is_file()
        {
            let ot_ver = parse_pin_version(staged_dir, "opentui_version")
                .unwrap_or_else(|| "0.5.12".to_owned());
            let digest = sha256_file_hex(&ot_lib)?;
            let rt_id = format!("{ot_ver}-{pkg_name}-{}", &digest[..16]);
            let rt_dir = rt_root.join("opentui").join(&rt_id);
            fs::create_dir_all(&rt_dir)?;
            File::options()
                .create(true)
                .write(true)
                .truncate(false)
                .open(rt_dir.join(LEASE_FILE))?;
            // A library is the pool's completion marker. Publish it last and
            // leave the staged copy intact if any part of the repair fails.
            for ent in fs::read_dir(&ot_dir)? {
                let ent = ent?;
                if ent.file_type()?.is_file()
                    && ent.file_name() != lib_name
                    && ent.file_name() != LEASE_FILE
                {
                    pool_opentui_file(&ent.path(), &rt_dir, &sha256_file_hex(&ent.path())?)?;
                }
            }
            pool_opentui_file(&ot_lib, &rt_dir, &digest)?;
            fs::remove_dir_all(&ot_dir)?;
            std::os::unix::fs::symlink(
                format!("../../../../../../../runtimes/opentui/{rt_id}"),
                &ot_dir,
            )?;
        }
    }
    Ok(())
}

fn detect_staged_version(staged_dir: &Path) -> Result<String> {
    let out = StdCommand::new(staged_dir.join("bin/hya"))
        .arg("--version")
        .output()
        .context("run staged hya --version")?;
    ensure!(out.status.success(), "staged hya --version failed");
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines()
        .next()
        .and_then(|l| l.split_whitespace().last())
        .map(str::to_owned)
        .filter(|s| !s.is_empty())
        .context("staged hya --version produced empty output")
}

/// Stages a verified release into `<prefix>/lib/hya/releases/<ver>-<sha>/` without touching
/// `current`, `previous`, or `<prefix>/bin/hya`. Returns `Ok(None)` if the requested version is
/// already installed (and `--force` was not passed).
fn stage_immutable_release(
    prefix: &Path,
    requested: &OsStr,
    force: bool,
    verified: Option<&VerifiedRelease>,
) -> Result<Option<StagedImmutableRelease>> {
    let releases = install_layout::releases_dir(prefix);
    fs::create_dir_all(&releases)?;

    let stage_dir = releases.join(format!("{STAGING_PREFIX}{}", std::process::id()));
    let _ = fs::remove_dir_all(&stage_dir);
    let mut b = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        b.mode(0o755);
    }
    b.create(&stage_dir)
        .with_context(|| format!("create {}", stage_dir.display()))?;

    struct TempDirCleanup(Option<PathBuf>);
    impl Drop for TempDirCleanup {
        fn drop(&mut self) {
            if let Some(p) = self.0.take() {
                let _ = fs::remove_dir_all(p);
            }
        }
    }
    let mut cleanup = TempDirCleanup(Some(stage_dir.clone()));

    let mut cmd = StdCommand::new("sh");
    let version_arg = match verified {
        Some(release) => {
            cmd.env("HYA_SHA256SUMS_FILE", release.sums.path());
            OsStr::new(&release.version)
        }
        None => requested,
    };
    cmd.env_remove("HYA_VERSION")
        .env("HYA_INSTALL_SKIP_PROFILE", "1")
        .env("HYA_INSTALL_CURRENT_PREFIX", prefix)
        .args(["-s", "--", "--prefix"])
        .arg(&stage_dir)
        .arg("--version")
        .arg(version_arg);

    if std::env::var_os("HYA_REUSE_BUN_PATH")
        .filter(|v| !v.is_empty())
        .is_none()
        && std::env::var_os("HYA_BUN_PATH")
            .filter(|v| !v.is_empty())
            .is_none()
        && let Some(bun) = find_reusable_bun(prefix)
    {
        cmd.env("HYA_REUSE_BUN_PATH", bun);
    }

    let target = std::env::var("HYA_TARGET")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| crate::version::TARGET.to_owned());
    if std::env::var_os("HYA_REUSE_OPENTUI_PATH")
        .filter(|v| !v.is_empty())
        .is_none()
        && std::env::var_os("HYA_OPENTUI_PATH")
            .filter(|v| !v.is_empty())
            .is_none()
        && let Some(ot) = find_reusable_opentui(prefix, &target)
    {
        cmd.env("HYA_REUSE_OPENTUI_PATH", ot);
    }
    if force {
        cmd.arg("--force");
    }

    let mut ch = cmd.stdin(Stdio::piped()).spawn().context("cannot run sh")?;
    let wr = ch
        .stdin
        .take()
        .context("sh has no stdin")?
        .write_all(INSTALLER.as_bytes());
    let st = ch.wait()?;
    wr?;
    ensure!(st.success(), "the installer failed ({st})");

    if !stage_dir.join("bin/hya").is_file() {
        return Ok(None);
    }

    // Deduplicate Bun & OpenTUI into `<prefix>/lib/hya/runtimes/`.
    deduplicate_staged_runtimes(prefix, &stage_dir, &target)?;

    // Ensure `release-manifest.json` is written if downloaded separately from the archive.
    if !stage_dir.join(RELEASE_MANIFEST_FILE).is_file()
        && let Some(manifest) = verified.and_then(|v| v.manifest.as_ref())
    {
        fs::write(
            stage_dir.join(RELEASE_MANIFEST_FILE),
            serde_json::to_vec_pretty(manifest)?,
        )?;
    }

    let version = detect_staged_version(&stage_dir)?;
    let bin_sha8 = &sha256_file_hex(&stage_dir.join("bin/hya"))?[..8];
    let mut release_id = format!("{version}-{bin_sha8}");
    if releases.join(&release_id).exists() {
        let mut idx = 1u32;
        release_id = format!("{version}-{bin_sha8}-r{}", std::process::id());
        while releases.join(&release_id).exists() {
            release_id = format!("{version}-{bin_sha8}-r{}-{idx}", std::process::id());
            idx += 1;
        }
    }

    File::create(stage_dir.join(LEASE_FILE))?;
    fs::write(stage_dir.join(COMPLETE_MARKER), format!("{version}\n"))?;

    let release_dir = releases.join(&release_id);
    fs::rename(&stage_dir, &release_dir).with_context(|| {
        format!(
            "finalize staged release {} -> {}",
            stage_dir.display(),
            release_dir.display()
        )
    })?;
    cleanup.0 = None;

    Ok(Some(StagedImmutableRelease {
        prefix: prefix.to_path_buf(),
        release_id,
        release_dir,
        version,
        committed: false,
    }))
}

// ---------------------------------------------------------------------------
// Control Socket UpdateFreeze / UpdateThaw
// ---------------------------------------------------------------------------

async fn send_control_json(ctl_sock: &Path, req: &serde_json::Value) -> Result<serde_json::Value> {
    let mut stream = tokio::time::timeout(Duration::from_secs(3), UnixStream::connect(ctl_sock))
        .await
        .context("connect control socket timed out")?
        .with_context(|| format!("connect {}", ctl_sock.display()))?;
    let body = serde_json::to_vec(req)?;
    let len = u32::try_from(body.len())
        .context("control request frame overflow")?
        .to_be_bytes();
    tokio::time::timeout(Duration::from_secs(3), async {
        stream.write_all(&len).await?;
        stream.write_all(&body).await?;
        let mut hdr = [0u8; 4];
        stream.read_exact(&mut hdr).await?;
        let resp_len = u32::from_be_bytes(hdr) as usize;
        ensure!(
            resp_len <= CONTROL_FRAME_MAX_BYTES,
            "control response frame too large ({resp_len} bytes)"
        );
        let mut resp_buf = vec![0u8; resp_len];
        stream.read_exact(&mut resp_buf).await?;
        Ok::<_, anyhow::Error>(serde_json::from_slice::<serde_json::Value>(&resp_buf)?)
    })
    .await
    .context("control socket exchange timed out")?
}

/// Sends `ControlRequest::UpdateFreeze { ttl_secs }` to every running daemon's control socket.
/// Tolerates older daemons that do not recognize `update_freeze` or lack a control socket.
async fn freeze_running_daemons(servers: &[Running], ttl_secs: u64) {
    let frame = serde_json::json!({
        "type": "update_freeze",
        "ttl_secs": ttl_secs,
    });
    for s in servers {
        let Some(paths) = crate::daemon::paths(&s.db) else {
            continue;
        };
        if !paths.control_socket.exists() {
            continue;
        }
        match send_control_json(&paths.control_socket, &frame).await {
            Ok(resp) => {
                if resp.get("type").and_then(serde_json::Value::as_str) == Some("frozen") {
                    tracing::debug!(db = %s.db, ttl_secs, "froze daemon reloader for update");
                } else {
                    tracing::debug!(
                        db = %s.db,
                        %resp,
                        "daemon did not acknowledge update_freeze (tolerating legacy daemon)"
                    );
                }
            }
            Err(err) => {
                tracing::debug!(
                    db = %s.db,
                    %err,
                    "ignoring update_freeze error on legacy or restarting daemon"
                );
            }
        }
    }
}

/// Sends `ControlRequest::UpdateThaw` to every running daemon's control socket (best-effort).
async fn thaw_running_daemons(servers: &[Running]) {
    let frame = serde_json::json!({ "type": "update_thaw" });
    for s in servers {
        let Some(paths) = crate::daemon::paths(&s.db) else {
            continue;
        };
        if !paths.control_socket.exists() {
            continue;
        }
        let _ = send_control_json(&paths.control_socket, &frame).await;
    }
}

// ---------------------------------------------------------------------------
// Running Server Discovery, Canary Handoff, Reverse Rollback & In-Session Guard
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct Running {
    launch: crate::daemon::DiscoveredLaunch,
    db: String,
    pid: u32,
}

fn legacy_launch(profile: Option<String>) -> Result<crate::daemon::DiscoveredLaunch> {
    let config = crate::app::config::selected_config_path()
        .map(|c| std::path::absolute(&c))
        .transpose()?;
    Ok(crate::daemon::DiscoveredLaunch {
        profile_source: if profile.is_some() {
            crate::daemon::ProfileLaunchSource::Cli
        } else {
            crate::daemon::ProfileLaunchSource::Base
        },
        explicit_profile: profile,
        config,
    })
}

async fn running_servers(db: Option<&str>) -> Result<Vec<Running>> {
    let dbs = match db {
        Some(d) => vec![(
            crate::app::config::cli_profile()
                .or_else(|| std::env::var("HYA_PROFILE").ok().filter(|p| !p.is_empty())),
            crate::absolute_db(d.to_owned()),
        )],
        None => {
            let base = crate::app::config::base_profile()?;
            crate::profile_dbs()?
                .into_iter()
                .map(|(p, d)| ((p != base).then_some(p), d))
                .collect()
        }
    };
    let mut out = Vec::new();
    for (fallback_profile, db) in dbs {
        if let Some(f) = crate::daemon::running(&db).await {
            let launch = match f.launch {
                Some(l) => l,
                None => legacy_launch(fallback_profile)?,
            };
            out.push(Running {
                launch,
                db,
                pid: f.pid,
            });
        }
    }
    Ok(out)
}

fn build_daemon_command(exe: &Path, s: &Running) -> Result<Command> {
    let mut cmd = Command::new(exe);
    cmd.env_remove("HYA_PROFILE");
    cmd.env_remove("HYA_CONFIG");
    if let Some(c) = &s.launch.config {
        cmd.arg("--config").arg(std::path::absolute(c)?);
    }
    match (s.launch.profile_source, &s.launch.explicit_profile) {
        (crate::daemon::ProfileLaunchSource::Cli, Some(p)) => {
            cmd.args(["--profile", p]);
        }
        (crate::daemon::ProfileLaunchSource::Env, Some(p)) => {
            cmd.env("HYA_PROFILE", p);
        }
        _ => {}
    }
    Ok(cmd)
}

fn in_active_hya_session() -> bool {
    std::env::var_os(HYA_TOOL_OWNER_ENV)
        .filter(|v| !v.is_empty())
        .is_some()
}

fn spawn_detached_restart(exe: &Path, s: &Running) -> Result<()> {
    let helper_exe = install_layout::active_bin_hya().unwrap_or_else(|_| exe.to_path_buf());
    let mut cmd = StdCommand::new(&helper_exe);
    cmd.env_remove(HYA_TOOL_OWNER_ENV)
        .env_remove("HYA_CAPTURE_SCOPE")
        .arg("__detached-restart")
        .arg("--exe")
        .arg(exe)
        .arg("--target-db")
        .arg(&s.db)
        .arg("--delay-ms")
        .arg("500");
    if let Some(c) = &s.launch.config {
        cmd.arg("--config-file").arg(std::path::absolute(c)?);
    }
    match (s.launch.profile_source, &s.launch.explicit_profile) {
        (crate::daemon::ProfileLaunchSource::Cli, Some(p)) => {
            cmd.args(["--profile-name", p]);
        }
        (crate::daemon::ProfileLaunchSource::Env, Some(p)) => {
            cmd.args(["--profile-name", p, "--profile-via-env"]);
        }
        _ => {}
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: `setsid()` is async-signal-safe and detaches the helper from the tool's process group.
    unsafe {
        cmd.pre_exec(|| {
            let _ = libc::setsid();
            Ok(())
        });
    }
    let _child = cmd.spawn().context("spawn detached restart helper")?;
    Ok(())
}

async fn restart_one(
    exe: &Path,
    s: &Running,
    allow_restart_in_session: bool,
    in_session: bool,
) -> Result<()> {
    if in_session {
        ensure!(
            allow_restart_in_session,
            "cannot perform a cold daemon restart from inside an active hya session (HYA_TOOL_OWNER is set); \
             run `hya update` from an external terminal, use `/update` when idle, or pass --allow-restart-in-session"
        );
        spawn_detached_restart(exe, s)?;
        return Ok(());
    }
    let mut cmd = build_daemon_command(exe, s)?;
    let st = cmd
        .args(["--db", &s.db, "server", "restart"])
        .status()
        .await?;
    ensure!(
        st.success(),
        "backend could not restart the daemon on {} ({st})",
        s.db
    );
    Ok(())
}

/// Attempts zero-downtime Tier 2 `server upgrade --exe <exe>` for one running daemon.
/// Retries up to `drain_timeout` when the daemon reports `schema_migration_requires_drain` or
/// `codec_downgrade_requires_drain`. Falls back to `server restart` (guarded by `HYA_TOOL_OWNER`)
/// only when targeting an older binary that predates `server upgrade`.
async fn upgrade_one_server(
    exe: &Path,
    s: &Running,
    drain_timeout: Duration,
    allow_restart_in_session: bool,
    quiet_stdout: bool,
) -> Result<()> {
    let deadline = Instant::now() + drain_timeout;
    let mut pass_exe_flag = true;
    loop {
        let mut cmd = build_daemon_command(exe, s)?;
        cmd.args(["--db", &s.db, "server", "upgrade"]);
        if pass_exe_flag {
            cmd.arg("--exe").arg(exe);
        }
        let out = cmd.output().await?;
        if out.status.success() {
            if !quiet_stdout && !out.stdout.is_empty() {
                let _ = std::io::Write::write_all(&mut std::io::stdout(), &out.stdout);
            }
            return Ok(());
        }
        let stderr = String::from_utf8_lossy(&out.stderr);
        if pass_exe_flag && stderr.contains("unexpected argument '--exe'") {
            pass_exe_flag = false;
            continue;
        }
        if stderr.contains("unrecognized subcommand") {
            return restart_one(exe, s, allow_restart_in_session, in_active_hya_session()).await;
        }
        let needs_drain = stderr.contains("schema_migration_requires_drain")
            || stderr.contains("codec_downgrade_requires_drain");
        if needs_drain && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_secs(1)).await;
            continue;
        }
        if !quiet_stdout {
            if !out.stdout.is_empty() {
                let _ = std::io::Write::write_all(&mut std::io::stdout(), &out.stdout);
            }
            if !out.stderr.is_empty() {
                let _ = std::io::Write::write_all(&mut std::io::stderr(), &out.stderr);
            }
        }
        bail!(
            "backend could not upgrade the daemon on {} ({}): {}",
            s.db,
            out.status,
            stderr.trim()
        );
    }
}

/// Upgrades every running daemon using `new_exe`. Returns the list of daemons already switched if
/// any daemon fails partway through so the caller can perform reverse Tier 2 hot-rollback.
async fn canary_upgrade_servers(
    new_exe: &Path,
    servers: &[Running],
    drain_timeout: Duration,
    allow_restart_in_session: bool,
    quiet_stdout: bool,
) -> std::result::Result<(), (anyhow::Error, Vec<Running>)> {
    let mut switched = Vec::new();
    for s in servers {
        match upgrade_one_server(
            new_exe,
            s,
            drain_timeout,
            allow_restart_in_session,
            quiet_stdout,
        )
        .await
        {
            Ok(()) => switched.push(s.clone()),
            Err(err) => return Err((err, switched)),
        }
    }
    Ok(())
}

/// Performs reverse Tier 2 hot-rollback on daemons switched to a new PID during a failed
/// upgrade, or restarts any daemon whose PID vanished because the failed upgrade killed it.
async fn reverse_hot_rollback_servers(
    old_exe: &Path,
    servers: &[Running],
    allow_restart_in_session: bool,
    quiet_stdout: bool,
) -> Result<()> {
    let mut errs = Vec::new();
    for s in servers.iter().rev() {
        let state = crate::daemon::running(&s.db).await;
        match state {
            Some(f) if f.pid == s.pid => continue,
            Some(_) => {
                // Daemon is alive on a new generation -> zero-downtime reverse Tier 2 handoff.
                if let Err(err) = upgrade_one_server(
                    old_exe,
                    s,
                    Duration::from_secs(15),
                    allow_restart_in_session,
                    quiet_stdout,
                )
                .await
                {
                    errs.push(format!("{}: {err:#}", s.db));
                }
            }
            None => {
                // Failed upgrade killed the daemon -> bring it back on the previous binary.
                if let Err(err) = restart_one(
                    old_exe,
                    s,
                    allow_restart_in_session,
                    in_active_hya_session(),
                )
                .await
                {
                    errs.push(format!("{}: {err:#}", s.db));
                }
            }
        }
    }
    ensure!(
        errs.is_empty(),
        "reverse Tier 2 rollback failed: {}",
        errs.join("; ")
    );
    Ok(())
}

/// Hidden `__detached-restart` entrypoint spawned outside `HYA_TOOL_OWNER` when an in-session
/// update must fall back to a cold restart with `--allow-restart-in-session`.
pub(crate) async fn detached_restart(args: &DetachedRestartArgs) -> Result<()> {
    if args.delay_ms > 0 {
        tokio::time::sleep(Duration::from_millis(args.delay_ms)).await;
    }
    let mut cmd = Command::new(&args.exe);
    cmd.env_remove("HYA_PROFILE")
        .env_remove("HYA_CONFIG")
        .env_remove(HYA_TOOL_OWNER_ENV)
        .env_remove("HYA_CAPTURE_SCOPE");
    if let Some(c) = &args.config_file {
        cmd.arg("--config").arg(c);
    }
    if let Some(p) = &args.profile_name {
        if args.profile_via_env {
            cmd.env("HYA_PROFILE", p);
        } else {
            cmd.args(["--profile", p]);
        }
    }
    let st = cmd
        .args(["--db", &args.target_db, "server", "restart"])
        .status()
        .await?;
    ensure!(st.success(), "detached restart failed ({st})");
    Ok(())
}

// ---------------------------------------------------------------------------
// Lock-Free Two-Phase Preflight (--plan / --commit / --rollback) & Legacy UDS
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize, Deserialize)]
struct PlannedBundleEntry {
    bundle_id: String,
    version: String,
    archive_path: PathBuf,
    sigstore_bundle_json: Option<String>,
    native_abi_required: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct UpdatePreflightPlan {
    expected_generation: u64,
    bundles_mode: String,
    entries: Vec<PlannedBundleEntry>,
}

fn write_private_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let bytes = serde_json::to_vec_pretty(value)?;
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let mut f = opts
        .open(path)
        .with_context(|| format!("write {}", path.display()))?;
    f.write_all(&bytes)?;
    f.sync_all()?;
    Ok(())
}

async fn recv_ok(sock: &mut UnixStream, phase: &str) -> Result<()> {
    let v = sock
        .read_u8()
        .await
        .with_context(|| format!("staged hya failed during {phase}"))?;
    ensure!(v == PROCEED, "invalid reply from staged hya during {phase}");
    Ok(())
}

async fn finish_ho(
    mut sock: UnixStream,
    mut child: tokio::process::Child,
    keep: bool,
) -> Result<()> {
    let sent = if keep {
        sock.write_u8(PROCEED).await
    } else {
        Ok(())
    };
    drop(sock);
    let st = child.wait().await?;
    sent?;
    ensure!(st.success(), "staged hya update preflight exited with {st}");
    Ok(())
}

/// Dispatches `hya update-preflight`: supports both the lock-free `--plan`/`--commit`/`--rollback`
/// protocol and the legacy 1-byte Unix socket protocol for cross-version compatibility.
pub(crate) async fn preflight(args: &UpdatePreflightArgs, cli_bundles: Option<&str>) -> Result<()> {
    if let Some(plan_out) = &args.plan {
        let mode = UpdateBundlesMode::resolve(cli_bundles, args.no_bundles)?;
        return preflight_plan(args, plan_out, mode).await;
    }
    if let Some(plan_in) = &args.commit {
        return preflight_commit(plan_in, args.rollback_out.as_deref(), args.defer_archive_gc)
            .await;
    }
    if let Some(rb_in) = &args.rollback {
        return preflight_rollback(rb_in).await;
    }
    let socket = args.socket.as_deref().context(
        "update-preflight requires --plan <FILE>, --commit <FILE>, --rollback <FILE>, or legacy <SOCKET>",
    )?;
    preflight_legacy_socket(socket, args).await
}

/// Exact 1-byte Unix socket protocol kept backward-compatible across releases.
async fn preflight_legacy_socket(socket: &Path, args: &UpdatePreflightArgs) -> Result<()> {
    let mut sock = UnixStream::connect(socket).await?;
    let reg = admin::existing_registry().await?;
    let reps = match &reg {
        Some(r) => prepare_native_legacy(args, r, r.snapshot_with_catalogs().await?).await?,
        None => None,
    };
    sock.write_u8(PROCEED).await?;
    if sock.read_u8().await.ok() != Some(PROCEED) {
        return Ok(());
    }
    let rb = match reps {
        Some(r) => Some(r.commit().await?),
        None => None,
    };
    let keep = sock.write_u8(PROCEED).await.is_ok() && sock.read_u8().await.ok() == Some(PROCEED);
    if !keep && let (Some(r), Some(rb)) = (reg, rb) {
        rb.restore(&r).await?;
    }
    Ok(())
}

/// Phase 2 (lock-free): inspects `registry.sqlite3` read-only, stages ABI v3 native replacements
/// and optional `--bundles=profile|all` upgrades into `--staging-dir`, and writes `plan_out`.
async fn preflight_plan(
    args: &UpdatePreflightArgs,
    plan_out: &Path,
    mode: UpdateBundlesMode,
) -> Result<()> {
    let Some(reg) = admin::existing_registry().await? else {
        let empty = UpdatePreflightPlan {
            expected_generation: 0,
            bundles_mode: mode.as_str().to_owned(),
            entries: Vec::new(),
        };
        write_private_json(plan_out, &empty)?;
        return Ok(());
    };
    let snap = reg.snapshot_with_catalogs().await?;
    let (target, v3) = (
        ArtifactTarget::current()?,
        crate::tool_loader::ABI_VERSION_V3,
    );

    let incompatible_native: Vec<_> = snap
        .bundles
        .iter()
        .filter(|l| {
            let b = &l.prepared.bundles()[0];
            b.runtime().is_some_and(|rt| {
                rt.kind == PreparedRuntimeKind::Native
                    && (rt.abi_version != Some(v3)
                        || rt.native_artifact.as_ref().is_none_or(|a| {
                            a.target != target.target
                                || a.abi_version != v3
                                || crate::tool_loader::check_bundle_v3_compatibility(b).is_err()
                        }))
            })
        })
        .collect();

    if mode == UpdateBundlesMode::None {
        ensure!(
            incompatible_native.is_empty() && snap.unreadable.is_empty(),
            "--bundles=none / --no-bundles cannot proceed because {} installed native bundle(s) are incompatible with ABI v3 on {}",
            incompatible_native.len() + snap.unreadable.len(),
            target.target
        );
        let empty = UpdatePreflightPlan {
            expected_generation: snap.generation,
            bundles_mode: mode.as_str().to_owned(),
            entries: Vec::new(),
        };
        write_private_json(plan_out, &empty)?;
        return Ok(());
    }

    let staging_dir = match &args.staging_dir {
        Some(d) => {
            fs::create_dir_all(d)?;
            d.clone()
        }
        None => {
            let d = plan_out
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join("staged-bundles");
            fs::create_dir_all(&d)?;
            d
        }
    };

    let opts = BuildOptions {
        target: &target,
        rustc: crate::version::RUSTC,
        yes: args.yes,
        auto_toolchain: args.auto_toolchain,
        abi_sdk_override: None,
    };

    let mut entries = Vec::new();
    let mut planned_ids = BTreeSet::new();

    // Step 2a: mandatory ABI v3 native replacements.
    if !incompatible_native.is_empty() || !snap.unreadable.is_empty() {
        let clients = RegistryConfig::load()?.clients(args.registry.as_deref())?;
        let mut bad: Vec<_> = snap
            .unreadable
            .iter()
            .map(|e| {
                format!(
                    "{}: installed archive is unreadable; reinstall or remove this bundle",
                    e.bundle_id
                )
            })
            .collect();
        for (i, l) in incompatible_native.into_iter().enumerate() {
            let out_path = staging_dir.join(format!("native-{i}.hyabundle"));
            match stage_native_replacement(&clients, &l.record, &opts, args.from_source, &out_path)
                .await
            {
                Ok((_, prov)) => {
                    planned_ids.insert(l.record.bundle_id.clone());
                    entries.push(PlannedBundleEntry {
                        bundle_id: l.record.bundle_id.clone(),
                        version: l.record.version.clone(),
                        archive_path: out_path,
                        sigstore_bundle_json: prov.map(|p| p.sigstore_bundle_json().to_owned()),
                        native_abi_required: true,
                    });
                }
                Err(e) => bad.push(format!("{}: {e:#}", l.record.bundle_id)),
            }
        }
        ensure!(
            bad.is_empty(),
            "native bundles incompatible with ABI v3 on {}:\n{}\nSelect a registry with compatible artifacts, retry with --from-source for available recipes, or remove the incompatible bundles.",
            target.target,
            bad.join("\n")
        );
    }

    // Step 2b: `--bundles=profile` (official co-upgrades + manifest min_official_versions) or
    // `--bundles=all` (all installed bundles).
    if matches!(mode, UpdateBundlesMode::Profile | UpdateBundlesMode::All) {
        let manifest = args
            .manifest
            .as_deref()
            .and_then(|p| fs::read(p).ok())
            .and_then(|b| serde_json::from_slice::<ReleaseManifest>(&b).ok());
        let min_official: BTreeMap<String, Version> = manifest
            .as_ref()
            .map(|m| {
                m.bundles
                    .min_official_versions
                    .iter()
                    .filter_map(|(k, v)| Version::parse(v).ok().map(|ver| (k.clone(), ver)))
                    .collect()
            })
            .unwrap_or_default();

        let active_profile =
            crate::app::config::state_profile().unwrap_or_else(|_| "default".into());
        let disabled = reg
            .profile_overrides(&active_profile)
            .await
            .map(|o| o.disabled)
            .unwrap_or_default();

        if let Ok(clients) =
            RegistryConfig::load().and_then(|c| c.clients(args.registry.as_deref()))
        {
            for (idx, l) in snap.bundles.iter().enumerate() {
                if planned_ids.contains(&l.record.bundle_id)
                    || disabled.contains(&l.record.bundle_id)
                {
                    continue;
                }
                let eligible = match mode {
                    UpdateBundlesMode::Profile => {
                        l.trust_tier == TrustTier::Official
                            || min_official.contains_key(&l.record.bundle_id)
                    }
                    UpdateBundlesMode::All => true,
                    UpdateBundlesMode::Compat | UpdateBundlesMode::None => false,
                };
                if !eligible {
                    continue;
                }
                let Ok(cur_ver) = Version::parse(&l.record.version) else {
                    continue;
                };
                let mandatory_min = min_official.get(&l.record.bundle_id);
                let found = match find_bundle(&clients, &l.record.bundle_id).await {
                    Ok(pair) => pair,
                    Err(e) => {
                        if mandatory_min.is_some_and(|m| cur_ver < *m) {
                            return Err(e).with_context(|| {
                                format!(
                                    "required official bundle {} >= {} unavailable",
                                    l.record.bundle_id,
                                    mandatory_min.map(ToString::to_string).unwrap_or_default()
                                )
                            });
                        }
                        continue;
                    }
                };
                let (registry, b_manifest) = found;
                if b_manifest.publisher != l.record.publisher {
                    continue;
                }
                let Ok((sel_ver, sel_art)) = select_bundle(&b_manifest, None, &target) else {
                    continue;
                };
                let Ok(cand_ver) = Version::parse(&sel_ver.version) else {
                    continue;
                };
                if cand_ver <= cur_ver {
                    continue;
                }
                let selected = SelectedBundle {
                    registry,
                    manifest: b_manifest,
                    version: sel_ver,
                    artifact: Some(sel_art),
                };
                let require_official = l.trust_tier == TrustTier::Official;
                match selected.acquire(&opts, require_official).await {
                    Ok((bytes, prov)) => {
                        let public = match admin::stage_and_inspect(&bytes) {
                            Ok(p) => p,
                            Err(e) => {
                                if mandatory_min.is_some_and(|m| cur_ver < *m) {
                                    return Err(e);
                                }
                                continue;
                            }
                        };
                        let repl = &public.prepared.bundles()[0];
                        if selected.check_bundle_identity(repl).is_err() {
                            continue;
                        }
                        if repl
                            .runtime()
                            .is_some_and(|r| r.kind == PreparedRuntimeKind::Native)
                            && crate::tool_loader::check_bundle_v3_compatibility(repl).is_err()
                        {
                            continue;
                        }
                        let out_path = staging_dir.join(format!("co-{idx}.hyabundle"));
                        fs::write(&out_path, &bytes)?;
                        planned_ids.insert(l.record.bundle_id.clone());
                        entries.push(PlannedBundleEntry {
                            bundle_id: l.record.bundle_id.clone(),
                            version: cand_ver.to_string(),
                            archive_path: out_path,
                            sigstore_bundle_json: prov.map(|p| p.sigstore_bundle_json().to_owned()),
                            native_abi_required: false,
                        });
                    }
                    Err(e) => {
                        if mandatory_min.is_some_and(|m| cur_ver < *m) {
                            return Err(e).with_context(|| {
                                format!("acquire required official bundle {}", l.record.bundle_id)
                            });
                        }
                        tracing::debug!(
                            bundle = %l.record.bundle_id,
                            %e,
                            "skipping optional bundle co-upgrade"
                        );
                    }
                }
            }
        }
    }

    let plan = UpdatePreflightPlan {
        expected_generation: snap.generation,
        bundles_mode: mode.as_str().to_owned(),
        entries,
    };
    write_private_json(plan_out, &plan)?;
    Ok(())
}

/// Phase 3 (microsecond CAS write): commits a planned bundle update and emits a `0600` rollback
/// snapshot JSON file.
async fn preflight_commit(
    plan_in: &Path,
    rollback_out: Option<&Path>,
    defer_archive_gc: bool,
) -> Result<()> {
    let raw = fs::read(plan_in).with_context(|| format!("read {}", plan_in.display()))?;
    let plan: UpdatePreflightPlan =
        serde_json::from_slice(&raw).with_context(|| format!("parse {}", plan_in.display()))?;
    if plan.entries.is_empty() {
        return Ok(());
    }
    let Some(reg) = admin::existing_registry().await? else {
        return Ok(());
    };
    let mut reps: Vec<(BundleInstallCandidate, Option<BundleInstallProvenance>)> =
        Vec::with_capacity(plan.entries.len());
    for entry in &plan.entries {
        let bytes = fs::read(&entry.archive_path)
            .with_context(|| format!("read staged bundle {}", entry.archive_path.display()))?;
        let public = admin::stage_and_inspect(&bytes)?;
        let prepared_digest = public.prepared.digest().to_owned();
        let prov = match &entry.sigstore_bundle_json {
            Some(sig) => Some(BundleInstallProvenance::verify_with_verified_prepared(
                bytes,
                sig.clone(),
                prepared_digest,
            )?),
            None => None,
        };
        reps.push((admin::install_candidate(&public), prov));
    }
    let allow_non_native = plan.bundles_mode != "compat";
    let rollback_out_existed = rollback_out.is_some_and(Path::exists);
    let _rb = reg
        .commit_update_replacements_with_hook(
            plan.expected_generation,
            &admin::reserved_agent_ids(),
            reps,
            allow_non_native,
            defer_archive_gc,
            |rb| {
                if let Some(out) = rollback_out {
                    write_private_json(out, rb)?;
                }
                Ok::<(), anyhow::Error>(())
            },
            || {
                if !rollback_out_existed && let Some(out) = rollback_out {
                    let _ = fs::remove_file(out);
                }
            },
        )
        .await??;
    Ok(())
}

fn ensure_regular_snapshot_path(path: &Path, action: &str) -> Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => {
            Err(e).with_context(|| format!("stat registry rollback snapshot {}", path.display()))
        }
        Ok(meta) if meta.file_type().is_dir() => {
            bail!("{action} {}: Is a directory", path.display())
        }
        Ok(meta) if !meta.file_type().is_file() => {
            bail!(
                "{action} {}: unsupported file type (expected regular file)",
                path.display()
            )
        }
        Ok(meta) => Ok(Some(meta)),
    }
}

fn write_private_bytes_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let _ = ensure_regular_snapshot_path(path, "write")?;
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    let name = path.file_name().map_or_else(
        || "snapshot".to_owned(),
        |n| n.to_string_lossy().into_owned(),
    );
    let tmp = parent.join(format!(".{name}.tmp.{}", std::process::id()));
    let _ = fs::remove_file(&tmp);
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let write_res = (|| -> Result<()> {
        let mut f = opts
            .open(&tmp)
            .with_context(|| format!("create temp file {}", tmp.display()))?;
        f.write_all(bytes)
            .with_context(|| format!("write {}", tmp.display()))?;
        f.sync_all()
            .with_context(|| format!("sync {}", tmp.display()))?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(err).with_context(|| format!("atomically install {}", path.display()));
    }
    Ok(())
}

/// Restores a previously committed registry rollback snapshot via short CAS transaction and
/// returns the inverse snapshot so callers can compensate if a later step fails.
async fn preflight_rollback_with_inverse(rb_in: &Path) -> Result<Option<UpdateRegistryRollback>> {
    let raw = fs::read(rb_in).with_context(|| format!("read {}", rb_in.display()))?;
    let rb: UpdateRegistryRollback =
        serde_json::from_slice(&raw).with_context(|| format!("parse {}", rb_in.display()))?;
    if let Some(reg) = admin::existing_registry().await? {
        let inv = reg.rollback_update_plan(&rb).await?;
        return Ok(Some(inv));
    }
    Ok(None)
}

/// Restores a previously committed registry rollback snapshot via short CAS transaction.
async fn preflight_rollback(rb_in: &Path) -> Result<()> {
    let _ = preflight_rollback_with_inverse(rb_in).await?;
    Ok(())
}

async fn prepare_native_legacy(
    args: &UpdatePreflightArgs,
    reg: &BundleRegistry,
    snap: LoadedBundleRegistrySnapshot,
) -> Result<Option<StagedNativeAbi>> {
    let (target, v3) = (
        ArtifactTarget::current()?,
        crate::tool_loader::ABI_VERSION_V3,
    );
    let native: Vec<_> = snap
        .bundles
        .iter()
        .filter(|l| {
            let b = &l.prepared.bundles()[0];
            b.runtime().is_some_and(|rt| {
                rt.kind == PreparedRuntimeKind::Native
                    && (rt.abi_version != Some(v3)
                        || rt.native_artifact.as_ref().is_none_or(|a| {
                            a.target != target.target
                                || a.abi_version != v3
                                || crate::tool_loader::check_bundle_v3_compatibility(b).is_err()
                        }))
            })
        })
        .collect();
    if native.is_empty() && snap.unreadable.is_empty() {
        return Ok(None);
    }
    let opts = BuildOptions {
        target: &target,
        rustc: crate::version::RUSTC,
        yes: args.yes,
        auto_toolchain: args.auto_toolchain,
        abi_sdk_override: None,
    };
    let clients = RegistryConfig::load()?.clients(args.registry.as_deref())?;
    let staging = tempfile::tempdir()?;
    let mut reps = Vec::new();
    let mut bad: Vec<_> = snap
        .unreadable
        .iter()
        .map(|e| {
            format!(
                "{}: installed archive is unreadable; reinstall or remove this bundle",
                e.bundle_id
            )
        })
        .collect();
    for (i, l) in native.into_iter().enumerate() {
        match stage_native_replacement(
            &clients,
            &l.record,
            &opts,
            args.from_source,
            &staging.path().join(format!("{i}.hyabundle")),
        )
        .await
        {
            Ok(c) => reps.push(c),
            Err(e) => bad.push(format!("{}: {e:#}", l.record.bundle_id)),
        }
    }
    ensure!(
        bad.is_empty(),
        "native bundles incompatible with ABI v3 on {}:\n{}\nSelect a registry with compatible artifacts, retry with --from-source for available recipes, or remove the incompatible bundles.",
        target.target,
        bad.join("\n")
    );
    Ok(Some(
        reg.stage_native_for_abi(snap.generation, &admin::reserved_agent_ids(), reps)
            .await?,
    ))
}

// ---------------------------------------------------------------------------
// Top-Level `hya update` Orchestrator (--check / --rollback / Hot Upgrade)
// ---------------------------------------------------------------------------

pub(crate) async fn run(
    args: &ReleaseInstallArgs,
    db: Option<&str>,
    cli_bundles: Option<&str>,
) -> Result<()> {
    let bundles_mode = UpdateBundlesMode::resolve(cli_bundles, args.no_bundles)?;
    let mut progress = ProgressEmitter::new(args.json_progress, env!("CARGO_PKG_VERSION"));
    let res = if args.check {
        run_check(args, bundles_mode).await
    } else if args.rollback {
        run_rollback(args, db, &mut progress).await
    } else {
        run_upgrade(args, db, bundles_mode, &mut progress).await
    };
    if let Err(ref err) = res {
        progress.emit(
            "error",
            100,
            "update failed",
            true,
            Some(&format!("{err:#}")),
        );
    }
    res
}

async fn run_check(args: &ReleaseInstallArgs, bundles_mode: UpdateBundlesMode) -> Result<()> {
    let current_version = env!("CARGO_PKG_VERSION").to_owned();
    let target = std::env::var("HYA_TARGET")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| crate::version::TARGET.to_owned());
    let requested = args
        .version
        .as_ref()
        .map(OsString::from)
        .or_else(|| std::env::var_os("HYA_VERSION"))
        .unwrap_or_default();

    let (target_version, manifest) = match official_sums(&requested).await? {
        Some(v) => {
            let ver = v.version.strip_prefix('v').unwrap_or(&v.version).to_owned();
            (ver, v.manifest)
        }
        None => fetch_mirror_sums_and_manifest(&requested, &target).await?,
    };

    let update_available = match (
        Version::parse(&current_version),
        Version::parse(&target_version),
    ) {
        (Ok(cur), Ok(tgt)) => tgt != cur,
        _ => target_version != current_version,
    };
    let online_handoff = manifest
        .as_ref()
        .is_none_or(|m| m.store_schema.migration_class != "breaking_requires_drain");

    let prefix = args.prefix.clone().or_else(|| {
        std::env::current_exe()
            .ok()
            .and_then(|e| e.canonicalize().ok())
            .and_then(|e| resolve_install_prefix(&e).ok())
    });
    let previous_version = prefix
        .as_deref()
        .and_then(|p| install_layout::previous_link(p).canonicalize().ok())
        .filter(|d| d.is_dir() && d.join("bin/hya").is_file())
        .and_then(|d| {
            install_layout::read_release_manifest(&d)
                .ok()
                .flatten()
                .map(|m| m.version)
                .filter(|v| !v.is_empty())
                .or_else(|| detect_staged_version(&d).ok())
        });
    let rollback_available = previous_version.is_some();

    let bundles_summary = format!("mode={}", bundles_mode.as_str());
    let report = CheckUpdateReport {
        current_version,
        target_version,
        update_available,
        online_handoff,
        rollback_available,
        previous_version,
        bundles_summary,
        manifest,
    };

    if args.json || args.json_progress {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else if report.update_available {
        println!(
            "Update available: hya {} -> {} (online_handoff={}, bundles={})",
            report.current_version,
            report.target_version,
            report.online_handoff,
            report.bundles_summary
        );
    } else {
        println!("hya {} is up to date", report.current_version);
    }
    Ok(())
}

fn is_shipped_bundle_name(name: &OsStr) -> bool {
    name.to_str()
        .is_some_and(|s| s.starts_with("hya-") && s.ends_with(".hyabundle"))
}

struct TempFilesCleanup(Vec<PathBuf>);

impl Drop for TempFilesCleanup {
    fn drop(&mut self) {
        for path in &self.0 {
            let _ = fs::remove_file(path);
        }
    }
}

fn preflight_writable_dir(dir: &Path, purpose: &str) -> Result<()> {
    if !dir.exists() {
        return Ok(());
    }
    ensure!(
        dir.is_dir(),
        "{} is not a directory ({purpose})",
        dir.display()
    );
    let probe = dir.join(format!(".hya-write-probe.{}", std::process::id()));
    let _ = fs::remove_file(&probe);
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let f = opts
        .open(&probe)
        .with_context(|| format!("directory {} is not writable for {purpose}", dir.display()))?;
    drop(f);
    let _ = fs::remove_file(&probe);
    Ok(())
}

/// Validates that activating `release_dir` into `prefix` has no obvious filesystem destination
/// conflicts (e.g. a directory occupying a `bin/*` or shipped `bundles/hya-*.hyabundle` path,
/// or a non-writable `lib/hya` / `bin` / `bundles` directory).
fn validate_activation_targets(prefix: &Path, release_dir: &Path) -> Result<()> {
    preflight_writable_dir(
        &prefix.join("lib/hya"),
        "release links and rollback snapshot",
    )?;

    let release_bin = release_dir.join("bin");
    let prefix_bin = prefix.join("bin");
    let mut has_bins = false;
    if release_bin.is_dir() {
        for ent in fs::read_dir(&release_bin)
            .with_context(|| format!("read release bin {}", release_bin.display()))?
        {
            let ent = ent?;
            if !ent.file_type()?.is_dir() {
                has_bins = true;
                let name = ent.file_name();
                let dst = prefix_bin.join(&name);
                if let Ok(meta) = fs::symlink_metadata(&dst)
                    && meta.file_type().is_dir()
                {
                    let link_target = PathBuf::from("../lib/hya/current/bin").join(&name);
                    bail!(
                        "atomically replace symlink {} -> {}: Is a directory",
                        dst.display(),
                        link_target.display()
                    );
                }
            }
        }
    }
    if has_bins {
        preflight_writable_dir(&prefix_bin, "release entry points")?;
    }
    let rel_bundles = release_dir.join("bundles");
    let live_bundles = prefix.join("bundles");
    let mut has_shipped_sources = false;
    if rel_bundles.is_dir() {
        for ent in fs::read_dir(&rel_bundles)
            .with_context(|| format!("read release bundles {}", rel_bundles.display()))?
        {
            let ent = ent?;
            if is_shipped_bundle_name(&ent.file_name()) && !ent.file_type()?.is_dir() {
                has_shipped_sources = true;
                break;
            }
        }
    }
    if has_shipped_sources
        && let Ok(meta) = fs::symlink_metadata(&live_bundles)
        && !meta.file_type().is_dir()
    {
        bail!(
            "cannot install shipped bundles: {} is not a directory",
            live_bundles.display()
        );
    }
    let mut has_existing_shipped = false;
    if live_bundles.is_dir() {
        for ent in fs::read_dir(&live_bundles)
            .with_context(|| format!("read live bundles {}", live_bundles.display()))?
        {
            let ent = ent?;
            let name = ent.file_name();
            if is_shipped_bundle_name(&name) {
                ensure!(
                    !ent.file_type()?.is_dir(),
                    "cannot replace shipped bundle directory {}",
                    ent.path().display()
                );
                has_existing_shipped = true;
            }
        }
    }
    if has_shipped_sources || has_existing_shipped {
        preflight_writable_dir(&live_bundles, "shipped bundles")?;
    }
    Ok(())
}

/// Validates and atomically activates `release_dir` at `new_target` (relative to `<prefix>/lib/hya`),
/// flipping `previous`, `current`, `<prefix>/bin/*`, and reconciling `<prefix>/bundles/hya-*.hyabundle`.
///
/// Fallible ancillary work (validating entry-point conflicts and staging shipped bundle copies) is
/// prepared before flipping `previous`/`current`. If any live update step fails, prior `current`,
/// `previous`, `bin/*`, and shipped `bundles/hya-*.hyabundle` state is restored.
fn activate_release_at(prefix: &Path, new_target: &Path, release_dir: &Path) -> Result<()> {
    let release_bin = release_dir.join("bin");
    let mut bin_names = Vec::new();
    if release_bin.is_dir() {
        for ent in fs::read_dir(&release_bin)
            .with_context(|| format!("read release bin {}", release_bin.display()))?
        {
            let ent = ent?;
            if !ent.file_type()?.is_dir() {
                bin_names.push(ent.file_name());
            }
        }
    }

    let prefix_bin = prefix.join("bin");
    if !bin_names.is_empty() {
        fs::create_dir_all(&prefix_bin)
            .with_context(|| format!("create {}", prefix_bin.display()))?;
        for name in &bin_names {
            let dst = prefix_bin.join(name);
            if let Ok(meta) = fs::symlink_metadata(&dst)
                && meta.file_type().is_dir()
            {
                let link_target = PathBuf::from("../lib/hya/current/bin").join(name);
                bail!(
                    "atomically replace symlink {} -> {}: Is a directory",
                    dst.display(),
                    link_target.display()
                );
            }
        }
    }

    // Prepare shipped `bundles/hya-*.hyabundle` copies before flipping `previous`/`current`.
    let rel_bundles = release_dir.join("bundles");
    let live_bundles = prefix.join("bundles");
    let mut shipped_sources: Vec<(OsString, PathBuf)> = Vec::new();
    if rel_bundles.is_dir() {
        for ent in fs::read_dir(&rel_bundles)
            .with_context(|| format!("read release bundles {}", rel_bundles.display()))?
        {
            let ent = ent?;
            let name = ent.file_name();
            if is_shipped_bundle_name(&name) && !ent.file_type()?.is_dir() {
                shipped_sources.push((name, ent.path()));
            }
        }
    }

    if !shipped_sources.is_empty() {
        fs::create_dir_all(&live_bundles)
            .with_context(|| format!("create {}", live_bundles.display()))?;
    }

    let mut existing_shipped: Vec<OsString> = Vec::new();
    if live_bundles.is_dir() {
        for ent in fs::read_dir(&live_bundles)
            .with_context(|| format!("read live bundles {}", live_bundles.display()))?
        {
            let ent = ent?;
            let name = ent.file_name();
            if is_shipped_bundle_name(&name) {
                ensure!(
                    !ent.file_type()?.is_dir(),
                    "cannot replace shipped bundle directory {}",
                    ent.path().display()
                );
                existing_shipped.push(name);
            }
        }
    }

    let pid = std::process::id();
    let mut cleanup = TempFilesCleanup(Vec::new());
    let mut staged_bundles: Vec<(OsString, PathBuf)> = Vec::with_capacity(shipped_sources.len());
    for (idx, (name, src)) in shipped_sources.iter().enumerate() {
        let tmp = live_bundles.join(format!(".hya-bundle-stage.{pid}.{idx}"));
        let _ = fs::remove_file(&tmp);
        fs::copy(src, &tmp).with_context(|| {
            format!(
                "stage shipped bundle {} -> {}",
                src.display(),
                tmp.display()
            )
        })?;
        cleanup.0.push(tmp.clone());
        staged_bundles.push((name.clone(), tmp));
    }

    let mut bundle_backups: Vec<(OsString, PathBuf)> = Vec::with_capacity(existing_shipped.len());
    for (idx, name) in existing_shipped.iter().enumerate() {
        let orig = live_bundles.join(name);
        let bak = live_bundles.join(format!(".hya-bundle-bak.{pid}.{idx}"));
        let _ = fs::remove_file(&bak);
        if fs::hard_link(&orig, &bak).is_err() {
            fs::copy(&orig, &bak).with_context(|| {
                format!(
                    "backup shipped bundle {} -> {}",
                    orig.display(),
                    bak.display()
                )
            })?;
        }
        cleanup.0.push(bak.clone());
        bundle_backups.push((name.clone(), bak));
    }

    enum PriorBin {
        Absent,
        Symlink(PathBuf),
        FileBackup(PathBuf),
    }

    let cur_link = install_layout::current_link(prefix);
    let prev_link = install_layout::previous_link(prefix);
    let old_cur_target = fs::read_link(&cur_link).ok();
    let old_prev_target = fs::read_link(&prev_link).ok();

    let mut applied_bins: Vec<(PathBuf, PriorBin)> = Vec::new();
    let mut prev_modified = false;
    let mut cur_modified = false;
    let mut bundles_modified = false;

    let res: Result<()> = (|| {
        for (idx, name) in bin_names.iter().enumerate() {
            let dst = prefix_bin.join(name);
            let target = PathBuf::from("../lib/hya/current/bin").join(name);
            let prior = match fs::symlink_metadata(&dst) {
                Ok(meta) if meta.file_type().is_symlink() => {
                    let existing_target = fs::read_link(&dst)
                        .with_context(|| format!("read symlink {}", dst.display()))?;
                    if existing_target == target {
                        continue;
                    }
                    PriorBin::Symlink(existing_target)
                }
                Ok(meta) if meta.file_type().is_dir() => {
                    bail!(
                        "atomically replace symlink {} -> {}: Is a directory",
                        dst.display(),
                        target.display()
                    );
                }
                Ok(_) => {
                    let bak = prefix_bin.join(format!(".hya-bin-bak.{pid}.{idx}"));
                    let _ = fs::remove_file(&bak);
                    if fs::hard_link(&dst, &bak).is_err() {
                        fs::copy(&dst, &bak).with_context(|| {
                            format!("backup binary {} -> {}", dst.display(), bak.display())
                        })?;
                    }
                    cleanup.0.push(bak.clone());
                    PriorBin::FileBackup(bak)
                }
                Err(e) if e.kind() == ErrorKind::NotFound => PriorBin::Absent,
                Err(e) => return Err(e).with_context(|| format!("stat {}", dst.display())),
            };
            install_layout::atomic_symlink_swap(&dst, &target)?;
            applied_bins.push((dst, prior));
        }

        if let Some(ref old_target) = old_cur_target
            && old_target != new_target
        {
            install_layout::atomic_symlink_swap(&prev_link, old_target)?;
            prev_modified = true;
        }
        install_layout::atomic_symlink_swap(&cur_link, new_target)?;
        cur_modified = true;

        if !staged_bundles.is_empty() || !existing_shipped.is_empty() {
            bundles_modified = true;
            let new_names: BTreeSet<&OsStr> = staged_bundles
                .iter()
                .map(|(name, _)| name.as_os_str())
                .collect();
            for old_name in &existing_shipped {
                if !new_names.contains(old_name.as_os_str()) {
                    let old_path = live_bundles.join(old_name);
                    match fs::remove_file(&old_path) {
                        Ok(()) => {}
                        Err(e) if e.kind() == ErrorKind::NotFound => {}
                        Err(e) => {
                            return Err(e).with_context(|| {
                                format!("remove obsolete shipped bundle {}", old_path.display())
                            });
                        }
                    }
                }
            }
            for (name, tmp) in &staged_bundles {
                let dst = live_bundles.join(name);
                fs::rename(tmp, &dst).with_context(|| {
                    format!(
                        "install shipped bundle {} -> {}",
                        tmp.display(),
                        dst.display()
                    )
                })?;
            }
        }
        Ok(())
    })();

    if res.is_err() {
        if bundles_modified {
            let old_names: BTreeSet<&OsStr> =
                existing_shipped.iter().map(OsString::as_os_str).collect();
            for (name, _) in &staged_bundles {
                if !old_names.contains(name.as_os_str()) {
                    let _ = fs::remove_file(live_bundles.join(name));
                }
            }
            for (name, bak) in &bundle_backups {
                let dst = live_bundles.join(name);
                if fs::rename(bak, &dst).is_err() {
                    let _ = fs::copy(bak, &dst);
                }
            }
        }
        if cur_modified {
            match &old_cur_target {
                Some(old) => {
                    let _ = install_layout::atomic_symlink_swap(&cur_link, old);
                }
                None => {
                    let _ = fs::remove_file(&cur_link);
                }
            }
        }
        if prev_modified {
            match &old_prev_target {
                Some(old) => {
                    let _ = install_layout::atomic_symlink_swap(&prev_link, old);
                }
                None => {
                    let _ = fs::remove_file(&prev_link);
                }
            }
        }
        for (dst, prior) in applied_bins.into_iter().rev() {
            match prior {
                PriorBin::Absent => {
                    let _ = fs::remove_file(&dst);
                }
                PriorBin::Symlink(old) => {
                    let _ = install_layout::atomic_symlink_swap(&dst, &old);
                }
                PriorBin::FileBackup(bak) => {
                    if fs::rename(&bak, &dst).is_err() {
                        let _ = fs::copy(&bak, &dst);
                    }
                }
            }
        }
    }

    drop(cleanup);
    res
}

/// Flips `<prefix>/lib/hya/previous`, `<prefix>/lib/hya/current`, and `<prefix>/bin/*` symlinks
/// atomically to activate `release_id`, and updates optional legacy archive bundles.
fn activate_immutable_release(prefix: &Path, release_id: &str) -> Result<()> {
    let new_target = PathBuf::from("releases").join(release_id);
    let release_dir = install_layout::releases_dir(prefix).join(release_id);
    activate_release_at(prefix, &new_target, &release_dir)
}

/// Rolls back `<prefix>/lib/hya/current` to `<prefix>/lib/hya/previous` using reverse Tier 2
/// online handoff and optional registry snapshot restoration.
async fn run_rollback(
    args: &ReleaseInstallArgs,
    db: Option<&str>,
    progress: &mut ProgressEmitter,
) -> Result<()> {
    progress.emit("rollback", 10, "acquiring update lock", false, None);
    let prep = prepare_release_prefix(args.prefix.as_deref())?;
    let prev_link = install_layout::previous_link(&prep.prefix);
    let cur_link = install_layout::current_link(&prep.prefix);

    let prev_target = fs::read_link(&prev_link).with_context(|| {
        format!(
            "no previous release recorded at {} to roll back to",
            prev_link.display()
        )
    })?;
    let prev_dir = prev_link
        .canonicalize()
        .with_context(|| format!("resolve previous release {}", prev_link.display()))?;
    let prev_exe = prev_dir.join("bin/hya");
    ensure!(
        prev_exe.is_file(),
        "previous release binary missing at {}",
        prev_exe.display()
    );
    let prev_version = install_layout::read_release_manifest(&prev_dir)
        .ok()
        .flatten()
        .map(|m| m.version)
        .filter(|v| !v.is_empty())
        .or_else(|| detect_staged_version(&prev_dir).ok())
        .unwrap_or_else(|| "previous".to_owned());
    progress.set_version(&prev_version);

    // Preflight entry-point, bundle destination, and directory writability conflicts before
    // freezing daemons or mutating the bundle registry.
    validate_activation_targets(&prep.prefix, &prev_dir)?;

    let cur_target = fs::read_link(&cur_link).ok();
    let cur_target_str = cur_target
        .as_ref()
        .map(|p| p.to_string_lossy().into_owned());
    let prev_target_str = prev_target.to_string_lossy().into_owned();

    let saved_rb_path = prep.prefix.join(LAST_ROLLBACK_FILE);
    // Read and decode any existing saved rollback snapshot BEFORE freezing daemons or touching
    // the registry so non-regular entries (dirs/FIFOs/sockets/symlinks) and permission/I/O/parse
    // failures abort cleanly without hanging or deleting the snapshot.
    let snapshot_to_apply: Option<UpdateRegistryRollback> = match ensure_regular_snapshot_path(
        &saved_rb_path,
        "read registry rollback snapshot",
    )? {
        None => None,
        Some(_) => {
            let raw = fs::read(&saved_rb_path).with_context(|| {
                format!(
                    "read registry rollback snapshot {}",
                    saved_rb_path.display()
                )
            })?;
            let rb: UpdateRegistryRollback = serde_json::from_slice(&raw).with_context(|| {
                format!(
                    "parse registry rollback snapshot {}",
                    saved_rb_path.display()
                )
            })?;
            let pair_matches = rb
                .active_release_target
                .as_deref()
                .is_none_or(|bound| cur_target_str.as_deref() == Some(bound))
                && rb
                    .previous_release_target
                    .as_deref()
                    .is_none_or(|bound| prev_target_str == bound);
            if pair_matches {
                if rb.registry_id.is_some() || rb.commit_id.is_some() {
                    let Some(reg) = admin::existing_registry().await? else {
                        bail!(
                            "refusing rollback: saved bundle registry snapshot belongs to a specific registry, but no bundle registry exists in the current data directory"
                        );
                    };
                    let state = reg
                        .identity_snapshot(
                            rb.commit_id.is_some().then_some(rb.committed_generation),
                        )
                        .await?;
                    let actual_identity = state.identity;
                    let live_gen = state.generation;
                    if let Some(expected_reg_id) = rb.registry_id.as_deref() {
                        let actual_reg_id = actual_identity.as_ref().map(|(id, _)| id.as_str());
                        if actual_reg_id != Some(expected_reg_id) {
                            bail!(
                                "refusing rollback: saved bundle registry snapshot belongs to registry {expected_reg_id}, but the active data directory contains a different registry ({})",
                                actual_reg_id.unwrap_or("uninitialized")
                            );
                        }
                    }
                    if let Some(expected_commit) = rb.commit_id.as_deref() {
                        let actual_commit = actual_identity
                            .as_ref()
                            .map(|(_, c)| c.as_str())
                            .unwrap_or("");
                        if live_gen < rb.committed_generation
                            || (live_gen == rb.committed_generation
                                && actual_commit != expected_commit)
                        {
                            bail!(
                                "refusing rollback: saved bundle registry snapshot commit {expected_commit} (gen {}) does not match active registry commit {} (gen {live_gen})",
                                rb.committed_generation,
                                if actual_commit.is_empty() {
                                    "uninitialized"
                                } else {
                                    actual_commit
                                }
                            );
                        }
                        if live_gen > rb.committed_generation
                            && state.history_commit.as_deref() != Some(expected_commit)
                        {
                            bail!(
                                "refusing rollback: saved bundle registry snapshot commit {expected_commit} (gen {}) is not an ancestor of active registry commit {} (gen {live_gen}); history at gen {}: {}",
                                rb.committed_generation,
                                if actual_commit.is_empty() {
                                    "uninitialized"
                                } else {
                                    actual_commit
                                },
                                rb.committed_generation,
                                state
                                    .history_commit
                                    .as_deref()
                                    .filter(|c| !c.is_empty())
                                    .unwrap_or("none")
                            );
                        }
                    }
                }
                Some(rb)
            } else {
                tracing::warn!(
                    bound_active = ?rb.active_release_target,
                    bound_previous = ?rb.previous_release_target,
                    current = ?cur_target_str,
                    previous = %prev_target_str,
                    "skipping saved bundle registry rollback (snapshot belongs to a different release pair)"
                );
                None
            }
        }
    };

    let running = running_servers(db).await?;
    if !running.is_empty() {
        progress.emit("freezing", 25, "freezing running daemons", false, None);
        freeze_running_daemons(&running, UPDATE_FREEZE_TTL_SECS).await;
    }

    // Restore the saved bundle registry snapshot if generation still matches, retaining the
    // inverse snapshot so we can persist it for a subsequent rollback or compensate on failure.
    // Genuine CAS mismatches are skipped cleanly; non-CAS errors abort and thaw without deleting
    // the snapshot file.
    let mut inverse_registry_rb: Option<UpdateRegistryRollback> = None;
    if let Some(rb) = snapshot_to_apply {
        progress.emit(
            "rollback",
            40,
            "restoring bundle registry snapshot",
            false,
            None,
        );
        let apply_res = async {
            if let Some(reg) = admin::existing_registry().await? {
                match reg.rollback_update_plan_checked(&rb).await? {
                    RollbackApplyOutcome::Restored(mut inv) => {
                        inv.active_release_target = Some(prev_target_str.clone());
                        inv.previous_release_target = cur_target_str.clone();
                        return Ok(Some(inv));
                    }
                    RollbackApplyOutcome::RegistryIdentityMismatch { expected, actual } => {
                        bail!(
                            "refusing rollback: saved bundle registry snapshot belongs to registry {expected}, not active registry {actual}"
                        );
                    }
                    RollbackApplyOutcome::CommitIdentityMismatch {
                        expected,
                        actual,
                        expected_generation,
                        actual_generation,
                        history_commit,
                    } => {
                        if actual_generation > expected_generation {
                            bail!(
                                "refusing rollback: saved bundle registry snapshot commit {expected} (gen {expected_generation}) is not an ancestor of active registry commit {actual} (gen {actual_generation}); history at gen {expected_generation}: {}",
                                history_commit.as_deref().unwrap_or("none")
                            );
                        }
                        bail!(
                            "refusing rollback: saved bundle registry snapshot commit {expected} (gen {expected_generation}) does not match active registry commit {actual} (gen {actual_generation})"
                        );
                    }
                    RollbackApplyOutcome::GenerationMismatch { expected, actual } => {
                        tracing::warn!(
                            expected,
                            actual,
                            "skipping saved bundle registry rollback (registry moved on)"
                        );
                    }
                }
            }
            Ok::<Option<UpdateRegistryRollback>, anyhow::Error>(None)
        }
        .await;
        match apply_res {
            Ok(inv) => inverse_registry_rb = inv,
            Err(err) => {
                thaw_running_daemons(&running).await;
                return Err(err.context("failed to apply saved bundle registry rollback snapshot"));
            }
        }
    }

    let cur_for_comp = cur_target_str.clone();
    let prev_for_comp = prev_target_str.clone();
    let compensate_registry = |inv: Option<UpdateRegistryRollback>, saved_path: PathBuf| async move {
        let Some(inv) = inv else {
            return Ok::<(), anyhow::Error>(());
        };
        if let Some(reg) = admin::existing_registry().await? {
            let mut fresh_rb = reg.rollback_update_plan(&inv).await?;
            fresh_rb.active_release_target = cur_for_comp;
            fresh_rb.previous_release_target = Some(prev_for_comp);
            // Keep the saved rollback file generation-aligned for a future retry; propagate any
            // persistence failure instead of silently leaving a stale generation on disk.
            let bytes = serde_json::to_vec_pretty(&fresh_rb)
                .context("serialize refreshed registry rollback snapshot")?;
            write_private_bytes_atomic(&saved_path, &bytes).with_context(|| {
                format!(
                    "persist refreshed registry rollback snapshot {}",
                    saved_path.display()
                )
            })?;
        }
        Ok(())
    };

    if !running.is_empty() {
        progress.emit(
            "handoff",
            60,
            "switching running daemons back to previous release",
            false,
            None,
        );
        if let Err((err, switched)) = canary_upgrade_servers(
            &prev_exe,
            &running,
            Duration::from_secs(args.drain_timeout),
            args.allow_restart_in_session,
            args.json_progress,
        )
        .await
        {
            let mut comp_errs = Vec::new();
            if let Err(e) = compensate_registry(inverse_registry_rb, saved_rb_path.clone()).await {
                comp_errs.push(format!("compensate bundle registry: {e:#}"));
            }
            if !switched.is_empty()
                && let Ok(cur_dir) = cur_link.canonicalize()
                && let Err(e) = reverse_hot_rollback_servers(
                    &cur_dir.join("bin/hya"),
                    &switched,
                    args.allow_restart_in_session,
                    args.json_progress,
                )
                .await
            {
                comp_errs.push(format!("{e:#}"));
            }
            thaw_running_daemons(&running).await;
            if comp_errs.is_empty() {
                return Err(err.context("failed to hand off running daemons to previous release"));
            }
            return Err(err.context(format!(
                "failed to hand off running daemons to previous release ({})",
                comp_errs.join("; ")
            )));
        }
    }

    progress.emit(
        "activating",
        85,
        "swapping current and previous symlinks",
        false,
        None,
    );
    let saved_rb_bak = prep
        .prefix
        .join(format!("{LAST_ROLLBACK_FILE}.bak.{}", std::process::id()));
    let mut saved_rb_had_prior = false;
    let mut saved_rb_replaced = false;
    let activate_res = (|| -> Result<()> {
        if let Some(ref inv) = inverse_registry_rb {
            let bytes = serde_json::to_vec_pretty(inv)
                .context("serialize inverse registry rollback snapshot")?;
            if ensure_regular_snapshot_path(
                &saved_rb_path,
                "persist inverse registry rollback snapshot",
            )?
            .is_some()
            {
                let _ = fs::remove_file(&saved_rb_bak);
                if fs::hard_link(&saved_rb_path, &saved_rb_bak).is_err() {
                    fs::copy(&saved_rb_path, &saved_rb_bak).with_context(|| {
                        format!(
                            "backup prior rollback snapshot {} -> {}",
                            saved_rb_path.display(),
                            saved_rb_bak.display()
                        )
                    })?;
                }
                saved_rb_had_prior = true;
            }
            write_private_bytes_atomic(&saved_rb_path, &bytes)?;
            saved_rb_replaced = true;
        }
        activate_release_at(&prep.prefix, &prev_target, &prev_dir)?;
        Ok(())
    })();
    if let Err(err) = activate_res {
        if saved_rb_replaced {
            if saved_rb_had_prior {
                if fs::rename(&saved_rb_bak, &saved_rb_path).is_err() {
                    let _ = fs::copy(&saved_rb_bak, &saved_rb_path);
                }
            } else {
                let _ = fs::remove_file(&saved_rb_path);
            }
        }
        let _ = fs::remove_file(&saved_rb_bak);
        let mut comp_errs = Vec::new();
        if let Err(e) = compensate_registry(inverse_registry_rb, saved_rb_path.clone()).await {
            comp_errs.push(format!("compensate bundle registry: {e:#}"));
        }
        if !running.is_empty() {
            if let Ok(cur_dir) = cur_link.canonicalize()
                && let Err(e) = reverse_hot_rollback_servers(
                    &cur_dir.join("bin/hya"),
                    &running,
                    args.allow_restart_in_session,
                    args.json_progress,
                )
                .await
            {
                comp_errs.push(format!("{e:#}"));
            }
            thaw_running_daemons(&running).await;
        }
        if comp_errs.is_empty() {
            return Err(err);
        }
        return Err(err.context(comp_errs.join("; ")));
    }
    let _ = fs::remove_file(&saved_rb_bak);
    if inverse_registry_rb.is_none() {
        let _ = fs::remove_file(&saved_rb_path);
    }
    progress.emit(
        "complete",
        100,
        &format!("rolled back to hya {prev_version}"),
        true,
        None,
    );
    if !args.json_progress {
        println!("Rolled back to hya {prev_version}");
    }
    Ok(())
}

/// If a failed follow-up upgrade committed a registry plan (`plan_path` -> `rb_path`) and then
/// compensated it via `update-preflight --rollback <rb_path>`, and `saved_rb` holds the prior
/// upgrade's rollback snapshot whose `committed_generation` matched `plan.expected_generation`
/// AND the live registry is now at `new_rb.committed_generation + 1`, rebase `saved_rb`'s
/// `committed_generation` to `new_rb.committed_generation + 1` while preserving strict CAS.
async fn rebase_prior_rollback_after_compensation(
    saved_rb: &Path,
    plan_path: &Path,
    rb_path: &Path,
) -> Result<()> {
    if ensure_regular_snapshot_path(saved_rb, "rebase prior rollback snapshot")?.is_none() {
        return Ok(());
    }
    let Ok(plan_bytes) = fs::read(plan_path) else {
        return Ok(());
    };
    let Ok(plan) = serde_json::from_slice::<UpdatePreflightPlan>(&plan_bytes) else {
        return Ok(());
    };
    let Ok(new_rb_bytes) = fs::read(rb_path) else {
        return Ok(());
    };
    let Ok(new_rb) = serde_json::from_slice::<UpdateRegistryRollback>(&new_rb_bytes) else {
        return Ok(());
    };
    let prior_bytes = fs::read(saved_rb)
        .with_context(|| format!("read prior rollback snapshot {}", saved_rb.display()))?;
    let Ok(mut prior_rb) = serde_json::from_slice::<UpdateRegistryRollback>(&prior_bytes) else {
        return Ok(());
    };
    let expected_post_gen = new_rb.committed_generation.saturating_add(1);
    let commit_chain_matches = match (&prior_rb.commit_id, &new_rb.previous_commit_id) {
        (Some(prior_c), Some(prev_c)) => prior_c == prev_c,
        (None, _) => true,
        (Some(_), None) => false,
    };
    if prior_rb.committed_generation != plan.expected_generation
        || new_rb.committed_generation != plan.expected_generation.saturating_add(1)
        || !commit_chain_matches
        || (prior_rb.registry_id.is_some()
            && new_rb.registry_id.is_some()
            && prior_rb.registry_id != new_rb.registry_id)
    {
        return Ok(());
    }
    let Some(reg) = admin::existing_registry().await? else {
        return Ok(());
    };
    let state = reg.identity_snapshot(None).await?;
    if let Some(expected_id) = prior_rb.registry_id.as_deref()
        && state.identity.as_ref().map(|(id, _)| id.as_str()) != Some(expected_id)
    {
        return Ok(());
    }
    if state.generation != expected_post_gen {
        return Ok(());
    }
    prior_rb.committed_generation = expected_post_gen;
    if let Some((reg_id, commit_id)) = state.identity {
        prior_rb.registry_id = Some(reg_id);
        if !commit_id.is_empty() {
            prior_rb.commit_id = Some(commit_id);
        }
    }
    let updated = serde_json::to_vec_pretty(&prior_rb)
        .context("serialize rebased prior registry rollback snapshot")?;
    write_private_bytes_atomic(saved_rb, &updated).with_context(|| {
        format!(
            "persist rebased prior registry rollback snapshot {}",
            saved_rb.display()
        )
    })
}

async fn run_upgrade(
    args: &ReleaseInstallArgs,
    db: Option<&str>,
    bundles_mode: UpdateBundlesMode,
    progress: &mut ProgressEmitter,
) -> Result<()> {
    progress.emit(
        "checking",
        5,
        "preparing install prefix and verifying release",
        false,
        None,
    );
    let prep = prepare_release_prefix(args.prefix.as_deref())?;
    let requested = args
        .version
        .as_ref()
        .map(OsString::from)
        .or_else(|| std::env::var_os("HYA_VERSION"))
        .unwrap_or_default();

    let verified = official_sums(&requested).await?;
    if let Some(ref v) = verified {
        progress.set_version(v.version.strip_prefix('v').unwrap_or(&v.version));
    }

    progress.emit(
        "staging",
        20,
        "staging immutable release directory",
        false,
        None,
    );
    let staged = stage_immutable_release(&prep.prefix, &requested, args.force, verified.as_ref())?;
    // Do this before preflight takes its generation snapshot, including on a no-op update.
    if args.prefix.is_none() && bundles_mode != UpdateBundlesMode::None {
        crate::bundle_tooling::cli::retirement::check(
            None,
            args.registry.as_deref(),
            &crate::resolve_default_db(db)?,
            &crate::daemon::find_backend,
        )
        .await;
    }
    let Some(mut staged) = staged else {
        // Release is already installed; reconcile bundles if requested and not using --prefix.
        if args.prefix.is_none() && bundles_mode != UpdateBundlesMode::None {
            let tmp = tempfile::tempdir()?;
            let plan_path = tmp.path().join("plan.json");
            let pf_args = UpdatePreflightArgs {
                staging_dir: Some(tmp.path().join("bundles")),
                registry: args.registry.clone(),
                from_source: args.from_source,
                auto_toolchain: args.auto_toolchain,
                yes: args.yes,
                no_bundles: args.no_bundles,
                ..Default::default()
            };
            preflight_plan(&pf_args, &plan_path, bundles_mode).await?;
            preflight_commit(&plan_path, None, false).await?;
        }
        progress.emit("complete", 100, "already up to date", true, None);
        return Ok(());
    };
    progress.set_version(&staged.version);

    let new_exe = staged.release_dir.join("bin/hya");
    let old_exe = install_layout::active_release_root_in_prefix(&prep.prefix)
        .map(|r| r.join("bin/hya"))
        .filter(|p| p.is_file())
        .or_else(|| {
            let bin = prep.prefix.join("bin/hya");
            bin.is_file().then_some(bin)
        })
        .or_else(|| std::env::current_exe().ok());

    // Phase 2: Lock-free `update-preflight --plan` (with automatic fallback to legacy 1-byte UDS
    // when downgrading to an older release binary that predates `--plan`).
    progress.emit("preflight", 40, "planning bundle upgrades", false, None);
    let pf_tmp = tempfile::tempdir()?;
    let plan_path = pf_tmp.path().join("plan.json");
    let rb_path = pf_tmp.path().join("rollback.json");
    let bundle_stage_dir = pf_tmp.path().join("staged-bundles");

    let mut plan_cmd = Command::new(&new_exe);
    if let Some(c) = crate::app::config::selected_config_path() {
        plan_cmd.arg("--config").arg(std::path::absolute(&c)?);
    }
    plan_cmd
        .args(["update-preflight", "--plan"])
        .arg(&plan_path)
        .args(["--bundles", bundles_mode.as_str()])
        .arg("--staging-dir")
        .arg(&bundle_stage_dir);
    let manifest_in_release = staged.release_dir.join(RELEASE_MANIFEST_FILE);
    if manifest_in_release.is_file() {
        plan_cmd.arg("--manifest").arg(&manifest_in_release);
    }
    if let Some(r) = &args.registry {
        plan_cmd.args(["--registry", r]);
    }
    for (on, f) in [
        (args.from_source, "--from-source"),
        (args.auto_toolchain, "--auto-toolchain"),
        (args.yes, "--yes"),
    ] {
        if on {
            plan_cmd.arg(f);
        }
    }

    let plan_out = plan_cmd
        .output()
        .await
        .context("start staged hya update-preflight --plan")?;
    let plan_stderr = String::from_utf8_lossy(&plan_out.stderr);
    let legacy_preflight = !plan_out.status.success()
        && (plan_stderr.contains("unexpected argument '--plan'")
            || plan_stderr.contains("unrecognized"));

    let running = running_servers(db).await?;

    if legacy_preflight {
        return finish_with_legacy_preflight(
            args,
            &prep,
            &mut staged,
            &new_exe,
            old_exe.as_deref(),
            &running,
            progress,
        )
        .await;
    }

    if !plan_out.status.success() {
        if !args.json_progress {
            let _ = std::io::Write::write_all(&mut std::io::stderr(), &plan_out.stderr);
        }
        bail!(
            "staged hya update-preflight --plan failed ({}): {}",
            plan_out.status,
            plan_stderr.trim()
        );
    }

    // Preflight activation destinations and rollback snapshot path writability/readability BEFORE
    // freezing daemons or committing the bundle registry so permission/conflict failures abort
    // without advancing registry generation or invalidating a prior rollback snapshot.
    validate_activation_targets(&prep.prefix, &staged.release_dir)?;
    let saved_rb = prep.prefix.join(LAST_ROLLBACK_FILE);
    let plan_has_entries = fs::read(&plan_path)
        .ok()
        .and_then(|b| serde_json::from_slice::<UpdatePreflightPlan>(&b).ok())
        .is_some_and(|p| !p.entries.is_empty());
    if ensure_regular_snapshot_path(
        &saved_rb,
        "cannot replace or remove registry rollback snapshot",
    )?
    .is_some()
        && plan_has_entries
    {
        fs::File::open(&saved_rb)
            .with_context(|| format!("read prior rollback snapshot {}", saved_rb.display()))?;
    }

    // Phase 3: Freeze running daemons, then execute microsecond CAS `update-preflight --commit`.
    if !running.is_empty() {
        progress.emit(
            "freezing",
            55,
            "freezing running daemon reloaders",
            false,
            None,
        );
        freeze_running_daemons(&running, UPDATE_FREEZE_TTL_SECS).await;
    }

    progress.emit(
        "committing",
        62,
        "committing bundle registry plan",
        false,
        None,
    );
    let mut commit_cmd = Command::new(&new_exe);
    if let Some(c) = crate::app::config::selected_config_path() {
        commit_cmd.arg("--config").arg(std::path::absolute(&c)?);
    }
    commit_cmd
        .args(["update-preflight", "--commit"])
        .arg(&plan_path)
        .arg("--rollback-out")
        .arg(&rb_path)
        .arg("--defer-archive-gc");
    let commit_out = commit_cmd
        .output()
        .await
        .context("run staged hya update-preflight --commit")?;
    if !commit_out.status.success() {
        thaw_running_daemons(&running).await;
        let stderr = String::from_utf8_lossy(&commit_out.stderr);
        bail!(
            "staged hya update-preflight --commit failed ({}): {}",
            commit_out.status,
            stderr.trim()
        );
    }
    let has_registry_rollback = rb_path.is_file();

    // Phase 4: Staged Canary Handoff — upgrade all running daemons BEFORE flipping `current`!
    if !running.is_empty() {
        progress.emit(
            "handoff",
            75,
            "performing zero-downtime Tier 2 daemon handoff",
            false,
            None,
        );
        if let Err((err, _switched)) = canary_upgrade_servers(
            &new_exe,
            &running,
            Duration::from_secs(args.drain_timeout),
            args.allow_restart_in_session,
            args.json_progress,
        )
        .await
        {
            progress.emit(
                "rollback",
                80,
                "handoff failed; rolling back daemons and bundle registry",
                false,
                None,
            );
            let mut rb_errs = Vec::new();
            if has_registry_rollback {
                let mut rb_cmd = Command::new(&new_exe);
                if let Some(c) = crate::app::config::selected_config_path() {
                    rb_cmd.arg("--config").arg(std::path::absolute(&c)?);
                }
                rb_cmd
                    .args(["update-preflight", "--rollback"])
                    .arg(&rb_path);
                match rb_cmd.status().await {
                    Ok(st) if st.success() => {
                        let saved_rb = prep.prefix.join(LAST_ROLLBACK_FILE);
                        if let Err(e) = rebase_prior_rollback_after_compensation(
                            &saved_rb, &plan_path, &rb_path,
                        )
                        .await
                        {
                            rb_errs.push(format!("refresh prior rollback snapshot: {e:#}"));
                        }
                    }
                    Ok(st) => rb_errs.push(format!("restore bundle registry ({st})")),
                    Err(e) => rb_errs.push(format!("restore bundle registry: {e:#}")),
                }
            }
            if let Some(ref prev_bin) = old_exe {
                if let Err(e) = reverse_hot_rollback_servers(
                    prev_bin,
                    &running,
                    args.allow_restart_in_session,
                    args.json_progress,
                )
                .await
                {
                    rb_errs.push(format!("{e:#}"));
                }
            } else {
                rb_errs.push("previous binary unavailable for reverse rollback".to_owned());
            }
            thaw_running_daemons(&running).await;
            if rb_errs.is_empty() {
                return Err(err.context("restored previous hya release and bundle registry"));
            }
            return Err(err.context(rb_errs.join("; ")));
        }
    }

    // Phase 5: Durably persist any registry rollback snapshot, migrate any legacy flat prefix,
    // and atomically flip `previous`, `current`, `bin/*`, and shipped `bundles/`.
    progress.emit(
        "activating",
        90,
        "atomically switching active release symlinks",
        false,
        None,
    );
    let saved_rb_bak = prep
        .prefix
        .join(format!("{LAST_ROLLBACK_FILE}.bak.{}", std::process::id()));
    let mut saved_rb_had_prior_file = false;
    let mut saved_rb_modified = false;
    let activate_res = (|| -> Result<()> {
        let _ = install_layout::migrate_legacy_prefix_if_needed(&prep.prefix)?;
        if ensure_regular_snapshot_path(
            &saved_rb,
            "cannot replace or remove registry rollback snapshot",
        )?
        .is_some()
        {
            let _ = fs::remove_file(&saved_rb_bak);
            if fs::hard_link(&saved_rb, &saved_rb_bak).is_err() {
                fs::copy(&saved_rb, &saved_rb_bak).with_context(|| {
                    format!(
                        "backup prior rollback snapshot {} -> {}",
                        saved_rb.display(),
                        saved_rb_bak.display()
                    )
                })?;
            }
            saved_rb_had_prior_file = true;
        }
        if has_registry_rollback {
            let old_cur_target = fs::read_link(install_layout::current_link(&prep.prefix)).ok();
            let raw = fs::read(&rb_path)
                .with_context(|| format!("read rollback snapshot {}", rb_path.display()))?;
            let mut rb: UpdateRegistryRollback = serde_json::from_slice(&raw)
                .with_context(|| format!("parse rollback snapshot {}", rb_path.display()))?;
            rb.active_release_target = Some(format!("releases/{}", staged.release_id));
            rb.previous_release_target = old_cur_target.map(|p| p.to_string_lossy().into_owned());
            let bytes = serde_json::to_vec_pretty(&rb)
                .context("serialize bound registry rollback snapshot")?;
            write_private_bytes_atomic(&saved_rb, &bytes)?;
            saved_rb_modified = true;
        } else if saved_rb_had_prior_file {
            fs::remove_file(&saved_rb).with_context(|| {
                format!(
                    "remove stale registry rollback snapshot {}",
                    saved_rb.display()
                )
            })?;
            saved_rb_modified = true;
        }
        activate_immutable_release(&prep.prefix, &staged.release_id)?;
        Ok(())
    })();
    if let Err(err) = activate_res {
        if saved_rb_modified {
            if saved_rb_had_prior_file {
                if fs::rename(&saved_rb_bak, &saved_rb).is_err() {
                    let _ = fs::copy(&saved_rb_bak, &saved_rb);
                }
            } else {
                let _ = fs::remove_file(&saved_rb);
            }
        }
        let _ = fs::remove_file(&saved_rb_bak);
        if has_registry_rollback || !running.is_empty() {
            progress.emit(
                "rollback",
                92,
                "activation failed; rolling back daemons and bundle registry",
                false,
                None,
            );
            let mut rb_errs = Vec::new();
            if has_registry_rollback {
                let mut rb_cmd = Command::new(&new_exe);
                if let Some(c) = crate::app::config::selected_config_path() {
                    rb_cmd.arg("--config").arg(std::path::absolute(&c)?);
                }
                rb_cmd
                    .args(["update-preflight", "--rollback"])
                    .arg(&rb_path);
                match rb_cmd.status().await {
                    Ok(st) if st.success() => {
                        let saved_rb = prep.prefix.join(LAST_ROLLBACK_FILE);
                        if let Err(e) = rebase_prior_rollback_after_compensation(
                            &saved_rb, &plan_path, &rb_path,
                        )
                        .await
                        {
                            rb_errs.push(format!("refresh prior rollback snapshot: {e:#}"));
                        }
                    }
                    Ok(st) => rb_errs.push(format!("restore bundle registry ({st})")),
                    Err(e) => rb_errs.push(format!("restore bundle registry: {e:#}")),
                }
            }
            if !running.is_empty() {
                if let Some(ref prev_bin) = old_exe {
                    if let Err(e) = reverse_hot_rollback_servers(
                        prev_bin,
                        &running,
                        args.allow_restart_in_session,
                        args.json_progress,
                    )
                    .await
                    {
                        rb_errs.push(format!("{e:#}"));
                    }
                } else {
                    rb_errs.push("previous binary unavailable for reverse rollback".to_owned());
                }
                thaw_running_daemons(&running).await;
            }
            if !rb_errs.is_empty() {
                return Err(err.context(rb_errs.join("; ")));
            }
        }
        return Err(err);
    }
    let _ = fs::remove_file(&saved_rb_bak);
    staged.committed = true;

    // Phase 6/7: Lease-gated GC (releases + unreferenced runtimes + deferred archives if no leases).
    let _ = install_layout::gc_releases_locked(&prep.prefix);
    if !install_layout::has_other_active_release_leases(&prep.prefix)
        && let Ok(Some(reg)) = admin::existing_registry().await
    {
        let _ = reg
            .reclaim_unreferenced_archives_for_prefix(Some(&prep.prefix))
            .await;
    }

    progress.emit(
        "complete",
        100,
        &format!("updated to hya {}", staged.version),
        true,
        None,
    );
    if !args.json_progress {
        println!(
            "Updated hya to {} ({})",
            staged.version,
            prep.prefix.join("bin/hya").display()
        );
    }
    Ok(())
}

/// Fallback orchestration when installing/downgrading to an older release whose
/// `update-preflight` speaks only the legacy 1-byte Unix socket handshake.
async fn finish_with_legacy_preflight(
    args: &ReleaseInstallArgs,
    prep: &PreparedPrefix,
    staged: &mut StagedImmutableRelease,
    new_exe: &Path,
    old_exe: Option<&Path>,
    running: &[Running],
    progress: &mut ProgressEmitter,
) -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let spath = tmp.path().join("update.sock");
    let lis = UnixListener::bind(&spath)?;
    let mut cmd = Command::new(new_exe);
    if let Some(c) = crate::app::config::selected_config_path() {
        cmd.arg("--config").arg(std::path::absolute(&c)?);
    }
    cmd.arg("update-preflight").arg(&spath);
    if let Some(r) = &args.registry {
        cmd.args(["--registry", r]);
    }
    for (on, f) in [
        (args.from_source, "--from-source"),
        (args.auto_toolchain, "--auto-toolchain"),
        (args.yes, "--yes"),
    ] {
        if on {
            cmd.arg(f);
        }
    }
    let mut child = cmd.spawn().context("start legacy staged hya preflight")?;
    let (mut sock, _) = tokio::select! {
        r = lis.accept() => r?,
        s = child.wait() => bail!("staged hya could not start update preflight ({})", s?),
    };
    if let Err(e) = recv_ok(&mut sock, "preflight").await {
        let _ = finish_ho(sock, child, false).await;
        return Err(e);
    }

    if !running.is_empty() {
        freeze_running_daemons(running, UPDATE_FREEZE_TTL_SECS).await;
    }
    let commit = async {
        sock.write_u8(PROCEED).await?;
        recv_ok(&mut sock, "bundle registry commit").await
    }
    .await;
    if let Err(e) = commit {
        let _ = finish_ho(sock, child, false).await;
        thaw_running_daemons(running).await;
        return Err(e);
    }

    let rr = canary_upgrade_servers(
        new_exe,
        running,
        Duration::from_secs(args.drain_timeout),
        args.allow_restart_in_session,
        args.json_progress,
    )
    .await;
    let reg = finish_ho(sock, child, rr.is_ok()).await;
    match rr {
        Ok(()) => {
            if let Err(e) = reg {
                eprintln!(
                    "hya update: warning: the staged hya failed after the bundle registry commit; keeping the new release: {e:#}"
                );
            }
            activate_immutable_release(&prep.prefix, &staged.release_id)?;
            staged.committed = true;
            let _ = install_layout::gc_releases_locked(&prep.prefix);
            progress.emit(
                "complete",
                100,
                &format!("updated to hya {}", staged.version),
                true,
                None,
            );
            Ok(())
        }
        Err((err, _switched)) => {
            if let Some(prev_bin) = old_exe {
                let _ = reverse_hot_rollback_servers(
                    prev_bin,
                    running,
                    args.allow_restart_in_session,
                    args.json_progress,
                )
                .await;
            }
            thaw_running_daemons(running).await;
            Err(err.context("restored previous hya release and bundle registry"))
        }
    }
}

#[cfg(test)]
#[path = "../tests/fixtures/sigstore.rs"]
#[allow(clippy::unwrap_used)]
mod sigstore_fixture;

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn staged_opentui_repairs_a_truncated_pool_entry_before_linking() {
        let tmp = tempfile::tempdir().unwrap();
        let prefix = tmp.path();
        let target = "x86_64-unknown-linux-gnu";
        let (pkg, lib) = opentui_pkg_info(target).unwrap();
        let bytes = b"complete staged library";
        let digest = hex::encode(Sha256::digest(bytes));
        let pooled = install_layout::runtimes_dir(prefix)
            .join("opentui")
            .join(format!("0.5.12-{pkg}-{}", &digest[..16]));
        fs::create_dir_all(&pooled).unwrap();
        fs::write(pooled.join(LEASE_FILE), b"lease").unwrap();
        let lease = fs::metadata(pooled.join(LEASE_FILE)).unwrap().ino();
        fs::write(pooled.join(lib), &bytes[..4]).unwrap();
        fs::write(pooled.join("package.json"), b"{").unwrap();
        let old_link = prefix.join("old-library");
        fs::hard_link(pooled.join(lib), &old_link).unwrap();

        let stage = |name: &str| {
            let root = install_layout::releases_dir(prefix).join(name);
            let path = root.join(opentui_lib_rel(target).unwrap());
            let dir = path.parent().unwrap();
            fs::create_dir_all(dir).unwrap();
            fs::write(&path, bytes).unwrap();
            fs::write(dir.join("package.json"), b"{}").unwrap();
            deduplicate_staged_runtimes(prefix, &root, target).unwrap();
            assert!(dir.is_symlink());
            assert_eq!(dir.canonicalize().unwrap(), pooled.canonicalize().unwrap());
            assert_eq!(fs::read(path).unwrap(), bytes);
            assert_eq!(fs::read(pooled.join("package.json")).unwrap(), b"{}");
            assert_eq!(fs::metadata(pooled.join(LEASE_FILE)).unwrap().ino(), lease);
            fs::metadata(pooled.join(lib)).unwrap().ino()
        };

        let repaired = stage("first");
        assert_eq!(fs::read(old_link).unwrap(), &bytes[..4]);
        assert_eq!(stage("second"), repaired);
    }

    #[test]
    fn failed_binary_activation_leaves_hya_runnable() {
        let root = tempfile::tempdir().unwrap();
        let prefix = root.path().to_path_buf();
        let dir = prefix.join(".hya-update-stage.t");
        let bin = prefix.join("bin/hya");
        fs::create_dir_all(bin.parent().unwrap()).unwrap();
        fs::write(&bin, "#!/bin/sh\necho old\n").unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
        let mut act = ReleaseSwap {
            _lock: File::create(prefix.join(".hya-update.lock")).unwrap(),
            prefix,
            dir,
            swaps: Vec::new(),
            clean_up: true,
        };
        assert!(act.swap_one("bin/hya".into(), true).is_err());
        let out = StdCommand::new(&bin).output().unwrap();
        assert!(out.status.success());
        assert_eq!(out.stdout, b"old\n");
        act.rollback().unwrap();
    }

    #[test]
    fn prefix_resolution_and_swap_rollback() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (prefix, stage) = (root.join("prefix"), root.join("prefix/.hya-update-stage.t"));
        for (p, c) in [
            (prefix.join("bin/hya"), "v1"),
            (prefix.join("bin/other"), "keep"),
            (prefix.join("lib/hya/v"), "1"),
            (stage.join("bin/hya"), "v2"),
            (stage.join("bin/extra"), "new"),
            (stage.join("lib/hya/v"), "2"),
        ] {
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, c).unwrap();
        }
        assert_eq!(
            resolve_install_prefix(&prefix.join("bin/hya")).unwrap(),
            prefix
        );
        assert_eq!(
            resolve_install_prefix(&prefix.join("lib/hya/releases/0.65.0-abcd/bin/hya")).unwrap(),
            prefix
        );
        assert!(resolve_install_prefix(&root.join("prefix/lib/hya/v")).is_err());
        let lock = File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .open(prefix.join(".hya-update.lock"))
            .unwrap();
        let mut act = ReleaseSwap {
            prefix: prefix.clone(),
            dir: stage,
            _lock: lock,
            swaps: Vec::new(),
            clean_up: true,
        };
        act.swap().unwrap();
        assert_eq!(fs::read_to_string(prefix.join("bin/hya")).unwrap(), "v2");
        act.rollback().unwrap();
        assert_eq!(fs::read_to_string(prefix.join("bin/hya")).unwrap(), "v1");
        assert_eq!(
            fs::read_to_string(prefix.join("bin/other")).unwrap(),
            "keep"
        );
        assert!(!prefix.join("bin/extra").exists());
    }

    #[test]
    fn release_sums_need_a_release_workflow_signature_for_the_requested_tag() {
        let bundle = include_str!("../tests/fixtures/release-v0.61.1-abi-sdk.sigstore.json");
        let signed: [u8; 32] =
            hex::decode("5a5da68b54e93bcbeebc023858a25f41740bc95a03ea387d64a542cfc32fc41c")
                .unwrap()
                .try_into()
                .unwrap();
        let (verifier, _) = crate::bundle_trust::cached_bundle_verifier(None).unwrap();
        assert_eq!(
            verify_sums(&verifier, signed, bundle, Some("0.61.1")).unwrap(),
            "v0.61.1"
        );
        let tampered = Sha256::digest(b"tampered SHA256SUMS").into();
        verify_sums(&verifier, tampered, bundle, Some("0.61.1")).unwrap_err();
        let older = verify_sums(&verifier, signed, bundle, Some("0.61.0")).unwrap_err();
        assert_eq!(
            older.to_string(),
            "SHA256SUMS is signed for refs/tags/v0.61.1, not refs/tags/v0.61.0"
        );
    }

    fn release_signature(sums: &[u8], version: &str, dsse: bool) -> (BundleVerifier, String) {
        let tag = format!("refs/tags/v{version}");
        let signer = format!("{REPO}/.github/workflows/release.yml@{tag}");
        let claims = [
            (8, "https://token.actions.githubusercontent.com"),
            (17, "338064108"),
            (12, REPO),
            (9, signer.as_str()),
            (14, tag.as_str()),
            (11, "github-hosted"),
        ];
        let (root, bundle) = sigstore_fixture::signed_fixture(sums, claims, dsse);
        (BundleVerifier::new(&root).unwrap(), bundle)
    }

    #[test]
    fn release_sums_reject_dsse_for_latest_and_explicit_version() {
        let sums = b"synthetic SHA256SUMS";
        let version = env!("CARGO_PKG_VERSION");
        let (verifier, bundle) = release_signature(sums, version, true);
        let digest = Sha256::digest(sums).into();
        let policy = OfficialPolicy::new([REPO], format!("{REPO}/.github/workflows/release.yml"));
        verifier
            .verify_artifact_bundle(digest, &bundle, &policy)
            .unwrap();
        for requested in [None, Some(version)] {
            let err = verify_sums(&verifier, digest, &bundle, requested).unwrap_err();
            assert!(
                err.to_string().contains("DSSE attestations are rejected"),
                "{err}"
            );
        }
    }

    #[test]
    fn release_manifest_sigstore_verification_and_tamper_rejection() {
        let manifest_bytes = br#"{"schema_version":1,"version":"0.65.0","tag":"v0.65.0"}"#;
        let (verifier, bundle) = release_signature(manifest_bytes, "0.65.0", false);
        let digest: [u8; 32] = Sha256::digest(manifest_bytes).into();
        assert_eq!(
            verify_manifest_blob(&verifier, digest, &bundle, Some("0.65.0")).unwrap(),
            "v0.65.0"
        );
        let tampered: [u8; 32] = Sha256::digest(b"tampered manifest").into();
        assert!(verify_manifest_blob(&verifier, tampered, &bundle, Some("0.65.0")).is_err());
        let wrong_tag =
            verify_manifest_blob(&verifier, digest, &bundle, Some("0.64.0")).unwrap_err();
        assert!(
            wrong_tag
                .to_string()
                .contains("release-manifest.json is signed for refs/tags/v0.65.0")
        );
    }

    #[test]
    fn latest_release_requires_semver_at_least_the_running_version() {
        let sums = b"synthetic SHA256SUMS";
        let digest = Sha256::digest(sums).into();
        let older = "0.0.0-0";
        let current = env!("CARGO_PKG_VERSION");
        let (verifier, bundle) = release_signature(sums, older, false);
        let err = verify_sums(&verifier, digest, &bundle, None).unwrap_err();
        assert_eq!(
            err.to_string(),
            format!(
                "signed release {older} is older than running hya {current}; \
                     pass --version {older} to downgrade intentionally"
            )
        );
        assert_eq!(
            verify_sums(&verifier, digest, &bundle, Some(older)).unwrap(),
            format!("v{older}")
        );

        let newer = format!("{}.0.0", Version::parse(current).unwrap().major + 1);
        for version in [current, &newer] {
            let (verifier, bundle) = release_signature(sums, version, false);
            assert_eq!(
                verify_sums(&verifier, digest, &bundle, None).unwrap(),
                format!("v{version}")
            );
        }
        let (verifier, bundle) = release_signature(sums, "01.2.3", false);
        let err = verify_sums(&verifier, digest, &bundle, None).unwrap_err();
        assert!(
            err.to_string().contains("invalid semantic version"),
            "{err}"
        );
    }

    #[test]
    fn latest_release_pins_verified_tag_in_installer() {
        const CHILD: &str = "HYA_TEST_VERIFIED_INSTALLER_CHILD";
        let signed_version = env!("CARGO_PKG_VERSION");
        if std::env::var_os(CHILD).is_none() {
            let out = StdCommand::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "update::tests::latest_release_pins_verified_tag_in_installer",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env("HYA_RELEASES_URL", "file:///nonexistent")
                .env("HYA_TARGET", "fixture")
                .output()
                .unwrap();
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                out.status.success(),
                "{stderr}\n{}",
                String::from_utf8_lossy(&out.stdout)
            );
            assert!(
                stderr.contains(&format!(
                    "hya release v{signed_version} has no archive for fixture"
                )),
                "{stderr}"
            );
            return;
        }

        let sums = format!("{}  hya-0.0.0-fixture.tar.gz\n", "0".repeat(64));
        let (verifier, bundle) = release_signature(sums.as_bytes(), signed_version, false);
        let version = verify_sums(
            &verifier,
            Sha256::digest(sums.as_bytes()).into(),
            &bundle,
            None,
        )
        .unwrap();
        let mut verified = VerifiedRelease {
            version,
            sums: NamedTempFile::new().unwrap(),
            manifest: None,
        };
        verified.sums.write_all(sums.as_bytes()).unwrap();
        let root = tempfile::tempdir().unwrap();
        let prep = prepare_release_prefix(Some(root.path())).unwrap();
        let result = stage_immutable_release(&prep.prefix, OsStr::new(""), false, Some(&verified));
        assert!(
            result.is_err(),
            "the installer accepted a mismatched archive version"
        );
    }

    #[tokio::test]
    async fn update_freeze_and_thaw_frame_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let sock_path = dir.path().join("test.ctl.sock");
        let lis = UnixListener::bind(&sock_path).unwrap();

        let server = tokio::spawn(async move {
            let mut seen = Vec::new();
            for reply in [
                serde_json::json!({"type": "frozen"}),
                serde_json::json!({"type": "thawed"}),
            ] {
                let (mut stream, _) = lis.accept().await.unwrap();
                let mut hdr = [0u8; 4];
                stream.read_exact(&mut hdr).await.unwrap();
                let len = u32::from_be_bytes(hdr) as usize;
                let mut buf = vec![0u8; len];
                stream.read_exact(&mut buf).await.unwrap();
                let req: serde_json::Value = serde_json::from_slice(&buf).unwrap();
                seen.push(req);
                let body = serde_json::to_vec(&reply).unwrap();
                stream
                    .write_all(&(body.len() as u32).to_be_bytes())
                    .await
                    .unwrap();
                stream.write_all(&body).await.unwrap();
            }
            seen
        });

        let r1 = send_control_json(
            &sock_path,
            &serde_json::json!({"type": "update_freeze", "ttl_secs": 60}),
        )
        .await
        .unwrap();
        assert_eq!(r1["type"], "frozen");
        let r2 = send_control_json(&sock_path, &serde_json::json!({"type": "update_thaw"}))
            .await
            .unwrap();
        assert_eq!(r2["type"], "thawed");

        let seen = server.await.unwrap();
        assert_eq!(seen[0]["type"], "update_freeze");
        assert_eq!(seen[0]["ttl_secs"], 60);
        assert_eq!(seen[1]["type"], "update_thaw");
    }

    #[tokio::test]
    async fn in_session_cold_restart_is_blocked_without_opt_in() {
        let dummy = Running {
            launch: crate::daemon::DiscoveredLaunch {
                profile_source: crate::daemon::ProfileLaunchSource::Base,
                explicit_profile: None,
                config: None,
            },
            db: "/tmp/nonexistent.db".to_owned(),
            pid: 1,
        };
        let err = restart_one(Path::new("/bin/false"), &dummy, false, true)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("HYA_TOOL_OWNER"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn activate_immutable_release_flips_current_previous_and_bin() {
        let dir = tempfile::tempdir().unwrap();
        let prefix = dir.path().canonicalize().unwrap();
        for (id, ver) in [("0.64.0-aaaa1111", "0.64.0"), ("0.65.0-bbbb2222", "0.65.0")] {
            let rel = install_layout::releases_dir(&prefix).join(id);
            fs::create_dir_all(rel.join("bin")).unwrap();
            fs::write(rel.join("bin/hya"), format!("#!/bin/sh\necho hya {ver}\n")).unwrap();
            fs::set_permissions(rel.join("bin/hya"), fs::Permissions::from_mode(0o755)).unwrap();
        }
        activate_immutable_release(&prefix, "0.64.0-aaaa1111").unwrap();
        assert_eq!(
            fs::read_link(install_layout::current_link(&prefix)).unwrap(),
            Path::new("releases/0.64.0-aaaa1111")
        );
        assert!(!install_layout::previous_link(&prefix).exists());
        assert_eq!(
            fs::read_link(prefix.join("bin/hya")).unwrap(),
            Path::new("../lib/hya/current/bin/hya")
        );

        activate_immutable_release(&prefix, "0.65.0-bbbb2222").unwrap();
        assert_eq!(
            fs::read_link(install_layout::current_link(&prefix)).unwrap(),
            Path::new("releases/0.65.0-bbbb2222")
        );
        assert_eq!(
            fs::read_link(install_layout::previous_link(&prefix)).unwrap(),
            Path::new("releases/0.64.0-aaaa1111")
        );
    }

    #[test]
    fn failed_activation_preserves_current_and_staged_drop_never_deletes_active_release() {
        let dir = tempfile::tempdir().unwrap();
        let prefix = dir.path().canonicalize().unwrap();
        for (id, ver) in [("0.64.0-aaaa1111", "0.64.0"), ("0.65.0-bbbb2222", "0.65.0")] {
            let rel = install_layout::releases_dir(&prefix).join(id);
            fs::create_dir_all(rel.join("bin")).unwrap();
            fs::create_dir_all(rel.join("bundles")).unwrap();
            for bin in ["hya", "hya-migration"] {
                fs::write(
                    rel.join("bin").join(bin),
                    format!("#!/bin/sh\necho {bin} {ver}\n"),
                )
                .unwrap();
                fs::set_permissions(rel.join("bin").join(bin), fs::Permissions::from_mode(0o755))
                    .unwrap();
            }
            fs::write(rel.join("bundles/hya-shipped.hyabundle"), ver).unwrap();
        }
        activate_immutable_release(&prefix, "0.64.0-aaaa1111").unwrap();
        fs::write(prefix.join("bundles/user-custom.hyabundle"), "keep").unwrap();

        // Replace secondary entry point with a directory to force an activation error.
        fs::remove_file(prefix.join("bin/hya-migration")).unwrap();
        fs::create_dir(prefix.join("bin/hya-migration")).unwrap();

        {
            let staged = StagedImmutableRelease {
                prefix: prefix.clone(),
                release_id: "0.65.0-bbbb2222".to_owned(),
                release_dir: install_layout::releases_dir(&prefix).join("0.65.0-bbbb2222"),
                version: "0.65.0".to_owned(),
                committed: false,
            };
            let err = activate_immutable_release(&prefix, &staged.release_id).unwrap_err();
            assert!(err.to_string().contains("Is a directory"), "{err:#}");
            // Drop `staged` while uncommitted: must cleanly delete 0.65.0 without touching 0.64.0.
        }

        assert_eq!(
            fs::read_link(install_layout::current_link(&prefix)).unwrap(),
            Path::new("releases/0.64.0-aaaa1111")
        );
        assert!(!install_layout::previous_link(&prefix).exists());
        assert!(prefix.join("bin/hya").is_file());
        let out = StdCommand::new(prefix.join("bin/hya")).output().unwrap();
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "hya 0.64.0");
        assert_eq!(
            fs::read_to_string(prefix.join("bundles/hya-shipped.hyabundle")).unwrap(),
            "0.64.0"
        );
        assert_eq!(
            fs::read_to_string(prefix.join("bundles/user-custom.hyabundle")).unwrap(),
            "keep"
        );
        assert!(
            !install_layout::releases_dir(&prefix)
                .join("0.65.0-bbbb2222")
                .exists()
        );

        // Belt-and-suspenders: even if a StagedImmutableRelease with committed=false is dropped
        // while `current` or `previous` targets its directory, Drop must NEVER delete it.
        let active_dir = install_layout::releases_dir(&prefix).join("0.64.0-aaaa1111");
        drop(StagedImmutableRelease {
            prefix: prefix.clone(),
            release_id: "0.64.0-aaaa1111".to_owned(),
            release_dir: active_dir.clone(),
            version: "0.64.0".to_owned(),
            committed: false,
        });
        assert!(
            active_dir.is_dir(),
            "StagedImmutableRelease::drop must never delete an active release"
        );

        // Re-review Finding #3: an unpublished release with a live shared `.lease` flock must
        // NOT be deleted on Drop; cleanup is deferred to lease-gated GC once the lease drops.
        let leased_id = "0.66.0-cccc3333";
        let leased_dir = install_layout::releases_dir(&prefix).join(leased_id);
        fs::create_dir_all(leased_dir.join("bin")).unwrap();
        let leased_bin = leased_dir.join("bin/hya");
        fs::write(&leased_bin, "#!/bin/sh\necho hya 0.66.0\n").unwrap();
        fs::set_permissions(&leased_bin, fs::Permissions::from_mode(0o755)).unwrap();
        let lease_path = leased_dir.join(LEASE_FILE);
        File::create(&lease_path).unwrap();
        fs::write(leased_dir.join(COMPLETE_MARKER), "0.66.0\n").unwrap();

        let lease_file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lease_path)
            .unwrap();
        lease_file.try_lock_shared().unwrap();

        drop(StagedImmutableRelease {
            prefix: prefix.clone(),
            release_id: leased_id.to_owned(),
            release_dir: leased_dir.clone(),
            version: "0.66.0".to_owned(),
            committed: false,
        });
        assert!(
            leased_bin.is_file() && lease_path.is_file(),
            "StagedImmutableRelease::drop must preserve unpublished release while shared lease is held"
        );

        // Once the shared lease drops, lease-gated GC reclaims the unreferenced release.
        drop(lease_file);
        let gc = install_layout::gc_releases(&prefix).unwrap();
        assert!(gc.removed_releases.contains(&leased_id.to_owned()));
        assert!(!leased_dir.exists());
    }
}
