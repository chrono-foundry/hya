//! Unix process group supervision for Bash calls.

use std::io;
use std::os::unix::process::ExitStatusExt as _;
use std::path::PathBuf;
use std::process::ExitStatus;
use std::time::Duration;

use tokio::process::{Child, Command};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use hya_tool::ToolError;
use hya_tool::deadline::{self, RunDeadline};

struct ShellJobContext {
    reservation: Option<std::sync::Arc<dyn Send + Sync>>,
    jobs: TaskTracker,
}

tokio::task_local! {
    static SHELL_JOB_CONTEXT: ShellJobContext;
    static CAPTURE_JOBS: TaskTracker;
}

/// Let the Bash supervisor retain a workspace reservation and let the host
/// wait for an acknowledged process-group stop even if its caller is dropped.
pub async fn with_shell_job_context<T>(
    jobs: TaskTracker,
    reservation: Option<std::sync::Arc<dyn Send + Sync>>,
    execution: impl Future<Output = T>,
) -> T {
    SHELL_JOB_CONTEXT
        .scope(ShellJobContext { reservation, jobs }, execution)
        .await
}

/// Track this command separately so abandoned capture waits for its writes to stop.
pub async fn track_capture_job<T>(jobs: TaskTracker, execution: impl Future<Output = T>) -> T {
    CAPTURE_JOBS.scope(jobs, execution).await
}

const POLL_INTERVAL: Duration = Duration::from_millis(15);

/// Result of the foreground wait for a file-backed shell.
pub enum GroupOutcome {
    /// The shell completed within the foreground wait.
    Finished(ExitStatus),
    /// The run budget stopped the command.
    Stopped,
    /// The supervisor still owns this process group and its exit file.
    Yielded(u32),
}

#[cfg(target_os = "linux")]
struct ProcessGroup {
    pgid: u32,
    quiet_scan: Option<(Vec<(u32, u64)>, std::time::Instant)>,
}

#[cfg(target_os = "linux")]
impl ProcessGroup {
    fn members_quiet(&mut self) -> io::Result<bool> {
        // A fork can move the last live member past a directory iterator.
        // Keep the leader waitable until two polls agree on the identities left behind.
        let Some(zombies) = group_zombies(std::path::Path::new("/proc"), self.pgid)? else {
            self.quiet_scan = None;
            return Ok(false);
        };
        if let Some((previous, since)) = &self.quiet_scan
            && previous == &zombies
        {
            return Ok(since.elapsed() >= POLL_INTERVAL);
        }
        self.quiet_scan = Some((zombies, std::time::Instant::now()));
        Ok(false)
    }
}

/// A shell in its own process group. Normal completion follows the shell
/// leader, while a yielded group stays supervised through exit.
pub struct BudgetGroup {
    child: Child,
    pgid: u32,
    kill_on_drop: bool,
}

impl BudgetGroup {
    fn spawn(mut command: Command) -> io::Result<Self> {
        let child = command.process_group(0).spawn()?;
        let pgid = child
            .id()
            .ok_or_else(|| io::Error::other("spawned Bash has no PID"))?;
        Ok(Self {
            child,
            pgid,
            kill_on_drop: true,
        })
    }

