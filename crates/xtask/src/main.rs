//! Repository automation (`cargo run -p xtask -- --help`).

#[cfg(feature = "codegen")]
mod abi_v3;
#[cfg(test)]
mod boundary;
#[cfg(feature = "codegen")]
pub use hya_proto_build::codegen;
#[cfg(feature = "codegen")]
mod gen_api;
#[cfg(feature = "codegen")]
mod gen_native;
#[cfg(feature = "codegen")]
mod gen_plugin;
// Both adapters ship as independent packages. Only the wire and JSON-RPC
// transport are shared in the checkout.
mod adapters {
    pub const BUN: &str = "crates/hya-plugin-bun/adapter";
    pub const CLAUDE: &str = "crates/hya-plugin-claude/adapter";
    pub const PROTOCOL: &str = "packages/hya-plugin-protocol";
    pub const SHARED: [&str; 3] = ["wire.gen", "protocol", "stdio"];
}
mod matrix_check;
#[cfg(test)]
mod module_boundary;
mod package_abi_v3_sdk;
mod package_bundle;
mod profiles;
mod prune_target;
mod release_staging;
#[cfg(test)]
mod repo_rules;
#[cfg(test)]
mod rings;

// Pin `futures-util` feature set unified with `hya-backend` under `codegen`.
#[cfg(feature = "codegen")]
use futures as _;

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context as _, Result, bail, ensure};
use flate2::{Compression, GzBuilder, write::GzEncoder};

type Task = fn(Vec<String>) -> Result<()>;

