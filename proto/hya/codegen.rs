//! The host build scripts and xtask use the same schema order, include paths
//! and vendored compiler. The standalone native SDK needs only its descriptor.
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context as _, Result, ensure};
use prost::Message as _;
use prost_types::FileDescriptorSet;

/// Compile a package under the repository root and return its ordered sources.
pub fn compile(root: &Path, source: &str, out: &Path, strict: bool) -> Result<Vec<PathBuf>> {
    let dir = root.join(source);
    let mut files = fs::read_dir(&dir)?
        .map(|entry| entry.map(|e| e.path()))
        .collect::<std::io::Result<Vec<_>>>()?;
    files.retain(|p| p.extension().is_some_and(|ext| ext == "proto"));
    ensure!(!files.is_empty(), "no .proto files under {}", dir.display());
    files.sort();

    let mut cmd = Command::new(protoc_bin_vendored::protoc_bin_path()?);
    if strict {
        cmd.arg("--fatal_warnings");
    }
    let output = cmd
        .args(["--include_imports", "--include_source_info", "-I"])
        .arg(root.join("proto"))
        .arg("-I")
        .arg(protoc_bin_vendored::include_path()?)
        .arg("--descriptor_set_out")
        .arg(out)
        .args(&files)
        .output()
        .context("spawn protoc")?;
    ensure!(
        output.status.success(),
        "protoc: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(files)
}

/// Load the descriptor for a Cargo build without touching the source tree.
pub fn build(source: &str) -> Result<(Vec<PathBuf>, FileDescriptorSet)> {
    let root = Path::new("../..");
    println!("cargo:rerun-if-changed={}", root.join(source).display());
    let out = PathBuf::from(std::env::var_os("OUT_DIR").context("missing OUT_DIR")?);
    let descriptor = out.join("descriptor.bin");
    let files = compile(root, source, &descriptor, false)?;
    Ok((
        files,
        FileDescriptorSet::decode(fs::read(descriptor)?.as_slice())?,
    ))
}
