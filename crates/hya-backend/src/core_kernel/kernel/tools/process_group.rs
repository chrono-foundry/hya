//! Unix process group supervision for Bash calls.

use crate::tool::ToolError;
use crate::tool::deadline::{self, RunDeadline};
use hya_native_v3_wire::domain::JobEndReason;
use std::io;
use std::os::unix::process::ExitStatusExt as _;
use std::process::ExitStatus;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::process::{Child, Command};
use tokio::sync::oneshot;
use tokio_util::{sync::CancellationToken, task::TaskTracker};

const POLL: Duration = Duration::from_millis(15);
tokio::task_local! {
    static SHELL_JOB_CONTEXT: (Option<Arc<dyn Send + Sync>>, TaskTracker);
    static CAPTURE_JOBS: TaskTracker;
}
pub async fn with_shell_job_context<T>(
    jobs: TaskTracker,
    res: Option<Arc<dyn Send + Sync>>,
    f: impl Future<Output = T>,
) -> T {
    SHELL_JOB_CONTEXT.scope((res, jobs), f).await
}
pub async fn track_capture_job<T>(jobs: TaskTracker, f: impl Future<Output = T>) -> T {
    CAPTURE_JOBS.scope(jobs, f).await
}
pub enum GroupOutcome {
    Finished(ExitStatus),
    Stopped,
}
pub struct BudgetGroup(Child, u32, bool);
impl Drop for BudgetGroup {
    fn drop(&mut self) {
        if self.2 {
            let _ = signal_group(self.1, libc::SIGKILL);
        }
    }
}

impl BudgetGroup {
    fn detach(&mut self) {
        self.2 = false;
    }
    pub async fn run(
        mut cmd: Command,
        dl: Option<&RunDeadline>,
        cancel: &CancellationToken,
        timer: impl Future<Output = ()> + Send + 'static,
        capture_limit: impl Future<Output = io::Result<()>> + Send + 'static,
    ) -> Result<GroupOutcome, ToolError> {
        let (shutdown, reg) = deadline::register_job(dl)?;
        if cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let child = cmd.process_group(0).spawn()?;
        let pgid = child
            .id()
            .ok_or_else(|| io::Error::other("spawned Bash has no PID"))?;
        let mut g = Self(child, pgid, true);
        let gcancel = cancel.child_token();
        let guard = gcancel.clone().drop_guard();
        let (reply, result) = oneshot::channel();
        let host = SHELL_JOB_CONTEXT
            .try_with(|(r, j)| (r.clone(), j.token()))
            .ok();
        let cap = CAPTURE_JOBS.try_with(TaskTracker::token).ok();
        tokio::spawn(async move {
            let tokens = (cap, reg, host);
            tokio::pin!(capture_limit);
            let fg: Result<Option<ExitStatus>, ToolError> = tokio::select! {
                biased;
                () = gcancel.cancelled() => { let _ = g.stop(true).await; Err(ToolError::Cancelled) }
                () = shutdown.cancelled() => match peek_exit(pgid) {
                    Ok(Some(s)) => Ok(Some(s)),
                    Ok(None) => { let _ = g.stop(true).await; Err(ToolError::Cancelled) }
                    Err(e) => Err(e.into()),
                },
                r = &mut capture_limit => r.map(|()| None).map_err(Into::into),
                s = wait_leader(pgid) => s.map(Some).map_err(Into::into),
                () = timer => peek_exit(pgid).map_err(Into::into),
            };
            match fg {
                Ok(Some(s)) => {
                    if reply.send(Ok(GroupOutcome::Finished(s))).is_ok() && !gcancel.is_cancelled()
                    {
                        let _ = g.0.wait().await;
                        g.detach();
                        // The tool is done, but descendants can still append to its capture.
                        drop(tokens);
                        let monitor = tokio::select! {
                            biased;
                            r = capture_limit => r.and_then(|()| signal_group(pgid, libc::SIGKILL).map(|_| ())),
                            r = wait_detached_group(pgid) => r,
                        };
                        if let Err(e) = monitor {
                            tracing::warn!(pgid, error = %e, "failed to supervise detached Bash capture");
                        }
                    } else {
                        let _ = g.stop(true).await;
                    }
                }
                Ok(None) => {
                    let r = g
                        .stop(false)
                        .await
                        .map(|()| GroupOutcome::Stopped)
                        .map_err(Into::into);
                    let _ = reply.send(r);
                }
                Err(e) => {
                    let _ = reply.send(Err(e));
                }
            }
        });
        let outcome = result.await.map_err(io::Error::other)?;
        if cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        guard.disarm();
        outcome
    }

