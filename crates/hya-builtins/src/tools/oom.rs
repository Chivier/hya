//! Memory-exhaustion (OOM) kill detection for supervised background jobs.
//!
//! Only runs when a job ended with `SIGKILL` (signal 9) or exit code `137`
//! (e.g., `bash` reaped an OOM-killed child and exited with `128 + 9`), keeping
//! normal exits zero-overhead.
//!
//! - **Linux**: Snapshots the deepest readable cgroup v2 (`memory.events`
//!   `oom_kill`) or cgroup v1 (`memory.oom_control` `oom_kill`) counter for the
//!   job's cgroup (falling back up to the deepest readable ancestor when the
//!   leaf lacks one, e.g. container namespaces or undelegated `+memory`, while
//!   stopping at the first readable file so sibling-cgroup OOMs do not cause
//!   false positives). On exit, if any snapshotted counter increased, the kill
//!   is classified as OOM. Jobs share hya's cgroup and the counter names no
//!   process, so this is a likely cause, not a proven one, and is worded that
//!   way to the model. When cgroup counters do not confirm OOM (or cgroupfs
//!   is unavailable), performs a non-blocking, permission-safe best-effort
//!   `/dev/kmsg` check.
//! - **macOS**: Uses `kqueue` `EVFILT_PROC` with `NOTE_EXIT_DETAIL` to observe
//!   the kernel's `NOTE_EXIT_MEMORY` flag (delivered in `kevent.data`) without
//!   privileges or false positives on plain `kill -9` or `exit 137`.

#[cfg(any(target_os = "linux", test))]
use std::collections::HashSet;
#[cfg(any(target_os = "linux", test))]
use std::path::{Path, PathBuf};

/// Whether an exit status warrants checking OS OOM indicators.
///
/// Covers both Case A (direct `SIGKILL` on the shell or `exec`'d command) and
/// Case B (a child process was OOM-killed and the shell exited with `137`).
pub(super) fn should_check_oom(exit_code: Option<i32>, signal: Option<i32>) -> bool {
    signal == Some(libc::SIGKILL) || exit_code == Some(128 + libc::SIGKILL)
}

#[cfg(any(target_os = "linux", test))]
#[derive(Clone, Debug, Eq, PartialEq)]
enum CgroupEntry {
    V2(String),
    V1Memory {
        controller_dir: String,
        path: String,
    },
}

#[cfg(any(target_os = "linux", test))]
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct CgroupCounter {
    path: PathBuf,
    initial: u64,
}

/// Snapshot of OS OOM counters taken when a background job starts.
#[derive(Clone, Debug, Default)]
pub(super) struct OomSnapshot {
    #[cfg(target_os = "linux")]
    counters: Vec<CgroupCounter>,
    #[cfg(target_os = "linux")]
    cgroup_paths: Vec<String>,
    #[cfg(target_os = "linux")]
    spawn_mono_us: Option<u64>,
}

