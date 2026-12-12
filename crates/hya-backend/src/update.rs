//! `hya update` & `hya update-preflight`: release staging, atomic swap/rollback, and ABI preflight.
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{ErrorKind, Write as _};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command as StdCommand, Stdio};
use std::time::Duration;

use anyhow::{Context as _, Result, bail, ensure};
use semver::Version;
use sha2::{Digest as _, Sha256};
use sigstore_types::{Bundle, SignatureContent};
use tempfile::NamedTempFile;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{UnixListener, UnixStream};
use tokio::process::Command;

use crate::app::bundle_registry::{BundleRegistry, LoadedBundleRegistrySnapshot, StagedNativeAbi};
use crate::bundle::PreparedRuntimeKind;
use crate::bundle_tooling::admin;
use crate::bundle_tooling::registry::{
    ArtifactTarget, RegistryConfig, source_build::BuildOptions, stage_native_replacement,
};
use crate::bundle_trust::{BundleVerifier, OfficialPolicy};
use crate::cli_args::ReleaseInstallArgs;

const INSTALLER: &str = include_str!("../../../scripts/hya-install.sh");
const PROCEED: u8 = 1;
const STAGE_PREFIX: &str = ".hya-update-stage.";
const SWAP_LIST: &str = "swap.list";
const REPO: &str = "https://github.com/chrono-foundry/hya";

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
    exe.parent()
        .filter(|d| d.file_name() == Some("bin".as_ref()))
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .with_context(|| {
            format!(
                "{} is not in an installed hya's bin directory; \
                 pass --prefix to install a release, or rebuild a source checkout",
                exe.display()
            )
        })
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
                // Keep the installed executable runnable until its replacement is ready.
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
        // Journal for `recover`: every listed path is still staged until its swap moves it live.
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
            // Mark the binary as staged again before atomically restoring the backup.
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

/// Settle the stage `dir` of an update that did not finish (killed, crashed, power loss): a swap
/// that moved every journaled path live is kept, a partial one is undone; then `dir` is removed.
/// Without a journal no swap started.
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
        let rel = PathBuf::from(std::ffi::OsString::from_vec(rel.to_vec()));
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

struct VerifiedRelease {
    version: String,
    sums: NamedTempFile,
}

/// The requested release's SHA256SUMS and tag from the official origin, verified against the keyless
/// Sigstore bundle that release.yml publishes beside it. A mirror (`HYA_RELEASES_URL`, `HYA_REPO`)
/// gets `None` and stays checksum-only.
async fn official_sums(version: &OsStr) -> Result<Option<VerifiedRelease>> {
    let var = |k| std::env::var(k).ok().filter(|v| !v.is_empty());
    // The installer's origin: HYA_RELEASES_URL, else the releases of HYA_REPO.
    let releases = var("HYA_RELEASES_URL").unwrap_or_else(|| {
        let repo = var("HYA_REPO");
        format!(
            "https://github.com/{}/releases",
            repo.as_deref().unwrap_or("chrono-foundry/hya")
        )
    });
    if releases.trim_end_matches('/') != format!("{REPO}/releases") {
        return Ok(None);
    }
    let version = version
        .to_str()
        .context("HYA_VERSION must be valid UTF-8 for official releases")?;
    let version = version.strip_prefix('v').unwrap_or(version);
    let version = (!version.is_empty()).then_some(version);
    let url = match version {
        Some(v) => format!("{REPO}/releases/download/v{v}/SHA256SUMS"),
        None => format!("{REPO}/releases/latest/download/SHA256SUMS"),
    };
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
             Install this release with: curl -fsSL https://hya.ed-aisys.com/install.sh | sh{}",
            version
                .map(|v| format!(" -s -- --version {v}"))
                .unwrap_or_default()
        );
    }
    let bundle = res.error_for_status()?.text().await?;
    let (verifier, _) = crate::app::bundle_registry::cached_bundle_verifier()?;
    let version = verify_sums(&verifier, Sha256::digest(&sums).into(), &bundle, version)
        .with_context(|| format!("verify {url}"))?;
    let mut f = NamedTempFile::new()?;
    f.write_all(&sums)?;
    Ok(Some(VerifiedRelease { version, sums: f }))
}

