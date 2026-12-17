//! Build a selected native source recipe against the configured SDK.
use std::collections::BTreeSet;
use std::fs;
use std::io::{BufRead as _, Cursor, IsTerminal as _, Write as _};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output, Stdio};

use crate::app::bundle_registry::cached_bundle_verifier;
use crate::bundle::{BundleSource, NativeV3Metadata};
use crate::bundle_trust::OfficialPolicy;
use anyhow::{Context as _, bail, ensure};
use reqwest::Url;
use serde::Deserialize;
use sha2::{Digest as _, Sha256};

mod paths;
use super::{
    ArtifactTarget, RegistryClient, RegistrySourceRecipe, check_source_abi, hya_cache_dir,
};
use paths::inside;

use crate::tool_loader::ABI_VERSION_V3 as V3;
mod sdk;
use sdk::SdkLayout;

pub(crate) struct BuildOptions<'a> {
    pub target: &'a ArtifactTarget,
    pub rustc: &'a str,
    pub yes: bool,
    pub auto_toolchain: bool,
    pub abi_sdk_override: Option<PathBuf>,
}
#[derive(Deserialize)]
struct Manifest {
    runtime: Runtime,
}
#[derive(Deserialize)]
struct Runtime {
    kind: String,
    abi_version: u32,
    library: String,
    crate_dir: Option<String>,
    #[serde(default, flatten)]
    native_v3: NativeV3Metadata,
}
enum SdkSrc<'a> {
    Dir(PathBuf),
    Archive(PathBuf),
    Registry(&'a RegistryClient, Url),
}
struct Bounded<R> {
    inner: R,
    read: u64,
    limit: u64,
}
impl<R: std::io::Read> std::io::Read for Bounded<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.read = self.read.saturating_add(n as u64);
        if self.read > self.limit {
            return Err(std::io::Error::other("decompressed ABI SDK exceeds limit"));
        }
        Ok(n)
    }
}

pub(crate) fn git_recipe(spec: &str) -> anyhow::Result<RegistrySourceRecipe> {
    let mut url = Url::parse(
        spec.strip_prefix("git:")
            .context("expected git:<url>#<ref>")?,
    )?;
    let commit = url
        .fragment()
        .filter(|v| !v.is_empty())
        .context("Git source requires #<ref>")?
        .into();
    let mut q = url.query_pairs();
    let subdir = match q.next() {
        Some((k, v)) if k == "subdir" && !v.is_empty() && q.next().is_none() => {
            Some(v.into_owned())
        }
        None => None,
        _ => bail!("Git source accepts only ?subdir=<path>"),
    };
    url.set_fragment(None);
    url.set_query(None);
    Ok(RegistrySourceRecipe {
        git_url: url.into(),
        commit,
        subdir,
        crate_dir: String::new(),
        abi_version: 0,
        compatible_abi_sdk: None,
        native_v3: Default::default(),
    })
}
fn checked(cmd: &mut Command, what: &str) -> anyhow::Result<Output> {
    let out = cmd.output().with_context(|| format!("run {what}"))?;
    ensure!(
        out.status.success(),
        "{what} failed ({}): {}",
        out.status,
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(out)
}
fn tool_cmd(auto_tc: bool, tc: &str, name: &str) -> Command {
    if auto_tc {
        let mut c = Command::new("rustup");
        c.args(["run", tc, name]);
        c
    } else {
        Command::new(name)
    }
}
fn resolve_sdk<'a>(
    rec: &RegistrySourceRecipe,
    regs: &'a [RegistryClient],
    opts: &BuildOptions<'_>,
) -> anyhow::Result<(String, SdkSrc<'a>)> {
    if let Some(p) = opts
        .abi_sdk_override
        .clone()
        .or_else(|| std::env::var_os("HYA_ABI_SDK_DIR").map(PathBuf::from))
    {
        let p = p.canonicalize()?;
        return Ok((p.display().to_string(), SdkSrc::Dir(p)));
    }
    if let Some(a) = std::env::var_os("HYA_ABI_SDK_ARCHIVE") {
        let p = match a.to_str().filter(|v| v.starts_with("file://")) {
            Some(u) => Url::parse(u)?
                .to_file_path()
                .map_err(|()| anyhow::anyhow!("invalid SDK URL"))?,
            None => PathBuf::from(a),
        }
        .canonicalize()?;
        return Ok((p.display().to_string(), SdkSrc::Archive(p)));
    }
    if let (Some(reg), Some(u)) = (regs.first(), rec.compatible_abi_sdk.as_deref()) {
        let url = reg.url(u)?;
        return Ok((url.to_string(), SdkSrc::Registry(reg, url)));
    }
    bail!("no ABI SDK available; set HYA_ABI_SDK_DIR or HYA_ABI_SDK_ARCHIVE")
}
fn sdk_cache_dir(cache: &Path, reg: &RegistryClient, url: &Url) -> PathBuf {
    cache.join("abi-sdk/v3").join(
        &hex::encode(Sha256::digest(format!(
            "{}\n{}\n{url}",
            reg.name(),
            reg.root()
        )))[..32],
    )
}
fn extract_sdk(
    bytes: &[u8],
    to: &Path,
    max_decomp: u64,
    max_ext: u64,
    max_entries: usize,
) -> anyhow::Result<()> {
    let mut arch = tar::Archive::new(Bounded {
        inner: flate2::read::GzDecoder::new(Cursor::new(bytes)),
        read: 0,
        limit: max_decomp,
    });
    let (mut size, mut count) = (0u64, 0usize);
    for entry in arch.entries()? {
        let mut e = entry?;
        count += 1;
        ensure!(
            count <= max_entries,
            "ABI SDK archive exceeds max entry count"
        );
        ensure!(
            e.path()?
                .components()
                .all(|c| matches!(c, Component::Normal(_) | Component::CurDir)),
            "invalid SDK path"
        );
        ensure!(
            e.header().entry_type().is_file() || e.header().entry_type().is_dir(),
            "unexpected SDK archive entry type"
        );
        size = size.saturating_add(e.size());
        ensure!(size <= max_ext, "extracted ABI SDK exceeds limit");
        ensure!(
            e.unpack_in(to)?,
            "SDK archive entry leaves extraction directory"
        );
    }
    Ok(())
}

