//! Process stop-signal (`SIGINT`/`SIGTERM`) handling for store-owning commands.

use std::future::Future;
use std::io::Write as _;
use std::time::Duration;

use crate::app::BuiltSessionEngine;
use crate::store::SessionStore;
use anyhow::Context as _;
use hya_native_v3_wire::domain::{FinishCause, SessionId};
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio_util::sync::CancellationToken;

/// A stop signal that ended a one-shot run early.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum StopSignal {
    /// `SIGINT` (Ctrl-C): the user stopped the run.
    Interrupt,
    /// `SIGTERM`: the process is being stopped.
    Terminate,
}

impl StopSignal {
    pub(crate) fn cause(self) -> FinishCause {
        match self {
            Self::Interrupt => FinishCause::UserCancel,
            Self::Terminate => FinishCause::Shutdown,
        }
    }

    /// Conventional `128 + signal` exit status.
    pub(crate) fn exit_code(self) -> i32 {
        match self {
            Self::Interrupt => 130,
            Self::Terminate => 143,
        }
    }
}

/// Live `SIGINT` and `SIGTERM` streams kept installed across startup, run, and exit drain.
pub(crate) struct StopSignals {
    interrupt: Signal,
    terminate: Signal,
}

impl StopSignals {
    /// Install `SIGINT` and `SIGTERM` handlers before starting store-backed work.
    pub(crate) fn install() -> anyhow::Result<Self> {
        Ok(Self {
            interrupt: signal(SignalKind::interrupt()).context("install SIGINT handler")?,
            terminate: signal(SignalKind::terminate()).context("install SIGTERM handler")?,
        })
    }

    /// Wait for the next `SIGINT` or `SIGTERM`.
    pub(crate) async fn recv(&mut self) -> StopSignal {
        tokio::select! {
            _ = self.interrupt.recv() => StopSignal::Interrupt,
            _ = self.terminate.recv() => StopSignal::Terminate,
        }
    }

    /// Await `fut` while letting a subsequent `SIGINT` emit an immediate durability report
    /// and exit with status 130.
    pub(crate) async fn allow_immediate_interrupt<T>(
        &mut self,
        store: &SessionStore,
        fut: impl Future<Output = T>,
    ) -> T {
        tokio::select! {
            output = fut => output,
            _ = self.interrupt.recv() => {
                eprintln!("hya: interrupted again; exiting without finishing the drain");
                let _ = std::io::stdout().flush();
                crate::tool::deadline::shutdown_background_jobs().await;
                store.drain_and_report_exit(Duration::ZERO).await;
                std::process::exit(StopSignal::Interrupt.exit_code());
            }
        }
    }

    /// Await a shutdown/drain future while watching both `SIGINT` and `SIGTERM`.
    /// On the first signal in this window (or a repeat signal when `already_stopped`),
    /// reports the current queue durability state immediately and exits 130/143.
    pub(crate) async fn finish_with_store_report<T>(
        &mut self,
        store: &SessionStore,
        already_stopped: bool,
        fut: impl Future<Output = T>,
    ) -> T {
        tokio::select! {
            biased;
            sig = self.recv() => {
                if already_stopped && sig == StopSignal::Interrupt {
                    eprintln!("hya: interrupted again; exiting without finishing the drain");
                }
                let _ = std::io::stdout().flush();
                crate::tool::deadline::shutdown_background_jobs().await;
                store.drain_and_report_exit(Duration::ZERO).await;
                exit_stopped(sig);
            }
            output = fut => output,
        }
    }

    pub(crate) async fn drain_background_jobs_on_exit(
        &mut self,
        store: &SessionStore,
        already_stopped: bool,
    ) {
        self.finish_with_store_report(
            store,
            already_stopped,
            crate::tool::deadline::shutdown_background_jobs(),
        )
        .await;
    }

    /// Drain pending appends up to [`crate::store::EXIT_DRAIN_TIMEOUT`] and emit the exit report
    /// while watching `SIGINT` and `SIGTERM` for immediate report-and-exit.
    pub(crate) async fn drain_store_on_exit(
        &mut self,
        store: &SessionStore,
        already_stopped: bool,
    ) {
        self.finish_with_store_report(
            store,
            already_stopped,
            store.drain_and_report_exit(crate::store::EXIT_DRAIN_TIMEOUT),
        )
        .await;
    }
}

/// `SIGINT`, `SIGTERM`, and `SIGHUP` for long-lived processes, where a terminal hangup
/// should drain rather than kill. Install before any work starts so an early signal is caught.
pub(crate) struct HangupSignals {
    interrupt: Signal,
    terminate: Signal,
    hangup: Signal,
}