impl OomSnapshot {
    /// Capture OOM counter baselines right before spawning a background job.
    pub(super) fn capture_before_spawn() -> Self {
        #[cfg(target_os = "linux")]
        {
            let content = std::fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
            let cgroup_root = Path::new("/sys/fs/cgroup");
            let counters = collect_cgroup_counters(cgroup_root, &content);
            let cgroup_paths = extract_cgroup_paths(&content);
            Self {
                counters,
                cgroup_paths,
                spawn_mono_us: monotonic_us(),
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            Self::default()
        }
    }

    /// Merge any cgroup counter files specific to the spawned child PID
    /// (in case the child resides in a different cgroup than `self`).
    pub(super) fn merge_child(&mut self, pid: u32) {
        #[cfg(target_os = "linux")]
        {
            let Ok(content) = std::fs::read_to_string(format!("/proc/{pid}/cgroup")) else {
                return;
            };
            let existing: HashSet<PathBuf> = self.counters.iter().map(|c| c.path.clone()).collect();
            for counter in collect_cgroup_counters(Path::new("/sys/fs/cgroup"), &content) {
                if !existing.contains(&counter.path) {
                    self.counters.push(counter);
                }
            }
            for path in extract_cgroup_paths(&content) {
                if !self.cgroup_paths.contains(&path) {
                    self.cgroup_paths.push(path);
                }
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = pid;
        }
    }

    /// Determine whether the job was likely killed due to memory exhaustion.
    ///
    /// Returns `false` immediately for normal exits (zero extra I/O).
    pub(super) fn detect_oom(
        &self,
        pid: u32,
        exit_code: Option<i32>,
        signal: Option<i32>,
        darwin_exit_memory: bool,
    ) -> bool {
        if !should_check_oom(exit_code, signal) {
            return false;
        }
        #[cfg(target_os = "linux")]
        {
            let _ = darwin_exit_memory;
            if check_cgroup_counters_increased(&self.counters) {
                return true;
            }
            if self.counters.is_empty() {
                return check_kmsg_oom(pid, self.spawn_mono_us, &self.cgroup_paths);
            }
            false
        }
        #[cfg(target_os = "macos")]
        {
            let _ = pid;
            darwin_exit_memory
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (pid, darwin_exit_memory);
            false
        }
    }
}

/// Parse `/proc/<pid>/cgroup` lines into relevant v2 unified and v1 memory entries.
#[cfg(any(target_os = "linux", test))]
fn parse_proc_cgroup(content: &str) -> Vec<CgroupEntry> {
    let mut entries = Vec::new();
    for line in content.lines() {
        let mut parts = line.splitn(3, ':');
        let (Some(hierarchy), Some(controllers), Some(path)) =
            (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        let path = path.trim();
        if path.is_empty() {
            continue;
        }
        if hierarchy == "0" && controllers.is_empty() {
            entries.push(CgroupEntry::V2(path.to_owned()));
        } else if controllers.split(',').any(|c| c == "memory") {
            entries.push(CgroupEntry::V1Memory {
                controller_dir: controllers.to_owned(),
                path: path.to_owned(),
            });
        }
    }
    entries
}

#[cfg(any(target_os = "linux", test))]
fn extract_cgroup_paths(content: &str) -> Vec<String> {
    parse_proc_cgroup(content)
        .into_iter()
        .map(|entry| match entry {
            CgroupEntry::V2(p) | CgroupEntry::V1Memory { path: p, .. } => p,
        })
        .collect()
}

/// Parse an exact `oom_kill <count>` entry from Linux cgroup v2 `memory.events`
/// or cgroup v1 `memory.oom_control`. Ignores keys such as `oom_kill_disable`
/// or `oom_group_kill`.
#[cfg(any(target_os = "linux", test))]
fn parse_oom_kill_count(content: &str) -> Option<u64> {
    content.lines().find_map(|line| {
        let mut parts = line.split_ascii_whitespace();
        (parts.next()? == "oom_kill").then(|| parts.next()?.parse::<u64>().ok())?
    })
}

/// Snapshot the deepest readable `oom_kill` counter file for each cgroup entry
/// (walking upward to `cgroup_root` only until the first readable counter file
/// is found, so container namespaces and undelegated `+memory` subtrees work
/// without letting unrelated sibling-cgroup OOMs trigger false positives).
#[cfg(any(target_os = "linux", test))]
fn collect_cgroup_counters(cgroup_root: &Path, proc_cgroup_content: &str) -> Vec<CgroupCounter> {
    let mut counters = Vec::new();
    let mut seen = HashSet::new();
    for entry in parse_proc_cgroup(proc_cgroup_content) {
        match entry {
            CgroupEntry::V2(rel) => {
                walk_up_to_root(cgroup_root, &rel, "memory.events", &mut seen, &mut counters);
            }
            CgroupEntry::V1Memory {
                controller_dir,
                path,
            } => {
                let mem_root = cgroup_root.join("memory");
                walk_up_to_root(
                    &mem_root,
                    &path,
                    "memory.oom_control",
                    &mut seen,
                    &mut counters,
                );
                if controller_dir != "memory" {
                    let combined_root = cgroup_root.join(&controller_dir);
                    walk_up_to_root(
                        &combined_root,
                        &path,
                        "memory.oom_control",
                        &mut seen,
                        &mut counters,
                    );
                }
            }
        }
    }
    counters
}

#[cfg(any(target_os = "linux", test))]
fn walk_up_to_root(
    root: &Path,
    rel_cgroup_path: &str,
    file_name: &str,
    seen: &mut HashSet<PathBuf>,
    out: &mut Vec<CgroupCounter>,
) {
    let trimmed = rel_cgroup_path.trim_start_matches('/');
    let mut cur = if trimmed.is_empty() {
        root.to_path_buf()
    } else {
        let mut p = root.to_path_buf();
        for comp in Path::new(trimmed).components() {
            if let std::path::Component::Normal(seg) = comp {
                p.push(seg);
            }
        }
        p
    };
    loop {
        let candidate = cur.join(file_name);
        if let Ok(content) = std::fs::read_to_string(&candidate)
            && let Some(count) = parse_oom_kill_count(&content)
        {
            if seen.insert(candidate.clone()) {
                out.push(CgroupCounter {
                    path: candidate,
                    initial: count,
                });
            }
            // Linux `__oom_kill_process` always increments the victim's deepest
            // memory-enabled cgroup before propagating upward. Stop here so
            // shared host ancestors cannot report unrelated sibling-cgroup OOMs.
            break;
        }
        if cur == root {
            break;
        }
        match cur.parent() {
            Some(parent) if parent.starts_with(root) => cur = parent.to_path_buf(),
            _ => break,
        }
    }
}

/// Returns `true` if any snapshotted cgroup `oom_kill` counter increased.
#[cfg(any(target_os = "linux", test))]
fn check_cgroup_counters_increased(counters: &[CgroupCounter]) -> bool {
    counters.iter().any(|c| {
        std::fs::read_to_string(&c.path)
            .ok()
            .and_then(|s| parse_oom_kill_count(&s))
            .is_some_and(|after| after > c.initial)
    })
}

/// Match a single `/dev/kmsg` record against an OOM kill for `pid` (or, when
/// cgroup counters were unavailable, one of `allow_cgroup_paths`) occurring at
/// or after `min_ts_us`.
#[cfg(any(target_os = "linux", test))]
fn parse_kmsg_line_oom(
    line: &str,
    pid: u32,
    min_ts_us: Option<u64>,
    allow_cgroup_paths: &[String],
) -> bool {
    let Some((header, msg)) = line.split_once(';') else {
        return false;
    };
    let mut fields = header.split(',');
    let (Some(_prio), Some(_seq), Some(ts_str)) = (fields.next(), fields.next(), fields.next())
    else {
        return false;
    };
    let Ok(ts_us) = ts_str.trim().parse::<u64>() else {
        return false;
    };
    if let Some(min_ts) = min_ts_us
        && ts_us < min_ts
    {
        return false;
    }
    let pid_str = pid.to_string();
    for prefix in [
        "Out of memory: Killed process ",
        "Memory cgroup out of memory: Killed process ",
    ] {
        if let Some(rest) = msg.split_once(prefix).map(|(_, r)| r)
            && starts_with_pid(rest, &pid_str)
        {
            return true;
        }
    }
    if msg.contains("oom-kill:") {
        if let Some(rest) = msg.split_once("pid=").map(|(_, r)| r)
            && starts_with_pid(rest, &pid_str)
        {
            return true;
        }
        if !allow_cgroup_paths.is_empty()
            && let Some(rest) = msg.split_once("task_memcg=").map(|(_, r)| r)
        {
            let memcg = rest
                .split([',', ' ', '\n', '\r'])
                .next()
                .unwrap_or_default();
            if !memcg.is_empty()
                && allow_cgroup_paths
                    .iter()
                    .any(|p| p != "/" && (memcg == p || memcg.starts_with(&format!("{p}/"))))
            {
                return true;
            }
        }
    }
    false
}

#[cfg(any(target_os = "linux", test))]
fn starts_with_pid(rest: &str, pid_str: &str) -> bool {
    let Some(after) = rest.strip_prefix(pid_str) else {
        return false;
    };
    after.as_bytes().first().is_none_or(|b| !b.is_ascii_digit())
}

#[cfg(target_os = "linux")]
fn monotonic_us() -> Option<u64> {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a valid out-pointer.
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &raw mut ts) } != 0 {
        return None;
    }
    if ts.tv_sec < 0 || ts.tv_nsec < 0 {
        return None;
    }
    Some(
        (ts.tv_sec as u64)
            .saturating_mul(1_000_000)
            .saturating_add((ts.tv_nsec as u64) / 1_000),
    )
}

/// Safety ceiling on `/dev/kmsg` records drained per OOM check.
/// Standard Linux `printk` ring buffers (`CONFIG_LOG_BUF_SHIFT=18..21`) hold
/// 5,000–25,000 records, so we must drain well past 4,096 to reach the tail.
#[cfg(any(target_os = "linux", test))]
const KMSG_MAX_RECORDS: usize = 131_072;
/// Maximum `EPIPE` ring-buffer wrap recoveries before giving up.
#[cfg(any(target_os = "linux", test))]
const KMSG_MAX_EPIPE_RETRIES: usize = 64;
/// Upper wall-clock bound for draining `/dev/kmsg` inside `spawn_blocking`.
#[cfg(any(target_os = "linux", test))]
const KMSG_DEADLINE: std::time::Duration = std::time::Duration::from_millis(250);

/// Drain records from a non-blocking `/dev/kmsg`-like reader until `EAGAIN`/EOF,
/// matching an OOM kill for `pid` or `allow_cgroup_paths` at or after `min_ts`.
#[cfg(any(target_os = "linux", test))]
fn scan_kmsg_records(
    mut read_record: impl FnMut(&mut [u8]) -> std::io::Result<usize>,
    pid: u32,
    min_ts: Option<u64>,
    allow_cgroup_paths: &[String],
) -> bool {
    let deadline = std::time::Instant::now() + KMSG_DEADLINE;
    let mut buf = [0u8; 2048];
    let mut epipe_retries = 0usize;
    for i in 0..KMSG_MAX_RECORDS {
        if (i & 255) == 0 && std::time::Instant::now() >= deadline {
            break;
        }
        match read_record(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let line = String::from_utf8_lossy(&buf[..n]);
                if parse_kmsg_line_oom(&line, pid, min_ts, allow_cgroup_paths) {
                    return true;
                }
            }
            Err(err) => match err.raw_os_error() {
                // Per Documentation/ABI/testing/dev-kmsg, EPIPE indicates the
                // ring buffer wrapped and resets the cursor to the oldest
                // surviving record; continue reading to reach the tail.
                Some(libc::EPIPE) => {
                    epipe_retries += 1;
                    if epipe_retries > KMSG_MAX_EPIPE_RETRIES {
                        break;
                    }
                }
                Some(libc::EINTR) => continue,
                // EAGAIN/EWOULDBLOCK means we reached the end of buffered records.
                _ => break,
            },
        }
    }
    false
}