    /// Start `cmd` as a supervised background job. `cmd` must lead a new
    /// process group (`process_group(0)` or a new session).
    ///
    /// The job holds no step reservation or capture token: the call returns
    /// at once. Supervision ends when the group exits, `stop` is cancelled,
    /// run shutdown cancels background jobs, the run's time budget ends, or
    /// `lifetime` passes; all but the first stop the process group. `done` resolves with the
    /// shell's exit code (`128 + signal` for a signal) and the end reason.
    pub fn spawn_background(
        mut cmd: Command,
        dl: Option<&RunDeadline>,
        stop: CancellationToken,
        lifetime: Option<Duration>,
    ) -> Result<(u32, oneshot::Receiver<crate::tool::jobs::JobEnd>), ToolError> {
        let (shutdown, reg) = deadline::register_job(dl)?;
        let child = cmd.spawn()?;
        let pgid = child
            .id()
            .ok_or_else(|| io::Error::other("spawned Bash has no PID"))?;
        let mut g = Self(child, pgid, true);
        let now = tokio::time::Instant::now();
        let end = dl.map(|d| now + d.remaining());
        let life = lifetime.map(|l| now + l);
        let (tx, rx) = oneshot::channel();
        tokio::spawn(async move {
            let _reg = reg;
            let out = tokio::select! {
                biased;
                () = stop.cancelled() => Err(JobEndReason::Stopped),
                () = shutdown.cancelled() => Err(JobEndReason::Shutdown),
                () = async { match end { Some(e) => tokio::time::sleep_until(e).await, None => std::future::pending().await } } => Err(JobEndReason::Budget),
                () = async { match life { Some(e) => tokio::time::sleep_until(e).await, None => std::future::pending().await } } => Err(JobEndReason::TimedOut),
                s = async {
                    let s = g.0.wait().await?;
                    while signal_group(pgid, 0)? && tokio::task::spawn_blocking(move || group_live(pgid)).await.map_err(io::Error::other)? {
                        tokio::time::sleep(POLL).await;
                    }
                    Ok::<_, io::Error>(s)
                } => Ok(s),
            };
            let res = match out {
                Ok(Ok(s)) => {
                    g.detach();
                    (
                        s.code().or_else(|| s.signal().map(|n| 128 + n)),
                        JobEndReason::Exited,
                    )
                }
                Ok(Err(_)) => {
                    g.detach();
                    (None, JobEndReason::Lost)
                }
                Err(reason) => {
                    let _ = g.stop(true).await;
                    (Some(128 + libc::SIGKILL), reason)
                }
            };
            let _ = tx.send(res);
        });
        Ok((pgid, rx))
    }

    async fn stop(&mut self, graceful: bool) -> io::Result<()> {
        let pgid = self.1;
        if graceful && signal_group(pgid, libc::SIGTERM)? {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        signal_group(pgid, libc::SIGKILL)?;
        tokio::task::spawn_blocking(move || {
            let until = Instant::now() + Duration::from_secs(2);
            while group_live(pgid) {
                if Instant::now() >= until {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "Bash process group still present after SIGKILL",
                    ));
                }
                // Catch children forked concurrently with the first signal.
                signal_group(pgid, libc::SIGKILL)?;
                std::thread::sleep(POLL);
            }
            Ok::<_, io::Error>(())
        })
        .await
        .map_err(io::Error::other)??;
        self.0.wait().await?;
        self.detach();
        Ok(())
    }
}

async fn wait_detached_group(pgid: u32) -> io::Result<()> {
    while signal_group(pgid, 0)? {
        #[cfg(target_os = "linux")]
        if !tokio::task::spawn_blocking(move || group_live(pgid))
            .await
            .map_err(io::Error::other)?
        {
            break;
        }
        // Capture size is polled separately so group enumeration can run less often.
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    Ok(())
}

async fn wait_leader(pgid: u32) -> io::Result<ExitStatus> {
    #[cfg(target_os = "linux")]
    let afd = {
        use std::os::fd::{FromRawFd as _, OwnedFd};
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pgid as libc::pid_t, 0u32) }
            as libc::c_int;
        (fd >= 0)
            .then(|| {
                tokio::io::unix::AsyncFd::with_interest(
                    unsafe { OwnedFd::from_raw_fd(fd) },
                    tokio::io::Interest::READABLE,
                )
                .ok()
            })
            .flatten()
    };
    loop {
        if let Some(s) = peek_exit(pgid)? {
            return Ok(s);
        }
        #[cfg(target_os = "linux")]
        if let Some(ref fd) = afd {
            let mut g = fd.readable().await?;
            if let Some(s) = peek_exit(pgid)? {
                return Ok(s);
            }
            g.clear_ready();
            continue;
        }
        tokio::time::sleep(POLL).await;
    }
}

