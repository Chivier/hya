//! Terminal and stdout operations shared by CLI entry points.
use std::io::{BufRead as _, IsTerminal as _, Read as _, Write as _};

use anyhow::{Context as _, Result, ensure};
#[cfg(unix)]
pub(crate) use hidden_terminal::TerminalGuard;

pub(crate) fn ask(q: &str, hidden: bool) -> Result<Option<String>> {
    let (stdin, mut stderr) = (std::io::stdin(), std::io::stderr());
    let mut line = String::new();
    let n = if hidden && stdin.is_terminal() {
        read_secret_prompt(q, &mut line)?
    } else {
        write!(stderr, "{q}")?;
        stderr.flush()?;
        stdin.lock().read_line(&mut line)?
    };
    if n == 0 {
        eprintln!();
        return Ok(None);
    }
    Ok(Some(line.trim().to_owned()))
}

pub(crate) fn read_stdin_key(non_empty: bool) -> Result<String> {
    let mut b = String::new();
    std::io::stdin().read_to_string(&mut b)?;
    let t = b.trim().to_owned();
    ensure!(!non_empty || !t.is_empty(), "empty API key on stdin");
    Ok(t)
}

pub(crate) fn print_json(v: &impl serde::Serialize) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(v)?);
    Ok(())
}

pub(crate) fn write_stdout_ok(bytes: &[u8], ctx: &str) -> Result<()> {
    match std::io::stdout().lock().write_all(bytes) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        Err(e) => Err(e).context(ctx.to_owned()),
    }
}

#[cfg(unix)]
pub(crate) fn read_secret_prompt(prompt: &str, line: &mut String) -> Result<usize> {
    let mut stdin = std::io::stdin().lock();
    let echo = TerminalGuard::echo_off(false).context("disable terminal echo")?;
    {
        let mut stderr = std::io::stderr().lock();
        write!(stderr, "{prompt}")?;
        stderr.flush()?;
    }
    let read = stdin.read_line(line);
    drop(echo);
    eprintln!();
    Ok(read?)
}

#[cfg(not(unix))]
pub(crate) fn read_secret_prompt(_prompt: &str, _line: &mut String) -> Result<usize> {
    anyhow::bail!("hidden terminal input is unavailable")
}

#[cfg(unix)]
mod hidden_terminal {
    use std::io;
    use std::sync::atomic::{AtomicBool, Ordering};

    const SIGNALS: [libc::c_int; 4] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT];
    static LOCKED: AtomicBool = AtomicBool::new(false);
    static mut SAVED: Option<Saved> = None;

    struct Saved {
        termios: libc::termios,
        actions: [Option<libc::sigaction>; SIGNALS.len()],
    }

    impl Saved {
        fn restore(&self) {
            // SAFETY: The terminal settings and dispositions were saved by libc.
            unsafe {
                libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &self.termios);
                for (signal, action) in SIGNALS.into_iter().zip(&self.actions) {
                    if let Some(action) = action {
                        libc::sigaction(signal, action, std::ptr::null_mut());
                    }
                }
            }
        }
    }

    fn with_saved<T>(f: impl FnOnce(&mut Option<Saved>) -> T) -> T {
        // Block cancellation on this thread before taking the lock. A handler
        // on another thread can wait for the terminal transition to finish.
        // SAFETY: The masks are valid for pthread_sigmask, and SAVED is only
        // accessed while holding the lock. The handler uses no Rust locks.
        unsafe {
            let mut mask = std::mem::zeroed();
            let mut previous = std::mem::zeroed();
            libc::sigemptyset(&mut mask);
            for signal in SIGNALS {
                libc::sigaddset(&mut mask, signal);
            }
            libc::pthread_sigmask(libc::SIG_BLOCK, &mask, &mut previous);
            while LOCKED.swap(true, Ordering::Acquire) {
                std::hint::spin_loop();
            }
            let saved = &raw mut SAVED;
            let result = f(&mut *saved);
            LOCKED.store(false, Ordering::Release);
            libc::pthread_sigmask(libc::SIG_SETMASK, &previous, std::ptr::null_mut());
            result
        }
    }

    extern "C" fn cancel(signal: libc::c_int) {
        with_saved(|saved| {
            if let Some(saved) = saved {
                saved.restore();
            }
            // SAFETY: The handler received a valid signal. These calls are
            // async-signal-safe. The original disposition is now installed.
            unsafe {
                let mut mask = std::mem::zeroed();
                libc::sigemptyset(&mut mask);
                libc::sigaddset(&mut mask, signal);
                libc::pthread_sigmask(libc::SIG_UNBLOCK, &mask, std::ptr::null_mut());
                libc::raise(signal);
                libc::_exit(128 + signal);
            }
        });
    }

    pub(crate) struct TerminalGuard;

    impl TerminalGuard {
        pub(crate) fn echo_off(character_mode: bool) -> io::Result<Self> {
            Self::install(Some(character_mode))
        }

        pub(crate) fn restore_on_signal() -> io::Result<Self> {
            Self::install(None)
        }

        fn install(hidden: Option<bool>) -> io::Result<Self> {
            with_saved(|slot| {
                // SAFETY: All termios and sigaction pointers refer to local
                // storage, and cancel has the ABI of a one-argument handler.
                unsafe {
                    let mut termios = std::mem::zeroed();
                    if libc::tcgetattr(libc::STDIN_FILENO, &mut termios) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                    let mut saved = Saved {
                        termios,
                        actions: [None; SIGNALS.len()],
                    };
                    let mut action: libc::sigaction = std::mem::zeroed();
                    action.sa_sigaction = cancel as *const () as libc::sighandler_t;
                    libc::sigfillset(&mut action.sa_mask);
                    for (signal, previous) in SIGNALS.into_iter().zip(&mut saved.actions) {
                        let mut old: libc::sigaction = std::mem::zeroed();
                        let get = libc::sigaction(signal, std::ptr::null(), &mut old);
                        if get == 0 && old.sa_sigaction == libc::SIG_IGN {
                            continue;
                        }
                        if get != 0 || libc::sigaction(signal, &action, &mut old) != 0 {
                            let error = io::Error::last_os_error();
                            saved.restore();
                            return Err(error);
                        }
                        *previous = Some(old);
                    }
                    let Some(character_mode) = hidden else {
                        // The line editor manages its own terminal mode.
                        *slot = Some(saved);
                        return Ok(Self);
                    };
                    termios.c_lflag &= !libc::ECHO;
                    if character_mode {
                        termios.c_lflag &= !(libc::ICANON | libc::ECHONL);
                        termios.c_cc[libc::VMIN] = 1;
                        termios.c_cc[libc::VTIME] = 0;
                    }
                    if libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &termios) != 0 {
                        let error = io::Error::last_os_error();
                        saved.restore();
                        return Err(error);
                    }
                    *slot = Some(saved);
                    Ok(Self)
                }
            })
        }
    }

    impl Drop for TerminalGuard {
        fn drop(&mut self) {
            with_saved(|saved| {
                if let Some(saved) = saved.take() {
                    saved.restore();
                }
            });
        }
    }
}
