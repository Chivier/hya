use std::{
    fs::{File, Metadata, OpenOptions},
    io,
    path::{Component, Path, PathBuf},
};

use serde_json::Value;

/// The same size bound applies when choosing a preview and reading the file body.
pub(super) const MAX_FILE_URI_BODY: u64 = 16 * 1024 * 1024;

pub fn resolve_file(wd: &Path, fp: &str) -> PathBuf {
    let c = Path::new(fp);
    normalize(&if c.is_absolute() {
        c.to_path_buf()
    } else {
        wd.join(c)
    })
}

pub fn absolutize(p: &Path) -> PathBuf {
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir().map_or_else(|_| p.to_path_buf(), |cwd| cwd.join(p))
    }
}

pub fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            o => out.push(o.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    out
}

pub fn display_path(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "/")
}

pub fn open_regular_file(
    path: &Path,
    metadata: &Metadata,
    follow_symlinks: bool,
) -> io::Result<File> {
    let not_regular = || io::Error::new(io::ErrorKind::InvalidInput, "not a regular file");
    if !metadata.is_file() {
        return Err(not_regular());
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        // A FIFO swapped in since the metadata check must not block open(2).
        options.custom_flags(libc::O_NONBLOCK | if follow_symlinks { 0 } else { libc::O_NOFOLLOW });
    }
    #[cfg(not(unix))]
    if !follow_symlinks && path.is_symlink() {
        return Err(not_regular());
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(not_regular());
    }
    Ok(file)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum PatchHeader {
    Add,
    Delete,
    Update,
    Move,
}

fn patch_header(l: &str) -> Option<(PatchHeader, &str)> {
    [
        ("*** Add File:", PatchHeader::Add),
        ("*** Delete File:", PatchHeader::Delete),
        ("*** Update File:", PatchHeader::Update),
        ("*** Move to:", PatchHeader::Move),
    ]
    .into_iter()
    .find_map(|(pre, k)| Some((k, l.strip_prefix(pre)?.trim())))
}

pub fn patch_input_paths(input: &Value) -> impl Iterator<Item = &str> {
    ["patchText", "patch"]
        .into_iter()
        .find_map(|k| input.get(k).and_then(Value::as_str))
        .into_iter()
        .flat_map(|p| {
            p.lines().filter_map(|l| {
                patch_header(l.trim())
                    .map(|(_, p)| p)
                    .filter(|s| !s.is_empty())
            })
        })
}

pub(crate) fn patch_targets(input: &Value) -> Option<Vec<(PatchHeader, &str)>> {
    let patch = match (input.get("patchText"), input.get("patch")) {
        (Some(t), None) | (None, Some(t)) => t.as_str()?,
        _ => return None,
    };
    let mut lines = (!patch.contains('\r')).then(|| patch.trim().lines().peekable())?;
    (lines.next()?.trim() == "*** Begin Patch").then_some(())?;
    let mut targets = Vec::new();
    while let Some(line) = lines.next() {
        if line.trim() == "*** End Patch" {
            return (lines.next().is_none() && !targets.is_empty()).then_some(targets);
        }
        let (kind, path) =
            patch_header(line).filter(|(k, p)| *k != PatchHeader::Move && !p.is_empty())?;
        targets.push((kind, path));
        match kind {
            PatchHeader::Add => while lines.next_if(|l| l.starts_with('+')).is_some() {},
            PatchHeader::Update => {
                if let Some((PatchHeader::Move, dst)) = lines.peek().and_then(|l| patch_header(l)) {
                    (!dst.is_empty()).then_some(())?;
                    targets.push((PatchHeader::Move, dst));
                    lines.next();
                }
                while lines.next_if(|l| l.starts_with("@@")).is_some() {
                    while lines.next_if(|l| l.starts_with([' ', '+', '-'])).is_some() {}
                    lines.next_if_eq(&"*** End of File");
                }
            }
            PatchHeader::Delete | PatchHeader::Move => {}
        }
    }
    None
}
