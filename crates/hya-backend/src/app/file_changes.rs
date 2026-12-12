use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use notify::{Config, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};

use crate::app::lock_unpoison;

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum WatchPath {
    File,
    Tree,
    PluginTree,
}
type Targets = BTreeSet<(PathBuf, WatchPath)>;

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct FileIdentity {
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
    #[cfg(not(unix))]
    created: Option<std::time::SystemTime>,
}

impl FileIdentity {
    pub(crate) fn read(path: &Path) -> std::io::Result<Option<Self>> {
        match std::fs::metadata(path) {
            Ok(m) => Ok(Some(Self::from_metadata(&m))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }
    fn from_metadata(m: &std::fs::Metadata) -> Self {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt as _;
        Self {
            #[cfg(unix)]
            device: m.dev(),
            #[cfg(unix)]
            inode: m.ino(),
            #[cfg(not(unix))]
            created: m.created().ok(),
        }
    }
}

pub(crate) struct FileChanges {
    generation: Arc<AtomicU64>,
    unreliable: Arc<AtomicBool>,
    polling: AtomicBool,
    targets: Arc<RwLock<Targets>>,
    state: Mutex<WatchState>,
}

struct WatchState {
    native: Option<RecommendedWatcher>,
    polling: Option<FingerprintPoller>,
    watched: BTreeMap<PathBuf, (RecursiveMode, FileIdentity)>,
}

impl FileChanges {
    pub fn new() -> Self {
        let (generation, unreliable, targets) = (
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(RwLock::new(Targets::new())),
        );
        let (g, u, t) = (
            Arc::clone(&generation),
            Arc::clone(&unreliable),
            Arc::clone(&targets),
        );
        let native = (RecommendedWatcher::kind() != notify::WatcherKind::PollWatcher)
            .then(|| {
                RecommendedWatcher::new(
                    move |res: notify::Result<Event>| {
                        let Ok(ev) = res else {
                            u.store(true, Ordering::Release);
                            g.fetch_add(1, Ordering::Release);
                            return;
                        };
                        let hit = ev.need_rescan()
                            || (!matches!(ev.kind, EventKind::Access(_))
                                && t.read()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                                    .iter()
                                    .any(|(tgt, mode)| {
                                        ev.paths.iter().any(|p| {
                                            tgt.starts_with(p)
                                                || match mode {
                                                    WatchPath::File => false,
                                                    WatchPath::Tree => p.starts_with(tgt),
                                                    WatchPath::PluginTree => {
                                                        p.strip_prefix(tgt).is_ok_and(|rel| {
                                                            rel.components().count() == 1
                                                                || rel.file_name().is_some_and(
                                                                    |n| n == "plugin.toml",
                                                                )
                                                        })
                                                    }
                                                }
                                        })
                                    }));
                        if hit {
                            g.fetch_add(1, Ordering::Release);
                        }
                    },
                    Config::default().with_follow_symlinks(false),
                )
                .ok()
            })
            .flatten();
        let polling = AtomicBool::new(native.is_none());
        Self {
            generation,
            unreliable,
            polling,
            targets,
            state: Mutex::new(WatchState {
                native,
                polling: None,
                watched: BTreeMap::new(),
            }),
        }
    }

    pub(crate) fn generation(&self) -> Option<u64> {
        (!self.unreliable.load(Ordering::Acquire)).then(|| self.generation.load(Ordering::Acquire))
    }
    pub(crate) fn native_generation(&self) -> Option<u64> {
        (!self.polling.load(Ordering::Acquire))
            .then(|| self.generation())
            .flatten()
    }
    pub(crate) fn invalidate(&self) {
        self.generation.fetch_add(1, Ordering::Release);
    }

    pub(crate) fn set_paths(&self, paths: impl IntoIterator<Item = (PathBuf, WatchPath)>) {
        let Ok(cwd) = std::env::current_dir() else {
            self.unreliable.store(true, Ordering::Release);
            return;
        };
        let mut targets = Targets::new();
        for (p, mode) in paths {
            let p = cwd.join(p);
            #[cfg(target_os = "macos")]
            let p = if mode == WatchPath::Tree {
                event_tree_path(&mut targets, &p).unwrap_or(p)
            } else {
                p
            };
            match mode {
                WatchPath::File => add_file_target(&mut targets, &p),
                WatchPath::PluginTree => {
                    if let Ok(r) = p.canonicalize() {
                        targets.insert((r, mode));
                    }
                    if let Ok(es) = std::fs::read_dir(&p) {
                        for e in es.flatten() {
                            add_file_target(&mut targets, &e.path().join("plugin.toml"));
                        }
                    }
                }
                WatchPath::Tree => {}
            }
            targets.insert((p, mode));
        }
        let mut state = lock_unpoison(&self.state);
        let st = &mut *state;
        *self
            .targets
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = targets.clone();
        let mut desired = BTreeMap::new();
        for (p, mode) in &targets {
            if *mode != WatchPath::File
                && let Some(id) = dir_id(p)
            {
                desired.insert(p.clone(), (RecursiveMode::Recursive, id));
            }
            if let Some((anc, id)) = p
                .parent()
                .into_iter()
                .flat_map(Path::ancestors)
                .find_map(|d| Some((d, dir_id(d)?)))
            {
                desired
                    .entry(anc.to_path_buf())
                    .or_insert((RecursiveMode::NonRecursive, id));
            }
        }
        if let Some(native) = &mut st.native {
            let ok = !self.unreliable.load(Ordering::Acquire)
                && (|| -> notify::Result<()> {
                    for (p, prev) in &st.watched {
                        if desired.get(p) != Some(prev) {
                            let _ = native.unwatch(p);
                        }
                    }
                    for (p, next) in &desired {
                        if st.watched.get(p) != Some(next) {
                            native.watch(p, next.0)?;
                        }
                    }
                    Ok(())
                })()
                .is_ok();
            if ok {
                st.watched = desired;
                return;
            }
            self.polling.store(true, Ordering::Release);
            st.native = None;
            st.watched.clear();
        }
        if let Some(poller) = &st.polling {
            poller.watch(targets);
            return;
        }
        st.polling = FingerprintPoller::new(Arc::clone(&self.generation), targets).ok();
        self.unreliable
            .store(st.polling.is_none(), Ordering::Release);
    }
}

// FSEvents reports physical paths (e.g. /private/var for /var). Resolve
// the longest existing prefix even when a project has no .hya/bundles yet,
// so the first creation matches the non-recursive ancestor watch as well.
#[cfg(any(target_os = "macos", all(test, unix)))]
fn event_tree_path(targets: &mut Targets, path: &Path) -> Option<PathBuf> {
    // lstat follows the final link when its spelling ends in a slash.
    for ancestor in path.components().as_path().ancestors() {
        if let Ok(mut resolved) = ancestor.canonicalize() {
            // Replacing any link on the way to the tree is reported in
            // its physical parent, outside the previously resolved tree.
            if resolved != ancestor {
                for link in ancestor.ancestors().filter(|p| p.is_symlink()) {
                    let name = link.parent()?.canonicalize().ok()?.join(link.file_name()?);
                    targets.insert((name, WatchPath::File));
                }
            }
            if ancestor != path {
                resolved.push(path.strip_prefix(ancestor).ok()?);
            }
            return Some(resolved);
        }
    }
    None
}

#[cfg(all(test, unix))]
#[test]
fn tree_watch_tracks_the_link_and_its_current_destination() -> std::io::Result<()> {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let link = root.join("bundles");
    for name in ["one", "two"] {
        let dest = root.join(name);
        std::fs::create_dir_all(dest.join("skills"))?;
        symlink(&dest, root.join("next"))?;
        std::fs::rename(root.join("next"), &link)?;
        let mut targets = Targets::new();
        for suffix in ["", "skills", "missing"] {
            targets.clear();
            assert_eq!(
                event_tree_path(&mut targets, &link.join(suffix)),
                Some(dest.join(suffix))
            );
            assert!(targets.contains(&(link.clone(), WatchPath::File)));
        }
    }
    Ok(())
}

#[cfg(all(test, target_os = "macos"))]
#[test]
fn fsevents_observes_retargeted_skill_tree() -> std::io::Result<()> {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let link = root.join(".hya");
    let tree = link.join("skills");
    for dest in ["one", "two"] {
        std::fs::create_dir_all(root.join(dest).join("skills"))?;
    }
    symlink(root.join("one"), &link)?;
    let changes = FileChanges::new();
    for replace in [true, false] {
        changes.set_paths([(tree.clone(), WatchPath::Tree)]);
        let start = changes
            .native_generation()
            .ok_or_else(|| std::io::Error::other("native watch unavailable"))?;
        if replace {
            symlink(root.join("two"), root.join("next"))?;
            std::fs::rename(root.join("next"), &link)?;
        } else {
            std::fs::write(root.join("two/skills/SKILL.md"), "skill")?;
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while changes.native_generation() == Some(start) && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            changes.native_generation().is_some_and(|g| g > start),
            "replace={replace}"
        );
    }
    Ok(())
}

fn dir_id(p: &Path) -> Option<FileIdentity> {
    let m = std::fs::metadata(p).ok()?;
    m.is_dir().then(|| FileIdentity::from_metadata(&m))
}

fn add_file_target(targets: &mut Targets, path: &Path) {
    targets.insert((path.to_owned(), WatchPath::File));
    if let Ok(r) = path.canonicalize() {
        targets.insert((r, WatchPath::File));
    } else if let (Some(p), Some(n)) = (path.parent(), path.file_name())
        && let Ok(r) = p.canonicalize()
    {
        targets.insert((r.join(n), WatchPath::File));
    }
}

#[derive(PartialEq, Eq)]
struct Stamp(FileIdentity, Option<std::time::SystemTime>, u64);

fn fingerprint(paths: &Targets) -> BTreeMap<PathBuf, Stamp> {
    fn rec(out: &mut BTreeMap<PathBuf, Stamp>, p: &Path, tree: bool) {
        let Ok(m) = std::fs::symlink_metadata(p) else {
            return;
        };
        out.insert(
            p.to_owned(),
            Stamp(FileIdentity::from_metadata(&m), m.modified().ok(), m.len()),
        );
        if tree
            && m.is_dir()
            && let Ok(es) = std::fs::read_dir(p)
        {
            for e in es.flatten() {
                rec(out, &e.path(), true);
            }
        }
    }
    let mut out = BTreeMap::new();
    for (p, mode) in paths {
        rec(&mut out, p, *mode == WatchPath::Tree);
        if *mode == WatchPath::PluginTree
            && let Ok(es) = std::fs::read_dir(p)
        {
            for e in es.flatten() {
                let d = e.path();
                rec(&mut out, &d, false);
                let mut m = Targets::new();
                add_file_target(&mut m, &d.join("plugin.toml"));
                for (mp, _) in m {
                    rec(&mut out, &mp, false);
                }
            }
        }
    }
    out
}

struct FingerprintPoller {
    generation: Arc<AtomicU64>,
    work: Arc<Mutex<(Targets, BTreeMap<PathBuf, Stamp>)>>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl FingerprintPoller {
    fn new(generation: Arc<AtomicU64>, paths: Targets) -> std::io::Result<Self> {
        let work = Arc::new(Mutex::new((paths.clone(), fingerprint(&paths))));
        let stop = Arc::new(AtomicBool::new(false));
        let (w, s, g) = (
            Arc::clone(&work),
            Arc::clone(&stop),
            Arc::clone(&generation),
        );
        let thread = std::thread::Builder::new()
            .name("hya-file-watch".into())
            .spawn(move || {
                while !s.load(Ordering::Acquire) {
                    std::thread::park_timeout(Duration::from_millis(250));
                    if s.load(Ordering::Acquire) {
                        break;
                    }
                    let mut job = lock_unpoison(&w);
                    let fresh = fingerprint(&job.0);
                    if fresh != job.1 {
                        job.1 = fresh;
                        g.fetch_add(1, Ordering::Release);
                    }
                }
            })?;
        Ok(Self {
            generation,
            work,
            stop,
            thread: Some(thread),
        })
    }
    fn watch(&self, paths: Targets) {
        let mut job = lock_unpoison(&self.work);
        if job.0 != paths {
            let next = fingerprint(&paths);
            if fingerprint(&job.0) != job.1 {
                self.generation.fetch_add(1, Ordering::Release);
            }
            *job = (paths, next);
        }
    }
}

impl Drop for FingerprintPoller {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            t.thread().unpark();
            let _ = t.join();
        }
    }
}
