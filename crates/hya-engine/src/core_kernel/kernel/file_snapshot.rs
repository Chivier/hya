use super::ToolFileCheckpoint;
use crate::tool::{
    effects::{ResourceKey, ToolCallEffects},
    path::resolve_file,
    project_scope::resolve_path,
};
use crate::{
    core_kernel::error::CoreError,
    store::{FileBlob, SessionStore},
};
use hya_native_v3_wire::domain::{
    Event, FileChange, FileState, MessageId, SessionId, ToolCallId, event::FileStamp,
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

pub type CapturedFiles = (Vec<FileBlob>, Option<Event>, Vec<FileStamp>);
pub const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
pub const MAX_SESSION_BLOB_BYTES: u64 = 256 * 1024 * 1024;
#[derive(Clone, Debug)]
enum Prior {
    Absent,
    NotFile,
    Content(Vec<u8>),
    Omitted(u64, Option<SystemTime>, &'static str),
}
#[derive(Clone, Debug, Default)]
enum Capture {
    #[default]
    None,
    Read {
        path: Option<PathBuf>,
        grep_wd: Option<PathBuf>,
        local_reads: Option<BTreeSet<ResourceKey>>,
    },
    // Deduplicate reservations by target while retaining the original
    // observation path used by reads and already-persisted file changes.
    Paths(BTreeMap<PathBuf, (PathBuf, Prior)>),
}
#[derive(Clone, Debug, Default)]
pub struct FileCapture(Capture);

fn local_target(wd: &Path, raw: &str, keys: Option<&BTreeSet<ResourceKey>>) -> Option<PathBuf> {
    if raw.contains("://") {
        return None;
    }
    let path = resolve_file(wd, raw);
    if let Some(keys) = keys {
        // A mixed call may name a virtual document like a local file. Match
        // resolved path components even when a declared directory is new.
        let target = resolve_path(&path).ok()?;
        if !keys
            .iter()
            .any(|key| matches!(key, ResourceKey::Path(p) if target.starts_with(p.path())))
        {
            return None;
        }
    }
    Some(path)
}

impl FileCapture {
    pub async fn before(tool: &str, input: &Value, wd: &Path) -> Self {
        Self::before_with_effects(tool, input, wd, None).await
    }

    pub(crate) async fn before_with_effects(
        tool: &str,
        input: &Value,
        wd: &Path,
        effects: Option<&ToolCallEffects>,
    ) -> Self {
        let mixed = effects.filter(|e| {
            e.read_set
                .iter()
                .chain(&e.write_set)
                .any(|t| matches!(t, ResourceKey::Uri(_)))
        });
        let local_write = |raw: &str| local_target(wd, raw, mixed.map(|e| &e.write_set));
        match tool {
            "read" | "lsp" | "grep" => {
                let raw = txt(input, "path")
                    .filter(|p| !p.is_empty())
                    .or_else(|| txt(input, "filePath"));
                let path = raw.and_then(|p| local_target(wd, p, mixed.map(|e| &e.read_set)));
                let grep_wd = (tool == "grep"
                    && mixed.is_none_or(|e| {
                        e.read_set.iter().any(|k| matches!(k, ResourceKey::Path(_)))
                    }))
                .then(|| wd.to_path_buf());
                if path.is_none() && grep_wd.is_none() {
                    return Self::default();
                }
                Self(Capture::Read {
                    path,
                    grep_wd,
                    local_reads: mixed.map(|e| e.read_set.clone()),
                })
            }
            "write" | "edit" | "apply_patch" | "patch" => {
                let paths: BTreeSet<_> = if matches!(tool, "write" | "edit") {
                    txt(input, "path")
                        .or_else(|| txt(input, "file_path"))
                        .and_then(local_write)
                        .into_iter()
                        .collect()
                } else {
                    crate::tool::path::patch_input_paths(input)
                        .filter_map(local_write)
                        .collect()
                };
                let mut cap = Self::default();
                cap.add_paths(paths).await;
                cap
            }
            _ => Self::default(),
        }
    }
    pub async fn add_paths(&mut self, paths: impl IntoIterator<Item = PathBuf>) {
        let mut extra = BTreeMap::new();
        let captured = match &mut self.0 {
            Capture::Paths(paths) => paths,
            Capture::None | Capture::Read { .. } => &mut extra,
        };
        for path in paths {
            // FileChange stores UTF-8 names. A lossy spelling may name another file.
            if path.to_str().is_none() {
                continue;
            }
            // An unreadable target has no aliases we can prove. Keep the
            // named entry so read_prior can report it as omitted.
            let target = resolve_path(&path).unwrap_or_else(|_| path.clone());
            if let std::collections::btree_map::Entry::Vacant(entry) = captured.entry(target) {
                let prior = read_prior(&path, MAX_FILE_BYTES).await;
                entry.insert((path, prior));
            }
        }
        if !extra.is_empty() {
            self.0 = Capture::Paths(extra);
        }
    }
    pub fn merge_writes(&mut self, late: Self) {
        let Capture::Paths(late) = late.0 else { return };
        match &mut self.0 {
            Capture::Paths(prior) => {
                for (target, capture) in late {
                    prior.entry(target).or_insert(capture);
                }
            }
            Capture::None | Capture::Read { .. } => self.0 = Capture::Paths(late),
        }
    }
    pub async fn finish(
        self,
        store: &SessionStore,
        session: SessionId,
        message: MessageId,
        call: ToolCallId,
        output: Option<&Value>,
        ws: (&super::WorkspaceWatches, &Path),
    ) -> Result<CapturedFiles, CoreError> {
        let mut b = BatchBlobBudget::default();
        self.finish_in_wave(
            store,
            session,
            message,
            Some(call),
            output,
            ws,
            &mut b,
            &mut None,
        )
        .await
    }
    #[allow(clippy::too_many_arguments)]
    pub async fn finish_in_wave(
        self,
        store: &SessionStore,
        session: SessionId,
        message: MessageId,
        call: Option<ToolCallId>,
        output: Option<&Value>,
        ws: (&super::WorkspaceWatches, &Path),
        budget: &mut BatchBlobBudget,
        checkpoint: &mut Option<ToolFileCheckpoint>,
    ) -> Result<CapturedFiles, CoreError> {
        if matches!(self.0, Capture::None) {
            return Ok((vec![], None, vec![]));
        }
        let ((watches, wd), mut stamps) = (ws, Vec::new());
        if checkpoint.is_none() {
            *checkpoint = Some(watches.tool_cut(wd, session).await);
        }
        let changed = match self.0 {
            Capture::None => unreachable!("empty capture returned above"),
            Capture::Read {
                path,
                grep_wd,
                local_reads,
            } => {
                if let Some(out) = output {
                    let mut ps: BTreeSet<PathBuf> = path.into_iter().collect();
                    let gs = out
                        .pointer("/metadata/display/groups")
                        .and_then(Value::as_array);
                    if let (Some(wd), Some(gs)) = (grep_wd, gs) {
                        ps.extend(
                            gs.iter()
                                .filter_map(|g| txt(g, "path"))
                                .filter_map(|p| local_target(&wd, p, local_reads.as_ref())),
                        );
                    }
                    for p in ps {
                        if let Some(s) = stamp(&p).await
                            && s.size.is_some()
                        {
                            stamps.push(s);
                        }
                    }
                }
                vec![]
            }
            Capture::Paths(paths) => {
                let mut ch = Vec::new();
                for (target, (p, prior)) in paths {
                    let diff = changed_since(&p, &prior).await;
                    let alias = target != p && target.to_str().is_some();
                    if diff || output.is_some() {
                        // Native watches report the target, while reads and
                        // polling may already track the link by its own name.
                        if let Some(s) = stamp(&p).await {
                            stamps.push(s);
                        }
                        // The file opened by the tool may not be the one we saved.
                        if p != target && !resolve_path(&p).is_ok_and(|now| now == target) {
                            ch.push((
                                p,
                                Prior::Omitted(0, None, "link target changed during write"),
                            ));
                            continue;
                        }
                        if alias && let Some(s) = stamp(&target).await {
                            stamps.push(s);
                        }
                    }
                    if diff {
                        // Pin the destination now, before a link can be repointed.
                        // Continue an existing undo chain under its recorded name.
                        let path = if alias
                            && !store
                                .with_projection(session, |pr| {
                                    pr.session
                                        .messages
                                        .iter()
                                        .rev()
                                        .flat_map(|m| &m.file_changes)
                                        .any(|f| Path::new(&f.path) == p)
                                })
                                .await?
                        {
                            target
                        } else {
                            p
                        };
                        ch.push((path, prior));
                    }
                }
                ch
            }
        };
        if let Some(cp) = checkpoint {
            cp.observe(&stamps);
        }
        if changed.is_empty() {
            return Ok((vec![], None, stamps));
        }
        let (mut blobs, mut files) = (vec![], Vec::with_capacity(changed.len()));
        for (p, prior) in changed {
            let before = budget.keep_prior(store, session, prior, &mut blobs).await?;
            files.push(FileChange {
                path: p.to_string_lossy().into_owned(),
                before,
                observed: false,
            });
        }
        let ev = Event::FilesChanged {
            session,
            message,
            call,
            files,
        };
        Ok((blobs, Some(ev), stamps))
    }
}
fn txt<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(Value::as_str)
}
async fn stamp(p: &Path) -> Option<FileStamp> {
    let abs = std::path::absolute(p).ok()?;
    stamp_metadata(&abs, tokio::fs::metadata(&abs).await)
}
#[cfg(target_os = "linux")]
pub(super) fn stamp_sync(p: &Path) -> Option<FileStamp> {
    stamp_metadata(p, std::fs::metadata(p))
}
pub(super) fn stamp_metadata(
    p: &Path,
    meta: std::io::Result<std::fs::Metadata>,
) -> Option<FileStamp> {
    let (mtime_ns, size) = match meta {
        Ok(m) if m.is_file() => {
            let ns = match m.modified().ok()?.duration_since(UNIX_EPOCH) {
                Ok(d) => d.as_nanos() as i128,
                Err(e) => -(e.duration().as_nanos() as i128),
            };
            (Some(i64::try_from(ns).ok()?), Some(m.len()))
        }
        Ok(_) => (None, None),
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            (None, None)
        }
        Err(_) => return None,
    };
    Some(FileStamp {
        path: p.to_string_lossy().into_owned(),
        mtime_ns,
        size,
    })
}
pub(super) async fn external_changes(known: &BTreeMap<String, FileStamp>) -> Vec<FileStamp> {
    let mut out = vec![];
    for (p, b) in known {
        if let Some(a) = stamp(Path::new(p)).await
            && a != *b
        {
            out.push(a);
        }
    }
    out
}
pub fn observation(session: SessionId, external: bool, files: Vec<FileStamp>) -> Option<Event> {
    (!files.is_empty()).then_some(Event::FilesObserved {
        session,
        external,
        files,
    })
}
async fn read_prior(p: &Path, limit: u64) -> Prior {
    let m = match tokio::fs::metadata(p).await {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Prior::Absent,
        Err(_) => return Prior::Omitted(0, None, "unreadable"),
    };
    if !m.is_file() {
        return Prior::NotFile;
    }
    let omitted = |r| Prior::Omitted(m.len(), m.modified().ok(), r);
    if m.len() > limit {
        return omitted(if m.len() > MAX_FILE_BYTES {
            "too_large"
        } else {
            "snapshot_budget"
        });
    }
    tokio::fs::read(p)
        .await
        .map_or_else(|_| omitted("unreadable"), Prior::Content)
}
pub(crate) async fn verify_restore_snapshot(path: &Path, saved: &FileState) -> Result<(), String> {
    let unchanged = match saved {
        FileState::Absent => matches!(
            tokio::fs::symlink_metadata(path).await,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound
        ),
        FileState::Stored { hash, size } => match read_prior(path, *size).await {
            Prior::Content(bytes) => {
                bytes.len() as u64 == *size && format!("{:x}", Sha256::digest(&bytes)) == *hash
            }
            _ => false,
        },
        FileState::Omitted { .. } => unreachable!("restore checks a restorable snapshot"),
    };
    if unchanged {
        Ok(())
    } else {
        Err("file changed since the snapshot; file left unchanged".into())
    }
}
async fn changed_since(p: &Path, prior: &Prior) -> bool {
    match (prior, tokio::fs::metadata(p).await.ok()) {
        (Prior::Absent, None) => false,
        (Prior::Absent, Some(m)) => m.is_file(),
        (Prior::NotFile, m) => m.is_some_and(|m| m.is_file()),
        (Prior::Content(_) | Prior::Omitted(..), None) => true,
        (Prior::Content(b), Some(m)) => {
            !m.is_file()
                || m.len() != b.len() as u64
                || tokio::fs::read(p).await.map_or(true, |c| c != *b)
        }
        (Prior::Omitted(len, modified, _), Some(m)) => {
            !m.is_file() || m.len() != *len || m.modified().ok() != *modified
        }
    }
}
#[derive(Default)]
enum BudgetState {
    #[default]
    Unloaded,
    Loaded(u64, HashSet<String>),
    Unavailable,
}
#[derive(Default)]
pub struct BatchBlobBudget(BudgetState);
impl BatchBlobBudget {
    pub async fn load(store: &SessionStore, session: SessionId) -> Result<Self, CoreError> {
        let inv = store.file_blob_inventory(session).await?;
        Ok(Self(BudgetState::Loaded(
            inv.values().sum(),
            inv.into_keys().collect(),
        )))
    }
    pub async fn snapshot_path(
        &mut self,
        store: &SessionStore,
        session: SessionId,
        path: &Path,
    ) -> Result<FileState, CoreError> {
        let mut blobs = vec![];
        let prior = read_prior(path, MAX_FILE_BYTES).await;
        let st = self.keep_prior(store, session, prior, &mut blobs).await?;
        if let Some((h, b)) = blobs.pop() {
            store.put_file_blob(session, &h, &b).await?;
        }
        Ok(st)
    }
    async fn keep_prior(
        &mut self,
        store: &SessionStore,
        session: SessionId,
        prior: Prior,
        blobs: &mut Vec<FileBlob>,
    ) -> Result<FileState, CoreError> {
        let omitted = |size, r: &str| {
            Ok(FileState::Omitted {
                size,
                reason: r.into(),
            })
        };
        let bytes = match prior {
            Prior::Absent | Prior::NotFile => return Ok(FileState::Absent),
            Prior::Content(b) => b,
            Prior::Omitted(size, _, r) => return omitted(size, r),
        };
        let size = bytes.len() as u64;
        if matches!(self.0, BudgetState::Unloaded) {
            match store.file_blob_inventory(session).await {
                Ok(inv) => {
                    self.0 = BudgetState::Loaded(inv.values().sum(), inv.into_keys().collect())
                }
                Err(e) if e.is_storage_fault() => {
                    self.0 = BudgetState::Unavailable;
                    return omitted(size, "store unavailable");
                }
                Err(e) => return Err(e.into()),
            }
        }
        let BudgetState::Loaded(used, hashes) = &mut self.0 else {
            return omitted(size, "store unavailable");
        };
        let hash = format!("{:x}", Sha256::digest(&bytes));
        if !hashes.contains(&hash) {
            if used.saturating_add(size) > MAX_SESSION_BLOB_BYTES {
                return omitted(size, "session_cap");
            }
            *used += size;
            hashes.insert(hash.clone());
            blobs.push((hash.clone(), bytes));
        }
        Ok(FileState::Stored { hash, size })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn mixed_effects_do_not_capture_an_unrelated_local_namesake() {
        use crate::tool::effects::{EffectClass, Exclusivity, ReportedEffects};
        let dir = tempfile::tempdir().unwrap();
        let effects = ReportedEffects {
            class: EffectClass::WorkspaceWrite,
            exclusivity: Exclusivity::Concurrent,
            reads: vec!["config.txt".into()],
            writes: vec!["virt://doc.txt".into(), "cache.txt".into()],
        }
        .resolve(dir.path());
        let cap = FileCapture::before_with_effects(
            "write",
            &json!({"path":"doc.txt", "cache":"cache.txt"}),
            dir.path(),
            Some(&effects),
        )
        .await;
        assert!(matches!(cap.0, Capture::None));
        let read = FileCapture::before_with_effects(
            "read",
            &json!({"path":"config.txt"}),
            dir.path(),
            Some(&effects),
        )
        .await;
        assert!(matches!(read.0, Capture::Read {path:Some(p), ..} if p.ends_with("config.txt")));
    }

    #[tokio::test]
    async fn mixed_grep_observes_local_groups_without_an_input_path() {
        use crate::tool::effects::{EffectClass, Exclusivity, ReportedEffects};
        let dir = tempfile::tempdir().unwrap();
        let effects = ReportedEffects {
            class: EffectClass::ReadOnly,
            exclusivity: Exclusivity::Concurrent,
            reads: vec!["src.txt".into(), "virt://index".into()],
            writes: vec![],
        }
        .resolve(dir.path());
        std::fs::write(dir.path().join("src.txt"), "needle").unwrap();
        std::fs::write(dir.path().join("index"), "unrelated").unwrap();
        let cap = FileCapture::before_with_effects(
            "grep",
            &json!({"pattern":"needle"}),
            dir.path(),
            Some(&effects),
        )
        .await;
        let store = SessionStore::connect_memory().await.unwrap();
        let watches = super::super::WorkspaceWatches::default();
        let (_, _, stamps) = cap
            .finish(
                &store,
                SessionId::new(),
                MessageId::new(),
                ToolCallId::new(),
                Some(&json!({"metadata":{"display":{"groups":[{"path":"src.txt"},{"path":"index"}]}}})),
                (&watches, dir.path()),
            )
            .await
            .unwrap();
        assert_eq!(stamps.len(), 1);
        assert!(stamps[0].path.ends_with("src.txt"));
    }

    #[tokio::test]
    async fn a_link_retargeted_during_a_write_has_no_reliable_preimage() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let link = root.join("link");
        std::fs::write(root.join("a"), "old").unwrap();
        std::fs::write(root.join("b"), "other").unwrap();
        std::os::unix::fs::symlink("a", &link).unwrap();
        let cap = FileCapture::before("write", &json!({"path":"link"}), &root).await;
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink("b", &link).unwrap();
        std::fs::write(&link, "new").unwrap();

        let store = SessionStore::connect_memory().await.unwrap();
        let watches = super::super::WorkspaceWatches::default();
        let (_, event, stamps) = cap
            .finish(
                &store,
                SessionId::new(),
                MessageId::new(),
                ToolCallId::new(),
                Some(&json!({})),
                (&watches, &root),
            )
            .await
            .unwrap();
        let Some(Event::FilesChanged { files, .. }) = event else {
            panic!()
        };
        assert_eq!(files.len(), 1);
        assert!(
            matches!(&files[0].before, FileState::Omitted { reason, .. }
            if reason == "link target changed during write"),
            "{files:?}"
        );
        assert_eq!(files[0].path, link.to_string_lossy());
        assert!(!stamps.iter().any(|s| s.path.ends_with("/a")));
    }

