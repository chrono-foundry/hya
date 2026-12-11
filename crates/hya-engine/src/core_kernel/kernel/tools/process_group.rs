//! Unix process group supervision for Bash calls.

use super::tool_owner;
use crate::tool::ToolError;
use crate::tool::deadline::{self, RunDeadline};
use hya_native_v3_wire::domain::JobEndReason;
use std::io::{Read as _, Write as _};
use std::os::fd::AsRawFd as _;
use std::os::unix::process::ExitStatusExt as _;
use std::process::{ExitStatus, Stdio};
use std::time::{Duration, Instant};
use std::{fs::File, io};
use tokio::io::{Interest, unix::AsyncFd};
use tokio::process::{Child, Command};
use tokio::sync::oneshot;
use tokio_util::{sync::CancellationToken, task::TaskTracker};

const POLL: Duration = Duration::from_millis(15);
tokio::task_local! {
    static SHELL_JOB_CONTEXT: TaskTracker;
}
pub async fn with_shell_job_context<T>(jobs: TaskTracker, f: impl Future<Output = T>) -> T {
    SHELL_JOB_CONTEXT.scope(jobs, f).await
}
pub enum GroupOutcome {
    Finished(ExitStatus),
    CaptureLimit,
    Stopped,
}
pub struct CaptureSummary {
    pub len: u64,
    pub capped: bool,
    pub leftover: bool,
}

struct Capture {
    pipe: AsyncFd<File>,
    file: Option<File>,
    total: u64,
    limit: u64,
}