pub(crate) async fn build(
    rec: &RegistrySourceRecipe,
    regs: &[RegistryClient],
    opts: &BuildOptions<'_>,
) -> anyhow::Result<Vec<u8>> {
    let target = opts.target;
    check_source_abi(rec.abi_version, &rec.native_v3, target)?;
    super::segment(&target.target)?;
    let url = Url::parse(&rec.git_url)?;
    super::validate_url(&url)?;
    ensure!(
        matches!(url.scheme(), "https" | "file"),
        "Git source must use https:// or file://"
    );
    ensure!(
        !rec.commit.is_empty() && !rec.commit.starts_with('-') && !rec.commit.contains(':'),
        "invalid Git ref"
    );
    let checkout = tempfile::tempdir()?;
    let root = checkout.path().join("source");
    fs::create_dir(&root)?;
    let root = root.canonicalize()?;
    let git_dir = checkout.path().join("git");
    let git = |args: &[&str]| {
        let mut c = Command::new("git");
        c.current_dir(&root)
            .env("GIT_DIR", &git_dir)
            .env("GIT_WORK_TREE", &root)
            .args(args);
        checked(&mut c, "git")
    };
    git(&["init", "--quiet"])?;
    git(&[
        "fetch",
        "--quiet",
        "--depth=1",
        "--no-tags",
        "--",
        &rec.git_url,
        &rec.commit,
    ])?;
    let commit = String::from_utf8(git(&["rev-parse", "FETCH_HEAD^{commit}"])?.stdout)?;
    let pinned =
        matches!(rec.commit.len(), 40 | 64) && rec.commit.bytes().all(|b| b.is_ascii_hexdigit());
    ensure!(
        !pinned || commit.trim().eq_ignore_ascii_case(&rec.commit),
        "fetched commit mismatches recipe"
    );
    git(&[
        "-c",
        "core.hooksPath=/dev/null",
        "checkout",
        "--quiet",
        "--detach",
        "FETCH_HEAD",
    ])?;
    let bundle = match &rec.subdir {
        Some(s) => inside(&root, s)?,
        None => root.clone(),
    };
    let rt =
        serde_norway::from_slice::<Manifest>(&fs::read(inside(&bundle, "bundle.yaml")?)?)?.runtime;
    ensure!(
        rt.kind == "native" && rt.abi_version != 0,
        "expected native ABI in bundle.yaml"
    );
    ensure!(
        rec.abi_version == 0 || rec.abi_version == rt.abi_version,
        "manifest ABI mismatch"
    );
    check_source_abi(rt.abi_version, &rt.native_v3, target)?;
    ensure!(
        rec.abi_version != V3 || rec.native_v3 == rt.native_v3,
        "manifest ABI v3 mismatch"
    );
    let (origin, sdk_src) = resolve_sdk(rec, regs, opts)?;
    let sum = format!(
        "Build {}@{} for {}\n  rustc: {}\n  ABI SDK: {origin}\n",
        rec.git_url,
        commit.trim(),
        target.target,
        opts.rustc
    );
    if opts.yes {
        eprint!("{sum}");
    } else {
        ensure!(
            std::io::stdin().is_terminal(),
            "{sum}source builds require -y"
        );
        crate::bundle_tooling::prompt::confirm(&sum, "build", false)?;
    }
    let (cache, tc) = (
        hya_cache_dir()?,
        opts.rustc
            .split_whitespace()
            .nth(1)
            .context("missing Rust toolchain")?,
    );
    if opts.auto_toolchain
        && !Command::new("rustup")
            .args(["which", "--toolchain", tc, "rustc"])
            .output()?
            .status
            .success()
    {
        checked(
            Command::new("rustup").args(["toolchain", "install", tc, "--profile", "minimal"]),
            "rustup",
        )?;
    }
    let ver = tool_cmd(opts.auto_toolchain, tc, "rustc")
        .arg("-V")
        .output()
        .context("rustc -V")?;
    ensure!(
        ver.status.success() && String::from_utf8_lossy(&ver.stdout).trim() == opts.rustc,
        "expected {}",
        opts.rustc
    );
    let (sdk, layout) = acquire_sdk(sdk_src, opts, &cache, checkout.path()).await?;
    let sdk_lock = fs::read(sdk.join("Cargo.lock.abi"))?;
    let sdk = if fs::read(sdk.join("Cargo.lock")).ok().as_ref() == Some(&sdk_lock) {
        sdk
    } else {
        let copy = checkout.path().join("sdk-copy");
        checked(
            Command::new("cp").arg("-R").arg(&sdk).arg(&copy),
            "copy SDK",
        )?;
        fs::write(copy.join("Cargo.lock"), &sdk_lock)?;
        copy.canonicalize()?
    };
    let cdir = if rec.crate_dir.is_empty() {
        rt.crate_dir.as_deref().unwrap_or(".")
    } else {
        &rec.crate_dir
    };
    let (manifest, source) = (
        inside(&bundle, &format!("{cdir}/Cargo.toml"))?,
        BundleSource::read_directory(&bundle)?,
    );
    let bcache = std::env::var_os("HYA_NATIVE_BUILD_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| cache.join("native-build-target/v3"));
    fs::create_dir_all(&bcache)?;
    let bcache = bcache.canonicalize()?;
    let lock_f = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(bcache.join(".hya-source-build.lock"))?;
    lock_f
        .try_lock()
        .context("another build is using this native build cache")?;
    let compiler = Path::new(
        String::from_utf8(
            checked(
                tool_cmd(opts.auto_toolchain, tc, "rustc").args(["--print", "sysroot"]),
                "sysroot",
            )?
            .stdout,
        )?
        .trim(),
    )
    .join("bin/rustc");
    let mut patches = Vec::new();
    // The wire crate resolves its SDK siblings by relative path. Only the
    // public entry points replace dependencies from crates.io.
    for n in sdk::PATCH_CRATES {
        let v = toml::Value::String(
            sdk.join("crates")
                .join(n)
                .to_str()
                .context("SDK path UTF-8")?
                .into(),
        );
        patches.extend(["--config".into(), format!("patch.crates-io.{n}.path={v}")]);
    }
    let cargo = || {
        let mut c = tool_cmd(opts.auto_toolchain, tc, "cargo");
        c.current_dir(&root)
            .env("CARGO_TARGET_DIR", &bcache)
            .env("RUSTC", &compiler)
            .env_remove("RUSTC_WRAPPER")
            .env_remove("RUSTC_WORKSPACE_WRAPPER")
            .args(&patches);
        c
    };
    let ws = PathBuf::from(
        String::from_utf8(
            checked(
                cargo()
                    .args([
                        "locate-project",
                        "--workspace",
                        "--message-format",
                        "plain",
                        "--manifest-path",
                    ])
                    .arg(&manifest),
                "locate-project",
            )?
            .stdout,
        )?
        .trim(),
    )
    .canonicalize()?;
    ensure!(ws.starts_with(&root), "Cargo workspace leaves checkout");
    fs::write(ws.with_file_name("Cargo.lock"), &sdk_lock)?;
    checked(
        cargo()
            .args([
                "metadata",
                "--format-version",
                "1",
                "--filter-platform",
                &target.target,
                "--manifest-path",
            ])
            .arg(&manifest),
        "metadata",
    )?;
    let tree = checked(
        cargo()
            .env("CARGO_TERM_COLOR", "never")
            .args([
                "tree",
                "--color",
                "never",
                "--locked",
                "--edges",
                "normal,build",
                "--prefix",
                "none",
                "--format",
                "{p}|{f}",
                "--target",
                &target.target,
                "--manifest-path",
            ])
            .arg(&manifest),
        "cargo tree",
    )?;
    layout.check_tree(&sdk, std::str::from_utf8(&tree.stdout)?)?;
    let mut child = cargo()
        .args([
            "build",
            "--locked",
            "--release",
            "--target",
            &target.target,
            "--message-format=json-render-diagnostics",
            "--manifest-path",
        ])
        .arg(&manifest)
        .stdout(Stdio::piped())
        .spawn()?;
    let mut libs = BTreeSet::new();
    for line in std::io::BufReader::new(child.stdout.take().context("cargo stdout")?).lines() {
        let line = line?;
        let Ok(m) = serde_json::from_slice::<serde_json::Value>(line.as_bytes()) else {
            eprintln!("{line}");
            continue;
        };
        if let Some(r) = m["message"]["rendered"].as_str() {
            eprint!("{r}");
        }
        if m["reason"] == "compiler-artifact"
            && m["manifest_path"]
                .as_str()
                .is_some_and(|p| Path::new(p) == manifest)
            && m["target"]["crate_types"]
                .as_array()
                .is_some_and(|t| t.iter().any(|x| x == "cdylib"))
            && let Some(files) = m["filenames"].as_array()
        {
            for f in files.iter().filter_map(|v| v.as_str()).map(PathBuf::from) {
                if matches!(f.extension().and_then(|e| e.to_str()), Some("so" | "dylib")) {
                    libs.insert(f);
                }
            }
        }
    }
    let st = child.wait()?;
    ensure!(
        st.success() && libs.len() == 1,
        "native Cargo build failed ({st}, cdylibs={})",
        libs.len()
    );
    let src = source.with_file(rt.library, fs::read(libs.first().context("no cdylib")?)?);
    Ok(
        crate::bundle_tooling::package::write_public_package_for_target(
            &src,
            &target.target,
            opts.rustc,
        )?,
    )
}
async fn acquire_sdk(
    src: SdkSrc<'_>,
    opts: &BuildOptions<'_>,
    cache: &Path,
    checkout: &Path,
) -> anyhow::Result<(PathBuf, SdkLayout)> {
    let (sdk, de, ex, en) = (
        checkout.join("sdk"),
        512 * 1024 * 1024,
        256 * 1024 * 1024,
        10_000,
    );
    let layout = match src {
        SdkSrc::Dir(p) => {
            let layout = SdkLayout::read(&p, &opts.target.target)?;
            return Ok((p, layout));
        }
        SdkSrc::Archive(p) => {
            fs::create_dir(&sdk)?;
            extract_sdk(&fs::read(p)?, &sdk, de, ex, en)?;
            SdkLayout::read(&sdk, &opts.target.target)?
        }
        SdkSrc::Registry(reg, url) => {
            let par = sdk_cache_dir(cache, reg, &url);
            fs::create_dir_all(&par)?;
            let cached = par.join("archive.tar.gz");
            let (bytes, dl) = match fs::read(&cached) {
                Ok(b) => (b, false),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => (
                    reg.bytes(&url, 128 * 1024 * 1024)
                        .await?
                        .context("ABI SDK missing")?,
                    true,
                ),
                Err(e) => return Err(e.into()),
            };
            verify_registry_sdk(reg, &url, &bytes, |pu| async move {
                reg.bytes(&pu, 8 * 1024 * 1024).await
            })
            .await?;
            fs::create_dir(&sdk)?;
            extract_sdk(&bytes, &sdk, de, ex, en)?;
            let layout = SdkLayout::read(&sdk, &opts.target.target)?;
            if dl {
                let mut f = tempfile::NamedTempFile::new_in(&par)?;
                f.write_all(&bytes)?;
                f.persist(&cached)?;
            }
            layout
        }
    };
    fs::copy(sdk.join("Cargo.lock.abi"), sdk.join("Cargo.lock"))?;
    Ok((sdk.canonicalize()?, layout))
}
async fn verify_registry_sdk<F, Fut>(
    reg: &RegistryClient,
    url: &Url,
    bytes: &[u8],
    fetch: F,
) -> anyhow::Result<[u8; 32]>
where
    F: FnOnce(Url) -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<Option<Vec<u8>>>>,
{
    let sha: [u8; 32] = Sha256::digest(bytes).into();
    if reg.is_official() && reg.is_https() {
        let purl = super::sigstore_sidecar(url);
        let proof = fetch(purl.clone())
            .await?
            .with_context(|| format!("official ABI SDK requires Sigstore at {purl}"))?;
        let policy = OfficialPolicy::new(
            ["https://github.com/chrono-foundry/hya"],
            "https://github.com/chrono-foundry/hya/.github/workflows/release.yml",
        );
        let (verifier, _) = cached_bundle_verifier()?;
        verifier.verify_artifact_bundle(sha, std::str::from_utf8(&proof)?, &policy)?;
    }
    Ok(sha)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::bundle_tooling::registry::RegistryEntry;
    #[tokio::test]
    async fn sdk_cache_sigstore_requirement_and_archive_limits() {
        let reg = |n: &str, u: &str| {
            RegistryClient::new(RegistryEntry {
                name: n.into(),
                url: u.into(),
            })
            .unwrap()
        };
        let (off, comm) = (
            reg("official", "https://example.org/official"),
            reg("community", "https://example.org/community"),
        );
        let url = Url::parse("https://example.org/abi-sdk.tar.gz").unwrap();
        assert_ne!(
            sdk_cache_dir(Path::new("c"), &off, &url),
            sdk_cache_dir(Path::new("c"), &comm, &url)
        );
        assert!(
            verify_registry_sdk(&off, &url, b"sdk", |_| async { Ok(None) })
                .await
                .unwrap_err()
                .to_string()
                .contains("Sigstore")
        );
        assert!(
            verify_registry_sdk(&comm, &url, b"sdk", |_| async { Ok(None) })
                .await
                .is_ok()
        );
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        {
            let mut tar = tar::Builder::new(&mut gz);
            let mut h = tar::Header::new_gnu();
            h.set_size(4);
            h.set_mode(0o644);
            h.set_cksum();
            tar.append_data(&mut h, "a.txt", &b"1234"[..]).unwrap();
            tar.finish().unwrap();
        }
        let (arch, dst) = (gz.finish().unwrap(), tempfile::tempdir().unwrap());
        assert!(
            extract_sdk(&arch, dst.path(), 64, 1024, 10).is_err()
                && extract_sdk(&arch, dst.path(), 4096, 2, 10).is_err()
                && extract_sdk(&arch, dst.path(), 4096, 1024, 0).is_err()
        );
        extract_sdk(&arch, dst.path(), 4096, 1024, 10).unwrap();
    }
}