impl HangupSignals {
    pub(crate) fn install() -> std::io::Result<Self> {
        Ok(Self {
            interrupt: signal(SignalKind::interrupt())?,
            terminate: signal(SignalKind::terminate())?,
            hangup: signal(SignalKind::hangup())?,
        })
    }

    /// The next stop signal's number.
    pub(crate) async fn recv(&mut self) -> i32 {
        tokio::select! {
            _ = self.interrupt.recv() => libc::SIGINT,
            _ = self.terminate.recv() => libc::SIGTERM,
            _ = self.hangup.recv() => libc::SIGHUP,
        }
    }
}

/// Start a [`crate::startup::HeadlessSession`] while guarding the startup window with
/// `signals`; on signal, drains and reports the store before exiting with 130/143.
pub(crate) async fn start_headless_with_signals(
    signals: &mut StopSignals,
    store: SessionStore,
    flags: crate::startup::RunFlags,
    session: Option<SessionId>,
) -> anyhow::Result<crate::startup::HeadlessSession> {
    let stop = tokio::select! {
        res = crate::startup::HeadlessSession::start(store.clone(), flags, session) => {
            if res.is_err() {
                signals.finish_with_store_report(
                    &store, false, crate::tool::deadline::shutdown_background_jobs(),
                ).await;
            }
            return res;
        }
        stop = signals.recv() => stop,
    };
    eprintln!("hya: stopping — draining store before exit");
    signals.drain_store_on_exit(&store, true).await;
    crate::tool::deadline::shutdown_background_jobs().await;
    exit_stopped(stop);
}

/// Drive a full-mode one-shot `work` (`exec`, `-p`, `loop`, `workflow`) with signal draining.
pub(crate) async fn run_until_stopped<T>(
    built: &BuiltSessionEngine,
    signals: &mut StopSignals,
    cancel: &CancellationToken,
    work: impl Future<Output = T>,
) -> (T, Option<StopSignal>) {
    tokio::pin!(work);
    let stop = tokio::select! {
        output = &mut work => return (output, None),
        stop = signals.recv() => stop,
    };
    eprintln!("hya: stopping — draining in-flight turns (Ctrl-C again to exit now)");
    built.engine().begin_drain(stop.cause());
    cancel.cancel();
    let engine = built.engine();
    let store = engine.store();
    let (output, _) = signals
        .allow_immediate_interrupt(store, async {
            let (output, drained, ()) = tokio::join!(
                &mut work,
                built.drain(stop.cause()),
                crate::tool::deadline::shutdown_background_jobs(),
            );
            (output, drained)
        })
        .await;
    (output, Some(stop))
}

/// Flush stdout and exit with the stop signal's conventional status (`130` or `143`).
pub(crate) fn exit_stopped(stop: StopSignal) -> ! {
    let _ = std::io::stdout().flush();
    std::process::exit(stop.exit_code());
}

