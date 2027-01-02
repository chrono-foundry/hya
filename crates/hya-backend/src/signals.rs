//! Signal handling and shutdown order for CLI processes.
use std::future::Future;
use std::io::Write as _;
use std::time::Duration;

use anyhow::Result;
use hya_domain::domain::FinishCause;
#[cfg(unix)]
use tokio::signal::unix::{Signal, SignalKind, signal};
#[cfg(not(unix))]
use tokio::signal::windows::CtrlC;

use crate::plugin::child_io::exit_with_child_cleanup;
use crate::store::SessionStore;

#[cfg(unix)]
const SIGQUIT_EXIT_CODE: i32 = 128 + libc::SIGQUIT;
#[cfg(unix)]
const SIGINT: i32 = libc::SIGINT;
#[cfg(not(unix))]
const SIGINT: i32 = 2;
#[cfg(unix)]
const SIGTERM: i32 = libc::SIGTERM;
#[cfg(unix)]
const SIGHUP: i32 = libc::SIGHUP;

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
    #[cfg(unix)]
    int: Signal,
    #[cfg(not(unix))]
    int: CtrlC,
    #[cfg(unix)]
    term: Signal,
    #[cfg(unix)]
    quit: Signal,
    #[cfg(unix)]
    hup: Option<Signal>,
}

impl Signals {
    #[cfg(unix)]
    pub(crate) fn install() -> Result<Self> {
        Ok(Self {
            int: signal(SignalKind::interrupt())?,
            term: signal(SignalKind::terminate())?,
            quit: signal(SignalKind::quit())?,
            hup: signal(SignalKind::hangup()).ok(),
        })
    }
    #[cfg(not(unix))]
    pub(crate) fn install() -> Result<Self> {
        // Windows has no SIGQUIT/SIGHUP/SIGTERM delivery to a process; Ctrl-C
        // (and Ctrl-Break) is the only console signal, so the other signal
        // slots stay pending forever.
        Ok(Self {
            int: tokio::signal::windows::ctrl_c()?,
        })
    }
    pub(crate) async fn recv(&mut self) -> StopSignal {
        if self.recv_sig().await == SIGINT {
            StopSignal::Interrupt
        } else {
            StopSignal::Terminate
        }
    }
    #[cfg(unix)]
    pub(crate) async fn recv_sig(&mut self) -> i32 {
        tokio::select! {
            _ = self.quit.recv() => exit_with_child_cleanup(SIGQUIT_EXIT_CODE),
            _ = self.int.recv() => SIGINT,
            _ = self.term.recv() => SIGTERM,
            _ = async { if let Some(h) = &mut self.hup { h.recv().await; } else { std::future::pending::<()>().await; } } => SIGHUP,
        }
    }
    #[cfg(not(unix))]
    pub(crate) async fn recv_sig(&mut self) -> i32 {
        self.int.recv().await;
        SIGINT
    }
    // During an active turn, allow work to finish even on another TERM or HUP.
    // Keep the unbiased race between completion, SIGQUIT and a second Ctrl-C.
    #[cfg(unix)]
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
    #[cfg(not(unix))]
    pub(crate) async fn guard_turns<T, F: Future<Output = T>>(
        &mut self,
        st: &SessionStore,
        work: impl FnOnce() -> F,
    ) -> T {
        tokio::select! {
            out = work() => out,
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