    #[tokio::test]
    async fn writes_preserve_the_observed_link_name_across_sessions() {
        use crate::tool::effects::{EffectClass, Exclusivity, ReportedEffects};
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("link.txt");
        let file = dir.path().join("target.txt");
        std::os::unix::fs::symlink("target.txt", &link).unwrap();
        let store = SessionStore::connect_memory().await.unwrap();
        let watches = super::super::WorkspaceWatches::default();
        let session = SessionId::new();
        let mixed = ReportedEffects {
            class: EffectClass::WorkspaceWrite,
            exclusivity: Exclusivity::Concurrent,
            reads: vec![],
            writes: vec!["link.txt".into(), "virt://entry".into()],
        }
        .resolve(dir.path());
        for effects in [None, Some(&mixed)] {
            std::fs::write(&file, "a").unwrap();
            // A previous read observed the link by its original spelling.
            let old = stamp(&link).await.unwrap();
            let mut known = BTreeMap::from([(old.path.clone(), old)]);
            let mut cap = FileCapture::before_with_effects(
                "write",
                &json!({"path":"link.txt"}),
                dir.path(),
                effects,
            )
            .await;
            if effects.is_some() {
                cap.add_paths([file.canonicalize().unwrap()]).await;
            }
            std::fs::write(&link, "bb").unwrap();
            let (_, event, stamps) = cap
                .finish(
                    &store,
                    session,
                    MessageId::new(),
                    ToolCallId::new(),
                    Some(&json!({})),
                    (&watches, dir.path()),
                )
                .await
                .unwrap();
            known.extend(stamps.into_iter().map(|s| (s.path.clone(), s)));
            assert_eq!(external_changes(&known).await, vec![]);
            let Some(Event::FilesChanged { files, .. }) = event else {
                panic!()
            };
            assert_eq!(files.len(), 1);
            let target = file.canonicalize().unwrap();
            assert!(known.contains_key(target.to_str().unwrap()));
            assert_eq!(files[0].path, target.to_string_lossy());
        }
    }