/// Exit with the stop signal's conventional status once teardown is done.
pub(crate) fn exit_if_stopped(stop: Option<StopSignal>) {
    if let Some(stop) = stop {
        exit_stopped(stop);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool_loader::{CallOptions, Payload};
    use hya_native_v3_wire::{
        dispatch, ffi,
        wire::host::{RegisterJobRequest, RegisterJobResponse},
    };
    use std::process::Stdio;

    #[tokio::test]
    async fn subprocess_jobs_drain_on_exit_sigint_and_sigterm() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let lib = dir.path().join("jobs.so");
        let compile = std::process::Command::new("cc")
            .args(["-std=c11", "-shared", "-fPIC", "-I"])
            .arg(root.join("../hya-native-v3-wire/include"))
            .arg(root.join("tests/fixtures/v3_jobs.c"))
            .arg("-o")
            .arg(&lib)
            .output()?;
        anyhow::ensure!(
            compile.status.success(),
            "{}",
            String::from_utf8_lossy(&compile.stderr)
        );

        for (mode, signal, code) in [
            ("exit", None, 0),
            ("int", Some(libc::SIGINT), 130),
            ("term", Some(libc::SIGTERM), 143),
        ] {
            let pid_file = dir.path().join(mode);
            let mut child = tokio::process::Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "stop_signals::tests::stop_signals_child",
                    "--nocapture",
                ])
                .env("HYA_TEST_V3_JOBS_LIBRARY", &lib)
                .env("HYA_TEST_V3_JOBS_PID_FILE", &pid_file)
                .stdin(Stdio::piped())
                .process_group(0)
                .kill_on_drop(true)
                .spawn()?;
            let host_pid = i32::try_from(child.id().context("test process PID")?)?;
            // The registered direct child inherits this group. Kill the entire
            // group on failure, even before the PID file has been published.
            struct KillGroup(Option<i32>);
            impl Drop for KillGroup {
                fn drop(&mut self) {
                    if let Some(group) = self.0 {
                        unsafe {
                            libc::kill(-group, libc::SIGKILL);
                        }
                    }
                }
            }
            let mut group = KillGroup(Some(host_pid));
            tokio::time::timeout(Duration::from_secs(10), async {
                let pid: i32 = loop {
                    if let Ok(contents) = std::fs::read_to_string(&pid_file) {
                        break contents.parse()?;
                    }
                    anyhow::ensure!(
                        child.try_wait()?.is_none(),
                        "test process exited before registration"
                    );
                    tokio::time::sleep(Duration::from_millis(5)).await;
                };
                anyhow::ensure!(
                    unsafe { libc::kill(pid, 0) } == 0,
                    "registered process must be alive"
                );
                // Child::wait closes its stdin pipe. Keep it open for signal exits.
                let stdin = child.stdin.take();
                if let Some(signal) = signal {
                    anyhow::ensure!(unsafe { libc::kill(host_pid, signal) } == 0, "send signal");
                } else {
                    drop(stdin);
                }
                anyhow::ensure!(
                    child.wait().await?.code() == Some(code),
                    "wrong {mode} exit code"
                );
                anyhow::ensure!(
                    unsafe { libc::kill(pid, 0) } == -1
                        && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH),
                    "{mode} left pid {pid}"
                );
                group.0 = None;
                Ok::<_, anyhow::Error>(())
            })
            .await??;
        }
        Ok(())
    }

    #[tokio::test]
    async fn stop_signals_child() -> anyhow::Result<()> {
        let Some(lib) = std::env::var_os("HYA_TEST_V3_JOBS_LIBRARY") else {
            return Ok(());
        };
        let store = SessionStore::connect_memory().await?;
        let mut signals = StopSignals::install()?;

        let bundle = crate::bundle::prepare::prepare_package(crate::bundle::BundleSource::new(
            "stop-signals-fixture",
            vec![
                crate::bundle::SourceFile::new(
                    "bundle.yaml",
                    "kind: Bundle\nschema_version: 2\nidentity: {id: acme/stop-test, version: 1.0.0, publisher: acme}\nruntime: {kind: native, abi_version: 3, library: jobs.so, required_interfaces: [{interface_id: 9, min_revision: 2}]}\n",
                ),
                crate::bundle::SourceFile::new("jobs.so", std::fs::read(lib)?),
            ],
        ))?;
        let loaded = crate::tool_loader::load_bundle_v3(&bundle.bundles()[0])?;
        let reply = loaded
            .client()
            .invoke(
                CallOptions {
                    interface_id: dispatch::INTERFACE_BACKGROUND_JOBS,
                    method_id: dispatch::BACKGROUND_JOBS_REGISTER,
                    encoding: ffi::ENCODING_PROTOJSON,
                    deadline_mono_ns: 0,
                    budget_ns: 0,
                    context_token: 0,
                },
                Payload {
                    message: serde_json::to_vec(&RegisterJobRequest {
                        program: "sleep".into(),
                        args: vec!["60".into()],
                    })?,
                    ..Payload::default()
                },
                None,
            )
            .map_err(|code| anyhow::anyhow!("invoke fixture: {code}"))?
            .wait()
            .await;
        anyhow::ensure!(reply.code == ffi::STATUS_OK, "register job: {reply:?}");
        let registration: RegisterJobResponse = serde_json::from_slice(&reply.payload.message)?;
        let pid_file = std::path::PathBuf::from(
            std::env::var_os("HYA_TEST_V3_JOBS_PID_FILE").context("PID file")?,
        );
        let ready = pid_file.with_extension("tmp");
        std::fs::write(&ready, registration.pid.to_string())?;
        std::fs::rename(ready, pid_file)?;

        // On signals StopSignals performs the drain and exits with 130/143.
        // EOF takes the same normal exit drain as cmd_exec.
        signals
            .finish_with_store_report(
                &store,
                false,
                tokio::task::spawn_blocking(|| {
                    std::io::Read::read(&mut std::io::stdin(), &mut [0u8])
                }),
            )
            .await??;
        signals.drain_background_jobs_on_exit(&store, false).await;
        assert_eq!(loaded.shutdown().await.finish_status, Some(ffi::STATUS_OK));
        Ok(())
    }
}
