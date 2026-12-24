//! Process identity and ownership checks shared by job supervision and platform adapters.
use std::io;
#[cfg(target_os = "linux")]
use std::path::Path;
use std::sync::OnceLock;
/// Hidden subcommand: `<owner>` runs the watchdog, [`ORPHANS_ARG`] the startup sweep.
pub const WATCHDOG_ARG: &str = "__reap-tools";
/// Argument of [`WATCHDOG_ARG`] that runs the startup sweep.
pub const ORPHANS_ARG: &str = "orphans";

/// Environment variable that names the hya process owning a tool process.
pub const OWNER_ENV: &str = "HYA_TOOL_OWNER";
/// Environment variable that identifies a Bash invocation's capture scope.
pub const CAPTURE_SCOPE_ENV: &str = "HYA_CAPTURE_SCOPE";

/// Maximum residual processes reported when a background job finishes.
pub(super) const MAX_RESIDUAL_PROCESSES: usize = 64;
/// Maximum characters kept in a residual process command description.
const MAX_RESIDUAL_COMMAND_CHARS: usize = 200;

/// Sanitize a process command line into a bounded single-line display string.
pub(super) fn sanitize_residual_command(raw: &str) -> String {
    let mut cleaned = String::with_capacity(raw.len().min(MAX_RESIDUAL_COMMAND_CHARS + 4));
    let mut prev_space = true;
    let mut chars = 0usize;
    let mut truncated = false;
    for ch in raw.chars() {
        let ch = if ch.is_control() || ch.is_whitespace() {
            ' '
        } else {
            ch
        };
        if ch == ' ' {
            if prev_space {
                continue;
            }
            prev_space = true;
        } else {
            prev_space = false;
        }
        if chars >= MAX_RESIDUAL_COMMAND_CHARS {
            truncated = true;
            break;
        }
        cleaned.push(ch);
        chars += 1;
    }
    let trimmed = cleaned.trim_end();
    if truncated {
        format!("{trimmed}…")
    } else if trimmed.is_empty() {
        "<unknown>".to_owned()
    } else {
        trimmed.to_owned()
    }
}

pub(super) fn capture_marker() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn mark_environment(
    cmd: &mut tokio::process::Command,
    owner: Owner,
    scope: Option<u64>,
) {
    cmd.env(OWNER_ENV, owner.encode());
    if let Some(id) = scope {
        cmd.env(CAPTURE_SCOPE_ENV, format!("{}-{id}", owner.pid));
    }
}

/// Passes over the process table that still found a process to kill, at most.
/// Repeating catches children forked while a pass ran.
pub(crate) const MAX_PASSES: usize = 50;
/// A hya process: its PID namespace, PID, and start time (clock ticks
/// after boot on Linux, epoch microseconds on macOS).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Owner {
    pub(crate) ns: u64,
    pub(crate) pid: u32,
    pub(crate) start: u64,
}

impl Owner {
    pub(crate) fn parse(s: &str) -> Option<Self> {
        let mut f = s.split(':');
        let o = Self {
            ns: f.next()?.parse().ok()?,
            pid: f.next()?.parse().ok()?,
            start: f.next()?.parse().ok()?,
        };
        (f.next().is_none() && o.pid > 0).then_some(o)
    }

    pub(crate) fn encode(self) -> String {
        format!("{}:{}:{}", self.ns, self.pid, self.start)
    }

    /// The marker in a `/proc/<pid>/environ` block, if any.
    pub(crate) fn in_environ(env: &[u8]) -> Option<Self> {
        let key = OWNER_ENV.as_bytes();
        env.split(|&b| b == 0)
            .find_map(|var| var.strip_prefix(key)?.strip_prefix(b"="))
            .and_then(|v| std::str::from_utf8(v).ok())
            .and_then(Self::parse)
    }

    /// Whether the owner still runs: same PID, same start time, not a zombie.
    #[cfg(target_os = "linux")]
    pub(crate) fn alive(&self, proc: &Path) -> bool {
        ProcStat::read(&proc.join(self.pid.to_string()))
            .is_some_and(|s| s.live && s.start == self.start)
    }
}

/// The process doing a sweep.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Identity {
    pub(crate) owner: Owner,
    pub(crate) uid: u32,
    /// The marker this process inherited, when it runs inside a tool
    /// process itself. Its own non-tool children carry it too.
    pub(crate) inherited: Option<Owner>,
}