impl Capture {
    fn new(file: File, limit: u64) -> io::Result<(Self, std::io::PipeWriter)> {
        let (read, write) = io::pipe()?;
        // The child needs blocking stdout/stderr. Only change the read end's flags.
        let fd = read.as_raw_fd();
        if unsafe { libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK) } == -1 {
            return Err(io::Error::last_os_error());
        }
        let pipe = AsyncFd::with_interest(
            File::from(std::os::fd::OwnedFd::from(read)),
            Interest::READABLE,
        )?;
        Ok((
            Self {
                pipe,
                file: Some(file),
                total: 0,
                limit,
            },
            write,
        ))
    }

    fn summary(&self) -> CaptureSummary {
        CaptureSummary {
            len: self.total.min(self.limit),
            capped: self.total > self.limit,
            leftover: false,
        }
    }

    fn record(&mut self, bytes: &[u8]) -> io::Result<()> {
        let keep = (self.limit - self.total).min(bytes.len() as u64) as usize;
        if let Some(file) = &mut self.file {
            file.write_all(&bytes[..keep])?;
        }
        self.total += bytes.len() as u64;
        Ok(())
    }

    /// Only cancellation-safe reads yield. Recording a chunk is atomic with respect to select.
    async fn drain(&mut self, buf: &mut [u8]) -> io::Result<()> {
        while self.total <= self.limit {
            let n = self
                .pipe
                .async_io(Interest::READABLE, |mut pipe| pipe.read(buf))
                .await?;
            if n == 0 {
                break;
            }
            self.record(&buf[..n])?;
        }
        Ok(())
    }

    fn finish(&mut self, buf: &mut [u8]) -> io::Result<()> {
        while self.total <= self.limit {
            // Read directly: Tokio may not have observed readiness before the leader exited.
            match self.pipe.get_ref().read(buf) {
                Ok(0) => break,
                Ok(n) => self.record(&buf[..n])?,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(e),
            }
        }
        self.file.take();
        Ok(())
    }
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
        (file, limit): (File, u64),
    ) -> Result<(GroupOutcome, CaptureSummary), ToolError> {
        let (shutdown, reg) = deadline::register_job(dl)?;
        if cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let (mut capture, write) = Capture::new(file, limit)?;
        cmd.stdout(Stdio::from(write.try_clone()?))
            .stderr(Stdio::from(write));
        #[cfg(target_os = "linux")]
        let marker = {
            // Descendants can reparent when the shell exits. Keep proof of the invocation.
            let marker = capture_marker();
            cmd.env(tool_owner::CAPTURE_SCOPE_ENV, &marker);
            marker
        };
        #[cfg(target_os = "linux")]
        let pipe_link = std::fs::read_link(format!("/proc/self/fd/{}", capture.pipe.as_raw_fd()))?;
        tool_owner::mark(&mut cmd);
        let child = cmd.process_group(0).spawn()?;
        drop(cmd);
        let pgid = child
            .id()
            .ok_or_else(|| io::Error::other("spawned Bash has no PID"))?;
        let g = Self(child, pgid, true);
        #[cfg(target_os = "linux")]
        let scope = WriterScope::new(pgid, marker, pipe_link)?;
        let gcancel = cancel.child_token();
        let guard = gcancel.clone().drop_guard();
        let (reply, result) = oneshot::channel();
        let host = SHELL_JOB_CONTEXT.try_with(TaskTracker::token).ok();
        tokio::spawn(async move {
            let tokens = (reg, host);
            let mut buf = vec![0; 64 * 1024];
            let fg = tokio::select! {
                biased;
                () = gcancel.cancelled() => Err(ToolError::Cancelled),
                () = shutdown.cancelled() => match peek_exit(pgid) {
                    Ok(Some(s)) => Ok(GroupOutcome::Finished(s)),
                    Ok(None) => Err(ToolError::Cancelled),
                    Err(e) => Err(e.into()),
                },
                s = wait_leader(pgid) => s.map(GroupOutcome::Finished).map_err(Into::into),
                () = timer => peek_exit(pgid)
                    .map(|s| s.map_or(GroupOutcome::Stopped, GroupOutcome::Finished))
                    .map_err(Into::into),
                r = async {
                    capture.drain(&mut buf).await?;
                    if capture.total <= capture.limit {
                        std::future::pending::<()>().await;
                    }
                    Ok::<_, io::Error>(())
                } => r.map(|()| GroupOutcome::CaptureLimit).map_err(Into::into),
            };
            if let Ok(GroupOutcome::Finished(status)) = fg
                && !gcancel.is_cancelled()
            {
                let fg = capture
                    .finish(&mut buf)
                    .map(|()| (GroupOutcome::Finished(status), capture.summary()))
                    .map_err(Into::into);
                #[cfg(target_os = "linux")]
                let fg = match fg {
                    Ok((outcome, mut summary)) => {
                        let scope = scope.clone();
                        tokio::task::spawn_blocking(move || scope.has_live_descendants())
                            .await
                            .map(|leftover| {
                                summary.leftover = leftover;
                                (outcome, summary)
                            })
                            .map_err(|e| io::Error::other(e).into())
                    }
                    Err(e) => Err(e),
                };
                // Keep the exited leader unreaped until the scan finishes so its group ID stays reserved.
                g.reap().await;
                let finished = fg.is_ok();
                let _ = reply.send(fg);
                drop(tokens);
                if !finished {
                    return;
                }
                match capture.drain(&mut buf).await {
                    #[cfg(target_os = "linux")]
                    Ok(()) if capture.summary().capped => scope.stop(false).await,
                    Ok(()) => {}
                    Err(e) => {
                        tracing::warn!(pgid, error = %e, "failed to drain detached Bash output")
                    }
                }
            } else {
                let stop = signal_group(pgid, libc::SIGKILL);
                let fg = fg.and_then(|outcome| {
                    if matches!(outcome, GroupOutcome::Stopped) {
                        capture.finish(&mut buf)?;
                    }
                    Ok(outcome)
                });
                #[cfg(target_os = "linux")]
                scope.stop(true).await;
                let summary = capture.summary();
                drop(capture);
                let stop = match stop {
                    Ok(_) => wait_for_group_stop(pgid).await,
                    Err(e) => Err(e),
                };
                // A killed child may remain stuck in uninterruptible sleep.
                drop(tokens);
                let _ = reply.send(fg.and_then(|outcome| {
                    stop?;
                    Ok((outcome, summary))
                }));
                g.reap().await;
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
    /// `lifetime` passes. Service jobs are exempt from run shutdown and the
    /// budget and can outlive the supervisor. `done` resolves with the shell's
    /// exit code (`128 + signal` for a signal) and the end reason.
    pub fn spawn_background(
        mut cmd: Command,
        dl: Option<&RunDeadline>,
        stop: CancellationToken,
        lifetime: Option<Duration>,
        service: bool,
    ) -> Result<(u32, oneshot::Receiver<crate::tool::jobs::JobEnd>), ToolError> {
        let now = tokio::time::Instant::now();
        let (shutdown, reg, end) = if service {
            cmd.env_remove(tool_owner::OWNER_ENV)
                .env_remove(tool_owner::CAPTURE_SCOPE_ENV);
            (CancellationToken::new(), None, None)
        } else {
            let (shutdown, reg) = deadline::register_job(dl)?;
            tool_owner::mark(&mut cmd);
            (shutdown, Some(reg), dl.map(|d| now + d.remaining()))
        };
        let child = cmd.spawn()?;
        let pgid = child
            .id()
            .ok_or_else(|| io::Error::other("spawned Bash has no PID"))?;
        let mut g = Self(child, pgid, !service);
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
                    let _ = g.stop().await;
                    (Some(128 + libc::SIGKILL), reason)
                }
            };
            let _ = tx.send(res);
        });
        Ok((pgid, rx))
    }

    async fn reap(mut self) {
        self.detach();
        let _ = self.0.wait().await;
    }

    async fn stop(self) -> io::Result<()> {
        let pgid = self.1;
        if signal_group(pgid, libc::SIGTERM)? {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        signal_group(pgid, libc::SIGKILL)?;
        let stopped = wait_for_group_stop(pgid).await;
        self.reap().await;
        stopped
    }
}