    #[tokio::test]
    async fn capture_write_edit_read_and_blob_dedup_workflow() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::connect_memory().await.unwrap();
        let (session, msg, watches) = (
            SessionId::new(),
            MessageId::new(),
            super::super::WorkspaceWatches::default(),
        );
        let f = dir.path().join("a.txt");
        std::fs::write(&f, "before").unwrap();
        let cap = FileCapture::before("edit", &json!({"path": "a.txt"}), dir.path()).await;
        std::fs::write(&f, "after").unwrap();
        let mut budget = BatchBlobBudget::default();
        let (blobs, ev, stamps) = cap
            .finish_in_wave(
                &store,
                session,
                msg,
                Some(ToolCallId::new()),
                Some(&json!({})),
                (&watches, dir.path()),
                &mut budget,
                &mut None,
            )
            .await
            .unwrap();
        assert_eq!(blobs.len(), 1);
        assert!(matches!(ev, Some(Event::FilesChanged { ref files, .. }) if files.len() == 1));
        assert!(observation(session, false, stamps).is_some());

        let f2 = dir.path().join("b.txt");
        std::fs::write(&f2, "before").unwrap();
        let cap2 = FileCapture::before("write", &json!({"path": "b.txt"}), dir.path()).await;
        std::fs::write(&f2, "changed").unwrap();
        let (blobs2, _, _) = cap2
            .finish_in_wave(
                &store,
                session,
                msg,
                Some(ToolCallId::new()),
                Some(&json!({})),
                (&watches, dir.path()),
                &mut budget,
                &mut None,
            )
            .await
            .unwrap();
        assert!(blobs2.is_empty());
    }

    #[tokio::test]
    async fn bash_records_no_file_changes_in_git_worktree() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert!(
            std::process::Command::new("git")
                .args(["init", "-q"])
                .current_dir(root)
                .status()
                .unwrap()
                .success()
        );
        let cap =
            FileCapture::before("bash", &json!({"command": "echo fresh > new.txt"}), root).await;
        std::fs::write(root.join("new.txt"), "fresh").unwrap();
        let store = SessionStore::connect_memory().await.unwrap();
        let watches = super::super::WorkspaceWatches::default();
        let (blobs, changes, stamps) = cap
            .finish(
                &store,
                SessionId::new(),
                MessageId::new(),
                ToolCallId::new(),
                Some(&json!({})),
                (&watches, root),
            )
            .await
            .unwrap();
        assert!(blobs.is_empty() && changes.is_none() && stamps.is_empty());
    }
}
