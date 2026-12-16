//! Signal handling and shutdown order for CLI processes.
use std::future::Future;
use std::io::Write as _;
use std::time::Duration;

use anyhow::Result;
use hya_native_v3_wire::domain::FinishCause;
use tokio::signal::unix::{Signal, SignalKind, signal};

use crate::plugin::child_io::exit_with_child_cleanup;
use crate::store::SessionStore;

const SIGQUIT_EXIT_CODE: i32 = 128 + libc::SIGQUIT;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum StopSignal {
    Interrupt,
    Terminate,
}
impl StopSignal {
    pub(crate) fn cause(self) -> FinishCause {
        if self == Self::Interrupt {
            FinishCause::UserCancel
        } else {
            FinishCause::Shutdown
        }
    }
    async fn abort_drain(self, st: &SessionStore, already: bool) -> ! {
        if already && self == Self::Interrupt {
            eprintln!("hya: interrupted again; exiting without finishing the drain");
        }
        let _ = std::io::stdout().flush();
        crate::tool::deadline::shutdown_background_jobs().await;
        st.drain_and_report_exit(Duration::ZERO).await;
        exit_stopped(self);
    }
    fn code(self) -> i32 {
        if self == Self::Interrupt { 130 } else { 143 }
    }
}
pub(crate) fn exit_stopped(s: StopSignal) -> ! {
    let _ = std::io::stdout().flush();
    exit_with_child_cleanup(s.code());
}
pub(crate) fn exit_if_stopped(s: Option<StopSignal>) {
    if let Some(s) = s {
        exit_stopped(s);
    }
}

pub(crate) struct Signals {
    int: Signal,
    term: Signal,
    quit: Signal,
    hup: Option<Signal>,
}

impl Signals {
    pub(crate) fn install() -> Result<Self> {
        Ok(Self {
            int: signal(SignalKind::interrupt())?,
            term: signal(SignalKind::terminate())?,
            quit: signal(SignalKind::quit())?,
            hup: signal(SignalKind::hangup()).ok(),
        })
    }
    pub(crate) async fn recv(&mut self) -> StopSignal {
        if self.recv_sig().await == libc::SIGINT {
            StopSignal::Interrupt
        } else {
            StopSignal::Terminate
        }
    }
    pub(crate) async fn recv_sig(&mut self) -> i32 {
        tokio::select! {
            _ = self.quit.recv() => exit_with_child_cleanup(SIGQUIT_EXIT_CODE),
            _ = self.int.recv() => libc::SIGINT,
            _ = self.term.recv() => libc::SIGTERM,
            _ = async { if let Some(h) = &mut self.hup { h.recv().await; } else { std::future::pending::<()>().await; } } => libc::SIGHUP,
        }
    }
    // During an active turn, allow work to finish even on another TERM or HUP.
    // Keep the unbiased race between completion, SIGQUIT and a second Ctrl-C.
    pub(crate) async fn guard_turns<T, F: Future<Output = T>>(
        &mut self,
        st: &SessionStore,
        work: impl FnOnce() -> F,
    ) -> T {
        tokio::select! {
            out = work() => out,
            _ = self.quit.recv() => exit_with_child_cleanup(SIGQUIT_EXIT_CODE),
            _ = self.int.recv() => StopSignal::Interrupt.abort_drain(st, true).await,
        }
    }
    pub(crate) async fn guard_drain<T, F: Future<Output = T>>(
        &mut self,
        st: &SessionStore,
        already: bool,
        fut: impl FnOnce() -> F,
    ) -> T {
        tokio::select! {
            biased;
            sig = self.recv() => sig.abort_drain(st, already).await,
            out = fut() => out,
        }
    }
    pub(crate) async fn drain_store_on_exit(&mut self, st: &SessionStore, already: bool) {
        self.guard_drain(st, already, || {
            st.drain_and_report_exit(crate::store::EXIT_DRAIN_TIMEOUT)
        })
        .await;
    }
}