async fn wait_for_group_stop(pgid: u32) -> io::Result<()> {
    tokio::task::spawn_blocking(move || {
        let until = Instant::now() + Duration::from_secs(2);
        while group_live(pgid) {
            if Instant::now() >= until {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "Bash processes still present after SIGKILL",
                ));
            }
            // Catch children forked concurrently with the first signal.
            signal_group(pgid, libc::SIGKILL)?;
            std::thread::sleep(POLL);
        }
        Ok(())
    })
    .await
    .map_err(io::Error::other)?
}

#[cfg(target_os = "linux")]
fn capture_marker() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    format!(
        "{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

#[cfg(target_os = "linux")]
#[derive(Clone)]
struct WriterScope {
    leader: u32,
    start: u64,
    marker: String,
    /// The capture pipe's `/proc/<pid>/fd` link target, `pipe:[<inode>]`.
    pipe: std::path::PathBuf,
}

#[cfg(target_os = "linux")]
impl WriterScope {
    fn new(leader: u32, marker: String, pipe: std::path::PathBuf) -> io::Result<Self> {
        let start = ProcStat::read(&proc_path(leader))
            .ok_or_else(|| io::Error::other("cannot read Bash leader's start time"))?
            .start;
        Ok(Self {
            leader,
            start,
            marker: format!("{}={marker}", tool_owner::CAPTURE_SCOPE_ENV),
            pipe,
        })
    }

    fn has_live_descendants(&self) -> bool {
        use std::os::unix::fs::MetadataExt as _;
        use tool_owner::linux::{EnvReader, Identity, Owner, PF_EXITING};

        let Some(me) = Identity::current() else {
            return false;
        };
        let Ok(entries) = std::fs::read_dir("/proc") else {
            return false;
        };
        let mut env = EnvReader::default();
        entries.flatten().any(|entry| {
            let path = entry.path();
            entry
                .file_name()
                .to_str()
                .and_then(|n| n.parse::<u32>().ok())
                .is_some_and(|pid| pid != me.owner.pid)
                && entry.metadata().is_ok_and(|m| m.uid() == me.uid)
                && ProcStat::read(&path).is_some_and(|s| {
                    s.live
                        && s.start >= self.start
                        && s.flags & PF_EXITING == 0
                        // Group membership survives exec even when /proc/<pid>/environ races it.
                        && (s.group == self.leader
                            || env.read(&path).is_some_and(|vars| {
                                Owner::in_environ(&vars) == Some(me.owner)
                                    && vars.split(|&b| b == 0).any(|v| v == self.marker.as_bytes())
                            }))
                })
        })
    }

    async fn stop(self, leader_unreaped: bool) {
        let pgid = self.leader;
        let result = tokio::task::spawn_blocking(move || self.scan(leader_unreaped)).await;
        if let Err(e) = result.map_err(io::Error::other).and_then(|r| r) {
            tracing::warn!(pgid, error = %e, "failed to scan Bash pipe holders");
        }
    }

    fn scan(&self, leader_unreaped: bool) -> io::Result<()> {
        use std::fs;
        for entry in fs::read_dir("/proc")?.flatten() {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|n| n.parse::<u32>().ok())
            else {
                continue;
            };
            if pid == std::process::id() {
                continue;
            }
            let path = entry.path();
            let Some(stat) = ProcStat::read(&path) else {
                continue;
            };
            if stat.start < self.start || !stat.live {
                continue;
            }
            // Unreadable or exited writers lose access when the reader closes.
            let Ok(fds) = fs::read_dir(path.join("fd")) else {
                continue;
            };
            let Some(fd) = fds
                .flatten()
                .map(|fd| fd.path())
                .find(|p| self.holds_pipe(p))
            else {
                continue;
            };
            if let Err(e) = kill_capture_holder(pid, || {
                let Some(now) = ProcStat::read(&path) else {
                    return false;
                };
                now.start == stat.start
                    && self.holds_pipe(&fd)
                    && ((leader_unreaped && self.has_ancestry(pid, now.parent))
                        || fs::read(path.join("environ")).is_ok_and(|env| {
                            env.split(|&b| b == 0)
                                .any(|var| var == self.marker.as_bytes())
                        }))
            }) {
                tracing::warn!(pid, error = %e, "failed to signal Bash pipe holder");
            }
        }
        Ok(())
    }

    // Unlike stat(2), readlink(2) on a /proc fd link never enters the file's
    // filesystem, so files on a stalled FUSE or NFS mount cannot block the scan.
    fn holds_pipe(&self, fd: &std::path::Path) -> bool {
        std::fs::read_link(fd).is_ok_and(|target| target == self.pipe)
    }

    // Only walk to the numeric leader PID while its child handle pins that identity.
    fn has_ancestry(&self, pid: u32, mut parent: u32) -> bool {
        if pid == self.leader {
            return true;
        }
        while parent > 1 {
            let Some(stat) = ProcStat::read(&proc_path(parent)) else {
                break;
            };
            if stat.start < self.start {
                break;
            }
            if parent == self.leader {
                return true;
            }
            parent = stat.parent;
        }
        false
    }
}