/// Non-blocking, permission-safe best-effort scan of `/dev/kmsg`.
/// Gracefully returns `false` on `EACCES`/`EPERM`/`ENOENT` (e.g. `dmesg_restrict=1`).
#[cfg(target_os = "linux")]
fn check_kmsg_oom(pid: u32, spawn_mono_us: Option<u64>, allow_cgroup_paths: &[String]) -> bool {
    use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};

    // SAFETY: NUL-terminated path with read-only non-blocking flags.
    let fd = unsafe {
        libc::open(
            c"/dev/kmsg".as_ptr(),
            libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return false;
    }
    // SAFETY: `fd` was just opened by us.
    let file = unsafe { OwnedFd::from_raw_fd(fd) };
    // Allow 100ms tolerance for printk local_clock vs CLOCK_MONOTONIC skew.
    let min_ts = spawn_mono_us.map(|t| t.saturating_sub(100_000));
    scan_kmsg_records(
        |buf| {
            // SAFETY: `buf` is valid for `buf.len()` bytes.
            let n = unsafe { libc::read(file.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if n >= 0 {
                Ok(n as usize)
            } else {
                Err(std::io::Error::last_os_error())
            }
        },
        pid,
        min_ts,
        allow_cgroup_paths,
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn should_check_oom_only_for_sigkill_or_137() {
        assert!(should_check_oom(Some(137), Some(libc::SIGKILL)));
        assert!(should_check_oom(None, Some(libc::SIGKILL)));
        assert!(should_check_oom(Some(137), None));
        assert!(!should_check_oom(Some(0), None));
        assert!(!should_check_oom(Some(1), None));
        assert!(!should_check_oom(Some(143), Some(libc::SIGTERM)));
        assert!(!should_check_oom(None, None));
    }

    #[test]
    fn cgroup_v2_sibling_oom_does_not_false_positive_while_leaf_and_fallback_detect_oom() {
        let root = tempfile::tempdir().unwrap();
        let parent = root.path().join("user.slice");
        let leaf = parent.join("job.scope");
        std::fs::create_dir_all(&leaf).unwrap();
        std::fs::write(
            root.path().join("memory.events"),
            "low 0\nhigh 0\nmax 0\noom 0\noom_kill 0\noom_group_kill 0\n",
        )
        .unwrap();
        std::fs::write(
            parent.join("memory.events"),
            "low 0\nhigh 2\nmax 1\noom 1\noom_kill 3\noom_group_kill 0\n",
        )
        .unwrap();
        std::fs::write(
            leaf.join("memory.events"),
            "low 0\nhigh 0\nmax 0\noom 0\noom_kill 0\noom_group_kill 0\n",
        )
        .unwrap();

        let proc_cg = "0::/user.slice/job.scope\n";
        assert_eq!(extract_cgroup_paths(proc_cg), vec!["/user.slice/job.scope"]);
        let counters = collect_cgroup_counters(root.path(), proc_cg);
        // Only the deepest readable cgroup (leaf) is snapshotted, not shared ancestors.
        assert_eq!(counters.len(), 1);
        assert_eq!(counters[0].path, leaf.join("memory.events"));
        assert!(!check_cgroup_counters_increased(&counters));

        // (a) Unrelated sibling cgroup OOMs: parent increments (3 -> 4), leaf stays 0 -> false.
        std::fs::write(
            parent.join("memory.events"),
            "low 0\nhigh 2\nmax 2\noom 2\noom_kill 4\noom_group_kill 0\n",
        )
        .unwrap();
        assert!(!check_cgroup_counters_increased(&counters));

        // (c) Parent memory.max OOM-kills a process in our job's cgroup: Linux increments
        // both leaf (0 -> 1) and parent (4 -> 5) -> true for Case A (SIGKILL) and Case B (137).
        std::fs::write(
            leaf.join("memory.events"),
            "low 0\nhigh 0\nmax 0\noom 1\noom_kill 1\noom_group_kill 0\n",
        )
        .unwrap();
        assert!(should_check_oom(Some(137), Some(libc::SIGKILL)));
        assert!(should_check_oom(Some(137), None));
        assert!(check_cgroup_counters_increased(&counters));
        // Normal exit 0 skips OOM check even when counter increased.
        assert!(!should_check_oom(Some(0), None));

        // (b) Missing leaf memory.events (non-private container namespace / undelegated +memory)
        // falls back to the deepest readable ancestor and stops there.
        let container_root = tempfile::tempdir().unwrap();
        let undelegated_parent = container_root.path().join("docker");
        let undelegated_leaf = undelegated_parent.join("cid123");
        std::fs::create_dir_all(&undelegated_leaf).unwrap();
        std::fs::write(container_root.path().join("memory.events"), "oom_kill 0\n").unwrap();
        std::fs::write(undelegated_parent.join("memory.events"), "oom_kill 5\n").unwrap();
        let fallback_counters =
            collect_cgroup_counters(container_root.path(), "0::/docker/cid123\n");
        assert_eq!(fallback_counters.len(), 1);
        assert_eq!(
            fallback_counters[0].path,
            undelegated_parent.join("memory.events")
        );
        assert!(!check_cgroup_counters_increased(&fallback_counters));
        std::fs::write(undelegated_parent.join("memory.events"), "oom_kill 6\n").unwrap();
        assert!(check_cgroup_counters_increased(&fallback_counters));
    }

    #[test]
    fn cgroup_v1_oom_control_detection_ignores_oom_kill_disable() {
        let root = tempfile::tempdir().unwrap();
        let mem_dir = root.path().join("memory/docker/container1");
        std::fs::create_dir_all(&mem_dir).unwrap();
        std::fs::write(
            mem_dir.join("memory.oom_control"),
            "oom_kill_disable 0\nunder_oom 0\noom_kill 2\n",
        )
        .unwrap();

        let proc_cg = "8:memory:/docker/container1\n4:cpu,cpuacct:/docker/container1\n";
        let counters = collect_cgroup_counters(root.path(), proc_cg);
        assert_eq!(counters.len(), 1);
        assert_eq!(counters[0].initial, 2);
        assert!(!check_cgroup_counters_increased(&counters));

        // Changing oom_kill_disable must not trigger OOM.
        std::fs::write(
            mem_dir.join("memory.oom_control"),
            "oom_kill_disable 1\nunder_oom 1\noom_kill 2\n",
        )
        .unwrap();
        assert!(!check_cgroup_counters_increased(&counters));

        // Incrementing oom_kill triggers OOM.
        std::fs::write(
            mem_dir.join("memory.oom_control"),
            "oom_kill_disable 0\nunder_oom 0\noom_kill 3\n",
        )
        .unwrap();
        assert!(check_cgroup_counters_increased(&counters));
    }

    #[test]
    fn kmsg_parser_matches_pid_boundaries_and_timestamps() {
        let old = "3,100,500000,-;Out of memory: Killed process 42 (python) total-vm:100kB";
        assert!(!parse_kmsg_line_oom(old, 42, Some(600_000), &[]));
        assert!(parse_kmsg_line_oom(old, 42, Some(400_000), &[]));

        // PID prefix boundary: 42 must not match 420.
        let other = "3,101,700000,-;Memory cgroup out of memory: Killed process 420 (python)";
        assert!(!parse_kmsg_line_oom(other, 42, Some(600_000), &[]));
        assert!(parse_kmsg_line_oom(other, 420, Some(600_000), &[]));

        // oom-kill: line with pid= and task_memcg=
        let oom_kill = "6,102,800000,-;oom-kill:constraint=CONSTRAINT_MEMCG,nodemask=(null),task_memcg=/jobs/j1,task=python,pid=99,uid=1000";
        assert!(parse_kmsg_line_oom(oom_kill, 99, Some(600_000), &[]));
        assert!(!parse_kmsg_line_oom(oom_kill, 9, Some(600_000), &[]));
        // When cgroup fallback is allowed (no cgroupfs counters), child PID in same cgroup matches.
        assert!(parse_kmsg_line_oom(
            oom_kill,
            50,
            Some(600_000),
            &["/jobs/j1".to_owned()]
        ));
        assert!(!parse_kmsg_line_oom(
            oom_kill,
            50,
            Some(600_000),
            &["/jobs/j2".to_owned()]
        ));
    }

    #[test]
    fn kmsg_scan_reaches_tail_past_5000_boot_records_and_recovers_from_epipe() {
        // (a) 5,500 historical boot records followed by a trailing OOM record.
        let mut idx = 0usize;
        let found_tail = scan_kmsg_records(
            |buf| {
                let record = if idx < 5_500 {
                    let s = format!("6,{idx},{},-;boot msg {idx}\n", 1_000 + idx);
                    idx += 1;
                    s
                } else if idx == 5_500 {
                    idx += 1;
                    "3,5500,900000,-;Out of memory: Killed process 777 (python3)\n".to_owned()
                } else {
                    return Err(std::io::Error::from_raw_os_error(libc::EAGAIN));
                };
                let bytes = record.as_bytes();
                buf[..bytes.len()].copy_from_slice(bytes);
                Ok(bytes.len())
            },
            777,
            Some(800_000),
            &[],
        );
        assert!(
            found_tail,
            "must reach trailing OOM record past 5,000 boot records"
        );
        assert_eq!(idx, 5_501);

        // (b) Ring-buffer wrap returning EPIPE mid-drain still reaches trailing OOM record.
        let mut step = 0usize;
        let recovered = scan_kmsg_records(
            |buf| {
                step += 1;
                match step {
                    1..=50 => {
                        let s = format!("6,{step},100000,-;old record {step}\n");
                        let bytes = s.as_bytes();
                        buf[..bytes.len()].copy_from_slice(bytes);
                        Ok(bytes.len())
                    }
                    51 => Err(std::io::Error::from_raw_os_error(libc::EPIPE)),
                    52 => {
                        let bytes = b"3,500,950000,-;Memory cgroup out of memory: Killed process 888 (python)\n";
                        buf[..bytes.len()].copy_from_slice(bytes);
                        Ok(bytes.len())
                    }
                    _ => Err(std::io::Error::from_raw_os_error(libc::EAGAIN)),
                }
            },
            888,
            Some(900_000),
            &[],
        );
        assert!(recovered, "must recover across EPIPE ring-buffer wrap");

        // (c) No matching OOM record ends cleanly on EAGAIN.
        let mut none_idx = 0usize;
        let not_found = scan_kmsg_records(
            |buf| {
                if none_idx < 10 {
                    none_idx += 1;
                    let bytes = b"6,1,950000,-;unrelated kernel log\n";
                    buf[..bytes.len()].copy_from_slice(bytes);
                    Ok(bytes.len())
                } else {
                    Err(std::io::Error::from_raw_os_error(libc::EAGAIN))
                }
            },
            888,
            Some(900_000),
            &[],
        );
        assert!(!not_found);

        // (d) Repeated EPIPE terminates cleanly without hanging.
        let mut epipe_calls = 0usize;
        let bounded = scan_kmsg_records(
            |_| {
                epipe_calls += 1;
                Err(std::io::Error::from_raw_os_error(libc::EPIPE))
            },
            888,
            Some(900_000),
            &[],
        );
        assert!(!bounded);
        assert_eq!(epipe_calls, KMSG_MAX_EPIPE_RETRIES + 1);
    }
}