enum Entry {
    Run(Task),
    #[cfg_attr(feature = "codegen", expect(dead_code))]
    Needs(&'static str),
}

macro_rules! gated {
    ($f:literal, $t:path) => {{
        #[cfg(feature = $f)]
        {
            Entry::Run($t)
        }
        #[cfg(not(feature = $f))]
        {
            Entry::Needs($f)
        }
    }};
}

const TASKS: &[(&str, Entry)] = &[
    ("matrix-check", Entry::Run(matrix_check::run)),
    ("package-abi-v3-sdk", Entry::Run(package_abi_v3_sdk::run)),
    (
        "package-abi-v3-kit",
        Entry::Run(package_abi_v3_sdk::run_kit),
    ),
    ("package-bundle", Entry::Run(package_bundle::run)),
    ("generate-profiles", Entry::Run(profiles::run)),
    ("prune-target", Entry::Run(prune_target::run)),
    (
        "package-native-tool-library",
        Entry::Run(package_bundle::run_native_library),
    ),
    ("stage-release", Entry::Run(release_staging::run)),
    (
        "stage-bun-programs",
        Entry::Run(release_staging::run_bun_programs),
    ),
    ("gen-api", gated!("codegen", gen_api::run)),
    ("gen-native", gated!("codegen", gen_native::run)),
    ("check-native", gated!("codegen", gen_native::run_check)),
    ("check-abi-v3", gated!("codegen", abi_v3::run)),
    ("gen-relay", gated!("codegen", gen_api::run_relay)),
    ("gen-plugin", gated!("codegen", gen_plugin::run)),
];

pub(crate) fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

pub(crate) fn sorted_entries(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut v: Vec<_> = fs::read_dir(dir)?
        .map(|e| e.map(|e| e.path()))
        .collect::<std::io::Result<_>>()?;
    v.sort();
    Ok(v)
}

pub(crate) fn files_with_ext(dir: &Path, ext: &str) -> Result<Vec<PathBuf>> {
    Ok(sorted_entries(dir)?
        .into_iter()
        .filter(|p| p.extension().is_some_and(|e| e == ext))
        .collect())
}

pub(crate) fn write_file(path: &Path, bytes: impl AsRef<[u8]>) -> Result<()> {
    let bytes = bytes.as_ref();
    if fs::read(path).ok().as_deref() == Some(bytes) {
        return Ok(());
    }
    if let Some(p) = path.parent() {
        fs::create_dir_all(p)?;
    }
    fs::write(path, bytes).with_context(|| format!("write {}", path.display()))
}

pub(crate) fn copy_file(src: &Path, dst: &Path) -> Result<()> {
    if let Some(p) = dst.parent() {
        fs::create_dir_all(p)?;
    }
    fs::copy(src, dst).with_context(|| format!("copy {} to {}", src.display(), dst.display()))?;
    Ok(())
}

pub(crate) fn copy_tree(src: &Path, dst: &Path, no_symlinks: bool) -> Result<()> {
    fs::create_dir_all(dst)?;
    for sp in sorted_entries(src)? {
        let dp = dst.join(sp.file_name().context("missing file name")?);
        let meta = fs::symlink_metadata(&sp)?;
        ensure!(
            !no_symlinks || !meta.file_type().is_symlink(),
            "source contains symlink {}",
            sp.display()
        );
        if meta.is_dir() {
            copy_tree(&sp, &dp, no_symlinks)?;
        } else if meta.is_file() {
            copy_file(&sp, &dp)?;
        } else if no_symlinks {
            bail!("source contains unsupported path {}", sp.display());
        }
    }
    Ok(())
}

pub(crate) fn run_cmd(cmd: &mut Command, label: &str) -> Result<Vec<u8>> {
    let out = cmd.output().with_context(|| format!("spawn {label}"))?;
    ensure!(
        out.status.success(),
        "{label}: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(out.stdout)
}

pub(crate) fn run_status(cmd: &mut Command, label: &str) -> Result<()> {
    let st = cmd.status().with_context(|| format!("spawn {label}"))?;
    ensure!(st.success(), "{label} exited {st}");
    Ok(())
}

pub(crate) fn cargo_run(args: &[&str]) -> Command {
    let mut c = Command::new("cargo");
    c.args(["run", "--quiet", "--manifest-path"])
        .arg(root().join("Cargo.toml"))
        .args(args);
    if !cfg!(debug_assertions) {
        c.arg("--release");
    }
    c.arg("--");
    c
}

pub(crate) fn write_tgz(
    out: &Path,
    name: &str,
    f: impl FnOnce(&mut tar::Builder<GzEncoder<File>>) -> Result<()>,
) -> Result<PathBuf> {
    fs::create_dir_all(out)?;
    let tmp = tempfile::NamedTempFile::new_in(out)?;
    let level = if cfg!(test) {
        Compression::fast()
    } else {
        Compression::best()
    };
    let mut tar = tar::Builder::new(GzBuilder::new().write(tmp.reopen()?, level));
    f(&mut tar)?;
    tar.into_inner()?.finish()?;
    let path = out.join(name);
    tmp.persist(&path)?;
    Ok(path)
}

pub(crate) fn tar_file(
    tar: &mut tar::Builder<impl std::io::Write>,
    src: &Path,
    entry: impl AsRef<Path>,
    mode: u32,
) -> Result<()> {
    let file = File::open(src).with_context(|| format!("open {}", src.display()))?;
    let mut h = tar::Header::new_gnu();
    h.set_mode(mode);
    h.set_size(file.metadata()?.len());
    tar.append_data(&mut h, entry, file)?;
    Ok(())
}

pub(crate) fn tar_tree(
    tar: &mut tar::Builder<impl std::io::Write>,
    root: &Path,
    rel: &Path,
) -> Result<()> {
    for p in sorted_entries(&root.join(rel))? {
        let entry = p.strip_prefix(root)?;
        if p.is_dir() {
            tar_tree(tar, root, entry)?;
        } else {
            tar_file(tar, &p, entry, 0o644)?;
        }
    }
    Ok(())
}

fn main() {
    let mut args = std::env::args().skip(1);
    let task = args.next();
    let Some((name, entry)) = TASKS.iter().find(|(n, _)| Some(*n) == task.as_deref()) else {
        eprintln!("Usage: cargo run -p xtask -- <task> [args...]\n\nTasks:");
        for (n, _) in TASKS {
            eprintln!("  {n}");
        }
        return;
    };
    let res = match entry {
        Entry::Run(run) => run(args.collect()),
        Entry::Needs(f) => {
            let st = cargo_run(&["-p", "xtask", "--features", f])
                .arg(name)
                .args(args)
                .status();
            std::process::exit(st.ok().and_then(|s| s.code()).unwrap_or(1));
        }
    };
    if let Err(error) = res {
        eprintln!("xtask: {error:#}");
        std::process::exit(1);
    }
}