#[cfg(target_os = "linux")]
fn proc_path(pid: u32) -> std::path::PathBuf {
    format!("/proc/{pid}").into()
}

#[cfg(target_os = "linux")]
fn kill_capture_holder(pid: u32, still_holds_capture: impl FnOnce() -> bool) -> io::Result<()> {
    let pidfd = match open_pidfd(pid) {
        Ok(fd) => fd,
        Err(e) if e.raw_os_error() == Some(libc::ESRCH) => return Ok(()),
        Err(e) => return Err(e),
    };
    // Pin the PID before rechecking the fd so a recycled PID cannot receive the signal.
    if still_holds_capture()
        && unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                pidfd.as_raw_fd(),
                libc::SIGKILL,
                std::ptr::null::<libc::siginfo_t>(),
                0u32,
            )
        } < 0
    {
        let e = io::Error::last_os_error();
        if e.raw_os_error() != Some(libc::ESRCH) {
            return Err(e);
        }
    }
    Ok(())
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

async fn wait_leader(pgid: u32) -> io::Result<ExitStatus> {
    #[cfg(target_os = "linux")]
    let afd = open_pidfd(pgid).ok().and_then(|fd| {
        tokio::io::unix::AsyncFd::with_interest(fd, tokio::io::Interest::READABLE).ok()
    });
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
pub(super) struct ProcStat {
    pub(super) live: bool,
    parent: u32,
    group: u32,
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
            ProcStat::read(&p).is_some_and(|stat| {
                stat.group == pgid
                    && (stat.live
                        || std::fs::read_dir(p.join("task"))
                            .ok()
                            .into_iter()
                            .flatten()
                            .flatten()
                            .any(|t| ProcStat::read(&t.path()).is_some_and(|stat| stat.live)))
            })
        })
}