impl Identity {
    pub(crate) fn current() -> Option<Self> {
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        return None;
        static ME: OnceLock<Option<Identity>> = OnceLock::new();
        #[cfg(target_os = "macos")]
        {
            *ME.get_or_init(identity)
        }
        #[cfg(target_os = "linux")]
        *ME.get_or_init(|| {
            let proc = Path::new("/proc");
            let ns = std::fs::read_link(proc.join("self/ns/pid")).ok()?;
            let ns = ns
                .to_str()?
                .strip_prefix("pid:[")?
                .strip_suffix(']')?
                .parse()
                .ok()?;
            let start = ProcStat::read(&proc.join("self"))?.start;
            let inherited = std::fs::read(proc.join("self/environ"))
                .ok()
                .and_then(|e| Owner::in_environ(&e));
            Some(Self {
                owner: Owner {
                    ns,
                    pid: std::process::id(),
                    start,
                },
                uid: unsafe { libc::geteuid() },
                inherited,
            })
        })
    }
}

/// What the sweep does with one process.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    Skip(&'static str),
    Kill(Owner),
}

/// Decide about process `pid` owned by `uid` with marker `owner`.
/// `select` limits which owners this sweep handles; `alive` tells
/// whether an owner still runs.
pub(crate) fn verdict(
    me: &Identity,
    pid: u32,
    uid: u32,
    owner: Option<Owner>,
    select: impl Fn(&Owner) -> bool,
    alive: impl Fn(&Owner) -> bool,
) -> Verdict {
    if pid == me.owner.pid {
        return Verdict::Skip("self");
    }
    if uid != me.uid {
        return Verdict::Skip("other user");
    }
    let Some(owner) = owner else {
        return Verdict::Skip("no marker");
    };
    if owner.ns != me.owner.ns {
        return Verdict::Skip("other PID namespace");
    }
    if Some(owner) == me.inherited {
        return Verdict::Skip("owner of this process");
    }
    if !select(&owner) {
        return Verdict::Skip("not selected");
    }
    if alive(&owner) {
        return Verdict::Skip("owner running");
    }
    Verdict::Kill(owner)
}

#[cfg(target_os = "macos")]
pub(super) fn process(pid: u32) -> io::Result<libc::proc_bsdinfo> {
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
    let size = size_of::<libc::proc_bsdinfo>() as i32;
    // SAFETY: the buffer matches PROC_PIDTBSDINFO. Only use complete results.
    unsafe {
        if libc::proc_pidinfo(
            pid as i32,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        ) != size
        {
            return Err(io::Error::last_os_error());
        }
        Ok(info.assume_init())
    }
}

#[cfg(target_os = "macos")]
pub(super) fn start(info: &libc::proc_bsdinfo) -> u64 {
    info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec
}

#[cfg(target_os = "macos")]
pub(super) fn identity() -> Option<Identity> {
    let pid = std::process::id();
    let info = process(pid).ok()?;
    Some(Identity {
        owner: Owner {
            ns: 0,
            pid,
            start: start(&info),
        },
        uid: info.pbi_uid,
        inherited: std::env::var(OWNER_ENV).ok().and_then(|s| Owner::parse(&s)),
    })
}

#[cfg(target_os = "linux")]
pub(super) fn open_pidfd(pid: u32) -> io::Result<std::os::fd::OwnedFd> {
    use std::os::fd::{FromRawFd as _, OwnedFd};

    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0u32) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd as libc::c_int) })
}

#[cfg(target_os = "linux")]
pub(super) struct ProcStat {
    pub(super) live: bool,
    pub(super) parent: u32,
    pub(super) group: u32,
    /// `PF_*` flags (field 9).
    pub(super) flags: u32,
    pub(super) start: u64,
}

#[cfg(target_os = "linux")]
impl ProcStat {
    pub(super) fn read(p: &std::path::Path) -> Option<Self> {
        let b = std::fs::read(p.join("stat")).ok()?;
        let mut f = std::str::from_utf8(&b[b.iter().rposition(|&c| c == b')')? + 1..])
            .ok()?
            .split_ascii_whitespace();
        Some(Self {
            live: !matches!(f.next()?, "Z" | "X" | "x"),
            parent: f.next()?.parse().ok()?,
            group: f.next()?.parse().ok()?,
            flags: f.nth(3)?.parse().ok()?,
            start: f.nth(12)?.parse().ok()?,
        })
    }
}
