//! Process-group ownership and final cleanup, shared by the CLI and plugin
//! transports. Keeping the registry here makes cleanup independent of RPC.

use std::collections::BTreeSet;
use std::future::{Future, poll_fn};
use std::process::ExitStatus;
use std::sync::Mutex as StdMutex;
#[cfg(target_os = "macos")]
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::process::{Child, ChildStdin, ChildStdout, Command};

use crate::plugin::sync::lock;

static CHILD_GROUPS: StdMutex<BTreeSet<libc::pid_t>> = StdMutex::new(BTreeSet::new());

pub struct GroupChild(Child, #[cfg(target_os = "macos")] AtomicBool);

impl GroupChild {
    pub fn spawn(cmd: &mut Command) -> std::io::Result<Self> {
        let mut groups = lock(&CHILD_GROUPS);
        // SAFETY: the hook uses only async-signal-safe operations before exec.
        unsafe {
            cmd.pre_exec(|| {
                // Start a new process group and detach from the controlling terminal.
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = cmd.kill_on_drop(true).spawn()?;
        let Some(pid) = child.id() else {
            unreachable!("a newly spawned child has a PID");
        };
        groups.insert(pid as libc::pid_t);
        Ok(Self(
            child,
            #[cfg(target_os = "macos")]
            AtomicBool::new(false),
        ))
    }

    pub(super) fn id(&self) -> Option<u32> {
        self.0.id()
    }

    pub fn take_stdio(&mut self) -> (Option<ChildStdout>, Option<ChildStdin>) {
        (self.0.stdout.take(), self.0.stdin.take())
    }

    pub fn kill_group(&self) -> std::io::Result<()> {
        let Some(pid) = self.id() else {
            return Ok(());
        };
        let result = kill_group(pid as libc::pid_t);
        // On Darwin a second killpg can report EPERM for a dying group
        // between stop_now and terminate. Never mask a first signal failure.
        #[cfg(target_os = "macos")]
        match &result {
            Ok(()) => self.1.store(true, Ordering::Relaxed),
            Err(e) if e.raw_os_error() == Some(libc::EPERM) && self.1.load(Ordering::Relaxed) => {
                return Ok(());
            }
            Err(_) => {}
        }
        result
    }

    pub async fn wait(&mut self) -> std::io::Result<ExitStatus> {
        let Some(pid) = self.id() else {
            return self.0.wait().await;
        };
        let mut wait = std::pin::pin!(self.0.wait());
        poll_fn(|cx| {
            // Serialize reaping and removal so a forced exit cannot signal a reused PGID.
            let mut groups = lock(&CHILD_GROUPS);
            let result = wait.as_mut().poll(cx);
            if let std::task::Poll::Ready(Ok(_)) = result {
                groups.remove(&(pid as libc::pid_t));
            }
            result
        })
        .await
    }
}

impl Drop for GroupChild {
    fn drop(&mut self) {
        if let Some(pid) = self.id() {
            let mut groups = lock(&CHILD_GROUPS);
            let _ = self.kill_group();
            groups.remove(&(pid as libc::pid_t));
        }
    }
}

pub fn exit_with_child_cleanup(code: i32) -> ! {
    // Hold the lock through exit to prevent another child from spawning after cleanup.
    let groups = lock(&CHILD_GROUPS);
    for &pgid in groups.iter() {
        let _ = kill_group(pgid);
    }
    std::process::exit(code);
}

fn kill_group(pgid: libc::pid_t) -> std::io::Result<()> {
    // SAFETY: killpg only sends a signal; it has no memory-safety preconditions.
    if unsafe { libc::killpg(pgid, libc::SIGKILL) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}