    /// Run the shell and supervise it through any yield and exit-file rename.
    pub async fn run(
        command: Command,
        deadline: Option<&RunDeadline>,
        cancel: &CancellationToken,
        timer: tokio::time::Sleep,
        stop_on_timeout: bool,
        exit: PathBuf,
    ) -> Result<GroupOutcome, ToolError> {
        let (shutdown, registration) = deadline::register_job(deadline)?;
        if cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let mut group = Self::spawn(command)?;
        let end = deadline.map(|d| tokio::time::Instant::now() + d.remaining());
        let group_cancel = cancel.child_token();
        let abandoned = group_cancel.clone().drop_guard();
        let (reply, result) = oneshot::channel();
        let (ack_tx, ack_rx) = oneshot::channel::<()>();
        let host_job = SHELL_JOB_CONTEXT
            .try_with(|host| (host.reservation.clone(), host.jobs.token()))
            .ok();
        let capture_job = CAPTURE_JOBS.try_with(TaskTracker::token).ok();
        tokio::spawn(async move {
            let _capture_job = capture_job;
            let (mut reservation, _tracked_job) = match host_job {
                Some((reservation, tracked)) => (reservation, Some(tracked)),
                None => (None, None),
            };
            let _registration = registration;
            let foreground = async {
                let status = tokio::select! {
                    biased;
                    () = group_cancel.cancelled() => {
                        group.stop().await?;
                        return Err(ToolError::Cancelled);
                    }
                    () = shutdown.cancelled() => {
                        let status = peek_leader_exit(group.pgid)?;
                        if status.is_none() {
                            group.stop().await?;
                            return Err(ToolError::Cancelled);
                        }
                        status
                    }
                    status = group.wait_for_leader_exit() => Some(status?),
                    () = timer => peek_leader_exit(group.pgid)?,
                };
                if let Some(status) = status {
                    Ok(GroupOutcome::Finished(status))
                } else if stop_on_timeout {
                    group.stop().await?;
                    Ok(GroupOutcome::Stopped)
                } else {
                    Ok(GroupOutcome::Yielded(group.pgid))
                }
            }
            .await;
            let is_finished = matches!(foreground, Ok(GroupOutcome::Finished(_)));
            let background = match &foreground {
                Ok(GroupOutcome::Yielded(_)) => {
                    // The tool's own guard still covers file capture and the
                    // receipt. The detached group must allow follow-up calls.
                    drop(reservation.take());
                    Some(exit)
                }
                _ => None,
            };
            let _ = reply.send(foreground);
            if is_finished {
                // Keep the leader unreaped (pinning its PGID) and hold capture
                // and reservation guards until the caller accepts `Finished`.
                // Only after acknowledgment do we reap the leader and detach;
                // if abandoned or cancelled before ack, stop surviving
                // descendants while the PGID is still pinned.
                let accepted = tokio::select! {
                    biased;
                    () = group_cancel.cancelled() => false,
                    ack = ack_rx => ack.is_ok() && !group_cancel.is_cancelled(),
                };
                if accepted {
                    if let Err(error) = group.wait_for_shell().await {
                        eprintln!("reap Bash leader {}: {error}", group.pgid);
                    }
                    group.detach();
                } else if let Err(error) = group.stop().await {
                    eprintln!("stop abandoned Bash group {}: {error}", group.pgid);
                }
            } else if let Some(exit) = background
                && let Err(error) = group.supervise(exit, group_cancel, shutdown, end).await
            {
                eprintln!("supervise Bash group {}: {error}", group.pgid);
            }
            drop(reservation);
        });
        let outcome = result.await.map_err(io::Error::other)?;
        if cancel.is_cancelled() {
            drop(ack_tx);
            return Err(ToolError::Cancelled);
        }
        let _ = ack_tx.send(());
        abandoned.disarm();
        outcome
    }

    async fn wait_for_shell(&mut self) -> io::Result<ExitStatus> {
        self.child.wait().await
    }

    /// Wait for the shell leader to exit without reaping it, so its PID/PGID
    /// remains pinned until the caller decides to detach or stop the group.
    async fn wait_for_leader_exit(&self) -> io::Result<ExitStatus> {
        wait_leader_unreaped(self.pgid).await
    }

    /// Release ownership so dropping the supervisor leaves surviving `&`
    /// descendants alive.
    fn detach(&mut self) {
        self.kill_on_drop = false;
    }

    /// Signal the PGID even after the leader has exited. Descendants can
    /// remain in the group until they finish or are stopped.
    async fn stop(&mut self) -> io::Result<()> {
        let pgid = self.pgid;
        if signal_group(pgid, libc::SIGTERM)? {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let leader_waitable = self.child.id().is_some();
            tokio::task::spawn_blocking(move || terminate_group(pgid, leader_waitable))
                .await
                .map_err(io::Error::other)??;
        }
        self.child.wait().await?;
        self.kill_on_drop = false;
        Ok(())
    }