fn signal_group(pgid: u32, sig: libc::c_int) -> io::Result<bool> {
    let pgid = libc::pid_t::try_from(pgid)
        .ok()
        .filter(|&id| id > 0)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid Bash process group"))?;
    if unsafe { libc::killpg(pgid, sig) } == 0 {
        return Ok(true);
    }
    let e = io::Error::last_os_error();
    match e.raw_os_error() {
        Some(libc::EPERM) if sig == 0 => Ok(true),
        Some(libc::ESRCH) => Ok(false),
        _ => Err(e),
    }
}

fn peek_exit(pgid: u32) -> io::Result<Option<ExitStatus>> {
    let mut info = unsafe { std::mem::zeroed::<libc::siginfo_t>() };
    let flags = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
    while unsafe { libc::waitid(libc::P_PID, pgid as libc::id_t, &mut info, flags) } < 0 {
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
    if info.si_signo != libc::SIGCHLD {
        return Ok(None);
    }
    let st = unsafe { info.si_status() };
    Ok(Some(ExitStatus::from_raw(match info.si_code {
        libc::CLD_EXITED => (st & 0xff) << 8,
        libc::CLD_KILLED => st & 0x7f,
        libc::CLD_DUMPED => (st & 0x7f) | 0x80,
        _ => st,
    })))
}

#[cfg(target_os = "linux")]
fn proc_live(p: &std::path::Path) -> Option<(bool, u32)> {
    let b = std::fs::read(p.join("stat")).ok()?;
    let mut f = std::str::from_utf8(&b[b.iter().rposition(|&c| c == b')')? + 1..])
        .ok()?
        .split_ascii_whitespace();
    Some((
        !matches!(f.next(), Some("Z" | "X" | "x")),
        f.nth(1)?.parse().ok()?,
    ))
}

fn group_live(pgid: u32) -> bool {
    #[cfg(not(target_os = "linux"))]
    {
        peek_exit(pgid).ok().flatten().is_none()
    }
    #[cfg(target_os = "linux")]
    std::fs::read_dir("/proc")
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .any(|e| {
            let p = e.path();
            proc_live(&p).is_some_and(|(live, g)| {
                g == pgid
                    && (live
                        || std::fs::read_dir(p.join("task"))
                            .ok()
                            .into_iter()
                            .flatten()
                            .flatten()
                            .any(|t| proc_live(&t.path()).is_some_and(|(l, _)| l)))
            })
        })
}

#[cfg(test)]
#[cfg(target_os = "linux")]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn budget_group_handles_exit_and_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut cmd = Command::new("sh");
        cmd.current_dir(root).args(["-c", "echo hi > out"]);
        let jobs = TaskTracker::new();
        let res = Arc::new(());
        let weak = Arc::downgrade(&res);
        let out = with_shell_job_context(
            jobs.clone(),
            Some(res),
            BudgetGroup::run(
                cmd,
                None,
                &CancellationToken::new(),
                tokio::time::sleep(Duration::from_secs(5)),
                std::future::pending(),
            ),
        )
        .await
        .unwrap();
        assert!(matches!(out, GroupOutcome::Finished(s) if s.success()));
        jobs.close();
        jobs.wait().await;
        assert!(weak.upgrade().is_none());

        let mut cmd = Command::new("sh");
        cmd.current_dir(root)
            .args(["-c", "sleep 60 & echo $$ > pgid; wait"]);
        let cancel = CancellationToken::new();
        let timeout = Duration::from_secs(30);
        let group = BudgetGroup::run(
            cmd,
            None,
            &cancel,
            tokio::time::sleep(timeout),
            std::future::pending(),
        );
        let started = async {
            let pid_file = root.join("pgid");
            let pgid = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if let Ok(pid) = std::fs::read_to_string(&pid_file)
                        && let Ok(pgid) = pid.trim().parse()
                    {
                        break pgid;
                    }
                    tokio::time::sleep(POLL).await;
                }
            })
            .await
            .unwrap();
            tokio::time::pause();
            tokio::time::advance(timeout).await;
            tokio::time::resume();
            pgid
        };
        let (outcome, pgid) = tokio::join!(group, started);
        assert!(matches!(outcome.unwrap(), GroupOutcome::Stopped));
        assert!(!group_live(pgid));
        assert!(peek_exit(pgid).is_err(), "leader was not reaped");
    }
}