fn verify_sums(
    verifier: &BundleVerifier,
    sha: [u8; 32],
    bundle: &str,
    version: Option<&str>,
) -> Result<String> {
    let bundle = Bundle::from_json(bundle).context("parse SHA256SUMS Sigstore bundle")?;
    ensure!(
        matches!(bundle.content, SignatureContent::MessageSignature(_)),
        "SHA256SUMS requires a cosign sign-blob messageSignature; DSSE attestations are rejected"
    );
    let policy = OfficialPolicy::new([REPO], format!("{REPO}/.github/workflows/release.yml"));
    let signed = verifier.verify_bundle(sha, &bundle, &policy)?;
    let tag = signed
        .extensions
        .source_repository_ref
        .as_deref()
        .and_then(|r| r.strip_prefix("refs/tags/"))
        .context("SHA256SUMS signature is missing a release tag")?;
    if let Some(v) = version {
        ensure!(
            tag.strip_prefix('v') == Some(v),
            "SHA256SUMS is signed for refs/tags/{tag}, not refs/tags/v{v}"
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

fn prepare_release(prefix: Option<&Path>) -> Result<(PathBuf, File)> {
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
    let lock = File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(prefix.join(".hya-update.lock"))?;
    lock.try_lock().context("lock .hya-update.lock")?;
    // Holding the lock proves no other update owns a stage left in the prefix.
    for ent in fs::read_dir(&prefix)? {
        let dir = ent?.path();
        if dir
            .file_name()
            .is_some_and(|n| n.as_bytes().starts_with(STAGE_PREFIX.as_bytes()))
        {
            recover(&prefix, dir.clone(), &lock)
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
        let after = fs::metadata(&exe)?;
        if (before.dev(), before.ino()) != (after.dev(), after.ino()) {
            // The restored executable must run the retry with its own installer and ABI.
            drop(lock);
            return Err(StdCommand::new(&exe)
                .args(std::env::args_os().skip(1))
                .exec())
            .with_context(|| format!("retry update with restored hya at {}", exe.display()));
        }
    }
    Ok((prefix, lock))
}

fn stage_release(
    prefix: PathBuf,
    lock: File,
    requested: &OsStr,
    force: bool,
    verified: Option<&VerifiedRelease>,
) -> Result<Option<ReleaseSwap>> {
    let dir = prefix.join(format!("{STAGE_PREFIX}{}", std::process::id()));
    let mut b = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        b.mode(0o700);
    }
    b.create(&dir)
        .with_context(|| format!("create {}", dir.display()))?;
    let staged = ReleaseSwap {
        prefix,
        dir,
        _lock: lock,
        swaps: Vec::new(),
        clean_up: true,
    };
    let mut cmd = StdCommand::new("sh");
    let version = match verified {
        Some(release) => {
            cmd.env("HYA_SHA256SUMS_FILE", release.sums.path());
            OsStr::new(&release.version)
        }
        None => requested,
    };
    cmd.env_remove("HYA_VERSION")
        .env("HYA_INSTALL_SKIP_PROFILE", "1")
        .env("HYA_INSTALL_CURRENT_PREFIX", &staged.prefix)
        .args(["-s", "--", "--prefix"])
        .arg(&staged.dir)
        .arg("--version")
        .arg(version);
    if std::env::var_os("HYA_REUSE_BUN_PATH")
        .filter(|v| !v.is_empty())
        .is_none()
        && std::env::var_os("HYA_BUN_PATH")
            .filter(|v| !v.is_empty())
            .is_none()
    {
        let bun = staged.prefix.join("lib/hya/bin/bun");
        if bun.is_file() {
            cmd.env("HYA_REUSE_BUN_PATH", bun);
        }
    }
    if std::env::var_os("HYA_REUSE_OPENTUI_PATH")
        .filter(|v| !v.is_empty())
        .is_none()
        && std::env::var_os("HYA_OPENTUI_PATH")
            .filter(|v| !v.is_empty())
            .is_none()
    {
        let target = std::env::var("HYA_TARGET").ok().filter(|v| !v.is_empty());
        let target = target.as_deref().unwrap_or(crate::version::TARGET);
        if let Some(rel) = opentui_lib_rel(target) {
            let lib = staged.prefix.join(rel);
            if lib.is_file() {
                cmd.env("HYA_REUSE_OPENTUI_PATH", lib);
            }
        }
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
    Ok(staged.dir.join("bin/hya").is_file().then_some(staged))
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

/// A server running before the update: its recorded launch config/profile precedence, db and pid.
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

/// `--db` names one server; otherwise every profile's server is restarted on the new release.
async fn running_servers(db: Option<&str>) -> Result<Vec<Running>> {
    let dbs = match db {
        // An explicitly chosen profile still applies only as fallback for a legacy discovery file.
        Some(d) => vec![(
            crate::app::config::cli_profile()
                .or_else(|| std::env::var("HYA_PROFILE").ok().filter(|p| !p.is_empty())),
            crate::absolute_db(d.to_owned()),
        )],
        None => {
            // Fallback for older discovery files that predate `Discovery.launch`.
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

async fn restart(exe: &Path, servers: &[Running]) -> Result<()> {
    for s in servers {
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
        let st = cmd
            .args(["--db", &s.db, "server", "restart"])
            .status()
            .await?;
        ensure!(
            st.success(),
            "backend could not restart the daemon on {} ({st})",
            s.db
        );
    }
    Ok(())
}

async fn upgrade_servers(exe: &Path, servers: &[Running]) -> Result<()> {
    for s in servers {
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
        // Prefer zero-downtime Tier 2 online handoff (`server upgrade`); fall back to
        // `server restart` when downgrading to an older release binary that predates `server upgrade`.
        let out = cmd
            .args(["--db", &s.db, "server", "upgrade"])
            .output()
            .await?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            if stderr.contains("unrecognized subcommand") {
                restart(exe, std::slice::from_ref(s)).await?;
                continue;
            }
            if !out.stdout.is_empty() {
                let _ = std::io::Write::write_all(&mut std::io::stdout(), &out.stdout);
            }
            if !out.stderr.is_empty() {
                let _ = std::io::Write::write_all(&mut std::io::stderr(), &out.stderr);
            }
            bail!(
                "backend could not upgrade the daemon on {} ({})",
                s.db,
                out.status
            );
        }
        if !out.stdout.is_empty() {
            let _ = std::io::Write::write_all(&mut std::io::stdout(), &out.stdout);
        }
    }
    Ok(())
}

pub(crate) async fn run(args: &ReleaseInstallArgs, db: Option<&str>) -> Result<()> {
    let (prefix, lock) = prepare_release(args.prefix.as_deref())?;
    let version = args
        .version
        .as_ref()
        .map(OsString::from)
        .or_else(|| std::env::var_os("HYA_VERSION"))
        .unwrap_or_default();
    let verified = official_sums(&version).await?;
    let Some(mut act) = stage_release(prefix, lock, &version, args.force, verified.as_ref())?
    else {
        // The release is installed, but an interrupted update may have left the registry behind.
        // Only this binary's ABI is known to match it, hence not with `--prefix`.
        if args.prefix.is_none()
            && let Some(r) = admin::existing_registry().await?
            && let Some(reps) = prepare_native(args, &r, r.snapshot_with_catalogs().await?).await?
        {
            // No release swap to undo, so the registry rollback is not kept.
            let _ = reps.commit().await?;
        }
        return Ok(());
    };
    let tmp = tempfile::tempdir()?;
    let spath = tmp.path().join("update.sock");
    let lis = UnixListener::bind(&spath)?;
    let mut cmd = Command::new(act.dir.join("bin/hya"));
    // The preflight may migrate the bundle registry, which lists the selected config's profiles.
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
    let mut child = cmd.spawn().context("start staged hya preflight")?;
    let (mut sock, _) = tokio::select! {
        r = lis.accept() => r?,
        s = child.wait() => bail!("staged hya could not start update preflight ({})", s?),
    };
    if let Err(e) = recv_ok(&mut sock, "preflight").await {
        let _ = finish_ho(sock, child, false).await;
        return Err(e);
    }
    let running = running_servers(db).await?;
    if let Err(e) = act.swap() {
        let rb = act
            .rollback()
            .err()
            .map(|r| format!("; rollback failed: {r:#}"))
            .unwrap_or_default();
        finish_ho(sock, child, false).await?;
        bail!("{e:#}{rb}");
    }
    let commit = async {
        sock.write_u8(PROCEED).await?;
        recv_ok(&mut sock, "bundle registry commit").await
    }
    .await;
    if let Err(e) = commit {
        let _ = finish_ho(sock, child, false).await;
        return Err(match act.rollback() {
            Ok(()) => e.context("restored previous hya release"),
            Err(rb) => e.context(format!("restore previous hya release: {rb:#}")),
        });
    }
    let exe = act.prefix.join("bin/hya");
    let rr = upgrade_servers(&exe, &running).await;
    let reg = finish_ho(sock, child, rr.is_ok()).await;
    let (err, mut fails) = match (rr, reg) {
        (Ok(()), reg) => {
            // The commit was acknowledged and the child that held its rollback is gone: keep it.
            if let Err(e) = reg {
                eprintln!(
                    "hya update: warning: the staged hya failed after the bundle registry commit; keeping the new release: {e:#}"
                );
            }
            act.swaps.clear();
            return act.clean_up();
        }
        (Err(e), Ok(())) => (e, Vec::new()),
        (Err(e), Err(rb)) => (e, vec![format!("restore bundle registry: {rb:#}")]),
    };
    if let Err(e) = act.rollback() {
        fails.push(format!("restore release prefix: {e:#}"));
    }
    if fails.is_empty() {
        let mut moved = Vec::new();
        for s in running {
            if crate::daemon::running(&s.db)
                .await
                .is_none_or(|f| f.pid != s.pid)
            {
                moved.push(s);
            }
        }
        let prev = if exe.is_file() {
            exe
        } else {
            std::env::current_exe()?
        };
        restart(&prev, &moved).await.context("restored previous release and bundle registry, but could not restart the previous daemon")?;
        return Err(err.context("restored previous hya release and bundle registry"));
    }
    Err(err.context(fails.join("; ")))
}

/// Exact 1-byte Unix socket protocol kept backward-compatible across releases.
pub(crate) async fn preflight(socket: &Path, args: &ReleaseInstallArgs) -> Result<()> {
    let mut sock = UnixStream::connect(socket).await?;
    let reg = admin::existing_registry().await?;
    let reps = match &reg {
        Some(r) => prepare_native(args, r, r.snapshot_with_catalogs().await?).await?,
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

async fn prepare_native(
    args: &ReleaseInstallArgs,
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

#[cfg(test)]
#[path = "../tests/fixtures/sigstore.rs"]
#[allow(clippy::unwrap_used)]
mod sigstore_fixture;

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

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
        // The staged executable is absent. Stop after the backup, at the failed activation.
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
        // A real release.yml bundle from v0.61.1; it signs that release's x86_64 ABI SDK archive.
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
            // Isolate installer environment without mutating it in the test harness.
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

        // The validly signed list has an archive for the target, but only for a different version.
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
        };
        verified.sums.write_all(sums.as_bytes()).unwrap();
        let root = tempfile::tempdir().unwrap();
        let (prefix, lock) = prepare_release(Some(root.path())).unwrap();
        let result = stage_release(prefix, lock, OsStr::new(""), false, Some(&verified));
        assert!(
            result.is_err(),
            "the installer accepted a mismatched archive version"
        );
    }
}