    async fn supervise(
        &mut self,
        path: PathBuf,
        cancel: CancellationToken,
        shutdown: CancellationToken,
        end: Option<tokio::time::Instant>,
    ) -> io::Result<()> {
        let timeout = async {
            match end {
                Some(end) => tokio::time::sleep_until(end).await,
                None => std::future::pending().await,
            }
        };
        let exited = async {
            let status = self.wait_for_shell().await?;
            wait_for_group_exit(self.pgid).await?;
            Ok::<_, io::Error>(status)
        };
        let status = tokio::select! {
            biased;
            () = cancel.cancelled() => None,
            () = shutdown.cancelled() => None,
            () = timeout => None,
            status = exited => Some(status?),
        };
        let code = if let Some(status) = status {
            self.kill_on_drop = false;
            status.code().or_else(|| status.signal().map(|s| 128 + s))
        } else {
            self.stop().await?;
            Some(128 + libc::SIGKILL)
        };
        let tmp = path.with_extension("tmp");
        tokio::fs::write(&tmp, format!("{}\n", serde_json::json!(code))).await?;
        tokio::fs::rename(tmp, path).await?;
        Ok(())
    }
}

async fn wait_for_group_exit(pgid: u32) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    let mut group = ProcessGroup {
        pgid,
        quiet_scan: None,
    };
    while signal_group(pgid, 0)? {
        #[cfg(target_os = "linux")]
        {
            let (next, quiet) = tokio::task::spawn_blocking(move || {
                let quiet = group.members_quiet()?;
                Ok::<_, io::Error>((group, quiet))
            })
            .await
            .map_err(io::Error::other)??;
            group = next;
            if quiet {
                break;
            }
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
    Ok(())
}

impl Drop for BudgetGroup {
    fn drop(&mut self) {
        if self.kill_on_drop {
            let _ = kill_group(self.pgid);
        }
    }
}

/// Send SIGKILL to a shell's process group. Returns false once the group is absent.
pub fn kill_group(pgid: u32) -> io::Result<bool> {
    signal_group(pgid, libc::SIGKILL)
}

fn signal_group(pgid: u32, signal: libc::c_int) -> io::Result<bool> {
    let pgid = libc::pid_t::try_from(pgid)
        .ok()
        .filter(|&id| id > 0)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid Bash process group"))?;
    // SAFETY: the positive PGID designates the group created for this shell.
    if unsafe { libc::killpg(pgid, signal) } == 0 {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    if signal == 0 && error.raw_os_error() == Some(libc::EPERM) {
        Ok(true)
    } else if error.raw_os_error() == Some(libc::ESRCH) {
        Ok(false)
    } else {
        Err(error)
    }
}

/// Observe the leader's exit status without reaping it (keeps its PGID pinned).
fn peek_leader_exit(pgid: u32) -> io::Result<Option<ExitStatus>> {
    // SAFETY: waitid writes one siginfo_t. WNOWAIT leaves the child waitable;
    // WNOHANG leaves si_signo zero when the leader has not yet exited.
    let mut info = unsafe { std::mem::zeroed::<libc::siginfo_t>() };
    loop {
        if unsafe {
            libc::waitid(
                libc::P_PID,
                pgid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        } < 0
        {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        break;
    }
    if info.si_signo != libc::SIGCHLD {
        return Ok(None);
    }
    // SAFETY: waitid populated si_code and si_status for SIGCHLD.
    let si_status = unsafe { info.si_status() };
    let raw = match info.si_code {
        libc::CLD_EXITED => (si_status & 0xff) << 8,
        libc::CLD_KILLED => si_status & 0x7f,
        libc::CLD_DUMPED => (si_status & 0x7f) | 0x80,
        _ => si_status,
    };
    Ok(Some(ExitStatus::from_raw(raw)))
}

async fn wait_leader_unreaped(pgid: u32) -> io::Result<ExitStatus> {
    if let Some(status) = peek_leader_exit(pgid)? {
        return Ok(status);
    }
    #[cfg(target_os = "linux")]
    if let Some(fd) = open_pidfd(pgid)
        && let Ok(async_fd) =
            tokio::io::unix::AsyncFd::with_interest(fd, tokio::io::Interest::READABLE)
    {
        loop {
            if let Some(status) = peek_leader_exit(pgid)? {
                return Ok(status);
            }
            let mut guard = async_fd.readable().await?;
            if let Some(status) = peek_leader_exit(pgid)? {
                return Ok(status);
            }
            guard.clear_ready();
        }
    }
    loop {
        if let Some(status) = peek_leader_exit(pgid)? {
            return Ok(status);
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

#[cfg(target_os = "linux")]
fn open_pidfd(pid: u32) -> Option<std::os::fd::OwnedFd> {
    use std::os::fd::{FromRawFd as _, OwnedFd};

    let pid = libc::pid_t::try_from(pid).ok().filter(|&id| id > 0)?;
    // SAFETY: SYS_pidfd_open returns a new non-negative file descriptor or -1.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0 as libc::c_uint) };
    let fd = libc::c_int::try_from(fd).ok().filter(|&fd| fd >= 0)?;
    // SAFETY: `fd` is a freshly opened pidfd owned solely by this wrapper.
    Some(unsafe { OwnedFd::from_raw_fd(fd) })
}

#[cfg(not(target_os = "linux"))]
/// Observe the leader's exit without releasing its PID.
fn leader_exited(pgid: u32) -> io::Result<bool> {
    Ok(peek_leader_exit(pgid)?.is_some())
}

/// Terminate a group on a blocking worker while its leader still reserves its PGID.
/// A descendant can fork concurrently with SIGKILL.
pub fn finish_group_termination(pgid: u32) -> io::Result<()> {
    terminate_group(pgid, true)
}

fn terminate_group(pgid: u32, _leader_waitable: bool) -> io::Result<()> {
    let until = std::time::Instant::now() + Duration::from_secs(2);
    #[cfg(target_os = "linux")]
    let mut group = ProcessGroup {
        pgid,
        quiet_scan: None,
    };
    loop {
        if !kill_group(pgid)? {
            return Ok(());
        }
        #[cfg(target_os = "linux")]
        if group.members_quiet()? {
            return Ok(());
        }
        #[cfg(not(target_os = "linux"))]
        if _leader_waitable && leader_exited(pgid)? {
            kill_group(pgid)?;
            return Ok(());
        }
        if std::time::Instant::now() >= until {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Bash process group still present after SIGKILL",
            ));
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

/// Return the zombie process identities, or None while any group member is live.
#[cfg(target_os = "linux")]
fn group_zombies(proc_root: &std::path::Path, pgid: u32) -> io::Result<Option<Vec<(u32, u64)>>> {
    let mut zombies = Vec::new();
    for entry in std::fs::read_dir(proc_root)? {
        let Some(entry) = still_present(entry)? else {
            continue;
        };
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        let path = entry.path();
        let leader = match proc_stat(&path) {
            Ok(Some(leader)) => leader,
            Ok(None) => continue,
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => continue,
            Err(e) => return Err(e),
        };
        if leader.group != pgid {
            continue;
        }
        if !leader.dead {
            return Ok(None);
        }
        match has_live_threads(&path) {
            Ok(false) => {}
            Ok(true) => return Ok(None),
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => return Ok(None),
            Err(e) => return Err(e),
        }
        zombies.push((pid, leader.start));
    }
    zombies.sort_unstable();
    Ok(Some(zombies))
}

#[cfg(target_os = "linux")]
fn has_live_threads(path: &std::path::Path) -> io::Result<bool> {
    // A worker thread can outlive the main thread.
    let Some(tasks) = ignore_vanished(std::fs::read_dir(path.join("task")))? else {
        return Ok(false);
    };
    for task in tasks {
        let Some(task) = ignore_vanished(task)? else {
            continue;
        };
        let task = task.path();
        if task.file_name() != path.file_name()
            && let Some(stat) = proc_stat(&task)?
            && !stat.dead
        {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(target_os = "linux")]
struct ProcStat {
    dead: bool,
    group: u32,
    start: u64,
}

#[cfg(target_os = "linux")]
fn proc_stat(path: &std::path::Path) -> io::Result<Option<ProcStat>> {
    let Some(stat) = ignore_vanished(std::fs::read(path.join("stat")))? else {
        return Ok(None);
    };
    // procfs can return EOF if the task exits between open and read.
    if stat.is_empty() {
        return Ok(None);
    }
    // comm may contain spaces, closing parentheses, and non-UTF8 bytes.
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid stat in {}", path.display()),
        )
    };
    let end = stat.iter().rposition(|&b| b == b')').ok_or_else(invalid)?;
    let mut fields = std::str::from_utf8(&stat[end + 1..])
        .map_err(|_| invalid())?
        .split_ascii_whitespace();
    let dead = matches!(fields.next(), Some("Z" | "X" | "x")); // field 3
    let group = fields
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(invalid)?; // field 5
    let start = fields
        .nth(16)
        .and_then(|s| s.parse().ok())
        .ok_or_else(invalid)?; // field 22
    Ok(Some(ProcStat { dead, group, start }))
}

#[cfg(target_os = "linux")]
fn still_present<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match ignore_vanished(result) {
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => Ok(None),
        result => result,
    }
}

#[cfg(target_os = "linux")]
fn ignore_vanished<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(e) if e.kind() == io::ErrorKind::NotFound || e.raw_os_error() == Some(libc::ESRCH) => {
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

#[cfg(all(test, target_os = "linux"))]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::fs;

    struct PidGroupGuard(PathBuf);

    impl Drop for PidGroupGuard {
        fn drop(&mut self) {
            if let Ok(text) = fs::read_to_string(&self.0) {
                for token in text.split_whitespace() {
                    if let Ok(pid) = token.parse::<u32>() {
                        let _ = kill_group(pid);
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn finished_group_releases_reservation_and_yielded_group_stays_supervised() {
        use std::sync::Arc;

        // 1. Finished shell with a surviving `&` child releases its reservation
        // once acknowledged, finishes its tracked job, and lets the child survive
        // cancellation/shutdown.
        {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            let _kill_on_drop = PidGroupGuard(root.join("pids"));
            let mut command = Command::new("sh");
            command.current_dir(root).args([
                "-c",
                r#"
                (i=0; while [ ! -e child_done ] && [ "$i" -lt 500 ]; do sleep 0.01; i=$((i+1)); done; echo finished > output) &
                echo $$ $! > pids
            "#,
            ]);
            let cancel = CancellationToken::new();
            let jobs = TaskTracker::new();
            let reservation = Arc::new(());
            let held = Arc::downgrade(&reservation);
            let timer = tokio::time::sleep(Duration::from_secs(5));
            let outcome = tokio::time::timeout(
                Duration::from_secs(6),
                with_shell_job_context(
                    jobs.clone(),
                    Some(reservation),
                    BudgetGroup::run(command, None, &cancel, timer, false, root.join("exit")),
                ),
            )
            .await
            .unwrap()
            .unwrap();
            assert!(matches!(outcome, GroupOutcome::Finished(status) if status.success()));
            // Tracked job and workspace reservation are released immediately,
            // even while the backgrounded child is still alive.
            jobs.close();
            tokio::time::timeout(Duration::from_secs(5), jobs.wait())
                .await
                .unwrap();
            assert!(
                held.upgrade().is_none(),
                "finished shell must release its workspace reservation immediately"
            );
            let pids = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if let Ok(text) = fs::read_to_string(root.join("pids"))
                        && let [leader, child] =
                            text.split_whitespace().collect::<Vec<_>>().as_slice()
                    {
                        break [
                            leader.parse::<u32>().unwrap(),
                            child.parse::<u32>().unwrap(),
                        ];
                    }
                    tokio::time::sleep(POLL_INTERVAL).await;
                }
            })
            .await
            .unwrap();
            let child = PathBuf::from(format!("/proc/{}", pids[1]));
            // Cancelling the token does not kill an already-detached `&` child.
            cancel.cancel();
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert!(!proc_stat(&child).unwrap().unwrap().dead);
            fs::write(root.join("child_done"), "").unwrap();
            tokio::time::timeout(Duration::from_secs(5), async {
                while !root.join("output").exists() {
                    tokio::time::sleep(POLL_INTERVAL).await;
                }
            })
            .await
            .unwrap();
        }

        // 2. Yielded shell releases its reservation so follow-up calls can run,
        // while staying supervised through exit or cancellation.
        for cancel_child in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            let _kill_on_drop = PidGroupGuard(root.join("pids"));
            let mut command = Command::new("sh");
            command.current_dir(root).args([
                "-c",
                r#"
                (i=0; while [ ! -e child_done ] && [ "$i" -lt 500 ]; do sleep 0.01; i=$((i+1)); done; echo finished > output) &
                echo $$ $! > pids
                i=0; while [ ! -e leader_done ] && [ "$i" -lt 500 ]; do sleep 0.01; i=$((i+1)); done
            "#,
            ]);
            let cancel = CancellationToken::new();
            let cleanup = cancel.clone().drop_guard();
            let jobs = TaskTracker::new();
            let reservation = Arc::new(());
            let held = Arc::downgrade(&reservation);
            let timer = tokio::time::sleep(Duration::from_millis(150));
            let outcome = tokio::time::timeout(
                Duration::from_secs(6),
                with_shell_job_context(
                    jobs.clone(),
                    Some(reservation),
                    BudgetGroup::run(command, None, &cancel, timer, false, root.join("exit")),
                ),
            )
            .await
            .unwrap()
            .unwrap();
            assert!(matches!(outcome, GroupOutcome::Yielded(_)));
            assert!(
                held.upgrade().is_none(),
                "yielded group must release its workspace reservation"
            );
            fs::write(root.join("leader_done"), "").unwrap();
            let pids = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if let Ok(text) = fs::read_to_string(root.join("pids"))
                        && let [leader, child] =
                            text.split_whitespace().collect::<Vec<_>>().as_slice()
                    {
                        break [
                            leader.parse::<u32>().unwrap(),
                            child.parse::<u32>().unwrap(),
                        ];
                    }
                    tokio::time::sleep(POLL_INTERVAL).await;
                }
            })
            .await
            .unwrap();
            let leader = PathBuf::from(format!("/proc/{}", pids[0]));
            let child = PathBuf::from(format!("/proc/{}", pids[1]));
            tokio::time::timeout(Duration::from_secs(5), async {
                while leader.exists() {
                    tokio::time::sleep(POLL_INTERVAL).await;
                }
            })
            .await
            .unwrap();
            assert!(!proc_stat(&child).unwrap().unwrap().dead);
            if cancel_child {
                cancel.cancel();
            } else {
                fs::write(root.join("child_done"), "").unwrap();
            }
            jobs.close();
            tokio::time::timeout(Duration::from_secs(5), jobs.wait())
                .await
                .unwrap();
            assert!(proc_stat(&child).unwrap().is_none_or(|status| status.dead));
            assert_eq!(root.join("output").exists(), !cancel_child);
            assert!(root.join("exit").exists());
            assert!(held.upgrade().is_none());
            drop(cleanup);
        }
    }

    #[tokio::test]
    async fn abandoned_finished_group_stops_surviving_descendants_before_releasing_capture() {
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let _kill_on_drop = PidGroupGuard(root.join("pids"));
        let mut command = Command::new("sh");
        command.current_dir(root).args([
            "-c",
            r#"
            (i=0; while [ ! -e child_done ] && [ "$i" -lt 500 ]; do sleep 0.01; i=$((i+1)); done; echo leaked > output) &
            echo $$ $! > pids
            i=0; while [ ! -e leader_done ] && [ "$i" -lt 500 ]; do sleep 0.01; i=$((i+1)); done
        "#,
        ]);
        let cancel = CancellationToken::new();
        let jobs = TaskTracker::new();
        let capture_jobs = TaskTracker::new();
        let reservation = Arc::new(());
        let held = Arc::downgrade(&reservation);
        let timer = tokio::time::sleep(Duration::from_secs(5));

        let mut run = Box::pin(track_capture_job(
            capture_jobs.clone(),
            with_shell_job_context(
                jobs.clone(),
                Some(reservation),
                BudgetGroup::run(command, None, &cancel, timer, false, root.join("exit")),
            ),
        ));
        // Poll once so the shell spawns and enters foreground wait.
        let noop_waker = std::task::Waker::noop();
        let mut cx = std::task::Context::from_waker(noop_waker);
        assert!(run.as_mut().poll(&mut cx).is_pending());

        let pids = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(text) = fs::read_to_string(root.join("pids"))
                    && let [leader, child] = text.split_whitespace().collect::<Vec<_>>().as_slice()
                {
                    break [
                        leader.parse::<u32>().unwrap(),
                        child.parse::<u32>().unwrap(),
                    ];
                }
                tokio::time::sleep(POLL_INTERVAL).await;
            }
        })
        .await
        .unwrap();
        let leader = PathBuf::from(format!("/proc/{}", pids[0]));
        let child = PathBuf::from(format!("/proc/{}", pids[1]));

        // Let the shell leader exit WITHOUT polling `run` again, so the supervisor
        // reaches `Finished` and waits on caller acknowledgment while keeping the
        // leader zombie waitable (pinning its PGID).
        fs::write(root.join("leader_done"), "").unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if proc_stat(&leader)
                    .unwrap()
                    .is_some_and(|status| status.dead)
                {
                    break;
                }
                tokio::time::sleep(POLL_INTERVAL).await;
            }
        })
        .await
        .unwrap();
        // Give the supervisor task a moment to send `Finished` and park on `ack_rx`.
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(
            leader.exists(),
            "leader must stay unreaped (pinning PGID) until caller ack"
        );
        assert!(
            held.upgrade().is_some(),
            "reservation held until caller ack"
        );
        assert!(!proc_stat(&child).unwrap().unwrap().dead);

        // Abandon the caller before it accepts `Finished`.
        drop(run);
        capture_jobs.close();
        jobs.close();
        tokio::time::timeout(Duration::from_secs(5), capture_jobs.wait())
            .await
            .unwrap();

        // Surviving child must already be stopped before `capture_jobs` releases
        // (checked BEFORE `jobs.wait()`).
        assert!(proc_stat(&child).unwrap().is_none_or(|status| status.dead));
        assert!(!leader.exists(), "abandoned leader must be reaped by stop");
        assert!(!root.join("output").exists());

        tokio::time::timeout(Duration::from_secs(5), jobs.wait())
            .await
            .unwrap();
        assert!(held.upgrade().is_none());
    }

    #[tokio::test]
    async fn cancelled_before_ack_stops_surviving_descendants_while_caller_alive() {
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let _kill_on_drop = PidGroupGuard(root.join("pids"));
        let mut command = Command::new("sh");
        command.current_dir(root).args([
            "-c",
            r#"
            (i=0; while [ ! -e child_done ] && [ "$i" -lt 500 ]; do sleep 0.01; i=$((i+1)); done; echo leaked > output) &
            echo $$ $! > pids
            i=0; while [ ! -e leader_done ] && [ "$i" -lt 500 ]; do sleep 0.01; i=$((i+1)); done
        "#,
        ]);
        let cancel = CancellationToken::new();
        let jobs = TaskTracker::new();
        let capture_jobs = TaskTracker::new();
        let reservation = Arc::new(());
        let held = Arc::downgrade(&reservation);
        let timer = tokio::time::sleep(Duration::from_secs(5));

        let mut run = Box::pin(track_capture_job(
            capture_jobs.clone(),
            with_shell_job_context(
                jobs.clone(),
                Some(reservation),
                BudgetGroup::run(command, None, &cancel, timer, false, root.join("exit")),
            ),
        ));
        let noop_waker = std::task::Waker::noop();
        let mut cx = std::task::Context::from_waker(noop_waker);
        assert!(run.as_mut().poll(&mut cx).is_pending());

        let pids = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(text) = fs::read_to_string(root.join("pids"))
                    && let [leader, child] = text.split_whitespace().collect::<Vec<_>>().as_slice()
                {
                    break [
                        leader.parse::<u32>().unwrap(),
                        child.parse::<u32>().unwrap(),
                    ];
                }
                tokio::time::sleep(POLL_INTERVAL).await;
            }
        })
        .await
        .unwrap();
        let leader = PathBuf::from(format!("/proc/{}", pids[0]));
        let child = PathBuf::from(format!("/proc/{}", pids[1]));

        // Let the shell leader exit without polling `run` yet, so the supervisor
        // sends `Finished` and waits for ack.
        fs::write(root.join("leader_done"), "").unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if proc_stat(&leader)
                    .unwrap()
                    .is_some_and(|status| status.dead)
                {
                    break;
                }
                tokio::time::sleep(POLL_INTERVAL).await;
            }
        })
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(leader.exists(), "leader stays unreaped until ack");

        // Cancel the token while `run` is still alive and unpolled. The
        // supervisor must stop surviving descendants and release capture/job
        // trackers without waiting for `run` to be polled again.
        cancel.cancel();
        capture_jobs.close();
        jobs.close();
        tokio::time::timeout(Duration::from_secs(5), capture_jobs.wait())
            .await
            .unwrap();
        assert!(proc_stat(&child).unwrap().is_none_or(|status| status.dead));
        assert!(!leader.exists());
        assert!(!root.join("output").exists());

        tokio::time::timeout(Duration::from_secs(5), jobs.wait())
            .await
            .unwrap();
        assert_eq!(
            held.strong_count(),
            1,
            "supervisor must have released its reservation clone while only the caller scope holds one"
        );

        // Polling `run` afterwards still returns `Err(ToolError::Cancelled)` and drops the caller's scope.
        let outcome = tokio::time::timeout(Duration::from_secs(5), run)
            .await
            .unwrap();
        assert!(matches!(outcome, Err(ToolError::Cancelled)));
        assert!(held.upgrade().is_none());
    }

    #[test]
    fn inaccessible_proc_entries_are_skipped() -> io::Result<()> {
        assert_eq!(
            still_present::<()>(Err(io::ErrorKind::PermissionDenied.into()))?,
            None
        );
        Ok(())
    }

    #[test]
    fn empty_proc_stat_from_a_vanished_task_is_skipped() -> io::Result<()> {
        let root = std::env::temp_dir().join(format!("group-scan-{}", hya_proto::SessionId::new()));
        fs::create_dir_all(root.join("42"))?;
        fs::write(root.join("42/stat"), "")?;
        let result = group_zombies(&root, 10);
        fs::remove_dir_all(root)?;
        assert_eq!(result?, Some(vec![]));
        Ok(())
    }

    #[test]
    fn restricted_sibling_does_not_hide_target_zombies() -> io::Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!("group-scan-{}", hya_proto::SessionId::new()));
        fs::create_dir_all(root.join("42/task"))?;
        let stat = |group| format!("42 (shell) Z 1 {group} {} 999 0", "0 ".repeat(16));
        fs::write(root.join("42/stat"), stat(10))?;
        let sibling = root.join("51");
        fs::create_dir(&sibling)?;
        fs::write(sibling.join("stat"), stat(51))?;
        fs::set_permissions(&sibling, fs::Permissions::from_mode(0o000))?;
        let result = group_zombies(&root, 10);
        fs::set_permissions(&sibling, fs::Permissions::from_mode(0o700))?;
        fs::remove_dir_all(root)?;
        assert_eq!(result?, Some(vec![(42, 999)]));
        Ok(())
    }

    #[test]
    fn zombie_process_is_quiet_only_after_its_last_thread_exits() -> io::Result<()> {
        let root = std::env::temp_dir().join(format!("group-scan-{}", hya_proto::SessionId::new()));
        let member = root.join("42");
        let worker = member.join("task/43");
        fs::create_dir_all(&worker)?;
        let stat = |state| {
            format!(
                "42 (name ) with spaces) {state} 1 10 {} 999 0",
                "0 ".repeat(16)
            )
        };
        fs::write(member.join("stat"), stat('Z'))?;
        fs::write(worker.join("stat"), stat('S'))?;
        assert_eq!(group_zombies(&root, 10)?, None);
        fs::write(worker.join("stat"), stat('X'))?;
        assert_eq!(group_zombies(&root, 10)?, Some(vec![(42, 999)]));
        fs::remove_dir_all(root)
    }
}