#[cfg(test)]
#[cfg(target_os = "linux")]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn writer_scope_matches_only_its_pipe() {
        use std::os::unix::fs::MetadataExt as _;
        let fd_path = |fd: i32| std::path::PathBuf::from(format!("/proc/self/fd/{fd}"));
        let (read, write) = io::pipe().unwrap();
        let (other, _other_write) = io::pipe().unwrap();
        let file = tempfile::tempfile().unwrap();
        let scope = WriterScope {
            leader: 0,
            start: 0,
            marker: String::new(),
            pipe: std::fs::read_link(fd_path(read.as_raw_fd())).unwrap(),
        };
        let ino = std::fs::metadata(fd_path(read.as_raw_fd())).unwrap().ino();
        assert_eq!(
            scope.pipe,
            std::path::PathBuf::from(format!("pipe:[{ino}]"))
        );
        assert!(scope.holds_pipe(&fd_path(write.as_raw_fd())));
        assert!(!scope.holds_pipe(&fd_path(other.as_raw_fd())));
        assert!(!scope.holds_pipe(&fd_path(file.as_raw_fd())));
    }

    #[tokio::test]
    async fn foreground_scan_finds_a_group_member_without_an_environment_marker() {
        let child = Command::new("sh")
            .args(["-c", "sleep 30 &"])
            .env_clear()
            .process_group(0)
            .spawn()
            .unwrap();
        let pgid = child.id().unwrap();
        let group = BudgetGroup(child, pgid, true);
        let scope = WriterScope::new(pgid, "missing".into(), Default::default()).unwrap();

        assert!(wait_leader(pgid).await.unwrap().success());
        let found = scope.has_live_descendants();
        group.stop().await.unwrap();
        assert!(found, "the foreground group still has a live child");
    }

    #[tokio::test]
    async fn budget_group_handles_exit_and_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut cmd = Command::new("sh");
        cmd.current_dir(root).args(["-c", "echo hi > out"]);
        let jobs = TaskTracker::new();
        let out = with_shell_job_context(
            jobs.clone(),
            BudgetGroup::run(
                cmd,
                None,
                &CancellationToken::new(),
                tokio::time::sleep(Duration::from_secs(5)),
                (tempfile::tempfile().unwrap(), 1024),
            ),
        )
        .await
        .unwrap();
        assert!(matches!(out.0, GroupOutcome::Finished(s) if s.success()));
        jobs.close();
        jobs.wait().await;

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
            (tempfile::tempfile().unwrap(), 1024),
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
        assert!(matches!(outcome.unwrap().0, GroupOutcome::Stopped));
        assert!(!group_live(pgid));
        assert!(peek_exit(pgid).is_err(), "leader was not reaped");
    }
}
